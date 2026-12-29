// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Native container support for Spur.
//!
//! Implements Enroot-like rootless containers using Linux user namespaces
//! and mount namespaces. No daemon, no Docker, no external runtime needed.
//!
//! Image format: squashfs (same as Enroot). Import OCI/Docker images with
//! `spur image import`.
//!
//! GPU passthrough:
//! - AMD: bind-mount /dev/kfd + /dev/dri/renderD* + ROCm libraries
//! - NVIDIA: bind-mount /dev/nvidia* + libnvidia-container or driver libs

use std::collections::HashMap;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::io::RawFd;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::{bail, Context};
use nix::mount::MsFlags;
use nix::sched::CloneFlags;
use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};

/// Where squashfs images and container rootfs are stored.
const DEFAULT_IMAGE_DIR: &str = "/var/spool/spur/images";
const DEFAULT_CONTAINER_DIR: &str = "/var/spool/spur/containers";

/// Resolve the home directory of the job's submitting user via passwd lookup.
fn resolve_job_user_home(job_user: Option<&str>, job_uid: Option<u32>) -> Option<PathBuf> {
    if let Some(uid) = job_uid {
        if let Ok(Some(user)) = nix::unistd::User::from_uid(nix::unistd::Uid::from_raw(uid)) {
            return Some(user.dir);
        }
    }
    if let Some(name) = job_user {
        if let Ok(Some(user)) = nix::unistd::User::from_name(name) {
            return Some(user.dir);
        }
    }
    None
}

/// Pure composition of the image search path.
fn compose_image_dirs(
    env_override: Option<&Path>,
    system_dir: &Path,
    job_user_home: Option<&Path>,
    agent_home: Option<&Path>,
) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();

    if let Some(d) = env_override {
        dirs.push(d.to_path_buf());
    }

    if system_dir.is_dir() && !dirs.iter().any(|x| x == system_dir) {
        dirs.push(system_dir.to_path_buf());
    }

    for home in [job_user_home, agent_home].into_iter().flatten() {
        let user_dir = home.join(".spur/images");
        if user_dir.is_dir() && !dirs.contains(&user_dir) {
            dirs.push(user_dir);
        }
    }

    if dirs.is_empty() {
        dirs.push(system_dir.to_path_buf());
    }
    dirs
}

/// Return candidate image directories for a job, honoring `SPUR_IMAGE_DIR`
/// and the submitting user's personal image store.
fn image_dirs_for_job(job_user: Option<&str>, job_uid: Option<u32>) -> Vec<PathBuf> {
    let env_override = std::env::var("SPUR_IMAGE_DIR")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let job_user_home = resolve_job_user_home(job_user, job_uid);
    let agent_home = std::env::var_os("HOME").map(PathBuf::from);

    compose_image_dirs(
        env_override.as_deref(),
        Path::new(DEFAULT_IMAGE_DIR),
        job_user_home.as_deref(),
        agent_home.as_deref(),
    )
}

/// Primary image directory (first candidate) — used for error messages.
fn image_dir() -> PathBuf {
    image_dirs_for_job(None, None)
        .into_iter()
        .next()
        .unwrap_or_else(|| PathBuf::from(DEFAULT_IMAGE_DIR))
}

/// Return the container rootfs directory, with user-local fallback.
///
/// Priority:
/// 1. `$SPUR_CONTAINER_DIR` environment variable
/// 2. `/var/spool/spur/containers` if writable
/// 3. `~/.spur/containers/` as user-local fallback
pub(crate) fn container_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("SPUR_CONTAINER_DIR") {
        if !dir.is_empty() {
            return PathBuf::from(dir);
        }
    }
    let system_dir = Path::new(DEFAULT_CONTAINER_DIR);
    // Check if system dir is writable (need to extract rootfs into it)
    if system_dir.is_dir() {
        let test_file = system_dir.join(".spur_write_test");
        if std::fs::write(&test_file, b"").is_ok() {
            let _ = std::fs::remove_file(&test_file);
            return system_dir.to_path_buf();
        }
    } else if std::fs::create_dir_all(system_dir).is_ok() {
        return system_dir.to_path_buf();
    }
    if let Some(home) = std::env::var_os("HOME") {
        return PathBuf::from(home).join(".spur/containers");
    }
    system_dir.to_path_buf()
}

/// A parsed `--container-mounts` entry.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BindMount {
    pub source: MountFrom,
    pub target: String,
    pub readonly: bool,
}

/// Untagged, so a host path serializes as the bare string it did before tmpfs existed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum MountFrom {
    Host(String),
    Tmpfs { size_bytes: Option<u64> },
}

impl std::fmt::Display for BindMount {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.source {
            MountFrom::Host(path) => write!(f, "{path}:{}", self.target),
            MountFrom::Tmpfs { .. } => write!(f, "tmpfs:{}", self.target),
        }
    }
}

/// Container configuration for a job.
///
/// Persisted in a supervisor's launch.json. Optional fields default so a file
/// from another build still loads; identity fields stay required because a
/// silent default (uid 0, empty image) would be unsafe.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContainerConfig {
    pub image: String,
    #[serde(default)]
    pub mounts: Vec<BindMount>,
    #[serde(default)]
    pub workdir: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub readonly: bool,
    #[serde(default)]
    pub mount_home: bool,
    #[serde(default)]
    pub remap_root: bool,
    #[serde(default)]
    pub gpu_devices: Vec<u64>,
    #[serde(default)]
    pub environment: HashMap<String, String>,
    #[serde(default)]
    pub container_env: HashMap<String, String>,
    #[serde(default)]
    pub entrypoint: Option<String>,
    pub uid: u32,
    pub gid: u32,
    pub username: String,
    pub home_dir: String,
    /// Mint socket that no bind source may resolve to or contain; set when the
    /// container was not granted it.
    #[serde(default)]
    pub withheld_socket: Option<PathBuf>,
    /// Registry-based device injection plan (replaces mount_hw_devices when present).
    #[serde(default)]
    pub device_plan: Option<spur_devices::inject::ContainerInjectionPlan>,
}

/// Bind-mount the host mint socket so nested `srun` can mint, for a container
/// whose owner asked for it (`granted`). Host UID 0 does not receive the socket
/// unless root jobs are explicitly allowed. Without the grant, a bind that
/// would expose the socket anyway (the socket itself or a directory holding
/// it), whether a user mount or the home mount, is refused here and again at
/// mount time against the pinned source.
pub fn maybe_bind_auth_socket(
    config: &mut ContainerConfig,
    cluster_id: &str,
    allow_root_jobs: bool,
    granted: bool,
) -> anyhow::Result<()> {
    if !granted {
        return withhold_auth_socket(config, cluster_id);
    }
    if cluster_id.is_empty() || (config.uid == 0 && !allow_root_jobs) {
        // Not mounted for this job, so a mount that would expose it is still refused.
        withhold_auth_socket(config, cluster_id)?;
        anyhow::bail!(
            "--container-auth-socket cannot be honored: {}",
            if cluster_id.is_empty() {
                "the cluster id is unknown on this node"
            } else {
                "root jobs are not allowed the credential socket"
            }
        );
    }
    let path = spur_core::native_mint::resolve_socket_path(cluster_id)
        .map_err(|e| anyhow::anyhow!("--container-auth-socket cannot be honored: {e}"))?;
    if !path.exists() {
        anyhow::bail!(
            "--container-auth-socket was requested but the mint socket {} does not exist on \
             this node; is spurauthd running?",
            path.display()
        );
    }
    let displayed = path.display().to_string();
    if config
        .mounts
        .iter()
        .any(|m| matches!(&m.source, MountFrom::Host(p) if *p == displayed))
    {
        return Ok(());
    }
    config.mounts.push(BindMount {
        source: MountFrom::Host(displayed.clone()),
        target: displayed,
        readonly: false,
    });
    Ok(())
}

fn withhold_auth_socket(config: &mut ContainerConfig, cluster_id: &str) -> anyhow::Result<()> {
    let Ok(socket) = spur_core::native_mint::resolve_socket_path(cluster_id) else {
        return Ok(());
    };
    let socket = canonical_socket_path(&socket);
    let home = config.mount_home.then_some(config.home_dir.as_str());
    let sources = config
        .mounts
        .iter()
        .filter_map(|m| match &m.source {
            MountFrom::Host(path) => Some(path.as_str()),
            MountFrom::Tmpfs { .. } => None,
        })
        .chain(home);
    for source in sources {
        let real = std::fs::canonicalize(source).unwrap_or_else(|_| PathBuf::from(source));
        refuse_if_exposes(&real, source, &socket)?;
    }
    config.withheld_socket = Some(socket);
    Ok(())
}

/// `socket` with every symlink resolved, also while the socket (or its directory)
/// does not exist yet: the deepest existing ancestor is canonicalized and the
/// rest is appended, so `/run/spur/..` and `/var/run/spur/..` compare equal even
/// while the mint is down.
fn canonical_socket_path(socket: &Path) -> PathBuf {
    let mut rest = Vec::new();
    let mut dir = socket;
    loop {
        if let Ok(real) = std::fs::canonicalize(dir) {
            return rest.iter().rev().fold(real, |acc, part| acc.join(part));
        }
        match (dir.parent(), dir.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name);
                dir = parent;
            }
            _ => return socket.to_path_buf(),
        }
    }
}

fn refuse_if_exposes(real: &Path, source: &str, socket: &Path) -> anyhow::Result<()> {
    if socket.starts_with(real) {
        anyhow::bail!(
            "container mount '{}' would expose the credential socket {}, which \
             --container-auth-socket makes available; drop the mount or pass the flag",
            source,
            socket.display()
        );
    }
    Ok(())
}

/// Resolve image reference to a rootfs path.
///
/// Supports:
/// - Absolute path to squashfs file
/// - Image name (looked up in candidate image directories)
/// - docker:// URI (must be pre-imported with `spur image import`)
///
/// `job_user` / `job_uid` identify the submitting user so we can search
/// their personal image store (`~job_user/.spur/images`).
pub fn resolve_image(
    image: &str,
    job_user: Option<&str>,
    job_uid: Option<u32>,
) -> anyhow::Result<PathBuf> {
    let path = Path::new(image);

    // Absolute path: use directly if it exists
    if path.is_absolute() {
        if path.exists() {
            return Ok(path.to_path_buf());
        }
        // Path was resolved on the login node (sbatch) but doesn't exist
        // locally — try the basename in our local image directory. This
        // handles the case where login node and compute node use separate
        // (non-shared) image directories.
        if let Some(filename) = path.file_name() {
            let local = image_dir().join(filename);
            if local.exists() {
                return Ok(local);
            }
        }
    }

    let dirs = image_dirs_for_job(job_user, job_uid);
    let sanitized = spur_net::oci::image_file_stem(image);

    for dir in &dirs {
        // Try with .sqsh extension
        let image_path = dir.join(format!("{}.sqsh", sanitized));
        if image_path.exists() {
            return Ok(image_path);
        }
        // Try without extension
        let image_path = dir.join(&sanitized);
        if image_path.exists() {
            return Ok(image_path);
        }
    }

    let searched: Vec<String> = dirs.iter().map(|d| d.display().to_string()).collect();
    bail!(
        "container image '{}' not found in [{}]. Import it first with: spur image import {}",
        image,
        searched.join(", "),
        image
    )
}

/// Whether two image references name the same image: the same reference, or
/// references that resolve to the same squashfs file for this user. An
/// unresolvable reference matches only an identical one.
pub fn same_image(a: &str, b: &str, uid: u32) -> bool {
    if a == b {
        return true;
    }
    let canonical = |image: &str| {
        resolve_image(image, None, Some(uid))
            .ok()
            .and_then(|path| path.canonicalize().ok())
    };
    matches!((canonical(a), canonical(b)), (Some(x), Some(y)) if x == y)
}

/// How the rootfs was set up — determines cleanup strategy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RootfsMode {
    /// Extracted via unsquashfs — cleanup by removing the directory.
    Extracted,
    /// Mounted via squashfs + overlayfs — cleanup by unmounting.
    Overlay,
}

/// Create a container rootfs from a squashfs image.
///
/// Tries overlayfs mount first (fast, no disk copy) and falls back to
/// unsquashfs extraction if not root or mount fails.
///
/// Named containers always use extraction (they persist across jobs).
/// Rootfs directory base name for a batch job's container.
pub fn job_rootfs_base(job_id: u32) -> String {
    format!("job_{job_id}")
}

/// Rootfs directory base name for a per-step container. Kept in a separate
/// namespace from `job_rootfs_base` so a step can never resolve to (and later
/// delete) a batch job's live rootfs, and to avoid any id arithmetic.
pub fn step_rootfs_base(job_id: u32, step_id: u32) -> String {
    format!("step_{job_id}_{step_id}")
}

/// A named container's directory; automatic names are refused because job teardown removes them.
fn named_rootfs_entry(name: &str) -> anyhow::Result<String> {
    let entry = spur_net::oci::sanitize_name(name);
    // Hidden names would collide with the container directory's own bookkeeping files.
    if entry.is_empty() || entry.starts_with('.') {
        bail!("invalid --container-name '{name}': it must name a directory and not start with '.'");
    }
    if crate::spool_fs::canonical_rootfs_job_id(std::ffi::OsStr::new(&entry)).is_some() {
        bail!("invalid --container-name '{name}': job_<id> and step_<id>_<step> are reserved for unnamed containers");
    }
    Ok(entry)
}

/// Checked before any image work, so a bad name fails the launch with its own reason.
pub fn validate_container_name(name: Option<&str>) -> anyhow::Result<()> {
    name.map(named_rootfs_entry).transpose().map(drop)
}

pub(crate) fn unmark_automatic(cdir: &Path, base: impl AsRef<std::ffi::OsStr>) {
    let base = base.as_ref();
    if let Err(error) = crate::spool_fs::unmark_automatic_rootfs(cdir, base) {
        // Runs at every job end; startup reports an unusable marker directory and prunes leftovers.
        debug!(root = %cdir.display(), name = ?base, %error, "failed to remove automatic rootfs marker");
    }
}

/// Whether this launch created and recorded the directory; one that already existed stays
/// unrecorded, so startup keeps it while normal teardown still removes it.
fn claim_automatic(cdir: &Path, base: &str) -> bool {
    match crate::spool_fs::create_automatic_rootfs(cdir, base.as_ref()) {
        Ok(created) => {
            if !created {
                debug!(root = %cdir.display(), base, "container rootfs directory already exists");
            }
            created
        }
        Err(error) => {
            warn!(root = %cdir.display(), base, %error, "could not record automatic rootfs; startup cleanup will keep it");
            false
        }
    }
}

pub fn setup_rootfs(
    image_path: &Path,
    base: &str,
    name: Option<&str>,
) -> anyhow::Result<(PathBuf, RootfsMode)> {
    setup_rootfs_under(&container_dir(), image_path, base, name)
}

fn setup_rootfs_under(
    cdir: &Path,
    image_path: &Path,
    base: &str,
    name: Option<&str>,
) -> anyhow::Result<(PathBuf, RootfsMode)> {
    let (base_dir, fresh) = match name {
        Some(name) => (cdir.join(named_rootfs_entry(name)?), false),
        None => (cdir.join(base), claim_automatic(cdir, base)),
    };

    // If named container already exists, reuse it
    if base_dir.exists() && name.is_some() {
        debug!(path = %base_dir.display(), "reusing named container");
        return Ok((base_dir, RootfsMode::Extracted));
    }

    // Overlay needs root, and its rollback removes the directory, so only one this launch created.
    if fresh && nix::unistd::geteuid().is_root() {
        if let Ok(merged) = setup_rootfs_overlay(image_path, &base_dir) {
            return Ok((merged, RootfsMode::Overlay));
        }
        debug!("overlayfs mount failed, falling back to extraction");
        claim_automatic(cdir, base);
    }

    // Fallback: extract with unsquashfs
    setup_rootfs_extract(image_path, &base_dir)?;
    Ok((base_dir, RootfsMode::Extracted))
}

/// Mount squashfs image read-only, then layer a tmpfs overlay on top.
///
/// Layout:
///   base_dir/lower   — squashfs mounted read-only
///   base_dir/upper   — tmpfs for writes
///   base_dir/work    — overlayfs workdir
///   base_dir/merged  — the merged rootfs (this is what gets chrooted)
fn setup_rootfs_overlay(image_path: &Path, base_dir: &Path) -> anyhow::Result<PathBuf> {
    let lower = base_dir.join("lower");
    let upper = base_dir.join("upper");
    let work = base_dir.join("work");
    let merged = base_dir.join("merged");

    for dir in [&lower, &upper, &work, &merged] {
        std::fs::create_dir_all(dir)?;
    }

    // Mount squashfs read-only
    let status = std::process::Command::new("mount")
        .args([
            "-t",
            "squashfs",
            "-o",
            "ro,loop",
            image_path.to_str().unwrap(),
            lower.to_str().unwrap(),
        ])
        .output()?;
    if !status.status.success() {
        let _ = std::fs::remove_dir_all(base_dir);
        bail!("failed to mount squashfs");
    }

    // Mount tmpfs for upper layer
    let status = std::process::Command::new("mount")
        .args(["-t", "tmpfs", "tmpfs", upper.to_str().unwrap()])
        .output()?;
    if !status.status.success() {
        let _ = std::process::Command::new("umount").arg(&lower).output();
        let _ = std::fs::remove_dir_all(base_dir);
        bail!("failed to mount tmpfs for overlay upper");
    }

    // Mount overlayfs
    let overlay_opts = format!(
        "lowerdir={},upperdir={},workdir={}",
        lower.display(),
        upper.display(),
        work.display()
    );
    let status = std::process::Command::new("mount")
        .args([
            "-t",
            "overlay",
            "overlay",
            "-o",
            &overlay_opts,
            merged.to_str().unwrap(),
        ])
        .output()?;
    if !status.status.success() {
        let _ = std::process::Command::new("umount").arg(&upper).output();
        let _ = std::process::Command::new("umount").arg(&lower).output();
        let _ = std::fs::remove_dir_all(base_dir);
        bail!("failed to mount overlayfs");
    }

    info!(
        rootfs = %merged.display(),
        image = %image_path.display(),
        "container rootfs mounted (overlayfs)"
    );
    Ok(merged)
}

/// Extract squashfs image to a directory (fallback when overlayfs unavailable).
fn setup_rootfs_extract(image_path: &Path, rootfs: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(rootfs)
        .with_context(|| format!("failed to create container rootfs at {}", rootfs.display()))?;

    let unsquashfs_result = std::process::Command::new("unsquashfs")
        .args([
            "-f",
            "-d",
            rootfs.to_str().unwrap(),
            image_path.to_str().unwrap(),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output();

    match unsquashfs_result {
        Ok(output) if output.status.success() => {}
        Ok(output) => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            bail!(
                "unsquashfs failed for image {} (exit {}): {}",
                image_path.display(),
                output.status.code().unwrap_or(-1),
                stderr.trim()
            );
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            bail!(
                "unsquashfs not found. Install squashfs-tools:\n  \
                 sudo apt install squashfs-tools    # Debian/Ubuntu\n  \
                 sudo dnf install squashfs-tools    # Fedora/RHEL"
            );
        }
        Err(e) => {
            bail!("failed to run unsquashfs: {}", e);
        }
    }

    info!(rootfs = %rootfs.display(), "container rootfs created (extracted)");
    Ok(())
}

/// Parse `--container-mounts` values; any entry this agent cannot apply fails the whole set.
pub fn parse_mounts(values: &[String]) -> anyhow::Result<Vec<BindMount>> {
    use spur_core::container_mount::{parse_list, MountSource};
    parse_list(values)?
        .into_iter()
        .map(|(spec, m)| {
            let source = match m.source {
                MountSource::Path(path) => MountFrom::Host(path),
                MountSource::Tmpfs { size_bytes } => MountFrom::Tmpfs { size_bytes },
                MountSource::Pvc(_) => {
                    bail!("invalid mount '{spec}': pvc mounts need the Kubernetes agent")
                }
            };
            Ok(BindMount {
                source,
                target: m.target,
                readonly: m.readonly,
            })
        })
        .collect()
}

/// Clean up an unnamed container rootfs.
///
/// Handles both overlay (unmount) and extracted (rm -rf) modes.
pub fn cleanup_rootfs(base: &str, mode: &RootfsMode) {
    cleanup_rootfs_under(&container_dir(), base, mode);
}

pub(crate) fn cleanup_rootfs_under(cdir: &Path, base: &str, mode: &RootfsMode) {
    let base_dir = cdir.join(base);
    match std::fs::symlink_metadata(&base_dir) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            unmark_automatic(cdir, base);
            return;
        }
        Err(error) => {
            warn!(path = %base_dir.display(), %error, "kept container rootfs: could not inspect it");
            return;
        }
    }

    if *mode == RootfsMode::Overlay {
        // Unmount in reverse order: overlay, upper tmpfs, lower squashfs
        let merged = base_dir.join("merged");
        let upper = base_dir.join("upper");
        let lower = base_dir.join("lower");
        for mount_point in [&merged, &upper, &lower] {
            let _ = std::process::Command::new("umount")
                .arg(mount_point)
                .output();
        }
    }

    if let Err(e) = std::fs::remove_dir_all(&base_dir) {
        warn!(
            path = %base_dir.display(),
            error = %e,
            "failed to clean up container rootfs"
        );
    } else {
        unmark_automatic(cdir, base);
        debug!(path = %base_dir.display(), "container rootfs cleaned up");
    }
}

/// Creates a file or directory at the mount-point destination to match the
/// source type — bind mounts require the target to already exist. Returns a
/// handle to it, which a mount through [`fd_path`] cannot be redirected from.
pub fn create_mount_target(rootfs: &Path, target: &str, source: &Path) -> anyhow::Result<OwnedFd> {
    let kind = if source.is_dir() {
        crate::scratch::MountPoint::Dir
    } else {
        crate::scratch::MountPoint::File
    };
    mount_point_in(rootfs, target, kind)
}

fn mount_point_in(
    rootfs: &Path,
    target: &str,
    kind: crate::scratch::MountPoint,
) -> anyhow::Result<OwnedFd> {
    let root = crate::scratch::ScratchDir::open(rootfs)
        .with_context(|| format!("open container rootfs {}", rootfs.display()))?;
    crate::scratch::open_mount_point(&root, Path::new(target), kind)
        .with_context(|| format!("creating mount target {target} in {}", rootfs.display()))
}

/// A path the kernel resolves to `point` itself, so a mount through it lands
/// there whatever has since been renamed or linked along the way it was found.
fn fd_path(point: &impl AsFd) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", point.as_fd().as_raw_fd()))
}

/// A user mount that resolves onto the entry script's directory, or one above it, would
/// hide the script. Names are compared by what they reach, since links in the image can
/// lead any spelling of a destination there.
fn refuse_if_hides_entry_script(
    rootfs: &Path,
    point: &impl AsFd,
    target: &str,
) -> anyhow::Result<()> {
    let dir = spur_core::container_mount::ENTRY_SCRIPT_DIR;
    let root = crate::scratch::ScratchDir::open(rootfs)
        .with_context(|| format!("open container rootfs {}", rootfs.display()))?;
    let chain = crate::scratch::dir_chain(&root, Path::new(dir))
        .with_context(|| format!("resolve {dir} in {}", rootfs.display()))?;
    if chain.contains(&crate::scratch::identity(point)?) {
        bail!("mount destination {target} resolves to {dir}, or a directory above it, which would hide the job's entry script");
    }
    Ok(())
}

fn bind_mount(rootfs: &Path, source: &Path, target: &str, readonly: bool) -> anyhow::Result<()> {
    bind_mount_withholding(rootfs, source, target, readonly, None, MountOrigin::Node)
}

/// Only a user's mount is held to the entry-script rule; the node's own binds (home,
/// devices, DNS files, `mounts.d`) go where the node puts them, a home of `/` included.
#[derive(Clone, Copy, PartialEq, Eq)]
enum MountOrigin {
    User,
    Node,
}

/// Bind `source` after pinning it with an `O_PATH` descriptor: the withheld
/// socket check and the mount both act on that one object, so the path cannot
/// be re-pointed between them.
fn bind_mount_withholding(
    rootfs: &Path,
    source: &Path,
    target: &str,
    readonly: bool,
    withheld: Option<&Path>,
    origin: MountOrigin,
) -> anyhow::Result<()> {
    let pin = nix::fcntl::open(
        source,
        nix::fcntl::OFlag::O_PATH | nix::fcntl::OFlag::O_CLOEXEC,
        nix::sys::stat::Mode::empty(),
    )
    .with_context(|| format!("open mount source {}", source.display()))?;
    let pinned = PathBuf::from(format!("/proc/self/fd/{}", pin.as_raw_fd()));
    if let Some(socket) = withheld {
        let real = std::fs::read_link(&pinned)
            .with_context(|| format!("resolve mount source {}", source.display()))?;
        refuse_if_exposes(&real, &source.display().to_string(), socket)?;
    }
    let point = create_mount_target(rootfs, target, &pinned)?;
    if origin == MountOrigin::User {
        refuse_if_hides_entry_script(rootfs, &point, target)?;
    }
    nix::mount::mount(
        Some(&pinned),
        &fd_path(&point),
        None::<&str>,
        MsFlags::MS_BIND | MsFlags::MS_REC,
        None::<&str>,
    )
    .with_context(|| format!("bind mount {} -> {target}", source.display()))?;

    if readonly {
        // `point` still names what lies beneath the new mount; reopening the
        // target lands on the mount itself, which is what has to turn read-only.
        let mounted = create_mount_target(rootfs, target, source)?;
        nix::mount::mount(
            None::<&str>,
            &fd_path(&mounted),
            None::<&str>,
            MsFlags::MS_REMOUNT | MsFlags::MS_BIND | MsFlags::MS_RDONLY,
            None::<&str>,
        )
        .with_context(|| format!("remount readonly {target}"))?;
    }
    Ok(())
}

/// Reopen `name` now that a mount sits on it. Anything renamed in under that name
/// since lives on `parent`'s own filesystem, so it is refused rather than filled.
fn open_fresh_mount(
    parent: &crate::scratch::ScratchDir,
    name: &str,
) -> std::io::Result<crate::scratch::ScratchDir> {
    let mounted = parent.subdir(std::ffi::OsStr::new(name), 0o755)?;
    if mounted.device()? == parent.device()? {
        return Err(std::io::Error::other(format!(
            "{} is not the mount just made",
            mounted.path().display()
        )));
    }
    Ok(mounted)
}

/// The folders the container's pseudo-filesystems mount onto.
struct PseudoFsDirs {
    root: crate::scratch::ScratchDir,
    proc: crate::scratch::ScratchDir,
    sys: crate::scratch::ScratchDir,
    dev: crate::scratch::ScratchDir,
    run: crate::scratch::ScratchDir,
}

/// A pseudo-filesystem must sit at its own path, and /dev is reopened by name once
/// mounted, so a link at one of these refuses the container instead of being followed.
fn prepare_pseudo_fs_dirs(rootfs: &Path) -> anyhow::Result<PseudoFsDirs> {
    let root = crate::scratch::ScratchDir::open(rootfs)
        .with_context(|| format!("open container rootfs {}", rootfs.display()))?;
    let prepare = |name: &str, mode: u32| {
        root.subdir(std::ffi::OsStr::new(name), mode)
            .with_context(|| format!("prepare /{name} in the container rootfs"))
    };
    let (proc, sys, dev, run) = (
        prepare("proc", 0o755)?,
        prepare("sys", 0o755)?,
        prepare("dev", 0o755)?,
        prepare("run", 0o755)?,
    );
    Ok(PseudoFsDirs {
        root,
        proc,
        sys,
        dev,
        run,
    })
}

/// Set up /proc, /sys, /dev, and /run inside the container rootfs.
pub fn mount_filesystems(rootfs: &Path) -> anyhow::Result<()> {
    let dirs = prepare_pseudo_fs_dirs(rootfs)?;

    // /proc
    nix::mount::mount(
        Some("proc"),
        &fd_path(&dirs.proc),
        Some("proc"),
        MsFlags::MS_NOEXEC | MsFlags::MS_NOSUID | MsFlags::MS_NODEV,
        None::<&str>,
    )
    .context("mount proc")?;

    // /sys (read-only)
    nix::mount::mount(
        Some("sysfs"),
        &fd_path(&dirs.sys),
        Some("sysfs"),
        MsFlags::MS_NOEXEC | MsFlags::MS_NOSUID | MsFlags::MS_NODEV | MsFlags::MS_RDONLY,
        None::<&str>,
    )
    .unwrap_or_else(|e| warn!(error = %e, "mount sysfs (non-critical)"));

    // /dev (tmpfs, mode=755)
    nix::mount::mount(
        Some("tmpfs"),
        &fd_path(&dirs.dev),
        Some("tmpfs"),
        MsFlags::MS_NOEXEC | MsFlags::MS_STRICTATIME,
        Some("mode=755"),
    )
    .context("mount /dev tmpfs")?;
    let dev = open_fresh_mount(&dirs.root, "dev").context("open the container's /dev tmpfs")?;
    populate_dev(&dev);

    // /run
    nix::mount::mount(
        Some("tmpfs"),
        &fd_path(&dirs.run),
        Some("tmpfs"),
        MsFlags::MS_NOSUID | MsFlags::MS_NODEV,
        Some("mode=755"),
    )
    .unwrap_or_else(|e| warn!(error = %e, "mount /run (non-critical)"));

    Ok(())
}

/// Only this mount namespace sees the fresh /dev tmpfs, so once it is held as
/// `dev`, nothing in it can have been planted or swapped.
fn populate_dev(dev: &crate::scratch::ScratchDir) {
    for (name, fstype, flags, data) in [
        (
            "pts",
            "devpts",
            MsFlags::MS_NOEXEC | MsFlags::MS_NOSUID,
            "newinstance,ptmxmode=0666,mode=620",
        ),
        (
            "shm",
            "tmpfs",
            MsFlags::MS_NOEXEC | MsFlags::MS_NOSUID | MsFlags::MS_NODEV,
            "mode=1777,size=50%",
        ),
    ] {
        let mounted = dev
            .subdir(std::ffi::OsStr::new(name), 0o755)
            .map_err(anyhow::Error::from)
            .and_then(|dir| {
                Ok(nix::mount::mount(
                    Some(fstype),
                    &fd_path(&dir),
                    Some(fstype),
                    flags,
                    Some(data),
                )?)
            });
        if let Err(e) = mounted {
            warn!(error = %e, "mount /dev/{name} (non-critical)");
        }
    }

    // Essential device nodes — bind-mount from host
    for name in ["null", "zero", "full", "random", "urandom", "tty"] {
        let host = Path::new("/dev").join(name);
        if !host.exists() {
            continue;
        }
        let bound = crate::scratch::open_mount_point(
            dev,
            Path::new(name),
            crate::scratch::MountPoint::File,
        )
        .map_err(anyhow::Error::from)
        .and_then(|node| {
            Ok(nix::mount::mount(
                Some(&host),
                &fd_path(&node),
                None::<&str>,
                MsFlags::MS_BIND,
                None::<&str>,
            )?)
        });
        if let Err(e) = bound {
            warn!(dev = name, error = %e, "bind mount /dev device");
        }
    }

    // /dev/console — only if a tty is attached
    crate::scratch::open_mount_point(dev, Path::new("console"), crate::scratch::MountPoint::File)
        .ok();

    for (target, name) in [
        ("/proc/self/fd", "fd"),
        ("/proc/self/fd/0", "stdin"),
        ("/proc/self/fd/1", "stdout"),
        ("/proc/self/fd/2", "stderr"),
        ("/dev/pts/ptmx", "ptmx"),
    ] {
        dev.symlink(target, name).ok();
    }
}

/// Apply a registry-based container device injection plan.
fn apply_container_device_plan(rootfs: &Path, plan: &spur_devices::inject::ContainerInjectionPlan) {
    // Device nodes: bind-mount from host into container rootfs
    for dn in &plan.device_nodes {
        let host = Path::new(&dn.host_path);
        if !host.exists() {
            warn!(path = %dn.host_path, "injected device node does not exist on host, skipping");
            continue;
        }
        if let Err(e) = bind_mount(rootfs, host, &dn.container_path, false) {
            warn!(
                device = %dn.container_path,
                error = %e,
                "failed to bind mount injected device node"
            );
        }
    }

    // Mounts: bind-mount library paths etc.
    for m in &plan.mounts {
        let source = Path::new(&m.source);
        if !source.exists() {
            debug!(path = %m.source, "injected mount source does not exist, skipping");
            continue;
        }
        if let Err(e) = bind_mount(rootfs, source, &m.target, m.readonly) {
            warn!(
                mount = %m.target,
                error = %e,
                "failed to bind mount injected mount"
            );
        }
    }
}

/// Process user-specified `--container-mounts` with source-type detection.
pub fn mount_user_binds(
    rootfs: &Path,
    mounts: &[BindMount],
    withheld: Option<&Path>,
) -> anyhow::Result<()> {
    for m in mounts {
        match &m.source {
            MountFrom::Host(path) => {
                let source = Path::new(path);
                if !source.exists() {
                    bail!("user mount {m}: source {path} does not exist on this node");
                }
                bind_mount_withholding(
                    rootfs,
                    source,
                    &m.target,
                    m.readonly,
                    withheld,
                    MountOrigin::User,
                )
                .with_context(|| format!("user mount {m}"))?;
            }
            MountFrom::Tmpfs { size_bytes } => {
                tmpfs_mount(rootfs, &m.target, *size_bytes, m.readonly)
                    .with_context(|| format!("user mount {m}"))?;
            }
        }
    }
    Ok(())
}

fn tmpfs_mount(
    rootfs: &Path,
    target: &str,
    size_bytes: Option<u64>,
    readonly: bool,
) -> anyhow::Result<()> {
    let point = mount_point_in(rootfs, target, crate::scratch::MountPoint::Dir)?;
    refuse_if_hides_entry_script(rootfs, &point, target)?;
    let mut flags = MsFlags::MS_NOSUID | MsFlags::MS_NODEV;
    if readonly {
        flags |= MsFlags::MS_RDONLY;
    }
    nix::mount::mount(
        Some("tmpfs"),
        &fd_path(&point),
        Some("tmpfs"),
        flags,
        Some(tmpfs_options(size_bytes).as_str()),
    )
    .with_context(|| format!("mount tmpfs at {target}"))?;
    Ok(())
}

fn tmpfs_options(size_bytes: Option<u64>) -> String {
    match size_bytes {
        Some(size) => format!("mode=1777,size={size}"),
        None => "mode=1777".to_string(),
    }
}

/// Bind-mount user home directory into the rootfs.
pub fn mount_home(rootfs: &Path, home_dir: &str, withheld: Option<&Path>) -> anyhow::Result<()> {
    let source = Path::new(home_dir);
    if source.is_dir() {
        bind_mount_withholding(rootfs, source, home_dir, false, withheld, MountOrigin::Node)
            .with_context(|| format!("mount home {}", home_dir))?;
    }
    Ok(())
}

fn is_loopback_nameserver(ip: &str) -> bool {
    ip.starts_with("127.") || ip == "::1"
}

/// Strip loopback nameservers from resolv.conf since local stub resolvers
/// (systemd-resolved, dnsmasq) are unreachable after pivot_root.
fn build_container_resolv_conf() -> String {
    const FALLBACK_RESOLV_CONF: &str = "\
# Generated by spur: no usable host resolv.conf found\n\
nameserver 1.1.1.1\n\
nameserver 8.8.8.8\n";
    let etc_resolv = Path::new("/etc/resolv.conf");
    let resolved = std::fs::canonicalize(etc_resolv).unwrap_or_else(|_| etc_resolv.to_path_buf());
    let contents = match std::fs::read_to_string(&resolved) {
        Ok(c) if !c.trim().is_empty() => c,
        _ => return FALLBACK_RESOLV_CONF.to_string(),
    };

    let has_loopback = contents.lines().any(|line| {
        let line = line.trim();
        line.starts_with("nameserver")
            && line
                .split_whitespace()
                .nth(1)
                .is_some_and(is_loopback_nameserver)
    });

    if !has_loopback {
        return contents;
    }

    // Try systemd-resolved's upstream config which has the real nameservers.
    let upstream = Path::new("/run/systemd/resolve/resolv.conf");
    if let Ok(upstream_contents) = std::fs::read_to_string(upstream) {
        let upstream_has_loopback = upstream_contents.lines().any(|line| {
            let line = line.trim();
            line.starts_with("nameserver")
                && line
                    .split_whitespace()
                    .nth(1)
                    .is_some_and(is_loopback_nameserver)
        });
        if !upstream_has_loopback {
            return upstream_contents;
        }
    }

    // Last resort: strip loopback entries; if nothing remains, add public DNS.
    let mut filtered: Vec<&str> = Vec::new();
    let mut has_nameserver = false;
    for line in contents.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("nameserver") {
            if let Some(ip) = trimmed.split_whitespace().nth(1) {
                if is_loopback_nameserver(ip) {
                    continue;
                }
                has_nameserver = true;
            }
        }
        filtered.push(line);
    }
    if !has_nameserver {
        return FALLBACK_RESOLV_CONF.to_string();
    }
    filtered.join("\n") + "\n"
}

/// Write a fresh container's entry script into its rootfs, at [`entry_script_path`].
/// The rootfs comes from a user's image, or a named container shared across jobs,
/// so its links resolve inside it, never on the node.
pub(crate) fn write_entry_script(
    rootfs: &Path,
    name: &str,
    content: &str,
) -> std::io::Result<PathBuf> {
    let root = crate::scratch::ScratchDir::open(rootfs)?;
    // The default workdir, which images such as scratch or distroless lack.
    crate::scratch::open_dir_in_root(&root, Path::new("tmp"), 0o1777)?;
    let dir = crate::scratch::open_dir_in_root(
        &root,
        Path::new(spur_core::container_mount::ENTRY_SCRIPT_DIR),
        0o755,
    )?;
    crate::scratch::write_scratch(
        &dir,
        name,
        content.as_bytes(),
        crate::scratch::ScratchOwner::Daemon,
        0o755,
    )
}

pub(crate) fn entry_script_path(name: &str) -> String {
    format!("{}/{name}", spur_core::container_mount::ENTRY_SCRIPT_DIR)
}

/// The image is the user's, so a link at resolv.conf is replaced, not written through.
fn write_resolv_conf(rootfs: &Path, content: &str) -> std::io::Result<()> {
    let root = crate::scratch::ScratchDir::open(rootfs)?;
    let etc = crate::scratch::open_dir_in_root(&root, Path::new("etc"), 0o755)?;
    crate::scratch::write_scratch(
        &etc,
        "resolv.conf",
        content.as_bytes(),
        crate::scratch::ScratchOwner::Daemon,
        0o644,
    )?;
    Ok(())
}

/// These become whole lines of passwd and group, where a line break or ':'
/// would let the job write entries of its own choosing.
fn passwd_field_is_safe(value: &str) -> bool {
    !value.chars().any(|c| c == ':' || c.is_control())
}

/// Add `line` to `etc/<name>` unless it already lists `account`. The file is
/// replaced rather than appended to, so a link the image left there is never followed.
fn add_account_line(
    etc: &crate::scratch::ScratchDir,
    name: &str,
    account: &str,
    line: &str,
) -> anyhow::Result<()> {
    let content = match crate::scratch::read_scratch(etc, name) {
        Ok(content) => String::from_utf8_lossy(&content).into_owned(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(error).with_context(|| format!("read the container's /etc/{name}"))
        }
    };
    if content
        .lines()
        .any(|existing| existing.starts_with(&format!("{account}:")))
    {
        return Ok(());
    }
    let mut updated = content;
    if !updated.is_empty() && !updated.ends_with('\n') {
        updated.push('\n');
    }
    updated.push_str(line);
    crate::scratch::write_scratch(
        etc,
        name,
        updated.as_bytes(),
        crate::scratch::ScratchOwner::Daemon,
        0o644,
    )
    .with_context(|| format!("write the container's /etc/{name}"))?;
    Ok(())
}

/// Inject DNS/NSS config into the container, skipping any the user already mounted.
pub fn mount_dns(rootfs: &Path, user_mounts: &[BindMount]) -> anyhow::Result<()> {
    let user_mounted = |target: &str| user_mounts.iter().any(|m| m.target == target);

    if !user_mounted("/etc/resolv.conf") {
        write_resolv_conf(rootfs, &build_container_resolv_conf())
            .unwrap_or_else(|e| warn!(error = %e, "failed to write container resolv.conf"));
    }

    for file in &["/etc/hosts", "/etc/nsswitch.conf"] {
        if !user_mounted(file) {
            let source = Path::new(file);
            if source.is_file() {
                bind_mount(rootfs, source, file, false).unwrap_or_else(|e| {
                    warn!(file, error = %e, "failed to mount DNS file");
                });
            }
        }
    }

    Ok(())
}

/// Map the host user into the container's /etc/passwd and /etc/group.
///
/// Only appends if the user doesn't already exist. Creates the home
/// directory inside the rootfs if it doesn't exist.
pub fn setup_shadow(rootfs: &Path, config: &ContainerConfig) -> anyhow::Result<()> {
    for (field, value) in [
        ("user name", &config.username),
        ("home directory", &config.home_dir),
    ] {
        if !passwd_field_is_safe(value) {
            bail!("container {field} {value:?} cannot appear in /etc/passwd");
        }
    }
    let etc = crate::scratch::ScratchDir::open(rootfs)
        .and_then(|root| crate::scratch::open_dir_in_root(&root, Path::new("etc"), 0o755))
        .context("open the container's /etc")?;
    let user = &config.username;
    add_account_line(
        &etc,
        "passwd",
        user,
        &format!(
            "{user}:x:{}:{}::{}:/bin/bash\n",
            config.uid, config.gid, config.home_dir
        ),
    )?;
    add_account_line(&etc, "group", user, &format!("{user}:x:{}:\n", config.gid))?;

    // Ensure home directory exists inside rootfs
    crate::scratch::ScratchDir::open(rootfs)
        .and_then(|root| {
            crate::scratch::open_mount_point(
                &root,
                Path::new(&config.home_dir),
                crate::scratch::MountPoint::Dir,
            )
        })
        .ok();

    Ok(())
}

/// Execute admin hooks, parse environ.d, process mounts.d.
///
/// Returns additional environment variables from hook and environ.d files.
/// Hooks can inject env vars by appending KEY=VALUE lines to the file at
/// $SPUR_HOOK_ENVIRON (also available as $ENROOT_ENVIRON for compatibility).
pub fn run_hooks(rootfs: &Path) -> anyhow::Result<HashMap<String, String>> {
    run_hooks_from(Path::new("/etc/spur/container.d"), rootfs)
}

const HOOK_ENVIRON: &str = ".spur_hook_environ";

fn run_hooks_from(container_d: &Path, rootfs: &Path) -> anyhow::Result<HashMap<String, String>> {
    let mut extra_env = HashMap::new();

    let hooks_dir = container_d.join("hooks.d");
    if hooks_dir.is_dir() {
        // Shared env file for hooks to write KEY=VALUE lines into. Root's hooks
        // open it by name, so it lives where only root can replace it.
        let host_tmp = crate::scratch::ScratchDir::open(&std::env::temp_dir())
            .context("open the host temp directory for the hook environment")?;
        let env_name = format!("{HOOK_ENVIRON}.{}", uuid::Uuid::new_v4().simple());
        crate::scratch::open_scratch_output(
            &host_tmp,
            &env_name,
            crate::scratch::ScratchOwner::Daemon,
        )
        .context("create the hook environment file")?;
        let hook_env_file = host_tmp.join(&env_name);

        if let Ok(mut entries) = std::fs::read_dir(&hooks_dir) {
            let mut scripts: Vec<PathBuf> = Vec::new();
            while let Some(Ok(entry)) = entries.next() {
                let path = entry.path();
                if path.extension().is_some_and(|e| e == "sh") {
                    scripts.push(path);
                }
            }
            scripts.sort();
            for script in scripts {
                debug!(hook = %script.display(), "running container hook");
                let status = std::process::Command::new("bash")
                    .arg(&script)
                    .env("ENROOT_ROOTFS", rootfs)
                    .env("ENROOT_PID", std::process::id().to_string())
                    .env("SPUR_HOOK_ENVIRON", &hook_env_file)
                    .env("ENROOT_ENVIRON", &hook_env_file)
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
                if let Err(e) = status {
                    warn!(hook = %script.display(), error = %e, "hook failed");
                }
            }
        }

        if let Ok(content) = crate::scratch::read_scratch(&host_tmp, &env_name) {
            for line in String::from_utf8_lossy(&content).lines() {
                let line = line.trim();
                if line.is_empty() || line.starts_with('#') {
                    continue;
                }
                if let Some((key, value)) = line.split_once('=') {
                    extra_env.insert(key.to_string(), value.to_string());
                }
            }
        }
        crate::scratch::unlink_scratch(&host_tmp, &env_name).ok();
    }

    // environ.d — parse KEY=VALUE lines and return them
    let environ_dir = container_d.join("environ.d");
    if environ_dir.is_dir() {
        if let Ok(mut entries) = std::fs::read_dir(&environ_dir) {
            let mut files: Vec<PathBuf> = Vec::new();
            while let Some(Ok(entry)) = entries.next() {
                let path = entry.path();
                if path.extension().is_some_and(|e| e == "env") {
                    files.push(path);
                }
            }
            files.sort();
            for file in files {
                if let Ok(content) = std::fs::read_to_string(&file) {
                    for line in content.lines() {
                        let line = line.trim();
                        if line.is_empty() || line.starts_with('#') {
                            continue;
                        }
                        if let Some((key, value)) = line.split_once('=') {
                            extra_env.insert(key.to_string(), value.to_string());
                        }
                    }
                }
            }
        }
    }

    // mounts.d — parse fstab-style "src dst" lines, mount with source-type detection
    let mounts_dir = container_d.join("mounts.d");
    if mounts_dir.is_dir() {
        if let Ok(mut entries) = std::fs::read_dir(&mounts_dir) {
            let mut files: Vec<PathBuf> = Vec::new();
            while let Some(Ok(entry)) = entries.next() {
                let path = entry.path();
                if path.extension().is_some_and(|e| e == "fstab") {
                    files.push(path);
                }
            }
            files.sort();
            for file in files {
                if let Ok(content) = std::fs::read_to_string(&file) {
                    for line in content.lines() {
                        let line = line.trim();
                        if line.is_empty() || line.starts_with('#') {
                            continue;
                        }
                        let parts: Vec<&str> = line.split_whitespace().collect();
                        if parts.len() >= 2 {
                            let src = Path::new(parts[0]);
                            let dst = parts[1];
                            if src.exists() {
                                bind_mount(rootfs, src, dst, false).unwrap_or_else(|e| {
                                    warn!(src = parts[0], dst, error = %e, "mounts.d entry failed");
                                });
                            }
                        }
                    }
                }
            }
        }
    }

    Ok(extra_env)
}

/// pivot_root into the container rootfs — stronger than chroot since the
/// old root is unmounted, preventing escape via open file descriptors.
pub fn pivot_into_rootfs(rootfs: &Path, workdir: &str) -> anyhow::Result<()> {
    // Make rootfs a mount point (required by pivot_root)
    nix::mount::mount(
        Some(rootfs),
        rootfs,
        None::<&str>,
        MsFlags::MS_BIND | MsFlags::MS_REC,
        None::<&str>,
    )
    .context("bind mount rootfs onto itself")?;

    std::env::set_current_dir(rootfs).context("chdir to rootfs")?;

    nix::unistd::pivot_root(".", ".").context("pivot_root")?;

    // Unmount old root (stacked on top of new root after pivot)
    nix::mount::umount2(".", nix::mount::MntFlags::MNT_DETACH)
        .context("umount old root after pivot")?;

    // Set working directory
    std::env::set_current_dir(workdir)
        .or_else(|_| std::env::set_current_dir("/"))
        .context("chdir to workdir after pivot")?;

    Ok(())
}

/// Drop root privileges. Must call setgroups before setgid before setuid,
/// since each step requires the privilege dropped by the next.
pub fn drop_privileges(uid: u32, gid: u32, supplementary_gids: &[u32]) -> anyhow::Result<()> {
    if uid == 0 {
        return Ok(());
    }

    let gids: Vec<nix::unistd::Gid> = supplementary_gids
        .iter()
        .map(|g| nix::unistd::Gid::from_raw(*g))
        .collect();
    nix::unistd::setgroups(&gids).context("setgroups")?;
    nix::unistd::setgid(nix::unistd::Gid::from_raw(gid)).context("setgid")?;
    nix::unistd::setuid(nix::unistd::Uid::from_raw(uid)).context("setuid")?;

    Ok(())
}

fn merge_supplementary_gids(mut gids: Vec<u32>, extra: &[u32]) -> Vec<u32> {
    for &g in extra {
        if g > 0 && !gids.contains(&g) {
            gids.push(g);
        }
    }
    gids.sort_unstable();
    gids.dedup();
    gids
}

/// Collect the user's supplementary group IDs (e.g. video, render) from the
/// host. Must be called before fork while host /etc/group is still accessible.
pub fn resolve_supplementary_gids(uid: u32, gid: u32) -> Vec<u32> {
    let mut gids = vec![gid];

    let username = nix::unistd::User::from_uid(nix::unistd::Uid::from_raw(uid))
        .ok()
        .flatten()
        .map(|u| u.name);

    if let Some(ref name) = username {
        if let Ok(content) = std::fs::read_to_string("/etc/group") {
            for line in content.lines() {
                let parts: Vec<&str> = line.split(':').collect();
                if parts.len() >= 4 {
                    let group_gid: u32 = parts[2].parse().unwrap_or(0);
                    let members: Vec<&str> = parts[3].split(',').collect();
                    if members.contains(&name.as_str()) && !gids.contains(&group_gid) {
                        gids.push(group_gid);
                    }
                }
            }
        }
    }

    gids
}

/// Set up a user namespace for non-root container operation.
///
/// Maps the calling user to root inside the namespace, giving
/// CAP_SYS_ADMIN for mounts and pivot_root. Supplementary groups are
/// inherited from the parent process by writing `"deny"` to
/// `/proc/self/setgroups` (the crun/podman `keep-groups` approach).
/// The groups show as `nobody` inside the container but the kernel
/// still honours them for permission checks on device nodes.
fn setup_user_namespace(uid: u32, gid: u32) -> anyhow::Result<()> {
    nix::sched::unshare(
        CloneFlags::CLONE_NEWUSER | CloneFlags::CLONE_NEWNS | CloneFlags::CLONE_NEWPID,
    )
    .context("unshare(CLONE_NEWUSER | CLONE_NEWNS | CLONE_NEWPID)")?;

    std::fs::write("/proc/self/uid_map", format!("0 {} 1\n", uid)).context("write uid_map")?;
    std::fs::write("/proc/self/setgroups", "deny").context("write setgroups deny")?;
    std::fs::write("/proc/self/gid_map", format!("0 {} 1\n", gid)).context("write gid_map")?;

    Ok(())
}

/// Make all mounts private so pivot_root works and mount/unmount events
/// don't propagate between the container and host.
fn set_mount_propagation_private() -> anyhow::Result<()> {
    nix::mount::mount(
        None::<&str>,
        "/",
        None::<&str>,
        MsFlags::MS_REC | MsFlags::MS_PRIVATE,
        None::<&str>,
    )
    .context("set mount propagation to private")
}

/// Fork to enter a new PID namespace. The child (PID 1 inside the
/// namespace) returns Ok(()); the parent waits for the child and exits.
fn fork_into_pid_namespace() -> anyhow::Result<()> {
    match unsafe { nix::unistd::fork().context("fork for PID namespace")? } {
        nix::unistd::ForkResult::Child => Ok(()),
        nix::unistd::ForkResult::Parent { child } => {
            let code = match nix::sys::wait::waitpid(child, None) {
                Ok(nix::sys::wait::WaitStatus::Exited(_, code)) => code,
                _ => 1,
            };
            std::process::exit(code);
        }
    }
}

/// Close all inherited file descriptors except stdin/stdout/stderr
/// and the given preserve_fd (the sync pipe).
///
/// Prevents gRPC sockets, other jobs' output files, etc. from leaking
/// into the container process.
pub fn close_inherited_fds(preserve_fd: RawFd) {
    let fd_dir = Path::new("/proc/self/fd");
    // Collect fds first — iterating /proc/self/fd holds a directory fd
    // that we must not close while the iterator is alive.
    let fds: Vec<RawFd> = std::fs::read_dir(fd_dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| entry.file_name().to_string_lossy().parse::<RawFd>().ok())
        .filter(|&fd| fd > 2 && fd != preserve_fd)
        .collect();
    for fd in fds {
        unsafe {
            libc::close(fd);
        }
    }
}

/// The main child-process function for container setup.
pub fn container_init(
    config: &ContainerConfig,
    rootfs: &Path,
) -> anyhow::Result<HashMap<String, String>> {
    let is_root = nix::unistd::geteuid().is_root();

    // Resolve supplementary GIDs while host /etc/group is still accessible.
    let mut supplementary_gids = resolve_supplementary_gids(config.uid, config.gid);
    if is_root {
        if let Some(ref plan) = config.device_plan {
            supplementary_gids =
                merge_supplementary_gids(supplementary_gids, &plan.additional_gids);
        }
    }

    if is_root {
        nix::sched::unshare(CloneFlags::CLONE_NEWNS | CloneFlags::CLONE_NEWPID)
            .context("unshare(CLONE_NEWNS | CLONE_NEWPID)")?;
    } else {
        setup_user_namespace(config.uid, config.gid)
            .context("rootless container setup failed while setting up user namespace")?;
    }

    set_mount_propagation_private()?;
    fork_into_pid_namespace()?;

    mount_filesystems(rootfs)?;

    // Registry-based device injection
    if let Some(ref plan) = config.device_plan {
        apply_container_device_plan(rootfs, plan);
    }

    setup_shadow(rootfs, config)?;
    mount_user_binds(rootfs, &config.mounts, config.withheld_socket.as_deref())?;
    mount_dns(rootfs, &config.mounts)?;

    if config.mount_home {
        mount_home(rootfs, &config.home_dir, config.withheld_socket.as_deref())?;
    }

    let hook_env = run_hooks(rootfs)?;

    let workdir = config.workdir.as_deref().unwrap_or("/tmp");
    pivot_into_rootfs(rootfs, workdir)?;

    if is_root {
        drop_privileges(config.uid, config.gid, &supplementary_gids)?;
    }

    let mut hook_env = hook_env;
    hook_env.insert(
        spur_core::native_mint::IN_CONTAINER_ENV.to_string(),
        "1".to_string(),
    );
    Ok(hook_env)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn named_containers_cannot_take_automatic_rootfs_names() {
        for name in ["job_7", "step_7_0", "docker://job_7"] {
            let error = validate_container_name(Some(name)).unwrap_err().to_string();
            assert!(
                error.contains("reserved for unnamed containers"),
                "{name}: {error}"
            );
        }
        for name in ["", ".", "..", "docker://", ".spur_write_test", ".hidden"] {
            let error = validate_container_name(Some(name)).unwrap_err().to_string();
            assert!(error.contains("must name a directory"), "{name:?}: {error}");
        }
        for name in ["job_07", "job7", "step_7", "my-image", "job_7_1"] {
            assert_eq!(named_rootfs_entry(name).unwrap(), name);
        }
    }

    #[test]
    fn automatic_rootfs_names_round_trip_through_cleanup_parsing() {
        for job_id in [1, 7, u32::MAX] {
            for base in [
                job_rootfs_base(job_id),
                step_rootfs_base(job_id, 0),
                step_rootfs_base(job_id, u32::MAX),
            ] {
                assert_eq!(
                    crate::spool_fs::canonical_rootfs_job_id(std::ffi::OsStr::new(&base)),
                    Some(job_id),
                    "{base}"
                );
                assert!(validate_container_name(Some(&base)).is_err(), "{base}");
            }
        }
    }

    #[test]
    fn setup_marks_only_unnamed_rootfs_before_populating_it() {
        let directory = tempfile::tempdir().unwrap();
        let cdir = directory.path().join("containers");
        let image = directory.path().join("missing.sqsh");
        let markers = cdir.join(crate::spool_fs::AUTOMATIC_MARKERS);
        assert!(setup_rootfs_under(&cdir, &image, "job_7", None).is_err());
        assert!(
            markers.join("job_7").is_file(),
            "marked even when extraction fails"
        );
        assert!(setup_rootfs_under(&cdir, &image, "job_8", Some("my-image")).is_err());
        assert!(!markers.join("my-image").exists() && !markers.join("job_8").exists());
        assert!(setup_rootfs_under(&cdir, &image, "job_9", Some("job_7")).is_err());
        assert!(!markers.join("job_9").exists());
    }

    #[test]
    fn a_failed_setup_never_marks_a_directory_that_already_existed() {
        let directory = tempfile::tempdir().unwrap();
        let cdir = directory.path().join("containers");
        let existing = cdir.join("job_7");
        std::fs::create_dir_all(&existing).unwrap();
        std::fs::write(existing.join("sentinel"), "keep").unwrap();
        let image = directory.path().join("missing.sqsh");
        assert!(setup_rootfs_under(&cdir, &image, "job_7", None).is_err());
        assert!(existing.join("sentinel").is_file());
        let marker = cdir.join(crate::spool_fs::AUTOMATIC_MARKERS).join("job_7");
        assert!(!marker.exists());
    }

    #[test]
    fn a_marker_names_the_inode_of_the_directory_setup_created() {
        use std::os::unix::fs::MetadataExt;
        let directory = tempfile::tempdir().unwrap();
        let cdir = directory.path().join("containers");
        let image = directory.path().join("missing.sqsh");
        assert!(setup_rootfs_under(&cdir, &image, "job_7", None).is_err());
        let marker = cdir.join(crate::spool_fs::AUTOMATIC_MARKERS).join("job_7");
        let inode = std::fs::metadata(cdir.join("job_7")).unwrap().ino();
        assert_eq!(std::fs::read_to_string(marker).unwrap(), inode.to_string());
    }

    #[test]
    fn a_marker_directory_with_the_wrong_mode_does_not_block_setup() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let cdir = directory.path().join("containers");
        let markers = cdir.join(crate::spool_fs::AUTOMATIC_MARKERS);
        std::fs::create_dir_all(&markers).unwrap();
        std::fs::set_permissions(&markers, std::fs::Permissions::from_mode(0o755)).unwrap();
        let error =
            setup_rootfs_under(&cdir, &directory.path().join("missing.sqsh"), "job_7", None)
                .unwrap_err();
        assert!(!format!("{error:#}").contains("mark"), "{error:#}");
        assert!(!markers.join("job_7").exists());
    }

    #[test]
    fn an_unnamed_rootfs_is_marked_even_when_the_container_dir_is_new() {
        let directory = tempfile::tempdir().unwrap();
        let cdir = directory.path().join("not-yet/containers");
        let created =
            crate::spool_fs::create_automatic_rootfs(&cdir, std::ffi::OsStr::new("job_7"));
        assert!(created.unwrap());
        assert!(cdir
            .join(crate::spool_fs::AUTOMATIC_MARKERS)
            .join("job_7")
            .is_file());
    }

    #[test]
    fn teardown_removes_the_marker_even_when_the_rootfs_is_already_gone() {
        let directory = tempfile::tempdir().unwrap();
        let cdir = directory.path();
        let markers = cdir.join(crate::spool_fs::AUTOMATIC_MARKERS);
        for name in ["job_1", "job_2"] {
            let created =
                crate::spool_fs::create_automatic_rootfs(cdir, std::ffi::OsStr::new(name));
            assert!(created.unwrap());
        }
        std::fs::remove_dir(cdir.join("job_2")).unwrap();
        cleanup_rootfs_under(cdir, "job_1", &RootfsMode::Extracted);
        cleanup_rootfs_under(cdir, "job_2", &RootfsMode::Extracted);
        assert!(!cdir.join("job_1").exists());
        assert!(!markers.join("job_1").exists() && !markers.join("job_2").exists());
    }

    #[test]
    fn a_linked_marker_directory_is_never_written_through() {
        let directory = tempfile::tempdir().unwrap();
        let cdir = directory.path().join("containers");
        let elsewhere = directory.path().join("elsewhere");
        std::fs::create_dir_all(&cdir).unwrap();
        std::fs::create_dir(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, cdir.join(crate::spool_fs::AUTOMATIC_MARKERS))
            .unwrap();
        assert!(
            crate::spool_fs::create_automatic_rootfs(&cdir, std::ffi::OsStr::new("job_7")).is_err()
        );
        assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);
    }

    #[test]
    fn an_entry_script_lands_where_the_container_runs_it() {
        use std::os::unix::fs::PermissionsExt;
        let rootfs = tempfile::tempdir().unwrap();

        let path = write_entry_script(rootfs.path(), "spur_job_7.sh", "#!/bin/bash\ntrue\n")
            .expect("write entry script");

        let inside = entry_script_path("spur_job_7.sh");
        assert_eq!(path, rootfs.path().join(inside.trim_start_matches('/')));
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "#!/bin/bash\ntrue\n"
        );
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755);
    }

    #[test]
    fn an_image_without_tmp_gets_one_for_the_default_workdir() {
        use std::os::unix::fs::PermissionsExt;
        let rootfs = tempfile::tempdir().unwrap();

        write_entry_script(rootfs.path(), "spur_job_7.sh", "x").expect("write entry script");

        let tmp = std::fs::metadata(rootfs.path().join("tmp")).unwrap();
        assert!(tmp.is_dir());
        assert_eq!(tmp.permissions().mode() & 0o7777, 0o1777);
    }

    #[test]
    fn an_entry_script_behind_a_linked_folder_stays_inside_the_image() {
        let rootfs = tempfile::tempdir().unwrap();
        // Not a tempdir: one under /tmp would resolve back through this very link.
        let elsewhere = Path::new("/spur-test-not-on-this-node");
        std::os::unix::fs::symlink(
            elsewhere,
            rootfs
                .path()
                .join(spur_core::container_mount::ENTRY_SCRIPT_DIR.trim_start_matches('/')),
        )
        .unwrap();

        write_entry_script(rootfs.path(), "spur_job_7.sh", "x").expect("write entry script");

        assert!(
            !elsewhere.exists(),
            "the link must resolve inside the image"
        );
        let inside = rootfs.path().join(elsewhere.strip_prefix("/").unwrap());
        assert_eq!(
            std::fs::read_to_string(inside.join("spur_job_7.sh")).unwrap(),
            "x"
        );
    }

    // A named container outlives the job that wrote to it, so anyone who ran in
    // it as root can leave a link at the next script's name.
    #[test]
    fn an_entry_script_replaces_a_link_planted_at_its_name() {
        let rootfs = tempfile::tempdir().unwrap();
        let host = tempfile::tempdir().unwrap();
        let target = host.path().join("profile.sh");
        std::fs::write(&target, "ORIGINAL").unwrap();
        let planted = rootfs
            .path()
            .join(entry_script_path("spur_job_7.sh").trim_start_matches('/'));
        std::fs::create_dir(planted.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&target, &planted).unwrap();

        let path = write_entry_script(rootfs.path(), "spur_job_7.sh", "#!/bin/bash\n")
            .expect("write entry script");

        assert_eq!(std::fs::read_to_string(&target).unwrap(), "ORIGINAL");
        assert!(std::fs::symlink_metadata(&path).unwrap().is_file());
    }
    use std::sync::{Mutex, MutexGuard};

    #[test]
    fn container_config_with_only_identity_fields_loads() {
        let cfg: ContainerConfig = serde_json::from_str(
            r#"{"image":"docker://alpine","uid":1000,"gid":1000,"username":"u","home_dir":"/home/u"}"#,
        )
        .expect("a launch.json container block missing optional fields must load");
        assert_eq!(cfg.image, "docker://alpine");
        assert_eq!((cfg.uid, cfg.gid), (1000, 1000));
        assert!(cfg.mounts.is_empty());
        assert!(cfg.device_plan.is_none());
        assert!(!cfg.readonly);
    }

    #[test]
    fn container_config_without_image_is_rejected() {
        let missing = serde_json::from_str::<ContainerConfig>(
            r#"{"uid":1000,"gid":1000,"username":"u","home_dir":"/home/u"}"#,
        );
        assert!(missing.is_err(), "the image must never silently default");
    }

    #[test]
    fn the_same_reference_is_the_same_image() {
        assert!(same_image("docker://alpine", "docker://alpine", 1000));
    }

    #[test]
    fn different_unresolvable_references_are_different_images() {
        assert!(!same_image("docker://alpine", "docker://ubuntu", 1000));
    }

    #[test]
    fn two_paths_to_one_squashfs_file_are_the_same_image() {
        let dir = tempfile::tempdir().unwrap();
        let image = dir.path().join("a.sqsh");
        std::fs::write(&image, b"x").unwrap();
        let link = dir.path().join("link.sqsh");
        std::os::unix::fs::symlink(&image, &link).unwrap();
        let other = dir.path().join("b.sqsh");
        std::fs::write(&other, b"x").unwrap();

        let (image, link, other) = (
            image.to_str().unwrap(),
            link.to_str().unwrap(),
            other.to_str().unwrap(),
        );
        assert!(same_image(image, link, 1000));
        assert!(!same_image(image, other, 1000));
    }

    /// Serialize tests that mutate `SPUR_IMAGE_DIR` (or any process-global
    /// env var). Cargo runs tests in parallel within a binary, so without
    /// a lock these races produce intermittent CI failures.
    fn env_lock() -> MutexGuard<'static, ()> {
        static LOCK: Mutex<()> = Mutex::new(());
        LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    // --- Credential mint socket ---

    fn test_config(uid: u32) -> ContainerConfig {
        ContainerConfig {
            image: "test".into(),
            mounts: vec![],
            workdir: None,
            name: None,
            readonly: false,
            mount_home: false,
            remap_root: false,
            gpu_devices: vec![],
            environment: HashMap::new(),
            container_env: HashMap::new(),
            entrypoint: None,
            uid,
            gid: uid,
            username: "alice".into(),
            home_dir: "/home/alice".into(),
            withheld_socket: None,
            device_plan: None,
        }
    }

    /// Run `maybe_bind_auth_socket` with a socket at `<tempdir>/auth.sock`.
    fn with_auth_socket<T>(f: impl FnOnce(&Path) -> T) -> T {
        let _guard = env_lock();
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("auth.sock");
        std::fs::write(&socket, b"").unwrap();
        let prev = std::env::var_os(spur_core::native_mint::AUTH_SOCKET_ENV);
        std::env::set_var(spur_core::native_mint::AUTH_SOCKET_ENV, &socket);
        let out = f(dir.path());
        match prev {
            Some(v) => std::env::set_var(spur_core::native_mint::AUTH_SOCKET_ENV, v),
            None => std::env::remove_var(spur_core::native_mint::AUTH_SOCKET_ENV),
        }
        out
    }

    fn auth_socket_mounts(uid: u32, granted: bool) -> Vec<BindMount> {
        with_auth_socket(|_| {
            let mut cfg = test_config(uid);
            maybe_bind_auth_socket(&mut cfg, "cluster", false, granted).unwrap();
            cfg.mounts
        })
    }

    #[test]
    fn auth_socket_is_bound_for_a_non_root_container_that_asked_for_it() {
        let mounts = auth_socket_mounts(1000, true);
        assert_eq!(mounts.len(), 1);
        assert!(mounts[0].target.ends_with("auth.sock"));
        assert_eq!(mounts[0].source, MountFrom::Host(mounts[0].target.clone()));
    }

    /// Run `f` with `$SPUR_AUTH_SOCKET` pointing at `socket`, which need not exist.
    fn with_socket_env<T>(socket: &Path, f: impl FnOnce() -> T) -> T {
        let _guard = env_lock();
        let prev = std::env::var_os(spur_core::native_mint::AUTH_SOCKET_ENV);
        std::env::set_var(spur_core::native_mint::AUTH_SOCKET_ENV, socket);
        let out = f();
        match prev {
            Some(v) => std::env::set_var(spur_core::native_mint::AUTH_SOCKET_ENV, v),
            None => std::env::remove_var(spur_core::native_mint::AUTH_SOCKET_ENV),
        }
        out
    }

    #[test]
    fn a_granted_container_on_a_node_without_the_socket_fails_the_launch() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("auth.sock");
        let mut cfg = test_config(1000);
        let err = with_socket_env(&missing, || {
            maybe_bind_auth_socket(&mut cfg, "cluster", false, true)
        })
        .unwrap_err();
        assert!(err.to_string().contains("spurauthd"), "{err}");
        assert!(cfg.mounts.is_empty());
    }

    #[test]
    fn a_granted_container_that_cannot_get_the_socket_fails_and_still_refuses_an_exposing_mount() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("auth.sock");
        std::fs::write(&socket, b"").unwrap();
        let exposing = |cfg: &mut ContainerConfig| {
            cfg.mounts.push(BindMount {
                source: MountFrom::Host(dir.path().display().to_string()),
                target: "/mnt".into(),
                readonly: false,
            });
        };
        // uid 0 without root jobs, and an empty cluster id: the grant cannot be honored.
        let mut root = test_config(0);
        let mut empty = test_config(1000);
        let mut plain_root = test_config(0);
        let (root_err, empty_err, plain_err) = with_socket_env(&socket, || {
            exposing(&mut root);
            exposing(&mut empty);
            (
                maybe_bind_auth_socket(&mut root, "cluster", false, true).unwrap_err(),
                maybe_bind_auth_socket(&mut empty, "", false, true).unwrap_err(),
                maybe_bind_auth_socket(&mut plain_root, "cluster", false, true).unwrap_err(),
            )
        });
        assert!(root_err.to_string().contains("would expose"), "{root_err}");
        assert!(
            empty_err.to_string().contains("would expose"),
            "{empty_err}"
        );
        assert!(
            plain_err.to_string().contains("cannot be honored"),
            "{plain_err}"
        );
    }

    #[test]
    fn an_absent_socket_is_compared_through_its_symlinked_directory() {
        // `<tmp>/run` is a symlink to `<tmp>/var/run`, like /run -> /var/run; the
        // socket is not there, but a mount of the real directory must still be refused.
        let tmp = tempfile::tempdir().unwrap();
        let real_run = tmp.path().join("var/run");
        std::fs::create_dir_all(real_run.join("spur")).unwrap();
        std::os::unix::fs::symlink(&real_run, tmp.path().join("run")).unwrap();
        let socket = tmp.path().join("run/spur/c/auth.sock");
        let mut cfg = test_config(1000);
        cfg.mounts.push(BindMount {
            source: MountFrom::Host(real_run.join("spur").display().to_string()),
            target: "/mnt".into(),
            readonly: false,
        });
        let err = with_socket_env(&socket, || {
            maybe_bind_auth_socket(&mut cfg, "cluster", false, false)
        })
        .unwrap_err();
        assert!(err.to_string().contains("would expose"), "{err}");
        assert_eq!(cfg.withheld_socket, None, "a refused plan records nothing");
        let canonical = canonical_socket_path(&socket);
        assert_eq!(
            canonical,
            std::fs::canonicalize(&real_run)
                .unwrap()
                .join("spur/c/auth.sock")
        );
    }

    #[test]
    fn auth_socket_is_not_bound_unless_asked_for() {
        assert!(auth_socket_mounts(1000, false).is_empty());
    }

    #[test]
    fn root_does_not_get_the_auth_socket_unless_root_jobs_are_allowed() {
        with_auth_socket(|_| {
            let mut cfg = test_config(0);
            assert!(maybe_bind_auth_socket(&mut cfg, "cluster", false, true).is_err());
            assert!(cfg.mounts.is_empty());
            maybe_bind_auth_socket(&mut cfg, "cluster", true, true).unwrap();
            assert_eq!(cfg.mounts.len(), 1);
        });
    }

    fn ungranted_with_user_mount(source: impl Fn(&Path) -> PathBuf) -> anyhow::Result<()> {
        with_auth_socket(|dir| {
            let src = source(dir).display().to_string();
            let mut cfg = test_config(1000);
            cfg.mounts = vec![BindMount {
                source: MountFrom::Host(src.clone()),
                target: src,
                readonly: true,
            }];
            maybe_bind_auth_socket(&mut cfg, "cluster", false, false)
        })
    }

    #[test]
    fn an_ungranted_auth_socket_refuses_a_mount_of_the_socket() {
        let err = ungranted_with_user_mount(|d| d.join("auth.sock")).unwrap_err();
        assert!(err.to_string().contains("credential socket"), "{err}");
    }

    #[test]
    fn an_ungranted_auth_socket_refuses_a_mount_of_its_directory() {
        assert!(ungranted_with_user_mount(|d| d.to_path_buf()).is_err());
        assert!(ungranted_with_user_mount(|_| PathBuf::from("/")).is_err());
    }

    #[test]
    fn an_ungranted_auth_socket_allows_unrelated_mounts() {
        assert!(ungranted_with_user_mount(|d| d.join("other")).is_ok());
    }

    fn ungranted_with_home(
        home: impl Fn(&Path) -> PathBuf,
        mount_home: bool,
    ) -> anyhow::Result<()> {
        with_auth_socket(|dir| {
            let mut cfg = test_config(1000);
            cfg.mount_home = mount_home;
            cfg.home_dir = home(dir).display().to_string();
            maybe_bind_auth_socket(&mut cfg, "cluster", false, false)
        })
    }

    #[test]
    fn an_ungranted_auth_socket_refuses_a_home_mount_that_holds_it() {
        let err = ungranted_with_home(|d| d.to_path_buf(), true).unwrap_err();
        assert!(err.to_string().contains("credential socket"), "{err}");
        assert!(ungranted_with_home(|_| PathBuf::from("/"), true).is_err());
    }

    #[test]
    fn an_ungranted_auth_socket_ignores_a_home_that_is_not_mounted() {
        assert!(ungranted_with_home(|d| d.to_path_buf(), false).is_ok());
        assert!(ungranted_with_home(|d| d.join("other"), true).is_ok());
    }

    #[test]
    fn an_ungranted_container_withholds_the_socket_at_mount_time() {
        let cfg = with_auth_socket(|dir| {
            let mut cfg = test_config(1000);
            maybe_bind_auth_socket(&mut cfg, "cluster", false, false).unwrap();
            assert_eq!(
                cfg.withheld_socket.as_deref(),
                Some(
                    std::fs::canonicalize(dir.join("auth.sock"))
                        .unwrap()
                        .as_path()
                )
            );
            cfg
        });
        let granted = with_auth_socket(|_| {
            let mut cfg = test_config(1000);
            maybe_bind_auth_socket(&mut cfg, "cluster", false, true).unwrap();
            cfg
        });
        assert!(cfg.withheld_socket.is_some());
        assert!(granted.withheld_socket.is_none());
    }

    #[test]
    fn a_source_swapped_to_the_socket_after_validation_is_refused_when_bound() {
        with_auth_socket(|dir| {
            let mut cfg = test_config(1000);
            let benign = dir.join("benign");
            std::fs::create_dir(&benign).unwrap();
            let link = dir.join("link");
            std::os::unix::fs::symlink(&benign, &link).unwrap();
            cfg.mounts = vec![BindMount {
                source: MountFrom::Host(link.display().to_string()),
                target: "/data".into(),
                readonly: false,
            }];
            maybe_bind_auth_socket(&mut cfg, "cluster", false, false).unwrap();

            std::fs::remove_file(&link).unwrap();
            std::os::unix::fs::symlink(dir, &link).unwrap();

            let rootfs = tempfile::tempdir().unwrap();
            let err = mount_user_binds(rootfs.path(), &cfg.mounts, cfg.withheld_socket.as_deref())
                .unwrap_err();
            assert!(format!("{err:#}").contains("credential socket"), "{err:#}");
        });
    }

    #[test]
    fn home_mount_is_refused_at_mount_time_when_it_resolves_to_the_socket_dir() {
        with_auth_socket(|dir| {
            let mut cfg = test_config(1000);
            maybe_bind_auth_socket(&mut cfg, "cluster", false, false).unwrap();
            let rootfs = tempfile::tempdir().unwrap();
            let err = mount_home(
                rootfs.path(),
                &dir.display().to_string(),
                cfg.withheld_socket.as_deref(),
            )
            .unwrap_err();
            assert!(format!("{err:#}").contains("credential socket"), "{err:#}");
        });
    }

    // --- Mount parsing ---

    fn mounts(values: &[&str]) -> anyhow::Result<Vec<BindMount>> {
        parse_mounts(&values.iter().map(|v| v.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn a_comma_list_becomes_one_bind_per_entry() {
        let parsed = mounts(&["/data:/data,/scratch:/scratch:ro,/models:/models"]).unwrap();
        let summary: Vec<_> = parsed
            .iter()
            .map(|m| (&m.source, m.target.as_str(), m.readonly))
            .collect();
        let host = |p: &str| MountFrom::Host(p.into());
        assert_eq!(
            summary,
            vec![
                (&host("/data"), "/data", false),
                (&host("/scratch"), "/scratch", true),
                (&host("/models"), "/models", false),
            ]
        );
    }

    #[test]
    fn a_tmpfs_entry_carries_its_size() {
        let parsed = mounts(&["tmpfs:/cache:size=64M"]).unwrap();
        assert_eq!(parsed[0].target, "/cache");
        assert_eq!(
            parsed[0].source,
            MountFrom::Tmpfs {
                size_bytes: Some(64 << 20)
            }
        );
        assert_eq!(tmpfs_options(Some(64 << 20)), "mode=1777,size=67108864");
        assert_eq!(tmpfs_options(None), "mode=1777");
    }

    #[test]
    fn one_bad_entry_fails_the_set_and_is_named() {
        for (values, named) in [
            (&["/a:/a,/b:/b,nocolon"][..], "nocolon"),
            (&["/a:/a", "/src:/dst:z"][..], "/src:/dst:z"),
            (&["pvc:claim:/data:ro"][..], "pvc:claim:/data:ro"),
        ] {
            let err = format!("{:#}", mounts(values).unwrap_err());
            assert!(
                err.contains(&format!("'{named}'")),
                "{values:?} gave: {err}"
            );
        }
    }

    #[test]
    fn a_missing_bind_source_fails_and_names_the_mount() {
        let rootfs = tempfile::tempdir().unwrap();
        let missing = rootfs.path().join("no-such-dir");
        let user_mounts = vec![BindMount {
            source: MountFrom::Host(missing.display().to_string()),
            target: "/data".into(),
            readonly: false,
        }];
        let err = format!(
            "{:#}",
            mount_user_binds(rootfs.path(), &user_mounts, None).unwrap_err()
        );
        assert!(
            err.contains(&format!("{}:/data", missing.display())),
            "{err}"
        );
        assert!(err.contains("does not exist"), "{err}");
    }

    fn entry_guard(rootfs: &Path, target: &str) -> anyhow::Result<()> {
        let point = mount_point_in(rootfs, target, crate::scratch::MountPoint::Dir)?;
        refuse_if_hides_entry_script(rootfs, &point, target)
    }

    fn assert_hides_entry_script(rootfs: &Path, target: &str) {
        let err = format!("{:#}", entry_guard(rootfs, target).unwrap_err());
        assert!(err.contains("entry script"), "{target} gave: {err}");
    }

    #[test]
    fn a_link_to_the_entry_script_directory_cannot_take_a_mount() {
        let rootfs = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink("/.spur", rootfs.path().join("alias")).unwrap();
        std::os::unix::fs::symlink("alias", rootfs.path().join("alias2")).unwrap();

        assert_hides_entry_script(rootfs.path(), "/.spur");
        assert_hides_entry_script(rootfs.path(), "/alias");
        assert_hides_entry_script(rootfs.path(), "/alias2");
    }

    #[test]
    fn a_mount_over_where_the_entry_script_directory_leads_is_refused() {
        let rootfs = tempfile::tempdir().unwrap();
        std::fs::create_dir(rootfs.path().join("tmp")).unwrap();
        std::os::unix::fs::symlink("/tmp", rootfs.path().join(".spur")).unwrap();

        assert_hides_entry_script(rootfs.path(), "/tmp");
    }

    #[test]
    fn a_mount_over_the_root_or_a_link_to_it_is_refused() {
        let rootfs = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink("/", rootfs.path().join("up")).unwrap();

        assert_hides_entry_script(rootfs.path(), "/up");
    }

    #[test]
    fn a_mount_elsewhere_is_left_alone() {
        let rootfs = tempfile::tempdir().unwrap();
        std::fs::create_dir(rootfs.path().join("data")).unwrap();
        std::os::unix::fs::symlink("/data", rootfs.path().join("alias")).unwrap();

        for target in ["/cache", "/data", "/alias", "/data/nested"] {
            entry_guard(rootfs.path(), target).unwrap_or_else(|e| panic!("{target}: {e:#}"));
        }
    }

    #[test]
    fn a_home_that_lands_on_the_entry_script_directory_is_not_refused_for_it() {
        let rootfs = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let inside = rootfs.path().join(home.path().strip_prefix("/").unwrap());
        std::fs::create_dir_all(inside.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink("/.spur", &inside).unwrap();

        match mount_home(rootfs.path(), &home.path().display().to_string(), None) {
            Ok(()) => nix::mount::umount(&rootfs.path().join(".spur")).unwrap(),
            Err(e) => assert!(!format!("{e:#}").contains("entry script"), "{e:#}"),
        }
    }

    #[test]
    fn a_bind_mount_keeps_the_serialized_shape_it_had_before_tmpfs() {
        let old = r#"{"source":"/data","target":"/data","readonly":true}"#;
        let m: BindMount = serde_json::from_str(old).unwrap();
        assert_eq!(m.source, MountFrom::Host("/data".into()));
        assert_eq!(serde_json::to_string(&m).unwrap(), old);

        let tmpfs = mounts(&["tmpfs:/c:size=4096"]).unwrap().remove(0);
        let back: BindMount =
            serde_json::from_str(&serde_json::to_string(&tmpfs).unwrap()).unwrap();
        assert_eq!(back.source, tmpfs.source);
    }

    // --- Image resolution ---

    #[test]
    fn test_resolve_image_not_found() {
        let err = resolve_image("nonexistent-image-xyz", None, None).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("not found"),
            "expected 'not found', got: {}",
            msg
        );
        assert!(
            msg.contains("spur image import"),
            "should suggest 'spur image import', got: {}",
            msg
        );
    }

    #[test]
    fn test_resolve_image_absolute_path_not_found() {
        let err = resolve_image("/nonexistent/path/to/image.sqsh", None, None).unwrap_err();
        assert!(err.to_string().contains("not found"));
    }

    #[test]
    fn test_resolve_image_docker_uri_not_imported() {
        let err = resolve_image("docker://ubuntu:22.04", None, None).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("not found"));
        assert!(msg.contains("spur image import"));
    }

    #[test]
    fn test_resolve_image_error_includes_directory() {
        // Regression: error message now shows which directory was searched.
        // Makes it obvious when CLI and agent use different directories.
        let err = resolve_image("missing-image", None, None).unwrap_err();
        let msg = err.to_string();
        // Error must tell user where we looked.
        assert!(
            msg.contains('/'),
            "error must include the directory searched, got: {}",
            msg
        );
    }

    #[test]
    fn test_image_dir_default_without_env() {
        // Regression: agent used hardcoded /var/spool/spur/images ignoring env.
        // Without SPUR_IMAGE_DIR the function must return the system default.
        let _guard = env_lock();
        let prev = std::env::var_os("SPUR_IMAGE_DIR");
        std::env::remove_var("SPUR_IMAGE_DIR");
        let dir = image_dir();
        if let Some(v) = prev {
            std::env::set_var("SPUR_IMAGE_DIR", v);
        }
        assert!(
            dir.to_str().unwrap().contains("spur"),
            "default image_dir must be under a spur path, got: {}",
            dir.display()
        );
    }

    #[test]
    fn test_image_dir_respects_spur_image_dir_env() {
        // Regression: CLI used SPUR_IMAGE_DIR but agent did not.
        // Both must use the same env var so images imported by non-root users
        // (to e.g. ~/.spur/images) are found by the agent.
        let _guard = env_lock();
        let prev = std::env::var_os("SPUR_IMAGE_DIR");
        std::env::set_var("SPUR_IMAGE_DIR", "/custom/image/store");
        let dir = image_dir();
        match prev {
            Some(v) => std::env::set_var("SPUR_IMAGE_DIR", v),
            None => std::env::remove_var("SPUR_IMAGE_DIR"),
        }
        assert_eq!(
            dir,
            std::path::PathBuf::from("/custom/image/store"),
            "SPUR_IMAGE_DIR env var must override the default image directory"
        );
    }

    #[test]
    fn test_image_dirs_for_job_no_user_falls_back() {
        let dirs = image_dirs_for_job(None, None);
        assert!(
            !dirs.is_empty(),
            "image_dirs_for_job(None, None) must return at least one directory"
        );
    }

    // --- search submitting user's personal image store ---
    //
    // Regression: spurd previously only searched `/var/spool/spur/images`.
    // When a user imported an image to `~/.spur/images` (no sudo),
    // dispatch failed with "image not found".
    //
    // These tests use the pure `compose_image_dirs` to exercise the
    // composition logic with synthetic paths, plus an end-to-end test
    // that creates a real on-disk fixture and verifies `resolve_image`
    // finds it.

    #[test]
    fn test_compose_image_dirs_includes_existing_user_home_dir() {
        // Regression core: when the job's user has ~/.spur/images, it's
        // added to the search path.
        let user_home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(user_home.path().join(".spur/images")).unwrap();

        let dirs = compose_image_dirs(
            None,
            Path::new("/__spur_test_no_such_dir__"), // system_dir doesn't exist
            Some(user_home.path()),
            None,
        );

        let expected = user_home.path().join(".spur/images");
        assert!(
            dirs.contains(&expected),
            "user .spur/images must be in dirs, got: {:?}",
            dirs
        );
    }

    #[test]
    fn test_compose_image_dirs_skips_user_home_when_no_images_dir() {
        // If the user's home exists but they haven't created .spur/images,
        // don't pollute the search list.
        let user_home = tempfile::tempdir().unwrap();
        // Note: NOT creating .spur/images

        let dirs = compose_image_dirs(
            None,
            Path::new("/__spur_test_no_such_dir__"),
            Some(user_home.path()),
            None,
        );

        let unexpected = user_home.path().join(".spur/images");
        assert!(
            !dirs.contains(&unexpected),
            "non-existent user dir must not be in list, got: {:?}",
            dirs
        );
    }

    #[test]
    fn test_compose_image_dirs_dedupes_user_home_against_agent_home() {
        // If the agent and the job user share the same HOME (e.g. agent
        // running as the user), don't list .spur/images twice.
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join(".spur/images")).unwrap();

        let dirs = compose_image_dirs(
            None,
            Path::new("/__spur_test_no_such_dir__"),
            Some(home.path()),
            Some(home.path()),
        );

        let expected = home.path().join(".spur/images");
        let count = dirs.iter().filter(|d| **d == expected).count();
        assert_eq!(count, 1, "must dedupe identical user/agent homes");
    }

    #[test]
    fn test_compose_image_dirs_env_override_takes_precedence() {
        let env_dir = tempfile::tempdir().unwrap();
        let user_home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(user_home.path().join(".spur/images")).unwrap();

        let dirs = compose_image_dirs(
            Some(env_dir.path()),
            Path::new("/__spur_test_no_such_dir__"),
            Some(user_home.path()),
            None,
        );

        assert_eq!(
            dirs[0],
            env_dir.path().to_path_buf(),
            "env override must be first"
        );
    }

    #[test]
    fn test_compose_image_dirs_empty_falls_back_to_system() {
        // No env, no system dir, no user homes -> still get one entry
        // (the placeholder system dir) for error-message purposes.
        let dirs = compose_image_dirs(None, Path::new("/__spur_test_no_such_dir__"), None, None);
        assert_eq!(
            dirs,
            vec![PathBuf::from("/__spur_test_no_such_dir__")],
            "must fall back to system_dir even when nothing exists"
        );
    }

    #[test]
    fn test_resolve_job_user_home_for_current_uid() {
        // Proves the passwd lookup path works for a real uid. The current
        // process's uid must be resolvable.
        let uid = nix::unistd::Uid::current().as_raw();
        let home = resolve_job_user_home(None, Some(uid));
        assert!(home.is_some(), "current uid must resolve via passwd");
        let home = home.unwrap();
        assert!(home.is_absolute(), "home must be an absolute path");
    }

    #[test]
    fn test_resolve_job_user_home_invalid_uid_returns_none() {
        // A uid almost certainly absent from any passwd database.
        let home = resolve_job_user_home(None, Some(0xFFFF_FFFE));
        assert!(home.is_none(), "bogus uid must return None");
    }

    #[test]
    fn test_resolve_image_finds_image_in_user_home_dir() {
        // End-to-end regression: when the user's .spur/images
        // contains an image, resolve_image must find it via the
        // job_user_home path.
        //
        // Threads the synthetic home through compose_image_dirs by setting
        // SPUR_IMAGE_DIR. (The real production path goes uid -> passwd ->
        // home; that is covered separately by
        // test_resolve_job_user_home_for_current_uid +
        // test_compose_image_dirs_includes_existing_user_home_dir.)
        let images_dir = tempfile::tempdir().unwrap();
        // Stored under the canonical stem, matching how `spur image import`
        // names files (registry+repository+tag).
        let image_path = images_dir.path().join(format!(
            "{}.sqsh",
            spur_net::oci::image_file_stem("myimage")
        ));
        std::fs::write(&image_path, b"fake squashfs").unwrap();

        // Use SPUR_IMAGE_DIR to inject a known dir into the search path.
        // env_lock() serializes against other env-mutating tests in this
        // module, since cargo runs tests in parallel within a binary.
        let _guard = env_lock();
        let prev = std::env::var_os("SPUR_IMAGE_DIR");
        std::env::set_var("SPUR_IMAGE_DIR", images_dir.path());

        let result = resolve_image("myimage", None, None);

        // Restore env before asserting.
        match prev {
            Some(v) => std::env::set_var("SPUR_IMAGE_DIR", v),
            None => std::env::remove_var("SPUR_IMAGE_DIR"),
        }

        let resolved = result.expect("resolve_image must find myimage.sqsh");
        assert_eq!(resolved, image_path);
    }

    #[test]
    fn test_resolve_image_cross_form_reference() {
        let images_dir = tempfile::tempdir().unwrap();
        // Import under one form...
        let image_path = images_dir.path().join(format!(
            "{}.sqsh",
            spur_net::oci::image_file_stem("docker://busybox:latest")
        ));
        std::fs::write(&image_path, b"fake squashfs").unwrap();

        let _guard = env_lock();
        let prev = std::env::var_os("SPUR_IMAGE_DIR");
        std::env::set_var("SPUR_IMAGE_DIR", images_dir.path());

        // ...resolve under a different equivalent form.
        let result = resolve_image("busybox", None, None);

        match prev {
            Some(v) => std::env::set_var("SPUR_IMAGE_DIR", v),
            None => std::env::remove_var("SPUR_IMAGE_DIR"),
        }

        let resolved = result.expect(
            "resolve_image('busybox') must find image imported as 'docker://busybox:latest'",
        );
        assert_eq!(resolved, image_path);
    }

    // --- create_mount_target: source-type detection ---

    #[test]
    fn test_create_mount_target_file() {
        let rootfs = tempfile::tempdir().unwrap();
        let source = tempfile::NamedTempFile::new().unwrap();
        create_mount_target(rootfs.path(), "/etc/resolv.conf", source.path()).unwrap();
        let target = rootfs.path().join("etc/resolv.conf");
        assert!(target.exists(), "target file must exist");
        assert!(target.is_file(), "target must be a file, not directory");
    }

    #[test]
    fn test_create_mount_target_directory() {
        let rootfs = tempfile::tempdir().unwrap();
        let source = tempfile::tempdir().unwrap();
        create_mount_target(rootfs.path(), "/mnt/data", source.path()).unwrap();
        let target = rootfs.path().join("mnt/data");
        assert!(target.exists(), "target dir must exist");
        assert!(target.is_dir(), "target must be a directory, not file");
    }

    #[test]
    fn test_create_mount_target_nested_file() {
        let rootfs = tempfile::tempdir().unwrap();
        let source = tempfile::NamedTempFile::new().unwrap();
        create_mount_target(rootfs.path(), "/deep/nested/path/file.conf", source.path()).unwrap();
        let target = rootfs.path().join("deep/nested/path/file.conf");
        assert!(
            target.is_file(),
            "deeply nested file target must be created"
        );
    }

    #[test]
    fn test_create_mount_target_fifo() {
        let rootfs = tempfile::tempdir().unwrap();
        let source_dir = tempfile::tempdir().unwrap();
        let source = source_dir.path().join("pipe");
        nix::unistd::mkfifo(
            &source,
            nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
        )
        .unwrap();

        create_mount_target(rootfs.path(), "/dev/pipe", &source).unwrap();
        let target = rootfs.path().join("dev/pipe");
        assert!(target.exists(), "target file must exist for fifo source");
        assert!(target.is_file(), "target must be a file, not directory");
    }

    #[test]
    fn test_create_mount_target_symlink() {
        let rootfs = tempfile::tempdir().unwrap();
        let source_dir = tempfile::tempdir().unwrap();
        let target_file = source_dir.path().join("real");
        std::fs::write(&target_file, "data").unwrap();
        let source = source_dir.path().join("link");
        std::os::unix::fs::symlink(&target_file, &source).unwrap();

        create_mount_target(rootfs.path(), "/dev/link", &source).unwrap();
        let target = rootfs.path().join("dev/link");
        assert!(target.exists(), "target file must exist for symlink source");
        assert!(target.is_file(), "target must be a file, not directory");
    }

    // The image is the user's, so its links are followed as the container will
    // see them: inside the rootfs, never out to the host.
    #[test]
    fn a_mount_target_behind_an_image_link_stays_inside_the_image() {
        let rootfs = tempfile::tempdir().unwrap();
        let source = tempfile::tempdir().unwrap();
        // Not a tempdir: on a runner whose TMPDIR is under /mnt it would loop back here.
        let elsewhere = Path::new("/spur-test-not-on-this-node");
        std::os::unix::fs::symlink(elsewhere, rootfs.path().join("mnt")).unwrap();

        create_mount_target(rootfs.path(), "/mnt/data", source.path()).unwrap();

        assert!(
            !elsewhere.exists(),
            "the link must resolve inside the image"
        );
        let inside = rootfs.path().join(elsewhere.strip_prefix("/").unwrap());
        assert!(inside.join("data").is_dir());
    }

    #[test]
    fn a_file_mount_target_behind_an_image_link_stays_inside_the_image() {
        let rootfs = tempfile::tempdir().unwrap();
        let host = tempfile::tempdir().unwrap();
        let target = host.path().join("nologin");
        std::fs::create_dir(rootfs.path().join("etc")).unwrap();
        std::os::unix::fs::symlink(&target, rootfs.path().join("etc/hosts")).unwrap();
        let source = tempfile::NamedTempFile::new().unwrap();

        create_mount_target(rootfs.path(), "/etc/hosts", source.path()).unwrap();

        assert!(!target.exists(), "no file may appear where the link points");
        assert!(rootfs
            .path()
            .join(target.strip_prefix("/").unwrap())
            .is_file());
    }

    #[test]
    fn a_mount_target_cannot_climb_out_of_the_rootfs() {
        let parent = tempfile::tempdir().unwrap();
        let rootfs = parent.path().join("rootfs");
        std::fs::create_dir(&rootfs).unwrap();
        let source = tempfile::tempdir().unwrap();

        create_mount_target(&rootfs, "/../escape", source.path()).unwrap();

        assert!(!parent.path().join("escape").exists());
        assert!(rootfs.join("escape").is_dir());
    }

    // Merged-/usr images reach /lib, /bin and /sbin through relative links, which
    // mounts beneath them must keep following.
    #[test]
    fn a_mount_target_follows_the_images_own_relative_links() {
        let rootfs = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(rootfs.path().join("usr/lib")).unwrap();
        std::os::unix::fs::symlink("usr/lib", rootfs.path().join("lib")).unwrap();
        let source = tempfile::tempdir().unwrap();

        create_mount_target(rootfs.path(), "/lib/modules", source.path()).unwrap();

        assert!(rootfs.path().join("usr/lib/modules").is_dir());
    }

    #[test]
    fn a_folder_that_was_not_just_mounted_is_refused() {
        let rootfs = tempfile::tempdir().unwrap();
        std::fs::create_dir(rootfs.path().join("dev")).unwrap();
        let root = crate::scratch::ScratchDir::open(rootfs.path()).unwrap();

        assert!(open_fresh_mount(&root, "dev").is_err());
    }

    #[test]
    fn pseudo_filesystem_dirs_are_never_prepared_through_a_link() {
        let rootfs = tempfile::tempdir().unwrap();
        let host = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(host.path(), rootfs.path().join("run")).unwrap();

        assert!(prepare_pseudo_fs_dirs(rootfs.path()).is_err());
        assert_eq!(std::fs::read_dir(host.path()).unwrap().count(), 0);
    }

    #[test]
    fn pseudo_filesystem_dirs_are_created_when_the_image_lacks_them() {
        let rootfs = tempfile::tempdir().unwrap();
        prepare_pseudo_fs_dirs(rootfs.path()).unwrap();
        for dir in ["dev", "proc", "sys", "run"] {
            assert!(rootfs.path().join(dir).is_dir(), "{dir}");
        }
    }

    #[test]
    fn resolv_conf_replaces_a_link_in_the_image() {
        let rootfs = tempfile::tempdir().unwrap();
        let host = tempfile::tempdir().unwrap();
        let host_file = host.path().join("shadow");
        std::fs::write(&host_file, "ORIGINAL").unwrap();
        std::fs::create_dir(rootfs.path().join("etc")).unwrap();
        std::os::unix::fs::symlink(&host_file, rootfs.path().join("etc/resolv.conf")).unwrap();

        write_resolv_conf(rootfs.path(), "nameserver 10.0.0.1\n").unwrap();

        assert_eq!(std::fs::read_to_string(&host_file).unwrap(), "ORIGINAL");
        assert_eq!(
            std::fs::read_to_string(rootfs.path().join("etc/resolv.conf")).unwrap(),
            "nameserver 10.0.0.1\n"
        );
    }

    // Hooks run as root and open their env file by name, so it must sit where
    // the job's user cannot swap it for a link, which the rootfs is not.
    #[test]
    fn the_hook_environ_file_lives_outside_the_rootfs() {
        let container_d = tempfile::tempdir().unwrap();
        std::fs::create_dir(container_d.path().join("hooks.d")).unwrap();
        std::fs::write(
            container_d.path().join("hooks.d/10-env.sh"),
            "echo FOO=bar >> \"$SPUR_HOOK_ENVIRON\"\n\
             echo SEEN=$SPUR_HOOK_ENVIRON >> \"$SPUR_HOOK_ENVIRON\"\n",
        )
        .unwrap();
        let rootfs = tempfile::tempdir().unwrap();
        let host = tempfile::tempdir().unwrap();
        let host_file = host.path().join("shadow");
        std::fs::write(&host_file, "ORIGINAL").unwrap();
        std::fs::create_dir(rootfs.path().join("tmp")).unwrap();
        std::os::unix::fs::symlink(&host_file, rootfs.path().join("tmp/.spur_hook_environ"))
            .unwrap();

        let env = run_hooks_from(container_d.path(), rootfs.path()).unwrap();

        assert_eq!(env.get("FOO").map(String::as_str), Some("bar"));
        let seen = Path::new(&env["SEEN"]);
        assert!(!seen.starts_with(rootfs.path()), "{}", seen.display());
        assert!(!seen.exists(), "the env file is removed once read");
        assert_eq!(std::fs::read_to_string(&host_file).unwrap(), "ORIGINAL");
    }

    fn shadow_config(username: &str, home_dir: &str) -> ContainerConfig {
        ContainerConfig {
            image: "test".into(),
            mounts: vec![],
            workdir: None,
            name: None,
            readonly: false,
            mount_home: false,
            remap_root: false,
            gpu_devices: vec![],
            environment: HashMap::new(),
            container_env: HashMap::new(),
            entrypoint: None,
            uid: 1000,
            gid: 1000,
            username: username.into(),
            home_dir: home_dir.into(),
            withheld_socket: None,
            device_plan: None,
        }
    }

    #[test]
    fn account_files_are_never_appended_through_a_link() {
        let rootfs = tempfile::tempdir().unwrap();
        let host = tempfile::tempdir().unwrap();
        let host_passwd = host.path().join("passwd");
        std::fs::write(&host_passwd, "root:x:0:0:root:/root:/bin/bash\n").unwrap();
        std::fs::create_dir(rootfs.path().join("etc")).unwrap();
        std::os::unix::fs::symlink(&host_passwd, rootfs.path().join("etc/passwd")).unwrap();

        assert!(setup_shadow(rootfs.path(), &shadow_config("alice", "/home/alice")).is_err());
        assert_eq!(
            std::fs::read_to_string(&host_passwd).unwrap(),
            "root:x:0:0:root:/root:/bin/bash\n"
        );
    }

    #[test]
    fn account_lines_behind_a_linked_etc_stay_inside_the_image() {
        let root_line = "root:x:0:0:root:/root:/bin/bash\n";
        let rootfs = tempfile::tempdir().unwrap();
        let host = tempfile::tempdir().unwrap();
        std::fs::write(host.path().join("passwd"), root_line).unwrap();
        let inside = rootfs.path().join(host.path().strip_prefix("/").unwrap());
        std::fs::create_dir_all(&inside).unwrap();
        std::fs::write(inside.join("passwd"), root_line).unwrap();
        std::os::unix::fs::symlink(host.path(), rootfs.path().join("etc")).unwrap();

        setup_shadow(rootfs.path(), &shadow_config("alice", "/home/alice")).unwrap();

        let passwd = std::fs::read_to_string(inside.join("passwd")).unwrap();
        assert!(passwd.contains("alice:x:1000:1000"), "{passwd}");
        assert_eq!(
            std::fs::read_to_string(host.path().join("passwd")).unwrap(),
            root_line
        );
    }

    #[test]
    fn a_fifo_at_the_images_passwd_stops_the_container_without_blocking() {
        let rootfs = tempfile::tempdir().unwrap();
        let etc = rootfs.path().join("etc");
        std::fs::create_dir(&etc).unwrap();
        let passwd = etc.join("passwd");
        nix::unistd::mkfifo(&passwd, nix::sys::stat::Mode::from_bits_truncate(0o644)).unwrap();

        assert!(setup_shadow(rootfs.path(), &shadow_config("alice", "/home/alice")).is_err());
    }

    // These become whole lines of passwd and group, so a line break in them
    // would let the job write accounts of its own choosing.
    #[test]
    fn a_home_dir_that_would_break_the_passwd_line_is_rejected() {
        let rootfs = tempfile::tempdir().unwrap();
        let etc = rootfs.path().join("etc");
        std::fs::create_dir(&etc).unwrap();
        std::fs::write(etc.join("passwd"), "root:x:0:0:root:/root:/bin/bash\n").unwrap();
        let home = "/home/alice\nevil::0:0::/root:/bin/bash";

        assert!(setup_shadow(rootfs.path(), &shadow_config("alice", home)).is_err());
        assert_eq!(
            std::fs::read_to_string(etc.join("passwd")).unwrap(),
            "root:x:0:0:root:/root:/bin/bash\n"
        );
    }

    #[test]
    fn passwd_fields_cannot_carry_a_line_break_or_a_separator() {
        assert!(passwd_field_is_safe("/home/alice"));
        assert!(!passwd_field_is_safe("/home/alice\nevil"));
        assert!(!passwd_field_is_safe("/home/a:b"));
    }

    // --- setup_shadow ---

    #[test]
    fn test_setup_shadow_creates_user_entry() {
        let rootfs = tempfile::tempdir().unwrap();
        let etc = rootfs.path().join("etc");
        std::fs::create_dir_all(&etc).unwrap();
        std::fs::write(etc.join("passwd"), "root:x:0:0:root:/root:/bin/bash\n").unwrap();
        std::fs::write(etc.join("group"), "root:x:0:\n").unwrap();

        let config = ContainerConfig {
            image: "test".into(),
            mounts: vec![],
            workdir: None,
            name: None,
            readonly: false,
            mount_home: false,
            remap_root: false,
            gpu_devices: vec![],
            environment: HashMap::new(),
            container_env: HashMap::new(),
            entrypoint: None,
            uid: 1000,
            gid: 1000,
            username: "alice".into(),
            home_dir: "/home/alice".into(),
            withheld_socket: None,
            device_plan: None,
        };
        setup_shadow(rootfs.path(), &config).unwrap();

        let passwd = std::fs::read_to_string(etc.join("passwd")).unwrap();
        assert!(passwd.contains("alice:x:1000:1000::/home/alice:/bin/bash"));

        let group = std::fs::read_to_string(etc.join("group")).unwrap();
        assert!(group.contains("alice:x:1000:"));

        assert!(rootfs.path().join("home/alice").is_dir());
    }

    #[test]
    fn test_setup_shadow_idempotent() {
        let rootfs = tempfile::tempdir().unwrap();
        let etc = rootfs.path().join("etc");
        std::fs::create_dir_all(&etc).unwrap();
        std::fs::write(
            etc.join("passwd"),
            "alice:x:1000:1000::/home/alice:/bin/bash\n",
        )
        .unwrap();
        std::fs::write(etc.join("group"), "alice:x:1000:\n").unwrap();

        let config = ContainerConfig {
            image: "test".into(),
            mounts: vec![],
            workdir: None,
            name: None,
            readonly: false,
            mount_home: false,
            remap_root: false,
            gpu_devices: vec![],
            environment: HashMap::new(),
            container_env: HashMap::new(),
            entrypoint: None,
            uid: 1000,
            gid: 1000,
            username: "alice".into(),
            home_dir: "/home/alice".into(),
            withheld_socket: None,
            device_plan: None,
        };
        setup_shadow(rootfs.path(), &config).unwrap();

        let passwd = std::fs::read_to_string(etc.join("passwd")).unwrap();
        assert_eq!(
            passwd.lines().filter(|l| l.starts_with("alice:")).count(),
            1,
            "should not duplicate user entry"
        );
    }

    // --- build_container_resolv_conf ---

    #[test]
    fn test_build_container_resolv_conf_not_empty() {
        let contents = build_container_resolv_conf();
        assert!(!contents.is_empty(), "resolv.conf must not be empty");
    }

    #[test]
    fn test_is_loopback_nameserver() {
        assert!(is_loopback_nameserver("127.0.0.1"));
        assert!(is_loopback_nameserver("127.0.0.53"));
        assert!(is_loopback_nameserver("127.0.1.1"));
        assert!(is_loopback_nameserver("::1"));
        assert!(!is_loopback_nameserver("8.8.8.8"));
        assert!(!is_loopback_nameserver("1.1.1.1"));
        assert!(!is_loopback_nameserver("203.0.113.1"));
    }

    #[test]
    fn test_merge_supplementary_gids() {
        assert_eq!(
            merge_supplementary_gids(vec![1000], &[44, 109]),
            vec![44, 109, 1000]
        );
        assert_eq!(
            merge_supplementary_gids(vec![1000, 44], &[44, 109]),
            vec![44, 109, 1000]
        );
    }

    // --- resolve_supplementary_gids ---

    #[test]
    fn test_resolve_supplementary_gids_includes_primary() {
        let gids = resolve_supplementary_gids(1000, 1000);
        assert!(
            gids.contains(&1000),
            "must include the primary GID, got: {:?}",
            gids
        );
    }

    // --- drop_privileges ---

    #[test]
    fn test_drop_privileges_noop_for_root() {
        assert!(drop_privileges(0, 0, &[]).is_ok());
    }

    // --- Cleanup ---

    #[test]
    fn test_cleanup_rootfs_nonexistent() {
        // Should not panic when cleaning up a rootfs that doesn't exist
        cleanup_rootfs(&job_rootfs_base(999999), &RootfsMode::Extracted);
        cleanup_rootfs(&job_rootfs_base(999998), &RootfsMode::Overlay);
    }

    #[test]
    fn step_and_job_rootfs_bases_never_overlap() {
        // A step must never resolve to a batch job's rootfs dir, and the naming
        // must not depend on id arithmetic that could overflow or alias.
        assert_ne!(job_rootfs_base(1), step_rootfs_base(1, 0));
        assert_ne!(job_rootfs_base(10000), step_rootfs_base(1, 0));
        // Distinct steps of a job never collide, including large step ids that a
        // `job_id * 10000 + step_id` scheme would have wrapped or aliased.
        assert_ne!(step_rootfs_base(1, 0), step_rootfs_base(1, 10000));
        assert_ne!(step_rootfs_base(1, 2), step_rootfs_base(2, 1));
        // No batch job id maps onto a step base regardless of magnitude.
        for job in [0u32, 1, 42, 429_500, u32::MAX] {
            assert!(!job_rootfs_base(job).starts_with("step_"));
        }
    }

    // --- run_hooks ---

    #[test]
    fn test_run_hooks_returns_empty_when_no_dirs() {
        let rootfs = tempfile::tempdir().unwrap();
        let env = run_hooks(rootfs.path()).unwrap();
        assert!(env.is_empty());
    }

    #[test]
    fn test_build_container_resolv_conf_strips_loopback() {
        let contents = build_container_resolv_conf();
        for line in contents.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with("nameserver") {
                if let Some(ip) = trimmed.split_whitespace().nth(1) {
                    assert!(
                        !is_loopback_nameserver(ip),
                        "loopback nameserver {ip} leaked into container resolv.conf"
                    );
                }
            }
        }
        assert!(
            contents.contains("nameserver"),
            "container resolv.conf has no nameservers at all: {contents}"
        );
    }

    #[test]
    fn test_mount_dns_skips_user_mounted_resolv_conf() {
        let rootfs = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(rootfs.path().join("etc")).unwrap();
        let sentinel = "# user-provided resolv.conf\nnameserver 9.9.9.9\n";
        std::fs::write(rootfs.path().join("etc/resolv.conf"), sentinel).unwrap();

        let user_mounts = vec![BindMount {
            source: MountFrom::Host("/dev/null".into()),
            target: "/etc/resolv.conf".into(),
            readonly: false,
        }];
        mount_dns(rootfs.path(), &user_mounts).unwrap();

        let after = std::fs::read_to_string(rootfs.path().join("etc/resolv.conf")).unwrap();
        assert_eq!(
            after, sentinel,
            "mount_dns overwrote user-mounted resolv.conf"
        );
    }

    #[test]
    fn test_close_inherited_fds_preserves_target() {
        use std::os::unix::io::AsRawFd;

        fn fd_is_open(fd: RawFd) -> bool {
            unsafe { libc::fcntl(fd, libc::F_GETFD) != -1 }
        }

        // Run in a forked child so we don't close the test runner's fds
        match unsafe { nix::unistd::fork().unwrap() } {
            nix::unistd::ForkResult::Child => {
                let f1 = std::fs::File::open("/dev/null").unwrap();
                let f2 = std::fs::File::open("/dev/null").unwrap();
                let preserve = std::fs::File::open("/dev/null").unwrap();
                let preserve_fd = preserve.as_raw_fd();
                let f1_fd = f1.as_raw_fd();
                let f2_fd = f2.as_raw_fd();

                std::mem::forget(f1);
                std::mem::forget(f2);
                std::mem::forget(preserve);

                close_inherited_fds(preserve_fd);

                let preserved_ok = fd_is_open(preserve_fd);
                let f1_closed = !fd_is_open(f1_fd);
                let f2_closed = !fd_is_open(f2_fd);

                if preserved_ok && f1_closed && f2_closed {
                    std::process::exit(0);
                } else {
                    std::process::exit(1);
                }
            }
            nix::unistd::ForkResult::Parent { child } => {
                let status = nix::sys::wait::waitpid(child, None).unwrap();
                assert!(
                    matches!(status, nix::sys::wait::WaitStatus::Exited(_, 0)),
                    "close_inherited_fds did not preserve/close correctly: {:?}",
                    status
                );
            }
        }
    }
}
