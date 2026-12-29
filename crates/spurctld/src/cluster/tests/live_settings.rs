// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Live `spur.conf` settings saved through Raft by `reconfigure()`.

use super::*;

const OLD: &str = r#"
cluster_name = "test"

[scheduler]
interval_secs = 3
fairshare_halflife_days = 3

[[partitions]]
name = "batch"
default = true
nodes = "n1"

[[nodes]]
names = "n1"
cpus = 2
features = ["featA"]
"#;

const NEW: &str = r#"
cluster_name = "test"
licenses = { matlab = 4 }

[scheduler]
interval_secs = 9
max_jobs_per_cycle = 70
fairshare_halflife_days = 9
enforce_part_limits = "ALL"
kill_wait_secs = 45

[metrics]
high_cardinality = true

[[partitions]]
name = "batch"
default = true
nodes = "n1"

[[nodes]]
names = "n1"
cpus = 1
features = ["featB"]
"#;

fn config(toml: &str) -> SlurmConfig {
    SlurmConfig::load_from_str(toml).unwrap()
}

/// A controller that started on `toml` and takes part in no election: a follower.
fn follower(dir: &TempDir, toml: &str) -> ClusterManager {
    let cm = ClusterManager::new(config(toml), dir.path()).unwrap();
    cm.apply_operation(&WalOperation::NodeRegister {
        name: "n1".into(),
        hostname: "n1".into(),
        resources: ResourceSet {
            cpus: 8,
            memory_mb: 16000,
            ..Default::default()
        },
        address: "127.0.0.1".into(),
        port: 1,
        wg_pubkey: String::new(),
        version: String::new(),
        labels: Default::default(),
        source: Default::default(),
        capabilities: Vec::new(),
        agent_instance: String::new(),
    });
    cm
}

fn saved(leader: &ClusterManager) -> WalOperation {
    WalOperation::LiveSettingsUpdate {
        settings: leader.live_settings.read().clone().expect("saved settings"),
    }
}

async fn reconfigured_leader(dir: &TempDir) -> Arc<ClusterManager> {
    let (leader, path) = test_cluster_with_conf_file(dir, OLD).await;
    std::fs::write(&path, NEW).unwrap();
    leader.reconfigure().unwrap();
    leader
}

fn assert_new_settings(cm: &ClusterManager) {
    let config = cm.config();
    assert_eq!(
        config.scheduler.enforce_part_limits,
        spur_core::config::EnforcePartLimits::All
    );
    assert_eq!(config.scheduler.kill_wait_secs, 45);
    assert!(config.metrics.high_cardinality);
    assert_eq!(cm.license_pool.read()["matlab"], 4);
    let node = cm.get_node("n1").unwrap();
    assert_eq!(node.total_resources.cpus, 1);
    assert_eq!(node.features, ["featB"]);
    assert_eq!(config.scheduler.interval_secs, 9);
    assert_eq!(config.scheduler.max_jobs_per_cycle, 70);
    assert_eq!(
        cm.requeue_hold_secs(),
        45,
        "the larger of 2 x 9 + 3 and the kill wait"
    );
    assert_eq!(
        config.scheduler.fairshare_halflife_days, 3,
        "restart-only stays"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_follower_applies_the_settings_the_leader_reconfigured() {
    let (leader_dir, follower_dir) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let (leader, path) = test_cluster_with_conf_file(&leader_dir, OLD).await;
    register_node(&leader, "n1", 8, 16000);
    let follower = follower(&follower_dir, OLD);
    assert_eq!(follower.get_node("n1").unwrap().total_resources.cpus, 2);

    std::fs::write(&path, NEW).unwrap();
    leader.reconfigure().unwrap();
    follower.apply_operation(&saved(&leader));

    assert_new_settings(&leader);
    assert_new_settings(&follower);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn preempt_search_limits_outlive_the_leader_that_reconfigured_them() {
    let dirs: [TempDir; 3] = std::array::from_fn(|_| TempDir::new().unwrap());
    let (leader, path) = test_cluster_with_conf_file(&dirs[0], OLD).await;
    let limits = |cm: &ClusterManager| {
        let config = cm.config();
        (
            config.scheduler.preempt_search_per_job_effort,
            config.scheduler.preempt_search_per_pass_ms,
            config.scheduler.preempt_max_victims_per_job,
            config.scheduler.preempt_max_hosts_per_job,
        )
    };
    let next_leader = follower(&dirs[1], OLD);
    assert_eq!(limits(&next_leader), (150_000, 2000, 1024, 8192));

    let changed = OLD.replace(
        "interval_secs = 3",
        "preempt_search_per_job_effort = 5\npreempt_search_per_pass_ms = 50\npreempt_max_victims_per_job = 6\npreempt_max_hosts_per_job = 7",
    );
    std::fs::write(&path, changed).unwrap();
    leader.reconfigure().unwrap();
    next_leader.apply_operation(&saved(&leader));
    let restarted = follower(&dirs[2], OLD);
    restarted
        .restore_from_snapshot(&leader.snapshot_state().unwrap())
        .unwrap();

    for cm in [&*leader, &next_leader, &restarted] {
        assert_eq!(limits(cm), (5, 50, 6, 7));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn saved_settings_wake_a_scheduler_asleep_on_the_old_interval() {
    let dirs: [TempDir; 2] = std::array::from_fn(|_| TempDir::new().unwrap());
    let leader = reconfigured_leader(&dirs[0]).await;
    let other = follower(&dirs[1], OLD);
    let woken = || async {
        tokio::select! {
            biased;
            _ = other.scheduler_notify.notified() => true,
            _ = std::future::ready(()) => false,
        }
    };
    woken().await;
    assert!(!woken().await);
    other.apply_operation(&saved(&leader));
    assert!(woken().await);
}

/// A leader on a conf file, with a count of the settings entries it has written.
async fn recording_leader(
    dir: &TempDir,
    toml: &str,
) -> (Arc<ClusterManager>, PathBuf, impl Fn() -> usize) {
    let path = dir.path().join("spur.conf");
    std::fs::write(&path, toml).unwrap();
    let cm = Arc::new(
        ClusterManager::new_with_config_path(config(toml), dir.path(), Some(path.clone())).unwrap(),
    );
    let recorder = Arc::new(RecordingApplier {
        inner: cm.clone(),
        ops: parking_lot::Mutex::new(Vec::new()),
        before_apply: |_, _| {},
    });
    let handle = crate::raft::start_raft(1, &["[::1]:0".into()], dir.path(), recorder.clone())
        .await
        .unwrap();
    handle
        .raft
        .wait(None)
        .metrics(|m| m.current_leader == Some(1), "leader elected")
        .await
        .unwrap();
    cm.set_raft(handle.raft);
    let saves = move || {
        recorder
            .ops
            .lock()
            .iter()
            .filter(|op| matches!(op, WalOperation::LiveSettingsUpdate { .. }))
            .count()
    };
    (cm, path, saves)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconfigure_saves_settings_first_time_and_then_only_on_change() {
    let dir = TempDir::new().unwrap();
    let (cm, path, saves) = recording_leader(&dir, OLD).await;

    // Followers may have started on another file, so an unchanged file is still saved once.
    cm.reconfigure().unwrap();
    assert_eq!(saves(), 1);
    cm.reconfigure().unwrap();
    assert_eq!(saves(), 1, "unchanged settings are not written again");

    std::fs::write(&path, NEW).unwrap();
    cm.reconfigure().unwrap();
    assert_eq!(saves(), 2);
    assert_eq!(cm.config().scheduler.kill_wait_secs, 45);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn settings_that_name_a_topology_file_are_saved_on_every_reconfigure() {
    let dir = TempDir::new().unwrap();
    let topology_path = dir.path().join("topology.yaml");
    std::fs::write(&topology_path, "- topology: racks\n  flat: true\n").unwrap();
    let conf = format!("cluster_name = \"test\"\n[topology]\nfile = {topology_path:?}\n");
    let (cm, _path, saves) = recording_leader(&dir, &conf).await;

    // Each controller reads its own copy of the file, so each must be told to reload it.
    cm.reconfigure().unwrap();
    cm.reconfigure().unwrap();
    assert_eq!(saves(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_controller_without_the_topology_file_keeps_its_topology_and_applies_the_rest() {
    let (leader_dir, follower_dir) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let topology_path = leader_dir.path().join("topology.yaml");
    std::fs::write(&topology_path, "- topology: racks\n  flat: true\n").unwrap();
    let (leader, path) = test_cluster_with_conf_file(&leader_dir, OLD).await;
    std::fs::write(
        &path,
        format!("{NEW}\n[topology]\nfile = {topology_path:?}\n"),
    )
    .unwrap();
    leader.reconfigure().unwrap();
    assert!(leader.config().topology.is_some());
    let entry = saved(&leader);

    std::fs::remove_file(&topology_path).unwrap();
    let follower = follower(&follower_dir, OLD);
    follower.apply_operation(&entry);
    follower.refresh_local_files();

    assert!(follower.config().topology.is_none());
    assert_eq!(follower.config().scheduler.kill_wait_secs, 45);
    assert_eq!(*follower.live_settings.read(), *leader.live_settings.read());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_follower_reads_the_topology_file_only_after_the_entry_is_applied() {
    let (leader_dir, follower_dir) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let topology_path = leader_dir.path().join("topology.yaml");
    std::fs::write(&topology_path, "- topology: racks\n  flat: true\n").unwrap();
    let (leader, path) = test_cluster_with_conf_file(&leader_dir, OLD).await;
    std::fs::write(
        &path,
        format!("{NEW}\n[topology]\nfile = {topology_path:?}\n"),
    )
    .unwrap();
    leader.reconfigure().unwrap();
    assert_eq!(
        default_topology_name(&leader),
        "racks",
        "the leader loaded it itself"
    );

    let follower = follower(&follower_dir, OLD);
    follower.apply_operation(&saved(&leader));
    // Applying runs under the Raft store lock, so it must not have read the file.
    assert!(follower.config().topology.is_none());
    assert_eq!(follower.config().scheduler.kill_wait_secs, 45);

    follower.refresh_local_files();
    assert_eq!(default_topology_name(&follower), "racks");

    // Same settings, new file content: the entry is saved again so everyone rereads it.
    std::fs::write(&topology_path, "- topology: rows\n  flat: true\n").unwrap();
    leader.reconfigure().unwrap();
    follower.apply_operation(&saved(&leader));
    follower.refresh_local_files();
    assert_eq!(default_topology_name(&follower), "rows");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_topology_reload_installs_the_settings_it_loaded_for() {
    let (leader_dir, follower_dir) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let topology_path = leader_dir.path().join("topology.yaml");
    std::fs::write(&topology_path, "- topology: racks\n  flat: true\n").unwrap();
    let (leader, path) = test_cluster_with_conf_file(&leader_dir, OLD).await;
    std::fs::write(
        &path,
        format!("{NEW}\n[topology]\nfile = {topology_path:?}\n"),
    )
    .unwrap();
    leader.reconfigure().unwrap();
    let follower = follower(&follower_dir, OLD);
    follower.apply_operation(&saved(&leader));

    // Other settings were applied and these again while the file was being read.
    follower.replace_config_for_test(config(OLD));
    follower.refresh_local_files();

    assert_eq!(default_topology_name(&follower), "racks");
    assert_eq!(follower.config().scheduler.kill_wait_secs, 45);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_controller_keeps_its_loaded_topology_when_the_saved_file_is_missing() {
    let (leader_dir, follower_dir) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let leader_topology = leader_dir.path().join("topology.yaml");
    std::fs::write(&leader_topology, "- topology: racks\n  flat: true\n").unwrap();
    let (leader, path) = test_cluster_with_conf_file(&leader_dir, OLD).await;
    std::fs::write(
        &path,
        format!("{NEW}\n[topology]\nfile = {leader_topology:?}\n"),
    )
    .unwrap();
    leader.reconfigure().unwrap();
    let entry = saved(&leader);
    std::fs::remove_file(&leader_topology).unwrap();

    let own_topology = follower_dir.path().join("own.yaml");
    std::fs::write(&own_topology, "- topology: own\n  flat: true\n").unwrap();
    let own = format!("{OLD}\n[topology]\nfile = {own_topology:?}\n");
    let follower = follower(&follower_dir, &own);
    assert_eq!(default_topology_name(&follower), "own");

    follower.apply_operation(&entry);
    assert_eq!(default_topology_name(&follower), "own");
    follower.refresh_local_files();
    assert_eq!(default_topology_name(&follower), "own");
    assert_eq!(follower.config().scheduler.kill_wait_secs, 45);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_snapshot_without_saved_settings_puts_a_controller_back_on_its_startup_config() {
    let (leader_dir, dir, other) = (
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
    );
    let leader = reconfigured_leader(&leader_dir).await;
    let holder = follower(&dir, OLD);
    holder.apply_operation(&saved(&leader));
    assert_eq!(holder.config().scheduler.kill_wait_secs, 45);

    let never_reconfigured = follower(&other, OLD);
    holder
        .restore_from_snapshot(&never_reconfigured.snapshot_state().unwrap())
        .unwrap();

    assert_eq!(*holder.live_settings.read(), None);
    assert_eq!(
        holder.config().scheduler.kill_wait_secs,
        config(OLD).scheduler.kill_wait_secs
    );
    assert_eq!(holder.get_node("n1").unwrap().features, ["featA"]);
}

#[test]
fn the_billing_weights_handle_starts_from_the_settings_in_force() {
    let dir = TempDir::new().unwrap();
    let cm = follower(&dir, OLD);
    let weighted = OLD.replace(
        "interval_secs = 3",
        "interval_secs = 3\ntres_billing_weights = \"CPU=3.0\"",
    );
    cm.apply_operation(&WalOperation::LiveSettingsUpdate {
        settings: config(&weighted).live_settings().unwrap(),
    });

    let handle = Arc::new(parking_lot::RwLock::new(
        config(OLD).scheduler.billing_weights(),
    ));
    cm.set_billing_weights_handle(handle.clone());
    assert_eq!(handle.read().cpu, 3.0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_snapshot_carries_the_saved_settings() {
    let (leader_dir, follower_dir) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let leader = reconfigured_leader(&leader_dir).await;
    register_node(&leader, "n1", 8, 16000);

    let restored = follower(&follower_dir, OLD);
    restored
        .restore_from_snapshot(&leader.snapshot_state().unwrap())
        .unwrap();

    assert_new_settings(&restored);
    assert_eq!(*restored.live_settings.read(), *leader.live_settings.read());
}

#[test]
fn a_snapshot_without_saved_settings_keeps_the_startup_config() {
    let (dir, other) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let never_reconfigured = follower(&dir, NEW);
    let snapshot = never_reconfigured.snapshot_state().unwrap();
    assert!(!String::from_utf8_lossy(&snapshot).contains("live_settings"));

    let restored = follower(&other, OLD);
    restored.restore_from_snapshot(&snapshot).unwrap();
    assert_eq!(
        restored.config().scheduler.kill_wait_secs,
        config(OLD).scheduler.kill_wait_secs
    );
    assert_eq!(*restored.live_settings.read(), None);
}

#[test]
fn unusable_saved_settings_leave_the_running_config_alone() {
    let dir = TempDir::new().unwrap();
    let follower = follower(&dir, OLD);
    follower.apply_operation(&WalOperation::LiveSettingsUpdate {
        settings: "not json".into(),
    });
    assert_eq!(follower.config().nodes[0].cpus, 2);
    // Still recorded, so this controller's snapshot matches every other one's.
    assert_eq!(follower.live_settings.read().as_deref(), Some("not json"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_controller_keeps_its_own_nodes_when_restart_only_fields_differ() {
    let (leader_dir, follower_dir) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let leader = reconfigured_leader(&leader_dir).await;
    let own = OLD.replace("cpus = 2", "cpus = 2\ncore_spec_count = 1");
    let follower = follower(&follower_dir, &own);

    follower.apply_operation(&saved(&leader));

    let config = follower.config();
    assert_eq!(config.nodes[0].core_spec_count, Some(1));
    assert_eq!(config.nodes[0].features, ["featA"]);
    assert_eq!(follower.get_node("n1").unwrap().features, ["featA"]);
    assert_eq!(
        config.scheduler.kill_wait_secs, 45,
        "the rest still applies"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_older_controller_refuses_a_snapshot_that_carries_saved_settings() {
    let (dir, other) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let (leader, _path) = test_cluster_with_conf_file(&dir, OLD).await;
    assert!(an_older_controller_installs(
        &leader.snapshot_state().unwrap()
    ));

    leader.reconfigure().unwrap();
    let snapshot = leader.snapshot_state().unwrap();
    assert!(
        !an_older_controller_installs(&snapshot),
        "it would drop the saved settings and run its own file"
    );

    let restored = follower(&other, OLD);
    restored.restore_from_snapshot(&snapshot).unwrap();
    assert_eq!(*restored.live_settings.read(), *leader.live_settings.read());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unchanged_reconfigure_keeps_the_committed_settings_text() {
    let dir = TempDir::new().unwrap();
    let (leader, _path) = test_cluster_with_conf_file(&dir, OLD).await;
    leader.reconfigure().unwrap();
    // The same values in another text form, as a later load could serialize them.
    let committed = format!(" {}", leader.live_settings.read().clone().unwrap());
    leader.apply_operation(&WalOperation::LiveSettingsUpdate {
        settings: committed.clone(),
    });

    leader.reconfigure().unwrap();

    assert_eq!(leader.live_settings.read().as_deref(), Some(&*committed));
}

#[test]
fn a_controller_tells_whether_its_conf_file_sets_the_saved_settings() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("spur.conf");
    std::fs::write(&path, OLD).unwrap();
    let cm =
        ClusterManager::new_with_config_path(config(OLD), dir.path(), Some(path.clone())).unwrap();
    let saved = |toml: &str| config(toml).live_settings().unwrap();

    assert_eq!(cm.conf_file_matches(&saved(OLD)), Some(true));
    assert_eq!(cm.conf_file_matches(&saved(NEW)), Some(false));
    // The file as it is now counts, not the one this controller started with.
    std::fs::write(&path, NEW).unwrap();
    assert_eq!(cm.conf_file_matches(&saved(NEW)), Some(true));
    std::fs::remove_file(&path).unwrap();
    assert_eq!(cm.conf_file_matches(&saved(NEW)), None);
}
