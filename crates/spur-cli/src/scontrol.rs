// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::collections::HashMap;

use crate::exit_fmt::{format_exit, render_reason};
use crate::timefmt::format_timestamp as format_ts;
use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use spur_core::accounting::TresRecord;
use spur_core::partition::{typed_gpu_tres_key, TRES_CPU, TRES_GPU, TRES_MEM};
use spur_proto::proto::slurm_controller_client::SlurmControllerClient;

/// Administrative control commands.
#[derive(Parser, Debug)]
#[command(name = "scontrol", about = "Administrative control for Spur")]
pub struct ScontrolArgs {
    #[command(subcommand)]
    pub command: ScontrolCommand,

    /// Controller address
    #[arg(
        long,
        env = "SPUR_CONTROLLER_ADDR",
        default_value = "http://localhost:6817",
        global = true
    )]
    pub controller: String,

    /// Print each show record on one line
    #[arg(short = 'o', long = "oneliner", global = true)]
    pub oneliner: bool,
}

#[derive(Subcommand, Debug)]
pub enum ScontrolCommand {
    /// Inspect and validate read-only fabric membership
    Topology {
        #[command(subcommand)]
        command: crate::fabric_cli::TopologyCommand,
    },
    /// Show detailed information
    Show {
        /// Entity type: job, node, partition, reservation, assoc_mgr, federation,
        /// config, topology, hostnames, hostlist, hostlistsorted
        entity: String,
        /// Entity name or ID
        name: Option<String>,
        /// `show topology` filters: unit=NAME and node=NAME
        #[arg(hide = true)]
        filters: Vec<String>,
    },
    /// Create a partition or reservation (Slurm-compatible inline syntax)
    ///
    /// Examples:
    ///   scontrol create PartitionName=gpu Nodes=n[1-4] MaxTime=24:00:00 State=UP
    ///   scontrol create ReservationName=maint StartTime=now Duration=60 Nodes=n1
    Create {
        /// key=value pairs (e.g. PartitionName=gpu Nodes=n1 MaxTime=4:00:00)
        #[arg(trailing_var_arg = true)]
        params: Vec<String>,
    },
    /// Update job/node/partition properties (Slurm-compatible inline syntax)
    ///
    /// Examples:
    ///   scontrol update PartitionName=gpu MaxTime=48:00:00 State=DOWN
    ///   scontrol update JobId=42 Priority=100
    ///   scontrol update NodeName=n1 State=drain Reason=maintenance
    Update {
        /// key=value pairs
        #[arg(trailing_var_arg = true)]
        params: Vec<String>,
    },
    /// Delete nodes, a partition, or a reservation (Slurm-compatible inline syntax)
    ///
    /// Examples:
    ///   scontrol delete NodeName=n[1-4]
    ///   scontrol delete node n[1-4]
    ///   scontrol delete PartitionName=gpu
    ///   scontrol delete ReservationName=maint
    Delete {
        /// One entity and target as key=value or key value.
        /// Entity: NodeName, PartitionName, or ReservationName (case-insensitive prefix, 3+ characters).
        #[arg(trailing_var_arg = true)]
        params: Vec<String>,
    },
    /// Hold a job
    Hold {
        /// Job ID
        job_id: u32,
    },
    /// Release a held job
    Release {
        /// Job ID
        job_id: u32,
    },
    /// Requeue a job (return it to PENDING with the same spec)
    Requeue {
        /// Job ID
        job_id: u32,
    },
    /// Requeue a job and leave it in a held state
    #[command(name = "requeuehold", alias = "requeue-hold")]
    RequeueHold {
        /// Job ID
        job_id: u32,
    },
    /// Suspend a running job (SIGSTOP, retains allocation)
    Suspend {
        /// Job ID
        job_id: u32,
    },
    /// Resume a suspended job (SIGCONT)
    Resume {
        /// Job ID
        job_id: u32,
    },
    /// Create a partition
    #[command(name = "create-partition")]
    CreatePartition {
        /// Partition name
        #[arg(long)]
        name: String,
        /// Hostlist of nodes; a node matches if it satisfies this OR --selector
        #[arg(long, default_value = "")]
        nodes: String,
        /// Label selector as KEY=VALUE pairs, comma-separated; a node matches if it satisfies this OR --nodes
        #[arg(long, default_value = "")]
        selector: String,
        /// Partition state: UP (default), DOWN, DRAIN, INACTIVE
        #[arg(long, default_value = "UP")]
        state: String,
        /// Mark as the cluster default partition
        #[arg(long)]
        default: bool,
        /// Maximum job wall-clock time (e.g. "24:00:00" or "INFINITE")
        #[arg(long, default_value = "")]
        max_time: String,
        /// Default job wall-clock time (e.g. "01:00:00")
        #[arg(long, default_value = "")]
        default_time: String,
        /// Maximum number of nodes per job
        #[arg(long)]
        max_nodes: Option<u32>,
        /// Minimum number of nodes per job
        #[arg(long, default_value = "1")]
        min_nodes: u32,
        /// Comma-separated accounts allowed (empty = all)
        #[arg(long, default_value = "")]
        allow_accounts: String,
        /// Comma-separated groups allowed (empty = all)
        #[arg(long, default_value = "")]
        allow_groups: String,
        /// Comma-separated accounts denied
        #[arg(long, default_value = "")]
        deny_accounts: String,
        /// Comma-separated QoS names denied
        #[arg(long, default_value = "")]
        deny_qos: String,
        /// Comma-separated QoS names allowed (empty = all)
        #[arg(long, default_value = "")]
        allow_qos: String,
        /// Scheduling priority tier
        #[arg(long, default_value = "1")]
        priority_tier: u32,
        /// Preemption mode: OFF (default), CANCEL, REQUEUE, SUSPEND
        #[arg(long, default_value = "OFF")]
        preempt_mode: String,
        /// Minimum seconds a job must run before it is eligible for preemption
        /// (0 = immediately preemptable; omit to use the global default)
        #[arg(long)]
        preempt_exempt_time: Option<u32>,
        /// Seconds a preempted job gets to wind down before it is killed, when
        /// its QOS leaves the grace time unset (0 = no grace; omit to leave unset)
        #[arg(long)]
        grace_time: Option<u32>,
        /// Partition QOS whose limits bound every job in the partition
        #[arg(long, default_value = "")]
        qos: String,
        /// Named topology from the topology file (default: the cluster default)
        #[arg(long, default_value = "")]
        topology: String,
        /// Segment size for jobs that request none (Slurm DefSegmentSize)
        #[arg(long)]
        def_segment_size: Option<u32>,
        /// Every job holds its topology base blocks alone (Slurm Exclusive=TOPO)
        #[arg(long)]
        exclusive_topo: bool,
    },
    /// Update a partition
    #[command(name = "update-partition")]
    UpdatePartition {
        /// Partition name to update
        #[arg(long)]
        name: String,
        /// New hostlist of nodes
        #[arg(long)]
        nodes: Option<String>,
        /// New label selector as KEY=VALUE pairs, comma-separated
        #[arg(long)]
        selector: Option<String>,
        /// Clear the label selector
        #[arg(long)]
        clear_selector: bool,
        /// New partition state: UP, DOWN, DRAIN, INACTIVE
        #[arg(long)]
        state: Option<String>,
        /// Set as the cluster default partition
        #[arg(long)]
        default: Option<bool>,
        /// New maximum job wall-clock time ("INFINITE" to clear)
        #[arg(long)]
        max_time: Option<String>,
        /// New default job wall-clock time
        #[arg(long)]
        default_time: Option<String>,
        /// New maximum nodes per job (0 = clear limit)
        #[arg(long)]
        max_nodes: Option<u32>,
        /// Clear the maximum nodes limit
        #[arg(long)]
        clear_max_nodes: bool,
        /// New minimum nodes per job
        #[arg(long)]
        min_nodes: Option<u32>,
        /// Replace allowed-accounts list (comma-separated; requires --set-allow-accounts)
        #[arg(long, default_value = "")]
        allow_accounts: String,
        /// Apply the --allow-accounts value (even if empty, to clear the list)
        #[arg(long)]
        set_allow_accounts: bool,
        /// Replace allowed-groups list (comma-separated; requires --set-allow-groups)
        #[arg(long, default_value = "")]
        allow_groups: String,
        /// Apply the --allow-groups value (even if empty, to clear the list)
        #[arg(long)]
        set_allow_groups: bool,
        /// Replace denied-accounts list (comma-separated; requires --set-deny-accounts)
        #[arg(long, default_value = "")]
        deny_accounts: String,
        /// Apply the --deny-accounts value
        #[arg(long)]
        set_deny_accounts: bool,
        /// Replace denied-QoS list (comma-separated; requires --set-deny-qos)
        #[arg(long, default_value = "")]
        deny_qos: String,
        /// Apply the --deny-qos value
        #[arg(long)]
        set_deny_qos: bool,
        /// Replace allowed-QoS list (comma-separated; requires --set-allow-qos)
        #[arg(long, default_value = "")]
        allow_qos: String,
        /// Apply the --allow-qos value (even if empty, to clear the list)
        #[arg(long)]
        set_allow_qos: bool,
        /// New priority tier
        #[arg(long)]
        priority_tier: Option<u32>,
        /// New preemption mode: OFF, CANCEL, REQUEUE, SUSPEND
        #[arg(long)]
        preempt_mode: Option<String>,
        /// Minimum seconds a job must have been running before it is eligible for
        /// preemption. 0 is a valid value (immediately preemptable).
        #[arg(long)]
        preempt_exempt_time: Option<u32>,
        /// Clear the partition's preempt_exempt_time override, reverting to the
        /// global scheduler.preempt_exempt_time default.
        #[arg(long)]
        clear_preempt_exempt_time: bool,
        /// Seconds a preempted job gets to wind down before it is killed, when
        /// its QOS leaves the grace time unset. 0 is a valid value (no grace).
        #[arg(long)]
        grace_time: Option<u32>,
        /// Clear the partition's grace_time, leaving it unset.
        #[arg(long, conflicts_with = "grace_time")]
        clear_grace_time: bool,
        /// Set the partition QOS; an empty value clears it
        #[arg(long)]
        qos: Option<String>,
        /// Select a named topology; an empty value restores the cluster default
        #[arg(long)]
        topology: Option<String>,
        /// Segment size for jobs that request none; 0 clears it
        #[arg(long)]
        def_segment_size: Option<u32>,
        /// Whether every job holds its topology base blocks alone
        #[arg(long)]
        exclusive_topo: Option<bool>,
    },
    /// Delete a partition
    #[command(name = "delete-partition")]
    DeletePartition {
        /// Partition name
        #[arg(long)]
        name: String,
    },
    /// Re-read spur.conf and apply its live settings on every controller.
    /// Not every field is reloadable — see docs/admin-guide/configuration.rst,
    /// "Applying configuration changes", for the per-field reload scope.
    Reconfigure,
    /// Create a reservation
    #[command(name = "create-reservation")]
    CreateReservation {
        /// Reservation name
        #[arg(long)]
        name: String,
        /// Start time (ISO 8601 or "now")
        #[arg(long, default_value = "now")]
        start_time: String,
        /// Duration: whole minutes, Slurm time (H:MM, H:MM:SS, D-HH:MM:SS), or suffixed (90m, 1h30m, 30s); UNLIMITED/INFINITE not supported
        #[arg(long)]
        duration: String,
        /// Comma-separated node names
        #[arg(long)]
        nodes: String,
        /// Comma-separated accounts (optional)
        #[arg(long, default_value = "")]
        accounts: String,
        /// Comma-separated users (optional)
        #[arg(long, default_value = "")]
        users: String,
        /// Comma-separated flags (maint, ignore_jobs, no_hold_jobs, overlap)
        #[arg(long, default_value = "")]
        flags: String,
        /// Partition to bind the reservation to (optional)
        #[arg(long, default_value = "")]
        partition: String,
    },
    /// Update a reservation
    #[command(name = "update-reservation")]
    UpdateReservation {
        /// Reservation name
        #[arg(long)]
        name: String,
        /// New duration: whole minutes, Slurm time (01:00:00, 30-00:00:00), or suffixed (90m, 1h30m); any zero-length value (e.g. 0, 00:00:00) leaves it unchanged; UNLIMITED/INFINITE not supported
        #[arg(long, default_value = "0")]
        duration: String,
        /// Comma-separated nodes to add
        #[arg(long, default_value = "")]
        add_nodes: String,
        /// Comma-separated nodes to remove
        #[arg(long, default_value = "")]
        remove_nodes: String,
        /// Comma-separated users to add
        #[arg(long, default_value = "")]
        add_users: String,
        /// Comma-separated users to remove
        #[arg(long, default_value = "")]
        remove_users: String,
        /// Comma-separated accounts to add
        #[arg(long, default_value = "")]
        add_accounts: String,
        /// Comma-separated accounts to remove
        #[arg(long, default_value = "")]
        remove_accounts: String,
    },
    /// Delete a reservation
    #[command(name = "delete-reservation")]
    DeleteReservation {
        /// Reservation name
        name: String,
    },
    /// Ping the controller
    Ping,
    /// Show version
    Version,
}

pub async fn main() -> Result<()> {
    main_with_args(std::env::args().collect()).await
}

pub async fn main_with_args(args: Vec<String>) -> Result<()> {
    let args = crate::clap_exit::parse_or_exit::<ScontrolArgs>(&args);

    match args.command {
        ScontrolCommand::Topology { command } => {
            crate::fabric_cli::run(&args.controller, command).await
        }
        ScontrolCommand::Show {
            entity,
            name,
            filters,
        } => {
            if entity.eq_ignore_ascii_case("topology") {
                let query = crate::topology_show::TopologyQuery::parse(
                    name.iter().chain(&filters).map(String::as_str),
                )?;
                return crate::topology_show::show(&args.controller, &query).await;
            }
            if let Some(extra) = filters.first() {
                bail!("scontrol show {entity}: unexpected argument '{extra}'");
            }
            let env = job_nodelist_env(|v| std::env::var(v).ok());
            if let Some(out) = show_hostlist(&entity, name.as_deref(), env.as_deref()) {
                print!("{}", out?);
                return Ok(());
            }
            show(&args.controller, &entity, name.as_deref(), args.oneliner).await
        }
        ScontrolCommand::Ping => ping(&args.controller).await,
        ScontrolCommand::Version => {
            println!("spur {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        ScontrolCommand::Hold { job_id } => {
            send_job_update(
                &args.controller,
                spur_proto::proto::UpdateJobRequest {
                    job_id,
                    hold: Some(true),
                    user: crate::interactive::current_user()?,
                    ..Default::default()
                },
            )
            .await
        }
        ScontrolCommand::Release { job_id } => {
            send_job_update(
                &args.controller,
                spur_proto::proto::UpdateJobRequest {
                    job_id,
                    hold: Some(false),
                    user: crate::interactive::current_user()?,
                    ..Default::default()
                },
            )
            .await
        }
        ScontrolCommand::Requeue { job_id } => requeue(&args.controller, job_id, false).await,
        ScontrolCommand::RequeueHold { job_id } => requeue(&args.controller, job_id, true).await,
        ScontrolCommand::Suspend { job_id } => {
            let channel = spur_client::auth::connect(&args.controller)
                .await
                .context("failed to connect to spurctld")?;
            let mut client = spur_proto::controller_client(channel);
            client
                .suspend_job(spur_proto::proto::SuspendJobRequest {
                    job_id,
                    user: crate::interactive::current_user()?,
                })
                .await
                .context("suspend failed")?;
            println!("job {} suspended", job_id);
            Ok(())
        }
        ScontrolCommand::Resume { job_id } => {
            let channel = spur_client::auth::connect(&args.controller)
                .await
                .context("failed to connect to spurctld")?;
            let mut client = spur_proto::controller_client(channel);
            client
                .resume_job(spur_proto::proto::ResumeJobRequest {
                    job_id,
                    user: crate::interactive::current_user()?,
                })
                .await
                .context("resume failed")?;
            println!("job {} resumed", job_id);
            Ok(())
        }
        ScontrolCommand::Create { params } => parse_and_create(&args.controller, &params).await,
        ScontrolCommand::Update { params } => parse_and_update(&args.controller, &params).await,
        ScontrolCommand::Delete { params } => parse_and_delete(&args.controller, &params).await,
        ScontrolCommand::CreatePartition {
            name,
            nodes,
            selector,
            state,
            default,
            max_time,
            default_time,
            max_nodes,
            min_nodes,
            allow_accounts,
            allow_groups,
            deny_accounts,
            deny_qos,
            allow_qos,
            priority_tier,
            preempt_mode,
            preempt_exempt_time,
            grace_time,
            qos,
            topology,
            def_segment_size,
            exclusive_topo,
        } => {
            create_partition(
                &args.controller,
                &name,
                &nodes,
                &selector,
                &state,
                default,
                &max_time,
                &default_time,
                max_nodes,
                min_nodes,
                &allow_accounts,
                &allow_groups,
                &deny_accounts,
                &deny_qos,
                &allow_qos,
                priority_tier,
                &preempt_mode,
                preempt_exempt_time,
                grace_time,
                &qos,
                &topology,
                def_segment_size,
                exclusive_topo,
                PartitionLimitArgs::default(),
            )
            .await
        }
        ScontrolCommand::UpdatePartition {
            name,
            nodes,
            selector,
            clear_selector,
            state,
            default,
            max_time,
            default_time,
            max_nodes,
            clear_max_nodes,
            min_nodes,
            allow_accounts,
            allow_groups,
            set_allow_accounts,
            set_allow_groups,
            deny_accounts,
            deny_qos,
            set_deny_accounts,
            set_deny_qos,
            allow_qos,
            set_allow_qos,
            priority_tier,
            preempt_mode,
            preempt_exempt_time,
            clear_preempt_exempt_time,
            grace_time,
            clear_grace_time,
            qos,
            topology,
            def_segment_size,
            exclusive_topo,
        } => {
            let selector_map = match selector {
                Some(ref s) => parse_selector(s)?,
                None => HashMap::new(),
            };
            let req = spur_proto::proto::UpdatePartitionRequest {
                name,
                nodes,
                selector: selector_map,
                set_selector: clear_selector || selector.is_some(),
                state,
                is_default: default,
                max_time,
                default_time,
                max_nodes_value: max_nodes,
                clear_max_nodes,
                min_nodes,
                allow_accounts: split_csv(&allow_accounts),
                set_allow_accounts,
                allow_groups: split_csv(&allow_groups),
                set_allow_groups,
                deny_accounts: split_csv(&deny_accounts),
                set_deny_accounts,
                deny_qos: split_csv(&deny_qos),
                set_deny_qos,
                allow_qos: split_csv(&allow_qos),
                set_allow_qos,
                priority_tier,
                preempt_mode,
                preempt_exempt_time,
                clear_preempt_exempt_time,
                grace_time,
                clear_grace_time,
                qos,
                topology,
                def_segment_size,
                exclusive_topo,
                ..Default::default()
            };
            update_partition(&args.controller, req).await
        }
        ScontrolCommand::DeletePartition { name } => {
            delete_partition(&args.controller, &name).await
        }
        ScontrolCommand::Reconfigure => reconfigure(&args.controller).await,
        ScontrolCommand::CreateReservation {
            name,
            start_time,
            duration,
            nodes,
            accounts,
            users,
            flags,
            partition,
        } => {
            crate::privilege::require_privileged("manage reservations")?;
            let params = ReservationCreateParams {
                name,
                start_time,
                duration_minutes: parse_reservation_duration(&duration)?,
                nodes,
                accounts,
                users,
                flags,
                partition,
            };
            create_reservation(&args.controller, &params).await
        }
        ScontrolCommand::UpdateReservation {
            name,
            duration,
            add_nodes,
            remove_nodes,
            add_users,
            remove_users,
            add_accounts,
            remove_accounts,
        } => {
            crate::privilege::require_privileged("manage reservations")?;

            // Any zero-length value (default "0", or an explicit "00:00:00" etc.)
            // resolves to 0, which the controller treats as "leave duration
            // unchanged"; there is no zero-length reservation to set.
            let duration = parse_reservation_duration(&duration)?;
            let channel = spur_client::auth::connect(&args.controller)
                .await
                .context("failed to connect to spurctld")?;
            let mut client = spur_proto::controller_client(channel);
            client
                .update_reservation(spur_proto::proto::UpdateReservationRequest {
                    name: name.clone(),
                    duration_minutes: duration,
                    add_nodes: split_csv(&add_nodes),
                    remove_nodes: split_csv(&remove_nodes),
                    add_users: split_csv(&add_users),
                    remove_users: split_csv(&remove_users),
                    add_accounts: split_csv(&add_accounts),
                    remove_accounts: split_csv(&remove_accounts),
                    user: crate::interactive::current_user()?,
                })
                .await
                .context("failed to update reservation")?;
            println!("Reservation {} updated", name);
            Ok(())
        }
        ScontrolCommand::DeleteReservation { name } => {
            delete_reservation(&args.controller, &name).await
        }
    }
}

/// Render `scontrol show config` from a controller ping. The cluster name and
/// version follow the live controller, not the login node's local config.
fn format_config(controller: &str, ping: &spur_proto::proto::PingResponse) -> String {
    let mut out = format!(
        "ClusterName={}\nSlurmctldAddr={}\nVersion={}\n",
        ping.cluster_name, controller, ping.version
    );
    // Omitted rather than shown as 0 when an older controller does not report them.
    let optional_secs = [
        ("InactiveLimit", ping.inactive_limit_secs),
        ("KillWait", ping.kill_wait_secs),
        ("TimeoutKillWait", ping.timeout_kill_wait_secs),
    ];
    for (key, secs) in optional_secs {
        if let Some(secs) = secs {
            out.push_str(&format!("{key}={secs}\n"));
        }
    }
    if !ping.tres_billing_weights.is_empty() {
        out.push_str(&format!(
            "TRESBillingWeights={}\n",
            ping.tres_billing_weights
        ));
    }
    if !ping.usage_reset_period.is_empty() && ping.usage_reset_period != "none" {
        out.push_str(&format!("UsageResetPeriod={}\n", ping.usage_reset_period));
    }
    out
}

/// The job's nodelist from the environment: `SLURM_JOB_NODELIST`, else
/// `SPUR_JOB_NODELIST`. A blank value counts as absent. `lookup` is injected
/// so precedence is testable without touching the process environment.
fn job_nodelist_env(lookup: impl Fn(&str) -> Option<String>) -> Option<String> {
    ["SLURM_JOB_NODELIST", "SPUR_JOB_NODELIST"]
        .into_iter()
        .filter_map(lookup)
        .find(|v| !v.trim().is_empty())
}

/// `scontrol show hostnames|hostlist|hostlistsorted`: local hostlist transforms
/// that never contact the controller. `None` if `entity` is not one of them.
fn show_hostlist(
    entity: &str,
    arg: Option<&str>,
    env_nodelist: Option<&str>,
) -> Option<Result<String>> {
    let arg = normalize_show_name(arg);
    match entity.to_lowercase().as_str() {
        "hostnames" => {
            let Some(list) = arg.or(normalize_show_name(env_nodelist)) else {
                return Some(Err(anyhow::anyhow!(
                    "scontrol show hostnames: no hostlist given and neither \
                     SLURM_JOB_NODELIST nor SPUR_JOB_NODELIST is set"
                )));
            };
            Some(
                spur_core::hostlist::expand(list)
                    .context("invalid hostlist")
                    .map(|hosts| hosts.iter().map(|h| format!("{h}\n")).collect()),
            )
        }
        "hostlist" | "hostlistsorted" => {
            let Some(list) = arg else {
                return Some(Err(anyhow::anyhow!(
                    "scontrol show {entity}: a hostlist argument is required"
                )));
            };
            Some(
                spur_core::hostlist::expand(list)
                    .context("invalid hostlist")
                    .map(|hosts| {
                        let compressed = spur_core::hostlist::compress(&hosts);
                        if compressed.is_empty() {
                            String::new()
                        } else {
                            format!("{compressed}\n")
                        }
                    }),
            )
        }
        _ => None,
    }
}

async fn show(controller: &str, entity: &str, name: Option<&str>, oneliner: bool) -> Result<()> {
    let entity = entity.to_lowercase();
    // Parsed before connecting so a malformed id surfaces its own error, not a connect failure.
    let job_ids = match entity.as_str() {
        "job" | "jobs" => parse_show_job_ids(name)?,
        _ => Vec::new(),
    };

    let channel = spur_client::auth::connect(controller)
        .await
        .context("failed to connect to spurctld")?;
    let mut client = spur_proto::controller_client(channel);

    match entity.as_str() {
        "job" | "jobs" => {
            let requested_job_id = job_ids.first().copied();
            let resp = client
                .get_jobs(spur_proto::proto::GetJobsRequest {
                    job_ids,
                    ..Default::default()
                })
                .await
                .context("failed to get jobs")?;

            let jobs = resp.into_inner().jobs;
            // A specific id that matches nothing exits non-zero, matching Slurm,
            // so a script can tell a gone job from one still in the queue. With
            // no id filter, an empty cluster just prints nothing.
            if jobs.is_empty() {
                if let Some(id) = requested_job_id {
                    bail!("Job {id} not found");
                }
            }

            for job in jobs {
                print!("{}", render_record(format_job_detail(&job), oneliner));
            }
        }
        "node" | "nodes" => {
            let resp = client
                .get_nodes(spur_proto::proto::GetNodesRequest {
                    nodelist: name.unwrap_or("").into(),
                    ..Default::default()
                })
                .await
                .context("failed to get nodes")?;

            for node in resp.into_inner().nodes {
                print!("{}", render_record(format_node_detail(&node), oneliner));
            }
        }
        "partition" | "partitions" => {
            let resp = client
                .get_partitions(spur_proto::proto::GetPartitionsRequest {
                    name: name.unwrap_or("").into(),
                })
                .await
                .context("failed to get partitions")?;

            for part in resp.into_inner().partitions {
                let record = format_partition_detail(&part);
                print!("{}", render_record(record, oneliner));
            }
        }
        "reservation" | "reservations" => {
            let name = normalize_show_name(name);
            let resp = client
                .list_reservations(spur_proto::proto::ListReservationsRequest {
                    name: name.unwrap_or("").into(),
                })
                .await
                .context("failed to list reservations")?;

            let reservations = resp.into_inner().reservations;
            if reservations.is_empty() {
                if let Some(name) = name {
                    bail!("Reservation {name} not found");
                }
                return Ok(());
            }

            for reservation in reservations {
                let record = format_reservation_detail(&reservation);
                print!("{}", render_record(record, oneliner));
            }
        }
        "step" | "steps" => {
            let job_id: u32 = name
                .ok_or_else(|| anyhow::anyhow!("scontrol show steps: job_id required"))?
                .parse()
                .context("invalid job_id")?;

            let resp = client
                .get_job_steps(spur_proto::proto::GetJobStepsRequest { job_id })
                .await
                .context("failed to get job steps")?;

            let steps = resp.into_inner().steps;
            if steps.is_empty() {
                println!("No steps found for job {}", job_id);
            } else {
                for step in steps {
                    let step_name = spur_core::step::step_display_name(step.step_id);
                    println!(
                        "StepId={}.{} StepName={} State={} NumTasks={}",
                        step.job_id, step_name, step.name, step.state, step.num_tasks
                    );
                }
            }
        }
        "config" => {
            let inner = client
                .ping(())
                .await
                .context("failed to ping controller")?
                .into_inner();
            print!("{}", format_config(controller, &inner));
        }
        "federation" => {
            let resp = client.ping(()).await.context("failed to ping controller")?;

            let inner = resp.into_inner();
            if inner.federation_peers.is_empty() {
                println!("No federation peers configured.");
            } else {
                println!("FEDERATION PEERS");
                println!("{:<20} ADDRESS", "CLUSTER");
                for peer in &inner.federation_peers {
                    // Format is "name@address"
                    if let Some((name, addr)) = peer.split_once('@') {
                        println!("{:<20} {}", name, addr);
                    } else {
                        println!("{:<20} (unknown)", peer);
                    }
                }
            }
        }
        "assoc_mgr" | "assocmgr" => {
            let user = assoc_mgr_user_filter(name)?;
            let resp = client
                .get_assoc_mgr_info(spur_proto::proto::GetAssocMgrInfoRequest { user })
                .await
                .context("failed to get association manager info")?
                .into_inner();

            if let Some(banner) = limits_readable_banner(resp.limits_readable) {
                println!("{banner}");
                println!();
            }
            print!("{}", render_assoc_mgr(QOS_SECTION, &resp.qos_records));
            print!("{}", render_assoc_mgr(ASSOC_SECTION, &resp.assoc_records));
        }
        other => {
            bail!(
                "scontrol: unknown entity type '{}'. Use: job, node, partition, reservation, assoc_mgr, federation, config, topology, hostnames, hostlist, hostlistsorted",
                other
            );
        }
    }

    Ok(())
}

/// `NodeInfo.cpu_load` carries the load average multiplied by this factor.
const CPU_LOAD_SCALE: f64 = 100.0;

/// The node's reason, with `[user@time]` appended when a set-time is recorded,
/// matching Slurm's `scontrol show node` format.
fn node_reason(node: &spur_proto::proto::NodeInfo) -> String {
    match &node.reason_time {
        Some(set_at) if !node.state_reason.is_empty() => {
            let user = crate::reason::reason_user(node.reason_uid, false);
            let when = crate::timefmt::format_timestamp(Some(set_at));
            format!("{} [{user}@{when}]", node.state_reason)
        }
        _ => node.state_reason.clone(),
    }
}

/// Render one node for `scontrol show node`.
fn format_node_detail(node: &spur_proto::proto::NodeInfo) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    let _ = writeln!(out, "NodeName={}", node.name);
    let _ = writeln!(
        out,
        "   State={} Reason={}",
        node_state_display(node),
        node_reason(node)
    );
    if !node.partitions.is_empty() {
        let _ = writeln!(out, "   Partitions={}", node.partitions.join(","));
    }
    let _ = writeln!(out, "   {}", node_cpu_line(node));
    if let Some(resources) = &node.total_resources {
        let gres = crate::gres_fmt::node_gres(resources);
        if !gres.is_empty() {
            let _ = writeln!(out, "   Gres={}", gres.join(","));
        }
        let _ = writeln!(
            out,
            "   InventoryGeneration={} FabricBindingVersion={}",
            resources.generation, resources.fabric_binding_version
        );
        if let Some(revision) = &resources.block_file_revision {
            let _ = writeln!(out, "   BlockFileRevision={revision}");
        }
        let devices = crate::gres_fmt::node_devices(resources);
        for gpu in devices.iter().filter(|device| device.gres_name == "gpu") {
            let cpus = node
                .gpu_cpus
                .iter()
                .find(|entry| entry.stable_id == gpu.stable_id);
            out.push_str(&format_gpu_topology(gpu, cpus));
        }
        for nic in devices
            .iter()
            .filter(|device| matches!(device.gres_name.as_str(), "nic" | "vnic"))
        {
            out.push_str(&format_nic_topology(nic));
        }
    }
    if let Some(line) = node_spec_line(node) {
        let _ = writeln!(out, "   {line}");
    }
    let _ = writeln!(out, "   Arch={} OS={}", node.arch, node.os);
    if let Some(line) = capabilities_line(node) {
        let _ = writeln!(out, "   {line}");
    }
    if !node.labels.is_empty() {
        let mut labels: Vec<String> = node
            .labels
            .iter()
            .map(|(key, value)| format!("{key}={value}"))
            .collect();
        labels.sort();
        let _ = writeln!(out, "   Labels={}", labels.join(","));
    }
    if !node.active_reservation.is_empty() {
        let _ = writeln!(out, "   ActiveReservation={}", node.active_reservation);
    }
    if let Some(line) = planned_reservation_line(node) {
        let _ = writeln!(out, "   {line}");
    }
    let cpu_load = node.cpu_load as f64 / CPU_LOAD_SCALE;
    let _ = writeln!(out, "   CpuLoad={cpu_load}");
    let _ = writeln!(out);
    out
}

async fn ping(controller: &str) -> Result<()> {
    let channel = spur_client::auth::connect(controller)
        .await
        .context("failed to connect to spurctld")?;
    let mut client = spur_proto::controller_client(channel);

    let resp = client.ping(()).await.context("ping failed")?;

    let inner = resp.into_inner();
    println!(
        "Slurmctld(primary) at {} is UP. Version={}",
        inner.hostname, inner.version
    );

    Ok(())
}

/// How one section of `scontrol show assoc_mgr` is labelled. A QOS caps each
/// user with `MaxJobsPU`, an association caps with plain `MaxJobs`, so the two
/// sections name the same figures differently.
struct AssocMgrSection {
    title: &'static str,
    scope: &'static str,
    per_user: &'static str,
    is_qos: bool,
}

const QOS_SECTION: AssocMgrSection = AssocMgrSection {
    title: "QOS Records",
    scope: "QOS",
    per_user: "PU",
    is_qos: true,
};

const ASSOC_SECTION: AssocMgrSection = AssocMgrSection {
    title: "Association Records",
    scope: "Account",
    per_user: "",
    is_qos: false,
};

/// A cap on its own, `N` when unset. Slurm marks "no limit" with `N` in
/// `assoc_mgr` output rather than leaving the value empty as `sacctmgr` does.
fn cap_or_n(cap: u32) -> String {
    let rendered = crate::sacctmgr::blank_if_unset(cap);
    if rendered.is_empty() {
        "N".to_string()
    } else {
        rendered
    }
}

/// The `users=` selector for `scontrol show assoc_mgr`, or a bare name meaning
/// the same user filter. Any other `<key>=` token is a wrong flag rather than a
/// username: the migration guide promises those are rejected, so it errors here
/// instead of silently filtering for a user literally named `qos=highprio`.
fn assoc_mgr_user_filter(selector: Option<&str>) -> Result<String> {
    let Some(sel) = selector else {
        return Ok(String::new());
    };
    if let Some(user) = sel.strip_prefix("users=") {
        return Ok(user.to_string());
    }
    if let Some((key, _)) = sel.split_once('=') {
        bail!(
            "scontrol show assoc_mgr: unknown selector '{key}='; only 'users=' is accepted \
             (a bare name filters by that user)"
        );
    }
    Ok(sel.to_string())
}

/// The `LimitsReadable=NO` banner, or `None` when caps are fully readable so the
/// line is suppressed. It prints only when accounting is enabled yet a cache has
/// not loaded — some caps below may be missing while the usage figures stand.
fn limits_readable_banner(limits_readable: bool) -> Option<String> {
    if limits_readable {
        return None;
    }
    Some(
        "LimitsReadable=NO (accounting is enabled but a cache holds no snapshot, so some \
         limits below may be missing; usage is still current)"
            .to_string(),
    )
}

/// A per-user TRES cap on its own, `N` when the scope sets none. Mirrors
/// `cap_or_n` for the TRES string so `MaxTRES*=` never renders empty beside a
/// sibling that shows `N`, which a parser splitting on `=` would read as a
/// missing field rather than "no cap".
fn tres_cap_or_n(cap: &str) -> String {
    if cap.is_empty() {
        "N".to_string()
    } else {
        cap.to_string()
    }
}

/// A cap beside what is consumed against it, as Slurm's `assoc_mgr` prints it:
/// `2(6)` is a cap of two with six in use. Scripts already parse this shape, so it
/// is a contract rather than a preference.
fn limit_consumed(cap: u32, used: u32) -> String {
    format!("{}({})", cap_or_n(cap), used)
}

/// Wall-clock minutes as `HH:MM:SS`, or `N` for the INFINITE sentinel — no limit
/// in a cap slot, spend the controller could not read in a consumed slot.
fn wall_or_n(minutes: u32) -> String {
    if minutes == spur_core::accounting::INFINITE {
        "N".to_string()
    } else {
        spur_core::config::format_time(Some(minutes))
    }
}

/// The group wall budget beside its spend, `cap(consumed)` in wall-clock time.
fn grp_wall_limit_consumed(cap: u32, consumed: u32) -> String {
    format!("{}({})", wall_or_n(cap), wall_or_n(consumed))
}

/// The same shape per TRES dimension: `cpu=N(24),node=16(9)`. Dimensions are the
/// union of those capped and those in use, so one appears when either side has
/// something to say about it, and the field is empty when neither does.
fn tres_limit_consumed(cap: &str, used: &str) -> String {
    let cap = TresRecord::parse(cap).unwrap_or_default();
    let used = TresRecord::parse(used).unwrap_or_default();
    let mut dimensions = cap.types();
    dimensions.extend(used.types());
    dimensions.sort_by_key(|t| t.name());
    dimensions.dedup();
    dimensions
        .into_iter()
        .map(|t| {
            let capped = match cap.get(t) {
                0 => "N".to_string(),
                v => v.to_string(),
            };
            format!("{}={}({})", t.name(), capped, used.get(t))
        })
        .collect::<Vec<_>>()
        .join(",")
}

/// Render one section as `Key=Value` blocks: a line per scope carrying what belongs
/// to the scope itself, then an indented line per user under it. Returns a string
/// rather than printing so the layout is testable without a controller.
fn render_assoc_mgr(
    section: AssocMgrSection,
    records: &[spur_proto::proto::AssocMgrRecord],
) -> String {
    let mut out = format!("{}\n", section.title);
    if records.is_empty() {
        out.push_str("   (none)\n\n");
        return out;
    }

    let pu = section.per_user;
    for r in records {
        out.push_str(&format!(
            "{}={} MaxWall={}",
            section.scope,
            r.scope,
            wall_or_n(r.max_wall_minutes),
        ));
        // A QOS's per-job cap is scope-wide; an association's is per (user, account)
        // and goes on each User= line.
        if section.is_qos {
            out.push_str(&format!(
                " MaxTRESPJ={}",
                tres_cap_or_n(&r.max_tres_per_job)
            ));
        }
        // A scope that caps every user the same way says so once, here, so the caps
        // stay visible with nobody using it. An association has no such caps; its
        // users carry their own.
        if let Some(caps) = &r.scope_caps {
            out.push_str(&format!(
                " MaxJobs{pu}={} MaxSubmitJobs{pu}={} MaxTRES{pu}={}",
                cap_or_n(caps.max_jobs),
                cap_or_n(caps.max_submit_jobs),
                tres_cap_or_n(&caps.max_tres),
            ));
        }
        if section.is_qos {
            out.push_str(&format!(
                " MaxSubmitJobsPA={}",
                cap_or_n(r.max_submit_jobs_per_account),
            ));
        }
        out.push('\n');

        out.push_str(&format!(
            "   GrpJobs=N({}) GrpSubmitJobs={} GrpTRES={}",
            r.grp_running_jobs,
            limit_consumed(r.grp_submit_jobs, r.grp_submitted_jobs),
            tres_limit_consumed(&r.grp_tres, &r.grp_running_tres),
        ));
        if section.is_qos {
            out.push_str(&format!(
                " GrpWall={}",
                grp_wall_limit_consumed(r.grp_wall_minutes, r.grp_wall_consumed_minutes),
            ));
        }
        if !r.over_limit.is_empty() {
            out.push_str(&format!(" OverLimit={}", r.over_limit.join(",")));
        }
        out.push('\n');

        for u in &r.users {
            out.push_str(&format!(
                "   User={} MaxJobs{pu}={} MaxSubmitJobs{pu}={} MaxTRES{pu}={}",
                u.user,
                limit_consumed(u.max_jobs, u.running_jobs),
                limit_consumed(u.max_submit_jobs, u.submitted_jobs),
                tres_limit_consumed(&u.max_tres, &u.running_tres),
            ));
            if !section.is_qos {
                out.push_str(&format!(
                    " MaxTRESPJ={}",
                    tres_cap_or_n(&u.max_tres_per_job)
                ));
            }
            if !u.over_limit.is_empty() {
                out.push_str(&format!(" OverLimit={}", u.over_limit.join(",")));
            }
            out.push('\n');
        }
        out.push('\n');
    }
    out
}

fn state_name(state: i32) -> &'static str {
    spur_core::job::JobState::from_proto_i32(state)
        .map(|s| s.display())
        .unwrap_or("UNKNOWN")
}

fn format_nic_topology(nic: &spur_proto::proto::Device) -> String {
    let Some(topology) = &nic.topology else {
        return String::new();
    };
    let text = |value: Option<&str>| value.unwrap_or("unknown").escape_debug().to_string();
    format!(
        "   NICDevice={} NICGres={} StableId={} PCI={} PCIRoot={} NUMA={} NICType={}\n",
        nic.index,
        nic.gres_name.escape_debug(),
        nic.stable_id,
        text(topology.pci_bdf.as_deref()),
        text(topology.pci_root.as_deref()),
        topology
            .numa_node
            .map_or_else(|| "unknown".into(), |v| v.to_string()),
        nic.device_type.escape_debug(),
    )
}

fn format_gpu_topology(
    gpu: &spur_proto::proto::Device,
    cpus: Option<&spur_proto::proto::GpuCpus>,
) -> String {
    use spur_proto::proto::{ObservationIssueKind, ObservationStatus};
    let Some(topology) = &gpu.topology else {
        return String::new();
    };
    let text = |value: Option<&str>| value.unwrap_or("unknown").escape_debug().to_string();
    let mut output = format!(
        "   GPUDevice={} StableId={} PCI={} PCIRoot={} NUMA={} VRAMBytes={} GPUType={}",
        gpu.index,
        gpu.stable_id,
        text(topology.pci_bdf.as_deref()),
        text(topology.pci_root.as_deref()),
        topology
            .numa_node
            .map_or_else(|| "unknown".into(), |v| v.to_string()),
        topology
            .vram_bytes
            .map_or_else(|| "unknown".into(), |v| v.to_string()),
        gpu.device_type.escape_debug(),
    );
    if let Some(cpus) = cpus {
        if !cpus.reserved_cpus.is_empty() {
            output.push_str(&format!(" ReservedCPUs={}", cpus.reserved_cpus));
        }
        if !cpus.affinity_cpus.is_empty() {
            output.push_str(&format!(" AffinityCPUs={}", cpus.affinity_cpus));
        }
    }
    output.push('\n');
    let Some(fabric) = &topology.fabric else {
        return output;
    };
    let status = match ObservationStatus::try_from(fabric.status) {
        Ok(ObservationStatus::ObservationObserved) => "observed",
        Ok(ObservationStatus::ObservationIncomplete) => "incomplete",
        Ok(ObservationStatus::ObservationInconsistent) => "inconsistent",
        Ok(ObservationStatus::ObservationUnavailable) => "unavailable",
        _ => "unknown",
    };
    output.push_str(&format!(
        "      FabricSource={} Observation={} PhysicalDomain={} FabricDomain={} Endpoint={} EndpointState={} Transport={}\n",
        text(Some(&fabric.source)), status, text(fabric.physical_domain_id.as_deref()),
        text(fabric.fabric_domain_id.as_deref()), text(fabric.endpoint_id.as_deref()),
        text(fabric.endpoint_state.as_deref()), text(fabric.transport.as_deref()),
    ));
    output.push_str(&format!(
        "      PhysicalCapacity={} FabricCapacity={} ActiveEndpoints=[{}] LocalEndpoints=[{}]\n",
        fabric
            .physical_capacity
            .map_or_else(|| "unknown".into(), |v| v.to_string()),
        fabric
            .fabric_capacity
            .map_or_else(|| "unknown".into(), |v| v.to_string()),
        text(Some(&fabric.active_endpoints.join(","))),
        text(Some(&fabric.local_endpoints.join(","))),
    ));
    if !fabric.issues.is_empty() {
        let issues: Vec<_> = fabric
            .issues
            .iter()
            .map(|issue| {
                let kind = match ObservationIssueKind::try_from(issue.kind) {
                    Ok(ObservationIssueKind::ObservationIssueMissing) => "missing",
                    Ok(ObservationIssueKind::ObservationIssueUnreadable) => "unreadable",
                    Ok(ObservationIssueKind::ObservationIssueMalformed) => "malformed",
                    Ok(ObservationIssueKind::ObservationIssueTooLarge) => "too_large",
                    Ok(ObservationIssueKind::ObservationIssueConflict) => "conflict",
                    Ok(ObservationIssueKind::ObservationIssueChanged) => "changed",
                    Ok(ObservationIssueKind::ObservationIssueUnavailable) => "unavailable",
                    Ok(ObservationIssueKind::ObservationIssuePeerConflict) => "peer_conflict",
                    _ => "unknown",
                };
                format!("{}:{kind}", text(Some(&issue.field)))
            })
            .collect();
        output.push_str(&format!("      ObservationIssues={}\n", issues.join(",")));
    }
    output
}

/// Spur never isolates whole topology blocks, so only Slurm's default is accepted.
/// Slurm's partition `Exclusive=TOPO` and the deprecated `ExclusiveTopo=YES`.
fn parse_exclusive_topo(key: &str, value: &str) -> Result<bool> {
    let value_lower = value.to_ascii_lowercase();
    if key.eq_ignore_ascii_case("exclusive") {
        return match value_lower.as_str() {
            "topo" => Ok(true),
            "no" => Ok(false),
            _ => bail!("Exclusive={value} is not supported; use Exclusive=TOPO or Exclusive=NO"),
        };
    }
    match value_lower.as_str() {
        "yes" | "1" | "true" => Ok(true),
        "no" | "0" | "false" => Ok(false),
        _ => bail!("invalid value for ExclusiveTopo=: '{value}'"),
    }
}

fn node_state_name(state: i32) -> &'static str {
    spur_core::node::NodeState::from_proto_i32(state)
        .map(|s| s.display_upper())
        .unwrap_or("UNKNOWN")
}

/// `CPUTot`: CPUs before spec cores are set aside; a controller that predates
/// the field reports 0, so fall back to the schedulable count.
fn cpu_tot(node: &spur_proto::proto::NodeInfo) -> u32 {
    if node.cpu_tot > 0 {
        return node.cpu_tot;
    }
    node.total_resources.as_ref().map_or(0, |r| r.cpus)
}

/// `CPUTot=... FreeMem=...`, then Slurm's `Sockets`/`CoresPerSocket`/
/// `ThreadsPerCore` when the controller knows the node's CPU topology.
fn node_cpu_line(node: &spur_proto::proto::NodeInfo) -> String {
    let mut line = format!(
        "CPUTot={} CPUAlloc={} RealMemory={} FreeMem={}",
        cpu_tot(node),
        node.alloc_resources.as_ref().map_or(0, |r| r.cpus),
        node.total_resources.as_ref().map_or(0, |r| r.memory_mb),
        node.free_memory_mb,
    );
    if let Some(sct) = &node.socket_core_thread {
        line.push_str(&format!(
            " Sockets={} CoresPerSocket={} ThreadsPerCore={}",
            sct.sockets, sct.cores_per_socket, sct.threads_per_core
        ));
    }
    line
}

fn capabilities_line(node: &spur_proto::proto::NodeInfo) -> Option<String> {
    (!node.capabilities.is_empty()).then(|| format!("Capabilities={}", node.capabilities.join(",")))
}

/// `CPUEfctv=.../CoreSpecCount=.../CPUSpecList=.../MemSpecLimit=.../RestrictedCoresPerGPU=...`
/// line for `scontrol show node`; `None` when no spec or GPU-reserved-core knob is set.
fn node_spec_line(node: &spur_proto::proto::NodeInfo) -> Option<String> {
    let has_spec = !node.spec_cpus.is_empty() || node.core_spec_count > 0 || node.mem_spec_mb > 0;
    if !has_spec && node.restricted_cores_per_gpu == 0 {
        return None;
    }
    let mut parts = vec![format!(
        "CPUEfctv={}",
        node.total_resources.as_ref().map_or(0, |r| r.cpus)
    )];
    if node.core_spec_count > 0 {
        parts.push(format!("CoreSpecCount={}", node.core_spec_count));
    }
    if !node.spec_cpus.is_empty() {
        parts.push(format!("CPUSpecList={}", node.spec_cpus));
    }
    if node.mem_spec_mb > 0 {
        parts.push(format!("MemSpecLimit={}", node.mem_spec_mb));
    }
    if node.restricted_cores_per_gpu > 0 {
        if node.reserved_cpus.is_empty() {
            parts.push(format!(
                "RestrictedCoresPerGPU={}",
                node.restricted_cores_per_gpu
            ));
        } else {
            parts.push(format!(
                "RestrictedCoresPerGPU={}(CPUs:{})",
                node.restricted_cores_per_gpu, node.reserved_cpus
            ));
        }
    }
    Some(parts.join(" "))
}

/// `State=` value for `scontrol show node`, composited the way real Slurm
/// does (`IDLE+RESERVED`, `IDLE+MAINTENANCE+RESERVED`, `IDLE+PLANNED`), with a
/// trailing `+NOT_RESPONDING` when the controller is not hearing the node.
fn node_state_display(node: &spur_proto::proto::NodeInfo) -> String {
    let base = node_state_name(node.state);
    let mut state = match spur_core::node::node_overlay(node) {
        Some(spur_core::node::NodeOverlay::Reserved { maint: true }) => {
            format!("{base}+MAINTENANCE+RESERVED")
        }
        Some(spur_core::node::NodeOverlay::Reserved { maint: false }) => {
            format!("{base}+RESERVED")
        }
        Some(spur_core::node::NodeOverlay::Planned) => format!("{base}+PLANNED"),
        None => base.to_string(),
    };
    if node.not_responding {
        state.push_str("+NOT_RESPONDING");
    }
    state
}

/// `PlannedJobId=/PlannedStartTime=` line for `scontrol show node` (`None` if
/// unset, `N/A` start if unknown); server only sets it while Idle, like sinfo's `plnd`.
fn planned_reservation_line(node: &spur_proto::proto::NodeInfo) -> Option<String> {
    if node.planned_job_id == 0 {
        return None;
    }
    Some(format!(
        "PlannedJobId={} PlannedStartTime={}",
        node.planned_job_id,
        format_ts(node.planned_start.as_ref()),
    ))
}

async fn requeue(controller: &str, job_id: u32, hold: bool) -> Result<()> {
    let channel = spur_client::auth::connect(controller)
        .await
        .context("failed to connect to spurctld")?;
    let mut client = spur_proto::controller_client(channel);
    let resp = client
        .requeue_job(spur_proto::proto::RequeueJobRequest {
            job_id,
            user: crate::interactive::current_user()?,
            hold,
        })
        .await
        .context("requeue failed")?
        .into_inner();
    let held = if hold { " and held" } else { "" };
    // A single job (or non-array) requeues exactly one record; only an array
    // fan-out reports a count and any skipped tasks.
    if resp.requeued <= 1 && resp.skipped.is_empty() {
        println!("job {} requeued{}", job_id, held);
    } else {
        println!("requeued {} task(s){}", resp.requeued, held);
        for skipped in &resp.skipped {
            eprintln!("scontrol: skipped {}", skipped);
        }
    }
    Ok(())
}

async fn send_job_update(controller: &str, req: spur_proto::proto::UpdateJobRequest) -> Result<()> {
    let hold = req.hold;
    let job_id = req.job_id;
    let channel = spur_client::auth::connect(controller)
        .await
        .context("failed to connect to spurctld")?;
    let mut client = spur_proto::controller_client(channel);

    client.update_job(req).await.context("update failed")?;

    if hold == Some(true) {
        println!("job {} held", job_id);
    } else if hold == Some(false) {
        println!("job {} released", job_id);
    } else {
        println!("job {} updated", job_id);
    }
    Ok(())
}

/// The entity a Slurm-style `scontrol` key=value command targets.
#[derive(Debug, PartialEq, Eq)]
enum ScontrolEntity {
    Partition,
    Reservation,
}

/// Detect the target entity by scanning all params for `PartitionName=` /
/// `ReservationName=`. Slurm key=value syntax is order-independent, so the
/// marker may appear anywhere. A reservation may carry a `PartitionName=`
/// attribute, so `ReservationName=` wins when both are present. Returns `None`
/// when neither is (the caller picks the default, e.g. job/node update).
fn detect_entity(params: &[String]) -> Option<ScontrolEntity> {
    let present = |marker: &str| {
        params.iter().any(|p| {
            p.split_once('=')
                .is_some_and(|(k, _)| k.eq_ignore_ascii_case(marker))
        })
    };
    if present("ReservationName") {
        Some(ScontrolEntity::Reservation)
    } else if present("PartitionName") {
        Some(ScontrolEntity::Partition)
    } else {
        None
    }
}

/// Parse key=value pairs from a Slurm-style `scontrol create` command and
/// dispatch to the appropriate create handler (partition or reservation).
async fn parse_and_create(controller: &str, params: &[String]) -> Result<()> {
    match detect_entity(params) {
        Some(ScontrolEntity::Partition) => parse_and_create_partition(controller, params).await,
        Some(ScontrolEntity::Reservation) => parse_and_create_reservation(controller, params).await,
        None => anyhow::bail!(
            "scontrol create: expected PartitionName=<name> or ReservationName=<name>"
        ),
    }
}

/// The error for a `Key=value` parameter whose value does not parse.
fn invalid_value(key: &str, value: &str) -> anyhow::Error {
    anyhow::anyhow!("invalid value for {key}=: '{value}'")
}

/// Validated inputs for a Slurm-inline `scontrol create PartitionName=...`.
#[derive(Debug)]
struct PartitionCreateParams {
    name: String,
    nodes: String,
    state: String,
    is_default: bool,
    max_time: String,
    default_time: String,
    max_nodes: Option<u32>,
    min_nodes: u32,
    allow_accounts: String,
    allow_groups: String,
    allow_qos: String,
    deny_accounts: String,
    deny_qos: String,
    priority_tier: u32,
    preempt_mode: String,
    preempt_exempt_time: Option<u32>,
    grace_time: Option<u32>,
    qos: String,
    topology: String,
    def_segment_size: Option<u32>,
    exclusive_topo: bool,
    limits: PartitionLimitArgs,
}

/// Parse Slurm key=value pairs into the create_partition inputs, split from the
/// network call so a rejected value is unit-testable without a controller.
///
/// Slurm keys (case-insensitive): PartitionName, Nodes, State, Default,
/// MaxTime, DefaultTime, MaxNodes, MinNodes, AllowAccounts, AllowGroups,
/// AllowQos, DenyAccounts, DenyQos, PriorityTier, PreemptMode, PreemptExemptTime, GraceTime,
/// QOS, Topology.
fn parse_partition_create_params(params: &[String]) -> Result<PartitionCreateParams> {
    let mut parsed = PartitionCreateParams {
        name: String::new(),
        nodes: String::new(),
        state: "UP".to_string(),
        is_default: false,
        max_time: String::new(),
        default_time: String::new(),
        max_nodes: None,
        min_nodes: 1,
        allow_accounts: String::new(),
        allow_groups: String::new(),
        allow_qos: String::new(),
        deny_accounts: String::new(),
        deny_qos: String::new(),
        priority_tier: 1,
        preempt_mode: String::new(),
        preempt_exempt_time: None,
        grace_time: None,
        qos: String::new(),
        topology: String::new(),
        def_segment_size: None,
        exclusive_topo: false,
        limits: PartitionLimitArgs::default(),
    };

    for param in params {
        if let Some((key, value)) = param.split_once('=') {
            match key.to_lowercase().as_str() {
                "partitionname" => parsed.name = value.into(),
                "nodes" => parsed.nodes = value.into(),
                "state" => parsed.state = value.to_uppercase(),
                "default" => parsed.is_default = value.eq_ignore_ascii_case("yes"),
                "maxtime" => parsed.max_time = value.into(),
                "defaulttime" => parsed.default_time = value.into(),
                "maxnodes" => parsed.max_nodes = value.parse().ok(),
                "minnodes" => parsed.min_nodes = value.parse().unwrap_or(1),
                "allowaccounts" => parsed.allow_accounts = value.into(),
                "allowgroups" => parsed.allow_groups = value.into(),
                "allowqos" => parsed.allow_qos = value.into(),
                "denyaccounts" => parsed.deny_accounts = value.into(),
                "denyqos" => parsed.deny_qos = value.into(),
                "prioritytier" | "priorityjobfactor" => {
                    parsed.priority_tier = value.parse().unwrap_or(1)
                }
                "preemptmode" => parsed.preempt_mode = value.to_uppercase(),
                "preemptexempttime" => {
                    parsed.preempt_exempt_time = Some(
                        value
                            .parse::<u32>()
                            .map_err(|_| invalid_value("PreemptExemptTime", value))?,
                    );
                }
                "exclusivetopo" | "exclusive" => {
                    parsed.exclusive_topo = parse_exclusive_topo(key, value)?
                }
                "gracetime" => {
                    parsed.grace_time = Some(
                        value
                            .parse::<u32>()
                            .map_err(|_| invalid_value("GraceTime", value))?,
                    );
                }
                "qos" => parsed.qos = value.into(),
                "topology" => parsed.topology = value.into(),
                "defsegmentsize" => {
                    parsed.def_segment_size = Some(
                        value
                            .parse()
                            .map_err(|_| invalid_value("DefSegmentSize", value))?,
                    )
                }
                "jobdefaults" => {
                    if let Some(size) = job_default_segment_size(value)? {
                        parsed.def_segment_size = Some(size);
                    }
                }
                // silently ignore Slurm-only keys that don't map to spur fields
                "allocnodes" | "hidden" | "rootonly" | "reqresv" | "oversubscribe"
                | "overtimelimit" | "disablerootjobs" | "exclusiveuser" | "lln"
                | "maxcpuspersocket" | "tres" => {}
                other => {
                    if !parsed.limits.parse_key(other, value)? {
                        eprintln!("scontrol create partition: unknown key '{}'", other)
                    }
                }
            }
        }
    }

    if parsed.name.is_empty() {
        anyhow::bail!("scontrol create: PartitionName= is required");
    }
    parsed.limits.drop_redundant_cpu_alias();
    Ok(parsed)
}

async fn parse_and_create_partition(controller: &str, params: &[String]) -> Result<()> {
    let p = parse_partition_create_params(params)?;
    create_partition(
        controller,
        &p.name,
        &p.nodes,
        "",
        &p.state,
        p.is_default,
        &p.max_time,
        &p.default_time,
        p.max_nodes,
        p.min_nodes,
        &p.allow_accounts,
        &p.allow_groups,
        &p.deny_accounts,
        &p.deny_qos,
        &p.allow_qos,
        p.priority_tier,
        &p.preempt_mode,
        p.preempt_exempt_time,
        p.grace_time,
        &p.qos,
        &p.topology,
        p.def_segment_size,
        p.exclusive_topo,
        p.limits,
    )
    .await?;

    Ok(())
}

/// Parsed inputs for a Slurm-inline `scontrol create ReservationName=...`.
#[derive(Debug)]
struct ReservationCreateParams {
    name: String,
    start_time: String,
    duration_minutes: u32,
    nodes: String,
    accounts: String,
    users: String,
    flags: String,
    partition: String,
}

/// Pure parse+validate of Slurm key=value pairs, split from the privileged
/// network call so the required-field and duration rules are unit-testable.
fn parse_reservation_create_params(params: &[String]) -> Result<ReservationCreateParams> {
    let mut name = String::new();
    let mut start_time = "now".to_string();
    let mut duration: Option<String> = None;
    let mut nodes = String::new();
    let mut accounts = String::new();
    let mut users = String::new();
    let mut flags = String::new();
    let mut partition = String::new();

    for param in params {
        if let Some((key, value)) = param.split_once('=') {
            match key.to_lowercase().as_str() {
                "reservationname" => name = value.into(),
                "starttime" => start_time = value.into(),
                "duration" => duration = Some(value.into()),
                "nodes" => nodes = value.into(),
                "accounts" => accounts = value.into(),
                "users" => users = value.into(),
                "flags" => flags = value.into(),
                "partitionname" => partition = value.into(),
                other => eprintln!("scontrol create reservation: unknown key '{}'", other),
            }
        }
    }

    if name.is_empty() {
        anyhow::bail!("scontrol create: ReservationName= is required");
    }

    let duration_minutes = match duration {
        Some(d) => parse_reservation_duration(&d)?,
        None => anyhow::bail!("scontrol create: Duration= is required"),
    };

    Ok(ReservationCreateParams {
        name,
        start_time,
        duration_minutes,
        nodes,
        accounts,
        users,
        flags,
        partition,
    })
}

/// Parse Slurm key=value pairs and call create_reservation.
async fn parse_and_create_reservation(controller: &str, params: &[String]) -> Result<()> {
    crate::privilege::require_privileged("manage reservations")?;

    let p = parse_reservation_create_params(params)?;
    create_reservation(controller, &p).await
}

#[derive(Debug, PartialEq, Eq)]
enum DeleteTarget<'a> {
    Nodes(&'a str),
    Partition(&'a str),
    Reservation(&'a str),
}

fn parse_delete_target(params: &[String]) -> Result<DeleteTarget<'_>> {
    let (key, value) = match params {
        [param] => param
            .split_once('=')
            .context("scontrol delete: expected an entity and target as key=value or key value")?,
        [key, value] => (key.as_str(), value.as_str()),
        _ => bail!(
            "scontrol delete: expected exactly one entity and target as key=value or key value"
        ),
    };
    if value.trim().is_empty() {
        bail!("scontrol delete: {key}= value missing");
    }
    let normalized_key = key.to_ascii_lowercase();
    if normalized_key.len() >= 3 {
        if "nodename".starts_with(&normalized_key) {
            return Ok(DeleteTarget::Nodes(value));
        }
        if "partitionname".starts_with(&normalized_key) {
            return Ok(DeleteTarget::Partition(value));
        }
        if "reservationname".starts_with(&normalized_key) {
            return Ok(DeleteTarget::Reservation(value));
        }
    }
    bail!("scontrol delete: unknown key '{key}'; expected NodeName, PartitionName, or ReservationName (prefixes of at least three characters accepted)")
}

async fn parse_and_delete(controller: &str, params: &[String]) -> Result<()> {
    match parse_delete_target(params)? {
        DeleteTarget::Nodes(pattern) => {
            crate::node::remove_nodes(controller, pattern.to_string(), false, None).await
        }
        DeleteTarget::Partition(name) => delete_partition(controller, name).await,
        DeleteTarget::Reservation(name) => delete_reservation(controller, name).await,
    }
}

/// Parse "key=value" params from `scontrol update` command.
async fn parse_and_update(controller: &str, params: &[String]) -> Result<()> {
    if let Some(ScontrolEntity::Partition) = detect_entity(params) {
        return parse_and_update_partition(controller, params).await;
    }

    match parse_update(params)? {
        UpdateTarget::Nodes {
            pattern,
            state,
            reason,
        } => update_nodes(controller, &pattern, state, reason).await,
        UpdateTarget::Job(mut req) => {
            req.user = crate::interactive::current_user()?;
            send_job_update(controller, req).await
        }
    }
}

/// A job or node `scontrol update`, fully validated before anything is sent.
#[derive(Debug, PartialEq)]
enum UpdateTarget {
    Nodes {
        pattern: String,
        state: Option<i32>,
        reason: Option<String>,
    },
    Job(spur_proto::proto::UpdateJobRequest),
}

/// Like Slurm, one unknown key or malformed value aborts the whole request, so a
/// caller never gets exit 0 for a change that was not made.
fn parse_update(params: &[String]) -> Result<UpdateTarget> {
    let mut job_id: Option<u32> = None;
    let mut req = spur_proto::proto::UpdateJobRequest::default();
    let mut node_name: Option<String> = None;
    let mut node_state: Option<i32> = None;
    let mut node_reason: Option<String> = None;
    let mut first_job_param: Option<&String> = None;
    let mut first_node_only_param: Option<&String> = None;

    for param in params {
        let Some((key, value)) = param.split_once('=') else {
            bail!("scontrol update: invalid input: '{param}'");
        };
        let invalid = || anyhow::anyhow!("scontrol update: {}", invalid_value(key, value));
        let key_lower = key.to_lowercase();
        match key_lower.as_str() {
            "state" | "reason" => first_node_only_param = first_node_only_param.or(Some(param)),
            "nodename" | "node" => {}
            _ => first_job_param = first_job_param.or(Some(param)),
        }
        match key_lower.as_str() {
            "jobid" | "job" => job_id = Some(value.parse().map_err(|_| invalid())?),
            "priority" => req.priority = Some(value.parse().map_err(|_| invalid())?),
            "timelimit" | "time_limit" => {
                if ["unlimited", "infinite"].contains(&value.trim().to_lowercase().as_str()) {
                    bail!(
                        "scontrol update: {key}={value} is not supported; give an explicit limit"
                    );
                }
                let minutes = spur_core::config::parse_time_minutes(value).ok_or_else(invalid)?;
                req.time_limit = Some(prost_types::Duration {
                    seconds: minutes as i64 * 60,
                    nanos: 0,
                });
            }
            "partition" => req.partition = Some(value.into()),
            "account" => req.account = Some(value.into()),
            "comment" => req.comment = Some(value.into()),
            "qos" => req.qos = Some(value.into()),
            "switches" | "segmentsize" => {
                bail!("scontrol update: {key}= cannot be changed after submission")
            }
            "excnodelist" | "excludednodes" => req.exclude = Some(value.into()),
            "nodename" | "node" => node_name = Some(value.into()),
            "state" => node_state = Some(parse_node_state(value)?),
            "reason" => node_reason = Some(value.into()),
            _ => bail!("scontrol update: update of this parameter is not supported: '{param}'"),
        }
    }

    if let Some(pattern) = node_name {
        if let Some(param) = first_job_param {
            bail!("scontrol update: '{param}' cannot be combined with NodeName=");
        }
        return Ok(UpdateTarget::Nodes {
            pattern,
            state: node_state,
            reason: node_reason,
        });
    }

    if let Some(param) = first_node_only_param {
        bail!("scontrol update: '{param}' applies only to NodeName= updates");
    }
    req.job_id = job_id.ok_or_else(|| {
        anyhow::anyhow!("scontrol update: JobId=, NodeName=, or PartitionName= required")
    })?;
    if !job_update_has_changes(&req) {
        bail!(
            "scontrol update: no changes specified for job {}",
            req.job_id
        );
    }
    Ok(UpdateTarget::Job(req))
}

fn job_update_has_changes(req: &spur_proto::proto::UpdateJobRequest) -> bool {
    req.priority.is_some()
        || req.time_limit.is_some()
        || req.partition.is_some()
        || req.account.is_some()
        || req.comment.is_some()
        || req.qos.is_some()
        || req.exclude.is_some()
}

async fn update_nodes(
    controller: &str,
    pattern: &str,
    state: Option<i32>,
    reason: Option<String>,
) -> Result<()> {
    let channel = spur_client::auth::connect(controller)
        .await
        .context("failed to connect to spurctld")?;
    let mut client = spur_proto::controller_client(channel);

    let names = resolve_node_names(&mut client, pattern).await?;
    let mut failed: Vec<String> = Vec::new();
    for name in &names {
        if let Err(e) = update_node(&mut client, name, state, reason.clone()).await {
            eprintln!("error: {name}: {e}");
            failed.push(name.clone());
        }
    }
    if !failed.is_empty() {
        bail!(
            "failed on {} of {} node(s): {}",
            failed.len(),
            names.len(),
            failed.join(", ")
        );
    }
    Ok(())
}

pub(crate) fn is_all_node_pattern(pattern: &str) -> bool {
    pattern.eq_ignore_ascii_case("ALL")
}

/// Resolve a node name pattern to a list of individual node names.
///
/// Supports Slurm-compatible hostlist expressions (`node[1-3]`),
/// comma-separated lists (`node1,node2`), and the `ALL` keyword.
pub(crate) async fn resolve_node_names(
    client: &mut SlurmControllerClient<spur_client::auth::AuthChannel>,
    pattern: &str,
) -> Result<Vec<String>> {
    if is_all_node_pattern(pattern) {
        let resp = client
            .get_nodes(spur_proto::proto::GetNodesRequest {
                nodelist: String::new(),
                ..Default::default()
            })
            .await
            .context("failed to get nodes")?;
        let names: Vec<String> = resp
            .into_inner()
            .nodes
            .into_iter()
            .map(|n| n.name)
            .collect();
        if names.is_empty() {
            bail!("no nodes registered in the cluster");
        }
        return Ok(names);
    }
    spur_core::hostlist::expand(pattern).context("invalid node name pattern")
}

/// Parse a Slurm node state name into its proto representation.
fn parse_node_state(state: &str) -> Result<i32> {
    match state.to_lowercase().as_str() {
        "idle" | "resume" => Ok(spur_proto::proto::NodeState::NodeIdle as i32),
        "drain" => Ok(spur_proto::proto::NodeState::NodeDrain as i32),
        "down" => Ok(spur_proto::proto::NodeState::NodeDown as i32),
        _ => bail!(
            "scontrol: unknown node state '{}'. Valid states: IDLE, RESUME, DRAIN, DOWN",
            state
        ),
    }
}

/// Parse Slurm key=value pairs for `scontrol update PartitionName=...`.
///
/// Slurm keys accepted (all case-insensitive): PartitionName (required),
/// Nodes, State, Default, MaxTime, DefaultTime, MaxNodes, MinNodes,
/// AllowAccounts, AllowGroups, DenyAccounts, DenyQos, AllowQos,
/// PriorityTier, PreemptMode, PreemptExemptTime, GraceTime, ClearGraceTime.
async fn parse_and_update_partition(controller: &str, params: &[String]) -> Result<()> {
    update_partition(controller, partition_update_request(params)?).await
}

fn partition_update_request(
    params: &[String],
) -> Result<spur_proto::proto::UpdatePartitionRequest> {
    let mut name = String::new();
    let mut nodes: Option<String> = None;
    let mut state: Option<String> = None;
    let mut is_default: Option<bool> = None;
    let mut max_time: Option<String> = None;
    let mut default_time: Option<String> = None;
    let mut max_nodes: Option<u32> = None;
    let mut clear_max_nodes = false;
    let mut min_nodes: Option<u32> = None;
    let mut allow_accounts: Option<String> = None;
    let mut allow_groups: Option<String> = None;
    let mut deny_accounts: Option<String> = None;
    let mut deny_qos: Option<String> = None;
    let mut allow_qos: Option<String> = None;
    let mut priority_tier: Option<u32> = None;
    let mut preempt_mode: Option<String> = None;
    let mut preempt_exempt_time: Option<u32> = None;
    let mut clear_preempt_exempt_time = false;
    let mut grace_time: Option<u32> = None;
    let mut clear_grace_time = false;
    let mut qos: Option<String> = None;
    let mut topology: Option<String> = None;
    let mut def_segment_size: Option<u32> = None;
    let mut exclusive_topo: Option<bool> = None;
    let mut limits = PartitionLimitArgs::default();

    for param in params {
        let Some((key, value)) = param.split_once('=') else {
            bail!("scontrol update: invalid input: '{param}'");
        };
        let invalid = || anyhow::anyhow!("scontrol update: {}", invalid_value(key, value));
        match key.to_lowercase().as_str() {
            "partitionname" => name = value.into(),
            "nodes" => nodes = Some(value.into()),
            "state" => state = Some(value.to_uppercase()),
            "default" => is_default = Some(value.eq_ignore_ascii_case("yes")),
            "maxtime" => max_time = Some(value.into()),
            "defaulttime" => default_time = Some(value.into()),
            "maxnodes" => {
                // Last key wins: a later numeric value must undo an earlier clear.
                if value.eq_ignore_ascii_case("UNLIMITED") || value == "0" {
                    clear_max_nodes = true;
                    max_nodes = None;
                } else {
                    max_nodes = Some(value.parse().map_err(|_| invalid())?);
                    clear_max_nodes = false;
                }
            }
            "minnodes" => min_nodes = Some(value.parse().map_err(|_| invalid())?),
            "allowaccounts" => allow_accounts = Some(value.into()),
            "allowgroups" => allow_groups = Some(value.into()),
            "denyaccounts" => deny_accounts = Some(value.into()),
            "denyqos" => deny_qos = Some(value.into()),
            "allowqos" => allow_qos = Some(value.into()),
            "prioritytier" | "priorityjobfactor" => {
                priority_tier = Some(value.parse().map_err(|_| invalid())?)
            }
            "preemptmode" => preempt_mode = Some(value.to_uppercase()),
            "preemptexempttime" => {
                preempt_exempt_time = Some(
                    value
                        .parse::<u32>()
                        .map_err(|_| invalid_value("PreemptExemptTime", value))?,
                );
            }
            "clearpreemptexempttime" => {
                clear_preempt_exempt_time = value.eq_ignore_ascii_case("yes")
                    || value == "1"
                    || value.eq_ignore_ascii_case("true");
            }
            "exclusivetopo" | "exclusive" => {
                exclusive_topo = Some(parse_exclusive_topo(key, value)?)
            }
            "gracetime" => grace_time = Some(value.parse().map_err(|_| invalid())?),
            "cleargracetime" => {
                clear_grace_time = crate::boolean::parse_bool(key, value).map_err(|_| invalid())?
            }
            "qos" => qos = Some(value.into()),
            "topology" => topology = Some(value.into()),
            "defsegmentsize" => def_segment_size = Some(value.parse().map_err(|_| invalid())?),
            "jobdefaults" => {
                if let Some(size) = job_default_segment_size(value)? {
                    def_segment_size = Some(size);
                }
            }
            // silently ignore Slurm-only keys
            "allocnodes" | "hidden" | "rootonly" | "reqresv" | "oversubscribe"
            | "overtimelimit" | "disablerootjobs" | "exclusiveuser" | "lln"
            | "maxcpuspersocket" | "tres" => {}
            other => {
                if !limits.parse_key(other, value)? {
                    bail!("scontrol update: update of this parameter is not supported: '{param}'")
                }
            }
        }
    }

    if name.is_empty() {
        anyhow::bail!("scontrol update: PartitionName= is required");
    }
    if grace_time.is_some() && clear_grace_time {
        bail!("scontrol update: GraceTime= cannot be combined with ClearGraceTime=yes");
    }
    limits.drop_redundant_cpu_alias();

    // An ACL is applied only when its key appeared; an empty value clears it.
    Ok(spur_proto::proto::UpdatePartitionRequest {
        name,
        nodes,
        selector: HashMap::new(), // selector not supported in inline syntax
        set_selector: false,
        state,
        is_default,
        max_time,
        default_time,
        max_nodes_value: max_nodes,
        clear_max_nodes,
        min_nodes,
        set_allow_accounts: allow_accounts.is_some(),
        allow_accounts: allow_accounts.as_deref().map(split_csv).unwrap_or_default(),
        set_allow_groups: allow_groups.is_some(),
        allow_groups: allow_groups.as_deref().map(split_csv).unwrap_or_default(),
        set_deny_accounts: deny_accounts.is_some(),
        deny_accounts: deny_accounts.as_deref().map(split_csv).unwrap_or_default(),
        set_deny_qos: deny_qos.is_some(),
        deny_qos: deny_qos.as_deref().map(split_csv).unwrap_or_default(),
        set_allow_qos: allow_qos.is_some(),
        allow_qos: allow_qos.as_deref().map(split_csv).unwrap_or_default(),
        priority_tier,
        preempt_mode,
        preempt_exempt_time,
        clear_preempt_exempt_time,
        grace_time,
        clear_grace_time,
        set_max_tres_per_node: limits.max_tres_per_node.is_some(),
        max_tres_per_node: limits.max_tres_per_node.unwrap_or_default(),
        max_cpus_per_node: limits.max_cpus_per_node,
        max_mem_per_node: limits.max_mem_per_node,
        max_mem_per_cpu: limits.max_mem_per_cpu,
        def_mem_per_node: limits.def_mem_per_node,
        def_mem_per_cpu: limits.def_mem_per_cpu,
        def_mem_per_gpu: limits.def_mem_per_gpu,
        qos,
        def_cpu_per_gpu: limits.def_cpu_per_gpu,
        topology,
        def_segment_size,
        exclusive_topo,
    })
}

/// `DefSegmentSize` from a Slurm `JobDefaults=key=value,...` list; other job
/// defaults are not partition settings in Spur and stay ignored.
fn job_default_segment_size(value: &str) -> Result<Option<u32>> {
    let mut size = None;
    for pair in value.split(',') {
        if let Some((key, val)) = pair.split_once('=') {
            if key.trim().eq_ignore_ascii_case("DefSegmentSize") {
                size = Some(
                    val.trim()
                        .parse()
                        .map_err(|_| invalid_value("DefSegmentSize", val))?,
                );
            }
        }
    }
    Ok(size)
}

/// `scontrol show partition` lines for resource caps and memory policy, in Slurm-style
/// keys (e.g. `MaxTRESPerNode=cpu=64,mem=131072`, `MaxMemPerNode=UNLIMITED`).
fn partition_limit_lines(part: &spur_proto::proto::PartitionInfo) -> [String; 2] {
    let unlimited = |v: Option<String>| v.unwrap_or_else(|| "UNLIMITED".into());
    let mut caps: Vec<_> = part.max_tres_per_node.iter().collect();
    caps.sort();
    let caps = caps
        .iter()
        .map(|(key, limit)| format!("{key}={limit}"))
        .collect::<Vec<_>>()
        .join(",");
    let caps_line = format!(
        "MaxCPUsPerNode={} MaxTRESPerNode={}",
        unlimited(part.max_cpus_per_node.map(|v| v.to_string())),
        if caps.is_empty() {
            "UNLIMITED".into()
        } else {
            caps
        },
    );
    let def_mem = [
        ("DefMemPerNode", part.def_mem_per_node),
        ("DefMemPerCPU", part.def_mem_per_cpu),
        ("DefMemPerGPU", part.def_mem_per_gpu),
    ]
    .into_iter()
    .find_map(|(name, v)| v.map(|v| format!("{name}={v}")))
    .unwrap_or_else(|| "DefMemPerNode=UNLIMITED".into());
    let def_mem = match part.def_cpu_per_gpu {
        Some(cpg) => format!("{def_mem} DefCpuPerGPU={cpg}"),
        None => def_mem,
    };
    let max_mem = match (part.max_mem_per_cpu, part.max_mem_per_node) {
        (Some(v), _) => format!("MaxMemPerCPU={v}"),
        (None, v) => format!("MaxMemPerNode={}", unlimited(v.map(|v| v.to_string()))),
    };
    [caps_line, format!("{def_mem} {max_mem}")]
}

/// Partition resource caps and memory policy as Slurm-inline keys (memory in MiB). On
/// update, `UNLIMITED` or 0 clears a knob and an empty `MaxTRESPerNode=` clears every cap.
#[derive(Debug, Default, PartialEq)]
struct PartitionLimitArgs {
    max_cpus_per_node: Option<u32>,
    max_tres_per_node: Option<HashMap<String, u64>>,
    max_mem_per_node: Option<u64>,
    max_mem_per_cpu: Option<u64>,
    def_mem_per_node: Option<u64>,
    def_mem_per_cpu: Option<u64>,
    def_mem_per_gpu: Option<u64>,
    def_cpu_per_gpu: Option<u32>,
}

impl PartitionLimitArgs {
    /// Record `key=value` if `key` (lowercased) is a limit key; `Ok(false)`
    /// when it is not one.
    fn parse_key(&mut self, key: &str, value: &str) -> Result<bool> {
        let invalid = || anyhow::anyhow!("invalid value for {key}=: '{value}'");
        let count = |value: &str| -> Result<u64> {
            if value.eq_ignore_ascii_case("UNLIMITED") {
                return Ok(0);
            }
            value.trim().parse().map_err(|_| invalid())
        };
        let field = match key {
            "maxcpuspernode" => {
                let cpus = u32::try_from(count(value)?).map_err(|_| invalid())?;
                self.max_cpus_per_node = Some(cpus);
                return Ok(true);
            }
            "defcpupergpu" => {
                let cpus = u32::try_from(count(value)?).map_err(|_| invalid())?;
                self.def_cpu_per_gpu = Some(cpus);
                return Ok(true);
            }
            "maxtrespernode" => {
                let caps = if value.trim().eq_ignore_ascii_case("UNLIMITED") {
                    HashMap::new()
                } else {
                    parse_tres_caps(value).map_err(|_| invalid())?
                };
                self.max_tres_per_node = Some(caps);
                return Ok(true);
            }
            "maxmempernode" => &mut self.max_mem_per_node,
            "maxmempercpu" => &mut self.max_mem_per_cpu,
            "defmempernode" => &mut self.def_mem_per_node,
            "defmempercpu" => &mut self.def_mem_per_cpu,
            "defmempergpu" => &mut self.def_mem_per_gpu,
            _ => return Ok(false),
        };
        *field = Some(count(value)?);
        Ok(true)
    }

    /// Drop `MaxCPUsPerNode` when the map carries the same `cpu` cap: `show partition`
    /// prints both, and pasting that back must not trip the "set only one" check.
    fn drop_redundant_cpu_alias(&mut self) {
        let cpu_cap = self
            .max_tres_per_node
            .as_ref()
            .and_then(|caps| caps.get(TRES_CPU));
        if let (Some(cpus), Some(&cap)) = (self.max_cpus_per_node, cpu_cap) {
            if u64::from(cpus) == cap {
                self.max_cpus_per_node = None;
            }
        }
    }
}

/// `cpu=64,mem=131072,gres/gpu:a100=2` into a cap map; empty means no caps.
fn parse_tres_caps(value: &str) -> Result<HashMap<String, u64>> {
    value
        .split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .map(|entry| {
            let (key, limit) = entry
                .rsplit_once('=')
                .with_context(|| format!("'{entry}' is not KEY=LIMIT"))?;
            let limit = limit
                .trim()
                .parse()
                .with_context(|| format!("'{entry}' has a non-numeric limit"))?;
            Ok((normalize_tres_key(key.trim()), limit))
        })
        .collect()
}

/// Lowercase the `cpu`/`mem`/`gres/gpu` prefix but keep a GPU type's case, since
/// types match the node's GRES names exactly. Unknown keys pass through for the
/// controller to reject.
fn normalize_tres_key(key: &str) -> String {
    let lower = key.to_ascii_lowercase();
    if [TRES_CPU, TRES_MEM, TRES_GPU].contains(&lower.as_str()) {
        return lower;
    }
    let prefix_len = TRES_GPU.len() + 1;
    match key.get(..prefix_len) {
        Some(prefix) if prefix.eq_ignore_ascii_case(&format!("{TRES_GPU}:")) => {
            typed_gpu_tres_key(&key[prefix_len..])
        }
        _ => key.to_string(),
    }
}

/// Update a node's state via the controller.
async fn update_node(
    client: &mut SlurmControllerClient<spur_client::auth::AuthChannel>,
    name: &str,
    state: Option<i32>,
    reason: Option<String>,
) -> Result<()> {
    client
        .update_node(spur_proto::proto::UpdateNodeRequest {
            name: name.to_string(),
            state,
            reason,
            labels: HashMap::new(),
            remove_labels: Vec::new(),
        })
        .await
        .map_err(|s| anyhow::anyhow!("node update failed: {}", s.message()))?;

    println!("node {} updated", name);
    Ok(())
}

/// Normalize a `scontrol show <entity> <name>` filter: trim surrounding
/// whitespace and treat a blank name as "no filter". Keeping this on the client
/// side means the request field and the not-found decision use the same value,
/// so the CLI and the server (which also trims) never disagree.
fn normalize_show_name(name: Option<&str>) -> Option<&str> {
    name.map(str::trim).filter(|s| !s.is_empty())
}

/// Job-id filter for `scontrol show job [id]`; an empty list requests every job.
fn parse_show_job_ids(name: Option<&str>) -> Result<Vec<u32>> {
    let Some(n) = normalize_show_name(name) else {
        return Ok(Vec::new());
    };
    let id = n
        .parse()
        .map_err(|_| anyhow::anyhow!("Invalid job id specified: {n}"))?;
    Ok(vec![id])
}

/// Split a comma-separated list into trimmed, non-empty entries.
fn split_csv(s: &str) -> Vec<String> {
    s.split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// Parse "KEY=VALUE,KEY2=VALUE2" into a HashMap.
fn parse_selector(s: &str) -> Result<HashMap<String, String>> {
    let mut map = HashMap::new();
    for pair in s.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let (k, v) = pair.split_once('=').context(format!(
            "selector entry '{}' is not in KEY=VALUE format",
            pair
        ))?;
        map.insert(k.to_string(), v.to_string());
    }
    Ok(map)
}

/// Create a partition via the controller.
#[allow(clippy::too_many_arguments)]
async fn create_partition(
    controller: &str,
    name: &str,
    nodes: &str,
    selector: &str,
    state: &str,
    is_default: bool,
    max_time: &str,
    default_time: &str,
    max_nodes: Option<u32>,
    min_nodes: u32,
    allow_accounts: &str,
    allow_groups: &str,
    deny_accounts: &str,
    deny_qos: &str,
    allow_qos: &str,
    priority_tier: u32,
    preempt_mode: &str,
    preempt_exempt_time: Option<u32>,
    grace_time: Option<u32>,
    qos: &str,
    topology: &str,
    def_segment_size: Option<u32>,
    exclusive_topo: bool,
    limits: PartitionLimitArgs,
) -> Result<()> {
    let channel = spur_client::auth::connect(controller)
        .await
        .context("failed to connect to spurctld")?;
    let mut client = spur_proto::controller_client(channel);

    client
        .create_partition(spur_proto::proto::CreatePartitionRequest {
            name: name.to_string(),
            nodes: nodes.to_string(),
            selector: parse_selector(selector)?,
            state: state.to_string(),
            is_default,
            max_time: max_time.to_string(),
            default_time: default_time.to_string(),
            max_nodes,
            min_nodes,
            allow_accounts: split_csv(allow_accounts),
            allow_groups: split_csv(allow_groups),
            deny_accounts: split_csv(deny_accounts),
            deny_qos: split_csv(deny_qos),
            allow_qos: split_csv(allow_qos),
            priority_tier,
            preempt_mode: preempt_mode.to_string(),
            preempt_exempt_time,
            grace_time,
            max_cpus_per_node: limits.max_cpus_per_node,
            max_tres_per_node: limits.max_tres_per_node.unwrap_or_default(),
            max_mem_per_node: limits.max_mem_per_node.filter(|v| *v != 0),
            max_mem_per_cpu: limits.max_mem_per_cpu.filter(|v| *v != 0),
            def_mem_per_node: limits.def_mem_per_node.filter(|v| *v != 0),
            def_mem_per_cpu: limits.def_mem_per_cpu.filter(|v| *v != 0),
            def_mem_per_gpu: limits.def_mem_per_gpu.filter(|v| *v != 0),
            qos: qos.to_string(),
            def_cpu_per_gpu: limits.def_cpu_per_gpu.filter(|v| *v != 0),
            topology: topology.to_string(),
            def_segment_size: def_segment_size.filter(|&size| size > 0),
            exclusive_topo,
        })
        .await
        .context("failed to create partition")?;

    println!("Partition {} created", name);
    Ok(())
}

/// Update a partition via the controller. The request is already the proto
/// struct, so callers assemble it directly rather than threading a long
/// positional field list through this sender.
async fn update_partition(
    controller: &str,
    req: spur_proto::proto::UpdatePartitionRequest,
) -> Result<()> {
    let channel = spur_client::auth::connect(controller)
        .await
        .context("failed to connect to spurctld")?;
    let mut client = spur_proto::controller_client(channel);

    let name = req.name.clone();
    client
        .update_partition(req)
        .await
        .context("failed to update partition")?;

    println!("Partition {} updated", name);
    Ok(())
}

/// Delete a partition via the controller.
async fn delete_partition(controller: &str, name: &str) -> Result<()> {
    let channel = spur_client::auth::connect(controller)
        .await
        .context("failed to connect to spurctld")?;
    let mut client = spur_proto::controller_client(channel);

    client
        .delete_partition(spur_proto::proto::DeletePartitionRequest {
            name: name.to_string(),
        })
        .await
        .context("failed to delete partition")?;

    println!("Partition {} deleted", name);
    Ok(())
}

/// Reload spur.conf and reconcile partition state to match it.
async fn reconfigure(controller: &str) -> Result<()> {
    let channel = spur_client::auth::connect(controller)
        .await
        .context("failed to connect to spurctld")?;
    let mut client = spur_proto::controller_client(channel);

    client.reconfigure(()).await.context("reconfigure failed")?;

    println!(
        "Reconfiguration complete. Live settings are saved for every controller; one that \
         cannot apply them says why in its log. \
         Not every setting is reloadable — see the Reload column in \
         docs/admin-guide/configuration.rst for what needs a controller or spurd restart."
    );
    Ok(())
}

/// Parse a reservation duration into minutes via the shared `--time` grammar
/// (whole minutes, `MM:SS`, `HH:MM:SS`, `days-hours`, `D-HH:MM`, `D-HH:MM:SS`,
/// `90m`); rejects INFINITE.
fn parse_reservation_duration(s: &str) -> Result<u32> {
    spur_core::config::parse_time_minutes(s).ok_or_else(|| {
        anyhow::anyhow!(
            "invalid reservation duration '{s}'; use whole minutes, Slurm time (01:00:00, 30-00:00:00), or suffixed (90m, 1h30m); UNLIMITED/INFINITE not supported"
        )
    })
}

fn reservation_create_request(
    p: &ReservationCreateParams,
    user: String,
) -> spur_proto::proto::CreateReservationRequest {
    spur_proto::proto::CreateReservationRequest {
        name: p.name.clone(),
        start_time: p.start_time.clone(),
        duration_minutes: p.duration_minutes,
        nodes: split_csv(&p.nodes),
        accounts: split_csv(&p.accounts),
        users: split_csv(&p.users),
        flags: split_csv(&p.flags),
        user,
        partition: p.partition.trim().to_string(),
    }
}

/// Create a reservation via the controller.
async fn create_reservation(controller: &str, p: &ReservationCreateParams) -> Result<()> {
    // Privilege is gated by callers; this is the last input guard.
    if p.duration_minutes == 0 {
        bail!("reservation duration must be positive; e.g. --duration=01:00:00 or Duration=30-00:00:00");
    }

    let channel = spur_client::auth::connect(controller)
        .await
        .context("failed to connect to spurctld")?;
    let mut client = spur_proto::controller_client(channel);

    if !p.partition.trim().is_empty() {
        crate::resource_opts::require_controller_capability(
            &mut client,
            spur_core::node::CAP_RESERVATION_PARTITION,
            "the controller does not support PartitionName= on reservations; \
             upgrade spurctld or create the reservation without it",
        )
        .await?;
    }

    client
        .create_reservation(reservation_create_request(
            p,
            crate::interactive::current_user()?,
        ))
        .await
        .context("failed to create reservation")?;

    println!("Reservation {} created", p.name);
    Ok(())
}

/// Delete a reservation via the controller.
async fn delete_reservation(controller: &str, name: &str) -> Result<()> {
    crate::privilege::require_privileged("manage reservations")?;

    let channel = spur_client::auth::connect(controller)
        .await
        .context("failed to connect to spurctld")?;
    let mut client = spur_proto::controller_client(channel);

    client
        .delete_reservation(spur_proto::proto::DeleteReservationRequest {
            name: name.to_string(),
            user: crate::interactive::current_user()?,
        })
        .await
        .context("failed to delete reservation")?;

    println!("Reservation {} deleted", name);
    Ok(())
}

/// Slurm renders unset strings as `(null)` rather than omitting the field, so
/// an operator can tell "not requested" from "not reported".
fn or_null(value: &str) -> &str {
    if value.is_empty() {
        "(null)"
    } else {
        value
    }
}

fn format_limit(d: Option<&prost_types::Duration>) -> String {
    match d {
        Some(d) if d.seconds > 0 => crate::timefmt::format_duration_dhms(d.seconds),
        _ => "UNLIMITED".into(),
    }
}

/// `SuspendedBy=` and `LastRequeue=` for a job someone acted on, else nothing.
fn actor_line(job: &spur_proto::proto::JobInfo) -> Option<String> {
    let mut parts = Vec::new();
    if !job.suspended_by.is_empty() {
        parts.push(format!("SuspendedBy={}", job.suspended_by));
    }
    if !job.last_requeue.is_empty() {
        let by = if job.last_requeue_by.is_empty() {
            String::new()
        } else {
            format!("({})", job.last_requeue_by)
        };
        parts.push(format!("LastRequeue={}{by}", job.last_requeue));
    }
    (!parts.is_empty()).then(|| parts.join(" "))
}

/// Render one reservation for `scontrol show reservation`.
fn format_reservation_detail(res: &spur_proto::proto::ReservationInfo) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    let _ = writeln!(out, "ReservationName={}", res.name);
    let _ = writeln!(out, "   StartTime={}", res.start_time);
    let _ = writeln!(out, "   EndTime={}", res.end_time);
    let _ = writeln!(out, "   Nodes={}", res.nodes);
    let optional = [
        ("PartitionName", &res.partition),
        ("State", &res.state),
        ("Flags", &res.flags),
        ("Accounts", &res.accounts),
        ("Users", &res.users),
        ("Owner", &res.owner),
    ];
    for (key, value) in optional {
        if !value.is_empty() {
            let _ = writeln!(out, "   {key}={value}");
        }
    }
    out.push('\n');
    out
}

/// Render one partition for `scontrol show partition`.
fn format_partition_detail(part: &spur_proto::proto::PartitionInfo) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    let _ = writeln!(
        out,
        "PartitionName={}{}",
        part.name,
        if part.is_default { " Default=YES" } else { "" }
    );
    let _ = writeln!(
        out,
        "   AllowGroups={} AllowAccounts={} AllowQos={}",
        if part.allow_groups.is_empty() {
            "ALL".into()
        } else {
            part.allow_groups.clone()
        },
        if part.allow_accounts.is_empty() {
            "ALL".into()
        } else {
            part.allow_accounts.clone()
        },
        if part.allow_qos.is_empty() {
            "ALL".into()
        } else {
            part.allow_qos.clone()
        },
    );
    if !part.deny_accounts.is_empty() {
        let _ = writeln!(out, "   DenyAccounts={}", part.deny_accounts);
    }
    if !part.deny_qos.is_empty() {
        let _ = writeln!(out, "   DenyQos={}", part.deny_qos);
    }
    let _ = writeln!(
        out,
        "   QoS={}",
        if part.qos.is_empty() {
            "N/A"
        } else {
            &part.qos
        }
    );
    let _ = writeln!(out, "   State={}", part.state.to_uppercase());
    if !part.topology.is_empty() {
        let _ = writeln!(out, "   Topology={}", part.topology);
    }
    if let Some(size) = part.def_segment_size {
        let _ = writeln!(out, "   JobDefaults=DefSegmentSize={size}");
    }
    if part.exclusive_topo {
        let _ = writeln!(out, "   ExclusiveTopo=YES");
    }
    let _ = writeln!(out, "   Nodes={}", part.nodes);
    let _ = writeln!(
        out,
        "   TotalNodes={} TotalCPUs={}",
        part.total_nodes, part.total_cpus
    );
    let _ = writeln!(
        out,
        "   MaxTime={} DefaultTime={}",
        part.max_time
            .as_ref()
            .map(|t| spur_core::config::format_time(Some((t.seconds / 60) as u32)))
            .unwrap_or_else(|| "UNLIMITED".into()),
        part.default_time
            .as_ref()
            .map(|t| spur_core::config::format_time(Some((t.seconds / 60) as u32)))
            .unwrap_or_else(|| "UNLIMITED".into()),
    );
    let _ = writeln!(
        out,
        "   MinNodes={} MaxNodes={}",
        part.min_nodes,
        if part.max_nodes == 0 {
            "UNLIMITED".into()
        } else {
            part.max_nodes.to_string()
        },
    );
    let _ = write!(
        out,
        "   PreemptMode={} PriorityTier={}",
        if part.preempt_mode.is_empty() {
            "NONE"
        } else {
            &part.preempt_mode
        },
        part.priority_tier
    );
    if let Some(t) = part.preempt_exempt_time {
        if t > 0 {
            let _ = write!(out, " PreemptExemptTime={t}");
        }
    }
    if let Some(t) = part.grace_time {
        let _ = write!(out, " GraceTime={t}");
    }
    let _ = writeln!(out);
    for line in partition_limit_lines(part) {
        let _ = writeln!(out, "   {line}");
    }
    let _ = writeln!(out);
    out
}

/// Collapse a multi-line `Key=Value` record onto one line (`scontrol -o`).
fn collapse_record(record: &str) -> String {
    let lines: Vec<&str> = record
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    if lines.is_empty() {
        return String::new();
    }
    format!("{}\n", lines.join(" "))
}

fn render_record(record: String, oneliner: bool) -> String {
    if oneliner {
        collapse_record(&record)
    } else {
        record
    }
}

fn format_job_detail(job: &spur_proto::proto::JobInfo) -> String {
    use std::fmt::Write;
    let mut out = String::new();

    let _ = writeln!(out, "JobId={} JobName={}", job.job_id, job.name);
    if !job.comment.is_empty() {
        let _ = writeln!(out, "   Comment={}", job.comment);
    }
    let mut gpu_bindings: Vec<_> = job.gpu_bindings.iter().collect();
    gpu_bindings.sort_by_key(|(node, _)| *node);
    for (node, binding) in gpu_bindings {
        let ids: Vec<_> = binding
            .gpus
            .iter()
            .map(|g| g.stable_id.to_string())
            .collect();
        let _ = writeln!(
            out,
            "   GpuPropertyNode={} Generation={} StableIds=[{}]",
            node,
            binding.generation,
            ids.join(",")
        );
    }
    let mut bindings: Vec<_> = job.fabric_bindings.iter().collect();
    bindings.sort_by_key(|(node, _)| *node);
    for (node, binding) in bindings {
        if let Some(key) = &binding.key {
            let ids: Vec<_> = binding
                .members
                .iter()
                .filter_map(|member| {
                    member
                        .device
                        .as_ref()
                        .map(|device| device.stable_id.to_string())
                })
                .collect();
            if let Some(revision) = &binding.file_revision {
                let _ = writeln!(out, "   BlockFileRevision={revision}");
            }
            let _ = writeln!(out, "   FabricNode={} Namespace={} PhysicalDomain={} FabricDomain={} Generation={} StableIds=[{}] BindingVersion={}", node, key.namespace, key.physical_domain, key.fabric_domain, binding.inventory_generation, ids.join(","), binding.version);
        }
    }
    let _ = writeln!(out, "   UserId={} Account={}", job.user, job.account);
    let _ = write!(out, "   Partition={} QOS={}", job.partition, job.qos);
    if !job.effective_partition.is_empty() {
        let _ = write!(out, " EffectivePartition={}", job.effective_partition);
    }
    out.push('\n');
    let _ = writeln!(
        out,
        "   JobState={} Reason={} Dependency={}",
        state_name(job.state),
        render_reason(&job.state_reason, job.exit_signal),
        or_null(&job.dependency.join(",")),
    );
    let _ = writeln!(
        out,
        "   Requeue={} Restarts={} BatchFlag={} Exclusive={}",
        job.requeue as u8,
        job.restarts,
        job.batch_flag as u8,
        if job.exclusive_topo {
            "TOPO".to_string()
        } else {
            (job.exclusive as u8).to_string()
        },
    );
    if let Some(line) = actor_line(job) {
        let _ = writeln!(out, "   {line}");
    }
    let _ = writeln!(
        out,
        "   RunTime={} TimeLimit={} TimeMin={}",
        crate::timefmt::format_duration_dhms(job.run_time.as_ref().map_or(0, |d| d.seconds)),
        format_limit(job.time_limit.as_ref()),
        match job.time_min.as_ref() {
            Some(d) if d.seconds > 0 => crate::timefmt::format_duration_dhms(d.seconds),
            _ => "N/A".into(),
        },
    );
    let _ = writeln!(
        out,
        "   SubmitTime={} EligibleTime={} AccrueTime={}",
        format_ts(job.submit_time.as_ref()),
        format_ts(job.eligible_time.as_ref()),
        format_ts(job.accrue_time.as_ref()),
    );
    let _ = writeln!(
        out,
        "   StartTime={} EndTime={} Deadline={}",
        format_ts(crate::jobtime::effective_start(job)),
        format_ts(crate::jobtime::effective_end(job).as_ref()),
        format_ts(job.deadline.as_ref()),
    );
    let _ = writeln!(
        out,
        "   LastSchedEval={}",
        format_ts(job.last_sched_eval.as_ref())
    );
    let _ = writeln!(
        out,
        "   ReqNodeList={} ExcNodeList={}",
        or_null(&job.req_nodelist),
        or_null(&job.exc_nodelist),
    );
    if job.segment_size > 0 {
        let _ = writeln!(out, "   SegmentSize={}", job.segment_size);
    }
    if job.req_switch > 0 {
        let _ = writeln!(
            out,
            "   Switches={}@{}",
            job.req_switch,
            spur_core::config::format_time_seconds(Some(i64::from(job.wait4switch.unwrap_or(0))))
        );
    }
    let _ = write!(out, "   NodeList={}", or_null(&job.nodelist));
    if !job.sched_nodelist.is_empty() {
        let _ = write!(out, " SchedNodeList={}", job.sched_nodelist);
    }
    let _ = writeln!(out);
    if job.batch_flag {
        let placement = if job.resolved_script_placement.is_empty() {
            or_null(&job.script_placement)
        } else {
            &job.resolved_script_placement
        };
        let _ = write!(out, "   ");
        if !job.batch_host.is_empty() {
            let _ = write!(out, "BatchHost={} ", job.batch_host);
        }
        let _ = writeln!(out, "ScriptPlacement={placement}");
    }
    let _ = writeln!(
        out,
        "   NumNodes={} NumTasks={} CPUs/Task={}",
        job.num_nodes, job.num_tasks, job.cpus_per_task
    );
    let _ = writeln!(out, "   ReqTRES={}", or_null(&job.req_tres));
    if job.req_gpus > 0 || !job.req_gpus_detail.is_empty() {
        let detail = if job.req_gpus_detail.is_empty() {
            format!("gpu:{}", job.req_gpus)
        } else {
            job.req_gpus_detail.clone()
        };
        let _ = writeln!(
            out,
            "   {}={} ReqGPUs={}",
            gpu_tres_label(&detail),
            detail,
            job.req_gpus
        );
    }
    // Slurm suffixes the unit only on a real request; an unset floor is bare 0,
    // and a --mem-per-cpu request is labelled MinMemoryCPU, not converted.
    let min_mem = match job.min_memory_node_mb {
        0 => "0".to_string(),
        mb => format!("{mb}M"),
    };
    let mem_label = if job.min_memory_is_per_cpu {
        "MinMemoryCPU"
    } else {
        "MinMemoryNode"
    };
    let _ = writeln!(
        out,
        "   MinCPUsNode={} {mem_label}={}",
        job.min_cpus_node, min_mem
    );
    if let Some(cpg) = job.cpus_per_gpu {
        let _ = writeln!(out, "   CpusPerTres=gpu:{cpg}");
    }
    if !job.mem_per_tres.is_empty() {
        let _ = writeln!(out, "   MemPerTres={}", job.mem_per_tres);
    }
    let _ = writeln!(out, "   Features={}", or_null(&job.features));
    if !job.reservation.is_empty() {
        let _ = writeln!(out, "   Reservation={}", job.reservation);
    }
    if job.array_job_id != 0 {
        let _ = writeln!(
            out,
            "   ArrayJobId={} ArrayTaskId={}",
            job.array_job_id, job.array_task_id
        );
    }
    let _ = writeln!(out, "   WorkDir={}", job.work_dir);
    let _ = write!(
        out,
        "   StdOut={} StdErr={}",
        job.stdout_path, job.stderr_path
    );
    if !job.stdin_path.is_empty() {
        let _ = write!(out, " StdIn={}", job.stdin_path);
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "   Command={}", or_null(&job.command));
    let _ = writeln!(out, "   SubmitLine={}", or_null(&job.submit_line));
    let _ = writeln!(
        out,
        "   ExitCode={} DerivedExitCode={} Priority={}",
        format_exit(job.exit_code, job.exit_signal),
        format_exit(job.derived_exit_code, 0),
        job.priority
    );
    if let Some(usage) = job
        .preemption_usage
        .as_ref()
        .filter(|u| u.used > 0 || u.unused > 0 || u.open > 0)
    {
        let _ = write!(
            out,
            "   PreemptionsUsed={} PreemptionsUnused={} PreemptionsOpen={}",
            usage.used, usage.unused, usage.open
        );
        let causes: Vec<String> = usage
            .unused_by_cause
            .iter()
            .map(|c| format!("{}/{}:{}", c.reason, c.initiator, c.count))
            .collect();
        if !causes.is_empty() {
            let _ = write!(out, " UnusedPreemptionCauses={}", causes.join(","));
        }
        let _ = writeln!(out);
    }
    if let Some(line) = preemption_line(job) {
        let _ = writeln!(out, "{line}");
    }
    if let Some(info) = &job.k8s {
        let _ = writeln!(out, "{}", k8s_cluster_line(info));
    }
    let _ = writeln!(out);
    out
}

fn k8s_cluster_line(info: &spur_proto::proto::K8sClusterInfo) -> String {
    format!(
        "   K8sCluster={} K8sDistro={} K8sPhase={} K8sControlPlane={} K8sApi={}",
        info.name,
        info.distro,
        or_null(&info.phase),
        or_null(&info.control_plane_nodes.join(",")),
        or_null(&info.api_endpoint),
    )
}

/// Shown for a preempted job, and for one still inside its preemption grace,
/// where only the signal time is known: `PreemptTime` is when the warning went
/// out, and `EndTime` carries the deadline.
fn preemption_line(job: &spur_proto::proto::JobInfo) -> Option<String> {
    let preempt_time = job
        .preempt_time
        .as_ref()
        .map(|t| format!("PreemptTime={}", format_ts(Some(t))));
    if job.preempted_by == 0 && job.preempt_mode.is_empty() {
        return preempt_time.map(|t| format!("   {t}"));
    }
    let or_na = |s: &str| {
        if s.is_empty() {
            "N/A".to_string()
        } else {
            s.to_string()
        }
    };
    let preempted_by = if job.preempted_by == 0 {
        "N/A".to_string()
    } else {
        job.preempted_by.to_string()
    };
    let mut line = format!(
        "   PreemptedBy={preempted_by} PreemptMode={} PreemptQOS={}",
        or_na(&job.preempt_mode),
        or_na(&job.preempt_qos),
    );
    if let Some(t) = preempt_time {
        line.push(' ');
        line.push_str(&t);
    }
    Some(line)
}

fn gpu_tres_label(detail: &str) -> &'static str {
    if detail.ends_with("/node") {
        "TresPerNode"
    } else if detail.ends_with("/task") {
        "TresPerTask"
    } else {
        "TresPerJob"
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn job_detail_omits_zero_preemption_counts_and_prints_nonzero_causes() {
        let mut job = spur_proto::proto::JobInfo::default();
        assert!(!format_job_detail(&job).contains("PreemptionsUsed="));
        job.preemption_usage = Some(Default::default());
        assert!(!format_job_detail(&job).contains("PreemptionsUsed="));
        job.preemption_usage = Some(spur_proto::proto::PreemptionUsage {
            used: 2,
            unused: 3,
            open: 3,
            unused_by_cause: vec![
                spur_proto::proto::UnusedPreemptionCount {
                    reason: "cancelled".into(),
                    initiator: "user".into(),
                    count: 1,
                },
                spur_proto::proto::UnusedPreemptionCount {
                    reason: "launch_failed".into(),
                    initiator: "system".into(),
                    count: 2,
                },
            ],
        });
        assert!(format_job_detail(&job).contains(
            "   PreemptionsUsed=2 PreemptionsUnused=3 PreemptionsOpen=3 \
             UnusedPreemptionCauses=cancelled/user:1,launch_failed/system:2\n"
        ));
    }

    #[test]
    fn gpu_topology_detail_exposes_membership_and_incomplete_observations() {
        use spur_proto::proto::*;
        let gpu = Device {
            gres_name: "gpu".into(),
            stable_id: 128,
            topology: Some(DeviceTopology {
                pci_bdf: Some("0001:04:00.0".into()),
                vram_bytes: Some(309_237_645_312),
                fabric: Some(FabricObservation {
                    source: "amd-ualink".into(),
                    status: ObservationStatus::ObservationIncomplete as i32,
                    physical_domain_id: Some("synthetic-pod".into()),
                    active_endpoints: vec!["60".into(), "61".into()],
                    issues: vec![ObservationIssue {
                        field: "vpod_id".into(),
                        kind: ObservationIssueKind::ObservationIssueMissing as i32,
                    }],
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let detail = super::format_gpu_topology(&gpu, None);
        assert!(detail.contains("PCI=0001:04:00.0"));
        assert!(detail.contains("NUMA=unknown VRAMBytes=309237645312"));
        assert!(detail
            .contains("Observation=incomplete PhysicalDomain=synthetic-pod FabricDomain=unknown"));
        assert!(detail.contains("ActiveEndpoints=[60,61]"));
        assert!(detail.contains("ObservationIssues=vpod_id:missing"));
        assert!(super::format_gpu_topology(&Device::default(), None).is_empty());
    }

    use super::*;

    #[test]
    fn partition_exclusive_topology_accepts_both_slurm_spellings() {
        for (key, enabled) in [
            ("ExclusiveTopo=yes", true),
            ("Exclusive=TOPO", true),
            ("ExclusiveTopo=NO", false),
            ("Exclusive=no", false),
        ] {
            let params: Vec<String> = vec!["PartitionName=rack".into(), key.into()];
            let created = parse_partition_create_params(&params).unwrap();
            assert_eq!(created.exclusive_topo, enabled, "{key}");
            let updated = partition_update_request(&params).unwrap();
            assert_eq!(updated.exclusive_topo, Some(enabled), "{key}");
        }
        assert_eq!(
            partition_update_request(&p(&["PartitionName=rack"]))
                .unwrap()
                .exclusive_topo,
            None
        );
        let error =
            parse_partition_create_params(&p(&["PartitionName=rack", "ExclusiveTopo=maybe"]))
                .unwrap_err();
        assert!(error
            .to_string()
            .contains("invalid value for ExclusiveTopo="));
        let error = parse_partition_create_params(&p(&["PartitionName=rack", "Exclusive=USER"]))
            .unwrap_err();
        assert!(error.to_string().contains("not supported"));
        let shown = format_partition_detail(&spur_proto::proto::PartitionInfo {
            name: "rack".into(),
            exclusive_topo: true,
            ..Default::default()
        });
        assert!(shown.contains("   ExclusiveTopo=YES\n"), "{shown}");
        let job = format_job_detail(&spur_proto::proto::JobInfo {
            job_id: 1,
            exclusive: true,
            exclusive_topo: true,
            ..Default::default()
        });
        assert!(job.contains(" Exclusive=TOPO\n"), "{job}");
    }

    #[test]
    fn scontrol_show_job_prints_preempt_time_during_grace() {
        let job = spur_proto::proto::JobInfo {
            preempt_time: Some(prost_types::Timestamp {
                seconds: 1_700_000_000,
                nanos: 0,
            }),
            end_time: Some(prost_types::Timestamp {
                seconds: 1_700_000_060,
                nanos: 0,
            }),
            ..Default::default()
        };
        let out = format_job_detail(&job);
        let preempt_time = format!("   PreemptTime={}", format_ts(job.preempt_time.as_ref()));
        assert!(
            out.lines().any(|line| line == preempt_time),
            "the grace line carries the deadline alone: {out}"
        );
        assert!(!out.contains("PreemptedBy"), "{out}");
        let end_time = format!("EndTime={}", format_ts(job.end_time.as_ref()));
        assert!(out.contains(&end_time), "{out}");
    }

    #[test]
    fn scontrol_show_job_prints_no_preempt_time_without_a_grace() {
        let plain = format_job_detail(&spur_proto::proto::JobInfo::default());
        assert!(!plain.contains("PreemptTime"), "{plain}");

        let preempted = format_job_detail(&spur_proto::proto::JobInfo {
            preempted_by: 9,
            preempt_mode: "Requeue".into(),
            ..Default::default()
        });
        assert!(
            preempted.contains("PreemptedBy=9 PreemptMode=Requeue"),
            "{preempted}"
        );
        assert!(!preempted.contains("PreemptTime"), "{preempted}");
    }

    #[test]
    fn show_job_names_who_suspended_or_requeued_it() {
        let job = spur_proto::proto::JobInfo {
            suspended_by: "alice".into(),
            last_requeue: "Admin".into(),
            last_requeue_by: "ops".into(),
            ..Default::default()
        };
        assert_eq!(
            actor_line(&job).as_deref(),
            Some("SuspendedBy=alice LastRequeue=Admin(ops)")
        );
        let failure = spur_proto::proto::JobInfo {
            last_requeue: "Failure".into(),
            ..Default::default()
        };
        assert_eq!(actor_line(&failure).as_deref(), Some("LastRequeue=Failure"));
        assert_eq!(actor_line(&spur_proto::proto::JobInfo::default()), None);
    }

    fn pending_pinned_job() -> spur_proto::proto::JobInfo {
        spur_proto::proto::JobInfo {
            job_id: 71860,
            name: "probe".into(),
            state: spur_proto::proto::JobState::JobPending as i32,
            state_reason: "Resources".into(),
            req_nodelist: "node[1-2]".into(),
            exc_nodelist: "node9".into(),
            features: "mi300x".into(),
            submit_line: "sbatch -w 'node[1-2]' job.sh".into(),
            req_tres: "cpu=16,node=2,gres/gpu=8".into(),
            min_cpus_node: 8,
            min_memory_node_mb: 16000,
            dependency: vec!["afterok:5".into()],
            ..Default::default()
        }
    }

    #[test]
    fn job_detail_shows_where_a_batch_script_runs() {
        use spur_proto::proto::JobInfo;

        let requested = JobInfo {
            batch_flag: true,
            script_placement: "batch-host".into(),
            ..Default::default()
        };
        let out = format_job_detail(&requested);
        assert!(out.contains("\n   ScriptPlacement=batch-host\n"), "{out}");
        assert!(!out.contains("BatchHost="), "not placed yet: {out}");

        let unset = JobInfo {
            batch_flag: true,
            ..Default::default()
        };
        assert!(format_job_detail(&unset).contains("ScriptPlacement=(null)"));

        let placed = JobInfo {
            batch_flag: true,
            batch_host: "node001".into(),
            script_placement: "auto".into(),
            resolved_script_placement: "all-nodes".into(),
            ..Default::default()
        };
        let out = format_job_detail(&placed);
        assert!(
            out.contains("\n   BatchHost=node001 ScriptPlacement=all-nodes\n"),
            "the resolved placement replaces the request once placed: {out}"
        );

        assert!(!format_job_detail(&JobInfo::default()).contains("ScriptPlacement"));
    }

    #[test]
    fn job_detail_shows_the_requested_and_excluded_node_lists() {
        let out = format_job_detail(&pending_pinned_job());
        assert!(
            out.contains("ReqNodeList=node[1-2] ExcNodeList=node9"),
            "{out}"
        );
        // Allocated list is empty while pending; it must not be confused with
        // the requested one.
        assert!(out.contains("NodeList=(null)"), "{out}");
    }

    #[test]
    fn job_detail_shows_submit_line_and_constraints() {
        let out = format_job_detail(&pending_pinned_job());
        assert!(
            out.contains("SubmitLine=sbatch -w 'node[1-2]' job.sh"),
            "{out}"
        );
        assert!(out.contains("Features=mi300x"), "{out}");
        assert!(out.contains("Dependency=afterok:5"), "{out}");
        assert!(out.contains("ReqTRES=cpu=16,node=2,gres/gpu=8"), "{out}");
        assert!(out.contains("MinCPUsNode=8 MinMemoryNode=16000M"), "{out}");
        // Slurm prints a bare 0 when no per-node floor was requested.
        let unset = format_job_detail(&spur_proto::proto::JobInfo::default());
        assert!(unset.contains("MinMemoryNode=0\n"), "{unset}");
    }

    #[test]
    fn job_detail_shows_the_effective_partition_only_once_chosen() {
        let mut job = spur_proto::proto::JobInfo {
            partition: "cpu,wide".into(),
            qos: "normal".into(),
            ..Default::default()
        };
        // Messages name the expected line rather than echoing the whole job
        // detail, which carries job identity fields.
        let pending = format_job_detail(&job);
        let requested_only = "   Partition=cpu,wide QOS=normal\n";
        assert!(
            pending.contains(requested_only),
            "missing {requested_only:?}"
        );
        assert!(
            !pending.contains("EffectivePartition"),
            "EffectivePartition shown before a partition was chosen"
        );

        job.effective_partition = "wide".into();
        let running = format_job_detail(&job);
        let chosen = "   Partition=cpu,wide QOS=normal EffectivePartition=wide\n";
        assert!(running.contains(chosen), "missing {chosen:?}");
    }

    #[test]
    fn job_detail_shows_the_binding_version_for_native_and_file_bindings() {
        use spur_proto::proto::{FabricBinding, FabricBlockKey};
        let mut job = spur_proto::proto::JobInfo::default();
        for (node, version, revision) in [("n1", 1, None), ("n2", 2, Some("ab".repeat(32)))] {
            job.fabric_bindings.insert(
                node.into(),
                FabricBinding {
                    version,
                    key: Some(FabricBlockKey::default()),
                    file_revision: revision,
                    ..Default::default()
                },
            );
        }
        let out = format_job_detail(&job);
        assert!(
            out.lines()
                .any(|line| line.starts_with("   FabricNode=n1 ")
                    && line.ends_with(" BindingVersion=1")),
            "native binding must include BindingVersion=1 on its node's line"
        );
        assert!(
            out.lines()
                .any(|line| line.starts_with("   FabricNode=n2 ")
                    && line.ends_with(" BindingVersion=2")),
            "file binding must include BindingVersion=2 on its node's line"
        );
        assert_eq!(
            out.matches("BlockFileRevision=").count(),
            1,
            "only the file binding should include a block file revision"
        );
    }

    #[test]
    fn job_detail_renders_null_for_unrequested_placement_fields() {
        let out = format_job_detail(&spur_proto::proto::JobInfo::default());
        // Printing the field as (null) is the point: absence of the line is
        // indistinguishable from an unsupported build.
        assert!(
            out.contains("ReqNodeList=(null) ExcNodeList=(null)"),
            "{out}"
        );
        assert!(out.contains("SubmitLine=(null)"), "{out}");
        assert!(out.contains("Features=(null)"), "{out}");
    }

    #[test]
    fn job_detail_reports_last_sched_eval_and_accrual_times() {
        let mut job = pending_pinned_job();
        job.submit_time = Some(prost_types::Timestamp {
            seconds: 1_756_281_787,
            nanos: 0,
        });
        job.eligible_time = job.submit_time;
        job.accrue_time = job.submit_time;
        assert!(
            format_job_detail(&job).contains("LastSchedEval=N/A"),
            "unevaluated job must say so, not omit the field"
        );

        job.last_sched_eval = Some(prost_types::Timestamp {
            seconds: 1_756_281_999,
            nanos: 0,
        });
        let out = format_job_detail(&job);
        assert!(out.contains("LastSchedEval=2025-08-27T08:06:39"), "{out}");
        assert!(
            out.contains("EligibleTime=2025-08-27T08:03:07 AccrueTime=2025-08-27T08:03:07"),
            "{out}"
        );
    }

    #[test]
    fn job_detail_reports_the_projected_start_of_a_held_future_slot() {
        let mut job = pending_pinned_job();
        job.planned_start_time = Some(prost_types::Timestamp {
            seconds: 1_756_281_787,
            nanos: 0,
        });
        job.sched_nodelist = "node[1-2]".into();

        let out = format_job_detail(&job);
        assert!(out.contains("StartTime=2025-08-27T08:03:07"), "{out}");
        assert!(
            out.contains("NodeList=(null) SchedNodeList=node[1-2]"),
            "the allocated list stays empty; the planned one answers 'which nodes': {out}"
        );
    }

    #[test]
    fn job_detail_prefers_the_actual_start_over_the_projection() {
        let mut job = pending_pinned_job();
        job.start_time = Some(prost_types::Timestamp {
            seconds: 1_756_281_787,
            nanos: 0,
        });
        job.planned_start_time = Some(prost_types::Timestamp {
            seconds: 1_900_000_000,
            nanos: 0,
        });
        assert!(
            format_job_detail(&job).contains("StartTime=2025-08-27T08:03:07"),
            "a started job must not display a stale projection"
        );
    }

    #[test]
    fn job_detail_omits_sched_nodelist_when_no_slot_is_held() {
        let out = format_job_detail(&pending_pinned_job());
        assert!(out.contains("NodeList=(null)\n"), "{out}");
        assert!(!out.contains("SchedNodeList"), "{out}");
    }

    #[test]
    fn job_detail_keeps_the_time_limit_and_exit_summary() {
        let mut job = pending_pinned_job();
        job.time_limit = Some(prost_types::Duration {
            seconds: 300,
            nanos: 0,
        });
        job.priority = 11000;
        let out = format_job_detail(&job);
        assert!(out.contains("TimeLimit=00:05:00"), "{out}");
        assert!(out.contains("RunTime=00:00:00"), "{out}");
        assert!(
            out.contains("ExitCode=0:0 DerivedExitCode=0:0 Priority=11000"),
            "{out}"
        );
    }

    #[test]
    fn job_detail_labels_a_mem_per_cpu_request_the_way_slurm_does() {
        let mut job = pending_pinned_job();
        job.min_memory_node_mb = 1000;
        job.min_memory_is_per_cpu = true;
        let out = format_job_detail(&job);
        assert!(out.contains("MinMemoryCPU=1000M"), "{out}");
        assert!(!out.contains("MinMemoryNode"), "{out}");
    }

    #[test]
    fn job_detail_shows_memory_per_gpu_as_mem_per_tres() {
        let mut job = pending_pinned_job();
        job.min_memory_node_mb = 0;
        job.mem_per_tres = "gpu:8192".into();
        let out = format_job_detail(&job);
        let per_gpu = "MinMemoryNode=0\n   MemPerTres=gpu:8192\n";
        assert!(out.contains(per_gpu), "missing {per_gpu:?}");
        assert!(!format_job_detail(&pending_pinned_job()).contains("MemPerTres"));
    }

    #[test]
    fn job_detail_shows_cpus_per_gpu_as_cpus_per_tres_before_mem_per_tres() {
        let mut job = pending_pinned_job();
        job.cpus_per_gpu = Some(8);
        job.mem_per_tres = "gpu:8192".into();
        let out = format_job_detail(&job);
        let lines = "CpusPerTres=gpu:8\n   MemPerTres=gpu:8192\n";
        assert!(out.contains(lines), "missing {lines:?}: {out}");
        assert!(!format_job_detail(&pending_pinned_job()).contains("CpusPerTres"));
    }

    #[test]
    fn job_detail_reports_unlimited_when_no_time_limit_is_set() {
        let out = format_job_detail(&pending_pinned_job());
        assert!(out.contains("TimeLimit=UNLIMITED"), "{out}");
    }

    #[test]
    fn config_reports_cluster_name_from_ping() {
        let ping = spur_proto::proto::PingResponse {
            cluster_name: "prod-west".into(),
            version: "9.9.9".into(),
            ..Default::default()
        };
        let out = format_config("http://ctld:6817", &ping);
        assert!(out.contains("ClusterName=prod-west"), "{out}");
        assert!(!out.contains("ClusterName=spur"), "{out}");
        assert!(out.contains("SlurmctldAddr=http://ctld:6817"), "{out}");
        assert!(out.contains("Version=9.9.9"), "{out}");
    }

    #[test]
    fn config_reports_the_controllers_inactive_limit() {
        let ping = |limit| spur_proto::proto::PingResponse {
            inactive_limit_secs: limit,
            ..Default::default()
        };
        let out = format_config("http://ctld:6817", &ping(Some(300)));
        assert!(out.contains("InactiveLimit=300\n"), "{out}");
        let off = format_config("http://ctld:6817", &ping(Some(0)));
        assert!(off.contains("InactiveLimit=0\n"), "{off}");
        // An older controller does not report it; say nothing rather than 0.
        let legacy = format_config("http://ctld:6817", &ping(None));
        assert!(!legacy.contains("InactiveLimit"), "{legacy}");
    }

    #[test]
    fn config_reports_the_controllers_kill_waits() {
        let ping = spur_proto::proto::PingResponse {
            kill_wait_secs: Some(5),
            timeout_kill_wait_secs: Some(30),
            ..Default::default()
        };
        let out = format_config("http://ctld:6817", &ping);
        assert!(out.contains("KillWait=5\n"), "{out}");
        assert!(out.contains("TimeoutKillWait=30\n"), "{out}");
    }

    #[test]
    fn config_omits_kill_waits_an_older_controller_does_not_report() {
        let legacy = format_config(
            "http://ctld:6817",
            &spur_proto::proto::PingResponse::default(),
        );
        assert!(!legacy.contains("KillWait"), "{legacy}");
    }

    #[test]
    fn gpu_tres_label_per_node() {
        assert_eq!(gpu_tres_label("gpu:4/node"), "TresPerNode");
        assert_eq!(gpu_tres_label("gpu:mi300x:2/node"), "TresPerNode");
    }

    fn assoc_mgr_record() -> spur_proto::proto::AssocMgrRecord {
        use spur_core::accounting::INFINITE;
        spur_proto::proto::AssocMgrRecord {
            scope: "highprio".into(),
            grp_running_jobs: 9,
            grp_submitted_jobs: 11,
            grp_running_tres: "cpu=36,node=9".into(),
            grp_tres: "node=16".into(),
            grp_submit_jobs: INFINITE,
            max_wall_minutes: 60,
            max_tres_per_job: "cpu=8".into(),
            max_submit_jobs_per_account: INFINITE,
            grp_wall_minutes: INFINITE,
            grp_wall_consumed_minutes: INFINITE,
            scope_caps: Some(spur_proto::proto::AssocMgrCaps {
                max_jobs: 2,
                max_submit_jobs: INFINITE,
                max_tres: "node=4".into(),
            }),
            users: vec![spur_proto::proto::AssocMgrUserRecord {
                user: "alice".into(),
                running_jobs: 6,
                submitted_jobs: 7,
                running_tres: "cpu=24,node=6".into(),
                max_jobs: 2,
                max_submit_jobs: INFINITE,
                max_tres: "node=4".into(),
                max_tres_per_job: "cpu=8".into(),
                over_limit: vec!["MaxJobsPU".into(), "MaxTRESPU".into()],
            }],
            over_limit: Vec::new(),
        }
    }

    #[test]
    fn assoc_mgr_renders_caps_beside_what_is_consumed() {
        // Slurm's assoc_mgr shape: cap(consumed) in one field, N for no cap. Real
        // scripts parse this, so the layout is a contract.
        let out = render_assoc_mgr(QOS_SECTION, &[assoc_mgr_record()]);
        assert!(out.starts_with("QOS Records\n"));
        assert!(out.contains(
            "QOS=highprio MaxWall=01:00:00 MaxTRESPJ=cpu=8 MaxJobsPU=2 MaxSubmitJobsPU=N MaxTRESPU=node=4 MaxSubmitJobsPA=N\n"
        ));
        assert!(out.contains(
            "   GrpJobs=N(9) GrpSubmitJobs=N(11) GrpTRES=cpu=N(36),node=16(9) GrpWall=N(N)\n"
        ));
        // cpu appears with no cap because the user is holding some: a dimension
        // shows up when either the cap or the usage has something to say.
        assert!(out.contains(
            "   User=alice MaxJobsPU=2(6) MaxSubmitJobsPU=N(7) MaxTRESPU=cpu=N(24),node=4(6) OverLimit=MaxJobsPU,MaxTRESPU\n"
        ));
    }

    #[test]
    fn assoc_mgr_association_section_drops_the_per_user_suffix() {
        // An association's caps are its own, not per-user ones, so the PU suffix
        // would misname them, and it defines no scope-wide user caps at all.
        let mut record = spur_proto::proto::AssocMgrRecord {
            scope_caps: None,
            ..assoc_mgr_record()
        };
        // The controller names a breach for the hierarchy it came from.
        record.users[0].over_limit = vec!["MaxJobs".into()];
        let out = render_assoc_mgr(ASSOC_SECTION, &[record]);
        assert!(out.contains("Account=highprio MaxWall=01:00:00\n"));
        assert!(!out.contains("MaxJobsPU"));
        assert!(!out.contains("MaxSubmitJobsPA"));
        assert!(!out.contains("GrpWall"));
        assert!(out.contains(
            "   User=alice MaxJobs=2(6) MaxSubmitJobs=N(7) MaxTRES=cpu=N(24),node=4(6) MaxTRESPJ=cpu=8 OverLimit=MaxJobs\n"
        ));
    }

    #[test]
    fn assoc_mgr_reports_an_idle_scope_with_its_caps_and_no_users() {
        // Why scopes come from the definitions and not only from the queue: a cap on
        // a QOS nobody is using is exactly where a misconfiguration hides.
        let record = spur_proto::proto::AssocMgrRecord {
            grp_running_jobs: 0,
            grp_submitted_jobs: 0,
            grp_running_tres: String::new(),
            users: Vec::new(),
            ..assoc_mgr_record()
        };
        let out = render_assoc_mgr(QOS_SECTION, &[record]);
        assert!(out.contains("MaxJobsPU=2 MaxSubmitJobsPU=N MaxTRESPU=node=4 MaxSubmitJobsPA=N\n"));
        assert!(
            out.contains("   GrpJobs=N(0) GrpSubmitJobs=N(0) GrpTRES=node=16(0) GrpWall=N(N)\n")
        );
        assert!(!out.contains("User="));
    }

    #[test]
    fn assoc_mgr_omits_the_over_limit_line_when_within_every_cap() {
        // Absence is the signal that everything is in bounds; an empty OverLimit= on
        // every compliant record would bury the ones that matter.
        let mut record = assoc_mgr_record();
        record.users[0].over_limit.clear();
        let out = render_assoc_mgr(QOS_SECTION, &[record]);
        assert!(!out.contains("OverLimit"));
    }

    #[test]
    fn assoc_mgr_reports_a_scope_wide_breach_on_the_scope_line() {
        // Group caps belong to the scope, so a group breach is reported there and
        // not attributed to whichever user happens to be listed first.
        let record = spur_proto::proto::AssocMgrRecord {
            over_limit: vec!["GrpTRES".into()],
            ..assoc_mgr_record()
        };
        let out = render_assoc_mgr(QOS_SECTION, &[record]);
        assert!(out.contains("GrpTRES=cpu=N(36),node=16(9) GrpWall=N(N) OverLimit=GrpTRES\n"));
    }

    #[test]
    fn assoc_mgr_marks_an_empty_section_rather_than_printing_a_bare_header() {
        let out = render_assoc_mgr(QOS_SECTION, &[]);
        assert_eq!(out, "QOS Records\n   (none)\n\n");
    }

    #[test]
    fn assoc_mgr_renders_a_zero_cap_as_zero() {
        // A zero cap blocks every job it governs, so it must not read as N.
        let mut record = assoc_mgr_record();
        record.users[0].max_jobs = 0;
        let out = render_assoc_mgr(QOS_SECTION, &[record]);
        assert!(out.contains("User=alice MaxJobsPU=0(6)"));
    }

    #[test]
    fn tres_limit_consumed_covers_dimensions_from_either_side() {
        // A capped dimension with nothing in use, and a used dimension with no cap,
        // both have to appear: either alone is something an operator needs to see.
        assert_eq!(
            tres_limit_consumed("node=8", "cpu=12"),
            "cpu=N(12),node=8(0)"
        );
        assert_eq!(tres_limit_consumed("", ""), "");
    }

    #[test]
    fn assoc_mgr_renders_n_for_an_unset_per_user_tres_cap() {
        // MaxTRESPU must read `N` like its count siblings, not an empty field a
        // parser splitting on `=` would see as missing.
        let mut record = assoc_mgr_record();
        record.scope_caps.as_mut().unwrap().max_tres = String::new();
        let out = render_assoc_mgr(QOS_SECTION, &[record]);
        assert!(out.contains("MaxJobsPU=2 MaxSubmitJobsPU=N MaxTRESPU=N MaxSubmitJobsPA=N\n"));
    }

    #[test]
    fn assoc_mgr_renders_the_qos_only_caps_with_values() {
        let mut record = assoc_mgr_record();
        record.max_tres_per_job = "cpu=8,node=2".into();
        record.max_submit_jobs_per_account = 40;
        record.grp_wall_minutes = 600;
        record.grp_wall_consumed_minutes = 360;
        let out = render_assoc_mgr(QOS_SECTION, &[record]);
        assert!(out.contains(
            "QOS=highprio MaxWall=01:00:00 MaxTRESPJ=cpu=8,node=2 MaxJobsPU=2 MaxSubmitJobsPU=N MaxTRESPU=node=4 MaxSubmitJobsPA=40\n"
        ));
        assert!(out.contains("GrpWall=10:00:00(06:00:00)\n"));
    }

    #[test]
    fn assoc_mgr_renders_n_for_unset_per_job_tres_and_unread_grp_wall() {
        let mut record = assoc_mgr_record();
        record.max_tres_per_job = String::new();
        record.grp_wall_minutes = 600;
        record.grp_wall_consumed_minutes = spur_core::accounting::INFINITE;
        let out = render_assoc_mgr(QOS_SECTION, &[record]);
        assert!(out.contains("QOS=highprio MaxWall=01:00:00 MaxTRESPJ=N "));
        assert!(out.contains("GrpWall=10:00:00(N)\n"));
    }

    #[test]
    fn assoc_mgr_reports_a_spent_grp_wall_budget_on_the_scope_line() {
        let record = spur_proto::proto::AssocMgrRecord {
            grp_wall_minutes: 600,
            grp_wall_consumed_minutes: 600,
            over_limit: vec!["GrpWall".into()],
            ..assoc_mgr_record()
        };
        let out = render_assoc_mgr(QOS_SECTION, &[record]);
        assert!(out.contains("GrpWall=10:00:00(10:00:00) OverLimit=GrpWall\n"));
    }

    #[test]
    fn assoc_mgr_user_filter_reads_users_prefix_and_bare_name() {
        assert_eq!(assoc_mgr_user_filter(None).unwrap(), "");
        assert_eq!(assoc_mgr_user_filter(Some("alice")).unwrap(), "alice");
        assert_eq!(assoc_mgr_user_filter(Some("users=alice")).unwrap(), "alice");
        // An empty `users=` clears the filter, same as passing nothing.
        assert_eq!(assoc_mgr_user_filter(Some("users=")).unwrap(), "");
    }

    #[test]
    fn assoc_mgr_user_filter_rejects_a_non_users_selector() {
        // A wrong flag must error, not silently filter for a user literally named
        // `qos=highprio` and print an empty result.
        let err = assoc_mgr_user_filter(Some("qos=highprio")).unwrap_err();
        assert!(err.to_string().contains("qos="), "got: {err}");
        assert!(assoc_mgr_user_filter(Some("accounts=eng")).is_err());
    }

    #[test]
    fn limits_readable_banner_prints_only_when_caps_are_incomplete() {
        assert!(limits_readable_banner(true).is_none());
        let banner = limits_readable_banner(false).expect("banner when not readable");
        assert!(banner.starts_with("LimitsReadable=NO"));
    }

    #[test]
    fn gpu_tres_label_per_task() {
        assert_eq!(gpu_tres_label("gpu:2/task"), "TresPerTask");
        assert_eq!(gpu_tres_label("gpu:h100:1/task"), "TresPerTask");
    }

    #[test]
    fn gpu_tres_label_total() {
        assert_eq!(gpu_tres_label("gpu:8"), "TresPerJob");
        assert_eq!(gpu_tres_label("gpu:mi300x:4"), "TresPerJob");
    }

    #[test]
    fn planned_reservation_line_none_when_no_planned_job() {
        let node = spur_proto::proto::NodeInfo::default();
        assert_eq!(planned_reservation_line(&node), None);
    }

    #[test]
    fn planned_reservation_line_shows_job_and_start() {
        let node = spur_proto::proto::NodeInfo {
            planned_job_id: 42,
            planned_start: Some(prost_types::Timestamp {
                seconds: 1_700_000_000,
                nanos: 0,
            }),
            ..Default::default()
        };
        assert_eq!(
            planned_reservation_line(&node).unwrap(),
            "PlannedJobId=42 PlannedStartTime=2023-11-14T22:13:20"
        );
    }

    #[test]
    fn planned_reservation_line_start_na_when_unset() {
        let node = spur_proto::proto::NodeInfo {
            planned_job_id: 42,
            planned_start: None,
            ..Default::default()
        };
        assert_eq!(
            planned_reservation_line(&node).unwrap(),
            "PlannedJobId=42 PlannedStartTime=N/A"
        );
    }

    #[test]
    fn node_spec_line_shows_restricted_cores_per_gpu_with_its_cpu_list() {
        let node = spur_proto::proto::NodeInfo {
            restricted_cores_per_gpu: 8,
            reserved_cpus: "0-7,64-71".into(),
            ..Default::default()
        };
        assert_eq!(
            node_spec_line(&node).unwrap(),
            "CPUEfctv=0 RestrictedCoresPerGPU=8(CPUs:0-7,64-71)"
        );
    }

    #[test]
    fn node_spec_line_omits_the_cpu_list_when_reserved_cpus_is_empty() {
        let node = spur_proto::proto::NodeInfo {
            restricted_cores_per_gpu: 8,
            reserved_cpus: String::new(),
            ..Default::default()
        };
        assert_eq!(
            node_spec_line(&node).unwrap(),
            "CPUEfctv=0 RestrictedCoresPerGPU=8"
        );
    }

    #[test]
    fn node_spec_line_none_when_nothing_is_set() {
        assert_eq!(
            node_spec_line(&spur_proto::proto::NodeInfo::default()),
            None
        );
    }

    #[test]
    fn node_cpu_line_adds_slurms_socket_fields_only_when_known() {
        let mut node = spur_proto::proto::NodeInfo {
            cpu_tot: 256,
            free_memory_mb: 100,
            ..Default::default()
        };
        assert_eq!(
            node_cpu_line(&node),
            "CPUTot=256 CPUAlloc=0 RealMemory=0 FreeMem=100",
            "an older controller sends no S:C:T, so nothing is printed"
        );
        node.socket_core_thread = Some(spur_proto::proto::SocketCoreThread {
            sockets: 2,
            cores_per_socket: 64,
            threads_per_core: 2,
        });
        assert_eq!(
            node_cpu_line(&node),
            "CPUTot=256 CPUAlloc=0 RealMemory=0 FreeMem=100 Sockets=2 CoresPerSocket=64 ThreadsPerCore=2"
        );
    }

    #[test]
    fn gpu_device_line_appends_reserved_and_affinity_cpus_when_known() {
        use spur_proto::proto::{Device, DeviceTopology, GpuCpus};
        let gpu = Device {
            stable_id: 7,
            topology: Some(DeviceTopology::default()),
            ..Default::default()
        };
        let first = |s: String| s.lines().next().unwrap_or_default().to_string();
        let both = GpuCpus {
            stable_id: 7,
            reserved_cpus: "0-3,128-131".into(),
            affinity_cpus: "0-63,128-191".into(),
        };
        assert!(first(format_gpu_topology(&gpu, Some(&both)))
            .ends_with("GPUType= ReservedCPUs=0-3,128-131 AffinityCPUs=0-63,128-191"));
        let near_only = GpuCpus {
            reserved_cpus: String::new(),
            ..both.clone()
        };
        let line = first(format_gpu_topology(&gpu, Some(&near_only)));
        assert!(!line.contains("ReservedCPUs"), "{line}");
        assert!(line.ends_with(" AffinityCPUs=0-63,128-191"), "{line}");
        let line = first(format_gpu_topology(&gpu, None));
        assert!(line.ends_with("GPUType="), "{line}");
        assert!(format_gpu_topology(&Device::default(), Some(&both)).is_empty());
    }

    #[test]
    fn capabilities_line_lists_the_agents_capabilities() {
        let mut node = spur_proto::proto::NodeInfo::default();
        assert_eq!(capabilities_line(&node), None);
        node.capabilities = vec!["signal-job".into(), "step-resources".into()];
        assert_eq!(
            capabilities_line(&node).as_deref(),
            Some("Capabilities=signal-job,step-resources")
        );
    }

    fn idle_node() -> spur_proto::proto::NodeInfo {
        spur_proto::proto::NodeInfo {
            state: spur_proto::proto::NodeState::NodeIdle as i32,
            ..Default::default()
        }
    }

    #[test]
    fn node_state_display_plain_idle() {
        assert_eq!(node_state_display(&idle_node()), "IDLE");
    }

    #[test]
    fn node_state_display_reserved() {
        let mut node = idle_node();
        node.active_reservation = "r1".into();
        assert_eq!(node_state_display(&node), "IDLE+RESERVED");
    }

    #[test]
    fn node_state_display_maintenance_reserved() {
        let mut node = idle_node();
        node.active_reservation = "r1".into();
        node.reservation_maint = true;
        assert_eq!(node_state_display(&node), "IDLE+MAINTENANCE+RESERVED");
    }

    #[test]
    fn node_state_display_planned() {
        let mut node = idle_node();
        node.planned_job_id = 42;
        assert_eq!(node_state_display(&node), "IDLE+PLANNED");
    }

    #[test]
    fn node_state_display_not_responding() {
        let mut node = idle_node();
        node.not_responding = true;
        assert_eq!(node_state_display(&node), "IDLE+NOT_RESPONDING");

        // The flag composes with an overlay, matching Slurm's flag suffix.
        node.active_reservation = "r1".into();
        assert_eq!(node_state_display(&node), "IDLE+RESERVED+NOT_RESPONDING");

        // And with a base state other than idle (a draining node gone silent).
        let mut draining = spur_proto::proto::NodeInfo {
            state: spur_proto::proto::NodeState::NodeDraining as i32,
            not_responding: true,
            ..Default::default()
        };
        assert_eq!(node_state_display(&draining), "DRAINING+NOT_RESPONDING");
        draining.not_responding = false;
        assert_eq!(node_state_display(&draining), "DRAINING");
    }

    #[test]
    fn node_state_display_non_idle_state_ignores_overlay_fields() {
        let mut node = idle_node();
        node.state = spur_proto::proto::NodeState::NodeAllocated as i32;
        node.planned_job_id = 42;
        assert_eq!(node_state_display(&node), "ALLOCATED");
    }

    #[test]
    fn parse_node_state_known_states() {
        let idle = spur_proto::proto::NodeState::NodeIdle as i32;
        assert_eq!(parse_node_state("idle").unwrap(), idle);
        assert_eq!(parse_node_state("resume").unwrap(), idle);
        assert_eq!(
            parse_node_state("drain").unwrap(),
            spur_proto::proto::NodeState::NodeDrain as i32
        );
        assert_eq!(
            parse_node_state("down").unwrap(),
            spur_proto::proto::NodeState::NodeDown as i32
        );
    }

    fn p(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn update_partition_parses_grace_time() {
        let req = partition_update_request(&p(&["PartitionName=gpu", "gracetime=600"])).unwrap();
        assert_eq!(req.grace_time, Some(600));
        assert!(!req.clear_grace_time);

        let zero = partition_update_request(&p(&["PartitionName=gpu", "GraceTime=0"])).unwrap();
        assert_eq!(zero.grace_time, Some(0), "an explicit zero is not unset");

        let absent = partition_update_request(&p(&["PartitionName=gpu", "MaxTime=60"])).unwrap();
        assert_eq!(absent.grace_time, None);
        assert!(!absent.clear_grace_time);
    }

    #[test]
    fn update_partition_parses_clear_grace_time() {
        let cleared =
            partition_update_request(&p(&["PartitionName=gpu", "ClearGraceTime=yes"])).unwrap();
        assert!(cleared.clear_grace_time);
        assert_eq!(cleared.grace_time, None);

        let no = partition_update_request(&p(&["PartitionName=gpu", "ClearGraceTime=no"])).unwrap();
        assert!(!no.clear_grace_time);
    }

    #[test]
    fn update_partition_clear_grace_time_accepts_only_boolean_values() {
        for yes in ["yes", "YES", "1", "true", "True"] {
            let param = format!("ClearGraceTime={yes}");
            let req = partition_update_request(&p(&["PartitionName=gpu", &param])).unwrap();
            assert!(req.clear_grace_time, "{yes}");
        }
        for no in ["no", "0", "false"] {
            let param = format!("ClearGraceTime={no}");
            let req = partition_update_request(&p(&["PartitionName=gpu", &param])).unwrap();
            assert!(!req.clear_grace_time, "{no}");
        }
        for typo in ["on", "2", "maybe", ""] {
            let param = format!("ClearGraceTime={typo}");
            let err = partition_update_request(&p(&["PartitionName=gpu", &param]))
                .unwrap_err()
                .to_string();
            assert_eq!(
                err,
                format!("scontrol update: invalid value for ClearGraceTime=: '{typo}'")
            );
        }
    }

    #[test]
    fn update_partition_rejects_a_grace_time_together_with_a_clear() {
        let err = partition_update_request(&p(&[
            "PartitionName=gpu",
            "GraceTime=600",
            "ClearGraceTime=yes",
        ]))
        .unwrap_err()
        .to_string();
        assert_eq!(
            err,
            "scontrol update: GraceTime= cannot be combined with ClearGraceTime=yes"
        );

        let kept = partition_update_request(&p(&[
            "PartitionName=gpu",
            "ClearGraceTime=no",
            "GraceTime=600",
        ]))
        .unwrap();
        assert_eq!(kept.grace_time, Some(600));
        assert!(!kept.clear_grace_time);
    }

    #[test]
    fn update_partition_flags_reject_a_grace_time_together_with_a_clear() {
        let both = ScontrolArgs::try_parse_from([
            "scontrol",
            "update-partition",
            "--name",
            "gpu",
            "--grace-time",
            "600",
            "--clear-grace-time",
        ]);
        assert!(both.is_err());

        let clear_only = ScontrolArgs::try_parse_from([
            "scontrol",
            "update-partition",
            "--name",
            "gpu",
            "--clear-grace-time",
        ]);
        assert!(clear_only.is_ok());
    }

    #[test]
    fn update_partition_rejects_a_malformed_grace_time() {
        let err = partition_update_request(&p(&["PartitionName=gpu", "gracetime=soon"]))
            .unwrap_err()
            .to_string();
        assert_eq!(err, "scontrol update: invalid value for gracetime=: 'soon'");
    }

    #[test]
    fn update_partition_threads_def_cpu_per_gpu_through_including_a_clear() {
        let req = partition_update_request(&p(&["PartitionName=gpu", "DefCpuPerGPU=4"])).unwrap();
        assert_eq!(req.def_cpu_per_gpu, Some(4));

        let cleared =
            partition_update_request(&p(&["PartitionName=gpu", "DefCpuPerGPU=0"])).unwrap();
        assert_eq!(cleared.def_cpu_per_gpu, Some(0));

        let unset = partition_update_request(&p(&["PartitionName=gpu"])).unwrap();
        assert_eq!(unset.def_cpu_per_gpu, None);
    }

    #[test]
    fn create_partition_rejects_a_malformed_grace_time() {
        let err = parse_partition_create_params(&p(&["PartitionName=gpu", "GraceTime=soon"]))
            .unwrap_err()
            .to_string();
        assert_eq!(err, "invalid value for GraceTime=: 'soon'");
    }

    #[test]
    fn create_partition_reads_a_grace_time() {
        let parsed = parse_partition_create_params(&p(&["PartitionName=gpu", "GraceTime=45"]))
            .expect("valid parameters");
        assert_eq!(parsed.name, "gpu");
        assert_eq!(parsed.grace_time, Some(45));
    }

    #[test]
    fn create_partition_reads_a_def_cpu_per_gpu() {
        // The create request filters a 0 to "unset" (vs. update's "clear"), but
        // that filtering happens where the request is built, so this checks what
        // the pure parser produced.
        let parsed = parse_partition_create_params(&p(&["PartitionName=gpu", "DefCpuPerGPU=4"]))
            .expect("valid parameters");
        assert_eq!(parsed.limits.def_cpu_per_gpu, Some(4));
    }

    #[test]
    fn show_partition_prints_grace_time_when_set() {
        let part = |grace_time| spur_proto::proto::PartitionInfo {
            name: "gpu".into(),
            grace_time,
            ..Default::default()
        };
        let set = format_partition_detail(&part(Some(600)));
        assert!(set.contains(" GraceTime=600\n"), "{set}");
        let zero = format_partition_detail(&part(Some(0)));
        assert!(zero.contains(" GraceTime=0\n"), "{zero}");
        let unset = format_partition_detail(&part(None));
        assert!(!unset.contains("GraceTime"), "{unset}");
    }

    #[test]
    fn partition_qos_is_set_on_create_and_set_or_cleared_on_update() {
        let created = parse_partition_create_params(&p(&["PartitionName=gpu", "QOS=usercap"]))
            .expect("valid parameters");
        assert_eq!(created.qos, "usercap");

        let set = partition_update_request(&p(&["PartitionName=gpu", "QOS=usercap"])).unwrap();
        assert_eq!(set.qos.as_deref(), Some("usercap"));
        let cleared = partition_update_request(&p(&["PartitionName=gpu", "QOS="])).unwrap();
        assert_eq!(cleared.qos.as_deref(), Some(""));
        let untouched = partition_update_request(&p(&["PartitionName=gpu"])).unwrap();
        assert_eq!(untouched.qos, None);
    }

    #[test]
    fn show_job_prints_switches_only_when_requested() {
        let job = |req_switch, wait4switch| spur_proto::proto::JobInfo {
            job_id: 1,
            req_switch,
            wait4switch,
            ..Default::default()
        };
        let out = format_job_detail(&job(2, Some(300)));
        assert!(out.contains("\n   Switches=2@00:05:00\n"), "{out}");
        assert!(!format_job_detail(&job(0, None)).contains("Switches="));
    }

    #[test]
    fn partition_default_segment_size_parses_both_slurm_spellings() {
        let created = parse_partition_create_params(&p(&[
            "PartitionName=gpu",
            "JobDefaults=DefCpuPerGPU=4,DefSegmentSize=8",
        ]))
        .unwrap();
        assert_eq!(created.def_segment_size, Some(8));
        let updated =
            partition_update_request(&p(&["PartitionName=gpu", "DefSegmentSize=0"])).unwrap();
        assert_eq!(updated.def_segment_size, Some(0));
        let untouched = partition_update_request(&p(&["PartitionName=gpu"])).unwrap();
        assert_eq!(untouched.def_segment_size, None);
        assert!(partition_update_request(&p(&[
            "PartitionName=gpu",
            "JobDefaults=DefSegmentSize=x"
        ]))
        .is_err());
        let shown = format_partition_detail(&spur_proto::proto::PartitionInfo {
            name: "gpu".into(),
            def_segment_size: Some(8),
            ..Default::default()
        });
        assert!(
            shown.contains("   JobDefaults=DefSegmentSize=8\n"),
            "{shown}"
        );
        let job = format_job_detail(&spur_proto::proto::JobInfo {
            job_id: 1,
            segment_size: 4,
            ..Default::default()
        });
        assert!(job.contains("   SegmentSize=4\n"), "{job}");
        assert!(parse_update(&p(&["JobId=1", "SegmentSize=2"])).is_err());
    }

    #[test]
    fn update_job_refuses_switches() {
        let error = parse_update(&p(&["JobId=1", "Switches=1"])).unwrap_err();
        assert!(error.to_string().contains("Switches="), "{error}");
    }

    #[test]
    fn partition_topology_is_set_on_create_and_set_or_cleared_on_update() {
        let created = parse_partition_create_params(&p(&["PartitionName=gpu", "Topology=ib"]))
            .expect("valid parameters");
        assert_eq!(created.topology, "ib");

        let set = partition_update_request(&p(&["PartitionName=gpu", "Topology=ib"])).unwrap();
        assert_eq!(set.topology.as_deref(), Some("ib"));
        let cleared = partition_update_request(&p(&["PartitionName=gpu", "topology="])).unwrap();
        assert_eq!(cleared.topology.as_deref(), Some(""));
        let untouched = partition_update_request(&p(&["PartitionName=gpu"])).unwrap();
        assert_eq!(untouched.topology, None);
    }

    #[test]
    fn show_partition_prints_topology_only_when_selected() {
        let part = |topology: &str| spur_proto::proto::PartitionInfo {
            name: "gpu".into(),
            topology: topology.into(),
            ..Default::default()
        };
        assert!(format_partition_detail(&part("ib")).contains("   Topology=ib\n"));
        assert!(!format_partition_detail(&part("")).contains("Topology"));
    }

    #[test]
    fn show_partition_names_the_partition_qos() {
        let part = |qos: &str| spur_proto::proto::PartitionInfo {
            name: "gpu".into(),
            qos: qos.into(),
            ..Default::default()
        };
        assert!(format_partition_detail(&part("usercap")).contains("   QoS=usercap\n"));
        assert!(format_partition_detail(&part("")).contains("   QoS=N/A\n"));
    }

    fn reservation_info(partition: &str, state: &str) -> spur_proto::proto::ReservationInfo {
        spur_proto::proto::ReservationInfo {
            name: "r1".into(),
            start_time: "S".into(),
            end_time: "E".into(),
            nodes: "n1".into(),
            state: state.into(),
            partition: partition.into(),
            ..Default::default()
        }
    }

    #[test]
    fn format_reservation_detail_prints_partition_when_set() {
        assert_eq!(
            format_reservation_detail(&reservation_info("gpu", "ACTIVE")),
            "ReservationName=r1\n   StartTime=S\n   EndTime=E\n   Nodes=n1\n   PartitionName=gpu\n   State=ACTIVE\n\n"
        );
    }

    #[test]
    fn format_reservation_detail_omits_empty_fields() {
        let out = format_reservation_detail(&reservation_info("", ""));
        assert!(!out.contains("PartitionName="), "{out}");
        assert!(!out.contains("State="), "{out}");
    }

    #[test]
    fn normalize_show_name_trims_and_blanks_to_none() {
        assert_eq!(normalize_show_name(None), None);
        assert_eq!(normalize_show_name(Some("   ")), None);
        assert_eq!(
            normalize_show_name(Some(" rocm_patch ")),
            Some("rocm_patch")
        );
        assert_eq!(normalize_show_name(Some("rocm_patch")), Some("rocm_patch"));
    }

    #[test]
    fn detect_entity_is_order_independent() {
        // The entity marker may appear after other keys — Slurm syntax is
        // order-independent, so detection must scan all params, not just the first.
        assert_eq!(
            detect_entity(&p(&["Nodes=n1", "PartitionName=gpu"])),
            Some(ScontrolEntity::Partition)
        );
        assert_eq!(
            detect_entity(&p(&["Flags=MAINT", "ReservationName=maint"])),
            Some(ScontrolEntity::Reservation)
        );
        assert_eq!(
            detect_entity(&p(&["State=DOWN", "PartitionName=gpu"])),
            Some(ScontrolEntity::Partition)
        );
    }

    #[test]
    fn parse_node_state_is_case_insensitive() {
        let drain = spur_proto::proto::NodeState::NodeDrain as i32;
        assert_eq!(parse_node_state("DRAIN").unwrap(), drain);
        assert_eq!(parse_node_state("Drain").unwrap(), drain);
    }

    #[test]
    fn parse_node_state_rejects_unknown() {
        let err = parse_node_state("DRAIM").unwrap_err().to_string();
        assert!(err.contains("DRAIM"), "error should echo the input: {err}");
        assert!(
            err.contains("DRAIN"),
            "error should list valid states: {err}"
        );
    }

    #[test]
    fn detect_entity_none_when_no_marker() {
        assert_eq!(detect_entity(&p(&["JobId=5", "Priority=10"])), None);
    }

    #[test]
    fn parse_node_state_rejects_empty() {
        assert!(parse_node_state("").is_err());
    }

    #[test]
    fn detect_entity_prefers_reservation_when_both_markers_present() {
        assert_eq!(
            detect_entity(&p(&["PartitionName=gpu", "ReservationName=maint"])),
            Some(ScontrolEntity::Reservation)
        );
        assert_eq!(
            detect_entity(&p(&["ReservationName=maint", "partitionname=gpu"])),
            Some(ScontrolEntity::Reservation)
        );
    }

    #[tokio::test]
    async fn show_hostnames_does_not_contact_controller() {
        // Point at an address nothing listens on. The command must still succeed,
        // which proves it returns before ever attempting to connect.
        main_with_args(vec![
            "scontrol".into(),
            "--controller".into(),
            "http://127.0.0.1:1".into(),
            "show".into(),
            "hostnames".into(),
            "n[1-3]".into(),
        ])
        .await
        .expect("hostnames must not contact the controller");
    }

    #[test]
    fn show_hostlist_missing_arg_echoes_original_casing() {
        let err = show_hostlist("HostList", None, None)
            .expect("hostlist is a hostlist entity")
            .unwrap_err();
        assert!(
            err.to_string().contains("scontrol show HostList:"),
            "got: {err}"
        );
    }

    #[tokio::test]
    async fn scontrol_delete_node_aliases_preserve_targets_without_force_or_reason() {
        for prefix in ["nOd", "nOdE", "nOdEn", "nOdEnA", "nOdEnAm", "nOdEnAmE"] {
            for key in [
                prefix.to_string(),
                prefix.to_lowercase(),
                prefix.to_uppercase(),
            ] {
                for params in [
                    vec![format!("{key}=Gpu[01-02],Gpu02,Cpu04")],
                    vec![key.clone(), "Gpu[01-02],Gpu02,Cpu04".into()],
                ] {
                    let (addr, capture) = crate::mock_controller::spawn().await;
                    let mut args = p(&[
                        "scontrol",
                        "--controller",
                        &format!("http://{addr}"),
                        "delete",
                    ]);
                    args.extend(params.clone());
                    main_with_args(args)
                        .await
                        .unwrap_or_else(|err| panic!("{params:?}: {err}"));
                    assert_eq!(
                        capture.deregister_node_calls(),
                        vec![
                            ("Gpu01".into(), false),
                            ("Gpu02".into(), false),
                            ("Cpu04".into(), false)
                        ],
                        "{params:?}"
                    );
                    assert!(capture.delete_partition_names().is_empty());
                    assert_eq!(capture.deregister_node_reasons(), vec!["", "", ""]);
                }
            }
        }
    }

    #[tokio::test]
    async fn scontrol_delete_aliases_resolve_all() {
        for params in [
            p(&["nod=ALL"]),
            p(&["NODE", "all"]),
            p(&["NodeName", "All"]),
        ] {
            let (addr, capture) = crate::mock_controller::spawn().await;
            capture.set_get_node_names(vec!["Gpu01".into(), "Cpu01".into()]);
            let mut args = p(&[
                "scontrol",
                "--controller",
                &format!("http://{addr}"),
                "delete",
            ]);
            args.extend(params.clone());
            main_with_args(args)
                .await
                .unwrap_or_else(|err| panic!("{params:?}: {err}"));
            assert_eq!(
                capture.deregister_node_calls(),
                vec![("Gpu01".into(), false), ("Cpu01".into(), false)],
                "{params:?}"
            );
        }
    }

    #[tokio::test]
    async fn scontrol_delete_nodes_expands_hostlist_without_forcing() {
        let (addr, capture) = crate::mock_controller::spawn().await;
        main_with_args(p(&[
            "scontrol",
            "--controller",
            &format!("http://{addr}"),
            "delete",
            "nOdEnAmE=n[01-02],n04,[1-2]gpu[0-1]",
        ]))
        .await
        .unwrap();

        assert_eq!(
            capture.deregister_node_calls(),
            vec![
                ("n01".into(), false),
                ("n02".into(), false),
                ("n04".into(), false),
                ("1gpu0".into(), false),
                ("1gpu1".into(), false),
                ("2gpu0".into(), false),
                ("2gpu1".into(), false)
            ]
        );
    }

    #[tokio::test]
    async fn scontrol_delete_all_resolves_registered_nodes() {
        let (addr, capture) = crate::mock_controller::spawn().await;
        capture.set_get_node_names(vec!["n1".into(), "n2".into()]);
        main_with_args(p(&[
            "scontrol",
            "--controller",
            &format!("http://{addr}"),
            "delete",
            "NodeName=all",
        ]))
        .await
        .unwrap();

        assert_eq!(
            capture.deregister_node_calls(),
            vec![("n1".into(), false), ("n2".into(), false)]
        );
    }

    #[tokio::test]
    async fn scontrol_delete_overlapping_targets_preserves_first_occurrence_order() {
        let (addr, capture) = crate::mock_controller::spawn().await;
        main_with_args(p(&[
            "scontrol",
            "--controller",
            &format!("http://{addr}"),
            "delete",
            "NodeName=n2,n[1-3],n1",
        ]))
        .await
        .unwrap();

        assert_eq!(
            capture.deregister_node_calls(),
            vec![
                ("n2".into(), false),
                ("n1".into(), false),
                ("n3".into(), false)
            ]
        );
    }

    #[tokio::test]
    async fn scontrol_delete_all_rejects_an_empty_cluster() {
        let (addr, capture) = crate::mock_controller::spawn().await;
        let err = main_with_args(p(&[
            "scontrol",
            "--controller",
            &format!("http://{addr}"),
            "delete",
            "NodeName=ALL",
        ]))
        .await
        .unwrap_err();

        assert!(err.to_string().contains("no nodes registered"), "{err}");
        assert!(capture.deregister_node_calls().is_empty());
    }

    #[tokio::test]
    async fn scontrol_delete_reports_failures_and_continues() {
        for params in [
            p(&["NodeName=n[1-3]"]),
            p(&["nod=n[1-3]"]),
            p(&["NODE", "n[1-3]"]),
        ] {
            let (addr, capture) = crate::mock_controller::spawn().await;
            capture.set_deregister_node_error("n1", tonic::Code::PermissionDenied);
            capture.set_deregister_node_error("n2", tonic::Code::FailedPrecondition);
            let mut args = p(&[
                "scontrol",
                "--controller",
                &format!("http://{addr}"),
                "delete",
            ]);
            args.extend(params.clone());
            let err = main_with_args(args).await.unwrap_err();

            assert_eq!(
                capture.deregister_node_calls(),
                vec![
                    ("n1".into(), false),
                    ("n2".into(), false),
                    ("n3".into(), false)
                ],
                "{params:?}"
            );
            assert_eq!(
                err.to_string(),
                "failed on 2 of 3 node(s): n1, n2",
                "{params:?}"
            );
        }
    }

    #[tokio::test]
    async fn scontrol_delete_invalid_arguments_fail_before_connecting() {
        let addr = crate::mock_controller::unreachable_addr().await;
        let controller = format!("http://{addr}");
        for params in [
            vec![],
            vec!["NodeName="],
            vec!["NodeName=   "],
            vec!["NodeName"],
            vec!["node"],
            vec!["partition"],
            vec!["reservation"],
            vec!["=n1"],
            vec!["", "n1"],
            vec!["node", ""],
            vec!["node", "   "],
            vec!["node="],
            vec!["part", ""],
            vec!["res", "   "],
            vec!["No=n1"],
            vec!["no", "n1"],
            vec!["Pa=gpu"],
            vec!["pa", "gpu"],
            vec!["Re=maint"],
            vec!["re", "maint"],
            vec!["Nodes=n1"],
            vec!["nodes", "n1"],
            vec!["Partitions=gpu"],
            vec!["reservations", "maint"],
            vec!["NodeNameExtra=n1"],
            vec!["nöd", "n1"],
            vec!["NodeNode=n1"],
            vec!["node=n1", "n2"],
            vec!["NodeName=", "n1"],
            vec!["part=gpu", "cpu"],
            vec!["res=maint", "other"],
            vec!["node", "n1", "n2"],
            vec!["node", "n1", "Force=yes"],
            vec!["node", "n1", "Reason=test"],
            vec!["node", "n1", "part", "gpu"],
            vec!["NodeName=n1", "NodeName=n2"],
            vec!["NodeName=n1", "PartitionName=gpu"],
            vec!["PartitionName=gpu", "NodeName=n1"],
            vec!["NodeName=n1", "ReservationName=maint"],
            vec!["ReservationName=maint", "NodeName=n1"],
            vec!["NodeName=n1", "Force=yes"],
            vec!["Force=yes", "NodeName=n1"],
        ] {
            let mut args = p(&["scontrol", "--controller", &controller, "delete"]);
            args.extend(p(&params));
            let err = main_with_args(args).await.unwrap_err();
            assert!(
                err.to_string().starts_with("scontrol delete:"),
                "{params:?}: {err}"
            );
        }

        for pattern in [
            "NodeName=n[",
            "NodeName=,",
            "NodeName=gpu[]",
            "NodeName=gpu[1,]",
            "NodeName=gpu[,1]",
            "NodeName=gpu[1,,2]",
            "NodeName=gpu[ ]",
            "NodeName=gpu[1, ]",
            "NodeName=,gpu1",
            "NodeName=gpu1,",
            "NodeName=gpu1,,gpu2",
            "NodeName=gpu1, ,gpu2",
            "NodeName=rack[1-2]gpu[]",
            "NodeName=gpu]",
            "NodeName=gpu[[1]]",
        ] {
            let err = main_with_args(p(&[
                "scontrol",
                "--controller",
                &controller,
                "delete",
                pattern,
            ]))
            .await
            .unwrap_err();
            assert!(
                err.to_string().contains("invalid node name pattern"),
                "{err}"
            );
        }

        for params in [
            p(&["node=gpu[]"]),
            p(&["nod", "gpu[1,]"]),
            p(&["NODE", "gpu[,1]"]),
            p(&["node", "gpu1,,gpu2"]),
            p(&["nodename", "gpu[1-]"]),
            p(&["node", "gpu[3-1]"]),
            p(&["nod", "gpu[[1]]"]),
        ] {
            let mut args = p(&["scontrol", "--controller", &controller, "delete"]);
            args.extend(params.clone());
            let err = main_with_args(args).await.unwrap_err();
            assert!(
                err.to_string().contains("invalid node name pattern"),
                "{params:?}: {err}"
            );
        }
    }

    #[test]
    fn delete_parser_preserves_partition_and_reservation_targets() {
        assert_eq!(
            parse_delete_target(&p(&["pArTiTiOnNaMe=gpu"])).unwrap(),
            DeleteTarget::Partition("gpu")
        );
        assert_eq!(
            parse_delete_target(&p(&["rEsErVaTiOnNaMe=maint"])).unwrap(),
            DeleteTarget::Reservation("maint")
        );
    }

    #[test]
    fn scontrol_delete_reservation_aliases_parse_through_cli() {
        for prefix in [
            "rEs",
            "rEsE",
            "rEsEr",
            "rEsErV",
            "rEsErVa",
            "rEsErVaT",
            "rEsErVaTi",
            "rEsErVaTiO",
            "rEsErVaTiOn",
            "rEsErVaTiOnN",
            "rEsErVaTiOnNa",
            "rEsErVaTiOnNaM",
            "rEsErVaTiOnNaMe",
        ] {
            for key in [
                prefix.to_string(),
                prefix.to_lowercase(),
                prefix.to_uppercase(),
            ] {
                for params in [
                    vec![format!("{key}=Maintenance")],
                    vec![key.clone(), "Maintenance".into()],
                ] {
                    let mut args = p(&["scontrol", "delete"]);
                    args.extend(params.clone());
                    let parsed = ScontrolArgs::try_parse_from(args).unwrap();
                    let ScontrolCommand::Delete {
                        params: parsed_params,
                    } = parsed.command
                    else {
                        panic!("expected delete command for {params:?}");
                    };
                    assert_eq!(
                        parse_delete_target(&parsed_params).unwrap(),
                        DeleteTarget::Reservation("Maintenance"),
                        "{params:?}"
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn scontrol_delete_partition_aliases_preserve_dispatch() {
        for prefix in [
            "pAr",
            "pArT",
            "pArTi",
            "pArTiT",
            "pArTiTi",
            "pArTiTiO",
            "pArTiTiOn",
            "pArTiTiOnN",
            "pArTiTiOnNa",
            "pArTiTiOnNaM",
            "pArTiTiOnNaMe",
        ] {
            for key in [
                prefix.to_string(),
                prefix.to_lowercase(),
                prefix.to_uppercase(),
            ] {
                for params in [vec![format!("{key}=Gpu")], vec![key.clone(), "Gpu".into()]] {
                    let (addr, capture) = crate::mock_controller::spawn().await;
                    let mut args = p(&[
                        "scontrol",
                        "--controller",
                        &format!("http://{addr}"),
                        "delete",
                    ]);
                    args.extend(params.clone());
                    main_with_args(args)
                        .await
                        .unwrap_or_else(|err| panic!("{params:?}: {err}"));
                    assert_eq!(capture.delete_partition_names(), vec!["Gpu"], "{params:?}");
                    assert!(capture.deregister_node_calls().is_empty());
                }
            }
        }
    }

    #[tokio::test]
    async fn scontrol_delete_partition_preserves_dispatch() {
        let (addr, capture) = crate::mock_controller::spawn().await;
        main_with_args(p(&[
            "scontrol",
            "--controller",
            &format!("http://{addr}"),
            "delete",
            "PartitionName=gpu",
        ]))
        .await
        .unwrap();

        assert_eq!(capture.delete_partition_names(), vec!["gpu"]);
        assert!(capture.deregister_node_calls().is_empty());
    }

    #[tokio::test]
    async fn scontrol_update_expands_hostlist() {
        let (addr, capture) = crate::mock_controller::spawn().await;
        main_with_args(vec![
            "scontrol".into(),
            "--controller".into(),
            format!("http://{addr}"),
            "update".into(),
            "NodeName=n[1-3]".into(),
            "State=DRAIN".into(),
            "Reason=test".into(),
        ])
        .await
        .unwrap();
        assert_eq!(capture.update_node_names(), vec!["n1", "n2", "n3"]);
    }

    #[tokio::test]
    async fn scontrol_update_best_effort_continues_on_failure() {
        let (addr, capture) = crate::mock_controller::spawn().await;
        capture.set_update_node_fail_names(["n2".to_string()].into());
        let err = main_with_args(vec![
            "scontrol".into(),
            "--controller".into(),
            format!("http://{addr}"),
            "update".into(),
            "NodeName=n[1-3]".into(),
            "State=DRAIN".into(),
        ])
        .await
        .unwrap_err();

        let names = capture.update_node_names();
        assert_eq!(names, vec!["n1", "n2", "n3"]);
        let msg = err.to_string();
        assert!(
            msg.contains("n2"),
            "error should mention failed node: {msg}"
        );
        assert!(msg.contains("1 of 3"), "error should report counts: {msg}");
    }

    #[tokio::test]
    async fn a_failed_node_update_shows_the_controller_reason() {
        let (addr, capture) = crate::mock_controller::spawn().await;
        capture.set_update_node_fail_names(["n2".to_string()].into());
        let mut client = crate::mock_controller::client(addr).await;

        let err = update_node(&mut client, "n2", None, None)
            .await
            .unwrap_err();

        assert!(
            err.to_string().contains("node n2 not found"),
            "the error must carry the reason: {err}"
        );
    }

    #[tokio::test]
    async fn scontrol_update_invalid_state_sends_no_rpcs() {
        let (addr, capture) = crate::mock_controller::spawn().await;
        let result = main_with_args(vec![
            "scontrol".into(),
            "--controller".into(),
            format!("http://{addr}"),
            "update".into(),
            "NodeName=n[1-3]".into(),
            "State=BOGUS".into(),
        ])
        .await;
        assert!(result.is_err());
        assert!(capture.update_node_names().is_empty());
    }

    #[test]
    fn parse_show_job_ids_rejects_a_malformed_id() {
        for bad in ["abc", "12abc", "4294967296"] {
            let err = parse_show_job_ids(Some(bad)).unwrap_err().to_string();
            assert!(
                err.contains(&format!("Invalid job id specified: {bad}")),
                "{err}"
            );
        }
    }

    #[test]
    fn parse_show_job_ids_accepts_an_id_or_none() {
        assert_eq!(parse_show_job_ids(Some(" 42 ")).unwrap(), vec![42]);
        assert!(parse_show_job_ids(None).unwrap().is_empty());
    }

    #[tokio::test]
    async fn show_job_rejects_a_malformed_id_before_contacting_the_controller() {
        // Nothing listens on port 1, so any network I/O would fail with a connect error first.
        let err = show("http://127.0.0.1:1", "job", Some("abc"), false)
            .await
            .expect_err("a malformed job id must fail");
        assert!(
            err.to_string().contains("Invalid job id specified: abc"),
            "unexpected error: {err}"
        );
    }

    #[tokio::test]
    async fn show_job_reports_not_found_for_an_unknown_id() {
        // The mock returns no jobs, so a well-formed id that matches nothing must
        // fail (exit non-zero), not print nothing and succeed.
        let (addr, _capture) = crate::mock_controller::spawn().await;
        let err = show(&format!("http://{addr}"), "job", Some("999999"), false)
            .await
            .expect_err("an unknown job id must fail");
        assert!(
            err.to_string().contains("Job 999999 not found"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn oneliner_flag_parses_before_and_after_the_entity() {
        for argv in [
            ["scontrol", "-o", "show", "reservation", "r1"],
            ["scontrol", "show", "reservation", "r1", "-o"],
            ["scontrol", "--oneliner", "show", "reservation", "r1"],
            ["scontrol", "show", "reservation", "r1", "--oneliner"],
        ] {
            let args = ScontrolArgs::try_parse_from(argv).expect("parse");
            assert!(args.oneliner, "{argv:?}");
        }
        let args =
            ScontrolArgs::try_parse_from(["scontrol", "show", "reservation", "r1"]).expect("parse");
        assert!(!args.oneliner);
    }

    #[tokio::test]
    async fn show_ignores_oneliner_for_entities_it_does_not_collapse() {
        let (addr, _capture) = crate::mock_controller::spawn().await;
        let controller = format!("http://{addr}");
        for entity in ["config", "federation"] {
            show(&controller, entity, None, true)
                .await
                .unwrap_or_else(|e| panic!("{entity} -o must be ignored, got: {e}"));
        }
    }

    #[tokio::test]
    async fn show_oneliner_keeps_the_unknown_entity_error() {
        let (addr, _capture) = crate::mock_controller::spawn().await;
        let err = show(&format!("http://{addr}"), "bogus", None, true)
            .await
            .expect_err("an unknown entity must fail");
        assert!(
            err.to_string().contains("unknown entity type 'bogus'"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn collapse_record_joins_lines_and_drops_blank_ones() {
        let record = "ReservationName=r1\n   StartTime=t0\n   Users=alice\n\n";
        assert_eq!(
            collapse_record(record),
            "ReservationName=r1 StartTime=t0 Users=alice\n"
        );
        assert_eq!(collapse_record(""), "");
        assert_eq!(collapse_record("\n\n"), "");
    }

    #[test]
    fn render_record_leaves_the_record_untouched_without_oneliner() {
        let record = "ReservationName=r1\n   Users=alice\n\n".to_string();
        assert_eq!(render_record(record.clone(), false), record);
    }

    fn sample_reservation() -> spur_proto::proto::ReservationInfo {
        spur_proto::proto::ReservationInfo {
            name: "maint".into(),
            start_time: "2026-11-24T09:00:00".into(),
            end_time: "2026-11-24T17:00:00".into(),
            nodes: "n[1-2]".into(),
            users: "alice,bob".into(),
            accounts: "ml".into(),
            ..Default::default()
        }
    }

    #[test]
    fn reservation_detail_prints_multi_line_by_default() {
        let out = render_record(format_reservation_detail(&sample_reservation()), false);
        assert_eq!(
            out,
            "ReservationName=maint\n   StartTime=2026-11-24T09:00:00\n   \
             EndTime=2026-11-24T17:00:00\n   Nodes=n[1-2]\n   Accounts=ml\n   \
             Users=alice,bob\n\n"
        );
    }

    #[test]
    fn reservation_detail_prints_one_line_with_oneliner() {
        let out = render_record(format_reservation_detail(&sample_reservation()), true);
        assert_eq!(
            out,
            "ReservationName=maint StartTime=2026-11-24T09:00:00 \
             EndTime=2026-11-24T17:00:00 Nodes=n[1-2] Accounts=ml Users=alice,bob\n"
        );
    }

    #[test]
    fn node_detail_prints_one_line_with_oneliner() {
        let node = spur_proto::proto::NodeInfo {
            name: "n1".into(),
            arch: "x86_64".into(),
            os: "Linux".into(),
            ..idle_node()
        };
        let multi_line = format_node_detail(&node);
        assert!(
            multi_line.starts_with("NodeName=n1\n   State="),
            "{multi_line}"
        );
        assert!(multi_line.ends_with("\n\n"), "{multi_line}");

        let one_line = render_record(multi_line, true);
        assert_eq!(one_line.lines().count(), 1, "{one_line}");
        assert!(one_line.starts_with("NodeName=n1 State="), "{one_line}");
        assert!(one_line.contains(" Arch=x86_64 OS=Linux "), "{one_line}");
        assert!(one_line.ends_with(" CpuLoad=0\n"), "{one_line}");
    }

    #[test]
    fn node_detail_lists_each_nics_pci_root_and_numa_node() {
        use spur_proto::proto::{Device, DeviceTopology, ResourceSet};
        let nic = |gres: &str, index, stable_id, topology| Device {
            gres_name: gres.into(),
            device_type: "pollara400".into(),
            index,
            stable_id,
            topology,
            ..Default::default()
        };
        let node = spur_proto::proto::NodeInfo {
            total_resources: Some(ResourceSet {
                devices: vec![
                    Device {
                        gres_name: "gpu".into(),
                        topology: Some(DeviceTopology::default()),
                        ..Default::default()
                    },
                    nic(
                        "vnic",
                        2,
                        0x50100,
                        Some(DeviceTopology {
                            pci_bdf: Some("0000:05:00.1".into()),
                            pci_root: Some("pci0000:00".into()),
                            numa_node: Some(1),
                            ..Default::default()
                        }),
                    ),
                    nic("nic", 0, 9, Some(DeviceTopology::default())),
                    nic("nic", 1, 10, None),
                ],
                ..Default::default()
            }),
            ..idle_node()
        };
        let detail = format_node_detail(&node);
        assert!(
            detail.contains(
                "   NICDevice=2 NICGres=vnic StableId=327936 PCI=0000:05:00.1 \
                 PCIRoot=pci0000:00 NUMA=1 NICType=pollara400\n"
            ),
            "{detail}"
        );
        assert!(
            detail.contains(
                "   NICDevice=0 NICGres=nic StableId=9 PCI=unknown PCIRoot=unknown \
                 NUMA=unknown NICType=pollara400\n"
            ),
            "{detail}"
        );
        assert!(!detail.contains("StableId=10 "), "{detail}");
        assert!(
            detail.find("GPUDevice=") < detail.find("NICDevice="),
            "{detail}"
        );
        let one_line = render_record(detail, true);
        assert_eq!(
            one_line.matches(" Gres=").count(),
            1,
            "only the node-level Gres= key: {one_line}"
        );
    }

    #[test]
    fn node_detail_scales_cpu_load_to_a_load_average() {
        let node = spur_proto::proto::NodeInfo {
            cpu_load: 152,
            ..idle_node()
        };
        let detail = format_node_detail(&node);
        assert!(detail.contains("   CpuLoad=1.52\n"), "{detail}");
    }

    #[test]
    fn node_reason_is_plain_without_a_set_time() {
        let node = spur_proto::proto::NodeInfo {
            state_reason: "disk failure".into(),
            reason_time: None,
            ..idle_node()
        };
        assert_eq!(node_reason(&node), "disk failure");
    }

    #[test]
    fn node_reason_stays_empty_when_only_a_set_time_is_recorded() {
        let node = spur_proto::proto::NodeInfo {
            state_reason: String::new(),
            reason_time: Some(prost_types::Timestamp {
                seconds: 1_700_000_000,
                nanos: 0,
            }),
            ..idle_node()
        };
        assert_eq!(node_reason(&node), "");
    }

    #[test]
    fn parse_reservation_duration_accepts_minutes_and_slurm_formats() {
        assert_eq!(parse_reservation_duration("60").unwrap(), 60);
        assert_eq!(parse_reservation_duration("01:00:00").unwrap(), 60);
        assert_eq!(
            parse_reservation_duration("30-00:00:00").unwrap(),
            30 * 24 * 60
        );
        assert_eq!(parse_reservation_duration("90m").unwrap(), 90);
        // Zero (and any zero-length encoding) is update-reservation's "no
        // change" sentinel; the create path rejects it via its own guard.
        assert_eq!(parse_reservation_duration("0").unwrap(), 0);
        assert_eq!(parse_reservation_duration("00:00:00").unwrap(), 0);
    }

    #[test]
    fn parse_reservation_duration_rejects_unparseable() {
        assert!(parse_reservation_duration("notatime").is_err());
        assert!(parse_reservation_duration("").is_err());
        assert!(parse_reservation_duration("1.5h").is_err());
    }

    #[test]
    fn parse_reservation_duration_rejects_unbounded() {
        // Reservations store a concrete end_time, so there is no unbounded
        // representation; UNLIMITED/INFINITE are rejected, not silently mapped.
        assert!(parse_reservation_duration("UNLIMITED").is_err());
        assert!(parse_reservation_duration("INFINITE").is_err());
    }

    #[test]
    fn parse_reservation_create_params_rejects_bad_duration() {
        let params = p(&[
            "ReservationName=r1",
            "StartTime=now",
            "Duration=notatime",
            "Nodes=n1",
        ]);
        let err = parse_reservation_create_params(&params).unwrap_err();
        assert!(
            err.to_string().contains("invalid reservation duration"),
            "got: {err}"
        );
    }

    #[test]
    fn parse_reservation_create_params_requires_duration() {
        let params = p(&["ReservationName=r1", "StartTime=now", "Nodes=n1"]);
        let err = parse_reservation_create_params(&params).unwrap_err();
        assert!(
            err.to_string().contains("Duration= is required"),
            "got: {err}"
        );
    }

    #[test]
    fn parse_reservation_create_params_accepts_slurm_duration() {
        let params = p(&[
            "ReservationName=r1",
            "StartTime=now",
            "Duration=30-00:00:00",
            "Nodes=n1",
        ]);
        let parsed = parse_reservation_create_params(&params).unwrap();
        assert_eq!(parsed.name, "r1");
        assert_eq!(parsed.duration_minutes, 30 * 24 * 60);
    }

    #[test]
    fn parse_reservation_create_params_reads_partition() {
        let with = p(&[
            "ReservationName=r1",
            "Duration=60",
            "Nodes=n1",
            "partitionName=gpu",
        ]);
        assert_eq!(
            parse_reservation_create_params(&with).unwrap().partition,
            "gpu"
        );

        let without = p(&["ReservationName=r1", "Duration=60", "Nodes=n1"]);
        assert_eq!(
            parse_reservation_create_params(&without).unwrap().partition,
            ""
        );
    }

    fn reservation_params(partition: &str) -> ReservationCreateParams {
        ReservationCreateParams {
            name: "r1".into(),
            start_time: "now".into(),
            duration_minutes: 60,
            nodes: "n1, n2,".into(),
            accounts: "acct".into(),
            users: "u1,u2".into(),
            flags: "maint".into(),
            partition: partition.into(),
        }
    }

    #[test]
    fn reservation_create_request_forwards_every_field() {
        let req = reservation_create_request(&reservation_params(" gpu "), "alice".into());
        assert_eq!(req.name, "r1");
        assert_eq!(req.start_time, "now");
        assert_eq!(req.duration_minutes, 60);
        assert_eq!(req.nodes, vec!["n1", "n2"]);
        assert_eq!(req.accounts, vec!["acct"]);
        assert_eq!(req.users, vec!["u1", "u2"]);
        assert_eq!(req.flags, vec!["maint"]);
        assert_eq!(req.user, "alice");
        assert_eq!(req.partition, "gpu");

        let unbound = reservation_create_request(&reservation_params(""), "alice".into());
        assert_eq!(unbound.partition, "");
    }

    #[test]
    fn create_reservation_flag_accepts_partition() {
        let parse = |extra: &[&str]| {
            let mut args = vec![
                "scontrol",
                "create-reservation",
                "--name=r1",
                "--duration=60",
                "--nodes=n1",
            ];
            args.extend_from_slice(extra);
            match ScontrolArgs::try_parse_from(args).unwrap().command {
                ScontrolCommand::CreateReservation { partition, .. } => partition,
                other => panic!("unexpected command: {other:?}"),
            }
        };
        assert_eq!(parse(&["--partition=gpu"]), "gpu");
        assert_eq!(parse(&[]), "");
    }

    #[tokio::test]
    async fn a_reservation_partition_is_refused_by_a_controller_without_the_capability() {
        let (addr, capture) = crate::mock_controller::spawn().await;
        let url = format!("http://{addr}");

        let err = create_reservation(&url, &reservation_params("gpu"))
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("does not support PartitionName="),
            "{err:#}"
        );

        let err = create_reservation(&url, &reservation_params("  "))
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("failed to create reservation"),
            "a blank partition must skip the capability check: {err:#}"
        );

        capture.set_ping_capabilities(vec![spur_core::node::CAP_RESERVATION_PARTITION.to_string()]);
        let err = create_reservation(&url, &reservation_params("gpu"))
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("failed to create reservation"),
            "{err:#}"
        );
    }

    #[test]
    fn show_hostnames_expands_in_order_one_per_line() {
        let out = show_hostlist("hostnames", Some("n[1-3],gpu01"), None)
            .expect("hostnames is a hostlist entity")
            .expect("valid pattern");
        assert_eq!(out, "n1\nn2\nn3\ngpu01\n");
    }

    #[test]
    fn show_hostnames_is_case_insensitive() {
        let out = show_hostlist("HostNames", Some("n[1-2]"), None)
            .expect("entity match ignores case")
            .expect("valid pattern");
        assert_eq!(out, "n1\nn2\n");
    }

    #[test]
    fn show_hostnames_falls_back_to_env_nodelist() {
        let out = show_hostlist("hostnames", None, Some("a[1-2]"))
            .expect("hostnames is a hostlist entity")
            .expect("valid pattern");
        assert_eq!(out, "a1\na2\n");
    }

    #[test]
    fn show_hostnames_argument_overrides_env() {
        let out = show_hostlist("hostnames", Some("b1"), Some("a[1-2]"))
            .expect("hostnames is a hostlist entity")
            .expect("valid pattern");
        assert_eq!(out, "b1\n");
    }

    #[test]
    fn show_hostnames_errors_when_no_arg_and_no_env() {
        let err = show_hostlist("hostnames", None, None)
            .expect("hostnames is a hostlist entity")
            .unwrap_err();
        assert!(err.to_string().contains("SLURM_JOB_NODELIST"), "got: {err}");
    }

    #[test]
    fn show_hostnames_blank_arg_counts_as_missing() {
        let err = show_hostlist("hostnames", Some("   "), None)
            .expect("hostnames is a hostlist entity")
            .unwrap_err();
        assert!(err.to_string().contains("SLURM_JOB_NODELIST"), "got: {err}");
    }

    #[test]
    fn show_hostlist_compresses_and_sorts() {
        let out = show_hostlist("hostlist", Some("n3,n1,n2,n2"), None)
            .expect("hostlist is a hostlist entity")
            .expect("valid pattern");
        assert_eq!(out, "n[1-3]\n");
    }

    #[test]
    fn show_hostlistsorted_matches_hostlist() {
        let out = show_hostlist("hostlistsorted", Some("n3,n1,n2"), None)
            .expect("hostlistsorted is a hostlist entity")
            .expect("valid pattern");
        assert_eq!(out, "n[1-3]\n");
    }

    #[test]
    fn show_hostlist_requires_arg_even_with_env() {
        let err = show_hostlist("hostlist", None, Some("a[1-2]"))
            .expect("hostlist is a hostlist entity")
            .unwrap_err();
        assert!(err.to_string().contains("required"), "got: {err}");
    }

    #[test]
    fn show_hostlist_rejects_invalid_pattern() {
        let err = show_hostlist("hostnames", Some("n[3-1"), None)
            .expect("hostnames is a hostlist entity")
            .unwrap_err();
        assert!(err.to_string().contains("invalid hostlist"), "got: {err}");
    }

    #[test]
    fn show_hostlist_passes_through_other_entities() {
        assert!(show_hostlist("job", Some("1024"), None).is_none());
        assert!(show_hostlist("node", Some("n1"), None).is_none());
    }

    #[test]
    fn show_hostlist_empty_expansion_prints_nothing() {
        let out = show_hostlist("hostlist", Some(","), None)
            .expect("hostlist is a hostlist entity")
            .expect("valid pattern");
        assert_eq!(out, "");
    }

    #[test]
    fn job_nodelist_env_prefers_slurm() {
        let env = |v: &str| match v {
            "SLURM_JOB_NODELIST" => Some("s[1-2]".to_string()),
            "SPUR_JOB_NODELIST" => Some("p1".to_string()),
            _ => None,
        };
        assert_eq!(job_nodelist_env(env).as_deref(), Some("s[1-2]"));
    }

    #[test]
    fn job_nodelist_env_empty_slurm_falls_back_to_spur() {
        let env = |v: &str| match v {
            "SLURM_JOB_NODELIST" => Some("   ".to_string()),
            "SPUR_JOB_NODELIST" => Some("p1".to_string()),
            _ => None,
        };
        assert_eq!(job_nodelist_env(env).as_deref(), Some("p1"));
    }

    #[test]
    fn job_nodelist_env_none_when_all_unset_or_blank() {
        assert_eq!(job_nodelist_env(|_| None), None);
        assert_eq!(job_nodelist_env(|_| Some(String::new())), None);
    }

    fn job_update(args: &[&str]) -> spur_proto::proto::UpdateJobRequest {
        match parse_update(&p(args)).unwrap() {
            UpdateTarget::Job(req) => req,
            other => panic!("expected a job update, got {other:?}"),
        }
    }

    fn update_error(args: &[&str]) -> String {
        parse_update(&p(args)).unwrap_err().to_string()
    }

    #[test]
    fn excluded_nodes_and_slurms_exc_node_list_both_replace_the_exclusion() {
        let req = job_update(&["JobId=101", "ExcludedNodes=node07"]);
        assert_eq!(req.job_id, 101);
        assert_eq!(req.exclude.as_deref(), Some("node07"));

        let req = job_update(&["jobid=101", "excnodelist=node[01-03]"]);
        assert_eq!(req.exclude.as_deref(), Some("node[01-03]"));
    }

    #[test]
    fn an_empty_exclusion_is_sent_so_the_controller_clears_it() {
        assert_eq!(
            job_update(&["JobId=101", "ExcludedNodes="])
                .exclude
                .as_deref(),
            Some("")
        );
    }

    #[test]
    fn an_unknown_key_rejects_the_whole_update_even_beside_a_valid_one() {
        let err = update_error(&["JobId=101", "TimeLimit=10", "Bogus=1"]);
        assert!(err.contains("not supported: 'Bogus=1'"), "{err}");
    }

    #[test]
    fn a_token_without_an_equals_sign_is_rejected() {
        let err = update_error(&["job", "101", "TimeLimit=10"]);
        assert!(err.contains("invalid input: 'job'"), "{err}");
    }

    #[test]
    fn a_job_update_that_changes_nothing_is_rejected() {
        let err = update_error(&["JobId=101"]);
        assert!(err.contains("no changes specified for job 101"), "{err}");
    }

    #[test]
    fn malformed_values_are_rejected_instead_of_dropped() {
        for (args, key) in [
            (["JobId=abc", "Priority=5"], "JobId"),
            (["JobId=101", "Priority=high"], "Priority"),
            (["JobId=101", "TimeLimit=soon"], "TimeLimit"),
        ] {
            let err = update_error(&args);
            assert!(err.contains(&format!("invalid value for {key}=")), "{err}");
        }
        let err = update_error(&["JobId=101", "TimeLimit=UNLIMITED"]);
        assert!(err.contains("not supported"), "{err}");
    }

    #[test]
    fn existing_job_keys_still_parse() {
        let req = job_update(&[
            "JobId=7",
            "Priority=100",
            "TimeLimit=2:00:00",
            "Partition=gpu",
            "Account=a",
            "Comment=c",
            "QOS=high",
        ]);
        assert_eq!(req.priority, Some(100));
        assert_eq!(req.time_limit.map(|d| d.seconds), Some(7200));
        assert_eq!(req.partition.as_deref(), Some("gpu"));
        assert_eq!(req.account.as_deref(), Some("a"));
        assert_eq!(req.comment.as_deref(), Some("c"));
        assert_eq!(req.qos.as_deref(), Some("high"));
        assert_eq!(req.exclude, None);
    }

    #[test]
    fn node_updates_parse_and_reject_unknown_keys() {
        assert_eq!(
            parse_update(&p(&["NodeName=n[1-2]", "State=drain", "Reason=hw"])).unwrap(),
            UpdateTarget::Nodes {
                pattern: "n[1-2]".into(),
                state: Some(spur_proto::proto::NodeState::NodeDrain as i32),
                reason: Some("hw".into()),
            }
        );
        let err = update_error(&["NodeName=n1", "State=drain", "Weight=5"]);
        assert!(err.contains("not supported: 'Weight=5'"), "{err}");
    }

    #[test]
    fn keys_for_the_other_kind_of_update_are_rejected_not_dropped() {
        let err = update_error(&["JobId=101", "TimeLimit=10", "State=drain"]);
        assert!(
            err.contains("'State=drain' applies only to NodeName="),
            "{err}"
        );

        let err = update_error(&["NodeName=n1", "State=drain", "TimeLimit=10"]);
        assert!(
            err.contains("'TimeLimit=10' cannot be combined with NodeName="),
            "{err}"
        );
    }

    #[tokio::test]
    async fn an_inline_reservation_update_fails_before_connecting() {
        let addr = crate::mock_controller::unreachable_addr().await;
        let err = parse_and_update(
            &format!("http://{addr}"),
            &p(&["ReservationName=r1", "PartitionName=gpu"]),
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("not supported: 'ReservationName=r1'"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn a_job_update_naming_a_reservation_fails_before_connecting() {
        let addr = crate::mock_controller::unreachable_addr().await;
        let err = parse_and_update(
            &format!("http://{addr}"),
            &p(&["JobId=5", "ReservationName=r1"]),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("not supported: 'ReservationName=r1'"), "{err}");
        assert!(!err.contains("update-reservation"), "{err}");
    }

    #[tokio::test]
    async fn a_partition_update_with_an_unknown_key_fails_before_connecting() {
        let addr = crate::mock_controller::unreachable_addr().await;
        let err = parse_and_update(
            &format!("http://{addr}"),
            &p(&["PartitionName=gpu", "MaxTime=60", "Bogus=1"]),
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains("not supported: 'Bogus=1'"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn a_partition_update_with_a_malformed_number_fails_before_connecting() {
        let addr = crate::mock_controller::unreachable_addr().await;
        for (bad, key) in [
            (vec!["MaxNodes=abc"], "MaxNodes"),
            (vec!["MaxNodes=UNLIMITED", "MaxNodes=abc"], "MaxNodes"),
            (vec!["MinNodes=two"], "MinNodes"),
            (vec!["PriorityTier=high"], "PriorityTier"),
        ] {
            let mut args = vec!["PartitionName=gpu", "MaxTime=12:00:00"];
            args.extend(bad);
            let err = parse_and_update(&format!("http://{addr}"), &p(&args))
                .await
                .unwrap_err();
            assert!(
                err.to_string()
                    .contains(&format!("invalid value for {key}=")),
                "{err}"
            );
        }
    }

    #[test]
    fn partition_limit_keys_parse_slurm_inline_values() {
        let mut limits = PartitionLimitArgs::default();
        for (key, value) in [
            ("maxcpuspernode", "64"),
            ("maxtrespernode", "cpu=64, mem=131072,gres/gpu:a100=2"),
            ("maxmempernode", "65536"),
            ("defmempercpu", "UNLIMITED"),
        ] {
            assert!(limits.parse_key(key, value).unwrap(), "{key}");
        }
        assert_eq!(
            limits,
            PartitionLimitArgs {
                max_cpus_per_node: Some(64),
                max_tres_per_node: Some(HashMap::from([
                    ("cpu".to_string(), 64),
                    ("mem".to_string(), 131_072),
                    ("gres/gpu:a100".to_string(), 2),
                ])),
                max_mem_per_node: Some(65_536),
                def_mem_per_cpu: Some(0),
                ..Default::default()
            }
        );

        assert!(!limits.parse_key("maxnodes", "4").unwrap());
        assert!(limits.parse_key("maxmempercpu", "lots").is_err());
        assert!(limits.parse_key("maxtrespernode", "cpu").is_err());
        assert!(limits.parse_key("maxtrespernode", "cpu=x").is_err());

        let mut clear = PartitionLimitArgs::default();
        assert!(clear.parse_key("maxtrespernode", "").unwrap());
        assert_eq!(clear.max_tres_per_node, Some(HashMap::new()));
    }

    #[test]
    fn partition_limit_keys_parse_def_cpu_per_gpu() {
        let mut limits = PartitionLimitArgs::default();
        assert!(limits.parse_key("defcpupergpu", "4").unwrap());
        assert_eq!(limits.def_cpu_per_gpu, Some(4));
    }

    #[test]
    fn show_partition_prints_limits_in_slurm_spelling() {
        let plain = spur_proto::proto::PartitionInfo::default();
        assert_eq!(
            partition_limit_lines(&plain),
            [
                "MaxCPUsPerNode=UNLIMITED MaxTRESPerNode=UNLIMITED".to_string(),
                "DefMemPerNode=UNLIMITED MaxMemPerNode=UNLIMITED".to_string(),
            ]
        );

        let capped = spur_proto::proto::PartitionInfo {
            max_cpus_per_node: Some(64),
            max_tres_per_node: HashMap::from([
                ("mem".to_string(), 131_072),
                ("cpu".to_string(), 64),
            ]),
            def_mem_per_cpu: Some(1024),
            max_mem_per_cpu: Some(2048),
            ..Default::default()
        };
        assert_eq!(
            partition_limit_lines(&capped),
            [
                "MaxCPUsPerNode=64 MaxTRESPerNode=cpu=64,mem=131072".to_string(),
                "DefMemPerCPU=1024 MaxMemPerCPU=2048".to_string(),
            ]
        );
    }

    #[test]
    fn show_partition_prints_def_cpu_per_gpu_when_set() {
        let part = |def_cpu_per_gpu| spur_proto::proto::PartitionInfo {
            def_cpu_per_gpu,
            ..Default::default()
        };
        let set = partition_limit_lines(&part(Some(4)));
        assert!(set[1].contains("DefCpuPerGPU=4"), "{set:?}");
        let unset = partition_limit_lines(&part(None));
        assert!(!unset[1].contains("DefCpuPerGPU"), "{unset:?}");
    }

    #[test]
    fn max_tres_per_node_unlimited_clears_every_cap() {
        for value in ["UNLIMITED", "unlimited", ""] {
            let req = partition_update_request(&p(&[
                "PartitionName=gpu",
                &format!("MaxTRESPerNode={value}"),
            ]))
            .unwrap();
            assert!(req.set_max_tres_per_node, "{value}");
            assert!(req.max_tres_per_node.is_empty(), "{value}");
        }
    }

    #[test]
    fn max_tres_per_node_keys_are_case_insensitive_but_keep_the_gpu_type() {
        let mut limits = PartitionLimitArgs::default();
        limits
            .parse_key(
                "maxtrespernode",
                "CPU=64,Mem=1024,GRES/GPU=8,Gres/Gpu:MI300X=4,License=1",
            )
            .unwrap();
        assert_eq!(
            limits.max_tres_per_node,
            Some(HashMap::from([
                ("cpu".to_string(), 64),
                ("mem".to_string(), 1024),
                ("gres/gpu".to_string(), 8),
                ("gres/gpu:MI300X".to_string(), 4),
                ("License".to_string(), 1),
            ]))
        );
    }

    #[test]
    fn max_cpus_per_node_equal_to_the_map_cpu_cap_is_dropped() {
        let req = partition_update_request(&p(&[
            "PartitionName=gpu",
            "MaxCPUsPerNode=64",
            "MaxTRESPerNode=cpu=64,mem=1024",
        ]))
        .unwrap();
        assert_eq!(req.max_cpus_per_node, None);
        assert_eq!(req.max_tres_per_node.get("cpu"), Some(&64));

        let created = parse_partition_create_params(&p(&[
            "PartitionName=gpu",
            "MaxTRESPerNode=CPU=64",
            "MaxCPUsPerNode=64",
        ]))
        .unwrap();
        assert_eq!(created.limits.max_cpus_per_node, None);
    }

    #[test]
    fn max_cpus_per_node_differing_from_the_map_cpu_cap_is_still_rejected() {
        let req = partition_update_request(&p(&[
            "PartitionName=gpu",
            "MaxCPUsPerNode=32",
            "MaxTRESPerNode=cpu=64",
        ]))
        .unwrap();
        assert_eq!(req.max_cpus_per_node, Some(32));
        let err = spur_core::partition_limits::fold_max_cpus_per_node(
            req.max_tres_per_node.into_iter().collect(),
            req.max_cpus_per_node,
        )
        .unwrap_err();
        assert!(err.contains("set only one"), "{err}");
    }

    #[test]
    fn show_partition_limit_lines_parse_back_to_the_same_limits() {
        let part = spur_proto::proto::PartitionInfo {
            max_cpus_per_node: Some(64),
            max_tres_per_node: HashMap::from([
                ("cpu".to_string(), 64),
                ("mem".to_string(), 131_072),
                ("gres/gpu:MI300X".to_string(), 4),
            ]),
            def_mem_per_cpu: Some(1024),
            max_mem_per_cpu: Some(2048),
            def_cpu_per_gpu: Some(4),
            ..Default::default()
        };
        let mut params = vec!["PartitionName=gpu".to_string()];
        params.extend(
            partition_limit_lines(&part)
                .iter()
                .flat_map(|line| line.split_whitespace().map(str::to_string)),
        );

        let req = partition_update_request(&params).unwrap();
        assert!(req.set_max_tres_per_node);
        assert_eq!(req.max_tres_per_node, part.max_tres_per_node);
        assert_eq!(req.max_cpus_per_node, None);
        assert_eq!(req.def_mem_per_cpu, Some(1024));
        assert_eq!(req.max_mem_per_cpu, Some(2048));
        assert_eq!(req.def_cpu_per_gpu, Some(4));

        let created = parse_partition_create_params(&params).unwrap();
        assert_eq!(
            created.limits.max_tres_per_node,
            Some(part.max_tres_per_node.clone())
        );
        assert_eq!(created.limits.max_cpus_per_node, None);
        assert_eq!(created.limits.def_cpu_per_gpu, Some(4));

        let mut plain = vec!["PartitionName=gpu".to_string()];
        plain.extend(
            partition_limit_lines(&spur_proto::proto::PartitionInfo::default())
                .iter()
                .flat_map(|line| line.split_whitespace().map(str::to_string)),
        );
        let cleared = partition_update_request(&plain).unwrap();
        assert!(cleared.set_max_tres_per_node);
        assert!(cleared.max_tres_per_node.is_empty());
        assert_eq!(cleared.max_cpus_per_node, Some(0));
    }

    #[test]
    fn scontrol_show_job_prints_the_cluster() {
        use spur_proto::proto::{JobInfo, K8sClusterInfo};
        let ready = JobInfo {
            k8s: Some(K8sClusterInfo {
                name: "train".into(),
                distro: "k0s".into(),
                phase: "ready".into(),
                control_plane_nodes: vec!["n1".into(), "n2".into(), "n3".into()],
                api_endpoint: "https://10.0.0.1:6443".into(),
            }),
            ..Default::default()
        };
        let out = format_job_detail(&ready);
        assert!(
            out.ends_with(
                "   K8sCluster=train K8sDistro=k0s K8sPhase=ready \
                 K8sControlPlane=n1,n2,n3 K8sApi=https://10.0.0.1:6443\n\n"
            ),
            "{out}"
        );

        let no_record = JobInfo {
            k8s: Some(K8sClusterInfo {
                name: "train".into(),
                distro: "k0s".into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(
            format_job_detail(&no_record).ends_with(
                "   K8sCluster=train K8sDistro=k0s K8sPhase=(null) \
                 K8sControlPlane=(null) K8sApi=(null)\n\n"
            ),
            "{}",
            format_job_detail(&no_record)
        );
    }

    #[test]
    fn scontrol_show_job_without_a_cluster_is_unchanged() {
        let out = format_job_detail(&spur_proto::proto::JobInfo::default());
        assert!(!out.contains("K8s"), "{out}");
    }

    #[tokio::test]
    #[serial_test::serial(env_injection)]
    async fn requeue_sends_the_callers_credential() {
        let env = crate::env_defaults::EnvGuard::new();
        env.set("SPUR_AUTH_PLUGIN", "jwt");
        env.set("SPUR_AUTH_TOKEN", "test-jwt-token");
        let (addr, capture) = crate::mock_controller::spawn().await;
        let controller = format!("http://{addr}");

        requeue(&controller, 7, false).await.unwrap();
        requeue(&controller, 7, true).await.unwrap();

        assert_eq!(capture.authorizations(), vec!["Bearer test-jwt-token"; 2]);
    }
}
