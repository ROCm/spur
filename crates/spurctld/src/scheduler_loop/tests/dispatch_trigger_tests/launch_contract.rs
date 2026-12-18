// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! spurctld's side of the launch contract: every behavior the controller decides, driven through
//! its real handlers, admission and dispatch for each column.

use super::*;
use spur_core::job::{JobId, JobState};
use spur_core::launch_contract::{BehaviorId, Column, Layer};
use spur_core::partition::PreemptMode;
use spur_proto::proto::slurm_controller_server::SlurmController;
use spur_proto::proto::{JobKeepaliveRequest, LaunchJobRequest, SubmitJobRequest};
use tonic::Request;

/// Root may own a cluster job at start, where the owner's grant is re-read.
const OWNER: &str = "root";

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_controller_meets_the_launch_contract() {
    for column in Column::all() {
        let dispatched = dispatch(column).await;
        for behavior in BehaviorId::ALL {
            let observed = match behavior {
                BehaviorId::ClientAttached => Some(keepalive_is_recorded(column).await),
                BehaviorId::RequeueAllowed => Some(requeue_passes_the_kind_check(column).await),
                BehaviorId::CancelledOnPrologFailure => Some(prolog_failure_cancels(column).await),
                BehaviorId::NeedsCommand => Some(submit_requires_argv(column).await),
                BehaviorId::RegistersAllocation => Some(dispatched.launches.is_empty()),
                BehaviorId::AcceptsClusterRequest => {
                    Some(cluster_request_accepted(column.kind).await)
                }
                BehaviorId::RunsAgainAfterStart => Some(failed_launch_requeues(column).await),
                BehaviorId::Suspendable => Some(suspend_accepted(column).await),
                BehaviorId::PreemptionSuspends => Some(
                    crate::cluster::preemption_mode_for(&spec(column), PreemptMode::Suspend)
                        == PreemptMode::Suspend,
                ),
                BehaviorId::StartReleasedAtDispatch => Some(dispatched.starts > 0),
                BehaviorId::ClusterEnvironment => {
                    Some(dispatched.launches.iter().any(carries_cluster_env))
                }
                BehaviorId::ClusterStartGate => Some(
                    dispatched
                        .launches
                        .iter()
                        .any(|launch| launch.start_gate_timeout_secs > 0),
                ),
                BehaviorId::BatchHostByDefault => Some(placed_on_batch_host_by_default(column)),
                BehaviorId::OneTaskPerNode => Some(fewer_tasks_than_nodes_refused(column).await),
                BehaviorId::NeedsNativeNodes | BehaviorId::HoldsForInteractiveSession => None,
            };
            assert_eq!(
                observed.is_some(),
                behavior.owner() == Layer::Controller,
                "{behavior:?} is checked here exactly when the controller owns it"
            );
            if let Some(observed) = observed {
                let expected = behavior.expected(column);
                assert_eq!(
                    observed, expected.value,
                    "{behavior:?} for {column:?}: {}",
                    expected.reason
                );
            }
        }
    }
}

fn spec(column: Column) -> JobSpec {
    JobSpec {
        user: OWNER.into(),
        ..column.reference_spec()
    }
}

async fn controller(dir: &TempDir) -> Arc<ClusterManager> {
    test_cluster_with_config(dir, cluster_jobs_config()).await
}

/// A job of `column` running on `n1`, started without dispatching it.
fn running_job(cm: &ClusterManager, column: Column) -> JobId {
    let unreachable = "127.0.0.1:1".parse().unwrap();
    register_node_with_capabilities(cm, "n1", unreachable, cluster_capable());
    let job_id = submit_and_wait(cm, spec(column));
    let alloc = ResourceAllocations::with_scalar(1, 0);
    cm.start_job(
        job_id,
        vec!["n1".into()],
        alloc.clone(),
        [("n1".to_string(), alloc)].into(),
    )
    .expect("start the job");
    job_id
}

struct Dispatched {
    launches: Vec<LaunchJobRequest>,
    starts: u32,
}

/// What dispatching a job of `column` to one native node sent that node.
async fn dispatch(column: Column) -> Dispatched {
    let dir = TempDir::new().unwrap();
    let cm = controller(&dir).await;
    let (addr, launches, starts) = spawn_mock_agent_counting_starts().await;
    register_node_with_capabilities(&cm, "n1", addr, cluster_capable());
    let job_id = submit_and_wait(&cm, spec(column));
    assert!(
        process_assignment(cm.clone(), assignment(job_id, &["n1"]), false).await,
        "a job of {column:?} starts"
    );
    let launches = launches.lock().unwrap().clone();
    Dispatched {
        launches,
        starts: starts.load(Ordering::SeqCst),
    }
}

fn carries_cluster_env(launch: &LaunchJobRequest) -> bool {
    launch
        .spec
        .as_ref()
        .is_some_and(|spec| spec.environment.contains_key("SPUR_K8S_NAME"))
}

async fn keepalive_is_recorded(column: Column) -> bool {
    let dir = TempDir::new().unwrap();
    let cm = Arc::new(ClusterManager::new(cluster_jobs_config(), dir.path()).unwrap());
    let svc = crate::server::test_support::test_service_over(&dir, cm.clone()).await;
    let job_id = running_job(&cm, column);
    svc.job_keepalive(Request::new(JobKeepaliveRequest {
        job_id,
        user: OWNER.into(),
    }))
    .await
    .expect("the owner's keepalive is accepted");
    cm.keepalive_last_seen(job_id).is_some()
}

async fn submit_requires_argv(column: Column) -> bool {
    let dir = TempDir::new().unwrap();
    let cm = Arc::new(ClusterManager::new(cluster_jobs_config(), dir.path()).unwrap());
    let svc = crate::server::test_support::test_service_over(&dir, cm).await;
    let mut spec = column.reference_proto_spec();
    spec.user = OWNER.into();
    spec.argv.clear();
    match svc
        .submit_job(Request::new(SubmitJobRequest { spec: Some(spec) }))
        .await
    {
        Ok(_) => false,
        Err(status) => status.message() == "job script or argv is required",
    }
}

/// Whether `RequeueJob` gets past the kind check. A cluster job is refused right after it, by the
/// rule `RunsAgainAfterStart` covers.
async fn requeue_passes_the_kind_check(column: Column) -> bool {
    let dir = TempDir::new().unwrap();
    let cm = controller(&dir).await;
    let job_id = running_job(&cm, column);
    match cm.requeue_job_by_user(job_id, OWNER, false, false) {
        Ok(_) => true,
        Err(error) => !error
            .to_string()
            .contains("is interactive and cannot be requeued"),
    }
}

async fn prolog_failure_cancels(column: Column) -> bool {
    let script = make_script("exit 1");
    let dir = TempDir::new().unwrap();
    let mut config = cluster_jobs_config();
    config.hooks.prolog_slurmctld = Some(script.to_string_lossy().into_owned());
    let cm = test_cluster_with_config(&dir, config).await;
    let (addr, _) = spawn_mock_agent().await;
    register_node_with_capabilities(&cm, "n1", addr, cluster_capable());
    let job_id = submit_and_wait(&cm, spec(column));
    assert!(!process_assignment(cm.clone(), assignment(job_id, &["n1"]), false).await);
    cm.get_job(job_id).unwrap().state == JobState::Cancelled
}

async fn cluster_request_accepted(kind: LaunchKind) -> bool {
    let dir = TempDir::new().unwrap();
    let cm = controller(&dir).await;
    match cm.submit_job(spec(Column {
        kind,
        cluster: true,
    })) {
        Ok(_) => true,
        Err(error) => {
            assert_eq!(
                error.to_string(),
                crate::k8s_submit::K8sSubmitDenied::Srun.message(),
                "{kind:?}"
            );
            false
        }
    }
}

async fn failed_launch_requeues(column: Column) -> bool {
    let dir = TempDir::new().unwrap();
    let cm = controller(&dir).await;
    let job_id = running_job(&cm, column);
    cm.requeue_after_launch_failure(job_id, false).unwrap();
    cm.get_job(job_id).unwrap().state == JobState::Pending
}

async fn suspend_accepted(column: Column) -> bool {
    let dir = TempDir::new().unwrap();
    let cm = controller(&dir).await;
    let job_id = running_job(&cm, column);
    let actor = spur_core::end_reason::Actor {
        user: OWNER.into(),
        uid: None,
    };
    match cm.suspend_job_by(job_id, actor, true) {
        Ok(()) => true,
        Err(error) => {
            assert!(
                error.to_string().contains("cannot be suspended"),
                "{column:?}: {error}"
            );
            false
        }
    }
}

fn placed_on_batch_host_by_default(column: Column) -> bool {
    let node = Node::new(
        "n1".into(),
        ResourceSet {
            cpus: 4,
            memory_mb: 8000,
            ..Default::default()
        },
    );
    let placement = crate::script_placement::resolve_run_placement(
        &spec(column),
        &[node],
        ScriptPlacement::Auto,
    )
    .expect("one native node takes a job of every column");
    placement == ResolvedPlacement::BatchHost
}

async fn fewer_tasks_than_nodes_refused(column: Column) -> bool {
    let dir = TempDir::new().unwrap();
    let cm = controller(&dir).await;
    match cm.submit_job(JobSpec {
        num_nodes: 2,
        ..spec(column)
    }) {
        Ok(_) => false,
        Err(error) => {
            assert!(
                error.to_string().contains("one task per node"),
                "{column:?}: {error}"
            );
            true
        }
    }
}
