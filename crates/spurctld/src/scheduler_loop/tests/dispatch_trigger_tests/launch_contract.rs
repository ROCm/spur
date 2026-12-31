// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! spurctld's side of the launch contract: every behavior the controller decides, driven through
//! its real handlers, admission and dispatch for each column.

use super::*;
use crate::cluster::{PtyExitOutcome, PtySessionExit, SrunCompleteError, SrunCompletion};
use crate::server::ControllerService;
use spur_core::job::{JobId, JobState};
use spur_core::launch_contract::{BehaviorId, Column, Layer};
use spur_core::partition::PreemptMode;
use spur_core::script_placement::ScriptPlacement;
use spur_proto::proto::slurm_controller_server::SlurmController;
use spur_proto::proto::{
    CreateJobStepRequest, JobKeepaliveRequest, LaunchFailureKind, LaunchJobRequest,
    SubmitJobRequest,
};
use tonic::Request;

/// Root may own a cluster job at start, where the owner's grant is re-read.
const OWNER: &str = "root";

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_controller_meets_the_launch_contract() {
    for column in Column::all() {
        let dispatched = dispatch(column, &["n1"]).await;
        for behavior in BehaviorId::ALL {
            let observed = match behavior {
                BehaviorId::ClientAttached => Some(client_attached(column).await),
                BehaviorId::RequeueAllowed => Some(requeue_accepted(column).await),
                BehaviorId::CancelledOnPrologFailure => Some(prolog_failure_cancels(column).await),
                BehaviorId::NeedsCommand => Some(submit_requires_argv(column).await),
                BehaviorId::RegistersAllocation => Some(dispatched.launches.is_empty()),
                BehaviorId::ClientEndsRun => Some(client_ends_run(column).await),
                BehaviorId::PtyExitEndsRun => Some(pty_exit_ends_run(column).await),
                BehaviorId::EndsCopyByCopy => Some(one_node_exit_ends_only_its_copy(column).await),
                BehaviorId::AcceptsClusterRequest => {
                    Some(cluster_request_accepted(column.kind).await)
                }
                BehaviorId::RunsAgainAfterStart => Some(runs_again_after_start(column).await),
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
                BehaviorId::NeedsNativeNodes
                | BehaviorId::NeedsClusterCapableNodes
                | BehaviorId::HoldsForInteractiveSession => None,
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

/// A leader controller with cluster jobs enabled, and its gRPC service.
struct Controller {
    _dir: TempDir,
    cm: Arc<ClusterManager>,
    svc: ControllerService,
}

async fn controller() -> Controller {
    controller_with(cluster_jobs_config()).await
}

/// What a current spurd advertises, so dispatch takes today's path for every column.
fn current_agent() -> Vec<String> {
    vec![
        spur_core::node::CAP_K8S_JOB_CLUSTER.to_string(),
        spur_core::node::CAP_SCRIPT_PLACEMENT.to_string(),
    ]
}

async fn controller_with(config: SlurmConfig) -> Controller {
    let dir = TempDir::new().unwrap();
    let cm = Arc::new(ClusterManager::new(config, dir.path()).unwrap());
    let svc = crate::server::test_support::test_service_over(&dir, cm.clone()).await;
    Controller { _dir: dir, cm, svc }
}

/// A job of `spec` running on `n1`, started without dispatching it.
fn running_job(cm: &ClusterManager, spec: JobSpec) -> JobId {
    let unreachable = "127.0.0.1:1".parse().unwrap();
    register_node_with_capabilities(cm, "n1", unreachable, current_agent());
    let job_id = submit_and_wait(cm, spec);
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

/// A job of `column`, one task per node, dispatched to native `nodes`, and what they were sent.
struct Dispatched {
    controller: Controller,
    job_id: JobId,
    launches: Vec<LaunchJobRequest>,
    starts: u32,
}

async fn dispatch(column: Column, nodes: &[&str]) -> Dispatched {
    let controller = controller().await;
    let cm = &controller.cm;
    let (addr, launches, starts) = spawn_mock_agent_counting_starts().await;
    for node in nodes {
        register_node_with_capabilities(cm, node, addr, current_agent());
    }
    let num_nodes = nodes.len() as u32;
    let job_id = submit_and_wait(
        cm,
        JobSpec {
            num_nodes,
            num_tasks: num_nodes,
            ..spec(column)
        },
    );
    assert!(
        process_assignment(cm.clone(), assignment(job_id, nodes), false).await,
        "a job of {column:?} starts on {nodes:?}"
    );
    let launches = launches.lock().unwrap().clone();
    Dispatched {
        controller,
        job_id,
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

/// Whether `JobKeepalive` records the job's client and `InactiveLimit` reaps the job once that
/// client goes quiet; the two must agree.
async fn client_attached(column: Column) -> bool {
    let recorded = keepalive_is_recorded(column).await;
    let reaped = reaped_once_quiet(column).await;
    assert_eq!(
        recorded, reaped,
        "{column:?}: JobKeepalive and InactiveLimit disagree"
    );
    recorded
}

async fn keepalive_is_recorded(column: Column) -> bool {
    let Controller { cm, svc, .. } = &controller().await;
    let job_id = running_job(cm, spec(column));
    svc.job_keepalive(Request::new(JobKeepaliveRequest {
        job_id,
        user: OWNER.into(),
    }))
    .await
    .expect("the owner's keepalive is accepted");
    cm.keepalive_last_seen(job_id).is_some()
}

async fn reaped_once_quiet(column: Column) -> bool {
    let Controller { cm, .. } = &controller().await;
    let job_id = running_job(
        cm,
        JobSpec {
            client_keepalive: true,
            ..spec(column)
        },
    );
    let seen = Utc::now();
    assert!(
        inactive_jobs_to_reap(cm, seen, 60).is_empty(),
        "the first look only starts the job's quiet window"
    );
    let quiet = seen + chrono::Duration::seconds(61);
    inactive_jobs_to_reap(cm, quiet, 60)
        .iter()
        .any(|job| job.job_id == job_id)
}

/// Whether `SubmitJob` refuses the job without argv. Auth is off so a cluster column, which needs
/// a verified Operator, reaches the argv check.
async fn submit_requires_argv(column: Column) -> bool {
    let mut config = cluster_jobs_config();
    config.auth.mode = spur_core::config::AuthMode::Disabled;
    let Controller { svc, .. } = &controller_with(config).await;
    let mut spec = column.reference_proto_spec();
    spec.user = OWNER.into();
    spec.argv.clear();
    match svc
        .submit_job(Request::new(SubmitJobRequest { spec: Some(spec) }))
        .await
    {
        Ok(_) => false,
        Err(status) => {
            assert_eq!(
                status.message(),
                "job script or argv is required",
                "{column:?}"
            );
            true
        }
    }
}

/// Whether `RequeueJob` sends the running job back to the queue. An allocation is refused for its
/// kind; a cluster job right after, by the rule `RunsAgainAfterStart` covers.
async fn requeue_accepted(column: Column) -> bool {
    let Controller { cm, .. } = &controller().await;
    let job_id = running_job(cm, spec(column));
    let Err(error) = cm.requeue_job_by_user(job_id, OWNER, false, false) else {
        return true;
    };
    let error = error.to_string();
    assert!(
        error.contains("is interactive and cannot be requeued")
            || (column.cluster && error.contains("Kubernetes cluster jobs cannot be requeued")),
        "{column:?}: {error}"
    );
    false
}

/// Whether a failed prolog cancels the job; a failing `PrologSlurmctld` and a node's failing
/// prolog must agree.
async fn prolog_failure_cancels(column: Column) -> bool {
    let by_controller_hook = prolog_slurmctld_failure_cancels(column).await;
    let by_node = node_prolog_failure_cancels(column).await;
    assert_eq!(
        by_controller_hook, by_node,
        "{column:?}: PrologSlurmctld and the node prolog disagree"
    );
    by_node
}

async fn prolog_slurmctld_failure_cancels(column: Column) -> bool {
    let script = make_script("exit 1");
    let mut config = cluster_jobs_config();
    config.hooks.prolog_slurmctld = Some(script.to_string_lossy().into_owned());
    let Controller { cm, .. } = &controller_with(config).await;
    let (addr, _) = spawn_mock_agent().await;
    register_node_with_capabilities(cm, "n1", addr, current_agent());
    let job_id = submit_and_wait(cm, spec(column));
    assert!(!process_assignment(cm.clone(), assignment(job_id, &["n1"]), false).await);
    cm.get_job(job_id).unwrap().state == JobState::Cancelled
}

async fn node_prolog_failure_cancels(column: Column) -> bool {
    let Controller { cm, .. } = &controller().await;
    let (addr, _) = spawn_mock_agent_rejecting(Some(LaunchFailureKind::LaunchFailureProlog)).await;
    register_node_with_capabilities(cm, "n1", addr, current_agent());
    let job_id = submit_and_wait(cm, spec(column));
    assert!(!process_assignment(cm.clone(), assignment(job_id, &["n1"]), false).await);
    cm.get_job(job_id).unwrap().state == JobState::Cancelled
}

/// Whether the client's `CompleteJob` ends the run it was dispatched.
async fn client_ends_run(column: Column) -> bool {
    let run = dispatch(column, &["n1"]).await;
    match run
        .controller
        .cm
        .finish_srun_job_for(run.job_id, 0, OWNER, false)
    {
        Ok(SrunCompletion::Finished(_)) => true,
        Err(SrunCompleteError::NotSrunJob(_) | SrunCompleteError::NotStepDispatch(_)) => false,
        other => panic!("{column:?}: {other:?}"),
    }
}

/// Whether the node's report that a pty shell exited ends the run, for the shell step `srun --pty`
/// creates for the job's own session.
async fn pty_exit_ends_run(column: Column) -> bool {
    let run = dispatch(column, &["n1"]).await;
    let Controller { cm, svc, .. } = &run.controller;
    let step_id = svc
        .create_job_step(Request::new(CreateJobStepRequest {
            job_id: run.job_id,
            command: vec!["bash".into()],
            num_tasks: 1,
            cpus_per_task: 1,
            overlap: true,
            pty: true,
            job_shell: true,
            user: OWNER.into(),
            ..Default::default()
        }))
        .await
        .expect("the owner's shell step is created")
        .into_inner()
        .step_id;
    let outcome = cm
        .finish_standalone_pty(PtySessionExit {
            job_id: run.job_id,
            run_attempt: cm.get_job(run.job_id).unwrap().run_attempt,
            step_id,
            node: "n1",
            exit_code: 0,
            signal: 0,
        })
        .expect("the report's writes commit");
    matches!(outcome, PtyExitOutcome::JobFinished(_))
}

/// Whether one of two nodes reporting a clean exit leaves the run going on the other.
async fn one_node_exit_ends_only_its_copy(column: Column) -> bool {
    let run = dispatch(column, &["n1", "n2"]).await;
    let cm = &run.controller.cm;
    let run_attempt = cm.get_job(run.job_id).unwrap().run_attempt;
    cm.node_complete(run.job_id, "n1", 0, 0, run_attempt)
        .expect("n1's report is recorded");
    cm.get_job(run.job_id).unwrap().state == JobState::Running
}

async fn cluster_request_accepted(kind: LaunchKind) -> bool {
    let Controller { cm, .. } = &controller().await;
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

/// Whether a started run may go back to the queue; a failed launch's requeue and a requeue-mode
/// preemption must agree.
async fn runs_again_after_start(column: Column) -> bool {
    let after_failed_launch = failed_launch_requeues(column).await;
    let after_preemption = crate::cluster::preemption_mode_for(&spec(column), PreemptMode::Requeue)
        == PreemptMode::Requeue;
    assert_eq!(
        after_failed_launch, after_preemption,
        "{column:?}: a failed launch's requeue and a requeue-mode preemption disagree"
    );
    after_failed_launch
}

async fn failed_launch_requeues(column: Column) -> bool {
    let Controller { cm, .. } = &controller().await;
    let job_id = running_job(cm, spec(column));
    cm.requeue_after_launch_failure(job_id, false).unwrap();
    cm.get_job(job_id).unwrap().state == JobState::Pending
}

async fn suspend_accepted(column: Column) -> bool {
    let Controller { cm, .. } = &controller().await;
    let job_id = running_job(cm, spec(column));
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
    let Controller { cm, .. } = &controller().await;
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
