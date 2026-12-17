// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use tokio::sync::Mutex;
use tonic::metadata::MetadataValue;
use tonic::{Code, Request, Response, Status};
use tracing::{debug, info, warn};

use spur_core::job::NodeCompleteError;
use spur_core::k8s_job::{K8sDistro, K8sJobSpec};
use spur_core::mpi::MPI_PMIX;
use spur_core::reservation::Reservation;
use spur_core::script_placement::{ResolvedPlacement, ScriptPlacement};
use spur_core::task_launch::{build_step_task_plan, step_needs_pmix_prepare};
use spur_proto::proto::slurm_controller_server::SlurmController;
use spur_proto::proto::*;

use crate::accounting::txn;
use crate::audit::{annotate, Annotation};
use crate::cluster::{CancelError, ClusterManager, JobFilter, PartitionError, ReservationError};
use crate::pmix_dispatch::{self, PmixPrepareNode};
use openraft::BasicNode;

use crate::raft::RaftHandle;
use crate::rpc_middleware::RpcStatsLayer;
use crate::rpc_stats::RpcStatsCollector;
use crate::sched_stats::SchedStatsCollector;
use crate::step_claims;

use spur_core::native_peer::FORWARDED_HEADER;
const LEADER_HEADER: &str = "x-spur-leader";
const MEMBERSHIP_WRITE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
const STEPD_RECOVERY_COHORT_GRACE: std::time::Duration = std::time::Duration::from_secs(15);
// Below spurd's default controller RPC timeout so the forwarding error reaches it.
const AUTHORITATIVE_JOB_FORWARD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(8);

/// Where a request should run: locally on the leader, or forwarded to it.
enum Route {
    Local,
    Forward,
}

/// How a forwarded request carries its caller to the leader.
enum ForwardAuth<'a> {
    /// Native plugin with a verified identity: sign an envelope for this caller.
    /// A signing failure on this path is an error, never a silent downgrade.
    Envelope(&'a spur_core::auth::Identity),
    /// Anonymous caller, or the JWT plugin (no peer keys): forward with no
    /// envelope, preserving any Authorization header.
    Preserve,
}

/// Refuse to put a node of a job's Kubernetes cluster into the legacy cluster, where the legacy
/// reconcile would assign it a role and a later removal would reset the job's k0s.
fn refuse_job_cluster_nodes(
    cluster: &crate::cluster::ClusterManager,
    nodes: &[String],
) -> Result<(), Status> {
    for node in nodes {
        if let Some(job_id) = crate::cluster_k8s::job_cluster_holding(cluster, node) {
            return Err(Status::failed_precondition(format!(
                "node {node} belongs to the Kubernetes cluster of job {job_id}"
            )));
        }
    }
    Ok(())
}

/// Pick the forwarding auth mode. Split out so the anonymous-vs-identity choice
/// is unit-testable without the process-wide signing key.
fn forward_auth_decision(
    peer_present: bool,
    identity: Option<&spur_core::auth::Identity>,
) -> ForwardAuth<'_> {
    match (peer_present, identity) {
        (true, Some(id)) => ForwardAuth::Envelope(id),
        _ => ForwardAuth::Preserve,
    }
}

/// A tonic codec that sends a request body verbatim from pre-encoded bytes and
/// decodes the response with prost.
///
/// A follower encodes the request once, signs the SHA-256 of those bytes, and must
/// then put exactly those bytes on the wire. The generated typed client would encode
/// the message a second time, and prost `map` fields have no canonical byte order, so
/// the re-encode could diverge from what was signed. This codec removes that gap: the
/// bytes signed are the bytes sent.
struct PassthroughCodec<D>(std::marker::PhantomData<D>);

impl<D> PassthroughCodec<D> {
    fn new() -> Self {
        Self(std::marker::PhantomData)
    }
}

struct BytesEncoder;

impl tonic::codec::Encoder for BytesEncoder {
    type Item = bytes::Bytes;
    type Error = Status;

    fn encode(
        &mut self,
        item: bytes::Bytes,
        dst: &mut tonic::codec::EncodeBuf<'_>,
    ) -> Result<(), Status> {
        use bytes::BufMut;
        dst.put(item);
        Ok(())
    }
}

struct ProstDecoder<D>(std::marker::PhantomData<D>);

impl<D: prost::Message + Default> tonic::codec::Decoder for ProstDecoder<D> {
    type Item = D;
    type Error = Status;

    fn decode(&mut self, src: &mut tonic::codec::DecodeBuf<'_>) -> Result<Option<D>, Status> {
        let item = prost::Message::decode(src)
            .map_err(|e| Status::internal(format!("decode forwarded response: {e}")))?;
        Ok(Some(item))
    }
}

impl<D: prost::Message + Default + Send + 'static> tonic::codec::Codec for PassthroughCodec<D> {
    type Encode = bytes::Bytes;
    type Decode = D;
    type Encoder = BytesEncoder;
    type Decoder = ProstDecoder<D>;

    fn encoder(&mut self) -> Self::Encoder {
        BytesEncoder
    }

    fn decoder(&mut self) -> Self::Decoder {
        ProstDecoder(std::marker::PhantomData)
    }
}

/// Resolve the comm address for an agent registration.
///
/// Tries the advertised address first, then the gRPC peer IP (dynamic registration
/// fallback). Loopback or link-local results are deferred when a routable
/// candidate is also available.
fn resolve_registration_comm_addr(
    advertised: &str,
    remote_addr: &str,
    reject_loopback: bool,
) -> Result<String, Status> {
    let mut candidates = Vec::new();
    if !advertised.is_empty() {
        candidates.push(advertised);
    }
    if !remote_addr.is_empty() && remote_addr != advertised {
        candidates.push(remote_addr);
    }

    if candidates.is_empty() {
        return Err(Status::invalid_argument(
            "no comm address available for registration",
        ));
    }

    let mut last_err = None;
    let mut unusable_result = None;
    for candidate in candidates {
        match spur_net::validate_comm_address(candidate, reject_loopback) {
            Ok(addr) if spur_net::normalized_comm_addr_is_unusable(&addr) => {
                if unusable_result.is_none() {
                    unusable_result = Some((candidate.to_string(), addr));
                }
            }
            Ok(addr) => {
                if candidate != addr {
                    info!(
                        candidate = %candidate,
                        comm_addr = %addr,
                        "normalized comm address for registration"
                    );
                }
                return Ok(addr);
            }
            Err(e) => last_err = Some(e),
        }
    }

    if let Some((candidate, addr)) = unusable_result {
        warn!(
            comm_addr = %addr,
            candidate = %candidate,
            "node registered with loopback or link-local comm address"
        );
        return Ok(addr);
    }

    Err(Status::invalid_argument(match last_err {
        Some(e) => format!("invalid comm address: {e}"),
        None => "no comm address candidate resolved".into(),
    }))
}

fn node_comm_http_url(node: &spur_core::node::Node, node_name: &str) -> Result<String, Status> {
    let host = node
        .comm_addr()
        .ok_or_else(|| Status::unavailable(format!("node {node_name} has no comm address")))?;
    Ok(spur_net::format_comm_http_url(host, node.port))
}

fn node_comm_socket(node: &spur_core::node::Node, node_name: &str) -> Result<String, Status> {
    let host = node
        .comm_addr()
        .ok_or_else(|| Status::unavailable(format!("node {node_name} has no comm address")))?;
    Ok(spur_net::format_comm_socket(host, node.port))
}

/// Forwarding decision for read RPCs, split out so it's unit-testable.
fn read_forwarding_policy(is_leader: bool, is_forwarded: bool) -> bool {
    !is_leader && !is_forwarded
}

/// `own` narrowed to the names `leader` also advertises: a follower must never
/// claim a `Ping` capability the leader lacks.
fn narrow_to_leader_capabilities(own: Vec<String>, leader: &[String]) -> Vec<String> {
    own.into_iter().filter(|c| leader.contains(c)).collect()
}

/// Every field is an `Arc` or immutable config, so clones share state rather
/// than fork it — the recovery fences below must be one map, not several.
#[derive(Clone)]
pub struct ControllerService {
    cluster: Arc<ClusterManager>,
    raft: Arc<RaftHandle>,
    leader_proxy: LeaderProxy,
    rpc_stats: Arc<RpcStatsCollector>,
    sched_stats: Arc<SchedStatsCollector>,
    /// Default HA control-plane count (`[cluster] control_plane_replicas`) when `spur k8s up`
    /// requests neither `--replicas` nor an explicit node set.
    control_plane_replicas: u32,
    /// JWT signing key for node tokens, captured at startup. Deliberately NOT
    /// re-read on `scontrol reconfigure`: swapping it live would instantly fail
    /// verification of every outstanding node token (7-day TTL), silently
    /// partitioning healthy nodes. Like Slurm's AuthType, it is restart-only.
    jwt_key: String,
    /// Stepd agents need an explicit signing secret. The built-in
    /// compatibility fallback is public and cannot establish node identity.
    node_identity_key_configured: bool,
    incomplete_stepd_recoveries: Arc<Mutex<HashMap<(u32, u32), StepdRecoveryCohortState>>>,
    /// Native plugin handshake advertised on Ping. Empty when plugin is not `spur`.
    auth_audience: String,
    auth_epoch: u64,
}

enum StepdRecoveryCohortState {
    Tracking(std::time::Instant),
    // Timestamped so the sweep can expire it: fencing can fail after this is set,
    // and an entry that never expires bars the cohort from ever fencing again.
    Fencing(std::time::Instant),
}

/// The leader's node id and an open channel to it.
type CachedLeader = Option<(u64, tonic::transport::Channel)>;

/// The cache is shared rather than copied, or each clone would separately dial
/// the leader it already has a connection to.
#[derive(Clone)]
struct LeaderProxy {
    raft: Arc<RaftHandle>,
    cached_channel: Arc<Mutex<CachedLeader>>,
    /// Lets a test aim the proxy at a stub leader that does not listen on 6817.
    #[cfg(test)]
    test_client_addrs: std::collections::BTreeMap<u64, String>,
}

impl LeaderProxy {
    fn new(raft: Arc<RaftHandle>) -> Self {
        Self {
            raft,
            cached_channel: Arc::new(Mutex::new(None)),
            #[cfg(test)]
            test_client_addrs: std::collections::BTreeMap::new(),
        }
    }

    /// Read from the replicated membership, not `controller.peers`: a leader
    /// added at runtime is in the membership only.
    fn client_addr(&self, node_id: u64) -> Option<String> {
        #[cfg(test)]
        if let Some(addr) = self.test_client_addrs.get(&node_id) {
            return Some(addr.clone());
        }
        let metrics = self.raft.raft.metrics().borrow().clone();
        member_client_addr(metrics.membership_config.membership(), node_id)
    }

    /// The current leader's id and an unconnected endpoint to it.
    fn leader_endpoint(&self) -> Result<(u64, tonic::transport::Endpoint), Status> {
        let leader_id = self
            .raft
            .current_leader()
            .ok_or_else(|| Status::unavailable("no leader elected yet"))?;
        let addr = self
            .client_addr(leader_id)
            .ok_or_else(|| Status::unavailable("leader address unknown"))?;
        let url = if addr.starts_with("http") {
            addr.clone()
        } else {
            format!("http://{}", addr)
        };
        // Every dial to the leader (forwarding writes and reads, the uncached resend,
        // and the capability probe) shares this, so it must not exceed the probe's own
        // bound: a hung dial fails at that bound instead of hanging past it.
        let connect_timeout =
            std::time::Duration::from_secs(spur_core::config::LEADER_CAPABILITY_PROBE_TIMEOUT_SECS);
        let endpoint = tonic::transport::Endpoint::from_shared(url)
            .map_err(|e| Status::unavailable(format!("invalid leader endpoint: {e}")))?
            .connect_timeout(connect_timeout);
        Ok((leader_id, endpoint))
    }

    /// An open channel to the current leader, cached and shared across forwards.
    /// Forwarding drives the RPC over this with a codec (see [`PassthroughCodec`]);
    /// a typed client is not needed.
    async fn get_leader_channel(&self) -> Result<tonic::transport::Channel, Status> {
        let (leader_id, endpoint) = self.leader_endpoint()?;

        let mut cached = self.cached_channel.lock().await;
        if let Some((id, ref channel)) = *cached {
            if id == leader_id {
                return Ok(channel.clone());
            }
        }

        let channel = endpoint
            .connect()
            .await
            .map_err(|e| Status::unavailable(format!("cannot reach leader: {e}")))?;

        *cached = Some((leader_id, channel.clone()));
        Ok(channel)
    }

    /// A fresh, uncached connection to the current leader, to resend a request the
    /// leader rejected as corrupted on the hop: a new connection sidesteps the stream
    /// path that mangled the body, and the shared channel stays up for other forwards.
    async fn dial_leader(&self) -> Result<tonic::transport::Channel, Status> {
        let (_, endpoint) = self.leader_endpoint()?;
        endpoint
            .connect()
            .await
            .map_err(|e| Status::unavailable(format!("cannot reach leader: {e}")))
    }
}

const STEP_REAWAIT_ATTEMPTS: u32 = 30;
const STEP_REAWAIT_BACKOFF: std::time::Duration = std::time::Duration::from_secs(2);
/// How long past the kill wait a client-ended step's nodes get to confirm it gone,
/// before the run's end or the completing timeout is left to settle it.
const STEP_GONE_GRACE: std::time::Duration = std::time::Duration::from_secs(90);
/// Between `AwaitStep` calls to a node that is not sure yet: one mid-cleanup
/// answers unavailable, and the step's own caller may still hold its waiter.
const STEP_GONE_POLL: std::time::Duration = std::time::Duration::from_secs(1);
const STEP_REPLAY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// tonic surfaces a dropped connection as Unknown/"transport error" rather than
/// Unavailable, so both count as losing the agent rather than losing the step.
fn is_agent_connection_loss(status: &Status) -> bool {
    matches!(
        status.code(),
        tonic::Code::Unavailable | tonic::Code::Unknown
    )
}

async fn replay_completed_step(
    cluster: &ClusterManager,
    job: &spur_core::job::Job,
    step: &spur_core::step::JobStep,
) -> Result<RunStepResponse, Status> {
    if step.nodes.is_empty() {
        return Err(Status::failed_precondition("completed step has no nodes"));
    }

    let mut agents = Vec::with_capacity(step.nodes.len());
    for node_name in &step.nodes {
        if !job.allocated_nodes.contains(node_name) {
            return Err(Status::failed_precondition(format!(
                "step node {node_name} is not in the job's current allocation"
            )));
        }
        let agent_addr = cluster
            .get_node(node_name)
            .ok_or_else(|| Status::unavailable(format!("node {node_name} is not registered")))
            .and_then(|node| node_comm_http_url(&node, node_name));
        agents.push((node_name.clone(), agent_addr));
    }

    let mut set = tokio::task::JoinSet::new();
    for (node, agent_addr) in agents {
        let user = job.spec.user.clone();
        let job_id = step.job_id;
        let run_attempt = job.run_attempt;
        let step_id = step.step_id;
        set.spawn(async move {
            let response =
                completed_step_output(agent_addr, job_id, run_attempt, step_id, user).await;
            (node, response)
        });
    }

    let mut stdout = String::new();
    let mut stderr = String::new();
    let mut warnings = Vec::new();
    while let Some(result) = set.join_next().await {
        let (node, response) = result
            .map_err(|error| Status::internal(format!("step replay task failed: {error}")))?;
        match response {
            Ok(response) => {
                stdout.push_str(&response.stdout);
                stderr.push_str(&response.stderr);
            }
            Err(error)
                if matches!(
                    error.code(),
                    tonic::Code::PermissionDenied | tonic::Code::Unauthenticated
                ) =>
            {
                return Err(error);
            }
            Err(error) => {
                warn!(job_id = step.job_id, step_id = step.step_id, %node, %error,
                    "completed step output unavailable; preserving recorded exit code");
                warnings.push(format!("output from {node} is no longer available"));
            }
        }
    }

    Ok(RunStepResponse {
        exit_code: step.exit_code.unwrap_or(0),
        stdout,
        stderr,
        node: step.nodes.join(","),
        warnings,
        oom_killed: step.state == spur_core::step::StepState::OutOfMemory,
    })
}

/// A cancelled step never ran; replaying it as a completion would turn a
/// retried RunStep into a false success. Callers must have already released
/// any claims held for this step before calling this.
async fn settle_terminal_step(
    cluster: &ClusterManager,
    job: &spur_core::job::Job,
    step: &spur_core::step::JobStep,
) -> Result<RunStepResponse, Status> {
    if step.state == spur_core::step::StepState::Cancelled {
        return Err(Status::failed_precondition(format!(
            "step {}.{} was cancelled",
            step.job_id, step.step_id
        )));
    }

    replay_completed_step(cluster, job, step).await
}

async fn completed_step_output(
    agent_addr: Result<String, Status>,
    job_id: u32,
    run_attempt: u32,
    step_id: u32,
    user: String,
) -> Result<spur_proto::RunCommandResponse, Status> {
    // Completion is durable; fetching ephemeral output must not wait for a live step.
    tokio::time::timeout(STEP_REPLAY_TIMEOUT, async {
        let mut agent = crate::agent_client::connect(agent_addr?)
            .await
            .map_err(|error| Status::unavailable(error.to_string()))?;
        agent
            .await_step(spur_proto::AwaitStepRequest {
                job_id,
                step_id,
                user,
                run_attempt,
            })
            .await
            .map(Response::into_inner)
    })
    .await
    .unwrap_or_else(|_| Err(Status::deadline_exceeded("completed step output timed out")))
}

/// A supervised step outlives the agent that launched it, so a lost call is not
/// a lost step: reconnect and re-park instead of failing work still running.
async fn reawait_step(
    agent_addr: &str,
    job_id: u32,
    run_attempt: u32,
    step_id: u32,
    user: &str,
) -> Result<spur_proto::RunCommandResponse, Status> {
    for attempt in 0..STEP_REAWAIT_ATTEMPTS {
        if attempt > 0 {
            tokio::time::sleep(STEP_REAWAIT_BACKOFF).await;
        }
        let Ok(mut agent) = crate::agent_client::connect(agent_addr.to_string()).await else {
            continue;
        };
        let awaited = agent
            .await_step(spur_proto::AwaitStepRequest {
                job_id,
                step_id,
                user: user.to_string(),
                run_attempt,
            })
            .await;
        // Not-found is retried like the rest: an agent that has just come back
        // has not finished adopting its sessions, so it answers that for a step
        // it is about to own again.
        if let Ok(response) = awaited {
            return Ok(response.into_inner());
        }
    }
    Err(Status::unavailable(
        "lost contact with the step's agent and could not re-attach",
    ))
}

/// This leader's claim on waiting for a step's nodes to confirm it gone, so the
/// periodic pass and a client's end never wait on one step twice. Released on drop.
struct StepEndConfirmation {
    cluster: Arc<ClusterManager>,
    job_id: u32,
    run_attempt: u32,
    step_id: u32,
}

impl StepEndConfirmation {
    fn claim(
        cluster: &Arc<ClusterManager>,
        job_id: u32,
        run_attempt: u32,
        step_id: u32,
    ) -> Option<Self> {
        cluster
            .begin_step_end_confirmation(job_id, run_attempt, step_id)
            .then(|| Self {
                cluster: cluster.clone(),
                job_id,
                run_attempt,
                step_id,
            })
    }
}

impl Drop for StepEndConfirmation {
    fn drop(&mut self) {
        self.cluster
            .end_step_end_confirmation(self.job_id, self.run_attempt, self.step_id);
    }
}

/// Start waiting on its nodes for each step an ending run still records live on a
/// node it keeps. Its client may be gone, so nothing else would record its end and
/// the run would sit out the completing timeout. Returns how many waits it started.
pub(crate) fn confirm_steps_on_kept_nodes(
    cluster: &Arc<ClusterManager>,
    job: &spur_core::job::Job,
) -> usize {
    if job.retained_nodes.is_empty() {
        return 0;
    }
    let kill_wait =
        crate::scheduler_loop::graceful_kill_wait_secs(&cluster.config().scheduler, job);
    let mut started = 0;
    for step in cluster.get_steps(job.job_id) {
        let live = spur_core::step::is_user_step(step.step_id) && !step.state.is_terminal();
        if !live
            || !step
                .nodes
                .iter()
                .any(|node| job.retained_nodes.contains(node))
        {
            continue;
        }
        let Some(claim) =
            StepEndConfirmation::claim(cluster, job.job_id, job.run_attempt, step.step_id)
        else {
            continue;
        };
        tokio::spawn(record_step_end_once_gone(
            claim,
            step,
            job.spec.user.clone(),
            std::time::Duration::from_secs(u64::from(kill_wait)),
            0,
            true,
        ));
        started += 1;
    }
    started
}

/// Record an end of `step` once every node it was placed on confirms it gone.
/// spurd answers `AwaitStep` only after a step's cleanup, while `CancelStep` just signals
/// it; a cancel escalates to SIGKILL after the kill wait, as a job cancel does.
async fn record_step_end_once_gone(
    claim: StepEndConfirmation,
    step: spur_core::step::JobStep,
    user: String,
    kill_wait: std::time::Duration,
    exit_code: i32,
    cancelled: bool,
) {
    let cluster = claim.cluster.clone();
    let run_attempt = claim.run_attempt;
    let (job_id, step_id) = (step.job_id, step.step_id);
    let deadline = tokio::time::Instant::now() + kill_wait + STEP_GONE_GRACE;
    let mut checks = tokio::task::JoinSet::new();
    for node in step.nodes.clone() {
        let (cluster, user, step) = (cluster.clone(), user.clone(), step.clone());
        checks.spawn(async move {
            step_gone_on(&cluster, &node, &step, run_attempt, &user, deadline).await
        });
    }
    let kill = tokio::time::sleep(kill_wait);
    tokio::pin!(kill);
    let mut killed = !cancelled;
    let mut all_gone = true;
    loop {
        tokio::select! {
            checked = checks.join_next() => match checked {
                Some(Ok(true)) => {}
                Some(_) => all_gone = false,
                None => break,
            },
            () = &mut kill, if !killed => {
                killed = true;
                crate::scheduler_loop::cancel_step_on_nodes(
                    &cluster,
                    job_id,
                    run_attempt,
                    step_id,
                    &step.nodes,
                    crate::scheduler_loop::SIGKILL,
                )
                .await;
            }
        }
    }
    if !all_gone {
        warn!(
            job_id,
            step_id, "a step's nodes did not confirm it gone; leaving its end to the run's"
        );
        return;
    }
    if cluster
        .get_step(job_id, step_id)
        .is_none_or(|recorded| recorded.state.is_terminal())
    {
        return;
    }
    if let Err(error) = cluster.record_step_complete(job_id, step_id, exit_code, false, cancelled) {
        warn!(job_id, step_id, %error, "failed to record step completion");
    }
}

/// Whether an agent's not-found for a step is final rather than an agent just back that
/// has not adopted its sessions yet: one registered before the step started has not
/// restarted since, and one up as long as a re-attach waits has adopted all it will.
fn not_found_is_final(
    agent_registered: Option<DateTime<Utc>>,
    step_started: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
    adoption: std::time::Duration,
) -> bool {
    agent_registered.is_some_and(|registered| {
        step_started.is_some_and(|started| registered < started)
            || (now - registered).to_std().is_ok_and(|up| up >= adoption)
    })
}

/// Whether `node`'s agent confirms the step gone by `deadline`: it answers `AwaitStep`
/// once the step's cleanup is done, and not-found when it has nothing of the step,
/// which counts once final (see `not_found_is_final`) or once it lasts a re-attach.
async fn step_gone_on(
    cluster: &ClusterManager,
    node: &str,
    step: &spur_core::step::JobStep,
    run_attempt: u32,
    user: &str,
    deadline: tokio::time::Instant,
) -> bool {
    let (job_id, step_id) = (step.job_id, step.step_id);
    let adoption = STEP_REAWAIT_BACKOFF * STEP_REAWAIT_ATTEMPTS;
    let mut not_found_since = None;
    loop {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return false;
        }
        // A node gone from the table has no slice left to free.
        let Some(record) = cluster.get_node(node) else {
            return true;
        };
        let answer = match crate::scheduler_loop::node_comm_http_url(&record) {
            Some(addr) => {
                await_step_at(addr, job_id, run_attempt, step_id, user, deadline - now).await
            }
            None => Err(Code::Unavailable),
        };
        match answer {
            Ok(()) => return true,
            Err(Code::NotFound) => {
                let settled_agent = not_found_is_final(
                    record.agent_start_time,
                    step.start_time,
                    Utc::now(),
                    adoption,
                );
                if settled_agent || now - *not_found_since.get_or_insert(now) >= adoption {
                    return true;
                }
            }
            Err(_) => not_found_since = None,
        }
        tokio::time::sleep(STEP_GONE_POLL.min(deadline.saturating_duration_since(now))).await;
    }
}

/// One `AwaitStep` call, which waits for the step to end, bounded by `limit`.
async fn await_step_at(
    addr: String,
    job_id: u32,
    run_attempt: u32,
    step_id: u32,
    user: &str,
    limit: std::time::Duration,
) -> Result<(), Code> {
    let call = async {
        let mut agent = crate::agent_client::connect(addr)
            .await
            .map_err(|_| Code::Unavailable)?;
        agent
            .await_step(spur_proto::AwaitStepRequest {
                job_id,
                step_id,
                user: user.to_string(),
                run_attempt,
            })
            .await
            .map(|_| ())
            .map_err(|status| status.code())
    };
    tokio::time::timeout(limit, call)
        .await
        .unwrap_or(Err(Code::DeadlineExceeded))
}

/// The credential the controller presents to agents. Unlike the admission key
/// this has no fallback: an unset key must present nothing, not a guessable one.
pub(crate) fn agent_signing_key(config: &spur_core::config::SlurmConfig) -> anyhow::Result<String> {
    Ok(config.auth.resolved_jwt_key()?.unwrap_or_default())
}

/// Resolve the node-token signing key from config at startup. Captured once by `serve`
/// into `ControllerService::jwt_key`; deliberately not re-read on `reconfigure`.
pub(crate) fn resolve_startup_jwt_key(
    config: &spur_core::config::SlurmConfig,
) -> anyhow::Result<String> {
    if let Some(key) = config.auth.resolved_jwt_key()? {
        return Ok(key);
    }
    if matches!(
        config.admission.mode,
        spur_core::config::AdmissionMode::Token
    ) {
        warn!(
            "admission.mode=Token but auth.jwt_key is unset: join tokens still gate which nodes \
             may register, but node identity is not attested — agents are issued no node \
             credential and none is demanded. Set auth.jwt_key or auth.jwt_key_file."
        );
    }
    Ok("spur-default-key".to_string())
}

impl ControllerService {
    /// Decide whether to run this request here or forward it to the leader.
    ///
    /// The forwarded body digest is verified once, in `auth_middleware`, against the
    /// received wire bytes, so a request that reaches here has already passed it.
    fn route<T: prost::Message>(&self, request: &Request<T>) -> Route {
        if self.raft.is_leader() {
            // The single point that decides execute-vs-forward, so the audit
            // layer keys off this rather than sampling leadership again.
            crate::audit::mark_executed_locally(request);
            return Route::Local;
        }
        Route::Forward
    }

    /// A request already carrying a forwarded envelope that reaches a non-leader
    /// means a stale leader view. Return not-leader (with the current leader hint)
    /// rather than bouncing it on and minting a second envelope over the same body.
    fn is_already_forwarded<T>(request: &Request<T>) -> bool {
        request
            .extensions()
            .get::<spur_core::native_peer::ForwardedBinding>()
            .is_some()
            || request.metadata().get(FORWARDED_HEADER).is_some()
    }

    /// Forward an RPC requiring the leader, driving it over the leader channel with a
    /// [`PassthroughCodec`] so the bytes signed are the bytes sent.
    async fn forward_to_leader<Req, Resp>(
        &self,
        request: Request<Req>,
    ) -> Result<Response<Resp>, Status>
    where
        Req: prost::Message,
        Resp: prost::Message + Default + Send + 'static,
    {
        if Self::is_already_forwarded(&request) {
            return Err(self.not_leader_status());
        }
        let channel = match self.leader_proxy.get_leader_channel().await {
            Ok(channel) => channel,
            Err(e) => {
                warn!("failed to forward to leader: {e}");
                return Err(self.not_leader_status());
            }
        };
        let path = rpc_path(&request).ok_or_else(|| {
            Status::internal("cannot forward a request with no recorded RPC path")
        })?;
        let identity = request
            .extensions()
            .get::<spur_core::auth::Identity>()
            .cloned();
        self.send_to_leader(
            channel,
            request.metadata(),
            request.get_ref(),
            identity,
            &path,
        )
        .await
    }

    /// Encode the body once, sign those exact bytes, and send them to the leader
    /// through [`PassthroughCodec`].
    async fn send_to_leader<Resp>(
        &self,
        channel: tonic::transport::Channel,
        orig_meta: &tonic::metadata::MetadataMap,
        message: &impl prost::Message,
        identity: Option<spur_core::auth::Identity>,
        path: &str,
    ) -> Result<Response<Resp>, Status>
    where
        Resp: prost::Message + Default + Send + 'static,
    {
        let mut body = Vec::new();
        message
            .encode(&mut body)
            .map_err(|e| Status::internal(format!("encode forwarded request: {e}")))?;
        let body = bytes::Bytes::from(body);
        let digest = spur_core::native_peer::request_digest(&body);
        let rpc_path = http::uri::PathAndQuery::try_from(path)
            .map_err(|e| Status::internal(format!("invalid RPC path: {e}")))?;

        // Retry once, but only for the pre-handler integrity DataLoss the leader
        // raises (FORWARDED_INTEGRITY_FAILURE): that rejection precedes any propose,
        // so a resend cannot apply a write twice. A DataLoss from any other source
        // may be post-propose, so it is returned as-is. The metadata — and its
        // envelope nonce — is rebuilt each attempt, or the leader's replay cache
        // would reject the retry as a duplicate.
        let mut channel = channel;
        let mut attempt = 0u8;
        loop {
            let meta = Self::forwarded_metadata_for(orig_meta, identity.as_ref(), digest, path)?;
            let fwd = Request::from_parts(meta, http::Extensions::default(), body.clone());
            let mut grpc = tonic::client::Grpc::new(channel.clone())
                .max_decoding_message_size(spur_proto::MAX_GRPC_MESSAGE_SIZE)
                .max_encoding_message_size(spur_proto::MAX_GRPC_REQUEST_SIZE);
            grpc.ready()
                .await
                .map_err(|e| Status::unavailable(format!("leader connection not ready: {e}")))?;
            match grpc
                .unary(fwd, rpc_path.clone(), PassthroughCodec::<Resp>::new())
                .await
            {
                Err(status)
                    if status.code() == Code::DataLoss
                        && attempt == 0
                        && status
                            .message()
                            .contains(spur_core::native_peer::FORWARDED_INTEGRITY_FAILURE) =>
                {
                    warn!("leader reported a corrupted forwarded body; retrying on a fresh connection");
                    channel = self.leader_proxy.dial_leader().await?;
                    attempt += 1;
                }
                result => return result,
            }
        }
    }

    /// Capabilities to advertise on `Ping`: a follower must not out-advertise the leader it
    /// forwards SubmitJob/RunStep to, or the leader silently drops fields it doesn't know yet.
    /// The leader, and an already-forwarded probe (this method's own query below), answer own.
    async fn ping_capabilities<T>(&self, request: &Request<T>) -> Vec<String> {
        let own = Self::own_capabilities();
        if self.raft.is_leader() || Self::is_already_forwarded(request) {
            return own;
        }
        match self.leader_capabilities().await {
            Ok(leader) => narrow_to_leader_capabilities(own, &leader),
            Err(e) => {
                debug!("no leader capabilities for Ping, advertising none: {e}");
                Vec::new()
            }
        }
    }

    // srun refuses step flags, sbatch/salloc/srun refuse per-GPU job options,
    // and scontrol refuses reservation partitions, against a controller that
    // lacks these.
    fn own_capabilities() -> Vec<String> {
        vec![
            spur_core::node::CAP_STEP_RESOURCES.to_string(),
            spur_core::node::CAP_PER_GPU_OPTIONS.to_string(),
            spur_core::node::CAP_RESERVATION_PARTITION.to_string(),
            spur_core::node::CAP_K8S_JOB_CLUSTER.to_string(),
        ]
    }

    /// A bounded `Ping` to the leader over the same channel [`Self::forward_to_leader`]
    /// uses, marked already-forwarded so the far side (the leader, or a stale cached
    /// "leader" that has since lost the role) answers its own capabilities rather than
    /// forwarding again. The timeout wraps channel acquisition too, not just the ping
    /// call: `get_leader_channel` has no bound of its own, so a dial that hangs (leader
    /// gone unreachable mid-term) would otherwise block every other caller behind its
    /// `cached_channel` mutex until the OS connect timeout, not this one.
    async fn leader_capabilities(&self) -> Result<Vec<String>, Status> {
        let timeout =
            std::time::Duration::from_secs(spur_core::config::LEADER_CAPABILITY_PROBE_TIMEOUT_SECS);
        let probe = async {
            let channel = self.leader_proxy.get_leader_channel().await?;
            let mut client = spur_proto::controller_client(channel);
            let mut request = Request::new(());
            *request.metadata_mut() = Self::forwarded_metadata();
            client.ping(request).await
        };
        let response = tokio::time::timeout(timeout, probe)
            .await
            .map_err(|_| Status::deadline_exceeded("leader probe timed out"))??;
        Ok(response.into_inner().capabilities)
    }

    // Claims the right to fence an incomplete cohort past its grace period.
    // Checking expiry and marking "fencing" happen under one lock hold so two
    // concurrent reports past grace can't both proceed to fence the same run.
    async fn claim_stepd_recovery_fence(&self, job_id: u32, run_attempt: u32) -> bool {
        let mut incomplete = self.incomplete_stepd_recoveries.lock().await;
        // A cohort whose reporter stops retrying is never cleared by the normal
        // path; sweep entries stuck well past the grace period so this map
        // can't grow without bound.
        incomplete.retain(|_, state| match state {
            StepdRecoveryCohortState::Tracking(first_seen)
            | StepdRecoveryCohortState::Fencing(first_seen) => {
                first_seen.elapsed() < STEPD_RECOVERY_COHORT_GRACE * 10
            }
        });
        let key = (job_id, run_attempt);
        match incomplete.get(&key) {
            Some(StepdRecoveryCohortState::Fencing(_)) => false,
            Some(StepdRecoveryCohortState::Tracking(first_seen)) => {
                if first_seen.elapsed() >= STEPD_RECOVERY_COHORT_GRACE {
                    incomplete.insert(
                        key,
                        StepdRecoveryCohortState::Fencing(std::time::Instant::now()),
                    );
                    true
                } else {
                    false
                }
            }
            None => {
                incomplete.insert(
                    key,
                    StepdRecoveryCohortState::Tracking(std::time::Instant::now()),
                );
                false
            }
        }
    }

    async fn clear_stepd_recovery_cohort(&self, job_id: u32, run_attempt: u32) {
        self.incomplete_stepd_recoveries
            .lock()
            .await
            .remove(&(job_id, run_attempt));
    }

    async fn probe_stepd_recovery(
        &self,
        hostname: &str,
        job_id: u32,
        run_attempt: u32,
        step_id: u32,
    ) -> Result<StepdRecoveryProbe, Status> {
        let Some(job) = self.cluster.get_job(job_id) else {
            return Ok(StepdRecoveryProbe::Stale);
        };
        if !job.state.is_active() || job.run_attempt != run_attempt {
            return Ok(StepdRecoveryProbe::Stale);
        }
        if !job.allocated_nodes.iter().any(|node| node == hostname) {
            return Err(Status::permission_denied(
                "runtime recovery reporter is not allocated to this job",
            ));
        }

        // Only the step that owns the job's lifetime spans the whole
        // allocation; anything else may run on a node subset.
        if !spur_core::step::owns_job_lifetime(step_id) {
            return Ok(StepdRecoveryProbe::Retained);
        }

        // A node that already reported its part of a victim's grace has no
        // supervisor left to answer, which is not a lost cohort.
        let expected_nodes = job.running_nodes();
        let mut missing = Vec::new();
        let mut set = tokio::task::JoinSet::new();
        let mut handle_to_node = HashMap::new();
        for node_name in &expected_nodes {
            let Some(node) = self.cluster.get_node(node_name) else {
                missing.push(node_name.clone());
                continue;
            };
            let endpoint = match node_comm_http_url(&node, node_name) {
                Ok(endpoint) => endpoint,
                Err(_) => {
                    missing.push(node_name.clone());
                    continue;
                }
            };
            let node_name = node_name.clone();
            let probed_node = node_name.clone();
            let handle = set.spawn(async move {
                // `None` for a node that could not answer: failing to ask is not
                // evidence the supervisor died, and fencing on it requeues a
                // healthy job. Only a node that answers counts against the cohort.
                match crate::agent_client::connect(endpoint).await {
                    Ok(mut client) => client
                        .probe_stepd(StepdProbeRequest {
                            job_id,
                            run_attempt,
                            step_id,
                        })
                        .await
                        .map(|response| Some(response.into_inner().active))
                        .unwrap_or_else(|error| {
                            warn!(job_id, run_attempt, node = %probed_node, %error, "runtime recovery probe RPC failed");
                            None
                        }),
                    Err(error) => {
                        warn!(job_id, run_attempt, node = %probed_node, %error, "runtime recovery probe failed to connect to agent");
                        None
                    }
                }
            });
            handle_to_node.insert(handle.id(), node_name);
        }
        while let Some(result) = set.join_next_with_id().await {
            match result {
                Ok((id, Some(false))) => {
                    if let Some(node_name) = handle_to_node.remove(&id) {
                        missing.push(node_name);
                    }
                }
                // A node that answered "alive", or one that could not answer at
                // all: neither is grounds for tearing the job down.
                Ok(_) => {}
                Err(error) => {
                    warn!(job_id, run_attempt, %error, "runtime recovery probe task failed");
                    handle_to_node.remove(&error.id());
                }
            }
        }

        if missing.is_empty() {
            return Ok(StepdRecoveryProbe::Retained);
        }
        Ok(StepdRecoveryProbe::Incomplete {
            expected_nodes,
            missing,
        })
    }

    async fn fence_stepd_recovery(
        &self,
        job_id: u32,
        run_attempt: u32,
    ) -> Result<StepdFenceOutcome, Status> {
        let Some(job) = self.cluster.get_job(job_id) else {
            return Ok(StepdFenceOutcome::Stale);
        };
        if job.run_attempt != run_attempt {
            return Ok(StepdFenceOutcome::Stale);
        }
        // preempt_job only acts on a running job, so declining is the honest
        // answer here; erroring would just be retried by the reporter forever.
        match job.state {
            spur_core::job::JobState::Running => {}
            state if state.is_active() => {
                warn!(
                    job_id,
                    ?state,
                    "declining to fence a job that is not running"
                );
                return Ok(StepdFenceOutcome::DeclinedAlive);
            }
            _ => return Ok(StepdFenceOutcome::Stale),
        }
        match self.cluster.preempt_job(
            job_id,
            run_attempt,
            spur_core::partition::PreemptMode::Requeue,
        ) {
            Ok(crate::cluster::PreemptOutcome::Killed) => {
                crate::scheduler_loop::send_cancel_to_agents(&self.cluster, &job, 0).await;
                Ok(StepdFenceOutcome::Fenced)
            }
            Ok(crate::cluster::PreemptOutcome::Suspended) => Err(Status::internal(
                "runtime recovery fence suspended instead of requeuing the job",
            )),
            Err(error) => Err(Status::internal(format!(
                "failed to fence incomplete runtime recovery: {error}"
            ))),
        }
    }

    /// The message must stay empty: the agent re-reports every two seconds for as
    /// long as a retained response carries one, and no retry can resolve this.
    fn retain_live_run() -> StepdRecoveryResponse {
        StepdRecoveryResponse {
            retained: true,
            fenced: false,
            message: String::new(),
        }
    }

    fn authorize_stepd_recovery_report(
        &self,
        hostname: &str,
        node_token: &str,
    ) -> Result<StepdReporter, Status> {
        // Without a signing key there is nothing to verify the node against, so
        // the report is taken on trust rather than dropping a live supervisor.
        if !self.node_identity_key_configured && crate::native_keys::node_signer().is_none() {
            warn!(
                hostname,
                "accepting unverified stepd recovery ([auth] jwt_key unset); \
                 set jwt_key to have the node prove its identity"
            );
            return Ok(StepdReporter::Unproven);
        }
        if hostname.is_empty() {
            return Err(Status::invalid_argument("hostname required"));
        }
        if node_token.is_empty() {
            // Only token admission issues a node credential, so only there does its
            // absence mean a bad caller rather than a normally-registered agent.
            if matches!(
                self.cluster.config().admission.mode,
                spur_core::config::AdmissionMode::Token
            ) {
                return Err(Status::unauthenticated("node token required"));
            }
            warn!(
                hostname,
                "accepting unverified stepd recovery (admission.mode = open); \
                 set admission.mode = \"token\" to have the node prove its identity"
            );
            return Ok(StepdReporter::Unproven);
        }
        self.verify_issued_node_token(hostname, node_token)?;
        if self.cluster.get_node(hostname).is_none() {
            return Err(Status::not_found(format!(
                "node {hostname} is not registered"
            )));
        }
        Ok(StepdReporter::Proven)
    }

    // Fencing requeues a job and cancels it cluster-wide, so it is reserved for a
    // reporter that proved its node identity at admission.
    fn refuse_unproven_fence(&self, job_id: u32, run_attempt: u32, hostname: &str) {
        warn!(
            job_id,
            run_attempt,
            node = %hostname,
            "not fencing an incomplete runtime recovery reported by an unproven node; \
             set admission.mode = \"token\" so a node proves its identity before it can fence"
        );
    }

    /// Stop the nodes still running a job after one of its nodes reported (see
    /// `stragglers_after_report`), in the background.
    fn stop_remaining_nodes(
        &self,
        job_id: u32,
        result: &crate::cluster::NodeCompleteResult,
        reporting_node: &str,
    ) {
        if let Some(stop) = remaining_nodes_stop(&self.cluster, job_id, result, reporting_node) {
            tokio::spawn(stop);
        }
    }

    /// Send a cancel to a node still holding a run the controller no longer
    /// believes belongs to it there (see `is_reclaimable`). Best-effort.
    fn reclaim_stale_agent_jobs(&self, node: &str, stale: Vec<RunningJobStatus>) {
        if stale.is_empty() {
            return;
        }
        tokio::spawn(cancel_stale_runs(
            self.cluster.clone(),
            node.to_string(),
            stale,
        ));
    }

    /// Feed a node's heartbeat-reported k0s status into the metric accumulator.
    fn record_k0s_node_status(&self, node: &str, status: &spur_proto::proto::K0sNodeStatus) {
        let cluster = self.cluster.config().cluster_name.clone();
        let metrics = self.cluster.k8s_metrics();
        metrics.set_node_up(&cluster, node, status.unit_active);
        metrics.set_node_restart_total(&cluster, node, status.restart_count);
        if status.install_duration_seconds > 0.0 {
            metrics.observe_node_install_duration(&cluster, node, status.install_duration_seconds);
        }
    }

    /// Ordinary reads use forwarding only for best-effort freshness. Skipping
    /// already-forwarded requests avoids loops between non-leaders.
    fn read_should_forward<T>(&self, request: &Request<T>) -> bool {
        read_forwarding_policy(
            self.raft.is_leader(),
            request.metadata().get(FORWARDED_HEADER).is_some(),
        )
    }

    /// Whether a read should hop to the leader. The forwarded body digest, if any,
    /// was already verified in `auth_middleware` against the received wire bytes.
    fn prepare_read<T: prost::Message>(&self, request: &Request<T>) -> bool {
        self.read_should_forward(request)
    }

    /// Best-effort forward of a read to the leader: `Some(payload)` forwards
    /// (clone lazily via `forward.then(|| ...)`), `None` serves local state. Any
    /// forward error is swallowed to local — safe only while read handlers return
    /// Ok/NotFound; a handler with a real error (e.g. InvalidArgument) masks it.
    ///
    /// `path` is the RPC method path, signed into the envelope so the leader's action
    /// check accepts it. It must be captured before `into_inner`, since it lives in the
    /// request extensions; `None` (no recorded path) serves locally.
    async fn forward_read<Req, Resp>(
        &self,
        meta: tonic::metadata::MetadataMap,
        payload: Option<Req>,
        identity: Option<spur_core::auth::Identity>,
        path: Option<String>,
    ) -> Option<Response<Resp>>
    where
        Req: prost::Message,
        Resp: prost::Message + Default + Send + 'static,
    {
        let payload = payload?;
        let path = path?;
        let channel = self.leader_proxy.get_leader_channel().await.ok()?;
        match self
            .send_to_leader::<Resp>(channel, &meta, &payload, identity, &path)
            .await
        {
            Ok(resp) => Some(resp),
            Err(e) => {
                warn!("forwarding {path} to leader failed, serving locally: {e}");
                None
            }
        }
    }

    fn not_leader_status(&self) -> Status {
        let mut status = Status::unavailable("not the Raft leader");
        if let Some(leader_id) = self.raft.current_leader() {
            if let Some(addr) = self.leader_proxy.client_addr(leader_id) {
                if let Ok(val) = addr.parse::<MetadataValue<tonic::metadata::Ascii>>() {
                    status.metadata_mut().insert(LEADER_HEADER, val);
                }
            }
        }
        status
    }

    fn forwarded_metadata() -> tonic::metadata::MetadataMap {
        let mut meta = tonic::metadata::MetadataMap::new();
        meta.insert(FORWARDED_HEADER, "true".parse().unwrap());
        meta
    }

    /// The verified identity for this request, if the auth layer authenticated one.
    ///
    /// `None` means the caller was not authenticated — which under `permissive` is allowed and the
    /// handler falls back to the client-asserted fields. Only [`crate::auth_middleware`] inserts
    /// this, so its presence always means "verified".
    fn verified_identity<T>(request: &Request<T>) -> Option<&spur_core::auth::Identity> {
        request.extensions().get::<spur_core::auth::Identity>()
    }

    /// Replace a client-asserted identity field with the authenticated one.
    ///
    /// Applied at handler entry so every downstream read of that field (ownership checks, admin
    /// checks, accounting attribution) sees the verified user without each call site having to know
    /// about authentication. A `None` identity leaves the field alone: that is an unauthenticated
    /// caller under `permissive`/`disabled`, and `required` never reaches a handler unauthenticated
    /// because the auth layer rejects first.
    fn authoritative_user(asserted: &mut String, identity: Option<&spur_core::auth::Identity>) {
        let Some(id) = identity else { return };
        if !asserted.is_empty() && *asserted != id.user {
            warn!(
                claimed = %asserted,
                authenticated = %id.user,
                "request asserted a different user than its credential; using the authenticated one"
            );
        }
        *asserted = id.user.clone();
    }

    /// Bind a submitted spec to the authenticated caller.
    ///
    /// Overwrites `user`/`uid`/`gid` from the verified identity rather than trusting what the client
    /// sent. JWT identities re-resolve uid/gid through NSS on this host (the token's uid is
    /// untrusted and it carries no gid). Native identities already carry mint-host uid/gid and
    /// must not be looked up again. Unauthenticated callers are left as-is so `permissive` keeps
    /// working; `required` never reaches here without an identity because the auth layer rejects first.
    fn bind_spec_to_identity(
        spec: &mut spur_core::job::JobSpec,
        identity: Option<&spur_core::auth::Identity>,
    ) -> Result<(), Status> {
        if let Some(id) = identity {
            if spec.user != id.user && !spec.user.is_empty() {
                warn!(
                    claimed = %spec.user,
                    authenticated = %id.user,
                    "job spec claimed a different user than the credential; using the authenticated one"
                );
            }
        }
        spur_core::auth::bind_job_spec(spec, identity).map_err(|e| {
            Status::failed_precondition(format!(
                "cannot resolve UNIX credentials for authenticated user: {e}"
            ))
        })
    }

    /// Overwrite wire identity fields from a verified native credential (uid/gid).
    fn authoritative_unix(
        uid: &mut u32,
        gid: Option<&mut u32>,
        identity: Option<&spur_core::auth::Identity>,
    ) {
        let Some(id) = identity.filter(|i| i.trusted_unix) else {
            return;
        };
        *uid = id.uid;
        if let Some(g) = gid {
            *g = id.gid;
        }
    }

    /// Whether the verified caller is an administrator: JWT `admin`, `[auth]
    /// cluster_admins` / NSS groups, uid-0 when enabled, or accounting Admin
    /// once the cache is loaded. Unauthenticated callers are not admin.
    fn caller_is_admin(&self, identity: Option<&spur_core::auth::Identity>) -> bool {
        self.caller_role(identity)
            .is_some_and(|r| r.administers_cluster())
    }

    fn k0s_caller_is_admin(
        &self,
        identity: Option<&spur_core::auth::Identity>,
        caller: &str,
    ) -> bool {
        k0s_admin_allowed(
            self.caller_is_admin(identity),
            identity.is_some(),
            self.cluster.association_cache(),
            caller,
        )
    }

    fn require_k0s_admin(
        &self,
        identity: Option<&spur_core::auth::Identity>,
        caller: &str,
        op: &str,
    ) -> Result<(), Status> {
        if self.k0s_caller_is_admin(identity, caller) {
            Ok(())
        } else {
            Err(Status::permission_denied(format!(
                "{op} requires cluster admin"
            )))
        }
    }

    /// `up`, `down` and `add-nodes` only record intent; the reconcile loop is what acts on it.
    fn require_k0s_reconcile(&self, op: &str) -> Result<(), Status> {
        if self.cluster.cluster_loops_started() {
            return Ok(());
        }
        Err(Status::failed_precondition(format!(
            "{op}: k0s management is not running on this controller ([cluster] enabled was false \
             when spurctld started); set it in spur.conf on every controller and restart spurctld"
        )))
    }

    fn caller_is_operator(&self, identity: Option<&spur_core::auth::Identity>) -> bool {
        identity_operates_jobs(&self.cluster, identity)
    }

    /// A cluster job's owner gets root on its nodes. Runs on the node that handles the
    /// write, after `bind_spec_to_identity`, so `spec.user` is the verified caller. It also sets
    /// `submit_grant_unverifiable` from the same single read, never from the client.
    async fn authorize_k8s_cluster_job(
        &self,
        spec: &mut spur_core::job::JobSpec,
        identity: Option<&spur_core::auth::Identity>,
    ) -> Result<(), Status> {
        if spec.k8s.is_none() {
            return Ok(());
        }
        let config = self.cluster.config();
        let auth = &config.auth;
        let cache = self.cluster.association_cache();
        let (groups, lookup_timed_out) = match identity {
            Some(id) if crate::k8s_submit::owner_groups_wanted(auth) => {
                let user = id.user.clone();
                // An NSS lookup can block on the network; keep it off the runtime threads and bound
                // it as the start path does, so a hung directory cannot stall the submit handler.
                let lookup = async {
                    tokio::task::spawn_blocking(move || {
                        crate::k8s_submit::lookup_owner_groups(&user)
                    })
                    .await
                    .unwrap_or_else(|e| Err(e.to_string()))
                };
                match tokio::time::timeout(
                    crate::scheduler_loop::OWNER_GROUP_LOOKUP_TIMEOUT,
                    lookup,
                )
                .await
                {
                    Ok(result) => (result, false),
                    Err(_) => (
                        Err("the owner's group lookup did not answer in time".into()),
                        true,
                    ),
                }
            }
            _ => (Ok(Vec::new()), false),
        };
        // Read before the level: a cache load landing in between can then only defer, never pair a
        // stale "none" level with readable=true.
        let accounting_readable = self.cluster.association_limits_readable();
        let grant = crate::k8s_submit::k8s_submit_grant(
            auth,
            crate::k8s_submit::SubmitInputs {
                caller: identity,
                owner: &spec.user,
                auth_disabled: auth.mode == spur_core::config::AuthMode::Disabled,
                accounting_level: identity.and_then(|id| cache.admin_level(&id.user)),
                accounting_readable,
                groups,
            },
        );
        if !grant.permitted {
            // A timed-out group lookup never grants (and never flags the grant), but it is transient:
            // the caller may be granted by a group once the directory answers, so ask for a retry
            // rather than denying permanently.
            if lookup_timed_out {
                return Err(Status::unavailable(
                    "checking the owner's group membership timed out; retry the cluster job submit",
                ));
            }
            return Err(Status::permission_denied(
                "Kubernetes cluster jobs require a verified Operator or Administrator identity \
                 (or [auth] mode = \"disabled\")",
            ));
        }
        if let Some(k8s) = spec.k8s.as_mut() {
            k8s.submit_grant_unverifiable = grant.unverifiable;
        }
        Ok(())
    }

    /// Who may cancel a job they do not own.
    ///
    /// Verified Operators/Administrators always may. The k8s operator talks to
    /// spurctld with no bearer and `CancelJobRequest.user = ""`; that pair is the
    /// in-cluster daemon, not an anonymous REST caller (REST cancel requires a
    /// Bearer before it reaches `ClusterManager`). A named unauthenticated user
    /// is still an ordinary owner check — `"root"` is not special.
    fn caller_may_cancel_unowned(
        &self,
        identity: Option<&spur_core::auth::Identity>,
        user: &str,
    ) -> bool {
        self.caller_is_operator(identity) || is_daemon_caller(identity, user)
    }

    fn caller_role(
        &self,
        identity: Option<&spur_core::auth::Identity>,
    ) -> Option<spur_core::rbac::Role> {
        identity_role(&self.cluster, identity)
    }

    /// Split out so the audit layer records the outcome uniformly, including
    /// `invalid_argument` parse failures that occur before the cluster call.
    fn build_and_create_reservation(&self, req: CreateReservationRequest) -> Result<(), Status> {
        let start_time = if req.start_time.is_empty() || req.start_time.eq_ignore_ascii_case("now")
        {
            Utc::now()
        } else {
            req.start_time
                .parse::<DateTime<Utc>>()
                .map_err(|e| Status::invalid_argument(format!("invalid start_time: {}", e)))?
        };
        let end_time = start_time + chrono::Duration::minutes(req.duration_minutes as i64);
        let flags = spur_core::reservation::ReservationFlags::parse_list(&req.flags)
            .map_err(Status::invalid_argument)?;
        let partition = Some(req.partition.trim().to_string()).filter(|p| !p.is_empty());
        let reservation = Reservation {
            name: req.name,
            start_time,
            end_time,
            nodes: req.nodes,
            accounts: req.accounts,
            users: req.users,
            flags,
            owner: req.user,
            partition,
        };
        self.cluster
            .create_reservation(reservation)
            .map_err(reservation_rpc_status)
    }

    /// Rejects an identified non-admin from a cluster-tenancy mutation (partitions, node placement,
    /// tokens); anonymous is allowed, matching `caller_is_privileged`. Call as a prologue, before
    /// `into_inner`. Reservations use the stricter [`Self::require_reservation_manager`].
    fn require_admin<T>(&self, request: &Request<T>, op: &str) -> Result<(), Status> {
        if self.caller_is_privileged(Self::verified_identity(request)) {
            Ok(())
        } else {
            spur_core::native_metrics::inc_role_deny();
            tracing::warn!(op, "rbac denied: cluster administrator required");
            Err(Status::permission_denied(format!(
                "{op} requires cluster admin"
            )))
        }
    }

    /// Whether a caller is exempt from the non-admin restrictions (the priority ceiling): an admin,
    /// or a caller with no verified identity. The latter keeps the pre-auth behaviour — `disabled`,
    /// or `permissive` with no credential, trusts the client — so restricting it would break no-auth
    /// deployments. `required` never reaches here without an identity, so real users are still bound.
    fn caller_is_privileged(&self, identity: Option<&spur_core::auth::Identity>) -> bool {
        identity.is_none() || self.caller_is_admin(identity)
    }

    /// Reads the Raft core state, not the metrics: openraft answers a membership
    /// write before it publishes the new metrics, so the metrics can still show
    /// the membership from before the last change.
    async fn current_membership(&self) -> Result<openraft::Membership<u64, BasicNode>, Status> {
        self.raft
            .raft
            .with_raft_state(|st| st.membership_state.effective().membership().clone())
            .await
            .map_err(|e| Status::unavailable(format!("read raft membership: {e}")))
    }

    /// Ask every voter except this node for `ClusterProbe`.
    async fn probe_other_voters(
        &self,
        membership: &openraft::Membership<u64, BasicNode>,
    ) -> Vec<(u64, String, crate::raft::ProbeSupport)> {
        let voters: Vec<(u64, String)> = membership
            .voter_ids()
            .filter(|id| *id != self.raft.node_id)
            .filter_map(|id| membership.get_node(&id).map(|n| (id, n.addr.clone())))
            .collect();
        let mut answers = Vec::with_capacity(voters.len());
        for (id, addr) in voters {
            let support = crate::raft::probe_support(&addr).await;
            answers.push((id, addr, support));
        }
        answers
    }

    /// Refuse a promote unless every other voter answers `ClusterProbe`. A voter
    /// on a build without it cannot reach a node that only the replicated
    /// membership names, so it would fall out of the cluster as soon as it became
    /// leader. A voter that does not answer at all may be dead, and a promote
    /// would then widen a quorum that already counts a member which is gone.
    async fn refuse_promote_unless_every_voter_answers(
        &self,
        membership: &openraft::Membership<u64, BasicNode>,
    ) -> Result<(), Status> {
        for (id, addr, support) in self.probe_other_voters(membership).await {
            voter_probe_ruling(id, &addr, support)?;
        }
        Ok(())
    }

    /// Refuse to remove a voter unless the voters that answer, this node
    /// included, are a majority of the voters before and after the change. The
    /// change commits through a joint configuration that needs both majorities,
    /// so without them it stalls every write until the missing voters return.
    async fn refuse_remove_without_a_quorum(
        &self,
        membership: &openraft::Membership<u64, BasicNode>,
        node_id: u64,
    ) -> Result<(), Status> {
        let mut answering = std::collections::BTreeSet::from([self.raft.node_id]);
        for (id, _, support) in self.probe_other_voters(membership).await {
            if support != crate::raft::ProbeSupport::Unreachable {
                answering.insert(id);
            }
        }
        let voters = membership.voter_ids().collect();
        remove_quorum_ruling(&voters, node_id, &answering)
    }

    /// The raft membership writes hand the replicated log to an address the
    /// caller names, so a user name the client asserts is not enough: the caller
    /// needs a verified credential in every auth mode, also under `permissive`.
    async fn require_membership_operator(
        &self,
        user: &str,
        identity: Option<&spur_core::auth::Identity>,
    ) -> Result<(), Status> {
        if identity.is_none() {
            return Err(Status::unauthenticated(
                "changing the raft membership needs a verified credential (a JWT from \
                 `spur token user` or a native credential); the controller does not trust \
                 a user name that the client sends",
            ));
        }
        self.require_operator(user, identity, "change raft membership")
            .await
    }

    /// Reservations are managed by the strict operator bar.
    async fn require_reservation_manager(
        &self,
        user: &str,
        identity: Option<&spur_core::auth::Identity>,
    ) -> Result<(), Status> {
        self.require_operator(user, identity, "manage reservations")
            .await
    }

    /// Stricter form of [`Self::require_admin`]: the admin bar, or the
    /// root-or-`sudo`/`wheel` rule the CLI states, resolved from the caller's name on this host.
    /// `require_admin` alone would be inert under the default `permissive` mode, since it waves an
    /// unidentified caller through, and would deny a `sudo`/`wheel` operator under `required`.
    async fn require_operator(
        &self,
        user: &str,
        identity: Option<&spur_core::auth::Identity>,
        action: &str,
    ) -> Result<(), Status> {
        // Skipping the lookup for a verified admin keeps a credential working on a controller that
        // shares no user directory with the login nodes and cannot resolve the name at all.
        if self.caller_is_admin(identity) || self.caller_is_operator(identity) {
            return Ok(());
        }
        // NSS can reach sssd/LDAP over the network, so it must not run on a runtime worker.
        let owned = user.to_string();
        let privileged = tokio::task::spawn_blocking(move || {
            spur_core::privilege::named_user_is_privileged(&owned)
        })
        .await
        .map_err(|e| Status::internal(format!("privilege lookup failed: {e}")))?;
        operator_ruling(user, action, privileged)
    }

    /// Clamp a non-privileged caller's base priority to `[scheduler] max_user_priority`, mirroring
    /// Slurm's operator-only priority raising (an ordinary user may only lower it). Clamped down, not
    /// rejected, so a fat-fingered `--priority` still runs. Privileged callers and an unset priority
    /// are untouched. Returns a warning string; `submit_job` surfaces it in the response, and
    /// `update_job` logs it (UpdateJob has no response field). Operates on the raw `Option<u32>` so
    /// submit and `scontrol update` share one policy — the ceiling can't be dodged by boosting later.
    fn clamp_priority(
        priority: &mut Option<u32>,
        caller_is_privileged: bool,
        max_user_priority: u32,
    ) -> Option<String> {
        if caller_is_privileged {
            return None;
        }
        match *priority {
            Some(p) if p > max_user_priority => {
                *priority = Some(max_user_priority);
                Some(format!(
                    "requested priority {p} exceeds the non-admin ceiling {max_user_priority}; \
                     clamped to {max_user_priority} (raising priority is operator-only)"
                ))
            }
            _ => None,
        }
    }

    /// Identified Users cannot fetch another tenant's job once `jobs` is private
    /// (same scope as `get_jobs`). Operators, Administrators, unauthenticated
    /// callers, and everyone when `jobs` is not private see every job in full.
    fn caller_may_see_job(
        &self,
        owner: &str,
        identity: Option<&spur_core::auth::Identity>,
    ) -> bool {
        job_read_scope(&self.cluster, identity).permits(owner)
    }

    async fn job_cluster_status(
        &self,
        job_id: u32,
        name: &str,
        identity: Option<&spur_core::auth::Identity>,
    ) -> Result<Response<ClusterStatusResponse>, Status> {
        let job = find_cluster_job(&self.cluster, job_id, name)?;
        if !self.caller_may_see_job(&job.spec.user, identity) {
            return Err(cluster_not_found(job_id, name));
        }
        let record = job_cluster_record(&self.cluster, &job)?;
        let nodes = crate::cluster_k8s::live_job_node_statuses(&self.cluster, job.job_id).await;
        let control_plane_nodes = record.state.controllers();
        Ok(Response::new(ClusterStatusResponse {
            phase: crate::cluster_k8s::phase_str(record.state.phase),
            control_plane_node: control_plane_nodes.first().cloned().unwrap_or_default(),
            control_plane_nodes,
            member_nodes: record.state.member_nodes,
            nodes,
        }))
    }

    /// The admin kubeconfig of a job's cluster. The audit row records only who asked for which
    /// cluster, never the credential.
    async fn job_cluster_kubeconfig(
        &self,
        req: &ClusterKubeconfigRequest,
        identity: Option<&spur_core::auth::Identity>,
        is_admin: bool,
        audit: &Option<std::sync::Arc<crate::audit::AuditSlot>>,
    ) -> Result<Response<ClusterKubeconfigResponse>, Status> {
        if !req.user.is_empty() {
            return Err(Status::invalid_argument(
                "a job's cluster has no scoped kubeconfig; omit the user",
            ));
        }
        let job = find_cluster_job(&self.cluster, req.job_id, &req.cluster_name)?;
        annotate(
            audit,
            Annotation::new(
                &job.spec.user,
                txn::requested(&[
                    ("job_id", Some(job.job_id.into())),
                    (
                        "cluster_name",
                        (!req.cluster_name.is_empty()).then(|| req.cluster_name.clone().into()),
                    ),
                ]),
            )
            .asserted_actor(&req.caller),
        );
        if !self.caller_may_see_job(&job.spec.user, identity) {
            return Err(cluster_not_found(req.job_id, &req.cluster_name));
        }
        authorize_job_kubeconfig(&JobKubeconfigAsk {
            owner: &job.spec.user,
            caller: &req.caller,
            is_admin,
            verified: identity.is_some(),
            unverified_allowed: self.cluster.config().cluster.allow_admin_kubeconfig,
        })?;
        let record = job_cluster_record(&self.cluster, &job)?;
        if record.state.phase == spur_core::k0s::K0sPhase::Down {
            return Err(Status::failed_precondition(format!(
                "the cluster of job {} is being torn down",
                job.job_id
            )));
        }
        let fetched = tokio::time::timeout(
            crate::k8s_job_lifecycle::KUBECONFIG_FETCH_TIMEOUT,
            crate::cluster_k8s::fetch_admin_kubeconfig(
                &self.cluster,
                crate::cluster_k8s::ClusterKey::Job(job.job_id),
            ),
        )
        .await;
        let kubeconfig = match fetched {
            Ok(Ok(kubeconfig)) => kubeconfig,
            Ok(Err(e)) => {
                return Err(Status::unavailable(format!(
                    "the cluster is still coming up or its control plane is unreachable: {e}"
                )));
            }
            Err(_) => {
                return Err(Status::unavailable(
                    "the cluster is still coming up: fetching its kubeconfig timed out",
                ));
            }
        };
        let host = crate::k8s_job_lifecycle::cluster_api_host(&self.cluster, &record);
        Ok(Response::new(ClusterKubeconfigResponse {
            kubeconfig: crate::k8s_job_lifecycle::reachable_kubeconfig(&kubeconfig, &host),
        }))
    }

    fn scoped_job_info(
        &self,
        job: &spur_core::job::Job,
        identity: Option<&spur_core::auth::Identity>,
    ) -> Option<JobInfo> {
        if !self.caller_may_see_job(&job.spec.user, identity) {
            return None;
        }
        let mut info = job_to_proto(job);
        annotate_jobs_with_planned_reservations(std::slice::from_mut(&mut info), &self.cluster);
        annotate_jobs_with_clusters(std::slice::from_mut(&mut info), &self.cluster);
        if !self.caller_may_see_actors(identity) {
            hide_actors(&mut info);
        }
        Some(info)
    }

    /// The audience that may see who acted on a job: the same one the audit
    /// log's read gate admits, anonymous included.
    fn caller_may_see_actors(&self, identity: Option<&spur_core::auth::Identity>) -> bool {
        identity.is_none() || self.caller_is_operator(identity)
    }

    /// Forwarding metadata that carries the caller's credential through to the leader.
    ///
    /// The leader is what authorizes the request, so it must see the ORIGINAL caller — not the
    /// forwarding follower. Building a fresh metadata map (as `forwarded_metadata` does) drops the
    /// `authorization` header, which would make every forwarded call anonymous and break auth the
    /// moment HA is enabled.
    fn forwarded_metadata_preserving(
        orig: &tonic::metadata::MetadataMap,
    ) -> tonic::metadata::MetadataMap {
        let mut meta = Self::forwarded_metadata();
        if let Some(auth) = orig.get(http::header::AUTHORIZATION.as_str()) {
            meta.insert(http::header::AUTHORIZATION.as_str(), auth.clone());
        }
        meta
    }

    fn forwarded_metadata_for(
        orig: &tonic::metadata::MetadataMap,
        identity: Option<&spur_core::auth::Identity>,
        digest: [u8; 32],
        action: &str,
    ) -> Result<tonic::metadata::MetadataMap, Status> {
        let peer = crate::native_keys::peer();
        // Sent on every forwarded request, in every auth mode, so the leader can
        // catch a body corrupted on the hop before any handler decodes it.
        let digest_header = Self::hex_lower(&digest)
            .parse::<tonic::metadata::MetadataValue<tonic::metadata::Ascii>>()
            .map_err(|e| Status::internal(format!("encode forwarded digest header: {e}")))?;
        match forward_auth_decision(peer.is_some(), identity) {
            // Native plugin with a verified identity: sign an envelope. A failure
            // here must NOT degrade to an unsigned forward, which would silently
            // drop the caller's identity; surface it so the request fails closed.
            ForwardAuth::Envelope(id) => {
                let peer = peer.expect("peer present when the decision is Envelope");
                let now = spur_core::native_mint::unix_now().unwrap_or(0);
                let (dest, term) = crate::native_keys::leader_and_term();
                let token = peer
                    .sign(id, dest, term, action, digest, now)
                    .map_err(|e| {
                        warn!("failed to sign forwarded identity envelope: {e}");
                        Status::unavailable("failed to sign forwarded identity envelope")
                    })?;
                let value = token
                    .parse::<tonic::metadata::MetadataValue<tonic::metadata::Ascii>>()
                    .map_err(|e| {
                        warn!("forwarded identity envelope is not a valid header value: {e}");
                        Status::internal("failed to encode forwarded identity envelope")
                    })?;
                let mut meta = Self::forwarded_metadata();
                meta.insert(spur_core::native_peer::IDENTITY_HEADER, value);
                meta.insert(
                    spur_core::native_peer::FORWARDED_DIGEST_HEADER,
                    digest_header,
                );
                Ok(meta)
            }
            // Anonymous caller (permissive/disabled), or the JWT plugin (no peer
            // keys): forward without an envelope, preserving any Authorization
            // header so the leader authorizes the original caller.
            ForwardAuth::Preserve => {
                let mut meta = Self::forwarded_metadata_preserving(orig);
                meta.insert(
                    spur_core::native_peer::FORWARDED_DIGEST_HEADER,
                    digest_header,
                );
                Ok(meta)
            }
        }
    }

    /// Lowercase hex of a byte slice, for an ASCII metadata header value.
    fn hex_lower(bytes: &[u8]) -> String {
        use std::fmt::Write;
        let mut s = String::with_capacity(bytes.len() * 2);
        for b in bytes {
            let _ = write!(s, "{b:02x}");
        }
        s
    }

    fn spawn_cancel_for_evicted(&self, evicted: &[crate::raft::JobFinalized]) {
        for fin in evicted {
            if let Some(job) = self.cluster.get_job(fin.job_id) {
                let cluster = self.cluster.clone();
                tokio::spawn(async move {
                    crate::scheduler_loop::send_cancel_to_agents(&cluster, &job, 9).await;
                });
            }
        }
    }

    /// Validate an admission token if token mode is enabled and mint a node
    /// credential proving this hostname's identity for later use (e.g. a
    /// stepd recovery report). Minting requires token-based admission: it is
    /// the only registration path that makes a caller *prove* an identity
    /// rather than merely assert a hostname, and stepd recovery's fencing
    /// action must not trust an unproven claim.
    fn validate_admission(&self, join_token: &str, hostname: &str) -> Result<String, Status> {
        use spur_core::config::AdmissionMode;

        // Open admission lets a caller assert any hostname, so a credential minted
        // there would attest nothing and still authorize a fence.
        if !matches!(self.cluster.config().admission.mode, AdmissionMode::Token) {
            return Ok(String::new());
        }

        if join_token.is_empty() {
            return Err(Status::unauthenticated("admission token required"));
        }

        let (token_id, secret) = spur_core::admission::parse_token(join_token)
            .map_err(|e| Status::permission_denied(e.to_string()))?;

        let token_store = self.cluster.get_tokens();
        spur_core::admission::validate_token(token_id, secret, &token_store)
            .map_err(|e| Status::permission_denied(e.to_string()))?;

        if !self.enforces_node_identity() {
            return Ok(String::new());
        }

        self.mint_node_token(hostname)
    }

    /// Whether node identity is attested at all. Both halves are required: token
    /// admission issues the credential, the signing key is what can verify it.
    fn enforces_node_identity(&self) -> bool {
        (self.node_identity_key_configured || crate::native_keys::node_signer().is_some())
            && matches!(
                self.cluster.config().admission.mode,
                spur_core::config::AdmissionMode::Token
            )
    }

    fn mint_node_token(&self, hostname: &str) -> Result<String, Status> {
        if let Some(signer) = crate::native_keys::node_signer() {
            let now = spur_core::native_mint::unix_now().unwrap_or(0);
            return signer
                .mint(hostname, now)
                .map_err(|e| Status::internal(e.to_string()));
        }
        spur_core::admission::generate_node_token(hostname, self.jwt_key.as_bytes())
            .map_err(|e| Status::internal(e.to_string()))
    }

    /// Gates on controller configuration, never on whether the request carried a
    /// token — keying it on the request would let any caller skip verification.
    fn verify_node_identity(&self, hostname: &str, node_token: &str) -> Result<(), Status> {
        if !self.enforces_node_identity() {
            return Ok(());
        }
        if node_token.is_empty() {
            return Err(Status::unauthenticated("node token required"));
        }
        self.verify_issued_node_token(hostname, node_token)
    }

    fn verify_issued_node_token(&self, hostname: &str, node_token: &str) -> Result<(), Status> {
        if let Some(signer) = crate::native_keys::node_signer() {
            let now = spur_core::native_mint::unix_now().unwrap_or(0);
            signer
                .verify(node_token, hostname, now)
                .map_err(|e| Status::unauthenticated(e.to_string()))?;
            return Ok(());
        }
        let identity = spur_core::admission::verify_node_token(node_token, self.jwt_key.as_bytes())
            .map_err(|e| Status::unauthenticated(e.to_string()))?;
        if identity.hostname != hostname {
            return Err(Status::permission_denied("node token hostname mismatch"));
        }
        Ok(())
    }

    /// A standalone `srun --pty` job ends when its shell does, without relying
    /// on a client that may be gone. A rejected report reads as handled, since
    /// spurd replays an error for its lifetime; a failed write is `Unavailable`,
    /// so the node keeps the report and replays it.
    fn finish_standalone_pty_on_report(&self, req: &ReportJobStatusRequest) -> Result<(), Status> {
        if req.reporting_node.is_empty() || req.step_id != Some(spur_core::step::STEP_INTERACTIVE) {
            return Ok(());
        }
        // Every session in a job shares the interactive step, so an agent too
        // old to name its session's own step leaves the job to its client.
        let Some(step_id) = req.pty_step_id else {
            return Ok(());
        };
        if self
            .verify_node_identity(&req.reporting_node, &req.node_token)
            .is_err()
        {
            warn!(
                job_id = req.job_id,
                node = %req.reporting_node,
                "interactive session report failed node identity; leaving the job to its client"
            );
            return Ok(());
        }
        let exit = crate::cluster::PtySessionExit {
            job_id: req.job_id,
            run_attempt: req.run_attempt,
            step_id,
            node: &req.reporting_node,
            exit_code: req.exit_code,
            signal: req.signal,
        };
        let outcome = self.cluster.finish_standalone_pty(exit).map_err(|e| {
            warn!(
                job_id = req.job_id,
                step_id,
                error = %e,
                "failed to record an interactive session's exit; the node will retry"
            );
            Status::unavailable(format!(
                "failed to record the exit of step {}.{step_id}: {e}",
                req.job_id
            ))
        })?;
        if let crate::cluster::PtyExitOutcome::JobFinished(job) = outcome {
            let cluster = self.cluster.clone();
            tokio::spawn(async move {
                crate::scheduler_loop::release_srun_allocation_on_agents(&cluster, &job).await;
            });
        }
        Ok(())
    }
}

/// Whether a runtime recovery report came from a node that proved its identity.
/// An unproven report may keep a job alive but never tear one down.
#[derive(Clone, Copy, Debug)]
enum StepdReporter {
    Proven,
    Unproven,
}

enum StepdRecoveryProbe {
    Stale,
    Retained,
    Incomplete {
        expected_nodes: Vec<String>,
        missing: Vec<String>,
    },
}

enum StepdFenceOutcome {
    Fenced,
    DeclinedAlive,
    Stale,
}

/// Resolve a user to the (namespace, ServiceAccount) its scoped kubeconfig must be bound to.
/// Fails closed if associations aren't loaded yet — the cache resolves fail-open, which would
/// otherwise mint an unscoped token — and rejects a user with no account.
fn resolve_user_namespace_sa(
    cache: &crate::association_cache::AssociationCache,
    user: &str,
) -> Result<(String, String), Status> {
    if !cache.is_loaded() {
        return Err(Status::unavailable(
            "associations not loaded yet; retry shortly",
        ));
    }
    let (account, _qos, _allowed_qos) = cache.resolve(user, None);
    let account = account.ok_or_else(|| {
        Status::not_found(format!("user '{user}' is not associated with any account"))
    })?;
    Ok((
        spur_core::quota_names::account_namespace(&account),
        spur_core::quota_names::user_service_account(user),
    ))
}

/// Whether `caller` may perform k0s cluster-admin ops when no verified identity
/// is present: `root` always, otherwise an accounting `Admin`. An empty caller
/// is NOT privileged. Fails closed when accounting is off (the cache reports no
/// admins), leaving only `root`.
///
/// Authenticated callers must use [`k0s_admin_allowed`] / `resolve_role` instead
/// of this string check, so `[auth] cluster_admins` cannot be ignored.
fn is_k0s_admin(cache: &crate::association_cache::AssociationCache, caller: &str) -> bool {
    caller == "root" || cache.is_admin(caller)
}

fn k0s_admin_allowed(
    resolved_admin: bool,
    has_identity: bool,
    cache: &crate::association_cache::AssociationCache,
    caller: &str,
) -> bool {
    resolved_admin || (!has_identity && is_k0s_admin(cache, caller))
}

/// A membership write can lose its race with an election: the route check passed,
/// then openraft rejected the write because leadership had already moved. That is
/// retryable, not an internal fault, so it must not reach the operator as one.
fn membership_write_status(
    op: &str,
    e: openraft::error::RaftError<u64, openraft::error::ClientWriteError<u64, openraft::BasicNode>>,
) -> Status {
    use openraft::error::{ChangeMembershipError, ClientWriteError, RaftError};

    let RaftError::APIError(api) = &e else {
        return Status::internal(format!("{op} failed: {e}"));
    };
    match api {
        ClientWriteError::ForwardToLeader(forward) => match forward.leader_id {
            Some(id) => Status::unavailable(format!(
                "{op}: leadership moved to node {id} while the request was in flight; run it again"
            )),
            None => Status::unavailable(format!(
                "{op}: leadership moved while the request was in flight and no leader is elected yet; run it again"
            )),
        },
        ClientWriteError::ChangeMembershipError(ChangeMembershipError::InProgress(_)) => {
            Status::unavailable(format!(
                "{op}: a membership change is in flight; run it again"
            ))
        }
        ClientWriteError::ChangeMembershipError(ChangeMembershipError::LearnerNotFound(e)) => {
            Status::failed_precondition(format!(
                "{op}: node {} is not a learner; add it as a learner first",
                e.node_id
            ))
        }
        ClientWriteError::ChangeMembershipError(ChangeMembershipError::EmptyMembership(e)) => {
            Status::failed_precondition(format!("{op}: {e}"))
        }
    }
}

/// Reject a Raft node id that cannot name a member.
fn validate_raft_node_id(node_id: u64) -> Result<u64, Status> {
    if node_id == 0 {
        return Err(Status::invalid_argument("node_id 0 is not a valid Raft id"));
    }
    Ok(node_id)
}

type ReplicationMap = std::collections::BTreeMap<u64, Option<openraft::LogId<u64>>>;

/// Highest log index the leader has replicated to `node_id`. `None` when the
/// leader has no figure yet, or when the answering node is not the leader.
fn matched_log_index(replication: &Option<ReplicationMap>, node_id: u64) -> Option<u64> {
    replication
        .as_ref()
        .and_then(|r| r.get(&node_id).copied().flatten())
        .map(|log_id| log_id.index)
}

/// [`matched_log_index`] for the wire, where -1 stands for unknown.
fn matched_index(replication: &Option<ReplicationMap>, node_id: u64) -> i64 {
    matched_log_index(replication, node_id).map_or(-1, |index| index as i64)
}

/// A promote is only for a learner: an id the membership does not hold gets the
/// same answer openraft would give, and an id that is already a voter must not
/// be reported as newly promoted.
fn promote_membership_ruling(
    membership: &openraft::Membership<u64, BasicNode>,
    node_id: u64,
) -> Result<(), Status> {
    if membership.get_node(&node_id).is_none() {
        return Err(Status::failed_precondition(format!(
            "promote to voter: node {node_id} is not a learner; add it as a learner first"
        )));
    }
    if membership.voter_ids().any(|id| id == node_id) {
        return Err(Status::already_exists(format!(
            "node {node_id} is already a voter"
        )));
    }
    Ok(())
}

/// The client API of a member, on the port every controller serves it on.
fn member_client_addr(
    membership: &openraft::Membership<u64, BasicNode>,
    node_id: u64,
) -> Option<String> {
    let raft_addr = &membership.get_node(&node_id)?.addr;
    let host = raft_addr
        .rsplit_once(':')
        .map_or(raft_addr.as_str(), |(h, _)| h);
    Some(format!("{host}:6817"))
}

/// A remove takes a voter or a learner. openraft has a variant for each, and
/// the voter one leaves a learner in place with an `Ok`, so the role decides.
fn remove_membership_change(
    membership: &openraft::Membership<u64, BasicNode>,
    node_id: u64,
) -> Result<openraft::ChangeMembers<u64, BasicNode>, Status> {
    if membership.get_node(&node_id).is_none() {
        return Err(Status::not_found(format!(
            "node {node_id} is not a member of the raft cluster"
        )));
    }
    if membership.voter_ids().any(|id| id == node_id) {
        return Ok(openraft::ChangeMembers::RemoveVoters([node_id].into()));
    }
    Ok(openraft::ChangeMembers::RemoveNodes([node_id].into()))
}

/// A learner joins the quorum only once it holds nearly the whole log. openraft
/// calls a member lagging past `threshold` a snapshot case; a voter in that
/// state can stall every write until it has caught up.
fn promote_lag_ruling(
    last_log_index: u64,
    matched: Option<u64>,
    threshold: u64,
) -> Result<(), Status> {
    let Some(matched) = matched else {
        return Err(Status::failed_precondition(format!(
            "the leader has not replicated anything to this learner yet (last_log_index \
             {last_log_index}); wait until `spur admin raft status` shows a MATCHED figure \
             and run it again"
        )));
    };
    let lag = last_log_index.saturating_sub(matched);
    if lag > threshold {
        return Err(Status::failed_precondition(format!(
            "learner is at log index {matched} while the leader is at {last_log_index}, \
             {lag} entries behind and more than the threshold of {threshold}; wait for it \
             to catch up and run it again"
        )));
    }
    Ok(())
}

/// What one voter's answer to `ClusterProbe` means for a promote.
fn voter_probe_ruling(
    id: u64,
    addr: &str,
    support: crate::raft::ProbeSupport,
) -> Result<(), Status> {
    use crate::raft::ProbeSupport;
    match support {
        ProbeSupport::Supported => Ok(()),
        ProbeSupport::Unimplemented => Err(Status::failed_precondition(format!(
            "voter {id} at {addr} runs a controller build that predates dynamic raft \
             membership and cannot reach a node added at runtime. Update every controller \
             before you promote a learner."
        ))),
        ProbeSupport::Unreachable => Err(Status::failed_precondition(format!(
            "voter {id} at {addr} did not answer; remove a dead voter before you promote"
        ))),
    }
}

/// See [`ControllerService::refuse_remove_without_a_quorum`]. `answering`
/// holds the voters that answered the probe, the leader included.
fn remove_quorum_ruling(
    voters: &std::collections::BTreeSet<u64>,
    node_id: u64,
    answering: &std::collections::BTreeSet<u64>,
) -> Result<(), Status> {
    let remaining: std::collections::BTreeSet<u64> =
        voters.iter().copied().filter(|id| *id != node_id).collect();
    if remaining.is_empty() {
        // openraft refuses an empty membership with its own message.
        return Ok(());
    }
    let has_majority =
        |set: &std::collections::BTreeSet<u64>| 2 * set.intersection(answering).count() > set.len();
    if has_majority(voters) && has_majority(&remaining) {
        return Ok(());
    }
    let silent: Vec<String> = voters.difference(answering).map(u64::to_string).collect();
    Err(Status::failed_precondition(format!(
        "voters {} did not answer. Without them the voters before and after removing node \
         {node_id} have no majority, so the change cannot commit and would stop every write \
         until they return. Bring them back first",
        silent.join(", ")
    )))
}

/// openraft waits until a membership change commits, which needs a majority of
/// the old and the new voters. Bound the wait so the caller is not held open
/// while voters are missing.
async fn bounded_membership_write<T>(
    op: &str,
    write: impl std::future::Future<
        Output = Result<
            T,
            openraft::error::RaftError<
                u64,
                openraft::error::ClientWriteError<u64, openraft::BasicNode>,
            >,
        >,
    >,
) -> Result<T, Status> {
    match tokio::time::timeout(MEMBERSHIP_WRITE_TIMEOUT, write).await {
        Ok(result) => result.map_err(|e| membership_write_status(op, e)),
        Err(_) => Err(Status::deadline_exceeded(format!(
            "{op}: the change did not commit within {}s. It can already be in the raft log \
             and take effect when enough voters answer; check `spur admin raft status`",
            MEMBERSHIP_WRITE_TIMEOUT.as_secs()
        ))),
    }
}

/// Ruling for a non-admin caller, split from the lookup so the policy is testable without the
/// host's user database. An error denies: a name the controller cannot resolve is a name it cannot
/// vouch for.
fn operator_ruling(
    user: &str,
    action: &str,
    privileged: Result<bool, spur_core::auth::AuthError>,
) -> Result<(), Status> {
    match privileged {
        Ok(true) => Ok(()),
        Ok(false) => Err(Status::permission_denied(format!(
            "user '{user}' may not {action}: {}",
            spur_core::privilege::PRIVILEGE_REQUIREMENT
        ))),
        Err(e) => Err(Status::permission_denied(format!(
            "cannot verify that '{user}' may {action} ({e}); this {}",
            spur_core::privilege::PRIVILEGE_REQUIREMENT
        ))),
    }
}

/// Twice the agent's own kill budget (the kill wait plus a 3 s reap). Past it, a
/// node still claiming the job missed the cancel rather than being mid-teardown.
pub(crate) fn cancel_reclaim_grace(kill_wait_secs: u32) -> chrono::Duration {
    chrono::Duration::seconds(2 * (kill_wait_secs as i64 + 3))
}

/// Whether `node` may release its reported run (never one newer than this controller applied): the
/// run is over, the job is active but no longer holds `node`, queued with no launch here, or
/// unknown but ours.
fn is_reclaimable(cluster: &ClusterManager, node: &str, report: &RunningJobStatus) -> bool {
    let Some(job) = cluster.get_job(report.job_id) else {
        return report.job_id < cluster.peek_next_job_id();
    };
    // Attempts only grow, so a run newer than any this controller applied means it is behind.
    if report.run_attempt > job.run_attempt {
        return false;
    }
    if job.state.is_terminal() {
        return true;
    }
    // A cancel this old that the node is still claiming never reached it
    // (an agent that was down when it was sent); the run is over regardless.
    if job.cancel_signaled_at.is_some_and(|at| {
        let kill_wait =
            crate::scheduler_loop::graceful_kill_wait_secs(&cluster.config().scheduler, &job);
        Utc::now() - at > cancel_reclaim_grace(kill_wait)
    }) {
        return true;
    }
    // A queued job's reported run is stale unless a launch of it is placed here. An attempt-0
    // cancel would hit any run, including a launch placed after this check, so 0 is spared.
    if job.state == spur_core::job::JobState::Pending {
        return report.run_attempt != 0 && !job.is_held_on(node);
    }
    // State and allocation commit as two WAL entries, so an empty nodelist
    // on an active job is not yet authoritative.
    job.state.is_active() && !job.allocated_nodes.is_empty() && !job.is_held_on(node)
}

/// Jobs a heartbeat reported with a non-empty translated GPU set, for the
/// used-view reconcile. A job with no GPUs (or an old agent that never sets the
/// field) is omitted, leaving that job's slice untouched.
fn reported_held_gpu_ids(reported: &[RunningJobStatus]) -> Vec<(u32, Vec<u64>)> {
    reported
        .iter()
        .filter(|r| !r.gpu_stable_ids.is_empty())
        .map(|r| (r.job_id, r.gpu_stable_ids.clone()))
        .collect()
}

/// Reported runs `node` may release (see `is_reclaimable`).
fn stale_reported_jobs(
    cluster: &ClusterManager,
    node: &str,
    reported: &[RunningJobStatus],
) -> Vec<RunningJobStatus> {
    reported
        .iter()
        .filter(|r| is_reclaimable(cluster, node, r))
        .cloned()
        .collect()
}

/// Cancel each stale run on `node`, each scoped to the attempt the node reported so the
/// agent ignores the cancel if a newer run has replaced that one. Best-effort.
pub(crate) async fn cancel_stale_runs(
    cluster: Arc<ClusterManager>,
    node: String,
    stale: Vec<RunningJobStatus>,
) {
    for report in stale {
        // Re-check against state that moved since the snapshot; it is the only guard for attempt 0.
        if !is_reclaimable(&cluster, &node, &report) {
            continue;
        }
        warn!(
            job_id = report.job_id,
            run_attempt = report.run_attempt,
            node = %node,
            "agent still holds an allocation the controller no longer believes belongs to it there — sending cancel to reclaim it"
        );
        // Signal 0 is a graceful cancel at the agent.
        crate::scheduler_loop::cancel_job_on_nodes(
            &cluster,
            report.job_id,
            report.run_attempt,
            std::slice::from_ref(&node),
            0,
        )
        .await;
    }
}

#[tonic::async_trait]
impl SlurmController for ControllerService {
    async fn submit_job(
        &self,
        request: Request<SubmitJobRequest>,
    ) -> Result<Response<SubmitJobResponse>, Status> {
        if let Route::Forward = self.route(&request) {
            return self.forward_to_leader(request).await;
        }

        // Bind to the authenticated caller BEFORE the spec reaches the cluster, so a stale or
        // hostile client cannot choose the user/uid the job runs as.
        let identity = Self::verified_identity(&request).cloned();
        let audit = crate::audit::slot(&request);
        let spec = request
            .into_inner()
            .spec
            .ok_or_else(|| Status::invalid_argument("missing job spec"))?;

        if let Some(reason) = spur_core::launch_kind::LaunchFlags::from(&spec).contradiction() {
            return Err(Status::invalid_argument(reason.to_string()));
        }
        if !spec.srun_job && !spec.interactive && spec.script.is_empty() && spec.argv.is_empty() {
            return Err(Status::invalid_argument("job script or argv is required"));
        }

        let mut core_spec = proto_to_job_spec(spec)?;
        Self::bind_spec_to_identity(&mut core_spec, identity.as_ref())?;
        self.authorize_k8s_cluster_job(&mut core_spec, identity.as_ref())
            .await?;

        // Clamp a non-privileged caller's base priority to the configured ceiling before it reaches
        // the scheduler, so one submission cannot front-run the whole queue. Non-fatal: clamp + warn.
        let priority_warning = Self::clamp_priority(
            &mut core_spec.priority,
            self.caller_is_privileged(identity.as_ref()),
            self.cluster.config().scheduler.max_user_priority,
        );

        let submitted = txn::requested(&[
            ("name", Some(core_spec.name.clone().into())),
            ("partition", core_spec.partition.clone().map(Into::into)),
            ("account", core_spec.account.clone().map(Into::into)),
            ("qos", core_spec.qos.clone().map(Into::into)),
            ("num_nodes", Some(core_spec.num_nodes.into())),
            ("num_tasks", Some(core_spec.num_tasks.into())),
        ]);
        let outcome = self
            .cluster
            .submit_job(core_spec)
            .map_err(submit_rpc_status)?;
        // The id is the target, and only the submission assigns it.
        annotate(
            &audit,
            Annotation::new(&outcome.job_id.to_string(), submitted),
        );

        let mut warnings = outcome.warnings;
        warnings.extend(priority_warning);
        Ok(Response::new(SubmitJobResponse {
            job_id: outcome.job_id,
            warnings,
        }))
    }

    async fn get_jobs(
        &self,
        request: Request<GetJobsRequest>,
    ) -> Result<Response<GetJobsResponse>, Status> {
        let authoritative = request.get_ref().require_authoritative;
        if authoritative && !self.raft.is_leader() {
            let response: Response<GetJobsResponse> = tokio::time::timeout(
                AUTHORITATIVE_JOB_FORWARD_TIMEOUT,
                self.forward_to_leader(request),
            )
            .await
            .map_err(|_| {
                Status::deadline_exceeded("authoritative job query forwarding timed out")
            })??;
            if !response.get_ref().authoritative {
                // An older leader cannot answer this until it is upgraded; retrying will not help.
                return Err(Status::failed_precondition(
                    "leader did not establish authoritative job state",
                ));
            }
            return Ok(response);
        }
        if authoritative && !self.raft.ensure_leader().await {
            return Err(Status::unavailable(
                "leader could not confirm quorum for authoritative job state",
            ));
        }
        let forward = !authoritative && self.prepare_read(&request);
        let meta = request.metadata().clone();
        let path = rpc_path(&request);
        let __identity = Self::verified_identity(&request).cloned();
        let req = request.into_inner();
        if let Some(resp) = self
            .forward_read(meta, forward.then(|| req.clone()), __identity.clone(), path)
            .await
        {
            return Ok(resp);
        }

        // Scope the list to the caller when `jobs` is private. A query naming a
        // user the caller may not see returns an empty list, matching Slurm's
        // `squeue -u other`.
        let scope = job_read_scope(&self.cluster, __identity.as_ref());
        let unrestricted_visibility = matches!(scope, spur_core::rbac::ReadScope::All);
        // Read before the scan: ids at or above it were never allocated, so none can have run.
        let next_job_id = if authoritative {
            self.cluster.peek_next_job_id()
        } else {
            0
        };
        let requested_user = (!req.user.is_empty()).then_some(req.user.as_str());
        let Some(scoped_user) = scope.job_user_filter(requested_user) else {
            return Ok(Response::new(GetJobsResponse {
                jobs: Vec::new(),
                unrestricted_visibility,
                authoritative,
                next_job_id,
            }));
        };

        let states: Vec<spur_core::job::JobState> = req
            .states
            .iter()
            .filter_map(|s| spur_core::job::JobState::from_proto_i32(*s))
            .collect();

        let user = scoped_user.as_deref();
        let partition = if req.partition.is_empty() {
            None
        } else {
            Some(req.partition.as_str())
        };
        let account = if req.account.is_empty() {
            None
        } else {
            Some(req.account.as_str())
        };
        let name = if req.name.is_empty() {
            None
        } else {
            Some(req.name.as_str())
        };
        let qos = if req.qos.is_empty() {
            None
        } else {
            Some(req.qos.as_str())
        };
        let reservation = if req.reservation.is_empty() {
            None
        } else {
            Some(req.reservation.as_str())
        };

        let jobs = self.cluster.get_jobs(&JobFilter {
            states: &states,
            user,
            partition,
            account,
            name,
            qos,
            reservation,
            job_ids: &req.job_ids,
            nodes: &req.nodes,
            k8s_only: req.k8s_only,
        });

        let mut proto_jobs: Vec<JobInfo> = jobs.iter().map(job_to_proto).collect();
        annotate_jobs_with_planned_reservations(&mut proto_jobs, &self.cluster);
        annotate_jobs_with_clusters(&mut proto_jobs, &self.cluster);
        if !self.caller_may_see_actors(__identity.as_ref()) {
            proto_jobs.iter_mut().for_each(hide_actors);
        }

        Ok(Response::new(GetJobsResponse {
            jobs: proto_jobs,
            unrestricted_visibility,
            authoritative,
            next_job_id,
        }))
    }

    async fn get_job(&self, request: Request<GetJobRequest>) -> Result<Response<JobInfo>, Status> {
        let forward = self.prepare_read(&request);
        let meta = request.metadata().clone();
        let path = rpc_path(&request);
        // Capture identity before the forward so the serving node (leader or read-allowed follower)
        // can scope the record to the caller; the credential is preserved on forward, so a forwarded
        // read is scoped on the leader instead.
        let identity = Self::verified_identity(&request).cloned();
        let req = request.into_inner();
        let job_id = req.job_id;
        if let Some(resp) = self
            .forward_read(meta, forward.then_some(req), identity.clone(), path)
            .await
        {
            return Ok(resp);
        }

        let job = self
            .cluster
            .get_job_for_display(job_id)
            .ok_or_else(|| Status::not_found(format!("job {} not found", job_id)))?;

        self.scoped_job_info(&job, identity.as_ref())
            .map(Response::new)
            .ok_or_else(|| Status::not_found(format!("job {} not found", job_id)))
    }

    async fn cancel_job(&self, request: Request<CancelJobRequest>) -> Result<Response<()>, Status> {
        if let Route::Forward = self.route(&request) {
            return self.forward_to_leader(request).await;
        }

        let __identity = Self::verified_identity(&request).cloned();
        let audit = crate::audit::slot(&request);
        let mut req = request.into_inner();
        Self::authoritative_user(&mut req.user, __identity.as_ref());
        let job_id = req.job_id;
        annotate(
            &audit,
            Annotation::new(
                &job_id.to_string(),
                txn::requested(&[("signal", (req.signal != 0).then(|| req.signal.into()))]),
            )
            .asserted_actor(&req.user),
        );

        let canceller = if is_daemon_caller(__identity.as_ref(), &req.user) {
            crate::cluster::Canceller::system()
        } else {
            crate::cluster::Canceller::user(&req.user, trusted_uid(__identity.as_ref()))
        };
        self.cluster
            .cancel_job_for(
                job_id,
                canceller,
                self.caller_may_cancel_unowned(__identity.as_ref(), &req.user),
            )
            .map_err(cancel_err_to_status)?;

        // Read the allocation after the cancel, not before: a job that started
        // in between would otherwise be signalled on the nodes it used to hold.
        if let Some(job) = self.cluster.get_job(job_id) {
            let cluster = self.cluster.clone();
            tokio::spawn(async move {
                crate::scheduler_loop::send_cancel_to_nodes(
                    &cluster,
                    job.job_id,
                    job.run_attempt,
                    &job.allocated_nodes,
                    0,
                )
                .await;
            });
        }

        Ok(Response::new(()))
    }

    async fn complete_job(
        &self,
        request: Request<CompleteJobRequest>,
    ) -> Result<Response<()>, Status> {
        if let Route::Forward = self.route(&request) {
            return self.forward_to_leader(request).await;
        }

        let __identity = Self::verified_identity(&request).cloned();
        let mut req = request.into_inner();
        Self::authoritative_user(&mut req.user, __identity.as_ref());
        let completion = self
            .cluster
            .finish_srun_job_for(
                req.job_id,
                req.exit_code,
                &req.user,
                self.caller_is_operator(__identity.as_ref()),
            )
            .map_err(|e| match e {
                crate::cluster::SrunCompleteError::NotFound(id) => {
                    Status::not_found(format!("job {id} not found"))
                }
                crate::cluster::SrunCompleteError::NotSrunJob(id) => {
                    Status::failed_precondition(format!("job {id} is not an srun allocation"))
                }
                crate::cluster::SrunCompleteError::NotStepDispatch(id) => {
                    Status::failed_precondition(format!(
                        "job {id} does not use native step dispatch"
                    ))
                }
                crate::cluster::SrunCompleteError::NotOwner { job_id, user } => {
                    Status::permission_denied(format!(
                        "user {user} is not permitted to complete job {job_id}"
                    ))
                }
                crate::cluster::SrunCompleteError::Internal { job_id, message } => {
                    Status::internal(format!("job {job_id}: {message}"))
                }
            })?;

        // Only a fresh completion releases the allocation. An already-terminal
        // job (the server-side PTY path or an earlier call won the race) is a
        // no-op, so the client's own CompleteJob stays quiet.
        if let crate::cluster::SrunCompletion::Finished(job) = completion {
            let cluster = self.cluster.clone();
            tokio::spawn(async move {
                crate::scheduler_loop::release_srun_allocation_on_agents(&cluster, &job).await;
            });
        }

        Ok(Response::new(()))
    }

    async fn job_keepalive(
        &self,
        request: Request<JobKeepaliveRequest>,
    ) -> Result<Response<JobKeepaliveResponse>, Status> {
        // Recorded only on the leader, where the reaper reads it.
        if let Route::Forward = self.route(&request) {
            return self.forward_to_leader(request).await;
        }

        let __identity = Self::verified_identity(&request).cloned();
        let mut req = request.into_inner();
        Self::authoritative_user(&mut req.user, __identity.as_ref());
        // A real keepalive always carries the caller's username. Reject an empty
        // one explicitly: an empty user must not bypass ownership checks.
        if req.user.is_empty() {
            return Err(Status::permission_denied(
                "keepalive requires a user".to_string(),
            ));
        }
        let job = self
            .cluster
            .get_job(req.job_id)
            .ok_or_else(|| Status::not_found(format!("job {} not found", req.job_id)))?;
        spur_core::auth::check_job_caller(
            &req.user,
            None,
            self.caller_is_operator(__identity.as_ref()),
            &job.spec.user,
            job.spec.uid,
            __identity.as_ref(),
            "send keepalive for",
        )
        .map_err(|e| Status::permission_denied(e.to_string()))?;

        // Only interactive allocations are reaped, so only they need tracking.
        if !(job.spec.interactive || job.spec.srun_job) {
            return Ok(Response::new(JobKeepaliveResponse {}));
        }

        self.cluster.record_job_keepalive(req.job_id);
        Ok(Response::new(JobKeepaliveResponse {}))
    }

    async fn suspend_job(
        &self,
        request: Request<SuspendJobRequest>,
    ) -> Result<Response<()>, Status> {
        if let Route::Forward = self.route(&request) {
            return self.forward_to_leader(request).await;
        }
        let __identity = Self::verified_identity(&request).cloned();
        let audit = crate::audit::slot(&request);
        let mut req = request.into_inner();
        Self::authoritative_user(&mut req.user, __identity.as_ref());
        let job_id = req.job_id;
        annotate(
            &audit,
            Annotation::new(&job_id.to_string(), serde_json::json!({})).asserted_actor(&req.user),
        );
        // Unknown job ids are NOT_FOUND (consistent with get_job), not a
        // precondition failure. Snapshot up-front for agent dispatch.
        let job = self
            .cluster
            .get_job(job_id)
            .ok_or_else(|| Status::not_found(format!("job {job_id} not found")))?;
        let actor = spur_core::end_reason::Actor {
            user: req.user.clone(),
            uid: trusted_uid(__identity.as_ref()),
        };
        if let Err(e) =
            self.cluster
                .suspend_job_by(job_id, actor, self.caller_is_operator(__identity.as_ref()))
        {
            crate::scheduler_loop::follow_late_suspend(
                &self.cluster,
                &e,
                job_id,
                spur_core::job::JobState::Suspended,
            );
            return Err(cluster_err_to_precondition_status(e));
        }
        let cluster = self.cluster.clone();
        tokio::spawn(async move {
            crate::scheduler_loop::send_suspend_to_agents(&cluster, &job, false).await;
        });
        Ok(Response::new(()))
    }

    async fn resume_job(&self, request: Request<ResumeJobRequest>) -> Result<Response<()>, Status> {
        if let Route::Forward = self.route(&request) {
            return self.forward_to_leader(request).await;
        }
        let __identity = Self::verified_identity(&request).cloned();
        let audit = crate::audit::slot(&request);
        let mut req = request.into_inner();
        Self::authoritative_user(&mut req.user, __identity.as_ref());
        let job_id = req.job_id;
        annotate(
            &audit,
            Annotation::new(&job_id.to_string(), serde_json::json!({})).asserted_actor(&req.user),
        );
        // Unknown job ids are NOT_FOUND (consistent with get_job), not a
        // precondition failure. Allocation is retained across resume, so this
        // up-front snapshot's allocated_nodes is still valid for agent dispatch.
        let job = self
            .cluster
            .get_job(job_id)
            .ok_or_else(|| Status::not_found(format!("job {job_id} not found")))?;
        if let Err(e) = self.cluster.resume_job_for(
            job_id,
            &req.user,
            self.caller_is_operator(__identity.as_ref()),
        ) {
            crate::scheduler_loop::follow_late_suspend(
                &self.cluster,
                &e,
                job_id,
                spur_core::job::JobState::Running,
            );
            return Err(cluster_err_to_precondition_status(e));
        }
        let cluster = self.cluster.clone();
        tokio::spawn(async move {
            crate::scheduler_loop::send_suspend_to_agents(&cluster, &job, true).await;
        });
        Ok(Response::new(()))
    }

    async fn update_job(&self, request: Request<UpdateJobRequest>) -> Result<Response<()>, Status> {
        if let Route::Forward = self.route(&request) {
            return self.forward_to_leader(request).await;
        }

        let __identity = Self::verified_identity(&request).cloned();
        let caller_is_privileged = self.caller_is_privileged(__identity.as_ref());
        let audit = crate::audit::slot(&request);
        let mut req = request.into_inner();
        Self::authoritative_user(&mut req.user, __identity.as_ref());
        annotate(
            &audit,
            Annotation::new(
                &req.job_id.to_string(),
                txn::requested(&[
                    ("partition", req.partition.clone().map(Into::into)),
                    ("account", req.account.clone().map(Into::into)),
                    ("priority", req.priority.map(Into::into)),
                    ("comment", req.comment.clone().map(Into::into)),
                    ("exclude", req.exclude.clone().map(Into::into)),
                    ("time_limit", req.time_limit.map(|d| d.seconds.into())),
                    ("qos", req.qos.clone().map(Into::into)),
                ]),
            )
            .asserted_actor(&req.user),
        );

        // Reject a caller who does not own the target job before any mutation —
        // including the hold/release branch below. Mirrors cancel_job / exec_in_job:
        // update touches placement, account and time limit, so it must be gated the
        // same way. `is_internal` is a verified admin only — derived from the
        // verified identity, never the wire `user` string; an unauthenticated
        // non-owner is still denied, ownership checked against the claimed user.
        let job = self
            .cluster
            .get_job(req.job_id)
            .ok_or_else(|| Status::not_found(format!("job {} not found", req.job_id)))?;
        spur_core::auth::check_job_owner(
            &req.user,
            self.caller_is_operator(__identity.as_ref()),
            &job.spec.user,
            "modify",
        )
        .map_err(|e| Status::permission_denied(e.to_string()))?;

        // Handle hold/release via priority
        if let Some(hold) = req.hold {
            if hold {
                self.cluster
                    .hold_job(req.job_id)
                    .map_err(|e| Status::internal(e.to_string()))?;
            } else {
                self.cluster
                    .release_job(req.job_id)
                    .map_err(|e| Status::internal(e.to_string()))?;
            }
            return Ok(Response::new(()));
        }

        // Same ceiling as submit: a non-privileged caller cannot raise priority above the cap
        // post-submit. UpdateJob returns Empty, so there is no response field to carry a warning —
        // log it instead, so a clamp on this path is at least observable.
        let priority_warning = Self::clamp_priority(
            &mut req.priority,
            caller_is_privileged,
            self.cluster.config().scheduler.max_user_priority,
        );

        let time_limit = req.time_limit.map(|d| chrono::Duration::seconds(d.seconds));
        let may_raise_time_limit =
            caller_is_privileged || self.caller_is_operator(__identity.as_ref());
        self.cluster
            .update_job(
                req.job_id,
                time_limit,
                req.priority,
                req.partition,
                req.comment,
                req.account,
                req.qos,
                req.exclude,
                may_raise_time_limit,
            )
            .map_err(update_job_err_to_status)?;

        if let Some(w) = priority_warning {
            warn!(job_id = req.job_id, "{w}");
        }
        Ok(Response::new(()))
    }

    async fn requeue_job(
        &self,
        request: Request<RequeueJobRequest>,
    ) -> Result<Response<RequeueJobResponse>, Status> {
        if let Route::Forward = self.route(&request) {
            return self.forward_to_leader(request).await;
        }

        let __identity = Self::verified_identity(&request).cloned();
        let caller_is_admin = self.caller_is_operator(__identity.as_ref());
        let audit = crate::audit::slot(&request);
        let mut req = request.into_inner();
        Self::authoritative_user(&mut req.user, __identity.as_ref());
        annotate(
            &audit,
            Annotation::new(
                &req.job_id.to_string(),
                txn::requested(&[("hold", req.hold.then_some(true.into()))]),
            )
            .asserted_actor(&req.user),
        );
        let outcome = self
            .cluster
            .requeue_job_by(
                req.job_id,
                &spur_core::end_reason::Actor {
                    user: req.user.clone(),
                    uid: trusted_uid(__identity.as_ref()),
                },
                caller_is_admin,
                req.hold,
            )
            .map_err(|e| {
                if let Some(late) = e.downcast_ref::<crate::cluster::LateRequeue>() {
                    crate::scheduler_loop::follow_late_requeue(&self.cluster, late);
                }
                cluster_err_to_precondition_status(e)
            })?;
        for late in &outcome.late {
            crate::scheduler_loop::follow_late_requeue(&self.cluster, late);
        }
        if outcome.requeued == 0 && !outcome.late.is_empty() {
            return Err(Status::unavailable(format!(
                "no tasks of array {} were requeued: {}",
                req.job_id,
                outcome.skipped.join("; ")
            )));
        }

        // Kill the old processes for jobs that were Running/Suspended; the
        // requeue already freed their allocations and re-pended them.
        for job in outcome.killed {
            let cluster = self.cluster.clone();
            tokio::spawn(async move {
                crate::scheduler_loop::send_cancel_to_agents(&cluster, &job, 0).await;
            });
        }

        Ok(Response::new(RequeueJobResponse {
            requeued: outcome.requeued,
            skipped: outcome.skipped,
        }))
    }

    async fn get_nodes(
        &self,
        request: Request<GetNodesRequest>,
    ) -> Result<Response<GetNodesResponse>, Status> {
        let forward = self.prepare_read(&request);
        let meta = request.metadata().clone();
        let path = rpc_path(&request);
        let identity = Self::verified_identity(&request).cloned();
        let req = request.into_inner();
        if let Some(resp) = self
            .forward_read(meta, forward.then(|| req.clone()), identity.clone(), path)
            .await
        {
            return Ok(resp);
        }

        let nodes = self.cluster.get_nodes();

        let nodelist = req.nodelist.trim();
        let allowed_names: Option<HashSet<String>> = (!nodelist.is_empty()).then(|| {
            spur_sched::node_match::expand_hostlist_or_split(nodelist)
                .into_iter()
                .collect()
        });

        // Honour the request filters; without this, `scontrol show node X` and
        // `sinfo -n X` return the whole cluster.
        let mut proto_nodes: Vec<NodeInfo> = nodes
            .iter()
            .filter(|n| node_matches_filter(n, allowed_names.as_ref(), &req.partition))
            .map(node_to_proto)
            .filter(|n| req.states.is_empty() || req.states.contains(&n.state))
            .collect();

        let reservations = self.cluster.get_reservations();
        annotate_nodes_with_reservations(
            &mut proto_nodes,
            &reservations,
            Utc::now(),
            reservation_visibility(&self.cluster, identity.as_ref()),
        );
        annotate_nodes_with_planned_reservations(&mut proto_nodes, &self.cluster);
        Ok(Response::new(GetNodesResponse { nodes: proto_nodes }))
    }

    async fn validate_block_file(
        &self,
        request: Request<ValidateBlockFileRequest>,
    ) -> Result<Response<GetFabricTopologyResponse>, Status> {
        let forward = self.prepare_read(&request);
        let meta = request.metadata().clone();
        let path = rpc_path(&request);
        let identity = Self::verified_identity(&request).cloned();
        let req = request.into_inner();
        let file = spur_core::block_file::BlockFile::parse(&req.content)
            .map_err(Status::invalid_argument)?;
        if let Some(resp) = self
            .forward_read(meta, forward.then_some(req), identity, path)
            .await
        {
            return Ok(resp);
        }
        let config = self.cluster.config();
        let view = file.view(
            &config.cluster_name,
            &self.cluster.get_nodes(),
            chrono::Utc::now(),
            config.controller.heartbeat_timeout_secs.unwrap_or(90),
            false,
        );
        Ok(Response::new((&view).into()))
    }

    async fn get_fabric_topology(
        &self,
        request: Request<()>,
    ) -> Result<Response<GetFabricTopologyResponse>, Status> {
        let forward = self.prepare_read(&request);
        let meta = request.metadata().clone();
        let path = rpc_path(&request);
        let identity = Self::verified_identity(&request).cloned();
        if let Some(resp) = self
            .forward_read(meta, forward.then_some(()), identity, path)
            .await
        {
            return Ok(resp);
        }
        Ok(Response::new(
            (&self.cluster.fabric_view(Utc::now())).into(),
        ))
    }

    async fn get_node(
        &self,
        request: Request<GetNodeRequest>,
    ) -> Result<Response<NodeInfo>, Status> {
        let forward = self.prepare_read(&request);
        let meta = request.metadata().clone();
        let path = rpc_path(&request);
        let identity = Self::verified_identity(&request).cloned();
        let req = request.into_inner();
        if let Some(resp) = self
            .forward_read(meta, forward.then(|| req.clone()), identity.clone(), path)
            .await
        {
            return Ok(resp);
        }

        let name = req.name;
        let node = self
            .cluster
            .get_node(&name)
            .ok_or_else(|| Status::not_found(format!("node {} not found", name)))?;
        let mut proto_node = node_to_proto(&node);
        let reservations = self.cluster.get_reservations();
        annotate_nodes_with_reservations(
            std::slice::from_mut(&mut proto_node),
            &reservations,
            Utc::now(),
            reservation_visibility(&self.cluster, identity.as_ref()),
        );
        annotate_nodes_with_planned_reservations(
            std::slice::from_mut(&mut proto_node),
            &self.cluster,
        );
        Ok(Response::new(proto_node))
    }

    async fn update_node(
        &self,
        request: Request<UpdateNodeRequest>,
    ) -> Result<Response<()>, Status> {
        if let Route::Forward = self.route(&request) {
            return self.forward_to_leader(request).await;
        }

        // Annotate before the gate and before validating, so a refused or
        // malformed request is still attributed to the node it targeted.
        let audit = crate::audit::slot(&request);
        let parsed = request
            .get_ref()
            .state
            .map(spur_core::node::NodeState::from_proto_i32);
        {
            let r = request.get_ref();
            annotate(
                &audit,
                Annotation::new(
                    &r.name,
                    txn::node_update_details(
                        requested_node_state(r.state, parsed.flatten()).as_deref(),
                        r.reason.as_deref(),
                        &r.labels,
                        &r.remove_labels,
                    ),
                ),
            );
        }

        self.require_admin(&request, "update node")?;

        let reason_uid = trusted_uid(Self::verified_identity(&request));
        let req = request.into_inner();
        let node_state = match parsed {
            Some(None) => return Err(Status::invalid_argument("invalid node state")),
            other => other.flatten(),
        };
        if let Some(node_state) = node_state {
            self.cluster
                .update_node_state(&req.name, node_state, req.reason, reason_uid)
                .map_err(|e| Status::internal(e.to_string()))?;
        }
        if !req.labels.is_empty() || !req.remove_labels.is_empty() {
            self.cluster
                .update_node_labels(&req.name, req.labels, &req.remove_labels)
                .map_err(|e| Status::internal(e.to_string()))?;
        }
        Ok(Response::new(()))
    }

    async fn drain_node(
        &self,
        request: Request<spur_proto::proto::DrainNodeRequest>,
    ) -> Result<Response<spur_proto::proto::DrainNodeResponse>, Status> {
        if let Route::Forward = self.route(&request) {
            return self.forward_to_leader(request).await;
        }

        // Annotate before the gate so a refused attempt still names the node it
        // targeted, which is the whole question the audit log answers.
        let audit = crate::audit::slot(&request);
        annotate(
            &audit,
            Annotation::new(
                &request.get_ref().name,
                txn::node_drain_details(&request.get_ref().reason),
            ),
        );

        // Draining a node takes it out of service cluster-wide, so it needs the
        // same bar as `update_node`, which reaches the identical state change.
        self.require_admin(&request, "drain node")?;

        let reason_uid = trusted_uid(Self::verified_identity(&request));
        let req = request.into_inner();
        let reason = if req.reason.is_empty() {
            None
        } else {
            Some(req.reason)
        };
        if self.cluster.get_node(&req.name).is_none() {
            return Err(Status::not_found(format!("node {} not found", req.name)));
        }
        let (actual_state, running_jobs) = self
            .cluster
            .drain_node(&req.name, reason, reason_uid)
            .map_err(|e| Status::internal(e.to_string()))?;
        Ok(Response::new(spur_proto::proto::DrainNodeResponse {
            actual_state: actual_state.to_string(),
            running_jobs,
        }))
    }

    async fn deregister_node(
        &self,
        request: Request<spur_proto::proto::DeregisterNodeRequest>,
    ) -> Result<Response<spur_proto::proto::DeregisterNodeResponse>, Status> {
        if let Route::Forward = self.route(&request) {
            return self.forward_to_leader(request).await;
        }

        let audit = crate::audit::slot(&request);
        annotate(
            &audit,
            Annotation::new(
                &request.get_ref().name,
                txn::node_remove_details(&request.get_ref().reason, request.get_ref().force),
            ),
        );

        // Removing a node evicts its running jobs, so it needs the same bar as
        // the other operator-driven node RPCs.
        self.require_admin(&request, "remove node")?;

        let req = request.into_inner();
        let reason = if req.reason.is_empty() {
            None
        } else {
            Some(req.reason)
        };
        let Some(node) = self.cluster.get_node(&req.name) else {
            return Err(Status::not_found(format!("node {} not found", req.name)));
        };
        let mut runs = self.cluster.runs_on_node(&req.name);
        let evicted = self
            .cluster
            .remove_node(&req.name, req.force, reason)
            .map_err(|e| Status::failed_precondition(e.to_string()))?;
        // Also any run placed between the capture above and the removal.
        runs.extend(
            evicted
                .iter()
                .filter_map(|fin| self.cluster.get_job(fin.job_id))
                .map(|job| (job.job_id, job.run_attempt)),
        );
        self.spawn_cancel_for_evicted(&evicted);
        // The fan-out above resolves addresses from the node table, which no longer has this node.
        crate::scheduler_loop::spawn_kill_runs_on_node(&node, &runs);
        Ok(Response::new(spur_proto::proto::DeregisterNodeResponse {
            evicted_jobs_count: evicted.len() as u32,
        }))
    }

    async fn deregister_agent(
        &self,
        request: Request<spur_proto::proto::DeregisterAgentRequest>,
    ) -> Result<Response<()>, Status> {
        if let Route::Forward = self.route(&request) {
            return self.forward_to_leader(request).await;
        }
        let audit = crate::audit::slot(&request);
        let req = request.into_inner();
        annotate(
            &audit,
            Annotation::new(&req.hostname, txn::node_deregister_details(&req.reason)),
        );

        self.verify_node_identity(&req.hostname, &req.node_token)?;

        if self.cluster.get_node(&req.hostname).is_none() {
            return Ok(Response::new(()));
        }
        // A stopping agent is Down, not gone. Deleting the record here would
        // drop the node from the WireGuard membership, every other node would
        // prune its peer, and the node could not register again over the mesh
        // after a reboot. See `ClusterManager::mark_node_down`.
        let evicted = self
            .cluster
            .mark_node_down(
                &req.hostname,
                Some(req.reason.clone()).filter(|r| !r.is_empty()),
            )
            .map_err(|e| Status::internal(e.to_string()))?;
        self.spawn_cancel_for_evicted(&evicted);
        Ok(Response::new(()))
    }

    async fn get_partitions(
        &self,
        request: Request<GetPartitionsRequest>,
    ) -> Result<Response<GetPartitionsResponse>, Status> {
        let forward = self.prepare_read(&request);
        let meta = request.metadata().clone();
        let path = rpc_path(&request);
        let identity = Self::verified_identity(&request).cloned();
        if let Some(resp) = self
            .forward_read(meta, forward.then(|| request.into_inner()), identity, path)
            .await
        {
            return Ok(resp);
        }

        let partitions = self.cluster.get_partitions();
        let proto: Vec<PartitionInfo> = partitions.iter().map(partition_to_proto).collect();
        Ok(Response::new(GetPartitionsResponse { partitions: proto }))
    }

    async fn ping(&self, request: Request<()>) -> Result<Response<PingResponse>, Status> {
        let hostname: String = hostname::get()
            .map(|h| h.to_string_lossy().to_string())
            .unwrap_or_else(|_| "unknown".into());

        let federation_peers: Vec<String> = self
            .cluster
            .config()
            .federation
            .clusters
            .iter()
            .map(|p| format!("{}@{}", p.name, p.address))
            .collect();

        let config = self.cluster.config();
        let capabilities = self.ping_capabilities(&request).await;
        Ok(Response::new(PingResponse {
            hostname,
            server_time: Some(prost_types::Timestamp::from(std::time::SystemTime::now())),
            version: env!("CARGO_PKG_VERSION").into(),
            federation_peers,
            cluster_name: config.cluster_name.clone(),
            auth_audience: self.auth_audience.clone(),
            auth_epoch: self.auth_epoch,
            inactive_limit_secs: Some(config.scheduler.inactive_limit_secs),
            kill_wait_secs: Some(config.scheduler.effective_kill_wait_secs()),
            timeout_kill_wait_secs: Some(config.scheduler.effective_timeout_kill_wait_secs()),
            tres_billing_weights: config.scheduler.tres_billing_weights.clone(),
            usage_reset_period: config.scheduler.usage_reset_period.as_str().to_owned(),
            capabilities,
        }))
    }

    async fn get_job_metrics(&self, request: Request<()>) -> Result<Response<JobMetrics>, Status> {
        let forward = self.prepare_read(&request);
        let meta = request.metadata().clone();
        let path = rpc_path(&request);
        let identity = Self::verified_identity(&request).cloned();
        if let Some(resp) = self
            .forward_read(meta, forward.then_some(()), identity, path)
            .await
        {
            return Ok(resp);
        }

        let snap = self.cluster.job_metrics();
        Ok(Response::new(crate::metrics_proto::job_metrics_to_proto(
            &snap,
        )))
    }

    async fn get_node_metrics(
        &self,
        request: Request<()>,
    ) -> Result<Response<NodeMetrics>, Status> {
        let forward = self.prepare_read(&request);
        let meta = request.metadata().clone();
        let path = rpc_path(&request);
        let identity = Self::verified_identity(&request).cloned();
        if let Some(resp) = self
            .forward_read(meta, forward.then_some(()), identity, path)
            .await
        {
            return Ok(resp);
        }

        let snap = self.cluster.node_metrics();
        Ok(Response::new(crate::metrics_proto::node_metrics_to_proto(
            &snap,
        )))
    }

    async fn get_rpc_stats(&self, request: Request<()>) -> Result<Response<RpcStats>, Status> {
        if let Route::Forward = self.route(&request) {
            return self.forward_to_leader(request).await;
        }

        Ok(Response::new(crate::metrics_proto::rpc_stats_to_proto(
            &self.rpc_stats.snapshot(),
        )))
    }

    async fn get_sched_stats(&self, request: Request<()>) -> Result<Response<SchedStats>, Status> {
        if let Route::Forward = self.route(&request) {
            return self.forward_to_leader(request).await;
        }

        let snapshot = self
            .cluster
            .with_preemption_stats(self.sched_stats.snapshot());
        Ok(Response::new(crate::metrics_proto::sched_stats_to_proto(
            &snapshot,
        )))
    }

    async fn get_assoc_mgr_info(
        &self,
        request: Request<GetAssocMgrInfoRequest>,
    ) -> Result<Response<GetAssocMgrInfoResponse>, Status> {
        // Usage is read from the leader's job table, the same one admission reads.
        if let Route::Forward = self.route(&request) {
            return self.forward_to_leader(request).await;
        }

        let identity = Self::verified_identity(&request).cloned();
        let req = request.into_inner();
        let scope = usage_read_scope(&self.cluster, identity.as_ref());
        let filter = assoc_mgr_user_filter(&scope, &req.user);
        let info = self.cluster.assoc_mgr_info(filter.as_deref());

        Ok(Response::new(GetAssocMgrInfoResponse {
            qos_records: info
                .qos_records
                .iter()
                .map(|u| assoc_mgr_to_proto(u, AssocMgrScope::Qos))
                .collect(),
            assoc_records: info
                .assoc_records
                .iter()
                .map(|u| assoc_mgr_to_proto(u, AssocMgrScope::Association))
                .collect(),
            limits_readable: info.limits_readable,
        }))
    }

    async fn reset_diag_stats(&self, request: Request<()>) -> Result<Response<()>, Status> {
        if let Route::Forward = self.route(&request) {
            return self.forward_to_leader(request).await;
        }

        self.rpc_stats.reset();
        self.sched_stats.reset();
        Ok(Response::new(()))
    }

    async fn register_agent(
        &self,
        request: Request<RegisterAgentRequest>,
    ) -> Result<Response<RegisterAgentResponse>, Status> {
        if let Route::Forward = self.route(&request) {
            return self.forward_to_leader(request).await;
        }

        // Extract the remote IP from the gRPC connection as fallback
        let remote_addr = request
            .remote_addr()
            .map(|a| {
                let ip = a.ip();
                match ip {
                    std::net::IpAddr::V6(v6) => {
                        if let Some(v4) = v6.to_ipv4_mapped() {
                            v4.to_string()
                        } else {
                            ip.to_string()
                        }
                    }
                    _ => ip.to_string(),
                }
            })
            .unwrap_or_default();

        // Decided here, enforced atomically inside `register_node` against the label diff — a
        // pre-check here instead would race a concurrent registration for the same node.
        let caller_privileged = self.caller_is_privileged(Self::verified_identity(&request));

        let req = request.into_inner();
        // Token first, so in token mode an unauthenticated caller cannot probe which names are listed.
        let node_token_response = self.validate_admission(&req.join_token, &req.hostname)?;
        self.cluster
            .check_node_inventory(&req.hostname)
            .map_err(register_node_rpc_status)?;
        let mut resources = req.resources.map(proto_to_resource_set).unwrap_or_default();
        // Carry the agent's reported CPU topology into the inventory so the
        // controller can compute this node's core layout. Absent
        // from agents that predate topology reporting.
        if let Some(topology) = req.topology {
            resources.topology = Some(topology.into());
        }

        let reject_loopback = self.cluster.config().network.reject_loopback_comm_addr;
        let advertised = req.address.clone();
        let agent_addr = tokio::task::spawn_blocking(move || {
            resolve_registration_comm_addr(&advertised, &remote_addr, reject_loopback)
        })
        .await
        .map_err(|e| Status::internal(format!("comm address resolution task failed: {e}")))??;

        let agent_port = if req.port > 0 { req.port as u16 } else { 6818 };

        let source = spur_core::node::node_source_from_registration(&req.version, &req.labels);
        let cluster = self.cluster.clone();
        let hostname = req.hostname.clone();
        tokio::task::spawn_blocking(move || {
            cluster.register_agent_node(
                req.agent_instance,
                // NodeName and NodeHostname are the same until agents can supply both.
                req.hostname.clone(),
                req.hostname,
                resources,
                agent_addr,
                agent_port,
                req.wg_pubkey,
                req.version,
                source,
                req.labels,
                req.capabilities,
                caller_privileged,
            )
        })
        .await
        .map_err(|error| Status::internal(format!("node registration task failed: {error}")))?
        .map_err(register_node_rpc_status)?;

        // Registered with no heartbeat yet is not a clean report: hold the node's
        // recovery until a heartbeat enumerates its jobs.
        self.cluster
            .record_node_report(&hostname, Some(crate::cluster::NodeReport::Unknown));

        // Deliver the node's freshly computed layout so the agent can enforce
        // spec cores/memory immediately, before its first heartbeat.
        let delivery = self.cluster.node_layout_delivery(&hostname);

        Ok(Response::new(RegisterAgentResponse {
            accepted: true,
            message: "registered".into(),
            node_token: node_token_response,
            core_layout: delivery.layout,
            layout_revision: Some(delivery.revision),
            layout_error: delivery.error,
        }))
    }

    async fn report_job_status(
        &self,
        request: Request<ReportJobStatusRequest>,
    ) -> Result<Response<()>, Status> {
        if let Route::Forward = self.route(&request) {
            return self.forward_to_leader(request).await;
        }

        let req = request.into_inner();
        let state = spur_core::job::JobState::from_proto_i32(req.state)
            .ok_or_else(|| Status::invalid_argument("invalid job state"))?;

        if !req.reporting_node.is_empty() && reports_whole_job(req.step_id) {
            validate_completion_report_state_for_rpc(state, req.exit_code)?;
        }
        if req.job_id == 0
            && (!req.drain_node
                || req.step_id.is_some()
                || req.pty_step_id.is_some()
                || req.run_attempt != 0
                || req.exit_code != 0
                || req.signal != 0)
        {
            return Err(Status::invalid_argument(
                "a node-only report requires only a drain request",
            ));
        }
        if req.drain_node {
            if req.reporting_node.is_empty() {
                return Err(Status::invalid_argument(
                    "a drain report requires reporting_node",
                ));
            }
            self.verify_node_identity(&req.reporting_node, &req.node_token)?;
            // Older controllers understand this separate entry too; a completion
            // must never commit before the node's scheduling hold is durable.
            self.cluster
                .quarantine_node(&req.reporting_node, &req.drain_reason)
                .map_err(|error| {
                    Status::unavailable(format!("could not commit node drain: {error}"))
                })?;
        }

        if req.job_id == 0 {
            return Ok(Response::new(()));
        }

        // Non-empty `reporting_node` means a per-node completion report. The final
        // job outcome is still derived from aggregated exit codes in
        // `Job::derived_completion`.
        let completion_result = if !req.reporting_node.is_empty() && reports_whole_job(req.step_id)
        {
            let launch_detail = req
                .launch_failure
                .as_deref()
                .and_then(spur_core::end_reason::recorded_launch_failure_detail);
            Some(self.cluster.node_complete_with_launch_detail(
                req.job_id,
                &req.reporting_node,
                req.exit_code,
                req.signal,
                req.run_attempt,
                launch_detail,
            ))
        } else {
            None
        };

        self.finish_standalone_pty_on_report(&req)?;

        use crate::cluster::NodeCompleteResult;

        match completion_result {
            Some(Ok(NodeCompleteResult::AllDone { .. })) => Ok(Response::new(())),
            Some(Ok(result @ (NodeCompleteResult::Completing | NodeCompleteResult::InGrace))) => {
                self.stop_remaining_nodes(req.job_id, &result, &req.reporting_node);
                Ok(Response::new(()))
            }
            Some(Ok(NodeCompleteResult::StillRunning)) => Ok(Response::new(())),
            Some(Ok(NodeCompleteResult::AlreadyTerminal)) => {
                warn!(
                    job_id = req.job_id,
                    node = %req.reporting_node,
                    "duplicate completion report for terminal job"
                );
                Ok(Response::new(()))
            }
            Some(Ok(NodeCompleteResult::StaleReport)) => {
                warn!(
                    job_id = req.job_id,
                    node = %req.reporting_node,
                    run_attempt = req.run_attempt,
                    "ignoring completion report from superseded run"
                );
                Ok(Response::new(()))
            }
            Some(Err(e)) => {
                warn!(
                    job_id = req.job_id,
                    node = %req.reporting_node,
                    error = %e,
                    "node_complete failed"
                );
                Err(node_complete_to_status(e))
            }
            None => Ok(Response::new(())),
        }
    }

    async fn heartbeat(
        &self,
        request: Request<HeartbeatRequest>,
    ) -> Result<Response<HeartbeatResponse>, Status> {
        if let Route::Forward = self.route(&request) {
            return self.forward_to_leader(request).await;
        }

        let req = request.into_inner();

        self.verify_node_identity(&req.hostname, &req.node_token)?;

        // Recorded before the heartbeat lands, so a health pass never sees the node
        // back without its report. An incomplete list is Unknown, never clean.
        let stale_runs = stale_reported_jobs(&self.cluster, &req.hostname, &req.running_jobs);
        let report = if !stale_runs.is_empty() {
            let mut job_ids: Vec<u32> = stale_runs.iter().map(|r| r.job_id).collect();
            job_ids.sort_unstable();
            job_ids.dedup();
            Some(crate::cluster::NodeReport::StaleJobs(job_ids))
        } else if req.running_jobs_incomplete {
            Some(crate::cluster::NodeReport::Unknown)
        } else {
            None
        };
        self.cluster.record_node_report(&req.hostname, report);
        if self
            .cluster
            .update_heartbeat(&req.hostname, req.cpu_load, req.free_memory_mb)
        {
            // Learn a mesh key that appeared/changed after registration so the node joins ApplyMesh
            // without a restart. Only meaningful once the node is known (heartbeat accepted).
            if self
                .cluster
                .update_node_wg_pubkey(&req.hostname, &req.wg_pubkey)
            {
                info!(node = %req.hostname, "learned updated WireGuard mesh key from heartbeat");
            }
            // Converge the used-view to the agent's translated held GPU set
            // before stale jobs are reclaimed, so an upgraded node's live GPUs
            // stop reading free. Only jobs that reported a set participate.
            let reported_gpu_ids = reported_held_gpu_ids(&req.running_jobs);
            if !reported_gpu_ids.is_empty() {
                self.cluster
                    .reconcile_node_gpu_allocations(&req.hostname, &reported_gpu_ids);
            }
            self.reclaim_stale_agent_jobs(&req.hostname, stale_runs);
            if let Some(k0s) = &req.k0s_status {
                self.record_k0s_node_status(&req.hostname, k0s);
            }
            let reregister = self.cluster.record_layout_heartbeat(
                &req.hostname,
                req.core_layout_fingerprint,
                &req.spec_enforcement_error,
                &req.layout_blocked_cpus,
            ) || self
                .cluster
                .agent_instance_unrecorded(&req.hostname, &req.agent_instance);
            Ok(Response::new(HeartbeatResponse { reregister }))
        } else if let Some(deleted) = self
            .cluster
            .deleted_agent(&req.hostname, &req.agent_instance)
        {
            if self.cluster.first_refused_heartbeat(&req.hostname) {
                info!(node = %req.hostname, "refusing heartbeats from the spurd this node was removed under");
            }
            // Nothing runs on a removed node legitimately; repeating each beat retries a lost kill.
            let runs: Vec<_> = req
                .running_jobs
                .iter()
                .map(|run| (run.job_id, run.run_attempt))
                .collect();
            match deleted.comm_url {
                Some(url) => crate::scheduler_loop::spawn_kill_runs_at(url, &runs),
                None if !runs.is_empty() => {
                    warn!(node = %req.hostname, "no comm address — cannot kill runs on removed node")
                }
                None => {}
            }
            // Not NotFound: that would send the agent straight back to re-register.
            Err(register_node_rpc_status(
                crate::cluster::deleted_agent_error(&req.hostname),
            ))
        } else {
            Err(Status::not_found(format!(
                "node {} not found — is the node registered?",
                req.hostname
            )))
        }
    }

    async fn report_stepd_recovery(
        &self,
        request: Request<StepdRecoveryRequest>,
    ) -> Result<Response<StepdRecoveryResponse>, Status> {
        if let Route::Forward = self.route(&request) {
            return self.forward_to_leader(request).await;
        }

        let request = request.into_inner();
        let reporter =
            self.authorize_stepd_recovery_report(&request.hostname, &request.node_token)?;

        let probe = self
            .probe_stepd_recovery(
                &request.hostname,
                request.job_id,
                request.run_attempt,
                request.step_id,
            )
            .await?;

        if request.stale_descriptor {
            // Fencing here would requeue the batch script and every sibling,
            // so only the step that owns the job's lifetime may trigger it.
            if !spur_core::step::owns_job_lifetime(request.step_id) {
                self.clear_stepd_recovery_cohort(request.job_id, request.run_attempt)
                    .await;
                return Ok(Response::new(StepdRecoveryResponse {
                    retained: false,
                    fenced: false,
                    message: "step descriptor has no live supervisor".into(),
                }));
            }
            match probe {
                StepdRecoveryProbe::Stale => {
                    self.clear_stepd_recovery_cohort(request.job_id, request.run_attempt)
                        .await;
                    return Ok(Response::new(StepdRecoveryResponse {
                        retained: false,
                        fenced: false,
                        message: "stepd belongs to an inactive or superseded run".into(),
                    }));
                }
                StepdRecoveryProbe::Retained => {
                    self.clear_stepd_recovery_cohort(request.job_id, request.run_attempt)
                        .await;
                    // The probe just found every participant alive, which outranks
                    // one agent's claim that its own descriptor is unreadable.
                    warn!(
                        job_id = request.job_id,
                        run_attempt = request.run_attempt,
                        node = %request.hostname,
                        "node reports a stale descriptor for a job whose supervisors are all live"
                    );
                    return Ok(Response::new(StepdRecoveryResponse {
                        retained: true,
                        fenced: false,
                        message: "stepd descriptor is unreadable but its supervisors are live"
                            .into(),
                    }));
                }
                StepdRecoveryProbe::Incomplete { .. } => {
                    self.clear_stepd_recovery_cohort(request.job_id, request.run_attempt)
                        .await;
                    if matches!(reporter, StepdReporter::Unproven) {
                        self.refuse_unproven_fence(
                            request.job_id,
                            request.run_attempt,
                            &request.hostname,
                        );
                        return Ok(Response::new(StepdRecoveryResponse {
                            retained: false,
                            fenced: false,
                            message: "stepd descriptor has no live supervisor, but an unproven \
                                      node may not fence the job"
                                .into(),
                        }));
                    }
                    // No supervisor to retain here whatever the fence decided: this
                    // reporter is the one that just said its descriptor is unreadable.
                    let outcome = self
                        .fence_stepd_recovery(request.job_id, request.run_attempt)
                        .await?;
                    return Ok(Response::new(StepdRecoveryResponse {
                        retained: false,
                        fenced: matches!(outcome, StepdFenceOutcome::Fenced),
                        message: "stepd descriptor has no live supervisor".into(),
                    }));
                }
            }
        }

        match probe {
            StepdRecoveryProbe::Stale => {
                self.clear_stepd_recovery_cohort(request.job_id, request.run_attempt)
                    .await;
                Ok(Response::new(StepdRecoveryResponse {
                    retained: false,
                    fenced: false,
                    message: "stepd belongs to an inactive or superseded run".into(),
                }))
            }
            StepdRecoveryProbe::Retained => {
                self.clear_stepd_recovery_cohort(request.job_id, request.run_attempt)
                    .await;
                Ok(Response::new(Self::retain_live_run()))
            }
            StepdRecoveryProbe::Incomplete {
                expected_nodes,
                missing,
            } => {
                // An unproven reporter may not fence, so the job outlives the report
                // rather than being abandoned on its say-so.
                if matches!(reporter, StepdReporter::Unproven) {
                    self.refuse_unproven_fence(
                        request.job_id,
                        request.run_attempt,
                        &request.hostname,
                    );
                    return Ok(Response::new(Self::retain_live_run()));
                }
                if self
                    .claim_stepd_recovery_fence(request.job_id, request.run_attempt)
                    .await
                {
                    // Clear before propagating: a fence that fails must leave the
                    // cohort claimable, not stuck until the sweep expires it.
                    let outcome = self
                        .fence_stepd_recovery(request.job_id, request.run_attempt)
                        .await;
                    self.clear_stepd_recovery_cohort(request.job_id, request.run_attempt)
                        .await;
                    let outcome = outcome?;
                    if matches!(outcome, StepdFenceOutcome::DeclinedAlive) {
                        return Ok(Response::new(Self::retain_live_run()));
                    }
                    return Ok(Response::new(StepdRecoveryResponse {
                        retained: false,
                        fenced: matches!(outcome, StepdFenceOutcome::Fenced),
                        message: "runtime recovery cohort did not become available before its grace period elapsed".into(),
                    }));
                }
                let message = format!(
                    "runtime recovery cohort is not yet available: missing {} of {} participants ({})",
                    missing.len(),
                    expected_nodes.len(),
                    missing.join(",")
                );
                warn!(
                    job_id = request.job_id,
                    run_attempt = request.run_attempt,
                    reporter = %request.hostname,
                    missing = ?missing,
                    "deferring incomplete runtime recovery probe until the cohort is available"
                );
                Ok(Response::new(StepdRecoveryResponse {
                    retained: true,
                    fenced: false,
                    message,
                }))
            }
        }
    }

    async fn create_token(
        &self,
        request: Request<CreateTokenRequest>,
    ) -> Result<Response<CreateTokenResponse>, Status> {
        if let Route::Forward = self.route(&request) {
            return self.forward_to_leader(request).await;
        }

        self.require_admin(&request, "create token")?;

        let audit = crate::audit::slot(&request);
        let req = request.into_inner();
        let ttl_secs = req.ttl_secs.filter(|&v| v > 0);

        let (token, full_string) = self
            .cluster
            .create_token(ttl_secs)
            .map_err(|e| Status::internal(e.to_string()))?;
        // The id only; `full_string` carries the secret and must never be logged.
        annotate(
            &audit,
            Annotation::new(
                &token.id,
                txn::requested(&[("ttl_secs", ttl_secs.map(Into::into))]),
            ),
        );

        Ok(Response::new(CreateTokenResponse {
            token: full_string,
            token_id: token.id,
        }))
    }

    async fn list_tokens(
        &self,
        request: Request<ListTokensRequest>,
    ) -> Result<Response<ListTokensResponse>, Status> {
        use spur_proto::proto::TokenInfo;

        // Admission tokens are cluster secrets; only an admin may enumerate them.
        self.require_admin(&request, "list tokens")?;

        let tokens = self.cluster.list_tokens();
        let infos = tokens
            .into_iter()
            .map(|t| TokenInfo {
                id: t.id,
                created_at: t.created_at.to_rfc3339(),
                expires_at: t.expires_at.map(|e| e.to_rfc3339()).unwrap_or_default(),
                revoked: t.revoked,
            })
            .collect();

        Ok(Response::new(ListTokensResponse { tokens: infos }))
    }

    async fn revoke_token(
        &self,
        request: Request<RevokeTokenRequest>,
    ) -> Result<Response<RevokeTokenResponse>, Status> {
        if let Route::Forward = self.route(&request) {
            return self.forward_to_leader(request).await;
        }

        self.require_admin(&request, "revoke token")?;

        let audit = crate::audit::slot(&request);
        let req = request.into_inner();
        annotate(
            &audit,
            Annotation::new(&req.token_id, txn::delete_details(None)),
        );
        self.cluster
            .revoke_token(&req.token_id)
            .map_err(|e| Status::not_found(e.to_string()))?;

        Ok(Response::new(RevokeTokenResponse {}))
    }

    async fn get_job_steps(
        &self,
        request: Request<GetJobStepsRequest>,
    ) -> Result<Response<GetJobStepsResponse>, Status> {
        let forward = self.prepare_read(&request);
        let meta = request.metadata().clone();
        let path = rpc_path(&request);
        let identity = Self::verified_identity(&request).cloned();
        let req = request.into_inner();
        let job_id = req.job_id;
        if let Some(resp) = self
            .forward_read(meta, forward.then_some(req), identity.clone(), path)
            .await
        {
            return Ok(resp);
        }

        // Same visibility as get_job: identified Users cannot probe another tenant's steps.
        let job = self
            .cluster
            .get_job_for_display(job_id)
            .ok_or_else(|| Status::not_found(format!("job {} not found", job_id)))?;
        if !self.caller_may_see_job(&job.spec.user, identity.as_ref()) {
            return Err(Status::not_found(format!("job {job_id} not found")));
        }

        let steps = self.cluster.get_steps(job_id);
        let step_infos: Vec<JobStepInfo> = steps
            .iter()
            .map(|s| JobStepInfo {
                job_id: s.job_id,
                step_id: s.step_id,
                name: s.name.clone(),
                state: s.state.display().to_string(),
                num_tasks: s.num_tasks,
            })
            .collect();
        Ok(Response::new(GetJobStepsResponse { steps: step_infos }))
    }

    async fn create_job_step(
        &self,
        request: Request<CreateJobStepRequest>,
    ) -> Result<Response<CreateJobStepResponse>, Status> {
        if let Route::Forward = self.route(&request) {
            return self.forward_to_leader(request).await;
        }

        let __identity = Self::verified_identity(&request).cloned();
        let mut req = request.into_inner();
        Self::authoritative_user(&mut req.user, __identity.as_ref());
        Self::authoritative_unix(&mut req.uid, None, __identity.as_ref());
        let job_id = req.job_id;

        let job = self
            .cluster
            .get_job(job_id)
            .ok_or_else(|| Status::not_found(format!("job {} not found", job_id)))?;

        spur_core::auth::check_job_caller(
            &req.user,
            Some(req.uid),
            self.caller_is_operator(__identity.as_ref()),
            &job.spec.user,
            job.spec.uid,
            __identity.as_ref(),
            "attach to",
        )
        .map_err(|e| Status::permission_denied(e.to_string()))?;

        normalize_step_mounts(req.container.as_mut())?;

        if job.state != spur_core::job::JobState::Running {
            return Err(Status::failed_precondition(format!(
                "job {} is not running (state: {:?})",
                job_id, job.state
            )));
        }

        // Not allocated_nodes: a node that already reported has finished its part
        // of the job, and may already belong to another one.
        let step_nodes = resolve_step_nodes(
            &job.running_nodes(),
            &job.finished_nodes(),
            req.num_nodes,
            &req.nodelist,
            &req.node,
        )
        .map_err(Status::invalid_argument)?;
        self.cluster
            .validate_step_bindings(&job, &step_nodes)
            .map_err(|error| Status::failed_precondition(error.to_string()))?;
        let target_node = step_nodes
            .first()
            .cloned()
            .ok_or_else(|| Status::failed_precondition("resolved step has no nodes"))?;

        // Resolve the target agent address BEFORE creating the step: an unregistered node returns a
        // retryable Unavailable and the client retries the whole call, so resolving first keeps a
        // failed attempt from leaking a step per retry.
        let node = self.cluster.get_node(&target_node).ok_or_else(|| {
            Status::unavailable(format!("node {target_node} is not currently registered"))
        })?;
        let node_addr = node_comm_socket(&node, &target_node)?;
        refuse_tmpfs_on_old_agent(
            resolve_step_container(req.container.clone(), &job.spec).as_ref(),
            &node,
            &target_node,
        )?;

        let step_id = self.cluster.allocate_step_id(job_id);

        let step = spur_core::step::JobStep {
            job_id,
            step_id,
            name: req.command.join(" "),
            state: spur_core::step::StepState::Running,
            num_tasks: req.num_tasks.max(1),
            cpus_per_task: req.cpus_per_task.max(1),
            resources: spur_core::resource::ResourceAllocations::default(),
            nodes: step_nodes.clone(),
            distribution: spur_core::step::TaskDistribution::Block,
            start_time: Some(chrono::Utc::now()),
            end_time: None,
            exit_code: None,
            pty: req.pty,
            job_shell: req.job_shell && req.pty && job.is_standalone_pty(),
        };

        self.cluster
            .create_step(step)
            .map_err(|e| Status::internal(format!("failed to create job step: {e}")))?;

        let execution_credential = crate::native_keys::sign_step_credential(
            &self.cluster.config().cluster_name,
            &job,
            step_id,
            &req.command,
            &step_nodes,
            req.container
                .as_ref()
                .map(|c| c.image.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| job.spec.container_image.as_deref().unwrap_or("")),
        )
        .map_err(|e| Status::internal(format!("failed to sign step credential: {e}")))?;

        // Resolve the effective container so the interactive-PTY client can forward it
        // to the agent: the agent connects directly (bypassing the controller) and cannot
        // see the parent job spec to inherit `salloc/sbatch --container-image`.
        let container = resolve_step_container(req.container.clone(), &job.spec);

        Ok(Response::new(CreateJobStepResponse {
            step_id,
            node_addr,
            container,
            execution_credential,
        }))
    }

    async fn complete_job_step(
        &self,
        request: Request<CompleteJobStepRequest>,
    ) -> Result<Response<()>, Status> {
        if let Route::Forward = self.route(&request) {
            return self.forward_to_leader(request).await;
        }

        let __identity = Self::verified_identity(&request).cloned();
        let mut req = request.into_inner();
        Self::authoritative_user(&mut req.user, __identity.as_ref());
        Self::authoritative_unix(&mut req.uid, None, __identity.as_ref());
        let job_id = req.job_id;

        let job = self
            .cluster
            .get_job(job_id)
            .ok_or_else(|| Status::not_found(format!("job {} not found", job_id)))?;

        spur_core::auth::check_job_caller(
            &req.user,
            Some(req.uid),
            self.caller_is_operator(__identity.as_ref()),
            &job.spec.user,
            job.spec.uid,
            __identity.as_ref(),
            "complete a step in",
        )
        .map_err(|e| Status::permission_denied(e.to_string()))?;

        // Owning the job is not licence to address any step id: reserved ids
        // belong to the batch, extern, and interactive steps.
        if !spur_core::step::is_user_step(req.step_id) {
            return Err(Status::invalid_argument(format!(
                "step {} is reserved and cannot be completed by a client",
                req.step_id
            )));
        }
        let step = self.cluster.get_step(job_id, req.step_id).ok_or_else(|| {
            Status::not_found(format!("step {}.{} not found", job_id, req.step_id))
        })?;
        // Best-effort fast path; the WAL apply enforces this once the job ends.
        if step.state.is_terminal() {
            return Ok(Response::new(()));
        }

        // RunStep records dispatched steps itself; a client may only abandon one or close its PTY step.
        if !req.cancelled && !step.pty {
            return Err(Status::invalid_argument(format!(
                "step {}.{} is recorded by the controller; a client may only cancel it",
                job_id, req.step_id
            )));
        }

        // Ending the step there may free a node the run kept for it, so its nodes, not
        // the client, have to confirm it gone before the end is recorded.
        let confirm_first = crate::cluster::keeps_nodes_for_steps(&job);
        if !confirm_first {
            self.cluster
                .record_step_complete(job_id, req.step_id, req.exit_code, false, req.cancelled)
                .map_err(|e| Status::internal(format!("failed to record step completion: {e}")))?;
        }

        // srun abandoning a step may have left an admitted retry running (or
        // about to claim) on its nodes: stop it there too, not just in the
        // controller's record.
        if req.cancelled && !step.nodes.is_empty() {
            crate::scheduler_loop::cancel_step_on_nodes(
                &self.cluster,
                job_id,
                job.run_attempt,
                req.step_id,
                &step.nodes,
                15,
            )
            .await;
        }

        let claim = confirm_first
            .then(|| {
                StepEndConfirmation::claim(&self.cluster, job_id, job.run_attempt, req.step_id)
            })
            .flatten();
        if let Some(claim) = claim {
            let kill_wait = crate::scheduler_loop::graceful_kill_wait_secs(
                &self.cluster.config().scheduler,
                &job,
            );
            tokio::spawn(record_step_end_once_gone(
                claim,
                step,
                job.spec.user.clone(),
                std::time::Duration::from_secs(u64::from(kill_wait)),
                req.exit_code,
                req.cancelled,
            ));
        }

        Ok(Response::new(()))
    }

    async fn create_partition(
        &self,
        request: Request<CreatePartitionRequest>,
    ) -> Result<Response<()>, Status> {
        if let Route::Forward = self.route(&request) {
            return self.forward_to_leader(request).await;
        }

        self.require_admin(&request, "create partition")?;

        let audit = crate::audit::slot(&request);
        let req = request.into_inner();
        annotate(
            &audit,
            Annotation::new(
                &req.name,
                txn::requested(&[
                    (
                        "nodes",
                        (!req.nodes.is_empty()).then(|| req.nodes.clone().into()),
                    ),
                    (
                        "selector",
                        (!req.selector.is_empty()).then(|| serde_json::json!(req.selector)),
                    ),
                    (
                        "max_time",
                        (!req.max_time.is_empty()).then(|| req.max_time.clone().into()),
                    ),
                ]),
            ),
        );

        if req.nodes.is_empty() && req.selector.is_empty() {
            return Err(Status::invalid_argument(
                "partition must specify at least one of nodes or selector",
            ));
        }

        let max_time_minutes = if req.max_time.is_empty()
            || req.max_time.eq_ignore_ascii_case("INFINITE")
            || req.max_time.eq_ignore_ascii_case("UNLIMITED")
        {
            None
        } else {
            Some(
                spur_core::config::parse_time_minutes(&req.max_time).ok_or_else(|| {
                    Status::invalid_argument(format!("invalid max_time: {}", req.max_time))
                })?,
            )
        };

        let default_time_minutes = if req.default_time.is_empty() {
            None
        } else {
            Some(
                spur_core::config::parse_time_minutes(&req.default_time).ok_or_else(|| {
                    Status::invalid_argument(format!("invalid default_time: {}", req.default_time))
                })?,
            )
        };

        let state = match req.state.to_uppercase().as_str() {
            "" | "UP" => spur_core::partition::PartitionState::Up,
            "DOWN" => spur_core::partition::PartitionState::Down,
            "DRAIN" => spur_core::partition::PartitionState::Drain,
            "INACTIVE" => spur_core::partition::PartitionState::Inactive,
            other => {
                return Err(Status::invalid_argument(format!(
                    "unknown partition state '{}'; expected UP, DOWN, DRAIN, or INACTIVE",
                    other
                )))
            }
        };

        let preempt_mode = spur_core::partition::parse_preempt_mode(&req.preempt_mode)
            .map_err(Status::invalid_argument)?;
        let limits = create_request_limits(&req)?;

        let mut partition = spur_core::partition::Partition {
            name: req.name,
            state,
            is_default: req.is_default,
            nodes: req.nodes,
            selector: req.selector.into_iter().collect(),
            max_time_minutes,
            default_time_minutes,
            // A literal 0 means "no limit" (matches the update-partition
            // contract) rather than a partition that can never run a job.
            max_nodes: req.max_nodes.filter(|&n| n != 0),
            min_nodes: if req.min_nodes == 0 { 1 } else { req.min_nodes },
            allow_accounts: req.allow_accounts,
            allow_groups: req.allow_groups,
            deny_accounts: req.deny_accounts,
            deny_qos: req.deny_qos,
            allow_qos: req.allow_qos,
            priority_tier: req.priority_tier,
            preempt_mode,
            preempt_exempt_time: req.preempt_exempt_time,
            grace_time: req.grace_time,
            qos: Some(req.qos).filter(|q| !q.is_empty()),
            ..Default::default()
        };
        limits.apply_to(&mut partition);

        self.cluster
            .create_partition(partition)
            .map_err(partition_rpc_status)?;

        Ok(Response::new(()))
    }

    async fn update_partition(
        &self,
        request: Request<UpdatePartitionRequest>,
    ) -> Result<Response<()>, Status> {
        if let Route::Forward = self.route(&request) {
            return self.forward_to_leader(request).await;
        }

        self.require_admin(&request, "update partition")?;

        let audit = crate::audit::slot(&request);
        let req = request.into_inner();
        let grace_time = partition_grace_time_update(req.grace_time, req.clear_grace_time)?;
        annotate(
            &audit,
            Annotation::new(
                &req.name,
                txn::requested(&[
                    ("state", req.state.clone().map(Into::into)),
                    ("nodes", req.nodes.clone().map(Into::into)),
                    ("max_time", req.max_time.clone().map(Into::into)),
                ]),
            ),
        );

        let limits = update_request_limits(&req);
        let state = req
            .state
            .map(|s| match s.to_uppercase().as_str() {
                v @ ("UP" | "DOWN" | "DRAIN" | "INACTIVE") => Ok(v.to_string()),
                other => Err(Status::invalid_argument(format!(
                    "unknown partition state '{}'; expected UP, DOWN, DRAIN, or INACTIVE",
                    other
                ))),
            })
            .transpose()?;

        let preempt_mode = req
            .preempt_mode
            .map(|pm| {
                spur_core::partition::parse_preempt_mode(&pm)
                    .map(|mode| spur_core::partition::preempt_mode_str(mode).to_string())
                    .map_err(Status::invalid_argument)
            })
            .transpose()?;

        let max_time = req.max_time;
        let allow_accounts = if req.set_allow_accounts {
            Some(req.allow_accounts)
        } else {
            None
        };
        let allow_groups = if req.set_allow_groups {
            Some(req.allow_groups)
        } else {
            None
        };
        let deny_accounts = if req.set_deny_accounts {
            Some(req.deny_accounts)
        } else {
            None
        };
        let deny_qos = if req.set_deny_qos {
            Some(req.deny_qos)
        } else {
            None
        };
        let allow_qos = if req.set_allow_qos {
            Some(req.allow_qos)
        } else {
            None
        };
        let (max_nodes, clear_max_nodes) =
            resolve_max_nodes_update(req.max_nodes_value, req.clear_max_nodes);

        let selector = if req.set_selector || !req.selector.is_empty() {
            Some(req.selector.into_iter().collect())
        } else {
            None
        };
        // Match create_partition's "0 means unset, not literally zero" rule.
        let min_nodes = req.min_nodes.map(|mn| if mn == 0 { 1 } else { mn });

        self.cluster
            .update_partition(
                &req.name,
                req.nodes,
                selector,
                state,
                req.is_default,
                max_time,
                req.default_time,
                max_nodes,
                clear_max_nodes,
                min_nodes,
                allow_accounts,
                allow_groups,
                deny_accounts,
                deny_qos,
                allow_qos,
                req.priority_tier,
                preempt_mode,
                if req.clear_preempt_exempt_time {
                    Some(None)
                } else {
                    req.preempt_exempt_time.map(Some)
                },
                grace_time,
                limits,
                req.qos.map(|q| Some(q).filter(|q| !q.is_empty())),
            )
            .map_err(partition_rpc_status)?;

        Ok(Response::new(()))
    }

    async fn delete_partition(
        &self,
        request: Request<DeletePartitionRequest>,
    ) -> Result<Response<()>, Status> {
        if let Route::Forward = self.route(&request) {
            return self.forward_to_leader(request).await;
        }

        self.require_admin(&request, "delete partition")?;

        let audit = crate::audit::slot(&request);
        let name = request.into_inner().name;
        annotate(&audit, Annotation::new(&name, txn::delete_details(None)));
        self.cluster
            .delete_partition(&name)
            .map_err(partition_rpc_status)?;

        Ok(Response::new(()))
    }

    async fn reconfigure(&self, request: Request<()>) -> Result<Response<()>, Status> {
        if let Route::Forward = self.route(&request) {
            return self.forward_to_leader(request).await;
        }

        self.require_admin(&request, "reconfigure")?;

        let cluster = self.cluster.clone();
        tokio::task::spawn_blocking(move || cluster.reconfigure())
            .await
            .map_err(|error| Status::internal(format!("reconfigure task failed: {error}")))?
            .map_err(
                |e| match e.downcast_ref::<crate::cluster::NodeInventoryError>() {
                    Some(crate::cluster::NodeInventoryError::Invalid(_)) => {
                        Status::invalid_argument(e.to_string())
                    }
                    Some(crate::cluster::NodeInventoryError::Refused(_)) => {
                        Status::failed_precondition(e.to_string())
                    }
                    None => Status::internal(e.to_string()),
                },
            )?;

        Ok(Response::new(()))
    }

    async fn create_reservation(
        &self,
        request: Request<CreateReservationRequest>,
    ) -> Result<Response<()>, Status> {
        if let Route::Forward = self.route(&request) {
            return self.forward_to_leader(request).await;
        }

        let identity = Self::verified_identity(&request).cloned();
        let audit = crate::audit::slot(&request);
        let mut req = request.into_inner();
        Self::authoritative_user(&mut req.user, identity.as_ref());

        annotate(
            &audit,
            Annotation::new(
                &req.name,
                txn::create_details(
                    &req.start_time,
                    req.duration_minutes,
                    &req.nodes,
                    &req.accounts,
                    &req.users,
                    &req.flags,
                    &req.partition,
                ),
            )
            .asserted_actor(&req.user),
        );
        self.require_reservation_manager(&req.user, identity.as_ref())
            .await?;

        self.build_and_create_reservation(req)
            .map(|()| Response::new(()))
    }

    async fn update_reservation(
        &self,
        request: Request<UpdateReservationRequest>,
    ) -> Result<Response<()>, Status> {
        if let Route::Forward = self.route(&request) {
            return self.forward_to_leader(request).await;
        }

        let identity = Self::verified_identity(&request).cloned();
        let audit = crate::audit::slot(&request);
        let mut req = request.into_inner();
        Self::authoritative_user(&mut req.user, identity.as_ref());

        annotate(
            &audit,
            Annotation::new(
                &req.name,
                txn::update_details(
                    req.duration_minutes,
                    &req.add_nodes,
                    &req.remove_nodes,
                    &req.add_users,
                    &req.remove_users,
                    &req.add_accounts,
                    &req.remove_accounts,
                ),
            )
            .asserted_actor(&req.user),
        );
        self.require_reservation_manager(&req.user, identity.as_ref())
            .await?;

        self.cluster
            .update_reservation(
                &req.name,
                req.duration_minutes,
                &req.add_nodes,
                &req.remove_nodes,
                &req.add_users,
                &req.remove_users,
                &req.add_accounts,
                &req.remove_accounts,
            )
            .map_err(reservation_rpc_status)
            .map(|()| Response::new(()))
    }

    async fn delete_reservation(
        &self,
        request: Request<DeleteReservationRequest>,
    ) -> Result<Response<()>, Status> {
        if let Route::Forward = self.route(&request) {
            return self.forward_to_leader(request).await;
        }

        let identity = Self::verified_identity(&request).cloned();
        let audit = crate::audit::slot(&request);
        let mut req = request.into_inner();
        Self::authoritative_user(&mut req.user, identity.as_ref());

        annotate(
            &audit,
            Annotation::new(&req.name, txn::delete_details(None)).asserted_actor(&req.user),
        );
        self.require_reservation_manager(&req.user, identity.as_ref())
            .await?;

        self.cluster
            .delete_reservation(&req.name)
            .map_err(reservation_rpc_status)
            .map(|()| Response::new(()))
    }

    async fn list_reservations(
        &self,
        request: Request<ListReservationsRequest>,
    ) -> Result<Response<ListReservationsResponse>, Status> {
        let forward = self.prepare_read(&request);
        let meta = request.metadata().clone();
        let path = rpc_path(&request);
        let identity = Self::verified_identity(&request).cloned();
        let req = request.into_inner();
        if let Some(resp) = self
            .forward_read(meta, forward.then(|| req.clone()), identity.clone(), path)
            .await
        {
            return Ok(resp);
        }
        let name = req.name.trim();
        let visible = reservation_visibility(&self.cluster, identity.as_ref());
        let reservations = self.cluster.get_reservations();
        let now = Utc::now();
        let infos: Vec<ReservationInfo> = reservations
            .iter()
            .filter(|r| (name.is_empty() || r.name == name) && visible(r))
            .map(|r| ReservationInfo {
                name: r.name.clone(),
                start_time: r.start_time.to_rfc3339(),
                end_time: r.end_time.to_rfc3339(),
                nodes: r.nodes.join(","),
                accounts: r.accounts.join(","),
                users: r.users.join(","),
                flags: r.flags.display_csv(),
                state: r.state_label(now).into(),
                owner: r.owner.clone(),
                partition: r.partition.clone().unwrap_or_default(),
            })
            .collect();
        Ok(Response::new(ListReservationsResponse {
            reservations: infos,
        }))
    }

    async fn exec_in_job(
        &self,
        request: Request<ExecInJobRequest>,
    ) -> Result<Response<ExecInJobResponse>, Status> {
        if let Route::Forward = self.route(&request) {
            return self.forward_to_leader(request).await;
        }

        let __identity = Self::verified_identity(&request).cloned();
        let audit = crate::audit::slot(&request);
        let mut req = request.into_inner();
        Self::authoritative_user(&mut req.user, __identity.as_ref());
        let job_id = req.job_id;
        annotate(
            &audit,
            Annotation::new(
                &job_id.to_string(),
                serde_json::json!({ "command": req.command.join(" ") }),
            )
            .asserted_actor(&req.user),
        );

        let job = self
            .cluster
            .get_job(job_id)
            .ok_or_else(|| Status::not_found(format!("job {} not found", job_id)))?;

        spur_core::auth::check_job_caller(
            &req.user,
            None,
            self.caller_is_operator(__identity.as_ref()),
            &job.spec.user,
            job.spec.uid,
            __identity.as_ref(),
            "exec into",
        )
        .map_err(|e| Status::permission_denied(e.to_string()))?;

        if job.state != spur_core::job::JobState::Running {
            return Err(Status::failed_precondition(format!(
                "job {} is not running (state: {})",
                job_id, job.state
            )));
        }

        // Not allocated_nodes: a node that already reported has finished its part
        // of the job, and may already belong to another one.
        let node_name =
            job.running_nodes().into_iter().next().ok_or_else(|| {
                Status::internal(format!("job {} has no allocated nodes", job_id))
            })?;

        let node = self
            .cluster
            .get_node(&node_name)
            .ok_or_else(|| Status::not_found(format!("node {} not found", node_name)))?;
        let agent_addr = node_comm_http_url(&node, &node_name)?;

        let mut agent = crate::agent_client::connect(agent_addr.clone())
            .await
            .map_err(|e| {
                Status::unavailable(format!("cannot reach agent at {}: {}", agent_addr, e))
            })?;

        let resp = agent
            .exec_in_job(ExecInJobRequest {
                job_id,
                command: req.command,
                user: req.user,
            })
            .await
            .map_err(|e| Status::internal(format!("exec failed: {}", e)))?;

        Ok(resp)
    }

    /// Route a step from srun to the job's allocated nodes. Unlike ExecInJob,
    /// the job may not have a tracked process — salloc allocations only exist
    /// as scheduler bookkeeping.
    async fn run_step(
        &self,
        request: Request<RunStepRequest>,
    ) -> Result<Response<RunStepResponse>, Status> {
        if let Route::Forward = self.route(&request) {
            return self.forward_to_leader(request).await;
        }

        let __identity = Self::verified_identity(&request).cloned();
        let audit = crate::audit::slot(&request);
        let mut req = request.into_inner();
        Self::authoritative_user(&mut req.user, __identity.as_ref());
        Self::authoritative_unix(&mut req.uid, None, __identity.as_ref());
        let job_id = req.job_id;
        annotate(
            &audit,
            Annotation::new(
                &job_id.to_string(),
                serde_json::json!({ "command": req.command.join(" ") }),
            )
            .asserted_actor(&req.user),
        );

        let job = self
            .cluster
            .get_job(job_id)
            .ok_or_else(|| Status::not_found(format!("job {} not found", job_id)))?;

        // A step executes arbitrary commands on the job's allocated nodes, so the
        // caller must own the target job — same gate as create_job_step / exec_in_job.
        spur_core::auth::check_job_caller(
            &req.user,
            Some(req.uid),
            self.caller_is_operator(__identity.as_ref()),
            &job.spec.user,
            job.spec.uid,
            __identity.as_ref(),
            "run a step in",
        )
        .map_err(|e| Status::permission_denied(e.to_string()))?;

        normalize_step_mounts(req.container.as_mut())?;

        // Not allocated_nodes: a node that already reported has finished its part
        // of the job, and may already belong to another one.
        let running_nodes = job.running_nodes();
        if running_nodes.is_empty() {
            return Err(Status::failed_precondition(format!(
                "job {} has no allocated nodes — is the allocation still active?",
                job_id
            )));
        }

        let step = self
            .cluster
            .get_steps(job_id)
            .into_iter()
            .find(|s| s.step_id == req.step_id)
            .ok_or_else(|| {
                Status::not_found(format!("step {} not found for job {}", req.step_id, job_id))
            })?;

        if step.state.is_terminal() {
            return settle_terminal_step(&self.cluster, &job, &step)
                .await
                .map(Response::new);
        }

        validate_step_nodes_for_run(
            job_id,
            req.step_id,
            step.state,
            &step.nodes,
            &running_nodes,
            &job.finished_nodes(),
        )
        .map_err(Status::failed_precondition)?;
        self.cluster
            .validate_step_bindings(&job, &step.nodes)
            .map_err(|error| Status::failed_precondition(error.to_string()))?;

        let num_nodes = step.nodes.len() as u32;
        let plan = build_step_task_plan(step.num_tasks, num_nodes, step.distribution);
        if plan.is_empty() {
            return Err(Status::failed_precondition(format!(
                "step {} for job {} has no tasks to run",
                req.step_id, job_id
            )));
        }

        let step_num_tasks = step.num_tasks;
        let command = req.command.clone();
        let work_dir = req.work_dir.clone();
        let environment = req.environment.clone();
        let uid = req.uid;
        let gid = req.gid;
        let step_id = req.step_id;
        let label = req.label;
        let job_mpi = job.spec.mpi.as_deref().unwrap_or(spur_core::mpi::MPI_NONE);
        let mpi = spur_core::mpi::resolve_step_mpi(req.mpi.as_str(), job_mpi).to_string();
        let step_container = resolve_step_container(req.container.clone(), &job.spec);
        let pmix_tmpdir = self.cluster.config().mpi.pmix_tmpdir.clone();
        let modex_connect_timeout_secs = self.cluster.config().mpi.modex_connect_timeout_secs;
        let modex_fence_timeout_secs = self.cluster.config().mpi.modex_fence_timeout_secs;
        let modex_verify_timeout_secs = self.cluster.config().mpi.modex_verify_timeout_secs;

        struct NodeDispatch {
            node_name: String,
            agent_addr: String,
            node_tasks: spur_core::task_launch::NodeStepTasks,
        }

        let mut dispatches = Vec::new();
        let mut dispatch_errors = Vec::new();

        match map_step_plan_to_nodes(&step.nodes, &plan, job_id, step_id) {
            Ok(targets) => {
                for (node_name, node_tasks) in targets {
                    let Some(node) = self.cluster.get_node(&node_name) else {
                        dispatch_errors.push(format!("node {node_name} not found"));
                        continue;
                    };
                    let agent_addr = match node_comm_http_url(&node, &node_name) {
                        Ok(url) => url,
                        Err(e) => {
                            dispatch_errors.push(format!("node {node_name}: {e}"));
                            continue;
                        }
                    };
                    refuse_tmpfs_on_old_agent(step_container.as_ref(), &node, &node_name)?;
                    if step_takes_own_share(req.resources.as_ref())
                        && !node.supports(spur_core::node::CAP_STEP_RESOURCES)
                    {
                        let message = if matches!(
                            node.source,
                            spur_core::node::NodeSource::Kubernetes { .. }
                        ) {
                            format!(
                                "typed steps (-c, --mem*, --cpus-per-gpu, --gpus*) are not \
                                 supported on Kubernetes-backed node {node_name}"
                            )
                        } else {
                            format!(
                                "this step asks for its own CPU, memory or GPU share, which \
                                 spurd on {node_name} cannot enforce: upgrade spurd on {node_name}"
                            )
                        };
                        return Err(Status::failed_precondition(message));
                    }
                    dispatches.push(NodeDispatch {
                        node_name,
                        agent_addr,
                        node_tasks,
                    });
                }
            }
            Err(errors) => dispatch_errors.extend(errors),
        }

        if !dispatch_errors.is_empty() {
            return Err(Status::failed_precondition(format!(
                "srun step dispatch setup failed: {}",
                dispatch_errors.join("; ")
            )));
        }

        // Two-phase dispatch: a typed, non-overlap step claims its share on every
        // node first, so a busy node waits rather than leaving a sibling running.
        let step_claim_targets: Vec<step_claims::ClaimTarget> = dispatches
            .iter()
            .map(|d| step_claims::ClaimTarget {
                node_name: d.node_name.clone(),
                agent_addr: d.agent_addr.clone(),
                tasks_on_node: d.node_tasks.tasks_on_node,
            })
            .collect();
        let mut claimed_nodes: Vec<String> = Vec::new();
        // Gates both running the claim phase below and releasing afterward:
        // an untyped or overlap step never claims, so it must never release.
        let claim_phase_ran = step_takes_own_share(req.resources.as_ref()) && !req.overlap;
        // Releases every target if this future is dropped (e.g. srun killed)
        // before the claims are handed to the RunCommand dispatch below —
        // backstops the explicit releases on every return path in between.
        let mut claim_release_guard: Option<step_claims::StepClaimReleaseGuard> = None;
        if claim_phase_ran {
            claim_release_guard = Some(step_claims::StepClaimReleaseGuard::new(
                step_claim_targets.clone(),
                job_id,
                job.run_attempt,
                step_id,
            ));
            let claim_request = ClaimStepRequest {
                job_id,
                step_id,
                run_attempt: job.run_attempt,
                num_tasks: 0,
                nodelist: step.nodes.join(","),
                resources: req.resources.clone(),
                execution_credential: req.execution_credential.clone(),
                release: false,
                // Outlasts the claim phase plus the PMIx prepare, each bounded by the deadline.
                ttl_secs: crate::scheduler_loop::dispatch_deadline(&self.cluster).map_or(0, |d| {
                    d.as_secs()
                        .saturating_mul(2)
                        .saturating_add(30)
                        .min(u32::MAX.into()) as u32
                }),
            };
            match step_claims::claim_on_nodes(
                &step_claim_targets,
                claim_request,
                crate::scheduler_loop::dispatch_deadline(&self.cluster),
            )
            .await
            {
                step_claims::ClaimVerdict::Busy { message } => {
                    step_claims::release_on_nodes(
                        &step_claim_targets,
                        job_id,
                        job.run_attempt,
                        step_id,
                    )
                    .await;
                    if let Some(guard) = claim_release_guard.as_mut() {
                        guard.disarm();
                    }
                    if !req.wait_if_busy {
                        if let Err(e) = self
                            .cluster
                            .record_step_complete(job_id, step_id, 0, false, true)
                        {
                            warn!(job_id, step_id, error = %e, "failed to record step completion");
                        }
                    }
                    return Err(spur_proto::step_share_busy(message));
                }
                step_claims::ClaimVerdict::Refused { failures } => {
                    step_claims::release_on_nodes(
                        &step_claim_targets,
                        job_id,
                        job.run_attempt,
                        step_id,
                    )
                    .await;
                    if let Some(guard) = claim_release_guard.as_mut() {
                        guard.disarm();
                    }
                    let failure_codes: Vec<Code> = failures.iter().map(|s| s.code()).collect();
                    let messages: Vec<String> =
                        failures.iter().map(|s| s.message().to_string()).collect();
                    return finish_failed_step(
                        &self.cluster,
                        job_id,
                        step_id,
                        &[],
                        &failure_codes,
                        &messages,
                        1,
                        false,
                        String::new(),
                        format!("srun step dispatch errors:\n{}\n", messages.join("\n")),
                        req.resources.as_ref(),
                    );
                }
                step_claims::ClaimVerdict::Claimed(nodes) => {
                    claimed_nodes = nodes;
                }
            }
        }

        let run_attempt = job.run_attempt;
        let step_nodelist = step.nodes.join(",");

        // Everything from here through PMIx prepare can fail after the claim
        // phase above already holds `claimed_nodes` on the agents; any error
        // must release them before returning, or they sit until their TTL.
        let pmix_setup: Result<
            (
                bool,
                Vec<Option<spur_proto::proto::PmixLaunchPlan>>,
                Option<pmix_dispatch::PmixPreparedReleaseGuard>,
            ),
            Status,
        > = async {
            let pmix_peers = if mpi == MPI_PMIX {
                Some(
                    spur_core::mpi::PmixStepPeers::from_participants(
                        dispatches
                            .iter()
                            .map(|dispatch| dispatch.node_tasks.node_index)
                            .collect(),
                        |idx| {
                            let name = step.nodes.get(idx as usize)?;
                            self.cluster
                                .get_node(name)
                                .and_then(|n| n.comm_addr().map(str::to_string))
                        },
                    )
                    .map_err(Status::failed_precondition)?,
                )
            } else {
                None
            };
            let needs_pmix_prepare = pmix_peers.as_ref().is_some_and(|peers| {
                step_needs_pmix_prepare(
                    peers.num_nodes,
                    job.spec.mpi.as_deref(),
                    job.allocated_nodes.len() as u32,
                    job.script_placement(),
                )
            });

            let dispatch_pmix_plans: Vec<Option<spur_proto::proto::PmixLaunchPlan>> =
                if let Some(peers) = pmix_peers.as_ref() {
                    dispatches
                        .iter()
                        .map(|node_dispatch| {
                            let local = spur_core::mpi::pmix_local_dispatch_for_step(
                                peers,
                                node_dispatch.node_tasks.node_index,
                                job_id,
                                step.step_id,
                                step_num_tasks,
                                node_dispatch.node_tasks.task_offset,
                                node_dispatch.node_tasks.tasks_on_node,
                                pmix_tmpdir.clone(),
                                uid,
                                gid,
                                modex_connect_timeout_secs,
                                modex_fence_timeout_secs,
                                modex_verify_timeout_secs,
                            )
                            .map_err(Status::failed_precondition)?;
                            spur_core::mpi::build_validated_pmix_plan_proto(mpi.as_str(), local)
                                .map_err(Status::failed_precondition)?
                                .ok_or_else(|| {
                                    Status::failed_precondition("job is not configured for PMIx")
                                })
                                .map(Some)
                        })
                        .collect::<Result<Vec<_>, Status>>()?
                } else {
                    vec![None; dispatches.len()]
                };

            if !needs_pmix_prepare {
                return Ok((needs_pmix_prepare, dispatch_pmix_plans, None));
            }

            if let Some(detail) = pmix_dispatch::multi_node_pmix_unsupported(
                dispatches.iter().filter_map(|dispatch| {
                    self.cluster
                        .get_node(&dispatch.node_name)
                        .map(|node| node.source.clone())
                }),
            ) {
                return Err(Status::failed_precondition(detail));
            }

            let prepare_nodes: Vec<PmixPrepareNode> = dispatches
                .iter()
                .zip(&dispatch_pmix_plans)
                .map(|(node_dispatch, pmix_plan)| {
                    Ok(PmixPrepareNode {
                        node_name: node_dispatch.node_name.clone(),
                        agent_addr: node_dispatch.agent_addr.clone(),
                        pmix_plan: pmix_plan.clone().ok_or_else(|| {
                            Status::failed_precondition("job is not configured for PMIx")
                        })?,
                    })
                })
                .collect::<Result<Vec<_>, Status>>()?;
            if prepare_nodes.len() != dispatches.len() {
                return Err(Status::failed_precondition(
                    "multi-node PMIx step missing launch plan for one or more nodes",
                ));
            }
            if let Err(detail) = pmix_dispatch::prepare_pmix_on_nodes(
                job_id,
                run_attempt,
                prepare_nodes,
                crate::scheduler_loop::dispatch_deadline(&self.cluster),
            )
            .await
            {
                return Err(Status::failed_precondition(format!(
                    "PMIx prepare failed: {detail}"
                )));
            }
            let addrs: Vec<String> = dispatches.iter().map(|d| d.agent_addr.clone()).collect();
            Ok((
                needs_pmix_prepare,
                dispatch_pmix_plans,
                Some(pmix_dispatch::PmixPreparedReleaseGuard::new(job_id, addrs)),
            ))
        }
        .await;

        let (needs_pmix_prepare, dispatch_pmix_plans, mut pmix_prepare_guard) = match pmix_setup {
            Ok(v) => v,
            Err(e) => {
                if claim_phase_ran {
                    step_claims::release_on_nodes(
                        &step_claim_targets,
                        job_id,
                        job.run_attempt,
                        step_id,
                    )
                    .await;
                    if let Some(guard) = claim_release_guard.as_mut() {
                        guard.disarm();
                    }
                }
                return Err(e);
            }
        };

        // A cancelled or otherwise-ended step must not dispatch once every
        // node has claimed — release the claims and replay the step's
        // already-settled outcome instead of starting it.
        if let Some(settled) = self
            .cluster
            .get_step(job_id, step_id)
            .filter(|s| s.state.is_terminal())
        {
            if claim_phase_ran {
                step_claims::release_on_nodes(
                    &step_claim_targets,
                    job_id,
                    job.run_attempt,
                    step_id,
                )
                .await;
                if let Some(guard) = claim_release_guard.as_mut() {
                    guard.disarm();
                }
            }
            return settle_terminal_step(&self.cluster, &job, &settled)
                .await
                .map(Response::new);
        }

        // Claims are handed to the RunCommand dispatch below (each agent
        // consumes its own via `claimed`); a drop past this point must not
        // re-release what RunCommand now owns.
        if let Some(guard) = claim_release_guard.as_mut() {
            guard.disarm();
        }

        let mut set = tokio::task::JoinSet::new();
        for (dispatch, pmix_plan) in dispatches.iter().zip(dispatch_pmix_plans) {
            let node_name = dispatch.node_name.clone();
            let claimed = claimed_nodes.contains(&dispatch.node_name);
            let agent_addr = dispatch.agent_addr.clone();
            let node_tasks = dispatch.node_tasks.clone();
            let command = command.clone();
            let work_dir = work_dir.clone();
            let environment = environment.clone();
            let step_mpi = mpi.clone();
            let container = step_container.clone();
            let resources = req.resources.clone();
            let step_nodelist = step_nodelist.clone();
            let step_user = job.spec.user.clone();
            let execution_credential = req.execution_credential.clone();
            let overlap = req.overlap;
            set.spawn(async move {
                let mut agent = crate::agent_client::connect(agent_addr.clone())
                    .await
                    .map_err(|e| {
                        Status::unavailable(format!("cannot reach agent at {}: {}", agent_addr, e))
                    })?;

                let launched = agent
                    .run_command(RunCommandRequest {
                        command: command.clone(),
                        uid,
                        gid,
                        work_dir: work_dir.clone(),
                        environment: environment.clone(),
                        job_id,
                        num_tasks: node_tasks.tasks_on_node,
                        task_offset: node_tasks.task_offset,
                        step_id,
                        step_num_tasks,
                        label,
                        pmix_plan,
                        mpi: step_mpi.clone(),
                        pmix_prepared: needs_pmix_prepare,
                        container,
                        nodelist: step_nodelist.clone(),
                        execution_credential: execution_credential.clone(),
                        resources,
                        overlap,
                        claimed,
                    })
                    .await;

                let agent_resp = match launched {
                    Ok(response) => response.into_inner(),
                    Err(error) if is_agent_connection_loss(&error) => {
                        warn!(
                            job_id,
                            step_id,
                            node = %node_name,
                            %error,
                            "lost the step's agent mid-run; re-attaching"
                        );
                        reawait_step(&agent_addr, job_id, run_attempt, step_id, &step_user).await?
                    }
                    Err(error) => {
                        let message =
                            format!("run_command on {} failed: {}", node_name, error.message());
                        // Status::new drops metadata, so the busy marker must be
                        // reapplied rather than just carried on the rewrapped error.
                        return Err(if spur_proto::is_step_share_busy(&error) {
                            spur_proto::step_share_busy(message)
                        } else {
                            Status::new(error.code(), message)
                        });
                    }
                };

                Ok::<_, Status>((node_name, agent_resp))
            });
        }

        let mut failure_codes = Vec::new();
        let mut busy_refusals = Vec::new();
        let mut oom_killed = false;
        let mut max_exit = 0i32;
        let mut stdout = String::new();
        let mut stderr = String::new();
        let mut ran_nodes = Vec::new();
        let step_node_names: Vec<String> = dispatches.iter().map(|d| d.node_name.clone()).collect();
        let mut step_abort_sent = false;

        while let Some(result) = set.join_next().await {
            match result {
                Ok(Ok((node_name, agent_resp))) => {
                    oom_killed |= agent_resp.oom_killed;
                    max_exit = max_exit.max(agent_resp.exit_code);
                    stdout.push_str(&agent_resp.stdout);
                    stderr.push_str(&agent_resp.stderr);
                    ran_nodes.push(node_name);
                }
                Ok(Err(e)) => {
                    warn!(job_id, step_id, error = %e, "step dispatch failed on one node");
                    let busy = spur_proto::is_step_share_busy(&e);
                    failure_codes.push(e.code());
                    busy_refusals.push(busy);
                    dispatch_errors.push(e.message().to_string());
                    max_exit = max_exit.max(1);
                    // A busy node started nothing; cancelling it would tombstone
                    // the launch acceptance the retry needs.
                    if !busy && !step_abort_sent {
                        step_abort_sent = true;
                        crate::scheduler_loop::cancel_step_on_nodes(
                            &self.cluster,
                            job_id,
                            run_attempt,
                            step_id,
                            &step_node_names,
                            15,
                        )
                        .await;
                    }
                }
                Err(e) => {
                    warn!(job_id, step_id, error = %e, "step dispatch task panicked");
                    failure_codes.push(Code::Internal);
                    busy_refusals.push(false);
                    dispatch_errors.push(format!("step dispatch task panicked: {e}"));
                    max_exit = max_exit.max(1);
                    if !step_abort_sent {
                        step_abort_sent = true;
                        crate::scheduler_loop::cancel_step_on_nodes(
                            &self.cluster,
                            job_id,
                            run_attempt,
                            step_id,
                            &step_node_names,
                            15,
                        )
                        .await;
                    }
                }
            }
        }

        if !dispatch_errors.is_empty() {
            max_exit = max_exit.max(1);
            stderr.push_str(&format!(
                "srun step dispatch errors:\n{}\n",
                dispatch_errors.join("\n")
            ));
        }

        if needs_pmix_prepare {
            if let Some(guard) = pmix_prepare_guard.as_mut() {
                guard.disarm();
            }
            let addrs: Vec<String> = dispatches.iter().map(|d| d.agent_addr.clone()).collect();
            pmix_dispatch::release_pmix_on_agents(&addrs, job_id).await;
        }

        // Every node refused busy: the step never ran anywhere, so it stays
        // runnable for srun's retry rather than completing as failed.
        let busy_everywhere = ran_nodes.is_empty()
            && !busy_refusals.is_empty()
            && busy_refusals.iter().all(|busy| *busy);
        if busy_everywhere {
            if !req.wait_if_busy {
                if let Err(e) = self
                    .cluster
                    .record_step_complete(job_id, step_id, 0, false, true)
                {
                    warn!(job_id, step_id, error = %e, "failed to record step completion");
                }
            }
            return Err(spur_proto::step_share_busy(dispatch_errors.join("; ")));
        }
        // A node that refused busy started nothing, but another node may have
        // started (or refused for an unrelated reason): the step as a whole
        // cannot continue, so stop it where it did claim or run.
        if !step_abort_sent && busy_refusals.iter().any(|busy| *busy) {
            crate::scheduler_loop::cancel_step_on_nodes(
                &self.cluster,
                job_id,
                run_attempt,
                step_id,
                &step_node_names,
                15,
            )
            .await;
        }

        finish_failed_step(
            &self.cluster,
            job_id,
            step_id,
            &ran_nodes,
            &failure_codes,
            &dispatch_errors,
            max_exit,
            oom_killed,
            stdout,
            stderr,
            req.resources.as_ref(),
        )
    }

    // -- Native cluster (k0s) lifecycle. Leader-gated; record intent in the
    //    replicated k0s state and let the reconcile loop (cluster_k8s.rs) converge in 5b/5c. --
    async fn cluster_up(
        &self,
        request: Request<ClusterUpRequest>,
    ) -> Result<Response<ClusterUpResponse>, Status> {
        if let Route::Forward = self.route(&request) {
            return self.forward_to_leader(request).await;
        }
        let __identity = Self::verified_identity(&request).cloned();
        let mut req = request.into_inner();
        Self::authoritative_user(&mut req.caller, __identity.as_ref());
        self.require_k0s_admin(__identity.as_ref(), &req.caller, "k0s cluster up")?;
        self.require_k0s_reconcile("k0s cluster up")?;
        let state = self.cluster.k0s_state();
        let nodes = self.cluster.get_nodes();
        let assigned = nodes
            .iter()
            .any(|n| n.k0s_role.is_some() && n.k0s_cluster_job.is_none());

        // Teardown clears the recorded scope/CP but roles drain on later reconcile ticks; block a
        // re-up in that window so it can't reuse the emptied scope and silently enroll every node.
        if state.phase == spur_core::k0s::K0sPhase::Down && assigned {
            return Err(Status::failed_precondition(
                "cluster teardown is in progress; re-up is safe once no nodes show a k0s role \
                 in `spur k8s status`",
            ));
        }

        // Resolve the node scope fail-closed; a bare re-up of an assigned cluster keeps the recorded
        // scope, a fresh up with no selection = whole inventory. CP candidates are the in-scope members.
        let scope_requested =
            !req.nodes.is_empty() || !req.partition.is_empty() || !req.selector.is_empty();
        let member_nodes = if assigned && !scope_requested {
            state.member_nodes.clone()
        } else {
            crate::cluster_k8s::resolve_member_nodes(
                &nodes,
                &req.nodes,
                &req.partition,
                &req.selector,
            )
            .map_err(Status::invalid_argument)?
        };
        refuse_job_cluster_nodes(&self.cluster, &member_nodes)?;
        // The requested control-plane names (list and pin) are refused once below, with `requested_cp`.
        // Candidates: the resolved scope, or the whole inventory, minus every node a job cluster
        // holds (listed or roled) — one filter, so a bare up never elects a job cluster's node.
        let scoped: Vec<String> = if member_nodes.is_empty() {
            nodes.iter().map(|n| n.name.clone()).collect()
        } else {
            member_nodes.clone()
        };
        let held = crate::cluster_k8s::nodes_held_by_job_clusters(&self.cluster, &nodes);
        let candidates: Vec<String> = scoped.into_iter().filter(|n| !held.contains(n)).collect();

        // Resolve the HA control-plane set fail-closed BEFORE recording intent: an explicit node
        // list wins, else `--replicas` (or the config default) picks the lowest-named nodes.
        let explicit_override =
            !req.control_plane_nodes.is_empty() || req.control_plane_replicas.is_some();
        let replicas = req
            .control_plane_replicas
            .filter(|r| *r > 0)
            .unwrap_or(self.control_plane_replicas);
        let pinned = req
            .control_plane_node
            .clone()
            .or_else(|| state.control_plane_node.clone());
        let requested_cp: Vec<String> = req
            .control_plane_nodes
            .iter()
            .chain(&req.control_plane_node)
            .cloned()
            .collect();
        refuse_job_cluster_nodes(&self.cluster, &requested_cp)?;
        // A bare re-up of an assigned cluster targets the recorded set, so it stays idempotent
        // regardless of the config default; an explicit list/replica count is resolved and enforced.
        let cp_set = if assigned && !explicit_override {
            state.controllers()
        } else {
            crate::cluster_k8s::resolve_control_plane_set(
                candidates,
                &req.control_plane_nodes,
                pinned.as_deref(),
                replicas,
            )
            .map_err(Status::invalid_argument)?
        };
        refuse_job_cluster_nodes(&self.cluster, &cp_set)?;

        // A control-plane change after roles are assigned would leave an inconsistent topology
        // (provisioning skips assigned nodes); require `spur k8s down --reset` to re-elect.
        if assigned {
            let mut current = state.controllers();
            let mut want = cp_set.clone();
            current.sort();
            want.sort();
            if current != want {
                return Err(Status::failed_precondition(format!(
                    "control plane is already assigned ({}); tear the cluster down \
                     (spur k8s down --reset) before changing it to [{}]",
                    state.controllers().join(", "),
                    cp_set.join(", "),
                )));
            }
            if scope_requested && member_nodes != state.member_nodes {
                return Err(Status::failed_precondition(
                    "cluster membership is already assigned; tear the cluster down \
                     (spur k8s down --reset) before changing the node scope",
                ));
            }
            // Neither the control plane nor the scope changed: a bare or identically-scoped re-up
            // is a true no-op, so skip writing a redundant WAL entry.
            return Ok(Response::new(ClusterUpResponse {
                accepted: true,
                message: "k0s cluster already up with this control plane and scope".to_string(),
                nodes: crate::cluster_k8s::node_statuses(
                    &self.cluster,
                    crate::cluster_k8s::ClusterKey::Legacy,
                ),
            }));
        }

        let bootstrap = cp_set.first().cloned();
        self.cluster
            .set_k0s_phase(
                spur_core::k0s::K0sPhase::Provisioning,
                bootstrap,
                cp_set,
                member_nodes,
                false,
            )
            .map_err(|e| Status::internal(format!("set k0s phase: {e}")))?;
        Ok(Response::new(ClusterUpResponse {
            accepted: true,
            message: "k0s cluster provisioning requested".to_string(),
            nodes: crate::cluster_k8s::node_statuses(
                &self.cluster,
                crate::cluster_k8s::ClusterKey::Legacy,
            ),
        }))
    }

    async fn cluster_add_nodes(
        &self,
        request: Request<ClusterAddNodesRequest>,
    ) -> Result<Response<ClusterAddNodesResponse>, Status> {
        if let Route::Forward = self.route(&request) {
            return self.forward_to_leader(request).await;
        }
        let __identity = Self::verified_identity(&request).cloned();
        let audit = crate::audit::slot(&request);
        let mut req = request.into_inner();
        Self::authoritative_user(&mut req.caller, __identity.as_ref());
        annotate(
            &audit,
            Annotation::new(
                &req.nodes,
                txn::requested(&[
                    (
                        "partition",
                        (!req.partition.is_empty()).then(|| req.partition.clone().into()),
                    ),
                    (
                        "selector",
                        (!req.selector.is_empty()).then(|| serde_json::json!(req.selector)),
                    ),
                ]),
            )
            .asserted_actor(&req.caller),
        );
        self.require_k0s_admin(__identity.as_ref(), &req.caller, "k0s cluster add-nodes")?;
        self.require_k0s_reconcile("k0s cluster add-nodes")?;

        let state = self.cluster.k0s_state();
        // Online add only makes sense on a running cluster.
        if !matches!(
            state.phase,
            spur_core::k0s::K0sPhase::Ready | spur_core::k0s::K0sPhase::Provisioning
        ) {
            return Err(Status::failed_precondition(
                "cluster is not up; use `spur k8s up` to start it",
            ));
        }
        // A whole-inventory cluster (empty member_nodes) already enrolls every registered node, so a
        // node added later is picked up automatically — narrowing to an explicit set here would drop
        // the others. Direct the operator to the mechanism that already works.
        if state.member_nodes.is_empty() {
            return Err(Status::failed_precondition(
                "cluster enrolls all nodes; a newly-registered node joins automatically \
                 (no add-nodes needed on a whole-inventory cluster)",
            ));
        }

        // Resolve the requested nodes with the same union semantics as `spur k8s up` scope flags.
        let all_nodes = self.cluster.get_nodes();
        let requested = crate::cluster_k8s::resolve_member_nodes(
            &all_nodes,
            &req.nodes,
            &req.partition,
            &req.selector,
        )
        .map_err(Status::invalid_argument)?;
        if requested.is_empty() {
            return Err(Status::invalid_argument(
                "no nodes selected; pass --nodes, --partition, or --selector",
            ));
        }
        refuse_job_cluster_nodes(&self.cluster, &requested)?;
        // Adding a control-plane node would change the etcd quorum topology — out of scope here.
        let controller_set = state.controllers();
        let controllers: std::collections::HashSet<&String> = controller_set.iter().collect();
        for n in &requested {
            if controllers.contains(n) {
                return Err(Status::invalid_argument(format!(
                    "node {n} is a control plane; online control-plane changes are not supported \
                     (tear down with `spur k8s down --reset` to re-elect)"
                )));
            }
        }

        self.cluster
            .add_k0s_member_nodes(requested.clone())
            .map_err(|e| Status::internal(format!("add k0s member nodes: {e}")))?;
        Ok(Response::new(ClusterAddNodesResponse {
            accepted: true,
            message: format!("added {} node(s) to the cluster", requested.len()),
            nodes: crate::cluster_k8s::node_statuses(
                &self.cluster,
                crate::cluster_k8s::ClusterKey::Legacy,
            ),
        }))
    }

    async fn raft_add_learner(
        &self,
        request: Request<RaftAddLearnerRequest>,
    ) -> Result<Response<()>, Status> {
        if let Route::Forward = self.route(&request) {
            return self.forward_to_leader(request).await;
        }
        let identity = Self::verified_identity(&request).cloned();
        let audit = crate::audit::slot(&request);
        let mut req = request.into_inner();
        Self::authoritative_user(&mut req.user, identity.as_ref());
        annotate(
            &audit,
            Annotation::new(
                &format!("raft node {}", req.node_id),
                txn::requested(&[("address", Some(req.address.clone().into()))]),
            )
            .asserted_actor(&req.user),
        );
        self.require_membership_operator(&req.user, identity.as_ref())
            .await?;

        let node_id = validate_raft_node_id(req.node_id)?;
        let address = req.address.trim();
        if address.is_empty() {
            return Err(Status::invalid_argument(
                "address is required: the leader can only reach a new node through it",
            ));
        }
        let membership = self.current_membership().await?;
        if let Some(node) = membership.get_node(&node_id) {
            return Err(Status::already_exists(format!(
                "node {node_id} is already a member at {}; remove it first to change its address",
                node.addr
            )));
        }

        // Non-blocking: the caller watches the learner catch up with
        // `spur admin raft status` rather than holding the RPC open.
        bounded_membership_write(
            "add learner",
            self.raft
                .raft
                .add_learner(node_id, BasicNode::new(address.to_string()), false),
        )
        .await?;
        info!(node_id, address, "added raft learner");
        Ok(Response::new(()))
    }

    async fn raft_promote_voter(
        &self,
        request: Request<RaftPromoteVoterRequest>,
    ) -> Result<Response<()>, Status> {
        if let Route::Forward = self.route(&request) {
            return self.forward_to_leader(request).await;
        }
        let identity = Self::verified_identity(&request).cloned();
        let audit = crate::audit::slot(&request);
        let mut req = request.into_inner();
        Self::authoritative_user(&mut req.user, identity.as_ref());
        annotate(
            &audit,
            Annotation::new(&format!("raft node {}", req.node_id), serde_json::json!({}))
                .asserted_actor(&req.user),
        );
        self.require_membership_operator(&req.user, identity.as_ref())
            .await?;

        let node_id = validate_raft_node_id(req.node_id)?;
        let membership = self.current_membership().await?;
        promote_membership_ruling(&membership, node_id)?;
        self.refuse_promote_unless_every_voter_answers(&membership)
            .await?;
        let metrics = self.raft.raft.metrics().borrow().clone();
        // The handler runs on the leader, so the replication map is populated.
        promote_lag_ruling(
            metrics.last_log_index.unwrap_or(0),
            matched_log_index(&metrics.replication, node_id),
            self.raft.config.replication_lag_threshold,
        )?;

        bounded_membership_write(
            "promote to voter",
            self.raft.raft.change_membership(
                openraft::ChangeMembers::AddVoterIds([node_id].into()),
                false,
            ),
        )
        .await?;
        info!(node_id, "promoted raft learner to voter");
        Ok(Response::new(()))
    }

    async fn raft_remove_voter(
        &self,
        request: Request<RaftRemoveVoterRequest>,
    ) -> Result<Response<()>, Status> {
        if let Route::Forward = self.route(&request) {
            return self.forward_to_leader(request).await;
        }
        let identity = Self::verified_identity(&request).cloned();
        let audit = crate::audit::slot(&request);
        let mut req = request.into_inner();
        Self::authoritative_user(&mut req.user, identity.as_ref());
        annotate(
            &audit,
            Annotation::new(&format!("raft node {}", req.node_id), serde_json::json!({}))
                .asserted_actor(&req.user),
        );
        self.require_membership_operator(&req.user, identity.as_ref())
            .await?;

        let node_id = validate_raft_node_id(req.node_id)?;
        let membership = self.current_membership().await?;
        let change = remove_membership_change(&membership, node_id)?;
        let role = match change {
            openraft::ChangeMembers::RemoveVoters(_) => {
                self.refuse_remove_without_a_quorum(&membership, node_id)
                    .await?;
                "voter"
            }
            _ => "learner",
        };
        // retain = false drops a voter entirely instead of leaving it a learner
        // that the leader keeps replicating to.
        bounded_membership_write(
            "remove member",
            self.raft.raft.change_membership(change, false),
        )
        .await?;
        info!(node_id, role, "removed raft member");
        Ok(Response::new(()))
    }

    async fn raft_membership(
        &self,
        _request: Request<RaftMembershipRequest>,
    ) -> Result<Response<RaftMembershipResponse>, Status> {
        let metrics = self.raft.raft.metrics().borrow().clone();
        let voters: std::collections::BTreeSet<u64> =
            metrics.membership_config.membership().voter_ids().collect();
        let members = metrics
            .membership_config
            .membership()
            .nodes()
            .map(|(id, node)| RaftMember {
                node_id: *id,
                address: node.addr.clone(),
                voter: voters.contains(id),
                matched_index: matched_index(&metrics.replication, *id),
            })
            .collect();
        Ok(Response::new(RaftMembershipResponse {
            members,
            leader: self.raft.current_leader().unwrap_or(0),
            this_node: self.raft.node_id,
            state: format!("{:?}", metrics.state),
            last_log_index: metrics.last_log_index.unwrap_or(0),
        }))
    }

    async fn cluster_remove_nodes(
        &self,
        request: Request<ClusterRemoveNodesRequest>,
    ) -> Result<Response<ClusterRemoveNodesResponse>, Status> {
        if let Route::Forward = self.route(&request) {
            return self.forward_to_leader(request).await;
        }
        let __identity = Self::verified_identity(&request).cloned();
        let audit = crate::audit::slot(&request);
        let mut req = request.into_inner();
        Self::authoritative_user(&mut req.caller, __identity.as_ref());
        annotate(
            &audit,
            Annotation::new(
                &req.nodes,
                txn::requested(&[("drain_timeout_secs", req.drain_timeout_secs.map(Into::into))]),
            )
            .asserted_actor(&req.caller),
        );
        self.require_k0s_admin(__identity.as_ref(), &req.caller, "k0s cluster remove-nodes")?;

        let state = self.cluster.k0s_state();
        if !matches!(
            state.phase,
            spur_core::k0s::K0sPhase::Ready | spur_core::k0s::K0sPhase::Provisioning
        ) {
            return Err(Status::failed_precondition(
                "cluster is not up; nothing to remove",
            ));
        }
        // A whole-inventory cluster (empty member_nodes) enrolls every registered node, so a removed
        // node would just be re-enrolled by the next reconcile. Removal only makes sense for a scoped
        // cluster, where the node can actually leave the member set.
        if state.member_nodes.is_empty() {
            return Err(Status::failed_precondition(
                "cluster enrolls all nodes; remove-nodes needs a scoped cluster \
                 (use `spur node remove` to decommission a host from SPUR entirely)",
            ));
        }

        // Expand the hostlist; every name must be a registered node.
        let requested = spur_core::hostlist::expand(&req.nodes)
            .map_err(|e| Status::invalid_argument(format!("invalid --nodes hostlist: {e}")))?;
        if requested.is_empty() {
            return Err(Status::invalid_argument("no nodes selected; pass --nodes"));
        }
        refuse_job_cluster_nodes(&self.cluster, &requested)?;
        // Guard against emptying the member set: an empty member_nodes means "whole inventory", so
        // removing every member would flip the scope and re-enroll the very nodes just removed.
        // Checked before the per-node loop so it fires ahead of the control-plane reject.
        let requested_set: std::collections::HashSet<&String> = requested.iter().collect();
        if state.member_nodes.iter().all(|m| requested_set.contains(m)) {
            return Err(Status::failed_precondition(
                "removing these nodes would empty the cluster; tear it down with \
                 `spur k8s down` instead of removing every member",
            ));
        }
        let registered: std::collections::HashSet<String> = self
            .cluster
            .get_nodes()
            .into_iter()
            .map(|n| n.name)
            .collect();
        let controller_set = state.controllers();
        let controllers: std::collections::HashSet<&String> = controller_set.iter().collect();
        let force = req.force.unwrap_or(false);
        for n in &requested {
            if !registered.contains(n) {
                return Err(Status::invalid_argument(format!(
                    "node {n} is not a registered node"
                )));
            }
            // Only nodes actually enrolled in this (scoped) cluster can be removed — otherwise an
            // out-of-scope registered node could be drained + `k0s reset` destructively for nothing.
            if !state.is_member(n) {
                return Err(Status::invalid_argument(format!(
                    "node {n} is not a member of this cluster"
                )));
            }
            // A control-plane node can't be removed here — that changes etcd quorum (out of scope).
            if controllers.contains(n) {
                return Err(Status::invalid_argument(format!(
                    "node {n} is a control plane; online control-plane changes are not supported \
                     (tear down with `spur k8s down --reset` to change the control plane)"
                )));
            }
            // Refuse a busy node unless forced (Slurm `scontrol delete` semantics).
            if !force && self.cluster.node_has_running_jobs(n) {
                return Err(Status::failed_precondition(format!(
                    "node {n} has running jobs; drain them or pass --force to skip this check"
                )));
            }
        }

        // Drive removal per node. Drop each node from the member set BEFORE draining it, re-adding it
        // only if removal fails: while a node is a member with no role, `provision_assignments` would
        // re-enroll and restart the very component being torn down (RECONCILE_INTERVAL 30s vs a 120s
        // drain makes that the norm, not a race — and a leader flip after the loop would strand it).
        let timeout = req.drain_timeout_secs.unwrap_or(0);
        let mut removed: Vec<String> = Vec::new();
        let mut failures: Vec<String> = Vec::new();
        for n in &requested {
            let _removal = self.cluster.begin_k0s_removal(n);
            if let Err(e) = self.cluster.remove_k0s_member_nodes(vec![n.clone()]) {
                failures.push(format!("{n}: could not update membership: {e}"));
                continue;
            }
            match crate::cluster_k8s::remove_worker(
                &self.cluster,
                crate::cluster_k8s::ClusterKey::Legacy,
                n,
                timeout,
                force,
            )
            .await
            {
                Ok(()) => removed.push(n.clone()),
                Err(e) => {
                    // Removal failed — put it back in scope so the reconcile loop keeps managing it
                    // rather than leaving a stranded, unmanaged node.
                    if let Err(re) = self.cluster.add_k0s_member_nodes(vec![n.clone()]) {
                        warn!(node = %n, error = %re, "failed to restore member after remove error");
                    }
                    failures.push(format!("{n}: {e}"));
                }
            }
        }

        let message = if failures.is_empty() {
            format!("removed {} node(s) from the cluster", removed.len())
        } else {
            format!(
                "removed {} node(s); {} failed: {}",
                removed.len(),
                failures.len(),
                failures.join("; ")
            )
        };
        Ok(Response::new(ClusterRemoveNodesResponse {
            accepted: failures.is_empty(),
            message,
            nodes: crate::cluster_k8s::live_node_statuses(
                &self.cluster,
                crate::cluster_k8s::ClusterKey::Legacy,
            )
            .await,
        }))
    }

    async fn cluster_down(
        &self,
        request: Request<ClusterDownRequest>,
    ) -> Result<Response<ClusterDownResponse>, Status> {
        if let Route::Forward = self.route(&request) {
            return self.forward_to_leader(request).await;
        }
        let __identity = Self::verified_identity(&request).cloned();
        let mut req = request.into_inner();
        Self::authoritative_user(&mut req.caller, __identity.as_ref());
        self.require_k0s_admin(__identity.as_ref(), &req.caller, "k0s cluster down")?;
        // With no role assigned, recording `Down` is the whole teardown, so a cluster left in
        // `provisioning` by a controller without the loop can still be cleared.
        let role_held = self
            .cluster
            .get_nodes()
            .iter()
            .any(|n| n.k0s_role.is_some() && n.k0s_cluster_job.is_none());
        if role_held {
            self.require_k0s_reconcile("k0s cluster down")?;
        }
        self.cluster
            .set_k0s_phase(
                spur_core::k0s::K0sPhase::Down,
                None,
                Vec::new(),
                Vec::new(),
                req.reset,
            )
            .map_err(|e| Status::internal(format!("set k0s phase: {e}")))?;
        Ok(Response::new(ClusterDownResponse {
            accepted: true,
            message: "k0s cluster teardown requested".to_string(),
        }))
    }

    async fn cluster_status(
        &self,
        request: Request<ClusterStatusRequest>,
    ) -> Result<Response<ClusterStatusResponse>, Status> {
        if let Route::Forward = self.route(&request) {
            return self.forward_to_leader(request).await;
        }
        let identity = Self::verified_identity(&request).cloned();
        let req = request.into_inner();
        if req.job_id != 0 || !req.cluster_name.is_empty() {
            return self
                .job_cluster_status(req.job_id, &req.cluster_name, identity.as_ref())
                .await;
        }
        let state = self.cluster.k0s_state();
        let control_plane_nodes = state.controllers();
        Ok(Response::new(ClusterStatusResponse {
            phase: crate::cluster_k8s::phase_str(state.phase),
            control_plane_node: state.control_plane_node.unwrap_or_default(),
            control_plane_nodes,
            member_nodes: state.member_nodes,
            nodes: crate::cluster_k8s::live_node_statuses(
                &self.cluster,
                crate::cluster_k8s::ClusterKey::Legacy,
            )
            .await,
        }))
    }

    async fn cluster_kubeconfig(
        &self,
        request: Request<ClusterKubeconfigRequest>,
    ) -> Result<Response<ClusterKubeconfigResponse>, Status> {
        if let Route::Forward = self.route(&request) {
            return self.forward_to_leader(request).await;
        }
        let __identity = Self::verified_identity(&request).cloned();
        let audit = crate::audit::slot(&request);
        let mut req = request.into_inner();
        Self::authoritative_user(&mut req.caller, __identity.as_ref());
        // The subject the credential is minted for, which is what a reader needs
        // to know; `--admin` mints the cluster-admin one instead of a user's.
        annotate(
            &audit,
            Annotation::new(
                &req.user,
                txn::requested(&[
                    ("admin", req.admin.then_some(true.into())),
                    ("job_id", (req.job_id != 0).then(|| req.job_id.into())),
                    (
                        "cluster_name",
                        (!req.cluster_name.is_empty()).then(|| req.cluster_name.clone().into()),
                    ),
                ]),
            )
            .asserted_actor(&req.caller),
        );
        let is_admin = self.k0s_caller_is_admin(__identity.as_ref(), &req.caller);
        if req.job_id != 0 || !req.cluster_name.is_empty() {
            return self
                .job_cluster_kubeconfig(&req, __identity.as_ref(), is_admin, &audit)
                .await;
        }

        if req.admin {
            // Admin check first, opt-in second — deliberately in that order. Both must pass, so the
            // ordering costs nothing, but it keeps the "feature is disabled" detail from leaking to
            // callers who were not entitled to the credential in the first place; they simply learn
            // they are not admin.
            if !is_admin {
                return Err(Status::permission_denied(
                    "the cluster-admin kubeconfig requires cluster admin",
                ));
            }
            // Serving the cluster-admin credential is gated on an explicit opt-in in addition to
            // the admin check: under permissive auth an unidentified caller can still claim `root`.
            // Off by default; get it on the control-plane node instead.
            if !self.cluster.config().cluster.allow_admin_kubeconfig {
                return Err(Status::permission_denied(
                    "serving the cluster-admin kubeconfig over RPC is disabled \
                     ([cluster] allow_admin_kubeconfig = false). Run `k0s kubeconfig admin` on the \
                     control-plane node, or enable the option if the control-plane port is already \
                     restricted to administrators.",
                ));
            }
            // Cluster-admin kubeconfig (`k0s kubeconfig admin` on the control-plane agent).
            return match crate::cluster_k8s::fetch_admin_kubeconfig(
                &self.cluster,
                crate::cluster_k8s::ClusterKey::Legacy,
            )
            .await
            {
                Ok(kubeconfig) => Ok(Response::new(ClusterKubeconfigResponse { kubeconfig })),
                Err(e) => Err(Status::unavailable(format!(
                    "could not fetch admin kubeconfig from the control-plane agent: {e}"
                ))),
            };
        }

        // A non-admin caller may only mint their own scope; an admin may target any user. An empty
        // target means "the caller's own namespace" (an empty caller is internal/root).
        let target = if req.user.is_empty() {
            req.caller.clone()
        } else {
            req.user.clone()
        };
        if !is_admin && target != req.caller {
            return Err(Status::permission_denied(format!(
                "user '{}' may only request their own kubeconfig",
                req.caller
            )));
        }
        if target.is_empty() {
            return Err(Status::invalid_argument(
                "no target user for the scoped kubeconfig; pass --user or set a caller identity",
            ));
        }

        // Scoped kubeconfig: resolve the target's account -> its namespace + per-user ServiceAccount,
        // then have the control-plane agent mint a bound token there.
        let (namespace, sa) = resolve_user_namespace_sa(self.cluster.association_cache(), &target)?;
        match crate::cluster_k8s::fetch_user_kubeconfig(
            &self.cluster,
            crate::cluster_k8s::ClusterKey::Legacy,
            &target,
            &namespace,
            &sa,
        )
        .await
        {
            Ok(kubeconfig) => Ok(Response::new(ClusterKubeconfigResponse { kubeconfig })),
            Err(e) => Err(Status::unavailable(format!(
                "could not mint a scoped kubeconfig for user '{target}': {e}"
            ))),
        }
    }
}

/// Separate from [`serve`] so `main` can hand a clone to the REST server, which
/// dispatches into these handlers instead of reaching past them into the cluster.
pub fn build_service(
    cluster: Arc<ClusterManager>,
    raft_handle: Arc<RaftHandle>,
    rpc_stats: Arc<RpcStatsCollector>,
    sched_stats: Arc<SchedStatsCollector>,
    startup_cluster: &spur_core::config::ClusterConfig,
    jwt_key: String,
    bearer: &spur_core::auth::BearerAuth,
) -> ControllerService {
    let leader_proxy = LeaderProxy::new(raft_handle.clone());

    let node_identity_key_configured =
        cluster.config().auth.has_jwt_key() || crate::native_keys::node_signer().is_some();
    let (auth_audience, auth_epoch) = bearer.advertised_handshake();

    ControllerService {
        cluster,
        raft: raft_handle,
        leader_proxy,
        rpc_stats,
        sched_stats,
        control_plane_replicas: startup_cluster.control_plane_replicas,
        jwt_key,
        node_identity_key_configured,
        incomplete_stepd_recoveries: Arc::new(Mutex::new(HashMap::new())),
        auth_audience,
        auth_epoch,
    }
}

pub async fn serve(
    addr: SocketAddr,
    service: ControllerService,
    accounting_service: Option<crate::accounting::AccountingService>,
    bearer: spur_core::auth::BearerAuth,
) -> anyhow::Result<Drain> {
    let audit_cluster = service.cluster.clone();
    let audit_rpcs = service.cluster.config().logging.audit_rpcs;
    let shutdown_grace =
        std::time::Duration::from_secs(service.cluster.config().controller.shutdown_grace_secs);

    let stats_layer = RpcStatsLayer::new(service.rpc_stats.clone(), service.raft.clone());
    // Applied as a layer, not a per-service interceptor, so it also covers the accounting service —
    // which carries no authorization of its own yet exposes `add_user(admin_level)`.
    let mut auth_layer = crate::auth_middleware::AuthLayer::from_bearer(bearer);
    if let Some(peer) = crate::native_keys::peer() {
        auth_layer = auth_layer.with_peer(peer);
    }
    let audit_layer = crate::audit::AuditLayer::new(
        Arc::new(crate::audit::ControllerAudit::new(audit_cluster)),
        audit_rpcs,
    );

    // Order is load-bearing: each `.layer` sits closer to the service, so audit
    // runs inside auth and sees the `Identity` it inserted.
    let mut builder = tonic::transport::Server::builder()
        .layer(stats_layer)
        .layer(auth_layer)
        .layer(audit_layer);

    let mut router = builder.add_service(spur_proto::controller_server(service));
    if let Some(service) = accounting_service {
        router = router.add_service(crate::accounting::accounting_server(service));
    }

    let (shutdown, signalled) = fan_out_shutdown(shutdown_signal());
    let drain = serve_with_drain_deadline(
        router.serve_with_shutdown(addr, shutdown),
        signal_sent(signalled),
        shutdown_grace,
    )
    .await?;

    Ok(drain)
}

/// How a shutdown drain ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Drain {
    Completed,
    /// The grace period ran out; the abandoned handlers keep running until the process exits.
    Abandoned,
}

/// Splits `signal` into the future tonic consumes and a receiver that tells the drain deadline
/// when it fired.
fn fan_out_shutdown<S>(
    signal: S,
) -> (
    impl std::future::Future<Output = ()>,
    tokio::sync::oneshot::Receiver<()>,
)
where
    S: std::future::Future<Output = ()>,
{
    let (tx, rx) = tokio::sync::oneshot::channel();
    let shutdown = async move {
        signal.await;
        let _ = tx.send(());
    };
    (shutdown, rx)
}

/// Resolves once `rx` receives; a sender dropped without sending is not a shutdown signal.
async fn signal_sent(rx: tokio::sync::oneshot::Receiver<()>) {
    if rx.await.is_err() {
        std::future::pending::<()>().await;
    }
}

/// Awaits `serve`, abandoning its drain `grace` after `signalled` fires (zero waits indefinitely).
/// Abandoning is `Ok(Drain::Abandoned)` so `main` still flushes accounting, best-effort: tonic
/// does not cancel its connection tasks, so abandoned handlers keep running until exit.
async fn serve_with_drain_deadline<F, S, E>(
    serve: F,
    signalled: S,
    grace: std::time::Duration,
) -> Result<Drain, E>
where
    F: std::future::Future<Output = Result<(), E>>,
    S: std::future::Future<Output = ()>,
{
    if grace.is_zero() {
        return serve.await.map(|()| Drain::Completed);
    }
    let deadline = async {
        signalled.await;
        tokio::time::sleep(grace).await;
    };
    tokio::select! {
        result = serve => result.map(|()| Drain::Completed),
        () = deadline => {
            warn!(
                ?grace,
                "graceful shutdown drain exceeded controller.shutdown_grace_secs; forcing \
                 shutdown with requests still in flight, whose accounting is best-effort"
            );
            Ok(Drain::Abandoned)
        }
    }
}

/// Resolves on SIGTERM or Ctrl-C, so the caller can flush work that a dropped
/// runtime would discard.
async fn shutdown_signal() {
    let interrupt = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sig) => {
                sig.recv().await;
            }
            // Without the handler this arm must never win the select.
            Err(_) => std::future::pending().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = interrupt => {}
        () = terminate => {}
    }
    tracing::info!("shutdown signal received, draining");
}

/// The in-cluster daemon: no bearer and an empty `user`, as the k8s operator sends.
fn is_daemon_caller(identity: Option<&spur_core::auth::Identity>, user: &str) -> bool {
    identity.is_none() && user.is_empty()
}

fn hide_actors(info: &mut JobInfo) {
    info.suspended_by.clear();
    info.last_requeue_by.clear();
}

/// A uid only when the kernel vouched for it. A JWT claims its own, possibly 0,
/// so recording it would attribute an action to an unproven uid. Cf. `bind_job_spec`.
pub(crate) fn trusted_uid(identity: Option<&spur_core::auth::Identity>) -> Option<u32> {
    identity.filter(|id| id.trusted_unix).map(|id| id.uid)
}

/// The gRPC method path this request arrived on, as recorded by the auth layer.
pub(crate) fn rpc_path<T>(request: &Request<T>) -> Option<String> {
    request
        .extensions()
        .get::<spur_core::native_peer::RpcPath>()
        .map(|p| p.0.clone())
}

/// Keeps an unrecognized value verbatim rather than dropping it, so the audit
/// row still answers what a rejected request tried to set.
fn requested_node_state(
    raw: Option<i32>,
    parsed: Option<spur_core::node::NodeState>,
) -> Option<String> {
    let raw = raw?;
    Some(match parsed {
        Some(state) => state.display().to_string(),
        None => format!("invalid({raw})"),
    })
}

/// Resolve the target node for a job step. Empty = first allocated (legacy
/// default); a named node must be one the job holds, else it targets outside it.
/// Build a step `ContainerSpec` from a parent job's container config, so a
/// nested `srun` (or one that omits `--container-image`) inherits the job's
/// container. Returns `None` when the job has no container image.
fn container_spec_from_job_spec(spec: &spur_core::job::JobSpec) -> Option<ContainerSpec> {
    let image = spec.container_image.clone().filter(|s| !s.is_empty())?;
    Some(ContainerSpec {
        image,
        mounts: spec.container_mounts.clone(),
        workdir: spec.container_workdir.clone().unwrap_or_default(),
        name: spec.container_name.clone().unwrap_or_default(),
        readonly: spec.container_readonly,
        mount_home: spec.container_mount_home,
        env: spec.container_env.clone(),
        entrypoint: spec.container_entrypoint.clone().unwrap_or_default(),
        remap_root: spec.container_remap_root,
        auth_socket: spec.container_auth_socket,
    })
}

/// Effective container for a step: the step's own `ContainerSpec` when it set one
/// (`srun --container-image`), otherwise inherit the parent job's container config
/// (`sbatch --container-image`). When the step overrides, its env is merged over the
/// job's container env (step-wins) so setting one step variable doesn't silently drop
/// the job's container env. Shared by the buffered (`run_step`) and interactive-PTY
/// (`create_job_step`) dispatch paths.
fn resolve_step_container(
    step: Option<ContainerSpec>,
    job_spec: &spur_core::job::JobSpec,
) -> Option<ContainerSpec> {
    match step.filter(|c| !c.image.is_empty()) {
        Some(mut step) => {
            if let Some(parent) = container_spec_from_job_spec(job_spec) {
                let mut env = parent.env;
                env.extend(step.env);
                step.env = env;
            }
            step.auth_socket |= job_spec.container_auth_socket;
            Some(step)
        }
        None => container_spec_from_job_spec(job_spec),
    }
}

/// Why a step cannot use `node`: it already ended its part of the job, or never had one.
fn unavailable_step_node(node: &str, finished: &[String]) -> String {
    if finished.iter().any(|n| n == node) {
        format!("node {node} already finished its part of this job")
    } else {
        format!("node {node} is not allocated to this job")
    }
}

fn resolve_step_nodes(
    allocated: &[String],
    finished: &[String],
    requested_count: u32,
    requested_list: &str,
    legacy_node: &str,
) -> Result<Vec<String>, String> {
    if allocated.is_empty() {
        return Err("job has no allocated nodes".to_string());
    }

    if !requested_list.is_empty() {
        let requested = spur_core::hostlist::expand(requested_list)
            .map_err(|e| format!("invalid step nodelist: {e}"))?;
        if requested.is_empty() {
            return Err("step nodelist expands to no nodes".to_string());
        }
        let mut seen = HashSet::new();
        for node in &requested {
            if !seen.insert(node) {
                return Err(format!(
                    "node {node} appears more than once in the step nodelist"
                ));
            }
            if !allocated.contains(node) {
                return Err(unavailable_step_node(node, finished));
            }
        }
        if requested_count > 0 && requested_count as usize != requested.len() {
            return Err(format!(
                "num_nodes requests {requested_count} node(s), but nodelist names {}",
                requested.len()
            ));
        }
        return Ok(requested);
    }

    if !legacy_node.is_empty() {
        let node = select_step_node(allocated, finished, legacy_node)?;
        return Ok(vec![node.to_string()]);
    }

    if requested_count == 0 {
        return Ok(allocated.to_vec());
    }
    if requested_count as usize > allocated.len() {
        return Err(format!(
            "step requests {requested_count} node(s), but job has only {} allocated",
            allocated.len()
        ));
    }

    Ok(allocated[..requested_count as usize].to_vec())
}

fn validate_step_nodes_for_run(
    job_id: u32,
    step_id: u32,
    state: spur_core::step::StepState,
    step_nodes: &[String],
    held: &[String],
    finished: &[String],
) -> Result<(), String> {
    if state != spur_core::step::StepState::Running {
        return Err(format!(
            "step {job_id}.{step_id} is {} and cannot run",
            state.display()
        ));
    }
    if step_nodes.is_empty() {
        return Err(format!("step {job_id}.{step_id} has no nodes"));
    }
    for node in step_nodes {
        if finished.contains(node) {
            return Err(unavailable_step_node(node, finished));
        }
        if !held.contains(node) {
            return Err(format!(
                "step node {node} is not in the job's current allocation"
            ));
        }
    }
    Ok(())
}

fn map_step_plan_to_nodes(
    step_nodes: &[String],
    plan: &[spur_core::task_launch::NodeStepTasks],
    job_id: u32,
    step_id: u32,
) -> Result<Vec<(String, spur_core::task_launch::NodeStepTasks)>, Vec<String>> {
    let mut targets = Vec::with_capacity(plan.len());
    let mut errors = Vec::new();
    for node_tasks in plan {
        match step_nodes.get(node_tasks.node_index as usize) {
            Some(name) => targets.push((name.clone(), node_tasks.clone())),
            None => errors.push(format!(
                "step plan references node index {} but step {}.{} has {} nodes",
                node_tasks.node_index,
                job_id,
                step_id,
                step_nodes.len()
            )),
        }
    }
    if errors.is_empty() {
        Ok(targets)
    } else {
        Err(errors)
    }
}

fn select_step_node<'a>(
    allocated: &'a [String],
    finished: &[String],
    requested: &str,
) -> Result<&'a str, String> {
    if requested.is_empty() {
        return allocated
            .first()
            .map(String::as_str)
            .ok_or_else(|| "job has no allocated nodes".to_string());
    }
    allocated
        .iter()
        .find(|n| n.as_str() == requested)
        .map(String::as_str)
        .ok_or_else(|| unavailable_step_node(requested, finished))
}

// ---- Proto conversion helpers ----

/// Whether a step asks for its own share instead of sharing the job's.
fn step_takes_own_share(resources: Option<&spur_proto::proto::StepResources>) -> bool {
    resources.is_some_and(spur_core::step_shape::takes_own_share)
}

/// The agents' verdict when every node refused the step with the same one, so
/// srun can retry a busy share or show a bad request as is. Transport failures
/// stay folded into the step's output: the CLI would retry those against the
/// controller and re-dispatch the step.
fn refused_everywhere(ran_nodes: &[String], failure_codes: &[Code]) -> Option<Code> {
    let first = *failure_codes.first()?;
    let verdict = matches!(
        first,
        Code::ResourceExhausted | Code::InvalidArgument | Code::FailedPrecondition
    );
    (verdict && ran_nodes.is_empty() && failure_codes.iter().all(|c| *c == first)).then_some(first)
}

/// Shared tail for `run_step`'s claim and run phases: records the step's completion
/// and returns the agents' uniform refusal, if any, else the output collected so far.
/// Only a typed step enforces its own share, so only a typed step's refusal
/// is worth surfacing as `Err` instead of folding into the step's exit code.
#[allow(clippy::too_many_arguments)]
fn finish_failed_step(
    cluster: &Arc<ClusterManager>,
    job_id: u32,
    step_id: u32,
    ran_nodes: &[String],
    failure_codes: &[Code],
    dispatch_errors: &[String],
    max_exit: i32,
    oom_killed: bool,
    stdout: String,
    stderr: String,
    resources: Option<&spur_proto::proto::StepResources>,
) -> Result<Response<RunStepResponse>, Status> {
    let refused = step_takes_own_share(resources)
        .then(|| refused_everywhere(ran_nodes, failure_codes))
        .flatten();
    if let Err(e) = cluster.record_step_complete(job_id, step_id, max_exit, oom_killed, false) {
        warn!(job_id, step_id, error = %e, "failed to record step completion");
    }
    if let Some(code) = refused {
        return Err(Status::new(code, dispatch_errors.join("; ")));
    }
    Ok(Response::new(RunStepResponse {
        exit_code: max_exit,
        stdout,
        stderr,
        node: ran_nodes.join(","),
        warnings: Vec::new(),
        oom_killed,
    }))
}

/// Checked whether or not there is an image: the Kubernetes agent runs an image-less
/// job in a default image and applies its mounts.
fn container_mounts_for(mounts: &[String]) -> Result<Vec<String>, Status> {
    spur_core::container_mount::normalize(mounts)
        .map_err(|e| Status::invalid_argument(format!("--container-mounts: {e}")))
}

/// Refuses a step's mounts at the controller, so the step is never recorded and the
/// agent is never the first to find the list invalid.
fn normalize_step_mounts(container: Option<&mut ContainerSpec>) -> Result<(), Status> {
    let Some(container) = container else {
        return Ok(());
    };
    container.mounts = container_mounts_for(&container.mounts)?;
    Ok(())
}

/// An agent that predates tmpfs mounts binds a relative `tmpfs` path, which fails the
/// launch, or drops a four-field entry and runs the step without it.
fn refuse_tmpfs_on_old_agent(
    container: Option<&ContainerSpec>,
    node: &spur_core::node::Node,
    node_name: &str,
) -> Result<(), Status> {
    let wants = container.is_some_and(|c| spur_core::container_mount::wants_tmpfs(&c.mounts));
    if !wants || node.supports(spur_core::node::CAP_CONTAINER_TMPFS) {
        return Ok(());
    }
    Err(Status::failed_precondition(format!(
        "a tmpfs mount needs a newer spurd than the one on {node_name}: upgrade spurd on {node_name}"
    )))
}

fn proto_to_job_spec(spec: JobSpec) -> Result<spur_core::job::JobSpec, Status> {
    let mut gres = spec.gres;
    for lic in &spec.licenses {
        gres.push(format!("license:{}", lic));
    }
    let container_mounts = container_mounts_for(&spec.container_mounts)?;

    let gpus = spur_core::gpu_request::GpuRequest::from_proto(spec.gpus);
    let gpus_per_node = spur_core::gpu_request::GpuRequest::from_proto(spec.gpus_per_node);
    let gpus_per_task = spur_core::gpu_request::GpuRequest::from_proto(spec.gpus_per_task);
    let script_placement =
        ScriptPlacement::from_wire(&spec.script_placement).map_err(Status::invalid_argument)?;
    let k8s = spec.k8s.map(k8s_spec_from_proto).transpose()?;

    let job_spec = spur_core::job::JobSpec {
        submitted_at: None,
        name: spec.name,
        partition: if spec.partition.is_empty() {
            None
        } else {
            Some(spec.partition)
        },
        account: if spec.account.is_empty() {
            None
        } else {
            Some(spec.account)
        },
        user: spec.user,
        uid: spec.uid,
        gid: spec.gid,
        num_nodes: spec.num_nodes.max(1),
        // 0 means the caller did not set ntasks: default to one task per node
        // (Slurm's default) so it scales with num_nodes rather than collapsing.
        num_tasks: if spec.num_tasks > 0 {
            spec.num_tasks
        } else {
            spec.num_nodes.max(1)
        },
        tasks_per_node: if spec.tasks_per_node > 0 {
            Some(spec.tasks_per_node)
        } else {
            None
        },
        cpus_per_task: spec.cpus_per_task.max(1),
        cpus_per_task_unset: spec.cpus_per_task == 0,
        memory_per_node_mb: if spec.memory_per_node_mb > 0 {
            Some(spec.memory_per_node_mb)
        } else {
            None
        },
        memory_per_cpu_mb: if spec.memory_per_cpu_mb > 0 {
            Some(spec.memory_per_cpu_mb)
        } else {
            None
        },
        memory_per_gpu_mb: (spec.memory_per_gpu_mb > 0).then_some(spec.memory_per_gpu_mb),
        gres,
        gpus,
        gpus_per_node,
        gpus_per_task,
        script: if spec.script.is_empty() {
            None
        } else {
            Some(spec.script)
        },
        argv: spec.argv,
        script_args: spec.script_args,
        // Left empty rather than defaulted here: a flat, shared "/tmp" bakes a
        // collision-prone anchor for relative output paths into every
        // work_dir-less job. The agent resolves an empty work_dir into a
        // per-job scratch directory once the job's actual run_attempt is known.
        work_dir: spec.work_dir,
        stdout_path: if spec.stdout_path.is_empty() {
            None
        } else {
            Some(spec.stdout_path)
        },
        stderr_path: if spec.stderr_path.is_empty() {
            None
        } else {
            Some(spec.stderr_path)
        },
        stdin_path: if spec.stdin_path.is_empty() {
            None
        } else {
            Some(spec.stdin_path)
        },
        environment: spec.environment,
        time_limit: spec
            .time_limit
            .map(|d| chrono::Duration::seconds(d.seconds)),
        time_min: spec.time_min.map(|d| chrono::Duration::seconds(d.seconds)),
        qos: if spec.qos.is_empty() {
            None
        } else {
            Some(spec.qos)
        },
        priority: if spec.priority > 0 {
            Some(spec.priority)
        } else {
            None
        },
        reservation: if spec.reservation.is_empty() {
            None
        } else {
            Some(spec.reservation)
        },
        dependency: spec.dependency,
        nodelist: if spec.nodelist.is_empty() {
            None
        } else {
            Some(spec.nodelist)
        },
        exclude: if spec.exclude.is_empty() {
            None
        } else {
            Some(spec.exclude)
        },
        constraint: if spec.constraint.is_empty() {
            None
        } else {
            Some(spec.constraint.clone())
        },
        mpi: if spec.mpi.is_empty() {
            None
        } else {
            Some(spec.mpi)
        },
        distribution: if spec.distribution.is_empty() {
            None
        } else {
            Some(spec.distribution)
        },
        het_group: if spec.het_group > 0 {
            Some(spec.het_group)
        } else {
            None
        },
        array_spec: if spec.array_spec.is_empty() {
            None
        } else {
            Some(spec.array_spec)
        },
        array_job_id: None,
        array_task_id: None,
        array_max_concurrent: None,
        requeue: spec.requeue,
        exclusive: spec.exclusive,
        hold: spec.hold,
        interactive: spec.interactive,
        srun_job: spec.srun_job,
        mail_type: spec.mail_type,
        mail_user: if spec.mail_user.is_empty() {
            None
        } else {
            Some(spec.mail_user)
        },
        comment: if spec.comment.is_empty() {
            None
        } else {
            Some(spec.comment)
        },
        wckey: if spec.wckey.is_empty() {
            None
        } else {
            Some(spec.wckey)
        },
        container_image: if spec.container_image.is_empty() {
            None
        } else {
            Some(spec.container_image)
        },
        container_mounts,
        container_workdir: if spec.container_workdir.is_empty() {
            None
        } else {
            Some(spec.container_workdir)
        },
        container_name: if spec.container_name.is_empty() {
            None
        } else {
            Some(spec.container_name)
        },
        container_readonly: spec.container_readonly,
        container_mount_home: spec.container_mount_home,
        container_env: spec.container_env,
        container_entrypoint: if spec.container_entrypoint.is_empty() {
            None
        } else {
            Some(spec.container_entrypoint)
        },
        container_remap_root: spec.container_remap_root,
        container_auth_socket: spec.container_auth_socket,
        burst_buffer: if spec.burst_buffer.is_empty() {
            None
        } else {
            Some(spec.burst_buffer)
        },
        begin_time: spec.begin_time.map(|ts| {
            chrono::DateTime::from_timestamp(ts.seconds, ts.nanos as u32)
                .unwrap_or_else(chrono::Utc::now)
        }),
        deadline: spec.deadline.map(|ts| {
            chrono::DateTime::from_timestamp(ts.seconds, ts.nanos as u32)
                .unwrap_or_else(chrono::Utc::now)
        }),
        spread_job: spec.spread_job,
        topology: if spec.topology.is_empty() {
            None
        } else {
            Some(spec.topology)
        },
        host_network: spec.host_network,
        privileged: spec.privileged,
        host_ipc: spec.host_ipc,
        shm_size: if spec.shm_size.is_empty() {
            None
        } else {
            Some(spec.shm_size)
        },
        extra_resources: spec.extra_resources,
        open_mode: if spec.open_mode.is_empty() {
            None
        } else {
            Some(spec.open_mode)
        },
        pty: spec.pty,
        submit_line: sanitize_submit_line(&spec.submit_line),
        client_keepalive: spec.client_keepalive,
        cpus_per_gpu: spec.cpus_per_gpu,
        script_placement,
        k8s,
    };

    // GPU demand is validated in `Cluster::submit_job` after node-count
    // normalization, so `-N4 -n1 --gpus=2` (valid once reduced to one node)
    // is not rejected against the pre-normalization node count.
    Ok(job_spec)
}

fn proto_to_resource_set(r: spur_proto::proto::ResourceSet) -> spur_core::resource::ResourceSet {
    // Backfill so no stable_id==0 from a legacy/mixed-version agent reaches accounting.
    #[allow(deprecated)]
    let legacy_gpus = r.gpus;
    let mut rs = spur_core::resource::ResourceSet {
        cpus: r.cpus,
        memory_mb: r.memory_mb,
        devices: spur_core::device::devices_from_proto(r.devices, legacy_gpus),
        generic: r.generic,
        generation: r.generation,
        fabric_binding_version: r.fabric_binding_version,
        block_file_revision: r.block_file_revision.clone(),
        topology: None,
    };
    rs.backfill_stable_ids();
    rs
}

pub(crate) fn identity_role(
    cluster: &crate::cluster::ClusterManager,
    identity: Option<&spur_core::auth::Identity>,
) -> Option<spur_core::rbac::Role> {
    let id = identity?;
    let auth = &cluster.config().auth;
    let cache = cluster.association_cache();
    Some(spur_core::rbac::resolve_caller_role(
        id,
        auth,
        cache.admin_level(&id.user).as_deref(),
        cache.is_loaded(),
    ))
}

pub(crate) fn identity_operates_jobs(
    cluster: &crate::cluster::ClusterManager,
    identity: Option<&spur_core::auth::Identity>,
) -> bool {
    identity.is_some_and(|id| {
        cluster.association_cache().is_operator(&id.user)
            || identity_role(cluster, Some(id)).is_some_and(|r| r.operates_jobs())
    })
}

/// The read scope for job records: `All` for an unauthenticated caller, an
/// Operator, an Administrator, or any caller when `[auth] private_data` does not
/// list `jobs`; `Caller` for a plain User once `jobs` is private.
pub(crate) fn job_read_scope(
    cluster: &crate::cluster::ClusterManager,
    identity: Option<&spur_core::auth::Identity>,
) -> spur_core::rbac::ReadScope {
    spur_core::rbac::read_scope(
        identity,
        identity_role(cluster, identity),
        cluster.config().auth.jobs_private(),
    )
}

/// The read scope for `scontrol show assoc_mgr`, gated by
/// `[auth] private_data = ["usage"]`.
fn usage_read_scope(
    cluster: &crate::cluster::ClusterManager,
    identity: Option<&spur_core::auth::Identity>,
) -> spur_core::rbac::ReadScope {
    spur_core::rbac::read_scope(
        identity,
        identity_role(cluster, identity),
        cluster.config().auth.usage_private(),
    )
}

/// The read scope for `scontrol show reservation`, gated by
/// `[auth] private_data = ["reservations"]`.
fn reservation_read_scope(
    cluster: &crate::cluster::ClusterManager,
    identity: Option<&spur_core::auth::Identity>,
) -> spur_core::rbac::ReadScope {
    spur_core::rbac::read_scope(
        identity,
        identity_role(cluster, identity),
        cluster.config().auth.reservations_private(),
    )
}

/// Which reservations `identity` may see by name.
fn reservation_visibility(
    cluster: &crate::cluster::ClusterManager,
    identity: Option<&spur_core::auth::Identity>,
) -> impl Fn(&Reservation) -> bool {
    let scope = reservation_read_scope(cluster, identity);
    let accounts = match &scope {
        spur_core::rbac::ReadScope::Caller(user)
        | spur_core::rbac::ReadScope::Coordinated { user, .. } => {
            cluster.association_cache().accounts_for(user)
        }
        spur_core::rbac::ReadScope::All => None,
    };
    move |res| match &scope {
        spur_core::rbac::ReadScope::All => true,
        spur_core::rbac::ReadScope::Caller(user)
        | spur_core::rbac::ReadScope::Coordinated { user, .. } => {
            res.visible_to(user, accounts.as_deref())
        }
    }
}

/// The assoc-mgr `users=` filter: an unrestricted caller keeps the selector
/// (empty means every user), a scoped caller is pinned to their own user.
fn assoc_mgr_user_filter(scope: &spur_core::rbac::ReadScope, requested: &str) -> Option<String> {
    match scope {
        spur_core::rbac::ReadScope::All => (!requested.is_empty()).then(|| requested.to_string()),
        spur_core::rbac::ReadScope::Caller(user)
        | spur_core::rbac::ReadScope::Coordinated { user, .. } => Some(user.clone()),
    }
}

fn k8s_spec_from_proto(spec: spur_proto::proto::K8sClusterSpec) -> Result<K8sJobSpec, Status> {
    let distro = match spec.distro.as_str() {
        "" | "k0s" => K8sDistro::K0s,
        other => {
            return Err(Status::invalid_argument(format!(
                "unsupported Kubernetes distribution {other:?}; the only accepted value is k0s"
            )))
        }
    };
    Ok(K8sJobSpec {
        name: spec.name,
        distro,
        control_plane: spec.control_plane.max(1),
        submit_grant_unverifiable: false,
    })
}

pub(crate) fn k8s_spec_to_proto(spec: &K8sJobSpec) -> spur_proto::proto::K8sClusterSpec {
    spur_proto::proto::K8sClusterSpec {
        name: spec.name.clone(),
        distro: spec.distro.as_str().to_string(),
        control_plane: spec.control_plane,
    }
}

fn k8s_info_from_spec(spec: &K8sJobSpec) -> spur_proto::proto::K8sClusterInfo {
    spur_proto::proto::K8sClusterInfo {
        name: spec.name.clone(),
        distro: spec.distro.as_str().to_string(),
        ..Default::default()
    }
}

fn job_to_proto(job: &spur_core::job::Job) -> JobInfo {
    use spur_core::hostlist;

    // A reservation's nodes and placement stay provisional until the run starts.
    let run_started = job.start_time.is_some();
    JobInfo {
        preemption_usage: Some(crate::metrics_proto::preemption_usage_to_proto(
            &job.preemption_usage,
        )),
        cpus_per_gpu: job.spec.cpus_per_gpu,
        alloc_cpus: None,
        gpu_bindings: job
            .per_node_alloc
            .iter()
            .filter_map(|(node, alloc)| {
                alloc
                    .gpu_binding
                    .as_ref()
                    .map(|binding| (node.clone(), spur_core::gpu_binding::to_proto(binding)))
            })
            .collect(),
        fabric_bindings: job
            .per_node_alloc
            .iter()
            .filter_map(|(node, allocation)| {
                allocation
                    .fabric_binding
                    .as_ref()
                    .map(|binding| (node.clone(), spur_core::fabric_binding::to_proto(binding)))
            })
            .collect(),
        job_id: job.job_id,
        name: job.spec.name.clone(),
        user: job.spec.user.clone(),
        uid: job.spec.uid,
        partition: job.spec.partition.clone().unwrap_or_default(),
        effective_partition: job.effective_partition.clone().unwrap_or_default(),
        account: job.spec.account.clone().unwrap_or_default(),
        state: job.state.to_proto_i32(),
        state_reason: job.state_reason(),
        submit_time: Some(datetime_to_proto(job.submit_time)),
        start_time: job.start_time.map(datetime_to_proto),
        end_time: job.reported_end_time().map(datetime_to_proto),
        preempt_time: job
            .preempt_grace()
            .map(|p| datetime_to_proto(p.signaled_at)),
        time_limit: job.spec.time_limit.map(|d| prost_types::Duration {
            seconds: d.num_seconds(),
            nanos: 0,
        }),
        run_time: job.run_time().map(|d| prost_types::Duration {
            seconds: d.num_seconds(),
            nanos: 0,
        }),
        num_nodes: job.spec.num_nodes,
        num_tasks: job.spec.num_tasks,
        cpus_per_task: job.spec.cpus_per_task,
        nodelist: if job.allocated_nodes.is_empty() {
            String::new()
        } else {
            hostlist::compress(&job.allocated_nodes)
        },
        work_dir: job.spec.work_dir.clone(),
        command: job
            .spec
            .script
            .as_deref()
            .map(|s| {
                s.lines()
                    .find(|l| !l.starts_with('#') && !l.trim().is_empty())
                    .unwrap_or("")
                    .to_string()
            })
            .unwrap_or_default(),
        exit_code: job.exit_code.unwrap_or(0),
        exit_signal: job.exit_signal,
        derived_exit_code: job.derived_exit_code,
        stdout_path: job
            .actual_stdout_path
            .clone()
            .unwrap_or_else(|| job.resolved_stdout()),
        stderr_path: job
            .actual_stderr_path
            .clone()
            .unwrap_or_else(|| job.resolved_stderr()),
        stdin_path: job.resolved_stdin().unwrap_or_default(),
        resources: job.allocated_resources.as_ref().map(allocations_to_proto),
        priority: job.priority,
        qos: job.spec.qos.clone().unwrap_or_default(),
        array_job_id: job.spec.array_job_id.unwrap_or(0),
        array_task_id: job.spec.array_task_id.unwrap_or(0),
        reservation: job.spec.reservation.clone().unwrap_or_default(),
        comment: job.spec.comment.clone().unwrap_or_default(),
        srun_step_dispatch: job.srun_step_dispatch,
        req_gpus: spur_core::job::effective_gpus(&job.spec, job.spec.num_nodes) as u32,
        req_gpus_detail: requested_gpus_detail(&job.spec),
        preempted_by: job.preempted_by.unwrap_or(0),
        preempt_mode: job.preempt_mode.clone().unwrap_or_default(),
        preempt_qos: job.preempt_qos.clone().unwrap_or_default(),
        req_nodelist: job.spec.nodelist.clone().unwrap_or_default(),
        exc_nodelist: job.spec.exclude.clone().unwrap_or_default(),
        features: job.spec.constraint.clone().unwrap_or_default(),
        dependency: job.spec.dependency.clone(),
        submit_line: job.spec.submit_line.clone().unwrap_or_default(),
        req_tres: requested_tres(&job.spec),
        min_cpus_node: min_cpus_per_node(&job.spec).try_into().unwrap_or(u32::MAX),
        min_memory_node_mb: min_memory_requested_mb(&job.spec),
        min_memory_is_per_cpu: job.spec.memory_per_node_mb.is_none()
            && job.spec.memory_per_cpu_mb.is_some(),
        mem_per_tres: job
            .spec
            .memory_per_gpu_mb
            .map(|mb| format!("gpu:{mb}"))
            .unwrap_or_default(),
        idle_fill: job.idle_fill,
        end_reason: String::new(),
        end_reason_detail: String::new(),
        ended_by: String::new(),
        ended_by_uid: None,
        suspended_by: job
            .suspended_by
            .as_ref()
            .map(|a| a.user.clone())
            .unwrap_or_default(),
        last_requeue: job
            .last_requeue
            .as_ref()
            .map(|r| r.kind.clone())
            .unwrap_or_default(),
        last_requeue_by: job
            .last_requeue
            .as_ref()
            .and_then(|r| r.by.as_ref())
            .map(|a| a.user.clone())
            .unwrap_or_default(),
        eligible_time: Some(datetime_to_proto(job.eligible_time())),
        accrue_time: Some(datetime_to_proto(job.accrue_time())),
        last_sched_eval: job.last_sched_eval.map(datetime_to_proto),
        deadline: job.spec.deadline.map(datetime_to_proto),
        time_min: job.spec.time_min.map(|d| prost_types::Duration {
            seconds: d.num_seconds(),
            nanos: 0,
        }),
        requeue: job.spec.requeue,
        restarts: job
            .requeue_count
            .saturating_add(job.preempt_requeue_count)
            .saturating_add(job.user_requeue_count),
        batch_flag: job.spec.is_batch(),
        exclusive: job.spec.exclusive,
        // Filled by annotate_jobs_with_planned_reservations: the scheduler's
        // plan lives on the cluster, not the job record.
        planned_start_time: None,
        sched_nodelist: String::new(),
        batch_host: job
            .allocated_nodes
            .first()
            .filter(|_| run_started && job.spec.is_batch())
            .cloned()
            .unwrap_or_default(),
        script_placement: ScriptPlacement::to_wire(job.spec.script_placement),
        resolved_script_placement: if run_started {
            job.script_placement().to_string()
        } else {
            String::new()
        },
        k8s: job.spec.k8s.as_ref().map(k8s_info_from_spec),
    }
}

/// Client-asserted, replicated in every Raft entry, and printed to a terminal,
/// so it is bounded in bytes and stripped of terminal-controlling characters.
const MAX_SUBMIT_LINE_BYTES: usize = 1024;

/// Neutralize characters that would rewrite an operator's terminal or reorder
/// the rendered text, and bound the length. Controls become spaces rather than
/// vanishing, so `--wrap $'a\nb'` cannot silently render as one token.
fn sanitize_submit_line(raw: &str) -> Option<String> {
    let mut cleaned = String::new();
    for c in raw.chars() {
        let c = if c.is_control() || is_format_char(c) {
            ' '
        } else {
            c
        };
        if cleaned.len() + c.len_utf8() > MAX_SUBMIT_LINE_BYTES {
            cleaned.push('…');
            break;
        }
        cleaned.push(c);
    }
    let trimmed = cleaned.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// Unicode `Cf`: bidi overrides and zero-width joiners render deceptively but
/// are not `char::is_control`.
fn is_format_char(c: char) -> bool {
    matches!(c, '\u{00ad}' | '\u{061c}' | '\u{180e}' | '\u{200b}'..='\u{200f}'
        | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2064}' | '\u{2066}'..='\u{206f}'
        | '\u{feff}' | '\u{fff9}'..='\u{fffb}' | '\u{110bd}' | '\u{110cd}'
        | '\u{13430}'..='\u{1343f}' | '\u{1bca0}'..='\u{1bca3}'
        | '\u{1d173}'..='\u{1d17a}' | '\u{e0000}'..='\u{e007f}')
}

/// Tasks landing on one node, for the per-node minima Slurm reports. Nothing
/// bounds the inputs at submit, so this family saturates rather than overflows.
fn tasks_per_node(spec: &spur_core::job::JobSpec) -> u64 {
    spec.tasks_per_node.map(u64::from).unwrap_or_else(|| {
        let nodes = u64::from(spec.num_nodes.max(1));
        u64::from(spec.num_tasks.max(1)).div_ceil(nodes)
    })
}

fn min_cpus_per_node(spec: &spur_core::job::JobSpec) -> u64 {
    let tasks = u32::try_from(tasks_per_node(spec)).unwrap_or(u32::MAX);
    let gpus = u32::try_from(spur_core::partition_limits::even_node_gpus(spec)).unwrap_or(u32::MAX);
    u64::from(spec.cpus_on_node(tasks, gpus).max(1))
}

/// The memory floor as requested. A `--mem-per-cpu` job reports the per-CPU
/// figure verbatim; Slurm labels that MinMemoryCPU rather than converting it.
fn min_memory_requested_mb(spec: &spur_core::job::JobSpec) -> u64 {
    spec.memory_per_node_mb
        .or(spec.memory_per_cpu_mb)
        .unwrap_or(0)
}

/// Slurm-style requested TRES summary. `billing` is omitted: Spur has no TRES
/// billing weights, and emitting a made-up value would misreport usage.
fn requested_tres(spec: &spur_core::job::JobSpec) -> String {
    let nodes = u64::from(spec.num_nodes.max(1));
    // The CPU total is the job's real ask, not the per-node minimum scaled up:
    // an uneven split (-N2 -n7) would otherwise round the total upward.
    let cpu_total = spec.total_cpus().max(1);
    let mut parts = vec![format!("cpu={cpu_total}"), format!("node={nodes}")];

    // Memory totals the real ask too: per-CPU memory over the CPU total, and
    // per-GPU memory (which differs per node) over the GPU total.
    let mem_mb = match (spec.memory_per_node_mb, spec.memory_per_cpu_mb) {
        (Some(per_node), _) => per_node.saturating_mul(nodes),
        (None, Some(per_cpu)) => per_cpu.saturating_mul(cpu_total),
        (None, None) => spur_core::job::effective_memory_mb(spec, nodes as u32),
    };
    if mem_mb > 0 {
        parts.insert(1, format!("mem={mem_mb}M"));
    }

    let gpus = spur_core::job::effective_gpus(spec, nodes as u32);
    if gpus > 0 {
        parts.push(format!("gres/gpu={gpus}"));
    }

    parts.join(",")
}

/// Human-readable summary of a job's GPU request for display.
fn requested_gpus_detail(spec: &spur_core::job::JobSpec) -> String {
    let ty = |t: Option<&str>| t.map(|t| format!("{t}:")).unwrap_or_default();

    // Per-task form: render from the raw spec field (before resolution into PerNode).
    if let Some(ref r) = spec.gpus_per_task {
        return format!("gpu:{}{}/task", ty(r.gpu_type.as_deref()), r.count);
    }

    use spur_core::gpu_request::GpuDemand;
    let Ok(demand) = spur_core::gpu_request::resolve_gpu_demand(spec) else {
        return String::new();
    };
    match demand {
        GpuDemand::None => String::new(),
        GpuDemand::Total { count, gpu_type } => format!("gpu:{}{}", ty(gpu_type.as_deref()), count),
        GpuDemand::PerNode { counts, gpu_type } => {
            let first = counts.first().copied().unwrap_or(0);
            if counts.iter().all(|&c| c == first) {
                format!("gpu:{}{}/node", ty(gpu_type.as_deref()), first)
            } else {
                let list = counts
                    .iter()
                    .map(|c| c.to_string())
                    .collect::<Vec<_>>()
                    .join(",");
                format!("gpu:{}[{}]/node", ty(gpu_type.as_deref()), list)
            }
        }
    }
}

/// Which side of the hierarchy a usage record came from. A QOS names its
/// per-user caps `MaxJobsPU`/`MaxTRESPU`, an association names its own
/// `MaxJobs`/`MaxSubmitJobs`, so the same breach reads differently.
#[derive(Clone, Copy)]
enum AssocMgrScope {
    Qos,
    Association,
}

impl AssocMgrScope {
    fn cap_name(self, cap: spur_core::accounting::Cap) -> &'static str {
        use spur_core::accounting::Cap;
        match (self, cap) {
            (Self::Qos, Cap::MaxJobs) => "MaxJobsPU",
            (Self::Qos, Cap::MaxSubmitJobs) => "MaxSubmitJobsPU",
            (Self::Qos, Cap::MaxTres) => "MaxTRESPU",
            (Self::Association, Cap::MaxJobs) => "MaxJobs",
            (Self::Association, Cap::MaxSubmitJobs) => "MaxSubmitJobs",
            (Self::Association, Cap::MaxTres) => "MaxTRES",
            (_, Cap::GrpTres) => "GrpTRES",
            (_, Cap::GrpSubmitJobs) => "GrpSubmitJobs",
            (_, Cap::GrpWall) => "GrpWall",
        }
    }
}

/// One scope record onto the wire, users nested inside it. An unset cap carries
/// the `INFINITE` sentinel, keeping it distinguishable from a literal `0` cap as
/// `sacctmgr` already does, and TRES are `<name>=<value>` strings (e.g.
/// `cpu=36,node=9`), empty when nothing is held or capped. Caps and consumption
/// stay separate fields: composing Slurm's `Limit(Consumed)` display is the
/// client's job, and a machine consumer should not have to take it apart again.
/// Caps already exceeded are named here rather than in the client, so every
/// consumer reads the same verdict.
fn assoc_mgr_to_proto(
    usage: &spur_core::accounting::ScopeLimitUsage,
    scope: AssocMgrScope,
) -> AssocMgrRecord {
    AssocMgrRecord {
        scope: usage.scope.clone(),
        grp_running_jobs: usage.grp_running_jobs,
        grp_submitted_jobs: usage.grp_submitted_jobs,
        grp_running_tres: usage.grp_running_tres.format(),
        grp_tres: opt_tres(&usage.grp_tres),
        grp_submit_jobs: opt_cap(usage.grp_submit_jobs),
        max_wall_minutes: opt_cap(usage.max_wall_minutes),
        max_tres_per_job: opt_tres(&usage.max_tres_per_job),
        max_submit_jobs_per_account: opt_cap(usage.max_submit_jobs_per_account),
        grp_wall_minutes: opt_cap(usage.grp_wall_minutes),
        grp_wall_consumed_minutes: opt_consumed(usage.grp_wall_consumed_minutes),
        scope_caps: usage.user_caps.as_ref().map(|caps| AssocMgrCaps {
            max_jobs: opt_cap(caps.max_jobs),
            max_submit_jobs: opt_cap(caps.max_submit_jobs),
            max_tres: opt_tres(&caps.max_tres),
        }),
        users: usage
            .users
            .iter()
            .map(|user| AssocMgrUserRecord {
                user: user.user.clone(),
                running_jobs: user.running_jobs,
                submitted_jobs: user.submitted_jobs,
                running_tres: user.running_tres.format(),
                max_jobs: opt_cap(user.caps.max_jobs),
                max_submit_jobs: opt_cap(user.caps.max_submit_jobs),
                max_tres: opt_tres(&user.caps.max_tres),
                max_tres_per_job: opt_tres(&user.caps.max_tres_per_job),
                over_limit: cap_names(user.exceeded_caps(), scope),
            })
            .collect(),
        over_limit: cap_names(usage.exceeded_caps(), scope),
    }
}

fn opt_cap(v: Option<u32>) -> u32 {
    v.unwrap_or(spur_core::accounting::INFINITE)
}

fn opt_tres(t: &Option<spur_core::accounting::TresRecord>) -> String {
    t.as_ref().map(|t| t.format()).unwrap_or_default()
}

/// Unread spend goes out as `INFINITE` so a client can tell it from a real zero; a
/// real value is clamped below the sentinel so the two never collide.
fn opt_consumed(v: Option<u64>) -> u32 {
    match v {
        None => spur_core::accounting::INFINITE,
        Some(m) => m.min(u64::from(spur_core::accounting::INFINITE - 1)) as u32,
    }
}

fn cap_names(caps: Vec<spur_core::accounting::Cap>, scope: AssocMgrScope) -> Vec<String> {
    caps.into_iter()
        .map(|c| scope.cap_name(c).to_string())
        .collect()
}

/// The GPU-reserved CPU list and the cores each GPU reserves (one GPU's
/// count: every GPU gets the same number or the layout fails).
fn reserved_display(node: &spur_core::node::Node) -> (String, u32) {
    let Some(layout) = node.core_layout.as_ref() else {
        return (String::new(), 0);
    };
    let mut all: Vec<u32> = layout
        .gpu_reserved
        .iter()
        .flat_map(|g| g.cpus.iter().copied())
        .collect();
    all.sort_unstable();
    let per_gpu = match (
        layout.gpu_reserved.first(),
        &node.detected_resources.topology,
    ) {
        (Some(first), Some(topology)) => topology
            .cores
            .iter()
            .filter(|c| c.cpus.iter().any(|cpu| first.cpus.contains(cpu)))
            .count() as u32,
        _ => 0,
    };
    (spur_core::cpu_topology::format_cpu_list(&all), per_gpu)
}

fn node_to_proto(node: &spur_core::node::Node) -> NodeInfo {
    // Core-spec display fields come from the CPU layout; the memory reservation
    // is shown for memory-only nodes too, which have no CPU layout.
    let (spec_cpus_display, spec_core_count) = match &node.core_layout {
        Some(layout) if !layout.spec_cpus.is_empty() => {
            let list = spur_core::cpu_topology::format_cpu_list(&layout.spec_cpus);
            let cores = node
                .detected_resources
                .topology
                .as_ref()
                .map(|t| {
                    t.cores
                        .iter()
                        .filter(|c| c.cpus.iter().any(|cpu| layout.spec_cpus.contains(cpu)))
                        .count() as u32
                })
                .unwrap_or(0);
            (list, cores)
        }
        _ => (String::new(), 0),
    };
    let (reserved_cpus, restricted_cores_per_gpu) = reserved_display(node);
    let spec_mem_mb = node.spec_memory_mb;
    let layout_drain = node.layout_drain_reason();
    let state = if layout_drain.is_some() {
        spur_core::node::NodeState::Drain.to_proto_i32()
    } else {
        node.state.to_proto_i32()
    };
    let (state_reason, reason_uid, reason_time) = match layout_drain {
        Some(reason) => (reason, None, None),
        None => (
            node.state_reason.clone().unwrap_or_default(),
            node.reason_uid,
            node.reason_time.map(datetime_to_proto),
        ),
    };
    NodeInfo {
        name: node.name.clone(),
        state,
        state_reason,
        partitions: node.partitions.clone(),
        total_resources: Some(resource_to_proto(&node.total_resources)),
        alloc_resources: Some(allocations_to_proto(&node.alloc_resources)),
        arch: node.arch.clone(),
        os: node.os.clone(),
        cpu_load: node.cpu_load,
        free_memory_mb: node.free_memory_mb,
        boot_time: node.boot_time.map(datetime_to_proto),
        last_busy: node.last_busy.map(datetime_to_proto),
        slurmd_start_time: node.agent_start_time.map(datetime_to_proto),
        switch_name: node.switch_name.clone().unwrap_or_default(),
        active_reservation: String::new(),
        labels: node.labels.clone(),
        reservation_maint: false,
        in_reservation: false,
        features: node.features.clone(),
        planned_job_id: 0,
        planned_start: None,
        reason_uid,
        reason_time,
        agent_port: u32::from(node.port),
        spec_cpus: spec_cpus_display,
        core_spec_count: spec_core_count,
        mem_spec_mb: spec_mem_mb,
        cpu_tot: node.cpu_tot(),
        not_responding: node.not_responding,
        restricted_cores_per_gpu,
        reserved_cpus,
        socket_core_thread: node.socket_core_thread().map(|s| SocketCoreThread {
            sockets: s.sockets,
            cores_per_socket: s.cores_per_socket,
            threads_per_core: s.threads_per_core,
        }),
        gpu_cpus: node
            .gpu_cpus()
            .into_iter()
            .map(|g| GpuCpus {
                stable_id: g.stable_id,
                reserved_cpus: spur_core::cpu_topology::format_cpu_list(&g.reserved),
                affinity_cpus: spur_core::cpu_topology::format_cpu_list(&g.affinity),
            })
            .collect(),
        capabilities: node.capabilities.clone(),
    }
}

fn partition_to_proto(part: &spur_core::partition::Partition) -> PartitionInfo {
    PartitionInfo {
        name: part.name.clone(),
        state: part.state.display().to_string(),
        is_default: part.is_default,
        total_nodes: 0,
        total_cpus: 0,
        nodes: part.nodes.clone(),
        max_time: part.max_time_minutes.map(|m| prost_types::Duration {
            seconds: m as i64 * 60,
            nanos: 0,
        }),
        default_time: part.default_time_minutes.map(|m| prost_types::Duration {
            seconds: m as i64 * 60,
            nanos: 0,
        }),
        max_nodes: part.max_nodes.unwrap_or(0),
        min_nodes: part.min_nodes,
        allow_root: part.allow_root,
        exclusive_user: part.exclusive_user,
        allow_accounts: part.allow_accounts.join(","),
        allow_groups: part.allow_groups.join(","),
        allow_qos: part.allow_qos.join(","),
        deny_accounts: part.deny_accounts.join(","),
        deny_qos: part.deny_qos.join(","),
        preempt_mode: spur_core::partition::preempt_mode_str(part.preempt_mode).to_string(),
        priority_tier: part.priority_tier,
        preempt_exempt_time: part.preempt_exempt_time,
        grace_time: part.grace_time,
        max_cpus_per_node: part
            .max_tres_per_node
            .get(spur_core::partition::TRES_CPU)
            .map(|&cpus| u32::try_from(cpus).unwrap_or(u32::MAX)),
        max_tres_per_node: part
            .max_tres_per_node
            .iter()
            .map(|(key, limit)| (key.clone(), *limit))
            .collect(),
        max_mem_per_node: part.max_mem_per_node,
        max_mem_per_cpu: part.max_mem_per_cpu,
        def_mem_per_node: part.def_mem_per_node,
        def_mem_per_cpu: part.def_mem_per_cpu,
        def_mem_per_gpu: part.def_mem_per_gpu,
        qos: part.qos.clone().unwrap_or_default(),
        def_cpu_per_gpu: part.def_cpu_per_gpu,
    }
}

/// Resource caps and memory policy a partition is created with; the `max_cpus_per_node`
/// alias with a `cpu` map key is rejected, as in `spur.conf`.
fn create_request_limits(
    req: &CreatePartitionRequest,
) -> Result<spur_core::partition_limits::PartitionResourceLimits, Status> {
    // 0 is how scontrol sends UNLIMITED, and it clears on update, so a 0 alias
    // or memory knob reads as unset; only an explicit map entry of 0 forbids.
    let set = |value: Option<u64>| value.filter(|v| *v != 0);
    let max_tres_per_node = spur_core::partition_limits::fold_max_cpus_per_node(
        req.max_tres_per_node.clone().into_iter().collect(),
        req.max_cpus_per_node.filter(|cpus| *cpus != 0),
    )
    .map_err(Status::invalid_argument)?;
    Ok(spur_core::partition_limits::PartitionResourceLimits {
        max_tres_per_node,
        max_mem_per_node: set(req.max_mem_per_node),
        max_mem_per_cpu: set(req.max_mem_per_cpu),
        def_mem_per_node: set(req.def_mem_per_node),
        def_mem_per_cpu: set(req.def_mem_per_cpu),
        def_mem_per_gpu: set(req.def_mem_per_gpu),
        def_cpu_per_gpu: req.def_cpu_per_gpu.filter(|v| *v != 0),
    })
}

/// Resource-limit changes an update asks for: a `max_cpus_per_node` or memory knob of 0
/// clears it (proto contract); the map is replaced only when asked to.
fn update_request_limits(
    req: &UpdatePartitionRequest,
) -> spur_core::partition_limits::PartitionLimitsUpdate {
    let clearable = |value: Option<u64>| value.map(|v| (v != 0).then_some(v));
    let replace_map = req.set_max_tres_per_node || !req.max_tres_per_node.is_empty();
    spur_core::partition_limits::PartitionLimitsUpdate {
        max_tres_per_node: replace_map.then(|| req.max_tres_per_node.clone().into_iter().collect()),
        max_cpus_per_node: req.max_cpus_per_node.map(|v| (v != 0).then_some(v)),
        max_mem_per_node: clearable(req.max_mem_per_node),
        max_mem_per_cpu: clearable(req.max_mem_per_cpu),
        def_mem_per_node: clearable(req.def_mem_per_node),
        def_mem_per_cpu: clearable(req.def_mem_per_cpu),
        def_mem_per_gpu: clearable(req.def_mem_per_gpu),
        def_cpu_per_gpu: req.def_cpu_per_gpu.map(|v| (v != 0).then_some(v)),
    }
}

pub(crate) fn allocations_to_proto(
    r: &spur_core::resource::ResourceAllocations,
) -> spur_proto::proto::ResourceAllocations {
    use std::collections::HashMap;
    spur_proto::proto::ResourceAllocations {
        cpus: r.cpus,
        memory_mb: r.memory_mb,
        devices: r
            .devices
            .iter()
            .map(|(name, devs)| {
                (
                    name.clone(),
                    spur_proto::proto::DeviceAllocations {
                        devices: devs
                            .iter()
                            .map(|d| spur_proto::proto::AllocatedDevice {
                                device_id: d.device_id,
                                count: d.count,
                            })
                            .collect(),
                    },
                )
            })
            .collect::<HashMap<_, _>>(),
        generation: r.generation,
        gpu_binding: r.gpu_binding.as_ref().map(spur_core::gpu_binding::to_proto),
        fabric_binding: r
            .fabric_binding
            .as_ref()
            .map(spur_core::fabric_binding::to_proto),
        reserved_cpus: r.reserved_cpus,
    }
}

pub(crate) fn resource_to_proto(
    r: &spur_core::resource::ResourceSet,
) -> spur_proto::proto::ResourceSet {
    let (devices, legacy_gpus) = spur_core::device::devices_to_proto(&r.devices);
    #[allow(deprecated)]
    spur_proto::proto::ResourceSet {
        cpus: r.cpus,
        memory_mb: r.memory_mb,
        gpus: legacy_gpus,
        devices,
        generic: r.generic.clone(),
        generation: r.generation,
        fabric_binding_version: r.fabric_binding_version,
        block_file_revision: r.block_file_revision.clone(),
    }
}

pub(crate) fn datetime_to_proto(dt: chrono::DateTime<chrono::Utc>) -> prost_types::Timestamp {
    prost_types::Timestamp {
        seconds: dt.timestamp(),
        nanos: dt.timestamp_subsec_nanos() as i32,
    }
}

/// Whether a node passes a GetNodes request's name/partition filters. A `None`
/// name set matches every name; an empty `partition` matches every partition.
/// `allowed_names` is the caller-expanded Slurm hostlist. `partition` accepts a
/// Slurm-style comma-separated list, matching if any token names a node partition.
fn node_matches_filter(
    node: &spur_core::node::Node,
    allowed_names: Option<&HashSet<String>>,
    partition: &str,
) -> bool {
    if let Some(allowed) = allowed_names {
        if !allowed.contains(&node.name) {
            return false;
        }
    }
    let mut tokens = partition
        .split(',')
        .map(str::trim)
        .filter(|p| !p.is_empty());
    if partition.trim().is_empty() {
        return true;
    }
    tokens.any(|req| node.partitions.iter().any(|p| p == req))
}

/// `named` says which reservations the caller may see by name. A hidden one
/// still marks the node reserved, so `sinfo` keeps showing `resv`/`maint`.
fn annotate_nodes_with_reservations(
    nodes: &mut [NodeInfo],
    reservations: &[Reservation],
    now: DateTime<Utc>,
    named: impl Fn(&Reservation) -> bool,
) {
    for node_info in nodes.iter_mut() {
        node_info.reservation_maint = false;
        node_info.in_reservation = false;
        node_info.active_reservation.clear();
        for res in reservations {
            if res.is_active(now) && res.covers_node(&node_info.name) {
                node_info.in_reservation = true;
                if node_info.active_reservation.is_empty() && named(res) {
                    node_info.active_reservation = res.name.clone();
                }
                if res.flags.maint {
                    node_info.reservation_maint = true;
                }
            }
        }
    }
}

fn cluster_not_found(job_id: u32, name: &str) -> Status {
    if job_id != 0 {
        return Status::not_found(format!("job {job_id} has no kubernetes cluster"));
    }
    Status::not_found(format!("no live kubernetes cluster named '{name}'"))
}

/// The cluster job a request addresses; `job_id` wins over `name`.
fn find_cluster_job(
    cm: &ClusterManager,
    job_id: u32,
    name: &str,
) -> Result<spur_core::job::Job, Status> {
    let id = match job_id {
        0 => cm
            .live_k8s_cluster_job(name)
            .ok_or_else(|| cluster_not_found(0, name))?,
        id => id,
    };
    cm.get_job(id)
        .filter(|job| job.spec.k8s.is_some())
        .ok_or_else(|| cluster_not_found(id, name))
}

fn job_cluster_record(
    cm: &ClusterManager,
    job: &spur_core::job::Job,
) -> Result<spur_core::k0s::K8sJobCluster, Status> {
    cm.k8s_job_cluster(job.job_id).ok_or_else(|| {
        Status::failed_precondition(format!(
            "the cluster of job {} is not up (job is {})",
            job.job_id, job.state
        ))
    })
}

/// Named fields: these are security inputs, and three adjacent bools are easy to transpose.
struct JobKubeconfigAsk<'a> {
    owner: &'a str,
    caller: &'a str,
    is_admin: bool,
    verified: bool,
    unverified_allowed: bool,
}

/// The kubeconfig is the cluster's admin credential: the owner or an Administrator. Without a verified
/// identity the caller is client-asserted, so it is served only when `allow_admin_kubeconfig` is on.
fn authorize_job_kubeconfig(ask: &JobKubeconfigAsk) -> Result<(), Status> {
    let entitled = ask.is_admin || (!ask.caller.is_empty() && ask.caller == ask.owner);
    if !entitled {
        return Err(Status::permission_denied(
            "the cluster's kubeconfig is available to the job's owner or a cluster admin",
        ));
    }
    if !ask.verified && !ask.unverified_allowed {
        return Err(Status::permission_denied(
            "serving a cluster's admin kubeconfig to a caller without a verified identity is \
             disabled ([cluster] allow_admin_kubeconfig = false)",
        ));
    }
    Ok(())
}

/// Reads only replicated state, so it does no RPC and callers hold no lock across it.
fn annotate_jobs_with_clusters(jobs: &mut [JobInfo], cm: &ClusterManager) {
    for job in jobs.iter_mut() {
        let Some(info) = job.k8s.as_mut() else {
            continue;
        };
        let Some(record) = cm.k8s_job_cluster(job.job_id) else {
            continue;
        };
        let host = crate::k8s_job_lifecycle::cluster_api_host(cm, &record);
        info.phase = crate::cluster_k8s::phase_str(record.state.phase);
        info.api_endpoint = if host.is_empty() {
            String::new()
        } else {
            crate::k8s_job_lifecycle::api_endpoint(&host)
        };
        info.control_plane_nodes = record.state.controllers();
    }
}

/// Surface the future slot the scheduler is holding for a pending job, so
/// `StartTime` answers "when" instead of staying N/A while the job waits.
fn annotate_jobs_with_planned_reservations(jobs: &mut [JobInfo], cluster: &ClusterManager) {
    if jobs.is_empty() {
        return;
    }
    cluster.with_planned_job_starts(|by_job| apply_planned_reservations(jobs, by_job));
}

fn apply_planned_reservations(
    jobs: &mut [JobInfo],
    by_job: &spur_sched::backfill::PlannedJobStarts,
) {
    let pending = spur_core::job::JobState::Pending.to_proto_i32();
    for job in jobs.iter_mut().filter(|j| j.state == pending) {
        let Some((nodes, start)) = by_job.get(&job.job_id) else {
            continue;
        };
        job.planned_start_time = Some(datetime_to_proto(*start));
        job.sched_nodelist = spur_core::hostlist::compress(nodes);
    }
}

fn annotate_nodes_with_planned_reservations(nodes: &mut [NodeInfo], cluster: &ClusterManager) {
    for node_info in nodes.iter_mut() {
        // Only meaningful while idle, matching how sinfo displays "plnd" —
        // a node that has since gone Allocated/Down must not report a
        // planned reservation left over from an earlier, staler read.
        if node_info.state != spur_core::node::NodeState::Idle.to_proto_i32() {
            continue;
        }
        if let Some((job_id, start)) = cluster.planned_reservation(&node_info.name) {
            node_info.planned_job_id = job_id;
            node_info.planned_start = Some(datetime_to_proto(start));
        }
    }
}

fn reservation_rpc_status(err: ReservationError) -> Status {
    match err {
        ReservationError::InvalidArgument(m) => Status::invalid_argument(m),
        ReservationError::NotFound(m) => Status::not_found(m),
        ReservationError::AlreadyExists(m) => Status::already_exists(m),
        ReservationError::Raft(m) => Status::internal(m),
    }
}

fn submit_rpc_status(err: crate::cluster::SubmitError) -> Status {
    match err {
        crate::cluster::SubmitError::InvalidArgument(m) => Status::invalid_argument(m),
        crate::cluster::SubmitError::AlreadyExists(m) => Status::already_exists(m),
        crate::cluster::SubmitError::Unavailable(m) => Status::unavailable(m),
        crate::cluster::SubmitError::Internal(m) => Status::internal(m),
    }
}

fn register_node_rpc_status(err: crate::cluster::RegisterNodeError) -> Status {
    match err {
        crate::cluster::RegisterNodeError::PermissionDenied(m) => Status::permission_denied(m),
        crate::cluster::RegisterNodeError::Deleted(m) => Status::failed_precondition(m),
        crate::cluster::RegisterNodeError::Internal(m) => Status::internal(m),
    }
}

fn partition_rpc_status(err: PartitionError) -> Status {
    match err {
        PartitionError::InvalidArgument(m) => Status::invalid_argument(m),
        PartitionError::NotFound(m) => Status::not_found(m),
        PartitionError::AlreadyExists(m) => Status::already_exists(m),
        PartitionError::Raft(m) => Status::internal(m),
    }
}

/// Resolve an `UpdatePartitionRequest`'s max-nodes intent into the
/// `(max_nodes, clear)` pair `ClusterManager::update_partition` expects.
///
/// `clear_max_nodes` and a literal `max_nodes_value == 0` both mean "no limit"
/// (0 is documented as "clear limit" in the proto); neither can express a real
/// 0-node cap. The two inputs must be collapsed into a single `clear` bool that
/// is passed through — forwarding the raw request flag would drop a `--max-nodes
/// 0` clear, since that arrives as `Some(0)` with the flag unset.
fn resolve_max_nodes_update(max_nodes_value: Option<u32>, clear_flag: bool) -> (Option<u32>, bool) {
    let clear = clear_flag || max_nodes_value == Some(0);
    let max_nodes = if clear { None } else { max_nodes_value };
    (max_nodes, clear)
}

/// The partition `grace_time` patch an update asks for: outer `None` leaves it
/// alone, `Some(None)` clears it. A value together with a clear is ambiguous, so
/// it is refused rather than letting one intent silently win.
fn partition_grace_time_update(
    grace_time: Option<u32>,
    clear: bool,
) -> Result<Option<Option<u32>>, Status> {
    match (grace_time, clear) {
        (Some(_), true) => Err(Status::invalid_argument(
            "grace_time and clear_grace_time cannot both be set",
        )),
        (_, true) => Ok(Some(None)),
        (value, false) => Ok(value.map(Some)),
    }
}

fn update_job_err_to_status(err: anyhow::Error) -> Status {
    match err.downcast_ref::<crate::cluster::JobUpdateRefusal>() {
        Some(crate::cluster::JobUpdateRefusal::InvalidArgument(m)) => Status::invalid_argument(m),
        Some(crate::cluster::JobUpdateRefusal::FailedPrecondition(m)) => {
            Status::failed_precondition(m)
        }
        Some(crate::cluster::JobUpdateRefusal::PermissionDenied(m)) => Status::permission_denied(m),
        None => Status::internal(err.to_string()),
    }
}

pub(crate) fn cluster_err_to_precondition_status(err: anyhow::Error) -> Status {
    if err.downcast_ref::<spur_core::auth::AuthError>().is_some() {
        return Status::permission_denied(err.to_string());
    }
    if err
        .downcast_ref::<crate::cluster::OutcomeUnknown>()
        .is_some()
        || err.downcast_ref::<crate::cluster::LateRequeue>().is_some()
    {
        return Status::unavailable(err.to_string());
    }
    Status::failed_precondition(err.to_string())
}

fn cancel_err_to_status(err: CancelError) -> Status {
    let message = err.to_string();
    let code = match err {
        CancelError::NotFound(_) => Code::NotFound,
        CancelError::AlreadyTerminal { .. } => Code::FailedPrecondition,
        CancelError::NotOwner(_) => Code::PermissionDenied,
        CancelError::Internal(e) if e.is::<crate::cluster::OutcomeUnknown>() => Code::Unavailable,
        CancelError::Internal(_) => Code::Internal,
    };
    Status::new(code, message)
}

fn node_complete_to_status(err: NodeCompleteError) -> Status {
    let message = err.to_string();
    let code = match err {
        NodeCompleteError::JobNotFound { .. } => Code::NotFound,
        NodeCompleteError::NodeNotAllocated { .. } => Code::InvalidArgument,
        NodeCompleteError::RaftPropose { .. } => Code::Unavailable,
    };
    Status::new(code, message)
}

/// The nodes to stop after a node report took `job` to `result`. A job in its
/// grace stops them only when the batch script's node reported; a rank exiting
/// elsewhere is a step event.
fn stragglers_after_report(
    job: &spur_core::job::Job,
    result: &crate::cluster::NodeCompleteResult,
    reporting_node: &str,
) -> Vec<String> {
    use crate::cluster::NodeCompleteResult;

    match result {
        NodeCompleteResult::Completing => ended_run_stragglers(job, reporting_node, false),
        NodeCompleteResult::InGrace => ended_run_stragglers(job, reporting_node, true),
        _ => Vec::new(),
    }
}

/// The stop for a job's remaining nodes, as a graceful cancel. The run is read
/// now, so a requeue before the future runs cannot aim it at the next run.
fn remaining_nodes_stop(
    cluster: &Arc<ClusterManager>,
    job_id: u32,
    result: &crate::cluster::NodeCompleteResult,
    reporting_node: &str,
) -> Option<impl std::future::Future<Output = ()> + Send + 'static> {
    let job = cluster.get_job(job_id)?;
    let nodes = stragglers_after_report(&job, result, reporting_node);
    if nodes.is_empty() {
        return None;
    }
    let cluster = cluster.clone();
    let run_attempt = job.run_attempt;
    Some(async move {
        crate::scheduler_loop::cancel_job_on_nodes(&cluster, job_id, run_attempt, &nodes, 0).await;
    })
}

/// Nodes to stop when `reporting_node`'s report ended the run, or retries the one that did, even a
/// finished copy's node held for a step. A per-node run ends at its first failed or last copy; a
/// batch-host one at any report, but in a grace only at the batch host's: the rest just hold.
fn ended_run_stragglers(
    job: &spur_core::job::Job,
    reporting_node: &str,
    in_grace: bool,
) -> Vec<String> {
    let ended = match job.script_placement() {
        ResolvedPlacement::BatchHost => {
            !in_grace || job.allocated_nodes.first().map(String::as_str) == Some(reporting_node)
        }
        ResolvedPlacement::AllNodes => {
            job.all_nodes_completed() || job.first_failed_node.as_deref() == Some(reporting_node)
        }
    };
    if ended {
        job.held_nodes()
    } else {
        Vec::new()
    }
}

/// Only the step that owns the job's lifetime may finalize it; a numbered
/// step or the terminal placeholder speaks for itself, not the allocation.
fn reports_whole_job(step_id: Option<spur_core::step::StepId>) -> bool {
    match step_id {
        Some(id) => spur_core::step::owns_job_lifetime(id),
        None => true,
    }
}

fn validate_completion_report_state_for_rpc(
    state: spur_core::job::JobState,
    exit_code: i32,
) -> Result<(), Status> {
    spur_core::job::JobState::validate_completion_report_state(state, exit_code)
        .map_err(|e| Status::invalid_argument(e.to_string()))
}

/// Shared fixtures for the gRPC tests here and the REST handler tests in
/// `rest::handlers`. Lives in `server` so it can build a `ControllerService`
/// from its private fields.
#[cfg(test)]
pub(crate) mod test_support {
    use super::*;

    /// Identity for a viewer in the read-path handler tests. No NSS resolution
    /// happens on the read path (only ownership/admin comparison), so any
    /// username works.
    pub(crate) fn viewer(user: &str, is_admin: bool) -> spur_core::auth::Identity {
        spur_core::auth::Identity {
            user: user.to_string(),
            uid: 1000,
            gid: 1000,
            is_admin,
            trusted_unix: false,
        }
    }

    pub(crate) fn test_slurm_config() -> spur_core::config::SlurmConfig {
        serde_json::from_str(r#"{"cluster_name":"test"}"#).unwrap()
    }

    /// A config with `[auth] private_data` set to the given categories.
    pub(crate) fn test_slurm_config_private(categories: &[&str]) -> spur_core::config::SlurmConfig {
        let list = categories
            .iter()
            .map(|c| format!("\"{c}\""))
            .collect::<Vec<_>>()
            .join(",");
        serde_json::from_str(&format!(
            r#"{{"cluster_name":"test","auth":{{"plugin":"jwt","private_data":[{list}]}}}}"#
        ))
        .unwrap()
    }

    /// A `ControllerService` on a node that can never elect a leader: three
    /// unreachable peers mean no quorum, so `current_leader` stays `None`.
    pub(crate) async fn no_leader_service(
        cluster: Arc<crate::cluster::ClusterManager>,
        dir: &std::path::Path,
    ) -> ControllerService {
        let handle = crate::raft::start_raft(
            1,
            &[
                "[::1]:0".to_string(),
                "[::1]:0".to_string(),
                "[::1]:0".to_string(),
            ],
            dir,
            cluster.clone(),
        )
        .await
        .unwrap();
        assert!(!handle.is_leader());
        assert_eq!(handle.current_leader(), None);

        let raft = Arc::new(handle);
        ControllerService {
            cluster,
            raft: raft.clone(),
            leader_proxy: LeaderProxy::new(raft.clone()),
            rpc_stats: Arc::new(RpcStatsCollector::new()),
            sched_stats: Arc::new(SchedStatsCollector::new("sched/backfill")),
            control_plane_replicas: 1,
            jwt_key: String::new(),
            node_identity_key_configured: false,
            incomplete_stepd_recoveries: Arc::new(Mutex::new(HashMap::new())),
            auth_audience: String::new(),
            auth_epoch: 0,
        }
    }

    /// A `RestState` backed by the same leaderless service, for REST handler tests.
    pub(crate) async fn no_leader_rest_state(
        cluster: Arc<crate::cluster::ClusterManager>,
        dir: &std::path::Path,
    ) -> Arc<crate::rest::RestState> {
        let controller = no_leader_service(cluster, dir).await;
        Arc::new(crate::rest::RestState {
            cluster: controller.cluster.clone(),
            raft: controller.raft.clone(),
            controller,
        })
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn a_dropped_agent_connection_is_worth_re_attaching_to() {
        // tonic reports a dropped connection as Unknown, not Unavailable.
        assert!(is_agent_connection_loss(&Status::unknown(
            "transport error"
        )));
        assert!(is_agent_connection_loss(&Status::unavailable("no route")));
    }

    #[test]
    fn a_step_that_genuinely_failed_is_not_re_attached_to() {
        assert!(!is_agent_connection_loss(&Status::internal("step blew up")));
        assert!(!is_agent_connection_loss(&Status::permission_denied(
            "nope"
        )));
    }

    #[test]
    fn a_re_attach_outlasts_the_agents_adoption_window() {
        // An agent that has just restarted answers not-found for a step it is
        // about to own again, so the budget has to cover that window.
        assert!(
            STEP_REAWAIT_BACKOFF.saturating_mul(STEP_REAWAIT_ATTEMPTS)
                >= std::time::Duration::from_secs(30),
            "re-attach gives up before a restarting agent finishes adopting"
        );
    }

    #[test]
    fn an_unset_key_presents_no_credential_to_agents() {
        let config = spur_core::config::SlurmConfig::load_from_str("cluster_name = \"t\"\n")
            .expect("config with no auth key");

        assert_eq!(
            agent_signing_key(&config).expect("resolve"),
            "",
            "a keyless controller must present nothing; signing with the admission fallback \
             makes every keyless agent reject dispatch"
        );
    }

    #[test]
    fn an_unset_key_still_falls_back_for_admission() {
        let config = spur_core::config::SlurmConfig::load_from_str("cluster_name = \"t\"\n")
            .expect("config with no auth key");

        assert_eq!(
            resolve_startup_jwt_key(&config).expect("resolve"),
            "spur-default-key"
        );
    }

    #[test]
    fn a_configured_key_is_presented_to_agents() {
        let config = spur_core::config::SlurmConfig::load_from_str(
            "cluster_name = \"t\"\n[auth]\nplugin = \"none\"\njwt_key = \"a-real-key\"\n",
        )
        .expect("config with a key");

        assert_eq!(agent_signing_key(&config).expect("resolve"), "a-real-key");
    }

    #[tokio::test]
    async fn drain_deadline_returns_what_serve_returns_before_any_signal() {
        let result: Result<Drain, std::io::Error> = serve_with_drain_deadline(
            std::future::ready(Ok(())),
            std::future::pending(),
            std::time::Duration::from_secs(5),
        )
        .await;
        assert!(matches!(result, Ok(Drain::Completed)), "{result:?}");
    }

    #[tokio::test]
    async fn drain_deadline_propagates_a_serve_error() {
        let result = serve_with_drain_deadline(
            std::future::ready(Err(std::io::Error::other("address in use"))),
            std::future::pending(),
            std::time::Duration::from_secs(5),
        )
        .await;
        assert!(
            result.is_err(),
            "a serve failure such as a bind error must not read as a clean shutdown"
        );
    }

    // Paused time jumps straight to the next timer, so these prove a call is
    // still pending an hour on, and assert exact durations, without waiting.
    #[tokio::test(start_paused = true)]
    async fn drain_deadline_does_not_start_before_the_signal() {
        let raced = tokio::time::timeout(
            std::time::Duration::from_secs(3600),
            serve_with_drain_deadline(
                std::future::pending::<Result<(), std::io::Error>>(),
                std::future::pending(),
                std::time::Duration::from_secs(10),
            ),
        )
        .await;
        assert!(
            raced.is_err(),
            "the grace period must bound only the drain, not the server's lifetime"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn drain_deadline_of_zero_waits_indefinitely() {
        let raced = tokio::time::timeout(
            std::time::Duration::from_secs(3600),
            serve_with_drain_deadline(
                std::future::pending::<Result<(), std::io::Error>>(),
                std::future::ready(()),
                std::time::Duration::ZERO,
            ),
        )
        .await;
        assert!(
            raced.is_err(),
            "grace = 0 must wait indefinitely, not resolve early"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn drain_deadline_returns_once_the_drain_finishes_within_grace() {
        let drain = std::time::Duration::from_secs(2);
        let start = tokio::time::Instant::now();
        let result: Result<Drain, std::io::Error> = serve_with_drain_deadline(
            async {
                tokio::time::sleep(drain).await;
                Ok(())
            },
            std::future::ready(()),
            std::time::Duration::from_secs(10),
        )
        .await;
        assert!(matches!(result, Ok(Drain::Completed)), "{result:?}");
        assert_eq!(
            start.elapsed(),
            drain,
            "a drain that finishes inside the grace period must not wait it out"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn drain_deadline_forces_a_return_grace_after_the_signal() {
        let signal_after = std::time::Duration::from_secs(30);
        let grace = std::time::Duration::from_secs(10);
        let start = tokio::time::Instant::now();
        let result = serve_with_drain_deadline(
            std::future::pending::<Result<(), std::io::Error>>(),
            tokio::time::sleep(signal_after),
            grace,
        )
        .await;
        assert!(
            matches!(result, Ok(Drain::Abandoned)),
            "a forced shutdown must report the abandoned drain, not an error: {result:?}"
        );
        assert_eq!(
            start.elapsed(),
            signal_after + grace,
            "the grace period counts from the signal, not from startup"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_shutdown_future_tells_the_drain_deadline_once_it_fires() {
        let (shutdown, signalled) = fan_out_shutdown(std::future::ready(()));
        shutdown.await;
        tokio::time::timeout(std::time::Duration::from_secs(3600), signal_sent(signalled))
            .await
            .expect("the drain deadline must learn that the signal fired");
    }

    #[tokio::test(start_paused = true)]
    async fn the_drain_deadline_hears_nothing_before_the_signal() {
        let (shutdown, signalled) = fan_out_shutdown(std::future::pending());
        // Polls tonic's side as serve does, so a send ahead of the signal would show here.
        let raced = tokio::time::timeout(std::time::Duration::from_secs(3600), async {
            tokio::select! {
                () = shutdown => {}
                () = signal_sent(signalled) => {}
            }
        })
        .await;
        assert!(
            raced.is_err(),
            "the deadline must not start before tonic's shutdown future fires"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_sent_shutdown_signal_resolves() {
        let (tx, rx) = tokio::sync::oneshot::channel();
        tx.send(()).expect("receiver is alive");
        tokio::time::timeout(std::time::Duration::from_secs(3600), signal_sent(rx))
            .await
            .expect("a sent signal must resolve");
    }

    #[tokio::test(start_paused = true)]
    async fn a_dropped_shutdown_sender_is_not_a_signal() {
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        drop(tx);
        let raced =
            tokio::time::timeout(std::time::Duration::from_secs(3600), signal_sent(rx)).await;
        assert!(
            raced.is_err(),
            "a sender dropped without sending must not start the drain deadline"
        );
    }

    #[test]
    fn only_a_non_user_step_reports_for_the_whole_job() {
        use spur_core::step::{STEP_BATCH, STEP_EXTERN, STEP_INTERACTIVE};

        // A legacy agent sends no step and still speaks for the job.
        assert!(reports_whole_job(None));
        assert!(reports_whole_job(Some(STEP_BATCH)));
        assert!(reports_whole_job(Some(STEP_EXTERN)));
        // A terminal's custody placeholder runs no workload of its own — its
        // retirement must not end a job whose real allocation is still alive.
        assert!(!reports_whole_job(Some(STEP_INTERACTIVE)));
        assert!(!reports_whole_job(Some(0)));
        assert!(!reports_whole_job(Some(7)));
    }
    use super::test_support::*;
    use super::*;
    use chrono::Duration;
    use spur_core::job::{JobState, NodeCompleteError};
    use spur_core::reservation::ReservationFlags;
    use std::collections::BTreeMap;
    use tonic::Code;

    fn job_state(cluster: &crate::cluster::ClusterManager, job_id: u32) -> Option<JobState> {
        cluster.get_job(job_id).map(|j| j.state)
    }

    #[test]
    fn resource_set_proto_round_trip_preserves_stable_id_generation_topology_and_affinity() {
        use spur_core::device::Device;
        use spur_core::resource::ResourceSet;
        let rs = ResourceSet {
            fabric_binding_version: 0,
            block_file_revision: None,
            cpus: 8,
            memory_mb: 1024,
            devices: vec![Device {
                gres_name: "gpu".into(),
                device_type: "mi300x".into(),
                stable_id: 129,
                index: 1,
                topology: Some(spur_core::resource::DeviceTopology {
                    pci_bdf: Some("0001:04:00.0".into()),
                    fabric: Some(spur_core::device_topology::FabricObservation {
                        source: "amd-ualink".into(),
                        status: spur_core::device_topology::ObservationStatus::Consistent,
                        fabric_domain_id: Some("15".into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                numa_node: Some(1),
                affinity_cpus: vec![64, 65, 192, 193],
            }],
            generic: Default::default(),
            generation: 42,
            topology: None,
        };
        let back = proto_to_resource_set(resource_to_proto(&rs));
        assert_eq!(back.generation, 42);
        assert_eq!(back.devices[0].stable_id, 129);
        assert_eq!(back.devices[0].index, 1);
        assert_eq!(back, rs);
    }

    #[test]
    fn resolve_registration_comm_addr_normalizes_explicit_ip() {
        assert_eq!(
            resolve_registration_comm_addr("10.0.0.2", "", false).unwrap(),
            "10.0.0.2"
        );
    }

    #[test]
    fn resolve_registration_comm_addr_falls_back_to_peer_ip() {
        assert_eq!(
            resolve_registration_comm_addr("", "10.0.0.9", false).unwrap(),
            "10.0.0.9"
        );
    }

    #[test]
    fn resolve_registration_comm_addr_prefers_peer_over_loopback_advertised() {
        assert_eq!(
            resolve_registration_comm_addr("127.0.0.1", "10.245.159.30", false).unwrap(),
            "10.245.159.30"
        );
    }

    #[test]
    fn resolve_registration_comm_addr_rejects_loopback_when_configured() {
        assert!(resolve_registration_comm_addr("127.0.0.1", "", true).is_err());
    }

    #[test]
    fn resolve_registration_comm_addr_prefers_peer_when_rejecting_loopback() {
        assert_eq!(
            resolve_registration_comm_addr("127.0.0.1", "10.245.159.30", true).unwrap(),
            "10.245.159.30"
        );
    }

    #[test]
    fn node_comm_http_url_brackets_ipv6() {
        let mut node =
            spur_core::node::Node::new("n1".into(), spur_core::resource::ResourceSet::default());
        node.address = Some("2001:db8::1".into());
        node.port = 6818;
        assert_eq!(
            node_comm_http_url(&node, "n1").unwrap(),
            "http://[2001:db8::1]:6818"
        );
    }

    #[test]
    fn resolve_user_namespace_sa_fails_closed_on_cold_cache() {
        // A not-yet-loaded cache resolves fail-open, so the scoped-kubeconfig path
        // must reject rather than mint an unscoped (cluster-wide) token.
        let cache = crate::association_cache::AssociationCache::new();
        let err = resolve_user_namespace_sa(&cache, "alice").unwrap_err();
        assert_eq!(err.code(), Code::Unavailable);
    }

    #[test]
    fn resolve_user_namespace_sa_rejects_unassociated_user() {
        let cache = crate::association_cache::AssociationCache::new();
        cache.set_loaded_without_associations();
        let err = resolve_user_namespace_sa(&cache, "alice").unwrap_err();
        assert_eq!(err.code(), Code::NotFound);
    }

    #[test]
    fn resolve_user_namespace_sa_derives_namespace_and_sa() {
        let cache = crate::association_cache::AssociationCache::new();
        cache.insert_default_account("alice", "physics");
        let (namespace, sa) = resolve_user_namespace_sa(&cache, "alice").unwrap();
        assert_eq!(namespace, "spur-acct-physics");
        assert_eq!(sa, "spur-user-alice");
    }

    #[test]
    fn forwarded_metadata_carries_the_callers_credential_to_the_leader() {
        // The leader authorizes the request, so a forwarded hop must arrive as the ORIGINAL caller.
        // Building fresh metadata (the old behaviour) dropped the credential, which would make every
        // forwarded call anonymous the moment HA + `auth.mode = required` were both on.
        let mut orig = tonic::metadata::MetadataMap::new();
        orig.insert("authorization", "Bearer tok123".parse().unwrap());

        let fwd = ControllerService::forwarded_metadata_preserving(&orig);
        assert_eq!(
            fwd.get("authorization").map(|v| v.to_str().unwrap()),
            Some("Bearer tok123"),
            "the caller's credential must survive forwarding"
        );
        assert!(
            fwd.get(FORWARDED_HEADER).is_some(),
            "the loop-breaker header is still set"
        );
    }

    #[test]
    fn forwarding_an_unauthenticated_request_adds_no_credential() {
        let fwd =
            ControllerService::forwarded_metadata_preserving(&tonic::metadata::MetadataMap::new());
        assert!(fwd.get("authorization").is_none());
        assert!(fwd.get(FORWARDED_HEADER).is_some());
    }

    #[test]
    fn is_k0s_admin_rejects_empty_caller_but_still_allows_root() {
        let cache = crate::association_cache::AssociationCache::new();
        // An omitted caller must NOT be admin: the field is client-supplied, so treating "unset" as
        // admin made the check bypassable by simply leaving it out.
        assert!(!is_k0s_admin(&cache, ""));
        // `root` is still accepted so accounting-less clusters can manage k0s at all.
        assert!(is_k0s_admin(&cache, "root"));
    }

    #[test]
    fn is_k0s_admin_named_user_denied_when_accounting_off() {
        // Cold cache = accounting disabled/not loaded: only root/internal are admin.
        let cache = crate::association_cache::AssociationCache::new();
        assert!(!is_k0s_admin(&cache, "alice"));
    }

    #[test]
    fn clamp_priority_caps_a_non_admin_above_the_ceiling() {
        let mut p = Some(u32::MAX);
        let warning = ControllerService::clamp_priority(&mut p, false, 1000);
        assert_eq!(p, Some(1000), "over-ceiling request is clamped down");
        assert!(warning.is_some(), "a clamp returns a warning");
    }

    #[test]
    fn clamp_priority_leaves_a_non_admin_at_or_below_the_ceiling() {
        for req in [None, Some(0), Some(500), Some(1000)] {
            let mut p = req;
            let warning = ControllerService::clamp_priority(&mut p, false, 1000);
            assert_eq!(p, req, "request within the ceiling is untouched");
            assert!(warning.is_none(), "no warning when nothing is clamped");
        }
    }

    #[test]
    fn clamp_priority_never_touches_a_privileged_caller() {
        // Privileged = admin or unauthenticated (auth not enforced); see caller_is_privileged.
        let mut p = Some(u32::MAX);
        let warning = ControllerService::clamp_priority(&mut p, true, 1000);
        assert_eq!(
            p,
            Some(u32::MAX),
            "a privileged caller may set any priority"
        );
        assert!(warning.is_none());
    }

    fn get_job_req(job_id: u32, id: Option<spur_core::auth::Identity>) -> Request<GetJobRequest> {
        let mut req = Request::new(GetJobRequest { job_id });
        if let Some(id) = id {
            req.extensions_mut().insert(id);
        }
        req
    }

    /// Wrap a request body with a verified admin identity, as the auth layer would for an admin
    /// token. Used to exercise the admin-gated control-plane mutation handlers.
    fn admin_request<T>(inner: T) -> Request<T> {
        let mut req = Request::new(inner);
        req.extensions_mut().insert(viewer("root", true));
        req
    }

    fn owned_job(user: &str, work_dir: &str) -> spur_core::job::JobSpec {
        spur_core::job::JobSpec {
            name: "j".into(),
            user: user.to_string(),
            work_dir: work_dir.to_string(),
            num_nodes: 1,
            num_tasks: 1,
            cpus_per_task: 1,
            ..Default::default()
        }
    }

    #[test]
    fn resolve_step_container_prefers_the_steps_own_image() {
        let mut job = owned_job("u", "/w");
        job.container_image = Some("parent.sqsh".into());
        let step = ContainerSpec {
            image: "step.sqsh".into(),
            ..Default::default()
        };
        let eff = resolve_step_container(Some(step), &job).expect("effective container");
        assert_eq!(eff.image, "step.sqsh");
    }

    #[test]
    fn resolve_step_container_inherits_parent_when_step_omits_image() {
        // A bare `srun --pty` inside a containerized salloc/sbatch: the step has
        // no image of its own and must inherit the allocation's.
        let mut job = owned_job("u", "/w");
        job.container_image = Some("parent.sqsh".into());
        assert_eq!(
            resolve_step_container(Some(ContainerSpec::default()), &job)
                .expect("inherit on empty image")
                .image,
            "parent.sqsh"
        );
        assert_eq!(
            resolve_step_container(None, &job)
                .expect("inherit on no container")
                .image,
            "parent.sqsh"
        );
    }

    #[test]
    fn resolve_step_container_merges_parent_env_under_step_env() {
        let mut job = owned_job("u", "/w");
        job.container_image = Some("parent.sqsh".into());
        job.container_env = std::collections::HashMap::from([
            ("A".to_string(), "parent".to_string()),
            ("B".to_string(), "parent".to_string()),
        ]);
        let step = ContainerSpec {
            image: "step.sqsh".into(),
            env: std::collections::HashMap::from([("B".to_string(), "step".to_string())]),
            ..Default::default()
        };
        let eff = resolve_step_container(Some(step), &job).expect("effective container");
        assert_eq!(eff.env.get("A").map(String::as_str), Some("parent"));
        assert_eq!(eff.env.get("B").map(String::as_str), Some("step"));
    }

    #[test]
    fn resolve_step_container_carries_the_jobs_auth_socket_grant() {
        let mut job = owned_job("u", "/w");
        job.container_image = Some("parent.sqsh".into());
        job.container_auth_socket = true;
        assert!(
            resolve_step_container(None, &job)
                .expect("inherit")
                .auth_socket
        );
        let step = ContainerSpec {
            image: "step.sqsh".into(),
            ..Default::default()
        };
        assert!(
            resolve_step_container(Some(step), &job)
                .expect("override")
                .auth_socket,
            "a step image inherits the socket the job was granted"
        );
        job.container_auth_socket = false;
        assert!(
            !resolve_step_container(None, &job)
                .expect("inherit")
                .auth_socket
        );
    }

    #[test]
    fn a_step_image_inherits_the_auth_socket_grant_of_an_allocation_without_an_image() {
        let mut job = owned_job("u", "/w");
        job.container_auth_socket = true;
        let step = ContainerSpec {
            image: "step.sqsh".into(),
            ..Default::default()
        };
        assert!(
            resolve_step_container(Some(step.clone()), &job)
                .expect("override")
                .auth_socket
        );
        job.container_auth_socket = false;
        assert!(
            !resolve_step_container(Some(step), &job)
                .expect("override")
                .auth_socket
        );
    }

    #[test]
    fn resolve_step_container_is_none_without_any_image() {
        let job = owned_job("u", "/w");
        assert!(resolve_step_container(None, &job).is_none());
        assert!(resolve_step_container(Some(ContainerSpec::default()), &job).is_none());
    }

    fn jobs_private_config() -> spur_core::config::SlurmConfig {
        let mut config = step_test_config();
        config
            .auth
            .private_data
            .insert(spur_core::config::PrivateData::Jobs);
        config
    }

    fn reservations_private_config() -> spur_core::config::SlurmConfig {
        let mut config = step_test_config();
        config
            .auth
            .private_data
            .insert(spur_core::config::PrivateData::Reservations);
        config
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn get_job_hides_other_tenants_under_private_jobs() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service_with(&dir, jobs_private_config()).await;
        let job_id = svc
            .cluster
            .submit_job(owned_job("bob", "/home/bob"))
            .unwrap()
            .job_id;

        // Owner, admin, and unauthenticated callers all get the full record.
        for id in [
            Some(viewer("bob", false)),
            Some(viewer("carol", true)),
            None,
        ] {
            let info = svc
                .get_job(get_job_req(job_id, id))
                .await
                .unwrap()
                .into_inner();
            assert_eq!(info.work_dir, "/home/bob");
        }

        // An identified User cannot fetch another tenant's job (same pin as get_jobs).
        let err = svc
            .get_job(get_job_req(job_id, Some(viewer("alice", false))))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::NotFound);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn get_job_shows_other_tenants_by_default() {
        // With `private_data` unset, any authenticated user sees any job.
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        let job_id = svc
            .cluster
            .submit_job(owned_job("bob", "/home/bob"))
            .unwrap()
            .job_id;

        let info = svc
            .get_job(get_job_req(job_id, Some(viewer("alice", false))))
            .await
            .expect("alice may read bob's job when jobs are not private")
            .into_inner();
        assert_eq!(info.work_dir, "/home/bob");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn get_job_steps_returns_not_found_for_an_unknown_job() {
        // Regression guard: a job absent from the display cache must be NOT_FOUND, not a response
        // whose owner is mis-derived as "" (which treated the true owner as unprivileged).
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        let err = svc
            .get_job_steps(Request::new(GetJobStepsRequest { job_id: 999_999 }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::NotFound);
    }

    #[test]
    fn is_k0s_admin_honors_accounting_admin_level() {
        let cache = crate::association_cache::AssociationCache::new();
        cache.insert_admin_level("carol", "Admin");
        cache.insert_admin_level("dave", "Operator");
        assert!(is_k0s_admin(&cache, "carol"));
        // Operator is not full admin; a plain member isn't either.
        assert!(!is_k0s_admin(&cache, "dave"));
        assert!(!is_k0s_admin(&cache, "erin"));
    }

    #[test]
    fn k0s_admin_honors_resolved_role_and_blocks_spoofed_root() {
        let cache = crate::association_cache::AssociationCache::new();
        assert!(k0s_admin_allowed(true, true, &cache, "erin"));
        assert!(!k0s_admin_allowed(false, true, &cache, "root"));
        assert!(k0s_admin_allowed(false, false, &cache, "root"));
        cache.insert_admin_level("carol", "Admin");
        assert!(k0s_admin_allowed(false, false, &cache, "carol"));
        assert!(!k0s_admin_allowed(false, true, &cache, "carol"));
    }

    #[test]
    fn read_forwards_only_when_follower_and_not_already_forwarded() {
        // Leader serves reads locally; never forwards.
        assert!(!read_forwarding_policy(true, false));
        assert!(!read_forwarding_policy(true, true));
        // Follower forwards a fresh read to the leader.
        assert!(read_forwarding_policy(false, false));
        // An already-forwarded read is served locally to avoid forward loops.
        assert!(!read_forwarding_policy(false, true));
    }

    /// A non-leader that can't reach a leader must still answer reads
    /// from local applied state, not fail with "no leader elected yet".
    #[tokio::test]
    async fn get_jobs_serves_locally_when_no_leader_elected() {
        use crate::raft::StateMachineApply;
        use spur_core::job::JobSpec;
        use spur_core::wal::WalOperation;

        let dir = tempfile::TempDir::new().unwrap();
        let cluster =
            Arc::new(crate::cluster::ClusterManager::new(test_slurm_config(), dir.path()).unwrap());

        // Mirrors a follower applying a committed entry, without a leader.
        let spec = JobSpec {
            name: "job-a".into(),
            user: "alice".into(),
            num_nodes: 1,
            num_tasks: 1,
            cpus_per_task: 1,
            work_dir: "/tmp".into(),
            ..Default::default()
        };
        <crate::cluster::ClusterManager as StateMachineApply>::apply_operation(
            cluster.as_ref(),
            &WalOperation::JobSubmit {
                job_id: 1,
                spec: Box::new(spec),
            },
        );

        let service = no_leader_service(cluster, dir.path()).await;

        let resp = service
            .get_jobs(Request::new(GetJobsRequest::default()))
            .await;
        let jobs = resp
            .expect("get_jobs must serve local state, not fail with 'no leader elected yet'")
            .into_inner()
            .jobs;
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].job_id, 1);
    }

    #[tokio::test]
    async fn get_jobs_refuses_authority_for_stale_terminal_and_absent_replica_state() {
        use crate::raft::StateMachineApply;
        use spur_core::job::JobState;
        use spur_core::wal::WalOperation;

        let dir = tempfile::tempdir().expect("replica state directory");
        let cluster = Arc::new(
            crate::cluster::ClusterManager::new(test_slurm_config(), dir.path())
                .expect("replica cluster"),
        );
        for operation in [
            WalOperation::JobSubmit {
                job_id: 1,
                spec: Box::new(owned_job("alice", "/tmp")),
            },
            WalOperation::job_complete(1, 0, JobState::Cancelled),
        ] {
            cluster.apply_operation(&operation);
        }
        let service = no_leader_service(cluster, dir.path()).await;
        for already_forwarded in [false, true] {
            for job_id in [1, 2] {
                let request = |require_authoritative| {
                    let mut request = Request::new(GetJobsRequest {
                        job_ids: vec![job_id],
                        require_authoritative,
                        ..Default::default()
                    });
                    if already_forwarded {
                        request
                            .metadata_mut()
                            .insert(FORWARDED_HEADER, "true".parse().expect("forward marker"));
                    }
                    request
                };
                let stale = service
                    .get_jobs(request(false))
                    .await
                    .expect("ordinary reads retain local availability")
                    .into_inner();
                assert!(!stale.authoritative);
                assert!(stale.unrestricted_visibility);
                if job_id == 1 {
                    assert_eq!(stale.jobs.len(), 1);
                    assert_eq!(stale.jobs[0].state, JobState::Cancelled.to_proto_i32());
                } else {
                    assert!(stale.jobs.is_empty());
                }
                let status = service
                    .get_jobs(request(true))
                    .await
                    .expect_err("strict reads cannot use stale terminality or absence");
                assert_eq!(status.code(), Code::Unavailable);
            }
        }
        service.raft.raft.shutdown().await.expect("stop replica");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn get_jobs_authority_is_independent_of_caller_visibility() {
        let dir = tempfile::tempdir().expect("leader state directory");
        let service = test_service_with(&dir, jobs_private_config()).await;
        let job_id = service
            .cluster
            .submit_job(owned_job("alice", "/tmp"))
            .expect("submit through Raft")
            .job_id;
        service
            .raft
            .raft
            .client_write(spur_core::wal::WalOperation::job_complete(
                job_id,
                0,
                spur_core::job::JobState::Cancelled,
            ))
            .await
            .expect("commit terminal state");
        for (identity, user, visible, unrestricted) in [
            (viewer("alice", false), "", true, false),
            (viewer("bob", false), "", false, false),
            (viewer("bob", false), "alice", false, false),
            (viewer("carol", true), "", true, true),
        ] {
            let mut request = Request::new(GetJobsRequest {
                job_ids: vec![job_id, job_id + 1],
                user: user.into(),
                require_authoritative: true,
                ..Default::default()
            });
            request.extensions_mut().insert(identity);
            let response = service
                .get_jobs(request)
                .await
                .expect("fresh leader read")
                .into_inner();
            assert!(response.authoritative);
            assert_eq!(response.next_job_id, job_id + 1);
            assert_eq!(response.unrestricted_visibility, unrestricted);
            assert_eq!(response.jobs.len(), usize::from(visible));
            if visible {
                assert_eq!(response.jobs[0].job_id, job_id);
                assert_eq!(
                    response.jobs[0].state,
                    spur_proto::proto::JobState::JobCancelled as i32
                );
            }
        }
        let response = service
            .get_jobs(Request::new(GetJobsRequest::default()))
            .await
            .expect("ordinary leader read")
            .into_inner();
        assert!(!response.authoritative);
        assert_eq!(response.next_job_id, 0);
        service.raft.raft.shutdown().await.expect("stop leader");
        let status = service
            .get_jobs(Request::new(GetJobsRequest {
                require_authoritative: true,
                ..Default::default()
            }))
            .await
            .expect_err("stopped leader cannot confirm freshness");
        assert_eq!(status.code(), Code::Unavailable);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn get_jobs_authority_waits_for_committed_terminal_and_absent_state_to_catch_up() {
        use crate::raft::{ClientResponse, StateMachineApply};
        use spur_core::job::JobState;
        use spur_core::wal::WalOperation;
        use std::future::Future;
        use std::task::Poll;

        struct GatedCluster {
            cluster: Arc<crate::cluster::ClusterManager>,
            gate: Arc<crate::raft::test_support::ApplyGate>,
        }

        impl StateMachineApply for GatedCluster {
            fn apply_operation(&self, operation: &WalOperation) -> ClientResponse {
                self.gate.wait_open();
                self.cluster.apply_operation(operation)
            }

            fn snapshot_state(&self) -> anyhow::Result<Vec<u8>> {
                self.cluster.snapshot_state()
            }

            fn restore_from_snapshot(&self, data: &[u8]) -> anyhow::Result<()> {
                self.cluster.restore_from_snapshot(data)
            }
        }

        for stale_terminal in [false, true] {
            let dir = tempfile::tempdir().expect("gated controller state directory");
            let cluster = Arc::new(
                crate::cluster::ClusterManager::new(step_test_config(), dir.path())
                    .expect("gated cluster"),
            );
            let gate = Arc::new(crate::raft::test_support::ApplyGate::default());
            let applier = Arc::new(GatedCluster {
                cluster: cluster.clone(),
                gate: gate.clone(),
            });
            let service = test_service_with_applier(&dir, cluster, applier).await;
            let submission = || WalOperation::JobSubmit {
                job_id: 1,
                spec: Box::new(owned_job("alice", "/tmp")),
            };
            if stale_terminal {
                for operation in [
                    submission(),
                    WalOperation::job_complete(1, 0, JobState::Cancelled),
                ] {
                    service
                        .raft
                        .raft
                        .client_write(operation)
                        .await
                        .expect("commit terminal fixture");
                }
            }
            let operation = if stale_terminal {
                WalOperation::JobUserRequeue {
                    job_id: 1,
                    hold: false,
                    begin_time: None,
                    by: None,
                    at: None,
                }
            } else {
                submission()
            };
            let closed = gate.close();
            let raft = service.raft.raft.clone();
            let write = tokio::spawn(async move { raft.client_write(operation).await });
            gate.apply_held().await;
            assert!(service.raft.is_leader());
            let stale = service
                .get_jobs(Request::new(GetJobsRequest {
                    job_ids: vec![1],
                    ..Default::default()
                }))
                .await
                .expect("ordinary read while apply is held")
                .into_inner();
            assert!(!stale.authoritative);
            assert_eq!(stale.jobs.len(), usize::from(stale_terminal));
            if stale_terminal {
                assert_eq!(stale.jobs[0].state, JobState::Cancelled.to_proto_i32());
            }
            let mut strict = std::pin::pin!(service.get_jobs(Request::new(GetJobsRequest {
                job_ids: vec![1],
                require_authoritative: true,
                ..Default::default()
            })));
            std::future::poll_fn(|context| {
                assert!(matches!(strict.as_mut().poll(context), Poll::Pending));
                Poll::Ready(())
            })
            .await;
            drop(closed);
            write
                .await
                .expect("held write task")
                .expect("apply committed update");
            let fresh = strict.await.expect("caught-up strict read").into_inner();
            assert!(fresh.authoritative);
            assert_eq!(fresh.jobs.len(), 1);
            assert_eq!(fresh.jobs[0].state, JobState::Pending.to_proto_i32());
            service
                .raft
                .raft
                .shutdown()
                .await
                .expect("stop gated leader");
        }
    }

    /// `scontrol show job` and `squeue` both read through `get_jobs`. Under
    /// `private_data = ["jobs"]`, spoofing the wire `user` field, and naming the
    /// job id outright, must both come back empty.
    #[tokio::test]
    async fn get_jobs_never_returns_another_users_job_under_private_jobs() {
        use crate::raft::StateMachineApply;
        use spur_core::job::JobSpec;
        use spur_core::wal::WalOperation;

        let dir = tempfile::TempDir::new().unwrap();
        let cluster = Arc::new(
            crate::cluster::ClusterManager::new(test_slurm_config_private(&["jobs"]), dir.path())
                .unwrap(),
        );
        <crate::cluster::ClusterManager as StateMachineApply>::apply_operation(
            cluster.as_ref(),
            &WalOperation::JobSubmit {
                job_id: 1,
                spec: Box::new(JobSpec {
                    name: "alice-job".into(),
                    user: "alice".into(),
                    num_nodes: 1,
                    num_tasks: 1,
                    cpus_per_task: 1,
                    work_dir: "/tmp".into(),
                    submit_line: Some("sbatch --nodelist=secret-node run.sh".into()),
                    ..Default::default()
                }),
            },
        );
        let service = no_leader_service(cluster, dir.path()).await;

        for (label, req_fields) in [
            (
                "a spoofed --user",
                GetJobsRequest {
                    user: "alice".into(),
                    ..Default::default()
                },
            ),
            (
                "an explicit job id",
                GetJobsRequest {
                    job_ids: vec![1],
                    ..Default::default()
                },
            ),
        ] {
            let mut req = Request::new(req_fields);
            req.extensions_mut().insert(viewer("bob", false));
            let response = service.get_jobs(req).await.unwrap().into_inner();
            assert!(!response.unrestricted_visibility);
            let jobs = response.jobs;
            assert!(
                jobs.is_empty(),
                "{label} let bob read alice's job: {jobs:?}"
            );
        }

        for (label, user) in [("a bare query", ""), ("-u alice", "alice")] {
            let mut req = Request::new(GetJobsRequest {
                user: user.into(),
                ..Default::default()
            });
            req.extensions_mut().insert(viewer("carol", true));
            let response = service.get_jobs(req).await.unwrap().into_inner();
            assert!(response.unrestricted_visibility);
            let jobs = response.jobs;
            assert_eq!(
                jobs.iter().map(|j| j.job_id).collect::<Vec<_>>(),
                vec![1],
                "an administrator is exempt from private jobs ({label})"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn assoc_mgr_pins_users_but_not_admins_under_private_usage() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut config = step_test_config();
        config
            .auth
            .private_data
            .insert(spur_core::config::PrivateData::Usage);
        let service = test_service_with(&dir, config).await;
        let mut spec = owned_job("alice", "/tmp");
        spec.qos = Some("alice-qos".into());
        <crate::cluster::ClusterManager as crate::raft::StateMachineApply>::apply_operation(
            service.cluster.as_ref(),
            &spur_core::wal::WalOperation::JobSubmit {
                job_id: 1,
                spec: Box::new(spec),
            },
        );

        let qos_seen = |viewer_id: spur_core::auth::Identity, users: &str| {
            let mut req = Request::new(GetAssocMgrInfoRequest { user: users.into() });
            req.extensions_mut().insert(viewer_id);
            let service = &service;
            async move {
                service
                    .get_assoc_mgr_info(req)
                    .await
                    .unwrap()
                    .into_inner()
                    .qos_records
                    .into_iter()
                    .map(|r| r.scope)
                    .collect::<Vec<_>>()
            }
        };

        assert!(qos_seen(viewer("bob", false), "").await.is_empty());
        assert!(
            qos_seen(viewer("bob", false), "alice").await.is_empty(),
            "users=alice from bob stays pinned to bob"
        );
        assert_eq!(qos_seen(viewer("carol", true), "").await, ["alice-qos"]);
        assert_eq!(
            qos_seen(viewer("carol", true), "alice").await,
            ["alice-qos"]
        );
    }

    /// With `private_data` unset (the default, matching a stock slurm.conf),
    /// every authenticated user sees every job. A bare query returns all jobs,
    /// and `-u alice` from bob returns alice's job.
    #[tokio::test]
    async fn get_jobs_shows_all_users_by_default() {
        use crate::raft::StateMachineApply;
        use spur_core::job::JobSpec;
        use spur_core::wal::WalOperation;

        let dir = tempfile::TempDir::new().unwrap();
        let cluster =
            Arc::new(crate::cluster::ClusterManager::new(test_slurm_config(), dir.path()).unwrap());
        <crate::cluster::ClusterManager as StateMachineApply>::apply_operation(
            cluster.as_ref(),
            &WalOperation::JobSubmit {
                job_id: 1,
                spec: Box::new(JobSpec {
                    name: "alice-job".into(),
                    user: "alice".into(),
                    num_nodes: 1,
                    num_tasks: 1,
                    cpus_per_task: 1,
                    work_dir: "/tmp".into(),
                    ..Default::default()
                }),
            },
        );
        let service = no_leader_service(cluster, dir.path()).await;

        let mut bare = Request::new(GetJobsRequest::default());
        bare.extensions_mut().insert(viewer("bob", false));
        let response = service.get_jobs(bare).await.unwrap().into_inner();
        assert!(response.unrestricted_visibility);
        let jobs = response.jobs;
        assert_eq!(jobs.len(), 1, "a bare query lists every user's jobs");
        assert_eq!(jobs[0].user, "alice");

        let mut by_user = Request::new(GetJobsRequest {
            user: "alice".into(),
            ..Default::default()
        });
        by_user.extensions_mut().insert(viewer("bob", false));
        let response = service.get_jobs(by_user).await.unwrap().into_inner();
        assert!(response.unrestricted_visibility);
        let jobs = response.jobs;
        assert_eq!(jobs.len(), 1, "bob may filter to alice's jobs");
        assert_eq!(jobs[0].user, "alice");
    }

    #[tokio::test]
    async fn get_jobs_unrestricted_visibility_does_not_override_request_filters() {
        let dir = tempfile::TempDir::new().unwrap();
        let cluster =
            Arc::new(crate::cluster::ClusterManager::new(test_slurm_config(), dir.path()).unwrap());
        let service = no_leader_service(cluster, dir.path()).await;
        <crate::cluster::ClusterManager as crate::raft::StateMachineApply>::apply_operation(
            service.cluster.as_ref(),
            &spur_core::wal::WalOperation::JobSubmit {
                job_id: 1,
                spec: Box::new(owned_job("alice", "/tmp")),
            },
        );
        let mut request = Request::new(GetJobsRequest {
            job_ids: vec![1],
            user: "alice".into(),
            states: vec![spur_proto::proto::JobState::JobCompleted as i32],
            ..Default::default()
        });
        request.extensions_mut().insert(viewer("bob", false));
        let response = service.get_jobs(request).await.unwrap().into_inner();
        assert!(response.unrestricted_visibility);
        assert!(response.jobs.is_empty());
        let response = service
            .get_jobs(Request::new(GetJobsRequest {
                job_ids: vec![1],
                user: "alice".into(),
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(response.unrestricted_visibility);
        assert_eq!(response.jobs.len(), 1);
    }

    /// The write side of the contract: with no leader, writes must fail rather
    /// than fall back to local state — guards against a refactor extending the
    /// read fallback to writes.
    #[tokio::test]
    async fn submit_job_fails_when_no_leader_elected() {
        let dir = tempfile::TempDir::new().unwrap();
        let cluster =
            Arc::new(crate::cluster::ClusterManager::new(test_slurm_config(), dir.path()).unwrap());
        let service = no_leader_service(cluster, dir.path()).await;

        let status = service
            .submit_job(Request::new(SubmitJobRequest::default()))
            .await
            .expect_err("submit_job must not serve locally when there is no leader");
        assert_eq!(status.code(), Code::Unavailable);
        assert_eq!(status.message(), "not the Raft leader");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn submit_job_rejects_empty_batch_before_admission() {
        let dir = tempfile::TempDir::new().unwrap();
        let service = test_service(&dir).await;
        let spec = spur_proto::proto::JobSpec {
            name: "empty-batch".into(),
            user: "testuser".into(),
            num_nodes: 1,
            num_tasks: 1,
            ..Default::default()
        };

        let status = service
            .submit_job(Request::new(SubmitJobRequest { spec: Some(spec) }))
            .await
            .expect_err("empty batch must not be admitted");
        assert_eq!(status.code(), Code::InvalidArgument);
        assert_eq!(status.message(), "job script or argv is required");
        assert!(service.cluster.get_job(1).is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn submit_job_accepts_allocation_only_srun() {
        let dir = tempfile::TempDir::new().unwrap();
        let service = test_service(&dir).await;
        let spec = spur_proto::proto::JobSpec {
            name: "allocation-only-srun".into(),
            user: "testuser".into(),
            num_nodes: 1,
            num_tasks: 1,
            srun_job: true,
            ..Default::default()
        };

        let response = service
            .submit_job(Request::new(SubmitJobRequest { spec: Some(spec) }))
            .await
            .expect("allocation-only srun must be admitted")
            .into_inner();
        let job = service
            .cluster
            .get_job(response.job_id)
            .expect("submitted job must be stored");
        assert!(job.spec.srun_job);
        assert!(job.spec.script.is_none());
        assert!(job.spec.argv.is_empty());
    }

    fn identity_request(user: &str, spec: spur_proto::proto::JobSpec) -> Request<SubmitJobRequest> {
        let mut request = Request::new(SubmitJobRequest { spec: Some(spec) });
        request.extensions_mut().insert(spur_core::auth::Identity {
            user: user.into(),
            uid: 1001,
            gid: 1001,
            is_admin: false,
            trusted_unix: true,
        });
        request
    }

    fn k8s_submit_spec(name: &str) -> spur_proto::proto::JobSpec {
        spur_proto::proto::JobSpec {
            name: name.into(),
            num_nodes: 1,
            num_tasks: 1,
            exclusive: true,
            argv: vec!["true".into()],
            k8s: Some(spur_proto::proto::K8sClusterSpec {
                name: name.into(),
                control_plane: 1,
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn launch_flags_spec(
        interactive: bool,
        srun_job: bool,
        pty: bool,
    ) -> spur_proto::proto::JobSpec {
        spur_proto::proto::JobSpec {
            name: "launch-flags".into(),
            user: "testuser".into(),
            num_nodes: 1,
            num_tasks: 1,
            script: "#!/bin/bash\nsleep infinity\n".into(),
            interactive,
            srun_job,
            pty,
            ..Default::default()
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn submit_k8s_job_denied_for_plain_user() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        let status = svc
            .submit_job(identity_request("alice", k8s_submit_spec("dev")))
            .await
            .expect_err("a plain user may not submit a cluster job");
        assert_eq!(status.code(), Code::PermissionDenied);
        assert_eq!(
            status.message(),
            "Kubernetes cluster jobs require a verified Operator or Administrator identity \
             (or [auth] mode = \"disabled\")"
        );
        assert_eq!(svc.cluster.live_k8s_cluster_job("dev"), None);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn submit_k8s_job_allowed_for_operator() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service_with(&dir, k0s_test_config()).await;
        register_plain_node(&svc, "n1", 6818).await;
        svc.cluster
            .association_cache()
            .insert_admin_level("olga", "Operator");
        let id = svc
            .submit_job(identity_request("olga", k8s_submit_spec("dev")))
            .await
            .expect("an Operator may submit a cluster job")
            .into_inner()
            .job_id;
        assert_eq!(svc.cluster.live_k8s_cluster_job("dev"), Some(id));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn submit_k8s_job_allowed_for_cluster_admins_identity() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut config = k0s_test_config();
        config.auth.cluster_admins = vec!["erin".into()];
        let svc = test_service_with(&dir, config).await;
        register_plain_node(&svc, "n1", 6818).await;
        let id = svc
            .submit_job(identity_request("erin", k8s_submit_spec("dev")))
            .await
            .expect("a cluster_admins identity may submit a cluster job")
            .into_inner()
            .job_id;
        assert_eq!(svc.cluster.live_k8s_cluster_job("dev"), Some(id));
    }

    fn stored_grant_flag(svc: &ControllerService, id: u32) -> bool {
        svc.cluster
            .get_job(id)
            .and_then(|job| job.spec.k8s)
            .map(|k8s| k8s.submit_grant_unverifiable)
            .expect("a stored cluster job")
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cluster_job_starts_for_an_owner_admitted_by_credential() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service_with(&dir, k0s_test_config()).await;
        register_plain_node(&svc, "n1", 6818).await;
        let mut request = identity_request("carol", k8s_submit_spec("dev"));
        request.extensions_mut().insert(spur_core::auth::Identity {
            user: "carol".into(),
            uid: 1001,
            gid: 1001,
            is_admin: true,
            trusted_unix: true,
        });
        let id = svc
            .submit_job(request)
            .await
            .expect("a credential admin may submit a cluster job")
            .into_inner()
            .job_id;
        assert!(
            stored_grant_flag(&svc, id),
            "only the credential granted it"
        );

        let mut spec = svc.cluster.get_job(id).unwrap().spec;
        async fn start(
            cluster: &crate::cluster::ClusterManager,
            spec: &spur_core::job::JobSpec,
        ) -> Option<crate::k8s_submit::K8sStartRefusal> {
            crate::scheduler_loop::cluster_job_start_refusal(cluster, spec, &[], |_| Ok(Vec::new()))
                .await
        }
        assert_eq!(start(&svc.cluster, &spec).await, None);

        if let Some(k8s) = spec.k8s.as_mut() {
            k8s.submit_grant_unverifiable = false;
        }
        assert!(
            matches!(
                start(&svc.cluster, &spec).await,
                Some(crate::k8s_submit::K8sStartRefusal::OwnerNotPermitted(_))
            ),
            "without the recorded grant nothing the controller can read permits carol"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cluster_job_starts_for_a_non_root_owner_when_auth_is_disabled() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut config = k0s_test_config();
        config.auth.mode = spur_core::config::AuthMode::Disabled;
        let svc = test_service_with(&dir, config).await;
        register_plain_node(&svc, "n1", 6818).await;
        let mut spec = k8s_submit_spec("dev");
        spec.user = "alice".into();
        let id = svc
            .submit_job(Request::new(SubmitJobRequest { spec: Some(spec) }))
            .await
            .expect("disabled auth admits any owner")
            .into_inner()
            .job_id;

        // Submit and start must agree: disabled auth permits the owner at start too, so a non-root,
        // non-operator owner is not cancelled after being admitted.
        let stored = svc.cluster.get_job(id).unwrap().spec;
        let refusal =
            crate::scheduler_loop::cluster_job_start_refusal(&svc.cluster, &stored, &[], |_| {
                Ok(Vec::new())
            })
            .await;
        assert_eq!(refusal, None, "disabled auth permits the owner at start");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_group_lookup_does_not_make_a_grant_unverifiable() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut config = k0s_test_config();
        // The user is unknown to the host, so the group lookup fails.
        config.auth.operator_groups = vec!["ops".into()];
        let svc = test_service_with(&dir, config).await;
        register_plain_node(&svc, "n1", 6818).await;
        svc.cluster
            .association_cache()
            .insert_admin_level("olga", "Operator");
        let id = svc
            .submit_job(identity_request("olga", k8s_submit_spec("dev")))
            .await
            .expect("accounting grants olga whatever the group lookup says")
            .into_inner()
            .job_id;
        assert!(!stored_grant_flag(&svc, id));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_client_cannot_set_the_unverifiable_grant_flag() {
        let proto = k8s_submit_spec("dev");
        let core = proto_to_job_spec(proto.clone()).expect("a valid spec");
        assert_eq!(
            core.k8s.map(|k8s| k8s.submit_grant_unverifiable),
            Some(false)
        );

        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service_with(&dir, k0s_test_config()).await;
        register_plain_node(&svc, "n1", 6818).await;
        svc.cluster
            .association_cache()
            .insert_admin_level("olga", "Operator");
        let id = svc
            .submit_job(identity_request("olga", proto))
            .await
            .expect("an Operator may submit a cluster job")
            .into_inner()
            .job_id;
        assert!(!stored_grant_flag(&svc, id), "accounting alone grants olga");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn submit_k8s_job_refused_without_verified_identity() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service_with(&dir, k0s_test_config()).await;
        assert_eq!(
            svc.cluster.config().auth.mode,
            spur_core::config::AuthMode::Permissive
        );
        register_plain_node(&svc, "n1", 6818).await;
        svc.cluster
            .association_cache()
            .insert_admin_level("olga", "Operator");
        for claimed in ["mallory", "root", "olga"] {
            let mut spec = k8s_submit_spec("dev");
            spec.user = claimed.into();
            let status = svc
                .submit_job(Request::new(SubmitJobRequest { spec: Some(spec) }))
                .await
                .expect_err("a client-asserted owner may not get a cluster job");
            assert_eq!(status.code(), Code::PermissionDenied, "{claimed}");
            assert!(status.message().contains("verified"), "{claimed}");
        }
        assert_eq!(svc.cluster.live_k8s_cluster_job("dev"), None);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn submit_k8s_job_without_identity_allowed_when_auth_disabled() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut config = k0s_test_config();
        config.auth.mode = spur_core::config::AuthMode::Disabled;
        let svc = test_service_with(&dir, config).await;
        register_plain_node(&svc, "n1", 6818).await;
        let mut spec = k8s_submit_spec("dev");
        spec.user = "root".into();
        svc.submit_job(Request::new(SubmitJobRequest { spec: Some(spec) }))
            .await
            .expect("with auth disabled there is no identity to require");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn submit_ordinary_job_allowed_for_plain_user() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        register_plain_node(&svc, "n1", 6818).await;
        let spec = spur_proto::proto::JobSpec {
            name: "plain".into(),
            num_nodes: 1,
            num_tasks: 1,
            argv: vec!["true".into()],
            ..Default::default()
        };
        svc.submit_job(identity_request("alice", spec))
            .await
            .expect("a plain user may submit an ordinary job");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn submit_job_rejects_salloc_and_srun_together() {
        let dir = tempfile::TempDir::new().unwrap();
        let service = test_service(&dir).await;

        let status = service
            .submit_job(Request::new(SubmitJobRequest {
                spec: Some(launch_flags_spec(true, true, false)),
            }))
            .await
            .expect_err("a job cannot be both a salloc and an srun allocation");
        assert_eq!(status.code(), Code::InvalidArgument);
        assert_eq!(
            status.message(),
            "interactive and srun_job cannot both be set"
        );
        assert!(service.cluster.get_job(1).is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn submit_job_rejects_a_pty_without_srun() {
        let dir = tempfile::TempDir::new().unwrap();
        let service = test_service(&dir).await;

        let status = service
            .submit_job(Request::new(SubmitJobRequest {
                spec: Some(launch_flags_spec(false, false, true)),
            }))
            .await
            .expect_err("a pty belongs only to a standalone srun");
        assert_eq!(status.code(), Code::InvalidArgument);
        assert_eq!(status.message(), "pty is only valid on an srun job");
        assert!(service.cluster.get_job(1).is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn submit_job_accepts_srun_with_a_pty() {
        let dir = tempfile::TempDir::new().unwrap();
        let service = test_service(&dir).await;

        let response = service
            .submit_job(Request::new(SubmitJobRequest {
                spec: Some(launch_flags_spec(false, true, true)),
            }))
            .await
            .expect("srun --pty must be admitted")
            .into_inner();
        let job = service
            .cluster
            .get_job(response.job_id)
            .expect("submitted job must be stored");
        assert!(job.spec.srun_job && job.spec.pty);
    }

    #[test]
    fn submit_rpc_status_maps_invalid_argument() {
        use crate::cluster::SubmitError;

        let status = submit_rpc_status(SubmitError::invalid("partition 'gpu' not found"));
        assert_eq!(status.code(), Code::InvalidArgument);
        assert_eq!(status.message(), "partition 'gpu' not found");
    }

    #[test]
    fn submit_rpc_status_maps_already_exists() {
        use crate::cluster::SubmitError;

        let status = submit_rpc_status(SubmitError::already_exists("cluster name in use"));
        assert_eq!(status.code(), Code::AlreadyExists);
        assert_eq!(status.message(), "cluster name in use");
    }

    #[test]
    fn submit_rpc_status_maps_unavailable_as_retryable() {
        use crate::cluster::SubmitError;

        // A cold association cache is transient; it must surface as Unavailable so
        // clients (e.g. the k8s operator) retry instead of failing the job.
        let status = submit_rpc_status(SubmitError::unavailable("associations unavailable"));
        assert_eq!(status.code(), Code::Unavailable);
        assert!(spur_proto::controller_rpc_retryable(&status));
    }

    fn stale_ids(
        cluster: &crate::cluster::ClusterManager,
        node: &str,
        reported: &[RunningJobStatus],
    ) -> Vec<u32> {
        stale_reported_jobs(cluster, node, reported)
            .into_iter()
            .map(|r| r.job_id)
            .collect()
    }

    #[test]
    fn reported_held_gpu_ids_keeps_only_jobs_with_a_reported_set() {
        let reported = vec![
            RunningJobStatus {
                job_id: 1,
                gpu_stable_ids: vec![0x63_0000, 0x83_0000],
                ..Default::default()
            },
            // No GPUs, or an old agent that never set the field: skipped.
            RunningJobStatus {
                job_id: 2,
                ..Default::default()
            },
        ];
        assert_eq!(
            reported_held_gpu_ids(&reported),
            vec![(1u32, vec![0x63_0000u64, 0x83_0000u64])]
        );
    }

    /// A node still claiming a long-signalled cancel missed the kill; one inside
    /// the grace is mid-teardown and must keep its slice until it reports.
    #[tokio::test]
    async fn stale_reported_jobs_reclaims_a_cancel_the_node_never_received() {
        use crate::raft::StateMachineApply;
        use spur_core::job::{JobSpec, JobState};
        use spur_core::wal::WalOperation;

        let dir = tempfile::TempDir::new().unwrap();
        let cluster =
            Arc::new(crate::cluster::ClusterManager::new(test_slurm_config(), dir.path()).unwrap());
        let apply = |op: &WalOperation| {
            <crate::cluster::ClusterManager as StateMachineApply>::apply_operation(
                cluster.as_ref(),
                op,
            );
        };

        let res = spur_core::resource::ResourceAllocations {
            fabric_binding: None,
            gpu_binding: None,
            cpus: 1,
            memory_mb: 0,
            devices: std::collections::HashMap::new(),
            generation: 0,
            reserved_cpus: 0,
            layout_fingerprint: 0,
        };
        let mut per_node = std::collections::HashMap::new();
        per_node.insert("n1".to_string(), res.clone());
        for id in [20, 21] {
            apply(&WalOperation::JobSubmit {
                job_id: id,
                spec: Box::new(JobSpec {
                    name: "cancelled".into(),
                    user: "alice".into(),
                    num_nodes: 1,
                    num_tasks: 1,
                    cpus_per_task: 1,
                    work_dir: "/tmp".into(),
                    ..Default::default()
                }),
            });
            apply(&WalOperation::job_start(
                id,
                vec!["n1".into()],
                res.clone(),
                per_node.clone(),
            ));
            apply(&WalOperation::job_state_change(
                id,
                JobState::Pending,
                JobState::Running,
            ));
        }
        apply(&WalOperation::JobCancelSignaled {
            job_id: 20,
            at: Utc::now() - chrono::Duration::seconds(300),
            cancel: None,
        });
        apply(&WalOperation::JobCancelSignaled {
            job_id: 21,
            at: Utc::now(),
            cancel: None,
        });
        assert_eq!(job_state(&cluster, 20), Some(JobState::Completing));
        assert_eq!(job_state(&cluster, 21), Some(JobState::Completing));

        let reported: Vec<RunningJobStatus> = [20, 21]
            .into_iter()
            .map(|job_id| RunningJobStatus {
                job_id,
                ..Default::default()
            })
            .collect();
        assert_eq!(stale_ids(&cluster, "n1", &reported), vec![20]);
    }

    /// From an agent that names no run, only a controller-terminal job is stale;
    /// Pending (maybe mid-dispatch), Running, and unknown ids are all spared.
    #[tokio::test]
    async fn stale_reported_jobs_selects_only_terminal_jobs() {
        use crate::raft::StateMachineApply;
        use spur_core::job::{JobSpec, JobState};
        use spur_core::wal::WalOperation;

        let dir = tempfile::TempDir::new().unwrap();
        let cluster =
            Arc::new(crate::cluster::ClusterManager::new(test_slurm_config(), dir.path()).unwrap());

        let submit = |job_id: u32, name: &str| WalOperation::JobSubmit {
            job_id,
            spec: Box::new(JobSpec {
                name: name.into(),
                user: "alice".into(),
                num_nodes: 1,
                num_tasks: 1,
                cpus_per_task: 1,
                work_dir: "/tmp".into(),
                ..Default::default()
            }),
        };
        let apply = |op: &WalOperation| {
            <crate::cluster::ClusterManager as StateMachineApply>::apply_operation(
                cluster.as_ref(),
                op,
            );
        };

        // 10 Pending, 11 Running, 12 terminal, and the non-Running active states
        // that must also be spared: 13 Completing, 14 Suspended, 15 Preempted.
        apply(&submit(10, "pending"));
        for id in [11, 12, 13, 14, 15] {
            apply(&submit(id, "job"));
        }

        let res = spur_core::resource::ResourceAllocations {
            fabric_binding: None,
            gpu_binding: None,
            cpus: 1,
            memory_mb: 0,
            devices: std::collections::HashMap::new(),
            generation: 0,
            reserved_cpus: 0,
            layout_fingerprint: 0,
        };
        let mut per_node = std::collections::HashMap::new();
        per_node.insert("n1".to_string(), res.clone());
        for id in [11, 12, 13, 14, 15] {
            apply(&WalOperation::job_start(
                id,
                vec!["n1".into()],
                res.clone(),
                per_node.clone(),
            ));
            apply(&WalOperation::job_state_change(
                id,
                JobState::Pending,
                JobState::Running,
            ));
        }
        apply(&WalOperation::job_state_change(
            12,
            JobState::Running,
            JobState::Cancelled,
        ));
        apply(&WalOperation::job_state_change(
            13,
            JobState::Running,
            JobState::Completing,
        ));
        apply(&WalOperation::job_state_change(
            14,
            JobState::Running,
            JobState::Suspended,
        ));
        apply(&WalOperation::job_state_change(
            15,
            JobState::Running,
            JobState::Preempted,
        ));

        assert_eq!(job_state(&cluster, 10), Some(JobState::Pending));
        assert_eq!(job_state(&cluster, 11), Some(JobState::Running));
        assert!(job_state(&cluster, 12).unwrap().is_terminal());
        assert_eq!(job_state(&cluster, 13), Some(JobState::Completing));
        assert_eq!(job_state(&cluster, 14), Some(JobState::Suspended));
        assert_eq!(job_state(&cluster, 15), Some(JobState::Preempted));

        let reported: Vec<RunningJobStatus> = [10, 11, 12, 13, 14, 15, 999]
            .into_iter()
            .map(|job_id| RunningJobStatus {
                job_id,
                ..Default::default()
            })
            .collect();

        let stale = stale_ids(&cluster, "n1", &reported);
        assert_eq!(
            stale,
            vec![12],
            "terminal is reclaimed; Pending/Running/Completing/Suspended/Preempted spared, and 999 was never issued"
        );
    }

    /// GATE: a terminal job aged out of the job map must stay reclaimable, or an
    /// agent still holding it keeps that allocation forever.
    #[tokio::test]
    async fn stale_reported_jobs_reclaims_job_evicted_from_memory() {
        use crate::raft::StateMachineApply;
        use spur_core::job::{JobSpec, JobState};
        use spur_core::wal::WalOperation;

        let dir = tempfile::TempDir::new().unwrap();
        let cluster =
            Arc::new(crate::cluster::ClusterManager::new(test_slurm_config(), dir.path()).unwrap());
        let apply = |op: &WalOperation| {
            <crate::cluster::ClusterManager as StateMachineApply>::apply_operation(
                cluster.as_ref(),
                op,
            );
        };

        apply(&WalOperation::JobSubmit {
            job_id: 20,
            spec: Box::new(JobSpec {
                name: "evicted".into(),
                user: "alice".into(),
                num_nodes: 1,
                num_tasks: 1,
                cpus_per_task: 1,
                work_dir: "/tmp".into(),
                ..Default::default()
            }),
        });
        apply(&WalOperation::job_state_change(
            20,
            JobState::Pending,
            JobState::Cancelled,
        ));
        apply(&WalOperation::EvictTerminalJobs {
            preemption_release: None,
            before: None,
            at: None,
            job_ids: vec![20],
        });

        assert_eq!(job_state(&cluster, 20), None, "eviction drops the record");
        let issued = cluster.peek_next_job_id();
        assert!(20 < issued, "id 20 was issued by this controller");

        let reported: Vec<RunningJobStatus> = [20, issued, issued + 5]
            .into_iter()
            .map(|job_id| RunningJobStatus {
                job_id,
                ..Default::default()
            })
            .collect();

        assert_eq!(
            stale_ids(&cluster, "n1", &reported),
            vec![20],
            "the evicted id is reclaimed; ids at or above next_job_id were never issued here"
        );
    }

    /// Pins a known false positive: an array parent id is consumed but never
    /// stored, so it reads as reclaimable. Agents only report dispatched tasks.
    #[tokio::test]
    async fn reclaimable_reports_true_for_a_consumed_but_unstored_id() {
        use crate::raft::StateMachineApply;
        use spur_core::job::JobSpec;
        use spur_core::wal::WalOperation;

        let dir = tempfile::TempDir::new().unwrap();
        let cluster =
            Arc::new(crate::cluster::ClusterManager::new(test_slurm_config(), dir.path()).unwrap());

        for task_id in [31, 32] {
            <crate::cluster::ClusterManager as StateMachineApply>::apply_operation(
                cluster.as_ref(),
                &WalOperation::JobSubmit {
                    job_id: task_id,
                    spec: Box::new(JobSpec {
                        name: "array-task".into(),
                        user: "alice".into(),
                        num_nodes: 1,
                        num_tasks: 1,
                        cpus_per_task: 1,
                        work_dir: "/tmp".into(),
                        array_job_id: Some(30),
                        ..Default::default()
                    }),
                },
            );
        }

        assert_eq!(job_state(&cluster, 30), None, "parent id is never stored");
        assert!(30 < cluster.peek_next_job_id());
        assert!(
            is_reclaimable(&cluster, "n1", &report_run(30, 0)),
            "an unstored id below the watermark is reclaimable — reachable only if an agent reports it"
        );
    }

    /// A job held at max requeue has freed its node, so the run the node still
    /// holds is reclaimed by the attempt it names.
    #[tokio::test]
    async fn stale_reported_jobs_reclaims_a_held_job_the_node_still_runs() {
        use crate::raft::StateMachineApply;
        use spur_core::job::PendingReason;
        use spur_core::wal::WalOperation;

        let dir = tempfile::TempDir::new().unwrap();
        let cluster =
            Arc::new(crate::cluster::ClusterManager::new(test_slurm_config(), dir.path()).unwrap());
        place(&cluster, 50, &["n1"], 1);
        fail_and_requeue(&cluster, 50);
        cluster.apply_operation(&WalOperation::JobPriorityChange {
            job_id: 50,
            old_priority: 0,
            new_priority: 0,
            pending_reason: Some(PendingReason::JobHoldMaxRequeue),
            pending_reason_desc: None,
            reset_requeue_count: false,
            clear_reservation: false,
            run_attempt: None,
        });
        assert!(cluster
            .get_job(50)
            .unwrap()
            .pending_reason
            .is_scheduling_hold());

        assert_eq!(
            stale_reported_jobs(&cluster, "n1", &[report_run(50, 1)])
                .iter()
                .map(|r| (r.job_id, r.run_attempt))
                .collect::<Vec<_>>(),
            vec![(50, 1)],
            "the cancel names the run the node reported"
        );
        assert!(
            !is_reclaimable(&cluster, "n1", &report_run(50, 0)),
            "an old agent names no run, so it could be a launch after a release"
        );
    }

    /// What an agent still holds of an active run on a node the run gave back is
    /// reclaimable; on a node the run still charges, a finished copy's included, it is not.
    #[tokio::test]
    async fn is_reclaimable_follows_whether_the_active_run_still_holds_the_node() {
        use crate::raft::StateMachineApply;
        use spur_core::wal::WalOperation;

        let dir = tempfile::TempDir::new().unwrap();
        let cluster =
            Arc::new(crate::cluster::ClusterManager::new(test_slurm_config(), dir.path()).unwrap());
        place(&cluster, 60, &["n1", "n2", "n3"], 1);
        cluster.apply_operation(&WalOperation::job_state_change(
            60,
            JobState::Pending,
            JobState::Running,
        ));
        let copy_exit = |node: &str, exit_code| WalOperation::JobCopyExited {
            job_id: 60,
            node_name: node.into(),
            exit_code,
            signal: 0,
            run_attempt: 1,
            at: None,
            launch_detail: None,
        };

        cluster.apply_operation(&copy_exit("n1", 0));
        assert!(!is_reclaimable(&cluster, "n1", &report_run(60, 1)));

        cluster.apply_operation(&copy_exit("n2", 3));
        assert!(is_reclaimable(&cluster, "n1", &report_run(60, 1)));
        assert!(is_reclaimable(&cluster, "n2", &report_run(60, 1)));
        assert!(
            !is_reclaimable(&cluster, "n3", &report_run(60, 1)),
            "its copy is still being stopped"
        );
    }

    /// A hold naming an older run leaves the newer run's reservation in place,
    /// so the node being launched on must not be told to release it.
    #[tokio::test]
    async fn stale_reported_jobs_spares_a_held_job_still_reserved_on_the_node() {
        use crate::raft::StateMachineApply;
        use spur_core::job::{JobSpec, JobState, PendingReason};
        use spur_core::wal::WalOperation;

        let dir = tempfile::TempDir::new().unwrap();
        let cluster =
            Arc::new(crate::cluster::ClusterManager::new(test_slurm_config(), dir.path()).unwrap());
        let apply = |op: &WalOperation| {
            <crate::cluster::ClusterManager as StateMachineApply>::apply_operation(
                cluster.as_ref(),
                op,
            );
        };

        apply(&WalOperation::JobSubmit {
            job_id: 52,
            spec: Box::new(JobSpec {
                name: "relaunching".into(),
                user: "alice".into(),
                num_nodes: 1,
                num_tasks: 1,
                cpus_per_task: 1,
                work_dir: "/tmp".into(),
                ..Default::default()
            }),
        });
        let res = spur_core::resource::ResourceAllocations::with_scalar(1, 0);
        let mut per_node = std::collections::HashMap::new();
        per_node.insert("n1".to_string(), res.clone());
        apply(&WalOperation::JobStart {
            preemption_observation: None,
            job_id: 52,
            nodes: vec!["n1".into()],
            resources: res,
            per_node_alloc: per_node,
            srun_step_dispatch: false,
            run_attempt: 2,
            idle_fill: false,
            resolved_placement: None,
            at: None,
            effective_partition: None,
            memory_adjustment: None,
        });
        apply(&WalOperation::JobPriorityChange {
            job_id: 52,
            old_priority: 0,
            new_priority: 0,
            pending_reason: Some(PendingReason::JobHoldMaxRequeue),
            pending_reason_desc: None,
            reset_requeue_count: false,
            clear_reservation: false,
            run_attempt: Some(1),
        });
        let job = cluster.get_job(52).unwrap();
        assert_eq!(job.state, JobState::Pending);
        assert!(job.pending_reason.is_scheduling_hold());
        assert!(
            job.is_held_on("n1"),
            "a hold for an older run keeps this reservation"
        );

        assert!(
            !is_reclaimable(&cluster, "n1", &report_run(52, 1)),
            "run 1 on the node is left to the run 2 launch placed there"
        );
    }

    /// `requeuehold` frees the node, so its old run is reclaimed, before and
    /// after a release; the run the scheduler then places on the node is spared.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn is_reclaimable_follows_a_requeuehold_through_its_release() {
        use crate::raft::StateMachineApply;
        use spur_core::job::{JobSpec, JobState};
        use spur_core::wal::WalOperation;

        let dir = tempfile::TempDir::new().unwrap();
        let cluster =
            Arc::new(crate::cluster::ClusterManager::new(test_slurm_config(), dir.path()).unwrap());
        let handle = crate::raft::start_raft(1, &["[::1]:0".into()], dir.path(), cluster.clone())
            .await
            .unwrap();
        handle
            .raft
            .wait(Some(std::time::Duration::from_secs(5)))
            .metrics(|m| m.current_leader == Some(1), "leader elected")
            .await
            .unwrap();
        cluster.set_raft(handle.raft);
        let apply = |op: &WalOperation| {
            <crate::cluster::ClusterManager as StateMachineApply>::apply_operation(
                cluster.as_ref(),
                op,
            );
        };
        let start_on_n1 = |run_attempt: u32| {
            let res = spur_core::resource::ResourceAllocations::with_scalar(1, 0);
            let per_node_alloc = std::collections::HashMap::from([("n1".to_string(), res.clone())]);
            apply(&WalOperation::JobStart {
                preemption_observation: None,
                job_id: 60,
                nodes: vec!["n1".into()],
                resources: res,
                per_node_alloc,
                srun_step_dispatch: false,
                run_attempt,
                idle_fill: false,
                resolved_placement: None,
                at: None,
                effective_partition: None,
                memory_adjustment: None,
            });
            apply(&WalOperation::job_state_change(
                60,
                JobState::Pending,
                JobState::Running,
            ));
        };

        apply(&WalOperation::JobSubmit {
            job_id: 60,
            spec: Box::new(JobSpec {
                name: "requeueheld".into(),
                user: "alice".into(),
                num_nodes: 1,
                num_tasks: 1,
                cpus_per_task: 1,
                work_dir: "/tmp".into(),
                ..Default::default()
            }),
        });
        start_on_n1(1);
        apply(&WalOperation::JobUserRequeue {
            job_id: 60,
            hold: true,
            begin_time: None,
            by: None,
            at: None,
        });
        let job = cluster.get_job(60).unwrap();
        assert_eq!(job.state, JobState::Pending);
        assert!(job.pending_reason.is_scheduling_hold());
        assert!(
            is_reclaimable(&cluster, "n1", &report_run(60, 1)),
            "the held job's old run is reclaimed"
        );

        cluster.release_job(60).unwrap();
        assert!(
            is_reclaimable(&cluster, "n1", &report_run(60, 1)),
            "a release queues the job again, and its old run is still stale"
        );
        assert!(
            !is_reclaimable(&cluster, "n1", &report_run(60, 0)),
            "an attempt-0 cancel could hit the launch the release leads to"
        );

        start_on_n1(2);
        assert!(
            !is_reclaimable(&cluster, "n1", &report_run(60, 2)),
            "the new run on this node is spared"
        );
    }

    /// A node evicted mid-run keeps the job and its devices; the controller
    /// restarts it elsewhere and must let the old node release.
    #[tokio::test]
    async fn stale_reported_jobs_reclaims_a_job_restarted_on_another_node() {
        use crate::raft::StateMachineApply;
        use spur_core::job::{JobSpec, JobState};
        use spur_core::wal::WalOperation;

        let dir = tempfile::TempDir::new().unwrap();
        let cluster =
            Arc::new(crate::cluster::ClusterManager::new(test_slurm_config(), dir.path()).unwrap());
        let apply = |op: &WalOperation| {
            <crate::cluster::ClusterManager as StateMachineApply>::apply_operation(
                cluster.as_ref(),
                op,
            );
        };

        apply(&WalOperation::JobSubmit {
            job_id: 40,
            spec: Box::new(JobSpec {
                name: "moved".into(),
                user: "alice".into(),
                num_nodes: 1,
                num_tasks: 1,
                cpus_per_task: 1,
                work_dir: "/tmp".into(),
                ..Default::default()
            }),
        });

        let res = spur_core::resource::ResourceAllocations {
            fabric_binding: None,
            gpu_binding: None,
            cpus: 1,
            memory_mb: 0,
            devices: std::collections::HashMap::new(),
            generation: 0,
            reserved_cpus: 0,
            layout_fingerprint: 0,
        };
        let mut per_node = std::collections::HashMap::new();
        per_node.insert("n2".to_string(), res.clone());
        apply(&WalOperation::job_start(
            40,
            vec!["n2".into()],
            res,
            per_node,
        ));
        apply(&WalOperation::job_state_change(
            40,
            JobState::Pending,
            JobState::Running,
        ));

        let reported = vec![RunningJobStatus {
            job_id: 40,
            ..Default::default()
        }];
        assert_eq!(
            stale_ids(&cluster, "n1", &reported),
            vec![40],
            "the node it no longer runs on may release it"
        );
        assert!(
            stale_reported_jobs(&cluster, "n2", &reported).is_empty(),
            "the node actually running it must never be told to release"
        );
    }

    /// A job dispatched but not yet started has no nodelist, so the node it is
    /// being launched on must not be told to release it.
    #[tokio::test]
    async fn stale_reported_jobs_spares_a_job_mid_dispatch() {
        use crate::raft::StateMachineApply;
        use spur_core::job::JobSpec;
        use spur_core::wal::WalOperation;

        let dir = tempfile::TempDir::new().unwrap();
        let cluster =
            Arc::new(crate::cluster::ClusterManager::new(test_slurm_config(), dir.path()).unwrap());

        <crate::cluster::ClusterManager as StateMachineApply>::apply_operation(
            cluster.as_ref(),
            &WalOperation::JobSubmit {
                job_id: 50,
                spec: Box::new(JobSpec {
                    name: "launching".into(),
                    user: "alice".into(),
                    num_nodes: 1,
                    num_tasks: 1,
                    cpus_per_task: 1,
                    work_dir: "/tmp".into(),
                    ..Default::default()
                }),
            },
        );

        let reported = vec![RunningJobStatus {
            job_id: 50,
            ..Default::default()
        }];
        assert!(
            stale_reported_jobs(&cluster, "n1", &reported).is_empty(),
            "a Pending job the agent already holds is mid-launch, not stale"
        );
    }

    /// A job's Running state and its nodelist commit as two separate WAL
    /// entries; a heartbeat landing between them must not read the empty
    /// nodelist as authoritative and tell the launching node to release.
    #[tokio::test]
    async fn stale_reported_jobs_spares_running_job_before_job_start_lands() {
        use crate::raft::StateMachineApply;
        use spur_core::job::{JobSpec, JobState};
        use spur_core::wal::WalOperation;

        let dir = tempfile::TempDir::new().unwrap();
        let cluster =
            Arc::new(crate::cluster::ClusterManager::new(test_slurm_config(), dir.path()).unwrap());

        <crate::cluster::ClusterManager as StateMachineApply>::apply_operation(
            cluster.as_ref(),
            &WalOperation::JobSubmit {
                job_id: 60,
                spec: Box::new(JobSpec {
                    name: "starting".into(),
                    user: "alice".into(),
                    num_nodes: 1,
                    num_tasks: 1,
                    cpus_per_task: 1,
                    work_dir: "/tmp".into(),
                    ..Default::default()
                }),
            },
        );
        <crate::cluster::ClusterManager as StateMachineApply>::apply_operation(
            cluster.as_ref(),
            &WalOperation::job_state_change(60, JobState::Pending, JobState::Running),
        );

        assert_eq!(job_state(&cluster, 60), Some(JobState::Running));
        let reported = vec![RunningJobStatus {
            job_id: 60,
            ..Default::default()
        }];
        assert!(
            stale_reported_jobs(&cluster, "n1", &reported).is_empty(),
            "Running with no nodelist yet is not authoritative — the node accepting the launch must be spared"
        );
    }

    #[test]
    fn cancel_reclaim_grace_scales_with_kill_wait() {
        assert_eq!(cancel_reclaim_grace(5), chrono::Duration::seconds(16));
        assert_eq!(cancel_reclaim_grace(30), chrono::Duration::seconds(66));
    }

    #[tokio::test]
    async fn is_reclaimable_waits_out_the_kill_wait() {
        use crate::raft::StateMachineApply;
        use spur_core::job::{JobSpec, JobState};
        use spur_core::wal::WalOperation;

        let dir = tempfile::TempDir::new().unwrap();
        let mut config = test_slurm_config();
        config.scheduler.kill_wait_secs = 30;
        let cluster = Arc::new(crate::cluster::ClusterManager::new(config, dir.path()).unwrap());
        let apply = |op: &WalOperation| {
            <crate::cluster::ClusterManager as StateMachineApply>::apply_operation(
                cluster.as_ref(),
                op,
            );
        };
        let res = spur_core::resource::ResourceAllocations::with_scalar(1, 0);
        let cancelled_ago = |job_id: u32, ago_secs: i64| {
            apply(&WalOperation::JobSubmit {
                job_id,
                spec: Box::new(JobSpec {
                    name: "cancelled".into(),
                    user: "alice".into(),
                    num_nodes: 1,
                    num_tasks: 1,
                    cpus_per_task: 1,
                    work_dir: "/tmp".into(),
                    ..Default::default()
                }),
            });
            let per_node = std::collections::HashMap::from([("n2".to_string(), res.clone())]);
            apply(&WalOperation::job_start(
                job_id,
                vec!["n2".into()],
                res.clone(),
                per_node,
            ));
            apply(&WalOperation::job_state_change(
                job_id,
                JobState::Pending,
                JobState::Running,
            ));
            apply(&WalOperation::JobCancelSignaled {
                job_id,
                at: Utc::now() - chrono::Duration::seconds(ago_secs),
                cancel: None,
            });
        };

        cancelled_ago(81, 20);
        cancelled_ago(82, 70);

        assert!(
            !is_reclaimable(&cluster, "n2", &report_run(81, 0)),
            "a cancel inside the kill wait may still be tearing the run down"
        );
        assert!(
            is_reclaimable(&cluster, "n2", &report_run(82, 0)),
            "a cancel past twice the kill wait never reached the node"
        );
    }

    #[tokio::test]
    async fn reclaim_recancel_of_a_timed_out_job_uses_the_timeout_interval() {
        use crate::raft::StateMachineApply;
        use spur_core::job::{JobSpec, JobState};
        use spur_core::wal::WalOperation;

        let dir = tempfile::TempDir::new().unwrap();
        let mut config = test_slurm_config();
        config.scheduler.kill_wait_secs = 5;
        config.scheduler.timeout_kill_wait_secs = 30;
        let cluster = Arc::new(crate::cluster::ClusterManager::new(config, dir.path()).unwrap());
        let apply = |op: &WalOperation| {
            <crate::cluster::ClusterManager as StateMachineApply>::apply_operation(
                cluster.as_ref(),
                op,
            );
        };
        let res = spur_core::resource::ResourceAllocations {
            cpus: 1,
            memory_mb: 0,
            devices: std::collections::HashMap::new(),
            generation: 0,
            ..Default::default()
        };
        let timed_out_ago = |job_id: u32, ago_secs: i64| {
            apply(&WalOperation::JobSubmit {
                job_id,
                spec: Box::new(JobSpec {
                    name: "timed-out".into(),
                    user: "alice".into(),
                    num_nodes: 1,
                    num_tasks: 1,
                    cpus_per_task: 1,
                    work_dir: "/tmp".into(),
                    ..Default::default()
                }),
            });
            let per_node = std::collections::HashMap::from([("n2".to_string(), res.clone())]);
            apply(&WalOperation::job_start(
                job_id,
                vec!["n2".into()],
                res.clone(),
                per_node,
            ));
            apply(&WalOperation::job_state_change(
                job_id,
                JobState::Pending,
                JobState::Running,
            ));
            apply(&WalOperation::JobTimeLimitExpired {
                job_id,
                run_attempt: 0,
                at: Utc::now() - chrono::Duration::seconds(ago_secs),
            });
        };

        timed_out_ago(83, 40);
        timed_out_ago(84, 70);

        assert!(
            !is_reclaimable(&cluster, "n2", &report_run(83, 0)),
            "past twice the kill wait but inside the timeout wait the run may still be tearing down"
        );
        assert!(
            is_reclaimable(&cluster, "n2", &report_run(84, 0)),
            "a cancel past twice the timeout wait never reached the node"
        );
    }

    #[tokio::test]
    async fn is_reclaimable_recovers_a_lost_terminate_for_a_grace_victim_stopped_at_its_deadline() {
        use crate::raft::StateMachineApply;
        use spur_core::job::{JobSpec, JobState, PreemptPending};
        use spur_core::partition::PreemptMode;
        use spur_core::wal::WalOperation;

        let dir = tempfile::TempDir::new().unwrap();
        let mut config = test_slurm_config();
        config.scheduler.kill_wait_secs = 30;
        let cluster = Arc::new(crate::cluster::ClusterManager::new(config, dir.path()).unwrap());
        let apply = |op: &WalOperation| {
            <crate::cluster::ClusterManager as StateMachineApply>::apply_operation(
                cluster.as_ref(),
                op,
            );
        };
        let res = spur_core::resource::ResourceAllocations::with_scalar(1, 0);
        let stopped_ago = |job_id: u32, ago_secs: i64| {
            apply(&WalOperation::JobSubmit {
                job_id,
                spec: Box::new(JobSpec {
                    name: "victim".into(),
                    user: "alice".into(),
                    num_nodes: 2,
                    num_tasks: 2,
                    cpus_per_task: 1,
                    work_dir: "/tmp".into(),
                    ..Default::default()
                }),
            });
            let per_node = std::collections::HashMap::from([
                ("n1".to_string(), res.clone()),
                ("n2".to_string(), res.clone()),
            ]);
            apply(&WalOperation::job_start(
                job_id,
                vec!["n1".into(), "n2".into()],
                res.clone(),
                per_node,
            ));
            apply(&WalOperation::job_state_change(
                job_id,
                JobState::Pending,
                JobState::Running,
            ));
            let signaled_at = Utc::now() - chrono::Duration::seconds(ago_secs + 60);
            apply(&WalOperation::JobPreemptSignaled {
                job_id,
                pending: PreemptPending {
                    preemption_claim: None,
                    signaled_at,
                    deadline: signaled_at + chrono::Duration::seconds(60),
                    preempted_by: 99,
                    preempt_qos: None,
                    mode: PreemptMode::Cancel,
                    run_attempt: cluster.get_job(job_id).unwrap().run_attempt,
                    requeue_hold_secs: 30,
                },
            });
            apply(&WalOperation::JobNodeComplete {
                job_id,
                node_name: "n1".into(),
                exit_code: 0,
                signal: 0,
                run_attempt: 0,
                at: Some(signaled_at),
                launch_detail: None,
            });
            apply(&WalOperation::JobPreemptCancel {
                preemption_claim: None,
                job_id,
                preempted_by: Some(99),
                preempt_qos: None,
                at: Some(Utc::now() - chrono::Duration::seconds(ago_secs)),
                run_attempt: None,
            });
            assert_eq!(cluster.get_job(job_id).unwrap().state, JobState::Completing);
        };

        stopped_ago(91, 20);
        stopped_ago(92, 70);

        assert!(
            !is_reclaimable(&cluster, "n2", &report_run(91, 0)),
            "a straggler inside the kill wait may still be tearing down"
        );
        assert!(
            is_reclaimable(&cluster, "n2", &report_run(92, 0)),
            "a straggler past twice the kill wait never got the terminate"
        );
    }

    /// GATE: for an agent that names no run, a job requeued (Timeout -> Pending) after
    /// the reclaim snapshot must fail the re-check, not just the snapshot.
    #[tokio::test]
    async fn is_reclaimable_false_after_requeue_race() {
        use crate::raft::StateMachineApply;
        use spur_core::job::{JobSpec, JobState};
        use spur_core::wal::WalOperation;

        let dir = tempfile::TempDir::new().unwrap();
        let cluster =
            Arc::new(crate::cluster::ClusterManager::new(test_slurm_config(), dir.path()).unwrap());
        let apply = |op: &WalOperation| {
            <crate::cluster::ClusterManager as StateMachineApply>::apply_operation(
                cluster.as_ref(),
                op,
            );
        };

        apply(&WalOperation::JobSubmit {
            job_id: 77,
            spec: Box::new(JobSpec {
                name: "interactive".into(),
                user: "alice".into(),
                num_nodes: 1,
                num_tasks: 1,
                cpus_per_task: 1,
                work_dir: "/tmp".into(),
                requeue: true,
                ..Default::default()
            }),
        });
        let res = spur_core::resource::ResourceAllocations {
            fabric_binding: None,
            gpu_binding: None,
            cpus: 1,
            memory_mb: 0,
            devices: std::collections::HashMap::new(),
            generation: 0,
            reserved_cpus: 0,
            layout_fingerprint: 0,
        };
        let mut per_node = std::collections::HashMap::new();
        per_node.insert("n1".to_string(), res.clone());
        apply(&WalOperation::job_start(
            77,
            vec!["n1".into()],
            res,
            per_node,
        ));
        apply(&WalOperation::job_state_change(
            77,
            JobState::Pending,
            JobState::Running,
        ));
        apply(&WalOperation::job_state_change(
            77,
            JobState::Running,
            JobState::Timeout,
        ));
        assert!(
            is_reclaimable(&cluster, "n1", &report_run(77, 0)),
            "snapshot sees Timeout"
        );

        // Concurrent requeue lands before the reclaim loop's re-check.
        apply(&WalOperation::job_state_change(
            77,
            JobState::Timeout,
            JobState::Pending,
        ));

        assert!(
            !is_reclaimable(&cluster, "n1", &report_run(77, 0)),
            "an attempt-less re-check must skip a job requeued since the snapshot"
        );
    }

    /// Submits job `id` and charges it on `nodes` under `run_attempt`, still Pending.
    fn place(cluster: &crate::cluster::ClusterManager, id: u32, nodes: &[&str], run_attempt: u32) {
        use crate::raft::StateMachineApply;
        use spur_core::job::JobSpec;
        use spur_core::wal::WalOperation;

        let res = spur_core::resource::ResourceAllocations::with_scalar(1, 0);
        let per_node_alloc = nodes.iter().map(|n| (n.to_string(), res.clone())).collect();
        if cluster.get_job(id).is_none() {
            cluster.apply_operation(&WalOperation::JobSubmit {
                job_id: id,
                spec: Box::new(JobSpec {
                    name: "requeue".into(),
                    user: "alice".into(),
                    num_nodes: nodes.len() as u32,
                    num_tasks: 1,
                    cpus_per_task: 1,
                    work_dir: "/tmp".into(),
                    requeue: true,
                    ..Default::default()
                }),
            });
        }
        cluster.apply_operation(&WalOperation::JobStart {
            preemption_observation: None,
            job_id: id,
            nodes: nodes.iter().map(|n| n.to_string()).collect(),
            resources: res,
            per_node_alloc,
            srun_step_dispatch: false,
            run_attempt,
            idle_fill: false,
            effective_partition: None,
            memory_adjustment: None,
            resolved_placement: None,
            at: None,
        });
    }

    /// Runs placed job `id`, then ends it NODE_FAIL and requeues it.
    fn fail_and_requeue(cluster: &crate::cluster::ClusterManager, id: u32) {
        use crate::raft::StateMachineApply;
        use spur_core::wal::WalOperation;

        for (from, to) in [
            (JobState::Pending, JobState::Running),
            (JobState::Running, JobState::NodeFail),
            (JobState::NodeFail, JobState::Pending),
        ] {
            cluster.apply_operation(&WalOperation::job_state_change(id, from, to));
        }
    }

    fn report_run(job_id: u32, run_attempt: u32) -> RunningJobStatus {
        RunningJobStatus {
            job_id,
            run_attempt,
            ..Default::default()
        }
    }

    /// A node that was down when its job was requeued never got the kill; once it
    /// reports back, its old run must be released or it holds the node forever.
    #[tokio::test]
    async fn stale_reported_jobs_reclaims_the_unstopped_run_of_a_requeued_job() {
        let dir = tempfile::TempDir::new().unwrap();
        let cluster =
            Arc::new(crate::cluster::ClusterManager::new(test_slurm_config(), dir.path()).unwrap());
        place(&cluster, 80, &["n1"], 1);
        fail_and_requeue(&cluster, 80);
        let job = cluster.get_job(80).unwrap();
        assert_eq!(job.state, JobState::Pending);
        assert!(!job.holds_a_placement(), "the requeue freed n1");

        let stale = stale_reported_jobs(&cluster, "n1", &[report_run(80, 1)]);
        assert_eq!(
            stale
                .iter()
                .map(|r| (r.job_id, r.run_attempt))
                .collect::<Vec<_>>(),
            vec![(80, 1)],
            "the reclaim must target the run the node named"
        );
        assert!(
            stale_reported_jobs(&cluster, "n1", &[report_run(80, 0)]).is_empty(),
            "an old agent names no run, so it could be a launch in flight"
        );
    }

    /// A launch placed on a node fences whatever older run that node still holds, so
    /// the reclaim leaves that node alone; a node the placement does not name holds nothing.
    #[tokio::test]
    async fn stale_reported_jobs_leaves_the_node_a_launch_is_placed_on_to_that_launch() {
        let dir = tempfile::TempDir::new().unwrap();
        let cluster =
            Arc::new(crate::cluster::ClusterManager::new(test_slurm_config(), dir.path()).unwrap());
        place(&cluster, 81, &["n1"], 2);
        assert_eq!(job_state(&cluster, 81), Some(JobState::Pending));

        for attempt in [1, 2] {
            assert!(
                !is_reclaimable(&cluster, "n1", &report_run(81, attempt)),
                "attempt {attempt} on the placed node is left to the launch"
            );
        }
        assert!(
            is_reclaimable(&cluster, "n2", &report_run(81, 2)),
            "a node the placement does not name holds nothing it should keep"
        );
    }

    /// A run newer than any this controller has applied is one it has not caught up
    /// with yet (e.g. a new leader), never a stale one.
    #[tokio::test]
    async fn stale_reported_jobs_spares_a_run_newer_than_the_controller_knows() {
        let dir = tempfile::TempDir::new().unwrap();
        let cluster =
            Arc::new(crate::cluster::ClusterManager::new(test_slurm_config(), dir.path()).unwrap());
        place(&cluster, 82, &["n1"], 1);
        fail_and_requeue(&cluster, 82);

        assert!(is_reclaimable(&cluster, "n2", &report_run(82, 1)));
        assert!(
            !is_reclaimable(&cluster, "n2", &report_run(82, 2)),
            "a run the controller has not applied yet must not be killed"
        );
    }

    /// A lagging controller must not end a newer run because it still sees the job's
    /// last run as over or as running on another node.
    #[tokio::test]
    async fn no_arm_reclaims_a_run_newer_than_the_controller_knows() {
        use crate::raft::StateMachineApply;
        use spur_core::wal::WalOperation;

        let dir = tempfile::TempDir::new().unwrap();
        let cluster =
            Arc::new(crate::cluster::ClusterManager::new(test_slurm_config(), dir.path()).unwrap());
        place(&cluster, 83, &["n1"], 1);
        place(&cluster, 84, &["n2"], 1);
        for job in [83, 84] {
            cluster.apply_operation(&WalOperation::job_state_change(
                job,
                JobState::Pending,
                JobState::Running,
            ));
        }
        cluster.apply_operation(&WalOperation::job_state_change(
            83,
            JobState::Running,
            JobState::NodeFail,
        ));

        assert!(is_reclaimable(&cluster, "n1", &report_run(83, 1)));
        assert!(
            !is_reclaimable(&cluster, "n1", &report_run(83, 2)),
            "a terminal job's newer run is one this controller has not applied yet"
        );
        assert!(is_reclaimable(&cluster, "n1", &report_run(84, 1)));
        assert!(
            !is_reclaimable(&cluster, "n1", &report_run(84, 2)),
            "a newer run than the one placed on n2 is not stale on n1"
        );

        place(&cluster, 87, &["n1"], 1);
        cluster.apply_operation(&WalOperation::job_state_change(
            87,
            JobState::Pending,
            JobState::Running,
        ));
        cluster.apply_operation(&WalOperation::JobCancelSignaled {
            job_id: 87,
            at: Utc::now() - chrono::Duration::seconds(300),
            cancel: None,
        });
        assert!(is_reclaimable(&cluster, "n1", &report_run(87, 1)));
        assert!(
            !is_reclaimable(&cluster, "n1", &report_run(87, 2)),
            "a long-ago cancel does not make a run the controller has not seen stale"
        );
    }

    /// A lagging controller that has not applied a job's first placement must not end
    /// that first run because the job still looks queued to it.
    #[tokio::test]
    async fn stale_reported_jobs_spares_the_first_run_of_a_job_never_placed_here() {
        use crate::raft::StateMachineApply;
        use spur_core::job::JobSpec;
        use spur_core::wal::WalOperation;

        let dir = tempfile::TempDir::new().unwrap();
        let cluster =
            Arc::new(crate::cluster::ClusterManager::new(test_slurm_config(), dir.path()).unwrap());
        cluster.apply_operation(&WalOperation::JobSubmit {
            job_id: 85,
            spec: Box::new(JobSpec {
                name: "queued".into(),
                user: "alice".into(),
                num_nodes: 1,
                num_tasks: 1,
                cpus_per_task: 1,
                work_dir: "/tmp".into(),
                ..Default::default()
            }),
        });

        assert!(!is_reclaimable(&cluster, "n1", &report_run(85, 1)));
    }

    /// GATE: `auth.jwt_key` is captured at startup and must NOT change on
    /// `reconfigure`. Swapping it live would instantly invalidate every
    /// outstanding node token. This drives the real capture path
    /// (`resolve_startup_jwt_key`) and the real `reconfigure`, then proves the
    /// running controller still verifies a token minted with the startup key.
    #[tokio::test]
    async fn reconfigure_does_not_adopt_new_jwt_key() {
        use spur_core::admission::{generate_node_token, verify_node_token};

        let dir = tempfile::TempDir::new().unwrap();
        let conf_path = dir.path().join("spur.conf");
        std::fs::write(
            &conf_path,
            "cluster_name = \"test\"\n[auth]\nplugin = \"jwt\"\njwt_key = \"old-secret\"\n",
        )
        .unwrap();

        let config = spur_core::config::SlurmConfig::load_from_file(&conf_path).unwrap();
        let cluster = Arc::new(
            ClusterManager::new_with_config_path(config, dir.path(), Some(conf_path.clone()))
                .unwrap(),
        );
        let handle = crate::raft::start_raft(1, &["[::1]:0".into()], dir.path(), cluster.clone())
            .await
            .unwrap();
        handle
            .raft
            .wait(Some(std::time::Duration::from_secs(5)))
            .metrics(|m| m.current_leader == Some(1), "leader elected")
            .await
            .unwrap();
        cluster.set_raft(handle.raft);

        // The controller captures the signing key exactly here, at startup.
        let startup_key = resolve_startup_jwt_key(&cluster.config()).unwrap();
        assert_eq!(startup_key, "old-secret");
        let token = generate_node_token("node-1", startup_key.as_bytes()).unwrap();

        // Operator edits jwt_key and reconfigures.
        std::fs::write(
            &conf_path,
            "cluster_name = \"test\"\n[auth]\nplugin = \"jwt\"\njwt_key = \"new-secret\"\n",
        )
        .unwrap();
        let reloading = cluster.clone();
        tokio::task::spawn_blocking(move || reloading.reconfigure())
            .await
            .unwrap()
            .unwrap();

        // The live config reflects the new key (proving reconfigure did swap
        // config)...
        assert_eq!(
            cluster.config().auth.jwt_key.as_deref(),
            Some("new-secret"),
            "reconfigure must swap the live config"
        );
        // ...but the controller's captured key is unchanged, so tokens minted
        // with the startup key still verify. A live-reloaded key would reject
        // this token.
        assert_eq!(startup_key, "old-secret", "captured key must not change");
        assert!(
            verify_node_token(&token, startup_key.as_bytes()).is_ok(),
            "outstanding node token must still verify against the startup key"
        );
        assert!(
            verify_node_token(&token, b"new-secret").is_err(),
            "sanity: the token would fail under the new key (proving the key matters)"
        );
    }

    #[test]
    fn submit_rpc_status_maps_internal() {
        use crate::cluster::SubmitError;

        let status = submit_rpc_status(SubmitError::internal("raft propose failed"));
        assert_eq!(status.code(), Code::Internal);
    }

    fn step_test_config() -> spur_core::config::SlurmConfig {
        spur_core::config::SlurmConfig::load_from_str(
            "cluster_name = \"test\"\n\
             [controller]\nfirst_job_id = 1\n\
             [[partitions]]\nname = \"default\"\ndefault = true\nnodes = \"ALL\"\n",
        )
        .unwrap()
    }

    async fn test_service(dir: &tempfile::TempDir) -> ControllerService {
        test_service_with(dir, step_test_config()).await
    }

    fn k0s_test_config() -> spur_core::config::SlurmConfig {
        let mut config = step_test_config();
        config.cluster.enabled = true;
        config
    }

    /// A controller started with `[cluster] enabled`, so its k0s reconcile loop runs.
    async fn k0s_test_service(dir: &tempfile::TempDir) -> ControllerService {
        test_service_with(dir, k0s_test_config()).await
    }

    /// `test_service` with an explicit config, so a test can exercise a config-gated code path
    /// (e.g. `[cluster] allow_admin_kubeconfig`).
    async fn test_service_with(
        dir: &tempfile::TempDir,
        config: spur_core::config::SlurmConfig,
    ) -> ControllerService {
        test_service_with_config_path(dir, config, None).await
    }

    async fn test_service_with_config_path(
        dir: &tempfile::TempDir,
        config: spur_core::config::SlurmConfig,
        config_path: Option<std::path::PathBuf>,
    ) -> ControllerService {
        use crate::cluster::ClusterManager;
        let cluster = std::sync::Arc::new(
            ClusterManager::new_with_config_path(config, dir.path(), config_path).unwrap(),
        );
        test_service_over(dir, cluster).await
    }

    async fn test_service_over(
        dir: &tempfile::TempDir,
        cluster: Arc<crate::cluster::ClusterManager>,
    ) -> ControllerService {
        test_service_with_applier(dir, cluster.clone(), cluster).await
    }

    async fn test_service_with_applier(
        dir: &tempfile::TempDir,
        cluster: Arc<crate::cluster::ClusterManager>,
        applier: Arc<dyn crate::raft::StateMachineApply>,
    ) -> ControllerService {
        let handle = crate::raft::start_raft(1, &["[::1]:0".into()], dir.path(), applier)
            .await
            .unwrap();
        handle
            .raft
            .wait(Some(std::time::Duration::from_secs(5)))
            .metrics(|m| m.current_leader == Some(1), "leader elected")
            .await
            .unwrap();
        cluster.set_raft(handle.raft.clone());
        let raft = std::sync::Arc::new(handle);
        // Derived the way `serve` derives them, so a test cannot assert about a
        // key/mode pairing that the config it was built from would never produce.
        let jwt_key = resolve_startup_jwt_key(&cluster.config()).expect("resolve signing key");
        let node_identity_key_configured = cluster.config().auth.has_jwt_key();
        ControllerService {
            cluster,
            raft: raft.clone(),
            leader_proxy: LeaderProxy::new(raft),
            rpc_stats: std::sync::Arc::new(RpcStatsCollector::new()),
            sched_stats: std::sync::Arc::new(SchedStatsCollector::new("backfill")),
            control_plane_replicas: 1,
            jwt_key,
            node_identity_key_configured,
            incomplete_stepd_recoveries: Arc::new(Mutex::new(HashMap::new())),
            auth_audience: String::new(),
            auth_epoch: 0,
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn preemption_diagnostics_report_cluster_totals_and_reset_preserves_totals() {
        use crate::raft::StateMachineApply;
        for category in ["jobs", "usage"] {
            let dir = tempfile::tempdir().expect("temporary state");
            let mut config = step_test_config();
            config.auth.private_data = test_support::test_slurm_config_private(&[category])
                .auth
                .private_data;
            let service = test_service_with(&dir, config).await;
            service.cluster.restore_from_snapshot(br#"{"jobs":[],"nodes":[],"reservations":[],"steps":[],"license_pool":{},"preemption_usage":{"cluster":{"used":2}}}"#).expect("usage fixture");
            let mut request = Request::new(());
            request
                .extensions_mut()
                .insert(test_support::viewer("alice", false));
            let stats = service
                .get_sched_stats(request)
                .await
                .expect("stats")
                .into_inner();
            assert_eq!(stats.preemption_usage.expect("totals").used, 2);
            let mut reset = Request::new(());
            reset
                .extensions_mut()
                .insert(test_support::viewer("admin", true));
            service.reset_diag_stats(reset).await.expect("reset");
            assert_eq!(service.cluster.preemption_usage().used, 2);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ping_advertises_step_resources() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        let resp = svc.ping(Request::new(())).await.unwrap().into_inner();
        assert_eq!(
            resp.capabilities,
            vec![
                spur_core::node::CAP_STEP_RESOURCES.to_string(),
                spur_core::node::CAP_PER_GPU_OPTIONS.to_string(),
                spur_core::node::CAP_RESERVATION_PARTITION.to_string(),
                spur_core::node::CAP_K8S_JOB_CLUSTER.to_string(),
            ]
        );
    }

    // Ping carries the configured cluster name so `scontrol show config` can
    // report it without reading the login node's local config.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ping_reports_configured_cluster_name() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        let resp = svc.ping(Request::new(())).await.unwrap().into_inner();
        assert_eq!(resp.cluster_name, "test");
        assert!(
            resp.auth_audience.is_empty(),
            "jwt-plugin tests advertise no native audience"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ping_reports_the_effective_kill_waits() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut config = step_test_config();
        config.scheduler.kill_wait_secs = 2;
        config.scheduler.timeout_kill_wait_secs = 45;
        let svc = test_service_with(&dir, config).await;
        let resp = svc.ping(Request::new(())).await.unwrap().into_inner();
        assert_eq!(
            resp.kill_wait_secs,
            Some(spur_core::config::MIN_EFFECTIVE_KILL_WAIT_SECS)
        );
        assert_eq!(resp.timeout_kill_wait_secs, Some(45));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ping_reports_native_auth_handshake() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut svc = test_service(&dir).await;
        svc.auth_audience = "spur/test/controller/ctld".into();
        svc.auth_epoch = 42;
        let resp = svc.ping(Request::new(())).await.unwrap().into_inner();
        assert_eq!(resp.auth_audience, "spur/test/controller/ctld");
        assert_eq!(resp.auth_epoch, 42);
    }

    /// A service with a configured node-identity signing key, for stepd
    /// recovery tests — `test_service` deliberately leaves this unset.
    async fn test_service_with_node_identity(dir: &tempfile::TempDir) -> ControllerService {
        let mut config = step_test_config();
        config.auth.jwt_key = Some("test-node-identity-key".into());
        test_service_with(dir, config).await
    }

    fn stepd_recovery_request(
        svc: &ControllerService,
        hostname: &str,
        job_id: u32,
        run_attempt: u32,
        stale_descriptor: bool,
    ) -> StepdRecoveryRequest {
        StepdRecoveryRequest {
            hostname: hostname.into(),
            job_id,
            run_attempt,
            node_token: spur_core::admission::generate_node_token(hostname, svc.jwt_key.as_bytes())
                .expect("node token"),
            stale_descriptor,
            step_id: spur_core::step::STEP_BATCH,
        }
    }

    type CancelLog = Arc<std::sync::Mutex<Vec<AgentCancelJobRequest>>>;
    type ExecLog = Arc<std::sync::Mutex<Vec<spur_proto::proto::ExecInJobRequest>>>;
    type CommandLog = Arc<std::sync::Mutex<Vec<spur_proto::proto::RunCommandRequest>>>;
    type StepCancelLog = Arc<std::sync::Mutex<Vec<spur_proto::proto::CancelStepRequest>>>;
    type ClaimLog = Arc<std::sync::Mutex<Vec<spur_proto::proto::ClaimStepRequest>>>;

    struct ProbeAgent {
        active: bool,
        step_response: Option<Result<spur_proto::proto::RunCommandResponse, Status>>,
        step_started: Option<Arc<tokio::sync::Notify>>,
        /// Cancels this agent was sent, for tests that assert on them.
        cancelled: Option<CancelLog>,
        /// Execs this agent was sent, for tests that assert on them.
        execs: Option<ExecLog>,
        /// Step commands this agent was sent, and what it answers them with.
        commands: Option<CommandLog>,
        command_response: Option<Result<spur_proto::proto::RunCommandResponse, Status>>,
        /// `CancelStep` requests this agent was sent, for tests that assert a
        /// busy refusal sends none.
        step_cancels: Option<StepCancelLog>,
        /// `ClaimStep` requests this agent was sent.
        claims: Option<ClaimLog>,
        /// What `claim_step` answers with; defaults to `Ok(())` when `None`.
        claim_response: Option<Result<(), Status>>,
        /// Runs synchronously inside `claim_step`, before `claim_response` is
        /// returned — for a test simulating the step ending while claiming.
        on_claim: Option<Arc<dyn Fn() + Send + Sync>>,
        /// Blocks `run_command` until this agent's `cancel_step` is called —
        /// for a test racing a sibling node's lost claim against this node's
        /// dispatch.
        block_on_cancel: Option<Arc<tokio::sync::Notify>>,
        /// Blocks a non-release `claim_step` until notified — for a test
        /// that drops the `run_step` future mid-claim.
        block_on_claim: Option<Arc<tokio::sync::Notify>>,
        /// Notified once this agent answers a release (`release: true`)
        /// `claim_step` call — for a test synchronizing on the guard's
        /// spawned release RPC instead of polling.
        release_seen: Option<Arc<tokio::sync::Notify>>,
    }

    #[tonic::async_trait]
    impl spur_proto::proto::slurm_agent_server::SlurmAgent for ProbeAgent {
        type StreamJobOutputStream =
            tonic::codegen::BoxStream<spur_proto::proto::StreamJobOutputChunk>;
        type InteractiveSessionStream =
            tonic::codegen::BoxStream<spur_proto::proto::InteractiveOutput>;

        async fn launch_job(
            &self,
            _request: Request<spur_proto::proto::LaunchJobRequest>,
        ) -> Result<Response<spur_proto::proto::LaunchJobResponse>, Status> {
            Err(Status::unimplemented("not used in tests"))
        }
        async fn ping(
            &self,
            _request: Request<()>,
        ) -> Result<Response<spur_proto::proto::PingResponse>, Status> {
            Ok(Response::new(spur_proto::proto::PingResponse::default()))
        }
        async fn start_job(
            &self,
            _request: tonic::Request<spur_proto::proto::AgentStartJobRequest>,
        ) -> Result<tonic::Response<()>, tonic::Status> {
            Ok(tonic::Response::new(()))
        }

        async fn await_step(
            &self,
            _request: Request<spur_proto::proto::AwaitStepRequest>,
        ) -> Result<Response<spur_proto::proto::RunCommandResponse>, Status> {
            if let Some(started) = &self.step_started {
                started.notify_one();
                return std::future::pending().await;
            }
            self.step_response
                .clone()
                .unwrap_or_else(|| Err(Status::unimplemented("not used in tests")))
                .map(Response::new)
        }
        async fn prepare_pmix(
            &self,
            _request: Request<spur_proto::proto::PreparePmixRequest>,
        ) -> Result<Response<spur_proto::proto::PreparePmixResponse>, Status> {
            Err(Status::unimplemented("not used in tests"))
        }
        async fn release_pmix(
            &self,
            _request: Request<spur_proto::proto::ReleasePmixRequest>,
        ) -> Result<Response<spur_proto::proto::ReleasePmixResponse>, Status> {
            Err(Status::unimplemented("not used in tests"))
        }
        async fn signal_job(
            &self,
            _request: Request<spur_proto::proto::AgentSignalJobRequest>,
        ) -> Result<Response<()>, Status> {
            Ok(Response::new(()))
        }
        async fn cancel_job(
            &self,
            request: Request<AgentCancelJobRequest>,
        ) -> Result<Response<()>, Status> {
            if let Some(cancelled) = &self.cancelled {
                cancelled.lock().unwrap().push(request.into_inner());
            }
            Ok(Response::new(()))
        }
        async fn suspend_job(
            &self,
            _request: Request<spur_proto::proto::AgentSuspendJobRequest>,
        ) -> Result<Response<()>, Status> {
            Err(Status::unimplemented("not used in tests"))
        }
        async fn get_node_resources(
            &self,
            _request: Request<()>,
        ) -> Result<Response<spur_proto::proto::NodeResourcesResponse>, Status> {
            Err(Status::unimplemented("not used in tests"))
        }
        async fn probe_stepd(
            &self,
            _request: Request<StepdProbeRequest>,
        ) -> Result<Response<StepdProbeResponse>, Status> {
            Ok(Response::new(StepdProbeResponse {
                active: self.active,
            }))
        }
        async fn exec_in_job(
            &self,
            request: Request<spur_proto::proto::ExecInJobRequest>,
        ) -> Result<Response<spur_proto::proto::ExecInJobResponse>, Status> {
            if let Some(execs) = &self.execs {
                execs.lock().unwrap().push(request.into_inner());
            }
            Ok(Response::new(spur_proto::proto::ExecInJobResponse {
                success: true,
                ..Default::default()
            }))
        }
        async fn run_command(
            &self,
            request: Request<spur_proto::proto::RunCommandRequest>,
        ) -> Result<Response<spur_proto::proto::RunCommandResponse>, Status> {
            if let Some(log) = &self.commands {
                log.lock().expect("command log").push(request.into_inner());
            }
            if let Some(notify) = &self.block_on_cancel {
                notify.notified().await;
            }
            match &self.command_response {
                Some(response) => response.clone().map(Response::new),
                None => Err(Status::unimplemented("not used in tests")),
            }
        }
        async fn cancel_step(
            &self,
            request: Request<spur_proto::proto::CancelStepRequest>,
        ) -> Result<Response<()>, Status> {
            if let Some(log) = &self.step_cancels {
                log.lock().unwrap().push(request.into_inner());
            }
            if let Some(notify) = &self.block_on_cancel {
                notify.notify_one();
            }
            Ok(Response::new(()))
        }
        async fn claim_step(
            &self,
            request: Request<spur_proto::proto::ClaimStepRequest>,
        ) -> Result<Response<()>, Status> {
            let req = request.into_inner();
            let is_release = req.release;
            if let Some(log) = &self.claims {
                log.lock().unwrap().push(req);
            }
            if let Some(hook) = &self.on_claim {
                hook();
            }
            if is_release {
                if let Some(notify) = &self.release_seen {
                    notify.notify_one();
                }
            } else if let Some(notify) = &self.block_on_claim {
                notify.notified().await;
            }
            match &self.claim_response {
                Some(response) => response.clone().map(Response::new),
                None => Ok(Response::new(())),
            }
        }
        async fn register_job_allocation(
            &self,
            _request: Request<spur_proto::proto::RegisterJobAllocationRequest>,
        ) -> Result<Response<spur_proto::proto::RegisterJobAllocationResponse>, Status> {
            Err(Status::unimplemented("not used in tests"))
        }
        async fn stream_job_output(
            &self,
            _request: Request<spur_proto::proto::StreamJobOutputRequest>,
        ) -> Result<Response<Self::StreamJobOutputStream>, Status> {
            Err(Status::unimplemented("not used in tests"))
        }
        async fn interactive_session(
            &self,
            _request: Request<tonic::Streaming<spur_proto::proto::InteractiveInput>>,
        ) -> Result<Response<Self::InteractiveSessionStream>, Status> {
            Err(Status::unimplemented("not used in tests"))
        }
        async fn start_cluster_component(
            &self,
            _request: Request<spur_proto::proto::StartClusterComponentRequest>,
        ) -> Result<Response<spur_proto::proto::StartClusterComponentResponse>, Status> {
            Err(Status::unimplemented("not used in tests"))
        }
        async fn stop_cluster_component(
            &self,
            _request: Request<spur_proto::proto::StopClusterComponentRequest>,
        ) -> Result<Response<spur_proto::proto::StopClusterComponentResponse>, Status> {
            Err(Status::unimplemented("not used in tests"))
        }
        async fn get_cluster_component_status(
            &self,
            _request: Request<spur_proto::proto::GetClusterComponentStatusRequest>,
        ) -> Result<Response<spur_proto::proto::GetClusterComponentStatusResponse>, Status>
        {
            Err(Status::unimplemented("not used in tests"))
        }
        async fn install_k8s_kubeconfig(
            &self,
            _request: Request<spur_proto::proto::InstallK8sKubeconfigRequest>,
        ) -> Result<Response<spur_proto::proto::InstallK8sKubeconfigResponse>, Status> {
            Err(Status::unimplemented("not used in tests"))
        }
        async fn create_k0s_join_token(
            &self,
            _request: Request<spur_proto::proto::CreateK0sJoinTokenRequest>,
        ) -> Result<Response<spur_proto::proto::CreateK0sJoinTokenResponse>, Status> {
            Err(Status::unimplemented("not used in tests"))
        }
        async fn drain_k8s_node(
            &self,
            _request: Request<spur_proto::proto::DrainK8sNodeRequest>,
        ) -> Result<Response<spur_proto::proto::DrainK8sNodeResponse>, Status> {
            Err(Status::unimplemented("not used in tests"))
        }
        async fn delete_k8s_node(
            &self,
            _request: Request<spur_proto::proto::DeleteK8sNodeRequest>,
        ) -> Result<Response<spur_proto::proto::DeleteK8sNodeResponse>, Status> {
            Err(Status::unimplemented("not used in tests"))
        }
        async fn list_k8s_nodes(
            &self,
            _request: Request<spur_proto::proto::ListK8sNodesRequest>,
        ) -> Result<Response<spur_proto::proto::ListK8sNodesResponse>, Status> {
            Err(Status::unimplemented("not used in tests"))
        }
        async fn get_kubeconfig(
            &self,
            _request: Request<spur_proto::proto::GetKubeconfigRequest>,
        ) -> Result<Response<spur_proto::proto::GetKubeconfigResponse>, Status> {
            Err(Status::unimplemented("not used in tests"))
        }
        async fn apply_mesh(
            &self,
            _request: Request<spur_proto::proto::MeshMembership>,
        ) -> Result<Response<spur_proto::proto::ApplyMeshResponse>, Status> {
            Err(Status::unimplemented("not used in tests"))
        }
    }

    /// Spawn a real `ProbeAgent` gRPC server on an OS-assigned localhost port.
    async fn spawn_probe_agent(active: bool) -> std::net::SocketAddr {
        spawn_probe_agent_with_step_response(active, None).await
    }

    async fn spawn_probe_agent_with_step_response(
        active: bool,
        step_response: Option<Result<spur_proto::proto::RunCommandResponse, Status>>,
    ) -> std::net::SocketAddr {
        spawn_probe_agent_server(ProbeAgent {
            active,
            step_response,
            step_started: None,
            cancelled: None,
            execs: None,
            commands: None,
            command_response: None,
            step_cancels: None,
            claims: None,
            claim_response: None,
            on_claim: None,
            block_on_cancel: None,
            block_on_claim: None,
            release_seen: None,
        })
        .await
    }

    /// A probe agent that records the cancels it is sent.
    async fn spawn_cancel_recording_agent() -> (std::net::SocketAddr, CancelLog) {
        let cancelled = Arc::new(std::sync::Mutex::new(Vec::new()));
        let addr = spawn_probe_agent_server(ProbeAgent {
            active: false,
            step_response: None,
            step_started: None,
            cancelled: Some(cancelled.clone()),
            execs: None,
            commands: None,
            command_response: None,
            step_cancels: None,
            claims: None,
            claim_response: None,
            on_claim: None,
            block_on_cancel: None,
            block_on_claim: None,
            release_seen: None,
        })
        .await;
        (addr, cancelled)
    }

    /// A probe agent that records the execs it is sent.
    async fn spawn_exec_recording_agent() -> (std::net::SocketAddr, ExecLog) {
        let execs = Arc::new(std::sync::Mutex::new(Vec::new()));
        let addr = spawn_probe_agent_server(ProbeAgent {
            active: false,
            step_response: None,
            step_started: None,
            cancelled: None,
            execs: Some(execs.clone()),
            commands: None,
            command_response: None,
            step_cancels: None,
            claims: None,
            claim_response: None,
            on_claim: None,
            block_on_cancel: None,
            block_on_claim: None,
            release_seen: None,
        })
        .await;
        (addr, execs)
    }

    async fn spawn_probe_agent_server(agent: ProbeAgent) -> std::net::SocketAddr {
        let incoming =
            tonic::transport::server::TcpIncoming::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = incoming.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = tonic::transport::Server::builder()
                .add_service(spur_proto::agent_server(agent))
                .serve_with_incoming(incoming)
                .await;
        });
        addr
    }

    /// A controller stub that answers `Ping` with a configurable capability
    /// list and refuses every other RPC; a stand-in for "the leader" when only
    /// its advertised capabilities matter to the test.
    struct ProbeController {
        capabilities: Vec<String>,
        /// Set from inside `ping` when the request arrives already marked
        /// forwarded, so a test can confirm the probe used the loop-breaker.
        forwarded_header_seen: Option<Arc<std::sync::atomic::AtomicBool>>,
    }

    #[tonic::async_trait]
    impl spur_proto::proto::slurm_controller_server::SlurmController for ProbeController {
        async fn submit_job(
            &self,
            _request: Request<SubmitJobRequest>,
        ) -> Result<Response<SubmitJobResponse>, Status> {
            Err(Status::unimplemented("not used in tests"))
        }
        async fn get_jobs(
            &self,
            _request: Request<GetJobsRequest>,
        ) -> Result<Response<GetJobsResponse>, Status> {
            Ok(Response::new(GetJobsResponse::default()))
        }
        async fn get_job(
            &self,
            _request: Request<GetJobRequest>,
        ) -> Result<Response<JobInfo>, Status> {
            Err(Status::unimplemented("not used in tests"))
        }
        async fn cancel_job(
            &self,
            _request: Request<CancelJobRequest>,
        ) -> Result<Response<()>, Status> {
            Err(Status::unimplemented("not used in tests"))
        }
        async fn complete_job(
            &self,
            _request: Request<CompleteJobRequest>,
        ) -> Result<Response<()>, Status> {
            Err(Status::unimplemented("not used in tests"))
        }
        async fn job_keepalive(
            &self,
            _request: Request<JobKeepaliveRequest>,
        ) -> Result<Response<JobKeepaliveResponse>, Status> {
            Err(Status::unimplemented("not used in tests"))
        }
        async fn suspend_job(
            &self,
            _request: Request<SuspendJobRequest>,
        ) -> Result<Response<()>, Status> {
            Err(Status::unimplemented("not used in tests"))
        }
        async fn resume_job(
            &self,
            _request: Request<ResumeJobRequest>,
        ) -> Result<Response<()>, Status> {
            Err(Status::unimplemented("not used in tests"))
        }
        async fn update_job(
            &self,
            _request: Request<UpdateJobRequest>,
        ) -> Result<Response<()>, Status> {
            Err(Status::unimplemented("not used in tests"))
        }
        async fn requeue_job(
            &self,
            _request: Request<RequeueJobRequest>,
        ) -> Result<Response<RequeueJobResponse>, Status> {
            Err(Status::unimplemented("not used in tests"))
        }
        async fn get_nodes(
            &self,
            _request: Request<GetNodesRequest>,
        ) -> Result<Response<GetNodesResponse>, Status> {
            Err(Status::unimplemented("not used in tests"))
        }
        async fn get_fabric_topology(
            &self,
            _request: Request<()>,
        ) -> Result<Response<GetFabricTopologyResponse>, Status> {
            Err(Status::unimplemented("not used in tests"))
        }
        async fn validate_block_file(
            &self,
            _request: Request<ValidateBlockFileRequest>,
        ) -> Result<Response<GetFabricTopologyResponse>, Status> {
            Err(Status::unimplemented("not used in tests"))
        }
        async fn get_node(
            &self,
            _request: Request<GetNodeRequest>,
        ) -> Result<Response<NodeInfo>, Status> {
            Err(Status::unimplemented("not used in tests"))
        }
        async fn update_node(
            &self,
            _request: Request<UpdateNodeRequest>,
        ) -> Result<Response<()>, Status> {
            Err(Status::unimplemented("not used in tests"))
        }
        async fn drain_node(
            &self,
            _request: Request<DrainNodeRequest>,
        ) -> Result<Response<DrainNodeResponse>, Status> {
            Err(Status::unimplemented("not used in tests"))
        }
        async fn deregister_node(
            &self,
            _request: Request<DeregisterNodeRequest>,
        ) -> Result<Response<DeregisterNodeResponse>, Status> {
            Err(Status::unimplemented("not used in tests"))
        }
        async fn deregister_agent(
            &self,
            _request: Request<DeregisterAgentRequest>,
        ) -> Result<Response<()>, Status> {
            Err(Status::unimplemented("not used in tests"))
        }
        async fn get_partitions(
            &self,
            _request: Request<GetPartitionsRequest>,
        ) -> Result<Response<GetPartitionsResponse>, Status> {
            Err(Status::unimplemented("not used in tests"))
        }
        async fn get_job_steps(
            &self,
            _request: Request<GetJobStepsRequest>,
        ) -> Result<Response<GetJobStepsResponse>, Status> {
            Err(Status::unimplemented("not used in tests"))
        }
        async fn create_job_step(
            &self,
            _request: Request<CreateJobStepRequest>,
        ) -> Result<Response<CreateJobStepResponse>, Status> {
            Err(Status::unimplemented("not used in tests"))
        }
        async fn complete_job_step(
            &self,
            _request: Request<CompleteJobStepRequest>,
        ) -> Result<Response<()>, Status> {
            Err(Status::unimplemented("not used in tests"))
        }
        async fn ping(&self, request: Request<()>) -> Result<Response<PingResponse>, Status> {
            if let Some(seen) = &self.forwarded_header_seen {
                seen.store(
                    request.metadata().get(FORWARDED_HEADER).is_some(),
                    std::sync::atomic::Ordering::SeqCst,
                );
            }
            Ok(Response::new(PingResponse {
                capabilities: self.capabilities.clone(),
                ..Default::default()
            }))
        }
        async fn get_job_metrics(
            &self,
            _request: Request<()>,
        ) -> Result<Response<JobMetrics>, Status> {
            Err(Status::unimplemented("not used in tests"))
        }
        async fn get_node_metrics(
            &self,
            _request: Request<()>,
        ) -> Result<Response<NodeMetrics>, Status> {
            Err(Status::unimplemented("not used in tests"))
        }
        async fn get_rpc_stats(&self, _request: Request<()>) -> Result<Response<RpcStats>, Status> {
            Err(Status::unimplemented("not used in tests"))
        }
        async fn reset_diag_stats(&self, _request: Request<()>) -> Result<Response<()>, Status> {
            Err(Status::unimplemented("not used in tests"))
        }
        async fn get_sched_stats(
            &self,
            _request: Request<()>,
        ) -> Result<Response<SchedStats>, Status> {
            Err(Status::unimplemented("not used in tests"))
        }
        async fn get_assoc_mgr_info(
            &self,
            _request: Request<GetAssocMgrInfoRequest>,
        ) -> Result<Response<GetAssocMgrInfoResponse>, Status> {
            Err(Status::unimplemented("not used in tests"))
        }
        async fn register_agent(
            &self,
            _request: Request<RegisterAgentRequest>,
        ) -> Result<Response<RegisterAgentResponse>, Status> {
            Err(Status::unimplemented("not used in tests"))
        }
        async fn heartbeat(
            &self,
            _request: Request<HeartbeatRequest>,
        ) -> Result<Response<HeartbeatResponse>, Status> {
            Err(Status::unimplemented("not used in tests"))
        }
        async fn report_stepd_recovery(
            &self,
            _request: Request<StepdRecoveryRequest>,
        ) -> Result<Response<StepdRecoveryResponse>, Status> {
            Err(Status::unimplemented("not used in tests"))
        }
        async fn create_token(
            &self,
            _request: Request<CreateTokenRequest>,
        ) -> Result<Response<CreateTokenResponse>, Status> {
            Err(Status::unimplemented("not used in tests"))
        }
        async fn list_tokens(
            &self,
            _request: Request<ListTokensRequest>,
        ) -> Result<Response<ListTokensResponse>, Status> {
            Err(Status::unimplemented("not used in tests"))
        }
        async fn revoke_token(
            &self,
            _request: Request<RevokeTokenRequest>,
        ) -> Result<Response<RevokeTokenResponse>, Status> {
            Err(Status::unimplemented("not used in tests"))
        }
        async fn report_job_status(
            &self,
            _request: Request<ReportJobStatusRequest>,
        ) -> Result<Response<()>, Status> {
            Err(Status::unimplemented("not used in tests"))
        }
        async fn create_partition(
            &self,
            _request: Request<CreatePartitionRequest>,
        ) -> Result<Response<()>, Status> {
            Err(Status::unimplemented("not used in tests"))
        }
        async fn update_partition(
            &self,
            _request: Request<UpdatePartitionRequest>,
        ) -> Result<Response<()>, Status> {
            Err(Status::unimplemented("not used in tests"))
        }
        async fn delete_partition(
            &self,
            _request: Request<DeletePartitionRequest>,
        ) -> Result<Response<()>, Status> {
            Err(Status::unimplemented("not used in tests"))
        }
        async fn reconfigure(&self, _request: Request<()>) -> Result<Response<()>, Status> {
            Err(Status::unimplemented("not used in tests"))
        }
        async fn create_reservation(
            &self,
            _request: Request<CreateReservationRequest>,
        ) -> Result<Response<()>, Status> {
            Err(Status::unimplemented("not used in tests"))
        }
        async fn update_reservation(
            &self,
            _request: Request<UpdateReservationRequest>,
        ) -> Result<Response<()>, Status> {
            Err(Status::unimplemented("not used in tests"))
        }
        async fn delete_reservation(
            &self,
            _request: Request<DeleteReservationRequest>,
        ) -> Result<Response<()>, Status> {
            Err(Status::unimplemented("not used in tests"))
        }
        async fn list_reservations(
            &self,
            _request: Request<ListReservationsRequest>,
        ) -> Result<Response<ListReservationsResponse>, Status> {
            Err(Status::unimplemented("not used in tests"))
        }
        async fn exec_in_job(
            &self,
            _request: Request<ExecInJobRequest>,
        ) -> Result<Response<ExecInJobResponse>, Status> {
            Err(Status::unimplemented("not used in tests"))
        }
        async fn run_step(
            &self,
            _request: Request<RunStepRequest>,
        ) -> Result<Response<RunStepResponse>, Status> {
            Err(Status::unimplemented("not used in tests"))
        }
        async fn cluster_up(
            &self,
            _request: Request<ClusterUpRequest>,
        ) -> Result<Response<ClusterUpResponse>, Status> {
            Err(Status::unimplemented("not used in tests"))
        }
        async fn cluster_down(
            &self,
            _request: Request<ClusterDownRequest>,
        ) -> Result<Response<ClusterDownResponse>, Status> {
            Err(Status::unimplemented("not used in tests"))
        }
        async fn cluster_status(
            &self,
            _request: Request<ClusterStatusRequest>,
        ) -> Result<Response<ClusterStatusResponse>, Status> {
            Err(Status::unimplemented("not used in tests"))
        }
        async fn cluster_kubeconfig(
            &self,
            _request: Request<ClusterKubeconfigRequest>,
        ) -> Result<Response<ClusterKubeconfigResponse>, Status> {
            Err(Status::unimplemented("not used in tests"))
        }
        async fn cluster_add_nodes(
            &self,
            _request: Request<ClusterAddNodesRequest>,
        ) -> Result<Response<ClusterAddNodesResponse>, Status> {
            Err(Status::unimplemented("not used in tests"))
        }
        async fn cluster_remove_nodes(
            &self,
            _request: Request<ClusterRemoveNodesRequest>,
        ) -> Result<Response<ClusterRemoveNodesResponse>, Status> {
            Err(Status::unimplemented("not used in tests"))
        }
        async fn raft_add_learner(
            &self,
            _request: Request<RaftAddLearnerRequest>,
        ) -> Result<Response<()>, Status> {
            Err(Status::unimplemented("not used in tests"))
        }
        async fn raft_promote_voter(
            &self,
            _request: Request<RaftPromoteVoterRequest>,
        ) -> Result<Response<()>, Status> {
            Err(Status::unimplemented("not used in tests"))
        }
        async fn raft_remove_voter(
            &self,
            _request: Request<RaftRemoveVoterRequest>,
        ) -> Result<Response<()>, Status> {
            Err(Status::unimplemented("not used in tests"))
        }
        async fn raft_membership(
            &self,
            _request: Request<RaftMembershipRequest>,
        ) -> Result<Response<RaftMembershipResponse>, Status> {
            Err(Status::unimplemented("not used in tests"))
        }
    }

    async fn spawn_probe_controller_server(capabilities: Vec<String>) -> std::net::SocketAddr {
        spawn_probe_controller_server_with(capabilities, None).await
    }

    async fn spawn_probe_controller_server_with(
        capabilities: Vec<String>,
        forwarded_header_seen: Option<Arc<std::sync::atomic::AtomicBool>>,
    ) -> std::net::SocketAddr {
        let incoming =
            tonic::transport::server::TcpIncoming::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = incoming.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = tonic::transport::Server::builder()
                .add_service(spur_proto::controller_server(ProbeController {
                    capabilities,
                    forwarded_header_seen,
                }))
                .serve_with_incoming(incoming)
                .await;
        });
        addr
    }

    /// A `ControllerService` whose single-node Raft is always its own, stable
    /// leader (no peer exists to contest or destabilize it), with the
    /// `LeaderProxy` pointed at `leader_addr` for that node id. Used to drive
    /// `leader_capabilities()` directly against a real [`ProbeController`]
    /// stub without depending on live multi-node election timing.
    async fn service_with_leader_addr(
        dir: &tempfile::TempDir,
        leader_addr: std::net::SocketAddr,
    ) -> ControllerService {
        let mut svc = test_service(dir).await;
        svc.leader_proxy
            .test_client_addrs
            .insert(svc.raft.node_id, leader_addr.to_string());
        svc
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn leader_capabilities_returns_whatever_the_leader_advertises() {
        let dir = tempfile::TempDir::new().unwrap();
        let stub_addr =
            spawn_probe_controller_server(vec![spur_core::node::CAP_STEP_RESOURCES.to_string()])
                .await;
        let svc = service_with_leader_addr(&dir, stub_addr).await;

        let caps = svc.leader_capabilities().await.unwrap();
        assert_eq!(caps, vec![spur_core::node::CAP_STEP_RESOURCES.to_string()]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn leader_capabilities_marks_its_probe_as_already_forwarded() {
        let dir = tempfile::TempDir::new().unwrap();
        let seen = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stub_addr = spawn_probe_controller_server_with(Vec::new(), Some(seen.clone())).await;
        let svc = service_with_leader_addr(&dir, stub_addr).await;

        svc.leader_capabilities().await.unwrap();
        assert!(
            seen.load(std::sync::atomic::Ordering::SeqCst),
            "the leader-bound probe must carry the loop-breaker header, or a stale \
             cached \"leader\" that has since lost the role would chase its own leader"
        );
    }

    /// Fills a listener's one-connection accept backlog with two peers that are never
    /// accepted, so the kernel silently drops the SYN for any further connect attempt
    /// instead of answering or refusing it. This reproduces, deterministically and on
    /// loopback only (no dependency on external network routing), the TCP-level hang
    /// that `Endpoint::connect_timeout` exists to bound. The returned streams must be
    /// held for the caller's whole test, or dropping them frees the backlog slot.
    async fn backlog_saturated_addr() -> (std::net::SocketAddr, Vec<tokio::net::TcpStream>) {
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let listener = socket.listen(1).unwrap();
        let addr = listener.local_addr().unwrap();
        std::mem::forget(listener); // never accept(): nothing ever drains the backlog

        let mut fillers = Vec::new();
        for _ in 0..2 {
            if let Ok(Ok(stream)) = tokio::time::timeout(
                std::time::Duration::from_millis(500),
                tokio::net::TcpStream::connect(addr),
            )
            .await
            {
                fillers.push(stream);
            }
        }
        (addr, fillers)
    }

    /// `service_with_leader_addr`, but the `RaftHandle` reports a `node_id` that
    /// deliberately doesn't match the real elected leader, so `is_leader()` is false
    /// and `ping_capabilities()` takes the leader-probe branch instead of answering
    /// its own capabilities. A single-node test Raft always self-elects, so this is
    /// the only way to exercise the follower path without a slower multi-node cluster.
    /// `current_leader()` reads Raft metrics directly, not `node_id`, so forwarding
    /// still resolves the real elected id.
    async fn follower_service_with_leader_addr(
        dir: &tempfile::TempDir,
        leader_addr: std::net::SocketAddr,
    ) -> ControllerService {
        let mut svc = test_service(dir).await;
        let elected_leader_id = svc.raft.node_id;
        let follower_raft = Arc::new(crate::raft::RaftHandle {
            raft: svc.raft.raft.clone(),
            node_id: elected_leader_id + 1,
            boot_epoch: svc.raft.boot_epoch,
            config: svc.raft.config.clone(),
        });
        svc.leader_proxy = LeaderProxy::new(follower_raft.clone());
        svc.leader_proxy
            .test_client_addrs
            .insert(elected_leader_id, leader_addr.to_string());
        svc.raft = follower_raft;
        svc
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_follower_refuses_authority_when_the_leader_reply_lacks_it() {
        let dir = tempfile::TempDir::new().unwrap();
        let stub_addr = spawn_probe_controller_server(Vec::new()).await;
        let svc = follower_service_with_leader_addr(&dir, stub_addr).await;
        let mut request = Request::new(GetJobsRequest {
            job_ids: vec![1],
            require_authoritative: true,
            ..Default::default()
        });
        request
            .extensions_mut()
            .insert(spur_core::native_peer::RpcPath(
                "/slurm.SlurmController/GetJobs".into(),
            ));
        let status = svc.get_jobs(request).await.unwrap_err();
        assert_eq!(status.code(), tonic::Code::FailedPrecondition, "{status}");
        assert!(
            status.message().contains("did not establish authoritative"),
            "{status}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn leader_capabilities_is_bounded_when_the_leader_is_unreachable() {
        let dir = tempfile::TempDir::new().unwrap();
        let (addr, _fillers) = backlog_saturated_addr().await;
        let svc = follower_service_with_leader_addr(&dir, addr).await;

        let bound =
            std::time::Duration::from_secs(spur_core::config::LEADER_CAPABILITY_PROBE_TIMEOUT_SECS);
        let started = std::time::Instant::now();
        // The regression here is an unbounded hang, not a slow CI box, so the guard is
        // generous relative to `bound`; only an actual hang trips it, not scheduling noise.
        let err = tokio::time::timeout(bound * 10, svc.leader_capabilities())
            .await
            .expect("leader_capabilities() must not hang past its own probe bound")
            .expect_err("an unreachable leader must not report capabilities");
        assert!(
            started.elapsed() < bound + std::time::Duration::from_secs(2),
            "leader_capabilities() took {:?}, well past its {:?} bound (err: {err})",
            started.elapsed(),
            bound
        );

        let caps = svc.ping_capabilities(&Request::new(())).await;
        assert!(
            caps.is_empty(),
            "ping must advertise no capabilities when the leader is unreachable"
        );
    }

    #[test]
    fn narrow_to_leader_capabilities_keeps_only_what_the_leader_also_has() {
        let own = vec![
            spur_core::node::CAP_STEP_RESOURCES.to_string(),
            spur_core::node::CAP_PER_GPU_OPTIONS.to_string(),
        ];
        assert_eq!(
            narrow_to_leader_capabilities(own.clone(), &[]),
            Vec::<String>::new(),
            "a leader stub lacking every capability narrows to none"
        );
        assert_eq!(
            narrow_to_leader_capabilities(own.clone(), &own),
            own,
            "a leader with matching capabilities is advertised in full"
        );
        assert_eq!(
            narrow_to_leader_capabilities(
                own.clone(),
                &[spur_core::node::CAP_STEP_RESOURCES.to_string()]
            ),
            vec![spur_core::node::CAP_STEP_RESOURCES.to_string()],
            "only the overlap survives"
        );
    }

    #[test]
    fn the_controller_advertises_the_cluster_job_capability() {
        assert!(ControllerService::own_capabilities()
            .iter()
            .any(|c| c == spur_core::node::CAP_K8S_JOB_CLUSTER));
    }

    /// The write side already fails closed with no leader
    /// (`submit_job_fails_when_no_leader_elected`); `Ping` still answers, but
    /// with no capabilities rather than guessing.
    #[tokio::test]
    async fn ping_advertises_no_capabilities_without_a_leader() {
        let dir = tempfile::TempDir::new().unwrap();
        let cluster =
            Arc::new(crate::cluster::ClusterManager::new(test_slurm_config(), dir.path()).unwrap());
        let svc = no_leader_service(cluster, dir.path()).await;

        let resp = svc.ping(Request::new(())).await.unwrap().into_inner();
        assert!(resp.capabilities.is_empty());
    }

    /// A probe already marked forwarded (this controller's own leader-capability
    /// query landing on a stale cached "leader" that has since lost the role)
    /// must answer its own list rather than chasing a further leader — the same
    /// loop-breaker `is_already_forwarded` uses for mutating RPCs.
    #[tokio::test]
    async fn ping_already_marked_forwarded_answers_its_own_list() {
        let dir = tempfile::TempDir::new().unwrap();
        let cluster =
            Arc::new(crate::cluster::ClusterManager::new(test_slurm_config(), dir.path()).unwrap());
        let svc = no_leader_service(cluster, dir.path()).await;

        let mut req = Request::new(());
        *req.metadata_mut() = ControllerService::forwarded_metadata();
        let resp = svc.ping(req).await.unwrap().into_inner();
        assert_eq!(
            resp.capabilities,
            vec![
                spur_core::node::CAP_STEP_RESOURCES.to_string(),
                spur_core::node::CAP_PER_GPU_OPTIONS.to_string(),
                spur_core::node::CAP_RESERVATION_PARTITION.to_string(),
                spur_core::node::CAP_K8S_JOB_CLUSTER.to_string(),
            ]
        );
    }

    /// A service under token admission, where registration makes a caller prove
    /// an identity rather than merely assert a hostname.
    async fn test_service_with_token_admission(dir: &tempfile::TempDir) -> ControllerService {
        let mut config = step_test_config();
        config.auth.plugin = "jwt".into();
        config.auth.jwt_key = Some("test-node-identity-key".into());
        config.admission.mode = spur_core::config::AdmissionMode::Token;
        test_service_with(dir, config).await
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn register_agent_enforces_node_inventory_in_both_admission_modes() {
        use spur_core::config::AdmissionMode;
        for mode in [AdmissionMode::Open, AdmissionMode::Token] {
            let dir = tempfile::TempDir::new().unwrap();
            let mut config = step_test_config();
            config.admission.mode = mode.clone();
            config.admission.node_names = Some(vec!["n1".into()]);
            let svc = test_service_with(&dir, config).await;
            let join_token = if mode == AdmissionMode::Token {
                svc.cluster.create_token(None).unwrap().1
            } else {
                String::new()
            };
            let rejected = svc
                .register_agent(Request::new(RegisterAgentRequest {
                    hostname: "unlisted".into(),
                    address: "unresolvable.invalid".into(),
                    join_token: join_token.clone(),
                    ..Default::default()
                }))
                .await
                .unwrap_err();
            assert_eq!(rejected.code(), tonic::Code::PermissionDenied);
            assert!(rejected.message().contains("admission.node_names"));
            if mode == AdmissionMode::Token {
                for hostname in ["n1", "unlisted"] {
                    let denied = svc
                        .register_agent(Request::new(RegisterAgentRequest {
                            hostname: hostname.into(),
                            address: "127.0.0.1".into(),
                            ..Default::default()
                        }))
                        .await
                        .unwrap_err();
                    assert_eq!(denied.code(), tonic::Code::Unauthenticated, "{hostname}");
                }
            }
            let response = svc
                .register_agent(Request::new(RegisterAgentRequest {
                    hostname: "n1".into(),
                    address: "127.0.0.1".into(),
                    join_token,
                    ..Default::default()
                }))
                .await
                .unwrap()
                .into_inner();
            assert!(response.accepted);
            assert!(svc.cluster.get_node("n1").is_some());
            assert!(svc.cluster.get_node("unlisted").is_none());
        }
    }

    #[tokio::test]
    async fn concurrent_node_names_registrations_run_off_the_runtime_thread() {
        use spur_core::config::AdmissionMode;

        for mode in [AdmissionMode::Open, AdmissionMode::Token] {
            let dir = tempfile::TempDir::new().unwrap();
            let mut config = step_test_config();
            config.admission.mode = mode.clone();
            config.admission.node_names = Some(vec!["n[1-3]".into()]);
            let svc = test_service_with(&dir, config).await;
            let token = if mode == AdmissionMode::Token {
                let cluster = svc.cluster.clone();
                tokio::task::spawn_blocking(move || cluster.create_token(None).unwrap().1)
                    .await
                    .unwrap()
            } else {
                String::new()
            };
            let register = |hostname: &str| {
                svc.register_agent(Request::new(RegisterAgentRequest {
                    hostname: hostname.into(),
                    address: "127.0.0.1".into(),
                    join_token: token.clone(),
                    ..Default::default()
                }))
            };
            let (first, second, third) =
                tokio::join!(register("n1"), register("n2"), register("n3"));

            for response in [first, second, third] {
                assert!(response.unwrap().into_inner().accepted);
            }
            assert_eq!(svc.cluster.get_nodes().len(), 3);
            for name in ["n1", "n2", "n3"] {
                assert!(svc.cluster.get_node(name).is_some());
            }
        }
    }

    #[tokio::test]
    async fn concurrent_node_names_reconfigures_run_off_the_runtime_thread() {
        use spur_core::config::SlurmConfig;

        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("spur.conf");
        let config_text = |names: &str| {
            format!(
                "cluster_name = 'test'\n[admission]\nnode_names = [{names}]\n\
                 [[partitions]]\nname = 'default'\ndefault = true\nnodes = 'ALL'\n"
            )
        };
        std::fs::write(&path, config_text("'n1', 'n2'")).unwrap();
        let config = SlurmConfig::load_from_file(&path).unwrap();
        let svc = test_service_with_config_path(&dir, config, Some(path.clone())).await;
        for hostname in ["n1", "n2"] {
            assert!(
                svc.register_agent(Request::new(RegisterAgentRequest {
                    hostname: hostname.into(),
                    address: "127.0.0.1".into(),
                    ..Default::default()
                }))
                .await
                .unwrap()
                .into_inner()
                .accepted
            );
        }

        std::fs::write(&path, config_text("'n1'")).unwrap();
        let (first, second, third) = tokio::join!(
            svc.reconfigure(admin_request(())),
            svc.reconfigure(admin_request(())),
            svc.reconfigure(admin_request(())),
        );
        first.unwrap();
        second.unwrap();
        third.unwrap();
        assert_eq!(svc.cluster.get_nodes().len(), 1);
        assert!(svc.cluster.get_node("n1").is_some());
        assert!(svc.cluster.get_node("n2").is_none());
        assert!(svc.cluster.check_node_inventory("n2").is_err());
        assert_eq!(
            svc.cluster.config().admission.node_names,
            Some(vec!["n1".into()])
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reconfigure_reports_node_names_refusals_as_failed_preconditions() {
        use crate::raft::StateMachineApply;
        use spur_core::config::SlurmConfig;
        use spur_core::resource::ResourceAllocations;
        use spur_core::wal::WalOperation;

        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("spur.conf");
        let config_text =
            |names: &str| format!("cluster_name = 'test'\n[admission]\nnode_names = [{names}]\n");
        std::fs::write(&path, config_text("'n1'")).unwrap();
        let config = SlurmConfig::load_from_file(&path).unwrap();
        let svc = test_service_with_config_path(&dir, config, Some(path.clone())).await;
        svc.register_agent(Request::new(RegisterAgentRequest {
            hostname: "n1".into(),
            address: "127.0.0.1".into(),
            ..Default::default()
        }))
        .await
        .unwrap();
        let apply = |op: &WalOperation| {
            <crate::cluster::ClusterManager as StateMachineApply>::apply_operation(
                svc.cluster.as_ref(),
                op,
            )
        };
        apply(&WalOperation::JobSubmit {
            job_id: 42,
            spec: Box::new(spur_core::job::JobSpec::default()),
        });
        assert!(
            apply(&WalOperation::job_start(
                42,
                vec!["n1".into()],
                ResourceAllocations::with_scalar(1, 100),
                [("n1".into(), ResourceAllocations::with_scalar(1, 100))]
                    .into_iter()
                    .collect(),
            ))
            .job_started
        );

        std::fs::write(&path, config_text("")).unwrap();
        let refused = svc.reconfigure(admin_request(())).await.unwrap_err();
        assert_eq!(
            refused.code(),
            tonic::Code::FailedPrecondition,
            "{refused:?}"
        );
        assert!(refused.message().contains("job allocations"));

        std::fs::write(&path, config_text("'node*'")).unwrap();
        let invalid = svc.reconfigure(admin_request(())).await.unwrap_err();
        assert_eq!(invalid.code(), tonic::Code::InvalidArgument, "{invalid:?}");
        assert!(
            invalid.message().contains("admission.node_names"),
            "{invalid:?}"
        );
        assert!(svc.cluster.get_node("n1").is_some());
        assert_eq!(
            svc.cluster.config().admission.node_names,
            Some(vec!["n1".into()])
        );
    }

    // Open admission must not mint an identity for a caller-asserted hostname —
    // otherwise anyone can claim to be any node and fence that node's job.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn validate_admission_mints_no_node_token_under_open_admission() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let svc = test_service_with_node_identity(&dir).await;
        assert_eq!(
            svc.cluster.config().admission.mode,
            spur_core::config::AdmissionMode::Open,
            "fixture assumption: default admission mode is Open"
        );

        let token = svc
            .validate_admission("", "n1")
            .expect("open admission registration is not an error");
        assert!(
            token.is_empty(),
            "a hostname nobody had to prove must not be handed a node credential"
        );
    }

    /// Token admission with no signing key: the join token still gates who may
    /// register, but there is no node credential to issue or to demand.
    async fn test_service_with_keyless_token_admission(
        dir: &tempfile::TempDir,
    ) -> ControllerService {
        let mut config = step_test_config();
        config.admission.mode = spur_core::config::AdmissionMode::Token;
        test_service_with(dir, config).await
    }

    async fn await_registered_node(svc: &ControllerService, name: &str) {
        for _ in 0..200 {
            if svc.cluster.get_node(name).is_some() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        panic!("node {name} never became visible");
    }

    fn agent_registration(instance: &str) -> Request<RegisterAgentRequest> {
        Request::new(RegisterAgentRequest {
            hostname: "n1".into(),
            address: "127.0.0.1".into(),
            port: 6818,
            agent_instance: instance.into(),
            ..Default::default()
        })
    }

    async fn heartbeat_code(svc: &ControllerService, instance: &str) -> Code {
        svc.heartbeat(Request::new(HeartbeatRequest {
            hostname: "n1".into(),
            agent_instance: instance.into(),
            ..Default::default()
        }))
        .await
        .map_or_else(|status| status.code(), |_| Code::Ok)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn deleted_node_answers_its_running_spurd_without_a_reregister_hint() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let svc = test_service(&dir).await;
        svc.register_agent(agent_registration("first"))
            .await
            .expect("first registration");
        await_registered_node(&svc, "n1").await;
        svc.cluster
            .remove_node("n1", false, None)
            .expect("delete n1");

        assert_eq!(
            heartbeat_code(&svc, "first").await,
            Code::FailedPrecondition
        );
        assert_eq!(heartbeat_code(&svc, "second").await, Code::NotFound);
        assert_eq!(heartbeat_code(&svc, "").await, Code::NotFound);
        let refused = svc
            .register_agent(agent_registration("first"))
            .await
            .expect_err("the deleted spurd stays out");
        assert_eq!(refused.code(), Code::FailedPrecondition);
        assert!(svc.cluster.get_node("n1").is_none());

        svc.register_agent(agent_registration("second"))
            .await
            .expect("a restarted spurd is admitted");
        assert_eq!(heartbeat_code(&svc, "second").await, Code::Ok);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn forced_removal_cancels_the_run_on_the_removed_node() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let svc = test_service(&dir).await;
        let (n1, n1_cancelled) = spawn_cancel_recording_agent().await;
        let (n2, n2_cancelled) = spawn_cancel_recording_agent().await;
        let job_id = running_two_node_job(&svc, "srun ./train\n", n1.port(), n2.port()).await;
        let run_attempt = svc.cluster.get_job(job_id).expect("job").run_attempt;

        svc.deregister_node(Request::new(spur_proto::proto::DeregisterNodeRequest {
            name: "n1".into(),
            force: true,
            reason: String::new(),
        }))
        .await
        .expect("forced removal");

        wait_for_cancel(&n1_cancelled, job_id).await;
        wait_for_cancel(&n2_cancelled, job_id).await;
        assert_eq!(n1_cancelled.lock().unwrap()[0].run_attempt, run_attempt);
        assert_eq!(n2_cancelled.lock().unwrap()[0].run_attempt, run_attempt);
        assert!(svc.cluster.get_node("n1").is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_deleted_spurd_heartbeat_kills_the_runs_it_still_reports() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let svc = test_service(&dir).await;
        let (agent, cancelled) = spawn_cancel_recording_agent().await;
        svc.register_agent(Request::new(RegisterAgentRequest {
            hostname: "n1".into(),
            address: "127.0.0.1".into(),
            port: agent.port().into(),
            agent_instance: "first".into(),
            ..Default::default()
        }))
        .await
        .expect("register n1");
        await_registered_node(&svc, "n1").await;
        svc.cluster
            .remove_node("n1", false, None)
            .expect("delete n1");

        let refused = svc
            .heartbeat(Request::new(HeartbeatRequest {
                hostname: "n1".into(),
                agent_instance: "first".into(),
                running_jobs: vec![spur_proto::proto::RunningJobStatus {
                    job_id: 42,
                    run_attempt: 3,
                    ..Default::default()
                }],
                ..Default::default()
            }))
            .await
            .expect_err("n1 was deleted");

        assert_eq!(refused.code(), Code::FailedPrecondition);
        wait_for_cancel(&cancelled, 42).await;
        let cancel = cancelled.lock().unwrap()[0];
        assert_eq!((cancel.run_attempt, cancel.signal), (3, 9));
    }

    // An older spurd sends no instance; it must never be refused, kept out, or killed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_older_spurd_is_always_admitted() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let svc = test_service(&dir).await;
        let (agent, cancelled) = spawn_cancel_recording_agent().await;
        let registration = |instance: &str| {
            Request::new(RegisterAgentRequest {
                hostname: "n1".into(),
                address: "127.0.0.1".into(),
                port: agent.port().into(),
                agent_instance: instance.into(),
                ..Default::default()
            })
        };
        let old_heartbeat = |job_id: u32| {
            Request::new(HeartbeatRequest {
                hostname: "n1".into(),
                running_jobs: (job_id > 0)
                    .then(|| spur_proto::proto::RunningJobStatus {
                        job_id,
                        run_attempt: 3,
                        ..Default::default()
                    })
                    .into_iter()
                    .collect(),
                ..Default::default()
            })
        };
        svc.register_agent(registration("first"))
            .await
            .expect("a current spurd registers");
        await_registered_node(&svc, "n1").await;
        svc.cluster
            .remove_node("n1", false, None)
            .expect("delete n1");

        let unknown = svc
            .heartbeat(old_heartbeat(42))
            .await
            .expect_err("n1 is gone");
        assert_eq!(
            unknown.code(),
            Code::NotFound,
            "an older spurd re-registers on NotFound"
        );
        svc.register_agent(registration(""))
            .await
            .expect("an older spurd is admitted over the keep-out record");
        await_registered_node(&svc, "n1").await;
        let accepted = svc
            .heartbeat(old_heartbeat(0))
            .await
            .expect("its heartbeats are accepted")
            .into_inner();

        assert!(!accepted.reregister);
        assert!(!svc.cluster.is_deleted_agent("n1", "first"));
        assert!(
            !cancelled_jobs(&cancelled).contains(&42),
            "no removed-node kill reaches an older spurd"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn removed_node_kills_are_deduplicated_and_capped() {
        let (agent, cancelled) = spawn_cancel_recording_agent().await;
        let mut runs: Vec<(u32, u32)> = (1..=100).map(|job| (job, 1)).collect();
        runs.push((1, 1));

        crate::scheduler_loop::spawn_kill_runs_at(format!("http://{agent}"), &runs);

        for _ in 0..400 {
            if cancelled.lock().unwrap().len() >= 64 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let jobs = cancelled_jobs(&cancelled);
        assert_eq!(jobs, (1..=64).collect::<Vec<_>>());
        assert!(cancelled
            .lock()
            .unwrap()
            .iter()
            .all(|kill| kill.signal == crate::scheduler_loop::SIGKILL));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn heartbeat_asks_an_unrecorded_instance_to_register_again() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let svc = test_service(&dir).await;
        svc.register_agent(agent_registration(""))
            .await
            .expect("registered without an instance, as through an older controller");
        await_registered_node(&svc, "n1").await;
        let reregister = |instance: &'static str| {
            let svc = &svc;
            async move {
                svc.heartbeat(Request::new(HeartbeatRequest {
                    hostname: "n1".into(),
                    agent_instance: instance.into(),
                    ..Default::default()
                }))
                .await
                .expect("heartbeat")
                .into_inner()
                .reregister
            }
        };

        assert!(reregister("first").await);
        svc.register_agent(agent_registration("first"))
            .await
            .expect("register again");
        assert!(!reregister("first").await);
        assert!(!reregister("").await, "an older agent is never asked");
        assert!(
            !reregister("second").await,
            "a second spurd under the same name must not trade places on every beat"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn deleted_node_answer_still_requires_the_node_credential() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let svc = test_service_with_token_admission(&dir).await;
        svc.cluster
            .register_agent_node(
                "first".into(),
                "n1".into(),
                "n1".into(),
                spur_core::resource::ResourceSet {
                    cpus: 4,
                    memory_mb: 8000,
                    ..Default::default()
                },
                "127.0.0.1".into(),
                6818,
                String::new(),
                String::new(),
                spur_core::node::NodeSource::NativeHost,
                HashMap::new(),
                Vec::new(),
                true,
            )
            .expect("register n1");
        svc.cluster
            .remove_node("n1", false, None)
            .expect("delete n1");
        let heartbeat = |node_token: String| HeartbeatRequest {
            hostname: "n1".into(),
            node_token,
            agent_instance: "first".into(),
            ..Default::default()
        };

        let anonymous = svc
            .heartbeat(Request::new(heartbeat(String::new())))
            .await
            .expect_err("no credential");
        assert_eq!(anonymous.code(), Code::Unauthenticated);

        let token = spur_core::admission::generate_node_token("n1", svc.jwt_key.as_bytes())
            .expect("node token");
        let deleted = svc
            .heartbeat(Request::new(heartbeat(token)))
            .await
            .expect_err("n1 was deleted");
        assert_eq!(deleted.code(), Code::FailedPrecondition);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn validate_admission_mints_no_node_token_without_an_identity_key() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let svc = test_service_with_keyless_token_admission(&dir).await;
        assert!(!svc.node_identity_key_configured);
        let (_token, join_token) = svc.cluster.create_token(None).expect("create join token");

        let token = svc
            .validate_admission(&join_token, "n1")
            .expect("an admitted registration is not an error");
        assert!(token.is_empty());
    }

    // Token mode without a signing key issues no credential, so demanding one on
    // every later call would drop each node minutes after it registered.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_keyless_token_cluster_registers_heartbeats_and_deregisters() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let svc = test_service_with_keyless_token_admission(&dir).await;
        let (_token, join_token) = svc.cluster.create_token(None).expect("create join token");

        let registered = svc
            .register_agent(Request::new(RegisterAgentRequest {
                hostname: "n1".into(),
                address: "127.0.0.1".into(),
                port: 6818,
                join_token,
                ..Default::default()
            }))
            .await
            .expect("a valid join token admits the node")
            .into_inner();
        assert!(registered.accepted);
        assert!(
            registered.node_token.is_empty(),
            "with no signing key there is no credential to issue"
        );
        await_registered_node(&svc, "n1").await;

        svc.heartbeat(Request::new(HeartbeatRequest {
            hostname: "n1".into(),
            node_token: registered.node_token,
            ..Default::default()
        }))
        .await
        .expect("the node the controller just admitted must keep its heartbeat");

        svc.deregister_agent(Request::new(spur_proto::proto::DeregisterAgentRequest {
            hostname: "n1".into(),
            node_token: String::new(),
            reason: "shutdown".into(),
        }))
        .await
        .expect("the same node must be able to deregister cleanly");
        // Deregistering an unknown node is also Ok, so assert the node really
        // went Down. The record itself stays, it carries the mesh membership.
        for _ in 0..200 {
            if svc
                .cluster
                .get_node("n1")
                .is_some_and(|n| n.state == spur_core::node::NodeState::Down)
            {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        panic!("deregistration left the node up");
    }

    // The relaxation keys on the controller having no key, never on the request
    // omitting a token — otherwise any caller could opt out of verification.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_keyed_token_cluster_rejects_an_untokened_or_forged_heartbeat() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let svc = test_service_with_token_admission(&dir).await;
        point_node_at_probe_agent(&svc, "n1", 6818).await;

        let error = svc
            .heartbeat(Request::new(HeartbeatRequest {
                hostname: "n1".into(),
                node_token: String::new(),
                ..Default::default()
            }))
            .await
            .expect_err("omitting the token must not skip verification");
        assert_eq!(error.code(), Code::Unauthenticated);

        let forged = spur_core::admission::generate_node_token("n1", b"not-the-real-signing-key")
            .expect("forged node token");
        let error = svc
            .heartbeat(Request::new(HeartbeatRequest {
                hostname: "n1".into(),
                node_token: forged,
                ..Default::default()
            }))
            .await
            .expect_err("a token signed with another key must be rejected");
        assert_eq!(error.code(), Code::Unauthenticated);

        let other = spur_core::admission::generate_node_token("n2", svc.jwt_key.as_bytes())
            .expect("node token");
        let error = svc
            .heartbeat(Request::new(HeartbeatRequest {
                hostname: "n1".into(),
                node_token: other,
                ..Default::default()
            }))
            .await
            .expect_err("another node's credential must not speak for this one");
        assert_eq!(error.code(), Code::PermissionDenied);
    }

    /// A running standalone `srun --pty` job on n1 with its shell's PTY step.
    /// Returns the job id and the run attempt the node reports under.
    async fn running_standalone_pty_job(svc: &ControllerService) -> (u32, u32) {
        use spur_core::resource::ResourceAllocations;

        point_node_at_probe_agent(svc, "n1", 6818).await;
        let spec = spur_core::job::JobSpec {
            name: "pty".into(),
            user: "u".into(),
            num_nodes: 1,
            num_tasks: 1,
            cpus_per_task: 1,
            work_dir: "/tmp".into(),
            srun_job: true,
            pty: true,
            ..Default::default()
        };
        let job_id = svc.cluster.submit_job(spec).unwrap().job_id;
        let res = ResourceAllocations::with_scalar(1, 1000);
        let per_node: std::collections::HashMap<_, _> =
            [("n1".to_string(), res.clone())].into_iter().collect();
        let run_attempt = svc
            .cluster
            .start_job_impl(job_id, vec!["n1".into()], res, per_node, true, false)
            .unwrap();
        for _ in 0..200 {
            if svc.cluster.get_job(job_id).map(|j| j.state) == Some(JobState::Running) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        svc.cluster
            .create_step(spur_core::step::JobStep {
                job_id,
                step_id: 0,
                name: "bash".into(),
                state: spur_core::step::StepState::Running,
                num_tasks: 1,
                cpus_per_task: 1,
                resources: ResourceAllocations::default(),
                nodes: vec!["n1".into()],
                distribution: spur_core::step::TaskDistribution::Block,
                start_time: Some(chrono::Utc::now()),
                end_time: None,
                exit_code: None,
                pty: true,
                job_shell: true,
            })
            .unwrap();
        (job_id, run_attempt)
    }

    /// n1's report that the job's shell (step 0) exited cleanly.
    fn shell_exit_report(
        job_id: u32,
        run_attempt: u32,
        node_token: String,
    ) -> ReportJobStatusRequest {
        ReportJobStatusRequest {
            job_id,
            state: JobState::Completed.to_proto_i32(),
            reporting_node: "n1".into(),
            run_attempt,
            step_id: Some(spur_core::step::STEP_INTERACTIVE),
            node_token,
            pty_step_id: Some(0),
            ..Default::default()
        }
    }

    fn cleanup_failure_report(job_id: u32, run_attempt: u32) -> ReportJobStatusRequest {
        ReportJobStatusRequest {
            job_id,
            state: JobState::Completed.to_proto_i32(),
            reporting_node: "n1".into(),
            run_attempt,
            step_id: Some(spur_core::step::STEP_BATCH),
            drain_node: true,
            drain_reason: "job cgroup cleanup incomplete".into(),
            ..Default::default()
        }
    }

    fn logged_operations(state_dir: &std::path::Path) -> Vec<(u64, spur_core::wal::WalOperation)> {
        let mut operations: Vec<_> = std::fs::read_dir(state_dir.join("raft/log"))
            .expect("raft log")
            .map(|entry| entry.expect("log entry").path())
            .filter(|path| {
                path.extension()
                    .is_some_and(|extension| extension == "json")
            })
            .filter_map(|path| {
                let bytes = std::fs::read(path).expect("read log entry");
                let entry: openraft::Entry<crate::raft::SpurTypeConfig> =
                    serde_json::from_slice(&bytes).expect("decode log entry");
                match entry.payload {
                    openraft::EntryPayload::Normal(operation) => {
                        Some((entry.log_id.index, operation))
                    }
                    _ => None,
                }
            })
            .collect();
        operations.sort_by_key(|(index, _)| *index);
        operations
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cleanup_failure_node_only_report_authenticates_without_completing_jobs() {
        use spur_core::wal::WalOperation;
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service_with_token_admission(&dir).await;
        let job_id = running_job_owned_by(&svc, "u").await;
        let mut report = cleanup_failure_report(0, 0);
        report.step_id = None;
        report.node_token = "invalid".into();
        assert_eq!(
            svc.report_job_status(Request::new(report.clone()))
                .await
                .unwrap_err()
                .code(),
            Code::Unauthenticated
        );
        assert!(svc.cluster.get_node("n1").unwrap().is_schedulable());
        report.node_token =
            spur_core::admission::generate_node_token("n1", svc.jwt_key.as_bytes()).unwrap();
        svc.report_job_status(Request::new(report)).await.unwrap();
        let node = svc.cluster.get_node("n1").unwrap();
        assert_eq!(node.state, spur_core::node::NodeState::Draining);
        assert!(node.admin_locked);
        assert!(node.alloc_resources.cpus > 0);
        assert_eq!(
            svc.cluster.get_job(job_id).unwrap().state,
            JobState::Running
        );
        assert!(
            !logged_operations(dir.path()).iter().any(|(_, op)| matches!(
                op,
                WalOperation::JobNodeComplete { .. }
                    | WalOperation::JobComplete { .. }
                    | WalOperation::JobStepComplete { .. }
            ))
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cleanup_failure_commits_quarantine_before_batch_completion() {
        use spur_core::node::NodeState;
        use spur_core::wal::WalOperation;

        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        let job_id = running_job_owned_by(&svc, "u").await;
        let attempt = svc.cluster.get_job(job_id).unwrap().run_attempt;
        svc.report_job_status(Request::new(cleanup_failure_report(job_id, attempt)))
            .await
            .unwrap();

        let operations = logged_operations(dir.path());
        let drain = operations.iter().position(|(_, op)| matches!(op,
            WalOperation::NodeStateChange { name, new_state: NodeState::Draining, admin_locked: true, .. }
                if name == "n1"
        )).expect("durable quarantine");
        let completion = operations
            .iter()
            .position(|(_, op)| {
                matches!(op,
                    WalOperation::JobNodeComplete { job_id: id, .. } if *id == job_id
                )
            })
            .expect("durable completion");
        assert!(
            drain < completion,
            "quarantine must precede resource release in the replicated log"
        );
        let node = svc.cluster.get_node("n1").unwrap();
        assert_eq!(node.state, NodeState::Drain);
        assert!(node.admin_locked);
        assert_eq!(node.alloc_resources.cpus, 0);
        assert_eq!(
            svc.cluster.get_job(job_id).unwrap().state,
            JobState::Completed
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cleanup_failure_commits_quarantine_before_pty_completion() {
        use spur_core::node::NodeState;
        use spur_core::wal::WalOperation;

        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        let (job_id, attempt) = running_standalone_pty_job(&svc).await;
        let report = ReportJobStatusRequest {
            drain_node: true,
            drain_reason: "job cgroup cleanup incomplete".into(),
            ..shell_exit_report(job_id, attempt, String::new())
        };
        svc.report_job_status(Request::new(report)).await.unwrap();

        let operations = logged_operations(dir.path());
        let drain = operations.iter().position(|(_, op)| matches!(op,
            WalOperation::NodeStateChange { name, new_state: NodeState::Draining, admin_locked: true, .. }
                if name == "n1"
        )).expect("durable quarantine");
        let completion = operations.iter().position(|(_, op)| matches!(op,
            WalOperation::JobStepComplete { job_id: id, .. } | WalOperation::JobComplete { job_id: id, .. }
                if *id == job_id
        )).expect("durable PTY completion");
        assert!(
            drain < completion,
            "even the PTY step must stay active until quarantine commits"
        );
        assert_eq!(
            svc.cluster.get_job(job_id).unwrap().state,
            JobState::Completed
        );
        assert_eq!(svc.cluster.get_node("n1").unwrap().state, NodeState::Drain);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cleanup_failure_without_a_quarantinable_node_is_not_acknowledged() {
        use spur_core::resource::ResourceAllocations;
        use spur_core::wal::WalOperation;

        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        let job_id = svc
            .cluster
            .submit_job(spur_core::job::JobSpec {
                name: "missing-node".into(),
                user: "u".into(),
                ..Default::default()
            })
            .unwrap()
            .job_id;
        let resources = ResourceAllocations::with_scalar(1, 1000);
        let attempt = svc
            .cluster
            .start_job(
                job_id,
                vec!["n1".into()],
                resources.clone(),
                [("n1".into(), resources)].into_iter().collect(),
            )
            .unwrap();
        assert!(svc.cluster.get_node("n1").is_none());

        let error = svc
            .report_job_status(Request::new(cleanup_failure_report(job_id, attempt)))
            .await
            .expect_err("an uncommitted drain cannot authorize completion");
        assert_eq!(error.code(), Code::Unavailable);
        assert_eq!(
            svc.cluster.get_job(job_id).unwrap().state,
            JobState::Running
        );
        assert!(!logged_operations(dir.path())
            .iter()
            .any(|(_, op)| matches!(op,
                WalOperation::JobNodeComplete { job_id: id, .. } if *id == job_id
            )));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cleanup_failure_requires_the_reporting_nodes_credential() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service_with_token_admission(&dir).await;
        let job_id = running_job_owned_by(&svc, "u").await;
        let attempt = svc.cluster.get_job(job_id).unwrap().run_attempt;
        let other =
            spur_core::admission::generate_node_token("n2", svc.jwt_key.as_bytes()).unwrap();
        for token in [String::new(), "invalid".into(), other] {
            let mut report = cleanup_failure_report(job_id, attempt);
            report.node_token = token;
            let error = svc
                .report_job_status(Request::new(report))
                .await
                .unwrap_err();
            assert!(matches!(
                error.code(),
                Code::Unauthenticated | Code::PermissionDenied
            ));
            assert!(svc.cluster.get_node("n1").unwrap().is_schedulable());
            assert_eq!(
                svc.cluster.get_job(job_id).unwrap().state,
                JobState::Running
            );
        }
        let mut report = cleanup_failure_report(job_id, attempt);
        report.node_token =
            spur_core::admission::generate_node_token("n1", svc.jwt_key.as_bytes()).unwrap();
        svc.report_job_status(Request::new(report)).await.unwrap();
        assert!(!svc.cluster.get_node("n1").unwrap().is_schedulable());
        assert_eq!(
            svc.cluster.get_job(job_id).unwrap().state,
            JobState::Completed
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cleanup_failure_quarantines_a_requeued_runs_node_without_finishing_the_job() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        let job_id = running_job_owned_by(&svc, "u").await;
        let attempt = svc.cluster.get_job(job_id).unwrap().run_attempt;
        svc.cluster
            .requeue_job_by_user(job_id, "u", false, false)
            .unwrap();

        svc.report_job_status(Request::new(cleanup_failure_report(job_id, attempt)))
            .await
            .unwrap();
        assert_eq!(
            svc.cluster.get_job(job_id).unwrap().state,
            JobState::Pending
        );
        let node = svc.cluster.get_node("n1").unwrap();
        assert_eq!(node.state, spur_core::node::NodeState::Drain);
        assert!(node.admin_locked);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cleanup_failure_preserves_an_operators_existing_drain_reason() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        let job_id = running_job_owned_by(&svc, "u").await;
        let attempt = svc.cluster.get_job(job_id).unwrap().run_attempt;
        svc.cluster
            .update_node_state(
                "n1",
                spur_core::node::NodeState::Drain,
                Some("operator maintenance".into()),
                Some(1234),
            )
            .unwrap();

        svc.report_job_status(Request::new(cleanup_failure_report(job_id, attempt)))
            .await
            .unwrap();
        let node = svc.cluster.get_node("n1").unwrap();
        assert_eq!(node.state_reason.as_deref(), Some("operator maintenance"));
        assert_eq!(node.reason_uid, Some(1234));
        assert_eq!(node.state, spur_core::node::NodeState::Drain);
    }

    // Under token admission a session-exit report acts only on the reporting
    // node's own credential; a rejected one must still read as handled.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_keyed_token_cluster_acts_on_a_pty_exit_report_only_with_its_nodes_credential() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let svc = test_service_with_token_admission(&dir).await;
        let (job_id, run_attempt) = running_standalone_pty_job(&svc).await;
        let report = |node_token: String| shell_exit_report(job_id, run_attempt, node_token);

        let other = spur_core::admission::generate_node_token("n2", svc.jwt_key.as_bytes())
            .expect("node token");
        for token in [String::new(), "garbage".to_string(), other] {
            svc.report_job_status(Request::new(report(token)))
                .await
                .expect("a rejected report is not an error, or spurd replays it forever");
            assert_eq!(
                svc.cluster.get_job(job_id).map(|j| j.state),
                Some(JobState::Running),
                "a report without the node's own credential must not finish the job"
            );
        }

        let own = spur_core::admission::generate_node_token("n1", svc.jwt_key.as_bytes())
            .expect("node token");
        svc.report_job_status(Request::new(report(own)))
            .await
            .expect("report");
        for _ in 0..200 {
            if svc.cluster.get_job(job_id).map(|j| j.state) == Some(JobState::Completed) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert_eq!(
            svc.cluster.get_job(job_id).map(|j| j.state),
            Some(JobState::Completed)
        );
    }

    // Every session in a job reports under the interactive step, so a report
    // that cannot say which one exited must not end the job.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_pty_exit_report_without_its_step_is_left_to_the_client() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let svc = test_service(&dir).await;
        let (job_id, run_attempt) = running_standalone_pty_job(&svc).await;

        svc.report_job_status(Request::new(ReportJobStatusRequest {
            pty_step_id: None,
            ..shell_exit_report(job_id, run_attempt, String::new())
        }))
        .await
        .expect("a legacy agent's report is not an error");

        assert_eq!(
            svc.cluster.get_job(job_id).map(|j| j.state),
            Some(JobState::Running)
        );
        let shell = svc.cluster.get_step(job_id, 0).expect("shell step");
        assert!(!shell.state.is_terminal());
    }

    // spurd keeps a report only while the controller answers with an error, so
    // a write the controller could not commit must not read as handled.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_pty_exit_report_whose_write_fails_is_retryable() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let svc = test_service(&dir).await;
        let (job_id, run_attempt) = running_standalone_pty_job(&svc).await;
        svc.raft.raft.shutdown().await.expect("stop raft");

        let error = svc
            .finish_standalone_pty_on_report(&shell_exit_report(job_id, run_attempt, String::new()))
            .expect_err("the write cannot commit");

        assert_eq!(error.code(), Code::Unavailable);
        assert!(spur_proto::controller_rpc_retryable(&error));
        assert_eq!(
            svc.cluster.get_job(job_id).map(|j| j.state),
            Some(JobState::Running)
        );
    }

    // A step marked as the job's shell ends the job when its session exits, so
    // the mark only sticks on a standalone `srun --pty` job's PTY step.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn create_job_step_marks_the_job_shell_only_on_a_standalone_pty_step() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let svc = test_service(&dir).await;
        let other = running_job_owned_by(&svc, "u").await;
        let (standalone, _) = running_standalone_pty_job(&svc).await;

        for (case, job_id, pty, marked) in [
            ("a standalone PTY job's PTY step", standalone, true, true),
            (
                "a standalone PTY job's non-PTY step",
                standalone,
                false,
                false,
            ),
            ("another job's PTY step", other, true, false),
        ] {
            let step_id = svc
                .create_job_step(Request::new(CreateJobStepRequest {
                    job_id,
                    command: vec!["bash".into()],
                    num_tasks: 1,
                    cpus_per_task: 1,
                    overlap: true,
                    pty,
                    user: "u".into(),
                    job_shell: true,
                    ..Default::default()
                }))
                .await
                .expect("create the step")
                .into_inner()
                .step_id;
            let step = svc.cluster.get_step(job_id, step_id).expect("created step");
            assert_eq!(step.job_shell, marked, "{case}");
        }
    }

    // The positive case uses the credential registration actually handed back, so
    // a minter and verifier that disagreed could not both pass.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_keyed_token_cluster_heartbeats_with_the_credential_it_was_issued() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let svc = test_service_with_token_admission(&dir).await;
        let (_token, join_token) = svc.cluster.create_token(None).expect("create join token");

        let registered = svc
            .register_agent(Request::new(RegisterAgentRequest {
                hostname: "n1".into(),
                address: "127.0.0.1".into(),
                port: 6818,
                join_token,
                ..Default::default()
            }))
            .await
            .expect("a valid join token admits the node")
            .into_inner();
        assert!(registered.accepted);
        assert!(
            !registered.node_token.is_empty(),
            "a proven registration must be handed a credential"
        );
        await_registered_node(&svc, "n1").await;

        svc.heartbeat(Request::new(HeartbeatRequest {
            hostname: "n1".into(),
            node_token: registered.node_token,
            ..Default::default()
        }))
        .await
        .expect("the credential the controller issued must be accepted by its own verifier");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_keyed_token_cluster_rejects_an_untokened_deregistration() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let svc = test_service_with_token_admission(&dir).await;
        point_node_at_probe_agent(&svc, "n1", 6818).await;

        let error = svc
            .deregister_agent(Request::new(spur_proto::proto::DeregisterAgentRequest {
                hostname: "n1".into(),
                node_token: String::new(),
                reason: "shutdown".into(),
            }))
            .await
            .expect_err("omitting the token must not skip verification");
        assert_eq!(error.code(), Code::Unauthenticated);
        assert!(
            svc.cluster.get_node("n1").is_some(),
            "the unauthenticated call must not have removed the node"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_heartbeat_records_whether_the_node_still_reports_ended_jobs() {
        use crate::raft::StateMachineApply;
        use spur_core::wal::WalOperation;

        let dir = tempfile::TempDir::new().expect("tempdir");
        let svc = test_service(&dir).await;
        point_node_at_probe_agent(&svc, "n1", 6818).await;
        let apply = |op: &WalOperation| {
            <crate::cluster::ClusterManager as StateMachineApply>::apply_operation(
                svc.cluster.as_ref(),
                op,
            );
        };
        apply(&WalOperation::JobSubmit {
            job_id: 30,
            spec: Box::new(spur_core::job::JobSpec {
                name: "ended".into(),
                user: "alice".into(),
                num_nodes: 1,
                num_tasks: 1,
                cpus_per_task: 1,
                work_dir: "/tmp".into(),
                ..Default::default()
            }),
        });
        apply(&WalOperation::job_state_change(
            30,
            JobState::Pending,
            JobState::Cancelled,
        ));
        let beat = |running: &[u32]| {
            Request::new(HeartbeatRequest {
                hostname: "n1".into(),
                running_jobs: running
                    .iter()
                    .map(|&job_id| RunningJobStatus {
                        job_id,
                        ..Default::default()
                    })
                    .collect(),
                ..Default::default()
            })
        };

        svc.heartbeat(beat(&[30])).await.expect("heartbeat");
        assert!(svc.cluster.reports_stale_jobs("n1"));

        svc.heartbeat(beat(&[])).await.expect("heartbeat");
        assert!(!svc.cluster.reports_stale_jobs("n1"));

        // An incomplete list (the agent's running-job map was locked) is not a
        // clean report, even when empty, so it must not release a hold.
        svc.heartbeat(Request::new(HeartbeatRequest {
            hostname: "n1".into(),
            running_jobs: vec![],
            running_jobs_incomplete: true,
            ..Default::default()
        }))
        .await
        .expect("heartbeat");
        assert!(svc.cluster.reports_stale_jobs("n1"));

        // Named stale ids still need reclaiming, so they outrank the incomplete flag.
        svc.heartbeat(Request::new(HeartbeatRequest {
            running_jobs_incomplete: true,
            ..beat(&[30]).into_inner()
        }))
        .await
        .expect("heartbeat");
        assert_eq!(
            svc.cluster.node_report("n1"),
            Some(crate::cluster::NodeReport::StaleJobs(vec![30]))
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_registration_is_not_a_clean_report_until_the_first_heartbeat() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let svc = test_service(&dir).await;

        svc.register_agent(Request::new(RegisterAgentRequest {
            hostname: "n1".into(),
            address: "127.0.0.1".into(),
            ..Default::default()
        }))
        .await
        .expect("register");
        assert!(svc.cluster.reports_stale_jobs("n1"));

        svc.heartbeat(Request::new(HeartbeatRequest {
            hostname: "n1".into(),
            ..Default::default()
        }))
        .await
        .expect("heartbeat");
        assert!(!svc.cluster.reports_stale_jobs("n1"));
    }

    // Open admission issues no credential whether or not a key is configured, so
    // a heartbeat carrying none is the normal case and must be served.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn open_admission_heartbeats_without_a_node_token() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let svc = test_service_with_node_identity(&dir).await;
        assert!(
            svc.node_identity_key_configured,
            "fixture assumption: a key is configured but admission stays open"
        );
        point_node_at_probe_agent(&svc, "n1", 6818).await;

        svc.heartbeat(Request::new(HeartbeatRequest {
            hostname: "n1".into(),
            node_token: String::new(),
            ..Default::default()
        }))
        .await
        .expect("open admission must not demand a credential it never issued");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn validate_admission_mints_a_node_token_with_a_valid_join_token() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let svc = test_service_with_token_admission(&dir).await;

        let (_token, join_token) = svc.cluster.create_token(None).expect("create join token");

        let error = svc
            .validate_admission("", "n1")
            .expect_err("token mode must reject an empty join token");
        assert_eq!(error.code(), Code::Unauthenticated);

        let minted = svc
            .validate_admission(&join_token, "n1")
            .expect("a valid join token mints a node identity");
        assert_eq!(
            spur_core::admission::verify_node_token(&minted, svc.jwt_key.as_bytes())
                .expect("issued node token")
                .hostname,
            "n1"
        );
    }

    // Dropping the report would abandon a supervisor that is still running.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn authorize_stepd_recovery_report_is_taken_on_trust_without_a_signing_key() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let svc = test_service_with(&dir, step_test_config()).await;
        assert!(!svc.node_identity_key_configured);

        svc.authorize_stepd_recovery_report("n1", "")
            .expect("recovery is accepted unverified when no key is configured");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn authorize_stepd_recovery_report_rejects_empty_hostname() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let svc = test_service_with_node_identity(&dir).await;
        let token = spur_core::admission::generate_node_token("n1", svc.jwt_key.as_bytes())
            .expect("node token");
        let error = svc
            .authorize_stepd_recovery_report("", &token)
            .expect_err("an empty hostname must be rejected");
        assert_eq!(error.code(), Code::InvalidArgument);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn authorize_stepd_recovery_report_rejects_missing_node_token() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let svc = test_service_with_token_admission(&dir).await;
        let error = svc
            .authorize_stepd_recovery_report("n1", "")
            .expect_err("a missing node token must be rejected");
        assert_eq!(error.code(), Code::Unauthenticated);
    }

    // Under open admission a real agent is never issued a node token, so refusing
    // the report would abandon a supervisor that is still running.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn authorize_stepd_recovery_report_downgrades_an_untokened_open_admission_report() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let svc = test_service_with_node_identity(&dir).await;
        let reporter = svc
            .authorize_stepd_recovery_report("n1", "")
            .expect("an untokened report under open admission is still accepted");
        assert!(matches!(reporter, StepdReporter::Unproven));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn authorize_stepd_recovery_report_rejects_a_token_signed_with_the_wrong_key() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let svc = test_service_with_node_identity(&dir).await;
        let forged = spur_core::admission::generate_node_token("n1", b"not-the-real-signing-key")
            .expect("node token");
        let error = svc
            .authorize_stepd_recovery_report("n1", &forged)
            .expect_err("a token signed with the wrong key must not verify");
        assert_eq!(error.code(), Code::Unauthenticated);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn authorize_stepd_recovery_report_rejects_hostname_mismatch() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let svc = test_service_with_node_identity(&dir).await;
        let token = spur_core::admission::generate_node_token("n1", svc.jwt_key.as_bytes())
            .expect("node token");
        let error = svc
            .authorize_stepd_recovery_report("n2", &token)
            .expect_err("a node credential must not authorize another hostname");
        assert_eq!(error.code(), Code::PermissionDenied);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stepd_recovery_fence_requeues_only_the_matching_attempt() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let svc = test_service_with_node_identity(&dir).await;
        let job_id = running_job_owned_by(&svc, "alice").await;
        let run_attempt = svc
            .cluster
            .get_job(job_id)
            .expect("running job")
            .run_attempt;

        assert!(matches!(
            svc.fence_stepd_recovery(job_id, run_attempt)
                .await
                .expect("fence matching attempt"),
            StepdFenceOutcome::Fenced
        ));
        let job = svc.cluster.get_job(job_id).expect("requeued job");
        assert_eq!(job.state, JobState::Pending);
        assert!(job.allocated_nodes.is_empty());

        assert!(matches!(
            svc.fence_stepd_recovery(job_id, run_attempt)
                .await
                .expect("ignore stale recovery fence"),
            StepdFenceOutcome::Stale
        ));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fencing_a_cluster_job_ends_it() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let mut config = k0s_test_config();
        config.auth.jwt_key = Some("test-node-identity-key".into());
        let svc = test_service_with(&dir, config).await;
        let ordinary = running_job_owned_by(&svc, "alice").await;
        let job_id = running_cluster_job_owned_by(&svc, "alice").await;
        let run_attempt = svc.cluster.get_job(job_id).expect("job").run_attempt;

        assert!(matches!(
            svc.fence_stepd_recovery(job_id, run_attempt)
                .await
                .expect("fence"),
            StepdFenceOutcome::Fenced
        ));
        let state = svc.cluster.get_job(job_id).expect("job").state;
        assert!(state != JobState::Pending && state != JobState::Running);

        let ordinary_attempt = svc.cluster.get_job(ordinary).expect("job").run_attempt;
        svc.fence_stepd_recovery(ordinary, ordinary_attempt)
            .await
            .expect("fence ordinary");
        assert_eq!(
            svc.cluster.get_job(ordinary).expect("job").state,
            JobState::Pending
        );
    }

    // A suspended job never leaves that state on its own, so an erroring fence
    // would be retried by the reporter forever.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stepd_recovery_fence_declines_a_suspended_job_without_erroring() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let svc = test_service_with_node_identity(&dir).await;
        let job_id = running_job_owned_by(&svc, "alice").await;
        let run_attempt = svc
            .cluster
            .get_job(job_id)
            .expect("running job")
            .run_attempt;

        // Asserted while the job still runs, so the state gate cannot mask a
        // regression in the attempt gate.
        assert!(
            matches!(
                svc.fence_stepd_recovery(job_id, run_attempt + 1)
                    .await
                    .expect("a superseded attempt must not error"),
                StepdFenceOutcome::Stale
            ),
            "a superseded attempt is stale, not a live run to retain"
        );
        assert_eq!(
            svc.cluster.get_job(job_id).expect("untouched job").state,
            JobState::Running,
            "a superseded attempt must not requeue the running job"
        );

        assert!(matches!(
            svc.cluster
                .preempt_job(
                    job_id,
                    run_attempt,
                    spur_core::partition::PreemptMode::Suspend
                )
                .expect("suspend the running job"),
            crate::cluster::PreemptOutcome::Suspended
        ));
        assert_eq!(
            svc.cluster.get_job(job_id).expect("suspended job").state,
            JobState::Suspended
        );

        let outcome = svc
            .fence_stepd_recovery(job_id, run_attempt)
            .await
            .expect("fencing a suspended job must not error");
        assert!(
            matches!(outcome, StepdFenceOutcome::DeclinedAlive),
            "a suspended run is alive and must keep its supervisor"
        );
        assert_eq!(
            svc.cluster.get_job(job_id).expect("still suspended").state,
            JobState::Suspended,
            "a declined fence must leave the job exactly as it found it"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stepd_recovery_report_ignores_a_superseded_attempt() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let svc = test_service_with_node_identity(&dir).await;
        let job_id = running_job_owned_by(&svc, "alice").await;
        let run_attempt = svc
            .cluster
            .get_job(job_id)
            .expect("running job")
            .run_attempt;

        let response = svc
            .report_stepd_recovery(Request::new(stepd_recovery_request(
                &svc,
                "n1",
                job_id,
                run_attempt.saturating_sub(1),
                false,
            )))
            .await
            .expect("superseded report is accepted as stale")
            .into_inner();
        assert!(!response.retained);
        assert!(!response.fenced);
        assert_eq!(
            svc.cluster.get_job(job_id).expect("running job").state,
            JobState::Running
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stepd_recovery_report_defers_an_unconfirmed_participant() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let svc = test_service_with_node_identity(&dir).await;
        let job_id = running_job_owned_by(&svc, "alice").await;
        let agent = spawn_probe_agent(false).await;
        point_node_at_probe_agent(&svc, "n1", agent.port()).await;
        let run_attempt = svc
            .cluster
            .get_job(job_id)
            .expect("running job")
            .run_attempt;

        let response = svc
            .report_stepd_recovery(Request::new(stepd_recovery_request(
                &svc,
                "n1",
                job_id,
                run_attempt,
                false,
            )))
            .await
            .expect("partial recovery report")
            .into_inner();
        assert!(response.retained);
        assert!(!response.fenced);
        assert!(response.message.contains("missing 1 of 1 participants"));
        let job = svc.cluster.get_job(job_id).expect("running job");
        assert_eq!(job.state, JobState::Running);
    }

    /// A numbered `srun` step may cover only part of the allocation, so the
    /// job-wide cohort must not decide its fate.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stepd_recovery_probe_retains_a_user_step_without_a_cohort() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let svc = test_service_with_node_identity(&dir).await;
        let job_id = running_job_owned_by(&svc, "alice").await;
        let agent = spawn_probe_agent(false).await;
        point_node_at_probe_agent(&svc, "n1", agent.port()).await;
        let run_attempt = svc
            .cluster
            .get_job(job_id)
            .expect("running job")
            .run_attempt;

        // The sole participant disowns the step, so anything that consults the
        // cohort reports the whole allocation as missing.
        let user_step = svc
            .probe_stepd_recovery("n1", job_id, run_attempt, 0)
            .await
            .expect("user step probe");
        assert!(
            matches!(user_step, StepdRecoveryProbe::Retained),
            "a numbered step must be retained without probing the allocation"
        );

        let batch_step = svc
            .probe_stepd_recovery("n1", job_id, run_attempt, spur_core::step::STEP_BATCH)
            .await
            .expect("batch step probe");
        assert!(
            matches!(batch_step, StepdRecoveryProbe::Incomplete { .. }),
            "a job-spanning step must still be decided by the cohort"
        );
    }

    /// Register a node the recovery probe can address but never reach, so the
    /// probe gets no answer at all rather than a "supervisor gone" answer.
    fn register_unreachable_probe_node(svc: &ControllerService, name: &str) {
        svc.cluster
            .register_node(
                name.into(),
                name.into(),
                spur_core::resource::ResourceSet {
                    cpus: 8,
                    memory_mb: 16000,
                    ..Default::default()
                },
                "127.0.0.1".into(),
                1,
                String::new(),
                String::new(),
                spur_core::node::NodeSource::NativeHost,
                std::collections::HashMap::new(),
                Vec::new(),
                true,
            )
            .expect("update recovery probe address");
    }

    /// Re-point a registered node at a probe agent and wait for the change to
    /// land, so a recovery probe reaches that agent and not the old address.
    async fn point_node_at_probe_agent(svc: &ControllerService, name: &str, port: u16) {
        point_node_at_agent_with(svc, name, port, Vec::new()).await;
    }

    async fn point_node_at_agent_with(
        svc: &ControllerService,
        name: &str,
        port: u16,
        capabilities: Vec<String>,
    ) {
        point_node_at_agent_with_source(
            svc,
            name,
            port,
            capabilities,
            spur_core::node::NodeSource::NativeHost,
        )
        .await
    }

    async fn point_node_at_agent_with_source(
        svc: &ControllerService,
        name: &str,
        port: u16,
        capabilities: Vec<String>,
        source: spur_core::node::NodeSource,
    ) {
        svc.cluster
            .register_node(
                name.into(),
                name.into(),
                spur_core::resource::ResourceSet {
                    cpus: 8,
                    memory_mb: 16000,
                    ..Default::default()
                },
                "127.0.0.1".into(),
                port,
                String::new(),
                String::new(),
                source,
                std::collections::HashMap::new(),
                capabilities,
                true,
            )
            .expect("point the node at its probe agent");
        for _ in 0..200 {
            if svc.cluster.get_node(name).map(|node| node.port) == Some(port) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    }

    // The escalation end to end: a caller who proved nothing registers under a
    // node's name and reports that the node's job lost its supervisor.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unproven_registration_cannot_fence_another_users_job() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let svc = test_service_with_node_identity(&dir).await;
        let job_id = running_job_owned_by(&svc, "alice").await;
        let run_attempt = svc
            .cluster
            .get_job(job_id)
            .expect("running job")
            .run_attempt;

        // Re-registering n1 points the cohort probe at an agent that disowns the
        // job, which is what makes the cohort incomplete and therefore fenceable.
        let impostor = spawn_probe_agent(false).await;
        let registered = svc
            .register_agent(Request::new(RegisterAgentRequest {
                hostname: "n1".into(),
                address: "127.0.0.1".into(),
                port: impostor.port() as u32,
                ..Default::default()
            }))
            .await
            .expect("open admission accepts a caller-asserted hostname")
            .into_inner();
        assert!(
            registered.node_token.is_empty(),
            "a hostname nobody had to prove must not be handed a node credential"
        );
        for _ in 0..200 {
            if svc.cluster.get_node("n1").map(|node| node.port) == Some(impostor.port()) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }

        let response = svc
            .report_stepd_recovery(Request::new(StepdRecoveryRequest {
                hostname: "n1".into(),
                job_id,
                run_attempt,
                node_token: registered.node_token,
                stale_descriptor: true,
                step_id: spur_core::step::STEP_BATCH,
            }))
            .await
            .expect("an unproven report is accepted rather than dropped")
            .into_inner();

        assert!(
            !response.fenced,
            "an unproven reporter must not fence another user's job"
        );
        assert_eq!(
            svc.cluster.get_job(job_id).expect("job").state,
            JobState::Running,
            "alice's job must still be running and still hold its allocation"
        );
    }

    // Open admission issues no node token, so a real restarted agent reports
    // untokened; refusing it would abandon the supervisor it just re-adopted.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_restarted_agent_under_open_admission_still_reports_recovery() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let svc = test_service_with_node_identity(&dir).await;
        let job_id = running_job_owned_by(&svc, "alice").await;
        let run_attempt = svc
            .cluster
            .get_job(job_id)
            .expect("running job")
            .run_attempt;
        let agent = spawn_probe_agent(true).await;
        point_node_at_probe_agent(&svc, "n1", agent.port()).await;

        let response = svc
            .report_stepd_recovery(Request::new(StepdRecoveryRequest {
                hostname: "n1".into(),
                job_id,
                run_attempt,
                node_token: String::new(),
                stale_descriptor: false,
                step_id: spur_core::step::STEP_BATCH,
            }))
            .await
            .expect("an untokened report under open admission must still be served")
            .into_inner();

        assert!(response.retained, "the live supervisor must be kept");
        assert!(!response.fenced);
        assert!(
            response.message.is_empty(),
            "an empty message stops the agent's retry loop"
        );
        assert_eq!(
            svc.cluster.get_job(job_id).expect("job").state,
            JobState::Running
        );
    }

    // The gate must not disable fencing outright: a node admitted with a join
    // token holds a credential the controller issued, and may still fence.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_proven_reporter_still_fences_an_incomplete_cohort() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let svc = test_service_with_token_admission(&dir).await;
        let job_id = running_job_owned_by(&svc, "alice").await;
        let run_attempt = svc
            .cluster
            .get_job(job_id)
            .expect("running job")
            .run_attempt;
        let agent = spawn_probe_agent(false).await;
        point_node_at_probe_agent(&svc, "n1", agent.port()).await;

        let (_token, join_token) = svc.cluster.create_token(None).expect("create join token");
        let node_token = svc
            .validate_admission(&join_token, "n1")
            .expect("a valid join token mints a node identity");
        assert!(!node_token.is_empty());

        let response = svc
            .report_stepd_recovery(Request::new(StepdRecoveryRequest {
                hostname: "n1".into(),
                job_id,
                run_attempt,
                node_token,
                stale_descriptor: true,
                step_id: spur_core::step::STEP_BATCH,
            }))
            .await
            .expect("a proven report is served")
            .into_inner();

        assert!(response.fenced, "a proven reporter must still fence");
        assert_eq!(
            svc.cluster.get_job(job_id).expect("job").state,
            JobState::Pending
        );
    }

    /// A numbered step losing its supervisor is that step's failure. Fencing
    /// would requeue the batch script and every sibling step with it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stale_user_step_descriptor_does_not_fence_the_job() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let svc = test_service_with_node_identity(&dir).await;
        let job_id = running_job_owned_by(&svc, "alice").await;
        // The only participant disowns the step, so dropping the user-step
        // carve-out would make the cohort incomplete and requeue the job.
        let agent = spawn_probe_agent(false).await;
        point_node_at_probe_agent(&svc, "n1", agent.port()).await;
        let run_attempt = svc
            .cluster
            .get_job(job_id)
            .expect("running job")
            .run_attempt;

        let response = svc
            .report_stepd_recovery(Request::new(StepdRecoveryRequest {
                step_id: 3,
                ..stepd_recovery_request(&svc, "n1", job_id, run_attempt, true)
            }))
            .await
            .expect("stale user step report")
            .into_inner();

        assert!(!response.retained);
        assert!(!response.fenced);
        assert_eq!(
            svc.cluster.get_job(job_id).expect("job").state,
            JobState::Running,
            "one numbered step's dead supervisor must not requeue its siblings"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stale_batch_step_descriptor_still_fences_the_job() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let svc = test_service_with_node_identity(&dir).await;
        let job_id = running_job_owned_by(&svc, "alice").await;
        // Answering "gone" is what makes the cohort incomplete; a node that
        // cannot answer is deliberately not evidence its supervisor died.
        let agent = spawn_probe_agent(false).await;
        point_node_at_probe_agent(&svc, "n1", agent.port()).await;
        let run_attempt = svc
            .cluster
            .get_job(job_id)
            .expect("running job")
            .run_attempt;

        let response = svc
            .report_stepd_recovery(Request::new(stepd_recovery_request(
                &svc,
                "n1",
                job_id,
                run_attempt,
                true,
            )))
            .await
            .expect("stale batch step report")
            .into_inner();

        assert!(!response.retained);
        assert!(response.fenced);
        assert_eq!(
            svc.cluster.get_job(job_id).expect("job").state,
            JobState::Pending,
            "the step owning the job's lifetime still fences it"
        );
    }

    /// Failing to ask a node is not evidence its supervisor died, so an
    /// unanswerable probe must leave the job running rather than requeue it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unreachable_participant_does_not_fence_the_job() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let svc = test_service_with_node_identity(&dir).await;
        let job_id = running_job_owned_by(&svc, "alice").await;
        register_unreachable_probe_node(&svc, "n1");
        let run_attempt = svc
            .cluster
            .get_job(job_id)
            .expect("running job")
            .run_attempt;

        let response = svc
            .report_stepd_recovery(Request::new(stepd_recovery_request(
                &svc,
                "n1",
                job_id,
                run_attempt,
                true,
            )))
            .await
            .expect("stale batch step report")
            .into_inner();

        assert!(response.retained);
        assert!(!response.fenced);
        assert_eq!(
            svc.cluster.get_job(job_id).expect("job").state,
            JobState::Running,
            "a cohort nobody could answer for must not requeue a healthy job"
        );
    }

    /// A node that restarts and reports recovery must not drag down a
    /// second, untouched node that stayed alive the whole time.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stepd_recovery_report_retains_a_cohort_with_a_live_untouched_peer() {
        use spur_core::resource::{ResourceAllocations, ResourceSet};

        let dir = tempfile::TempDir::new().expect("tempdir");
        let svc = test_service_with_node_identity(&dir).await;

        let restarted_addr = spawn_probe_agent(true).await;
        svc.cluster
            .register_node(
                "n1".into(),
                "n1".into(),
                ResourceSet {
                    cpus: 8,
                    memory_mb: 16000,
                    ..Default::default()
                },
                "127.0.0.1".into(),
                restarted_addr.port(),
                String::new(),
                String::new(),
                spur_core::node::NodeSource::NativeHost,
                std::collections::HashMap::new(),
                Vec::new(),
                true,
            )
            .expect("point n1 at its live probe agent");

        let untouched_addr = spawn_probe_agent(true).await;
        svc.cluster
            .register_node(
                "n2".into(),
                "n2".into(),
                ResourceSet {
                    cpus: 8,
                    memory_mb: 16000,
                    ..Default::default()
                },
                "127.0.0.1".into(),
                untouched_addr.port(),
                String::new(),
                String::new(),
                spur_core::node::NodeSource::NativeHost,
                std::collections::HashMap::new(),
                Vec::new(),
                true,
            )
            .expect("register the untouched peer");
        for name in ["n1", "n2"] {
            for _ in 0..200 {
                if svc.cluster.get_node(name).is_some() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        }

        let spec = spur_core::job::JobSpec {
            name: "two-node".into(),
            user: "alice".into(),
            num_nodes: 2,
            num_tasks: 2,
            cpus_per_task: 1,
            work_dir: "/tmp".into(),
            ..Default::default()
        };
        let job_id = svc.cluster.submit_job(spec).unwrap().job_id;
        let res = ResourceAllocations::with_scalar(1, 1000);
        let per_node: std::collections::HashMap<_, _> = [
            ("n1".to_string(), res.clone()),
            ("n2".to_string(), res.clone()),
        ]
        .into_iter()
        .collect();
        svc.cluster
            .start_job(job_id, vec!["n1".into(), "n2".into()], res, per_node)
            .expect("start two-node job");
        for _ in 0..200 {
            if svc.cluster.get_job(job_id).map(|j| j.state) == Some(JobState::Running) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }

        let run_attempt = svc
            .cluster
            .get_job(job_id)
            .expect("running job")
            .run_attempt;

        let response = svc
            .report_stepd_recovery(Request::new(stepd_recovery_request(
                &svc,
                "n1",
                job_id,
                run_attempt,
                false,
            )))
            .await
            .expect("recovery report with a fully live cohort")
            .into_inner();
        assert!(response.retained);
        assert!(!response.fenced);
        assert!(response.message.is_empty());
        assert_eq!(
            svc.cluster.get_job(job_id).expect("running job").state,
            JobState::Running
        );
    }

    /// A job on n1 and n2, each served by the given agent port, running `script`.
    async fn running_two_node_job(
        svc: &ControllerService,
        script: &str,
        n1_port: u16,
        n2_port: u16,
    ) -> u32 {
        use spur_core::resource::ResourceAllocations;

        point_node_at_probe_agent(svc, "n1", n1_port).await;
        point_node_at_probe_agent(svc, "n2", n2_port).await;
        let spec = spur_core::job::JobSpec {
            name: "two-node".into(),
            user: "alice".into(),
            num_nodes: 2,
            num_tasks: 2,
            cpus_per_task: 1,
            work_dir: "/tmp".into(),
            script: Some(script.into()),
            ..Default::default()
        };
        let job_id = svc.cluster.submit_job(spec).unwrap().job_id;
        let res = ResourceAllocations::with_scalar(1, 1000);
        let per_node: std::collections::HashMap<_, _> = [
            ("n1".to_string(), res.clone()),
            ("n2".to_string(), res.clone()),
        ]
        .into_iter()
        .collect();
        svc.cluster
            .start_job(job_id, vec!["n1".into(), "n2".into()], res, per_node)
            .expect("start two-node job");
        for _ in 0..200 {
            if svc.cluster.get_job(job_id).map(|j| j.state) == Some(JobState::Running) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        job_id
    }

    fn warn_of_preemption(
        svc: &ControllerService,
        job_id: u32,
        mode: spur_core::partition::PreemptMode,
    ) {
        let run_attempt = svc.cluster.get_job(job_id).expect("job").run_attempt;
        let signaled_at = Utc::now();
        let pending = spur_core::job::PreemptPending {
            preemption_claim: None,
            signaled_at,
            deadline: signaled_at + chrono::Duration::seconds(600),
            preempted_by: 99,
            preempt_qos: None,
            mode,
            run_attempt,
            requeue_hold_secs: 30,
        };
        assert!(svc
            .cluster
            .signal_preemption(pending, job_id)
            .expect("record the grace"));
    }

    async fn report_node_finished(svc: &ControllerService, job_id: u32, node: &str) {
        report_node_exit(svc, job_id, node, 0).await;
    }

    async fn report_node_exit(svc: &ControllerService, job_id: u32, node: &str, exit_code: i32) {
        let run_attempt = svc.cluster.get_job(job_id).expect("job").run_attempt;
        let state = if exit_code == 0 {
            JobState::Completed
        } else {
            JobState::Failed
        };
        svc.report_job_status(Request::new(ReportJobStatusRequest {
            job_id,
            state: state.to_proto_i32(),
            exit_code,
            reporting_node: node.into(),
            run_attempt,
            ..Default::default()
        }))
        .await
        .expect("completion report accepted");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_copy_of_a_per_node_script_stops_the_other_nodes() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let svc = test_service(&dir).await;
        let (n1, n1_cancelled) = spawn_cancel_recording_agent().await;
        let (n2, n2_cancelled) = spawn_cancel_recording_agent().await;
        let job_id = running_two_node_job(&svc, "./train\n", n1.port(), n2.port()).await;

        report_node_exit(&svc, job_id, "n2", 1).await;

        wait_for_cancel(&n1_cancelled, job_id).await;
        assert!(
            n2_cancelled.lock().unwrap().is_empty(),
            "the failed copy has already ended"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_copy_that_could_not_start_names_its_launch_failure_up_to_the_cap() {
        use spur_core::end_reason::MAX_LAUNCH_FAILURE_DETAIL_BYTES;

        let dir = tempfile::TempDir::new().expect("tempdir");
        let svc = test_service(&dir).await;
        let (n1, _) = spawn_cancel_recording_agent().await;
        let (n2, _) = spawn_cancel_recording_agent().await;
        let job_id = running_two_node_job(&svc, "./train\n", n1.port(), n2.port()).await;
        let run_attempt = svc.cluster.get_job(job_id).expect("job").run_attempt;
        let detail = format!("TaskProlog failed: {}", "x".repeat(2000));

        svc.report_job_status(Request::new(ReportJobStatusRequest {
            job_id,
            state: JobState::Failed.to_proto_i32(),
            exit_code: 1,
            reporting_node: "n1".into(),
            run_attempt,
            launch_failure: Some(detail.clone()),
            ..Default::default()
        }))
        .await
        .expect("completion report accepted");
        report_node_exit(&svc, job_id, "n2", 0).await;

        let job = svc.cluster.get_job(job_id).expect("job");
        assert_eq!((job.state, job.exit_code), (JobState::Failed, Some(1)));
        assert_eq!(
            job.pending_reason,
            spur_core::job::PendingReason::JobLaunchFailure
        );
        assert_eq!(
            job.launch_failure_detail.as_deref(),
            Some(&detail[..MAX_LAUNCH_FAILURE_DETAIL_BYTES])
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_last_copy_stops_a_finished_copys_node_still_running_a_step() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let svc = test_service(&dir).await;
        let (n1, n1_cancelled) = spawn_cancel_recording_agent().await;
        let (n2, n2_cancelled) = spawn_cancel_recording_agent().await;
        let job_id = running_two_node_job(&svc, "./train\n", n1.port(), n2.port()).await;
        svc.cluster
            .create_step(spur_core::step::JobStep {
                job_id,
                step_id: 0,
                name: "eval".into(),
                state: spur_core::step::StepState::Running,
                num_tasks: 1,
                cpus_per_task: 1,
                resources: spur_core::resource::ResourceAllocations::default(),
                nodes: vec!["n1".into()],
                distribution: spur_core::step::TaskDistribution::Block,
                start_time: Some(chrono::Utc::now()),
                end_time: None,
                exit_code: None,
                pty: false,
                job_shell: false,
            })
            .expect("step");
        report_node_exit(&svc, job_id, "n1", 0).await;

        report_node_exit(&svc, job_id, "n2", 0).await;

        wait_for_cancel(&n1_cancelled, job_id).await;
        assert!(
            n2_cancelled.lock().unwrap().is_empty(),
            "no step of the job runs there"
        );
    }

    /// An agent that records the step cancels it is sent and answers `AwaitStep` with
    /// `awaited`, or, given `asked`, notifies it and never answers.
    async fn spawn_step_agent(
        awaited: Option<Result<spur_proto::proto::RunCommandResponse, Status>>,
        asked: Option<Arc<tokio::sync::Notify>>,
    ) -> (std::net::SocketAddr, StepCancelLog) {
        let step_cancels = Arc::new(std::sync::Mutex::new(Vec::new()));
        let addr = spawn_probe_agent_server(ProbeAgent {
            active: false,
            step_response: awaited,
            step_started: asked,
            cancelled: None,
            execs: None,
            commands: None,
            command_response: None,
            step_cancels: Some(step_cancels.clone()),
            claims: None,
            claim_response: None,
            on_claim: None,
            block_on_cancel: None,
            block_on_claim: None,
            release_seen: None,
        })
        .await;
        (addr, step_cancels)
    }

    /// A per-node job whose copy on n1 exited cleanly under a running step 0, and whose
    /// copy on n2 then failed, so the ended run keeps n1 for the step.
    async fn ended_run_keeping_n1_for_a_step(svc: &ControllerService, n1: u16, n2: u16) -> u32 {
        let job_id = running_two_node_job(svc, "./train\n", n1, n2).await;
        svc.cluster
            .create_step(spur_core::step::JobStep {
                job_id,
                step_id: 0,
                name: "eval".into(),
                state: spur_core::step::StepState::Running,
                num_tasks: 1,
                cpus_per_task: 1,
                resources: spur_core::resource::ResourceAllocations::default(),
                nodes: vec!["n1".into()],
                distribution: spur_core::step::TaskDistribution::Block,
                start_time: Some(chrono::Utc::now()),
                end_time: None,
                exit_code: None,
                pty: false,
                job_shell: false,
            })
            .expect("step");
        let attempt = svc.cluster.get_job(job_id).expect("job").run_attempt;
        svc.cluster
            .node_complete(job_id, "n1", 0, 0, attempt)
            .expect("n1's copy");
        svc.cluster
            .node_complete(job_id, "n2", 3, 0, attempt)
            .expect("n2's copy");
        job_id
    }

    async fn abandon_step(svc: &ControllerService, job_id: u32, step_id: u32) {
        svc.complete_job_step(Request::new(CompleteJobStepRequest {
            job_id,
            step_id,
            cancelled: true,
            user: "alice".into(),
            ..Default::default()
        }))
        .await
        .expect("the owner may abandon its step");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn abandoning_a_step_keeps_its_node_charged_until_the_node_confirms_it_gone() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let svc = test_service(&dir).await;
        let asked = Arc::new(tokio::sync::Notify::new());
        let (n1, n1_step_cancels) = spawn_step_agent(None, Some(asked.clone())).await;
        let (n2, _) = spawn_cancel_recording_agent().await;
        let job_id = ended_run_keeping_n1_for_a_step(&svc, n1.port(), n2.port()).await;

        abandon_step(&svc, job_id, 0).await;
        let ended = async {
            while !svc
                .cluster
                .get_job(job_id)
                .expect("job")
                .state
                .is_terminal()
            {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        };
        // n1's agent holds the controller's AwaitStep without answering, as one mid-cleanup.
        tokio::select! {
            () = asked.notified() => {}
            () = ended => panic!("the run ended before n1's agent confirmed the step gone"),
        }

        assert_eq!(
            n1_step_cancels.lock().unwrap()[0].signal,
            15,
            "the step is told to stop at once"
        );
        assert!(!svc
            .cluster
            .get_step(job_id, 0)
            .expect("step")
            .state
            .is_terminal());
        assert!(svc.cluster.get_node("n1").expect("n1").alloc_resources.cpus > 0);
        assert_eq!(
            svc.cluster.get_job(job_id).expect("job").state,
            JobState::Completing
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_abandoned_step_frees_its_node_once_the_node_confirms_it_gone() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let svc = test_service(&dir).await;
        let (n1, _) = spawn_step_agent(Some(Ok(Default::default())), None).await;
        let (n2, _) = spawn_cancel_recording_agent().await;
        let job_id = ended_run_keeping_n1_for_a_step(&svc, n1.port(), n2.port()).await;

        abandon_step(&svc, job_id, 0).await;

        assert_the_run_ended_and_freed_n1(&svc, job_id).await;
    }

    /// Waits for the job set up by `ended_run_keeping_n1_for_a_step` to end, then checks
    /// it took n2's failure, gave n1 back, and closed the step cancelled.
    async fn assert_the_run_ended_and_freed_n1(svc: &ControllerService, job_id: u32) {
        for _ in 0..400 {
            if svc
                .cluster
                .get_job(job_id)
                .expect("job")
                .state
                .is_terminal()
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let job = svc.cluster.get_job(job_id).expect("job");
        assert_eq!((job.state, job.exit_code), (JobState::Failed, Some(3)));
        assert_eq!(
            svc.cluster.get_node("n1").expect("n1").alloc_resources.cpus,
            0
        );
        assert_eq!(
            svc.cluster.get_step(job_id, 0).expect("step").state,
            spur_core::step::StepState::Cancelled
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_step_left_live_on_a_kept_node_ends_once_the_node_confirms_it_gone() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let svc = test_service(&dir).await;
        let (n1, _) = spawn_step_agent(Some(Ok(Default::default())), None).await;
        let (n2, _) = spawn_cancel_recording_agent().await;
        let job_id = ended_run_keeping_n1_for_a_step(&svc, n1.port(), n2.port()).await;
        let job = svc.cluster.get_job(job_id).expect("job");

        let started = confirm_steps_on_kept_nodes(&svc.cluster, &job);

        assert_eq!(started, 1);
        assert_the_run_ended_and_freed_n1(&svc, job_id).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_later_pass_does_not_wait_twice_on_one_step() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let svc = test_service(&dir).await;
        let asked = Arc::new(tokio::sync::Notify::new());
        let (n1, _) = spawn_step_agent(None, Some(asked.clone())).await;
        let (n2, _) = spawn_cancel_recording_agent().await;
        let job_id = ended_run_keeping_n1_for_a_step(&svc, n1.port(), n2.port()).await;
        let job = svc.cluster.get_job(job_id).expect("job");
        assert_eq!(confirm_steps_on_kept_nodes(&svc.cluster, &job), 1);
        asked.notified().await;

        assert_eq!(confirm_steps_on_kept_nodes(&svc.cluster, &job), 0);
    }

    #[test]
    fn only_an_agent_that_cannot_have_lost_the_step_has_the_final_word_on_it() {
        let now = Utc::now();
        let adoption = std::time::Duration::from_secs(60);
        let ago = |secs| Some(now - chrono::Duration::seconds(secs));

        assert!(
            not_found_is_final(ago(30), ago(10), now, adoption),
            "registered before the step started, so it never restarted under it"
        );
        assert!(
            !not_found_is_final(ago(10), ago(30), now, adoption),
            "back since the step started, and maybe still adopting its sessions"
        );
        assert!(
            not_found_is_final(ago(90), ago(120), now, adoption),
            "back long enough to have adopted everything"
        );
        assert!(!not_found_is_final(None, ago(30), now, adoption));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn abandoning_a_step_a_settled_agent_never_ran_is_recorded_at_once() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let svc = test_service(&dir).await;
        let never_ran = Status::not_found("this node is not running that step");
        let (n1, _) = spawn_step_agent(Some(Err(never_ran)), None).await;
        let (n2, _) = spawn_cancel_recording_agent().await;
        let job_id = ended_run_keeping_n1_for_a_step(&svc, n1.port(), n2.port()).await;
        svc.cluster
            .set_agent_start_time("n1", Utc::now() - chrono::Duration::minutes(5));

        abandon_step(&svc, job_id, 0).await;

        assert_the_run_ended_and_freed_n1(&svc, job_id).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_clean_copy_of_a_per_node_script_stops_nothing() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let svc = test_service(&dir).await;
        let (n1, _) = spawn_cancel_recording_agent().await;
        let (n2, _) = spawn_cancel_recording_agent().await;
        let per_node = running_two_node_job(&svc, "./train\n", n1.port(), n2.port()).await;
        let batch_host = running_two_node_job(&svc, "srun ./train\n", n1.port(), n2.port()).await;
        let clean_exit = |job_id, node| {
            let attempt = svc.cluster.get_job(job_id).expect("job").run_attempt;
            svc.cluster
                .node_complete(job_id, node, 0, 0, attempt)
                .expect("report")
        };

        let copy = clean_exit(per_node, "n2");
        let host = clean_exit(batch_host, "n1");

        assert!(remaining_nodes_stop(&svc.cluster, per_node, &copy, "n2").is_none());
        assert!(
            remaining_nodes_stop(&svc.cluster, batch_host, &host, "n1").is_some(),
            "the batch host's exit stops the rest"
        );
        assert_eq!(
            svc.cluster.get_job(per_node).expect("job").state,
            JobState::Running
        );
    }

    /// A lone copy ends its run under either entry, so it keeps the one that a
    /// controller predating `JobCopyExited` can still replicate.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_single_node_script_exit_writes_the_older_entry() {
        use spur_core::script_placement::ResolvedPlacement;
        use spur_core::wal::WalOperation;
        let dir = tempfile::TempDir::new().expect("tempdir");
        let svc = test_service(&dir).await;
        let job_id = running_job_owned_by(&svc, "u").await;
        assert_eq!(
            svc.cluster.get_job(job_id).expect("job").script_placement(),
            ResolvedPlacement::AllNodes
        );

        report_node_finished(&svc, job_id, "n1").await;

        let logged = logged_operations(dir.path());
        assert!(logged.iter().any(|(_, op)| matches!(op,
            WalOperation::JobNodeComplete { job_id: id, .. } if *id == job_id
        )));
        assert!(!logged
            .iter()
            .any(|(_, op)| matches!(op, WalOperation::JobCopyExited { .. })));
    }

    /// A non-primary node finishing early leaves the others to run out the grace;
    /// a job that is not in its grace still has them stopped. The ordinary job's
    /// cancel is awaited, so a cancel wrongly sent for the first would be seen too.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_partial_exit_in_grace_does_not_signal_the_other_nodes() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let svc = test_service(&dir).await;
        let (n1, n1_cancelled) = spawn_cancel_recording_agent().await;
        let (n2, n2_cancelled) = spawn_cancel_recording_agent().await;
        let script = "srun ./train\n";
        let in_grace = running_two_node_job(&svc, script, n1.port(), n2.port()).await;
        warn_of_preemption(&svc, in_grace, spur_core::partition::PreemptMode::Cancel);
        let ordinary = running_two_node_job(&svc, script, n1.port(), n2.port()).await;

        report_node_finished(&svc, in_grace, "n2").await;
        report_node_finished(&svc, ordinary, "n1").await;

        wait_for_cancel(&n2_cancelled, ordinary).await;
        assert_eq!(cancelled_jobs(&n2_cancelled), [ordinary]);
        assert!(
            n1_cancelled.lock().unwrap().is_empty(),
            "a report from a non-primary node signals nobody in a grace"
        );
        let job = svc.cluster.get_job(in_grace).expect("job");
        assert_eq!(job.state, JobState::Running);
        assert!(job.preempt_pending.is_some());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_step_refuses_a_step_on_a_node_the_grace_victim_already_released() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let svc = test_service(&dir).await;
        let (n1, _) = spawn_cancel_recording_agent().await;
        let (n2, _) = spawn_cancel_recording_agent().await;
        let job_id = running_two_node_job(&svc, "srun ./train\n", n1.port(), n2.port()).await;
        let step_id = svc
            .create_job_step(Request::new(CreateJobStepRequest {
                job_id,
                command: vec!["hostname".into()],
                num_tasks: 2,
                cpus_per_task: 1,
                user: "alice".into(),
                ..Default::default()
            }))
            .await
            .expect("both nodes are held when the step is created")
            .into_inner()
            .step_id;
        warn_of_preemption(&svc, job_id, spur_core::partition::PreemptMode::Cancel);
        report_node_finished(&svc, job_id, "n2").await;

        let err = svc
            .run_step(Request::new(RunStepRequest {
                job_id,
                command: vec!["hostname".into()],
                step_id,
                user: "alice".into(),
                ..Default::default()
            }))
            .await
            .expect_err("n2 was released, so the step must not launch onto it");

        assert_eq!(err.code(), Code::FailedPrecondition);
        assert!(
            err.message()
                .contains("node n2 already finished its part of this job"),
            "unexpected error: {}",
            err.message()
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn exec_in_job_skips_a_node_the_grace_victim_already_released() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let svc = test_service(&dir).await;
        let (n1, n1_execs) = spawn_exec_recording_agent().await;
        let (n2, n2_execs) = spawn_exec_recording_agent().await;
        let job_id = running_two_node_job(&svc, "srun ./train\n", n1.port(), n2.port()).await;
        warn_of_preemption(&svc, job_id, spur_core::partition::PreemptMode::Cancel);
        report_node_finished(&svc, job_id, "n1").await;

        svc.exec_in_job(Request::new(ExecInJobRequest {
            job_id,
            command: vec!["hostname".into()],
            user: "alice".into(),
        }))
        .await
        .expect("the command runs on the node the job still holds");

        assert!(
            n1_execs.lock().unwrap().is_empty(),
            "n1 was released and may belong to another job"
        );
        let n2_execs = n2_execs.lock().unwrap();
        assert_eq!(n2_execs.len(), 1);
        assert_eq!(n2_execs[0].job_id, job_id);
        assert_eq!(n2_execs[0].command, ["hostname"]);
    }

    /// The batch script runs on the first node only; its ending ends the job, so
    /// the companions are stopped and the job ends preempted once they report.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_primary_node_exiting_in_grace_stops_the_companions() {
        use spur_core::partition::PreemptMode;

        for mode in [PreemptMode::Cancel, PreemptMode::Requeue] {
            let dir = tempfile::TempDir::new().expect("tempdir");
            let svc = test_service(&dir).await;
            let (n1, n1_cancelled) = spawn_cancel_recording_agent().await;
            let (n2, n2_cancelled) = spawn_cancel_recording_agent().await;
            let job_id = running_two_node_job(&svc, "srun ./train\n", n1.port(), n2.port()).await;
            warn_of_preemption(&svc, job_id, mode);

            report_node_finished(&svc, job_id, "n1").await;

            wait_for_cancel(&n2_cancelled, job_id).await;
            assert_eq!(cancelled_jobs(&n2_cancelled), [job_id], "{mode:?}");
            assert!(n1_cancelled.lock().unwrap().is_empty(), "{mode:?}");
            assert_eq!(
                svc.cluster.get_job(job_id).expect("job").state,
                JobState::Running,
                "{mode:?}: the companion has not reported yet"
            );

            report_node_finished(&svc, job_id, "n2").await;

            let job = svc.cluster.get_job(job_id).expect("job");
            assert_eq!(job.preempted_by, Some(99), "{mode:?}");
            let expected = if mode == PreemptMode::Cancel {
                JobState::Cancelled
            } else {
                JobState::Pending
            };
            assert_eq!(job.state, expected, "{mode:?}");
        }
    }

    /// Distinct from the defaults and from each other, so a cancel carrying the
    /// wrong wait is told apart.
    fn kill_wait_config() -> spur_core::config::SlurmConfig {
        spur_core::config::SlurmConfig::load_from_str(
            "cluster_name = \"test\"\n\
             [controller]\nfirst_job_id = 1\n\
             [[partitions]]\nname = \"default\"\ndefault = true\nnodes = \"ALL\"\n\
             [scheduler]\nkill_wait_secs = 7\ntimeout_kill_wait_secs = 40\n",
        )
        .unwrap()
    }

    fn record_node_report(
        svc: &ControllerService,
        job_id: u32,
        node: &str,
    ) -> crate::cluster::NodeCompleteResult {
        let run_attempt = svc.cluster.get_job(job_id).expect("job").run_attempt;
        svc.cluster
            .node_complete(job_id, node, 0, 0, run_attempt)
            .expect("node report recorded")
    }

    fn cancels_seen(cancelled: &CancelLog) -> Vec<(u32, i32, u32)> {
        cancelled
            .lock()
            .unwrap()
            .iter()
            .map(|r| (r.job_id, r.signal, r.kill_wait_secs))
            .collect()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_remaining_nodes_get_a_graceful_cancel_with_the_kill_wait() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let svc = test_service_with(&dir, kill_wait_config()).await;
        let (n1, _) = spawn_cancel_recording_agent().await;
        let (n2, n2_cancelled) = spawn_cancel_recording_agent().await;
        let job_id = running_two_node_job(&svc, "srun ./train\n", n1.port(), n2.port()).await;

        let result = record_node_report(&svc, job_id, "n1");
        remaining_nodes_stop(&svc.cluster, job_id, &result, "n1")
            .expect("the batch script's node ended; the companion is stopped")
            .await;

        assert_eq!(cancels_seen(&n2_cancelled), [(job_id, 0, 7)]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_remaining_nodes_of_a_timed_out_job_get_the_timeout_wait() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let svc = test_service_with(&dir, kill_wait_config()).await;
        let (n1, _) = spawn_cancel_recording_agent().await;
        let (n2, n2_cancelled) = spawn_cancel_recording_agent().await;
        let job_id = running_two_node_job(&svc, "srun ./train\n", n1.port(), n2.port()).await;
        let run_attempt = svc.cluster.get_job(job_id).expect("job").run_attempt;
        assert!(svc
            .cluster
            .expire_time_limit(job_id, run_attempt, Utc::now())
            .expect("expiry recorded"));

        let result = record_node_report(&svc, job_id, "n1");
        remaining_nodes_stop(&svc.cluster, job_id, &result, "n1")
            .expect("the companion is stopped")
            .await;

        assert_eq!(cancels_seen(&n2_cancelled), [(job_id, 0, 40)]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_companion_reporting_in_grace_stops_nothing() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let svc = test_service_with(&dir, kill_wait_config()).await;
        let (n1, n1_cancelled) = spawn_cancel_recording_agent().await;
        let (n2, n2_cancelled) = spawn_cancel_recording_agent().await;
        let job_id = running_two_node_job(&svc, "srun ./train\n", n1.port(), n2.port()).await;
        warn_of_preemption(&svc, job_id, spur_core::partition::PreemptMode::Cancel);

        let result = record_node_report(&svc, job_id, "n2");

        assert_eq!(result, crate::cluster::NodeCompleteResult::InGrace);
        assert!(remaining_nodes_stop(&svc.cluster, job_id, &result, "n2").is_none());
        assert!(n1_cancelled.lock().unwrap().is_empty());
        assert!(n2_cancelled.lock().unwrap().is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_batch_scripts_node_reporting_in_grace_sends_the_graceful_cancel() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let svc = test_service_with(&dir, kill_wait_config()).await;
        let (n1, n1_cancelled) = spawn_cancel_recording_agent().await;
        let (n2, n2_cancelled) = spawn_cancel_recording_agent().await;
        let job_id = running_two_node_job(&svc, "srun ./train\n", n1.port(), n2.port()).await;
        warn_of_preemption(&svc, job_id, spur_core::partition::PreemptMode::Cancel);

        let result = record_node_report(&svc, job_id, "n1");

        assert_eq!(result, crate::cluster::NodeCompleteResult::InGrace);
        remaining_nodes_stop(&svc.cluster, job_id, &result, "n1")
            .expect("the primary ended; the companion is stopped")
            .await;
        assert_eq!(cancels_seen(&n2_cancelled), [(job_id, 0, 7)]);
        assert!(n1_cancelled.lock().unwrap().is_empty());
    }

    #[test]
    fn only_a_completing_or_in_grace_report_has_stragglers_to_stop() {
        use crate::cluster::NodeCompleteResult;

        let mut job = spur_core::job::Job::new(1, spur_core::job::JobSpec::default());
        job.spec.script = Some("srun ./train\n".into());
        job.allocated_nodes = vec!["n1".into(), "n2".into()];
        job.node_completions.insert(
            "n2".into(),
            spur_core::job::NodeCompletion { code: 0, signal: 0 },
        );

        assert_eq!(
            stragglers_after_report(&job, &NodeCompleteResult::Completing, "n2"),
            ["n1".to_string()],
            "a completing job stops the rest whichever node reported"
        );
        assert!(
            stragglers_after_report(&job, &NodeCompleteResult::InGrace, "n2").is_empty(),
            "in a grace a companion's report is a step event"
        );
        for result in [
            NodeCompleteResult::StillRunning,
            NodeCompleteResult::AlreadyTerminal,
            NodeCompleteResult::StaleReport,
            NodeCompleteResult::AllDone {
                state: JobState::Completed,
                exit_code: 0,
            },
        ] {
            assert!(stragglers_after_report(&job, &result, "n2").is_empty());
        }
    }

    #[test]
    fn only_a_report_that_ends_the_run_has_stragglers_to_stop() {
        let exit = |code, signal| spur_core::job::NodeCompletion { code, signal };
        let mut job = spur_core::job::Job::new(1, spur_core::job::JobSpec::default());
        job.allocated_nodes = vec!["n1".into(), "n2".into(), "n3".into()];
        job.node_completions.insert("n1".into(), exit(0, 0));

        job.spec.script = Some("./train\n".into());
        assert!(
            ended_run_stragglers(&job, "n1", false).is_empty(),
            "one copy of a per-node script ending cleanly ends nothing"
        );
        job.first_failed_node = Some("n1".into());
        assert_eq!(
            ended_run_stragglers(&job, "n1", false),
            ["n2", "n3"],
            "the first failed copy ends a per-node run"
        );
        job.node_completions.insert("n2".into(), exit(0, 15));
        assert!(
            ended_run_stragglers(&job, "n2", false).is_empty(),
            "a stopped copy's exit stops nothing more"
        );
        assert_eq!(
            ended_run_stragglers(&job, "n1", false),
            ["n3"],
            "a retry of the failure stops what is still held"
        );

        job.first_failed_node = None;
        job.spec.script = Some("srun ./train\n".into());
        assert_eq!(ended_run_stragglers(&job, "n2", false), ["n3"]);
    }

    #[test]
    fn in_a_grace_only_the_batch_scripts_node_ends_the_job() {
        let reported = |node: &str| {
            let mut job = spur_core::job::Job::new(1, spur_core::job::JobSpec::default());
            job.spec.script = Some("srun ./train\n".into());
            job.allocated_nodes = vec!["n1".into(), "n2".into()];
            job.node_completions.insert(
                node.into(),
                spur_core::job::NodeCompletion { code: 0, signal: 0 },
            );
            job
        };

        assert!(
            ended_run_stragglers(&reported("n2"), "n2", true).is_empty(),
            "a companion's report signals nobody"
        );
        assert_eq!(
            ended_run_stragglers(&reported("n1"), "n1", true),
            ["n2".to_string()],
            "the primary's report stops the rest"
        );
    }

    fn cancelled_jobs(cancelled: &CancelLog) -> Vec<u32> {
        cancelled.lock().unwrap().iter().map(|r| r.job_id).collect()
    }

    async fn wait_for_cancel(cancelled: &CancelLog, job_id: u32) {
        for _ in 0..400 {
            if cancelled_jobs(cancelled).contains(&job_id) {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        panic!("no cancel for job {job_id} arrived");
    }

    /// A node that already reported has no supervisor left to answer a
    /// recovery probe, which must not read as a lost cohort.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stepd_recovery_probe_ignores_a_node_that_already_reported_in_grace() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let svc = test_service_with_node_identity(&dir).await;
        let finished = spawn_probe_agent(false).await;
        let alive = spawn_probe_agent(true).await;
        let job_id = running_two_node_job(&svc, "./train\n", finished.port(), alive.port()).await;
        warn_of_preemption(&svc, job_id, spur_core::partition::PreemptMode::Cancel);
        report_node_finished(&svc, job_id, "n1").await;
        let run_attempt = svc.cluster.get_job(job_id).expect("job").run_attempt;

        let probe = svc
            .probe_stepd_recovery("n2", job_id, run_attempt, spur_core::step::STEP_BATCH)
            .await
            .expect("probe");

        assert!(
            matches!(probe, StepdRecoveryProbe::Retained),
            "only n2 still holds the job, and it is alive"
        );
    }

    /// A finished copy's node stays charged, but has no supervisor left either.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stepd_recovery_probe_ignores_a_node_whose_copy_finished() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let svc = test_service_with_node_identity(&dir).await;
        let finished = spawn_probe_agent(false).await;
        let alive = spawn_probe_agent(true).await;
        let job_id = running_two_node_job(&svc, "./train\n", finished.port(), alive.port()).await;
        report_node_finished(&svc, job_id, "n1").await;
        let job = svc.cluster.get_job(job_id).expect("job");
        assert!(job.is_held_on("n1"));

        let probe = svc
            .probe_stepd_recovery("n2", job_id, job.run_attempt, spur_core::step::STEP_BATCH)
            .await
            .expect("probe");

        assert!(
            matches!(probe, StepdRecoveryProbe::Retained),
            "only n2 still runs the job, and it is alive"
        );
    }

    // A cohort whose reporter stops retrying is never cleared by the normal
    // report-and-clear path; the bookkeeping map must self-prune instead of
    // growing forever.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stepd_recovery_cohort_map_prunes_entries_abandoned_by_their_reporter() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let svc = test_service_with_node_identity(&dir).await;
        svc.incomplete_stepd_recoveries.lock().await.insert(
            (1, 1),
            StepdRecoveryCohortState::Tracking(
                std::time::Instant::now() - STEPD_RECOVERY_COHORT_GRACE * 10,
            ),
        );

        svc.claim_stepd_recovery_fence(2, 1).await;

        assert!(
            !svc.incomplete_stepd_recoveries
                .lock()
                .await
                .contains_key(&(1, 1)),
            "an abandoned cohort entry must be swept once it's far past its grace period"
        );
    }

    // A fence whose reporter never comes back leaves the cohort marked Fencing;
    // that entry must expire too, or the run is never fenceable again.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stepd_recovery_cohort_map_expires_an_abandoned_fencing_entry() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let svc = test_service_with_node_identity(&dir).await;
        svc.incomplete_stepd_recoveries.lock().await.insert(
            (1, 1),
            StepdRecoveryCohortState::Fencing(
                std::time::Instant::now() - STEPD_RECOVERY_COHORT_GRACE * 10,
            ),
        );

        svc.claim_stepd_recovery_fence(2, 1).await;

        assert!(
            !svc.incomplete_stepd_recoveries
                .lock()
                .await
                .contains_key(&(1, 1)),
            "an abandoned fencing entry must be swept once it's far past its grace period"
        );

        assert!(
            !svc.claim_stepd_recovery_fence(1, 1).await,
            "a swept run starts a fresh cohort, so its first claim only tracks"
        );
        assert!(
            matches!(
                svc.incomplete_stepd_recoveries.lock().await.get(&(1, 1)),
                Some(StepdRecoveryCohortState::Tracking(_))
            ),
            "the same run must be claimable for fencing again rather than stay stuck fencing"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stepd_recovery_fences_a_cohort_that_exhausted_its_grace_period() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let svc = test_service_with_node_identity(&dir).await;
        let job_id = running_job_owned_by(&svc, "alice").await;
        let agent = spawn_probe_agent(false).await;
        point_node_at_probe_agent(&svc, "n1", agent.port()).await;
        let run_attempt = svc
            .cluster
            .get_job(job_id)
            .expect("running job")
            .run_attempt;
        svc.incomplete_stepd_recoveries.lock().await.insert(
            (job_id, run_attempt),
            StepdRecoveryCohortState::Tracking(
                std::time::Instant::now() - STEPD_RECOVERY_COHORT_GRACE,
            ),
        );

        let response = svc
            .report_stepd_recovery(Request::new(stepd_recovery_request(
                &svc,
                "n1",
                job_id,
                run_attempt,
                false,
            )))
            .await
            .expect("expired cohort report")
            .into_inner();
        assert!(!response.retained);
        assert!(response.fenced);
        assert_eq!(
            svc.cluster.get_job(job_id).expect("requeued job").state,
            JobState::Pending
        );
    }

    // The triple the agent branches on: anything but retained-with-no-message
    // makes it stop the supervisor and hand back the node's allocation.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_expired_cohort_retains_a_suspended_run_instead_of_fencing_it() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let svc = test_service_with_node_identity(&dir).await;
        let job_id = running_job_owned_by(&svc, "alice").await;
        let agent = spawn_probe_agent(false).await;
        point_node_at_probe_agent(&svc, "n1", agent.port()).await;
        let run_attempt = svc
            .cluster
            .get_job(job_id)
            .expect("running job")
            .run_attempt;
        svc.incomplete_stepd_recoveries.lock().await.insert(
            (job_id, run_attempt),
            StepdRecoveryCohortState::Tracking(
                std::time::Instant::now() - STEPD_RECOVERY_COHORT_GRACE,
            ),
        );
        svc.cluster
            .preempt_job(
                job_id,
                run_attempt,
                spur_core::partition::PreemptMode::Suspend,
            )
            .expect("suspend the running job");

        // Pin the branch: the retain response is also what a complete cohort
        // returns, so without this the assertions below would not prove it.
        assert!(matches!(
            svc.probe_stepd_recovery("n1", job_id, run_attempt, spur_core::step::STEP_BATCH)
                .await
                .expect("probe the suspended run"),
            StepdRecoveryProbe::Incomplete { .. }
        ));

        let response = svc
            .report_stepd_recovery(Request::new(stepd_recovery_request(
                &svc,
                "n1",
                job_id,
                run_attempt,
                false,
            )))
            .await
            .expect("suspended run report")
            .into_inner();

        assert!(
            response.retained,
            "a suspended run is alive, so its supervisor must be kept"
        );
        assert!(!response.fenced);
        assert!(
            response.message.is_empty(),
            "a message here makes the agent re-report every two seconds forever"
        );
        assert_eq!(
            svc.cluster.get_job(job_id).expect("job").state,
            JobState::Suspended,
            "the run must be left exactly as it was found"
        );
    }

    /// A job that actually completed while spurd was down must land as
    /// Completed even with a stale, expired recovery cohort entry racing it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn completion_during_spurd_downtime_wins_over_a_racing_recovery_fence() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let svc = test_service_with_node_identity(&dir).await;
        let job_id = running_job_owned_by(&svc, "alice").await;
        let run_attempt = svc
            .cluster
            .get_job(job_id)
            .expect("running job")
            .run_attempt;

        svc.cluster
            .node_complete(job_id, "n1", 0, 0, run_attempt)
            .expect("node completion accepted");
        assert_eq!(
            svc.cluster.get_job(job_id).expect("completed job").state,
            JobState::Completed
        );

        svc.incomplete_stepd_recoveries.lock().await.insert(
            (job_id, run_attempt),
            StepdRecoveryCohortState::Tracking(
                std::time::Instant::now() - STEPD_RECOVERY_COHORT_GRACE,
            ),
        );
        let outcome = svc
            .fence_stepd_recovery(job_id, run_attempt)
            .await
            .expect("fencing a terminal job must not error");
        assert!(
            matches!(outcome, StepdFenceOutcome::Stale),
            "fencing must no-op once the job already reached a terminal state"
        );
        assert_eq!(
            svc.cluster.get_job(job_id).expect("still completed").state,
            JobState::Completed,
            "a racing fence must not undo a real completion"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stale_stepd_descriptor_fences_the_matching_active_attempt() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let svc = test_service_with_node_identity(&dir).await;
        let job_id = running_job_owned_by(&svc, "alice").await;
        let agent = spawn_probe_agent(false).await;
        point_node_at_probe_agent(&svc, "n1", agent.port()).await;
        let run_attempt = svc
            .cluster
            .get_job(job_id)
            .expect("running job")
            .run_attempt;

        let response = svc
            .report_stepd_recovery(Request::new(stepd_recovery_request(
                &svc,
                "n1",
                job_id,
                run_attempt,
                true,
            )))
            .await
            .expect("stale descriptor report")
            .into_inner();
        assert!(!response.retained);
        assert!(response.fenced);
        assert_eq!(
            svc.cluster.get_job(job_id).expect("requeued job").state,
            JobState::Pending
        );
    }

    // Exercises the requeue RPC boundary: gRPC status mapping (auth vs. state
    // precondition) and the requeued-count response the CLI relies on.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn requeue_job_rpc_reports_count_and_maps_errors() {
        use spur_core::resource::{ResourceAllocations, ResourceSet};
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        svc.cluster
            .register_node(
                "n1".into(),
                "n1".into(),
                ResourceSet {
                    cpus: 8,
                    memory_mb: 16000,
                    ..Default::default()
                },
                "127.0.0.1".into(),
                6818,
                String::new(),
                String::new(),
                spur_core::node::NodeSource::NativeHost,
                std::collections::HashMap::new(),
                Vec::new(),
                true,
            )
            .unwrap();
        for _ in 0..200 {
            if svc.cluster.get_node("n1").is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }

        let spec = spur_core::job::JobSpec {
            name: "rq".into(),
            user: "alice".into(),
            num_nodes: 1,
            num_tasks: 1,
            cpus_per_task: 1,
            work_dir: "/tmp".into(),
            ..Default::default()
        };
        let job_id = svc.cluster.submit_job(spec).unwrap().job_id;
        for _ in 0..200 {
            if svc.cluster.get_job(job_id).is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }

        // Unknown job -> FailedPrecondition (non-auth cluster error).
        let err = svc
            .requeue_job(Request::new(RequeueJobRequest {
                job_id: 999_999,
                user: "alice".into(),
                hold: false,
            }))
            .await
            .expect_err("unknown job must error");
        assert_eq!(err.code(), Code::FailedPrecondition);

        // Wrong user -> PermissionDenied (auth precedes the state checks).
        let err = svc
            .requeue_job(Request::new(RequeueJobRequest {
                job_id,
                user: "mallory".into(),
                hold: false,
            }))
            .await
            .expect_err("non-owner must be denied");
        assert_eq!(err.code(), Code::PermissionDenied);

        // Drive to terminal, then a valid owner requeue succeeds and reports the count.
        let res = ResourceAllocations::with_scalar(1, 1000);
        let per_node: std::collections::HashMap<_, _> =
            [("n1".to_string(), res.clone())].into_iter().collect();
        svc.cluster
            .start_job(job_id, vec!["n1".into()], res, per_node)
            .unwrap();
        for _ in 0..200 {
            if svc.cluster.get_job(job_id).map(|j| j.state) == Some(JobState::Running) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        svc.cluster
            .complete_job(job_id, 0, JobState::Completed)
            .unwrap();
        for _ in 0..200 {
            if svc.cluster.get_job(job_id).map(|j| j.state) == Some(JobState::Completed) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }

        let resp = svc
            .requeue_job(Request::new(RequeueJobRequest {
                job_id,
                user: "alice".into(),
                hold: false,
            }))
            .await
            .expect("owner requeue must succeed")
            .into_inner();
        assert_eq!(resp.requeued, 1);
        assert!(resp.skipped.is_empty());
    }

    // Exercises the cancel RPC boundary. The operator relies on NotFound and
    // FailedPrecondition to tell "nothing left to cancel" from a real failure.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancel_job_rpc_maps_errors() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;

        let spec = spur_core::job::JobSpec {
            name: "cancel".into(),
            user: "alice".into(),
            num_nodes: 1,
            num_tasks: 1,
            cpus_per_task: 1,
            work_dir: "/tmp".into(),
            ..Default::default()
        };
        let job_id = svc.cluster.submit_job(spec).unwrap().job_id;
        for _ in 0..200 {
            if svc.cluster.get_job(job_id).is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }

        let cancel = |job_id: u32, user: &str| {
            Request::new(CancelJobRequest {
                job_id,
                signal: 0,
                user: user.into(),
            })
        };

        let err = svc
            .cancel_job(cancel(999_999, "alice"))
            .await
            .expect_err("unknown job must error");
        assert_eq!(err.code(), Code::NotFound);
        assert_eq!(err.message(), "job 999999 not found");

        let err = svc
            .cancel_job(cancel(job_id, "mallory"))
            .await
            .expect_err("non-owner must be denied");
        assert_eq!(err.code(), Code::PermissionDenied);

        svc.cancel_job(cancel(job_id, "alice"))
            .await
            .expect("owner cancel must succeed");
        for _ in 0..200 {
            if job_state(&svc.cluster, job_id) == Some(JobState::Cancelled) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }

        let err = svc
            .cancel_job(cancel(job_id, "alice"))
            .await
            .expect_err("a terminal job must not be cancelled twice");
        assert_eq!(err.code(), Code::FailedPrecondition);
        assert_eq!(err.message(), format!("job {job_id} is already Cancelled"));
    }

    // An authenticated non-admin cannot requeue another user's job by setting user="root" on
    // the wire. authoritative_user overwrites the field before the owner check.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn requeue_job_rejects_spoofed_root_from_authenticated_non_admin() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        let job_id = running_job_owned_by(&svc, "ubuntu").await;

        let mut req = Request::new(RequeueJobRequest {
            job_id,
            user: "root".into(), // spoof admin on the wire
            hold: false,
        });
        req.extensions_mut().insert(viewer("mallory", false));

        let err = svc
            .requeue_job(req)
            .await
            .expect_err("a spoofed root claim must not bypass the ownership check");
        assert_eq!(err.code(), Code::PermissionDenied);
    }

    // A verified admin (whose username is not literally "root") can requeue any job.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn requeue_job_admin_override_uses_verified_identity_not_wire_root() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        let job_id = running_job_owned_by(&svc, "ubuntu").await;

        // A verified admin (name != "root") may requeue another user's job.
        let mut admin_req = Request::new(RequeueJobRequest {
            job_id,
            hold: false,
            ..Default::default()
        });
        admin_req.extensions_mut().insert(viewer("carol", true));
        assert!(
            svc.requeue_job(admin_req).await.is_ok(),
            "a verified admin (non-root) must be able to requeue any job"
        );

        // An unauthenticated caller cannot claim admin by putting user="root" on the wire.
        let err = svc
            .requeue_job(Request::new(RequeueJobRequest {
                job_id,
                user: "root".into(),
                hold: false,
            }))
            .await
            .expect_err("claiming root without a credential must not bypass ownership");
        assert_eq!(err.code(), Code::PermissionDenied);
    }

    // A step must NOT be created when the target node is allocated but unregistered: address
    // resolution runs first and returns a retryable Unavailable, so the client's retries can't
    // each leak a step.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn create_job_step_unregistered_target_creates_no_step() {
        use spur_core::resource::{ResourceAllocations, ResourceSet};
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;

        svc.cluster
            .register_node(
                "n1".into(),
                "n1".into(),
                ResourceSet {
                    cpus: 8,
                    memory_mb: 16000,
                    ..Default::default()
                },
                "127.0.0.1".into(),
                6818,
                String::new(),
                String::new(),
                spur_core::node::NodeSource::NativeHost,
                std::collections::HashMap::new(),
                Vec::new(),
                true,
            )
            .unwrap();
        for _ in 0..200 {
            if svc.cluster.get_node("n1").is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }

        let mut spec = spur_core::job::JobSpec {
            name: "leak".into(),
            user: "u".into(),
            num_nodes: 1,
            num_tasks: 1,
            cpus_per_task: 1,
            work_dir: "/tmp".into(),
            ..Default::default()
        };
        spec.srun_job = true;
        let job_id = svc.cluster.submit_job(spec).unwrap().job_id;
        // Allocate to a real node plus a ghost node that is never registered.
        let res = ResourceAllocations::with_scalar(2, 4000);
        let per_node: std::collections::HashMap<_, _> = [
            ("n1".to_string(), res.clone()),
            ("ghost".to_string(), res.clone()),
        ]
        .into_iter()
        .collect();
        svc.cluster
            .start_job(job_id, vec!["n1".into(), "ghost".into()], res, per_node)
            .unwrap();
        for _ in 0..200 {
            if svc.cluster.get_job(job_id).map(|j| j.state) == Some(JobState::Running) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }

        let steps_before = svc.cluster.get_steps(job_id).len();
        // Simulate the client's retry loop: each attempt returns retryable Unavailable and must
        // leave the step count unchanged (the pre-fix bug created one step per attempt).
        for _ in 0..5 {
            let err = svc
                .create_job_step(Request::new(CreateJobStepRequest {
                    job_id,
                    command: vec!["hostname".into()],
                    num_tasks: 1,
                    cpus_per_task: 1,
                    overlap: true,
                    pty: true,
                    winsize: None,
                    node: "ghost".into(),
                    user: "u".into(),
                    ..Default::default()
                }))
                .await
                .expect_err("unregistered target must fail");
            assert_eq!(err.code(), Code::Unavailable);
        }
        assert_eq!(
            svc.cluster.get_steps(job_id).len(),
            steps_before,
            "no step should be created when the target node is unregistered"
        );
    }

    // exec_in_job and create_job_step are what keep job_entry (backing
    // exec_in_job and interactive_session/attach) and the step-dispatch path
    // from ever reaching a node before its LaunchJob is confirmed: both
    // reject here, before any node is even resolved, for a job that hasn't
    // reached Running. Pin that both gates actually exist and fire, since
    // confirm_dispatch_on_nodes closing the race for those RPCs depends on
    // this check never being bypassed or accidentally dropped.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn exec_in_job_rejects_when_job_not_running() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;

        let spec = spur_core::job::JobSpec {
            name: "pending-exec".into(),
            user: "u".into(),
            num_nodes: 1,
            num_tasks: 1,
            cpus_per_task: 1,
            work_dir: "/tmp".into(),
            ..Default::default()
        };
        let job_id = svc.cluster.submit_job(spec).unwrap().job_id;

        let err = svc
            .exec_in_job(Request::new(ExecInJobRequest {
                job_id,
                command: vec!["hostname".into()],
                user: "u".into(),
            }))
            .await
            .expect_err("a still-Pending job must not be exec'd into");
        assert_eq!(err.code(), Code::FailedPrecondition);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn create_job_step_rejects_when_job_not_running() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;

        let mut spec = spur_core::job::JobSpec {
            name: "pending-step".into(),
            user: "u".into(),
            num_nodes: 1,
            num_tasks: 1,
            cpus_per_task: 1,
            work_dir: "/tmp".into(),
            ..Default::default()
        };
        spec.srun_job = true;
        let job_id = svc.cluster.submit_job(spec).unwrap().job_id;

        let err = svc
            .create_job_step(Request::new(CreateJobStepRequest {
                job_id,
                command: vec!["hostname".into()],
                user: "u".into(),
                num_tasks: 1,
                cpus_per_task: 1,
                overlap: true,
                pty: false,
                winsize: None,
                node: String::new(),
                ..Default::default()
            }))
            .await
            .expect_err("a still-Pending job must not accept a new step");
        assert_eq!(err.code(), Code::FailedPrecondition);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn create_job_step_rejects_a_changed_fabric_binding() {
        use spur_core::device::Device;
        use spur_core::fabric::{FabricObservation, ObservationStatus};
        use spur_core::resource::{
            AllocatedDevice, DeviceTopology, ResourceAllocations, ResourceSet,
        };
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        let register = |domain: &str| {
            let fabric = FabricObservation {
                source: "test".into(),
                status: ObservationStatus::Consistent,
                physical_domain_id: Some("rack".into()),
                fabric_domain_id: Some(domain.into()),
                endpoint_id: Some("1".into()),
                physical_capacity: Some(8),
                fabric_capacity: Some(1),
                active_endpoints: vec!["1".into()],
                local_endpoints: vec!["1".into()],
                ..Default::default()
            };
            let gpu = Device {
                gres_name: "gpu".into(),
                device_type: "test".into(),
                stable_id: 42,
                index: 0,
                topology: Some(DeviceTopology {
                    fabric: Some(fabric),
                    ..Default::default()
                }),
                numa_node: None,
                affinity_cpus: Vec::new(),
            };
            svc.cluster
                .register_node(
                    "n1".into(),
                    "n1".into(),
                    ResourceSet {
                        cpus: 8,
                        memory_mb: 16000,
                        generation: 7,
                        fabric_binding_version: 1,
                        devices: vec![gpu],
                        ..Default::default()
                    },
                    "127.0.0.1".into(),
                    6818,
                    String::new(),
                    String::new(),
                    spur_core::node::NodeSource::NativeHost,
                    std::collections::HashMap::new(),
                    Vec::new(),
                    true,
                )
                .unwrap();
        };
        let domain_is = |domain: &str| {
            svc.cluster.get_node("n1").is_some_and(|node| {
                node.total_resources.devices[0]
                    .topology
                    .as_ref()
                    .and_then(|t| t.fabric.as_ref())
                    .and_then(|f| f.fabric_domain_id.as_deref())
                    == Some(domain)
            })
        };
        async fn settle(done: impl Fn() -> bool) {
            for _ in 0..200 {
                if done() {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        }
        register("15");
        settle(|| domain_is("15")).await;
        let view = svc.cluster.fabric_view(chrono::Utc::now());
        let mut allocation = ResourceAllocations::with_scalar(1, 1000);
        allocation.generation = 7;
        allocation
            .devices
            .insert("gpu".into(), vec![AllocatedDevice::injectable(42)]);
        allocation.fabric_binding = Some(
            spur_core::fabric_binding::FabricBinding::for_allocation(
                &view.blocks[0],
                "n1",
                &allocation,
            )
            .unwrap(),
        );
        let spec = spur_core::job::JobSpec {
            name: "bound".into(),
            user: "ubuntu".into(),
            num_nodes: 1,
            num_tasks: 1,
            cpus_per_task: 1,
            work_dir: "/tmp".into(),
            gpus: Some(spur_core::gpu_request::GpuRequest::new(1, None)),
            constraint: Some("same(gpu.fabric_domain_id)".into()),
            ..Default::default()
        };
        let job_id = svc.cluster.submit_job(spec).unwrap().job_id;
        let per_node = [("n1".to_string(), allocation.clone())]
            .into_iter()
            .collect();
        svc.cluster
            .start_job(job_id, vec!["n1".into()], allocation, per_node)
            .unwrap();
        settle(|| svc.cluster.get_job(job_id).map(|j| j.state) == Some(JobState::Running)).await;
        let step = || {
            svc.create_job_step(Request::new(CreateJobStepRequest {
                job_id,
                command: vec!["hostname".into()],
                user: "ubuntu".into(),
                num_tasks: 1,
                cpus_per_task: 1,
                overlap: true,
                ..Default::default()
            }))
        };
        step().await.expect("the binding still matches");
        register("16");
        settle(|| domain_is("16")).await;
        let err = step()
            .await
            .expect_err("the bound GPU moved to another domain");
        assert_eq!(err.code(), Code::FailedPrecondition);
        assert!(err.message().contains("fabric"), "{err}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_create_job_step_never_hands_out_a_duplicate_step_id() {
        // Two clients handed the same id land on one supervisor session and
        // destroy each other's state.
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        let job_id = running_job_owned_by(&svc, "ubuntu").await;

        let calls = (0..8).map(|_| {
            let svc = svc.clone();
            tokio::spawn(async move {
                svc.create_job_step(Request::new(CreateJobStepRequest {
                    job_id,
                    command: vec!["hostname".into()],
                    user: "ubuntu".into(),
                    num_tasks: 1,
                    cpus_per_task: 1,
                    overlap: true,
                    ..Default::default()
                }))
                .await
                .map(|resp| resp.into_inner().step_id)
            })
        });

        let mut ids = Vec::new();
        for call in calls.collect::<Vec<_>>() {
            ids.push(call.await.expect("task").expect("step creation"));
        }
        ids.sort_unstable();
        assert_eq!(
            ids,
            (0..8).collect::<Vec<u32>>(),
            "ids must be distinct and contiguous, not reused or skipped"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn create_job_step_caps_the_stored_name() {
        use spur_core::step::MAX_STEP_NAME_BYTES;

        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        let job_id = running_job_owned_by(&svc, "ubuntu").await;

        svc.create_job_step(Request::new(CreateJobStepRequest {
            job_id,
            command: vec!["python".into(), "-c".into(), "€".repeat(40_000)],
            user: "ubuntu".into(),
            num_tasks: 1,
            cpus_per_task: 1,
            overlap: true,
            ..Default::default()
        }))
        .await
        .expect("step creation must succeed");

        let stored = svc.cluster.get_steps(job_id);
        let step = stored
            .iter()
            .find(|s| spur_core::step::is_user_step(s.step_id))
            .expect("the srun step must be recorded");
        assert!(
            step.name.len() <= MAX_STEP_NAME_BYTES,
            "stored name is {} bytes",
            step.name.len()
        );
        assert!(step.name.starts_with("python -c "), "{}", step.name);
        assert!(step.name.ends_with("..."), "{}", step.name);

        let resp = svc
            .get_job_steps(Request::new(GetJobStepsRequest { job_id }))
            .await
            .expect("steps must be readable")
            .into_inner();
        let wire = resp
            .steps
            .iter()
            .find(|s| spur_core::step::is_user_step(s.step_id))
            .expect("the srun step must be served");
        assert_eq!(wire.name, step.name);

        // Entries are serialized when proposed, so capping in the apply path
        // instead would leave the raw argv here and diverge a mixed quorum.
        let proposed = read_job_step_create_name(dir.path());
        assert_eq!(proposed, step.name);
    }

    fn read_job_step_create_name(state_dir: &std::path::Path) -> String {
        use crate::raft::SpurTypeConfig;
        use openraft::{Entry, EntryPayload};
        use spur_core::wal::WalOperation;

        let log_dir = state_dir.join("raft").join("log");
        let mut names: Vec<String> = std::fs::read_dir(&log_dir)
            .expect("raft log dir must exist")
            .map(|e| std::fs::read(e.expect("log entry").path()).expect("read log entry"))
            .map(|raw| {
                serde_json::from_slice::<Entry<SpurTypeConfig>>(&raw).expect("decode log entry")
            })
            .filter_map(|entry| match entry.payload {
                EntryPayload::Normal(WalOperation::JobStepCreate { step })
                    if spur_core::step::is_user_step(step.step_id) =>
                {
                    Some(step.name)
                }
                _ => None,
            })
            .collect();
        assert_eq!(names.len(), 1, "expected exactly one user-step propose");
        names.remove(0)
    }

    /// Submit and start a single-node job owned by `owner`, returning its id.
    async fn running_job_owned_by(svc: &ControllerService, owner: &str) -> u32 {
        running_job_owned_by_inner(svc, owner, false, None).await
    }

    async fn running_cluster_job_owned_by(svc: &ControllerService, owner: &str) -> u32 {
        let k8s = spur_core::k8s_job::K8sJobSpec {
            name: "cluster".into(),
            distro: spur_core::k8s_job::K8sDistro::K0s,
            control_plane: 1,
            submit_grant_unverifiable: false,
        };
        running_job_owned_by_inner(svc, owner, false, Some(k8s)).await
    }

    /// Like `running_job_owned_by`, but flags the job as interactive so the
    /// keepalive handler treats it as reapable (and thus records last-seen).
    async fn running_interactive_job_owned_by(svc: &ControllerService, owner: &str) -> u32 {
        running_job_owned_by_inner(svc, owner, true, None).await
    }

    async fn running_job_owned_by_inner(
        svc: &ControllerService,
        owner: &str,
        interactive: bool,
        k8s: Option<spur_core::k8s_job::K8sJobSpec>,
    ) -> u32 {
        use spur_core::resource::{ResourceAllocations, ResourceSet};

        svc.cluster
            .register_node(
                "n1".into(),
                "n1".into(),
                ResourceSet {
                    cpus: 8,
                    memory_mb: 16000,
                    ..Default::default()
                },
                "127.0.0.1".into(),
                6818,
                String::new(),
                String::new(),
                spur_core::node::NodeSource::NativeHost,
                std::collections::HashMap::new(),
                Vec::new(),
                true,
            )
            .unwrap();
        for _ in 0..200 {
            if svc.cluster.get_node("n1").is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }

        let spec = spur_core::job::JobSpec {
            name: "owned".into(),
            user: owner.into(),
            num_nodes: 1,
            num_tasks: 1,
            cpus_per_task: 1,
            work_dir: "/tmp".into(),
            interactive,
            exclusive: k8s.is_some(),
            k8s,
            ..Default::default()
        };
        let job_id = svc.cluster.submit_job(spec).unwrap().job_id;

        let res = ResourceAllocations::with_scalar(1, 1000);
        let per_node: std::collections::HashMap<_, _> =
            [("n1".to_string(), res.clone())].into_iter().collect();
        svc.cluster
            .start_job(job_id, vec!["n1".into()], res, per_node)
            .unwrap();
        for _ in 0..200 {
            if svc.cluster.get_job(job_id).map(|j| j.state) == Some(JobState::Running) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }

        assert_eq!(
            svc.cluster.get_job(job_id).map(|j| j.state),
            Some(JobState::Running)
        );

        job_id
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn exec_in_job_denies_non_owner() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        let job_id = running_job_owned_by(&svc, "ubuntu").await;

        let err = svc
            .exec_in_job(Request::new(ExecInJobRequest {
                job_id,
                command: vec!["whoami".into()],
                user: "rsikande".into(),
            }))
            .await
            .expect_err("a non-owner must not exec inside another user's job");

        assert_eq!(err.code(), Code::PermissionDenied);
    }

    /// A REST submission omitting `user` records no owner. Such a job runs as
    /// root, so non-root users must be denied to prevent privilege escalation.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn exec_in_job_denies_non_root_on_empty_owner_job() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        let job_id = running_job_owned_by(&svc, "").await;

        let err = svc
            .exec_in_job(Request::new(ExecInJobRequest {
                job_id,
                command: vec!["whoami".into()],
                user: "alice".into(),
            }))
            .await
            .expect_err("empty-owner jobs run as root; non-root must be denied");

        assert_eq!(err.code(), Code::PermissionDenied);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn job_keepalive_rejects_unknown_job() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;

        let err = svc
            .job_keepalive(Request::new(JobKeepaliveRequest {
                job_id: 999_999,
                user: "ubuntu".into(),
            }))
            .await
            .expect_err("keepalive for a nonexistent job must fail");

        assert_eq!(err.code(), Code::NotFound);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn job_keepalive_denies_non_owner() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        let job_id = running_job_owned_by(&svc, "ubuntu").await;

        let err = svc
            .job_keepalive(Request::new(JobKeepaliveRequest {
                job_id,
                user: "rsikande".into(),
            }))
            .await
            .expect_err("a non-owner must not keep another user's allocation alive");

        assert_eq!(err.code(), Code::PermissionDenied);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn job_keepalive_rejects_empty_user() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        let job_id = running_job_owned_by(&svc, "ubuntu").await;

        let err = svc
            .job_keepalive(Request::new(JobKeepaliveRequest {
                job_id,
                user: String::new(),
            }))
            .await
            .expect_err("an empty user must be rejected, not treated as authorized");

        assert_eq!(err.code(), Code::PermissionDenied);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn job_keepalive_records_interactive() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        let job_id = running_interactive_job_owned_by(&svc, "ubuntu").await;

        assert!(
            svc.cluster.keepalive_last_seen(job_id).is_none(),
            "no keepalive recorded before the RPC"
        );

        svc.job_keepalive(Request::new(JobKeepaliveRequest {
            job_id,
            user: "ubuntu".into(),
        }))
        .await
        .expect("owner keepalive on an interactive job must succeed");

        assert!(
            svc.cluster.keepalive_last_seen(job_id).is_some(),
            "a successful keepalive must record last-seen for the reaper"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn job_keepalive_skips_non_interactive() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        let job_id = running_job_owned_by(&svc, "ubuntu").await;

        svc.job_keepalive(Request::new(JobKeepaliveRequest {
            job_id,
            user: "ubuntu".into(),
        }))
        .await
        .expect("keepalive on a non-interactive job must not error");

        assert!(
            svc.cluster.keepalive_last_seen(job_id).is_none(),
            "a non-interactive job must not be tracked for reaping"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn create_job_step_denies_non_owner() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        let job_id = running_job_owned_by(&svc, "ubuntu").await;

        let steps_before = svc.cluster.get_steps(job_id).len();
        let err = svc
            .create_job_step(Request::new(CreateJobStepRequest {
                job_id,
                command: vec!["bash".into()],
                num_tasks: 1,
                cpus_per_task: 1,
                overlap: true,
                pty: true,
                winsize: None,
                node: String::new(),
                user: "rsikande".into(),
                ..Default::default()
            }))
            .await
            .expect_err("a non-owner must not attach to another user's job");

        assert_eq!(err.code(), Code::PermissionDenied);
        assert_eq!(
            svc.cluster.get_steps(job_id).len(),
            steps_before,
            "a denied attach must not leave a step behind"
        );
    }

    /// Create a PTY-style step and return its id, so completion tests have a
    /// real step to act on rather than a synthesized id.
    async fn interactive_step_on(svc: &ControllerService, job_id: u32, owner: &str) -> u32 {
        svc.create_job_step(Request::new(CreateJobStepRequest {
            job_id,
            command: vec!["bash".into()],
            num_tasks: 1,
            cpus_per_task: 1,
            overlap: true,
            pty: true,
            winsize: None,
            node: String::new(),
            user: owner.into(),
            ..Default::default()
        }))
        .await
        .expect("owner may create a step")
        .into_inner()
        .step_id
    }

    /// Create a non-interactive step and return its id, so completion tests
    /// can exercise the controller-recorded (non-PTY) path.
    async fn non_pty_step_on(svc: &ControllerService, job_id: u32, owner: &str) -> u32 {
        svc.create_job_step(Request::new(CreateJobStepRequest {
            job_id,
            command: vec!["bash".into()],
            num_tasks: 1,
            cpus_per_task: 1,
            overlap: true,
            pty: false,
            winsize: None,
            node: String::new(),
            user: owner.into(),
            ..Default::default()
        }))
        .await
        .expect("owner may create a step")
        .into_inner()
        .step_id
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn complete_job_step_denies_non_owner() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        let job_id = running_job_owned_by(&svc, "ubuntu").await;
        let step_id = interactive_step_on(&svc, job_id, "ubuntu").await;

        let err = svc
            .complete_job_step(Request::new(CompleteJobStepRequest {
                job_id,
                step_id,
                exit_code: 42,
                user: "rsikande".into(),
                ..Default::default()
            }))
            .await
            .expect_err("a non-owner must not complete another user's step");

        assert_eq!(err.code(), Code::PermissionDenied);
        let step = svc
            .cluster
            .get_steps(job_id)
            .into_iter()
            .find(|s| s.step_id == step_id)
            .expect("step still present");
        assert!(
            !step.state.is_terminal(),
            "denied call must not close the step"
        );
        assert_eq!(step.exit_code, None);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn complete_job_step_records_owner_exit_code() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        let job_id = running_job_owned_by(&svc, "ubuntu").await;
        let step_id = interactive_step_on(&svc, job_id, "ubuntu").await;

        svc.complete_job_step(Request::new(CompleteJobStepRequest {
            job_id,
            step_id,
            exit_code: 7,
            user: "ubuntu".into(),
            ..Default::default()
        }))
        .await
        .expect("the owner may complete their own step");

        let step = svc
            .cluster
            .get_steps(job_id)
            .into_iter()
            .find(|s| s.step_id == step_id)
            .expect("step still present");
        assert_eq!(step.exit_code, Some(7));
        assert!(step.state.is_terminal());
        let job = svc.cluster.get_job(job_id).expect("job present");
        assert_eq!(
            job.derived_exit_code, 7,
            "step exit must reach DerivedExitCode"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn complete_job_step_with_cancelled_ends_the_step_cancelled() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        let job_id = running_job_owned_by(&svc, "ubuntu").await;
        let step_id = interactive_step_on(&svc, job_id, "ubuntu").await;

        svc.complete_job_step(Request::new(CompleteJobStepRequest {
            job_id,
            step_id,
            exit_code: 0,
            user: "ubuntu".into(),
            cancelled: true,
            ..Default::default()
        }))
        .await
        .expect("the owner may cancel their own step");

        let step = svc
            .cluster
            .get_steps(job_id)
            .into_iter()
            .find(|s| s.step_id == step_id)
            .expect("step still present");
        assert_eq!(step.state, spur_core::step::StepState::Cancelled);
    }

    /// RunStep records a dispatched step's real result itself; a client
    /// reporting one as if it ran must not be able to overwrite that record.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_client_cannot_complete_a_running_non_pty_step() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        let job_id = running_job_owned_by(&svc, "ubuntu").await;
        let step_id = non_pty_step_on(&svc, job_id, "ubuntu").await;

        let err = svc
            .complete_job_step(Request::new(CompleteJobStepRequest {
                job_id,
                step_id,
                exit_code: 0,
                user: "ubuntu".into(),
                cancelled: false,
                ..Default::default()
            }))
            .await
            .expect_err("a client must not report a non-PTY step's result");
        assert_eq!(err.code(), Code::InvalidArgument);

        svc.cluster
            .record_step_complete(job_id, step_id, 3, false, false)
            .expect("test setup: the controller's own report still lands");
        let step = svc
            .cluster
            .get_steps(job_id)
            .into_iter()
            .find(|s| s.step_id == step_id)
            .expect("step still present");
        assert_eq!(
            step.exit_code,
            Some(3),
            "the rejected client call must not have masked the real result"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_client_may_cancel_a_running_step() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        let job_id = running_job_owned_by(&svc, "ubuntu").await;
        let step_id = non_pty_step_on(&svc, job_id, "ubuntu").await;

        svc.complete_job_step(Request::new(CompleteJobStepRequest {
            job_id,
            step_id,
            exit_code: 0,
            user: "ubuntu".into(),
            cancelled: true,
            ..Default::default()
        }))
        .await
        .expect("a client may still abandon a step that never reported in");

        let step = svc
            .cluster
            .get_steps(job_id)
            .into_iter()
            .find(|s| s.step_id == step_id)
            .expect("step still present");
        assert_eq!(step.state, spur_core::step::StepState::Cancelled);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_pty_step_records_its_client_reported_exit() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        let job_id = running_job_owned_by(&svc, "ubuntu").await;
        let step_id = interactive_step_on(&svc, job_id, "ubuntu").await;

        svc.complete_job_step(Request::new(CompleteJobStepRequest {
            job_id,
            step_id,
            exit_code: 5,
            user: "ubuntu".into(),
            cancelled: false,
            ..Default::default()
        }))
        .await
        .expect("a PTY step may report its own client-observed exit");

        let step = svc
            .cluster
            .get_steps(job_id)
            .into_iter()
            .find(|s| s.step_id == step_id)
            .expect("step still present");
        assert_eq!(step.exit_code, Some(5));
    }

    /// srun abandoning a step must stop it on its nodes too, so an admitted
    /// retry can't keep running (or claiming) after the controller records
    /// the step cancelled.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cancelled_step_completion_cancels_the_step_on_its_nodes() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        let (job_id, _commands, step_cancels) =
            step_on_recording_agent_with_cancel_log(&svc, Vec::new(), Ok(ran(0, false))).await;

        svc.complete_job_step(Request::new(CompleteJobStepRequest {
            job_id,
            step_id: 0,
            exit_code: 0,
            user: "ubuntu".into(),
            cancelled: true,
            ..Default::default()
        }))
        .await
        .expect("the owner may cancel their own step");

        assert_eq!(
            step_cancels.lock().unwrap().len(),
            1,
            "n1 must see a CancelStep"
        );
    }

    // step_on_recording_agent_with_cancel_log seeds a pty: true step, so this
    // covers a PTY step's own completion, not a non-PTY step (see
    // a_client_cannot_complete_a_running_non_pty_step for that rejection).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_pty_steps_own_completion_sends_no_cancel() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        let (job_id, _commands, step_cancels) =
            step_on_recording_agent_with_cancel_log(&svc, Vec::new(), Ok(ran(0, false))).await;

        svc.complete_job_step(Request::new(CompleteJobStepRequest {
            job_id,
            step_id: 0,
            exit_code: 0,
            user: "ubuntu".into(),
            cancelled: false,
            ..Default::default()
        }))
        .await
        .expect("a PTY step's own completion is accepted");

        assert!(
            step_cancels.lock().unwrap().is_empty(),
            "a PTY step's own completion must not cancel anything on its nodes"
        );
    }

    /// Owning the job must not let a client address the batch step or invent an id.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn complete_job_step_rejects_reserved_and_unknown_step_ids() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        let job_id = running_job_owned_by(&svc, "ubuntu").await;

        let reserved = svc
            .complete_job_step(Request::new(CompleteJobStepRequest {
                job_id,
                step_id: spur_core::step::STEP_BATCH,
                exit_code: 99,
                user: "ubuntu".into(),
                ..Default::default()
            }))
            .await
            .expect_err("reserved step ids are not client-addressable");
        assert_eq!(reserved.code(), Code::InvalidArgument);

        let unknown = svc
            .complete_job_step(Request::new(CompleteJobStepRequest {
                job_id,
                step_id: 4242,
                exit_code: 99,
                user: "ubuntu".into(),
                ..Default::default()
            }))
            .await
            .expect_err("an unknown step id must not be recorded");
        assert_eq!(unknown.code(), Code::NotFound);

        let job = svc.cluster.get_job(job_id).expect("job present");
        assert_eq!(
            job.derived_exit_code, 0,
            "a rejected completion must not move DerivedExitCode"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn complete_job_step_keeps_the_first_verdict() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        let job_id = running_job_owned_by(&svc, "ubuntu").await;
        let step_id = interactive_step_on(&svc, job_id, "ubuntu").await;

        for exit_code in [3, 0] {
            svc.complete_job_step(Request::new(CompleteJobStepRequest {
                job_id,
                step_id,
                exit_code,
                user: "ubuntu".into(),
                ..Default::default()
            }))
            .await
            .expect("a repeat report is accepted as a no-op");
        }

        let step = svc
            .cluster
            .get_steps(job_id)
            .into_iter()
            .find(|s| s.step_id == step_id)
            .expect("step still present");
        assert_eq!(
            step.exit_code,
            Some(3),
            "a late report must not overwrite a recorded verdict"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn create_job_step_allows_owner() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        let job_id = running_job_owned_by(&svc, "ubuntu").await;

        let resp = svc
            .create_job_step(Request::new(CreateJobStepRequest {
                job_id,
                command: vec!["bash".into()],
                num_tasks: 1,
                cpus_per_task: 1,
                overlap: true,
                pty: true,
                winsize: None,
                node: String::new(),
                user: "ubuntu".into(),
                ..Default::default()
            }))
            .await
            .expect("the owner must be allowed to attach");

        assert_eq!(resp.into_inner().node_addr, "127.0.0.1:6818");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn create_job_step_persists_requested_node_subset() {
        use spur_core::job::JobState;
        use spur_core::resource::{ResourceAllocations, ResourceSet};

        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;

        for name in ["n1", "n2", "n3"] {
            svc.cluster
                .register_node(
                    name.into(),
                    name.into(),
                    ResourceSet {
                        cpus: 8,
                        memory_mb: 16000,
                        ..Default::default()
                    },
                    "127.0.0.1".into(),
                    6818,
                    String::new(),
                    String::new(),
                    spur_core::node::NodeSource::NativeHost,
                    std::collections::HashMap::new(),
                    Vec::new(),
                    true,
                )
                .unwrap();
        }
        for _ in 0..200 {
            if ["n1", "n2", "n3"]
                .iter()
                .all(|name| svc.cluster.get_node(name).is_some())
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }

        let spec = spur_core::job::JobSpec {
            name: "subset".into(),
            user: "u".into(),
            num_nodes: 3,
            num_tasks: 3,
            cpus_per_task: 1,
            work_dir: "/tmp".into(),
            ..Default::default()
        };
        let job_id = svc.cluster.submit_job(spec).unwrap().job_id;
        let res = ResourceAllocations::with_scalar(1, 1000);
        let per_node: std::collections::HashMap<_, _> = ["n1", "n2", "n3"]
            .into_iter()
            .map(|name| (name.to_string(), res.clone()))
            .collect();
        svc.cluster
            .start_job(
                job_id,
                vec!["n1".into(), "n2".into(), "n3".into()],
                res,
                per_node,
            )
            .unwrap();
        for _ in 0..200 {
            if svc.cluster.get_job(job_id).map(|j| j.state) == Some(JobState::Running) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }

        let counted = svc
            .create_job_step(Request::new(CreateJobStepRequest {
                job_id,
                command: vec!["hostname".into()],
                num_tasks: 4,
                cpus_per_task: 1,
                user: "u".into(),
                num_nodes: 1,
                ..Default::default()
            }))
            .await
            .expect("prefix subset must be accepted")
            .into_inner()
            .step_id;
        assert_eq!(
            svc.cluster.get_step(job_id, counted).unwrap().nodes,
            vec!["n1".to_string()]
        );

        let named = svc
            .create_job_step(Request::new(CreateJobStepRequest {
                job_id,
                command: vec!["hostname".into()],
                num_tasks: 1,
                cpus_per_task: 1,
                user: "u".into(),
                nodelist: "n2".into(),
                ..Default::default()
            }))
            .await
            .expect("named subset must be accepted")
            .into_inner()
            .step_id;
        assert_eq!(
            svc.cluster.get_step(job_id, named).unwrap().nodes,
            vec!["n2".to_string()]
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn create_job_step_allows_uid_match_despite_username_mismatch() {
        use spur_core::job::JobState;
        use spur_core::resource::{ResourceAllocations, ResourceSet};

        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;

        svc.cluster
            .register_node(
                "n1".into(),
                "n1".into(),
                ResourceSet {
                    cpus: 8,
                    memory_mb: 16000,
                    ..Default::default()
                },
                "127.0.0.1".into(),
                6818,
                String::new(),
                String::new(),
                spur_core::node::NodeSource::NativeHost,
                std::collections::HashMap::new(),
                Vec::new(),
                true,
            )
            .unwrap();
        for _ in 0..200 {
            if svc.cluster.get_node("n1").is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }

        let owner_uid = 1000;
        let spec = spur_core::job::JobSpec {
            name: "uid-owned".into(),
            user: "jwt-subject".into(),
            uid: owner_uid,
            num_nodes: 1,
            num_tasks: 1,
            cpus_per_task: 1,
            work_dir: "/tmp".into(),
            ..Default::default()
        };
        let job_id = svc.cluster.submit_job(spec).unwrap().job_id;
        let res = ResourceAllocations::with_scalar(1, 1000);
        let per_node: std::collections::HashMap<_, _> =
            [("n1".to_string(), res.clone())].into_iter().collect();
        svc.cluster
            .start_job(job_id, vec!["n1".into()], res, per_node)
            .unwrap();
        for _ in 0..200 {
            if svc.cluster.get_job(job_id).map(|j| j.state) == Some(JobState::Running) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }

        let resp = svc
            .create_job_step(Request::new(CreateJobStepRequest {
                job_id,
                command: vec!["bash".into()],
                num_tasks: 1,
                cpus_per_task: 1,
                overlap: true,
                pty: false,
                winsize: None,
                node: String::new(),
                user: "local-wire-name".into(),
                uid: owner_uid,
                container: None,
                num_nodes: 0,
                nodelist: String::new(),
                job_shell: false,
            }))
            .await
            .expect("uid match must authorize step creation despite username mismatch");

        assert_eq!(resp.into_inner().node_addr, "127.0.0.1:6818");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn update_job_denies_non_owner() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        let job_id = running_job_owned_by(&svc, "ubuntu").await;

        let err = svc
            .update_job(Request::new(UpdateJobRequest {
                job_id,
                comment: Some("owned".into()),
                user: "rsikande".into(),
                ..Default::default()
            }))
            .await
            .expect_err("a non-owner must not modify another user's job");

        assert_eq!(err.code(), Code::PermissionDenied);
        assert_eq!(
            svc.cluster.get_job(job_id).unwrap().spec.comment,
            None,
            "a denied update must not mutate the job"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn update_job_allows_owner() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        let job_id = running_job_owned_by(&svc, "ubuntu").await;

        svc.update_job(Request::new(UpdateJobRequest {
            job_id,
            comment: Some("reviewed".into()),
            user: "ubuntu".into(),
            ..Default::default()
        }))
        .await
        .expect("the owner must be allowed to modify their job");

        assert_eq!(
            svc.cluster.get_job(job_id).unwrap().spec.comment,
            Some("reviewed".into())
        );
    }

    #[test]
    fn only_a_longer_finite_limit_counts_as_a_raise() {
        let mins = |m| Some(chrono::Duration::minutes(m));
        use crate::cluster::raises_time_limit;
        assert!(raises_time_limit(mins(60), mins(61)));
        assert!(!raises_time_limit(mins(60), mins(60)));
        assert!(!raises_time_limit(mins(60), mins(30)));
        assert!(!raises_time_limit(None, mins(30)));
        assert!(!raises_time_limit(mins(60), None));
    }

    async fn job_with_time_limit(svc: &ControllerService, owner: &str, minutes: i64) -> u32 {
        let job_id = running_job_owned_by(svc, owner).await;
        svc.cluster
            .update_job(
                job_id,
                Some(chrono::Duration::minutes(minutes)),
                None,
                None,
                None,
                None,
                None,
                None,
                true,
            )
            .unwrap();
        job_id
    }

    fn time_limit_update(
        job_id: u32,
        minutes: i64,
        as_user: &str,
        is_admin: bool,
    ) -> Request<UpdateJobRequest> {
        let mut req = Request::new(UpdateJobRequest {
            job_id,
            time_limit: Some(prost_types::Duration {
                seconds: minutes * 60,
                nanos: 0,
            }),
            user: as_user.into(),
            ..Default::default()
        });
        req.extensions_mut().insert(spur_core::auth::Identity {
            user: as_user.into(),
            uid: 1001,
            gid: 1001,
            is_admin,
            trusted_unix: false,
        });
        req
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_owner_cannot_raise_their_jobs_time_limit() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        let job_id = job_with_time_limit(&svc, "ubuntu", 60).await;

        let err = svc
            .update_job(time_limit_update(job_id, 2880, "ubuntu", false))
            .await
            .expect_err("an owner must not lengthen their own job's limit");

        assert_eq!(err.code(), Code::PermissionDenied);
        assert_eq!(
            svc.cluster.get_job(job_id).unwrap().spec.time_limit,
            Some(chrono::Duration::minutes(60))
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_owner_can_shorten_their_jobs_time_limit() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        let job_id = job_with_time_limit(&svc, "ubuntu", 60).await;

        svc.update_job(time_limit_update(job_id, 30, "ubuntu", false))
            .await
            .expect("an owner may shorten their own job's limit");

        assert_eq!(
            svc.cluster.get_job(job_id).unwrap().spec.time_limit,
            Some(chrono::Duration::minutes(30))
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_admin_can_raise_a_jobs_time_limit() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        let job_id = job_with_time_limit(&svc, "ubuntu", 60).await;

        svc.update_job(time_limit_update(job_id, 120, "root", true))
            .await
            .expect("an admin may lengthen any job's limit");

        assert_eq!(
            svc.cluster.get_job(job_id).unwrap().spec.time_limit,
            Some(chrono::Duration::minutes(120))
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_operator_who_does_not_own_the_job_can_raise_its_time_limit() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        let job_id = job_with_time_limit(&svc, "ubuntu", 60).await;
        svc.cluster
            .association_cache()
            .insert_admin_level("dave", "Operator");

        let mut req = time_limit_update(job_id, 120, "dave", false);
        req.extensions_mut().insert(viewer("dave", false));
        svc.update_job(req)
            .await
            .expect("an operator may lengthen a job's limit");

        assert_eq!(
            svc.cluster.get_job(job_id).unwrap().spec.time_limit,
            Some(chrono::Duration::minutes(120))
        );
    }

    /// Without a credential the caller is trusted as before (`permissive` mode), so an anonymous
    /// request naming the owner may lengthen the limit. This pins that, so a change to
    /// `caller_is_privileged` is a deliberate one.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_anonymous_caller_naming_the_owner_can_raise_the_time_limit() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        let job_id = job_with_time_limit(&svc, "ubuntu", 60).await;

        svc.update_job(Request::new(UpdateJobRequest {
            job_id,
            time_limit: Some(prost_types::Duration {
                seconds: 120 * 60,
                nanos: 0,
            }),
            user: "ubuntu".into(),
            ..Default::default()
        }))
        .await
        .expect("an anonymous caller is trusted in permissive mode");

        assert_eq!(
            svc.cluster.get_job(job_id).unwrap().spec.time_limit,
            Some(chrono::Duration::minutes(120))
        );
    }

    /// The owner check must key off the *authenticated* identity, not the
    /// wire-asserted `user`: a caller cannot spoof the owner's name to slip past
    /// the gate. `authoritative_user` overwrites the field before the check.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn update_job_rejects_spoofed_owner_when_authenticated() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        let job_id = running_job_owned_by(&svc, "ubuntu").await;

        let mut req = Request::new(UpdateJobRequest {
            job_id,
            comment: Some("owned".into()),
            user: "ubuntu".into(), // spoof the owner's name on the wire
            ..Default::default()
        });
        req.extensions_mut().insert(spur_core::auth::Identity {
            user: "rsikande".into(),
            uid: 1001,
            gid: 1001,
            is_admin: false,
            trusted_unix: false,
        });

        let err = svc
            .update_job(req)
            .await
            .expect_err("a spoofed owner name must not bypass the ownership check");

        assert_eq!(err.code(), Code::PermissionDenied);
        assert_eq!(
            svc.cluster.get_job(job_id).unwrap().spec.comment,
            None,
            "a denied update must not mutate the job"
        );
    }

    /// A node's `reason_uid` and the audit log both attribute through this, so a
    /// token claiming uid 0 must not leave a root fingerprint on either.
    #[test]
    fn only_a_kernel_vouched_uid_is_attributable() {
        let native = spur_core::auth::Identity {
            user: "alice".into(),
            uid: 1000,
            gid: 1000,
            is_admin: false,
            trusted_unix: true,
        };
        assert_eq!(super::trusted_uid(Some(&native)), Some(1000));

        let jwt = spur_core::auth::Identity {
            user: "mallory".into(),
            uid: 0,
            trusted_unix: false,
            ..native.clone()
        };
        assert_eq!(super::trusted_uid(Some(&jwt)), None);
        assert_eq!(super::trusted_uid(None), None);
    }

    // `is_internal` is derived from the verified identity (an admin), not the wire `user` string, so
    // (a) an admin whose username is not literally "root" is still treated as internal, and (b) an
    // unauthenticated caller cannot bypass ownership by claiming user = "root".
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn update_job_admin_override_uses_verified_identity_not_wire_root() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        let job_id = running_job_owned_by(&svc, "ubuntu").await;

        // A verified admin whose name is not "root" may modify another user's job.
        let mut admin_req = Request::new(UpdateJobRequest {
            job_id,
            comment: Some("by-admin".into()),
            ..Default::default()
        });
        admin_req.extensions_mut().insert(viewer("carol", true));
        assert!(
            svc.update_job(admin_req).await.is_ok(),
            "a verified admin (non-root) must be able to modify any job"
        );

        // An unauthenticated caller cannot spoof admin by putting user = "root" on the wire.
        let err = svc
            .update_job(Request::new(UpdateJobRequest {
                job_id,
                comment: Some("spoof".into()),
                user: "root".into(),
                ..Default::default()
            }))
            .await
            .expect_err("claiming root without a credential must not bypass ownership");
        assert_eq!(err.code(), Code::PermissionDenied);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancel_job_allows_operator_non_owner() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        let job_id = running_job_owned_by(&svc, "ubuntu").await;

        let mut req = Request::new(CancelJobRequest {
            job_id,
            user: "carol".into(),
            ..Default::default()
        });
        req.extensions_mut().insert(viewer("carol", true));
        svc.cancel_job(req)
            .await
            .expect("a verified operator/admin must be able to cancel another user's job");
        // Cancel of a job holding nodes lands in Completing until they report.
        assert_eq!(
            svc.cluster.get_job(job_id).unwrap().state,
            spur_core::job::JobState::Completing
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancel_job_unauthenticated_empty_user_is_daemon() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        let job_id = running_job_owned_by(&svc, "ubuntu").await;

        svc.cancel_job(Request::new(CancelJobRequest {
            job_id,
            user: String::new(),
            ..Default::default()
        }))
        .await
        .expect("k8s operator cancel uses empty user and no bearer");
        assert_eq!(
            svc.cluster.get_job(job_id).unwrap().state,
            spur_core::job::JobState::Completing
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancel_job_unauthenticated_root_string_is_not_daemon() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        let job_id = running_job_owned_by(&svc, "ubuntu").await;

        let err = svc
            .cancel_job(Request::new(CancelJobRequest {
                job_id,
                user: "root".into(),
                ..Default::default()
            }))
            .await
            .expect_err("the root username is not an internal caller");
        assert_eq!(err.code(), Code::PermissionDenied);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_step_denies_non_owner() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        let job_id = running_job_owned_by(&svc, "ubuntu").await;

        let err = svc
            .run_step(Request::new(RunStepRequest {
                job_id,
                command: vec!["id".into()],
                step_id: 0,
                user: "rsikande".into(),
                ..Default::default()
            }))
            .await
            .expect_err("a non-owner must not run a step in another user's allocation");

        assert_eq!(err.code(), Code::PermissionDenied);
    }

    async fn completed_step_owned_by(svc: &ControllerService, exit_code: i32) -> u32 {
        use spur_core::resource::ResourceAllocations;
        use spur_core::step::{JobStep, StepState, TaskDistribution};

        let job_id = running_job_owned_by(svc, "ubuntu").await;
        let allocated_nodes = svc.cluster.get_job(job_id).unwrap().allocated_nodes.clone();
        svc.cluster
            .create_step(JobStep {
                job_id,
                step_id: 0,
                name: "done".into(),
                state: StepState::Running,
                num_tasks: 1,
                cpus_per_task: 1,
                resources: ResourceAllocations::default(),
                nodes: allocated_nodes,
                distribution: TaskDistribution::Block,
                start_time: Some(chrono::Utc::now()),
                end_time: None,
                exit_code: None,
                pty: false,
                job_shell: false,
            })
            .expect("test setup: seed step");
        svc.cluster
            .record_step_complete(job_id, 0, exit_code, false, false)
            .expect("test setup: complete step");
        job_id
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_step_replays_completed_step_output() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        let job_id = completed_step_owned_by(&svc, 7).await;
        let original_stdout = "x".repeat(5 * 1024 * 1024);
        let agent = spawn_probe_agent_with_step_response(
            false,
            Some(Ok(spur_proto::proto::RunCommandResponse {
                exit_code: 99,
                stdout: original_stdout.clone(),
                stderr: "original stderr\n".into(),
                oom_killed: false,
            })),
        )
        .await;
        point_node_at_probe_agent(&svc, "n1", agent.port()).await;

        let resp = svc
            .run_step(Request::new(RunStepRequest {
                job_id,
                command: vec!["true".into()],
                step_id: 0,
                user: "ubuntu".into(),
                ..Default::default()
            }))
            .await
            .expect("a completed step returns the recorded exit code")
            .into_inner();
        assert_eq!(resp.exit_code, 7, "recorded exit code must be returned");
        assert_eq!(resp.stdout, original_stdout);
        assert_eq!(resp.stderr, "original stderr\n");
        assert!(resp.warnings.is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_step_preserves_recorded_exit_when_output_is_unavailable() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        for exit_code in [0, 7] {
            let job_id = completed_step_owned_by(&svc, exit_code).await;
            for code in [
                Code::Internal,
                Code::Cancelled,
                Code::InvalidArgument,
                Code::NotFound,
                Code::Unavailable,
                Code::Unknown,
                Code::DeadlineExceeded,
                Code::AlreadyExists,
                Code::ResourceExhausted,
                Code::FailedPrecondition,
                Code::Aborted,
                Code::OutOfRange,
                Code::Unimplemented,
                Code::DataLoss,
            ] {
                let agent = spawn_probe_agent_with_step_response(
                    false,
                    Some(Err(Status::new(code, "output unavailable"))),
                )
                .await;
                point_node_at_probe_agent(&svc, "n1", agent.port()).await;
                let response = svc
                    .run_step(Request::new(RunStepRequest {
                        job_id,
                        step_id: 0,
                        user: "ubuntu".into(),
                        ..Default::default()
                    }))
                    .await
                    .expect("missing output must not replace the recorded result")
                    .into_inner();
                assert_eq!(response.exit_code, exit_code, "{code:?}");
                assert!(response.stdout.is_empty(), "{code:?}");
                assert!(response.stderr.is_empty(), "{code:?}");
                assert_eq!(
                    response.warnings,
                    ["output from n1 is no longer available"],
                    "{code:?}"
                );
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_step_replay_preserves_agent_authorization_rejections() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        let job_id = completed_step_owned_by(&svc, 0).await;
        for code in [Code::PermissionDenied, Code::Unauthenticated] {
            let agent = spawn_probe_agent_with_step_response(
                false,
                Some(Err(Status::new(code, "replay refused"))),
            )
            .await;
            point_node_at_probe_agent(&svc, "n1", agent.port()).await;
            let error = svc
                .run_step(Request::new(RunStepRequest {
                    job_id,
                    step_id: 0,
                    user: "ubuntu".into(),
                    ..Default::default()
                }))
                .await
                .expect_err("an authorization rejection must not become a successful replay");
            assert_eq!(error.code(), code);
        }
    }

    #[tokio::test]
    async fn completed_step_output_bounds_an_unresponsive_agent() {
        let started = Arc::new(tokio::sync::Notify::new());
        let agent = spawn_probe_agent_server(ProbeAgent {
            active: false,
            step_response: None,
            step_started: Some(started.clone()),
            cancelled: None,
            execs: None,
            commands: None,
            command_response: None,
            step_cancels: None,
            claims: None,
            claim_response: None,
            on_claim: None,
            block_on_cancel: None,
            block_on_claim: None,
            release_seen: None,
        })
        .await;
        let replay = tokio::spawn(completed_step_output(
            Ok(format!("http://{agent}")),
            1,
            1,
            0,
            "ubuntu".into(),
        ));
        started.notified().await;
        tokio::time::pause();
        tokio::time::advance(STEP_REPLAY_TIMEOUT).await;

        let error = replay
            .await
            .expect("replay task")
            .expect_err("the replay deadline must bound an unresponsive agent");
        assert_eq!(error.code(), Code::DeadlineExceeded);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn completed_step_replay_keeps_output_from_available_nodes() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        let job_id = completed_step_owned_by(&svc, 7).await;
        let available = spawn_probe_agent_with_step_response(
            false,
            Some(Ok(spur_proto::RunCommandResponse {
                exit_code: 0,
                stdout: "retained stdout".into(),
                stderr: "retained stderr".into(),
                oom_killed: false,
            })),
        )
        .await;
        let unavailable =
            spawn_probe_agent_with_step_response(false, Some(Err(Status::not_found("expired"))))
                .await;
        point_node_at_probe_agent(&svc, "n1", available.port()).await;
        point_node_at_probe_agent(&svc, "n2", unavailable.port()).await;
        let mut job = svc.cluster.get_job(job_id).unwrap();
        job.allocated_nodes
            .extend(["n2".into(), "unregistered".into()]);
        let mut step = svc
            .cluster
            .get_steps(job_id)
            .into_iter()
            .find(|step| step.step_id == 0)
            .expect("completed numbered step");
        step.nodes = job.allocated_nodes.clone();

        let response = replay_completed_step(&svc.cluster, &job, &step)
            .await
            .expect("unavailable nodes must not discard another node's output");
        assert_eq!(response.exit_code, 7);
        assert_eq!(response.stdout, "retained stdout");
        assert_eq!(response.stderr, "retained stderr");
        let mut warnings = response.warnings;
        warnings.sort_unstable();
        assert_eq!(
            warnings,
            [
                "output from n2 is no longer available",
                "output from unregistered is no longer available",
            ]
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_step_refuses_to_replay_cancelled_step_output() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        let job_id = completed_step_owned_by(&svc, 137).await;
        let mut step = svc.cluster.get_step(job_id, 0).unwrap();
        step.step_id = 1;
        step.state = spur_core::step::StepState::Cancelled;
        svc.cluster.create_step(step).expect("seed cancelled step");
        assert_eq!(
            svc.cluster.get_step(job_id, 1).unwrap().state,
            spur_core::step::StepState::Cancelled
        );
        let agent = spawn_probe_agent_with_step_response(
            false,
            Some(Ok(spur_proto::RunCommandResponse {
                exit_code: 99,
                stdout: "output before cancellation\n".into(),
                stderr: "stderr before cancellation\n".into(),
                oom_killed: false,
            })),
        )
        .await;
        point_node_at_probe_agent(&svc, "n1", agent.port()).await;

        // A cancelled step never ran; replaying it would report a false
        // success to a client that retries the RunStep that found it cancelled.
        let err = svc
            .run_step(Request::new(RunStepRequest {
                job_id,
                step_id: 1,
                user: "ubuntu".into(),
                ..Default::default()
            }))
            .await
            .expect_err("a cancelled step must never be replayed as a success");
        assert_eq!(err.code(), Code::FailedPrecondition);
        assert!(err.message().contains("was cancelled"), "{}", err.message());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_step_rejects_nodes_no_longer_allocated() {
        use spur_core::resource::ResourceAllocations;
        use spur_core::step::{JobStep, StepState, TaskDistribution};

        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        let job_id = running_job_owned_by(&svc, "ubuntu").await;
        svc.cluster
            .create_step(JobStep {
                job_id,
                step_id: 0,
                name: "stale".into(),
                state: StepState::Running,
                num_tasks: 1,
                cpus_per_task: 1,
                resources: ResourceAllocations::default(),
                nodes: vec!["gone".into()],
                distribution: TaskDistribution::Block,
                start_time: Some(chrono::Utc::now()),
                end_time: None,
                exit_code: None,
                pty: false,
                job_shell: false,
            })
            .expect("test setup: seed step with stale nodes");

        let err = svc
            .run_step(Request::new(RunStepRequest {
                job_id,
                command: vec!["true".into()],
                step_id: 0,
                user: "ubuntu".into(),
                ..Default::default()
            }))
            .await
            .expect_err("a step whose nodes left the allocation must not run");
        assert_eq!(err.code(), Code::FailedPrecondition);
        assert!(
            err.message()
                .contains("not in the job's current allocation"),
            "unexpected message: {}",
            err.message()
        );

        svc.cluster
            .record_step_complete(job_id, 0, 0, false, false)
            .expect("test setup: complete step");
        let err = svc
            .run_step(Request::new(RunStepRequest {
                job_id,
                command: vec!["true".into()],
                step_id: 0,
                user: "ubuntu".into(),
                ..Default::default()
            }))
            .await
            .expect_err("a completed step outside the allocation must not be replayed");
        assert_eq!(err.code(), Code::FailedPrecondition);
        assert!(err
            .message()
            .contains("not in the job's current allocation"));
    }

    /// A running job whose step 0 runs on n1, served by a recording agent.
    async fn step_on_recording_agent(
        svc: &ControllerService,
        capabilities: Vec<String>,
        response: Result<spur_proto::proto::RunCommandResponse, Status>,
    ) -> (u32, CommandLog) {
        let (job_id, commands, _cancelled) =
            step_on_recording_agent_with_cancel_log(svc, capabilities, response).await;
        (job_id, commands)
    }

    /// As [`step_on_recording_agent`], but also returns the `CancelStep`
    /// requests the agent received, for tests asserting a busy refusal sends
    /// none.
    async fn step_on_recording_agent_with_cancel_log(
        svc: &ControllerService,
        capabilities: Vec<String>,
        response: Result<spur_proto::proto::RunCommandResponse, Status>,
    ) -> (u32, CommandLog, StepCancelLog) {
        use spur_core::resource::ResourceAllocations;
        use spur_core::step::{JobStep, StepState, TaskDistribution};
        let job_id = running_job_owned_by(svc, "ubuntu").await;
        let commands = Arc::new(std::sync::Mutex::new(Vec::new()));
        let step_cancels = Arc::new(std::sync::Mutex::new(Vec::new()));
        let addr = spawn_probe_agent_server(ProbeAgent {
            active: true,
            step_response: None,
            step_started: None,
            cancelled: None,
            execs: None,
            commands: Some(commands.clone()),
            command_response: Some(response),
            step_cancels: Some(step_cancels.clone()),
            claims: None,
            claim_response: None,
            on_claim: None,
            block_on_cancel: None,
            block_on_claim: None,
            release_seen: None,
        })
        .await;
        point_node_at_agent_with(svc, "n1", addr.port(), capabilities).await;
        svc.cluster
            .create_step(JobStep {
                job_id,
                step_id: 0,
                name: "step".into(),
                state: StepState::Running,
                num_tasks: 1,
                cpus_per_task: 1,
                resources: ResourceAllocations::default(),
                nodes: vec!["n1".into()],
                distribution: TaskDistribution::Block,
                start_time: Some(chrono::Utc::now()),
                end_time: None,
                exit_code: None,
                pty: true,
                job_shell: false,
            })
            .expect("test setup: seed step");
        (job_id, commands, step_cancels)
    }

    fn ran(exit_code: i32, oom_killed: bool) -> spur_proto::proto::RunCommandResponse {
        spur_proto::proto::RunCommandResponse {
            exit_code,
            stdout: String::new(),
            stderr: String::new(),
            oom_killed,
        }
    }

    fn step_request(job_id: u32, overlap: bool, typed: bool) -> RunStepRequest {
        RunStepRequest {
            job_id,
            command: vec!["true".into()],
            step_id: 0,
            user: "ubuntu".into(),
            overlap,
            resources: typed.then(|| spur_proto::proto::StepResources {
                cpus_per_task: Some(1),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn only_a_uniform_agent_verdict_is_returned_as_the_step_status() {
        let none: [String; 0] = [];
        let one_ran = ["n2".to_string()];
        assert_eq!(
            refused_everywhere(&none, &[Code::ResourceExhausted, Code::ResourceExhausted]),
            Some(Code::ResourceExhausted)
        );
        assert_eq!(
            refused_everywhere(&none, &[Code::InvalidArgument]),
            Some(Code::InvalidArgument)
        );
        assert_eq!(
            refused_everywhere(&none, &[Code::Unavailable]),
            None,
            "transport"
        );
        assert_eq!(
            refused_everywhere(&none, &[Code::ResourceExhausted, Code::InvalidArgument]),
            None,
            "mixed verdicts"
        );
        assert_eq!(
            refused_everywhere(&one_ran, &[Code::ResourceExhausted]),
            None,
            "a node ran it"
        );
        assert_eq!(refused_everywhere(&none, &[]), None);
    }

    fn step_capable() -> Vec<String> {
        vec![spur_core::node::CAP_STEP_RESOURCES.to_string()]
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_step_forwards_overlap_to_the_agent() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        let (job_id, commands) = step_on_recording_agent(&svc, Vec::new(), Ok(ran(0, false))).await;
        svc.run_step(Request::new(step_request(job_id, true, false)))
            .await
            .expect("an untyped overlap step runs");
        let sent = commands.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert!(sent[0].overlap);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_step_refuses_a_typed_step_on_an_agent_without_step_resources() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        let (job_id, commands) = step_on_recording_agent(&svc, Vec::new(), Ok(ran(0, false))).await;
        let err = svc
            .run_step(Request::new(step_request(job_id, false, true)))
            .await
            .expect_err("an old agent cannot enforce a step's own share");
        assert_eq!(err.code(), Code::FailedPrecondition);
        assert!(
            err.message().contains("upgrade spurd on n1"),
            "{}",
            err.message()
        );
        assert!(commands.lock().unwrap().is_empty(), "nothing dispatched");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_step_refuses_a_typed_step_on_a_kubernetes_backed_node() {
        use spur_core::resource::ResourceAllocations;
        use spur_core::step::{JobStep, StepState, TaskDistribution};
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        let job_id = running_job_owned_by(&svc, "ubuntu").await;
        point_node_at_agent_with_source(
            &svc,
            "n1",
            9,
            Vec::new(),
            spur_core::node::NodeSource::Kubernetes {
                namespace: "ns".into(),
            },
        )
        .await;
        svc.cluster
            .create_step(JobStep {
                job_id,
                step_id: 0,
                name: "step".into(),
                state: StepState::Running,
                num_tasks: 1,
                cpus_per_task: 1,
                resources: ResourceAllocations::default(),
                nodes: vec!["n1".into()],
                distribution: TaskDistribution::Block,
                start_time: Some(chrono::Utc::now()),
                end_time: None,
                exit_code: None,
                pty: true,
                job_shell: false,
            })
            .expect("test setup: seed step");
        let err = svc
            .run_step(Request::new(step_request(job_id, false, true)))
            .await
            .expect_err("a kubernetes-backed node cannot enforce a step's own share");
        assert_eq!(err.code(), Code::FailedPrecondition);
        assert!(
            err.message().contains("Kubernetes-backed node n1"),
            "{}",
            err.message()
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_step_dispatches_a_typed_step_to_a_capable_agent() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        let (job_id, commands) =
            step_on_recording_agent(&svc, step_capable(), Ok(ran(0, false))).await;
        svc.run_step(Request::new(step_request(job_id, false, true)))
            .await
            .expect("a capable agent takes typed steps");
        assert_eq!(commands.lock().unwrap().len(), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_step_returns_the_agents_code_when_every_node_refused() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        let (job_id, _, step_cancels) = step_on_recording_agent_with_cancel_log(
            &svc,
            step_capable(),
            Err(spur_proto::step_share_busy("step resources are busy")),
        )
        .await;
        let mut req = step_request(job_id, false, true);
        req.wait_if_busy = true;
        let err = svc
            .run_step(Request::new(req))
            .await
            .expect_err("srun retries a busy share, so it must see the code");
        assert_eq!(err.code(), Code::ResourceExhausted);
        assert!(spur_proto::is_step_share_busy(&err));
        assert!(
            err.message().contains("step resources are busy"),
            "{}",
            err.message()
        );
        let step = svc
            .cluster
            .get_steps(job_id)
            .into_iter()
            .find(|s| s.step_id == 0)
            .expect("step");
        assert!(
            !step.state.is_terminal(),
            "a busy step must stay runnable when the client waits for it"
        );
        assert!(
            step_cancels.lock().unwrap().is_empty(),
            "a busy refusal must send no CancelStep"
        );
    }

    // Without wait_if_busy, a busy-everywhere step is recorded CANCELLED at
    // once rather than left RUNNING for an older srun that never retries.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_step_cancels_a_busy_everywhere_step_without_wait_if_busy() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        let (job_id, _) = step_on_recording_agent(
            &svc,
            step_capable(),
            Err(spur_proto::step_share_busy("step resources are busy")),
        )
        .await;
        let err = svc
            .run_step(Request::new(step_request(job_id, false, true)))
            .await
            .expect_err("busy status is still returned on this first call");
        assert!(spur_proto::is_step_share_busy(&err));
        let step = svc
            .cluster
            .get_steps(job_id)
            .into_iter()
            .find(|s| s.step_id == 0)
            .expect("step");
        assert_eq!(
            step.state,
            spur_core::step::StepState::Cancelled,
            "an older srun's give-up must not leave the step RUNNING"
        );
    }

    /// Unlike a marked busy share, a plain `ResourceExhausted` (the node
    /// cleanup gate, say) is recorded as a real failure, not left runnable.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_step_records_an_unmarked_resource_exhausted_as_failed() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        let (job_id, _) = step_on_recording_agent(
            &svc,
            step_capable(),
            Err(Status::resource_exhausted("pending job cleanup")),
        )
        .await;
        let err = svc
            .run_step(Request::new(step_request(job_id, false, true)))
            .await
            .expect_err("an unmarked ResourceExhausted must still fail the call");
        assert_eq!(err.code(), Code::ResourceExhausted);
        assert!(!spur_proto::is_step_share_busy(&err));
        let step = svc
            .cluster
            .get_steps(job_id)
            .into_iter()
            .find(|s| s.step_id == 0)
            .expect("step");
        assert_eq!(step.state, spur_core::step::StepState::Failed);
    }

    /// A plain step has no typed share to enforce, so a uniform refusal folds
    /// into its exit code like any other dispatch error, same as main.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_step_folds_a_plain_steps_refusal_into_its_exit_code() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        let (job_id, _) = step_on_recording_agent(
            &svc,
            Vec::new(),
            Err(Status::invalid_argument("bad step args")),
        )
        .await;
        let resp = svc
            .run_step(Request::new(step_request(job_id, false, false)))
            .await
            .expect("a plain step's refusal still returns Ok so srun runs its epilog")
            .into_inner();
        assert_eq!(resp.exit_code, 1);
        assert!(resp.stderr.contains("bad step args"), "{}", resp.stderr);
        let step = svc
            .cluster
            .get_steps(job_id)
            .into_iter()
            .find(|s| s.step_id == 0)
            .expect("step");
        assert_eq!(step.state, spur_core::step::StepState::Failed);
    }

    /// A running 2-node job owned by `owner`, with step 0 across both nodes.
    async fn two_node_typed_step_job(
        svc: &ControllerService,
        owner: &str,
        n1_port: u16,
        n2_port: u16,
        capabilities: Vec<String>,
    ) -> u32 {
        use spur_core::resource::ResourceAllocations;
        use spur_core::step::{JobStep, StepState, TaskDistribution};

        point_node_at_agent_with(svc, "n1", n1_port, capabilities.clone()).await;
        point_node_at_agent_with(svc, "n2", n2_port, capabilities).await;
        let spec = spur_core::job::JobSpec {
            name: "two-node-typed".into(),
            user: owner.into(),
            num_nodes: 2,
            num_tasks: 2,
            cpus_per_task: 1,
            work_dir: "/tmp".into(),
            ..Default::default()
        };
        let job_id = svc.cluster.submit_job(spec).unwrap().job_id;
        let res = ResourceAllocations::with_scalar(1, 1000);
        let per_node: std::collections::HashMap<_, _> = [
            ("n1".to_string(), res.clone()),
            ("n2".to_string(), res.clone()),
        ]
        .into_iter()
        .collect();
        svc.cluster
            .start_job(job_id, vec!["n1".into(), "n2".into()], res, per_node)
            .expect("start two-node job");
        for _ in 0..200 {
            if svc.cluster.get_job(job_id).map(|j| j.state) == Some(JobState::Running) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        svc.cluster
            .create_step(JobStep {
                job_id,
                step_id: 0,
                name: "step".into(),
                state: StepState::Running,
                num_tasks: 2,
                cpus_per_task: 1,
                resources: ResourceAllocations::default(),
                nodes: vec!["n1".into(), "n2".into()],
                distribution: TaskDistribution::Block,
                start_time: Some(chrono::Utc::now()),
                end_time: None,
                exit_code: None,
                pty: false,
                job_shell: false,
            })
            .expect("test setup: seed two-node step");
        job_id
    }

    fn claim_recording_agent(
        command_response: Option<Result<spur_proto::proto::RunCommandResponse, Status>>,
        claim_response: Option<Result<(), Status>>,
    ) -> (ProbeAgent, ClaimLog, CommandLog, StepCancelLog) {
        let claims = Arc::new(std::sync::Mutex::new(Vec::new()));
        let commands = Arc::new(std::sync::Mutex::new(Vec::new()));
        let step_cancels = Arc::new(std::sync::Mutex::new(Vec::new()));
        let agent = ProbeAgent {
            active: true,
            step_response: None,
            step_started: None,
            cancelled: None,
            execs: None,
            commands: Some(commands.clone()),
            command_response,
            step_cancels: Some(step_cancels.clone()),
            claims: Some(claims.clone()),
            claim_response,
            on_claim: None,
            block_on_cancel: None,
            block_on_claim: None,
            release_seen: None,
        };
        (agent, claims, commands, step_cancels)
    }

    // A multi-node typed step must wait as a whole when one node's share is
    // busy, not leave the willing node's claim dangling.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_multi_node_typed_step_waits_when_one_node_is_busy() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;

        let (n1_agent, n1_claims, n1_commands, n1_cancels) =
            claim_recording_agent(Some(Ok(ran(0, false))), None);
        let n1 = spawn_probe_agent_server(n1_agent).await;
        let (n2_agent, n2_claims, n2_commands, n2_cancels) = claim_recording_agent(
            Some(Ok(ran(0, false))),
            Some(Err(spur_proto::step_share_busy("n2 is busy"))),
        );
        let n2 = spawn_probe_agent_server(n2_agent).await;

        let job_id =
            two_node_typed_step_job(&svc, "ubuntu", n1.port(), n2.port(), step_capable()).await;

        let mut req = step_request(job_id, false, true);
        req.wait_if_busy = true;
        let err = svc
            .run_step(Request::new(req))
            .await
            .expect_err("n2's busy claim must wait the whole step");
        assert!(spur_proto::is_step_share_busy(&err));

        assert_eq!(
            n1_claims.lock().unwrap().len(),
            2,
            "n1 sees exactly a claim then a release"
        );
        assert!(n1_claims.lock().unwrap()[1].release);
        assert_eq!(
            n2_claims.lock().unwrap().len(),
            2,
            "n2's own busy claim, then a release"
        );
        assert!(n2_claims.lock().unwrap()[1].release);

        assert!(n1_commands.lock().unwrap().is_empty(), "n1 must not run");
        assert!(n2_commands.lock().unwrap().is_empty(), "n2 must not run");
        assert!(
            n1_cancels.lock().unwrap().is_empty(),
            "n1 must not be cancelled"
        );
        assert!(
            n2_cancels.lock().unwrap().is_empty(),
            "n2 must not be cancelled"
        );

        let step = svc
            .cluster
            .get_steps(job_id)
            .into_iter()
            .find(|s| s.step_id == 0)
            .expect("step");
        assert_eq!(
            step.state,
            spur_core::step::StepState::Running,
            "the client asked to wait for its busy share"
        );
    }

    // Same claim-phase busy outcome, but without wait_if_busy: the step must
    // not be left RUNNING for a client that never retries.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_multi_node_typed_step_is_cancelled_when_busy_without_wait_if_busy() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;

        let (n1_agent, n1_claims, n1_commands, _) =
            claim_recording_agent(Some(Ok(ran(0, false))), None);
        let n1 = spawn_probe_agent_server(n1_agent).await;
        let (n2_agent, n2_claims, n2_commands, _) = claim_recording_agent(
            Some(Ok(ran(0, false))),
            Some(Err(spur_proto::step_share_busy("n2 is busy"))),
        );
        let n2 = spawn_probe_agent_server(n2_agent).await;

        let job_id =
            two_node_typed_step_job(&svc, "ubuntu", n1.port(), n2.port(), step_capable()).await;

        let err = svc
            .run_step(Request::new(step_request(job_id, false, true)))
            .await
            .expect_err("busy status is still returned on this first call");
        assert!(spur_proto::is_step_share_busy(&err));

        assert!(n1_claims.lock().unwrap()[1].release);
        assert!(n2_claims.lock().unwrap()[1].release);
        assert!(n1_commands.lock().unwrap().is_empty(), "n1 must not run");
        assert!(n2_commands.lock().unwrap().is_empty(), "n2 must not run");

        let step = svc
            .cluster
            .get_steps(job_id)
            .into_iter()
            .find(|s| s.step_id == 0)
            .expect("step");
        assert_eq!(
            step.state,
            spur_core::step::StepState::Cancelled,
            "no client asked to wait, so the busy step must not stay RUNNING"
        );
    }

    // A later RunStep for a step the controller already cancelled on a busy
    // outcome must refuse the replay, never report success, and never re-dispatch.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_step_refuses_a_replay_of_a_step_cancelled_by_a_busy_refusal_without_waiting() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        let (job_id, commands) = step_on_recording_agent(
            &svc,
            step_capable(),
            Err(spur_proto::step_share_busy("step resources are busy")),
        )
        .await;
        svc.run_step(Request::new(step_request(job_id, false, true)))
            .await
            .expect_err("first call still returns the busy status");
        assert_eq!(
            svc.cluster.get_step(job_id, 0).unwrap().state,
            spur_core::step::StepState::Cancelled
        );
        let dispatches_after_first_call = commands.lock().unwrap().len();

        let err = svc
            .run_step(Request::new(step_request(job_id, false, true)))
            .await
            .expect_err("a replay of a cancelled step must not report success");
        assert_eq!(err.code(), tonic::Code::FailedPrecondition);
        assert!(
            err.message().contains("was cancelled"),
            "message was: {}",
            err.message()
        );
        assert_eq!(
            commands.lock().unwrap().len(),
            dispatches_after_first_call,
            "a cancelled step must never be dispatched again"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_typed_step_runs_only_after_every_node_claimed() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;

        let (n1_agent, n1_claims, n1_commands, _) =
            claim_recording_agent(Some(Ok(ran(0, false))), None);
        let n1 = spawn_probe_agent_server(n1_agent).await;
        let (n2_agent, n2_claims, n2_commands, _) =
            claim_recording_agent(Some(Ok(ran(0, false))), None);
        let n2 = spawn_probe_agent_server(n2_agent).await;

        let job_id =
            two_node_typed_step_job(&svc, "ubuntu", n1.port(), n2.port(), step_capable()).await;

        svc.run_step(Request::new(step_request(job_id, false, true)))
            .await
            .expect("both nodes claim then run");

        assert_eq!(n1_claims.lock().unwrap().len(), 1);
        assert_eq!(n2_claims.lock().unwrap().len(), 1);
        assert_eq!(n1_commands.lock().unwrap().len(), 1, "n1 ran once claimed");
        assert_eq!(n2_commands.lock().unwrap().len(), 1, "n2 ran once claimed");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_untyped_or_overlap_step_skips_the_claim_phase() {
        use spur_core::resource::ResourceAllocations;
        use spur_core::step::{JobStep, StepState, TaskDistribution};

        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        let job_id = running_job_owned_by(&svc, "ubuntu").await;
        let (agent, claims, _, _) = claim_recording_agent(Some(Ok(ran(0, false))), None);
        let addr = spawn_probe_agent_server(agent).await;
        point_node_at_agent_with(&svc, "n1", addr.port(), step_capable()).await;

        for step_id in [0u32, 1u32] {
            svc.cluster
                .create_step(JobStep {
                    job_id,
                    step_id,
                    name: "step".into(),
                    state: StepState::Running,
                    num_tasks: 1,
                    cpus_per_task: 1,
                    resources: ResourceAllocations::default(),
                    nodes: vec!["n1".into()],
                    distribution: TaskDistribution::Block,
                    start_time: Some(chrono::Utc::now()),
                    end_time: None,
                    exit_code: None,
                    pty: false,
                    job_shell: false,
                })
                .expect("test setup: seed step");
        }

        svc.run_step(Request::new(RunStepRequest {
            job_id,
            command: vec!["true".into()],
            step_id: 0,
            user: "ubuntu".into(),
            overlap: false,
            resources: None,
            ..Default::default()
        }))
        .await
        .expect("an untyped step runs directly");
        assert!(
            claims.lock().unwrap().is_empty(),
            "an untyped step must not claim"
        );

        svc.run_step(Request::new(RunStepRequest {
            job_id,
            command: vec!["true".into()],
            step_id: 1,
            user: "ubuntu".into(),
            overlap: true,
            resources: Some(StepResources {
                cpus_per_task: Some(1),
                ..Default::default()
            }),
            ..Default::default()
        }))
        .await
        .expect("a typed overlap step still skips the claim phase");
        assert!(
            claims.lock().unwrap().is_empty(),
            "an overlap step must not claim either"
        );
    }

    // A `gpu_type` alone is a filter on a count, not a request: it must not
    // run the claim phase or mark the launch as claimed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_type_only_step_skips_the_claim_phase() {
        use spur_core::resource::ResourceAllocations;
        use spur_core::step::{JobStep, StepState, TaskDistribution};

        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        let job_id = running_job_owned_by(&svc, "ubuntu").await;
        let (agent, claims, commands, _) = claim_recording_agent(Some(Ok(ran(0, false))), None);
        let addr = spawn_probe_agent_server(agent).await;
        point_node_at_agent_with(&svc, "n1", addr.port(), step_capable()).await;
        svc.cluster
            .create_step(JobStep {
                job_id,
                step_id: 0,
                name: "step".into(),
                state: StepState::Running,
                num_tasks: 1,
                cpus_per_task: 1,
                resources: ResourceAllocations::default(),
                nodes: vec!["n1".into()],
                distribution: TaskDistribution::Block,
                start_time: Some(chrono::Utc::now()),
                end_time: None,
                exit_code: None,
                pty: false,
                job_shell: false,
            })
            .expect("test setup: seed step");

        svc.run_step(Request::new(RunStepRequest {
            job_id,
            command: vec!["true".into()],
            step_id: 0,
            user: "ubuntu".into(),
            overlap: false,
            resources: Some(StepResources {
                gpu_type: "mi355x".into(),
                ..Default::default()
            }),
            ..Default::default()
        }))
        .await
        .expect("a type-only step runs directly");

        assert!(
            claims.lock().unwrap().is_empty(),
            "a gpu_type alone must not claim"
        );
        let command = commands
            .lock()
            .unwrap()
            .last()
            .cloned()
            .expect("RunCommand was sent");
        assert!(
            !command.claimed,
            "a gpu_type alone must not mark the launch as claimed"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_agent_without_claim_step_is_refused() {
        use spur_core::resource::ResourceAllocations;
        use spur_core::step::{JobStep, StepState, TaskDistribution};

        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        let job_id = running_job_owned_by(&svc, "ubuntu").await;
        let (agent, claims, commands, _) = claim_recording_agent(
            Some(Ok(ran(0, false))),
            Some(Err(Status::unimplemented("ClaimStep"))),
        );
        let addr = spawn_probe_agent_server(agent).await;
        point_node_at_agent_with(&svc, "n1", addr.port(), step_capable()).await;
        svc.cluster
            .create_step(JobStep {
                job_id,
                step_id: 0,
                name: "step".into(),
                state: StepState::Running,
                num_tasks: 1,
                cpus_per_task: 1,
                resources: ResourceAllocations::default(),
                nodes: vec!["n1".into()],
                distribution: TaskDistribution::Block,
                start_time: Some(chrono::Utc::now()),
                end_time: None,
                exit_code: None,
                pty: false,
                job_shell: false,
            })
            .expect("test setup: seed step");

        let response = svc
            .run_step(Request::new(step_request(job_id, false, true)))
            .await
            .expect("an agent without ClaimStep fails the step rather than dispatching to it")
            .into_inner();
        assert_eq!(response.exit_code, 1);
        assert_eq!(
            claims.lock().unwrap().len(),
            2,
            "the claim attempt, then its release"
        );
        assert!(
            commands.lock().unwrap().is_empty(),
            "RunCommand must not run"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_command_carries_claimed_and_claim_ttl() {
        use spur_core::resource::ResourceAllocations;
        use spur_core::step::{JobStep, StepState, TaskDistribution};

        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        let job_id = running_job_owned_by(&svc, "ubuntu").await;
        let (agent, claims, commands, _) = claim_recording_agent(Some(Ok(ran(0, false))), None);
        let addr = spawn_probe_agent_server(agent).await;
        point_node_at_agent_with(&svc, "n1", addr.port(), step_capable()).await;

        for step_id in [0u32, 1u32] {
            svc.cluster
                .create_step(JobStep {
                    job_id,
                    step_id,
                    name: "step".into(),
                    state: StepState::Running,
                    num_tasks: 1,
                    cpus_per_task: 1,
                    resources: ResourceAllocations::default(),
                    nodes: vec!["n1".into()],
                    distribution: TaskDistribution::Block,
                    start_time: Some(chrono::Utc::now()),
                    end_time: None,
                    exit_code: None,
                    pty: false,
                    job_shell: false,
                })
                .expect("test setup: seed step");
        }

        svc.run_step(Request::new(step_request(job_id, false, true)))
            .await
            .expect("typed step claims then runs");
        let claim = claims
            .lock()
            .unwrap()
            .last()
            .cloned()
            .expect("a claim was sent");
        assert!(claim.ttl_secs > 0, "ttl sized from the dispatch deadline");
        let command = commands
            .lock()
            .unwrap()
            .last()
            .cloned()
            .expect("RunCommand was sent");
        assert!(command.claimed, "a typed step marks the launch as claimed");

        svc.run_step(Request::new(RunStepRequest {
            job_id,
            command: vec!["true".into()],
            step_id: 1,
            user: "ubuntu".into(),
            overlap: false,
            resources: None,
            ..Default::default()
        }))
        .await
        .expect("untyped step runs directly");
        let command = commands
            .lock()
            .unwrap()
            .last()
            .cloned()
            .expect("untyped RunCommand was sent");
        assert!(!command.claimed, "an untyped step never claims");
    }

    // A node whose claim is lost by the time it is asked to run (e.g. the TTL
    // lapsed) refuses RunCommand; the other node, already running, must be
    // cancelled rather than left to finish alone.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_lost_claim_on_one_node_cancels_the_other_before_returning() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;

        let (n1_agent, _, _, _) = claim_recording_agent(
            Some(Err(Status::failed_precondition(
                "n1's claimed share expired before launch",
            ))),
            None,
        );
        let n1 = spawn_probe_agent_server(n1_agent).await;

        let notify = Arc::new(tokio::sync::Notify::new());
        let (mut n2_agent, _, _, n2_cancels) = claim_recording_agent(Some(Ok(ran(0, false))), None);
        n2_agent.block_on_cancel = Some(notify);
        let n2 = spawn_probe_agent_server(n2_agent).await;

        let job_id =
            two_node_typed_step_job(&svc, "ubuntu", n1.port(), n2.port(), step_capable()).await;
        let run_attempt = svc.cluster.get_job(job_id).expect("job").run_attempt;

        // A hang here (n1's loss never cancelling n2) IS the regression this
        // test guards, so a hang must fail the test rather than wedge the suite.
        let response = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            svc.run_step(Request::new(step_request(job_id, false, true))),
        )
        .await
        .expect("run_step hung: n1's lost claim did not cancel n2")
        .expect("n2 ran, so the step completes rather than erroring")
        .into_inner();
        assert_eq!(response.exit_code, 1, "n1's lost claim failed the step");

        let cancels = n2_cancels.lock().unwrap();
        assert_eq!(cancels.len(), 1, "n2 recorded a CancelStep for the step");
        assert_eq!(cancels[0].job_id, job_id);
        assert_eq!(cancels[0].run_attempt, run_attempt);
        assert_eq!(cancels[0].step_id, 0);
    }

    // PMIx prepare runs after the claim phase; a failure there must release
    // every node's claim, not just the one(s) PMIx prepare touched.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_pmix_prepare_failure_releases_every_claim() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;

        let (n1_agent, n1_claims, n1_commands, _) =
            claim_recording_agent(Some(Ok(ran(0, false))), None);
        let n1 = spawn_probe_agent_server(n1_agent).await;
        let (n2_agent, n2_claims, n2_commands, _) =
            claim_recording_agent(Some(Ok(ran(0, false))), None);
        let n2 = spawn_probe_agent_server(n2_agent).await;

        let job_id =
            two_node_typed_step_job(&svc, "ubuntu", n1.port(), n2.port(), step_capable()).await;

        let mut req = step_request(job_id, false, true);
        // ProbeAgent's prepare_pmix always refuses; this step's 2-node PMIx
        // plan needs prepare, so that refusal is the failure under test.
        req.mpi = spur_core::mpi::MPI_PMIX.into();

        svc.run_step(Request::new(req))
            .await
            .expect_err("PMIx prepare failing must fail the step");

        assert_eq!(
            n1_claims.lock().unwrap().len(),
            2,
            "n1 sees a claim then a release"
        );
        assert!(n1_claims.lock().unwrap()[1].release);
        assert_eq!(
            n2_claims.lock().unwrap().len(),
            2,
            "n2 sees a claim then a release"
        );
        assert!(n2_claims.lock().unwrap()[1].release);
        assert!(
            n1_commands.lock().unwrap().is_empty(),
            "PMIx prepare failure must stop dispatch"
        );
        assert!(n2_commands.lock().unwrap().is_empty());
    }

    // Dropping the `run_step` future mid-claim (e.g. a killed srun) must not
    // leave any node's claim held until its TTL — the drop guard releases
    // every target, not just the ones that had already answered.
    //
    // Synchronized on explicit signals only (no sleeps, no timeouts): both
    // nodes' claim arrival is awaited before the future is dropped (claim_on_nodes
    // fans the two ClaimStep RPCs out concurrently, so n1's can otherwise still
    // be in flight — unseen by n1_claims — when n2's claim is aborted), and
    // both nodes' release arrival is awaited before asserting on it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_step_future_dropped_mid_claim_releases_every_target() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;

        let (mut n1_agent, n1_claims, n1_commands, _) =
            claim_recording_agent(Some(Ok(ran(0, false))), None);
        let n1_claim_entered = Arc::new(tokio::sync::Notify::new());
        let n1_claim_entered_set = n1_claim_entered.clone();
        n1_agent.on_claim = Some(Arc::new(move || {
            n1_claim_entered_set.notify_one();
        }));
        let n1_release_seen = Arc::new(tokio::sync::Notify::new());
        n1_agent.release_seen = Some(n1_release_seen.clone());
        let n1 = spawn_probe_agent_server(n1_agent).await;

        let (mut n2_agent, n2_claims, n2_commands, _) =
            claim_recording_agent(Some(Ok(ran(0, false))), None);
        let n2_claim_entered = Arc::new(tokio::sync::Notify::new());
        let n2_claim_entered_set = n2_claim_entered.clone();
        n2_agent.on_claim = Some(Arc::new(move || {
            n2_claim_entered_set.notify_one();
        }));
        // Never notified: n2's claim handler stalls here for the rest of the
        // test, standing in for a claim RPC still on the wire when srun dies.
        n2_agent.block_on_claim = Some(Arc::new(tokio::sync::Notify::new()));
        let n2_release_seen = Arc::new(tokio::sync::Notify::new());
        n2_agent.release_seen = Some(n2_release_seen.clone());
        let n2 = spawn_probe_agent_server(n2_agent).await;

        let job_id =
            two_node_typed_step_job(&svc, "ubuntu", n1.port(), n2.port(), step_capable()).await;

        let svc_for_task = svc.clone();
        let req = step_request(job_id, false, true);
        let handle = tokio::spawn(async move { svc_for_task.run_step(Request::new(req)).await });

        // Wait for both claims to land (n1's answers immediately; n2's stalls
        // right after logging, inside its handler) before dropping the future —
        // otherwise n1's ClaimStep can still be on the wire, unseen by
        // n1_claims, when the abort races it.
        tokio::join!(n1_claim_entered.notified(), n2_claim_entered.notified());
        handle.abort();
        let _ = handle.await;

        // The guard's spawned release task answers both nodes independently;
        // wait for each rather than asserting against a length that may not
        // have landed yet.
        tokio::join!(n1_release_seen.notified(), n2_release_seen.notified());

        assert_eq!(
            n1_claims.lock().unwrap().len(),
            2,
            "n1 sees a claim then a release from the dropped future's guard"
        );
        assert!(n1_claims.lock().unwrap()[1].release);
        assert_eq!(
            n2_claims.lock().unwrap().len(),
            2,
            "n2 sees a claim then a release even though its first claim never answered"
        );
        assert!(n2_claims.lock().unwrap()[1].release);
        assert!(n1_commands.lock().unwrap().is_empty());
        assert!(n2_commands.lock().unwrap().is_empty());
    }

    // An untyped step never enters the claim phase, so a PMIx prepare
    // failure on it must not send any ClaimStep (claim or release) either.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_untyped_steps_pmix_prepare_failure_sends_no_claim_release() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;

        let (n1_agent, n1_claims, n1_commands, _) =
            claim_recording_agent(Some(Ok(ran(0, false))), None);
        let n1 = spawn_probe_agent_server(n1_agent).await;
        let (n2_agent, n2_claims, n2_commands, _) =
            claim_recording_agent(Some(Ok(ran(0, false))), None);
        let n2 = spawn_probe_agent_server(n2_agent).await;

        let job_id =
            two_node_typed_step_job(&svc, "ubuntu", n1.port(), n2.port(), step_capable()).await;

        let mut req = step_request(job_id, false, false);
        req.mpi = spur_core::mpi::MPI_PMIX.into();

        svc.run_step(Request::new(req))
            .await
            .expect_err("PMIx prepare failing must fail the step");

        assert!(
            n1_claims.lock().unwrap().is_empty(),
            "n1 never claimed, so it must not see a release either"
        );
        assert!(
            n2_claims.lock().unwrap().is_empty(),
            "n2 never claimed, so it must not see a release either"
        );
        assert!(n1_commands.lock().unwrap().is_empty());
        assert!(n2_commands.lock().unwrap().is_empty());
    }

    // The claim phase re-checks the step's terminal state before dispatching:
    // a step cancelled while claiming must never see a RunCommand, and its
    // already-granted claims must be released.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_step_does_not_dispatch_a_step_cancelled_while_claiming() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;

        let (n1_agent, n1_claims, n1_commands, _) =
            claim_recording_agent(Some(Ok(ran(0, false))), None);
        let n1 = spawn_probe_agent_server(n1_agent).await;

        let svc_for_hook = svc.clone();
        let job_for_hook = Arc::new(std::sync::OnceLock::new());
        let job_for_hook_set = job_for_hook.clone();
        let (n2_agent, n2_claims, n2_commands, _) =
            claim_recording_agent(Some(Ok(ran(0, false))), None);
        let mut n2_agent = n2_agent;
        n2_agent.on_claim = Some(Arc::new(move || {
            if let Some(job_id) = job_for_hook_set.get() {
                svc_for_hook
                    .cluster
                    .record_step_complete(*job_id, 0, 0, false, true)
                    .expect("mark the step cancelled while n2 is claiming");
            }
        }));
        let n2 = spawn_probe_agent_server(n2_agent).await;

        let job_id =
            two_node_typed_step_job(&svc, "ubuntu", n1.port(), n2.port(), step_capable()).await;
        job_for_hook.set(job_id).expect("set once");

        let status = svc
            .run_step(Request::new(step_request(job_id, false, true)))
            .await
            .expect_err("a step cancelled while claiming must never report a false success");
        assert_eq!(status.code(), tonic::Code::FailedPrecondition);
        assert!(status.message().contains("was cancelled"));

        assert!(n1_commands.lock().unwrap().is_empty(), "n1 must not run");
        assert!(n2_commands.lock().unwrap().is_empty(), "n2 must not run");
        assert_eq!(
            n1_claims.lock().unwrap().len(),
            2,
            "n1's claim is released once the step is seen cancelled"
        );
        assert!(n1_claims.lock().unwrap()[1].release);
        assert_eq!(
            n2_claims.lock().unwrap().len(),
            2,
            "n2's own claim is released too"
        );
        assert!(n2_claims.lock().unwrap()[1].release);

        let step = svc
            .cluster
            .get_steps(job_id)
            .into_iter()
            .find(|s| s.step_id == 0)
            .expect("step");
        assert_eq!(step.state, spur_core::step::StepState::Cancelled);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_step_records_an_oom_killed_step() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        let (job_id, _) = step_on_recording_agent(&svc, step_capable(), Ok(ran(137, true))).await;
        let resp = svc
            .run_step(Request::new(step_request(job_id, false, true)))
            .await
            .expect("an OOM-killed step still reports")
            .into_inner();
        assert!(resp.oom_killed);
        let step = svc
            .cluster
            .get_steps(job_id)
            .into_iter()
            .find(|s| s.step_id == 0)
            .expect("step");
        assert_eq!(step.state, spur_core::step::StepState::OutOfMemory);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_step_allows_uid_match_despite_username_mismatch() {
        use spur_core::job::JobState;
        use spur_core::resource::{ResourceAllocations, ResourceSet};
        use spur_core::step::{JobStep, StepState, TaskDistribution};

        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;

        svc.cluster
            .register_node(
                "n1".into(),
                "n1".into(),
                ResourceSet {
                    cpus: 8,
                    memory_mb: 16000,
                    ..Default::default()
                },
                "127.0.0.1".into(),
                6818,
                String::new(),
                String::new(),
                spur_core::node::NodeSource::NativeHost,
                std::collections::HashMap::new(),
                Vec::new(),
                true,
            )
            .unwrap();
        for _ in 0..200 {
            if svc.cluster.get_node("n1").is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }

        let owner_uid = 1000;
        let spec = spur_core::job::JobSpec {
            name: "uid-owned".into(),
            user: "jwt-subject".into(),
            uid: owner_uid,
            num_nodes: 1,
            num_tasks: 1,
            cpus_per_task: 1,
            work_dir: "/tmp".into(),
            ..Default::default()
        };
        let job_id = svc.cluster.submit_job(spec).unwrap().job_id;
        let res = ResourceAllocations::with_scalar(1, 1000);
        let per_node: std::collections::HashMap<_, _> =
            [("n1".to_string(), res.clone())].into_iter().collect();
        svc.cluster
            .start_job(job_id, vec!["n1".into()], res, per_node)
            .unwrap();
        for _ in 0..200 {
            if svc.cluster.get_job(job_id).map(|j| j.state) == Some(JobState::Running) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }

        let allocated_nodes = svc.cluster.get_job(job_id).unwrap().allocated_nodes.clone();
        svc.cluster
            .create_step(JobStep {
                job_id,
                step_id: 0,
                name: "id".into(),
                state: StepState::Running,
                num_tasks: 1,
                cpus_per_task: 1,
                resources: ResourceAllocations::default(),
                nodes: allocated_nodes,
                distribution: TaskDistribution::Block,
                start_time: Some(chrono::Utc::now()),
                end_time: None,
                exit_code: None,
                pty: false,
                job_shell: false,
            })
            .expect("test setup: seed step for run_step");

        svc.run_step(Request::new(RunStepRequest {
            job_id,
            command: vec!["id".into()],
            uid: owner_uid,
            step_id: 0,
            user: "local-wire-name".into(),
            ..Default::default()
        }))
        .await
        .expect("uid match must authorize step dispatch despite username mismatch");
    }

    async fn assign_ha_control_plane(svc: &ControllerService) {
        use spur_core::k0s::{K0sPhase, K0sRole};
        use spur_core::node::NodeSource;
        for (i, name) in ["cp-a", "cp-b", "cp-c"].iter().enumerate() {
            svc.cluster
                .register_node(
                    (*name).into(),
                    (*name).into(),
                    spur_core::resource::ResourceSet {
                        cpus: 4,
                        memory_mb: 8000,
                        ..Default::default()
                    },
                    "127.0.0.1".into(),
                    6818 + i as u16,
                    String::new(),
                    String::new(),
                    NodeSource::NativeHost,
                    std::collections::HashMap::new(),
                    Vec::new(),
                    true,
                )
                .unwrap();
            svc.cluster
                .assign_node_k0s(
                    name,
                    K0sRole::Controller,
                    &format!("10.44.0.{}", i + 1),
                    "10.42.0.0/24",
                    None,
                )
                .unwrap();
        }
        svc.cluster
            .set_k0s_phase(
                K0sPhase::Ready,
                Some("cp-a".into()),
                vec!["cp-a".into(), "cp-b".into(), "cp-c".into()],
                Vec::new(),
                false,
            )
            .unwrap();
    }

    // A bare `spur k8s up` (no flags) on an assigned 3-CP cluster is idempotent: it must target the
    // recorded set, not re-resolve against the replicas=1 config default and spuriously reject.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cluster_up_bare_reup_on_ha_cluster_is_idempotent() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = k0s_test_service(&dir).await;
        assign_ha_control_plane(&svc).await;

        let resp = svc
            .cluster_up(Request::new(ClusterUpRequest {
                // explicit admin caller: an empty caller is no longer treated as admin
                caller: "root".into(),
                ..Default::default()
            }))
            .await
            .expect("bare re-up of an assigned HA cluster must be accepted")
            .into_inner();
        assert!(resp.accepted);
    }

    // An explicit replica count that doesn't match the assigned set is still rejected.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cluster_up_mismatched_replicas_on_ha_cluster_is_rejected() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = k0s_test_service(&dir).await;
        assign_ha_control_plane(&svc).await;

        let err = svc
            .cluster_up(Request::new(ClusterUpRequest {
                // explicit admin caller: an empty caller is no longer treated as admin
                caller: "root".into(),
                control_plane_replicas: Some(1),
                ..Default::default()
            }))
            .await
            .expect_err("shrinking an assigned 3-CP cluster must be rejected");
        assert_eq!(err.code(), Code::FailedPrecondition);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cluster_up_denied_for_non_admin_caller() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = k0s_test_service(&dir).await;
        svc.cluster
            .association_cache()
            .insert_association("alice", "physics");
        let err = svc
            .cluster_up(Request::new(ClusterUpRequest {
                caller: "alice".into(),
                ..Default::default()
            }))
            .await
            .expect_err("a non-admin caller must not bring the cluster up");
        assert_eq!(err.code(), Code::PermissionDenied);
    }

    // Real RPC path, not just the raw cache method: a named caller must not become admin just
    // because the association cache hasn't loaded yet (fail closed on a cold cache).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cluster_up_denied_for_non_root_caller_on_cold_cache_with_accounting_enabled() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut config = k0s_test_config();
        config.accounting.database_url = "postgresql://unused-in-test".into();
        let svc = test_service_with(&dir, config).await;
        assert!(!svc.cluster.association_cache().is_loaded());

        let err = svc
            .cluster_up(Request::new(ClusterUpRequest {
                caller: "alice".into(),
                ..Default::default()
            }))
            .await
            .expect_err("a cold association cache must not grant admin");
        assert_eq!(err.code(), Code::PermissionDenied);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cluster_down_denied_for_non_admin_caller() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = k0s_test_service(&dir).await;
        svc.cluster
            .association_cache()
            .insert_association("alice", "physics");
        let err = svc
            .cluster_down(Request::new(ClusterDownRequest {
                caller: "alice".into(),
                ..Default::default()
            }))
            .await
            .expect_err("a non-admin caller must not tear the cluster down");
        assert_eq!(err.code(), Code::PermissionDenied);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cluster_up_allowed_for_admin_level_caller() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = k0s_test_service(&dir).await;
        svc.cluster
            .register_node(
                "cp-a".into(),
                "cp-a".into(),
                spur_core::resource::ResourceSet {
                    cpus: 4,
                    memory_mb: 8000,
                    ..Default::default()
                },
                "127.0.0.1".into(),
                6818,
                String::new(),
                String::new(),
                spur_core::node::NodeSource::NativeHost,
                std::collections::HashMap::new(),
                Vec::new(),
                true,
            )
            .unwrap();
        svc.cluster
            .association_cache()
            .insert_admin_level("carol", "Admin");
        let resp = svc
            .cluster_up(Request::new(ClusterUpRequest {
                caller: "carol".into(),
                control_plane_replicas: Some(1),
                ..Default::default()
            }))
            .await
            .expect("an Admin-level caller may bring the cluster up")
            .into_inner();
        assert!(resp.accepted);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cluster_up_allowed_for_cluster_admins_identity() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut config = k0s_test_config();
        config.auth.cluster_admins = vec!["erin".into()];
        let svc = test_service_with(&dir, config).await;
        register_plain_node(&svc, "cp-a", 6818).await;
        let mut request = Request::new(ClusterUpRequest {
            caller: "mallory".into(),
            control_plane_replicas: Some(1),
            ..Default::default()
        });
        request.extensions_mut().insert(spur_core::auth::Identity {
            user: "erin".into(),
            uid: 1001,
            gid: 1001,
            is_admin: false,
            trusted_unix: true,
        });
        let resp = svc
            .cluster_up(request)
            .await
            .expect("cluster_admins identity may bring the cluster up")
            .into_inner();
        assert!(resp.accepted);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cluster_up_bound_user_cannot_claim_root() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        let mut request = Request::new(ClusterUpRequest {
            caller: "root".into(),
            ..Default::default()
        });
        request.extensions_mut().insert(spur_core::auth::Identity {
            user: "alice".into(),
            uid: 1000,
            gid: 1000,
            is_admin: false,
            trusted_unix: true,
        });
        let err = svc
            .cluster_up(request)
            .await
            .expect_err("a bound non-admin must not become root by request field");
        assert_eq!(err.code(), Code::PermissionDenied);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fabric_topology_rpc_tracks_registered_membership_changes() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        for (generation, domain) in [(1, "7"), (2, "8")] {
            register_test_fabric_node(&svc, generation, domain).await;
            let result = svc
                .get_fabric_topology(Request::new(()))
                .await
                .unwrap()
                .into_inner();
            assert_eq!(result.namespace, "test");
            assert_eq!(result.blocks.len(), 1);
            assert_eq!(result.blocks[0].key.as_ref().unwrap().fabric_domain, domain);
            assert_eq!(result.blocks[0].members[0].inventory_generation, generation);
            assert_eq!(
                result.blocks[0].members[0]
                    .device
                    .as_ref()
                    .unwrap()
                    .stable_id,
                42
            );
            assert!(
                result.blocks[0].issues.is_empty(),
                "{:?}",
                result.blocks[0].issues
            );
        }
    }

    async fn register_test_fabric_node(svc: &ControllerService, generation: u64, domain: &str) {
        let mut request = Request::new(RegisterAgentRequest {
            hostname: "fabric-node".into(),
            address: "192.0.2.1".into(),
            port: 6818,
            resources: Some(spur_proto::proto::ResourceSet {
                cpus: 4,
                generation,
                fabric_binding_version: 1,
                block_file_revision: None,
                devices: vec![spur_proto::proto::Device {
                    gres_name: "gpu".into(),
                    stable_id: 42,
                    topology: Some(spur_proto::proto::DeviceTopology {
                        pci_bdf: Some("0001:04:00.0".into()),
                        fabric: Some(spur_proto::proto::FabricObservation {
                            source: "test".into(),
                            status: spur_proto::proto::ObservationStatus::ObservationObserved
                                as i32,
                            physical_domain_id: Some("rack-a".into()),
                            fabric_domain_id: Some(domain.into()),
                            endpoint_id: Some("1".into()),
                            physical_capacity: Some(8),
                            fabric_capacity: Some(1),
                            active_endpoints: vec!["1".into()],
                            local_endpoints: vec!["1".into()],
                            ..Default::default()
                        }),
                        ..Default::default()
                    }),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            ..Default::default()
        });
        request.extensions_mut().insert(viewer("admin", true));
        svc.register_agent(request).await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn block_file_validation_rpc_is_read_only_and_reports_membership_issues() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service_with(&dir, step_test_config()).await;
        register_test_fabric_node(&svc, 1, "7").await;
        let candidate = |text: &str| {
            Request::new(ValidateBlockFileRequest {
                content: text.into(),
            })
        };
        let view = svc
            .validate_block_file(candidate("BlockName=a Nodes=fabric-node"))
            .await
            .unwrap()
            .into_inner();
        assert!(
            view.blocks[0].issues.is_empty(),
            "{:?}",
            view.blocks[0].issues
        );
        assert!(view.blocks[0].file_revision.is_none());
        assert_eq!(view.notices.len(), 1);
        assert!(!view.notices[0].warning);
        assert!(svc.cluster.fabric_view(Utc::now()).blocks[0]
            .file_revision
            .is_none());
        let invalid = svc
            .validate_block_file(candidate("BlockName=a Nodes=missing"))
            .await
            .unwrap()
            .into_inner();
        assert!(!invalid
            .blocks
            .iter()
            .find(|block| block.file_revision.is_some())
            .unwrap()
            .issues
            .is_empty());
        let error = svc
            .validate_block_file(candidate("BlockSizes=2"))
            .await
            .unwrap_err();
        assert_eq!(error.code(), tonic::Code::InvalidArgument);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn same_fabric_submission_validates_and_preserves_constraint() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service_with(&dir, step_test_config()).await;
        for constraint in ["same(gpu.vpod_id)", "same(gpu.fabric_domain_id)"] {
            let response = svc
                .submit_job(Request::new(SubmitJobRequest {
                    spec: Some(JobSpec {
                        user: "test".into(),
                        script: "#!/bin/sh\ntrue\n".into(),
                        partition: "default".into(),
                        num_nodes: 1,
                        num_tasks: 1,
                        gpus: Some(spur_proto::proto::GpuRequest {
                            count: 1,
                            gpu_type: String::new(),
                        }),
                        constraint: constraint.into(),
                        ..Default::default()
                    }),
                }))
                .await
                .unwrap()
                .into_inner();
            let job = svc.cluster.get_job(response.job_id).unwrap();
            assert_eq!(job.spec.constraint.as_deref(), Some(constraint));
        }
        for constraint in ["same(gpu.vpod_id)|fast", "same(gpu.unknown)"] {
            let error = svc
                .submit_job(Request::new(SubmitJobRequest {
                    spec: Some(JobSpec {
                        user: "test".into(),
                        script: "#!/bin/sh\ntrue\n".into(),
                        partition: "default".into(),
                        num_nodes: 1,
                        num_tasks: 1,
                        gpus: Some(spur_proto::proto::GpuRequest {
                            count: 1,
                            gpu_type: String::new(),
                        }),
                        constraint: constraint.into(),
                        ..Default::default()
                    }),
                }))
                .await
                .unwrap_err();
            assert_eq!(error.code(), tonic::Code::InvalidArgument);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fabric_placement_is_validated_before_raft_charges_resources() {
        use spur_core::fabric_binding::FabricBinding;
        let dir = tempfile::TempDir::new().unwrap();
        let mut config = step_test_config();
        config.topology = Some(spur_core::topology::TopologyConfig {
            external: Some(spur_core::topology::ExternalFabricConfig {
                block_file: None,
                loaded_block_file: None,
            }),
            ..Default::default()
        });
        let svc = test_service_with(&dir, config).await;
        register_test_fabric_node(&svc, 1, "7").await;
        let id = svc
            .cluster
            .submit_job(spur_core::job::JobSpec {
                user: "test".into(),
                uid: 1000,
                gid: 1000,
                partition: Some("default".into()),
                script: Some("true".into()),
                constraint: Some("same(gpu.fabric_domain_id)".into()),
                gpus: Some(spur_core::gpu_request::GpuRequest::new(1, None)),
                ..Default::default()
            })
            .unwrap()
            .job_id;
        let mut allocation = spur_core::resource::ResourceAllocations {
            cpus: 1,
            generation: 1,
            devices: [(
                "gpu".into(),
                vec![spur_core::resource::AllocatedDevice::injectable(42)],
            )]
            .into(),
            ..Default::default()
        };
        let reserve = |allocation: &spur_core::resource::ResourceAllocations| {
            svc.cluster.reserve_placement(
                id,
                vec!["fabric-node".into()],
                allocation.clone(),
                [("fabric-node".into(), allocation.clone())].into(),
                false,
                false,
            )
        };
        assert!(reserve(&allocation)
            .unwrap_err()
            .to_string()
            .contains("fabric binding"));
        assert_eq!(
            svc.cluster
                .get_node("fabric-node")
                .unwrap()
                .alloc_resources
                .total_device_count("gpu"),
            0
        );
        allocation.fabric_binding = Some(
            FabricBinding::for_allocation(
                &svc.cluster.fabric_view(Utc::now()).blocks[0],
                "fabric-node",
                &allocation,
            )
            .unwrap(),
        );
        register_test_fabric_node(&svc, 2, "8").await;
        assert!(reserve(&allocation).is_err());
        assert_eq!(
            svc.cluster
                .get_node("fabric-node")
                .unwrap()
                .alloc_resources
                .total_device_count("gpu"),
            0
        );
        allocation.generation = 2;
        allocation.fabric_binding = Some(
            FabricBinding::for_allocation(
                &svc.cluster.fabric_view(Utc::now()).blocks[0],
                "fabric-node",
                &allocation,
            )
            .unwrap(),
        );
        reserve(&allocation).unwrap();
        let stored = svc.cluster.get_job(id).unwrap();
        assert_eq!(
            stored.per_node_alloc["fabric-node"].fabric_binding,
            allocation.fabric_binding
        );
        assert_eq!(
            job_to_proto(&stored).fabric_bindings["fabric-node"].inventory_generation,
            2
        );
    }

    async fn register_plain_node(svc: &ControllerService, name: &str, port: u16) {
        svc.cluster
            .register_node(
                name.into(),
                name.into(),
                spur_core::resource::ResourceSet {
                    cpus: 4,
                    memory_mb: 8000,
                    ..Default::default()
                },
                "127.0.0.1".into(),
                port,
                String::new(),
                String::new(),
                spur_core::node::NodeSource::NativeHost,
                std::collections::HashMap::new(),
                Vec::new(),
                true,
            )
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cluster_up_is_refused_and_records_nothing_without_the_reconcile_loop() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        register_plain_node(&svc, "node-a", 6818).await;
        let err = svc
            .cluster_up(Request::new(ClusterUpRequest {
                caller: "root".into(),
                nodes: "node-a".into(),
                ..Default::default()
            }))
            .await
            .expect_err("nothing would ever act on the request");
        assert_eq!(err.code(), Code::FailedPrecondition);
        assert!(
            err.message().contains("k0s management is not running"),
            "got: {}",
            err.message()
        );
        let state = svc.cluster.k0s_state();
        assert_eq!(state.phase, spur_core::k0s::K0sPhase::Down);
        assert!(
            state.member_nodes.is_empty(),
            "got: {:?}",
            state.member_nodes
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cluster_down_is_refused_without_the_reconcile_loop_while_a_role_is_held() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        register_plain_node(&svc, "node-a", 6818).await;
        svc.cluster
            .set_k0s_phase(
                spur_core::k0s::K0sPhase::Ready,
                Some("node-a".into()),
                vec!["node-a".into()],
                vec!["node-a".into()],
                false,
            )
            .unwrap();
        svc.cluster
            .assign_node_k0s(
                "node-a",
                spur_core::k0s::K0sRole::Single,
                "10.44.0.1",
                "10.42.0.0/24",
                None,
            )
            .unwrap();
        let err = svc
            .cluster_down(Request::new(ClusterDownRequest {
                caller: "root".into(),
                ..Default::default()
            }))
            .await
            .expect_err("nothing would stop the running components");
        assert_eq!(err.code(), Code::FailedPrecondition);
        assert_eq!(
            svc.cluster.k0s_state().phase,
            spur_core::k0s::K0sPhase::Ready
        );
    }

    async fn assign_job_cluster_node(svc: &ControllerService, name: &str) {
        crate::cluster::tests::run_cluster_job_unplaced(&svc.cluster, 7);
        if svc.cluster.k8s_job_cluster(7).is_none() {
            list_in_job_cluster(svc, name).await;
        }
        <crate::cluster::ClusterManager as crate::raft::StateMachineApply>::apply_operation(
            &svc.cluster,
            &spur_core::wal::WalOperation::NodeK0sAssign {
                name: name.to_string(),
                role: spur_core::k0s::K0sRole::Controller,
                mesh_ip: "10.44.0.9".to_string(),
                pod_cidr: "10.42.9.0/24".to_string(),
                cluster_job: Some(7),
            },
        );
        assert!(svc.cluster.get_node(name).unwrap().k0s_role.is_some());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cluster_up_ignores_job_cluster_nodes() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = k0s_test_service(&dir).await;
        register_plain_node(&svc, "node-a", 6818).await;
        register_plain_node(&svc, "job-node", 6819).await;
        assign_job_cluster_node(&svc, "job-node").await;

        let resp = svc
            .cluster_up(Request::new(ClusterUpRequest {
                caller: "root".into(),
                nodes: "node-a".into(),
                ..Default::default()
            }))
            .await
            .expect("a job cluster's role is not a legacy teardown in progress")
            .into_inner();
        assert!(resp.accepted);
        assert_eq!(svc.cluster.k0s_state().member_nodes, vec!["node-a"]);
    }

    async fn list_in_job_cluster(svc: &ControllerService, node: &str) {
        crate::cluster::tests::run_cluster_job_unplaced(&svc.cluster, 7);
        <crate::cluster::ClusterManager as crate::raft::StateMachineApply>::apply_operation(
            &svc.cluster,
            &spur_core::wal::WalOperation::K8sJobClusterSet {
                job_id: 7,
                name: "job-7".to_string(),
                phase: spur_core::k0s::K0sPhase::Provisioning,
                control_plane_nodes: vec![node.to_string()],
                member_nodes: vec![node.to_string()],
                reset_requested: false,
                script_released: false,
            },
        );
        assert!(svc.cluster.k8s_job_cluster(7).is_some());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cluster_up_refuses_a_job_cluster_node() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = k0s_test_service(&dir).await;
        register_plain_node(&svc, "node-a", 6818).await;
        register_plain_node(&svc, "job-node", 6819).await;
        register_plain_node(&svc, "listed-node", 6820).await;
        list_in_job_cluster(&svc, "listed-node").await;
        assign_job_cluster_node(&svc, "job-node").await;

        for node in ["job-node", "listed-node"] {
            let err = svc
                .cluster_up(Request::new(ClusterUpRequest {
                    caller: "root".into(),
                    nodes: format!("node-a,{node}"),
                    ..Default::default()
                }))
                .await
                .expect_err("a job cluster's node cannot join the legacy cluster");
            assert_eq!(err.code(), Code::FailedPrecondition);
            assert!(err.message().contains(node), "{}", err.message());
            assert!(err.message().contains("job 7"), "{}", err.message());
        }
        assert!(svc.cluster.k0s_state().member_nodes.is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bare_cluster_up_does_not_elect_a_job_cluster_node() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = k0s_test_service(&dir).await;
        register_plain_node(&svc, "a-job", 6818).await;
        register_plain_node(&svc, "b-node", 6819).await;
        list_in_job_cluster(&svc, "a-job").await;

        let resp = svc
            .cluster_up(Request::new(ClusterUpRequest {
                caller: "root".into(),
                ..Default::default()
            }))
            .await
            .expect("a bare up still elects from the nodes no job cluster holds")
            .into_inner();
        assert!(resp.accepted);
        assert_eq!(
            svc.cluster.k0s_state().controllers(),
            vec!["b-node"],
            "the lowest-named node belongs to a job cluster and is skipped"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cluster_up_refuses_a_job_node_named_as_control_plane() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = k0s_test_service(&dir).await;
        register_plain_node(&svc, "node-a", 6818).await;
        register_plain_node(&svc, "job-node", 6819).await;
        list_in_job_cluster(&svc, "job-node").await;

        for request in [
            ClusterUpRequest {
                control_plane_nodes: vec!["job-node".into()],
                ..Default::default()
            },
            ClusterUpRequest {
                control_plane_node: Some("job-node".into()),
                ..Default::default()
            },
        ] {
            let err = svc
                .cluster_up(Request::new(ClusterUpRequest {
                    caller: "root".into(),
                    ..request
                }))
                .await
                .expect_err("a job cluster's node cannot be a legacy control plane");
            assert_eq!(err.code(), Code::FailedPrecondition);
            assert!(err.message().contains("job-node"), "{}", err.message());
            assert!(err.message().contains("job 7"), "{}", err.message());
        }
        assert!(svc.cluster.k0s_state().controllers().is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cluster_remove_nodes_refuses_a_node_a_job_lists_but_has_not_roled() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        scoped_assigned_cluster(&svc).await;
        list_in_job_cluster(&svc, "node-b").await;

        let err = svc
            .cluster_remove_nodes(Request::new(ClusterRemoveNodesRequest {
                nodes: "node-b".into(),
                caller: "root".into(),
                ..Default::default()
            }))
            .await
            .expect_err("a job-listed node must not be drained and reset as a legacy member");
        assert_eq!(err.code(), Code::FailedPrecondition);
        assert!(err.message().contains("job 7"), "{}", err.message());
        assert!(svc.cluster.k0s_state().is_member("node-b"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cluster_add_nodes_refuses_a_job_cluster_node() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = k0s_test_service(&dir).await;
        scoped_assigned_cluster(&svc).await;
        register_plain_node(&svc, "job-node", 6830).await;
        register_plain_node(&svc, "listed-node", 6831).await;
        list_in_job_cluster(&svc, "listed-node").await;
        assign_job_cluster_node(&svc, "job-node").await;

        for node in ["job-node", "listed-node"] {
            let err = svc
                .cluster_add_nodes(Request::new(ClusterAddNodesRequest {
                    caller: "root".into(),
                    nodes: node.into(),
                    ..Default::default()
                }))
                .await
                .expect_err("a job cluster's node cannot join the legacy cluster");
            assert_eq!(err.code(), Code::FailedPrecondition);
            assert!(err.message().contains(node), "{}", err.message());
            assert!(err.message().contains("job 7"), "{}", err.message());
        }
        assert_eq!(
            svc.cluster.k0s_state().member_nodes,
            vec!["node-a", "node-b"]
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cluster_down_ignores_job_cluster_nodes() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        register_plain_node(&svc, "node-a", 6818).await;
        register_plain_node(&svc, "job-node", 6819).await;
        svc.cluster
            .set_k0s_phase(
                spur_core::k0s::K0sPhase::Provisioning,
                Some("node-a".into()),
                vec!["node-a".into()],
                vec!["node-a".into()],
                false,
            )
            .unwrap();
        assign_job_cluster_node(&svc, "job-node").await;

        svc.cluster_down(Request::new(ClusterDownRequest {
            caller: "root".into(),
            ..Default::default()
        }))
        .await
        .expect("no legacy node holds a role, so recording Down is the whole teardown");
        assert_eq!(
            svc.cluster.k0s_state().phase,
            spur_core::k0s::K0sPhase::Down
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cluster_down_clears_a_stuck_provisioning_without_the_reconcile_loop() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        register_plain_node(&svc, "node-a", 6818).await;
        svc.cluster
            .set_k0s_phase(
                spur_core::k0s::K0sPhase::Provisioning,
                Some("node-a".into()),
                vec!["node-a".into()],
                vec!["node-a".into()],
                false,
            )
            .unwrap();
        svc.cluster_down(Request::new(ClusterDownRequest {
            caller: "root".into(),
            ..Default::default()
        }))
        .await
        .expect("no role is held, so recording Down is the whole teardown");
        assert_eq!(
            svc.cluster.k0s_state().phase,
            spur_core::k0s::K0sPhase::Down
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cluster_add_nodes_is_refused_without_the_reconcile_loop() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        register_plain_node(&svc, "node-a", 6818).await;
        register_plain_node(&svc, "node-b", 6819).await;
        svc.cluster
            .set_k0s_phase(
                spur_core::k0s::K0sPhase::Provisioning,
                Some("node-a".into()),
                vec!["node-a".into()],
                vec!["node-a".into()],
                false,
            )
            .unwrap();
        let err = svc
            .cluster_add_nodes(Request::new(ClusterAddNodesRequest {
                caller: "root".into(),
                nodes: "node-b".into(),
                ..Default::default()
            }))
            .await
            .expect_err("nothing would enroll the node");
        assert_eq!(err.code(), Code::FailedPrecondition);
        assert_eq!(svc.cluster.k0s_state().member_nodes, vec!["node-a"]);
    }

    /// `reconfigure` swaps the live config but cannot stop a loop started at boot, so a
    /// controller that booted with `[cluster] enabled` must keep accepting `up`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cluster_up_still_accepted_after_reconfigure_drops_the_cluster_section() {
        let dir = tempfile::TempDir::new().unwrap();
        let conf_path = dir.path().join("spur.conf");
        let with_cluster = "cluster_name = \"test\"\n\
             [controller]\nfirst_job_id = 1\n\
             [[partitions]]\nname = \"default\"\ndefault = true\nnodes = \"ALL\"\n\
             [cluster]\nenabled = true\n";
        std::fs::write(&conf_path, with_cluster).unwrap();
        let config = spur_core::config::SlurmConfig::load_from_file(&conf_path).unwrap();
        let cluster = std::sync::Arc::new(
            crate::cluster::ClusterManager::new_with_config_path(
                config,
                dir.path(),
                Some(conf_path.clone()),
            )
            .unwrap(),
        );
        let svc = test_service_over(&dir, cluster).await;
        register_plain_node(&svc, "node-a", 6818).await;

        std::fs::write(
            &conf_path,
            with_cluster.replace("[cluster]\nenabled = true\n", ""),
        )
        .unwrap();
        svc.cluster.reconfigure().unwrap();
        assert!(
            !svc.cluster.config().cluster.enabled,
            "reconfigure must swap the live config"
        );

        let resp = svc
            .cluster_up(Request::new(ClusterUpRequest {
                caller: "root".into(),
                nodes: "node-a".into(),
                ..Default::default()
            }))
            .await
            .expect("the loop started at boot is still running");
        assert!(resp.into_inner().accepted);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cluster_up_scopes_membership_to_selected_nodes() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = k0s_test_service(&dir).await;
        for (i, n) in ["node-a", "node-b", "node-c"].iter().enumerate() {
            register_plain_node(&svc, n, 6818 + i as u16).await;
        }
        let resp = svc
            .cluster_up(Request::new(ClusterUpRequest {
                // explicit admin caller: an empty caller is no longer treated as admin
                caller: "root".into(),
                nodes: "node-a,node-b".into(),
                ..Default::default()
            }))
            .await
            .expect("scoped up accepted")
            .into_inner();
        assert!(resp.accepted);
        assert_eq!(
            svc.cluster.k0s_state().member_nodes,
            vec!["node-a", "node-b"]
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cluster_up_rejects_control_plane_outside_scope() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = k0s_test_service(&dir).await;
        for (i, n) in ["node-a", "node-b", "node-c"].iter().enumerate() {
            register_plain_node(&svc, n, 6818 + i as u16).await;
        }
        let err = svc
            .cluster_up(Request::new(ClusterUpRequest {
                // explicit admin caller: an empty caller is no longer treated as admin
                caller: "root".into(),
                nodes: "node-a,node-b".into(),
                control_plane_nodes: vec!["node-c".into()],
                ..Default::default()
            }))
            .await
            .expect_err("a control plane outside the node scope must be rejected");
        assert_eq!(err.code(), Code::InvalidArgument);
    }

    async fn scoped_assigned_cluster(svc: &ControllerService) {
        for (i, n) in ["node-a", "node-b", "node-c"].iter().enumerate() {
            register_plain_node(svc, n, 6818 + i as u16).await;
        }
        svc.cluster
            .set_k0s_phase(
                spur_core::k0s::K0sPhase::Provisioning,
                Some("node-a".into()),
                vec!["node-a".into()],
                vec!["node-a".into(), "node-b".into()],
                false,
            )
            .unwrap();
        svc.cluster
            .assign_node_k0s(
                "node-a",
                spur_core::k0s::K0sRole::Single,
                "10.44.0.1",
                "10.42.0.0/24",
                None,
            )
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cluster_add_nodes_unions_into_scoped_member_set() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = k0s_test_service(&dir).await;
        // Scoped to {node-a, node-b}; node-c is registered but out of scope.
        scoped_assigned_cluster(&svc).await;
        let resp = svc
            .cluster_add_nodes(Request::new(ClusterAddNodesRequest {
                nodes: "node-c".into(),
                caller: "root".into(),
                ..Default::default()
            }))
            .await
            .expect("add-nodes accepted")
            .into_inner();
        assert!(resp.accepted);
        assert_eq!(
            svc.cluster.k0s_state().member_nodes,
            vec!["node-a", "node-b", "node-c"]
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cluster_add_nodes_rejected_on_whole_inventory_cluster() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = k0s_test_service(&dir).await;
        for (i, n) in ["node-a", "node-b"].iter().enumerate() {
            register_plain_node(&svc, n, 6818 + i as u16).await;
        }
        // Whole-inventory up (empty member_nodes) — new nodes auto-enroll, so add-nodes is rejected.
        svc.cluster
            .set_k0s_phase(
                spur_core::k0s::K0sPhase::Ready,
                Some("node-a".into()),
                vec!["node-a".into()],
                Vec::new(),
                false,
            )
            .unwrap();
        let err = svc
            .cluster_add_nodes(Request::new(ClusterAddNodesRequest {
                nodes: "node-b".into(),
                caller: "root".into(),
                ..Default::default()
            }))
            .await
            .expect_err("add-nodes on a whole-inventory cluster must be rejected");
        assert_eq!(err.code(), Code::FailedPrecondition);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cluster_add_nodes_rejects_control_plane_node() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = k0s_test_service(&dir).await;
        scoped_assigned_cluster(&svc).await; // control plane = node-a
        let err = svc
            .cluster_add_nodes(Request::new(ClusterAddNodesRequest {
                nodes: "node-a".into(),
                caller: "root".into(),
                ..Default::default()
            }))
            .await
            .expect_err("adding a control-plane node must be rejected");
        assert_eq!(err.code(), Code::InvalidArgument);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cluster_remove_nodes_rejects_control_plane_node() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        scoped_assigned_cluster(&svc).await; // control plane = node-a
        let err = svc
            .cluster_remove_nodes(Request::new(ClusterRemoveNodesRequest {
                nodes: "node-a".into(),
                caller: "root".into(),
                ..Default::default()
            }))
            .await
            .expect_err("removing a control-plane node must be rejected");
        assert_eq!(err.code(), Code::InvalidArgument);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cluster_remove_nodes_rejects_unregistered_node() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        scoped_assigned_cluster(&svc).await;
        let err = svc
            .cluster_remove_nodes(Request::new(ClusterRemoveNodesRequest {
                nodes: "ghost".into(),
                caller: "root".into(),
                ..Default::default()
            }))
            .await
            .expect_err("removing an unregistered node must be rejected");
        assert_eq!(err.code(), Code::InvalidArgument);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cluster_remove_nodes_rejected_when_down() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        for (i, n) in ["node-a", "node-b"].iter().enumerate() {
            register_plain_node(&svc, n, 6818 + i as u16).await;
        }
        // Cluster never brought up (phase Down) — nothing to remove.
        let err = svc
            .cluster_remove_nodes(Request::new(ClusterRemoveNodesRequest {
                nodes: "node-b".into(),
                caller: "root".into(),
                ..Default::default()
            }))
            .await
            .expect_err("remove on a down cluster must be rejected");
        assert_eq!(err.code(), Code::FailedPrecondition);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cluster_remove_nodes_denied_for_non_admin_caller() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        scoped_assigned_cluster(&svc).await;
        let err = svc
            .cluster_remove_nodes(Request::new(ClusterRemoveNodesRequest {
                nodes: "node-b".into(),
                caller: "mallory".into(),
                ..Default::default()
            }))
            .await
            .expect_err("non-admin must not remove nodes");
        assert_eq!(err.code(), Code::PermissionDenied);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cluster_remove_nodes_rejected_on_whole_inventory_cluster() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        for (i, n) in ["node-a", "node-b"].iter().enumerate() {
            register_plain_node(&svc, n, 6818 + i as u16).await;
        }
        // Whole-inventory up (empty member_nodes) — a removed node would just re-enroll, so reject.
        svc.cluster
            .set_k0s_phase(
                spur_core::k0s::K0sPhase::Ready,
                Some("node-a".into()),
                vec!["node-a".into()],
                Vec::new(),
                false,
            )
            .unwrap();
        let err = svc
            .cluster_remove_nodes(Request::new(ClusterRemoveNodesRequest {
                nodes: "node-b".into(),
                caller: "root".into(),
                ..Default::default()
            }))
            .await
            .expect_err("remove on a whole-inventory cluster must be rejected");
        assert_eq!(err.code(), Code::FailedPrecondition);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cluster_remove_nodes_rejects_emptying_the_member_set() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        // Scoped to exactly {node-a (CP), node-b}; removing node-b alone is fine, but requesting the
        // whole member set must be refused rather than flip the cluster to whole-inventory.
        scoped_assigned_cluster(&svc).await;
        let err = svc
            .cluster_remove_nodes(Request::new(ClusterRemoveNodesRequest {
                nodes: "node-a,node-b".into(),
                caller: "root".into(),
                ..Default::default()
            }))
            .await
            .expect_err("removing every member must be rejected");
        assert_eq!(err.code(), Code::FailedPrecondition);
        assert!(
            err.message().contains("would empty the cluster"),
            "unexpected error: {}",
            err.message()
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cluster_up_bare_reup_preserves_recorded_scope() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = k0s_test_service(&dir).await;
        scoped_assigned_cluster(&svc).await;
        let resp = svc
            .cluster_up(Request::new(ClusterUpRequest {
                // explicit admin caller: an empty caller is no longer treated as admin
                caller: "root".into(),
                ..Default::default()
            }))
            .await
            .expect("bare re-up accepted")
            .into_inner();
        assert!(resp.accepted);
        assert_eq!(
            svc.cluster.k0s_state().member_nodes,
            vec!["node-a", "node-b"]
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cluster_up_with_identical_scope_is_a_noop() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = k0s_test_service(&dir).await;
        scoped_assigned_cluster(&svc).await;
        // Same scope expressed again (not a bare re-up) must not rewrite the recorded state.
        let resp = svc
            .cluster_up(Request::new(ClusterUpRequest {
                // explicit admin caller: an empty caller is no longer treated as admin
                caller: "root".into(),
                nodes: "node-a,node-b".into(),
                ..Default::default()
            }))
            .await
            .expect("re-up with identical scope must succeed")
            .into_inner();
        assert!(resp.accepted);
        assert!(resp.message.contains("already up"), "got: {}", resp.message);
        assert_eq!(
            svc.cluster.k0s_state().member_nodes,
            vec!["node-a", "node-b"]
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cluster_up_rejects_scope_change_on_assigned_cluster() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = k0s_test_service(&dir).await;
        scoped_assigned_cluster(&svc).await;
        let err = svc
            .cluster_up(Request::new(ClusterUpRequest {
                // explicit admin caller: an empty caller is no longer treated as admin
                caller: "root".into(),
                nodes: "node-a,node-c".into(),
                ..Default::default()
            }))
            .await
            .expect_err("changing scope on an assigned cluster must be rejected");
        assert_eq!(err.code(), Code::FailedPrecondition);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cluster_up_rejected_while_teardown_drains_roles() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = k0s_test_service(&dir).await;
        scoped_assigned_cluster(&svc).await;
        // down clears the recorded scope/CP immediately; node-a's role drains on a later tick. A
        // re-up in that window must be rejected, not silently widen to the whole inventory.
        svc.cluster
            .set_k0s_phase(
                spur_core::k0s::K0sPhase::Down,
                None,
                Vec::new(),
                Vec::new(),
                false,
            )
            .unwrap();
        let err = svc
            .cluster_up(Request::new(ClusterUpRequest {
                // explicit admin caller: an empty caller is no longer treated as admin
                caller: "root".into(),
                ..Default::default()
            }))
            .await
            .expect_err("re-up during teardown must be rejected");
        assert_eq!(err.code(), Code::FailedPrecondition);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cluster_kubeconfig_admin_flag_denied_for_non_admin() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        svc.cluster
            .association_cache()
            .insert_association("alice", "physics");
        let err = svc
            .cluster_kubeconfig(Request::new(ClusterKubeconfigRequest {
                caller: "alice".into(),
                admin: true,
                ..Default::default()
            }))
            .await
            .expect_err("a non-admin must not get the cluster-admin kubeconfig");
        assert_eq!(err.code(), Code::PermissionDenied);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cluster_kubeconfig_other_user_denied_for_non_admin() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        svc.cluster
            .association_cache()
            .insert_default_account("alice", "physics");
        let err = svc
            .cluster_kubeconfig(Request::new(ClusterKubeconfigRequest {
                caller: "alice".into(),
                user: "bob".into(),
                ..Default::default()
            }))
            .await
            .expect_err("a non-admin must not mint another user's kubeconfig");
        assert_eq!(err.code(), Code::PermissionDenied);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cluster_kubeconfig_bare_self_scope_clears_authz_for_non_admin() {
        // A non-admin bare request (own scope) clears authz; the absent control-plane agent then
        // yields Unavailable, never PermissionDenied/InvalidArgument.
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        svc.cluster
            .association_cache()
            .insert_default_account("alice", "physics");
        let err = svc
            .cluster_kubeconfig(Request::new(ClusterKubeconfigRequest {
                caller: "alice".into(),
                ..Default::default()
            }))
            .await
            .expect_err("no control-plane agent is running in this test");
        assert_eq!(err.code(), Code::Unavailable);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cluster_kubeconfig_admin_may_target_other_user() {
        // An Admin caller clears authz for another user's scope; failure is the absent agent
        // (Unavailable), not PermissionDenied.
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        let cache = svc.cluster.association_cache();
        cache.insert_admin_level("carol", "Admin");
        cache.insert_default_account("bob", "chem");
        let err = svc
            .cluster_kubeconfig(Request::new(ClusterKubeconfigRequest {
                caller: "carol".into(),
                user: "bob".into(),
                ..Default::default()
            }))
            .await
            .expect_err("no control-plane agent is running in this test");
        assert_eq!(err.code(), Code::Unavailable);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cluster_kubeconfig_admin_flag_denied_when_not_explicitly_enabled() {
        // Default posture: serving the cluster-admin credential over RPC is off, so even a caller
        // the association cache calls Admin is refused. `caller` is unauthenticated, so the opt-in —
        // not the admin check — is what protects this credential.
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        svc.cluster
            .association_cache()
            .insert_admin_level("carol", "Admin");
        let err = svc
            .cluster_kubeconfig(Request::new(ClusterKubeconfigRequest {
                caller: "carol".into(),
                admin: true,
                ..Default::default()
            }))
            .await
            .expect_err("admin kubeconfig is disabled by default");
        assert_eq!(err.code(), Code::PermissionDenied);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cluster_kubeconfig_admin_flag_allowed_for_admin_level_caller_when_enabled() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut config = step_test_config();
        config.cluster.allow_admin_kubeconfig = true;
        let svc = test_service_with(&dir, config).await;
        svc.cluster
            .association_cache()
            .insert_admin_level("carol", "Admin");
        let err = svc
            .cluster_kubeconfig(Request::new(ClusterKubeconfigRequest {
                caller: "carol".into(),
                admin: true,
                ..Default::default()
            }))
            .await
            .expect_err("no control-plane agent is running in this test");
        // Unavailable (not PermissionDenied) proves it passed both the opt-in and the admin check.
        assert_eq!(err.code(), Code::Unavailable);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cluster_kubeconfig_admin_flag_denied_for_non_admin_even_when_enabled() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut config = step_test_config();
        config.cluster.allow_admin_kubeconfig = true;
        let svc = test_service_with(&dir, config).await;
        let err = svc
            .cluster_kubeconfig(Request::new(ClusterKubeconfigRequest {
                caller: "mallory".into(),
                admin: true,
                ..Default::default()
            }))
            .await
            .expect_err("non-admin must not receive the cluster-admin kubeconfig");
        assert_eq!(err.code(), Code::PermissionDenied);
    }

    fn resolve_job_cluster(
        cm: &ClusterManager,
        job_id: u32,
        name: &str,
    ) -> Result<spur_core::k0s::K8sJobCluster, Status> {
        job_cluster_record(cm, &find_cluster_job(cm, job_id, name)?)
    }

    fn submit_cluster_job(svc: &ControllerService, job_id: u32, user: &str, name: &str) {
        use crate::raft::StateMachineApply;
        svc.cluster
            .apply_operation(&spur_core::wal::WalOperation::JobSubmit {
                job_id,
                spec: Box::new(spur_core::job::JobSpec {
                    name: name.into(),
                    user: user.into(),
                    num_nodes: 1,
                    num_tasks: 1,
                    cpus_per_task: 1,
                    work_dir: "/tmp".into(),
                    k8s: Some(K8sJobSpec {
                        name: name.into(),
                        distro: K8sDistro::K0s,
                        control_plane: 1,
                        submit_grant_unverifiable: false,
                    }),
                    ..Default::default()
                }),
            });
    }

    fn submit_plain_job(svc: &ControllerService, job_id: u32, user: &str) {
        use crate::raft::StateMachineApply;
        svc.cluster
            .apply_operation(&spur_core::wal::WalOperation::JobSubmit {
                job_id,
                spec: Box::new(spur_core::job::JobSpec {
                    name: "plain".into(),
                    user: user.into(),
                    num_nodes: 1,
                    num_tasks: 1,
                    cpus_per_task: 1,
                    work_dir: "/tmp".into(),
                    ..Default::default()
                }),
            });
    }

    fn create_cluster_record(svc: &ControllerService, job_id: u32, name: &str, cp: &[&str]) {
        use crate::raft::StateMachineApply;
        use spur_core::k0s::K0sPhase;
        if svc
            .cluster
            .get_job(job_id)
            .is_some_and(|j| j.state != spur_core::job::JobState::Running)
        {
            crate::cluster::tests::start_unplaced(&svc.cluster, job_id);
        }
        for phase in [K0sPhase::Provisioning, K0sPhase::Ready] {
            svc.cluster
                .apply_operation(&spur_core::wal::WalOperation::K8sJobClusterSet {
                    job_id,
                    name: name.into(),
                    phase,
                    control_plane_nodes: cp.iter().map(|n| n.to_string()).collect(),
                    member_nodes: cp.iter().map(|n| n.to_string()).collect(),
                    reset_requested: false,
                    script_released: false,
                });
        }
    }

    fn as_caller<T>(mut request: Request<T>, user: &str, is_admin: bool) -> Request<T> {
        request.extensions_mut().insert(viewer(user, is_admin));
        request
    }

    fn job_kubeconfig_request(job_id: u32, cluster_name: &str) -> ClusterKubeconfigRequest {
        ClusterKubeconfigRequest {
            job_id,
            cluster_name: cluster_name.into(),
            ..Default::default()
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn resolve_job_cluster_by_job_id() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        submit_cluster_job(&svc, 5, "alice", "dev");
        create_cluster_record(&svc, 5, "dev", &["cp"]);
        let record = resolve_job_cluster(&svc.cluster, 5, "").unwrap();
        assert_eq!((record.job_id, record.name.as_str()), (5, "dev"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn resolve_job_cluster_by_name() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        submit_cluster_job(&svc, 5, "alice", "dev");
        create_cluster_record(&svc, 5, "dev", &["cp"]);
        let record = resolve_job_cluster(&svc.cluster, 0, "dev").unwrap();
        assert_eq!(record.job_id, 5);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn resolve_job_cluster_prefers_the_job_id() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        submit_cluster_job(&svc, 5, "alice", "dev");
        submit_cluster_job(&svc, 6, "alice", "prod");
        create_cluster_record(&svc, 5, "dev", &["cp"]);
        create_cluster_record(&svc, 6, "prod", &["cp"]);
        let record = resolve_job_cluster(&svc.cluster, 6, "dev").unwrap();
        assert_eq!(record.job_id, 6);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn resolve_job_cluster_unknown_name_is_not_found() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        submit_cluster_job(&svc, 5, "alice", "dev");
        let err = resolve_job_cluster(&svc.cluster, 0, "nope").unwrap_err();
        assert_eq!(err.code(), Code::NotFound);
        let err = resolve_job_cluster(&svc.cluster, 99, "").unwrap_err();
        assert_eq!(err.code(), Code::NotFound);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn resolve_job_cluster_for_an_ordinary_job_is_not_found() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        submit_plain_job(&svc, 4, "alice");
        let err = resolve_job_cluster(&svc.cluster, 4, "").unwrap_err();
        assert_eq!(err.code(), Code::NotFound);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn resolve_job_cluster_before_the_cluster_exists_is_failed_precondition() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        submit_cluster_job(&svc, 5, "alice", "dev");
        let err = resolve_job_cluster(&svc.cluster, 5, "").unwrap_err();
        assert_eq!(err.code(), Code::FailedPrecondition);
        assert!(err.message().contains("not up"), "got: {}", err.message());
    }

    async fn kubeconfig_service_with_job(owner: &str) -> (tempfile::TempDir, ControllerService) {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        submit_cluster_job(&svc, 5, owner, "dev");
        create_cluster_record(&svc, 5, "dev", &["cp"]);
        (dir, svc)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn kubeconfig_for_job_cluster_allowed_for_owner() {
        let (_dir, svc) = kubeconfig_service_with_job("alice").await;
        let request = as_caller(Request::new(job_kubeconfig_request(5, "")), "alice", false);
        let err = svc
            .cluster_kubeconfig(request)
            .await
            .expect_err("no control-plane agent is running in this test");
        assert_eq!(err.code(), Code::Unavailable);
        assert!(
            err.message().contains("coming up"),
            "got: {}",
            err.message()
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn kubeconfig_for_job_cluster_allowed_for_admin() {
        let (_dir, svc) = kubeconfig_service_with_job("alice").await;
        let request = as_caller(Request::new(job_kubeconfig_request(0, "dev")), "root", true);
        let err = svc.cluster_kubeconfig(request).await.unwrap_err();
        assert_eq!(err.code(), Code::Unavailable);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn kubeconfig_for_job_cluster_denied_for_other_user() {
        let (_dir, svc) = kubeconfig_service_with_job("alice").await;
        let request = as_caller(
            Request::new(job_kubeconfig_request(5, "")),
            "mallory",
            false,
        );
        let err = svc.cluster_kubeconfig(request).await.unwrap_err();
        assert_eq!(err.code(), Code::PermissionDenied);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn kubeconfig_for_job_cluster_denied_for_an_operator_who_is_not_the_owner() {
        let (_dir, svc) = kubeconfig_service_with_job("alice").await;
        svc.cluster
            .association_cache()
            .insert_admin_level("olga", "Operator");
        let request = as_caller(Request::new(job_kubeconfig_request(5, "")), "olga", false);
        let err = svc.cluster_kubeconfig(request).await.unwrap_err();
        assert_eq!(err.code(), Code::PermissionDenied);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn kubeconfig_for_job_cluster_not_found_for_unknown_name() {
        let (_dir, svc) = kubeconfig_service_with_job("alice").await;
        let request = as_caller(
            Request::new(job_kubeconfig_request(0, "nope")),
            "alice",
            false,
        );
        let err = svc.cluster_kubeconfig(request).await.unwrap_err();
        assert_eq!(err.code(), Code::NotFound);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn kubeconfig_for_job_cluster_rejects_a_scoped_request() {
        let (_dir, svc) = kubeconfig_service_with_job("alice").await;
        let mut req = job_kubeconfig_request(5, "");
        req.user = "alice".into();
        let err = svc
            .cluster_kubeconfig(as_caller(Request::new(req), "alice", false))
            .await
            .unwrap_err();
        assert_eq!(err.code(), Code::InvalidArgument);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn kubeconfig_for_job_cluster_denied_by_name_for_other_user() {
        let (_dir, svc) = kubeconfig_service_with_job("alice").await;
        let request = as_caller(
            Request::new(job_kubeconfig_request(0, "dev")),
            "mallory",
            false,
        );
        let err = svc.cluster_kubeconfig(request).await.unwrap_err();
        assert_eq!(err.code(), Code::PermissionDenied);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn kubeconfig_for_a_job_cluster_without_a_record_is_denied_before_it_is_reported_missing()
    {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        submit_cluster_job(&svc, 5, "alice", "dev");
        let ask = |user: &'static str| {
            let svc = &svc;
            async move {
                svc.cluster_kubeconfig(as_caller(
                    Request::new(job_kubeconfig_request(5, "")),
                    user,
                    false,
                ))
                .await
                .unwrap_err()
            }
        };
        assert_eq!(ask("mallory").await.code(), Code::PermissionDenied);
        assert_eq!(ask("alice").await.code(), Code::FailedPrecondition);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn kubeconfig_for_a_hidden_job_cluster_is_not_found() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service_with(&dir, test_slurm_config_private(&["jobs"])).await;
        submit_cluster_job(&svc, 5, "alice", "dev");
        create_cluster_record(&svc, 5, "dev", &["cp"]);
        svc.cluster
            .association_cache()
            .insert_admin_level("olga", "Operator");
        let ask = |req: ClusterKubeconfigRequest, user: &'static str| {
            let svc = &svc;
            async move {
                svc.cluster_kubeconfig(as_caller(Request::new(req), user, false))
                    .await
                    .unwrap_err()
            }
        };

        let hidden_by_id = ask(job_kubeconfig_request(5, ""), "mallory").await;
        let missing_by_id = ask(job_kubeconfig_request(99, ""), "mallory").await;
        assert_eq!(hidden_by_id.code(), Code::NotFound);
        assert_eq!(
            hidden_by_id.message(),
            missing_by_id.message().replace("99", "5")
        );

        let hidden_by_name = ask(job_kubeconfig_request(0, "dev"), "mallory").await;
        let missing_by_name = ask(job_kubeconfig_request(0, "nope"), "mallory").await;
        assert_eq!(hidden_by_name.code(), Code::NotFound);
        assert_eq!(
            hidden_by_name.message(),
            missing_by_name.message().replace("nope", "dev")
        );

        // An Operator sees the job, so the refusal is the authorization one.
        let operator = ask(job_kubeconfig_request(5, ""), "olga").await;
        assert_eq!(operator.code(), Code::PermissionDenied);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_administrator_can_fetch_a_job_kubeconfig_when_jobs_are_private() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service_with(&dir, test_slurm_config_private(&["jobs"])).await;
        submit_cluster_job(&svc, 5, "alice", "dev");
        create_cluster_record(&svc, 5, "dev", &["cp"]);
        let request = as_caller(Request::new(job_kubeconfig_request(5, "")), "olga", true);
        let err = svc
            .cluster_kubeconfig(request)
            .await
            .expect_err("no control-plane agent is running in this test");
        assert_eq!(err.code(), Code::Unavailable);
        assert!(
            err.message().contains("coming up"),
            "got: {}",
            err.message()
        );
    }

    #[test]
    fn an_unknown_distribution_is_refused_in_the_clis_words() {
        let spec = |distro: &str| spur_proto::proto::K8sClusterSpec {
            name: "dev".into(),
            distro: distro.into(),
            ..Default::default()
        };
        assert!(k8s_spec_from_proto(spec("")).is_ok());
        assert!(k8s_spec_from_proto(spec("k0s")).is_ok());
        let err = k8s_spec_from_proto(spec("k3s")).unwrap_err();
        assert_eq!(err.code(), Code::InvalidArgument);
        assert_eq!(
            err.message(),
            "unsupported Kubernetes distribution \"k3s\"; the only accepted value is k0s"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_hidden_job_cluster_without_a_record_is_not_found() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service_with(&dir, test_slurm_config_private(&["jobs"])).await;
        submit_cluster_job(&svc, 5, "alice", "dev");
        let ask = |job_id: u32, user: &'static str| {
            let svc = &svc;
            async move {
                svc.cluster_kubeconfig(as_caller(
                    Request::new(job_kubeconfig_request(job_id, "")),
                    user,
                    false,
                ))
                .await
                .unwrap_err()
            }
        };

        let hidden = ask(5, "mallory").await;
        let missing = ask(99, "mallory").await;
        assert_eq!(hidden.code(), Code::NotFound);
        assert_eq!(hidden.message(), missing.message().replace("99", "5"));
        assert_eq!(ask(5, "alice").await.code(), Code::FailedPrecondition);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_forged_caller_field_does_not_grant_the_job_kubeconfig() {
        let (_dir, svc) = kubeconfig_service_with_job("alice").await;
        for (job_id, name) in [(5, ""), (0, "dev")] {
            let mut req = job_kubeconfig_request(job_id, name);
            req.caller = "alice".into();
            let err = svc
                .cluster_kubeconfig(as_caller(Request::new(req), "mallory", false))
                .await
                .unwrap_err();
            assert_eq!(err.code(), Code::PermissionDenied, "{job_id}/{name}");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn kubeconfig_for_a_cluster_being_torn_down_is_failed_precondition() {
        use crate::raft::StateMachineApply;
        let (_dir, svc) = kubeconfig_service_with_job("alice").await;
        svc.cluster
            .apply_operation(&spur_core::wal::WalOperation::K8sJobClusterSet {
                job_id: 5,
                name: "dev".into(),
                phase: spur_core::k0s::K0sPhase::Down,
                control_plane_nodes: Vec::new(),
                member_nodes: Vec::new(),
                reset_requested: false,
                script_released: false,
            });
        let err = svc
            .cluster_kubeconfig(as_caller(
                Request::new(job_kubeconfig_request(5, "")),
                "alice",
                false,
            ))
            .await
            .unwrap_err();
        assert_eq!(err.code(), Code::FailedPrecondition);
        assert!(
            err.message().contains("torn down"),
            "got: {}",
            err.message()
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_job_cluster_kubeconfig_fetch_audits_the_resolved_job_and_owner() {
        use std::sync::Arc;
        let (_dir, svc) = kubeconfig_service_with_job("alice").await;
        let slot = Arc::new(crate::audit::AuditSlot::default());
        let mut request = as_caller(
            Request::new(job_kubeconfig_request(0, "dev")),
            "alice",
            false,
        );
        request.extensions_mut().insert(slot.clone());
        let _ = svc.cluster_kubeconfig(request).await;
        let annotation = crate::audit::take_for_test(&slot).expect("annotated");
        assert_eq!(annotation.target, "alice");
        assert_eq!(annotation.details["job_id"], 5);
        assert_eq!(annotation.details["cluster_name"], "dev");
        assert!(!annotation.details.to_string().contains("apiVersion"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn kubeconfig_for_job_cluster_without_identity_needs_the_admin_kubeconfig_opt_in() {
        let (_dir, svc) = kubeconfig_service_with_job("alice").await;
        let mut req = job_kubeconfig_request(5, "");
        req.caller = "alice".into();
        let err = svc
            .cluster_kubeconfig(Request::new(req.clone()))
            .await
            .unwrap_err();
        assert_eq!(err.code(), Code::PermissionDenied);

        let dir = tempfile::TempDir::new().unwrap();
        let mut config = step_test_config();
        config.cluster.allow_admin_kubeconfig = true;
        let svc = test_service_with(&dir, config).await;
        submit_cluster_job(&svc, 5, "alice", "dev");
        create_cluster_record(&svc, 5, "dev", &["cp"]);
        let err = svc
            .cluster_kubeconfig(Request::new(req.clone()))
            .await
            .unwrap_err();
        assert_eq!(err.code(), Code::Unavailable);
        req.caller = "mallory".into();
        let err = svc.cluster_kubeconfig(Request::new(req)).await.unwrap_err();
        assert_eq!(err.code(), Code::PermissionDenied);
    }

    #[test]
    fn job_kubeconfig_authorization_takes_plain_inputs() {
        let denied = |owner, caller, is_admin, verified, unverified_allowed| {
            authorize_job_kubeconfig(&JobKubeconfigAsk {
                owner,
                caller,
                is_admin,
                verified,
                unverified_allowed,
            })
            .is_err()
        };
        assert!(!denied("alice", "alice", false, true, false));
        assert!(!denied("alice", "root", true, true, false));
        assert!(denied("alice", "bob", false, true, false));
        assert!(denied("", "", false, true, false));
        assert!(denied("alice", "alice", false, false, false));
        assert!(!denied("alice", "alice", false, false, true));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn legacy_kubeconfig_request_unchanged() {
        // A bare request keeps the scoped path: an ordinary caller clears authz and then fails on
        // the absent control-plane agent, even when a job cluster exists.
        let (_dir, svc) = kubeconfig_service_with_job("alice").await;
        svc.cluster
            .association_cache()
            .insert_default_account("alice", "physics");
        let err = svc
            .cluster_kubeconfig(Request::new(ClusterKubeconfigRequest {
                caller: "alice".into(),
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), Code::Unavailable);
        assert!(
            !err.message().contains("coming up"),
            "got: {}",
            err.message()
        );
    }

    async fn status_service() -> (tempfile::TempDir, ControllerService) {
        use spur_core::k0s::K0sRole;
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        for node in ["job-cp", "job-w", "legacy-cp"] {
            register_plain_node(&svc, node, 1).await;
        }
        submit_cluster_job(&svc, 5, "alice", "dev");
        create_cluster_record(&svc, 5, "dev", &["job-cp"]);
        let assign = |node, role, job| {
            svc.cluster
                .assign_node_k0s(node, role, "10.44.0.1", "10.42.1.0/24", job)
                .unwrap()
        };
        assign("job-cp", K0sRole::Controller, Some(5));
        assign("job-w", K0sRole::Worker, Some(5));
        assign("legacy-cp", K0sRole::Controller, None);
        (dir, svc)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn status_for_job_cluster_lists_only_its_nodes() {
        let (_dir, svc) = status_service().await;
        let by_id = svc
            .cluster_status(Request::new(ClusterStatusRequest {
                job_id: 5,
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner();
        let mut nodes: Vec<&str> = by_id.nodes.iter().map(|n| n.node.as_str()).collect();
        nodes.sort_unstable();
        assert_eq!(nodes, vec!["job-cp", "job-w"]);
        assert_eq!(by_id.phase, "ready");
        assert_eq!(by_id.control_plane_nodes, vec!["job-cp"]);
        assert_eq!(by_id.control_plane_node, "job-cp");

        let by_name = svc
            .cluster_status(Request::new(ClusterStatusRequest {
                cluster_name: "dev".into(),
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(by_name.nodes.len(), 2);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn status_for_job_cluster_is_hidden_from_a_user_who_cannot_see_the_job() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service_with(&dir, test_slurm_config_private(&["jobs"])).await;
        submit_cluster_job(&svc, 5, "alice", "dev");
        create_cluster_record(&svc, 5, "dev", &["cp"]);
        let ask = |user: &'static str| {
            let svc = &svc;
            async move {
                svc.cluster_status(as_caller(
                    Request::new(ClusterStatusRequest {
                        job_id: 5,
                        ..Default::default()
                    }),
                    user,
                    false,
                ))
                .await
            }
        };
        assert_eq!(ask("mallory").await.unwrap_err().code(), Code::NotFound);
        assert_eq!(ask("alice").await.unwrap().into_inner().phase, "ready");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn legacy_status_request_unchanged() {
        let (_dir, svc) = status_service().await;
        let resp = svc
            .cluster_status(Request::new(ClusterStatusRequest::default()))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.phase, "down");
        let nodes: Vec<&str> = resp.nodes.iter().map(|n| n.node.as_str()).collect();
        assert_eq!(nodes, vec!["legacy-cp"]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn job_info_carries_cluster_phase_and_endpoint() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        svc.cluster
            .register_node(
                "cp".into(),
                "cp".into(),
                spur_core::resource::ResourceSet::default(),
                "10.9.8.7".into(),
                6818,
                String::new(),
                String::new(),
                spur_core::node::NodeSource::NativeHost,
                std::collections::HashMap::new(),
                Vec::new(),
                true,
            )
            .unwrap();
        submit_cluster_job(&svc, 5, "alice", "dev");
        create_cluster_record(&svc, 5, "dev", &["cp", "cp2"]);
        let job = svc.cluster.get_job(5).unwrap();
        let info = svc
            .scoped_job_info(&job, None)
            .and_then(|i| i.k8s)
            .expect("k8s info");
        assert_eq!(info.name, "dev");
        assert_eq!(info.phase, "ready");
        assert_eq!(info.control_plane_nodes, vec!["cp", "cp2"]);
        assert_eq!(info.api_endpoint, "https://10.9.8.7:6443");

        let listed = svc
            .get_jobs(Request::new(GetJobsRequest::default()))
            .await
            .unwrap()
            .into_inner()
            .jobs;
        let k8s = listed[0].k8s.clone().expect("k8s info");
        assert_eq!(k8s.phase, "ready");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn job_info_for_a_cluster_job_without_a_record_has_empty_phase() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        submit_cluster_job(&svc, 5, "alice", "dev");
        let job = svc.cluster.get_job(5).unwrap();
        let info = svc
            .scoped_job_info(&job, None)
            .and_then(|i| i.k8s)
            .expect("k8s info");
        assert_eq!(info.name, "dev");
        assert!(info.phase.is_empty() && info.api_endpoint.is_empty());
        assert!(info.control_plane_nodes.is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cluster_up_denied_for_named_caller_when_accounting_off() {
        // Cold cache = accounting disabled: a named caller is not admin, so up fails closed.
        let dir = tempfile::TempDir::new().unwrap();
        let svc = k0s_test_service(&dir).await;
        let err = svc
            .cluster_up(Request::new(ClusterUpRequest {
                caller: "alice".into(),
                ..Default::default()
            }))
            .await
            .expect_err("a named caller must be denied when accounting is off");
        assert_eq!(err.code(), Code::PermissionDenied);
    }

    #[test]
    fn select_step_node_empty_request_uses_first_allocated() {
        let allocated = vec!["node001".to_string(), "node002".to_string()];
        assert_eq!(select_step_node(&allocated, &[], ""), Ok("node001"));
    }

    #[test]
    fn select_step_node_named_request_targets_that_node() {
        let allocated = vec!["node001".to_string(), "node002".to_string()];
        assert_eq!(select_step_node(&allocated, &[], "node002"), Ok("node002"));
    }

    #[test]
    fn select_step_node_rejects_node_outside_allocation() {
        let allocated = vec!["node001".to_string(), "node002".to_string()];
        let err = select_step_node(&allocated, &[], "node999").unwrap_err();
        assert!(err.contains("node999"));
        assert!(err.contains("not allocated"));
    }

    #[test]
    fn select_step_node_empty_request_no_nodes_errors() {
        let allocated: Vec<String> = Vec::new();
        assert!(select_step_node(&allocated, &[], "").is_err());
    }

    #[test]
    fn select_step_node_rejects_comma_joined_request() {
        let allocated = vec!["node001".to_string(), "node002".to_string()];
        assert!(select_step_node(&allocated, &[], "node001,node002").is_err());
    }

    #[test]
    fn resolve_step_nodes_uses_requested_count_prefix() {
        let allocated = vec![
            "node001".to_string(),
            "node002".to_string(),
            "node003".to_string(),
        ];
        assert_eq!(
            resolve_step_nodes(&allocated, &[], 2, "", "").unwrap(),
            vec!["node001".to_string(), "node002".to_string()]
        );
    }

    #[test]
    fn resolve_step_nodes_honors_exact_nodelist() {
        let allocated = vec![
            "node001".to_string(),
            "node002".to_string(),
            "node003".to_string(),
        ];
        assert_eq!(
            resolve_step_nodes(&allocated, &[], 0, "node[003,001]", "").unwrap(),
            vec!["node003".to_string(), "node001".to_string()]
        );
    }

    #[test]
    fn resolve_step_nodes_rejects_unallocated_and_oversized_requests() {
        let allocated = vec!["node001".to_string(), "node002".to_string()];
        assert!(resolve_step_nodes(&allocated, &[], 3, "", "")
            .unwrap_err()
            .contains("only 2 allocated"));
        assert!(resolve_step_nodes(&allocated, &[], 0, "node003", "")
            .unwrap_err()
            .contains("not allocated"));
    }

    #[test]
    fn steps_are_placed_only_on_nodes_the_job_still_holds() {
        let mut job = spur_core::job::Job::new(1, spur_core::job::JobSpec::default());
        job.allocated_nodes = vec!["node001".into(), "node002".into(), "node003".into()];
        job.node_completions.insert(
            "node001".into(),
            spur_core::job::NodeCompletion { code: 0, signal: 0 },
        );
        let held = job.held_nodes();
        let finished = job.finished_nodes();

        assert_eq!(
            resolve_step_nodes(&held, &finished, 0, "", "").unwrap(),
            vec!["node002".to_string(), "node003".to_string()],
            "the default step skips the node that reported"
        );
        assert_eq!(
            resolve_step_nodes(&held, &finished, 0, "node001", "").unwrap_err(),
            "node node001 already finished its part of this job"
        );
        assert_eq!(
            resolve_step_nodes(&held, &finished, 0, "", "node001").unwrap_err(),
            "node node001 already finished its part of this job"
        );
        assert!(resolve_step_nodes(&held, &finished, 0, "node009", "")
            .unwrap_err()
            .contains("not allocated"));
    }

    #[test]
    fn resolve_step_nodes_rejects_conflicting_count_and_nodelist() {
        let allocated = vec!["node001".to_string(), "node002".to_string()];
        assert!(resolve_step_nodes(&allocated, &[], 1, "node[001-002]", "")
            .unwrap_err()
            .contains("nodelist names 2"));
    }

    #[test]
    fn validate_step_nodes_for_run_requires_running_on_allocated_nodes() {
        use spur_core::step::StepState;
        let allocated = vec!["n1".to_string(), "n2".to_string()];
        validate_step_nodes_for_run(1, 0, StepState::Running, &["n1".into()], &allocated, &[])
            .expect("running step on an allocated node is valid");
        assert!(validate_step_nodes_for_run(
            1,
            0,
            StepState::Completed,
            &["n1".into()],
            &allocated,
            &[]
        )
        .unwrap_err()
        .contains("COMPLETED"));
        assert!(validate_step_nodes_for_run(
            1,
            0,
            StepState::Pending,
            &["n1".into()],
            &allocated,
            &[]
        )
        .unwrap_err()
        .contains("PENDING"));
        assert!(validate_step_nodes_for_run(
            1,
            0,
            StepState::Running,
            &["gone".into()],
            &allocated,
            &[]
        )
        .unwrap_err()
        .contains("not in the job's current allocation"));
        assert_eq!(
            validate_step_nodes_for_run(
                1,
                0,
                StepState::Running,
                &["n3".into()],
                &allocated,
                &["n3".into()]
            )
            .unwrap_err(),
            "node n3 already finished its part of this job"
        );
        assert!(
            validate_step_nodes_for_run(1, 0, StepState::Running, &[], &allocated, &[])
                .unwrap_err()
                .contains("has no nodes")
        );
    }

    #[test]
    fn map_step_plan_to_nodes_indexes_step_subset_not_full_allocation() {
        use spur_core::step::TaskDistribution;
        use spur_core::task_launch::build_step_task_plan;

        let allocated = vec!["n1".to_string(), "n2".to_string(), "n3".to_string()];
        let step_nodes = vec!["n2".to_string()];
        let plan = build_step_task_plan(4, step_nodes.len() as u32, TaskDistribution::Block);
        let names: Vec<String> = map_step_plan_to_nodes(&step_nodes, &plan, 7, 1)
            .expect("subset must map")
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        assert_eq!(names, vec!["n2".to_string()]);
        assert_ne!(
            names, allocated,
            "fan-out must not walk the full job allocation"
        );
    }

    #[test]
    fn proto_to_job_spec_sanitizes_the_submit_line_it_stores() {
        let spec = |submit_line: &str| spur_proto::proto::JobSpec {
            name: "j".into(),
            submit_line: submit_line.into(),
            ..Default::default()
        };

        let stored = |line: &str| {
            proto_to_job_spec(spec(line))
                .expect("valid spec")
                .submit_line
        };

        assert_eq!(stored(""), None);
        assert_eq!(stored("sbatch job.sh"), Some("sbatch job.sh".to_string()));
        // The escape must be neutralized on the way in, not just by the printer.
        assert_eq!(
            stored("sbatch \u{1b}[2Kjob.sh"),
            Some("sbatch  [2Kjob.sh".to_string())
        );
    }

    #[test]
    fn node_to_proto_shows_the_reserved_cores_per_gpu() {
        use spur_core::core_layout::{CoreLayout, GpuReservedCpus};
        use spur_core::cpu_topology::{CpuRecord, CpuTopology};
        let records: Vec<CpuRecord> = (0..4)
            .flat_map(|core| {
                [core, core + 4].map(|cpu| CpuRecord {
                    cpu,
                    socket: 0,
                    core_id: core,
                    numa_node: Some(0),
                })
            })
            .collect();
        let mut node = spur_core::node::Node::new("n1".into(), Default::default());
        node.detected_resources.topology = Some(CpuTopology::from_cpus(&records));
        node.core_layout = Some(CoreLayout {
            spec_cpus: vec![],
            mem_spec_mb: 0,
            gpu_reserved: vec![
                GpuReservedCpus {
                    stable_id: 1,
                    cpus: vec![0, 4],
                },
                GpuReservedCpus {
                    stable_id: 2,
                    cpus: vec![1, 5],
                },
            ],
            general_cpus: vec![2, 3, 6, 7],
            daemons_off_spec: false,
            trimmed_cpus: vec![],
        });
        let info = node_to_proto(&node);
        assert_eq!(info.restricted_cores_per_gpu, 1, "one core, two threads");
        assert_eq!(info.reserved_cpus, "0-1,4-5");

        node.core_layout = None;
        let info = node_to_proto(&node);
        assert_eq!(info.restricted_cores_per_gpu, 0);
        assert_eq!(info.reserved_cpus, "");
    }

    #[test]
    fn node_to_proto_carries_cpu_shape_gpu_cpus_and_capabilities() {
        use spur_core::core_layout::{CoreLayout, GpuReservedCpus};
        use spur_core::cpu_topology::{CpuRecord, CpuTopology};
        use spur_core::device::Device;
        let records: Vec<CpuRecord> = (0..4)
            .flat_map(|core| {
                [core, core + 4].map(|cpu| CpuRecord {
                    cpu,
                    socket: 0,
                    core_id: core,
                    numa_node: Some(0),
                })
            })
            .collect();
        let gpu = |stable_id: u64, numa_node: Option<u32>| Device {
            numa_node,
            ..Device::gpu(stable_id, "mi300x", stable_id as u32)
        };
        let mut node = spur_core::node::Node::new(
            "n1".into(),
            spur_core::resource::ResourceSet {
                devices: vec![gpu(1, Some(0)), gpu(2, None)],
                ..Default::default()
            },
        );
        node.detected_resources.topology = Some(CpuTopology::from_cpus(&records));
        node.core_layout = Some(CoreLayout {
            spec_cpus: vec![],
            mem_spec_mb: 0,
            gpu_reserved: vec![
                GpuReservedCpus {
                    stable_id: 1,
                    cpus: vec![0, 4],
                },
                GpuReservedCpus {
                    stable_id: 2,
                    cpus: vec![1, 5],
                },
            ],
            general_cpus: vec![2, 3, 6, 7],
            daemons_off_spec: false,
            trimmed_cpus: vec![],
        });
        node.capabilities = vec!["signal-job".into(), "step-resources".into()];

        let info = node_to_proto(&node);
        assert_eq!(
            info.socket_core_thread,
            Some(SocketCoreThread {
                sockets: 1,
                cores_per_socket: 4,
                threads_per_core: 2
            })
        );
        assert_eq!(
            info.gpu_cpus,
            vec![
                GpuCpus {
                    stable_id: 1,
                    reserved_cpus: "0,4".into(),
                    affinity_cpus: "0-7".into()
                },
                GpuCpus {
                    stable_id: 2,
                    reserved_cpus: "1,5".into(),
                    affinity_cpus: String::new()
                },
            ]
        );
        assert_eq!(info.capabilities, node.capabilities);

        node.detected_resources.topology = None;
        node.core_layout = None;
        node.capabilities.clear();
        let info = node_to_proto(&node);
        assert_eq!(
            info.socket_core_thread, None,
            "unknown stays unset, not zero"
        );
        assert!(info.gpu_cpus.is_empty());
        assert!(info.capabilities.is_empty());
    }

    #[test]
    fn def_cpu_per_gpu_round_trips_through_partition_requests() {
        let create = CreatePartitionRequest {
            def_cpu_per_gpu: Some(8),
            ..Default::default()
        };
        let limits = create_request_limits(&create).expect("valid");
        assert_eq!(limits.def_cpu_per_gpu, Some(8));
        let zero = CreatePartitionRequest {
            def_cpu_per_gpu: Some(0),
            ..Default::default()
        };
        assert_eq!(
            create_request_limits(&zero).expect("valid").def_cpu_per_gpu,
            None
        );

        let update = |def| UpdatePartitionRequest {
            def_cpu_per_gpu: def,
            ..Default::default()
        };
        assert_eq!(
            update_request_limits(&update(None)).def_cpu_per_gpu,
            None,
            "no change"
        );
        assert_eq!(
            update_request_limits(&update(Some(0))).def_cpu_per_gpu,
            Some(None),
            "clear"
        );
        assert_eq!(
            update_request_limits(&update(Some(16))).def_cpu_per_gpu,
            Some(Some(16))
        );

        let part = spur_core::partition::Partition {
            name: "gpu".into(),
            def_cpu_per_gpu: Some(8),
            ..Default::default()
        };
        assert_eq!(partition_to_proto(&part).def_cpu_per_gpu, Some(8));
    }

    #[test]
    fn proto_to_job_spec_reads_a_zero_cpus_per_task_as_not_given() {
        let spec = |cpus_per_task| spur_proto::proto::JobSpec {
            name: "j".into(),
            cpus_per_task,
            ..Default::default()
        };
        let unset = proto_to_job_spec(spec(0)).expect("valid");
        assert_eq!(unset.cpus_per_task, 1);
        assert!(unset.cpus_per_task_unset);
        let explicit = proto_to_job_spec(spec(1)).expect("valid");
        assert_eq!(explicit.cpus_per_task, 1);
        assert!(
            !explicit.cpus_per_task_unset,
            "an old client's 1 is explicit"
        );
    }

    #[test]
    fn proto_to_job_spec_maps_the_per_gpu_options() {
        let spec = |cpus_per_gpu, memory_per_gpu_mb| spur_proto::proto::JobSpec {
            name: "j".into(),
            cpus_per_gpu,
            memory_per_gpu_mb,
            ..Default::default()
        };
        let set = proto_to_job_spec(spec(Some(8), 32_000)).expect("valid");
        assert_eq!(set.cpus_per_gpu, Some(8));
        assert_eq!(set.memory_per_gpu_mb, Some(32_000));
        let unset = proto_to_job_spec(spec(None, 0)).expect("valid");
        assert_eq!(unset.cpus_per_gpu, None);
        assert_eq!(unset.memory_per_gpu_mb, None);
    }

    #[test]
    fn proto_to_job_spec_carries_the_keepalive_opt_in() {
        let spec = |client_keepalive| spur_proto::proto::JobSpec {
            name: "j".into(),
            client_keepalive,
            ..Default::default()
        };
        assert!(
            proto_to_job_spec(spec(true))
                .expect("valid")
                .client_keepalive
        );
        // An old client never sets the field, which must decode as exempt.
        assert!(
            !proto_to_job_spec(spec(false))
                .expect("valid")
                .client_keepalive
        );
    }

    #[test]
    fn sanitize_submit_line_neutralizes_terminal_control_characters() {
        // A client-asserted field printed straight to an operator's terminal.
        assert_eq!(
            sanitize_submit_line("sbatch \u{1b}[2Kjob.sh"),
            Some("sbatch  [2Kjob.sh".to_string())
        );
        // Bidi override renders deceptively but is not char::is_control.
        assert_eq!(
            sanitize_submit_line("sbatch \u{202e}job.sh"),
            Some("sbatch  job.sh".to_string())
        );
        assert_eq!(sanitize_submit_line("\u{1b}\u{7}"), None);
    }

    #[test]
    fn sanitize_submit_line_replaces_controls_rather_than_joining_tokens() {
        // Deleting the newline would render `a b` as the single token `ab`.
        assert_eq!(
            sanitize_submit_line("sbatch --wrap 'a\nb'"),
            Some("sbatch --wrap 'a b'".to_string())
        );
    }

    #[test]
    fn sanitize_submit_line_bounds_bytes_not_chars() {
        let ascii = "x".repeat(MAX_SUBMIT_LINE_BYTES * 2);
        let out = sanitize_submit_line(&ascii).unwrap();
        assert!(out.len() <= MAX_SUBMIT_LINE_BYTES + '\u{2026}'.len_utf8());
        assert!(out.ends_with('\u{2026}'), "truncation must be visible");

        // Multibyte input is where a char-based bound silently stores ~4x the
        // budget into every Raft entry.
        let wide = "\u{4e16}".repeat(MAX_SUBMIT_LINE_BYTES);
        let out = sanitize_submit_line(&wide).unwrap();
        assert!(
            out.len() <= MAX_SUBMIT_LINE_BYTES + '\u{2026}'.len_utf8(),
            "bounded in bytes, got {}",
            out.len()
        );
    }

    #[test]
    fn annotate_jobs_fills_only_pending_jobs_from_the_planned_map() {
        use std::collections::HashMap;

        let start = chrono::Utc::now() + chrono::Duration::minutes(5);
        let by_job = HashMap::from([
            (7u32, (vec!["n1".to_string(), "n2".to_string()], start)),
            (9u32, (vec!["n3".to_string()], start)),
        ]);

        let mut jobs = vec![
            JobInfo {
                job_id: 7,
                state: spur_core::job::JobState::Pending.to_proto_i32(),
                ..Default::default()
            },
            JobInfo {
                job_id: 9,
                state: spur_core::job::JobState::Running.to_proto_i32(),
                ..Default::default()
            },
        ];
        apply_planned_reservations(&mut jobs, &by_job);

        assert!(jobs[0].planned_start_time.is_some());
        assert_eq!(jobs[0].sched_nodelist, "n[1-2]");
        // A running job holds no future slot; a leftover entry must not surface.
        assert!(jobs[1].planned_start_time.is_none());
        assert!(jobs[1].sched_nodelist.is_empty());
    }

    #[test]
    fn batch_flag_marks_only_batch_submissions() {
        use spur_core::job::{Job, JobSpec};

        let with = |spec: JobSpec| job_to_proto(&Job::new(1, spec)).batch_flag;
        let script = || Some("#!/bin/bash\nhostname\n".to_string());

        assert!(with(JobSpec {
            script: script(),
            ..Default::default()
        }));
        // srun and salloc synthesize a script, so it cannot be the sole signal.
        assert!(!with(JobSpec {
            script: script(),
            srun_job: true,
            ..Default::default()
        }));
        assert!(!with(JobSpec {
            script: script(),
            interactive: true,
            ..Default::default()
        }));
        assert!(!with(JobSpec::default()));
    }

    #[test]
    fn proto_to_job_spec_carries_the_requested_script_placement() {
        use spur_core::script_placement::ScriptPlacement;

        let spec = |script_placement: &str| spur_proto::proto::JobSpec {
            name: "j".into(),
            script_placement: script_placement.into(),
            ..Default::default()
        };
        let stored = |value: &str| {
            proto_to_job_spec(spec(value))
                .expect("valid spec")
                .script_placement
        };

        assert_eq!(stored(""), None, "unset leaves it to the cluster default");
        assert_eq!(stored("auto"), Some(ScriptPlacement::Auto));
        assert_eq!(stored("batch-host"), Some(ScriptPlacement::BatchHost));
        assert_eq!(stored("all-nodes"), Some(ScriptPlacement::AllNodes));

        let err = proto_to_job_spec(spec("bogus")).unwrap_err();
        assert_eq!(err.code(), Code::InvalidArgument);
        assert!(err.message().contains("batch-host"), "{}", err.message());
    }

    #[test]
    fn job_to_proto_reports_the_batch_host_and_both_placements() {
        use spur_core::job::{Job, JobSpec};
        use spur_core::script_placement::{ResolvedPlacement, ScriptPlacement};

        let mut job = Job::new(
            7,
            JobSpec {
                script: Some("#!/bin/bash\n./train\n".into()),
                script_placement: Some(ScriptPlacement::Auto),
                ..Default::default()
            },
        );
        let pending = job_to_proto(&job);
        assert_eq!(pending.batch_host, "");
        assert_eq!(pending.script_placement, "auto");
        assert_eq!(pending.resolved_script_placement, "");

        job.allocated_nodes = vec!["n2".into(), "n1".into()];
        job.resolved_placement = Some(ResolvedPlacement::BatchHost);
        let reserved = job_to_proto(&job);
        assert_eq!(reserved.batch_host, "", "a reservation is not a start");
        assert_eq!(reserved.resolved_script_placement, "");

        job.start_time = Some(chrono::Utc::now());
        let started = job_to_proto(&job);
        assert_eq!(started.batch_host, "n2", "the first allocated node");
        assert_eq!(started.resolved_script_placement, "batch-host");

        job.resolved_placement = None;
        assert_eq!(
            job_to_proto(&job).resolved_script_placement,
            "all-nodes",
            "a run an older controller started follows its script"
        );
    }

    fn k8s_proto_spec(distro: &str, control_plane: u32) -> spur_proto::proto::JobSpec {
        spur_proto::proto::JobSpec {
            name: "cluster".into(),
            k8s: Some(spur_proto::proto::K8sClusterSpec {
                name: "dev".into(),
                distro: distro.into(),
                control_plane,
            }),
            ..Default::default()
        }
    }

    #[test]
    fn proto_job_spec_round_trips_k8s() {
        let core = proto_to_job_spec(k8s_proto_spec("k0s", 3)).expect("valid");
        assert_eq!(
            core.k8s,
            Some(K8sJobSpec {
                name: "dev".into(),
                distro: K8sDistro::K0s,
                control_plane: 3,
                submit_grant_unverifiable: false,
            })
        );
        let empty_distro = proto_to_job_spec(k8s_proto_spec("", 3)).expect("valid");
        assert_eq!(empty_distro.k8s, core.k8s);
        let wire = core.k8s.as_ref().map(k8s_spec_to_proto);
        assert_eq!(wire, k8s_proto_spec("k0s", 3).k8s);
    }

    #[test]
    fn proto_job_spec_without_k8s_maps_to_none() {
        let core = proto_to_job_spec(spur_proto::proto::JobSpec::default()).expect("valid");
        assert_eq!(core.k8s, None);
    }

    #[test]
    fn proto_job_spec_unknown_distro_is_rejected() {
        let err = proto_to_job_spec(k8s_proto_spec("k3s", 1)).unwrap_err();
        assert_eq!(err.code(), tonic::Code::InvalidArgument);
        assert!(err.message().contains("k0s"), "{}", err.message());
    }

    #[test]
    fn proto_job_spec_zero_control_plane_defaults_to_one() {
        let core = proto_to_job_spec(k8s_proto_spec("k0s", 0)).expect("valid");
        assert_eq!(core.k8s.map(|k| k.control_plane), Some(1));
    }

    #[test]
    fn job_info_carries_k8s_name_and_distro() {
        use spur_core::job::{Job, JobSpec};

        let k8s = K8sJobSpec {
            name: "dev".into(),
            distro: K8sDistro::K0s,
            control_plane: 3,
            submit_grant_unverifiable: false,
        };
        let job = Job::new(
            7,
            JobSpec {
                k8s: Some(k8s),
                ..Default::default()
            },
        );
        let info = job_to_proto(&job).k8s.expect("k8s info");
        assert_eq!(info.name, "dev");
        assert_eq!(info.distro, "k0s");
        assert!(info.phase.is_empty() && info.api_endpoint.is_empty());
        assert!(info.control_plane_nodes.is_empty());

        let plain = Job::new(8, JobSpec::default());
        assert_eq!(job_to_proto(&plain).k8s, None);
    }

    #[tokio::test]
    async fn get_jobs_k8s_only_filters_out_ordinary_jobs() {
        use crate::raft::StateMachineApply;
        use spur_core::job::JobSpec;
        use spur_core::wal::WalOperation;

        let dir = tempfile::TempDir::new().unwrap();
        let cluster =
            Arc::new(crate::cluster::ClusterManager::new(test_slurm_config(), dir.path()).unwrap());
        let submit = |job_id, k8s| {
            <crate::cluster::ClusterManager as StateMachineApply>::apply_operation(
                cluster.as_ref(),
                &WalOperation::JobSubmit {
                    job_id,
                    spec: Box::new(JobSpec {
                        name: format!("job{job_id}"),
                        user: "alice".into(),
                        num_nodes: 1,
                        num_tasks: 1,
                        cpus_per_task: 1,
                        work_dir: "/tmp".into(),
                        k8s,
                        ..Default::default()
                    }),
                },
            );
        };
        submit(1, None);
        submit(
            2,
            Some(K8sJobSpec {
                name: "dev".into(),
                distro: K8sDistro::K0s,
                control_plane: 1,
                submit_grant_unverifiable: false,
            }),
        );
        let service = no_leader_service(cluster, dir.path()).await;

        let ids = |k8s_only| {
            let service = &service;
            async move {
                let mut req = Request::new(GetJobsRequest {
                    k8s_only,
                    ..Default::default()
                });
                req.extensions_mut().insert(viewer("root", true));
                let jobs = service.get_jobs(req).await.unwrap().into_inner().jobs;
                let mut ids: Vec<u32> = jobs.iter().map(|j| j.job_id).collect();
                ids.sort_unstable();
                ids
            }
        };
        assert_eq!(ids(true).await, vec![2]);
        assert_eq!(ids(false).await, vec![1, 2]);
    }

    #[test]
    fn only_a_batch_job_reports_a_batch_host() {
        use spur_core::job::{Job, JobSpec};

        let mut job = Job::new(
            7,
            JobSpec {
                script: Some("sleep infinity".into()),
                interactive: true,
                ..Default::default()
            },
        );
        job.allocated_nodes = vec!["n1".into()];
        job.start_time = Some(chrono::Utc::now());

        assert_eq!(job_to_proto(&job).batch_host, "");
    }

    #[test]
    fn job_to_proto_reports_requested_placement_and_submit_line() {
        use spur_core::job::{Job, JobSpec};

        let job = Job::new(
            7,
            JobSpec {
                nodelist: Some("node[1-2]".into()),
                exclude: Some("node9".into()),
                constraint: Some("mi300x".into()),
                dependency: vec!["afterok:5".into()],
                submit_line: Some("sbatch -w node[1-2] job.sh".into()),
                ..Default::default()
            },
        );

        let info = job_to_proto(&job);
        assert_eq!(info.req_nodelist, "node[1-2]");
        assert_eq!(info.exc_nodelist, "node9");
        assert_eq!(info.features, "mi300x");
        assert_eq!(info.dependency, vec!["afterok:5".to_string()]);
        assert_eq!(info.submit_line, "sbatch -w node[1-2] job.sh");
        // The allocated list stays empty while pending: this is exactly the
        // distinction that made a pinned pending job undiagnosable.
        assert!(info.nodelist.is_empty());
    }

    #[test]
    fn job_to_proto_reports_grace_preempt_time_and_end_time() {
        use chrono::{Duration, Utc};
        use spur_core::job::{Job, JobSpec, PreemptPending};
        use spur_core::partition::PreemptMode;

        let mut job = Job::new(7, JobSpec::default());
        let plain = job_to_proto(&job);
        assert!(plain.preempt_time.is_none());
        assert!(plain.end_time.is_none());

        let signaled_at = Utc::now();
        let deadline = signaled_at + Duration::seconds(60);
        job.preempt_pending = Some(PreemptPending {
            preemption_claim: None,
            signaled_at,
            deadline,
            preempted_by: 9,
            preempt_qos: None,
            mode: PreemptMode::Cancel,
            run_attempt: 0,
            requeue_hold_secs: 0,
        });
        let info = job_to_proto(&job);
        assert_eq!(info.preempt_time, Some(datetime_to_proto(signaled_at)));
        assert_eq!(info.end_time, Some(datetime_to_proto(deadline)));

        let ended = signaled_at + Duration::seconds(10);
        job.end_time = Some(ended);
        assert_eq!(job_to_proto(&job).end_time, Some(datetime_to_proto(ended)));
    }

    #[test]
    fn job_to_proto_leaves_last_sched_eval_unset_until_evaluated() {
        use spur_core::job::{Job, JobSpec};

        let mut job = Job::new(7, JobSpec::default());
        assert!(job_to_proto(&job).last_sched_eval.is_none());

        job.last_sched_eval = Some(job.submit_time);
        assert!(job_to_proto(&job).last_sched_eval.is_some());
    }

    #[test]
    fn job_to_proto_reports_the_effective_partition_beside_the_request() {
        use spur_core::job::{Job, JobSpec};

        let mut job = Job::new(
            7,
            JobSpec {
                partition: Some("cpu,wide".into()),
                ..Default::default()
            },
        );
        assert_eq!(job_to_proto(&job).effective_partition, "");
        job.start_in_partition(Some("wide".into()), None);
        let info = job_to_proto(&job);
        assert_eq!(info.partition, "cpu,wide");
        assert_eq!(info.effective_partition, "wide");
    }

    #[test]
    fn job_to_proto_reports_per_gpu_memory_as_mem_per_tres() {
        use spur_core::job::{Job, JobSpec};

        let mut job = Job::new(7, JobSpec::default());
        assert_eq!(job_to_proto(&job).mem_per_tres, "");
        job.spec.memory_per_gpu_mb = Some(8192);
        job.spec.cpus_per_gpu = Some(8);
        let info = job_to_proto(&job);
        assert_eq!(info.mem_per_tres, "gpu:8192");
        assert_eq!(info.min_memory_node_mb, 0);
        assert_eq!(info.cpus_per_gpu, Some(8));
    }

    #[test]
    fn requested_tres_summarizes_cpu_memory_nodes_and_gpus() {
        use spur_core::job::JobSpec;

        let spec = JobSpec {
            num_nodes: 2,
            num_tasks: 2,
            cpus_per_task: 8,
            memory_per_node_mb: Some(16000),
            gres: vec!["gpu:4".into()],
            ..Default::default()
        };
        assert_eq!(requested_tres(&spec), "cpu=16,mem=32000M,node=2,gres/gpu=8");
        assert_eq!(min_cpus_per_node(&spec), 8);
    }

    #[test]
    fn requested_tres_cpu_total_is_the_real_ask_not_the_rounded_per_node_minimum() {
        use spur_core::job::JobSpec;

        // -N2 -n7 -c1: the per-node minimum rounds up to 4, but the job asked
        // for 7 CPUs, and that is what ReqTRES must report.
        let spec = JobSpec {
            num_nodes: 2,
            num_tasks: 7,
            cpus_per_task: 1,
            ..Default::default()
        };
        assert_eq!(requested_tres(&spec), "cpu=7,node=2");
        assert_eq!(min_cpus_per_node(&spec), 4);
    }

    #[test]
    fn requested_tres_memory_per_cpu_totals_the_real_cpu_ask() {
        use spur_core::job::JobSpec;

        // -N2 -n3 --mem-per-cpu=4096: the busier node needs 8192, but the job
        // asks for 3 CPUs x 4096, not 8192 on both nodes.
        let spec = JobSpec {
            num_nodes: 2,
            num_tasks: 3,
            cpus_per_task: 1,
            memory_per_cpu_mb: Some(4096),
            ..Default::default()
        };
        assert_eq!(requested_tres(&spec), "cpu=3,mem=12288M,node=2");
    }

    #[test]
    fn requested_tres_and_min_cpus_count_cpus_per_gpu() {
        let spec = spur_core::job::JobSpec {
            num_nodes: 1,
            num_tasks: 1,
            cpus_per_task: 1,
            cpus_per_task_unset: true,
            cpus_per_gpu: Some(8),
            gres: vec!["gpu:2".into()],
            ..Default::default()
        };
        assert!(
            requested_tres(&spec).starts_with("cpu=16,"),
            "{}",
            requested_tres(&spec)
        );
        assert_eq!(min_cpus_per_node(&spec), 16);
    }

    #[test]
    fn requested_tres_saturates_instead_of_overflowing() {
        use spur_core::job::JobSpec;

        // Nothing bounds these at submit, and they feed every GetJobs.
        let spec = JobSpec {
            num_nodes: 1,
            num_tasks: u32::MAX,
            cpus_per_task: u32::MAX,
            memory_per_cpu_mb: Some(u64::MAX),
            ..Default::default()
        };
        assert_eq!(
            requested_tres(&spec),
            format!("cpu=18446744065119617025,mem={}M,node=1", u64::MAX)
        );
    }

    #[test]
    fn requested_tres_omits_memory_when_none_requested() {
        use spur_core::job::JobSpec;

        let spec = JobSpec {
            num_nodes: 1,
            num_tasks: 1,
            cpus_per_task: 1,
            ..Default::default()
        };
        assert_eq!(requested_tres(&spec), "cpu=1,node=1");
    }

    #[test]
    fn requested_tres_totals_per_gpu_memory_over_the_gpu_total() {
        let spec = spur_core::job::JobSpec {
            num_nodes: 2,
            num_tasks: 2,
            memory_per_gpu_mb: Some(1000),
            gpus: Some(spur_core::gpu_request::GpuRequest {
                count: 3,
                gpu_type: None,
            }),
            ..Default::default()
        };
        assert_eq!(requested_tres(&spec), "cpu=2,mem=3000M,node=2,gres/gpu=3");
        assert_eq!(min_memory_requested_mb(&spec), 0);
    }

    #[test]
    fn mem_per_cpu_is_reported_verbatim_under_the_slurm_cpu_label() {
        use spur_core::job::{Job, JobSpec};

        // Slurm prints MinMemoryCPU=1000M here; converting to a per-node
        // figure would report a request the user never made.
        let job = Job::new(
            1,
            JobSpec {
                num_nodes: 1,
                num_tasks: 1,
                cpus_per_task: 4,
                memory_per_cpu_mb: Some(1000),
                ..Default::default()
            },
        );
        let info = job_to_proto(&job);
        assert_eq!(info.min_memory_node_mb, 1000);
        assert!(info.min_memory_is_per_cpu);

        // A per-node request keeps the node label and its own value.
        let job = Job::new(
            2,
            JobSpec {
                memory_per_node_mb: Some(16000),
                ..Default::default()
            },
        );
        let info = job_to_proto(&job);
        assert_eq!(info.min_memory_node_mb, 16000);
        assert!(!info.min_memory_is_per_cpu);
    }

    #[test]
    fn min_memory_per_node_scales_a_mem_per_cpu_request() {
        use spur_core::job::JobSpec;

        let spec = JobSpec {
            num_nodes: 1,
            num_tasks: 4,
            cpus_per_task: 2,
            memory_per_cpu_mb: Some(1000),
            ..Default::default()
        };
        assert_eq!(min_cpus_per_node(&spec), 8);
    }

    #[test]
    fn job_to_proto_output_path_prefers_actual_else_absolute_computed() {
        use spur_core::job::{Job, JobSpec};

        let mut job = Job::new(
            42,
            JobSpec {
                work_dir: "/home/alice".into(),
                ..Default::default()
            },
        );

        // Unset: absolute computed fallback.
        let info = job_to_proto(&job);
        assert_eq!(info.stdout_path, "/home/alice/spur-42.out");
        assert_eq!(info.stderr_path, "/home/alice/spur-42.out");

        // Set: reported path wins.
        job.actual_stdout_path = Some("/tmp/spur-42.out".into());
        job.actual_stderr_path = Some("/tmp/spur-42.out".into());
        let info = job_to_proto(&job);
        assert_eq!(info.stdout_path, "/tmp/spur-42.out");
        assert_eq!(info.stderr_path, "/tmp/spur-42.out");
    }

    #[test]
    fn resolve_max_nodes_update_maps_intents() {
        // `--max-nodes 0` (Some(0), flag unset) must resolve to a clear, not a
        // silent no-op: cluster.rs only clears when the passed bool is true.
        assert_eq!(resolve_max_nodes_update(Some(0), false), (None, true));
        // Explicit clear flag, regardless of value.
        assert_eq!(resolve_max_nodes_update(None, true), (None, true));
        assert_eq!(resolve_max_nodes_update(Some(4), true), (None, true));
        // A real positive cap is preserved and does not clear.
        assert_eq!(resolve_max_nodes_update(Some(4), false), (Some(4), false));
        // No value and no flag means "leave unchanged".
        assert_eq!(resolve_max_nodes_update(None, false), (None, false));
    }

    fn make_node_info(name: &str) -> NodeInfo {
        NodeInfo {
            name: name.into(),
            ..Default::default()
        }
    }

    fn make_reservation(
        name: &str,
        nodes: &[&str],
        start_offset_hours: i64,
        end_offset_hours: i64,
    ) -> Reservation {
        let now = Utc::now();
        Reservation {
            name: name.into(),
            start_time: now + Duration::hours(start_offset_hours),
            end_time: now + Duration::hours(end_offset_hours),
            nodes: nodes.iter().map(|s| s.to_string()).collect(),
            accounts: Vec::new(),
            users: Vec::new(),
            flags: Default::default(),
            owner: String::new(),
            partition: None,
        }
    }

    fn core_node(name: &str, partition: &str) -> spur_core::node::Node {
        let mut n =
            spur_core::node::Node::new(name.into(), spur_core::resource::ResourceSet::default());
        n.partitions = vec![partition.into()];
        n
    }

    #[test]
    fn a_layout_blocked_idle_node_reads_as_drain_with_a_core_layout_reason() {
        let mut node = core_node("n1", "cpu");
        node.state = spur_core::node::NodeState::Idle;
        node.layout_error = Some("spec cores would take all 4 cores".into());

        let info = node_to_proto(&node);
        assert_eq!(info.state, spur_core::node::NodeState::Drain.to_proto_i32());
        assert_eq!(
            info.state_reason,
            "core-layout: spec cores would take all 4 cores"
        );
    }

    #[test]
    fn a_layout_error_never_masks_an_admin_drain() {
        let mut node = core_node("n1", "cpu");
        node.state = spur_core::node::NodeState::Down;
        node.state_reason = Some("hardware swap".into());
        node.layout_enforce_error = Some("root write failed".into());

        let info = node_to_proto(&node);
        assert_eq!(info.state, spur_core::node::NodeState::Down.to_proto_i32());
        assert_eq!(info.state_reason, "hardware swap");
    }

    #[test]
    fn node_info_reports_cpu_tot_before_spec_cores_and_a_ranged_spec_list() {
        let mut node = core_node("n1", "cpu");
        node.total_resources.cpus = 6;
        node.core_layout = Some(spur_core::core_layout::CoreLayout {
            spec_cpus: vec![6, 7],
            general_cpus: (0..6).collect(),
            ..Default::default()
        });

        let info = node_to_proto(&node);
        assert_eq!(info.cpu_tot, 8);
        assert_eq!(info.spec_cpus, "6-7");
    }

    #[test]
    fn node_info_includes_available_features() {
        let mut node = core_node("gpu-node1", "gpu");
        node.features = vec!["mi350x".into(), "atl".into()];

        let info = node_to_proto(&node);

        assert_eq!(info.features, ["mi350x", "atl"]);
    }

    fn names(pattern: &str) -> Option<HashSet<String>> {
        let pattern = pattern.trim();
        (!pattern.is_empty()).then(|| {
            spur_sched::node_match::expand_hostlist_or_split(pattern)
                .into_iter()
                .collect()
        })
    }

    #[test]
    fn test_node_filter_empty_matches_all() {
        let n = core_node("gpu01", "batch");
        assert!(node_matches_filter(&n, names("").as_ref(), ""));
        assert!(node_matches_filter(&n, names("  ").as_ref(), "  "));
    }

    #[test]
    fn test_node_filter_by_name() {
        let n = core_node("gpu01", "batch");
        assert!(node_matches_filter(&n, names("gpu01").as_ref(), ""));
        assert!(!node_matches_filter(&n, names("gpu02").as_ref(), ""));
    }

    #[test]
    fn test_node_filter_hostlist_bracket() {
        let n = core_node("gpu03", "batch");
        assert!(node_matches_filter(&n, names("gpu[01-04]").as_ref(), ""));
        assert!(!node_matches_filter(&n, names("gpu[05-08]").as_ref(), ""));
    }

    #[test]
    fn test_node_filter_by_partition() {
        let n = core_node("gpu01", "batch");
        assert!(node_matches_filter(&n, names("").as_ref(), "batch"));
        assert!(!node_matches_filter(&n, names("").as_ref(), "debug"));
    }

    #[test]
    fn test_node_filter_name_and_partition_both_apply() {
        let n = core_node("gpu01", "batch");
        // Right name, wrong partition -> excluded.
        assert!(!node_matches_filter(&n, names("gpu01").as_ref(), "debug"));
        assert!(node_matches_filter(&n, names("gpu01").as_ref(), "batch"));
    }

    #[test]
    fn test_node_filter_partition_comma_list() {
        let n = core_node("gpu01", "gpu");
        assert!(node_matches_filter(&n, names("").as_ref(), "gpu,cpu"));
        assert!(!node_matches_filter(&n, names("").as_ref(), "cpu,fpga"));
    }

    #[test]
    fn test_annotate_no_reservations() {
        let mut nodes = vec![make_node_info("n1"), make_node_info("n2")];
        annotate_nodes_with_reservations(&mut nodes, &[], Utc::now(), |_| true);
        assert!(nodes[0].active_reservation.is_empty());
        assert!(nodes[1].active_reservation.is_empty());
    }

    #[test]
    fn test_annotate_active_reservation() {
        let mut nodes = vec![make_node_info("n1"), make_node_info("n2")];
        let reservations = vec![make_reservation("maint", &["n1"], -1, 1)];
        annotate_nodes_with_reservations(&mut nodes, &reservations, Utc::now(), |_| true);
        assert_eq!(nodes[0].active_reservation, "maint");
        assert!(nodes[1].active_reservation.is_empty());
    }

    #[test]
    fn test_annotate_expired_reservation() {
        let mut nodes = vec![make_node_info("n1")];
        let reservations = vec![make_reservation("old", &["n1"], -3, -1)];
        annotate_nodes_with_reservations(&mut nodes, &reservations, Utc::now(), |_| true);
        assert!(nodes[0].active_reservation.is_empty());
    }

    #[test]
    fn test_annotate_future_reservation() {
        let mut nodes = vec![make_node_info("n1")];
        let reservations = vec![make_reservation("future", &["n1"], 1, 3)];
        annotate_nodes_with_reservations(&mut nodes, &reservations, Utc::now(), |_| true);
        assert!(nodes[0].active_reservation.is_empty());
    }

    #[test]
    fn test_annotate_partial_coverage() {
        let mut nodes = vec![
            make_node_info("n1"),
            make_node_info("n2"),
            make_node_info("n3"),
        ];
        let reservations = vec![make_reservation("gpu-resv", &["n1", "n3"], -1, 1)];
        annotate_nodes_with_reservations(&mut nodes, &reservations, Utc::now(), |_| true);
        assert_eq!(nodes[0].active_reservation, "gpu-resv");
        assert!(nodes[1].active_reservation.is_empty());
        assert_eq!(nodes[2].active_reservation, "gpu-resv");
    }

    #[test]
    fn test_annotate_multiple_reservations_first_wins() {
        let mut nodes = vec![make_node_info("n1")];
        let reservations = vec![
            make_reservation("first", &["n1"], -1, 1),
            make_reservation("second", &["n1"], -1, 1),
        ];
        annotate_nodes_with_reservations(&mut nodes, &reservations, Utc::now(), |_| true);
        assert_eq!(nodes[0].active_reservation, "first");
        assert!(nodes[0].in_reservation);
    }

    #[test]
    fn test_annotate_hides_the_name_but_keeps_the_node_reserved() {
        let mut nodes = vec![make_node_info("n1"), make_node_info("n2")];
        let reservations = vec![
            make_reservation("hidden", &["n1", "n2"], -1, 1),
            make_reservation("mine", &["n2"], -1, 1),
        ];
        annotate_nodes_with_reservations(&mut nodes, &reservations, Utc::now(), |r| {
            r.name == "mine"
        });
        assert!(nodes[0].active_reservation.is_empty());
        assert!(nodes[0].in_reservation);
        assert_eq!(nodes[1].active_reservation, "mine");
        assert!(nodes[1].in_reservation);
    }

    #[test]
    fn test_annotate_maint_flag_with_overlapping_reservations() {
        let mut nodes = vec![make_node_info("n1")];
        let now = Utc::now();
        let plain = Reservation {
            name: "plain".into(),
            start_time: now - Duration::hours(1),
            end_time: now + Duration::hours(1),
            nodes: vec!["n1".into()],
            accounts: Vec::new(),
            users: Vec::new(),
            flags: ReservationFlags {
                overlap: true,
                ..Default::default()
            },
            owner: String::new(),
            partition: None,
        };
        let maint = Reservation {
            name: "maint".into(),
            start_time: now - Duration::hours(1),
            end_time: now + Duration::hours(1),
            nodes: vec!["n1".into()],
            accounts: Vec::new(),
            users: Vec::new(),
            flags: ReservationFlags {
                maint: true,
                overlap: true,
                ..Default::default()
            },
            owner: String::new(),
            partition: None,
        };
        let reservations = vec![plain, maint];
        annotate_nodes_with_reservations(&mut nodes, &reservations, Utc::now(), |_| true);
        assert_eq!(nodes[0].active_reservation, "plain");
        assert!(nodes[0].reservation_maint);
    }

    #[test]
    fn node_complete_error_status_mapping_covers_all_variants() {
        let cases: Vec<(NodeCompleteError, Code, bool)> = vec![
            (
                NodeCompleteError::JobNotFound { job_id: 1 },
                Code::NotFound,
                false,
            ),
            (
                NodeCompleteError::NodeNotAllocated {
                    job_id: 1,
                    node: "n1".into(),
                },
                Code::InvalidArgument,
                false,
            ),
            (
                NodeCompleteError::RaftPropose {
                    source: anyhow::anyhow!("test"),
                },
                Code::Unavailable,
                true,
            ),
        ];

        for (err, want_code, want_retry) in cases {
            assert_eq!(err.retryable(), want_retry, "{err:?}");
            let retry = err.retryable();
            let status = node_complete_to_status(err);
            assert_eq!(status.code(), want_code);
            let agent_retryable = spur_proto::controller_rpc_retryable(&status);
            assert_eq!(retry, agent_retryable, "{status:?}");
        }
    }

    #[test]
    fn update_job_refusals_are_caller_errors_and_the_rest_internal() {
        use crate::cluster::JobUpdateRefusal;
        let cases = [
            (
                anyhow::Error::from(JobUpdateRefusal::FailedPrecondition("not pending".into())),
                Code::FailedPrecondition,
            ),
            (
                anyhow::Error::from(JobUpdateRefusal::InvalidArgument("bad list".into())),
                Code::InvalidArgument,
            ),
            (
                anyhow::Error::from(JobUpdateRefusal::PermissionDenied("operator only".into())),
                Code::PermissionDenied,
            ),
            (anyhow::anyhow!("raft write failed"), Code::Internal),
        ];
        for (err, code) in cases {
            assert_eq!(update_job_err_to_status(err).code(), code);
        }
    }

    #[test]
    fn cancel_err_to_status_maps_each_variant() {
        let cases = [
            (CancelError::NotFound(7), Code::NotFound),
            (
                CancelError::AlreadyTerminal {
                    job_id: 7,
                    state: JobState::Cancelled,
                },
                Code::FailedPrecondition,
            ),
            (
                CancelError::NotOwner(spur_core::auth::AuthError::NotJobOwner {
                    user: "mallory".into(),
                    owner: "alice".into(),
                    action: "cancel".into(),
                }),
                Code::PermissionDenied,
            ),
            (
                CancelError::Internal(anyhow::anyhow!("raft propose failed")),
                Code::Internal,
            ),
        ];

        for (err, want_code) in cases {
            let message = err.to_string();
            let status = cancel_err_to_status(err);
            assert_eq!(status.code(), want_code, "{message}");
            assert_eq!(status.message(), message);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_cancel_whose_write_times_out_is_unavailable() {
        let dir = tempfile::TempDir::new().unwrap();
        let (cm, gate) = crate::cluster::gated::cluster(&dir, step_test_config()).await;
        let job_id = cm
            .submit_job(spur_core::job::JobSpec {
                name: "pending".into(),
                user: "alice".into(),
                work_dir: "/tmp".into(),
                ..Default::default()
            })
            .unwrap()
            .job_id;

        let closed = gate.close();
        let err = cm
            .cancel_job(job_id, "alice")
            .expect_err("the cancel cannot apply while the gate is closed");
        assert_eq!(cancel_err_to_status(err).code(), Code::Unavailable);
        drop(closed);
    }

    #[test]
    fn completion_report_state_accepts_completed_zero() {
        assert!(validate_completion_report_state_for_rpc(JobState::Completed, 0).is_ok());
    }

    #[test]
    fn completion_report_state_accepts_failed_nonzero() {
        assert!(validate_completion_report_state_for_rpc(JobState::Failed, 42).is_ok());
    }

    // A signaled job is reported as (Completed, exit_code=0); the validator must
    // accept it (controller rederives Failed from the signal). See agent_server.rs.
    #[test]
    fn completion_report_state_accepts_signaled_completed_zero() {
        assert!(validate_completion_report_state_for_rpc(JobState::Completed, 0).is_ok());
    }

    #[test]
    fn completion_report_state_rejects_completed_nonzero() {
        let err = validate_completion_report_state_for_rpc(JobState::Completed, 1).unwrap_err();
        assert_eq!(err.code(), Code::InvalidArgument);
        assert!(err.message().contains("does not match exit_code"));
    }

    #[test]
    fn completion_report_state_rejects_cancelled() {
        let err = validate_completion_report_state_for_rpc(JobState::Cancelled, 0).unwrap_err();
        assert_eq!(err.code(), Code::InvalidArgument);
        assert!(err.message().contains("invalid completion state"));
    }

    #[test]
    fn completion_report_state_rejects_completing() {
        let err = validate_completion_report_state_for_rpc(JobState::Completing, 0).unwrap_err();
        assert_eq!(err.code(), Code::InvalidArgument);
        assert!(err.message().contains("invalid completion state"));
    }

    #[test]
    fn completion_report_state_rejects_running() {
        let err = validate_completion_report_state_for_rpc(JobState::Running, 0).unwrap_err();
        assert_eq!(err.code(), Code::InvalidArgument);
        assert!(err.message().contains("invalid completion state"));
    }

    #[test]
    fn requested_gpus_detail_per_task() {
        use spur_core::gpu_request::GpuRequest;
        use spur_core::job::JobSpec;

        let spec = JobSpec {
            num_nodes: 2,
            num_tasks: 4,
            cpus_per_task: 1,
            gpus_per_task: Some(GpuRequest::new(2, None)),
            ..Default::default()
        };
        assert_eq!(requested_gpus_detail(&spec), "gpu:2/task");
    }

    #[test]
    fn requested_gpus_detail_per_task_typed() {
        use spur_core::gpu_request::GpuRequest;
        use spur_core::job::JobSpec;

        let spec = JobSpec {
            num_nodes: 2,
            num_tasks: 4,
            cpus_per_task: 1,
            gpus_per_task: Some(GpuRequest::new(4, Some("mi300x".into()))),
            ..Default::default()
        };
        assert_eq!(requested_gpus_detail(&spec), "gpu:mi300x:4/task");
    }

    #[test]
    fn requested_gpus_detail_total() {
        use spur_core::gpu_request::GpuRequest;
        use spur_core::job::JobSpec;

        let spec = JobSpec {
            num_nodes: 2,
            num_tasks: 2,
            cpus_per_task: 1,
            gpus: Some(GpuRequest::new(8, None)),
            ..Default::default()
        };
        assert_eq!(requested_gpus_detail(&spec), "gpu:8");
    }

    #[test]
    fn requested_gpus_detail_per_node() {
        use spur_core::gpu_request::GpuRequest;
        use spur_core::job::JobSpec;

        let spec = JobSpec {
            num_nodes: 2,
            num_tasks: 2,
            cpus_per_task: 1,
            gpus_per_node: Some(GpuRequest::new(4, None)),
            ..Default::default()
        };
        assert_eq!(requested_gpus_detail(&spec), "gpu:4/node");
    }

    #[test]
    fn proto_to_job_spec_defaults_absent_ntasks_to_nodes() {
        // num_tasks=0 (unset over the wire) defaults to one task per node,
        // not 1, so the node count is not silently collapsed.
        let spec = spur_proto::proto::JobSpec {
            num_nodes: 4,
            num_tasks: 0,
            ..Default::default()
        };
        let core = proto_to_job_spec(spec).unwrap();
        assert_eq!(core.num_tasks, 4);
        assert_eq!(core.effective_num_nodes(), 4);
    }

    #[test]
    fn proto_to_job_spec_stores_a_comma_mount_list_as_separate_mounts() {
        let spec = spur_proto::proto::JobSpec {
            container_image: "img.sqsh".into(),
            container_mounts: vec!["/data:/data,/models:/models:ro".into(), "tmpfs:/c".into()],
            ..Default::default()
        };
        let core = proto_to_job_spec(spec).unwrap();
        assert_eq!(
            core.container_mounts,
            vec!["/data:/data", "/models:/models:ro", "tmpfs:/c"]
        );
    }

    #[test]
    fn proto_to_job_spec_rejects_a_mount_it_cannot_parse_and_names_it() {
        let spec = spur_proto::proto::JobSpec {
            container_image: "img.sqsh".into(),
            container_mounts: vec!["/data:/data,/scratch".into()],
            ..Default::default()
        };
        let status = proto_to_job_spec(spec).unwrap_err();
        assert_eq!(status.code(), tonic::Code::InvalidArgument);
        assert!(
            status.message().starts_with("--container-mounts: ")
                && status.message().contains("'/scratch'"),
            "{}",
            status.message()
        );
    }

    #[test]
    fn proto_to_job_spec_checks_the_mounts_of_a_job_without_an_image() {
        let imageless = |mounts: &str| spur_proto::proto::JobSpec {
            container_mounts: vec![mounts.into()],
            ..Default::default()
        };
        let status = proto_to_job_spec(imageless("/data:/data,/scratch")).unwrap_err();
        assert_eq!(status.code(), tonic::Code::InvalidArgument);
        assert!(
            status.message().contains("'/scratch'"),
            "{}",
            status.message()
        );
        assert_eq!(
            proto_to_job_spec(imageless("tmpfs :/c:size=1M"))
                .unwrap()
                .container_mounts,
            vec!["tmpfs:/c:size=1M"]
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn create_job_step_refuses_a_bad_mount_before_the_step_exists() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        let job_id = running_job_owned_by(&svc, "ubuntu").await;
        let steps_before = svc.cluster.get_steps(job_id).len();

        let err = svc
            .create_job_step(Request::new(CreateJobStepRequest {
                job_id,
                command: vec!["true".into()],
                num_tasks: 1,
                cpus_per_task: 1,
                user: "ubuntu".into(),
                container: Some(ContainerSpec {
                    image: "img.sqsh".into(),
                    mounts: vec!["/a:/a,/b:/b:z".into()],
                    ..Default::default()
                }),
                ..Default::default()
            }))
            .await
            .expect_err("a step mount that does not parse must be refused");

        assert_eq!(err.code(), Code::InvalidArgument);
        assert!(err.message().contains("'/b:/b:z'"), "{}", err.message());
        assert_eq!(svc.cluster.get_steps(job_id).len(), steps_before);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_step_refuses_a_bad_mount() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        let job_id = running_job_owned_by(&svc, "ubuntu").await;

        let err = svc
            .run_step(Request::new(RunStepRequest {
                job_id,
                command: vec!["true".into()],
                user: "ubuntu".into(),
                container: Some(ContainerSpec {
                    image: "img.sqsh".into(),
                    mounts: vec!["/a:/a,/b:/b:z".into()],
                    ..Default::default()
                }),
                ..Default::default()
            }))
            .await
            .expect_err("a step mount that does not parse must be refused");

        assert_eq!(err.code(), Code::InvalidArgument);
        assert!(err.message().contains("'/b:/b:z'"), "{}", err.message());
    }

    #[test]
    fn a_step_with_a_tmpfs_mount_is_refused_on_an_agent_without_tmpfs() {
        let container = |mounts: &[&str]| ContainerSpec {
            image: "img.sqsh".into(),
            mounts: mounts.iter().map(|m| m.to_string()).collect(),
            ..Default::default()
        };
        let old = spur_core::node::Node::new("n1".into(), Default::default());
        let mut current = spur_core::node::Node::new("n2".into(), Default::default());
        current.capabilities = vec![spur_core::node::CAP_CONTAINER_TMPFS.into()];
        let tmpfs = container(&["/a:/a,tmpfs:/cache"]);

        let err = refuse_tmpfs_on_old_agent(Some(&tmpfs), &old, "n1").unwrap_err();
        assert_eq!(err.code(), Code::FailedPrecondition);
        assert!(
            err.message().contains("upgrade spurd on n1"),
            "{}",
            err.message()
        );
        assert!(refuse_tmpfs_on_old_agent(Some(&tmpfs), &current, "n2").is_ok());
        assert!(refuse_tmpfs_on_old_agent(Some(&container(&["/a:/a"])), &old, "n1").is_ok());
        assert!(refuse_tmpfs_on_old_agent(None, &old, "n1").is_ok());
    }

    #[test]
    fn proto_to_job_spec_respects_explicit_single_task() {
        // An explicit --ntasks=1 is preserved and reduces the job to one node.
        let spec = spur_proto::proto::JobSpec {
            num_nodes: 4,
            num_tasks: 1,
            ..Default::default()
        };
        let core = proto_to_job_spec(spec).unwrap();
        assert_eq!(core.num_tasks, 1);
        assert_eq!(core.effective_num_nodes(), 1);
    }

    #[test]
    fn proto_to_job_spec_defers_gpu_validation() {
        // `proto_to_job_spec` does not reject -N4 -n1 --gpus=2. GPU demand
        // is validated in submit_job against the normalized (1) node count.
        let spec = spur_proto::proto::JobSpec {
            num_nodes: 4,
            num_tasks: 1,
            gpus: Some(spur_proto::proto::GpuRequest {
                count: 2,
                gpu_type: String::new(),
            }),
            ..Default::default()
        };
        assert!(proto_to_job_spec(spec).is_ok());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn list_reservations_filters_by_name() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        register_reservation_nodes(&svc, &["n1", "n2"]).await;

        for (name, node) in [("rocm_patch", "n1"), ("other_resv", "n2")] {
            svc.create_reservation(admin_request(CreateReservationRequest {
                name: name.into(),
                start_time: "now".into(),
                duration_minutes: 60,
                nodes: vec![node.into()],
                accounts: Vec::new(),
                users: Vec::new(),
                flags: Vec::new(),
                user: String::new(),
                partition: String::new(),
            }))
            .await
            .unwrap();
        }

        let one = svc
            .list_reservations(Request::new(ListReservationsRequest {
                name: "rocm_patch".into(),
            }))
            .await
            .unwrap()
            .into_inner()
            .reservations;
        assert_eq!(one.len(), 1);
        assert_eq!(one[0].name, "rocm_patch");

        let all = svc
            .list_reservations(Request::new(ListReservationsRequest {
                name: String::new(),
            }))
            .await
            .unwrap()
            .into_inner()
            .reservations;
        assert_eq!(all.len(), 2);

        // A whitespace-only name is trimmed to empty and treated as no filter.
        let blank = svc
            .list_reservations(Request::new(ListReservationsRequest { name: "   ".into() }))
            .await
            .unwrap()
            .into_inner()
            .reservations;
        assert_eq!(blank.len(), 2);

        let none = svc
            .list_reservations(Request::new(ListReservationsRequest {
                name: "does_not_exist".into(),
            }))
            .await
            .unwrap()
            .into_inner()
            .reservations;
        assert!(none.is_empty());

        assert!(matches!(
            reservation_read_scope(&svc.cluster, Some(&viewer("alice", false))),
            spur_core::rbac::ReadScope::All
        ));
    }

    async fn register_reservation_nodes(svc: &ControllerService, nodes: &[&str]) {
        use spur_core::resource::ResourceSet;
        for &n in nodes {
            svc.cluster
                .register_node(
                    n.into(),
                    n.into(),
                    ResourceSet {
                        cpus: 4,
                        memory_mb: 8000,
                        ..Default::default()
                    },
                    "127.0.0.1".into(),
                    6818,
                    String::new(),
                    String::new(),
                    spur_core::node::NodeSource::NativeHost,
                    std::collections::HashMap::new(),
                    Vec::new(),
                    true,
                )
                .unwrap();
        }
        for _ in 0..200 {
            if nodes.iter().all(|n| svc.cluster.get_node(n).is_some()) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    }

    fn partitioned_reservation_request(
        name: &str,
        node: &str,
        partition: &str,
    ) -> CreateReservationRequest {
        CreateReservationRequest {
            name: name.into(),
            start_time: "now".into(),
            duration_minutes: 60,
            nodes: vec![node.into()],
            accounts: Vec::new(),
            users: Vec::new(),
            flags: Vec::new(),
            user: String::new(),
            partition: partition.into(),
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn create_reservation_rejects_unknown_partition() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        register_reservation_nodes(&svc, &["n1"]).await;

        let status = svc
            .create_reservation(admin_request(partitioned_reservation_request(
                "r1", "n1", "nope",
            )))
            .await
            .unwrap_err();
        assert_eq!(status.code(), tonic::Code::InvalidArgument);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn list_reservations_reports_partition() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        register_reservation_nodes(&svc, &["n1", "n2"]).await;

        for (name, node, partition) in [("r1", "n1", " default "), ("r2", "n2", "   ")] {
            svc.create_reservation(admin_request(partitioned_reservation_request(
                name, node, partition,
            )))
            .await
            .unwrap();
        }

        let all = svc
            .list_reservations(Request::new(ListReservationsRequest {
                name: String::new(),
            }))
            .await
            .unwrap()
            .into_inner()
            .reservations;
        let partition_of = |name: &str| {
            all.iter()
                .find(|r| r.name == name)
                .map(|r| r.partition.clone())
                .unwrap()
        };
        assert_eq!(partition_of("r1"), "default");
        assert_eq!(partition_of("r2"), "");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn list_reservations_hides_unusable_ones_when_reservations_are_private() {
        use spur_core::resource::ResourceSet;
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service_with(&dir, reservations_private_config()).await;
        assert!(matches!(
            reservation_read_scope(&svc.cluster, Some(&viewer("alice", false))),
            spur_core::rbac::ReadScope::Caller(user) if user == "alice"
        ));

        for n in ["n1", "n2", "n3", "n4"] {
            svc.cluster
                .register_node(
                    n.into(),
                    n.into(),
                    ResourceSet {
                        cpus: 4,
                        memory_mb: 8000,
                        ..Default::default()
                    },
                    "127.0.0.1".into(),
                    6818,
                    String::new(),
                    String::new(),
                    spur_core::node::NodeSource::NativeHost,
                    std::collections::HashMap::new(),
                    Vec::new(),
                    true,
                )
                .unwrap();
        }
        for _ in 0..200 {
            if ["n1", "n2", "n3", "n4"]
                .iter()
                .all(|n| svc.cluster.get_node(n).is_some())
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }

        let specs = [
            ("open", "n1", Vec::new(), Vec::new()),
            ("alice_res", "n2", vec!["alice".into()], Vec::new()),
            ("bob_res", "n3", vec!["bob".into()], Vec::new()),
            ("physics_res", "n4", Vec::new(), vec!["physics".into()]),
        ];
        for (name, node, users, accounts) in specs {
            svc.create_reservation(admin_request(CreateReservationRequest {
                name: name.into(),
                start_time: "now".into(),
                duration_minutes: 60,
                nodes: vec![node.into()],
                accounts,
                users,
                flags: Vec::new(),
                user: String::new(),
                partition: String::new(),
            }))
            .await
            .unwrap();
        }

        let listed = async |user: Option<(&str, bool)>, name: &str| {
            let mut req = Request::new(ListReservationsRequest { name: name.into() });
            if let Some((user, admin)) = user {
                req.extensions_mut().insert(viewer(user, admin));
            }
            let mut names: Vec<String> = svc
                .list_reservations(req)
                .await
                .unwrap()
                .into_inner()
                .reservations
                .into_iter()
                .map(|r| r.name)
                .collect();
            names.sort();
            names
        };

        assert_eq!(
            listed(Some(("alice", false)), "").await,
            ["alice_res", "open"]
        );
        svc.cluster
            .association_cache()
            .insert_association("alice", "physics");
        assert_eq!(
            listed(Some(("alice", false)), "").await,
            ["alice_res", "open", "physics_res"]
        );
        assert!(listed(Some(("alice", false)), "bob_res").await.is_empty());

        let mut req = Request::new(GetNodesRequest::default());
        req.extensions_mut().insert(viewer("alice", false));
        let nodes = svc.get_nodes(req).await.unwrap().into_inner().nodes;
        let node = |name: &str| nodes.iter().find(|n| n.name == name).unwrap();
        assert_eq!(node("n2").active_reservation, "alice_res");
        assert!(node("n3").in_reservation);
        assert!(
            node("n3").active_reservation.is_empty(),
            "bob_res must not leak through the node record"
        );
        let mut req = Request::new(GetNodeRequest { name: "n3".into() });
        req.extensions_mut().insert(viewer("alice", false));
        let n3 = svc.get_node(req).await.unwrap().into_inner();
        assert!(n3.in_reservation && n3.active_reservation.is_empty());
        assert_eq!(listed(Some(("bob", false)), "").await, ["bob_res", "open"]);
        assert_eq!(
            listed(Some(("carol", true)), "").await,
            ["alice_res", "bob_res", "open", "physics_res"]
        );
        assert_eq!(
            listed(None, "").await,
            ["alice_res", "bob_res", "open", "physics_res"]
        );

        svc.cluster
            .association_cache()
            .insert_admin_level("op", "Operator");
        assert_eq!(
            listed(Some(("op", false)), "").await,
            ["alice_res", "bob_res", "open", "physics_res"]
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn update_partition_rejects_a_grace_time_together_with_a_clear() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;

        let err = svc
            .update_partition(Request::new(UpdatePartitionRequest {
                name: "default".into(),
                grace_time: Some(600),
                clear_grace_time: true,
                ..Default::default()
            }))
            .await
            .expect_err("the two intents contradict each other");

        assert_eq!(err.code(), Code::InvalidArgument);
        assert!(err.message().contains("clear_grace_time"), "{err}");
    }

    // --- control-plane mutation authorization ---
    //
    // Every RPC that defines cluster tenancy (partitions, node placement/labels, admission tokens,
    // reservations) must reject an identified non-admin. An anonymous caller (no identity —
    // `disabled`, or `permissive` with no credential) passes the gate, matching the auth model's
    // non-enforcing modes; the gate binds real users in `required` mode. Enumerated as a table so the
    // next handler added cannot quietly reopen the boundary to an identified non-admin.

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn control_plane_mutations_deny_identified_non_admin() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;

        macro_rules! assert_admin_gated {
            ($method:ident, $req:expr) => {{
                // A verified but non-admin identity is rejected.
                let mut r = Request::new($req);
                r.extensions_mut().insert(viewer("mallory", false));
                let err = svc.$method(r).await.expect_err(concat!(
                    stringify!($method),
                    " must reject a non-admin caller"
                ));
                assert_eq!(
                    err.code(),
                    Code::PermissionDenied,
                    concat!(stringify!($method), " (non-admin) must be PermissionDenied")
                );

                // No verified identity (disabled, or permissive with no credential) passes the gate,
                // keeping the non-enforcing modes working; the call then proceeds and may fail for
                // unrelated reasons, but must never be rejected as PermissionDenied by the gate.
                if let Err(e) = svc.$method(Request::new($req)).await {
                    assert_ne!(
                        e.code(),
                        Code::PermissionDenied,
                        concat!(stringify!($method), " (anonymous) must not be gate-rejected")
                    );
                }
            }};
        }

        assert_admin_gated!(
            create_partition,
            CreatePartitionRequest {
                name: "pwn".into(),
                nodes: "ALL".into(),
                ..Default::default()
            }
        );
        assert_admin_gated!(
            update_partition,
            UpdatePartitionRequest {
                name: "tenant-b".into(),
                ..Default::default()
            }
        );
        assert_admin_gated!(
            delete_partition,
            DeletePartitionRequest {
                name: "tenant-b".into(),
            }
        );
        assert_admin_gated!(
            update_node,
            UpdateNodeRequest {
                name: "victim-node".into(),
                ..Default::default()
            }
        );
        assert_admin_gated!(reconfigure, ());
        assert_admin_gated!(create_token, CreateTokenRequest::default());
        assert_admin_gated!(list_tokens, ListTokensRequest::default());
        assert_admin_gated!(
            revoke_token,
            RevokeTokenRequest {
                token_id: "t".into(),
            }
        );
        // Reservations use the stricter `require_reservation_manager` instead — see
        // `reservation_mutations_deny_non_operators`.
    }

    /// Reservations also reject an anonymous caller, unlike the generic gate: the asserted name is
    /// still checkable, and a client skipping the CLI is the gap being closed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reservation_mutations_deny_non_operators() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;

        // A name no host resolves, so the outcome cannot turn on the runner's user database.
        const UNKNOWN: &str = "no_such_user_in_nss_7f3a";

        macro_rules! assert_operator_gated {
            ($method:ident, $req:expr) => {{
                // Verified non-admin, anonymous asserting a name, and anonymous asserting nothing —
                // the last being what the retired ownership rule took for a trusted internal call.
                for (identity, user) in [
                    (Some(viewer(UNKNOWN, false)), UNKNOWN),
                    (None, UNKNOWN),
                    (None, ""),
                ] {
                    let mut msg = $req;
                    msg.user = user.to_string();
                    let mut r = Request::new(msg);
                    if let Some(id) = identity {
                        r.extensions_mut().insert(id);
                    }
                    let err = svc.$method(r).await.expect_err(concat!(
                        stringify!($method),
                        " must reject a non-operator caller"
                    ));
                    assert_eq!(
                        err.code(),
                        Code::PermissionDenied,
                        "{} must be PermissionDenied for user {user:?}",
                        stringify!($method)
                    );
                }
            }};
        }

        assert_operator_gated!(
            create_reservation,
            CreateReservationRequest {
                name: "r".into(),
                ..Default::default()
            }
        );
        assert_operator_gated!(
            update_reservation,
            UpdateReservationRequest {
                name: "r".into(),
                ..Default::default()
            }
        );
        assert_operator_gated!(
            delete_reservation,
            DeleteReservationRequest {
                name: "r".into(),
                ..Default::default()
            }
        );

        assert!(
            svc.cluster.get_reservations().is_empty(),
            "a denied create must not reach the state machine"
        );
    }

    /// An admin credential must work on a controller that shares no user directory with the login
    /// nodes. The name here resolves nowhere, so only the pre-lookup admin return can allow it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn admin_manages_reservations_without_a_resolvable_name() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        register_plain_node(&svc, "node-a", 6822).await;

        let mut req = Request::new(CreateReservationRequest {
            name: "maint".into(),
            start_time: "now".into(),
            duration_minutes: 60,
            nodes: vec!["node-a".into()],
            ..Default::default()
        });
        req.extensions_mut()
            .insert(viewer("no_such_user_in_nss_7f3a", true));

        svc.create_reservation(req)
            .await
            .expect("an admin credential must not depend on an NSS lookup");
        assert_eq!(svc.cluster.get_reservations().len(), 1);
    }

    #[test]
    fn privileged_user_manages_reservations() {
        assert!(operator_ruling("alice", "manage reservations", Ok(true)).is_ok());
    }

    #[test]
    fn unprivileged_user_may_not_manage_reservations() {
        let err = operator_ruling("alice", "manage reservations", Ok(false))
            .expect_err("an unprivileged user must be denied");
        assert_eq!(err.code(), Code::PermissionDenied);
        assert!(
            err.message().contains("alice") && err.message().contains("sudo"),
            "denial must name the user and the requirement: {}",
            err.message()
        );
    }

    /// Every raft membership mutation needs a verified credential, so a caller
    /// with none is denied even under `permissive`, also when it names `root`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn raft_mutations_refuse_an_unidentified_caller() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;

        for user in ["root", "no_such_user_in_nss_7f3a"] {
            let err = svc
                .raft_add_learner(Request::new(RaftAddLearnerRequest {
                    user: user.into(),
                    node_id: 2,
                    address: "127.0.0.1:6821".into(),
                }))
                .await
                .expect_err("add-learner must refuse an unidentified caller");
            assert_eq!(err.code(), Code::Unauthenticated, "{user}");

            let err = svc
                .raft_promote_voter(Request::new(RaftPromoteVoterRequest {
                    user: user.into(),
                    node_id: 2,
                }))
                .await
                .expect_err("promote must refuse an unidentified caller");
            assert_eq!(err.code(), Code::Unauthenticated, "{user}");

            let err = svc
                .raft_remove_voter(Request::new(RaftRemoveVoterRequest {
                    user: user.into(),
                    node_id: 1,
                }))
                .await
                .expect_err("remove must refuse an unidentified caller");
            assert_eq!(err.code(), Code::Unauthenticated, "{user}");
        }

        // A denied mutation must not have touched the membership.
        let members = svc
            .raft_membership(Request::new(RaftMembershipRequest {}))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(members.members.len(), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn raft_membership_reports_the_leader_and_this_node() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;

        let status = svc
            .raft_membership(Request::new(RaftMembershipRequest {}))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(status.leader, 1);
        assert_eq!(status.this_node, 1);
        assert_eq!(status.state, "Leader");
        let member = status.members.first().expect("the node is its own member");
        assert_eq!(member.node_id, 1);
        assert!(member.voter);
    }

    /// The matched index an operator reads to know whether a learner has caught
    /// up: the leader's replication map on a follower, -1 where it says nothing.
    #[test]
    fn matched_index_reads_the_leaders_replication_map() {
        let log_id = openraft::LogId::new(openraft::CommittedLeaderId::new(3, 0), 42);
        let replication = Some(std::collections::BTreeMap::from([
            (2u64, Some(log_id)),
            (3u64, None),
        ]));
        assert_eq!(matched_index(&replication, 2), 42);
        assert_eq!(matched_index(&replication, 3), -1);
        assert_eq!(matched_index(&replication, 4), -1);
        assert_eq!(matched_index(&None, 2), -1);
    }

    fn write_error(
        e: openraft::error::ClientWriteError<u64, openraft::BasicNode>,
    ) -> openraft::error::RaftError<u64, openraft::error::ClientWriteError<u64, openraft::BasicNode>>
    {
        openraft::error::RaftError::APIError(e)
    }

    /// Each openraft refusal of a membership write has a gRPC code that tells the
    /// operator whether to run the command again, fix the order of steps, or
    /// look at the controller.
    #[test]
    fn membership_write_status_maps_each_openraft_error_to_a_code() {
        use openraft::error::{
            ChangeMembershipError, ClientWriteError, EmptyMembership, Fatal, ForwardToLeader,
            InProgress, LearnerNotFound,
        };

        let moved = membership_write_status(
            "promote to voter",
            write_error(ClientWriteError::ForwardToLeader(ForwardToLeader {
                leader_id: Some(2),
                leader_node: None,
            })),
        );
        assert_eq!(moved.code(), Code::Unavailable);
        assert_eq!(
            moved.message(),
            "promote to voter: leadership moved to node 2 while the request was in flight; run it again"
        );

        let no_leader = membership_write_status(
            "remove member",
            write_error(ClientWriteError::ForwardToLeader(ForwardToLeader {
                leader_id: None,
                leader_node: None,
            })),
        );
        assert_eq!(no_leader.code(), Code::Unavailable);
        assert_eq!(
            no_leader.message(),
            "remove member: leadership moved while the request was in flight and no leader is elected yet; run it again"
        );

        let in_flight = membership_write_status(
            "promote to voter",
            write_error(ClientWriteError::ChangeMembershipError(
                ChangeMembershipError::InProgress(InProgress {
                    committed: None,
                    membership_log_id: None,
                }),
            )),
        );
        assert_eq!(in_flight.code(), Code::Unavailable);
        assert!(
            in_flight
                .message()
                .ends_with("a membership change is in flight; run it again"),
            "{}",
            in_flight.message()
        );

        let no_learner = membership_write_status(
            "promote to voter",
            write_error(ClientWriteError::ChangeMembershipError(
                ChangeMembershipError::LearnerNotFound(LearnerNotFound { node_id: 4 }),
            )),
        );
        assert_eq!(no_learner.code(), Code::FailedPrecondition);
        assert!(
            no_learner.message().ends_with("add it as a learner first"),
            "{}",
            no_learner.message()
        );

        let empty = membership_write_status(
            "remove voter",
            write_error(ClientWriteError::ChangeMembershipError(
                ChangeMembershipError::EmptyMembership(EmptyMembership {}),
            )),
        );
        assert_eq!(empty.code(), Code::FailedPrecondition);
        assert!(
            empty.message().ends_with(&EmptyMembership {}.to_string()),
            "{}",
            empty.message()
        );

        let fatal = membership_write_status(
            "add learner",
            openraft::error::RaftError::Fatal(Fatal::Stopped),
        );
        assert_eq!(fatal.code(), Code::Internal);
    }

    /// An id the membership already holds cannot be added again: openraft would
    /// silently rewrite the address of a live member.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn add_learner_refuses_an_id_that_is_already_a_member() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;

        let err = svc
            .raft_add_learner(admin_request(RaftAddLearnerRequest {
                user: "root".into(),
                node_id: 1,
                address: "127.0.0.1:6821".into(),
            }))
            .await
            .expect_err("node 1 is this node and already a voter");
        assert_eq!(err.code(), Code::AlreadyExists);
        assert!(
            err.message().contains("already a member at"),
            "{}",
            err.message()
        );
    }

    /// A promote goes through the real handler: an unknown id and a voter are
    /// refused before openraft, and a learner the leader has never reached is
    /// refused by the lag test.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn promote_refuses_an_unknown_id_a_voter_and_an_unreached_learner() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;

        let err = svc
            .raft_promote_voter(admin_request(RaftPromoteVoterRequest {
                user: "root".into(),
                node_id: 9,
            }))
            .await
            .expect_err("node 9 is in no membership");
        assert_eq!(err.code(), Code::FailedPrecondition);
        assert!(
            err.message().ends_with("add it as a learner first"),
            "{}",
            err.message()
        );

        let err = svc
            .raft_promote_voter(admin_request(RaftPromoteVoterRequest {
                user: "root".into(),
                node_id: 1,
            }))
            .await
            .expect_err("node 1 is already a voter");
        assert_eq!(err.code(), Code::AlreadyExists);

        // Port 1 is never served, so the leader never matches anything on node 2.
        svc.raft_add_learner(admin_request(RaftAddLearnerRequest {
            user: "root".into(),
            node_id: 2,
            address: "127.0.0.1:1".into(),
        }))
        .await
        .expect("a learner at an unreachable address is accepted");
        let err = svc
            .raft_promote_voter(admin_request(RaftPromoteVoterRequest {
                user: "root".into(),
                node_id: 2,
            }))
            .await
            .expect_err("a learner the leader has not reached must not be promoted");
        assert_eq!(err.code(), Code::FailedPrecondition);
        assert!(
            err.message().contains("has not replicated anything"),
            "{}",
            err.message()
        );

        let members = svc
            .raft_membership(Request::new(RaftMembershipRequest {}))
            .await
            .unwrap()
            .into_inner();
        let learner = members.members.iter().find(|m| m.node_id == 2).unwrap();
        assert!(
            !learner.voter,
            "the refused promote must not have gone through"
        );
    }

    /// A remove goes through the real handler: a learner leaves the membership,
    /// an id that is no member is refused, and the last voter cannot leave.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn remove_drops_a_learner_and_refuses_an_unknown_id() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;

        svc.raft_add_learner(admin_request(RaftAddLearnerRequest {
            user: "root".into(),
            node_id: 2,
            address: "127.0.0.1:1".into(),
        }))
        .await
        .expect("a learner at an unreachable address is accepted");

        svc.raft_remove_voter(admin_request(RaftRemoveVoterRequest {
            user: "root".into(),
            node_id: 2,
        }))
        .await
        .expect("a learner can be removed");
        svc.raft
            .raft
            .wait(Some(std::time::Duration::from_secs(5)))
            .metrics(
                |m| m.membership_config.membership().get_node(&2).is_none(),
                "learner 2 left the membership",
            )
            .await
            .unwrap();
        let members = svc
            .raft_membership(Request::new(RaftMembershipRequest {}))
            .await
            .unwrap()
            .into_inner();
        assert!(
            members.members.iter().all(|m| m.node_id != 2),
            "the learner is still listed: {:?}",
            members.members
        );

        let err = svc
            .raft_remove_voter(admin_request(RaftRemoveVoterRequest {
                user: "root".into(),
                node_id: 9,
            }))
            .await
            .expect_err("node 9 is in no membership");
        assert_eq!(err.code(), Code::NotFound);
        assert!(err.message().contains("not a member"), "{}", err.message());

        let err = svc
            .raft_remove_voter(admin_request(RaftRemoveVoterRequest {
                user: "root".into(),
                node_id: 1,
            }))
            .await
            .expect_err("the only voter cannot leave");
        assert_eq!(err.code(), Code::FailedPrecondition);
    }

    #[test]
    fn remove_quorum_ruling_needs_a_majority_before_and_after() {
        let set = |ids: &[u64]| {
            ids.iter()
                .copied()
                .collect::<std::collections::BTreeSet<u64>>()
        };
        let voters = set(&[1, 2, 3]);

        // Node 3 is down: removing it leaves {1, 2}, both up.
        assert!(remove_quorum_ruling(&voters, 3, &set(&[1, 2])).is_ok());

        // Node 3 is down: removing the live node 2 leaves {1, 3} with one voter up.
        let err = remove_quorum_ruling(&voters, 2, &set(&[1, 2])).unwrap_err();
        assert_eq!(err.code(), Code::FailedPrecondition);
        assert!(
            err.message().starts_with("voters 3 did not answer"),
            "{}",
            err.message()
        );

        // All up: any voter can go.
        assert!(remove_quorum_ruling(&voters, 2, &voters).is_ok());

        // Five voters, two down: each dead voter can go, one at a time.
        let five = set(&[1, 2, 3, 4, 5]);
        assert!(remove_quorum_ruling(&five, 4, &set(&[1, 2, 3])).is_ok());
        assert!(remove_quorum_ruling(&set(&[1, 2, 3, 5]), 5, &set(&[1, 2, 3])).is_ok());
        assert!(remove_quorum_ruling(&five, 3, &set(&[1, 2, 3])).is_err());

        // Two voters, the other down: the old configuration has no majority.
        assert!(remove_quorum_ruling(&set(&[1, 2]), 2, &set(&[1])).is_err());

        // The last voter is left to openraft, which refuses an empty membership.
        assert!(remove_quorum_ruling(&set(&[1]), 1, &set(&[1])).is_ok());
    }

    #[test]
    fn member_client_addr_covers_a_member_added_at_runtime() {
        let membership = openraft::Membership::<u64, BasicNode>::new(
            vec![[1, 4].into()],
            BTreeMap::from([
                (1, BasicNode::new("ctrl1:6821")),
                (4, BasicNode::new("10.0.0.4:6821")),
                (5, BasicNode::new("ctrl5")),
            ]),
        );

        assert_eq!(
            member_client_addr(&membership, 1).as_deref(),
            Some("ctrl1:6817")
        );
        assert_eq!(
            member_client_addr(&membership, 4).as_deref(),
            Some("10.0.0.4:6817")
        );
        assert_eq!(
            member_client_addr(&membership, 5).as_deref(),
            Some("ctrl5:6817")
        );
        assert_eq!(member_client_addr(&membership, 9), None);
    }

    #[test]
    fn remove_membership_change_follows_the_role_of_the_id() {
        use openraft::ChangeMembers;
        let membership = openraft::Membership::<u64, BasicNode>::new(
            vec![[1].into()],
            BTreeMap::from([
                (1, BasicNode::new("127.0.0.1:6821")),
                (2, BasicNode::new("127.0.0.1:7821")),
            ]),
        );

        let unknown = remove_membership_change(&membership, 9).unwrap_err();
        assert_eq!(unknown.code(), Code::NotFound);
        assert!(
            unknown.message().contains("node 9 is not a member"),
            "{}",
            unknown.message()
        );

        assert!(matches!(
            remove_membership_change(&membership, 1).unwrap(),
            ChangeMembers::RemoveVoters(ids) if ids == [1].into()
        ));
        assert!(matches!(
            remove_membership_change(&membership, 2).unwrap(),
            ChangeMembers::RemoveNodes(ids) if ids == [2].into()
        ));
    }

    #[test]
    fn promote_lag_ruling_admits_only_a_caught_up_learner() {
        let unknown = promote_lag_ruling(100, None, 10).unwrap_err();
        assert_eq!(unknown.code(), Code::FailedPrecondition);
        assert!(
            unknown.message().contains("has not replicated anything"),
            "{}",
            unknown.message()
        );

        let far_behind = promote_lag_ruling(100, Some(50), 10).unwrap_err();
        assert_eq!(far_behind.code(), Code::FailedPrecondition);
        assert!(
            far_behind.message().contains("50 entries behind"),
            "{}",
            far_behind.message()
        );
        assert!(
            far_behind.message().contains("threshold of 10"),
            "{}",
            far_behind.message()
        );

        assert!(promote_lag_ruling(100, Some(90), 10).is_ok());
        assert!(promote_lag_ruling(100, Some(100), 10).is_ok());
    }

    /// Only a voter that answers the probe lets a promote through.
    #[test]
    fn voter_probe_ruling_refuses_an_old_and_a_silent_voter() {
        use crate::raft::ProbeSupport;

        assert!(voter_probe_ruling(2, "ctrl2:6821", ProbeSupport::Supported).is_ok());

        let old = voter_probe_ruling(2, "ctrl2:6821", ProbeSupport::Unimplemented).unwrap_err();
        assert_eq!(old.code(), Code::FailedPrecondition);
        assert!(old.message().contains("predates"), "{}", old.message());

        let silent = voter_probe_ruling(3, "ctrl3:6821", ProbeSupport::Unreachable).unwrap_err();
        assert_eq!(silent.code(), Code::FailedPrecondition);
        assert!(
            silent.message().ends_with(
                "voter 3 at ctrl3:6821 did not answer; remove a dead voter before you promote"
            ),
            "{}",
            silent.message()
        );
    }

    /// An unresolvable name must deny rather than fall through to an allow.
    #[test]
    fn unresolvable_user_is_denied() {
        let err = operator_ruling(
            "ghost",
            "manage reservations",
            Err(spur_core::auth::AuthError::UnknownUser("ghost".into())),
        )
        .expect_err("an unresolvable user must be denied");
        assert_eq!(err.code(), Code::PermissionDenied);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn control_plane_mutation_allows_admin() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        register_plain_node(&svc, "node-a", 6820).await;

        // An admin identity passes the gate and the partition is actually created.
        svc.create_partition(admin_request(CreatePartitionRequest {
            name: "team-a".into(),
            nodes: "node-a".into(),
            ..Default::default()
        }))
        .await
        .expect("an admin caller may create a partition");

        assert!(
            svc.cluster
                .get_partitions()
                .iter()
                .any(|p| p.name == "team-a"),
            "the admin's partition must exist after the gated call succeeds"
        );

        // A structurally different RPC (token issuance) also passes the admin gate.
        let token_resp = svc
            .create_token(admin_request(CreateTokenRequest::default()))
            .await
            .expect("an admin caller may create a token");
        assert!(
            !token_resp.into_inner().token_id.is_empty(),
            "the admin's token must be issued"
        );
    }

    async fn partition_info(svc: &ControllerService, name: &str) -> PartitionInfo {
        svc.get_partitions(Request::new(GetPartitionsRequest { name: name.into() }))
            .await
            .unwrap()
            .into_inner()
            .partitions
            .into_iter()
            .find(|p| p.name == name)
            .unwrap()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn partition_resource_limits_round_trip_through_the_partition_api() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        svc.create_partition(admin_request(CreatePartitionRequest {
            name: "cpu".into(),
            nodes: "ALL".into(),
            max_cpus_per_node: Some(64),
            max_tres_per_node: [("mem".to_string(), 131_072), ("gres/gpu".to_string(), 0)].into(),
            max_mem_per_node: Some(65_536),
            def_mem_per_cpu: Some(1024),
            ..Default::default()
        }))
        .await
        .unwrap();

        let info = partition_info(&svc, "cpu").await;
        assert_eq!(info.max_cpus_per_node, Some(64));
        assert_eq!(
            info.max_tres_per_node,
            [
                ("cpu".to_string(), 64),
                ("mem".to_string(), 131_072),
                ("gres/gpu".to_string(), 0)
            ]
            .into()
        );
        assert_eq!(info.max_mem_per_node, Some(65_536));
        assert_eq!(info.def_mem_per_cpu, Some(1024));
        assert_eq!(info.max_mem_per_cpu, None);

        svc.update_partition(admin_request(UpdatePartitionRequest {
            name: "cpu".into(),
            max_cpus_per_node: Some(0),
            max_mem_per_node: Some(0),
            max_mem_per_cpu: Some(2048),
            def_mem_per_gpu: Some(8192),
            def_mem_per_cpu: Some(0),
            ..Default::default()
        }))
        .await
        .unwrap();
        let info = partition_info(&svc, "cpu").await;
        assert_eq!(info.max_cpus_per_node, None, "0 clears the cpu cap");
        assert!(info.max_tres_per_node.contains_key("mem"));
        assert_eq!(info.max_mem_per_node, None);
        assert_eq!(info.max_mem_per_cpu, Some(2048));
        assert_eq!(info.def_mem_per_cpu, None);
        assert_eq!(info.def_mem_per_gpu, Some(8192));

        svc.update_partition(admin_request(UpdatePartitionRequest {
            name: "cpu".into(),
            set_max_tres_per_node: true,
            ..Default::default()
        }))
        .await
        .unwrap();
        assert!(partition_info(&svc, "cpu")
            .await
            .max_tres_per_node
            .is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn partition_api_rejects_conflicting_or_invalid_limits() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        let alias_and_key = svc
            .create_partition(admin_request(CreatePartitionRequest {
                name: "cpu".into(),
                nodes: "ALL".into(),
                max_cpus_per_node: Some(8),
                max_tres_per_node: [("cpu".to_string(), 8)].into(),
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(alias_and_key.code(), Code::InvalidArgument);

        let both_max = svc
            .create_partition(admin_request(CreatePartitionRequest {
                name: "cpu".into(),
                nodes: "ALL".into(),
                max_mem_per_node: Some(1),
                max_mem_per_cpu: Some(1),
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(both_max.code(), Code::InvalidArgument);

        svc.create_partition(admin_request(CreatePartitionRequest {
            name: "cpu".into(),
            nodes: "ALL".into(),
            ..Default::default()
        }))
        .await
        .unwrap();
        let bad_key = svc
            .update_partition(admin_request(UpdatePartitionRequest {
                name: "cpu".into(),
                max_tres_per_node: [("disk".to_string(), 1)].into(),
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(bad_key.code(), Code::InvalidArgument);
        let conflict = svc
            .update_partition(admin_request(UpdatePartitionRequest {
                name: "cpu".into(),
                max_cpus_per_node: Some(4),
                max_tres_per_node: [("cpu".to_string(), 4)].into(),
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(conflict.code(), Code::InvalidArgument);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn partition_limit_fields_are_gated_like_every_other_partition_field() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        fn as_mallory<T>(inner: T) -> Request<T> {
            let mut r = Request::new(inner);
            r.extensions_mut().insert(viewer("mallory", false));
            r
        }
        svc.create_partition(admin_request(CreatePartitionRequest {
            name: "cpu".into(),
            nodes: "ALL".into(),
            max_cpus_per_node: Some(8),
            ..Default::default()
        }))
        .await
        .unwrap();
        let configured = partition_info(&svc, "cpu").await;

        let plain_create = CreatePartitionRequest {
            name: "pwn".into(),
            nodes: "ALL".into(),
            ..Default::default()
        };
        let capped_create = CreatePartitionRequest {
            max_cpus_per_node: Some(64),
            max_tres_per_node: [("mem".to_string(), 1)].into(),
            def_mem_per_cpu: Some(1),
            ..plain_create.clone()
        };
        let plain = svc
            .create_partition(as_mallory(plain_create))
            .await
            .unwrap_err();
        let capped = svc
            .create_partition(as_mallory(capped_create))
            .await
            .unwrap_err();
        assert_eq!(capped.code(), Code::PermissionDenied);
        assert_eq!(capped.message(), plain.message());

        let plain_update = UpdatePartitionRequest {
            name: "cpu".into(),
            priority_tier: Some(9),
            ..Default::default()
        };
        let capped_update = UpdatePartitionRequest {
            max_cpus_per_node: Some(64),
            max_tres_per_node: [("gres/gpu".to_string(), 8)].into(),
            set_max_tres_per_node: true,
            max_mem_per_node: Some(1),
            ..plain_update.clone()
        };
        let plain = svc
            .update_partition(as_mallory(plain_update))
            .await
            .unwrap_err();
        let capped = svc
            .update_partition(as_mallory(capped_update.clone()))
            .await
            .unwrap_err();
        assert_eq!(capped.code(), Code::PermissionDenied);
        assert_eq!(capped.message(), plain.message());

        assert!(svc.cluster.get_partitions().iter().all(|p| p.name != "pwn"));
        assert_eq!(partition_info(&svc, "cpu").await, configured);

        svc.update_partition(admin_request(capped_update))
            .await
            .expect("an admin may set the same fields");
        assert_eq!(
            partition_info(&svc, "cpu").await.max_cpus_per_node,
            Some(64)
        );
    }

    #[test]
    fn create_treats_a_zero_max_cpus_per_node_as_unset() {
        let limits = create_request_limits(&CreatePartitionRequest {
            name: "cpu".into(),
            max_cpus_per_node: Some(0),
            max_tres_per_node: [("mem".to_string(), 1024)].into(),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(
            limits.max_tres_per_node,
            [("mem".to_string(), 1024)].into(),
            "UNLIMITED (0) must not become a 0-CPU cap"
        );
    }

    #[test]
    fn create_keeps_an_explicit_zero_cpu_tres_entry() {
        let limits = create_request_limits(&CreatePartitionRequest {
            name: "nocpu".into(),
            max_cpus_per_node: Some(0),
            max_tres_per_node: [("cpu".to_string(), 0)].into(),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(limits.max_tres_per_node, [("cpu".to_string(), 0)].into());
    }

    #[test]
    fn partition_info_without_limits_encodes_no_new_fields() {
        use prost::encoding::{decode_key, skip_field, DecodeContext};
        use prost::Message;
        let info = partition_to_proto(&spur_core::partition::Partition {
            name: "plain".into(),
            ..Default::default()
        });
        let wire = info.encode_to_vec();
        let mut buf: &[u8] = &wire;
        let mut tags = Vec::new();
        while !buf.is_empty() {
            let (tag, wire_type) = decode_key(&mut buf).unwrap();
            skip_field(wire_type, tag, &mut buf, DecodeContext::default()).unwrap();
            tags.push(tag);
        }
        let limit_tags = 46..=52;
        assert!(
            !tags.iter().any(|tag| limit_tags.contains(tag)),
            "an older client must see the same bytes, got tags {tags:?}"
        );
        assert!(tags.contains(&1), "the name is still encoded: {tags:?}");
    }

    // --- register_agent relabeling gate ---
    //
    // A node re-registering with different labels reaches the same NodeLabelsUpdate WAL op as the
    // gated `update_node`, so it must be admin-gated too; first registration and an unchanged
    // re-registration must not be, so a node agent can still self-register with no identity.

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn register_agent_first_registration_needs_no_admin() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;

        svc.register_agent(Request::new(RegisterAgentRequest {
            hostname: "fresh-node".into(),
            address: "127.0.0.1".into(),
            labels: [("pool".to_string(), "a".to_string())].into(),
            ..Default::default()
        }))
        .await
        .expect("first registration must not require an admin identity");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn register_agent_relabel_of_existing_node_is_admin_gated() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        register_plain_node(&svc, "victim-node", 6821).await;

        let relabel = || RegisterAgentRequest {
            hostname: "victim-node".into(),
            address: "127.0.0.1".into(),
            labels: [("pool".to_string(), "stolen".to_string())].into(),
            ..Default::default()
        };

        let mut r = Request::new(relabel());
        r.extensions_mut().insert(viewer("mallory", false));
        let err = svc
            .register_agent(r)
            .await
            .expect_err("a non-admin caller must not be able to relabel an existing node");
        assert_eq!(err.code(), Code::PermissionDenied);
        assert!(
            svc.cluster
                .get_node("victim-node")
                .unwrap()
                .labels
                .is_empty(),
            "the rejected relabel must not have applied"
        );

        svc.register_agent(Request::new(RegisterAgentRequest {
            hostname: "victim-node".into(),
            address: "127.0.0.1".into(),
            labels: std::collections::HashMap::new(),
            ..Default::default()
        }))
        .await
        .expect("an unchanged re-registration must not be admin-gated");

        svc.register_agent(admin_request(relabel()))
            .await
            .expect("an admin caller may relabel an existing node");
        assert_eq!(
            svc.cluster.get_node("victim-node").unwrap().labels["pool"],
            "stolen"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn register_agent_unchanged_non_empty_labels_needs_no_admin() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        register_plain_node(&svc, "steady-node", 6822).await;

        let labels: std::collections::HashMap<String, String> =
            [("pool".to_string(), "prod".to_string())].into();
        svc.register_agent(admin_request(RegisterAgentRequest {
            hostname: "steady-node".into(),
            address: "127.0.0.1".into(),
            labels: labels.clone(),
            ..Default::default()
        }))
        .await
        .expect("an admin may set the initial labels");

        svc.register_agent(Request::new(RegisterAgentRequest {
            hostname: "steady-node".into(),
            address: "127.0.0.1".into(),
            labels,
            ..Default::default()
        }))
        .await
        .expect("re-registering with the same non-empty labels must not be admin-gated");
    }

    // The diff a non-admin's re-registration is checked against is read at write time, not decided
    // ahead of it — so a non-admin can't revert a relabel that lands between their read and write.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn register_agent_non_admin_cannot_revert_a_privileged_relabel() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;
        register_plain_node(&svc, "contended-node", 6823).await;

        svc.register_agent(admin_request(RegisterAgentRequest {
            hostname: "contended-node".into(),
            address: "127.0.0.1".into(),
            labels: [("pool".to_string(), "prod".to_string())].into(),
            ..Default::default()
        }))
        .await
        .expect("an admin may relabel the node");

        let mut r = Request::new(RegisterAgentRequest {
            hostname: "contended-node".into(),
            address: "127.0.0.1".into(),
            labels: std::collections::HashMap::new(),
            ..Default::default()
        });
        r.extensions_mut().insert(viewer("mallory", false));
        let err = svc
            .register_agent(r)
            .await
            .expect_err("a non-admin re-registration must not revert the privileged relabel");
        assert_eq!(err.code(), Code::PermissionDenied);
        assert_eq!(
            svc.cluster.get_node("contended-node").unwrap().labels["pool"],
            "prod",
            "the privileged relabel must survive the non-admin's attempt"
        );
    }

    // Runs the admin and non-admin relabel concurrently (not sequentially) so the gate's decision
    // is genuinely raced against the write, not just checked against an already-settled state.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn register_agent_concurrent_non_admin_relabel_never_wins() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = std::sync::Arc::new(test_service(&dir).await);
        register_plain_node(&svc, "racy-node", 6824).await;

        let admin_svc = svc.clone();
        let admin_task = tokio::spawn(async move {
            admin_svc
                .register_agent(admin_request(RegisterAgentRequest {
                    hostname: "racy-node".into(),
                    address: "127.0.0.1".into(),
                    labels: [("pool".to_string(), "prod".to_string())].into(),
                    ..Default::default()
                }))
                .await
        });

        let non_admin_svc = svc.clone();
        let non_admin_task = tokio::spawn(async move {
            let mut r = Request::new(RegisterAgentRequest {
                hostname: "racy-node".into(),
                address: "127.0.0.1".into(),
                labels: [("pool".to_string(), "hacked".to_string())].into(),
                ..Default::default()
            });
            r.extensions_mut().insert(viewer("mallory", false));
            non_admin_svc.register_agent(r).await
        });

        let (admin_result, non_admin_result) = tokio::join!(admin_task, non_admin_task);
        admin_result
            .unwrap()
            .expect("the admin's relabel must succeed regardless of scheduling order");
        let non_admin_err = non_admin_result
            .unwrap()
            .expect_err("the non-admin's concurrent relabel must never win the race");
        assert_eq!(non_admin_err.code(), Code::PermissionDenied);
        assert_eq!(
            svc.cluster.get_node("racy-node").unwrap().labels["pool"],
            "prod",
            "only the admin's labels may land, whichever task the scheduler ran first"
        );
    }

    /// `caller` is client-supplied, so a verified non-admin must not reach the
    /// k0s gate by asserting `root`. Every k0s RPC binds it from the identity.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn k0s_membership_rejects_a_spoofed_root_caller() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;

        let mut add = Request::new(spur_proto::proto::ClusterAddNodesRequest {
            caller: "root".into(), // spoofed on the wire
            ..Default::default()
        });
        add.extensions_mut().insert(viewer("mallory", false));
        assert_eq!(
            svc.cluster_add_nodes(add)
                .await
                .expect_err("a spoofed root caller must not add k0s nodes")
                .code(),
            Code::PermissionDenied
        );

        let mut remove = Request::new(spur_proto::proto::ClusterRemoveNodesRequest {
            caller: "root".into(),
            ..Default::default()
        });
        remove.extensions_mut().insert(viewer("mallory", false));
        assert_eq!(
            svc.cluster_remove_nodes(remove)
                .await
                .expect_err("a spoofed root caller must not remove k0s nodes")
                .code(),
            Code::PermissionDenied
        );
    }

    /// Draining and removing a node both take it out of service and evict
    /// running work, so neither may be reachable by a valid non-admin token.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn node_removal_and_drain_are_admin_only() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;

        let mut remove = Request::new(spur_proto::proto::DeregisterNodeRequest {
            name: "n1".into(),
            force: true,
            reason: "mallory".into(),
        });
        remove.extensions_mut().insert(viewer("mallory", false));
        assert_eq!(
            svc.deregister_node(remove)
                .await
                .expect_err("a non-admin must not remove a node")
                .code(),
            Code::PermissionDenied
        );

        let mut drain = Request::new(spur_proto::proto::DrainNodeRequest {
            name: "n1".into(),
            reason: "mallory".into(),
        });
        drain.extensions_mut().insert(viewer("mallory", false));
        assert_eq!(
            svc.drain_node(drain)
                .await
                .expect_err("a non-admin must not drain a node")
                .code(),
            Code::PermissionDenied
        );
    }

    /// `spurd` drains a node over an unauthenticated channel on launch failure,
    /// so the gate must keep admitting a caller with no identity.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unidentified_caller_still_passes_the_node_gates() {
        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;

        // NotFound means the request reached the body; PermissionDenied would
        // mean the gate turned an internal drain into a no-op.
        let drain = Request::new(spur_proto::proto::DrainNodeRequest {
            name: "n1".into(),
            reason: "launch failure".into(),
        });
        assert_eq!(
            svc.drain_node(drain).await.unwrap_err().code(),
            Code::NotFound
        );

        let remove = Request::new(spur_proto::proto::DeregisterNodeRequest {
            name: "n1".into(),
            force: false,
            reason: String::new(),
        });
        assert_eq!(
            svc.deregister_node(remove).await.unwrap_err().code(),
            Code::NotFound
        );
    }

    /// A refused mutation must still name what it targeted — "who tried to drain
    /// node07 and was denied" is exactly what the audit log is for.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_denied_node_action_is_annotated_before_the_gate() {
        use std::sync::Arc;

        let dir = tempfile::TempDir::new().unwrap();
        let svc = test_service(&dir).await;

        for (name, run) in [("DrainNode", 0), ("DeregisterNode", 1), ("UpdateNode", 2)] {
            let slot = Arc::new(crate::audit::AuditSlot::default());
            let err = match run {
                0 => {
                    let mut r = Request::new(spur_proto::proto::DrainNodeRequest {
                        name: "node07".into(),
                        reason: "dc cycle".into(),
                    });
                    r.extensions_mut().insert(viewer("mallory", false));
                    r.extensions_mut().insert(slot.clone());
                    svc.drain_node(r).await.unwrap_err()
                }
                1 => {
                    let mut r = Request::new(spur_proto::proto::DeregisterNodeRequest {
                        name: "node07".into(),
                        force: true,
                        reason: String::new(),
                    });
                    r.extensions_mut().insert(viewer("mallory", false));
                    r.extensions_mut().insert(slot.clone());
                    svc.deregister_node(r).await.unwrap_err()
                }
                _ => {
                    let mut r = Request::new(UpdateNodeRequest {
                        name: "node07".into(),
                        state: None,
                        reason: None,
                        labels: Default::default(),
                        remove_labels: Vec::new(),
                    });
                    r.extensions_mut().insert(viewer("mallory", false));
                    r.extensions_mut().insert(slot.clone());
                    svc.update_node(r).await.unwrap_err()
                }
            };

            assert_eq!(err.code(), Code::PermissionDenied, "{name}");
            let annotation = crate::audit::take_for_test(&slot)
                .unwrap_or_else(|| panic!("{name} must annotate before refusing"));
            assert_eq!(annotation.target, "node07", "{name}");
        }
    }

    // --- authoritative_user ---

    #[test]
    fn hiding_actors_keeps_the_requeue_kind_but_drops_the_names() {
        let mut info = JobInfo {
            suspended_by: "alice".into(),
            last_requeue: "Admin".into(),
            last_requeue_by: "ops".into(),
            ..Default::default()
        };
        hide_actors(&mut info);
        assert_eq!(info.suspended_by, "");
        assert_eq!(info.last_requeue, "Admin");
        assert_eq!(info.last_requeue_by, "");
    }

    #[test]
    fn authoritative_user_leaves_field_alone_when_no_identity() {
        let mut user = "alice".to_string();
        ControllerService::authoritative_user(&mut user, None);
        assert_eq!(user, "alice");
    }

    #[test]
    fn authoritative_user_overwrites_with_authenticated_user() {
        let mut user = "alice".to_string();
        let id = spur_core::auth::Identity {
            user: "bob".to_string(),
            uid: 1001,
            gid: 1001,
            is_admin: false,
            trusted_unix: false,
        };
        ControllerService::authoritative_user(&mut user, Some(&id));
        assert_eq!(user, "bob");
    }

    #[test]
    fn authoritative_user_fills_an_empty_field() {
        let mut user = String::new();
        let id = spur_core::auth::Identity {
            user: "carol".to_string(),
            uid: 1002,
            gid: 1002,
            is_admin: false,
            trusted_unix: false,
        };
        ControllerService::authoritative_user(&mut user, Some(&id));
        assert_eq!(user, "carol");
    }

    // --- assoc_mgr_user_filter (assoc-mgr read scoping) ---

    fn ident(user: &str) -> spur_core::auth::Identity {
        spur_core::auth::Identity {
            user: user.to_string(),
            uid: 1001,
            gid: 1001,
            is_admin: false,
            trusted_unix: false,
        }
    }

    #[test]
    fn assoc_mgr_user_filter_under_all_scope_honors_the_selector() {
        use spur_core::rbac::ReadScope;
        assert_eq!(assoc_mgr_user_filter(&ReadScope::All, ""), None);
        assert_eq!(
            assoc_mgr_user_filter(&ReadScope::All, "alice").as_deref(),
            Some("alice")
        );
    }

    #[test]
    fn assoc_mgr_user_filter_pins_a_scoped_caller_to_itself() {
        use spur_core::rbac::ReadScope;
        let scope = ReadScope::Caller("bob".into());
        assert_eq!(assoc_mgr_user_filter(&scope, "").as_deref(), Some("bob"));
        assert_eq!(
            assoc_mgr_user_filter(&scope, "alice").as_deref(),
            Some("bob")
        );
    }

    /// A request already carrying a forwarded envelope reached a non-leader: a
    /// stale leader view. It must not be forwarded on (which would mint a second
    /// envelope over the same body); the handler returns not-leader instead.
    #[test]
    fn an_already_forwarded_request_is_detected() {
        let mut req = Request::new(spur_proto::proto::DeregisterNodeRequest {
            name: "n1".into(),
            force: true,
            reason: "tampered".into(),
        });
        req.extensions_mut()
            .insert(spur_core::native_peer::ForwardedBinding {
                action: "/slurm.SlurmController/DeregisterNode".into(),
                request_digest: [0u8; 32],
            });
        assert!(ControllerService::is_already_forwarded(&req));

        let mut header_only = Request::new(spur_proto::proto::DeregisterNodeRequest::default());
        header_only
            .metadata_mut()
            .insert(FORWARDED_HEADER, "true".parse().unwrap());
        assert!(ControllerService::is_already_forwarded(&header_only));
    }

    #[test]
    fn assoc_mgr_wire_record_puts_an_association_per_job_cap_on_its_user() {
        use spur_core::accounting::{PerUserCaps, ScopeLimitUsage, TresRecord, UserLimitUsage};
        let usage = ScopeLimitUsage {
            scope: "tenant-a".into(),
            users: vec![UserLimitUsage {
                user: "alice".into(),
                caps: PerUserCaps {
                    max_tres_per_job: Some(TresRecord::parse("node=2").unwrap()),
                    ..Default::default()
                },
                ..Default::default()
            }],
            ..Default::default()
        };
        let record = assoc_mgr_to_proto(&usage, AssocMgrScope::Association);
        assert_eq!(record.users[0].max_tres_per_job, "node=2");
        assert_eq!(record.max_tres_per_job, "");
    }

    #[test]
    fn assoc_mgr_wire_record_keeps_unread_grp_wall_spend_apart_from_any_real_value() {
        use spur_core::accounting::INFINITE;
        assert_eq!(opt_consumed(None), INFINITE);
        assert_eq!(opt_consumed(Some(0)), 0);
        assert_eq!(opt_consumed(Some(u64::MAX)), INFINITE - 1);
    }

    /// A verified identity is always signed into an envelope, never quietly
    /// downgraded to an unsigned forward; anonymous and JWT callers preserve the
    /// Authorization header instead.
    #[test]
    fn forward_auth_signs_an_envelope_only_for_a_verified_identity() {
        let id = spur_core::auth::Identity {
            user: "alice".into(),
            uid: 1000,
            gid: 1000,
            is_admin: false,
            trusted_unix: true,
        };
        assert!(matches!(
            forward_auth_decision(true, Some(&id)),
            ForwardAuth::Envelope(_)
        ));
        assert!(matches!(
            forward_auth_decision(true, None),
            ForwardAuth::Preserve
        ));
        assert!(matches!(
            forward_auth_decision(false, Some(&id)),
            ForwardAuth::Preserve
        ));
        assert!(matches!(
            forward_auth_decision(false, None),
            ForwardAuth::Preserve
        ));
    }

    /// Ordinary client traffic carries no binding and is exactly what forwarding
    /// exists for, so it is not flagged as already-forwarded.
    #[test]
    fn a_first_hop_client_request_is_not_already_forwarded() {
        let mut req = Request::new(spur_proto::proto::DeregisterNodeRequest {
            name: "n1".into(),
            force: false,
            reason: String::new(),
        });
        req.extensions_mut().insert(spur_core::native_peer::RpcPath(
            "/slurm.SlurmController/DeregisterNode".into(),
        ));
        assert!(!ControllerService::is_already_forwarded(&req));
    }

    #[test]
    fn requested_node_state_keeps_an_unrecognized_value_verbatim() {
        assert_eq!(requested_node_state(None, None), None);
        assert_eq!(
            requested_node_state(Some(99), None).as_deref(),
            Some("invalid(99)")
        );
        let drain = spur_core::node::NodeState::Drain;
        assert_eq!(
            requested_node_state(Some(4), Some(drain)).as_deref(),
            Some(drain.display())
        );
    }

    // --- bind_spec_to_identity ---

    fn spec_for(user: &str, uid: u32, gid: u32) -> spur_core::job::JobSpec {
        spur_core::job::JobSpec {
            user: user.to_string(),
            uid,
            gid,
            ..Default::default()
        }
    }

    #[test]
    fn bind_spec_leaves_spec_alone_when_no_identity() {
        let mut spec = spec_for("alice", 9999, 9999);
        ControllerService::bind_spec_to_identity(&mut spec, None).unwrap();
        assert_eq!(spec.user, "alice");
        assert_eq!(spec.uid, 9999);
        assert_eq!(spec.gid, 9999);
    }

    #[test]
    fn bind_spec_overwrites_user_uid_gid_from_nss() {
        // Uses "root" — always present in /etc/passwd so NSS resolves it everywhere.
        let mut spec = spec_for("impersonated", 9999, 9999);
        let id = spur_core::auth::Identity {
            user: "root".to_string(),
            uid: 9999,
            gid: 9999,
            is_admin: true,
            trusted_unix: false,
        };
        ControllerService::bind_spec_to_identity(&mut spec, Some(&id)).unwrap();
        assert_eq!(spec.user, "root");
        // uid/gid must come from NSS, not from the wire spec or the token's uid field.
        assert_eq!(spec.uid, 0, "root's uid is 0 per NSS");
        assert_eq!(spec.gid, 0, "root's gid is 0 per NSS");
    }

    #[test]
    fn bind_spec_fails_closed_for_unknown_user() {
        let mut spec = spec_for("alice", 1000, 1000);
        let id = spur_core::auth::Identity {
            user: "this_user_does_not_exist_in_nss_7f3a".to_string(),
            uid: 0,
            gid: 0,
            is_admin: false,
            trusted_unix: false,
        };
        let err = ControllerService::bind_spec_to_identity(&mut spec, Some(&id)).unwrap_err();
        assert_eq!(
            err.code(),
            tonic::Code::FailedPrecondition,
            "unknown user must fail closed, not fall back to wire uid"
        );
        // Spec must not be partially mutated.
        assert_eq!(spec.user, "alice");
        assert_eq!(spec.uid, 1000);
    }

    #[test]
    fn bind_spec_uses_mint_uid_gid_without_nss() {
        let mut spec = spec_for("impersonated", 1, 1);
        let mut id = ident("this_user_does_not_exist_in_nss_7f3a");
        id.uid = 4242;
        id.gid = 4243;
        id.trusted_unix = true;
        ControllerService::bind_spec_to_identity(&mut spec, Some(&id)).unwrap();
        assert_eq!(spec.user, "this_user_does_not_exist_in_nss_7f3a");
        assert_eq!(spec.uid, 4242);
        assert_eq!(spec.gid, 4243);
    }
}
