// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Reconcile of job clusters beside the legacy cluster, against a real `ClusterManager`.

use super::*;

use spur_core::job::{JobSpec, JobState};
use spur_core::k0s::K8sJobCluster;
use spur_core::wal::WalOperation;
use tempfile::TempDir;

use crate::cluster::tests::{
    register_node, run_cluster_job_unplaced, start_unplaced, test_cluster_with_cluster_jobs,
    wait_for,
};
use crate::k8s_job_lifecycle::test_support::cluster_job_spec;
use crate::raft::StateMachineApply;

fn net() -> ClusterNetworking {
    ClusterNetworking {
        wg_enabled: true,
        mesh_cidr: "10.44.0.0/16".into(),
        mesh_interface: "spur0".into(),
        pod_cidr: "10.42.0.0/16".into(),
        service_cidr: "10.43.0.0/16".into(),
        cni_mtu: 1450,
        cni: "kuberouter".into(),
        control_plane_node: None,
        provisioning_timeout: Duration::from_secs(600),
        kubelet_pulls: Default::default(),
    }
}

fn job_cluster(
    job_id: JobId,
    phase: K0sPhase,
    control_plane: &[&str],
    members: &[&str],
) -> K8sJobCluster {
    let names = |v: &[&str]| v.iter().map(|n| n.to_string()).collect();
    K8sJobCluster {
        job_id,
        name: format!("job-{job_id}"),
        state: K0sClusterState {
            phase,
            control_plane_node: None,
            control_plane_nodes: names(control_plane),
            member_nodes: names(members),
            reset_requested: false,
        },
        script_released: false,
    }
}

/// A record can only be created as Provisioning for a running job, so any other phase is
/// reached by a second set.
fn put_job_cluster(cm: &ClusterManager, record: &K8sJobCluster) {
    run_cluster_job_unplaced(cm, record.job_id);
    let mut created = record.clone();
    created.state.phase = K0sPhase::Provisioning;
    set_job_cluster(cm, &created);
    if record.state.phase != K0sPhase::Provisioning {
        set_job_cluster(cm, record);
    }
}

fn set_job_cluster(cm: &ClusterManager, record: &K8sJobCluster) {
    run_cluster_job_unplaced(cm, record.job_id);
    cm.set_k8s_job_cluster(record).unwrap();
    let want = record.clone();
    wait_for("job cluster record applied", || {
        cm.k8s_job_cluster(want.job_id).is_some_and(|c| c == want)
    });
}

async fn cluster_with_nodes(names: &[&str]) -> (TempDir, Arc<ClusterManager>) {
    let dir = TempDir::new().unwrap();
    let cm = test_cluster_with_cluster_jobs(&dir).await;
    for name in names {
        register_node(&cm, name, 4, 8000);
    }
    (dir, cm)
}

/// A node the controller has no address for, so no agent RPC can reach it.
fn register_unreachable(cm: &ClusterManager, name: &str) {
    cm.apply_operation(&WalOperation::NodeRegister {
        name: name.into(),
        hostname: name.into(),
        resources: Default::default(),
        address: String::new(),
        port: 0,
        wg_pubkey: String::new(),
        version: String::new(),
        labels: Default::default(),
        source: Default::default(),
        capabilities: Vec::new(),
        agent_instance: String::new(),
    });
}

/// A Provisioning record for a job, which a role can be assigned under; a later set moves it on.
fn put_live_job_cluster(cm: &ClusterManager, record: &K8sJobCluster) {
    let mut live = record.clone();
    live.state.phase = K0sPhase::Provisioning;
    put_job_cluster(cm, &live);
}

/// A role can only be assigned to a live job cluster, so a missing record is created for the node.
fn assign(cm: &ClusterManager, node: &str, role: K0sRole, ip: &str, job: Option<JobId>) {
    if let Some(id) = job.filter(|id| cm.k8s_job_cluster(*id).is_none()) {
        put_job_cluster(
            cm,
            &job_cluster(id, K0sPhase::Provisioning, &[node], &[node]),
        );
    }
    let last_octet = ip.rsplit('.').next().unwrap_or("0");
    cm.assign_node_k0s(node, role, ip, &format!("10.42.{last_octet}.0/24"), job)
        .unwrap();
    wait_for("role applied", || {
        cm.get_node(node)
            .is_some_and(|n| n.k0s_role == Some(role) && n.k0s_cluster_job == job)
    });
}

fn view(cm: &ClusterManager, key: ClusterKey) -> ClusterView {
    ClusterView {
        key,
        state: cm.k8s_cluster_state(key).unwrap(),
    }
}

fn cluster_node_names(cm: &ClusterManager, key: ClusterKey) -> Vec<String> {
    let mut names: Vec<String> = cm
        .k8s_cluster_nodes(key)
        .into_iter()
        .map(|n| n.name)
        .collect();
    names.sort();
    names
}

fn provision(cm: &ClusterManager, key: ClusterKey) {
    provision_assignments(cm, &net(), &view(cm, key)).unwrap();
}

fn wait_roled(cm: &ClusterManager, names: &[&str]) {
    wait_for("roles assigned", || {
        names
            .iter()
            .all(|n| cm.get_node(n).is_some_and(|x| x.k0s_role.is_some()))
    });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn legacy_teardown_clears_the_role_when_the_stop_cannot_be_delivered() {
    let (_dir, cm) = cluster_with_nodes(&[]).await;
    register_unreachable(&cm, "cp");
    assign(&cm, "cp", K0sRole::Controller, "10.44.0.1", None);

    let down = ClusterView {
        key: ClusterKey::Legacy,
        state: K0sClusterState {
            phase: K0sPhase::Down,
            ..Default::default()
        },
    };
    let mut starts = StartTracker::default();
    assert!(!reconcile_phase(&cm, &net(), &down, &mut starts, false).await);

    wait_for("role cleared although no stop could be delivered", || {
        cm.get_node("cp").is_some_and(|n| n.k0s_role.is_none())
    });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn k8s_cluster_state_reads_one_cluster() {
    let (_dir, cm) = cluster_with_nodes(&[]).await;
    assert_eq!(
        cm.k8s_cluster_state(ClusterKey::Legacy),
        Some(cm.k0s_state())
    );
    assert_eq!(cm.k8s_cluster_state(ClusterKey::Job(7)), None);
    let record = job_cluster(7, K0sPhase::Ready, &["a"], &["a"]);
    put_job_cluster(&cm, &record);
    assert_eq!(cm.k8s_cluster_state(ClusterKey::Job(7)), Some(record.state));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_job_clusters_provision_independently() {
    let (_dir, cm) = cluster_with_nodes(&["a1", "a2", "b1", "b2"]).await;
    put_job_cluster(
        &cm,
        &job_cluster(1, K0sPhase::Provisioning, &["a1"], &["a1", "a2"]),
    );
    put_job_cluster(
        &cm,
        &job_cluster(2, K0sPhase::Provisioning, &["b1"], &["b1", "b2"]),
    );

    provision(&cm, ClusterKey::Job(1));
    wait_roled(&cm, &["a1", "a2"]);
    provision(&cm, ClusterKey::Job(2));
    wait_roled(&cm, &["b1", "b2"]);

    assert_eq!(cluster_node_names(&cm, ClusterKey::Job(1)), ["a1", "a2"]);
    assert_eq!(cluster_node_names(&cm, ClusterKey::Job(2)), ["b1", "b2"]);
    assert!(cluster_node_names(&cm, ClusterKey::Legacy).is_empty());
    let node = |n: &str| cm.get_node(n).unwrap();
    assert_eq!(node("a1").k0s_role, Some(K0sRole::Controller));
    assert_eq!(node("a2").k0s_role, Some(K0sRole::Worker));
    assert_eq!(node("b1").k0s_role, Some(K0sRole::Controller));
    assert_eq!(node("a2").k0s_cluster_job, Some(1));
    assert_eq!(node("b2").k0s_cluster_job, Some(2));
    assert_eq!(
        cm.k8s_job_cluster(1).unwrap().state.phase,
        K0sPhase::Provisioning,
        "provisioning must not move the phase"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pod_cidr_ordinals_are_unique_across_clusters() {
    let (_dir, cm) = cluster_with_nodes(&["l1", "l2", "a1", "a2", "b1", "b2"]).await;
    cm.set_k0s_phase(
        K0sPhase::Provisioning,
        Some("l1".into()),
        vec!["l1".into()],
        vec!["l1".into(), "l2".into()],
        false,
    )
    .unwrap();
    wait_for("legacy scope recorded", || {
        cm.k0s_state().member_nodes.len() == 2
    });
    put_job_cluster(
        &cm,
        &job_cluster(1, K0sPhase::Provisioning, &["a1"], &["a1", "a2"]),
    );
    put_job_cluster(
        &cm,
        &job_cluster(2, K0sPhase::Provisioning, &["b1"], &["b1", "b2"]),
    );

    for (key, nodes) in [
        (ClusterKey::Legacy, ["l1", "l2"]),
        (ClusterKey::Job(1), ["a1", "a2"]),
        (ClusterKey::Job(2), ["b1", "b2"]),
    ] {
        provision(&cm, key);
        wait_roled(&cm, &nodes);
    }

    let all = ["l1", "l2", "a1", "a2", "b1", "b2"].map(|n| cm.get_node(n).unwrap());
    let pods: HashSet<_> = all.iter().filter_map(|n| n.k0s_pod_cidr.clone()).collect();
    let ips: HashSet<_> = all.iter().filter_map(|n| n.k0s_mesh_ip.clone()).collect();
    assert_eq!(pods.len(), 6, "pod ranges: {pods:?}");
    assert_eq!(ips.len(), 6, "mesh ips: {ips:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn legacy_assignment_skips_job_cluster_members() {
    let (_dir, cm) = cluster_with_nodes(&["a-job", "legacy-n"]).await;
    put_job_cluster(
        &cm,
        &job_cluster(3, K0sPhase::Provisioning, &["a-job"], &["a-job"]),
    );
    cm.set_k0s_phase(
        K0sPhase::Provisioning,
        Some("legacy-n".into()),
        Vec::new(),
        Vec::new(),
        false,
    )
    .unwrap();
    wait_for("legacy provisioning", || {
        cm.k0s_state().phase == K0sPhase::Provisioning
    });

    provision(&cm, ClusterKey::Legacy);
    wait_roled(&cm, &["legacy-n"]);

    assert!(cm.get_node("a-job").unwrap().k0s_role.is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn job_cluster_with_no_members_assigns_nothing() {
    let (_dir, cm) = cluster_with_nodes(&["n1", "n2"]).await;
    put_job_cluster(&cm, &job_cluster(5, K0sPhase::Provisioning, &[], &[]));

    provision(&cm, ClusterKey::Job(5));

    assert!(cm.get_nodes().iter().all(|n| n.k0s_role.is_none()));
    assert_eq!(
        cm.k8s_job_cluster(5).unwrap().state.phase,
        K0sPhase::Provisioning
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn job_cluster_with_no_control_plane_assigns_nothing() {
    let (_dir, cm) = cluster_with_nodes(&["a1", "a2"]).await;
    put_job_cluster(&cm, &job_cluster(1, K0sPhase::Ready, &[], &["a1", "a2"]));

    provision(&cm, ClusterKey::Job(1));

    assert!(cm.get_nodes().iter().all(|n| n.k0s_role.is_none()));
    let state = cm.k8s_job_cluster(1).unwrap().state;
    assert_eq!(state.phase, K0sPhase::Ready);
    assert!(state.control_plane_nodes.is_empty(), "no bootstrap write");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn job_cluster_down_is_not_reverted_by_a_late_ready() {
    let (_dir, cm) = cluster_with_nodes(&["a1"]).await;
    let mut down = job_cluster(1, K0sPhase::Down, &["a1"], &["a1"]);
    down.state.reset_requested = true;
    put_job_cluster(&cm, &down);

    let mut late = down.clone();
    late.state.phase = K0sPhase::Ready;
    late.state.reset_requested = false;
    cm.set_k8s_job_cluster(&late).unwrap();
    write_phase(&cm, ClusterKey::Job(1), K0sPhase::Ready, None).unwrap();

    assert_eq!(cm.k8s_job_cluster(1), Some(down));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn job_cluster_down_is_not_reverted_by_a_late_degraded() {
    let (_dir, cm) = cluster_with_nodes(&["a1"]).await;
    let down = job_cluster(1, K0sPhase::Down, &["a1"], &["a1"]);
    put_job_cluster(&cm, &down);

    write_phase(&cm, ClusterKey::Job(1), K0sPhase::Degraded, None).unwrap();
    let mut late = down.clone();
    late.state.phase = K0sPhase::Provisioning;
    cm.set_k8s_job_cluster(&late).unwrap();

    assert_eq!(cm.k8s_job_cluster(1), Some(down));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn job_cluster_down_is_not_reverted_through_the_loop_functions() {
    let (_dir, cm) = cluster_with_nodes(&["a1"]).await;
    put_job_cluster(
        &cm,
        &job_cluster(1, K0sPhase::Provisioning, &["a1"], &["a1"]),
    );
    set_job_cluster(&cm, &job_cluster(1, K0sPhase::Down, &["a1"], &["a1"]));

    let before = cm.committed_log_index();

    maybe_mark_ready(&cm, ClusterKey::Job(1), &HashSet::from(["a1".to_string()]));

    assert_eq!(cm.committed_log_index(), before, "no write may be proposed");
    assert_eq!(cm.k8s_job_cluster(1).unwrap().state.phase, K0sPhase::Down);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn removed_job_cluster_is_not_resurrected_by_a_late_set() {
    let (_dir, cm) = cluster_with_nodes(&["a1"]).await;
    put_job_cluster(&cm, &job_cluster(1, K0sPhase::Ready, &["a1"], &["a1"]));
    cm.remove_k8s_job_cluster(1).unwrap();
    wait_for("removed", || cm.k8s_job_cluster(1).is_none());

    for phase in [K0sPhase::Ready, K0sPhase::Degraded, K0sPhase::Down] {
        cm.set_k8s_job_cluster(&job_cluster(1, phase, &["a1"], &["a1"]))
            .unwrap();
    }

    assert!(cm.k8s_job_cluster(1).is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn job_cluster_set_creates_only_from_provisioning() {
    let (_dir, cm) = cluster_with_nodes(&[]).await;
    run_cluster_job_unplaced(&cm, 1);
    for phase in [K0sPhase::Ready, K0sPhase::Degraded, K0sPhase::Down] {
        cm.set_k8s_job_cluster(&job_cluster(1, phase, &["a1"], &["a1"]))
            .unwrap();
        assert!(cm.k8s_job_cluster(1).is_none(), "{phase:?} must not create");
    }

    set_job_cluster(
        &cm,
        &job_cluster(1, K0sPhase::Provisioning, &["a1"], &["a1"]),
    );
    set_job_cluster(&cm, &job_cluster(1, K0sPhase::Ready, &["a1"], &["a1"]));
    set_job_cluster(&cm, &job_cluster(1, K0sPhase::Down, &["a1"], &["a1"]));
}

fn set_op(record: &K8sJobCluster) -> WalOperation {
    WalOperation::K8sJobClusterSet {
        job_id: record.job_id,
        name: record.name.clone(),
        phase: record.state.phase,
        control_plane_nodes: record.state.control_plane_nodes.clone(),
        member_nodes: record.state.member_nodes.clone(),
        reset_requested: record.state.reset_requested,
        script_released: record.script_released,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_job_cluster_record_is_not_created_for_a_job_that_is_not_running() {
    let (_dir, cm) = cluster_with_nodes(&[]).await;
    let record = job_cluster(5, K0sPhase::Provisioning, &["a1"], &["a1"]);

    cm.apply_operation(&set_op(&record));
    assert!(cm.k8s_job_cluster(5).is_none(), "no such job");

    cm.apply_operation(&WalOperation::JobSubmit {
        job_id: 5,
        spec: Box::new(cluster_job_spec("job-5", 1, 1)),
    });
    cm.apply_operation(&set_op(&record));
    assert!(cm.k8s_job_cluster(5).is_none(), "pending job");

    cm.apply_operation(&WalOperation::JobSubmit {
        job_id: 6,
        spec: Box::new(JobSpec::default()),
    });
    start_unplaced(&cm, 6);
    cm.apply_operation(&set_op(&job_cluster(
        6,
        K0sPhase::Provisioning,
        &["a1"],
        &["a1"],
    )));
    assert!(
        cm.k8s_job_cluster(6).is_none(),
        "running job with no cluster request"
    );

    start_unplaced(&cm, 5);
    cm.apply_operation(&set_op(&record));
    assert_eq!(cm.k8s_job_cluster(5), Some(record.clone()), "running job");

    cm.apply_operation(&WalOperation::K8sJobClusterRemove { job_id: 5 });
    cm.apply_operation(&WalOperation::JobSuspend {
        job_id: 5,
        at: chrono::Utc::now(),
        preempted_by: None,
        preempt_qos: None,
        by: None,
    });
    assert_eq!(cm.get_job(5).unwrap().state, JobState::Suspended);
    cm.apply_operation(&set_op(&record));
    assert_eq!(cm.k8s_job_cluster(5), Some(record), "suspended job");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_job_cluster_record_update_does_not_need_the_job() {
    let (_dir, cm) = cluster_with_nodes(&[]).await;
    put_job_cluster(
        &cm,
        &job_cluster(1, K0sPhase::Provisioning, &["a1"], &["a1"]),
    );
    cm.apply_operation(&WalOperation::job_failed_by_controller(1));
    assert_ne!(cm.get_job(1).unwrap().state, JobState::Running);

    set_job_cluster(&cm, &job_cluster(1, K0sPhase::Down, &["a1"], &["a1"]));
}

fn assign_op(node: &str, job: Option<JobId>) -> WalOperation {
    WalOperation::NodeK0sAssign {
        name: node.into(),
        role: K0sRole::Worker,
        mesh_ip: "10.44.0.9".into(),
        pod_cidr: "10.42.9.0/24".into(),
        cluster_job: job,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_job_cluster_role_is_not_assigned_without_a_live_record() {
    let (_dir, cm) = cluster_with_nodes(&["a1"]).await;

    cm.apply_operation(&assign_op("a1", Some(3)));
    assert!(cm.get_node("a1").unwrap().k0s_role.is_none(), "no record");

    put_job_cluster(
        &cm,
        &job_cluster(3, K0sPhase::Provisioning, &["a1"], &["a1"]),
    );
    cm.apply_operation(&assign_op("a1", Some(3)));
    assert_eq!(
        cm.get_node("a1").unwrap().k0s_cluster_job,
        Some(3),
        "live record"
    );

    cm.apply_operation(&WalOperation::NodeK0sClear { name: "a1".into() });
    set_job_cluster(&cm, &job_cluster(3, K0sPhase::Down, &["a1"], &["a1"]));
    cm.apply_operation(&assign_op("a1", Some(3)));
    assert!(cm.get_node("a1").unwrap().k0s_role.is_none(), "down record");

    cm.apply_operation(&assign_op("a1", None));
    assert_eq!(cm.get_node("a1").unwrap().k0s_cluster_job, None);
    assert!(
        cm.get_node("a1").unwrap().k0s_role.is_some(),
        "legacy assign is unconditional"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cluster_whose_job_ended_is_not_provisioned() {
    let (_dir, cm) = cluster_with_nodes(&["a1"]).await;
    let record = job_cluster(1, K0sPhase::Provisioning, &["a1"], &["a1"]);
    put_job_cluster(&cm, &record);
    let tick_top = view(&cm, ClusterKey::Job(1));
    assert!(view_for_turn(&cm, &tick_top).is_some(), "running job");

    cm.apply_operation(&WalOperation::job_failed_by_controller(1));
    assert!(
        view_for_turn(&cm, &tick_top).is_none(),
        "ended job, live record"
    );

    set_job_cluster(&cm, &job_cluster(1, K0sPhase::Down, &["a1"], &["a1"]));
    let down = view(&cm, ClusterKey::Job(1));
    assert!(
        view_for_turn(&cm, &down).is_some(),
        "a down record is still torn down"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_job_cluster_turn_reads_its_record_fresh() {
    let (_dir, cm) = cluster_with_nodes(&["a1"]).await;
    put_job_cluster(
        &cm,
        &job_cluster(1, K0sPhase::Provisioning, &["a1"], &["a1"]),
    );
    let tick_top = view(&cm, ClusterKey::Job(1));
    set_job_cluster(&cm, &job_cluster(1, K0sPhase::Down, &["a1"], &["a1"]));

    let turn = view_for_turn(&cm, &tick_top).unwrap();
    assert_eq!(turn.state.phase, K0sPhase::Down);

    cm.remove_k8s_job_cluster(1).unwrap();
    wait_for("removed", || cm.k8s_job_cluster(1).is_none());
    assert!(view_for_turn(&cm, &tick_top).is_none(), "gone: skipped");

    let legacy = view(&cm, ClusterKey::Legacy);
    cm.set_k0s_phase(K0sPhase::Provisioning, None, Vec::new(), Vec::new(), false)
        .unwrap();
    // The legacy state read happens at the turn (after the catch-up gate), not at the tick top, so
    // a change applied since the tick began is seen.
    let turn = view_for_turn(&cm, &legacy).unwrap();
    assert_eq!(turn.state.phase, K0sPhase::Provisioning);
    assert_ne!(
        turn.state, legacy.state,
        "legacy re-reads, not the stale tick-top view"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn down_tick_aborts_in_flight_starts_and_keeps_the_record() {
    let (_dir, cm) = cluster_with_nodes(&["n1"]).await;
    put_job_cluster(&cm, &job_cluster(7, K0sPhase::Down, &["n1"], &["n1"]));
    let start = tokio::spawn(std::future::pending::<()>());
    let mut starts = StartTracker::default();
    starts.track_start("n1", start.abort_handle());
    let down = view(&cm, ClusterKey::Job(7));

    reconcile_phase(&cm, &net(), &down, &mut starts, false).await;

    assert!(start.await.unwrap_err().is_cancelled(), "start aborted");
    assert!(!starts.is_in_flight("n1"));
    assert!(cm.k8s_job_cluster(7).is_some(), "record outlives the abort");

    reconcile_phase(&cm, &net(), &down, &mut starts, false).await;
    wait_for("removed on the next tick", || {
        cm.k8s_job_cluster(7).is_none()
    });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn down_tick_does_not_send_a_second_stop_while_one_is_in_flight() {
    let (_dir, cm) = cluster_with_nodes(&[]).await;
    register_unreachable(&cm, "j1");
    let ended = job_cluster(7, K0sPhase::Down, &["j1"], &["j1"]);
    put_live_job_cluster(&cm, &ended);
    assign(&cm, "j1", K0sRole::Controller, "10.44.0.2", Some(7));
    set_job_cluster(&cm, &ended);
    let mut starts = StartTracker::default();
    starts.stops.mark_in_flight("j1");

    let down = view(&cm, ClusterKey::Job(7));
    reconcile_phase(&cm, &net(), &down, &mut starts, false).await;

    // A second stop attempt would have failed on the missing address and recorded a reason.
    assert!(cm.get_node("j1").unwrap().k0s_last_error.is_none());
    assert!(cm.k8s_job_cluster(7).is_some(), "a stop is still in flight");
    assert!(starts.stops.in_flight.contains("j1"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remove_node_refused_while_a_job_cluster_holds_it() {
    let (_dir, cm) = cluster_with_nodes(&["j1"]).await;
    assign(&cm, "j1", K0sRole::Worker, "10.44.0.2", Some(7));

    let err = cm.remove_node("j1", false, None).unwrap_err().to_string();

    assert!(err.contains("job 7"), "{err}");
    assert!(err.contains("stop is confirmed"), "{err}");
    assert!(cm.get_node("j1").is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn forced_remove_frees_a_stuck_node_and_drops_the_drained_record() {
    let (_dir, cm) = cluster_with_nodes(&[]).await;
    register_unreachable(&cm, "j1");
    assign(&cm, "j1", K0sRole::Controller, "10.44.0.2", Some(7));
    put_job_cluster(&cm, &job_cluster(7, K0sPhase::Down, &["j1"], &["j1"]));

    cm.remove_node("j1", true, None).unwrap();

    wait_for("node gone", || cm.get_node("j1").is_none());
    wait_for("record dropped", || cm.k8s_job_cluster(7).is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn forced_remove_keeps_the_record_while_another_node_holds_it() {
    let (_dir, cm) = cluster_with_nodes(&[]).await;
    register_unreachable(&cm, "j1");
    register_unreachable(&cm, "j2");
    let ended = job_cluster(7, K0sPhase::Down, &["j1"], &["j1", "j2"]);
    put_live_job_cluster(&cm, &ended);
    assign(&cm, "j1", K0sRole::Controller, "10.44.0.2", Some(7));
    assign(&cm, "j2", K0sRole::Worker, "10.44.0.3", Some(7));
    set_job_cluster(&cm, &ended);

    cm.remove_node("j1", true, None).unwrap();

    wait_for("node gone", || cm.get_node("j1").is_none());
    assert!(cm.k8s_job_cluster(7).is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn forced_remove_keeps_the_record_of_a_live_cluster() {
    let (_dir, cm) = cluster_with_nodes(&["j2"]).await;
    register_unreachable(&cm, "j1");
    put_job_cluster(
        &cm,
        &job_cluster(7, K0sPhase::Ready, &["j1"], &["j1", "j2"]),
    );
    assign(&cm, "j1", K0sRole::Controller, "10.44.0.2", Some(7));

    cm.remove_node("j1", true, None).unwrap();

    wait_for("node gone", || cm.get_node("j1").is_none());
    assert!(cm.k8s_job_cluster(7).is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remove_node_allowed_after_the_role_is_cleared() {
    let (_dir, cm) = cluster_with_nodes(&["j1", "legacy-n", "plain"]).await;
    assign(&cm, "j1", K0sRole::Worker, "10.44.0.2", Some(7));
    assign(&cm, "legacy-n", K0sRole::Worker, "10.44.0.3", None);

    write_clear_node(&cm, ClusterKey::Job(7), "j1").unwrap();
    wait_for("cleared", || cm.get_node("j1").unwrap().k0s_role.is_none());

    cm.remove_node("j1", false, None).unwrap();
    cm.remove_node("legacy-n", false, None).unwrap();
    cm.remove_node("plain", false, None).unwrap();
    assert!(cm.get_nodes().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn job_cluster_is_marked_ready_once_its_control_plane_is_active() {
    let (_dir, cm) = cluster_with_nodes(&["a1"]).await;
    put_job_cluster(
        &cm,
        &job_cluster(1, K0sPhase::Provisioning, &["a1"], &["a1"]),
    );

    maybe_mark_ready(&cm, ClusterKey::Job(1), &HashSet::from(["a1".to_string()]));

    wait_for("ready", || {
        cm.k8s_job_cluster(1)
            .is_some_and(|c| c.state.phase == K0sPhase::Ready)
    });
    assert_eq!(cm.k0s_state().phase, K0sPhase::Down, "legacy untouched");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn write_phase_for_a_removed_job_cluster_is_an_error() {
    let (_dir, cm) = cluster_with_nodes(&[]).await;
    let err = write_phase(&cm, ClusterKey::Job(9), K0sPhase::Ready, None).unwrap_err();
    assert!(err.downcast_ref::<NoSuchCluster>().is_some(), "{err}");
    assert!(cm.k8s_job_cluster(9).is_none(), "must not recreate it");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_gone_cluster_is_not_reported_as_having_no_control_plane() {
    let (_dir, cm) = cluster_with_nodes(&[]).await;
    let Err(gone) = connect_control_plane(&cm, ClusterKey::Job(9)).await else {
        panic!("a cluster that does not exist has no control plane");
    };
    assert!(gone.downcast_ref::<NoSuchCluster>().is_some(), "{gone}");
    let Err(none_yet) = connect_control_plane(&cm, ClusterKey::Legacy).await else {
        panic!("legacy has no control plane yet");
    };
    assert!(none_yet
        .to_string()
        .contains("no control-plane node assigned yet"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn routed_writes_never_reach_another_clusters_node() {
    let (_dir, cm) = cluster_with_nodes(&["legacy-n", "job-n"]).await;
    assign(&cm, "legacy-n", K0sRole::Worker, "10.44.0.2", None);
    assign(&cm, "job-n", K0sRole::Worker, "10.44.0.3", Some(7));

    assert!(write_clear_node(&cm, ClusterKey::Job(7), "legacy-n").is_err());
    assert!(write_clear_node(&cm, ClusterKey::Legacy, "job-n").is_err());
    assert!(write_clear_node(&cm, ClusterKey::Job(8), "job-n").is_err());
    assert!(write_node_error(&cm, ClusterKey::Legacy, "job-n", Some("x".into())).is_err());
    assert!(cm.get_node("legacy-n").unwrap().k0s_role.is_some());
    assert!(cm.get_node("job-n").unwrap().k0s_role.is_some());

    write_node_error(&cm, ClusterKey::Job(7), "job-n", Some("why".into())).unwrap();
    wait_for("error recorded", || {
        cm.get_node("job-n").unwrap().k0s_last_error.as_deref() == Some("why")
    });
    write_clear_node(&cm, ClusterKey::Job(7), "job-n").unwrap();
    wait_for("cleared", || {
        cm.get_node("job-n").unwrap().k0s_role.is_none()
    });
    assert!(cm.get_node("legacy-n").unwrap().k0s_role.is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn teardown_of_one_cluster_leaves_the_other_ready() {
    let (_dir, cm) = cluster_with_nodes(&[]).await;
    for name in ["a1", "a2", "b1", "b2"] {
        register_unreachable(&cm, name);
    }
    let ended = job_cluster(1, K0sPhase::Down, &["a1"], &["a1", "a2"]);
    put_live_job_cluster(&cm, &ended);
    put_job_cluster(
        &cm,
        &job_cluster(2, K0sPhase::Ready, &["b1"], &["b1", "b2"]),
    );
    assign(&cm, "a1", K0sRole::Controller, "10.44.0.2", Some(1));
    assign(&cm, "a2", K0sRole::Worker, "10.44.0.3", Some(1));
    set_job_cluster(&cm, &ended);
    assign(&cm, "b1", K0sRole::Controller, "10.44.0.4", Some(2));
    assign(&cm, "b2", K0sRole::Worker, "10.44.0.5", Some(2));
    let before = cm.k8s_job_cluster(2).unwrap();

    let mut starts = StartTracker::default();
    let down = view(&cm, ClusterKey::Job(1));
    reconcile_phase(&cm, &net(), &down, &mut starts, false).await;
    apply_stop_results(
        &cm,
        ClusterKey::Job(1),
        vec![("a1".to_string(), Ok(())), ("a2".to_string(), Ok(()))],
    );

    wait_for("cluster 1 freed", || {
        cluster_node_names(&cm, ClusterKey::Job(1)).is_empty()
    });
    assert_eq!(cluster_node_names(&cm, ClusterKey::Job(2)), ["b1", "b2"]);
    assert_eq!(cm.k8s_job_cluster(2), Some(before));
    for name in ["b1", "b2"] {
        let node = cm.get_node(name).unwrap();
        assert_eq!(node.k0s_cluster_job, Some(2));
        assert!(node.k0s_last_error.is_none(), "{name} was not touched");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn job_cluster_role_stays_until_stop_is_confirmed() {
    let (_dir, cm) = cluster_with_nodes(&[]).await;
    for name in ["j1", "j2"] {
        register_unreachable(&cm, name);
    }
    let ended = job_cluster(7, K0sPhase::Down, &["j1"], &["j1", "j2"]);
    put_live_job_cluster(&cm, &ended);
    assign(&cm, "j1", K0sRole::Controller, "10.44.0.2", Some(7));
    assign(&cm, "j2", K0sRole::Worker, "10.44.0.3", Some(7));
    set_job_cluster(&cm, &ended);
    let key = ClusterKey::Job(7);

    let mut starts = StartTracker::default();
    reconcile_phase(&cm, &net(), &view(&cm, key), &mut starts, false).await;

    for name in ["j1", "j2"] {
        wait_for("reason recorded", || {
            cm.get_node(name)
                .and_then(|n| n.k0s_last_error)
                .is_some_and(|e| e.contains("no agent address"))
        });
        let node = cm.get_node(name).unwrap();
        assert!(node.is_k0s_reserved(), "{name} must stay out of scheduling");
    }
    assert!(
        cm.k8s_job_cluster(7).is_some(),
        "record kept while nodes remain"
    );

    starts.stops.mark_in_flight("j1");
    starts.stops.push_outcome("j1", Ok(()));
    reconcile_phase(&cm, &net(), &view(&cm, key), &mut starts, false).await;
    wait_for("j1 freed", || cm.get_node("j1").unwrap().k0s_role.is_none());
    assert!(cm.get_node("j2").unwrap().is_k0s_reserved());
    assert!(cm.k8s_job_cluster(7).is_some(), "j2 still holds a role");

    starts.stops.mark_in_flight("j2");
    starts.stops.push_outcome("j2", Ok(()));
    reconcile_phase(&cm, &net(), &view(&cm, key), &mut starts, false).await;
    wait_for("j2 freed", || cm.get_node("j2").unwrap().k0s_role.is_none());
    wait_for("record removed", || cm.k8s_job_cluster(7).is_none());
}

/// A node with an agent address, so a stop spawned for it would dial the agent. The tests below
/// never let a stop be spawned for it: they assert on `in_flight`, the record of what was spawned.
fn register_addressed(cm: &ClusterManager, name: &str) {
    cm.apply_operation(&WalOperation::NodeRegister {
        name: name.into(),
        hostname: name.into(),
        resources: Default::default(),
        address: "127.0.0.1".into(),
        port: 1,
        wg_pubkey: String::new(),
        version: String::new(),
        labels: Default::default(),
        source: Default::default(),
        capabilities: Vec::new(),
        agent_instance: String::new(),
    });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn confirmed_stop_is_not_followed_by_a_second_stop() {
    let (_dir, cm) = cluster_with_nodes(&[]).await;
    register_addressed(&cm, "j1");
    let ended = job_cluster(7, K0sPhase::Down, &["j1"], &["j1"]);
    put_live_job_cluster(&cm, &ended);
    assign(&cm, "j1", K0sRole::Controller, "10.44.0.2", Some(7));
    set_job_cluster(&cm, &ended);
    let key = ClusterKey::Job(7);
    let mut stops = StopTracker::default();
    stops.mark_in_flight("j1");
    stops.push_outcome("j1", Ok(()));

    advance_job_teardown(&cm, key, &mut stops, 0);

    assert!(cm.get_node("j1").unwrap().k0s_role.is_none());
    assert!(stops.in_flight.is_empty(), "no second stop for j1");
    assert!(cm.k8s_job_cluster(7).is_none(), "drained in the same tick");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_task_that_dies_is_reported_as_a_failure() {
    let mut stops = StopTracker::default();
    let handle = spawn_tracked_stop(&mut stops, "j1", async {
        panic!("agent client blew up");
    });
    assert!(stops.in_flight.contains("j1"));

    handle.await.unwrap();
    let outcomes = stops.take_outcomes();

    assert!(!stops.in_flight.contains("j1"), "retried on the next tick");
    let [(node, Err(StopError::Failed(detail)))] = outcomes.as_slice() else {
        panic!("expected one failure, got {outcomes:?}");
    };
    assert_eq!(node, "j1");
    assert!(detail.contains("died"), "{detail}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_role_clear_is_retried_without_a_second_stop() {
    let (_dir, cm) = cluster_with_nodes(&[]).await;
    register_addressed(&cm, "j1");
    let ended = job_cluster(7, K0sPhase::Down, &["j1"], &["j1"]);
    put_live_job_cluster(&cm, &ended);
    assign(&cm, "j1", K0sRole::Controller, "10.44.0.2", Some(7));
    set_job_cluster(&cm, &ended);
    let key = ClusterKey::Job(7);
    let failing = |_: &str| Err(anyhow::anyhow!("propose outcome unknown"));
    let real = |node: &str| write_clear_node(&cm, key, node);
    let no_stop = |_: String, _: String, _: bool| -> StopFuture { Box::pin(async { Ok(()) }) };
    let mut stops = StopTracker::default();
    stops.mark_in_flight("j1");
    stops.push_outcome("j1", Ok(()));

    advance_job_teardown_with(&cm, key, &mut stops, 0, &failing, &no_stop);
    assert!(stops.in_flight.is_empty(), "no stop after a confirmed one");
    assert!(cm.get_node("j1").unwrap().k0s_role.is_some());
    assert!(cm.k8s_job_cluster(7).is_some());

    advance_job_teardown_with(&cm, key, &mut stops, 0, &failing, &no_stop);
    assert!(
        stops.in_flight.is_empty(),
        "still only the clear is retried"
    );
    assert!(cm.get_node("j1").unwrap().k0s_role.is_some());

    advance_job_teardown_with(&cm, key, &mut stops, 0, &real, &no_stop);
    assert!(cm.get_node("j1").unwrap().k0s_role.is_none());
    assert!(stops.in_flight.is_empty());
    assert!(
        stops.confirmed.is_empty(),
        "forgotten once the role is gone"
    );
    assert!(cm.k8s_job_cluster(7).is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn down_tick_with_no_node_left_removes_the_record() {
    let (_dir, cm) = cluster_with_nodes(&["n1"]).await;
    put_job_cluster(&cm, &job_cluster(7, K0sPhase::Down, &["n1"], &["n1"]));
    let mut starts = StartTracker::default();
    starts.join_tokens.insert("n1".into(), "stale".into());

    let down = view(&cm, ClusterKey::Job(7));
    reconcile_phase(&cm, &net(), &down, &mut starts, false).await;

    wait_for("record removed", || cm.k8s_job_cluster(7).is_none());
    assert!(starts.join_tokens.is_empty());
    assert!(cm.get_node("n1").is_some(), "the node itself is untouched");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_stop_keeps_the_role_and_records_the_reason() {
    let (_dir, cm) = cluster_with_nodes(&["j1"]).await;
    assign(&cm, "j1", K0sRole::Worker, "10.44.0.2", Some(7));

    apply_stop_results(
        &cm,
        ClusterKey::Job(7),
        vec![("j1".to_string(), Err(StopError::TimedOut))],
    );

    wait_for("reason recorded", || {
        cm.get_node("j1")
            .and_then(|n| n.k0s_last_error)
            .is_some_and(|e| e.contains("timed out"))
    });
    assert!(cm.get_node("j1").unwrap().is_k0s_reserved());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reregistered_job_cluster_node_keeps_its_role() {
    let (_dir, cm) = cluster_with_nodes(&["j1"]).await;
    assign(&cm, "j1", K0sRole::Worker, "10.44.0.2", Some(7));
    let before = cm.get_node("j1").unwrap();

    // Same resources is a skipped registration, different resources an update; neither replaces the node.
    register_node(&cm, "j1", 4, 8000);
    register_node(&cm, "j1", 8, 16000);

    let after = cm.get_node("j1").unwrap();
    assert_eq!(after.total_resources.cpus, 8, "the update was applied");
    assert_eq!(after.k0s_role, before.k0s_role);
    assert_eq!(after.k0s_mesh_ip, before.k0s_mesh_ip);
    assert_eq!(after.k0s_pod_cidr, before.k0s_pod_cidr);
    assert_eq!(after.k0s_cluster_job, Some(7));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remove_worker_refuses_a_node_of_another_cluster() {
    let (_dir, cm) = cluster_with_nodes(&[]).await;
    register_addressed(&cm, "j1");
    put_job_cluster(&cm, &job_cluster(7, K0sPhase::Ready, &["j1"], &["j1"]));
    assign(&cm, "j1", K0sRole::Worker, "10.44.0.2", Some(7));

    let err = remove_worker(&cm, ClusterKey::Legacy, "j1", 0, true)
        .await
        .unwrap_err()
        .to_string();

    // A stop, a drain or a delete would each have recorded a reason on the node when it failed
    // against the unreachable agent; the refusal comes first and records nothing.
    assert!(err.contains("belongs to another k0s cluster"), "{err}");
    let node = cm.get_node("j1").unwrap();
    assert!(node.k0s_last_error.is_none(), "{:?}", node.k0s_last_error);
    assert_eq!(node.k0s_role, Some(K0sRole::Worker));
    assert_eq!(node.k0s_cluster_job, Some(7));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn job_cluster_down_is_not_degraded_through_the_loop_functions() {
    let (_dir, cm) = cluster_with_nodes(&["a1"]).await;
    put_job_cluster(
        &cm,
        &job_cluster(1, K0sPhase::Provisioning, &["a1"], &["a1"]),
    );
    set_job_cluster(&cm, &job_cluster(1, K0sPhase::Down, &["a1"], &["a1"]));
    let mut tokens = HashMap::new();
    let before = cm.committed_log_index();

    degrade_stuck_cluster(
        &cm,
        &net(),
        ClusterKey::Job(1),
        &mut tokens,
        &HashSet::new(),
    )
    .await;

    assert_eq!(cm.committed_log_index(), before, "no write may be proposed");
    assert_eq!(cm.k8s_job_cluster(1).unwrap().state.phase, K0sPhase::Down);
    assert!(!may_write_phase(ClusterKey::Job(1), K0sPhase::Down));
    assert!(may_write_phase(ClusterKey::Legacy, K0sPhase::Down));
    assert!(may_write_phase(ClusterKey::Job(1), K0sPhase::Provisioning));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn job_cluster_stop_resets_only_when_the_record_asks() {
    for reset_requested in [false, true] {
        let (_dir, cm) = cluster_with_nodes(&[]).await;
        register_addressed(&cm, "j1");
        let mut record = job_cluster(7, K0sPhase::Down, &["j1"], &["j1"]);
        record.state.reset_requested = reset_requested;
        put_live_job_cluster(&cm, &record);
        assign(&cm, "j1", K0sRole::Controller, "10.44.0.2", Some(7));
        set_job_cluster(&cm, &record);
        let sent = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let record_stop = {
            let sent = sent.clone();
            move |_: String, node: String, reset: bool| -> StopFuture {
                sent.lock().push((node, reset));
                Box::pin(async { Ok(()) })
            }
        };
        let mut stops = StopTracker::default();

        advance_job_teardown_with(
            &cm,
            ClusterKey::Job(7),
            &mut stops,
            0,
            &|node: &str| write_clear_node(&cm, ClusterKey::Job(7), node),
            &record_stop,
        );

        assert_eq!(*sent.lock(), [("j1".to_string(), reset_requested)]);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn job_cluster_control_plane_candidates_are_its_own_controllers() {
    let (_dir, cm) = cluster_with_nodes(&["a1", "a2", "b1", "w1"]).await;
    put_job_cluster(
        &cm,
        &job_cluster(
            1,
            K0sPhase::Ready,
            &["a1", "b1", "w1"],
            &["a1", "a2", "b1", "w1"],
        ),
    );
    put_job_cluster(&cm, &job_cluster(2, K0sPhase::Ready, &["b1"], &["b1"]));
    assign(&cm, "a1", K0sRole::Controller, "10.44.0.2", Some(1));
    assign(&cm, "a2", K0sRole::Worker, "10.44.0.3", Some(1));
    assign(&cm, "b1", K0sRole::Controller, "10.44.0.4", Some(2));
    assign(&cm, "w1", K0sRole::Worker, "10.44.0.5", Some(1));

    let state = cm.k8s_cluster_state(ClusterKey::Job(1)).unwrap();
    let candidates = control_plane_candidates(&cm, ClusterKey::Job(1), &state);

    assert_eq!(candidates, ["a1"], "no other cluster's node, no worker");
}

#[test]
fn start_and_stop_requests_carry_the_cluster_job_id() {
    let start = |key| {
        start_request(
            key,
            "worker".into(),
            Some("token".into()),
            Some("cfg".into()),
            Some("10.44.0.2".into()),
            Some("drop-in".into()),
        )
    };
    let job = start(ClusterKey::Job(7));
    assert_eq!(job.cluster_job_id, 7);
    assert_eq!(job.role, "worker");
    assert_eq!(job.join_token.as_deref(), Some("token"));
    assert_eq!(job.k0s_config.as_deref(), Some("cfg"));
    assert_eq!(job.node_ip.as_deref(), Some("10.44.0.2"));
    assert_eq!(job.kubelet_config.as_deref(), Some("drop-in"));
    assert_eq!(start(ClusterKey::Legacy).cluster_job_id, 0);

    assert_eq!(stop_request(ClusterKey::Job(7), true).cluster_job_id, 7);
    assert!(stop_request(ClusterKey::Job(7), true).reset);
    assert_eq!(stop_request(ClusterKey::Legacy, false).cluster_job_id, 0);
    assert!(!stop_request(ClusterKey::Legacy, false).reset);
}

#[test]
fn job_cluster_requests_carry_the_job_id() {
    let token = join_token_request(ClusterKey::Job(7), "worker");
    assert_eq!((token.cluster_job_id, token.role.as_str()), (7, "worker"));
    assert_eq!(
        join_token_request(ClusterKey::Legacy, "worker").cluster_job_id,
        0
    );

    assert_eq!(
        admin_kubeconfig_request(ClusterKey::Job(7)).cluster_job_id,
        7
    );
    assert_eq!(
        admin_kubeconfig_request(ClusterKey::Legacy).cluster_job_id,
        0
    );

    let scoped = user_kubeconfig_request(ClusterKey::Job(7), "alice", "ns", "sa");
    assert_eq!(scoped.cluster_job_id, 7);
    assert_eq!(
        (
            scoped.user.as_str(),
            scoped.namespace.as_str(),
            scoped.service_account.as_str()
        ),
        ("alice", "ns", "sa")
    );
    assert_eq!(
        user_kubeconfig_request(ClusterKey::Legacy, "alice", "ns", "sa").cluster_job_id,
        0
    );
}

fn reported(state: &str, owner: JobId) -> ComponentStatus {
    ComponentStatus {
        role: "controller".into(),
        state: state.into(),
        cluster_job_id: owner,
        ..Default::default()
    }
}

#[test]
fn a_member_running_another_clusters_component_is_not_counted_as_up() {
    let statuses = HashMap::from([
        ("mine".to_string(), reported("active", 7)),
        ("theirs".to_string(), reported("active", 8)),
        ("nobodys".to_string(), reported("active", 0)),
        ("down".to_string(), reported("inactive", 7)),
    ]);
    let key = ClusterKey::Job(7);

    let active = active_members(&statuses, key);
    assert_eq!(active, HashSet::from(["mine".to_string()]));

    let state = |node: &str| state_for_cluster(Some(&statuses[node]), key);
    assert_eq!(state("mine").as_deref(), Some("active"));
    assert_ne!(state("theirs").as_deref(), Some("active"));
    assert_ne!(state("nobodys").as_deref(), Some("active"));
    assert_eq!(state("down").as_deref(), Some("inactive"));
    assert_eq!(state_for_cluster(None, key), None);

    let members = [JoinMember::new("theirs", Some(K0sRole::Controller), "")];
    assert!(joined_members(&members, &active, None).is_empty());
}

#[test]
fn the_legacy_cluster_ignores_the_reported_job() {
    let statuses = HashMap::from([
        ("a".to_string(), reported("active", 0)),
        ("b".to_string(), reported("active", 8)),
    ]);
    assert_eq!(
        active_members(&statuses, ClusterKey::Legacy),
        HashSet::from(["a".to_string(), "b".to_string()])
    );
    assert_eq!(
        state_for_cluster(Some(&statuses["b"]), ClusterKey::Legacy).as_deref(),
        Some("active")
    );
}

#[tokio::test]
async fn a_job_clusters_agent_call_that_never_answers_is_bounded() {
    let never = || std::future::pending::<anyhow::Result<()>>();
    let err = bound_job_cluster_call(ClusterKey::Job(7), Duration::ZERO, never())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("no answer"), "{err}");

    let quick = async { Ok::<_, anyhow::Error>(3) };
    assert_eq!(
        bound_job_cluster_call(ClusterKey::Legacy, Duration::ZERO, quick)
            .await
            .unwrap(),
        3,
        "the legacy call keeps its own bounds"
    );
}

#[test]
fn a_status_row_does_not_show_another_clusters_component_as_up() {
    let mut node = spur_core::node::Node::new("n1".into(), Default::default());
    node.k0s_role = Some(K0sRole::Controller);
    let theirs = reported("active", 8);

    let job = status_row(node.clone(), ClusterKey::Job(7), Some(&theirs)).unwrap();
    assert_eq!(job.component_state, "inactive");
    let legacy = status_row(node.clone(), ClusterKey::Legacy, Some(&theirs)).unwrap();
    assert_eq!(legacy.component_state, "active");
    let silent = status_row(node.clone(), ClusterKey::Job(7), None).unwrap();
    assert_eq!(silent.component_state, "unknown");
    node.k0s_role = None;
    assert!(status_row(node, ClusterKey::Job(7), Some(&theirs)).is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_the_agent_refuses_as_another_clusters_keeps_the_role() {
    let (_dir, cm) = cluster_with_nodes(&["j1"]).await;
    assign(&cm, "j1", K0sRole::Worker, "10.44.0.2", Some(7));

    let refused = tonic::Status::failed_precondition("node runs the cluster of job 9");
    apply_stop_results(
        &cm,
        ClusterKey::Job(7),
        vec![(
            "j1".to_string(),
            Err(StopError::Failed(format!(
                "stop_cluster_component j1 failed: {refused}"
            ))),
        )],
    );

    wait_for("reason recorded", || {
        cm.get_node("j1")
            .and_then(|n| n.k0s_last_error)
            .is_some_and(|e| e.contains("cluster of job 9"))
    });
    assert!(cm.get_node("j1").unwrap().is_k0s_reserved());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn legacy_control_plane_candidates_exclude_a_node_roled_to_a_job() {
    let (_dir, cm) = cluster_with_nodes(&["a1", "a2"]).await;
    put_job_cluster(&cm, &job_cluster(1, K0sPhase::Ready, &["a1"], &["a1"]));
    assign(&cm, "a1", K0sRole::Controller, "10.44.0.2", Some(1));
    assign(&cm, "a2", K0sRole::Controller, "10.44.0.3", None);
    cm.set_k0s_phase(
        K0sPhase::Ready,
        Some("a1".into()),
        vec!["a1".into(), "a2".into()],
        Vec::new(),
        false,
    )
    .unwrap();
    wait_for("legacy control plane recorded", || {
        cm.k8s_cluster_state(ClusterKey::Legacy)
            .is_some_and(|s| s.control_plane_nodes.len() == 2)
    });

    let state = cm.k8s_cluster_state(ClusterKey::Legacy).unwrap();
    let candidates = control_plane_candidates(&cm, ClusterKey::Legacy, &state);

    assert_eq!(candidates, ["a2"]);
}

mod job_end {
    use super::*;
    use crate::k8s_job_lifecycle::test_support::{running_cluster_job, FakeOps};
    use crate::k8s_job_lifecycle::{tick, LifecycleOps};
    use chrono::Utc;

    async fn lifecycle_tick(cm: &Arc<ClusterManager>) {
        let ops: Arc<dyn LifecycleOps> = FakeOps::new(&[]);
        tick(cm, &ops, Duration::from_secs(600), Utc::now()).await;
    }

    async fn provisioned_job_cluster() -> (TempDir, Arc<ClusterManager>, JobId) {
        let (dir, cm) = cluster_with_nodes(&["j1", "j2"]).await;
        let id = running_cluster_job(&cm, &["j1", "j2"], 1);
        lifecycle_tick(&cm).await;
        wait_for("record created", || cm.k8s_job_cluster(id).is_some());
        provision(&cm, ClusterKey::Job(id));
        wait_roled(&cm, &["j1", "j2"]);
        (dir, cm, id)
    }

    fn wait_down(cm: &ClusterManager, id: JobId) {
        wait_for("record down", || {
            cm.k8s_job_cluster(id)
                .is_some_and(|r| r.state.phase == K0sPhase::Down)
        });
    }

    fn confirm_stop(starts: &mut StartTracker, node: &str) {
        starts.stops.mark_in_flight(node);
        starts.stops.push_outcome(node, Ok(()));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn job_cancel_during_provisioning_tears_down_and_frees_nodes() {
        let (_dir, cm, id) = provisioned_job_cluster().await;
        let key = ClusterKey::Job(id);

        cm.cancel_job_as_system(id).unwrap();
        lifecycle_tick(&cm).await;
        wait_down(&cm, id);

        let mut starts = StartTracker::default();
        confirm_stop(&mut starts, "j1");
        confirm_stop(&mut starts, "j2");
        reconcile_phase(&cm, &net(), &view(&cm, key), &mut starts, false).await;

        wait_for("roles cleared", || cluster_node_names(&cm, key).is_empty());
        wait_for("record removed", || cm.k8s_job_cluster(id).is_none());
        for node in ["j1", "j2"] {
            assert!(!cm.get_node(node).unwrap().is_k0s_reserved());
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cancel_committed_before_the_failure_entry_keeps_its_outcome() {
        let (_dir, cm, id) = provisioned_job_cluster().await;

        cm.cancel_job_as_system(id).unwrap();
        let before = cm.get_job(id).unwrap();
        assert_ne!(before.state, JobState::Running);

        let applied = cm
            .propose_cluster_job_failure(id, "provisioning timed out".into())
            .unwrap();
        assert!(!applied, "the proposer is told the failure did not apply");
        let after = cm.get_job(id).unwrap();
        assert_eq!(after.state, before.state);
        assert_ne!(after.state, JobState::Failed);
        assert_eq!(after.launch_failure_detail, None);
        assert_eq!(after.state_reason(), before.state_reason());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failure_entry_on_a_running_job_records_the_reason_and_applies() {
        let (_dir, cm, id) = provisioned_job_cluster().await;

        assert!(cm
            .propose_cluster_job_failure(id, "provisioning timed out".into())
            .unwrap());
        let job = cm.get_job(id).unwrap();
        assert_eq!(job.state, JobState::Failed);
        assert_eq!(job.state_reason(), "provisioning timed out");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_job_complete_logged_before_the_failure_entry_existed_still_applies() {
        let (_dir, cm, id) = provisioned_job_cluster().await;
        let old = format!(
            r#"{{"JobComplete":{{"job_id":{id},"exit_code":-1,"state":"FAILED","controller_initiated":true}}}}"#
        );
        let op: WalOperation = serde_json::from_str(&old).unwrap();

        let response = cm.apply_operation(&op);
        assert_eq!(response.jobs_finalized.len(), 1);
        let job = cm.get_job(id).unwrap();
        assert_eq!(job.state, JobState::Failed);
        assert_eq!(job.launch_failure_detail, None);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn nodes_stay_reserved_until_roles_cleared() {
        let (_dir, cm, id) = provisioned_job_cluster().await;
        let key = ClusterKey::Job(id);

        cm.fail_cluster_job(id, "the cluster did not come up".into())
            .unwrap();
        lifecycle_tick(&cm).await;
        wait_down(&cm, id);
        for node in ["j1", "j2"] {
            assert!(cm.get_node(node).unwrap().is_k0s_reserved(), "{node}");
        }

        let mut starts = StartTracker::default();
        confirm_stop(&mut starts, "j1");
        starts.stops.mark_in_flight("j2");
        reconcile_phase(&cm, &net(), &view(&cm, key), &mut starts, false).await;

        wait_for("j1 freed", || !cm.get_node("j1").unwrap().is_k0s_reserved());
        assert!(cm.get_node("j2").unwrap().is_k0s_reserved());
        assert!(cm.k8s_job_cluster(id).is_some());
    }
}
