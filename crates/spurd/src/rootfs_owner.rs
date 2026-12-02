// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use crate::spool_fs::open_child;
use nix::fcntl::{openat, renameat2, AtFlags, OFlag, RenameFlags};
use nix::sys::stat::{fstatat, mkdirat, Mode};
use nix::unistd::{unlinkat, UnlinkatFlags};
use serde::{Deserialize, Serialize};
use std::ffi::OsStr;
use std::fs::{File, Metadata};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::sync::atomic::{AtomicU64, Ordering};

pub(crate) const OWNER_DIRECTORY: &str = "spur:owners";
const MAX_OWNER_BYTES: u64 = 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Kind {
    Automatic,
    Named,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Owner {
    version: u32,
    pub(crate) kind: Kind,
    device: u64,
    inode: u64,
    #[serde(default)]
    pub(crate) private_lifetime: bool,
}

impl Owner {
    fn new(kind: Kind, metadata: &Metadata, private_lifetime: bool) -> Self {
        Self {
            version: 1,
            kind,
            device: metadata.dev(),
            inode: metadata.ino(),
            private_lifetime,
        }
    }

    fn matches(&self, metadata: &Metadata) -> bool {
        self.device == metadata.dev() && self.inode == metadata.ino()
    }
}

pub(crate) struct Prepared {
    pub(crate) directory: File,
    pub(crate) existed: bool,
}

struct StoredOwner {
    owner: Owner,
    metadata: Metadata,
}

fn validate_name(name: &OsStr) -> io::Result<()> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.as_bytes().starts_with(b"spur:")
        || name.as_bytes().contains(&b'/')
        || name.as_bytes().contains(&0)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a direct container rootfs name",
        ));
    }
    Ok(())
}

fn verify_directory(directory: &File, forbidden_mode: u32) -> io::Result<()> {
    let metadata = directory.metadata()?;
    if !metadata.is_dir()
        || metadata.uid() != nix::unistd::geteuid().as_raw()
        || metadata.mode() & forbidden_mode != 0
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "container ownership directory has unsafe ownership or permissions",
        ));
    }
    Ok(())
}

fn owners_directory(root: &File, create: bool) -> io::Result<Option<File>> {
    verify_directory(root, 0o022)?;
    if create {
        match mkdirat(root, OWNER_DIRECTORY, Mode::S_IRWXU) {
            Ok(()) => root.sync_all()?,
            Err(nix::errno::Errno::EEXIST) => {}
            Err(error) => return Err(error.into()),
        }
    }
    let owners = match open_child(
        root,
        OsStr::new(OWNER_DIRECTORY),
        OFlag::O_RDONLY | OFlag::O_DIRECTORY,
    ) {
        Ok(owners) => owners,
        Err(error) if !create && error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    verify_directory(&owners, 0o077)?;
    Ok(Some(owners))
}

fn read_stored(owners: &File, name: &OsStr) -> io::Result<Option<StoredOwner>> {
    let file = match open_child(owners, name, OFlag::O_RDONLY | OFlag::O_NONBLOCK) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.uid() != nix::unistd::geteuid().as_raw()
        || metadata.mode() & 0o077 != 0
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "container ownership record must be an owner-only regular file",
        ));
    }
    let mut bytes = Vec::new();
    file.take(MAX_OWNER_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_OWNER_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "container ownership record is too large",
        ));
    }
    let owner: Owner = serde_json::from_slice(&bytes)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    if owner.version != 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unsupported container ownership record version",
        ));
    }
    Ok(Some(StoredOwner { owner, metadata }))
}

pub(crate) fn read(root: &File, name: &OsStr) -> io::Result<Option<Owner>> {
    validate_name(name)?;
    let Some(owners) = owners_directory(root, false)? else {
        return Ok(None);
    };
    Ok(read_stored(&owners, name)?.map(|stored| stored.owner))
}

pub(crate) fn matches_automatic(
    root: &File,
    name: &OsStr,
    metadata: &Metadata,
) -> io::Result<bool> {
    Ok(read(root, name)?
        .is_some_and(|owner| owner.kind == Kind::Automatic && owner.matches(metadata)))
}

fn require_entry(root: &File, name: &OsStr, metadata: &Metadata) -> io::Result<()> {
    let current = fstatat(root, name, AtFlags::AT_SYMLINK_NOFOLLOW)?;
    if current.st_mode & libc::S_IFMT != libc::S_IFDIR
        || current.st_dev != metadata.dev()
        || current.st_ino != metadata.ino()
    {
        return Err(io::Error::other("container rootfs identity changed"));
    }
    Ok(())
}

fn write_owner(
    owners: &File,
    name: &OsStr,
    owner: &Owner,
    previous: Option<&StoredOwner>,
) -> io::Result<()> {
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let temporary = format!(
        "spur:write:{}:{now}:{}",
        std::process::id(),
        SEQUENCE.fetch_add(1, Ordering::Relaxed)
    );
    let mut file: File = openat(
        owners,
        temporary.as_str(),
        OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW,
        Mode::S_IRUSR | Mode::S_IWUSR,
    )?
    .into();
    let result = (|| {
        serde_json::to_writer(&mut file, owner).map_err(io::Error::other)?;
        file.flush()?;
        file.sync_all()?;
        let flags = if let Some(previous) = previous {
            let current = fstatat(owners, name, AtFlags::AT_SYMLINK_NOFOLLOW)?;
            if current.st_dev != previous.metadata.dev()
                || current.st_ino != previous.metadata.ino()
            {
                return Err(io::Error::other("container ownership record changed"));
            }
            RenameFlags::empty()
        } else {
            RenameFlags::RENAME_NOREPLACE
        };
        renameat2(owners, temporary.as_str(), owners, name, flags)?;
        owners.sync_all()
    })();
    if result.is_err() {
        let _ = unlinkat(owners, temporary.as_str(), UnlinkatFlags::NoRemoveDir);
    }
    result
}

pub(crate) fn record(root: &File, name: &OsStr, kind: Kind, metadata: &Metadata) -> io::Result<()> {
    validate_name(name)?;
    require_entry(root, name, metadata)?;
    let owners = owners_directory(root, true)?
        .ok_or_else(|| io::Error::other("container ownership directory is missing"))?;
    let previous = read_stored(&owners, name)?;
    if let Some(previous) = &previous {
        if previous.owner.kind != kind || !previous.owner.matches(metadata) {
            return Err(io::Error::other("container rootfs has a different owner"));
        }
        return Ok(());
    }
    write_owner(
        &owners,
        name,
        &Owner::new(kind, metadata, private_parent(root)?),
        None,
    )
}

pub(crate) fn record_retirement(
    root: &File,
    name: &OsStr,
    metadata: &Metadata,
    private_lifetime: bool,
) -> io::Result<()> {
    validate_name(name)?;
    let name = retirement_name(name);
    let owners = owners_directory(root, true)?
        .ok_or_else(|| io::Error::other("container ownership directory is missing"))?;
    // Persist the expected source identity before a crash or a rename can replace it.
    write_owner(
        &owners,
        &name,
        &Owner::new(Kind::Automatic, metadata, private_lifetime),
        None,
    )
}

fn private_parent(root: &File) -> io::Result<bool> {
    let metadata = root.metadata()?;
    Ok(metadata.uid() == nix::unistd::geteuid().as_raw() && metadata.mode() & 0o077 == 0)
}

pub(crate) fn private_automatic_lifetime(
    root: &File,
    name: &OsStr,
    metadata: &Metadata,
) -> io::Result<bool> {
    Ok(read(root, name)?.is_some_and(|owner| {
        owner.kind == Kind::Automatic && owner.matches(metadata) && owner.private_lifetime
    }))
}

pub(crate) fn private_retirement_lifetime(
    root: &File,
    name: &OsStr,
    metadata: &Metadata,
) -> io::Result<bool> {
    let Some(owners) = owners_directory(root, false)? else {
        return Ok(false);
    };
    Ok(
        read_stored(&owners, &retirement_name(name))?.is_some_and(|stored| {
            stored.owner.kind == Kind::Automatic
                && stored.owner.matches(metadata)
                && stored.owner.private_lifetime
        }),
    )
}

fn retirement_name(name: &OsStr) -> std::ffi::OsString {
    let mut key = std::ffi::OsString::from("spur:retired:");
    key.push(name);
    key
}

pub(crate) fn matches_retirement(
    root: &File,
    name: &OsStr,
    metadata: &Metadata,
) -> io::Result<bool> {
    validate_name(name)?;
    let Some(owners) = owners_directory(root, false)? else {
        return Ok(false);
    };
    Ok(
        read_stored(&owners, &retirement_name(name))?.is_some_and(|stored| {
            stored.owner.kind == Kind::Automatic && stored.owner.matches(metadata)
        }),
    )
}

pub(crate) fn forget_retirement(root: &File, name: &OsStr, metadata: &Metadata) -> io::Result<()> {
    validate_name(name)?;
    let Some(owners) = owners_directory(root, false)? else {
        return Ok(());
    };
    let name = retirement_name(name);
    let Some(stored) = read_stored(&owners, &name)? else {
        return Ok(());
    };
    if stored.owner.kind != Kind::Automatic || !stored.owner.matches(metadata) {
        return Ok(());
    }
    let current = fstatat(&owners, name.as_os_str(), AtFlags::AT_SYMLINK_NOFOLLOW)?;
    if current.st_dev != stored.metadata.dev() || current.st_ino != stored.metadata.ino() {
        return Err(io::Error::other("container retirement record changed"));
    }
    unlinkat(&owners, name.as_os_str(), UnlinkatFlags::NoRemoveDir)?;
    owners.sync_all()
}

pub(crate) fn prepare(root: &File, name: &OsStr, kind: Kind) -> io::Result<Prepared> {
    validate_name(name)?;
    let owners = owners_directory(root, true)?
        .ok_or_else(|| io::Error::other("container ownership directory is missing"))?;
    let previous = read_stored(&owners, name)?;
    let directory = match open_child(root, name, OFlag::O_RDONLY | OFlag::O_DIRECTORY) {
        Ok(directory) => {
            let metadata = directory.metadata()?;
            match &previous {
                Some(previous)
                    if previous.owner.kind == kind && previous.owner.matches(&metadata) => {}
                None if kind == Kind::Named => {
                    record(root, name, kind, &metadata)?;
                }
                _ => {
                    return Err(io::Error::other(
                        "existing container rootfs has unknown or different ownership",
                    ));
                }
            }
            return Ok(Prepared {
                directory,
                existed: true,
            });
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            if previous.as_ref().is_some_and(|previous| {
                previous.owner.kind == Kind::Named && kind == Kind::Automatic
            }) {
                return Err(io::Error::other(
                    "container name is reserved for persistent reuse",
                ));
            }
            mkdirat(
                root,
                name,
                Mode::S_IRWXU | Mode::S_IRGRP | Mode::S_IXGRP | Mode::S_IROTH | Mode::S_IXOTH,
            )?;
            root.sync_all()?;
            open_child(root, name, OFlag::O_RDONLY | OFlag::O_DIRECTORY)?
        }
        Err(error) => return Err(error),
    };
    let metadata = directory.metadata()?;
    require_entry(root, name, &metadata)?;
    if let Some(previous) = &previous {
        write_owner(
            &owners,
            name,
            &Owner::new(kind, &metadata, private_parent(root)?),
            Some(previous),
        )?;
    } else {
        record(root, name, kind, &metadata)?;
    }
    Ok(Prepared {
        directory,
        existed: false,
    })
}

pub(crate) fn forget_automatic(root: &File, name: &OsStr, metadata: &Metadata) -> io::Result<()> {
    validate_name(name)?;
    let Some(owners) = owners_directory(root, false)? else {
        return Ok(());
    };
    let Some(stored) = read_stored(&owners, name)? else {
        return Ok(());
    };
    if stored.owner.kind != Kind::Automatic || !stored.owner.matches(metadata) {
        return Ok(());
    }
    match fstatat(root, name, AtFlags::AT_SYMLINK_NOFOLLOW) {
        Err(nix::errno::Errno::ENOENT) => {}
        Ok(_) => return Ok(()),
        Err(error) => return Err(error.into()),
    }
    let current = fstatat(&owners, name, AtFlags::AT_SYMLINK_NOFOLLOW)?;
    if current.st_dev != stored.metadata.dev() || current.st_ino != stored.metadata.ino() {
        return Err(io::Error::other("container ownership record changed"));
    }
    unlinkat(&owners, name, UnlinkatFlags::NoRemoveDir)?;
    owners.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};

    fn fixture() -> (tempfile::TempDir, File) {
        let directory = tempfile::tempdir().expect("container root");
        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700))
            .expect("private container root");
        let root = File::open(directory.path()).expect("open container root");
        (directory, root)
    }

    #[test]
    fn automatic_setup_records_identity_before_image_contents_exist() {
        let (directory, root) = fixture();
        let prepared =
            prepare(&root, OsStr::new("job_1"), Kind::Automatic).expect("prepare rootfs");
        assert!(!prepared.existed);
        let metadata = prepared.directory.metadata().expect("rootfs metadata");
        assert!(matches_automatic(&root, OsStr::new("job_1"), &metadata).expect("read owner"));
        assert_eq!(
            std::fs::metadata(directory.path().join(OWNER_DIRECTORY))
                .expect("owners")
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(directory.path().join(OWNER_DIRECTORY).join("job_1"))
                .expect("record")
                .mode()
                & 0o777,
            0o600
        );
    }

    #[test]
    fn unknown_roots_are_preserved_and_named_reuse_records_provenance() {
        let (directory, root) = fixture();
        std::fs::create_dir(directory.path().join("job_1")).expect("legacy rootfs");
        std::fs::write(directory.path().join("job_1/marker"), "legacy").expect("legacy contents");
        assert!(prepare(&root, OsStr::new("job_1"), Kind::Automatic).is_err());
        let prepared = prepare(&root, OsStr::new("job_1"), Kind::Named).expect("named reuse");
        assert!(prepared.existed);
        assert_eq!(
            read(&root, OsStr::new("job_1"))
                .expect("owner")
                .expect("named owner")
                .kind,
            Kind::Named
        );
        assert!(prepare(&root, OsStr::new("job_1"), Kind::Automatic).is_err());
        assert_eq!(
            std::fs::read_to_string(directory.path().join("job_1/marker")).expect("marker"),
            "legacy"
        );
    }

    #[test]
    fn named_setup_cannot_take_an_automatic_root() {
        let (_directory, root) = fixture();
        prepare(&root, OsStr::new("step_1_0"), Kind::Automatic).expect("automatic rootfs");
        assert!(prepare(&root, OsStr::new("step_1_0"), Kind::Named).is_err());
    }

    #[test]
    fn a_removed_overlay_base_gets_fresh_automatic_provenance() {
        let (directory, root) = fixture();
        let original = prepare(&root, OsStr::new("job_1"), Kind::Automatic).expect("original");
        let old = original.directory.metadata().expect("original metadata");
        std::fs::remove_dir(directory.path().join("job_1")).expect("overlay failure removes base");
        let fallback = prepare(&root, OsStr::new("job_1"), Kind::Automatic).expect("fallback");
        let new = fallback.directory.metadata().expect("fallback metadata");
        assert_ne!(old.ino(), new.ino());
        assert!(matches_automatic(&root, OsStr::new("job_1"), &new).expect("fresh owner"));
        assert!(!matches_automatic(&root, OsStr::new("job_1"), &old).expect("old identity"));
    }

    #[test]
    fn replacement_directories_are_never_adopted() {
        let (directory, root) = fixture();
        prepare(&root, OsStr::new("job_1"), Kind::Automatic).expect("original");
        std::fs::rename(
            directory.path().join("job_1"),
            directory.path().join("saved"),
        )
        .expect("save original");
        std::fs::create_dir(directory.path().join("job_1")).expect("replacement");
        assert!(prepare(&root, OsStr::new("job_1"), Kind::Automatic).is_err());
        assert!(prepare(&root, OsStr::new("job_1"), Kind::Named).is_err());
    }

    #[test]
    fn unsafe_and_unbounded_records_fail_closed() {
        let (directory, root) = fixture();
        let prepared = prepare(&root, OsStr::new("job_1"), Kind::Automatic).expect("rootfs");
        let metadata = prepared.directory.metadata().expect("metadata");
        let record_path = directory.path().join(OWNER_DIRECTORY).join("job_1");
        std::fs::write(&record_path, vec![b' '; (MAX_OWNER_BYTES + 1) as usize])
            .expect("oversized record");
        assert!(matches_automatic(&root, OsStr::new("job_1"), &metadata).is_err());
        std::fs::remove_file(&record_path).expect("remove oversized record");
        symlink(directory.path().join("job_1"), &record_path).expect("record symlink");
        assert!(read(&root, OsStr::new("job_1")).is_err());
        std::fs::remove_file(&record_path).expect("remove link");
        nix::unistd::mkfifo(&record_path, Mode::S_IRUSR | Mode::S_IWUSR).expect("record fifo");
        assert!(read(&root, OsStr::new("job_1")).is_err());
        std::fs::remove_file(&record_path).expect("remove fifo");
        record(&root, OsStr::new("job_1"), Kind::Automatic, &metadata).expect("restore record");
        std::fs::set_permissions(
            directory.path().join(OWNER_DIRECTORY),
            std::fs::Permissions::from_mode(0o777),
        )
        .expect("unsafe directory");
        assert!(read(&root, OsStr::new("job_1")).is_err());
    }

    #[test]
    fn cleanup_forgets_only_the_removed_automatic_identity() {
        let (directory, root) = fixture();
        let prepared = prepare(&root, OsStr::new("job_1"), Kind::Automatic).expect("rootfs");
        let metadata = prepared.directory.metadata().expect("metadata");
        forget_automatic(&root, OsStr::new("job_1"), &metadata).expect("still exists");
        assert!(read(&root, OsStr::new("job_1"))
            .expect("retained owner")
            .is_some());
        std::fs::remove_dir(directory.path().join("job_1")).expect("remove rootfs");
        forget_automatic(&root, OsStr::new("job_1"), &metadata).expect("forget owner");
        assert!(read(&root, OsStr::new("job_1"))
            .expect("owner absent")
            .is_none());
    }
}

#[cfg(test)]
mod compatibility_tests {
    #[test]
    fn old_ownership_records_do_not_claim_a_private_lifetime() {
        let owner: super::Owner =
            serde_json::from_str(r#"{"version":1,"kind":"automatic","device":1,"inode":2}"#)
                .expect("released ownership record");
        assert!(!owner.private_lifetime);
    }
}
