// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Spurd-owned k0s systemd unit supervisor.
//!
//! SPUR owns the k0s lifecycle by OWNING a systemd unit for `k0s controller` / `k0s worker`
//! rather than forking k0s as a spurd child job. As a consequence k0s:
//!   * survives a spurd restart (it is not a spurd-parented process, so its delegated
//!     containerd/kubelet/pod cgroup is not orphaned when spurd exits), and
//!   * stays entirely out of the executor / `start_monitor` (2s reaper) / `enforce_time_limits`
//!     (SIGTERM->SIGKILL) job path, which would otherwise drop or kill a long-running cluster.
//!
//! Recovery is split between systemd and this supervisor (validated on a real host):
//!   * process crash / `systemctl kill`     -> systemd's own `Restart=always` re-spawns it.
//!   * unit deleted / disabled / stopped / config-drifted -> this supervisor's reconcile loop
//!     re-writes + re-enables + re-starts the unit.
//!
//! The unit uses the same directives k0s's own installer emits: `Type=simple` (k0s does NOT
//! `sd_notify`, so `Type=notify` would hang forever in `activating`), `KillMode=process`
//! (deliberately leaves the delegated containerd/kubelet/pod cgroup alone on stop, unlike
//! `KillMode=mixed` which would SIGKILL it), `Delegate=yes`, and `Restart=always`.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Context;
use tokio::process::Command;
use tokio::sync::Mutex;
use tracing::{info, warn};

/// Which k0s role this node's spurd-owned unit runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClusterRole {
    /// `k0s controller` — control-plane only (head node).
    Controller,
    /// `k0s worker` — GPU worker; requires a join token.
    Worker,
    /// `k0s controller --single` — all-in-one control-plane+worker (dev / single-node).
    Single,
}

impl ClusterRole {
    /// systemd unit base name (matches k0s's own convention).
    fn unit_name(self) -> &'static str {
        match self {
            ClusterRole::Worker => "k0sworker",
            ClusterRole::Controller | ClusterRole::Single => "k0scontroller",
        }
    }

    /// `k0s` subcommand + role flags for `ExecStart`.
    fn exec_args(self) -> &'static str {
        match self {
            ClusterRole::Controller => "controller",
            ClusterRole::Worker => "worker",
            ClusterRole::Single => "controller --single=true",
        }
    }

    /// Wire string for the role (matches the controller's `StartClusterComponentRequest.role`).
    pub fn as_str(self) -> &'static str {
        match self {
            ClusterRole::Controller => "controller",
            ClusterRole::Worker => "worker",
            ClusterRole::Single => "single",
        }
    }

    /// Parse the controller-supplied role string.
    pub fn parse_role(s: &str) -> Option<Self> {
        match s {
            "controller" => Some(ClusterRole::Controller),
            "worker" => Some(ClusterRole::Worker),
            "single" => Some(ClusterRole::Single),
            _ => None,
        }
    }
}

/// Written into every unit spurd renders. `k0s install` uses the same unit names, so this is
/// the only way to tell spurd's k0s from an operator's.
/// spurd's state directory when none is configured; the cluster job record lives under it.
const DEFAULT_STATE_DIR: &str = "/var/spool/spur";

const SPURD_UNIT_MARKER: &str = "(managed by spurd)";

/// Who wrote a k0s unit. `Unknown` is any failure to tell, which each caller resolves in its own
/// safe direction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UnitOwner {
    Absent,
    Spurd,
    Foreign,
    Unknown,
}

/// A stop that left its unit running, as opposed to one that failed later, e.g. in `k0s reset`
/// after the unit file was already purged.
#[derive(Debug)]
struct StillActive(String);

impl std::fmt::Display for StillActive {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} is still active after disable --now", self.0)
    }
}

impl std::error::Error for StillActive {}

/// Whether a failed stop should keep its supervisor: only when the unit is still up. Restoring
/// it after a failed reset would rewrite the purged unit and start k0s on wiped state.
fn unit_left_running(err: &anyhow::Error) -> bool {
    err.downcast_ref::<StillActive>().is_some()
}

fn is_spurd_unit(body: &str) -> bool {
    body.lines()
        .any(|l| l.starts_with("Description=") && l.contains(SPURD_UNIT_MARKER))
}

/// What `K0sAgent::status` reports about this node's k0s unit.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ComponentStatus {
    pub role: String,
    pub state: String,
    pub enabled: bool,
    pub spurd_owned: bool,
}

/// Inputs the supervisor needs to own a k0s unit.
///
/// Built from a `StartClusterComponent` request (role, join token, k0s config, node IP), rebuilt
/// from a running unit's `ExecStart` (`parse_execstart`) when spurd re-adopts it, or left bare
/// (`probe_supervisor`) to probe or stop a unit by name.
#[derive(Clone, Debug)]
pub struct ClusterConfig {
    pub role: ClusterRole,
    /// Path to the `k0s` binary (`ConditionFileIsExecutable` + `ExecStart`).
    pub k0s_binary: PathBuf,
    /// `--config` path the unit passes to k0s (None for `--single` dev).
    pub k0s_config: Option<PathBuf>,
    /// `--token-file` for a worker join (None for a controller).
    pub join_token_file: Option<PathBuf>,
    /// Worker kubelet `--node-ip` (its mesh IP) for a native-routing CNI. None = k0s default.
    pub node_ip: Option<String>,
}

/// Owns and reconciles a single spurd-managed k0s systemd unit.
///
/// `Clone` so `K0sAgent` can snapshot the current supervisor out from under its `active` mutex and
/// then do the (blocking, seconds-long) systemctl/k0s IO WITHOUT holding the lock — otherwise a
/// stop/reconcile would serialize concurrent status/start RPCs behind it.
#[derive(Clone)]
pub struct ClusterSupervisor {
    cfg: ClusterConfig,
    /// systemd unit directory (overridable in tests; `/etc/systemd/system` in production).
    unit_dir: PathBuf,
}

impl ClusterSupervisor {
    pub fn new(cfg: ClusterConfig) -> Self {
        Self {
            cfg,
            unit_dir: PathBuf::from("/etc/systemd/system"),
        }
    }

    fn unit_file_name(&self) -> String {
        format!("{}.service", self.cfg.role.unit_name())
    }

    fn unit_path(&self) -> PathBuf {
        self.unit_dir.join(self.unit_file_name())
    }

    /// Render the unit file. Mirrors k0s's own installer directives (see module docs for why
    /// `Type=simple` / `KillMode=process` and not `notify` / `mixed`). A finite
    /// `StartLimitIntervalSec`/`StartLimitBurst` bounds a hard crash-loop (a genuinely broken node
    /// stops hammering every `RestartSec`); the reconcile supervisor is the higher-level recovery
    /// authority and re-enables the unit on its next tick, so the limit adds backoff without a
    /// permanent lockout.
    fn render_unit(&self) -> String {
        let mut exec = format!(
            "{} {}",
            self.cfg.k0s_binary.display(),
            self.cfg.role.exec_args()
        );
        if let Some(cfg) = &self.cfg.k0s_config {
            exec.push_str(&format!(" --config={}", cfg.display()));
        }
        if let Some(tok) = &self.cfg.join_token_file {
            exec.push_str(&format!(" --token-file={}", tok.display()));
        }
        if let Some(ip) = &self.cfg.node_ip {
            // Pin kubelet's node IP to the mesh IP so a native-routing CNI peers over the mesh.
            exec.push_str(&format!(" --kubelet-extra-args=--node-ip={ip}"));
        }
        format!(
            "[Unit]\n\
             Description=k0s {role} {SPURD_UNIT_MARKER}\n\
             Documentation=https://docs.k0sproject.io\n\
             ConditionFileIsExecutable={bin}\n\
             After=network-online.target\n\
             Wants=network-online.target\n\
             \n\
             [Service]\n\
             ExecStart={exec}\n\
             Restart=always\n\
             RestartSec=10\n\
             StartLimitIntervalSec=300\n\
             StartLimitBurst=5\n\
             Delegate=yes\n\
             KillMode=process\n\
             LimitCORE=infinity\n\
             LimitNOFILE=999999\n\
             TasksMax=infinity\n\
             TimeoutStartSec=0\n\
             \n\
             [Install]\n\
             WantedBy=multi-user.target\n",
            role = self.cfg.role.unit_name(),
            bin = self.cfg.k0s_binary.display(),
            exec = exec,
        )
    }

    /// One reconcile pass. Returns `Ok(true)` if it changed anything (wrote/enabled/started).
    /// Idempotent: a steady-state healthy unit is a no-op.
    pub async fn reconcile_once(&self) -> anyhow::Result<bool> {
        // Distinguish "cannot reach systemd" (transient/environment) from "k0s degraded".
        if !self.systemd_available().await {
            warn!("systemctl unavailable; skipping cluster reconcile this tick");
            return Ok(false);
        }

        let mut changed = false;

        // 1. Ensure the unit file exists and matches desired content.
        let desired = self.render_unit();
        let path = self.unit_path();
        let needs_write = match tokio::fs::read_to_string(&path).await {
            Ok(current) => current != desired,
            Err(_) => true,
        };
        if needs_write {
            info!(unit = %path.display(), "writing/updating spurd-owned k0s unit file");
            self.write_unit_atomic(&path, &desired).await?;
            self.systemctl(&["daemon-reload"]).await?;
            changed = true;
        }

        // 2. Ensure enabled (survives reboot).
        if !self.unit_status_is(&["is-enabled"], "enabled").await {
            info!(unit = %self.unit_file_name(), "enabling unit");
            self.systemctl(&["enable", &self.unit_file_name()]).await?;
            changed = true;
        }

        // 3. Ensure active. systemd `Restart=always` handles process crashes; this catches a unit
        //    that was stopped/disabled out-of-band (which Restart= does not cover).
        if !self.unit_status_is(&["is-active"], "active").await {
            info!(unit = %self.unit_file_name(), "unit not active; starting");
            self.systemctl(&["start", &self.unit_file_name()]).await?;
            changed = true;
        }

        Ok(changed)
    }

    async fn systemd_available(&self) -> bool {
        Command::new("systemctl")
            .arg("--version")
            .output()
            .await
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    /// Atomic write: temp file in the same dir, then rename (containerd/systemd never see a
    /// partial unit file).
    async fn write_unit_atomic(&self, path: &Path, content: &str) -> anyhow::Result<()> {
        let mut tmp = OsString::from(path.as_os_str());
        tmp.push(".tmp");
        let tmp = PathBuf::from(tmp);
        tokio::fs::write(&tmp, content).await?;
        tokio::fs::rename(&tmp, path).await?;
        Ok(())
    }

    async fn systemctl(&self, args: &[&str]) -> anyhow::Result<()> {
        let out = Command::new("systemctl").args(args).output().await?;
        if !out.status.success() {
            anyhow::bail!(
                "systemctl {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(())
    }

    /// `systemctl <verb> <unit>` and compare the trimmed stdout to `expect`
    /// (e.g. is-active -> "active", is-enabled -> "enabled").
    async fn unit_status_is(&self, verb: &[&str], expect: &str) -> bool {
        let unit = self.unit_file_name();
        let mut args: Vec<&str> = verb.to_vec();
        args.push(&unit);
        Command::new("systemctl")
            .args(&args)
            .output()
            .await
            .map(|o| String::from_utf8_lossy(&o.stdout).trim() == expect)
            .unwrap_or(false)
    }

    /// systemd active-state of the unit ("active"/"inactive"/"failed"/"activating"/"unknown").
    async fn component_state(&self) -> String {
        let unit = self.unit_file_name();
        Command::new("systemctl")
            .args(["show", &unit, "-p", "ActiveState", "--value"])
            .output()
            .await
            .ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "unknown".to_string())
    }

    /// systemd `NRestarts` for the unit (cumulative auto-restarts); 0 when unknown/unavailable.
    async fn unit_restart_count(&self) -> u64 {
        let unit = self.unit_file_name();
        Command::new("systemctl")
            .args(["show", &unit, "-p", "NRestarts", "--value"])
            .output()
            .await
            .ok()
            .and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse().ok())
            .unwrap_or(0)
    }

    /// Who wrote the unit systemd actually loaded. Reads `FragmentPath` rather than `unit_path`
    /// so a same-named unit installed elsewhere is judged by its own file.
    async fn unit_owner(&self) -> UnitOwner {
        let unit = self.unit_file_name();
        let Ok(out) = Command::new("systemctl")
            .args(["show", &unit, "-p", "FragmentPath", "--value"])
            .output()
            .await
        else {
            return UnitOwner::Unknown;
        };
        if !out.status.success() {
            return UnitOwner::Unknown;
        }
        let path = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if path.is_empty() {
            return UnitOwner::Absent;
        }
        match tokio::fs::read_to_string(&path).await {
            Ok(body) if is_spurd_unit(&body) => UnitOwner::Spurd,
            Ok(_) => UnitOwner::Foreign,
            Err(_) => UnitOwner::Unknown,
        }
    }

    fn role(&self) -> ClusterRole {
        self.cfg.role
    }

    /// Parse this unit's rendered `ExecStart` back into a `ClusterConfig` (recovering the exact
    /// role — incl. `Single` via `--single` — the k0s binary, and any `--config`/`--token-file`
    /// paths), so a rebuilt supervisor re-renders an identical unit and reconcile stays a no-op.
    async fn read_cfg_from_unit(&self) -> anyhow::Result<ClusterConfig> {
        let path = self.unit_path();
        let content = tokio::fs::read_to_string(&path)
            .await
            .with_context(|| format!("read unit file {}", path.display()))?;
        let exec = content
            .lines()
            .find_map(|l| l.trim().strip_prefix("ExecStart="))
            .context("unit file has no ExecStart= line")?;
        parse_execstart(exec)
    }

    /// Stop + disable the unit; optionally `k0s reset` and purge it. Idempotent. A unit still
    /// running is never reset: `k0s reset` would wipe state under it.
    async fn stop(&self, reset: bool) -> anyhow::Result<()> {
        if !self.systemd_available().await {
            anyhow::bail!("systemctl unavailable");
        }
        self.disable_and_confirm().await?;
        if reset {
            self.reset_and_purge().await?;
        }
        Ok(())
    }

    /// `disable_unit`, then check the unit really stopped. The disable error is ignored because
    /// an absent unit is fine, but that also hides a real failure (no privilege, a stuck stop).
    async fn disable_and_confirm(&self) -> anyhow::Result<()> {
        self.disable_unit().await;
        if self.unit_status_is(&["is-active"], "active").await {
            return Err(StillActive(self.unit_file_name()).into());
        }
        Ok(())
    }

    /// Purges even when `k0s reset` fails: a surviving token, minted against the torn-down CA,
    /// fails the node's next join. The reset error is returned after the purge.
    async fn reset_and_purge(&self) -> anyhow::Result<()> {
        let reset_result = self.k0s_reset().await;
        self.purge_unit().await;
        reset_result
    }

    /// `systemctl disable --now <unit>` — stop + remove the enable symlink. Idempotent (ignores an
    /// absent unit).
    async fn disable_unit(&self) {
        let unit = self.unit_file_name();
        let _ = self.systemctl(&["disable", "--now", &unit]).await;
    }

    /// Delete the spurd-owned unit file + join token and reload systemd, so nothing (Restart=always,
    /// or a reconcile that re-adopts a lingering unit) can bring the component back. Best-effort: an
    /// already-absent file is fine. Call only when tearing a node down for good (reset path).
    async fn purge_unit(&self) {
        let path = self.unit_path();
        let _ = tokio::fs::remove_file(&path).await;
        if let Some(tok) = &self.cfg.join_token_file {
            let _ = tokio::fs::remove_file(tok).await;
        }
        let _ = self.systemctl(&["daemon-reload"]).await;
    }

    /// `k0s reset` (destructive host-wide cleanup). Returns an error if the reset fails so the
    /// caller can report a partial teardown instead of a false success.
    async fn k0s_reset(&self) -> anyhow::Result<()> {
        let out = Command::new(&self.cfg.k0s_binary)
            .arg("reset")
            .output()
            .await
            .context("failed to run `k0s reset`")?;
        if !out.status.success() {
            anyhow::bail!(
                "`k0s reset` failed ({}): {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(())
    }
}

/// Parse a spurd-rendered k0s `ExecStart` value — `<bin> (controller|worker) [--single=true]
/// [--config=P] [--token-file=P]` — back into a [`ClusterConfig`]. Used to re-adopt a running unit
/// after a spurd restart (the unit file is the authoritative record of what spurd started).
fn parse_execstart(exec: &str) -> anyhow::Result<ClusterConfig> {
    let mut parts = exec.split_whitespace();
    let bin = parts.next().context("empty ExecStart")?;
    let subcmd = parts.next().context("ExecStart missing k0s subcommand")?;
    let rest: Vec<&str> = parts.collect();
    let role = match subcmd {
        "worker" => ClusterRole::Worker,
        "controller" if rest.iter().any(|a| a.starts_with("--single")) => ClusterRole::Single,
        "controller" => ClusterRole::Controller,
        other => anyhow::bail!("unexpected k0s subcommand in ExecStart: {other}"),
    };
    let flag_value = |name: &str| {
        rest.iter()
            .find_map(|a| a.strip_prefix(name).map(PathBuf::from))
    };
    let node_ip = rest.iter().find_map(|a| {
        a.strip_prefix("--kubelet-extra-args=--node-ip=")
            .map(String::from)
    });
    Ok(ClusterConfig {
        role,
        k0s_binary: PathBuf::from(bin),
        k0s_config: flag_value("--config="),
        join_token_file: flag_value("--token-file="),
        node_ip,
    })
}

/// Extract the cluster CA (base64) + server URL from an admin kubeconfig YAML. k0s's admin
/// kubeconfig has exactly one cluster, so a dependency-free line scan is sufficient.
fn parse_cluster_ca_server(admin: &str) -> anyhow::Result<(String, String)> {
    let mut ca = None;
    let mut server = None;
    for line in admin.lines() {
        let t = line.trim();
        if let Some(v) = t.strip_prefix("certificate-authority-data:") {
            ca = Some(v.trim().to_string());
        } else if let Some(v) = t.strip_prefix("server:") {
            server = Some(v.trim().to_string());
        }
    }
    match (ca, server) {
        (Some(ca), Some(server)) => Ok((ca, server)),
        _ => anyhow::bail!("admin kubeconfig missing certificate-authority-data or server"),
    }
}

/// Template a namespace-scoped kubeconfig. `name` (the ServiceAccount name) is DNS-safe and the
/// ca/server/token carry no YAML-breaking characters, so plain interpolation is safe.
fn build_scoped_kubeconfig(
    ca: &str,
    server: &str,
    token: &str,
    name: &str,
    namespace: &str,
) -> String {
    format!(
        r#"apiVersion: v1
kind: Config
clusters:
- name: spur
  cluster:
    certificate-authority-data: {ca}
    server: {server}
contexts:
- name: {name}
  context:
    cluster: spur
    namespace: {namespace}
    user: {name}
current-context: {name}
users:
- name: {name}
  user:
    token: {token}
"#
    )
}

#[cfg(test)]
mod scoped_kubeconfig_tests {
    use super::{build_scoped_kubeconfig, parse_cluster_ca_server};

    #[test]
    fn parses_ca_and_server() {
        let admin = "clusters:\n- cluster:\n    certificate-authority-data: QUJD\n    server: https://10.0.0.1:6443\n  name: k0s\n";
        let (ca, server) = parse_cluster_ca_server(admin).unwrap();
        assert_eq!(ca, "QUJD");
        assert_eq!(server, "https://10.0.0.1:6443");
        assert!(parse_cluster_ca_server("apiVersion: v1\n").is_err());
    }

    #[test]
    fn builds_scoped_kubeconfig_yaml() {
        let kc = build_scoped_kubeconfig(
            "QUJD",
            "https://x:6443",
            "tok123",
            "spur-user-alice",
            "spur-acct-physics",
        );
        assert!(kc.starts_with("apiVersion: v1\nkind: Config\n"));
        assert!(kc.contains("namespace: spur-acct-physics"));
        assert!(kc.contains("token: tok123"));
        assert!(kc.contains("certificate-authority-data: QUJD"));
        assert!(kc.contains("current-context: spur-user-alice"));
    }
}

/// Write a bearer-secret file (0600). Content is never logged.
async fn write_secret_file(path: &Path, content: &[u8]) -> anyhow::Result<()> {
    use tokio::io::AsyncWriteExt;
    let mut opts = tokio::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    // Create with 0600 from the start so a bearer token is never briefly world-readable through
    // the umask-dependent default (the previous write-then-chmod left such a window).
    #[cfg(unix)]
    opts.mode(0o600);
    let mut f = opts.open(path).await?;
    #[cfg(unix)]
    {
        // Also tighten an already-existing file (mode() only applies on create).
        use std::os::unix::fs::PermissionsExt;
        f.set_permissions(std::fs::Permissions::from_mode(0o600))
            .await?;
    }
    f.write_all(content).await?;
    f.flush().await?;
    Ok(())
}

/// Cap on the stopped-job record. Job ids are never reused, so it only has to outlast a start
/// request still in flight when its cluster is stopped.
pub const STOPPED_JOBS_KEPT: usize = 64;
const JOB_STATE_DIR: &str = "k8s-cluster";
const OWNER_FILE: &str = "job";
const STOPPED_FILE: &str = "stopped";
const KUBECONFIG_FILE: &str = "kubeconfig";
const NOT_ROOT_REFUSAL: &str = "the agent must run as root to host a cluster job";

/// A start, stop or install the agent will not do because of which job the node's cluster belongs
/// to. The handlers answer it with `FailedPrecondition`; any other error stays a failed action.
#[derive(Debug)]
pub struct JobRefused(String);

impl std::fmt::Display for JobRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for JobRefused {}

/// Which cluster job this node's component belongs to, and which jobs were stopped here. Kept in
/// spurd's own state directory: `k0s reset` and `stop_untracked` never touch it, and it outlives
/// a spurd restart. The unit file cannot hold it, since `reconcile_once` rewrites that from
/// `render_unit`.
#[derive(Clone, Debug)]
struct ClusterJobStore {
    dir: PathBuf,
}

impl ClusterJobStore {
    fn new(state_dir: PathBuf) -> Self {
        Self {
            dir: state_dir.join(JOB_STATE_DIR),
        }
    }

    fn read(&self, name: &str) -> std::io::Result<Option<String>> {
        match std::fs::read_to_string(self.dir.join(name)) {
            Ok(text) => Ok(Some(text)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn owner(&self) -> std::io::Result<Option<u32>> {
        let text = self.read(OWNER_FILE)?;
        Ok(text
            .and_then(|t| t.trim().parse().ok())
            .filter(|&job| job != 0))
    }

    fn set_owner(&self, job: u32) -> std::io::Result<()> {
        self.write_durable(OWNER_FILE, &job.to_string())
    }

    fn clear_owner(&self) -> std::io::Result<()> {
        match std::fs::remove_file(self.dir.join(OWNER_FILE)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }

    /// Oldest first.
    fn stopped(&self) -> std::io::Result<Vec<u32>> {
        let text = self.read(STOPPED_FILE)?.unwrap_or_default();
        Ok(text.lines().filter_map(|l| l.trim().parse().ok()).collect())
    }

    fn is_stopped(&self, job: u32) -> std::io::Result<bool> {
        Ok(self.stopped()?.contains(&job))
    }

    fn record_stopped(&self, job: u32) -> std::io::Result<()> {
        let mut jobs = self.stopped()?;
        jobs.retain(|&j| j != job);
        jobs.push(job);
        let excess = jobs.len().saturating_sub(STOPPED_JOBS_KEPT);
        jobs.drain(..excess);
        let body: String = jobs.iter().map(|j| format!("{j}\n")).collect();
        self.write_durable(STOPPED_FILE, &body)
    }

    /// Temp file, fsync, rename, fsync of the directory: the fence record must survive a crash
    /// right after the stop returns.
    fn write_durable(&self, name: &str, body: &str) -> std::io::Result<()> {
        use std::io::Write;
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.dir)?;
        let tmp = self.dir.join(format!("{name}.tmp"));
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        file.write_all(body.as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&tmp, self.dir.join(name))?;
        std::fs::File::open(&self.dir)?.sync_all()
    }
}

/// Why a start for `job` must not proceed, given what the node records.
fn start_refusal(
    job: u32,
    stopped: bool,
    recorded: Option<u32>,
    component_running: bool,
) -> Option<JobRefused> {
    if stopped {
        return Some(JobRefused(format!(
            "cluster job {job} was already stopped on this node"
        )));
    }
    match recorded {
        Some(other) if other != job => Some(JobRefused(format!(
            "this node's k0s component belongs to cluster job {other}"
        ))),
        None if component_running => Some(JobRefused(
            "a k0s component not tied to a job is running on this node".into(),
        )),
        _ => None,
    }
}

enum StopPlan {
    Refuse(JobRefused),
    NothingToStop,
    Stop,
}

/// What a stop for `job` does. Job 0 is the legacy stop and always goes ahead.
fn plan_stop(job: u32, recorded: Option<u32>, component_running: bool) -> StopPlan {
    match recorded {
        _ if job == 0 => StopPlan::Stop,
        Some(other) if other != job => StopPlan::Refuse(JobRefused(format!(
            "this node's k0s component belongs to cluster job {other}, not job {job}"
        ))),
        None if !component_running => StopPlan::NothingToStop,
        _ => StopPlan::Stop,
    }
}

/// `chown` to another owner needs root; handing a file to the caller's own ids does not.
fn can_assign_owner(euid: u32, egid: u32, uid: u32, gid: u32) -> bool {
    euid == 0 || (uid == euid && gid == egid)
}

fn owner_refusal(euid: u32, egid: u32, uid: u32, gid: u32) -> Option<&'static str> {
    (!can_assign_owner(euid, egid, uid, gid)).then_some(NOT_ROOT_REFUSAL)
}

/// Creates `path` and any missing parents world-searchable, whatever the umask: the job's user
/// must be able to walk to its own kubeconfig.
fn create_public_dirs(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    if path.is_dir() {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        create_public_dirs(parent)?;
    }
    match std::fs::create_dir(path) {
        Ok(()) => std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(e),
    }
}

fn refuse_symlink(path: &Path) -> anyhow::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => anyhow::bail!(
            "{} is a symlink; refusing to install a kubeconfig through it",
            path.display()
        ),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("inspect {}", path.display())),
    }
}

/// The job's kubeconfig directory, 0700 and owned by the job's user. Ownership and mode are set
/// through a handle opened without following symlinks, not through the path.
fn prepare_kubeconfig_dir(root: &Path, job: u32, uid: u32, gid: u32) -> anyhow::Result<PathBuf> {
    use std::os::unix::fs::{fchown, DirBuilderExt, OpenOptionsExt, PermissionsExt};
    let dir = root.join(job.to_string());
    refuse_symlink(&dir)?;
    match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
        Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => {
            return Err(e).with_context(|| format!("create {}", dir.display()));
        }
        _ => {}
    }
    let handle = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
        .open(&dir)
        .with_context(|| format!("open {} without following symlinks", dir.display()))?;
    handle.set_permissions(std::fs::Permissions::from_mode(0o700))?;
    fchown(&handle, Some(uid), Some(gid))
        .with_context(|| format!("set the owner of {}", dir.display()))?;
    Ok(dir)
}

fn write_private_file(path: &Path, uid: u32, gid: u32, content: &str) -> anyhow::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{fchown, OpenOptionsExt, PermissionsExt};
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .with_context(|| format!("create {}", path.display()))?;
    file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    fchown(&file, Some(uid), Some(gid))
        .with_context(|| format!("set the owner of {}", path.display()))?;
    file.write_all(content.as_bytes())?;
    file.sync_all()?;
    Ok(())
}

/// Writes `<root>/<job>/kubeconfig` (file 0600, directory 0700, both owned by `uid:gid`) through a
/// temp file and a rename. The content is a credential and never appears in an error.
fn install_kubeconfig_file(
    root: &Path,
    job: u32,
    uid: u32,
    gid: u32,
    content: &str,
) -> anyhow::Result<PathBuf> {
    let (euid, egid) = (
        nix::unistd::geteuid().as_raw(),
        nix::unistd::getegid().as_raw(),
    );
    if let Some(reason) = owner_refusal(euid, egid, uid, gid) {
        anyhow::bail!(reason);
    }
    create_public_dirs(root).with_context(|| format!("create {}", root.display()))?;
    let dir = prepare_kubeconfig_dir(root, job, uid, gid)?;
    let target = dir.join(KUBECONFIG_FILE);
    refuse_symlink(&target)?;
    let tmp = dir.join(".kubeconfig.tmp");
    match std::fs::remove_file(&tmp) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            return Err(e).with_context(|| format!("remove {}", tmp.display()));
        }
        _ => {}
    }
    let written = write_private_file(&tmp, uid, gid, content).and_then(|()| {
        std::fs::rename(&tmp, &target).with_context(|| format!("replace {}", target.display()))
    });
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written.map(|()| target)
}

/// Path of the AMD GPU CDI spec written for k0s's containerd.
const CDI_SPEC_PATH: &str = "/etc/cdi/amd.json";

/// Discover local AMD GPUs and write a CDI spec to `/etc/cdi` so k0s's containerd can inject
/// `amd.com/gpu` into pods. No-op when the node has no GPUs — containerd rejects
/// a device-empty spec. Atomic (temp + rename). NOTE: `amd.com/gpu` is also claimed by the ROCm
/// k8s-device-plugin; acceptable for Phase-2 containerd injection — a native spur-device-plugin is
/// a later milestone.
async fn write_cdi_spec() -> anyhow::Result<()> {
    let specs = spur_devices::discovery::discover_gpu_cdi();
    if specs.is_empty() {
        info!("no AMD GPUs discovered; not writing a CDI spec");
        return Ok(());
    }
    let count = specs.len();
    tokio::task::spawn_blocking(move || {
        crate::cdi_owner::write_specs(Path::new("/etc/cdi"), &specs)
    })
    .await
    .map_err(|e| anyhow::anyhow!("write CDI spec task failed: {e}"))??;
    info!(count, "wrote AMD GPU CDI spec(s) to /etc/cdi");
    Ok(())
}

/// Remove the CDI spec on teardown (best-effort).
async fn remove_cdi_spec() {
    let _ = tokio::fs::remove_file(CDI_SPEC_PATH).await;
}

/// k0s node status this agent surfaces to the controller on each heartbeat, for `spur_k8s_node_*`
/// metrics. `install_secs` is one-shot: `take_for_heartbeat` returns it once after an install, then
/// clears it, so the controller observes each install duration exactly once.
#[derive(Debug, Default)]
pub struct K0sNodeState {
    unit_active: AtomicBool,
    restart_count: AtomicU64,
    /// Milliseconds; `u64::MAX` sentinel means "nothing to report".
    install_ms: AtomicU64,
}

impl K0sNodeState {
    const NO_INSTALL: u64 = u64::MAX;

    pub fn new() -> Self {
        Self {
            unit_active: AtomicBool::new(false),
            restart_count: AtomicU64::new(0),
            install_ms: AtomicU64::new(Self::NO_INSTALL),
        }
    }

    fn set_unit_active(&self, active: bool) {
        self.unit_active.store(active, Ordering::Relaxed);
    }

    fn set_restart_count(&self, count: u64) {
        self.restart_count.store(count, Ordering::Relaxed);
    }

    fn record_install(&self, dur: Duration) {
        self.install_ms
            .store(dur.as_millis() as u64, Ordering::Relaxed);
    }

    /// Current unit-active + cumulative restarts, plus any pending one-shot install duration in
    /// seconds (0.0 once already drained). Called by the reporter per heartbeat.
    pub fn take_for_heartbeat(&self) -> (bool, u64, f64) {
        let install_ms = self.install_ms.swap(Self::NO_INSTALL, Ordering::Relaxed);
        let install_secs = if install_ms == Self::NO_INSTALL {
            0.0
        } else {
            install_ms as f64 / 1000.0
        };
        (
            self.unit_active.load(Ordering::Relaxed),
            self.restart_count.load(Ordering::Relaxed),
            install_secs,
        )
    }
}

/// RPC-driven owner of this node's k0s component. The spurctld controller
/// (`cluster_k8s`) drives it via the SlurmAgent Start/Stop/GetClusterComponentStatus RPCs. It
/// holds the currently-desired `ClusterSupervisor` and heals its unit from a background loop.
pub struct K0sAgent {
    k0s_binary: PathBuf,
    /// k0s release to install if the binary is missing (a tag or "latest").
    k0s_version: String,
    /// Directory k0s config + the join-token file are written to (`/etc/k0s`).
    config_dir: PathBuf,
    /// Storage provisioner SPUR ships ("local-path" or "none"); [`ClusterConfig::storage_provisioner`].
    storage_provisioner: String,
    /// On-node PV directory for local-path; [`ClusterConfig::local_path_dir`].
    local_path_dir: String,
    /// `[cluster].enabled` from this node's config. When false, `start()` refuses to touch
    /// systemd/k0s — the documented contract for the flag ([`ClusterConfig::enabled`]).
    enabled: bool,
    active: Mutex<Option<ClusterSupervisor>>,
    status: Arc<K0sNodeState>,
    jobs: ClusterJobStore,
    /// Where each cluster job's kubeconfig directory is installed.
    kubeconfig_root: PathBuf,
    /// Held across a stop's fence write and a start's final check plus unit start, so the two
    /// cannot interleave. Never held across a download or `k0s reset`.
    fence: Mutex<()>,
}

/// What `adopt_running_unit` found on the host.
enum AdoptOutcome {
    Running(ClusterSupervisor),
    /// A unit is active but spurd cannot take it over, so any recorded job may still apply.
    Unadoptable,
    NoUnit,
}

impl K0sAgent {
    /// Build from the `[cluster]` config so operators can override the k0s version + install path.
    /// (`ClusterConfig::default()` yields the pinned version + `/usr/local/bin/k0s`.)
    pub fn from_config(cfg: &spur_core::config::ClusterConfig) -> Self {
        Self {
            k0s_binary: PathBuf::from(&cfg.k0s_binary),
            k0s_version: cfg.k0s_version.clone(),
            config_dir: PathBuf::from("/etc/k0s"),
            storage_provisioner: cfg.storage_provisioner.clone(),
            local_path_dir: cfg.local_path_dir.clone(),
            enabled: cfg.enabled,
            active: Mutex::new(None),
            status: Arc::new(K0sNodeState::new()),
            jobs: ClusterJobStore::new(PathBuf::from(DEFAULT_STATE_DIR)),
            kubeconfig_root: PathBuf::from(spur_core::k8s_job::K8S_JOB_RUN_DIR),
            fence: Mutex::new(()),
        }
    }

    /// Where the cluster job record lives: spurd's state directory.
    pub fn set_state_dir(&mut self, state_dir: &Path) {
        self.jobs = ClusterJobStore::new(state_dir.to_path_buf());
    }

    #[cfg(test)]
    fn with_state_dir(mut self, state_dir: PathBuf) -> Self {
        self.set_state_dir(&state_dir);
        self
    }

    #[cfg(test)]
    fn with_kubeconfig_root(mut self, root: PathBuf) -> Self {
        self.kubeconfig_root = root;
        self
    }

    #[cfg(test)]
    pub(crate) fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
    }

    /// Shared node-status handle the reporter reads for `spur_k8s_node_*` heartbeat fields.
    pub fn node_state(&self) -> Arc<K0sNodeState> {
        self.status.clone()
    }

    /// A bare `ClusterSupervisor` for `role` (no config/token) — used to probe/stop the actual
    /// spurd-owned units by name when there is no tracked component.
    fn probe_supervisor(&self, role: ClusterRole) -> ClusterSupervisor {
        ClusterSupervisor::new(ClusterConfig {
            role,
            k0s_binary: self.k0s_binary.clone(),
            k0s_config: None,
            join_token_file: None,
            node_ip: None,
        })
    }

    /// Re-adopt an already-running spurd-owned k0s unit at startup. A spurd restart leaves the k0s
    /// systemd unit running (by design) but `active` empty, so `status()` would report `inactive`
    /// and `supervise()` would idle for a unit it owns. This probes the two unit names, and on the
    /// active one rebuilds the `ClusterSupervisor` from the unit's `ExecStart`. No-op (best-effort)
    /// when neither unit is active; call before spawning `supervise()`.
    pub async fn adopt_running_unit(&self) {
        let found = self.find_running_unit().await;
        self.adopt(found).await;
    }

    async fn adopt(&self, found: AdoptOutcome) {
        match found {
            AdoptOutcome::Running(sup) => {
                info!(
                    role = sup.role().as_str(),
                    "adopted already-running k0s unit on startup"
                );
                *self.active.lock().await = Some(sup);
            }
            AdoptOutcome::Unadoptable => {}
            AdoptOutcome::NoUnit => self.forget_owner().await,
        }
    }

    async fn find_running_unit(&self) -> AdoptOutcome {
        let mut unadoptable = false;
        // Controller & Single share k0scontroller.service; the ExecStart disambiguates them.
        for probe_role in [ClusterRole::Controller, ClusterRole::Worker] {
            let probe = self.probe_supervisor(probe_role);
            if !probe.unit_status_is(&["is-active"], "active").await {
                continue;
            }
            // Adopting rewrites the unit as spurd's on the next heal, so an operator's own k0s
            // would silently become spurd's and stoppable.
            if probe.unit_owner().await != UnitOwner::Spurd {
                info!(
                    unit = probe_role.unit_name(),
                    "found an active k0s unit spurd did not write; not adopting"
                );
                unadoptable = true;
                continue;
            }
            // At most one k0s unit runs per node.
            return match probe.read_cfg_from_unit().await {
                Ok(cfg) => AdoptOutcome::Running(ClusterSupervisor::new(cfg)),
                Err(e) => {
                    warn!(
                        unit = probe_role.unit_name(),
                        error = %e,
                        "found an active k0s unit but could not parse its ExecStart; not adopting"
                    );
                    AdoptOutcome::Unadoptable
                }
            };
        }
        if unadoptable {
            AdoptOutcome::Unadoptable
        } else {
            AdoptOutcome::NoUnit
        }
    }

    /// Start (or update) this node's k0s component. Writes the join token (0600) + k0s config to
    /// files, then reconciles the spurd-owned unit. Returns the resulting systemd active-state.
    /// The plaintext `join_token` is never logged.
    pub async fn start(
        &self,
        role: ClusterRole,
        join_token: Option<String>,
        k0s_config: Option<String>,
        node_ip: Option<String>,
        cluster_job_id: u32,
    ) -> anyhow::Result<String> {
        // Honor the documented `[cluster].enabled` contract ("spurd never touches systemd/k0s" when
        // false): refuse to install/write/enable/start k0s on a node whose operator disabled it, even
        // if the controller sends a StartClusterComponent RPC. (The handler surfaces this as
        // started=false with this message.)
        if !self.enabled {
            anyhow::bail!(
                "[cluster].enabled is false on this node; refusing to install or start k0s"
            );
        }
        if cluster_job_id != 0 {
            self.admit_start(cluster_job_id).await?;
        }
        // Make a fresh bare-metal node self-contained: install the pinned/configured k0s if the
        // binary is missing. No-op (no network) when it is already present. A failure here is fatal
        // to start — the systemd unit's ConditionFileIsExecutable would otherwise silently skip.
        let start_began = Instant::now();
        let did_install =
            match spur_update::k0s::ensure_k0s(&self.k0s_version, &self.k0s_binary).await {
                Ok(Some(info)) => {
                    info!(
                        version = %info.version,
                        path = %info.path.display(),
                        "installed k0s"
                    );
                    true
                }
                Ok(None) => false,
                Err(e) => anyhow::bail!(
                    "k0s not present at {} and auto-install (version {}) failed: {e}",
                    self.k0s_binary.display(),
                    self.k0s_version
                ),
            };

        tokio::fs::create_dir_all(&self.config_dir)
            .await
            .with_context(|| format!("create k0s config dir {}", self.config_dir.display()))?;
        let join_token_file = match join_token {
            Some(tok) => {
                let p = self.config_dir.join("token");
                write_secret_file(&p, tok.as_bytes()).await?;
                Some(p)
            }
            None => None,
        };
        let k0s_config = match k0s_config {
            Some(yaml) => {
                let p = self.config_dir.join("k0s.yaml");
                tokio::fs::write(&p, yaml).await?;
                Some(p)
            }
            None => None,
        };
        let cfg = ClusterConfig {
            role,
            k0s_binary: self.k0s_binary.clone(),
            k0s_config,
            join_token_file,
            node_ip,
        };
        // Worker/single nodes run pods, so write the GPU CDI spec before k0s starts (best-effort).
        if role != ClusterRole::Controller {
            if let Err(e) = write_cdi_spec().await {
                warn!(error = %e, "failed to write GPU CDI spec (continuing)");
            }
        }
        // Control-plane nodes (controller/single) run k0s's manifest deployer, so ship the storage
        // addon by writing its manifest there for k0s to apply (best-effort — a bad write must not
        // block the control plane). k0s bundles no storage, so without this a PVC workload hangs.
        if matches!(role, ClusterRole::Controller | ClusterRole::Single)
            && self.storage_provisioner == "local-path"
        {
            if let Err(e) = self.write_local_path_manifest().await {
                warn!(error = %e, "failed to write local-path storage manifest (continuing)");
            }
        }
        let sup = ClusterSupervisor::new(cfg);
        self.commit_start(cluster_job_id, || {
            self.bring_up(sup, did_install.then_some(start_began))
        })
        .await
    }

    /// Reconcile the unit and publish it as the active component.
    async fn bring_up(
        &self,
        sup: ClusterSupervisor,
        install_began: Option<Instant>,
    ) -> anyhow::Result<String> {
        sup.reconcile_once().await?;
        let state = sup.component_state().await;
        self.status.set_unit_active(state == "active");
        self.status
            .set_restart_count(sup.unit_restart_count().await);
        // Record the install→active span only when an install actually happened and the unit came
        // up, so a later start failure never emits a spurious sample.
        if let Some(began) = install_began.filter(|_| state == "active") {
            self.status.record_install(began.elapsed());
        }
        let role = sup.role();
        *self.active.lock().await = Some(sup);
        info!(role = role.as_str(), state = %state, "k0s component started");
        Ok(state)
    }

    /// First check of a cluster job's start: refuse it if the job was stopped here or the node
    /// belongs to someone else, otherwise record the job before anything is downloaded or started.
    async fn admit_start(&self, job: u32) -> anyhow::Result<()> {
        let _fence = self.fence.lock().await;
        let running = self.active.lock().await.is_some();
        let stopped = self
            .jobs
            .is_stopped(job)
            .context("read the stopped-job record")?;
        let recorded = self.jobs.owner().context("read the cluster job record")?;
        if let Some(refusal) = start_refusal(job, stopped, recorded, running) {
            return Err(refusal.into());
        }
        self.jobs.set_owner(job).context("record the cluster job")
    }

    /// Second check, immediately before the unit starts. It shares the fence with a stop's record
    /// write, so a start either sees the job stopped, or has started the unit and the stop that
    /// follows stops it.
    async fn commit_start<T, F, Fut>(&self, job: u32, launch: F) -> anyhow::Result<T>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = anyhow::Result<T>>,
    {
        if job == 0 {
            return launch().await;
        }
        let _fence = self.fence.lock().await;
        let stopped = self
            .jobs
            .is_stopped(job)
            .context("read the stopped-job record")?;
        if let Some(refusal) = start_refusal(job, stopped, None, false) {
            return Err(refusal.into());
        }
        launch().await
    }

    /// The cluster job this node's component belongs to; `None` for a legacy component.
    pub async fn cluster_job(&self) -> anyhow::Result<Option<u32>> {
        self.jobs.owner().context("read the cluster job record")
    }

    /// Forget the recorded job and remove its kubeconfig: its component is gone.
    async fn forget_owner(&self) {
        let _fence = self.fence.lock().await;
        let Ok(Some(job)) = self.jobs.owner() else {
            return;
        };
        self.release_job(job);
    }

    /// Caller holds the fence, so an install cannot recreate the directory behind the removal.
    fn release_job(&self, job: u32) {
        if let Err(e) = self.jobs.clear_owner() {
            warn!(job, error = %e, "could not clear the cluster job record");
        }
        let dir = self.kubeconfig_root.join(job.to_string());
        match std::fs::remove_dir_all(&dir) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                warn!(job, path = %dir.display(), error = %e, "could not remove the job's kubeconfig");
            }
            _ => {}
        }
    }

    /// Install the job's kubeconfig. Refused unless this node's component belongs to `job`; the
    /// content is a credential and is never logged.
    pub async fn install_kubeconfig(
        &self,
        job: u32,
        uid: u32,
        gid: u32,
        kubeconfig: &str,
    ) -> anyhow::Result<()> {
        let _fence = self.fence.lock().await;
        let recorded = self.jobs.owner().context("read the cluster job record")?;
        if recorded != Some(job) || job == 0 {
            return Err(JobRefused(format!(
                "this node's k0s component does not belong to cluster job {job}"
            ))
            .into());
        }
        let root = self.kubeconfig_root.clone();
        let content = kubeconfig.to_owned();
        let path = tokio::task::spawn_blocking(move || {
            install_kubeconfig_file(&root, job, uid, gid, &content)
        })
        .await
        .context("kubeconfig install task failed")??;
        info!(job, path = %path.display(), "installed the job's kubeconfig");
        Ok(())
    }

    /// Ship the local-path storage provisioner: render the manifest with the configured PV directory
    /// and write it into k0s's manifest-deployer dir, which the k0s controller applies + reconciles.
    /// Control-plane only (that is where the manifest deployer runs). Idempotent — overwrites.
    async fn write_local_path_manifest(&self) -> anyhow::Result<()> {
        let dir = Path::new(spur_core::k0s::K0S_MANIFESTS_DIR).join("local-path");
        tokio::fs::create_dir_all(&dir)
            .await
            .with_context(|| format!("create k0s manifests dir {}", dir.display()))?;
        let manifest = spur_core::k0s::k0s_local_path_manifest(&self.local_path_dir);
        let path = dir.join("local-path.yaml");
        tokio::fs::write(&path, manifest)
            .await
            .with_context(|| format!("write {}", path.display()))?;
        info!(
            path = %path.display(),
            data_dir = %self.local_path_dir,
            "shipped local-path storage manifest to k0s manifest deployer"
        );
        Ok(())
    }

    pub async fn stop_for_job(&self, reset: bool, job: u32) -> anyhow::Result<()> {
        self.stop_job_with(job, || self.stop(reset)).await
    }

    /// A stop for a cluster job first records that the job is stopped here, so a start still on its
    /// way cannot bring the unit back afterwards, then stops the component only if it is the
    /// job's. A job id of 0 is the legacy stop: whatever runs is stopped, and nothing is fenced.
    async fn stop_job_with<F, Fut>(&self, job: u32, stop: F) -> anyhow::Result<()>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = anyhow::Result<()>>,
    {
        if job == 0 {
            stop().await?;
            self.forget_owner().await;
            return Ok(());
        }
        let (recorded, running) = {
            let _fence = self.fence.lock().await;
            self.jobs
                .record_stopped(job)
                .context("record the stopped job")?;
            let recorded = self.jobs.owner().context("read the cluster job record")?;
            (recorded, self.active.lock().await.is_some())
        };
        match plan_stop(job, recorded, running) {
            StopPlan::Refuse(refusal) => Err(refusal.into()),
            StopPlan::NothingToStop => Ok(()),
            StopPlan::Stop => {
                stop().await?;
                let _fence = self.fence.lock().await;
                if self.jobs.owner().ok().flatten() == Some(job) {
                    self.release_job(job);
                }
                Ok(())
            }
        }
    }

    /// Stop + disable this node's component (optionally `k0s reset`). If there is no tracked
    /// component (e.g. spurd restarted and adoption found/parsed nothing), it still stops/resets any
    /// spurd-owned k0s unit present on the host — so `down --reset` is never silently a no-op.
    pub async fn stop(&self, reset: bool) -> anyhow::Result<()> {
        // Take the supervisor out under the lock, then do the (blocking) stop OUTSIDE it so
        // concurrent status/start RPCs aren't serialized behind the seconds-long systemctl/k0s IO.
        let taken = self.active.lock().await.take();
        let stopped = match &taken {
            Some(sup) => sup.stop(reset).await,
            None => self.stop_untracked(reset).await,
        };
        if let Err(e) = stopped {
            if let Some(sup) = taken.filter(|_| unit_left_running(&e)) {
                self.active.lock().await.get_or_insert(sup);
            }
            return Err(e);
        }
        // Only after a successful stop — supervise() won't refresh this once `active` is empty.
        self.status.set_unit_active(false);
        remove_cdi_spec().await;
        info!(reset, "k0s component stopped");
        Ok(())
    }

    /// Teardown when no component is tracked (e.g. spurd restarted). A unit whose writer cannot
    /// be told is treated as spurd's, so teardown fails closed; one spurd did not write is left
    /// alone, and a running one blocks `k0s reset`, which would wipe its state.
    async fn stop_untracked(&self, reset: bool) -> anyhow::Result<()> {
        let mut ours = Vec::new();
        let mut foreign_running = false;
        for role in [ClusterRole::Controller, ClusterRole::Worker] {
            let probe = self.probe_supervisor(role);
            match probe.unit_owner().await {
                UnitOwner::Spurd | UnitOwner::Unknown => ours.push(probe),
                UnitOwner::Foreign => {
                    foreign_running |= probe.unit_status_is(&["is-active"], "active").await;
                }
                UnitOwner::Absent => {}
            }
        }
        for probe in &ours {
            probe.disable_and_confirm().await?;
        }
        if !reset {
            return Ok(());
        }
        if foreign_running {
            anyhow::bail!("a k0s unit spurd did not write is running; not running k0s reset");
        }
        // Same purge-after-failed-reset rule as `reset_and_purge`. The probe supervisor carries no
        // token path, so the token is removed directly.
        let reset_result = self
            .probe_supervisor(ClusterRole::Controller)
            .k0s_reset()
            .await;
        for probe in &ours {
            probe.purge_unit().await;
        }
        let _ = tokio::fs::remove_file(self.config_dir.join("token")).await;
        reset_result
    }

    /// Mint a k0s join token on this (control-plane) node via `k0s token create`. Returns the
    /// plaintext token (bearer secret — never logged). Errors on a non-control-plane node or before
    /// the k0s controller API is reachable; the controller retries on the next reconcile tick.
    pub async fn create_join_token(
        &self,
        role: &str,
        expiry_seconds: u64,
    ) -> anyhow::Result<String> {
        let mut cmd = Command::new(&self.k0s_binary);
        cmd.args(["token", "create", "--role", role]);
        if expiry_seconds > 0 {
            cmd.args(["--expiry", &format!("{expiry_seconds}s")]);
        }
        let out = cmd.output().await?;
        if !out.status.success() {
            anyhow::bail!(
                "k0s token create --role {role} failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        let token = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if token.is_empty() {
            anyhow::bail!("k0s token create returned an empty token");
        }
        info!(role, "minted k0s join token"); // token value never logged
        Ok(token)
    }

    /// Read the admin kubeconfig on this (control-plane) node via `k0s kubeconfig admin`. Returns
    /// the YAML. Errors on a non-control-plane node (no local admin credentials).
    pub async fn admin_kubeconfig(&self) -> anyhow::Result<String> {
        let out = Command::new(&self.k0s_binary)
            .args(["kubeconfig", "admin"])
            .output()
            .await?;
        if !out.status.success() {
            anyhow::bail!(
                "k0s kubeconfig admin failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        let kubeconfig = String::from_utf8_lossy(&out.stdout).to_string();
        if kubeconfig.trim().is_empty() {
            anyhow::bail!("k0s kubeconfig admin returned empty output");
        }
        Ok(kubeconfig)
    }

    /// Mint a namespace-scoped kubeconfig on this (control-plane) node: ensure `service_account`
    /// exists in `namespace`, mint a bound token for it (`k0s kubectl create token`), and template a
    /// kubeconfig with the admin cluster CA + server scoped to that namespace. The namespace + its
    /// RBAC are expected to exist (created by the operator's quota reconciler). Token never logged.
    pub async fn user_kubeconfig(
        &self,
        user: &str,
        namespace: &str,
        service_account: &str,
    ) -> anyhow::Result<String> {
        // Fail closed: this is the token-minting boundary. Empty inputs must never reach kubectl,
        // where they could scope a token to an unintended namespace/SA.
        if user.is_empty() || namespace.is_empty() || service_account.is_empty() {
            anyhow::bail!(
                "user_kubeconfig requires non-empty user, namespace, and service_account"
            );
        }
        // Ensure the ServiceAccount exists — idempotent (an already-existing SA is fine).
        let create = Command::new(&self.k0s_binary)
            .args([
                "kubectl",
                "create",
                "serviceaccount",
                service_account,
                "-n",
                namespace,
            ])
            .output()
            .await?;
        if !create.status.success() {
            let err = String::from_utf8_lossy(&create.stderr);
            if !err.contains("AlreadyExists") && !err.contains("already exists") {
                anyhow::bail!(
                    "create serviceaccount {service_account} in {namespace} failed: {}",
                    err.trim()
                );
            }
        }
        // Mint a bound (rotatable) token for the ServiceAccount.
        let tok = Command::new(&self.k0s_binary)
            .args([
                "kubectl",
                "create",
                "token",
                service_account,
                "-n",
                namespace,
                "--duration=8760h",
            ])
            .output()
            .await?;
        if !tok.status.success() {
            anyhow::bail!(
                "create token for {service_account} in {namespace} failed: {}",
                String::from_utf8_lossy(&tok.stderr).trim()
            );
        }
        let token = String::from_utf8_lossy(&tok.stdout).trim().to_string();
        if token.is_empty() {
            anyhow::bail!("k0s kubectl create token returned empty output");
        }
        // Reuse the admin kubeconfig for the cluster CA + server URL.
        let (ca, server) = parse_cluster_ca_server(&self.admin_kubeconfig().await?)?;
        info!(user, namespace, service_account, "minted scoped kubeconfig");
        Ok(build_scoped_kubeconfig(
            &ca,
            &server,
            &token,
            service_account,
            namespace,
        ))
    }

    /// Cordon then drain a k8s node via `k0s kubectl` (run on a control-plane node). Cordon marks it
    /// unschedulable; drain evicts pods PDB-aware, skipping DaemonSets and deleting emptyDir data.
    /// `force` adds `--force --disable-eviction` (bypass PDBs — data-loss risk) for a stuck drain.
    /// Returns Ok(()) only when cordon + drain succeed. Deleting the Node object is a separate step
    /// (`delete_node`) the controller runs AFTER stopping the component, so the kubelet can't
    /// re-register an uncordoned node in the gap.
    pub async fn drain_node(
        &self,
        node: &str,
        timeout_secs: u32,
        force: bool,
    ) -> anyhow::Result<()> {
        if node.is_empty() {
            anyhow::bail!("drain_node requires a non-empty node name");
        }
        let cordon = Command::new(&self.k0s_binary)
            .args(["kubectl", "cordon", node])
            .output()
            .await?;
        if !cordon.status.success() {
            anyhow::bail!(
                "k0s kubectl cordon {node} failed: {}",
                String::from_utf8_lossy(&cordon.stderr).trim()
            );
        }
        let timeout = if timeout_secs == 0 { 120 } else { timeout_secs };
        let mut args: Vec<String> = vec![
            "kubectl".into(),
            "drain".into(),
            node.to_string(),
            "--ignore-daemonsets".into(),
            "--delete-emptydir-data".into(),
            format!("--timeout={timeout}s"),
        ];
        if force {
            args.push("--force".into());
            args.push("--disable-eviction".into());
        }
        let drain = Command::new(&self.k0s_binary).args(&args).output().await?;
        if !drain.status.success() {
            anyhow::bail!(
                "k0s kubectl drain {node} failed: {}",
                String::from_utf8_lossy(&drain.stderr).trim()
            );
        }
        info!(node, force, "k8s node cordoned + drained");
        Ok(())
    }

    /// Delete a k8s Node object via `k0s kubectl delete node --ignore-not-found` (control-plane node).
    /// The controller calls this only AFTER the node's component is stopped, so the kubelet is gone
    /// and cannot re-register a fresh (uncordoned) Node. Tolerant of an absent node so a re-run is
    /// idempotent.
    pub async fn delete_node(&self, node: &str) -> anyhow::Result<()> {
        if node.is_empty() {
            anyhow::bail!("delete_node requires a non-empty node name");
        }
        let del = Command::new(&self.k0s_binary)
            .args(["kubectl", "delete", "node", node, "--ignore-not-found"])
            .output()
            .await?;
        if !del.status.success() {
            anyhow::bail!(
                "k0s kubectl delete node {node} failed: {}",
                String::from_utf8_lossy(&del.stderr).trim()
            );
        }
        info!(node, "k8s node object deleted");
        Ok(())
    }

    /// The node's k0s component. When there is no tracked component, it probes the k0s unit
    /// names so a restarted spurd (before/without adoption) still reports the truth instead of a
    /// false `inactive`; `spurd_owned` says whether that unit is one spurd wrote.
    pub async fn status(&self) -> ComponentStatus {
        // Snapshot out of the lock, then query systemctl OUTSIDE it (avoids serializing RPCs).
        let tracked = self.active.lock().await.clone();
        if let Some(sup) = tracked {
            return ComponentStatus {
                role: sup.role().as_str().to_string(),
                state: sup.component_state().await,
                enabled: sup.unit_status_is(&["is-enabled"], "enabled").await,
                spurd_owned: sup.unit_owner().await == UnitOwner::Spurd,
            };
        }
        // Untracked: report a running k0s unit if there is one (Controller/Single share a unit
        // name — reported as "controller"). Controller first: an untracked stop disables both
        // units, so a node running both must read as one the controller refuses to stop.
        for role in [ClusterRole::Controller, ClusterRole::Worker] {
            let probe = self.probe_supervisor(role);
            let state = probe.component_state().await;
            if state != "inactive" && state != "unknown" {
                return ComponentStatus {
                    role: role.as_str().to_string(),
                    state,
                    enabled: probe.unit_status_is(&["is-enabled"], "enabled").await,
                    spurd_owned: probe.unit_owner().await == UnitOwner::Spurd,
                };
            }
        }
        ComponentStatus {
            state: "inactive".to_string(),
            ..Default::default()
        }
    }

    /// Background heal loop: keep the active component's unit reconciled. Spawned from spurd
    /// `main()`; idle (no-op) until a `start` sets an active component.
    pub async fn supervise(self: Arc<Self>) {
        let mut interval = tokio::time::interval(Duration::from_secs(30));
        loop {
            interval.tick().await;
            // Snapshot the supervisor, then reconcile OUTSIDE the lock (reconcile shells out + does
            // filesystem IO; holding the lock would serialize concurrent start/stop/status RPCs).
            let sup = self.active.lock().await.clone();
            if let Some(sup) = sup {
                if let Err(e) = sup.reconcile_once().await {
                    warn!(error = %e, "k0s component reconcile failed");
                }
                self.status
                    .set_unit_active(sup.unit_status_is(&["is-active"], "active").await);
                self.status
                    .set_restart_count(sup.unit_restart_count().await);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn node_state_install_duration_is_one_shot() {
        let state = K0sNodeState::new();
        state.set_unit_active(true);
        state.set_restart_count(3);
        state.record_install(Duration::from_millis(2500));

        let (active, restarts, install) = state.take_for_heartbeat();
        assert!(active);
        assert_eq!(restarts, 3);
        assert_eq!(install, 2.5);

        // Drained: a second read reports 0 install seconds but retains active/restarts.
        let (active2, restarts2, install2) = state.take_for_heartbeat();
        assert!(active2);
        assert_eq!(restarts2, 3);
        assert_eq!(install2, 0.0);
    }

    #[test]
    fn node_state_defaults_report_nothing_pending() {
        let (active, restarts, install) = K0sNodeState::new().take_for_heartbeat();
        assert!(!active);
        assert_eq!(restarts, 0);
        assert_eq!(install, 0.0);
    }

    #[tokio::test]
    async fn purge_unit_removes_unit_file_and_token() {
        let dir = tempfile::TempDir::new().unwrap();
        let unit_dir = dir.path().join("systemd");
        tokio::fs::create_dir_all(&unit_dir).await.unwrap();
        let token = dir.path().join("token");
        tokio::fs::write(&token, b"secret").await.unwrap();

        let sup = ClusterSupervisor {
            cfg: ClusterConfig {
                role: ClusterRole::Worker,
                k0s_binary: PathBuf::from("/usr/local/bin/k0s"),
                k0s_config: None,
                join_token_file: Some(token.clone()),
                node_ip: None,
            },
            unit_dir: unit_dir.clone(),
        };
        // Simulate the installed unit file.
        let unit_path = unit_dir.join(sup.unit_file_name());
        tokio::fs::write(&unit_path, b"[Unit]\n").await.unwrap();

        sup.purge_unit().await;

        assert!(
            !unit_path.exists(),
            "purge_unit must remove the spurd-owned unit file"
        );
        assert!(
            !token.exists(),
            "purge_unit must remove the join token so the node can't rejoin"
        );
    }

    #[test]
    fn renders_controller_unit_with_validated_directives() {
        let sup = ClusterSupervisor::new(ClusterConfig {
            role: ClusterRole::Single,
            k0s_binary: PathBuf::from("/usr/local/bin/k0s"),
            k0s_config: None,
            join_token_file: None,
            node_ip: None,
        });
        let unit = sup.render_unit();
        assert!(unit.contains("ExecStart=/usr/local/bin/k0s controller --single=true"));
        // The directives that make a spurd-owned k0s unit behave correctly.
        assert!(unit.contains("KillMode=process"));
        assert!(unit.contains("Delegate=yes"));
        assert!(unit.contains("Restart=always"));
        // Units already on disk carry this exact text; changing it would disown them.
        assert!(unit.contains("Description=k0s k0scontroller (managed by spurd)\n"));
        // k0s does not sd_notify: the unit must NOT be Type=notify (default simple is correct).
        assert!(!unit.contains("Type=notify"));
        assert_eq!(sup.unit_file_name(), "k0scontroller.service");
    }

    #[test]
    fn a_failed_stop_keeps_its_supervisor_only_while_the_unit_runs() {
        let still_up: anyhow::Error = StillActive("k0sworker.service".into()).into();
        assert!(unit_left_running(&still_up));
        assert!(unit_left_running(&still_up.context("stop k0s")));
        let reset_failed = anyhow::anyhow!("k0s reset failed: exit status 1");
        assert!(!unit_left_running(&reset_failed));
    }

    #[test]
    fn only_units_spurd_rendered_count_as_spurd_owned() {
        let ours = ClusterSupervisor::new(ClusterConfig {
            role: ClusterRole::Worker,
            k0s_binary: PathBuf::from("/usr/local/bin/k0s"),
            k0s_config: None,
            join_token_file: None,
            node_ip: None,
        })
        .render_unit();
        assert!(is_spurd_unit(&ours));
        let k0s_install = "[Unit]\nDescription=k0s - Zero Friction Kubernetes\n\n[Service]\n\
                           ExecStart=/usr/local/bin/k0s worker --token-file=/etc/k0s/token\n";
        assert!(!is_spurd_unit(k0s_install));
        let mentioned_elsewhere = "[Unit]\nDescription=my k0s\n# (managed by spurd) once\n";
        assert!(!is_spurd_unit(mentioned_elsewhere));
    }

    #[test]
    fn worker_unit_carries_config_and_token() {
        let sup = ClusterSupervisor::new(ClusterConfig {
            role: ClusterRole::Worker,
            k0s_binary: PathBuf::from("/usr/local/bin/k0s"),
            k0s_config: Some(PathBuf::from("/etc/k0s/k0s.yaml")),
            join_token_file: Some(PathBuf::from("/etc/k0s/token")),
            node_ip: Some("10.44.0.2".to_string()),
        });
        let unit = sup.render_unit();
        assert!(unit.contains("k0s worker"));
        assert!(unit.contains("--config=/etc/k0s/k0s.yaml"));
        assert!(unit.contains("--token-file=/etc/k0s/token"));
        assert!(unit.contains("--kubelet-extra-args=--node-ip=10.44.0.2"));
        assert_eq!(sup.unit_file_name(), "k0sworker.service");
    }

    #[test]
    fn parse_execstart_recovers_role_and_paths() {
        let single = parse_execstart("/usr/local/bin/k0s controller --single=true").unwrap();
        assert_eq!(single.role, ClusterRole::Single);
        assert_eq!(single.k0s_binary, PathBuf::from("/usr/local/bin/k0s"));
        assert!(single.k0s_config.is_none() && single.join_token_file.is_none());

        let ctrl = parse_execstart("/opt/k0s controller --config=/etc/k0s/k0s.yaml").unwrap();
        assert_eq!(ctrl.role, ClusterRole::Controller);
        assert_eq!(ctrl.k0s_binary, PathBuf::from("/opt/k0s"));
        assert_eq!(ctrl.k0s_config, Some(PathBuf::from("/etc/k0s/k0s.yaml")));

        let worker = parse_execstart(
            "/usr/local/bin/k0s worker --token-file=/etc/k0s/token --kubelet-extra-args=--node-ip=10.44.0.2",
        )
        .unwrap();
        assert_eq!(worker.role, ClusterRole::Worker);
        assert_eq!(
            worker.join_token_file,
            Some(PathBuf::from("/etc/k0s/token"))
        );
        assert_eq!(worker.node_ip.as_deref(), Some("10.44.0.2"));

        assert!(parse_execstart("").is_err());
        assert!(parse_execstart("/usr/local/bin/k0s bogus").is_err());
    }

    /// The adopt path must re-render an *identical* unit, so a rendered ExecStart must parse back
    /// into a cfg whose re-render matches (otherwise reconcile_once would rewrite the file).
    #[test]
    fn execstart_render_parse_roundtrip() {
        for cfg in [
            ClusterConfig {
                role: ClusterRole::Single,
                k0s_binary: PathBuf::from("/usr/local/bin/k0s"),
                k0s_config: None,
                join_token_file: None,
                node_ip: None,
            },
            ClusterConfig {
                role: ClusterRole::Worker,
                k0s_binary: PathBuf::from("/usr/local/bin/k0s"),
                k0s_config: Some(PathBuf::from("/etc/k0s/k0s.yaml")),
                join_token_file: Some(PathBuf::from("/etc/k0s/token")),
                node_ip: Some("10.44.0.2".to_string()),
            },
        ] {
            let unit = ClusterSupervisor::new(cfg.clone()).render_unit();
            let exec = unit
                .lines()
                .find_map(|l| l.trim().strip_prefix("ExecStart="))
                .unwrap();
            let parsed = parse_execstart(exec).unwrap();
            assert_eq!(parsed.role, cfg.role);
            assert_eq!(parsed.k0s_binary, cfg.k0s_binary);
            assert_eq!(parsed.k0s_config, cfg.k0s_config);
            assert_eq!(parsed.join_token_file, cfg.join_token_file);
            assert_eq!(parsed.node_ip, cfg.node_ip);
            // Re-rendered unit is byte-identical -> reconcile stays a no-op.
            assert_eq!(ClusterSupervisor::new(parsed).render_unit(), unit);
        }
    }

    /// Live de-risk: exercises the real reconcile against systemd + k0s. Gated behind
    /// `SPUR_CLUSTER_DERISK=1` and requires root on a Linux host with systemd + k0s installed
    /// (single-node). Run on shark-a:
    ///   sudo -E ~/.cargo/bin/cargo test -p spurd cluster::tests::derisk -- --ignored --nocapture
    #[tokio::test]
    #[ignore = "requires root + systemd + k0s; run explicitly on a Linux host"]
    async fn derisk_supervise_recovers_unit() {
        if std::env::var_os("SPUR_CLUSTER_DERISK").is_none() {
            eprintln!("skip: set SPUR_CLUSTER_DERISK=1 and run as root to exercise this");
            return;
        }
        let sup = ClusterSupervisor::new(ClusterConfig {
            role: ClusterRole::Single,
            k0s_binary: PathBuf::from("/usr/local/bin/k0s"),
            k0s_config: None,
            join_token_file: None,
            node_ip: None,
        });

        // 1. Fresh apply: unit written, enabled, active.
        sup.reconcile_once().await.expect("initial reconcile");
        assert!(
            sup.unit_status_is(&["is-active"], "active").await,
            "active after reconcile"
        );
        assert!(
            sup.unit_status_is(&["is-enabled"], "enabled").await,
            "enabled after reconcile"
        );

        // 2. Out-of-band disable+stop -> reconcile must restore (Restart= does NOT cover this).
        sup.systemctl(&["disable", "--now", &sup.unit_file_name()])
            .await
            .expect("disable");
        assert!(
            !sup.unit_status_is(&["is-active"], "active").await,
            "stopped after disable --now"
        );
        sup.reconcile_once().await.expect("reconcile after disable");
        assert!(
            sup.unit_status_is(&["is-active"], "active").await,
            "reconcile restarts a stopped unit"
        );
        assert!(
            sup.unit_status_is(&["is-enabled"], "enabled").await,
            "reconcile re-enables"
        );

        // 3. Delete the unit file -> reconcile must re-write it.
        tokio::fs::remove_file(sup.unit_path()).await.ok();
        sup.systemctl(&["daemon-reload"]).await.ok();
        sup.reconcile_once().await.expect("reconcile after delete");
        assert!(
            sup.unit_path().exists(),
            "reconcile re-writes a deleted unit file"
        );
        assert!(
            sup.unit_status_is(&["is-active"], "active").await,
            "active again after re-write"
        );
    }

    #[tokio::test]
    async fn reset_and_purge_removes_token_even_when_k0s_reset_fails() {
        // Regression: `down --reset` must purge the spurd-owned unit + join token even if `k0s reset`
        // fails (e.g. a broken/half-installed k0s binary). A surviving token was minted against the
        // torn-down CA, so the node fails its next join with a kubernetes-ca verification error. The
        // reset failure must still be surfaced (Err), but only AFTER the purge. Drives
        // `reset_and_purge` directly so no systemd/k0s host state is touched (`k0s reset` fails via a
        // non-existent binary; `purge_unit`'s trailing daemon-reload is best-effort/ignored).
        let dir = tempfile::TempDir::new().unwrap();
        let unit_dir = dir.path().join("systemd");
        tokio::fs::create_dir_all(&unit_dir).await.unwrap();
        let token = dir.path().join("token");
        tokio::fs::write(&token, b"stale-ca-token").await.unwrap();

        let sup = ClusterSupervisor {
            cfg: ClusterConfig {
                role: ClusterRole::Worker,
                // Non-existent binary: `k0s reset` fails deterministically without touching the host.
                k0s_binary: dir.path().join("no-such-k0s"),
                k0s_config: None,
                join_token_file: Some(token.clone()),
                node_ip: None,
            },
            unit_dir: unit_dir.clone(),
        };
        let unit_path = unit_dir.join(sup.unit_file_name());
        tokio::fs::write(&unit_path, b"[Unit]\n").await.unwrap();

        let result = sup.reset_and_purge().await;

        assert!(
            result.is_err(),
            "a failed `k0s reset` must be surfaced, not swallowed"
        );
        assert!(
            !token.exists(),
            "the join token must be purged even when `k0s reset` fails"
        );
        assert!(
            !unit_path.exists(),
            "the spurd-owned unit must be purged even when `k0s reset` fails"
        );
    }

    #[tokio::test]
    async fn stop_clears_unit_active_even_with_no_tracked_supervisor() {
        let agent = K0sAgent::from_config(&spur_core::config::ClusterConfig::default());
        agent.status.set_unit_active(true);

        agent.stop(false).await.unwrap();

        let (active, _, _) = agent.status.take_for_heartbeat();
        assert!(
            !active,
            "stop() must clear unit_active so heartbeats stop reporting node_up=1"
        );
    }

    #[tokio::test]
    async fn user_kubeconfig_fails_closed_on_empty_inputs() {
        let agent = K0sAgent::from_config(&spur_core::config::ClusterConfig::default());
        for (user, ns, sa) in [
            ("", "spur-acct-x", "spur-user-y"),
            ("u", "", "spur-user-y"),
            ("u", "spur-acct-x", ""),
        ] {
            let err = agent
                .user_kubeconfig(user, ns, sa)
                .await
                .expect_err("empty input must fail closed before minting a token");
            assert!(
                err.to_string().contains("non-empty"),
                "unexpected error: {err}"
            );
        }
    }

    fn job_agent(dir: &Path) -> K0sAgent {
        K0sAgent::from_config(&spur_core::config::ClusterConfig::default())
            .with_state_dir(dir.join("state"))
            .with_kubeconfig_root(dir.join("run").join("k8s"))
    }

    fn marker_supervisor() -> ClusterSupervisor {
        ClusterSupervisor::new(ClusterConfig {
            role: ClusterRole::Single,
            k0s_binary: PathBuf::from("/nonexistent/k0s"),
            k0s_config: None,
            join_token_file: None,
            node_ip: None,
        })
    }

    /// A tracked component that no test ever asks systemd about: `stop_job_with` takes the stop
    /// as a closure, so the supervisor is only a marker that something is running.
    async fn mark_running(agent: &K0sAgent) {
        *agent.active.lock().await = Some(marker_supervisor());
    }

    fn was_refused(err: &anyhow::Error) -> bool {
        err.downcast_ref::<JobRefused>().is_some()
    }

    fn own_ids() -> (u32, u32) {
        (
            nix::unistd::geteuid().as_raw(),
            nix::unistd::getegid().as_raw(),
        )
    }

    #[tokio::test]
    async fn start_records_the_cluster_job_and_adoption_recovers_it() {
        let dir = tempfile::TempDir::new().unwrap();
        let first = job_agent(dir.path());
        first.admit_start(7).await.unwrap();
        assert_eq!(first.cluster_job().await.unwrap(), Some(7));

        // A restarted spurd is a fresh agent over the same state directory.
        let restarted = job_agent(dir.path());
        assert_eq!(restarted.cluster_job().await.unwrap(), Some(7));
        restarted
            .adopt(AdoptOutcome::Running(marker_supervisor()))
            .await;
        assert!(restarted.active.lock().await.is_some());
        assert_eq!(restarted.cluster_job().await.unwrap(), Some(7));

        // A unit spurd could not adopt may still be running, so its record stays.
        restarted.adopt(AdoptOutcome::Unadoptable).await;
        assert_eq!(restarted.cluster_job().await.unwrap(), Some(7));

        // No running unit at all: the record is stale.
        let after_reboot = job_agent(dir.path());
        after_reboot.adopt(AdoptOutcome::NoUnit).await;
        assert_eq!(after_reboot.cluster_job().await.unwrap(), None);
    }

    #[tokio::test]
    async fn start_for_a_job_already_stopped_here_is_refused() {
        let dir = tempfile::TempDir::new().unwrap();
        let agent = job_agent(dir.path());
        agent
            .stop_job_with(7, || async { Ok(()) })
            .await
            .expect("nothing is running, so the stop converges");

        let err = agent.admit_start(7).await.expect_err("job 7 was stopped");
        assert!(was_refused(&err), "{err:#}");
        assert!(err.to_string().contains("already stopped"), "{err:#}");
        assert_eq!(agent.cluster_job().await.unwrap(), None);
    }

    #[tokio::test]
    async fn start_for_a_second_cluster_job_is_refused_while_one_runs() {
        let dir = tempfile::TempDir::new().unwrap();
        let agent = job_agent(dir.path());
        agent.admit_start(7).await.unwrap();
        mark_running(&agent).await;

        agent
            .admit_start(7)
            .await
            .expect("a repeated start for the same job is idempotent");
        let err = agent
            .admit_start(8)
            .await
            .expect_err("job 7 holds the node");
        assert!(was_refused(&err), "{err:#}");
        assert!(err.to_string().contains("job 7"), "{err:#}");
        assert_eq!(agent.cluster_job().await.unwrap(), Some(7));

        let legacy_dir = tempfile::TempDir::new().unwrap();
        let legacy = job_agent(legacy_dir.path());
        mark_running(&legacy).await;
        let err = legacy
            .admit_start(9)
            .await
            .expect_err("a legacy cluster runs");
        assert!(was_refused(&err), "{err:#}");
        assert!(err.to_string().contains("not tied to a job"), "{err:#}");
        assert_eq!(legacy.cluster_job().await.unwrap(), None);
    }

    #[tokio::test]
    async fn stop_for_a_different_cluster_job_is_refused() {
        let dir = tempfile::TempDir::new().unwrap();
        let agent = job_agent(dir.path());
        agent.admit_start(7).await.unwrap();
        mark_running(&agent).await;

        let stopped_anything = AtomicBool::new(false);
        let err = agent
            .stop_job_with(8, || async {
                stopped_anything.store(true, Ordering::SeqCst);
                Ok(())
            })
            .await
            .expect_err("job 7 owns the component");
        assert!(was_refused(&err), "{err:#}");
        assert!(!stopped_anything.load(Ordering::SeqCst));
        assert!(agent.active.lock().await.is_some());
        assert_eq!(agent.cluster_job().await.unwrap(), Some(7));
    }

    #[tokio::test]
    async fn stop_with_zero_job_id_behaves_as_before() {
        let dir = tempfile::TempDir::new().unwrap();
        let agent = job_agent(dir.path());
        agent.admit_start(7).await.unwrap();
        mark_running(&agent).await;

        let failing = agent
            .stop_job_with(0, || async { Err(anyhow::anyhow!("systemctl said no")) })
            .await
            .expect_err("the stop's own failure is returned");
        assert!(!was_refused(&failing));
        assert_eq!(agent.cluster_job().await.unwrap(), Some(7));

        let stopped_anything = AtomicBool::new(false);
        agent
            .stop_job_with(0, || async {
                stopped_anything.store(true, Ordering::SeqCst);
                Ok(())
            })
            .await
            .expect("a zero job id stops whatever is recorded");
        assert!(stopped_anything.load(Ordering::SeqCst));
        assert!(agent.jobs.stopped().unwrap().is_empty());
    }

    #[tokio::test]
    async fn stop_for_a_job_with_nothing_running_succeeds() {
        let dir = tempfile::TempDir::new().unwrap();
        let agent = job_agent(dir.path());

        let stopped_anything = AtomicBool::new(false);
        agent
            .stop_job_with(5, || async {
                stopped_anything.store(true, Ordering::SeqCst);
                Ok(())
            })
            .await
            .expect("the controller's retry must converge");
        assert!(!stopped_anything.load(Ordering::SeqCst));
        assert!(agent.jobs.is_stopped(5).unwrap());
    }

    #[tokio::test]
    async fn stop_records_the_job_before_stopping_and_removes_its_kubeconfig() {
        let dir = tempfile::TempDir::new().unwrap();
        let agent = job_agent(dir.path());
        let (uid, gid) = own_ids();
        agent.admit_start(7).await.unwrap();
        mark_running(&agent).await;
        agent.install_kubeconfig(7, uid, gid, "kc").await.unwrap();
        let kubeconfig_dir = dir.path().join("run").join("k8s").join("7");
        assert!(kubeconfig_dir.join("kubeconfig").exists());

        let jobs = agent.jobs.clone();
        let failed = agent
            .stop_job_with(7, || async {
                assert!(jobs.is_stopped(7).unwrap(), "recorded before the stop runs");
                Err(anyhow::Error::from(StillActive(
                    "k0scontroller.service".into(),
                )))
            })
            .await;
        assert!(failed.is_err());
        assert!(
            kubeconfig_dir.exists(),
            "a failed stop keeps the job's state"
        );
        assert_eq!(agent.cluster_job().await.unwrap(), Some(7));

        mark_running(&agent).await;
        agent
            .stop_job_with(7, || async {
                assert!(jobs.is_stopped(7).unwrap());
                Ok(())
            })
            .await
            .unwrap();
        assert!(!kubeconfig_dir.exists());
        assert_eq!(agent.cluster_job().await.unwrap(), None);
    }

    #[tokio::test]
    async fn a_late_start_does_not_start_the_unit_after_its_job_was_stopped() {
        let dir = tempfile::TempDir::new().unwrap();
        let agent = job_agent(dir.path());

        // First check passes while the start is still downloading.
        agent.admit_start(7).await.unwrap();
        // The controller stops the cluster and frees the node.
        agent.stop_job_with(7, || async { Ok(()) }).await.unwrap();
        // The late start reaches its second check, immediately before the unit would start.
        let started = AtomicBool::new(false);
        let err = agent
            .commit_start(7, || async {
                started.store(true, Ordering::SeqCst);
                Ok(())
            })
            .await
            .expect_err("job 7 was stopped meanwhile");
        assert!(was_refused(&err), "{err:#}");
        assert!(!started.load(Ordering::SeqCst), "the unit must not start");
        assert_eq!(agent.cluster_job().await.unwrap(), None);

        // The other interleaving: the unit started first, so the stop that follows stops it.
        let other_dir = tempfile::TempDir::new().unwrap();
        let other = job_agent(other_dir.path());
        other.admit_start(8).await.unwrap();
        other
            .commit_start(8, || async {
                started.store(true, Ordering::SeqCst);
                Ok(())
            })
            .await
            .unwrap();
        assert!(started.load(Ordering::SeqCst));
        mark_running(&other).await;
        let stopped = AtomicBool::new(false);
        other
            .stop_job_with(8, || async {
                stopped.store(true, Ordering::SeqCst);
                Ok(())
            })
            .await
            .unwrap();
        assert!(stopped.load(Ordering::SeqCst));
    }

    #[test]
    fn stopped_job_list_keeps_the_newest_64() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = ClusterJobStore::new(dir.path().join("state"));
        for job in 1..=70 {
            store.record_stopped(job).unwrap();
        }
        let kept = store.stopped().unwrap();
        assert_eq!(kept.len(), STOPPED_JOBS_KEPT);
        assert_eq!(kept.first(), Some(&7));
        assert_eq!(kept.last(), Some(&70));
        assert!(!store.is_stopped(6).unwrap());
        assert!(store.is_stopped(7).unwrap());

        store.record_stopped(10).unwrap();
        let kept = store.stopped().unwrap();
        assert_eq!(kept.len(), STOPPED_JOBS_KEPT);
        assert_eq!(kept.last(), Some(&10));
        assert_eq!(kept.iter().filter(|&&j| j == 10).count(), 1);
    }

    #[test]
    fn install_kubeconfig_writes_an_owner_only_file() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().join("run").join("k8s");
        let (uid, gid) = own_ids();

        let path = install_kubeconfig_file(&root, 7, uid, gid, "first").unwrap();
        assert_eq!(path, root.join("7").join("kubeconfig"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "first");
        let file = std::fs::metadata(&path).unwrap();
        assert_eq!(file.permissions().mode() & 0o7777, 0o600);
        assert_eq!((file.uid(), file.gid()), (uid, gid));
        let job_dir = std::fs::metadata(root.join("7")).unwrap();
        assert_eq!(job_dir.permissions().mode() & 0o7777, 0o700);
        assert_eq!((job_dir.uid(), job_dir.gid()), (uid, gid));
        let parent = std::fs::metadata(&root).unwrap();
        assert_eq!(parent.permissions().mode() & 0o7777, 0o755);

        install_kubeconfig_file(&root, 7, uid, gid, "second").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "second");
        let entries = std::fs::read_dir(root.join("7")).unwrap().count();
        assert_eq!(entries, 1, "the temp file is renamed away");
    }

    #[test]
    fn install_kubeconfig_owner_needs_root_unless_unchanged() {
        assert!(can_assign_owner(0, 0, 1000, 1000));
        assert!(can_assign_owner(1000, 1000, 1000, 1000));
        assert!(!can_assign_owner(1000, 1000, 1001, 1000));
        assert!(!can_assign_owner(1000, 1000, 1000, 1001));
        let msg = owner_refusal(1000, 1000, 0, 0)
            .expect("not root")
            .to_string();
        assert!(msg.contains("must run as root"), "{msg}");
        assert!(owner_refusal(0, 0, 1000, 1000).is_none());
    }

    #[tokio::test]
    async fn install_kubeconfig_is_refused_for_another_job() {
        let dir = tempfile::TempDir::new().unwrap();
        let agent = job_agent(dir.path());
        let (uid, gid) = own_ids();

        let err = agent
            .install_kubeconfig(7, uid, gid, "secret-kc")
            .await
            .expect_err("no component belongs to job 7 yet");
        assert!(was_refused(&err), "{err:#}");

        agent.admit_start(7).await.unwrap();
        let err = agent
            .install_kubeconfig(8, uid, gid, "secret-kc")
            .await
            .expect_err("job 7 owns the component");
        assert!(was_refused(&err), "{err:#}");
        assert!(!format!("{err:#}").contains("secret-kc"));
        assert!(!dir.path().join("run").join("k8s").join("8").exists());

        agent
            .install_kubeconfig(7, uid, gid, "secret-kc")
            .await
            .unwrap();
        assert!(dir.path().join("run/k8s/7/kubeconfig").exists());
    }

    #[test]
    fn install_kubeconfig_refuses_a_symlinked_target() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().join("k8s");
        let elsewhere = dir.path().join("elsewhere");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        let (uid, gid) = own_ids();

        std::os::unix::fs::symlink(&elsewhere, root.join("7")).unwrap();
        let err = install_kubeconfig_file(&root, 7, uid, gid, "secret-kc")
            .expect_err("a symlinked job directory");
        assert!(err.to_string().contains("symlink"), "{err:#}");
        assert!(!format!("{err:#}").contains("secret-kc"));
        assert!(std::fs::read_dir(&elsewhere).unwrap().next().is_none());

        std::fs::remove_file(root.join("7")).unwrap();
        std::fs::create_dir(root.join("7")).unwrap();
        let victim = dir.path().join("victim");
        std::fs::write(&victim, "keep").unwrap();
        std::os::unix::fs::symlink(&victim, root.join("7").join("kubeconfig")).unwrap();
        let err = install_kubeconfig_file(&root, 7, uid, gid, "secret-kc")
            .expect_err("a symlinked kubeconfig");
        assert!(err.to_string().contains("symlink"), "{err:#}");
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep");
    }
}
