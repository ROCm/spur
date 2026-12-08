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

/// spurd's state directory when none is configured; the cluster job record lives under it.
const DEFAULT_STATE_DIR: &str = "/var/spool/spur";

/// Written into every unit spurd renders. `k0s install` uses the same unit names, so this is
/// the only way to tell spurd's k0s from an operator's.
const SPURD_UNIT_MARKER: &str = "(managed by spurd)";

/// Who wrote a k0s unit. `Unknown` is any failure to tell, which each caller resolves in its own
/// safe direction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UnitOwner {
    Absent,
    Spurd,
    Foreign,
    Unknown,
    /// The host has no `systemctl`, so there is no unit to speak of.
    NoSystemd,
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
    /// The cluster job the recorded owner is; 0 when no job owns the node's component.
    pub cluster_job: u32,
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
    /// `StartLimitIntervalSec`/`StartLimitBurst` in `[Unit]` (systemd ignores the interval in
    /// `[Service]`) bounds a hard crash-loop (a genuinely broken node stops hammering every
    /// `RestartSec`); the reconcile supervisor is the higher-level recovery authority and starts
    /// the unit again once the interval ends, so the limit adds backoff without a permanent
    /// lockout.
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
             StartLimitIntervalSec=300\n\
             StartLimitBurst=5\n\
             \n\
             [Service]\n\
             ExecStart={exec}\n\
             Restart=always\n\
             RestartSec=10\n\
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
        if !self.unit_status_known(&["is-enabled"], "enabled").await? {
            info!(unit = %self.unit_file_name(), "enabling unit");
            self.systemctl(&["enable", &self.unit_file_name()]).await?;
            changed = true;
        }

        // 3. Ensure active. systemd `Restart=always` handles process crashes; this catches a unit
        //    that was stopped/disabled out-of-band (which Restart= does not cover).
        if !self.unit_status_known(&["is-active"], "active").await? {
            info!(unit = %self.unit_file_name(), "unit not active; starting");
            self.systemctl(&["start", &self.unit_file_name()]).await?;
            changed = true;
        }

        Ok(changed)
    }

    async fn systemd_available(&self) -> bool {
        systemctl_output(&["--version"], SYSTEMCTL_PROBE_TIMEOUT)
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
        let out = systemctl_output(args, SYSTEMCTL_CONTROL_TIMEOUT).await?;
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
    /// (e.g. is-active -> "active", is-enabled -> "enabled"). `None` when the probe timed out:
    /// that says nothing about the unit.
    async fn unit_status(&self, verb: &[&str], expect: &str) -> Option<bool> {
        let unit = self.unit_file_name();
        let mut args: Vec<&str> = verb.to_vec();
        args.push(&unit);
        status_verdict(
            systemctl_output(&args, SYSTEMCTL_PROBE_TIMEOUT).await,
            expect,
        )
    }

    /// [`Self::unit_status`] where a timeout is an error, so a caller that would act on "no" skips.
    async fn unit_status_known(&self, verb: &[&str], expect: &str) -> anyhow::Result<bool> {
        let unit = self.unit_file_name();
        self.unit_status(verb, expect)
            .await
            .with_context(|| format!("timed out probing {unit}"))
    }

    /// [`Self::unit_status`] where a timeout reads as "no", for reporting that is not a safety check.
    async fn unit_status_is(&self, verb: &[&str], expect: &str) -> bool {
        self.unit_status(verb, expect).await.unwrap_or(false)
    }

    /// systemd active-state of the unit ("active"/"inactive"/"failed"/"activating"/"unknown");
    /// `None` when the probe timed out.
    async fn component_state_probe(&self) -> Option<String> {
        let unit = self.unit_file_name();
        let out = systemctl_output(
            &["show", &unit, "-p", "ActiveState", "--value"],
            SYSTEMCTL_PROBE_TIMEOUT,
        )
        .await;
        if timed_out(&out) {
            return None;
        }
        let state = out
            .ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .filter(|s| !s.is_empty());
        Some(state.unwrap_or_else(|| "unknown".to_string()))
    }

    async fn component_state(&self) -> String {
        let probed = self.component_state_probe().await;
        probed.unwrap_or_else(|| "unknown".to_string())
    }

    /// systemd `NRestarts` for the unit (cumulative auto-restarts); 0 when unknown/unavailable,
    /// `None` when the probe timed out.
    async fn unit_restart_count(&self) -> Option<u64> {
        let unit = self.unit_file_name();
        let out = systemctl_output(
            &["show", &unit, "-p", "NRestarts", "--value"],
            SYSTEMCTL_PROBE_TIMEOUT,
        )
        .await;
        if timed_out(&out) {
            return None;
        }
        Some(
            out.ok()
                .and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse().ok())
                .unwrap_or(0),
        )
    }

    /// Who wrote the unit systemd actually loaded. Reads `FragmentPath` rather than `unit_path`
    /// so a same-named unit installed elsewhere is judged by its own file.
    async fn unit_owner(&self) -> UnitOwner {
        let unit = self.unit_file_name();
        let out = match systemctl_output(
            &["show", &unit, "-p", "FragmentPath", "--value"],
            SYSTEMCTL_PROBE_TIMEOUT,
        )
        .await
        {
            Ok(out) => out,
            Err(e) => return probe_failure_owner(Some(&e), systemd_is_booted()),
        };
        if !out.status.success() {
            return probe_failure_owner(None, systemd_is_booted());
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
        self.disable_unit().await?;
        if !self.unit_is_stopped().await {
            return Err(StillActive(self.unit_file_name()).into());
        }
        Ok(())
    }

    /// Whether systemd reports the unit `inactive` or `failed`; a timeout, `deactivating` or any
    /// other state is not stopped.
    async fn unit_is_stopped(&self) -> bool {
        let unit = self.unit_file_name();
        stopped_verdict(systemctl_output(&["is-active", &unit], SYSTEMCTL_PROBE_TIMEOUT).await)
    }

    /// Purges even when `k0s reset` fails: a surviving token, minted against the torn-down CA,
    /// fails the node's next join. The reset error is returned after the purge.
    async fn reset_and_purge(&self) -> anyhow::Result<()> {
        let reset_result = self.k0s_reset().await;
        self.purge_unit().await;
        reset_result
    }

    /// `systemctl disable --now <unit>` — stop + remove the enable symlink. Idempotent (ignores an
    /// absent unit); a timeout is not, since the unit may still be stopping.
    async fn disable_unit(&self) -> anyhow::Result<()> {
        let unit = self.unit_file_name();
        let result = self.systemctl(&["disable", "--now", &unit]).await;
        disable_outcome(result, &unit)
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
        let out = tokio::time::timeout(
            K0S_RESET_TIMEOUT,
            Command::new(&self.cfg.k0s_binary)
                .arg("reset")
                .kill_on_drop(true)
                .output(),
        )
        .await
        .context("`k0s reset` timed out")?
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
/// spurd's state directory, not the unit file, which `reconcile_once` rewrites from `render_unit`.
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
            Err(e) => Err(std::io::Error::new(
                e.kind(),
                format!("{}: {e}", self.dir.join(name).display()),
            )),
        }
    }

    /// An unparseable file is an error: "no owner" means "not a job's component", so a damaged
    /// record must not read as one.
    fn owner(&self) -> std::io::Result<Option<u32>> {
        let Some(text) = self.read(OWNER_FILE)? else {
            return Ok(None);
        };
        let job: u32 = text.trim().parse().map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "{} does not hold a job id",
                    self.dir.join(OWNER_FILE).display()
                ),
            )
        })?;
        Ok((job != 0).then_some(job))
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

    /// Oldest first. A line that is not a job id is an error, never skipped: a damaged file
    /// would otherwise forget the fence.
    fn stopped(&self) -> std::io::Result<Vec<u32>> {
        let text = self.read(STOPPED_FILE)?.unwrap_or_default();
        text.lines()
            .map(|line| {
                line.trim().parse().map_err(|_| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!(
                            "{} has a line that is not a job id",
                            self.dir.join(STOPPED_FILE).display()
                        ),
                    )
                })
            })
            .collect()
    }

    fn is_stopped(&self, job: u32) -> std::io::Result<bool> {
        Ok(self.stopped()?.contains(&job))
    }

    /// Fails on a damaged file rather than rewriting it: the ids it held are the fence.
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

async fn dir_is_non_empty(dir: &Path) -> std::io::Result<bool> {
    let mut entries = match tokio::fs::read_dir(dir).await {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    Ok(entries.next_entry().await?.is_some())
}

fn owned_by_other_refusal(other: u32) -> JobRefused {
    JobRefused(format!(
        "this node's k0s component belongs to cluster job {other}"
    ))
}

fn foreign_component_refusal(job: u32) -> JobRefused {
    JobRefused(format!(
        "this node runs a k0s component that does not belong to cluster job {job}"
    ))
}

fn not_this_job_refusal(job: u32) -> JobRefused {
    JobRefused(format!(
        "this node's k0s component does not belong to cluster job {job}"
    ))
}

fn stopped_refusal(job: u32) -> JobRefused {
    JobRefused(format!(
        "cluster job {job} was already stopped on this node"
    ))
}

/// Why a start for `job` must not proceed, given what the node records.
fn start_refusal(
    job: u32,
    stopped: bool,
    recorded: Option<u32>,
    component_running: bool,
) -> Option<JobRefused> {
    if stopped {
        return Some(stopped_refusal(job));
    }
    match recorded {
        Some(other) if other != job => Some(owned_by_other_refusal(other)),
        None if component_running => Some(foreign_component_refusal(job)),
        _ => None,
    }
}

enum StopPlan {
    Refuse(JobRefused),
    NothingToStop,
    Stop,
}

/// What a stop for `job` does. Job 0 always stops; a component with no recorded job is the legacy
/// cluster's and is left alone; `rerun_reset` runs the recorded job's stop with no component.
fn plan_stop(
    job: u32,
    recorded: Option<u32>,
    component_present: bool,
    rerun_reset: bool,
) -> StopPlan {
    if job == 0 {
        return StopPlan::Stop;
    }
    match recorded {
        Some(other) if other != job => StopPlan::Refuse(JobRefused(format!(
            "this node's k0s component belongs to cluster job {other}, not job {job}"
        ))),
        Some(_) if component_present || rerun_reset => StopPlan::Stop,
        Some(_) => StopPlan::NothingToStop,
        None if component_present => StopPlan::Refuse(foreign_component_refusal(job)),
        None => StopPlan::NothingToStop,
    }
}

/// What a failed `systemctl` call says about the host: no binary or no systemd means no units; any
/// other failure may be transient, so the unit's owner is unknown.
fn probe_failure_owner(spawn_error: Option<&std::io::Error>, booted: bool) -> UnitOwner {
    let no_binary = spawn_error.is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound);
    if no_binary || !booted {
        UnitOwner::NoSystemd
    } else {
        UnitOwner::Unknown
    }
}

/// The standard check for "systemd is the running init".
fn systemd_is_booted() -> bool {
    systemd_runtime_dir_exists(Path::new("/run/systemd/system"))
}

fn systemd_runtime_dir_exists(dir: &Path) -> bool {
    dir.is_dir()
}

/// Whether a k0s unit is a live component of spurd's: enabled or not stopped. An unknown owner
/// counts, so the check fails closed and a retry converges.
fn unit_is_live(owner: UnitOwner, enabled: bool, active_state: &str) -> bool {
    match owner {
        UnitOwner::Absent | UnitOwner::Foreign | UnitOwner::NoSystemd => false,
        UnitOwner::Unknown => true,
        UnitOwner::Spurd => enabled || !matches!(active_state, "inactive" | "failed"),
    }
}

/// What the host says about the k0s units. `Undetermined` is a failed probe, which must not be
/// reported as a component that belongs to someone else.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UnitPresence {
    None,
    Live,
    Undetermined,
}

fn unit_presence(owner: UnitOwner, enabled: bool, active_state: &str) -> UnitPresence {
    match (owner, unit_is_live(owner, enabled, active_state)) {
        (UnitOwner::Unknown, _) => UnitPresence::Undetermined,
        (_, true) => UnitPresence::Live,
        (_, false) => UnitPresence::None,
    }
}

/// A positively identified live unit wins over one that could not be probed.
fn combine_presence(units: &[UnitObservation]) -> UnitPresence {
    let mut combined = UnitPresence::None;
    for unit in units {
        match unit_presence(unit.owner, unit.enabled, &unit.state) {
            UnitPresence::Live => return UnitPresence::Live,
            UnitPresence::Undetermined => combined = UnitPresence::Undetermined,
            UnitPresence::None => {}
        }
    }
    combined
}

/// The node's k0s unit state could not be read, so a start or stop cannot tell whether a
/// component belongs to its job. Retryable, unlike a `JobRefused`.
#[derive(Debug)]
pub struct UnitStateUndetermined;

impl std::fmt::Display for UnitStateUndetermined {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the node's k0s unit state could not be determined; retry")
    }
}

impl std::error::Error for UnitStateUndetermined {}

/// A stop is still tearing this node's component down, so a start would race its reset.
/// Retryable, unlike a `JobRefused`.
#[derive(Debug)]
pub struct TeardownInProgress;

impl std::fmt::Display for TeardownInProgress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a teardown is still running on this node; retry")
    }
}

impl std::error::Error for TeardownInProgress {}

/// One k0s unit as the host reports it.
struct UnitObservation {
    role: ClusterRole,
    owner: UnitOwner,
    enabled: bool,
    state: String,
}

impl UnitObservation {
    fn is_live(&self) -> bool {
        unit_is_live(self.owner, self.enabled, &self.state)
    }
}

enum AdoptPlan {
    Adopt(ClusterRole),
    KeepOwner,
    NoUnit,
}

/// A recorded job is stale only when no live spurd unit exists at all: a unit that is
/// restarting, enabled but not started yet, or not adoptable still belongs to its job.
fn adoption_plan(units: &[UnitObservation]) -> AdoptPlan {
    if let Some(unit) = units
        .iter()
        .find(|u| u.state == "active" && u.owner == UnitOwner::Spurd)
    {
        return AdoptPlan::Adopt(unit.role);
    }
    if units.iter().any(UnitObservation::is_live) {
        return AdoptPlan::KeepOwner;
    }
    AdoptPlan::NoUnit
}

/// An untracked component is adopted only for a recorded job that is not stopped here, and for
/// an RPC only when it is about that job. A node with no recorded job is left to startup adoption.
fn adoption_wanted(
    tracked: bool,
    recorded: Option<u32>,
    stopped: &[u32],
    asked: Option<u32>,
) -> bool {
    let Some(job) = recorded else {
        return false;
    };
    !tracked && !stopped.contains(&job) && asked.is_none_or(|asked| asked == job)
}

/// The heal loop leaves a stopped job's component alone; a component with no recorded job is
/// healed as before.
fn heal_tick_runs(recorded: Option<u32>, stopped: &[u32]) -> bool {
    match recorded {
        Some(job) => !stopped.contains(&job),
        None => true,
    }
}

/// `chown` to another owner needs root; handing a file to the caller's own ids does not.
fn can_assign_owner(euid: u32, egid: u32, uid: u32, gid: u32) -> bool {
    euid == 0 || (uid == euid && gid == egid)
}

fn owner_refusal(euid: u32, egid: u32, uid: u32, gid: u32) -> Option<&'static str> {
    (!can_assign_owner(euid, egid, uid, gid)).then_some(NOT_ROOT_REFUSAL)
}

/// An existing directory the job's user must walk through is trusted only when it is owned by
/// the process's own effective user (root in production) and nobody else can write to it.
fn public_dir_refusal(meta: &std::fs::Metadata, euid: u32) -> Option<&'static str> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    if !meta.is_dir() {
        return Some("is not a directory");
    }
    if meta.uid() != euid {
        return Some("is not owned by the agent's user");
    }
    (meta.permissions().mode() & 0o022 != 0).then_some("is writable by group or others")
}

/// Creates `path` and missing parents world-searchable regardless of umask, so the job's user can
/// reach its kubeconfig. An existing `path` and its parent are checked by `public_dir_refusal`.
fn create_public_dirs(path: &Path, euid: u32) -> std::io::Result<()> {
    create_public_dirs_from(path, euid, 0)
}

fn create_public_dirs_from(path: &Path, euid: u32, depth: u8) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    match std::fs::symlink_metadata(path) {
        Ok(_) if depth >= 2 => return Ok(()),
        Ok(meta) => {
            if let Some(why) = public_dir_refusal(&meta, euid) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!("{} {why}", path.display()),
                ));
            }
            return match path.parent() {
                Some(parent) if depth == 0 => create_public_dirs_from(parent, euid, 1),
                _ => Ok(()),
            };
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    if let Some(parent) = path.parent() {
        create_public_dirs_from(parent, euid, depth + 1)?;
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
    create_public_dirs(root, euid).with_context(|| format!("create {}", root.display()))?;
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

async fn discard_files(paths: &[PathBuf]) {
    for path in paths {
        match tokio::fs::remove_file(path).await {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                warn!(path = %path.display(), error = %e, "could not remove a file a refused start wrote");
            }
            _ => {}
        }
    }
}

/// Path of the AMD GPU CDI spec written for k0s's containerd.
const CDI_SPEC_PATH: &str = "/etc/cdi/amd.json";

/// Discover local AMD GPUs and write a CDI spec to `/etc/cdi` so k0s's containerd can inject
/// `amd.com/gpu` into pods. No-op when the node has no GPUs — containerd rejects
/// a device-empty spec. Atomic (temp + rename). NOTE: `amd.com/gpu` is also claimed by the ROCm
/// k8s-device-plugin; acceptable for Phase-2 containerd injection — a native spur-device-plugin is
/// a later milestone.
async fn write_cdi_spec() -> anyhow::Result<bool> {
    let specs = spur_devices::discovery::discover_gpu_cdi();
    if specs.is_empty() {
        info!("no AMD GPUs discovered; not writing a CDI spec");
        return Ok(false);
    }
    let count = specs.len();
    tokio::task::spawn_blocking(move || {
        crate::cdi_owner::write_specs(Path::new("/etc/cdi"), &specs)
    })
    .await
    .map_err(|e| anyhow::anyhow!("write CDI spec task failed: {e}"))??;
    info!(count, "wrote AMD GPU CDI spec(s) to /etc/cdi");
    Ok(true)
}

/// Records `spec` as written by this start only when `outcome` says a file was written.
fn record_cdi_write(written: &mut Vec<PathBuf>, outcome: anyhow::Result<bool>, spec: &Path) {
    match outcome {
        Ok(true) => written.push(spec.to_path_buf()),
        Ok(false) => {}
        Err(e) => warn!(error = %e, "failed to write GPU CDI spec (continuing)"),
    }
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

/// A job cluster's start holds the fence while it enables and starts the unit, and nothing can
/// cancel it, so a hung `systemctl` must not pin the fence.
const UNIT_START_TIMEOUT: Duration = Duration::from_secs(120);

/// Runs `step` for at most `limit`; a timeout fails naming `what`.
async fn within<T>(
    limit: Duration,
    what: &str,
    step: impl std::future::Future<Output = anyhow::Result<T>>,
) -> anyhow::Result<T> {
    tokio::time::timeout(limit, step)
        .await
        .map_err(|_| anyhow::anyhow!("timed out after {}s trying to {what}", limit.as_secs()))?
}

/// Bound on one read-only `systemctl` probe, which runs under the fence in the heal tick.
const SYSTEMCTL_PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// Bound on a `systemctl` that changes a unit; a stop's `disable --now` waits for the unit to end.
const SYSTEMCTL_CONTROL_TIMEOUT: Duration = Duration::from_secs(120);

/// Bound on `k0s reset`, which a stop runs holding the teardown lock.
const K0S_RESET_TIMEOUT: Duration = Duration::from_secs(600);

/// Bound on a whole heal tick, which holds the fence throughout.
const HEAL_STEP_TIMEOUT: Duration = Duration::from_secs(90);

/// Runs `systemctl` for at most `limit` and kills it on timeout, which fails with `TimedOut`.
async fn systemctl_output(args: &[&str], limit: Duration) -> std::io::Result<std::process::Output> {
    let run = Command::new("systemctl")
        .args(args)
        .kill_on_drop(true)
        .output();
    tokio::time::timeout(limit, run)
        .await
        .unwrap_or_else(|_| Err(std::io::ErrorKind::TimedOut.into()))
}

fn timed_out<T>(result: &std::io::Result<T>) -> bool {
    result
        .as_ref()
        .err()
        .is_some_and(|e| e.kind() == std::io::ErrorKind::TimedOut)
}

/// Whether the probe's stdout is `expect`; `None` for a timeout, any other failure reads as "no".
fn status_verdict(out: std::io::Result<std::process::Output>, expect: &str) -> Option<bool> {
    if timed_out(&out) {
        return None;
    }
    Some(
        out.map(|o| String::from_utf8_lossy(&o.stdout).trim() == expect)
            .unwrap_or(false),
    )
}

/// `is-active` printed `inactive` or `failed`. A spawn failure other than a timeout means no
/// `systemctl`, hence no unit to be running.
fn stopped_verdict(out: std::io::Result<std::process::Output>) -> bool {
    match out {
        Ok(o) => matches!(
            String::from_utf8_lossy(&o.stdout).trim(),
            "inactive" | "failed"
        ),
        Err(e) => e.kind() != std::io::ErrorKind::TimedOut,
    }
}

/// A failed `disable --now` is ignored (the unit may be absent) unless it timed out.
fn disable_outcome(result: anyhow::Result<()>, unit: &str) -> anyhow::Result<()> {
    let timed_out = result.as_ref().err().is_some_and(|e| {
        e.downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == std::io::ErrorKind::TimedOut)
    });
    if timed_out {
        return Err(StillActive(unit.to_string()).into());
    }
    Ok(())
}

/// A spurd unit whose enabled or active state could not be probed is of unknown owner, which
/// reads as an undetermined presence, never as no unit.
fn owner_after_probes(owner: UnitOwner, enabled: Option<bool>, state: Option<&str>) -> UnitOwner {
    if enabled.is_none() || state.is_none() {
        return UnitOwner::Unknown;
    }
    owner
}

/// Upper bound on one `kubectl get nodes`. The request timeout inside it is shorter so kubectl
/// reports its own failure first, and both stay under the controller's wait for this call.
const LIST_NODES_TIMEOUT: Duration = Duration::from_secs(10);

/// A node registered in the cluster's API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct K8sNode {
    pub name: String,
    pub ready: bool,
}

/// The name this node's kubelet registers under: the lowercased OS hostname, since k0s passes no
/// `--hostname-override`. Empty when the hostname cannot be read.
pub fn kubernetes_node_name() -> String {
    kubernetes_node_name_from(hostname::get)
}

fn kubernetes_node_name_from(os_hostname: impl FnOnce() -> std::io::Result<OsString>) -> String {
    os_hostname()
        .map(|name| name.to_string_lossy().to_lowercase())
        .unwrap_or_default()
}

fn list_nodes_args() -> Vec<String> {
    [
        "kubectl",
        "get",
        "nodes",
        "-o",
        "json",
        "--request-timeout=8s",
    ]
    .map(String::from)
    .to_vec()
}

async fn run_list_nodes(k0s_binary: PathBuf) -> anyhow::Result<String> {
    let output = tokio::time::timeout(
        LIST_NODES_TIMEOUT,
        Command::new(&k0s_binary)
            .args(list_nodes_args())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .context("k0s kubectl get nodes timed out")??;
    if !output.status.success() {
        anyhow::bail!(
            "k0s kubectl get nodes failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Why this node cannot list nodes at all: it runs no control-plane component.
fn control_plane_refusal(role: Option<ClusterRole>) -> Option<JobRefused> {
    match role {
        Some(ClusterRole::Controller | ClusterRole::Single) => None,
        _ => Some(JobRefused(
            "this node does not run a control-plane component".into(),
        )),
    }
}

/// Why a request for `job` must not be served, given the job this node's component records. Job 0
/// matches only a node with no record.
fn ownership_refusal(job: u32, recorded: Option<u32>) -> Option<JobRefused> {
    let expected = (job != 0).then_some(job);
    (recorded != expected).then(|| not_this_job_refusal(job))
}

/// Parses `kubectl get nodes -o json`. A node counts as Ready only when its `Ready` condition
/// is exactly `True`; blank output is an empty list.
fn parse_k8s_nodes(output: &str) -> anyhow::Result<Vec<K8sNode>> {
    #[derive(serde::Deserialize)]
    struct List {
        #[serde(default)]
        items: Vec<Item>,
    }
    #[derive(serde::Deserialize)]
    struct Item {
        metadata: Meta,
        #[serde(default)]
        status: Status,
    }
    #[derive(serde::Deserialize)]
    struct Meta {
        name: String,
    }
    #[derive(serde::Deserialize, Default)]
    struct Status {
        #[serde(default)]
        conditions: Vec<Condition>,
    }
    #[derive(serde::Deserialize)]
    struct Condition {
        #[serde(rename = "type")]
        kind: String,
        status: String,
    }

    if output.trim().is_empty() {
        return Ok(Vec::new());
    }
    let list: List = serde_json::from_str(output).context("parse kubectl node list")?;
    Ok(list
        .items
        .into_iter()
        .map(|item| K8sNode {
            ready: item
                .status
                .conditions
                .iter()
                .any(|c| c.kind == "Ready" && c.status == "True"),
            name: item.metadata.name,
        })
        .collect())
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
    job_store: std::sync::RwLock<ClusterJobStore>,
    /// Where each cluster job's kubeconfig directory is installed.
    kubeconfig_root: PathBuf,
    /// Where k0s keeps etcd, the CA and kubelet state.
    k0s_data_dir: PathBuf,
    /// Held across a stop's fence write and a start's final check plus unit start, so the two
    /// cannot interleave. Never held across a download or `k0s reset`.
    fence: Mutex<()>,
    /// Held for the whole of a stop's host effects (unit stop, reset, cleanup, release), so two
    /// stops never overlap and a start is refused meanwhile. Released on drop, never by a timeout.
    teardown: Mutex<()>,
    /// The one job cluster start in flight on this agent.
    start_slot: std::sync::Mutex<Option<InFlightStart>>,
    /// Test double: `Some(presence)` answers the live-unit probe; `host_guard` makes `start` and `stop`
    /// fail before reaching systemd, `k0s` or `/etc`; `host_probes_blocked` hides units from `status`.
    #[cfg(test)]
    host_double: Option<UnitPresence>,
    #[cfg(test)]
    blocked_host_probes: AtomicU64,
}

/// What `adopt_running_unit` found on the host.
enum AdoptOutcome {
    Running(ClusterSupervisor),
    /// A spurd-owned unit exists but is not adopted (not active yet, restarting, unparseable), so
    /// its recorded job still applies.
    OwnedUnitPresent,
    NoUnit,
}

/// How a start ended, in a form every caller waiting on it can receive.
#[derive(Clone)]
enum StartOutcome {
    Started(String),
    Refused(String),
    Undetermined,
    TeardownRunning,
    Failed(String),
}

impl StartOutcome {
    fn from_result(result: anyhow::Result<String>) -> Self {
        let err = match result {
            Ok(state) => return Self::Started(state),
            Err(err) => err,
        };
        if err.downcast_ref::<JobRefused>().is_some() {
            return Self::Refused(err.to_string());
        }
        if err.downcast_ref::<UnitStateUndetermined>().is_some() {
            return Self::Undetermined;
        }
        if err.downcast_ref::<TeardownInProgress>().is_some() {
            return Self::TeardownRunning;
        }
        Self::Failed(format!("{err:#}"))
    }

    fn into_result(self) -> anyhow::Result<String> {
        match self {
            Self::Started(state) => Ok(state),
            Self::Refused(message) => Err(JobRefused(message).into()),
            Self::Undetermined => Err(UnitStateUndetermined.into()),
            Self::TeardownRunning => Err(TeardownInProgress.into()),
            Self::Failed(message) => Err(anyhow::anyhow!(message)),
        }
    }
}

/// Receives the outcome of the start task. The sender is dropped without a value if the task
/// panics, which the waiters report as an ended task.
#[derive(Clone)]
struct StartWatch(tokio::sync::watch::Receiver<Option<StartOutcome>>);

impl StartWatch {
    fn channel() -> (tokio::sync::watch::Sender<Option<StartOutcome>>, Self) {
        let (tx, rx) = tokio::sync::watch::channel(None);
        (tx, Self(rx))
    }

    async fn await_outcome(mut self) -> anyhow::Result<String> {
        let ended = || anyhow::anyhow!("the cluster start task ended unexpectedly");
        let outcome = self
            .0
            .wait_for(Option::is_some)
            .await
            .map_err(|_| ended())?;
        outcome.clone().ok_or_else(ended)?.into_result()
    }
}

struct InFlightStart {
    job: u32,
    watch: StartWatch,
}

/// Clears the in-flight marker when the start task ends, including by panic.
struct ClearInFlight(Arc<K0sAgent>);

impl Drop for ClearInFlight {
    fn drop(&mut self) {
        *self
            .0
            .start_slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }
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
            job_store: std::sync::RwLock::new(ClusterJobStore::new(PathBuf::from(
                DEFAULT_STATE_DIR,
            ))),
            kubeconfig_root: PathBuf::from(spur_core::k8s_job::K8S_JOB_RUN_DIR),
            k0s_data_dir: PathBuf::from(spur_core::k0s::K0S_DATA_DIR),
            fence: Mutex::new(()),
            teardown: Mutex::new(()),
            start_slot: std::sync::Mutex::new(None),
            #[cfg(test)]
            host_double: None,
            #[cfg(test)]
            blocked_host_probes: AtomicU64::new(0),
        }
    }

    /// Where the cluster job record lives: spurd's state directory.
    pub fn set_state_dir(&self, state_dir: &Path) {
        *self
            .job_store
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            ClusterJobStore::new(state_dir.to_path_buf());
    }

    fn jobs(&self) -> ClusterJobStore {
        self.job_store
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    #[cfg(test)]
    fn with_state_dir(self, state_dir: PathBuf) -> Self {
        self.set_state_dir(&state_dir);
        self
    }

    #[cfg(test)]
    pub(crate) fn set_kubeconfig_root(&mut self, root: PathBuf) {
        self.kubeconfig_root = root;
    }

    #[cfg(test)]
    pub(crate) fn set_k0s_paths(&mut self, binary: PathBuf, data_dir: PathBuf) {
        self.k0s_binary = binary;
        self.k0s_data_dir = data_dir;
    }

    #[cfg(test)]
    pub(crate) fn set_host_double(&mut self, owned_unit_present: bool) {
        let presence = if owned_unit_present {
            UnitPresence::Live
        } else {
            UnitPresence::None
        };
        self.host_double = Some(presence);
    }

    #[cfg(test)]
    fn set_host_unit_presence(&mut self, presence: UnitPresence) {
        self.host_double = Some(presence);
    }

    #[cfg(test)]
    fn with_host_double(mut self, owned_unit_present: bool) -> Self {
        self.set_host_double(owned_unit_present);
        self
    }

    /// Test builds only: with a host double installed, `start` and `stop` fail here before they
    /// reach systemd, `k0s` or `/etc`.
    fn host_guard(&self) -> anyhow::Result<()> {
        #[cfg(test)]
        if self.host_double.is_some() {
            anyhow::bail!("a test double is installed; refusing to reach the host");
        }
        Ok(())
    }

    /// True when a host double is installed, so the read-only unit probes report nothing instead of
    /// asking systemd.
    fn host_probes_blocked(&self) -> bool {
        #[cfg(test)]
        if self.host_double.is_some() {
            self.blocked_host_probes.fetch_add(1, Ordering::SeqCst);
            return true;
        }
        false
    }

    #[cfg(test)]
    fn with_kubeconfig_root(mut self, root: PathBuf) -> Self {
        self.kubeconfig_root = root;
        self
    }

    #[cfg(test)]
    fn with_k0s_data_dir(mut self, dir: PathBuf) -> Self {
        self.k0s_data_dir = dir;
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
            AdoptOutcome::OwnedUnitPresent => {}
            AdoptOutcome::NoUnit => {
                // Data left means a reset may still be owed; the job's retried stop releases it.
                match self.cluster_data_left().await {
                    Ok(false) => {}
                    Ok(true) => return,
                    Err(e) => {
                        warn!(error = %e, "keeping the cluster job record: cannot tell whether data is left");
                        return;
                    }
                }
                if let Err(e) = self.forget_owner().await {
                    warn!(error = %e, "could not drop the stale cluster job record");
                }
            }
        }
    }

    async fn observe_units(&self) -> Vec<UnitObservation> {
        let mut units = Vec::new();
        if self.host_probes_blocked() {
            return units;
        }
        // Controller & Single share k0scontroller.service; the ExecStart disambiguates them.
        for role in [ClusterRole::Controller, ClusterRole::Worker] {
            let probe = self.probe_supervisor(role);
            let owner = probe.unit_owner().await;
            let (owner, enabled, state) = if owner == UnitOwner::Spurd {
                let enabled = probe.unit_status(&["is-enabled"], "enabled").await;
                let state = probe.component_state_probe().await;
                (
                    owner_after_probes(owner, enabled, state.as_deref()),
                    enabled.unwrap_or(false),
                    state.unwrap_or_else(|| "unknown".to_string()),
                )
            } else {
                (owner, false, "inactive".to_string())
            };
            units.push(UnitObservation {
                role,
                owner,
                enabled,
                state,
            });
        }
        units
    }

    /// Whether the host has a live spurd-owned k0s unit, tracked or not.
    async fn live_unit_presence(&self) -> UnitPresence {
        #[cfg(test)]
        if let Some(presence) = self.host_double {
            return presence;
        }
        combine_presence(&self.observe_units().await)
    }

    async fn find_running_unit(&self) -> AdoptOutcome {
        let units = self.observe_units().await;
        for unit in units
            .iter()
            .filter(|u| u.state == "active" && u.owner == UnitOwner::Foreign)
        {
            // Adopting rewrites the unit as spurd's on the next heal, so an operator's own k0s
            // would silently become spurd's and stoppable.
            info!(
                unit = unit.role.unit_name(),
                "found an active k0s unit spurd did not write; not adopting"
            );
        }
        let role = match adoption_plan(&units) {
            AdoptPlan::Adopt(role) => role,
            AdoptPlan::KeepOwner => return AdoptOutcome::OwnedUnitPresent,
            AdoptPlan::NoUnit => return AdoptOutcome::NoUnit,
        };
        match self.probe_supervisor(role).read_cfg_from_unit().await {
            Ok(cfg) => AdoptOutcome::Running(ClusterSupervisor::new(cfg)),
            Err(e) => {
                warn!(
                    unit = role.unit_name(),
                    error = %e,
                    "found an active k0s unit but could not parse its ExecStart; not adopting"
                );
                AdoptOutcome::OwnedUnitPresent
            }
        }
    }

    /// Adopt a live spurd unit of the recorded job that no component tracks (a start cut off after the
    /// unit started). `asked` is the RPC's job; the heal tick passes `None`. The caller holds the fence.
    async fn adopt_untracked_job_unit<F, Fut>(&self, asked: Option<u32>, find: F)
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = AdoptOutcome>,
    {
        if self.active.lock().await.is_some() {
            return;
        }
        let jobs = self.jobs();
        let (recorded, stopped) = match (jobs.owner(), jobs.stopped()) {
            (Ok(recorded), Ok(stopped)) => (recorded, stopped),
            (Err(e), _) | (_, Err(e)) => {
                warn!(error = %e, "not adopting a k0s unit: the cluster job records are unreadable");
                return;
            }
        };
        if !adoption_wanted(false, recorded, &stopped, asked) {
            return;
        }
        // A missing or unparseable unit is not stale here: only startup adoption drops a record.
        if let AdoptOutcome::Running(sup) = find().await {
            info!(
                role = sup.role().as_str(),
                "adopted an untracked k0s unit of the recorded cluster job"
            );
            *self.active.lock().await = Some(sup);
        }
    }

    /// Like [`Self::adopt_untracked_job_unit`] for an RPC that needs the tracked component. It
    /// skips when a start or stop holds the fence: that operation decides what is tracked.
    async fn adopt_untracked_job_unit_for<F, Fut>(&self, asked: Option<u32>, find: F)
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = AdoptOutcome>,
    {
        let Ok(_fence) = self.fence.try_lock() else {
            return;
        };
        self.adopt_untracked_job_unit(asked, find).await;
    }

    /// Start (or update) this node's k0s component. Writes the join token (0600) + k0s config to
    /// files, then reconciles the spurd-owned unit. Returns the resulting systemd active-state.
    /// The plaintext `join_token` is never logged.
    pub async fn start(
        self: &Arc<Self>,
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
        if cluster_job_id == 0 {
            self.refuse_legacy_start_over_job().await?;
            return self
                .start_admitted(role, join_token, k0s_config, node_ip, 0)
                .await;
        }
        if let Some(joined) = self.in_flight_start(cluster_job_id)? {
            return joined.await_outcome().await;
        }
        self.admit_start(cluster_job_id).await?;
        self.run_detached(cluster_job_id, move |agent| async move {
            agent
                .start_admitted(role, join_token, k0s_config, node_ip, cluster_job_id)
                .await
        })
        .await
    }

    /// A zero-id start would overwrite the job's token and config and replace its tracked component.
    /// Fails closed on an unreadable record: a damaged owner file must not read as "no job here" and
    /// let a legacy start stamp over a cluster job's k0s.
    async fn refuse_legacy_start_over_job(&self) -> anyhow::Result<()> {
        let _fence = self.fence.lock().await;
        self.refuse_during_teardown()?;
        match self.jobs().owner() {
            Ok(Some(job)) => Err(owned_by_other_refusal(job).into()),
            Ok(None) => Ok(()),
            Err(e) => Err(anyhow::Error::new(e)
                .context("refusing a legacy start: this node's cluster job record is unreadable")),
        }
    }

    /// The start already in flight for `job`, to wait on instead of starting again. A start in
    /// flight for another job refuses like any other owner does.
    fn in_flight_start(&self, job: u32) -> anyhow::Result<Option<StartWatch>> {
        let slot = self
            .start_slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match slot.as_ref() {
            None => Ok(None),
            Some(flight) if flight.job == job => Ok(Some(flight.watch.clone())),
            Some(flight) => Err(owned_by_other_refusal(flight.job).into()),
        }
    }

    /// Runs `work` for `job` as its own task so a dropped controller connection cannot leave a started
    /// unit untracked. One start per job is in flight; a second caller waits on its outcome.
    async fn run_detached<F, Fut>(self: &Arc<Self>, job: u32, work: F) -> anyhow::Result<String>
    where
        F: FnOnce(Arc<Self>) -> Fut,
        Fut: std::future::Future<Output = anyhow::Result<String>> + Send + 'static,
    {
        let watch = {
            let mut slot = self
                .start_slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match slot.as_ref() {
                Some(flight) if flight.job == job => flight.watch.clone(),
                Some(flight) => return Err(owned_by_other_refusal(flight.job).into()),
                None => {
                    let (tx, watch) = StartWatch::channel();
                    *slot = Some(InFlightStart {
                        job,
                        watch: watch.clone(),
                    });
                    let agent = Arc::clone(self);
                    let work = work(Arc::clone(self));
                    tokio::spawn(async move {
                        let cleared = ClearInFlight(agent);
                        let outcome = StartOutcome::from_result(work.await);
                        drop(cleared);
                        let _ = tx.send(Some(outcome));
                    });
                    watch
                }
            }
        };
        watch.await_outcome().await
    }

    /// Everything a start does once it is admitted.
    async fn start_admitted(
        &self,
        role: ClusterRole,
        join_token: Option<String>,
        k0s_config: Option<String>,
        node_ip: Option<String>,
        cluster_job_id: u32,
    ) -> anyhow::Result<String> {
        self.host_guard()?;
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
        let mut written = Vec::new();
        let join_token_file = match join_token {
            Some(tok) => {
                let p = self.config_dir.join("token");
                write_secret_file(&p, tok.as_bytes()).await?;
                written.push(p.clone());
                Some(p)
            }
            None => None,
        };
        let k0s_config = match k0s_config {
            Some(yaml) => {
                let p = self.config_dir.join("k0s.yaml");
                tokio::fs::write(&p, yaml).await?;
                written.push(p.clone());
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
            let outcome = write_cdi_spec().await;
            record_cdi_write(&mut written, outcome, Path::new(CDI_SPEC_PATH));
        }
        let sup = ClusterSupervisor::new(cfg);
        self.launch_committed(cluster_job_id, role, &written, || async {
            let up = self.bring_up(sup, did_install.then_some(start_began));
            if cluster_job_id == 0 {
                return up.await;
            }
            within(UNIT_START_TIMEOUT, "enable and start the k0s unit", up).await
        })
        .await
    }

    /// Commit the start, then ship the storage addon and launch. Nothing goes under the k0s data dir
    /// before the commit, so a start refused for a stopped job leaves the node clean.
    async fn launch_committed<T, F, Fut>(
        &self,
        job: u32,
        role: ClusterRole,
        written: &[PathBuf],
        up: F,
    ) -> anyhow::Result<T>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = anyhow::Result<T>>,
    {
        self.commit_start(job, written, || async {
            // Control-plane nodes run the k0s manifest deployer; k0s bundles no storage, so a PVC
            // workload hangs without this. Best-effort: a bad write must not block the control plane.
            if matches!(role, ClusterRole::Controller | ClusterRole::Single)
                && self.storage_provisioner == "local-path"
            {
                if let Err(e) = self.write_local_path_manifest().await {
                    warn!(error = %e, "failed to write local-path storage manifest (continuing)");
                }
            }
            up().await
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
            .set_restart_count(sup.unit_restart_count().await.unwrap_or(0));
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
        self.refuse_during_teardown()?;
        let jobs = self.jobs();
        let stopped = jobs
            .is_stopped(job)
            .context("read the stopped-job record")?;
        let recorded = jobs.owner().context("read the cluster job record")?;
        let presence = self.component_presence(recorded).await;
        if !stopped && presence == UnitPresence::Undetermined {
            return Err(UnitStateUndetermined.into());
        }
        let running = presence == UnitPresence::Live;
        if let Some(refusal) = start_refusal(job, stopped, recorded, running) {
            return Err(refusal.into());
        }
        if recorded.is_none() {
            self.refuse_leftover_cluster_data().await?;
        }
        jobs.set_owner(job).context("record the cluster job")
    }

    fn refuse_during_teardown(&self) -> anyhow::Result<()> {
        match self.teardown.try_lock() {
            Ok(_) => Ok(()),
            Err(_) => Err(TeardownInProgress.into()),
        }
    }

    /// No record means no cluster of this agent's is on the node, so data under the k0s data
    /// directory belongs to an earlier cluster whose etcd and CA the job's control plane would adopt.
    async fn refuse_leftover_cluster_data(&self) -> anyhow::Result<()> {
        if !self.cluster_data_left().await? {
            return Ok(());
        }
        Err(JobRefused(format!(
            "{dir} holds cluster data left by an earlier cluster; on this node, as root, run \
             `{k0s} reset` (or remove {dir}) before starting a cluster job",
            dir = self.k0s_data_dir.display(),
            k0s = self.k0s_binary.display()
        ))
        .into())
    }

    async fn cluster_data_left(&self) -> anyhow::Result<bool> {
        let dir = &self.k0s_data_dir;
        dir_is_non_empty(dir)
            .await
            .with_context(|| format!("read the k0s data directory {}", dir.display()))
    }

    /// Second check just before the unit starts, under the fence a stop's record write shares. It
    /// rewrites the owner (a zero-id stop may have dropped it); a refusal removes only `written` files.
    async fn commit_start<T, F, Fut>(
        &self,
        job: u32,
        written: &[PathBuf],
        launch: F,
    ) -> anyhow::Result<T>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = anyhow::Result<T>>,
    {
        if job == 0 {
            return launch().await;
        }
        let _fence = self.fence.lock().await;
        let jobs = self.jobs();
        if jobs
            .is_stopped(job)
            .context("read the stopped-job record")?
        {
            // Only job `job`'s own files: a start for another job or a legacy cluster is refused
            // before it writes anything (`admit_start`).
            discard_files(written).await;
            return Err(stopped_refusal(job).into());
        }
        if let Err(refusal) = self.refuse_during_teardown() {
            discard_files(written).await;
            return Err(refusal);
        }
        let recorded = jobs.owner().context("read the cluster job record")?;
        let presence = self.component_presence(recorded).await;
        if presence == UnitPresence::Undetermined {
            return Err(UnitStateUndetermined.into());
        }
        let running = presence == UnitPresence::Live;
        if let Some(refusal) = start_refusal(job, false, recorded, running) {
            return Err(refusal.into());
        }
        if recorded != Some(job) {
            jobs.set_owner(job).context("record the cluster job")?;
        }
        launch().await
    }

    /// A component is on the node when one is tracked or a live spurd unit exists. A start or
    /// stop for the recorded job needs no probe: the component is that job's.
    async fn component_presence(&self, recorded: Option<u32>) -> UnitPresence {
        if self.active.lock().await.is_some() {
            return UnitPresence::Live;
        }
        if recorded.is_some() {
            return UnitPresence::None;
        }
        self.live_unit_presence().await
    }

    /// Refuses a request for cluster job `job` unless this node's component belongs to it. Job 0 is
    /// the `spur k8s up` cluster and matches only a node with no cluster-job record, so a legacy
    /// kubeconfig or join-token request is refused on a node whose k0s belongs to a job cluster.
    async fn require_cluster_job(&self, job: u32) -> anyhow::Result<()> {
        self.adopt_untracked_job_unit_for(Some(job), || self.find_running_unit())
            .await;
        let recorded = self.jobs().owner().context("read the cluster job record")?;
        match ownership_refusal(job, recorded) {
            Some(refusal) => Err(refusal.into()),
            None => Ok(()),
        }
    }

    /// The cluster job this node's component belongs to; `None` for a legacy component.
    pub async fn cluster_job(&self) -> anyhow::Result<Option<u32>> {
        self.jobs().owner().context("read the cluster job record")
    }

    /// Forget the recorded job and remove its kubeconfig: its component is gone.
    async fn forget_owner(&self) -> anyhow::Result<()> {
        let _fence = self.fence.lock().await;
        match self.jobs().owner() {
            Ok(Some(job)) => self.release_job(job),
            Ok(None) => Ok(()),
            Err(e) => {
                warn!(error = %e, "not releasing a cluster job: its record is unreadable");
                Ok(())
            }
        }
    }

    /// Caller holds the fence, so an install cannot recreate the directory behind the removal.
    /// The record goes last: while it stays, a retried stop finds the job and tries again.
    fn release_job(&self, job: u32) -> anyhow::Result<()> {
        let dir = self.kubeconfig_root.join(job.to_string());
        match std::fs::remove_dir_all(&dir) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(e).with_context(|| {
                    format!(
                        "remove the kubeconfig of cluster job {job} at {}",
                        dir.display()
                    )
                });
            }
            _ => {}
        }
        self.jobs()
            .clear_owner()
            .with_context(|| format!("clear the record of cluster job {job}"))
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
        self.adopt_untracked_job_unit(Some(job), || self.find_running_unit())
            .await;
        let recorded = self.jobs().owner().context("read the cluster job record")?;
        if job == 0 || recorded != Some(job) {
            return Err(not_this_job_refusal(job).into());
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

    /// k0s applies manifests found under `manifests` in its data directory.
    fn manifests_dir(&self) -> PathBuf {
        self.k0s_data_dir.join("manifests")
    }

    /// Ship the local-path storage provisioner: render the manifest with the configured PV directory
    /// and write it into k0s's manifest-deployer dir, which the k0s controller applies + reconciles.
    /// Control-plane only (that is where the manifest deployer runs). Idempotent — overwrites.
    async fn write_local_path_manifest(&self) -> anyhow::Result<()> {
        let dir = self.manifests_dir().join("local-path");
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

    pub async fn stop_for_job(self: &Arc<Self>, reset: bool, job: u32) -> anyhow::Result<()> {
        let (presence, stopper) = (Arc::clone(self), Arc::clone(self));
        self.stop_detached(
            job,
            reset,
            move || async move { presence.live_unit_presence().await },
            move || async move { stopper.stop(reset).await },
        )
        .await
    }

    /// Runs `stop_job_with` as its own task, so a caller that goes away (a dropped RPC) cannot cut
    /// it between the unit stop and the owner release, or free the teardown lock under a running
    /// `k0s reset`. The caller waits for the outcome.
    async fn stop_detached<P, PFut, F, Fut>(
        self: &Arc<Self>,
        job: u32,
        reset: bool,
        unit_present: P,
        stop: F,
    ) -> anyhow::Result<()>
    where
        P: FnOnce() -> PFut + Send + 'static,
        PFut: std::future::Future<Output = UnitPresence> + Send + 'static,
        F: FnOnce() -> Fut + Send + 'static,
        Fut: std::future::Future<Output = anyhow::Result<()>> + Send + 'static,
    {
        let agent = Arc::clone(self);
        tokio::spawn(async move { agent.stop_job_with(job, reset, unit_present, stop).await })
            .await
            .context("the cluster stop task ended unexpectedly")?
    }

    /// A zero-id stop on a node with a recorded job is that job's stop: fencing it first lets an
    /// in-flight `bring_up` finish and keeps a late start out. With no record nothing is fenced.
    async fn fence_recorded_job(&self) -> anyhow::Result<Option<u32>> {
        let _fence = self.fence.lock().await;
        let jobs = self.jobs();
        match jobs.owner() {
            Ok(Some(job)) => {
                jobs.record_stopped(job).context("record the stopped job")?;
                Ok(Some(job))
            }
            Ok(None) => Ok(None),
            Err(e) => {
                warn!(error = %e, "stopping without fencing: the cluster job record is unreadable");
                Ok(None)
            }
        }
    }

    /// Releases `job` only if it still owns the node.
    async fn release_fenced(&self, job: u32) -> anyhow::Result<()> {
        let _fence = self.fence.lock().await;
        match self.jobs().owner() {
            Ok(Some(owner)) if owner == job => self.release_job(job),
            Ok(_) => Ok(()),
            Err(e) => {
                warn!(error = %e, "not releasing a cluster job: its record is unreadable");
                Ok(())
            }
        }
    }

    async fn record_stopped_under_fence(&self, job: u32) -> anyhow::Result<()> {
        let _fence = self.fence.lock().await;
        self.jobs()
            .record_stopped(job)
            .context("record the stopped job")
    }

    /// A stop for a cluster job records it as stopped first, so a start still on its way cannot revive
    /// the unit, then stops the component only if it is the job's (`plan_stop`). Job 0 stops whatever runs.
    async fn stop_job_with<P, PFut, F, Fut>(
        &self,
        job: u32,
        reset: bool,
        unit_present: P,
        stop: F,
    ) -> anyhow::Result<()>
    where
        P: FnOnce() -> PFut,
        PFut: std::future::Future<Output = UnitPresence>,
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = anyhow::Result<()>>,
    {
        if job == 0 {
            self.fence_recorded_job().await?;
            let _teardown = self.teardown.lock().await;
            let fenced = self.fence_recorded_job().await?;
            stop().await?;
            return match fenced {
                Some(job) => self.release_fenced(job).await,
                None => Ok(()),
            };
        }
        self.record_stopped_under_fence(job).await?;
        // Taken after the record so a stop queued behind a wedged teardown still fences its job;
        // the state below is read only once the earlier teardown has finished.
        let _teardown = self.teardown.lock().await;
        let (recorded, tracked) = {
            let _fence = self.fence.lock().await;
            let recorded = self.jobs().owner().context("read the cluster job record")?;
            (recorded, self.active.lock().await.is_some())
        };
        let presence = match recorded {
            Some(other) if other != job => UnitPresence::None,
            _ if tracked => UnitPresence::Live,
            _ => unit_present().await,
        };
        if presence == UnitPresence::Undetermined && recorded.is_none() {
            return Err(UnitStateUndetermined.into());
        }
        let present = presence != UnitPresence::None;
        let rerun_reset =
            reset && recorded == Some(job) && !present && self.cluster_data_left().await?;
        match plan_stop(job, recorded, present, rerun_reset) {
            StopPlan::Refuse(refusal) => return Err(refusal.into()),
            StopPlan::NothingToStop => {}
            StopPlan::Stop => stop().await?,
        }
        let _fence = self.fence.lock().await;
        let owner = self.jobs().owner().context("read the cluster job record")?;
        if owner == Some(job) {
            self.release_job(job)?;
        }
        Ok(())
    }

    /// Stop + disable this node's component (optionally `k0s reset`). If there is no tracked
    /// component (e.g. spurd restarted and adoption found/parsed nothing), it still stops/resets any
    /// spurd-owned k0s unit present on the host — so `down --reset` is never silently a no-op.
    pub async fn stop(&self, reset: bool) -> anyhow::Result<()> {
        self.host_guard()?;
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
                    foreign_running |= !probe.unit_is_stopped().await;
                }
                UnitOwner::Absent | UnitOwner::NoSystemd => {}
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
        job: u32,
        role: &str,
        expiry_seconds: u64,
    ) -> anyhow::Result<String> {
        self.require_cluster_job(job).await?;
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
    pub async fn admin_kubeconfig(&self, job: u32) -> anyhow::Result<String> {
        self.require_cluster_job(job).await?;
        self.read_admin_kubeconfig().await
    }

    async fn read_admin_kubeconfig(&self) -> anyhow::Result<String> {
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
        job: u32,
        user: &str,
        namespace: &str,
        service_account: &str,
    ) -> anyhow::Result<String> {
        self.require_cluster_job(job).await?;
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
        let (ca, server) = parse_cluster_ca_server(&self.read_admin_kubeconfig().await?)?;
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

    /// The cluster's registered Kubernetes nodes and their Ready state, read via `k0s kubectl`. Refused
    /// unless this node runs a control-plane component of `job` (0 = the legacy cluster).
    pub async fn list_k8s_nodes(&self, job: u32) -> anyhow::Result<Vec<K8sNode>> {
        let binary = self.k0s_binary.clone();
        self.list_k8s_nodes_with(job, || self.find_running_unit(), || run_list_nodes(binary))
            .await
    }

    async fn list_k8s_nodes_with<A, AFut, F, Fut>(
        &self,
        job: u32,
        find: A,
        run: F,
    ) -> anyhow::Result<Vec<K8sNode>>
    where
        A: FnOnce() -> AFut,
        AFut: std::future::Future<Output = AdoptOutcome>,
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = anyhow::Result<String>>,
    {
        self.adopt_untracked_job_unit_for(Some(job), find).await;
        let role = self.active.lock().await.as_ref().map(|sup| sup.role());
        if let Some(refusal) = control_plane_refusal(role) {
            return Err(refusal.into());
        }
        let recorded = self.jobs().owner().context("read the cluster job record")?;
        if let Some(refusal) = ownership_refusal(job, recorded) {
            return Err(refusal.into());
        }
        parse_k8s_nodes(&run().await?)
    }

    /// The node's k0s component. When there is no tracked component, it probes the k0s unit
    /// names so a restarted spurd (before/without adoption) still reports the truth instead of a
    /// false `inactive`; `spurd_owned` says whether that unit is one spurd wrote.
    pub async fn status(&self) -> ComponentStatus {
        self.status_with(|| self.find_running_unit()).await
    }

    async fn status_with<F, Fut>(&self, find: F) -> ComponentStatus
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = AdoptOutcome>,
    {
        self.adopt_untracked_job_unit_for(None, find).await;
        let mut status = self.probe_component().await;
        status.cluster_job = self.recorded_job_or_zero();
        status
    }

    /// An unreadable record reads as no job: a controller then counts the component as not its own.
    fn recorded_job_or_zero(&self) -> u32 {
        match self.jobs().owner() {
            Ok(job) => job.unwrap_or(0),
            Err(e) => {
                warn!(error = %e, "reporting no cluster job: its record is unreadable");
                0
            }
        }
    }

    async fn probe_component(&self) -> ComponentStatus {
        if self.host_probes_blocked() {
            return ComponentStatus {
                state: "inactive".to_string(),
                ..Default::default()
            };
        }
        // Snapshot out of the lock, then query systemctl OUTSIDE it (avoids serializing RPCs).
        let tracked = self.active.lock().await.clone();
        if let Some(sup) = tracked {
            return ComponentStatus {
                role: sup.role().as_str().to_string(),
                state: sup.component_state().await,
                enabled: sup.unit_status_is(&["is-enabled"], "enabled").await,
                spurd_owned: sup.unit_owner().await == UnitOwner::Spurd,
                ..Default::default()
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
                    ..Default::default()
                };
            }
        }
        ComponentStatus {
            state: "inactive".to_string(),
            ..Default::default()
        }
    }

    /// The component a heal tick may reconcile. The caller holds the fence.
    async fn healable(&self) -> Option<ClusterSupervisor> {
        let sup = self.active.lock().await.clone()?;
        let jobs = self.jobs();
        let recorded = match jobs.owner() {
            Ok(recorded) => recorded,
            Err(e) => {
                warn!(error = %e, "skipping the heal tick: cannot read the cluster job record");
                return None;
            }
        };
        let stopped = match recorded {
            None => Vec::new(),
            Some(_) => match jobs.stopped() {
                Ok(stopped) => stopped,
                Err(e) => {
                    warn!(error = %e, "skipping the heal tick: cannot read the stopped jobs");
                    return None;
                }
            },
        };
        heal_tick_runs(recorded, &stopped).then_some(sup)
    }

    /// Background heal loop: keep the active component's unit reconciled. Spawned from spurd
    /// `main()`; idle (no-op) until a `start` sets an active component.
    pub async fn supervise(self: Arc<Self>) {
        let mut interval = tokio::time::interval(Duration::from_secs(30));
        loop {
            interval.tick().await;
            let finished = self
                .heal_under_fence(HEAL_STEP_TIMEOUT, || self.heal_once())
                .await;
            if !finished {
                warn!("k0s heal tick gave up: it did not finish within its bound");
            }
        }
    }

    /// Runs `heal` for at most `limit` once it holds the fence, then frees it; `false` when it
    /// timed out. A stalled systemd so costs a tick, never a stop's fence write.
    async fn heal_under_fence<F, Fut>(&self, limit: Duration, heal: F) -> bool
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        let _fence = self.fence.lock().await;
        tokio::time::timeout(limit, heal()).await.is_ok()
    }

    async fn heal_once(&self) {
        self.adopt_untracked_job_unit(None, || self.find_running_unit())
            .await;
        let Some(sup) = self.healable().await else {
            return;
        };
        if let Err(e) = sup.reconcile_once().await {
            warn!(error = %e, "k0s component reconcile failed");
        }
        if let Some(active) = sup.unit_status(&["is-active"], "active").await {
            self.status.set_unit_active(active);
        }
        if let Some(restarts) = sup.unit_restart_count().await {
            self.status.set_restart_count(restarts);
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

    /// systemd ignores `StartLimitIntervalSec` in `[Service]` and keeps its 10 s default, which
    /// `RestartSec=10` never reaches, so a crash loop would never stop.
    #[test]
    fn start_limit_is_in_the_unit_section() {
        let unit = ClusterSupervisor::new(ClusterConfig {
            role: ClusterRole::Worker,
            k0s_binary: PathBuf::from("/usr/local/bin/k0s"),
            k0s_config: None,
            join_token_file: None,
            node_ip: None,
        })
        .render_unit();
        let (unit_section, _) = unit.split_once("[Service]").unwrap();
        assert!(unit_section.contains("\nStartLimitIntervalSec=300\n"));
        assert!(unit_section.contains("\nStartLimitBurst=5\n"));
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
                .user_kubeconfig(0, user, ns, sa)
                .await
                .expect_err("empty input must fail closed before minting a token");
            assert!(
                err.to_string().contains("non-empty"),
                "unexpected error: {err}"
            );
        }
    }

    fn job_agent(dir: &Path) -> K0sAgent {
        let mut agent = K0sAgent::from_config(&spur_core::config::ClusterConfig::default())
            .with_state_dir(dir.join("state"))
            .with_kubeconfig_root(dir.join("run").join("k8s"))
            .with_k0s_data_dir(dir.join("k0s-data"))
            .with_host_double(false);
        agent.k0s_binary = dir.join("no-k0s");
        agent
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
        restarted.adopt(AdoptOutcome::OwnedUnitPresent).await;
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
            .stop_job_with(
                7,
                false,
                || async { UnitPresence::None },
                || async { Ok(()) },
            )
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
        assert!(
            err.to_string().contains("does not belong to cluster job 9"),
            "{err:#}"
        );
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
            .stop_job_with(
                8,
                false,
                || async { UnitPresence::None },
                || async {
                    stopped_anything.store(true, Ordering::SeqCst);
                    Ok(())
                },
            )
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
        let (uid, gid) = own_ids();
        agent.admit_start(7).await.unwrap();
        mark_running(&agent).await;
        agent.install_kubeconfig(7, uid, gid, "kc").await.unwrap();
        let kubeconfig_dir = dir.path().join("run").join("k8s").join("7");

        let failing = agent
            .stop_job_with(
                0,
                false,
                || async { UnitPresence::None },
                || async { Err(anyhow::anyhow!("systemctl said no")) },
            )
            .await
            .expect_err("the stop's own failure is returned");
        assert!(!was_refused(&failing));
        assert_eq!(agent.cluster_job().await.unwrap(), Some(7));

        let stopped_anything = AtomicBool::new(false);
        agent
            .stop_job_with(
                0,
                false,
                || async { UnitPresence::None },
                || async {
                    stopped_anything.store(true, Ordering::SeqCst);
                    Ok(())
                },
            )
            .await
            .expect("a zero job id stops whatever is recorded");
        assert!(stopped_anything.load(Ordering::SeqCst));
        assert_eq!(
            agent.jobs().stopped().unwrap(),
            vec![7],
            "a zero-id stop of a recorded job fences that job"
        );
        assert_eq!(
            agent.cluster_job().await.unwrap(),
            None,
            "the stopped component's owner record is dropped"
        );
        assert!(
            !kubeconfig_dir.exists(),
            "and so is its kubeconfig directory"
        );
    }

    #[tokio::test]
    async fn stop_for_a_job_with_nothing_running_succeeds() {
        let dir = tempfile::TempDir::new().unwrap();
        let agent = job_agent(dir.path());

        let stopped_anything = AtomicBool::new(false);
        agent
            .stop_job_with(
                5,
                false,
                || async { UnitPresence::None },
                || async {
                    stopped_anything.store(true, Ordering::SeqCst);
                    Ok(())
                },
            )
            .await
            .expect("the controller's retry must converge");
        assert!(!stopped_anything.load(Ordering::SeqCst));
        assert!(agent.jobs().is_stopped(5).unwrap());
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

        let jobs = agent.jobs().clone();
        let failed = agent
            .stop_job_with(
                7,
                false,
                || async { UnitPresence::None },
                || async {
                    assert!(jobs.is_stopped(7).unwrap(), "recorded before the stop runs");
                    Err(anyhow::Error::from(StillActive(
                        "k0scontroller.service".into(),
                    )))
                },
            )
            .await;
        assert!(failed.is_err());
        assert!(
            kubeconfig_dir.exists(),
            "a failed stop keeps the job's state"
        );
        assert_eq!(agent.cluster_job().await.unwrap(), Some(7));

        mark_running(&agent).await;
        agent
            .stop_job_with(
                7,
                false,
                || async { UnitPresence::None },
                || async {
                    assert!(jobs.is_stopped(7).unwrap());
                    Ok(())
                },
            )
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
        agent
            .stop_job_with(
                7,
                false,
                || async { UnitPresence::None },
                || async { Ok(()) },
            )
            .await
            .unwrap();
        // The late start reaches its second check, immediately before the unit would start.
        let started = AtomicBool::new(false);
        let err = agent
            .commit_start(7, &[], || async {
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
            .commit_start(8, &[], || async {
                started.store(true, Ordering::SeqCst);
                Ok(())
            })
            .await
            .unwrap();
        assert!(started.load(Ordering::SeqCst));
        mark_running(&other).await;
        let stopped = AtomicBool::new(false);
        other
            .stop_job_with(
                8,
                false,
                || async { UnitPresence::None },
                || async {
                    stopped.store(true, Ordering::SeqCst);
                    Ok(())
                },
            )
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
        for dir in [dir.path(), root.as_path()] {
            std::fs::set_permissions(dir, std::os::unix::fs::PermissionsExt::from_mode(0o755))
                .unwrap();
        }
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

    fn plan_name(plan: StopPlan) -> &'static str {
        match plan {
            StopPlan::Refuse(_) => "refuse",
            StopPlan::NothingToStop => "nothing",
            StopPlan::Stop => "stop",
        }
    }

    #[test]
    fn plan_stop_with_no_owner_and_job_zero_stops_as_before() {
        assert_eq!(plan_name(plan_stop(0, None, true, false)), "stop");
        assert_eq!(plan_name(plan_stop(0, None, false, false)), "stop");
    }

    #[test]
    fn plan_stop_refuses_a_job_when_an_ownerless_component_is_present() {
        assert_eq!(plan_name(plan_stop(5, None, true, false)), "refuse");
    }

    #[test]
    fn plan_stop_with_no_owner_and_no_component_has_nothing_to_stop() {
        assert_eq!(plan_name(plan_stop(5, None, false, false)), "nothing");
    }

    #[test]
    fn plan_stop_with_the_owner_and_job_zero_stops() {
        assert_eq!(plan_name(plan_stop(0, Some(5), true, false)), "stop");
        assert_eq!(plan_name(plan_stop(0, Some(5), false, false)), "stop");
    }

    #[test]
    fn plan_stop_stops_the_owners_present_component() {
        assert_eq!(plan_name(plan_stop(5, Some(5), true, false)), "stop");
    }

    #[test]
    fn plan_stop_for_the_owner_with_no_component_has_nothing_to_stop() {
        assert_eq!(plan_name(plan_stop(5, Some(5), false, false)), "nothing");
    }

    #[test]
    fn plan_stop_refuses_a_job_that_is_not_the_owner() {
        assert_eq!(plan_name(plan_stop(5, Some(6), true, false)), "refuse");
        assert_eq!(plan_name(plan_stop(5, Some(6), false, false)), "refuse");
    }

    fn observation(
        role: ClusterRole,
        state: &str,
        enabled: bool,
        owner: UnitOwner,
    ) -> UnitObservation {
        UnitObservation {
            role,
            owner,
            enabled,
            state: state.to_string(),
        }
    }

    #[test]
    fn a_disabled_stopped_unit_file_is_not_a_live_component() {
        // `systemctl disable --now` leaves the unit file behind.
        assert!(!unit_is_live(UnitOwner::Spurd, false, "inactive"));
        assert!(!unit_is_live(UnitOwner::Spurd, false, "failed"));
        assert!(!unit_is_live(UnitOwner::Absent, true, "active"));
        assert!(!unit_is_live(UnitOwner::Foreign, true, "active"));
    }

    #[test]
    fn an_enabled_unit_is_live_even_when_not_active() {
        assert!(unit_is_live(UnitOwner::Spurd, true, "inactive"));
        assert!(unit_is_live(UnitOwner::Spurd, true, "failed"));
    }

    #[test]
    fn an_activating_unit_is_live() {
        for state in ["active", "activating", "reloading", "deactivating"] {
            assert!(unit_is_live(UnitOwner::Spurd, false, state), "{state}");
        }
    }

    #[test]
    fn a_transient_probe_failure_counts_as_live() {
        assert!(unit_is_live(UnitOwner::Unknown, false, "inactive"));
        let denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        assert_eq!(probe_failure_owner(Some(&denied), true), UnitOwner::Unknown);
    }

    #[test]
    fn no_systemctl_means_no_live_component() {
        let missing = std::io::Error::from(std::io::ErrorKind::NotFound);
        let owner = probe_failure_owner(Some(&missing), true);
        assert_eq!(owner, UnitOwner::NoSystemd);
        assert!(!unit_is_live(owner, true, "active"));
    }

    #[test]
    fn a_cdi_spec_is_recorded_only_when_this_start_wrote_it() {
        let dir = tempfile::TempDir::new().unwrap();
        let spec = dir.path().join("amd.json");
        let mut written = Vec::new();
        record_cdi_write(&mut written, Ok(false), &spec);
        record_cdi_write(&mut written, Err(anyhow::anyhow!("boom")), &spec);
        assert!(
            written.is_empty(),
            "no GPUs, or a failed write: nothing written"
        );
        record_cdi_write(&mut written, Ok(true), &spec);
        assert_eq!(written, vec![spec]);
    }

    #[tokio::test]
    async fn a_repeated_stop_for_a_job_converges_after_a_non_reset_stop() {
        let dir = tempfile::TempDir::new().unwrap();
        let agent = job_agent(dir.path());
        agent.admit_start(7).await.unwrap();

        let stops = std::sync::atomic::AtomicU32::new(0);
        // While the unit is enabled and running the first stop stops it; afterwards the unit file
        // stays behind but is disabled and inactive, which is what the probe then reports.
        agent
            .stop_job_with(
                7,
                false,
                || async { unit_presence(UnitOwner::Spurd, true, "active") },
                || async {
                    stops.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                },
            )
            .await
            .unwrap();
        for _ in 0..2 {
            agent
                .stop_job_with(
                    7,
                    false,
                    || async { unit_presence(UnitOwner::Spurd, false, "inactive") },
                    || async {
                        stops.fetch_add(1, Ordering::SeqCst);
                        Ok(())
                    },
                )
                .await
                .expect("a retry after a successful stop converges");
        }
        assert_eq!(stops.load(Ordering::SeqCst), 1);

        let fresh_dir = tempfile::TempDir::new().unwrap();
        let fresh = job_agent(fresh_dir.path());
        fresh
            .stop_job_with(
                9,
                false,
                || async { unit_presence(UnitOwner::Spurd, false, "inactive") },
                || async { Ok(()) },
            )
            .await
            .expect("a never-started job on a node that once hosted k0s");
    }

    #[tokio::test]
    async fn adoption_keeps_the_owner_of_a_unit_that_is_not_active_yet() {
        // `activating (auto-restart)`, a unit not started yet at boot, a spurd killed just after
        // `systemctl start`: the unit exists, so the job still owns it.
        let units = [
            observation(ClusterRole::Controller, "inactive", true, UnitOwner::Spurd),
            observation(ClusterRole::Worker, "inactive", false, UnitOwner::Absent),
        ];
        assert!(matches!(adoption_plan(&units), AdoptPlan::KeepOwner));
        let unknown = [
            observation(
                ClusterRole::Controller,
                "inactive",
                true,
                UnitOwner::Unknown,
            ),
            observation(ClusterRole::Worker, "inactive", false, UnitOwner::Absent),
        ];
        assert!(matches!(adoption_plan(&unknown), AdoptPlan::KeepOwner));

        let dir = tempfile::TempDir::new().unwrap();
        let agent = job_agent(dir.path());
        agent.admit_start(7).await.unwrap();
        agent.adopt(AdoptOutcome::OwnedUnitPresent).await;
        assert_eq!(agent.cluster_job().await.unwrap(), Some(7));
    }

    #[tokio::test]
    async fn adoption_drops_the_owner_only_when_no_owned_unit_exists() {
        for units in [
            [
                observation(
                    ClusterRole::Controller,
                    "inactive",
                    false,
                    UnitOwner::Absent,
                ),
                observation(ClusterRole::Worker, "inactive", false, UnitOwner::Absent),
            ],
            [
                observation(ClusterRole::Controller, "active", true, UnitOwner::Foreign),
                observation(ClusterRole::Worker, "inactive", false, UnitOwner::Foreign),
            ],
        ] {
            assert!(matches!(adoption_plan(&units), AdoptPlan::NoUnit));
        }
        let running = [
            observation(
                ClusterRole::Controller,
                "inactive",
                false,
                UnitOwner::Absent,
            ),
            observation(ClusterRole::Worker, "active", true, UnitOwner::Spurd),
        ];
        assert!(matches!(
            adoption_plan(&running),
            AdoptPlan::Adopt(ClusterRole::Worker)
        ));

        let dir = tempfile::TempDir::new().unwrap();
        let (uid, gid) = own_ids();
        let agent = job_agent(dir.path());
        agent.admit_start(7).await.unwrap();
        agent.install_kubeconfig(7, uid, gid, "kc").await.unwrap();
        agent.adopt(AdoptOutcome::NoUnit).await;
        assert_eq!(agent.cluster_job().await.unwrap(), None);
        assert!(!dir.path().join("run/k8s/7").exists());
    }

    #[tokio::test]
    async fn stop_for_a_job_stops_an_owned_unit_that_is_not_tracked() {
        let dir = tempfile::TempDir::new().unwrap();
        let agent = job_agent(dir.path());
        agent.admit_start(7).await.unwrap();

        let stopped = AtomicBool::new(false);
        agent
            .stop_job_with(
                7,
                false,
                || async { UnitPresence::Live },
                || async {
                    stopped.store(true, Ordering::SeqCst);
                    Ok(())
                },
            )
            .await
            .unwrap();
        assert!(stopped.load(Ordering::SeqCst), "the unit must be stopped");
        assert_eq!(agent.cluster_job().await.unwrap(), None);
        assert!(agent.jobs().is_stopped(7).unwrap());
    }

    #[tokio::test]
    async fn stop_for_a_job_with_no_owned_unit_succeeds() {
        let dir = tempfile::TempDir::new().unwrap();
        let (uid, gid) = own_ids();
        let agent = job_agent(dir.path());
        agent.admit_start(7).await.unwrap();
        agent.install_kubeconfig(7, uid, gid, "kc").await.unwrap();

        let stopped = AtomicBool::new(false);
        agent
            .stop_job_with(
                7,
                false,
                || async { UnitPresence::None },
                || async {
                    stopped.store(true, Ordering::SeqCst);
                    Ok(())
                },
            )
            .await
            .unwrap();
        assert!(!stopped.load(Ordering::SeqCst));
        assert_eq!(agent.cluster_job().await.unwrap(), None);
        assert!(!dir.path().join("run/k8s/7").exists());
        assert!(agent.jobs().is_stopped(7).unwrap());
    }

    #[tokio::test]
    async fn stop_for_a_job_does_not_stop_a_component_without_an_owner() {
        let dir = tempfile::TempDir::new().unwrap();
        let agent = job_agent(dir.path());

        for tracked in [false, true] {
            if tracked {
                mark_running(&agent).await;
            }
            let stopped = AtomicBool::new(false);
            let err = agent
                .stop_job_with(
                    7,
                    false,
                    || async { UnitPresence::Live },
                    || async {
                        stopped.store(true, Ordering::SeqCst);
                        Ok(())
                    },
                )
                .await
                .expect_err("the component is not job 7's");
            assert!(was_refused(&err), "{err:#}");
            assert!(err.to_string().contains("does not belong"), "{err:#}");
            assert!(!stopped.load(Ordering::SeqCst));
            assert!(agent.jobs().is_stopped(7).unwrap(), "the job is fenced");
        }
        assert!(agent.active.lock().await.is_some());
    }

    #[tokio::test]
    async fn commit_start_restores_the_owner_before_the_unit_starts() {
        let dir = tempfile::TempDir::new().unwrap();
        let agent = job_agent(dir.path());
        agent.admit_start(7).await.unwrap();
        // A stop with job id 0 during the download drops the record.
        agent.forget_owner().await.unwrap();
        assert_eq!(agent.cluster_job().await.unwrap(), None);

        let jobs = agent.jobs();
        agent
            .commit_start(7, &[], || async {
                assert_eq!(jobs.owner().unwrap(), Some(7), "recorded before the start");
                Ok(())
            })
            .await
            .unwrap();
        assert_eq!(agent.cluster_job().await.unwrap(), Some(7));

        let other_dir = tempfile::TempDir::new().unwrap();
        let other = job_agent(other_dir.path());
        mark_running(&other).await;
        let err = other
            .commit_start(8, &[], || async { Ok(()) })
            .await
            .expect_err("a legacy component appeared meanwhile");
        assert!(was_refused(&err), "{err:#}");
    }

    #[tokio::test]
    async fn heal_tick_is_skipped_for_a_stopped_job() {
        assert!(!heal_tick_runs(Some(7), &[3, 7]));
        assert!(heal_tick_runs(Some(7), &[3]));

        let dir = tempfile::TempDir::new().unwrap();
        let agent = job_agent(dir.path());
        agent.admit_start(7).await.unwrap();
        mark_running(&agent).await;
        assert!(agent.healable().await.is_some());
        agent.jobs().record_stopped(7).unwrap();
        assert!(agent.healable().await.is_none());
    }

    #[tokio::test]
    async fn heal_tick_runs_for_the_legacy_component() {
        assert!(heal_tick_runs(None, &[]));
        assert!(heal_tick_runs(None, &[7]));

        let dir = tempfile::TempDir::new().unwrap();
        let agent = job_agent(dir.path());
        assert!(agent.healable().await.is_none(), "nothing is tracked");
        mark_running(&agent).await;
        agent.jobs().record_stopped(7).unwrap();
        assert!(agent.healable().await.is_some());
    }

    #[tokio::test]
    async fn a_late_start_refused_at_its_second_check_removes_what_it_wrote() {
        let dir = tempfile::TempDir::new().unwrap();
        let agent = job_agent(dir.path());
        let token = dir.path().join("token");
        let config = dir.path().join("k0s.yaml");
        std::fs::write(&token, "join-token").unwrap();
        std::fs::write(&config, "cfg").unwrap();
        let written = [token.clone(), config.clone()];

        agent.admit_start(7).await.unwrap();
        agent
            .stop_job_with(
                7,
                false,
                || async { UnitPresence::None },
                || async { Ok(()) },
            )
            .await
            .unwrap();
        let err = agent
            .commit_start(7, &written, || async { Ok(()) })
            .await
            .expect_err("job 7 was stopped meanwhile");
        assert!(was_refused(&err), "{err:#}");
        assert!(!token.exists() && !config.exists());

        let other_dir = tempfile::TempDir::new().unwrap();
        let other = job_agent(other_dir.path());
        let kept = other_dir.path().join("token");
        std::fs::write(&kept, "join-token").unwrap();
        other
            .commit_start(8, std::slice::from_ref(&kept), || async { Ok(()) })
            .await
            .unwrap();
        assert!(kept.exists(), "a start that goes ahead keeps its files");
    }

    #[test]
    fn an_existing_public_directory_must_be_owned_by_the_agent_and_not_writable_by_others() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::TempDir::new().unwrap();
        let (euid, _) = own_ids();
        let root = dir.path().join("spur").join("k8s");
        create_public_dirs(&root, euid).unwrap();
        create_public_dirs(&root, euid).expect("a directory we made is accepted");

        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o775)).unwrap();
        let err = create_public_dirs(&root, euid).expect_err("group-writable");
        assert!(err.to_string().contains("writable"), "{err}");
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o757)).unwrap();
        assert!(create_public_dirs(&root, euid).is_err(), "world-writable");
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();

        let err = create_public_dirs(&root, euid + 1).expect_err("owned by someone else");
        assert!(err.to_string().contains("not owned"), "{err}");

        let parent = root.parent().unwrap();
        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(create_public_dirs(&root, euid).is_err(), "unsafe parent");
        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o755)).unwrap();

        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&root, &link).unwrap();
        assert!(create_public_dirs(&link, euid).is_err(), "a symlink");
    }

    #[tokio::test]
    async fn a_corrupt_stopped_job_file_fails_a_job_start_closed() {
        let dir = tempfile::TempDir::new().unwrap();
        let agent = job_agent(dir.path());
        agent.jobs().record_stopped(3).unwrap();
        let file = dir.path().join("state/k8s-cluster/stopped");
        std::fs::write(&file, "3\nnot-a-job\n").unwrap();

        let err = agent.admit_start(7).await.expect_err("fails closed");
        assert!(!was_refused(&err));
        assert!(
            format!("{err:#}").contains(&file.display().to_string()),
            "{err:#}"
        );
        let err = agent
            .commit_start(7, &[], || async { Ok(()) })
            .await
            .expect_err("fails closed");
        assert!(format!("{err:#}").contains("stopped"), "{err:#}");

        let ran = agent.commit_start(0, &[], || async { Ok(1) }).await;
        assert_eq!(ran.unwrap(), 1, "a zero-id start does not read the file");

        let err = agent
            .stop_job_with(
                8,
                false,
                || async { UnitPresence::None },
                || async { Ok(()) },
            )
            .await
            .expect_err("a stop fails closed too; the file is repaired by hand");
        assert!(!was_refused(&err));
        assert!(
            format!("{err:#}").contains(&file.display().to_string()),
            "{err:#}"
        );
        assert_eq!(std::fs::read(&file).unwrap(), b"3\nnot-a-job\n");

        std::fs::write(&file, [0xff, 0xfe, b'\n']).unwrap();
        let err = agent
            .stop_job_with(
                8,
                false,
                || async { UnitPresence::None },
                || async { Ok(()) },
            )
            .await
            .expect_err("a file that is not UTF-8 is just as unreadable");
        assert!(
            format!("{err:#}").contains(&file.display().to_string()),
            "{err:#}"
        );
    }

    #[tokio::test]
    async fn start_for_a_job_is_refused_on_a_node_with_an_untracked_live_component() {
        let dir = tempfile::TempDir::new().unwrap();
        let agent = job_agent(dir.path()).with_host_double(true);
        let token = dir.path().join("token");
        std::fs::write(&token, "legacy-token").unwrap();

        let err = agent
            .admit_start(7)
            .await
            .expect_err("a legacy unit is live");
        assert!(was_refused(&err), "{err:#}");
        assert!(
            err.to_string().contains("does not belong to cluster job 7"),
            "{err:#}"
        );
        assert_eq!(agent.cluster_job().await.unwrap(), None);

        let started = AtomicBool::new(false);
        let err = agent
            .commit_start(7, std::slice::from_ref(&token), || async {
                started.store(true, Ordering::SeqCst);
                Ok(())
            })
            .await
            .expect_err("the second check refuses it too");
        assert!(was_refused(&err), "{err:#}");
        assert!(!started.load(Ordering::SeqCst));
        assert!(token.exists(), "files a legacy unit uses are left alone");
        assert_eq!(agent.cluster_job().await.unwrap(), None);
    }

    #[tokio::test]
    async fn start_for_the_recorded_job_is_allowed_when_its_unit_is_untracked() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut agent = job_agent(dir.path());
        agent.admit_start(7).await.unwrap();
        // A restarted spurd that did not adopt job 7's live unit.
        agent.set_host_double(true);

        agent.admit_start(7).await.expect("the same job again");
        let started = AtomicBool::new(false);
        agent
            .commit_start(7, &[], || async {
                started.store(true, Ordering::SeqCst);
                Ok(())
            })
            .await
            .expect("idempotent");
        assert!(started.load(Ordering::SeqCst));
        assert_eq!(agent.cluster_job().await.unwrap(), Some(7));
    }

    #[tokio::test]
    async fn a_zero_id_stop_fences_the_recorded_job() {
        let dir = tempfile::TempDir::new().unwrap();
        let (uid, gid) = own_ids();
        let agent = job_agent(dir.path());
        agent.admit_start(7).await.unwrap();
        agent.install_kubeconfig(7, uid, gid, "kc").await.unwrap();

        let jobs = agent.jobs();
        agent
            .stop_job_with(
                0,
                false,
                || async { UnitPresence::None },
                || async {
                    assert!(jobs.is_stopped(7).unwrap(), "fenced before the stop runs");
                    Ok(())
                },
            )
            .await
            .unwrap();
        assert_eq!(agent.cluster_job().await.unwrap(), None);
        assert!(!dir.path().join("run/k8s/7").exists());
        let err = agent.admit_start(7).await.expect_err("job 7 is fenced");
        assert!(was_refused(&err), "{err:#}");

        let legacy_dir = tempfile::TempDir::new().unwrap();
        let legacy = job_agent(legacy_dir.path());
        let jobs = legacy.jobs();
        legacy
            .stop_job_with(
                0,
                false,
                || async { UnitPresence::None },
                || async {
                    assert!(jobs.stopped().unwrap().is_empty(), "nothing to fence");
                    Ok(())
                },
            )
            .await
            .unwrap();
        assert!(legacy.jobs().stopped().unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_unparseable_owner_file_fails_job_starts_and_stops_closed() {
        let dir = tempfile::TempDir::new().unwrap();
        let agent = job_agent(dir.path());
        agent.admit_start(7).await.unwrap();
        let file = dir.path().join("state/k8s-cluster/job");
        std::fs::write(&file, "seven").unwrap();
        let names_file =
            |err: &anyhow::Error| format!("{err:#}").contains(&file.display().to_string());

        let err = agent.admit_start(8).await.expect_err("fails closed");
        assert!(!was_refused(&err) && names_file(&err), "{err:#}");
        let err = agent
            .stop_job_with(
                8,
                false,
                || async { UnitPresence::None },
                || async { Ok(()) },
            )
            .await
            .expect_err("fails closed");
        assert!(!was_refused(&err) && names_file(&err), "{err:#}");

        let stopped = AtomicBool::new(false);
        agent
            .stop_job_with(
                0,
                false,
                || async { UnitPresence::None },
                || async {
                    stopped.store(true, Ordering::SeqCst);
                    Ok(())
                },
            )
            .await
            .expect("a zero-id stop behaves as before");
        assert!(stopped.load(Ordering::SeqCst));
        let ran = agent.commit_start(0, &[], || async { Ok(1) }).await;
        assert_eq!(ran.unwrap(), 1);
    }

    #[tokio::test]
    async fn a_stop_that_cannot_release_the_job_reports_failure_and_converges_on_retry() {
        let dir = tempfile::TempDir::new().unwrap();
        let agent = job_agent(dir.path());
        agent.admit_start(7).await.unwrap();
        mark_running(&agent).await;
        // A plain file where the job's kubeconfig directory belongs cannot be removed as one.
        let root = dir.path().join("run").join("k8s");
        std::fs::create_dir_all(&root).unwrap();
        let blocker = root.join("7");
        std::fs::write(&blocker, "x").unwrap();

        let err = agent
            .stop_job_with(
                7,
                false,
                || async { UnitPresence::Live },
                || async { Ok(()) },
            )
            .await
            .expect_err("the job's state could not be released");
        assert!(!was_refused(&err));
        assert_eq!(
            agent.cluster_job().await.unwrap(),
            Some(7),
            "kept for the retry"
        );

        std::fs::remove_file(&blocker).unwrap();
        agent
            .stop_job_with(
                7,
                false,
                || async { UnitPresence::None },
                || async { Ok(()) },
            )
            .await
            .expect("the retry converges");
        assert_eq!(agent.cluster_job().await.unwrap(), None);
    }

    #[tokio::test]
    async fn a_zero_id_stop_keeps_a_job_start_out_until_it_ends() {
        let dir = tempfile::TempDir::new().unwrap();
        let agent = job_agent(dir.path());

        agent
            .stop_job_with(
                0,
                false,
                || async { UnitPresence::None },
                || async {
                    let err = agent.admit_start(7).await.unwrap_err();
                    assert!(
                        err.downcast_ref::<TeardownInProgress>().is_some(),
                        "{err:#}"
                    );
                    Ok(())
                },
            )
            .await
            .unwrap();
        assert_eq!(agent.cluster_job().await.unwrap(), None);
        assert!(!agent.jobs().is_stopped(7).unwrap());
        agent.admit_start(7).await.unwrap();
    }

    #[tokio::test]
    async fn an_undetermined_unit_state_is_a_retryable_refusal() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut agent = job_agent(dir.path());
        agent.set_host_unit_presence(UnitPresence::Undetermined);
        let retryable = |err: &anyhow::Error| {
            err.downcast_ref::<UnitStateUndetermined>().is_some() && !was_refused(err)
        };

        let err = agent.admit_start(7).await.expect_err("cannot tell");
        assert!(retryable(&err), "{err:#}");
        assert!(
            err.to_string().contains("could not be determined"),
            "{err:#}"
        );
        assert_eq!(agent.cluster_job().await.unwrap(), None);
        let err = agent
            .commit_start(7, &[], || async { Ok(()) })
            .await
            .expect_err("cannot tell");
        assert!(retryable(&err), "{err:#}");

        let stopped = AtomicBool::new(false);
        let err = agent
            .stop_job_with(
                7,
                false,
                || async { UnitPresence::Undetermined },
                || async {
                    stopped.store(true, Ordering::SeqCst);
                    Ok(())
                },
            )
            .await
            .expect_err("cannot tell");
        assert!(retryable(&err), "{err:#}");
        assert!(!stopped.load(Ordering::SeqCst));
        assert!(agent.jobs().is_stopped(7).unwrap(), "still fenced");

        // With the job recorded the unit is its own, so an undetermined probe still stops it.
        let other_dir = tempfile::TempDir::new().unwrap();
        let other = job_agent(other_dir.path());
        other.admit_start(8).await.unwrap();
        let stopped = AtomicBool::new(false);
        other
            .stop_job_with(
                8,
                false,
                || async { UnitPresence::Undetermined },
                || async {
                    stopped.store(true, Ordering::SeqCst);
                    Ok(())
                },
            )
            .await
            .unwrap();
        assert!(stopped.load(Ordering::SeqCst));
    }

    const NODES_JSON: &str = r#"{"items":[
        {"metadata":{"name":"w1"},"status":{"conditions":[
            {"type":"MemoryPressure","status":"False"},
            {"type":"Ready","status":"True"}]}},
        {"metadata":{"name":"w2"},"status":{"conditions":[
            {"type":"Ready","status":"False"}]}},
        {"metadata":{"name":"w3"},"status":{"conditions":[
            {"type":"Ready","status":"Unknown"}]}}
    ]}"#;

    #[test]
    fn parses_ready_and_not_ready_nodes() {
        let nodes = parse_k8s_nodes(NODES_JSON).unwrap();
        let summary: Vec<(&str, bool)> = nodes.iter().map(|n| (n.name.as_str(), n.ready)).collect();
        assert_eq!(summary, [("w1", true), ("w2", false), ("w3", false)]);
    }

    #[test]
    fn a_node_without_a_ready_condition_is_not_ready() {
        let json = r#"{"items":[
            {"metadata":{"name":"fresh"},"status":{}},
            {"metadata":{"name":"other"},"status":{"conditions":[{"type":"DiskPressure","status":"True"}]}}
        ]}"#;
        let nodes = parse_k8s_nodes(json).unwrap();
        assert_eq!(nodes.len(), 2);
        assert!(nodes.iter().all(|n| !n.ready));
    }

    #[test]
    fn empty_output_is_no_nodes() {
        assert!(parse_k8s_nodes("").unwrap().is_empty());
        assert!(parse_k8s_nodes("  \n").unwrap().is_empty());
        assert!(parse_k8s_nodes(r#"{"items":[]}"#).unwrap().is_empty());
    }

    #[test]
    fn unparseable_output_is_an_error() {
        assert!(parse_k8s_nodes("error: the server is unavailable").is_err());
    }

    #[test]
    fn the_agent_reports_its_lowercased_hostname() {
        assert_eq!(
            kubernetes_node_name_from(|| Ok(OsString::from("GPU-Node-07.Lab"))),
            "gpu-node-07.lab"
        );
        let unreadable = || Err(std::io::Error::other("no hostname"));
        assert_eq!(kubernetes_node_name_from(unreadable), "");
    }

    #[test]
    fn list_nodes_asks_for_json_with_a_bounded_request() {
        let args = list_nodes_args();
        assert_eq!(&args[..5], ["kubectl", "get", "nodes", "-o", "json"]);
        assert!(args.iter().any(|a| a == "--request-timeout=8s"));
        assert!(LIST_NODES_TIMEOUT > Duration::from_secs(8));
    }

    fn marker_with_role(role: ClusterRole) -> ClusterSupervisor {
        ClusterSupervisor::new(ClusterConfig {
            role,
            k0s_binary: PathBuf::from("/nonexistent/k0s"),
            k0s_config: None,
            join_token_file: None,
            node_ip: None,
        })
    }

    #[tokio::test]
    async fn list_k8s_nodes_runs_on_a_control_plane_component_of_the_job() {
        let dir = tempfile::TempDir::new().unwrap();
        let agent = job_agent(dir.path());
        agent.admit_start(7).await.unwrap();
        *agent.active.lock().await = Some(marker_with_role(ClusterRole::Controller));

        let nodes = agent
            .list_k8s_nodes_with(7, no_unit, || async { Ok(NODES_JSON.to_string()) })
            .await
            .unwrap();
        assert_eq!(nodes.len(), 3);
    }

    #[tokio::test]
    async fn list_k8s_nodes_is_refused_for_another_job_or_without_a_control_plane() {
        let dir = tempfile::TempDir::new().unwrap();
        let agent = job_agent(dir.path());
        let ran = AtomicBool::new(false);
        let run = || async {
            ran.store(true, Ordering::SeqCst);
            Ok(NODES_JSON.to_string())
        };

        let err = agent
            .list_k8s_nodes_with(7, no_unit, run)
            .await
            .expect_err("no component");
        assert!(was_refused(&err), "{err:#}");

        agent.admit_start(7).await.unwrap();
        *agent.active.lock().await = Some(marker_with_role(ClusterRole::Worker));
        let err = agent
            .list_k8s_nodes_with(7, no_unit, run)
            .await
            .expect_err("a worker");
        assert!(was_refused(&err), "{err:#}");

        *agent.active.lock().await = Some(marker_with_role(ClusterRole::Single));
        let err = agent
            .list_k8s_nodes_with(8, no_unit, run)
            .await
            .expect_err("job 7 owns it");
        assert!(was_refused(&err), "{err:#}");
        let err = agent
            .list_k8s_nodes_with(0, no_unit, run)
            .await
            .expect_err("not the legacy cluster");
        assert!(was_refused(&err), "{err:#}");
        assert!(!ran.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn list_k8s_nodes_checks_the_role_before_reading_the_owner_record() {
        let dir = tempfile::TempDir::new().unwrap();
        let agent = job_agent(dir.path());
        let store_dir = dir.path().join("state").join(JOB_STATE_DIR);
        std::fs::create_dir_all(&store_dir).unwrap();
        std::fs::write(store_dir.join(OWNER_FILE), "not a job id").unwrap();

        let err = agent
            .list_k8s_nodes_with(7, no_unit, || async { Ok(NODES_JSON.to_string()) })
            .await
            .expect_err("no component runs here");
        assert!(was_refused(&err), "{err:#}");
    }

    #[tokio::test]
    async fn list_k8s_nodes_serves_the_legacy_cluster_for_job_zero() {
        let dir = tempfile::TempDir::new().unwrap();
        let agent = job_agent(dir.path());
        *agent.active.lock().await = Some(marker_with_role(ClusterRole::Controller));
        let nodes = agent
            .list_k8s_nodes_with(0, no_unit, || async { Ok(NODES_JSON.to_string()) })
            .await
            .unwrap();
        assert_eq!(nodes.len(), 3);
    }

    #[tokio::test]
    async fn legacy_kubeconfig_and_token_are_refused_on_a_job_node() {
        let dir = tempfile::TempDir::new().unwrap();
        let agent = job_agent(dir.path());
        agent.admit_start(7).await.unwrap();
        *agent.active.lock().await = Some(marker_with_role(ClusterRole::Controller));

        // Job 0 is the legacy cluster; this node's k0s belongs to job 7, so every legacy request
        // is refused before it can read job 7's admin credentials or mint a token.
        let err = agent
            .admin_kubeconfig(0)
            .await
            .expect_err("job 7 owns this node");
        assert!(was_refused(&err), "{err:#}");
        let err = agent
            .user_kubeconfig(0, "alice", "ns", "sa")
            .await
            .expect_err("job 7 owns this node");
        assert!(was_refused(&err), "{err:#}");
        let err = agent
            .create_join_token(0, "worker", 0)
            .await
            .expect_err("job 7 owns this node");
        assert!(was_refused(&err), "{err:#}");
    }

    #[tokio::test]
    async fn a_damaged_owner_record_refuses_kubeconfig_and_token_but_not_a_stop() {
        let dir = tempfile::TempDir::new().unwrap();
        let store_dir = dir.path().join("state").join(JOB_STATE_DIR);
        std::fs::create_dir_all(&store_dir).unwrap();
        std::fs::write(store_dir.join(OWNER_FILE), "not a job id").unwrap();

        let agent = Arc::new(job_agent(dir.path()));

        // A legacy kubeconfig or join token fails closed on a damaged record (`require_cluster_job`):
        // a damaged record must not read as "no job here" and expose a cluster job's k0s.
        assert!(agent.admin_kubeconfig(0).await.is_err());
        assert!(agent.user_kubeconfig(0, "alice", "ns", "sa").await.is_err());
        assert!(agent.create_join_token(0, "worker", 0).await.is_err());

        // A stop stays permissive: it does not read the owner file, so the damaged record does not
        // block it (here it reaches the host double rather than refusing on the record).
        if let Err(e) = agent.stop(false).await {
            assert!(
                !format!("{e:#}").contains("unreadable"),
                "a stop must not fail closed on the record: {e:#}"
            );
        }
    }

    #[tokio::test]
    async fn a_failing_kubectl_is_not_a_refusal() {
        let dir = tempfile::TempDir::new().unwrap();
        let agent = job_agent(dir.path());
        agent.admit_start(7).await.unwrap();
        *agent.active.lock().await = Some(marker_with_role(ClusterRole::Controller));
        let err = agent
            .list_k8s_nodes_with(7, no_unit, || async { anyhow::bail!("connection refused") })
            .await
            .expect_err("kubectl failed");
        assert!(!was_refused(&err), "{err:#}");
    }

    async fn no_unit() -> AdoptOutcome {
        AdoptOutcome::NoUnit
    }

    async fn live_unit() -> AdoptOutcome {
        AdoptOutcome::Running(marker_with_role(ClusterRole::Single))
    }

    #[tokio::test]
    async fn a_job_cluster_start_completes_after_its_caller_goes_away() {
        let dir = tempfile::TempDir::new().unwrap();
        let agent = Arc::new(job_agent(dir.path()));
        agent.admit_start(7).await.unwrap();

        let (reached_tx, reached_rx) = tokio::sync::oneshot::channel::<()>();
        let (go_tx, go_rx) = tokio::sync::oneshot::channel::<()>();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
        let mut call = Box::pin(agent.run_detached(7, move |agent| async move {
            let _ = reached_tx.send(());
            let _ = go_rx.await;
            let tracked = agent.clone();
            let outcome = agent
                .commit_start(7, &[], || async move {
                    *tracked.active.lock().await = Some(marker_supervisor());
                    Ok("active".to_string())
                })
                .await;
            let _ = done_tx.send(());
            outcome
        }));
        tokio::select! {
            biased;
            _ = &mut call => panic!("the start cannot finish before it is released"),
            _ = reached_rx => {}
        }
        drop(call);
        go_tx.send(()).unwrap();
        done_rx
            .await
            .expect("the start ran on after its caller left");

        assert!(agent.active.lock().await.is_some());
        assert_eq!(agent.cluster_job().await.unwrap(), Some(7));
    }

    #[tokio::test]
    async fn an_untracked_live_unit_of_the_recorded_job_is_adopted_on_the_heal_tick() {
        let dir = tempfile::TempDir::new().unwrap();
        let agent = job_agent(dir.path());
        agent.admit_start(7).await.unwrap();
        assert!(agent.active.lock().await.is_none());

        agent.adopt_untracked_job_unit(None, live_unit).await;
        assert!(agent.active.lock().await.is_some());
        assert_eq!(agent.cluster_job().await.unwrap(), Some(7));
    }

    #[tokio::test]
    async fn an_untracked_live_unit_is_adopted_when_its_job_lists_nodes() {
        let dir = tempfile::TempDir::new().unwrap();
        let agent = job_agent(dir.path());
        agent.admit_start(7).await.unwrap();

        let nodes = agent
            .list_k8s_nodes_with(7, live_unit, || async { Ok(NODES_JSON.to_string()) })
            .await
            .unwrap();
        assert_eq!(nodes.len(), 3);

        let other_dir = tempfile::TempDir::new().unwrap();
        let other = job_agent(other_dir.path());
        other.admit_start(7).await.unwrap();
        let err = other
            .list_k8s_nodes_with(8, live_unit, || async { Ok(NODES_JSON.to_string()) })
            .await
            .expect_err("job 7 owns the node");
        assert!(was_refused(&err), "{err:#}");
        assert!(other.active.lock().await.is_none());
    }

    #[tokio::test]
    async fn a_stopped_jobs_unit_is_not_adopted() {
        assert!(!adoption_wanted(false, Some(7), &[7], None));
        let dir = tempfile::TempDir::new().unwrap();
        let agent = job_agent(dir.path());
        agent.admit_start(7).await.unwrap();
        agent.jobs().record_stopped(7).unwrap();

        agent.adopt_untracked_job_unit(None, live_unit).await;
        assert!(agent.active.lock().await.is_none());
    }

    #[tokio::test]
    async fn a_unit_without_a_recorded_job_is_left_to_the_startup_adoption() {
        assert!(!adoption_wanted(false, None, &[], None));
        assert!(!adoption_wanted(true, Some(7), &[], None));
        assert!(adoption_wanted(false, Some(7), &[3], Some(7)));
        assert!(!adoption_wanted(false, Some(7), &[], Some(8)));

        let dir = tempfile::TempDir::new().unwrap();
        let agent = job_agent(dir.path());
        agent.adopt_untracked_job_unit(None, live_unit).await;
        assert!(agent.active.lock().await.is_none());
    }

    #[tokio::test]
    async fn request_paths_never_probe_the_host_under_the_double() {
        let dir = tempfile::TempDir::new().unwrap();
        let agent = job_agent(dir.path());
        agent.admit_start(7).await.unwrap();
        let (uid, gid) = own_ids();

        agent.install_kubeconfig(7, uid, gid, "kc").await.unwrap();
        let status = agent.status().await;
        assert_eq!(status.state, "inactive");
        assert!(status.role.is_empty());
        let err = agent
            .list_k8s_nodes(7)
            .await
            .expect_err("nothing is tracked and no unit is reported");
        assert!(was_refused(&err), "{err:#}");
        agent
            .adopt_untracked_job_unit(None, || agent.find_running_unit())
            .await;

        assert!(agent.active.lock().await.is_none());
        assert!(
            agent.blocked_host_probes.load(Ordering::SeqCst) >= 4,
            "each path reached the guard instead of the host"
        );
    }

    #[tokio::test]
    async fn status_adopts_an_untracked_unit_of_the_recorded_job() {
        let dir = tempfile::TempDir::new().unwrap();
        let agent = job_agent(dir.path());
        agent.admit_start(7).await.unwrap();

        agent.status_with(live_unit).await;
        assert!(agent.active.lock().await.is_some());
        assert_eq!(agent.cluster_job().await.unwrap(), Some(7));
    }

    #[tokio::test]
    async fn a_failed_reset_is_retried_on_the_next_stop() {
        let dir = tempfile::TempDir::new().unwrap();
        let agent = job_agent(dir.path());
        agent.admit_start(7).await.unwrap();
        mark_running(&agent).await;

        let failed = agent
            .stop_job_with(
                7,
                true,
                || async { UnitPresence::None },
                || async {
                    agent.active.lock().await.take();
                    anyhow::bail!("k0s reset failed")
                },
            )
            .await;
        assert!(failed.is_err());
        assert_eq!(agent.cluster_job().await.unwrap(), Some(7));
        leave_cluster_data(dir.path());

        let reset_again = AtomicBool::new(false);
        agent
            .stop_job_with(
                7,
                true,
                || async { UnitPresence::None },
                || async {
                    reset_again.store(true, Ordering::SeqCst);
                    Ok(())
                },
            )
            .await
            .unwrap();
        assert!(reset_again.load(Ordering::SeqCst), "the reset ran again");
        assert_eq!(agent.cluster_job().await.unwrap(), None);
    }

    /// Runs `first` as a stop whose host step parks until released, polls `second` once so it
    /// reaches its wait on the teardown, then releases `first`. Returns both outcomes.
    async fn overlapped<A, B>(
        first: A,
        second: B,
        parked: Arc<tokio::sync::Notify>,
    ) -> (A::Output, B::Output)
    where
        A: std::future::Future,
        B: std::future::Future,
    {
        let release = parked;
        let second_run = async {
            tokio::pin!(second);
            tokio::select! {
                biased;
                _ = &mut second => panic!("the second stop finished while the first still ran"),
                _ = std::future::ready(()) => {}
            }
            release.notify_one();
            second.await
        };
        tokio::join!(first, second_run)
    }

    #[tokio::test]
    async fn two_concurrent_stops_for_one_job_run_one_reset_and_agree() {
        let dir = tempfile::TempDir::new().unwrap();
        let agent = job_agent(dir.path());
        agent.admit_start(7).await.unwrap();
        mark_running(&agent).await;
        let resets = AtomicU64::new(0);
        let release = Arc::new(tokio::sync::Notify::new());
        let first = agent.stop_job_with(
            7,
            true,
            || async { UnitPresence::None },
            || async {
                resets.fetch_add(1, Ordering::SeqCst);
                release.notified().await;
                agent.active.lock().await.take();
                Ok(())
            },
        );
        let second = agent.stop_job_with(
            7,
            true,
            || async { UnitPresence::None },
            || async {
                resets.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
        );
        let (a, b) = overlapped(first, second, release.clone()).await;
        assert!(a.is_ok() && b.is_ok());
        assert_eq!(resets.load(Ordering::SeqCst), 1, "exactly one reset ran");
        assert_eq!(agent.cluster_job().await.unwrap(), None);
    }

    #[tokio::test]
    async fn a_start_is_refused_while_a_teardown_runs_and_admitted_after() {
        let dir = tempfile::TempDir::new().unwrap();
        let agent = job_agent(dir.path());
        let release = Arc::new(tokio::sync::Notify::new());
        let stop = agent.stop_job_with(
            0,
            true,
            || async { UnitPresence::None },
            || async {
                release.notified().await;
                Ok(())
            },
        );
        let start = async {
            let err = agent.admit_start(9).await.unwrap_err();
            assert!(
                err.downcast_ref::<TeardownInProgress>().is_some(),
                "{err:#}"
            );
            let err = agent
                .commit_start(9, &[], || async { Ok(()) })
                .await
                .unwrap_err();
            assert!(
                err.downcast_ref::<TeardownInProgress>().is_some(),
                "{err:#}"
            );
            release.notify_one();
        };
        let (stopped, ()) = tokio::join!(stop, start);
        stopped.unwrap();
        agent.admit_start(9).await.unwrap();
    }

    #[tokio::test]
    async fn a_stop_for_a_stale_job_during_a_teardown_keeps_the_owner() {
        let dir = tempfile::TempDir::new().unwrap();
        let agent = job_agent(dir.path());
        agent.admit_start(7).await.unwrap();
        mark_running(&agent).await;
        let stale_ran = AtomicBool::new(false);
        let release = Arc::new(tokio::sync::Notify::new());
        let first = agent.stop_job_with(
            7,
            true,
            || async { UnitPresence::None },
            || async {
                release.notified().await;
                anyhow::bail!("k0s reset failed")
            },
        );
        let stale = agent.stop_job_with(
            3,
            true,
            || async { UnitPresence::None },
            || async {
                stale_ran.store(true, Ordering::SeqCst);
                Ok(())
            },
        );
        let (a, b) = overlapped(first, stale, release.clone()).await;
        assert!(a.is_err());
        assert!(was_refused(&b.unwrap_err()));
        assert!(!stale_ran.load(Ordering::SeqCst));
        assert_eq!(agent.cluster_job().await.unwrap(), Some(7));
    }

    #[tokio::test]
    async fn a_start_refused_at_commit_leaves_no_cluster_data() {
        let dir = tempfile::TempDir::new().unwrap();
        let agent = job_agent(dir.path());
        agent.admit_start(7).await.unwrap();
        agent
            .stop_job_with(
                7,
                true,
                || async { UnitPresence::None },
                || async { Ok(()) },
            )
            .await
            .unwrap();

        let started = AtomicBool::new(false);
        let err = agent
            .launch_committed(7, ClusterRole::Single, &[], || async {
                started.store(true, Ordering::SeqCst);
                Ok(())
            })
            .await
            .expect_err("job 7 was stopped meanwhile");
        assert!(was_refused(&err), "{err:#}");
        assert!(!started.load(Ordering::SeqCst));
        assert!(!agent.cluster_data_left().await.unwrap());
    }

    #[tokio::test]
    async fn a_committed_start_has_the_storage_manifest_in_place_when_the_unit_launches() {
        for job in [0u32, 7] {
            let dir = tempfile::TempDir::new().unwrap();
            let agent = job_agent(dir.path());
            if job != 0 {
                agent.admit_start(job).await.unwrap();
            }
            let path = dir
                .path()
                .join("k0s-data/manifests/local-path/local-path.yaml");
            let expected = spur_core::k0s::k0s_local_path_manifest(&agent.local_path_dir);
            let seen = agent
                .launch_committed(job, ClusterRole::Controller, &[], || async {
                    Ok(std::fs::read_to_string(&path).ok())
                })
                .await
                .unwrap();
            assert_eq!(seen.as_deref(), Some(expected.as_str()), "job {job}");
        }
    }

    #[tokio::test]
    async fn a_worker_start_writes_no_storage_manifest() {
        let dir = tempfile::TempDir::new().unwrap();
        let agent = job_agent(dir.path());
        agent
            .launch_committed(0, ClusterRole::Worker, &[], || async { Ok(()) })
            .await
            .unwrap();
        assert!(!agent.cluster_data_left().await.unwrap());
    }

    #[test]
    fn the_manifest_directory_follows_the_k0s_data_directory() {
        let agent = K0sAgent::from_config(&spur_core::config::ClusterConfig::default());
        assert_eq!(
            agent.manifests_dir(),
            Path::new(spur_core::k0s::K0S_MANIFESTS_DIR)
        );
    }

    #[tokio::test]
    async fn a_stop_with_reset_succeeds_where_k0s_was_never_installed() {
        let dir = tempfile::TempDir::new().unwrap();
        let agent = job_agent(dir.path());
        agent.admit_start(7).await.unwrap();

        let ran = AtomicBool::new(false);
        agent
            .stop_job_with(
                7,
                true,
                || async { UnitPresence::None },
                || async {
                    ran.store(true, Ordering::SeqCst);
                    anyhow::bail!("failed to run `k0s reset`")
                },
            )
            .await
            .unwrap();
        assert!(!ran.load(Ordering::SeqCst), "there was nothing to reset");
        assert_eq!(agent.cluster_job().await.unwrap(), None);
    }

    #[tokio::test]
    async fn a_restart_after_a_failed_reset_keeps_the_owner_until_the_reset_succeeds() {
        let dir = tempfile::TempDir::new().unwrap();
        let agent = job_agent(dir.path());
        agent.admit_start(7).await.unwrap();
        leave_cluster_data(dir.path());
        let failed = agent
            .stop_job_with(
                7,
                true,
                || async { UnitPresence::None },
                || async { anyhow::bail!("k0s reset failed") },
            )
            .await;
        assert!(failed.is_err());

        let restarted = job_agent(dir.path());
        restarted.adopt(AdoptOutcome::NoUnit).await;
        assert_eq!(restarted.cluster_job().await.unwrap(), Some(7));

        let reset_ran = AtomicBool::new(false);
        restarted
            .stop_job_with(
                7,
                true,
                || async { UnitPresence::None },
                || async {
                    reset_ran.store(true, Ordering::SeqCst);
                    std::fs::remove_dir_all(dir.path().join("k0s-data")).unwrap();
                    Ok(())
                },
            )
            .await
            .unwrap();
        assert!(reset_ran.load(Ordering::SeqCst), "the retried stop reset");
        assert_eq!(restarted.cluster_job().await.unwrap(), None);
    }

    #[tokio::test]
    async fn a_stop_without_reset_and_nothing_present_still_succeeds() {
        let dir = tempfile::TempDir::new().unwrap();
        let agent = job_agent(dir.path());
        agent.admit_start(7).await.unwrap();

        let stopped_anything = AtomicBool::new(false);
        agent
            .stop_job_with(
                7,
                false,
                || async { UnitPresence::None },
                || async {
                    stopped_anything.store(true, Ordering::SeqCst);
                    Ok(())
                },
            )
            .await
            .unwrap();
        assert!(!stopped_anything.load(Ordering::SeqCst));
        assert_eq!(agent.cluster_job().await.unwrap(), None);
    }

    #[tokio::test]
    async fn status_reports_the_recorded_job() {
        let dir = tempfile::TempDir::new().unwrap();
        let agent = job_agent(dir.path());
        assert_eq!(agent.status_with(live_unit).await.cluster_job, 0);

        agent.admit_start(7).await.unwrap();
        assert_eq!(agent.status_with(live_unit).await.cluster_job, 7);
    }

    #[tokio::test]
    async fn kubeconfig_for_another_job_is_refused() {
        let dir = tempfile::TempDir::new().unwrap();
        let agent = job_agent(dir.path());
        for owner in [None, Some(7)] {
            if let Some(job) = owner {
                agent.admit_start(job).await.unwrap();
            }
            let err = agent
                .admin_kubeconfig(8)
                .await
                .expect_err("job 8 does not own this node");
            assert!(was_refused(&err), "{err:#}");
            assert!(err.to_string().contains("job 8"), "{err:#}");
            let err = agent
                .user_kubeconfig(8, "u", "n", "sa")
                .await
                .expect_err("job 8 does not own this node");
            assert!(was_refused(&err), "{err:#}");
        }
    }

    #[tokio::test]
    async fn join_token_for_another_job_is_refused() {
        let dir = tempfile::TempDir::new().unwrap();
        let agent = job_agent(dir.path());
        agent.admit_start(7).await.unwrap();
        let err = agent
            .create_join_token(8, "worker", 0)
            .await
            .expect_err("job 8 does not own this node");
        assert!(was_refused(&err), "{err:#}");
        assert!(err.to_string().contains("job 8"), "{err:#}");
    }

    #[tokio::test]
    async fn the_job_check_passes_for_the_owner_and_only_job_zero_without_a_record() {
        let dir = tempfile::TempDir::new().unwrap();
        let agent = job_agent(dir.path());
        // Job 0 (legacy) is allowed on a node with no cluster-job record.
        agent.require_cluster_job(0).await.unwrap();

        agent.admit_start(7).await.unwrap();
        agent.require_cluster_job(7).await.unwrap();
        // Once job 7 owns the node, a legacy (job 0) request is refused like any other job's.
        assert!(agent.require_cluster_job(0).await.is_err());
        assert!(agent.require_cluster_job(8).await.is_err());
    }

    #[tokio::test]
    async fn a_zero_id_start_is_refused_while_a_job_owns_the_node() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut agent = job_agent(dir.path());
        agent.set_enabled(true);
        let agent = Arc::new(agent);
        agent.admit_start(7).await.unwrap();

        let err = agent
            .start(ClusterRole::Single, None, None, None, 0)
            .await
            .expect_err("job 7 owns the node");
        assert!(was_refused(&err), "{err:#}");
        assert!(err.to_string().contains("job 7"), "{err:#}");
        assert_eq!(agent.cluster_job().await.unwrap(), Some(7));
    }

    #[tokio::test]
    async fn a_zero_id_start_with_no_owner_goes_ahead_as_before() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut agent = job_agent(dir.path());
        agent.set_enabled(true);
        let err = Arc::new(agent)
            .start(ClusterRole::Single, None, None, None, 0)
            .await
            .expect_err("the host double stops the start itself");
        assert!(!was_refused(&err), "{err:#}");
        assert!(err.to_string().contains("test double"), "{err:#}");
    }

    #[tokio::test]
    async fn a_zero_id_start_is_refused_on_an_unreadable_owner_record() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut agent = job_agent(dir.path());
        agent.set_enabled(true);
        let record = dir
            .path()
            .join("state")
            .join(JOB_STATE_DIR)
            .join(OWNER_FILE);
        std::fs::create_dir_all(record.parent().unwrap()).unwrap();
        std::fs::write(&record, "not a job id").unwrap();

        // Fail closed: a damaged record must not read as "no job here" and let a legacy start stamp
        // over a cluster job's k0s, so it is refused before reaching the host at all.
        let err = Arc::new(agent)
            .start(ClusterRole::Single, None, None, None, 0)
            .await
            .expect_err("an unreadable record fails the start closed");
        assert!(err.to_string().contains("unreadable"), "{err:#}");
        assert_eq!(std::fs::read_to_string(&record).unwrap(), "not a job id");
    }

    fn leave_cluster_data(dir: &Path) {
        let data = dir.join("k0s-data");
        std::fs::create_dir_all(data.join("etcd")).unwrap();
        std::fs::write(data.join("pki-ca.crt"), "ca").unwrap();
    }

    #[tokio::test]
    async fn a_job_start_is_refused_on_a_node_with_leftover_cluster_data() {
        let dir = tempfile::TempDir::new().unwrap();
        let agent = job_agent(dir.path());
        leave_cluster_data(dir.path());

        let err = agent.admit_start(7).await.expect_err("leftover data");
        assert!(was_refused(&err), "{err:#}");
        let text = err.to_string();
        assert!(
            text.contains(&dir.path().join("k0s-data").display().to_string()),
            "{text}"
        );
        let reset = format!("as root, run `{} reset`", agent.k0s_binary.display());
        assert!(text.contains(&reset), "{text}");
        assert!(!text.contains("spur k8s down"), "{text}");
        assert_eq!(agent.cluster_job().await.unwrap(), None);
    }

    #[tokio::test]
    async fn an_empty_or_missing_data_dir_is_fine() {
        let dir = tempfile::TempDir::new().unwrap();
        let agent = job_agent(dir.path());
        agent.admit_start(7).await.expect("no data directory");

        let other = tempfile::TempDir::new().unwrap();
        let agent = job_agent(other.path());
        std::fs::create_dir_all(other.path().join("k0s-data")).unwrap();
        agent.admit_start(7).await.expect("an empty data directory");
    }

    #[tokio::test]
    async fn the_recorded_jobs_own_data_does_not_block_its_repeated_start() {
        let dir = tempfile::TempDir::new().unwrap();
        let agent = job_agent(dir.path());
        agent.admit_start(7).await.unwrap();
        leave_cluster_data(dir.path());
        agent.admit_start(7).await.expect("job 7's own data");
    }

    #[test]
    fn plan_stop_with_reset_runs_for_the_owner_even_with_no_component() {
        assert_eq!(plan_name(plan_stop(5, Some(5), false, true)), "stop");
        assert_eq!(plan_name(plan_stop(5, Some(5), true, true)), "stop");
    }

    #[test]
    fn plan_stop_with_reset_still_leaves_an_ownerless_node_alone() {
        assert_eq!(plan_name(plan_stop(5, None, false, true)), "nothing");
        assert_eq!(plan_name(plan_stop(5, None, true, true)), "refuse");
        assert_eq!(plan_name(plan_stop(5, Some(6), false, true)), "refuse");
    }

    #[tokio::test]
    async fn adoption_is_skipped_while_the_fence_is_held() {
        let dir = tempfile::TempDir::new().unwrap();
        let agent = job_agent(dir.path());
        agent.admit_start(7).await.unwrap();
        let ran = AtomicBool::new(false);
        let run = || async {
            ran.store(true, Ordering::SeqCst);
            Ok(NODES_JSON.to_string())
        };

        let fence = agent.fence.lock().await;
        agent.status_with(live_unit).await;
        let err = agent
            .list_k8s_nodes_with(7, live_unit, run)
            .await
            .expect_err("a start or stop holds the fence, so nothing is adopted");
        assert!(was_refused(&err), "{err:#}");
        assert!(agent.active.lock().await.is_none());
        drop(fence);

        agent.list_k8s_nodes_with(7, live_unit, run).await.unwrap();
        assert!(ran.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn a_repeated_start_joins_the_one_in_flight() {
        let dir = tempfile::TempDir::new().unwrap();
        let agent = Arc::new(job_agent(dir.path()));
        let entered = Arc::new(AtomicU64::new(0));
        let (go_tx, go_rx) = tokio::sync::oneshot::channel::<()>();
        let (reached_tx, reached_rx) = tokio::sync::oneshot::channel::<()>();

        let counter = entered.clone();
        let first = agent.run_detached(7, move |_| async move {
            counter.fetch_add(1, Ordering::SeqCst);
            let _ = reached_tx.send(());
            let _ = go_rx.await;
            Ok("active".to_string())
        });
        let counter = entered.clone();
        let repeated = async {
            let _ = reached_rx.await;
            let joined = agent.run_detached(7, move |_| async move {
                counter.fetch_add(1, Ordering::SeqCst);
                Ok("never run".to_string())
            });
            let release = async {
                tokio::task::yield_now().await;
                let _ = go_tx.send(());
            };
            tokio::join!(joined, release).0
        };
        let (first, repeated) = tokio::join!(first, repeated);

        assert_eq!(first.unwrap(), "active");
        assert_eq!(repeated.unwrap(), "active");
        assert_eq!(entered.load(Ordering::SeqCst), 1, "one start body ran");
    }

    #[tokio::test]
    async fn a_start_for_another_job_is_refused_while_one_is_in_flight() {
        let dir = tempfile::TempDir::new().unwrap();
        let agent = Arc::new(job_agent(dir.path()));
        let (go_tx, go_rx) = tokio::sync::oneshot::channel::<()>();
        let (reached_tx, reached_rx) = tokio::sync::oneshot::channel::<()>();

        let first = agent.run_detached(7, move |_| async move {
            let _ = reached_tx.send(());
            let _ = go_rx.await;
            Ok("active".to_string())
        });
        let other = async {
            let _ = reached_rx.await;
            let err = agent
                .run_detached(8, |_| async { Ok("never run".to_string()) })
                .await
                .expect_err("job 7's start is in flight");
            assert!(was_refused(&err), "{err:#}");
            assert!(agent.in_flight_start(8).is_err());
            let _ = go_tx.send(());
        };
        let (first, ()) = tokio::join!(first, other);
        assert_eq!(first.unwrap(), "active");
    }

    #[tokio::test]
    async fn the_in_flight_marker_is_cleared_when_the_start_fails() {
        let dir = tempfile::TempDir::new().unwrap();
        let agent = Arc::new(job_agent(dir.path()));

        let err = agent
            .run_detached(7, |_| async { anyhow::bail!("no space left") })
            .await
            .expect_err("the start fails");
        assert!(err.to_string().contains("no space left"), "{err:#}");
        assert!(agent.in_flight_start(7).unwrap().is_none());

        let err = agent
            .run_detached(7, |_| async {
                if true {
                    panic!("start body panicked");
                }
                Ok(String::new())
            })
            .await
            .expect_err("the start panics");
        assert!(err.to_string().contains("ended unexpectedly"), "{err:#}");
        assert!(agent.in_flight_start(7).unwrap().is_none());

        let state = agent
            .run_detached(7, |_| async { Ok("active".to_string()) })
            .await
            .unwrap();
        assert_eq!(state, "active");
    }

    #[tokio::test(start_paused = true)]
    async fn a_hung_unit_start_releases_the_fence() {
        let dir = tempfile::TempDir::new().unwrap();
        let agent = job_agent(dir.path());
        agent.admit_start(7).await.unwrap();

        let err = agent
            .commit_start(7, &[], || {
                within(
                    UNIT_START_TIMEOUT,
                    "enable and start the k0s unit",
                    std::future::pending::<anyhow::Result<String>>(),
                )
            })
            .await
            .expect_err("the unit start never returns");
        assert!(
            err.to_string().contains("enable and start the k0s unit"),
            "{err:#}"
        );
        assert!(agent.fence.try_lock().is_ok(), "the fence is free again");
        assert!(agent.active.lock().await.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn a_stalled_heal_tick_releases_the_fence_and_a_stop_proceeds() {
        let dir = tempfile::TempDir::new().unwrap();
        let agent = job_agent(dir.path());
        agent.admit_start(7).await.unwrap();
        mark_running(&agent).await;

        let finished = agent
            .heal_under_fence(HEAL_STEP_TIMEOUT, std::future::pending::<()>)
            .await;
        assert!(!finished, "the tick gave up");
        assert!(agent.fence.try_lock().is_ok(), "the fence is free again");

        agent
            .stop_job_with(
                7,
                false,
                || async { UnitPresence::None },
                || async {
                    agent.active.lock().await.take();
                    Ok(())
                },
            )
            .await
            .unwrap();
        assert_eq!(agent.cluster_job().await.unwrap(), None);
    }

    #[tokio::test]
    async fn a_heal_tick_that_finishes_reports_it() {
        let dir = tempfile::TempDir::new().unwrap();
        let agent = job_agent(dir.path());
        assert!(agent.heal_under_fence(HEAL_STEP_TIMEOUT, || async {}).await);
        assert!(agent.fence.try_lock().is_ok());
    }

    fn probe_output(stdout: &str) -> std::io::Result<std::process::Output> {
        use std::os::unix::process::ExitStatusExt;
        Ok(std::process::Output {
            status: std::process::ExitStatus::from_raw(0),
            stdout: stdout.as_bytes().to_vec(),
            stderr: Vec::new(),
        })
    }

    #[test]
    fn a_probe_timeout_is_undetermined_not_a_negative_answer() {
        let timeout: std::io::Result<std::process::Output> =
            Err(std::io::ErrorKind::TimedOut.into());
        assert_eq!(status_verdict(timeout, "active"), None);
        assert_eq!(
            status_verdict(probe_output("inactive\n"), "active"),
            Some(false)
        );
        assert_eq!(
            status_verdict(probe_output("active\n"), "active"),
            Some(true)
        );
        let missing: std::io::Result<std::process::Output> =
            Err(std::io::ErrorKind::NotFound.into());
        assert_eq!(status_verdict(missing, "active"), Some(false));
    }

    #[test]
    fn a_unit_whose_probe_timed_out_is_never_read_as_no_unit() {
        let owner = owner_after_probes(UnitOwner::Spurd, None, Some("active"));
        assert_eq!(
            unit_presence(owner, false, "active"),
            UnitPresence::Undetermined
        );
        let owner = owner_after_probes(UnitOwner::Spurd, Some(false), None);
        assert_eq!(
            unit_presence(owner, false, "unknown"),
            UnitPresence::Undetermined
        );
        assert_eq!(
            owner_after_probes(UnitOwner::Spurd, Some(true), Some("active")),
            UnitOwner::Spurd
        );
        let timed_out = std::io::Error::from(std::io::ErrorKind::TimedOut);
        assert_eq!(
            probe_failure_owner(Some(&timed_out), true),
            UnitOwner::Unknown
        );
    }

    #[test]
    fn a_host_not_booted_with_systemd_has_no_live_component() {
        // `systemctl` exists but exits non-zero every time (a container without systemd).
        assert_eq!(probe_failure_owner(None, false), UnitOwner::NoSystemd);
        let denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        assert_eq!(
            probe_failure_owner(Some(&denied), false),
            UnitOwner::NoSystemd
        );
        assert!(!unit_is_live(UnitOwner::NoSystemd, true, "active"));
        assert_eq!(probe_failure_owner(None, true), UnitOwner::Unknown);

        let dir = tempfile::TempDir::new().unwrap();
        assert!(!systemd_runtime_dir_exists(&dir.path().join("system")));
        std::fs::create_dir(dir.path().join("system")).unwrap();
        assert!(systemd_runtime_dir_exists(&dir.path().join("system")));
    }

    #[test]
    fn only_inactive_or_failed_counts_as_stopped() {
        for state in ["inactive\n", "failed\n"] {
            assert!(stopped_verdict(probe_output(state)), "{state}");
        }
        for state in [
            "active\n",
            "activating\n",
            "deactivating\n",
            "reloading\n",
            "\n",
        ] {
            assert!(!stopped_verdict(probe_output(state)), "{state}");
        }
        let timeout: std::io::Result<std::process::Output> =
            Err(std::io::ErrorKind::TimedOut.into());
        assert!(!stopped_verdict(timeout));
        let missing: std::io::Result<std::process::Output> =
            Err(std::io::ErrorKind::NotFound.into());
        assert!(
            stopped_verdict(missing),
            "no systemctl means no unit running"
        );
    }

    #[test]
    fn a_disable_that_timed_out_is_a_unit_left_running() {
        let timeout = anyhow::Error::from(std::io::Error::from(std::io::ErrorKind::TimedOut));
        let err = disable_outcome(Err(timeout), "k0scontroller.service").unwrap_err();
        assert!(unit_left_running(&err));
        assert!(disable_outcome(Err(anyhow::anyhow!("unit not found")), "u").is_ok());
        assert!(disable_outcome(Ok(()), "u").is_ok());
    }

    #[tokio::test]
    async fn a_stop_dropped_mid_teardown_still_finishes_and_keeps_the_lock() {
        let dir = tempfile::TempDir::new().unwrap();
        let agent = Arc::new(job_agent(dir.path()));
        agent.admit_start(7).await.unwrap();
        mark_running(&agent).await;
        let resets = Arc::new(AtomicU64::new(0));
        let release = Arc::new(tokio::sync::Notify::new());
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();

        let rpc = {
            let (agent, resets, release) = (agent.clone(), resets.clone(), release.clone());
            let held = agent.clone();
            tokio::spawn(async move {
                agent
                    .stop_detached(
                        7,
                        true,
                        || async { UnitPresence::None },
                        move || async move {
                            resets.fetch_add(1, Ordering::SeqCst);
                            let _ = entered_tx.send(());
                            release.notified().await;
                            held.active.lock().await.take();
                            Ok(())
                        },
                    )
                    .await
            })
        };
        entered_rx.await.unwrap();
        rpc.abort();
        let _ = rpc.await;

        assert!(agent.teardown.try_lock().is_err(), "the teardown goes on");
        let err = agent.admit_start(9).await.unwrap_err();
        assert!(
            err.downcast_ref::<TeardownInProgress>().is_some(),
            "{err:#}"
        );

        let again = {
            let resets = resets.clone();
            agent.stop_detached(
                7,
                true,
                || async { UnitPresence::None },
                move || async move {
                    resets.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                },
            )
        };
        tokio::pin!(again);
        for _ in 0..16 {
            tokio::select! {
                biased;
                _ = &mut again => panic!("a stop reported before the running teardown ended"),
                _ = tokio::task::yield_now() => {}
            }
        }
        assert_eq!(agent.cluster_job().await.unwrap(), Some(7));

        release.notify_one();
        again.await.unwrap();
        assert_eq!(resets.load(Ordering::SeqCst), 1, "one reset ran");
        assert_eq!(agent.cluster_job().await.unwrap(), None);
        agent.admit_start(9).await.unwrap();
    }

    #[test]
    fn a_teardown_refusal_reaches_the_start_caller_as_itself() {
        let outcome = StartOutcome::from_result(Err(TeardownInProgress.into()));
        let err = outcome.into_result().unwrap_err();
        assert!(
            err.downcast_ref::<TeardownInProgress>().is_some(),
            "{err:#}"
        );
    }

    #[tokio::test]
    async fn a_detached_start_refused_for_a_teardown_is_retryable_and_leaves_no_files() {
        let dir = tempfile::TempDir::new().unwrap();
        let agent = Arc::new(job_agent(dir.path()));
        let token = dir.path().join("token");
        std::fs::write(&token, "join-token").unwrap();
        agent.admit_start(7).await.unwrap();
        let teardown = agent.teardown.lock().await;

        let written = [token.clone()];
        let err = agent
            .run_detached(7, move |agent| async move {
                agent
                    .commit_start(7, &written, || async { Ok(String::new()) })
                    .await
            })
            .await
            .unwrap_err();
        assert!(
            err.downcast_ref::<TeardownInProgress>().is_some(),
            "{err:#}"
        );
        assert!(!token.exists(), "a refused start removes what it wrote");
        drop(teardown);
    }

    #[tokio::test]
    async fn a_stopped_jobs_start_during_a_teardown_removes_what_it_wrote() {
        let dir = tempfile::TempDir::new().unwrap();
        let agent = job_agent(dir.path());
        let token = dir.path().join("token");
        std::fs::write(&token, "join-token").unwrap();
        agent.admit_start(7).await.unwrap();
        agent.jobs().record_stopped(7).unwrap();
        let _teardown = agent.teardown.lock().await;

        let err = agent
            .commit_start(7, std::slice::from_ref(&token), || async { Ok(()) })
            .await
            .unwrap_err();
        assert!(was_refused(&err), "{err:#}");
        assert!(!token.exists());
    }
}
