// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use crate::env_defaults::{
    apply_csv, apply_num_opt_nonzero, apply_parsed_opt, apply_str, apply_string, env_first,
    was_cli_set,
};
use crate::k8s_job_opts::K8sFlagError;
use crate::resource_opts::{
    option_source, requests_gpus, require_gpus, surviving, CPU_CONFLICT, MEM_CONFLICT,
};
use anyhow::{bail, Context, Result};
use clap::parser::ValueSource;
use clap::{ArgMatches, CommandFactory, FromArgMatches, Parser};
use spur_core::script_placement::ScriptPlacement;
use spur_proto::proto::{GetJobRequest, JobSpec, JobState, SubmitJobRequest};

/// Submit a batch job script.
#[derive(Parser, Debug)]
#[command(name = "sbatch", about = "Submit a batch job script")]
pub struct SbatchArgs {
    // Precedence is CLI > env > #SBATCH directive, matching Slurm;
    // `resolve_sbatch_args` enforces it. Env defaults are resolved by
    // `resolve_sbatch_env` rather than clap's `env` attribute, which accepts
    // only one variable name per flag and so cannot honor the `SPUR_*` twins.
    // `overrides_with = "self"` gives repeated flags last-wins semantics (gres
    // included). The remaining Vec args (licenses, container_mounts,
    // container_env) have no `overrides_with` because they accumulate by design.
    /// Job name
    #[arg(short = 'J', long, overrides_with = "job_name")]
    pub job_name: Option<String>,

    /// Partition
    #[arg(short = 'p', long, overrides_with = "partition")]
    pub partition: Option<String>,

    /// Account
    #[arg(short = 'A', long, overrides_with = "account")]
    pub account: Option<String>,

    /// Number of nodes
    #[arg(short = 'N', long, default_value = "1", overrides_with = "nodes")]
    pub nodes: u32,

    /// Number of tasks (default: one per node)
    #[arg(short = 'n', long, overrides_with = "ntasks")]
    pub ntasks: Option<u32>,

    /// Tasks per node
    #[arg(long, overrides_with = "ntasks_per_node")]
    pub ntasks_per_node: Option<u32>,

    /// CPUs per task
    #[arg(
        short = 'c',
        long,
        overrides_with = "cpus_per_task",
        value_parser = clap::value_parser!(u32).range(1..)
    )]
    pub cpus_per_task: Option<u32>,

    /// Memory per node (e.g., "4G", "4096M", "4096")
    #[arg(long, overrides_with = "mem")]
    pub mem: Option<String>,

    /// Memory per CPU
    #[arg(long, overrides_with = "mem_per_cpu")]
    pub mem_per_cpu: Option<String>,

    /// CPUs per allocated GPU
    #[arg(long, overrides_with = "cpus_per_gpu", value_parser = clap::value_parser!(u32).range(1..))]
    pub cpus_per_gpu: Option<u32>,

    /// Memory per allocated GPU (e.g., "8G")
    #[arg(long, overrides_with = "mem_per_gpu")]
    pub mem_per_gpu: Option<String>,

    /// Generic resources (e.g., "gpu:4", "gpu:mi300x:8")
    // Matches Slurm: `value_delimiter` keeps a single comma-list cumulative,
    // while `overrides_with` makes a repeated --gres replace instead of append.
    #[arg(long, value_delimiter = ',', overrides_with = "gres")]
    pub gres: Vec<String>,

    /// Licenses (e.g., "fluent:5", "matlab:1")
    #[arg(short = 'L', long)]
    pub licenses: Vec<String>,

    /// GPUs total across the job (e.g., "4" or "mi300x:4")
    #[arg(short = 'G', long, overrides_with = "gpus")]
    pub gpus: Option<String>,

    /// GPUs per node
    #[arg(long, overrides_with = "gpus_per_node")]
    pub gpus_per_node: Option<String>,

    /// GPUs per task
    #[arg(long, overrides_with = "gpus_per_task")]
    pub gpus_per_task: Option<String>,

    /// Time limit (e.g., "4:00:00", "1-00:00:00")
    #[arg(short = 't', long, overrides_with = "time")]
    pub time: Option<String>,

    /// Minimum time limit
    #[arg(long, overrides_with = "time_min")]
    pub time_min: Option<String>,

    /// Working directory
    #[arg(short = 'D', long, overrides_with = "chdir")]
    pub chdir: Option<String>,

    /// Stdout file
    #[arg(short = 'o', long, overrides_with = "output")]
    pub output: Option<String>,

    /// Stderr file
    #[arg(short = 'e', long, overrides_with = "error")]
    pub error: Option<String>,

    /// QoS
    #[arg(short = 'q', long, overrides_with = "qos")]
    pub qos: Option<String>,

    /// Job dependency (e.g., "afterok:123")
    #[arg(short = 'd', long, overrides_with = "dependency")]
    pub dependency: Option<String>,

    /// Node list
    #[arg(
        short = 'w',
        long,
        overrides_with_all = ["nodelist", "nodefile"]
    )]
    pub nodelist: Option<String>,

    /// Read the node list from a file
    #[arg(
        short = 'F',
        long,
        overrides_with_all = ["nodelist", "nodefile"]
    )]
    pub nodefile: Option<String>,

    /// Exclude nodes
    #[arg(short = 'x', long, overrides_with = "exclude")]
    pub exclude: Option<String>,

    /// Required node features and GPU predicates: gpu.<field><op><value>, same(gpu.<field>)
    #[arg(short = 'C', long, overrides_with = "constraint")]
    pub constraint: Option<String>,

    /// Target a named reservation
    #[arg(long, overrides_with = "reservation")]
    pub reservation: Option<String>,

    /// Job array (e.g., "0-99%10")
    #[arg(short = 'a', long, overrides_with = "array")]
    pub array: Option<String>,

    /// Task distribution (block, cyclic, plane, arbitrary)
    #[arg(short = 'm', long, overrides_with = "distribution")]
    pub distribution: Option<String>,

    /// Heterogeneous job component index (0 = first component)
    #[arg(long, overrides_with = "het_group")]
    pub het_group: Option<u32>,

    /// Burst buffer spec ("capacity=NNN;stage_in:cmd;stage_out:cmd"); capacity in GB
    #[arg(long, overrides_with = "bb")]
    pub bb: Option<String>,

    /// Earliest start time (ISO 8601, e.g. "2026-03-22T10:00:00Z" or "now+1hour")
    #[arg(long, overrides_with = "begin")]
    pub begin: Option<String>,

    /// Cancel if still pending after this time (ISO 8601)
    #[arg(long, overrides_with = "deadline")]
    pub deadline: Option<String>,

    /// Spread job across least-loaded nodes
    #[arg(long, overrides_with = "spread_job")]
    pub spread_job: bool,

    /// Prefer topology locality (tree/block); none skips the hint. Explicit same-fabric constraints still apply.
    #[arg(long, overrides_with = "topology")]
    pub topology: Option<String>,

    /// Most leaf switches for the allocation, and the longest to wait for them (count[@time])
    #[arg(long, overrides_with = "switches")]
    pub switches: Option<String>,

    /// Output file open mode: "truncate" (default) or "append"
    #[arg(long, overrides_with = "open_mode")]
    pub open_mode: Option<String>,

    /// MPI type (none, pmix)
    #[arg(long, default_value = "none", overrides_with = "mpi")]
    pub mpi: String,

    /// Where the batch script runs: auto, batch-host, or all-nodes (default: the cluster's setting)
    #[arg(long, overrides_with = "script_placement")]
    pub script_placement: Option<ScriptPlacement>,

    /// Allow requeue
    #[arg(long, overrides_with_all = ["requeue", "no_requeue"])]
    pub requeue: bool,

    /// Do not requeue
    #[arg(long, overrides_with_all = ["requeue", "no_requeue"])]
    pub no_requeue: bool,

    /// Exclusive node access
    #[arg(long, overrides_with = "exclusive")]
    pub exclusive: bool,

    /// Hold job
    #[arg(short = 'H', long, overrides_with = "hold")]
    pub hold: bool,

    /// Comment
    #[arg(long, overrides_with = "comment")]
    pub comment: Option<String>,

    /// Mail notification type (comma-separated: BEGIN,END,FAIL,ALL)
    #[arg(long, overrides_with = "mail_type")]
    pub mail_type: Option<String>,

    /// Mail notification user/address
    #[arg(long, overrides_with = "mail_user")]
    pub mail_user: Option<String>,

    /// Export environment variables
    #[arg(long, default_value = "ALL", overrides_with = "export")]
    pub export: String,

    // Container
    /// Container image (OCI ref or squashfs path)
    #[arg(long, overrides_with = "container_image")]
    pub container_image: Option<String>,

    /// Container mounts, repeatable or comma-separated ("/src:/dst:ro", "tmpfs:/dst:size=1G")
    #[arg(long)]
    pub container_mounts: Vec<String>,

    /// Working directory inside the container
    #[arg(long, overrides_with = "container_workdir")]
    pub container_workdir: Option<String>,

    /// Named container (persists across jobs)
    #[arg(long, overrides_with = "container_name")]
    pub container_name: Option<String>,

    /// Read-only container rootfs (not yet implemented; rejected at submission)
    #[arg(long, overrides_with = "container_readonly")]
    pub container_readonly: bool,

    /// Mount user home directory in container
    #[arg(long, overrides_with = "container_mount_home")]
    pub container_mount_home: bool,

    /// Set environment variable inside container (KEY=VAL)
    #[arg(long)]
    pub container_env: Vec<String>,

    /// Shell command run inside the container before the job script
    #[arg(long, overrides_with = "container_entrypoint")]
    pub container_entrypoint: Option<String>,

    /// Remap user to root inside container
    #[arg(long, overrides_with = "container_remap_root")]
    pub container_remap_root: bool,

    /// Mount the node's credential mint socket into the container, so a nested
    /// srun there can authenticate (anything in the container can then act on
    /// the cluster as you)
    #[arg(long, overrides_with = "container_auth_socket")]
    pub container_auth_socket: bool,

    /// Controller address
    #[arg(
        long,
        env = "SPUR_CONTROLLER_ADDR",
        default_value = "http://localhost:6817",
        overrides_with = "controller"
    )]
    pub controller: String,

    /// Print only the job ID on success
    #[arg(long)]
    pub parsable: bool,

    /// Block until the job terminates; exit code reflects the job outcome
    #[arg(short = 'W', long)]
    pub wait: bool,

    /// Wrap the given command in a minimal shell script (mutually exclusive with a script file)
    #[arg(long, conflicts_with = "script")]
    pub wrap: Option<String>,

    /// The batch script file
    pub script: Option<String>,

    /// Arguments passed to the batch script as $1, $2, etc.
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    pub script_args: Vec<String>,

    #[command(flatten)]
    pub k8s_job: crate::k8s_job_opts::K8sJobArgs,
}

#[derive(Debug, PartialEq)]
enum BodySource {
    Wrap(String),
    File(String),
    Stdin,
    K8sWait,
}

/// A cluster job whose stdin carries nothing (or only whitespace, as `echo |` sends) has no
/// script to run, so it waits like one with no script at all.
fn script_from_stdin(content: String, k8s: bool) -> String {
    if content.trim().is_empty() && k8s {
        return crate::k8s_job_opts::WAIT_SCRIPT.to_string();
    }
    content
}

/// Decide where the batch script body comes from.
///
/// `--wrap` wins; else a script file; else stdin (when piped); else, on a terminal, a cluster
/// job's built-in wait script or an error.
fn choose_body_source(
    wrap: Option<String>,
    script: Option<String>,
    k8s: bool,
    stdin_is_terminal: bool,
) -> Result<BodySource> {
    match (wrap, script) {
        (Some(cmd), _) => Ok(BodySource::Wrap(cmd)),
        (None, Some(path)) => Ok(BodySource::File(path)),
        (None, None) if stdin_is_terminal && k8s => Ok(BodySource::K8sWait),
        (None, None) if stdin_is_terminal => bail!("sbatch: no script file specified"),
        (None, None) => Ok(BodySource::Stdin),
    }
}

fn wrap_command_body(cmd: &str) -> String {
    format!("#!/bin/sh\n# This script was created by sbatch --wrap.\n\n{cmd}\n")
}

/// Parse #SBATCH directives from a script, returning them as argv-style strings.
pub fn parse_sbatch_directives(script: &str) -> Vec<String> {
    let mut args = Vec::new();
    for line in script.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("#SBATCH") {
            let rest = rest.trim();
            if !rest.is_empty() {
                // Split on whitespace, preserving quoted strings
                args.extend(shell_split(rest));
            }
        }
        // Also parse #PBS for migration
        if let Some(rest) = trimmed.strip_prefix("#PBS") {
            let rest = rest.trim();
            if !rest.is_empty() {
                if let Some(converted) = convert_pbs_to_sbatch(rest) {
                    args.extend(shell_split(&converted));
                }
            }
        }
        // Stop at first non-comment, non-blank, non-shebang line
        if !trimmed.is_empty() && !trimmed.starts_with('#') && !trimmed.starts_with("#!/") {
            break;
        }
    }
    args
}

/// Resolve `SbatchArgs` with Slurm precedence: CLI > env > #SBATCH directive >
/// default.
///
/// Directives fed as argv are tagged `CommandLine` and so cannot be
/// distinguished from real CLI args in a single parse. We therefore parse CLI
/// and directives separately and merge per field, keeping the CLI value when
/// set, else the directive. Env is applied last over that merge, but only to
/// fields the CLI did not set — which lands each field on exactly one of
/// CLI, env, directive, in that order.
pub fn resolve_sbatch_args(
    directives: &[String],
    cli_args: &[String],
) -> clap::error::Result<SbatchArgs> {
    let cli_matches = SbatchArgs::command().try_get_matches_from(cli_args)?;
    let cli = SbatchArgs::from_arg_matches(&cli_matches)?;

    let mut directive_argv = vec!["sbatch".to_string()];
    directive_argv.extend(directives.iter().cloned());
    let dir_matches = SbatchArgs::command().try_get_matches_from(&directive_argv)?;
    refuse_client_side_directives(&dir_matches)?;
    let dir = SbatchArgs::from_arg_matches(&dir_matches)?;

    let mut resolved = merge_resolved(&cli_matches, cli, dir);
    resolve_sbatch_env(&cli_matches, &mut resolved)?;
    resolve_option_conflicts(&cli_matches, &mut resolved)
        .map_err(|e| clap_err(clap::error::ErrorKind::ArgumentConflict, e))?;
    let layout = crate::k8s_job_opts::Layout::new(
        resolved.nodes,
        effective_ntasks(resolved.ntasks, resolved.ntasks_per_node, resolved.nodes),
        resolved.ntasks_per_node,
    );
    resolved
        .k8s_job
        .resolve(layout)
        .map_err(K8sFlagError::into_clap)?;
    Ok(resolved)
}

/// Wrap an anyhow error from a Slurm option-source/conflict check as a clap
/// error so it exits through the same path as `resolve_sbatch_args`'s other
/// failures (usage error to stderr, exit code 2).
/// Options that steer the `sbatch` client itself rather than describe the job, so a
/// script must not set them: `--controller` picks where the caller's credential is sent,
/// and a script path or `--wrap` would replace the body being submitted. A script can
/// come from anywhere (`curl ... | sbatch`), so these come only from the command line or
/// the environment. Slurm has no such directives either.
const CLIENT_SIDE_OPTIONS: &[(&str, &str)] = &[
    ("controller", "--controller"),
    ("script", "a script path"),
    ("wrap", "--wrap"),
];

fn refuse_client_side_directives(directive_matches: &ArgMatches) -> clap::error::Result<()> {
    for (id, shown) in CLIENT_SIDE_OPTIONS {
        if directive_matches.value_source(id) == Some(ValueSource::CommandLine) {
            let elsewhere = if *id == "controller" {
                " or in SPUR_CONTROLLER_ADDR"
            } else {
                ""
            };
            return Err(clap_err(
                clap::error::ErrorKind::ArgumentConflict,
                anyhow::anyhow!(
                    "sbatch: {shown} cannot be set in an #SBATCH line; \
                     give it on the command line{elsewhere}"
                ),
            ));
        }
    }
    Ok(())
}

fn clap_err(kind: clap::error::ErrorKind, e: anyhow::Error) -> clap::Error {
    clap::Error::raw(kind, format!("{e}\n"))
}

const CPUS_PER_GPU_ENV: &[&str] = &["SBATCH_CPUS_PER_GPU"];
const MEM_PER_GPU_ENV: &[&str] = &["SBATCH_MEM_PER_GPU"];
const MEM_ENV: &[&str] = &["SPUR_MEM_PER_NODE", "SBATCH_MEM"];
const MEM_PER_CPU_ENV: &[&str] = &["SPUR_MEM_PER_CPU", "SBATCH_MEM_PER_CPU"];

const MEM_ENV_CONFLICT: &str =
    "SBATCH_MEM, SBATCH_MEM_PER_CPU, and SBATCH_MEM_PER_GPU are mutually exclusive";

/// Apply `SBATCH_*`/`SPUR_*` env-var defaults, after the directive merge, to any
/// flag not set on the command line (see crate AGENTS.md for the output-twin exclusions).
fn resolve_sbatch_env(matches: &ArgMatches, args: &mut SbatchArgs) -> clap::error::Result<()> {
    crate::switches::apply_env(
        matches,
        &mut args.switches,
        &["SPUR_REQ_SWITCH", "SBATCH_REQ_SWITCH"],
        &["SPUR_WAIT4SWITCH", "SBATCH_WAIT4SWITCH"],
    );
    apply_str(
        matches,
        "job_name",
        &["SBATCH_JOB_NAME"],
        &mut args.job_name,
    );
    apply_str(
        matches,
        "partition",
        &["SPUR_PARTITION", "SBATCH_PARTITION"],
        &mut args.partition,
    );
    apply_str(
        matches,
        "account",
        &["SPUR_ACCOUNT", "SBATCH_ACCOUNT"],
        &mut args.account,
    );
    apply_str(matches, "mem", MEM_ENV, &mut args.mem);
    apply_str(
        matches,
        "mem_per_cpu",
        MEM_PER_CPU_ENV,
        &mut args.mem_per_cpu,
    );
    apply_num_opt_nonzero(
        matches,
        "cpus_per_gpu",
        CPUS_PER_GPU_ENV,
        "--cpus-per-gpu",
        &mut args.cpus_per_gpu,
    )
    .map_err(|e| clap_err(clap::error::ErrorKind::ValueValidation, e))?;
    apply_str(
        matches,
        "mem_per_gpu",
        MEM_PER_GPU_ENV,
        &mut args.mem_per_gpu,
    );
    apply_csv(
        matches,
        "gres",
        &["SPUR_GRES", "SBATCH_GRES"],
        &mut args.gres,
    );
    apply_str(
        matches,
        "time",
        &["SPUR_TIMELIMIT", "SBATCH_TIMELIMIT"],
        &mut args.time,
    );
    apply_str(
        matches,
        "output",
        &["SPUR_OUTPUT", "SBATCH_OUTPUT"],
        &mut args.output,
    );
    apply_str(
        matches,
        "error",
        &["SPUR_ERROR", "SBATCH_ERROR"],
        &mut args.error,
    );
    apply_str(matches, "qos", &["SPUR_QOS", "SBATCH_QOS"], &mut args.qos);
    apply_str(
        matches,
        "exclude",
        &["SPUR_EXCLUDE", "SBATCH_EXCLUDE"],
        &mut args.exclude,
    );
    apply_str(
        matches,
        "constraint",
        &["SPUR_CONSTRAINT", "SBATCH_CONSTRAINT"],
        &mut args.constraint,
    );
    apply_str(
        matches,
        "reservation",
        &["SPUR_RESERVATION", "SBATCH_RESERVATION"],
        &mut args.reservation,
    );
    apply_str(
        matches,
        "distribution",
        &["SPUR_DISTRIBUTION", "SBATCH_DISTRIBUTION"],
        &mut args.distribution,
    );
    apply_string(
        matches,
        "export",
        &["SPUR_EXPORT", "SBATCH_EXPORT"],
        &mut args.export,
    );
    apply_parsed_opt(
        matches,
        "script_placement",
        &["SPUR_SCRIPT_PLACEMENT", "SBATCH_SCRIPT_PLACEMENT"],
        &mut args.script_placement,
    )
    .map_err(|e| clap_err(clap::error::ErrorKind::ValueValidation, e))?;

    // --nodelist and --nodefile are two spellings of one choice, so the env
    // nodelist has to displace a directive nodefile to actually take effect,
    // and must stay out of the way when either spelling came from the CLI.
    if !was_cli_set(matches, "nodelist") && !was_cli_set(matches, "nodefile") {
        if let Some(nodelist) = env_first(&["SBATCH_NODELIST"]) {
            args.nodelist = Some(nodelist);
            args.nodefile = None;
        }
    }

    Ok(())
}

/// Resolve the CPU and memory per-GPU conflict groups with Slurm's
/// option-source rule: two explicit (CLI/directive) or two env sources in the
/// same group is an error; one explicit source silently drops any env ones.
fn resolve_option_conflicts(matches: &ArgMatches, args: &mut SbatchArgs) -> Result<()> {
    let src = |id: &str, env: &[&str], set: bool| option_source(was_cli_set(matches, id), env, set);

    // `cpus_per_task` has no input env var here (only `cpus_per_gpu` does), so
    // an env-vs-env conflict in this group can never fire; `CPU_CONFLICT`
    // covers both arguments.
    let keep = surviving(
        &[
            src("cpus_per_task", &[], args.cpus_per_task.is_some()),
            src(
                "cpus_per_gpu",
                CPUS_PER_GPU_ENV,
                args.cpus_per_gpu.is_some(),
            ),
        ],
        CPU_CONFLICT,
        CPU_CONFLICT,
    )?;
    if !keep[0] {
        args.cpus_per_task = None;
    }
    if !keep[1] {
        args.cpus_per_gpu = None;
    }

    let keep = surviving(
        &[
            src("mem", MEM_ENV, args.mem.is_some()),
            src("mem_per_cpu", MEM_PER_CPU_ENV, args.mem_per_cpu.is_some()),
            src("mem_per_gpu", MEM_PER_GPU_ENV, args.mem_per_gpu.is_some()),
        ],
        MEM_CONFLICT,
        MEM_ENV_CONFLICT,
    )?;
    if !keep[0] {
        args.mem = None;
    }
    if !keep[1] {
        args.mem_per_cpu = None;
    }
    if !keep[2] {
        args.mem_per_gpu = None;
    }

    Ok(())
}

/// True when neither the CLI nor an env var set the field. `value_source` is
/// `None` for absent args with no default, which counts the same as a default.
///
/// `--controller` is the one flag clap still resolves from the environment
/// itself, so the `EnvVariable` arm keeps `SPUR_CONTROLLER_ADDR` ahead of a
/// `#SBATCH` directive.
fn is_default(matches: &clap::ArgMatches, id: &str) -> bool {
    !matches!(
        matches.value_source(id),
        Some(ValueSource::CommandLine) | Some(ValueSource::EnvVariable)
    )
}

/// Merge CLI over directive values. `resolve_sbatch_env` then layers env
/// between the two, so the merge only has to prefer the CLI value when present.
fn merge_resolved(cli_matches: &clap::ArgMatches, cli: SbatchArgs, dir: SbatchArgs) -> SbatchArgs {
    let mut out = cli;

    macro_rules! fallback {
        ($field:ident, $id:literal) => {
            if is_default(cli_matches, $id) {
                out.$field = dir.$field;
            }
        };
    }

    fallback!(job_name, "job_name");
    fallback!(partition, "partition");
    fallback!(account, "account");
    fallback!(nodes, "nodes");
    fallback!(ntasks, "ntasks");
    fallback!(ntasks_per_node, "ntasks_per_node");
    fallback!(cpus_per_task, "cpus_per_task");
    fallback!(mem, "mem");
    fallback!(mem_per_cpu, "mem_per_cpu");
    fallback!(cpus_per_gpu, "cpus_per_gpu");
    fallback!(mem_per_gpu, "mem_per_gpu");
    fallback!(gpus, "gpus");
    fallback!(gpus_per_node, "gpus_per_node");
    fallback!(gpus_per_task, "gpus_per_task");
    fallback!(time, "time");
    fallback!(time_min, "time_min");
    fallback!(chdir, "chdir");
    fallback!(output, "output");
    fallback!(error, "error");
    fallback!(qos, "qos");
    fallback!(dependency, "dependency");
    if is_default(cli_matches, "nodelist") && is_default(cli_matches, "nodefile") {
        out.nodelist = dir.nodelist;
        out.nodefile = dir.nodefile;
    }
    fallback!(exclude, "exclude");
    fallback!(constraint, "constraint");
    fallback!(reservation, "reservation");
    fallback!(array, "array");
    fallback!(distribution, "distribution");
    fallback!(het_group, "het_group");
    fallback!(bb, "bb");
    fallback!(begin, "begin");
    fallback!(deadline, "deadline");
    fallback!(spread_job, "spread_job");
    fallback!(topology, "topology");
    let cli_switches = out
        .switches
        .take()
        .filter(|_| !is_default(cli_matches, "switches"));
    out.switches = crate::switches::merge(cli_switches.as_deref(), dir.switches.as_deref());
    fallback!(open_mode, "open_mode");
    fallback!(mpi, "mpi");
    fallback!(script_placement, "script_placement");
    // `--requeue` and `--no-requeue` are two spellings of one choice, same as
    // nodelist/nodefile: an explicit command-line answer of either spelling wins.
    if is_default(cli_matches, "requeue") && is_default(cli_matches, "no_requeue") {
        out.requeue = dir.requeue;
        out.no_requeue = dir.no_requeue;
    }
    fallback!(exclusive, "exclusive");
    fallback!(hold, "hold");
    fallback!(comment, "comment");
    fallback!(mail_type, "mail_type");
    fallback!(mail_user, "mail_user");
    fallback!(export, "export");
    fallback!(container_image, "container_image");
    fallback!(container_workdir, "container_workdir");
    fallback!(container_name, "container_name");
    fallback!(container_readonly, "container_readonly");
    fallback!(container_mount_home, "container_mount_home");
    fallback!(container_entrypoint, "container_entrypoint");
    fallback!(container_remap_root, "container_remap_root");
    fallback!(container_auth_socket, "container_auth_socket");
    fallback!(wait, "wait");
    fallback!(controller, "controller");
    fallback!(script, "script");
    out.k8s_job
        .merge_under(|id| !is_default(cli_matches, id), dir.k8s_job);
    // gres replaces rather than accumulates, so it merges like the scalars.
    fallback!(gres, "gres");

    // These repeatable options accumulate directive then CLI values by design.
    out.licenses = concat_vec(dir.licenses, std::mem::take(&mut out.licenses));
    out.container_mounts = concat_vec(
        dir.container_mounts,
        std::mem::take(&mut out.container_mounts),
    );
    out.container_env = concat_vec(dir.container_env, std::mem::take(&mut out.container_env));

    out
}

fn concat_vec(mut directive: Vec<String>, mut cli: Vec<String>) -> Vec<String> {
    directive.append(&mut cli);
    directive
}

/// Basic shell word splitting (handles simple quoting).
fn shell_split(s: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut in_double = false;

    for c in s.chars() {
        match c {
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            ' ' | '\t' if !in_single && !in_double => {
                if !current.is_empty() {
                    words.push(std::mem::take(&mut current));
                }
            }
            _ => current.push(c),
        }
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
}

/// Convert a PBS directive to sbatch equivalent (best-effort).
fn convert_pbs_to_sbatch(pbs_arg: &str) -> Option<String> {
    let parts: Vec<&str> = pbs_arg.splitn(2, ' ').collect();
    let flag = parts[0].trim_start_matches('-');
    let value = parts.get(1).map(|s| s.trim());

    match flag {
        "N" => value.map(|v| format!("--job-name={}", v)),
        "q" => value.map(|v| format!("--partition={}", v)),
        "l" => {
            // PBS resource specs like "walltime=4:00:00" or "nodes=2:ppn=8"
            value.and_then(convert_pbs_resource)
        }
        "o" => value.map(|v| format!("--output={}", v)),
        "e" => value.map(|v| format!("--error={}", v)),
        "A" => value.map(|v| format!("--account={}", v)),
        _ => None,
    }
}

fn convert_pbs_resource(spec: &str) -> Option<String> {
    for part in spec.split(',') {
        let kv: Vec<&str> = part.splitn(2, '=').collect();
        if kv.len() == 2 {
            match kv[0] {
                "walltime" => return Some(format!("--time={}", kv[1])),
                "nodes" => {
                    // "nodes=2:ppn=8" → "--nodes=2 --ntasks-per-node=8"
                    let node_parts: Vec<&str> = kv[1].split(':').collect();
                    let mut result = format!("--nodes={}", node_parts[0]);
                    for np in &node_parts[1..] {
                        if let Some(ppn) = np.strip_prefix("ppn=") {
                            result.push_str(&format!(" --ntasks-per-node={}", ppn));
                        }
                    }
                    return Some(result);
                }
                "mem" => return Some(format!("--mem={}", kv[1])),
                _ => {}
            }
        }
    }
    None
}

/// Parse a `--begin` / `--deadline` value using Slurm's time grammar.
///
/// A specification without a timezone is read in this host's local zone, as
/// Slurm does; see [`spur_core::time_spec`] for the accepted forms.
fn parse_datetime_arg(s: &str) -> Result<chrono::DateTime<chrono::Utc>> {
    Ok(spur_core::time_spec::parse_time_spec(
        s,
        &chrono::Local::now(),
    )?)
}

/// Parse memory string (e.g., "4G", "4096M", "4096") into MB.
pub(crate) fn parse_memory_mb(s: &str) -> Result<u64> {
    let s = s.trim();
    if let Some(gb) = s.strip_suffix('G').or_else(|| s.strip_suffix('g')) {
        let val: f64 = gb.parse().context("invalid memory value")?;
        Ok((val * 1024.0) as u64)
    } else if let Some(mb) = s.strip_suffix('M').or_else(|| s.strip_suffix('m')) {
        Ok(mb.parse().context("invalid memory value")?)
    } else if let Some(kb) = s.strip_suffix('K').or_else(|| s.strip_suffix('k')) {
        let val: u64 = kb.parse().context("invalid memory value")?;
        Ok(val / 1024)
    } else {
        // Default: MB
        Ok(s.parse().context("invalid memory value")?)
    }
}

/// Parse a GPU flag value ("4" or "mi300x:4") into a proto GpuRequest.
pub(crate) fn parse_gpu_flag(value: Option<&str>) -> Result<Option<spur_proto::proto::GpuRequest>> {
    match value {
        Some(v) if !v.is_empty() => {
            let req = spur_core::gpu_request::GpuRequest::parse_flag(v)
                .with_context(|| format!("invalid GPU specification '{v}'"))?;
            Ok(req.as_ref().map(Into::into))
        }
        _ => Ok(None),
    }
}

/// Reject mutually-exclusive GPU flags client-side for a clear early error.
/// A `gpu:` entry in `gres` counts as an implicit per-node request.
pub(crate) fn validate_gpu_flags(
    gpus: bool,
    gpus_per_node: bool,
    gpus_per_task: bool,
    gres: &[String],
) -> Result<()> {
    let gres_gpu = gres
        .iter()
        .filter_map(|g| spur_core::resource::parse_gres(g))
        .any(|(name, _, _)| name == "gpu");
    let count = [gpus, gpus_per_node, gpus_per_task, gres_gpu]
        .iter()
        .filter(|&&b| b)
        .count();
    if count > 1 {
        anyhow::bail!(
            "only one GPU request form (gpus, gpus_per_node, gpus_per_task, or a gpu gres entry) may be set"
        );
    }
    Ok(())
}

/// Resolve a container image name to an absolute squashfs path if possible.
///
/// When an image is imported via `spur image import`, it is stored in the
/// local image directory (e.g., `/var/spool/spur/images` or `~/.spur/images`).
/// By resolving to an absolute path at submit time, compute node agents can
/// find the image directly — this works when the login node and compute nodes
/// share a filesystem (NFS, Lustre, etc.).
///
/// If the image is already an absolute path, or if the local `.sqsh` file
/// cannot be found, the original value is returned unchanged so the agent
/// can attempt its own resolution.
fn resolve_container_image(image: Option<&str>) -> String {
    let image = match image {
        Some(s) if !s.is_empty() => s,
        _ => return String::new(),
    };

    // If already an absolute path, keep as-is
    if image.starts_with('/') {
        return image.to_string();
    }

    // Try to find the .sqsh file in the image directory
    let sanitized = spur_net::oci::image_file_stem(image);

    // Check $SPUR_IMAGE_DIR first, then system default, then user fallback
    let candidates = {
        let mut dirs = Vec::new();
        if let Ok(dir) = std::env::var("SPUR_IMAGE_DIR") {
            if !dir.is_empty() {
                dirs.push(std::path::PathBuf::from(dir));
            }
        }
        dirs.push(std::path::PathBuf::from("/var/spool/spur/images"));
        if let Some(home) = std::env::var_os("HOME") {
            dirs.push(std::path::PathBuf::from(home).join(".spur/images"));
        }
        dirs
    };

    for dir in candidates {
        let path = dir.join(format!("{}.sqsh", sanitized));
        if path.exists() {
            return path.to_string_lossy().into_owned();
        }
    }

    // Not found locally — return original name so agent can try its own lookup
    image.to_string()
}

pub async fn main() -> Result<()> {
    main_with_args(std::env::args().collect()).await
}

/// Identify the script file for `#SBATCH` directive pre-parsing.
///
/// Uses a lightweight clap pre-parse to extract the `script` positional,
/// which is reliable even when trailing `script_args` are present.
fn candidate_script_path(cli_args: &[String]) -> Option<String> {
    let pre = SbatchArgs::try_parse_from(cli_args).ok()?;
    if pre.wrap.is_some() {
        return None;
    }
    pre.script
}

/// The script whose `#SBATCH` lines hold directives: the script file, or a script piped on
/// stdin (`sbatch < job.sh`). A piped script is read here, once, and returned as the second
/// value so the same text becomes the job body.
fn directive_script(
    cli_args: &[String],
    stdin_is_terminal: bool,
    read_stdin: impl FnOnce() -> std::io::Result<String>,
) -> Result<(Option<String>, Option<String>)> {
    if let Some(path) = candidate_script_path(cli_args) {
        return Ok((std::fs::read_to_string(path).ok(), None));
    }
    // `--mpi=list` prints and exits without a script, so stdin must stay unread.
    let piped = !stdin_is_terminal
        && SbatchArgs::try_parse_from(cli_args)
            .is_ok_and(|pre| pre.wrap.is_none() && pre.script.is_none() && pre.mpi != "list");
    if !piped {
        return Ok((None, None));
    }
    let script = read_stdin()?;
    Ok((Some(script.clone()), Some(script)))
}

/// Slurm allocates one task per node unless `-n` is given, so the default
/// scales with `-N` instead of being a fixed 1. `--ntasks-per-node=K` raises
/// that default to `nodes * K`, keeping `SLURM_NTASKS` and accounting in step
/// with the number of tasks actually launched.
pub(crate) fn effective_ntasks(
    ntasks: Option<u32>,
    ntasks_per_node: Option<u32>,
    nodes: u32,
) -> u32 {
    if let Some(n) = ntasks {
        return n;
    }
    // Zero tasks-per-node means "unset" everywhere downstream.
    match ntasks_per_node.filter(|&k| k > 0) {
        Some(k) => nodes.saturating_mul(k),
        None => nodes,
    }
}

/// Default job name: explicit `-J`, else `"wrap"` for wrap-mode, else the
/// script filename, else `"sbatch"` (stdin).
fn default_job_name(job_name: Option<&str>, script: Option<&str>, is_wrap: bool) -> String {
    if let Some(name) = job_name {
        return name.to_string();
    }
    if is_wrap {
        return "wrap".to_string();
    }
    script.unwrap_or("sbatch").to_string()
}

/// Tests' entry point: reads the real stdin when it is the script source.
#[cfg(test)]
pub(crate) fn build_sbatch_job_spec(
    args: SbatchArgs,
    nodelist: Option<String>,
    submit_line: &str,
) -> Result<JobSpec> {
    build_sbatch_job_spec_from(
        args,
        nodelist,
        submit_line,
        std::io::IsTerminal::is_terminal(&std::io::stdin()),
        read_all_stdin,
    )
}

fn read_all_stdin() -> std::io::Result<String> {
    let mut buf = String::new();
    std::io::Read::read_to_string(&mut std::io::stdin(), &mut buf)?;
    Ok(buf)
}

/// `read_stdin` is only called when stdin is the script source, so a caller can supply a fixed
/// one instead of the process's real stdin.
fn build_sbatch_job_spec_from(
    mut args: SbatchArgs,
    nodelist: Option<String>,
    submit_line: &str,
    stdin_is_terminal: bool,
    read_stdin: impl FnOnce() -> std::io::Result<String>,
) -> Result<JobSpec> {
    // Build the job spec
    let is_wrap = args.wrap.is_some();
    if is_wrap && !args.script_args.is_empty() {
        bail!("sbatch: script arguments may not be used with --wrap");
    }
    if args.container_readonly {
        bail!(
            "--container-readonly is not yet implemented; the container root would be \
             writable despite the flag. Omit it rather than rely on a read-only rootfs."
        );
    }
    crate::authclient::refuse_ungranted_socket_mounts(
        &args.container_mounts,
        args.container_auth_socket,
    )?;
    let k8s = args.k8s_job.spec()?;
    let script = match choose_body_source(
        args.wrap.take(),
        args.script.clone(),
        k8s.is_some(),
        stdin_is_terminal,
    )? {
        BodySource::Wrap(cmd) => wrap_command_body(&cmd),
        BodySource::K8sWait => crate::k8s_job_opts::WAIT_SCRIPT.to_string(),
        BodySource::File(path) => std::fs::read_to_string(&path)
            .with_context(|| format!("failed to read script: {}", path))?,
        BodySource::Stdin => script_from_stdin(read_stdin()?, k8s.is_some()),
    };
    if script.is_empty() {
        bail!("Batch script is empty!");
    }

    let work_dir = args
        .chdir
        .unwrap_or_else(|| std::env::current_dir().unwrap().to_string_lossy().into());

    let name = default_job_name(args.job_name.as_deref(), args.script.as_deref(), is_wrap);

    // GPU requests are carried in dedicated proto fields (not folded into
    // gres) so the controller can distinguish total vs per-node vs per-task.
    // `--gres=gpu:N` still flows through `gres` as an implicit per-node request.
    let gres = args.gres;
    let gpus = parse_gpu_flag(args.gpus.as_deref())?;
    let gpus_per_node = parse_gpu_flag(args.gpus_per_node.as_deref())?;
    let gpus_per_task = parse_gpu_flag(args.gpus_per_task.as_deref())?;
    validate_gpu_flags(
        gpus.is_some(),
        gpus_per_node.is_some(),
        gpus_per_task.is_some(),
        &gres,
    )?;
    require_gpus(
        args.cpus_per_gpu.is_some(),
        args.mem_per_gpu.is_some(),
        requests_gpus(
            gpus.is_some(),
            gpus_per_node.is_some(),
            gpus_per_task.is_some(),
            &gres,
        ),
    )?;
    // Don't push licenses into gres here — proto_to_job_spec already folds them in.

    // Parse time limit — use parse_time_seconds so that short values like
    // "0:00:10" (10 seconds) are stored with full second precision instead of
    // being rounded up to the nearest minute.
    let time_limit = args
        .time
        .as_ref()
        .and_then(|t| spur_core::config::parse_time_seconds(t))
        .map(|secs| prost_types::Duration {
            seconds: secs as i64,
            nanos: 0,
        });

    // Parse memory
    let memory_per_node = args.mem.as_ref().map(|m| parse_memory_mb(m)).transpose()?;
    let memory_per_cpu = args
        .mem_per_cpu
        .as_ref()
        .map(|m| parse_memory_mb(m))
        .transpose()?;
    let memory_per_gpu = args
        .mem_per_gpu
        .as_ref()
        .map(|m| parse_memory_mb(m))
        .transpose()?;

    // Build environment
    let mut environment = crate::export_env::resolve_export_env(
        &args.export,
        crate::export_env::submission_env("sbatch"),
    );

    // Only a non-default mode is recorded, as in Slurm, so a plain job leaves any
    // user-set value alone. No SPUR_ twin: srun reads SPUR_EXPORT_ENV first, so a
    // stale twin would override a script's `export SLURM_EXPORT_ENV=ALL`.
    if !crate::export_env::is_export_all(&args.export) {
        environment.insert("SLURM_EXPORT_ENV".to_string(), args.export.clone());
    }

    // Parse dependencies
    let dependencies: Vec<String> = args
        .dependency
        .map(|d| d.split(',').map(String::from).collect())
        .unwrap_or_default();

    let (req_switch, wait4switch) = crate::switches::to_proto(args.switches.as_deref())?;

    Ok(JobSpec {
        name,
        partition: args.partition.unwrap_or_default(),
        account: args.account.unwrap_or_default(),
        user: crate::interactive::current_user()?,
        uid: nix::unistd::getuid().as_raw(),
        gid: nix::unistd::getgid().as_raw(),
        num_nodes: args.nodes,
        num_tasks: effective_ntasks(args.ntasks, args.ntasks_per_node, args.nodes),
        tasks_per_node: args.ntasks_per_node.unwrap_or(0),
        cpus_per_task: args.cpus_per_task.unwrap_or(0),
        memory_per_node_mb: memory_per_node.unwrap_or(0),
        memory_per_cpu_mb: memory_per_cpu.unwrap_or(0),
        gres,
        gpus,
        gpus_per_node,
        gpus_per_task,
        script,
        argv: Vec::new(),
        script_args: args.script_args.clone(),
        work_dir,
        stdout_path: args.output.unwrap_or_default(),
        stderr_path: args.error.unwrap_or_default(),
        stdin_path: String::new(),
        environment,
        time_limit,
        time_min: None,
        qos: args.qos.unwrap_or_default(),
        priority: 0,
        reservation: args.reservation.unwrap_or_default(),
        dependency: dependencies,
        nodelist: nodelist.unwrap_or_default(),
        exclude: args.exclude.unwrap_or_default(),
        constraint: args.constraint.unwrap_or_default(),
        mpi: args.mpi,
        distribution: args.distribution.unwrap_or_default(),
        het_group: args.het_group.unwrap_or(0),
        array_spec: args.array.unwrap_or_default(),
        requeue: args.requeue && !args.no_requeue,
        exclusive: args.exclusive,
        hold: args.hold,
        comment: args.comment.unwrap_or_default(),
        wckey: String::new(),
        container_image: resolve_container_image(args.container_image.as_deref()),
        container_mounts: args.container_mounts,
        container_workdir: args.container_workdir.unwrap_or_default(),
        container_name: args.container_name.unwrap_or_default(),
        container_readonly: args.container_readonly,
        container_mount_home: args.container_mount_home,
        container_env: args
            .container_env
            .iter()
            .filter_map(|s| {
                s.split_once('=')
                    .map(|(k, v)| (k.to_string(), v.to_string()))
            })
            .collect(),
        container_entrypoint: args.container_entrypoint.unwrap_or_default(),
        container_remap_root: args.container_remap_root,
        container_auth_socket: args.container_auth_socket,
        burst_buffer: args.bb.unwrap_or_default(),
        licenses: args.licenses,
        mail_type: args
            .mail_type
            .map(|s| s.split(',').map(|t| t.trim().to_uppercase()).collect())
            .unwrap_or_default(),
        mail_user: args.mail_user.unwrap_or_default(),
        interactive: false,
        begin_time: args
            .begin
            .as_ref()
            .map(|s| parse_datetime_arg(s))
            .transpose()?
            .map(|dt| prost_types::Timestamp {
                seconds: dt.timestamp(),
                nanos: dt.timestamp_subsec_nanos() as i32,
            }),
        deadline: args
            .deadline
            .as_ref()
            .map(|s| parse_datetime_arg(s))
            .transpose()?
            .map(|dt| prost_types::Timestamp {
                seconds: dt.timestamp(),
                nanos: dt.timestamp_subsec_nanos() as i32,
            }),
        spread_job: args.spread_job,
        topology: args.topology.clone().unwrap_or_default(),
        req_switch,
        wait4switch,
        host_network: false,
        privileged: false,
        host_ipc: false,
        shm_size: String::new(),
        extra_resources: std::collections::HashMap::new(),
        open_mode: args.open_mode.unwrap_or_default(),
        srun_job: false,
        pty: false,
        initial_winsize: None,
        submit_line: submit_line.to_string(),
        client_keepalive: false,
        cpus_per_gpu: args.cpus_per_gpu,
        memory_per_gpu_mb: memory_per_gpu.unwrap_or(0),
        script_placement: ScriptPlacement::to_wire(args.script_placement),
        k8s,
    })
}

pub async fn main_with_args(cli_args: Vec<String>) -> Result<()> {
    let stdin_is_terminal = std::io::IsTerminal::is_terminal(&std::io::stdin());
    let (script_content, piped_script) =
        directive_script(&cli_args, stdin_is_terminal, read_all_stdin)?;

    let directive_args = script_content
        .as_deref()
        .map(parse_sbatch_directives)
        .unwrap_or_default();

    let mut args = resolve_sbatch_args(&directive_args, &cli_args).unwrap_or_else(|e| e.exit());
    let nodelist = crate::nodelist::resolve(args.nodelist.take(), args.nodefile.take())?;

    if args.mpi == "list" {
        let plugin_dir = crate::spur_config::load_spur_config().mpi.plugin_dir;
        for line in spur_core::mpi::mpi_list_lines(&plugin_dir) {
            println!("{line}");
        }
        return Ok(());
    }
    args.mpi = spur_core::mpi::parse_mpi_option(&args.mpi)
        .map_err(|e| anyhow::anyhow!(e))?
        .expect("list handled above");

    let controller = args.controller.clone();
    let parsable = args.parsable;
    let wait = args.wait;
    let job_spec = build_sbatch_job_spec_from(
        args,
        nodelist,
        &crate::submitline::render(&cli_args),
        stdin_is_terminal,
        || piped_script.map_or_else(read_all_stdin, Ok),
    )?;
    let submit_user = job_spec.user.clone();

    // Submit to controller
    let channel = crate::authclient::connect(&controller)
        .await
        .context("failed to connect to spurctld")?;
    let mut client = spur_proto::controller_client(channel);

    crate::resource_opts::require_per_gpu_options_capability(
        &mut client,
        job_spec.cpus_per_gpu,
        job_spec.memory_per_gpu_mb,
    )
    .await?;
    crate::resource_opts::require_k8s_job_capability(&mut client, job_spec.k8s.is_some()).await?;

    let response = client
        .submit_job(SubmitJobRequest {
            spec: Some(job_spec),
        })
        .await
        .context("job submission failed")?;

    let response = response.into_inner();
    for warning in &response.warnings {
        eprintln!("sbatch: warning: {warning}");
    }
    let job_id = response.job_id;
    if parsable {
        println!("{}", job_id);
    } else {
        println!("Submitted batch job {}", job_id);
    }

    if wait {
        use std::io::Write;
        let _ = std::io::stdout().flush();
        std::process::exit(wait_for_job(&mut client, job_id, &submit_user).await);
    }

    Ok(())
}

fn terminal_exit_code(state: JobState, exit_code: i32) -> i32 {
    match state {
        JobState::JobCompleted => exit_code,
        JobState::JobFailed => exit_code.max(1),
        _ => 1,
    }
}

/// Poll `GetJob` until the job reaches a terminal state, cancelling on Ctrl-C.
async fn wait_for_job(
    client: &mut spur_proto::proto::slurm_controller_client::SlurmControllerClient<
        crate::authclient::AuthChannel,
    >,
    job_id: u32,
    submit_user: &str,
) -> i32 {
    crate::interactive::install_ctrl_c_cancel(
        client.clone(),
        job_id,
        submit_user.to_string(),
        "sbatch",
    );

    let mut poll_interval = tokio::time::interval(tokio::time::Duration::from_secs(1));
    let mut warned_unknown_state = false;
    let mut confirm_terminal = false;

    loop {
        poll_interval.tick().await;

        match client.get_job(GetJobRequest { job_id }).await {
            Ok(resp) => {
                let job = resp.into_inner();
                match JobState::try_from(job.state) {
                    Ok(state) if spur_core::job::JobState::from_proto(state).is_terminal() => {
                        // Requeue is not atomic: the controller briefly lands on
                        // Failed before proposing back to Pending. Re-poll once
                        // to avoid exiting during that window.
                        if !confirm_terminal
                            && !matches!(state, JobState::JobCompleted)
                            && job.requeue
                        {
                            confirm_terminal = true;
                            continue;
                        }
                        return terminal_exit_code(state, job.exit_code);
                    }
                    Ok(_) => {
                        confirm_terminal = false;
                    }
                    Err(_) if !warned_unknown_state => {
                        warned_unknown_state = true;
                        eprintln!(
                            "sbatch: warning: job {} has unrecognized state {}",
                            job_id, job.state
                        );
                    }
                    Err(_) => {}
                }
            }
            Err(e)
                if matches!(
                    e.code(),
                    tonic::Code::Unavailable
                        | tonic::Code::DeadlineExceeded
                        | tonic::Code::Aborted
                        | tonic::Code::Internal
                        | tonic::Code::Unknown
                ) =>
            {
                if !warned_unknown_state {
                    warned_unknown_state = true;
                    eprintln!("sbatch: warning: {}", e.message());
                }
            }
            Err(e) => {
                eprintln!("sbatch: error: {}", e.message());
                return 1;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_c_zero_is_rejected_by_clap() {
        let err = SbatchArgs::command().try_get_matches_from(["sbatch", "-c", "0", "job.sh"]);
        assert!(err.is_err(), "-c 0 must be a clap parse error");
    }

    #[test]
    fn build_sbatch_job_spec_rejects_empty_file() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("empty.sbatch");
        std::fs::write(&path, "").expect("write empty script");
        let argv = ["sbatch".to_string(), path.to_string_lossy().into_owned()];
        let args = resolve_sbatch_args(&[], &argv).expect("args");

        let err = build_sbatch_job_spec(args, None, &crate::submitline::render(&argv))
            .expect_err("empty script must not be submitted");
        assert!(err.to_string().contains("Batch script is empty!"));
    }

    #[test]
    fn build_sbatch_job_spec_no_requeue_overrides_script_requeue() {
        let argv = ["sbatch", "--no-requeue", "--wrap", "hostname"].map(String::from);
        let args = resolve_sbatch_args(&["--requeue".to_string()], &argv).expect("args");
        let spec =
            build_sbatch_job_spec(args, None, "sbatch --no-requeue --wrap hostname").expect("spec");
        assert!(!spec.requeue);
    }

    #[test]
    fn build_sbatch_job_spec_requeue_enables_requeue() {
        let argv = ["sbatch", "--requeue", "--wrap", "hostname"].map(String::from);
        let args = resolve_sbatch_args(&[], &argv).expect("args");
        let spec =
            build_sbatch_job_spec(args, None, "sbatch --requeue --wrap hostname").expect("spec");
        assert!(spec.requeue);
    }

    #[test]
    fn build_sbatch_job_spec_script_requeue_enables_requeue() {
        let argv = ["sbatch", "--wrap", "hostname"].map(String::from);
        let args = resolve_sbatch_args(&["--requeue".to_string()], &argv).expect("args");
        let spec = build_sbatch_job_spec(args, None, "sbatch --wrap hostname").expect("spec");
        assert!(spec.requeue);
    }

    #[test]
    fn build_sbatch_job_spec_sends_consistent_launch_flags() {
        let argv = ["sbatch", "--wrap", "hostname"].map(String::from);
        let args = resolve_sbatch_args(&[], &argv).expect("args");
        let spec = build_sbatch_job_spec_from(args, None, "sbatch --wrap hostname", true, || {
            Err(std::io::Error::other("a test must not read stdin"))
        })
        .expect("spec");
        assert_eq!(
            spur_core::launch_kind::LaunchFlags::from(&spec).contradiction(),
            None
        );
    }

    #[test]
    fn build_sbatch_job_spec_carries_the_script_placement() {
        let placed = [
            "sbatch",
            "--script-placement=batch-host",
            "--wrap",
            "./run.sh",
        ];
        let args = resolve_sbatch_args(&[], &placed.map(String::from)).expect("args");
        let spec = build_sbatch_job_spec(args, None, "sbatch").expect("spec");
        assert_eq!(spec.script_placement, "batch-host");

        let unset = ["sbatch", "--wrap", "./run.sh"];
        let args = resolve_sbatch_args(&[], &unset.map(String::from)).expect("args");
        let spec = build_sbatch_job_spec(args, None, "sbatch").expect("spec");
        assert_eq!(
            spec.script_placement, "",
            "unset leaves it to the cluster default"
        );
    }

    #[test]
    #[serial(env_injection)]
    fn an_unknown_script_placement_fails_with_the_other_option_errors() {
        let env = EnvGuard::new();
        let wrap = ["sbatch", "--wrap", "./run.sh"].map(String::from);
        let refused = |directives: &[String], cli: &[String]| {
            let err = resolve_sbatch_args(directives, cli)
                .expect_err("unknown placement")
                .to_string();
            assert!(err.contains("auto, batch-host, or all-nodes"), "{err}");
            err
        };

        refused(
            &[],
            &["sbatch", "--script-placement=once", "--wrap", "./run.sh"].map(String::from),
        );
        refused(&["--script-placement=once".into()], &wrap);
        env.set("SBATCH_SCRIPT_PLACEMENT", "once");
        let err = refused(&[], &wrap);
        assert!(err.contains("SBATCH_SCRIPT_PLACEMENT"), "{err}");
    }

    #[test]
    fn build_sbatch_job_spec_records_the_submit_line() {
        // --wrap keeps the script in memory, so the test needs no fixture file.
        let argv = ["sbatch", "-w", "node1", "--exclusive", "--wrap", "hostname"].map(String::from);
        let args = resolve_sbatch_args(&[], &argv).expect("args");
        let line = crate::submitline::render(&argv);
        let spec = build_sbatch_job_spec(args, None, &line).expect("spec");
        assert_eq!(spec.submit_line, line);
        assert_eq!(
            spec.submit_line,
            "sbatch -w node1 --exclusive --wrap hostname"
        );
    }

    #[test]
    #[serial(env_injection)]
    fn build_sbatch_job_spec_records_non_default_export_for_steps() {
        let _env = EnvGuard::new();
        let argv = ["sbatch", "--export", "NONE", "--wrap", "hostname"].map(String::from);
        let args = resolve_sbatch_args(&[], &argv).expect("args");
        let line = crate::submitline::render(&argv);
        let spec = build_sbatch_job_spec(args, None, &line).expect("spec");
        assert_eq!(
            spec.environment.get("SLURM_EXPORT_ENV").map(String::as_str),
            Some("NONE")
        );
        assert!(!spec.environment.contains_key("SPUR_EXPORT_ENV"));
    }

    #[test]
    #[serial(env_injection)]
    fn switches_come_from_the_cli_then_env_then_the_script() {
        let env = EnvGuard::new();
        let spec_for = |directives: &[&str], cli: &[&str]| {
            let mut argv = vec!["sbatch"];
            argv.extend_from_slice(cli);
            argv.extend_from_slice(&["--wrap", "hostname"]);
            let argv: Vec<String> = argv.into_iter().map(String::from).collect();
            let directives: Vec<String> = directives.iter().map(|d| d.to_string()).collect();
            let args = resolve_sbatch_args(&directives, &argv).expect("args");
            let spec = build_sbatch_job_spec(args, None, "sbatch").expect("spec");
            (spec.req_switch, spec.wait4switch)
        };
        assert_eq!(spec_for(&[], &[]), (0, None));
        assert_eq!(spec_for(&["--switches=2"], &[]), (2, None));
        let script = ["--switches=2@5:00"];
        assert_eq!(spec_for(&script, &["--switches=3"]), (3, Some(300)));
        env.set("SBATCH_WAIT4SWITCH", "1:00");
        assert_eq!(spec_for(&[], &[]), (0, None), "a wait needs a count");
        assert_eq!(spec_for(&script, &["--switches=3"]), (3, Some(60)));
        env.set("SBATCH_REQ_SWITCH", "4");
        assert_eq!(spec_for(&script, &[]), (4, Some(60)));
        assert_eq!(spec_for(&[], &["--switches=1@2:00"]), (1, Some(120)));
        env.set("SPUR_REQ_SWITCH", "5");
        env.set("SPUR_WAIT4SWITCH", "3:00");
        assert_eq!(spec_for(&script, &[]), (5, Some(180)));
        let argv = ["sbatch", "--switches=0", "--wrap", "hostname"].map(String::from);
        let args = resolve_sbatch_args(&[], &argv).expect("args");
        assert!(build_sbatch_job_spec(args, None, "sbatch").is_err());
    }

    #[test]
    #[serial(env_injection)]
    fn build_sbatch_job_spec_treats_lowercase_all_as_default() {
        let _env = EnvGuard::new();
        let argv = ["sbatch", "--export=all", "--wrap", "hostname"].map(String::from);
        let args = resolve_sbatch_args(&[], &argv).expect("args");
        let line = crate::submitline::render(&argv);
        let spec = build_sbatch_job_spec(args, None, &line).expect("spec");
        assert!(!spec.environment.contains_key("SLURM_EXPORT_ENV"));
    }

    #[test]
    #[serial(env_injection)]
    fn build_sbatch_job_spec_omits_export_env_for_default_all() {
        let _env = EnvGuard::new();
        let argv = ["sbatch", "--wrap", "hostname"].map(String::from);
        let args = resolve_sbatch_args(&[], &argv).expect("args");
        let line = crate::submitline::render(&argv);
        let spec = build_sbatch_job_spec(args, None, &line).expect("spec");
        assert!(!spec.environment.contains_key("SLURM_EXPORT_ENV"));
        assert!(!spec.environment.contains_key("SPUR_EXPORT_ENV"));
    }

    /// --container-readonly is a no-op in the runtime today, so it is refused at
    /// submission rather than silently ignored.
    #[test]
    fn build_sbatch_job_spec_rejects_container_readonly() {
        let argv = ["sbatch", "--container-readonly", "--wrap", "hostname"].map(String::from);
        let args = resolve_sbatch_args(&[], &argv).expect("args");
        let line = crate::submitline::render(&argv);
        let err = build_sbatch_job_spec(args, None, &line).expect_err("readonly must be rejected");
        let msg = format!("{err}");
        assert!(
            msg.contains("--container-readonly") && msg.contains("not yet implemented"),
            "expected a not-yet-implemented rejection, got: {msg}"
        );
    }

    #[test]
    fn test_parse_sbatch_directives() {
        let script = r#"#!/bin/bash
#SBATCH --job-name=test
#SBATCH -N 4
#SBATCH --time=4:00:00
#SBATCH --gres=gpu:mi300x:8

echo "hello world"
"#;
        let args = parse_sbatch_directives(script);
        assert_eq!(
            args,
            vec![
                "--job-name=test",
                "-N",
                "4",
                "--time=4:00:00",
                "--gres=gpu:mi300x:8"
            ]
        );
    }

    #[test]
    fn test_parse_memory() {
        assert_eq!(parse_memory_mb("4G").unwrap(), 4096);
        assert_eq!(parse_memory_mb("4096M").unwrap(), 4096);
        assert_eq!(parse_memory_mb("4096").unwrap(), 4096);
        assert_eq!(parse_memory_mb("1024K").unwrap(), 1);
    }

    #[test]
    fn test_pbs_conversion() {
        assert_eq!(
            convert_pbs_to_sbatch("-N myname"),
            Some("--job-name=myname".into())
        );
        assert_eq!(
            convert_pbs_to_sbatch("-l walltime=4:00:00"),
            Some("--time=4:00:00".into())
        );
    }

    // --- CLI args override #SBATCH directives ---
    //
    // Regression: clap previously rejected duplicate scalar args with
    // "the argument '--nodes <NODES>' cannot be used multiple times".
    // overrides_with = "self" makes scalars last-wins.

    fn parse_merged(directives: &[&str], cli: &[&str]) -> SbatchArgs {
        let directives: Vec<String> = directives.iter().map(|s| s.to_string()).collect();
        let cli: Vec<String> = cli.iter().map(|s| s.to_string()).collect();
        resolve_sbatch_args(&directives, &cli).expect("parse failed")
    }

    #[test]
    fn test_cli_overrides_directive_long_form() {
        let args = parse_merged(&["--nodes=2"], &["sbatch", "--nodes=4"]);
        assert_eq!(args.nodes, 4, "CLI must override directive");
    }

    #[test]
    fn test_cli_overrides_directive_short_form() {
        let args = parse_merged(&["-N", "2"], &["sbatch", "-N", "8"]);
        assert_eq!(args.nodes, 8);
    }

    #[test]
    fn test_cli_overrides_directive_mixed_forms() {
        // Directive uses --nodes=N, CLI uses -N N.
        let args = parse_merged(&["--nodes=2"], &["sbatch", "-N", "16"]);
        assert_eq!(args.nodes, 16);
    }

    #[test]
    fn test_cli_overrides_directive_string_arg() {
        let args = parse_merged(
            &["--job-name=from-script"],
            &["sbatch", "--job-name=from-cli"],
        );
        assert_eq!(args.job_name.as_deref(), Some("from-cli"));
    }

    #[test]
    fn test_cli_overrides_directive_bool_flag() {
        // Bool flags: directive sets, CLI re-sets — must not error.
        let args = parse_merged(&["--exclusive"], &["sbatch", "--exclusive"]);
        assert!(args.exclusive);
    }

    #[test]
    fn container_auth_socket_comes_from_a_directive_and_reaches_the_job_spec() {
        let args = parse_merged(&["--container-auth-socket"], &["sbatch", "--wrap=true"]);
        assert!(args.container_auth_socket);
        let spec = build_sbatch_job_spec(args, None, "sbatch").expect("build spec");
        assert!(spec.container_auth_socket);

        let args = parse_merged(&[], &["sbatch", "--wrap=true"]);
        let spec = build_sbatch_job_spec(args, None, "sbatch").expect("build spec");
        assert!(!spec.container_auth_socket, "the socket is opt-in");
    }

    // Guarded because `--time` also resolves from SPUR_TIMELIMIT, which a test
    // runner's environment could otherwise supply.
    #[test]
    #[serial(env_injection)]
    fn test_directive_only_when_no_cli_override() {
        let _env = EnvGuard::new();
        let args = parse_merged(&["--nodes=2", "--time=1:00:00"], &["sbatch"]);
        assert_eq!(args.nodes, 2);
        assert_eq!(args.time.as_deref(), Some("1:00:00"));
    }

    #[test]
    fn test_cli_only_when_no_directive() {
        let args = parse_merged(&[], &["sbatch", "--nodes=4"]);
        assert_eq!(args.nodes, 4);
    }

    #[test]
    fn test_ntasks_defaults_to_node_count() {
        let args = parse_merged(&[], &["sbatch", "-N", "4"]);
        assert_eq!(args.ntasks, None);
        assert_eq!(
            effective_ntasks(args.ntasks, args.ntasks_per_node, args.nodes),
            4
        );
    }

    #[test]
    fn test_explicit_ntasks_overrides_node_default() {
        let args = parse_merged(&[], &["sbatch", "-N", "4", "-n", "2"]);
        assert_eq!(
            effective_ntasks(args.ntasks, args.ntasks_per_node, args.nodes),
            2
        );
    }

    #[test]
    fn test_ntasks_directive_used_when_no_cli() {
        let args = parse_merged(&["--ntasks=8"], &["sbatch", "-N", "4"]);
        assert_eq!(
            effective_ntasks(args.ntasks, args.ntasks_per_node, args.nodes),
            8
        );
    }

    #[test]
    fn test_ntasks_per_node_scales_default_by_node_count() {
        let args = parse_merged(&[], &["sbatch", "-N", "2", "--ntasks-per-node=4"]);
        assert_eq!(args.ntasks, None);
        assert_eq!(
            effective_ntasks(args.ntasks, args.ntasks_per_node, args.nodes),
            8
        );
    }

    #[test]
    fn test_explicit_ntasks_overrides_ntasks_per_node_default() {
        let args = parse_merged(
            &[],
            &["sbatch", "-N", "2", "--ntasks-per-node=4", "-n", "3"],
        );
        assert_eq!(
            effective_ntasks(args.ntasks, args.ntasks_per_node, args.nodes),
            3
        );
    }

    #[test]
    fn test_ntasks_directive_overrides_ntasks_per_node_default() {
        let args = parse_merged(
            &["--ntasks=3"],
            &["sbatch", "-N", "2", "--ntasks-per-node=4"],
        );
        assert_eq!(
            effective_ntasks(args.ntasks, args.ntasks_per_node, args.nodes),
            3
        );
    }

    #[test]
    fn test_ntasks_per_node_directive_scales_default() {
        let args = parse_merged(&["--ntasks-per-node=4"], &["sbatch", "-N", "2"]);
        assert_eq!(
            effective_ntasks(args.ntasks, args.ntasks_per_node, args.nodes),
            8
        );
    }

    /// An old controller that does not advertise `CAP_PER_GPU_OPTIONS` must
    /// refuse before `SubmitJob`, not drop `--cpus-per-gpu` silently.
    #[tokio::test]
    #[serial(env_injection)]
    async fn per_gpu_options_without_the_capability_refuse_before_submit() {
        let _env = EnvGuard::new();
        let (addr, capture) = crate::mock_controller::spawn().await;
        capture.set_ping_capabilities(vec![]);
        let err = main_with_args(vec![
            "sbatch".into(),
            "--controller".into(),
            format!("http://{addr}"),
            "--export".into(),
            "NONE".into(),
            "--wrap".into(),
            "echo hi".into(),
            "--gpus".into(),
            "1".into(),
            "--cpus-per-gpu".into(),
            "4".into(),
        ])
        .await
        .expect_err("an old controller must refuse --cpus-per-gpu");
        assert!(
            err.to_string().contains("does not support --cpus-per-gpu"),
            "got: {err}"
        );
        assert_eq!(capture.submit_job_calls(), 0);
    }

    #[tokio::test]
    #[serial(env_injection)]
    async fn test_submit_path_builds_spec_with_defaulted_ntasks() {
        // Guarded because a stray SBATCH_*/SPUR_* var in the runner's
        // environment could fail the parse long before the spec is built.
        let _env = EnvGuard::new();
        let err = main_with_args(vec![
            "sbatch".into(),
            "--controller".into(),
            "http://127.0.0.1:1".into(),
            "--export".into(),
            "NONE".into(),
            "-N".into(),
            "4".into(),
            "--wrap".into(),
            "echo hi".into(),
        ])
        .await
        .unwrap_err();
        // Failing at the connect means the whole JobSpec was built first,
        // including num_tasks defaulting to the node count.
        assert!(
            err.to_string().contains("failed to connect to spurctld"),
            "expected a connect failure, got: {err}"
        );
    }

    #[test]
    fn test_vec_args_accumulate_from_both_sources() {
        // Repeatable options accumulate directive and CLI values by design.
        let args = parse_merged(
            &["--container-mounts=/a:/a"],
            &["sbatch", "--container-mounts=/b:/b"],
        );
        assert_eq!(args.container_mounts, vec!["/a:/a", "/b:/b"]);
    }

    // The controller splits the list; the CLI must hand it over whole.
    #[test]
    fn a_comma_mount_list_stays_one_value_from_both_sources() {
        let args = parse_merged(
            &["--container-mounts=/a:/a,/b:/b"],
            &["sbatch", "--container-mounts", "/c:/c,tmpfs:/d"],
        );
        assert_eq!(args.container_mounts, vec!["/a:/a,/b:/b", "/c:/c,tmpfs:/d"]);
    }

    #[test]
    fn test_repeated_gres_flag_replaces() {
        let args = parse_merged(&[], &["sbatch", "--gres=gpu:2", "--gres=gpu:5"]);
        assert_eq!(args.gres, vec!["gpu:5"]);
    }

    #[test]
    fn parse_gpu_flag_count_only() {
        let req = parse_gpu_flag(Some("4")).unwrap().unwrap();
        assert_eq!(req.count, 4);
        assert_eq!(req.gpu_type, "");
    }

    #[test]
    fn parse_gpu_flag_typed() {
        let req = parse_gpu_flag(Some("mi300x:8")).unwrap().unwrap();
        assert_eq!(req.count, 8);
        assert_eq!(req.gpu_type, "mi300x");
    }

    #[test]
    fn parse_gpu_flag_empty_is_none() {
        assert!(parse_gpu_flag(None).unwrap().is_none());
        assert!(parse_gpu_flag(Some("")).unwrap().is_none());
    }

    #[test]
    fn validate_gpu_flags_rejects_multiple_sources() {
        // --gpus and --gpus-per-node together.
        assert!(validate_gpu_flags(true, true, false, &[]).is_err());
        // --gpus and --gres=gpu together.
        assert!(validate_gpu_flags(true, false, false, &["gpu:2".into()]).is_err());
    }

    #[test]
    fn validate_gpu_flags_allows_single_source() {
        assert!(validate_gpu_flags(true, false, false, &[]).is_ok());
        assert!(validate_gpu_flags(false, false, false, &["gpu:2".into()]).is_ok());
        assert!(validate_gpu_flags(false, false, false, &["fpga:1".into()]).is_ok());
    }

    #[test]
    fn gpus_per_task_flag_parses() {
        let args = parse_merged(&[], &["sbatch", "--gpus-per-task=2"]);
        assert_eq!(args.gpus_per_task.as_deref(), Some("2"));
    }

    #[test]
    fn test_comma_gres_is_cumulative() {
        let args = parse_merged(&[], &["sbatch", "--gres=gpu:2,fpga:1"]);
        assert_eq!(args.gres, vec!["gpu:2", "fpga:1"]);
    }

    #[test]
    fn test_cli_gres_replaces_directive() {
        let args = parse_merged(&["--gres=gpu:8"], &["sbatch", "--gres=gpu:2"]);
        assert_eq!(args.gres, vec!["gpu:2"]);
    }

    #[test]
    #[serial(env_injection)]
    fn test_partial_override_preserves_other_directives() {
        let _env = EnvGuard::new();
        // CLI overrides nodes but leaves time/job-name from directives.
        let args = parse_merged(
            &["--nodes=2", "--time=1:00:00", "--job-name=script-name"],
            &["sbatch", "--nodes=4"],
        );
        assert_eq!(args.nodes, 4);
        assert_eq!(args.time.as_deref(), Some("1:00:00"));
        assert_eq!(args.job_name.as_deref(), Some("script-name"));
    }

    #[test]
    #[serial(env_injection)]
    fn test_nodefile_directive_is_parsed() {
        // Guarded because SBATCH_NODELIST clears a directive nodefile, so a
        // stray or concurrently-set var would empty the field under test.
        let _env = EnvGuard::new();
        let args = parse_merged(&["--nodefile=nodes.txt"], &["sbatch"]);
        assert_eq!(args.nodefile.as_deref(), Some("nodes.txt"));
        assert!(args.nodelist.is_none());
    }

    #[test]
    fn test_cli_nodelist_overrides_nodefile_directive() {
        let args = parse_merged(&["--nodefile=nodes.txt"], &["sbatch", "--nodelist=node001"]);
        assert_eq!(args.nodelist.as_deref(), Some("node001"));
        assert!(args.nodefile.is_none());
    }

    #[test]
    fn test_cli_nodefile_overrides_nodelist_directive() {
        let args = parse_merged(&["--nodelist=node001"], &["sbatch", "-F", "nodes.txt"]);
        assert_eq!(args.nodefile.as_deref(), Some("nodes.txt"));
        assert!(args.nodelist.is_none());
    }

    #[test]
    fn test_requeue_defaults_off() {
        let args = parse_merged(&[], &["sbatch"]);
        assert!(!args.requeue);
        assert!(!args.no_requeue);
    }

    #[test]
    fn test_no_requeue_cli_and_directive_are_accepted() {
        let cli = parse_merged(&[], &["sbatch", "--no-requeue"]);
        assert!(!cli.requeue);
        assert!(cli.no_requeue);

        let directive = parse_merged(&["--no-requeue"], &["sbatch"]);
        assert!(!directive.requeue);
        assert!(directive.no_requeue);
    }

    #[test]
    fn test_cli_no_requeue_overrides_directive_requeue() {
        let args = parse_merged(&["--requeue"], &["sbatch", "--no-requeue"]);
        assert!(!args.requeue);
        assert!(args.no_requeue);
    }

    #[test]
    fn test_cli_requeue_overrides_directive_no_requeue() {
        let args = parse_merged(&["--no-requeue"], &["sbatch", "--requeue"]);
        assert!(args.requeue);
        assert!(!args.no_requeue);
    }

    #[test]
    fn test_requeue_flags_last_wins_on_the_command_line() {
        let off_then_on = parse_merged(&[], &["sbatch", "--no-requeue", "--requeue"]);
        assert!(off_then_on.requeue);
        assert!(!off_then_on.no_requeue);

        let on_then_off = parse_merged(&[], &["sbatch", "--requeue", "--no-requeue"]);
        assert!(!on_then_off.requeue);
        assert!(on_then_off.no_requeue);
    }

    #[test]
    fn test_requeue_flags_last_wins_in_directives() {
        let on_then_off = parse_merged(&["--requeue", "--no-requeue"], &["sbatch"]);
        assert!(!on_then_off.requeue);
        assert!(on_then_off.no_requeue);

        let off_then_on = parse_merged(&["--no-requeue", "--requeue"], &["sbatch"]);
        assert!(off_then_on.requeue);
        assert!(!off_then_on.no_requeue);
    }

    #[test]
    fn test_cli_can_override_default_value_arg() {
        // Verify directive sets it and CLI overrides — no surprises from
        // `overrides_with` now that the flag has no clap default.
        let args = parse_merged(&["--cpus-per-task=4"], &["sbatch", "--cpus-per-task=8"]);
        assert_eq!(args.cpus_per_task, Some(8));
    }

    // --- --cpus-per-gpu / --mem-per-gpu ---

    #[test]
    fn cpus_per_task_defaults_to_zero_when_unset() {
        let args = parse_merged(&[], &["sbatch", "--wrap", "hostname"]);
        let spec = build_sbatch_job_spec(args, None, "sbatch --wrap hostname").expect("spec");
        assert_eq!(spec.cpus_per_task, 0);
    }

    #[test]
    fn cpus_per_task_cli_flag_sets_value() {
        let args = parse_merged(&[], &["sbatch", "-c", "4", "--wrap", "hostname"]);
        let spec = build_sbatch_job_spec(args, None, "sbatch -c 4 --wrap hostname").expect("spec");
        assert_eq!(spec.cpus_per_task, 4);
    }

    #[test]
    fn cpus_per_task_directive_sets_value() {
        let args = parse_merged(&["-c", "4"], &["sbatch", "--wrap", "hostname"]);
        let spec = build_sbatch_job_spec(args, None, "sbatch --wrap hostname").expect("spec");
        assert_eq!(spec.cpus_per_task, 4);
    }

    #[test]
    fn cpus_per_gpu_with_gres_sets_spec_field_and_leaves_cpus_per_task_unset() {
        let args = parse_merged(
            &[],
            &[
                "sbatch",
                "--gres=gpu:2",
                "--cpus-per-gpu=8",
                "--wrap",
                "hostname",
            ],
        );
        let spec = build_sbatch_job_spec(args, None, "sbatch --wrap hostname").expect("spec");
        assert_eq!(spec.cpus_per_gpu, Some(8));
        assert_eq!(spec.cpus_per_task, 0);
    }

    #[test]
    fn cpus_per_gpu_and_cpus_per_task_both_cli_conflict() {
        let argv = ["sbatch", "--cpus-per-gpu=8", "-c", "2"].map(String::from);
        let err = resolve_sbatch_args(&[], &argv).unwrap_err();
        assert!(err.to_string().contains(CPU_CONFLICT), "got: {err}");
    }

    #[test]
    fn cpus_per_gpu_cli_and_cpus_per_task_directive_both_explicit_conflict() {
        let argv = ["sbatch", "--cpus-per-gpu=8"].map(String::from);
        let directives = ["-c", "2"].map(String::from);
        let err = resolve_sbatch_args(&directives, &argv).unwrap_err();
        assert!(err.to_string().contains(CPU_CONFLICT), "got: {err}");
    }

    #[test]
    #[serial(env_injection)]
    fn env_cpus_per_gpu_dropped_when_cli_sets_cpus_per_task() {
        let env = EnvGuard::new();
        env.set("SBATCH_CPUS_PER_GPU", "8");
        let argv = ["sbatch", "-c", "2", "--gres=gpu:1"].map(String::from);
        let args = resolve_sbatch_args(&[], &argv).expect("args");
        assert_eq!(args.cpus_per_gpu, None);
        assert_eq!(args.cpus_per_task, Some(2));
    }

    #[test]
    #[serial(env_injection)]
    fn env_cpus_per_gpu_overrides_directive() {
        let env = EnvGuard::new();
        env.set("SBATCH_CPUS_PER_GPU", "8");
        let args = parse_merged(&["--cpus-per-gpu=4", "--gres=gpu:1"], &["sbatch"]);
        assert_eq!(args.cpus_per_gpu, Some(8));
    }

    #[test]
    fn mem_per_gpu_sets_spec_field() {
        let args = parse_merged(
            &[],
            &[
                "sbatch",
                "--mem-per-gpu=8G",
                "--gres=gpu:1",
                "--wrap",
                "hostname",
            ],
        );
        let spec = build_sbatch_job_spec(args, None, "sbatch --wrap hostname").expect("spec");
        assert_eq!(spec.memory_per_gpu_mb, 8192);
    }

    #[test]
    fn mem_and_mem_per_gpu_both_cli_conflict() {
        let argv = ["sbatch", "--mem=4G", "--mem-per-gpu=8G"].map(String::from);
        let err = resolve_sbatch_args(&[], &argv).unwrap_err();
        assert!(err.to_string().contains(MEM_CONFLICT), "got: {err}");
    }

    #[test]
    #[serial(env_injection)]
    fn env_mem_per_gpu_dropped_when_cli_sets_mem() {
        let env = EnvGuard::new();
        env.set("SBATCH_MEM_PER_GPU", "8G");
        let argv = ["sbatch", "--mem=4G", "--gres=gpu:1"].map(String::from);
        let args = resolve_sbatch_args(&[], &argv).expect("args");
        assert_eq!(args.mem.as_deref(), Some("4G"));
        assert_eq!(args.mem_per_gpu, None);
    }

    #[test]
    #[serial(env_injection)]
    fn env_mem_per_gpu_and_mem_per_cpu_conflict() {
        let env = EnvGuard::new();
        env.set("SBATCH_MEM_PER_GPU", "8G");
        env.set("SBATCH_MEM_PER_CPU", "512M");
        let argv = ["sbatch", "--gres=gpu:1"].map(String::from);
        let err = resolve_sbatch_args(&[], &argv).unwrap_err();
        assert!(err.to_string().contains(MEM_ENV_CONFLICT), "got: {err}");
    }

    #[test]
    fn cpus_per_gpu_without_gpus_rejected() {
        let args = parse_merged(&[], &["sbatch", "--cpus-per-gpu=8", "--wrap", "hostname"]);
        let err = build_sbatch_job_spec(args, None, "sbatch --wrap hostname").unwrap_err();
        assert_eq!(err.to_string(), "--cpus-per-gpu requires a GPU request");
    }

    #[test]
    fn cpus_per_gpu_zero_is_rejected_on_cli() {
        let argv = ["sbatch", "--cpus-per-gpu=0", "--gres=gpu:1"].map(String::from);
        let err = resolve_sbatch_args(&[], &argv).unwrap_err();
        assert!(err.to_string().contains("--cpus-per-gpu"), "got: {err}");
    }

    #[test]
    #[serial(env_injection)]
    fn env_cpus_per_gpu_zero_is_rejected() {
        let env = EnvGuard::new();
        env.set("SBATCH_CPUS_PER_GPU", "0");
        let argv = ["sbatch", "--gres=gpu:1"].map(String::from);
        let err = resolve_sbatch_args(&[], &argv).unwrap_err();
        assert!(
            err.to_string().contains("SBATCH_CPUS_PER_GPU"),
            "got: {err}"
        );
    }

    #[test]
    #[serial(env_injection)]
    fn spur_cpus_per_gpu_and_mem_per_gpu_twins_not_read_as_input() {
        let env = EnvGuard::new();
        env.set("SPUR_CPUS_PER_GPU", "8");
        env.set("SPUR_MEM_PER_GPU", "1024");
        let args = parse_merged(&[], &["sbatch", "--wrap", "hostname"]);
        let spec = build_sbatch_job_spec(args, None, "sbatch --wrap hostname").expect("spec");
        assert_eq!(spec.cpus_per_gpu, None);
        assert_eq!(spec.memory_per_gpu_mb, 0);
    }

    // SBATCH_*/SPUR_* env vars provide defaults (CLI > env > directive). These
    // tests mutate process-global env vars, so they run serially and use the
    // shared EnvGuard, which clears every SPUR_/SLURM_/SALLOC_/SRUN_/SBATCH_-
    // prefixed var on construction and drop to stay independent of the runner's
    // environment.
    use crate::env_defaults::EnvGuard;
    use serial_test::serial;

    #[test]
    #[serial(env_injection)]
    fn test_env_provides_default() {
        let env = EnvGuard::new();
        env.set("SBATCH_PARTITION", "gpu");
        let args = parse_merged(&[], &["sbatch"]);
        assert_eq!(args.partition.as_deref(), Some("gpu"));
    }

    #[test]
    #[serial(env_injection)]
    fn test_cli_overrides_env() {
        let env = EnvGuard::new();
        env.set("SBATCH_PARTITION", "gpu");
        let args = parse_merged(&[], &["sbatch", "--partition=cpu"]);
        assert_eq!(args.partition.as_deref(), Some("cpu"));
    }

    #[test]
    #[serial(env_injection)]
    fn test_env_overrides_directive() {
        let env = EnvGuard::new();
        env.set("SBATCH_PARTITION", "gpu");
        let args = parse_merged(&["--partition=script-part"], &["sbatch"]);
        assert_eq!(
            args.partition.as_deref(),
            Some("gpu"),
            "env var must override #SBATCH directive"
        );
    }

    #[test]
    #[serial(env_injection)]
    fn test_directive_used_when_no_env_or_cli() {
        let _env = EnvGuard::new();
        let args = parse_merged(&["--partition=script-part"], &["sbatch"]);
        assert_eq!(args.partition.as_deref(), Some("script-part"));
    }

    #[test]
    #[serial(env_injection)]
    fn test_env_gres_comma_split() {
        let env = EnvGuard::new();
        env.set("SBATCH_GRES", "gpu:1,license:x");
        let args = parse_merged(&[], &["sbatch"]);
        assert_eq!(args.gres, vec!["gpu:1", "license:x"]);
    }

    #[test]
    #[serial(env_injection)]
    fn test_env_gres_overrides_directive() {
        let env = EnvGuard::new();
        env.set("SBATCH_GRES", "gpu:2");
        let args = parse_merged(&["--gres=gpu:8"], &["sbatch"]);
        assert_eq!(
            args.gres,
            vec!["gpu:2"],
            "env gres must override #SBATCH directive"
        );
    }

    #[test]
    #[serial(env_injection)]
    fn test_cli_gres_replaces_directive_and_ignores_env() {
        let env = EnvGuard::new();
        env.set("SBATCH_GRES", "gpu:1");
        let args = parse_merged(&["--gres=gpu:mi300x:8"], &["sbatch", "--gres=gpu:2"]);
        assert_eq!(args.gres, vec!["gpu:2"]);
    }

    // --- SPUR_* native twins ---

    #[test]
    #[serial(env_injection)]
    fn test_spur_twin_provides_default() {
        let env = EnvGuard::new();
        env.set("SPUR_PARTITION", "gpu");
        let args = parse_merged(&[], &["sbatch"]);
        assert_eq!(
            args.partition.as_deref(),
            Some("gpu"),
            "SPUR_PARTITION must apply to sbatch as it does to srun/salloc"
        );
    }

    #[test]
    #[serial(env_injection)]
    fn script_placement_resolves_cli_then_env_then_directive() {
        let env = EnvGuard::new();
        let directive = ["--script-placement=batch-host"];
        let placement = |cli: &[&str]| parse_merged(&directive, cli).script_placement;

        assert_eq!(placement(&["sbatch"]), Some(ScriptPlacement::BatchHost));
        env.set("SBATCH_SCRIPT_PLACEMENT", "all-nodes");
        assert_eq!(
            placement(&["sbatch"]),
            Some(ScriptPlacement::AllNodes),
            "env beats the directive"
        );
        env.set("SPUR_SCRIPT_PLACEMENT", "auto");
        assert_eq!(
            placement(&["sbatch"]),
            Some(ScriptPlacement::Auto),
            "the SPUR_ twin beats SBATCH_"
        );
        assert_eq!(
            placement(&["sbatch", "--script-placement=batch-host"]),
            Some(ScriptPlacement::BatchHost),
            "the command line beats env"
        );
    }

    #[test]
    #[serial(env_injection)]
    fn test_spur_twin_takes_precedence_over_sbatch_var() {
        let env = EnvGuard::new();
        env.set("SPUR_PARTITION", "spur-part");
        env.set("SBATCH_PARTITION", "sbatch-part");
        let args = parse_merged(&[], &["sbatch"]);
        assert_eq!(args.partition.as_deref(), Some("spur-part"));
    }

    #[test]
    #[serial(env_injection)]
    fn test_spur_twin_overrides_directive_but_not_cli() {
        let env = EnvGuard::new();
        env.set("SPUR_TIMELIMIT", "2:00:00");
        assert_eq!(
            parse_merged(&["--time=1:00:00"], &["sbatch"])
                .time
                .as_deref(),
            Some("2:00:00")
        );
        assert_eq!(
            parse_merged(&["--time=1:00:00"], &["sbatch", "--time=8:00:00"])
                .time
                .as_deref(),
            Some("8:00:00")
        );
    }

    #[test]
    #[serial(env_injection)]
    fn test_spur_twins_cover_every_env_backed_flag() {
        let env = EnvGuard::new();
        env.set("SPUR_ACCOUNT", "proj");
        env.set("SPUR_QOS", "high");
        env.set("SPUR_MEM_PER_NODE", "8G");
        env.set("SPUR_GRES", "gpu:2,fpga:1");
        env.set("SPUR_OUTPUT", "out.log");
        env.set("SPUR_ERROR", "err.log");
        env.set("SPUR_EXCLUDE", "node003");
        env.set("SPUR_CONSTRAINT", "mi300x");
        env.set("SPUR_RESERVATION", "maint");
        env.set("SPUR_DISTRIBUTION", "cyclic");
        env.set("SPUR_EXPORT", "NONE");
        let args = parse_merged(&[], &["sbatch"]);
        assert_eq!(args.account.as_deref(), Some("proj"));
        assert_eq!(args.qos.as_deref(), Some("high"));
        assert_eq!(args.mem.as_deref(), Some("8G"));
        assert_eq!(args.gres, vec!["gpu:2", "fpga:1"]);
        assert_eq!(args.output.as_deref(), Some("out.log"));
        assert_eq!(args.error.as_deref(), Some("err.log"));
        assert_eq!(args.exclude.as_deref(), Some("node003"));
        assert_eq!(args.constraint.as_deref(), Some("mi300x"));
        assert_eq!(args.reservation.as_deref(), Some("maint"));
        assert_eq!(args.distribution.as_deref(), Some("cyclic"));
        assert_eq!(args.export, "NONE");
    }

    // SPUR_MEM_PER_CPU's twin is tested on its own: combined with
    // SPUR_MEM_PER_NODE above it would now trip the mem/mem-per-cpu conflict.
    #[test]
    #[serial(env_injection)]
    fn test_spur_mem_per_cpu_twin_provides_default() {
        let env = EnvGuard::new();
        env.set("SPUR_MEM_PER_CPU", "512M");
        let args = parse_merged(&[], &["sbatch"]);
        assert_eq!(args.mem_per_cpu.as_deref(), Some("512M"));
    }

    #[test]
    #[serial(env_injection)]
    fn test_allocation_output_vars_are_not_inherited() {
        let env = EnvGuard::new();
        // Both are injected into every running job, so an sbatch submitted from
        // inside a job must not pick up the enclosing job's name or nodes.
        env.set("SPUR_JOB_NAME", "parent-job");
        env.set("SPUR_NODELIST", "node001,node002");
        let args = parse_merged(&[], &["sbatch"]);
        assert!(args.job_name.is_none());
        assert!(args.nodelist.is_none());
    }

    #[test]
    #[serial(env_injection)]
    fn test_env_nodelist_displaces_directive_nodefile() {
        let env = EnvGuard::new();
        env.set("SBATCH_NODELIST", "node001");
        let args = parse_merged(&["--nodefile=nodes.txt"], &["sbatch"]);
        assert_eq!(args.nodelist.as_deref(), Some("node001"));
        assert!(
            args.nodefile.is_none(),
            "env nodelist must not leave the directive nodefile in play"
        );
    }

    #[test]
    #[serial(env_injection)]
    fn test_cli_nodefile_wins_over_env_nodelist() {
        let env = EnvGuard::new();
        env.set("SBATCH_NODELIST", "node001");
        let args = parse_merged(&[], &["sbatch", "-F", "nodes.txt"]);
        assert_eq!(args.nodefile.as_deref(), Some("nodes.txt"));
        assert!(args.nodelist.is_none());
    }

    // --- sbatch --wrap ---

    #[test]
    fn test_wrap_command_body_matches_slurm() {
        assert_eq!(
            wrap_command_body("echo hi"),
            "#!/bin/sh\n# This script was created by sbatch --wrap.\n\necho hi\n"
        );
    }

    #[test]
    fn test_choose_body_source_wrap_wins() {
        assert_eq!(
            choose_body_source(Some("srun x".into()), None, false, true).unwrap(),
            BodySource::Wrap("srun x".into())
        );
    }

    #[test]
    fn test_choose_body_source_file() {
        assert_eq!(
            choose_body_source(None, Some("job.sh".into()), false, true).unwrap(),
            BodySource::File("job.sh".into())
        );
    }

    #[test]
    fn piped_script_directives_size_the_job() {
        let script = "#!/bin/sh\n#SBATCH --cpus-per-task=4\n#SBATCH --mem=2048M\nhostname\n";
        let cli = vec!["sbatch".to_string(), "--parsable".to_string()];
        let (text, piped) = directive_script(&cli, false, || Ok(script.to_string())).unwrap();
        let directives = parse_sbatch_directives(text.as_deref().unwrap());
        let args = resolve_sbatch_args(&directives, &cli).unwrap();
        let spec =
            build_sbatch_job_spec_from(args, None, "sbatch", false, || Ok(piped.clone().unwrap()))
                .unwrap();
        assert_eq!(spec.cpus_per_task, 4);
        assert_eq!(spec.memory_per_node_mb, 2048);
        assert_eq!(spec.script, script);

        // On a terminal, or with --wrap, stdin is not the script and is left unread.
        let unread = || -> std::io::Result<String> { panic!("stdin must not be read") };
        assert_eq!(directive_script(&cli, true, unread).unwrap(), (None, None));
        let wrap = vec!["sbatch".into(), "--wrap".into(), "hostname".into()];
        assert_eq!(
            directive_script(&wrap, false, unread).unwrap(),
            (None, None)
        );
        let mpi_list = vec!["sbatch".into(), "--mpi=list".into()];
        assert_eq!(
            directive_script(&mpi_list, false, unread).unwrap(),
            (None, None)
        );
    }

    #[test]
    fn directives_cannot_steer_the_client() {
        let cli = vec!["sbatch".to_string()];
        for directive in [
            vec!["--controller=http://elsewhere:6817"],
            vec!["--controller", "http://elsewhere:6817"],
            vec!["other.sh"],
            vec!["--wrap", "hostname"],
        ] {
            let directive: Vec<String> = directive.iter().map(|s| s.to_string()).collect();
            let err = resolve_sbatch_args(&directive, &cli)
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("cannot be set in an #SBATCH line"),
                "{directive:?}: {err}"
            );
        }
        // The command line still may.
        let cli: Vec<String> = ["sbatch", "--controller", "http://ctl:6817", "job.sh"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let args = resolve_sbatch_args(&["--cpus-per-task=2".into()], &cli).unwrap();
        assert_eq!(args.controller, "http://ctl:6817");
        assert_eq!(args.script.as_deref(), Some("job.sh"));
    }

    #[test]
    fn test_choose_body_source_stdin_when_piped() {
        assert_eq!(
            choose_body_source(None, None, false, false).unwrap(),
            BodySource::Stdin
        );
    }

    #[test]
    fn test_choose_body_source_errors_on_tty_with_no_input() {
        assert!(choose_body_source(None, None, false, true).is_err());
    }

    #[test]
    fn test_wrap_conflicts_with_script() {
        let res = SbatchArgs::try_parse_from(["sbatch", "--wrap=echo hi", "job.sh"]);
        assert!(res.is_err(), "--wrap and a script file must conflict");
    }

    #[test]
    fn test_candidate_script_path_normal() {
        let args: Vec<String> = vec!["sbatch", "job.sh"]
            .into_iter()
            .map(Into::into)
            .collect();
        assert_eq!(candidate_script_path(&args), Some("job.sh".to_string()));
    }

    #[test]
    fn test_candidate_script_path_with_trailing_args() {
        let args: Vec<String> = vec!["sbatch", "job.sh", "arg1", "arg2"]
            .into_iter()
            .map(Into::into)
            .collect();
        assert_eq!(candidate_script_path(&args), Some("job.sh".to_string()));
    }

    #[test]
    fn test_candidate_script_path_wrap_flag() {
        let args: Vec<String> = vec!["sbatch", "--wrap", "run.sh"]
            .into_iter()
            .map(Into::into)
            .collect();
        assert_eq!(candidate_script_path(&args), None);
    }

    #[test]
    fn test_candidate_script_path_wrap_equals() {
        let args: Vec<String> = vec!["sbatch", "--wrap=echo hi"]
            .into_iter()
            .map(Into::into)
            .collect();
        assert_eq!(candidate_script_path(&args), None);
    }

    #[test]
    fn test_candidate_script_path_trailing_flag() {
        let args: Vec<String> = vec!["sbatch", "--nodes=2"]
            .into_iter()
            .map(Into::into)
            .collect();
        assert_eq!(candidate_script_path(&args), None);
    }

    #[test]
    fn test_candidate_script_path_bare_sbatch() {
        let args: Vec<String> = vec!["sbatch"].into_iter().map(Into::into).collect();
        assert_eq!(candidate_script_path(&args), None);
    }

    #[test]
    fn test_default_job_name_stdin() {
        assert_eq!(default_job_name(None, None, false), "sbatch");
    }

    #[test]
    fn test_default_job_name_wrap() {
        assert_eq!(default_job_name(None, None, true), "wrap");
    }

    #[test]
    fn test_default_job_name_explicit() {
        assert_eq!(default_job_name(Some("mine"), None, false), "mine");
    }

    #[test]
    fn test_default_job_name_explicit_overrides_wrap() {
        assert_eq!(default_job_name(Some("mine"), None, true), "mine");
    }

    #[test]
    fn test_default_job_name_from_script() {
        assert_eq!(default_job_name(None, Some("job.sh"), false), "job.sh");
    }

    #[test]
    fn test_default_job_name_explicit_overrides_script() {
        assert_eq!(
            default_job_name(Some("mine"), Some("job.sh"), false),
            "mine"
        );
    }

    #[test]
    fn test_wrap_job_name_override() {
        let args = SbatchArgs::try_parse_from(["sbatch", "-J", "mine", "--wrap=echo hi"]).unwrap();
        assert_eq!(args.job_name.as_deref(), Some("mine"));
    }

    #[test]
    fn test_wrap_string_not_parsed_for_directives() {
        let directives = parse_sbatch_directives("#SBATCH --nodes=9\n");
        assert_eq!(directives, vec!["--nodes=9"]);
        assert_eq!(
            wrap_command_body("#SBATCH --nodes=9"),
            "#!/bin/sh\n# This script was created by sbatch --wrap.\n\n#SBATCH --nodes=9\n"
        );
    }

    #[test]
    fn test_resolve_container_image_cross_form() {
        use std::sync::Mutex;
        static ENV_LOCK: Mutex<()> = Mutex::new(());
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());

        let dir = tempfile::tempdir().unwrap();
        let stem = spur_net::oci::image_file_stem("docker://busybox:latest");
        let image_path = dir.path().join(format!("{}.sqsh", stem));
        std::fs::write(&image_path, b"fake").unwrap();

        let prev = std::env::var_os("SPUR_IMAGE_DIR");
        std::env::set_var("SPUR_IMAGE_DIR", dir.path());

        let resolved = resolve_container_image(Some("busybox"));

        match prev {
            Some(v) => std::env::set_var("SPUR_IMAGE_DIR", v),
            None => std::env::remove_var("SPUR_IMAGE_DIR"),
        }

        assert_eq!(
            resolved,
            image_path.to_string_lossy(),
            "bare 'busybox' must resolve to the image imported as 'docker://busybox:latest'"
        );
    }

    // --- sbatch --wait ---

    #[test]
    fn wait_flag_parsed_long() {
        let args = SbatchArgs::try_parse_from(["sbatch", "--wait", "--wrap=echo hi"]).unwrap();
        assert!(args.wait);
    }

    #[test]
    fn wait_flag_parsed_short() {
        let args = SbatchArgs::try_parse_from(["sbatch", "-W", "--wrap=echo hi"]).unwrap();
        assert!(args.wait);
    }

    #[test]
    fn wait_flag_default_false() {
        let args = SbatchArgs::try_parse_from(["sbatch", "--wrap=echo hi"]).unwrap();
        assert!(!args.wait);
    }

    #[test]
    fn wait_combined_with_parsable() {
        let args = SbatchArgs::try_parse_from(["sbatch", "--wait", "--parsable", "--wrap=echo hi"])
            .unwrap();
        assert!(args.wait);
        assert!(args.parsable);
    }

    #[test]
    fn wait_directive_sets_flag() {
        let args = parse_merged(&["--wait"], &["sbatch"]);
        assert!(args.wait);
    }

    #[test]
    fn terminal_exit_code_completed_propagates() {
        use spur_proto::proto::JobState;
        assert_eq!(terminal_exit_code(JobState::JobCompleted, 0), 0);
        assert_eq!(terminal_exit_code(JobState::JobCompleted, 42), 42);
    }

    #[test]
    fn terminal_exit_code_failed_clamps_to_nonzero() {
        use spur_proto::proto::JobState;
        assert_eq!(terminal_exit_code(JobState::JobFailed, 1), 1);
        assert_eq!(terminal_exit_code(JobState::JobFailed, 42), 42);
        assert_eq!(terminal_exit_code(JobState::JobFailed, 0), 1);
        assert_eq!(terminal_exit_code(JobState::JobFailed, -1), 1);
    }

    #[test]
    fn terminal_exit_code_other_states_exit_one() {
        use spur_proto::proto::JobState;
        for state in [
            JobState::JobCancelled,
            JobState::JobTimeout,
            JobState::JobNodeFail,
            JobState::JobDeadline,
            JobState::JobOutOfMemory,
        ] {
            assert_eq!(terminal_exit_code(state, 0), 1, "state {:?}", state);
        }
    }

    #[test]
    fn non_terminal_states_excluded_from_is_terminal() {
        for state in [
            spur_core::job::JobState::Pending,
            spur_core::job::JobState::Running,
            spur_core::job::JobState::Completing,
            spur_core::job::JobState::Suspended,
            spur_core::job::JobState::Preempted,
            spur_core::job::JobState::Requeued,
        ] {
            assert!(!state.is_terminal(), "{:?} must not be terminal", state);
        }
    }

    // --- wait_for_job integration tests against mock controller ---

    fn job_info(state: i32, exit_code: i32) -> spur_proto::proto::JobInfo {
        spur_proto::proto::JobInfo {
            state,
            exit_code,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn wait_polls_through_pending_to_completed() {
        let (addr, capture) = crate::mock_controller::spawn().await;
        capture.set_submit_job_id(99);
        capture.set_get_job_sequence(vec![
            job_info(0, 0), // PENDING
            job_info(1, 0), // RUNNING
            job_info(3, 0), // COMPLETED
        ]);
        let mut client = crate::mock_controller::client(addr).await;
        let code = wait_for_job(&mut client, 99, "testuser").await;
        assert_eq!(code, 0);
        assert!(capture.get_job_calls() >= 3);
    }

    #[tokio::test]
    async fn wait_propagates_nonzero_exit_code() {
        let (addr, capture) = crate::mock_controller::spawn().await;
        capture.set_get_job_sequence(vec![
            job_info(0, 0),  // PENDING
            job_info(4, 42), // FAILED exit 42
        ]);
        let mut client = crate::mock_controller::client(addr).await;
        let code = wait_for_job(&mut client, 1, "testuser").await;
        assert_eq!(code, 42);
    }

    #[tokio::test]
    async fn wait_clamps_negative_exit_code() {
        let (addr, capture) = crate::mock_controller::spawn().await;
        capture.set_get_job_sequence(vec![
            job_info(4, -1), // FAILED sentinel
        ]);
        let mut client = crate::mock_controller::client(addr).await;
        let code = wait_for_job(&mut client, 1, "testuser").await;
        assert_eq!(code, 1);
    }

    #[tokio::test]
    async fn wait_skips_suspended_and_preempted() {
        let (addr, capture) = crate::mock_controller::spawn().await;
        capture.set_get_job_sequence(vec![
            job_info(1, 0), // RUNNING
            job_info(9, 0), // SUSPENDED
            job_info(8, 0), // PREEMPTED
            job_info(0, 0), // PENDING (requeued)
            job_info(1, 0), // RUNNING again
            job_info(3, 7), // COMPLETED exit 7
        ]);
        let mut client = crate::mock_controller::client(addr).await;
        let code = wait_for_job(&mut client, 1, "testuser").await;
        assert_eq!(code, 7);
        assert!(capture.get_job_calls() >= 6);
    }

    #[tokio::test]
    async fn wait_exits_on_permanent_rpc_error() {
        let (addr, capture) = crate::mock_controller::spawn().await;
        capture.set_get_job_error(tonic::Code::NotFound);
        let mut client = crate::mock_controller::client(addr).await;
        let code = wait_for_job(&mut client, 1, "testuser").await;
        assert_eq!(code, 1);
        assert_eq!(capture.get_job_calls(), 1);
    }

    #[tokio::test]
    async fn wait_cancelled_exits_one() {
        let (addr, capture) = crate::mock_controller::spawn().await;
        capture.set_get_job_sequence(vec![
            job_info(0, 0),  // PENDING
            job_info(5, -1), // CANCELLED
        ]);
        let mut client = crate::mock_controller::client(addr).await;
        let code = wait_for_job(&mut client, 1, "testuser").await;
        assert_eq!(code, 1);
    }

    #[tokio::test]
    async fn wait_timeout_exits_one() {
        let (addr, capture) = crate::mock_controller::spawn().await;
        capture.set_get_job_sequence(vec![
            job_info(1, 0),  // RUNNING
            job_info(6, -1), // TIMEOUT
        ]);
        let mut client = crate::mock_controller::client(addr).await;
        let code = wait_for_job(&mut client, 1, "testuser").await;
        assert_eq!(code, 1);
    }

    // --- Kubernetes cluster jobs ---

    fn k8s_argv(extra: &[&str]) -> Vec<String> {
        let mut argv = vec!["sbatch".to_string()];
        argv.extend(extra.iter().map(|s| s.to_string()));
        argv
    }

    fn k8s_spec(directives: &[&str], extra: &[&str]) -> Result<JobSpec> {
        let directives: Vec<String> = directives.iter().map(|s| s.to_string()).collect();
        let argv = k8s_argv(extra);
        let args = resolve_sbatch_args(&directives, &argv).map_err(anyhow::Error::from)?;
        build_sbatch_job_spec_from(args, None, "sbatch", true, || {
            Err(std::io::Error::other("a test must not read stdin"))
        })
    }

    #[test]
    #[serial(env_injection)]
    fn an_unresolved_cluster_request_is_an_error_not_an_ordinary_job() {
        let _env = EnvGuard::new();
        let args = SbatchArgs::parse_from(["sbatch", "--k8s", "--k8s-name", "dev", "--wrap", "x"]);
        let err = build_sbatch_job_spec(args, None, "sbatch").unwrap_err();
        assert!(err.to_string().contains("not resolved"), "{err}");
    }

    #[test]
    #[serial(env_injection)]
    fn sbatch_k8s_flags_build_spec() {
        let _env = EnvGuard::new();
        let spec = k8s_spec(&[], &["--k8s", "--k8s-name", "dev", "--wrap", "x"]).unwrap();
        let k8s = spec.k8s.expect("cluster request");
        assert_eq!(
            (k8s.name.as_str(), k8s.distro.as_str(), k8s.control_plane),
            ("dev", "k0s", 1)
        );

        let argv = ["--k8s=k0s", "--k8s-name=dev", "--k8s-control-plane", "3"];
        let spec = k8s_spec(&[], &[&argv[..], &["-N", "3", "--wrap", "x"]].concat()).unwrap();
        let k8s = spec.k8s.expect("cluster request");
        assert_eq!((k8s.distro.as_str(), k8s.control_plane), ("k0s", 3));
    }

    #[test]
    #[serial(env_injection)]
    fn sbatch_k8s_requires_name() {
        let _env = EnvGuard::new();
        let err = k8s_spec(&[], &["--k8s", "--wrap", "x"]).unwrap_err();
        assert!(
            err.to_string().contains("--k8s requires --k8s-name NAME"),
            "{err}"
        );
        assert!(err.to_string().contains("job id is not known"), "{err}");
    }

    #[test]
    #[serial(env_injection)]
    fn sbatch_k8s_name_without_k8s_is_rejected() {
        let _env = EnvGuard::new();
        let err = k8s_spec(&[], &["--k8s-name", "dev", "--wrap", "x"]).unwrap_err();
        assert!(
            err.to_string().contains("--k8s-name requires --k8s"),
            "{err}"
        );
        let err = k8s_spec(&[], &["--k8s-control-plane", "3", "--wrap", "x"]).unwrap_err();
        assert!(
            err.to_string()
                .contains("--k8s-control-plane requires --k8s"),
            "{err}"
        );
    }

    #[test]
    #[serial(env_injection)]
    fn sbatch_k8s_rejects_an_unknown_distro() {
        let _env = EnvGuard::new();
        let err = k8s_spec(&[], &["--k8s=kind", "--k8s-name", "dev", "--wrap", "x"]).unwrap_err();
        assert!(
            err.to_string().contains("the only accepted value is k0s"),
            "{err}"
        );
    }

    #[test]
    #[serial(env_injection)]
    fn sbatch_k8s_rejects_an_invalid_name() {
        let _env = EnvGuard::new();
        for name in ["Dev", "-dev", "dev-", "a_b", &"a".repeat(64)] {
            let flag = format!("--k8s-name={name}");
            let err = k8s_spec(&[], &["--k8s", &flag, "--wrap", "x"]).unwrap_err();
            assert!(
                err.to_string().contains("lowercase letters"),
                "{name}: {err}"
            );
        }
    }

    #[test]
    #[serial(env_injection)]
    fn sbatch_k8s_rejects_a_name_of_only_digits() {
        let _env = EnvGuard::new();
        let err = k8s_spec(&[], &["--k8s", "--k8s-name", "123", "--wrap", "x"]).unwrap_err();
        assert!(err.to_string().contains("taken for a job id"), "{err}");
    }

    #[test]
    #[serial(env_injection)]
    fn sbatch_k8s_without_script_uses_wait_script() {
        let _env = EnvGuard::new();
        let spec = k8s_spec(&[], &["--k8s", "--k8s-name", "dev"]).unwrap();
        assert_eq!(spec.script, "#!/bin/sh\nexec sleep infinity\n");
    }

    #[test]
    fn sbatch_without_script_still_fails_without_k8s() {
        let err = choose_body_source(None, None, false, true).unwrap_err();
        assert!(
            err.to_string().contains("no script file specified"),
            "{err}"
        );
        assert_eq!(
            choose_body_source(None, None, true, true).unwrap(),
            BodySource::K8sWait
        );
    }

    #[test]
    fn sbatch_k8s_reads_a_script_from_stdin() {
        assert_eq!(
            choose_body_source(None, None, true, false).unwrap(),
            BodySource::Stdin
        );
        let piped = "#!/bin/sh\necho hi\n";
        assert_eq!(script_from_stdin(piped.to_string(), true), piped);
    }

    #[test]
    fn sbatch_k8s_with_empty_stdin_uses_wait_script() {
        assert_eq!(
            script_from_stdin(String::new(), true),
            "#!/bin/sh\nexec sleep infinity\n"
        );
        assert_eq!(script_from_stdin(String::new(), false), "");
    }

    #[test]
    #[serial(env_injection)]
    fn sbatch_k8s_with_whitespace_only_stdin_uses_wait_script() {
        let _env = EnvGuard::new();
        let argv = k8s_argv(&["--k8s", "--k8s-name", "dev"]);
        let args = resolve_sbatch_args(&[], &argv)
            .map_err(anyhow::Error::from)
            .unwrap();
        let spec = build_sbatch_job_spec_from(args, None, "sbatch", false, || Ok("\n".to_string()))
            .unwrap();
        assert_eq!(spec.script, crate::k8s_job_opts::WAIT_SCRIPT);
    }

    #[test]
    #[serial(env_injection)]
    fn a_cluster_job_with_fewer_tasks_than_nodes_is_a_usage_error() {
        let _env = EnvGuard::new();
        let argv = k8s_argv(&[
            "--k8s",
            "--k8s-name",
            "dev",
            "--k8s-control-plane",
            "3",
            "-N",
            "3",
            "-n",
            "1",
            "--wrap",
            "x",
        ]);
        let err = resolve_sbatch_args(&[], &argv).unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::ValueValidation);
        assert!(err.to_string().contains("one node per task"), "{err}");

        let ordinary = k8s_argv(&["-N", "3", "-n", "1", "--wrap", "x"]);
        resolve_sbatch_args(&[], &ordinary).unwrap();
    }

    #[test]
    #[serial(env_injection)]
    fn k8s_flag_errors_use_accurate_kinds() {
        use clap::error::ErrorKind;
        let _env = EnvGuard::new();
        let kind = |extra: &[&str]| {
            let argv = k8s_argv(extra);
            resolve_sbatch_args(&[], &argv).unwrap_err().kind()
        };
        assert_eq!(
            kind(&["--k8s", "--wrap", "x"]),
            ErrorKind::MissingRequiredArgument
        );
        assert_eq!(
            kind(&["--k8s-name", "d", "--wrap", "x"]),
            ErrorKind::MissingRequiredArgument
        );
        assert_eq!(
            kind(&["--k8s=kind", "--k8s-name", "d", "--wrap", "x"]),
            ErrorKind::ValueValidation
        );
        assert_eq!(
            kind(&["--k8s", "--k8s-name", "D", "--wrap", "x"]),
            ErrorKind::ValueValidation
        );
    }

    #[tokio::test]
    #[serial(env_injection)]
    async fn sbatch_k8s_fails_when_the_capability_ping_fails() {
        let _env = EnvGuard::new();
        let (addr, capture) = crate::mock_controller::spawn().await;
        capture.set_ping_error(tonic::Code::Unavailable);
        let err = main_with_args(k8s_submit_argv(addr, &["--k8s", "--k8s-name", "dev"]))
            .await
            .expect_err("an unanswered capability ping must not submit");
        assert!(
            format!("{err:#}").contains("ping to controller failed"),
            "{err:#}"
        );
        assert_eq!(capture.submit_job_calls(), 0);
    }

    #[test]
    #[serial(env_injection)]
    fn sbatch_k8s_with_a_script_submits_it_unchanged() {
        let _env = EnvGuard::new();
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("job.sh");
        let body = "#!/bin/sh\necho hello\n";
        std::fs::write(&path, body).expect("write script");
        let path = path.to_string_lossy().into_owned();
        // `--k8s` right before the script: the script must not become the flag's value.
        let spec = k8s_spec(&[], &["--k8s-name", "dev", "--k8s", &path]).unwrap();
        assert_eq!(spec.script, body);
        assert_eq!(spec.k8s.expect("cluster request").distro, "k0s");
    }

    #[test]
    #[serial(env_injection)]
    fn sbatch_k8s_directives_in_the_script_are_read() {
        let _env = EnvGuard::new();
        let directives = parse_sbatch_directives(
            "#!/bin/sh\n#SBATCH --k8s\n#SBATCH --k8s-name=fromscript\n#SBATCH --k8s-control-plane=3\n#SBATCH -N 3\n",
        );
        let spec = k8s_spec(
            &directives.iter().map(String::as_str).collect::<Vec<_>>(),
            &["--wrap", "x"],
        )
        .unwrap();
        let k8s = spec.k8s.expect("cluster request");
        assert_eq!(
            (k8s.name.as_str(), k8s.distro.as_str(), k8s.control_plane),
            ("fromscript", "k0s", 3)
        );
    }

    #[test]
    #[serial(env_injection)]
    fn sbatch_k8s_command_line_overrides_the_directive() {
        let _env = EnvGuard::new();
        let spec = k8s_spec(
            &[
                "--k8s",
                "--k8s-name=fromscript",
                "--k8s-control-plane=3",
                "-N",
                "3",
            ],
            &[
                "--k8s-name",
                "fromcli",
                "--k8s-control-plane",
                "1",
                "--wrap",
                "x",
            ],
        )
        .unwrap();
        let k8s = spec.k8s.expect("cluster request");
        assert_eq!((k8s.name.as_str(), k8s.control_plane), ("fromcli", 1));
    }

    #[test]
    #[serial(env_injection)]
    fn sbatch_k8s_does_not_add_exclusive() {
        let _env = EnvGuard::new();
        let spec = k8s_spec(&[], &["--k8s", "--k8s-name", "dev", "-N", "2"]).unwrap();
        assert!(!spec.exclusive);
        assert_eq!(spec.num_nodes, 2);
    }

    fn k8s_submit_argv(addr: std::net::SocketAddr, extra: &[&str]) -> Vec<String> {
        let mut argv = k8s_argv(&["--controller", &format!("http://{addr}")]);
        argv.extend(["--export", "NONE", "--wrap", "x"].map(String::from));
        argv.extend(extra.iter().map(|s| s.to_string()));
        argv
    }

    #[tokio::test]
    #[serial(env_injection)]
    async fn sbatch_k8s_needs_the_controller_capability() {
        let _env = EnvGuard::new();
        let (addr, capture) = crate::mock_controller::spawn().await;
        capture.set_ping_capabilities(vec![]);
        let err = main_with_args(k8s_submit_argv(addr, &["--k8s", "--k8s-name", "dev"]))
            .await
            .expect_err("an old controller must refuse a cluster job");
        assert!(
            err.to_string()
                .contains("does not support Kubernetes cluster jobs yet"),
            "{err}"
        );
        assert_eq!(capture.submit_job_calls(), 0);

        capture.set_ping_capabilities(vec![spur_core::node::CAP_K8S_JOB_CLUSTER.to_string()]);
        main_with_args(k8s_submit_argv(addr, &["--k8s", "--k8s-name", "dev"]))
            .await
            .expect("a controller with the capability accepts it");
        let specs = capture.submitted_specs();
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].k8s.as_ref().map(|k| k.name.as_str()), Some("dev"));
    }

    #[tokio::test]
    #[serial(env_injection)]
    async fn sbatch_without_k8s_does_not_check_the_capability() {
        let _env = EnvGuard::new();
        let (addr, capture) = crate::mock_controller::spawn().await;
        capture.set_ping_error(tonic::Code::Unavailable);
        main_with_args(k8s_submit_argv(addr, &[]))
            .await
            .expect("an ordinary job never pings for the capability");
        assert_eq!(capture.submit_job_calls(), 1);
        assert!(capture.submitted_specs()[0].k8s.is_none());
    }
}
