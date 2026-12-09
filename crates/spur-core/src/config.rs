// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::time::Duration;
use thiserror::Error;

use crate::partition::{Partition, PartitionState, PreemptType, TRES_CPU};

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("failed to read config file: {0}")]
    Io(#[from] std::io::Error),
    #[error("failed to parse TOML: {0}")]
    Toml(#[from] toml::de::Error),
    #[error("missing required field: {0}")]
    MissingField(String),
    #[error("invalid value for {field}: {value}")]
    InvalidValue { field: String, value: String },
}

/// Top-level configuration (slurm.conf equivalent, in TOML).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SlurmConfig {
    pub cluster_name: String,

    #[serde(default)]
    pub controller: ControllerConfig,

    #[serde(default)]
    pub accounting: AccountingConfig,

    #[serde(default)]
    pub scheduler: SchedulerConfig,

    #[serde(default)]
    pub auth: AuthConfig,

    #[serde(default)]
    pub partitions: Vec<PartitionConfig>,

    #[serde(default)]
    pub nodes: Vec<NodeConfig>,

    #[serde(default)]
    pub network: NetworkConfig,

    #[serde(default)]
    pub logging: LoggingConfig,

    #[serde(default)]
    pub kubernetes: KubernetesConfig,

    /// Native cluster (k0s) that SPUR provisions and owns. Inverse of `[kubernetes]`.
    #[serde(default)]
    pub cluster: ClusterConfig,

    #[serde(default)]
    pub notifications: NotificationConfig,

    #[serde(default)]
    pub power: PowerConfig,

    #[serde(default)]
    pub federation: FederationConfig,

    /// Topology configuration (switch hierarchy for locality-aware scheduling).
    #[serde(default)]
    pub topology: Option<crate::topology::TopologyConfig>,

    /// Job isolation configuration.
    #[serde(default)]
    pub isolation: IsolationConfig,

    /// Cluster-wide license pool, e.g., {"fluent": 20, "comsol": 5}.
    #[serde(default)]
    pub licenses: HashMap<String, u64>,

    /// Cluster-wide burst-buffer capacity pool.
    #[serde(default)]
    pub burst_buffer: BurstBufferConfig,

    /// Auto-update configuration.
    #[serde(default)]
    pub update: UpdateConfig,

    /// OpenMetrics HTTP export (spurctld, default port 6822).
    #[serde(default)]
    pub metrics: MetricsConfig,

    /// REST API (Slurm-compatible HTTP, default port 6820).
    #[serde(default)]
    pub rest_api: RestApiConfig,

    /// Prolog/epilog hook scripts.
    #[serde(default)]
    pub hooks: HooksConfig,

    /// Device discovery, CDI, and GRES configuration.
    #[serde(default)]
    pub devices: DevicesConfig,

    /// Node admission control.
    #[serde(default)]
    pub admission: AdmissionConfig,

    /// POSIX per-process resource limits applied to job steps at launch.
    #[serde(default)]
    pub rlimits: RlimitsConfig,

    /// cgroup-v2 job resource enforcement (spurd, native-host jobs).
    #[serde(default)]
    pub cgroup: CgroupConfig,

    /// MPI plugin settings for `--mpi=pmix` job steps.
    #[serde(default)]
    pub mpi: MpiConfig,

    /// Node health-check program, run before a node re-enters the schedulable
    /// pool and on an interval; a failure drains the node (spurd).
    #[serde(default)]
    pub health: HealthConfig,

    /// spurd's own channel/RPC timeouts for talking to the controller. Inverse
    /// direction of `[controller] agent_*`.
    #[serde(default)]
    pub spurd: SpurdConfig,

    /// `salloc` behavior, read by the CLI from the submit host's `spur.conf`.
    #[serde(default)]
    pub salloc: SallocConfig,
}

/// Client-side `salloc` settings.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct SallocConfig {
    /// Start the allocation's shell as an interactive step on its first node
    /// instead of on the submit host (Slurm `LaunchParameters=use_interactive_step`).
    #[serde(default)]
    pub use_interactive_step: bool,
}

/// Configuration for auto-update checking and self-update.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateConfig {
    /// Check for updates on daemon startup (default: true).
    #[serde(default = "default_true_fn")]
    pub check_on_startup: bool,

    /// Automatically download and install updates (default: false).
    /// Even when true, daemons will NOT auto-restart.
    #[serde(default)]
    pub auto_update: bool,

    /// Release channel: "stable" or "nightly" (default: "stable").
    #[serde(default = "default_stable")]
    pub channel: String,

    /// Directory for the update check cache file.
    #[serde(default = "default_cache_dir")]
    pub cache_dir: String,
}

fn default_stable() -> String {
    "stable".into()
}
fn default_cache_dir() -> String {
    "/var/cache/spur".into()
}

impl Default for UpdateConfig {
    fn default() -> Self {
        Self {
            check_on_startup: true,
            auto_update: false,
            channel: "stable".into(),
            cache_dir: "/var/cache/spur".into(),
        }
    }
}

/// OpenMetrics export settings for spurctld (separate listener from gRPC 6817).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MetricsConfig {
    /// When false, spurctld does not start the metrics HTTP server.
    #[serde(default = "default_true_fn")]
    pub enabled: bool,
    /// Metrics HTTP listen address (port used when `bind = "loopback"`).
    #[serde(default = "default_metrics_listen_addr")]
    pub listen_addr: String,
    /// `loopback` binds 127.0.0.1; `all` uses `listen_addr` as-is.
    #[serde(default)]
    pub bind: MetricsBind,
    /// Serves `/metrics/jobs-users-accts`, which 404s while false. Off by default
    /// because each job, user, and account becomes its own series.
    #[serde(default)]
    pub high_cardinality: bool,
}

fn default_metrics_listen_addr() -> String {
    "[::]:6822".into()
}

/// Metrics HTTP bind policy.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum MetricsBind {
    #[default]
    Loopback,
    All,
}

impl Default for MetricsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            listen_addr: default_metrics_listen_addr(),
            bind: MetricsBind::Loopback,
            high_cardinality: false,
        }
    }
}

impl MetricsConfig {
    /// Listen socket after applying [`MetricsBind`].
    ///
    /// Returns an error if `listen_addr` is not a valid `SocketAddr`.
    pub fn effective_listen_addr(&self) -> Result<std::net::SocketAddr, ConfigError> {
        let addr = self
            .listen_addr
            .parse::<std::net::SocketAddr>()
            .map_err(|e| ConfigError::InvalidValue {
                field: "metrics.listen_addr".into(),
                value: e.to_string(),
            })?;
        Ok(match self.bind {
            MetricsBind::All => addr,
            MetricsBind::Loopback => std::net::SocketAddr::from(([127, 0, 0, 1], addr.port())),
        })
    }
}

/// REST API settings for spurctld (Slurm-compatible HTTP on a separate port).
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct RestApiConfig {
    /// When false, spurctld does not start the REST server.
    ///
    /// Defaults to FALSE: the REST surface performs no authentication, and its submit handler builds
    /// a job spec directly from the request body, so enabling it on a reachable address exposes
    /// unauthenticated job submission. Enable it only behind an authenticating proxy or on a
    /// loopback/administrative interface.
    #[serde(default)]
    pub enabled: bool,
    /// Allow REST on a non-loopback address when native auth is `plugin = "spur"` and
    /// `mode = "required"`. Off by default: that combination otherwise refuses to start.
    /// Set this only when a trusted gateway sits in front of the listen address.
    #[serde(default)]
    pub allow_non_loopback: bool,
}

/// Prolog and epilog hook script configuration.
///
/// All fields are optional — `None` means no hook is configured for that point.
/// Paths must be fully qualified; no search path is set for security reasons.
/// Hook lifecycle and failure semantics match Slurm.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HooksConfig {
    /// Script run on compute nodes before job launch (Slurm `Prolog`).
    pub prolog: Option<String>,
    /// Script run on compute nodes at job termination (Slurm `Epilog`).
    pub epilog: Option<String>,
    /// Seconds the compute-node `epilog` may run before its process group is
    /// killed and the node drained. Bounded, unlike Slurm's `PrologEpilogTimeout`,
    /// because the node is held for the job until the epilog ends.
    #[serde(default = "default_epilog_timeout_secs")]
    pub epilog_timeout_secs: u32,
    /// Script run on the controller at job allocation (Slurm `PrologSlurmctld`).
    pub prolog_slurmctld: Option<String>,
    /// Script run on the controller at job termination (Slurm `EpilogSlurmctld`).
    pub epilog_slurmctld: Option<String>,
    /// Script run on compute nodes before each job step (Slurm `TaskProlog`).
    pub task_prolog: Option<String>,
    /// Script run on compute nodes after each job step (Slurm `TaskEpilog`).
    pub task_epilog: Option<String>,
    /// Script run on the srun invocation node before step dispatch (Slurm `SrunProlog`).
    pub srun_prolog: Option<String>,
    /// Script run on the srun invocation node after step completion (Slurm `SrunEpilog`).
    pub srun_epilog: Option<String>,
    /// Script run on the controller at submission to accept/reject/modify a job.
    /// Receives the resolved spec as JSON on stdin (Slurm `job_submit.lua` analog).
    pub job_submit: Option<String>,
    /// Lua script defining `slurm_job_submit(job_desc, submit_uid)`, run in a
    /// sandbox at submission. Slurm `job_submit/lua` parity. Runs after `job_submit`.
    pub job_submit_lua: Option<String>,
}

/// Leaves the default `scheduler.complete_wait_secs` above
/// [`SlurmConfig::complete_wait_floor_secs`] with the other defaults.
pub fn default_epilog_timeout_secs() -> u32 {
    120
}

/// Seconds past the agent's kill wait that a job's lifetime-owning supervisor
/// waits for the job's other steps to be killed before it tears the job down.
pub const SIBLING_KILL_MARGIN_SECS: u32 = 5;

/// Upper bound for `epilog_timeout_secs`. A node held for longer than a day
/// for one job's epilog is a hang, not a slow epilog.
pub const MAX_EPILOG_TIMEOUT_SECS: u32 = 86_400;

impl Default for HooksConfig {
    fn default() -> Self {
        Self {
            prolog: None,
            epilog: None,
            epilog_timeout_secs: default_epilog_timeout_secs(),
            prolog_slurmctld: None,
            epilog_slurmctld: None,
            task_prolog: None,
            task_epilog: None,
            srun_prolog: None,
            srun_epilog: None,
            job_submit: None,
            job_submit_lua: None,
        }
    }
}

impl HooksConfig {
    pub fn epilog_timeout(&self) -> Duration {
        Duration::from_secs(u64::from(self.epilog_timeout_secs))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ControllerConfig {
    /// gRPC listen address for the controller.
    #[serde(default = "default_listen_addr")]
    pub listen_addr: String,
    /// REST API listen address.
    #[serde(default = "default_rest_addr")]
    pub rest_addr: String,
    /// Hostname(s) for HA. First is primary.
    #[serde(default = "default_hosts")]
    pub hosts: Vec<String>,
    /// State save location.
    #[serde(default = "default_state_dir")]
    pub state_dir: String,
    /// Max job ID before wrapping.
    #[serde(default = "default_max_job_id")]
    pub max_job_id: u32,
    /// First job ID.
    #[serde(default = "default_one")]
    pub first_job_id: u32,

    /// Raft peers for HA consensus, "host:port" each. Empty = single-node mode.
    /// Must be identically ordered on every controller: node ids derive from
    /// list position, so a reordered list can form an inconsistent voter set.
    /// Example: ["node1:6821", "node2:6821", "node3:6821"]
    #[serde(default)]
    pub peers: Vec<String>,

    /// This node's Raft ID. Normally unset; single-node mode always uses 1.
    /// Otherwise resolved as: explicit value, else position in `peers` (by
    /// hostname), else hostname ordinal (IP-only peers). Must be in
    /// `1..=peers.len()` and, if set, equal its position (index + 1).
    pub node_id: Option<u64>,

    /// Listen address for Raft internal gRPC traffic (separate from client API).
    #[serde(default = "default_raft_listen_addr")]
    pub raft_listen_addr: String,

    /// Seconds without a heartbeat before the leader checks on a node. A node
    /// whose agent still answers is kept; one that fails two checks a health
    /// pass apart is marked Down. Defaults to 90 when absent. Also the
    /// shortest recovery hold before a node still reporting ended jobs is drained.
    #[serde(default)]
    pub heartbeat_timeout_secs: Option<u64>,

    /// Seconds between node-health passes. Configured in TOML as
    /// `[controller] health_tick_secs` (default: 30).
    #[serde(default = "default_health_tick_secs")]
    pub health_tick_secs: u64,

    /// Largest fraction of watched nodes that may be suspect in one health pass
    /// before the leader suspects its own connectivity and marks none Down
    /// (default: 0.5; 1.0 disables the check). Suspects fail a liveness probe or
    /// are operator-managed past the timeout; nodes that only missed a heartbeat
    /// count only in a pass with one of those.
    #[serde(default = "default_max_stale_node_fraction")]
    pub max_stale_node_fraction: f64,

    /// Maximum automatic requeues (excluding preemption) before a job is held
    /// with `JobHoldMaxRequeue`. Configured in TOML as `[controller] max_batch_requeue` (default: 5).
    #[serde(default = "default_max_batch_requeue")]
    pub max_batch_requeue: u32,

    /// Upper bound on the hold placed between automatic requeues after a launch
    /// failure. The hold doubles per attempt, so this caps how long a job with a
    /// large `max_batch_requeue` can wait between retries. Configured in TOML as
    /// `[controller] max_launch_backoff_secs` (default: 300).
    #[serde(default = "default_max_launch_backoff_secs")]
    pub max_launch_backoff_secs: u64,

    /// Hold a job at priority 0 when its prolog fails, instead of requeueing it
    /// for another attempt. On by default: a prolog receives the job's own
    /// context, so the same failure recurs on every node, and retrying would
    /// drain one node per attempt. Turning it off restores the retry, bounded by
    /// `max_batch_requeue`. Configured in TOML as
    /// `[controller] hold_on_prolog_fail` (default: true). Slurm's equivalent is
    /// the inverse `SchedulerParameters=nohold_on_prolog_fail`.
    #[serde(default = "default_hold_on_prolog_fail")]
    pub hold_on_prolog_fail: bool,

    /// Seconds a terminal job stays in controller memory before eviction (default
    /// 3600). `sacct` history is unaffected but `scontrol show job` stops finding
    /// it after the window; runs once per `scheduler.interval_secs` and is floored
    /// to the accounting reconcile interval so a job's DB row can be repaired first.
    #[serde(default = "default_terminal_job_retention_secs")]
    pub terminal_job_retention_secs: u64,

    /// Seconds a node is skipped for new dispatch after rejecting a launch or failing to
    /// be reached, so it isn't re-picked every tick (default 30, 0 disables).
    #[serde(default = "default_dispatch_reject_cooldown_secs")]
    pub dispatch_reject_cooldown_secs: u64,

    /// Ceiling on a single launch or allocation-register RPC to an agent (default 300, 0 disables).
    /// Must exceed the slowest node prolog plus the epilog bound; both can run in the launch call.
    #[serde(default = "default_dispatch_timeout_secs")]
    pub dispatch_timeout_secs: u64,

    /// Budget for establishing a controller-to-agent connection (default 5, 0 falls back to the
    /// OS TCP timeout).
    #[serde(default = "default_agent_connect_timeout_secs")]
    pub agent_connect_timeout_secs: u64,

    /// HTTP/2 ping interval on an open agent connection (default 10, 0 disables keepalive).
    /// Detection of a silent peer takes roughly this plus `agent_keepalive_timeout_secs`.
    #[serde(default = "default_agent_keepalive_interval_secs")]
    pub agent_keepalive_interval_secs: u64,

    /// How long to wait for a ping response before dropping the connection (default 10).
    #[serde(default = "default_agent_keepalive_timeout_secs")]
    pub agent_keepalive_timeout_secs: u64,

    /// Seconds to let in-flight RPCs drain on SIGTERM/SIGINT before forcing shutdown (default 10, 0
    /// waits indefinitely). An `srun` step holds its RPC open for the step's whole runtime.
    #[serde(default = "default_shutdown_grace_secs")]
    pub shutdown_grace_secs: u64,

    /// Where a batch script runs when its job does not say (default `auto`). Read at
    /// dispatch, so a reconfigure applies to every job that has not started yet.
    #[serde(default)]
    pub script_placement: crate::script_placement::ScriptPlacement,
}

fn default_max_batch_requeue() -> u32 {
    5
}

fn default_health_tick_secs() -> u64 {
    30
}

fn default_max_stale_node_fraction() -> f64 {
    0.5
}

fn default_terminal_job_retention_secs() -> u64 {
    3600
}

fn default_dispatch_reject_cooldown_secs() -> u64 {
    30
}

fn default_dispatch_timeout_secs() -> u64 {
    300
}

fn default_shutdown_grace_secs() -> u64 {
    10
}

/// `heartbeat_timeout_secs` when unset.
pub const DEFAULT_HEARTBEAT_TIMEOUT_SECS: u64 = 90;

/// How often `spurd` heartbeats the controller. Shared with the controller so
/// `shutdown_grace_secs` can be checked against `heartbeat_timeout_secs`.
pub const HEARTBEAT_INTERVAL_SECS: u64 = 30;

/// How long `spurctld` waits for pending accounting writes once its shutdown drain ends.
pub const SHUTDOWN_FLUSH_SECS: u64 = 5;

/// Shared with `spurctld`'s agent channel builder, which needs these before any config is loaded.
/// A dial budget or ping interval beyond this is indistinguishable from disabling it.
pub const MAX_AGENT_CHANNEL_TIMEOUT_SECS: u64 = 600;

pub const DEFAULT_AGENT_CONNECT_TIMEOUT_SECS: u64 = 5;
pub const DEFAULT_AGENT_KEEPALIVE_INTERVAL_SECS: u64 = 10;
pub const DEFAULT_AGENT_KEEPALIVE_TIMEOUT_SECS: u64 = 10;

fn default_agent_connect_timeout_secs() -> u64 {
    DEFAULT_AGENT_CONNECT_TIMEOUT_SECS
}

fn default_agent_keepalive_interval_secs() -> u64 {
    DEFAULT_AGENT_KEEPALIVE_INTERVAL_SECS
}

fn default_agent_keepalive_timeout_secs() -> u64 {
    DEFAULT_AGENT_KEEPALIVE_TIMEOUT_SECS
}

fn default_hold_on_prolog_fail() -> bool {
    true
}

fn default_max_launch_backoff_secs() -> u64 {
    300
}

/// Upper bound for `max_launch_backoff_secs`. A per-attempt retry hold beyond a
/// day is not a retry policy, and larger values push the computed hold instant
/// out of chrono's representable range.
pub const MAX_LAUNCH_BACKOFF_SECS: u64 = 86_400;

/// Upper bound for `terminal_job_retention_secs` (one year). Operational
/// guardrail: retaining terminal jobs longer defeats the memory bound.
pub const MAX_TERMINAL_JOB_RETENTION_SECS: u64 = 366 * 24 * 60 * 60;

/// Upper bound for `grp_wall_window_days` (ten years). The window is bound into
/// the consumption query as an `i32`, so anything that could wrap there must be
/// rejected first: a negative interval moves the cutoff into the future and the
/// query matches nothing, leaving every `GrpWall` budget unenforced.
pub const MAX_GRP_WALL_WINDOW_DAYS: u32 = 3650;

fn default_listen_addr() -> String {
    "[::]:6817".into()
}
fn default_raft_listen_addr() -> String {
    "[::]:6821".into()
}
fn default_rest_addr() -> String {
    "[::]:6820".into()
}
fn default_hosts() -> Vec<String> {
    vec!["localhost".into()]
}
fn default_state_dir() -> String {
    "/var/spool/spur".into()
}
fn default_max_job_id() -> u32 {
    999_999_999
}

impl Default for ControllerConfig {
    fn default() -> Self {
        Self {
            listen_addr: "[::]:6817".into(),
            rest_addr: "[::]:6820".into(),
            hosts: vec!["localhost".into()],
            state_dir: "/var/spool/spur".into(),
            max_job_id: 999_999_999,
            first_job_id: 1,
            peers: Vec::new(),
            node_id: None,
            raft_listen_addr: "[::]:6821".into(),
            heartbeat_timeout_secs: None,
            health_tick_secs: default_health_tick_secs(),
            max_stale_node_fraction: default_max_stale_node_fraction(),
            max_batch_requeue: default_max_batch_requeue(),
            max_launch_backoff_secs: default_max_launch_backoff_secs(),
            hold_on_prolog_fail: default_hold_on_prolog_fail(),
            terminal_job_retention_secs: default_terminal_job_retention_secs(),
            dispatch_reject_cooldown_secs: default_dispatch_reject_cooldown_secs(),
            dispatch_timeout_secs: default_dispatch_timeout_secs(),
            agent_connect_timeout_secs: default_agent_connect_timeout_secs(),
            agent_keepalive_interval_secs: default_agent_keepalive_interval_secs(),
            agent_keepalive_timeout_secs: default_agent_keepalive_timeout_secs(),
            shutdown_grace_secs: default_shutdown_grace_secs(),
            script_placement: Default::default(),
        }
    }
}

impl ControllerConfig {
    pub fn effective_heartbeat_timeout_secs(&self) -> u64 {
        self.heartbeat_timeout_secs
            .unwrap_or(DEFAULT_HEARTBEAT_TIMEOUT_SECS)
    }

    /// A warning when a shutdown drain can outlast agent heartbeats: the draining controller
    /// answers none, yet keeps checking node health, so it flags nodes not responding and can
    /// mark operator-managed nodes, which it cannot probe, DOWN.
    pub fn shutdown_grace_warning(&self) -> Option<String> {
        let timeout = self.effective_heartbeat_timeout_secs();
        if self.shutdown_grace_secs == 0 {
            return Some(format!(
                "[controller] shutdown_grace_secs = 0 lets a shutdown drain outlast \
                 heartbeat_timeout_secs ({timeout}s); the draining controller answers no \
                 heartbeats, so it would flag nodes not responding and could mark \
                 operator-managed nodes DOWN"
            ));
        }
        // A node's last heartbeat can be one interval old at the signal, and the flush follows.
        let margin = HEARTBEAT_INTERVAL_SECS + SHUTDOWN_FLUSH_SECS;
        if self.shutdown_grace_secs.saturating_add(margin) < timeout {
            return None;
        }
        Some(format!(
            "[controller] shutdown_grace_secs ({}s) is within {margin}s of heartbeat_timeout_secs \
             ({timeout}s); the draining controller answers no heartbeats, so a full drain would \
             flag nodes not responding and could mark operator-managed nodes DOWN",
            self.shutdown_grace_secs
        ))
    }

    /// Client-facing controller endpoints, one per `hosts` entry, each combined
    /// with the port from `listen_addr`. Used for client-side failover across an
    /// HA quorum.
    pub fn endpoints(&self) -> Vec<String> {
        let port = self.listen_addr.rsplit(':').next().unwrap_or("6817");
        self.hosts
            .iter()
            .map(|host| {
                if host.contains(':') && !host.starts_with('[') {
                    format!("http://[{host}]:{port}")
                } else {
                    format!("http://{host}:{port}")
                }
            })
            .collect()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountingConfig {
    /// PostgreSQL connection string for accounting. When non-empty, spurctld
    /// connects and serves the SlurmAccounting gRPC service on port 6817
    /// alongside the controller API. Empty (default) disables accounting.
    #[serde(default)]
    pub database_url: String,
    /// How often to refresh fairshare/QoS caches from the accounting database.
    #[serde(default = "default_fairshare_refresh_secs")]
    pub fairshare_refresh_secs: u32,
    /// Trailing window over which a QOS's wall-clock consumption is measured for
    /// `GrpWall`. Independent of `scheduler.fairshare_halflife_days`: that fades
    /// old usage for priority scoring, while this is a hard cutoff on a budget, so
    /// the two are tuned for different reasons and are expected to diverge.
    #[serde(default = "default_grp_wall_window_days")]
    pub grp_wall_window_days: u32,
    /// Cluster-wide fallback QOS, applied at submit when a job resolves to no
    /// QOS. The last link in the resolution chain (Slurm's stock `normal`
    /// analogue). Empty (default) = no fallback.
    #[serde(default)]
    pub default_qos: String,
    /// Reject at submit any job that still has no QOS after the resolution
    /// chain. Mirrors Slurm's `AccountingStorageEnforce=qos`. Default false.
    #[serde(default)]
    pub require_qos: bool,
    /// Reject at submit any job whose user resolves to no account at all.
    /// Mirrors Slurm's `AccountingStorageEnforce=associations`. Default false.
    #[serde(default)]
    pub require_association: bool,
    /// Delete `txn` audit-log rows older than this many days. `None` (default)
    /// or `0` disables purging (rows kept forever, matching Slurm's default-off
    /// behavior); a positive value enables the periodic purge.
    #[serde(default)]
    pub txn_retention_days: Option<u32>,
}

impl AccountingConfig {
    /// True when accounting is configured (a database URL is set). When false there is no
    /// association database to consult, so account/association checks have nothing to enforce.
    pub fn enabled(&self) -> bool {
        !self.database_url.is_empty()
    }
}

fn default_fairshare_refresh_secs() -> u32 {
    300
}

fn default_grp_wall_window_days() -> u32 {
    14
}

impl Default for AccountingConfig {
    fn default() -> Self {
        Self {
            database_url: String::new(),
            fairshare_refresh_secs: 300,
            grp_wall_window_days: default_grp_wall_window_days(),
            default_qos: String::new(),
            require_qos: false,
            require_association: false,
            txn_retention_days: None,
        }
    }
}

/// Slurm `EnforcePartLimits` for limits a partition could never meet: `No` lets such jobs
/// pend, `All`/`Any` need all/one requested partition to fit. Load alone never rejects.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Default)]
#[serde(rename_all = "UPPERCASE")]
pub enum EnforcePartLimits {
    #[default]
    No,
    All,
    Any,
}

// Case-insensitive, and accepts Slurm's `YES` alias for `ALL`, so a value like
// `enforce_part_limits = "all"` in spur.conf does not fail controller startup.
impl<'de> Deserialize<'de> for EnforcePartLimits {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        match s.trim().to_ascii_uppercase().as_str() {
            "NO" => Ok(Self::No),
            "ALL" | "YES" => Ok(Self::All),
            "ANY" => Ok(Self::Any),
            other => Err(serde::de::Error::custom(format!(
                "invalid enforce_part_limits '{other}' (expected NO, ALL, or ANY)"
            ))),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SchedulerConfig {
    /// Scheduler plugin name.
    #[serde(default = "default_scheduler_plugin")]
    pub plugin: String,
    /// How often to run the scheduler (seconds).
    #[serde(default = "default_one")]
    pub interval_secs: u32,
    /// Max jobs to evaluate per cycle.
    #[serde(default = "default_max_jobs")]
    pub max_jobs_per_cycle: u32,
    /// Fair-share decay half-life (days).
    #[serde(default = "default_halflife")]
    pub fairshare_halflife_days: u32,
    /// Cluster-wide fallback wall-time (minutes) for a `-t`-less job on a partition
    /// with no `DefaultTime`. `0` (default) leaves such jobs unbounded; > 0 bounds them.
    #[serde(default = "default_time_limit")]
    pub default_time_limit_minutes: u32,
    /// Whether to reject over-limit jobs at submit (Slurm `EnforcePartLimits`).
    #[serde(default)]
    pub enforce_part_limits: EnforcePartLimits,
    /// Max seconds to wait in COMPLETING before force-finishing the job.
    #[serde(default = "default_complete_wait")]
    pub complete_wait_secs: u32,
    /// Seconds between SIGTERM and SIGKILL for every stop except a time or
    /// inactivity limit. Values below [`MIN_EFFECTIVE_KILL_WAIT_SECS`] act as that.
    #[serde(default = "default_kill_wait")]
    pub kill_wait_secs: u32,
    /// The same wait for a job stopped by its time limit or the inactivity
    /// limit, i.e. one that ends `TIMEOUT`. Same floor as `kill_wait_secs`.
    #[serde(default = "default_timeout_kill_wait")]
    pub timeout_kill_wait_secs: u32,
    /// Grace minutes after a reservation ends before cancelling its running jobs.
    #[serde(default)]
    pub resv_overrun_minutes: u32,
    /// Reap an interactive allocation (salloc/srun) whose client has sent no
    /// keepalive for this many seconds. Defaults to `300`; `0` disables reaping,
    /// so abandoned allocations behave as before. Only keepalive-capable
    /// first-party clients are eligible (the K8s operator, third-party API
    /// clients, and CLIs older than v0.9 are exempt). Mirrors Slurm's
    /// `InactiveLimit`.
    #[serde(default = "default_inactive_limit")]
    pub inactive_limit_secs: u32,
    /// Highest base priority a non-admin caller may request at submit (or via
    /// `scontrol update`). Requests above this are clamped, not rejected; at
    /// submit the clamp is reported to the caller as a warning, on the update
    /// path (which has no response field) it is logged. Admins are unaffected.
    /// Defaults to [`crate::job::DEFAULT_PRIORITY`], so a non-admin can lower but
    /// not raise priority — Slurm's `nice`-only model, where boosting priority is
    /// operator-only. Raise it to grant users a band above the baseline.
    #[serde(default = "default_max_user_priority")]
    pub max_user_priority: u32,
    /// Selects the preemption engine. `none` (default, also spelled `off`)
    /// disables preemption entirely; `qos_priority` enables it. Mirrors Slurm's
    /// `PreemptType`.
    #[serde(default)]
    pub preempt_type: PreemptType,
    /// Cluster-wide minimum number of seconds a job must have been running before
    /// it becomes eligible for preemption. Can be overridden per-partition and
    /// per-QOS. `0` (default) means immediately eligible. Mirrors Slurm's
    /// `PreemptExemptTime`.
    #[serde(default)]
    pub preempt_exempt_time: u32,
    /// Keys ranking equal-QOS-priority victims, in precedence order; `[]` leaves node-name order.
    #[serde(default = "default_preempt_victim_order")]
    pub preempt_victim_order: Vec<crate::partition::VictimOrderKey>,
    /// Work units one pending job may spend looking for victims in a pass, per node and
    /// per job that holds nodes: the cost of a search grows with both.
    #[serde(default = "default_preempt_search_per_job_effort")]
    pub preempt_search_per_job_effort: u64,
    /// Milliseconds after which a pass starts no further victim search past its first two,
    /// for reclaim and for preemption each; the jobs not reached wait for a later pass.
    #[serde(default = "default_preempt_search_per_pass_ms")]
    pub preempt_search_per_pass_ms: u64,
    /// Most jobs one pending job may evict at once.
    #[serde(default = "default_preempt_max_victims_per_job")]
    pub preempt_max_victims_per_job: u32,
    /// Most hosts a job's `--nodelist` or `--exclude` may name in a victim search, or the
    /// cluster's node count if that is higher.
    #[serde(default = "default_preempt_max_hosts_per_job")]
    pub preempt_max_hosts_per_job: u32,
    /// Master switch for idle-fill scheduling. `false` (default) means no
    /// behavior change anywhere: an over-quota job never borrows spare capacity.
    #[serde(default)]
    pub idle_fill_enabled: bool,
    /// Minimum seconds a borrowed (idle-fill) job must have been running before
    /// it may be reclaimed. Deliberately separate from `preempt_exempt_time`,
    /// which is unbounded and user-raisable; this is the only guard on reclaim,
    /// so it is short and bounded.
    #[serde(default = "default_idle_fill_exempt_secs")]
    pub idle_fill_exempt_secs: u32,
    /// Ceiling on how many nodes one QOS may hold on loan at once, as a multiple
    /// of that QOS's own group node cap. `0.0` (default) means no ceiling from
    /// this dimension. Bounds a single team's blast radius.
    #[serde(default)]
    pub idle_fill_max_borrow_factor: f64,
    /// Ceiling on how many nodes one QOS may hold on loan at once, as a fraction
    /// of the cluster's registered nodes. `0.0` (default) means no ceiling from
    /// this dimension. Bounds one team against the whole cluster, which the
    /// factor above cannot do because it scales with the team's own quota.
    #[serde(default)]
    pub idle_fill_max_cluster_fraction: f64,
    /// TRES billing weights for fairshare usage computation, in the format
    /// `"CPU=<w>,GRES/gpu=<w>"`.  Omitted weights default to 1.0.  Set
    /// `CPU=0.0,GRES/gpu=1.0` for GPU-only billing on a GPU cluster.
    #[serde(default)]
    pub tres_billing_weights: String,
    /// Periodic cluster-wide usage reset (Slurm `PriorityUsageResetPeriod`).
    /// Valid: "none" (default), "daily", "weekly", "monthly", "quarterly", "yearly".
    #[serde(default)]
    pub usage_reset_period: UsageResetPeriod,
    /// CPUs per GPU for GPU jobs that set neither `-c` nor `--cpus-per-gpu`,
    /// when their partition sets none.
    #[serde(default)]
    pub def_cpu_per_gpu: Option<u32>,
    /// Slurm `max_switch_wait`: the longest a `--switches` job may wait for its
    /// switch count, and the wait of one that names no time.
    #[serde(default = "default_max_switch_wait_secs")]
    pub max_switch_wait_secs: u32,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum UsageResetPeriod {
    #[default]
    None,
    Daily,
    Weekly,
    Monthly,
    Quarterly,
    Yearly,
}

impl UsageResetPeriod {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Daily => "daily",
            Self::Weekly => "weekly",
            Self::Monthly => "monthly",
            Self::Quarterly => "quarterly",
            Self::Yearly => "yearly",
        }
    }
}

impl<'de> serde::Deserialize<'de> for UsageResetPeriod {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        match s.to_ascii_lowercase().as_str() {
            "" | "none" => Ok(Self::None),
            "daily" => Ok(Self::Daily),
            "weekly" => Ok(Self::Weekly),
            "monthly" => Ok(Self::Monthly),
            "quarterly" => Ok(Self::Quarterly),
            "yearly" => Ok(Self::Yearly),
            other => Err(serde::de::Error::custom(format!(
                "unknown usage_reset_period '{other}', expected none/daily/weekly/monthly/quarterly/yearly"
            ))),
        }
    }
}

impl serde::Serialize for UsageResetPeriod {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

/// Parsed TRES billing weights for fairshare computation.
#[derive(Debug, Clone, Copy)]
pub struct BillingWeights {
    pub cpu: f64,
    pub gpu: f64,
}

impl Default for BillingWeights {
    fn default() -> Self {
        Self { cpu: 1.0, gpu: 1.0 }
    }
}

impl BillingWeights {
    /// Parse Slurm-style `TRESBillingWeights` string, e.g.
    /// `"CPU=0.0,GRES/gpu=1.0"`.  Unknown keys (including `Mem`) are silently
    /// ignored (forward-compatible with future TRES types).  Omitted keys keep
    /// their default.  An empty string yields the default weights.
    pub fn parse(s: &str) -> Self {
        let mut w = Self::default();
        for token in s.split(',') {
            let token = token.trim();
            if token.is_empty() {
                continue;
            }
            let Some((key, val)) = token.split_once('=') else {
                continue;
            };
            let key = key.trim().to_ascii_uppercase();
            let val = val.trim();
            let Ok(v) = val.parse::<f64>() else {
                tracing::warn!(key = %key.trim(), value = %val, "TRESBillingWeights: unparseable value, skipping");
                continue;
            };
            match key.as_str() {
                "CPU" => w.cpu = v.max(0.0),
                "GRES/GPU" => w.gpu = v.max(0.0),
                _ => {
                    tracing::warn!(key = %key, "TRESBillingWeights: unrecognized key, skipping");
                }
            }
        }
        w
    }

    /// Compute the weighted billing value from raw CPU and GPU seconds.
    pub fn bill(&self, cpu_seconds: i64, gpu_seconds: i64) -> f64 {
        self.cpu * cpu_seconds as f64 + self.gpu * gpu_seconds as f64
    }
}

/// Largest accepted `scheduler.kill_wait_secs` and
/// `scheduler.timeout_kill_wait_secs` (Slurm's `KillWait` ceiling).
pub const MAX_KILL_WAIT_SECS: u32 = 65533;

/// Floor applied to both kill waits: a shorter wait gives a job's SIGTERM
/// handler no realistic chance to run before SIGKILL.
pub const MIN_EFFECTIVE_KILL_WAIT_SECS: u32 = 5;

impl SchedulerConfig {
    /// The SIGTERM-to-SIGKILL wait to apply, with the floor enforced.
    pub fn effective_kill_wait_secs(&self) -> u32 {
        self.kill_wait_secs.max(MIN_EFFECTIVE_KILL_WAIT_SECS)
    }

    /// The SIGTERM-to-SIGKILL wait for a job stopped by a time or inactivity
    /// limit, with the floor enforced.
    pub fn effective_timeout_kill_wait_secs(&self) -> u32 {
        self.timeout_kill_wait_secs
            .max(MIN_EFFECTIVE_KILL_WAIT_SECS)
    }

    /// The longer of the two SIGTERM-to-SIGKILL waits, floors enforced.
    pub fn longest_effective_kill_wait_secs(&self) -> u32 {
        self.effective_kill_wait_secs()
            .max(self.effective_timeout_kill_wait_secs())
    }
}

/// How often an interactive client (`salloc`/`srun`) pings the controller to
/// keep its allocation attended. Shared with the CLI so `inactive_limit_secs`
/// can be validated against it.
pub const KEEPALIVE_INTERVAL_SECS: u64 = 30;

fn default_scheduler_plugin() -> String {
    "backfill".into()
}
fn default_max_jobs() -> u32 {
    10000
}
fn default_halflife() -> u32 {
    14
}
fn default_time_limit() -> u32 {
    0
}
fn default_complete_wait() -> u32 {
    300
}
fn default_kill_wait() -> u32 {
    5
}
fn default_timeout_kill_wait() -> u32 {
    30
}
fn default_inactive_limit() -> u32 {
    300
}
fn default_max_user_priority() -> u32 {
    crate::job::DEFAULT_PRIORITY
}
fn default_idle_fill_exempt_secs() -> u32 {
    60
}
fn default_preempt_victim_order() -> Vec<crate::partition::VictimOrderKey> {
    crate::partition::DEFAULT_VICTIM_ORDER.to_vec()
}

fn default_preempt_search_per_job_effort() -> u64 {
    150_000
}

fn default_preempt_search_per_pass_ms() -> u64 {
    2000
}

fn default_preempt_max_victims_per_job() -> u32 {
    1024
}

fn default_preempt_max_hosts_per_job() -> u32 {
    8192
}

fn default_max_switch_wait_secs() -> u32 {
    300
}

impl Default for SchedulerConfig {
    fn default() -> Self {
        Self {
            plugin: "backfill".into(),
            interval_secs: 1,
            max_jobs_per_cycle: 10000,
            fairshare_halflife_days: 14,
            default_time_limit_minutes: 0,
            enforce_part_limits: EnforcePartLimits::No,
            complete_wait_secs: 300,
            kill_wait_secs: default_kill_wait(),
            timeout_kill_wait_secs: default_timeout_kill_wait(),
            resv_overrun_minutes: 0,
            inactive_limit_secs: default_inactive_limit(),
            max_user_priority: default_max_user_priority(),
            preempt_type: PreemptType::None,
            preempt_exempt_time: 0,
            preempt_victim_order: default_preempt_victim_order(),
            preempt_search_per_job_effort: default_preempt_search_per_job_effort(),
            preempt_search_per_pass_ms: default_preempt_search_per_pass_ms(),
            preempt_max_victims_per_job: default_preempt_max_victims_per_job(),
            preempt_max_hosts_per_job: default_preempt_max_hosts_per_job(),
            idle_fill_enabled: false,
            idle_fill_exempt_secs: default_idle_fill_exempt_secs(),
            idle_fill_max_borrow_factor: 0.0,
            idle_fill_max_cluster_fraction: 0.0,
            tres_billing_weights: String::new(),
            usage_reset_period: UsageResetPeriod::None,
            def_cpu_per_gpu: None,
            max_switch_wait_secs: default_max_switch_wait_secs(),
        }
    }
}

impl SchedulerConfig {
    pub fn billing_weights(&self) -> BillingWeights {
        BillingWeights::parse(&self.tres_billing_weights)
    }
}

/// How strictly the control plane authenticates its callers.
///
/// Exists so a running cluster can adopt authentication without an outage: bring the control plane
/// up in `permissive`, roll credentials out to clients (the logs name every caller still
/// unauthenticated), then flip to `required`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AuthMode {
    /// Do not authenticate at all; trust the identity asserted by the client.
    Disabled,
    /// Verify a credential when one is presented, and reject it if invalid; fall back to the
    /// client-asserted identity when none is presented, logging the caller. The default, because
    /// flipping an existing cluster straight to `required` locks out every client at once.
    #[default]
    Permissive,
    /// Require a valid credential on every request.
    Required,
}

impl AuthMode {
    pub fn as_str(self) -> &'static str {
        match self {
            AuthMode::Disabled => "disabled",
            AuthMode::Permissive => "permissive",
            AuthMode::Required => "required",
        }
    }
}

/// A category of information a site chooses to hide from ordinary users, mirroring
/// Slurm's `PrivateData`. The default is empty: every authenticated user sees
/// everything, as a stock `slurm.conf` does. Operators and Administrators are
/// never subject to these restrictions.
///
/// Any string parses, so agents and the CLI keep reading a `spur.conf` that names a
/// category from a newer release. Only `spurctld` enforces it, so it alone rejects
/// [`PrivateData::Unsupported`] via [`AuthConfig::check_private_data`].
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(from = "String", into = "String")]
pub enum PrivateData {
    /// Hide other users' jobs from the live queue and from `sacct`.
    Jobs,
    /// Pin usage reads (`assoc_mgr`, `sshare`, `sreport` utilization) to the caller,
    /// widened to the accounts a coordinator runs.
    Usage,
    /// Pin `sacctmgr show user` to the caller. `show association` widens to the
    /// accounts a coordinator runs.
    Users,
    /// List `sacctmgr show account` only to coordinators, and only the accounts they
    /// coordinate.
    Accounts,
    /// Pin `scontrol show reservation` to reservations the caller can use.
    Reservations,
    Unsupported(String),
}

impl From<String> for PrivateData {
    fn from(name: String) -> Self {
        match name.as_str() {
            "jobs" => PrivateData::Jobs,
            "usage" => PrivateData::Usage,
            "users" => PrivateData::Users,
            "accounts" => PrivateData::Accounts,
            "reservations" => PrivateData::Reservations,
            _ => PrivateData::Unsupported(name),
        }
    }
}

impl From<PrivateData> for String {
    fn from(category: PrivateData) -> Self {
        match category {
            PrivateData::Jobs => "jobs".into(),
            PrivateData::Usage => "usage".into(),
            PrivateData::Users => "users".into(),
            PrivateData::Accounts => "accounts".into(),
            PrivateData::Reservations => "reservations".into(),
            PrivateData::Unsupported(name) => name,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthConfig {
    /// Auth plugin: `"jwt"` (bearer tokens), `"spur"` (native per-RPC mint), or `"none"`.
    /// `"munge"` is recognised but not implemented and is rejected at startup rather
    /// than silently ignored.
    pub plugin: String,
    /// How strictly callers are authenticated. See [`AuthMode`].
    #[serde(default)]
    pub mode: AuthMode,
    /// HMAC signing secret (inline), signing and verifying both user credentials
    /// (`spur token user`) and node admission tokens; used literally, and the
    /// resolved key is captured at startup, not updated by `reconfigure`.
    pub jwt_key: Option<String>,
    /// Path to a regular file containing the JWT secret key.
    pub jwt_key_file: Option<String>,
    /// Allow jobs to execute as uid 0 (root).
    ///
    /// Default false, and deliberately so: `uid` arrives on the wire as part of the job spec, and a
    /// job requesting uid 0 previously *skipped* the privilege drop rather than failing it, so any
    /// peer that could reach the controller could obtain root on a compute node. Enable only on a
    /// cluster where every submitter is already trusted with root.
    #[serde(default)]
    pub allow_root_jobs: bool,
    /// Usernames that bind Administrator regardless of accounting.
    #[serde(default)]
    pub cluster_admins: Vec<String>,
    /// NSS groups that bind Administrator. Matching is case-insensitive.
    #[serde(default)]
    pub admin_groups: Vec<String>,
    /// NSS groups that bind Operator.
    #[serde(default)]
    pub operator_groups: Vec<String>,
    /// When true, a verified UID 0 native identity is Administrator.
    #[serde(default)]
    pub allow_uid_zero_administrator: bool,
    /// Categories of information hidden from ordinary users, mirroring Slurm's
    /// `PrivateData`. Empty (the default) means every authenticated user sees
    /// everything. Operators and Administrators are always exempt.
    #[serde(default)]
    pub private_data: BTreeSet<PrivateData>,
}

impl Default for AuthConfig {
    fn default() -> Self {
        Self {
            plugin: "jwt".into(),
            mode: AuthMode::default(),
            jwt_key: None,
            jwt_key_file: None,
            allow_root_jobs: false,
            cluster_admins: Vec::new(),
            admin_groups: Vec::new(),
            operator_groups: Vec::new(),
            allow_uid_zero_administrator: false,
            private_data: BTreeSet::new(),
        }
    }
}

impl AuthConfig {
    /// Whether other users' jobs are hidden from an ordinary caller.
    pub fn jobs_private(&self) -> bool {
        self.private_data.contains(&PrivateData::Jobs)
    }

    /// Whether other users' usage is hidden from an ordinary caller.
    pub fn usage_private(&self) -> bool {
        self.private_data.contains(&PrivateData::Usage)
    }

    /// Whether other users' accounting rows are hidden from an ordinary caller.
    pub fn users_private(&self) -> bool {
        self.private_data.contains(&PrivateData::Users)
    }

    /// Whether accounts the caller does not belong to are hidden.
    pub fn accounts_private(&self) -> bool {
        self.private_data.contains(&PrivateData::Accounts)
    }

    /// Whether reservations the caller cannot use are hidden.
    pub fn reservations_private(&self) -> bool {
        self.private_data.contains(&PrivateData::Reservations)
    }

    /// A warning when `private_data` is set but a caller can bypass it by sending no credential.
    pub fn private_data_warning(&self) -> Option<&'static str> {
        if self.private_data.is_empty() || self.mode == AuthMode::Required {
            return None;
        }
        Some(
            "[auth] private_data restricts only callers that present a credential; without \
             mode = \"required\", a caller that sends none still sees every job, user, \
             account, reservation, and usage scope",
        )
    }

    /// Reject a `private_data` category this release does not enforce, so a typo or
    /// an unimplemented Slurm category fails loudly instead of leaving data visible.
    pub fn check_private_data(&self) -> Result<(), ConfigError> {
        let unsupported = self.private_data.iter().find_map(|c| match c {
            PrivateData::Unsupported(name) => Some(name.as_str()),
            _ => None,
        });
        match unsupported {
            Some(name) => Err(ConfigError::InvalidValue {
                field: "auth.private_data".into(),
                value: format!(
                    "{name:?} (supported: \"jobs\", \"usage\", \"users\", \"accounts\", \
                     \"reservations\")"
                ),
            }),
            None => Ok(()),
        }
    }

    /// Resolve the signing key once at process startup.
    ///
    /// `jwt_key` is always treated as a literal secret. `jwt_key_file` is the explicit
    /// file-backed form. A trailing line ending in the file is ignored so a file created with
    /// `echo` has the same secret as its inline form.
    pub fn resolved_jwt_key(&self) -> Result<Option<String>, ConfigError> {
        if self.jwt_key.is_some() && self.jwt_key_file.is_some() {
            return Err(ConfigError::InvalidValue {
                field: "auth".into(),
                value: "jwt_key and jwt_key_file cannot both be set".into(),
            });
        }

        if let Some(value) = &self.jwt_key {
            if value.trim().is_empty() {
                return Err(ConfigError::InvalidValue {
                    field: "auth.jwt_key".into(),
                    value: "must not be blank".into(),
                });
            }
            return Ok(Some(value.clone()));
        }

        let Some(path) = &self.jwt_key_file else {
            return Ok(None);
        };

        let path = Path::new(path);
        let metadata = std::fs::metadata(path)?;
        if !metadata.is_file() {
            return Err(ConfigError::InvalidValue {
                field: "auth.jwt_key_file".into(),
                value: format!("{} is not a regular file", path.display()),
            });
        }

        let key = std::fs::read_to_string(path)?;
        let key = key.trim_end_matches(['\r', '\n']).to_owned();
        if key.trim().is_empty() {
            return Err(ConfigError::InvalidValue {
                field: "auth.jwt_key_file".into(),
                value: "contains a blank signing key".into(),
            });
        }
        Ok(Some(key))
    }

    pub fn has_jwt_key(&self) -> bool {
        match self.resolved_jwt_key() {
            Ok(key) => key.is_some(),
            Err(error) => {
                tracing::warn!(%error, "failed to resolve jwt key; treating as not configured");
                false
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PartitionConfig {
    pub name: String,
    #[serde(default)]
    pub default: bool,
    #[serde(default = "default_partition_state")]
    pub state: String,
    #[serde(default)]
    pub nodes: String,
    #[serde(default)]
    pub selector: HashMap<String, String>,
    pub max_time: Option<String>,
    pub default_time: Option<String>,
    pub max_nodes: Option<u32>,
    #[serde(default = "default_one")]
    pub min_nodes: u32,
    #[serde(default)]
    pub allow_accounts: Vec<String>,
    #[serde(default)]
    pub allow_groups: Vec<String>,
    #[serde(default)]
    pub deny_accounts: Vec<String>,
    #[serde(default)]
    pub deny_qos: Vec<String>,
    #[serde(default)]
    pub allow_qos: Vec<String>,
    /// Partition QOS: its limits (e.g. `MaxTRESPU`) bound every job in the
    /// partition, whatever its account or job QOS.
    #[serde(default)]
    pub qos: Option<String>,
    #[serde(default)]
    pub priority_tier: u32,
    #[serde(default)]
    pub preempt_mode: String,
    /// Minimum seconds a job must have been running before it is eligible for
    /// preemption from this partition. Overrides the cluster-wide default.
    /// `None` defers to `scheduler.preempt_exempt_time`.
    #[serde(default)]
    pub preempt_exempt_time: Option<u32>,
    /// Seconds a preempted job gets to wind down before it is killed. Used when
    /// the victim's QOS leaves its grace time unset; the highest value among the
    /// partitions the job runs in applies. `None` means unset.
    #[serde(default)]
    pub grace_time: Option<u32>,
    /// Cumulative per-node cap on this partition's jobs, keyed by TRES
    /// (`cpu`, `mem` in MiB, `gres/gpu`, `gres/gpu:<type>`).
    #[serde(default)]
    pub max_tres_per_node: BTreeMap<String, u64>,
    /// Slurm `MaxCPUsPerNode`: shorthand for `max_tres_per_node.cpu`.
    #[serde(default)]
    pub max_cpus_per_node: Option<u32>,
    /// Per-job memory policy (MiB), Slurm `MaxMemPerNode`/`MaxMemPerCPU`/
    /// `DefMemPer*`. At most one `max_mem_*` and one `def_mem_*` may be set.
    #[serde(default)]
    pub max_mem_per_node: Option<u64>,
    #[serde(default)]
    pub max_mem_per_cpu: Option<u64>,
    #[serde(default)]
    pub def_mem_per_node: Option<u64>,
    #[serde(default)]
    pub def_mem_per_cpu: Option<u64>,
    #[serde(default)]
    pub def_mem_per_gpu: Option<u64>,
    /// CPUs per GPU for GPU jobs that set neither `-c` nor `--cpus-per-gpu`.
    #[serde(default)]
    pub def_cpu_per_gpu: Option<u32>,
    /// Named topology (Slurm `Topology=`); unset uses the cluster default.
    #[serde(default)]
    pub topology: Option<String>,
    /// Slurm `DefSegmentSize`: the segment size of a job that requests none.
    #[serde(default)]
    pub def_segment_size: Option<u32>,
    /// Slurm `Exclusive=TOPO`: every job here holds its base blocks alone.
    #[serde(default)]
    pub exclusive_topo: bool,
}

impl PartitionConfig {
    /// The partition topology change a reconfigure applies, with the same
    /// rules as [`PartitionConfig::qos_update`]: an absent key keeps the
    /// runtime value and `topology = ""` clears it.
    pub fn topology_update(&self) -> Option<Option<String>> {
        self.topology
            .as_ref()
            .map(|t| Some(t.clone()).filter(|t| !t.is_empty()))
    }

    /// The partition QOS change a reconfigure applies: an absent key keeps the
    /// runtime value, so a QOS set with `scontrol update` is not silently lifted,
    /// and `qos = ""` clears it.
    pub fn qos_update(&self) -> Option<Option<String>> {
        self.qos
            .as_ref()
            .map(|q| Some(q.clone()).filter(|q| !q.is_empty()))
    }

    /// The per-node cap map with the `max_cpus_per_node` alias folded into
    /// the `cpu` key. [`SlurmConfig::validate`] rejects setting both.
    pub fn effective_max_tres_per_node(&self) -> BTreeMap<String, u64> {
        let mut caps = self.max_tres_per_node.clone();
        if let Some(cpus) = self.max_cpus_per_node {
            caps.entry(TRES_CPU.to_string()).or_insert(u64::from(cpus));
        }
        caps
    }

    fn validate_cpu_cap_alias(&self) -> Result<(), ConfigError> {
        // Two spellings of one cap would leave the effective value to a
        // precedence rule an operator cannot see, so require exactly one.
        let (Some(alias), Some(cpu)) =
            (self.max_cpus_per_node, self.max_tres_per_node.get(TRES_CPU))
        else {
            return Ok(());
        };
        Err(ConfigError::InvalidValue {
            field: format!("partitions.{}.max_cpus_per_node", self.name),
            value: format!("{alias} conflicts with max_tres_per_node.cpu = {cpu} (set only one)"),
        })
    }

    /// `scontrol` and the API read 0 as "unset", so a 0 here would mean
    /// something else once fed back through them.
    fn validate_nonzero_limit_knobs(&self) -> Result<(), ConfigError> {
        let knobs = [
            ("max_cpus_per_node", self.max_cpus_per_node.map(u64::from)),
            ("max_mem_per_node", self.max_mem_per_node),
            ("max_mem_per_cpu", self.max_mem_per_cpu),
            ("def_mem_per_node", self.def_mem_per_node),
            ("def_mem_per_cpu", self.def_mem_per_cpu),
            ("def_mem_per_gpu", self.def_mem_per_gpu),
            ("def_cpu_per_gpu", self.def_cpu_per_gpu.map(u64::from)),
        ];
        let Some((knob, _)) = knobs.into_iter().find(|(_, value)| *value == Some(0)) else {
            return Ok(());
        };
        Err(ConfigError::InvalidValue {
            field: format!("partitions.{}.{knob}", self.name),
            value: "0 (omit the key for no limit; to forbid a resource, set it to 0 in max_tres_per_node)".into(),
        })
    }
}

fn default_partition_state() -> String {
    "UP".into()
}
fn default_one() -> u32 {
    1
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeConfig {
    /// Hostlist pattern for this node definition. Optional when selector is used.
    #[serde(default)]
    pub names: String,
    /// Label selector: apply this config to nodes matching ALL key-value pairs.
    #[serde(default)]
    pub selector: HashMap<String, String>,
    /// Cap on schedulable CPUs. 0 = unset (use detected). Never exceeds detected.
    #[serde(default)]
    pub cpus: u32,
    /// Cap on schedulable memory (MiB). 0 = unset (use detected). Never exceeds detected.
    #[serde(default)]
    pub memory_mb: u64,
    /// Memory (MiB) reserved for the OS/runtime, subtracted from detected memory
    /// so jobs cannot be packed into headroom the host needs. 0 = none.
    #[serde(default, alias = "mem_spec_limit")]
    pub reserved_memory_mb: u64,
    #[serde(default)]
    pub gres: Vec<String>,
    #[serde(default)]
    pub features: Vec<String>,
    /// Default comm address when the agent has not registered one yet. Does not
    /// override an agent-registered address.
    pub address: Option<String>,
    /// Scheduling weight. Higher weight = preferred for scheduling.
    #[serde(default = "default_one")]
    pub weight: u32,
    /// Physical cores set aside for node services (Slurm `CoreSpecCount`).
    #[serde(default)]
    pub core_spec_count: Option<u32>,
    /// OS CPU IDs set aside for node services, widened to whole cores.
    /// Unlike Slurm's `CpuSpecList`, these are OS IDs, not abstract IDs.
    #[serde(default)]
    pub cpu_spec_list: Option<String>,
    /// Cores reserved next to each GPU for jobs holding that GPU (Slurm
    /// `RestrictedCoresPerGPU`). Restart-only, like the spec settings.
    #[serde(default)]
    pub restricted_cores_per_gpu: Option<u32>,
    /// Keep spurd's threads off the spec CPUs (Slurm `SlurmdOffSpec`, inverted
    /// default). Supervisors inherit the mask in effect when they are started.
    #[serde(default = "default_true_fn")]
    pub daemons_off_spec: bool,
}

/// Network / WireGuard mesh configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NetworkConfig {
    /// Enable WireGuard mesh networking between nodes.
    #[serde(default)]
    pub wg_enabled: bool,
    /// CIDR block for WireGuard address allocation (default: 10.44.0.0/16).
    #[serde(default = "default_wg_cidr")]
    pub wg_cidr: String,
    /// WireGuard interface name (default: spur0).
    #[serde(default = "default_wg_interface")]
    pub wg_interface: String,
    /// WireGuard listen port (default: 51820).
    #[serde(default = "default_wg_port")]
    pub wg_port: u16,
    /// Agent gRPC listen port (default: 6818).
    #[serde(default = "default_agent_port")]
    pub agent_port: u16,
    /// Reject agent registrations whose comm address is not routable (loopback,
    /// unspecified, or link-local).
    #[serde(default)]
    pub reject_loopback_comm_addr: bool,
}

fn default_wg_cidr() -> String {
    "10.44.0.0/16".into()
}
fn default_wg_interface() -> String {
    "spur0".into()
}
fn default_wg_port() -> u16 {
    51820
}
fn default_agent_port() -> u16 {
    6818
}

impl Default for NetworkConfig {
    fn default() -> Self {
        Self {
            wg_enabled: false,
            wg_cidr: "10.44.0.0/16".into(),
            wg_interface: "spur0".into(),
            wg_port: 51820,
            agent_port: 6818,
            reject_loopback_comm_addr: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoggingConfig {
    // Defaulted because `audit_rpcs` gave this section its first reason to exist
    // in a config file, and requiring the two inert fields alongside it is noise.
    #[serde(default = "default_log_level")]
    pub level: String,
    #[serde(default = "default_log_format")]
    pub format: String,
    pub file: Option<String>,
    /// Every authenticated controller RPC, reads included, on the `audit_rpc`
    /// target. Slurm's `DebugFlags=AuditRPCs`; off by default as the largest log.
    #[serde(default)]
    pub audit_rpcs: bool,
}

fn default_log_level() -> String {
    "info".into()
}

fn default_log_format() -> String {
    "text".into()
}

#[cfg(test)]
mod logging_config_tests {
    use super::*;

    #[test]
    fn audit_rpcs_alone_parses() {
        // Enabling the audit log must not force an operator to also restate the
        // two fields no daemon reads.
        let cfg: LoggingConfig = toml::from_str("audit_rpcs = true").expect("must parse");
        assert!(cfg.audit_rpcs);
        assert_eq!(cfg.level, "info");
        assert_eq!(cfg.format, "text");
    }

    #[test]
    fn an_empty_logging_section_keeps_the_defaults() {
        let cfg: LoggingConfig = toml::from_str("").expect("must parse");
        assert!(!cfg.audit_rpcs);
        assert_eq!(cfg.level, "info");
    }
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self {
            level: default_log_level(),
            format: default_log_format(),
            file: None,
            audit_rpcs: false,
        }
    }
}

/// Kubernetes integration configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KubernetesConfig {
    /// Enable K8s integration.
    #[serde(default)]
    pub enabled: bool,
    /// Path to kubeconfig file. If empty, uses in-cluster config.
    #[serde(default)]
    pub kubeconfig: Option<String>,
    /// K8s namespace for SpurJob CRDs and Pods.
    #[serde(default = "default_k8s_namespace")]
    pub namespace: String,
    /// Label selector for K8s nodes to include in the Spur pool.
    #[serde(default = "default_k8s_node_selector")]
    pub node_label_selector: String,
}

fn default_k8s_namespace() -> String {
    "spur".into()
}

fn default_k8s_node_selector() -> String {
    "spur.amd.com/managed=true".into()
}

impl Default for KubernetesConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            kubeconfig: None,
            namespace: "spur".into(),
            node_label_selector: "spur.amd.com/managed=true".into(),
        }
    }
}

/// Native cluster (k0s) integration — SPUR OWNS the Kubernetes cluster lifecycle
/// (`spur k8s up/down`, spurd-owned k0s systemd units, GPU CDI on join). This is the
/// inverse of `[kubernetes]` above (which lets SPUR run *inside* an existing k8s and accept
/// SpurJob CRDs); the two are intentionally distinct sections.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClusterConfig {
    /// Enable SPUR-managed k0s. When false, spurd never touches systemd/k0s.
    #[serde(default)]
    pub enabled: bool,
    /// Kubernetes distribution SPUR manages. Only "k0s" is supported today.
    #[serde(default = "default_cluster_distro")]
    pub distro: String,
    /// Pod network CIDR, passed to k0s regardless of `cni`. Calico bird native routing over the
    /// mesh also carves per-node /24s from this.
    #[serde(default = "default_pod_cidr")]
    pub pod_cidr: String,
    /// Service network CIDR.
    #[serde(default = "default_service_cidr")]
    pub service_cidr: String,
    /// CNI MTU (Calico only). Defaults to 1450 to leave headroom for WireGuard's ~50-byte overhead
    /// over the mesh; set explicitly if your underlay differs. Emitted into the generated k0s config.
    #[serde(default = "default_cni_mtu")]
    pub cni_mtu: u16,
    /// Hostname of the node that runs the k0s control plane. Empty = pick from inventory.
    #[serde(default)]
    pub control_plane_node: Option<String>,
    /// HA control-plane count (1, 3, or 5). Overridden per-invocation by `spur k8s up --replicas`.
    #[serde(default = "default_control_plane_replicas")]
    pub control_plane_replicas: u32,
    /// k0s release to install/run (e.g. "v1.36.5+k0s.0", or "latest"). Pinned to a known-good
    /// version by default; bumped per spur release. spurd installs this if the binary is missing.
    #[serde(default = "default_k0s_version")]
    pub k0s_version: String,
    /// Filesystem path to the k0s binary (install target + what the systemd unit runs).
    #[serde(default = "default_k0s_binary")]
    pub k0s_binary: String,
    /// CNI mode: "kuberouter" (k0s default, run with `overlay-type=full` so pod traffic is
    /// IPIP-tunnelled on any underlay) or "calico" (`bird` native routing over the mesh when
    /// `network.wg_enabled`, else its own `vxlan` overlay; kubelet `--node-ip` is pinned to its
    /// advertised address for Calico only). Both carry `pod_cidr`/`service_cidr` into the generated
    /// k0s config.
    #[serde(default = "default_cni")]
    pub cni: String,
    /// Storage provisioner SPUR ships so PVC workloads work out of the box (k0s bundles none).
    /// "local-path" (default — RWO node-local, set as the default StorageClass) or "none" (bring your
    /// own). Applied via k0s's manifest deployer on the control-plane node.
    #[serde(default = "default_storage_provisioner")]
    pub storage_provisioner: String,
    /// On-node directory the local-path provisioner stores PersistentVolumes in. Point this at a
    /// large scratch disk if PVCs will hold much data — the default lives under `/var/lib` (root fs).
    #[serde(default = "default_local_path_dir")]
    pub local_path_dir: String,
    /// Seconds a k8s (k0s) node may stay non-`active` during provisioning before the reconcile
    /// loop marks the cluster `degraded` (surfacing which nodes failed). Covers the ~262 MB k0s
    /// download plus multi-node join.
    #[serde(default = "default_k8s_provisioning_timeout_secs")]
    pub k8s_provisioning_timeout_secs: u64,
    /// Stop a spurd-installed k0s worker left running on a node outside a scoped cluster that has
    /// no role. Off leaves drift report-only.
    #[serde(default = "default_true_fn")]
    pub k8s_drift_correction: bool,
    /// Allow `spur k8s kubeconfig --admin` to serve the k0s CLUSTER-ADMIN kubeconfig over RPC.
    ///
    /// Default false. The admin check it sits behind compares a client-supplied caller string, so
    /// while user authentication is unenforced this RPC would hand a cluster-admin credential to any
    /// peer that can reach the controller. With this off, obtain the admin kubeconfig on the
    /// control-plane node itself (`k0s kubeconfig admin`); per-user scoped kubeconfigs are
    /// unaffected.
    #[serde(default)]
    pub allow_admin_kubeconfig: bool,
}

fn default_cluster_distro() -> String {
    "k0s".into()
}
fn default_k0s_version() -> String {
    crate::k0s::K0S_PINNED_VERSION.into()
}
fn default_control_plane_replicas() -> u32 {
    1
}
fn default_k0s_binary() -> String {
    crate::k0s::K0S_DEFAULT_BINARY.into()
}
fn default_cni() -> String {
    "kuberouter".into()
}
fn default_pod_cidr() -> String {
    "10.42.0.0/16".into()
}
fn default_service_cidr() -> String {
    "10.43.0.0/16".into()
}
fn default_cni_mtu() -> u16 {
    1450
}
fn default_storage_provisioner() -> String {
    "local-path".into()
}
fn default_local_path_dir() -> String {
    crate::k0s::DEFAULT_LOCAL_PATH_DIR.into()
}
fn default_k8s_provisioning_timeout_secs() -> u64 {
    600
}

/// Slack the controller adds to `k8s_provisioning_timeout_secs` for the agent's start-gate hold, so
/// the agent does not give up on a cluster job before the controller's own provisioning timeout.
pub const START_GATE_SLACK_SECS: u64 = 120;

/// The agent caps a start-gate hold at this (`spurd`'s `MAX_START_GATE_TIMEOUT`). The controller's
/// effective `k8s_provisioning_timeout_secs + START_GATE_SLACK_SECS` must stay at or below it, or
/// the cap would fire before the controller's timeout.
pub const MAX_START_GATE_TIMEOUT_SECS: u64 = 6 * 3600;

/// The largest provisioning timeout the controller will honour: any larger configured value would,
/// with the start-gate slack, let the agent's cap fire before the controller's own timeout.
pub const MAX_K8S_PROVISIONING_TIMEOUT_SECS: u64 =
    MAX_START_GATE_TIMEOUT_SECS - START_GATE_SLACK_SECS;

/// The provisioning timeout the controller actually uses: the configured value clamped so that it
/// plus the start-gate slack never exceeds the agent's cap, keeping the controller's own timeout
/// the one that fires first. A value at the bound is kept as-is.
pub fn effective_k8s_provisioning_timeout_secs(configured: u64) -> u64 {
    configured.min(MAX_K8S_PROVISIONING_TIMEOUT_SECS)
}

impl Default for ClusterConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            distro: default_cluster_distro(),
            pod_cidr: default_pod_cidr(),
            service_cidr: default_service_cidr(),
            cni_mtu: default_cni_mtu(),
            control_plane_node: None,
            control_plane_replicas: default_control_plane_replicas(),
            k0s_version: default_k0s_version(),
            k0s_binary: default_k0s_binary(),
            cni: default_cni(),
            storage_provisioner: default_storage_provisioner(),
            local_path_dir: default_local_path_dir(),
            k8s_provisioning_timeout_secs: default_k8s_provisioning_timeout_secs(),
            k8s_drift_correction: true,
            allow_admin_kubeconfig: false,
        }
    }
}

/// Basic dependency-free CIDR sanity check (`<ip>/<prefix>`), used by config validation.
fn is_valid_cidr(s: &str) -> bool {
    // IPv4 only: the native k0s provisioning paths (cluster_k8s IPAM, pod-CIDR carving, AddressPool)
    // are all `Ipv4Addr`, so an IPv6 CIDR would validate here and then fail later at runtime.
    match s.split_once('/') {
        Some((ip, prefix)) => {
            ip.parse::<std::net::Ipv4Addr>().is_ok()
                && prefix.parse::<u8>().map(|p| p <= 32).unwrap_or(false)
        }
        None => false,
    }
}

/// Prefix length of a CIDR string. Returns 255 (an impossible prefix, so any `<=` bound rejects it)
/// when unparseable — callers gate with `is_valid_cidr` first, so this only extracts the number.
fn cidr_prefix(s: &str) -> u8 {
    s.split_once('/')
        .and_then(|(_, p)| p.parse().ok())
        .unwrap_or(255)
}

/// True if two IPv4 CIDRs overlap (share any address). Non-IPv4 / malformed inputs return false
/// (they are rejected separately by `is_valid_cidr`).
fn cidrs_overlap(a: &str, b: &str) -> bool {
    fn parse_v4(s: &str) -> Option<(u32, u8)> {
        let (ip, prefix) = s.split_once('/')?;
        let ip: std::net::Ipv4Addr = ip.parse().ok()?;
        let prefix: u8 = prefix.parse().ok()?;
        if prefix > 32 {
            return None;
        }
        Some((u32::from(ip), prefix))
    }
    let (Some((a_ip, a_pfx)), Some((b_ip, b_pfx))) = (parse_v4(a), parse_v4(b)) else {
        return false;
    };
    let shorter = a_pfx.min(b_pfx);
    let mask = if shorter == 0 {
        0
    } else {
        u32::MAX << (32 - shorter)
    };
    (a_ip & mask) == (b_ip & mask)
}

/// Power management configuration for suspending/resuming idle nodes.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PowerConfig {
    /// Seconds a node must be idle before it is suspended.
    pub suspend_timeout_secs: Option<u64>,
    /// Command to suspend a node (e.g., "systemctl suspend"). {node} is replaced with the node name.
    pub suspend_command: Option<String>,
    /// Command to resume a node (e.g., "ipmitool chassis power on"). {node} is replaced with the node name.
    pub resume_command: Option<String>,
}

/// Notification configuration for job event webhooks and email.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct NotificationConfig {
    /// Webhook URL to POST job event notifications to.
    pub webhook_url: Option<String>,
    /// SMTP command for sending mail, e.g., "/usr/sbin/sendmail -t".
    pub smtp_command: Option<String>,
    /// From address for notification emails, e.g., "spur@cluster.local".
    pub from_address: Option<String>,
}

/// Cluster-wide burst-buffer capacity, modeled like a single consumable pool
/// (analogous to a license total). Jobs reserve GB via `--bb capacity=NNN`.
///
/// ```toml
/// [burst_buffer]
/// total_gb = 1024
/// ```
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct BurstBufferConfig {
    /// Total burst-buffer capacity in gibibytes. 0 (default) disables BB: any
    /// job requesting capacity stays pending with `BurstBufferResources`.
    #[serde(default)]
    pub total_gb: u64,
}

/// Job isolation configuration for native-host and container jobs.
///
/// Each layer operates independently and degrades gracefully when the
/// kernel doesn't support it or spurd isn't running as root.
///
/// Example:
/// ```toml
/// [isolation]
/// setuid = true       # Run jobs as submitting user (requires root)
/// namespaces = true   # PID + mount namespace isolation
/// seccomp = true      # syscall whitelist (blocks ptrace, mount, bpf)
/// landlock = true     # filesystem access control (kernel 5.13+)
/// ```
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IsolationConfig {
    /// Run jobs as the submitting user's UID/GID (requires root spurd).
    #[serde(default = "default_true_fn")]
    pub setuid: bool,
    /// PID + mount namespace isolation (requires root).
    #[serde(default = "default_true_fn")]
    pub namespaces: bool,
    /// seccomp-BPF syscall filter (kernel 3.5+).
    #[serde(default = "default_true_fn")]
    pub seccomp: bool,
    /// Landlock filesystem access control (kernel 5.13+, native-host only).
    #[serde(default = "default_true_fn")]
    pub landlock: bool,
}

fn default_true_fn() -> bool {
    true
}

impl Default for IsolationConfig {
    fn default() -> Self {
        Self {
            setuid: true,
            namespaces: true,
            seccomp: true,
            landlock: true,
        }
    }
}

/// Federation configuration for multi-cluster job routing.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct FederationConfig {
    /// Peer clusters in the federation.
    pub clusters: Vec<ClusterPeer>,
}

/// A peer cluster in a federation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClusterPeer {
    /// Name of the peer cluster.
    pub name: String,
    /// gRPC address of the peer controller (e.g., "http://peer-ctrl:6817").
    pub address: String,
}

/// Device discovery and CDI configuration.
///
/// `auto_detect` finds AMD GPUs (KFD) and AMD Pollara AI NICs (PCI sysfs); other
/// devices need on-disk CDI specs or GRES `file` entries.
///
/// ```toml
/// [devices]
/// auto_detect = true
/// cdi_spec_dirs = ["/opt/vendor/cdi"]
///
/// [[devices.gres]]
/// name = "gpu"
/// file = "/dev/dri/renderD[128-129]"
/// flags = ["amd_gpu_env"]
///
/// [[devices.gres]]
/// name = "bandwidth"
/// type = "lustre"
/// count = 4096
/// flags = ["count_only"]
/// ```
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DevicesConfig {
    /// Discover AMD GPUs and AI NICs for every kind with no on-disk CDI spec.
    #[serde(default = "default_true_fn")]
    pub auto_detect: bool,

    /// Additional directories to scan for CDI spec files, beyond the
    /// defaults (`/etc/cdi`, `/var/run/cdi`).
    #[serde(default)]
    pub cdi_spec_dirs: Vec<String>,

    /// File-based or countable GRES pools alongside CDI-discovered devices.
    #[serde(default)]
    pub gres: Vec<DevicesGresEntry>,
}

impl Default for DevicesConfig {
    fn default() -> Self {
        Self {
            auto_detect: true,
            cdi_spec_dirs: Vec::new(),
            gres: Vec::new(),
        }
    }
}

/// A `[[devices.gres]]` entry (Slurm-compatible syntax).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DevicesGresEntry {
    pub name: String,
    #[serde(default)]
    pub r#type: Option<String>,
    #[serde(default)]
    pub file: Option<String>,
    #[serde(default)]
    pub multiple_files: Option<String>,
    #[serde(default)]
    pub count: Option<u64>,
    #[serde(default)]
    pub cores: Option<String>,
    #[serde(default)]
    pub links: Option<String>,
    #[serde(default)]
    pub flags: Vec<String>,
}

/// Node admission control configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdmissionConfig {
    #[serde(default)]
    pub mode: AdmissionMode,
    /// The nodes allowed in the cluster; once saved, only `scontrol reconfigure` changes or clears it.
    #[serde(default)]
    pub node_names: Option<Vec<String>>,
}

/// Expanded `admission.node_names`; once saved through Raft it outlives controller restarts.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct NodeInventory {
    #[serde(default)]
    pub names: Option<BTreeSet<String>>,
}

impl NodeInventory {
    pub fn excludes(&self, name: &str) -> bool {
        self.names
            .as_ref()
            .is_some_and(|names| !names.contains(name))
    }
}

impl AdmissionConfig {
    pub fn node_inventory(&self) -> Result<NodeInventory, ConfigError> {
        let Some(patterns) = &self.node_names else {
            return Ok(NodeInventory::default());
        };
        let invalid = |value: String| ConfigError::InvalidValue {
            field: "admission.node_names".into(),
            value,
        };
        let mut names = BTreeSet::new();
        let mut expanded_total = 0usize;
        for pattern in patterns {
            let expanded = crate::hostlist::expand_bounded(pattern, 100_000, 255)
                .map_err(|error| invalid(error.to_string()))?;
            // Repeated wide patterns stay under the distinct-name cap but would still cost time.
            expanded_total += expanded.len();
            if expanded_total > 1_000_000 {
                return Err(invalid("more than 1000000 expanded node names".into()));
            }
            if expanded.is_empty() {
                return Err(invalid(
                    "empty entries are not node names; use [] to allow no nodes".into(),
                ));
            }
            for name in expanded {
                if !name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
                {
                    return Err(invalid(format!("invalid node name: {name}")));
                }
                names.insert(name);
                if names.len() > 100_000 {
                    return Err(invalid("more than 100000 node names".into()));
                }
            }
        }
        Ok(NodeInventory { names: Some(names) })
    }
}

impl Default for AdmissionConfig {
    fn default() -> Self {
        Self {
            mode: AdmissionMode::Open,
            node_names: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum AdmissionMode {
    #[default]
    Open,
    Token,
}

/// PMIx plugin settings for `--mpi=pmix` jobs (batch launch and srun steps).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MpiConfig {
    #[serde(default = "default_mpi_plugin_dir")]
    pub plugin_dir: String,
    #[serde(default)]
    pub pmix_plugin: String,
    #[serde(default = "default_pmix_tmpdir")]
    pub pmix_tmpdir: String,
    #[serde(default = "default_pmix_min_version")]
    pub pmix_min_version: String,
    #[serde(default = "default_modex_connect_timeout_secs")]
    pub modex_connect_timeout_secs: u32,
    #[serde(default = "default_modex_fence_timeout_secs")]
    pub modex_fence_timeout_secs: u32,
    #[serde(default = "default_modex_verify_timeout_secs")]
    pub modex_verify_timeout_secs: u32,
}

fn default_mpi_plugin_dir() -> String {
    "/usr/lib/spur".into()
}

fn default_pmix_tmpdir() -> String {
    "/tmp/spur-pmix".into()
}

fn default_pmix_min_version() -> String {
    "4.1.0".into()
}

fn default_modex_connect_timeout_secs() -> u32 {
    5
}

fn default_modex_fence_timeout_secs() -> u32 {
    120
}

fn default_modex_verify_timeout_secs() -> u32 {
    30
}

impl Default for MpiConfig {
    fn default() -> Self {
        Self {
            plugin_dir: default_mpi_plugin_dir(),
            pmix_plugin: String::new(),
            pmix_tmpdir: default_pmix_tmpdir(),
            pmix_min_version: default_pmix_min_version(),
            modex_connect_timeout_secs: default_modex_connect_timeout_secs(),
            modex_fence_timeout_secs: default_modex_fence_timeout_secs(),
            modex_verify_timeout_secs: default_modex_verify_timeout_secs(),
        }
    }
}

impl MpiConfig {
    pub fn resolve_pmix_plugin_path(&self) -> std::path::PathBuf {
        if !self.pmix_plugin.is_empty() {
            return std::path::PathBuf::from(&self.pmix_plugin);
        }
        std::path::Path::new(&self.plugin_dir).join("spur_mpi_pmix.so")
    }
}

/// Resolved limits an agent applies to every job it launches, as opposed to
/// the per-job sizes that come from the allocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JobLimits {
    /// Applied before exec, while still privileged.
    pub memlock: MemlockLimit,
}

impl Default for JobLimits {
    fn default() -> Self {
        Self {
            memlock: MemlockLimit::Unlimited,
        }
    }
}

/// POSIX per-process resource limits (`RLIMIT_*`) applied to job steps at launch.
///
/// Distinct from QoS/association caps (scheduling policy) and cgroup limits
/// (derived per-job from the allocation). This is where Tier 2 propagation
/// controls (`propagate`, `propagate_except`) will live.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RlimitsConfig {
    /// RLIMIT_MEMLOCK applied to job processes.
    /// "unlimited" (default) | "inherit" | byte count as string.
    #[serde(default = "default_memlock")]
    pub memlock: String,
}

fn default_memlock() -> String {
    "unlimited".into()
}

impl Default for RlimitsConfig {
    fn default() -> Self {
        Self {
            memlock: default_memlock(),
        }
    }
}

/// Parsed value for RLIMIT_MEMLOCK configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemlockLimit {
    /// Set both soft and hard to RLIM_INFINITY.
    Unlimited,
    /// Do not call setrlimit; inherit from spurd's process.
    Inherit,
    /// Set both soft and hard to a fixed byte count.
    Bytes(u64),
}

impl RlimitsConfig {
    pub fn memlock_limit(&self) -> Result<MemlockLimit, ConfigError> {
        match self.memlock.trim().to_lowercase().as_str() {
            "unlimited" | "" => Ok(MemlockLimit::Unlimited),
            "inherit" => Ok(MemlockLimit::Inherit),
            other => match other.parse::<u64>() {
                Ok(0) => Ok(MemlockLimit::Unlimited),
                Ok(n) => Ok(MemlockLimit::Bytes(n)),
                Err(_) => Err(ConfigError::InvalidValue {
                    field: "rlimits.memlock".into(),
                    value: format!(
                        "{:?} (expected \"unlimited\", \"inherit\", or byte count)",
                        other
                    ),
                }),
            },
        }
    }
}

/// CFS period that cgroup-v2 CPU quotas are expressed against.
const CPU_PERIOD_US: u64 = 100_000;

/// cgroup-v2 enforcement for native-host jobs — a focused `cgroup.conf` without
/// the plugin selectors. Slurm defaults permissive here, Spur enforcing.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CgroupConfig {
    #[serde(default = "default_cgroup_cleanup_timeout")]
    pub cleanup_timeout_secs: u32,
    /// Master switch. When false, spurd creates no cgroup and applies no limits.
    #[serde(default = "default_true_fn")]
    pub enabled: bool,
    /// Refuse to launch when a constraint cannot be applied, rather than warning and
    /// running unconstrained. Off by default so a bad host degrades, not stalls.
    #[serde(default)]
    pub required: bool,
    /// Pin the job to its allocated cores via `cpuset.cpus` (`ConstrainCores`).
    #[serde(default = "default_true_fn")]
    pub constrain_cores: bool,
    /// Also cap CPU time with a CFS quota (`cpu.max`). Off by default: Slurm bounds
    /// whole cores with the cpuset alone, and a quota on top only risks throttling.
    #[serde(default)]
    pub cpu_quota: bool,
    /// Cap resident memory via `memory.max` + `memory.high`
    /// (`ConstrainRAMSpace`).
    #[serde(default = "default_true_fn")]
    pub constrain_ram_space: bool,
    /// Hard ceiling as a percent of the job's budget (`AllowedRAMSpace`).
    /// `memory.high` stays at 100%, so above 100 reclaims first and kills later.
    #[serde(default = "default_allowed_ram_percent")]
    pub allowed_ram_percent: u32,
    /// Bound swap via `memory.swap.max` (`ConstrainSwapSpace`). Off by default,
    /// as in Slurm: turning it on kills jobs that used to survive by swapping.
    #[serde(default)]
    pub constrain_swap: bool,
    /// Swap allowance as a percent of the memory budget (`AllowedSwapSpace`), 0 =
    /// none. Uncapped above 100, as in Slurm: swap may legitimately exceed RAM.
    #[serde(default)]
    pub allowed_swap_percent: u32,
    /// Floor for `memory.max`, in MiB (`MinRAMSpace`). Below this a job is
    /// killed during its own startup, before anything can clean up after it.
    #[serde(default = "default_min_ram_mb")]
    pub min_ram_mb: u64,
    /// Kill the whole job on OOM (`memory.oom.group`), not one process. Slurm's
    /// `OOMKillStep` defaults off; on here, since partial kills fail murkily.
    #[serde(default = "default_true_fn")]
    pub oom_kill_job: bool,
    /// Restrict the job to its allocated device nodes (`ConstrainDevices`) via a
    /// cgroup-v2 BPF device filter. Default-deny: no allocation, pseudo-devices only.
    #[serde(default = "default_true_fn")]
    pub constrain_devices: bool,
    /// On a node that allocates RDMA devices per job (AI NICs), withhold the
    /// ones a job was not allocated; otherwise `/dev/infiniband` stays open.
    #[serde(default = "default_true_fn")]
    pub constrain_rdma_devices: bool,
    /// Extra device paths every job may open, on top of its allocation and the
    /// host-infrastructure list: the escape hatch for a site device the defaults miss.
    #[serde(default)]
    pub extra_device_paths: Vec<String>,
}

pub fn default_cgroup_cleanup_timeout() -> u32 {
    60
}

fn default_min_ram_mb() -> u64 {
    30
}

fn default_allowed_ram_percent() -> u32 {
    100
}

impl Default for CgroupConfig {
    fn default() -> Self {
        Self {
            cleanup_timeout_secs: default_cgroup_cleanup_timeout(),
            enabled: true,
            required: false,
            constrain_cores: true,
            cpu_quota: false,
            constrain_ram_space: true,
            allowed_ram_percent: default_allowed_ram_percent(),
            constrain_swap: false,
            allowed_swap_percent: 0,
            min_ram_mb: default_min_ram_mb(),
            oom_kill_job: true,
            constrain_devices: true,
            constrain_rdma_devices: true,
            extra_device_paths: Vec::new(),
        }
    }
}

/// Node health-check configuration.
///
/// The controller submits each configured check as a real scheduled job that
/// requests its nodes exclusively, so it runs only when a node is idle (the
/// scheduler enforces the "probe only when idle" property — no special-case
/// code). A non-zero exit drains the node with the check's output as the
/// reason; a pass auto-resumes a node the health system had drained. Health-
/// check jobs are visible in `squeue`/RPC/audit and run inside a cgroup like any
/// other job. Empty `checks` = no health checking.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HealthConfig {
    /// The configured checks (`[[health.checks]]`).
    #[serde(default)]
    pub checks: Vec<HealthCheck>,
    /// Cap on how many nodes may be in health-check activity (a pending or
    /// running `_spur-health.*` job) at once, so a restart, failover, or first
    /// enable can't set off a fleet-wide check — and, downstream, a fleet-wide
    /// force-drain — wave. An absolute count (`"5"`) or a percentage of eligible
    /// nodes (`"10%"`, rounded up, at least 1); `"0"` or `"0%"` disables the cap.
    #[serde(default = "default_health_max_unavailable")]
    pub max_unavailable: String,
}

impl Default for HealthConfig {
    fn default() -> Self {
        Self {
            checks: Vec::new(),
            max_unavailable: default_health_max_unavailable(),
        }
    }
}

/// One health check, run as a scheduled job on every eligible node on an
/// interval. `nodes = 2` (with topology) expresses a pairwise fabric check.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HealthCheck {
    /// Fully-qualified path to the check program; run as the job's command.
    pub program: String,
    /// Nodes the check job requests exclusively (1 = per-node).
    #[serde(default = "default_health_nodes")]
    pub nodes: u32,
    /// Re-run the check on each eligible node roughly this often.
    #[serde(default = "default_health_interval")]
    pub interval_secs: u64,
    /// Kill the check job and treat it as failed after this long.
    #[serde(default = "default_health_timeout")]
    pub timeout_secs: u64,
    /// If the check job cannot start within this long because the node stays
    /// busy, soft-drain the node so it empties and the check can run. `0` waits
    /// indefinitely for the node to go idle (never forces a drain).
    #[serde(default = "default_health_max_wait")]
    pub max_wait_secs: u64,
    /// Unix user name the check runs as (for display and accounting). Defaults
    /// to an unprivileged user. A privileged probe needs `user`/`uid`/`gid` set
    /// to root (`0`) *and* `allow_root_jobs` enabled on the agents.
    #[serde(default = "default_health_user")]
    pub user: String,
    /// Unix uid the check runs as. Defaults to `nobody` (65534). The agent must
    /// be able to run jobs as this uid (a non-root spurd can only run as its own
    /// uid, so set this to that uid on such a node).
    #[serde(default = "default_health_uid")]
    pub uid: u32,
    /// Unix gid the check runs as. Defaults to `nogroup` (65534).
    #[serde(default = "default_health_gid")]
    pub gid: u32,
}

fn default_health_nodes() -> u32 {
    1
}

fn default_health_user() -> String {
    "nobody".to_string()
}

fn default_health_uid() -> u32 {
    65534
}

fn default_health_gid() -> u32 {
    65534
}

fn default_health_interval() -> u64 {
    300
}

fn default_health_timeout() -> u64 {
    60
}

fn default_health_max_wait() -> u64 {
    600
}

fn default_health_max_unavailable() -> String {
    "10%".to_string()
}

/// Parse a `max_unavailable` value ("5" or "10%") against the eligible-node
/// count into an absolute cap, or `None` if it is malformed. `0`/`0%` = no cap
/// (returns `Some(0)`). A positive percentage rounds up and is at least 1, so a
/// check can always make progress on a small fleet.
fn parse_health_cap(value: &str, eligible_nodes: usize) -> Option<usize> {
    let value = value.trim();
    if let Some(pct) = value.strip_suffix('%') {
        let pct: usize = pct.trim().parse().ok()?;
        if pct == 0 {
            return Some(0);
        }
        Some((eligible_nodes * pct).div_ceil(100).max(1))
    } else {
        value.parse().ok()
    }
}

impl HealthConfig {
    /// Whether any health checking is configured.
    pub fn is_enabled(&self) -> bool {
        !self.checks.is_empty()
    }

    /// Resolve `max_unavailable` to an absolute node cap given the eligible-node
    /// count. `0` = unlimited. Falls back to unlimited on a malformed value,
    /// which `validate()` rejects at config load, so this is never reached.
    pub fn concurrency_cap(&self, eligible_nodes: usize) -> usize {
        parse_health_cap(&self.max_unavailable, eligible_nodes).unwrap_or(0)
    }
}

/// spurd's own channel/RPC tuning for its connection to the controller (the inverse
/// direction of `[controller] agent_*`, which bounds the controller's connections to agents).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpurdConfig {
    /// Budget for establishing a spurd-to-controller connection (default 2; shorter than the
    /// controller-side default of 5 since it only needs to bound the dial, not app-layer silence).
    #[serde(default = "default_controller_connect_timeout_secs")]
    pub controller_connect_timeout_secs: u64,

    /// HTTP/2 ping interval on an open controller connection (default 10, 0 disables keepalive).
    /// Detection of a silent peer takes roughly this plus `controller_keepalive_timeout_secs`.
    #[serde(default = "default_controller_keepalive_interval_secs")]
    pub controller_keepalive_interval_secs: u64,

    /// How long to wait for a ping response before dropping the connection (default 5).
    #[serde(default = "default_controller_keepalive_timeout_secs")]
    pub controller_keepalive_timeout_secs: u64,

    /// Ceiling on a single register/heartbeat/deregister/recovery RPC to the controller
    /// (default 10). These are fast, bounded calls, so a hung one means wedged, not slow.
    #[serde(default = "default_controller_rpc_timeout_secs")]
    pub controller_rpc_timeout_secs: u64,

    /// How long a controller endpoint that just failed to dial or answer is deprioritized
    /// (default 60), so it can't "recapture" every reconnect attempt before the next is due.
    #[serde(default = "default_controller_failover_cooldown_secs")]
    pub controller_failover_cooldown_secs: u64,

    /// Ceiling on one native-auth credential mint over the local Unix socket (default 5), only
    /// consulted under `[auth] plugin = "spur"`. See [`MAX_NATIVE_MINT_TIMEOUT_SECS`].
    #[serde(default = "default_native_mint_timeout_secs")]
    pub native_mint_timeout_secs: u64,
}

pub const DEFAULT_CONTROLLER_CONNECT_TIMEOUT_SECS: u64 = 2;
pub const DEFAULT_CONTROLLER_KEEPALIVE_INTERVAL_SECS: u64 = 10;
pub const DEFAULT_CONTROLLER_KEEPALIVE_TIMEOUT_SECS: u64 = 5;
pub const DEFAULT_CONTROLLER_RPC_TIMEOUT_SECS: u64 = 10;
pub const DEFAULT_CONTROLLER_FAILOVER_COOLDOWN_SECS: u64 = 60;
pub const DEFAULT_NATIVE_MINT_TIMEOUT_SECS: u64 = 5;

/// Bounds spur-cli's `Ping` used only to check a capability before refusing a request — not
/// worth the user's full patience if the controller is wedged.
pub const CAPABILITY_PING_TIMEOUT_SECS: u64 = 5;

/// Bounds a follower controller's internal `Ping` to the leader for a capability lookup only.
pub const LEADER_CAPABILITY_PROBE_TIMEOUT_SECS: u64 = 2;

// The follower must answer (even with an empty list) before the CLI's own ping above gives up.
const _: () = assert!(LEADER_CAPABILITY_PROBE_TIMEOUT_SECS < CAPABILITY_PING_TIMEOUT_SECS);

/// A fast local Unix-socket round trip, not a network RPC — tighter than
/// `MAX_LAUNCH_BACKOFF_SECS` on purpose so a misconfigured value can't reopen the
/// worker-thread-starvation hang this timeout exists to close.
pub const MAX_NATIVE_MINT_TIMEOUT_SECS: u64 = 60;

fn default_controller_connect_timeout_secs() -> u64 {
    DEFAULT_CONTROLLER_CONNECT_TIMEOUT_SECS
}

fn default_controller_keepalive_interval_secs() -> u64 {
    DEFAULT_CONTROLLER_KEEPALIVE_INTERVAL_SECS
}

fn default_controller_keepalive_timeout_secs() -> u64 {
    DEFAULT_CONTROLLER_KEEPALIVE_TIMEOUT_SECS
}

fn default_controller_rpc_timeout_secs() -> u64 {
    DEFAULT_CONTROLLER_RPC_TIMEOUT_SECS
}

fn default_controller_failover_cooldown_secs() -> u64 {
    DEFAULT_CONTROLLER_FAILOVER_COOLDOWN_SECS
}

fn default_native_mint_timeout_secs() -> u64 {
    DEFAULT_NATIVE_MINT_TIMEOUT_SECS
}

impl Default for SpurdConfig {
    fn default() -> Self {
        Self {
            controller_connect_timeout_secs: default_controller_connect_timeout_secs(),
            controller_keepalive_interval_secs: default_controller_keepalive_interval_secs(),
            controller_keepalive_timeout_secs: default_controller_keepalive_timeout_secs(),
            controller_rpc_timeout_secs: default_controller_rpc_timeout_secs(),
            controller_failover_cooldown_secs: default_controller_failover_cooldown_secs(),
            native_mint_timeout_secs: default_native_mint_timeout_secs(),
        }
    }
}

impl SpurdConfig {
    pub fn controller_connect_timeout(&self) -> Duration {
        Duration::from_secs(self.controller_connect_timeout_secs)
    }

    pub fn controller_keepalive_interval(&self) -> Duration {
        Duration::from_secs(self.controller_keepalive_interval_secs)
    }

    pub fn controller_keepalive_timeout(&self) -> Duration {
        Duration::from_secs(self.controller_keepalive_timeout_secs)
    }

    pub fn controller_rpc_timeout(&self) -> Duration {
        Duration::from_secs(self.controller_rpc_timeout_secs)
    }

    pub fn controller_failover_cooldown(&self) -> Duration {
        Duration::from_secs(self.controller_failover_cooldown_secs)
    }

    pub fn native_mint_timeout(&self) -> Duration {
        Duration::from_secs(self.native_mint_timeout_secs)
    }
}

/// Resolved cgroup-v2 control-file values for one job. `None`/empty means
/// "leave the kernel default", which is not the same as a limit of zero.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CgroupLimits {
    pub cpu_quota_us: Option<u64>,
    pub cpu_period_us: u64,
    pub memory_max_bytes: Option<u64>,
    pub memory_high_bytes: Option<u64>,
    pub swap_max_bytes: Option<u64>,
    pub oom_kill_job: bool,
    pub pids_max: u64,
    pub cpuset_cpus: Vec<u32>,
}

impl CgroupConfig {
    /// `(memory.max, memory.high, memory.swap.max)` as Slurm's cgroup/v2 plugin
    /// computes them. Swap-without-RAM: the RAM ceiling becomes the RAM+swap total.
    ///
    /// A job with no budget of its own (`memory_mb == 0`) but a known node
    /// ceiling (`ceiling_mb > 0`) is capped at the ceiling instead: `memory.max`
    /// and `memory.high` both land on it, with no `AllowedRAMSpace%` scaling —
    /// matching Slurm's `task_cgroup_memory.c` for a job with no `--mem`. Swap
    /// is still sized from it like an explicit budget.
    fn memory_limits(
        &self,
        memory_mb: u64,
        ceiling_mb: u64,
    ) -> (Option<u64>, Option<u64>, Option<u64>) {
        if !(self.constrain_ram_space || self.constrain_swap) {
            return (None, None, None);
        }
        let min_ram_bytes = self.min_ram_mb.saturating_mul(1024 * 1024);

        if memory_mb == 0 {
            // No budget and no known ceiling: leave the job unbounded, as today.
            if ceiling_mb == 0 {
                return (None, None, None);
            }
            let ceiling_bytes = ceiling_mb.saturating_mul(1024 * 1024);
            let hard = ceiling_bytes.max(min_ram_bytes);
            let combined = hard.saturating_add(
                ceiling_bytes.saturating_mul(self.allowed_swap_percent as u64) / 100,
            );
            let memory_max = if self.constrain_ram_space {
                hard
            } else {
                combined
            };
            let swap_max = if self.constrain_swap {
                Some(combined.saturating_sub(memory_max))
            } else {
                None
            };
            return (Some(memory_max), Some(hard), swap_max);
        }

        let memory_bytes = memory_mb.saturating_mul(1024 * 1024);

        // The percentage only exists to build the ceilings from, so it reverts
        // to 100% when RAM itself is unconstrained.
        let ram_percent = if self.constrain_ram_space {
            self.allowed_ram_percent as u64
        } else {
            100
        };

        // Hard is AllowedRAMSpace% of the budget, soft 100%, both floored at
        // MinRAMSpace. A soft limit above the hard one is moot, so it collapses.
        let hard = (memory_bytes.saturating_mul(ram_percent) / 100).max(min_ram_bytes);
        let soft = memory_bytes.max(min_ram_bytes).min(hard);
        let combined = hard
            .saturating_add(memory_bytes.saturating_mul(self.allowed_swap_percent as u64) / 100);

        let memory_max = if self.constrain_ram_space {
            hard
        } else {
            combined
        };
        let swap_max = if self.constrain_swap {
            Some(combined.saturating_sub(memory_max))
        } else {
            None
        };
        (Some(memory_max), Some(soft), swap_max)
    }

    /// The config a cluster job's limits are derived from: cgroups on and memory always bounded,
    /// whatever the site chose for ordinary jobs, because nothing above the cluster's slice
    /// bounds it.
    pub fn for_cluster_job(&self) -> Self {
        Self {
            enabled: true,
            constrain_ram_space: true,
            ..self.clone()
        }
    }

    /// Limits for a job budgeted `cpus`/`memory_mb` on `cpu_ids`. `ceiling_mb` is
    /// the node's schedulable memory, applied only when `memory_mb` is 0 (no
    /// request of its own); 0 means no ceiling is known. `None` when disabled —
    /// the only place `enabled` is read, so it cannot be half-applied.
    pub fn limits_for(
        &self,
        cpus: u32,
        memory_mb: u64,
        ceiling_mb: u64,
        cpu_ids: &[u32],
    ) -> Option<CgroupLimits> {
        if !self.enabled {
            return None;
        }
        let cpus = cpus.max(1);
        let (memory_max_bytes, memory_high_bytes, swap_max_bytes) =
            self.memory_limits(memory_mb, ceiling_mb);
        let cpu_quota_us = if self.cpu_quota {
            Some(cpus as u64 * CPU_PERIOD_US)
        } else {
            None
        };

        Some(CgroupLimits {
            cpu_quota_us,
            cpu_period_us: CPU_PERIOD_US,
            memory_max_bytes,
            memory_high_bytes,
            swap_max_bytes,
            oom_kill_job: self.oom_kill_job,
            pids_max: (cpus as u64 * 256).max(1024),
            cpuset_cpus: if self.constrain_cores {
                cpu_ids.to_vec()
            } else {
                Vec::new()
            },
        })
    }
}

fn live_settings_error(error: serde_json::Error) -> ConfigError {
    ConfigError::InvalidValue {
        field: "saved live settings".into(),
        value: error.to_string(),
    }
}

type LiveFields = serde_json::Map<String, serde_json::Value>;

/// Names every field of a struct once, as live or local, and collects the live ones.
/// No `..` in the pattern: a new field does not compile until it is classified.
macro_rules! live_fields {
    ($value:expr, $ty:ident { live: [$($live:ident),* $(,)?], local: [$($local:ident),* $(,)?] }) => {{
        let $ty { $($live,)* $($local: _,)* } = $value;
        let mut fields = LiveFields::new();
        $( fields.insert(stringify!($live).to_string(), serde_json::to_value($live)?); )*
        Ok::<LiveFields, serde_json::Error>(fields)
    }};
}

const LIVE_SETTINGS_VERSION: u32 = 1;

/// What `scontrol reconfigure` saves through Raft: only the keys it applies live, so a
/// key that is absent leaves each controller's own value alone.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct SavedLiveSettings {
    version: u32,
    /// Top-level keys, each replaced whole.
    #[serde(default)]
    values: LiveFields,
    /// Sections, merged field by field.
    #[serde(default)]
    sections: BTreeMap<String, LiveFields>,
}

impl SavedLiveSettings {
    fn parse(settings: &str) -> Result<Self, ConfigError> {
        let saved: Self = serde_json::from_str(settings).map_err(live_settings_error)?;
        if saved.version > LIVE_SETTINGS_VERSION {
            return Err(ConfigError::InvalidValue {
                field: "saved live settings".into(),
                value: format!("version {} is newer than this controller", saved.version),
            });
        }
        Ok(saved)
    }

    /// Only the keys `live` also has: what this release treats as live.
    fn limited_to(mut self, live: &Self) -> Self {
        self.values.retain(|key, _| live.values.contains_key(key));
        self.sections
            .retain(|name, _| live.sections.contains_key(name));
        for (name, fields) in &mut self.sections {
            fields.retain(|key, _| live.sections[name].contains_key(key));
        }
        self
    }
}

/// Whether two saved live settings set the same live values. Keys this release does
/// not treat as live are ignored, so a blob from another release compares by effect.
pub fn same_live_settings(a: &str, b: &str) -> bool {
    let live = |settings: &str| {
        let blank: SlurmConfig = toml::from_str("cluster_name = ''").ok()?;
        let saved = SavedLiveSettings::parse(settings).ok()?;
        Some(saved.limited_to(&blank.live().ok()?))
    };
    matches!((live(a), live(b)), (Some(a), Some(b)) if a.values == b.values && a.sections == b.sections)
}

/// Whether a controller's own live settings agree with the saved ones on every key the
/// saved settings carry. A key they lack is this controller's own to set.
pub fn agrees_with_saved_settings(own: &str, saved: &str) -> bool {
    let agrees = || {
        let blank: SlurmConfig = toml::from_str("cluster_name = ''").ok()?;
        let saved = SavedLiveSettings::parse(saved)
            .ok()?
            .limited_to(&blank.live().ok()?);
        let own = SavedLiveSettings::parse(own).ok()?.limited_to(&saved);
        Some(own.values == saved.values && own.sections == saved.sections)
    };
    agrees().unwrap_or(false)
}

/// A controller's config with saved live settings applied.
pub struct WithSavedSettings {
    pub config: SlurmConfig,
    /// Restart-only `[[nodes]]` differences that made this controller keep its own blocks.
    pub kept_own_nodes: Vec<String>,
}

impl ControllerConfig {
    fn live_fields(&self) -> serde_json::Result<LiveFields> {
        live_fields!(
            self,
            Self {
                live: [
                    max_batch_requeue,
                    max_launch_backoff_secs,
                    hold_on_prolog_fail,
                    terminal_job_retention_secs,
                    dispatch_reject_cooldown_secs,
                    dispatch_timeout_secs,
                    agent_connect_timeout_secs,
                    agent_keepalive_interval_secs,
                    agent_keepalive_timeout_secs,
                    script_placement,
                ],
                local: [
                    listen_addr,
                    rest_addr,
                    hosts,
                    state_dir,
                    max_job_id,
                    first_job_id,
                    peers,
                    node_id,
                    raft_listen_addr,
                    heartbeat_timeout_secs,
                    health_tick_secs,
                    max_stale_node_fraction,
                    shutdown_grace_secs,
                ]
            }
        )
    }
}

impl AccountingConfig {
    fn live_fields(&self) -> serde_json::Result<LiveFields> {
        live_fields!(
            self,
            Self {
                live: [default_qos, require_qos, require_association],
                local: [
                    database_url,
                    fairshare_refresh_secs,
                    grp_wall_window_days,
                    txn_retention_days,
                ]
            }
        )
    }
}

impl SchedulerConfig {
    fn live_fields(&self) -> serde_json::Result<LiveFields> {
        live_fields!(
            self,
            Self {
                live: [
                    interval_secs,
                    max_jobs_per_cycle,
                    default_time_limit_minutes,
                    enforce_part_limits,
                    complete_wait_secs,
                    kill_wait_secs,
                    timeout_kill_wait_secs,
                    resv_overrun_minutes,
                    inactive_limit_secs,
                    max_user_priority,
                    preempt_type,
                    preempt_exempt_time,
                    preempt_victim_order,
                    preempt_search_per_job_effort,
                    preempt_search_per_pass_ms,
                    preempt_max_victims_per_job,
                    preempt_max_hosts_per_job,
                    idle_fill_enabled,
                    idle_fill_exempt_secs,
                    idle_fill_max_borrow_factor,
                    idle_fill_max_cluster_fraction,
                    tres_billing_weights,
                    def_cpu_per_gpu,
                    max_switch_wait_secs,
                ],
                local: [plugin, fairshare_halflife_days, usage_reset_period,]
            }
        )
    }
}

impl AuthConfig {
    fn live_fields(&self) -> serde_json::Result<LiveFields> {
        live_fields!(
            self,
            Self {
                live: [
                    cluster_admins,
                    admin_groups,
                    operator_groups,
                    allow_uid_zero_administrator,
                    private_data,
                ],
                local: [plugin, mode, jwt_key, jwt_key_file, allow_root_jobs]
            }
        )
    }
}

impl NetworkConfig {
    fn live_fields(&self) -> serde_json::Result<LiveFields> {
        live_fields!(
            self,
            Self {
                live: [reject_loopback_comm_addr],
                local: [wg_enabled, wg_cidr, wg_interface, wg_port, agent_port]
            }
        )
    }
}

impl ClusterConfig {
    fn live_fields(&self) -> serde_json::Result<LiveFields> {
        live_fields!(
            self,
            Self {
                live: [k8s_drift_correction, allow_admin_kubeconfig],
                local: [
                    enabled,
                    distro,
                    pod_cidr,
                    service_cidr,
                    cni_mtu,
                    control_plane_node,
                    control_plane_replicas,
                    k0s_version,
                    k0s_binary,
                    cni,
                    storage_provisioner,
                    local_path_dir,
                    k8s_provisioning_timeout_secs,
                ]
            }
        )
    }
}

impl PowerConfig {
    fn live_fields(&self) -> serde_json::Result<LiveFields> {
        live_fields!(
            self,
            Self {
                live: [suspend_command, resume_command],
                local: [suspend_timeout_secs]
            }
        )
    }
}

impl MetricsConfig {
    fn live_fields(&self) -> serde_json::Result<LiveFields> {
        live_fields!(
            self,
            Self {
                live: [high_cardinality],
                local: [enabled, listen_addr, bind]
            }
        )
    }
}

impl CgroupConfig {
    // Only the timeout is read by the controller; the rest is each node's own.
    fn live_fields(&self) -> serde_json::Result<LiveFields> {
        live_fields!(
            self,
            Self {
                live: [cleanup_timeout_secs],
                local: [
                    enabled,
                    required,
                    constrain_cores,
                    cpu_quota,
                    constrain_ram_space,
                    allowed_ram_percent,
                    constrain_swap,
                    allowed_swap_percent,
                    min_ram_mb,
                    oom_kill_job,
                    constrain_devices,
                    constrain_rdma_devices,
                    extra_device_paths,
                ]
            }
        )
    }
}

impl NotificationConfig {
    fn live_fields(&self) -> serde_json::Result<LiveFields> {
        live_fields!(
            self,
            Self {
                live: [webhook_url, smtp_command, from_address],
                local: []
            }
        )
    }
}

impl FederationConfig {
    fn live_fields(&self) -> serde_json::Result<LiveFields> {
        live_fields!(
            self,
            Self {
                live: [clusters],
                local: []
            }
        )
    }
}

impl HooksConfig {
    // The node and client hooks are read from each host's own file, never the controller's.
    fn live_fields(&self) -> serde_json::Result<LiveFields> {
        live_fields!(
            self,
            Self {
                live: [
                    epilog_timeout_secs,
                    prolog_slurmctld,
                    epilog_slurmctld,
                    job_submit,
                    job_submit_lua,
                ],
                local: [
                    prolog,
                    epilog,
                    task_prolog,
                    task_epilog,
                    srun_prolog,
                    srun_epilog,
                ]
            }
        )
    }
}

impl AdmissionConfig {
    fn live_fields(&self) -> serde_json::Result<LiveFields> {
        live_fields!(
            self,
            Self {
                live: [mode, node_names],
                local: []
            }
        )
    }
}

impl MpiConfig {
    fn live_fields(&self) -> serde_json::Result<LiveFields> {
        live_fields!(
            self,
            Self {
                live: [
                    pmix_tmpdir,
                    modex_connect_timeout_secs,
                    modex_fence_timeout_secs,
                    modex_verify_timeout_secs,
                ],
                local: [plugin_dir, pmix_plugin, pmix_min_version]
            }
        )
    }
}

impl HealthConfig {
    fn live_fields(&self) -> serde_json::Result<LiveFields> {
        live_fields!(
            self,
            Self {
                live: [checks, max_unavailable],
                local: []
            }
        )
    }
}

impl BurstBufferConfig {
    fn live_fields(&self) -> serde_json::Result<LiveFields> {
        live_fields!(
            self,
            Self {
                live: [total_gb],
                local: []
            }
        )
    }
}

impl SlurmConfig {
    /// Load from a TOML file.
    pub fn load_from_file(path: &Path) -> Result<Self, ConfigError> {
        let content = std::fs::read_to_string(path)?;
        let config: Self = toml::from_str(&content)?;
        config.validate()?;
        Ok(config)
    }

    /// Load from a TOML string without opening `auth.jwt_key_file`. Only the controller's account
    /// can read that key, and any user's client has to be able to load the config.
    pub fn parse_for_client(s: &str) -> Result<Self, ConfigError> {
        let config: Self = toml::from_str(s)?;
        config.validate_with(false)?;
        Ok(config)
    }

    /// Whether the TOML string sets `[controller] hosts` itself. Loaded, one that leaves it out
    /// looks like one that says localhost.
    pub fn names_controllers(s: &str) -> bool {
        toml::from_str::<toml::Table>(s).is_ok_and(|config| {
            let controller = config.get("controller");
            controller.is_some_and(|section| section.get("hosts").is_some())
        })
    }

    /// Load from a TOML string.
    pub fn load_from_str(s: &str) -> Result<Self, ConfigError> {
        let config: Self = toml::from_str(s)?;
        config.validate()?;
        Ok(config)
    }

    /// The settings `scontrol reconfigure` applies live, as saved through Raft. Only live
    /// keys are written, so the database URL and auth keys are never part of it.
    pub fn live_settings(&self) -> Result<String, ConfigError> {
        serde_json::to_string(&self.live().map_err(live_settings_error)?)
            .map_err(live_settings_error)
    }

    /// This config with saved live settings laid over it. A key the saved settings lack,
    /// or that this release does not treat as live, keeps the value loaded here.
    pub fn with_saved_live_settings(
        &self,
        settings: &str,
    ) -> Result<WithSavedSettings, ConfigError> {
        let own = self.live().map_err(live_settings_error)?;
        let saved = SavedLiveSettings::parse(settings)?.limited_to(&own);
        let serde_json::Value::Object(mut merged) =
            serde_json::to_value(self).map_err(live_settings_error)?
        else {
            return Err(ConfigError::InvalidValue {
                field: "saved live settings".into(),
                value: "this config does not serialize to a table".into(),
            });
        };
        merged.extend(saved.values);
        for (name, fields) in saved.sections {
            if let Some(serde_json::Value::Object(section)) = merged.get_mut(&name) {
                section.extend(fields);
            }
        }
        let mut config: Self =
            serde_json::from_value(merged.into()).map_err(live_settings_error)?;
        // A restart-only node change needs every controller restarted, so until
        // then each one keeps the blocks it started with.
        let kept_own_nodes =
            crate::core_layout::restart_only_node_changes(&self.nodes, &config.nodes);
        if !kept_own_nodes.is_empty() {
            config.nodes = self.nodes.clone();
        }
        // The key file is this controller's own and was checked when it started.
        config.validate_with(false)?;
        Ok(WithSavedSettings {
            config,
            kept_own_nodes,
        })
    }

    // No `..` in the pattern: a new section does not compile until it is classified.
    fn live(&self) -> serde_json::Result<SavedLiveSettings> {
        // The cluster name is bound into the signing keys at startup, so it stays local.
        let Self {
            cluster_name: _,
            controller,
            accounting,
            scheduler,
            auth,
            partitions,
            nodes,
            network,
            logging: _,
            kubernetes: _,
            cluster,
            notifications,
            power,
            federation,
            topology,
            isolation: _,
            licenses,
            burst_buffer,
            update: _,
            metrics,
            rest_api: _,
            hooks,
            devices: _,
            admission,
            rlimits: _,
            cgroup,
            mpi,
            health,
            spurd: _,
            salloc: _,
        } = self;
        let mut values = LiveFields::new();
        values.insert("licenses".into(), serde_json::to_value(licenses)?);
        values.insert("partitions".into(), serde_json::to_value(partitions)?);
        values.insert("nodes".into(), serde_json::to_value(nodes)?);
        values.insert("topology".into(), serde_json::to_value(topology)?);
        let sections = [
            ("controller", controller.live_fields()?),
            ("accounting", accounting.live_fields()?),
            ("scheduler", scheduler.live_fields()?),
            ("auth", auth.live_fields()?),
            ("network", network.live_fields()?),
            ("cluster", cluster.live_fields()?),
            ("notifications", notifications.live_fields()?),
            ("power", power.live_fields()?),
            ("federation", federation.live_fields()?),
            ("burst_buffer", burst_buffer.live_fields()?),
            ("metrics", metrics.live_fields()?),
            ("hooks", hooks.live_fields()?),
            ("admission", admission.live_fields()?),
            ("cgroup", cgroup.live_fields()?),
            ("mpi", mpi.live_fields()?),
            ("health", health.live_fields()?),
        ];
        Ok(SavedLiveSettings {
            version: LIVE_SETTINGS_VERSION,
            values,
            sections: sections
                .into_iter()
                .map(|(name, fields)| (name.to_string(), fields))
                .collect(),
        })
    }

    /// Seconds a node can need after SIGTERM before it reports completion: the
    /// longer kill wait, [`SIBLING_KILL_MARGIN_SECS`] (the job's owner waits that
    /// much past the kill wait for its other steps), the cgroup cleanup, then
    /// the bounded node epilog. `scheduler.complete_wait_secs` should exceed this.
    pub fn complete_wait_floor_secs(&self) -> u32 {
        // Counted even when cgroups are disabled or no epilog is set here:
        // nodes read their own config, so the controller's says nothing about theirs.
        let epilog_ceiling = crate::hooks::bounded_hook_ceiling(self.hooks.epilog_timeout());
        self.scheduler
            .longest_effective_kill_wait_secs()
            .saturating_add(SIBLING_KILL_MARGIN_SECS)
            .saturating_add(self.cgroup.cleanup_timeout_secs)
            .saturating_add(u32::try_from(epilog_ceiling.as_secs()).unwrap_or(u32::MAX))
    }

    /// Whether `scheduler.complete_wait_secs` would drain healthy nodes that
    /// are still being killed or cleaned up. Not a validation error so
    /// existing configs keep loading.
    pub fn complete_wait_too_short(&self) -> bool {
        self.scheduler.complete_wait_secs <= self.complete_wait_floor_secs()
    }

    /// Names partitions may select: the loaded file's topologies, or the
    /// single `default` the legacy section (or its absence) builds.
    pub fn topology_names(&self) -> Vec<String> {
        self.topology
            .as_ref()
            .and_then(|topology| topology.loaded_file.as_ref())
            .map(|file| file.topologies.iter().map(|t| t.name.clone()).collect())
            .unwrap_or_else(|| vec![crate::topology::DEFAULT_TOPOLOGY.to_string()])
    }

    /// The topology from `[topology] file` that placement uses in
    /// `partition`, or `None` without a file.
    pub fn file_topology_for(
        &self,
        partition: &crate::partition::Partition,
    ) -> Option<&crate::topology::NamedTopology> {
        let file = self.topology.as_ref()?.loaded_file.as_ref()?;
        match &partition.topology {
            Some(name) => file.topologies.iter().find(|t| &t.name == name),
            None => file
                .topologies
                .iter()
                .find(|t| t.cluster_default)
                .or_else(|| file.topologies.first()),
        }
    }

    /// Every partition's topology names one this configuration defines. Run
    /// after the topology file is loaded.
    pub fn check_partition_topologies(&self) -> Result<(), ConfigError> {
        let names = self.topology_names();
        for partition in &self.partitions {
            let Some(Some(topology)) = partition.topology_update() else {
                continue;
            };
            if !names.contains(&topology) {
                return Err(ConfigError::InvalidValue {
                    field: format!("partitions.{}.topology", partition.name),
                    value: format!("unknown topology {topology:?}"),
                });
            }
        }
        Ok(())
    }

    /// `(partition, topology)` for each of `partitions` that names a topology
    /// this configuration does not define.
    pub fn unknown_partition_topologies<'p>(
        &self,
        partitions: &'p [crate::partition::Partition],
    ) -> Vec<(&'p str, &'p str)> {
        let names = self.topology_names();
        partitions
            .iter()
            .filter_map(|p| Some((p.name.as_str(), p.topology.as_deref()?)))
            .filter(|(_, topology)| !names.iter().any(|name| name == topology))
            .collect()
    }

    /// Controller-only topology checks. Not part of `validate()`: agents load
    /// the same `spur.conf` and never use the switch hierarchy. Only tree mode
    /// reads `switches`, so a leftover list under another plugin stays harmless.
    pub fn check_topology(&self) -> Result<(), ConfigError> {
        let Some(topology) = &self.topology else {
            return Ok(());
        };
        topology.check_file_settings()?;
        if topology.plugin == "tree" {
            topology.check_switch_hierarchy()?;
        }
        Ok(())
    }

    fn validate(&self) -> Result<(), ConfigError> {
        self.validate_with(true)
    }

    /// `key_file` false skips reading `auth.jwt_key_file`, for a caller that must not do I/O.
    fn validate_with(&self, key_file: bool) -> Result<(), ConfigError> {
        if let Some(external) = self
            .topology
            .as_ref()
            .and_then(|topology| topology.external.as_ref())
        {
            if external
                .block_file
                .as_ref()
                .is_some_and(|path| !path.is_absolute())
            {
                return Err(ConfigError::InvalidValue {
                    field: "topology.external.block_file".into(),
                    value: "requires an absolute file path".into(),
                });
            }
        }

        if self.cluster_name.is_empty() {
            return Err(ConfigError::MissingField("cluster_name".into()));
        }
        if self.controller.max_batch_requeue == 0 {
            return Err(ConfigError::InvalidValue {
                field: "controller.max_batch_requeue".into(),
                value: "0 (must be at least 1)".into(),
            });
        }
        // Job id 0 marks a node-only drain report, so a real job must never get it.
        if self.controller.first_job_id == 0 {
            return Err(ConfigError::InvalidValue {
                field: "controller.first_job_id".into(),
                value: "0 (must be at least 1)".into(),
            });
        }
        // A zero period panics `tokio::time::interval` at controller startup.
        if self.controller.health_tick_secs == 0 {
            return Err(ConfigError::InvalidValue {
                field: "controller.health_tick_secs".into(),
                value: "0 (must be at least 1)".into(),
            });
        }
        // Zero makes every heartbeat instantly stale, so every node would be
        // flagged not responding and take no new work.
        if self.controller.heartbeat_timeout_secs == Some(0) {
            return Err(ConfigError::InvalidValue {
                field: "controller.heartbeat_timeout_secs".into(),
                value: "0 (must be at least 1)".into(),
            });
        }
        // Phrased as a positive range test so NaN, which fails every
        // comparison, is rejected along with values outside (0, 1].
        let fraction = self.controller.max_stale_node_fraction;
        let fraction_in_range = fraction > 0.0 && fraction <= 1.0;
        if !fraction_in_range {
            return Err(ConfigError::InvalidValue {
                field: "controller.max_stale_node_fraction".into(),
                value: format!("{fraction} (must be greater than 0 and at most 1)"),
            });
        }
        // Zero would clamp every launch-failure hold to zero, restoring the tight
        // re-dispatch loop the backoff exists to prevent. The upper bound keeps
        // the hold instant representable.
        if self.controller.max_launch_backoff_secs == 0
            || self.controller.max_launch_backoff_secs > MAX_LAUNCH_BACKOFF_SECS
        {
            return Err(ConfigError::InvalidValue {
                field: "controller.max_launch_backoff_secs".into(),
                value: format!(
                    "{} (must be between 1 and {})",
                    self.controller.max_launch_backoff_secs, MAX_LAUNCH_BACKOFF_SECS
                ),
            });
        }
        // Guardrail: retention beyond the cap defeats the memory bound.
        if self.controller.terminal_job_retention_secs > MAX_TERMINAL_JOB_RETENTION_SECS {
            return Err(ConfigError::InvalidValue {
                field: "controller.terminal_job_retention_secs".into(),
                value: format!(
                    "{} (must be at most {})",
                    self.controller.terminal_job_retention_secs, MAX_TERMINAL_JOB_RETENTION_SECS
                ),
            });
        }
        // Capped at the same 1-day ceiling as max_launch_backoff_secs — a longer
        // dispatch cooldown has no legitimate operational use.
        if self.controller.dispatch_reject_cooldown_secs > MAX_LAUNCH_BACKOFF_SECS {
            return Err(ConfigError::InvalidValue {
                field: "controller.dispatch_reject_cooldown_secs".into(),
                value: format!(
                    "{} (must be at most {})",
                    self.controller.dispatch_reject_cooldown_secs, MAX_LAUNCH_BACKOFF_SECS
                ),
            });
        }
        // Zero would kill the epilog the instant it starts, draining every node
        // after every job. Past a day the node is stuck, not waiting out a
        // slow epilog.
        if !(1..=MAX_EPILOG_TIMEOUT_SECS).contains(&self.hooks.epilog_timeout_secs) {
            return Err(ConfigError::InvalidValue {
                field: "hooks.epilog_timeout_secs".into(),
                value: format!(
                    "{} (must be between 1 and {})",
                    self.hooks.epilog_timeout_secs, MAX_EPILOG_TIMEOUT_SECS
                ),
            });
        }
        for pc in &self.partitions {
            crate::partition::parse_preempt_mode(&pc.preempt_mode).map_err(|value| {
                ConfigError::InvalidValue {
                    field: format!("partitions.{}.preempt_mode", pc.name),
                    value,
                }
            })?;
            pc.validate_cpu_cap_alias()?;
            pc.validate_nonzero_limit_knobs()?;
        }
        if self.scheduler.def_cpu_per_gpu == Some(0) {
            return Err(ConfigError::InvalidValue {
                field: "scheduler.def_cpu_per_gpu".into(),
                value: "0 (omit the key for no default)".into(),
            });
        }
        for partition in self.build_partitions() {
            partition
                .validate_resource_limits()
                .map_err(|value| ConfigError::InvalidValue {
                    field: format!("partitions.{}", partition.name),
                    value,
                })?;
        }
        // Keepalive detection is interval + timeout, so an hour-long interval silently disables
        // the liveness this exists to provide.
        for (field, value) in [
            (
                "controller.agent_connect_timeout_secs",
                self.controller.agent_connect_timeout_secs,
            ),
            (
                "controller.agent_keepalive_interval_secs",
                self.controller.agent_keepalive_interval_secs,
            ),
            (
                "controller.agent_keepalive_timeout_secs",
                self.controller.agent_keepalive_timeout_secs,
            ),
        ] {
            if value > MAX_AGENT_CHANNEL_TIMEOUT_SECS {
                return Err(ConfigError::InvalidValue {
                    field: field.into(),
                    value: format!("{value} (must be at most {MAX_AGENT_CHANNEL_TIMEOUT_SECS})"),
                });
            }
        }
        // Zero is "already overdue" to hyper, so it would tear down every channel that goes quiet
        // — the opposite of the liveness keepalive exists to provide.
        if self.controller.agent_keepalive_interval_secs > 0
            && self.controller.agent_keepalive_timeout_secs == 0
        {
            return Err(ConfigError::InvalidValue {
                field: "controller.agent_keepalive_timeout_secs".into(),
                value: "0 (must be greater than 0 unless agent_keepalive_interval_secs is 0)"
                    .into(),
            });
        }
        // Mirrors the controller-side agent-channel checks above, for spurd's own
        // outbound connection to the controller.
        for (field, value) in [
            (
                "spurd.controller_connect_timeout_secs",
                self.spurd.controller_connect_timeout_secs,
            ),
            (
                "spurd.controller_keepalive_interval_secs",
                self.spurd.controller_keepalive_interval_secs,
            ),
            (
                "spurd.controller_keepalive_timeout_secs",
                self.spurd.controller_keepalive_timeout_secs,
            ),
        ] {
            if value > MAX_AGENT_CHANNEL_TIMEOUT_SECS {
                return Err(ConfigError::InvalidValue {
                    field: field.into(),
                    value: format!("{value} (must be at most {MAX_AGENT_CHANNEL_TIMEOUT_SECS})"),
                });
            }
        }
        if self.spurd.controller_keepalive_interval_secs > 0
            && self.spurd.controller_keepalive_timeout_secs == 0
        {
            return Err(ConfigError::InvalidValue {
                field: "spurd.controller_keepalive_timeout_secs".into(),
                value: "0 (must be greater than 0 unless controller_keepalive_interval_secs is 0)"
                    .into(),
            });
        }
        // Same reasoning as controller.dispatch_reject_cooldown_secs: a day-long cooldown or
        // RPC ceiling has no legitimate operational use. Unlike dispatch_reject_cooldown_secs,
        // zero is rejected for the RPC timeout: this ceiling is the only thing bounding the
        // stuck-controller hang this config exists to fix, so "0 disables it" would silently
        // reopen that hang rather than skip an optional cooldown.
        if self.spurd.controller_rpc_timeout_secs == 0 {
            return Err(ConfigError::InvalidValue {
                field: "spurd.controller_rpc_timeout_secs".into(),
                value: "0 (must be at least 1; a zero timeout would make every controller RPC \
                        fail instantly instead of bounding a hang)"
                    .into(),
            });
        }
        for (field, value) in [
            (
                "spurd.controller_rpc_timeout_secs",
                self.spurd.controller_rpc_timeout_secs,
            ),
            (
                "spurd.controller_failover_cooldown_secs",
                self.spurd.controller_failover_cooldown_secs,
            ),
        ] {
            if value > MAX_LAUNCH_BACKOFF_SECS {
                return Err(ConfigError::InvalidValue {
                    field: field.into(),
                    value: format!("{value} (must be at most {MAX_LAUNCH_BACKOFF_SECS})"),
                });
            }
        }
        // A fast local IPC call, not a network RPC — bounded far tighter than the
        // day-scale ceiling above, and zero would fail every mint before it dials.
        if self.spurd.native_mint_timeout_secs == 0
            || self.spurd.native_mint_timeout_secs > MAX_NATIVE_MINT_TIMEOUT_SECS
        {
            return Err(ConfigError::InvalidValue {
                field: "spurd.native_mint_timeout_secs".into(),
                value: format!(
                    "{} (must be between 1 and {MAX_NATIVE_MINT_TIMEOUT_SECS})",
                    self.spurd.native_mint_timeout_secs
                ),
            });
        }
        // A timed-out node is cooled down for this span, so it feeds the same map and needs the
        // same ceiling.
        if self.controller.dispatch_timeout_secs > MAX_LAUNCH_BACKOFF_SECS {
            return Err(ConfigError::InvalidValue {
                field: "controller.dispatch_timeout_secs".into(),
                value: format!(
                    "{} (must be at most {})",
                    self.controller.dispatch_timeout_secs, MAX_LAUNCH_BACKOFF_SECS
                ),
            });
        }
        // Same day-scale ceiling as `dispatch_timeout_secs`: a shutdown wait beyond
        // a day is not a bounded drain.
        if self.controller.shutdown_grace_secs > MAX_LAUNCH_BACKOFF_SECS {
            return Err(ConfigError::InvalidValue {
                field: "controller.shutdown_grace_secs".into(),
                value: format!(
                    "{} (must be at most {})",
                    self.controller.shutdown_grace_secs, MAX_LAUNCH_BACKOFF_SECS
                ),
            });
        }
        // Zero collapses the consumption window, so every QOS reads zero consumed
        // and every GrpWall budget silently stops applying while `sacctmgr show
        // qos` still displays the cap — the exact failure the limit exists to
        // prevent, one layer up.
        if self.accounting.grp_wall_window_days == 0
            || self.accounting.grp_wall_window_days > MAX_GRP_WALL_WINDOW_DAYS
        {
            return Err(ConfigError::InvalidValue {
                field: "accounting.grp_wall_window_days".into(),
                value: format!(
                    "{} (must be between 1 and {})",
                    self.accounting.grp_wall_window_days, MAX_GRP_WALL_WINDOW_DAYS
                ),
            });
        }
        // Zero collapses every ceiling onto `min_ram_mb` — a typo, never an intent.
        // Above 100 is legal (as in Slurm), so only zero is rejected.
        if self.cgroup.allowed_ram_percent == 0 {
            return Err(ConfigError::InvalidValue {
                field: "cgroup.allowed_ram_percent".into(),
                value: "0 (must be at least 1)".into(),
            });
        }
        for (field, value) in [
            ("scheduler.kill_wait_secs", self.scheduler.kill_wait_secs),
            (
                "scheduler.timeout_kill_wait_secs",
                self.scheduler.timeout_kill_wait_secs,
            ),
        ] {
            if value > MAX_KILL_WAIT_SECS {
                return Err(ConfigError::InvalidValue {
                    field: field.into(),
                    value: format!("{value} (must be at most {MAX_KILL_WAIT_SECS})"),
                });
            }
        }
        // A limit below the client's ping interval would reap a live client
        // between its own keepalives. Require at least two intervals of slack.
        let inactive = self.scheduler.inactive_limit_secs;
        if inactive > 0 && u64::from(inactive) < 2 * KEEPALIVE_INTERVAL_SECS {
            return Err(ConfigError::InvalidValue {
                field: "scheduler.inactive_limit_secs".into(),
                value: format!(
                    "{inactive} (0 disables reaping; otherwise must be >= {})",
                    2 * KEEPALIVE_INTERVAL_SECS
                ),
            });
        }
        // A repeated key would be silently redundant in a precedence list.
        let order = &self.scheduler.preempt_victim_order;
        if let Some(dup) = order
            .iter()
            .enumerate()
            .find_map(|(i, key)| order[..i].contains(key).then_some(key))
        {
            return Err(ConfigError::InvalidValue {
                field: "scheduler.preempt_victim_order".into(),
                value: format!("{} listed more than once", dup.name()),
            });
        }
        for (field, value) in [
            (
                "preempt_search_per_job_effort",
                self.scheduler.preempt_search_per_job_effort,
            ),
            (
                "preempt_search_per_pass_ms",
                self.scheduler.preempt_search_per_pass_ms,
            ),
            (
                "preempt_max_victims_per_job",
                u64::from(self.scheduler.preempt_max_victims_per_job),
            ),
            (
                "preempt_max_hosts_per_job",
                u64::from(self.scheduler.preempt_max_hosts_per_job),
            ),
        ] {
            if value == 0 {
                return Err(ConfigError::InvalidValue {
                    field: format!("scheduler.{field}"),
                    value: "0 (must be at least 1)".into(),
                });
            }
        }
        // `plugin` used to be parsed and never read, so an operator could set "munge" (or a typo)
        // and get no authentication with no warning — worse than the field not existing. Reject
        // anything unimplemented instead of silently ignoring it.
        match self.auth.plugin.as_str() {
            "jwt" | "none" | "spur" => {}
            "munge" => {
                return Err(ConfigError::InvalidValue {
                    field: "auth.plugin".into(),
                    value: "munge (not implemented; use \"jwt\", \"spur\", or \"none\" to disable)"
                        .into(),
                })
            }
            other => {
                return Err(ConfigError::InvalidValue {
                    field: "auth.plugin".into(),
                    value: format!("{other} (expected \"jwt\", \"spur\", or \"none\")"),
                })
            }
        }
        // Saved live settings are JSON, which has no way to write these.
        for (field, value) in [
            (
                "scheduler.idle_fill_max_borrow_factor",
                self.scheduler.idle_fill_max_borrow_factor,
            ),
            (
                "scheduler.idle_fill_max_cluster_fraction",
                self.scheduler.idle_fill_max_cluster_fraction,
            ),
        ] {
            if !value.is_finite() {
                return Err(ConfigError::InvalidValue {
                    field: field.into(),
                    value: format!("{value} (must be a finite number)"),
                });
            }
        }
        // "none" and a mode that promises enforcement are contradictory; fail rather than pick one.
        if self.auth.plugin == "none" && self.auth.mode == AuthMode::Required {
            return Err(ConfigError::InvalidValue {
                field: "auth.mode".into(),
                value: "required with auth.plugin = \"none\" (no credential can be verified)"
                    .into(),
            });
        }
        // Without a key, JWT `required` would fall back to a well-known signing constant —
        // forgeable, so strictly worse than the default. Refuse to start instead.
        // Native `plugin = "spur"` verifies HMAC JWKS, not `jwt_key`.
        if key_file
            && self.auth.resolved_jwt_key()?.unwrap_or_default().is_empty()
            && self.auth.mode == AuthMode::Required
            && self.auth.plugin != "spur"
        {
            return Err(ConfigError::InvalidValue {
                field: "auth.jwt_key".into(),
                value:
                    "unset with auth.mode = \"required\" (set a secret signing key; the hardened \
                        mode cannot verify credentials without one)"
                        .into(),
            });
        }
        if self.rest_api.enabled
            && self.auth.plugin == "spur"
            && self.auth.mode == AuthMode::Required
            && !self.rest_api.allow_non_loopback
        {
            match self.controller.rest_addr.parse::<std::net::SocketAddr>() {
                Ok(addr) if !addr.ip().is_loopback() => {
                    return Err(ConfigError::InvalidValue {
                        field: "controller.rest_addr".into(),
                        value: format!(
                            "{addr} (native auth mode \"required\" refuses REST on a non-loopback \
                             address; bind loopback or set rest_api.allow_non_loopback = true \
                             behind a trusted gateway)"
                        ),
                    });
                }
                _ => {}
            }
        }

        if self.cluster.enabled {
            if self.cluster.distro != "k0s" {
                return Err(ConfigError::InvalidValue {
                    field: "cluster.distro".into(),
                    value: format!("{} (only \"k0s\" is supported)", self.cluster.distro),
                });
            }
            if let Err(msg) =
                crate::k0s::validate_control_plane_replicas(self.cluster.control_plane_replicas)
            {
                return Err(ConfigError::InvalidValue {
                    field: "cluster.control_plane_replicas".into(),
                    value: msg,
                });
            }
            if self.cluster.k8s_provisioning_timeout_secs == 0 {
                return Err(ConfigError::InvalidValue {
                    field: "cluster.k8s_provisioning_timeout_secs".into(),
                    value: "0 (must be > 0; a cluster would degrade before any node could start)"
                        .into(),
                });
            }
            // An unrecognized value would ride into the generated k0s config's `network.provider`
            // unchecked and only fail once k0s rejects it at bootstrap.
            if !matches!(self.cluster.cni.as_str(), "kuberouter" | "calico") {
                return Err(ConfigError::InvalidValue {
                    field: "cluster.cni".into(),
                    value: format!(
                        "{} (expected \"kuberouter\" or \"calico\")",
                        self.cluster.cni
                    ),
                });
            }
            // The mesh CIDR feeds the k0s IPAM (AddressPool) exactly like pod/service, so assert it is
            // a valid IPv4 CIDR in the same pass — otherwise a malformed wg_cidr bypasses validate()
            // and fails every reconcile tick in AddressPool::new, leaving the cluster silently stuck.
            for (field, cidr) in [
                ("network.wg_cidr", &self.network.wg_cidr),
                ("cluster.pod_cidr", &self.cluster.pod_cidr),
                ("cluster.service_cidr", &self.cluster.service_cidr),
            ] {
                if !is_valid_cidr(cidr) {
                    return Err(ConfigError::InvalidValue {
                        field: field.into(),
                        value: cidr.clone(),
                    });
                }
            }
            // Pods are carved into per-node /24s (`carve_pod_cidr`), so the pod CIDR must be <= /24.
            // is_valid_cidr only bounds the prefix at /32, so this would otherwise pass here and then
            // fail every reconcile tick with only a warn! — the same silent-stuck state.
            if cidr_prefix(&self.cluster.pod_cidr) > 24 {
                return Err(ConfigError::InvalidValue {
                    field: "cluster.pod_cidr".into(),
                    value: format!(
                        "{} (prefix must be <= /24 to carve per-node /24s)",
                        self.cluster.pod_cidr
                    ),
                });
            }
            // Mesh, pod, and service ranges must be mutually non-overlapping.
            for (fa, a, fb, b) in [
                (
                    "cluster.pod_cidr",
                    &self.cluster.pod_cidr,
                    "cluster.service_cidr",
                    &self.cluster.service_cidr,
                ),
                (
                    "network.wg_cidr",
                    &self.network.wg_cidr,
                    "cluster.pod_cidr",
                    &self.cluster.pod_cidr,
                ),
                (
                    "network.wg_cidr",
                    &self.network.wg_cidr,
                    "cluster.service_cidr",
                    &self.cluster.service_cidr,
                ),
            ] {
                if cidrs_overlap(a, b) {
                    return Err(ConfigError::InvalidValue {
                        field: format!("{fa}/{fb}"),
                        value: format!("{a} overlaps {b}"),
                    });
                }
            }
            if !matches!(
                self.cluster.storage_provisioner.as_str(),
                "local-path" | "none"
            ) {
                return Err(ConfigError::InvalidValue {
                    field: "cluster.storage_provisioner".into(),
                    value: format!(
                        "{} (expected \"local-path\" or \"none\")",
                        self.cluster.storage_provisioner
                    ),
                });
            }
            // local_path_dir is interpolated verbatim into a JSON string in the generated manifest,
            // so an absolute path free of quotes/backslashes/whitespace/control chars keeps the JSON
            // valid and can't inject. Only meaningful when local-path is the chosen provisioner.
            if self.cluster.storage_provisioner == "local-path" {
                let d = &self.cluster.local_path_dir;
                if !d.starts_with('/')
                    || d.chars()
                        .any(|c| c == '"' || c == '\\' || c.is_whitespace() || c.is_control())
                {
                    return Err(ConfigError::InvalidValue {
                        field: "cluster.local_path_dir".into(),
                        value: format!(
                            "{d} (must be an absolute path with no quotes, backslashes, or whitespace)"
                        ),
                    });
                }
            }
        }

        // Reject malformed partition time strings at load rather than silently
        // treating them as UNLIMITED (a typo like "1 hour" must fail, not
        // remove the cap).
        for pc in &self.partitions {
            let max = pc
                .max_time
                .as_ref()
                .map(|t| parse_partition_time(&format!("partitions.{}.max_time", pc.name), t))
                .transpose()?
                .flatten();
            let default = pc
                .default_time
                .as_ref()
                .map(|t| parse_partition_time(&format!("partitions.{}.default_time", pc.name), t))
                .transpose()?
                .flatten();
            // A finite DefaultTime above the partition's finite MaxTime would hand
            // a -t-less job a limit its own partition rejects, so it pends forever.
            if let (Some(max), Some(default)) = (max, default) {
                if default > max {
                    return Err(ConfigError::InvalidValue {
                        field: format!("partitions.{}.default_time", pc.name),
                        value: format!("{default}m exceeds max_time {max}m"),
                    });
                }
            }
        }

        // The health-check program is a path resolved on the node, so the
        // controller can't stat it — but an absolute path is required, so a
        // relative typo is caught here rather than draining every node when the
        // check fails to launch. Multi-node checks need topology-aware pairing
        // that does not exist yet, so reject them at load rather than skip and
        // log-spam every scheduler tick.
        for (i, check) in self.health.checks.iter().enumerate() {
            if !Path::new(&check.program).is_absolute() {
                return Err(ConfigError::InvalidValue {
                    field: format!("health.checks[{i}].program"),
                    value: format!("{:?} (must be an absolute path)", check.program),
                });
            }
            if check.nodes != 1 {
                return Err(ConfigError::InvalidValue {
                    field: format!("health.checks[{i}].nodes"),
                    value: format!(
                        "{} (only single-node checks are supported for now)",
                        check.nodes
                    ),
                });
            }
        }
        if parse_health_cap(&self.health.max_unavailable, 1).is_none() {
            return Err(ConfigError::InvalidValue {
                field: "health.max_unavailable".into(),
                value: format!(
                    "{:?} (expected a count like \"5\" or a percentage like \"10%\")",
                    self.health.max_unavailable
                ),
            });
        }
        // A reservation at or above the memory cap would advertise zero schedulable
        // memory, silently making the node unschedulable. Reject at load instead.
        for nc in &self.nodes {
            if nc.memory_mb > 0 && nc.reserved_memory_mb >= nc.memory_mb {
                return Err(ConfigError::InvalidValue {
                    field: format!("nodes.{}.reserved_memory_mb", nc.names),
                    value: format!(
                        "{} (must be less than memory_mb {})",
                        nc.reserved_memory_mb, nc.memory_mb
                    ),
                });
            }
            let spec_count = nc.core_spec_count.is_some_and(|n| n > 0);
            let spec_list = nc
                .cpu_spec_list
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty());
            if spec_count && spec_list {
                return Err(ConfigError::InvalidValue {
                    field: format!("nodes.{}.cpu_spec_list", nc.names),
                    value: "set core_spec_count or cpu_spec_list, not both".into(),
                });
            }
            // Jobs join the enforced `spur` root only through managed cgroups.
            if (spec_count || spec_list) && !self.cgroup.enabled {
                return Err(ConfigError::InvalidValue {
                    field: format!("nodes.{}.core_spec_count", nc.names),
                    value: "spec cores require [cgroup] enabled = true so jobs join the \
                            enforced cgroup root"
                        .into(),
                });
            }
            // A job's own cpuset is what keeps it off other GPUs' reserved
            // cores; without it the reservation would be accounting only.
            if nc.restricted_cores_per_gpu.is_some_and(|r| r > 0)
                && !(self.cgroup.enabled && self.cgroup.constrain_cores)
            {
                return Err(ConfigError::InvalidValue {
                    field: format!("nodes.{}.restricted_cores_per_gpu", nc.names),
                    value: "requires [cgroup] enabled = true and constrain_cores = true".into(),
                });
            }
            if let Some(list) = &nc.cpu_spec_list {
                if let Err(e) = crate::cpu_topology::parse_cpu_list(list) {
                    return Err(ConfigError::InvalidValue {
                        field: format!("nodes.{}.cpu_spec_list", nc.names),
                        value: format!("{list:?} ({e})"),
                    });
                }
            }
        }
        Ok(())
    }

    /// Convert partition configs to Partition structs. Time strings are assumed
    /// valid here; [`Self::validate`] rejects malformed ones at load, so a stray
    /// `None` below only ever means UNLIMITED, never a swallowed parse error.
    pub fn build_partitions(&self) -> Vec<Partition> {
        self.partitions
            .iter()
            .map(|pc| Partition {
                name: pc.name.clone(),
                state: match pc.state.to_uppercase().as_str() {
                    "UP" => PartitionState::Up,
                    "DOWN" => PartitionState::Down,
                    "DRAIN" => PartitionState::Drain,
                    _ => PartitionState::Inactive,
                },
                is_default: pc.default,
                nodes: pc.nodes.clone(),
                selector: pc.selector.clone(),
                max_time_minutes: pc.max_time.as_ref().and_then(|t| parse_time_minutes(t)),
                default_time_minutes: pc.default_time.as_ref().and_then(|t| parse_time_minutes(t)),
                max_nodes: pc.max_nodes,
                min_nodes: pc.min_nodes,
                allow_accounts: pc.allow_accounts.clone(),
                allow_groups: pc.allow_groups.clone(),
                deny_accounts: pc.deny_accounts.clone(),
                deny_qos: pc.deny_qos.clone(),
                allow_qos: pc.allow_qos.clone(),
                qos: pc.qos.clone().filter(|q| !q.is_empty()),
                priority_tier: pc.priority_tier,
                preempt_mode: crate::partition::parse_preempt_mode(&pc.preempt_mode)
                    .unwrap_or(None),
                preempt_exempt_time: pc.preempt_exempt_time,
                grace_time: pc.grace_time,
                max_tres_per_node: pc.effective_max_tres_per_node(),
                max_mem_per_node: pc.max_mem_per_node,
                max_mem_per_cpu: pc.max_mem_per_cpu,
                def_mem_per_node: pc.def_mem_per_node,
                def_mem_per_cpu: pc.def_mem_per_cpu,
                def_mem_per_gpu: pc.def_mem_per_gpu,
                def_cpu_per_gpu: pc.def_cpu_per_gpu,
                topology: pc.topology.clone().filter(|t| !t.is_empty()),
                def_segment_size: pc.def_segment_size.filter(|&size| size > 0),
                exclusive_topo: pc.exclusive_topo,
                ..Default::default()
            })
            .collect()
    }
}

/// [`parse_time_limit`] for a partition's time fields, in minutes.
pub fn parse_partition_time(field: &str, s: &str) -> Result<Option<u32>, ConfigError> {
    parse_time_limit(field, s, parse_time_minutes)
}

/// Read a time limit with `parse`, distinguishing UNLIMITED from a parse error: unlike with
/// `parse` alone, a typo like `"1 hour"` fails loudly instead of collapsing to `Ok(None)`.
pub fn parse_time_limit<T>(
    field: &str,
    s: &str,
    parse: fn(&str) -> Option<T>,
) -> Result<Option<T>, ConfigError> {
    let trimmed = s.trim();
    if trimmed.eq_ignore_ascii_case("INFINITE") || trimmed.eq_ignore_ascii_case("UNLIMITED") {
        return Ok(None);
    }
    match parse(trimmed) {
        Some(limit) => Ok(Some(limit)),
        None => Err(ConfigError::InvalidValue {
            field: field.into(),
            value: s.into(),
        }),
    }
}

/// Parse a time string to minutes. Accepts Slurm's documented `--time` grammar
/// (`minutes`, `minutes:seconds`, `hours:minutes:seconds`, `days-hours`,
/// `days-hours:minutes`, `days-hours:minutes:seconds`, `INFINITE`/`UNLIMITED`)
/// or a suffixed duration (`90m`, `1h`, `2d12h`, `30s`). Sub-minute remainders
/// round up.
pub fn parse_time_minutes(s: &str) -> Option<u32> {
    let s = s.trim();
    if s.eq_ignore_ascii_case("INFINITE") || s.eq_ignore_ascii_case("UNLIMITED") {
        return None; // No limit
    }
    parse_slurm_time_minutes(s).or_else(|| {
        let secs = parse_suffix_duration_seconds(s)?;
        u32::try_from(secs.div_ceil(60)).ok()
    })
}

fn parse_slurm_time_minutes(s: &str) -> Option<u32> {
    // days-hours:minutes:seconds
    if let Some((days, rest)) = s.split_once('-') {
        let days: u32 = days.parse().ok()?;
        let hms = parse_hms(rest)?;
        return days.checked_mul(24 * 60)?.checked_add(hms);
    }

    let parts: Vec<&str> = s.split(':').collect();
    match parts.len() {
        1 => parts[0].parse().ok(),
        2 => {
            // MM:SS — Slurm's two-field form is minutes:seconds. Sum first, then
            // round up, so an unnormalised seconds field like "1:90" carries into
            // whole minutes rather than adding a flat one.
            let m: u64 = parts[0].parse().ok()?;
            let sec: u64 = parts[1].parse().ok()?;
            let total = m.checked_mul(60)?.checked_add(sec)?;
            u32::try_from(total.div_ceil(60)).ok()
        }
        3 => parse_hms(s),
        _ => None,
    }
}

/// Parse a time string to total seconds (not minutes).
///
/// Same accepted formats as [`parse_time_minutes`] (Slurm grammar plus suffixed
/// durations), but with second granularity: "N" → N minutes, "MM:SS" →
/// minutes+seconds, "H:MM:SS" → exact, "90s" → 90 seconds.
pub fn parse_time_seconds(s: &str) -> Option<u64> {
    let s = s.trim();
    if s.eq_ignore_ascii_case("INFINITE") || s.eq_ignore_ascii_case("UNLIMITED") {
        return None;
    }
    parse_slurm_time_seconds(s).or_else(|| parse_suffix_duration_seconds(s))
}

fn parse_slurm_time_seconds(s: &str) -> Option<u64> {
    // days-hours:minutes:seconds
    if let Some((days, rest)) = s.split_once('-') {
        let days: u64 = days.parse().ok()?;
        return days
            .checked_mul(86400)?
            .checked_add(parse_hms_seconds(rest)?);
    }

    let parts: Vec<&str> = s.split(':').collect();
    match parts.len() {
        1 => {
            // Just minutes → convert to seconds
            let mins: u64 = parts[0].parse().ok()?;
            mins.checked_mul(60)
        }
        2 => {
            // MM:SS — Slurm's two-field form is minutes:seconds, not hours:minutes.
            let m: u64 = parts[0].parse().ok()?;
            let sec: u64 = parts[1].parse().ok()?;
            m.checked_mul(60)?.checked_add(sec)
        }
        3 => {
            // HH:MM:SS
            let h: u64 = parts[0].parse().ok()?;
            let m: u64 = parts[1].parse().ok()?;
            let sec: u64 = parts[2].parse().ok()?;
            h.checked_mul(3600)?
                .checked_add(m.checked_mul(60)?)?
                .checked_add(sec)
        }
        _ => None,
    }
}

/// Sum a suffixed duration like `90m`, `1h40m`, `2d12h`, or `30s` to seconds.
/// Units `d/h/m/s` (case-insensitive); a bare number or trailing digits fail
/// (the Slurm grammar owns bare numbers).
fn parse_suffix_duration_seconds(s: &str) -> Option<u64> {
    let mut total: u64 = 0;
    let mut num: Option<u64> = None;
    let mut saw_unit = false;
    for c in s.chars() {
        if let Some(digit) = c.to_digit(10) {
            num = Some(
                num.unwrap_or(0)
                    .checked_mul(10)?
                    .checked_add(digit as u64)?,
            );
            continue;
        }
        let unit_secs: u64 = match c.to_ascii_lowercase() {
            'd' => 86_400,
            'h' => 3_600,
            'm' => 60,
            's' => 1,
            _ => return None,
        };
        let value = num.take()?;
        total = total.checked_add(value.checked_mul(unit_secs)?)?;
        saw_unit = true;
    }
    // Trailing digits without a unit, or no unit at all, is not a duration.
    if num.is_some() || !saw_unit {
        return None;
    }
    Some(total)
}

/// Parse an hours-first duration to exact seconds: bare hours, `hours:minutes`,
/// or `hours:minutes:seconds`. Also used by the minute-granularity parser.
fn parse_hms_seconds(s: &str) -> Option<u64> {
    let parts: Vec<&str> = s.split(':').collect();
    match parts.len() {
        1 => {
            let h: u64 = parts[0].parse().ok()?;
            h.checked_mul(3600)
        }
        2 => {
            let h: u64 = parts[0].parse().ok()?;
            let m: u64 = parts[1].parse().ok()?;
            h.checked_mul(3600)?.checked_add(m.checked_mul(60)?)
        }
        3 => {
            let h: u64 = parts[0].parse().ok()?;
            let m: u64 = parts[1].parse().ok()?;
            let sec: u64 = parts[2].parse().ok()?;
            h.checked_mul(3600)?
                .checked_add(m.checked_mul(60)?)?
                .checked_add(sec)
        }
        _ => None,
    }
}

/// Parse an hours-first duration to minutes, rounding up leftover seconds.
fn parse_hms(s: &str) -> Option<u32> {
    u32::try_from(parse_hms_seconds(s)?.div_ceil(60)).ok()
}

/// Format minutes as D-HH:MM:SS or HH:MM:SS.
pub fn format_time(total_minutes: Option<u32>) -> String {
    match total_minutes {
        None => "UNLIMITED".into(),
        Some(mins) => {
            let days = mins / (24 * 60);
            let hours = (mins % (24 * 60)) / 60;
            let minutes = mins % 60;
            if days > 0 {
                format!("{}-{:02}:{:02}:00", days, hours, minutes)
            } else {
                format!("{:02}:{:02}:00", hours, minutes)
            }
        }
    }
}

/// Format seconds as D-HH:MM:SS or HH:MM:SS. Unlike [`format_time`] this keeps
/// second precision, so a sub-minute request is not rounded when reported.
pub fn format_time_seconds(total_seconds: Option<i64>) -> String {
    match total_seconds {
        None => "UNLIMITED".into(),
        Some(secs) => {
            let secs = secs.max(0);
            let days = secs / 86_400;
            let hours = (secs % 86_400) / 3_600;
            let minutes = (secs % 3_600) / 60;
            let seconds = secs % 60;
            if days > 0 {
                format!("{days}-{hours:02}:{minutes:02}:{seconds:02}")
            } else {
                format!("{hours:02}:{minutes:02}:{seconds:02}")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn partition_topologies_must_name_a_defined_topology() {
        let config = |topology: &str| {
            SlurmConfig::load_from_str(&format!(
                "cluster_name = \"t\"\n[[partitions]]\nname = \"gpu\"\nnodes = \"ALL\"\ntopology = \"{topology}\"\n"
            ))
            .unwrap()
        };
        assert!(config("default").check_partition_topologies().is_ok());
        assert!(config("").check_partition_topologies().is_ok());
        let error = config("ib")
            .check_partition_topologies()
            .unwrap_err()
            .to_string();
        assert!(error.contains("partitions.gpu.topology"), "{error}");
        assert_eq!(
            config("ib").build_partitions()[0].topology.as_deref(),
            Some("ib")
        );
        assert_eq!(config("").build_partitions()[0].topology, None);
    }

    #[test]
    fn cyclic_switch_hierarchy_loads_but_fails_the_controller_check() {
        let config = SlurmConfig::load_from_str(
            r#"
cluster_name = "test"
[topology]
plugin = "tree"
[[topology.switches]]
name = "leaf0"
nodes = "node[1-2]"
[[topology.switches]]
name = "a"
switches = "leaf0,b"
[[topology.switches]]
name = "b"
switches = "a"
"#,
        )
        .expect("agents share spur.conf and never use the hierarchy");
        assert_eq!(
            config.check_topology().unwrap_err().to_string(),
            "invalid value for topology.switches: switch hierarchy has a cycle: a -> b -> a"
        );
    }

    #[test]
    fn unused_cyclic_switches_pass_the_controller_check() {
        for plugin in ["none", "block"] {
            let config = SlurmConfig::load_from_str(&format!(
                r#"
cluster_name = "test"
[topology]
plugin = "{plugin}"
[[topology.switches]]
name = "a"
switches = "b"
[[topology.switches]]
name = "b"
switches = "a"
"#
            ))
            .unwrap();
            assert!(config.check_topology().is_ok(), "{plugin}");
        }
    }

    #[test]
    fn node_inventory_is_opt_in_and_expands_hostlists() {
        let old: super::AdmissionConfig = serde_json::from_str(r#"{"mode":"open"}"#).unwrap();
        assert_eq!(old.node_inventory().unwrap().names, None);
        let config = super::SlurmConfig::load_from_str(
            r#"
cluster_name = "test"
[admission]
node_names = ["n[01-02]", "n01", "service-a"]
"#,
        )
        .unwrap();
        assert_eq!(
            config.admission.node_inventory().unwrap().names.unwrap(),
            ["n01", "n02", "service-a"]
                .map(String::from)
                .into_iter()
                .collect()
        );
        let empty = super::SlurmConfig::load_from_str(
            "cluster_name = 'test'\n[admission]\nnode_names = []",
        )
        .unwrap();
        assert_eq!(
            empty.admission.node_inventory().unwrap().names,
            Some(Default::default())
        );
    }

    #[test]
    fn node_inventory_rejects_invalid_and_unbounded_names() {
        for names in [
            r#"["n[2-1]"]"#,
            r#"[""]"#,
            r#"["node*"]"#,
            r#"["n[1-100001]"]"#,
            r#"["a[1-60000]", "b[1-60000]"]"#,
            format!("[{}]", ["'n[1-90000]'"; 12].join(",")).as_str(),
        ] {
            let input = format!("cluster_name = 'test'\n[admission]\nnode_names = {names}");
            // Only the controller expands the list, so other readers of a shared file still load it.
            let config = super::SlurmConfig::load_from_str(&input).unwrap();
            assert!(config.admission.node_inventory().is_err(), "{names}");
        }
        let error = super::SlurmConfig::load_from_str(
            "cluster_name = 'test'\n[admission]\nnode_names = ['a[1-60000]', 'b[1-60000]']",
        )
        .unwrap()
        .admission
        .node_inventory()
        .unwrap_err();
        assert!(
            error.to_string().contains("more than 100000 node names"),
            "{error}"
        );
    }

    #[test]
    fn cgroup_cleanup_timeout_preserves_old_configs_and_accepts_overrides() {
        let old: CgroupConfig = toml::from_str("enabled = true\nrequired = false\n").unwrap();
        assert_eq!(old.cleanup_timeout_secs, 60);
        for seconds in [0, 120] {
            let config: CgroupConfig =
                toml::from_str(&format!("cleanup_timeout_secs = {seconds}\n")).unwrap();
            assert_eq!(config.cleanup_timeout_secs, seconds);
        }
    }

    #[test]
    fn epilog_timeout_defaults_for_old_configs_and_accepts_overrides() {
        let old: HooksConfig = toml::from_str("epilog = \"/etc/spur/epilog.sh\"\n").unwrap();
        assert_eq!(old.epilog_timeout_secs, default_epilog_timeout_secs());
        assert_eq!(
            HooksConfig::default().epilog_timeout(),
            Duration::from_secs(120)
        );
        let configured: HooksConfig = toml::from_str("epilog_timeout_secs = 45\n").unwrap();
        assert_eq!(configured.epilog_timeout(), Duration::from_secs(45));
    }

    #[test]
    fn hooks_config_rejects_an_unusable_epilog_timeout() {
        for seconds in [0, MAX_EPILOG_TIMEOUT_SECS + 1] {
            let toml =
                format!("cluster_name = \"test\"\n[hooks]\nepilog_timeout_secs = {seconds}\n");
            let err = SlurmConfig::load_from_str(&toml).unwrap_err();
            assert!(
                err.to_string().contains("hooks.epilog_timeout_secs"),
                "unexpected error for {seconds}: {err}"
            );
        }
        let toml = format!(
            "cluster_name = \"test\"\n[hooks]\nepilog_timeout_secs = {MAX_EPILOG_TIMEOUT_SECS}\n"
        );
        assert_eq!(
            SlurmConfig::load_from_str(&toml)
                .unwrap()
                .hooks
                .epilog_timeout_secs,
            MAX_EPILOG_TIMEOUT_SECS,
            "the bound itself must be accepted"
        );
    }

    #[test]
    fn node_config_parses_reserved_memory_mb() {
        let config = SlurmConfig::load_from_str(
            "cluster_name = \"test\"\n[[nodes]]\nnames = \"gpu[001-008]\"\nmemory_mb = 480000\nreserved_memory_mb = 32000\n",
        )
        .unwrap();
        assert_eq!(config.nodes.len(), 1);
        assert_eq!(config.nodes[0].memory_mb, 480_000);
        assert_eq!(config.nodes[0].reserved_memory_mb, 32_000);
    }

    #[test]
    fn node_config_defaults_reserved_memory_mb_to_zero() {
        let config = SlurmConfig::load_from_str(
            "cluster_name = \"test\"\n[[nodes]]\nnames = \"gpu[001-008]\"\nmemory_mb = 480000\n",
        )
        .unwrap();
        assert_eq!(config.nodes[0].reserved_memory_mb, 0);
    }

    #[test]
    fn node_config_rejects_reserved_memory_at_or_above_cap() {
        // reserved >= memory_mb cap would advertise 0 schedulable memory — an
        // unschedulable node. Must fail at load, not silently.
        let error = SlurmConfig::load_from_str(
            "cluster_name = \"test\"\n[[nodes]]\nnames = \"gpu[001-008]\"\nmemory_mb = 32000\nreserved_memory_mb = 32000\n",
        )
        .unwrap_err();
        assert!(
            matches!(error, ConfigError::InvalidValue { ref field, .. } if field.contains("reserved_memory_mb")),
            "unexpected error: {error:?}"
        );
    }

    #[test]
    fn node_spec_settings_parse_with_defaults_and_alias() {
        let config = SlurmConfig::load_from_str(
            "cluster_name = \"test\"\n[[nodes]]\nnames = \"n[001-512]\"\ncore_spec_count = 1\nmem_spec_limit = 16384\n",
        )
        .unwrap();
        let nc = &config.nodes[0];
        assert_eq!(nc.core_spec_count, Some(1));
        assert_eq!(nc.cpu_spec_list, None);
        assert_eq!(nc.reserved_memory_mb, 16384);
        assert!(nc.daemons_off_spec);
    }

    #[test]
    fn both_spec_settings_are_rejected() {
        let error = SlurmConfig::load_from_str(
            "cluster_name = \"test\"\n[[nodes]]\nnames = \"n1\"\ncore_spec_count = 1\ncpu_spec_list = \"127,255\"\n",
        )
        .unwrap_err();
        let msg = error.to_string();
        assert!(msg.contains("cpu_spec_list"), "{msg}");
    }

    #[test]
    fn spec_cores_require_cgroup_enabled() {
        let error = SlurmConfig::load_from_str(
            "cluster_name = \"test\"\n[cgroup]\nenabled = false\n[[nodes]]\nnames = \"n1\"\ncore_spec_count = 1\n",
        )
        .unwrap_err();
        let msg = error.to_string();
        assert!(msg.contains("cgroup"), "{msg}");
    }

    #[test]
    fn restricted_cores_per_gpu_requires_constrained_cgroups() {
        let node = "[[nodes]]\nnames = \"n1\"\nrestricted_cores_per_gpu = 16\n";
        for cgroup in ["constrain_cores = false", "enabled = false"] {
            let error = SlurmConfig::load_from_str(&format!(
                "cluster_name = \"test\"\n[cgroup]\n{cgroup}\n{node}"
            ))
            .unwrap_err();
            let msg = error.to_string();
            assert!(msg.contains("restricted_cores_per_gpu"), "{cgroup}: {msg}");
        }
        let config =
            SlurmConfig::load_from_str(&format!("cluster_name = \"test\"\n{node}")).unwrap();
        assert_eq!(config.nodes[0].restricted_cores_per_gpu, Some(16));
    }

    #[test]
    fn spec_only_node_accepts_unconstrained_cores() {
        SlurmConfig::load_from_str(
            "cluster_name = \"test\"\n[cgroup]\nconstrain_cores = false\n[[nodes]]\nnames = \"n1\"\ncore_spec_count = 1\n",
        )
        .unwrap();
    }

    #[test]
    fn spec_cores_pass_with_cgroup_enabled() {
        let config = SlurmConfig::load_from_str(
            "cluster_name = \"test\"\n[cgroup]\nenabled = true\n[[nodes]]\nnames = \"n1\"\ncore_spec_count = 1\n",
        )
        .unwrap();
        assert_eq!(config.nodes[0].core_spec_count, Some(1));
    }

    #[test]
    fn unparsable_cpu_spec_list_is_rejected() {
        let error = SlurmConfig::load_from_str(
            "cluster_name = \"test\"\n[[nodes]]\nnames = \"n1\"\ncpu_spec_list = \"1,\"\n",
        )
        .unwrap_err();
        assert!(matches!(error, ConfigError::InvalidValue { .. }));
    }

    #[test]
    fn zero_or_blank_spec_settings_mean_unset_and_pass_validation() {
        let config = SlurmConfig::load_from_str(
            "cluster_name = \"test\"\n[[nodes]]\nnames = \"n1\"\ncore_spec_count = 0\ncpu_spec_list = \"  \"\n",
        )
        .unwrap();
        assert_eq!(config.nodes[0].core_spec_count, Some(0));
    }

    #[test]
    fn auth_config_reads_an_explicit_jwt_key_file() {
        let mut key_file = tempfile::NamedTempFile::new().unwrap();
        writeln!(key_file, "key-from-file").unwrap();
        let config = SlurmConfig::load_from_str(&format!(
            "cluster_name = \"test\"\n[auth]\nplugin = \"jwt\"\njwt_key_file = {:?}\n",
            key_file.path()
        ))
        .unwrap();

        assert_eq!(
            config.auth.resolved_jwt_key().unwrap().as_deref(),
            Some("key-from-file")
        );
    }

    #[test]
    fn auth_config_preserves_a_file_like_jwt_key_as_an_inline_secret() {
        let key_file = tempfile::NamedTempFile::new().unwrap();
        let config = SlurmConfig::load_from_str(&format!(
            "cluster_name = \"test\"\n[auth]\nplugin = \"jwt\"\njwt_key = {:?}\n",
            key_file.path()
        ))
        .unwrap();

        assert_eq!(
            config.auth.resolved_jwt_key().unwrap().as_deref(),
            key_file.path().to_str()
        );
    }

    #[test]
    fn auth_config_rejects_a_blank_inline_jwt_key() {
        let error = SlurmConfig::load_from_str(
            "cluster_name = \"test\"\n[auth]\nplugin = \"jwt\"\njwt_key = \" \"\n",
        )
        .unwrap_err();

        assert!(error.to_string().contains("auth.jwt_key"));
        assert!(!AuthConfig {
            jwt_key: Some(" \n".into()),
            ..Default::default()
        }
        .has_jwt_key());
    }

    #[test]
    fn auth_config_rejects_a_blank_jwt_key_file() {
        let mut key_file = tempfile::NamedTempFile::new().unwrap();
        writeln!(key_file).unwrap();
        let error = SlurmConfig::load_from_str(&format!(
            "cluster_name = \"test\"\n[auth]\nplugin = \"jwt\"\njwt_key_file = {:?}\n",
            key_file.path()
        ))
        .unwrap_err();

        assert!(error.to_string().contains("auth.jwt_key_file"));
        assert!(!AuthConfig {
            jwt_key_file: Some(key_file.path().display().to_string()),
            ..Default::default()
        }
        .has_jwt_key());
    }

    #[test]
    fn auth_config_rejects_a_directory_as_a_jwt_key_file() {
        let directory = tempfile::tempdir().unwrap();
        let config = AuthConfig {
            jwt_key_file: Some(directory.path().display().to_string()),
            ..Default::default()
        };

        let error = config.resolved_jwt_key().unwrap_err();
        assert!(error.to_string().contains("not a regular file"));
    }

    #[test]
    fn auth_config_rejects_jwt_key_and_file_together() {
        let config = AuthConfig {
            jwt_key: Some("inline-secret".into()),
            jwt_key_file: Some("/etc/spur/jwt.key".into()),
            ..Default::default()
        };

        let error = config.resolved_jwt_key().unwrap_err();
        assert!(error.to_string().contains("cannot both be set"));
    }

    #[test]
    fn cgroup_config_defaults_match_intended_posture() {
        let c = CgroupConfig::default();
        assert!(c.enabled);
        assert!(c.constrain_cores && c.constrain_ram_space);
        assert!(c.oom_kill_job);
        // Degrade rather than stop accepting work on a misconfigured host.
        assert!(!c.required);
        // Slurm bounds whole-core allocations with the cpuset alone (D4).
        assert!(!c.cpu_quota);
        // Off as in Slurm: bounding swap kills jobs that used to ride it out.
        assert!(!c.constrain_swap);
        assert_eq!(c.allowed_swap_percent, 0);
        assert_eq!(c.allowed_ram_percent, 100);
        assert_eq!(c.min_ram_mb, 30);
    }

    #[test]
    fn memory_high_tracks_memory_max_at_the_default_percent() {
        // AllowedRAMSpace=100: Slurm clamps the soft limit to the hard one, so
        // both land on the allocation.
        let l = CgroupConfig::default()
            .limits_for(4, 1024, 0, &[])
            .expect("enabled");
        assert_eq!(l.memory_max_bytes, Some(1024 * 1024 * 1024));
        assert_eq!(l.memory_high_bytes, l.memory_max_bytes);
    }

    #[test]
    fn headroom_splits_the_soft_and_hard_ceilings() {
        // AllowedRAMSpace=150: reclaim at the allocation, OOM kill at 1.5x.
        let c = CgroupConfig {
            allowed_ram_percent: 150,
            ..CgroupConfig::default()
        };
        let l = c.limits_for(4, 1024, 0, &[]).expect("enabled");
        assert_eq!(l.memory_high_bytes, Some(1024 * 1024 * 1024));
        assert_eq!(l.memory_max_bytes, Some(1536 * 1024 * 1024));
    }

    #[test]
    fn shrinking_the_hard_ceiling_pulls_the_soft_one_down_with_it() {
        // AllowedRAMSpace=50: a soft limit above the hard one is moot, so Slurm
        // collapses them.
        let c = CgroupConfig {
            allowed_ram_percent: 50,
            ..CgroupConfig::default()
        };
        let l = c.limits_for(4, 1024, 0, &[]).expect("enabled");
        assert_eq!(l.memory_max_bytes, Some(512 * 1024 * 1024));
        assert_eq!(l.memory_high_bytes, l.memory_max_bytes);
    }

    #[test]
    fn swap_ceiling_is_a_percent_of_allocated_memory() {
        // 0% => memory.swap.max = 0, i.e. Slurm's `memsw - mem` with
        // AllowedSwapSpace=0 and AllowedRAMSpace=100.
        let c = CgroupConfig {
            constrain_swap: true,
            ..CgroupConfig::default()
        };
        assert_eq!(
            c.limits_for(4, 1024, 0, &[]).unwrap().swap_max_bytes,
            Some(0)
        );

        let c50 = CgroupConfig {
            constrain_swap: true,
            allowed_swap_percent: 50,
            ..CgroupConfig::default()
        };
        assert_eq!(
            c50.limits_for(4, 1024, 0, &[]).unwrap().swap_max_bytes,
            Some(512 * 1024 * 1024)
        );

        let off = CgroupConfig {
            constrain_swap: false,
            ..CgroupConfig::default()
        };
        assert_eq!(
            off.limits_for(4, 1024, 0, &[]).unwrap().swap_max_bytes,
            None
        );
    }

    #[test]
    fn swap_ceiling_is_independent_of_the_ram_percent() {
        // Slurm's `memsw - mem` cancels the AllowedRAMSpace term.
        let c = CgroupConfig {
            constrain_swap: true,
            allowed_ram_percent: 150,
            allowed_swap_percent: 25,
            ..CgroupConfig::default()
        };
        assert_eq!(
            c.limits_for(4, 1024, 0, &[]).unwrap().swap_max_bytes,
            Some(256 * 1024 * 1024)
        );
    }

    #[test]
    fn memory_ceilings_cover_the_constrain_matrix() {
        // 1 GiB budget with AllowedSwapSpace=25%, checked against what Slurm's
        // cgroup/v2 plugin writes for each Constrain{RAMSpace,SwapSpace} pair.
        const GIB: u64 = 1024 * 1024 * 1024;
        let cases = [
            // Neither constrained: the memory cgroup is left alone entirely.
            (false, false, None, None, None),
            // RAM only: ceiling at the budget, swap left to the kernel.
            (true, false, Some(GIB), Some(GIB), None),
            // Swap only: the RAM ceiling becomes the RAM+swap total so the sum
            // stays bounded, and swap itself is then pinned to zero.
            (false, true, Some(GIB + GIB / 4), Some(GIB), Some(0)),
            // Both: swap gets its own allowance on top of the RAM ceiling.
            (true, true, Some(GIB), Some(GIB), Some(GIB / 4)),
        ];

        for (constrain_ram, constrain_swap, want_max, want_high, want_swap) in cases {
            let c = CgroupConfig {
                constrain_ram_space: constrain_ram,
                constrain_swap,
                allowed_swap_percent: 25,
                ..CgroupConfig::default()
            };
            let l = c.limits_for(1, 1024, 0, &[]).expect("enabled");
            assert_eq!(
                (l.memory_max_bytes, l.memory_high_bytes, l.swap_max_bytes),
                (want_max, want_high, want_swap),
                "constrain_ram_space={constrain_ram}, constrain_swap={constrain_swap}"
            );
        }
    }

    #[test]
    fn ram_percent_is_ignored_when_ram_is_not_constrained() {
        // AllowedRAMSpace only shapes the ceiling Spur derives the swap bound
        // from, so with RAM unconstrained Slurm reverts it to 100%.
        let c = CgroupConfig {
            constrain_ram_space: false,
            constrain_swap: true,
            allowed_ram_percent: 150,
            allowed_swap_percent: 50,
            ..CgroupConfig::default()
        };
        let l = c.limits_for(1, 1024, 0, &[]).expect("enabled");
        assert_eq!(l.memory_max_bytes, Some(1536 * 1024 * 1024));
        assert_eq!(l.memory_high_bytes, Some(1024 * 1024 * 1024));
        assert_eq!(l.swap_max_bytes, Some(0));
    }

    #[test]
    fn unbounded_memory_leaves_swap_unbounded_with_no_ceiling() {
        // Writing memory.swap.max = 0 for a job with no memory limit would
        // forbid swap while RAM stays unlimited — a pair Slurm never emits.
        let l = CgroupConfig::default()
            .limits_for(4, 0, 0, &[])
            .expect("enabled");
        assert_eq!(l.memory_max_bytes, None);
        assert_eq!(l.memory_high_bytes, None);
        assert_eq!(l.swap_max_bytes, None);
    }

    #[test]
    fn a_job_with_no_budget_is_capped_at_the_node_ceiling() {
        // No AllowedRAMSpace% scaling: memory.max and memory.high both land on
        // the ceiling itself, unlike an explicit budget's hard/soft split.
        let l = CgroupConfig {
            allowed_ram_percent: 50,
            ..CgroupConfig::default()
        }
        .limits_for(4, 0, 8192, &[])
        .expect("enabled");
        let ceiling_bytes = 8192 * 1024 * 1024;
        assert_eq!(l.memory_max_bytes, Some(ceiling_bytes));
        assert_eq!(l.memory_high_bytes, Some(ceiling_bytes));
        assert_eq!(l.swap_max_bytes, None);
    }

    #[test]
    fn a_job_with_no_budget_sizes_swap_from_the_ceiling() {
        let c = CgroupConfig {
            constrain_swap: true,
            allowed_swap_percent: 25,
            ..CgroupConfig::default()
        };
        let l = c.limits_for(4, 0, 8192, &[]).expect("enabled");
        let ceiling_bytes = 8192 * 1024 * 1024;
        assert_eq!(l.memory_max_bytes, Some(ceiling_bytes));
        assert_eq!(l.swap_max_bytes, Some(ceiling_bytes / 4));
    }

    #[test]
    fn a_ceiling_floors_at_min_ram_mb_like_an_explicit_budget() {
        let l = CgroupConfig::default()
            .limits_for(1, 0, 8, &[])
            .expect("enabled");
        assert_eq!(l.memory_max_bytes, Some(30 * 1024 * 1024));
        assert_eq!(l.memory_high_bytes, Some(30 * 1024 * 1024));
    }

    #[test]
    fn a_ceiling_is_ignored_when_neither_ram_nor_swap_is_constrained() {
        let off = CgroupConfig {
            constrain_ram_space: false,
            constrain_swap: false,
            ..CgroupConfig::default()
        };
        let l = off.limits_for(4, 0, 8192, &[]).expect("enabled");
        assert_eq!(l.memory_max_bytes, None);
        assert_eq!(l.memory_high_bytes, None);
        assert_eq!(l.swap_max_bytes, None);
    }

    #[test]
    fn an_explicit_budget_ignores_the_ceiling() {
        let with_ceiling = CgroupConfig::default()
            .limits_for(4, 1024, 8192, &[])
            .expect("enabled");
        let without_ceiling = CgroupConfig::default()
            .limits_for(4, 1024, 0, &[])
            .expect("enabled");
        assert_eq!(with_ceiling, without_ceiling);
    }

    #[test]
    fn memory_limits_floor_at_min_ram_mb() {
        let l = CgroupConfig::default()
            .limits_for(1, 8, 0, &[])
            .expect("enabled");
        assert_eq!(l.memory_max_bytes, Some(30 * 1024 * 1024));
        assert_eq!(l.memory_high_bytes, Some(30 * 1024 * 1024));
    }

    #[test]
    fn cpu_quota_is_opt_in() {
        assert_eq!(
            CgroupConfig::default()
                .limits_for(4, 0, 0, &[])
                .unwrap()
                .cpu_quota_us,
            None
        );
        let q = CgroupConfig {
            cpu_quota: true,
            ..CgroupConfig::default()
        };
        assert_eq!(
            q.limits_for(4, 0, 0, &[]).unwrap().cpu_quota_us,
            Some(400_000)
        );
    }

    #[test]
    fn core_pinning_can_be_turned_off() {
        let on = CgroupConfig::default()
            .limits_for(2, 0, 0, &[0, 1])
            .expect("enabled");
        assert_eq!(on.cpuset_cpus, vec![0, 1]);

        let off = CgroupConfig {
            constrain_cores: false,
            ..CgroupConfig::default()
        };
        assert!(off
            .limits_for(2, 0, 0, &[0, 1])
            .unwrap()
            .cpuset_cpus
            .is_empty());
    }

    #[test]
    fn disabled_yields_no_limits_at_all() {
        let off = CgroupConfig {
            enabled: false,
            ..CgroupConfig::default()
        };
        assert!(off.limits_for(4, 1024, 0, &[0, 1]).is_none());
    }

    #[test]
    fn missing_cgroup_section_uses_defaults() {
        let cfg = SlurmConfig::load_from_str("cluster_name = \"test\"").expect("parses");
        assert!(cfg.cgroup.enabled);
        assert_eq!(cfg.cgroup.allowed_swap_percent, 0);
    }

    #[test]
    fn devices_are_constrained_unless_a_config_opts_out() {
        // A `spur.conf` deployed before the field existed must still load, and land
        // on isolation; the `Default` impl and the serde default must agree.
        assert!(CgroupConfig::default().constrain_devices);

        let upgraded =
            SlurmConfig::load_from_str("cluster_name = \"t\"\n[cgroup]\nconstrain_swap = true\n")
                .expect("parses");
        assert!(
            upgraded.cgroup.constrain_swap,
            "the field the config does set still applies"
        );
        assert!(upgraded.cgroup.constrain_devices);

        let opted_out = SlurmConfig::load_from_str(
            "cluster_name = \"t\"\n[cgroup]\nconstrain_devices = false\n",
        )
        .expect("parses");
        assert!(!opted_out.cgroup.constrain_devices);
    }

    #[test]
    fn rdma_devices_are_constrained_unless_a_config_opts_out() {
        assert!(CgroupConfig::default().constrain_rdma_devices);
        let upgraded = SlurmConfig::load_from_str("cluster_name = \"t\"\n[cgroup]\n").unwrap();
        assert!(upgraded.cgroup.constrain_rdma_devices);
        let opted_out = SlurmConfig::load_from_str(
            "cluster_name = \"t\"\n[cgroup]\nconstrain_rdma_devices = false\n",
        )
        .unwrap();
        assert!(!opted_out.cgroup.constrain_rdma_devices);
    }

    #[test]
    fn extra_device_paths_default_to_none_and_parse_as_a_list() {
        assert!(CgroupConfig::default().extra_device_paths.is_empty());

        let without =
            SlurmConfig::load_from_str("cluster_name = \"t\"\n[cgroup]\nrequired = true\n")
                .expect("parses");
        assert!(
            without.cgroup.extra_device_paths.is_empty(),
            "a config written before the field existed must still load, granting nothing extra"
        );

        let with = SlurmConfig::load_from_str(
            "cluster_name = \"t\"\n[cgroup]\nextra_device_paths = [\"/dev/site-accel0\"]\n",
        )
        .expect("parses");
        assert_eq!(with.cgroup.extra_device_paths, ["/dev/site-accel0"]);
    }

    #[test]
    fn shipped_example_config_parses() {
        // Releases ship this as etc/spur.conf.example, so a stale field here
        // reaches operators as a config that will not load.
        let example = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../examples/spur.conf"
        ));
        let cfg = SlurmConfig::load_from_str(example).expect("examples/spur.conf parses");
        assert!(cfg.cgroup.constrain_swap, "example should bound swap");
    }

    #[test]
    fn kubernetes_example_config_parses() {
        // The Kubernetes guide tells operators to build the spur-config Secret
        // from this file as it is, so it must load without edits.
        let example = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../examples/k8s/spur.conf"
        ));
        let cfg = SlurmConfig::load_from_str(example).expect("examples/k8s/spur.conf parses");
        assert_eq!(
            cfg.controller.peers.len(),
            3,
            "example runs a three-controller raft"
        );
        assert!(
            !cfg.accounting.enabled(),
            "the template must not ship a credential"
        );
    }

    #[test]
    fn swap_percent_above_100_is_accepted() {
        // Slurm applies no upper bound to AllowedSwapSpace, so a `cgroup.conf`
        // carrying one must not stop the controller from starting.
        let cfg = SlurmConfig::load_from_str(
            "cluster_name = \"test\"\n[cgroup]\nconstrain_swap = true\nallowed_swap_percent = 200\n",
        )
        .expect("parses");
        assert_eq!(cfg.cgroup.allowed_swap_percent, 200);

        // 200% of a 1 GiB grant is 2 GiB of swap on top of the RAM ceiling.
        let l = cfg.cgroup.limits_for(1, 1024, 0, &[]).expect("enabled");
        assert_eq!(l.memory_max_bytes, Some(1024 * 1024 * 1024));
        assert_eq!(l.swap_max_bytes, Some(2048 * 1024 * 1024));
    }

    #[test]
    fn zero_ram_percent_is_rejected_but_over_100_is_allowed() {
        let err = SlurmConfig::load_from_str(
            "cluster_name = \"test\"\n[cgroup]\nallowed_ram_percent = 0\n",
        )
        .expect_err("must not validate");
        assert!(matches!(err, ConfigError::InvalidValue { .. }));

        // Over-committing the node is a legitimate (documented) choice, as in Slurm.
        let cfg = SlurmConfig::load_from_str(
            "cluster_name = \"test\"\n[cgroup]\nallowed_ram_percent = 150\n",
        )
        .expect("parses");
        assert_eq!(cfg.cgroup.allowed_ram_percent, 150);
    }

    #[test]
    fn test_controller_endpoints_single_host() {
        let cfg = ControllerConfig::default();
        assert_eq!(cfg.endpoints(), vec!["http://localhost:6817"]);
    }

    #[test]
    fn cluster_config_defaults_are_disabled_and_sane() {
        let c = ClusterConfig::default();
        assert!(!c.enabled);
        assert_eq!(c.distro, "k0s");
        assert_eq!(c.pod_cidr, "10.42.0.0/16");
        assert_eq!(c.service_cidr, "10.43.0.0/16");
        assert_eq!(c.cni_mtu, 1450);
        assert_eq!(c.cni, "kuberouter");
        assert_eq!(c.storage_provisioner, "local-path");
        assert_eq!(c.local_path_dir, "/var/lib/local-path-provisioner");
    }

    #[test]
    fn cluster_config_round_trips_from_toml() {
        let toml = r#"
cluster_name = "test"

[cluster]
enabled = true
pod_cidr = "10.60.0.0/16"
control_plane_node = "head-node"
cni = "calico"
cni_mtu = 1400
"#;
        let cfg = SlurmConfig::load_from_str(toml).expect("valid cluster config");
        assert!(cfg.cluster.enabled);
        assert_eq!(cfg.cluster.distro, "k0s"); // default fills in
        assert_eq!(cfg.cluster.pod_cidr, "10.60.0.0/16");
        assert_eq!(cfg.cluster.control_plane_node.as_deref(), Some("head-node"));
        assert_eq!(cfg.cluster.service_cidr, "10.43.0.0/16"); // default
        assert_eq!(cfg.cluster.cni, "calico");
        assert_eq!(cfg.cluster.cni_mtu, 1400);
    }

    #[test]
    fn drift_correction_is_on_unless_turned_off() {
        let load = |extra: &str| {
            SlurmConfig::load_from_str(&format!(
                "cluster_name=\"t\"\n[cluster]\nenabled=true\n{extra}"
            ))
            .expect("valid config")
            .cluster
            .k8s_drift_correction
        };
        assert!(load(""));
        assert!(!load("k8s_drift_correction=false\n"));
        assert!(ClusterConfig::default().k8s_drift_correction);
    }

    #[test]
    fn cluster_validation_gates_on_enabled() {
        // Bad pod_cidr is rejected when enabled.
        assert!(SlurmConfig::load_from_str(
            "cluster_name=\"t\"\n[cluster]\nenabled=true\npod_cidr=\"not-a-cidr\"\n"
        )
        .is_err());
        // Unsupported distro is rejected.
        assert!(SlurmConfig::load_from_str(
            "cluster_name=\"t\"\n[cluster]\nenabled=true\ndistro=\"k3s\"\n"
        )
        .is_err());
        // control_plane_replicas must be 1/3/5 (etcd quorum); even/too-large is rejected.
        assert!(SlurmConfig::load_from_str(
            "cluster_name=\"t\"\n[cluster]\nenabled=true\ncontrol_plane_replicas=2\n"
        )
        .is_err());
        assert!(SlurmConfig::load_from_str(
            "cluster_name=\"t\"\n[cluster]\nenabled=true\ncontrol_plane_replicas=3\n"
        )
        .is_ok());
        // A zero provisioning timeout would degrade before any node could start; rejected.
        assert!(SlurmConfig::load_from_str(
            "cluster_name=\"t\"\n[cluster]\nenabled=true\nk8s_provisioning_timeout_secs=0\n"
        )
        .is_err());
        // A large provisioning timeout is accepted (not a config break); the controller clamps the
        // effective value so the agent's start-gate cap cannot fire before the controller's timeout.
        assert!(SlurmConfig::load_from_str(&format!(
            "cluster_name=\"t\"\n[cluster]\nenabled=true\nk8s_provisioning_timeout_secs={}\n",
            MAX_K8S_PROVISIONING_TIMEOUT_SECS + 100
        ))
        .is_ok());
        assert_eq!(
            effective_k8s_provisioning_timeout_secs(MAX_K8S_PROVISIONING_TIMEOUT_SECS + 100),
            MAX_K8S_PROVISIONING_TIMEOUT_SECS,
            "an over-large timeout is clamped"
        );
        // A value exactly at the bound is kept as-is.
        assert_eq!(
            effective_k8s_provisioning_timeout_secs(MAX_K8S_PROVISIONING_TIMEOUT_SECS),
            MAX_K8S_PROVISIONING_TIMEOUT_SECS
        );
        assert_eq!(effective_k8s_provisioning_timeout_secs(600), 600);
        // Unknown cni is rejected; "kuberouter" and "calico" are accepted.
        assert!(SlurmConfig::load_from_str(
            "cluster_name=\"t\"\n[cluster]\nenabled=true\ncni=\"flannel\"\n"
        )
        .is_err());
        assert!(SlurmConfig::load_from_str(
            "cluster_name=\"t\"\n[cluster]\nenabled=true\ncni=\"calico\"\n"
        )
        .is_ok());
        // Unknown storage provisioner is rejected; "none" and "local-path" are accepted.
        assert!(SlurmConfig::load_from_str(
            "cluster_name=\"t\"\n[cluster]\nenabled=true\nstorage_provisioner=\"nfs\"\n"
        )
        .is_err());
        assert!(SlurmConfig::load_from_str(
            "cluster_name=\"t\"\n[cluster]\nenabled=true\nstorage_provisioner=\"none\"\n"
        )
        .is_ok());
        // A local_path_dir that would break the JSON it is interpolated into is rejected.
        assert!(SlurmConfig::load_from_str(
            "cluster_name=\"t\"\n[cluster]\nenabled=true\nlocal_path_dir=\"/mnt/a\\\"b\"\n"
        )
        .is_err());
        assert!(SlurmConfig::load_from_str(
            "cluster_name=\"t\"\n[cluster]\nenabled=true\nlocal_path_dir=\"relative/path\"\n"
        )
        .is_err());
        // A local_path_dir only matters for local-path; junk is ignored when storage is "none".
        assert!(SlurmConfig::load_from_str(
            "cluster_name=\"t\"\n[cluster]\nenabled=true\nstorage_provisioner=\"none\"\nlocal_path_dir=\"bad path\"\n"
        )
        .is_ok());
        // Disabled cluster: no cluster validation applied even with junk values.
        assert!(SlurmConfig::load_from_str(
            "cluster_name=\"t\"\n[cluster]\nenabled=false\npod_cidr=\"whatever\"\n"
        )
        .is_ok());
    }

    #[test]
    fn cidr_overlap_detection() {
        assert!(cidrs_overlap("10.42.0.0/16", "10.42.5.0/24")); // /24 inside /16
        assert!(cidrs_overlap("10.42.0.0/16", "10.42.0.0/16")); // identical
        assert!(!cidrs_overlap("10.42.0.0/16", "10.43.0.0/16")); // adjacent, disjoint
        assert!(!cidrs_overlap("10.42.0.0/16", "10.96.0.0/12")); // pod vs default service
        assert!(!cidrs_overlap("bad", "10.42.0.0/16")); // malformed -> false
    }

    #[test]
    fn cluster_validation_rejects_overlapping_cidrs() {
        // pod_cidr overlapping service_cidr is rejected when enabled.
        assert!(SlurmConfig::load_from_str(
            "cluster_name=\"t\"\n[cluster]\nenabled=true\npod_cidr=\"10.42.0.0/16\"\nservice_cidr=\"10.42.5.0/24\"\n"
        )
        .is_err());
        // The defaults (10.42/16 pod vs 10.43/16 service) do NOT overlap.
        assert!(
            SlurmConfig::load_from_str("cluster_name=\"t\"\n[cluster]\nenabled=true\n").is_ok()
        );
    }

    #[test]
    fn test_controller_endpoints_multi_host() {
        let cfg = ControllerConfig {
            listen_addr: "[::]:6817".into(),
            hosts: vec!["ctrl1".into(), "ctrl2".into(), "ctrl3".into()],
            ..Default::default()
        };
        assert_eq!(
            cfg.endpoints(),
            vec![
                "http://ctrl1:6817",
                "http://ctrl2:6817",
                "http://ctrl3:6817"
            ]
        );
    }

    #[test]
    fn test_controller_endpoints_custom_port() {
        let cfg = ControllerConfig {
            listen_addr: "0.0.0.0:7000".into(),
            hosts: vec!["ctrl1".into()],
            ..Default::default()
        };
        assert_eq!(cfg.endpoints(), vec!["http://ctrl1:7000"]);
    }

    #[test]
    fn test_controller_endpoints_empty_hosts() {
        let cfg = ControllerConfig {
            hosts: vec![],
            ..Default::default()
        };
        assert!(cfg.endpoints().is_empty());
    }

    #[test]
    fn test_controller_endpoints_ipv6_host_bracketed() {
        let cfg = ControllerConfig {
            listen_addr: "[::]:6817".into(),
            hosts: vec!["::1".into()],
            ..Default::default()
        };
        assert_eq!(cfg.endpoints(), vec!["http://[::1]:6817"]);
    }

    #[test]
    fn test_controller_endpoints_ipv6_already_bracketed() {
        let cfg = ControllerConfig {
            listen_addr: "[::]:6817".into(),
            hosts: vec!["[::1]".into()],
            ..Default::default()
        };
        assert_eq!(cfg.endpoints(), vec!["http://[::1]:6817"]);
    }

    #[test]
    fn test_parse_time() {
        assert_eq!(parse_time_minutes("60"), Some(60));
        // MM:SS: 1m30s, rounded up to whole minutes.
        assert_eq!(parse_time_minutes("1:30"), Some(2));
        assert_eq!(parse_time_minutes("72:00:00"), Some(4320));
        assert_eq!(parse_time_minutes("1-00:00:00"), Some(1440));
        assert_eq!(parse_time_minutes("INFINITE"), None);
    }

    /// Every form in Slurm's documented `--time` grammar, in minutes:
    /// `minutes`, `minutes:seconds`, `hours:minutes:seconds`, `days-hours`,
    /// `days-hours:minutes`, `days-hours:minutes:seconds`.
    #[test]
    fn parse_time_minutes_covers_the_documented_slurm_grammar() {
        assert_eq!(parse_time_minutes("10"), Some(10));
        assert_eq!(parse_time_minutes("4:00"), Some(4));
        assert_eq!(parse_time_minutes("30:00"), Some(30));
        assert_eq!(parse_time_minutes("0:30"), Some(1));
        assert_eq!(parse_time_minutes("1:00:00"), Some(60));
        assert_eq!(parse_time_minutes("2-12"), Some(3600));
        assert_eq!(parse_time_minutes("1-0"), Some(1440));
        assert_eq!(parse_time_minutes("2-12:30"), Some(3630));
        assert_eq!(parse_time_minutes("2-12:30:15"), Some(3631));
    }

    /// The seconds field is not constrained to 0..59, so it must carry into
    /// whole minutes rather than contributing a flat one-minute round-up.
    #[test]
    fn parse_time_minutes_carries_an_unnormalised_seconds_field() {
        assert_eq!(parse_time_seconds("1:90"), Some(150));
        assert_eq!(parse_time_minutes("1:90"), Some(3)); // 150s
        assert_eq!(parse_time_minutes("0:59"), Some(1));
        assert_eq!(parse_time_minutes("0:60"), Some(1));
        assert_eq!(parse_time_minutes("0:61"), Some(2));
    }

    #[test]
    fn parse_time_minutes_carries_hms_seconds() {
        for (hms, seconds, minutes) in [
            ("0:0:0", 0, 0),
            ("0:0:59", 59, 1),
            ("0:0:60", 60, 1),
            ("0:0:61", 61, 2),
            ("0:0:90", 90, 2),
            ("0:0:120", 120, 2),
            ("1:2:121", 3_841, 65),
            ("0:0:4294967296", 4_294_967_296, 71_582_789),
        ] {
            for (input, expected_seconds, expected_minutes) in [
                (hms.to_string(), seconds, minutes),
                (format!("2-{hms}"), seconds + 172_800, minutes + 2_880),
            ] {
                assert_eq!(
                    parse_time_seconds(&input),
                    Some(expected_seconds),
                    "{input}"
                );
                assert_eq!(
                    parse_time_minutes(&input),
                    Some(expected_minutes),
                    "{input}"
                );
            }
        }
    }

    #[test]
    fn parse_time_minutes_checks_hms_overflow() {
        for prefix in ["", "0-"] {
            for hms in [
                "71582789:0:0",
                "0:4294967295:1",
                "0:0:257698037701",
                "5124095576030431:0:0",
                "0:307445734561825861:0",
                "1:0:18446744073709551615",
            ] {
                let input = format!("{prefix}{hms}");
                assert_eq!(parse_time_minutes(&input), None, "{input}");
            }
            let input = format!("{prefix}0:0:257698037640");
            assert_eq!(parse_time_minutes(&input), Some(u32::MAX - 1), "{input}");
        }
        assert_eq!(parse_time_minutes("2982616-4:14:61"), None);
    }

    #[test]
    fn test_parse_time_seconds() {
        // "N" → N minutes in seconds
        assert_eq!(parse_time_seconds("1"), Some(60));
        assert_eq!(parse_time_seconds("60"), Some(3600));
        // "MM:SS" → exact seconds
        assert_eq!(parse_time_seconds("1:30"), Some(90));
        // "H:MM:SS" → exact seconds (the key case)
        assert_eq!(parse_time_seconds("0:00:10"), Some(10));
        assert_eq!(parse_time_seconds("0:01:30"), Some(90));
        assert_eq!(parse_time_seconds("1:00:00"), Some(3600));
        // days-HH:MM:SS
        assert_eq!(parse_time_seconds("1-00:00:00"), Some(86400));
        assert_eq!(parse_time_seconds("7-00:00:00"), Some(604800));
        // limits
        assert_eq!(parse_time_seconds("INFINITE"), None);
        assert_eq!(parse_time_seconds("UNLIMITED"), None);
    }

    /// Every form in Slurm's documented `--time` grammar, in seconds. `4:00` is
    /// four minutes, not four hours, and `2-12` is a limit rather than no limit.
    #[test]
    fn parse_time_seconds_covers_the_documented_slurm_grammar() {
        assert_eq!(parse_time_seconds("10"), Some(600));
        assert_eq!(parse_time_seconds("4:00"), Some(240));
        assert_eq!(parse_time_seconds("30:00"), Some(1800));
        assert_eq!(parse_time_seconds("0:30"), Some(30));
        assert_eq!(parse_time_seconds("1:00:00"), Some(3600));
        assert_eq!(parse_time_seconds("0:00:10"), Some(10));
        assert_eq!(parse_time_seconds("2-12"), Some(216_000));
        assert_eq!(parse_time_seconds("1-0"), Some(86_400));
        assert_eq!(parse_time_seconds("2-12:30"), Some(217_800));
        assert_eq!(parse_time_seconds("2-12:30:15"), Some(217_815));
    }

    #[test]
    fn test_format_time() {
        assert_eq!(format_time(Some(90)), "01:30:00");
        assert_eq!(format_time(Some(1500)), "1-01:00:00");
        assert_eq!(format_time(None), "UNLIMITED");
    }

    #[test]
    fn test_load_metrics_config() {
        let toml = r#"
cluster_name = "test"

[metrics]
enabled = false
listen_addr = "[::]:9999"
bind = "all"
high_cardinality = true
"#;
        let config = SlurmConfig::load_from_str(toml).unwrap();
        assert!(!config.metrics.enabled);
        assert_eq!(config.metrics.listen_addr, "[::]:9999");
        assert_eq!(config.metrics.bind, MetricsBind::All);
        assert!(config.metrics.high_cardinality);
        assert_eq!(
            config.metrics.effective_listen_addr().unwrap(),
            "[::]:9999".parse().unwrap()
        );
    }

    /// A budget window and a priority-decay half-life are tuned for different
    /// reasons, so retuning one must never move the other.
    #[test]
    fn grp_wall_window_is_independent_of_the_fairshare_halflife() {
        let toml = r#"
cluster_name = "x"

[scheduler]
fairshare_halflife_days = 7
"#;
        let config = SlurmConfig::load_from_str(toml).unwrap();
        assert_eq!(config.scheduler.fairshare_halflife_days, 7);
        assert_eq!(config.accounting.grp_wall_window_days, 14);

        let toml = r#"
cluster_name = "x"

[accounting]
grp_wall_window_days = 30
"#;
        let config = SlurmConfig::load_from_str(toml).unwrap();
        assert_eq!(config.accounting.grp_wall_window_days, 30);
        assert_eq!(config.scheduler.fairshare_halflife_days, 14);
    }

    /// A zero window makes the consumption query match nothing, so every budget
    /// reads zero consumed and stops applying while `show qos` still displays the
    /// cap. An out-of-range value wraps negative through the `i32` bind and lands
    /// in the same place, so both are rejected at load.
    #[test]
    fn grp_wall_window_rejects_values_that_would_disable_enforcement() {
        let with_window = |days: &str| {
            format!(
                r#"
cluster_name = "x"

[accounting]
grp_wall_window_days = {days}
"#
            )
        };

        for bad in ["0", "3651", "4294967295"] {
            let err = SlurmConfig::load_from_str(&with_window(bad))
                .expect_err("a window that disables enforcement must not load");
            assert!(
                err.to_string().contains("accounting.grp_wall_window_days"),
                "error must name the offending field, got: {err}"
            );
        }

        for good in ["1", "3650"] {
            SlurmConfig::load_from_str(&with_window(good))
                .expect("a window inside the range must load");
        }
    }

    #[test]
    fn test_metrics_defaults() {
        let config = SlurmConfig::load_from_str(r#"cluster_name = "x""#).unwrap();
        assert!(config.metrics.enabled);
        assert_eq!(config.metrics.listen_addr, "[::]:6822");
        assert_eq!(config.metrics.bind, MetricsBind::Loopback);
        assert!(!config.metrics.high_cardinality);
        assert_eq!(
            config.metrics.effective_listen_addr().unwrap(),
            "127.0.0.1:6822".parse().unwrap()
        );
    }

    #[test]
    fn test_metrics_stale_exposition_format_ignored() {
        let toml = r#"
cluster_name = "x"

[metrics]
exposition_format = "slurm_0_0_4"
"#;
        let config = SlurmConfig::load_from_str(toml);
        assert!(
            config.is_ok(),
            "stale exposition_format key should be silently ignored"
        );
    }

    #[test]
    fn test_metrics_invalid_listen_addr() {
        let config = SlurmConfig::load_from_str(
            r#"
cluster_name = "x"

[metrics]
listen_addr = "not-a-socket"
"#,
        )
        .unwrap();
        assert!(config.metrics.effective_listen_addr().is_err());
    }

    #[test]
    fn test_load_hooks_config() {
        let toml = r#"
cluster_name = "test"

[hooks]
prolog = "/etc/spur/prolog.sh"
epilog = "/etc/spur/epilog.sh"
prolog_slurmctld = "/etc/spur/prolog_slurmctld.sh"
epilog_slurmctld = "/etc/spur/epilog_slurmctld.sh"
task_prolog = "/etc/spur/task_prolog.sh"
task_epilog = "/etc/spur/task_epilog.sh"
srun_prolog = "/etc/spur/srun_prolog.sh"
srun_epilog = "/etc/spur/srun_epilog.sh"
job_submit = "/etc/spur/job_submit.sh"
job_submit_lua = "/etc/spur/job_submit.lua"
"#;
        let config = SlurmConfig::load_from_str(toml).unwrap();
        assert_eq!(config.hooks.prolog.as_deref(), Some("/etc/spur/prolog.sh"));
        assert_eq!(config.hooks.epilog.as_deref(), Some("/etc/spur/epilog.sh"));
        assert_eq!(
            config.hooks.prolog_slurmctld.as_deref(),
            Some("/etc/spur/prolog_slurmctld.sh")
        );
        assert_eq!(
            config.hooks.epilog_slurmctld.as_deref(),
            Some("/etc/spur/epilog_slurmctld.sh")
        );
        assert_eq!(
            config.hooks.task_prolog.as_deref(),
            Some("/etc/spur/task_prolog.sh")
        );
        assert_eq!(
            config.hooks.task_epilog.as_deref(),
            Some("/etc/spur/task_epilog.sh")
        );
        assert_eq!(
            config.hooks.srun_prolog.as_deref(),
            Some("/etc/spur/srun_prolog.sh")
        );
        assert_eq!(
            config.hooks.srun_epilog.as_deref(),
            Some("/etc/spur/srun_epilog.sh")
        );
        assert_eq!(
            config.hooks.job_submit.as_deref(),
            Some("/etc/spur/job_submit.sh")
        );
        assert_eq!(
            config.hooks.job_submit_lua.as_deref(),
            Some("/etc/spur/job_submit.lua")
        );
        // metrics section omitted — should keep defaults
        assert!(config.metrics.enabled);
    }

    #[test]
    fn test_hooks_defaults() {
        let config = SlurmConfig::load_from_str(r#"cluster_name = "x""#).unwrap();
        assert!(config.hooks.prolog.is_none());
        assert!(config.hooks.epilog.is_none());
        assert!(config.hooks.prolog_slurmctld.is_none());
        assert!(config.hooks.epilog_slurmctld.is_none());
        assert!(config.hooks.task_prolog.is_none());
        assert!(config.hooks.task_epilog.is_none());
        assert!(config.hooks.srun_prolog.is_none());
        assert!(config.hooks.srun_epilog.is_none());
        assert!(config.hooks.job_submit.is_none());
        assert!(config.hooks.job_submit_lua.is_none());
        // hooks section omitted — metrics should keep defaults
        assert!(config.metrics.enabled);
        assert_eq!(config.metrics.listen_addr, "[::]:6822");
    }

    #[test]
    fn test_health_defaults() {
        // With no [health] section there are no checks, so the feature is off.
        let config = SlurmConfig::load_from_str(r#"cluster_name = "x""#).unwrap();
        assert!(config.health.checks.is_empty());
        assert!(!config.health.is_enabled());
    }

    #[test]
    fn test_health_parses_checks_and_per_check_defaults() {
        let toml = r#"
cluster_name = "x"

[[health.checks]]
program = "/etc/spur/gpu-health.sh"

[[health.checks]]
program = "/etc/spur/privileged-check.sh"
interval_secs = 120
timeout_secs = 15
max_wait_secs = 900
user = "root"
uid = 0
gid = 0
"#;
        let config = SlurmConfig::load_from_str(toml).unwrap();
        assert!(config.health.is_enabled());
        assert_eq!(config.health.checks.len(), 2);
        // Default cap protects against a fleet-wide wave without configuration.
        assert_eq!(config.health.max_unavailable, "10%");

        // First check takes the per-field defaults, including an unprivileged
        // identity (nobody:nogroup).
        let gpu = &config.health.checks[0];
        assert_eq!(gpu.program, "/etc/spur/gpu-health.sh");
        assert_eq!(gpu.nodes, 1);
        assert_eq!(gpu.interval_secs, 300);
        assert_eq!(gpu.timeout_secs, 60);
        assert_eq!(gpu.max_wait_secs, 600);
        assert_eq!(gpu.user, "nobody");
        assert_eq!(gpu.uid, 65534);
        assert_eq!(gpu.gid, 65534);

        // Second overrides them (a privileged check).
        let priv_check = &config.health.checks[1];
        assert_eq!(priv_check.program, "/etc/spur/privileged-check.sh");
        assert_eq!(priv_check.interval_secs, 120);
        assert_eq!(priv_check.timeout_secs, 15);
        assert_eq!(priv_check.max_wait_secs, 900);
        assert_eq!(priv_check.user, "root");
        assert_eq!(priv_check.uid, 0);
        assert_eq!(priv_check.gid, 0);
    }

    #[test]
    fn test_health_rejects_relative_program() {
        // A relative path would resolve to nothing on the node and drain it, so
        // it is caught at config load instead.
        let err = SlurmConfig::load_from_str(
            "cluster_name = \"x\"\n[[health.checks]]\nprogram = \"gpu-health.sh\"\n",
        )
        .unwrap_err();
        assert!(
            matches!(err, ConfigError::InvalidValue { field, .. } if field.contains("program"))
        );
    }

    #[test]
    fn test_health_rejects_multi_node_until_topology() {
        let err = SlurmConfig::load_from_str(
            "cluster_name = \"x\"\n[[health.checks]]\nprogram = \"/x.sh\"\nnodes = 2\n",
        )
        .unwrap_err();
        assert!(matches!(err, ConfigError::InvalidValue { field, .. } if field.contains("nodes")));
    }

    #[test]
    fn test_health_max_unavailable_parses_and_validates() {
        // Absolute and percentage forms both parse; a bad value is rejected.
        assert_eq!(parse_health_cap("5", 40), Some(5));
        assert_eq!(parse_health_cap("10%", 40), Some(4));
        assert_eq!(parse_health_cap("10%", 3), Some(1)); // rounds up, at least 1
        assert_eq!(parse_health_cap("0", 40), Some(0)); // unlimited
        assert_eq!(parse_health_cap("0%", 40), Some(0));
        assert_eq!(parse_health_cap("bogus", 40), None);

        let err = SlurmConfig::load_from_str(
            "cluster_name = \"x\"\n[health]\nmax_unavailable = \"lots\"\n",
        )
        .unwrap_err();
        assert!(
            matches!(err, ConfigError::InvalidValue { field, .. } if field == "health.max_unavailable")
        );
    }

    #[test]
    fn test_load_config() {
        let toml = r#"
cluster_name = "test-cluster"

[controller]
listen_addr = "[::]:6817"
rest_addr = "[::]:6820"
hosts = ["ctrl1", "ctrl2"]
state_dir = "/var/spool/spur"
max_job_id = 999999999
first_job_id = 100

[scheduler]
plugin = "backfill"
interval_secs = 2

[[partitions]]
name = "gpu"
default = true
nodes = "gpu[001-008]"
max_time = "72:00:00"

[[partitions]]
name = "cpu"
nodes = "cpu[001-064]"
max_time = "168:00:00"

[[nodes]]
names = "gpu[001-008]"
cpus = 128
memory_mb = 512000
gres = ["gpu:mi300x:8"]

[[nodes]]
names = "cpu[001-064]"
cpus = 256
memory_mb = 1024000
"#;

        let config = SlurmConfig::load_from_str(toml).unwrap();
        assert_eq!(config.cluster_name, "test-cluster");
        assert_eq!(config.partitions.len(), 2);
        assert_eq!(config.nodes.len(), 2);
        assert!(config.partitions[0].default);

        let parts = config.build_partitions();
        assert_eq!(parts[0].name, "gpu");
        assert_eq!(parts[0].max_time_minutes, Some(4320));
    }

    #[test]
    fn parse_partition_time_distinguishes_unlimited_from_invalid() {
        assert_eq!(
            parse_partition_time("p.max_time", "UNLIMITED").unwrap(),
            None
        );
        assert_eq!(
            parse_partition_time("p.max_time", "infinite").unwrap(),
            None
        );
        assert_eq!(
            parse_partition_time("p.max_time", "01:00:00").unwrap(),
            Some(60)
        );
        // Suffixed durations are accepted (honor intent instead of failing).
        assert_eq!(parse_partition_time("p.max_time", "1h").unwrap(), Some(60));
        assert_eq!(parse_partition_time("p.max_time", "90m").unwrap(), Some(90));
        // A genuine typo still fails loudly.
        assert!(parse_partition_time("p.max_time", "1 hour").is_err());
        assert!(parse_partition_time("p.max_time", "banana").is_err());
    }

    #[test]
    fn enforce_part_limits_parses_case_insensitively_and_yes_alias() {
        #[derive(serde::Deserialize)]
        struct W {
            v: EnforcePartLimits,
        }
        let parse = |v: &str| toml::from_str::<W>(&format!("v = \"{v}\"")).unwrap().v;
        assert_eq!(parse("no"), EnforcePartLimits::No);
        assert_eq!(parse("all"), EnforcePartLimits::All);
        assert_eq!(parse("ALL"), EnforcePartLimits::All);
        assert_eq!(parse("Yes"), EnforcePartLimits::All);
        assert_eq!(parse("any"), EnforcePartLimits::Any);
        assert_eq!(parse("ANY"), EnforcePartLimits::Any);
    }

    #[test]
    fn enforce_part_limits_rejects_unknown_value() {
        #[derive(serde::Deserialize)]
        struct W {
            #[allow(dead_code)]
            v: EnforcePartLimits,
        }
        assert!(toml::from_str::<W>("v = \"sometimes\"").is_err());
    }

    #[test]
    fn format_time_seconds_keeps_second_precision() {
        assert_eq!(format_time_seconds(Some(630)), "00:10:30");
        assert_eq!(format_time_seconds(Some(3600)), "01:00:00");
        assert_eq!(format_time_seconds(Some(90_061)), "1-01:01:01");
        assert_eq!(format_time_seconds(None), "UNLIMITED");
    }

    #[test]
    fn parse_time_minutes_accepts_suffixed_durations() {
        assert_eq!(parse_time_minutes("1h"), Some(60));
        assert_eq!(parse_time_minutes("90m"), Some(90));
        assert_eq!(parse_time_minutes("1h40m"), Some(100));
        assert_eq!(parse_time_minutes("2d"), Some(2880));
        assert_eq!(parse_time_minutes("1d12h30m"), Some(2190));
        // Sub-minute remainders round up, matching the "H:MM:SS" seconds rule.
        assert_eq!(parse_time_minutes("30s"), Some(1));
        assert_eq!(parse_time_minutes("1h15s"), Some(61));
        // Slurm grammar is unchanged and still takes precedence.
        assert_eq!(parse_time_minutes("60"), Some(60));
        assert_eq!(parse_time_minutes("01:00:00"), Some(60));
        assert_eq!(parse_time_minutes("1-00:00:00"), Some(1440));
        // Non-durations are rejected, not silently accepted.
        assert_eq!(parse_time_minutes("1 hour"), None);
        assert_eq!(parse_time_minutes("1.5h"), None);
        assert_eq!(parse_time_minutes("1h30"), None);
        assert_eq!(parse_time_minutes("h"), None);
        assert_eq!(parse_time_minutes("1x"), None);
    }

    #[test]
    fn parse_time_seconds_accepts_suffixed_durations() {
        assert_eq!(parse_time_seconds("1h"), Some(3600));
        assert_eq!(parse_time_seconds("90m"), Some(5400));
        assert_eq!(parse_time_seconds("30s"), Some(30));
        assert_eq!(parse_time_seconds("1h30m15s"), Some(5415));
        // Slurm grammar unchanged.
        assert_eq!(parse_time_seconds("60"), Some(3600));
        assert_eq!(parse_time_seconds("00:00:30"), Some(30));
    }

    #[test]
    fn parse_time_rejects_overflowing_slurm_durations() {
        // u32 minutes overflow: 2982617 days * 1440 is u32::MAX + 1185.
        assert_eq!(parse_time_minutes("2982617-00:00:00"), None);
        // Overflow on the `+ hms`, not the multiply: 2982616 days leaves only
        // 255 minutes of headroom and "05:00:00" is 300.
        assert_eq!(parse_time_minutes("2982616-05:00:00"), None);
        // MM:SS arm. Minutes are now taken directly rather than multiplied, so
        // overflow needs the sub-minute round-up to push past u32::MAX.
        assert_eq!(parse_time_minutes("4294967295:01"), None);
        // A minute count that does not fit u32 at all is rejected by the parse.
        assert_eq!(parse_time_minutes("4294967296:00"), None);
        // u64 seconds overflow.
        assert_eq!(parse_time_seconds("213503982334602-00:00:00"), None);
        // The largest non-overflowing value is still accepted unchanged.
        assert_eq!(parse_time_minutes("2982616-00:00:00"), Some(4_294_967_040));
    }

    #[test]
    fn parse_time_limit_keeps_no_limit_apart_from_a_parse_error() {
        let seconds = |s| parse_time_limit("--time", s, parse_time_seconds).ok();
        for unlimited in ["UNLIMITED", "infinite", " Unlimited "] {
            assert_eq!(seconds(unlimited), Some(None), "{unlimited:?}");
        }
        assert_eq!(seconds("0:30"), Some(Some(30)));
        for unreadable in ["", "1 hour", "-2", "99999999999999999999"] {
            assert_eq!(seconds(unreadable), None, "{unreadable:?}");
        }
        let err = parse_time_limit("--time", "1 hour", parse_time_minutes).unwrap_err();
        assert_eq!(err.to_string(), "invalid value for --time: 1 hour");
    }

    #[test]
    fn parse_partition_time_rejects_overflowing_duration() {
        // validate() promises a bad partition time fails loudly rather than
        // silently enforcing a different cap.
        assert!(matches!(
            parse_partition_time("partitions.gpu.max_time", "2982617-00:00:00"),
            Err(ConfigError::InvalidValue { .. })
        ));
    }

    #[test]
    fn load_accepts_suffixed_partition_max_time() {
        // "1h" is honored as a 60-minute cap rather than failing or silently
        // becoming UNLIMITED.
        let toml = r#"
cluster_name = "test"

[[partitions]]
name = "gpu"
max_time = "1h"
default_time = "30m"
"#;
        let config = SlurmConfig::load_from_str(toml).unwrap();
        let parts = config.build_partitions();
        assert_eq!(parts[0].max_time_minutes, Some(60));
        assert_eq!(parts[0].default_time_minutes, Some(30));
    }

    #[test]
    fn load_rejects_invalid_partition_max_time() {
        // A value that is neither Slurm grammar nor a suffixed duration must
        // fail loudly rather than silently becoming UNLIMITED.
        let toml = r#"
cluster_name = "test"

[[partitions]]
name = "gpu"
max_time = "1 hour"
"#;
        let err = SlurmConfig::load_from_str(toml).unwrap_err();
        assert!(
            matches!(err, ConfigError::InvalidValue { ref field, .. } if field.contains("max_time")),
            "expected InvalidValue for max_time, got: {err:?}"
        );
    }

    #[test]
    fn load_accepts_unlimited_partition_max_time() {
        let toml = r#"
cluster_name = "test"

[[partitions]]
name = "gpu"
max_time = "UNLIMITED"
default_time = "INFINITE"
"#;
        let config = SlurmConfig::load_from_str(toml).unwrap();
        let parts = config.build_partitions();
        assert_eq!(parts[0].max_time_minutes, None);
        assert_eq!(parts[0].default_time_minutes, None);
    }

    #[test]
    fn load_rejects_default_time_above_max_time() {
        // A finite DefaultTime over MaxTime would auto-fill a -t-less job past the
        // partition's own cap, pending it forever. Reject at load.
        let toml = r#"
cluster_name = "test"

[[partitions]]
name = "gpu"
max_time = "01:00:00"
default_time = "02:00:00"
"#;
        let err = SlurmConfig::load_from_str(toml).unwrap_err();
        assert!(
            matches!(err, ConfigError::InvalidValue { ref field, .. } if field.contains("default_time")),
            "expected InvalidValue for default_time, got: {err:?}"
        );
    }

    #[test]
    fn load_accepts_default_time_equal_to_max_time() {
        let toml = r#"
cluster_name = "test"

[[partitions]]
name = "gpu"
max_time = "01:00:00"
default_time = "01:00:00"
"#;
        let config = SlurmConfig::load_from_str(toml).unwrap();
        let parts = config.build_partitions();
        assert_eq!(parts[0].default_time_minutes, Some(60));
    }

    #[test]
    fn load_accepts_default_time_with_unlimited_max_time() {
        // UNLIMITED MaxTime caps nothing, so any finite DefaultTime is coherent.
        let toml = r#"
cluster_name = "test"

[[partitions]]
name = "gpu"
max_time = "UNLIMITED"
default_time = "02:00:00"
"#;
        let config = SlurmConfig::load_from_str(toml).unwrap();
        let parts = config.build_partitions();
        assert_eq!(parts[0].max_time_minutes, None);
        assert_eq!(parts[0].default_time_minutes, Some(120));
    }

    #[test]
    fn build_partitions_propagates_partition_access_control() {
        let toml = r#"
cluster_name = "test"

[[partitions]]
name = "gpu"
allow_accounts = ["research", "faculty"]
deny_accounts = ["student"]
"#;
        let config = SlurmConfig::load_from_str(toml).unwrap();
        let parts = config.build_partitions();
        assert_eq!(parts.len(), 1);
        assert_eq!(
            parts[0].allow_accounts,
            vec!["research".to_string(), "faculty".to_string()]
        );
        assert_eq!(parts[0].deny_accounts, vec!["student".to_string()]);
    }

    #[test]
    fn partition_preempt_mode_defaults_to_unset() {
        let cfg = SlurmConfig::load_from_str(
            "cluster_name = \"test\"\n\n[[partitions]]\nname = \"gpu\"\n",
        )
        .unwrap();
        assert_eq!(cfg.build_partitions()[0].preempt_mode, None);

        let explicit = SlurmConfig::load_from_str(
            "cluster_name = \"test\"\n\n[[partitions]]\nname = \"gpu\"\npreempt_mode = \"off\"\n",
        )
        .unwrap();
        assert_eq!(
            explicit.build_partitions()[0].preempt_mode,
            Some(crate::partition::PreemptMode::Off)
        );
    }

    #[test]
    fn config_partition_grace_time_loads() {
        let cfg = SlurmConfig::load_from_str(
            "cluster_name = \"test\"\n\n[[partitions]]\nname = \"gpu\"\ngrace_time = 600\n\n\
             [[partitions]]\nname = \"zero\"\ngrace_time = 0\n\n[[partitions]]\nname = \"unset\"\n",
        )
        .unwrap();
        let parts = cfg.build_partitions();
        assert_eq!(parts[0].grace_time, Some(600));
        assert_eq!(parts[1].grace_time, Some(0));
        assert_eq!(parts[2].grace_time, None);
    }

    #[test]
    fn partition_preempt_mode_typo_is_rejected_at_load() {
        let err = SlurmConfig::load_from_str(
            "cluster_name = \"test\"\n\n[[partitions]]\nname = \"gpu\"\npreempt_mode = \"cancle\"\n",
        )
        .unwrap_err();
        assert!(
            format!("{err}").contains("preempt_mode"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn preempt_type_defaults_to_disabled_and_accepts_off_synonym() {
        let unset = SlurmConfig::load_from_str("cluster_name = \"test\"\n").unwrap();
        assert_eq!(unset.scheduler.preempt_type, PreemptType::None);

        for value in ["none", "off"] {
            let cfg = SlurmConfig::load_from_str(&format!(
                "cluster_name = \"test\"\n\n[scheduler]\npreempt_type = \"{value}\"\n"
            ))
            .unwrap();
            assert_eq!(cfg.scheduler.preempt_type, PreemptType::None, "{value}");
        }

        let enabled = SlurmConfig::load_from_str(
            "cluster_name = \"test\"\n\n[scheduler]\npreempt_type = \"qos_priority\"\n",
        )
        .unwrap();
        assert_eq!(enabled.scheduler.preempt_type, PreemptType::QosPriority);
    }

    #[test]
    fn controller_config_defaults_for_new_fields() {
        let config = ControllerConfig::default();
        assert_eq!(config.heartbeat_timeout_secs, None);
        assert_eq!(config.max_batch_requeue, 5);
        assert_eq!(config.max_launch_backoff_secs, 300);
        assert!(config.hold_on_prolog_fail);
    }

    #[test]
    fn controller_config_parses_hold_on_prolog_fail() {
        let toml = r#"
cluster_name = "test"

[controller]
hold_on_prolog_fail = false
"#;
        let config = SlurmConfig::load_from_str(toml).unwrap();
        assert!(!config.controller.hold_on_prolog_fail);
    }

    #[test]
    fn controller_config_parses_max_batch_requeue() {
        let toml = r#"
cluster_name = "test"

[controller]
max_batch_requeue = 7
"#;
        let config = SlurmConfig::load_from_str(toml).unwrap();
        assert_eq!(config.controller.max_batch_requeue, 7);
    }

    #[test]
    fn salloc_interactive_step_defaults_off_and_parses_when_set() {
        let unset = SlurmConfig::load_from_str("cluster_name = \"test\"\n").expect("parse");
        assert!(!unset.salloc.use_interactive_step);

        let set = SlurmConfig::load_from_str(
            "cluster_name = \"test\"\n[salloc]\nuse_interactive_step = true\n",
        )
        .expect("parse");
        assert!(set.salloc.use_interactive_step);
    }

    #[test]
    fn scheduler_config_rejects_inactive_limit_below_floor() {
        let toml = r#"
cluster_name = "test"

[scheduler]
inactive_limit_secs = 20
"#;
        let err = SlurmConfig::load_from_str(toml).unwrap_err();
        assert!(
            err.to_string().contains("inactive_limit_secs"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn scheduler_config_accepts_disabled_or_ample_inactive_limit() {
        // 0 disables reaping and is always allowed.
        let off = SlurmConfig::load_from_str(
            "cluster_name = \"test\"\n[scheduler]\ninactive_limit_secs = 0\n",
        )
        .expect("0 (disabled) must be accepted");
        assert_eq!(off.scheduler.inactive_limit_secs, 0);
        // A value at the floor (2x the keepalive interval) is accepted.
        SlurmConfig::load_from_str(
            "cluster_name = \"test\"\n[scheduler]\ninactive_limit_secs = 60\n",
        )
        .expect("a value at the floor must be accepted");
    }

    #[test]
    fn preempt_victim_order_has_a_default_and_parses_a_key_list() {
        use crate::partition::VictimOrderKey::*;
        let unset = SlurmConfig::load_from_str("cluster_name = \"test\"\n").unwrap();
        assert_eq!(
            unset.scheduler.preempt_victim_order,
            [LeastWork, FewestJobs, Hash]
        );
        assert_eq!(
            SchedulerConfig::default().preempt_victim_order,
            unset.scheduler.preempt_victim_order
        );

        let parse = |value: &str| {
            SlurmConfig::load_from_str(&format!(
                "cluster_name = \"test\"\n[scheduler]\npreempt_victim_order = {value}\n"
            ))
            .unwrap()
            .scheduler
            .preempt_victim_order
        };
        assert_eq!(parse("[\"hash\", \"least_work\"]"), [Hash, LeastWork]);
        assert!(parse("[]").is_empty(), "an empty list is node-name order");
    }

    #[test]
    fn preempt_search_limits_have_defaults_and_reject_unusable_values() {
        let load = |keys: &str| {
            SlurmConfig::load_from_str(&format!("cluster_name = \"test\"\n[scheduler]\n{keys}\n"))
        };
        let limits = |s: &SchedulerConfig| {
            (
                s.preempt_search_per_job_effort,
                s.preempt_search_per_pass_ms,
                s.preempt_max_victims_per_job,
                s.preempt_max_hosts_per_job,
            )
        };
        let unset = load("").unwrap().scheduler;
        assert_eq!(limits(&unset), (150_000, 2000, 1024, 8192));
        assert_eq!(limits(&unset), limits(&SchedulerConfig::default()));

        for (keys, field) in [
            (
                "preempt_search_per_job_effort = 0",
                "preempt_search_per_job_effort",
            ),
            (
                "preempt_max_victims_per_job = 0",
                "preempt_max_victims_per_job",
            ),
            ("preempt_max_hosts_per_job = 0", "preempt_max_hosts_per_job"),
            (
                "preempt_search_per_pass_ms = 0",
                "preempt_search_per_pass_ms",
            ),
        ] {
            let error = load(keys).unwrap_err().to_string();
            assert!(error.contains(field), "{keys}: {error}");
        }
    }

    #[test]
    fn preempt_victim_order_rejects_unknown_and_repeated_keys() {
        for (value, needle) in [
            ("[\"fewest_job\"]", "fewest_job"),
            (
                "[\"hash\", \"least_work\", \"hash\"]",
                "preempt_victim_order",
            ),
        ] {
            let err = SlurmConfig::load_from_str(&format!(
                "cluster_name = \"test\"\n[scheduler]\npreempt_victim_order = {value}\n"
            ))
            .unwrap_err();
            assert!(err.to_string().contains(needle), "unexpected error: {err}");
        }
    }

    #[test]
    fn scheduler_config_defaults_inactive_limit_to_300() {
        let no_scheduler = SlurmConfig::load_from_str("cluster_name = \"test\"\n").unwrap();
        assert_eq!(no_scheduler.scheduler.inactive_limit_secs, 300);
        let other_scheduler_keys =
            SlurmConfig::load_from_str("cluster_name = \"test\"\n[scheduler]\ninterval_secs = 2\n")
                .unwrap();
        assert_eq!(other_scheduler_keys.scheduler.inactive_limit_secs, 300);
        assert_eq!(SchedulerConfig::default().inactive_limit_secs, 300);
    }

    #[test]
    fn kill_wait_defaults_to_5() {
        let parsed = SlurmConfig::load_from_str("cluster_name = \"test\"\n").unwrap();
        assert_eq!(parsed.scheduler.kill_wait_secs, 5);
        assert_eq!(SchedulerConfig::default().kill_wait_secs, 5);
    }

    #[test]
    fn timeout_kill_wait_defaults_to_30() {
        let parsed = SlurmConfig::load_from_str("cluster_name = \"test\"\n").unwrap();
        assert_eq!(parsed.scheduler.timeout_kill_wait_secs, 30);
        assert_eq!(SchedulerConfig::default().timeout_kill_wait_secs, 30);
    }

    #[test]
    fn defaults_reproduce_main_timings() {
        let scheduler = SchedulerConfig::default();
        assert_eq!(scheduler.effective_kill_wait_secs(), 5);
        assert_eq!(scheduler.effective_timeout_kill_wait_secs(), 30);
    }

    #[test]
    fn effective_kill_wait_floors_at_5() {
        let with = |kill_wait_secs| SchedulerConfig {
            kill_wait_secs,
            ..Default::default()
        };
        assert_eq!(with(0).effective_kill_wait_secs(), 5);
        assert_eq!(with(3).effective_kill_wait_secs(), 5);
        assert_eq!(with(45).effective_kill_wait_secs(), 45);
    }

    #[test]
    fn effective_timeout_kill_wait_floors_at_5() {
        let with = |timeout_kill_wait_secs| SchedulerConfig {
            timeout_kill_wait_secs,
            ..Default::default()
        };
        assert_eq!(with(0).effective_timeout_kill_wait_secs(), 5);
        assert_eq!(with(3).effective_timeout_kill_wait_secs(), 5);
        assert_eq!(with(45).effective_timeout_kill_wait_secs(), 45);
    }

    #[test]
    fn kill_wait_above_max_is_rejected() {
        let toml = format!(
            "cluster_name = \"test\"\n[scheduler]\nkill_wait_secs = {}\n",
            MAX_KILL_WAIT_SECS + 1
        );
        let err = SlurmConfig::load_from_str(&toml).unwrap_err();
        assert!(
            err.to_string().contains("scheduler.kill_wait_secs"),
            "unexpected error: {err}"
        );
        let at_max = format!(
            "cluster_name = \"test\"\n[scheduler]\nkill_wait_secs = {MAX_KILL_WAIT_SECS}\n"
        );
        SlurmConfig::load_from_str(&at_max).expect("the maximum must be accepted");
    }

    #[test]
    fn timeout_kill_wait_above_max_is_rejected() {
        let toml = format!(
            "cluster_name = \"test\"\n[scheduler]\ntimeout_kill_wait_secs = {}\n",
            MAX_KILL_WAIT_SECS + 1
        );
        let err = SlurmConfig::load_from_str(&toml).unwrap_err();
        assert!(
            err.to_string().contains("scheduler.timeout_kill_wait_secs"),
            "unexpected error: {err}"
        );
        let at_max = format!(
            "cluster_name = \"test\"\n[scheduler]\ntimeout_kill_wait_secs = {MAX_KILL_WAIT_SECS}\n"
        );
        SlurmConfig::load_from_str(&at_max).expect("the maximum must be accepted");
    }

    /// What a [`config_with_waits`] fixture's 1 s epilog timeout adds to the
    /// floor: the timeout, two 5 s kill graces, and the 1 s stderr drain.
    const FIXTURE_EPILOG_SECS: u32 = 12;

    fn config_with_waits(
        kill_wait_secs: u32,
        timeout_kill_wait_secs: u32,
        cleanup_timeout_secs: u32,
        complete_wait_secs: u32,
    ) -> SlurmConfig {
        SlurmConfig::load_from_str(&format!(
            "cluster_name = \"test\"\n\
             [scheduler]\n\
             kill_wait_secs = {kill_wait_secs}\n\
             timeout_kill_wait_secs = {timeout_kill_wait_secs}\n\
             complete_wait_secs = {complete_wait_secs}\n\
             [cgroup]\n\
             cleanup_timeout_secs = {cleanup_timeout_secs}\n\
             [hooks]\n\
             epilog_timeout_secs = 1\n"
        ))
        .expect("fixture config must load")
    }

    #[test]
    fn complete_wait_too_short_flags_a_wait_not_above_kill_wait_plus_cleanup() {
        let epilog = FIXTURE_EPILOG_SECS + SIBLING_KILL_MARGIN_SECS;
        assert!(config_with_waits(30, 0, 0, 30 + epilog).complete_wait_too_short());
        assert!(!config_with_waits(30, 0, 0, 31 + epilog).complete_wait_too_short());
        assert!(config_with_waits(30, 0, 60, 90 + epilog).complete_wait_too_short());
        assert!(!config_with_waits(30, 0, 60, 91 + epilog).complete_wait_too_short());
        // The effective floor of 5 applies, so a configured 0 still counts as 5.
        assert!(config_with_waits(0, 0, 0, 5 + epilog).complete_wait_too_short());
        assert!(!config_with_waits(0, 0, 0, 6 + epilog).complete_wait_too_short());
    }

    #[test]
    fn complete_wait_too_short_uses_the_larger_kill_wait() {
        let epilog = FIXTURE_EPILOG_SECS + SIBLING_KILL_MARGIN_SECS;
        assert!(config_with_waits(5, 40, 0, 35 + epilog).complete_wait_too_short());
        assert!(!config_with_waits(5, 40, 0, 41 + epilog).complete_wait_too_short());
        assert!(config_with_waits(40, 5, 0, 35 + epilog).complete_wait_too_short());
    }

    #[test]
    fn complete_wait_too_short_counts_the_cgroup_cleanup_timeout() {
        // A kill wait of 270 alone fits under 300, but a SIGKILLed job with a
        // 35 s teardown does not. The floor is 270 + 5 + cleanup + 12.
        assert!(config_with_waits(5, 270, 35, 300).complete_wait_too_short());
        assert!(!config_with_waits(5, 270, 12, 300).complete_wait_too_short());
        assert!(config_with_waits(5, 270, 13, 300).complete_wait_too_short());
        assert!(!config_with_waits(5, 270, 0, 300).complete_wait_too_short());
    }

    #[test]
    fn the_fixture_epilog_term_matches_the_hook_ceiling() {
        let ceiling = crate::hooks::bounded_hook_ceiling(Duration::from_secs(1));
        assert_eq!(ceiling, Duration::from_secs(FIXTURE_EPILOG_SECS.into()));
    }

    #[test]
    fn the_default_complete_wait_covers_the_default_kill_cleanup_and_epilog() {
        let defaults = SlurmConfig::load_from_str("cluster_name = \"test\"\n").unwrap();
        // 30 s timeout kill wait, 5 s sibling margin, 60 s cleanup, 120 s epilog plus its 11 s kill sequence.
        assert_eq!(defaults.complete_wait_floor_secs(), 226);
        assert_eq!(defaults.scheduler.complete_wait_secs, 300);
        assert!(!defaults.complete_wait_too_short());
    }

    #[test]
    fn complete_wait_floor_counts_the_epilog_timeout() {
        let toml = "cluster_name = \"test\"\n\
                    [hooks]\nepilog_timeout_secs = 250\n";
        let config = SlurmConfig::load_from_str(toml).unwrap();
        assert_eq!(config.complete_wait_floor_secs(), 30 + 5 + 60 + 261);
        assert!(config.complete_wait_too_short());
    }

    #[test]
    fn complete_wait_floor_counts_cleanup_even_with_cgroups_disabled() {
        let toml = "cluster_name = \"test\"\n\
                    [scheduler]\nkill_wait_secs = 30\ncomplete_wait_secs = 90\n\
                    [cgroup]\nenabled = false\ncleanup_timeout_secs = 60\n\
                    [hooks]\nepilog_timeout_secs = 1\n";
        let config = SlurmConfig::load_from_str(toml).unwrap();
        assert_eq!(config.complete_wait_floor_secs(), 95 + FIXTURE_EPILOG_SECS);
        assert!(config.complete_wait_too_short());
    }

    #[test]
    fn complete_wait_too_short_does_not_overflow_on_extreme_waits() {
        let config = config_with_waits(MAX_KILL_WAIT_SECS, MAX_KILL_WAIT_SECS, u32::MAX, u32::MAX);
        assert!(config.complete_wait_too_short());
    }

    #[test]
    fn complete_wait_not_above_kill_wait_plus_cleanup_still_loads() {
        let toml = "cluster_name = \"test\"\n[scheduler]\ncomplete_wait_secs = 30\n";
        let parsed = SlurmConfig::load_from_str(toml).expect("a legacy config must still load");
        assert!(parsed.complete_wait_too_short());
    }

    #[test]
    fn controller_config_rejects_zero_max_batch_requeue() {
        let toml = r#"
cluster_name = "test"

[controller]
max_batch_requeue = 0
"#;
        let err = SlurmConfig::load_from_str(toml).unwrap_err();
        assert!(
            err.to_string().contains("max_batch_requeue"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn controller_config_rejects_zero_first_job_id() {
        let toml = "cluster_name = \"test\"\n[controller]\nfirst_job_id = 0\n";
        let err = SlurmConfig::load_from_str(toml).unwrap_err();
        assert!(
            err.to_string().contains("first_job_id"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn auth_required_without_jwt_key_is_refused() {
        // `required` with no signing key would fall back to a public constant that anyone can forge
        // an admin identity against — strictly worse than the default. Startup must refuse it.
        let toml = r#"
cluster_name = "test"

[auth]
plugin = "jwt"
mode = "required"
"#;
        let err = SlurmConfig::load_from_str(toml).unwrap_err();
        assert!(
            err.to_string().contains("jwt_key"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn auth_required_with_empty_jwt_key_is_refused() {
        let toml = r#"
cluster_name = "test"

[auth]
plugin = "jwt"
mode = "required"
jwt_key = ""
"#;
        let err = SlurmConfig::load_from_str(toml).unwrap_err();
        assert!(
            err.to_string().contains("jwt_key"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn auth_required_with_jwt_key_is_accepted() {
        let toml = r#"
cluster_name = "test"

[auth]
plugin = "jwt"
mode = "required"
jwt_key = "a-real-secret"
"#;
        let config = SlurmConfig::load_from_str(toml).expect("required + a key must be accepted");
        assert_eq!(config.auth.mode, AuthMode::Required);
        assert_eq!(config.auth.jwt_key.as_deref(), Some("a-real-secret"));
    }

    #[test]
    fn auth_plugin_spur_is_accepted_without_jwt_key() {
        let toml = r#"
cluster_name = "test"

[auth]
plugin = "spur"
mode = "required"
"#;
        let config = SlurmConfig::load_from_str(toml).expect("native plugin does not use jwt_key");
        assert_eq!(config.auth.plugin, "spur");
        assert_eq!(config.auth.mode, AuthMode::Required);
    }

    #[test]
    fn native_required_rest_on_non_loopback_is_refused() {
        let err = SlurmConfig::load_from_str(
            r#"
cluster_name = "test"

[auth]
plugin = "spur"
mode = "required"

[rest_api]
enabled = true
"#,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("rest_addr") || err.to_string().contains("non-loopback"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn native_required_rest_non_loopback_allowed_with_override() {
        let config = SlurmConfig::load_from_str(
            r#"
cluster_name = "test"

[auth]
plugin = "spur"
mode = "required"

[rest_api]
enabled = true
allow_non_loopback = true
"#,
        )
        .expect("explicit override must start");
        assert!(config.rest_api.allow_non_loopback);
    }

    #[test]
    fn native_required_rest_on_loopback_is_accepted() {
        let config = SlurmConfig::load_from_str(
            r#"
cluster_name = "test"

[controller]
rest_addr = "127.0.0.1:6820"

[auth]
plugin = "spur"
mode = "required"

[rest_api]
enabled = true
"#,
        )
        .expect("loopback REST is allowed without override");
        assert!(!config.rest_api.allow_non_loopback);
    }

    #[test]
    fn auth_plugin_unknown_is_refused() {
        let err = SlurmConfig::load_from_str(
            "cluster_name = \"test\"\n[auth]\nplugin = \"not-a-plugin\"\n",
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("auth.plugin"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn auth_permissive_without_jwt_key_is_accepted() {
        // Only `required` is refused key-less; permissive must still come up so a cluster can adopt
        // authentication incrementally.
        let toml = r#"
cluster_name = "test"

[auth]
plugin = "jwt"
mode = "permissive"
"#;
        let config = SlurmConfig::load_from_str(toml).expect("permissive must not require a key");
        assert_eq!(config.auth.mode, AuthMode::Permissive);
    }

    #[test]
    fn private_data_defaults_to_everything_visible() {
        let config =
            SlurmConfig::load_from_str("cluster_name = \"test\"\n[auth]\nplugin = \"jwt\"\n")
                .unwrap();
        assert!(config.auth.private_data.is_empty());
        assert!(!config.auth.jobs_private());
        assert!(!config.auth.usage_private());
    }

    #[test]
    fn private_data_parses_jobs_and_usage() {
        let config = SlurmConfig::load_from_str(
            "cluster_name = \"test\"\n[auth]\nplugin = \"jwt\"\nprivate_data = [\"jobs\", \"usage\"]\n",
        )
        .unwrap();
        assert!(config.auth.jobs_private());
        assert!(config.auth.usage_private());
        assert!(!config.auth.users_private());
        assert!(!config.auth.accounts_private());
        assert!(!config.auth.reservations_private());
    }

    #[test]
    fn private_data_parses_users_accounts_and_reservations() {
        let config = SlurmConfig::load_from_str(
            "cluster_name = \"test\"\n[auth]\nplugin = \"jwt\"\n\
             private_data = [\"users\", \"accounts\", \"reservations\"]\n",
        )
        .unwrap();
        assert!(config.auth.users_private());
        assert!(config.auth.accounts_private());
        assert!(config.auth.reservations_private());
        assert!(!config.auth.jobs_private());
        assert!(!config.auth.usage_private());
        config.auth.check_private_data().unwrap();
    }

    #[test]
    fn private_data_parses_an_unknown_category_but_the_controller_check_rejects_it() {
        let config = SlurmConfig::load_from_str(
            "cluster_name = \"test\"\n[auth]\nplugin = \"jwt\"\nprivate_data = [\"jobs\", \"nodes\"]\n",
        )
        .expect("agents and the CLI must still load a conf naming a newer category");
        assert!(config.auth.jobs_private());

        let err = config.auth.check_private_data().unwrap_err();
        assert!(
            matches!(&err, ConfigError::InvalidValue { field, value }
                if field == "auth.private_data" && value.contains("\"nodes\"")),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn private_data_check_accepts_supported_categories() {
        let config = SlurmConfig::load_from_str(
            "cluster_name = \"test\"\n[auth]\nplugin = \"jwt\"\n\
             private_data = [\"jobs\", \"usage\", \"users\", \"accounts\", \"reservations\"]\n",
        )
        .unwrap();
        config.auth.check_private_data().unwrap();
    }

    #[test]
    fn private_data_warns_unless_credentials_are_required() {
        let auth = |body: &str| {
            SlurmConfig::load_from_str(&format!("cluster_name = \"test\"\n[auth]\n{body}"))
                .unwrap()
                .auth
        };
        assert!(auth("plugin = \"jwt\"\nprivate_data = [\"jobs\"]\n")
            .private_data_warning()
            .is_some());
        assert!(
            auth("plugin = \"jwt\"\nmode = \"disabled\"\nprivate_data = [\"usage\"]\n")
                .private_data_warning()
                .is_some()
        );
        assert!(auth(
            "plugin = \"jwt\"\njwt_key = \"k\"\nmode = \"required\"\nprivate_data = [\"jobs\"]\n"
        )
        .private_data_warning()
        .is_none());
        assert!(auth("plugin = \"jwt\"\n").private_data_warning().is_none());
    }

    #[test]
    fn controller_config_parses_max_launch_backoff_secs() {
        let toml = r#"
cluster_name = "test"

[controller]
max_launch_backoff_secs = 90
"#;
        let config = SlurmConfig::load_from_str(toml).unwrap();
        assert_eq!(config.controller.max_launch_backoff_secs, 90);
    }

    #[test]
    fn idle_fill_scheduler_defaults_are_off_and_bounded() {
        let toml = r#"
cluster_name = "test"
"#;
        let config = SlurmConfig::load_from_str(toml).unwrap();
        assert!(!config.scheduler.idle_fill_enabled);
        assert_eq!(config.scheduler.idle_fill_exempt_secs, 60);
    }

    #[test]
    fn idle_fill_scheduler_settings_parse() {
        let toml = r#"
cluster_name = "test"

[scheduler]
idle_fill_enabled = true
idle_fill_exempt_secs = 120
"#;
        let config = SlurmConfig::load_from_str(toml).unwrap();
        assert!(config.scheduler.idle_fill_enabled);
        assert_eq!(config.scheduler.idle_fill_exempt_secs, 120);
    }

    #[test]
    fn idle_fill_borrow_ceilings_default_to_unbounded() {
        let config = SlurmConfig::load_from_str("cluster_name = \"test\"").unwrap();
        assert_eq!(config.scheduler.idle_fill_max_borrow_factor, 0.0);
        assert_eq!(config.scheduler.idle_fill_max_cluster_fraction, 0.0);
    }

    #[test]
    fn idle_fill_borrow_ceilings_parse() {
        let toml = r#"
cluster_name = "test"

[scheduler]
idle_fill_enabled = true
idle_fill_max_borrow_factor = 2.0
idle_fill_max_cluster_fraction = 0.25
"#;
        let config = SlurmConfig::load_from_str(toml).unwrap();
        assert_eq!(config.scheduler.idle_fill_max_borrow_factor, 2.0);
        assert_eq!(config.scheduler.idle_fill_max_cluster_fraction, 0.25);
    }

    #[test]
    fn controller_config_rejects_out_of_range_max_launch_backoff_secs() {
        // Past this bound the computed hold instant overflows and panics the
        // controller, so it must be refused at load rather than at first use.
        let toml = format!(
            r#"
cluster_name = "test"

[controller]
max_launch_backoff_secs = {}
"#,
            MAX_LAUNCH_BACKOFF_SECS + 1
        );
        let err = SlurmConfig::load_from_str(&toml).unwrap_err();
        assert!(
            err.to_string().contains("max_launch_backoff_secs"),
            "unexpected error: {err}"
        );

        let ok = format!(
            r#"
cluster_name = "test"

[controller]
max_launch_backoff_secs = {MAX_LAUNCH_BACKOFF_SECS}
"#
        );
        assert_eq!(
            SlurmConfig::load_from_str(&ok)
                .unwrap()
                .controller
                .max_launch_backoff_secs,
            MAX_LAUNCH_BACKOFF_SECS,
            "the bound itself must be accepted"
        );
    }

    #[test]
    fn controller_config_rejects_zero_max_launch_backoff_secs() {
        // Zero would clamp every hold to zero and restore the retry storm.
        let toml = r#"
cluster_name = "test"

[controller]
max_launch_backoff_secs = 0
"#;
        let err = SlurmConfig::load_from_str(toml).unwrap_err();
        assert!(
            err.to_string().contains("max_launch_backoff_secs"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn controller_config_rejects_out_of_range_terminal_job_retention_secs() {
        // Beyond the guardrail, load must reject up front rather than silently
        // retaining terminal jobs long enough to defeat the memory bound.
        let toml = format!(
            r#"
cluster_name = "test"

[controller]
terminal_job_retention_secs = {}
"#,
            MAX_TERMINAL_JOB_RETENTION_SECS + 1
        );
        let err = SlurmConfig::load_from_str(&toml).unwrap_err();
        assert!(
            err.to_string().contains("terminal_job_retention_secs"),
            "unexpected error: {err}"
        );

        let ok = format!(
            r#"
cluster_name = "test"

[controller]
terminal_job_retention_secs = {MAX_TERMINAL_JOB_RETENTION_SECS}
"#
        );
        assert_eq!(
            SlurmConfig::load_from_str(&ok)
                .unwrap()
                .controller
                .terminal_job_retention_secs,
            MAX_TERMINAL_JOB_RETENTION_SECS,
            "the bound itself must be accepted"
        );
    }

    #[test]
    fn controller_config_rejects_out_of_range_agent_channel_timeouts() {
        for field in [
            "agent_connect_timeout_secs",
            "agent_keepalive_interval_secs",
            "agent_keepalive_timeout_secs",
        ] {
            let toml = format!(
                "cluster_name = \"test\"\n\n[controller]\n{field} = {}\n",
                MAX_AGENT_CHANNEL_TIMEOUT_SECS + 1
            );
            let err = SlurmConfig::load_from_str(&toml).unwrap_err();
            assert!(
                err.to_string().contains(field),
                "{field} past the ceiling must be rejected, got: {err}"
            );
        }
    }

    #[test]
    fn controller_config_rejects_a_zero_keepalive_timeout_while_keepalive_is_on() {
        let toml = r#"
cluster_name = "test"

[controller]
agent_keepalive_interval_secs = 10
agent_keepalive_timeout_secs = 0
"#;
        let err = SlurmConfig::load_from_str(toml).unwrap_err();
        assert!(
            err.to_string().contains("agent_keepalive_timeout_secs"),
            "a zero ping timeout marks every ping overdue; it must be rejected: {err}"
        );

        // Harmless once keepalive itself is off.
        let ok = r#"
cluster_name = "test"

[controller]
agent_keepalive_interval_secs = 0
agent_keepalive_timeout_secs = 0
"#;
        assert!(SlurmConfig::load_from_str(ok).is_ok());
    }

    #[test]
    fn spurd_config_rejects_out_of_range_channel_timeouts() {
        for field in [
            "controller_connect_timeout_secs",
            "controller_keepalive_interval_secs",
            "controller_keepalive_timeout_secs",
        ] {
            let toml = format!(
                "cluster_name = \"test\"\n\n[spurd]\n{field} = {}\n",
                MAX_AGENT_CHANNEL_TIMEOUT_SECS + 1
            );
            let err = SlurmConfig::load_from_str(&toml).unwrap_err();
            assert!(
                err.to_string().contains(field),
                "{field} past the ceiling must be rejected, got: {err}"
            );
        }
        // The bound itself must be accepted, for all three fields.
        let ok = format!(
            "cluster_name = \"test\"\n\n[spurd]\ncontroller_connect_timeout_secs = {max}\ncontroller_keepalive_interval_secs = {max}\ncontroller_keepalive_timeout_secs = {max}\n",
            max = MAX_AGENT_CHANNEL_TIMEOUT_SECS
        );
        assert!(SlurmConfig::load_from_str(&ok).is_ok());
    }

    #[test]
    fn spurd_config_rejects_a_zero_keepalive_timeout_while_keepalive_is_on() {
        let toml = r#"
cluster_name = "test"

[spurd]
controller_keepalive_interval_secs = 10
controller_keepalive_timeout_secs = 0
"#;
        let err = SlurmConfig::load_from_str(toml).unwrap_err();
        assert!(
            err.to_string()
                .contains("controller_keepalive_timeout_secs"),
            "a zero ping timeout marks every ping overdue; it must be rejected: {err}"
        );

        // Harmless once keepalive itself is off.
        let ok = r#"
cluster_name = "test"

[spurd]
controller_keepalive_interval_secs = 0
controller_keepalive_timeout_secs = 0
"#;
        assert!(SlurmConfig::load_from_str(ok).is_ok());
    }

    #[test]
    fn spurd_config_rejects_out_of_range_rpc_timeout_and_cooldown() {
        for field in [
            "controller_rpc_timeout_secs",
            "controller_failover_cooldown_secs",
        ] {
            let toml = format!(
                "cluster_name = \"test\"\n\n[spurd]\n{field} = {}\n",
                MAX_LAUNCH_BACKOFF_SECS + 1
            );
            let err = SlurmConfig::load_from_str(&toml).unwrap_err();
            assert!(
                err.to_string().contains(field),
                "{field} past the ceiling must be rejected, got: {err}"
            );
        }
    }

    #[test]
    fn spurd_config_rejects_a_zero_controller_rpc_timeout() {
        // Unlike dispatch_reject_cooldown_secs, 0 is not a valid "disable" value here: it would
        // make every controller RPC fail instantly rather than bounding a hang.
        let toml = r#"
cluster_name = "test"

[spurd]
controller_rpc_timeout_secs = 0
"#;
        let err = SlurmConfig::load_from_str(toml).unwrap_err();
        assert!(
            err.to_string().contains("controller_rpc_timeout_secs"),
            "a zero RPC timeout must be rejected: {err}"
        );
    }

    #[test]
    fn spurd_config_rejects_out_of_range_native_mint_timeout() {
        let toml = format!(
            "cluster_name = \"test\"\n\n[spurd]\nnative_mint_timeout_secs = {}\n",
            MAX_NATIVE_MINT_TIMEOUT_SECS + 1
        );
        let err = SlurmConfig::load_from_str(&toml).unwrap_err();
        assert!(
            err.to_string().contains("native_mint_timeout_secs"),
            "a mint timeout past its (tighter, fast-IPC) ceiling must be rejected: {err}"
        );

        let ok = format!(
            "cluster_name = \"test\"\n\n[spurd]\nnative_mint_timeout_secs = {MAX_NATIVE_MINT_TIMEOUT_SECS}\n"
        );
        assert!(SlurmConfig::load_from_str(&ok).is_ok());
    }

    #[test]
    fn spurd_config_rejects_a_zero_native_mint_timeout() {
        let toml = r#"
cluster_name = "test"

[spurd]
native_mint_timeout_secs = 0
"#;
        let err = SlurmConfig::load_from_str(toml).unwrap_err();
        assert!(
            err.to_string().contains("native_mint_timeout_secs"),
            "a zero mint timeout means every call fails before dialing; must be rejected: {err}"
        );
    }

    #[test]
    fn spurd_config_defaults_match_todays_hardcoded_values() {
        // No [spurd] section at all: the cluster admin never opted in, so every field must
        // fall back to its serde default rather than fail to load or zero out.
        let cfg = SlurmConfig::load_from_str("cluster_name = \"test\"\n").unwrap();
        // A deployed config with no [spurd] section must fall back to exactly these
        // values (2/10/5/10/60/5): the keepalive ack timeout matches the operator and
        // leader-forwarding channels' own 5s default, since both of those already rely
        // on it as their live stuck-peer detector.
        assert_eq!(cfg.spurd.controller_connect_timeout_secs, 2);
        assert_eq!(cfg.spurd.controller_keepalive_interval_secs, 10);
        assert_eq!(cfg.spurd.controller_keepalive_timeout_secs, 5);
        assert_eq!(cfg.spurd.controller_rpc_timeout_secs, 10);
        assert_eq!(cfg.spurd.controller_failover_cooldown_secs, 60);
        assert_eq!(cfg.spurd.native_mint_timeout_secs, 5);
    }

    #[test]
    fn controller_config_rejects_out_of_range_dispatch_reject_cooldown_secs() {
        // Past this bound load must reject rather than accept an unbounded
        // dispatch cooldown. Zero is valid (disables the cooldown).
        let toml = format!(
            r#"
cluster_name = "test"

[controller]
dispatch_reject_cooldown_secs = {}
"#,
            MAX_LAUNCH_BACKOFF_SECS + 1
        );
        let err = SlurmConfig::load_from_str(&toml).unwrap_err();
        assert!(
            err.to_string().contains("dispatch_reject_cooldown_secs"),
            "unexpected error: {err}"
        );

        let ok = r#"
cluster_name = "test"

[controller]
dispatch_reject_cooldown_secs = 0
"#;
        assert_eq!(
            SlurmConfig::load_from_str(ok)
                .unwrap()
                .controller
                .dispatch_reject_cooldown_secs,
            0,
            "zero (disabled) must be accepted"
        );
    }

    #[test]
    fn controller_config_parses_heartbeat_timeout() {
        let toml = r#"
cluster_name = "test"

[controller]
heartbeat_timeout_secs = 120
"#;
        let config = SlurmConfig::load_from_str(toml).unwrap();
        assert_eq!(config.controller.heartbeat_timeout_secs, Some(120));
    }

    #[test]
    fn controller_config_health_tick_defaults_and_parses() {
        let config = SlurmConfig::load_from_str("cluster_name = \"test\"\n").unwrap();
        assert_eq!(config.controller.health_tick_secs, 30);

        let config = SlurmConfig::load_from_str(
            "cluster_name = \"test\"\n[controller]\nhealth_tick_secs = 5\n",
        )
        .unwrap();
        assert_eq!(config.controller.health_tick_secs, 5);
    }

    #[test]
    fn controller_config_max_stale_node_fraction_defaults_and_parses() {
        let config = SlurmConfig::load_from_str("cluster_name = \"test\"\n").unwrap();
        assert_eq!(config.controller.max_stale_node_fraction, 0.5);

        let config = SlurmConfig::load_from_str(
            "cluster_name = \"test\"\n[controller]\nmax_stale_node_fraction = 1.0\n",
        )
        .unwrap();
        assert_eq!(config.controller.max_stale_node_fraction, 1.0);
    }

    #[test]
    fn controller_config_rejects_an_out_of_range_max_stale_node_fraction() {
        for bad in ["0.0", "-0.5", "1.5", "nan"] {
            let err = SlurmConfig::load_from_str(&format!(
                "cluster_name = \"test\"\n[controller]\nmax_stale_node_fraction = {bad}\n"
            ))
            .unwrap_err();
            assert!(
                err.to_string()
                    .contains("controller.max_stale_node_fraction"),
                "{bad}: unexpected error: {err}"
            );
        }
    }

    #[test]
    fn controller_config_rejects_a_zero_health_tick() {
        let err = SlurmConfig::load_from_str(
            "cluster_name = \"test\"\n[controller]\nhealth_tick_secs = 0\n",
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("controller.health_tick_secs"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn controller_config_rejects_a_zero_heartbeat_timeout() {
        let err = SlurmConfig::load_from_str(
            "cluster_name = \"test\"\n[controller]\nheartbeat_timeout_secs = 0\n",
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("controller.heartbeat_timeout_secs"),
            "unexpected error: {err}"
        );

        // Absent stays absent: only an explicit 0 is rejected.
        let config = SlurmConfig::load_from_str("cluster_name = \"test\"\n").unwrap();
        assert_eq!(config.controller.heartbeat_timeout_secs, None);
    }

    #[test]
    fn a_config_predating_the_health_tick_field_still_loads() {
        // Upgrade contract: neither zero-guard may fire on a deployed config
        // written before these fields existed, or the controller won't restart.
        let config = SlurmConfig::load_from_str(
            r#"
cluster_name = "legacy"

[controller]
listen_addr = "0.0.0.0:6817"
raft_listen_addr = "0.0.0.0:6821"
node_id = 1
peers = ["10.0.0.2:6821", "10.0.0.3:6821"]
max_batch_requeue = 5
"#,
        )
        .expect("a pre-upgrade config must still validate");
        assert_eq!(config.controller.health_tick_secs, 30);
        assert_eq!(config.controller.heartbeat_timeout_secs, None);
        assert_eq!(config.controller.max_stale_node_fraction, 0.5);
    }

    #[test]
    fn controller_config_absent_fields_are_none() {
        let toml = r#"
cluster_name = "test"

[controller]
listen_addr = "[::]:6817"
"#;
        let config = SlurmConfig::load_from_str(toml).unwrap();
        assert_eq!(config.controller.heartbeat_timeout_secs, None);
    }

    #[test]
    fn controller_config_defaults_shutdown_grace_secs() {
        let config = ControllerConfig::default();
        assert_eq!(config.shutdown_grace_secs, 10);
    }

    #[test]
    fn controller_config_parses_shutdown_grace_secs() {
        let toml = r#"
cluster_name = "test"

[controller]
shutdown_grace_secs = 30
"#;
        let config = SlurmConfig::load_from_str(toml).unwrap();
        assert_eq!(config.controller.shutdown_grace_secs, 30);
    }

    #[test]
    fn controller_config_accepts_zero_shutdown_grace_secs() {
        let toml = r#"
cluster_name = "test"

[controller]
shutdown_grace_secs = 0
"#;
        assert_eq!(
            SlurmConfig::load_from_str(toml)
                .unwrap()
                .controller
                .shutdown_grace_secs,
            0,
            "zero (unbounded wait) must be accepted"
        );
    }

    #[test]
    fn controller_config_rejects_out_of_range_shutdown_grace_secs() {
        let toml = format!(
            r#"
cluster_name = "test"

[controller]
shutdown_grace_secs = {}
"#,
            MAX_LAUNCH_BACKOFF_SECS + 1
        );
        let err = SlurmConfig::load_from_str(&toml).unwrap_err();
        assert!(
            err.to_string().contains("shutdown_grace_secs"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn heartbeat_timeout_falls_back_to_its_default() {
        assert_eq!(
            ControllerConfig::default().effective_heartbeat_timeout_secs(),
            DEFAULT_HEARTBEAT_TIMEOUT_SECS
        );
        let set = ControllerConfig {
            heartbeat_timeout_secs: Some(120),
            ..Default::default()
        };
        assert_eq!(set.effective_heartbeat_timeout_secs(), 120);
    }

    #[test]
    fn default_shutdown_grace_leaves_room_before_the_heartbeat_timeout() {
        assert_eq!(ControllerConfig::default().shutdown_grace_warning(), None);
    }

    #[test]
    fn shutdown_grace_warns_once_a_drain_can_outlast_every_heartbeat() {
        let limit = DEFAULT_HEARTBEAT_TIMEOUT_SECS - HEARTBEAT_INTERVAL_SECS - SHUTDOWN_FLUSH_SECS;
        let at_limit = ControllerConfig {
            shutdown_grace_secs: limit,
            ..Default::default()
        };
        assert!(at_limit.shutdown_grace_warning().is_some());
        let below = ControllerConfig {
            shutdown_grace_secs: limit - 1,
            ..Default::default()
        };
        assert_eq!(below.shutdown_grace_warning(), None);
    }

    #[test]
    fn shutdown_grace_warning_follows_the_configured_heartbeat_timeout() {
        let short = ControllerConfig {
            heartbeat_timeout_secs: Some(30),
            ..Default::default()
        };
        assert!(
            short.shutdown_grace_warning().is_some(),
            "a 30s timeout leaves no room even for the default grace"
        );
    }

    #[test]
    fn unbounded_shutdown_grace_warns() {
        let unbounded = ControllerConfig {
            shutdown_grace_secs: 0,
            ..Default::default()
        };
        assert!(unbounded.shutdown_grace_warning().is_some());
    }

    #[test]
    fn rlimits_default_is_unlimited() {
        let cfg = RlimitsConfig::default();
        assert_eq!(cfg.memlock_limit().unwrap(), MemlockLimit::Unlimited);
    }

    #[test]
    fn rlimits_parses_unlimited() {
        let cfg = RlimitsConfig {
            memlock: "unlimited".into(),
        };
        assert_eq!(cfg.memlock_limit().unwrap(), MemlockLimit::Unlimited);
    }

    #[test]
    fn rlimits_parses_inherit() {
        let cfg = RlimitsConfig {
            memlock: "inherit".into(),
        };
        assert_eq!(cfg.memlock_limit().unwrap(), MemlockLimit::Inherit);
    }

    #[test]
    fn rlimits_parses_bytes() {
        let cfg = RlimitsConfig {
            memlock: "1048576".into(),
        };
        assert_eq!(cfg.memlock_limit().unwrap(), MemlockLimit::Bytes(1048576));
    }

    #[test]
    fn rlimits_invalid_errors() {
        let cfg = RlimitsConfig {
            memlock: "bogus".into(),
        };
        assert!(cfg.memlock_limit().is_err());
    }

    #[test]
    fn rlimits_zero_treated_as_unlimited() {
        let cfg = RlimitsConfig {
            memlock: "0".into(),
        };
        assert_eq!(cfg.memlock_limit().unwrap(), MemlockLimit::Unlimited);
    }

    #[test]
    fn rlimits_from_toml_default() {
        let toml = r#"
cluster_name = "test"
"#;
        let config = SlurmConfig::load_from_str(toml).unwrap();
        assert_eq!(
            config.rlimits.memlock_limit().unwrap(),
            MemlockLimit::Unlimited
        );
    }

    #[test]
    fn rlimits_from_toml_explicit() {
        let toml = r#"
cluster_name = "test"

[rlimits]
memlock = "inherit"
"#;
        let config = SlurmConfig::load_from_str(toml).unwrap();
        assert_eq!(
            config.rlimits.memlock_limit().unwrap(),
            MemlockLimit::Inherit
        );
    }

    #[test]
    fn billing_weights_default_is_one_to_one() {
        let w = BillingWeights::default();
        assert_eq!(w.cpu, 1.0);
        assert_eq!(w.gpu, 1.0);
    }

    #[test]
    fn billing_weights_parse_gpu_only() {
        let w = BillingWeights::parse("CPU=0.0,GRES/gpu=1.0");
        assert_eq!(w.cpu, 0.0);
        assert_eq!(w.gpu, 1.0);
    }

    #[test]
    fn billing_weights_parse_mixed() {
        let w = BillingWeights::parse("CPU=0.5, GRES/gpu=2.0");
        assert_eq!(w.cpu, 0.5);
        assert_eq!(w.gpu, 2.0);
    }

    #[test]
    fn billing_weights_parse_empty_is_default() {
        let w = BillingWeights::parse("");
        assert_eq!(w.cpu, 1.0);
        assert_eq!(w.gpu, 1.0);
    }

    #[test]
    fn billing_weights_parse_case_insensitive() {
        let w = BillingWeights::parse("cpu=0.0,gres/GPU=3.0");
        assert_eq!(w.cpu, 0.0);
        assert_eq!(w.gpu, 3.0);
    }

    #[test]
    fn billing_weights_parse_ignores_unknown_keys() {
        let w = BillingWeights::parse("CPU=0.0,Mem=0.5,GRES/gpu=1.0,GRES/nic=2.0");
        assert_eq!(w.cpu, 0.0);
        assert_eq!(w.gpu, 1.0);
    }

    #[test]
    fn billing_weights_parse_clamps_negative_to_zero() {
        let w = BillingWeights::parse("CPU=-5.0,GRES/gpu=-1.0");
        assert_eq!(w.cpu, 0.0);
        assert_eq!(w.gpu, 0.0);
    }

    #[test]
    fn billing_weights_bill_applies_weights() {
        let w = BillingWeights::parse("CPU=0.0,GRES/gpu=1.0");
        assert_eq!(w.bill(20_390_400, 691_200), 691_200.0);
        assert_eq!(w.bill(172_800, 691_200), 691_200.0);
    }

    #[test]
    fn billing_weights_bill_default_sums_cpu_gpu_only() {
        let w = BillingWeights::default();
        assert_eq!(w.bill(100, 200), 300.0);
    }

    #[test]
    fn scheduler_config_billing_weights_accessor() {
        let toml = r#"
cluster_name = "test"

[scheduler]
tres_billing_weights = "CPU=0.0,GRES/gpu=1.0"
"#;
        let config = SlurmConfig::load_from_str(toml).unwrap();
        let w = config.scheduler.billing_weights();
        assert_eq!(w.cpu, 0.0);
        assert_eq!(w.gpu, 1.0);
    }

    #[test]
    fn usage_reset_period_default_is_none() {
        let toml = r#"cluster_name = "test""#;
        let config = SlurmConfig::load_from_str(toml).unwrap();
        assert_eq!(config.scheduler.usage_reset_period, UsageResetPeriod::None);
    }

    #[test]
    fn usage_reset_period_parses_all_variants() {
        for (input, expected) in [
            ("daily", UsageResetPeriod::Daily),
            ("weekly", UsageResetPeriod::Weekly),
            ("monthly", UsageResetPeriod::Monthly),
            ("quarterly", UsageResetPeriod::Quarterly),
            ("yearly", UsageResetPeriod::Yearly),
            ("MONTHLY", UsageResetPeriod::Monthly),
            ("none", UsageResetPeriod::None),
        ] {
            let toml =
                format!("cluster_name = \"test\"\n[scheduler]\nusage_reset_period = \"{input}\"");
            let config = SlurmConfig::load_from_str(&toml).unwrap();
            assert_eq!(
                config.scheduler.usage_reset_period, expected,
                "input: {input}"
            );
        }
    }

    #[test]
    fn usage_reset_period_rejects_invalid() {
        let toml = r#"
cluster_name = "test"
[scheduler]
usage_reset_period = "biweekly"
"#;
        assert!(SlurmConfig::load_from_str(toml).is_err());
    }

    fn load_partition(body: &str) -> Result<SlurmConfig, ConfigError> {
        SlurmConfig::load_from_str(&format!(
            "cluster_name = \"test\"\n\n[[partitions]]\nname = \"cpu\"\nnodes = \"n1\"\n{body}"
        ))
    }

    fn rejected(body: &str) -> String {
        match load_partition(body) {
            Ok(_) => panic!("expected config load to fail for:\n{body}"),
            Err(err) => err.to_string(),
        }
    }

    #[test]
    fn partition_resource_caps_default_to_unlimited() {
        let parts = load_partition("").unwrap().build_partitions();
        let p = &parts[0];
        assert!(p.max_tres_per_node.is_empty());
        assert_eq!(p.max_mem_per_node, None);
        assert_eq!(p.max_mem_per_cpu, None);
        assert_eq!(p.def_mem_per_node, None);
        assert_eq!(p.def_mem_per_cpu, None);
        assert_eq!(p.def_mem_per_gpu, None);
    }

    #[test]
    fn scalar_alias_alone_folds_into_cpu_tres_key() {
        let parts = load_partition("max_cpus_per_node = 16\n")
            .unwrap()
            .build_partitions();
        assert_eq!(
            parts[0].max_tres_per_node,
            BTreeMap::from([("cpu".to_string(), 16)])
        );

        let direct = load_partition("[partitions.max_tres_per_node]\ncpu = 16\n")
            .unwrap()
            .build_partitions();
        assert_eq!(parts[0].max_tres_per_node, direct[0].max_tres_per_node);
    }

    #[test]
    fn scalar_alias_merges_with_other_tres_keys() {
        let parts = load_partition(
            "max_cpus_per_node = 8\n[partitions.max_tres_per_node]\nmem = 131072\n\"gres/gpu:a100\" = 2\n\"gres/gpu\" = 0\n",
        )
        .unwrap()
        .build_partitions();
        assert_eq!(
            parts[0].max_tres_per_node,
            BTreeMap::from([
                ("cpu".to_string(), 8),
                ("gres/gpu".to_string(), 0),
                ("gres/gpu:a100".to_string(), 2),
                ("mem".to_string(), 131072),
            ])
        );
    }

    #[test]
    fn partition_memory_knobs_are_carried_to_the_runtime_partition() {
        let parts = load_partition("max_mem_per_cpu = 2048\ndef_mem_per_gpu = 8192\n")
            .unwrap()
            .build_partitions();
        assert_eq!(parts[0].max_mem_per_cpu, Some(2048));
        assert_eq!(parts[0].def_mem_per_gpu, Some(8192));
        assert_eq!(parts[0].max_mem_per_node, None);
    }

    #[test]
    fn def_cpu_per_gpu_is_carried_to_the_runtime_partition() {
        let parts = load_partition("def_cpu_per_gpu = 16\ndef_mem_per_gpu = 8192\n")
            .unwrap()
            .build_partitions();
        assert_eq!(parts[0].def_cpu_per_gpu, Some(16));
        assert_eq!(
            parts[0].def_mem_per_gpu,
            Some(8192),
            "not in the def_mem group"
        );
        let err = rejected("def_cpu_per_gpu = 0\n");
        assert!(err.contains("def_cpu_per_gpu"), "{err}");
    }

    #[test]
    fn scheduler_def_cpu_per_gpu_loads_and_rejects_zero() {
        let config = SlurmConfig::load_from_str(
            "cluster_name = \"test\"\n[scheduler]\ndef_cpu_per_gpu = 8\n",
        )
        .unwrap();
        assert_eq!(config.scheduler.def_cpu_per_gpu, Some(8));
        let err = SlurmConfig::load_from_str(
            "cluster_name = \"test\"\n[scheduler]\ndef_cpu_per_gpu = 0\n",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("def_cpu_per_gpu"), "{err}");
    }

    #[test]
    fn build_partitions_rejects_max_mem_per_node_and_max_mem_per_cpu_both_set() {
        let err = rejected("max_mem_per_node = 65536\nmax_mem_per_cpu = 2048\n");
        for needle in ["partitions.cpu", "max_mem_per_node", "max_mem_per_cpu"] {
            assert!(err.contains(needle), "missing {needle:?} in: {err}");
        }

        let per_node = load_partition("max_mem_per_node = 65536\n").unwrap();
        assert_eq!(per_node.build_partitions()[0].max_mem_per_node, Some(65536));
        let per_cpu = load_partition("max_mem_per_cpu = 2048\n").unwrap();
        assert_eq!(per_cpu.build_partitions()[0].max_mem_per_cpu, Some(2048));
    }

    #[test]
    fn a_zero_limit_knob_is_rejected_but_a_zero_tres_cap_is_kept() {
        let knobs = [
            "max_cpus_per_node",
            "max_mem_per_node",
            "max_mem_per_cpu",
            "def_mem_per_node",
            "def_mem_per_cpu",
            "def_mem_per_gpu",
        ];
        for knob in knobs {
            let err = rejected(&format!("{knob} = 0\n"));
            for needle in [format!("partitions.cpu.{knob}"), "max_tres_per_node".into()] {
                assert!(err.contains(&needle), "missing {needle:?} in: {err}");
            }
        }

        let parts = load_partition("[partitions.max_tres_per_node]\ncpu = 0\n")
            .unwrap()
            .build_partitions();
        assert_eq!(
            parts[0].max_tres_per_node,
            BTreeMap::from([("cpu".into(), 0)])
        );
    }

    #[test]
    fn build_partitions_rejects_conflicting_max_cpus_per_node_and_tres_cpu() {
        let err = rejected("max_cpus_per_node = 64\n[partitions.max_tres_per_node]\ncpu = 32\n");
        for needle in ["partitions.cpu", "max_cpus_per_node", "64", "cpu = 32"] {
            assert!(err.contains(needle), "missing {needle:?} in: {err}");
        }

        // Both spellings of the same cap are rejected even when they agree.
        let err = rejected("max_cpus_per_node = 64\n[partitions.max_tres_per_node]\ncpu = 64\n");
        assert!(err.contains("max_cpus_per_node"), "{err}");
    }

    #[test]
    fn build_partitions_rejects_multiple_def_mem_set() {
        let knobs = ["def_mem_per_node", "def_mem_per_cpu", "def_mem_per_gpu"];
        for (i, a) in knobs.iter().enumerate() {
            for b in &knobs[i + 1..] {
                let err = rejected(&format!("{a} = 4096\n{b} = 1024\n"));
                for needle in ["partitions.cpu", a, b] {
                    assert!(err.contains(needle), "missing {needle:?} in: {err}");
                }
            }
        }
        let err = rejected("def_mem_per_node = 1\ndef_mem_per_cpu = 2\ndef_mem_per_gpu = 3\n");
        assert!(err.contains("def_mem_per_gpu = 3"), "{err}");

        for knob in knobs {
            assert!(
                load_partition(&format!("{knob} = 1024\n")).is_ok(),
                "{knob} alone must load"
            );
        }
    }

    #[test]
    fn build_partitions_rejects_malformed_max_tres_per_node_key() {
        for key in ["cpus", "gres", "gres/gpu:", "disk", "CPU", "gres/gpu:a 100"] {
            let err = rejected(&format!("[partitions.max_tres_per_node]\n\"{key}\" = 32\n"));
            assert!(err.contains("partitions.cpu"), "{err}");
            assert!(err.contains(&format!("{key:?}")), "missing key in: {err}");
        }
        for key in ["cpu", "mem", "gres/gpu", "gres/gpu:a100"] {
            assert!(
                load_partition(&format!("[partitions.max_tres_per_node]\n\"{key}\" = 32\n"))
                    .is_ok(),
                "{key} must load"
            );
        }
    }

    #[test]
    fn negative_partition_cap_fails_to_parse() {
        let err = rejected("max_cpus_per_node = -1\n");
        assert!(err.contains("max_cpus_per_node"), "{err}");
        let err = rejected("[partitions.max_tres_per_node]\ncpu = -1\n");
        assert!(err.to_lowercase().contains("invalid value"), "{err}");
    }

    #[test]
    fn enforce_part_limits_keeps_its_meaning_with_caps_configured() {
        let cfg = SlurmConfig::load_from_str(
            "cluster_name = \"test\"\n[scheduler]\nenforce_part_limits = \"any\"\n\n[[partitions]]\nname = \"cpu\"\nmax_cpus_per_node = 8\n",
        )
        .unwrap();
        assert_eq!(cfg.scheduler.enforce_part_limits, EnforcePartLimits::Any);
    }
}

#[cfg(test)]
mod live_settings_tests {
    use super::*;

    const OLD: &str = r#"
cluster_name = "prod"

[controller]
listen_addr = "10.0.0.1:6817"
state_dir = "/old/state"

[accounting]
database_url = "postgres://spur:old-pass@db/spur"

[scheduler]
interval_secs = 3
fairshare_halflife_days = 3

[auth]
plugin = "jwt"
jwt_key = "old-key"

[metrics]
listen_addr = "10.0.0.1:6822"

[[nodes]]
names = "n[1-2]"
cpus = 2
features = ["featA"]
"#;

    fn merged(base: &str, settings: &str) -> SlurmConfig {
        SlurmConfig::load_from_str(base)
            .unwrap()
            .with_saved_live_settings(settings)
            .unwrap()
            .config
    }

    #[test]
    fn saved_settings_carry_live_fields_and_leave_the_rest_as_loaded() {
        let settings = SlurmConfig::load_from_str(NEW)
            .unwrap()
            .live_settings()
            .unwrap();
        let config = merged(OLD, &settings);

        assert_eq!(config.scheduler.enforce_part_limits, EnforcePartLimits::All);
        assert_eq!(config.scheduler.kill_wait_secs, 45);
        assert_eq!(config.scheduler.default_time_limit_minutes, 7);
        assert_eq!(config.controller.max_batch_requeue, 9);
        assert!(config.accounting.require_qos);
        assert!(config.metrics.high_cardinality);
        assert_eq!(config.auth.private_data, [PrivateData::Jobs].into());
        assert_eq!(config.licenses["matlab"], 4);
        assert_eq!(
            config.hooks.job_submit_lua.as_deref(),
            Some("/etc/spur/submit-v2.lua")
        );
        assert_eq!(config.nodes[0].cpus, 1);
        assert_eq!(config.nodes[0].features, ["featB"]);
        assert_eq!(config.partitions[0].name, "batch");

        assert_eq!(config.controller.listen_addr, "10.0.0.1:6817");
        assert_eq!(config.controller.state_dir, "/old/state");
        assert_eq!(config.scheduler.fairshare_halflife_days, 3);
        assert_eq!(config.metrics.listen_addr, "10.0.0.1:6822");
        assert_eq!(
            config.accounting.database_url,
            "postgres://spur:old-pass@db/spur"
        );
        assert_eq!(config.auth.jwt_key.as_deref(), Some("old-key"));
    }

    #[test]
    fn saved_settings_carry_the_admin_and_operator_lists() {
        let edited = NEW.replace(
            "private_data = [\"jobs\"]",
            "cluster_admins = [\"alice\"]\noperator_groups = [\"ops\"]",
        );
        let settings = SlurmConfig::load_from_str(&edited)
            .unwrap()
            .live_settings()
            .unwrap();
        let config = merged(OLD, &settings);
        assert_eq!(config.auth.cluster_admins, ["alice"]);
        assert_eq!(config.auth.operator_groups, ["ops"]);
    }

    #[test]
    fn saved_settings_hold_no_restart_only_value() {
        let settings = SlurmConfig::load_from_str(NEW)
            .unwrap()
            .live_settings()
            .unwrap();
        for local in [
            "hunter2",
            "top-secret-key",
            "10.0.0.2",
            "/new/state",
            "listen_addr",
            "database_url",
            "jwt_key",
        ] {
            assert!(!settings.contains(local), "{local} must not be saved");
        }
    }

    /// The fixture stays as it was first saved: a release that adds live keys must still
    /// apply it, leaving those keys at this controller's own values.
    #[test]
    fn saved_settings_from_an_earlier_release_still_apply() {
        const FROZEN: &str = include_str!("../testdata/live_settings_frozen.json");
        let config = merged(OLD, FROZEN);
        assert_eq!(config.scheduler.enforce_part_limits, EnforcePartLimits::All);
        assert_eq!(config.scheduler.kill_wait_secs, 45);
        assert_eq!(config.controller.max_batch_requeue, 9);
        assert!(config.metrics.high_cardinality);
        assert_eq!(config.licenses["matlab"], 4);
        assert_eq!(config.nodes[0].cpus, 1);
        assert_eq!(config.partitions[0].name, "batch");
        assert_eq!(config.controller.listen_addr, "10.0.0.1:6817");
        assert_eq!(config.cluster_name, "prod");
    }

    #[test]
    fn an_unset_value_is_saved_and_clears_the_other_controllers_value() {
        let own = format!(
            "{}\nlicenses = {{ ansys = 2 }}\n{}\n[hooks]\njob_submit_lua = \"/etc/spur/own.lua\"\n\
             [topology]\nplugin = \"tree\"\n",
            "cluster_name = \"prod\"",
            OLD.replace("cluster_name = \"prod\"", "")
        );
        let unset = "cluster_name = \"prod\"\n[auth]\nplugin = \"jwt\"\njwt_key = \"k\"\n";
        let settings = SlurmConfig::load_from_str(unset)
            .unwrap()
            .live_settings()
            .unwrap();
        let base = SlurmConfig::load_from_str(&own).unwrap();
        assert!(base.topology.is_some() && base.hooks.job_submit_lua.is_some());

        let config = base.with_saved_live_settings(&settings).unwrap().config;
        assert_eq!(config.hooks.job_submit_lua, None);
        assert!(config.topology.is_none());
        assert!(config.licenses.is_empty());
        assert!(config.nodes.is_empty());
    }

    #[test]
    fn a_controller_agrees_with_saved_settings_on_the_keys_they_carry() {
        let settings = |toml: &str| {
            SlurmConfig::load_from_str(toml)
                .unwrap()
                .live_settings()
                .unwrap()
        };
        let (old, new) = (settings(OLD), settings(NEW));
        assert!(agrees_with_saved_settings(&new, &new));
        assert!(!agrees_with_saved_settings(&old, &new));
        // Saved by a release that did not yet treat `kill_wait_secs` as live.
        let earlier = new.replace(r#""kill_wait_secs":45,"#, "");
        assert_ne!(earlier, new);
        assert!(agrees_with_saved_settings(&new, &earlier));
        assert!(
            !same_live_settings(&new, &earlier),
            "reconfigure still saves it"
        );
    }

    #[test]
    fn a_number_json_cannot_write_is_refused_when_the_file_loads() {
        let config = format!("{OLD}\n[scheduler]\nidle_fill_max_borrow_factor = inf\n").replacen(
            "[scheduler]\ninterval_secs = 3\n",
            "",
            1,
        );
        let error = SlurmConfig::load_from_str(&config).unwrap_err();
        assert!(
            error.to_string().contains("idle_fill_max_borrow_factor"),
            "{error}"
        );
    }

    #[test]
    fn restart_only_node_fields_keep_this_controllers_nodes() {
        let own = OLD.replace("cpus = 2", "cpus = 2\ncore_spec_count = 1");
        let settings = SlurmConfig::load_from_str(NEW)
            .unwrap()
            .live_settings()
            .unwrap();
        let applied = SlurmConfig::load_from_str(&own)
            .unwrap()
            .with_saved_live_settings(&settings)
            .unwrap();
        assert!(!applied.kept_own_nodes.is_empty());
        assert_eq!(applied.config.nodes[0].core_spec_count, Some(1));
        assert_eq!(applied.config.scheduler.kill_wait_secs, 45);
    }

    #[test]
    fn saved_nodes_this_controllers_cgroup_cannot_run_do_not_block_the_rest() {
        let saved = NEW.replace("cpus = 1", "cpus = 1\ncore_spec_count = 1");
        let settings = SlurmConfig::load_from_str(&saved)
            .unwrap()
            .live_settings()
            .unwrap();
        let own = format!("{OLD}\n[cgroup]\nenabled = false\n");
        let applied = SlurmConfig::load_from_str(&own)
            .unwrap()
            .with_saved_live_settings(&settings)
            .unwrap();
        assert_eq!(applied.config.nodes[0].core_spec_count, None);
        assert_eq!(applied.config.scheduler.kill_wait_secs, 45);
    }

    #[test]
    fn a_key_the_saved_settings_lack_keeps_this_controllers_value() {
        let settings = r#"{"version":1,"sections":{"scheduler":{"kill_wait_secs":45}}}"#;
        let config = merged(OLD, settings);
        assert_eq!(config.scheduler.kill_wait_secs, 45);
        let own = SlurmConfig::load_from_str(OLD).unwrap();
        assert_eq!(config.nodes[0].features, ["featA"]);
        assert_eq!(
            config.scheduler.inactive_limit_secs,
            own.scheduler.inactive_limit_secs
        );
        assert_eq!(config.cluster_name, "prod");
    }

    #[test]
    fn saved_keys_this_release_does_not_treat_as_live_are_ignored() {
        let settings = r#"{"version":1,
            "values":{"from_a_newer_release":1},
            "sections":{"auth":{"plugin":"none","jwt_key":"leaked","private_data":["jobs"]},
                        "scheduler":{"fairshare_halflife_days":99,"new_knob":true},
                        "new_section":{"x":1}}}"#;
        let config = merged(OLD, settings);
        assert_eq!(config.auth.private_data, [PrivateData::Jobs].into());
        assert_eq!(config.auth.plugin, "jwt");
        assert_eq!(config.auth.jwt_key.as_deref(), Some("old-key"));
        assert_eq!(config.scheduler.fairshare_halflife_days, 3);
    }

    #[test]
    fn unusable_saved_settings_are_an_error_not_a_panic() {
        let base = SlurmConfig::load_from_str(OLD).unwrap();
        assert!(base.with_saved_live_settings("not json").is_err());
        let invalid = r#"{"version":1,"sections":{"controller":{"max_batch_requeue":0}}}"#;
        assert!(base.with_saved_live_settings(invalid).is_err());
        assert!(base
            .with_saved_live_settings(r#"{"version":2,"values":{}}"#)
            .is_err());
    }

    #[test]
    fn applying_saved_settings_does_not_read_the_key_file() {
        let own = OLD.replace(
            "jwt_key = \"old-key\"",
            "jwt_key_file = \"/nonexistent/spur-jwt-key\"",
        );
        let base: SlurmConfig = toml::from_str(&own).unwrap();
        assert!(base.validate().is_err(), "a full load does read it");
        let settings = SlurmConfig::load_from_str(NEW)
            .unwrap()
            .live_settings()
            .unwrap();
        let applied = base.with_saved_live_settings(&settings).unwrap();
        assert_eq!(applied.config.scheduler.kill_wait_secs, 45);
    }

    /// A serde rename would make a saved key miss its field without any error.
    #[test]
    fn every_saved_key_is_a_key_of_the_config() {
        let config = SlurmConfig::load_from_str(NEW).unwrap();
        let full = serde_json::to_value(&config).unwrap();
        let live = config.live().unwrap();
        for key in live.values.keys() {
            assert!(full.get(key).is_some(), "{key}");
        }
        for (name, fields) in &live.sections {
            for key in fields.keys() {
                assert!(full[name].get(key).is_some(), "{name}.{key}");
            }
        }
    }

    /// These are saved whole, so a field added to one is live and replicated:
    /// decide that it holds no secret or per-host value, then add it here.
    #[test]
    fn structs_saved_whole_have_only_the_fields_classified_as_live() {
        let config = SlurmConfig::load_from_str(
            r#"
cluster_name = "c"
[topology]
plugin = "tree"
[[topology.switches]]
name = "s1"
nodes = "n1"
[topology.external]
[[partitions]]
name = "p"
nodes = "n1"
[[nodes]]
names = "n1"
[[federation.clusters]]
name = "peer"
address = "http://peer:6817"
[[health.checks]]
program = "/bin/true"
"#,
        )
        .unwrap();
        let full = serde_json::to_value(&config).unwrap();
        let keys = |value: &serde_json::Value| -> Vec<String> {
            value.as_object().unwrap().keys().cloned().collect()
        };
        assert_eq!(
            keys(&full["partitions"][0]),
            [
                "allow_accounts",
                "allow_groups",
                "allow_qos",
                "def_cpu_per_gpu",
                "def_mem_per_cpu",
                "def_mem_per_gpu",
                "def_mem_per_node",
                "def_segment_size",
                "default",
                "default_time",
                "deny_accounts",
                "deny_qos",
                "exclusive_topo",
                "grace_time",
                "max_cpus_per_node",
                "max_mem_per_cpu",
                "max_mem_per_node",
                "max_nodes",
                "max_time",
                "max_tres_per_node",
                "min_nodes",
                "name",
                "nodes",
                "preempt_exempt_time",
                "preempt_mode",
                "priority_tier",
                "qos",
                "selector",
                "state",
                "topology",
            ]
        );
        assert_eq!(
            keys(&full["nodes"][0]),
            [
                "address",
                "core_spec_count",
                "cpu_spec_list",
                "cpus",
                "daemons_off_spec",
                "features",
                "gres",
                "memory_mb",
                "names",
                "reserved_memory_mb",
                "restricted_cores_per_gpu",
                "selector",
                "weight",
            ]
        );
        assert_eq!(
            keys(&full["topology"]),
            [
                "block_size",
                "external",
                "file",
                "plugin",
                "switches",
                "topology_param"
            ]
        );
        assert_eq!(
            keys(&full["topology"]["switches"][0]),
            ["name", "nodes", "switches"]
        );
        assert_eq!(keys(&full["topology"]["external"]), ["block_file"]);
        assert_eq!(
            keys(&full["federation"]["clusters"][0]),
            ["address", "name"]
        );
        assert_eq!(
            keys(&full["health"]["checks"][0]),
            [
                "gid",
                "interval_secs",
                "max_wait_secs",
                "nodes",
                "program",
                "timeout_secs",
                "uid",
                "user",
            ]
        );
    }

    #[test]
    fn same_live_settings_compares_live_values_only() {
        let settings = |toml: &str| {
            SlurmConfig::load_from_str(toml)
                .unwrap()
                .live_settings()
                .unwrap()
        };
        let (old, new) = (settings(OLD), settings(NEW));
        assert!(same_live_settings(&new, &new));
        assert!(!same_live_settings(&old, &new));
        // A key this release does not treat as live is not a difference.
        let extra = new.replacen(r#""sections":{"#, r#""sections":{"not_live":{"x":1},"#, 1);
        assert_ne!(extra, new);
        assert!(same_live_settings(&extra, &new));
        assert!(!same_live_settings("not json", "not json"));
    }

    const NEW: &str = r#"
cluster_name = "prod"
licenses = { matlab = 4 }

[controller]
listen_addr = "10.0.0.2:6817"
state_dir = "/new/state"
max_batch_requeue = 9

[accounting]
database_url = "postgres://spur:hunter2@db/spur"
require_qos = true

[scheduler]
interval_secs = 7
enforce_part_limits = "ALL"
kill_wait_secs = 45
default_time_limit_minutes = 7

[auth]
plugin = "jwt"
jwt_key = "top-secret-key"
private_data = ["jobs"]

[metrics]
listen_addr = "10.0.0.2:6822"
high_cardinality = true

[hooks]
job_submit_lua = "/etc/spur/submit-v2.lua"

[[partitions]]
name = "batch"
default = true
nodes = "n[1-2]"
max_time = "2:00:00"

[[nodes]]
names = "n[1-2]"
cpus = 1
features = ["featB"]
"#;
}
