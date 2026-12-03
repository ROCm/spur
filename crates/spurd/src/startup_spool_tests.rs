// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use super::*;
use crate::spool_fs::TRASH_NAME;
use crate::startup_spool::{
    delete_pending_rootfs, ActivityPaths, CleanupSummary, STARTUP_CLEANUP_BUDGET,
};
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};

fn no_stop() -> Arc<std::sync::atomic::AtomicBool> {
    Arc::new(std::sync::atomic::AtomicBool::new(false))
}

/// Waits until the pass's worker is parked; fails rather than hangs if the pass ends first.
async fn worker_reached(
    gate: &(tokio::sync::Notify, std::sync::Barrier),
    cleanup: &mut tokio::task::JoinHandle<CleanupSummary>,
) {
    tokio::select! {
        _ = gate.0.notified() => {}
        result = cleanup => panic!("the pass ended before its worker started: {result:?}"),
    }
}

/// Re-runs one ignored test under `unshare`; a child that ran no test fails too.
fn run_in_namespaces(test: &str, marker: &str, unshare: &[&str]) {
    let (_, module) = module_path!().split_once("::").unwrap();
    let output = std::process::Command::new("unshare")
        .args(unshare)
        .arg(std::env::current_exe().unwrap())
        .args(["--exact", &format!("{module}::{test}"), "--ignored"])
        .env(marker, "1")
        .output()
        .unwrap();
    assert!(
        output.status.success()
            && String::from_utf8_lossy(&output.stdout).contains("running 1 test"),
        "{output:?}"
    );
}

#[test]
fn controller_confirms_only_terminal_or_issued_and_gone_ids() {
    use spur_proto::proto::{GetJobsResponse, JobInfo, JobState};
    let job = |job_id, state: JobState| JobInfo {
        job_id,
        state: state as i32,
        ..Default::default()
    };
    let mut response = GetJobsResponse {
        jobs: vec![
            job(1, JobState::JobCompleted),
            job(2, JobState::JobRunning),
            job(3, JobState::JobCompleted),
            job(3, JobState::JobPending),
            job(9, JobState::JobCompleted),
        ],
        authoritative: true,
        unrestricted_visibility: true,
        next_job_id: 6,
    };
    let batch = [1, 2, 3, 4, 5, 6];
    let confirmed = |response: &GetJobsResponse| {
        let mut ids: Vec<_> = crate::startup_spool::controller_confirmed(response, &batch)
            .into_iter()
            .collect();
        ids.sort_unstable();
        ids
    };
    assert_eq!(confirmed(&response), [1, 4, 5]);
    response.unrestricted_visibility = false;
    assert_eq!(confirmed(&response), [1]);
    response.authoritative = false;
    assert!(confirmed(&response).is_empty());
}

struct SpoolFixture {
    directory: tempfile::TempDir,
    agent: AgentService,
    root: PathBuf,
}

impl SpoolFixture {
    fn new(controller: &ControllerFixture, ids: &[u32]) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("spool");
        for path in [
            &root,
            &directory.path().join("proc"),
            &directory.path().join("cgroup/spur"),
            &directory.path().join("containers"),
        ] {
            fs::create_dir_all(path).unwrap();
        }
        fs::set_permissions(
            directory.path().join("containers"),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        fs::write(
            directory.path().join("cgroup/cgroup.controllers"),
            "cpu memory",
        )
        .unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
        fs::create_dir(directory.path().join("host")).unwrap();
        fs::write(directory.path().join("host/sentinel"), "host").unwrap();
        for id in ids {
            let job = root.join(format!("job{id}"));
            fs::create_dir(&job).unwrap();
            fs::write(job.join("output"), "retained output").unwrap();
        }
        let mut agent = agent_for_directory(controller, directory.path())
            .with_job_spool_roots(vec![root.clone(), root.clone()]);
        agent.cgroup.enabled = true;
        Self {
            directory,
            agent,
            root,
        }
    }

    fn paths(&self) -> ActivityPaths {
        ActivityPaths {
            proc_root: self.directory.path().join("proc"),
            cgroup_root: self.directory.path().join("cgroup/spur"),
            runtime_root: self.directory.path().join("runtime"),
            cgroups_enabled: self.agent.cgroup.enabled,
            supervisor_uid: nix::unistd::geteuid().as_raw(),
            budget: STARTUP_CLEANUP_BUDGET,
            container_root: Some(self.containers()),
            worker_gate: None,
        }
    }

    fn containers(&self) -> PathBuf {
        self.directory.path().join("containers")
    }

    /// A small extracted image: nested dirs, a file, and links that must not be followed.
    fn rootfs(&self, name: &str) -> PathBuf {
        let base = self.containers().join(name);
        fs::create_dir_all(base.join("usr/lib/python3")).unwrap();
        fs::create_dir_all(base.join("root")).unwrap();
        fs::write(base.join("usr/lib/python3/site.py"), "image").unwrap();
        symlink(
            self.directory.path().join("host"),
            base.join("usr/host-root"),
        )
        .unwrap();
        symlink("usr/lib", base.join("lib")).unwrap();
        let root = fs::File::open(self.containers()).unwrap();
        crate::rootfs_owner::record(
            &root,
            std::ffi::OsStr::new(name),
            crate::rootfs_owner::Kind::Automatic,
            &fs::metadata(&base).unwrap(),
        )
        .unwrap();
        base
    }

    async fn run_and_drain(&self) -> CleanupSummary {
        let mut summary = self.run().await;
        let pending = std::mem::take(&mut summary.pending_rootfs);
        delete_pending_rootfs(pending, no_stop()).await;
        let sentinel = self.directory.path().join("host/sentinel");
        assert_eq!(
            fs::read_to_string(sentinel).unwrap(),
            "host",
            "a link was followed"
        );
        summary
    }

    async fn run(&self) -> CleanupSummary {
        self.agent
            .cleanup_startup_job_spools_with_inventory(self.paths())
            .await
    }

    fn exists(&self, id: u32) -> bool {
        self.root.join(format!("job{id}")).is_dir()
    }

    fn process(&self, pid: u32, command: &[&str], environment: &[u8]) -> PathBuf {
        let own = self.directory.path().join("proc/self");
        fs::create_dir_all(&own).unwrap();
        if !own.join("mountinfo").exists() {
            fs::write(own.join("mountinfo"), fixture_namespace_root_mount()).unwrap();
        }
        let path = self.directory.path().join("proc").join(pid.to_string());
        fs::create_dir_all(path.join("fd")).unwrap();
        fs::create_dir(path.join("task")).unwrap();
        symlink("..", path.join("task").join(pid.to_string())).unwrap();
        let mut fields = vec!["0"; 20];
        fields[0] = "S";
        fields[19] = "1234";
        fs::write(
            path.join("stat"),
            format!("{pid} (process) {}", fields.join(" ")),
        )
        .unwrap();
        fs::write(path.join("cmdline"), command.join("\0").as_bytes()).unwrap();
        fs::write(
            path.join("comm"),
            format!("{}\n", command.first().unwrap_or(&"process")),
        )
        .unwrap();
        fs::write(path.join("environ"), environment).unwrap();
        let uid = nix::unistd::geteuid().as_raw();
        fs::write(
            path.join("status"),
            format!("Uid:\t{uid}\t{uid}\t{uid}\t{uid}\n"),
        )
        .unwrap();
        symlink(self.directory.path(), path.join("cwd")).unwrap();
        symlink("/", path.join("root")).unwrap();
        if let Some(command) = command.first() {
            symlink(command, path.join("exe")).unwrap();
        }
        path
    }
}

fn spool_response(controller: &ControllerFixture, unrestricted: bool, jobs: &[(u32, i32)]) {
    *controller.state.spool_response.lock().unwrap() = spur_proto::proto::GetJobsResponse {
        jobs: jobs
            .iter()
            .map(|&(job_id, state)| spur_proto::proto::JobInfo {
                job_id,
                state,
                ..Default::default()
            })
            .collect(),
        unrestricted_visibility: unrestricted,
        authoritative: true,
        next_job_id: u32::MAX,
    };
}

#[tokio::test]
async fn startup_spool_deletes_terminal_and_purged_jobs_once() {
    use spur_proto::proto::JobState;
    let controller = ControllerFixture::new(true);
    spool_response(
        &controller,
        true,
        &[
            (1, JobState::JobCompleted as i32),
            (2, JobState::JobRunning as i32),
            (4, i32::MAX),
        ],
    );
    let fixture = SpoolFixture::new(&controller, &[1, 2, 3, 4]);
    for name in [
        "job0",
        "job01",
        "job-1",
        "job4294967296",
        "jobs",
        "containers",
    ] {
        fs::create_dir(fixture.root.join(name)).unwrap();
    }
    let summary = fixture.run().await;
    assert_eq!(summary.deleted, 2);
    assert_eq!(summary.retained, 2);
    assert!(!fixture.exists(1));
    assert!(!fixture.exists(3));
    assert!(fixture.exists(2));
    assert!(fixture.exists(4));
    for name in [
        "job0",
        "job01",
        "job-1",
        "job4294967296",
        "jobs",
        "containers",
    ] {
        assert!(fixture.root.join(name).is_dir());
    }
    let queries = controller.state.spool_queries.lock().unwrap().clone();
    assert_eq!(queries.len(), 1);
    assert_eq!(
        queries[0],
        spur_proto::proto::GetJobsRequest {
            job_ids: vec![1, 2, 3, 4],
            require_authoritative: true,
            ..Default::default()
        }
    );
    assert_eq!(fixture.run().await.deleted, 0);
}

#[tokio::test]
async fn startup_spool_preserves_missing_jobs_without_unrestricted_visibility() {
    let controller = ControllerFixture::new(true);
    spool_response(
        &controller,
        false,
        &[(1, spur_proto::proto::JobState::JobFailed as i32)],
    );
    let fixture = SpoolFixture::new(&controller, &[1, 2]);
    assert_eq!(fixture.run().await.deleted, 1);
    assert!(fixture.exists(2));
    // A legacy empty response has the same conservative absence semantics.
    *controller.state.spool_response.lock().unwrap() = Default::default();
    assert_eq!(fixture.run().await.deleted, 0);
    assert!(fixture.exists(2));
}

#[tokio::test]
async fn startup_spool_preserves_stale_terminal_and_missing_jobs_without_authority() {
    let controller = ControllerFixture::new(true);
    let fixture = SpoolFixture::new(&controller, &[1, 2]);
    for unrestricted in [false, true] {
        spool_response(
            &controller,
            unrestricted,
            &[(1, spur_proto::proto::JobState::JobCancelled as i32)],
        );
        controller
            .state
            .spool_response
            .lock()
            .unwrap()
            .authoritative = false;
        let summary = fixture.run().await;
        assert_eq!(summary.deleted, 0);
        assert_eq!(summary.retained, 2);
        assert_eq!(
            fs::read_to_string(fixture.root.join("job1/output")).unwrap(),
            "retained output"
        );
        assert!(fixture.exists(2));
    }
    assert!(controller
        .state
        .spool_queries
        .lock()
        .unwrap()
        .iter()
        .all(|request| request.require_authoritative));
    controller
        .state
        .spool_response
        .lock()
        .unwrap()
        .authoritative = true;
    assert_eq!(fixture.run().await.deleted, 2);
    assert!(!fixture.exists(1));
    assert!(!fixture.exists(2));
}

#[tokio::test]
async fn startup_spool_stops_after_a_failed_sorted_batch_and_retries_next_startup() {
    let controller = ControllerFixture::new(true);
    spool_response(&controller, true, &[]);
    controller.state.spool_fail_at.store(2, Ordering::SeqCst);
    let fixture = SpoolFixture::new(&controller, &(1..=300).rev().collect::<Vec<_>>());
    let summary = fixture.run().await;
    assert_eq!(summary.deleted, 128);
    assert_eq!(summary.retained, 172);
    let queries = controller.state.spool_queries.lock().unwrap().clone();
    assert_eq!(queries.len(), 2);
    assert_eq!(queries[0].job_ids, (1..=128).collect::<Vec<_>>());
    assert_eq!(queries[1].job_ids, (129..=256).collect::<Vec<_>>());
    controller.state.spool_fail_at.store(0, Ordering::SeqCst);
    assert_eq!(fixture.run().await.deleted, 172);
    assert_eq!(fixture.run().await.deleted, 0);
}

#[tokio::test]
async fn startup_spool_preserves_all_attempts_steps_and_replay_sessions() {
    let controller = ControllerFixture::new(true);
    spool_response(&controller, true, &[]);
    let fixture = SpoolFixture::new(&controller, &[1, 2, 3, 4, 5, 6, 7, 8, 9]);
    let mut tracked = TrackedJob::allocation_only(None);
    tracked.run_attempt = 9;
    fixture.agent.running.lock().await.insert(1, tracked);
    fixture
        .agent
        .allocation
        .lock()
        .await
        .allocate_for_job(2, 10, 1, 128, &[])
        .unwrap();
    fixture.agent.active_steps.lock().await.insert(
        (3, 42),
        ActiveStep {
            run_attempt: 12,
            ..Default::default()
        },
    );
    let descriptor = StepdDescriptor::new(
        4,
        13,
        7,
        0,
        0,
        fixture.root.join("socket"),
        fixture.root.join("cgroup"),
    );
    fixture.agent.stepds.lock().await.insert((4, 7), descriptor);
    let store = StepdStore::new(fixture.directory.path());
    for (id, attempt, step) in [(5, 15, spur_core::step::STEP_BATCH), (6, 16, 3)] {
        let session = store.prepare_session_dir(id, attempt, step).unwrap();
        let descriptor = StepdDescriptor::new(
            id,
            attempt,
            step,
            0,
            0,
            session.join("socket"),
            fixture.root.join("cgroup"),
        );
        store.publish(&descriptor).unwrap();
        store
            .obligations(id, attempt, step)
            .append(&StepdObligation::ExitObserved {
                exit_code: 0,
                signal: 0,
                synthesized: false,
            })
            .unwrap();
    }
    fs::create_dir(store.root().join("7.bad.metadata")).unwrap();
    fs::write(
        store.root().join("7.bad.metadata/descriptor.json"),
        "invalid JSON",
    )
    .unwrap();
    let group = fixture.paths().cgroup_root.join("job_8_18");
    fs::create_dir(&group).unwrap();
    fs::write(group.join("cgroup.events"), "populated 1\nfrozen 0\n").unwrap();
    fs::write(group.join("cgroup.kill"), "untouched").unwrap();
    fs::create_dir(group.join("step_99")).unwrap();
    fs::write(group.join("step_99/cgroup.events"), "populated 1\n").unwrap();
    let summary = fixture.run().await;
    assert_eq!(summary.deleted, 1);
    assert_eq!(summary.retained, 8);
    for id in 1..=8 {
        assert!(fixture.exists(id), "job {id} must be retained");
    }
    assert!(!fixture.exists(9));
    assert_eq!(
        fs::read_to_string(group.join("cgroup.kill")).unwrap(),
        "untouched"
    );
}

#[tokio::test]
async fn startup_spool_finds_recordless_supervisors_workloads_and_output_holders() {
    let controller = ControllerFixture::new(true);
    spool_response(&controller, true, &[]);
    let fixture = SpoolFixture::new(&controller, &[1, 2, 3, 4, 5, 6, 7]);
    fixture.process(
        101,
        &[
            "spurstepd",
            "/missing-state",
            "1",
            "5",
            "/missing-launch.json",
        ],
        b"",
    );
    fixture.process(102, &["workload"], b"SPUR_JOB_ID=2\0");
    fixture.process(103, &["sibling-step"], b"SLURM_JOB_ID=3\0");
    let holder = fixture.process(104, &["output-reader"], b"");
    symlink(fixture.root.join("job4/output"), holder.join("fd/1")).unwrap();
    fs::remove_file(holder.join("cwd")).unwrap();
    symlink(fixture.root.join("job5"), holder.join("cwd")).unwrap();
    let alias = fixture.directory.path().join("output-alias");
    fs::hard_link(fixture.root.join("job6/output"), &alias).unwrap();
    symlink(alias, holder.join("fd/2")).unwrap();
    let summary = fixture.run().await;
    assert_eq!(summary.deleted, 1);
    assert_eq!(summary.retained, 6);
    for id in 1..=6 {
        assert!(fixture.exists(id));
    }
    assert!(!fixture.exists(7));
}

#[tokio::test]
async fn startup_spool_ignores_job_markers_that_name_no_job() {
    let controller = ControllerFixture::new(true);
    spool_response(&controller, true, &[]);
    let fixture = SpoolFixture::new(&controller, &[1, 2]);
    fixture.process(100, &["workload"], b"SPUR_JOB_ID=bad\0SLURM_JOB_ID=\0");
    fixture.process(101, &["workload"], b"SLURM_JOB_ID=2\0");
    let summary = fixture.run().await;
    assert_eq!(summary.deleted, 1);
    assert!(!fixture.exists(1));
    assert!(fixture.exists(2));
}

#[tokio::test]
async fn startup_spool_trusts_supervisor_names_only_from_the_daemon_uid() {
    let controller = ControllerFixture::new(true);
    spool_response(&controller, true, &[]);
    let fixture = SpoolFixture::new(&controller, &[1]);
    let other = nix::unistd::geteuid().as_raw().wrapping_add(1);
    for (pid, status) in [
        (100, format!("Uid:\t{other}\t{other}\t{other}\t{other}\n")),
        (101, format!("Uid:\t{other}\t0\t0\t0\n")),
    ] {
        let process = fixture.process(pid, &["spurstepd", "--help"], b"");
        fs::write(process.join("status"), status).unwrap();
    }
    assert_eq!(fixture.run().await.deleted, 1);
    assert!(!fixture.exists(1));
}

#[tokio::test]
async fn startup_spool_preserves_uncertain_activity_inventories() {
    let controller = ControllerFixture::new(true);
    spool_response(&controller, true, &[]);
    for fault in ["proc", "supervisor", "cgroup", "runtime"] {
        let fixture = SpoolFixture::new(&controller, &[1]);
        match fault {
            "proc" => {
                fs::remove_dir(fixture.paths().proc_root.clone()).unwrap();
                fs::write(fixture.paths().proc_root, "unreadable directory").unwrap();
            }
            "supervisor" => {
                fixture.process(100, &["spurstepd"], b"");
            }
            "cgroup" => {
                let group = fixture.paths().cgroup_root.join("job_1_1");
                fs::create_dir(&group).unwrap();
                fs::write(group.join("cgroup.events"), "populated unknown\n").unwrap();
            }
            "runtime" => {
                fs::create_dir_all(fixture.paths().runtime_root.join("unidentified")).unwrap();
            }
            _ => unreachable!(),
        }
        assert_eq!(fixture.run().await.deleted, 0, "{fault}");
        assert!(fixture.exists(1), "{fault}");
    }
}

#[tokio::test]
async fn startup_spool_skips_unsafe_roots_and_disabled_cgroups() {
    let controller = ControllerFixture::new(true);
    spool_response(&controller, true, &[]);
    let mut fixture = SpoolFixture::new(&controller, &[1]);
    fs::set_permissions(&fixture.root, fs::Permissions::from_mode(0o777)).unwrap();
    assert_eq!(fixture.run().await.deleted, 0);
    fs::set_permissions(&fixture.root, fs::Permissions::from_mode(0o755)).unwrap();
    fixture.agent.cgroup.enabled = false;
    assert_eq!(fixture.run().await.deleted, 0);
    assert!(fixture.exists(1));
    assert!(controller.state.spool_queries.lock().unwrap().is_empty());
}

#[tokio::test]
async fn startup_spool_follows_root_symlinks_but_nothing_beneath_the_root() {
    let controller = ControllerFixture::new(true);
    spool_response(&controller, true, &[]);
    let mut fixture = SpoolFixture::new(&controller, &[1, 3, 4]);
    let target = fixture.directory.path().join("target");
    fs::create_dir(&target).unwrap();
    fs::write(target.join("sentinel"), "safe").unwrap();
    symlink(&target, fixture.root.join("job2")).unwrap();
    symlink(&target, fixture.root.join("job1/link")).unwrap();
    let alias = fixture.directory.path().join("root-link");
    symlink(&fixture.root, &alias).unwrap();
    fixture.agent.job_spool_roots = vec![alias.clone()];
    let holder = fixture.process(100, &["output-reader"], b"");
    symlink(fixture.root.join("job4/output"), holder.join("fd/1")).unwrap();
    let summary = fixture.run().await;
    assert_eq!(summary.deleted, 2);
    assert!(!fixture.exists(1));
    assert!(!fixture.exists(3));
    assert!(
        fixture.exists(4),
        "holders are matched against the resolved root"
    );
    assert_eq!(fs::read_to_string(target.join("sentinel")).unwrap(), "safe");
    assert!(fixture.root.join("job2").is_symlink());

    let writable = fixture.directory.path().join("writable");
    fs::create_dir_all(writable.join("job5")).unwrap();
    fs::set_permissions(&writable, fs::Permissions::from_mode(0o777)).unwrap();
    let planted = fixture.directory.path().join("planted-link");
    symlink(&writable, &planted).unwrap();
    fixture.agent.job_spool_roots = vec![planted];
    assert_eq!(fixture.run().await.deleted, 0);
    assert!(writable.join("job5").is_dir());
}

#[tokio::test]
async fn startup_spool_treats_only_issued_ids_as_confirmed_absent() {
    let controller = ControllerFixture::new(true);
    spool_response(&controller, true, &[]);
    controller.state.spool_response.lock().unwrap().next_job_id = 3;
    let fixture = SpoolFixture::new(&controller, &[1, 2, 3, 4]);
    let summary = fixture.run().await;
    assert_eq!(summary.deleted, 2);
    assert!(!fixture.exists(1));
    assert!(!fixture.exists(2));
    assert!(fixture.exists(3));
    assert!(fixture.exists(4));
    controller.state.spool_response.lock().unwrap().next_job_id = 0;
    assert_eq!(fixture.run().await.deleted, 0);
}

#[tokio::test]
async fn startup_spool_requires_every_duplicate_record_to_be_terminal() {
    use spur_proto::proto::JobState;
    let controller = ControllerFixture::new(true);
    spool_response(
        &controller,
        true,
        &[
            (1, JobState::JobCompleted as i32),
            (1, JobState::JobPending as i32),
            (2, JobState::JobCompleted as i32),
            (2, JobState::JobFailed as i32),
        ],
    );
    let fixture = SpoolFixture::new(&controller, &[1, 2]);
    assert_eq!(fixture.run().await.deleted, 1);
    assert!(fixture.exists(1));
    assert!(!fixture.exists(2));
}

#[tokio::test]
async fn startup_spool_retains_everything_once_its_budget_is_spent() {
    let controller = ControllerFixture::new(true);
    spool_response(&controller, true, &[]);
    let fixture = SpoolFixture::new(&controller, &[1, 2]);
    let mut paths = fixture.paths();
    paths.budget = std::time::Duration::ZERO;
    let summary = fixture
        .agent
        .cleanup_startup_job_spools_with_inventory(paths)
        .await;
    assert_eq!(summary.deleted, 0);
    assert!(fixture.exists(1));
    assert!(fixture.exists(2));
}

#[tokio::test]
async fn a_worker_released_after_the_budget_deletes_nothing() {
    let controller = ControllerFixture::new(true);
    spool_response(&controller, true, &[]);
    let fixture = Arc::new(SpoolFixture::new(&controller, &[1]));
    let gate = Arc::new((tokio::sync::Notify::new(), std::sync::Barrier::new(2)));
    let mut cleanup = tokio::spawn({
        let fixture = fixture.clone();
        let gate = gate.clone();
        async move {
            let mut paths = fixture.paths();
            paths.budget = std::time::Duration::from_secs(1);
            paths.worker_gate = Some(gate);
            fixture
                .agent
                .cleanup_startup_job_spools_with_inventory(paths)
                .await
        }
    });
    worker_reached(&gate, &mut cleanup).await;
    // The pass returns at its deadline while the worker is still parked.
    assert_eq!(cleanup.await.unwrap().deleted, 0);
    let release = gate.clone();
    tokio::task::spawn_blocking(move || release.1.wait())
        .await
        .unwrap();
    let _guard = fixture.agent.lifecycle.acquire(1).await;
    assert!(fixture.exists(1));
}

// Opening the write end on drop lets a reader blocked on the FIFO finish, even after a panic.
struct UnblockFifo(PathBuf);

impl Drop for UnblockFifo {
    fn drop(&mut self) {
        use std::os::unix::fs::OpenOptionsExt;
        let _ = fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&self.0);
    }
}

#[tokio::test]
async fn a_stuck_process_read_holds_no_job_lock() {
    use std::future::Future;
    let controller = ControllerFixture::new(true);
    spool_response(&controller, true, &[]);
    let fixture = SpoolFixture::new(&controller, &[1]);
    let cmdline = fixture.process(100, &["stuck"], b"").join("cmdline");
    fs::remove_file(&cmdline).unwrap();
    nix::unistd::mkfifo(&cmdline, nix::sys::stat::Mode::S_IRWXU).unwrap();
    let _unblock = UnblockFifo(cmdline);
    let mut paths = fixture.paths();
    paths.budget = std::time::Duration::from_secs(1);
    let summary = fixture
        .agent
        .cleanup_startup_job_spools_with_inventory(paths)
        .await;
    assert_eq!(summary.deleted, 0);
    assert!(fixture.exists(1));
    let mut launch = Box::pin(fixture.agent.lifecycle.acquire(1));
    std::future::poll_fn(|context| {
        assert!(
            launch.as_mut().poll(context).is_ready(),
            "the job's lock is still held"
        );
        std::task::Poll::Ready(())
    })
    .await;
}

fn retired_task_stat() -> (fs::File, PathBuf) {
    use std::os::fd::AsRawFd;

    let (identity_tx, identity_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let task = std::thread::spawn(move || {
        identity_tx.send(nix::unistd::gettid().as_raw()).unwrap();
        release_rx.recv().unwrap();
    });
    let tid = identity_rx.recv().unwrap();
    let stat = fs::File::open(format!("/proc/self/task/{tid}/stat")).unwrap();
    release_tx.send(()).unwrap();
    task.join().unwrap();
    let retired_stat = PathBuf::from(format!("/proc/self/fd/{}", stat.as_raw_fd()));
    // pthread_join can return before the kernel releases the task's proc inode.
    loop {
        match fs::read(&retired_stat) {
            Err(error) if error.raw_os_error() == Some(libc::ESRCH) => break,
            Err(error) => panic!("retired task stat: {error}"),
            Ok(_) => std::thread::yield_now(),
        }
    }
    (stat, retired_stat)
}

fn set_process_flags(process: &std::path::Path, flags: &str) {
    let stat = fs::read_to_string(process.join("stat")).unwrap();
    let end = stat.rfind(')').unwrap() + 1;
    let mut fields: Vec<_> = stat[end..].split_whitespace().collect();
    fields[6] = flags;
    fs::write(
        process.join("stat"),
        format!("{} {}", &stat[..end], fields.join(" ")),
    )
    .unwrap();
}

#[tokio::test]
async fn startup_spool_distinguishes_exited_stat_from_a_live_process_read_error() {
    let (_pin, retired_stat) = retired_task_stat();
    let controller = ControllerFixture::new(true);
    spool_response(&controller, true, &[]);
    for (file, deleted) in [("stat", 1), ("cmdline", 0), ("environ", 0)] {
        let fixture = SpoolFixture::new(&controller, &[1]);
        let process = fixture.process(100, &["workload"], b"");
        fs::remove_file(process.join(file)).unwrap();
        symlink(&retired_stat, process.join(file)).unwrap();
        assert_eq!(fixture.run().await.deleted, deleted, "ESRCH from {file}");
        assert_eq!(fixture.exists(1), deleted == 0);
    }
}

#[tokio::test]
async fn startup_spool_kernel_threads_without_environments_still_protect_holders() {
    let (_pin, retired_stat) = retired_task_stat();
    let controller = ControllerFixture::new(true);
    spool_response(&controller, true, &[]);
    let fixture = SpoolFixture::new(&controller, &[1, 2, 3]);
    let process = fixture.process(100, &[], b"");
    set_process_flags(&process, &(1_u32 << 21).to_string());
    fs::remove_file(process.join("environ")).unwrap();
    symlink(&retired_stat, process.join("environ")).unwrap();
    fs::remove_file(process.join("cwd")).unwrap();
    symlink(fixture.root.join("job1"), process.join("cwd")).unwrap();
    symlink(fixture.root.join("job2/output"), process.join("fd/9")).unwrap();
    assert_eq!(fixture.run().await.deleted, 1);
    assert!(fixture.exists(1));
    assert!(fixture.exists(2));
    assert!(!fixture.exists(3));
}

#[tokio::test]
async fn startup_spool_retains_candidates_when_process_flags_are_malformed() {
    let controller = ControllerFixture::new(true);
    spool_response(&controller, true, &[]);
    for flags in ["invalid", "4294967296"] {
        let fixture = SpoolFixture::new(&controller, &[1]);
        let process = fixture.process(100, &[], b"");
        set_process_flags(&process, flags);
        assert_eq!(fixture.run().await.deleted, 0, "flags={flags}");
        assert!(fixture.exists(1));
    }
}

#[tokio::test]
async fn startup_spool_retains_candidates_when_a_kernel_thread_executes_userspace() {
    use std::os::unix::fs::OpenOptionsExt;

    let (_pin, retired_stat) = retired_task_stat();
    let controller = ControllerFixture::new(true);
    spool_response(&controller, true, &[]);
    let fixture = SpoolFixture::new(&controller, &[1]);
    let process = fixture.process(100, &[], b"");
    set_process_flags(&process, &(1_u32 << 21).to_string());
    fs::remove_file(process.join("environ")).unwrap();
    symlink(&retired_stat, process.join("environ")).unwrap();
    let cmdline = process.join("cmdline");
    fs::remove_file(&cmdline).unwrap();
    nix::unistd::mkfifo(&cmdline, nix::sys::stat::Mode::S_IRWXU).unwrap();
    let _unblock = UnblockFifo(cmdline.clone());
    let mut cleanup = Box::pin(fixture.run());
    let writer = tokio::select! {
        writer = async {
            loop {
                match fs::OpenOptions::new().write(true).custom_flags(libc::O_NONBLOCK).open(&cmdline) {
                    Ok(writer) => break writer,
                    Err(error) if error.raw_os_error() == Some(libc::ENXIO) => tokio::task::yield_now().await,
                    Err(error) => panic!("process command line: {error}"),
                }
            }
        } => writer,
        summary = &mut cleanup => panic!("inventory ended before the process read: {summary:?}"),
    };
    set_process_flags(&process, "0");
    drop(writer);
    assert_eq!(cleanup.await.deleted, 0);
    assert!(fixture.exists(1));
}

#[tokio::test]
async fn startup_spool_skips_processes_that_exit_mid_inventory() {
    let controller = ControllerFixture::new(true);
    spool_response(&controller, true, &[]);
    let fixture = SpoolFixture::new(&controller, &[1]);
    let exiting = fixture.process(100, &["workload"], b"");
    fs::remove_file(exiting.join("cwd")).unwrap();
    let stat = fs::read_to_string(exiting.join("stat")).unwrap();
    fs::write(exiting.join("stat"), stat.replacen(") S ", ") Z ", 1)).unwrap();
    assert_eq!(fixture.run().await.deleted, 1);

    let fixture = SpoolFixture::new(&controller, &[1]);
    let running = fixture.process(100, &["workload"], b"");
    fs::remove_file(running.join("cwd")).unwrap();
    assert_eq!(
        fixture.run().await.deleted,
        0,
        "a live process with no cwd is uncertain"
    );
}

#[tokio::test]
async fn startup_spool_uses_pinned_identity_for_remote_looking_holder_paths() {
    let controller = ControllerFixture::new(true);
    spool_response(&controller, true, &[]);
    let fixture = SpoolFixture::new(&controller, &[1, 2]);
    let remote = fixture.directory.path().join("remote");
    fs::create_dir(&remote).unwrap();
    fs::create_dir_all(fixture.paths().proc_root.join("self")).unwrap();
    fs::write(
        fixture.paths().proc_root.join("self/mountinfo"),
        format!(
            "{}36 25 0:50 / {} rw - nfs4 server:/export rw\n",
            fixture_namespace_root_mount(),
            remote.display()
        ),
    )
    .unwrap();
    let holder = fixture.process(100, &["output-reader"], b"");
    for (id, directory) in [(1, &remote), (2, &fixture.directory.path().to_path_buf())] {
        let alias = directory.join(format!("alias{id}"));
        fs::hard_link(fixture.root.join(format!("job{id}/output")), &alias).unwrap();
        symlink(&alias, holder.join(format!("fd/{id}"))).unwrap();
    }
    assert_eq!(fixture.run().await.deleted, 0);
    assert!(
        fixture.exists(1),
        "a remote-looking path must not hide a pinned local inode"
    );
    assert!(fixture.exists(2));
}

#[tokio::test]
async fn startup_spool_rechecks_launch_ownership_after_controller_query() {
    let controller = ControllerFixture::new(true);
    spool_response(&controller, true, &[]);
    let fixture = Arc::new(SpoolFixture::new(&controller, &[1]));
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    *controller.state.spool_query_barrier.lock().unwrap() =
        Some((entered.clone(), release.clone()));
    let cleanup = tokio::spawn({
        let fixture = fixture.clone();
        async move { fixture.run().await }
    });
    entered.notified().await;
    let launch_guard = fixture.agent.lifecycle.acquire(1).await;
    fixture
        .agent
        .running
        .lock()
        .await
        .insert(1, TrackedJob::allocation_only(None));
    release.notify_one();
    drop(launch_guard);
    assert_eq!(cleanup.await.unwrap().deleted, 0);
    assert!(fixture.exists(1));
}

#[tokio::test]
async fn startup_spool_retries_a_deletion_error_on_the_next_startup() {
    let controller = ControllerFixture::new(true);
    spool_response(&controller, true, &[]);
    let fixture = Arc::new(SpoolFixture::new(&controller, &[1]));
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    *controller.state.spool_query_barrier.lock().unwrap() =
        Some((entered.clone(), release.clone()));
    let cleanup = tokio::spawn({
        let fixture = fixture.clone();
        async move { fixture.run().await }
    });
    entered.notified().await;
    fs::set_permissions(&fixture.root, fs::Permissions::from_mode(0o777)).unwrap();
    release.notify_one();
    let summary = cleanup.await.unwrap();
    assert_eq!(summary.errors, 1);
    assert!(fixture.exists(1));
    *controller.state.spool_query_barrier.lock().unwrap() = None;
    fs::set_permissions(&fixture.root, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(fixture.run().await.deleted, 1);
    assert_eq!(fixture.run().await.deleted, 0);
}

#[tokio::test]
async fn startup_spool_preserves_replacement_directories() {
    let controller = ControllerFixture::new(true);
    spool_response(&controller, true, &[]);
    for replace_root in [false, true] {
        let fixture = Arc::new(SpoolFixture::new(&controller, &[1]));
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        *controller.state.spool_query_barrier.lock().unwrap() =
            Some((entered.clone(), release.clone()));
        let cleanup = tokio::spawn({
            let fixture = fixture.clone();
            async move { fixture.run().await }
        });
        entered.notified().await;
        let replaced = if replace_root {
            fixture.root.clone()
        } else {
            fixture.root.join("job1")
        };
        let saved = fixture.directory.path().join("saved");
        fs::rename(&replaced, &saved).unwrap();
        fs::create_dir(&replaced).unwrap();
        fs::set_permissions(&replaced, fs::Permissions::from_mode(0o755)).unwrap();
        let output = if replace_root {
            fs::create_dir(replaced.join("job1")).unwrap();
            replaced.join("job1/output")
        } else {
            replaced.join("output")
        };
        fs::write(&output, "new generation").unwrap();
        release.notify_one();
        let summary = cleanup.await.unwrap();
        assert_eq!(summary.deleted, 0);
        assert_eq!(fs::read_to_string(output).unwrap(), "new generation");
        let old_output = if replace_root {
            saved.join("job1/output")
        } else {
            saved.join("output")
        };
        assert_eq!(fs::read_to_string(old_output).unwrap(), "retained output");
    }
}

#[tokio::test]
async fn startup_spool_excludes_launch_even_if_the_startup_future_is_cancelled() {
    use std::future::Future;
    use std::task::Poll;
    let controller = ControllerFixture::new(true);
    spool_response(&controller, true, &[]);
    let fixture = Arc::new(SpoolFixture::new(&controller, &[1]));
    let gate = Arc::new((tokio::sync::Notify::new(), std::sync::Barrier::new(2)));
    let mut cleanup = tokio::spawn({
        let fixture = fixture.clone();
        let gate = gate.clone();
        async move {
            let mut paths = fixture.paths();
            paths.worker_gate = Some(gate);
            fixture
                .agent
                .cleanup_startup_job_spools_with_inventory(paths)
                .await
        }
    });
    worker_reached(&gate, &mut cleanup).await;
    let mut launch = Box::pin(fixture.agent.lifecycle.acquire(1));
    std::future::poll_fn(|context| {
        assert!(matches!(launch.as_mut().poll(context), Poll::Pending));
        Poll::Ready(())
    })
    .await;
    cleanup.abort();
    assert!(cleanup.await.unwrap_err().is_cancelled());
    std::future::poll_fn(|context| {
        assert!(matches!(launch.as_mut().poll(context), Poll::Pending));
        Poll::Ready(())
    })
    .await;
    gate.1.wait();
    let _launch_guard = launch.await;
    assert!(!fixture.exists(1));
}

#[tokio::test]
#[ignore = "requires unshare with user and mount namespaces"]
async fn startup_spool_keeps_bind_mounts_and_their_targets_untouched() {
    const CHILD: &str = "SPUR_SPOOL_MOUNT_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        run_in_namespaces(
            "startup_spool_keeps_bind_mounts_and_their_targets_untouched",
            CHILD,
            &["--user", "--map-root-user", "--mount"],
        );
        return;
    }
    let controller = ControllerFixture::new(true);
    spool_response(&controller, true, &[]);
    let fixture = SpoolFixture::new(&controller, &[1, 2, 3]);
    let target = fixture.directory.path().join("mount-target");
    fs::create_dir(&target).unwrap();
    fs::write(target.join("sentinel"), "untouched").unwrap();
    let nested = fixture.root.join("job2/mounted");
    fs::create_dir(&nested).unwrap();
    for mountpoint in [fixture.root.join("job1"), nested.clone()] {
        nix::mount::mount(
            Some(target.as_path()),
            &mountpoint,
            None::<&str>,
            nix::mount::MsFlags::MS_BIND,
            None::<&str>,
        )
        .unwrap();
    }
    let summary = fixture.run().await;
    assert_eq!(summary.deleted, 1);
    assert!(fixture.exists(1));
    assert!(fixture.exists(2));
    assert!(
        !fixture.exists(3),
        "a mount in one spool must not hold back the others"
    );
    assert_eq!(
        fs::read_to_string(target.join("sentinel")).unwrap(),
        "untouched"
    );
    for mountpoint in [fixture.root.join("job1"), nested] {
        nix::mount::umount(&mountpoint).unwrap();
    }
}

#[tokio::test]
async fn startup_removes_confirmed_orphan_container_rootfs_in_the_background() {
    use spur_proto::proto::JobState;
    let controller = ControllerFixture::new(true);
    spool_response(&controller, true, &[(4, JobState::JobRunning as i32)]);
    let fixture = SpoolFixture::new(&controller, &[]);
    let job = fixture.rootfs("job_1");
    let step = fixture.rootfs("step_2_3");
    let running = fixture.rootfs("job_4");
    let named = fixture.rootfs("my-image");
    let noncanonical = fixture.rootfs("job_01");
    let summary = fixture.run().await;
    assert_eq!(summary.pending_rootfs.len(), 2);
    assert!(
        !job.exists() && !step.exists(),
        "the startup pass moves them aside"
    );
    let mut trashed: Vec<_> = fs::read_dir(fixture.containers().join(TRASH_NAME))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    trashed.sort();
    assert!(trashed[0].starts_with("job_1.") && trashed[1].starts_with("step_2_3."));
    let queries = controller.state.spool_queries.lock().unwrap().clone();
    assert_eq!(queries[0].job_ids, [1, 2, 4]);
    delete_pending_rootfs(summary.pending_rootfs, no_stop()).await;
    assert_eq!(
        fs::read_dir(fixture.containers().join(TRASH_NAME))
            .unwrap()
            .count(),
        0
    );
    assert!(running.is_dir());
    assert!(named.is_dir());
    assert!(noncanonical.is_dir());
}

#[tokio::test]
async fn container_processes_keep_their_rootfs_through_their_root() {
    let controller = ControllerFixture::new(true);
    spool_response(&controller, true, &[]);
    let fixture = SpoolFixture::new(&controller, &[]);
    let extracted = fixture.rootfs("job_1");
    let overlay = fixture.rootfs("job_2");
    fs::create_dir_all(overlay.join("merged/usr")).unwrap();
    let idle = fixture.rootfs("job_3");
    // A pivoted process reports its root as "/"; only the inode ties it to the rootfs.
    for (pid, root) in [(100, extracted.clone()), (101, overlay.join("merged"))] {
        let alias = fixture.directory.path().join(format!("pivoted-root-{pid}"));
        symlink(&root, &alias).unwrap();
        let process = fixture.process(pid, &["python3"], b"");
        fs::remove_file(process.join("root")).unwrap();
        symlink(&alias, process.join("root")).unwrap();
    }
    let summary = fixture.run_and_drain().await;
    assert_eq!(summary.retained, 2);
    assert!(extracted.is_dir());
    assert!(overlay.join("merged/usr").is_dir());
    assert!(!idle.exists());
}

#[tokio::test]
async fn pinned_root_identity_overrides_remote_path_spelling_in_foreign_views() {
    let controller = ControllerFixture::new(true);
    spool_response(&controller, true, &[]);
    let fixture = SpoolFixture::new(&controller, &[]);
    let local = fixture.rootfs("job_1");
    let remote = fixture.rootfs("job_2");
    let proc_root = fixture.paths().proc_root;
    let alias_dir = fixture.directory.path().join("aliases");
    fs::create_dir(&alias_dir).unwrap();
    fs::create_dir_all(proc_root.join("self/ns")).unwrap();
    symlink("mnt:[1]", proc_root.join("self/ns/mnt")).unwrap();
    let nfs_line = |point: &std::path::Path| {
        format!(
            "36 25 0:50 / {} rw - nfs4 server:/export rw\n",
            point.display()
        )
    };
    let inherited = fixture_namespace_root_mount();
    fs::write(
        proc_root.join("self/mountinfo"),
        format!("{inherited}{}", nfs_line(&alias_dir)),
    )
    .unwrap();
    for (pid, rootfs, own_mounts) in [
        (
            100,
            &local,
            format!(
                "40 1 8:1 / {} rw - ext4 /dev/sda1 rw\n",
                alias_dir.display()
            ),
        ),
        (101, &remote, nfs_line(&alias_dir)),
    ] {
        let alias = alias_dir.join(format!("root-{pid}"));
        symlink(rootfs, &alias).unwrap();
        let process = fixture.process(pid, &["python3"], b"");
        fs::create_dir(process.join("ns")).unwrap();
        symlink(format!("mnt:[{pid}]"), process.join("ns/mnt")).unwrap();
        let mounts = format!("{inherited}{own_mounts}");
        fs::write(process.join("mountinfo"), &mounts).unwrap();
        fixture_complete_namespace_view(&fixture, pid + 1000, &format!("mnt:[{pid}]"), &mounts);
        fs::remove_file(process.join("root")).unwrap();
        symlink(&alias, process.join("root")).unwrap();
    }
    let summary = fixture.run_and_drain().await;
    assert_eq!(summary.retained, 2);
    assert!(
        local.is_dir(),
        "the local pinned root remains held across task views"
    );
    assert!(
        remote.exists(),
        "a remote-looking alias must not override its pinned local root"
    );
}

#[tokio::test]
async fn a_rootfs_subtree_bound_in_any_namespace_keeps_the_rootfs() {
    for destination_under_candidate in [false, true] {
        let controller = ControllerFixture::new(true);
        spool_response(&controller, true, &[]);
        let fixture = SpoolFixture::new(&controller, &[]);
        let bound = fixture.rootfs("job_1");
        let free = fixture.rootfs("job_2");
        let destination = if destination_under_candidate {
            bound.join("data")
        } else {
            PathBuf::from("/data")
        };
        let proc_root = fixture.paths().proc_root;
        fs::create_dir_all(proc_root.join("self")).unwrap();
        let inherited = fixture_namespace_root_mount();
        fs::write(proc_root.join("self/mountinfo"), &inherited).unwrap();
        let process = fixture.process(100, &["python3"], b"");
        fs::write(
            process.join("mountinfo"),
            format!(
                "{inherited}2 1 0:1 {} {} rw - ext4 none rw\n",
                fs::canonicalize(&bound).unwrap().join("usr").display(),
                destination.display()
            ),
        )
        .unwrap();
        fs::create_dir(process.join("ns")).unwrap();
        symlink("mnt:[2]", process.join("ns/mnt")).unwrap();
        let summary = fixture.run_and_drain().await;
        assert_eq!(summary.retained, 1, "destination {destination:?}");
        assert!(bound.join("usr/lib/python3/site.py").is_file());
        assert!(!free.exists());
    }
}

#[tokio::test]
async fn an_unreadable_foreign_mount_table_keeps_rootfs_unless_its_process_is_exiting() {
    let controller = ControllerFixture::new(true);
    spool_response(&controller, true, &[]);
    let fixture = SpoolFixture::new(&controller, &[]);
    let rootfs = fixture.rootfs("job_1");
    let proc_root = fixture.paths().proc_root;
    fs::create_dir_all(proc_root.join("self")).unwrap();
    fs::write(
        proc_root.join("self/mountinfo"),
        "1 0 8:1 / / rw - ext4 /dev/sda1 rw\n",
    )
    .unwrap();
    let process = fixture.process(100, &["python3"], b"");
    fs::create_dir(process.join("ns")).unwrap();
    symlink("mnt:[2]", process.join("ns/mnt")).unwrap();
    let summary = fixture.run_and_drain().await;
    assert_eq!(summary.retained, 1);
    assert!(rootfs.is_dir());

    let stat = fs::read_to_string(process.join("stat")).unwrap();
    fs::write(process.join("stat"), stat.replacen(") S ", ") Z ", 1)).unwrap();
    fixture.run_and_drain().await;
    assert!(!rootfs.exists());
}

#[tokio::test]
async fn a_rootfs_replaced_during_the_controller_query_is_kept() {
    let controller = ControllerFixture::new(true);
    spool_response(&controller, true, &[]);
    let fixture = Arc::new(SpoolFixture::new(&controller, &[]));
    let rootfs = fixture.rootfs("job_1");
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    *controller.state.spool_query_barrier.lock().unwrap() =
        Some((entered.clone(), release.clone()));
    let cleanup = tokio::spawn({
        let fixture = fixture.clone();
        async move { fixture.run_and_drain().await }
    });
    entered.notified().await;
    let saved = fixture.directory.path().join("saved");
    fs::rename(&rootfs, &saved).unwrap();
    fs::create_dir(&rootfs).unwrap();
    fs::write(rootfs.join("replacement"), "new").unwrap();
    release.notify_one();
    let summary = cleanup.await.unwrap();
    assert!(summary.pending_rootfs.is_empty());
    assert_eq!(summary.retained, 1);
    assert!(rootfs.join("replacement").is_file());
    assert!(saved.join("usr/lib/python3/site.py").is_file());
}

#[tokio::test]
async fn background_rootfs_deletion_stops_for_shutdown() {
    let controller = ControllerFixture::new(true);
    spool_response(&controller, true, &[]);
    let fixture = SpoolFixture::new(&controller, &[]);
    fixture.rootfs("job_1");
    let summary = fixture.run().await;
    let trashed = summary.pending_rootfs[0].path().to_owned();
    let stop = no_stop();
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    delete_pending_rootfs(summary.pending_rootfs, stop).await;
    assert!(trashed.join("usr/lib/python3/site.py").is_file());
}

#[tokio::test]
async fn dropping_unspawned_cleanup_stops_queued_reclamation() {
    let controller = ControllerFixture::new(true);
    spool_response(&controller, true, &[]);
    let fixture = SpoolFixture::new(&controller, &[]);
    fixture.rootfs("job_1");
    let (summary, epoch) = fixture
        .agent
        .prepare_startup_spool_cleanup(fixture.paths())
        .await;
    let retired = summary.pending_rootfs[0].path().to_owned();
    let cleanup = RootfsCleanup {
        epoch,
        reclaimer: fixture.agent.rootfs_reclaimer.clone(),
        pending: summary.pending_rootfs,
    };
    let serial = fixture.agent.rootfs_reclaimer.serial.lock().await;
    let worker = fixture.agent.rootfs_reclaimer.spawn_cleanup().unwrap();
    drop(cleanup);
    drop(serial);
    worker.await.unwrap();
    assert_eq!(
        fs::read_to_string(retired.join("usr/lib/python3/site.py")).unwrap(),
        "image"
    );
    fixture.run_and_drain().await;
    assert!(!retired.exists());
}

#[tokio::test]
async fn cancelling_startup_preparation_stops_queued_reclamation() {
    let controller = ControllerFixture::new(true);
    spool_response(&controller, true, &[]);
    let fixture = Arc::new(SpoolFixture::new(&controller, &[1]));
    fixture.rootfs("job_2");
    crate::spool_fs::SpoolRoot::open(fixture.containers())
        .unwrap()
        .retire_owned_rootfs(std::ffi::OsStr::new("job_2"))
        .unwrap();
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    *controller.state.spool_query_barrier.lock().unwrap() =
        Some((entered.clone(), release.clone()));
    let serial = fixture.agent.rootfs_reclaimer.serial.lock().await;
    let prepare = tokio::spawn({
        let fixture = fixture.clone();
        let paths = fixture.paths();
        async move { fixture.agent.prepare_startup_spool_cleanup(paths).await }
    });
    entered.notified().await;
    let worker = fixture.agent.rootfs_reclaimer.spawn_cleanup().unwrap();
    prepare.abort();
    assert!(matches!(prepare.await, Err(error) if error.is_cancelled()));
    release.notify_one();
    drop(serial);
    worker.await.unwrap();
    let pending = crate::startup_spool::resumed_rootfs(Arc::new(fixture.paths()));
    assert_eq!(pending.len(), 1);
    assert_eq!(
        fs::read_to_string(pending[0].path().join("usr/lib/python3/site.py")).unwrap(),
        "image"
    );
    *controller.state.spool_query_barrier.lock().unwrap() = None;
    fixture.run_and_drain().await;
    assert!(crate::startup_spool::resumed_rootfs(Arc::new(fixture.paths())).is_empty());
}

#[tokio::test]
async fn spawning_an_old_cleanup_does_not_adopt_or_stop_a_new_epoch() {
    let controller = ControllerFixture::new(true);
    spool_response(&controller, true, &[]);
    let fixture = SpoolFixture::new(&controller, &[]);
    fixture.rootfs("job_1");
    let (summary, epoch) = fixture
        .agent
        .prepare_startup_spool_cleanup(fixture.paths())
        .await;
    let retired = summary.pending_rootfs[0].path().to_owned();
    let cleanup = RootfsCleanup {
        epoch,
        reclaimer: fixture.agent.rootfs_reclaimer.clone(),
        pending: summary.pending_rootfs,
    };
    let current = fixture.agent.rootfs_reclaimer.configure(fixture.paths());
    let mut handle = cleanup.spawn();
    let task = std::mem::replace(&mut handle.task, tokio::spawn(async {}));
    task.await.unwrap();
    assert!(retired.join("usr/lib/python3/site.py").is_file());
    drop(handle);
    fixture
        .agent
        .rootfs_reclaimer
        .spawn_cleanup()
        .unwrap()
        .await
        .unwrap();
    assert!(!retired.exists());
    drop(current);
}

#[tokio::test]
async fn dropping_the_cleanup_handle_stops_the_running_task() {
    let controller = ControllerFixture::new(true);
    spool_response(&controller, true, &[]);
    let fixture = SpoolFixture::new(&controller, &[]);
    fixture.rootfs("job_1");
    fixture.rootfs("job_2");
    let (summary, epoch) = fixture
        .agent
        .prepare_startup_spool_cleanup(fixture.paths())
        .await;
    let mut handle = RootfsCleanup {
        epoch,
        reclaimer: fixture.agent.rootfs_reclaimer.clone(),
        pending: summary.pending_rootfs,
    }
    .spawn();
    // Dropped before the task first runs, so it must delete nothing.
    let task = std::mem::replace(&mut handle.task, tokio::spawn(async {}));
    drop(handle);
    task.await.unwrap();
    let trash = fixture.containers().join(TRASH_NAME);
    assert_eq!(fs::read_dir(&trash).unwrap().count(), 2);
    fixture.run_and_drain().await;
    assert_eq!(fs::read_dir(&trash).unwrap().count(), 0);
}

#[tokio::test]
async fn a_relaunch_after_startup_never_sees_the_old_rootfs() {
    let controller = ControllerFixture::new(true);
    spool_response(&controller, true, &[]);
    let fixture = SpoolFixture::new(&controller, &[]);
    let rootfs = fixture.rootfs("job_1");
    let summary = fixture.run().await;
    assert!(!rootfs.exists());
    fs::create_dir(&rootfs).unwrap();
    fs::write(rootfs.join("new"), "relaunch").unwrap();
    delete_pending_rootfs(summary.pending_rootfs, no_stop()).await;
    assert_eq!(fs::read_to_string(rootfs.join("new")).unwrap(), "relaunch");
    let trash = fixture.containers().join(TRASH_NAME);
    assert_eq!(fs::read_dir(&trash).unwrap().count(), 0);
    assert_eq!(
        fs::metadata(&trash).unwrap().permissions().mode() & 0o777,
        0o700
    );
}

#[tokio::test]
async fn trash_left_by_an_interrupted_run_is_deleted_without_the_controller() {
    let controller = ControllerFixture::new(true);
    spool_response(&controller, true, &[]);
    controller.state.spool_fail_at.store(1, Ordering::SeqCst);
    let fixture = SpoolFixture::new(&controller, &[]);
    fixture.rootfs("job_1");
    let trash = fixture.containers().join(TRASH_NAME);
    fs::create_dir(&trash).unwrap();
    fs::set_permissions(&trash, fs::Permissions::from_mode(0o700)).unwrap();
    let owner = fs::File::open(fixture.containers()).unwrap();
    crate::rootfs_owner::record_retirement(
        &owner,
        std::ffi::OsStr::new("job_1.7.0"),
        &fs::metadata(fixture.containers().join("job_1")).unwrap(),
        false,
    )
    .unwrap();
    fs::rename(fixture.containers().join("job_1"), trash.join("job_1.7.0")).unwrap();
    fixture.rootfs("job_2");
    fixture.run_and_drain().await;
    assert_eq!(fs::read_dir(&trash).unwrap().count(), 0);
    assert!(
        fixture.containers().join("job_2").is_dir(),
        "unconfirmed ids stay"
    );
}

#[tokio::test]
async fn an_unsafe_trash_is_never_used_and_its_rootfs_is_kept() {
    let controller = ControllerFixture::new(true);
    spool_response(&controller, true, &[]);
    for (unsafe_trash, mode) in [
        ("symlink", 0),
        ("group-writable", 0o770),
        ("readable", 0o755),
    ] {
        let fixture = SpoolFixture::new(&controller, &[]);
        let outside = fixture.directory.path().join("outside");
        fs::create_dir_all(outside.join("job_9.1.0")).unwrap();
        fs::write(outside.join("job_9.1.0/sentinel"), "keep").unwrap();
        let trash = fixture.containers().join(TRASH_NAME);
        fs::create_dir_all(fixture.containers()).unwrap();
        if mode == 0 {
            symlink(&outside, &trash).unwrap();
        } else {
            fs::rename(&outside, &trash).unwrap();
            fs::set_permissions(&trash, fs::Permissions::from_mode(mode)).unwrap();
        }
        let rootfs = fixture.rootfs("job_1");
        let summary = fixture.run_and_drain().await;
        assert_eq!(summary.errors, 1, "{unsafe_trash}");
        assert!(
            rootfs.join("usr/lib/python3/site.py").is_file(),
            "{unsafe_trash}"
        );
        let names: Vec<_> = fs::read_dir(&trash)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["job_9.1.0"], "{unsafe_trash}");
        assert_eq!(
            fs::read_to_string(trash.join("job_9.1.0/sentinel")).unwrap(),
            "keep",
            "{unsafe_trash}"
        );
    }
}

#[tokio::test]
async fn a_trash_entry_replaced_before_deletion_is_kept() {
    let controller = ControllerFixture::new(true);
    spool_response(&controller, true, &[]);
    let fixture = SpoolFixture::new(&controller, &[]);
    fixture.rootfs("job_1");
    let summary = fixture.run().await;
    let trashed = summary.pending_rootfs[0].path().to_owned();
    let saved = fixture.directory.path().join("saved-rootfs");
    fs::rename(&trashed, &saved).unwrap();
    fs::create_dir(&trashed).unwrap();
    fs::write(trashed.join("other"), "not ours").unwrap();
    delete_pending_rootfs(summary.pending_rootfs, no_stop()).await;
    assert!(trashed.join("other").is_file());
    assert!(saved.join("usr/lib/python3/site.py").is_file());
}

#[tokio::test]
#[ignore = "requires unshare with user and mount namespaces"]
async fn orphan_rootfs_mounts_are_unmounted_before_deletion_and_kept_if_one_stays() {
    const CHILD: &str = "SPUR_ROOTFS_MOUNT_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        run_in_namespaces(
            "orphan_rootfs_mounts_are_unmounted_before_deletion_and_kept_if_one_stays",
            CHILD,
            &[
                "--user",
                "--map-root-user",
                "--mount",
                "--propagation",
                "private",
            ],
        );
        return;
    }
    let controller = ControllerFixture::new(true);
    spool_response(&controller, true, &[]);
    let fixture = SpoolFixture::new(&controller, &[]);
    symlink("/proc/self", fixture.paths().proc_root.join("self")).unwrap();
    let mut layers = Vec::new();
    for name in ["job_1", "job_2"] {
        let base = fixture.containers().join(name);
        for layer in ["lower", "upper", "merged"] {
            fs::create_dir_all(base.join(layer)).unwrap();
            nix::mount::mount(
                Some("tmpfs"),
                &base.join(layer),
                Some("tmpfs"),
                nix::mount::MsFlags::empty(),
                None::<&str>,
            )
            .unwrap();
            fs::write(base.join(layer).join("data"), layer).unwrap();
        }
        crate::rootfs_owner::record(
            &fs::File::open(fixture.containers()).unwrap(),
            std::ffi::OsStr::new(name),
            crate::rootfs_owner::Kind::Automatic,
            &fs::metadata(&base).unwrap(),
        )
        .unwrap();
        layers.push(base);
    }
    let mounted_base = fixture.containers().join("job_3");
    fs::create_dir_all(mounted_base.join("underneath")).unwrap();
    crate::rootfs_owner::record(
        &fs::File::open(fixture.containers()).unwrap(),
        std::ffi::OsStr::new("job_3"),
        crate::rootfs_owner::Kind::Automatic,
        &fs::metadata(&mounted_base).unwrap(),
    )
    .unwrap();
    nix::mount::mount(
        Some("tmpfs"),
        &mounted_base,
        Some("tmpfs"),
        nix::mount::MsFlags::empty(),
        None::<&str>,
    )
    .unwrap();
    fs::write(mounted_base.join("on-the-mount"), "layer").unwrap();
    let _busy = fs::File::open(layers[1].join("upper/data")).unwrap();
    let summary = fixture.run().await;
    assert_eq!(summary.pending_rootfs.len(), 2);
    assert_eq!(summary.retained, 1);
    let mounts = fs::read_to_string("/proc/self/mountinfo").unwrap();
    assert!(!mounts.contains(layers[0].to_str().unwrap()));
    assert!(mounts.contains(layers[1].join("upper").to_str().unwrap()));
    delete_pending_rootfs(summary.pending_rootfs, no_stop()).await;
    assert!(!layers[0].exists());
    assert!(
        !mounted_base.exists(),
        "a base that was itself a mount point is removed too"
    );
    assert!(layers[1].join("upper/data").is_file());
}

#[tokio::test]
#[ignore = "requires root and unshare with mount and PID namespaces"]
async fn a_detached_descendant_mount_keeps_startup_rootfs_until_released() {
    use std::os::fd::AsRawFd;

    const CHILD: &str = "SPUR_STARTUP_DETACHED_ROOTFS_CHILD";
    if std::env::var_os(CHILD).is_none() {
        run_in_namespaces(
            "a_detached_descendant_mount_keeps_startup_rootfs_until_released",
            CHILD,
            &[
                "--mount",
                "--pid",
                "--fork",
                "--mount-proc",
                "--propagation",
                "private",
            ],
        );
        return;
    }
    let controller = ControllerFixture::new(true);
    spool_response(&controller, true, &[]);
    let fixture = SpoolFixture::new(&controller, &[]);
    let rootfs = fixture.rootfs("job_1");
    let export =
        crate::spool_fs::clone_mount(&fs::File::open(rootfs.join("usr")).unwrap()).unwrap();
    let alias = PathBuf::from(format!(
        "/proc/self/fd/{}/lib/python3/site.py",
        export.as_raw_fd()
    ));
    let run = || async {
        let mut paths = fixture.paths();
        paths.proc_root = "/proc".into();
        fixture
            .agent
            .cleanup_startup_job_spools_with_inventory(paths)
            .await
    };
    let summary = run().await;
    assert_eq!(summary.retained, 1);
    assert!(summary.pending_rootfs.is_empty());
    assert_eq!(fs::read_to_string(&alias).unwrap(), "image");
    assert!(rootfs.exists());
    drop(export);
    let summary = run().await;
    assert_eq!(summary.pending_rootfs.len(), 1, "{summary:?}");
    delete_pending_rootfs(summary.pending_rootfs, no_stop()).await;
    assert!(!rootfs.exists());
}

#[tokio::test]
async fn nonleader_working_directories_and_private_descriptors_preserve_spools() {
    let controller = ControllerFixture::new(true);
    spool_response(&controller, true, &[]);
    let fixture = SpoolFixture::new(&controller, &[1, 2]);
    let leader = fixture.process(100, &["reader"], b"");
    let task = fixture.process(101, &["reader"], b"");
    fs::remove_file(task.join("cwd")).unwrap();
    symlink(fixture.root.join("job1"), task.join("cwd")).unwrap();
    symlink(fixture.root.join("job2/output"), task.join("fd/9")).unwrap();
    fs::rename(task, leader.join("task/101")).unwrap();
    let summary = fixture.run().await;
    assert_eq!(summary.retained, 2);
    assert!(fixture.exists(1) && fixture.exists(2));
}

#[tokio::test]
async fn a_live_process_without_a_complete_task_inventory_keeps_candidates() {
    let controller = ControllerFixture::new(true);
    spool_response(&controller, true, &[]);
    let fixture = SpoolFixture::new(&controller, &[1]);
    let process = fixture.process(100, &["reader"], b"");
    fs::remove_file(process.join("task/100")).unwrap();
    fs::remove_dir(process.join("task")).unwrap();
    assert_eq!(fixture.run().await.retained, 1);
    assert!(fixture.exists(1));
}

#[tokio::test]
async fn an_uninspected_mount_namespace_descriptor_keeps_candidates() {
    let controller = ControllerFixture::new(true);
    spool_response(&controller, true, &[]);
    let fixture = SpoolFixture::new(&controller, &[1]);
    let process = fixture.process(100, &["reader"], b"");
    symlink("/proc/self/ns/mnt", process.join("fd/9")).unwrap();
    assert_eq!(fixture.run().await.retained, 1);
    assert!(fixture.exists(1));
}

#[tokio::test]
async fn a_holder_created_during_the_controller_query_keeps_its_spool() {
    let controller = ControllerFixture::new(true);
    spool_response(&controller, true, &[]);
    let fixture = Arc::new(SpoolFixture::new(&controller, &[1]));
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    *controller.state.spool_query_barrier.lock().unwrap() =
        Some((entered.clone(), release.clone()));
    let cleanup = tokio::spawn({
        let fixture = fixture.clone();
        async move { fixture.run().await }
    });
    entered.notified().await;
    let process = fixture.process(100, &["reader"], b"");
    symlink(fixture.root.join("job1/output"), process.join("fd/9")).unwrap();
    release.notify_one();
    assert_eq!(cleanup.await.unwrap().retained, 1);
    assert!(fixture.exists(1));
}

#[tokio::test]
async fn a_busy_job_lifecycle_does_not_delay_a_fresh_activity_snapshot() {
    let controller = ControllerFixture::new(true);
    spool_response(&controller, true, &[]);
    let fixture = SpoolFixture::new(&controller, &[1]);
    let _guard = fixture.agent.lifecycle.acquire(1).await;
    assert_eq!(fixture.run().await.retained, 1);
    assert!(fixture.exists(1));
}

#[tokio::test]
async fn a_nonleader_task_holds_an_automatic_rootfs() {
    let controller = ControllerFixture::new(true);
    spool_response(&controller, true, &[]);
    let fixture = SpoolFixture::new(&controller, &[]);
    let rootfs = fixture.rootfs("job_1");
    let leader = fixture.process(100, &["reader"], b"");
    let task = fixture.process(101, &["reader"], b"");
    fs::remove_file(task.join("cwd")).unwrap();
    symlink(&rootfs, task.join("cwd")).unwrap();
    fs::rename(task, leader.join("task/101")).unwrap();
    assert_eq!(fixture.run_and_drain().await.retained, 1);
    assert!(rootfs.join("usr/lib/python3/site.py").is_file());
}

#[tokio::test]
async fn a_retired_rootfs_is_rechecked_for_new_holders_before_deletion() {
    let controller = ControllerFixture::new(true);
    spool_response(&controller, true, &[]);
    let fixture = SpoolFixture::new(&controller, &[]);
    fixture.rootfs("job_1");
    let summary = fixture.run().await;
    let path = summary.pending_rootfs[0].path().to_owned();
    let process = fixture.process(100, &["reader"], b"");
    fs::remove_file(process.join("cwd")).unwrap();
    symlink(&path, process.join("cwd")).unwrap();
    delete_pending_rootfs(summary.pending_rootfs, no_stop()).await;
    assert!(path.join("usr/lib/python3/site.py").is_file());
}

#[tokio::test]
async fn a_new_same_id_run_does_not_pin_its_unrelated_retired_rootfs() {
    let controller = ControllerFixture::new(true);
    spool_response(&controller, true, &[]);
    let fixture = SpoolFixture::new(&controller, &[]);
    fixture.rootfs("job_1");
    let summary = fixture.run().await;
    let retired = summary.pending_rootfs[0].path().to_owned();
    let fresh = fixture.rootfs("job_1");
    fixture.process(100, &["new-run"], b"SPUR_JOB_ID=1\0");
    delete_pending_rootfs(summary.pending_rootfs, no_stop()).await;
    assert!(!retired.exists());
    assert!(fresh.join("usr/lib/python3/site.py").is_file());
}

#[tokio::test]
async fn unmarked_and_mismatched_trash_never_acquire_deletion_authority() {
    for marked in [false, true] {
        let controller = ControllerFixture::new(true);
        spool_response(&controller, true, &[]);
        let fixture = SpoolFixture::new(&controller, &[]);
        let rootfs = fixture.rootfs("job_1");
        let trash = fixture.containers().join(TRASH_NAME);
        fs::create_dir(&trash).unwrap();
        fs::set_permissions(&trash, fs::Permissions::from_mode(0o700)).unwrap();
        let name = std::ffi::OsStr::new("job_1.1.0");
        if marked {
            let owner = fs::File::open(fixture.containers()).unwrap();
            crate::rootfs_owner::record_retirement(
                &owner,
                name,
                &fs::metadata(&rootfs).unwrap(),
                false,
            )
            .unwrap();
        }
        fs::create_dir(trash.join(name)).unwrap();
        fs::write(trash.join(name).join("user-data"), "preserved").unwrap();
        fixture.run_and_drain().await;
        assert_eq!(
            fs::read_to_string(trash.join(name).join("user-data")).unwrap(),
            "preserved"
        );
    }
}

#[tokio::test]
#[ignore = "requires unshare with user and mount namespaces"]
async fn a_bind_created_during_the_query_retains_rootfs_source() {
    const CHILD: &str = "SPUR_QUERY_GATED_BIND_CHILD";
    if std::env::var_os(CHILD).is_none() {
        run_in_namespaces(
            "a_bind_created_during_the_query_retains_rootfs_source",
            CHILD,
            &[
                "--user",
                "--map-root-user",
                "--mount",
                "--pid",
                "--fork",
                "--propagation",
                "private",
            ],
        );
        return;
    }
    for late in [false, true] {
        let controller = ControllerFixture::new(true);
        spool_response(&controller, true, &[]);
        let fixture = Arc::new(SpoolFixture::new(&controller, &[]));
        let rootfs = fixture.rootfs("job_1");
        let source = rootfs.join("usr");
        let alias = fixture.directory.path().join("user-alias");
        fs::create_dir(&alias).unwrap();
        symlink("/proc/self", fixture.paths().proc_root.join("self")).unwrap();
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        *controller.state.spool_query_barrier.lock().unwrap() =
            Some((entered.clone(), release.clone()));
        if !late {
            nix::mount::mount(
                Some(&source),
                &alias,
                None::<&str>,
                nix::mount::MsFlags::MS_BIND,
                None::<&str>,
            )
            .unwrap();
        }
        let cleanup = tokio::spawn({
            let fixture = fixture.clone();
            async move { fixture.run().await }
        });
        entered.notified().await;
        if late {
            nix::mount::mount(
                Some(&source),
                &alias,
                None::<&str>,
                nix::mount::MsFlags::MS_BIND,
                None::<&str>,
            )
            .unwrap();
        }
        assert_eq!(
            fs::read_to_string(alias.join("lib/python3/site.py")).unwrap(),
            "image"
        );
        release.notify_one();
        let summary = cleanup.await.unwrap();
        let pending = summary.pending_rootfs.len();
        delete_pending_rootfs(summary.pending_rootfs, no_stop()).await;
        let contents = fs::read_to_string(alias.join("lib/python3/site.py"));
        let rootfs_retained = rootfs.is_dir();
        nix::mount::umount(&alias).unwrap();
        eprintln!("late={late}, pending={pending}, source_retained={rootfs_retained}, alias_contents={contents:?}");
        assert_eq!(
            contents.unwrap_or_default(),
            "image",
            "query-gated bind data must survive, late={late}"
        );
    }
}

#[tokio::test]
async fn an_alias_of_the_container_parent_keeps_roots_without_treating_normal_ancestors_as_aliases()
{
    for alias in [false, true] {
        let controller = ControllerFixture::new(true);
        spool_response(&controller, true, &[]);
        let fixture = SpoolFixture::new(&controller, &[]);
        let first = fixture.rootfs("job_1");
        let second = fixture.rootfs("job_2");
        fs::create_dir_all(fixture.paths().proc_root.join("self")).unwrap();
        let mut mounts = "1 0 0:1 / / rw - ext4 none rw\n".to_owned();
        if alias {
            mounts.push_str(&format!(
                "2 1 0:1 {} /alias rw - ext4 none rw\n",
                fixture.containers().display()
            ));
        }
        fs::write(fixture.paths().proc_root.join("self/mountinfo"), mounts).unwrap();
        let summary = fixture.run_and_drain().await;
        assert_eq!(summary.retained, if alias { 2 } else { 0 });
        assert_eq!(first.is_dir(), alias);
        assert_eq!(second.is_dir(), alias);
    }
}

#[tokio::test]
async fn spool_holders_use_pinned_mounts_across_task_namespace_views() {
    for holder in ["cwd", "root", "fd/9"] {
        let controller = ControllerFixture::new(true);
        spool_response(&controller, true, &[]);
        let fixture = SpoolFixture::new(&controller, &[1, 2]);
        let proc_root = fixture.paths().proc_root;
        let aliases = fixture.directory.path().join("aliases");
        fs::create_dir(&aliases).unwrap();
        fs::create_dir_all(proc_root.join("self/ns")).unwrap();
        symlink("mnt:[1]", proc_root.join("self/ns/mnt")).unwrap();
        let local_mount = fixture_namespace_root_mount();
        let local_id = fixture_namespace_root_mount_id();
        let remote_id = local_id + 1;
        fs::write(
            proc_root.join("self/mountinfo"),
            format!(
                "{local_mount}{remote_id} {local_id} 0:50 / {} rw - nfs4 server:/export rw\n",
                aliases.display()
            ),
        )
        .unwrap();
        for (pid, job_id, remote) in [(100, 1, false), (101, 2, true)] {
            let alias = aliases.join(format!("spool-{job_id}"));
            symlink(fixture.root.join(format!("job{job_id}")), &alias).unwrap();
            let process = fixture.process(pid, &["reader"], b"");
            fs::create_dir(process.join("ns")).unwrap();
            symlink(format!("mnt:[{pid}]"), process.join("ns/mnt")).unwrap();
            let mounts = if remote {
                format!(
                    "{local_mount}{remote_id} {local_id} 0:50 / {} rw - nfs4 server:/export rw\n",
                    aliases.display()
                )
            } else {
                local_mount.to_owned()
            };
            fs::write(process.join("mountinfo"), &mounts).unwrap();
            fixture_complete_namespace_view(&fixture, pid + 1000, &format!("mnt:[{pid}]"), &mounts);
            if holder != "fd/9" {
                fs::remove_file(process.join(holder)).unwrap();
            }
            symlink(&alias, process.join(holder)).unwrap();
            if holder == "fd/9" {
                fs::create_dir(process.join("fdinfo")).unwrap();
                fs::write(
                    process.join("fdinfo/9"),
                    format!("mnt_id:\t{}\n", if remote { remote_id } else { local_id }),
                )
                .unwrap();
            }
        }

        let summary = fixture.run().await;

        assert_eq!(summary.retained, 2, "holder={holder}");
        assert_eq!(summary.deleted, 0, "holder={holder}");
        assert!(fixture.exists(1), "holder={holder}");
        assert!(fixture.exists(2), "holder={holder}");
    }
}

#[tokio::test]
async fn spool_descriptor_mount_identity_overrides_remote_path_spelling() {
    let controller = ControllerFixture::new(true);
    spool_response(&controller, true, &[]);
    let fixture = SpoolFixture::new(&controller, &[1, 2]);
    let proc_root = fixture.paths().proc_root;
    let aliases = fixture.directory.path().join("aliases");
    fs::create_dir(&aliases).unwrap();
    fs::create_dir_all(proc_root.join("self")).unwrap();
    fs::write(
        proc_root.join("self/mountinfo"),
        format!(
            "10 0 0:1 / / rw - ext4 none rw\n36 10 0:50 / {} rw - nfs4 server:/export rw\n",
            aliases.display()
        ),
    )
    .unwrap();
    let alias = aliases.join("output");
    fs::hard_link(fixture.root.join("job1/output"), &alias).unwrap();
    let process = fixture.process(100, &["reader"], b"");
    symlink(alias, process.join("fd/9")).unwrap();
    fs::create_dir(process.join("fdinfo")).unwrap();
    fs::write(process.join("fdinfo/9"), "mnt_id:\t10\n").unwrap();

    let summary = fixture.run().await;

    assert_eq!(summary.retained, 1);
    assert_eq!(summary.deleted, 1);
    assert!(fixture.exists(1));
    assert!(!fixture.exists(2));
}

#[tokio::test]
async fn exported_spool_subtrees_are_retained_without_process_holders() {
    for foreign in [false, true] {
        for destination_under_candidate in [false, true] {
            if !foreign && destination_under_candidate {
                continue;
            }
            let controller = ControllerFixture::new(true);
            spool_response(&controller, true, &[]);
            let fixture = SpoolFixture::new(&controller, &[1, 2]);
            let source = fixture.root.join("job1/exported");
            fs::create_dir(&source).unwrap();
            fs::write(source.join("data"), "preserved").unwrap();
            let destination = if destination_under_candidate {
                fixture.root.join("job1/imported")
            } else {
                fixture.directory.path().join("export")
            };
            let proc_root = fixture.paths().proc_root;
            fs::create_dir_all(proc_root.join("self/ns")).unwrap();
            symlink("mnt:[1]", proc_root.join("self/ns/mnt")).unwrap();
            let inherited = fixture_namespace_root_mount();
            let exports = format!(
                "{inherited}11 10 0:1 {} {} rw - ext4 none rw\n",
                source.display(),
                destination.display()
            );
            if foreign {
                fs::write(proc_root.join("self/mountinfo"), &inherited).unwrap();
                let process = fixture.process(100, &["idle"], b"");
                fs::create_dir(process.join("ns")).unwrap();
                symlink("mnt:[100]", process.join("ns/mnt")).unwrap();
                fs::write(process.join("mountinfo"), exports).unwrap();
            } else {
                fs::write(proc_root.join("self/mountinfo"), exports).unwrap();
            }

            let summary = fixture.run().await;

            assert_eq!(summary.retained, 1);
            assert_eq!(summary.deleted, 1);
            assert!(fixture.exists(1));
            assert!(!fixture.exists(2));
            assert_eq!(
                fs::read_to_string(source.join("data")).unwrap(),
                "preserved"
            );
        }
    }
}

#[tokio::test]
async fn spool_parent_aliases_preserve_spools_without_pinning_inherited_ancestors() {
    for foreign in [false, true] {
        for exported in [false, true] {
            let controller = ControllerFixture::new(true);
            spool_response(&controller, true, &[]);
            let fixture = SpoolFixture::new(&controller, &[1, 2]);
            let proc_root = fixture.paths().proc_root;
            fs::create_dir_all(proc_root.join("self/ns")).unwrap();
            symlink("mnt:[1]", proc_root.join("self/ns/mnt")).unwrap();
            let inherited = fixture_namespace_root_mount();
            let mounts = if exported {
                format!(
                    "{inherited}11 10 0:1 {} /export rw - ext4 none rw\n",
                    fixture.root.display()
                )
            } else {
                inherited.to_owned()
            };
            if foreign {
                fs::write(proc_root.join("self/mountinfo"), &inherited).unwrap();
                let process = fixture.process(100, &["idle"], b"");
                fs::create_dir(process.join("ns")).unwrap();
                symlink("mnt:[100]", process.join("ns/mnt")).unwrap();
                fs::write(process.join("mountinfo"), mounts).unwrap();
            } else {
                fs::write(proc_root.join("self/mountinfo"), mounts).unwrap();
            }

            let summary = fixture.run().await;

            assert_eq!(summary.retained, if exported { 2 } else { 0 });
            assert_eq!(summary.deleted, if exported { 0 } else { 2 });
            assert_eq!(fixture.exists(1), exported);
            assert_eq!(fixture.exists(2), exported);
        }
    }
}

#[tokio::test]
async fn an_unreadable_foreign_mount_table_retains_spools_unless_the_task_is_exiting() {
    for exiting in [false, true] {
        let controller = ControllerFixture::new(true);
        spool_response(&controller, true, &[]);
        let fixture = SpoolFixture::new(&controller, &[1]);
        let proc_root = fixture.paths().proc_root;
        fs::create_dir_all(proc_root.join("self/ns")).unwrap();
        symlink("mnt:[1]", proc_root.join("self/ns/mnt")).unwrap();
        fs::write(
            proc_root.join("self/mountinfo"),
            "10 0 0:1 / / rw - ext4 none rw\n",
        )
        .unwrap();
        let process = fixture.process(100, &["reader"], b"");
        fs::create_dir(process.join("ns")).unwrap();
        symlink("mnt:[100]", process.join("ns/mnt")).unwrap();
        fs::create_dir(process.join("mountinfo")).unwrap();
        if exiting {
            let stat = fs::read_to_string(process.join("stat")).unwrap();
            fs::write(process.join("stat"), stat.replace(") S ", ") Z ")).unwrap();
        }

        let summary = fixture.run().await;

        assert_eq!(summary.retained, if exiting { 0 } else { 1 });
        assert_eq!(summary.deleted, if exiting { 1 } else { 0 });
        assert_eq!(fixture.exists(1), !exiting);
    }
}

fn fixture_namespace_root_mount_id() -> u64 {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;

    let root = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC)
        .open("/")
        .unwrap();
    let info = fs::read_to_string(format!("/proc/self/fdinfo/{}", root.as_raw_fd())).unwrap();
    info.lines()
        .find_map(|line| line.strip_prefix("mnt_id:"))
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

fn fixture_namespace_root_mount() -> String {
    format!(
        "{} 0 0:1 / / rw - ext4 none rw\n",
        fixture_namespace_root_mount_id()
    )
}

fn fixture_complete_namespace_view(
    fixture: &SpoolFixture,
    pid: u32,
    namespace: &str,
    mounts: &str,
) {
    let process = fixture.process(pid, &["idle"], b"");
    fs::create_dir(process.join("ns")).unwrap();
    symlink(namespace, process.join("ns/mnt")).unwrap();
    fs::write(process.join("mountinfo"), mounts).unwrap();
}

#[tokio::test]
async fn spool_cleanup_requires_a_complete_view_of_each_foreign_namespace() {
    for full_view in [false, true] {
        let controller = ControllerFixture::new(true);
        spool_response(&controller, true, &[]);
        let fixture = SpoolFixture::new(&controller, &[1, 2]);
        let source = fixture.root.join("job1/exported");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("data"), "preserved").unwrap();
        let jail = fixture.directory.path().join("jail");
        fs::create_dir(&jail).unwrap();
        let proc_root = fixture.paths().proc_root;
        fs::create_dir_all(proc_root.join("self/ns")).unwrap();
        symlink("mnt:[1]", proc_root.join("self/ns/mnt")).unwrap();
        let inherited = fixture_namespace_root_mount();
        fs::write(proc_root.join("self/mountinfo"), &inherited).unwrap();
        let process = fixture.process(100, &["idle"], b"");
        fs::create_dir(process.join("ns")).unwrap();
        symlink("mnt:[100]", process.join("ns/mnt")).unwrap();
        fs::remove_file(process.join("root")).unwrap();
        symlink(jail, process.join("root")).unwrap();
        fs::write(
            process.join("mountinfo"),
            "20 0 0:9 / / rw - tmpfs none rw\n",
        )
        .unwrap();
        if full_view {
            fixture_complete_namespace_view(
                &fixture,
                101,
                "mnt:[100]",
                &format!(
                    "{inherited}21 0 0:1 {} /export rw - ext4 none rw\n",
                    source.display()
                ),
            );
        }

        let summary = fixture.run().await;

        assert_eq!(summary.retained, if full_view { 1 } else { 2 });
        assert_eq!(summary.deleted, if full_view { 1 } else { 0 });
        assert!(fixture.exists(1));
        assert_eq!(fixture.exists(2), !full_view);
        assert_eq!(
            fs::read_to_string(source.join("data")).unwrap(),
            "preserved"
        );
    }
}

#[tokio::test]
async fn spool_cleanup_retains_foreign_roots_missing_from_the_mount_table() {
    let controller = ControllerFixture::new(true);
    spool_response(&controller, true, &[]);
    let fixture = SpoolFixture::new(&controller, &[1, 2]);
    let proc_root = fixture.paths().proc_root;
    fs::create_dir_all(proc_root.join("self/ns")).unwrap();
    symlink("mnt:[1]", proc_root.join("self/ns/mnt")).unwrap();
    fs::write(
        proc_root.join("self/mountinfo"),
        fixture_namespace_root_mount(),
    )
    .unwrap();
    let absent_root_id = fixture_namespace_root_mount_id() + 1;
    fixture_complete_namespace_view(
        &fixture,
        100,
        "mnt:[100]",
        &format!("{absent_root_id} 0 0:1 / / rw - ext4 none rw\n"),
    );

    let summary = fixture.run().await;

    assert_eq!(summary.retained, 2);
    assert_eq!(summary.deleted, 0);
    assert!(fixture.exists(1));
    assert!(fixture.exists(2));
}

#[tokio::test]
async fn spool_cleanup_requires_roots_for_userspace_tasks() {
    for kernel_thread in [false, true] {
        let controller = ControllerFixture::new(true);
        spool_response(&controller, true, &[]);
        let fixture = SpoolFixture::new(&controller, &[1]);
        let process = fixture.process(100, &[], b"");
        fs::remove_file(process.join("root")).unwrap();
        if kernel_thread {
            let mut fields = vec!["0".to_owned(); 20];
            fields[0] = "S".to_owned();
            fields[6] = (1u32 << 21).to_string();
            fields[19] = "1234".to_owned();
            fs::write(
                process.join("stat"),
                format!("100 (process) {}", fields.join(" ")),
            )
            .unwrap();
        }

        let summary = fixture.run().await;

        assert_eq!(summary.retained, if kernel_thread { 0 } else { 1 });
        assert_eq!(summary.deleted, if kernel_thread { 1 } else { 0 });
        assert_eq!(fixture.exists(1), !kernel_thread);
    }
}
