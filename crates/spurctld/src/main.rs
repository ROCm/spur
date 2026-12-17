// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

mod accounting;
mod agent_client;
mod association_cache;
mod audit;
mod auth_middleware;
mod cluster;
mod cluster_k8s;
mod container_mounts;
mod dispatch_tracker;
mod fairshare_cache;
mod hooks;
mod k8s_job_lifecycle;
mod k8s_submit;
mod karma_stats;
mod limits_cache;
mod metrics_proto;
mod metrics_server;
mod native_keys;
mod node_liveness;
mod pmix_dispatch;
mod raft;
mod raft_server;
mod rest;
mod rpc_middleware;
mod rpc_stats;
mod sched_stats;
mod scheduler_loop;
mod script_placement;
mod server;
mod step_claims;
mod victim_order;

use std::path::PathBuf;
use std::sync::Arc;

use clap::Parser;
use tracing::info;

use cluster::ClusterManager;
use rpc_stats::RpcStatsCollector;
use sched_stats::SchedStatsCollector;

#[derive(Parser)]
#[command(name = "spurctld", about = "Spur controller daemon (spurctld)")]
struct Args {
    /// Configuration file path
    #[arg(short = 'f', long, default_value = "/etc/spur/spur.conf")]
    config: PathBuf,

    /// gRPC listen address (overrides config file)
    #[arg(long)]
    listen: Option<String>,

    /// State directory
    #[arg(long, default_value = "/var/spool/spur")]
    state_dir: PathBuf,

    /// Log level
    #[arg(long, default_value = "info")]
    log_level: String,

    /// Foreground mode (don't daemonize)
    #[arg(short = 'D', long)]
    foreground: bool,

    /// Tolerate unreadable/undeserializable Raft WAL entries, votes, or
    /// snapshots during startup recovery by skipping them, instead of
    /// refusing to start. These records represent already-committed cluster
    /// state (nodes, jobs, ...), so a skipped record is silent data loss —
    /// only pass this for deliberate forensic recovery once that loss has
    /// been assessed as acceptable.
    #[arg(long)]
    allow_partial_wal_recovery: bool,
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

    let args = Args::parse();

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| args.log_level.parse().unwrap()),
        )
        .init();

    info!(version = %spur_core::version::version_string(), "spurctld starting");

    // Load config if it exists, otherwise use defaults
    let mut config = if args.config.exists() {
        spur_core::config::SlurmConfig::load_from_file(&args.config)?
    } else {
        info!("no config file found, using defaults");
        spur_core::config::SlurmConfig {
            cluster_name: "spur".into(),
            controller: spur_core::config::ControllerConfig {
                listen_addr: "[::]:6817".into(),
                state_dir: args.state_dir.to_string_lossy().into(),
                ..Default::default()
            },
            ..default_config()
        }
    };

    config.auth.check_private_data()?;
    config.check_topology()?;
    cluster::warn_if_complete_wait_too_short(&config);

    // Fail fast on a broken submit hook (missing, non-executable, or a Lua that
    // won't compile) instead of deferring the error to the first user submission.
    hooks::validate_submit_hooks(&config.hooks)?;

    // CLI --listen overrides config file; otherwise use config's listen_addr.
    let listen_addr = args
        .listen
        .clone()
        .unwrap_or_else(|| config.controller.listen_addr.clone());

    // Keep config in sync so downstream code sees the final address.
    config.controller.listen_addr = listen_addr.clone();

    // Background update check (non-blocking — does not delay startup)
    spur_update::spawn_startup_check(
        "ROCm/spur",
        env!("CARGO_PKG_VERSION"),
        config.update.check_on_startup,
        config.update.auto_update,
        &config.update.channel,
        &config.update.cache_dir,
        spur_update::SPUR_BINARIES,
    );

    // Initialize cluster manager first so Raft recovery can apply entries.
    // Pass the config path so `scontrol reconfigure` can re-read spur.conf.
    let config_path = if args.config.exists() {
        Some(args.config.clone())
    } else {
        None
    };
    let cluster = Arc::new(ClusterManager::new_with_config_path(
        config.clone(),
        &args.state_dir,
        config_path,
    )?);

    // Raft is always-on. When no peers are configured, run a single-node
    // cluster that self-elects instantly (same pattern as Apache Kudu).
    let (peers, node_id) = if config.controller.peers.is_empty() {
        let raft_addr = config.controller.raft_listen_addr.clone();
        info!("single-node Raft mode (no peers configured)");
        (vec![raft_addr], 1u64)
    } else {
        let hostname = raft::system_hostname()?;
        let (id, source) = raft::resolve_node_id(
            config.controller.node_id,
            &hostname,
            &config.controller.peers,
        )?;
        info!(
            node_id = id,
            source = %source,
            hostname,
            peers = ?config.controller.peers,
            "initializing Raft consensus"
        );
        (config.controller.peers.clone(), id)
    };

    let handle = raft::start_raft_with_recovery_mode(
        node_id,
        &peers,
        &args.state_dir,
        cluster.clone(),
        !args.allow_partial_wal_recovery,
    )
    .await?;
    info!(node_id, "Raft node started");

    let raft_addr: std::net::SocketAddr = config.controller.raft_listen_addr.parse()?;
    let raft_instance = handle.raft.clone();
    tokio::spawn(async move {
        if let Err(e) = raft_server::serve_raft(raft_addr, raft_instance).await {
            tracing::error!(error = %e, "raft internal gRPC server failed");
        }
    });

    let raft_handle = Arc::new(handle);

    // The health listener must be up before the wait below: the liveness
    // probe has to answer while the node waits, or an orchestrator kills the
    // node before an administrator can add it.
    if config.probes.enabled {
        let listener = tokio::net::TcpListener::bind(config.probes.listen_addr)
            .await
            .map_err(|e| {
                anyhow::anyhow!(
                    "cannot bind probes.listen_addr {}: {e}",
                    config.probes.listen_addr
                )
            })?;
        let probe_raft = raft_handle.clone();
        tokio::spawn(async move {
            if let Err(e) = metrics_server::serve_probes(listener, probe_raft).await {
                tracing::error!(error = %e, "probe server failed");
            }
        });
    }

    // The wait must come after the Raft server is up: a node outside the
    // membership can only be added by a leader that can reach it.
    raft_handle.wait_until_member().await;

    cluster.set_raft(raft_handle.raft.clone());
    cluster.set_boot_epoch(raft_handle.boot_epoch);
    crate::native_keys::install(
        &config.cluster_name,
        raft_handle.clone(),
        &config.auth.plugin,
    )
    .map_err(|e| anyhow::anyhow!("native signing keys: {e}"))?;

    let sched_stats = Arc::new(SchedStatsCollector::new(config.scheduler.plugin.clone()));
    cluster.set_sched_stats(sched_stats.clone());

    // Accounting stays best-effort so a database outage does not stop scheduling.
    // The connect, migration, notifier, and refresh loops are brought up in a
    // background task that retries until the database is reachable, so a
    // controller that boots with the database down converges on its own — its
    // caches load once the database returns and the fail-closed hold on
    // QOS/account jobs clears without operator action.
    let accounting_service = accounting::start(&config, cluster.clone(), raft_handle.clone());

    // Start scheduler loop (only schedules when this node is Raft leader)
    let sched_cluster = cluster.clone();
    let sched_raft = raft_handle.clone();
    let sched_handle = tokio::spawn(async move {
        scheduler_loop::run(sched_cluster, sched_raft).await;
    });

    // Start the k0s cluster reconcile loop (leader-gated; only when [cluster].enabled).
    if config.cluster.enabled {
        let k8s_cluster = cluster.clone();
        let k8s_raft = raft_handle.clone();
        let provisioning_timeout =
            std::time::Duration::from_secs(cluster.k8s_provisioning_timeout_secs());
        let k8s_net = cluster_k8s::ClusterNetworking {
            wg_enabled: config.network.wg_enabled,
            mesh_cidr: config.network.wg_cidr.clone(),
            mesh_interface: config.network.wg_interface.clone(),
            pod_cidr: config.cluster.pod_cidr.clone(),
            service_cidr: config.cluster.service_cidr.clone(),
            cni_mtu: config.cluster.cni_mtu,
            cni: config.cluster.cni.clone(),
            control_plane_node: config.cluster.control_plane_node.clone(),
            provisioning_timeout,
        };
        let lifecycle_timeout = provisioning_timeout;
        let lifecycle_cluster = k8s_cluster.clone();
        let lifecycle_raft = k8s_raft.clone();
        tokio::spawn(async move {
            cluster_k8s::run(k8s_cluster, k8s_raft, k8s_net).await;
        });
        tokio::spawn(async move {
            k8s_job_lifecycle::run(lifecycle_cluster, lifecycle_raft, lifecycle_timeout).await;
        });
    }

    // Start node health checker (only on leader).
    let health_tick_secs = config.controller.health_tick_secs;
    let hb_timeout = config.controller.effective_heartbeat_timeout_secs();
    let max_stale_fraction = config.controller.max_stale_node_fraction;
    let health_cluster = cluster.clone();
    let health_raft = raft_handle.clone();
    let leader_since_rx = raft_handle.spawn_leadership_watcher();
    tokio::spawn(async move {
        let mut interval =
            tokio::time::interval(tokio::time::Duration::from_secs(health_tick_secs));
        // Delay (not Burst) avoids a catch-up burst after a long sweep. It does not
        // space a node's probes: the strike tracker does, by when each probe ran.
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // Floored at one tick: health still runs once per tick, so a shorter
        // grace could elapse before the first post-election check runs.
        let grace = cluster::LeadershipGrace::new(std::time::Duration::from_secs(
            hb_timeout.max(health_tick_secs),
        ));
        let mut liveness = node_liveness::NodeLiveness::new(
            max_stale_fraction,
            std::time::Duration::from_secs(health_tick_secs),
        );
        loop {
            interval.tick().await;
            // Two snapshots: the watcher can lag a just-won election, so the
            // term equality inside `policy` skips the pass rather than trust it.
            let leader_since = *leader_since_rx.borrow();
            let live_term = health_raft.current_term();
            let policy = grace.policy(leader_since, live_term, std::time::Instant::now());
            liveness.observe_term(&health_cluster, policy.as_ref().map(|_| live_term));
            let Some(mark_down) = policy else {
                continue;
            };
            let evicted = liveness
                .sweep(
                    &health_cluster,
                    hb_timeout,
                    mark_down,
                    &node_liveness::AgentProbe,
                    || health_raft.leads_term(live_term),
                )
                .await;
            for fin in &evicted {
                if let Some(job) = health_cluster.get_job(fin.job_id) {
                    let c = health_cluster.clone();
                    tokio::spawn(async move {
                        crate::scheduler_loop::send_cancel_to_agents(&c, &job, 9).await;
                    });
                }
            }
        }
    });

    let rpc_stats = Arc::new(RpcStatsCollector::new());

    if config.metrics.enabled {
        let metrics_addr = config
            .metrics
            .effective_listen_addr()
            .map_err(|e| anyhow::anyhow!(e))?;
        let metrics_cluster = cluster.clone();
        let metrics_raft = raft_handle.clone();
        let metrics_rpc_stats = rpc_stats.clone();
        let metrics_sched_stats = sched_stats.clone();
        tokio::spawn(async move {
            if let Err(e) = metrics_server::serve(
                metrics_addr,
                metrics_cluster,
                metrics_raft,
                metrics_rpc_stats,
                metrics_sched_stats,
            )
            .await
            {
                tracing::error!(error = %e, "OpenMetrics metrics server failed");
            }
        });
    }

    // The controller presents this key as its credential to agents (spurd authenticates callers).
    // Only the configured key: the admission fallback is a well-known constant, and presenting a
    // token signed with it makes every agent that has no key reject the call.
    let jwt_key = server::resolve_startup_jwt_key(&config)?;
    crate::agent_client::set_signing_key(server::agent_signing_key(&config)?);
    crate::agent_client::set_channel_tuning(&config.controller);
    let bearer = spur_core::auth::BearerAuth::from_config(
        &config,
        jwt_key.as_bytes(),
        spur_core::auth::VerifierKind::Controller,
    )
    .map_err(|e| anyhow::anyhow!("native auth key set: {e}"))?;

    // One instance, shared with the REST server below.
    let controller = server::build_service(
        cluster.clone(),
        raft_handle.clone(),
        rpc_stats.clone(),
        sched_stats.clone(),
        &config.cluster,
        jwt_key,
        &bearer,
    );

    if config.rest_api.enabled {
        let rest_addr: std::net::SocketAddr = config.controller.rest_addr.parse()?;
        if !rest_addr.ip().is_loopback() {
            if config.auth.plugin == "spur"
                && config.auth.mode == spur_core::config::AuthMode::Required
                && !config.rest_api.allow_non_loopback
            {
                anyhow::bail!(
                    "REST API is enabled on non-loopback {rest_addr} with [auth] plugin = \"spur\" \
                     and mode = \"required\"; bind loopback or set rest_api.allow_non_loopback = true \
                     behind a trusted gateway"
                );
            }
            tracing::warn!(
                addr = %rest_addr,
                "REST API is enabled on a non-loopback address: credentials are verified, but \
                 restrict the port at the network layer as well"
            );
        }
        let rest_cluster = cluster.clone();
        let rest_raft = raft_handle.clone();
        let rest_auth = bearer.clone();
        let rest_controller = controller.clone();
        tokio::spawn(async move {
            if let Err(e) = rest::serve(
                rest_addr,
                rest_cluster,
                rest_raft,
                rest_auth,
                rest_controller,
            )
            .await
            {
                tracing::error!(error = %e, "REST API server failed");
            }
        });
    }

    // Start gRPC server
    let addr: std::net::SocketAddr = listen_addr.parse()?;

    // State the authentication posture explicitly at startup: it determines whether the listening
    // port is the trust boundary or merely the transport.
    match config.auth.mode {
        spur_core::config::AuthMode::Required => {
            info!(
                mode = "required",
                "RPC callers must present a valid credential"
            )
        }
        spur_core::config::AuthMode::Permissive => tracing::warn!(
            mode = "permissive",
            "RPC callers are authenticated WHEN they present a credential, and trusted on their \
             own assertion when they do not. Unauthenticated callers are logged — roll credentials \
             out (`spur token user`), then set [auth] mode = \"required\"."
        ),
        spur_core::config::AuthMode::Disabled => tracing::warn!(
            mode = "disabled",
            "RPC callers are NOT authenticated: the identity used for authorization is supplied by \
             the client. Treat this port as an administrative boundary."
        ),
    }
    if let Some(warning) = config.auth.private_data_warning() {
        tracing::warn!("{warning}");
    }
    if let Some(warning) = config.controller.shutdown_grace_warning() {
        tracing::warn!("{warning}");
    }
    if !addr.ip().is_loopback() && config.auth.mode != spur_core::config::AuthMode::Required {
        tracing::warn!(
            %addr,
            "listening on a non-loopback address without required authentication — restrict this \
             port to trusted hosts."
        );
    }
    info!(%addr, "gRPC server listening");
    // A fatal Raft error stops the core but not the process; exit non-zero so the
    // supervisor restarts it from disk.
    let mut raft_fatal = None;
    let serve_result = tokio::select! {
        res = server::serve(addr, controller, accounting_service, bearer) => res,
        fatal = raft_handle.wait_fatal() => {
            tracing::error!(error = %fatal, "Raft core hit an unrecoverable error; exiting");
            raft_fatal = Some(fatal);
            Ok(server::Drain::Abandoned)
        }
    };

    sched_handle.abort();
    // Audit rows are written off the request path; the runtime would drop them.
    if !cluster
        .drain_accounting(std::time::Duration::from_secs(
            spur_core::config::SHUTDOWN_FLUSH_SECS,
        ))
        .await
    {
        tracing::warn!("accounting writes still pending at shutdown; some rows were lost");
    }
    // Exit directly: runtime teardown would wait on any hung blocking call.
    if raft_fatal.is_some() {
        std::process::exit(1);
    }
    let drain = serve_result?;
    info!("spurctld stopped");
    // An abandoned handler can still hold such a call, so skip teardown here too.
    if drain == server::Drain::Abandoned {
        std::process::exit(0);
    }
    Ok(())
}

fn default_config() -> spur_core::config::SlurmConfig {
    spur_core::config::SlurmConfig {
        cluster_name: "spur".into(),
        controller: Default::default(),
        accounting: Default::default(),
        scheduler: Default::default(),
        auth: Default::default(),
        probes: Default::default(),
        partitions: vec![spur_core::config::PartitionConfig {
            name: "default".into(),
            default: true,
            state: "UP".into(),
            nodes: "localhost".into(),
            selector: Default::default(),
            max_time: None,
            default_time: None,
            max_nodes: None,
            min_nodes: 1,
            allow_accounts: Vec::new(),
            allow_groups: Vec::new(),
            deny_accounts: Vec::new(),
            deny_qos: Vec::new(),
            qos: None,
            allow_qos: Vec::new(),
            priority_tier: 1,
            preempt_mode: String::new(),
            preempt_exempt_time: None,
            grace_time: None,
            max_tres_per_node: Default::default(),
            max_cpus_per_node: None,
            max_mem_per_node: None,
            max_mem_per_cpu: None,
            def_mem_per_node: None,
            def_mem_per_cpu: None,
            def_mem_per_gpu: None,
            def_cpu_per_gpu: None,
        }],
        nodes: Vec::new(),
        network: Default::default(),
        logging: Default::default(),
        kubernetes: Default::default(),
        cluster: Default::default(),
        notifications: Default::default(),
        power: Default::default(),
        federation: Default::default(),
        topology: None,
        isolation: Default::default(),
        licenses: std::collections::HashMap::new(),
        burst_buffer: Default::default(),
        update: Default::default(),
        metrics: Default::default(),
        rest_api: Default::default(),
        hooks: Default::default(),
        devices: Default::default(),
        admission: Default::default(),
        rlimits: Default::default(),
        cgroup: Default::default(),
        mpi: Default::default(),
        health: Default::default(),
        spurd: Default::default(),
        salloc: Default::default(),
    }
}
