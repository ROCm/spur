// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use nix::errno::Errno;
use nix::fcntl::{openat, openat2, renameat2, AtFlags, OFlag, OpenHow, RenameFlags, ResolveFlag};
use nix::mount::{umount2, MntFlags};
use nix::sys::stat::{fchmod, fstatat, mkdirat, Mode};
use nix::unistd::{fchown, geteuid, unlinkat, UnlinkatFlags};
use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fs::{File, Metadata};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Once, OnceLock, Weak};
use std::time::{Duration, Instant};

// A rootfs moved here frees its job's path at once; `:` never occurs in a container name.
pub(crate) const TRASH_NAME: &str = "spur:trash";
// Bounds descriptors held by one walk; a deeper user tree is kept, not deleted.
pub(crate) const MAX_SPOOL_DEPTH: usize = 256;
const READ_CHUNK: usize = 1024;
const MAX_RESCANS: u8 = 2;
const COMPLETION_BUDGET: Duration = Duration::from_secs(60);
const MAX_UNMOUNT_ROUNDS: usize = 4;

/// Opens a root (spool, cgroup or session), following symlinks in its path; nothing beneath it is followed.
pub(crate) fn open_directory(path: &Path) -> io::Result<File> {
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC)
        .open(path)
}

#[derive(Debug)]
struct Kept(&'static str);

impl std::fmt::Display for Kept {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for Kept {}

const CHANGED: &str = "changed since discovery";
const UNMOUNT_FAILED: &str = "a mount beneath it could not be unmounted";
const TOO_DEEP: &str = "deeper than the traversal limit";

/// When a walk must stop: a time budget, an agent shutdown, or neither.
#[derive(Clone, Default)]
pub(crate) struct Bound {
    deadline: Option<Instant>,
    stop: Option<Arc<AtomicBool>>,
}

impl Bound {
    pub(crate) fn until(deadline: Instant) -> Self {
        Self {
            deadline: Some(deadline),
            stop: None,
        }
    }

    pub(crate) fn until_stopped(stop: Arc<AtomicBool>) -> Self {
        Self {
            deadline: None,
            stop: Some(stop),
        }
    }

    fn check(&self) -> io::Result<()> {
        if self
            .deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            return Err(budget_exhausted());
        }
        if self
            .stop
            .as_ref()
            .is_some_and(|stop| stop.load(Ordering::Relaxed))
        {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                Kept("stopped for agent shutdown"),
            ));
        }
        Ok(())
    }
}

pub(crate) fn budget_exhausted() -> io::Error {
    io::Error::new(
        io::ErrorKind::TimedOut,
        Kept("cleanup time budget exhausted"),
    )
}

/// Why an entry was kept rather than deleted, for the rare cases an admin must clean by hand.
pub(crate) fn kept_reason(error: &io::Error) -> Option<&'static str> {
    match error.raw_os_error() {
        Some(libc::EXDEV) => Some("contains a mount point, not crossed"),
        _ => error
            .get_ref()
            .and_then(|inner| inner.downcast_ref::<Kept>())
            .map(|kept| kept.0),
    }
}

pub(crate) fn open_child(parent: &File, name: &OsStr, flags: OFlag) -> io::Result<File> {
    if name.is_empty() || name == OsStr::new("..") || name.as_bytes().contains(&b'/') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a direct spool entry",
        ));
    }
    let result = openat2(
        parent,
        name,
        OpenHow::new()
            .flags(flags | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW)
            .resolve(
                ResolveFlag::RESOLVE_BENEATH
                    | ResolveFlag::RESOLVE_NO_SYMLINKS
                    | ResolveFlag::RESOLVE_NO_XDEV,
            ),
    );
    match result {
        Ok(entry) => Ok(entry.into()),
        Err(error) if unsupported_openat2(error) => {
            static FALLBACK: Once = Once::new();
            FALLBACK.call_once(
                || tracing::debug!(%error, "openat2 unavailable; using openat with mount checks"),
            );
            let entry: File = openat(
                parent,
                name,
                flags | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW,
                Mode::empty(),
            )?
            .into();
            // Device IDs do not distinguish bind mounts of the same filesystem.
            if mount_id(parent)? != mount_id(&entry)? {
                return Err(io::Error::from_raw_os_error(libc::EXDEV));
            }
            Ok(entry)
        }
        Err(error) => Err(error.into()),
    }
}

fn unsupported_openat2(error: nix::errno::Errno) -> bool {
    matches!(
        error,
        nix::errno::Errno::ENOSYS | nix::errno::Errno::EPERM | nix::errno::Errno::EINVAL
    )
}

fn mount_id(file: &File) -> io::Result<u64> {
    let info = std::fs::read_to_string(format!("/proc/self/fdinfo/{}", file.as_raw_fd()))?;
    info.lines()
        .find_map(|line| line.strip_prefix("mnt_id:"))
        .and_then(|value| value.trim().parse().ok())
        .ok_or_else(|| io::Error::other("cannot establish spool entry mount identity"))
}

pub(crate) fn directory_names(directory: &File) -> io::Result<Vec<OsString>> {
    read_names(directory, usize::MAX)
}

fn read_names(directory: &File, limit: usize) -> io::Result<Vec<OsString>> {
    // A dup shares the directory offset; each read needs its own cursor.
    let cursor = open_child(
        directory,
        OsStr::new("."),
        OFlag::O_RDONLY | OFlag::O_DIRECTORY,
    )?;
    let mut directory = nix::dir::Dir::from_fd(cursor.into())?;
    directory
        .iter()
        .filter_map(|entry| match entry {
            Ok(entry) if matches!(entry.file_name().to_bytes(), b"." | b"..") => None,
            Ok(entry) => Some(Ok(
                OsStr::from_bytes(entry.file_name().to_bytes()).to_owned()
            )),
            Err(error) => Some(Err(error.into())),
        })
        .take(limit)
        .collect()
}

pub(crate) fn job_spool_name(job_id: u32) -> OsString {
    OsString::from(format!("job{job_id}"))
}

/// One line of a mountinfo file.
pub(crate) struct Mount {
    pub(crate) id: u64,
    pub(crate) device: String,
    pub(crate) root: PathBuf,
    pub(crate) point: PathBuf,
    pub(crate) kind: String,
    propagation: Vec<String>,
}

/// Mounts listed in a mountinfo file; a missing file lists none.
pub(crate) fn read_mounts(path: &Path) -> io::Result<Vec<Mount>> {
    let info = match std::fs::read_to_string(path) {
        Ok(info) => info,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    Ok(info.lines().filter_map(parse_mount_line).collect())
}

fn parse_mount_line(line: &str) -> Option<Mount> {
    let (left, right) = line.split_once(" - ")?;
    let fields: Vec<_> = left.split(' ').collect();
    Some(Mount {
        id: fields.first()?.parse().ok()?,
        device: (*fields.get(2)?).to_owned(),
        root: PathBuf::from(unescape_mount_path(fields.get(3)?)),
        point: PathBuf::from(unescape_mount_path(fields.get(4)?)),
        kind: right.split(' ').next()?.to_owned(),
        propagation: fields
            .get(6..)?
            .iter()
            .map(|field| (*field).to_owned())
            .collect(),
    })
}

pub(crate) fn overlay_cleanup_available(base: &File) -> io::Result<bool> {
    overlay_cleanup_available_with_mountinfo(base, Path::new("/proc/self/mountinfo"))
}

fn overlay_cleanup_available_with_mountinfo(base: &File, mountinfo: &Path) -> io::Result<bool> {
    let id = mount_id(base)?;
    let mounts = read_mounts(mountinfo)?;
    let parent = mounts
        .iter()
        .find(|mount| mount.id == id)
        .ok_or_else(|| io::Error::other("container parent mount is absent from mountinfo"))?;
    if !parent.propagation.is_empty() {
        return Ok(false);
    }
    let _clone = clone_mount(base)?;
    // Invalid descriptors and an empty path probe syscall admission without touching live mounts.
    match move_mount_descriptors(-1, -1) {
        Err(error) if error.raw_os_error() == Some(libc::EBADF) => {}
        Err(error) => return Err(error),
        Ok(()) => return Err(io::Error::other("unexpected mount capability probe result")),
    }
    match umount2("", MntFlags::UMOUNT_NOFOLLOW) {
        Err(Errno::ENOENT) => Ok(true),
        Err(error) => Err(error.into()),
        Ok(()) => Err(io::Error::other(
            "unexpected unmount capability probe result",
        )),
    }
}

fn unescape_mount_path(point: &str) -> String {
    point
        .replace("\\040", " ")
        .replace("\\011", "\t")
        .replace("\\012", "\n")
        .replace("\\134", "\\")
}

fn verify_root(root: &File) -> io::Result<()> {
    let metadata = root.metadata()?;
    if metadata.uid() != nix::unistd::geteuid().as_raw() || metadata.mode() & 0o022 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "spool root must be daemon-owned and not writable by group or others",
        ));
    }
    Ok(())
}

pub(crate) fn canonical_job_id(name: &OsStr) -> Option<u32> {
    let name = name.to_str()?;
    let id = name.strip_prefix("job")?.parse::<u32>().ok()?;
    (id > 0 && name == format!("job{id}")).then_some(id)
}

/// Job id of an unnamed container rootfs: `job_<N>` (a job) or `step_<N>_<M>` (a step).
pub(crate) fn canonical_rootfs_job_id(name: &OsStr) -> Option<u32> {
    let name = name.to_str()?;
    let canonical = |s: &str| s.parse::<u32>().ok().filter(|n| s == n.to_string());
    if let Some(job) = name.strip_prefix("job_") {
        return canonical(job).filter(|id| *id > 0);
    }
    let (job, step) = name.strip_prefix("step_")?.split_once('_')?;
    canonical(step)?;
    canonical(job).filter(|id| *id > 0)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum SpoolKind {
    /// `job<N>` under a spool root: the job script and step output.
    Spool,
    /// `job_<N>` or `step_<N>_<M>` under the container root: an unnamed container rootfs.
    Rootfs,
}

impl SpoolKind {
    fn job_id(self, name: &OsStr) -> Option<u32> {
        match self {
            Self::Spool => canonical_job_id(name),
            Self::Rootfs => canonical_rootfs_job_id(name),
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Spool => "job spool",
            Self::Rootfs => "container rootfs",
        }
    }
}

pub(crate) struct SpoolRoot {
    pub(crate) path: PathBuf,
    real_path: PathBuf,
    directory: File,
    retirement_owner: Option<Arc<File>>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Unmounted {
    pub(crate) count: usize,
    /// Whether a mount sat on the entry itself, so the directory underneath is a new identity.
    pub(crate) base: bool,
    underlying: Option<Arc<File>>,
}

struct MountTarget {
    parent: File,
    name: OsString,
    point: PathBuf,
    target: File,
    underlying: Arc<File>,
    identity: (u64, u64),
    mount_id: u64,
}

impl MountTarget {
    fn open(root: &File, relative: &Path, mount: &Mount) -> io::Result<Option<Self>> {
        let parent_path = relative
            .parent()
            .ok_or_else(|| io::Error::other(Kept(CHANGED)))?;
        let name = relative
            .file_name()
            .ok_or_else(|| io::Error::other(Kept(CHANGED)))?;
        let parent = open_mount_parent(root, parent_path)?;
        let target = raw_mount_directory(&parent, name)?;
        if mount_id(&target)? != mount.id {
            return Ok(None);
        }
        let underlying = pin_underlying_directory(&parent, name)?;
        Ok(Some(Self {
            identity: inode_identity(&target.metadata()?),
            parent,
            name: name.to_owned(),
            point: mount.point.clone(),
            target,
            underlying,
            mount_id: mount.id,
        }))
    }

    fn check(&self) -> io::Result<()> {
        let parent_path = std::fs::read_link(format!("/proc/self/fd/{}", self.parent.as_raw_fd()))?;
        let target_path = std::fs::read_link(format!("/proc/self/fd/{}", self.target.as_raw_fd()))?;
        if Some(parent_path.as_path()) != self.point.parent() || target_path != self.point {
            return Err(io::Error::other(Kept(CHANGED)));
        }
        let target = raw_mount_directory(&self.parent, &self.name)?;
        if inode_identity(&target.metadata()?) != self.identity
            || mount_id(&target)? != self.mount_id
        {
            return Err(io::Error::other(Kept(CHANGED)));
        }
        Ok(())
    }

    fn unmount(self, trash: &SpoolRoot) -> io::Result<()> {
        self.check()?;
        self.detach_and_unmount(trash)
    }

    fn detach_and_unmount(self, trash: &SpoolRoot) -> io::Result<()> {
        let stage = MountStage::new(trash)?;
        move_pinned_mount(&self.target, &stage.directory)?;
        // Non-lazy unmount rejects our own target descriptor; its new parent is owner-only.
        drop(self.target);
        if let Err(error) = stage.unmount() {
            if let Err(restore) = stage.restore(&self.parent, &self.name, &self.underlying) {
                tracing::error!(mount = %self.point.display(), stage = %stage.path.display(), %restore,
                    "could not restore a busy rootfs mount; kept it mounted in the private stage");
            }
            return Err(error);
        }
        Ok(())
    }
}

struct MountStage {
    parent: File,
    directory: File,
    name: OsString,
    path: PathBuf,
}

impl MountStage {
    fn new(trash: &SpoolRoot) -> io::Result<Self> {
        static SEQUENCE: AtomicU64 = AtomicU64::new(0);
        verify_root(&trash.directory)?;
        if trash.directory.metadata()?.mode() & 0o077 != 0 {
            return Err(io::Error::other(Kept(CHANGED)));
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let name = OsString::from(format!(
            ".unmount.{now}.{}",
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        mkdirat(&trash.directory, name.as_os_str(), Mode::S_IRWXU)?;
        let directory = open_child(&trash.directory, &name, OFlag::O_PATH | OFlag::O_DIRECTORY)?;
        Ok(Self {
            parent: trash.directory.try_clone()?,
            directory,
            path: trash.real_path.join(&name),
            name,
        })
    }

    fn unmount(&self) -> io::Result<()> {
        let path =
            PathBuf::from(format!("/proc/self/fd/{}", self.parent.as_raw_fd())).join(&self.name);
        umount2(&path, MntFlags::UMOUNT_NOFOLLOW).map_err(Into::into)
    }

    fn restore(&self, parent: &File, name: &OsStr, underlying: &File) -> io::Result<()> {
        let uncovered = raw_mount_directory(parent, name)?;
        if !same_identity(&uncovered.metadata()?, &underlying.metadata()?)
            || mount_id(&uncovered)? != mount_id(parent)?
        {
            return Err(io::Error::other(Kept(CHANGED)));
        }
        let mounted = raw_mount_directory(&self.parent, &self.name)?;
        move_pinned_mount(&mounted, &uncovered)
    }
}

impl Drop for MountStage {
    fn drop(&mut self) {
        let _ = unlinkat(
            &self.parent,
            self.name.as_os_str(),
            UnlinkatFlags::RemoveDir,
        );
    }
}

fn move_pinned_mount(source: &File, destination: &File) -> io::Result<()> {
    move_mount_descriptors(source.as_raw_fd(), destination.as_raw_fd())
}

fn move_mount_descriptors(
    source: std::os::fd::RawFd,
    destination: std::os::fd::RawFd,
) -> io::Result<()> {
    const MOVE_MOUNT_F_EMPTY_PATH: libc::c_uint = 0x4;
    const MOVE_MOUNT_T_EMPTY_PATH: libc::c_uint = 0x40;
    let result = unsafe {
        libc::syscall(
            libc::SYS_move_mount,
            source,
            c"".as_ptr(),
            destination,
            c"".as_ptr(),
            MOVE_MOUNT_F_EMPTY_PATH | MOVE_MOUNT_T_EMPTY_PATH,
        )
    };
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn raw_mount_directory(parent: &File, name: &OsStr) -> io::Result<File> {
    Ok(openat(
        parent,
        name,
        OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
        Mode::empty(),
    )?
    .into())
}

fn open_mount_parent(root: &File, relative: &Path) -> io::Result<File> {
    let mut directory = root.try_clone()?;
    for component in relative.components() {
        let std::path::Component::Normal(name) = component else {
            return Err(io::Error::other(Kept(CHANGED)));
        };
        directory = raw_mount_directory(&directory, name)?;
    }
    Ok(directory)
}

fn pin_underlying_directory(parent: &File, name: &OsStr) -> io::Result<Arc<File>> {
    // A nonrecursive clone omits child mounts, exposing the covered inode without unmounting it.
    let clone = clone_mount(parent)?;
    let pin = Arc::new(open_child(
        &clone,
        name,
        OFlag::O_PATH | OFlag::O_DIRECTORY,
    )?);
    let mut pins = ownership_pin_registry()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    pins.retain(|pin| pin.strong_count() != 0);
    pins.push(Arc::downgrade(&pin));
    Ok(pin)
}

fn ownership_pin_registry() -> &'static Mutex<Vec<Weak<File>>> {
    static PINS: OnceLock<Mutex<Vec<Weak<File>>>> = OnceLock::new();
    PINS.get_or_init(Mutex::default)
}

pub(crate) fn rootfs_ownership_pins() -> Vec<Arc<File>> {
    let mut pins = ownership_pin_registry()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let mut held = Vec::new();
    pins.retain(|pin| match pin.upgrade() {
        Some(pin) => {
            held.push(pin);
            true
        }
        None => false,
    });
    held
}

pub(crate) fn clone_mount(directory: &File) -> io::Result<File> {
    const OPEN_TREE_CLONE: libc::c_uint = 1;
    let descriptor = unsafe {
        libc::syscall(
            libc::SYS_open_tree,
            directory.as_raw_fd(),
            c"".as_ptr(),
            libc::AT_EMPTY_PATH as libc::c_uint | OPEN_TREE_CLONE | libc::O_CLOEXEC as libc::c_uint,
        )
    };
    if descriptor < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_fd(descriptor as std::os::fd::RawFd) })
}

#[derive(Clone, Debug)]
pub(crate) struct JobSpool {
    pub(crate) job_id: u32,
    pub(crate) kind: SpoolKind,
    name: OsString,
    metadata: Metadata,
    roots: Vec<(u64, u64)>,
    top_mount_id: Option<u64>,
    // A rebound mount can keep its visible inode while changing the directory it covers.
    base_pin: Option<Arc<File>>,
    pub(crate) private_lifetime: bool,
}

impl JobSpool {
    #[cfg(test)]
    pub(crate) fn ownership_pin_fd(&self) -> Option<std::os::fd::RawFd> {
        self.base_pin.as_ref().map(|pin| pin.as_raw_fd())
    }

    /// Inodes a process would hold as its root or cwd while using this entry.
    pub(crate) fn identities(&self) -> impl Iterator<Item = (u64, u64)> + '_ {
        std::iter::once(inode_identity(&self.metadata)).chain(self.roots.iter().copied())
    }
}

// An overlay rootfs is entered through `merged`, a separate filesystem from the base.
fn rootfs_roots(kind: SpoolKind, base: &File) -> io::Result<Vec<(u64, u64)>> {
    if kind != SpoolKind::Rootfs {
        return Ok(Vec::new());
    }
    match fstatat(base, "merged", AtFlags::AT_SYMLINK_NOFOLLOW) {
        Ok(stat) if stat.st_mode & libc::S_IFMT == libc::S_IFDIR => {
            Ok(vec![(stat.st_dev, stat.st_ino)])
        }
        Ok(_) | Err(nix::errno::Errno::ENOENT) => Ok(Vec::new()),
        Err(error) => Err(error.into()),
    }
}

impl SpoolRoot {
    pub(crate) fn open(path: PathBuf) -> io::Result<Self> {
        let root = Self::open_for_owned_job(path)?;
        verify_root(&root.directory)?;
        Ok(root)
    }

    fn open_for_owned_job(path: PathBuf) -> io::Result<Self> {
        let directory = open_directory(&path)?;
        let real_path = std::fs::read_link(format!("/proc/self/fd/{}", directory.as_raw_fd()))?;
        Ok(Self {
            path,
            real_path,
            directory,
            retirement_owner: None,
        })
    }

    /// The entry's path with root symlinks resolved, matching how /proc and mountinfo report it.
    pub(crate) fn entry_path(&self, spool: &JobSpool) -> PathBuf {
        self.real_path.join(&spool.name)
    }

    pub(crate) fn private_owner_root(&self) -> io::Result<bool> {
        let metadata = match &self.retirement_owner {
            Some(owner) => owner.metadata()?,
            None => self.directory.metadata()?,
        };
        Ok(metadata.uid() == geteuid().as_raw() && metadata.mode() & 0o077 == 0)
    }

    #[cfg(test)]
    pub(crate) fn try_clone(&self) -> io::Result<Self> {
        Ok(Self {
            path: self.path.clone(),
            real_path: self.real_path.clone(),
            directory: self.directory.try_clone()?,
            retirement_owner: self.retirement_owner.clone(),
        })
    }

    pub(crate) fn identity(&self) -> io::Result<(u64, u64)> {
        Ok(inode_identity(&self.directory.metadata()?))
    }

    pub(crate) fn rootfs_ownership_metadata(&self, name: &OsStr) -> io::Result<Metadata> {
        verify_root(&self.directory)?;
        if Self::open(self.path.clone())?.identity()? != self.identity()? {
            return Err(io::Error::other(Kept(CHANGED)));
        }
        let entry = self.open_entry(SpoolKind::Rootfs, name)?;
        let metadata = entry.metadata()?;
        if mount_id(&entry)? == mount_id(&self.directory)? {
            return Ok(metadata);
        }
        let underlying = pin_underlying_directory(&self.directory, name)?;
        let current = self.open_entry(SpoolKind::Rootfs, name)?;
        if !same_identity(&current.metadata()?, &metadata)
            || mount_id(&current)? != mount_id(&entry)?
        {
            return Err(io::Error::other(Kept(CHANGED)));
        }
        underlying.metadata()
    }

    /// Unmounts every mount at or beneath the entry in the agent's namespace, deepest first;
    /// any that remain keep it.
    pub(crate) fn unmount_beneath(
        &self,
        spool: &JobSpool,
        mountinfo: &Path,
    ) -> io::Result<Unmounted> {
        self.check_unmount_entry(spool, &Unmounted::default())?;
        let base = self.entry_path(spool);
        let trash = self.trash()?;
        let mut detached = Unmounted::default();
        let mounts = read_mounts(mountinfo)?;
        if mounts.iter().any(|mount| mount.point == base) {
            detached.underlying = Some(
                spool
                    .base_pin
                    .clone()
                    .ok_or_else(|| io::Error::other(Kept(CHANGED)))?,
            );
            self.check_unmount_entry(spool, &detached)?;
        }
        for _ in 0..MAX_UNMOUNT_ROUNDS {
            self.check_unmount_entry(spool, &detached)?;
            let mut mounts: Vec<_> = read_mounts(mountinfo)?
                .into_iter()
                .filter(|mount| mount.point.starts_with(&base))
                .collect();
            if mounts.is_empty() {
                return Ok(detached);
            }
            mounts.sort_by_key(|mount| std::cmp::Reverse(mount.point.as_os_str().len()));
            let mut targets = Vec::new();
            for mount in mounts {
                let relative = mount
                    .point
                    .strip_prefix(&self.real_path)
                    .map_err(|_| io::Error::other(Kept(CHANGED)))?;
                if let Some(target) = MountTarget::open(&self.directory, relative, &mount)? {
                    targets.push(target);
                }
            }
            for target in targets {
                self.check_unmount_entry(spool, &detached)?;
                let is_base = target.point == base;
                let point = target.point.clone();
                if let Err(error) = target.unmount(&trash) {
                    tracing::warn!(job_id = spool.job_id, mount = %point.display(), %error,
                        "could not unmount a mount beneath an orphan entry");
                    if kept_reason(&error).is_some() {
                        return Err(error);
                    }
                    return Err(io::Error::other(Kept(UNMOUNT_FAILED)));
                }
                detached.count += 1;
                detached.base |= is_base;
            }
        }
        if read_mounts(mountinfo)?
            .iter()
            .all(|mount| !mount.point.starts_with(&base))
        {
            return Ok(detached);
        }
        Err(io::Error::other(Kept(UNMOUNT_FAILED)))
    }

    fn check_unmount_entry(&self, spool: &JobSpool, unmounted: &Unmounted) -> io::Result<()> {
        verify_root(&self.directory)?;
        if Self::open(self.path.clone())?.identity()? != self.identity()? {
            return Err(io::Error::other(Kept(CHANGED)));
        }
        let current_entry = self.open_entry(spool.kind, &spool.name)?;
        let current = current_entry.metadata()?;
        let expected = if unmounted.base {
            unmounted
                .underlying
                .as_ref()
                .ok_or_else(|| io::Error::other(Kept(CHANGED)))?
                .metadata()?
        } else {
            spool.metadata.clone()
        };
        if !same_identity(&current, &expected) {
            return Err(io::Error::other(Kept(CHANGED)));
        }
        if !unmounted.base
            && spool
                .top_mount_id
                .is_some_and(|id| mount_id(&current_entry).ok() != Some(id))
        {
            return Err(io::Error::other(Kept(CHANGED)));
        }
        let ownership = if let Some(pin) = &spool.base_pin {
            let original = pin.metadata()?;
            if !unmounted.base
                && !same_identity(&self.rootfs_ownership_metadata(&spool.name)?, &original)
            {
                return Err(io::Error::other(Kept(CHANGED)));
            }
            original
        } else {
            expected
        };
        if !crate::rootfs_owner::matches_automatic(&self.directory, &spool.name, &ownership)? {
            return Err(io::Error::other(Kept("automatic ownership is unconfirmed")));
        }
        Ok(())
    }

    pub(crate) fn candidates(&self, kind: SpoolKind) -> io::Result<Vec<JobSpool>> {
        let mut candidates = Vec::new();
        for name in directory_names(&self.directory)? {
            let Some(job_id) = kind.job_id(&name) else {
                continue;
            };
            let metadata = match fstatat(
                &self.directory,
                name.as_os_str(),
                AtFlags::AT_SYMLINK_NOFOLLOW,
            ) {
                Ok(metadata) => metadata,
                Err(nix::errno::Errno::ENOENT) => continue,
                Err(error) => return Err(error.into()),
            };
            match metadata.st_mode & libc::S_IFMT {
                libc::S_IFDIR => {}
                libc::S_IFLNK => {
                    tracing::warn!(job_id, root = %self.path.display(),
                        "kept {}: entry is a symlink, not followed", kind.label());
                    continue;
                }
                _ => {
                    tracing::info!(job_id, root = %self.path.display(),
                        "skipped {} name that is not a directory", kind.label());
                    continue;
                }
            }
            match self.capture_entry(kind, &name) {
                Ok(candidate) => candidates.push(candidate),
                Err(error) if kind == SpoolKind::Rootfs => {
                    tracing::warn!(job_id, entry = ?name, root = %self.path.display(), %error,
                        "retained container rootfs: ownership could not be verified");
                }
                Err(error) => tracing::warn!(job_id, root = %self.path.display(), %error,
                    "skipped unsafe or unreadable {}", kind.label()),
            }
        }
        Ok(candidates)
    }

    fn capture_entry(&self, kind: SpoolKind, name: &OsStr) -> io::Result<JobSpool> {
        let job_id = kind.job_id(name).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected a canonical automatic entry name",
            )
        })?;
        let directory = self.open_entry(kind, name)?;
        let metadata = directory.metadata()?;
        let roots = rootfs_roots(kind, &directory)?;
        let top_mount_id = (kind == SpoolKind::Rootfs)
            .then(|| mount_id(&directory))
            .transpose()?;
        let base_pin =
            if kind == SpoolKind::Rootfs && top_mount_id != Some(mount_id(&self.directory)?) {
                Some(pin_underlying_directory(&self.directory, name)?)
            } else {
                None
            };
        let mut private_lifetime = false;
        if kind == SpoolKind::Rootfs {
            let underlying = match &base_pin {
                Some(pin) => pin.metadata()?,
                None => metadata.clone(),
            };
            if !crate::rootfs_owner::matches_automatic(&self.directory, name, &underlying)? {
                return Err(io::Error::other(Kept("automatic ownership is unconfirmed")));
            }
            private_lifetime = crate::rootfs_owner::private_automatic_lifetime(
                &self.directory,
                name,
                &underlying,
            )?;
            let current = self.open_entry(kind, name)?;
            if !same_identity(&current.metadata()?, &metadata)
                || Some(mount_id(&current)?) != top_mount_id
            {
                return Err(io::Error::other(Kept(CHANGED)));
            }
        }
        Ok(JobSpool {
            job_id,
            kind,
            name: name.to_owned(),
            metadata,
            roots,
            top_mount_id,
            base_pin,
            private_lifetime,
        })
    }

    pub(crate) fn retire_owned_rootfs(&self, name: &OsStr) -> io::Result<()> {
        if canonical_rootfs_job_id(name).is_none() {
            return Err(io::Error::other(Kept("automatic ownership is unconfirmed")));
        }
        let entry = match fstatat(&self.directory, name, AtFlags::AT_SYMLINK_NOFOLLOW) {
            Ok(entry) => entry,
            Err(Errno::ENOENT) => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        if entry.st_mode & libc::S_IFMT == libc::S_IFLNK {
            return Err(io::Error::other(Kept("entry is a symlink, not followed")));
        }
        let spool = match self.capture_entry(SpoolKind::Rootfs, name) {
            Ok(spool) => spool,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        let unmounted = self.unmount_beneath(&spool, Path::new("/proc/self/mountinfo"))?;
        let uncovered = self.reopen(&spool, &unmounted)?;
        let trash = self.trash()?;
        self.move_to(&uncovered, &trash)?;
        self.forget_rootfs_owner(&uncovered)?;
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn cleanup_owned_rootfs(&self, name: &OsStr, proc_root: &Path) -> io::Result<()> {
        self.retire_owned_rootfs(name)?;
        let Some((trash, entries)) = self.trash_leftovers()? else {
            return Ok(());
        };
        for entry in entries {
            if crate::startup_spool::rootfs_is_held(&trash, &entry, proc_root)? {
                return Err(io::Error::other(Kept(
                    "a process or bind still holds the retired rootfs",
                )));
            }
            trash.delete(&entry, &Bound::default())?;
        }
        Ok(())
    }

    // A rootfs base may itself be a mount point; it is unmounted before anything is deleted.
    fn open_entry(&self, kind: SpoolKind, name: &OsStr) -> io::Result<File> {
        let flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY;
        match open_child(&self.directory, name, flags) {
            Err(error)
                if kind == SpoolKind::Rootfs && error.raw_os_error() == Some(libc::EXDEV) =>
            {
                Ok(openat(
                    &self.directory,
                    name,
                    flags | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW,
                    Mode::empty(),
                )?
                .into())
            }
            result => result,
        }
    }

    /// The entry after unmounting; only a mount removed from the entry itself may change its identity.
    pub(crate) fn reopen(&self, spool: &JobSpool, unmounted: &Unmounted) -> io::Result<JobSpool> {
        let directory = open_child(
            &self.directory,
            &spool.name,
            OFlag::O_RDONLY | OFlag::O_DIRECTORY,
        )?;
        let metadata = directory.metadata()?;
        let expected = if unmounted.base {
            unmounted
                .underlying
                .as_ref()
                .ok_or_else(|| io::Error::other(Kept(CHANGED)))?
                .metadata()?
        } else {
            spool.metadata.clone()
        };
        if !same_identity(&metadata, &expected) {
            return Err(io::Error::other(Kept(CHANGED)));
        }
        if !crate::rootfs_owner::matches_automatic(&self.directory, &spool.name, &metadata)? {
            return Err(io::Error::other(Kept("automatic ownership is unconfirmed")));
        }
        Ok(JobSpool {
            roots: rootfs_roots(spool.kind, &directory)?,
            metadata,
            top_mount_id: Some(mount_id(&directory)?),
            base_pin: None,
            private_lifetime: spool.private_lifetime,
            ..spool.clone()
        })
    }

    /// The private directory that rootfs entries are moved into before deletion.
    pub(crate) fn trash(&self) -> io::Result<SpoolRoot> {
        match mkdirat(&self.directory, TRASH_NAME, Mode::S_IRWXU) {
            Ok(()) | Err(Errno::EEXIST) => {}
            Err(error) => return Err(error.into()),
        }
        self.open_trash()
    }

    fn open_trash(&self) -> io::Result<SpoolRoot> {
        let name = OsStr::new(TRASH_NAME);
        let directory = open_child(&self.directory, name, OFlag::O_RDONLY | OFlag::O_DIRECTORY)?;
        verify_root(&directory)?;
        if directory.metadata()?.mode() & 0o077 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "container trash must be accessible only by its owner",
            ));
        }
        Ok(SpoolRoot {
            path: self.path.join(name),
            real_path: self.real_path.join(name),
            directory,
            retirement_owner: Some(Arc::new(self.directory.try_clone()?)),
        })
    }

    pub(crate) fn forget_rootfs_owner(&self, spool: &JobSpool) -> io::Result<()> {
        if spool.kind != SpoolKind::Rootfs {
            return Ok(());
        }
        match &self.retirement_owner {
            Some(owner) => {
                crate::rootfs_owner::forget_retirement(owner, &spool.name, &spool.metadata)
            }
            None => {
                crate::rootfs_owner::forget_automatic(&self.directory, &spool.name, &spool.metadata)
            }
        }
    }

    /// Moves the entry into `trash` under a fresh name; the moved entry keeps its identity.
    pub(crate) fn move_to(&self, spool: &JobSpool, trash: &SpoolRoot) -> io::Result<JobSpool> {
        static SEQUENCE: AtomicU64 = AtomicU64::new(0);
        require_identity(&self.directory, &spool.name, &spool.metadata)?;
        // The counter restarts with the agent, so the time of the move keeps names unique across runs.
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let mut name = spool.name.clone();
        name.push(format!(
            ".{now}.{}",
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        let owner = trash
            .retirement_owner
            .as_ref()
            .ok_or_else(|| io::Error::other("container retirement has no ownership root"))?;
        crate::rootfs_owner::record_retirement(
            owner,
            &name,
            &spool.metadata,
            spool.private_lifetime,
        )?;
        if let Err(error) = renameat2(
            &self.directory,
            spool.name.as_os_str(),
            &trash.directory,
            name.as_os_str(),
            RenameFlags::RENAME_NOREPLACE,
        ) {
            crate::rootfs_owner::forget_retirement(owner, &name, &spool.metadata)?;
            return Err(error.into());
        }
        if require_identity(&trash.directory, &name, &spool.metadata).is_err() {
            if let Err(error) = renameat2(
                &trash.directory,
                name.as_os_str(),
                &self.directory,
                spool.name.as_os_str(),
                RenameFlags::RENAME_NOREPLACE,
            ) {
                tracing::error!(job_id = spool.job_id, entry = ?name, root = %trash.path.display(), %error,
                    "a changed entry could not be moved back out of the trash; kept quarantined");
            }
            crate::rootfs_owner::forget_retirement(owner, &name, &spool.metadata)?;
            return Err(io::Error::other(Kept(CHANGED)));
        }
        Ok(JobSpool {
            name,
            ..spool.clone()
        })
    }

    /// Entries an interrupted run left in the trash; none if there is no trash yet.
    pub(crate) fn trash_leftovers(&self) -> io::Result<Option<(SpoolRoot, Vec<JobSpool>)>> {
        let trash = match self.open_trash() {
            Ok(trash) => trash,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let mut leftovers = Vec::new();
        for name in directory_names(&trash.directory)? {
            let Some(job_id) = name
                .to_str()
                .and_then(|name| name.split_once('.'))
                .and_then(|(original, _)| canonical_rootfs_job_id(OsStr::new(original)))
            else {
                continue;
            };
            let opened = open_child(
                &trash.directory,
                &name,
                OFlag::O_RDONLY | OFlag::O_DIRECTORY,
            )
            .and_then(|directory| directory.metadata());
            let metadata = match opened {
                Ok(metadata) => metadata,
                Err(error) => {
                    tracing::warn!(root = %trash.path.display(), entry = ?name, %error,
                            "skipped unexpected container trash entry");
                    continue;
                }
            };
            match crate::rootfs_owner::matches_retirement(&self.directory, &name, &metadata) {
                Ok(true) => {}
                result => {
                    tracing::warn!(root = %trash.path.display(), entry = ?name, ?result,
                        "kept unproven container trash entry");
                    continue;
                }
            }
            let private_lifetime = crate::rootfs_owner::private_retirement_lifetime(
                &self.directory,
                &name,
                &metadata,
            )?;
            leftovers.push(JobSpool {
                job_id,
                kind: SpoolKind::Rootfs,
                metadata,
                roots: Vec::new(),
                top_mount_id: None,
                base_pin: None,
                private_lifetime,
                name,
            });
        }
        Ok(Some((trash, leftovers)))
    }

    pub(crate) fn device(&self) -> io::Result<u64> {
        Ok(self.directory.metadata()?.dev())
    }

    pub(crate) fn delete(&self, spool: &JobSpool, bound: &Bound) -> io::Result<()> {
        verify_root(&self.directory)?;
        if Self::open(self.path.clone())?.identity()? != self.identity()? {
            return Err(io::Error::other(Kept(CHANGED)));
        }
        if spool.kind == SpoolKind::Rootfs {
            let proven = match &self.retirement_owner {
                Some(owner) => {
                    crate::rootfs_owner::matches_retirement(owner, &spool.name, &spool.metadata)?
                }
                None => crate::rootfs_owner::matches_automatic(
                    &self.directory,
                    &spool.name,
                    &spool.metadata,
                )?,
            };
            if !proven {
                return Err(io::Error::other(Kept("automatic ownership is unconfirmed")));
            }
        }
        self.delete_job(spool, bound)?;
        self.forget_rootfs_owner(spool)
    }

    /// Whether any entry in the job's spool is one of `held`, the inodes live processes keep open.
    pub(crate) fn holds_any(
        &self,
        spool: &JobSpool,
        held: &HashSet<(u64, u64)>,
        bound: &Bound,
    ) -> io::Result<bool> {
        if held.is_empty() {
            return Ok(false);
        }
        let name = &spool.name;
        let directory =
            match open_child(&self.directory, name, OFlag::O_RDONLY | OFlag::O_DIRECTORY) {
                Ok(directory) => directory,
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
                Err(error) => return Err(error),
            };
        if !same_identity(&directory.metadata()?, &spool.metadata) {
            return Err(io::Error::other(Kept(CHANGED)));
        }
        if held.contains(&inode_identity(&spool.metadata)) {
            return Ok(true);
        }
        let mut stack = vec![ReadFrame::new(directory)?];
        while !stack.is_empty() {
            bound.check()?;
            let depth = stack.len();
            let Some(frame) = stack.last_mut() else {
                break;
            };
            let Some(entry) = frame.entries.next() else {
                stack.pop();
                continue;
            };
            let entry = entry?;
            let name = OsStr::from_bytes(entry.file_name().to_bytes());
            if name == "." || name == ".." {
                continue;
            }
            let metadata = match open_child(&frame.directory, name, OFlag::O_PATH) {
                Ok(entry) => entry.metadata()?,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            if held.contains(&inode_identity(&metadata)) {
                return Ok(true);
            }
            if !metadata.is_dir() {
                continue;
            }
            if depth >= MAX_SPOOL_DEPTH {
                return Err(io::Error::other(Kept(TOO_DEEP)));
            }
            let child = open_child(&frame.directory, name, OFlag::O_RDONLY | OFlag::O_DIRECTORY)?;
            if !same_identity(&child.metadata()?, &metadata) {
                return Err(io::Error::other("spool directory changed during inventory"));
            }
            stack.push(ReadFrame::new(child)?);
        }
        Ok(false)
    }

    fn delete_job(&self, spool: &JobSpool, bound: &Bound) -> io::Result<()> {
        verify_root(&self.directory)?;
        let name = spool.name.clone();
        let directory =
            match open_child(&self.directory, &name, OFlag::O_RDONLY | OFlag::O_DIRECTORY) {
                Ok(directory) => directory,
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
                Err(error) => return Err(error),
            };
        require_identity(&self.directory, &name, &spool.metadata)?;
        if !same_identity(&directory.metadata()?, &spool.metadata) {
            return Err(io::Error::other(Kept(CHANGED)));
        }
        remove_contents(&self.directory, &name, &spool.metadata, directory, bound)?;
        require_identity(&self.directory, &name, &spool.metadata)?;
        absent_is_success(
            unlinkat(&self.directory, name.as_os_str(), UnlinkatFlags::RemoveDir)
                .map_err(Into::into),
        )
    }
}

struct ReadFrame {
    directory: File,
    entries: nix::dir::OwningIter,
}

impl ReadFrame {
    fn new(directory: File) -> io::Result<Self> {
        let cursor = open_child(
            &directory,
            OsStr::new("."),
            OFlag::O_RDONLY | OFlag::O_DIRECTORY,
        )?;
        let entries = nix::dir::Dir::from_fd(cursor.into())?.into_iter();
        Ok(Self { directory, entries })
    }
}

pub(crate) fn inode_identity(metadata: &Metadata) -> (u64, u64) {
    (metadata.dev(), metadata.ino())
}

fn same_identity(left: &Metadata, right: &Metadata) -> bool {
    left.dev() == right.dev() && left.ino() == right.ino()
}

fn require_identity(parent: &File, name: &OsStr, expected: &Metadata) -> io::Result<()> {
    let current = fstatat(parent, name, AtFlags::AT_SYMLINK_NOFOLLOW)?;
    if current.st_dev != expected.dev() || current.st_ino != expected.ino() {
        return Err(io::Error::other("spool entry changed during cleanup"));
    }
    Ok(())
}

fn fence_directory(directory: &File) -> io::Result<()> {
    // The already-fenced parent prevents a job user moving this inode during takeover.
    fchown(directory, Some(geteuid()), None)?;
    fchmod(directory, Mode::S_IRWXU)?;
    Ok(())
}

fn remove_contents(
    parent: &File,
    name: &OsStr,
    metadata: &Metadata,
    directory: File,
    bound: &Bound,
) -> io::Result<()> {
    bound.check()?;
    require_identity(parent, name, metadata)?;
    fence_directory(&directory)?;
    let mut stack = vec![TraversalFrame::new(directory, None)];
    while !stack.is_empty() {
        bound.check()?;
        require_identity(parent, name, metadata)?;
        for frames in stack.windows(2) {
            if let Some((name, metadata)) = &frames[1].entry {
                require_identity(&frames[0].directory, name, metadata)?;
            }
        }
        let depth = stack.len();
        let Some(frame) = stack.last_mut() else {
            break;
        };
        let Some(name) = frame.next_name()? else {
            let completed = stack
                .pop()
                .ok_or_else(|| io::Error::other("missing spool traversal frame"))?;
            if let Some((name, metadata)) = completed.entry {
                let parent = stack
                    .last()
                    .ok_or_else(|| io::Error::other("missing spool parent"))?;
                require_identity(&parent.directory, &name, &metadata)?;
                absent_is_success(
                    unlinkat(
                        &parent.directory,
                        name.as_os_str(),
                        UnlinkatFlags::RemoveDir,
                    )
                    .map_err(Into::into),
                )?;
            }
            continue;
        };
        let entry = match open_child(&frame.directory, &name, OFlag::O_PATH) {
            Ok(entry) => entry,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let metadata = entry.metadata()?;
        if metadata.is_dir() {
            if depth >= MAX_SPOOL_DEPTH {
                return Err(io::Error::other(Kept(TOO_DEEP)));
            }
            let child = open_child(
                &frame.directory,
                &name,
                OFlag::O_RDONLY | OFlag::O_DIRECTORY,
            )?;
            #[cfg(test)]
            tests::directory_opened(&name);
            if !same_identity(&child.metadata()?, &metadata) {
                return Err(io::Error::other("spool directory changed during cleanup"));
            }
            require_identity(&frame.directory, &name, &metadata)?;
            fence_directory(&child)?;
            stack.push(TraversalFrame::new(child, Some((name, metadata))));
            continue;
        }
        require_identity(&frame.directory, &name, &metadata)?;
        absent_is_success(
            unlinkat(
                &frame.directory,
                name.as_os_str(),
                UnlinkatFlags::NoRemoveDir,
            )
            .map_err(Into::into),
        )?;
    }
    Ok(())
}

struct TraversalFrame {
    directory: File,
    entry: Option<(OsString, Metadata)>,
    pending: std::vec::IntoIter<OsString>,
    previous: HashSet<OsString>,
    reached_end: bool,
    rescans: u8,
}

impl TraversalFrame {
    fn new(directory: File, entry: Option<(OsString, Metadata)>) -> Self {
        Self {
            directory,
            entry,
            pending: Vec::new().into_iter(),
            previous: HashSet::new(),
            reached_end: false,
            rescans: 0,
        }
    }

    fn next_name(&mut self) -> io::Result<Option<OsString>> {
        if let Some(name) = self.pending.next() {
            return Ok(Some(name));
        }
        let names = read_names(&self.directory, READ_CHUNK)?;
        if names.is_empty() {
            return Ok(None);
        }
        // Each refill reads from the start; every name returned before was unlinked, so a repeat
        // means no progress.
        if names.iter().any(|name| self.previous.contains(name)) {
            return Err(io::Error::other(Kept("kept changing during cleanup")));
        }
        self.previous = names.iter().cloned().collect();
        if self.reached_end {
            self.rescans += 1;
            if self.rescans > MAX_RESCANS {
                return Err(io::Error::other(Kept("kept changing during cleanup")));
            }
        }
        self.reached_end = names.len() < READ_CHUNK;
        self.pending = names.into_iter();
        Ok(self.pending.next())
    }
}

fn absent_is_success(result: io::Result<()>) -> io::Result<()> {
    match result {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

pub(crate) fn cleanup_job_spool_under(root: &Path, job_id: u32) -> io::Result<()> {
    if job_id == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "job id must be positive",
        ));
    }
    let root = match SpoolRoot::open_for_owned_job(root.to_owned()) {
        Ok(root) => root,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let name = job_spool_name(job_id);
    let directory = match open_child(&root.directory, &name, OFlag::O_RDONLY | OFlag::O_DIRECTORY) {
        Ok(directory) => directory,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            let metadata = fstatat(
                &root.directory,
                name.as_os_str(),
                AtFlags::AT_SYMLINK_NOFOLLOW,
            );
            if metadata.is_ok_and(|metadata| metadata.st_mode & libc::S_IFMT == libc::S_IFLNK) {
                return Err(io::Error::other(Kept("entry is a symlink, not followed")));
            }
            return Err(error);
        }
    };
    root.delete_job(
        &JobSpool {
            job_id,
            kind: SpoolKind::Spool,
            metadata: directory.metadata()?,
            roots: Vec::new(),
            top_mount_id: None,
            base_pin: None,
            private_lifetime: false,
            name,
        },
        &Bound::until(Instant::now() + COMPLETION_BUDGET),
    )
}

#[cfg(test)]
#[path = "spool_fs_tests.rs"]
mod tests;
