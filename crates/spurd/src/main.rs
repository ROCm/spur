// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use clap::parser::ValueSource;
use clap::{CommandFactory, FromArgMatches, Parser};
use tokio::sync::Mutex;
use tracing::{info, warn};

use spur_core::config::{ConfigError, SlurmConfig};
use spur_devices::cdi::cache::CdiCache;
use spur_devices::DeviceRegistry;

use spurd::reporter::NodeReporter;
use spurd::{agent_server, auth_middleware, cdi_owner, controller_auth, reporter, stepd};

/// Raise spurd's own `RLIMIT_MEMLOCK` as high as it is allowed to go.
///
/// Kernels before 5.11 charge BPF program memory against this limit instead of the
/// memory cgroup, and the default admits only a handful. On 5.11+ it does not gate.
fn raise_own_memlock_rlimit() {
    let unlimited = libc::rlimit {
        rlim_cur: libc::RLIM_INFINITY,
        rlim_max: libc::RLIM_INFINITY,
    };
    // SAFETY: each call below reads or writes only the local `rlimit` it is
    // handed, which outlives the call.
    if unsafe { libc::setrlimit(libc::RLIMIT_MEMLOCK, &unlimited) } == 0 {
        return;
    }
    // Without CAP_SYS_RESOURCE the hard limit will not move, but the soft one can
    // still be raised to meet it.
    let mut current = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    if unsafe { libc::getrlimit(libc::RLIMIT_MEMLOCK, &mut current) } == 0 {
        let to_hard = libc::rlimit {
            rlim_cur: current.rlim_max,
            rlim_max: current.rlim_max,
        };
        if unsafe { libc::setrlimit(libc::RLIMIT_MEMLOCK, &to_hard) } == 0 {
            return;
        }
    }
    // Visible at the default log level: this changes what jobs can do, and the
    // operator docs promise the agent says so when it cannot raise the limit.
    warn!(
        error = %std::io::Error::last_os_error(),
        "could not raise RLIMIT_MEMLOCK; BPF program loads may fail on kernels before 5.11"
    );
}

fn log_memlock_status(memlock: spur_core::config::MemlockLimit) {
    use spur_core::config::MemlockLimit;
    let configured_desc = match memlock {
        MemlockLimit::Unlimited => "unlimited",
        MemlockLimit::Inherit => "inherit",
        MemlockLimit::Bytes(_) => "bytes",
    };
    let mut current = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    unsafe { libc::getrlimit(libc::RLIMIT_MEMLOCK, &mut current) };
    let effective = if current.rlim_max == libc::RLIM_INFINITY {
        "unlimited".to_string()
    } else {
        format!("{} bytes", current.rlim_max)
    };
    info!(configured = configured_desc, effective_hard = %effective, "memlock rlimit");
    let is_root = unsafe { libc::geteuid() } == 0;
    if memlock == MemlockLimit::Unlimited && current.rlim_max != libc::RLIM_INFINITY && !is_root {
        warn!(
            effective_hard = %effective,
            "configured memlock=unlimited but process hard limit is finite; \
             jobs will get at most the hard limit unless spurd runs as root"
        );
    }
}

/// Record the enforcement posture at startup: `[cgroup]` decides whether a job is
/// bounded at all, and the agent log is the only place that shows what it booted with.
fn log_cgroup_status(cgroup: &spur_core::config::CgroupConfig) {
    if !cgroup.enabled {
        warn!("[cgroup] enforcement disabled; jobs run with no cpu, memory or device bound");
        return;
    }
    info!(
        required = cgroup.required,
        constrain_cores = cgroup.constrain_cores,
        cpu_quota = cgroup.cpu_quota,
        constrain_ram_space = cgroup.constrain_ram_space,
        allowed_ram_percent = cgroup.allowed_ram_percent,
        constrain_swap = cgroup.constrain_swap,
        allowed_swap_percent = cgroup.allowed_swap_percent,
        min_ram_mb = cgroup.min_ram_mb,
        oom_kill_job = cgroup.oom_kill_job,
        constrain_devices = cgroup.constrain_devices,
        extra_device_paths = ?cgroup.extra_device_paths,
        "cgroup enforcement"
    );
    // An unprivileged agent cannot create the cgroup root, so `required` turns every
    // launch into a refusal. Say so now rather than once per rejected job.
    if cgroup.required && unsafe { libc::geteuid() } != 0 {
        warn!("[cgroup] required = true but spurd is not root; every job launch will be refused");
    }
    if cgroup.constrain_swap && cgroup.allowed_swap_percent == 0 {
        info!(
            "[cgroup] swap denied outright (allowed_swap_percent = 0); a job that outgrows \
             its allocation is OOM-killed rather than paging out"
        );
    }
}

/// Directories a root spurd reads and then acts on: the job spool root (scripts,
/// wrappers) and the supervisor state dir (its `runtime/<session>/launch.json`
/// names the uid and script root runs). Whoever can write one can act as root here.
fn log_root_trusted_dirs(stepd_state_dir: &std::path::Path) {
    if !nix::unistd::geteuid().is_root() {
        return;
    }
    let spool_root = spurd::executor::job_spool_root();
    warn_if_untrusted(spool_root, "the job spool root");
    // runtime/ here holds the launch specs root runs; renaming it aside needs
    // only write access to this parent, so root owning runtime/ itself is not
    // enough — this parent needs the same ownership as the spool root.
    if stepd_state_dir != spool_root {
        warn_if_untrusted(stepd_state_dir, "the supervisor state directory");
    }
}

fn warn_if_untrusted(path: &std::path::Path, what: &str) {
    use std::os::unix::fs::MetadataExt;

    let Ok(metadata) = std::fs::metadata(path) else {
        return;
    };
    if spurd::executor::is_root_trusted_dir(metadata.uid(), metadata.mode()) {
        return;
    }
    warn!(
        path = %path.display(),
        owner_uid = metadata.uid(),
        mode = format!("{:o}", metadata.mode() & 0o7777),
        "{what} is not root-owned or is writable by others, so that account can act as root \
         on this node; make it root-owned 0755 and give spurctld its own --state-dir"
    );
}

/// Whether a best-effort config load failed only because no file exists at the default
/// path, which is the expected shape for an agent configured entirely by flags.
///
/// Anything else — an explicitly requested path, or a file that is present but malformed,
/// invalid, or unreadable — means settings the operator intended are being ignored, and
/// has to stay visible.
fn absent_optional_config(explicit_path: bool, err: &ConfigError) -> bool {
    !explicit_path && matches!(err, ConfigError::Io(e) if e.kind() == std::io::ErrorKind::NotFound)
}

/// Parse a "key=value" string into a validated label.
fn parse_label(s: &str) -> Result<String, String> {
    if s.contains('=') && s.split('=').next().is_some_and(|k| !k.is_empty()) {
        Ok(s.to_string())
    } else {
        Err(format!("invalid label format '{s}', expected key=value"))
    }
}

#[derive(Parser)]
#[command(name = "spurd", about = "Spur node agent daemon")]
struct Args {
    /// Configuration file path
    #[arg(short = 'f', long, default_value = "/etc/spur/spur.conf")]
    config: std::path::PathBuf,

    /// Controller address
    #[arg(
        long,
        env = "SPUR_CONTROLLER_ADDR",
        default_value = "http://localhost:6817"
    )]
    controller: String,

    /// Agent gRPC listen address
    #[arg(long, default_value = "[::]:6818")]
    listen: String,

    /// Node name (defaults to hostname)
    #[arg(short = 'N', long)]
    hostname: Option<String>,

    /// Advertised comm address (IP or routable hostname) for inter-node reachability.
    /// If not set, auto-detected from WireGuard interface or hostname resolution.
    #[arg(long, env = "SPUR_NODE_ADDRESS")]
    address: Option<String>,

    /// Node labels for partition routing (key=value pairs).
    /// Can be specified multiple times: --label pool=gpu --label rack=a
    #[arg(long = "label", value_parser = parse_label, env = "SPUR_NODE_LABELS")]
    labels: Vec<String>,

    /// Admission join token for token-based node registration.
    #[arg(long = "token", env = "SPUR_JOIN_TOKEN")]
    token: Option<String>,

    /// Foreground mode
    #[arg(short = 'D', long)]
    foreground: bool,

    /// Log level
    #[arg(long, default_value = "info")]
    log_level: String,

    /// Directory for this agent's own persisted runtime state (stepd sessions).
    /// Defaults to the controller's configured state_dir, then /var/spool/spur.
    #[arg(long, env = "SPUR_STEPD_STATE_DIR")]
    state_dir: Option<String>,
}

/// Identity of a session whose descriptor failed to parse. The directory is
/// named `<job>.<attempt>.<step>`, so it still names the session.
fn parse_session_dir_name(path: &std::path::Path) -> Option<(u32, u32, spur_core::step::StepId)> {
    let mut parts = path.file_name()?.to_str()?.split('.');
    let job_id = parts.next()?.parse().ok()?;
    let run_attempt = parts.next()?.parse().ok()?;
    let step_id = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((job_id, run_attempt, step_id))
}

fn session_identity(completion: stepd::PendingStepdCompletion) -> agent_server::SessionIdentity {
    (
        completion.job_id,
        completion.run_attempt,
        completion.step_id,
    )
}

/// Sessions a stale-recovery report still has to speak for: everything stale or
/// corrupted whose own completion is neither already reported nor queued.
fn sessions_needing_recovery_report(
    stepds: &stepd::StepdStore,
    stale: &[stepd::StepdDescriptor],
    corrupted: Vec<agent_server::SessionIdentity>,
    reported_or_queued: &std::collections::HashSet<agent_server::SessionIdentity>,
) -> Vec<agent_server::SessionIdentity> {
    stale
        .iter()
        // A session kept only so a re-attach can still read its exit has already
        // been reported; reporting it again would fence a step that finished.
        .filter(|descriptor| {
            !stepds
                .completion_reported(
                    descriptor.job_id,
                    descriptor.run_attempt,
                    descriptor.step_id,
                )
                .unwrap_or(false)
        })
        .map(|descriptor| {
            (
                descriptor.job_id,
                descriptor.run_attempt,
                descriptor.step_id,
            )
        })
        .chain(corrupted)
        // Keyed per session, not per job: a sibling step's pending completion
        // says nothing about whether this one still needs fencing.
        .filter(|id| !reported_or_queued.contains(id))
        .collect()
}

/// True when retrying a runtime-recovery report can never help: the
/// controller has no jwt_key configured, or this node's own identity/token
/// is invalid — none of which a retry loop can fix on its own.
fn is_permanent_recovery_error(error: &anyhow::Error) -> bool {
    error
        .chain()
        .filter_map(|cause| cause.downcast_ref::<tonic::Status>())
        .any(|status| {
            matches!(
                status.code(),
                tonic::Code::FailedPrecondition
                    | tonic::Code::Unauthenticated
                    | tonic::Code::PermissionDenied
            )
        })
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    if std::env::args_os()
        .skip(1)
        .any(|a| a == "-V" || a == "--version")
    {
        println!("{}", spur_core::version::version_string());
        return Ok(());
    }

    let matches = Args::command().get_matches();
    // Any source but the built-in default means the operator named this path themselves.
    let explicit_config = matches.value_source("config") != Some(ValueSource::DefaultValue);
    let args = Args::from_arg_matches(&matches)?;

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| args.log_level.parse().unwrap()),
        )
        .init();

    // Raised before anything reads or inherits it, so a `memlock = "inherit"` job
    // does not depend on whether a BPF load ran first. Needs the subscriber to log.
    raise_own_memlock_rlimit();

    let hostname = args.hostname.unwrap_or_else(|| {
        hostname::get()
            .map(|h| h.to_string_lossy().to_string())
            .unwrap_or_else(|_| "unknown".into())
    });

    // Parse listen port from the listen address for registration
    let listen_port: u16 = args
        .listen
        .rsplit(':')
        .next()
        .and_then(|p| p.parse().ok())
        .unwrap_or(6818);

    info!(
        version = %spur_core::version::version_string(),
        hostname = %hostname,
        controller = %args.controller,
        listen = %args.listen,
        "spurd starting"
    );

    // Load config from spur.conf (best-effort: missing file is fine)
    let config = match SlurmConfig::load_from_file(&args.config) {
        Ok(config) => {
            info!(path = %args.config.display(), "loaded spur.conf");
            Some(config)
        }
        Err(e) if absent_optional_config(explicit_config, &e) => {
            info!(path = %args.config.display(), "no spur.conf found, using default config");
            None
        }
        Err(e) => {
            warn!(
                path = %args.config.display(),
                error = %e,
                "failed to load spur.conf, using default config"
            );
            None
        }
    };
    // Absent a loaded config, these fall back to `SpurdConfig::default()` — the same
    // values a present-but-empty `[spurd]` section would resolve to via `#[serde(default)]`.
    let spurd_config = config.as_ref().map(|c| c.spurd.clone()).unwrap_or_default();
    match config.as_ref() {
        Some(c) => controller_auth::install(
            &c.auth.plugin,
            &c.cluster_name,
            spurd_config.native_mint_timeout(),
        ),
        None => {
            let plugin = std::env::var("SPUR_AUTH_PLUGIN").unwrap_or_default();
            let cluster = std::env::var("SPUR_CLUSTER_NAME").unwrap_or_default();
            controller_auth::install(&plugin, &cluster, spurd_config.native_mint_timeout());
        }
    }

    let hooks_config = config.as_ref().map(|c| c.hooks.clone()).unwrap_or_default();

    let stepd_state_dir = args.state_dir.clone().unwrap_or_else(|| {
        config
            .as_ref()
            .map(|c| c.controller.state_dir.clone())
            .unwrap_or_else(|| "/var/spool/spur".into())
    });
    let stepds = stepd::StepdStore::new(&stepd_state_dir);
    let discovered_sessions = stepds.discover_live()?;
    // A corrupted descriptor still names its (job_id, run_attempt) in the
    // directory it lives in — fence it the same way as a stale session
    // instead of silently forgetting the job forever.
    let mut unparseable_rejected = Vec::new();
    let mut corrupted_stepds = Vec::new();
    for (path, reason) in discovered_sessions.rejected {
        match parse_session_dir_name(&path) {
            Some(identity) => corrupted_stepds.push(identity),
            None => unparseable_rejected.push((path, reason)),
        }
    }
    for (path, reason) in unparseable_rejected {
        warn!(path = %path.display(), %reason, "ignoring unusable stepd descriptor");
    }
    let mut recovered_stepds = discovered_sessions.live;
    let stale_stepds = discovered_sessions.stale;
    // A dead supervisor can leave live descendants; recover their allocation
    // until cleanup or a controller-confirmed quarantine permits release.
    for descriptor in &stale_stepds {
        if !stepds.prepare_cleanup(descriptor)?
            && !stepds.completion_reported(
                descriptor.job_id,
                descriptor.run_attempt,
                descriptor.step_id,
            )?
        {
            recovered_stepds.push(descriptor.clone());
        }
    }
    // Recording the exit lets replay resume after cleanup or confirmed quarantine.
    for descriptor in &stale_stepds {
        match stepds.settle_interrupted_teardown(descriptor) {
            Ok(true) => warn!(
                job_id = descriptor.job_id,
                run_attempt = descriptor.run_attempt,
                "supervisor lost mid-teardown while the agent was down; its completion will drain the node"
            ),
            Ok(false) => {}
            Err(error) => warn!(
                job_id = descriptor.job_id,
                run_attempt = descriptor.run_attempt,
                %error,
                "failed to settle a teardown the lost supervisor left unfinished"
            ),
        }
        match stepds.record_lost_supervisor_exit(descriptor) {
            Ok(true) => warn!(
                job_id = descriptor.job_id,
                run_attempt = descriptor.run_attempt,
                "supervisor lost while the agent was down; reporting its job as killed"
            ),
            Ok(false) => {}
            Err(error) => warn!(
                job_id = descriptor.job_id,
                run_attempt = descriptor.run_attempt,
                %error,
                "failed to record a lost supervisor's exit; the job stays Running until fenced"
            ),
        }
    }
    // A corrupted descriptor has no cgroup_path to read, but the path is
    // reconstructable from identity alone — reap it the same way.
    for &(job_id, run_attempt, step_id) in &corrupted_stepds {
        stepds.prepare_orphan_cleanup(
            job_id,
            run_attempt,
            step_id,
            config
                .as_ref()
                .map(|c| c.cgroup.cleanup_timeout_secs)
                .unwrap_or_else(spur_core::config::default_cgroup_cleanup_timeout),
        )?;
    }
    if !recovered_stepds.is_empty() {
        warn!(
            sessions = recovered_stepds.len(),
            root = %stepds.root().display(),
            "reporting PID-fenced stepds before asynchronous reconnect"
        );
    }

    // WireGuard interface for mesh address/key/peers. Resolution: SPUR_WG_INTERFACE env >
    // [network] wg_interface in spur.conf > "spur0", so a non-default conf name is honored.
    let wg_iface = std::env::var("SPUR_WG_INTERFACE").ok().unwrap_or_else(|| {
        config
            .as_ref()
            .map(|c| c.network.wg_interface.clone())
            .unwrap_or_else(|| "spur0".into())
    });
    // Directory holding `<wg_iface>.conf`, matching `spur net init/join/add-peer`'s own default.
    let wg_config_dir: std::path::PathBuf = std::env::var("SPUR_WG_CONFIG_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| std::path::PathBuf::from("/etc/wireguard"));

    // Background update check (non-blocking)
    spur_update::spawn_startup_check(
        "ROCm/spur",
        env!("CARGO_PKG_VERSION"),
        true,
        false, // auto_update
        "stable",
        "/var/cache/spur",
        spur_update::SPUR_BINARIES,
    );

    // Detect node address (explicit --address > WireGuard > hostname)
    let explicit_addr = args.address.clone();
    let node_address = if let Some(ref addr) = explicit_addr {
        let addr_input = addr.clone();
        match tokio::task::spawn_blocking(move || spur_net::normalize_comm_address(&addr_input))
            .await
            .map_err(|e| anyhow::anyhow!("comm address normalization task failed: {e}"))?
        {
            Ok(normalized) => {
                if spur_net::normalized_comm_addr_is_unusable(&normalized) {
                    warn!(
                        comm_addr = %normalized,
                        input = %addr,
                        "explicit comm address is not routable; inter-node jobs may fail"
                    );
                } else if normalized != *addr {
                    info!(
                        input = %addr,
                        comm_addr = %normalized,
                        "normalized explicit comm address"
                    );
                } else {
                    info!(comm_addr = %normalized, "using explicit comm address");
                }
                spur_net::address::NodeAddress {
                    ip: normalized,
                    hostname: hostname.clone(),
                    port: listen_port,
                    source: spur_net::address::AddressSource::Static,
                }
            }
            Err(e) => {
                warn!(
                    input = %addr,
                    error = %e,
                    "failed to normalize comm address; using raw value"
                );
                spur_net::address::NodeAddress {
                    ip: addr.clone(),
                    hostname: hostname.clone(),
                    port: listen_port,
                    source: spur_net::address::AddressSource::Static,
                }
            }
        }
    } else {
        let detect_hostname = hostname.clone();
        let detect_iface = wg_iface.clone();
        tokio::task::spawn_blocking(move || {
            spur_net::detect_node_address(&detect_hostname, listen_port, &detect_iface)
        })
        .await
        .map_err(|e| anyhow::anyhow!("node address detection task failed: {e}"))?
    };
    info!(
        ip = %node_address.ip,
        port = node_address.port,
        source = ?node_address.source,
        "node address detected"
    );

    // Rewrite a stale Spur-owned CDI spec (e.g. after a GPU partition/id change) before the
    // registry loads it, so startup doesn't advertise devices that no longer exist.
    cdi_owner::resync(
        std::path::Path::new("/etc/cdi"),
        devices_auto_detect(config.as_ref()),
    );

    // Initialize device registry (CDI cache, GRES config, and discovery).
    let registry = init_device_registry(config.as_ref(), &BTreeSet::new());
    let registry = Arc::new(Mutex::new(registry));

    // Discover local resources (CPU/memory from sysfs, GPUs from device registry)
    let mut resources = {
        let reg = registry.lock().await;
        reporter::discover_resources(&reg)
    };
    let block_file = config
        .as_ref()
        .and_then(|c| c.topology.as_ref())
        .and_then(|t| t.external.as_ref())
        .and_then(|e| e.block_file.clone());
    reporter::refresh_block_file(&mut resources, block_file.as_deref());
    // Exactly the sessions replay puts back on the ledger: pinning a GPU no
    // job holds would advertise it as free.
    let current_gpus: Vec<_> = resources.gpus().cloned().collect();
    let held_gpu_ids = agent_server::startup_held_gpu_ids(&recovered_stepds, &current_gpus);
    let held_devices = agent_server::startup_held_devices(&recovered_stepds);
    let startup = reporter::startup_inventory_with(
        &resources,
        reporter::load_baseline(stepds.root()).as_ref(),
        &held_gpu_ids,
        &held_devices,
        &reporter::load_fences(stepds.root()),
    );
    resources = startup.reported;
    // A pinned id's device is gone or reused by the new layout; a step must
    // fail to resolve it rather than inject other silicon.
    {
        let mut reg = registry.lock().await;
        let discovered = std::mem::take(&mut *reg);
        let pinned = spur_devices::DeviceSelection::new()
            .with("gpu", startup.fences.pinned_ids().into_iter().collect());
        *reg = discovered.with_pinned(
            &DeviceRegistry::new(),
            &reporter::reported_devices(&resources),
            &pinned,
        );
        warn_shadowed_pools(&DeviceRegistry::new(), &reg);
        warn_skipped_discovery(&DeviceRegistry::new(), &reg);
        log_registry_notes(&DeviceRegistry::new(), &reg);
    }
    info!(
        cpus = resources.cpus,
        memory_mb = resources.memory_mb,
        gpus = resources.total_gpus(),
        "resources discovered"
    );

    // Parse node labels from CLI/env
    let labels: HashMap<String, String> = args
        .labels
        .iter()
        .filter_map(|s| {
            let (k, v) = s.split_once('=')?;
            Some((k.to_string(), v.to_string()))
        })
        .collect();

    // The reporter re-reads the mesh key from `wg_iface` (resolved above) each heartbeat, so a
    // key that appears/changes after startup reaches the controller.

    // Shared between the reporter (reads held ids for heartbeats) and the agent
    // service (owns/mutates it) so the controller can reconcile stale allocations.
    let running_jobs = agent_server::new_running_jobs();
    agent_server::recover_stepds(&running_jobs, recovered_stepds.clone()).await;

    // Create the node reporter
    let reporter_timeouts = reporter::ReporterTimeouts {
        channel: spur_client::ChannelTimeouts {
            connect: spurd_config.controller_connect_timeout(),
            keep_alive_interval: spurd_config.controller_keepalive_interval(),
            keep_alive_timeout: spurd_config.controller_keepalive_timeout(),
        },
        controller_rpc_timeout: spurd_config.controller_rpc_timeout(),
        failover_cooldown: spurd_config.controller_failover_cooldown(),
    };
    let cgroup_config = config
        .as_ref()
        .map(|c| c.cgroup.clone())
        .unwrap_or_default();
    let reporter = Arc::new(
        NodeReporter::new(
            hostname.clone(),
            args.controller.clone(),
            resources,
            node_address,
            labels,
            args.token.unwrap_or_default(),
            wg_iface,
            wg_config_dir,
            running_jobs.clone(),
            reporter_timeouts,
        )
        .with_spec_enforcement(
            std::path::PathBuf::from(spurd::executor::CGROUP_ROOT),
            std::path::Path::new(&stepd_state_dir).join("spec-root-applied"),
            cgroup_config.enabled,
        )
        .with_baseline_dir(stepds.root().to_path_buf())
        .with_fences(startup.fences),
    );

    // Register with controller
    reporter.register().await?;

    // Start the heartbeat loop right after registration, before the
    // completion-replay step below: replaying unacknowledged completions
    // retries against the controller (bounded, but can add several seconds
    // per pending completion) and must never delay heartbeats from resuming
    // after a restart — a slow replay must not look like a dead node.
    let hb_reporter = reporter.clone();
    tokio::spawn(async move {
        hb_reporter.heartbeat_loop().await;
    });

    let unacknowledged_stepd_completions: std::collections::HashSet<_> = stepds
        .discover_unacknowledged_completions()?
        .into_iter()
        .map(session_identity)
        .collect();
    let reconciled_stepd_completions: std::collections::HashSet<_> =
        agent_server::replay_unacknowledged_stepd_completions(
            &stepds,
            &args.controller,
            &hostname,
            &reporter.node_token(),
        )
        .await?
        .into_iter()
        .collect();
    // Housekeeping, and the periodic sweeper retries it; failing to read the
    // runtime root is not a reason to refuse to start.
    match stepds.prune_finalized() {
        Ok(pruned) if pruned > 0 => info!(sessions = pruned, "pruned finalized stepd state"),
        Ok(_) => {}
        Err(error) => warn!(%error, "failed to prune finalized stepd state"),
    }

    // Start agent gRPC server (receives job launches + cluster-component RPCs from spurctld).
    // Pass the [cluster] config so the K0sAgent uses the operator's k0s version + install path.
    let limits = match config.as_ref() {
        Some(c) => spur_core::config::JobLimits {
            memlock: c.rlimits.memlock_limit()?,
        },
        None => spur_core::config::JobLimits::default(),
    };
    log_memlock_status(limits.memlock);
    log_cgroup_status(&cgroup_config);
    log_root_trusted_dirs(std::path::Path::new(&stepd_state_dir));
    let cluster_config = config
        .as_ref()
        .map(|c| c.cluster.clone())
        .unwrap_or_default();
    let mpi_config = config.as_ref().map(|c| c.mpi.clone()).unwrap_or_default();
    // Default-deny root execution: the job uid arrives on the wire and no RPC authenticates its
    // caller, so a uid-0 request must be refused unless the operator opted in.
    let allow_root_jobs = config
        .as_ref()
        .map(|c| c.auth.allow_root_jobs)
        .unwrap_or(false);
    if allow_root_jobs {
        // The option only has an effect when spurd itself is root — a non-root spurd cannot grant
        // root regardless — so do not claim the node will run jobs as root when it cannot.
        if nix::unistd::geteuid().is_root() {
            warn!(
                "[auth] allow_root_jobs is true: this node will execute jobs as root when asked. \
                 Only safe if every submitter is already trusted with root on this node."
            );
        } else {
            info!(
                "[auth] allow_root_jobs is true but spurd is not running as root, so it has no \
                 effect: jobs already run with spurd's (unprivileged) credentials."
            );
        }
    }
    let mut agent_service = agent_server::AgentService::with_cluster_config(
        reporter.clone(),
        hooks_config,
        registry.clone(),
        &cluster_config,
        limits,
        cgroup_config,
        mpi_config,
        running_jobs.clone(),
        allow_root_jobs,
    )
    .with_runtime_state_dir(stepd_state_dir.clone())
    .with_dispatch_timeout_secs(
        config
            .as_ref()
            .map(|c| c.controller.dispatch_timeout_secs)
            .unwrap_or_else(|| {
                spur_core::config::ControllerConfig::default().dispatch_timeout_secs
            }),
    );
    if let Some(config) = config.as_ref() {
        agent_service.apply_auth_policy(&config.auth);
        agent_service.set_block_file(block_file.clone());
    }
    // Before the stepd recovery below, whose teardown releases GPU placeholders.
    let gpu_sharing = cluster_config.enabled.then(|| {
        // Stays inactive, with no Kubernetes client, until the controller marks the node shared.
        let gpu_sharing =
            spurd::gpu_sharing::GpuSharing::new(&hostname, agent_service.k0s(), &reporter);
        reporter.set_gpu_sharing(gpu_sharing.clone());
        tokio::spawn(gpu_sharing.clone().converge_loop());
        tokio::spawn(
            gpu_sharing
                .clone()
                .placeholder_loop(agent_service.allocation_handle()),
        );
        gpu_sharing
    });
    // Give the reporter the live allocation so heartbeats carry each held job's
    // translated GPU stable_ids. Wired before the replay below records adopted
    // jobs; the OnceLock only shares the handle, so the ordering is immaterial.
    reporter.set_allocation(agent_service.allocation_handle());
    agent_service
        .allocation_handle()
        .lock()
        .await
        .set_fenced(reporter.fences().pinned_ids());
    agent_service.adopt_stepds(&recovered_stepds).await;
    agent_service
        .replay_adopted_allocations(&recovered_stepds, &startup.renamed)
        .await;
    agent_service.recover_launch_holds().await;
    if let Some(gpu_sharing) = &gpu_sharing {
        gpu_sharing.adopt_recovered(&*agent_service.allocation_handle().lock().await);
    }
    // Replay has refilled the ledger, so blocked reserved CPUs can be counted;
    // report them now rather than a period late.
    reporter.request_heartbeat();
    // After the replay above, so an exit it has already reported is still on
    // disk to be read here, and before the server accepts its first re-attach.
    agent_service.settle_stale_stepds(&stale_stepds).await;
    // Shared with spurctld's state_dir unless --state-dir is set, so spurd owns
    // only the runtime/ subdir here; the parent must still be root-owned (see
    // log_root_trusted_dirs), or whoever owns it can swap in their own runtime/.
    stepd::create_private_dir_all(stepds.root())?;
    // Saved only now: the registration above is the first controller ack, and
    // the runtime dir may not have existed before this point.
    if reporter::save_fences(stepds.root(), &reporter.fences()) {
        reporter::save_baseline(stepds.root(), &reporter.snapshot_resources());
    }
    let agent_notify_socket = stepds.agent_socket();
    if agent_notify_socket.exists() {
        std::fs::remove_file(&agent_notify_socket)?;
    }
    let agent_notify_listener = tokio::net::UnixListener::bind(&agent_notify_socket)?;
    tokio::spawn(agent_server::serve_completion_notifications(
        agent_notify_listener,
        agent_service.completion_listener_context(),
    ));
    agent_server::retry_unacknowledged_stepd_completions(
        stepds.clone(),
        args.controller.clone(),
        hostname.clone(),
        reporter.clone(),
        agent_service.completion_listener_context(),
    );
    agent_service.monitor_recovered_stepds(&recovered_stepds);
    agent_service.monitor_stepd_liveness();
    let stepd_recovery_cleanup = agent_service.stepd_recovery_cleanup();
    let stepds_handle = agent_service.stepds_handle();

    // the RPC-driven k0s component owner is idle until the controller sends
    // StartClusterComponent; k0s then runs under its OWN systemd unit — never as a spurd job/child —
    // so it survives spurd restart and stays out of the executor/monitor/time-limit job path. The
    // background loop heals the unit; the SlurmAgent start/stop/status RPCs drive it.
    // Re-adopt an already-running k0s unit (spurd restart leaves it running) so status/heal are
    // correct immediately, then spawn the heal loop.
    let k0s = agent_service.k0s();
    // Only report k0s node status when this node actually supervises a k0s unit, so non-k0s
    // deployments don't emit spur_k8s_node_* series.
    if cluster_config.enabled {
        reporter.set_k0s_status(k0s.node_state());
    }
    k0s.adopt_running_unit().await;
    tokio::spawn(k0s.supervise());

    agent_service.start_monitor(args.controller.clone());

    let addr = args.listen.parse()?;
    info!(%addr, "agent gRPC server listening");

    // Authenticate callers of the agent surface: without this, reaching this port is enough to ask
    // the node to run work, which steps around the controller's authentication entirely.
    let auth_mode = config.as_ref().map(|c| c.auth.mode).unwrap_or_default();
    let jwt_key = config
        .as_ref()
        .map(|c| c.auth.resolved_jwt_key())
        .transpose()?
        .flatten()
        .unwrap_or_default();
    let bearer = match config.as_ref() {
        Some(c) => spur_core::auth::BearerAuth::from_config(
            c,
            jwt_key.as_bytes(),
            spur_core::auth::VerifierKind::Agent,
        )?,
        None => spur_core::auth::BearerAuth::jwt(auth_mode, jwt_key.as_bytes()),
    };
    agent_service.apply_auth_handshake(&bearer);
    match auth_mode {
        spur_core::config::AuthMode::Required if bearer.native.is_none() && jwt_key.is_empty() => {
            anyhow::bail!(
                "[auth] mode = \"required\" but no jwt_key or auth.jwks is configured on this \
                 node: the agent could never verify a credential and would refuse every launch"
            )
        }
        spur_core::config::AuthMode::Required => {
            info!("agent requires a cluster credential on every RPC")
        }
        spur_core::config::AuthMode::Permissive => warn!(
            "agent accepts uncredentialed RPCs (auth.mode = permissive): any peer that can reach \
             this port can ask this node to run work. Set mode = \"required\" once controllers are \
             upgraded."
        ),
        spur_core::config::AuthMode::Disabled => warn!(
            "agent does NOT authenticate callers (auth.mode = disabled): treat this port as an \
             administrative boundary."
        ),
    }

    // Periodic inventory re-discovery: converge the controller on out-of-band
    // device changes (e.g. an MI300X SPX/CPX partition switch on a drained node)
    // without a spurd restart. Detection is debounced (seen-twice) so a
    // mid-transition partial read never triggers a spurious converge.
    spawn_inventory_refresh(
        registry.clone(),
        reporter.clone(),
        agent_service.allocation_handle(),
        running_jobs,
        config.clone(),
        std::path::PathBuf::from(&stepd_state_dir),
    );

    // `agent_service` is moved into the gRPC server below, so anything the
    // refresh task needs was cloned out of it above.
    let server_future = tonic::transport::Server::builder()
        .layer(auth_middleware::AgentAuthLayer::from_bearer(bearer))
        .add_service(spur_proto::agent_server(agent_service))
        .serve(addr);
    let server_task = tokio::spawn(server_future);

    if !recovered_stepds.is_empty() {
        for descriptor in recovered_stepds {
            let recovery_reporter = reporter.clone();
            let recovery_cleanup = stepd_recovery_cleanup.clone();
            tokio::spawn(async move {
                loop {
                    match recovery_reporter
                        .report_stepd_recovery(
                            descriptor.job_id,
                            descriptor.run_attempt,
                            descriptor.step_id,
                            false,
                        )
                        .await
                    {
                        Ok(response) => {
                            if response.fenced {
                                warn!(
                                    job_id = descriptor.job_id,
                                    run_attempt = descriptor.run_attempt,
                                    message = %response.message,
                                    "controller fenced recovered stepd"
                                );
                                recovery_cleanup.reject(&descriptor).await;
                            } else if response.retained {
                                info!(
                                    job_id = descriptor.job_id,
                                    run_attempt = descriptor.run_attempt,
                                    "controller retained recovered stepd"
                                );
                            } else {
                                info!(
                                    job_id = descriptor.job_id,
                                    run_attempt = descriptor.run_attempt,
                                    message = %response.message,
                                    "controller ignored stale recovered stepd"
                                );
                                recovery_cleanup.reject(&descriptor).await;
                            }
                            if response.retained && !response.message.is_empty() {
                                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                                continue;
                            }
                            break;
                        }
                        Err(error) if is_permanent_recovery_error(&error) => {
                            warn!(
                                job_id = descriptor.job_id,
                                run_attempt = descriptor.run_attempt,
                                ?error,
                                "runtime recovery report permanently rejected by the controller; \
                                 giving up on this session"
                            );
                            break;
                        }
                        Err(error) => {
                            warn!(
                                job_id = descriptor.job_id,
                                run_attempt = descriptor.run_attempt,
                                %error,
                                "runtime recovery report failed; retrying"
                            );
                            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                        }
                    }
                }
            });
        }
    }

    let mut reported_or_queued = unacknowledged_stepd_completions;
    reported_or_queued.extend(reconciled_stepd_completions);
    let unreportable_sessions = sessions_needing_recovery_report(
        &stepds,
        &stale_stepds,
        corrupted_stepds,
        &reported_or_queued,
    );
    for (job_id, run_attempt, step_id) in unreportable_sessions {
        let recovery_reporter = reporter.clone();
        let cleanup_store = stepds.clone();
        tokio::spawn(async move {
            loop {
                if cleanup_store
                    .ensure_job_cleanup_ready(job_id, run_attempt)
                    .is_err()
                {
                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                    continue;
                }
                match recovery_reporter
                    .report_stepd_recovery(job_id, run_attempt, step_id, true)
                    .await
                {
                    Ok(response) => {
                        if response.fenced {
                            warn!(
                                job_id,
                                run_attempt,
                                message = %response.message,
                                "controller fenced stale stepd"
                            );
                        }
                        break;
                    }
                    Err(error) if is_permanent_recovery_error(&error) => {
                        warn!(
                            job_id,
                            run_attempt,
                            ?error,
                            "stale runtime recovery report permanently rejected by the controller; \
                             giving up on this session"
                        );
                        break;
                    }
                    Err(error) => {
                        warn!(
                            job_id,
                            run_attempt,
                            %error,
                            "stale runtime recovery report failed; retrying"
                        );
                        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                    }
                }
            }
        });
    }

    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;

    tokio::select! {
        result = server_task => { result??; }
        _ = sigterm.recv() => {
            if !stepds_handle.lock().await.is_empty() {
                info!("received SIGTERM with held stepds; preserving controller registration");
                return Ok(());
            }
            info!("received SIGTERM, deregistering from controller");
            let dereg_reporter = reporter.clone();
            match tokio::time::timeout(
                std::time::Duration::from_secs(5),
                dereg_reporter.deregister("agent shutdown"),
            )
            .await
            {
                Ok(Ok(())) => {}
                Ok(Err(e)) => warn!(error = %e, "deregistration failed"),
                Err(_) => warn!("deregistration timed out"),
            }
        }
    }

    Ok(())
}

/// Whether `devices.auto_detect` applies for this config, falling back to the default
/// (`DevicesConfig::default()`) when no `[devices]` section was loaded.
fn devices_auto_detect(config: Option<&SlurmConfig>) -> bool {
    let default_devices = spur_core::config::DevicesConfig::default();
    config
        .map(|c| &c.devices)
        .unwrap_or(&default_devices)
        .auto_detect
}

fn init_device_registry(
    config: Option<&SlurmConfig>,
    by_id_history: &BTreeSet<String>,
) -> DeviceRegistry {
    let default_devices = spur_core::config::DevicesConfig::default();
    let devices_config = config.map(|c| &c.devices).unwrap_or(&default_devices);

    let cdi_cache = CdiCache::load(&devices_config.cdi_spec_dirs, devices_config.auto_detect);

    let gres_entries: Vec<spur_devices::GresEntry> = devices_config
        .gres
        .iter()
        .map(|g| spur_devices::GresEntry {
            name: g.name.clone(),
            r#type: g.r#type.clone(),
            file: g.file.clone(),
            multiple_files: g.multiple_files.clone(),
            count: g.count,
            cores: g.cores.clone(),
            links: g.links.clone(),
            flags: g.flags.clone(),
        })
        .collect();
    let gres_cache = spur_devices::GresCache::from_entries(&gres_entries);

    let mut registry = DeviceRegistry::new();
    registry.populate_with_history(&cdi_cache, &gres_cache, by_id_history);

    info!(
        injectable_devices = registry.injectable_count(),
        countable = registry.countable_count(),
        "device registry initialized"
    );

    registry
}

/// Spawn the periodic inventory-refresh loop. Every interval it rebuilds the
/// registry from a fresh discovery, classifies the change against the live
/// allocation's held ids, debounces (seen-twice), then converges the controller.
fn spawn_inventory_refresh(
    registry: Arc<Mutex<DeviceRegistry>>,
    reporter: Arc<NodeReporter>,
    allocation: Arc<Mutex<spur_sched::cons_tres::NodeAllocation>>,
    running_jobs: agent_server::RunningJobs,
    config: Option<SlurmConfig>,
    stepd_state_dir: std::path::PathBuf,
) {
    use spur_sched::cons_tres::CapacityChange;

    tokio::spawn(async move {
        let mut last_delta = reporter::InventoryDelta::Unchanged;
        let mut last_fp: reporter::InventoryFingerprint = Default::default();
        let mut fence_ages = reporter::FenceAges::default();
        let mut by_id_history = registry.lock().await.by_id_names();
        let mut interval = tokio::time::interval(reporter::inventory_refresh_interval());
        // `interval` fires immediately on the first tick; skip it so the first
        // real refresh is one full interval in, not at startup.
        interval.tick().await;
        loop {
            interval.tick().await;

            // Rewrite a stale Spur-owned CDI spec before building the candidate, so this
            // tick's discovery already sees any post-partition-change id rename.
            cdi_owner::resync(
                std::path::Path::new("/etc/cdi"),
                devices_auto_detect(config.as_ref()),
            );

            // Build the candidate registry locally WITHOUT swapping the shared
            // one: GPU injection must keep using the old positional mapping until
            // this tick commits. Generation is bumped off the currently-reported set.
            let candidate = init_device_registry(config.as_ref(), &by_id_history);
            let mut fresh = reporter::discover_resources(&candidate);
            fresh.generation = reporter.snapshot_resources().generation + 1;

            let old = reporter.snapshot_resources();
            let block_path = config
                .as_ref()
                .and_then(|c| c.topology.as_ref())
                .and_then(|t| t.external.as_ref())
                .and_then(|e| e.block_file.as_deref());

            // A failed scan cannot safely remove capacity, but old fabric
            // observations must no longer appear current.
            let suspect_dropout = is_suspect_gpu_dropout(&old, &fresh);
            if suspect_dropout {
                warn!(
                    old_gpus = old.total_gpus(),
                    "discovery returned zero GPUs; retaining capacity with unavailable fabric observations"
                );
                fresh = old.clone();
                fresh.generation = old.generation + 1;
                reporter::mark_fabric_unavailable(&mut fresh, block_path.is_some());
            }

            reporter::retain_native_fabric_loss(&old, &mut fresh);
            reporter::refresh_block_file(&mut fresh, block_path);
            let (held_raw, held_devices): (std::collections::HashSet<u64>, _) = {
                let a = allocation.lock().await;
                (
                    a.allocated_gpu_ids().into_iter().collect(),
                    a.held_devices(),
                )
            };
            let committed = reporter.fences();
            let tick = reporter::plan_tick_with(&old, &fresh, &held_raw, &held_devices, &committed);
            let (plan, delta) = (&tick.plan, tick.delta.clone());
            // Every tick, not only on a converge: a holder may exit before the
            // inventory that withholds its released id is applied.
            {
                let mut a = allocation.lock().await;
                let ids: Vec<u64> = a.gpus.iter().map(|g| g.stable_id).collect();
                a.set_fenced(tick.ledger_fenced(&committed, &ids));
            }
            if delta == reporter::InventoryDelta::Unchanged && tick.fences != committed {
                reporter.commit_fences(&tick.fences);
            }
            let pinned = tick.fences.pinned_by_anchor();
            tracing::debug!(fences = ?pinned, "gpu fences");
            let overdue = fence_ages.overdue(
                &tick.fences,
                std::time::Instant::now(),
                reporter::FENCE_WARN_AFTER,
            );
            for anchor in overdue {
                warn!(
                    anchor = format_args!("{anchor:#x}"),
                    pinned = ?pinned.get(&anchor),
                    after = ?reporter::FENCE_WARN_AFTER,
                    "a repartitioned gpu has been withheld past the fence warning \
                     threshold; a job may be leaking its pre-change partition"
                );
            }

            let fresh_fp = tick.effective.schedulable_fingerprint();
            let (action, next_last) =
                reporter::next_refresh_action(&delta, &fresh_fp, &last_delta, &last_fp);
            last_delta = next_last;
            last_fp = fresh_fp;
            match action {
                reporter::RefreshAction::Wait => continue,
                reporter::RefreshAction::ApplyCapacity => {
                    // Applying the same fresh set twice is idempotent, so a retry
                    // after a failed register re-applies safely.
                    let reported = tick.reported();
                    let change = {
                        let mut a = allocation.lock().await;
                        reporter::apply_to_ledger(
                            &mut a,
                            &tick,
                            &reported,
                            &reporter.held_exclusions(),
                        )
                    };
                    match change {
                        CapacityChange::Applied => {
                            agent_server::rename_descriptor_gpu_ids(
                                &stepd_state_dir,
                                &plan.renamed,
                            );
                            agent_server::rename_tracked_gpu_ids(&running_jobs, &plan.renamed)
                                .await;
                            let commit = converge(
                                &reporter,
                                &allocation,
                                &reported,
                                &tick.fences,
                                &delta,
                                &mut last_delta,
                            )
                            .await;
                            if !suspect_dropout {
                                publish_registry(
                                    &registry,
                                    candidate,
                                    &reported,
                                    &tick.pinned_devices(),
                                    commit,
                                    &mut by_id_history,
                                )
                                .await;
                            }
                        }
                        // A concurrent allocation grabbed a device that the fresh
                        // read dropped; leave capacity untouched and re-detect.
                        CapacityChange::AllocatedDevicesLost(v) => {
                            warn!(?v, "inventory change raced an allocation; deferring");
                        }
                    }
                }
                reporter::RefreshAction::ReportLost => {
                    // A change to a held device is not an inventory event: pin
                    // the held devices from the last-reported set so the total
                    // stays ⊇ allocated (dropping it would let the controller
                    // double-book the still-held silicon). Only the free pool
                    // converges.
                    let reconciled = tick.reported();
                    // Register only when the reconciled set differs from what the
                    // controller already has (schedulable content, ignoring
                    // generation). While a held device stays held the reconciled
                    // set equals the baseline every tick, so this skips the warn
                    // and re-register that would otherwise fire each tick for the
                    // job's lifetime. A failed register leaves the baseline at
                    // `old`, so reconciled still differs next tick and retries.
                    if reconciled.schedulable_fingerprint() == old.schedulable_fingerprint() {
                        continue;
                    }
                    // Keep the ledger equal to the reported set so a fenced
                    // GPU's stale partitions are never reserved as free.
                    let change = {
                        let mut a = allocation.lock().await;
                        reporter::apply_to_ledger(
                            &mut a,
                            &tick,
                            &reconciled,
                            &reporter.held_exclusions(),
                        )
                    };
                    if let CapacityChange::AllocatedDevicesLost(v) = change {
                        warn!(?v, "inventory change raced an allocation; deferring");
                        continue;
                    }
                    agent_server::rename_descriptor_gpu_ids(&stepd_state_dir, &plan.renamed);
                    agent_server::rename_tracked_gpu_ids(&running_jobs, &plan.renamed).await;
                    warn!(
                        lost = ?tick.lost_devices(),
                        "allocated device changed; pinning held devices, converging free pool only"
                    );
                    let commit = converge(
                        &reporter,
                        &allocation,
                        &reconciled,
                        &tick.fences,
                        &delta,
                        &mut last_delta,
                    )
                    .await;
                    if !suspect_dropout {
                        publish_registry(
                            &registry,
                            candidate,
                            &reconciled,
                            &tick.pinned_devices(),
                            commit,
                            &mut by_id_history,
                        )
                        .await;
                    }
                }
            }
        }
    });
}

/// Converge the controller on `fresh`, then commit the reporter baseline and
/// `fences` ONLY if the controller acknowledged. On failure both are left
/// untouched so the next tick re-detects the same delta and retries;
/// `last_delta` is set from `post_converge` so a failed register re-arms rather
/// than being lost.
async fn converge(
    reporter: &NodeReporter,
    allocation: &Mutex<spur_sched::cons_tres::NodeAllocation>,
    fresh: &spur_core::resource::ResourceSet,
    fences: &reporter::Fences,
    acted_delta: &reporter::InventoryDelta,
    last_delta: &mut reporter::InventoryDelta,
) -> reporter::BaselineCommit {
    let registered = reporter.register_with(fresh).await;
    if let Err(e) = &registered {
        warn!(error = %e, "inventory re-register failed; will retry next tick");
    }
    let (commit, next_last) = reporter::post_converge(acted_delta, registered.is_ok());
    *last_delta = next_last;
    if commit == reporter::BaselineCommit::Commit {
        reporter
            .publish_resources(allocation, fresh.clone(), fences)
            .await;
    }
    commit
}

/// A >0 -> 0 GPU discovery is a suspect scan: KFD/CDI loaders turn a read/parse
/// error into an empty registry, indistinguishable from a GPU-less node. Retain
/// capacity and invalidate observations until a nonempty scan recovers.
fn is_suspect_gpu_dropout(
    old: &spur_core::resource::ResourceSet,
    fresh: &spur_core::resource::ResourceSet,
) -> bool {
    fresh.gpus().next().is_none() && old.gpus().next().is_some()
}

/// Swap the candidate registry into the shared one ONLY once the tick committed
/// (controller acked + baseline advanced), so GPU injection never adopts a new
/// positional mapping the controller has not yet scheduled from. A `pinned`
/// gpu keeps its old entry: the new layout may reuse its id for other silicon.
/// Lock held only for the swap, never across an await.
async fn publish_registry(
    registry: &Arc<Mutex<DeviceRegistry>>,
    candidate: DeviceRegistry,
    reported: &spur_core::resource::ResourceSet,
    pinned: &spur_devices::DeviceSelection,
    commit: reporter::BaselineCommit,
    by_id_history: &mut BTreeSet<String>,
) {
    if commit != reporter::BaselineCommit::Commit {
        return;
    }
    let reported = reporter::reported_devices(reported);
    let mut reg = registry.lock().await;
    let previous = std::mem::take(&mut *reg);
    *reg = candidate.with_pinned(&previous, &reported, pinned);
    warn_shadowed_pools(&previous, &reg);
    warn_skipped_discovery(&previous, &reg);
    log_registry_notes(&previous, &reg);
    by_id_history.extend(reg.by_id_names());
}

/// The registry is rebuilt every refresh, so only a change is worth a warning.
fn shadowed_pools_to_warn<'a>(
    previous: &DeviceRegistry,
    next: &'a DeviceRegistry,
) -> Option<&'a [spur_devices::ShadowedPool]> {
    let pools = next.shadowed_pools();
    (!pools.is_empty() && pools != previous.shadowed_pools()).then_some(pools)
}

fn warn_shadowed_pools(previous: &DeviceRegistry, next: &DeviceRegistry) {
    if let Some(pools) = shadowed_pools_to_warn(previous, next) {
        warn!(
            ?pools,
            "countable GRES pools share their name with devices handed out by id; ignoring them"
        );
    }
}

fn registry_notes_to_log<'a>(
    previous: &DeviceRegistry,
    next: &'a DeviceRegistry,
) -> Option<&'a [spur_devices::RegistryNote]> {
    let notes = next.notes();
    (!notes.is_empty() && notes != previous.notes()).then_some(notes)
}

fn log_registry_notes(previous: &DeviceRegistry, next: &DeviceRegistry) {
    use spur_devices::RegistryNote;
    for note in registry_notes_to_log(previous, next).unwrap_or_default() {
        match note {
            RegistryNote::Merged { paths } => {
                info!(?paths, "configured device merged into the discovered one")
            }
            RegistryNote::DroppedNodes { paths, dropped } => warn!(
                ?paths,
                ?dropped,
                "configured device names nodes the discovered devices it names lack; dropping them"
            ),
            RegistryNote::SharedOnly { paths } => warn!(
                ?paths,
                "configured device names only nodes every device of its kind shares; dropping it"
            ),
            RegistryNote::Duplicate {
                kind,
                existing_kind,
                paths,
                rule,
            } => warn!(
                duplicate_kind = %kind,
                %existing_kind,
                ?paths,
                rule,
                "device duplicates one already kept; skipping"
            ),
        }
    }
}

/// The registry is rebuilt every refresh, so only a change is worth a warning.
fn skipped_discovery_to_warn<'a>(
    previous: &std::collections::BTreeSet<String>,
    next: &'a std::collections::BTreeSet<String>,
) -> Option<&'a std::collections::BTreeSet<String>> {
    (!next.is_empty() && next != previous).then_some(next)
}

fn warn_skipped_discovery(previous: &DeviceRegistry, next: &DeviceRegistry) {
    if let Some(kinds) =
        skipped_discovery_to_warn(previous.skipped_discovery(), next.skipped_discovery())
    {
        warn!(
            ?kinds,
            "[devices] auto_detect is on, but on-disk CDI specs supply these device kinds; \
             using the specs and not discovering them live"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_label_valid() {
        assert_eq!(parse_label("pool=gpu").unwrap(), "pool=gpu");
        assert_eq!(parse_label("tier=").unwrap(), "tier=");
        assert_eq!(parse_label("a=b=c").unwrap(), "a=b=c");
    }

    #[test]
    fn parse_label_missing_equals() {
        assert!(parse_label("noequalssign").is_err());
    }

    #[test]
    fn parse_label_empty_key() {
        assert!(parse_label("=value").is_err());
    }

    #[test]
    fn parse_label_just_equals() {
        assert!(parse_label("=").is_err());
    }

    /// Built the same way `report_stepd_recovery` builds it: a `ConnectAuthError`
    /// wrapped in `.context(...)`, not a bare `tonic::Status`. Catches a regression
    /// where `ConnectAuthError` stops exposing its inner status via `source()`.
    #[test]
    fn permanent_recovery_error_is_detected_through_connect_auth_error() {
        use anyhow::Context;
        let err: anyhow::Result<()> = Err(controller_auth::ConnectAuthError::Status(
            tonic::Status::unauthenticated("node token rejected"),
        ))
        .context("runtime recovery report failed");
        assert!(is_permanent_recovery_error(&err.unwrap_err()));
    }

    #[test]
    fn a_transient_recovery_error_is_not_permanent() {
        use anyhow::Context;
        let err: anyhow::Result<()> = Err(controller_auth::ConnectAuthError::Status(
            tonic::Status::unavailable("controller unreachable"),
        ))
        .context("runtime recovery report failed");
        assert!(!is_permanent_recovery_error(&err.unwrap_err()));
    }

    #[test]
    fn a_stale_session_without_a_recorded_cgroup_still_names_one_to_reap() {
        let mut descriptor = stepd::StepdDescriptor::new(
            7,
            2,
            spur_core::step::STEP_BATCH,
            0,
            0,
            std::path::PathBuf::from("/run/runtime.sock"),
            std::path::PathBuf::new(),
        );
        assert_eq!(
            descriptor.cleanup_cgroup_path(),
            spurd::executor::expected_cgroup_path(7, 2),
            "an allocation session records no cgroup of its own, so its steps \
             would otherwise never be reaped"
        );

        descriptor.cgroup_path = std::path::PathBuf::from("/sys/fs/cgroup/spur/job_7_2");
        assert_eq!(
            descriptor.cleanup_cgroup_path(),
            std::path::PathBuf::from("/sys/fs/cgroup/spur/job_7_2")
        );
    }

    #[test]
    fn a_stale_numbered_step_without_a_recorded_cgroup_names_only_its_own_leaf() {
        let mut descriptor = stepd::StepdDescriptor::new(
            7,
            2,
            3,
            0,
            0,
            std::path::PathBuf::from("/run/runtime.sock"),
            std::path::PathBuf::new(),
        );
        assert_eq!(
            descriptor.cleanup_cgroup_path(),
            spurd::executor::expected_step_cgroup_path(7, 2, 3),
            "reaping recurses and SIGKILLs, so the job node would take this \
             step's live siblings with it"
        );

        descriptor.cgroup_path = std::path::PathBuf::from("/sys/fs/cgroup/spur/job_7_2/step_3");
        assert_eq!(
            descriptor.cleanup_cgroup_path(),
            std::path::PathBuf::from("/sys/fs/cgroup/spur/job_7_2/step_3")
        );
    }

    #[test]
    fn session_dir_name_reads_job_attempt_and_step() {
        assert_eq!(
            parse_session_dir_name(std::path::Path::new("/run/spur/runtime/42.1.4294967295")),
            Some((42, 1, 4294967295))
        );
    }

    #[test]
    fn session_dir_name_rejects_names_that_are_not_a_session() {
        for name in ["agent.sock", "42.1", "42.1.7.9", "42.one.7"] {
            assert_eq!(
                parse_session_dir_name(std::path::Path::new(name)),
                None,
                "{name} should not parse as a session"
            );
        }
    }

    #[test]
    fn absent_config_at_default_path_is_expected() {
        let err = ConfigError::Io(std::io::Error::from(std::io::ErrorKind::NotFound));
        assert!(absent_optional_config(false, &err));
    }

    #[test]
    fn absent_config_at_explicit_path_is_reported() {
        // A typo'd --config must not be silently ignored.
        let err = ConfigError::Io(std::io::Error::from(std::io::ErrorKind::NotFound));
        assert!(!absent_optional_config(true, &err));
    }

    // Sessions of one attempt share a job id, so a dedup keyed on the job alone
    // lets a finished step suppress the fencing report its batch session needs.
    #[test]
    fn a_siblings_pending_completion_does_not_suppress_this_sessions_report() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = stepd::StepdStore::new(temp.path());
        let batch = stepd::StepdDescriptor::new(
            21,
            1,
            spur_core::step::STEP_BATCH,
            999_999,
            0,
            std::path::PathBuf::from("/run/runtime.sock"),
            std::path::PathBuf::new(),
        );
        let sibling = stepd::StepdDescriptor::new(
            21,
            1,
            0,
            999_999,
            0,
            std::path::PathBuf::from("/run/runtime.sock"),
            std::path::PathBuf::new(),
        );
        for descriptor in [&batch, &sibling] {
            store.publish(descriptor).expect("publish descriptor");
        }
        // Only the numbered step finished; the batch session never reported.
        store
            .obligations(21, 1, 0)
            .append(&stepd::StepdObligation::ExitObserved {
                exit_code: 0,
                signal: 0,
                synthesized: false,
            })
            .expect("record the step's exit");

        let queued: std::collections::HashSet<_> = store
            .discover_unacknowledged_completions()
            .expect("discover unacknowledged completions")
            .into_iter()
            .map(session_identity)
            .collect();
        assert_eq!(
            queued.len(),
            1,
            "only the sibling step is queued for completion"
        );

        let needing =
            sessions_needing_recovery_report(&store, &[batch, sibling], Vec::new(), &queued);
        assert_eq!(
            needing,
            vec![(21, 1, spur_core::step::STEP_BATCH)],
            "the batch session still needs fencing; its sibling is already queued"
        );
    }

    #[test]
    fn unreadable_config_is_reported_even_at_default_path() {
        // Present but unreadable is a misconfiguration, not an absent file.
        let err = ConfigError::Io(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
        assert!(!absent_optional_config(false, &err));
    }

    #[test]
    fn malformed_config_is_reported_even_at_default_path() {
        let err = SlurmConfig::load_from_str("this is not toml").expect_err("must not parse");
        assert!(!absent_optional_config(false, &err));
    }

    #[test]
    fn invalid_config_is_reported_even_at_default_path() {
        // Parses, then fails validation — settings the operator wrote are ignored.
        let err = SlurmConfig::load_from_str("cluster_name = \"\"").expect_err("must not validate");
        assert!(!absent_optional_config(false, &err));
    }

    fn rs_with_gpus(n: usize) -> spur_core::resource::ResourceSet {
        use spur_core::device::Device;
        spur_core::resource::ResourceSet {
            fabric_binding_version: 0,
            block_file_revision: None,
            cpus: 8,
            memory_mb: 1024,
            devices: (0..n as u32)
                .map(|i| Device {
                    gres_name: "gpu".into(),
                    device_type: "mi300x".into(),
                    stable_id: 128 + i as u64,
                    numa_node: None,
                    affinity_cpus: Vec::new(),

                    index: i,
                    topology: None,
                })
                .collect(),
            generic: Default::default(),
            generation: 0,
            topology: None,
        }
    }

    #[test]
    fn suspect_gpu_dropout_guards_full_loss_but_allows_growth() {
        // >0 -> 0 is a suspect scan (likely a loader error), so refuse to converge.
        assert!(is_suspect_gpu_dropout(&rs_with_gpus(2), &rs_with_gpus(0)));
        // 2 -> 4 (real growth) and 0 -> 0 (genuinely GPU-less) are not suspect.
        assert!(!is_suspect_gpu_dropout(&rs_with_gpus(2), &rs_with_gpus(4)));
        assert!(!is_suspect_gpu_dropout(&rs_with_gpus(0), &rs_with_gpus(0)));
    }

    fn registry_with_one_countable_pool() -> DeviceRegistry {
        let gres = spur_devices::GresEntry {
            name: "bandwidth".into(),
            count: Some(100),
            flags: vec!["count_only".into()],
            ..Default::default()
        };
        let gres_cache = spur_devices::GresCache::from_entries(&[gres]);
        let mut reg = DeviceRegistry::new();
        reg.populate(&CdiCache::new(), &gres_cache);
        reg
    }

    #[test]
    fn skipped_discovery_warns_only_when_the_set_changes() {
        use std::collections::BTreeSet;
        let none = BTreeSet::new();
        let gpu = BTreeSet::from(["gpu".to_string()]);
        assert!(skipped_discovery_to_warn(&none, &none).is_none());
        assert_eq!(skipped_discovery_to_warn(&none, &gpu), Some(&gpu));
        assert!(skipped_discovery_to_warn(&gpu, &gpu).is_none());
        assert!(skipped_discovery_to_warn(&gpu, &none).is_none());
    }

    #[tokio::test]
    async fn publish_registry_swaps_only_on_commit() {
        let shared = Arc::new(Mutex::new(DeviceRegistry::new()));
        let reported = spur_core::resource::ResourceSet::default();

        // Keep signal must NOT publish, even though the candidate is non-empty.
        publish_registry(
            &shared,
            registry_with_one_countable_pool(),
            &reported,
            &Default::default(),
            reporter::BaselineCommit::Keep,
            &mut BTreeSet::new(),
        )
        .await;
        assert_eq!(
            shared.lock().await.countable_count(),
            0,
            "keep must not swap"
        );

        // Commit signal publishes the candidate into the shared registry.
        publish_registry(
            &shared,
            registry_with_one_countable_pool(),
            &reported,
            &Default::default(),
            reporter::BaselineCommit::Commit,
            &mut BTreeSet::new(),
        )
        .await;
        assert_eq!(
            shared.lock().await.countable_count(),
            1,
            "commit swaps the candidate in"
        );
    }

    fn gpu_registry(files: &str) -> DeviceRegistry {
        let gres = spur_devices::GresEntry {
            name: "gpu".into(),
            file: Some(files.into()),
            ..Default::default()
        };
        let mut reg = DeviceRegistry::new();
        reg.populate(
            &CdiCache::new(),
            &spur_devices::GresCache::from_entries(&[gres]),
        );
        reg
    }

    fn device_paths(registry: &DeviceRegistry) -> Vec<(u64, Vec<String>)> {
        registry
            .list()
            .iter()
            .map(|e| (e.stable_id, e.node_paths().map(str::to_owned).collect()))
            .collect()
    }

    #[tokio::test]
    async fn publish_registry_keeps_a_pinned_gpu_on_its_old_device() {
        let previous = gpu_registry("/dev/dri/renderD[128-130]");
        let old_device = device_paths(&previous)[1].clone();
        let shared = Arc::new(Mutex::new(previous));
        let candidate = gpu_registry("/dev/dri/renderD[200-202]");
        let new_devices = device_paths(&candidate);
        let mut reported = rs_with_gpus(2);
        reported.devices[0].stable_id = 0;
        reported.devices[1].stable_id = 1;

        publish_registry(
            &shared,
            candidate,
            &reported,
            &spur_devices::DeviceSelection::new().with("gpu", vec![1]),
            reporter::BaselineCommit::Commit,
            &mut BTreeSet::new(),
        )
        .await;

        let shared = device_paths(&*shared.lock().await);
        assert_eq!(shared, vec![new_devices[0].clone(), old_device]);
    }

    fn nic_registry(gres: &[spur_devices::GresEntry]) -> DeviceRegistry {
        let mut reg = DeviceRegistry::new();
        reg.populate(
            &CdiCache::new(),
            &spur_devices::GresCache::from_entries(gres),
        );
        reg
    }

    fn nic_files() -> spur_devices::GresEntry {
        spur_devices::GresEntry {
            name: "nic".into(),
            file: Some("/dev/infiniband/uverbs[0-1]".into()),
            ..Default::default()
        }
    }

    fn nic_pool() -> spur_devices::GresEntry {
        spur_devices::GresEntry {
            name: "nic".into(),
            count: Some(4),
            flags: vec!["count_only".into()],
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn publish_registry_remembers_kinds_handed_out_by_id_only_on_commit() {
        let shared = Arc::new(Mutex::new(DeviceRegistry::new()));
        let reported = spur_core::resource::ResourceSet::default();
        let mut history = BTreeSet::new();

        publish_registry(
            &shared,
            nic_registry(&[nic_files()]),
            &reported,
            &Default::default(),
            reporter::BaselineCommit::Keep,
            &mut history,
        )
        .await;
        assert!(history.is_empty());

        publish_registry(
            &shared,
            nic_registry(&[nic_files()]),
            &reported,
            &Default::default(),
            reporter::BaselineCommit::Commit,
            &mut history,
        )
        .await;
        assert_eq!(history, BTreeSet::from(["nic".to_string()]));
    }

    #[test]
    fn registry_notes_log_only_when_they_change() {
        let kfd_only = spur_devices::GresEntry {
            name: "gpu".into(),
            file: Some("/dev/kfd".into()),
            ..Default::default()
        };
        let quiet = nic_registry(&[nic_files()]);
        let noted = nic_registry(&[nic_files(), kfd_only.clone()]);
        assert!(registry_notes_to_log(&quiet, &quiet).is_none());
        assert_eq!(registry_notes_to_log(&quiet, &noted), Some(noted.notes()));
        let refreshed = nic_registry(&[nic_files(), kfd_only]);
        assert!(
            registry_notes_to_log(&noted, &refreshed).is_none(),
            "an unchanged rebuild logs nothing"
        );
        assert!(registry_notes_to_log(&noted, &quiet).is_none());
    }

    #[test]
    fn shadowed_pools_warn_only_when_the_set_changes() {
        let none = registry_with_one_countable_pool();
        let shadowing = nic_registry(&[nic_files(), nic_pool()]);
        assert!(shadowed_pools_to_warn(&none, &none).is_none());
        assert_eq!(
            shadowed_pools_to_warn(&none, &shadowing),
            Some(shadowing.shadowed_pools())
        );
        assert!(shadowed_pools_to_warn(&shadowing, &shadowing).is_none());
        assert!(shadowed_pools_to_warn(&shadowing, &none).is_none());
    }

    #[tokio::test]
    async fn a_failed_register_commits_neither_the_baseline_nor_the_fences() {
        let dir = tempfile::tempdir().expect("runtime dir");
        let closed_port = std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|listener| listener.local_addr())
            .expect("ephemeral port")
            .port();
        let old = rs_with_gpus(2);
        let reporter = NodeReporter::new(
            "test-node".into(),
            format!("http://127.0.0.1:{closed_port}"),
            old.clone(),
            spur_net::NodeAddress {
                ip: "127.0.0.1".into(),
                hostname: "test-node".into(),
                port: 6818,
                source: spur_net::AddressSource::Static,
            },
            HashMap::new(),
            String::new(),
            String::new(),
            std::path::PathBuf::from("/etc/wireguard"),
            Arc::new(Mutex::new(HashMap::<u32, agent_server::TrackedJob>::new())),
            reporter::ReporterTimeouts::default(),
        )
        .with_baseline_dir(dir.path().to_path_buf());
        let allocation = Mutex::new(spur_sched::cons_tres::NodeAllocation::new(
            "test-node".into(),
            &old,
        ));
        let mut reported = old.clone();
        reported.devices.truncate(1);
        let fences = reporter::Fences {
            anchors: [(128, vec![reported.devices[0].clone()])].into(),
        };
        let mut last = reporter::InventoryDelta::Unchanged;

        let commit = converge(
            &reporter,
            &allocation,
            &reported,
            &fences,
            &reporter::InventoryDelta::AllocatedDevicesLost,
            &mut last,
        )
        .await;

        assert_eq!(commit, reporter::BaselineCommit::Keep);
        assert_eq!(reporter.fences(), reporter::Fences::default());
        assert_eq!(
            reporter::load_fences(dir.path()),
            reporter::Fences::default()
        );
        assert!(reporter::load_baseline(dir.path()).is_none());
        assert_eq!(reporter.snapshot_resources(), old);
    }
}
