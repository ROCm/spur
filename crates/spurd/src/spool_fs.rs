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
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Once};
use std::time::{Duration, Instant};

// A rootfs moved here frees its job's path at once; `:` never occurs in a container name.
pub(crate) const TRASH_NAME: &str = "spur:trash";
// One file per rootfs Spur created, holding its inode; a directory without a match is never cleaned at startup.
pub(crate) const AUTOMATIC_MARKERS: &str = "spur:automatic";

fn automatic_markers(root: &File, create: bool) -> io::Result<Option<File>> {
    if create {
        match mkdirat(root, AUTOMATIC_MARKERS, Mode::S_IRWXU) {
            Ok(()) | Err(Errno::EEXIST) => {}
            Err(error) => return Err(error.into()),
        }
    }
    let flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY;
    let markers = match open_child(root, OsStr::new(AUTOMATIC_MARKERS), flags) {
        Ok(markers) => markers,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let metadata = markers.metadata()?;
    if metadata.uid() != geteuid().as_raw() || metadata.mode() & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "automatic rootfs markers must be private to the daemon",
        ));
    }
    Ok(Some(markers))
}

fn write_marker(root: &File, name: &OsStr, inode: u64) -> io::Result<()> {
    let markers = automatic_markers(root, true)?
        .ok_or_else(|| io::Error::other("automatic rootfs markers vanished"))?;
    let flags =
        OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_TRUNC | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
    let mode = Mode::S_IRUSR | Mode::S_IWUSR;
    File::from(openat(&markers, name, flags, mode)?).write_all(inode.to_string().as_bytes())
}

/// Creates `name` under the container root and records it as Spur's own; `false` if it
/// already existed, which leaves it and any record of it untouched.
pub(crate) fn create_automatic_rootfs(root: &Path, name: &OsStr) -> io::Result<bool> {
    std::fs::create_dir_all(root)?;
    let root = open_directory(root)?;
    match mkdirat(&root, name, Mode::S_IRWXU | Mode::S_IRWXG | Mode::S_IRWXO) {
        Ok(()) => {}
        Err(Errno::EEXIST) => return Ok(false),
        Err(error) => return Err(error.into()),
    }
    let created = open_child(&root, name, OFlag::O_RDONLY | OFlag::O_DIRECTORY)?;
    write_marker(&root, name, created.metadata()?.ino())?;
    Ok(true)
}

#[cfg(test)]
pub(crate) fn mark_automatic_rootfs(root: &Path, name: &OsStr) -> io::Result<()> {
    let root = open_directory(root)?;
    let entry = open_child(&root, name, OFlag::O_RDONLY | OFlag::O_DIRECTORY)?;
    write_marker(&root, name, entry.metadata()?.ino())
}

pub(crate) fn unmark_automatic_rootfs(root: &Path, name: &OsStr) -> io::Result<()> {
    let root = match open_directory(root) {
        Ok(root) => root,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let Some(markers) = automatic_markers(&root, false)? else {
        return Ok(());
    };
    match unlinkat(&markers, name, UnlinkatFlags::NoRemoveDir) {
        Ok(()) | Err(Errno::ENOENT) => Ok(()),
        Err(error) => Err(error.into()),
    }
}
// Bounds descriptors held by one walk; a deeper user tree is left partly removed and fenced.
pub(crate) const MAX_SPOOL_DEPTH: usize = 256;
const READ_CHUNK: usize = 1024;
const MAX_RESCANS: u8 = 2;
const COMPLETION_BUDGET: Duration = Duration::from_secs(60);
const MAX_UNMOUNT_ROUNDS: usize = 4;
const MARKER_LIMIT: u64 = 32;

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

/// Why an entry was kept rather than deleted, for the log.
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

pub(crate) fn mount_id(file: &File) -> io::Result<u64> {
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

/// Mount points listed in a mountinfo file; a missing file lists none.
fn mount_points(path: &Path) -> io::Result<Vec<PathBuf>> {
    let info = match std::fs::read_to_string(path) {
        Ok(info) => info,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    // A line that cannot be read could hide a mount, so it fails the listing.
    info.lines()
        .map(|line| {
            let point = line
                .split_once(" - ")
                .and_then(|(left, _)| left.split(' ').nth(4));
            point
                .map(|point| PathBuf::from(unescape_mount_path(point)))
                .ok_or_else(|| io::Error::other("unparsable mountinfo line"))
        })
        .collect()
}

pub(crate) fn unescape_mount_path(point: &str) -> String {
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

fn trash_name(original: &OsStr, nanos: u128, sequence: u64, inode: u64) -> OsString {
    let mut name = original.to_owned();
    name.push(format!(".{nanos}.{sequence}.{inode}"));
    name
}

/// Job id and approved inode of a name `trash_name` wrote; anything else is not Spur's.
fn parse_trash_name(name: &OsStr) -> Option<(u32, u64)> {
    let mut fields = name.to_str()?.split('.');
    let original = OsStr::new(fields.next()?);
    let job_id = canonical_rootfs_job_id(original)?;
    let nanos = fields.next()?.parse::<u128>().ok()?;
    let sequence = fields.next()?.parse::<u64>().ok()?;
    let inode = fields.next()?.parse::<u64>().ok()?;
    let written = trash_name(original, nanos, sequence, inode);
    (fields.next().is_none() && written == name).then_some((job_id, inode))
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
}

#[derive(Clone)]
pub(crate) struct JobSpool {
    pub(crate) job_id: u32,
    pub(crate) kind: SpoolKind,
    name: OsString,
    metadata: Metadata,
    roots: Vec<(u64, u64)>,
}

impl JobSpool {
    pub(crate) fn name(&self) -> &OsStr {
        &self.name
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
        Ok(_) | Err(Errno::ENOENT) => Ok(Vec::new()),
        Err(error) => Err(error.into()),
    }
}

impl SpoolRoot {
    /// Whether Spur created this very directory; legacy, named and replaced ones have no matching marker.
    pub(crate) fn is_automatic_rootfs(&self, spool: &JobSpool) -> io::Result<bool> {
        let Some(markers) = automatic_markers(&self.directory, false)? else {
            return Ok(false);
        };
        let flags = OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC;
        let marker = match openat(&markers, spool.name.as_os_str(), flags, Mode::empty()) {
            Ok(marker) => File::from(marker),
            Err(Errno::ENOENT | Errno::ELOOP) => return Ok(false),
            Err(error) => return Err(error.into()),
        };
        if !marker.metadata()?.is_file() {
            return Ok(false);
        }
        let mut recorded = String::new();
        marker.take(MARKER_LIMIT).read_to_string(&mut recorded)?;
        Ok(recorded.parse() == Ok(spool.metadata.ino()))
    }

    /// Drops markers whose rootfs is gone, e.g. after a crash between removal and unmarking.
    pub(crate) fn prune_automatic_markers(&self) -> io::Result<usize> {
        let Some(markers) = automatic_markers(&self.directory, false)? else {
            return Ok(0);
        };
        let mut pruned = 0;
        for name in directory_names(&markers)? {
            match fstatat(
                &self.directory,
                name.as_os_str(),
                AtFlags::AT_SYMLINK_NOFOLLOW,
            ) {
                Err(Errno::ENOENT) => {}
                Ok(_) => continue,
                Err(error) => return Err(error.into()),
            }
            match unlinkat(&markers, name.as_os_str(), UnlinkatFlags::NoRemoveDir) {
                Ok(()) | Err(Errno::ENOENT) => pruned += 1,
                Err(error) => return Err(error.into()),
            }
        }
        Ok(pruned)
    }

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
        })
    }

    /// The entry's path with root symlinks resolved, matching how /proc and mountinfo report it.
    pub(crate) fn entry_path(&self, spool: &JobSpool) -> PathBuf {
        self.real_path.join(&spool.name)
    }

    pub(crate) fn identity(&self) -> io::Result<(u64, u64)> {
        Ok(inode_identity(&self.directory.metadata()?))
    }

    /// Unmounts every mount beneath the discovered entry, deepest first, and returns how many;
    /// any that remain, or a mount on the entry itself, keep it.
    pub(crate) fn unmount_beneath(&self, spool: &JobSpool, mountinfo: &Path) -> io::Result<usize> {
        let entry = self.open_discovered(spool)?;
        let base = self.entry_path(spool);
        let beneath = |points: Vec<PathBuf>| -> Vec<PathBuf> {
            let mut points: Vec<_> = points
                .into_iter()
                .filter(|point| point.starts_with(&base))
                .collect();
            points.sort_by_key(|point| std::cmp::Reverse(point.as_os_str().len()));
            points
        };
        // Resolving from the checked directory keeps a swapped path from redirecting the unmount.
        let through_entry = PathBuf::from(format!("/proc/self/fd/{}", entry.as_raw_fd()));
        let mut detached = 0;
        for _ in 0..MAX_UNMOUNT_ROUNDS {
            let points = beneath(mount_points(mountinfo)?);
            if points.is_empty() {
                return Ok(detached);
            }
            for point in points {
                let target = match point.strip_prefix(&base) {
                    Ok(inner) if !inner.as_os_str().is_empty() => through_entry.join(inner),
                    _ => return Err(io::Error::other(Kept(CHANGED))),
                };
                match umount2(&target, MntFlags::UMOUNT_NOFOLLOW) {
                    Ok(()) => detached += 1,
                    Err(Errno::EINVAL | Errno::ENOENT) => {}
                    Err(error) => {
                        tracing::warn!(job_id = spool.job_id, mount = %point.display(), %error,
                            "could not unmount a mount beneath an orphan entry");
                        return Err(io::Error::other(Kept(UNMOUNT_FAILED)));
                    }
                }
            }
        }
        let remaining = beneath(mount_points(mountinfo)?);
        if remaining.is_empty() {
            return Ok(detached);
        }
        tracing::warn!(job_id = spool.job_id, mounts = ?remaining,
            "mounts beneath an orphan entry would not unmount");
        Err(io::Error::other(Kept(UNMOUNT_FAILED)))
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
            let opened = open_child(&self.directory, &name, OFlag::O_RDONLY | OFlag::O_DIRECTORY)
                .and_then(|directory| Ok((rootfs_roots(kind, &directory)?, directory.metadata()?)));
            match opened {
                Ok((roots, metadata)) => candidates.push(JobSpool {
                    job_id,
                    kind,
                    roots,
                    metadata,
                    name,
                }),
                Err(error) if error.raw_os_error() == Some(libc::EXDEV) => {
                    tracing::warn!(job_id, root = %self.path.display(),
                        "kept {}: a mount sits on the directory itself", kind.label())
                }
                Err(error) => tracing::warn!(job_id, root = %self.path.display(), %error,
                    "skipped unsafe or unreadable {}", kind.label()),
            }
        }
        Ok(candidates)
    }

    /// The entry by name, only if it is still the directory discovery saw with no mount on it.
    fn open_discovered(&self, spool: &JobSpool) -> io::Result<File> {
        let flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY;
        let directory = match open_child(&self.directory, &spool.name, flags) {
            Err(error) if error.raw_os_error() == Some(libc::EXDEV) => {
                return Err(io::Error::other(Kept(CHANGED)))
            }
            opened => opened?,
        };
        if !same_identity(&directory.metadata()?, &spool.metadata) {
            return Err(io::Error::other(Kept(CHANGED)));
        }
        Ok(directory)
    }

    /// The entry after unmounting, with the roots its layers left behind.
    pub(crate) fn reopen(&self, spool: &JobSpool) -> io::Result<JobSpool> {
        let directory = self.open_discovered(spool)?;
        Ok(JobSpool {
            roots: rootfs_roots(spool.kind, &directory)?,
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
        })
    }

    /// Moves the entry into `trash` under a fresh name; the moved entry keeps its identity.
    pub(crate) fn move_to(&self, spool: &JobSpool, trash: &SpoolRoot) -> io::Result<JobSpool> {
        static SEQUENCE: AtomicU64 = AtomicU64::new(0);
        require_identity(&self.directory, &spool.name, &spool.metadata)?;
        // Time and counter keep names unique across runs; the inode ties the name to the approved tree.
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let name = trash_name(&spool.name, now, sequence, spool.metadata.ino());
        renameat2(
            &self.directory,
            spool.name.as_os_str(),
            &trash.directory,
            name.as_os_str(),
            RenameFlags::RENAME_NOREPLACE,
        )?;
        if require_identity(&trash.directory, &name, &spool.metadata).is_err() {
            if let Err(error) = renameat2(
                &trash.directory,
                name.as_os_str(),
                &self.directory,
                spool.name.as_os_str(),
                RenameFlags::RENAME_NOREPLACE,
            ) {
                tracing::error!(job_id = spool.job_id, entry = ?name, root = %trash.path.display(), %error,
                    "a changed entry could not be moved back out of the trash; it stays there until removed by hand");
            }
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
            let Some((job_id, approved)) = parse_trash_name(&name) else {
                tracing::warn!(root = %trash.path.display(), entry = ?name,
                    "kept container trash entry: its name is not one Spur writes; remove it by hand");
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
            if approved != metadata.ino() {
                tracing::warn!(root = %trash.path.display(), entry = ?name,
                    "kept container trash entry: it is not the directory moved there; remove it by hand");
                continue;
            }
            leftovers.push(JobSpool {
                job_id,
                kind: SpoolKind::Rootfs,
                metadata,
                roots: Vec::new(),
                name,
            });
        }
        Ok(Some((trash, leftovers)))
    }

    pub(crate) fn delete(&self, spool: &JobSpool, bound: &Bound) -> io::Result<()> {
        verify_root(&self.directory)?;
        if Self::open(self.path.clone())?.identity()? != self.identity()? {
            return Err(io::Error::other(Kept(CHANGED)));
        }
        self.delete_job(spool, bound)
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
            return Err(io::Error::other("job spool changed since discovery"));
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
            return Err(io::Error::other("job spool changed since discovery"));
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

    // Each refill reads from the start: every name already returned has been unlinked.
    fn next_name(&mut self) -> io::Result<Option<OsString>> {
        if let Some(name) = self.pending.next() {
            return Ok(Some(name));
        }
        let names = read_names(&self.directory, READ_CHUNK)?;
        if names.is_empty() {
            return Ok(None);
        }
        // Every name returned before was unlinked, so seeing one again means no progress.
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
            name,
        },
        &Bound::until(Instant::now() + COMPLETION_BUDGET),
    )
}

#[cfg(test)]
#[path = "spool_fs_tests.rs"]
mod tests;
