// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Ties a Kubernetes cluster to the life of the job it belongs to.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use spur_core::job::{Job, JobId, JobSpec, JobState};
use spur_core::k0s::{K0sClusterState, K0sPhase, K8sJobCluster};
use spur_core::k8s_job::K8sJobSpec;
use spur_proto::proto::InstallK8sKubeconfigRequest;
use tracing::{debug, error, info, warn};

use crate::cluster::{ClusterManager, JobFilter};
use crate::cluster_k8s::{ClusterKey, JoinReport, ALLOCATION_REFUSED_PREFIX};
use crate::raft::RaftHandle;

const LIFECYCLE_INTERVAL: Duration = Duration::from_secs(5);
pub(crate) const KUBECONFIG_FETCH_TIMEOUT: Duration = Duration::from_secs(30);
const KUBECONFIG_INSTALL_TIMEOUT: Duration = Duration::from_secs(10);

/// How long past the provisioning timeout a cluster job's script is held at the agent's start
/// gate, so the controller's own timeout always fires first. Shared with config validation, which
/// keeps `k8s_provisioning_timeout_secs + START_GATE_SLACK_SECS` below the agent's cap.
pub(crate) use spur_core::config::START_GATE_SLACK_SECS;

const API_PORT: u16 = 6443;

/// Points a cluster job's script at its cluster. Replaces a user value of the same name.
pub(crate) fn apply_k8s_job_env(spec: &mut JobSpec, job_id: JobId, api_host: &str) {
    let Some(k8s) = &spec.k8s else {
        return;
    };
    let vars = [
        (
            "KUBECONFIG",
            spur_core::k8s_job::kubeconfig_path(job_id)
                .to_string_lossy()
                .into_owned(),
        ),
        ("SPUR_K8S_NAME", k8s.name.clone()),
        ("SPUR_K8S_API", api_endpoint(api_host)),
    ];
    for (key, value) in vars {
        spec.environment.insert(key.to_string(), value);
    }
}

/// The URL a cluster's API is reached at, as the script's `SPUR_K8S_API` and `JobInfo` report it.
pub(crate) fn api_endpoint(api_host: &str) -> String {
    format!("https://{}:{API_PORT}", bracketed(api_host))
}

fn bracketed(host: &str) -> String {
    if host.contains(':') {
        format!("[{host}]")
    } else {
        host.to_string()
    }
}

/// The address a cluster's API is reached at: the node as it registered, else its name. Both the
/// script's `SPUR_K8S_API` and the kubeconfig's `server:` come from this.
pub(crate) fn node_api_host(cluster: &ClusterManager, node: &str) -> String {
    cluster
        .get_node(node)
        .and_then(|n| n.address)
        .unwrap_or_else(|| node.to_string())
}

/// The API host of a job cluster: its first control-plane node's, empty before one is chosen.
pub(crate) fn cluster_api_host(cluster: &ClusterManager, record: &K8sJobCluster) -> String {
    first_node_api_host(cluster, &record.state.control_plane_nodes)
}

/// The API host the cluster will have once the job's `allocated_nodes` start it, chosen by the
/// same role plan the record is created from.
pub(crate) fn planned_api_host(
    cluster: &ClusterManager,
    spec: &K8sJobSpec,
    allocated_nodes: &[String],
) -> String {
    let (control_plane, _) = plan_roles(spec, allocated_nodes);
    first_node_api_host(cluster, &control_plane)
}

fn first_node_api_host(cluster: &ClusterManager, control_plane: &[String]) -> String {
    control_plane
        .first()
        .map(|name| node_api_host(cluster, name))
        .unwrap_or_default()
}

/// Seconds the agent holds a launched script at its start gate; 0 keeps the agent's default.
pub(crate) fn start_gate_timeout_for(spec: &JobSpec, provisioning_timeout_secs: u64) -> u32 {
    if spec.k8s.is_none() {
        return 0;
    }
    let secs = provisioning_timeout_secs.saturating_add(START_GATE_SLACK_SECS);
    u32::try_from(secs).unwrap_or(u32::MAX)
}

/// Control plane = the first `spec.control_plane` allocated nodes; members = every allocated node.
pub fn plan_roles(spec: &K8sJobSpec, allocated_nodes: &[String]) -> (Vec<String>, Vec<String>) {
    let control_plane = (spec.control_plane as usize).min(allocated_nodes.len());
    (
        allocated_nodes[..control_plane].to_vec(),
        allocated_nodes.to_vec(),
    )
}

#[derive(Debug, PartialEq, Eq)]
pub enum LaunchGate {
    Ready,
    Wait,
    Failed(String),
}

/// `start_errors`: each node's last recorded k0s start error. `joined`: member nodes that joined,
/// which for a worker or single node means its Kubernetes node is Ready, not only its k0s component.
pub fn launch_gate(
    members: &[String],
    joined: &HashSet<String>,
    waited: Duration,
    timeout: Duration,
    start_errors: &HashMap<String, String>,
) -> LaunchGate {
    let missing: Vec<String> = members
        .iter()
        .filter(|node| !joined.contains(*node))
        .map(|node| describe_missing(node, start_errors.get(node)))
        .collect();
    if missing.is_empty() {
        return LaunchGate::Ready;
    }
    if waited < timeout {
        return LaunchGate::Wait;
    }
    LaunchGate::Failed(format!(
        "Kubernetes cluster provisioning timed out after {}s; nodes that did not join: {}",
        waited.as_secs(),
        missing.join(", ")
    ))
}

/// Bound on a node's start error in the failure reason: the text comes from the agent's reply.
const START_ERROR_REASON_MAX_CHARS: usize = 200;

/// `node`, followed by the first line of its last start error, cut to `START_ERROR_REASON_MAX_CHARS`.
fn describe_missing(node: &str, start_error: Option<&String>) -> String {
    let Some(first_line) = start_error
        .and_then(|error| error.lines().next())
        .map(str::trim)
        .filter(|line| !line.is_empty())
    else {
        return node.to_string();
    };
    if first_line.chars().count() <= START_ERROR_REASON_MAX_CHARS {
        return format!("{node} ({first_line})");
    }
    let cut: String = first_line
        .chars()
        .take(START_ERROR_REASON_MAX_CHARS)
        .collect();
    format!("{node} ({cut}...)")
}

/// Why members that look up are still not part of the cluster, to append to the gate's failure.
pub(crate) fn join_detail(not_ready: &[(String, String)], list_error: Option<&str>) -> String {
    let mut detail = String::new();
    if !not_ready.is_empty() {
        let nodes: Vec<String> = not_ready
            .iter()
            .map(|(spur, kubernetes)| format!("{spur} (Kubernetes node {kubernetes})"))
            .collect();
        detail.push_str(&format!(
            "; k0s is active but the cluster's API does not list these nodes Ready: {}",
            nodes.join(", ")
        ));
    }
    if let Some(error) = list_error {
        let first_line = error.lines().next().unwrap_or_default();
        detail.push_str(&format!(
            "; the cluster's node list was unavailable: {first_line}"
        ));
    }
    detail
}

/// What makes two node-list failures the same one: the first line, without a leading timestamp,
/// since kubectl stderr can stamp every attempt differently.
pub(crate) fn list_error_key(error: &str) -> String {
    let first_line = error.lines().next().unwrap_or_default();
    let (code, message) = first_line.split_once(": ").unwrap_or(("", first_line));
    let mut rest = message.trim_start();
    while let Some((token, after)) = rest.split_once(' ') {
        if !is_timestamp_token(token) {
            break;
        }
        rest = after.trim_start();
    }
    format!("{code}: {rest}")
}

fn is_timestamp_token(token: &str) -> bool {
    let token = token.trim_matches(|c| c == '[' || c == ']');
    let is_clock_char =
        |c: char| c.is_ascii_digit() || matches!(c, '-' | ':' | '.' | '/' | 'T' | 'Z' | '+');
    if let Some(klog_date) = token.strip_prefix(['E', 'I', 'W', 'F']) {
        if klog_date.len() == 4 && klog_date.chars().all(|c| c.is_ascii_digit()) {
            return true;
        }
    }
    token.starts_with(|c: char| c.is_ascii_digit())
        && token.contains(['-', ':', '/'])
        && token.chars().all(is_clock_char)
}

/// Whether a node-list failure is worth a log line: only when `list_error_key` differs from the last
/// one logged, so a cluster stuck on one error logs it once. Records `current`.
pub(crate) fn should_log_list_error(last: &mut Option<String>, current: Option<&str>) -> bool {
    let key = current.map(list_error_key);
    let changed = *last != key;
    *last = key;
    changed && current.is_some()
}

/// Drops the log-once state of clusters that are no longer waiting for their nodes to join.
pub(crate) fn retain_awaiting<V>(errors: &mut HashMap<JobId, V>, awaiting: &BTreeSet<JobId>) {
    errors.retain(|job_id, _| awaiting.contains(job_id));
}

#[derive(Debug, PartialEq, Eq)]
pub enum Step {
    CreateRecord,
    AwaitJoin,
    TearDown,
    /// The job runs but its cluster is already gone.
    FailJob,
    Nothing,
}

/// What to do for one cluster job this tick. Decided from replicated state only. A cluster job
/// cannot be suspended, so the `Suspended` arm only guards against an unexpected state.
pub fn next_step(job: Option<&Job>, record: Option<&K8sJobCluster>) -> Step {
    if job.is_some_and(|j| j.spec.k8s.is_none()) {
        return Step::Nothing;
    }
    let state = job.map(|j| j.state);
    let running = state == Some(JobState::Running);
    let suspended = state == Some(JobState::Suspended);
    match (job, record) {
        (_, Some(r)) if r.state.phase == K0sPhase::Down && running => Step::FailJob,
        (_, Some(r)) if r.state.phase == K0sPhase::Down => Step::Nothing,
        (Some(_), _) if suspended => Step::Nothing,
        (Some(j), None) if running && j.allocated_nodes.is_empty() => Step::Nothing,
        (Some(_), None) if running => Step::CreateRecord,
        (Some(_), Some(r)) if running && r.script_released => Step::Nothing,
        (Some(_), Some(_)) if running => Step::AwaitJoin,
        (_, Some(_)) => Step::TearDown,
        (_, None) => Step::Nothing,
    }
}

const TORN_DOWN_REASON: &str = "its Kubernetes cluster was torn down";

const DEGRADED_REASON: &str =
    "Kubernetes cluster provisioning failed: the cluster degraded before every node joined";

/// A release that keeps failing must still end the job, or a cluster whose nodes all joined would
/// retry forever.
pub(crate) fn release_failure_verdict(
    waited: Duration,
    timeout: Duration,
    error: &str,
) -> Option<String> {
    (waited >= timeout).then(|| {
        format!(
            "Kubernetes cluster provisioning failed: every node joined but the cluster could \
             not be handed to the job ({error})"
        )
    })
}

/// Points a loopback `server:` at the control plane, since the kubeconfig is read on other nodes.
/// k0s writes the address it detected; anything routable is kept as it is.
pub(crate) fn reachable_kubeconfig(kubeconfig: &str, control_plane_host: &str) -> String {
    if control_plane_host.is_empty() {
        return kubeconfig.to_string();
    }
    kubeconfig
        .split_inclusive('\n')
        .map(|line| repoint_loopback_server(line, control_plane_host))
        .collect()
}

fn repoint_loopback_server(line: &str, host: &str) -> String {
    let trimmed = line.trim_start();
    let Some(value) = trimmed.strip_prefix("server:") else {
        return line.to_string();
    };
    let Some((scheme, rest)) = value.trim().split_once("://") else {
        return line.to_string();
    };
    let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    let (old_host, _) = split_authority(authority);
    if !is_loopback_host(old_host) {
        return line.to_string();
    }
    let indent = &line[..line.len() - trimmed.len()];
    let ending = if line.ends_with('\n') { "\n" } else { "" };
    let new_host = bracketed(host);
    format!("{indent}server: {scheme}://{new_host}:{API_PORT}{path}{ending}")
}

/// Splits `host[:port]` into the bare host and the `:port` suffix (empty if none).
fn split_authority(authority: &str) -> (&str, &str) {
    if let Some(bracketed) = authority.strip_prefix('[') {
        return match bracketed.split_once(']') {
            Some((host, port)) => (host, port),
            None => (authority, ""),
        };
    }
    match authority.rfind(':') {
        Some(i) => authority.split_at(i),
        None => (authority, ""),
    }
}

fn is_loopback_host(host: &str) -> bool {
    host == "localhost"
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback() || ip.is_unspecified())
}

/// The probes and actions a tick takes, so each row of the decision table is testable without a
/// network.
#[tonic::async_trait]
pub(crate) trait LifecycleOps: Send + Sync {
    /// Which member nodes have joined the cluster, and why the others have not.
    async fn joined(&self, record: &K8sJobCluster) -> JoinReport;
    /// Put the cluster's kubeconfig on every member. Idempotent.
    async fn install_kubeconfig(&self, job: &Job, record: &K8sJobCluster) -> anyhow::Result<()>;
    /// Let the held script go on every node.
    async fn start_script(&self, job: &Job) -> anyhow::Result<()>;
    /// Commit the end of the running job as failed with `reason`. `Ok(false)`: the job was no
    /// longer running, so nothing was committed.
    async fn fail(&self, job: &Job, reason: String) -> anyhow::Result<bool>;
    /// Stop the held launch on the agents.
    async fn cancel_launch(&self, job: &Job);
    /// The clusters still waiting for their nodes to join; anything remembered about others goes.
    fn retain_awaiting(&self, awaiting: &BTreeSet<JobId>);
}

pub(crate) async fn tick(
    cluster: &Arc<ClusterManager>,
    ops: &Arc<dyn LifecycleOps>,
    timeout: Duration,
    now: DateTime<Utc>,
) {
    let running = cluster.get_jobs(&JobFilter {
        states: &[JobState::Running],
        k8s_only: true,
        ..Default::default()
    });
    let mut ids: BTreeSet<JobId> = running.iter().map(|j| j.job_id).collect();
    ids.extend(cluster.k8s_job_clusters().iter().map(|r| r.job_id));

    let awaiting: BTreeSet<JobId> = ids
        .iter()
        .copied()
        .filter(|id| {
            let step = next_step(
                cluster.get_job(*id).as_ref(),
                cluster.k8s_job_cluster(*id).as_ref(),
            );
            step == Step::AwaitJoin
        })
        .collect();
    ops.retain_awaiting(&awaiting);

    // One task per cluster, so a slow node of one job does not delay the others within this tick;
    // the next tick still waits for the slowest.
    let mut tasks = tokio::task::JoinSet::new();
    for id in ids {
        tasks.spawn(drive(cluster.clone(), ops.clone(), id, timeout, now));
    }
    while let Some(joined) = tasks.join_next().await {
        if let Err(e) = joined {
            error!(error = %e, "cluster job lifecycle task failed");
        }
    }
}

async fn drive(
    cluster: Arc<ClusterManager>,
    ops: Arc<dyn LifecycleOps>,
    id: JobId,
    timeout: Duration,
    now: DateTime<Utc>,
) {
    let job = cluster.get_job(id);
    let record = cluster.k8s_job_cluster(id);
    match (next_step(job.as_ref(), record.as_ref()), job, record) {
        (Step::CreateRecord, Some(job), _) => create_record(&cluster, &job),
        (Step::TearDown, _, Some(record)) => tear_down(&cluster, &record),
        (Step::AwaitJoin, Some(job), Some(record)) => {
            await_join(&cluster, ops.as_ref(), &job, &record, timeout, now).await
        }
        (Step::FailJob, Some(job), _) => end_job(ops.as_ref(), &job, TORN_DOWN_REASON.into()).await,
        _ => {}
    }
}

fn create_record(cluster: &ClusterManager, job: &Job) {
    let Some(k8s) = &job.spec.k8s else {
        return;
    };
    let (control_plane_nodes, member_nodes) = plan_roles(k8s, &job.allocated_nodes);
    let record = K8sJobCluster {
        job_id: job.job_id,
        name: k8s.name.clone(),
        state: K0sClusterState {
            phase: K0sPhase::Provisioning,
            control_plane_node: None,
            control_plane_nodes,
            member_nodes,
            reset_requested: true,
        },
        script_released: false,
    };
    match cluster.set_k8s_job_cluster(&record) {
        Ok(()) => {
            info!(job_id = job.job_id, cluster = %record.name, "created the job's cluster record")
        }
        Err(e) => {
            warn!(job_id = job.job_id, error = %e, "could not create the job's cluster record")
        }
    }
}

fn tear_down(cluster: &ClusterManager, seen: &K8sJobCluster) {
    // Read again so the write carries the record as the reconcile loop last left it.
    let Some(mut record) = cluster.k8s_job_cluster(seen.job_id) else {
        return;
    };
    if record.state.phase == K0sPhase::Down {
        return;
    }
    record.state.phase = K0sPhase::Down;
    match cluster.set_k8s_job_cluster(&record) {
        Ok(()) => info!(
            job_id = record.job_id,
            "the job ended; tearing its cluster down"
        ),
        Err(e) => {
            warn!(job_id = record.job_id, error = %e, "could not mark the job's cluster down")
        }
    }
}

async fn await_join(
    cluster: &ClusterManager,
    ops: &dyn LifecycleOps,
    job: &Job,
    record: &K8sJobCluster,
    timeout: Duration,
    now: DateTime<Utc>,
) {
    if record.state.phase == K0sPhase::Degraded {
        end_job(ops, job, DEGRADED_REASON.to_string()).await;
        return;
    }
    let waited = waited_since_start(job, now);
    let start_errors: HashMap<String, String> = record
        .state
        .member_nodes
        .iter()
        .filter_map(|name| Some((name.clone(), cluster.get_node(name)?.k0s_last_error?)))
        .collect();
    if let Some(reason) = allocation_refusal(&record.state.member_nodes, &start_errors) {
        end_job(ops, job, reason).await;
        return;
    }
    let report = ops.joined(record).await;
    match launch_gate(
        &record.state.member_nodes,
        &report.joined,
        waited,
        timeout,
        &start_errors,
    ) {
        LaunchGate::Wait => {}
        LaunchGate::Failed(reason) => {
            let detail = join_detail(&report.not_ready, report.list_error.as_deref());
            end_job(ops, job, format!("{reason}{detail}")).await
        }
        LaunchGate::Ready => release(cluster, ops, job, record, waited, timeout).await,
    }
}

/// Why the cluster cannot start, when a member's agent refused its allocation as too small. That
/// refusal repeats on every start, so a job whose script is still held fails at once instead of
/// waiting out the provisioning timeout.
pub(crate) fn allocation_refusal(
    members: &[String],
    start_errors: &HashMap<String, String>,
) -> Option<String> {
    let detail = members.iter().find_map(|node| {
        start_errors
            .get(node)?
            .lines()
            .next()?
            .trim()
            .strip_prefix(ALLOCATION_REFUSED_PREFIX)
    })?;
    Some(format!("Kubernetes cluster cannot start: {detail}"))
}

/// The reason is committed before the agents are told, so a report of the cancelled launch cannot
/// end the job first and leave it without the reason.
async fn end_job(ops: &dyn LifecycleOps, job: &Job, reason: String) {
    match ops.fail(job, reason).await {
        Ok(true) => ops.cancel_launch(job).await,
        Ok(false) => debug!(
            job_id = job.job_id,
            "the job is no longer running; its launch is left alone"
        ),
        Err(e) => warn!(
            job_id = job.job_id,
            error = %e,
            "could not record why the cluster job failed; the launch is left alone until the next tick"
        ),
    }
}

fn waited_since_start(job: &Job, now: DateTime<Utc>) -> Duration {
    let waited = job
        .start_time
        .and_then(|started| (now - started).to_std().ok());
    if waited.is_none() {
        warn!(
            job_id = job.job_id,
            "the job has no usable start time, so its cluster wait counts as zero and cannot time out"
        );
    }
    waited.unwrap_or_default()
}

async fn release(
    cluster: &ClusterManager,
    ops: &dyn LifecycleOps,
    job: &Job,
    record: &K8sJobCluster,
    waited: Duration,
    timeout: Duration,
) {
    match hand_over(cluster, ops, job, record).await {
        Ok(HandOver::Released) => {}
        Ok(HandOver::JobEnded) => {
            debug!(
                job_id = job.job_id,
                "the job ended before its script was released"
            );
            return;
        }
        Err(e) => {
            warn!(job_id = job.job_id, error = %e, "could not hand the cluster to the job; will retry");
            if let Some(reason) = release_failure_verdict(waited, timeout, &e.to_string()) {
                end_job(ops, job, reason).await;
            }
            return;
        }
    }
    // Read again: the reconcile loop may have moved the phase while the release was under way.
    let Some(mut fresh) = cluster.k8s_job_cluster(job.job_id) else {
        return;
    };
    if fresh.state.phase == K0sPhase::Down {
        return;
    }
    fresh.script_released = true;
    if let Err(e) = cluster.set_k8s_job_cluster(&fresh) {
        warn!(job_id = job.job_id, error = %e, "could not record that the script was released");
    }
}

enum HandOver {
    Released,
    JobEnded,
}

/// Installs the kubeconfig, then lets the script go unless the job or its cluster changed while
/// the install ran: a script started against a dead cluster only fails later and slower.
async fn hand_over(
    cluster: &ClusterManager,
    ops: &dyn LifecycleOps,
    job: &Job,
    record: &K8sJobCluster,
) -> anyhow::Result<HandOver> {
    ops.install_kubeconfig(job, record).await?;
    let still_running = cluster
        .get_job(job.job_id)
        .is_some_and(|j| j.state == JobState::Running);
    if !still_running {
        return Ok(HandOver::JobEnded);
    }
    let cluster_usable = cluster
        .k8s_job_cluster(job.job_id)
        .is_some_and(|r| !matches!(r.state.phase, K0sPhase::Down | K0sPhase::Degraded));
    anyhow::ensure!(
        cluster_usable,
        "the cluster went down or degraded while the kubeconfig was installed"
    );
    ops.start_script(job).await?;
    Ok(HandOver::Released)
}

/// The real probes and actions: agent RPCs and the replicated job table.
pub(crate) struct LiveOps {
    cluster: Arc<ClusterManager>,
    /// The last node-list failure logged per cluster. Leader-local: a new leader logs it again.
    list_errors: std::sync::Mutex<HashMap<JobId, String>>,
}

impl LiveOps {
    pub(crate) fn new(cluster: Arc<ClusterManager>) -> Self {
        Self {
            cluster,
            list_errors: Default::default(),
        }
    }

    fn note_list_error(&self, job_id: JobId, error: Option<&str>) {
        let mut errors = self
            .list_errors
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut last = errors.remove(&job_id);
        if should_log_list_error(&mut last, error) {
            warn!(
                job_id,
                error = error.unwrap_or_default(),
                "could not list the cluster's Kubernetes nodes"
            );
        }
        if let Some(last) = last {
            errors.insert(job_id, last);
        }
    }

    async fn install_on_members(&self, job: &Job, record: &K8sJobCluster) -> anyhow::Result<()> {
        let fetched = tokio::time::timeout(
            KUBECONFIG_FETCH_TIMEOUT,
            crate::cluster_k8s::fetch_admin_kubeconfig(&self.cluster, ClusterKey::Job(job.job_id)),
        )
        .await
        .map_err(|_| anyhow::anyhow!("fetching the cluster's kubeconfig timed out"))??;
        let kubeconfig: Arc<str> =
            reachable_kubeconfig(&fetched, &self.control_plane_host(record)).into();

        let mut installs = tokio::task::JoinSet::new();
        for node in &record.state.member_nodes {
            let request = InstallK8sKubeconfigRequest {
                cluster_job_id: job.job_id,
                uid: job.spec.uid,
                gid: job.spec.gid,
                kubeconfig: kubeconfig.to_string(),
            };
            let endpoint = crate::cluster_k8s::agent_endpoint(&self.cluster, node);
            let node = node.clone();
            installs.spawn(async move {
                let result = install_on_node(endpoint, request).await;
                (node, result)
            });
        }
        let mut failures = Vec::new();
        while let Some(joined) = installs.join_next().await {
            match joined {
                Ok((_, Ok(()))) => {}
                Ok((node, Err(e))) => failures.push(format!("{node}: {e}")),
                Err(e) => failures.push(format!("install task failed: {e}")),
            }
        }
        if failures.is_empty() {
            return Ok(());
        }
        failures.sort();
        anyhow::bail!(
            "could not install the kubeconfig on {}",
            failures.join("; ")
        )
    }

    fn control_plane_host(&self, record: &K8sJobCluster) -> String {
        cluster_api_host(&self.cluster, record)
    }
}

async fn install_on_node(
    endpoint: Option<String>,
    request: InstallK8sKubeconfigRequest,
) -> anyhow::Result<()> {
    let endpoint = endpoint.ok_or_else(|| anyhow::anyhow!("no agent address"))?;
    let call = async {
        let mut client = crate::agent_client::connect(endpoint).await?;
        let response = client.install_k8s_kubeconfig(request).await?.into_inner();
        anyhow::ensure!(response.installed, "{}", response.message);
        Ok(())
    };
    tokio::time::timeout(KUBECONFIG_INSTALL_TIMEOUT, call)
        .await
        .map_err(|_| anyhow::anyhow!("timed out"))?
}

#[tonic::async_trait]
impl LifecycleOps for LiveOps {
    async fn joined(&self, record: &K8sJobCluster) -> JoinReport {
        let report = crate::cluster_k8s::joined_nodes(
            &self.cluster,
            record.job_id,
            &record.state.member_nodes,
        )
        .await;
        self.note_list_error(record.job_id, report.list_error.as_deref());
        report
    }

    async fn install_kubeconfig(&self, job: &Job, record: &K8sJobCluster) -> anyhow::Result<()> {
        self.install_on_members(job, record).await
    }

    async fn start_script(&self, job: &Job) -> anyhow::Result<()> {
        let released = crate::scheduler_loop::start_job_on_nodes(
            &self.cluster,
            job.job_id,
            job.run_attempt,
            &job.allocated_nodes,
        )
        .await;
        anyhow::ensure!(released, "could not release the script on every node");
        Ok(())
    }

    async fn fail(&self, job: &Job, reason: String) -> anyhow::Result<bool> {
        Ok(self.cluster.fail_cluster_job(job.job_id, reason)?)
    }

    fn retain_awaiting(&self, awaiting: &BTreeSet<JobId>) {
        let mut errors = self
            .list_errors
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        retain_awaiting(&mut errors, awaiting);
    }

    async fn cancel_launch(&self, job: &Job) {
        crate::scheduler_loop::cancel_job_on_nodes(
            &self.cluster,
            job.job_id,
            job.run_attempt,
            &job.allocated_nodes,
            0,
        )
        .await;
    }
}

/// A tick acts only once `caught_up` confirms this controller leads and has applied every committed
/// entry, since a restarted leader's snapshot state could end live jobs. Returns whether it ticked.
pub(crate) async fn tick_when_caught_up(
    caught_up: impl std::future::Future<Output = bool>,
    cluster: &Arc<ClusterManager>,
    ops: &Arc<dyn LifecycleOps>,
    timeout: Duration,
) -> bool {
    if !caught_up.await {
        return false;
    }
    tick(cluster, ops, timeout, Utc::now()).await;
    true
}

/// `ensure_leader` bounds its own wait, so a stuck apply costs one tick and cannot hang the loop.
pub async fn run(cluster: Arc<ClusterManager>, raft: Arc<RaftHandle>, timeout: Duration) {
    info!("cluster job lifecycle loop started");
    let ops: Arc<dyn LifecycleOps> = Arc::new(LiveOps::new(cluster.clone()));
    let mut interval = tokio::time::interval(LIFECYCLE_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        interval.tick().await;
        tick_when_caught_up(raft.ensure_leader(), &cluster, &ops, timeout).await;
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::collections::{BTreeSet, HashMap, HashSet};
    use std::sync::{Arc, Mutex};

    use spur_core::job::{JobId, JobSpec};
    use spur_core::k0s::K8sJobCluster;
    use spur_core::k8s_job::{K8sDistro, K8sJobSpec};
    use spur_core::resource::ResourceAllocations;

    use super::{Job, JoinReport, LifecycleOps};
    use crate::cluster::tests::wait_for;
    use crate::cluster::ClusterManager;

    type Hook = Box<dyn Fn() + Send + Sync>;

    /// Probes and actions scripted by the test; actions are recorded, not performed.
    pub(crate) struct FakeOps {
        joined: Mutex<HashSet<String>>,
        not_ready: Mutex<Vec<(String, String)>>,
        list_error: Mutex<Option<String>>,
        calls: Mutex<Vec<String>>,
        release_fails: Mutex<bool>,
        fail_commits: Mutex<bool>,
        fail_errors: Mutex<bool>,
        awaiting: Mutex<BTreeSet<JobId>>,
        after_install: Mutex<Option<Hook>>,
    }

    impl FakeOps {
        pub(crate) fn new(joined: &[&str]) -> Arc<Self> {
            Arc::new(Self {
                joined: Mutex::new(joined.iter().map(|n| n.to_string()).collect()),
                not_ready: Mutex::default(),
                list_error: Mutex::default(),
                calls: Mutex::default(),
                release_fails: Mutex::default(),
                fail_commits: Mutex::new(true),
                fail_errors: Mutex::default(),
                awaiting: Mutex::default(),
                after_install: Mutex::default(),
            })
        }

        pub(crate) fn join(&self, node: &str) {
            self.joined.lock().unwrap().insert(node.to_string());
        }

        /// What the next probe reports about members that are up but have not joined.
        pub(crate) fn report_unjoined(&self, not_ready: &[(&str, &str)], list_error: Option<&str>) {
            *self.not_ready.lock().unwrap() = not_ready
                .iter()
                .map(|(spur, kubernetes)| (spur.to_string(), kubernetes.to_string()))
                .collect();
            *self.list_error.lock().unwrap() = list_error.map(str::to_string);
        }

        pub(crate) fn fail_release(&self, fails: bool) {
            *self.release_fails.lock().unwrap() = fails;
        }

        /// Whether `fail` finds the job still running and so commits.
        pub(crate) fn commit_failures(&self, commits: bool) {
            *self.fail_commits.lock().unwrap() = commits;
        }

        /// Whether `fail` errors, as when the proposal cannot be committed.
        pub(crate) fn error_on_failure(&self, errors: bool) {
            *self.fail_errors.lock().unwrap() = errors;
        }

        /// Runs once the kubeconfig is installed, to change the world before the script starts.
        pub(crate) fn after_install(&self, hook: impl Fn() + Send + Sync + 'static) {
            *self.after_install.lock().unwrap() = Some(Box::new(hook));
        }

        /// The clusters the last tick reported as still waiting to join.
        pub(crate) fn awaiting(&self) -> BTreeSet<JobId> {
            self.awaiting.lock().unwrap().clone()
        }

        pub(crate) fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    #[tonic::async_trait]
    impl LifecycleOps for FakeOps {
        async fn joined(&self, _record: &K8sJobCluster) -> JoinReport {
            JoinReport {
                joined: self.joined.lock().unwrap().clone(),
                not_ready: self.not_ready.lock().unwrap().clone(),
                list_error: self.list_error.lock().unwrap().clone(),
            }
        }

        async fn install_kubeconfig(
            &self,
            _job: &Job,
            _record: &K8sJobCluster,
        ) -> anyhow::Result<()> {
            self.calls.lock().unwrap().push("install".into());
            if *self.release_fails.lock().unwrap() {
                anyhow::bail!("scripted release failure");
            }
            if let Some(hook) = self.after_install.lock().unwrap().as_ref() {
                hook();
            }
            Ok(())
        }

        async fn start_script(&self, _job: &Job) -> anyhow::Result<()> {
            self.calls.lock().unwrap().push("start".into());
            Ok(())
        }

        async fn fail(&self, _job: &Job, reason: String) -> anyhow::Result<bool> {
            self.calls.lock().unwrap().push(format!("fail: {reason}"));
            if *self.fail_errors.lock().unwrap() {
                anyhow::bail!("scripted propose failure");
            }
            Ok(*self.fail_commits.lock().unwrap())
        }

        async fn cancel_launch(&self, _job: &Job) {
            self.calls.lock().unwrap().push("cancel".into());
        }

        fn retain_awaiting(&self, awaiting: &BTreeSet<JobId>) {
            *self.awaiting.lock().unwrap() = awaiting.clone();
        }
    }

    pub(crate) fn cluster_job_spec(name: &str, control_plane: u32, num_nodes: u32) -> JobSpec {
        JobSpec {
            name: name.into(),
            user: "olga".into(),
            num_nodes,
            num_tasks: num_nodes,
            cpus_per_task: 1,
            exclusive: true,
            work_dir: "/tmp".into(),
            k8s: Some(K8sJobSpec {
                name: name.into(),
                distro: K8sDistro::K0s,
                control_plane,
                submit_grant_unverifiable: false,
            }),
            ..Default::default()
        }
    }

    pub(crate) fn start(cm: &ClusterManager, id: JobId, nodes: &[&str]) {
        let per_node: HashMap<String, ResourceAllocations> = nodes
            .iter()
            .map(|n| (n.to_string(), ResourceAllocations::with_scalar(1, 0)))
            .collect();
        let total = ResourceAllocations::with_scalar(nodes.len() as u32, 0);
        let names = nodes.iter().map(|n| n.to_string()).collect();
        cm.start_job(id, names, total, per_node).unwrap();
        wait_for("job running", || {
            cm.get_job(id)
                .is_some_and(|j| j.state == spur_core::job::JobState::Running)
        });
    }

    /// Submits a cluster job named `job-a` and starts it on `nodes`.
    pub(crate) fn running_cluster_job(
        cm: &ClusterManager,
        nodes: &[&str],
        control_plane: u32,
    ) -> JobId {
        let spec = cluster_job_spec("job-a", control_plane, nodes.len() as u32);
        let id = cm.submit_job(spec).unwrap().job_id;
        wait_for("job applied", || cm.get_job(id).is_some());
        start(cm, id, nodes);
        id
    }
}
#[cfg(test)]
mod tests {
    use super::test_support::{cluster_job_spec, running_cluster_job, start, FakeOps};
    use super::*;

    #[test]
    fn only_an_allocation_refusal_on_a_member_ends_the_job_early() {
        let errors = |pairs: &[(&str, &str)]| -> HashMap<String, String> {
            pairs
                .iter()
                .map(|(n, e)| (n.to_string(), e.to_string()))
                .collect()
        };
        let members = names(&["a", "b"]);
        assert_eq!(
            allocation_refusal(
                &members,
                &errors(&[(
                    "b",
                    "allocation too small: node b: 512 MiB is too small\nmore"
                )])
            ),
            Some("Kubernetes cluster cannot start: node b: 512 MiB is too small".to_string())
        );
        assert_eq!(
            allocation_refusal(&members, &errors(&[("a", "start failed: boom")])),
            None
        );
        assert_eq!(
            allocation_refusal(
                &members,
                &errors(&[("x", "allocation too small: node x: no")])
            ),
            None,
            "only members count"
        );
    }
    use spur_core::k8s_job::{K8sDistro, K8sJobSpec};

    fn cluster_spec(name: &str) -> JobSpec {
        JobSpec {
            k8s: Some(K8sJobSpec {
                name: name.into(),
                distro: K8sDistro::K0s,
                control_plane: 1,
                submit_grant_unverifiable: false,
            }),
            ..Default::default()
        }
    }

    #[test]
    fn k8s_job_env_sets_the_three_variables() {
        let mut spec = cluster_spec("dev");
        apply_k8s_job_env(&mut spec, 42, "10.0.0.5");
        assert_eq!(
            spec.environment["KUBECONFIG"],
            "/run/spur/k8s/42/kubeconfig"
        );
        assert_eq!(spec.environment["SPUR_K8S_NAME"], "dev");
        assert_eq!(spec.environment["SPUR_K8S_API"], "https://10.0.0.5:6443");
        assert_eq!(spec.environment.len(), 3);
    }

    #[test]
    fn k8s_job_env_overrides_a_user_value() {
        let mut spec = cluster_spec("dev");
        spec.environment
            .insert("KUBECONFIG".into(), "/tmp/mine".into());
        spec.environment.insert("KEEP".into(), "1".into());
        apply_k8s_job_env(&mut spec, 7, "n1");
        assert_eq!(spec.environment["KUBECONFIG"], "/run/spur/k8s/7/kubeconfig");
        assert_eq!(spec.environment["KEEP"], "1");
    }

    #[test]
    fn k8s_job_env_brackets_an_ipv6_address() {
        let mut spec = cluster_spec("dev");
        apply_k8s_job_env(&mut spec, 7, "fd00::5");
        assert_eq!(spec.environment["SPUR_K8S_API"], "https://[fd00::5]:6443");
    }

    #[test]
    fn k8s_job_env_leaves_an_ordinary_job_alone() {
        let mut spec = JobSpec::default();
        apply_k8s_job_env(&mut spec, 7, "n1");
        assert!(spec.environment.is_empty());
    }

    #[test]
    fn start_gate_timeout_for_a_cluster_job_adds_the_slack() {
        assert_eq!(start_gate_timeout_for(&cluster_spec("dev"), 600), 720);
    }

    #[test]
    fn start_gate_timeout_for_an_ordinary_job_is_zero() {
        assert_eq!(start_gate_timeout_for(&JobSpec::default(), 600), 0);
    }

    #[test]
    fn start_gate_timeout_for_saturates() {
        assert_eq!(
            start_gate_timeout_for(&cluster_spec("dev"), u64::MAX),
            u32::MAX
        );
    }

    fn names(v: &[&str]) -> Vec<String> {
        v.iter().map(|n| n.to_string()).collect()
    }

    #[test]
    fn plan_roles_takes_first_nodes_as_control_plane() {
        let spec = cluster_job_spec("dev", 3, 5).k8s.unwrap();
        let (cp, members) = plan_roles(&spec, &names(&["a", "b", "c", "d", "e"]));
        assert_eq!(cp, names(&["a", "b", "c"]));
        assert_eq!(members, names(&["a", "b", "c", "d", "e"]));
    }

    #[test]
    fn plan_roles_single_node() {
        let spec = cluster_job_spec("dev", 1, 1).k8s.unwrap();
        let (cp, members) = plan_roles(&spec, &names(&["a"]));
        assert_eq!(cp, names(&["a"]));
        assert_eq!(members, names(&["a"]));
    }

    #[test]
    fn plan_roles_never_exceeds_the_allocation() {
        let spec = cluster_job_spec("dev", 3, 3).k8s.unwrap();
        let (cp, members) = plan_roles(&spec, &names(&["a", "b"]));
        assert_eq!(cp, names(&["a", "b"]));
        assert_eq!(members.len(), 2);
    }

    fn set(v: &[&str]) -> HashSet<String> {
        v.iter().map(|n| n.to_string()).collect()
    }

    const MINUTE: Duration = Duration::from_secs(60);

    #[test]
    fn launch_gate_waits_for_every_member() {
        let members = names(&["a", "b", "c"]);
        assert_eq!(
            launch_gate(
                &members,
                &set(&["a", "b"]),
                MINUTE,
                10 * MINUTE,
                &HashMap::new()
            ),
            LaunchGate::Wait
        );
        assert_eq!(
            launch_gate(
                &members,
                &set(&[]),
                Duration::ZERO,
                10 * MINUTE,
                &HashMap::new()
            ),
            LaunchGate::Wait
        );
    }

    #[test]
    fn launch_gate_is_ready_when_all_members_joined() {
        let members = names(&["a", "b"]);
        assert_eq!(
            launch_gate(
                &members,
                &set(&["a", "b", "x"]),
                MINUTE,
                10 * MINUTE,
                &HashMap::new()
            ),
            LaunchGate::Ready
        );
    }

    #[test]
    fn launch_gate_fails_after_timeout() {
        let members = names(&["a", "b", "c"]);
        let LaunchGate::Failed(reason) = launch_gate(
            &members,
            &set(&["a"]),
            10 * MINUTE,
            10 * MINUTE,
            &HashMap::new(),
        ) else {
            panic!("expected a failure");
        };
        assert!(
            reason.contains("Kubernetes cluster provisioning"),
            "{reason}"
        );
        assert!(reason.contains("b, c"), "{reason}");
        assert!(!reason.contains("a,"), "{reason}");
    }

    fn failure_for(members: &[&str], errors: &[(&str, &str)]) -> String {
        let errors: HashMap<String, String> = errors
            .iter()
            .map(|(n, e)| (n.to_string(), e.to_string()))
            .collect();
        match launch_gate(
            &names(members),
            &set(&[]),
            10 * MINUTE,
            10 * MINUTE,
            &errors,
        ) {
            LaunchGate::Failed(reason) => reason,
            other => panic!("expected a failure, got {other:?}"),
        }
    }

    #[test]
    fn the_failure_reason_carries_a_nodes_last_start_error() {
        let reason = failure_for(
            &["a", "b"],
            &[(
                "b",
                "start failed: Permission denied (os error 13)\nsecond line",
            )],
        );
        assert!(
            reason.ends_with("a, b (start failed: Permission denied (os error 13))"),
            "{reason}"
        );
    }

    #[test]
    fn a_long_start_error_is_truncated_in_the_failure_reason() {
        let long = "x".repeat(5000);
        let reason = failure_for(&["a"], &[("a", &long)]);
        assert!(reason.len() < 600, "{}", reason.len());
        assert!(reason.contains("a (xxx"), "{reason}");
        assert!(reason.ends_with("...)"), "{reason}");
    }

    #[test]
    fn nodes_without_a_recorded_error_are_listed_as_before() {
        let reason = failure_for(&["a", "b", "c"], &[("c", "boom")]);
        assert!(
            reason.ends_with("nodes that did not join: a, b, c (boom)"),
            "{reason}"
        );
        assert!(reason.contains("a, b, c"), "{reason}");
        let plain = failure_for(&["a", "b"], &[]);
        assert!(plain.ends_with("nodes that did not join: a, b"), "{plain}");
    }

    #[test]
    fn the_failure_names_workers_that_are_up_but_not_ready() {
        let detail = join_detail(&[("node1".into(), "vm-a".into())], None);
        assert!(
            detail.contains("does not list these nodes Ready"),
            "{detail}"
        );
        assert!(detail.contains("node1 (Kubernetes node vm-a)"), "{detail}");
        assert!(!detail.contains("unavailable"), "{detail}");
    }

    #[test]
    fn the_failure_carries_the_last_node_list_error() {
        let detail = join_detail(&[], Some("Unavailable: connection refused"));
        assert!(
            detail.contains("node list was unavailable: Unavailable: connection refused"),
            "{detail}"
        );
        assert_eq!(join_detail(&[], None), "");
    }

    #[test]
    fn the_failure_keeps_only_the_first_line_of_the_node_list_error() {
        let detail = join_detail(&[], Some("Unknown: first\nsecond\nthird"));
        assert!(detail.ends_with("unavailable: Unknown: first"), "{detail}");
    }

    #[test]
    fn list_errors_that_differ_only_by_a_timestamp_are_logged_once() {
        let mut last = None;
        let at = |stamp: &str| format!("Unknown: {stamp} error: connection refused\nmore");
        assert!(should_log_list_error(
            &mut last,
            Some(&at("2026-12-03T12:00:00Z"))
        ));
        assert!(!should_log_list_error(
            &mut last,
            Some(&at("2026-12-03T12:00:05Z"))
        ));
        assert!(!should_log_list_error(
            &mut last,
            Some(&at("E1203 12:00:09.123456"))
        ));
        assert!(should_log_list_error(
            &mut last,
            Some("Unavailable: error: connection refused")
        ));
        assert_eq!(
            list_error_key("Unknown: 12:00:01 refused"),
            list_error_key("Unknown: 12:00:02 refused")
        );
        assert_ne!(
            list_error_key("Unknown: 12 apples"),
            list_error_key("Unknown: 13 apples"),
            "a number that is not a timestamp stays part of the message"
        );
    }

    #[test]
    fn log_once_state_is_dropped_for_clusters_not_awaiting_a_join() {
        let mut errors: HashMap<JobId, &str> = [(1, "a"), (2, "b"), (3, "c")].into();
        retain_awaiting(&mut errors, &BTreeSet::from([2]));
        assert_eq!(errors, HashMap::from([(2, "b")]));
    }

    #[test]
    fn a_node_list_error_is_logged_once_until_it_changes() {
        let mut last = None;
        assert!(should_log_list_error(&mut last, Some("refused")));
        assert!(!should_log_list_error(&mut last, Some("refused")));
        assert!(should_log_list_error(&mut last, Some("timed out")));
        assert!(!should_log_list_error(&mut last, None));
        assert!(
            should_log_list_error(&mut last, Some("timed out")),
            "a recovery in between makes the same error news again"
        );
    }

    #[test]
    fn launch_gate_is_ready_even_after_the_timeout_when_all_joined() {
        let members = names(&["a"]);
        assert_eq!(
            launch_gate(
                &members,
                &set(&["a"]),
                20 * MINUTE,
                10 * MINUTE,
                &HashMap::new()
            ),
            LaunchGate::Ready
        );
    }

    fn job_in(state: JobState, nodes: &[&str]) -> Job {
        let mut job = Job::new(7, cluster_job_spec("dev", 1, nodes.len().max(1) as u32));
        job.state = state;
        job.allocated_nodes = names(nodes);
        job
    }

    fn record(phase: K0sPhase, released: bool) -> K8sJobCluster {
        K8sJobCluster {
            job_id: 7,
            name: "dev".into(),
            state: K0sClusterState {
                phase,
                control_plane_node: None,
                control_plane_nodes: names(&["a"]),
                member_nodes: names(&["a", "b"]),
                reset_requested: true,
            },
            script_released: released,
        }
    }

    #[test]
    fn next_step_creates_the_record_for_a_running_job() {
        let job = job_in(JobState::Running, &["a", "b"]);
        assert_eq!(next_step(Some(&job), None), Step::CreateRecord);
    }

    #[test]
    fn next_step_waits_for_a_running_job_with_no_nodes() {
        let job = job_in(JobState::Running, &[]);
        assert_eq!(next_step(Some(&job), None), Step::Nothing);
    }

    #[test]
    fn next_step_awaits_the_join_before_release() {
        let job = job_in(JobState::Running, &["a", "b"]);
        for phase in [K0sPhase::Provisioning, K0sPhase::Ready, K0sPhase::Degraded] {
            assert_eq!(
                next_step(Some(&job), Some(&record(phase, false))),
                Step::AwaitJoin,
                "{phase:?}"
            );
        }
    }

    #[test]
    fn next_step_is_nothing_once_released() {
        let job = job_in(JobState::Running, &["a", "b"]);
        for phase in [K0sPhase::Provisioning, K0sPhase::Ready, K0sPhase::Degraded] {
            assert_eq!(
                next_step(Some(&job), Some(&record(phase, true))),
                Step::Nothing,
                "{phase:?}"
            );
        }
    }

    #[test]
    fn next_step_tears_down_when_the_job_has_ended_in_any_way() {
        for state in [
            JobState::Completed,
            JobState::Failed,
            JobState::Cancelled,
            JobState::Timeout,
            JobState::NodeFail,
            JobState::Completing,
            JobState::Pending,
        ] {
            let job = job_in(state, &["a", "b"]);
            for phase in [K0sPhase::Provisioning, K0sPhase::Ready, K0sPhase::Degraded] {
                assert_eq!(
                    next_step(Some(&job), Some(&record(phase, true))),
                    Step::TearDown,
                    "{state:?} {phase:?}"
                );
            }
        }
    }

    #[test]
    fn next_step_tears_down_for_a_job_that_no_longer_exists() {
        assert_eq!(
            next_step(None, Some(&record(K0sPhase::Ready, false))),
            Step::TearDown
        );
    }

    #[test]
    fn next_step_leaves_a_down_record_to_the_reconcile_loop() {
        let rec = record(K0sPhase::Down, false);
        for job in [None, Some(job_in(JobState::Completed, &["a"]))] {
            assert_eq!(next_step(job.as_ref(), Some(&rec)), Step::Nothing);
        }
    }

    #[test]
    fn next_step_fails_a_running_job_whose_cluster_is_down() {
        let job = job_in(JobState::Running, &["a"]);
        for released in [false, true] {
            assert_eq!(
                next_step(Some(&job), Some(&record(K0sPhase::Down, released))),
                Step::FailJob
            );
        }
    }

    #[test]
    fn next_step_keeps_the_cluster_of_a_suspended_job() {
        let job = job_in(JobState::Suspended, &["a", "b"]);
        for phase in [
            K0sPhase::Provisioning,
            K0sPhase::Ready,
            K0sPhase::Degraded,
            K0sPhase::Down,
        ] {
            for released in [false, true] {
                assert_eq!(
                    next_step(Some(&job), Some(&record(phase, released))),
                    Step::Nothing,
                    "{phase:?} {released}"
                );
            }
        }
        assert_eq!(next_step(Some(&job), None), Step::Nothing);

        let mut ordinary = job_in(JobState::Suspended, &["a"]);
        ordinary.spec.k8s = None;
        assert_eq!(next_step(Some(&ordinary), None), Step::Nothing);
    }

    #[test]
    fn next_step_ignores_a_job_that_never_ran() {
        let job = job_in(JobState::Pending, &[]);
        assert_eq!(next_step(Some(&job), None), Step::Nothing);
        assert_eq!(next_step(None, None), Step::Nothing);
    }

    #[test]
    fn next_step_ignores_an_ordinary_job() {
        let mut job = job_in(JobState::Running, &["a"]);
        job.spec.k8s = None;
        assert_eq!(next_step(Some(&job), None), Step::Nothing);
    }

    #[test]
    fn a_loopback_server_is_pointed_at_the_control_plane() {
        let cfg = "clusters:\n- cluster:\n    server: https://127.0.0.1:6443\n  name: k0s\n";
        let out = reachable_kubeconfig(cfg, "10.0.0.5");
        assert!(out.contains("    server: https://10.0.0.5:6443\n"), "{out}");
        let out = reachable_kubeconfig(&cfg.replace("127.0.0.1", "localhost"), "fd00::5");
        assert!(out.contains("server: https://[fd00::5]:6443"), "{out}");
        let out = reachable_kubeconfig(&cfg.replace("127.0.0.1", "[::1]"), "10.0.0.5");
        assert!(out.contains("server: https://10.0.0.5:6443"), "{out}");
    }

    #[test]
    fn a_routable_server_is_left_alone() {
        let cfg = "clusters:\n- cluster:\n    server: https://10.9.9.9:6443\n  name: k0s\n";
        assert_eq!(reachable_kubeconfig(cfg, "10.0.0.5"), cfg);
    }

    #[test]
    fn a_release_that_keeps_failing_ends_in_a_failure_once_the_wait_is_over() {
        assert_eq!(release_failure_verdict(MINUTE, 10 * MINUTE, "boom"), None);
        let reason = release_failure_verdict(10 * MINUTE, 10 * MINUTE, "boom").unwrap();
        assert!(
            reason.contains("Kubernetes cluster provisioning"),
            "{reason}"
        );
        assert!(reason.contains("boom"), "{reason}");
    }

    #[test]
    fn a_failed_job_shows_the_reason_in_its_state() {
        let mut job = job_in(JobState::Failed, &["a"]);
        job.launch_failure_detail = Some("Kubernetes cluster provisioning timed out".into());
        assert_eq!(
            job.state_reason(),
            "Kubernetes cluster provisioning timed out"
        );
    }

    mod live {
        use super::*;
        use spur_core::k0s::K0sPhase;
        use spur_core::wal::WalOperation;
        use tempfile::TempDir;

        use crate::cluster::tests::{register_node, test_cluster_with_cluster_jobs, wait_for};
        use crate::raft::StateMachineApply;

        const TIMEOUT: Duration = Duration::from_secs(600);

        async fn cluster_with(nodes: &[&str]) -> (TempDir, Arc<ClusterManager>) {
            let dir = TempDir::new().unwrap();
            let cm = test_cluster_with_cluster_jobs(&dir).await;
            for name in nodes {
                register_node(&cm, name, 4, 8000);
            }
            (dir, cm)
        }

        fn ops(fake: &Arc<FakeOps>) -> Arc<dyn LifecycleOps> {
            fake.clone()
        }

        async fn tick_now(cm: &Arc<ClusterManager>, fake: &Arc<FakeOps>) {
            tick(cm, &ops(fake), TIMEOUT, Utc::now()).await;
        }

        async fn tick_at(cm: &Arc<ClusterManager>, fake: &Arc<FakeOps>, now: DateTime<Utc>) {
            tick(cm, &ops(fake), TIMEOUT, now).await;
        }

        fn wait_record(
            cm: &ClusterManager,
            id: JobId,
            label: &str,
            f: impl Fn(&K8sJobCluster) -> bool,
        ) {
            wait_for(label, || cm.k8s_job_cluster(id).is_some_and(|r| f(&r)));
        }

        async fn three_node_job() -> (TempDir, Arc<ClusterManager>, JobId) {
            let (dir, cm) = cluster_with(&["n1", "n2", "n3"]).await;
            let id = running_cluster_job(&cm, &["n1", "n2", "n3"], 1);
            (dir, cm, id)
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn job_start_creates_cluster_record() {
            let (_dir, cm, id) = three_node_job().await;
            let fake = FakeOps::new(&[]);
            tick_now(&cm, &fake).await;

            wait_for("record created", || cm.k8s_job_cluster(id).is_some());
            let rec = cm.k8s_job_cluster(id).unwrap();
            assert_eq!(rec.name, "job-a");
            assert_eq!(rec.state.phase, K0sPhase::Provisioning);
            assert_eq!(rec.state.control_plane_nodes, names(&["n1"]));
            assert_eq!(rec.state.member_nodes, names(&["n1", "n2", "n3"]));
            assert!(rec.state.reset_requested);
            assert!(!rec.script_released);
            assert!(fake.calls().is_empty());
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn the_lifecycle_tick_waits_for_the_applied_state() {
            let (_dir, cm, id) = three_node_job().await;
            let fake = FakeOps::new(&[]);

            let ticked = tick_when_caught_up(async { false }, &cm, &ops(&fake), TIMEOUT).await;
            assert!(!ticked);
            assert!(
                cm.k8s_job_cluster(id).is_none(),
                "a stale view must not act"
            );

            let ticked = tick_when_caught_up(async { true }, &cm, &ops(&fake), TIMEOUT).await;
            assert!(ticked);
            wait_for("record created", || cm.k8s_job_cluster(id).is_some());
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn only_a_cluster_waiting_to_join_is_reported_as_awaiting() {
            let (_dir, cm, id) = three_node_job().await;
            let fake = FakeOps::new(&["n1", "n2", "n3"]);
            tick_now(&cm, &fake).await;
            wait_for("record created", || cm.k8s_job_cluster(id).is_some());
            assert!(fake.awaiting().is_empty(), "no record yet");

            tick_now(&cm, &fake).await;
            assert_eq!(fake.awaiting(), BTreeSet::from([id]));

            let mut record = cm.k8s_job_cluster(id).unwrap();
            record.script_released = true;
            cm.set_k8s_job_cluster(&record).unwrap();
            tick_now(&cm, &fake).await;
            assert!(fake.awaiting().is_empty(), "released");
        }

        const REFUSAL: &str = "allocation too small: node n2: the memory allocation of 512 MiB is too small for a Kubernetes worker node; it needs more than 768 MiB";

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_refused_allocation_fails_the_job_and_cancels_its_held_launch() {
            let (_dir, cm, id) = three_node_job().await;
            let fake = FakeOps::new(&["n1"]);
            tick_now(&cm, &fake).await;
            wait_for("record created", || cm.k8s_job_cluster(id).is_some());
            cm.set_node_k0s_error("n2", Some(REFUSAL.into())).unwrap();
            wait_for("refusal recorded", || {
                cm.get_node("n2")
                    .is_some_and(|n| n.k0s_last_error.is_some())
            });

            tick_now(&cm, &fake).await;

            assert_eq!(
                fake.calls(),
                [
                    "fail: Kubernetes cluster cannot start: node n2: the memory allocation of 512 MiB is too small for a Kubernetes worker node; it needs more than 768 MiB".to_string(),
                    "cancel".to_string(),
                ]
            );
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_refusal_of_a_released_cluster_does_not_fail_the_job() {
            let (_dir, cm, id) = three_node_job().await;
            let fake = FakeOps::new(&["n1", "n2", "n3"]);
            tick_now(&cm, &fake).await;
            wait_for("record created", || cm.k8s_job_cluster(id).is_some());
            let mut record = cm.k8s_job_cluster(id).unwrap();
            record.script_released = true;
            cm.set_k8s_job_cluster(&record).unwrap();
            cm.set_node_k0s_error("n2", Some(REFUSAL.into())).unwrap();
            wait_for("refusal recorded", || {
                cm.get_node("n2")
                    .is_some_and(|n| n.k0s_last_error.is_some())
            });

            tick_now(&cm, &fake).await;

            assert!(fake.calls().is_empty(), "{:?}", fake.calls());
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn failing_an_already_failed_cluster_job_proposes_nothing() {
            let (_dir, cm, id) = three_node_job().await;
            assert!(cm.fail_cluster_job(id, "first".into()).unwrap());
            wait_for("job failed", || {
                cm.get_job(id)
                    .is_some_and(|j| j.state == spur_core::job::JobState::Failed)
            });
            assert!(!cm.fail_cluster_job(id, "second".into()).unwrap());
            assert_eq!(
                cm.get_job(id).unwrap().launch_failure_detail.as_deref(),
                Some("first")
            );
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_second_tick_does_not_recreate_the_record() {
            let (_dir, cm, id) = three_node_job().await;
            let fake = FakeOps::new(&[]);
            tick_now(&cm, &fake).await;
            wait_for("record created", || cm.k8s_job_cluster(id).is_some());
            let mut ready = cm.k8s_job_cluster(id).unwrap();
            ready.state.phase = K0sPhase::Ready;
            cm.set_k8s_job_cluster(&ready).unwrap();
            wait_record(&cm, id, "ready", |r| r.state.phase == K0sPhase::Ready);

            tick_now(&cm, &fake).await;
            assert_eq!(cm.k8s_job_cluster(id).unwrap().state.phase, K0sPhase::Ready);
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn script_is_not_released_until_every_member_joined() {
            let (_dir, cm, id) = three_node_job().await;
            let fake = FakeOps::new(&["n1", "n2"]);
            tick_now(&cm, &fake).await;
            wait_for("record created", || cm.k8s_job_cluster(id).is_some());

            tick_now(&cm, &fake).await;
            assert!(fake.calls().is_empty(), "{:?}", fake.calls());
            assert!(!cm.k8s_job_cluster(id).unwrap().script_released);

            fake.join("n3");
            tick_now(&cm, &fake).await;
            assert_eq!(fake.calls(), ["install", "start"]);
            wait_record(&cm, id, "released", |r| r.script_released);
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_failed_release_is_retried_on_the_next_tick() {
            let (_dir, cm, id) = three_node_job().await;
            let fake = FakeOps::new(&["n1", "n2", "n3"]);
            tick_now(&cm, &fake).await;
            wait_for("record created", || cm.k8s_job_cluster(id).is_some());

            fake.fail_release(true);
            tick_now(&cm, &fake).await;
            assert_eq!(fake.calls(), ["install"]);
            assert!(!cm.k8s_job_cluster(id).unwrap().script_released);

            fake.fail_release(false);
            tick_now(&cm, &fake).await;
            assert_eq!(fake.calls(), ["install", "install", "start"]);
            wait_record(&cm, id, "released", |r| r.script_released);
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_release_that_never_succeeds_fails_the_job_after_the_timeout() {
            let (_dir, cm, id) = three_node_job().await;
            let fake = FakeOps::new(&["n1", "n2", "n3"]);
            fake.fail_release(true);
            tick_now(&cm, &fake).await;
            wait_for("record created", || cm.k8s_job_cluster(id).is_some());

            let late = cm.get_job(id).unwrap().start_time.unwrap()
                + chrono::Duration::from_std(TIMEOUT).unwrap()
                + chrono::Duration::seconds(1);
            tick_at(&cm, &fake, late).await;
            let calls = fake.calls();
            assert_eq!(calls.len(), 3, "{calls:?}");
            assert!(calls[1].starts_with("fail: "), "{calls:?}");
            assert!(calls[1].contains("Kubernetes cluster provisioning"));
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn provisioning_timeout_fails_the_job() {
            let (_dir, cm, id) = three_node_job().await;
            let fake = FakeOps::new(&["n1"]);
            tick_now(&cm, &fake).await;
            wait_for("record created", || cm.k8s_job_cluster(id).is_some());

            let late = cm.get_job(id).unwrap().start_time.unwrap()
                + chrono::Duration::from_std(TIMEOUT).unwrap()
                + chrono::Duration::seconds(1);
            tick_at(&cm, &fake, late).await;

            let calls = fake.calls();
            assert_eq!(calls.len(), 2, "{calls:?}");
            assert!(calls[0].starts_with("fail: "), "{calls:?}");
            assert!(calls[0].contains("Kubernetes cluster provisioning"));
            assert!(calls[0].contains("n2, n3"), "{calls:?}");
            assert!(!cm.k8s_job_cluster(id).unwrap().script_released);
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn the_timeout_names_the_nodes_it_looked_for_and_the_list_error() {
            let (_dir, cm, id) = three_node_job().await;
            let fake = FakeOps::new(&["n1"]);
            fake.report_unjoined(&[("n2", "vm-b")], Some("Unavailable: kubectl failed"));
            tick_now(&cm, &fake).await;
            wait_for("record created", || cm.k8s_job_cluster(id).is_some());

            let late = cm.get_job(id).unwrap().start_time.unwrap()
                + chrono::Duration::from_std(TIMEOUT).unwrap()
                + chrono::Duration::seconds(1);
            tick_at(&cm, &fake, late).await;

            let calls = fake.calls();
            assert!(calls[0].contains("n2 (Kubernetes node vm-b)"), "{calls:?}");
            assert!(
                calls[0].contains("Unavailable: kubectl failed"),
                "{calls:?}"
            );
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_new_leader_does_not_release_twice() {
            let (_dir, cm, id) = three_node_job().await;
            let mut rec = record(K0sPhase::Provisioning, true);
            rec.job_id = id;
            rec.name = "job-a".into();
            rec.state.control_plane_nodes = names(&["n1"]);
            rec.state.member_nodes = names(&["n1", "n2", "n3"]);
            cm.set_k8s_job_cluster(&rec).unwrap();
            wait_for("record applied", || cm.k8s_job_cluster(id).is_some());

            let fake = FakeOps::new(&["n1", "n2", "n3"]);
            tick_now(&cm, &fake).await;
            tick_now(&cm, &fake).await;
            assert!(fake.calls().is_empty(), "{:?}", fake.calls());
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_degraded_cluster_fails_the_job_before_release() {
            let (_dir, cm, id) = three_node_job().await;
            let fake = FakeOps::new(&["n1", "n2", "n3"]);
            tick_now(&cm, &fake).await;
            wait_for("record created", || cm.k8s_job_cluster(id).is_some());
            let mut degraded = cm.k8s_job_cluster(id).unwrap();
            degraded.state.phase = K0sPhase::Degraded;
            cm.set_k8s_job_cluster(&degraded).unwrap();
            wait_record(&cm, id, "degraded", |r| r.state.phase == K0sPhase::Degraded);

            tick_now(&cm, &fake).await;
            let calls = fake.calls();
            assert_eq!(calls.len(), 2, "{calls:?}");
            assert!(calls[0].starts_with("fail: "), "{calls:?}");
            assert!(calls[0].contains("degraded"), "{calls:?}");
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn fail_commits_the_reason_before_cancelling() {
            let (_dir, cm, id) = three_node_job().await;
            let fake = FakeOps::new(&["n1"]);
            tick_now(&cm, &fake).await;
            wait_for("record created", || cm.k8s_job_cluster(id).is_some());

            let late = cm.get_job(id).unwrap().start_time.unwrap()
                + chrono::Duration::from_std(TIMEOUT).unwrap()
                + chrono::Duration::seconds(1);
            tick_at(&cm, &fake, late).await;

            let calls = fake.calls();
            assert_eq!(calls.len(), 2, "{calls:?}");
            assert!(calls[0].starts_with("fail: "), "{calls:?}");
            assert_eq!(calls[1], "cancel");
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_job_that_ended_before_the_failure_committed_is_not_cancelled() {
            let (_dir, cm, id) = three_node_job().await;
            let fake = FakeOps::new(&["n1"]);
            fake.commit_failures(false);
            tick_now(&cm, &fake).await;
            wait_for("record created", || cm.k8s_job_cluster(id).is_some());

            let late = cm.get_job(id).unwrap().start_time.unwrap()
                + chrono::Duration::from_std(TIMEOUT).unwrap()
                + chrono::Duration::seconds(1);
            tick_at(&cm, &fake, late).await;

            let calls = fake.calls();
            assert_eq!(calls.len(), 1, "{calls:?}");
            assert!(calls[0].starts_with("fail: "), "{calls:?}");
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_failure_that_cannot_be_committed_is_retried_without_cancelling() {
            let (_dir, cm, id) = three_node_job().await;
            let fake = FakeOps::new(&["n1"]);
            fake.error_on_failure(true);
            tick_now(&cm, &fake).await;
            wait_for("record created", || cm.k8s_job_cluster(id).is_some());

            let late = cm.get_job(id).unwrap().start_time.unwrap()
                + chrono::Duration::from_std(TIMEOUT).unwrap()
                + chrono::Duration::seconds(1);
            tick_at(&cm, &fake, late).await;
            let calls = fake.calls();
            assert_eq!(calls.len(), 1, "{calls:?}");
            assert!(calls[0].starts_with("fail: "), "{calls:?}");

            fake.error_on_failure(false);
            tick_at(&cm, &fake, late).await;
            let calls = fake.calls();
            assert_eq!(calls.len(), 3, "{calls:?}");
            assert!(calls[1].starts_with("fail: "), "{calls:?}");
            assert_eq!(calls[2], "cancel");
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_running_job_whose_cluster_is_down_is_failed() {
            let (_dir, cm, id) = three_node_job().await;
            let fake = FakeOps::new(&[]);
            tick_now(&cm, &fake).await;
            wait_for("record created", || cm.k8s_job_cluster(id).is_some());
            let mut down = cm.k8s_job_cluster(id).unwrap();
            down.state.phase = K0sPhase::Down;
            cm.set_k8s_job_cluster(&down).unwrap();
            wait_record(&cm, id, "down", |r| r.state.phase == K0sPhase::Down);

            tick_now(&cm, &fake).await;
            assert_eq!(
                fake.calls(),
                ["fail: its Kubernetes cluster was torn down", "cancel"]
            );
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_suspended_job_keeps_its_cluster_across_ticks() {
            let (_dir, cm, id) = three_node_job().await;
            let fake = FakeOps::new(&[]);
            tick_now(&cm, &fake).await;
            wait_for("record created", || cm.k8s_job_cluster(id).is_some());
            // The refusal lives in the public suspend paths; this is the state an old
            // WAL entry or a bypass would leave behind.
            cm.apply_operation(&WalOperation::JobSuspend {
                job_id: id,
                at: Utc::now(),
                preempted_by: None,
                preempt_qos: None,
                by: None,
            });
            assert_eq!(cm.get_job(id).unwrap().state, JobState::Suspended);

            tick_now(&cm, &fake).await;
            tick_now(&cm, &fake).await;
            assert_ne!(cm.k8s_job_cluster(id).unwrap().state.phase, K0sPhase::Down);
            assert!(fake.calls().is_empty(), "{:?}", fake.calls());
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn the_script_is_not_started_when_the_job_ends_during_the_install() {
            let (_dir, cm, id) = three_node_job().await;
            let fake = FakeOps::new(&["n1", "n2", "n3"]);
            tick_now(&cm, &fake).await;
            wait_for("record created", || cm.k8s_job_cluster(id).is_some());

            let ender = cm.clone();
            fake.after_install(move || {
                ender.cancel_job_as_system(id).unwrap();
                wait_for("job ended", || {
                    ender
                        .get_job(id)
                        .is_some_and(|j| j.state != JobState::Running)
                });
            });
            tick_now(&cm, &fake).await;
            assert_eq!(fake.calls(), ["install"]);
            assert!(!cm.k8s_job_cluster(id).unwrap().script_released);
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn the_script_is_not_started_when_the_cluster_degrades_during_the_install() {
            let (_dir, cm, id) = three_node_job().await;
            let fake = FakeOps::new(&["n1", "n2", "n3"]);
            tick_now(&cm, &fake).await;
            wait_for("record created", || cm.k8s_job_cluster(id).is_some());

            let degrader = cm.clone();
            fake.after_install(move || {
                let mut record = degrader.k8s_job_cluster(id).unwrap();
                record.state.phase = K0sPhase::Degraded;
                degrader.set_k8s_job_cluster(&record).unwrap();
                wait_for("degraded", || {
                    degrader
                        .k8s_job_cluster(id)
                        .is_some_and(|r| r.state.phase == K0sPhase::Degraded)
                });
            });
            tick_now(&cm, &fake).await;
            assert_eq!(fake.calls(), ["install"]);
            assert!(!cm.k8s_job_cluster(id).unwrap().script_released);
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn an_ordinary_job_is_ignored_by_the_lifecycle_loop() {
            let (_dir, cm) = cluster_with(&["n1"]).await;
            let mut spec = cluster_job_spec("plain", 1, 1);
            spec.k8s = None;
            let id = cm.submit_job(spec).unwrap().job_id;
            wait_for("job applied", || cm.get_job(id).is_some());
            start(&cm, id, &["n1"]);

            let fake = FakeOps::new(&["n1"]);
            tick_now(&cm, &fake).await;
            assert!(cm.k8s_job_clusters().is_empty());
            assert!(fake.calls().is_empty());
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_job_that_vanished_still_gets_its_cluster_torn_down() {
            let (_dir, cm) = cluster_with(&[]).await;
            let mut rec = record(K0sPhase::Provisioning, true);
            rec.job_id = 99;
            let mut snapshot: serde_json::Value =
                serde_json::from_slice(&cm.snapshot_state().unwrap()).unwrap();
            snapshot["k8s_job_clusters"] = serde_json::to_value([&rec]).unwrap();
            cm.restore_from_snapshot(&serde_json::to_vec(&snapshot).unwrap())
                .unwrap();
            assert!(cm.get_job(99).is_none());
            assert!(cm.k8s_job_cluster(99).is_some());

            let fake = FakeOps::new(&[]);
            tick_now(&cm, &fake).await;
            wait_for("record down", || {
                cm.k8s_job_cluster(99)
                    .is_some_and(|r| r.state.phase == K0sPhase::Down)
            });
            let down = cm.k8s_job_cluster(99).unwrap();
            assert!(down.state.reset_requested);
            assert!(down.script_released, "sticky across the teardown write");
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_cancelled_job_marks_its_record_down_once() {
            let (_dir, cm, id) = three_node_job().await;
            let fake = FakeOps::new(&[]);
            tick_now(&cm, &fake).await;
            wait_for("record created", || cm.k8s_job_cluster(id).is_some());
            cm.cancel_job_as_system(id).unwrap();

            tick_now(&cm, &fake).await;
            wait_record(&cm, id, "down", |r| r.state.phase == K0sPhase::Down);
            assert!(cm.k8s_job_cluster(id).unwrap().state.reset_requested);
            assert!(fake.calls().is_empty());
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn the_live_failure_ends_the_job_failed_with_the_reason() {
            let (_dir, cm, id) = three_node_job().await;
            let live = LiveOps::new(cm.clone());
            let job = cm.get_job(id).unwrap();
            live.fail(&job, "Kubernetes cluster provisioning timed out".into())
                .await
                .expect("the job was running");

            wait_for("job failed", || {
                cm.get_job(id).is_some_and(|j| j.state == JobState::Failed)
            });
            let failed = cm.get_job(id).unwrap();
            assert_eq!(
                failed.state_reason(),
                "Kubernetes cluster provisioning timed out"
            );
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn node_loss_ends_job_and_tears_down() {
            let (_dir, cm, id) = three_node_job().await;
            let fake = FakeOps::new(&[]);
            tick_now(&cm, &fake).await;
            wait_for("record created", || cm.k8s_job_cluster(id).is_some());

            cm.mark_node_down("n2", Some("lost".into())).unwrap();
            wait_for("job ended", || {
                cm.get_job(id).is_some_and(|j| j.state != JobState::Running)
            });
            tick_now(&cm, &fake).await;
            wait_record(&cm, id, "down", |r| r.state.phase == K0sPhase::Down);
        }
    }
}
