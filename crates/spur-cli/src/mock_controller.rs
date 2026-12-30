// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! In-process `SlurmController` mock for exercising CLI code paths that hold a
//! live [`SlurmControllerClient`].
//!
//! Follows the same shape as the `MockAgent` harness in `spurctld`: bind an
//! ephemeral localhost port, serve a hand-written service on it, and hand the
//! caller back the address plus a shared record of what the server observed.
//! Only a handful of RPCs are implemented (`CreateJobStep`, `RunStep`,
//! `GetNode`, `GetNodes`, `UpdateNode`, `DrainNode`, `DeregisterNode`,
//! `JobKeepalive`, `ValidateBlockFile`, `RequeueJob`, `ClusterAddNodes`,
//! `ClusterRemoveNodes`); every other RPC reports `unimplemented` so an
//! unexpected call fails loudly instead of silently returning a default.

use std::collections::{HashMap, HashSet, VecDeque};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use spur_proto::proto::slurm_controller_client::SlurmControllerClient;
use spur_proto::proto::{self, slurm_controller_server};
use tonic::transport::Endpoint;

/// Step id the mock hands back from `CreateJobStep`. Distinctive so tests can
/// prove it is threaded into the follow-up `RunStep` rather than defaulted.
pub(crate) const MOCK_STEP_ID: u32 = 4242;

/// Exit code the mock reports from `RunStep`.
pub(crate) const MOCK_EXIT_CODE: i32 = 7;

/// What the mock controller actually received, shared with the test body.
#[derive(Clone, Default)]
pub(crate) struct StepCapture {
    get_job_calls: Arc<AtomicU32>,
    /// When set, `get_job` returns `JobInfo { user: ... }` or the configured error.
    get_job_response: Arc<Mutex<Option<Result<String, tonic::Code>>>>,
    /// Answers to successive `get_job` calls; the last one repeats.
    get_job_script: Arc<Mutex<Vec<Result<proto::JobInfo, tonic::Code>>>>,
    /// Number of `CreateJobStep` calls the mock received.
    create_step_calls: Arc<AtomicU32>,
    /// Capabilities the mock's `Ping` answers with; empty by default (an
    /// old-controller stand-in), so a test opts in to a capability.
    ping_capabilities: Arc<Mutex<Vec<String>>>,
    create_step_num_tasks: Arc<AtomicU32>,
    create_step_cpus_per_task: Arc<AtomicU32>,
    create_step_num_nodes: Arc<AtomicU32>,
    create_step_nodelist: Arc<Mutex<String>>,
    create_step_node: Arc<Mutex<String>>,
    create_step_command: Arc<Mutex<Vec<String>>>,
    create_step_job_shell: Arc<AtomicBool>,
    create_step_error: Arc<Mutex<Option<tonic::Code>>>,
    complete_step_calls: Arc<Mutex<Vec<(u32, i32)>>>,
    cancelled_step_calls: Arc<Mutex<Vec<u32>>>,
    run_step_step_ids: Arc<Mutex<Vec<u32>>>,
    run_step_wait_if_busy: Arc<Mutex<Vec<bool>>>,
    run_step_calls: Arc<AtomicU32>,
    /// Statuses the next `RunStep` calls fail with, in order, before succeeding.
    run_step_errors: Arc<Mutex<VecDeque<tonic::Status>>>,
    run_step_response: Arc<Mutex<Option<proto::RunStepResponse>>>,
    get_node_response: Arc<Mutex<Option<proto::NodeInfo>>>,
    get_node_names: Arc<Mutex<Vec<String>>>,
    get_node_requests: Arc<Mutex<Vec<String>>>,
    update_node_names: Arc<Mutex<Vec<String>>>,
    drain_node_names: Arc<Mutex<Vec<String>>>,
    deregister_node_calls: Arc<Mutex<Vec<(String, bool)>>>,
    deregister_node_reasons: Arc<Mutex<Vec<String>>>,
    deregister_node_errors: Arc<Mutex<HashMap<String, tonic::Code>>>,
    delete_partition_names: Arc<Mutex<Vec<String>>>,
    /// Node names that `update_node` should reject with `NotFound`.
    update_node_fail_names: Arc<Mutex<HashSet<String>>>,
    submit_job_id: Arc<AtomicU32>,
    /// Number of `SubmitJob` calls the mock received, so a test can assert a
    /// client-side refusal never reached the controller.
    submit_job_calls: Arc<AtomicU32>,
    /// Whether `SubmitJob` never gets an answer.
    submit_job_gate: Arc<Mutex<Option<Arc<tokio::sync::Notify>>>>,
    /// The `JobSpec` of every `SubmitJob` the mock received.
    submitted_specs: Arc<Mutex<Vec<proto::JobSpec>>>,
    /// When set, `ping` fails with this code instead of answering capabilities.
    ping_error: Arc<Mutex<Option<tonic::Code>>>,
    cancel_job_requests: Arc<Mutex<Vec<proto::CancelJobRequest>>>,
    /// `(job_id, cluster_name)` of every `ClusterStatus` the mock received.
    cluster_status_requests: Arc<Mutex<Vec<(u32, String)>>>,
    /// `k8s_only` of every `GetJobs` the mock received.
    get_jobs_k8s_only: Arc<Mutex<Vec<bool>>>,
    /// `(job_id, cluster_name)` of every `ClusterKubeconfig` the mock received.
    cluster_kubeconfig_requests: Arc<Mutex<Vec<(u32, String)>>>,
    /// `(job_id, exit_code, user)` for every `CompleteJob` the mock received.
    complete_job_calls: Arc<Mutex<Vec<(u32, i32, String)>>>,
    complete_job_error: Arc<Mutex<Option<tonic::Code>>>,
    /// How many more requests to end a job are refused, for their connection.
    end_job_refusals: Arc<AtomicU32>,
    /// `node_addr` handed back from `CreateJobStep`, so a test can point an
    /// interactive step at a mock agent instead of an empty address.
    create_step_node_addr: Arc<Mutex<String>>,
    /// Peer of every `JobKeepalive`, so a test can tell a retry on the same
    /// connection from one on a rebuilt client.
    keepalive_peers: Arc<Mutex<Vec<Option<SocketAddr>>>>,
    /// `JobKeepalive` calls still to reject as unauthenticated.
    keepalive_failures: Arc<AtomicU32>,
    block_validation_content: Arc<Mutex<Vec<String>>>,
    /// Gate the next `RunStep` call awaits mid-flight, so a test can observe
    /// client state while the RPC is in progress rather than only around it.
    run_step_gate: Arc<Mutex<Option<RunStepGate>>>,
    /// Gate the next `CompleteJobStep` call awaits mid-flight, so a test can
    /// observe caller-side state while that RPC is in progress.
    complete_step_gate: Arc<Mutex<Option<CompleteStepGate>>>,
    /// `authorization` header of each call to an RPC that demands a credential.
    authorizations: Arc<Mutex<Vec<String>>>,
}

/// Lets a test pause the next `RunStep` call that would otherwise succeed
/// (a queued error still returns immediately), to observe caller-side state
/// while that RPC is in flight.
#[derive(Clone)]
pub(crate) struct RunStepGate {
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

impl RunStepGate {
    /// Resolves once the gated `RunStep` call has started.
    pub(crate) async fn wait_entered(&self) {
        self.entered.notified().await;
    }

    /// Lets the gated `RunStep` call return its response.
    pub(crate) fn release(&self) {
        self.release.notify_one();
    }
}

/// Lets a test pause the next `CompleteJobStep` call mid-flight, to observe
/// caller-side state (e.g. `waiting_step`) while that RPC is in progress.
#[derive(Clone)]
pub(crate) struct CompleteStepGate {
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

impl CompleteStepGate {
    /// Resolves once the gated `CompleteJobStep` call has started.
    pub(crate) async fn wait_entered(&self) {
        self.entered.notified().await;
    }

    /// Lets the gated `CompleteJobStep` call return.
    pub(crate) fn release(&self) {
        self.release.notify_one();
    }
}

impl StepCapture {
    /// Blocks the next non-error `RunStep` response until the test calls
    /// [`RunStepGate::release`].
    pub(crate) fn gate_next_run_step(&self) -> RunStepGate {
        let gate = RunStepGate {
            entered: Arc::new(tokio::sync::Notify::new()),
            release: Arc::new(tokio::sync::Notify::new()),
        };
        *self.run_step_gate.lock().unwrap() = Some(gate.clone());
        gate
    }

    /// Blocks the next `CompleteJobStep` call until the test calls
    /// [`CompleteStepGate::release`].
    pub(crate) fn gate_next_complete_job_step(&self) -> CompleteStepGate {
        let gate = CompleteStepGate {
            entered: Arc::new(tokio::sync::Notify::new()),
            release: Arc::new(tokio::sync::Notify::new()),
        };
        *self.complete_step_gate.lock().unwrap() = Some(gate.clone());
        gate
    }

    pub(crate) fn block_validation_content(&self) -> Vec<String> {
        self.block_validation_content.lock().unwrap().clone()
    }

    pub(crate) fn get_job_calls(&self) -> u32 {
        self.get_job_calls.load(Ordering::SeqCst)
    }

    /// Reject the next `count` keepalives, as a controller that no longer
    /// accepts the client's credential would.
    pub(crate) fn fail_next_keepalives(&self, count: u32) {
        self.keepalive_failures.store(count, Ordering::SeqCst);
    }

    pub(crate) fn keepalive_peers(&self) -> Vec<Option<SocketAddr>> {
        self.keepalive_peers.lock().unwrap().clone()
    }

    pub(crate) fn set_get_job_user(&self, user: impl Into<String>) {
        *self.get_job_response.lock().unwrap() = Some(Ok(user.into()));
    }

    pub(crate) fn set_get_job_error(&self, code: tonic::Code) {
        *self.get_job_response.lock().unwrap() = Some(Err(code));
    }

    /// Number of `CreateJobStep` calls received, so a test can assert a
    /// client-side rejection never reached the controller.
    pub(crate) fn create_step_calls(&self) -> u32 {
        self.create_step_calls.load(Ordering::SeqCst)
    }

    /// Capabilities the mock's `Ping` response carries from now on.
    pub(crate) fn set_ping_capabilities(&self, capabilities: Vec<String>) {
        *self.ping_capabilities.lock().unwrap() = capabilities;
    }

    /// Task count carried by the most recent `CreateJobStep`.
    pub(crate) fn create_step_num_tasks(&self) -> u32 {
        self.create_step_num_tasks.load(Ordering::SeqCst)
    }

    /// `cpus_per_task` carried by the most recent `CreateJobStep`.
    pub(crate) fn create_step_cpus_per_task(&self) -> u32 {
        self.create_step_cpus_per_task.load(Ordering::SeqCst)
    }

    pub(crate) fn create_step_num_nodes(&self) -> u32 {
        self.create_step_num_nodes.load(Ordering::SeqCst)
    }

    pub(crate) fn create_step_nodelist(&self) -> String {
        self.create_step_nodelist.lock().unwrap().clone()
    }

    /// Legacy single-node target of the most recent `CreateJobStep`.
    pub(crate) fn create_step_node(&self) -> String {
        self.create_step_node.lock().unwrap().clone()
    }

    pub(crate) fn create_step_command(&self) -> Vec<String> {
        self.create_step_command.lock().unwrap().clone()
    }

    pub(crate) fn create_step_job_shell(&self) -> bool {
        self.create_step_job_shell.load(Ordering::SeqCst)
    }

    /// Make `create_job_step` fail, so tests can drive the pre-step failure path.
    pub(crate) fn set_create_step_error(&self, code: tonic::Code) {
        *self.create_step_error.lock().unwrap() = Some(code);
    }

    /// `(step_id, exit_code)` pairs from `CompleteJobStep`, in call order.
    pub(crate) fn complete_step_calls(&self) -> Vec<(u32, i32)> {
        self.complete_step_calls.lock().unwrap().clone()
    }

    /// Step ids of `CompleteJobStep` calls that closed the step as cancelled.
    pub(crate) fn cancelled_step_calls(&self) -> Vec<u32> {
        self.cancelled_step_calls.lock().unwrap().clone()
    }

    /// Step id carried by the most recent `RunStep`.
    pub(crate) fn run_step_step_id(&self) -> u32 {
        self.run_step_step_ids().last().copied().unwrap_or(0)
    }

    /// Step id of every `RunStep`, in call order.
    pub(crate) fn run_step_step_ids(&self) -> Vec<u32> {
        self.run_step_step_ids.lock().unwrap().clone()
    }

    /// `wait_if_busy` carried by the most recent `RunStep`.
    pub(crate) fn run_step_wait_if_busy(&self) -> bool {
        self.run_step_wait_if_busy
            .lock()
            .unwrap()
            .last()
            .copied()
            .unwrap_or(false)
    }

    pub(crate) fn push_run_step_error(&self, code: tonic::Code, message: &str) {
        self.run_step_errors
            .lock()
            .unwrap()
            .push_back(tonic::Status::new(code, message));
    }

    /// Pushes a `RunStep` refusal marked busy, as the controller does when a
    /// typed step's share is held.
    pub(crate) fn push_run_step_busy(&self, message: &str) {
        self.run_step_errors
            .lock()
            .unwrap()
            .push_back(spur_proto::step_share_busy(message));
    }

    /// Number of `RunStep` calls, so tests can assert dispatch stopped early.
    pub(crate) fn run_step_calls(&self) -> u32 {
        self.run_step_calls.load(Ordering::SeqCst)
    }

    pub(crate) fn set_run_step_response(&self, response: proto::RunStepResponse) {
        *self.run_step_response.lock().unwrap() = Some(response);
    }

    pub(crate) fn set_get_node_response(&self, node: proto::NodeInfo) {
        *self.get_node_response.lock().unwrap() = Some(node);
    }

    pub(crate) fn set_get_node_names(&self, names: Vec<String>) {
        *self.get_node_names.lock().unwrap() = names;
    }

    /// Node names asked for by `GetNode`, in call order.
    pub(crate) fn get_node_requests(&self) -> Vec<String> {
        self.get_node_requests.lock().unwrap().clone()
    }

    pub(crate) fn update_node_names(&self) -> Vec<String> {
        self.update_node_names.lock().unwrap().clone()
    }

    pub(crate) fn drain_node_names(&self) -> Vec<String> {
        self.drain_node_names.lock().unwrap().clone()
    }

    pub(crate) fn deregister_node_calls(&self) -> Vec<(String, bool)> {
        self.deregister_node_calls.lock().unwrap().clone()
    }

    pub(crate) fn deregister_node_reasons(&self) -> Vec<String> {
        self.deregister_node_reasons.lock().unwrap().clone()
    }

    pub(crate) fn set_deregister_node_error(&self, name: &str, code: tonic::Code) {
        self.deregister_node_errors
            .lock()
            .unwrap()
            .insert(name.to_string(), code);
    }

    pub(crate) fn delete_partition_names(&self) -> Vec<String> {
        self.delete_partition_names.lock().unwrap().clone()
    }

    pub(crate) fn set_update_node_fail_names(&self, names: HashSet<String>) {
        *self.update_node_fail_names.lock().unwrap() = names;
    }

    pub(crate) fn set_submit_job_id(&self, id: u32) {
        self.submit_job_id.store(id, Ordering::SeqCst);
    }

    /// Number of `SubmitJob` calls received, so a test can assert a
    /// client-side rejection never reached the controller.
    pub(crate) fn submit_job_calls(&self) -> u32 {
        self.submit_job_calls.load(Ordering::SeqCst)
    }

    pub(crate) fn hang_submit_job(&self) -> Arc<tokio::sync::Notify> {
        let gate = Arc::new(tokio::sync::Notify::new());
        *self.submit_job_gate.lock().unwrap() = Some(gate.clone());
        gate
    }

    pub(crate) fn submitted_specs(&self) -> Vec<proto::JobSpec> {
        self.submitted_specs.lock().unwrap().clone()
    }

    /// Make `ping` fail, as an unreachable or overloaded controller would.
    pub(crate) fn set_ping_error(&self, code: tonic::Code) {
        *self.ping_error.lock().unwrap() = Some(code);
    }

    pub(crate) fn set_get_job_sequence(&self, seq: Vec<proto::JobInfo>) {
        self.set_get_job_script(seq.into_iter().map(Ok).collect());
    }

    pub(crate) fn set_get_job_script(&self, script: Vec<Result<proto::JobInfo, tonic::Code>>) {
        *self.get_job_script.lock().unwrap() = script;
    }

    pub(crate) fn cluster_status_requests(&self) -> Vec<(u32, String)> {
        self.cluster_status_requests.lock().unwrap().clone()
    }

    pub(crate) fn get_jobs_k8s_only(&self) -> Vec<bool> {
        self.get_jobs_k8s_only.lock().unwrap().clone()
    }

    pub(crate) fn cluster_kubeconfig_requests(&self) -> Vec<(u32, String)> {
        self.cluster_kubeconfig_requests.lock().unwrap().clone()
    }

    pub(crate) fn cancel_job_calls(&self) -> u32 {
        self.cancel_job_requests().len() as u32
    }

    /// Every `CancelJob` the mock received, in call order.
    pub(crate) fn cancel_job_requests(&self) -> Vec<proto::CancelJobRequest> {
        self.cancel_job_requests.lock().unwrap().clone()
    }

    /// Every `CompleteJob` the mock received, in call order.
    pub(crate) fn complete_job_calls(&self) -> Vec<(u32, i32, String)> {
        self.complete_job_calls.lock().unwrap().clone()
    }

    /// Refuse the next `count` requests to cancel or complete a job, as during a restart.
    pub(crate) fn refuse_next_ends_of_job(&self, count: u32) {
        self.end_job_refusals.store(count, Ordering::SeqCst);
    }

    fn connection_for_end_of_job(&self) -> Result<(), tonic::Status> {
        let one_less = |left: u32| left.checked_sub(1);
        let order = Ordering::SeqCst;
        match self.end_job_refusals.fetch_update(order, order, one_less) {
            Ok(_) => Err(tonic::Status::unauthenticated("stale credential")),
            Err(_) => Ok(()),
        }
    }

    /// Whether the last scripted answer of `get_job` is a job that has ended.
    fn job_has_ended(&self) -> bool {
        let script = self.get_job_script.lock().unwrap();
        let last = script.last().and_then(|answer| answer.as_ref().ok());
        let state = last.and_then(|job| proto::JobState::try_from(job.state).ok());
        state.is_some_and(|state| spur_core::job::JobState::from_proto(state).is_terminal())
    }

    /// Make `complete_job` fail, so a test can drive the cancel-on-failure fallback.
    pub(crate) fn set_complete_job_error(&self, code: tonic::Code) {
        *self.complete_job_error.lock().unwrap() = Some(code);
    }

    pub(crate) fn set_create_step_node_addr(&self, addr: impl Into<String>) {
        *self.create_step_node_addr.lock().unwrap() = addr.into();
    }

    pub(crate) fn authorizations(&self) -> Vec<String> {
        self.authorizations.lock().unwrap().clone()
    }
}

struct MockController {
    capture: StepCapture,
}

impl MockController {
    /// Reject a call without credentials, as a `mode = "required"` controller does.
    fn require_credential<T>(&self, request: &tonic::Request<T>) -> Result<(), tonic::Status> {
        let value = request
            .metadata()
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| tonic::Status::unauthenticated("authentication required"))?;
        self.capture
            .authorizations
            .lock()
            .unwrap()
            .push(value.to_string());
        Ok(())
    }
}

/// Emit the whole `impl` block, including the `#[tonic::async_trait]`
/// attribute. The attribute has to be applied by the macro rather than written
/// above the invocation: `async_trait` rewrites `async fn` signatures, and it
/// only sees method bodies that already exist when it runs.
macro_rules! mock_controller_impl {
    (
        implemented { $($implemented:tt)* }
        unimplemented { $($method:ident($req:ty) -> $resp:ty;)* }
    ) => {
        #[tonic::async_trait]
        impl slurm_controller_server::SlurmController for MockController {
            $($implemented)*
            $(
                async fn $method(
                    &self,
                    _request: tonic::Request<$req>,
                ) -> Result<tonic::Response<$resp>, tonic::Status> {
                    Err(tonic::Status::unimplemented(stringify!($method)))
                }
            )*
        }
    };
}

mock_controller_impl! {
    implemented {
        async fn ping(
            &self,
            _request: tonic::Request<()>,
        ) -> Result<tonic::Response<proto::PingResponse>, tonic::Status> {
            if let Some(code) = *self.capture.ping_error.lock().unwrap() {
                return Err(tonic::Status::new(code, "mock ping failure"));
            }
            Ok(tonic::Response::new(proto::PingResponse {
                capabilities: self.capture.ping_capabilities.lock().unwrap().clone(),
                ..Default::default()
            }))
        }

        async fn cluster_status(
            &self,
            request: tonic::Request<proto::ClusterStatusRequest>,
        ) -> Result<tonic::Response<proto::ClusterStatusResponse>, tonic::Status> {
            let request = request.into_inner();
            self.capture
                .cluster_status_requests
                .lock()
                .unwrap()
                .push((request.job_id, request.cluster_name));
            Ok(tonic::Response::new(proto::ClusterStatusResponse::default()))
        }

        async fn cluster_kubeconfig(
            &self,
            request: tonic::Request<proto::ClusterKubeconfigRequest>,
        ) -> Result<tonic::Response<proto::ClusterKubeconfigResponse>, tonic::Status> {
            let request = request.into_inner();
            self.capture
                .cluster_kubeconfig_requests
                .lock()
                .unwrap()
                .push((request.job_id, request.cluster_name));
            Ok(tonic::Response::new(proto::ClusterKubeconfigResponse::default()))
        }

        async fn validate_block_file(
            &self,
            request: tonic::Request<proto::ValidateBlockFileRequest>,
        ) -> Result<tonic::Response<proto::GetFabricTopologyResponse>, tonic::Status> {
            let content = request.into_inner().content;
            self.capture.block_validation_content.lock().unwrap().push(content.clone());
            spur_core::block_file::BlockFile::parse(&content).map_err(tonic::Status::invalid_argument)?;
            Ok(tonic::Response::new(proto::GetFabricTopologyResponse { namespace: "test".into(), ..Default::default() }))
        }

        async fn create_job_step(
            &self,
            request: tonic::Request<proto::CreateJobStepRequest>,
        ) -> Result<tonic::Response<proto::CreateJobStepResponse>, tonic::Status> {
            let request = request.into_inner();
            self.capture.create_step_calls.fetch_add(1, Ordering::SeqCst);
            self.capture
                .create_step_num_tasks
                .store(request.num_tasks, Ordering::SeqCst);
            self.capture
                .create_step_cpus_per_task
                .store(request.cpus_per_task, Ordering::SeqCst);
            self.capture
                .create_step_num_nodes
                .store(request.num_nodes, Ordering::SeqCst);
            *self.capture.create_step_nodelist.lock().unwrap() = request.nodelist;
            *self.capture.create_step_node.lock().unwrap() = request.node;
            *self.capture.create_step_command.lock().unwrap() = request.command;
            self.capture
                .create_step_job_shell
                .store(request.job_shell, Ordering::SeqCst);
            if let Some(code) = *self.capture.create_step_error.lock().unwrap() {
                return Err(tonic::Status::new(code, "mock create_job_step failure"));
            }
            Ok(tonic::Response::new(proto::CreateJobStepResponse {
                step_id: MOCK_STEP_ID,
                node_addr: self.capture.create_step_node_addr.lock().unwrap().clone(),
                container: None,
                execution_credential: String::new(),
            }))
        }

        async fn complete_job_step(
            &self,
            request: tonic::Request<proto::CompleteJobStepRequest>,
        ) -> Result<tonic::Response<()>, tonic::Status> {
            let req = request.into_inner();
            if req.cancelled {
                self.capture.cancelled_step_calls.lock().unwrap().push(req.step_id);
            }
            self.capture
                .complete_step_calls
                .lock()
                .unwrap()
                .push((req.step_id, req.exit_code));
            let gate = self.capture.complete_step_gate.lock().unwrap().take();
            if let Some(gate) = gate {
                gate.entered.notify_one();
                gate.release.notified().await;
            }
            Ok(tonic::Response::new(()))
        }

        async fn get_job(
            &self,
            _request: tonic::Request<proto::GetJobRequest>,
        ) -> Result<tonic::Response<proto::JobInfo>, tonic::Status> {
            let call_idx = self.capture.get_job_calls.fetch_add(1, Ordering::SeqCst) as usize;

            {
                let script = self.capture.get_job_script.lock().unwrap();
                if let Some(answer) = script.get(call_idx).or(script.last()) {
                    return match answer {
                        Ok(job) => Ok(tonic::Response::new(job.clone())),
                        Err(code) => Err(tonic::Status::new(*code, "mock get_job failure")),
                    };
                }
            }

            match self.capture.get_job_response.lock().unwrap().clone() {
                Some(Ok(user)) => Ok(tonic::Response::new(proto::JobInfo {
                    user,
                    ..Default::default()
                })),
                Some(Err(code)) => Err(tonic::Status::new(code, "mock get_job failure")),
                None => Err(tonic::Status::unimplemented("get_job")),
            }
        }

        async fn submit_job(
            &self,
            request: tonic::Request<proto::SubmitJobRequest>,
        ) -> Result<tonic::Response<proto::SubmitJobResponse>, tonic::Status> {
            self.capture.submit_job_calls.fetch_add(1, Ordering::SeqCst);
            let gate = self.capture.submit_job_gate.lock().unwrap().clone();
            if let Some(gate) = gate {
                gate.notified().await;
            }
            if let Some(spec) = request.into_inner().spec {
                self.capture.submitted_specs.lock().unwrap().push(spec);
            }
            Ok(tonic::Response::new(proto::SubmitJobResponse {
                job_id: self.capture.submit_job_id.load(Ordering::SeqCst),
                warnings: Vec::new(),
            }))
        }

        async fn cancel_job(
            &self,
            request: tonic::Request<proto::CancelJobRequest>,
        ) -> Result<tonic::Response<()>, tonic::Status> {
            self.capture.connection_for_end_of_job()?;
            self.capture.cancel_job_requests.lock().unwrap().push(request.into_inner());
            if self.capture.job_has_ended() {
                return Err(tonic::Status::failed_precondition("the job has already ended"));
            }
            Ok(tonic::Response::new(()))
        }

        async fn complete_job(
            &self,
            request: tonic::Request<proto::CompleteJobRequest>,
        ) -> Result<tonic::Response<()>, tonic::Status> {
            self.capture.connection_for_end_of_job()?;
            let request = request.into_inner();
            self.capture.complete_job_calls.lock().unwrap().push((
                request.job_id,
                request.exit_code,
                request.user,
            ));
            if let Some(code) = *self.capture.complete_job_error.lock().unwrap() {
                return Err(tonic::Status::new(code, "mock complete_job failure"));
            }
            Ok(tonic::Response::new(()))
        }

        async fn run_step(
            &self,
            request: tonic::Request<proto::RunStepRequest>,
        ) -> Result<tonic::Response<proto::RunStepResponse>, tonic::Status> {
            let request = request.into_inner();
            self.capture.run_step_step_ids.lock().unwrap().push(request.step_id);
            self.capture
                .run_step_wait_if_busy
                .lock()
                .unwrap()
                .push(request.wait_if_busy);
            self.capture.run_step_calls.fetch_add(1, Ordering::SeqCst);
            if let Some(status) = self.capture.run_step_errors.lock().unwrap().pop_front() {
                return Err(status);
            }
            // Gates only a call that will actually succeed: a queued error
            // above still returns immediately, matching the busy-retry tests.
            let gate = self.capture.run_step_gate.lock().unwrap().take();
            if let Some(gate) = gate {
                gate.entered.notify_one();
                gate.release.notified().await;
            }
            if let Some(response) = self.capture.run_step_response.lock().unwrap().clone() {
                return Ok(tonic::Response::new(response));
            }
            Ok(tonic::Response::new(proto::RunStepResponse {
                exit_code: MOCK_EXIT_CODE,
                stdout: String::new(),
                stderr: String::new(),
                node: String::new(),
                warnings: Vec::new(),
                oom_killed: false,
            }))
        }

        async fn update_node(
            &self,
            request: tonic::Request<proto::UpdateNodeRequest>,
        ) -> Result<tonic::Response<()>, tonic::Status> {
            let name = request.into_inner().name;
            self.capture.update_node_names.lock().unwrap().push(name.clone());
            if self.capture.update_node_fail_names.lock().unwrap().contains(&name) {
                return Err(tonic::Status::not_found(format!("node {name} not found")));
            }
            Ok(tonic::Response::new(()))
        }

        async fn get_node(
            &self,
            request: tonic::Request<proto::GetNodeRequest>,
        ) -> Result<tonic::Response<proto::NodeInfo>, tonic::Status> {
            let name = request.into_inner().name;
            self.capture.get_node_requests.lock().unwrap().push(name.clone());
            if let Some(node) = self.capture.get_node_response.lock().unwrap().clone() {
                return Ok(tonic::Response::new(node));
            }
            Err(tonic::Status::not_found(format!("node {name} not found")))
        }

        async fn get_jobs(
            &self,
            request: tonic::Request<proto::GetJobsRequest>,
        ) -> Result<tonic::Response<proto::GetJobsResponse>, tonic::Status> {
            self.capture
                .get_jobs_k8s_only
                .lock()
                .unwrap()
                .push(request.into_inner().k8s_only);
            Ok(tonic::Response::new(proto::GetJobsResponse::default()))
        }

        async fn get_nodes(
            &self,
            _request: tonic::Request<proto::GetNodesRequest>,
        ) -> Result<tonic::Response<proto::GetNodesResponse>, tonic::Status> {
            let nodes = self
                .capture
                .get_node_names
                .lock()
                .unwrap()
                .iter()
                .map(|name| proto::NodeInfo {
                    name: name.clone(),
                    ..Default::default()
                })
                .collect();
            Ok(tonic::Response::new(proto::GetNodesResponse { nodes }))
        }

        async fn drain_node(
            &self,
            request: tonic::Request<proto::DrainNodeRequest>,
        ) -> Result<tonic::Response<proto::DrainNodeResponse>, tonic::Status> {
            self.capture
                .drain_node_names
                .lock()
                .unwrap()
                .push(request.into_inner().name);
            Ok(tonic::Response::new(proto::DrainNodeResponse::default()))
        }

        async fn deregister_node(
            &self,
            request: tonic::Request<proto::DeregisterNodeRequest>,
        ) -> Result<tonic::Response<proto::DeregisterNodeResponse>, tonic::Status> {
            let request = request.into_inner();
            self.capture
                .deregister_node_calls
                .lock()
                .unwrap()
                .push((request.name.clone(), request.force));
            self.capture.deregister_node_reasons.lock().unwrap().push(request.reason);
            if let Some(code) = self.capture.deregister_node_errors.lock().unwrap().get(&request.name) {
                return Err(tonic::Status::new(*code, "mock deregister_node failure"));
            }
            Ok(tonic::Response::new(proto::DeregisterNodeResponse::default()))
        }

        async fn delete_partition(
            &self,
            request: tonic::Request<proto::DeletePartitionRequest>,
        ) -> Result<tonic::Response<()>, tonic::Status> {
            self.capture.delete_partition_names.lock().unwrap().push(request.into_inner().name);
            Ok(tonic::Response::new(()))
        }

        async fn job_keepalive(
            &self,
            request: tonic::Request<proto::JobKeepaliveRequest>,
        ) -> Result<tonic::Response<proto::JobKeepaliveResponse>, tonic::Status> {
            self.capture
                .keepalive_peers
                .lock()
                .unwrap()
                .push(request.remote_addr());
            let reject = self
                .capture
                .keepalive_failures
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                .is_ok();
            if reject {
                return Err(tonic::Status::unauthenticated("stale credential"));
            }
            Ok(tonic::Response::new(proto::JobKeepaliveResponse::default()))
        }

        async fn requeue_job(
            &self,
            request: tonic::Request<proto::RequeueJobRequest>,
        ) -> Result<tonic::Response<proto::RequeueJobResponse>, tonic::Status> {
            self.require_credential(&request)?;
            Ok(tonic::Response::new(proto::RequeueJobResponse {
                requeued: 1,
                skipped: Vec::new(),
            }))
        }

        async fn cluster_add_nodes(
            &self,
            request: tonic::Request<proto::ClusterAddNodesRequest>,
        ) -> Result<tonic::Response<proto::ClusterAddNodesResponse>, tonic::Status> {
            self.require_credential(&request)?;
            Ok(tonic::Response::new(proto::ClusterAddNodesResponse::default()))
        }

        async fn cluster_remove_nodes(
            &self,
            request: tonic::Request<proto::ClusterRemoveNodesRequest>,
        ) -> Result<tonic::Response<proto::ClusterRemoveNodesResponse>, tonic::Status> {
            self.require_credential(&request)?;
            Ok(tonic::Response::new(proto::ClusterRemoveNodesResponse::default()))
        }
    }
    unimplemented {
        suspend_job(proto::SuspendJobRequest) -> ();
        resume_job(proto::ResumeJobRequest) -> ();
        update_job(proto::UpdateJobRequest) -> ();
        deregister_agent(proto::DeregisterAgentRequest) -> ();
        get_partitions(proto::GetPartitionsRequest) -> proto::GetPartitionsResponse;
        get_fabric_topology(()) -> proto::GetFabricTopologyResponse;
        get_topologies(()) -> proto::GetTopologiesResponse;
        create_partition(proto::CreatePartitionRequest) -> ();
        update_partition(proto::UpdatePartitionRequest) -> ();
        reconfigure(()) -> ();
        get_job_steps(proto::GetJobStepsRequest) -> proto::GetJobStepsResponse;
        get_job_metrics(()) -> proto::JobMetrics;
        get_node_metrics(()) -> proto::NodeMetrics;
        get_rpc_stats(()) -> proto::RpcStats;
        reset_diag_stats(()) -> ();
        get_sched_stats(()) -> proto::SchedStats;
        get_assoc_mgr_info(proto::GetAssocMgrInfoRequest) -> proto::GetAssocMgrInfoResponse;
        register_agent(proto::RegisterAgentRequest) -> proto::RegisterAgentResponse;
        heartbeat(proto::HeartbeatRequest) -> proto::HeartbeatResponse;
        create_token(proto::CreateTokenRequest) -> proto::CreateTokenResponse;
        list_tokens(proto::ListTokensRequest) -> proto::ListTokensResponse;
        revoke_token(proto::RevokeTokenRequest) -> proto::RevokeTokenResponse;
        report_job_status(proto::ReportJobStatusRequest) -> ();
        report_stepd_recovery(proto::StepdRecoveryRequest) -> proto::StepdRecoveryResponse;
        create_reservation(proto::CreateReservationRequest) -> ();
        update_reservation(proto::UpdateReservationRequest) -> ();
        delete_reservation(proto::DeleteReservationRequest) -> ();
        list_reservations(proto::ListReservationsRequest) -> proto::ListReservationsResponse;
        exec_in_job(proto::ExecInJobRequest) -> proto::ExecInJobResponse;
        cluster_up(proto::ClusterUpRequest) -> proto::ClusterUpResponse;
        cluster_down(proto::ClusterDownRequest) -> proto::ClusterDownResponse;
    }
}

/// Serve the mock on an OS-assigned localhost port.
pub(crate) async fn spawn() -> (SocketAddr, StepCapture) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral port");
    let addr = listener.local_addr().expect("local addr");
    let capture = StepCapture::default();
    let service = MockController {
        capture: capture.clone(),
    };
    let incoming = tokio_stream::wrappers::TcpListenerStream::new(listener);
    tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(spur_proto::controller_server(service))
            .serve_with_incoming(incoming),
    );
    (addr, capture)
}

/// Dial the mock through the same helper production code uses.
pub(crate) async fn client(
    addr: SocketAddr,
) -> SlurmControllerClient<spur_client::auth::AuthChannel> {
    let channel = spur_client::auth::connect(&format!("http://{addr}"))
        .await
        .expect("connect to mock controller");
    spur_proto::controller_client(channel)
}

/// A client whose channel is created without dialing, so the first RPC is what
/// fails. Lets tests drive the RPC-failure path without a server.
pub(crate) fn lazy_client(
    addr: SocketAddr,
) -> SlurmControllerClient<spur_client::auth::AuthChannel> {
    let channel = Endpoint::from_shared(format!("http://{addr}"))
        .expect("valid endpoint")
        .connect_lazy();
    spur_proto::controller_client(spur_client::auth::wrap_with_audience(
        channel,
        &format!("http://{addr}"),
    ))
}

/// A localhost port that refuses connections at once. It stays bound, without listening, or the
/// server of another test could get it.
pub(crate) async fn unreachable_addr() -> SocketAddr {
    let socket = tokio::net::TcpSocket::new_v4().expect("a socket");
    let any_port = SocketAddr::from(([127, 0, 0, 1], 0));
    socket.bind(any_port).expect("bind ephemeral port");
    let addr = socket.local_addr().expect("local addr");
    std::mem::forget(socket);
    addr
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RPCs the mock does not implement must surface as `Unimplemented` rather
    /// than a default-valued success, so a test that drifts onto an unmocked
    /// call fails instead of silently passing.
    #[tokio::test]
    async fn unmocked_rpc_reports_unimplemented() {
        let (addr, _capture) = spawn().await;
        let status = client(addr)
            .await
            .suspend_job(proto::SuspendJobRequest::default())
            .await
            .expect_err("suspend_job is not mocked");
        assert_eq!(status.code(), tonic::Code::Unimplemented);
        assert_eq!(status.message(), "suspend_job");
    }

    /// `Ping` is implemented (it answers configurable capabilities for the
    /// capability-check tests), so it is not an `unmocked_rpc` case: it must
    /// answer empty capabilities, not `Unimplemented`, until a test opts in.
    #[tokio::test]
    async fn ping_defaults_to_no_capabilities() {
        let (addr, _capture) = spawn().await;
        let response = client(addr).await.ping(()).await.expect("ping is mocked");
        assert!(response.into_inner().capabilities.is_empty());
    }
}
