// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! `spur k8s` subcommands: drive the SPUR-managed k0s cluster.

use std::time::Duration;

use anyhow::Result;
use clap::{Parser, Subcommand};

use spur_proto::proto::slurm_controller_client::SlurmControllerClient;
use spur_proto::proto::{
    ClusterAddNodesRequest, ClusterDownRequest, ClusterKubeconfigRequest,
    ClusterRemoveNodesRequest, ClusterStatusRequest, ClusterUpRequest,
};

/// Manage the SPUR-provisioned k0s cluster.
#[derive(Parser, Debug)]
#[command(
    name = "k8s",
    about = "Manage the SPUR-provisioned k0s cluster",
    after_help = "A cluster can also run as a job: sbatch --k8s --k8s-name NAME --exclusive ...\n\
                  Fetch its kubeconfig with `spur k8s kubeconfig NAME`."
)]
pub struct K8sArgs {
    /// Controller address
    #[arg(
        long,
        env = "SPUR_CONTROLLER_ADDR",
        default_value = "http://localhost:6817",
        global = true
    )]
    controller: String,

    #[command(subcommand)]
    pub command: K8sCommand,
}

#[derive(Subcommand, Debug)]
pub enum K8sCommand {
    /// Bring the k0s cluster up (assign roles/IPs, then start each node's component).
    Up {
        /// Control-plane node (default: picked from inventory / [cluster] config).
        #[arg(long)]
        control_plane_node: Option<String>,
        /// HA control-plane count: 1, 3, or 5 (default: [cluster] config, else 1).
        #[arg(long)]
        replicas: Option<u32>,
        /// Explicit control-plane nodes (repeatable; 1, 3, or 5). First is the etcd bootstrap.
        /// Overrides --replicas.
        #[arg(long = "control-plane-nodes", value_delimiter = ',')]
        control_plane_nodes: Vec<String>,
        /// Scope the cluster to a subset of nodes (hostlist, e.g. "gpu[01-08]"), unioned with
        /// --partition/--selector; empty = whole inventory. Resolved once at up time (not re-evaluated).
        #[arg(long)]
        nodes: Option<String>,
        /// Scope the cluster to a partition's nodes.
        #[arg(long)]
        partition: Option<String>,
        /// Scope the cluster to nodes matching every key=value label (repeatable).
        #[arg(long = "selector", value_parser = parse_key_val)]
        selector: Vec<(String, String)>,
    },
    /// Add worker nodes to a running cluster (scoped clusters only; no down/reset needed).
    AddNodes {
        /// Nodes to add (hostlist, e.g. "gpu[09-12]"), unioned with --partition/--selector.
        #[arg(long)]
        nodes: Option<String>,
        /// Add a partition's nodes.
        #[arg(long)]
        partition: Option<String>,
        /// Add nodes matching every key=value label (repeatable).
        #[arg(long = "selector", value_parser = parse_key_val)]
        selector: Vec<(String, String)>,
    },
    /// Remove worker nodes from a running cluster: cordon + drain, then `k0s reset` the node
    /// (destructive — the node re-downloads/re-seeds on a later add). Use `spur node drain` instead
    /// for a temporary "stop scheduling here".
    RemoveNodes {
        /// Worker nodes to remove (hostlist, e.g. "gpu[09-12]").
        #[arg(long)]
        nodes: String,
        /// Max seconds to wait for the k8s drain per node (0 = server default).
        #[arg(long)]
        drain_timeout: Option<u32>,
        /// Proceed even if a node has running jobs (they are left running — this only skips the
        /// busy-node check) or its drain does not complete (bypasses PodDisruptionBudgets).
        #[arg(long)]
        force: bool,
    },
    /// Tear the k0s cluster down.
    Down {
        /// Also `k0s reset` each node (destructive: wipes cluster state).
        #[arg(long)]
        reset: bool,
    },
    /// Show cluster phase + per-node component status. With a job id or cluster name, show that
    /// cluster job's instead.
    Status {
        /// A cluster job's id (digits) or cluster name; omit for the `spur k8s up` cluster.
        #[arg(value_name = "JOB_OR_NAME", value_parser = parse_target)]
        target: Option<String>,
    },
    /// Print a kubeconfig to stdout. Default: your own scope. `--admin`: cluster-admin (admins only).
    /// `--user X`: another user's scope (admins only). With a job id or cluster name, print that
    /// cluster job's kubeconfig instead.
    Kubeconfig {
        /// A cluster job's id (digits) or cluster name; omit for the `spur k8s up` cluster.
        #[arg(
            value_name = "JOB_OR_NAME",
            conflicts_with_all = ["user", "admin"],
            value_parser = parse_target
        )]
        target: Option<String>,
        /// Mint a scoped kubeconfig for this SPUR user; targeting anyone but yourself needs admin.
        #[arg(long)]
        user: Option<String>,
        /// Fetch the cluster-admin kubeconfig instead of a scoped one (requires cluster admin).
        #[arg(long, conflicts_with = "user")]
        admin: bool,
    },
    /// Download + install the k0s binary on THIS node (local; no controller needed).
    /// Run as root for the default /usr/local/bin path.
    InstallK0s {
        /// k0s release tag to install, or "latest". Defaults to spur's pinned version.
        #[arg(long, default_value_t = String::from(spur_core::k0s::K0S_PINNED_VERSION))]
        version: String,
        /// Install path for the k0s binary.
        #[arg(long, default_value_t = String::from(spur_core::k0s::K0S_DEFAULT_BINARY))]
        path: String,
        /// Reinstall even if a k0s binary already exists at --path.
        #[arg(long)]
        force: bool,
    },
}

pub async fn main() -> Result<()> {
    main_with_args(std::env::args().collect()).await
}

pub async fn main_with_args(args: Vec<String>) -> Result<()> {
    let parsed = crate::clap_exit::parse_or_exit::<K8sArgs>(&args);
    let controller = parsed.controller;
    match parsed.command {
        K8sCommand::Up {
            control_plane_node,
            replicas,
            control_plane_nodes,
            nodes,
            partition,
            selector,
        } => {
            cmd_up(
                &controller,
                control_plane_node,
                replicas,
                control_plane_nodes,
                nodes,
                partition,
                selector,
            )
            .await
        }
        K8sCommand::AddNodes {
            nodes,
            partition,
            selector,
        } => cmd_add_nodes(&controller, nodes, partition, selector).await,
        K8sCommand::RemoveNodes {
            nodes,
            drain_timeout,
            force,
        } => cmd_remove_nodes(&controller, nodes, drain_timeout, force).await,
        K8sCommand::Down { reset } => cmd_down(&controller, reset).await,
        K8sCommand::Status { target } => cmd_status(&controller, target.as_deref()).await,
        K8sCommand::Kubeconfig {
            target,
            user,
            admin,
        } => cmd_kubeconfig(&controller, target.as_deref(), user, admin).await,
        K8sCommand::InstallK0s {
            version,
            path,
            force,
        } => cmd_install_k0s(&version, &path, force).await,
    }
}

fn effective_user() -> String {
    whoami::username().unwrap_or_else(|_| "unknown".into())
}

fn parse_key_val(s: &str) -> Result<(String, String), String> {
    let (k, v) = s
        .split_once('=')
        .ok_or_else(|| format!("expected key=value, got {s}"))?;
    if k.is_empty() {
        return Err(format!("empty selector key in {s}"));
    }
    if v.is_empty() {
        return Err(format!("empty selector value in {s}"));
    }
    Ok((k.to_string(), v.to_string()))
}

/// Fold repeated `--selector key=val` into a map, rejecting a duplicate key rather than silently
/// dropping the earlier value (last-wins would change the intended AND scope).
fn selector_map(
    selector: Vec<(String, String)>,
) -> Result<std::collections::HashMap<String, String>, anyhow::Error> {
    let mut map = std::collections::HashMap::new();
    for (k, v) in selector {
        if map.insert(k.clone(), v).is_some() {
            anyhow::bail!("duplicate --selector key {k}");
        }
    }
    Ok(map)
}

async fn cmd_install_k0s(version: &str, path: &str, force: bool) -> Result<()> {
    let dest = std::path::Path::new(path);
    if dest.exists() && !force {
        eprintln!("k0s already present at {path} (use --force to reinstall)");
        return Ok(());
    }
    eprintln!("Installing k0s {version} -> {path} ...");
    let info = spur_update::k0s::install_k0s(version, dest).await?;
    let short = &info.sha256[..info.sha256.len().min(16)];
    eprintln!(
        "Installed k0s {} to {} (sha256 {}…)",
        info.version,
        info.path.display(),
        short
    );
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn cmd_up(
    controller: &str,
    control_plane_node: Option<String>,
    replicas: Option<u32>,
    control_plane_nodes: Vec<String>,
    nodes: Option<String>,
    partition: Option<String>,
    selector: Vec<(String, String)>,
) -> Result<()> {
    let selector = selector_map(selector)?;
    let mut client = SlurmControllerClient::new(crate::authclient::connect(controller).await?);
    let resp = client
        .cluster_up(ClusterUpRequest {
            control_plane_node,
            control_plane_replicas: replicas,
            control_plane_nodes,
            caller: effective_user(),
            nodes: nodes.unwrap_or_default(),
            partition: partition.unwrap_or_default(),
            selector,
        })
        .await?
        .into_inner();
    if resp.accepted {
        println!("k0s cluster up requested: {}", resp.message);
    } else {
        eprintln!("k0s cluster up NOT accepted: {}", resp.message);
    }
    for n in resp.nodes {
        println!("  {} [{}] {}", n.node, n.role, n.component_state);
    }
    Ok(())
}

async fn cmd_add_nodes(
    controller: &str,
    nodes: Option<String>,
    partition: Option<String>,
    selector: Vec<(String, String)>,
) -> Result<()> {
    let selector = selector_map(selector)?;
    let mut client = SlurmControllerClient::new(spur_client::connect_channel(controller).await?);
    let resp = client
        .cluster_add_nodes(ClusterAddNodesRequest {
            nodes: nodes.unwrap_or_default(),
            partition: partition.unwrap_or_default(),
            selector,
            caller: effective_user(),
        })
        .await?
        .into_inner();
    if resp.accepted {
        println!("k0s add-nodes requested: {}", resp.message);
    } else {
        eprintln!("k0s add-nodes NOT accepted: {}", resp.message);
    }
    for n in resp.nodes {
        println!("  {} [{}] {}", n.node, n.role, n.component_state);
    }
    Ok(())
}

async fn cmd_remove_nodes(
    controller: &str,
    nodes: String,
    drain_timeout: Option<u32>,
    force: bool,
) -> Result<()> {
    let mut client = SlurmControllerClient::new(spur_client::connect_channel(controller).await?);
    let resp = client
        .cluster_remove_nodes(ClusterRemoveNodesRequest {
            nodes,
            caller: effective_user(),
            drain_timeout_secs: drain_timeout,
            force: Some(force),
        })
        .await?
        .into_inner();
    if resp.accepted {
        println!("k0s remove-nodes requested: {}", resp.message);
    } else {
        eprintln!("k0s remove-nodes NOT accepted: {}", resp.message);
    }
    for n in resp.nodes {
        println!("  {} [{}] {}", n.node, n.role, n.component_state);
    }
    Ok(())
}

async fn cmd_down(controller: &str, reset: bool) -> Result<()> {
    let mut client = SlurmControllerClient::new(crate::authclient::connect(controller).await?);
    let resp = client
        .cluster_down(ClusterDownRequest {
            reset,
            caller: effective_user(),
        })
        .await?
        .into_inner();
    if resp.accepted {
        println!("k0s cluster down requested: {}", resp.message);
    } else {
        eprintln!("k0s cluster down NOT accepted: {}", resp.message);
    }
    Ok(())
}

/// All digits is a job id, anything else a cluster name.
fn cluster_target(target: Option<&str>) -> Result<(u32, String)> {
    let Some(target) = target else {
        return Ok((0, String::new()));
    };
    if !target.bytes().all(|b| b.is_ascii_digit()) {
        return Ok((0, target.to_string()));
    }
    let job_id = target
        .parse()
        .map_err(|_| anyhow::anyhow!("job id {target} is out of range"))?;
    Ok((job_id, String::new()))
}

/// The controller fetches the kubeconfig from the cluster's control-plane agent before answering;
/// it bounds only its dial to that agent, not the call, so this is the client's own backstop.
const JOB_KUBECONFIG_TIMEOUT: Duration = Duration::from_secs(60);
/// A status read should be quick; this only guards against a controller that never answers.
const JOB_STATUS_TIMEOUT: Duration = Duration::from_secs(30);

fn addresses_a_job(job_id: u32, cluster_name: &str) -> bool {
    job_id != 0 || !cluster_name.is_empty()
}

/// Bounds a request that names a job's cluster; the `spur k8s up` path keeps its unbounded call.
async fn bounded<T>(
    addressed: bool,
    limit: Duration,
    what: &str,
    fut: impl std::future::Future<Output = Result<T, tonic::Status>>,
) -> Result<T> {
    if !addressed {
        return Ok(fut.await?);
    }
    let answer = tokio::time::timeout(limit, fut).await.map_err(|_| {
        anyhow::anyhow!(
            "{what}: timed out after {}s waiting for the controller",
            limit.as_secs()
        )
    })?;
    Ok(answer?)
}

/// A job id is at least 1: 0 means "unset" on the wire and would silently select the legacy cluster.
fn parse_target(value: &str) -> Result<String, String> {
    if value.is_empty() {
        return Err("a job id or cluster name must not be empty".into());
    }
    if !value.bytes().all(|b| b.is_ascii_digit()) {
        return Ok(value.to_string());
    }
    match value.parse::<u32>() {
        Ok(0) => Err("job ids start at 1; 0 is not a job id".into()),
        Ok(_) => Ok(value.to_string()),
        Err(_) => Err(format!("job id {value} is out of range")),
    }
}

fn status_request(target: Option<&str>) -> Result<ClusterStatusRequest> {
    let (job_id, cluster_name) = cluster_target(target)?;
    Ok(ClusterStatusRequest {
        job_id,
        cluster_name,
    })
}

fn kubeconfig_request(
    target: Option<&str>,
    user: Option<String>,
    admin: bool,
) -> Result<ClusterKubeconfigRequest> {
    let (job_id, cluster_name) = cluster_target(target)?;
    if target.is_some() && (user.is_some() || admin) {
        anyhow::bail!(
            "--user and --admin apply to the `spur k8s up` cluster, not to a job's cluster"
        );
    }
    Ok(ClusterKubeconfigRequest {
        user: user.unwrap_or_default(),
        caller: effective_user(),
        admin,
        job_id,
        cluster_name,
    })
}

/// A controller that predates job clusters ignores the job fields and answers for the `spur k8s up`
/// cluster, so a request that names a job must not reach one. The legacy request makes no extra RPC.
async fn require_job_cluster_support(
    client: &mut SlurmControllerClient<crate::authclient::AuthChannel>,
    addressed: bool,
) -> Result<()> {
    if !addressed {
        return Ok(());
    }
    crate::resource_opts::require_controller_capability(
        client,
        spur_core::node::CAP_K8S_JOB_CLUSTER,
        "the controller does not support Kubernetes cluster jobs yet; upgrade spurctld",
    )
    .await
}

async fn cmd_status(controller: &str, target: Option<&str>) -> Result<()> {
    let request = status_request(target)?;
    let mut client = SlurmControllerClient::new(crate::authclient::connect(controller).await?);
    let addressed = addresses_a_job(request.job_id, &request.cluster_name);
    require_job_cluster_support(&mut client, addressed).await?;
    let resp = bounded(
        addressed,
        JOB_STATUS_TIMEOUT,
        "spur k8s status",
        client.cluster_status(request),
    )
    .await?
    .into_inner();
    println!("phase: {}", resp.phase);
    if !resp.control_plane_nodes.is_empty() {
        println!("control-plane: {}", resp.control_plane_nodes.join(", "));
    } else if !resp.control_plane_node.is_empty() {
        println!("control-plane: {}", resp.control_plane_node);
    }
    // Teardown clears the recorded scope immediately, before node roles finish draining; showing
    // "all nodes" here would misrepresent a cluster that's mid-teardown, not freshly scoped.
    if resp.phase != "down" {
        if resp.member_nodes.is_empty() {
            println!("members: all nodes");
        } else {
            println!("members: {}", resp.member_nodes.join(", "));
        }
    }
    for n in resp.nodes {
        print!(
            "  {:<24} {:<11} {:<11} enabled={}",
            n.node, n.role, n.component_state, n.enabled
        );
        if !n.reason.is_empty() {
            print!("  reason: {}", n.reason);
        }
        println!();
    }
    Ok(())
}

async fn cmd_kubeconfig(
    controller: &str,
    target: Option<&str>,
    user: Option<String>,
    admin: bool,
) -> Result<()> {
    let request = kubeconfig_request(target, user, admin)?;
    let mut client = SlurmControllerClient::new(crate::authclient::connect(controller).await?);
    let addressed = addresses_a_job(request.job_id, &request.cluster_name);
    require_job_cluster_support(&mut client, addressed).await?;
    let resp = bounded(
        addressed,
        JOB_KUBECONFIG_TIMEOUT,
        "spur k8s kubeconfig",
        client.cluster_kubeconfig(request),
    )
    .await?
    .into_inner();
    // stdout = data (the YAML), so it can be redirected to a kubeconfig file.
    print!("{}", resp.kubeconfig);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serial_test::serial;

    fn argv(addr: std::net::SocketAddr, rest: &[&str]) -> Vec<String> {
        ["k8s", "--controller"]
            .into_iter()
            .map(String::from)
            .chain([format!("http://{addr}")])
            .chain(rest.iter().map(|s| s.to_string()))
            .collect()
    }

    const NO_SUPPORT: &str = "does not support Kubernetes cluster jobs yet";

    #[tokio::test]
    #[serial(env_injection)]
    async fn k8s_kubeconfig_for_a_job_needs_the_controller_capability() {
        let (addr, capture) = crate::mock_controller::spawn().await;
        capture.set_ping_capabilities(vec![]);
        for target in ["7", "dev"] {
            let err = main_with_args(argv(addr, &["kubeconfig", target]))
                .await
                .expect_err("an old controller would answer for the wrong cluster");
            assert!(err.to_string().contains(NO_SUPPORT), "{err}");
        }
        assert!(capture.cluster_kubeconfig_requests().is_empty());

        capture.set_ping_capabilities(vec![spur_core::node::CAP_K8S_JOB_CLUSTER.to_string()]);
        main_with_args(argv(addr, &["kubeconfig", "7"]))
            .await
            .expect("a controller with the capability is asked");
        assert_eq!(
            capture.cluster_kubeconfig_requests(),
            vec![(7, String::new())]
        );
    }

    #[tokio::test]
    #[serial(env_injection)]
    async fn k8s_kubeconfig_without_a_target_does_not_check_the_capability() {
        let (addr, capture) = crate::mock_controller::spawn().await;
        capture.set_ping_error(tonic::Code::Unavailable);
        main_with_args(argv(addr, &["kubeconfig"]))
            .await
            .expect("the legacy request never pings");
        assert_eq!(
            capture.cluster_kubeconfig_requests(),
            vec![(0, String::new())]
        );
    }

    #[tokio::test]
    #[serial(env_injection)]
    async fn k8s_status_for_a_job_needs_the_controller_capability() {
        let (addr, capture) = crate::mock_controller::spawn().await;
        capture.set_ping_capabilities(vec![]);
        let err = main_with_args(argv(addr, &["status", "dev"]))
            .await
            .expect_err("an old controller would answer for the wrong cluster");
        assert!(err.to_string().contains(NO_SUPPORT), "{err}");
        assert!(capture.cluster_status_requests().is_empty());

        capture.set_ping_capabilities(vec![spur_core::node::CAP_K8S_JOB_CLUSTER.to_string()]);
        main_with_args(argv(addr, &["status", "dev"]))
            .await
            .expect("a controller with the capability is asked");
        assert_eq!(
            capture.cluster_status_requests(),
            vec![(0, "dev".to_string())]
        );
    }

    #[tokio::test]
    #[serial(env_injection)]
    async fn k8s_status_without_a_target_does_not_check_the_capability() {
        let (addr, capture) = crate::mock_controller::spawn().await;
        capture.set_ping_error(tonic::Code::Unavailable);
        main_with_args(argv(addr, &["status"]))
            .await
            .expect("the legacy request never pings");
        assert_eq!(capture.cluster_status_requests(), vec![(0, String::new())]);
    }

    #[test]
    fn parses_up_with_control_plane() {
        let args =
            K8sArgs::try_parse_from(["k8s", "up", "--control-plane-node", "head-node"]).unwrap();
        match args.command {
            K8sCommand::Up {
                control_plane_node,
                replicas,
                control_plane_nodes,
                ..
            } => {
                assert_eq!(control_plane_node.as_deref(), Some("head-node"));
                assert_eq!(replicas, None);
                assert!(control_plane_nodes.is_empty());
            }
            _ => panic!("wrong command"),
        }
    }

    #[test]
    fn parses_up_with_node_scope_flags() {
        let args = K8sArgs::try_parse_from([
            "k8s",
            "up",
            "--nodes",
            "gpu[01-08]",
            "--partition",
            "batch",
            "--selector",
            "zone=z1",
            "--selector",
            "gpu=mi300",
        ])
        .unwrap();
        match args.command {
            K8sCommand::Up {
                nodes,
                partition,
                selector,
                ..
            } => {
                assert_eq!(nodes.as_deref(), Some("gpu[01-08]"));
                assert_eq!(partition.as_deref(), Some("batch"));
                assert_eq!(
                    selector,
                    vec![
                        ("zone".to_string(), "z1".to_string()),
                        ("gpu".to_string(), "mi300".to_string())
                    ]
                );
            }
            _ => panic!("wrong command"),
        }
    }

    #[test]
    fn selector_without_equals_is_rejected() {
        assert!(K8sArgs::try_parse_from(["k8s", "up", "--selector", "bogus"]).is_err());
    }

    #[test]
    fn selector_with_empty_value_is_rejected() {
        assert!(K8sArgs::try_parse_from(["k8s", "up", "--selector", "gpu="]).is_err());
    }

    #[test]
    fn selector_map_rejects_duplicate_key() {
        let dup = vec![
            ("zone".to_string(), "z1".to_string()),
            ("zone".to_string(), "z2".to_string()),
        ];
        let err = selector_map(dup).unwrap_err().to_string();
        assert!(err.contains("duplicate --selector key zone"), "got: {err}");
        let ok = selector_map(vec![
            ("zone".to_string(), "z1".to_string()),
            ("gpu".to_string(), "mi300".to_string()),
        ])
        .unwrap();
        assert_eq!(ok.len(), 2);
    }

    #[test]
    fn parses_up_with_replicas_and_node_set() {
        let args = K8sArgs::try_parse_from(["k8s", "up", "--replicas", "3"]).unwrap();
        match args.command {
            K8sCommand::Up { replicas, .. } => assert_eq!(replicas, Some(3)),
            _ => panic!("wrong command"),
        }
        let args =
            K8sArgs::try_parse_from(["k8s", "up", "--control-plane-nodes", "cp-1,cp-2,cp-3"])
                .unwrap();
        match args.command {
            K8sCommand::Up {
                control_plane_nodes,
                ..
            } => assert_eq!(control_plane_nodes, vec!["cp-1", "cp-2", "cp-3"]),
            _ => panic!("wrong command"),
        }
    }

    #[test]
    fn parses_down_reset_and_status() {
        let args = K8sArgs::try_parse_from(["k8s", "down", "--reset"]).unwrap();
        assert!(matches!(args.command, K8sCommand::Down { reset: true }));
        let args = K8sArgs::try_parse_from(["k8s", "status"]).unwrap();
        assert!(matches!(args.command, K8sCommand::Status { target: None }));
    }

    #[test]
    fn parses_add_nodes_scope_flags() {
        let args = K8sArgs::try_parse_from(["k8s", "add-nodes", "--nodes", "gpu[09-12]"]).unwrap();
        match args.command {
            K8sCommand::AddNodes { nodes, .. } => assert_eq!(nodes.as_deref(), Some("gpu[09-12]")),
            _ => panic!("wrong command"),
        }
    }

    #[test]
    fn parses_remove_nodes_with_flags() {
        let args = K8sArgs::try_parse_from([
            "k8s",
            "remove-nodes",
            "--nodes",
            "gpu[09-12]",
            "--drain-timeout",
            "300",
            "--force",
        ])
        .unwrap();
        match args.command {
            K8sCommand::RemoveNodes {
                nodes,
                drain_timeout,
                force,
            } => {
                assert_eq!(nodes, "gpu[09-12]");
                assert_eq!(drain_timeout, Some(300));
                assert!(force);
            }
            _ => panic!("wrong command"),
        }
    }

    #[test]
    fn remove_nodes_requires_nodes() {
        // --nodes is mandatory for remove-nodes.
        assert!(K8sArgs::try_parse_from(["k8s", "remove-nodes"]).is_err());
    }

    #[test]
    fn controller_defaults_and_env() {
        let args = K8sArgs::try_parse_from(["k8s", "status"]).unwrap();
        assert_eq!(args.controller, "http://localhost:6817");
    }

    #[test]
    fn kubeconfig_bare_is_self_scoped() {
        let args = K8sArgs::try_parse_from(["k8s", "kubeconfig"]).unwrap();
        match args.command {
            K8sCommand::Kubeconfig { user, admin, .. } => {
                assert_eq!(user, None);
                assert!(!admin);
            }
            _ => panic!("wrong command"),
        }
    }

    #[test]
    fn kubeconfig_admin_flag_parses() {
        let args = K8sArgs::try_parse_from(["k8s", "kubeconfig", "--admin"]).unwrap();
        match args.command {
            K8sCommand::Kubeconfig { admin, .. } => assert!(admin),
            _ => panic!("wrong command"),
        }
    }

    #[test]
    fn kubeconfig_admin_and_user_conflict() {
        let err =
            K8sArgs::try_parse_from(["k8s", "kubeconfig", "--admin", "--user", "bob"]).unwrap_err();
        assert_eq!(
            err.kind(),
            clap::error::ErrorKind::ArgumentConflict,
            "--admin and --user must be mutually exclusive"
        );
    }

    fn parse_kubeconfig(args: &[&str]) -> Result<ClusterKubeconfigRequest> {
        let mut argv = vec!["k8s", "kubeconfig"];
        argv.extend_from_slice(args);
        match K8sArgs::try_parse_from(argv)?.command {
            K8sCommand::Kubeconfig {
                target,
                user,
                admin,
            } => kubeconfig_request(target.as_deref(), user, admin),
            _ => panic!("wrong command"),
        }
    }

    #[test]
    fn k8s_kubeconfig_accepts_job_id_or_name() {
        let by_id = parse_kubeconfig(&["42"]).unwrap();
        assert_eq!((by_id.job_id, by_id.cluster_name.as_str()), (42, ""));
        let by_name = parse_kubeconfig(&["train"]).unwrap();
        assert_eq!(
            (by_name.job_id, by_name.cluster_name.as_str()),
            (0, "train")
        );
        let neither = parse_kubeconfig(&[]).unwrap();
        assert_eq!((neither.job_id, neither.cluster_name.as_str()), (0, ""));
        let name_with_digits = parse_kubeconfig(&["4x4"]).unwrap();
        assert_eq!(name_with_digits.cluster_name, "4x4");
        assert!(parse_kubeconfig(&["99999999999"]).is_err());
    }

    #[test]
    fn k8s_kubeconfig_rejects_a_scoped_request_for_a_job_cluster() {
        for flags in [&["train", "--admin"][..], &["train", "--user", "bob"][..]] {
            let err = parse_kubeconfig(flags).unwrap_err();
            let clap_err = err.downcast::<clap::Error>().expect("a usage error");
            assert_eq!(clap_err.kind(), clap::error::ErrorKind::ArgumentConflict);
        }
        let err = kubeconfig_request(Some("train"), Some("bob".into()), false).unwrap_err();
        assert!(err.to_string().contains("not to a job's cluster"), "{err}");
    }

    #[test]
    fn k8s_status_accepts_job_id_or_name() {
        let status = |args: &[&str]| {
            let mut argv = vec!["k8s", "status"];
            argv.extend_from_slice(args);
            match K8sArgs::try_parse_from(argv).unwrap().command {
                K8sCommand::Status { target } => status_request(target.as_deref()).unwrap(),
                _ => panic!("wrong command"),
            }
        };
        let by_id = status(&["7"]);
        assert_eq!((by_id.job_id, by_id.cluster_name.as_str()), (7, ""));
        let by_name = status(&["train"]);
        assert_eq!(
            (by_name.job_id, by_name.cluster_name.as_str()),
            (0, "train")
        );
        assert_eq!(status(&[]), ClusterStatusRequest::default());
    }

    #[test]
    fn a_job_id_of_zero_is_a_usage_error() {
        for sub in ["kubeconfig", "status"] {
            for zero in ["0", "000"] {
                let err = K8sArgs::try_parse_from(["k8s", sub, zero]).unwrap_err();
                assert_eq!(err.kind(), clap::error::ErrorKind::ValueValidation);
                assert!(err.to_string().contains("job ids start at 1"), "{err}");
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_job_addressed_call_that_never_answers_times_out() {
        let never = std::future::pending::<Result<(), tonic::Status>>();
        let err = bounded(true, JOB_STATUS_TIMEOUT, "spur k8s status", never)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("timed out after 30s"), "{err}");
    }

    #[tokio::test]
    async fn a_legacy_call_is_not_bounded_and_errors_pass_through() {
        let answer = bounded(false, Duration::ZERO, "spur k8s status", async {
            tokio::task::yield_now().await;
            Ok::<_, tonic::Status>(7)
        })
        .await
        .unwrap();
        assert_eq!(answer, 7);
        let status = tonic::Status::not_found("no such cluster");
        let err = bounded(true, JOB_STATUS_TIMEOUT, "x", async {
            Err::<(), _>(status)
        })
        .await
        .unwrap_err();
        assert!(err.to_string().contains("no such cluster"), "{err}");
    }

    #[test]
    fn only_a_request_naming_a_cluster_is_addressed() {
        let addressed = |target| {
            let r = status_request(target).unwrap();
            addresses_a_job(r.job_id, &r.cluster_name)
        };
        assert!(!addressed(None));
        assert!(addressed(Some("7")));
        assert!(addressed(Some("train")));
    }

    #[test]
    fn existing_k8s_subcommands_unchanged() {
        let parse = |args: &[&str]| {
            let mut argv = vec!["k8s"];
            argv.extend_from_slice(args);
            K8sArgs::try_parse_from(argv).unwrap().command
        };
        assert!(matches!(
            parse(&["up", "--replicas", "3", "--nodes", "n[1-3]"]),
            K8sCommand::Up {
                replicas: Some(3),
                nodes: Some(_),
                ..
            }
        ));
        assert!(matches!(
            parse(&["down", "--reset"]),
            K8sCommand::Down { reset: true }
        ));
        assert!(matches!(
            parse(&["status"]),
            K8sCommand::Status { target: None }
        ));
        assert!(matches!(
            parse(&["add-nodes", "--nodes", "n4"]),
            K8sCommand::AddNodes { .. }
        ));
        assert!(matches!(
            parse(&["remove-nodes", "--nodes", "n4", "--force"]),
            K8sCommand::RemoveNodes { force: true, .. }
        ));
        let built = |args: &[&str]| match parse(args) {
            K8sCommand::Kubeconfig {
                target,
                user,
                admin,
            } => kubeconfig_request(target.as_deref(), user, admin).unwrap(),
            _ => panic!("wrong command"),
        };
        assert_eq!(
            built(&["kubeconfig", "--user", "bob"]),
            ClusterKubeconfigRequest {
                user: "bob".into(),
                caller: effective_user(),
                admin: false,
                job_id: 0,
                cluster_name: String::new(),
            }
        );
        assert_eq!(
            built(&["kubeconfig", "--admin"]),
            ClusterKubeconfigRequest {
                caller: effective_user(),
                admin: true,
                ..Default::default()
            }
        );
        assert_eq!(
            built(&["kubeconfig"]),
            ClusterKubeconfigRequest {
                caller: effective_user(),
                ..Default::default()
            }
        );
        assert_eq!(
            status_request(None).unwrap(),
            ClusterStatusRequest::default()
        );
    }
}
