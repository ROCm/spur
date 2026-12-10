// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Native k0s cluster controller (leader-gated).
//!
//! Distinct from `crate::cluster` (the raft-backed `ClusterManager` state machine): this drives
//! the SPUR-managed k0s cluster — role selection, IP/CIDR allocation, and the
//! per-node `SlurmAgent` StartClusterComponent/StopClusterComponent fan-out — all
//! gated on Raft leadership. Phase transitions go through `ClusterManager::set_k0s_phase`
//! (WAL-replicated) so a leadership change mid-provision is safe.

use std::collections::{HashMap, HashSet, VecDeque};
use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Context;
use tracing::{info, warn};

use spur_core::job::{JobId, JobState};
use spur_core::k0s::{K0sClusterState, K0sPhase, K0sRole, K8sJobCluster};
use spur_net::address::AddressPool;
use spur_net::mesh::{MeshMembership, MeshNode};
use spur_proto::proto::slurm_agent_client::SlurmAgentClient;
use spur_proto::proto::{
    ClusterNodeStatus, CreateK0sJoinTokenRequest, DeleteK8sNodeRequest, DrainK8sNodeRequest,
    GetClusterComponentStatusRequest, GetKubeconfigRequest, K8sNodeCondition, ListK8sNodesRequest,
    StartClusterComponentRequest, StopClusterComponentRequest,
};

use crate::cluster::ClusterManager;
use crate::raft::RaftHandle;

/// Per-agent RPC dial timeout.
const AGENT_TIMEOUT: Duration = Duration::from_secs(5);

/// How long the controller waits for a control-plane agent to list the cluster's nodes. The agent
/// bounds its own kubectl at 10s, so its error reaches the controller before this wait ends.
const LIST_NODES_WAIT: Duration = Duration::from_secs(15);

const RECONCILE_INTERVAL: Duration = Duration::from_secs(30);

/// Network CIDRs the reconcile loop needs (from `[network]` + `[cluster]` config).
#[derive(Clone, Debug)]
pub struct ClusterNetworking {
    /// Whether the WireGuard mesh is enabled (network.wg_enabled). Independent of `[cluster].enabled`:
    /// a k0s cluster can run without the mesh, in which case the reconcile skips reading peer
    /// endpoints from `wg` (nothing to advertise, and `wg show` would just error every tick).
    pub wg_enabled: bool,
    /// WireGuard mesh CIDR (network.wg_cidr) — node mesh IPs are allocated from here.
    pub mesh_cidr: String,
    /// WireGuard interface name (network.wg_interface) — the controller reads its peer endpoints
    /// from this to re-advertise worker↔worker underlay endpoints in the mesh membership.
    pub mesh_interface: String,
    /// Pod CIDR (cluster.pod_cidr) — per-node /24s are carved from here.
    pub pod_cidr: String,
    /// Service CIDR (cluster.service_cidr) — for the generated k0s config.
    pub service_cidr: String,
    /// CNI MTU (cluster.cni_mtu) — emitted into the generated Calico config.
    pub cni_mtu: u16,
    /// CNI mode (cluster.cni): "kuberouter" (default) or "calico" (adds mesh-native config + node-ip).
    pub cni: String,
    /// Operator-pinned control-plane node (cluster.control_plane_node), if any.
    pub control_plane_node: Option<String>,
    /// How long a k8s (k0s) node may stay non-`active` during provisioning before the loop
    /// marks the cluster `degraded` (cluster.k8s_provisioning_timeout_secs).
    pub provisioning_timeout: Duration,
    /// Kubelet image-pull settings (cluster.serialize_image_pulls / max_parallel_image_pulls).
    pub kubelet_pulls: spur_core::k0s::KubeletPullConfig,
}

impl ClusterNetworking {
    /// `cluster` gives the values it fixed at startup; the rest come from `config`.
    pub fn from_config(
        config: &spur_core::config::SlurmConfig,
        cluster: &crate::cluster::ClusterManager,
    ) -> Self {
        Self {
            wg_enabled: config.network.wg_enabled,
            mesh_cidr: config.network.wg_cidr.clone(),
            mesh_interface: config.network.wg_interface.clone(),
            pod_cidr: config.cluster.pod_cidr.clone(),
            service_cidr: config.cluster.service_cidr.clone(),
            cni_mtu: config.cluster.cni_mtu,
            cni: config.cluster.cni.clone(),
            control_plane_node: config.cluster.control_plane_node.clone(),
            provisioning_timeout: Duration::from_secs(cluster.k8s_provisioning_timeout_secs()),
            kubelet_pulls: cluster.kubelet_pulls(),
        }
    }

    /// Whether pods route natively over the WireGuard mesh. Only Calico (`bird` mode) can; kube-router
    /// always tunnels over the underlay, so a mesh IP must never be advertised to it.
    fn mesh_native(&self) -> bool {
        self.wg_enabled && self.cni == "calico"
    }
}

/// Which k0s cluster a reconcile step acts on.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum ClusterKey {
    Legacy,
    Job(JobId),
}

impl ClusterKey {
    /// The value of `Node.k0s_cluster_job` for a node that belongs to this cluster.
    pub fn owner_job(self) -> Option<JobId> {
        match self {
            ClusterKey::Legacy => None,
            ClusterKey::Job(id) => Some(id),
        }
    }

    /// The `cluster_job_id` an agent request carries: `0` for the legacy cluster, so its
    /// requests are what they were before job clusters.
    pub fn agent_job_id(self) -> JobId {
        self.owner_job().unwrap_or(0)
    }
}

pub(crate) fn start_request(
    key: ClusterKey,
    role: String,
    join_token: Option<String>,
    k0s_config: Option<String>,
    node_ip: Option<String>,
) -> StartClusterComponentRequest {
    StartClusterComponentRequest {
        role,
        join_token,
        k0s_config,
        node_ip,
        cluster_job_id: key.agent_job_id(),
    }
}

fn stop_request(key: ClusterKey, reset: bool) -> StopClusterComponentRequest {
    StopClusterComponentRequest {
        reset,
        cluster_job_id: key.agent_job_id(),
    }
}

/// A k0s cluster and its persisted state as of one reconcile tick.
#[derive(Clone)]
pub struct ClusterView {
    pub key: ClusterKey,
    pub state: K0sClusterState,
}

/// Leader-local state of one cluster. A leader flip or restart resets it, so the provisioning
/// timeout re-arms on the new leader rather than tripping instantly off a persisted start time.
#[derive(Default)]
struct ClusterRuntime {
    provisioning_since: Option<Instant>,
    starts: StartTracker,
    drift: DriftTracker,
    correction: Correction,
}

/// Leader-gated k0s reconcile loop. Spawned from `main.rs` when `[cluster].enabled`; it still
/// re-checks leadership every tick because leadership can flip at any time.
pub async fn run(cluster: Arc<ClusterManager>, raft: Arc<RaftHandle>, net: ClusterNetworking) {
    info!(mesh = %net.mesh_cidr, pod = %net.pod_cidr, "k0s cluster reconcile loop started");
    let mut interval = tokio::time::interval(RECONCILE_INTERVAL);
    let mut last_mesh: Vec<MeshNode> = Vec::new();
    let mut runtimes: HashMap<ClusterKey, ClusterRuntime> = HashMap::new();
    loop {
        interval.tick().await;
        if !raft.is_leader() {
            last_mesh.clear(); // forget on leadership loss so a new term re-logs the membership
            abort_all_starts(&mut runtimes);
            continue; // only the leader reconciles
        }
        let views = cluster.k8s_cluster_views();
        let now = Instant::now();

        // Mesh: derive the authoritative full-mesh membership (pubkey + mesh IP + pod /24) from
        // live inventory and push it to every meshed node's agent (ApplyMesh) so a native-routing
        // CNI can ride the WireGuard mesh. Level-triggered: re-push EVERY tick (the agent's
        // reconcile_mesh is idempotent + prunes) so node-local drift (reboot, wg restart), a failed
        // push, and controller failover all self-heal. Only meaningful with ≥2 meshed nodes; the
        // membership diff gates only the log line, not the push.
        // build_mesh_membership shells out to `wg` (peer_endpoints); keep that off the async
        // runtime with spawn_blocking, matching the agent side's apply_mesh handler.
        let mesh = {
            let cluster = cluster.clone();
            let (wg_enabled, mesh_cidr, mesh_interface) = (
                net.wg_enabled,
                net.mesh_cidr.clone(),
                net.mesh_interface.clone(),
            );
            match tokio::task::spawn_blocking(move || {
                build_mesh_membership(&cluster, wg_enabled, &mesh_cidr, &mesh_interface)
            })
            .await
            {
                Ok(m) => m,
                Err(e) => {
                    warn!(error = %e, "build_mesh_membership task panicked; skipping mesh push this tick");
                    MeshMembership::default()
                }
            }
        };
        if mesh.nodes.len() >= 2 {
            if mesh.nodes != last_mesh {
                info!(
                    members = mesh.nodes.len(),
                    "k0s full-mesh membership changed"
                );
            }
            for node in &mesh.nodes {
                spawn_apply_mesh(&cluster, &node.hostname, &mesh);
            }
        }
        last_mesh = mesh.nodes.clone();

        let mut gate = CatchUpGate::new(raft.as_ref());
        for view in &views {
            if !gate.allows().await {
                continue;
            }
            let runtime = runtimes.entry(view.key).or_default();
            reconcile_cluster(&cluster, &raft, &net, view, runtime, now).await;
        }
        retain_live_clusters(&mut runtimes, &views);
    }
}

/// Whether a cluster may be acted on this tick: each waits for the confirmed, caught-up leader (asked
/// at most once per tick), since a restarted leader's state can predate the job's end.
struct CatchUpGate<'a, L> {
    leader: &'a L,
    confirmed: Option<bool>,
}

impl<'a, L: Leadership> CatchUpGate<'a, L> {
    fn new(leader: &'a L) -> Self {
        Self {
            leader,
            confirmed: None,
        }
    }

    async fn allows(&mut self) -> bool {
        if let Some(confirmed) = self.confirmed {
            return confirmed;
        }
        let confirmed = self.leader.confirm().await;
        self.confirmed = Some(confirmed);
        confirmed
    }
}

/// One tick for one cluster: reconcile its phase, record the metrics, then check it for drift.
async fn reconcile_cluster(
    cluster: &ClusterManager,
    raft: &RaftHandle,
    net: &ClusterNetworking,
    view: &ClusterView,
    runtime: &mut ClusterRuntime,
    now: Instant,
) {
    let Some(view) = view_for_turn(cluster, view) else {
        return;
    };
    let view = view.as_ref();
    let timed_out = update_provisioning_clock(
        view.state.phase,
        &mut runtime.provisioning_since,
        now,
        net.provisioning_timeout,
    );
    let started = Instant::now();
    let errored = reconcile_phase(cluster, net, view, &mut runtime.starts, timed_out).await;
    let cluster_name = cluster.config().cluster_name.clone();
    let label = metrics_label(&cluster_name, view.key);
    cluster
        .k8s_metrics()
        .observe_reconcile_duration(label, started.elapsed().as_secs_f64());
    if errored {
        cluster.k8s_metrics().record_reconcile_error(label);
    }

    if view.key != ClusterKey::Legacy {
        return;
    }
    detect_drift(
        cluster,
        raft,
        view.key,
        &mut runtime.drift,
        &mut runtime.correction,
    )
    .await;
}

/// `cluster` label for every job cluster's reconcile metrics. One constant keeps the series count
/// bounded, since a label value per job would leave a dead series behind each torn-down cluster.
const JOB_METRICS_LABEL: &str = "k8s-job";

fn metrics_label(legacy_cluster_name: &str, key: ClusterKey) -> &str {
    match key {
        ClusterKey::Legacy => legacy_cluster_name,
        ClusterKey::Job(_) => JOB_METRICS_LABEL,
    }
}

/// The view a cluster is reconciled on, re-read at its turn after the catch-up gate so a `Down` written
/// since the tick began or a restarted leader's stale state is not acted on. `None` skips it.
fn view_for_turn<'a>(
    cluster: &ClusterManager,
    view: &'a ClusterView,
) -> Option<std::borrow::Cow<'a, ClusterView>> {
    use std::borrow::Cow;
    let state = cluster.k8s_cluster_state(view.key)?;
    if state.phase != K0sPhase::Down && !owner_job_is_alive(cluster, view.key) {
        return None;
    }
    Some(Cow::Owned(ClusterView {
        key: view.key,
        state,
    }))
}

/// Whether the job a cluster belongs to still runs. Between the job's end and the lifecycle loop
/// marking its record `Down`, its nodes may already be free for another job, so no role is
/// assigned and nothing is started.
fn owner_job_is_alive(cluster: &ClusterManager, key: ClusterKey) -> bool {
    let ClusterKey::Job(id) = key else {
        return true;
    };
    cluster
        .get_job(id)
        .is_some_and(|job| matches!(job.state, JobState::Running | JobState::Suspended))
}

/// Forget the leader-local state of clusters that no longer exist.
fn retain_live_clusters(runtimes: &mut HashMap<ClusterKey, ClusterRuntime>, views: &[ClusterView]) {
    runtimes.retain(|key, runtime| {
        let live = views.iter().any(|v| v.key == *key);
        if !live {
            runtime.starts.abort_in_flight_starts();
        }
        live
    });
}

/// Dropping an `AbortHandle` leaves its task running, so a start the old leader spawned could
/// still reach an agent after the new leader confirmed a stop. Abort before forgetting.
fn abort_all_starts(runtimes: &mut HashMap<ClusterKey, ClusterRuntime>) {
    for runtime in runtimes.values_mut() {
        runtime.starts.abort_in_flight_starts();
    }
    runtimes.clear();
}

/// A job cluster this controller has no record of, such as one removed after teardown.
#[derive(Debug)]
pub(crate) struct NoSuchCluster(pub JobId);

impl std::fmt::Display for NoSuchCluster {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "no such cluster: job {}", self.0)
    }
}

impl std::error::Error for NoSuchCluster {}

/// Refuse a write aimed at a node another cluster owns, so a wrong key can never strip or annotate
/// it. A node with no role belongs to nobody yet.
fn ensure_node_owned(cluster: &ClusterManager, key: ClusterKey, node: &str) -> anyhow::Result<()> {
    let Some(existing) = cluster.get_node(node) else {
        return Ok(());
    };
    if existing.k0s_role.is_some() && existing.k0s_cluster_job != key.owner_job() {
        anyhow::bail!("node {node} belongs to another k0s cluster than {key:?}");
    }
    Ok(())
}

fn write_phase(
    cluster: &ClusterManager,
    key: ClusterKey,
    phase: K0sPhase,
    control_plane_node: Option<String>,
) -> anyhow::Result<()> {
    let ClusterKey::Job(job_id) = key else {
        return cluster.set_k0s_phase(phase, control_plane_node, Vec::new(), Vec::new(), false);
    };
    let mut record = cluster
        .k8s_job_cluster(job_id)
        .ok_or(NoSuchCluster(job_id))?;
    record.state.phase = phase;
    cluster.set_k8s_job_cluster(&record)
}

fn write_assign_node(
    cluster: &ClusterManager,
    key: ClusterKey,
    node: &str,
    role: K0sRole,
    mesh_ip: &str,
    pod_cidr: &str,
) -> anyhow::Result<()> {
    cluster.assign_node_k0s(node, role, mesh_ip, pod_cidr, key.owner_job())
}

fn write_clear_node(cluster: &ClusterManager, key: ClusterKey, node: &str) -> anyhow::Result<()> {
    ensure_node_owned(cluster, key, node)?;
    cluster.clear_node_k0s(node)
}

fn write_node_error(
    cluster: &ClusterManager,
    key: ClusterKey,
    node: &str,
    error: Option<String>,
) -> anyhow::Result<()> {
    ensure_node_owned(cluster, key, node)?;
    cluster.set_node_k0s_error(node, error)
}

/// Advance the leader-local provisioning clock and report whether the deadline passed. Arms on the
/// first Provisioning observation and resets on any other phase, so re-entry restarts the timer.
fn update_provisioning_clock(
    phase: K0sPhase,
    since: &mut Option<Instant>,
    now: Instant,
    timeout: Duration,
) -> bool {
    if phase != K0sPhase::Provisioning {
        *since = None;
        return false;
    }
    let started = *since.get_or_insert(now);
    now.saturating_duration_since(started) >= timeout
}

/// Run one reconcile tick for the current phase. Extracted from `run` so it is testable.
///
/// Ready and Provisioning both run the assignment + converge reconcile so the cluster self-heals: a
/// node that is removed then re-added or a node added while Ready gets (re)assigned a role/IP/CIDR,
/// (re)joined, and rejoins the mesh membership on the next ApplyMesh tick. Idempotent — assigned +
/// active nodes are skipped — so a converged cluster does no work beyond the per-node status probes.
/// Without running this in Ready, a re-added node stays un-roled (out of the mesh) until the next
/// manual `spur k8s up`.
pub(crate) async fn reconcile_phase(
    cluster: &ClusterManager,
    net: &ClusterNetworking,
    view: &ClusterView,
    starts: &mut StartTracker,
    timed_out: bool,
) -> bool {
    let key = view.key;
    match view.state.phase {
        K0sPhase::Ready | K0sPhase::Provisioning => {
            if let Err(e) = provision_assignments(cluster, net, view) {
                warn!(error = %e, "k0s provisioning assignment failed; will retry next tick");
                return true;
            }
            let (errors, active_cp) = converge_provisioning(cluster, net, key, starts).await;
            // converge may have flipped us to Ready this tick; only degrade a still-provisioning
            // cluster that has blown its deadline. Reuse converge's control-plane liveness (no second
            // per-node status sweep).
            let still_provisioning = cluster
                .k8s_cluster_state(key)
                .is_some_and(|state| state.phase == K0sPhase::Provisioning);
            if timed_out && still_provisioning {
                degrade_stuck_cluster(cluster, net, key, &mut starts.join_tokens, &active_cp).await;
            }
            errors > 0
        }
        K0sPhase::Down => {
            // Drop cached join tokens: they were minted against this incarnation's CA, which a
            // rebuild regenerates. Keeping them would hand a worker a stale-CA token on the next
            // `up` (roles are re-assigned before converge runs, so its empty-set clear never fires).
            let ClusterKey::Job(_) = key else {
                *starts = StartTracker::default();
                stop_all_components(cluster, key, view.state.reset_requested).await;
                return false;
            };
            // A start still in flight could land after the stop below and leave k0s running on a
            // node whose role is gone, so cancel it first; the record outlives the cancel by a tick.
            let aborted_starts = starts.abort_in_flight_starts();
            starts.reset_for_down();
            advance_job_teardown(cluster, key, &mut starts.stops, aborted_starts);
            false
        }
        K0sPhase::Degraded => {
            warn!("k0s cluster degraded");
            false
        }
    }
}

/// Assign role + mesh IP + pod /24 to any node that lacks one. Idempotent: a node's persisted
/// `k0s_role`/`k0s_mesh_ip`/`k0s_pod_cidr` IS the allocation record, so assigned nodes are skipped
/// and never re-allocated. The (in-memory) AddressPool is re-seeded from persisted inventory on
/// every call — skipping that would hand out IPs already in use after a controller restart.
pub(crate) fn provision_assignments(
    cluster: &ClusterManager,
    net: &ClusterNetworking,
    view: &ClusterView,
) -> anyhow::Result<()> {
    let ClusterView { key, state } = view;
    if matches!(key, ClusterKey::Job(_))
        && (state.member_nodes.is_empty() || state.control_plane_nodes.is_empty())
    {
        warn!(cluster = ?key, "job cluster lists no member or control-plane nodes; assigning nothing");
        return Ok(());
    }
    let job_members = job_member_nodes(&cluster.k8s_job_clusters());
    let (mut nodes, foreign) = split_inventory(cluster.get_nodes(), *key, state, &job_members);
    if nodes.is_empty() {
        return Ok(());
    }
    nodes.sort_by(|a, b| a.name.cmp(&b.name)); // deterministic

    // Bootstrap control-plane (etcd seed, takes `.1` unless another cluster's node holds it). A recorded
    // bootstrap outranks a scanned role so `.1` stays put across a 1->3 grow. The configured pin is the
    // legacy cluster's only.
    let configured = match key {
        ClusterKey::Legacy => net.control_plane_node.clone(),
        ClusterKey::Job(_) => None,
    };
    let bootstrap = state
        .bootstrap()
        .or_else(|| {
            nodes
                .iter()
                .find(|n| matches!(n.k0s_role, Some(K0sRole::Single | K0sRole::Controller)))
                .map(|n| n.name.clone())
        })
        .or(configured)
        .unwrap_or_else(|| nodes[0].name.clone());

    // Control-plane set: the persisted HA set (from `cluster_up`), or just the bootstrap for the
    // legacy single-CP path where no set was recorded.
    let mut cp_set: HashSet<String> = state.controllers().into_iter().collect();
    if cp_set.is_empty() {
        cp_set.insert(bootstrap.clone());
    }

    // Re-seed the mesh pool from persisted assignments + reserve .1 for the bootstrap controller (unless another cluster holds it). An
    // already-assigned node's persisted `k0s_mesh_ip` is authoritative, so remember which node owns each
    // in-mesh address to arbitrate newcomer conflicts below.
    let mut pool = AddressPool::new(&net.mesh_cidr)?;
    let controller_ip = first_host(&net.mesh_cidr)?;
    let _ = pool.allocate_specific(controller_ip); // reserve .1 (ignore if already reserved)
    let mut assigned_addr: HashMap<Ipv4Addr, String> = HashMap::new();
    let mut foreign_addr: HashSet<Ipv4Addr> = HashSet::new();
    // Other clusters' nodes seed the pool and ordinals too, so addresses stay unique across clusters.
    for n in nodes.iter().chain(&foreign) {
        if let Some(ip) = &n.k0s_mesh_ip {
            let parsed: Ipv4Addr = ip
                .parse()
                .with_context(|| format!("persisted k0s_mesh_ip {ip} for {}", n.name))?;
            pool.mark_allocated(parsed);
            if n.k0s_role.is_some() {
                assigned_addr.insert(parsed, n.name.clone());
            }
        }
    }
    foreign_addr.extend(
        foreign
            .iter()
            .filter_map(|n| n.k0s_mesh_ip.as_deref()?.parse::<Ipv4Addr>().ok()),
    );

    // Adopt each node's REAL mesh address: a meshed node advertises its `spur0` IP as `Node.address`,
    // and when it falls within `mesh_cidr` that IS its mesh IP — the single source of truth. Re-deriving
    // from an independent pool is what silently corrupts the mesh when the control-plane set is not an
    // alphabetical prefix of join order. An out-of-mesh (underlay) address falls through to pool
    // allocation below.
    //
    // A conflict — two nodes advertising the same in-mesh address — is contained, not fatal: only the
    // conflicting nodes stay unprovisioned (each tagged with the reason for `spur k8s status`), while
    // healthy nodes provision normally. An already-assigned member owns its address, so a newcomer
    // colliding with it is the one refused; two unassigned newcomers on the same address both stay out.
    //
    // Group unassigned claimants by advertised in-mesh address so an N-way conflict resolves in one shot.
    let mut claimants: HashMap<Ipv4Addr, Vec<String>> = HashMap::new();
    for n in &nodes {
        if n.k0s_role.is_some() {
            continue; // already assigned; its persisted mesh IP is authoritative
        }
        if let Some(addr) = real_mesh_address(n, &net.mesh_cidr)? {
            claimants.entry(addr).or_default().push(n.name.clone());
        }
    }

    let mut real_ip: HashMap<String, Ipv4Addr> = HashMap::new();
    let mut refused: HashSet<String> = HashSet::new();
    for (addr, mut names) in claimants {
        if let Some(owner) = assigned_addr.get(&addr) {
            // An in-cluster node already owns this address; every newcomer claiming it is refused.
            for name in &names {
                let reason =
                    format!("network mismatch: mesh address {addr} already owned by {owner}");
                record_node_k0s_error(cluster, *key, name, &reason);
                refused.insert(name.clone());
            }
            continue;
        }
        if names.len() > 1 {
            // Two or more unassigned nodes advertise the same address: none can adopt it. Keep all out
            // and name every claimant on each so status points at the whole conflict.
            names.sort();
            let reason = format!(
                "network mismatch: mesh address {addr} claimed by {}",
                names.join(", ")
            );
            for name in &names {
                record_node_k0s_error(cluster, *key, name, &reason);
                refused.insert(name.clone());
            }
            continue;
        }
        pool.mark_allocated(addr);
        real_ip.insert(names.remove(0), addr);
    }

    // Pod-/24 ordinals already in use (so a new node never collides).
    let pod_base = cidr_base(&net.pod_cidr)?;
    let mut used_ordinals: HashSet<u32> = nodes
        .iter()
        .chain(&foreign)
        .filter_map(|n| n.k0s_pod_cidr.as_deref())
        .filter_map(|c| pod_ordinal(c, pod_base))
        .collect();

    let single = nodes.len() == 1;
    // Two passes so control planes take the lowest mesh IPs deterministically (bootstrap takes `.1` unless
    // another cluster holds it, secondary CPs `.2`/`.3`...) regardless of where they sort among workers.
    let ordered: Vec<_> = nodes
        .iter()
        .filter(|n| cp_set.contains(&n.name))
        .chain(nodes.iter().filter(|n| !cp_set.contains(&n.name)))
        .collect();
    for node in ordered {
        if node.k0s_role.is_some() {
            continue; // already assigned
        }
        if refused.contains(&node.name) {
            continue; // conflicting mesh address; stays unprovisioned until the operator resolves it
        }
        let is_cp = cp_set.contains(&node.name);
        let role = if is_cp {
            if single {
                K0sRole::Single
            } else {
                K0sRole::Controller
            }
        } else {
            K0sRole::Worker
        };
        // Adopt the node's real WireGuard address; fall back to `.1` for a not-yet-meshed bootstrap
        // when no other cluster holds it, else the pool.
        let mesh_ip = if let Some(addr) = real_ip.get(&node.name) {
            *addr
        } else if node.name == bootstrap && !foreign_addr.contains(&controller_ip) {
            controller_ip
        } else {
            pool.allocate()?
        };
        let ordinal = next_free_ordinal(&used_ordinals);
        used_ordinals.insert(ordinal);
        let pod_cidr = carve_pod_cidr(&net.pod_cidr, ordinal)?;
        write_assign_node(
            cluster,
            *key,
            &node.name,
            role,
            &mesh_ip.to_string(),
            &pod_cidr,
        )?;
    }

    // Persist the bootstrap choice if not already recorded (legacy single-CP path; `cluster_up`
    // records the full set up front for HA).
    if let Some(phase) = bootstrap_record_phase(*key, state, &bootstrap) {
        write_phase(cluster, *key, phase, Some(bootstrap))?;
    }
    Ok(())
}

/// The nodes listed by any job cluster, control planes included (`K8sJobCluster::listed_nodes`).
/// A job cluster owns its listed nodes from the moment it exists, before any of them carries a role.
fn job_member_nodes(clusters: &[K8sJobCluster]) -> HashSet<String> {
    clusters
        .iter()
        .flat_map(|c| c.listed_nodes().cloned())
        .collect()
}

/// Every node of `nodes` that some job cluster claims, listed or roled, read once.
pub(crate) fn nodes_held_by_job_clusters(
    cluster: &ClusterManager,
    nodes: &[spur_core::node::Node],
) -> HashSet<String> {
    let mut held = job_member_nodes(&cluster.k8s_job_clusters());
    held.extend(
        nodes
            .iter()
            .filter(|n| n.k0s_cluster_job.is_some())
            .map(|n| n.name.clone()),
    );
    held
}

/// The job whose cluster claims `node`, by listing it or by the role it carries. The legacy admin
/// paths use it to keep a job cluster's nodes out of the legacy cluster.
pub(crate) fn job_cluster_holding(cluster: &ClusterManager, node: &str) -> Option<JobId> {
    let listed = cluster
        .k8s_job_clusters()
        .into_iter()
        .find(|c| c.lists(node));
    listed
        .map(|c| c.job_id)
        .or_else(|| cluster.get_node(node).and_then(|n| n.k0s_cluster_job))
}

/// Split the inventory for assigning roles to `key`: the nodes it may assign (its members, with no
/// other cluster's role) and the roled nodes of other clusters, which only constrain addresses.
fn split_inventory(
    all: Vec<spur_core::node::Node>,
    key: ClusterKey,
    state: &K0sClusterState,
    job_members: &HashSet<String>,
) -> (Vec<spur_core::node::Node>, Vec<spur_core::node::Node>) {
    let owner = key.owner_job();
    let (own, other): (Vec<_>, Vec<_>) = all
        .into_iter()
        .partition(|n| n.k0s_role.is_none() || n.k0s_cluster_job == owner);
    let in_scope = |n: &spur_core::node::Node| match key {
        ClusterKey::Legacy => state.is_member(&n.name) && !job_members.contains(&n.name),
        ClusterKey::Job(_) => state.member_nodes.contains(&n.name),
    };
    let members = own.into_iter().filter(in_scope).collect();
    let foreign = other.into_iter().filter(|n| n.k0s_role.is_some()).collect();
    (members, foreign)
}

/// The phase to write while recording a bootstrap that is not recorded yet, or `None` when it is.
/// Only the legacy cluster records one: a job cluster's control-plane set is fixed at creation, and
/// a job record is only ever advanced to `Ready` or `Degraded` by the loop.
fn bootstrap_record_phase(
    key: ClusterKey,
    state: &K0sClusterState,
    bootstrap: &str,
) -> Option<K0sPhase> {
    match key {
        ClusterKey::Legacy => (state.control_plane_node.as_deref() != Some(bootstrap))
            .then_some(K0sPhase::Provisioning),
        ClusterKey::Job(_) => None,
    }
}

/// Resolve the member scope for `spur k8s up` fail-closed: the UNION of a `nodes` hostlist, a
/// `partition`'s members, and a label `selector` (all pairs match). Empty (nothing given) = whole inventory.
pub(crate) fn resolve_member_nodes(
    all_nodes: &[spur_core::node::Node],
    nodes_hostlist: &str,
    partition: &str,
    selector: &HashMap<String, String>,
) -> Result<Vec<String>, String> {
    if nodes_hostlist.is_empty() && partition.is_empty() && selector.is_empty() {
        return Ok(Vec::new());
    }
    let registered: HashSet<&str> = all_nodes.iter().map(|n| n.name.as_str()).collect();
    let mut members: HashSet<String> = HashSet::new();

    if !nodes_hostlist.is_empty() {
        let expanded = spur_core::hostlist::expand(nodes_hostlist)
            .map_err(|e| format!("invalid --nodes hostlist {nodes_hostlist}: {e}"))?;
        for name in expanded {
            if !registered.contains(name.as_str()) {
                return Err(format!("node {name} is not a registered node"));
            }
            members.insert(name);
        }
    }
    if !partition.is_empty() {
        let mut any = false;
        for n in all_nodes {
            if n.partitions.iter().any(|p| p == partition) {
                members.insert(n.name.clone());
                any = true;
            }
        }
        if !any {
            return Err(format!("partition {partition} has no registered nodes"));
        }
    }
    if !selector.is_empty() {
        let mut any = false;
        for n in all_nodes {
            if selector.iter().all(|(k, v)| n.labels.get(k) == Some(v)) {
                members.insert(n.name.clone());
                any = true;
            }
        }
        if !any {
            return Err("--selector matched no registered nodes".to_string());
        }
    }
    if members.is_empty() {
        return Err("node selection matched no registered nodes".to_string());
    }
    let mut out: Vec<String> = members.into_iter().collect();
    out.sort();
    Ok(out)
}

/// Resolve the control-plane set for `spur k8s up`, fail-closed, bootstrap node first: an explicit
/// `nodes` list wins, else the lowest `replicas` candidates. Count must be 1/3/5 and fit the nodes.
pub(crate) fn resolve_control_plane_set(
    mut candidates: Vec<String>,
    explicit: &[String],
    pinned_bootstrap: Option<&str>,
    replicas: u32,
) -> Result<Vec<String>, String> {
    candidates.sort();
    candidates.dedup();
    if !explicit.is_empty() {
        spur_core::k0s::validate_control_plane_replicas(explicit.len() as u32)?;
        let mut seen = HashSet::new();
        for n in explicit {
            if !candidates.contains(n) {
                return Err(format!("control-plane node {n} is not a registered node"));
            }
            if !seen.insert(n.clone()) {
                return Err(format!("duplicate control-plane node {n}"));
            }
        }
        // Fail closed on a contradictory bootstrap: if a bootstrap is pinned (operator override or a
        // previously-recorded CP) but absent from the explicit list, `.1`/etcd-seed would silently
        // land on a different node than intended.
        if let Some(boot) = pinned_bootstrap {
            if !explicit.iter().any(|n| n == boot) {
                return Err(format!(
                    "bootstrap control-plane {boot} is not in the requested set [{}]",
                    explicit.join(", ")
                ));
            }
        }
        let mut set = explicit.to_vec();
        order_bootstrap_first(&mut set, pinned_bootstrap);
        return Ok(set);
    }
    spur_core::k0s::validate_control_plane_replicas(replicas)?;
    if replicas as usize > candidates.len() {
        return Err(format!(
            "requested {replicas} control planes but only {} node(s) are registered",
            candidates.len()
        ));
    }
    // Fail closed on a pinned bootstrap outside the candidate set (e.g. a --control-plane-node not in
    // the requested node scope) — else `.1`/etcd-seed silently lands on a different, in-scope node.
    if let Some(boot) = pinned_bootstrap {
        if !candidates.iter().any(|c| c == boot) {
            return Err(format!(
                "control-plane node {boot} is not among the selected cluster nodes"
            ));
        }
    }
    // Pin the bootstrap into the set first so `.1` lands on it, then fill from the lowest names.
    let mut set: Vec<String> = Vec::new();
    if let Some(boot) = pinned_bootstrap {
        set.push(boot.to_string());
    }
    for c in candidates {
        if set.len() >= replicas as usize {
            break;
        }
        if !set.contains(&c) {
            set.push(c);
        }
    }
    order_bootstrap_first(&mut set, pinned_bootstrap);
    Ok(set)
}

/// Move the pinned bootstrap node to the front of the CP set (it seeds etcd and normally holds `.1`).
fn order_bootstrap_first(set: &mut [String], pinned_bootstrap: Option<&str>) {
    if let Some(boot) = pinned_bootstrap {
        if let Some(pos) = set.iter().position(|n| n == boot) {
            set.swap(0, pos);
        }
    }
}

/// The `.1` host of a CIDR (mesh controller IP).
fn first_host(cidr: &str) -> anyhow::Result<Ipv4Addr> {
    Ok(Ipv4Addr::from(u32::from(cidr_base(cidr)?) + 1))
}

/// A node's real WireGuard mesh address: the `spur0` IP it advertises (`Node.address`) once meshed
/// (non-empty `wg_pubkey`), but only when it falls within `mesh_cidr`. Ok(None) for an unmeshed node
/// or an out-of-mesh (underlay) address — both fall back to pool allocation. Errs on malformed CIDR.
fn real_mesh_address(
    node: &spur_core::node::Node,
    mesh_cidr: &str,
) -> anyhow::Result<Option<Ipv4Addr>> {
    if node
        .wg_pubkey
        .as_deref()
        .filter(|k| !k.is_empty())
        .is_none()
    {
        return Ok(None);
    }
    let Some(addr) = node
        .address
        .as_deref()
        .and_then(|a| a.parse::<Ipv4Addr>().ok())
    else {
        return Ok(None);
    };
    if cidr_contains(mesh_cidr, addr)? {
        Ok(Some(addr))
    } else {
        Ok(None)
    }
}

/// Whether `ip` falls within `cidr` (same network prefix).
fn cidr_contains(cidr: &str, ip: Ipv4Addr) -> anyhow::Result<bool> {
    let (base, prefix) = cidr
        .split_once('/')
        .ok_or_else(|| anyhow::anyhow!("{cidr} is not a CIDR"))?;
    let base: Ipv4Addr = base
        .parse()
        .with_context(|| format!("CIDR base in {cidr}"))?;
    let prefix: u8 = prefix
        .parse()
        .with_context(|| format!("CIDR prefix in {cidr}"))?;
    if prefix > 32 {
        anyhow::bail!("{cidr} prefix must be <= 32");
    }
    let mask = if prefix == 0 {
        0
    } else {
        !((1u32 << (32 - prefix)) - 1)
    };
    Ok(u32::from(base) & mask == u32::from(ip) & mask)
}

/// The base address of a CIDR string.
fn cidr_base(cidr: &str) -> anyhow::Result<Ipv4Addr> {
    let (base, _) = cidr
        .split_once('/')
        .ok_or_else(|| anyhow::anyhow!("{cidr} is not a CIDR"))?;
    base.parse().with_context(|| format!("CIDR base in {cidr}"))
}

/// Carve a per-node pod /24 out of `pod_cidr` by ordinal, e.g. ("10.42.0.0/16", 2) -> "10.42.2.0/24".
fn carve_pod_cidr(pod_cidr: &str, ordinal: u32) -> anyhow::Result<String> {
    let (base, prefix) = pod_cidr
        .split_once('/')
        .ok_or_else(|| anyhow::anyhow!("{pod_cidr} is not a CIDR"))?;
    let prefix: u8 = prefix
        .parse()
        .with_context(|| format!("pod_cidr prefix in {pod_cidr}"))?;
    if prefix > 24 {
        anyhow::bail!("pod_cidr {pod_cidr} must be /24 or larger to carve per-node /24s");
    }
    let base: Ipv4Addr = base
        .parse()
        .with_context(|| format!("pod_cidr base in {pod_cidr}"))?;
    let num_24s = 1u32 << (24 - prefix);
    if ordinal >= num_24s {
        anyhow::bail!("pod ordinal {ordinal} exceeds {num_24s} /24s in {pod_cidr}");
    }
    let carved = u32::from(base) + (ordinal << 8);
    Ok(format!("{}/24", Ipv4Addr::from(carved)))
}

/// Inverse of `carve_pod_cidr`: the ordinal of a per-node /24 within `pod_base`.
fn pod_ordinal(node_cidr: &str, pod_base: Ipv4Addr) -> Option<u32> {
    let (b, _) = node_cidr.split_once('/')?;
    let nb: Ipv4Addr = b.parse().ok()?;
    Some(u32::from(nb).checked_sub(u32::from(pod_base))? >> 8)
}

/// Smallest non-negative ordinal not already in use.
fn next_free_ordinal(used: &HashSet<u32>) -> u32 {
    let mut o = 0;
    while used.contains(&o) {
        o += 1;
    }
    o
}

/// Proto status string for a cluster phase.
pub fn phase_str(p: K0sPhase) -> String {
    match p {
        K0sPhase::Down => "down",
        K0sPhase::Provisioning => "provisioning",
        K0sPhase::Ready => "ready",
        K0sPhase::Degraded => "degraded",
    }
    .to_string()
}

/// Reconcile ticks per drift sweep. Every candidate is visited within
/// `max(10 min, ceil(candidates / MAX_DRIFT_PROBES) × 30 s)`, except a node that joins behind the
/// sweep cursor, which waits up to one extra sweep.
const DRIFT_SWEEP_TICKS: usize = (600 / RECONCILE_INTERVAL.as_secs()) as usize;
const _: () = assert!(
    DRIFT_SWEEP_TICKS > 0,
    "RECONCILE_INTERVAL exceeds a drift sweep"
);

/// Agents probed per tick at most. On a scoped cluster every node outside the scope is a
/// candidate, so without a cap the per-tick fan-out would grow with the whole inventory.
const MAX_DRIFT_PROBES: usize = 16;

/// A disagreement between what the controller recorded for a node and what its agent runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Drift {
    None,
    /// k0s running on a node outside a scoped cluster's members.
    OutOfScope,
    RoleMismatch,
    /// A roled node of a `degraded` cluster that was running when it degraded and no longer is.
    /// Nothing restarts it there, so it is reported instead.
    NotRunning,
    /// No usable reading, so no conclusion either way.
    Unknown,
}

impl Drift {
    fn label(self) -> &'static str {
        match self {
            Drift::None => "none",
            Drift::OutOfScope => "out_of_scope",
            Drift::RoleMismatch => "role_mismatch",
            Drift::NotRunning => "not_running",
            Drift::Unknown => "unknown",
        }
    }
}

/// Classify a node against the cluster record. Adds `NotRunning` to [`classify_drift`]: in
/// `degraded` no reconcile restarts anything, and `degrade_stuck_cluster` records a reason on
/// every node it left stopped, so a roled member with no reason that is not active died later.
fn classify(
    node: &spur_core::node::Node,
    state: &K0sClusterState,
    live: Option<&ComponentStatus>,
) -> Drift {
    let in_scope = state.is_member(&node.name);
    let drift = classify_drift(
        node.k0s_role,
        in_scope,
        live.map(|s| (s.role.as_str(), s.state.as_str())),
    );
    let expected_active = state.phase == K0sPhase::Degraded
        && in_scope
        && node.k0s_role.is_some()
        && node.k0s_last_error.is_none();
    match live {
        // "unknown" is an agent that could not read systemd, not an answer.
        Some(s) if s.state == "unknown" && expected_active => Drift::Unknown,
        Some(s) if drift == Drift::None && expected_active && s.state != "active" => {
            Drift::NotRunning
        }
        _ => drift,
    }
}

/// Classify one node from its record and the agent's `(role, component_state)`. An inactive node,
/// or an in-scope one with no role yet, is not drift: in `ready` the reconcile starts or assigns
/// it (`degraded` is handled by [`classify`]).
fn classify_drift(
    ledger_role: Option<K0sRole>,
    in_scope: bool,
    live: Option<(&str, &str)>,
) -> Drift {
    let Some((live_role, live_state)) = live else {
        return Drift::Unknown;
    };
    if live_state != "active" {
        return Drift::None;
    }
    if live_role.is_empty() {
        return Drift::Unknown;
    }
    if !in_scope {
        return Drift::OutOfScope;
    }
    let Some(recorded) = ledger_role else {
        return Drift::None;
    };
    match (recorded, live_role) {
        // Single and controller share k0scontroller.service, and an agent that is not tracking
        // its unit names it from the unit alone, so "controller" is all it can say.
        (K0sRole::Single, "controller") => Drift::Unknown,
        (recorded, live) if live == role_str(recorded) => Drift::None,
        _ => Drift::RoleMismatch,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sighting {
    Once(Drift),
    Confirmed(Drift),
}

impl Sighting {
    fn drift(self) -> Drift {
        match self {
            Sighting::Once(d) | Sighting::Confirmed(d) => d,
        }
    }
}

/// Round-robin drift sweep with two-visit confirmation, so one odd reading never counts.
/// Leader-local: a new leader starts over and re-observes.
#[derive(Debug, Default)]
struct DriftTracker {
    last_visited: Option<String>,
    seen: HashMap<String, Sighting>,
    /// Candidates whose last reading made them stoppable strays (see [`is_stoppable`]).
    stoppable: HashSet<String>,
    /// Candidates with a recorded role, as of the last `next_probe`.
    roled: HashSet<String>,
}

impl DriftTracker {
    /// This tick's nodes to probe. A sighting survives while the node stays a candidate, so a
    /// node that stops being checked, or a cluster leaving `ready`/`degraded`, starts over.
    fn next_probe<'a>(
        &mut self,
        state: &K0sClusterState,
        nodes: &'a [spur_core::node::Node],
        removing: &HashSet<String>,
    ) -> Vec<&'a spur_core::node::Node> {
        if !matches!(state.phase, K0sPhase::Ready | K0sPhase::Degraded) {
            self.seen.clear();
            self.stoppable.clear();
            return Vec::new();
        }
        let candidates = drift_candidates(nodes, state, removing);
        let names: HashSet<&str> = candidates.iter().map(|n| n.name.as_str()).collect();
        self.seen.retain(|name, _| names.contains(name.as_str()));
        self.stoppable.retain(|name| names.contains(name.as_str()));
        self.roled = candidates
            .iter()
            .filter(|n| n.k0s_role.is_some())
            .map(|n| n.name.clone())
            .collect();
        self.next_slice(&candidates)
    }

    /// The next slice of name-sorted `candidates`, sized to cover them all in one sweep up to
    /// `MAX_DRIFT_PROBES`. Resumes after the last node visited, so nodes joining or leaving never
    /// shift the sweep past anyone.
    fn next_slice<'a>(
        &mut self,
        candidates: &[&'a spur_core::node::Node],
    ) -> Vec<&'a spur_core::node::Node> {
        let take = candidates
            .len()
            .div_ceil(DRIFT_SWEEP_TICKS)
            .min(MAX_DRIFT_PROBES);
        let start = self.last_visited.as_deref().map_or(0, |last| {
            candidates.partition_point(|n| n.name.as_str() <= last)
        });
        let slice: Vec<_> = candidates
            .iter()
            .copied()
            .cycle()
            .skip(start)
            .take(take)
            .collect();
        if let Some(last) = slice.last() {
            self.last_visited = Some(last.name.clone());
        }
        slice
    }

    /// Record one visit. Returns the drift on the visit that confirms it, once per episode.
    fn observe(&mut self, node: &str, drift: Drift) -> Option<Drift> {
        match drift {
            Drift::Unknown => None,
            Drift::None => {
                self.seen.remove(node);
                None
            }
            kind => match self.seen.get(node) {
                Some(Sighting::Once(prev)) if *prev == kind => {
                    self.seen
                        .insert(node.to_string(), Sighting::Confirmed(kind));
                    Some(kind)
                }
                Some(Sighting::Confirmed(prev)) if *prev == kind => None,
                _ => {
                    self.seen.insert(node.to_string(), Sighting::Once(kind));
                    None
                }
            },
        }
    }

    /// The node's confirmed drift, on every visit of the episode rather than only the first.
    fn confirmed(&self, node: &str) -> Option<Drift> {
        match self.seen.get(node) {
            Some(Sighting::Confirmed(d)) => Some(*d),
            _ => None,
        }
    }

    /// Whether so many nodes look like stoppable strays that the record is more likely wrong
    /// than the fleet. Measured against roled candidates plus non-members seen running k0s, not
    /// the whole inventory.
    fn breaker_tripped(&self) -> bool {
        let strays = self
            .seen
            .iter()
            .filter(|(name, s)| s.drift() == Drift::OutOfScope && !self.roled.contains(*name))
            .count();
        let limit = ((self.roled.len() + strays) / 4).max(BREAKER_FLOOR);
        self.stoppable.len() > limit
    }
}

/// Whether a node is the one kind of stray the controller stops: no role recorded, running a
/// spurd-installed k0s worker. A controller may still hold etcd quorum for the live cluster, and
/// a unit spurd did not write belongs to someone else.
fn is_stoppable(node: &spur_core::node::Node, live: Option<&ComponentStatus>) -> bool {
    node.k0s_role.is_none() && live.is_some_and(|s| s.role == "worker" && s.spurd_owned)
}

/// Nodes the controller holds unhealthy or in maintenance, which drift handling leaves alone.
fn held_out(state: spur_core::node::NodeState) -> bool {
    state.is_admin_hold() || state == spur_core::node::NodeState::Unknown
}

/// Nodes worth probing for drift, sorted by name. Skipped: in-scope nodes with no role, nodes
/// mid-removal, and nodes the controller already holds unhealthy or in maintenance.
fn drift_candidates<'a>(
    nodes: &'a [spur_core::node::Node],
    state: &K0sClusterState,
    removing: &HashSet<String>,
) -> Vec<&'a spur_core::node::Node> {
    let mut out: Vec<_> = nodes
        .iter()
        .filter(|n| !held_out(n.state))
        .filter(|n| n.k0s_role.is_some() || !state.is_member(&n.name))
        .filter(|n| !removing.contains(&n.name))
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

// A reason missing from the metrics list would never get its zero series.
const _: () = assert!(Refusal::ALL.len() == spur_metrics::k8s::DRIFT_REFUSAL_REASONS.len());

/// Strays the breaker always lets through together, however small the cluster: the few left
/// behind by one `k8s down` are what correction exists for, and the budget still paces them.
const BREAKER_FLOOR: usize = 3;

/// Why a stop of a confirmed stray did not happen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Refusal {
    Disabled,
    ControlPlane,
    NotSpurdOwned,
    CircuitBreaker,
    /// Another stray was already stopped this tick.
    Throttled,
    /// The fleet-wide stop budget for the window is spent.
    Budget,
    Backoff,
    NotLeader,
    TermChange,
    RecordChanged,
    StopFailed,
    StopUnconfirmed,
}

impl Refusal {
    const ALL: [Refusal; 12] = [
        Refusal::Disabled,
        Refusal::ControlPlane,
        Refusal::NotSpurdOwned,
        Refusal::CircuitBreaker,
        Refusal::Throttled,
        Refusal::Budget,
        Refusal::Backoff,
        Refusal::NotLeader,
        Refusal::TermChange,
        Refusal::RecordChanged,
        Refusal::StopFailed,
        Refusal::StopUnconfirmed,
    ];

    fn label(self) -> &'static str {
        match self {
            Refusal::Disabled => "disabled",
            Refusal::ControlPlane => "control_plane",
            Refusal::NotSpurdOwned => "not_spurd_owned",
            Refusal::CircuitBreaker => "circuit_breaker",
            Refusal::Throttled => "throttled",
            Refusal::Budget => "budget",
            Refusal::Backoff => "backoff",
            Refusal::NotLeader => "not_leader",
            Refusal::TermChange => "term_change",
            Refusal::RecordChanged => "record_changed",
            Refusal::StopFailed => "stop_failed",
            Refusal::StopUnconfirmed => "stop_unconfirmed",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Decision {
    Report(String, Drift),
    Stop(String),
    Refuse(String, Refusal),
    Corrected(String),
    Recurred(String),
}

/// Caps what a wrong record can take down before an operator notices, however many nodes it
/// misreports.
const STOP_BUDGET: usize = 5;
const STOP_BUDGET_WINDOW: Duration = Duration::from_secs(600);
/// A node's wait between stops starts at one sweep and doubles up to an hour.
const STOP_BACKOFF_FIRST: Duration = Duration::from_secs(600);
const STOP_BACKOFF_MAX: Duration = Duration::from_secs(3600);
/// Two, so a unit something restarts right after the stop is not counted as fixed.
const CLEAN_VISITS_TO_CORRECT: u8 = 2;

#[derive(Debug, Clone, Copy)]
struct StopBackoff {
    last: Instant,
    step: Duration,
}

/// Leader-local bookkeeping for stopping strays. Cleared with the tracker on any term change,
/// which fails toward inaction: two fresh sightings are needed before the next stop.
#[derive(Debug, Default)]
struct Correction {
    term: Option<u64>,
    /// Nodes stopped and awaiting confirmation, with the clean visits seen since.
    pending: HashMap<String, u8>,
    /// Nodes whose stop was confirmed, so k0s coming back counts as a recurrence.
    corrected: HashSet<String>,
    backoff: HashMap<String, StopBackoff>,
    recent: VecDeque<Instant>,
}

impl Correction {
    fn budget_left(&mut self, now: Instant) -> bool {
        while self
            .recent
            .front()
            .is_some_and(|t| now.saturating_duration_since(*t) >= STOP_BUDGET_WINDOW)
        {
            self.recent.pop_front();
        }
        self.recent.len() < STOP_BUDGET
    }

    fn backing_off(&self, node: &str, now: Instant) -> bool {
        self.backoff
            .get(node)
            .is_some_and(|b| now.saturating_duration_since(b.last) < b.step)
    }

    /// Spend budget and arm the node's backoff for a stop about to be sent. A node quiet for
    /// twice the ceiling starts again at the first step.
    fn record_stop(&mut self, node: &str, now: Instant) {
        self.recent.push_back(now);
        let step = match self.backoff.get(node) {
            Some(b) if now.saturating_duration_since(b.last) < STOP_BACKOFF_MAX * 2 => {
                (b.step * 2).min(STOP_BACKOFF_MAX)
            }
            _ => STOP_BACKOFF_FIRST,
        };
        self.backoff
            .insert(node.to_string(), StopBackoff { last: now, step });
    }

    /// A node admitted back into the cluster runs k0s legitimately; an old stop must not make
    /// that read as a stray coming back.
    fn forget(&mut self, node: &str) {
        self.pending.remove(node);
        self.corrected.remove(node);
    }

    fn retain_nodes(&mut self, nodes: &[spur_core::node::Node]) {
        let names: HashSet<&str> = nodes.iter().map(|n| n.name.as_str()).collect();
        self.pending.retain(|n, _| names.contains(n.as_str()));
        self.corrected.retain(|n| names.contains(n.as_str()));
        self.backoff.retain(|n, _| names.contains(n.as_str()));
    }

    /// Success is never taken from the stop reply, which can claim a stop that did not happen.
    fn settle(&mut self, node: &str, live: Option<&ComponentStatus>) -> Option<Decision> {
        let live = live?;
        let active = live.state == "active";
        let Some(clean) = self.pending.get_mut(node) else {
            if active && self.corrected.remove(node) {
                return Some(Decision::Recurred(node.to_string()));
            }
            return None;
        };
        if active {
            let decision = if *clean == 0 {
                Decision::Refuse(node.to_string(), Refusal::StopUnconfirmed)
            } else {
                Decision::Recurred(node.to_string())
            };
            self.pending.remove(node);
            return Some(decision);
        }
        *clean += 1;
        if *clean < CLEAN_VISITS_TO_CORRECT {
            return None;
        }
        self.pending.remove(node);
        self.corrected.insert(node.to_string());
        Some(Decision::Corrected(node.to_string()))
    }
}

/// The drift decisions for one probed slice: what to report, which stray to stop, and why any
/// confirmed stray is left running. Pure, so the wiring is unit-tested without agents; the
/// checks that need Raft or a fresh record run in [`stop_stray`] just before the stop.
fn decide(
    state: &K0sClusterState,
    slice: &[&spur_core::node::Node],
    statuses: &HashMap<String, ComponentStatus>,
    tracker: &mut DriftTracker,
    correction: &mut Correction,
    enabled: bool,
    now: Instant,
) -> Vec<Decision> {
    let mut out = Vec::new();
    let mut stop_chosen = false;
    // A member with no role yet is not a candidate, so it is never visited to be forgotten.
    let members: Vec<String> = correction
        .pending
        .keys()
        .chain(correction.corrected.iter())
        .filter(|n| state.is_member(n))
        .cloned()
        .collect();
    for name in members {
        correction.forget(&name);
    }
    for node in slice {
        let name = &node.name;
        let live = statuses.get(name);
        if node.k0s_role.is_some() {
            correction.forget(name);
        }
        let settled = correction.settle(name, live);
        let just_settled = settled.is_some();
        out.extend(settled);
        let drift = classify(node, state, live);
        // An unreachable node is no evidence of a stray, so it leaves the breaker's count too.
        if drift == Drift::OutOfScope && is_stoppable(node, live) {
            tracker.stoppable.insert(name.clone());
        } else {
            tracker.stoppable.remove(name);
        }
        let newly = tracker.observe(name, drift);
        if let Some(kind) = newly {
            out.push(Decision::Report(name.clone(), kind));
        }
        if just_settled {
            continue;
        }
        let confirmed_stray = drift == Drift::OutOfScope
            && tracker.confirmed(name) == Some(Drift::OutOfScope)
            && node.k0s_role.is_none()
            && !correction.pending.contains_key(name);
        if !confirmed_stray {
            continue;
        }
        let Some(live) = live else { continue };
        let standing = if !enabled {
            Some(Refusal::Disabled)
        } else if live.role != "worker" {
            Some(Refusal::ControlPlane)
        } else if !live.spurd_owned {
            Some(Refusal::NotSpurdOwned)
        } else {
            None
        };
        if let Some(reason) = standing {
            if newly.is_some() {
                out.push(Decision::Refuse(name.clone(), reason));
            }
            continue;
        }
        let refusal = if tracker.breaker_tripped() {
            Some(Refusal::CircuitBreaker)
        } else if stop_chosen {
            Some(Refusal::Throttled)
        } else if !correction.budget_left(now) {
            Some(Refusal::Budget)
        } else if correction.backing_off(name, now) {
            Some(Refusal::Backoff)
        } else {
            None
        };
        match refusal {
            Some(reason) => out.push(Decision::Refuse(name.clone(), reason)),
            None => {
                stop_chosen = true;
                out.push(Decision::Stop(name.clone()));
            }
        }
    }
    out
}

/// Whether the record still calls for stopping `node`: re-read right before the stop so an
/// admin change since the decision (an `add-nodes`, a drain, a teardown) wins.
fn stop_still_warranted(
    node: Option<&spur_core::node::Node>,
    state: &K0sClusterState,
    removing: &HashSet<String>,
) -> bool {
    let Some(node) = node else { return false };
    node.k0s_role.is_none()
        && !state.is_member(&node.name)
        && matches!(state.phase, K0sPhase::Ready | K0sPhase::Degraded)
        && !state.reset_requested
        && !removing.contains(&node.name)
        && !held_out(node.state)
}

/// The consensus checks a stop needs, behind a trait so the stop path is tested without Raft.
trait Leadership {
    async fn confirm(&self) -> bool;
    fn term(&self) -> u64;
}

impl Leadership for RaftHandle {
    async fn confirm(&self) -> bool {
        // Drift handling runs inline on the reconcile loop; a stalled quorum round must not hold
        // up mesh pushes, converge and teardown behind it.
        tokio::time::timeout(AGENT_TIMEOUT, self.ensure_leader())
            .await
            .unwrap_or(false)
    }

    fn term(&self) -> u64 {
        self.current_term()
    }
}

/// The record a stop is re-checked against just before it is sent. `removing` holds every node the
/// stop must leave alone: those mid-removal and those a job cluster lists.
struct StopRecord<'a> {
    node: Option<&'a spur_core::node::Node>,
    state: &'a K0sClusterState,
    removing: &'a HashSet<String>,
}

/// Nodes a stop must skip: mid-removal ones, plus any a job cluster listed after the probe, whose
/// k0s belongs to that cluster rather than being a stray.
fn nodes_to_leave_alone(
    removing: &HashSet<String>,
    job_clusters: &[K8sJobCluster],
) -> HashSet<String> {
    let mut out = job_member_nodes(job_clusters);
    out.extend(removing.iter().cloned());
    out
}

/// Stop a stray `decide` chose. Free checks run before the quorum round, and budget is spent
/// only on a stop that is actually sent.
async fn stop_stray<L, F, Fut>(
    leader: &L,
    term: u64,
    record: StopRecord<'_>,
    correction: &mut Correction,
    now: Instant,
    send: F,
) -> Result<(), Refusal>
where
    L: Leadership,
    F: FnOnce(String) -> Fut,
    Fut: std::future::Future<Output = Result<(), StopError>>,
{
    let Some(node) = record
        .node
        .filter(|n| stop_still_warranted(Some(n), record.state, record.removing))
    else {
        return Err(Refusal::RecordChanged);
    };
    let Some(endpoint) = node_endpoint(node) else {
        warn!(node = %node.name, "stray has no agent address; cannot stop it");
        return Err(Refusal::StopFailed);
    };
    if !leader.confirm().await {
        return Err(Refusal::NotLeader);
    }
    if leader.term() != term {
        return Err(Refusal::TermChange);
    }
    correction.record_stop(&node.name, now);
    match send(endpoint).await {
        // A slow `systemctl disable --now` can outlast the RPC bound; the next probe decides.
        Ok(()) | Err(StopError::TimedOut) => {
            correction.pending.insert(node.name.clone(), 0);
            Ok(())
        }
        Err(StopError::Failed(detail)) => {
            warn!(node = %node.name, detail = %detail, "stopping stray k0s failed");
            Err(Refusal::StopFailed)
        }
    }
}

/// A new term means another leader may have acted, so sightings and stop bookkeeping start over.
fn reset_on_new_term(term: u64, tracker: &mut DriftTracker, correction: &mut Correction) {
    if correction.term == Some(term) {
        return;
    }
    *tracker = DriftTracker::default();
    *correction = Correction {
        term: Some(term),
        ..Default::default()
    };
}

/// The nodes a cluster's drift check looks at: un-roled nodes (possible strays) and its own roled
/// nodes. A node roled in another cluster is that cluster's to check.
fn drift_scope(
    mut nodes: Vec<spur_core::node::Node>,
    key: ClusterKey,
) -> Vec<spur_core::node::Node> {
    nodes.retain(|n| n.k0s_role.is_none() || n.k0s_cluster_job == key.owner_job());
    nodes
}

/// [`drift_scope`] minus the nodes a job cluster lists: until a job cluster's k0s is up, its
/// member looks like a stray worker to the legacy check, which would stop it.
fn scope_for_drift(
    nodes: Vec<spur_core::node::Node>,
    key: ClusterKey,
    job_members: &HashSet<String>,
) -> Vec<spur_core::node::Node> {
    let mut nodes = drift_scope(nodes, key);
    if key == ClusterKey::Legacy {
        nodes.retain(|n| !job_members.contains(&n.name));
    }
    nodes
}

/// Probe one slice of the fleet, report drift two successive readings agree on, and stop a
/// confirmed stray when every guard allows it.
async fn detect_drift(
    cluster: &ClusterManager,
    raft: &RaftHandle,
    key: ClusterKey,
    tracker: &mut DriftTracker,
    correction: &mut Correction,
) {
    let term = raft.current_term();
    reset_on_new_term(term, tracker, correction);
    let enabled = cluster.config().cluster.k8s_drift_correction;
    let Some(state) = cluster.k8s_cluster_state(key) else {
        return;
    };
    let job_members = job_member_nodes(&cluster.k8s_job_clusters());
    let nodes = scope_for_drift(cluster.get_nodes(), key, &job_members);
    correction.retain_nodes(&nodes);
    let slice = tracker.next_probe(&state, &nodes, &cluster.k0s_removals_in_flight());
    let statuses = fetch_component_statuses(&slice).await;
    let decisions = decide(
        &state,
        &slice,
        &statuses,
        tracker,
        correction,
        enabled,
        Instant::now(),
    );
    let metrics = cluster.k8s_metrics();
    let cluster_name = cluster.config().cluster_name.clone();
    for decision in decisions {
        match decision {
            Decision::Report(node, kind) => {
                let live = statuses.get(&node).cloned().unwrap_or_default();
                let recorded = nodes
                    .iter()
                    .find(|n| n.name == node)
                    .and_then(|n| n.k0s_role);
                warn!(
                    node = %node,
                    kind = kind.label(),
                    recorded_role = %recorded.map(role_str).unwrap_or_default(),
                    live_role = %live.role,
                    live_state = %live.state,
                    spurd_owned = live.spurd_owned,
                    "k0s membership drift"
                );
                metrics.record_drift_detected(&cluster_name, kind.label());
            }
            Decision::Stop(node) => {
                let fresh = cluster.get_node(&node);
                let Some(fresh_state) = cluster.k8s_cluster_state(key) else {
                    continue;
                };
                let removing = nodes_to_leave_alone(
                    &cluster.k0s_removals_in_flight(),
                    &cluster.k8s_job_clusters(),
                );
                let record = StopRecord {
                    node: fresh.as_ref(),
                    state: &fresh_state,
                    removing: &removing,
                };
                let send = |endpoint| send_stop(key, endpoint, node.clone(), false);
                match stop_stray(raft, term, record, correction, Instant::now(), send).await {
                    Ok(()) => info!(node = %node, "stopping stray k0s worker outside the cluster"),
                    Err(reason) => {
                        warn!(node = %node, reason = reason.label(), "stray k0s left running");
                        metrics.record_drift_refused(&cluster_name, reason.label());
                    }
                }
            }
            Decision::Refuse(node, reason) => {
                warn!(node = %node, reason = reason.label(), "stray k0s left running");
                metrics.record_drift_refused(&cluster_name, reason.label());
            }
            Decision::Corrected(node) => {
                info!(node = %node, "stray k0s stayed stopped");
                metrics.record_drift_corrected(&cluster_name, Drift::OutOfScope.label());
            }
            Decision::Recurred(node) => {
                warn!(node = %node, "stray k0s came back after it was stopped");
                metrics.record_drift_recurred(&cluster_name);
            }
        }
    }
}

fn role_str(r: K0sRole) -> String {
    match r {
        K0sRole::Controller => "controller",
        K0sRole::Worker => "worker",
        K0sRole::Single => "single",
    }
    .to_string()
}

/// Per-node status list from persisted (Raft-replicated) k0s state only (no agent round-trip).
pub fn node_statuses(cluster: &ClusterManager, key: ClusterKey) -> Vec<ClusterNodeStatus> {
    cluster
        .k8s_cluster_nodes(key)
        .into_iter()
        .filter_map(|n| {
            let role = n.k0s_role?;
            Some(ClusterNodeStatus {
                node: n.name,
                role: role_str(role),
                component_state: "unknown".to_string(),
                enabled: true,
                reason: n.k0s_last_error.unwrap_or_default(),
            })
        })
        .collect()
}

/// Build the authoritative full-mesh membership from live node inventory: every node that has both
/// joined the WireGuard mesh (non-empty `wg_pubkey`, reported at registration) and been assigned a
/// mesh IP. Each entry carries the node's pod /24, so a native-routing CNI (Calico `bird`) can ride
/// the mesh — the controller is the source of truth for `MeshNode.public_key`/`pod_cidr`, which an
/// operator feeds to `apply_mesh` on each node via `spur net mesh --config`. Nodes not yet on the
/// mesh (no pubkey) are skipped rather than fabricated, so an incomplete membership is never emitted.
pub fn build_mesh_membership(
    cluster: &ClusterManager,
    wg_enabled: bool,
    mesh_cidr: &str,
    mesh_interface: &str,
) -> MeshMembership {
    // Peer endpoints only matter under WireGuard; when the mesh is off, skip the `wg` shell-out
    // entirely (it would just error every reconcile tick). Otherwise snapshot the controller's
    // peer→endpoint table so worker↔worker peers get an endpoint (net join only wires
    // worker→controller). Log on failure — an empty table silently regresses to hub-and-spoke.
    let endpoints = if wg_enabled {
        spur_net::wireguard::peer_endpoints(mesh_interface).unwrap_or_else(|e| {
            warn!(
                interface = %mesh_interface, error = %e,
                "could not read WireGuard peer endpoints; mesh membership will omit them, so \
                 worker↔worker tunnels may fall back to hub-and-spoke"
            );
            std::collections::HashMap::new()
        })
    } else {
        std::collections::HashMap::new()
    };
    mesh_from_nodes(cluster.get_nodes(), mesh_cidr, &endpoints)
}

/// Pure core of [`build_mesh_membership`] (testable without a `ClusterManager`).
///
/// Includes any meshed node (non-empty `wg_pubkey`) with a known mesh IP — its `k0s_mesh_ip` if it
/// has a role, else its advertised address when that falls inside `mesh_cidr` — so controller/login
/// nodes stay in membership. `endpoints` supplies each peer's underlay endpoint for worker↔worker.
fn mesh_from_nodes(
    nodes: Vec<spur_core::node::Node>,
    mesh_cidr: &str,
    endpoints: &std::collections::HashMap<String, String>,
) -> MeshMembership {
    let mut nodes: Vec<MeshNode> = nodes
        .into_iter()
        .filter_map(|n| {
            let public_key = n.wg_pubkey.clone().filter(|k| !k.is_empty())?;
            let mesh_ip = match n.k0s_mesh_ip.clone() {
                Some(ip) => ip,
                None => real_mesh_address(&n, mesh_cidr).ok().flatten()?.to_string(),
            };
            let endpoint = endpoints.get(&public_key).cloned().unwrap_or_default();
            Some(MeshNode {
                hostname: n.name,
                public_key,
                mesh_ip,
                endpoint,
                pod_cidr: n.k0s_pod_cidr.clone(),
            })
        })
        .collect();
    // Sort numerically by IPv4 — a string sort orders "10.44.0.10" before "10.44.0.2", producing
    // spurious membership diffs (and unnecessary ApplyMesh pushes) between ticks.
    nodes.sort_by(|a, b| {
        a.mesh_ip
            .parse::<std::net::Ipv4Addr>()
            .ok()
            .cmp(&b.mesh_ip.parse::<std::net::Ipv4Addr>().ok())
            .then_with(|| a.mesh_ip.cmp(&b.mesh_ip))
    });
    MeshMembership { nodes }
}

/// Resolve a node's agent endpoint (`http://addr:port`), or None if it has no address.
pub(crate) fn agent_endpoint(cluster: &ClusterManager, node: &str) -> Option<String> {
    node_endpoint(&cluster.get_node(node)?)
}

/// [`agent_endpoint`] for a node snapshot already in hand.
fn node_endpoint(node: &spur_core::node::Node) -> Option<String> {
    let addr = node.address.as_ref()?;
    Some(format!("http://{}:{}", addr, node.port))
}

/// Dial a healthy control-plane agent, timing out per `AGENT_TIMEOUT`. Tries the bootstrap node
/// first (its k0s API answers admin/token RPCs) then any other control plane, so admin/kubeconfig/
/// token minting survive the loss of a single control plane while etcd quorum holds. Errors if no
/// control-plane node is assigned yet or none is reachable.
async fn connect_control_plane(
    cluster: &ClusterManager,
    key: ClusterKey,
) -> anyhow::Result<SlurmAgentClient<crate::agent_client::AgentChannel>> {
    let Some(state) = cluster.k8s_cluster_state(key) else {
        return Err(match key {
            ClusterKey::Job(id) => NoSuchCluster(id).into(),
            ClusterKey::Legacy => anyhow::anyhow!("no legacy cluster state"),
        });
    };
    let mut candidates = control_plane_candidates(cluster, key, &state);
    if candidates.is_empty() {
        anyhow::bail!("no control-plane node assigned yet");
    }
    // Bootstrap node first (stable admin endpoint), then the rest as failover.
    if let Some(boot) = &state.control_plane_node {
        if let Some(pos) = candidates.iter().position(|n| n == boot) {
            candidates.swap(0, pos);
        }
    }
    let mut last_err = String::new();
    for cp in &candidates {
        let Some(endpoint) = agent_endpoint(cluster, cp) else {
            last_err = format!("control-plane node {cp} has no agent address");
            continue;
        };
        match tokio::time::timeout(AGENT_TIMEOUT, crate::agent_client::connect(endpoint)).await {
            Ok(Ok(client)) => return Ok(client),
            Ok(Err(e)) => last_err = format!("connect to control-plane agent {cp} failed: {e}"),
            Err(_) => last_err = format!("connect to control-plane agent {cp} timed out"),
        }
    }
    anyhow::bail!("no reachable control-plane agent ({last_err})")
}

/// The nodes a control-plane dial may try. A record that names another cluster's node, or a node
/// without a control-plane role in this cluster, must never lead a dial there.
fn control_plane_candidates(
    cluster: &ClusterManager,
    key: ClusterKey,
    state: &K0sClusterState,
) -> Vec<String> {
    let own = control_plane_nodes_of(cluster, key);
    let mut candidates = state.controllers();
    candidates.retain(|n| own.contains(n));
    candidates
}

/// The nodes that hold a control-plane role in this cluster.
fn control_plane_nodes_of(cluster: &ClusterManager, key: ClusterKey) -> HashSet<String> {
    cluster
        .k8s_cluster_nodes(key)
        .into_iter()
        .filter(|n| matches!(n.k0s_role, Some(K0sRole::Controller | K0sRole::Single)))
        .map(|n| n.name)
        .collect()
}

fn join_token_request(key: ClusterKey, role: &str) -> CreateK0sJoinTokenRequest {
    CreateK0sJoinTokenRequest {
        role: role.to_string(),
        expiry_seconds: 0, // k0s default lifetime
        cluster_job_id: key.agent_job_id(),
    }
}

fn admin_kubeconfig_request(key: ClusterKey) -> GetKubeconfigRequest {
    GetKubeconfigRequest {
        cluster_job_id: key.agent_job_id(),
        ..Default::default()
    }
}

fn user_kubeconfig_request(
    key: ClusterKey,
    user: &str,
    namespace: &str,
    service_account: &str,
) -> GetKubeconfigRequest {
    GetKubeconfigRequest {
        user: user.to_string(),
        namespace: namespace.to_string(),
        service_account: service_account.to_string(),
        cluster_job_id: key.agent_job_id(),
    }
}

/// Mint a join token of `role` ("worker" | "controller") from a control-plane agent (`k0s token
/// create --role <role>`). Errors until a control-plane component is up (its k0s API must answer);
/// the caller retries. A controller token lets a secondary CP join the bootstrap's etcd quorum.
async fn mint_join_token(
    cluster: &ClusterManager,
    key: ClusterKey,
    role: &str,
) -> anyhow::Result<String> {
    let mint = async {
        let mut client = connect_control_plane(cluster, key).await?;
        let resp = client
            .create_k0s_join_token(join_token_request(key, role))
            .await
            .map_err(|e| anyhow::anyhow!("create_k0s_join_token RPC failed: {e}"))?;
        Ok(resp.into_inner().join_token)
    };
    bound_job_cluster_call(key, AGENT_TIMEOUT, mint).await
}

/// A job cluster's agent call, bounded as a whole so one control-plane agent that accepts and never
/// answers cannot stall every other cluster's reconcile or teardown.
async fn bound_job_cluster_call<T>(
    key: ClusterKey,
    limit: Duration,
    call: impl std::future::Future<Output = anyhow::Result<T>>,
) -> anyhow::Result<T> {
    if key == ClusterKey::Legacy {
        return call.await;
    }
    tokio::time::timeout(limit, call)
        .await
        .map_err(|_| anyhow::anyhow!("no answer from the control-plane agent within {limit:?}"))?
}

/// Fetch the admin kubeconfig from the control-plane node's agent (`k0s kubeconfig admin`), for the
/// ClusterKubeconfig RPC. Errors if there is no control-plane node yet or it is unreachable.
pub async fn fetch_admin_kubeconfig(
    cluster: &ClusterManager,
    key: ClusterKey,
) -> anyhow::Result<String> {
    let mut client = connect_control_plane(cluster, key).await?;
    let resp = client
        .get_kubeconfig(admin_kubeconfig_request(key))
        .await
        .map_err(|e| anyhow::anyhow!("get_kubeconfig RPC failed: {e}"))?;
    Ok(resp.into_inner().kubeconfig)
}

/// Mint a namespace-scoped kubeconfig for a SPUR user: the control-plane agent ensures the
/// ServiceAccount exists in the account namespace and mints a bound token. `namespace` + `sa` are
/// derived by the caller from the user's account via `spur_core::quota_names`.
pub async fn fetch_user_kubeconfig(
    cluster: &ClusterManager,
    key: ClusterKey,
    user: &str,
    namespace: &str,
    service_account: &str,
) -> anyhow::Result<String> {
    let mut client = connect_control_plane(cluster, key).await?;
    let resp = client
        .get_kubeconfig(user_kubeconfig_request(
            key,
            user,
            namespace,
            service_account,
        ))
        .await
        .map_err(|e| anyhow::anyhow!("get_kubeconfig (scoped) RPC failed: {e}"))?;
    Ok(resp.into_inner().kubeconfig)
}

/// A node's live k0s component as its agent reports it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct ComponentStatus {
    role: String,
    state: String,
    enabled: bool,
    /// The unit was written by spurd; agents that predate the field report false.
    spurd_owned: bool,
    /// The name the node's kubelet registers under; empty from agents that predate the field.
    kubernetes_node_name: String,
    /// The cluster job the agent's component belongs to; 0 when none is recorded, and from
    /// agents that predate the field.
    cluster_job_id: JobId,
}

impl ComponentStatus {
    /// Whether the component is up for cluster `key`. A job cluster counts only its own
    /// component: an agent active for another owner, or none, is not hosting this cluster.
    fn is_active_for(&self, key: ClusterKey) -> bool {
        self.state == "active"
            && (key == ClusterKey::Legacy || self.cluster_job_id == key.agent_job_id())
    }
}

/// The members whose component is up for cluster `key`.
fn active_members(statuses: &HashMap<String, ComponentStatus>, key: ClusterKey) -> HashSet<String> {
    statuses
        .iter()
        .filter(|(_, status)| status.is_active_for(key))
        .map(|(name, _)| name.clone())
        .collect()
}

/// The component state as cluster `key` sees it: a component active for another owner reads as
/// `inactive`, so the member is started and the agent's refusal, if any, is recorded.
fn state_for_cluster(status: Option<&ComponentStatus>, key: ClusterKey) -> Option<String> {
    let status = status?;
    if status.state == "active" && !status.is_active_for(key) {
        return Some("inactive".to_string());
    }
    Some(status.state.clone())
}

/// Query a node's live k0s component via its agent, with a timeout. Returns None if the node is
/// unreachable or has no component yet.
async fn fetch_component_status(cluster: &ClusterManager, node: &str) -> Option<ComponentStatus> {
    query_component_status(agent_endpoint(cluster, node)?).await
}

/// `fetch_component_status` for every node at once, so a tick waits one `AGENT_TIMEOUT` however
/// many agents are slow. Unreachable nodes are absent from the result.
async fn fetch_component_statuses(
    nodes: &[&spur_core::node::Node],
) -> HashMap<String, ComponentStatus> {
    let mut set = tokio::task::JoinSet::new();
    for node in nodes {
        let Some(endpoint) = node_endpoint(node) else {
            continue;
        };
        let name = node.name.clone();
        set.spawn(async move { (name, query_component_status(endpoint).await) });
    }
    let mut out = HashMap::new();
    while let Some(joined) = set.join_next().await {
        match joined {
            Ok((name, Some(status))) => {
                out.insert(name, status);
            }
            Ok((_, None)) => {}
            Err(e) => warn!(error = %e, "k0s status probe task panicked"),
        }
    }
    out
}

/// A cluster member as the joined rule sees it.
pub(crate) struct JoinMember {
    pub name: String,
    pub role: Option<K0sRole>,
    /// Lowercased: Kubernetes node names are, and the API's names are lowercased to match.
    pub kubernetes_name: String,
}

impl JoinMember {
    /// `reported` is the Kubernetes node name the member's agent reports; an agent that predates
    /// the field reports none, and then the Spur node name is the best guess.
    pub(crate) fn new(name: &str, role: Option<K0sRole>, reported: &str) -> Self {
        let kubernetes_name = if reported.is_empty() { name } else { reported };
        Self {
            name: name.to_string(),
            role,
            kubernetes_name: kubernetes_name.to_lowercase(),
        }
    }

    fn needs_api(&self) -> bool {
        matches!(self.role, Some(K0sRole::Worker | K0sRole::Single))
    }
}

/// Which members have joined: a control-plane member when its component is active; a worker or
/// single-node member also when the API lists its Kubernetes node Ready. `None` ready set (the
/// list was unavailable) means no worker has joined; a member without a role never has.
pub(crate) fn joined_members(
    members: &[JoinMember],
    active: &HashSet<String>,
    ready: Option<&HashSet<String>>,
) -> HashSet<String> {
    members
        .iter()
        .filter(|m| active.contains(&m.name))
        .filter(|m| match m.role {
            Some(K0sRole::Controller) => true,
            Some(K0sRole::Worker | K0sRole::Single) => {
                ready.is_some_and(|ready| ready.contains(&m.kubernetes_name))
            }
            None => false,
        })
        .map(|m| m.name.clone())
        .collect()
}

/// The `(Spur node, Kubernetes node)` pairs of members whose component is active but whose
/// Kubernetes node the API did not list Ready.
pub(crate) fn active_but_not_ready(
    members: &[JoinMember],
    active: &HashSet<String>,
    joined: &HashSet<String>,
) -> Vec<(String, String)> {
    members
        .iter()
        .filter(|m| m.needs_api() && active.contains(&m.name) && !joined.contains(&m.name))
        .map(|m| (m.name.clone(), m.kubernetes_name.clone()))
        .collect()
}

fn ready_node_names(nodes: Vec<K8sNodeCondition>) -> HashSet<String> {
    nodes
        .into_iter()
        .filter(|n| n.ready)
        .map(|n| n.name.to_lowercase())
        .collect()
}

/// The Kubernetes nodes the job cluster's API reports Ready, or why its control plane could not
/// say (not up yet, unreachable, refused).
async fn ready_kubernetes_nodes(
    cluster: &ClusterManager,
    job: JobId,
) -> Result<HashSet<String>, String> {
    let mut client = connect_control_plane(cluster, ClusterKey::Job(job))
        .await
        .map_err(|e| format!("no control-plane agent: {e:#}"))?;
    let request = ListK8sNodesRequest {
        cluster_job_id: job,
    };
    let response = tokio::time::timeout(LIST_NODES_WAIT, client.list_k8s_nodes(request))
        .await
        .map_err(|_| format!("no answer within {}s", LIST_NODES_WAIT.as_secs()))?
        .map_err(|status| format!("{}: {}", status.code(), status.message()))?;
    Ok(ready_node_names(response.into_inner().nodes))
}

/// What one evaluation of a job cluster's membership found.
#[derive(Debug, Default)]
pub(crate) struct JoinReport {
    pub joined: HashSet<String>,
    /// Active workers the API did not list Ready, as `(Spur node, Kubernetes node)`.
    pub not_ready: Vec<(String, String)>,
    /// Why the node list was unavailable, when a member needed it and it was.
    pub list_error: Option<String>,
}

/// The members of job cluster `job` that have joined (see [`joined_members`]). One
/// `ListK8sNodes` call per evaluation, and only when an active member needs it.
pub(crate) async fn joined_nodes(
    cluster: &ClusterManager,
    job: JobId,
    names: &[String],
) -> JoinReport {
    let nodes: Vec<spur_core::node::Node> =
        names.iter().filter_map(|n| cluster.get_node(n)).collect();
    let refs: Vec<&spur_core::node::Node> = nodes.iter().collect();
    let statuses = fetch_component_statuses(&refs).await;
    let active = active_members(&statuses, ClusterKey::Job(job));
    let members: Vec<JoinMember> = names
        .iter()
        .map(|name| {
            let reported = statuses
                .get(name)
                .map_or("", |s| s.kubernetes_node_name.as_str());
            JoinMember::new(
                name,
                cluster.get_node(name).and_then(|n| n.k0s_role),
                reported,
            )
        })
        .collect();
    let needs_api = members
        .iter()
        .any(|m| m.needs_api() && active.contains(&m.name));
    let (ready, list_error) = if needs_api {
        match ready_kubernetes_nodes(cluster, job).await {
            Ok(ready) => (Some(ready), None),
            Err(error) => (None, Some(error)),
        }
    } else {
        (None, None)
    };
    let joined = joined_members(&members, &active, ready.as_ref());
    let not_ready = if ready.is_some() {
        active_but_not_ready(&members, &active, &joined)
    } else {
        Vec::new()
    };
    JoinReport {
        joined,
        not_ready,
        list_error,
    }
}

async fn query_component_status(endpoint: String) -> Option<ComponentStatus> {
    let fut = async {
        let mut client = crate::agent_client::connect(endpoint).await.ok()?;
        let resp = client
            .get_cluster_component_status(GetClusterComponentStatusRequest {})
            .await
            .ok()?;
        let r = resp.into_inner();
        Some(ComponentStatus {
            role: r.role,
            state: r.component_state,
            enabled: r.enabled,
            spurd_owned: r.spurd_owned,
            kubernetes_node_name: r.kubernetes_node_name,
            cluster_job_id: r.cluster_job_id,
        })
    };
    tokio::time::timeout(AGENT_TIMEOUT, fut)
        .await
        .ok()
        .flatten()
}

async fn fetch_component_state(cluster: &ClusterManager, node: &str) -> Option<String> {
    fetch_component_status(cluster, node).await.map(|s| s.state)
}

/// [`fetch_component_state`] as cluster `key` sees it (see [`state_for_cluster`]).
async fn fetch_cluster_component_state(
    cluster: &ClusterManager,
    key: ClusterKey,
    node: &str,
) -> Option<String> {
    let status = fetch_component_status(cluster, node).await;
    state_for_cluster(status.as_ref(), key)
}

/// The address Calico/kubelet should use for `node`: its mesh IP when the mesh is configured
/// (`mesh_native`), else its real underlay address — a `k0s_mesh_ip` handed out with the mesh
/// disabled is a pool-allocated address never bound to any interface, so it must not be used.
/// `kubelet --node-ip` requires a literal IP (unlike `Node.address`, which may be an FQDN), so the
/// underlay branch only returns a value that parses as one.
fn calico_node_address(mesh_native: bool, node: &spur_core::node::Node) -> Option<&str> {
    if mesh_native {
        node.k0s_mesh_ip.as_deref()
    } else {
        node.address
            .as_deref()
            .filter(|addr| addr.parse::<std::net::IpAddr>().is_ok())
    }
}

/// `node`'s k0s controller config: CIDRs for either CNI, plus calico's API on its
/// [`calico_node_address`] (and the `bird`/`vxlan` mode to match) once that address is known.
/// Only Calico rides the mesh ([`ClusterNetworking::mesh_native`]); kube-router tunnels over the
/// underlay and never sees the mesh IP.
fn controller_k0s_config(
    net: &ClusterNetworking,
    node: &spur_core::node::Node,
    cp_count: usize,
) -> String {
    let mesh_native = net.mesh_native();
    let (api, sans) = if net.cni == "calico" {
        let api = calico_node_address(mesh_native, node);
        let mut sans = Vec::new();
        if let Some(api) = api {
            sans.push(api.to_string());
            if let Some(addr) = &node.address {
                if addr != api {
                    sans.push(addr.clone());
                }
            }
        }
        (api, sans)
    } else {
        (None, Vec::new())
    };
    let cni_mtu = (net.cni == "calico").then_some(net.cni_mtu);
    spur_core::k0s::k0s_controller_config_yaml(
        &net.cni,
        &net.pod_cidr,
        &net.service_cidr,
        cni_mtu,
        api,
        &sans,
        cp_count,
        mesh_native,
        net.kubelet_pulls,
    )
}

/// One convergence pass: start any assigned component not yet active and, once the control-plane
/// quorum is up, mark the cluster Ready (partial-Ready — workers keep converging in the background).
/// `starts` caches each worker's minted join token across ticks so we mint once per join, and
/// reads start results back so a failing node is recorded and, in `ready`, spaced out.
/// Returns the error count for this pass (currently join-token mint failures, surfaced via
/// `spur_k8s_reconcile_errors_total`) plus the set of control-plane nodes observed `active` this
/// pass, so the caller can decide the degrade/Ready edge without a second per-node status sweep.
async fn converge_provisioning(
    cluster: &ClusterManager,
    net: &ClusterNetworking,
    key: ClusterKey,
    starts: &mut StartTracker,
) -> (u64, HashSet<String>) {
    let mut errors = 0u64;
    let Some(phase) = cluster.k8s_cluster_state(key).map(|state| state.phase) else {
        return (errors, HashSet::new());
    };
    let now = Instant::now();
    starts.absorb_outcomes(cluster, key, phase, now);
    let assigned = cluster.k8s_cluster_nodes(key);
    starts
        .backoff
        .retain(|name, _| assigned.iter().any(|n| &n.name == name));
    if assigned.is_empty() {
        starts.join_tokens.clear();
        return (errors, HashSet::new());
    }
    let Some(bootstrap) = cluster
        .k8s_cluster_state(key)
        .map(|state| state.bootstrap())
    else {
        return (errors, HashSet::new());
    };
    let Some(cp_count) = cluster
        .k8s_cluster_state(key)
        .map(|state| state.controllers().len())
    else {
        return (errors, HashSet::new());
    };
    let mut bootstrap_active = false;
    // Active control-plane nodes this tick: Ready is gated on their quorum (partial-Ready), not on
    // every worker being up.
    let mut active_cp: HashSet<String> = HashSet::new();
    // Bootstrap control-plane first: it seeds etcd (tokenless) and its k0s API must answer before any
    // secondary control-plane or worker can mint a join token. A Single node is always the bootstrap.
    for node in &assigned {
        let role = node.k0s_role.expect("assigned above");
        if role == K0sRole::Worker {
            continue;
        }
        let is_bootstrap = role == K0sRole::Single || bootstrap.as_deref() == Some(&node.name);
        if !is_bootstrap {
            continue;
        }
        let component = fetch_cluster_component_state(cluster, key, &node.name).await;
        if component.as_deref() == Some("active") {
            bootstrap_active = true;
            active_cp.insert(node.name.clone());
            starts.on_active(&node.name);
            clear_node_error(cluster, key, node);
            continue;
        }
        if !starts.may_start(node, phase, now) {
            continue;
        }
        starts.note_failed_unit(cluster, node, component.as_deref(), phase, now);
        // The bootstrap seeds etcd — no join token. Its k0s config pins the CIDRs and CNI mode for
        // the whole cluster.
        let k0s_config = Some(controller_k0s_config(net, node, cp_count));
        let request = start_request(key, role_str(role), None, k0s_config, None);
        spawn_start_component(cluster, starts, &node.name, request);
    }
    // Don't mint join tokens for secondary CPs / workers until the bootstrap's etcd is seeded and its
    // API answers: a controller token minted before then would race the quorum. But if a quorum of
    // control planes is already active (e.g. the bootstrap died after secondaries joined), the cluster
    // is still usable — flip it Ready before returning rather than pinning it in Provisioning forever.
    if !bootstrap_active {
        maybe_mark_ready(cluster, key, &active_cp);
        return (errors, active_cp);
    }
    // Secondary CPs join the etcd quorum with a `controller` token, then workers with a `worker`
    // token; both mint from a healthy CP agent, and a minting error just retries next tick.
    for node in &assigned {
        let role = node.k0s_role.expect("assigned above");
        let is_bootstrap = role == K0sRole::Single || bootstrap.as_deref() == Some(&node.name);
        if is_bootstrap {
            continue; // handled above
        }
        let component = fetch_cluster_component_state(cluster, key, &node.name).await;
        if component.as_deref() == Some("active") {
            starts.join_tokens.remove(&node.name); // joined — drop the cached token
            if role == K0sRole::Controller {
                active_cp.insert(node.name.clone());
            }
            starts.on_active(&node.name);
            clear_node_error(cluster, key, node);
            continue;
        }
        if !starts.may_start(node, phase, now) {
            continue;
        }
        let token_role = if role == K0sRole::Controller {
            "controller"
        } else {
            "worker"
        };
        // For Calico, pin the node's kubelet node-ip to whichever address it's actually running on;
        // kube-router picks the underlay address itself.
        let node_ip = if net.cni == "calico" {
            calico_node_address(net.mesh_native(), node).map(String::from)
        } else {
            None
        };
        // A secondary control-plane also needs its own generated k0s config (API SANs per calico_node_address).
        let k0s_config = if role == K0sRole::Controller {
            Some(controller_k0s_config(net, node, cp_count))
        } else {
            None
        };
        // Mint the join token once and cache it: re-minting every tick churns k0s server tokens and
        // races the join. Reuse the cached token on later ticks until the node joins.
        let token = match starts.join_tokens.get(&node.name) {
            Some(cached) => cached.clone(),
            None => match mint_join_token(cluster, key, token_role).await {
                Ok(token) => {
                    starts.join_tokens.insert(node.name.clone(), token.clone());
                    token
                }
                Err(e) => {
                    warn!(node = %node.name, error = %e, "could not mint {token_role} join token yet; will retry");
                    errors += 1;
                    continue;
                }
            },
        };
        starts.note_failed_unit(cluster, node, component.as_deref(), phase, now);
        let request = start_request(key, role_str(role), Some(token), k0s_config, node_ip);
        spawn_start_component(cluster, starts, &node.name, request);
    }
    maybe_mark_ready(cluster, key, &active_cp);
    (errors, active_cp)
}

/// Whether a loop write may move a cluster out of `current`. A job cluster's `Down` is final, so
/// the write would be dropped and a log line about it false.
fn may_write_phase(key: ClusterKey, current: K0sPhase) -> bool {
    current != K0sPhase::Down || matches!(key, ClusterKey::Legacy)
}

/// Flip the cluster to `Ready` on the edge when the control-plane quorum is active (partial-Ready).
/// A cluster whose control plane is up is usable; stragglers keep converging on later ticks (the
/// reconcile loop also runs while Ready). Only transitions on the edge, so an already-Ready cluster
/// does not churn a WAL write + log line each tick. Shared by both the bootstrap-down early return
/// and the end of `converge_provisioning` so the quorum decision lives in one place.
fn maybe_mark_ready(cluster: &ClusterManager, key: ClusterKey, active_cp: &HashSet<String>) {
    let Some(cp_set) = cluster
        .k8s_cluster_state(key)
        .map(|state| state.controllers())
    else {
        return;
    };
    if control_plane_quorum_met(&cp_set, active_cp)
        && cluster.k8s_cluster_state(key).is_some_and(|state| {
            state.phase != K0sPhase::Ready && may_write_phase(key, state.phase)
        })
    {
        match write_phase(cluster, key, K0sPhase::Ready, None) {
            Ok(()) => info!(
                control_planes_active = active_cp.len(),
                "k0s control-plane quorum reached -> Ready (workers converge in background)"
            ),
            Err(e) => warn!(error = %e, "failed to mark k0s cluster Ready"),
        }
    }
}

/// Whether a quorum of the control-plane set has its k0s unit `active`: at least `quorum(cp_set.len())`
/// of the control-plane nodes are in `active`. This is measured from systemd unit liveness (a proxy
/// for etcd quorum, not a direct etcd health check) and is what makes the cluster usable, so the
/// reconcile loop gates `Ready` on it (partial-Ready: workers converge in background). An empty
/// control-plane set is never a quorum.
fn control_plane_quorum_met(cp_set: &[String], active: &HashSet<String>) -> bool {
    let need = spur_core::k0s::quorum(cp_set.len());
    if need == 0 {
        return false;
    }
    let have = cp_set.iter().filter(|n| active.contains(*n)).count();
    have >= need
}

/// Union `add` into the current member set, sorted + deduped. Used to grow a scoped cluster's
/// `member_nodes` online (`spur k8s add-nodes`). Adding an already-present node is a no-op. Callers
/// must not use this to "add" to a whole-inventory cluster (empty `member_nodes` = all nodes) — that
/// would narrow the scope; the RPC handler guards that case.
pub(crate) fn merge_member_nodes(current: &[String], add: &[String]) -> Vec<String> {
    let mut set: HashSet<String> = current.iter().cloned().collect();
    set.extend(add.iter().cloned());
    let mut out: Vec<String> = set.into_iter().collect();
    out.sort();
    out
}

/// Remove `drop` from the current member set, keeping it sorted. Used to shrink a scoped cluster's
/// `member_nodes` online (`spur k8s remove-nodes`). Removing an absent node is a no-op. Note: this
/// can return an empty vec — the caller must not let a scoped cluster shrink to empty, since empty
/// `member_nodes` means "whole inventory" (the RPC handler guards that).
pub(crate) fn subtract_member_nodes(current: &[String], drop: &[String]) -> Vec<String> {
    let drop: HashSet<&String> = drop.iter().collect();
    let mut out: Vec<String> = current
        .iter()
        .filter(|n| !drop.contains(n))
        .cloned()
        .collect();
    out.sort();
    out
}

/// Drop a node's stale degrade reason once it is healthy again, so status reports honestly on retry.
/// Guarded so a converged cluster does not churn a WAL write per tick.
fn clear_node_error(cluster: &ClusterManager, key: ClusterKey, node: &spur_core::node::Node) {
    if node.k0s_last_error.is_none() {
        return;
    }
    if let Err(e) = write_node_error(cluster, key, &node.name, None) {
        warn!(node = %node.name, error = %e, "failed to clear k0s node error");
    }
}

/// Record a node's k0s error reason so it surfaces in `spur k8s status`. A failed WAL write is logged
/// rather than dropped silently — otherwise the reason for a fail-loud abort would vanish on a Raft
/// write error, leaving status with no explanation.
fn record_node_k0s_error(cluster: &ClusterManager, key: ClusterKey, node: &str, reason: &str) {
    if let Err(e) = write_node_error(cluster, key, node, Some(reason.to_string())) {
        warn!(node = %node, error = %e, "failed to record k0s node error");
    }
}

/// Provisioning blew its deadline. Decide by control-plane quorum (partial-Ready), reusing the
/// `active_cp` liveness `converge_provisioning` already gathered this tick (no second status sweep):
/// if a quorum of control planes is active the cluster is usable, so flip it `Ready` right here (the
/// converge early-return path may not have) and let the stragglers keep converging. Only when the
/// quorum is unmet is the cluster truly stuck — record each non-active node's reason, stop its
/// half-started unit (non-reset, keeping the role so `spur k8s up` can retry), and mark `Degraded`.
async fn degrade_stuck_cluster(
    cluster: &ClusterManager,
    net: &ClusterNetworking,
    key: ClusterKey,
    join_tokens: &mut HashMap<String, String>,
    active_cp: &HashSet<String>,
) {
    let timeout_secs = net.provisioning_timeout.as_secs();

    // Partial-Ready: a control-plane quorum means the cluster is usable. Flip Ready (idempotent on
    // the edge) instead of degrading, and leave the stragglers converging.
    let cp_set = cluster
        .k8s_cluster_state(key)
        .map(|state| state.controllers())
        .unwrap_or_default();
    if control_plane_quorum_met(&cp_set, active_cp) {
        maybe_mark_ready(cluster, key, active_cp);
        warn!(
            timeout_secs,
            "k0s provisioning past deadline but control-plane quorum holds; \
             staying up, stragglers keep converging (see `spur k8s status` for per-node reasons)"
        );
        return;
    }

    // Control-plane quorum is unmet: the cluster genuinely cannot come up. Record why each non-active
    // node blocked convergence, stop its half-started unit (keep the role for a retry), and degrade.
    for node in cluster.k8s_cluster_nodes(key) {
        let state = fetch_cluster_component_state(cluster, key, &node.name).await;
        if state.as_deref() == Some("active") {
            clear_node_error(cluster, key, &node);
            continue;
        }
        let observed = state.as_deref().unwrap_or("unreachable");
        let reason = format!("not active after {timeout_secs}s (component {observed})");
        if let Err(e) = write_node_error(cluster, key, &node.name, Some(reason)) {
            warn!(node = %node.name, error = %e, "failed to record k0s node error");
        }
        spawn_stop_component(cluster, key, &node.name, false);
    }
    join_tokens.clear();
    if !cluster
        .k8s_cluster_state(key)
        .is_some_and(|state| may_write_phase(key, state.phase))
    {
        return;
    }
    match write_phase(cluster, key, K0sPhase::Degraded, None) {
        Ok(()) => warn!(
            timeout_secs,
            "k0s provisioning timed out with no control-plane quorum -> Degraded; \
             see `spur k8s status` for per-node reasons"
        ),
        Err(e) => warn!(error = %e, "failed to mark k0s cluster Degraded"),
    }
}

/// Upper bound on a k8s drain RPC: the caller's per-node drain timeout plus slack for the eviction
/// round-trip, so a black-holed control-plane agent can't pin the removal handler indefinitely.
const DRAIN_RPC_SLACK: Duration = Duration::from_secs(30);

/// Cordon + drain a worker's pods via a control-plane agent (which holds the admin kubeconfig). The
/// agent reports a blocked/timed-out drain in-band (`drained=false`); we return that as an error so
/// the caller can decide (retry, or proceed under `--force`). `force` is passed through to the agent
/// (kubectl `--force --disable-eviction`). The whole RPC is bounded (drain timeout + slack) so a
/// hung agent can't stall the serial removal loop.
pub(crate) async fn drain_via_control_plane(
    cluster: &ClusterManager,
    key: ClusterKey,
    node: &str,
    timeout_secs: u32,
    force: bool,
) -> anyhow::Result<()> {
    let mut client = connect_control_plane(cluster, key).await?;
    let agent_default = 120u32;
    let bound = Duration::from_secs(u64::from(if timeout_secs == 0 {
        agent_default
    } else {
        timeout_secs
    })) + DRAIN_RPC_SLACK;
    let resp = tokio::time::timeout(
        bound,
        client.drain_k8s_node(DrainK8sNodeRequest {
            node: node.to_string(),
            timeout_secs,
            force,
        }),
    )
    .await
    .map_err(|_| anyhow::anyhow!("drain_k8s_node RPC for {node} timed out"))?
    .map_err(|e| anyhow::anyhow!("drain_k8s_node RPC failed: {e}"))?
    .into_inner();
    if !resp.drained {
        anyhow::bail!("drain of {node} did not complete: {}", resp.message);
    }
    Ok(())
}

/// Delete a drained+stopped worker's k8s Node object via a control-plane agent. Runs AFTER the
/// component is stopped so the kubelet can't re-register a fresh (uncordoned) node in the gap.
async fn delete_node_via_control_plane(
    cluster: &ClusterManager,
    key: ClusterKey,
    node: &str,
) -> anyhow::Result<()> {
    let mut client = connect_control_plane(cluster, key).await?;
    let resp = tokio::time::timeout(
        AGENT_TIMEOUT,
        client.delete_k8s_node(DeleteK8sNodeRequest {
            node: node.to_string(),
        }),
    )
    .await
    .map_err(|_| anyhow::anyhow!("delete_k8s_node RPC for {node} timed out"))?
    .map_err(|e| anyhow::anyhow!("delete_k8s_node RPC failed: {e}"))?
    .into_inner();
    if !resp.deleted {
        anyhow::bail!("delete of node {node} did not complete: {}", resp.message);
    }
    Ok(())
}

/// Await a StopClusterComponent on a single node (ordered, unlike the fire-and-forget
/// `spawn_stop_component`). Used by online remove, where declassify must not race the stop. The dial
/// and RPC are bounded so a black-holed agent can't hang the removal handler. Returns an error if
/// the RPC fails or the agent reports the stop/reset did not complete.
async fn stop_component_now(
    cluster: &ClusterManager,
    key: ClusterKey,
    node: &str,
    reset: bool,
) -> anyhow::Result<()> {
    request_stop(cluster, key, node, reset)
        .await
        .map_err(|e| match e {
            StopError::TimedOut => anyhow::anyhow!(stop_timed_out_reason(node)),
            StopError::Failed(detail) => anyhow::anyhow!(detail),
        })
}

fn stop_timed_out_reason(node: &str) -> String {
    format!("stop_cluster_component {node} timed out")
}

#[derive(Debug)]
enum StopError {
    /// No answer within `AGENT_TIMEOUT`; the agent may still be stopping.
    TimedOut,
    Failed(String),
}

async fn request_stop(
    cluster: &ClusterManager,
    key: ClusterKey,
    node: &str,
    reset: bool,
) -> Result<(), StopError> {
    let endpoint = agent_endpoint(cluster, node)
        .ok_or_else(|| StopError::Failed(format!("{node} has no agent address")))?;
    send_stop(key, endpoint, node.to_string(), reset).await
}

/// One bounded StopClusterComponent, keeping a timeout distinct from a failure.
async fn send_stop(
    key: ClusterKey,
    endpoint: String,
    node: String,
    reset: bool,
) -> Result<(), StopError> {
    send_stop_within(key, endpoint, node, reset, AGENT_TIMEOUT).await
}

async fn send_stop_within(
    key: ClusterKey,
    endpoint: String,
    node: String,
    reset: bool,
    bound: Duration,
) -> Result<(), StopError> {
    let fut = async {
        let mut client = crate::agent_client::connect(endpoint)
            .await
            .map_err(|e| format!("connect to agent {node} failed: {e}"))?;
        client
            .stop_cluster_component(stop_request(key, reset))
            .await
            .map_err(|e| format!("stop_cluster_component {node} failed: {e}"))
    };
    let r = tokio::time::timeout(bound, fut)
        .await
        .map_err(|_| StopError::TimedOut)?
        .map_err(StopError::Failed)?
        .into_inner();
    if !r.stopped {
        return Err(StopError::Failed(format!(
            "stop/reset of {node} did not complete: {}",
            r.message
        )));
    }
    Ok(())
}

/// Gracefully remove a worker: drain, then stop+reset, then delete the Node object, then declassify.
/// The ordering matters — see the step comments — and the caller must drop it from `member_nodes`
/// first (re-adding on failure) so the reconcile loop never re-enrolls a mid-removal node.
pub(crate) async fn remove_worker(
    cluster: &ClusterManager,
    key: ClusterKey,
    node: &str,
    drain_timeout_secs: u32,
    force: bool,
) -> anyhow::Result<()> {
    ensure_node_owned(cluster, key, node)?;
    if let Err(e) = drain_via_control_plane(cluster, key, node, drain_timeout_secs, force).await {
        if !force {
            record_remove_error(cluster, key, node, &format!("drain failed: {e}"));
            return Err(e);
        }
        warn!(node = %node, error = %e, "drain did not complete; proceeding under --force");
    }
    // Stop+reset before deleting the Node object: a delete while the kubelet still runs lets it
    // re-register an uncordoned node.
    if let Err(e) = stop_component_now(cluster, key, node, true).await {
        record_remove_error(cluster, key, node, &format!("stop/reset failed: {e}"));
        return Err(e);
    }
    if let Err(e) = delete_node_via_control_plane(cluster, key, node).await {
        record_remove_error(cluster, key, node, &format!("node delete failed: {e}"));
        return Err(e);
    }
    write_clear_node(cluster, key, node).map_err(|e| {
        record_remove_error(cluster, key, node, &format!("declassify failed: {e}"));
        anyhow::anyhow!("clear k0s role for {node}: {e}")
    })?;
    info!(node = %node, "worker removed from k0s cluster (drained + reset + deleted + declassified)");
    Ok(())
}

/// Record why a worker removal did not finish, so `spur k8s status` shows the reason instead of the
/// node silently sitting in a half-removed state. Best-effort — a failed write is only logged.
fn record_remove_error(cluster: &ClusterManager, key: ClusterKey, node: &str, reason: &str) {
    if let Err(e) = write_node_error(cluster, key, node, Some(reason.to_string())) {
        warn!(node = %node, error = %e, "failed to record k0s remove error");
    }
}

/// Cluster teardown: keep stopping a node's component while k0s still runs, else
/// (stopped/failed/unreachable) clear its role so it is never stranded out of scheduling.
async fn stop_all_components(cluster: &ClusterManager, key: ClusterKey, reset: bool) {
    for node in cluster.k8s_cluster_nodes(key) {
        let state = fetch_component_state(cluster, &node.name).await;
        let still_running = matches!(
            state.as_deref(),
            Some("active") | Some("activating") | Some("deactivating")
        );
        if still_running {
            spawn_stop_component(cluster, key, &node.name, reset);
            continue;
        }
        if let Err(e) = write_clear_node(cluster, key, &node.name) {
            warn!(node = %node.name, error = %e, "failed to clear k0s role after teardown");
        }
    }
}

/// A reset deletes cluster data, so a job cluster's stop outlasts a status probe; cutting it short
/// cancels the agent's handler and the reset would restart every tick.
const JOB_STOP_TIMEOUT: Duration = Duration::from_secs(300);

/// One tick of a `Down` job cluster. A node is freed only on an agent-confirmed stop, since one that
/// may still run k0s must not take a Spur job; a failed stop keeps the role and is retried.
fn advance_job_teardown(
    cluster: &ClusterManager,
    key: ClusterKey,
    stops: &mut StopTracker,
    aborted_starts: usize,
) {
    advance_job_teardown_with(
        cluster,
        key,
        stops,
        aborted_starts,
        &|node| write_clear_node(cluster, key, node),
        &|endpoint, node, reset| {
            Box::pin(send_stop_within(
                key,
                endpoint,
                node,
                reset,
                JOB_STOP_TIMEOUT,
            ))
        },
    );
}

type StopFuture =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), StopError>> + Send>>;

/// `advance_job_teardown` with the role-clear write and the stop RPC injectable. A confirmed stop
/// is remembered in `StopTracker::confirmed`; while the node holds the role only the clear is
/// retried, so a failed clear cannot cause a second reset on a node that may become schedulable.
fn advance_job_teardown_with(
    cluster: &ClusterManager,
    key: ClusterKey,
    stops: &mut StopTracker,
    aborted_starts: usize,
    clear: &dyn Fn(&str) -> anyhow::Result<()>,
    send: &dyn Fn(String, String, bool) -> StopFuture,
) {
    let reset = cluster
        .k8s_cluster_state(key)
        .is_some_and(|state| state.reset_requested);
    for node in cluster.k8s_cluster_nodes(key) {
        if stops.confirmed.contains(&node.name) {
            clear_after_confirmed_stop(&node.name, clear);
        }
    }
    let outcomes = stops.take_outcomes();
    stops.confirmed.extend(
        outcomes
            .iter()
            .filter(|(_, result)| result.is_ok())
            .map(|(node, _)| node.clone()),
    );
    apply_stop_results_with(cluster, key, outcomes, clear);

    let nodes = cluster.k8s_cluster_nodes(key);
    stops
        .confirmed
        .retain(|name| nodes.iter().any(|n| &n.name == name));
    let mut unreachable = Vec::new();
    for node in &nodes {
        if stops.in_flight.contains(&node.name) || stops.confirmed.contains(&node.name) {
            continue;
        }
        let Some(endpoint) = node_endpoint(node) else {
            let reason = StopError::Failed(format!("{} has no agent address", node.name));
            unreachable.push((node.name.clone(), Err(reason)));
            continue;
        };
        let name = node.name.clone();
        spawn_tracked_stop(stops, &node.name, send(endpoint, name, reset));
    }
    apply_stop_results_with(cluster, key, unreachable, clear);
    if aborted_starts == 0 && stops.in_flight.is_empty() {
        remove_drained_job_cluster(cluster, key);
    }
}

fn clear_after_confirmed_stop(node: &str, clear: &dyn Fn(&str) -> anyhow::Result<()>) {
    if let Err(e) = clear(node) {
        warn!(node = %node, error = %e, "failed to clear k0s role after a confirmed stop");
    }
}

/// Run a stop as a task whose outcome always reaches the tracker: a panicked or cancelled task is
/// reported as a failure, or the node would stay in flight and never be retried.
fn spawn_tracked_stop<F>(
    stops: &mut StopTracker,
    node: &str,
    stop: F,
) -> tokio::task::JoinHandle<()>
where
    F: std::future::Future<Output = Result<(), StopError>> + Send + 'static,
{
    stops.in_flight.insert(node.to_string());
    let outcomes = stops.outcomes.clone();
    let node = node.to_string();
    let task = tokio::spawn(stop);
    tokio::spawn(async move {
        let result = task
            .await
            .unwrap_or_else(|e| Err(StopError::Failed(format!("stop task for {node} died: {e}"))));
        outcomes.lock().push((node, result));
    })
}

/// What a job cluster's teardown does with each node once its stop was attempted.
#[derive(Debug, PartialEq)]
struct StopSettlement {
    /// Nodes whose stop was confirmed, and so may be freed.
    cleared: Vec<String>,
    /// Nodes that keep their role, with the reason to record.
    failed: Vec<(String, String)>,
}

/// Free a node only on a confirmed stop; a timeout or error leaves it reserved.
fn settle_stops(results: Vec<(String, Result<(), StopError>)>) -> StopSettlement {
    let mut settled = StopSettlement {
        cleared: Vec::new(),
        failed: Vec::new(),
    };
    for (node, result) in results {
        match result {
            Ok(()) => settled.cleared.push(node),
            Err(StopError::TimedOut) => {
                let reason = stop_timed_out_reason(&node);
                settled.failed.push((node, reason));
            }
            Err(StopError::Failed(detail)) => settled.failed.push((node, detail)),
        }
    }
    settled
}

#[cfg(test)]
fn apply_stop_results(
    cluster: &ClusterManager,
    key: ClusterKey,
    results: Vec<(String, Result<(), StopError>)>,
) {
    apply_stop_results_with(cluster, key, results, &|node| {
        write_clear_node(cluster, key, node)
    });
}

fn apply_stop_results_with(
    cluster: &ClusterManager,
    key: ClusterKey,
    results: Vec<(String, Result<(), StopError>)>,
    clear: &dyn Fn(&str) -> anyhow::Result<()>,
) {
    let settled = settle_stops(results);
    for node in &settled.cleared {
        clear_after_confirmed_stop(node, clear);
    }
    for (node, reason) in &settled.failed {
        warn!(node = %node, reason = %reason, "k0s stop not confirmed; node keeps its role");
        set_reason_if_changed(cluster, key, node, reason);
    }
}

/// Drop a torn-down job cluster's record once none of its nodes still holds a role. A legacy
/// cluster has no record to drop.
fn remove_drained_job_cluster(cluster: &ClusterManager, key: ClusterKey) {
    let ClusterKey::Job(job_id) = key else {
        return;
    };
    if !cluster.k8s_cluster_nodes(key).is_empty() {
        return;
    }
    match cluster.remove_k8s_job_cluster(job_id) {
        Ok(()) => info!(job_id, "job cluster torn down and removed"),
        Err(e) => warn!(job_id, error = %e, "failed to remove torn-down job cluster"),
    }
}

/// Bound on a spawned start. Dropping the call cancels the agent's handler, and a start may
/// download k0s first, so this must outlast that download; anything slower has failed anyway.
const START_TIMEOUT: Duration =
    Duration::from_secs(spur_update::k0s::DOWNLOAD_TIMEOUT.as_secs() + 300);
/// In `ready`, a node whose start failed waits two ticks before the next, doubling to ten minutes.
const START_BACKOFF_FIRST: Duration = Duration::from_secs(60);
const START_BACKOFF_MAX: Duration = Duration::from_secs(600);

/// Starts the node's recorded error when its agent refused the allocation as too small for the
/// node's role.
pub(crate) const ALLOCATION_REFUSED_PREFIX: &str = "allocation too small: ";

#[derive(Debug)]
pub(crate) enum StartOutcome {
    Started,
    Failed(String),
    /// The agent refused because the job's allocation on the node cannot hold its role. Nothing
    /// a retry changes: the node's recorded error carries `ALLOCATION_REFUSED_PREFIX`, which the
    /// job lifecycle fails the job on while its script is still held.
    AllocationTooSmall(String),
    TimedOut,
}

/// Why a start RPC did not answer `started`.
#[derive(Debug)]
pub(crate) struct StartError {
    detail: String,
    allocation_too_small: bool,
}

impl From<String> for StartError {
    fn from(detail: String) -> Self {
        Self {
            detail,
            allocation_too_small: false,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct StartBackoff {
    until: Instant,
    step: Duration,
    last_state: spur_core::node::NodeState,
}

/// Leader-local bookkeeping for k0s starts, so a node that keeps failing is recorded and spaced
/// out instead of silently re-sent every tick.
#[derive(Debug, Default)]
pub(crate) struct StartTracker {
    /// Join token minted per node (worker or secondary control-plane), so we mint once (not every
    /// tick) while it joins — re-minting churns k0s server tokens and races the join.
    pub(crate) join_tokens: HashMap<String, String>,
    in_flight: HashMap<String, Instant>,
    /// Lets a job cluster's teardown cancel a start before it stops the node.
    handles: HashMap<String, tokio::task::AbortHandle>,
    outcomes: Arc<parking_lot::Mutex<Vec<(String, StartOutcome)>>>,
    backoff: HashMap<String, StartBackoff>,
    /// A job cluster's teardown stops. Kept here because the loop hands a cluster's reconcile only
    /// this tracker; a `Down` tick resets everything else but not the stops.
    stops: StopTracker,
}

type StopResult = (String, Result<(), StopError>);

/// Stops a job cluster's teardown has sent. Like starts, they run as tasks so a slow reset never
/// holds up the tick, and their results are read back on a later tick.
#[derive(Debug, Default)]
pub(crate) struct StopTracker {
    in_flight: HashSet<String>,
    /// Nodes whose stop succeeded and that still hold the role; they are never stopped again.
    confirmed: HashSet<String>,
    outcomes: Arc<parking_lot::Mutex<Vec<StopResult>>>,
}

impl StopTracker {
    fn take_outcomes(&mut self) -> Vec<StopResult> {
        let outcomes = std::mem::take(&mut *self.outcomes.lock());
        for (node, _) in &outcomes {
            self.in_flight.remove(node);
        }
        outcomes
    }

    #[cfg(test)]
    fn mark_in_flight(&mut self, node: &str) {
        self.in_flight.insert(node.to_string());
    }

    #[cfg(test)]
    fn push_outcome(&self, node: &str, outcome: Result<(), StopError>) {
        self.outcomes.lock().push((node.to_string(), outcome));
    }
}

impl StartTracker {
    /// Fold in the results of starts spawned on earlier ticks. Results that land while the
    /// cluster is `degraded` wait for the next `up`, since converge does not run there.
    pub(crate) fn absorb_outcomes(
        &mut self,
        cluster: &ClusterManager,
        key: ClusterKey,
        phase: K0sPhase,
        now: Instant,
    ) {
        let outcomes = std::mem::take(&mut *self.outcomes.lock());
        for (node, outcome) in outcomes {
            self.in_flight.remove(&node);
            self.handles.remove(&node);
            let reason = match outcome {
                StartOutcome::Started => continue,
                StartOutcome::Failed(detail) => format!("start failed: {detail}"),
                StartOutcome::AllocationTooSmall(detail) => {
                    format!("{ALLOCATION_REFUSED_PREFIX}{detail}")
                }
                StartOutcome::TimedOut => "start timed out".to_string(),
            };
            self.record_failure(cluster, key, &node, &reason, phase, now);
        }
    }

    fn track_start(&mut self, node: &str, handle: tokio::task::AbortHandle) {
        self.in_flight.insert(node.to_string(), Instant::now());
        self.handles.insert(node.to_string(), handle);
    }

    /// Cancel every start still in flight and forget it, returning how many there were. A start that
    /// already reached its agent cannot be recalled, so the caller must stop the node afterwards.
    fn abort_in_flight_starts(&mut self) -> usize {
        for handle in self.handles.values() {
            handle.abort();
        }
        self.handles.clear();
        let aborted = self.in_flight.len();
        self.in_flight.clear();
        aborted
    }

    /// The `Down` reset of a job cluster: drop cached join tokens and start bookkeeping, keep the
    /// teardown's stops.
    fn reset_for_down(&mut self) {
        let stops = std::mem::take(&mut self.stops);
        *self = StartTracker {
            stops,
            ..Default::default()
        };
    }

    /// A unit systemd gave up on is a failed start even though the agent answered `started`.
    /// Called only as a start is sent, so each retry widens the backoff instead of re-arming an
    /// expired one before it is read. It writes no reason: `spur k8s status` already shows the
    /// live `failed` state, and a unit that flaps would rewrite the record each tick.
    pub(crate) fn note_failed_unit(
        &mut self,
        cluster: &ClusterManager,
        node: &spur_core::node::Node,
        component: Option<&str>,
        phase: K0sPhase,
        now: Instant,
    ) {
        if component == Some("failed") && phase == K0sPhase::Ready {
            self.arm_backoff(cluster, &node.name, now);
        }
    }

    fn record_failure(
        &mut self,
        cluster: &ClusterManager,
        key: ClusterKey,
        node: &str,
        reason: &str,
        phase: K0sPhase,
        now: Instant,
    ) {
        self.join_tokens.remove(node);
        if set_reason_if_changed(cluster, key, node, reason) {
            cluster
                .k8s_metrics()
                .record_start_failure(&cluster.config().cluster_name);
        }
        // Provisioning keeps retrying every tick; its timeout already bounds the attempts.
        if phase == K0sPhase::Ready {
            self.arm_backoff(cluster, node, now);
        }
    }

    fn arm_backoff(&mut self, cluster: &ClusterManager, node: &str, now: Instant) {
        let step = match self.backoff.get(node) {
            Some(b) if now < b.until => return,
            Some(b) => (b.step * 2).min(START_BACKOFF_MAX),
            None => START_BACKOFF_FIRST,
        };
        let last_state = cluster
            .get_node(node)
            .map_or(spur_core::node::NodeState::Unknown, |n| n.state);
        self.backoff.insert(
            node.to_string(),
            StartBackoff {
                until: now + step,
                step,
                last_state,
            },
        );
    }

    fn on_active(&mut self, node: &str) {
        self.backoff.remove(node);
    }

    #[cfg(test)]
    pub(crate) fn push_outcome(&self, node: &str, outcome: StartOutcome) {
        self.outcomes.lock().push((node.to_string(), outcome));
    }

    #[cfg(test)]
    pub(crate) fn has_backoff(&self, node: &str) -> bool {
        self.backoff.contains_key(node)
    }

    #[cfg(test)]
    pub(crate) fn is_in_flight(&self, node: &str) -> bool {
        self.in_flight.contains_key(node)
    }

    #[cfg(test)]
    pub(crate) fn has_outcome(&self) -> bool {
        !self.outcomes.lock().is_empty()
    }

    /// A node coming back from `down`/`unknown` drops its backoff, since whatever failed may
    /// have been fixed while it was away.
    pub(crate) fn may_start(
        &mut self,
        node: &spur_core::node::Node,
        phase: K0sPhase,
        now: Instant,
    ) -> bool {
        use spur_core::node::NodeState;
        if let Some(since) = self.in_flight.get(&node.name) {
            // The task reports by START_TIMEOUT; the extra tick only covers a lost report.
            if now.saturating_duration_since(*since) < START_TIMEOUT + RECONCILE_INTERVAL {
                return false;
            }
            self.in_flight.remove(&node.name);
            self.handles.remove(&node.name);
        }
        if phase == K0sPhase::Provisioning && refused_for_allocation(node) {
            return false;
        }
        if phase != K0sPhase::Ready {
            return true;
        }
        let Some(backoff) = self.backoff.get_mut(&node.name) else {
            return true;
        };
        let away = |s: NodeState| matches!(s, NodeState::Down | NodeState::Unknown);
        let came_back = away(backoff.last_state) && !away(node.state);
        backoff.last_state = node.state;
        if came_back {
            self.backoff.remove(&node.name);
            return true;
        }
        now >= backoff.until
    }
}

/// A provisioning node whose agent refused its allocation is not started again: the job fails on
/// the lifecycle's next tick, and the refusal would only repeat.
fn refused_for_allocation(node: &spur_core::node::Node) -> bool {
    node.k0s_last_error
        .as_deref()
        .is_some_and(|error| error.starts_with(ALLOCATION_REFUSED_PREFIX))
}

/// Writes only on a change, so a node that keeps failing the same way costs one Raft write
/// rather than one per tick.
pub(crate) fn set_reason_if_changed(
    cluster: &ClusterManager,
    key: ClusterKey,
    node: &str,
    reason: &str,
) -> bool {
    let current = cluster.get_node(node).and_then(|n| n.k0s_last_error);
    if current.as_deref() == Some(reason) {
        return false;
    }
    record_node_k0s_error(cluster, key, node, reason);
    true
}

/// `None` is a start that did not answer within `START_TIMEOUT`.
fn start_outcome(
    reply: Option<Result<spur_proto::proto::StartClusterComponentResponse, StartError>>,
) -> StartOutcome {
    match reply {
        None => StartOutcome::TimedOut,
        Some(Err(e)) if e.allocation_too_small => StartOutcome::AllocationTooSmall(e.detail),
        Some(Err(e)) => StartOutcome::Failed(e.detail),
        Some(Ok(r)) if r.started => StartOutcome::Started,
        Some(Ok(r)) => StartOutcome::Failed(r.message),
    }
}

/// Runs off the reconcile thread; the outcome is folded in on a later tick.
pub(crate) fn spawn_start_component(
    cluster: &ClusterManager,
    starts: &mut StartTracker,
    node: &str,
    request: StartClusterComponentRequest,
) {
    let Some(endpoint) = agent_endpoint(cluster, node) else {
        warn!(node = %node, "no agent address; cannot start k0s component");
        return;
    };
    let outcomes = starts.outcomes.clone();
    let task_node = node.to_string();
    let node = node.to_string();
    let task = tokio::spawn(async move {
        let fut = async {
            let mut client = crate::agent_client::connect(endpoint)
                .await
                .map_err(|e| StartError::from(format!("connect to agent failed: {e}")))?;
            client
                .start_cluster_component(request)
                .await
                .map_err(|e| StartError {
                    allocation_too_small: spur_proto::is_allocation_too_small(&e),
                    detail: if spur_proto::is_allocation_too_small(&e) {
                        e.message().to_string()
                    } else {
                        format!("start_cluster_component failed: {}", e.message())
                    },
                })
        };
        let outcome = start_outcome(
            tokio::time::timeout(START_TIMEOUT, fut)
                .await
                .ok()
                .map(|r| r.map(tonic::Response::into_inner)),
        );
        if let StartOutcome::Failed(detail) = &outcome {
            warn!(node = %node, detail = %detail, "k0s component start failed");
        }
        outcomes.lock().push((node, outcome));
    });
    starts.track_start(&task_node, task.abort_handle());
}

/// Fire-and-forget StopClusterComponent to a node's agent.
fn spawn_stop_component(cluster: &ClusterManager, key: ClusterKey, node: &str, reset: bool) {
    let Some(endpoint) = agent_endpoint(cluster, node) else {
        return;
    };
    let node = node.to_string();
    tokio::spawn(async move {
        match crate::agent_client::connect(endpoint).await {
            Ok(mut client) => {
                match client
                    .stop_cluster_component(stop_request(key, reset))
                    .await
                {
                    Ok(resp) => {
                        // The agent reports a failed stop/reset in-band (stopped=false): surface it
                        // so `down --reset` isn't a false success. The component stays active, so the
                        // reconcile loop retries and `spur k8s status` still shows the node.
                        let r = resp.into_inner();
                        if !r.stopped {
                            warn!(
                                node = %node,
                                detail = %r.message,
                                "k0s component stop/reset failed; teardown is partial — retrying"
                            );
                        }
                    }
                    Err(e) => warn!(node = %node, error = %e, "stop_cluster_component failed"),
                }
            }
            Err(e) => warn!(node = %node, error = %e, "connect to agent failed"),
        }
    });
}

/// Convert the spur-net mesh membership to its proto mirror for the wire.
fn to_proto_membership(mesh: &MeshMembership) -> spur_proto::proto::MeshMembership {
    spur_proto::proto::MeshMembership {
        nodes: mesh
            .nodes
            .iter()
            .map(|n| spur_proto::proto::MeshNode {
                hostname: n.hostname.clone(),
                public_key: n.public_key.clone(),
                mesh_ip: n.mesh_ip.clone(),
                endpoint: n.endpoint.clone(),
                pod_cidr: n.pod_cidr.clone(),
            })
            .collect(),
    }
}

/// Fire-and-forget ApplyMesh to a node's agent: the agent reconciles the full mesh locally
/// (prune departed peers + add/update the desired set via `wg set`). Idempotent, so the
/// level-triggered per-tick re-push is safe.
fn spawn_apply_mesh(cluster: &ClusterManager, node: &str, mesh: &MeshMembership) {
    let Some(endpoint) = agent_endpoint(cluster, node) else {
        warn!(node = %node, "no agent address; cannot push mesh");
        return;
    };
    let node = node.to_string();
    let proto = to_proto_membership(mesh);
    tokio::spawn(async move {
        // Bound connect + RPC so a hung/blackholed agent can't leak accumulating detached tasks
        // (this fires every reconcile tick).
        let fut = async {
            let mut client = crate::agent_client::connect(endpoint)
                .await
                .map_err(|e| tonic::Status::unavailable(e.to_string()))?;
            client.apply_mesh(proto).await
        };
        match tokio::time::timeout(AGENT_TIMEOUT, fut).await {
            Ok(Ok(resp)) => {
                let r = resp.into_inner();
                if !r.applied {
                    warn!(node = %node, message = %r.message, "apply_mesh not applied");
                }
            }
            Ok(Err(e)) => warn!(node = %node, error = %e, "apply_mesh RPC failed"),
            Err(_) => warn!(node = %node, "apply_mesh timed out"),
        }
    });
}

/// Per-node status with LIVE component_state fetched from each agent (for the ClusterStatus RPC).
/// Probes the nodes one after another; a job cluster uses [`live_job_node_statuses`].
pub async fn live_node_statuses(
    cluster: &ClusterManager,
    key: ClusterKey,
) -> Vec<ClusterNodeStatus> {
    let mut out = Vec::new();
    for n in cluster.k8s_cluster_nodes(key) {
        let live = fetch_component_status(cluster, &n.name).await;
        out.extend(status_row(n, key, live.as_ref()));
    }
    out
}

/// [`live_node_statuses`] for a job cluster, probing every node at once so the answer takes one
/// `AGENT_TIMEOUT` however many agents are unreachable.
pub async fn live_job_node_statuses(
    cluster: &ClusterManager,
    job: JobId,
) -> Vec<ClusterNodeStatus> {
    let key = ClusterKey::Job(job);
    let nodes = cluster.k8s_cluster_nodes(key);
    let refs: Vec<&spur_core::node::Node> = nodes.iter().collect();
    let statuses = fetch_component_statuses(&refs).await;
    nodes
        .iter()
        .filter_map(|n| status_row(n.clone(), key, statuses.get(&n.name)))
        .collect()
}

/// One node's row, or none for a node without a role. The agent's real (state, enabled) is
/// reported, not a hard-coded `enabled`; a node whose agent did not answer reads `unknown`.
fn status_row(
    node: spur_core::node::Node,
    key: ClusterKey,
    live: Option<&ComponentStatus>,
) -> Option<ClusterNodeStatus> {
    let role = node.k0s_role?;
    Some(ClusterNodeStatus {
        node: node.name,
        role: role_str(role),
        component_state: state_for_cluster(live, key).unwrap_or_else(|| "unknown".to_string()),
        enabled: live.is_some_and(|l| l.enabled),
        reason: node.k0s_last_error.unwrap_or_default(),
    })
}

#[cfg(test)]
mod job_cluster_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_state_is_dropped_for_clusters_that_no_longer_exist() {
        let mut runtimes: HashMap<ClusterKey, ClusterRuntime> = HashMap::new();
        runtimes.insert(ClusterKey::Legacy, ClusterRuntime::default());
        runtimes.insert(ClusterKey::Job(7), ClusterRuntime::default());
        runtimes.insert(ClusterKey::Job(8), ClusterRuntime::default());
        let views = vec![
            ClusterView {
                key: ClusterKey::Legacy,
                state: K0sClusterState::default(),
            },
            ClusterView {
                key: ClusterKey::Job(8),
                state: K0sClusterState::default(),
            },
        ];

        retain_live_clusters(&mut runtimes, &views);

        let kept: HashSet<ClusterKey> = runtimes.keys().copied().collect();
        assert_eq!(
            kept,
            HashSet::from([ClusterKey::Job(8), ClusterKey::Legacy])
        );
    }

    async fn runtime_with_pending_start(
        node: &str,
    ) -> (ClusterRuntime, tokio::task::JoinHandle<()>) {
        let mut runtime = ClusterRuntime::default();
        let task = tokio::spawn(std::future::pending::<()>());
        runtime.starts.track_start(node, task.abort_handle());
        (runtime, task)
    }

    #[tokio::test]
    async fn leadership_loss_aborts_in_flight_starts() {
        let (legacy, legacy_task) = runtime_with_pending_start("n1").await;
        let (job, job_task) = runtime_with_pending_start("n2").await;
        let mut runtimes = HashMap::from([(ClusterKey::Legacy, legacy), (ClusterKey::Job(7), job)]);

        abort_all_starts(&mut runtimes);

        assert!(runtimes.is_empty());
        assert!(legacy_task.await.unwrap_err().is_cancelled());
        assert!(job_task.await.unwrap_err().is_cancelled());
    }

    #[tokio::test]
    async fn dropping_a_vanished_cluster_aborts_its_starts() {
        let (job, task) = runtime_with_pending_start("n2").await;
        let mut runtimes = HashMap::from([(ClusterKey::Job(7), job)]);

        retain_live_clusters(&mut runtimes, &[]);

        assert!(runtimes.is_empty());
        assert!(task.await.unwrap_err().is_cancelled());
    }

    #[test]
    fn job_clusters_share_one_bounded_metrics_label() {
        assert_eq!(metrics_label("prod", ClusterKey::Legacy), "prod");
        assert_eq!(metrics_label("prod", ClusterKey::Job(1)), JOB_METRICS_LABEL);
        assert_eq!(metrics_label("prod", ClusterKey::Job(2)), JOB_METRICS_LABEL);
    }

    fn active_set(names: &[&str]) -> HashSet<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn cp_quorum_met_for_single_cp() {
        let cp = vec!["cp-1".to_string()];
        assert!(control_plane_quorum_met(&cp, &active_set(&["cp-1"])));
        assert!(!control_plane_quorum_met(&cp, &active_set(&[])));
    }

    #[test]
    fn cp_quorum_met_needs_majority_of_three() {
        let cp = vec!["cp-1".to_string(), "cp-2".to_string(), "cp-3".to_string()];
        // 2 of 3 is quorum; 1 of 3 is not.
        assert!(control_plane_quorum_met(
            &cp,
            &active_set(&["cp-1", "cp-2"])
        ));
        assert!(!control_plane_quorum_met(&cp, &active_set(&["cp-1"])));
        // A down worker does not affect the count; extra actives outside the CP set are ignored.
        assert!(control_plane_quorum_met(
            &cp,
            &active_set(&["cp-1", "cp-3", "worker-9"])
        ));
    }

    #[test]
    fn cp_quorum_met_needs_majority_of_five() {
        let cp: Vec<String> = ["a", "b", "c", "d", "e"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert!(control_plane_quorum_met(&cp, &active_set(&["a", "b", "c"])));
        assert!(!control_plane_quorum_met(&cp, &active_set(&["a", "b"])));
    }

    #[test]
    fn cp_quorum_not_met_for_empty_cp_set() {
        assert!(!control_plane_quorum_met(&[], &active_set(&[])));
    }

    #[test]
    fn merge_member_nodes_unions_and_sorts() {
        let cur = names(&["b", "a"]);
        let add = names(&["c", "a"]); // "a" already present
        assert_eq!(merge_member_nodes(&cur, &add), names(&["a", "b", "c"]));
    }

    #[test]
    fn merge_member_nodes_all_present_is_unchanged() {
        let cur = names(&["a", "b"]);
        assert_eq!(merge_member_nodes(&cur, &names(&["a"])), names(&["a", "b"]));
    }

    #[test]
    fn subtract_member_nodes_removes_and_keeps_sorted() {
        let cur = names(&["a", "b", "c"]);
        assert_eq!(
            subtract_member_nodes(&cur, &names(&["b"])),
            names(&["a", "c"])
        );
    }

    #[test]
    fn subtract_member_nodes_absent_is_unchanged() {
        let cur = names(&["a", "c"]);
        assert_eq!(
            subtract_member_nodes(&cur, &names(&["x"])),
            names(&["a", "c"])
        );
    }

    #[test]
    fn subtract_member_nodes_can_empty_the_set() {
        // Pure-function contract: subtraction can return empty. Preventing a scoped cluster from
        // actually shrinking to empty (which would flip it to whole-inventory) is the handler's job —
        // see `cluster_remove_nodes_rejects_emptying_the_member_set` in server.rs.
        let cur = names(&["a"]);
        assert_eq!(
            subtract_member_nodes(&cur, &names(&["a"])),
            Vec::<String>::new()
        );
    }

    #[test]
    fn provisioning_clock_arms_then_trips_at_deadline() {
        let start = Instant::now();
        let timeout = Duration::from_secs(600);
        let mut since = None;
        // First Provisioning observation arms the clock; not yet timed out.
        assert!(!update_provisioning_clock(
            K0sPhase::Provisioning,
            &mut since,
            start,
            timeout
        ));
        assert!(since.is_some());
        // Before the deadline: still false. At/after: true.
        assert!(!update_provisioning_clock(
            K0sPhase::Provisioning,
            &mut since,
            start + Duration::from_secs(599),
            timeout
        ));
        assert!(update_provisioning_clock(
            K0sPhase::Provisioning,
            &mut since,
            start + timeout,
            timeout
        ));
    }

    #[test]
    fn provisioning_clock_resets_off_provisioning() {
        let start = Instant::now();
        let timeout = Duration::from_secs(600);
        let mut since = Some(start);
        // A non-Provisioning phase disarms the clock and never reports timed out.
        assert!(!update_provisioning_clock(
            K0sPhase::Ready,
            &mut since,
            start + timeout,
            timeout
        ));
        assert!(since.is_none());
        // Re-entering Provisioning re-arms from the new now, not the old start.
        assert!(!update_provisioning_clock(
            K0sPhase::Provisioning,
            &mut since,
            start + timeout,
            timeout
        ));
        assert_eq!(since, Some(start + timeout));
    }

    #[test]
    fn carve_pod_cidr_from_16() {
        assert_eq!(carve_pod_cidr("10.42.0.0/16", 0).unwrap(), "10.42.0.0/24");
        assert_eq!(carve_pod_cidr("10.42.0.0/16", 2).unwrap(), "10.42.2.0/24");
        assert_eq!(
            carve_pod_cidr("10.42.0.0/16", 255).unwrap(),
            "10.42.255.0/24"
        );
        // /16 has exactly 256 /24s -> ordinal 256 overflows.
        assert!(carve_pod_cidr("10.42.0.0/16", 256).is_err());
        // /25 is too small to carve a /24.
        assert!(carve_pod_cidr("10.42.0.0/25", 0).is_err());
    }

    #[test]
    fn pod_ordinal_inverts_carve() {
        let base: Ipv4Addr = "10.42.0.0".parse().unwrap();
        assert_eq!(pod_ordinal("10.42.0.0/24", base), Some(0));
        assert_eq!(pod_ordinal("10.42.7.0/24", base), Some(7));
        // below the pod base -> None (not one of ours)
        assert_eq!(pod_ordinal("10.41.0.0/24", base), None);
    }

    #[test]
    fn next_free_ordinal_skips_used() {
        let used: HashSet<u32> = [0, 1, 3].into_iter().collect();
        assert_eq!(next_free_ordinal(&used), 2);
        assert_eq!(next_free_ordinal(&HashSet::new()), 0);
    }

    fn names(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn resolve_cp_set_replicas_picks_lowest_bootstrap_first() {
        let set =
            resolve_control_plane_set(names(&["d", "b", "a", "c", "e"]), &[], None, 3).unwrap();
        // lowest 3 names, sorted; no pin so bootstrap-first is a no-op.
        assert_eq!(set, names(&["a", "b", "c"]));
    }

    #[test]
    fn resolve_cp_set_pins_bootstrap_to_front_and_into_the_set() {
        let set =
            resolve_control_plane_set(names(&["a", "b", "c", "d"]), &[], Some("c"), 3).unwrap();
        assert_eq!(set[0], "c", "pinned bootstrap leads (holds .1)");
        assert_eq!(set.len(), 3);
        assert!(set.contains(&"a".to_string()) && set.contains(&"b".to_string()));
    }

    #[test]
    fn resolve_cp_set_explicit_list_wins_and_orders_bootstrap() {
        let set = resolve_control_plane_set(
            names(&["a", "b", "c", "d", "e"]),
            &names(&["e", "c", "a"]),
            Some("c"),
            5, // ignored when explicit list is present
        )
        .unwrap();
        assert_eq!(set[0], "c");
        assert_eq!(set.len(), 3);
    }

    #[test]
    fn resolve_cp_set_rejects_even_count() {
        assert!(resolve_control_plane_set(names(&["a", "b"]), &[], None, 2).is_err());
        assert!(
            resolve_control_plane_set(names(&["a", "b", "c", "d"]), &names(&["a", "b"]), None, 1)
                .is_err(),
            "explicit even list rejected"
        );
    }

    #[test]
    fn resolve_cp_set_rejects_more_cps_than_nodes() {
        let err = resolve_control_plane_set(names(&["a", "b"]), &[], None, 3).unwrap_err();
        assert!(err.contains("only 2 node"), "got: {err}");
    }

    #[test]
    fn resolve_cp_set_rejects_unknown_or_duplicate_explicit_node() {
        assert!(
            resolve_control_plane_set(names(&["a", "b", "c"]), &names(&["a", "x", "c"]), None, 3)
                .is_err(),
            "unknown node rejected"
        );
        assert!(
            resolve_control_plane_set(names(&["a", "b"]), &names(&["a", "a", "b"]), None, 3)
                .is_err(),
            "duplicate node rejected"
        );
    }

    #[test]
    fn resolve_cp_set_rejects_pinned_bootstrap_outside_explicit_list() {
        // A recorded/overridden bootstrap not in the requested set would silently move `.1`.
        let err = resolve_control_plane_set(
            names(&["a", "b", "c", "d"]),
            &names(&["a", "b", "c"]),
            Some("d"),
            3,
        )
        .unwrap_err();
        assert!(err.contains("bootstrap control-plane d"), "got: {err}");
        // In-list pinned bootstrap is fine and leads the set.
        let set = resolve_control_plane_set(
            names(&["a", "b", "c"]),
            &names(&["a", "b", "c"]),
            Some("b"),
            3,
        )
        .unwrap();
        assert_eq!(set[0], "b");
    }

    #[test]
    fn resolve_cp_set_legacy_single_cp_reup_is_idempotent() {
        // A 1-CP cluster re-upped with replicas=1 resolves to the same single-node set (guard allows).
        let set = resolve_control_plane_set(names(&["a", "b"]), &[], Some("a"), 1).unwrap();
        assert_eq!(set, names(&["a"]));
    }

    #[test]
    fn resolve_cp_set_rejects_singular_pin_outside_candidates() {
        // With candidates narrowed to the member scope, a --control-plane-node outside it must error
        // rather than be silently dropped and a different in-scope node elected.
        let err = resolve_control_plane_set(names(&["a", "b"]), &[], Some("z"), 1).unwrap_err();
        assert!(
            err.contains("control-plane node z is not among the selected"),
            "got: {err}"
        );
    }

    #[test]
    fn first_host_is_dot_one() {
        assert_eq!(
            first_host("10.44.0.0/16").unwrap(),
            "10.44.0.1".parse::<Ipv4Addr>().unwrap()
        );
    }

    fn scope_node(name: &str, parts: &[&str], labels: &[(&str, &str)]) -> spur_core::node::Node {
        let mut n = spur_core::node::Node::new(name.to_string(), Default::default());
        n.partitions = parts.iter().map(|s| s.to_string()).collect();
        n.labels = labels
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        n
    }

    fn sel(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn resolve_members_empty_selection_is_whole_inventory() {
        let nodes = vec![scope_node("a", &[], &[]), scope_node("b", &[], &[])];
        assert_eq!(
            resolve_member_nodes(&nodes, "", "", &HashMap::new()).unwrap(),
            Vec::<String>::new(),
            "no selection = empty = whole inventory"
        );
    }

    #[test]
    fn resolve_members_hostlist_expands_and_sorts() {
        let nodes = vec![
            scope_node("gpu01", &[], &[]),
            scope_node("gpu02", &[], &[]),
            scope_node("gpu03", &[], &[]),
        ];
        let out = resolve_member_nodes(&nodes, "gpu[01-02]", "", &HashMap::new()).unwrap();
        assert_eq!(out, names(&["gpu01", "gpu02"]));
    }

    #[test]
    fn resolve_members_hostlist_rejects_unregistered() {
        let nodes = vec![scope_node("a", &[], &[])];
        let err = resolve_member_nodes(&nodes, "a,ghost", "", &HashMap::new()).unwrap_err();
        assert!(err.contains("ghost is not a registered node"), "got: {err}");
    }

    #[test]
    fn resolve_members_partition_selects_members() {
        let nodes = vec![
            scope_node("a", &["gpu"], &[]),
            scope_node("b", &["cpu"], &[]),
            scope_node("c", &["gpu"], &[]),
        ];
        let out = resolve_member_nodes(&nodes, "", "gpu", &HashMap::new()).unwrap();
        assert_eq!(out, names(&["a", "c"]));
    }

    #[test]
    fn resolve_members_empty_partition_rejected() {
        let nodes = vec![scope_node("a", &["gpu"], &[])];
        let err = resolve_member_nodes(&nodes, "", "nope", &HashMap::new()).unwrap_err();
        assert!(err.contains("partition nope has no"), "got: {err}");
    }

    #[test]
    fn resolve_members_selector_matches_all_pairs() {
        let nodes = vec![
            scope_node("a", &[], &[("zone", "z1"), ("gpu", "mi300")]),
            scope_node("b", &[], &[("zone", "z1"), ("gpu", "mi200")]),
            scope_node("c", &[], &[("zone", "z2"), ("gpu", "mi300")]),
        ];
        let out = resolve_member_nodes(&nodes, "", "", &sel(&[("zone", "z1"), ("gpu", "mi300")]))
            .unwrap();
        assert_eq!(out, names(&["a"]), "only the node matching BOTH pairs");
    }

    #[test]
    fn resolve_members_union_dedups_across_surfaces() {
        let nodes = vec![
            scope_node("a", &["gpu"], &[("fast", "1")]),
            scope_node("b", &["gpu"], &[]),
            scope_node("c", &[], &[("fast", "1")]),
            scope_node("d", &[], &[]),
        ];
        // hostlist {a} ∪ partition gpu {a,b} ∪ selector fast=1 {a,c} = {a,b,c}, a not duplicated.
        let out = resolve_member_nodes(&nodes, "a", "gpu", &sel(&[("fast", "1")])).unwrap();
        assert_eq!(out, names(&["a", "b", "c"]));
    }

    #[test]
    fn resolve_members_selector_no_match_rejected() {
        let nodes = vec![scope_node("a", &[], &[("zone", "z1")])];
        let err = resolve_member_nodes(&nodes, "", "", &sel(&[("zone", "z9")])).unwrap_err();
        assert!(err.contains("matched no registered nodes"), "got: {err}");
    }

    #[test]
    fn resolve_members_bogus_selector_rejected_even_when_other_surface_matches() {
        // A supplied selector that matches nothing must error even if --nodes/--partition matched,
        // so a typo'd selector isn't silently ignored.
        let nodes = vec![scope_node("a", &["gpu"], &[("zone", "z1")])];
        let err = resolve_member_nodes(&nodes, "a", "", &sel(&[("zone", "z9")])).unwrap_err();
        assert!(err.contains("--selector matched no"), "got: {err}");
    }

    fn mesh_node(
        name: &str,
        mesh_ip: Option<&str>,
        pubkey: Option<&str>,
        addr: Option<&str>,
        pod: Option<&str>,
    ) -> spur_core::node::Node {
        let mut n = spur_core::node::Node::new(name.to_string(), Default::default());
        n.k0s_mesh_ip = mesh_ip.map(String::from);
        n.wg_pubkey = pubkey.map(String::from);
        n.address = addr.map(String::from);
        n.k0s_pod_cidr = pod.map(String::from);
        n
    }

    #[test]
    fn controller_k0s_config_carries_cidr_under_kuberouter() {
        let net = test_net(true, "kuberouter");
        let node = mesh_node(
            "cp",
            Some("10.44.0.1"),
            Some("pk"),
            Some("198.51.100.1"),
            None,
        );
        let y = controller_k0s_config(&net, &node, 1);
        assert!(y.contains("podCIDR: 192.0.2.0/24"));
        assert!(y.contains("serviceCIDR: 198.51.100.0/24"));
        assert!(y.contains("provider: kuberouter"));
        assert!(!y.contains("api:"));
    }

    #[test]
    fn controller_k0s_config_carries_cidr_and_mesh_api_under_calico() {
        let net = test_net(true, "calico");
        let node = mesh_node(
            "cp",
            Some("10.44.0.1"),
            Some("pk"),
            Some("198.51.100.1"),
            None,
        );
        let y = controller_k0s_config(&net, &node, 1);
        assert!(y.contains("podCIDR: 192.0.2.0/24"));
        assert!(y.contains("serviceCIDR: 198.51.100.0/24"));
        assert!(y.contains("address: 10.44.0.1"));
    }

    #[test]
    fn from_config_carries_cluster_settings() {
        let config = spur_core::config::SlurmConfig::load_from_str(
            "cluster_name = \"t\"\n[cluster]\nenabled = true\ncni = \"calico\"\n\
             pod_cidr = \"192.0.2.0/24\"\nk8s_provisioning_timeout_secs = 42\n\
             serialize_image_pulls = false\nmax_parallel_image_pulls = 3\n",
        )
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let cluster = crate::cluster::ClusterManager::new(config.clone(), dir.path()).unwrap();
        let reloaded =
            spur_core::config::SlurmConfig::load_from_str("cluster_name = \"t\"\n").unwrap();
        cluster.replace_config_for_test(reloaded);
        let net = ClusterNetworking::from_config(&config, &cluster);
        assert_eq!(net.cni, "calico");
        assert_eq!(net.pod_cidr, "192.0.2.0/24");
        assert_eq!(net.provisioning_timeout, Duration::from_secs(42));
        assert_eq!(
            net.kubelet_pulls,
            spur_core::k0s::KubeletPullConfig {
                serialize_image_pulls: Some(false),
                max_parallel_image_pulls: Some(3),
            }
        );
    }

    #[test]
    fn controller_k0s_config_carries_kubelet_pulls_for_both_cnis() {
        for cni in ["kuberouter", "calico"] {
            let mut net = test_net(true, cni);
            net.kubelet_pulls = spur_core::k0s::KubeletPullConfig {
                serialize_image_pulls: Some(false),
                max_parallel_image_pulls: Some(3),
            };
            let node = mesh_node("cp", Some("10.44.0.1"), Some("pk"), None, None);
            let y = controller_k0s_config(&net, &node, 1);
            assert!(y.contains("serializeImagePulls: false"), "{cni}: {y}");
            assert!(y.contains("maxParallelImagePulls: 3"), "{cni}: {y}");
        }
    }

    #[test]
    fn controller_k0s_config_carries_cidr_even_without_a_mesh_ip_yet() {
        let net = test_net(true, "calico");
        let node = mesh_node("cp", None, None, None, None);
        let y = controller_k0s_config(&net, &node, 1);
        assert!(y.contains("podCIDR: 192.0.2.0/24"));
        assert!(!y.contains("api:"));
    }

    #[test]
    fn mesh_membership_skips_unmeshed_and_carries_pod_cidr() {
        let nodes = vec![
            // controller: meshed, pod CIDR set
            mesh_node(
                "cp",
                Some("10.44.0.1"),
                Some("pk-cp"),
                Some("198.51.100.1"),
                Some("10.42.0.0/24"),
            ),
            // worker: meshed
            mesh_node(
                "w2",
                Some("10.44.0.2"),
                Some("pk-w2"),
                Some("198.51.100.2"),
                Some("10.42.1.0/24"),
            ),
            // assigned a mesh IP but hasn't reported a pubkey yet -> not on the mesh, skip
            mesh_node("w3", Some("10.44.0.3"), None, Some("198.51.100.3"), None),
            // empty pubkey is treated as absent -> skip
            mesh_node(
                "w4",
                Some("10.44.0.4"),
                Some(""),
                Some("198.51.100.4"),
                None,
            ),
            // no k0s mesh IP and an out-of-mesh (underlay) address -> skip
            mesh_node("w5", None, Some("pk-w5"), Some("198.51.100.5"), None),
        ];
        let m = mesh_from_nodes(nodes, "10.44.0.0/16", &std::collections::HashMap::new());
        assert_eq!(m.nodes.len(), 2, "only fully-meshed nodes included");
        // sorted by mesh_ip
        assert_eq!(m.nodes[0].mesh_ip, "10.44.0.1");
        assert_eq!(m.nodes[0].public_key, "pk-cp");
        // no endpoint known for this peer -> left empty; apply_mesh preserves the existing tunnel.
        assert_eq!(m.nodes[0].endpoint, "");
        assert_eq!(m.nodes[0].pod_cidr.as_deref(), Some("10.42.0.0/24"));
        assert_eq!(m.nodes[1].mesh_ip, "10.44.0.2");
        // the resulting membership feeds apply_mesh: pod CIDR folds into AllowedIPs
        assert_eq!(
            spur_net::mesh::peer_allowed_ips(&m.nodes[1]),
            "10.44.0.2/32,10.42.1.0/24"
        );
    }

    #[test]
    fn mesh_membership_includes_meshed_node_without_k0s_role() {
        // The controller/head (and login nodes) join the mesh via `net join` but never get a
        // k0s role, so `k0s_mesh_ip`/`k0s_pod_cidr` are None. They must still be in the
        // membership — derived from the mesh-range address they advertise — or the agent's
        // reconcile prunes them and severs the control-plane path.
        let nodes = vec![
            // controller: meshed (pubkey + spur0 address in mesh range), no k0s role
            mesh_node("cp", None, Some("pk-cp"), Some("10.44.0.1"), None),
            // worker: assigned a k0s role
            mesh_node(
                "w2",
                Some("10.44.0.2"),
                Some("pk-w2"),
                Some("10.44.0.2"),
                Some("10.42.1.0/24"),
            ),
        ];
        // Controller knows w2's underlay endpoint from its own peer table; it must be folded in.
        let endpoints = std::collections::HashMap::from([(
            "pk-w2".to_string(),
            "198.51.100.2:51820".to_string(),
        )]);
        let m = mesh_from_nodes(nodes, "10.44.0.0/16", &endpoints);
        assert_eq!(
            m.nodes.len(),
            2,
            "controller kept despite having no k0s role"
        );
        assert_eq!(m.nodes[0].mesh_ip, "10.44.0.1");
        assert_eq!(m.nodes[0].public_key, "pk-cp");
        assert_eq!(m.nodes[0].pod_cidr, None);
        // cp has no endpoint in the map -> empty; w2's underlay endpoint is carried through.
        assert_eq!(m.nodes[0].endpoint, "");
        assert_eq!(m.nodes[1].endpoint, "198.51.100.2:51820");
        // /32-only peer: no pod CIDR folded in.
        assert_eq!(
            spur_net::mesh::peer_allowed_ips(&m.nodes[0]),
            "10.44.0.1/32"
        );
    }

    fn test_net(wg_enabled: bool, cni: &str) -> ClusterNetworking {
        ClusterNetworking {
            wg_enabled,
            mesh_cidr: "10.44.0.0/16".into(),
            mesh_interface: "spur0".into(),
            // Documentation-range CIDRs (RFC 5737 TEST-NET), distinct from the k0s defaults so a
            // test asserting these actually proves the configured value was carried through.
            pod_cidr: "192.0.2.0/24".into(),
            service_cidr: "198.51.100.0/24".into(),
            cni_mtu: 1450,
            cni: cni.into(),
            control_plane_node: None,
            provisioning_timeout: Duration::from_secs(600),
            kubelet_pulls: Default::default(),
        }
    }

    #[test]
    fn calico_node_address_uses_mesh_ip_when_meshed() {
        let net = test_net(true, "calico");
        let mut n = spur_core::node::Node::new("cp".into(), Default::default());
        n.k0s_mesh_ip = Some("10.44.0.1".into());
        n.address = Some("203.0.113.9".into());
        assert_eq!(
            calico_node_address(net.mesh_native(), &n),
            Some("10.44.0.1")
        );
    }

    #[test]
    fn calico_node_address_falls_back_to_underlay_without_mesh() {
        let net = test_net(false, "calico");
        let mut n = spur_core::node::Node::new("cp".into(), Default::default());
        // A pool-allocated mesh IP can still be present (assigned regardless of wg_enabled), but it's
        // never bound to a real interface here, so it must not be used.
        n.k0s_mesh_ip = Some("10.44.0.1".into());
        n.address = Some("203.0.113.9".into());
        assert_eq!(
            calico_node_address(net.mesh_native(), &n),
            Some("203.0.113.9")
        );
    }

    #[test]
    fn calico_node_address_rejects_an_fqdn_underlay_address() {
        let net = test_net(false, "calico");
        let mut n = spur_core::node::Node::new("cp".into(), Default::default());
        // Node.address may be an FQDN (docs/deployment/native-host.rst), but kubelet --node-ip
        // requires a literal IP -- must defer rather than pass a hostname through.
        n.address = Some("cp.example.internal".into());
        assert_eq!(calico_node_address(net.mesh_native(), &n), None);
    }

    #[test]
    fn controller_k0s_config_picks_vxlan_and_underlay_api_without_mesh() {
        let net = test_net(false, "calico");
        let mut n = spur_core::node::Node::new("cp".into(), Default::default());
        n.k0s_mesh_ip = Some("10.44.0.1".into());
        n.address = Some("203.0.113.9".into());
        let y = controller_k0s_config(&net, &n, 1);
        assert!(y.contains("address: 203.0.113.9"));
        assert!(y.contains("mode: vxlan"));
        assert!(
            !y.contains("10.44.0.1"),
            "the unbound mesh IP must not leak into the config"
        );
    }

    #[test]
    fn controller_k0s_config_keeps_kuberouter_on_the_underlay_when_meshed() {
        let net = test_net(true, "kuberouter");
        let mut n = spur_core::node::Node::new("cp".into(), Default::default());
        n.k0s_mesh_ip = Some("10.44.0.1".into());
        n.address = Some("203.0.113.9".into());
        let y = controller_k0s_config(&net, &n, 1);
        assert!(y.contains("overlay-type: full"));
        assert!(!y.contains("api:"));
        assert!(
            !y.contains("10.44.0.1"),
            "kube-router tunnels over the underlay, so the mesh IP must not be advertised"
        );
    }

    #[test]
    fn controller_k0s_config_keeps_bird_and_mesh_api_when_meshed() {
        let net = test_net(true, "calico");
        let mut n = spur_core::node::Node::new("cp".into(), Default::default());
        n.k0s_mesh_ip = Some("10.44.0.1".into());
        n.address = Some("203.0.113.9".into());
        let y = controller_k0s_config(&net, &n, 1);
        assert!(y.contains("address: 10.44.0.1"));
        assert!(y.contains("mode: bird"));
        // underlay still carried as an alternate SAN so kubectl works over either address.
        assert!(y.contains("203.0.113.9"));
    }

    #[test]
    fn an_in_scope_node_with_no_role_is_not_drift() {
        assert_eq!(
            classify_drift(None, true, Some(("worker", "active"))),
            Drift::None
        );
    }

    #[test]
    fn an_out_of_scope_node_running_k0s_is_drift() {
        assert_eq!(
            classify_drift(None, false, Some(("worker", "active"))),
            Drift::OutOfScope
        );
    }

    #[test]
    fn an_out_of_scope_node_not_running_k0s_is_fine() {
        assert_eq!(
            classify_drift(None, false, Some(("", "inactive"))),
            Drift::None
        );
    }

    #[test]
    fn a_role_that_disagrees_with_the_ledger_is_drift() {
        for (recorded, live) in [
            (K0sRole::Controller, "worker"),
            (K0sRole::Worker, "controller"),
            (K0sRole::Worker, "single"),
            (K0sRole::Controller, "single"),
            (K0sRole::Single, "worker"),
        ] {
            assert_eq!(
                classify_drift(Some(recorded), true, Some((live, "active"))),
                Drift::RoleMismatch,
                "recorded {recorded:?}, live {live}"
            );
        }
    }

    #[test]
    fn a_matching_role_is_not_drift() {
        for role in [K0sRole::Controller, K0sRole::Worker, K0sRole::Single] {
            assert_eq!(
                classify_drift(Some(role), true, Some((&role_str(role), "active"))),
                Drift::None,
                "{role:?}"
            );
        }
    }

    #[test]
    fn a_single_node_reported_as_controller_is_unknown_not_mismatched() {
        assert_eq!(
            classify_drift(Some(K0sRole::Single), true, Some(("controller", "active"))),
            Drift::Unknown
        );
    }

    #[test]
    fn an_assigned_but_inactive_node_is_not_drift() {
        assert_eq!(
            classify_drift(Some(K0sRole::Worker), true, Some(("worker", "inactive"))),
            Drift::None
        );
    }

    #[test]
    fn an_unreachable_agent_is_never_drift() {
        assert_eq!(classify_drift(None, false, None), Drift::Unknown);
        assert_eq!(
            classify_drift(Some(K0sRole::Controller), true, None),
            Drift::Unknown
        );
    }

    #[test]
    fn a_node_that_cannot_name_its_role_is_unknown_not_mismatched() {
        assert_eq!(
            classify_drift(Some(K0sRole::Worker), true, Some(("", "active"))),
            Drift::Unknown
        );
    }

    #[test]
    fn drift_is_reported_on_the_second_visit_and_once_per_episode() {
        let mut t = DriftTracker::default();
        assert_eq!(t.observe("n1", Drift::OutOfScope), None);
        assert_eq!(t.observe("n1", Drift::OutOfScope), Some(Drift::OutOfScope));
        assert_eq!(t.observe("n1", Drift::OutOfScope), None);
    }

    #[test]
    fn a_clean_visit_ends_the_episode() {
        let mut t = DriftTracker::default();
        t.observe("n1", Drift::RoleMismatch);
        t.observe("n1", Drift::RoleMismatch);
        assert_eq!(t.observe("n1", Drift::None), None);
        assert_eq!(t.observe("n1", Drift::RoleMismatch), None);
        assert_eq!(
            t.observe("n1", Drift::RoleMismatch),
            Some(Drift::RoleMismatch)
        );
    }

    #[test]
    fn an_unreadable_visit_neither_confirms_nor_clears() {
        let mut t = DriftTracker::default();
        t.observe("n1", Drift::OutOfScope);
        assert_eq!(t.observe("n1", Drift::Unknown), None);
        assert_eq!(t.observe("n1", Drift::OutOfScope), Some(Drift::OutOfScope));
        assert_eq!(t.observe("n1", Drift::Unknown), None);
        assert_eq!(t.observe("n1", Drift::OutOfScope), None);
    }

    #[test]
    fn a_different_kind_of_drift_starts_confirmation_over() {
        let mut t = DriftTracker::default();
        t.observe("n1", Drift::OutOfScope);
        assert_eq!(t.observe("n1", Drift::RoleMismatch), None);
        assert_eq!(
            t.observe("n1", Drift::RoleMismatch),
            Some(Drift::RoleMismatch)
        );
    }

    #[test]
    fn sightings_are_per_node() {
        let mut t = DriftTracker::default();
        t.observe("n1", Drift::OutOfScope);
        assert_eq!(t.observe("n2", Drift::OutOfScope), None);
    }

    #[test]
    fn an_out_of_scope_node_is_drift_even_with_a_stale_recorded_role() {
        for live in ["worker", "controller"] {
            assert_eq!(
                classify_drift(Some(K0sRole::Worker), false, Some((live, "active"))),
                Drift::OutOfScope,
                "live {live}"
            );
        }
        assert_eq!(
            classify_drift(Some(K0sRole::Worker), false, Some(("worker", "inactive"))),
            Drift::None
        );
    }

    #[test]
    fn an_out_of_scope_node_that_cannot_name_its_role_is_unknown() {
        assert_eq!(
            classify_drift(None, false, Some(("", "active"))),
            Drift::Unknown
        );
    }

    fn scoped_node(name: &str, role: Option<K0sRole>, job: Option<JobId>) -> spur_core::node::Node {
        let mut n = drift_node(name, role);
        n.k0s_cluster_job = job;
        n
    }

    fn scope_names(nodes: Vec<spur_core::node::Node>, key: ClusterKey) -> Vec<String> {
        drift_scope(nodes, key)
            .into_iter()
            .map(|n| n.name)
            .collect()
    }

    #[test]
    fn drift_scope_excludes_nodes_of_other_clusters() {
        let nodes = vec![
            scoped_node("legacy", Some(K0sRole::Worker), None),
            scoped_node("job7", Some(K0sRole::Worker), Some(7)),
            scoped_node("job8", Some(K0sRole::Worker), Some(8)),
            scoped_node("plain", None, None),
        ];
        assert_eq!(
            scope_names(nodes.clone(), ClusterKey::Legacy),
            vec!["legacy", "plain"]
        );
        assert_eq!(
            scope_names(nodes.clone(), ClusterKey::Job(7)),
            vec!["job7", "plain"]
        );
        assert_eq!(
            scope_names(nodes, ClusterKey::Job(8)),
            vec!["job8", "plain"]
        );
    }

    #[test]
    fn drift_scope_of_legacy_is_the_whole_inventory_without_job_clusters() {
        let nodes = vec![
            scoped_node("a", Some(K0sRole::Controller), None),
            scoped_node("b", None, None),
            scoped_node("c", Some(K0sRole::Worker), None),
        ];
        assert_eq!(scope_names(nodes, ClusterKey::Legacy), vec!["a", "b", "c"]);
    }

    fn drift_node(name: &str, role: Option<K0sRole>) -> spur_core::node::Node {
        let mut n = spur_core::node::Node::new(name.to_string(), Default::default());
        n.state = spur_core::node::NodeState::Idle;
        n.k0s_role = role;
        n
    }

    fn workers(names: &[&str]) -> Vec<spur_core::node::Node> {
        names
            .iter()
            .map(|n| drift_node(n, Some(K0sRole::Worker)))
            .collect()
    }

    fn ready() -> K0sClusterState {
        K0sClusterState {
            phase: K0sPhase::Ready,
            ..Default::default()
        }
    }

    fn slice_names(t: &mut DriftTracker, nodes: &[spur_core::node::Node]) -> Vec<String> {
        t.next_probe(&ready(), nodes, &HashSet::new())
            .into_iter()
            .map(|n| n.name.clone())
            .collect()
    }

    #[test]
    fn a_sweep_visits_every_candidate_once() {
        for len in [1usize, 4, 20, 21, 400] {
            let names: Vec<String> = (0..len).map(|i| format!("n{i:03}")).collect();
            let nodes = workers(&names.iter().map(String::as_str).collect::<Vec<_>>());
            let mut t = DriftTracker::default();
            let mut visits: HashMap<String, usize> = HashMap::new();
            let ticks = len.div_ceil(len.div_ceil(DRIFT_SWEEP_TICKS).min(MAX_DRIFT_PROBES));
            for _ in 0..ticks {
                for name in slice_names(&mut t, &nodes) {
                    *visits.entry(name).or_default() += 1;
                }
            }
            assert_eq!(
                visits.len(),
                len,
                "len {len}: unvisited after {ticks} ticks"
            );
            assert!(
                visits.values().all(|&v| v <= 2),
                "len {len}: a node was visited more than twice in one sweep"
            );
        }
    }

    #[test]
    fn the_slice_grows_with_the_fleet_up_to_the_cap() {
        let names = |len: usize| -> Vec<String> { (0..len).map(|i| format!("n{i:04}")).collect() };
        let as_nodes = |v: &[String]| workers(&v.iter().map(String::as_str).collect::<Vec<_>>());
        let mut t = DriftTracker::default();
        assert_eq!(slice_names(&mut t, &as_nodes(&names(4))).len(), 1);
        assert_eq!(slice_names(&mut t, &as_nodes(&names(200))).len(), 10);
        assert_eq!(
            slice_names(&mut t, &as_nodes(&names(1000))).len(),
            MAX_DRIFT_PROBES
        );
        assert!(slice_names(&mut t, &[]).is_empty());
    }

    #[test]
    fn a_phase_blip_resets_readings_but_not_the_sweep_cursor() {
        let nodes = workers(&["a", "b", "c"]);
        let mut t = DriftTracker::default();
        assert_eq!(slice_names(&mut t, &nodes), ["a"]);
        t.observe("a", Drift::RoleMismatch);
        let paused = K0sClusterState {
            phase: K0sPhase::Provisioning,
            ..Default::default()
        };
        assert!(t.next_probe(&paused, &nodes, &HashSet::new()).is_empty());
        assert!(t.seen.is_empty());
        assert_eq!(slice_names(&mut t, &nodes), ["b"]);
    }

    #[test]
    fn nodes_leaving_behind_the_cursor_do_not_skip_the_next_one() {
        let mut t = DriftTracker::default();
        let nodes = workers(&["a", "b", "c", "d", "e", "f"]);
        for want in ["a", "b", "c"] {
            assert_eq!(slice_names(&mut t, &nodes), [want]);
        }
        let shrunk = workers(&["b", "c", "d", "e", "f"]);
        assert_eq!(slice_names(&mut t, &shrunk), ["d"]);
        let grown = workers(&["0", "b", "c", "d", "e", "f"]);
        for want in ["e", "f", "0"] {
            assert_eq!(slice_names(&mut t, &grown), [want]);
        }
    }

    #[test]
    fn a_node_that_stops_being_checked_starts_over() {
        let mut t = DriftTracker::default();
        let mut nodes = workers(&["n1", "n2"]);
        t.observe("n1", Drift::RoleMismatch);
        t.observe("n1", Drift::RoleMismatch);
        t.observe("n2", Drift::RoleMismatch);

        for n in &mut nodes {
            n.state = spur_core::node::NodeState::Down;
        }
        let _ = slice_names(&mut t, &nodes);
        for n in &mut nodes {
            n.state = spur_core::node::NodeState::Idle;
        }
        let _ = slice_names(&mut t, &nodes);

        assert_eq!(t.observe("n2", Drift::RoleMismatch), None);
        assert_eq!(t.observe("n1", Drift::RoleMismatch), None);
        assert_eq!(
            t.observe("n1", Drift::RoleMismatch),
            Some(Drift::RoleMismatch)
        );
    }

    #[test]
    fn a_cluster_brought_back_up_reports_drift_again() {
        for between in [K0sPhase::Down, K0sPhase::Provisioning] {
            let nodes = workers(&["n1"]);
            let mut t = DriftTracker::default();
            t.observe("n1", Drift::RoleMismatch);
            t.observe("n1", Drift::RoleMismatch);

            let paused = K0sClusterState {
                phase: between,
                ..Default::default()
            };
            assert!(t.next_probe(&paused, &nodes, &HashSet::new()).is_empty());
            let _ = slice_names(&mut t, &nodes);

            assert_eq!(t.observe("n1", Drift::RoleMismatch), None, "{between:?}");
            assert_eq!(
                t.observe("n1", Drift::RoleMismatch),
                Some(Drift::RoleMismatch),
                "{between:?}"
            );
        }
    }

    #[test]
    fn a_ready_cluster_keeps_its_episodes() {
        let nodes = workers(&["n1"]);
        let mut t = DriftTracker::default();
        t.observe("n1", Drift::RoleMismatch);
        t.observe("n1", Drift::RoleMismatch);
        let _ = slice_names(&mut t, &nodes);
        assert_eq!(t.observe("n1", Drift::RoleMismatch), None);
    }

    fn candidate_names(nodes: &[spur_core::node::Node], state: &K0sClusterState) -> Vec<String> {
        drift_candidates(nodes, state, &HashSet::new())
            .into_iter()
            .map(|n| n.name.clone())
            .collect()
    }

    #[test]
    fn candidates_skip_nodes_mid_removal() {
        let nodes = workers(&["leaving", "staying"]);
        let removing = HashSet::from(["leaving".to_string()]);
        let names: Vec<_> = drift_candidates(&nodes, &ready(), &removing)
            .into_iter()
            .map(|n| n.name.as_str())
            .collect();
        assert_eq!(names, ["staying"]);
    }

    #[test]
    fn candidates_skip_in_scope_nodes_without_a_role() {
        let nodes = [
            drift_node("cp", Some(K0sRole::Controller)),
            drift_node("fresh", None),
            drift_node("outside", None),
        ];
        let scoped = K0sClusterState {
            member_nodes: vec!["cp".into(), "fresh".into()],
            ..Default::default()
        };
        assert_eq!(candidate_names(&nodes, &scoped), ["cp", "outside"]);

        let unscoped = K0sClusterState::default();
        assert_eq!(candidate_names(&nodes, &unscoped), ["cp"]);
    }

    #[test]
    fn candidates_skip_unhealthy_and_maintenance_nodes() {
        use spur_core::node::NodeState;
        let mut nodes = Vec::new();
        for (name, state) in [
            ("down", NodeState::Down),
            ("drain", NodeState::Drain),
            ("draining", NodeState::Draining),
            ("unknown", NodeState::Unknown),
            ("error", NodeState::Error),
            ("suspended", NodeState::Suspended),
            ("busy", NodeState::Allocated),
        ] {
            let mut n = drift_node(name, Some(K0sRole::Worker));
            n.state = state;
            nodes.push(n);
        }
        assert_eq!(
            candidate_names(&nodes, &K0sClusterState::default()),
            ["busy"]
        );
    }

    fn live(role: &str, state: &str, spurd_owned: bool) -> ComponentStatus {
        ComponentStatus {
            role: role.to_string(),
            state: state.to_string(),
            enabled: state == "active",
            spurd_owned,
            kubernetes_node_name: String::new(),
            cluster_job_id: 0,
        }
    }

    /// A ready cluster scoped to `members`, each recorded as a worker, plus `outside` nodes with
    /// no role.
    fn scoped(members: &[&str], outside: &[&str]) -> (K0sClusterState, Vec<spur_core::node::Node>) {
        let state = K0sClusterState {
            phase: K0sPhase::Ready,
            member_nodes: members.iter().map(|m| m.to_string()).collect(),
            ..Default::default()
        };
        let mut nodes = workers(members);
        nodes.extend(outside.iter().map(|n| drift_node(n, None)));
        (state, nodes)
    }

    fn statuses(entries: &[(&str, ComponentStatus)]) -> HashMap<String, ComponentStatus> {
        entries
            .iter()
            .map(|(n, s)| (n.to_string(), s.clone()))
            .collect()
    }

    /// Run `decide` over every candidate at once, as one full sweep would.
    fn sweep(
        t: &mut DriftTracker,
        c: &mut Correction,
        state: &K0sClusterState,
        nodes: &[spur_core::node::Node],
        live: &HashMap<String, ComponentStatus>,
        enabled: bool,
        now: Instant,
    ) -> Vec<Decision> {
        let none = HashSet::new();
        let _ = t.next_probe(state, nodes, &none);
        let candidates = drift_candidates(nodes, state, &none);
        decide(state, &candidates, live, t, c, enabled, now)
    }

    #[test]
    fn a_node_admitted_back_is_not_mistaken_for_a_returning_stray() {
        let (state, nodes, _) = stray_cluster();
        let mut c = Correction::default();
        c.corrected.insert("stray".into());
        c.pending.insert("other".into(), 1);
        let mut admitted = state.clone();
        admitted.member_nodes.push("stray".into());
        let live = statuses(&[
            ("m1", live("worker", "active", true)),
            ("stray", live("worker", "active", true)),
        ]);
        let mut t = DriftTracker::default();
        let decisions = sweep(
            &mut t,
            &mut c,
            &admitted,
            &nodes,
            &live,
            true,
            Instant::now(),
        );
        assert!(decisions.is_empty(), "{decisions:?}");
        assert!(!c.corrected.contains("stray"));
        assert!(
            c.pending.contains_key("other"),
            "a non-member's pending stop is kept"
        );
    }

    fn stray_cluster() -> (
        K0sClusterState,
        Vec<spur_core::node::Node>,
        HashMap<String, ComponentStatus>,
    ) {
        let (state, nodes) = scoped(&["m1"], &["stray"]);
        let live = statuses(&[
            ("m1", live("worker", "active", true)),
            ("stray", live("worker", "active", true)),
        ]);
        (state, nodes, live)
    }

    #[test]
    fn a_single_sighting_neither_reports_nor_stops() {
        let (state, nodes, live) = stray_cluster();
        let (mut t, mut c) = (DriftTracker::default(), Correction::default());
        let now = Instant::now();
        assert!(sweep(&mut t, &mut c, &state, &nodes, &live, true, now).is_empty());
    }

    #[test]
    fn a_confirmed_spurd_stray_is_reported_and_stopped() {
        let (state, nodes, live) = stray_cluster();
        let (mut t, mut c) = (DriftTracker::default(), Correction::default());
        let now = Instant::now();
        sweep(&mut t, &mut c, &state, &nodes, &live, true, now);
        assert_eq!(
            sweep(&mut t, &mut c, &state, &nodes, &live, true, now),
            [
                Decision::Report("stray".into(), Drift::OutOfScope),
                Decision::Stop("stray".into())
            ]
        );
    }

    #[test]
    fn a_refused_stop_is_reconsidered_on_later_visits() {
        let (state, nodes, live) = stray_cluster();
        let (mut t, mut c) = (DriftTracker::default(), Correction::default());
        let now = Instant::now();
        c.recent.extend(std::iter::repeat_n(now, STOP_BUDGET));
        sweep(&mut t, &mut c, &state, &nodes, &live, true, now);
        assert_eq!(
            sweep(&mut t, &mut c, &state, &nodes, &live, true, now),
            [
                Decision::Report("stray".into(), Drift::OutOfScope),
                Decision::Refuse("stray".into(), Refusal::Budget)
            ]
        );
        let later = now + STOP_BUDGET_WINDOW;
        assert_eq!(
            sweep(&mut t, &mut c, &state, &nodes, &live, true, later),
            [Decision::Stop("stray".into())]
        );
    }

    #[test]
    fn strays_that_are_not_ours_to_stop_are_refused_once_per_episode() {
        for (status, enabled, reason) in [
            (
                live("controller", "active", true),
                true,
                Refusal::ControlPlane,
            ),
            (
                live("worker", "active", false),
                true,
                Refusal::NotSpurdOwned,
            ),
            (live("worker", "active", true), false, Refusal::Disabled),
            (live("controller", "active", true), false, Refusal::Disabled),
        ] {
            let (state, nodes) = scoped(&["m1"], &["stray"]);
            let live = statuses(&[("m1", live("worker", "active", true)), ("stray", status)]);
            let (mut t, mut c) = (DriftTracker::default(), Correction::default());
            let now = Instant::now();
            sweep(&mut t, &mut c, &state, &nodes, &live, enabled, now);
            assert_eq!(
                sweep(&mut t, &mut c, &state, &nodes, &live, enabled, now),
                [
                    Decision::Report("stray".into(), Drift::OutOfScope),
                    Decision::Refuse("stray".into(), reason)
                ],
                "{reason:?}"
            );
            assert!(
                sweep(&mut t, &mut c, &state, &nodes, &live, enabled, now).is_empty(),
                "{reason:?}"
            );
        }
    }

    #[test]
    fn a_non_member_with_a_recorded_role_is_reported_but_never_stopped() {
        let (state, mut nodes, live) = stray_cluster();
        nodes[1].k0s_role = Some(K0sRole::Worker);
        let (mut t, mut c) = (DriftTracker::default(), Correction::default());
        let now = Instant::now();
        sweep(&mut t, &mut c, &state, &nodes, &live, true, now);
        assert_eq!(
            sweep(&mut t, &mut c, &state, &nodes, &live, true, now),
            [Decision::Report("stray".into(), Drift::OutOfScope)]
        );
    }

    fn all_workers_active(names: &[&str]) -> HashMap<String, ComponentStatus> {
        names
            .iter()
            .map(|n| (n.to_string(), live("worker", "active", true)))
            .collect()
    }

    #[test]
    fn mass_drift_trips_the_breaker() {
        let strays = ["s1", "s2", "s3", "s4"];
        let (state, nodes) = scoped(&["m1"], &strays);
        let live = all_workers_active(&["m1", "s1", "s2", "s3", "s4"]);
        let (mut t, mut c) = (DriftTracker::default(), Correction::default());
        let now = Instant::now();
        sweep(&mut t, &mut c, &state, &nodes, &live, true, now);
        let refusals: Vec<_> = sweep(&mut t, &mut c, &state, &nodes, &live, true, now)
            .into_iter()
            .filter(|d| matches!(d, Decision::Refuse(_, Refusal::CircuitBreaker)))
            .collect();
        assert_eq!(refusals.len(), strays.len());
    }

    #[test]
    fn strays_left_by_a_small_cluster_are_stopped_one_per_tick() {
        let (state, nodes) = scoped(&["a", "b"], &["c", "d"]);
        let live = all_workers_active(&["a", "b", "c", "d"]);
        let (mut t, mut c) = (DriftTracker::default(), Correction::default());
        let now = Instant::now();
        sweep(&mut t, &mut c, &state, &nodes, &live, true, now);
        let decisions = sweep(&mut t, &mut c, &state, &nodes, &live, true, now);
        assert!(
            decisions.contains(&Decision::Stop("c".into())),
            "{decisions:?}"
        );
        assert!(decisions.contains(&Decision::Refuse("d".into(), Refusal::Throttled)));
    }

    #[test]
    fn an_unreachable_stray_leaves_the_breaker_count() {
        let (state, nodes, live) = stray_cluster();
        let mut t = DriftTracker::default();
        let mut c = Correction::default();
        sweep(&mut t, &mut c, &state, &nodes, &live, true, Instant::now());
        assert!(t.stoppable.contains("stray"));
        let unreachable = statuses(&[("m1", live["m1"].clone())]);
        sweep(
            &mut t,
            &mut c,
            &state,
            &nodes,
            &unreachable,
            true,
            Instant::now(),
        );
        assert!(!t.stoppable.contains("stray"));
    }

    #[test]
    fn a_stop_that_did_not_take_is_refused_once_per_visit() {
        let (state, nodes, live) = stray_cluster();
        let (mut t, mut c) = (DriftTracker::default(), Correction::default());
        let now = Instant::now();
        sweep(&mut t, &mut c, &state, &nodes, &live, true, now);
        sweep(&mut t, &mut c, &state, &nodes, &live, true, now);
        c.record_stop("stray", now);
        c.pending.insert("stray".into(), 0);
        assert_eq!(
            sweep(&mut t, &mut c, &state, &nodes, &live, true, now),
            [Decision::Refuse("stray".into(), Refusal::StopUnconfirmed)]
        );
    }

    #[test]
    fn every_reported_label_has_a_pre_created_series() {
        for reason in Refusal::ALL {
            assert!(
                spur_metrics::k8s::DRIFT_REFUSAL_REASONS.contains(&reason.label()),
                "{reason:?}"
            );
        }
        for kind in [Drift::OutOfScope, Drift::RoleMismatch, Drift::NotRunning] {
            assert!(
                spur_metrics::k8s::DRIFT_KINDS.contains(&kind.label()),
                "{kind:?}"
            );
        }
    }

    #[test]
    fn a_new_term_starts_drift_handling_over() {
        let mut t = DriftTracker::default();
        let mut c = Correction::default();
        reset_on_new_term(4, &mut t, &mut c);
        t.observe("n", Drift::OutOfScope);
        c.pending.insert("n".into(), 0);
        reset_on_new_term(4, &mut t, &mut c);
        assert!(t.seen.contains_key("n") && c.pending.contains_key("n"));
        reset_on_new_term(5, &mut t, &mut c);
        assert!(t.seen.is_empty() && c.pending.is_empty());
        assert_eq!(c.term, Some(5));
    }

    #[test]
    fn a_stray_controller_does_not_hold_the_breaker_shut() {
        let (state, nodes) = scoped(&["m1"], &["ctl", "stray"]);
        let live = statuses(&[
            ("m1", live("worker", "active", true)),
            ("ctl", live("controller", "active", true)),
            ("stray", live("worker", "active", true)),
        ]);
        let (mut t, mut c) = (DriftTracker::default(), Correction::default());
        let now = Instant::now();
        sweep(&mut t, &mut c, &state, &nodes, &live, true, now);
        let decisions = sweep(&mut t, &mut c, &state, &nodes, &live, true, now);
        assert!(decisions.contains(&Decision::Stop("stray".into())));
    }

    #[test]
    fn at_most_one_stray_is_stopped_per_tick() {
        let members: Vec<String> = (0..8).map(|i| format!("m{i}")).collect();
        let members: Vec<&str> = members.iter().map(String::as_str).collect();
        let (state, nodes) = scoped(&members, &["s1", "s2"]);
        let mut entries: Vec<(&str, ComponentStatus)> = members
            .iter()
            .map(|m| (*m, live("worker", "active", true)))
            .collect();
        entries.push(("s1", live("worker", "active", true)));
        entries.push(("s2", live("worker", "active", true)));
        let live = statuses(&entries);
        let (mut t, mut c) = (DriftTracker::default(), Correction::default());
        let now = Instant::now();
        sweep(&mut t, &mut c, &state, &nodes, &live, true, now);
        let decisions = sweep(&mut t, &mut c, &state, &nodes, &live, true, now);
        assert!(decisions.contains(&Decision::Stop("s1".into())));
        assert!(decisions.contains(&Decision::Refuse("s2".into(), Refusal::Throttled)));
    }

    #[test]
    fn a_node_waits_out_its_backoff_before_another_stop() {
        let (state, nodes, live) = stray_cluster();
        let (mut t, mut c) = (DriftTracker::default(), Correction::default());
        let now = Instant::now();
        c.record_stop("stray", now);
        sweep(&mut t, &mut c, &state, &nodes, &live, true, now);
        assert!(sweep(&mut t, &mut c, &state, &nodes, &live, true, now)
            .contains(&Decision::Refuse("stray".into(), Refusal::Backoff)));
        assert!(sweep(
            &mut t,
            &mut c,
            &state,
            &nodes,
            &live,
            true,
            now + STOP_BACKOFF_FIRST
        )
        .contains(&Decision::Stop("stray".into())));
    }

    #[test]
    fn stop_backoff_doubles_to_its_ceiling_and_resets_after_a_quiet_spell() {
        let mut c = Correction::default();
        let t0 = Instant::now();
        c.record_stop("n", t0);
        assert_eq!(c.backoff["n"].step, STOP_BACKOFF_FIRST);
        c.record_stop("n", t0);
        assert_eq!(c.backoff["n"].step, STOP_BACKOFF_FIRST * 2);
        for _ in 0..10 {
            c.record_stop("n", t0);
        }
        assert_eq!(c.backoff["n"].step, STOP_BACKOFF_MAX);
        c.record_stop("n", t0 + STOP_BACKOFF_MAX * 2);
        assert_eq!(c.backoff["n"].step, STOP_BACKOFF_FIRST);
    }

    #[test]
    fn a_stop_counts_only_once_the_node_stays_stopped() {
        let mut c = Correction::default();
        let inactive = live("", "inactive", false);
        c.pending.insert("n".into(), 0);
        assert_eq!(c.settle("n", Some(&inactive)), None);
        assert_eq!(c.settle("n", None), None);
        assert_eq!(
            c.settle("n", Some(&inactive)),
            Some(Decision::Corrected("n".into()))
        );
        assert_eq!(
            c.settle("n", Some(&live("worker", "active", true))),
            Some(Decision::Recurred("n".into()))
        );
    }

    #[test]
    fn a_stop_that_did_not_take_or_came_back_is_flagged() {
        let active = live("worker", "active", true);
        let mut c = Correction::default();
        c.pending.insert("n".into(), 0);
        assert_eq!(
            c.settle("n", Some(&active)),
            Some(Decision::Refuse("n".into(), Refusal::StopUnconfirmed))
        );

        c.pending.insert("n".into(), 0);
        c.settle("n", Some(&live("", "inactive", false)));
        assert_eq!(
            c.settle("n", Some(&active)),
            Some(Decision::Recurred("n".into()))
        );
    }

    #[test]
    fn a_stop_waits_for_the_record_to_still_call_for_it() {
        let (state, nodes) = scoped(&["m1"], &["stray"]);
        let stray = &nodes[1];
        let none = HashSet::new();
        assert!(stop_still_warranted(Some(stray), &state, &none));
        assert!(!stop_still_warranted(None, &state, &none));

        let mut roled = stray.clone();
        roled.k0s_role = Some(K0sRole::Worker);
        assert!(!stop_still_warranted(Some(&roled), &state, &none));

        let mut added = state.clone();
        added.member_nodes.push("stray".into());
        assert!(!stop_still_warranted(Some(stray), &added, &none));

        let mut resetting = state.clone();
        resetting.reset_requested = true;
        assert!(!stop_still_warranted(Some(stray), &resetting, &none));

        let mut down = state.clone();
        down.phase = K0sPhase::Down;
        assert!(!stop_still_warranted(Some(stray), &down, &none));

        let mut drained = stray.clone();
        drained.state = spur_core::node::NodeState::Drain;
        assert!(!stop_still_warranted(Some(&drained), &state, &none));

        let removing = HashSet::from(["stray".to_string()]);
        assert!(!stop_still_warranted(Some(stray), &state, &removing));
    }

    #[test]
    fn a_degraded_member_that_died_after_degrading_is_not_running() {
        let degraded = K0sClusterState {
            phase: K0sPhase::Degraded,
            ..Default::default()
        };
        let node = drift_node("w1", Some(K0sRole::Worker));
        let inactive = live("", "inactive", false);
        assert_eq!(
            classify(&node, &degraded, Some(&inactive)),
            Drift::NotRunning
        );
        assert_eq!(
            classify(&node, &degraded, Some(&live("worker", "active", true))),
            Drift::None
        );
        assert_eq!(classify(&node, &degraded, None), Drift::Unknown);

        let mut stopped_by_degrade = node.clone();
        stopped_by_degrade.k0s_last_error = Some("not active after 600s".into());
        assert_eq!(
            classify(&stopped_by_degrade, &degraded, Some(&inactive)),
            Drift::None
        );
        assert_eq!(classify(&node, &ready(), Some(&inactive)), Drift::None);
        assert_eq!(
            classify(&node, &degraded, Some(&live("worker", "unknown", false))),
            Drift::Unknown,
            "an agent that could not read systemd is not a dead node"
        );
    }

    #[test]
    fn a_not_running_episode_ends_when_the_node_runs_again() {
        let degraded = K0sClusterState {
            phase: K0sPhase::Degraded,
            ..Default::default()
        };
        let nodes = workers(&["w1"]);
        let down = statuses(&[("w1", live("", "inactive", false))]);
        let up = statuses(&[("w1", live("worker", "active", true))]);
        let (mut t, mut c) = (DriftTracker::default(), Correction::default());
        let now = Instant::now();
        sweep(&mut t, &mut c, &degraded, &nodes, &down, true, now);
        assert_eq!(
            sweep(&mut t, &mut c, &degraded, &nodes, &down, true, now),
            [Decision::Report("w1".into(), Drift::NotRunning)]
        );
        sweep(&mut t, &mut c, &degraded, &nodes, &up, true, now);
        sweep(&mut t, &mut c, &degraded, &nodes, &down, true, now);
        assert_eq!(
            sweep(&mut t, &mut c, &degraded, &nodes, &down, true, now),
            [Decision::Report("w1".into(), Drift::NotRunning)]
        );
    }

    fn backed_off(until: Instant, last_state: spur_core::node::NodeState) -> StartTracker {
        let mut s = StartTracker::default();
        s.backoff.insert(
            "w1".into(),
            StartBackoff {
                until,
                step: START_BACKOFF_FIRST,
                last_state,
            },
        );
        s
    }

    #[test]
    fn a_start_still_running_is_not_resent() {
        let node = drift_node("w1", Some(K0sRole::Worker));
        let now = Instant::now();
        let mut s = StartTracker::default();
        s.in_flight.insert("w1".into(), now);
        assert!(!s.may_start(&node, K0sPhase::Provisioning, now + START_TIMEOUT));
        assert!(s.may_start(
            &node,
            K0sPhase::Provisioning,
            now + START_TIMEOUT + RECONCILE_INTERVAL
        ));
    }

    #[test]
    fn a_failing_start_is_spaced_out_only_while_ready() {
        use spur_core::node::NodeState;
        let node = drift_node("w1", Some(K0sRole::Worker));
        let now = Instant::now();
        let until = now + START_BACKOFF_FIRST;
        assert!(!backed_off(until, NodeState::Idle).may_start(&node, K0sPhase::Ready, now));
        assert!(backed_off(until, NodeState::Idle).may_start(&node, K0sPhase::Ready, until));
        assert!(backed_off(until, NodeState::Idle).may_start(&node, K0sPhase::Provisioning, now));
    }

    #[test]
    fn a_node_back_from_down_drops_its_start_backoff() {
        use spur_core::node::NodeState;
        let mut node = drift_node("w1", Some(K0sRole::Worker));
        let now = Instant::now();
        let mut s = backed_off(now + START_BACKOFF_MAX, NodeState::Idle);
        node.state = NodeState::Down;
        assert!(!s.may_start(&node, K0sPhase::Ready, now));
        node.state = NodeState::Idle;
        assert!(s.may_start(&node, K0sPhase::Ready, now));
        assert!(!s.backoff.contains_key("w1"));
    }

    #[test]
    fn a_start_reply_is_classified_by_what_the_agent_said() {
        use spur_proto::proto::StartClusterComponentResponse as Reply;
        let reply = |started: bool, message: &str| Reply {
            started,
            message: message.into(),
            ..Default::default()
        };
        assert!(matches!(start_outcome(None), StartOutcome::TimedOut));
        let refused = StartError {
            detail: "too small".into(),
            allocation_too_small: true,
        };
        assert!(matches!(
            start_outcome(Some(Err(refused))),
            StartOutcome::AllocationTooSmall(d) if d == "too small"
        ));
        assert!(matches!(
            start_outcome(Some(Err("connect failed".to_string().into()))),
            StartOutcome::Failed(d) if d == "connect failed"
        ));
        assert!(matches!(
            start_outcome(Some(Ok(reply(false, "k0s missing")))),
            StartOutcome::Failed(d) if d == "k0s missing"
        ));
        assert!(matches!(
            start_outcome(Some(Ok(reply(true, "")))),
            StartOutcome::Started
        ));
    }

    struct FakeLeader {
        leader: bool,
        term: u64,
    }

    impl Leadership for FakeLeader {
        async fn confirm(&self) -> bool {
            self.leader
        }

        fn term(&self) -> u64 {
            self.term
        }
    }

    struct CountingLeader {
        caught_up: bool,
        asked: std::cell::Cell<u32>,
    }

    impl Leadership for CountingLeader {
        async fn confirm(&self) -> bool {
            self.asked.set(self.asked.get() + 1);
            self.caught_up
        }

        fn term(&self) -> u64 {
            1
        }
    }

    #[tokio::test]
    async fn every_cluster_waits_for_the_caught_up_leader() {
        let behind = CountingLeader {
            caught_up: false,
            asked: Default::default(),
        };
        let mut gate = CatchUpGate::new(&behind);
        assert!(!gate.allows().await);
        assert!(!gate.allows().await);
        assert!(!gate.allows().await);
        assert_eq!(behind.asked.get(), 1, "asked once per tick");

        let ready = CountingLeader {
            caught_up: true,
            asked: Default::default(),
        };
        let mut gate = CatchUpGate::new(&ready);
        assert!(gate.allows().await);
        assert!(gate.allows().await);
        assert_eq!(ready.asked.get(), 1);
    }

    /// Runs `stop_stray` for the stray of `stray_cluster`, with an address unless `addressless`,
    /// answering the stop with `reply`. Returns the result and whether a stop was sent.
    async fn try_stop(
        leader: FakeLeader,
        mutate: impl FnOnce(&mut spur_core::node::Node),
        reply: Result<(), StopError>,
        c: &mut Correction,
    ) -> (Result<(), Refusal>, bool) {
        let (state, nodes, _) = stray_cluster();
        let mut stray = nodes[1].clone();
        stray.address = Some("127.0.0.1".into());
        mutate(&mut stray);
        let sent = std::cell::Cell::new(false);
        let record = StopRecord {
            node: Some(&stray),
            state: &state,
            removing: &HashSet::new(),
        };
        let send = |_endpoint: String| {
            sent.set(true);
            async move { reply }
        };
        let result = stop_stray(&leader, 7, record, c, Instant::now(), send).await;
        (result, sent.get())
    }

    fn leader() -> FakeLeader {
        FakeLeader {
            leader: true,
            term: 7,
        }
    }

    #[tokio::test]
    async fn a_stop_is_sent_only_when_every_guard_passes() {
        let mut c = Correction::default();
        assert_eq!(
            try_stop(leader(), |_| {}, Ok(()), &mut c).await,
            (Ok(()), true)
        );
        assert_eq!(c.pending.get("stray"), Some(&0));
        assert_eq!(c.recent.len(), 1);
    }

    #[tokio::test]
    async fn a_refused_guard_sends_nothing_and_spends_no_budget() {
        type Mutate = fn(&mut spur_core::node::Node);
        let cases: [(FakeLeader, Mutate, Refusal); 4] = [
            (
                leader(),
                |n| n.k0s_role = Some(K0sRole::Worker),
                Refusal::RecordChanged,
            ),
            (leader(), |n| n.address = None, Refusal::StopFailed),
            (
                FakeLeader {
                    leader: false,
                    term: 7,
                },
                |_| {},
                Refusal::NotLeader,
            ),
            (
                FakeLeader {
                    leader: true,
                    term: 8,
                },
                |_| {},
                Refusal::TermChange,
            ),
        ];
        for (leader, mutate, want) in cases {
            let mut c = Correction::default();
            let got = try_stop(leader, mutate, Ok(()), &mut c).await;
            assert_eq!(got, (Err(want), false), "{want:?}");
            assert!(c.recent.is_empty() && c.backoff.is_empty(), "{want:?}");
        }
    }

    #[tokio::test]
    async fn a_timed_out_stop_waits_for_the_next_probe_and_a_failed_one_backs_off() {
        let mut c = Correction::default();
        let got = try_stop(leader(), |_| {}, Err(StopError::TimedOut), &mut c).await;
        assert_eq!(got, (Ok(()), true));
        assert!(c.pending.contains_key("stray"));

        let mut c = Correction::default();
        let failed = Err(StopError::Failed("refused".into()));
        let got = try_stop(leader(), |_| {}, failed, &mut c).await;
        assert_eq!(got, (Err(Refusal::StopFailed), true));
        assert!(c.pending.is_empty() && c.backoff.contains_key("stray"));
    }

    fn job_record(job_id: JobId, members: &[&str]) -> spur_core::k0s::K8sJobCluster {
        spur_core::k0s::K8sJobCluster {
            job_id,
            name: format!("job-{job_id}"),
            state: K0sClusterState {
                phase: K0sPhase::Ready,
                member_nodes: members.iter().map(|m| m.to_string()).collect(),
                ..Default::default()
            },
            script_released: false,
        }
    }

    #[test]
    fn job_member_nodes_unions_every_job_clusters_members() {
        let records = [job_record(1, &["a", "b"]), job_record(2, &["b", "c"])];
        let got = job_member_nodes(&records);
        assert_eq!(
            got,
            HashSet::from(["a".to_string(), "b".to_string(), "c".to_string()])
        );
        assert!(job_member_nodes(&[]).is_empty());
    }

    #[test]
    fn job_member_nodes_includes_a_control_plane_outside_the_member_list() {
        let mut record = job_record(1, &["w"]);
        record.state.control_plane_nodes = vec!["cp".to_string()];

        let got = job_member_nodes(&[record]);

        assert_eq!(got, HashSet::from(["cp".to_string(), "w".to_string()]));
    }

    #[test]
    fn mesh_membership_is_built_once_for_all_clusters() {
        let mut nodes = vec![
            mesh_node(
                "legacy",
                Some("10.44.0.1"),
                Some("pk-l"),
                None,
                Some("10.42.0.0/24"),
            ),
            mesh_node(
                "job7",
                Some("10.44.0.2"),
                Some("pk-7"),
                None,
                Some("10.42.1.0/24"),
            ),
            mesh_node(
                "job8",
                Some("10.44.0.3"),
                Some("pk-8"),
                None,
                Some("10.42.2.0/24"),
            ),
        ];
        nodes[1].k0s_cluster_job = Some(7);
        nodes[2].k0s_cluster_job = Some(8);
        let m = mesh_from_nodes(nodes, "10.44.0.0/16", &HashMap::new());
        let got: Vec<(&str, Option<&str>)> = m
            .nodes
            .iter()
            .map(|n| (n.hostname.as_str(), n.pod_cidr.as_deref()))
            .collect();
        assert_eq!(
            got,
            [
                ("legacy", Some("10.42.0.0/24")),
                ("job7", Some("10.42.1.0/24")),
                ("job8", Some("10.42.2.0/24")),
            ]
        );
    }

    fn names_of(nodes: &[spur_core::node::Node]) -> Vec<&str> {
        nodes.iter().map(|n| n.name.as_str()).collect()
    }

    #[test]
    fn a_node_named_only_as_job_control_plane_is_left_alone_by_legacy() {
        let mut record = job_record(7, &["worker"]);
        record.state.control_plane_nodes = vec!["cp".into()];
        let claimed = job_member_nodes(&[record]);
        assert_eq!(
            claimed,
            HashSet::from(["worker".to_string(), "cp".to_string()])
        );

        let all = vec![
            scoped_node("cp", None, None),
            scoped_node("plain", None, None),
        ];
        let (members, _) = split_inventory(
            all,
            ClusterKey::Legacy,
            &K0sClusterState::default(),
            &claimed,
        );
        assert_eq!(names_of(&members), ["plain"]);
    }

    #[test]
    fn legacy_inventory_split_leaves_job_cluster_nodes_to_their_cluster() {
        let all = vec![
            scoped_node("plain", None, None),
            scoped_node("legacy", Some(K0sRole::Worker), None),
            scoped_node("jobrole", Some(K0sRole::Worker), Some(7)),
            scoped_node("jobmember", None, None),
        ];
        let claimed = HashSet::from(["jobmember".to_string()]);
        let (members, foreign) = split_inventory(
            all,
            ClusterKey::Legacy,
            &K0sClusterState::default(),
            &claimed,
        );
        assert_eq!(names_of(&members), ["plain", "legacy"]);
        assert_eq!(names_of(&foreign), ["jobrole"]);
    }

    #[test]
    fn job_inventory_split_takes_only_listed_members() {
        let all = vec![
            scoped_node("m1", None, None),
            scoped_node("m2", Some(K0sRole::Worker), Some(7)),
            scoped_node("m3", Some(K0sRole::Worker), None),
            scoped_node("other", None, None),
            scoped_node("other-job", Some(K0sRole::Worker), Some(8)),
        ];
        let state = K0sClusterState {
            member_nodes: vec!["m1".into(), "m2".into(), "m3".into()],
            ..Default::default()
        };
        let (members, foreign) = split_inventory(all, ClusterKey::Job(7), &state, &HashSet::new());
        assert_eq!(names_of(&members), ["m1", "m2"]);
        assert_eq!(names_of(&foreign), ["m3", "other-job"]);
    }

    #[test]
    fn a_job_cluster_with_no_listed_members_has_no_inventory() {
        let all = vec![scoped_node("a", None, None), scoped_node("b", None, None)];
        let (members, _) = split_inventory(
            all,
            ClusterKey::Job(7),
            &K0sClusterState::default(),
            &HashSet::new(),
        );
        assert!(members.is_empty());
    }

    #[test]
    fn a_bootstrap_is_recorded_once_per_cluster_kind() {
        let mut state = K0sClusterState::default();
        assert_eq!(
            bootstrap_record_phase(ClusterKey::Legacy, &state, "a"),
            Some(K0sPhase::Provisioning)
        );
        state.control_plane_node = Some("a".into());
        assert_eq!(
            bootstrap_record_phase(ClusterKey::Legacy, &state, "a"),
            None
        );

        let state = K0sClusterState {
            phase: K0sPhase::Ready,
            ..Default::default()
        };
        assert_eq!(
            bootstrap_record_phase(ClusterKey::Job(7), &state, "a"),
            None,
            "a job cluster never records a bootstrap"
        );
    }

    #[tokio::test]
    async fn stray_stop_is_cancelled_when_a_job_cluster_claims_the_node() {
        let claimed = nodes_to_leave_alone(&HashSet::new(), &[job_record(1, &["stray"])]);
        for (removing, want_sent) in [(claimed, false), (HashSet::new(), true)] {
            let (state, nodes, _) = stray_cluster();
            let mut stray = nodes[1].clone();
            stray.address = Some("127.0.0.1".into());
            let sent = std::cell::Cell::new(false);
            let record = StopRecord {
                node: Some(&stray),
                state: &state,
                removing: &removing,
            };
            let send = |_endpoint: String| {
                sent.set(true);
                async { Ok(()) }
            };
            let mut c = Correction::default();
            let got = stop_stray(&leader(), 7, record, &mut c, Instant::now(), send).await;
            assert_eq!(sent.get(), want_sent);
            let want = if want_sent {
                Ok(())
            } else {
                Err(Refusal::RecordChanged)
            };
            assert_eq!(got, want);
        }
    }

    #[test]
    fn drift_in_one_cluster_does_not_stop_nodes_of_another() {
        let mut nodes = vec![
            drift_node("stray", None),
            scoped_node("job-role", Some(K0sRole::Worker), Some(7)),
            drift_node("job-member", None),
        ];
        nodes[1].k0s_cluster_job = Some(7);
        let claimed = HashSet::from(["job-member".to_string(), "job-role".to_string()]);
        let scope = scope_for_drift(nodes, ClusterKey::Legacy, &claimed);
        assert_eq!(names_of(&scope), ["stray"]);

        for phase in [K0sPhase::Ready, K0sPhase::Down] {
            let state = K0sClusterState {
                phase,
                member_nodes: vec!["legacy-member".into()],
                ..Default::default()
            };
            let live = statuses(&[
                ("stray", live("worker", "active", true)),
                ("job-role", live("worker", "active", true)),
                ("job-member", live("worker", "active", true)),
            ]);
            let (mut t, mut c) = (DriftTracker::default(), Correction::default());
            let now = Instant::now();
            let mut decisions = Vec::new();
            for _ in 0..2 {
                decisions = sweep(&mut t, &mut c, &state, &scope, &live, true, now);
            }
            let touched: Vec<&str> = decisions
                .iter()
                .filter_map(|d| match d {
                    Decision::Stop(n) | Decision::Report(n, _) | Decision::Refuse(n, _) => {
                        Some(n.as_str())
                    }
                    _ => None,
                })
                .collect();
            assert!(
                touched.iter().all(|n| *n == "stray"),
                "{phase:?}: {touched:?}"
            );
        }
    }

    #[test]
    fn scope_for_drift_without_job_clusters_is_the_existing_scope() {
        let nodes = vec![
            scoped_node("a", Some(K0sRole::Controller), None),
            scoped_node("b", None, None),
            scoped_node("c", Some(K0sRole::Worker), None),
        ];
        let got = scope_for_drift(nodes, ClusterKey::Legacy, &HashSet::new());
        assert_eq!(names_of(&got), ["a", "b", "c"]);
    }

    fn stop_results(
        entries: Vec<(&str, Result<(), StopError>)>,
    ) -> Vec<(String, Result<(), StopError>)> {
        entries
            .into_iter()
            .map(|(n, r)| (n.to_string(), r))
            .collect()
    }

    #[test]
    fn only_a_confirmed_stop_clears_a_job_clusters_node() {
        let settled = settle_stops(stop_results(vec![
            ("ok", Ok(())),
            ("slow", Err(StopError::TimedOut)),
            (
                "broken",
                Err(StopError::Failed("stop of broken failed".into())),
            ),
        ]));
        assert_eq!(settled.cleared, ["ok"]);
        let failed: Vec<&str> = settled.failed.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(failed, ["slow", "broken"]);
        assert!(
            settled.failed[0].1.contains("timed out"),
            "{:?}",
            settled.failed
        );
        assert_eq!(settled.failed[1].1, "stop of broken failed");
    }

    fn member(name: &str, role: Option<K0sRole>) -> JoinMember {
        JoinMember::new(name, role, "")
    }

    fn set(names: &[&str]) -> HashSet<String> {
        names.iter().map(|n| n.to_string()).collect()
    }

    #[test]
    fn a_controller_joins_when_its_component_is_active() {
        let members = [member("cp", Some(K0sRole::Controller))];
        assert_eq!(
            joined_members(&members, &set(&["cp"]), Some(&set(&[]))),
            set(&["cp"])
        );
        assert!(joined_members(&members, &set(&[]), Some(&set(&["cp"]))).is_empty());
        assert_eq!(
            joined_members(&members, &set(&["cp"]), None),
            set(&["cp"]),
            "a control plane never appears in the node list, so it does not need it"
        );
    }

    #[test]
    fn a_worker_joins_only_when_the_api_lists_it_ready() {
        let members = [member("w1", Some(K0sRole::Worker))];
        assert!(joined_members(&members, &set(&["w1"]), Some(&set(&[]))).is_empty());
        assert!(joined_members(&members, &set(&[]), Some(&set(&["w1"]))).is_empty());
        assert_eq!(
            joined_members(&members, &set(&["w1"]), Some(&set(&["w1"]))),
            set(&["w1"])
        );
    }

    #[test]
    fn a_single_node_joins_only_when_the_api_lists_it_ready() {
        let members = [member("n1", Some(K0sRole::Single))];
        assert!(joined_members(&members, &set(&["n1"]), Some(&set(&[]))).is_empty());
        assert_eq!(
            joined_members(&members, &set(&["n1"]), Some(&set(&["n1"]))),
            set(&["n1"])
        );
    }

    #[test]
    fn a_worker_joins_under_the_name_its_agent_reports() {
        let members = [JoinMember::new("node1", Some(K0sRole::Worker), "vm-a")];
        assert_eq!(
            joined_members(&members, &set(&["node1"]), Some(&set(&["vm-a"]))),
            set(&["node1"])
        );
        assert!(
            joined_members(&members, &set(&["node1"]), Some(&set(&["node1"]))).is_empty(),
            "the Spur name is not what the API lists"
        );
    }

    #[test]
    fn a_worker_whose_agent_reports_no_name_matches_its_lowercased_spur_name() {
        let members = [JoinMember::new("Node1", Some(K0sRole::Worker), "")];
        assert_eq!(members[0].kubernetes_name, "node1");
        assert_eq!(
            joined_members(&members, &set(&["Node1"]), Some(&set(&["node1"]))),
            set(&["Node1"])
        );
    }

    #[test]
    fn node_names_are_compared_case_insensitively() {
        let members = [JoinMember::new("n1", Some(K0sRole::Worker), "GPU-Host-3")];
        let listed = ready_node_names(vec![spur_proto::proto::K8sNodeCondition {
            name: "Gpu-HOST-3".into(),
            ready: true,
        }]);
        assert_eq!(
            joined_members(&members, &set(&["n1"]), Some(&listed)),
            set(&["n1"])
        );
    }

    #[test]
    fn only_active_workers_missing_from_the_ready_set_are_not_ready() {
        let members = [
            JoinMember::new("cp", Some(K0sRole::Controller), ""),
            JoinMember::new("w1", Some(K0sRole::Worker), "vm-a"),
            JoinMember::new("w2", Some(K0sRole::Worker), "vm-b"),
            JoinMember::new("w3", Some(K0sRole::Worker), "vm-c"),
        ];
        let active = set(&["cp", "w1", "w2"]);
        let joined = joined_members(&members, &active, Some(&set(&["vm-a"])));
        assert_eq!(
            active_but_not_ready(&members, &active, &joined),
            [("w2".to_string(), "vm-b".to_string())],
            "w3 is not active and the controller never needs the API"
        );
    }

    #[test]
    fn an_unroled_member_has_not_joined() {
        let members = [member("x", None)];
        assert!(joined_members(&members, &set(&["x"]), Some(&set(&["x"]))).is_empty());
    }

    #[test]
    fn no_worker_joins_when_the_node_list_is_unavailable() {
        let members = [
            member("cp", Some(K0sRole::Controller)),
            member("w1", Some(K0sRole::Worker)),
            member("n1", Some(K0sRole::Single)),
        ];
        assert_eq!(
            joined_members(&members, &set(&["cp", "w1", "n1"]), None),
            set(&["cp"])
        );
    }

    #[test]
    fn ready_nodes_are_only_the_ones_the_api_reports_ready() {
        let listed = vec![
            spur_proto::proto::K8sNodeCondition {
                name: "a".into(),
                ready: true,
            },
            spur_proto::proto::K8sNodeCondition {
                name: "b".into(),
                ready: false,
            },
        ];
        assert_eq!(ready_node_names(listed), set(&["a"]));
    }
}
