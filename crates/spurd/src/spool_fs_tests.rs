// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use super::*;
use nix::fcntl::openat;
use nix::sys::stat::{mkdirat, Mode};
use std::io::Write;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::process::Command;

fn run_child(mut command: Command, test: &str, marker: &str, value: &str, ignored: bool) {
    let (_, module) = module_path!().split_once("::").unwrap();
    let name = format!("{module}::{test}");
    command
        .args(["--exact", &name, "--nocapture", "--test-threads=1"])
        .env(marker, value);
    if ignored {
        command.arg("--ignored");
    }
    let output = command.output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && stdout.contains("running 1 test"),
        "child {name} ({value}) failed: {}\n{stdout}\n{stderr}",
        output.status
    );
}

fn isolate(test: &str, marker: &str, value: &str, ignored: bool) {
    run_child(
        Command::new(std::env::current_exe().unwrap()),
        test,
        marker,
        value,
        ignored,
    );
}

fn deny_syscall(syscall: libc::c_long, errno: i32) {
    let mut filter = [
        libc::sock_filter {
            code: (libc::BPF_LD | libc::BPF_W | libc::BPF_ABS) as u16,
            jt: 0,
            jf: 0,
            k: 0,
        },
        libc::sock_filter {
            code: (libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K) as u16,
            jt: 0,
            jf: 1,
            k: syscall as u32,
        },
        libc::sock_filter {
            code: (libc::BPF_RET | libc::BPF_K) as u16,
            jt: 0,
            jf: 0,
            k: libc::SECCOMP_RET_ERRNO | errno as u32,
        },
        libc::sock_filter {
            code: (libc::BPF_RET | libc::BPF_K) as u16,
            jt: 0,
            jf: 0,
            k: libc::SECCOMP_RET_ALLOW,
        },
    ];
    let program = libc::sock_fprog {
        len: filter.len() as u16,
        filter: filter.as_mut_ptr(),
    };
    assert_eq!(
        unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) },
        0,
        "{}",
        io::Error::last_os_error()
    );
    assert_eq!(
        unsafe {
            libc::prctl(
                libc::PR_SET_SECCOMP,
                libc::SECCOMP_MODE_FILTER,
                &program as *const libc::sock_fprog,
                0,
                0,
            )
        },
        0,
        "{}",
        io::Error::last_os_error()
    );
}

fn deny_openat2(errno: i32) {
    deny_syscall(libc::SYS_openat2, errno);
    let anchor = File::open("/").unwrap();
    let denied = nix::fcntl::openat2(
        &anchor,
        Path::new("."),
        OpenHow::new().flags(OFlag::O_RDONLY | OFlag::O_DIRECTORY),
    )
    .unwrap_err();
    assert_eq!(denied as i32, errno);
}

fn fixture() -> (tempfile::TempDir, PathBuf) {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("spool");
    std::fs::create_dir(&root).unwrap();
    std::fs::create_dir(root.join(".proc")).unwrap();
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
    (directory, root)
}

fn exercise_cleanup_safety() {
    let (directory, root) = fixture();
    let outside = directory.path().join("outside");
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("sentinel"), "untouched").unwrap();
    std::fs::create_dir_all(root.join("job1/nested")).unwrap();
    std::fs::write(root.join("job1/nested/output"), "stale output").unwrap();
    symlink(&outside, root.join("job1/outside-link")).unwrap();
    symlink("missing", root.join("job1/dangling-link")).unwrap();
    symlink(&outside, root.join("job2")).unwrap();
    let root_link = directory.path().join("spool-link");
    symlink(&root, &root_link).unwrap();

    let spool_root = SpoolRoot::open(root_link.clone()).unwrap();
    let candidates = spool_root.candidates(SpoolKind::Spool).unwrap();
    assert_eq!(
        spool_root.entry_path(&candidates[0]),
        std::fs::canonicalize(&root).unwrap().join("job1")
    );
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].job_id, 1);
    let error = cleanup_job_spool_under(&root_link, 2).unwrap_err();
    assert_eq!(
        kept_reason(&error),
        Some("entry is a symlink, not followed")
    );
    cleanup_job_spool_under(&root_link, 1).unwrap();
    assert!(!root.join("job1").exists());
    assert!(root.join("job2").is_symlink());
    assert_eq!(
        std::fs::read_to_string(outside.join("sentinel")).unwrap(),
        "untouched"
    );
}

#[test]
fn cleanup_unlinks_symlinks_without_following_them() {
    exercise_cleanup_safety();
}

#[test]
fn cleanup_streams_directories_larger_than_one_read() {
    let (_directory, root) = fixture();
    std::fs::create_dir_all(root.join("job1/wide")).unwrap();
    for i in 0..(READ_CHUNK * 2 + 7) {
        std::fs::write(root.join(format!("job1/wide/f{i}")), "x").unwrap();
    }
    cleanup_job_spool_under(&root, 1).unwrap();
    assert!(!root.join("job1").exists());
}

#[test]
fn traversal_refuses_a_name_it_already_handed_out() {
    let (_directory, root) = fixture();
    std::fs::create_dir(root.join("job1")).unwrap();
    std::fs::write(root.join("job1/output"), "retained").unwrap();
    let directory = open_directory(&root.join("job1")).unwrap();
    let mut frame = TraversalFrame::new(directory, None);
    assert_eq!(frame.next_name().unwrap(), Some(OsString::from("output")));
    let error = frame.next_name().unwrap_err();
    assert_eq!(kept_reason(&error), Some("kept changing during cleanup"));
}

#[test]
fn cleanup_stops_at_its_deadline_and_keeps_the_spool() {
    let (_directory, root) = fixture();
    std::fs::create_dir(root.join("job1")).unwrap();
    std::fs::write(root.join("job1/output"), "retained").unwrap();
    let spool_root = SpoolRoot::open(root.clone()).unwrap();
    let spool = spool_root
        .candidates(SpoolKind::Spool)
        .unwrap()
        .pop()
        .unwrap();
    let error = spool_root
        .delete(&spool, &Bound::until(Instant::now()))
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    assert_eq!(kept_reason(&error), Some("cleanup time budget exhausted"));
    assert!(root.join("job1/output").is_file());
}

#[test]
fn completion_keeps_writable_roots_that_cannot_fence_deletion() {
    let (_directory, root) = fixture();
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o777)).unwrap();
    std::fs::create_dir(root.join("job1")).unwrap();
    std::fs::write(root.join("job1/step0.out"), "stale output").unwrap();
    assert!(SpoolRoot::open(root.clone()).is_err());
    assert!(cleanup_job_spool_under(&root, 1).is_err());
    assert!(root.join("job1/step0.out").is_file());
}

#[test]
#[ignore = "requires root to create a spool root owned by another UID"]
fn completion_keeps_foreign_roots_that_cannot_fence_deletion() {
    assert_eq!(nix::unistd::geteuid().as_raw(), 0);
    let (_directory, root) = fixture();
    std::fs::create_dir(root.join("job1")).unwrap();
    std::fs::write(root.join("job1/step0.out"), "stale output").unwrap();
    nix::unistd::chown(&root, Some(nix::unistd::Uid::from_raw(1)), None).unwrap();
    assert!(SpoolRoot::open(root.clone()).is_err());
    assert!(cleanup_job_spool_under(&root, 1).is_err());
    assert!(root.join("job1/step0.out").is_file());
}

#[test]
fn cleanup_without_openat2() {
    const CHILD: &str = "SPUR_SPOOL_FS_COMPAT_ERRNO";
    let Some(errno) = std::env::var_os(CHILD) else {
        for errno in [libc::ENOSYS, libc::EPERM, libc::EINVAL] {
            isolate("cleanup_without_openat2", CHILD, &errno.to_string(), false);
        }
        return;
    };
    deny_openat2(errno.to_str().unwrap().parse().unwrap());
    exercise_cleanup_safety();
    child_names_cannot_escape_the_parent();
    cleanup_rejects_replaced_roots_and_jobs();
}

#[test]
fn cleanup_preserves_other_openat2_errors() {
    const CHILD: &str = "SPUR_SPOOL_FS_DENIED_ERRNO";
    let Some(errno) = std::env::var_os(CHILD) else {
        for errno in [libc::EACCES, libc::ELOOP, libc::EXDEV] {
            isolate(
                "cleanup_preserves_other_openat2_errors",
                CHILD,
                &errno.to_string(),
                false,
            );
        }
        return;
    };
    let errno = errno.to_str().unwrap().parse().unwrap();
    deny_openat2(errno);
    let (_directory, root) = fixture();
    std::fs::create_dir(root.join("job1")).unwrap();
    std::fs::write(root.join("job1/output"), "retained").unwrap();
    let error = cleanup_job_spool_under(&root, 1).unwrap_err();
    assert_eq!(error.raw_os_error(), Some(errno));
    assert_eq!(
        std::fs::read_to_string(root.join("job1/output")).unwrap(),
        "retained"
    );
}

#[test]
fn child_names_cannot_escape_the_parent() {
    let (_directory, root) = fixture();
    std::fs::create_dir(root.join("nested")).unwrap();
    let parent = open_directory(&root).unwrap();
    for name in [
        "",
        "..",
        "../spool",
        "/",
        "nested/.",
        "nested/",
        "nested/..",
    ] {
        assert!(
            open_child(
                &parent,
                OsStr::new(name),
                OFlag::O_RDONLY | OFlag::O_DIRECTORY
            )
            .is_err(),
            "accepted invalid child name {name:?}"
        );
    }
    assert!(open_child(
        &parent,
        OsStr::new("."),
        OFlag::O_RDONLY | OFlag::O_DIRECTORY
    )
    .is_ok());
}

#[test]
fn cleanup_rejects_replaced_roots_and_jobs() {
    let (directory, root) = fixture();
    std::fs::create_dir(root.join("job1")).unwrap();
    std::fs::write(root.join("job1/output"), "original").unwrap();
    let spool_root = SpoolRoot::open(root.clone()).unwrap();
    let spool = spool_root
        .candidates(SpoolKind::Spool)
        .unwrap()
        .pop()
        .unwrap();
    std::fs::rename(root.join("job1"), root.join("retained-job")).unwrap();
    std::fs::create_dir(root.join("job1")).unwrap();
    std::fs::write(root.join("job1/output"), "replacement").unwrap();
    assert!(spool_root.delete(&spool, &Bound::default()).is_err());
    assert_eq!(
        std::fs::read_to_string(root.join("job1/output")).unwrap(),
        "replacement"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("retained-job/output")).unwrap(),
        "original"
    );

    let spool = spool_root
        .candidates(SpoolKind::Spool)
        .unwrap()
        .pop()
        .unwrap();
    let retained = directory.path().join("retained-root");
    std::fs::rename(&root, &retained).unwrap();
    std::fs::create_dir(&root).unwrap();
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(spool_root.delete(&spool, &Bound::default()).is_err());
    assert_eq!(
        std::fs::read_to_string(retained.join("job1/output")).unwrap(),
        "replacement"
    );
}

fn raw_directory(parent: &File, name: &str) -> nix::Result<File> {
    openat(
        parent,
        name,
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW,
        Mode::empty(),
    )
    .map(Into::into)
}

struct DeepSpool {
    _directory: tempfile::TempDir,
    root: PathBuf,
}

impl DeepSpool {
    fn new(depth: usize) -> Self {
        let (directory, root) = fixture();
        std::fs::create_dir(root.join("job1")).unwrap();
        let fixture = Self {
            _directory: directory,
            root,
        };
        let mut current = File::open(fixture.root.join("job1")).unwrap();
        for _ in 0..depth {
            mkdirat(&current, "d", Mode::from_bits_truncate(0o700)).unwrap();
            current = raw_directory(&current, "d").unwrap();
        }
        let mut leaf: File = openat(
            &current,
            "leaf",
            OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_CLOEXEC,
            Mode::from_bits_truncate(0o600),
        )
        .unwrap()
        .into();
        leaf.write_all(b"retained until cleanup").unwrap();
        fixture
    }
}

impl Drop for DeepSpool {
    fn drop(&mut self) {
        // Deep fixtures exceed PATH_MAX; clean them with a constant number of descriptors.
        let Ok(root) = File::open(&self.root) else {
            return;
        };
        let Ok(mut current) = raw_directory(&root, "job1") else {
            return;
        };
        let mut depth = 0;
        while let Ok(child) = raw_directory(&current, "d") {
            current = child;
            depth += 1;
        }
        let _ = unlinkat(&current, "leaf", UnlinkatFlags::NoRemoveDir);
        for _ in 0..depth {
            let Ok(parent) = raw_directory(&current, "..") else {
                return;
            };
            if unlinkat(&parent, "d", UnlinkatFlags::RemoveDir).is_err() {
                return;
            }
            current = parent;
        }
        let _ = unlinkat(&root, "job1", UnlinkatFlags::RemoveDir);
    }
}

fn set_fd_limit(soft: libc::rlim_t) {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    assert_eq!(
        unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) },
        0
    );
    assert!(
        limit.rlim_max >= soft,
        "RLIMIT_NOFILE hard limit is below {soft}"
    );
    limit.rlim_cur = soft;
    assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) }, 0);
}

#[test]
fn traversal_fd_exhaustion_retains_the_spool() {
    const CHILD: &str = "SPUR_SPOOL_FS_LOW_FD_CHILD";
    if std::env::var_os(CHILD).is_none() {
        isolate(
            "traversal_fd_exhaustion_retains_the_spool",
            CHILD,
            "1",
            false,
        );
        return;
    }
    let fixture = DeepSpool::new(128);
    let root = SpoolRoot::open(fixture.root.clone()).unwrap();
    let spool = root.candidates(SpoolKind::Spool).unwrap().pop().unwrap();
    set_fd_limit(32);
    assert_eq!(
        root.delete(&spool, &Bound::default())
            .unwrap_err()
            .raw_os_error(),
        Some(libc::EMFILE)
    );
    assert!(fixture.root.join("job1").is_dir());
}

#[test]
fn cleanup_keeps_spools_deeper_than_the_traversal_limit() {
    let fixture = DeepSpool::new(MAX_SPOOL_DEPTH + 8);
    let error = cleanup_job_spool_under(&fixture.root, 1).unwrap_err();
    assert_eq!(kept_reason(&error), Some("deeper than the traversal limit"));
    assert!(fixture.root.join("job1").is_dir());

    let fixture = DeepSpool::new(MAX_SPOOL_DEPTH - 2);
    cleanup_job_spool_under(&fixture.root, 1).unwrap();
    assert!(!fixture.root.join("job1").exists());
}

struct MountedPaths(Vec<PathBuf>);

impl Drop for MountedPaths {
    fn drop(&mut self) {
        for path in self.0.iter().rev() {
            let _ = nix::mount::umount2(path, nix::mount::MntFlags::MNT_DETACH);
        }
    }
}

#[test]
#[ignore = "requires unshare with user and mount namespaces"]
fn fallback_rejects_same_filesystem_bind_mounts() {
    const CHILD: &str = "SPUR_SPOOL_FS_MOUNT_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let mut command = Command::new("unshare");
        command
            .args([
                "--user",
                "--map-root-user",
                "--mount",
                "--propagation",
                "private",
            ])
            .arg(std::env::current_exe().unwrap());
        run_child(
            command,
            "fallback_rejects_same_filesystem_bind_mounts",
            CHILD,
            "1",
            true,
        );
        return;
    }
    let (directory, root) = fixture();
    let target = directory.path().join("outside");
    std::fs::create_dir(&target).unwrap();
    std::fs::write(target.join("sentinel"), "untouched").unwrap();
    std::fs::create_dir(root.join("job1")).unwrap();
    std::fs::create_dir_all(root.join("job2/mounted")).unwrap();
    std::fs::create_dir(root.join("job3")).unwrap();
    let mut mounts = MountedPaths(Vec::new());
    for path in [root.join("job1"), root.join("job2/mounted")] {
        nix::mount::mount(
            Some(target.as_path()),
            &path,
            None::<&str>,
            nix::mount::MsFlags::MS_BIND,
            None::<&str>,
        )
        .unwrap();
        mounts.0.push(path.clone());
        assert_eq!(
            std::fs::metadata(&path).unwrap().dev(),
            std::fs::metadata(&root).unwrap().dev()
        );
    }
    deny_openat2(libc::ENOSYS);
    let spool_root = SpoolRoot::open(root.clone()).unwrap();
    let candidates = spool_root.candidates(SpoolKind::Spool).unwrap();
    assert_eq!(
        candidates
            .iter()
            .map(|spool| spool.job_id)
            .collect::<std::collections::BTreeSet<_>>(),
        [2, 3].into_iter().collect()
    );
    for id in [1, 2] {
        let error = cleanup_job_spool_under(&root, id).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EXDEV));
        assert_eq!(
            kept_reason(&error),
            Some("contains a mount point, not crossed")
        );
    }
    cleanup_job_spool_under(&root, 3).unwrap();
    assert_eq!(
        std::fs::read_to_string(target.join("sentinel")).unwrap(),
        "untouched"
    );
}

#[test]
fn rootfs_names_are_parsed_strictly() {
    for (name, id) in [
        ("job_7", 7),
        ("step_7_2", 7),
        ("step_7_0", 7),
        ("job_4294967295", u32::MAX),
    ] {
        assert_eq!(
            canonical_rootfs_job_id(OsStr::new(name)),
            Some(id),
            "{name}"
        );
    }
    for name in [
        "job_",
        "job_0",
        "job_07",
        "job7",
        "step_7",
        "step_7_",
        "step_7_00",
        "step_0_1",
        "step_07_1",
        "step_7_2_3",
        "job_7_1",
        "my-image",
        "job_-1",
        "job_4294967296",
    ] {
        assert_eq!(canonical_rootfs_job_id(OsStr::new(name)), None, "{name}");
    }
}

fn record_automatic_rootfs(root: &Path, name: &str) {
    let directory = File::open(root).unwrap();
    let metadata = std::fs::metadata(root.join(name)).unwrap();
    crate::rootfs_owner::record(
        &directory,
        OsStr::new(name),
        crate::rootfs_owner::Kind::Automatic,
        &metadata,
    )
    .unwrap();
}

#[test]
fn rootfs_discovery_keeps_unknown_named_and_replaced_directories() {
    let (_directory, root) = fixture();
    for name in ["job_1", "job_2", "job_3", "job_4"] {
        std::fs::create_dir(root.join(name)).unwrap();
    }
    let directory = File::open(&root).unwrap();
    crate::rootfs_owner::record(
        &directory,
        OsStr::new("job_2"),
        crate::rootfs_owner::Kind::Named,
        &std::fs::metadata(root.join("job_2")).unwrap(),
    )
    .unwrap();
    record_automatic_rootfs(&root, "job_3");
    record_automatic_rootfs(&root, "job_4");
    std::fs::rename(root.join("job_3"), root.join("saved")).unwrap();
    std::fs::create_dir(root.join("job_3")).unwrap();
    let spool_root = SpoolRoot::open(root.clone()).unwrap();
    let candidates = spool_root.candidates(SpoolKind::Rootfs).unwrap();
    assert_eq!(
        candidates
            .iter()
            .map(|spool| spool.job_id)
            .collect::<Vec<_>>(),
        [4]
    );
    for name in ["job_1", "job_2", "job_3", "job_4"] {
        assert!(root.join(name).is_dir());
    }
}

#[test]
fn ordinary_rootfs_candidates_do_not_retain_discovery_descriptors() {
    let (_directory, root) = fixture();
    for id in 1..=16 {
        let name = format!("job_{id}");
        std::fs::create_dir(root.join(&name)).unwrap();
        record_automatic_rootfs(&root, &name);
    }
    let spool_root = SpoolRoot::open(root).unwrap();
    let candidates = spool_root.candidates(SpoolKind::Rootfs).unwrap();
    assert_eq!(candidates.len(), 16);
    assert!(candidates
        .iter()
        .all(|candidate| candidate.ownership_pin_fd().is_none()));
    assert!(candidates
        .iter()
        .all(|candidate| candidate.top_mount_id == Some(mount_id(&spool_root.directory).unwrap())));
}

#[test]
fn moving_a_rootfs_to_trash_forgets_only_its_automatic_record() {
    let (_directory, root) = fixture();
    std::fs::create_dir(root.join("job_1")).unwrap();
    record_automatic_rootfs(&root, "job_1");
    let spool_root = SpoolRoot::open(root).unwrap();
    let spool = spool_root
        .candidates(SpoolKind::Rootfs)
        .unwrap()
        .pop()
        .unwrap();
    let trash = spool_root.trash().unwrap();
    spool_root.move_to(&spool, &trash).unwrap();
    spool_root.forget_rootfs_owner(&spool).unwrap();
    assert!(
        crate::rootfs_owner::read(&spool_root.directory, OsStr::new("job_1"))
            .unwrap()
            .is_none()
    );
}

#[test]
fn owned_rootfs_cleanup_preserves_named_unknown_replaced_and_linked_entries() {
    let (directory, root) = fixture();
    let outside = directory.path().join("outside");
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("sentinel"), "untouched").unwrap();
    for name in ["job_1", "job_2", "job_3", "job_5"] {
        std::fs::create_dir(root.join(name)).unwrap();
        std::fs::write(root.join(name).join("sentinel"), name).unwrap();
    }
    record_automatic_rootfs(&root, "job_1");
    record_automatic_rootfs(&root, "job_5");
    symlink(&outside, root.join("job_1/link")).unwrap();
    symlink(&outside, root.join("job_4")).unwrap();
    let parent = File::open(&root).unwrap();
    crate::rootfs_owner::record(
        &parent,
        OsStr::new("job_3"),
        crate::rootfs_owner::Kind::Named,
        &std::fs::metadata(root.join("job_3")).unwrap(),
    )
    .unwrap();
    std::fs::rename(root.join("job_5"), root.join("saved")).unwrap();
    std::fs::create_dir(root.join("job_5")).unwrap();
    std::fs::write(root.join("job_5/sentinel"), "replacement").unwrap();
    let spool_root = SpoolRoot::open(root.clone()).unwrap();
    spool_root
        .cleanup_owned_rootfs(OsStr::new("job_1"), &root.join(".proc"))
        .unwrap();
    spool_root
        .cleanup_owned_rootfs(OsStr::new("job_99"), &root.join(".proc"))
        .unwrap();
    assert!(!root.join("job_1").exists());
    for name in ["job_2", "job_3", "job_5"] {
        assert_eq!(
            kept_reason(
                &spool_root
                    .cleanup_owned_rootfs(OsStr::new(name), &root.join(".proc"))
                    .unwrap_err()
            ),
            Some("automatic ownership is unconfirmed")
        );
        assert!(root.join(name).join("sentinel").is_file());
    }
    assert_eq!(
        kept_reason(
            &spool_root
                .cleanup_owned_rootfs(OsStr::new("job_4"), &root.join(".proc"))
                .unwrap_err()
        ),
        Some("entry is a symlink, not followed")
    );
    assert!(root.join("job_4").is_symlink());
    assert!(root.join("saved/sentinel").is_file());
    assert!(crate::rootfs_owner::read(&parent, OsStr::new("job_1"))
        .unwrap()
        .is_none());
    assert_eq!(
        std::fs::read_to_string(outside.join("sentinel")).unwrap(),
        "untouched"
    );
}

#[test]
#[ignore = "requires unshare with user and mount namespaces"]
fn owned_rootfs_cleanup_unmounts_a_bind_without_deleting_its_source() {
    const CHILD: &str = "SPUR_SPOOL_FS_OWNED_BIND_CHILD";
    if enter_private_mount_namespace(
        "owned_rootfs_cleanup_unmounts_a_bind_without_deleting_its_source",
        CHILD,
    ) {
        return;
    }
    let (directory, root) = fixture();
    let outside = directory.path().join("outside");
    let layer = root.join("job_1/layer");
    std::fs::create_dir_all(&layer).unwrap();
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("sentinel"), "untouched").unwrap();
    record_automatic_rootfs(&root, "job_1");
    nix::mount::mount(
        Some(&outside),
        &layer,
        None::<&str>,
        nix::mount::MsFlags::MS_BIND,
        None::<&str>,
    )
    .unwrap();
    let _mounts = MountedPaths(vec![layer]);
    let spool_root = SpoolRoot::open(root.clone()).unwrap();
    spool_root
        .cleanup_owned_rootfs(OsStr::new("job_1"), &root.join(".proc"))
        .unwrap();
    assert!(!root.join("job_1").exists());
    assert_eq!(
        std::fs::read_to_string(outside.join("sentinel")).unwrap(),
        "untouched"
    );
}

#[test]
#[ignore = "requires unshare with user and mount namespaces"]
fn owned_rootfs_cleanup_keeps_a_busy_mount_and_its_record() {
    const CHILD: &str = "SPUR_SPOOL_FS_OWNED_BUSY_CHILD";
    if enter_private_mount_namespace(
        "owned_rootfs_cleanup_keeps_a_busy_mount_and_its_record",
        CHILD,
    ) {
        return;
    }
    let (_directory, root) = fixture();
    let layer = root.join("job_1/upper");
    std::fs::create_dir_all(&layer).unwrap();
    record_automatic_rootfs(&root, "job_1");
    let mut mounts = MountedPaths(Vec::new());
    mount_tmpfs(&layer, &mut mounts);
    std::fs::write(layer.join("sentinel"), "busy").unwrap();
    let busy = File::open(layer.join("sentinel")).unwrap();
    let spool_root = SpoolRoot::open(root.clone()).unwrap();
    assert_eq!(
        kept_reason(
            &spool_root
                .cleanup_owned_rootfs(OsStr::new("job_1"), &root.join(".proc"))
                .unwrap_err()
        ),
        Some(UNMOUNT_FAILED)
    );
    assert_eq!(
        std::fs::read_to_string(layer.join("sentinel")).unwrap(),
        "busy"
    );
    assert!(
        crate::rootfs_owner::read(&spool_root.directory, OsStr::new("job_1"))
            .unwrap()
            .is_some()
    );
    drop(busy);
    spool_root
        .cleanup_owned_rootfs(OsStr::new("job_1"), &root.join(".proc"))
        .unwrap();
    assert!(!root.join("job_1").exists());
}

#[test]
fn rootfs_unmount_rejects_replaced_roots_and_entries_before_side_effects() {
    for replace_root in [false, true] {
        let (directory, root) = fixture();
        let entry = root.join("job_1");
        std::fs::create_dir(&entry).unwrap();
        record_automatic_rootfs(&root, "job_1");
        let spool_root = SpoolRoot::open(root.clone()).unwrap();
        let spool = spool_root
            .candidates(SpoolKind::Rootfs)
            .unwrap()
            .pop()
            .unwrap();
        let replaced = if replace_root { &root } else { &entry };
        std::fs::rename(replaced, directory.path().join("saved")).unwrap();
        std::fs::create_dir(replaced).unwrap();
        std::fs::set_permissions(replaced, std::fs::Permissions::from_mode(0o700)).unwrap();
        if replace_root {
            std::fs::create_dir(&entry).unwrap();
        }
        std::fs::write(entry.join("replacement"), "untouched").unwrap();
        let error = spool_root
            .unmount_beneath(&spool, &directory.path().join("missing-mountinfo"))
            .unwrap_err();
        assert_eq!(kept_reason(&error), Some(CHANGED));
        assert_eq!(
            std::fs::read_to_string(entry.join("replacement")).unwrap(),
            "untouched"
        );
    }
}

fn enter_private_mount_namespace(test: &str, marker: &str) -> bool {
    if std::env::var_os(marker).is_some() {
        return false;
    }
    let mut command = Command::new("unshare");
    command
        .args([
            "--user",
            "--map-root-user",
            "--mount",
            "--propagation",
            "private",
        ])
        .arg(std::env::current_exe().unwrap());
    run_child(command, test, marker, "1", true);
    true
}

fn enter_private_proc_namespace(test: &str, marker: &str) -> bool {
    if std::env::var_os(marker).is_some() {
        return false;
    }
    let mut command = Command::new("unshare");
    command
        .args([
            "--user",
            "--map-root-user",
            "--mount",
            "--pid",
            "--fork",
            "--mount-proc",
            "--propagation",
            "private",
        ])
        .arg(std::env::current_exe().unwrap());
    run_child(command, test, marker, "1", true);
    true
}

fn mount_tmpfs(path: &Path, mounts: &mut MountedPaths) {
    nix::mount::mount(
        Some("tmpfs"),
        path,
        Some("tmpfs"),
        nix::mount::MsFlags::empty(),
        Some("mode=700"),
    )
    .unwrap();
    mounts.0.push(path.to_owned());
}

#[test]
fn overlay_cleanup_requires_a_known_private_parent_mount() {
    let (directory, root) = fixture();
    let base = File::open(&root).unwrap();
    let id = mount_id(&base).unwrap();
    let mountinfo = directory.path().join("mountinfo");
    for propagation in [
        "shared:1",
        "master:1",
        "propagate_from:1",
        "unbindable",
        "unknown:1",
    ] {
        std::fs::write(
            &mountinfo,
            format!("{id} 0 0:1 / / rw {propagation} - ext4 none rw\n"),
        )
        .unwrap();
        assert!(!overlay_cleanup_available_with_mountinfo(&base, &mountinfo).unwrap());
    }
    std::fs::write(
        &mountinfo,
        format!("{} 0 0:1 / / rw - ext4 none rw\n", id + 1),
    )
    .unwrap();
    assert!(overlay_cleanup_available_with_mountinfo(&base, &mountinfo).is_err());
}

#[test]
#[ignore = "requires unshare with user and mount namespaces"]
fn overlay_cleanup_capability_tracks_the_pinned_parent_without_changing_mounts() {
    const CHILD: &str = "SPUR_SPOOL_FS_OVERLAY_CAPABILITY_CHILD";
    if enter_private_mount_namespace(
        "overlay_cleanup_capability_tracks_the_pinned_parent_without_changing_mounts",
        CHILD,
    ) {
        return;
    }
    let (_directory, root) = fixture();
    let mut mounts = MountedPaths(Vec::new());
    mount_tmpfs(&root, &mut mounts);
    let entry = root.join("job_1");
    std::fs::create_dir(&entry).unwrap();
    std::fs::write(entry.join("sentinel"), "preserved").unwrap();
    let base = File::open(&entry).unwrap();
    let before = std::fs::read_to_string("/proc/self/mountinfo").unwrap();
    assert!(overlay_cleanup_available(&base).unwrap());
    assert_eq!(
        std::fs::read_to_string("/proc/self/mountinfo").unwrap(),
        before
    );
    nix::mount::mount(
        None::<&str>,
        &root,
        None::<&str>,
        nix::mount::MsFlags::MS_SHARED,
        None::<&str>,
    )
    .unwrap();
    let shared = std::fs::read_to_string("/proc/self/mountinfo").unwrap();
    assert!(!overlay_cleanup_available(&base).unwrap());
    assert_eq!(
        std::fs::read_to_string("/proc/self/mountinfo").unwrap(),
        shared
    );
    assert_eq!(
        std::fs::read_to_string(entry.join("sentinel")).unwrap(),
        "preserved"
    );
}

#[test]
#[ignore = "requires unshare with user and mount namespaces"]
fn overlay_cleanup_capability_refuses_independently_denied_syscalls() {
    const CHILD: &str = "SPUR_SPOOL_FS_OVERLAY_DENIED_CHILD";
    let Some(value) = std::env::var_os(CHILD) else {
        for syscall in [libc::SYS_open_tree, libc::SYS_move_mount, libc::SYS_umount2] {
            for errno in [libc::ENOSYS, libc::EPERM] {
                let mut command = Command::new("unshare");
                command
                    .args([
                        "--user",
                        "--map-root-user",
                        "--mount",
                        "--propagation",
                        "private",
                    ])
                    .arg(std::env::current_exe().unwrap());
                run_child(
                    command,
                    "overlay_cleanup_capability_refuses_independently_denied_syscalls",
                    CHILD,
                    &format!("{syscall}:{errno}"),
                    true,
                );
            }
        }
        return;
    };
    let (syscall, errno) = value.to_str().unwrap().split_once(':').unwrap();
    let syscall = syscall.parse().unwrap();
    let errno = errno.parse().unwrap();
    let (_directory, root) = fixture();
    let base = File::open(&root).unwrap();
    assert!(overlay_cleanup_available(&base).unwrap());
    let before = std::fs::read_to_string("/proc/self/mountinfo").unwrap();
    deny_syscall(syscall, errno);
    let error = overlay_cleanup_available(&base).unwrap_err();
    assert_eq!(error.raw_os_error(), Some(errno));
    assert_eq!(
        std::fs::read_to_string("/proc/self/mountinfo").unwrap(),
        before
    );
}

#[test]
#[ignore = "requires unshare with user and mount namespaces"]
fn mounted_rootfs_reopen_keeps_the_verified_underlying_directory() {
    const CHILD: &str = "SPUR_SPOOL_FS_UNDERLYING_CHILD";
    if enter_private_mount_namespace(
        "mounted_rootfs_reopen_keeps_the_verified_underlying_directory",
        CHILD,
    ) {
        return;
    }
    let (directory, root) = fixture();
    let entry = root.join("job_1");
    std::fs::create_dir(&entry).unwrap();
    std::fs::write(entry.join("underneath"), "original").unwrap();
    record_automatic_rootfs(&root, "job_1");
    let mut mounts = MountedPaths(Vec::new());
    mount_tmpfs(&entry, &mut mounts);
    std::fs::write(entry.join("on-mount"), "mounted").unwrap();
    let spool_root = SpoolRoot::open(root.clone()).unwrap();
    let spool = spool_root
        .candidates(SpoolKind::Rootfs)
        .unwrap()
        .pop()
        .unwrap();
    let unmounted = spool_root
        .unmount_beneath(&spool, Path::new("/proc/self/mountinfo"))
        .unwrap();
    assert!(unmounted.base);
    assert_eq!(unmounted.count, 1);
    let uncovered = spool_root.reopen(&spool, &unmounted).unwrap();
    assert_eq!(
        std::fs::read_to_string(entry.join("underneath")).unwrap(),
        "original"
    );
    std::fs::rename(&entry, directory.path().join("saved")).unwrap();
    std::fs::create_dir(&entry).unwrap();
    std::fs::write(entry.join("replacement"), "untouched").unwrap();
    assert_eq!(
        kept_reason(&spool_root.reopen(&spool, &unmounted).unwrap_err()),
        Some(CHANGED)
    );
    assert_eq!(
        kept_reason(
            &spool_root
                .reopen(&uncovered, &Unmounted::default())
                .unwrap_err()
        ),
        Some(CHANGED)
    );
    assert_eq!(
        std::fs::read_to_string(entry.join("replacement")).unwrap(),
        "untouched"
    );
}

#[test]
#[ignore = "requires unshare with user and mount namespaces"]
fn a_mounted_view_cannot_hide_a_replaced_underlying_rootfs() {
    const CHILD: &str = "SPUR_SPOOL_FS_UNDERLYING_REPLACEMENT_CHILD";
    if enter_private_mount_namespace(
        "a_mounted_view_cannot_hide_a_replaced_underlying_rootfs",
        CHILD,
    ) {
        return;
    }
    let (directory, root) = fixture();
    let entry = root.join("job_1");
    let holding = directory.path().join("holding-mount");
    let saved = directory.path().join("saved-original");
    std::fs::create_dir(&entry).unwrap();
    std::fs::create_dir(&holding).unwrap();
    std::fs::write(entry.join("underneath"), "original").unwrap();
    record_automatic_rootfs(&root, "job_1");
    let mut mounts = MountedPaths(Vec::new());
    mount_tmpfs(&entry, &mut mounts);
    std::fs::write(entry.join("mounted"), "same-view").unwrap();
    let spool_root = SpoolRoot::open(root.clone()).unwrap();
    let spool = spool_root
        .candidates(SpoolKind::Rootfs)
        .unwrap()
        .pop()
        .unwrap();
    assert!(spool.ownership_pin_fd().is_some());
    {
        let source = raw_mount_directory(&spool_root.directory, OsStr::new("job_1")).unwrap();
        let destination = open_directory(&holding).unwrap();
        move_pinned_mount(&source, &destination).unwrap();
    }
    std::fs::rename(&entry, &saved).unwrap();
    std::fs::create_dir(&entry).unwrap();
    std::fs::write(entry.join("underneath"), "replacement").unwrap();
    {
        let source = open_directory(&holding).unwrap();
        let destination = open_directory(&entry).unwrap();
        move_pinned_mount(&source, &destination).unwrap();
    }
    let current = spool_root
        .open_entry(SpoolKind::Rootfs, OsStr::new("job_1"))
        .unwrap();
    assert_eq!(
        inode_identity(&current.metadata().unwrap()),
        inode_identity(&spool.metadata)
    );
    assert_eq!(Some(mount_id(&current).unwrap()), spool.top_mount_id);
    drop(current);
    let error = spool_root
        .unmount_beneath(&spool, Path::new("/proc/self/mountinfo"))
        .unwrap_err();
    assert_eq!(kept_reason(&error), Some(CHANGED));
    assert_eq!(
        std::fs::read_to_string(entry.join("mounted")).unwrap(),
        "same-view"
    );
    assert_eq!(
        std::fs::read_to_string(saved.join("underneath")).unwrap(),
        "original"
    );
    nix::mount::umount2(&entry, MntFlags::empty()).unwrap();
    assert_eq!(
        std::fs::read_to_string(entry.join("underneath")).unwrap(),
        "replacement"
    );
}

#[test]
#[ignore = "requires unshare with user and mount namespaces"]
fn rootfs_unmount_keeps_mounts_on_replacement_directories() {
    const CHILD: &str = "SPUR_SPOOL_FS_REPLACEMENT_MOUNTS_CHILD";
    if enter_private_mount_namespace(
        "rootfs_unmount_keeps_mounts_on_replacement_directories",
        CHILD,
    ) {
        return;
    }
    for replace_root in [false, true] {
        let (directory, root) = fixture();
        let entry = root.join("job_1");
        std::fs::create_dir(&entry).unwrap();
        record_automatic_rootfs(&root, "job_1");
        let spool_root = SpoolRoot::open(root.clone()).unwrap();
        let spool = spool_root
            .candidates(SpoolKind::Rootfs)
            .unwrap()
            .pop()
            .unwrap();
        let replaced = if replace_root { &root } else { &entry };
        std::fs::rename(replaced, directory.path().join("saved")).unwrap();
        std::fs::create_dir(replaced).unwrap();
        std::fs::set_permissions(replaced, std::fs::Permissions::from_mode(0o700)).unwrap();
        if replace_root {
            std::fs::create_dir(&entry).unwrap();
        }
        let mut mounts = MountedPaths(Vec::new());
        mount_tmpfs(&entry, &mut mounts);
        std::fs::write(entry.join("on-mount"), "untouched").unwrap();
        assert_eq!(
            kept_reason(
                &spool_root
                    .unmount_beneath(&spool, Path::new("/proc/self/mountinfo"))
                    .unwrap_err()
            ),
            Some(CHANGED)
        );
        assert_eq!(
            std::fs::read_to_string(entry.join("on-mount")).unwrap(),
            "untouched"
        );
        assert!(read_mounts(Path::new("/proc/self/mountinfo"))
            .unwrap()
            .iter()
            .any(|mount| mount.point == entry));
    }
}

#[test]
#[ignore = "requires unshare with user and mount namespaces"]
fn an_unmount_target_keeps_mounts_when_its_parent_is_replaced() {
    const CHILD: &str = "SPUR_SPOOL_FS_UNMOUNT_PARENT_CHILD";
    if enter_private_mount_namespace(
        "an_unmount_target_keeps_mounts_when_its_parent_is_replaced",
        CHILD,
    ) {
        return;
    }
    let (directory, root) = fixture();
    let parent = root.join("job_1/parent");
    let mounted = parent.join("layer");
    let outside = directory.path().join("outside");
    std::fs::create_dir_all(&mounted).unwrap();
    std::fs::create_dir_all(outside.join("layer")).unwrap();
    let mut mounts = MountedPaths(Vec::new());
    mount_tmpfs(&mounted, &mut mounts);
    mount_tmpfs(&outside.join("layer"), &mut mounts);
    std::fs::write(outside.join("layer/sentinel"), "untouched").unwrap();
    let spool_root = SpoolRoot::open(root.clone()).unwrap();
    let mount = read_mounts(Path::new("/proc/self/mountinfo"))
        .unwrap()
        .into_iter()
        .find(|mount| mount.point == mounted)
        .unwrap();
    let target = MountTarget::open(
        &spool_root.directory,
        mounted.strip_prefix(&root).unwrap(),
        &mount,
    )
    .unwrap()
    .unwrap();
    let saved = directory.path().join("saved");
    std::fs::rename(&parent, &saved).unwrap();
    mounts.0[0] = saved.join("layer");
    symlink(&outside, &parent).unwrap();
    assert_eq!(
        kept_reason(&target.unmount(&spool_root.trash().unwrap()).unwrap_err()),
        Some(CHANGED)
    );
    assert_eq!(
        std::fs::read_to_string(outside.join("layer/sentinel")).unwrap(),
        "untouched"
    );
    assert!(read_mounts(Path::new("/proc/self/mountinfo"))
        .unwrap()
        .iter()
        .any(|mount| mount.point == saved.join("layer")));
}

#[test]
#[ignore = "requires unshare with user and mount namespaces"]
fn a_leaf_swapped_after_validation_cannot_redirect_unmount() {
    const CHILD: &str = "SPUR_SPOOL_FS_UNMOUNT_LEAF_CHILD";
    if enter_private_mount_namespace(
        "a_leaf_swapped_after_validation_cannot_redirect_unmount",
        CHILD,
    ) {
        return;
    }
    let (_directory, root) = fixture();
    let original = root.join("job_1/a");
    let replacement = root.join("job_1/b");
    let saved = root.join("job_1/saved");
    std::fs::create_dir_all(&original).unwrap();
    std::fs::create_dir_all(&replacement).unwrap();
    let mut mounts = MountedPaths(Vec::new());
    mount_tmpfs(&original, &mut mounts);
    mount_tmpfs(&replacement, &mut mounts);
    std::fs::write(replacement.join("sentinel"), "untouched").unwrap();
    let spool_root = SpoolRoot::open(root.clone()).unwrap();
    let mount = read_mounts(Path::new("/proc/self/mountinfo"))
        .unwrap()
        .into_iter()
        .find(|mount| mount.point == original)
        .unwrap();
    let original_mount_id = mount.id;
    let target = MountTarget::open(
        &spool_root.directory,
        original.strip_prefix(&root).unwrap(),
        &mount,
    )
    .unwrap()
    .unwrap();
    target.check().unwrap();
    let output = Command::new("unshare").args(["--mount", "bash", "-c"])
        .arg("mount --make-rprivate / && umount -l -- \"$1\" \"$2\" && mv -- \"$1\" \"$3\" && mv -- \"$2\" \"$1\"")
        .arg("swap").arg(&original).arg(&replacement).arg(&saved).output().unwrap();
    assert!(output.status.success(), "{output:?}");
    mounts.0 = vec![saved, original.clone()];
    target
        .detach_and_unmount(&spool_root.trash().unwrap())
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(original.join("sentinel")).unwrap(),
        "untouched"
    );
    let remaining = read_mounts(Path::new("/proc/self/mountinfo")).unwrap();
    assert!(remaining.iter().any(|mount| mount.point == original));
    assert!(remaining.iter().all(|mount| mount.id != original_mount_id));
}

#[test]
#[ignore = "requires unshare with user and mount namespaces"]
fn a_busy_rootfs_mount_is_restored_without_lazy_detach() {
    const CHILD: &str = "SPUR_SPOOL_FS_BUSY_UNMOUNT_CHILD";
    if enter_private_mount_namespace("a_busy_rootfs_mount_is_restored_without_lazy_detach", CHILD) {
        return;
    }
    let (_directory, root) = fixture();
    let entry = root.join("job_1");
    let layer = entry.join("upper");
    std::fs::create_dir_all(&layer).unwrap();
    record_automatic_rootfs(&root, "job_1");
    let mut mounts = MountedPaths(Vec::new());
    mount_tmpfs(&layer, &mut mounts);
    std::fs::write(layer.join("sentinel"), "busy").unwrap();
    let _busy = File::open(layer.join("sentinel")).unwrap();
    let spool_root = SpoolRoot::open(root.clone()).unwrap();
    let spool = spool_root
        .candidates(SpoolKind::Rootfs)
        .unwrap()
        .pop()
        .unwrap();
    let error = spool_root
        .unmount_beneath(&spool, Path::new("/proc/self/mountinfo"))
        .unwrap_err();
    assert_eq!(kept_reason(&error), Some(UNMOUNT_FAILED));
    assert_eq!(
        std::fs::read_to_string(layer.join("sentinel")).unwrap(),
        "busy"
    );
    let remaining = read_mounts(Path::new("/proc/self/mountinfo")).unwrap();
    assert!(remaining.iter().any(|mount| mount.point == layer));
    assert!(remaining
        .iter()
        .all(|mount| !mount.point.starts_with(root.join(TRASH_NAME))));
}

#[test]
#[ignore = "requires unshare with user and mount namespaces"]
fn a_shared_mount_parent_is_kept_without_side_effects() {
    const CHILD: &str = "SPUR_SPOOL_FS_SHARED_UNMOUNT_CHILD";
    if enter_private_mount_namespace("a_shared_mount_parent_is_kept_without_side_effects", CHILD) {
        return;
    }
    let (_directory, root) = fixture();
    let mut mounts = MountedPaths(Vec::new());
    mount_tmpfs(&root, &mut mounts);
    nix::mount::mount(
        None::<&str>,
        &root,
        None::<&str>,
        nix::mount::MsFlags::MS_SHARED,
        None::<&str>,
    )
    .unwrap();
    let entry = root.join("job_1");
    std::fs::create_dir(&entry).unwrap();
    record_automatic_rootfs(&root, "job_1");
    mount_tmpfs(&entry, &mut mounts);
    std::fs::write(entry.join("sentinel"), "untouched").unwrap();
    let spool_root = SpoolRoot::open(root.clone()).unwrap();
    let spool = spool_root
        .candidates(SpoolKind::Rootfs)
        .unwrap()
        .pop()
        .unwrap();
    let error = spool_root
        .unmount_beneath(&spool, Path::new("/proc/self/mountinfo"))
        .unwrap_err();
    assert_eq!(kept_reason(&error), Some(UNMOUNT_FAILED));
    assert_eq!(
        std::fs::read_to_string(entry.join("sentinel")).unwrap(),
        "untouched"
    );
    assert!(read_mounts(Path::new("/proc/self/mountinfo"))
        .unwrap()
        .iter()
        .any(|mount| mount.point == entry));
}

#[test]
fn a_stop_request_halts_deletion_and_keeps_the_rest() {
    let (_directory, root) = fixture();
    std::fs::create_dir(root.join("job1")).unwrap();
    std::fs::write(root.join("job1/output"), "retained").unwrap();
    let spool_root = SpoolRoot::open(root.clone()).unwrap();
    let spool = spool_root
        .candidates(SpoolKind::Spool)
        .unwrap()
        .pop()
        .unwrap();
    let stop = Arc::new(AtomicBool::new(true));
    let error = spool_root
        .delete(&spool, &Bound::until_stopped(stop))
        .unwrap_err();
    assert_eq!(kept_reason(&error), Some("stopped for agent shutdown"));
    assert!(root.join("job1/output").is_file());
}

type DirectoryOpenHook = Option<Box<dyn FnMut(&OsStr)>>;

thread_local! {
    static DIRECTORY_OPEN: std::cell::RefCell<DirectoryOpenHook> =
        std::cell::RefCell::new(None);
}

pub(super) fn directory_opened(name: &OsStr) {
    DIRECTORY_OPEN.with_borrow_mut(|hook| {
        if let Some(hook) = hook {
            hook(name);
        }
    });
}

#[test]
fn an_opened_descendant_moved_outside_cleanup_keeps_new_contents_and_permissions() {
    let (directory, root) = fixture();
    let victim = root.join("job1/victim");
    std::fs::create_dir_all(&victim).unwrap();
    std::fs::set_permissions(&victim, std::fs::Permissions::from_mode(0o755)).unwrap();
    let outside = directory.path().join("outside");
    let moved = outside.clone();
    DIRECTORY_OPEN.with_borrow_mut(|hook| {
        *hook = Some(Box::new(move |name| {
            if name == OsStr::new("victim") {
                std::fs::rename(&victim, &moved).unwrap();
                std::fs::write(moved.join("new-user-data"), "preserved").unwrap();
            }
        }));
    });
    let result = cleanup_job_spool_under(&root, 1);
    DIRECTORY_OPEN.with_borrow_mut(|hook| *hook = None);
    assert!(result.is_err());
    assert_eq!(
        std::fs::read_to_string(outside.join("new-user-data")).unwrap(),
        "preserved"
    );
    assert_eq!(std::fs::metadata(outside).unwrap().mode() & 0o777, 0o755);
}

#[test]
fn cleanup_fences_mutable_descendants_without_retaining_the_whole_tree() {
    let (_directory, root) = fixture();
    std::fs::create_dir_all(root.join("job1/tmp/user-home")).unwrap();
    std::fs::set_permissions(
        root.join("job1/tmp"),
        std::fs::Permissions::from_mode(0o1777),
    )
    .unwrap();
    std::fs::write(root.join("job1/tmp/user-home/data"), "orphan").unwrap();
    cleanup_job_spool_under(&root, 1).unwrap();
    assert!(!root.join("job1").exists());
}

#[test]
#[ignore = "requires unshare with user and mount namespaces"]
fn normal_rootfs_cleanup_keeps_a_rootfs_exported_through_a_bind() {
    const CHILD: &str = "SPUR_SPOOL_FS_EXPORTED_BIND_CHILD";
    if enter_private_mount_namespace(
        "normal_rootfs_cleanup_keeps_a_rootfs_exported_through_a_bind",
        CHILD,
    ) {
        return;
    }
    let (directory, root) = fixture();
    let source = root.join("job_1/usr");
    let alias = directory.path().join("alias");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::create_dir(&alias).unwrap();
    std::fs::write(source.join("data"), "preserved").unwrap();
    record_automatic_rootfs(&root, "job_1");
    symlink("/proc/self", root.join(".proc/self")).unwrap();
    nix::mount::mount(
        Some(&source),
        &alias,
        None::<&str>,
        nix::mount::MsFlags::MS_BIND,
        None::<&str>,
    )
    .unwrap();
    let mut mounts = MountedPaths(vec![alias.clone()]);
    let spool_root = SpoolRoot::open(root.clone()).unwrap();
    let error = spool_root
        .cleanup_owned_rootfs(OsStr::new("job_1"), &root.join(".proc"))
        .unwrap_err();
    assert_eq!(
        kept_reason(&error),
        Some("a process or bind still holds the retired rootfs")
    );
    assert_eq!(
        std::fs::read_to_string(alias.join("data")).unwrap(),
        "preserved"
    );
    nix::mount::umount(&alias).unwrap();
    mounts.0.clear();
    spool_root
        .cleanup_owned_rootfs(OsStr::new("job_1"), &root.join(".proc"))
        .unwrap();
    assert!(!root.join("job_1").exists());
}

#[test]
#[ignore = "requires unshare with user, mount, and PID namespaces"]
fn a_detached_rootfs_descendant_mount_keeps_its_contents() {
    const CHILD: &str = "SPUR_SPOOL_FS_DETACHED_EXPORT_CHILD";
    if enter_private_proc_namespace(
        "a_detached_rootfs_descendant_mount_keeps_its_contents",
        CHILD,
    ) {
        return;
    }
    let (directory, root) = fixture();
    let source = root.join("job_1/usr");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::write(source.join("sentinel"), "preserved").unwrap();
    record_automatic_rootfs(&root, "job_1");
    let export = clone_mount(&File::open(&source).unwrap()).unwrap();
    let other = directory.path().join("other");
    std::fs::create_dir(&other).unwrap();
    let mut mounts = MountedPaths(Vec::new());
    mount_tmpfs(&other, &mut mounts);
    std::fs::write(other.join("sentinel"), "outside").unwrap();
    let other_export = clone_mount(&File::open(&other).unwrap()).unwrap();
    let other_alias = PathBuf::from(format!("/proc/self/fd/{}", other_export.as_raw_fd()));
    let export_id = mount_id(&export).unwrap();
    assert!(read_mounts(Path::new("/proc/self/mountinfo"))
        .unwrap()
        .iter()
        .all(|mount| mount.id != export_id));
    let alias = PathBuf::from(format!("/proc/self/fd/{}", export.as_raw_fd()));
    assert_eq!(
        std::fs::read_to_string(alias.join("sentinel")).unwrap(),
        "preserved"
    );
    let spool_root = SpoolRoot::open(root.clone()).unwrap();
    let result = spool_root.cleanup_owned_rootfs(OsStr::new("job_1"), Path::new("/proc"));
    let contents = std::fs::read_to_string(alias.join("sentinel"));
    assert_eq!(contents.as_deref().unwrap_or_default(), "preserved");
    assert_eq!(
        kept_reason(&result.unwrap_err()),
        Some("a process or bind still holds the retired rootfs")
    );
    let paths = Arc::new(crate::startup_spool::ActivityPaths {
        proc_root: "/proc".into(),
        cgroup_root: PathBuf::new(),
        runtime_root: PathBuf::new(),
        cgroups_enabled: false,
        supervisor_uid: nix::unistd::geteuid().as_raw(),
        budget: crate::startup_spool::STARTUP_CLEANUP_BUDGET,
        container_root: Some(root.clone()),
        worker_gate: None,
    });
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(crate::startup_spool::delete_pending_rootfs(
        crate::startup_spool::resumed_rootfs(paths.clone()),
        Arc::new(AtomicBool::new(false)),
    ));
    assert_eq!(
        std::fs::read_to_string(alias.join("sentinel")).unwrap(),
        "preserved"
    );
    drop(export);
    runtime.block_on(crate::startup_spool::delete_pending_rootfs(
        crate::startup_spool::resumed_rootfs(paths),
        Arc::new(AtomicBool::new(false)),
    ));
    assert!(spool_root.trash_leftovers().unwrap().unwrap().1.is_empty());
    assert_eq!(
        std::fs::read_to_string(other_alias.join("sentinel")).unwrap(),
        "outside"
    );
}

#[test]
#[ignore = "requires unshare with user, mount, and PID namespaces"]
fn ownership_pins_keep_other_roots_free_without_hiding_reused_descriptors() {
    const CHILD: &str = "SPUR_SPOOL_FS_PROOF_LIFETIME_CHILD";
    if enter_private_proc_namespace(
        "ownership_pins_keep_other_roots_free_without_hiding_reused_descriptors",
        CHILD,
    ) {
        return;
    }
    let (_directory, root) = fixture();
    let mut mounts = MountedPaths(Vec::new());
    for name in ["job_1", "job_2"] {
        let entry = root.join(name);
        std::fs::create_dir(&entry).unwrap();
        record_automatic_rootfs(&root, name);
        mount_tmpfs(&entry, &mut mounts);
        std::fs::write(entry.join("sentinel"), name).unwrap();
    }
    let spool_root = SpoolRoot::open(root.clone()).unwrap();
    let proofs = spool_root.candidates(SpoolKind::Rootfs).unwrap();
    let reused_fd = proofs
        .iter()
        .find(|spool| spool.job_id == 2)
        .unwrap()
        .ownership_pin_fd()
        .unwrap();
    spool_root
        .cleanup_owned_rootfs(OsStr::new("job_1"), Path::new("/proc"))
        .unwrap();
    assert!(!root.join("job_1").exists());
    assert_eq!(
        std::fs::read_to_string(root.join("job_2/sentinel")).unwrap(),
        "job_2"
    );
    drop(proofs);

    let source = root.join("job_3/usr");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::write(source.join("sentinel"), "held").unwrap();
    record_automatic_rootfs(&root, "job_3");
    let original = clone_mount(&File::open(&source).unwrap()).unwrap();
    let export = if original.as_raw_fd() == reused_fd {
        original
    } else {
        assert_eq!(
            unsafe { libc::dup2(original.as_raw_fd(), reused_fd) },
            reused_fd
        );
        let export = unsafe { File::from_raw_fd(reused_fd) };
        drop(original);
        export
    };
    let alias = PathBuf::from(format!("/proc/self/fd/{reused_fd}"));
    assert!(spool_root
        .cleanup_owned_rootfs(OsStr::new("job_3"), Path::new("/proc"))
        .is_err());
    assert_eq!(
        std::fs::read_to_string(alias.join("sentinel")).unwrap(),
        "held"
    );
    drop(export);
    for name in ["job_3", "job_2"] {
        spool_root
            .cleanup_owned_rootfs(OsStr::new(name), Path::new("/proc"))
            .unwrap();
    }
    mounts.0.clear();
    assert!(spool_root.trash_leftovers().unwrap().unwrap().1.is_empty());
}
