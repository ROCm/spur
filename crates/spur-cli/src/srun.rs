// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use crate::env_defaults::{
    apply_csv, apply_flag, apply_num, apply_num_opt_nonzero, apply_parsed_opt, apply_str,
    apply_string, was_cli_set,
};
use crate::resource_opts::{
    option_source, requests_gpus, require_gpus, surviving, OptionSource, CPU_CONFLICT, MEM_CONFLICT,
};
use anyhow::{Context, Result};
use clap::{ArgMatches, CommandFactory, Parser};
use spur_core::config::HooksConfig;
use spur_core::device::DeviceClass;
use spur_core::job_request::{effective_ntasks, parse_memory_mb};
use spur_core::time_limit::{parse_requested, whole_minutes};
use spur_proto::proto::slurm_controller_client::SlurmControllerClient;
use spur_proto::proto::{
    CancelJobRequest, CompleteJobRequest, CompleteJobStepRequest, ContainerSpec,
    CreateJobStepRequest, GetJobRequest, GetNodeRequest, JobSpec, JobState, RunStepRequest,
    StepGres, StepResources, StreamJobOutputChunk, StreamJobOutputRequest, SubmitJobRequest,
};
use std::collections::HashMap;
use std::io::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};

/// Run a parallel job (interactive or allocation-based).
#[derive(Parser, Debug)]
#[command(name = "srun", about = "Run a parallel job")]
pub struct SrunArgs {
    /// Job name
    #[arg(short = 'J', long)]
    pub job_name: Option<String>,

    /// Partition
    #[arg(short = 'p', long)]
    pub partition: Option<String>,

    /// Account
    #[arg(short = 'A', long)]
    pub account: Option<String>,

    /// QoS
    #[arg(short = 'q', long)]
    pub qos: Option<String>,

    /// Number of nodes
    #[arg(short = 'N', long, default_value = "1")]
    pub nodes: u32,

    /// Number of tasks (default: one per node)
    #[arg(short = 'n', long)]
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

    /// Memory per node (e.g., "4G", "4096M")
    #[arg(long)]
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

    /// Time limit
    #[arg(short = 't', long)]
    pub time: Option<String>,

    /// GRES
    // Slurm semantics: comma-lists expand to multiple GRES; a repeated --gres
    // replaces rather than accumulates (last wins).
    #[arg(long, value_delimiter = ',', overrides_with = "gres")]
    pub gres: Vec<String>,

    /// Licenses (e.g., "fluent:5", "matlab:1")
    #[arg(short = 'L', long)]
    pub licenses: Vec<String>,

    /// GPUs total across the job (e.g., "4" or "mi300x:4")
    #[arg(short = 'G', long)]
    pub gpus: Option<String>,

    /// GPUs per node
    #[arg(long)]
    pub gpus_per_node: Option<String>,

    /// GPUs per task
    #[arg(long)]
    pub gpus_per_task: Option<String>,

    /// Working directory
    #[arg(short = 'D', long)]
    pub chdir: Option<String>,

    /// CPU binding (none, rank, map_cpu, mask_cpu; topology modes cores/threads/sockets/ldoms are not applied in step mode)
    #[arg(long)]
    pub cpu_bind: Option<String>,

    /// GPU binding (closest, map_gpu, mask_gpu, none)
    #[arg(long)]
    pub gpu_bind: Option<String>,

    /// Required node features and GPU predicates: gpu.<field><op><value>, same(gpu.<field>).
    /// GPU predicates apply to new allocations only; steps inherit the allocation binding
    #[arg(short = 'C', long)]
    pub constraint: Option<String>,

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
    #[arg(short = 'x', long)]
    pub exclude: Option<String>,

    /// Target a named reservation
    #[arg(long)]
    pub reservation: Option<String>,

    /// Exclusive node allocation; =topo also keeps the job's topology base blocks to it
    #[arg(
        long,
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "",
        value_parser = crate::exclusive::parse,
        overrides_with = "exclusive"
    )]
    pub exclusive: Option<crate::exclusive::Exclusive>,

    /// Most leaf switches for the allocation, and the longest to wait for them (count[@time])
    #[arg(long)]
    pub switches: Option<String>,

    /// Nodes per segment of a block topology allocation (0 = no segments)
    #[arg(long)]
    pub segment: Option<u32>,

    /// Keep segments on separate base blocks
    #[arg(long)]
    pub spread_segments: bool,

    /// Place every segment inside one block that holds the whole job
    #[arg(long)]
    pub consolidate_segments: bool,

    /// MPI type (none, pmix). Inside an allocation, omit to inherit the job setting.
    #[arg(long)]
    pub mpi: Option<String>,

    /// Stdout file path (supports %j for job ID)
    #[arg(short = 'o', long)]
    pub output: Option<String>,

    /// Stderr file path (supports %j for job ID)
    #[arg(short = 'e', long)]
    pub error: Option<String>,

    /// Stdin file path
    #[arg(short = 'i', long)]
    pub input: Option<String>,

    /// Job step label output
    #[arg(short = 'l', long)]
    pub label: bool,

    // Container
    /// Container image (OCI ref or squashfs path)
    #[arg(long)]
    pub container_image: Option<String>,

    /// Container mounts, repeatable or comma-separated ("/src:/dst:ro", "tmpfs:/dst:size=1G")
    #[arg(long)]
    pub container_mounts: Vec<String>,

    /// Working directory inside the container
    #[arg(long)]
    pub container_workdir: Option<String>,

    /// Named container (persists across steps in an allocation)
    #[arg(long)]
    pub container_name: Option<String>,

    /// Read-only container rootfs (not yet implemented; rejected at submission)
    #[arg(long)]
    pub container_readonly: bool,

    /// Mount user home directory in container
    #[arg(long)]
    pub container_mount_home: bool,

    /// Set environment variable inside container (KEY=VAL)
    #[arg(long)]
    pub container_env: Vec<String>,

    /// Shell command run inside the container before the job script
    #[arg(long)]
    pub container_entrypoint: Option<String>,

    /// Remap user to root inside container
    #[arg(long)]
    pub container_remap_root: bool,

    /// Mount the node's credential mint socket into the container, so a nested
    /// srun there can authenticate (anything in the container can then act on
    /// the cluster as you)
    #[arg(long)]
    pub container_auth_socket: bool,

    /// Prolog script to run locally before step dispatch
    #[arg(long)]
    pub prolog: Option<String>,

    /// Epilog script to run locally after step completion
    #[arg(long)]
    pub epilog: Option<String>,

    /// Export environment variables
    #[arg(long, default_value = "ALL", overrides_with = "export")]
    pub export: String,

    /// Accepted for Slurm/PRRTE compatibility (optional value form:
    /// --kill-on-bad-exit[=0|1]). Spur's agent supervisor unconditionally
    /// terminates all step processes when any task exits abnormally; the
    /// per-task granularity this flag controls in Slurm is not implemented.
    #[arg(long, hide = true, num_args = 0..=1, default_missing_value = "1")]
    pub kill_on_bad_exit: Option<String>,

    /// Accepted for PRRTE orted daemon placement (hidden no-op).
    #[arg(long, hide = true)]
    pub external_launcher: bool,

    /// Accepted for PRRTE daemon placement. In Slurm, --no-kill keeps tasks
    /// alive after one exits abnormally; Spur's step lifecycle is managed by
    /// the agent supervisor, which always terminates step processes together.
    #[arg(long, hide = true)]
    pub no_kill: bool,

    /// Task distribution method (accepted for PRRTE compatibility; not enforced).
    #[arg(short = 'm', long, hide = true)]
    pub distribution: Option<String>,

    /// Allocate a pseudo-terminal for the job
    #[arg(long)]
    pub pty: bool,

    /// Attach to a running job (for --overlap exec-into-job)
    #[arg(long)]
    pub jobid: Option<u32>,

    /// Share resources with the running job
    #[arg(long)]
    pub overlap: bool,

    /// Controller address
    #[arg(
        long,
        env = "SPUR_CONTROLLER_ADDR",
        default_value = "http://localhost:6817"
    )]
    pub controller: String,

    /// Command and arguments
    #[arg(trailing_var_arg = true)]
    pub command: Vec<String>,
}

pub async fn main() -> Result<()> {
    main_with_args(std::env::args().collect()).await
}

pub async fn main_with_args(args: Vec<String>) -> Result<()> {
    let submit_line = crate::submitline::render(&args);
    let matches = crate::clap_exit::matches_or_exit(SrunArgs::command(), &args);
    let mut args = crate::clap_exit::from_matches_or_exit::<SrunArgs>(&matches);

    if args.jobid.is_some() && !args.overlap && !args.external_launcher {
        anyhow::bail!(
            "--jobid requires --overlap (or --external-launcher for PRRTE daemon placement)"
        );
    }

    if args.container_readonly {
        return Err(spur_core::job_validate::SpecError::ReadOnlyContainer.into());
    }

    resolve_srun_env(&matches, &mut args)?;
    crate::socket_mounts::refuse_ungranted_socket_mounts(
        &args.container_mounts,
        args.container_auth_socket,
    )?;
    args.nodelist = crate::nodelist::resolve(args.nodelist.take(), args.nodefile.take())?;

    validate_step_constraints(
        args.constraint.as_deref(),
        args.jobid.is_some()
            || std::env::var("SPUR_JOB_ID")
                .ok()
                .and_then(|id| id.parse::<u32>().ok())
                .is_some(),
    )?;

    // --jobid routing: two distinct use cases share --jobid.
    //
    // (a) Interactive attach: `srun --jobid=<id> [--overlap] [--pty] [cmd]`
    //     A user attaching to a running job. Routes to the PTY path, which
    //     creates a single-task, overlap step in the job's allocation.
    //
    // (b) Daemon placement: `srun --jobid=<id> --external-launcher -N<n> prted`
    //     PRRTE's plm:slurm placing orted daemons across the allocation.
    //     Routes to the step dispatch path, which creates a multi-task,
    //     multi-node step honoring -N/--ntasks/--ntasks-per-node.
    //
    // --external-launcher is the distinguishing signal: PRRTE always passes
    // it, regular users never do. Without it, --jobid stays on the PTY path
    // to preserve the existing interactive-attach behavior (and its env
    // isolation properties — the PTY path does not inherit daemon env).
    if let Some(job_id) = args.jobid {
        if !args.external_launcher {
            refuse_typed_jobid_attach(&args, &matches)?;
            let warnings = step_unsupported_warnings(&args)
                .into_iter()
                .chain(pty_step_unsupported_warnings(&args, &matches));
            for warning in warnings {
                eprintln!("{warning}");
            }
            let node = first_node(args.nodelist.as_deref().unwrap_or_default());
            let channel = spur_client::auth::connect(&args.controller)
                .await
                .context("cannot connect to controller")?;
            let mut ctrl = spur_proto::controller_client(channel);
            let job = ctrl
                .get_job(GetJobRequest { job_id })
                .await
                .context("failed to get job info")?
                .into_inner();
            let known_owner = (!job.user.is_empty()).then_some(job.user.as_str());
            let user = crate::interactive::job_caller_user(&mut ctrl, job_id, known_owner).await?;
            let exit_code = run_interactive_pty(
                &mut ctrl,
                job_id,
                args.command.clone(),
                node,
                &user,
                container_spec_from_srun_args(&args),
                PtySession::Extra,
            )
            .await?;
            std::process::exit(exit_code);
        }
    }

    if args.mpi.as_deref() == Some("list") {
        let mpi_cfg = load_mpi_config();
        for line in spur_core::mpi::mpi_list_lines(&mpi_cfg.plugin_dir) {
            println!("{line}");
        }
        return Ok(());
    }

    let step_mode = (args.jobid.is_some() && args.external_launcher)
        || std::env::var("SPUR_JOB_ID")
            .ok()
            .and_then(|id| id.parse::<u32>().ok())
            .is_some();
    let resolved_mpi = resolve_srun_mpi(&args, &matches, step_mode)?;

    if args.command.is_empty() {
        eprintln!("srun: no command specified");
        std::process::exit(1);
    }

    // Resolve hooks: CLI flags override config file
    let mut hooks = load_hooks_config();
    if let Some(ref prolog) = args.prolog {
        hooks.srun_prolog = Some(prolog.clone());
    }
    if let Some(ref epilog) = args.epilog {
        hooks.srun_epilog = Some(epilog.clone());
    }

    let work_dir = args
        .chdir
        .clone()
        .unwrap_or_else(|| std::env::current_dir().unwrap().to_string_lossy().into());

    // SrunProlog: run locally before dispatching
    if let Some(ref srun_prolog) = hooks.srun_prolog {
        let ctx = srun_hook_context("prolog_srun", &work_dir);
        spur_core::hooks::run_hook(srun_prolog, &ctx)
            .await
            .context("SrunProlog failed — step not dispatched")?;
    }

    // --jobid + --external-launcher: daemon placement inside the referenced
    // allocation. PRRTE's plm:slurm sends this to fan daemons across nodes.
    if let Some(job_id) = args.jobid {
        debug_assert!(
            args.external_launcher,
            "--jobid without --external-launcher should have taken the PTY path above"
        );
        return run_as_step(&args, &matches, job_id, &hooks, &work_dir, &resolved_mpi).await;
    }

    // Step mode: if running inside an allocation, create a step instead of a new job
    if let Ok(parent_job_id) = std::env::var("SPUR_JOB_ID") {
        if let Ok(job_id) = parent_job_id.parse::<u32>() {
            return run_as_step(&args, &matches, job_id, &hooks, &work_dir, &resolved_mpi).await;
        }
    }

    run_standalone_srun(
        &mut args,
        &matches,
        &hooks,
        &work_dir,
        &resolved_mpi,
        &submit_line,
    )
    .await
}

fn validate_step_constraints(constraint: Option<&str>, step_mode: bool) -> Result<()> {
    let constraints =
        spur_core::constraints::Constraints::parse(constraint).map_err(anyhow::Error::msg)?;
    if step_mode && constraints.has_gpu() {
        anyhow::bail!("a job step inherits its allocation's GPU binding; specify GPU property constraints on submit, alloc, or standalone run");
    }
    Ok(())
}

/// Resolve `--mpi` for standalone srun vs step mode inside an allocation.
fn resolve_srun_mpi(args: &SrunArgs, matches: &ArgMatches, step_mode: bool) -> Result<String> {
    let mpi_explicit = was_cli_set(matches, "mpi")
        || crate::env_defaults::env_first(&["SPUR_MPI_TYPE", "SLURM_MPI_TYPE"]).is_some();
    if step_mode && !mpi_explicit && args.mpi.is_none() {
        return Ok(String::new());
    }
    let raw = args.mpi.as_deref().unwrap_or(spur_core::mpi::MPI_NONE);
    Ok(spur_core::mpi::parse_mpi_option(raw)
        .map_err(|e| anyhow::anyhow!(e))?
        .expect("list handled above"))
}

// srun inherits these from the allocation's exported SLURM_* vars, unlike
// sbatch/salloc which have no input env for -c.
const CPUS_PER_TASK_ENV: &[&str] = &["SPUR_CPUS_PER_TASK", "SLURM_CPUS_PER_TASK"];
const CPUS_PER_GPU_ENV: &[&str] = &["SPUR_CPUS_PER_GPU", "SLURM_CPUS_PER_GPU"];
const MEM_ENV: &[&str] = &["SPUR_MEM_PER_NODE", "SLURM_MEM_PER_NODE"];
const MEM_PER_CPU_ENV: &[&str] = &["SPUR_MEM_PER_CPU", "SLURM_MEM_PER_CPU"];
const MEM_PER_GPU_ENV: &[&str] = &["SPUR_MEM_PER_GPU", "SLURM_MEM_PER_GPU"];

// Both members here have a real input env var, so (unlike sbatch/salloc) an
// env-vs-env conflict is reachable; name the `SLURM_*` vars the allocation
// actually exported.
const CPU_ENV_CONFLICT: &str = "SLURM_CPUS_PER_TASK and SLURM_CPUS_PER_GPU are mutually exclusive";
// Matches Slurm's own wording (src/common/slurm_opt.c's env-conflict fatal()).
const MEM_ENV_CONFLICT: &str =
    "SLURM_MEM_PER_CPU, SLURM_MEM_PER_GPU, and SLURM_MEM_PER_NODE are mutually exclusive";

/// Apply environment-variable defaults to any flag not set on the command
/// line. srun mirrors real Slurm: most flags read `SLURM_*` (inherited from an
/// allocation's output vars), a few read genuine `SRUN_*`, and each also
/// accepts its `SPUR_*` native twin. CLI always overrides env.
fn resolve_srun_env(matches: &ArgMatches, args: &mut SrunArgs) -> Result<()> {
    crate::switches::apply_env(
        matches,
        &mut args.switches,
        &["SPUR_REQ_SWITCH", "SLURM_REQ_SWITCH"],
        &["SPUR_WAIT4SWITCH", "SLURM_WAIT4SWITCH"],
    );
    crate::env_defaults::apply_parsed_opt(
        matches,
        "segment",
        &["SRUN_SEGMENT_SIZE"],
        &mut args.segment,
    )?;
    apply_str(
        matches,
        "job_name",
        &["SPUR_JOB_NAME", "SLURM_JOB_NAME"],
        &mut args.job_name,
    );
    apply_str(
        matches,
        "partition",
        &[
            "SPUR_PARTITION",
            "SPUR_JOB_PARTITION",
            "SLURM_PARTITION",
            "SLURM_JOB_PARTITION",
        ],
        &mut args.partition,
    );
    apply_str(
        matches,
        "account",
        &[
            "SPUR_ACCOUNT",
            "SPUR_JOB_ACCOUNT",
            "SLURM_ACCOUNT",
            "SLURM_JOB_ACCOUNT",
        ],
        &mut args.account,
    );
    apply_str(
        matches,
        "qos",
        &["SPUR_QOS", "SPUR_JOB_QOS", "SLURM_QOS", "SLURM_JOB_QOS"],
        &mut args.qos,
    );
    apply_num(
        matches,
        "nodes",
        &[
            "SPUR_NNODES",
            "SPUR_JOB_NUM_NODES",
            "SLURM_NNODES",
            "SLURM_JOB_NUM_NODES",
        ],
        &mut args.nodes,
    )?;
    apply_parsed_opt(
        matches,
        "ntasks",
        &["SPUR_NTASKS", "SPUR_NPROCS", "SLURM_NTASKS", "SLURM_NPROCS"],
        &mut args.ntasks,
    )?;
    apply_parsed_opt(
        matches,
        "cpus_per_task",
        CPUS_PER_TASK_ENV,
        &mut args.cpus_per_task,
    )?;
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
    )?;
    apply_str(
        matches,
        "mem_per_gpu",
        MEM_PER_GPU_ENV,
        &mut args.mem_per_gpu,
    );
    apply_str(
        matches,
        "time",
        &["SPUR_TIMELIMIT", "SLURM_TIMELIMIT"],
        &mut args.time,
    );
    apply_csv(
        matches,
        "gres",
        &["SPUR_GRES", "SLURM_GRES"],
        &mut args.gres,
    );
    apply_str(
        matches,
        "gpus",
        &["SPUR_GPUS", "SLURM_GPUS"],
        &mut args.gpus,
    );
    apply_str(
        matches,
        "gpus_per_node",
        &["SPUR_GPUS_PER_NODE", "SLURM_GPUS_PER_NODE"],
        &mut args.gpus_per_node,
    );
    apply_str(
        matches,
        "gpus_per_task",
        &["SPUR_GPUS_PER_TASK", "SLURM_GPUS_PER_TASK"],
        &mut args.gpus_per_task,
    );
    apply_str(
        matches,
        "chdir",
        &[
            "SPUR_REMOTE_CWD",
            "SPUR_WORKING_DIR",
            "SLURM_REMOTE_CWD",
            "SLURM_WORKING_DIR",
        ],
        &mut args.chdir,
    );
    apply_str(
        matches,
        "cpu_bind",
        &["SPUR_CPU_BIND", "SLURM_CPU_BIND"],
        &mut args.cpu_bind,
    );
    apply_str(
        matches,
        "gpu_bind",
        &["SPUR_GPU_BIND", "SLURM_GPU_BIND"],
        &mut args.gpu_bind,
    );
    apply_str(
        matches,
        "constraint",
        &["SPUR_CONSTRAINT", "SLURM_CONSTRAINT"],
        &mut args.constraint,
    );
    apply_str(
        matches,
        "reservation",
        &["SPUR_RESERVATION", "SLURM_RESERVATION"],
        &mut args.reservation,
    );
    apply_str(
        matches,
        "mpi",
        &["SPUR_MPI_TYPE", "SLURM_MPI_TYPE"],
        &mut args.mpi,
    );
    apply_flag(
        matches,
        "label",
        &["SPUR_LABELIO", "SLURM_LABELIO"],
        &mut args.label,
    );
    apply_str(
        matches,
        "output",
        &["SPUR_OUTPUT", "SRUN_OUTPUT"],
        &mut args.output,
    );
    apply_str(
        matches,
        "error",
        &["SPUR_ERROR", "SRUN_ERROR"],
        &mut args.error,
    );
    apply_str(
        matches,
        "input",
        &["SPUR_INPUT", "SRUN_INPUT"],
        &mut args.input,
    );
    apply_str(
        matches,
        "container_image",
        &["SPUR_CONTAINER", "SRUN_CONTAINER"],
        &mut args.container_image,
    );
    apply_str(
        matches,
        "prolog",
        &["SPUR_PROLOG", "SLURM_PROLOG"],
        &mut args.prolog,
    );
    apply_str(
        matches,
        "epilog",
        &["SPUR_EPILOG", "SLURM_EPILOG"],
        &mut args.epilog,
    );
    // Slurm's sbatch sets SLURM_EXPORT_ENV so nested steps inherit its mode.
    // An explicit `srun --export=ALL` still wins, undoing an inherited NONE.
    // SRUN_EXPORT_ENV is Slurm's srun-only override, taking precedence over the
    // inherited SLURM_EXPORT_ENV.
    apply_string(
        matches,
        "export",
        &["SPUR_EXPORT_ENV", "SRUN_EXPORT_ENV", "SLURM_EXPORT_ENV"],
        &mut args.export,
    );

    Ok(())
}

/// Resolve the CPU and memory per-GPU conflict groups with Slurm's
/// option-source rule, for a standalone srun submitting a new job. Never
/// called in step mode: a step inherits the allocation's own
/// `SLURM_CPUS_PER_TASK`/`SLURM_CPUS_PER_GPU` pair, which must not conflict.
fn resolve_job_option_conflicts(matches: &ArgMatches, args: &mut SrunArgs) -> Result<()> {
    let src = |id: &str, env: &[&str], set: bool| option_source(was_cli_set(matches, id), env, set);

    let keep = surviving(
        &[
            src(
                "cpus_per_task",
                CPUS_PER_TASK_ENV,
                args.cpus_per_task.is_some(),
            ),
            src(
                "cpus_per_gpu",
                CPUS_PER_GPU_ENV,
                args.cpus_per_gpu.is_some(),
            ),
        ],
        CPU_CONFLICT,
        CPU_ENV_CONFLICT,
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

struct ResolvedIoPaths {
    stdout: String,
    stderr: String,
    stdin: String,
}

/// Resolve I/O paths from CLI args. When `-o` is set but `-e` is not,
/// stderr follows stdout (Slurm default behavior).
fn resolve_io_paths(args: &SrunArgs) -> ResolvedIoPaths {
    let stdout = args.output.clone().unwrap_or_default();
    let stderr = args.error.clone().unwrap_or_else(|| {
        if stdout.is_empty() {
            String::new()
        } else {
            stdout.clone()
        }
    });
    let stdin = args.input.clone().unwrap_or_default();
    ResolvedIoPaths {
        stdout,
        stderr,
        stdin,
    }
}

#[derive(Debug)]
struct StepDispatchResult {
    exit_code: i32,
}

fn srun_dispatch_environment(
    args: &SrunArgs,
    source: HashMap<String, String>,
) -> HashMap<String, String> {
    let mut environment = crate::export_env::resolve_export_env(&args.export, source);
    if let Some(ref cpu_bind) = args.cpu_bind {
        environment.insert("SPUR_CPU_BIND".into(), cpu_bind.clone());
    }
    if let Some(ref gpu_bind) = args.gpu_bind {
        environment.insert("SPUR_GPU_BIND".into(), gpu_bind.clone());
    }
    if args.label {
        environment.insert("SPUR_LABEL".into(), "1".into());
    }
    environment
}

fn build_srun_job_spec(
    args: &SrunArgs,
    work_dir: &str,
    io: &ResolvedIoPaths,
    mpi: &str,
    submit_line: &str,
) -> Result<JobSpec> {
    // GPU requests use dedicated proto fields; --gres=gpu:* stays in gres.
    let gres = args.gres.clone();
    let gpus = crate::sbatch::parse_gpu_flag(args.gpus.as_deref())?;
    let gpus_per_node = crate::sbatch::parse_gpu_flag(args.gpus_per_node.as_deref())?;
    let gpus_per_task = crate::sbatch::parse_gpu_flag(args.gpus_per_task.as_deref())?;
    crate::sbatch::validate_gpu_flags(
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

    let time_limit = args
        .time
        .as_deref()
        .map(|time| parse_requested("--time", time))
        .transpose()?
        .flatten()
        .map(|limit| prost_types::Duration {
            seconds: whole_minutes(limit).num_seconds(),
            nanos: 0,
        });

    let environment = srun_dispatch_environment(args, crate::export_env::submission_env("srun"));

    let memory_mb = args
        .mem
        .as_ref()
        .map(|m| parse_memory_mb(m))
        .transpose()?
        .unwrap_or(0);
    let memory_per_cpu_mb = args
        .mem_per_cpu
        .as_ref()
        .map(|m| parse_memory_mb(m))
        .transpose()?
        .unwrap_or(0);
    let memory_per_gpu_mb = args
        .mem_per_gpu
        .as_ref()
        .map(|m| parse_memory_mb(m))
        .transpose()?
        .unwrap_or(0);

    // A --pty job's own placeholder never runs the command — the interactive
    // session does, via its own CreateJobStep + container spec — so giving the
    // placeholder the same script and container image just runs it a second,
    // unwatched time in a redundant container. Give it an inert placeholder.
    let (script, container) = if args.pty {
        ("#!/bin/bash\nsleep infinity\n".to_string(), None)
    } else {
        (build_command_script(&args.command)?, Some(args))
    };

    let (req_switch, wait4switch) = crate::switches::to_proto(args.switches.as_deref())?;

    Ok(JobSpec {
        req_switch,
        wait4switch,
        segment_size: args.segment.unwrap_or(0),
        spread_segments: args.spread_segments,
        consolidate_segments: args.consolidate_segments,
        name: args
            .job_name
            .clone()
            .unwrap_or_else(|| args.command[0].clone()),
        partition: args.partition.clone().unwrap_or_default(),
        account: args.account.clone().unwrap_or_default(),
        qos: args.qos.clone().unwrap_or_default(),
        user: crate::interactive::current_user()?,
        uid: nix::unistd::getuid().as_raw(),
        gid: nix::unistd::getgid().as_raw(),
        num_nodes: args.nodes,
        num_tasks: effective_ntasks(args.ntasks, args.ntasks_per_node, args.nodes),
        tasks_per_node: args.ntasks_per_node.unwrap_or(0),
        cpus_per_task: args.cpus_per_task.unwrap_or(0),
        memory_per_node_mb: memory_mb,
        memory_per_cpu_mb,
        gres,
        gpus,
        gpus_per_node,
        gpus_per_task,
        script,
        work_dir: work_dir.to_string(),
        stdout_path: io.stdout.clone(),
        stderr_path: io.stderr.clone(),
        stdin_path: io.stdin.clone(),
        environment,
        time_limit,
        constraint: args.constraint.clone().unwrap_or_default(),
        submit_line: submit_line.to_string(),
        nodelist: args.nodelist.clone().unwrap_or_default(),
        exclude: args.exclude.clone().unwrap_or_default(),
        reservation: args.reservation.clone().unwrap_or_default(),
        exclusive: crate::exclusive::to_proto(args.exclusive).0,
        exclusive_topo: crate::exclusive::to_proto(args.exclusive).1,
        mpi: mpi.to_string(),
        licenses: args.licenses.clone(),
        container_image: container
            .and_then(|a| a.container_image.clone())
            .unwrap_or_default(),
        container_mounts: container
            .map(|a| a.container_mounts.clone())
            .unwrap_or_default(),
        container_workdir: container
            .and_then(|a| a.container_workdir.clone())
            .unwrap_or_default(),
        container_name: container
            .and_then(|a| a.container_name.clone())
            .unwrap_or_default(),
        container_readonly: container.is_some_and(|a| a.container_readonly),
        container_mount_home: container.is_some_and(|a| a.container_mount_home),
        container_env: container
            .map(|a| {
                a.container_env
                    .iter()
                    .filter_map(|s| {
                        s.split_once('=')
                            .map(|(k, v)| (k.to_string(), v.to_string()))
                    })
                    .collect()
            })
            .unwrap_or_default(),
        container_entrypoint: container
            .and_then(|a| a.container_entrypoint.clone())
            .unwrap_or_default(),
        container_remap_root: container.is_some_and(|a| a.container_remap_root),
        container_auth_socket: container.is_some_and(|a| a.container_auth_socket),
        srun_job: true,
        pty: args.pty,
        client_keepalive: true,
        cpus_per_gpu: args.cpus_per_gpu,
        memory_per_gpu_mb,
        ..Default::default()
    })
}

/// Build the step's `ContainerSpec` from srun's container flags. Returns `None`
/// when no image is requested, so the step inherits the parent job's container
/// config (or runs on the host). srun does not surface name/readonly/entrypoint.
fn container_spec_from_srun_args(args: &SrunArgs) -> Option<ContainerSpec> {
    let image = args.container_image.clone()?;
    if image.is_empty() {
        return None;
    }
    Some(ContainerSpec {
        image,
        mounts: args.container_mounts.clone(),
        workdir: args.container_workdir.clone().unwrap_or_default(),
        name: args.container_name.clone().unwrap_or_default(),
        // --container-readonly is rejected at submission (a no-op today), so it
        // never reaches here as true.
        readonly: false,
        mount_home: args.container_mount_home,
        env: args
            .container_env
            .iter()
            .filter_map(|s| {
                s.split_once('=')
                    .map(|(k, v)| (k.to_string(), v.to_string()))
            })
            .collect(),
        entrypoint: args.container_entrypoint.clone().unwrap_or_default(),
        remap_root: args.container_remap_root,
        auth_socket: args.container_auth_socket,
    })
}

/// What a step inside an allocation takes for itself, from the resource flags
/// typed on this command line. An allocation exports its own sizing into every
/// step's environment, so values that arrive only through env stay shared.
fn step_resources_from_cli(args: &SrunArgs, matches: &ArgMatches) -> Result<Option<StepResources>> {
    let cli = |id: &str| was_cli_set(matches, id);
    let explicit = |id: &str| {
        if cli(id) {
            OptionSource::Explicit
        } else {
            OptionSource::Unset
        }
    };
    // Every source here is `explicit` or `Unset` (never `Env`), so an
    // env-vs-env conflict can't fire; the env message is never shown.
    surviving(
        &[explicit("cpus_per_task"), explicit("cpus_per_gpu")],
        CPU_CONFLICT,
        CPU_CONFLICT,
    )?;
    surviving(
        &[
            explicit("mem"),
            explicit("mem_per_cpu"),
            explicit("mem_per_gpu"),
        ],
        MEM_CONFLICT,
        MEM_CONFLICT,
    )?;

    let memory_mb = if cli("mem") {
        args.mem.as_deref().map(parse_memory_mb).transpose()?
    } else {
        None
    };
    let memory_per_cpu_mb = if cli("mem_per_cpu") {
        args.mem_per_cpu
            .as_deref()
            .map(parse_memory_mb)
            .transpose()?
    } else {
        None
    };
    let memory_per_gpu_mb = if cli("mem_per_gpu") {
        args.mem_per_gpu
            .as_deref()
            .map(parse_memory_mb)
            .transpose()?
    } else {
        None
    };

    let gpu_flag = |id: &str, value: &Option<String>| -> Result<Option<(String, u32)>> {
        match value {
            Some(v) if cli(id) => step_gpu_request(v).map(Some),
            _ => Ok(None),
        }
    };
    let gpus = gpu_flag("gpus", &args.gpus)?;
    let gpus_per_task = gpu_flag("gpus_per_task", &args.gpus_per_task)?;
    let gres_gpus = if cli("gres") {
        step_gres_gpu_request(&args.gres)
    } else {
        None
    };
    let gpus_per_node = gpu_flag("gpus_per_node", &args.gpus_per_node)?;
    let form_count = [&gpus, &gpus_per_task, &gres_gpus, &gpus_per_node]
        .iter()
        .filter(|f| f.is_some())
        .count();
    if form_count > 1 {
        anyhow::bail!(
            "only one GPU request form (--gpus, --gpus-per-node, --gpus-per-task, or a gpu --gres) may be set"
        );
    }
    let gpu_type = gpus
        .as_ref()
        .or(gpus_per_task.as_ref())
        .or(gres_gpus.as_ref())
        .or(gpus_per_node.as_ref())
        .map(|(t, _)| t.clone())
        .unwrap_or_default();

    let mut resources = StepResources {
        cpus_per_task: args.cpus_per_task.filter(|_| cli("cpus_per_task")),
        memory_mb,
        gpus: gpus.map(|(_, c)| c),
        gpus_per_node: gpus_per_node.map(|(_, c)| c).or(gres_gpus.map(|(_, c)| c)),
        gpus_per_task: gpus_per_task.map(|(_, c)| c),
        cpus_per_gpu: args.cpus_per_gpu.filter(|_| cli("cpus_per_gpu")),
        memory_per_gpu_mb,
        memory_per_cpu_mb,
        gpu_type,
        gres: if cli("gres") {
            step_gres_nic_requests(&args.gres)?
        } else {
            Vec::new()
        },
    };

    let typed = resources != StepResources::default();
    let cpu_typed = resources.cpus_per_task.is_some() || resources.cpus_per_gpu.is_some();
    let gpu_form = resources.gpus.is_some_and(|n| n > 0)
        || resources.gpus_per_node.is_some_and(|n| n > 0)
        || resources.gpus_per_task.is_some_and(|n| n > 0);
    if typed && !cpu_typed {
        // As Slurm, a step sizes CPUs (and --mem-per-cpu) from the job's
        // exported values when it gives no CPU flag of its own.
        if gpu_form && args.cpus_per_gpu.is_some_and(|n| n > 0) {
            resources.cpus_per_gpu = args.cpus_per_gpu;
        } else {
            resources.cpus_per_task = args.cpus_per_task.filter(|n| *n > 0);
        }
    }

    Ok((resources != StepResources::default()).then_some(resources))
}

/// A step's GPU count, with an optional type. Unlike a job's, zero is a
/// request: the step gets no GPU.
fn step_gpu_request(value: &str) -> Result<(String, u32)> {
    let value = value.trim();
    let value = value.strip_prefix("gpu:").unwrap_or(value);
    let (gpu_type, count) = match value.rsplit_once(':') {
        Some((t, c)) => (t.to_string(), c),
        None => (String::new(), value),
    };
    let count = count.parse().with_context(|| {
        format!("a step's GPU request must be a count or type:count, got '{value}'")
    })?;
    Ok((gpu_type, count))
}

/// A step's GPU gres entry, if any: the type (empty when untyped) and count.
fn step_gres_gpu_request(gres: &[String]) -> Option<(String, u32)> {
    let mut found = None;
    for entry in gres {
        if let Some((name, gpu_type, count)) = spur_core::resource::parse_gres(entry) {
            if name == "gpu" {
                found = Some((gpu_type.unwrap_or_default(), count));
            }
        }
    }
    found
}

/// A step's NIC gres entries (`nic`, `vnic`). Other non-GPU kinds are not carved
/// per step and stay shared with the job, so they are left out.
fn step_gres_nic_requests(gres: &[String]) -> Result<Vec<StepGres>> {
    let mut requests = Vec::new();
    for entry in gres {
        let name = entry.trim().split(':').next().unwrap_or_default();
        if DeviceClass::of(name) != DeviceClass::Nic {
            continue;
        }
        let (name, device_type, count) =
            spur_core::resource::parse_gres(entry).with_context(|| {
                format!("a step's NIC request must be name[:type][:count], got '{entry}'")
            })?;
        requests.push(StepGres {
            name,
            device_type: device_type.unwrap_or_default(),
            count,
        });
    }
    Ok(requests)
}

/// Refuse typed step resource flags before `srun --jobid --overlap` attaches
/// to a running job: it shares the job's resources, so there is nothing to
/// carve out. Must run before `SrunProlog` and before any warning prints —
/// nothing else about this invocation should happen until this check passes.
fn refuse_typed_jobid_attach(args: &SrunArgs, matches: &ArgMatches) -> Result<()> {
    if step_resources_from_cli(args, matches)?.is_some() {
        anyhow::bail!(
            "srun --jobid attach shares the job's resources; drop -c/--mem*/--cpus-per-gpu/--gpus*/--gres"
        );
    }
    Ok(())
}

/// Confirm the controller supports step resources before sending a `RunStep`
/// that carries them; an older controller would accept the request and
/// silently ignore the carve-out.
async fn require_step_resources_capability(
    client: &mut SlurmControllerClient<spur_client::auth::AuthChannel>,
    resources: &StepResources,
) -> Result<()> {
    crate::resource_opts::require_controller_capability(
        client,
        spur_core::node::CAP_STEP_RESOURCES,
        "the controller does not support step resources (-c/--mem*/--cpus-per-gpu/--gpus*/--gres on a step); upgrade spurctld or run the step without them",
    )
    .await?;
    if !spur_core::step_shape::names_nics(resources) {
        return Ok(());
    }
    crate::resource_opts::require_controller_capability(
        client,
        spur_core::node::CAP_STEP_NICS,
        "the controller does not support NICs for a step (--gres=nic/vnic on a step); upgrade spurctld or run the step without them",
    )
    .await
}

fn install_ctrl_c_cancel(
    client: SlurmControllerClient<spur_client::auth::AuthChannel>,
    job_id: u32,
    submit_user: String,
) -> tokio::task::JoinHandle<()> {
    crate::interactive::install_ctrl_c_cancel(client, job_id, submit_user, "srun")
}

struct RunningAllocation {
    nodelist: String,
    user: String,
}

async fn wait_for_job_running(
    client: &mut SlurmControllerClient<spur_client::auth::AuthChannel>,
    job_id: u32,
) -> Result<RunningAllocation> {
    let mut poll_interval = tokio::time::interval(tokio::time::Duration::from_secs(1));
    let mut warned_unknown_state = false;

    loop {
        poll_interval.tick().await;
        let job = client
            .get_job(GetJobRequest { job_id })
            .await
            .context("failed to get job status")?
            .into_inner();

        match JobState::try_from(job.state) {
            Ok(JobState::JobRunning) if !job.nodelist.is_empty() => {
                return Ok(RunningAllocation {
                    nodelist: job.nodelist,
                    user: job.user,
                });
            }
            Ok(JobState::JobRunning) => {}
            Ok(
                JobState::JobCompleted
                | JobState::JobFailed
                | JobState::JobCancelled
                | JobState::JobTimeout
                | JobState::JobNodeFail
                | JobState::JobDeadline,
            ) => {
                anyhow::bail!(
                    "job {} reached terminal state before allocation was ready",
                    job_id
                );
            }
            Ok(_) => {}
            Err(_) if !warned_unknown_state => {
                warned_unknown_state = true;
                eprintln!(
                    "srun: warning: job {} has unrecognized state {} \
                     (controller may be newer than client)",
                    job_id, job.state
                );
            }
            Err(_) => {}
        }
    }
}

async fn emit_step_output(
    io: &ResolvedIoPaths,
    job_id: u32,
    work_dir: &str,
    stdout: &str,
    stderr: &str,
) {
    let stderr_appends = !io.stderr.is_empty() && io.stderr == io.stdout;

    if !stdout.is_empty() {
        if io.stdout.is_empty() {
            print!("{stdout}");
        } else {
            write_step_file(stdout, &io.stdout, job_id, work_dir, false).await;
        }
    }
    if !stderr.is_empty() {
        if io.stderr.is_empty() {
            eprint!("{stderr}");
        } else {
            write_step_file(stderr, &io.stderr, job_id, work_dir, stderr_appends).await;
        }
    }
}

struct StepDispatchParams<'a> {
    args: &'a SrunArgs,
    explicit_num_nodes: Option<u32>,
    requested_nodelist: Option<&'a str>,
    work_dir: &'a str,
    io: &'a ResolvedIoPaths,
    mpi: &'a str,
    user: &'a str,
    resources: Option<StepResources>,
    /// Step id once a busy-share refusal has happened, else `NO_WAITING_STEP`.
    /// The controller leaves the step runnable after such a refusal, so
    /// Ctrl-C must close it even while a retry RunStep is in flight, not just
    /// during the backoff sleep. Step id 0 is a valid step (the controller's
    /// first user step id), so it cannot double as the "not waiting" value.
    waiting_step: AtomicU64,
}

/// Sentinel meaning "no step is waiting on a busy-share retry". Step id 0 is
/// a real, valid step id, so it cannot be reused for this.
const NO_WAITING_STEP: u64 = u64::MAX;

/// Backoff and notices for a step whose share is busy, as Slurm's srun prints them.
struct BusyStepWait {
    job_id: u32,
    attempt: u32,
    last_notice: Option<std::time::Instant>,
    rng: Xorshift64,
}

const BUSY_STEP_NOTICE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);
const BUSY_STEP_MAX_DELAY: std::time::Duration = std::time::Duration::from_secs(10);

/// Minimal xorshift64* PRNG for busy-step jitter: not cryptographic, just
/// enough that two waiters seeded differently diverge.
struct Xorshift64 {
    state: u64,
}

impl Xorshift64 {
    fn new(seed: u64) -> Self {
        // xorshift requires a non-zero state or it stays stuck at 0 forever.
        Self {
            state: if seed == 0 {
                0x9e37_79b9_7f4a_7c15
            } else {
                seed
            },
        }
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.state = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
}

/// Applies up to ±25% jitter to `base`, floored at zero so two waiters on the
/// same base schedule don't retry in lockstep. `base` is already capped at
/// `BUSY_STEP_MAX_DELAY`; jitter can carry the result up to 25% past that cap.
fn jitter(rng: &mut Xorshift64, base: std::time::Duration) -> std::time::Duration {
    let base_ms = base.as_millis() as i64;
    let quarter = base_ms * 25 / 100;
    if quarter == 0 {
        return base;
    }
    let span = (2 * quarter + 1) as u64;
    let offset = (rng.next_u64() % span) as i64 - quarter;
    std::time::Duration::from_millis((base_ms + offset).max(0) as u64)
}

impl BusyStepWait {
    fn new(job_id: u32) -> Self {
        let seed = std::process::id() as u64
            ^ std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.subsec_nanos() as u64)
                .unwrap_or(0);
        Self::with_seed(job_id, seed)
    }

    fn with_seed(job_id: u32, seed: u64) -> Self {
        Self {
            job_id,
            attempt: 0,
            last_notice: None,
            rng: Xorshift64::new(seed),
        }
    }

    /// The un-jittered schedule entry for `attempt`: 1 s, doubling, capped at 10 s.
    fn base_delay(attempt: u32) -> std::time::Duration {
        std::time::Duration::from_secs(1u64 << attempt.min(4)).min(BUSY_STEP_MAX_DELAY)
    }

    /// Delay before the next try: the base schedule, jittered by up to ±25%
    /// so two multi-node steps retrying in parallel don't stay in lockstep.
    fn next_delay(&mut self) -> std::time::Duration {
        let base = Self::base_delay(self.attempt);
        self.attempt = self.attempt.saturating_add(1);
        jitter(&mut self.rng, base)
    }

    /// The line to print now, if any: the first notice once, then at most every 60 s.
    fn notice(&mut self, now: std::time::Instant) -> Option<String> {
        let state = match self.last_notice {
            None => "temporarily disabled",
            Some(last) if now.duration_since(last) >= BUSY_STEP_NOTICE_INTERVAL => "still disabled",
            Some(_) => return None,
        };
        self.last_notice = Some(now);
        Some(format!(
            "srun: Job {} step creation {state}, retrying (Requested nodes are busy)",
            self.job_id
        ))
    }
}

/// Only a refusal the controller marks as a busy share leaves the step
/// runnable for a retry; any other `ResourceExhausted` is final.
fn is_busy_share(status: &tonic::Status) -> bool {
    spur_proto::is_step_share_busy(status)
}

/// Refusals that mean the controller never launched the step; anything else
/// (a lost controller, say) may have left it running, so its outcome is kept.
fn never_launched(status: &tonic::Status) -> bool {
    matches!(
        status.code(),
        tonic::Code::InvalidArgument | tonic::Code::FailedPrecondition | tonic::Code::NotFound
    )
}

/// The step id a signal handler should abandon, from `waiting_step`'s raw
/// value, or `None` if nothing is waiting.
fn step_to_abandon(waiting: u64) -> Option<u32> {
    (waiting != NO_WAITING_STEP).then_some(waiting as u32)
}

/// Confirms a step's creation once it has already made the user wait, as
/// Slurm's srun does (`src/srun/launch.c`'s `info("%ps started", ...)` in its
/// `(i > 0) || step_queued` branch); a step that lands on the first try needs
/// no such confirmation.
fn step_created_notice(wait: &BusyStepWait, job_id: u32, step_id: u32) -> Option<String> {
    (wait.attempt > 0).then(|| format!("srun: StepId={job_id}.{step_id} started"))
}

fn oom_notice(job_id: u32, step_id: u32) -> String {
    format!(
        "srun: error: Detected an oom_kill event in StepId={job_id}.{step_id}. \
         Some of the step tasks have been OOM Killed."
    )
}

// Real gRPC sockets defeat `start_paused`'s auto-advance, so tests shrink the
// busy-share backoff instead of sleeping for real seconds.
#[cfg(test)]
thread_local! {
    static TEST_BUSY_STEP_DELAY: std::cell::Cell<Option<std::time::Duration>> =
        const { std::cell::Cell::new(None) };
}

fn busy_step_delay(wait: &mut BusyStepWait) -> std::time::Duration {
    let delay = wait.next_delay();
    #[cfg(test)]
    {
        if let Some(d) = TEST_BUSY_STEP_DELAY.with(|cell| cell.get()) {
            return d;
        }
    }
    delay
}

/// Closes a step srun gives up on before it ran. A step the controller already
/// ended is a no-op there, so failures are not worth reporting.
async fn abandon_step(
    client: &mut SlurmControllerClient<spur_client::auth::AuthChannel>,
    job_id: u32,
    step_id: u32,
    user: &str,
) {
    let complete = client.complete_job_step(CompleteJobStepRequest {
        job_id,
        step_id,
        exit_code: 0,
        user: user.to_string(),
        uid: nix::unistd::geteuid().as_raw(),
        cancelled: true,
    });
    let _ = tokio::time::timeout(TERMINAL_RPC_TIMEOUT, complete).await;
}

async fn dispatch_step(
    client: &mut SlurmControllerClient<spur_client::auth::AuthChannel>,
    job_id: u32,
    params: &StepDispatchParams<'_>,
) -> Result<StepDispatchResult> {
    let args = params.args;
    let work_dir = params.work_dir;
    let io = params.io;
    let step_mpi = params.mpi;
    let ntasks = effective_ntasks(args.ntasks, args.ntasks_per_node, args.nodes);
    let created = client
        .create_job_step(CreateJobStepRequest {
            job_id,
            command: args.command.clone(),
            num_tasks: ntasks,
            cpus_per_task: args.cpus_per_task.unwrap_or(1),
            overlap: args.overlap,
            pty: false,
            winsize: None,
            node: String::new(),
            user: params.user.to_string(),
            uid: nix::unistd::geteuid().as_raw(),
            container: container_spec_from_srun_args(args),
            num_nodes: params.explicit_num_nodes.unwrap_or(0),
            nodelist: params.requested_nodelist.unwrap_or_default().to_string(),
            job_shell: false,
        })
        .await
        .context("failed to create job step")?
        .into_inner();
    let step_id = created.step_id;
    let execution_credential = created.execution_credential;

    for warning in step_unsupported_warnings(args) {
        eprintln!("{warning}");
    }

    let environment = srun_dispatch_environment(args, crate::export_env::submission_env("srun"));
    validate_step_cpu_bind(&environment, ntasks)?;
    // Live-stream the step's output when it lands on a single node and the user
    // has not redirected to a file. The tail runs concurrently with the blocking
    // RunStep and ends when the step leaves the agent's active_steps.
    let live_node = if io.stdout.is_empty() && io.stderr.is_empty() {
        single_step_node(client, job_id).await
    } else {
        None
    };
    let mut stream_handle = live_node.map(|node| {
        let mut ctrl = client.clone();
        let user = params.user.to_string();
        tokio::spawn(async move {
            stream_step_output_live(&mut ctrl, &node, job_id, step_id, &user).await
        })
    });

    let run_step_req = RunStepRequest {
        job_id,
        command: args.command.clone(),
        uid: nix::unistd::geteuid().as_raw(),
        gid: nix::unistd::getegid().as_raw(),
        work_dir: work_dir.to_string(),
        environment,
        step_id,
        label: args.label,
        mpi: step_mpi.to_string(),
        user: params.user.to_string(),
        container: container_spec_from_srun_args(args),
        execution_credential,
        resources: params.resources.clone(),
        overlap: args.overlap,
        // The controller only reads this on a busy outcome, which only a typed step can reach.
        wait_if_busy: true,
    };
    let mut wait = BusyStepWait::new(job_id);
    let resp = loop {
        match run_step_with_retry(client, run_step_req.clone(), &args.controller).await {
            Ok(resp) => {
                params.waiting_step.store(NO_WAITING_STEP, Ordering::SeqCst);
                if let Some(notice) = step_created_notice(&wait, job_id, step_id) {
                    eprintln!("{notice}");
                }
                break resp;
            }
            Err(status) if is_busy_share(&status) => {
                if let Some(line) = wait.notice(std::time::Instant::now()) {
                    eprintln!("{line}");
                }
                // Stays set through the next RunStep too: a retry launched by
                // the controller after we gave up would otherwise complete
                // normally and overwrite the cancel we'd skip.
                params.waiting_step.store(step_id as u64, Ordering::SeqCst);
                tokio::time::sleep(busy_step_delay(&mut wait)).await;
            }
            Err(status) => {
                // Only a never-launched refusal is safe to abandon; anything else may
                // have left the step running, so its real outcome is kept instead.
                if never_launched(&status) {
                    // Keep waiting_step set until abandon_step returns, so a signal
                    // racing this await still sees a step to abandon (not a no-op).
                    abandon_step(client, job_id, step_id, params.user).await;
                    params.waiting_step.store(NO_WAITING_STEP, Ordering::SeqCst);
                    anyhow::bail!("{}", status.message());
                }
                params.waiting_step.store(NO_WAITING_STEP, Ordering::SeqCst);
                anyhow::bail!("RunStep dispatch failed: {status}");
            }
        }
    };

    if !resp.node.is_empty() {
        eprintln!("srun: dispatched to node {}", resp.node);
    }

    // The step has left active_steps, so a live tail eofs promptly; bound the
    // join so a tail that never resolved (step failed to start) can't hang, and
    // fall back to the buffered output whenever streaming didn't cover it.
    let streamed = if let Some(handle) = stream_handle.as_mut() {
        match tokio::time::timeout(std::time::Duration::from_secs(3), &mut *handle).await {
            Ok(joined) => joined.unwrap_or(false),
            Err(_) => {
                handle.abort();
                false
            }
        }
    } else {
        false
    };

    if !streamed {
        emit_step_output(io, job_id, work_dir, &resp.stdout, &resp.stderr).await;
    }
    for warning in &resp.warnings {
        eprintln!("srun: {warning}");
    }
    if resp.oom_killed {
        eprintln!("{}", oom_notice(job_id, step_id));
    }

    Ok(StepDispatchResult {
        exit_code: resp.exit_code,
    })
}

const RUN_STEP_RETRY_ATTEMPTS: u32 = 30;
const RUN_STEP_RETRY_BACKOFF: std::time::Duration = std::time::Duration::from_secs(2);

// As with the busy-share backoff: real gRPC sockets defeat `start_paused`, so
// a test shrinks this instead of sleeping for real seconds.
#[cfg(test)]
thread_local! {
    static TEST_RUN_STEP_RETRY_BACKOFF: std::cell::Cell<Option<std::time::Duration>> =
        const { std::cell::Cell::new(None) };
}

fn run_step_retry_backoff() -> std::time::Duration {
    #[cfg(test)]
    {
        if let Some(d) = TEST_RUN_STEP_RETRY_BACKOFF.with(|cell| cell.get()) {
            return d;
        }
    }
    RUN_STEP_RETRY_BACKOFF
}

fn is_transient_error(status: &tonic::Status) -> bool {
    matches!(
        status.code(),
        tonic::Code::Unavailable | tonic::Code::Unknown
    )
}

async fn run_step_with_retry(
    client: &mut SlurmControllerClient<spur_client::auth::AuthChannel>,
    req: RunStepRequest,
    controller_addr: &str,
) -> Result<spur_proto::proto::RunStepResponse, tonic::Status> {
    let mut last_error = None;
    for attempt in 0..RUN_STEP_RETRY_ATTEMPTS {
        if attempt > 0 {
            tokio::time::sleep(run_step_retry_backoff()).await;
            match spur_client::auth::connect(controller_addr).await {
                Ok(channel) => {
                    *client = spur_proto::controller_client(channel);
                }
                Err(e) => {
                    eprintln!(
                        "srun: reconnect to controller failed (attempt {}/{}): {e}",
                        attempt + 1,
                        RUN_STEP_RETRY_ATTEMPTS
                    );
                    continue;
                }
            }
        }
        match client.run_step(req.clone()).await {
            Ok(response) => return Ok(response.into_inner()),
            Err(status) if is_transient_error(&status) => {
                eprintln!(
                    "srun: lost controller connection (attempt {}/{}), reconnecting...",
                    attempt + 1,
                    RUN_STEP_RETRY_ATTEMPTS
                );
                last_error = Some(status);
            }
            Err(status) => return Err(status),
        }
    }
    Err(last_error.unwrap_or_else(|| {
        tonic::Status::unavailable(format!(
            "RunStep failed after {RUN_STEP_RETRY_ATTEMPTS} retries"
        ))
    }))
}

/// Bounds the client's terminal RPCs so a stuck controller cannot hang the
/// user's shell. Giving up does not strand the allocation: the controller
/// finishes a standalone PTY job when its shell exits, and InactiveLimit reaps
/// any other allocation once its client has gone (unless a site sets it to 0).
const TERMINAL_RPC_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

async fn release_srun_allocation(
    client: &mut SlurmControllerClient<spur_client::auth::AuthChannel>,
    job_id: u32,
    user: &str,
    exit_code: i32,
) {
    let complete = client.complete_job(CompleteJobRequest {
        job_id,
        exit_code,
        user: user.to_string(),
    });
    let complete_err = match tokio::time::timeout(TERMINAL_RPC_TIMEOUT, complete).await {
        Ok(Ok(_)) => return,
        Ok(Err(e)) => e.to_string(),
        Err(_) => "timed out".to_string(),
    };
    eprintln!("srun: warning: failed to release allocation for job {job_id}: {complete_err}");
    let cancel = client.cancel_job(CancelJobRequest {
        job_id,
        signal: 2,
        user: user.to_string(),
    });
    match tokio::time::timeout(TERMINAL_RPC_TIMEOUT, cancel).await {
        Ok(Ok(_)) => {}
        Ok(Err(ce)) => eprintln!(
            "srun: warning: failed to cancel job {job_id} after CompleteJob failure: {ce}"
        ),
        Err(_) => eprintln!("srun: warning: timed out cancelling job {job_id}"),
    }
}

/// Job-level counterpart to `run_interactive_pty`'s step completion: `Ok`
/// releases via `CompleteJob` like a non-pty step; `Err` still cancels.
async fn conclude_pty_session(
    client: &mut SlurmControllerClient<spur_client::auth::AuthChannel>,
    job_id: u32,
    owner: &str,
    result: &Result<i32>,
) {
    match result {
        Ok(exit_code) => release_srun_allocation(client, job_id, owner, *exit_code).await,
        Err(_) => {
            let cancel = client.cancel_job(CancelJobRequest {
                job_id,
                signal: 0,
                user: owner.to_string(),
            });
            let _ = tokio::time::timeout(TERMINAL_RPC_TIMEOUT, cancel).await;
        }
    }
}

// A waiting step is abandoned on SIGINT, SIGTERM, or SIGHUP alike, so one
// future races all three and reports which one fired. Signal registration
// (`install`) is split out from the wait so a test can raise the real signal
// right after registering, with no window where it could hit the default
// disposition.
struct TerminatingSignals {
    sigterm: tokio::signal::unix::Signal,
    sighup: tokio::signal::unix::Signal,
}

impl TerminatingSignals {
    fn install() -> Result<Self> {
        use tokio::signal::unix::{signal, SignalKind};
        Ok(Self {
            sigterm: signal(SignalKind::terminate()).context("install SIGTERM handler")?,
            sighup: signal(SignalKind::hangup()).context("install SIGHUP handler")?,
        })
    }

    async fn wait(&mut self) -> i32 {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => 2,
            _ = self.sigterm.recv() => 15,
            _ = self.sighup.recv() => 1,
        }
    }
}

async fn terminating_signal() -> Result<i32> {
    Ok(TerminatingSignals::install()?.wait().await)
}

async fn dispatch_step_cancellable(
    client: &mut SlurmControllerClient<spur_client::auth::AuthChannel>,
    job_id: u32,
    params: &StepDispatchParams<'_>,
    cancel_job_on_interrupt: bool,
) -> Result<StepDispatchResult> {
    if cancel_job_on_interrupt {
        return dispatch_step(client, job_id, params).await;
    }
    let mut abandon_client = client.clone();
    tokio::select! {
        result = dispatch_step(client, job_id, params) => result,
        signo = terminating_signal() => {
            let signo = signo?;
            if let Some(waiting) = step_to_abandon(params.waiting_step.load(Ordering::SeqCst)) {
                abandon_step(&mut abandon_client, job_id, waiting, params.user).await;
            }
            if signo == 2 {
                eprintln!("\nsrun: step interrupted");
            } else {
                eprintln!("\nsrun: step terminated");
            }
            std::process::exit(128 + signo);
        }
    }
}

async fn run_standalone_srun(
    args: &mut SrunArgs,
    matches: &ArgMatches,
    hooks: &HooksConfig,
    work_dir: &str,
    mpi: &str,
    submit_line: &str,
) -> Result<()> {
    resolve_job_option_conflicts(matches, args)?;
    let args: &SrunArgs = args;
    let io = resolve_io_paths(args);
    let channel = spur_client::auth::connect(&args.controller)
        .await
        .context("failed to connect to spurctld")?;
    let mut client = SlurmControllerClient::new(channel);
    let job_spec = build_srun_job_spec(args, work_dir, &io, mpi, submit_line)?;
    let submit_user = job_spec.user.clone();
    crate::resource_opts::require_per_gpu_options_capability(
        &mut client,
        job_spec.cpus_per_gpu,
        job_spec.memory_per_gpu_mb,
    )
    .await?;
    let submit_resp = client
        .submit_job(SubmitJobRequest {
            spec: Some(job_spec),
        })
        .await
        .context("job submission failed")?
        .into_inner();
    for warning in &submit_resp.warnings {
        eprintln!("srun: warning: {warning}");
    }
    let job_id = submit_resp.job_id;

    eprintln!("srun: Pending job allocation {}...", job_id);

    let ctrl_c_handle = install_ctrl_c_cancel(client.clone(), job_id, submit_user.clone());

    let running = wait_for_job_running(&mut client, job_id).await?;
    if !running.nodelist.is_empty() {
        eprintln!("srun: job {} running on {}", job_id, running.nodelist);
    }

    let known_owner = (!running.user.is_empty()).then_some(running.user.as_str());
    let owner = crate::interactive::job_caller_user(&mut client, job_id, known_owner).await?;
    if owner.is_empty() {
        anyhow::bail!("srun: job {} has no owner after allocation", job_id);
    }

    // Guard drops (and stops pinging) on every return path, including `?`.
    let _keepalive = crate::interactive::spawn_keepalive(
        client.clone(),
        args.controller.clone(),
        job_id,
        owner.clone(),
        "srun",
    );

    if args.pty {
        ctrl_c_handle.abort();
        eprintln!("srun: opening interactive session on {}", running.nodelist);
        let result = run_interactive_pty(
            &mut client,
            job_id,
            args.command.clone(),
            String::new(),
            &owner,
            container_spec_from_srun_args(args),
            PtySession::JobShell,
        )
        .await;
        conclude_pty_session(&mut client, job_id, &owner, &result).await;
        // SrunProlog already ran for this invocation; pair it.
        run_srun_epilog(hooks, work_dir).await;
        std::process::exit(result?);
    }

    let job = client
        .get_job(GetJobRequest { job_id })
        .await
        .context("failed to get job after allocation")?
        .into_inner();

    let registered = job.srun_step_dispatch; // launch-kind-ok: how the controller dispatched it
    if registered {
        let step_params = StepDispatchParams {
            args,
            explicit_num_nodes: None,
            requested_nodelist: None,
            work_dir,
            io: &io,
            mpi,
            user: &owner,
            resources: None,
            waiting_step: AtomicU64::new(NO_WAITING_STEP),
        };
        let dispatch_result =
            dispatch_step_cancellable(&mut client, job_id, &step_params, true).await;
        let exit_code = match &dispatch_result {
            Ok(result) => result.exit_code,
            Err(_) => 1,
        };
        release_srun_allocation(&mut client, job_id, &owner, exit_code).await;
        let result = dispatch_result?;
        let state = if result.exit_code == 0 {
            JobState::JobCompleted
        } else {
            JobState::JobFailed
        };
        handle_terminal_state(
            state,
            job_id,
            result.exit_code,
            work_dir,
            &io.stdout,
            hooks,
            true,
        )
        .await;
    }

    let output_streamed = if io.stdout.is_empty() {
        try_stream_output(&mut client, &running.nodelist, job_id, &owner).await
    } else {
        false
    };
    poll_for_completion(
        &mut client,
        job_id,
        work_dir,
        &io.stdout,
        hooks,
        output_streamed,
    )
    .await;

    Ok(())
}

/// Client-side output path resolution, mirroring the agent's logic.
fn resolve_output_path_client(pattern: &str, job_id: u32, work_dir: &str) -> String {
    let resolved = if pattern.is_empty() {
        format!("spur-{}.out", job_id)
    } else {
        pattern
            .replace("%j", &job_id.to_string())
            .replace("%J", &job_id.to_string())
    };

    if std::path::Path::new(&resolved).is_absolute() {
        resolved
    } else {
        std::path::PathBuf::from(work_dir)
            .join(resolved)
            .to_string_lossy()
            .into()
    }
}

/// Wrap the command argv in a bash script for batch submission.
///
/// Each argv element is shell-escaped so metacharacters (spaces, quotes, `;`,
/// `>`, `$`, globs) stay literal arguments instead of being reinterpreted by
/// the wrapper shell. This matches Slurm's semantics, where `srun` execs the
/// argv directly with no shell: `srun touch "my file"` creates one file, and
/// `srun bash -c 'a; b'` passes the whole script as a single `-c` argument.
fn build_command_script(command: &[String]) -> Result<String> {
    let cmd_line = shlex::try_join(command.iter().map(String::as_str))
        .context("command contains a NUL byte and cannot be run")?;
    Ok(format!("#!/bin/bash\n{cmd_line}\n"))
}

/// First node of a `-w` value. Interactive `--pty` attaches to a single node,
/// so a comma list reduces to its head; an empty value stays empty (controller
/// then defaults to the first allocated node). Hostlist brackets are not
/// expanded here — the controller rejects an unmatched name with a clear error.
fn first_node(nodelist: &str) -> String {
    nodelist
        .split(',')
        .next()
        .unwrap_or_default()
        .trim()
        .to_string()
}

async fn try_stream_output(
    controller: &mut SlurmControllerClient<spur_client::auth::AuthChannel>,
    nodelist: &str,
    job_id: u32,
    user: &str,
) -> bool {
    // The controller reports a hostlist, so `node[1-3]` has to be expanded
    // before a name is usable as an address.
    let Ok(nodes) = spur_core::hostlist::expand(nodelist) else {
        return false;
    };
    let Some(first_node) = nodes.first() else {
        return false;
    };

    let Ok(node_info) = controller
        .get_node(GetNodeRequest {
            name: first_node.clone(),
        })
        .await
    else {
        return false;
    };

    let agent_port = crate::interactive::agent_port_or_default(node_info.into_inner().agent_port);
    let agent_addr = format!("http://{first_node}:{agent_port}");

    let mut agent = match crate::interactive::connect_agent(&agent_addr).await {
        Ok(c) => c,
        Err(_) => return false,
    };

    let mut stream = match agent
        .stream_job_output(StreamJobOutputRequest {
            job_id,
            stream: "stdout".into(),
            user: user.to_string(),
            ..Default::default()
        })
        .await
    {
        Ok(resp) => resp.into_inner(),
        Err(_) => return false,
    };

    let stdout = std::io::stdout();
    let mut handle = stdout.lock();
    loop {
        match stream.message().await {
            Ok(Some(chunk)) => {
                if chunk.eof {
                    return true;
                }
                let _ = handle.write_all(&chunk.data);
                let _ = handle.flush();
            }
            Ok(None) => return true,
            Err(_) => return false,
        }
    }
}

/// How long a live tail waits for a restarted agent before giving up and
/// letting the caller print the buffered output instead. Covers the
/// controller's own re-attach window, so the tail outlives the RunStep it
/// accompanies rather than the other way round.
const STEP_TAIL_RECONNECT_ATTEMPTS: u32 = 30;
const STEP_TAIL_RECONNECT_BACKOFF: std::time::Duration = std::time::Duration::from_secs(2);

/// Write a step output stream's chunks to this process's stdout/stderr as they
/// arrive, returning true on a clean eof and advancing `printed` by the bytes
/// handed over. The lock is held only across each synchronous write, never an
/// await.
async fn drain_step_stream(
    mut stream: tonic::Streaming<StreamJobOutputChunk>,
    to_stderr: bool,
    printed: &mut u64,
) -> bool {
    loop {
        match stream.message().await {
            Ok(Some(chunk)) => {
                if chunk.eof {
                    return true;
                }
                if to_stderr {
                    let mut h = std::io::stderr().lock();
                    let _ = h.write_all(&chunk.data);
                    let _ = h.flush();
                } else {
                    let mut h = std::io::stdout().lock();
                    let _ = h.write_all(&chunk.data);
                    let _ = h.flush();
                }
                *printed += chunk.data.len() as u64;
            }
            Ok(None) => return true,
            Err(_) => return false,
        }
    }
}

/// Open one of a step's spool streams on the agent, resuming at `start_offset`.
async fn open_step_stream(
    agent_addr: &str,
    job_id: u32,
    step_id: u32,
    user: &str,
    to_stderr: bool,
    start_offset: u64,
) -> Option<tonic::Streaming<StreamJobOutputChunk>> {
    let mut agent = crate::interactive::connect_agent(agent_addr).await.ok()?;
    let response = agent
        .stream_job_output(StreamJobOutputRequest {
            job_id,
            step_id,
            step: Some(step_id),
            start_offset,
            stream: if to_stderr { "stderr" } else { "stdout" }.to_string(),
            user: user.to_string(),
        })
        .await
        .ok()?;
    Some(response.into_inner())
}

/// Tail one of a step's spool streams to a clean eof. A supervised step outlives
/// a restart of the agent that launched it, so a mid-tail transport loss
/// reconnects from the byte offset already printed instead of giving up — giving
/// up would make the caller reprint the whole spool from its buffered fallback.
async fn tail_step_stream(
    agent_addr: &str,
    job_id: u32,
    step_id: u32,
    user: &str,
    to_stderr: bool,
) -> bool {
    let mut printed: u64 = 0;
    // A first connection that fails means live streaming is simply unavailable;
    // only a tail that was already running waits for the agent to come back.
    let Some(stream) = open_step_stream(agent_addr, job_id, step_id, user, to_stderr, 0).await
    else {
        return false;
    };
    if drain_step_stream(stream, to_stderr, &mut printed).await {
        return true;
    }
    for _ in 0..STEP_TAIL_RECONNECT_ATTEMPTS {
        tokio::time::sleep(STEP_TAIL_RECONNECT_BACKOFF).await;
        let Some(stream) =
            open_step_stream(agent_addr, job_id, step_id, user, to_stderr, printed).await
        else {
            continue;
        };
        if drain_step_stream(stream, to_stderr, &mut printed).await {
            return true;
        }
    }
    false
}

/// Tail a step's stdout and stderr live from the agent on `node`, writing chunks
/// to this process's stdout/stderr as they arrive. Returns true only if both
/// streams reached a clean eof, so the caller can suppress the buffered
/// response; any failure returns false and the caller falls back to printing the
/// buffered output. Runs concurrently with the blocking RunStep and ends when
/// the step leaves the agent's active_steps.
async fn stream_step_output_live(
    controller: &mut SlurmControllerClient<spur_client::auth::AuthChannel>,
    node: &str,
    job_id: u32,
    step_id: u32,
    user: &str,
) -> bool {
    let Ok(node_info) = controller
        .get_node(GetNodeRequest {
            name: node.to_string(),
        })
        .await
    else {
        return false;
    };
    let agent_port = crate::interactive::agent_port_or_default(node_info.into_inner().agent_port);
    let agent_addr = format!("http://{node}:{agent_port}");
    let (out_ok, err_ok) = tokio::join!(
        tail_step_stream(&agent_addr, job_id, step_id, user, false),
        tail_step_stream(&agent_addr, job_id, step_id, user, true),
    );
    out_ok && err_ok
}

/// The single node a step will run on, or None when live streaming should be
/// skipped: a multi-node step (its output is aggregated in the response) or an
/// allocation whose nodelist cannot be read.
async fn single_step_node(
    controller: &mut SlurmControllerClient<spur_client::auth::AuthChannel>,
    job_id: u32,
) -> Option<String> {
    let job = controller
        .get_job(GetJobRequest { job_id })
        .await
        .ok()?
        .into_inner();
    match spur_core::hostlist::expand(&job.nodelist).ok()?.as_slice() {
        [only] => Some(only.clone()),
        _ => None,
    }
}

async fn poll_for_completion(
    client: &mut SlurmControllerClient<spur_client::auth::AuthChannel>,
    job_id: u32,
    work_dir: &str,
    stdout_path: &str,
    hooks: &HooksConfig,
    output_streamed: bool,
) {
    let mut poll_interval = tokio::time::interval(tokio::time::Duration::from_secs(1));
    let mut warned_unknown_state = false;
    loop {
        poll_interval.tick().await;
        match client.get_job(GetJobRequest { job_id }).await {
            Ok(resp) => {
                let job = resp.into_inner();
                match JobState::try_from(job.state) {
                    Ok(
                        state @ (JobState::JobCompleted
                        | JobState::JobFailed
                        | JobState::JobCancelled
                        | JobState::JobTimeout
                        | JobState::JobNodeFail
                        | JobState::JobDeadline),
                    ) => {
                        handle_terminal_state(
                            state,
                            job_id,
                            job.exit_code,
                            work_dir,
                            stdout_path,
                            hooks,
                            output_streamed,
                        )
                        .await;
                    }
                    Ok(_) => {}
                    Err(_) if !warned_unknown_state => {
                        warned_unknown_state = true;
                        eprintln!(
                            "srun: warning: job {} has unrecognized state {} \
                             (controller may be newer than client)",
                            job_id, job.state
                        );
                    }
                    Err(_) => {}
                }
            }
            Err(e) => {
                eprintln!("srun: warning: failed to get job status: {}", e.message());
            }
        }
    }
}

async fn run_srun_epilog(hooks: &HooksConfig, work_dir: &str) {
    let Some(ref srun_epilog) = hooks.srun_epilog else {
        return;
    };
    let ctx = srun_hook_context("epilog_srun", work_dir);
    if let Err(e) = spur_core::hooks::run_hook(srun_epilog, &ctx).await {
        eprintln!("srun: warning: SrunEpilog failed: {}", e);
    }
}

async fn handle_terminal_state(
    state: JobState,
    job_id: u32,
    exit_code: i32,
    work_dir: &str,
    stdout_path: &str,
    hooks: &HooksConfig,
    output_streamed: bool,
) -> ! {
    run_srun_epilog(hooks, work_dir).await;

    let should_print = !output_streamed && stdout_path.is_empty();

    match state {
        JobState::JobCompleted => {
            if should_print {
                print_job_output(work_dir, stdout_path, job_id).await;
            }
            std::process::exit(exit_code);
        }
        JobState::JobFailed => {
            if should_print {
                print_job_output(work_dir, stdout_path, job_id).await;
            }
            eprintln!("srun: job {} failed with exit code {}", job_id, exit_code);
            std::process::exit(exit_code.max(1));
        }
        JobState::JobCancelled => {
            eprintln!("srun: job {} cancelled", job_id);
            std::process::exit(1);
        }
        JobState::JobTimeout => {
            eprintln!("srun: job {} timed out", job_id);
            std::process::exit(1);
        }
        JobState::JobNodeFail => {
            eprintln!("srun: job {} failed (node failure)", job_id);
            std::process::exit(1);
        }
        JobState::JobDeadline => {
            eprintln!("srun: job {} hit its --deadline", job_id);
            std::process::exit(1);
        }
        _ => {
            eprintln!("srun: job {} ended with state {:?}", job_id, state);
            std::process::exit(1);
        }
    }
}

async fn print_job_output(work_dir: &str, stdout_path: &str, job_id: u32) {
    let path = resolve_output_path_client(stdout_path, job_id, work_dir);
    if let Ok(content) = tokio::fs::read_to_string(&path).await {
        print!("{content}");
    }
}

/// Write step output to a file, used by step dispatch for stdout and stderr.
async fn write_step_file(content: &str, pattern: &str, job_id: u32, work_dir: &str, append: bool) {
    let resolved = resolve_output_path_client(pattern, job_id, work_dir);
    if let Some(parent) = std::path::Path::new(&resolved).parent() {
        tokio::fs::create_dir_all(parent).await.ok();
    }
    let result = if append {
        use tokio::io::AsyncWriteExt;
        match tokio::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(&resolved)
            .await
        {
            Ok(mut f) => f.write_all(content.as_bytes()).await,
            Err(e) => Err(e),
        }
    } else {
        tokio::fs::write(&resolved, content).await
    };
    if let Err(e) = result {
        eprintln!("srun: warning: failed to write to {}: {}", resolved, e);
    }
}

fn warn_unsupported_cpu_bind(environment: &HashMap<String, String>) {
    if let Some(cpu_bind) = spur_core::task_launch::unsupported_cpu_bind(environment) {
        eprintln!(
            "srun: warning: --cpu-bind={cpu_bind} is not applied in step mode \
             (supported: rank, map_cpu, mask_cpu)"
        );
    }
}

/// A session that never ran still closes its step out, reporting 1 so the step
/// does not linger Running for the life of the allocation.
fn interactive_exit_code(outcome: &Result<i32>) -> i32 {
    outcome.as_ref().copied().unwrap_or(1)
}

/// Report a PTY step's exit code. `RunStep` records its own steps controller-side;
/// an interactive session streams client-to-agent, so nothing else closes this one.
async fn complete_interactive_step(
    ctrl: &mut SlurmControllerClient<spur_client::auth::AuthChannel>,
    job_id: u32,
    step_id: u32,
    exit_code: i32,
    user: &str,
) {
    // Bounded: this runs after the PTY has closed, so an unreachable leader would
    // otherwise hang the user's shell with nothing on screen.
    let report = ctrl.complete_job_step(CompleteJobStepRequest {
        job_id,
        step_id,
        exit_code,
        user: user.to_string(),
        uid: nix::unistd::geteuid().as_raw(),
        cancelled: false,
    });
    match tokio::time::timeout(std::time::Duration::from_secs(5), report).await {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => eprintln!("srun: warning: failed to record step {step_id} completion: {e}"),
        Err(_) => eprintln!("srun: warning: timed out recording step {step_id} completion"),
    }
}

/// Create an interactive PTY step on a running job and attach to it, reporting
/// the step's exit code on every exit path once the step exists.
// Wide enough to ride out a real agent restart (binary swap, not just a
// network blip), at 500ms between attempts.
const RECONNECT_ATTEMPTS: u32 = 20;
/// Bounds connecting and opening the session for one reconnect attempt. A
/// dead peer's socket isn't always torn down promptly, and neither of these
/// calls has its own timeout — without this, one bad attempt hangs forever
/// instead of being retried.
const RECONNECT_SETUP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

// Shrinks the timeout above for tests that need to actually hit it: real
// gRPC sockets defeat `start_paused`'s auto-advance, so the alternative is a
// real 20s sleep per test.
#[cfg(test)]
thread_local! {
    static TEST_RECONNECT_SETUP_TIMEOUT: std::cell::Cell<Option<std::time::Duration>> =
        const { std::cell::Cell::new(None) };
}

fn reconnect_setup_timeout() -> std::time::Duration {
    #[cfg(test)]
    {
        if let Some(d) = TEST_RECONNECT_SETUP_TIMEOUT.with(|cell| cell.get()) {
            return d;
        }
    }
    RECONNECT_SETUP_TIMEOUT
}

/// What a PTY session is to its job.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PtySession {
    /// A standalone `srun --pty`'s own shell: its exit ends the job.
    JobShell,
    /// An extra session in a job that runs on without it.
    Extra,
}

pub(crate) async fn run_interactive_pty(
    ctrl: &mut SlurmControllerClient<spur_client::auth::AuthChannel>,
    job_id: u32,
    command: Vec<String>,
    node: String,
    user: &str,
    container: Option<ContainerSpec>,
    session: PtySession,
) -> Result<i32> {
    let winsize = crate::interactive::get_terminal_size();

    let mut created_step: Option<u32> = None;
    let mut cached_step: Option<(u32, String, String)> = None;
    // The controller resolves the step's own container against the parent job's
    // (inheriting `salloc/sbatch --container-image`) and echoes the effective spec;
    // persisted across retries since a cached step skips the CreateJobStep call.
    let mut effective_container: Option<ContainerSpec> = None;

    let outcome: Result<i32> = 'session: {
        let mut last_err: Option<anyhow::Error> = None;
        let mut announced_busy_slot = false;

        for attempt in 0..RECONNECT_ATTEMPTS {
            if attempt > 0 {
                tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;
            }

            let (step_id, node_addr, step_cred) = if let Some(ref cached) = cached_step {
                cached.clone()
            } else {
                let step_resp = match ctrl
                    .create_job_step(CreateJobStepRequest {
                        job_id,
                        command: command.clone(),
                        num_tasks: 1,
                        cpus_per_task: 1,
                        // A PTY step always shares the allocation it runs in.
                        overlap: true,
                        pty: true,
                        winsize: Some(winsize),
                        node: node.clone(),
                        user: user.to_string(),
                        uid: nix::unistd::geteuid().as_raw(),
                        container: container.clone(),
                        num_nodes: 0,
                        nodelist: String::new(),
                        job_shell: session == PtySession::JobShell,
                    })
                    .await
                {
                    Ok(resp) => resp.into_inner(),
                    Err(status)
                        if is_retryable_status(&status) && attempt < RECONNECT_ATTEMPTS - 1 =>
                    {
                        last_err = Some(anyhow::anyhow!("CreateJobStep: {}", status.message()));
                        continue;
                    }
                    Err(status) => {
                        break 'session Err(anyhow::anyhow!(
                            "CreateJobStep failed: {}",
                            status.message()
                        ))
                    }
                };

                created_step = Some(step_resp.step_id);
                effective_container = step_resp.container.clone();
                if step_resp.node_addr.is_empty() {
                    break 'session Err(anyhow::anyhow!(
                        "controller did not return a node address for job {}",
                        job_id
                    ));
                }
                let pair = (
                    step_resp.step_id,
                    format!("http://{}", step_resp.node_addr),
                    step_resp.execution_credential,
                );
                cached_step = Some(pair.clone());
                pair
            };

            // The agent may still be mid-restart right after a dropped stream,
            // so a failed reconnect is worth another attempt, not a hard stop.
            // Bounded: a dead peer's socket isn't always torn down promptly.
            let mut agent = match tokio::time::timeout(
                reconnect_setup_timeout(),
                crate::interactive::connect_agent(&node_addr),
            )
            .await
            {
                Ok(Ok(agent)) => agent,
                Ok(Err(e)) if attempt < RECONNECT_ATTEMPTS - 1 => {
                    last_err = Some(e);
                    continue;
                }
                Ok(Err(e)) => break 'session Err(e),
                Err(_) if attempt < RECONNECT_ATTEMPTS - 1 => {
                    last_err = Some(anyhow::anyhow!("connecting to the agent timed out"));
                    continue;
                }
                Err(_) => break 'session Err(anyhow::anyhow!("connecting to the agent timed out")),
            };

            let open_result = tokio::time::timeout(
                reconnect_setup_timeout(),
                crate::interactive::open_interactive_session(
                    &mut agent,
                    job_id,
                    step_id,
                    command.clone(),
                    winsize,
                    true,
                    user,
                    effective_container.clone(),
                    step_cred,
                ),
            )
            .await;

            match open_result {
                Ok(Ok(handle)) => {
                    match crate::interactive::drive_interactive_session(handle).await {
                        Ok(code) => break 'session Ok(code),
                        // The step's supervisor outlives an agent restart, so a
                        // dropped stream is worth reattaching to, not failing on.
                        Err(err) if attempt < RECONNECT_ATTEMPTS - 1 => {
                            eprintln!(
                                "srun: warning: session disconnected ({err}); reconnecting..."
                            );
                            last_err = Some(err);
                            continue;
                        }
                        Err(err) => break 'session Err(err),
                    }
                }
                Ok(Err(status))
                    if is_retryable_status(&status) && attempt < RECONNECT_ATTEMPTS - 1 =>
                {
                    // A stale session clears within a few retries but a live one
                    // never does, so the user is told why nothing is happening yet.
                    if status.code() == tonic::Code::AlreadyExists && !announced_busy_slot {
                        eprintln!("srun: warning: {}; retrying...", status.message());
                        announced_busy_slot = true;
                    }
                    last_err = Some(anyhow::anyhow!("InteractiveSession: {}", status.message()));
                    continue;
                }
                Ok(Err(status)) => {
                    break 'session Err(anyhow::anyhow!(
                        "InteractiveSession RPC failed: {}",
                        status.message()
                    ))
                }
                Err(_) if attempt < RECONNECT_ATTEMPTS - 1 => {
                    eprintln!("srun: warning: reconnect attempt timed out; retrying...");
                    last_err = Some(anyhow::anyhow!("InteractiveSession RPC timed out"));
                    continue;
                }
                Err(_) => break 'session Err(anyhow::anyhow!("InteractiveSession RPC timed out")),
            }
        }

        Err(last_err.unwrap_or_else(|| anyhow::anyhow!("interactive session failed after retries")))
    };

    if let Some(step_id) = created_step {
        let exit_code = interactive_exit_code(&outcome);
        complete_interactive_step(ctrl, job_id, step_id, exit_code, user).await;
    }

    outcome
}

fn is_retryable_status(status: &tonic::Status) -> bool {
    matches!(
        status.code(),
        tonic::Code::NotFound
            | tonic::Code::FailedPrecondition
            | tonic::Code::Unavailable
            // The agent reports this when its own bridge hasn't yet noticed a
            // prior attempt's connection died; retrying lets that unwind.
            | tonic::Code::AlreadyExists
    )
}

/// Flags accepted on the command line that no job step can honor.
fn step_unsupported_warnings(args: &SrunArgs) -> Vec<String> {
    let mut warnings = Vec::new();
    if args.input.is_some() {
        warnings.push("srun: warning: --input is not supported for a job step, ignoring".into());
    }
    warnings
}

/// Flags a `--pty` step drops. Sizing reads `matches`, not `args`: salloc exports
/// SPUR_NTASKS into every step, so `args` would warn about flags nobody typed.
fn pty_step_unsupported_warnings(args: &SrunArgs, matches: &ArgMatches) -> Vec<String> {
    let mut warnings = Vec::new();
    if args.output.is_some() || args.error.is_some() {
        warnings.push(
            "srun: warning: --output/--error are not applied to a --pty step; \
             output streams to the terminal"
                .to_string(),
        );
    }

    let sized = ["ntasks", "ntasks_per_node", "nodes"]
        .iter()
        .any(|id| crate::env_defaults::was_cli_set(matches, id));
    if sized {
        warnings.push(
            "srun: warning: --pty runs a single task on one node; \
             --ntasks/--ntasks-per-node/--nodes are ignored"
                .into(),
        );
    }

    let own_resources = [
        "cpus_per_task",
        "cpus_per_gpu",
        "mem",
        "mem_per_cpu",
        "mem_per_gpu",
        "gres",
        "gpus",
        "gpus_per_node",
        "gpus_per_task",
    ]
    .iter()
    .any(|id| crate::env_defaults::was_cli_set(matches, id));
    if own_resources {
        warnings.push(
            "srun: warning: a --pty step runs with its job's CPUs, memory and devices; \
             -c/--mem*/--cpus-per-gpu/--gres/--gpus* are ignored"
                .into(),
        );
    }

    let nodelist = args.nodelist.as_deref().unwrap_or_default().trim();
    if nodelist.contains(',') {
        warnings.push(
            "srun: warning: --pty runs on one node; using the first entry of --nodelist".into(),
        );
    }
    if args.chdir.is_some() {
        warnings.push(
            "srun: warning: --chdir does not move a --pty step; it starts in the job's \
             working directory"
                .into(),
        );
    }

    // The agent spawns the PTY from the job's own environment and work dir, so
    // everything srun would otherwise pass through SPUR_* env is dropped.
    let env_scoped = args.cpu_bind.is_some()
        || args.gpu_bind.is_some()
        || args.label
        || crate::env_defaults::was_cli_set(matches, "mpi")
        || crate::env_defaults::was_cli_set(matches, "export");
    if env_scoped {
        warnings.push(
            "srun: warning: a --pty step runs in the job's environment; \
             --cpu-bind/--gpu-bind/--label/--mpi/--export are ignored"
                .into(),
        );
    }
    warnings
}

/// How a step inside an allocation is dispatched. Split out from `run_as_step`
/// so the routing decision is testable without a controller.
#[derive(Debug, PartialEq, Eq)]
enum StepDispatchKind {
    Interactive { node: String },
    Buffered,
}

fn step_dispatch_kind(args: &SrunArgs) -> StepDispatchKind {
    if args.pty {
        return StepDispatchKind::Interactive {
            node: first_node(args.nodelist.as_deref().unwrap_or_default()),
        };
    }
    StepDispatchKind::Buffered
}

/// Warn on unsupported `--cpu-bind` modes and reject a spec that cannot cover
/// `ntasks`. Buffered steps only — a `--pty` step forwards no env, so it warns.
fn validate_step_cpu_bind(environment: &HashMap<String, String>, ntasks: u32) -> Result<()> {
    warn_unsupported_cpu_bind(environment);
    if let Some(err) = spur_core::task_launch::map_cpu_bind_error(environment, ntasks)
        .or_else(|| spur_core::task_launch::mask_cpu_bind_error(environment, ntasks))
    {
        anyhow::bail!("{err}");
    }
    Ok(())
}

async fn run_as_step(
    args: &SrunArgs,
    matches: &ArgMatches,
    job_id: u32,
    hooks: &HooksConfig,
    work_dir: &str,
    step_mpi: &str,
) -> Result<()> {
    // dispatch_step warns for the buffered path; the interactive path returns
    // before it, so warn here — and before the controller round-trip.
    let dispatch_kind = step_dispatch_kind(args);
    let warnings = match dispatch_kind {
        StepDispatchKind::Buffered => Vec::new(),
        StepDispatchKind::Interactive { .. } => step_unsupported_warnings(args)
            .into_iter()
            .chain(pty_step_unsupported_warnings(args, matches))
            .collect(),
    };
    for warning in warnings {
        eprintln!("{warning}");
    }

    let channel = spur_client::auth::connect(&args.controller)
        .await
        .context("failed to connect to spurctld")?;
    let mut client = spur_proto::controller_client(channel);

    let io = resolve_io_paths(args);
    let user = crate::interactive::job_caller_user(&mut client, job_id, None).await?;

    // An interactive step drives a PTY over InteractiveSession rather than the
    // buffered RunStep path, so it runs its own step and owns the exit code.
    if let StepDispatchKind::Interactive { node } = dispatch_kind {
        let result = run_interactive_pty(
            &mut client,
            job_id,
            args.command.clone(),
            node,
            &user,
            container_spec_from_srun_args(args),
            PtySession::Extra,
        )
        .await;
        // Runs before `?` so a failed session still pairs the prolog. Not
        // handle_terminal_state: only the step exited, so "job N failed" is wrong.
        run_srun_epilog(hooks, work_dir).await;
        std::process::exit(result?);
    }

    let resources = step_resources_from_cli(args, matches)?;
    if let Some(r) = &resources {
        let known_step_nodes = was_cli_set(matches, "nodes")
            .then_some(args.nodes)
            .or_else(|| {
                args.nodelist
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .and_then(|pattern| spur_core::hostlist::expand(pattern).ok())
                    .map(|hosts| hosts.len() as u32)
            });
        spur_core::step_shape::check(r, known_step_nodes)
            .map_err(|e| anyhow::anyhow!("srun: error: {e}"))?;
        require_step_resources_capability(&mut client, r).await?;
    }
    let step_params = StepDispatchParams {
        args,
        explicit_num_nodes: was_cli_set(matches, "nodes").then_some(args.nodes),
        requested_nodelist: args.nodelist.as_deref(),
        work_dir,
        io: &io,
        mpi: step_mpi,
        user: &user,
        resources,
        waiting_step: AtomicU64::new(NO_WAITING_STEP),
    };
    let dispatch_result =
        dispatch_step_cancellable(&mut client, job_id, &step_params, false).await?;

    let state = if dispatch_result.exit_code == 0 {
        JobState::JobCompleted
    } else {
        JobState::JobFailed
    };
    handle_terminal_state(
        state,
        job_id,
        dispatch_result.exit_code,
        work_dir,
        &io.stdout,
        hooks,
        true,
    )
    .await;
}

fn load_hooks_config() -> HooksConfig {
    spur_client::spur_config::load_spur_config().hooks
}

fn load_mpi_config() -> spur_core::config::MpiConfig {
    spur_client::spur_config::load_spur_config().mpi
}

fn srun_hook_context(script_context: &str, work_dir: &str) -> spur_core::hooks::HookContext {
    spur_core::hooks::HookContext {
        job_id: std::env::var("SPUR_JOB_ID")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(0),
        work_dir: work_dir.to_string(),
        uid: nix::unistd::getuid().as_raw(),
        gid: nix::unistd::getgid().as_raw(),
        partition: String::new(),
        nodelist: String::new(),
        script_context: script_context.into(),
        gpu_devices: Vec::new(),
        cpus: 1,
        memory_mb: 0,
        device_env: Default::default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::FromArgMatches;

    /// Step id 0 is the controller's first user step id (`allocate_step_id`
    /// starts at 0), so a step 0 left waiting must still be abandoned.
    #[test]
    fn step_to_abandon_treats_step_zero_as_waiting() {
        assert_eq!(step_to_abandon(0), Some(0));
    }

    #[test]
    fn step_to_abandon_reports_none_when_nothing_is_waiting() {
        assert_eq!(step_to_abandon(NO_WAITING_STEP), None);
    }

    /// A --pty step now runs inside the requested container, so it no longer
    /// warns that container options are dropped.
    #[test]
    fn pty_step_does_not_warn_on_container_image() {
        let (args, matches) =
            parse_srun(&["srun", "--pty", "--container-image", "img.sqsh", "bash"]);
        assert!(pty_step_unsupported_warnings(&args, &matches).is_empty());
        assert!(step_unsupported_warnings(&args).is_empty());
    }

    #[test]
    fn pty_step_does_not_warn_on_container_flags() {
        // Container modifiers ride the interactive path too, so they no longer warn.
        let (args, matches) = parse_srun(&["srun", "--pty", "--container-mounts", "/a:/b", "bash"]);
        assert!(pty_step_unsupported_warnings(&args, &matches).is_empty());
    }

    #[test]
    fn a_comma_mount_list_stays_one_value() {
        let (args, _) = parse_srun(&["srun", "--container-mounts=/a:/a,/b:/b", "true"]);
        assert_eq!(args.container_mounts, vec!["/a:/a,/b:/b"]);
    }

    #[test]
    fn step_warns_on_input() {
        let args =
            SrunArgs::try_parse_from(["srun", "--input", "in.txt", "hostname"]).expect("parse");
        let warnings = step_unsupported_warnings(&args);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("--input"));
    }

    #[test]
    fn step_silent_without_unsupported_flags() {
        let args = SrunArgs::try_parse_from(["srun", "hostname"]).expect("parse failed");
        assert!(step_unsupported_warnings(&args).is_empty());
    }

    #[test]
    fn same_fabric_constraints_are_allocation_only() {
        for name in ["vpod_id", "fabric_domain_id"] {
            let constraint = format!("same(gpu.{name})");
            assert!(validate_step_constraints(Some(&constraint), false).is_ok());
            assert!(validate_step_constraints(Some(&constraint), true).is_err());
        }
        assert!(validate_step_constraints(None, true).is_ok());
    }

    /// Parse the way `main_with_args` does, so tests see the same `ArgMatches`
    /// the warning helpers consult for "did the user actually type this?".
    fn parse_srun(argv: &[&str]) -> (SrunArgs, ArgMatches) {
        let matches = SrunArgs::command()
            .try_get_matches_from(argv)
            .expect("parse failed");
        let args = SrunArgs::from_arg_matches(&matches).expect("from_arg_matches failed");
        (args, matches)
    }

    #[test]
    fn pty_step_warns_on_output_redirect() {
        let (args, matches) = parse_srun(&["srun", "--pty", "-o", "out.txt", "bash"]);
        let warnings = pty_step_unsupported_warnings(&args, &matches);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("--output/--error"));
    }

    #[test]
    fn pty_step_warns_when_sizing_flags_are_typed() {
        for argv in [
            &["srun", "--pty", "-n", "4", "bash"][..],
            &["srun", "--pty", "-N", "2", "bash"][..],
            &["srun", "--pty", "--ntasks-per-node", "2", "bash"][..],
        ] {
            let (args, matches) = parse_srun(argv);
            let warnings = pty_step_unsupported_warnings(&args, &matches);
            assert_eq!(warnings.len(), 1, "{argv:?}");
            assert!(warnings[0].contains("single task on one node"), "{argv:?}");
        }
    }

    /// salloc/sbatch export SPUR_NTASKS into every step, so warning off the
    /// resolved value would fire on a bare `srun --pty` the user did type.
    #[test]
    #[serial(env_injection)]
    fn pty_step_silent_when_sizing_came_from_the_allocation_env() {
        let _env = EnvGuard::new();
        std::env::set_var("SPUR_NTASKS", "4");
        std::env::set_var("SPUR_CPUS_PER_TASK", "8");

        let matches = SrunArgs::command()
            .try_get_matches_from(["srun", "--pty", "bash"])
            .expect("parse failed");
        let mut args = SrunArgs::from_arg_matches(&matches).expect("from_arg_matches failed");
        resolve_srun_env(&matches, &mut args).expect("env resolution failed");

        assert_eq!(args.ntasks, Some(4), "env must reach args");
        assert!(pty_step_unsupported_warnings(&args, &matches).is_empty());
    }

    #[test]
    fn a_step_with_no_resource_flags_shares_its_job() {
        let (args, matches) = parse_srun(&["srun", "--container-image", "img.sqsh", "true"]);
        assert_eq!(step_resources_from_cli(&args, &matches).unwrap(), None);
    }

    #[test]
    fn typed_resource_flags_become_the_steps_own_share() {
        let (args, matches) = parse_srun(&[
            "srun",
            "-n",
            "2",
            "-c",
            "4",
            "--mem",
            "8G",
            "--gpus-per-node",
            "1",
            "true",
        ]);
        let resources = step_resources_from_cli(&args, &matches).unwrap().unwrap();
        assert_eq!(resources.cpus_per_task, Some(4));
        assert_eq!(resources.memory_mb, Some(8192));
        assert_eq!(resources.gpus_per_node, Some(1));
        assert_eq!(resources.gpus, None);
        assert_eq!(resources.gpus_per_task, None);
    }

    #[test]
    fn a_gpu_gres_is_a_per_node_count_and_zero_gpus_is_a_request() {
        let (args, matches) = parse_srun(&["srun", "--gres", "gpu:2", "true"]);
        let resources = step_resources_from_cli(&args, &matches).unwrap().unwrap();
        assert_eq!(resources.gpus_per_node, Some(2));

        let (args, matches) = parse_srun(&["srun", "--gpus", "0", "true"]);
        let resources = step_resources_from_cli(&args, &matches).unwrap().unwrap();
        assert_eq!(resources.gpus, Some(0), "zero means no GPU, not no request");
    }

    #[test]
    fn nic_gres_entries_become_step_nic_requests() {
        let (args, matches) =
            parse_srun(&["srun", "--gres=gpu:2,nic:pollara400:2,vnic,fpga:1", "true"]);
        let resources = step_resources_from_cli(&args, &matches).unwrap().unwrap();
        assert_eq!(resources.gpus_per_node, Some(2));
        assert_eq!(
            resources.gres,
            vec![
                StepGres {
                    name: "nic".into(),
                    device_type: "pollara400".into(),
                    count: 2,
                },
                StepGres {
                    name: "vnic".into(),
                    device_type: String::new(),
                    count: 1,
                },
            ],
            "a kind not carved per step (fpga) stays shared"
        );
    }

    #[test]
    fn an_unparseable_nic_entry_is_refused_not_dropped() {
        for argv in [
            &["srun", "--gres=nic:pollara400:x", "true"][..],
            &["srun", "--gpus=2", "--gres=vnic:a:b:c", "true"],
        ] {
            let (args, matches) = parse_srun(argv);
            let err = step_resources_from_cli(&args, &matches).unwrap_err();
            assert!(err.to_string().contains("NIC request"), "{argv:?}: {err}");
        }
    }

    #[test]
    fn a_nic_only_step_and_a_zero_nic_count_are_requests() {
        let (args, matches) = parse_srun(&["srun", "--gres", "vnic:0", "true"]);
        let resources = step_resources_from_cli(&args, &matches).unwrap().unwrap();
        assert_eq!(resources.gres.len(), 1);
        assert_eq!(resources.gres[0].count, 0);
        assert!(spur_core::step_shape::names_nics(&resources));
    }

    #[test]
    #[serial(env_injection)]
    fn gres_inherited_from_the_allocation_env_is_not_a_nic_request() {
        let env = EnvGuard::new();
        env.set("SLURM_GRES", "nic:2");
        let matches = SrunArgs::command()
            .try_get_matches_from(["srun", "true"])
            .expect("parse failed");
        let mut args = SrunArgs::from_arg_matches(&matches).expect("from_arg_matches failed");
        resolve_srun_env(&matches, &mut args).expect("env resolution failed");
        assert_eq!(args.gres, vec!["nic:2"], "env must reach args");
        assert_eq!(step_resources_from_cli(&args, &matches).unwrap(), None);
    }

    #[test]
    fn a_step_can_pick_a_gpu_type_but_not_two_request_forms() {
        let (args, matches) = parse_srun(&["srun", "--gpus", "mi300x:1", "true"]);
        let resources = step_resources_from_cli(&args, &matches).unwrap().unwrap();
        assert_eq!(resources.gpu_type, "mi300x");
        assert_eq!(resources.gpus, Some(1));

        let (args, matches) = parse_srun(&["srun", "--gres", "gpu:mi300x:2", "true"]);
        let resources = step_resources_from_cli(&args, &matches).unwrap().unwrap();
        assert_eq!(resources.gpu_type, "mi300x");
        assert_eq!(resources.gpus_per_node, Some(2));

        for argv in [
            &["srun", "--gpus", "1", "--gpus-per-node", "1", "true"][..],
            &["srun", "--gres", "gpu:1", "--gpus-per-task", "1", "true"],
        ] {
            let (args, matches) = parse_srun(argv);
            assert!(
                step_resources_from_cli(&args, &matches).is_err(),
                "{argv:?}"
            );
        }
    }

    #[test]
    fn typed_cpus_and_mem_per_gpu_flags_are_filled() {
        let (args, matches) = parse_srun(&["srun", "--cpus-per-gpu", "4", "--gpus", "1", "true"]);
        let resources = step_resources_from_cli(&args, &matches).unwrap().unwrap();
        assert_eq!(resources.cpus_per_gpu, Some(4));
        assert_eq!(resources.gpus, Some(1));
    }

    /// A typed step with no CPU flag of its own takes the job's exported
    /// `-c`, which also sizes `--mem-per-cpu`.
    #[test]
    #[serial(env_injection)]
    fn a_typed_step_inherits_the_jobs_cpus_per_task() {
        let _env = EnvGuard::new();
        std::env::set_var("SPUR_CPUS_PER_TASK", "4");
        let matches = SrunArgs::command()
            .try_get_matches_from(["srun", "--mem-per-cpu", "1G", "true"])
            .expect("parse failed");
        let mut args = SrunArgs::from_arg_matches(&matches).expect("from_arg_matches failed");
        resolve_srun_env(&matches, &mut args).expect("env resolution failed");

        let resources = step_resources_from_cli(&args, &matches).unwrap().unwrap();
        assert_eq!(resources.cpus_per_task, Some(4));
        assert_eq!(resources.memory_per_cpu_mb, Some(1024));
    }

    #[test]
    #[serial(env_injection)]
    fn a_typed_gpu_step_inherits_the_jobs_cpus_per_gpu() {
        let _env = EnvGuard::new();
        std::env::set_var("SPUR_CPUS_PER_GPU", "8");
        let matches = SrunArgs::command()
            .try_get_matches_from(["srun", "--gpus", "1", "true"])
            .expect("parse failed");
        let mut args = SrunArgs::from_arg_matches(&matches).expect("from_arg_matches failed");
        resolve_srun_env(&matches, &mut args).expect("env resolution failed");

        let resources = step_resources_from_cli(&args, &matches).unwrap().unwrap();
        assert_eq!(resources.cpus_per_gpu, Some(8));
        assert_eq!(resources.cpus_per_task, None);
    }

    #[test]
    fn container_auth_socket_reaches_the_standalone_job_spec() {
        let io = ResolvedIoPaths {
            stdout: String::new(),
            stderr: String::new(),
            stdin: String::new(),
        };
        let (args, _) = parse_srun(&[
            "srun",
            "--container-image",
            "img.sqsh",
            "--container-auth-socket",
            "true",
        ]);
        let spec = build_srun_job_spec(&args, "/tmp/work", &io, "none", "srun --test").unwrap();
        assert!(spec.container_auth_socket);

        let (args, _) = parse_srun(&["srun", "--container-image", "img.sqsh", "true"]);
        let spec = build_srun_job_spec(&args, "/tmp/work", &io, "none", "srun --test").unwrap();
        assert!(!spec.container_auth_socket);
    }

    #[test]
    fn container_auth_socket_reaches_the_step_container_spec() {
        let (args, _) = parse_srun(&[
            "srun",
            "--container-image",
            "img.sqsh",
            "--container-auth-socket",
            "true",
        ]);
        let spec = container_spec_from_srun_args(&args).expect("an image was given");
        assert!(spec.auth_socket);

        let (args, _) = parse_srun(&["srun", "--container-image", "img.sqsh", "true"]);
        assert!(!container_spec_from_srun_args(&args).unwrap().auth_socket);
    }

    /// A step asking for zero GPUs is not a GPU step, so it must not pick up
    /// the job's `--cpus-per-gpu` sizing.
    #[test]
    #[serial(env_injection)]
    fn gpus_zero_does_not_inherit_cpus_per_gpu() {
        let _env = EnvGuard::new();
        std::env::set_var("SPUR_CPUS_PER_TASK", "1");
        std::env::set_var("SPUR_CPUS_PER_GPU", "8");
        for argv in [
            &["srun", "--gpus", "0", "true"][..],
            &["srun", "--gres", "gpu:0", "true"],
        ] {
            let matches = SrunArgs::command()
                .try_get_matches_from(argv)
                .expect("parse failed");
            let mut args = SrunArgs::from_arg_matches(&matches).expect("from_arg_matches failed");
            resolve_srun_env(&matches, &mut args).expect("env resolution failed");

            let resources = step_resources_from_cli(&args, &matches)
                .expect("step resources resolution failed")
                .expect("gpus=0 is still a typed step");
            assert_eq!(resources.cpus_per_gpu, None, "{argv:?}");
            assert!(
                spur_core::step_shape::check(&resources, None).is_ok(),
                "{argv:?}"
            );
        }
    }

    #[test]
    #[serial(env_injection)]
    fn an_untyped_step_inherits_nothing() {
        let _env = EnvGuard::new();
        std::env::set_var("SPUR_CPUS_PER_TASK", "4");
        let matches = SrunArgs::command()
            .try_get_matches_from(["srun", "true"])
            .expect("parse failed");
        let mut args = SrunArgs::from_arg_matches(&matches).expect("from_arg_matches failed");
        resolve_srun_env(&matches, &mut args).expect("env resolution failed");

        assert_eq!(step_resources_from_cli(&args, &matches).unwrap(), None);
    }

    #[test]
    #[serial(env_injection)]
    fn a_typed_cpu_form_beats_inheritance() {
        let _env = EnvGuard::new();
        std::env::set_var("SPUR_CPUS_PER_TASK", "4");
        let matches = SrunArgs::command()
            .try_get_matches_from(["srun", "-c", "2", "true"])
            .expect("parse failed");
        let mut args = SrunArgs::from_arg_matches(&matches).expect("from_arg_matches failed");
        resolve_srun_env(&matches, &mut args).expect("env resolution failed");

        let resources = step_resources_from_cli(&args, &matches).unwrap().unwrap();
        assert_eq!(
            resources.cpus_per_task,
            Some(2),
            "the step's own -c must win over inheritance"
        );
    }

    #[test]
    fn typed_mem_per_cpu_and_mem_per_gpu_are_parsed_to_mb() {
        let (args, matches) = parse_srun(&["srun", "--mem-per-cpu", "1G", "true"]);
        let resources = step_resources_from_cli(&args, &matches).unwrap().unwrap();
        assert_eq!(resources.memory_per_cpu_mb, Some(1024));

        let (args, matches) = parse_srun(&["srun", "--mem-per-gpu", "2G", "--gpus", "1", "true"]);
        let resources = step_resources_from_cli(&args, &matches).unwrap().unwrap();
        assert_eq!(resources.memory_per_gpu_mb, Some(2048));
    }

    #[test]
    fn explicit_c_zero_is_rejected_by_clap() {
        let err = SrunArgs::command().try_get_matches_from(["srun", "-c", "0", "true"]);
        assert!(err.is_err(), "-c 0 must be a clap parse error");
    }

    #[test]
    fn step_cpu_conflict_is_refused() {
        let (args, matches) = parse_srun(&[
            "srun",
            "-c",
            "2",
            "--cpus-per-gpu",
            "4",
            "--gpus",
            "1",
            "true",
        ]);
        assert_eq!(
            step_resources_from_cli(&args, &matches)
                .unwrap_err()
                .to_string(),
            CPU_CONFLICT
        );
    }

    #[test]
    fn step_mem_conflict_is_refused() {
        let (args, matches) = parse_srun(&["srun", "--mem", "1G", "--mem-per-cpu", "1G", "true"]);
        assert_eq!(
            step_resources_from_cli(&args, &matches)
                .unwrap_err()
                .to_string(),
            MEM_CONFLICT
        );
    }

    /// An allocation exports per-GPU/memory sizing into every step's
    /// environment too; a step must only ever act on what this command line
    /// itself typed.
    #[test]
    #[serial(env_injection)]
    fn env_only_typed_flags_never_produce_a_step_request() {
        let _env = EnvGuard::new();
        std::env::set_var("SLURM_CPUS_PER_GPU", "4");
        std::env::set_var("SLURM_MEM_PER_GPU", "1024");
        std::env::set_var("SLURM_CPUS_PER_TASK", "8");

        let matches = SrunArgs::command()
            .try_get_matches_from(["srun", "true"])
            .expect("parse failed");
        let mut args = SrunArgs::from_arg_matches(&matches).expect("from_arg_matches failed");
        resolve_srun_env(&matches, &mut args).expect("env resolution failed");

        assert_eq!(args.cpus_per_gpu, Some(4), "env must reach args");
        assert_eq!(args.mem_per_gpu.as_deref(), Some("1024"));
        assert_eq!(args.cpus_per_task, Some(8));
        assert_eq!(step_resources_from_cli(&args, &matches).unwrap(), None);
    }

    /// A `--pty` step inside an allocation shares the job's resources: typed
    /// flags warn, not bail.
    #[test]
    fn typed_step_flags_warn_instead_of_refusing_with_pty() {
        for argv in [
            &["srun", "--pty", "-c", "4", "bash"][..],
            &["srun", "--pty", "--mem", "1G", "bash"],
            &["srun", "--pty", "--gpus", "1", "bash"],
            &["srun", "--pty", "--gres", "gpu:1", "bash"],
            &[
                "srun",
                "--pty",
                "--cpus-per-gpu",
                "4",
                "--gpus",
                "1",
                "bash",
            ],
        ] {
            let (args, matches) = parse_srun(argv);
            let warnings = pty_step_unsupported_warnings(&args, &matches);
            assert!(
                warnings.iter().any(|w| w.contains(
                    "a --pty step runs with its job's CPUs, memory and devices; \
                     -c/--mem*/--cpus-per-gpu/--gres/--gpus* are ignored"
                )),
                "{argv:?}: {warnings:?}"
            );
            assert!(
                step_resources_from_cli(&args, &matches).unwrap().is_some(),
                "{argv:?}"
            );
        }
    }

    #[test]
    fn typed_step_flags_are_refused_on_jobid_attach() {
        let (args, matches) = parse_srun(&["srun", "--jobid", "1", "-c", "4", "bash"]);
        assert_eq!(
            refuse_typed_jobid_attach(&args, &matches)
                .unwrap_err()
                .to_string(),
            "srun --jobid attach shares the job's resources; drop -c/--mem*/--cpus-per-gpu/--gpus*/--gres",
        );
    }

    #[test]
    fn refuse_typed_jobid_attach_is_silent_without_typed_resources() {
        let (args, matches) = parse_srun(&["srun", "--jobid", "1", "--overlap", "bash"]);
        assert!(refuse_typed_jobid_attach(&args, &matches).is_ok());
    }

    /// The typed-resource refusal on `--jobid --overlap` must run before
    /// `SrunProlog`: point the prolog at a script that cannot exist, so if the
    /// refusal ran after it, the error would be the prolog's, not this one's.
    #[tokio::test]
    #[serial(env_injection)]
    async fn jobid_attach_refusal_runs_before_the_prolog() {
        let _env = EnvGuard::new();
        std::env::set_var("SPUR_PROLOG", "/nonexistent/srun-prolog-must-not-run.sh");

        let err = main_with_args(vec![
            "srun".into(),
            "--jobid".into(),
            "1".into(),
            "--overlap".into(),
            "--gpus".into(),
            "1".into(),
            "hostname".into(),
        ])
        .await
        .expect_err("typed resources on a jobid attach must be refused");

        assert_eq!(
            err.to_string(),
            "srun --jobid attach shares the job's resources; drop -c/--mem*/--cpus-per-gpu/--gpus*/--gres",
            "the refusal must fire before SrunProlog ever runs"
        );
    }

    /// A `--pty` step's own request never carries its typed flags: the agent
    /// sees a fixed `cpus_per_task: 1` regardless of `-c`, and there is no
    /// resources field at all in `CreateJobStepRequest` for mem/GPU to ride on.
    #[tokio::test]
    #[serial(env_injection)]
    async fn pty_step_with_typed_resources_dispatches_sharing_the_job() {
        let _env = EnvGuard::new();
        let (addr, capture) = crate::mock_controller::spawn().await;
        capture.set_get_job_user("tester");

        let matches = SrunArgs::command()
            .try_get_matches_from(["srun", "--pty", "-c", "4", "--gres", "gpu:1", "bash"])
            .expect("parse failed");
        let mut args = SrunArgs::from_arg_matches(&matches).expect("from_arg_matches failed");
        resolve_srun_env(&matches, &mut args).expect("env resolution failed");
        args.controller = format!("http://{addr}");

        let err = run_as_step(
            &args,
            &matches,
            1,
            &HooksConfig::default(),
            "/tmp",
            spur_core::mpi::MPI_NONE,
        )
        .await
        .expect_err("mock returns no node address, so the session cannot open");

        assert!(
            err.to_string().contains("node address"),
            "expected no refusal, only the mock's missing node address: {err}"
        );
        assert_eq!(
            capture.create_step_calls(),
            1,
            "no refusal: CreateJobStep must be reached"
        );
        assert_eq!(
            capture.create_step_cpus_per_task(),
            1,
            "the step's own -c must never reach the request; it shares the job's"
        );
    }

    #[tokio::test]
    async fn capability_check_requires_the_step_resources_capability() {
        let (addr, capture) = crate::mock_controller::spawn().await;
        let mut client = crate::mock_controller::client(addr).await;

        let cpus = StepResources {
            cpus_per_task: Some(1),
            ..Default::default()
        };
        let err = require_step_resources_capability(&mut client, &cpus)
            .await
            .expect_err("an old controller without the capability must be refused");
        assert!(err.to_string().contains("does not support step resources"));

        capture.set_ping_capabilities(vec![spur_core::node::CAP_STEP_RESOURCES.to_string()]);
        require_step_resources_capability(&mut client, &cpus)
            .await
            .expect("a controller advertising the capability is accepted");
    }

    #[tokio::test]
    async fn a_nic_step_also_requires_the_step_nics_capability() {
        let (addr, capture) = crate::mock_controller::spawn().await;
        let mut client = crate::mock_controller::client(addr).await;
        let nics = StepResources {
            gres: vec![StepGres {
                name: "nic".into(),
                count: 1,
                ..Default::default()
            }],
            ..Default::default()
        };
        capture.set_ping_capabilities(vec![spur_core::node::CAP_STEP_RESOURCES.to_string()]);
        let err = require_step_resources_capability(&mut client, &nics)
            .await
            .expect_err("a controller that would drop StepResources.gres must be refused");
        assert!(err.to_string().contains("NICs for a step"), "{err}");

        capture.set_ping_capabilities(vec![
            spur_core::node::CAP_STEP_RESOURCES.to_string(),
            spur_core::node::CAP_STEP_NICS.to_string(),
        ]);
        require_step_resources_capability(&mut client, &nics)
            .await
            .expect("a controller advertising both is accepted");
    }

    /// An allocation exports its own sizing into every step's environment; taking
    /// it as the step's request would hand each step the whole job's share.
    #[test]
    #[serial(env_injection)]
    fn sizing_inherited_from_the_allocation_env_is_not_a_step_request() {
        let _env = EnvGuard::new();
        std::env::set_var("SPUR_CPUS_PER_TASK", "8");
        std::env::set_var("SPUR_MEM_PER_NODE", "16G");
        std::env::set_var("SPUR_GPUS_PER_NODE", "8");

        let matches = SrunArgs::command()
            .try_get_matches_from(["srun", "true"])
            .expect("parse failed");
        let mut args = SrunArgs::from_arg_matches(&matches).expect("from_arg_matches failed");
        resolve_srun_env(&matches, &mut args).expect("env resolution failed");

        assert_eq!(args.cpus_per_task, Some(8), "env must reach args");
        assert_eq!(step_resources_from_cli(&args, &matches).unwrap(), None);
    }

    /// A step inherits both halves of an allocation's CPU sizing at once
    /// (`SLURM_CPUS_PER_TASK` and `SLURM_CPUS_PER_GPU`), which would be a
    /// `CPU_CONFLICT` on the standalone path. Step mode never runs that check,
    /// so this combination must not error.
    #[test]
    #[serial(env_injection)]
    fn step_mode_is_unaffected_by_the_standalone_cpu_conflict_rule() {
        let _env = EnvGuard::new();
        std::env::set_var("SLURM_CPUS_PER_TASK", "2");
        std::env::set_var("SLURM_CPUS_PER_GPU", "4");

        let matches = SrunArgs::command()
            .try_get_matches_from(["srun", "true"])
            .expect("parse failed");
        let mut args = SrunArgs::from_arg_matches(&matches).expect("from_arg_matches failed");
        resolve_srun_env(&matches, &mut args).expect("env resolution failed");

        assert_eq!(args.cpus_per_task, Some(2));
        assert_eq!(args.cpus_per_gpu, Some(4));
        assert_eq!(
            step_resources_from_cli(&args, &matches).unwrap(),
            None,
            "neither flag was typed on this step's command line"
        );
    }

    #[test]
    fn pty_step_warns_about_mem_or_gpus_instead_of_refusing() {
        let (args, matches) = parse_srun(&["srun", "--pty", "--mem", "1G", "bash"]);
        let warnings = pty_step_unsupported_warnings(&args, &matches);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("a --pty step runs with its job's CPUs, memory and devices"));
    }

    #[test]
    fn pty_step_warns_on_env_scoped_flags() {
        let (args, matches) = parse_srun(&["srun", "--pty", "--cpu-bind", "cores", "bash"]);
        let warnings = pty_step_unsupported_warnings(&args, &matches);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("--cpu-bind/--gpu-bind/--label/--mpi"));
    }

    /// `--chdir` still sets the prolog/epilog working directory, so it gets its
    /// own wording rather than a blanket "ignored".
    #[test]
    fn pty_step_warns_that_chdir_does_not_move_the_pty() {
        let (args, matches) = parse_srun(&["srun", "--pty", "--chdir", "/tmp", "bash"]);
        let warnings = pty_step_unsupported_warnings(&args, &matches);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("--chdir does not move a --pty step"));
        assert!(warnings[0].contains("starts in the job's working directory"));
    }

    #[test]
    fn pty_step_warns_when_nodelist_names_several_nodes() {
        let (args, matches) = parse_srun(&["srun", "--pty", "-w", "n1,n2", "bash"]);
        let warnings = pty_step_unsupported_warnings(&args, &matches);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("first entry of --nodelist"));
    }

    /// A lost `\` continuation in a wrapped string literal leaves a run of
    /// spaces in output that no behavioral assertion would catch.
    #[test]
    fn warning_text_is_not_mangled_by_line_wrapping() {
        let (args, matches) = parse_srun(&[
            "srun", "--pty", "-w", "n1,n2", "-o", "o.txt", "-n", "2", "--chdir", "/tmp", "--label",
            "--input", "in.txt", "bash",
        ]);
        let all: Vec<String> = step_unsupported_warnings(&args)
            .into_iter()
            .chain(pty_step_unsupported_warnings(&args, &matches))
            .collect();
        // Every dropped-flag warning, so a lost continuation in any of them is
        // caught here.
        assert_eq!(all.len(), 6, "expected every warning to fire: {all:?}");
        for w in &all {
            assert!(!w.contains("  "), "collapsed continuation in: {w:?}");
            assert!(w.starts_with("srun: warning: "), "{w:?}");
        }
    }

    #[test]
    fn interactive_exit_code_prefers_the_session_result() {
        assert_eq!(interactive_exit_code(&Ok(0)), 0);
        assert_eq!(interactive_exit_code(&Ok(9)), 9);
        assert_eq!(
            interactive_exit_code(&Err(anyhow::anyhow!("session never opened"))),
            1
        );
    }

    #[test]
    fn pty_step_silent_for_plain_interactive_shell() {
        let (args, matches) = parse_srun(&["srun", "--pty", "bash"]);
        assert!(pty_step_unsupported_warnings(&args, &matches).is_empty());
    }

    #[test]
    fn step_dispatch_kind_routes_pty_to_interactive() {
        let args = SrunArgs::try_parse_from(["srun", "--pty", "-w", "n1,n2", "bash"])
            .expect("parse failed");
        assert_eq!(
            step_dispatch_kind(&args),
            StepDispatchKind::Interactive {
                node: "n1".to_string()
            }
        );
    }

    #[test]
    fn step_dispatch_kind_routes_plain_step_to_buffered() {
        let args = SrunArgs::try_parse_from(["srun", "hostname"]).expect("parse failed");
        assert_eq!(step_dispatch_kind(&args), StepDispatchKind::Buffered);
    }

    #[test]
    fn step_dispatch_kind_interactive_without_nodelist_leaves_node_empty() {
        let args = SrunArgs::try_parse_from(["srun", "--pty", "bash"]).expect("parse failed");
        assert_eq!(
            step_dispatch_kind(&args),
            StepDispatchKind::Interactive {
                node: String::new()
            }
        );
    }

    #[test]
    fn cpu_bind_validation_rejects_map_shorter_than_ntasks() {
        let mut env = HashMap::new();
        env.insert("SPUR_CPU_BIND".to_string(), "map_cpu:0,1".to_string());
        assert!(validate_step_cpu_bind(&env, 4).is_err());
    }

    #[test]
    fn first_node_reduces_comma_list_to_head() {
        assert_eq!(first_node("node001,node002"), "node001");
    }

    #[test]
    fn first_node_bare_name_passes_through() {
        assert_eq!(first_node("node007"), "node007");
    }

    #[test]
    fn first_node_trims_whitespace() {
        assert_eq!(first_node(" node003 , node004"), "node003");
    }

    #[test]
    fn first_node_empty_stays_empty() {
        assert_eq!(first_node(""), "");
    }

    #[test]
    fn parses_nodelist_and_exclude_short() {
        let args = SrunArgs::try_parse_from([
            "srun",
            "-w",
            "node001,node002",
            "-x",
            "node003",
            "hostname",
        ])
        .expect("parse failed");
        assert_eq!(args.nodelist.as_deref(), Some("node001,node002"));
        assert_eq!(args.exclude.as_deref(), Some("node003"));
    }

    #[test]
    fn parses_nodelist_and_exclude_long() {
        let args = SrunArgs::try_parse_from([
            "srun",
            "--nodelist",
            "node001",
            "--exclude",
            "node002",
            "hostname",
        ])
        .expect("parse failed");
        assert_eq!(args.nodelist.as_deref(), Some("node001"));
        assert_eq!(args.exclude.as_deref(), Some("node002"));
    }

    #[test]
    fn parses_nodefile_short_and_long() {
        let short = SrunArgs::try_parse_from(["srun", "-F", "nodes.txt", "hostname"])
            .expect("parse short nodefile");
        assert_eq!(short.nodefile.as_deref(), Some("nodes.txt"));
        assert!(short.nodelist.is_none());

        let long = SrunArgs::try_parse_from(["srun", "--nodefile=other.txt", "hostname"])
            .expect("parse long nodefile");
        assert_eq!(long.nodefile.as_deref(), Some("other.txt"));
        assert!(long.nodelist.is_none());
    }

    #[test]
    fn parses_output_error_input_short() {
        let args = SrunArgs::try_parse_from([
            "srun",
            "-o",
            "/tmp/out.txt",
            "-e",
            "/tmp/err.txt",
            "-i",
            "/tmp/in.txt",
            "hostname",
        ])
        .expect("parse failed");
        assert_eq!(args.output.as_deref(), Some("/tmp/out.txt"));
        assert_eq!(args.error.as_deref(), Some("/tmp/err.txt"));
        assert_eq!(args.input.as_deref(), Some("/tmp/in.txt"));
    }

    #[test]
    fn parses_output_error_input_long() {
        let args = SrunArgs::try_parse_from([
            "srun",
            "--output",
            "job-%j.out",
            "--error",
            "job-%j.err",
            "--input",
            "/dev/null",
            "hostname",
        ])
        .expect("parse failed");
        assert_eq!(args.output.as_deref(), Some("job-%j.out"));
        assert_eq!(args.error.as_deref(), Some("job-%j.err"));
        assert_eq!(args.input.as_deref(), Some("/dev/null"));
    }

    #[test]
    fn output_error_input_default_to_none() {
        let args = SrunArgs::try_parse_from(["srun", "hostname"]).expect("parse failed");
        assert!(args.output.is_none());
        assert!(args.error.is_none());
        assert!(args.input.is_none());
    }

    #[test]
    fn resolve_output_path_client_defaults() {
        assert_eq!(
            resolve_output_path_client("", 42, "/work"),
            "/work/spur-42.out"
        );
    }

    #[test]
    fn resolve_output_path_client_pattern() {
        assert_eq!(
            resolve_output_path_client("results-%j.log", 99, "/home/user"),
            "/home/user/results-99.log"
        );
    }

    #[test]
    fn resolve_output_path_client_absolute() {
        assert_eq!(
            resolve_output_path_client("/shared/output-%j.txt", 7, "/work"),
            "/shared/output-7.txt"
        );
    }

    #[test]
    fn resolve_io_paths_stderr_follows_stdout() {
        let args =
            SrunArgs::try_parse_from(["srun", "-o", "/tmp/out.txt", "hostname"]).expect("parse");
        let io = resolve_io_paths(&args);
        assert_eq!(io.stdout, "/tmp/out.txt");
        assert_eq!(io.stderr, "/tmp/out.txt");
        assert!(io.stdin.is_empty());
    }

    #[test]
    fn resolve_io_paths_explicit_stderr_overrides() {
        let args = SrunArgs::try_parse_from([
            "srun",
            "-o",
            "/tmp/out.txt",
            "-e",
            "/tmp/err.txt",
            "hostname",
        ])
        .expect("parse");
        let io = resolve_io_paths(&args);
        assert_eq!(io.stdout, "/tmp/out.txt");
        assert_eq!(io.stderr, "/tmp/err.txt");
    }

    #[test]
    fn resolve_io_paths_no_flags() {
        let args = SrunArgs::try_parse_from(["srun", "hostname"]).expect("parse");
        let io = resolve_io_paths(&args);
        assert!(io.stdout.is_empty());
        assert!(io.stderr.is_empty());
        assert!(io.stdin.is_empty());
    }

    /// The generated script must reconstruct the exact argv after one pass of
    /// shell parsing — i.e. metacharacters stay data, matching Slurm's direct
    /// exec of the argv (no top-level shell interpretation).
    fn assert_script_round_trips(argv: &[&str]) {
        let command: Vec<String> = argv.iter().map(|s| s.to_string()).collect();
        let script = build_command_script(&command).expect("build script");
        let body = script
            .strip_prefix("#!/bin/bash\n")
            .expect("shebang")
            .trim_end();
        let reparsed = shlex::split(body).expect("generated script must be shell-parseable");
        assert_eq!(reparsed, command, "argv did not round-trip: {body:?}");
    }

    #[test]
    fn build_srun_job_spec_records_the_submit_line() {
        let args = SrunArgs::parse_from(["srun", "-w", "node1", "hostname"]);
        let io = resolve_io_paths(&args);
        let spec = build_srun_job_spec(&args, "/tmp/work", &io, "none", "srun -w node1 hostname")
            .expect("spec");
        assert_eq!(spec.submit_line, "srun -w node1 hostname");
    }

    #[test]
    fn build_srun_job_spec_opts_into_inactivity_reaping() {
        for argv in [&["srun", "hostname"][..], &["srun", "--pty", "bash"][..]] {
            let args = SrunArgs::parse_from(argv);
            let io = resolve_io_paths(&args);
            let spec =
                build_srun_job_spec(&args, "/tmp/work", &io, "none", "srun --test").expect("spec");
            assert!(spec.client_keepalive, "{argv:?} sends keepalives");
        }
    }

    #[test]
    fn build_srun_job_spec_sends_consistent_launch_flags() {
        for argv in [&["srun", "hostname"][..], &["srun", "--pty", "bash"][..]] {
            let args = SrunArgs::parse_from(argv);
            let io = resolve_io_paths(&args);
            let spec =
                build_srun_job_spec(&args, "/tmp/work", &io, "none", "srun --test").expect("spec");
            assert_eq!(
                spur_core::launch_kind::LaunchFlags::from(&spec).contradiction(),
                None,
                "{argv:?}"
            );
        }
    }

    /// Left unset instead, the job would run without the limit its user counts on.
    #[test]
    fn a_time_limit_that_cannot_be_read_is_refused() {
        let time_limit = |time: &str| {
            let args = SrunArgs::parse_from(["srun", time, "hostname"]);
            let io = resolve_io_paths(&args);
            build_srun_job_spec(&args, "/tmp/work", &io, "none", "srun --test")
                .map(|spec| spec.time_limit.map(|limit| limit.seconds))
        };
        for unreadable in ["--time=1 hour", "--time="] {
            let err = time_limit(unreadable).expect_err(unreadable);
            assert!(err.to_string().contains("--time"), "{err}");
        }
        let err = time_limit("--time=5000000000").expect_err("too long");
        assert_eq!(
            err.to_string(),
            "invalid value for --time: 5000000000 (must be at most 35791394 minutes)"
        );
        for unlimited in ["--time=UNLIMITED", "--time=infinite", "--time=-1"] {
            assert_eq!(time_limit(unlimited).unwrap(), None, "{unlimited}");
        }
        assert_eq!(time_limit("--time=0:30").unwrap(), Some(60));
    }

    #[test]
    fn build_srun_job_spec_sets_srun_job_and_command_script() {
        let args =
            SrunArgs::try_parse_from(["srun", "-N", "2", "-n", "4", "hostname"]).expect("parse");
        let io = ResolvedIoPaths {
            stdout: String::new(),
            stderr: String::new(),
            stdin: String::new(),
        };
        let spec =
            build_srun_job_spec(&args, "/tmp/work", &io, "none", "srun --test").expect("spec");
        assert!(spec.srun_job);
        assert_eq!(spec.num_nodes, 2);
        assert_eq!(spec.num_tasks, 4);
        assert_eq!(spec.work_dir, "/tmp/work");
        assert!(spec.script.starts_with("#!/bin/bash\n"));
        assert!(spec.script.contains("hostname"));
    }

    // The interactive session runs the real command; giving the job's own
    // placeholder the same script would run it a second, unwatched time.
    #[test]
    fn build_srun_job_spec_gives_a_pty_job_an_inert_placeholder() {
        let args = SrunArgs::try_parse_from([
            "srun",
            "--pty",
            "--container-image=img.sqsh",
            "bash",
            "-c",
            "echo hi",
        ])
        .expect("parse");
        let io = ResolvedIoPaths {
            stdout: String::new(),
            stderr: String::new(),
            stdin: String::new(),
        };
        let spec =
            build_srun_job_spec(&args, "/tmp/work", &io, "none", "srun --test").expect("spec");
        assert_eq!(spec.script, "#!/bin/bash\nsleep infinity\n");
        assert!(
            spec.container_image.is_empty(),
            "the placeholder needs no container of its own"
        );
    }

    /// Standalone srun creates the job, so --export scopes that job's environment
    /// even for --pty, whose shell inherits it.
    #[test]
    fn build_srun_job_spec_applies_export_to_a_pty_job() {
        let args =
            SrunArgs::try_parse_from(["srun", "--pty", "--export=NONE", "bash"]).expect("parse");
        let io = ResolvedIoPaths {
            stdout: String::new(),
            stderr: String::new(),
            stdin: String::new(),
        };
        let spec = build_srun_job_spec(&args, "/tmp/work", &io, "none", "srun --pty --export=NONE")
            .expect("spec");
        assert!(spec
            .environment
            .keys()
            .all(|k| k.starts_with("SLURM_") || k.starts_with("SPUR_")));
    }

    /// Launchers like PRTE's `plm:slurm` always pass `--ntasks-per-node`, so
    /// srun must accept both spellings rather than rejecting the command line.
    #[test]
    fn parses_ntasks_per_node() {
        let eq = SrunArgs::try_parse_from(["srun", "--ntasks-per-node=1", "hostname"])
            .expect("parse --ntasks-per-node=N");
        assert_eq!(eq.ntasks_per_node, Some(1));

        let spaced = SrunArgs::try_parse_from(["srun", "--ntasks-per-node", "8", "hostname"])
            .expect("parse --ntasks-per-node N");
        assert_eq!(spaced.ntasks_per_node, Some(8));

        let absent = SrunArgs::try_parse_from(["srun", "hostname"]).expect("parse");
        assert!(absent.ntasks_per_node.is_none());
    }

    #[test]
    fn build_srun_job_spec_sets_tasks_per_node() {
        let args = SrunArgs::try_parse_from(["srun", "--ntasks-per-node=4", "hostname"])
            .expect("parse failed");
        let io = ResolvedIoPaths {
            stdout: String::new(),
            stderr: String::new(),
            stdin: String::new(),
        };
        let spec = build_srun_job_spec(
            &args,
            "/tmp/work",
            &io,
            spur_core::mpi::MPI_NONE,
            "srun --test",
        )
        .expect("spec");
        assert_eq!(spec.tasks_per_node, 4);
    }

    #[test]
    fn build_srun_job_spec_tasks_per_node_defaults_zero() {
        let args = SrunArgs::try_parse_from(["srun", "hostname"]).expect("parse failed");
        let io = ResolvedIoPaths {
            stdout: String::new(),
            stderr: String::new(),
            stdin: String::new(),
        };
        let spec = build_srun_job_spec(
            &args,
            "/tmp/work",
            &io,
            spur_core::mpi::MPI_NONE,
            "srun --test",
        )
        .expect("spec");
        assert_eq!(spec.tasks_per_node, 0);
    }

    #[test]
    fn build_srun_job_spec_ntasks_defaults_to_node_count() {
        let args = SrunArgs::try_parse_from(["srun", "-N", "4", "hostname"]).expect("parse");
        assert_eq!(args.ntasks, None);
        let io = ResolvedIoPaths {
            stdout: String::new(),
            stderr: String::new(),
            stdin: String::new(),
        };
        let spec = build_srun_job_spec(
            &args,
            "/tmp/work",
            &io,
            spur_core::mpi::MPI_NONE,
            "srun --test",
        )
        .expect("spec");
        assert_eq!(spec.num_tasks, 4);
    }

    #[test]
    fn build_srun_job_spec_explicit_ntasks_overrides_node_default() {
        let args =
            SrunArgs::try_parse_from(["srun", "-N", "4", "-n", "2", "hostname"]).expect("parse");
        let io = ResolvedIoPaths {
            stdout: String::new(),
            stderr: String::new(),
            stdin: String::new(),
        };
        let spec = build_srun_job_spec(
            &args,
            "/tmp/work",
            &io,
            spur_core::mpi::MPI_NONE,
            "srun --test",
        )
        .expect("spec");
        assert_eq!(spec.num_tasks, 2);
    }

    #[test]
    fn parses_qos_short_and_long() {
        let short =
            SrunArgs::try_parse_from(["srun", "-q", "high", "hostname"]).expect("parse short qos");
        assert_eq!(short.qos.as_deref(), Some("high"));

        let long =
            SrunArgs::try_parse_from(["srun", "--qos=normal", "hostname"]).expect("parse long qos");
        assert_eq!(long.qos.as_deref(), Some("normal"));
    }

    #[test]
    fn build_srun_job_spec_sets_qos() {
        let args = SrunArgs::try_parse_from(["srun", "--qos", "high", "hostname"]).expect("parse");
        let io = ResolvedIoPaths {
            stdout: String::new(),
            stderr: String::new(),
            stdin: String::new(),
        };
        let spec = build_srun_job_spec(
            &args,
            "/tmp/work",
            &io,
            spur_core::mpi::MPI_NONE,
            "srun --test",
        )
        .expect("spec");
        assert_eq!(spec.qos, "high");
    }

    #[test]
    fn build_srun_job_spec_sets_exclusive() {
        let args = SrunArgs::try_parse_from(["srun", "--exclusive", "hostname"]).expect("parse");
        let io = ResolvedIoPaths {
            stdout: String::new(),
            stderr: String::new(),
            stdin: String::new(),
        };
        let spec = build_srun_job_spec(
            &args,
            "/tmp/work",
            &io,
            spur_core::mpi::MPI_NONE,
            "srun --test",
        )
        .expect("spec");
        assert!(spec.exclusive);
    }

    #[test]
    fn build_srun_job_spec_qos_defaults_empty() {
        let args = SrunArgs::try_parse_from(["srun", "hostname"]).expect("parse");
        let io = ResolvedIoPaths {
            stdout: String::new(),
            stderr: String::new(),
            stdin: String::new(),
        };
        let spec = build_srun_job_spec(
            &args,
            "/tmp/work",
            &io,
            spur_core::mpi::MPI_NONE,
            "srun --test",
        )
        .expect("spec");
        assert!(spec.qos.is_empty());
    }

    /// Parse argv, apply env defaults, then resolve the standalone-path
    /// conflict rule — the pipeline `run_standalone_srun` runs before
    /// `build_srun_job_spec`.
    fn resolve_standalone(argv: &[&str]) -> SrunArgs {
        let matches = SrunArgs::command()
            .try_get_matches_from(argv)
            .expect("parse failed");
        let mut args = SrunArgs::from_arg_matches(&matches).expect("from_arg_matches failed");
        resolve_srun_env(&matches, &mut args).expect("env resolution failed");
        resolve_job_option_conflicts(&matches, &mut args).expect("conflict resolution failed");
        args
    }

    #[test]
    fn build_srun_job_spec_cpus_per_task_absent_is_zero() {
        let args = resolve_standalone(&["srun", "hostname"]);
        let io = resolve_io_paths(&args);
        let spec =
            build_srun_job_spec(&args, "/tmp/work", &io, "none", "srun --test").expect("spec");
        assert_eq!(spec.cpus_per_task, 0);
    }

    #[test]
    fn build_srun_job_spec_mem_per_cpu_sets_mb() {
        let args = resolve_standalone(&["srun", "--mem-per-cpu=2G", "hostname"]);
        let io = resolve_io_paths(&args);
        let spec =
            build_srun_job_spec(&args, "/tmp/work", &io, "none", "srun --test").expect("spec");
        assert_eq!(spec.memory_per_cpu_mb, 2048);
    }

    #[test]
    fn build_srun_job_spec_cpus_and_mem_per_gpu_set() {
        let args = resolve_standalone(&[
            "srun",
            "--gpus=1",
            "--cpus-per-gpu=4",
            "--mem-per-gpu=1G",
            "hostname",
        ]);
        let io = resolve_io_paths(&args);
        let spec =
            build_srun_job_spec(&args, "/tmp/work", &io, "none", "srun --test").expect("spec");
        assert_eq!(spec.cpus_per_gpu, Some(4));
        assert_eq!(spec.memory_per_gpu_mb, 1024);
    }

    #[test]
    fn cpus_per_gpu_without_gpus_is_rejected() {
        let args = resolve_standalone(&["srun", "--cpus-per-gpu=4", "hostname"]);
        let io = resolve_io_paths(&args);
        let err = build_srun_job_spec(&args, "/tmp/work", &io, "none", "srun --test").unwrap_err();
        assert_eq!(err.to_string(), "--cpus-per-gpu requires a GPU request");
    }

    #[test]
    fn cpus_per_gpu_zero_is_rejected_on_cli() {
        let err = SrunArgs::command()
            .try_get_matches_from(["srun", "--cpus-per-gpu=0", "hostname"])
            .unwrap_err();
        assert!(err.to_string().contains("--cpus-per-gpu"), "got: {err}");
    }

    #[test]
    #[serial(env_injection)]
    fn env_cpus_per_gpu_zero_is_rejected() {
        let _env = EnvGuard::new();
        std::env::set_var("SLURM_CPUS_PER_GPU", "0");
        let matches = SrunArgs::command()
            .try_get_matches_from(["srun", "--gpus=1", "hostname"])
            .expect("parse failed");
        let mut args = SrunArgs::from_arg_matches(&matches).expect("from_arg_matches failed");
        let err = resolve_srun_env(&matches, &mut args).unwrap_err();
        assert!(err.to_string().contains("SLURM_CPUS_PER_GPU"), "got: {err}");
    }

    #[test]
    #[serial(env_injection)]
    fn env_cpus_per_task_and_env_cpus_per_gpu_conflict() {
        let _env = EnvGuard::new();
        std::env::set_var("SLURM_CPUS_PER_TASK", "2");
        std::env::set_var("SLURM_CPUS_PER_GPU", "4");

        let matches = SrunArgs::command()
            .try_get_matches_from(["srun", "hostname"])
            .expect("parse failed");
        let mut args = SrunArgs::from_arg_matches(&matches).expect("from_arg_matches failed");
        resolve_srun_env(&matches, &mut args).expect("env resolution failed");
        let err = resolve_job_option_conflicts(&matches, &mut args).unwrap_err();
        assert!(err.to_string().contains(CPU_ENV_CONFLICT), "got: {err}");
    }

    /// No flag was typed, so the message must name the env vars the user
    /// actually set, not the flags behind them.
    #[test]
    #[serial(env_injection)]
    fn env_mem_per_cpu_and_env_mem_per_gpu_conflict() {
        let _env = EnvGuard::new();
        std::env::set_var("SLURM_MEM_PER_CPU", "1G");
        std::env::set_var("SLURM_MEM_PER_GPU", "2G");

        let matches = SrunArgs::command()
            .try_get_matches_from(["srun", "hostname"])
            .expect("parse failed");
        let mut args = SrunArgs::from_arg_matches(&matches).expect("from_arg_matches failed");
        resolve_srun_env(&matches, &mut args).expect("env resolution failed");
        let err = resolve_job_option_conflicts(&matches, &mut args).unwrap_err();
        assert!(err.to_string().contains(MEM_ENV_CONFLICT), "got: {err}");
    }

    #[test]
    #[serial(env_injection)]
    fn cli_cpus_per_task_drops_env_cpus_per_gpu() {
        let _env = EnvGuard::new();
        std::env::set_var("SLURM_CPUS_PER_GPU", "4");

        let args = resolve_standalone(&["srun", "-c", "2", "hostname"]);
        assert_eq!(args.cpus_per_task, Some(2));
        assert_eq!(args.cpus_per_gpu, None);
    }

    #[test]
    fn build_command_script_simple_argv() {
        assert_eq!(
            build_command_script(&["hostname".to_string()]).unwrap(),
            "#!/bin/bash\nhostname\n"
        );
    }

    #[test]
    fn build_command_script_preserves_spaces_in_arg() {
        // `srun touch "my file.txt"` must stay a single argument, not two.
        assert_script_round_trips(&["touch", "my file.txt"]);
    }

    #[test]
    fn build_command_script_keeps_shell_metacharacters_literal() {
        // Redirections, pipes, globs, and var refs are literal args, not shell
        // syntax — Slurm would pass them verbatim to the exec'd program.
        assert_script_round_trips(&["mytool", "a>b", "x|y", "*", "$HOME"]);
    }

    #[test]
    fn build_command_script_nested_bash_c_stays_one_arg() {
        // `srun bash -c 'echo A; echo B >&2'`: the `;` and `>&2` must remain
        // inside the single -c argument, not leak to the wrapper shell.
        assert_script_round_trips(&["bash", "-c", "echo A; echo B >&2"]);
    }

    #[test]
    fn build_command_script_preserves_quotes_in_arg() {
        assert_script_round_trips(&["echo", "it's a \"test\""]);
    }

    // These tests mutate process-global env vars, so they run serially and use
    // the shared EnvGuard, which clears every SPUR_/SLURM_/SALLOC_/SRUN_-prefixed
    // var on construction and drop, keeping them independent of the runner's
    // environment (which may inject SLURM_* vars) and of each other.
    use crate::env_defaults::EnvGuard;
    use serial_test::serial;

    /// Run the real matches-parse + env-resolve pipeline used by `main_with_args`.
    fn resolve_from(cli: &[&str]) -> SrunArgs {
        let matches = SrunArgs::command()
            .try_get_matches_from(cli)
            .expect("parse failed");
        let mut args = SrunArgs::from_arg_matches(&matches).expect("from_arg_matches failed");
        resolve_srun_env(&matches, &mut args).expect("resolve failed");
        args
    }

    #[test]
    #[serial(env_injection)]
    fn switches_take_each_field_from_the_command_line_then_env() {
        let env = EnvGuard::new();
        let switches = |cli: &[&str]| resolve_from(cli).switches;
        env.set("SLURM_WAIT4SWITCH", "1:00");
        assert_eq!(switches(&["srun", "true"]), None, "a wait needs a count");
        assert_eq!(
            switches(&["srun", "--switches=2", "true"]).as_deref(),
            Some("2@1:00")
        );
        assert_eq!(
            switches(&["srun", "--switches=2@5:00", "true"]).as_deref(),
            Some("2@5:00")
        );
        env.set("SLURM_REQ_SWITCH", "3");
        assert_eq!(switches(&["srun", "true"]).as_deref(), Some("3@1:00"));
        env.set("SPUR_REQ_SWITCH", "4");
        env.set("SPUR_WAIT4SWITCH", "2:00");
        assert_eq!(switches(&["srun", "true"]).as_deref(), Some("4@2:00"));
    }

    #[test]
    #[serial(env_injection)]
    fn env_provides_default() {
        let env = EnvGuard::new();
        env.set("SLURM_PARTITION", "gpu");
        let args = resolve_from(&["srun", "hostname"]);
        assert_eq!(args.partition.as_deref(), Some("gpu"));
    }

    #[test]
    #[serial(env_injection)]
    fn cli_overrides_env() {
        let env = EnvGuard::new();
        env.set("SLURM_PARTITION", "gpu");
        let args = resolve_from(&["srun", "--partition=cpu", "hostname"]);
        assert_eq!(args.partition.as_deref(), Some("cpu"));
    }

    #[test]
    #[serial(env_injection)]
    fn export_env_default_applied() {
        let env = EnvGuard::new();
        env.set("SLURM_EXPORT_ENV", "NONE");
        assert_eq!(resolve_from(&["srun", "hostname"]).export, "NONE");
    }

    #[test]
    #[serial(env_injection)]
    fn export_cli_overrides_env() {
        let env = EnvGuard::new();
        env.set("SLURM_EXPORT_ENV", "NONE");
        assert_eq!(
            resolve_from(&["srun", "--export=ALL", "hostname"]).export,
            "ALL"
        );
    }

    #[test]
    #[serial(env_injection)]
    fn export_spur_var_precedes_slurm_var() {
        let env = EnvGuard::new();
        env.set("SPUR_EXPORT_ENV", "ALL");
        env.set("SLURM_EXPORT_ENV", "NONE");
        assert_eq!(resolve_from(&["srun", "hostname"]).export, "ALL");
    }

    #[test]
    #[serial(env_injection)]
    fn export_srun_var_precedes_slurm_var() {
        let env = EnvGuard::new();
        env.set("SRUN_EXPORT_ENV", "NONE");
        env.set("SLURM_EXPORT_ENV", "ALL");
        assert_eq!(resolve_from(&["srun", "hostname"]).export, "NONE");
    }

    #[test]
    #[serial(env_injection)]
    fn export_spur_var_precedes_srun_var() {
        let env = EnvGuard::new();
        env.set("SPUR_EXPORT_ENV", "ALL");
        env.set("SRUN_EXPORT_ENV", "NONE");
        assert_eq!(resolve_from(&["srun", "hostname"]).export, "ALL");
    }

    fn dispatch_source() -> HashMap<String, String> {
        [("PATH", "/usr/bin"), ("SLURM_JOB_ID", "42")]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    #[serial(env_injection)]
    fn dispatch_environment_default_forwards_source_unchanged() {
        let _env = EnvGuard::new();
        let args = resolve_from(&["srun", "hostname"]);
        assert_eq!(
            srun_dispatch_environment(&args, dispatch_source()),
            dispatch_source()
        );
    }

    #[test]
    #[serial(env_injection)]
    fn dispatch_environment_none_drops_non_scheduler_vars() {
        let _env = EnvGuard::new();
        let args = resolve_from(&["srun", "--export=NONE", "hostname"]);
        let dispatch = srun_dispatch_environment(&args, dispatch_source());
        assert_eq!(dispatch.get("SLURM_JOB_ID").map(String::as_str), Some("42"));
        assert!(!dispatch.contains_key("PATH"));
    }

    #[test]
    #[serial(env_injection)]
    fn dispatch_environment_all_keeps_full_env_and_adds_bindings() {
        let _env = EnvGuard::new();
        let args = resolve_from(&[
            "srun",
            "--cpu-bind=cores",
            "--export=ALL,FOO=bar",
            "hostname",
        ]);
        let dispatch = srun_dispatch_environment(&args, dispatch_source());
        assert_eq!(dispatch.get("PATH").map(String::as_str), Some("/usr/bin"));
        assert_eq!(dispatch.get("FOO").map(String::as_str), Some("bar"));
        assert_eq!(
            dispatch.get("SPUR_CPU_BIND").map(String::as_str),
            Some("cores")
        );
    }

    // The two sides of the inheritance chain meet here: sbatch --export=NONE
    // records the mode, and a plain srun run in that job's environment picks it
    // up and strips non-scheduler vars from the step.
    #[test]
    #[serial(env_injection)]
    fn sbatch_none_mode_restricts_a_nested_step() {
        let env = EnvGuard::new();
        let argv = ["sbatch", "--export=NONE", "--wrap", "hostname"].map(String::from);
        let sbatch_args = crate::sbatch::resolve_sbatch_args(&[], &argv).expect("args");
        let line = crate::submitline::render(&argv);
        let spec = crate::sbatch::build_sbatch_job_spec(sbatch_args, None, &line).expect("spec");
        assert_eq!(
            spec.environment.get("SLURM_EXPORT_ENV").map(String::as_str),
            Some("NONE")
        );

        for (k, v) in &spec.environment {
            env.set(k, v);
        }
        let step_args = resolve_from(&["srun", "hostname"]);
        assert_eq!(step_args.export, "NONE");

        let mut shell_env = spec.environment.clone();
        shell_env.insert("MYVAR".into(), "v".into());
        let dispatch = srun_dispatch_environment(&step_args, shell_env);
        assert!(!dispatch.contains_key("MYVAR"));
        assert_eq!(
            dispatch.get("SLURM_EXPORT_ENV").map(String::as_str),
            Some("NONE")
        );
    }

    #[test]
    #[serial(env_injection)]
    fn spur_native_alias_works() {
        let env = EnvGuard::new();
        env.set("SPUR_PARTITION", "spur-part");
        let args = resolve_from(&["srun", "hostname"]);
        assert_eq!(args.partition.as_deref(), Some("spur-part"));
    }

    #[test]
    #[serial(env_injection)]
    fn spur_alias_precedes_slurm_twin() {
        let env = EnvGuard::new();
        env.set("SPUR_PARTITION", "from-spur");
        env.set("SLURM_PARTITION", "from-slurm");
        let args = resolve_from(&["srun", "hostname"]);
        assert_eq!(args.partition.as_deref(), Some("from-spur"));
    }

    #[test]
    #[serial(env_injection)]
    fn qos_env_default_and_cli_override() {
        let env = EnvGuard::new();
        env.set("SLURM_QOS", "high");
        assert_eq!(
            resolve_from(&["srun", "hostname"]).qos.as_deref(),
            Some("high")
        );

        // CLI wins over env.
        assert_eq!(
            resolve_from(&["srun", "--qos=low", "hostname"])
                .qos
                .as_deref(),
            Some("low")
        );
    }

    #[test]
    #[serial(env_injection)]
    fn qos_spur_alias_precedes_slurm_twin() {
        let env = EnvGuard::new();
        env.set("SPUR_QOS", "from-spur");
        env.set("SLURM_QOS", "from-slurm");
        assert_eq!(
            resolve_from(&["srun", "hostname"]).qos.as_deref(),
            Some("from-spur")
        );
    }

    /// An allocation exports QoS under the `*_JOB_QOS` twin, so srun inside a
    /// Spur allocation inherits it; the direct input var still takes precedence.
    #[test]
    #[serial(env_injection)]
    fn qos_inherits_allocation_twin() {
        let env = EnvGuard::new();
        env.set("SLURM_JOB_QOS", "alloc-qos");
        assert_eq!(
            resolve_from(&["srun", "hostname"]).qos.as_deref(),
            Some("alloc-qos")
        );

        env.set("SLURM_QOS", "input-qos");
        assert_eq!(
            resolve_from(&["srun", "hostname"]).qos.as_deref(),
            Some("input-qos")
        );

        let overridden = resolve_from(&["srun", "-q", "cli-qos", "hostname"]);
        assert_eq!(overridden.qos.as_deref(), Some("cli-qos"));
    }

    #[test]
    #[serial(env_injection)]
    fn nodes_alias_fallback_and_precedence() {
        let env = EnvGuard::new();
        env.set("SLURM_JOB_NUM_NODES", "3");
        assert_eq!(resolve_from(&["srun", "hostname"]).nodes, 3);

        // SLURM_NNODES is listed before SLURM_JOB_NUM_NODES, so it wins.
        env.set("SLURM_NNODES", "5");
        assert_eq!(resolve_from(&["srun", "hostname"]).nodes, 5);
    }

    #[test]
    #[serial(env_injection)]
    fn ntasks_nprocs_fallback() {
        let env = EnvGuard::new();
        env.set("SLURM_NPROCS", "7");
        assert_eq!(resolve_from(&["srun", "hostname"]).ntasks, Some(7));
    }

    #[test]
    #[serial(env_injection)]
    fn numeric_env_parsed() {
        let env = EnvGuard::new();
        env.set("SLURM_NNODES", "4");
        assert_eq!(resolve_from(&["srun", "hostname"]).nodes, 4);
    }

    #[test]
    #[serial(env_injection)]
    fn numeric_env_trims_whitespace() {
        let env = EnvGuard::new();
        env.set("SLURM_NTASKS", " 4 ");
        assert_eq!(resolve_from(&["srun", "hostname"]).ntasks, Some(4));
    }

    #[test]
    #[serial(env_injection)]
    fn invalid_numeric_env_errors() {
        let env = EnvGuard::new();
        env.set("SLURM_NNODES", "abc");
        let matches = SrunArgs::command()
            .try_get_matches_from(["srun", "hostname"])
            .expect("parse failed");
        let mut args = SrunArgs::from_arg_matches(&matches).expect("from_arg_matches failed");
        assert!(resolve_srun_env(&matches, &mut args).is_err());
    }

    #[test]
    #[serial(env_injection)]
    fn genuine_srun_vars() {
        let env = EnvGuard::new();
        env.set("SRUN_OUTPUT", "out-%j.log");
        env.set("SRUN_ERROR", "err-%j.log");
        env.set("SRUN_INPUT", "/dev/null");
        env.set("SRUN_CONTAINER", "img.sqsh");
        let args = resolve_from(&["srun", "hostname"]);
        assert_eq!(args.output.as_deref(), Some("out-%j.log"));
        assert_eq!(args.error.as_deref(), Some("err-%j.log"));
        assert_eq!(args.input.as_deref(), Some("/dev/null"));
        assert_eq!(args.container_image.as_deref(), Some("img.sqsh"));
    }

    #[test]
    #[serial(env_injection)]
    fn label_flag_semantics() {
        let env = EnvGuard::new();

        env.set("SLURM_LABELIO", "yes");
        assert!(resolve_from(&["srun", "hostname"]).label);

        env.set("SLURM_LABELIO", "1");
        assert!(resolve_from(&["srun", "hostname"]).label);

        env.set("SLURM_LABELIO", "0");
        assert!(!resolve_from(&["srun", "hostname"]).label);

        env.set("SLURM_LABELIO", "maybe");
        assert!(!resolve_from(&["srun", "hostname"]).label);
    }

    #[test]
    #[serial(env_injection)]
    fn gres_comma_split() {
        let env = EnvGuard::new();
        env.set("SLURM_GRES", "gpu:1,fpga:2");
        let args = resolve_from(&["srun", "hostname"]);
        assert_eq!(args.gres, vec!["gpu:1", "fpga:2"]);
    }

    #[test]
    #[serial(env_injection)]
    fn gres_env_trims_whitespace_and_drops_empties() {
        let env = EnvGuard::new();
        env.set("SLURM_GRES", "gpu:1, fpga:2 ,");
        let args = resolve_from(&["srun", "hostname"]);
        assert_eq!(args.gres, vec!["gpu:1", "fpga:2"]);
    }

    #[test]
    fn cli_gres_comma_list_splits_into_multiple() {
        let args = SrunArgs::try_parse_from(["srun", "--gres=gpu:1,fpga:2", "hostname"])
            .expect("parse failed");
        assert_eq!(args.gres, vec!["gpu:1", "fpga:2"]);
    }

    #[test]
    fn cli_repeated_gres_last_wins() {
        let args = SrunArgs::try_parse_from(["srun", "--gres=gpu:1", "--gres=fpga:2", "hostname"])
            .expect("parse failed");
        assert_eq!(args.gres, vec!["fpga:2"]);
    }

    #[test]
    #[serial(env_injection)]
    fn defaults_unchanged_without_env() {
        let _env = EnvGuard::new();
        let args = resolve_from(&["srun", "hostname"]);
        assert_eq!(args.nodes, 1);
        assert_eq!(args.ntasks, None);
        assert_eq!(args.cpus_per_task, None);
        assert!(args.partition.is_none());
        assert!(args.mpi.is_none());
        assert!(args.exclusive.is_none());
        assert!(!args.label);
    }

    /// srun launched inside an allocation inherits the allocation's task and
    /// CPU counts: salloc/sbatch export SLURM_NTASKS and SLURM_CPUS_PER_TASK,
    /// and srun reads them as defaults (matching Slurm). This is what feeds
    /// `create_job_step` in step mode, so the step sizes to the allocation
    /// rather than the bare `-n 1 -c 1` defaults.
    #[test]
    #[serial(env_injection)]
    fn inherits_allocation_task_and_cpu_counts() {
        let env = EnvGuard::new();
        env.set("SLURM_NTASKS", "4");
        env.set("SLURM_CPUS_PER_TASK", "2");
        env.set("SLURM_JOB_NUM_NODES", "3");
        let args = resolve_from(&["srun", "hostname"]);
        assert_eq!(args.ntasks, Some(4));
        assert_eq!(args.cpus_per_task, Some(2));
        assert_eq!(args.nodes, 3);

        // An explicit CLI value still wins over the inherited allocation env.
        let overridden = resolve_from(&["srun", "-n", "1", "hostname"]);
        assert_eq!(overridden.ntasks, Some(1));
    }

    #[test]
    #[serial(env_injection)]
    fn explicit_nodes_keeps_inherited_allocation_ntasks() {
        let env = EnvGuard::new();
        env.set("SLURM_NTASKS", "4");
        env.set("SLURM_JOB_NUM_NODES", "4");

        let args = resolve_from(&["srun", "-N", "1", "hostname"]);
        assert_eq!(args.nodes, 1);
        assert_eq!(args.ntasks, Some(4));
        assert_eq!(
            effective_ntasks(args.ntasks, args.ntasks_per_node, args.nodes),
            4
        );
    }

    /// Outside an allocation there is no `SLURM_NTASKS` to inherit, so the task
    /// count follows the node count — including when `-N` itself came from env.
    #[test]
    #[serial(env_injection)]
    fn ntasks_defaults_to_node_count_from_env() {
        let env = EnvGuard::new();
        env.set("SLURM_NNODES", "3");
        let args = resolve_from(&["srun", "hostname"]);
        assert_eq!(args.ntasks, None);
        assert_eq!(effective_ntasks(args.ntasks, None, args.nodes), 3);
    }

    #[test]
    #[serial(env_injection)]
    fn invalid_ntasks_env_errors() {
        let env = EnvGuard::new();
        env.set("SLURM_NTASKS", "abc");
        let matches = SrunArgs::command()
            .try_get_matches_from(["srun", "hostname"])
            .expect("parse failed");
        let mut args = SrunArgs::from_arg_matches(&matches).expect("from_arg_matches failed");
        assert!(resolve_srun_env(&matches, &mut args).is_err());
    }

    /// `--ntasks-per-node` sizes the job when `-n` is absent:
    /// `srun --ntasks-per-node=1 -N 4` launches one task per node.
    #[test]
    #[serial(env_injection)]
    fn ntasks_per_node_scales_task_count() {
        let _env = EnvGuard::new();
        let args = resolve_from(&["srun", "-N", "4", "--ntasks-per-node=1", "hostname"]);
        assert_eq!(args.ntasks, None);
        assert_eq!(args.ntasks_per_node, Some(1));
        assert_eq!(
            effective_ntasks(args.ntasks, args.ntasks_per_node, args.nodes),
            4
        );

        let multi = resolve_from(&["srun", "-N", "2", "--ntasks-per-node=8", "hostname"]);
        assert_eq!(
            effective_ntasks(multi.ntasks, multi.ntasks_per_node, multi.nodes),
            16
        );

        // Zero per-node is treated as unset, so the count falls back to nodes.
        let zero = resolve_from(&["srun", "-N", "4", "--ntasks-per-node=0", "hostname"]);
        assert_eq!(
            effective_ntasks(zero.ntasks, zero.ntasks_per_node, zero.nodes),
            4
        );
    }

    #[test]
    #[serial(env_injection)]
    fn explicit_ntasks_overrides_ntasks_per_node() {
        let env = EnvGuard::new();
        let cli = resolve_from(&[
            "srun",
            "-N",
            "4",
            "--ntasks-per-node=8",
            "-n",
            "3",
            "hostname",
        ]);
        assert_eq!(
            effective_ntasks(cli.ntasks, cli.ntasks_per_node, cli.nodes),
            3
        );

        // An inherited allocation task count is a direct request, so it wins
        // over the per-node derivation. Typed `-N` still selects node count.
        env.set("SLURM_NTASKS", "5");
        let inherited = resolve_from(&["srun", "-N", "4", "--ntasks-per-node=8", "hostname"]);
        assert_eq!(
            effective_ntasks(inherited.ntasks, inherited.ntasks_per_node, inherited.nodes),
            5
        );
    }

    /// Allocation context is exported under the `*_JOB_*` names
    /// (SLURM_JOB_PARTITION / SLURM_JOB_ACCOUNT), so srun must read those to
    /// inherit partition/account when run inside a Spur allocation.
    #[test]
    #[serial(env_injection)]
    fn inherits_allocation_partition_and_account() {
        let env = EnvGuard::new();
        env.set("SLURM_JOB_PARTITION", "alloc-part");
        env.set("SLURM_JOB_ACCOUNT", "alloc-acct");
        let args = resolve_from(&["srun", "hostname"]);
        assert_eq!(args.partition.as_deref(), Some("alloc-part"));
        assert_eq!(args.account.as_deref(), Some("alloc-acct"));

        // The direct input var takes precedence over the allocation twin.
        env.set("SLURM_PARTITION", "input-part");
        let direct = resolve_from(&["srun", "hostname"]);
        assert_eq!(direct.partition.as_deref(), Some("input-part"));

        // An explicit CLI value still wins over both.
        let overridden = resolve_from(&["srun", "-p", "cli-part", "hostname"]);
        assert_eq!(overridden.partition.as_deref(), Some("cli-part"));
    }

    fn empty_io() -> ResolvedIoPaths {
        ResolvedIoPaths {
            stdout: String::new(),
            stderr: String::new(),
            stdin: String::new(),
        }
    }

    async fn dispatch_with(
        client: &mut SlurmControllerClient<spur_client::auth::AuthChannel>,
        cli: &[&str],
    ) -> Result<StepDispatchResult> {
        let matches = SrunArgs::command()
            .try_get_matches_from(cli)
            .expect("parse failed");
        let mut args = SrunArgs::from_arg_matches(&matches).expect("parse failed");
        resolve_srun_env(&matches, &mut args).expect("resolve failed");
        let io = empty_io();
        let params = StepDispatchParams {
            args: &args,
            explicit_num_nodes: was_cli_set(&matches, "nodes").then_some(args.nodes),
            requested_nodelist: args.nodelist.as_deref(),
            work_dir: "/tmp",
            io: &io,
            mpi: spur_core::mpi::MPI_NONE,
            user: "tester",
            resources: None,
            waiting_step: AtomicU64::new(NO_WAITING_STEP),
        };
        dispatch_step(client, 1, &params).await
    }

    /// The agent's shape checks also run client-side, before `CreateJobStep`,
    /// so a malformed step never gets a stray record.
    #[tokio::test]
    #[serial(env_injection)]
    async fn srun_rejects_mem_per_gpu_without_gpus_before_creating_the_step() {
        let _env = EnvGuard::new();
        let (addr, capture) = crate::mock_controller::spawn().await;
        capture.set_get_job_user("tester");

        let matches = SrunArgs::command()
            .try_get_matches_from(["srun", "--mem-per-gpu", "1G", "true"])
            .expect("parse failed");
        let mut args = SrunArgs::from_arg_matches(&matches).expect("from_arg_matches failed");
        resolve_srun_env(&matches, &mut args).expect("env resolution failed");
        args.controller = format!("http://{addr}");

        let err = run_as_step(
            &args,
            &matches,
            1,
            &HooksConfig::default(),
            "/tmp",
            spur_core::mpi::MPI_NONE,
        )
        .await
        .expect_err("--mem-per-gpu without a GPU request must be refused client-side");

        assert!(
            err.to_string().contains("needs the step to ask for GPUs"),
            "{err}"
        );
        assert_eq!(capture.create_step_calls(), 0);
    }

    #[tokio::test]
    #[serial(env_injection)]
    async fn srun_rejects_gpus_not_divisible_by_explicit_nodes() {
        let _env = EnvGuard::new();
        let (addr, capture) = crate::mock_controller::spawn().await;
        capture.set_get_job_user("tester");

        let matches = SrunArgs::command()
            .try_get_matches_from(["srun", "-N", "2", "--gpus", "3", "true"])
            .expect("parse failed");
        let mut args = SrunArgs::from_arg_matches(&matches).expect("from_arg_matches failed");
        resolve_srun_env(&matches, &mut args).expect("env resolution failed");
        args.controller = format!("http://{addr}");

        let err = run_as_step(
            &args,
            &matches,
            1,
            &HooksConfig::default(),
            "/tmp",
            spur_core::mpi::MPI_NONE,
        )
        .await
        .expect_err("an uneven --gpus split across explicit nodes must be refused client-side");

        assert!(err.to_string().contains("does not split evenly"), "{err}");
        assert_eq!(capture.create_step_calls(), 0);
    }

    /// A session that dies after CreateJobStep must still close the step out —
    /// nothing else completes an interactive step before the job ends.
    #[tokio::test]
    #[serial(env_injection)]
    async fn interactive_step_reports_completion_when_session_fails() {
        let _env = EnvGuard::new();
        let (addr, capture) = crate::mock_controller::spawn().await;
        let mut client = crate::mock_controller::client(addr).await;

        let err = run_interactive_pty(
            &mut client,
            1,
            vec!["bash".to_string()],
            String::new(),
            "tester",
            None,
            PtySession::Extra,
        )
        .await
        .expect_err("mock returns no node address, so the session cannot open");

        assert!(err.to_string().contains("node address"), "{err}");
        assert_eq!(
            capture.complete_step_calls(),
            vec![(crate::mock_controller::MOCK_STEP_ID, 1)],
            "a failed session must still report the step complete"
        );
    }

    /// A create that never succeeds must not report a completion for a step
    /// that does not exist.
    #[tokio::test]
    #[serial(env_injection)]
    async fn interactive_step_reports_nothing_when_no_step_was_created() {
        let _env = EnvGuard::new();
        let (addr, capture) = crate::mock_controller::spawn().await;
        capture.set_create_step_error(tonic::Code::PermissionDenied);
        let mut client = crate::mock_controller::client(addr).await;

        run_interactive_pty(
            &mut client,
            1,
            vec!["bash".into()],
            String::new(),
            "tester",
            None,
            PtySession::Extra,
        )
        .await
        .expect_err("CreateJobStep was rejected");

        assert!(
            capture.complete_step_calls().is_empty(),
            "no step exists, so nothing may be reported complete"
        );
    }

    // An extra session marked as the job's shell would end the job, and kill the
    // real shell, when it exits.
    #[tokio::test]
    #[serial(env_injection)]
    async fn only_the_job_shell_marks_its_step_as_the_job_shell() {
        let _env = EnvGuard::new();
        for (session, marked) in [(PtySession::JobShell, true), (PtySession::Extra, false)] {
            let (addr, capture) = crate::mock_controller::spawn().await;
            let mut client = crate::mock_controller::client(addr).await;

            run_interactive_pty(
                &mut client,
                1,
                vec!["bash".into()],
                String::new(),
                "tester",
                None,
                session,
            )
            .await
            .expect_err("mock returns no node address, so the session cannot open");

            assert_eq!(capture.create_step_job_shell(), marked, "{session:?}");
        }
    }

    /// Job-level counterpart to `run_interactive_pty`'s step completion — the
    /// standalone `--pty` path has nothing else to release the job's allocation.
    #[tokio::test]
    async fn conclude_pty_session_completes_the_job_on_a_clean_exit() {
        let (addr, capture) = crate::mock_controller::spawn().await;
        let mut client = crate::mock_controller::client(addr).await;

        conclude_pty_session(&mut client, 55, "alice", &Ok(0)).await;

        assert_eq!(
            capture.complete_job_calls(),
            vec![(55, 0, "alice".to_string())],
            "a session that reported a real exit code must release through CompleteJob"
        );
        assert_eq!(
            capture.cancel_job_calls(),
            0,
            "a clean exit must not also be recorded as a cancellation"
        );
    }

    /// A nonzero exit is still a real answer from the remote session, not
    /// evidence the job should read as cancelled.
    #[tokio::test]
    async fn conclude_pty_session_completes_the_job_with_a_nonzero_exit_code() {
        let (addr, capture) = crate::mock_controller::spawn().await;
        let mut client = crate::mock_controller::client(addr).await;

        conclude_pty_session(&mut client, 55, "alice", &Ok(137)).await;

        assert_eq!(
            capture.complete_job_calls(),
            vec![(55, 137, "alice".to_string())],
            "the remote's own reported exit code must be forwarded verbatim"
        );
        assert_eq!(capture.cancel_job_calls(), 0);
    }

    /// Only a session that never got to report an outcome leaves the job
    /// genuinely unaccounted for.
    #[tokio::test]
    async fn conclude_pty_session_cancels_only_when_no_exit_code_ever_came_back() {
        let (addr, capture) = crate::mock_controller::spawn().await;
        let mut client = crate::mock_controller::client(addr).await;

        conclude_pty_session(
            &mut client,
            55,
            "alice",
            &Err(anyhow::anyhow!(
                "InteractiveSession RPC failed: transport error"
            )),
        )
        .await;

        assert_eq!(
            capture.cancel_job_calls(),
            1,
            "with no real outcome ever reported, cancelling is the only safe option"
        );
        assert!(capture.complete_job_calls().is_empty());
    }

    /// `release_srun_allocation`'s own fallback still applies when reached
    /// through the pty path: a rejected `CompleteJob` still cancels the job.
    #[tokio::test]
    async fn conclude_pty_session_falls_back_to_cancel_when_complete_job_is_rejected() {
        let (addr, capture) = crate::mock_controller::spawn().await;
        capture.set_complete_job_error(tonic::Code::FailedPrecondition);
        let mut client = crate::mock_controller::client(addr).await;

        conclude_pty_session(&mut client, 55, "alice", &Ok(0)).await;

        assert_eq!(
            capture.complete_job_calls().len(),
            1,
            "the real exit code must still be offered to CompleteJob first"
        );
        assert_eq!(
            capture.cancel_job_calls(),
            1,
            "a rejected CompleteJob must still fall back to cancelling the job"
        );
    }

    /// The step's supervisor outlives an agent restart, so a stream dropped
    /// mid-session is worth reattaching to instead of reporting as an exit.
    #[tokio::test]
    #[serial(env_injection)]
    async fn interactive_pty_reconnects_after_a_dropped_stream_without_recreating_the_step() {
        let _env = EnvGuard::new();
        let (agent_addr, agent_capture) = crate::mock_agent::spawn().await;
        agent_capture.script_sessions(vec![
            crate::mock_agent::ScriptedSession::Disconnect,
            crate::mock_agent::ScriptedSession::Exit(3),
        ]);
        let (ctrl_addr, ctrl_capture) = crate::mock_controller::spawn().await;
        ctrl_capture.set_create_step_node_addr(agent_addr.to_string());
        let mut client = crate::mock_controller::client(ctrl_addr).await;

        let exit_code = run_interactive_pty(
            &mut client,
            1,
            vec!["bash".into()],
            String::new(),
            "tester",
            None,
            PtySession::Extra,
        )
        .await
        .expect("the dropped stream must be retried, not reported as a failure");

        assert_eq!(
            exit_code, 3,
            "must return the reconnect attempt's exit code"
        );
        assert_eq!(
            agent_capture.session_count(),
            2,
            "a dropped stream must reopen InteractiveSession"
        );
        assert_eq!(
            ctrl_capture.complete_step_calls(),
            vec![(crate::mock_controller::MOCK_STEP_ID, 3)],
            "the step must be created once and completed once, not per attempt"
        );
    }

    /// A permanently dead stream must not retry forever, and the one step it
    /// created must still be reported complete exactly once.
    #[tokio::test]
    #[serial(env_injection)]
    async fn interactive_pty_gives_up_after_all_attempts_are_exhausted() {
        let _env = EnvGuard::new();
        let (agent_addr, agent_capture) = crate::mock_agent::spawn().await;
        agent_capture.script_sessions(
            std::iter::repeat_with(|| crate::mock_agent::ScriptedSession::Disconnect)
                .take(RECONNECT_ATTEMPTS as usize)
                .collect(),
        );
        let (ctrl_addr, ctrl_capture) = crate::mock_controller::spawn().await;
        ctrl_capture.set_create_step_node_addr(agent_addr.to_string());
        let mut client = crate::mock_controller::client(ctrl_addr).await;

        run_interactive_pty(
            &mut client,
            1,
            vec!["bash".into()],
            String::new(),
            "tester",
            None,
            PtySession::Extra,
        )
        .await
        .expect_err("a permanently dead stream must give up, not retry forever");

        assert_eq!(
            agent_capture.session_count(),
            RECONNECT_ATTEMPTS,
            "must stop after the last attempt"
        );
        assert_eq!(
            ctrl_capture.complete_step_calls(),
            vec![(crate::mock_controller::MOCK_STEP_ID, 1)],
            "the one step created must still be reported complete exactly once"
        );
    }

    /// A peer whose socket isn't torn down promptly must not hang the client
    /// forever — the reconnect loop's own bound must fire and retry.
    #[tokio::test]
    #[serial(env_injection)]
    async fn interactive_pty_retries_past_a_hung_reconnect_attempt() {
        let _env = EnvGuard::new();
        TEST_RECONNECT_SETUP_TIMEOUT
            .with(|cell| cell.set(Some(std::time::Duration::from_millis(200))));
        let (agent_addr, agent_capture) = crate::mock_agent::spawn().await;
        agent_capture.script_sessions(vec![
            crate::mock_agent::ScriptedSession::Hang,
            crate::mock_agent::ScriptedSession::Exit(3),
        ]);
        let (ctrl_addr, ctrl_capture) = crate::mock_controller::spawn().await;
        ctrl_capture.set_create_step_node_addr(agent_addr.to_string());
        let mut client = crate::mock_controller::client(ctrl_addr).await;

        let exit_code = run_interactive_pty(
            &mut client,
            1,
            vec!["bash".into()],
            String::new(),
            "tester",
            None,
            PtySession::Extra,
        )
        .await
        .expect("the second attempt must succeed after the first times out");
        TEST_RECONNECT_SETUP_TIMEOUT.with(|cell| cell.set(None));

        assert_eq!(exit_code, 3, "must return the successful retry's exit code");
        assert_eq!(
            agent_capture.session_count(),
            2,
            "a hung attempt must be abandoned and retried, not left open"
        );
    }

    /// The agent reports `AlreadyExists` when its own bridge hasn't yet
    /// noticed a prior attempt's connection died — this must be retried, not
    /// treated as a fatal error.
    #[tokio::test]
    #[serial(env_injection)]
    async fn interactive_pty_retries_past_an_already_exists_status() {
        let _env = EnvGuard::new();
        let (agent_addr, agent_capture) = crate::mock_agent::spawn().await;
        agent_capture.script_sessions(vec![
            crate::mock_agent::ScriptedSession::AlreadyExists,
            crate::mock_agent::ScriptedSession::Exit(3),
        ]);
        let (ctrl_addr, ctrl_capture) = crate::mock_controller::spawn().await;
        ctrl_capture.set_create_step_node_addr(agent_addr.to_string());
        let mut client = crate::mock_controller::client(ctrl_addr).await;

        let exit_code = run_interactive_pty(
            &mut client,
            1,
            vec!["bash".into()],
            String::new(),
            "tester",
            None,
            PtySession::Extra,
        )
        .await
        .expect("the second attempt must succeed after the first reports already_exists");

        assert_eq!(exit_code, 3, "must return the successful retry's exit code");
        assert_eq!(
            agent_capture.session_count(),
            2,
            "an already_exists status must be retried, not treated as fatal"
        );
    }

    /// With no `-n`, the step must ask the controller for one task per node.
    #[tokio::test]
    #[serial(env_injection)]
    async fn dispatch_step_requests_one_task_per_node_by_default() {
        let _env = EnvGuard::new();
        let (addr, capture) = crate::mock_controller::spawn().await;
        let mut client = crate::mock_controller::client(addr).await;

        let result = dispatch_with(&mut client, &["srun", "-N", "3", "hostname"])
            .await
            .expect("dispatch should succeed");

        assert_eq!(capture.create_step_num_tasks(), 3);
        assert_eq!(capture.create_step_num_nodes(), 3);
        assert_eq!(capture.run_step_calls(), 1);
        assert_eq!(
            capture.run_step_step_id(),
            crate::mock_controller::MOCK_STEP_ID,
            "RunStep must carry the step id returned by CreateJobStep"
        );
        assert_eq!(result.exit_code, crate::mock_controller::MOCK_EXIT_CODE);
    }

    /// srun retries a busy share itself, so the controller must not record it
    /// CANCELLED out from under a retry already in flight.
    #[tokio::test]
    #[serial(env_injection)]
    async fn dispatch_step_sets_wait_if_busy() {
        let _env = EnvGuard::new();
        let (addr, capture) = crate::mock_controller::spawn().await;
        let mut client = crate::mock_controller::client(addr).await;

        dispatch_with(&mut client, &["srun", "hostname"])
            .await
            .expect("dispatch should succeed");

        assert!(capture.run_step_wait_if_busy());
    }

    /// Zeroes the busy-share backoff for one test and restores it on drop.
    struct BusyStepDelayGuard;

    impl BusyStepDelayGuard {
        fn zero() -> Self {
            TEST_BUSY_STEP_DELAY.with(|cell| cell.set(Some(std::time::Duration::ZERO)));
            Self
        }
    }

    impl Drop for BusyStepDelayGuard {
        fn drop(&mut self) {
            TEST_BUSY_STEP_DELAY.with(|cell| cell.set(None));
        }
    }

    /// Zeroes the RunStep reconnect backoff for one test and restores it on drop.
    struct RunStepRetryDelayGuard;

    impl RunStepRetryDelayGuard {
        fn zero() -> Self {
            TEST_RUN_STEP_RETRY_BACKOFF.with(|cell| cell.set(Some(std::time::Duration::ZERO)));
            Self
        }
    }

    impl Drop for RunStepRetryDelayGuard {
        fn drop(&mut self) {
            TEST_RUN_STEP_RETRY_BACKOFF.with(|cell| cell.set(None));
        }
    }

    #[test]
    fn busy_step_backoff_doubles_to_ten_seconds() {
        let d: Vec<u64> = (0..6)
            .map(|a| BusyStepWait::base_delay(a).as_secs())
            .collect();
        assert_eq!(d, [1, 2, 4, 8, 10, 10]);
    }

    #[test]
    fn busy_step_jitter_stays_within_a_quarter_of_the_base_schedule() {
        for seed in [1u64, 42, 1_000_003, u64::MAX] {
            let mut w = BusyStepWait::with_seed(7, seed);
            for attempt in 0..6u32 {
                let base = BusyStepWait::base_delay(attempt).as_millis() as i64;
                let quarter = base * 25 / 100;
                let got = w.next_delay().as_millis() as i64;
                assert!(
                    (base - quarter..=base + quarter).contains(&got),
                    "attempt {attempt}: {got}ms outside [{}, {}]ms (base {base}ms)",
                    base - quarter,
                    base + quarter
                );
            }
        }
    }

    #[test]
    fn busy_step_jitter_differs_across_seeds() {
        let mut a = BusyStepWait::with_seed(7, 1);
        let mut b = BusyStepWait::with_seed(7, 2);
        let schedule_a: Vec<_> = (0..6).map(|_| a.next_delay()).collect();
        let schedule_b: Vec<_> = (0..6).map(|_| b.next_delay()).collect();
        assert_ne!(schedule_a, schedule_b);
    }

    #[test]
    fn busy_step_notices_match_slurm_and_are_rate_limited() {
        use std::time::Duration;
        let mut w = BusyStepWait::new(7);
        let t0 = std::time::Instant::now();
        assert_eq!(
            w.notice(t0).as_deref(),
            Some(
                "srun: Job 7 step creation temporarily disabled, retrying (Requested nodes are busy)"
            )
        );
        assert_eq!(w.notice(t0 + Duration::from_secs(59)), None);
        assert_eq!(
            w.notice(t0 + Duration::from_secs(60)).as_deref(),
            Some("srun: Job 7 step creation still disabled, retrying (Requested nodes are busy)")
        );
        assert_eq!(w.notice(t0 + Duration::from_secs(119)), None);
    }

    #[test]
    fn step_created_notice_is_silent_on_the_first_try() {
        let wait = BusyStepWait::new(7);
        assert_eq!(step_created_notice(&wait, 7, 3), None);
    }

    #[test]
    fn step_created_notice_confirms_a_step_that_needed_a_retry() {
        let mut wait = BusyStepWait::new(7);
        wait.next_delay();
        assert_eq!(
            step_created_notice(&wait, 7, 3).as_deref(),
            Some("srun: StepId=7.3 started")
        );
    }

    #[test]
    fn oom_notice_matches_slurm() {
        assert_eq!(
            oom_notice(12, 3),
            "srun: error: Detected an oom_kill event in StepId=12.3. \
             Some of the step tasks have been OOM Killed."
        );
    }

    #[test]
    fn only_a_busy_share_is_waited_on() {
        assert!(is_busy_share(&spur_proto::step_share_busy("busy")));
        assert!(!is_busy_share(&tonic::Status::resource_exhausted(
            "pending job cleanup"
        )));
        for code in [
            tonic::Code::InvalidArgument,
            tonic::Code::FailedPrecondition,
            tonic::Code::Unavailable,
        ] {
            assert!(!is_busy_share(&tonic::Status::new(code, "x")));
        }
    }

    /// A busy share is retried with the same step id until the step is placed.
    #[tokio::test]
    #[serial(env_injection)]
    async fn dispatch_step_waits_out_a_busy_share() {
        let _env = EnvGuard::new();
        let _delay = BusyStepDelayGuard::zero();
        let (addr, capture) = crate::mock_controller::spawn().await;
        capture.push_run_step_busy("Requested nodes are busy");
        let mut client = crate::mock_controller::client(addr).await;

        let result = dispatch_with(&mut client, &["srun", "hostname"])
            .await
            .expect("dispatch should succeed once the share frees");

        assert_eq!(result.exit_code, crate::mock_controller::MOCK_EXIT_CODE);
        assert_eq!(
            capture.run_step_step_ids(),
            vec![crate::mock_controller::MOCK_STEP_ID; 2]
        );
        assert!(capture.cancelled_step_calls().is_empty());
    }

    /// Any `ResourceExhausted` without the controller's busy marker is final:
    /// srun must not retry it, unlike a marked busy share.
    #[tokio::test]
    #[serial(env_injection)]
    async fn dispatch_step_fails_fast_on_an_unmarked_resource_exhausted() {
        let _env = EnvGuard::new();
        let (addr, capture) = crate::mock_controller::spawn().await;
        capture.push_run_step_error(tonic::Code::ResourceExhausted, "pending job cleanup");
        let mut client = crate::mock_controller::client(addr).await;

        let err = dispatch_with(&mut client, &["srun", "hostname"])
            .await
            .expect_err("an unmarked ResourceExhausted must not be retried");

        // Not a `never_launched` code, so it keeps the "RunStep dispatch
        // failed" framing like any other non-refusal status.
        assert!(err.to_string().contains("RunStep dispatch failed"), "{err}");
        assert!(err.to_string().contains("pending job cleanup"), "{err}");
        assert_eq!(capture.run_step_calls(), 1);
        // Unlike a marked refusal, an unmarked ResourceExhausted is already recorded
        // FAILED server-side, so srun must not also abandon the step.
        assert!(capture.cancelled_step_calls().is_empty());
    }

    /// A non-busy refusal is shown as-is, not retried, and still abandons the
    /// step (a no-op server-side if the controller already closed it).
    #[tokio::test]
    #[serial(env_injection)]
    async fn dispatch_step_reports_a_refusal_verbatim_without_retrying() {
        let _env = EnvGuard::new();
        let (addr, capture) = crate::mock_controller::spawn().await;
        capture.push_run_step_error(
            tonic::Code::InvalidArgument,
            "--mem-per-gpu requires a GPU request",
        );
        let mut client = crate::mock_controller::client(addr).await;

        let err = dispatch_with(&mut client, &["srun", "hostname"])
            .await
            .expect_err("a refused step must fail");

        assert_eq!(err.to_string(), "--mem-per-gpu requires a GPU request");
        assert_eq!(capture.run_step_calls(), 1);
        assert_eq!(
            capture.cancelled_step_calls(),
            vec![crate::mock_controller::MOCK_STEP_ID]
        );
    }

    /// A lost controller connection may have left the step running on the
    /// agents; abandoning it (CANCELLED) would overwrite a real outcome, so a
    /// transport failure must fail without that side effect.
    #[tokio::test]
    #[serial(env_injection)]
    async fn dispatch_step_does_not_abandon_after_a_transport_failure() {
        let _env = EnvGuard::new();
        let _delay = RunStepRetryDelayGuard::zero();
        let (addr, capture) = crate::mock_controller::spawn().await;
        for _ in 0..30 {
            capture.push_run_step_error(tonic::Code::Unavailable, "controller unreachable");
        }
        let mut client = crate::mock_controller::client(addr).await;
        // The retry loop reconnects against this address past the first
        // attempt; without it a reconnect would fall through to the real
        // default controller address instead of the mock.
        std::env::set_var("SPUR_CONTROLLER_ADDR", format!("http://{addr}"));

        let err = dispatch_with(&mut client, &["srun", "hostname"])
            .await
            .expect_err("a transport failure must still fail once retries are exhausted");

        // A transport failure is not a refusal: it keeps the "RunStep dispatch
        // failed" framing (and the gRPC code) instead of the bare message a
        // clean refusal gets.
        assert!(
            err.to_string().starts_with("RunStep dispatch failed:"),
            "got: {err}"
        );
        assert!(err.to_string().contains("controller unreachable"));
        assert!(capture.cancelled_step_calls().is_empty());
    }

    // Registration is synchronous, so the real signal can be raised right
    // after `install()` returns with no window where the default disposition
    // (process termination) could still apply. Serialized against its SIGHUP
    // twin: both raise a real, process-wide signal, which every listener for
    // that signal kind in the process observes, not just the raising test's.
    #[tokio::test]
    #[serial(terminating_signals)]
    async fn terminating_signals_reports_sigterm() {
        let mut signals = TerminatingSignals::install().expect("install signal handlers");
        nix::sys::signal::raise(nix::sys::signal::Signal::SIGTERM).expect("raise SIGTERM");
        assert_eq!(signals.wait().await, 15);
    }

    #[tokio::test]
    #[serial(terminating_signals)]
    async fn terminating_signals_reports_sighup() {
        let mut signals = TerminatingSignals::install().expect("install signal handlers");
        nix::sys::signal::raise(nix::sys::signal::Signal::SIGHUP).expect("raise SIGHUP");
        assert_eq!(signals.wait().await, 1);
    }

    /// A step left runnable by a busy refusal is closed when srun gives up on it.
    #[tokio::test]
    #[serial(env_injection)]
    async fn dispatch_step_cancels_a_step_it_abandons_after_waiting() {
        let _env = EnvGuard::new();
        let _delay = BusyStepDelayGuard::zero();
        let (addr, capture) = crate::mock_controller::spawn().await;
        capture.push_run_step_busy("Requested nodes are busy");
        capture.push_run_step_error(tonic::Code::FailedPrecondition, "job 1 is not running");
        let mut client = crate::mock_controller::client(addr).await;

        let err = dispatch_with(&mut client, &["srun", "hostname"])
            .await
            .expect_err("the second refusal must fail");

        assert_eq!(err.to_string(), "job 1 is not running");
        assert_eq!(capture.run_step_calls(), 2);
        assert_eq!(
            capture.cancelled_step_calls(),
            vec![crate::mock_controller::MOCK_STEP_ID]
        );
    }

    /// `waiting_step` must stay set across the abandon RPC itself, not just
    /// up to the point it is sent — otherwise a signal racing the abandon
    /// call sees `waiting_step == 0` and skips its own abandon, since the
    /// in-flight one was cancelled along with the dropped dispatch future.
    #[tokio::test]
    #[serial(env_injection)]
    async fn waiting_step_stays_set_through_the_never_launched_abandon_call() {
        let _env = EnvGuard::new();
        let _delay = BusyStepDelayGuard::zero();
        let (addr, capture) = crate::mock_controller::spawn().await;
        capture.push_run_step_busy("Requested nodes are busy");
        capture.push_run_step_error(tonic::Code::FailedPrecondition, "job 1 is not running");
        let gate = capture.gate_next_complete_job_step();
        let mut client = crate::mock_controller::client(addr).await;

        let matches = SrunArgs::command()
            .try_get_matches_from(["srun", "hostname"])
            .expect("parse failed");
        let mut args = SrunArgs::from_arg_matches(&matches).expect("parse failed");
        resolve_srun_env(&matches, &mut args).expect("resolve failed");
        let io = empty_io();
        let params = StepDispatchParams {
            args: &args,
            explicit_num_nodes: was_cli_set(&matches, "nodes").then_some(args.nodes),
            requested_nodelist: args.nodelist.as_deref(),
            work_dir: "/tmp",
            io: &io,
            mpi: spur_core::mpi::MPI_NONE,
            user: "tester",
            resources: None,
            waiting_step: AtomicU64::new(NO_WAITING_STEP),
        };

        let check_in_flight = async {
            gate.wait_entered().await;
            assert_ne!(
                params.waiting_step.load(Ordering::SeqCst),
                NO_WAITING_STEP,
                "waiting_step must stay set while the abandon RunStep's \
                 CompleteJobStep call is in flight"
            );
            gate.release();
        };

        let (result, _) = tokio::join!(dispatch_step(&mut client, 1, &params), check_in_flight);
        result.expect_err("the second refusal must still fail");
        assert_eq!(params.waiting_step.load(Ordering::SeqCst), NO_WAITING_STEP);
    }

    /// A retry RunStep launched after a busy refusal must still find
    /// `waiting_step` set while it is in flight, not just during the backoff
    /// sleep before it — otherwise a Ctrl-C landing mid-RPC leaves the step
    /// running forever instead of being closed.
    #[tokio::test]
    #[serial(env_injection)]
    async fn waiting_step_stays_set_across_an_in_flight_retry() {
        let _env = EnvGuard::new();
        let _delay = BusyStepDelayGuard::zero();
        let (addr, capture) = crate::mock_controller::spawn().await;
        capture.push_run_step_busy("Requested nodes are busy");
        let gate = capture.gate_next_run_step();
        let mut client = crate::mock_controller::client(addr).await;

        let matches = SrunArgs::command()
            .try_get_matches_from(["srun", "hostname"])
            .expect("parse failed");
        let mut args = SrunArgs::from_arg_matches(&matches).expect("parse failed");
        resolve_srun_env(&matches, &mut args).expect("resolve failed");
        let io = empty_io();
        let params = StepDispatchParams {
            args: &args,
            explicit_num_nodes: was_cli_set(&matches, "nodes").then_some(args.nodes),
            requested_nodelist: args.nodelist.as_deref(),
            work_dir: "/tmp",
            io: &io,
            mpi: spur_core::mpi::MPI_NONE,
            user: "tester",
            resources: None,
            waiting_step: AtomicU64::new(NO_WAITING_STEP),
        };

        let check_in_flight = async {
            gate.wait_entered().await;
            assert_ne!(
                params.waiting_step.load(Ordering::SeqCst),
                NO_WAITING_STEP,
                "waiting_step must stay set while the retry RunStep is in flight"
            );
            gate.release();
        };

        let (result, _) = tokio::join!(dispatch_step(&mut client, 1, &params), check_in_flight);
        let result = result.expect("dispatch should succeed once the retry completes");

        assert_eq!(result.exit_code, crate::mock_controller::MOCK_EXIT_CODE);
        assert_eq!(params.waiting_step.load(Ordering::SeqCst), NO_WAITING_STEP);
    }

    #[tokio::test]
    #[serial(env_injection)]
    async fn dispatch_step_explicit_ntasks_overrides_node_default() {
        let _env = EnvGuard::new();
        let (addr, capture) = crate::mock_controller::spawn().await;
        let mut client = crate::mock_controller::client(addr).await;

        dispatch_with(&mut client, &["srun", "-N", "3", "-n", "2", "hostname"])
            .await
            .expect("dispatch should succeed");

        assert_eq!(capture.create_step_num_tasks(), 2);
        assert_eq!(capture.create_step_num_nodes(), 3);
    }

    #[tokio::test]
    #[serial(env_injection)]
    async fn dispatch_step_forwards_nodelist() {
        let _env = EnvGuard::new();
        let (addr, capture) = crate::mock_controller::spawn().await;
        let mut client = crate::mock_controller::client(addr).await;

        dispatch_with(
            &mut client,
            &["srun", "-w", "node[002-003]", "-n", "2", "hostname"],
        )
        .await
        .expect("dispatch should succeed");

        assert_eq!(capture.create_step_num_nodes(), 0);
        assert_eq!(capture.create_step_nodelist(), "node[002-003]");
    }

    #[tokio::test]
    #[serial(env_injection)]
    async fn dispatch_step_typed_nodes_keep_inherited_ntasks() {
        let env = EnvGuard::new();
        env.set("SLURM_NTASKS", "4");
        let (addr, capture) = crate::mock_controller::spawn().await;
        let mut client = crate::mock_controller::client(addr).await;

        dispatch_with(&mut client, &["srun", "-N", "1", "hostname"])
            .await
            .expect("dispatch should succeed");

        assert_eq!(capture.create_step_num_tasks(), 4);
        assert_eq!(capture.create_step_num_nodes(), 1);
    }

    /// The per-node default feeds cpu-bind validation, so a `map_cpu` list
    /// shorter than the node count is rejected before the step is run.
    #[tokio::test]
    #[serial(env_injection)]
    async fn dispatch_step_rejects_map_cpu_bind_shorter_than_default_ntasks() {
        let _env = EnvGuard::new();
        let (addr, capture) = crate::mock_controller::spawn().await;
        let mut client = crate::mock_controller::client(addr).await;

        let err = dispatch_with(
            &mut client,
            &["srun", "-N", "4", "--cpu-bind", "map_cpu:0,1", "hostname"],
        )
        .await
        .expect_err("two CPUs cannot cover four tasks");

        let msg = format!("{err:#}");
        assert!(
            msg.contains("map_cpu lists 2 CPU(s) but the step requires 4 task(s)"),
            "expected a cpu-bind arity error, got: {msg}"
        );
        assert_eq!(capture.create_step_num_tasks(), 4);
        assert_eq!(
            capture.run_step_calls(),
            0,
            "dispatch must bail before running the step"
        );
    }

    #[tokio::test]
    #[serial(env_injection)]
    async fn dispatch_step_surfaces_create_job_step_failure() {
        let _env = EnvGuard::new();
        let addr = crate::mock_controller::unreachable_addr().await;
        let mut client = crate::mock_controller::lazy_client(addr);

        let err = dispatch_with(&mut client, &["srun", "-N", "2", "hostname"])
            .await
            .expect_err("no server is listening");

        let msg = format!("{err:#}");
        assert!(
            msg.contains("failed to create job step"),
            "expected a CreateJobStep failure, got: {msg}"
        );
    }

    #[test]
    fn dispatch_step_keeps_diagnostics_separate_from_workload_output() {
        for mode in ["streamed", "buffered", "redirected"] {
            let dir = tempfile::TempDir::new().unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "srun::tests::dispatch_step_output_fixture",
                    "--ignored",
                    "--nocapture",
                ])
                .env_clear()
                .envs(std::env::var_os("LLVM_PROFILE_FILE").map(|path| ("LLVM_PROFILE_FILE", path)))
                .env("SPUR_AUTH_PLUGIN", "jwt")
                .env("SPUR_AUTH_TOKEN", "fixture-token")
                .env("SPUR_TEST_STEP_OUTPUT_MODE", mode)
                .current_dir(dir.path())
                .output()
                .unwrap();
            let stdout = String::from_utf8(output.stdout).unwrap();
            let stderr = String::from_utf8(output.stderr).unwrap();
            assert!(output.status.success(), "{mode}: {stdout}\n{stderr}");
            assert_eq!(
                stderr
                    .matches("srun: output from n1 is no longer available\n")
                    .count(),
                1,
                "{mode}: {stderr}"
            );
            assert!(!stdout.contains("no longer available"), "{mode}: {stdout}");
            let copies = usize::from(mode != "redirected");
            assert_eq!(
                stdout.matches("workload output\n").count(),
                copies,
                "{mode}: {stdout}"
            );
            assert_eq!(
                stderr.matches("workload output\n").count(),
                copies,
                "{mode}: {stderr}"
            );
        }
    }

    #[tokio::test]
    #[ignore = "subprocess fixture captures real dispatch and live-stream output"]
    async fn dispatch_step_output_fixture() {
        use crate::mock_agent::ScriptedStream;

        let mode = std::env::var("SPUR_TEST_STEP_OUTPUT_MODE").unwrap();
        let (agent_addr, agent_capture) = crate::mock_agent::spawn().await;
        agent_capture.script(vec![
            ScriptedStream {
                data: b"workload output\n".to_vec(),
                then_eof: true,
            },
            ScriptedStream {
                data: b"workload output\n".to_vec(),
                then_eof: true,
            },
        ]);
        let (addr, capture) = crate::mock_controller::spawn().await;
        capture.set_get_job_sequence(vec![spur_proto::JobInfo {
            nodelist: if mode == "streamed" {
                "127.0.0.1"
            } else {
                "n[1-2]"
            }
            .into(),
            ..Default::default()
        }]);
        capture.set_get_node_response(spur_proto::NodeInfo {
            agent_port: agent_addr.port().into(),
            ..Default::default()
        });
        capture.set_run_step_response(spur_proto::RunStepResponse {
            exit_code: 7,
            stdout: "workload output\n".into(),
            stderr: "workload output\n".into(),
            warnings: vec!["output from n1 is no longer available".into()],
            ..Default::default()
        });
        let mut client = crate::mock_controller::client(addr).await;
        let args = SrunArgs::try_parse_from(["srun", "true"]).unwrap();
        let mut io = empty_io();
        let dir = tempfile::TempDir::new().unwrap();
        if mode == "redirected" {
            io.stdout = dir.path().join("stdout").to_str().unwrap().into();
            io.stderr = dir.path().join("stderr").to_str().unwrap().into();
        }
        let params = StepDispatchParams {
            args: &args,
            explicit_num_nodes: None,
            requested_nodelist: None,
            work_dir: dir.path().to_str().unwrap(),
            io: &io,
            mpi: spur_core::mpi::MPI_NONE,
            user: "tester",
            resources: None,
            waiting_step: AtomicU64::new(NO_WAITING_STEP),
        };

        let result = dispatch_step(&mut client, 1, &params).await.unwrap();

        assert_eq!(result.exit_code, 7);
        assert_eq!(capture.run_step_calls(), 1);
        assert_eq!(
            agent_capture.start_offsets(),
            if mode == "streamed" {
                vec![0, 0]
            } else {
                vec![]
            }
        );
        if mode == "redirected" {
            assert_eq!(
                std::fs::read_to_string(&io.stdout).unwrap(),
                "workload output\n"
            );
            assert_eq!(
                std::fs::read_to_string(&io.stderr).unwrap(),
                "workload output\n"
            );
        }
    }

    #[tokio::test]
    async fn jobid_without_overlap_is_rejected() {
        let result = main_with_args(vec![
            "srun".into(),
            "--jobid".into(),
            "42".into(),
            "hostname".into(),
        ])
        .await;
        assert!(result.is_err());
        let msg = format!("{}", result.unwrap_err());
        assert!(
            msg.contains("--overlap"),
            "expected --overlap requirement, got: {msg}"
        );
    }

    #[tokio::test]
    async fn jobid_with_external_launcher_skips_overlap_check() {
        let result = main_with_args(vec![
            "srun".into(),
            "--jobid=42".into(),
            "--external-launcher".into(),
            "-N1".into(),
            "prted".into(),
        ])
        .await;
        assert!(result.is_err());
        let msg = format!("{}", result.unwrap_err());
        assert!(
            !msg.contains("--overlap"),
            "--external-launcher should bypass the --overlap check, got: {msg}"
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
            "srun".into(),
            "--controller".into(),
            format!("http://{addr}"),
            "--gpus".into(),
            "1".into(),
            "--cpus-per-gpu".into(),
            "4".into(),
            "true".into(),
        ])
        .await
        .expect_err("an old controller must refuse --cpus-per-gpu");
        assert!(
            err.to_string().contains("does not support --cpus-per-gpu"),
            "got: {err}"
        );
        assert_eq!(capture.submit_job_calls(), 0);
        assert_eq!(capture.create_step_calls(), 0);
    }

    /// --container-readonly is a no-op in the runtime today, so it is refused at
    /// submission rather than silently ignored.
    #[tokio::test]
    async fn container_readonly_is_rejected() {
        let result = main_with_args(vec![
            "srun".into(),
            "--container-image=img.sqsh".into(),
            "--container-readonly".into(),
            "hostname".into(),
        ])
        .await;
        assert!(result.is_err());
        let msg = format!("{}", result.unwrap_err());
        assert!(
            msg.contains("--container-readonly") && msg.contains("not yet implemented"),
            "expected a not-yet-implemented rejection, got: {msg}"
        );
    }

    /// The controller reports `nodelist` as a compressed hostlist, so streaming
    /// has to expand it. Splitting `node[001-002]` on commas yields the whole
    /// bracket literal, which is not a host, and the stream then goes nowhere.
    #[tokio::test]
    async fn try_stream_output_asks_the_controller_for_an_expanded_hostname() {
        let (addr, capture) = crate::mock_controller::spawn().await;
        let mut client = crate::mock_controller::client(addr).await;

        let streamed = try_stream_output(&mut client, "node[001-002]", 42, "tester").await;

        assert!(
            !streamed,
            "the mock reports every node missing, so streaming is unavailable"
        );
        assert_eq!(capture.get_node_requests(), vec!["node001".to_string()]);
    }

    /// A supervised step survives a restart of the agent that launched it, so
    /// srun's live tail loses its stream mid-step and has to reconnect. It must
    /// resume at the byte offset it already printed: reconnecting at 0 reprints
    /// the step's early output, and failing the tail outright makes the caller
    /// reprint the whole spool from the buffered RunStep response.
    #[tokio::test]
    async fn step_tail_resumes_at_the_printed_offset_after_the_agent_restarts() {
        use crate::mock_agent::ScriptedStream;
        let (addr, capture) = crate::mock_agent::spawn().await;
        capture.script(vec![
            ScriptedStream {
                data: b"numbered-step-start\n".to_vec(),
                then_eof: false,
            },
            ScriptedStream {
                data: b"numbered-step-end\n".to_vec(),
                then_eof: true,
            },
        ]);

        let tailed = tail_step_stream(&format!("http://{addr}"), 42, 1, "tester", false).await;

        assert!(
            tailed,
            "a tail that resumed to a clean eof must suppress the buffered fallback"
        );
        assert_eq!(
            capture.start_offsets(),
            vec![0, "numbered-step-start\n".len() as u64],
            "the reconnect must resume past what was already printed"
        );
    }

    #[test]
    fn jobid_with_pty_parses_and_routes_to_interactive() {
        let args = SrunArgs::try_parse_from(["srun", "--jobid=42", "--overlap", "--pty", "bash"])
            .expect("parse");
        assert_eq!(args.jobid, Some(42));
        assert!(args.pty);
        assert!(args.overlap);
        assert!(!args.external_launcher);
    }

    #[test]
    fn jobid_without_external_launcher_stays_on_pty_path() {
        let args =
            SrunArgs::try_parse_from(["srun", "--jobid=42", "--overlap", "bash", "-c", "hostname"])
                .expect("parse");
        assert_eq!(args.jobid, Some(42));
        assert!(!args.external_launcher);
        // Without --external-launcher, --jobid routes to the PTY/interactive
        // path regardless of whether a command is present.
    }

    #[test]
    fn jobid_with_external_launcher_routes_to_step_dispatch() {
        let args = SrunArgs::try_parse_from([
            "srun",
            "--jobid=42",
            "--external-launcher",
            "--no-kill",
            "-N",
            "2",
            "prted",
            "--arg",
        ])
        .expect("parse");
        assert_eq!(args.jobid, Some(42));
        assert!(args.external_launcher);
        assert!(args.no_kill);
        assert_eq!(args.nodes, 2);
        assert_eq!(step_dispatch_kind(&args), StepDispatchKind::Buffered);
    }

    #[test]
    fn kill_on_bad_exit_accepts_equals_form() {
        let args =
            SrunArgs::try_parse_from(["srun", "--kill-on-bad-exit=0", "hostname"]).expect("parse");
        assert_eq!(args.kill_on_bad_exit.as_deref(), Some("0"));
    }

    #[test]
    fn kill_on_bad_exit_accepts_bare_flag() {
        let args = SrunArgs::try_parse_from(["srun", "--kill-on-bad-exit", "--", "hostname"])
            .expect("parse");
        assert_eq!(args.kill_on_bad_exit.as_deref(), Some("1"));
    }

    #[test]
    fn distribution_short_and_long() {
        let short =
            SrunArgs::try_parse_from(["srun", "-m", "arbitrary", "hostname"]).expect("parse");
        assert_eq!(short.distribution.as_deref(), Some("arbitrary"));
        let long =
            SrunArgs::try_parse_from(["srun", "--distribution=block", "hostname"]).expect("parse");
        assert_eq!(long.distribution.as_deref(), Some("block"));
    }
}
