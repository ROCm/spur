// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The environment variables sbatch, salloc and srun read for their options.

use anyhow::Result;

use crate::env_defaults::{
    apply_csv, apply_flag, apply_num, apply_num_opt_nonzero, apply_parsed_opt, apply_str,
    apply_string, env_first,
};
use crate::job_opts::{
    AllocWaitOpts, ContainerOpts, JobOpts, PlacementOpts, ProcessOpts, ResourceOpts, CPU_CONFLICT,
};
use crate::opt_source::{Source, Sources};

type Names = &'static [&'static str];

/// The variables one command reads for each option, strongest first. A command that reads none for
/// an option, or does not have it, says so with an empty list: a new row makes every command decide.
pub(crate) struct InputNames {
    pub(crate) job_name: Names,
    pub(crate) partition: Names,
    pub(crate) account: Names,
    pub(crate) qos: Names,
    pub(crate) reservation: Names,
    pub(crate) time: Names,
    pub(crate) nodelist: Names,
    pub(crate) exclude: Names,
    pub(crate) constraint: Names,
    /// The count and the wait of `--switches`, which `switches::resolve` puts together.
    pub(crate) req_switch: Names,
    pub(crate) wait4switch: Names,
    pub(crate) nodes: Names,
    pub(crate) ntasks: Names,
    pub(crate) ntasks_per_node: Names,
    pub(crate) cpus_per_task: Names,
    pub(crate) mem: Names,
    pub(crate) mem_per_cpu: Names,
    pub(crate) cpus_per_gpu: Names,
    pub(crate) mem_per_gpu: Names,
    /// What to say when the environment sets `-c` and `--cpus-per-gpu`, or two memory forms.
    pub(crate) cpu_conflict: &'static str,
    pub(crate) mem_conflict: &'static str,
    pub(crate) gpu_conflict: &'static str,
    pub(crate) gres: Names,
    pub(crate) gpus: Names,
    pub(crate) gpus_per_node: Names,
    pub(crate) gpus_per_task: Names,
    pub(crate) exclusive: Names,
    pub(crate) immediate: Names,
    pub(crate) chdir: Names,
    pub(crate) output: Names,
    pub(crate) error: Names,
    pub(crate) export: Names,
    pub(crate) container_image: Names,
    pub(crate) array: Names,
    pub(crate) distribution: Names,
    pub(crate) no_requeue: Names,
    pub(crate) open_mode: Names,
    pub(crate) requeue: Names,
    pub(crate) script_placement: Names,
    pub(crate) spread_job: Names,
    pub(crate) wait: Names,
    pub(crate) mpi: Names,
    pub(crate) cpu_bind: Names,
    pub(crate) gpu_bind: Names,
    pub(crate) label: Names,
    pub(crate) input: Names,
    pub(crate) overlap: Names,
    pub(crate) prolog: Names,
    pub(crate) epilog: Names,
}

pub(crate) const SBATCH: InputNames = InputNames {
    job_name: &["SBATCH_JOB_NAME"],
    partition: &["SPUR_PARTITION", "SBATCH_PARTITION"],
    account: &["SPUR_ACCOUNT", "SBATCH_ACCOUNT"],
    qos: &["SPUR_QOS", "SBATCH_QOS"],
    reservation: &["SPUR_RESERVATION", "SBATCH_RESERVATION"],
    time: &["SPUR_TIMELIMIT", "SBATCH_TIMELIMIT"],
    nodelist: &["SBATCH_NODELIST"],
    exclude: &["SPUR_EXCLUDE", "SBATCH_EXCLUDE"],
    constraint: &["SPUR_CONSTRAINT", "SBATCH_CONSTRAINT"],
    req_switch: &["SPUR_REQ_SWITCH", "SBATCH_REQ_SWITCH"],
    wait4switch: &["SPUR_WAIT4SWITCH", "SBATCH_WAIT4SWITCH"],
    nodes: &[],
    ntasks: &[],
    ntasks_per_node: &[],
    cpus_per_task: &[],
    mem: &["SPUR_MEM_PER_NODE", "SBATCH_MEM", "SBATCH_MEM_PER_NODE"],
    mem_per_cpu: &["SPUR_MEM_PER_CPU", "SBATCH_MEM_PER_CPU"],
    cpus_per_gpu: &["SBATCH_CPUS_PER_GPU"],
    mem_per_gpu: &["SBATCH_MEM_PER_GPU"],
    // `-c` has no variable here, so this one is never said.
    cpu_conflict: CPU_CONFLICT,
    mem_conflict: "SBATCH_MEM_PER_CPU, SBATCH_MEM_PER_GPU, and SBATCH_MEM_PER_NODE (or \
                   SBATCH_MEM) are mutually exclusive",
    gpu_conflict:
        "SBATCH_GPUS, SBATCH_GPUS_PER_NODE, SBATCH_GPUS_PER_TASK, and GPUs in SBATCH_GRES are \
                   mutually exclusive",
    gres: &["SPUR_GRES", "SBATCH_GRES"],
    gpus: &["SPUR_GPUS", "SBATCH_GPUS"],
    gpus_per_node: &["SPUR_GPUS_PER_NODE", "SBATCH_GPUS_PER_NODE"],
    gpus_per_task: &["SPUR_GPUS_PER_TASK", "SBATCH_GPUS_PER_TASK"],
    exclusive: &["SPUR_EXCLUSIVE", "SBATCH_EXCLUSIVE"],
    immediate: &[],
    chdir: &[],
    output: &["SPUR_OUTPUT", "SBATCH_OUTPUT"],
    error: &["SPUR_ERROR", "SBATCH_ERROR"],
    export: &["SPUR_EXPORT", "SBATCH_EXPORT"],
    container_image: &["SPUR_CONTAINER", "SBATCH_CONTAINER"],
    array: &["SBATCH_ARRAY_INX"],
    distribution: &["SPUR_DISTRIBUTION", "SBATCH_DISTRIBUTION"],
    no_requeue: &["SBATCH_NO_REQUEUE"],
    open_mode: &["SBATCH_OPEN_MODE"],
    requeue: &["SBATCH_REQUEUE"],
    script_placement: &["SPUR_SCRIPT_PLACEMENT", "SBATCH_SCRIPT_PLACEMENT"],
    spread_job: &["SBATCH_SPREAD_JOB"],
    wait: &["SBATCH_WAIT"],
    mpi: &[],
    cpu_bind: &[],
    gpu_bind: &[],
    label: &[],
    input: &[],
    overlap: &[],
    prolog: &[],
    epilog: &[],
};

pub(crate) const SALLOC: InputNames = InputNames {
    job_name: &[],
    partition: &["SPUR_PARTITION", "SALLOC_PARTITION"],
    account: &["SPUR_ACCOUNT", "SALLOC_ACCOUNT"],
    qos: &["SPUR_QOS", "SALLOC_QOS"],
    reservation: &["SPUR_RESERVATION", "SALLOC_RESERVATION"],
    time: &["SPUR_TIMELIMIT", "SALLOC_TIMELIMIT"],
    nodelist: &[],
    exclude: &[],
    constraint: &["SPUR_CONSTRAINT", "SALLOC_CONSTRAINT"],
    req_switch: &["SPUR_REQ_SWITCH", "SALLOC_REQ_SWITCH"],
    wait4switch: &["SPUR_WAIT4SWITCH", "SALLOC_WAIT4SWITCH"],
    nodes: &[],
    ntasks: &[],
    ntasks_per_node: &[],
    cpus_per_task: &[],
    mem: &["SPUR_MEM_PER_NODE", "SALLOC_MEM_PER_NODE"],
    mem_per_cpu: &["SPUR_MEM_PER_CPU", "SALLOC_MEM_PER_CPU"],
    cpus_per_gpu: &["SALLOC_CPUS_PER_GPU"],
    mem_per_gpu: &["SALLOC_MEM_PER_GPU"],
    cpu_conflict: CPU_CONFLICT,
    mem_conflict: "SALLOC_MEM_PER_CPU, SALLOC_MEM_PER_GPU, and SALLOC_MEM_PER_NODE are mutually \
                   exclusive",
    gpu_conflict:
        "SALLOC_GPUS, SALLOC_GPUS_PER_NODE, SALLOC_GPUS_PER_TASK, and GPUs in SALLOC_GRES are \
                   mutually exclusive",
    gres: &["SPUR_GRES", "SALLOC_GRES"],
    gpus: &["SPUR_GPUS", "SALLOC_GPUS"],
    gpus_per_node: &["SPUR_GPUS_PER_NODE", "SALLOC_GPUS_PER_NODE"],
    gpus_per_task: &["SPUR_GPUS_PER_TASK", "SALLOC_GPUS_PER_TASK"],
    exclusive: &["SPUR_EXCLUSIVE", "SALLOC_EXCLUSIVE"],
    immediate: &["SPUR_IMMEDIATE", "SALLOC_IMMEDIATE"],
    chdir: &[],
    output: &[],
    error: &[],
    export: &[],
    container_image: &[],
    array: &[],
    distribution: &[],
    no_requeue: &[],
    open_mode: &[],
    requeue: &[],
    script_placement: &[],
    spread_job: &[],
    wait: &[],
    mpi: &[],
    cpu_bind: &[],
    gpu_bind: &[],
    label: &[],
    input: &[],
    overlap: &[],
    prolog: &[],
    epilog: &[],
};

/// Unlike the other two, srun reads what an allocation exports, so that a step takes its job's
/// shape. Hence `SLURM_*`, with `SRUN_*` for what is srun's alone.
pub(crate) const SRUN: InputNames = InputNames {
    job_name: &["SPUR_JOB_NAME", "SLURM_JOB_NAME"],
    partition: &[
        "SPUR_PARTITION",
        "SPUR_JOB_PARTITION",
        "SLURM_PARTITION",
        "SLURM_JOB_PARTITION",
    ],
    account: &[
        "SPUR_ACCOUNT",
        "SPUR_JOB_ACCOUNT",
        "SLURM_ACCOUNT",
        "SLURM_JOB_ACCOUNT",
    ],
    qos: &["SPUR_QOS", "SPUR_JOB_QOS", "SLURM_QOS", "SLURM_JOB_QOS"],
    reservation: &["SPUR_RESERVATION", "SLURM_RESERVATION"],
    time: &["SPUR_TIMELIMIT", "SLURM_TIMELIMIT"],
    nodelist: &[],
    exclude: &[],
    constraint: &["SPUR_CONSTRAINT", "SLURM_CONSTRAINT"],
    req_switch: &["SPUR_REQ_SWITCH", "SLURM_REQ_SWITCH"],
    wait4switch: &["SPUR_WAIT4SWITCH", "SLURM_WAIT4SWITCH"],
    nodes: &[
        "SPUR_NNODES",
        "SPUR_JOB_NUM_NODES",
        "SLURM_NNODES",
        "SLURM_JOB_NUM_NODES",
    ],
    ntasks: &["SPUR_NTASKS", "SPUR_NPROCS", "SLURM_NTASKS", "SLURM_NPROCS"],
    ntasks_per_node: &["SPUR_NTASKS_PER_NODE", "SLURM_NTASKS_PER_NODE"],
    cpus_per_task: &["SPUR_CPUS_PER_TASK", "SLURM_CPUS_PER_TASK"],
    mem: &["SPUR_MEM_PER_NODE", "SLURM_MEM_PER_NODE"],
    mem_per_cpu: &["SPUR_MEM_PER_CPU", "SLURM_MEM_PER_CPU"],
    cpus_per_gpu: &["SPUR_CPUS_PER_GPU", "SLURM_CPUS_PER_GPU"],
    mem_per_gpu: &["SPUR_MEM_PER_GPU", "SLURM_MEM_PER_GPU"],
    cpu_conflict: "SLURM_CPUS_PER_TASK and SLURM_CPUS_PER_GPU are mutually exclusive",
    // Slurm's own wording (`src/common/slurm_opt.c`).
    mem_conflict: "SLURM_MEM_PER_CPU, SLURM_MEM_PER_GPU, and SLURM_MEM_PER_NODE are mutually \
                   exclusive",
    gpu_conflict:
        "SLURM_GPUS, SLURM_GPUS_PER_NODE, SLURM_GPUS_PER_TASK, and GPUs in SLURM_GRES are \
                   mutually exclusive",
    gres: &["SPUR_GRES", "SLURM_GRES"],
    gpus: &["SPUR_GPUS", "SLURM_GPUS"],
    gpus_per_node: &["SPUR_GPUS_PER_NODE", "SLURM_GPUS_PER_NODE"],
    gpus_per_task: &["SPUR_GPUS_PER_TASK", "SLURM_GPUS_PER_TASK"],
    exclusive: &["SPUR_EXCLUSIVE", "SLURM_EXCLUSIVE"],
    immediate: &["SPUR_IMMEDIATE", "SLURM_IMMEDIATE"],
    chdir: &[
        "SPUR_REMOTE_CWD",
        "SPUR_WORKING_DIR",
        "SLURM_REMOTE_CWD",
        "SLURM_WORKING_DIR",
    ],
    output: &["SPUR_OUTPUT", "SRUN_OUTPUT"],
    error: &["SPUR_ERROR", "SRUN_ERROR"],
    // sbatch puts SLURM_EXPORT_ENV into its job, so nested steps inherit its mode. SRUN_EXPORT_ENV
    // is Slurm's srun-only override of it.
    export: &["SPUR_EXPORT_ENV", "SRUN_EXPORT_ENV", "SLURM_EXPORT_ENV"],
    container_image: &["SPUR_CONTAINER", "SRUN_CONTAINER"],
    array: &[],
    distribution: &[],
    no_requeue: &[],
    open_mode: &[],
    requeue: &[],
    script_placement: &[],
    spread_job: &[],
    wait: &[],
    mpi: &["SPUR_MPI_TYPE", "SLURM_MPI_TYPE"],
    cpu_bind: &["SPUR_CPU_BIND", "SLURM_CPU_BIND"],
    gpu_bind: &["SPUR_GPU_BIND", "SLURM_GPU_BIND"],
    label: &["SPUR_LABELIO", "SLURM_LABELIO"],
    input: &["SPUR_INPUT", "SRUN_INPUT"],
    overlap: &["SPUR_OVERLAP", "SLURM_OVERLAP"],
    prolog: &["SPUR_PROLOG", "SLURM_PROLOG"],
    epilog: &["SPUR_EPILOG", "SLURM_EPILOG"],
};

/// Sets the options all three commands share from their variables, unless they were typed.
pub(crate) fn apply(
    names: &InputNames,
    sources: &mut Sources,
    job: &mut JobOpts,
    placement: &mut PlacementOpts,
    resources: &mut ResourceOpts,
) -> Result<()> {
    apply_str(sources, "job_name", names.job_name, &mut job.job_name);
    apply_str(sources, "partition", names.partition, &mut job.partition);
    apply_str(sources, "account", names.account, &mut job.account);
    apply_str(sources, "qos", names.qos, &mut job.qos);
    apply_str(
        sources,
        "reservation",
        names.reservation,
        &mut job.reservation,
    );
    apply_str(sources, "time", names.time, &mut job.time);

    apply_nodelist(names, sources, placement);
    apply_str(sources, "exclude", names.exclude, &mut placement.exclude);
    apply_str(
        sources,
        "constraint",
        names.constraint,
        &mut placement.constraint,
    );

    let res = resources;
    apply_num(sources, "nodes", names.nodes, &mut res.nodes)?;
    apply_parsed_opt(sources, "ntasks", names.ntasks, &mut res.ntasks)?;
    let ntasks_per_node = &mut res.ntasks_per_node;
    apply_parsed_opt(
        sources,
        "ntasks_per_node",
        names.ntasks_per_node,
        ntasks_per_node,
    )?;
    apply_parsed_opt(
        sources,
        "cpus_per_task",
        names.cpus_per_task,
        &mut res.cpus_per_task,
    )?;
    apply_str(sources, "mem", names.mem, &mut res.mem);
    let mem_per_cpu = &mut res.mem_per_cpu;
    apply_str(sources, "mem_per_cpu", names.mem_per_cpu, mem_per_cpu);
    apply_num_opt_nonzero(
        sources,
        "cpus_per_gpu",
        names.cpus_per_gpu,
        "--cpus-per-gpu",
        &mut res.cpus_per_gpu,
    )?;
    apply_str(
        sources,
        "mem_per_gpu",
        names.mem_per_gpu,
        &mut res.mem_per_gpu,
    );
    apply_csv(sources, "gres", names.gres, &mut res.gres);
    apply_str(sources, "gpus", names.gpus, &mut res.gpus);
    apply_str(
        sources,
        "gpus_per_node",
        names.gpus_per_node,
        &mut res.gpus_per_node,
    );
    apply_str(
        sources,
        "gpus_per_task",
        names.gpus_per_task,
        &mut res.gpus_per_task,
    );
    apply_flag(sources, "exclusive", names.exclusive, &mut res.exclusive);
    Ok(())
}

/// `--nodelist` and `--nodefile` are two spellings of one choice, so the variable also takes back a
/// script's `--nodefile`, and gives way when either one was typed.
fn apply_nodelist(names: &InputNames, sources: &mut Sources, placement: &mut PlacementOpts) {
    if let Some(nodelist) = env_first(names.nodelist) {
        if sources.offer_either(&["nodelist", "nodefile"], Source::Env) {
            placement.nodelist = Some(nodelist);
            placement.nodefile = None;
        }
    }
}

/// [`apply`] for the options only salloc and srun have.
pub(crate) fn apply_alloc_wait(
    names: &InputNames,
    sources: &mut Sources,
    wait: &mut AllocWaitOpts,
) -> Result<()> {
    let immediate = &mut wait.immediate;
    apply_parsed_opt(sources, "immediate", names.immediate, immediate)
}

/// [`apply`] for the options only sbatch and srun have.
pub(crate) fn apply_process(
    names: &InputNames,
    sources: &mut Sources,
    process: &mut ProcessOpts,
    container: &mut ContainerOpts,
) {
    apply_str(sources, "chdir", names.chdir, &mut process.chdir);
    apply_str(sources, "output", names.output, &mut process.output);
    apply_str(sources, "error", names.error, &mut process.error);
    apply_string(sources, "export", names.export, &mut process.export);
    let image = &mut container.container_image;
    apply_str(sources, "container_image", names.container_image, image);
}

#[cfg(test)]
mod tests {
    use super::*;
    use spur_core::spur_env::is_written_by_spur;

    impl InputNames {
        /// Each row's name, the clap id of its option except for `--switches`, and its variables.
        pub(crate) fn rows(&self) -> Vec<(&'static str, Names)> {
            // The pattern has no `..`, so that a new row is not left out.
            macro_rules! rows {
                ($($row:ident)+) => {{
                    let Self { $($row,)+ cpu_conflict: _, mem_conflict: _, gpu_conflict: _ } = *self;
                    vec![$((stringify!($row), $row)),+]
                }};
            }
            rows!(
                job_name partition account qos reservation time nodelist exclude constraint
                req_switch wait4switch nodes ntasks ntasks_per_node cpus_per_task mem
                mem_per_cpu cpus_per_gpu mem_per_gpu gres gpus gpus_per_node gpus_per_task
                exclusive immediate chdir output error export container_image array distribution
                no_requeue open_mode requeue script_placement spread_job wait mpi cpu_bind
                gpu_bind label input overlap prolog epilog
            )
        }

        fn all(&self) -> Vec<&'static str> {
            let rows = self.rows();
            rows.iter().flat_map(|(_, names)| *names).copied().collect()
        }
    }

    /// Or a job submitted from inside another would inherit that job's size and place.
    #[test]
    fn sbatch_and_salloc_never_read_what_a_job_carries() {
        for name in [SBATCH.all(), SALLOC.all()].concat() {
            assert!(
                !is_written_by_spur(name),
                "{name} is in every job's environment"
            );
        }
    }

    #[test]
    fn srun_reads_what_its_allocation_carries() {
        for name in ["SPUR_NTASKS", "SLURM_NTASKS", "SLURM_JOB_PARTITION"] {
            assert!(
                SRUN.all().contains(&name) && is_written_by_spur(name),
                "{name}"
            );
        }
    }
}
