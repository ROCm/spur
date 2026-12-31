// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Shared helpers for multi-task and multi-node step launch.
//!
//! Used by batch `launch_job` and srun step dispatch on agents.

use std::collections::HashMap;

use crate::mpi::{MPI_MPIRUN, MPI_PMIX};
use crate::script_placement::ResolvedPlacement;
use crate::spur_env::SpurEnv;
use crate::step::{distribute_tasks, CpuBind, GpuBind, TaskDistribution};

/// Whether batch `launch_job` fans the script out into one wrapper per task on this node:
/// with `task_fanout` (srun via the batch path), or with PMIx on an `all-nodes` run. mpirun
/// fans out its own ranks, and a batch-host script is a driver, not a rank.
pub fn use_multi_task_launch(
    tasks_per_node: u32,
    task_fanout: bool,
    mpi: &str,
    placement: ResolvedPlacement,
) -> bool {
    if tasks_per_node <= 1 {
        return false;
    }
    if mpi == MPI_MPIRUN {
        return false;
    }
    if task_fanout {
        return true;
    }
    mpi == MPI_PMIX && placement == ResolvedPlacement::AllNodes
}

/// How batch `launch_job` runs the user script on this node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BatchLaunch {
    /// Unwrapped: not an MPI rank, or a driver that launches its own steps.
    Script,
    /// The node's only rank, which still needs the rank wrapper's environment.
    LoneRank,
    /// One wrapper per local task.
    FanOut,
    /// `--mpi=mpirun`: one elected driver launches mpirun, non-drivers hold.
    Mpirun,
}

pub fn batch_launch(
    tasks_per_node: u32,
    task_fanout: bool,
    mpi: &str,
    placement: ResolvedPlacement,
) -> BatchLaunch {
    if mpi == MPI_MPIRUN && task_fanout {
        return BatchLaunch::Mpirun;
    }
    if use_multi_task_launch(tasks_per_node, task_fanout, mpi, placement) {
        return BatchLaunch::FanOut;
    }
    if mpi == MPI_PMIX && placement == ResolvedPlacement::AllNodes {
        return BatchLaunch::LoneRank;
    }
    BatchLaunch::Script
}

/// True when batch dispatch already ran PMIx prepare: on a multi-node PMIx `all-nodes` run,
/// since a batch-host script's steps prepare their own. Must match `confirm_dispatch_on_nodes`.
pub fn batch_dispatched_multi_node_pmix(
    job_mpi: Option<&str>,
    num_allocated_nodes: u32,
    placement: ResolvedPlacement,
) -> bool {
    job_mpi == Some(MPI_PMIX) && num_allocated_nodes > 1 && placement == ResolvedPlacement::AllNodes
}

/// Whether a multi-node PMIx step needs controller-side `PreparePmix` before
/// fan-out to agents.
pub fn step_needs_pmix_prepare(
    step_num_nodes: u32,
    job_mpi: Option<&str>,
    num_allocated_nodes: u32,
    placement: ResolvedPlacement,
) -> bool {
    step_num_nodes > 1 && !batch_dispatched_multi_node_pmix(job_mpi, num_allocated_nodes, placement)
}

/// Bash body for a batch-host run's other nodes, holding their slice until stopped. Sleeping
/// in the background lets TERM through at once; bash defers it while a foreground child runs.
pub fn batch_companion_hold_script() -> &'static str {
    "#!/bin/bash\ntrap 'exit 0' TERM INT\nwhile true; do sleep 60 & wait $!; done\n"
}

/// Per-node task launch parameters derived from a step's task distribution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeStepTasks {
    pub node_index: u32,
    pub task_offset: u32,
    pub tasks_on_node: u32,
}

/// Compute how many tasks each node runs and the global rank offset of the
/// first task on that node.
pub fn build_step_task_plan(
    num_tasks: u32,
    num_nodes: u32,
    distribution: TaskDistribution,
) -> Vec<NodeStepTasks> {
    if num_tasks == 0 {
        return Vec::new();
    }

    let num_nodes = num_nodes.max(1);
    let mapping = distribute_tasks(num_tasks, num_nodes, distribution);
    let mut plan = Vec::new();

    for node_index in 0..num_nodes {
        let task_ids: Vec<u32> = mapping
            .iter()
            .enumerate()
            .filter(|(_, node)| **node == node_index)
            .map(|(task_id, _)| task_id as u32)
            .collect();
        if task_ids.is_empty() {
            continue;
        }
        plan.push(NodeStepTasks {
            node_index,
            task_offset: task_ids[0],
            tasks_on_node: task_ids.len() as u32,
        });
    }

    plan
}

/// Format a task plan as the Slurm `N(xM)` string for `SLURM_TASKS_PER_NODE`.
///
/// Run-length encodes consecutive nodes with the same task count.
/// Example: `[3, 3, 2]` → `"3(x2),2"`.
pub fn slurm_tasks_per_node_str(plan: &[NodeStepTasks]) -> String {
    if plan.is_empty() {
        return "0".to_string();
    }
    let counts: Vec<u32> = plan.iter().map(|n| n.tasks_on_node).collect();
    let mut parts = Vec::new();
    let mut i = 0;
    while i < counts.len() {
        let val = counts[i];
        let mut run = 1;
        while i + run < counts.len() && counts[i + run] == val {
            run += 1;
        }
        if run == 1 {
            parts.push(format!("{val}"));
        } else {
            parts.push(format!("{val}(x{run})"));
        }
        i += run;
    }
    parts.join(",")
}

/// Apply GPU bind directives from the request environment into step launch env.
///
/// Honors `map_gpu` / `mask_gpu` overrides. `closest` and `none` keep the
/// controller-assigned device list.
pub fn apply_gpu_bind_env(
    target: &mut HashMap<String, String>,
    source: &HashMap<String, String>,
    allocated: &[u64],
) {
    let Some(bind_str) = source
        .get("SPUR_GPU_BIND")
        .or_else(|| source.get("SLURM_GPU_BIND"))
    else {
        return;
    };
    // Zero allocated GPUs is authoritative: deny regardless of bind mode, so a
    // map_gpu/mask_gpu cannot name a device the job was not granted.
    if allocated.is_empty() {
        gpu_deny_visibility(target);
        return;
    }
    let bind = bind_str.parse::<GpuBind>().unwrap_or(GpuBind::None);
    let visible = match bind {
        GpuBind::Map(ids) => ids,
        GpuBind::Mask(mask) => mask,
        GpuBind::Closest | GpuBind::None => allocated
            .iter()
            .map(|id| id.to_string())
            .collect::<Vec<_>>()
            .join(","),
    };
    if visible.is_empty() {
        gpu_deny_visibility(target);
        return;
    }
    target.insert("SPUR_JOB_GPUS".into(), visible.clone());
    target.insert("HIP_VISIBLE_DEVICES".into(), hip_relative_indices(&visible));
    target.insert("ROCR_VISIBLE_DEVICES".into(), visible.clone());
    target.insert("CUDA_VISIBLE_DEVICES".into(), visible.clone());
    target.insert("GPU_DEVICE_ORDINAL".into(), visible);
}

/// Renumber a device list to `0..n-1` for the HIP-level selector.
///
/// `ROCR_VISIBLE_DEVICES` filters *and* renumbers the driver-visible set, and HIP
/// then applies its own selector to what survived. Repeating the absolute ids
/// there names devices that no longer exist, which ROCm reports as "no
/// ROCm-capable device is detected". `HIP_VISIBLE_DEVICES` outranks
/// `CUDA_VISIBLE_DEVICES` on ROCm, so the CUDA variable stays absolute for
/// NVIDIA, where nothing narrowed the set first.
fn hip_relative_indices(visible: &str) -> String {
    (0..visible.split(',').filter(|id| !id.is_empty()).count())
        .map(|i| i.to_string())
        .collect::<Vec<_>>()
        .join(",")
}

/// Renumber GPU selectors to the index the runtimes give each GPU in a fence.
///
/// For a launch fenced to its own GPUs by a device filter: the runtimes there can
/// open no other GPU, so they number its GPUs from 0 and a node-wide id would
/// name a device they cannot see. `fenced_gpus` holds the launch's GPU ids in
/// the order the runtimes number them, which for ROCr is the KFD topology order,
/// not always the order of the ids. `SPUR_JOB_GPUS` itself keeps the node's ids,
/// as Slurm's `SLURM_JOB_GPUS` does, so tools can still tell which GPUs these
/// are; `SPUR_LOCAL_GPUS` holds the local index of each of them, in the same
/// order, for the per-task split. An id outside the fence is left as is.
pub fn localize_gpu_selectors(env: &mut HashMap<String, String>, fenced_gpus: &[u32]) {
    let rank: HashMap<String, String> = fenced_gpus
        .iter()
        .enumerate()
        .map(|(i, id)| (id.to_string(), i.to_string()))
        .collect();
    let localize = |ids: &str| {
        ids.split(',')
            .map(|id| rank.get(id).map_or(id, String::as_str))
            .collect::<Vec<_>>()
            .join(",")
    };
    if let Some(ids) = env.get("SPUR_JOB_GPUS").filter(|ids| !ids.is_empty()) {
        let local = localize(ids);
        env.insert("SPUR_LOCAL_GPUS".into(), local);
    }
    for var in [
        "ROCR_VISIBLE_DEVICES",
        "CUDA_VISIBLE_DEVICES",
        "GPU_DEVICE_ORDINAL",
        "ZE_AFFINITY_MASK",
    ] {
        if let Some(value) = env.get_mut(var) {
            *value = localize(value);
        }
    }
}

const GPU_INDEX_SELECTORS: [&str; 5] = [
    "ROCR_VISIBLE_DEVICES",
    "HIP_VISIBLE_DEVICES",
    "CUDA_VISIBLE_DEVICES",
    "GPU_DEVICE_ORDINAL",
    "ZE_AFFINITY_MASK",
];
const NVIDIA_CONTAINER_SELECTOR: &str = "NVIDIA_VISIBLE_DEVICES";

/// Whether a GPU runtime chooses its devices by this variable.
pub fn is_gpu_selector(name: &str) -> bool {
    GPU_INDEX_SELECTORS.contains(&name) || name == NVIDIA_CONTAINER_SELECTOR
}

/// Hide all GPUs from the common vendor runtimes for a zero-GPU job.
///
/// Unset/empty isn't reliably "no devices", so each selector gets a deny token:
/// `-1` for the ROCm/CUDA/Level-Zero index selectors, `void` for
/// nvidia-container-runtime, empty for Spur's own `SPUR_JOB_GPUS`. Advisory.
pub fn gpu_deny_visibility(target: &mut HashMap<String, String>) {
    for var in GPU_INDEX_SELECTORS {
        target.insert(var.to_string(), "-1".to_string());
    }
    target.insert(NVIDIA_CONTAINER_SELECTOR.to_string(), "void".to_string());
    target.insert("SPUR_JOB_GPUS".to_string(), String::new());
}

/// True when env requests CPU bind that the single-`mpirun` PMIx wrapper does not apply.
pub fn mpi_mpirun_skips_cpu_bind(source: &HashMap<String, String>) -> bool {
    matches!(
        source
            .get("SPUR_CPU_BIND")
            .or_else(|| source.get("SLURM_CPU_BIND")),
        Some(bind) if !bind.is_empty() && !bind.eq_ignore_ascii_case("none")
    )
}

/// True when env requests GPU bind that the single-`mpirun` PMIx wrapper does not apply.
pub fn mpi_mpirun_skips_gpu_bind(source: &HashMap<String, String>) -> bool {
    let Some(bind_str) = source
        .get("SPUR_GPU_BIND")
        .or_else(|| source.get("SLURM_GPU_BIND"))
    else {
        return false;
    };
    if bind_str.is_empty() || bind_str.eq_ignore_ascii_case("none") {
        return false;
    }
    !matches!(bind_str.parse::<GpuBind>(), Ok(GpuBind::None))
}

/// Return the CPU bind string when step mode cannot enforce topology-based binds.
pub fn unsupported_cpu_bind(source: &HashMap<String, String>) -> Option<String> {
    let bind_str = source
        .get("SPUR_CPU_BIND")
        .or_else(|| source.get("SLURM_CPU_BIND"))?;
    if bind_str.eq_ignore_ascii_case("none") || bind_str.is_empty() {
        return None;
    }
    let bind = bind_str.parse::<CpuBind>().unwrap_or(CpuBind::None);
    match bind {
        CpuBind::Cores | CpuBind::Threads | CpuBind::Sockets | CpuBind::Ldoms => {
            Some(bind_str.clone())
        }
        CpuBind::None | CpuBind::Rank | CpuBind::Map(_) | CpuBind::Mask(_) => None,
    }
}

fn parse_cpu_bind(source: &HashMap<String, String>) -> CpuBind {
    source
        .get("SPUR_CPU_BIND")
        .or_else(|| source.get("SLURM_CPU_BIND"))
        .map(|s| s.parse().unwrap_or(CpuBind::None))
        .unwrap_or(CpuBind::None)
}

fn parse_map_cpu_list(list: &str) -> Vec<String> {
    list.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

fn parse_mask_cpu_list(mask: &str) -> Vec<String> {
    parse_map_cpu_list(mask)
}

/// How one rank is pinned: statements that must run before it starts, and the
/// program prefix (`taskset ...`) that goes in front of its command.
#[derive(Debug, Default, PartialEq, Eq)]
struct CpuLaunch {
    setup: String,
    launcher: String,
}

/// What a wrapper does when the CPU list does not cover a rank.
#[derive(Clone, Copy)]
enum Refusal {
    /// No rank has started: the wrapper ends.
    Exit,
    /// Ranks may already run: they get TERM and the wrapper waits for them, then
    /// fails.
    StopRanks,
}

impl Refusal {
    fn bash(self) -> &'static str {
        match self {
            Refusal::Exit => "exit 1",
            Refusal::StopRanks => "_SPUR_FAILED=1; _spur_on_signal TERM; break",
        }
    }
}

/// Setup that picks rank `SPUR_TASK_OFFSET + SPUR_LOCALID` out of a list and
/// refuses a rank the list does not cover.
fn cpu_list_setup(var: &str, kind: &str, what: &str, entries: &str, refusal: Refusal) -> String {
    let refuse = refusal.bash();
    format!(
        "{var}=({entries})\n\
         _CPU_IDX=$((SPUR_TASK_OFFSET + SPUR_LOCALID))\n\
         if [ \"$_CPU_IDX\" -ge ${{#{var}[@]}} ]; then\n  \
           echo \"{kind}: rank $_CPU_IDX exceeds CPU {what} (len ${{#{var}[@]}})\" >&2\n  \
           {refuse}\n\
         fi\n",
    )
}

fn mask_cpu_bind_launch(masks: &[&str], refusal: Refusal) -> CpuLaunch {
    if masks.len() > 1 {
        return CpuLaunch {
            setup: cpu_list_setup(
                "_CPU_MASK",
                "mask_cpu",
                "mask list",
                &masks.join(" "),
                refusal,
            ),
            launcher: "taskset ${_CPU_MASK[$_CPU_IDX]} ".to_string(),
        };
    }
    match masks.first() {
        Some(mask) => CpuLaunch {
            setup: String::new(),
            launcher: format!("taskset {mask} "),
        },
        None => CpuLaunch::default(),
    }
}

/// Returns an error message when `map_cpu` lists fewer CPUs than `num_tasks`.
pub fn map_cpu_bind_error(source: &HashMap<String, String>, num_tasks: u32) -> Option<String> {
    if num_tasks == 0 {
        return None;
    }
    let bind = parse_cpu_bind(source);
    let CpuBind::Map(list) = bind else {
        return None;
    };
    let cpus = parse_map_cpu_list(&list);
    let need = num_tasks as usize;
    if cpus.len() < need {
        Some(format!(
            "map_cpu lists {} CPU(s) but the step requires {} task(s)",
            cpus.len(),
            need
        ))
    } else {
        None
    }
}

/// Returns an error message when comma-separated `mask_cpu` lists fewer masks than `num_tasks`.
pub fn mask_cpu_bind_error(source: &HashMap<String, String>, num_tasks: u32) -> Option<String> {
    if num_tasks == 0 {
        return None;
    }
    let bind = parse_cpu_bind(source);
    let CpuBind::Mask(mask) = bind else {
        return None;
    };
    let masks = parse_mask_cpu_list(&mask);
    if masks.len() <= 1 {
        return None;
    }
    let need = num_tasks as usize;
    if masks.len() < need {
        Some(format!(
            "mask_cpu lists {} CPU mask(s) but the step requires {} task(s)",
            masks.len(),
            need
        ))
    } else {
        None
    }
}

/// Bash that pins a task to CPUs per `map_cpu`, `mask_cpu`, or `rank`.
fn cpu_bind_launch(bind: &CpuBind, map_cpus: &[&str], refusal: Refusal) -> CpuLaunch {
    match bind {
        CpuBind::Rank => CpuLaunch {
            setup: String::new(),
            launcher: "taskset -c $((SPUR_TASK_OFFSET + SPUR_LOCALID)) ".to_string(),
        },
        CpuBind::Map(_) if !map_cpus.is_empty() => CpuLaunch {
            setup: cpu_list_setup("_CPU_MAP", "map_cpu", "map", &map_cpus.join(" "), refusal),
            launcher: "taskset -c ${_CPU_MAP[$_CPU_IDX]} ".to_string(),
        },
        CpuBind::Map(_) => CpuLaunch::default(),
        CpuBind::Mask(mask) => {
            let masks: Vec<&str> = mask
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect();
            mask_cpu_bind_launch(&masks, refusal)
        }
        CpuBind::None | CpuBind::Cores | CpuBind::Threads | CpuBind::Sockets | CpuBind::Ldoms => {
            CpuLaunch::default()
        }
    }
}

/// Prefix argv with `taskset` when an explicit CPU bind applies to one task.
pub fn wrap_command_with_cpu_bind(
    program: &str,
    args: &[String],
    source: &HashMap<String, String>,
    global_rank: u32,
) -> (String, Vec<String>) {
    let bind = parse_cpu_bind(source);
    match bind {
        CpuBind::Rank => (
            "taskset".into(),
            std::iter::once("-c".to_string())
                .chain(std::iter::once(global_rank.to_string()))
                .chain(std::iter::once(program.to_string()))
                .chain(args.iter().cloned())
                .collect(),
        ),
        CpuBind::Map(list) => {
            let cpus = parse_map_cpu_list(&list);
            let Some(cpu) = cpus.get(global_rank as usize) else {
                return (program.to_string(), args.to_vec());
            };
            (
                "taskset".into(),
                std::iter::once("-c".to_string())
                    .chain(std::iter::once(cpu.clone()))
                    .chain(std::iter::once(program.to_string()))
                    .chain(args.iter().cloned())
                    .collect(),
            )
        }
        CpuBind::Mask(mask) => {
            let masks = parse_mask_cpu_list(&mask);
            let mask_arg = if masks.len() > 1 {
                let Some(m) = masks.get(global_rank as usize) else {
                    return (program.to_string(), args.to_vec());
                };
                m.clone()
            } else {
                masks.first().cloned().unwrap_or_else(|| mask.clone())
            };
            (
                "taskset".into(),
                std::iter::once(mask_arg)
                    .chain(std::iter::once(program.to_string()))
                    .chain(args.iter().cloned())
                    .collect(),
            )
        }
        CpuBind::None | CpuBind::Cores | CpuBind::Threads | CpuBind::Sockets | CpuBind::Ldoms => {
            (program.to_string(), args.to_vec())
        }
    }
}

/// Wrap `value` in single quotes for safe embedding in generated bash scripts.
fn bash_single_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Bash prefix shared by PMIx/Open MPI launch wrappers.
fn mpi_launch_preamble() -> &'static str {
    concat!(
        "if [ -f \"${HOME}/spur/mpi/env.sh\" ]; then . \"${HOME}/spur/mpi/env.sh\"; fi\n",
        "set +eu\n",
        "if [ -z \"${SPUR_MPIRUN:-}\" ]; then\n",
        "  if command -v mpirun >/dev/null 2>&1; then SPUR_MPIRUN=$(command -v mpirun)\n",
        "  elif [ -n \"${OPAL_PREFIX:-}\" ] && [ -x \"${OPAL_PREFIX}/bin/mpirun\" ]; then SPUR_MPIRUN=\"${OPAL_PREFIX}/bin/mpirun\"\n",
        "  elif [ -n \"${OPAL_PREFIX:-}\" ] && [ -x \"${OPAL_PREFIX}/bin/mpirun.openmpi\" ]; then SPUR_MPIRUN=\"${OPAL_PREFIX}/bin/mpirun.openmpi\"\n",
        "  else SPUR_MPIRUN=mpirun; fi\n",
        "fi\n",
        "export PMIX_SERVER_URI4=${PMIX_SERVER_URI4:-$PMIX_SERVER_URI}\n",
        "export PMIX_SERVER_URI3=${PMIX_SERVER_URI3:-$PMIX_SERVER_URI}\n",
    )
}

/// Build a bash wrapper that launches `mpirun` with the total rank count.
///
/// PRRTE's `ras:slurm` reads the node list and slot counts from the Slurm
/// environment (`SLURM_NODELIST`, `SLURM_TASKS_PER_NODE`), which Spur always
/// sets. No hostfile is needed.
///
/// On multi-node steps only node-0 (`is_driver = true`) launches mpirun.
/// Non-driver nodes exit immediately — PRRTE places its daemon via
/// `srun --jobid` into each node's share of the allocation (plm:slurm).
pub fn build_mpi_mpirun_wrapper(user_command: &str, total_tasks: u32, is_driver: bool) -> String {
    if !is_driver {
        // Step path: exit immediately. The step's lifetime is managed by the
        // controller via RunStep; the non-driver's allocation share is held
        // by the job, not this process.
        return "#!/bin/bash\nexit 0\n".to_string();
    }
    let mpirun =
        format!("\"$SPUR_MPIRUN\" -np \"$_TOTAL_TASKS\" --bind-to none $_SPUR_TAG {user_command}");
    format!(
        concat!(
            "#!/bin/bash\n",
            "set +eu\n",
            "_TOTAL_TASKS={total_tasks}\n",
            "{preamble}",
            "if [ \"$SPUR_LABEL\" = \"1\" ]; then _SPUR_TAG=--tag-output; else _SPUR_TAG=; fi\n",
            "{launch}",
        ),
        total_tasks = total_tasks,
        preamble = mpi_launch_preamble(),
        launch = exec_or_forward(&mpirun),
    )
}

/// Bash prefix every PMIx rank needs, however many share the node.
///
/// Open MPI 4.x expects `PMIX_SERVER_URI4`/`URI3`; the same aliases exist in
/// `spurd::mpi_plugin` and `crates/spur-mpi-pmix/c/pmix_server.c`.
fn mpi_direct_task_preamble(indent: &str) -> String {
    format!(
        concat!(
            "{indent}unset PMI_RANK PMI_SIZE PMI_FD PMI_PORT PMI_PROCESS_KVS_ID 2>/dev/null || true\n",
            "{indent}unset OMPI_MCA_ess OMPI_MCA_ess_base_env 2>/dev/null || true\n",
            "{indent}export SLURM_STEP_ID=${{SLURM_STEP_ID:-0}}\n",
            "{indent}export SLURM_STEPID=${{SLURM_STEPID:-0}}\n",
            "{indent}export OMPI_MCA_ess='^singleton,^slurm,^srun'\n",
            "{indent}if [ -f \"${{HOME}}/spur/mpi/env.sh\" ]; then . \"${{HOME}}/spur/mpi/env.sh\"; fi\n",
            "{indent}set +eu\n",
            "{indent}export PMIX_SERVER_URI4=${{PMIX_SERVER_URI4:-$PMIX_SERVER_URI}}\n",
            "{indent}export PMIX_SERVER_URI3=${{PMIX_SERVER_URI3:-$PMIX_SERVER_URI}}\n",
        ),
        indent = indent
    )
}

fn bash_export_block(env: &HashMap<String, String>, indent: &str) -> String {
    let mut keys: Vec<_> = env.keys().collect();
    keys.sort();
    keys.into_iter()
        .map(|key| format!("{indent}export {key}={}\n", bash_single_quote(&env[key])))
        .collect()
}

/// Bash that narrows one task's GPU visibility to its slice of the launch's GPUs.
///
/// It slices `SPUR_LOCAL_GPUS` when a GPU fence set it, else `SPUR_JOB_GPUS`:
/// inside the fence the runtimes number the GPUs from 0 while `SPUR_JOB_GPUS`
/// keeps the node's ids. `HIP_VISIBLE_DEVICES` is renumbered because
/// `ROCR_VISIBLE_DEVICES` has already filtered and renumbered the
/// driver-visible set by the time HIP applies its own selector; see
/// `hip_relative_indices`.
const PER_TASK_GPU_VISIBILITY_BASH: &str = r#"  if [ -n "$SPUR_JOB_GPUS" ]; then
    IFS=',' read -ra _ALL_GPUS <<< "${SPUR_LOCAL_GPUS:-$SPUR_JOB_GPUS}"
    _GPUS_PER_TASK=$(( ${#_ALL_GPUS[@]} / _TASKS_ON_NODE ))
    if [ $_GPUS_PER_TASK -gt 0 ]; then
      _START=$((SPUR_LOCALID * _GPUS_PER_TASK))
      _TASK_GPUS=$(echo "${_ALL_GPUS[@]:$_START:$_GPUS_PER_TASK}" | tr ' ' ',')
      export ROCR_VISIBLE_DEVICES=$_TASK_GPUS
      export CUDA_VISIBLE_DEVICES=$_TASK_GPUS
      export GPU_DEVICE_ORDINAL=$_TASK_GPUS
      export HIP_VISIBLE_DEVICES=$(seq -s, 0 $((_GPUS_PER_TASK - 1)))
    fi
  fi
"#;

// QUIT is forwarded like INT: a rank without a handler ends on it (status 131),
// as a rank started directly by the supervisor would.
macro_rules! forwarded_signals {
    () => {
        "TERM INT HUP QUIT USR1 USR2"
    };
}

/// Bash that installs the signal forwarder a multi-rank wrapper needs.
///
/// The supervisor signals only the wrapper, so the wrapper hands every received
/// signal to every rank itself. Received signals go into a log and each rank
/// keeps a cursor into it, so a receipt reaches a rank exactly once whether the
/// rank was already running or starts later. Bash runs a trap handler only
/// between commands, and `_SPUR_BUSY` keeps a handler that interrupts a
/// forwarding pass to appending, leaving the pass to deliver it before it ends.
///
/// A pass signals only ranks that are still children of the wrapper, read from
/// `/proc` with builtins only: the signal path must not fork, since a job at its
/// process limit could not signal at all. Bash reaps a rank from its SIGCHLD handler
/// at any moment, so this narrows the window in which a recycled pid is signalled
/// without closing it; without a usable `/proc` every recorded rank is signalled.
fn forwarding_preamble() -> &'static str {
    concat!(
        "_SPUR_PIDS=()\n",
        "_SPUR_SEDS=()\n",
        "_SPUR_SIGS=()\n",
        "_SPUR_SENT=()\n",
        "_SPUR_BUSY=0\n",
        "_SPUR_INTR=0\n",
        "_SPUR_FAILED=0\n",
        "_spur_is_child() {\n",
        "  local k v\n",
        "  while read -r k v; do\n",
        "    [ \"$k\" = PPid: ] && [ \"$v\" = \"$$\" ] && return 0\n",
        "  done 2>/dev/null < \"/proc/$1/status\"\n",
        "  return 1\n",
        "}\n",
        "declare -F _spur_proc_ok >/dev/null 2>&1 || _spur_proc_ok() {\n",
        "  local k v\n",
        "  while read -r k v; do\n",
        "    [ \"$k\" = Pid: ] && [ \"$v\" = \"$$\" ] && return 0\n",
        "  done 2>/dev/null < /proc/self/status\n",
        "  return 1\n",
        "}\n",
        "if _spur_proc_ok; then _SPUR_PROC=1; else _SPUR_PROC=0; fi\n",
        "_spur_pending() {\n",
        "  local i\n",
        "  for i in \"${!_SPUR_PIDS[@]}\"; do\n",
        "    [ \"${_SPUR_SENT[$i]:-0}\" -lt \"${#_SPUR_SIGS[@]}\" ] && return 0\n",
        "  done\n",
        "  return 1\n",
        "}\n",
        "_spur_forward_pass() {\n",
        "  _spur_pending || return 0\n",
        "  local i n\n",
        "  n=${#_SPUR_SIGS[@]}\n",
        "  for i in \"${!_SPUR_PIDS[@]}\"; do\n",
        "    if [ \"$_SPUR_PROC\" = 1 ] && ! _spur_is_child \"${_SPUR_PIDS[$i]}\"; then\n",
        "      _SPUR_SENT[$i]=$n\n",
        "      continue\n",
        "    fi\n",
        "    while [ \"${_SPUR_SENT[$i]:-0}\" -lt \"$n\" ]; do\n",
        "      kill -s \"${_SPUR_SIGS[${_SPUR_SENT[$i]:-0}]}\" \"${_SPUR_PIDS[$i]}\" 2>/dev/null\n",
        "      _SPUR_SENT[$i]=$(( ${_SPUR_SENT[$i]:-0} + 1 ))\n",
        "    done\n",
        "  done\n",
        "}\n",
        "_spur_flush() {\n",
        "  [ \"$_SPUR_BUSY\" = 0 ] || return 0\n",
        "  while :; do\n",
        "    _SPUR_BUSY=1\n",
        "    _spur_forward_pass\n",
        "    _SPUR_BUSY=0\n",
        "    _spur_pending || return 0\n",
        "  done\n",
        "}\n",
        "_spur_on_signal() {\n",
        "  _SPUR_SIGS+=(\"$1\")\n",
        "  _SPUR_INTR=1\n",
        "  _spur_flush\n",
        "}\n",
        "for _SPUR_S in ",
        forwarded_signals!(),
        "; do trap \"_spur_on_signal $_SPUR_S\" \"$_SPUR_S\"; done\n",
    )
}

/// Bash that waits for every rank and exits with the worst rank status.
///
/// A trapped signal interrupts `wait` with a status above 128 that is not the
/// rank's, so `_spur_reap` waits again while the rank lives. When the rank died
/// in the gap, bash has already reaped it and a further `wait` returns its saved
/// status; a status of 127 there means an earlier `wait` had consumed it. A rank
/// that itself exits 127 in that gap is indistinguishable (bash < 5.1 has no
/// `wait -p`) and is reported with the interrupted status instead.
///
/// Only the newest process substitution can be waited on, so the label filters
/// are drained by waiting when bash allows it. A filter bash will not wait on
/// (status 127) is polled only while it is still a child of the wrapper, so a
/// pid that was reaped and reused elsewhere cannot hold the wrapper.
fn forwarding_wait() -> &'static str {
    concat!(
        "_SPUR_RC=0\n",
        "_spur_reap() {\n",
        "  local n\n",
        "  _SPUR_INTR=0\n",
        "  wait \"$1\"; _SPUR_ST=$?\n",
        "  while [ \"$_SPUR_ST\" -gt 128 ] && [ \"$_SPUR_INTR\" = 1 ]; do\n",
        "    _SPUR_INTR=0\n",
        "    if kill -0 \"$1\" 2>/dev/null; then\n",
        "      wait \"$1\"; _SPUR_ST=$?\n",
        "      continue\n",
        "    fi\n",
        "    while :; do\n",
        "      _SPUR_INTR=0\n",
        "      wait \"$1\" 2>/dev/null; n=$?\n",
        "      [ \"$n\" -eq 127 ] && break\n",
        "      _SPUR_ST=$n\n",
        "      [ \"$n\" -gt 128 ] && [ \"$_SPUR_INTR\" = 1 ] || break\n",
        "    done\n",
        "    break\n",
        "  done\n",
        "}\n",
        "for _SPUR_I in \"${!_SPUR_PIDS[@]}\"; do\n",
        "  _spur_reap \"${_SPUR_PIDS[$_SPUR_I]}\"\n",
        "  unset \"_SPUR_PIDS[$_SPUR_I]\"\n",
        "  [ \"$_SPUR_ST\" -le \"$_SPUR_RC\" ] || _SPUR_RC=$_SPUR_ST\n",
        "done\n",
        "_spur_drain() {\n",
        "  local n\n",
        "  while :; do\n",
        "    _SPUR_INTR=0\n",
        "    wait \"$1\" 2>/dev/null; n=$?\n",
        "    [ \"$n\" -gt 128 ] && [ \"$_SPUR_INTR\" = 1 ] || break\n",
        "  done\n",
        "  [ \"$n\" -eq 127 ] || return 0\n",
        "  while _spur_is_child \"$1\"; do sleep 0.05; done\n",
        "}\n",
        "for _SPUR_P in \"${_SPUR_SEDS[@]}\"; do\n",
        "  _spur_drain \"$_SPUR_P\"\n",
        "done\n",
        "[ \"$_SPUR_FAILED\" = 0 ] || exit 1\n",
        "exit \"$_SPUR_RC\"\n",
    )
}

/// The rank itself, as a subshell that execs so `$!` is the rank.
///
/// A non-interactive bash starts a background command with INT and QUIT
/// ignored, and an ignored signal survives the exec. `trap - INT QUIT` puts both
/// back to the dispositions the wrapper itself started with. A background child
/// also gets stdin on /dev/null, which `0<&0` undoes for the one rank that may
/// read the step's input.
fn rank_subshell(command: &str, keep_stdin: bool) -> String {
    let stdin = if keep_stdin { " 0<&0" } else { "" };
    format!("( trap - INT QUIT; exec {command} ){stdin}")
}

/// Start `command` as a background rank whose output is prefixed with `[label] `.
///
/// The label `sed` is a process substitution so `$!` is the rank, not the
/// filter; it ignores the forwarded signals so a stop that reaches it cannot
/// cut the rank's final lines short, and the wrapper waits for it to drain.
/// `sed -u` writes each line as it is read: block buffering would hold output
/// back while the rank runs and lose it when the filter is SIGKILLed.
fn labelled_rank_launch(indent: &str, command: &str, label: &str, keep_stdin: bool) -> String {
    [
        format!(
            "exec {{_SPUR_FD}}> >(trap '' {}; exec sed -u \"s/^/[{label}] /\")",
            forwarded_signals!()
        ),
        "_SPUR_SEDS+=($!)".to_string(),
        format!(
            "{} >&$_SPUR_FD 2>&1 {{_SPUR_FD}}>&- &",
            rank_subshell(command, keep_stdin)
        ),
        "_SPUR_PIDS+=($!)".to_string(),
        "exec {_SPUR_FD}>&-".to_string(),
        "_spur_flush".to_string(),
    ]
    .iter()
    .map(|line| format!("{indent}{line}\n"))
    .collect()
}

/// Start `command` as a background rank and register it with the forwarder.
fn plain_rank_launch(indent: &str, command: &str, keep_stdin: bool) -> String {
    format!(
        "{indent}{} &\n{indent}_SPUR_PIDS+=($!)\n{indent}_spur_flush\n",
        rank_subshell(command, keep_stdin)
    )
}

/// The whole forwarding wrapper body for a single rank.
fn forward_one_rank(command: &str, label: Option<&str>) -> String {
    let launch = match label {
        Some(label) => labelled_rank_launch("", command, label, true),
        None => plain_rank_launch("", command, true),
    };
    format!("{}{launch}{}", forwarding_preamble(), forwarding_wait())
}

/// Defined only if absent so a test can pose as init without being PID 1.
const INIT_PREDICATE: &str =
    "declare -F _spur_is_init >/dev/null 2>&1 || _spur_is_init() { [ \"$$\" -eq 1 ]; }\n";

/// Run `command` as the wrapper's last act: `exec` it, unless the wrapper is
/// PID 1 of its PID namespace. There the kernel drops every signal the program
/// has no handler for, so the wrapper stays and forwards to an ordinary child.
fn exec_or_forward(command: &str) -> String {
    format!(
        "{INIT_PREDICATE}if _spur_is_init; then\n{}else\nexec {command}\nfi\n",
        forward_one_rank(command, None)
    )
}

/// `lines` (each already newline-terminated) shifted right by `indent`.
fn indent_lines(lines: &str, indent: &str) -> String {
    lines
        .lines()
        .map(|line| format!("{indent}{line}\n"))
        .collect()
}

/// CPU pinning for the bind the step's environment asks for.
fn cpu_launch(environment: Option<&HashMap<String, String>>, refusal: Refusal) -> CpuLaunch {
    let bind = environment.map(parse_cpu_bind).unwrap_or(CpuBind::None);
    let map_cpus: Vec<&str> = match &bind {
        CpuBind::Map(list) | CpuBind::Mask(list) => list
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect(),
        _ => Vec::new(),
    };
    cpu_bind_launch(&bind, &map_cpus, refusal)
}

/// The labelled or plain start of one rank inside a per-task loop.
fn loop_rank_launch(rank_command: &str) -> String {
    let mut launch = String::from("  if [ \"$SPUR_LABEL\" = \"1\" ]; then\n");
    launch.push_str(&labelled_rank_launch(
        "    ",
        rank_command,
        "$SPUR_PROCID",
        false,
    ));
    launch.push_str("  else\n");
    launch.push_str(&plain_rank_launch("    ", rank_command, false));
    launch.push_str("  fi\n");
    launch
}

/// Fork one process per local rank, injecting per-rank `PMIx_server_setup_fork` env.
pub fn build_multi_task_pmix_wrapper(
    user_script_path: &str,
    tasks_on_node: u32,
    per_local_rank_env: &[HashMap<String, String>],
    environment: Option<&HashMap<String, String>>,
) -> Result<String, String> {
    if per_local_rank_env.len() != tasks_on_node as usize {
        return Err(format!(
            "PMIx per-rank env count {} != tasks_on_node {tasks_on_node}",
            per_local_rank_env.len()
        ));
    }

    let quoted = bash_single_quote(user_script_path);
    let cpu = cpu_launch(environment, Refusal::StopRanks);
    let mut wrapper = String::from("#!/bin/bash\nset +eu\n");
    wrapper.push_str(&format!(
        "_TASKS_ON_NODE={tasks_on_node}\nSPUR_TASK_OFFSET=${{SPUR_TASK_OFFSET:-0}}\n"
    ));
    wrapper.push_str(forwarding_preamble());
    wrapper.push_str("for SPUR_LOCALID in $(seq 0 $((_TASKS_ON_NODE - 1))); do\n");
    wrapper.push_str("  export SPUR_LOCALID\n");
    wrapper.push_str(SpurEnv::per_task_bash_exports());
    wrapper.push_str("  case $SPUR_LOCALID in\n");
    for (local_rank, rank_env) in per_local_rank_env.iter().enumerate() {
        wrapper.push_str(&format!("  {local_rank})\n"));
        wrapper.push_str(&mpi_direct_task_preamble("    "));
        wrapper.push_str(&bash_export_block(rank_env, "    "));
        wrapper.push_str("    ;;\n");
    }
    wrapper.push_str("  esac\n");

    wrapper.push_str(PER_TASK_GPU_VISIBILITY_BASH);
    wrapper.push_str(&indent_lines(&cpu.setup, "  "));
    wrapper.push_str(&loop_rank_launch(&format!("{}bash {quoted}", cpu.launcher)));
    wrapper.push_str("done\n");
    wrapper.push_str(forwarding_wait());
    Ok(wrapper)
}

/// Build a bash wrapper that forks `tasks_on_node` copies of `user_script_path`,
/// assigning distinct `SPUR_LOCALID` / `SLURM_PROCID` values in each fork.
///
/// Output labeling is controlled at runtime via the `SPUR_LABEL=1` environment
/// variable (matching batch `launch_job` and srun `-l`).
pub fn build_multi_task_wrapper(
    user_script_path: &str,
    tasks_on_node: u32,
    environment: Option<&HashMap<String, String>>,
) -> String {
    let escaped = user_script_path.replace('"', "\\\"");
    let cpu = cpu_launch(environment, Refusal::StopRanks);
    let mut wrapper = String::from("#!/bin/bash\nset +eu\n");
    wrapper.push_str(&format!(
        "_TASKS_ON_NODE={tasks_on_node}\nSPUR_TASK_OFFSET=${{SPUR_TASK_OFFSET:-0}}\n"
    ));
    wrapper.push_str(forwarding_preamble());
    wrapper.push_str("for SPUR_LOCALID in $(seq 0 $((_TASKS_ON_NODE - 1))); do\n");
    wrapper.push_str("  export SPUR_LOCALID\n");
    wrapper.push_str(SpurEnv::per_task_bash_exports());

    wrapper.push_str(PER_TASK_GPU_VISIBILITY_BASH);
    wrapper.push_str(&indent_lines(&cpu.setup, "  "));
    wrapper.push_str(&loop_rank_launch(&format!(
        "{}bash \"{escaped}\"",
        cpu.launcher
    )));
    wrapper.push_str("done\n");
    wrapper.push_str(forwarding_wait());
    wrapper
}

/// Bash wrapper for the sole task on a node.
///
/// A PMIx rank needs this wrapper even unlabeled: it is the only place
/// `$HOME/spur/mpi/env.sh` and the `PMIX_SERVER_URI` aliases are applied, and a
/// rank that misses them cannot find the MPI it was linked against.
pub fn build_single_task_wrapper(
    user_script_path: &str,
    procid: u32,
    environment: Option<&HashMap<String, String>>,
    label: bool,
    mpi: bool,
) -> String {
    let escaped = user_script_path.replace('"', "\\\"");
    let cpu = cpu_launch(environment, Refusal::Exit);
    let command = format!("{}bash \"{escaped}\"", cpu.launcher);
    let mut wrapper = String::from("#!/bin/bash\nset +eu\n");
    if mpi {
        wrapper.push_str(&mpi_direct_task_preamble(""));
    }
    wrapper.push_str(&cpu.setup);
    match label {
        true => wrapper.push_str(&forward_one_rank(&command, Some(&procid.to_string()))),
        false => wrapper.push_str(&exec_or_forward(&command)),
    }
    wrapper
}

#[cfg(test)]
mod hold_script_tests {
    use super::batch_companion_hold_script;

    #[test]
    fn the_holder_never_sleeps_in_the_foreground() {
        let script = batch_companion_hold_script();

        // A foreground sleep would make bash defer the controller's signal until
        // it returned, stalling the whole job in Completing.
        assert!(script.contains("sleep 60 & wait"), "{script}");
        assert!(script.contains("trap"), "{script}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn step_plan_one_task_per_node() {
        let plan = build_step_task_plan(2, 2, TaskDistribution::Block);
        assert_eq!(
            plan,
            vec![
                NodeStepTasks {
                    node_index: 0,
                    task_offset: 0,
                    tasks_on_node: 1,
                },
                NodeStepTasks {
                    node_index: 1,
                    task_offset: 1,
                    tasks_on_node: 1,
                },
            ]
        );
    }

    #[test]
    fn step_plan_two_tasks_per_node() {
        let plan = build_step_task_plan(4, 2, TaskDistribution::Block);
        assert_eq!(
            plan,
            vec![
                NodeStepTasks {
                    node_index: 0,
                    task_offset: 0,
                    tasks_on_node: 2,
                },
                NodeStepTasks {
                    node_index: 1,
                    task_offset: 2,
                    tasks_on_node: 2,
                },
            ]
        );
    }

    #[test]
    fn step_plan_single_node_multi_task() {
        let plan = build_step_task_plan(4, 1, TaskDistribution::Block);
        assert_eq!(
            plan,
            vec![NodeStepTasks {
                node_index: 0,
                task_offset: 0,
                tasks_on_node: 4,
            }]
        );
    }

    #[test]
    fn multi_task_wrapper_exports_procid() {
        let script = build_multi_task_wrapper("/tmp/work.sh", 2, None);
        assert!(script.contains("SPUR_PROCID"));
        assert!(script.contains("SLURM_PROCID"));
        assert!(script.contains("_TASKS_ON_NODE=2"));
        assert!(script.contains("/tmp/work.sh"));
    }

    #[test]
    fn multi_task_wrapper_applies_map_cpu_bind() {
        let mut env = HashMap::new();
        env.insert("SPUR_CPU_BIND".into(), "map_cpu:0,4".into());
        let script = build_multi_task_wrapper("/tmp/work.sh", 2, Some(&env));
        assert!(script.contains("_CPU_MAP=(0 4)"));
        assert!(script.contains("_CPU_IDX\" -ge"));
        assert!(script.contains("taskset -c ${_CPU_MAP[$_CPU_IDX]}"));
    }

    const EVERY_NODE: ResolvedPlacement = ResolvedPlacement::AllNodes;
    const BATCH_HOST: ResolvedPlacement = ResolvedPlacement::BatchHost;

    #[test]
    fn use_multi_task_launch_batch_pmix_fans_out() {
        assert!(use_multi_task_launch(4, false, MPI_PMIX, EVERY_NODE));
        assert!(!use_multi_task_launch(1, false, MPI_PMIX, EVERY_NODE));
        assert!(!use_multi_task_launch(4, false, "none", EVERY_NODE));
        assert!(use_multi_task_launch(4, true, "none", EVERY_NODE));
        assert!(!use_multi_task_launch(1, true, "none", EVERY_NODE));
    }

    #[test]
    fn a_lone_pmix_batch_rank_is_wrapped() {
        assert_eq!(
            batch_launch(1, false, MPI_PMIX, EVERY_NODE),
            BatchLaunch::LoneRank
        );
    }

    #[test]
    fn a_pmix_batch_driver_runs_unwrapped() {
        assert_eq!(
            batch_launch(1, false, MPI_PMIX, BATCH_HOST),
            BatchLaunch::Script
        );
        assert_eq!(
            batch_launch(4, false, MPI_PMIX, BATCH_HOST),
            BatchLaunch::Script
        );
    }

    #[test]
    fn a_non_mpi_batch_script_runs_unwrapped() {
        assert_eq!(
            batch_launch(1, false, "none", EVERY_NODE),
            BatchLaunch::Script
        );
        assert_eq!(
            batch_launch(4, false, "none", EVERY_NODE),
            BatchLaunch::Script
        );
    }

    #[test]
    fn several_local_tasks_fan_out() {
        assert_eq!(
            batch_launch(4, false, MPI_PMIX, EVERY_NODE),
            BatchLaunch::FanOut
        );
        assert_eq!(
            batch_launch(4, true, "none", EVERY_NODE),
            BatchLaunch::FanOut
        );
    }

    #[test]
    fn a_lone_standalone_srun_task_is_wrapped_only_for_pmix() {
        assert_eq!(
            batch_launch(1, true, "none", EVERY_NODE),
            BatchLaunch::Script
        );
        assert_eq!(
            batch_launch(1, true, MPI_PMIX, EVERY_NODE),
            BatchLaunch::LoneRank
        );
    }

    #[test]
    fn batch_launch_mpirun_with_task_fanout() {
        assert_eq!(
            batch_launch(4, true, MPI_MPIRUN, EVERY_NODE),
            BatchLaunch::Mpirun
        );
        assert_eq!(
            batch_launch(1, true, MPI_MPIRUN, EVERY_NODE),
            BatchLaunch::Mpirun
        );
        // Without task_fanout, mpirun falls through to Script (batch script
        // calls mpirun directly).
        assert_eq!(
            batch_launch(4, false, MPI_MPIRUN, EVERY_NODE),
            BatchLaunch::Script
        );
    }

    #[test]
    fn use_multi_task_launch_mpirun_never_fans_out() {
        assert!(!use_multi_task_launch(4, false, MPI_MPIRUN, EVERY_NODE));
        assert!(!use_multi_task_launch(4, true, MPI_MPIRUN, EVERY_NODE));
        assert!(!use_multi_task_launch(1, false, MPI_MPIRUN, EVERY_NODE));
    }

    #[test]
    fn use_multi_task_launch_batch_pmix_skips_a_batch_host_driver() {
        assert!(use_multi_task_launch(2, false, MPI_PMIX, EVERY_NODE));
        assert!(!use_multi_task_launch(2, false, MPI_PMIX, BATCH_HOST));
    }

    #[test]
    fn batch_dispatched_multi_node_pmix_direct_batch() {
        assert!(batch_dispatched_multi_node_pmix(
            Some(MPI_PMIX),
            2,
            EVERY_NODE
        ));
    }

    #[test]
    fn batch_dispatched_multi_node_pmix_skips_a_batch_host_driver() {
        assert!(!batch_dispatched_multi_node_pmix(
            Some(MPI_PMIX),
            2,
            BATCH_HOST
        ));
    }

    #[test]
    fn batch_dispatched_multi_node_pmix_requires_multi_node() {
        assert!(!batch_dispatched_multi_node_pmix(
            Some(MPI_PMIX),
            1,
            EVERY_NODE
        ));
    }

    #[test]
    fn step_needs_pmix_prepare_after_a_batch_host_driver() {
        assert!(step_needs_pmix_prepare(2, Some(MPI_PMIX), 2, BATCH_HOST));
    }

    #[test]
    fn step_needs_pmix_prepare_skips_after_direct_batch_pmix() {
        assert!(!step_needs_pmix_prepare(2, Some(MPI_PMIX), 2, EVERY_NODE));
    }

    #[test]
    fn step_needs_pmix_prepare_hold_allocation_without_batch_mpi() {
        assert!(step_needs_pmix_prepare(2, None, 2, EVERY_NODE));
    }

    #[test]
    fn multi_task_wrapper_honors_spur_label_env() {
        let script = build_multi_task_wrapper("/tmp/work.sh", 1, None);
        assert!(script.contains("SPUR_LABEL"));
        assert!(script.contains("sed -u \"s/^/[$SPUR_PROCID] /\""));
    }

    #[test]
    fn mpi_mpirun_wrapper_uses_single_mpirun() {
        let script = build_mpi_mpirun_wrapper("/tmp/hello_mpi", 4, true);
        assert!(script.contains("\"$SPUR_MPIRUN\" -np \"$_TOTAL_TASKS\""));
        assert!(script.contains("_TOTAL_TASKS=4"));
        assert!(script.contains("PMIX_SERVER_URI4"));
        assert!(script.contains("/tmp/hello_mpi"));
        assert!(!script.contains("for SPUR_LOCALID in"));
    }

    #[test]
    fn mpi_mpirun_wrapper_embeds_command_verbatim() {
        // The caller (agent_server) uses shlex::try_join to quote the
        // command before passing it here, so the wrapper embeds it as-is.
        let script = build_mpi_mpirun_wrapper("'$(rm -rf /)'", 2, true);
        assert!(script.contains("'$(rm -rf /)'"));
    }

    #[test]
    fn mpi_mpirun_wrapper_non_driver_exits_immediately() {
        let script = build_mpi_mpirun_wrapper("/tmp/hello_mpi", 4, false);
        assert!(script.contains("exit 0"));
        assert!(!script.contains("SPUR_MPIRUN"));
        assert!(!script.contains("mpirun"));
    }

    #[test]
    fn mpi_mpirun_skips_cpu_bind_detects_real_bind() {
        let mut env = HashMap::new();
        env.insert("SPUR_CPU_BIND".into(), "cores".into());
        assert!(mpi_mpirun_skips_cpu_bind(&env));

        env.insert("SPUR_CPU_BIND".into(), "none".into());
        assert!(!mpi_mpirun_skips_cpu_bind(&env));

        env.insert("SPUR_CPU_BIND".into(), "".into());
        assert!(!mpi_mpirun_skips_cpu_bind(&env));

        let empty: HashMap<String, String> = HashMap::new();
        assert!(!mpi_mpirun_skips_cpu_bind(&empty));
    }

    #[test]
    fn mpi_mpirun_skips_gpu_bind_detects_real_bind() {
        let mut env = HashMap::new();
        env.insert("SPUR_GPU_BIND".into(), "closest".into());
        assert!(mpi_mpirun_skips_gpu_bind(&env));

        env.insert("SPUR_GPU_BIND".into(), "none".into());
        assert!(!mpi_mpirun_skips_gpu_bind(&env));

        env.insert("SPUR_GPU_BIND".into(), "".into());
        assert!(!mpi_mpirun_skips_gpu_bind(&env));

        let empty: HashMap<String, String> = HashMap::new();
        assert!(!mpi_mpirun_skips_gpu_bind(&empty));
    }

    #[test]
    fn pmix_direct_wrapper_single_quotes_user_script() {
        let mut rank0 = HashMap::new();
        rank0.insert("PMIX_RANK".into(), "0".into());
        let script = build_multi_task_pmix_wrapper("$(rm -rf /)", 1, &[rank0], None).unwrap();
        assert!(script.contains("'$(rm -rf /)'"));
        assert!(!script.contains("$(rm -rf /)\""));
    }

    #[test]
    fn pmix_direct_wrapper_exports_per_rank_env() {
        let mut rank0 = HashMap::new();
        rank0.insert("PMIX_RANK".into(), "0".into());
        rank0.insert("PMIX_SIZE".into(), "4".into());
        let mut rank1 = HashMap::new();
        rank1.insert("PMIX_RANK".into(), "1".into());
        rank1.insert("PMIX_SIZE".into(), "4".into());
        let script =
            build_multi_task_pmix_wrapper("/tmp/hello_mpi", 2, &[rank0, rank1], None).unwrap();
        assert!(script.contains("case $SPUR_LOCALID in"));
        assert!(script.contains("0)\n"));
        assert!(script.contains("export PMIX_RANK='0'"));
        assert!(script.contains("export PMIX_RANK='1'"));
        assert!(script.contains("for SPUR_LOCALID in"));
        assert!(!script.contains("mpirun"));
        assert!(script.contains("export SLURM_STEP_ID=${SLURM_STEP_ID:-0}"));
        assert!(script.contains("OMPI_MCA_ess='^singleton,^slurm,^srun'"));
    }

    #[test]
    fn apply_gpu_bind_map_override() {
        let mut env = HashMap::new();
        env.insert("SPUR_GPU_BIND".into(), "map_gpu:2,3".into());
        let mut target = HashMap::new();
        apply_gpu_bind_env(&mut target, &env, &[0, 1]);
        assert_eq!(target.get("ROCR_VISIBLE_DEVICES").unwrap(), "2,3");
        assert_eq!(target.get("SPUR_JOB_GPUS").unwrap(), "2,3");
    }

    #[test]
    fn gpu_deny_visibility_sets_no_device_sentinels() {
        let mut env = HashMap::new();
        gpu_deny_visibility(&mut env);
        for var in [
            "ROCR_VISIBLE_DEVICES",
            "HIP_VISIBLE_DEVICES",
            "CUDA_VISIBLE_DEVICES",
            "GPU_DEVICE_ORDINAL",
            "ZE_AFFINITY_MASK",
        ] {
            assert_eq!(
                env.get(var).map(String::as_str),
                Some("-1"),
                "{var} must be -1 (invalid index = no devices)"
            );
        }
        // nvidia-container-runtime has its own no-GPU token, not an index.
        assert_eq!(
            env.get("NVIDIA_VISIBLE_DEVICES").map(String::as_str),
            Some("void")
        );
        // Spur's own allocated-GPU list: empty is "none", not a device index.
        assert_eq!(env.get("SPUR_JOB_GPUS").map(String::as_str), Some(""));
    }

    #[test]
    fn localize_gpu_selectors_numbers_a_fenced_launchs_gpus_from_zero() {
        let mut env: HashMap<String, String> = [
            ("SPUR_JOB_GPUS", "5,2"),
            ("ROCR_VISIBLE_DEVICES", "5,2"),
            ("CUDA_VISIBLE_DEVICES", "2"),
            ("GPU_DEVICE_ORDINAL", "5,2"),
            ("HIP_VISIBLE_DEVICES", "0,1"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        localize_gpu_selectors(&mut env, &[5, 2]);
        assert_eq!(env["SPUR_JOB_GPUS"], "5,2", "the node's ids stay visible");
        assert_eq!(env["SPUR_LOCAL_GPUS"], "0,1");
        assert_eq!(env["ROCR_VISIBLE_DEVICES"], "0,1");
        assert_eq!(
            env["CUDA_VISIBLE_DEVICES"], "1",
            "a selector naming a subset keeps pointing at the same GPU"
        );
        assert_eq!(env["GPU_DEVICE_ORDINAL"], "0,1");
        assert_eq!(env["HIP_VISIBLE_DEVICES"], "0,1", "HIP is already relative");
        assert!(
            !env.contains_key("ZE_AFFINITY_MASK"),
            "absent selectors stay absent"
        );
    }

    /// ROCr numbers the GPUs it can open in KFD topology order, which on some
    /// nodes puts GPU 2 before GPU 1.
    #[test]
    fn localize_gpu_selectors_follows_the_runtime_order_not_the_ids() {
        let mut env: HashMap<String, String> =
            [("SPUR_JOB_GPUS", "1,2"), ("ROCR_VISIBLE_DEVICES", "1,2")]
                .into_iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
        localize_gpu_selectors(&mut env, &[2, 1]);
        assert_eq!(env["SPUR_JOB_GPUS"], "1,2");
        assert_eq!(env["SPUR_LOCAL_GPUS"], "1,0");
        assert_eq!(env["ROCR_VISIBLE_DEVICES"], "1,0");
    }

    #[test]
    fn localize_gpu_selectors_keeps_deny_tokens_and_foreign_ids() {
        let mut env = HashMap::new();
        gpu_deny_visibility(&mut env);
        let denied = env.clone();
        localize_gpu_selectors(&mut env, &[]);
        assert_eq!(
            env, denied,
            "an empty grant leaves every deny token in place"
        );

        let mut env: HashMap<String, String> =
            [("SPUR_JOB_GPUS", "3"), ("ROCR_VISIBLE_DEVICES", "7")]
                .into_iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
        localize_gpu_selectors(&mut env, &[3]);
        assert_eq!(
            env["ROCR_VISIBLE_DEVICES"], "7",
            "an id outside the grant is not invented"
        );
    }

    #[test]
    fn apply_gpu_bind_env_denies_when_no_gpus_allocated() {
        let mut target = HashMap::new();
        let mut source = HashMap::new();
        source.insert("SPUR_GPU_BIND".to_string(), "closest".to_string());
        apply_gpu_bind_env(&mut target, &source, &[]);
        assert_eq!(
            target.get("ROCR_VISIBLE_DEVICES").map(String::as_str),
            Some("-1")
        );
        assert_eq!(
            target.get("CUDA_VISIBLE_DEVICES").map(String::as_str),
            Some("-1")
        );
    }

    #[test]
    fn apply_gpu_bind_env_denies_map_gpu_when_no_gpus_allocated() {
        let mut target = HashMap::new();
        let mut source = HashMap::new();
        source.insert("SPUR_GPU_BIND".to_string(), "map_gpu:0".to_string());
        apply_gpu_bind_env(&mut target, &source, &[]);
        assert_eq!(
            target.get("ROCR_VISIBLE_DEVICES").map(String::as_str),
            Some("-1")
        );
        assert_eq!(
            target.get("CUDA_VISIBLE_DEVICES").map(String::as_str),
            Some("-1")
        );
    }

    #[test]
    fn hip_selector_indexes_the_rocr_narrowed_set() {
        let mut target = HashMap::new();
        let mut source = HashMap::new();
        source.insert("SPUR_GPU_BIND".to_string(), "map_gpu:5,6".to_string());
        apply_gpu_bind_env(&mut target, &source, &[4, 5, 6, 7]);
        assert_eq!(
            target.get("ROCR_VISIBLE_DEVICES").map(String::as_str),
            Some("5,6")
        );
        assert_eq!(
            target.get("HIP_VISIBLE_DEVICES").map(String::as_str),
            Some("0,1"),
            "HIP indexes what ROCR left behind, not the absolute device ids"
        );
        // Absolute, since on NVIDIA nothing narrowed the set before CUDA saw it.
        assert_eq!(
            target.get("CUDA_VISIBLE_DEVICES").map(String::as_str),
            Some("5,6")
        );
    }

    fn task_gpu_visibility(env: &[(&str, &str)], local_id: u32, tasks: u32) -> String {
        let script = format!(
            "_TASKS_ON_NODE={tasks}\nSPUR_LOCALID={local_id}\n{PER_TASK_GPU_VISIBILITY_BASH}\
             echo \"$ROCR_VISIBLE_DEVICES|$CUDA_VISIBLE_DEVICES\"\n"
        );
        let out = std::process::Command::new("bash")
            .arg("-c")
            .arg(script)
            .env_clear()
            .envs(env.iter().copied())
            .output()
            .expect("run bash");
        assert!(out.status.success(), "{out:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn fenced_env(selectors: &[(&str, &str)], fenced_gpus: &[u32]) -> HashMap<String, String> {
        let mut env: HashMap<String, String> = selectors
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        localize_gpu_selectors(&mut env, fenced_gpus);
        env
    }

    fn as_pairs(env: &HashMap<String, String>) -> Vec<(&str, &str)> {
        env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect()
    }

    #[test]
    fn per_task_gpu_visibility_slices_a_fenced_steps_local_gpus() {
        // A step fenced to node GPUs 5 and 2: its runtimes see them as 0 and 1.
        let env = fenced_env(
            &[("SPUR_JOB_GPUS", "5,2"), ("ROCR_VISIBLE_DEVICES", "5,2")],
            &[5, 2],
        );
        assert_eq!(task_gpu_visibility(&as_pairs(&env), 0, 2), "0|0");
        assert_eq!(task_gpu_visibility(&as_pairs(&env), 1, 2), "1|1");
    }

    #[test]
    fn per_task_gpu_visibility_gives_each_task_its_own_gpu_in_runtime_order() {
        // GPU 2 comes first in the runtime's order, so it is local index 0.
        let env = fenced_env(
            &[("SPUR_JOB_GPUS", "1,2"), ("ROCR_VISIBLE_DEVICES", "1,2")],
            &[2, 1],
        );
        assert_eq!(task_gpu_visibility(&as_pairs(&env), 0, 2), "1|1");
        assert_eq!(task_gpu_visibility(&as_pairs(&env), 1, 2), "0|0");
    }

    #[test]
    fn per_task_gpu_visibility_slices_a_fence_without_selectors() {
        // `no_gpu_env` GRES (or Intel) sets no selector of Spur's own.
        let env = fenced_env(&[("SPUR_JOB_GPUS", "5,2")], &[5, 2]);
        assert_eq!(task_gpu_visibility(&as_pairs(&env), 1, 2), "1|1");
    }

    #[test]
    fn per_task_gpu_visibility_slices_node_ids_outside_a_fenced_step() {
        let env = [
            ("SPUR_JOB_GPUS", "5,6,7,8"),
            ("ROCR_VISIBLE_DEVICES", "5,6,7,8"),
        ];
        assert_eq!(task_gpu_visibility(&env, 1, 2), "7,8|7,8");
    }

    #[test]
    fn a_users_own_selector_does_not_steer_the_per_task_split() {
        let env = [
            ("SPUR_JOB_GPUS", "5,6"),
            ("CUDA_VISIBLE_DEVICES", "5,6"),
            ("ROCR_VISIBLE_DEVICES", "0,1,2,3"),
        ];
        assert_eq!(task_gpu_visibility(&env, 1, 2), "6|6");
    }

    #[test]
    fn per_task_gpu_visibility_leaves_a_zero_gpu_launch_denied() {
        let env = [("SPUR_JOB_GPUS", ""), ("ROCR_VISIBLE_DEVICES", "-1")];
        assert_eq!(task_gpu_visibility(&env, 0, 2), "-1|");
    }

    #[test]
    fn per_task_gpu_visibility_renumbers_for_hip() {
        let wrapper = build_multi_task_wrapper("/tmp/step.sh", 2, None);
        assert!(
            wrapper.contains("export ROCR_VISIBLE_DEVICES=$_TASK_GPUS"),
            "ROCR must carry the absolute ids the task was granted"
        );
        assert!(
            wrapper.contains("export HIP_VISIBLE_DEVICES=$(seq -s, 0 $((_GPUS_PER_TASK - 1)))"),
            "HIP must be renumbered, or a task granted a non-zero device sees none"
        );
    }

    #[test]
    fn wrap_command_with_cpu_bind_rank() {
        let mut env = HashMap::new();
        env.insert("SPUR_CPU_BIND".into(), "rank".into());
        let (program, args) = wrap_command_with_cpu_bind("hostname", &[], &env, 3);
        assert_eq!(program, "taskset");
        assert_eq!(args, vec!["-c", "3", "hostname"]);
    }

    #[test]
    fn unsupported_cpu_bind_flags_topology_modes() {
        let mut env = HashMap::new();
        env.insert("SPUR_CPU_BIND".into(), "cores".into());
        assert_eq!(unsupported_cpu_bind(&env).as_deref(), Some("cores"));
        env.insert("SPUR_CPU_BIND".into(), "map_cpu:0,1".into());
        assert_eq!(unsupported_cpu_bind(&env), None);
    }

    #[test]
    fn map_cpu_bind_error_when_map_shorter_than_tasks() {
        let mut env = HashMap::new();
        env.insert("SPUR_CPU_BIND".into(), "map_cpu:0,1".into());
        assert_eq!(
            map_cpu_bind_error(&env, 3).as_deref(),
            Some("map_cpu lists 2 CPU(s) but the step requires 3 task(s)")
        );
        assert_eq!(map_cpu_bind_error(&env, 2), None);
    }

    #[test]
    fn mask_cpu_bind_error_when_mask_list_shorter_than_tasks() {
        let mut env = HashMap::new();
        env.insert("SPUR_CPU_BIND".into(), "mask_cpu:0x3,0xc".into());
        assert_eq!(
            mask_cpu_bind_error(&env, 3).as_deref(),
            Some("mask_cpu lists 2 CPU mask(s) but the step requires 3 task(s)")
        );
        assert_eq!(mask_cpu_bind_error(&env, 2), None);
    }

    #[test]
    fn mask_cpu_bind_error_allows_single_mask_for_all_tasks() {
        let mut env = HashMap::new();
        env.insert("SPUR_CPU_BIND".into(), "mask_cpu:0x3".into());
        assert_eq!(mask_cpu_bind_error(&env, 4), None);
    }

    #[test]
    fn wrap_command_with_cpu_bind_map_uses_list_entry() {
        let mut env = HashMap::new();
        env.insert("SPUR_CPU_BIND".into(), "map_cpu:2,4".into());
        let (program, args) = wrap_command_with_cpu_bind("hostname", &[], &env, 1);
        assert_eq!(program, "taskset");
        assert_eq!(args, vec!["-c", "4", "hostname"]);
    }

    #[test]
    fn wrap_command_with_cpu_bind_mask_uses_hex_mask() {
        let mut env = HashMap::new();
        env.insert("SPUR_CPU_BIND".into(), "mask_cpu:0x3".into());
        let (program, args) = wrap_command_with_cpu_bind("hostname", &[], &env, 0);
        assert_eq!(program, "taskset");
        assert_eq!(args, vec!["0x3", "hostname"]);
    }

    #[test]
    fn wrap_command_with_cpu_bind_mask_uses_per_rank_entry() {
        let mut env = HashMap::new();
        env.insert("SPUR_CPU_BIND".into(), "mask_cpu:0x3,0xc".into());
        let (_, args) = wrap_command_with_cpu_bind("hostname", &[], &env, 1);
        assert_eq!(args, vec!["0xc", "hostname"]);
    }

    #[test]
    fn labeled_single_task_wrapper_applies_sed_prefix() {
        let script = build_single_task_wrapper("/tmp/step.sh", 4, None, true, false);
        assert!(script.contains("sed -u \"s/^/[4] /\""));
    }

    #[test]
    fn a_lone_rank_still_gets_the_mpi_environment() {
        let script = build_single_task_wrapper("/tmp/step.sh", 0, None, false, true);
        assert!(
            script.contains("${HOME}/spur/mpi/env.sh"),
            "one rank on a node must source env.sh too, or it cannot find its MPI:\n{script}"
        );
        assert!(
            script.contains("PMIX_SERVER_URI4"),
            "Open MPI 4.x needs the URI aliases whatever the rank count:\n{script}"
        );
    }

    #[test]
    fn a_lone_non_mpi_task_gets_no_mpi_environment() {
        let script = build_single_task_wrapper("/tmp/step.sh", 0, None, false, false);
        assert!(!script.contains("spur/mpi/env.sh"), "{script}");
        assert!(!script.contains("PMIX_SERVER_URI4"), "{script}");
        assert!(
            script.ends_with("else\nexec bash \"/tmp/step.sh\"\nfi\n"),
            "{script}"
        );
    }

    #[test]
    fn a_lone_rank_runs_its_script_after_the_map_cpu_bounds_check() {
        let mut env = HashMap::new();
        env.insert("SPUR_CPU_BIND".into(), "map_cpu:0,4".into());
        let script = build_single_task_wrapper("/tmp/step.sh", 0, Some(&env), false, true);
        assert!(script.contains("_CPU_MAP=(0 4)"), "{script}");
        assert!(!script.contains("exec _CPU_MAP"), "{script}");
        let check = script.find("exit 1").expect("bounds check");
        let launch = script
            .find("exec taskset -c ${_CPU_MAP[$_CPU_IDX]} bash \"/tmp/step.sh\"\n")
            .expect("pinned exec");
        assert!(check < launch, "{script}");
    }

    #[test]
    fn cpu_pinning_keeps_its_setup_apart_from_the_launcher() {
        let mut env = HashMap::new();
        env.insert("SPUR_CPU_BIND".into(), "map_cpu:0,4".into());
        let map = cpu_launch(Some(&env), Refusal::Exit);
        assert!(map.setup.starts_with("_CPU_MAP=(0 4)\n"), "{}", map.setup);
        assert!(map.setup.ends_with("fi\n"), "{}", map.setup);
        assert_eq!(map.launcher, "taskset -c ${_CPU_MAP[$_CPU_IDX]} ");

        env.insert("SPUR_CPU_BIND".into(), "mask_cpu:0x3,0xc".into());
        let mask = cpu_launch(Some(&env), Refusal::Exit);
        assert!(
            mask.setup.starts_with("_CPU_MASK=(0x3 0xc)\n"),
            "{}",
            mask.setup
        );
        assert!(mask.setup.contains("mask_cpu: rank"), "{}", mask.setup);
        assert_eq!(mask.launcher, "taskset ${_CPU_MASK[$_CPU_IDX]} ");

        env.insert("SPUR_CPU_BIND".into(), "mask_cpu:0x3".into());
        let one = cpu_launch(Some(&env), Refusal::Exit);
        assert_eq!(one.setup, "");
        assert_eq!(one.launcher, "taskset 0x3 ");
    }

    #[test]
    fn a_lone_rank_runs_its_script_after_the_mask_cpu_bounds_check() {
        let mut env = HashMap::new();
        env.insert("SPUR_CPU_BIND".into(), "mask_cpu:0x3,0xc".into());
        let script = build_single_task_wrapper("/tmp/step.sh", 0, Some(&env), false, false);
        let check = script.find("exit 1").expect("bounds check");
        let launch = script
            .find("exec taskset ${_CPU_MASK[$_CPU_IDX]} bash \"/tmp/step.sh\"\n")
            .expect("pinned exec");
        assert!(check < launch, "{script}");
    }

    #[test]
    fn every_wrapper_clears_errexit_and_nounset_first() {
        let mut rank = HashMap::new();
        rank.insert("PMIX_RANK".into(), "0".into());
        let wrappers = [
            build_multi_task_wrapper("/tmp/work.sh", 2, None),
            build_multi_task_pmix_wrapper("/tmp/work.sh", 1, &[rank], None).expect("pmix"),
            build_single_task_wrapper("/tmp/step.sh", 0, None, false, false),
            build_single_task_wrapper("/tmp/step.sh", 0, None, true, false),
            build_mpi_mpirun_wrapper("true", 2, true),
        ];
        for script in wrappers {
            assert!(script.starts_with("#!/bin/bash\nset +eu\n"), "{script}");
        }
    }

    #[test]
    fn the_mpi_preamble_keeps_the_ranks_slurm_ids() {
        let preamble = mpi_direct_task_preamble("");
        for id in [
            "SLURM_PROCID",
            "SLURM_LOCALID",
            "SLURM_NODEID",
            "SLURM_TASKS_PER_NODE",
        ] {
            assert!(
                !preamble
                    .lines()
                    .any(|line| line.starts_with("unset") && line.contains(id)),
                "{id} must reach the rank:\n{preamble}"
            );
        }
    }

    #[test]
    fn wrap_command_with_cpu_bind_map_skips_taskset_when_rank_oob() {
        let mut env = HashMap::new();
        env.insert("SPUR_CPU_BIND".into(), "map_cpu:0".into());
        let (program, args) = wrap_command_with_cpu_bind("hostname", &[], &env, 2);
        assert_eq!(program, "hostname");
        assert!(args.is_empty());
    }

    #[test]
    fn multi_task_wrapper_waits_for_all_children() {
        let script = build_multi_task_wrapper("/tmp/work.sh", 3, None);
        assert!(
            script.contains("done\n_SPUR_RC=0\n") && script.contains("exit \"$_SPUR_RC\""),
            "wrapper must wait for children and report their status"
        );
    }
}

#[cfg(test)]
mod wrapper_signal_tests {
    use std::collections::HashMap;
    use std::fs::{self, File};
    use std::os::unix::process::CommandExt;
    use std::path::PathBuf;
    use std::process::{Child, Command, Stdio};
    use std::thread::sleep;
    use std::time::Duration;

    use super::{
        build_mpi_mpirun_wrapper, build_multi_task_pmix_wrapper, build_multi_task_wrapper,
        build_single_task_wrapper, forwarding_preamble, forwarding_wait,
    };

    type WrapperBuilder = Box<dyn Fn(&str) -> String>;

    const POLLS: u32 = 1000;
    const TICK: Duration = Duration::from_millis(10);

    /// Rank stand-in: logs every forwarded signal to `got.<rank>`, announces
    /// itself with `ready.<rank>` once its traps are in, then runs `@TAIL@`.
    /// `@ON_SIGNAL@` runs inside each handler after the signal is logged.
    const RANK_SCRIPT: &str = r#"#!/bin/bash
ulimit -c 0
N=${SPUR_LOCALID:-0}
D="@DIR@"
echo $$ > "$D/pid.$N"
h() { echo $1 >> "$D/got.$N"; @ON_SIGNAL@; }
for s in TERM INT HUP QUIT USR1 USR2; do
  trap "h $s" $s
done
touch "$D/ready.$N"
@TAIL@
"#;

    /// Rank stand-in with no handlers at all: it only reports ready and then
    /// becomes `sleep`, so a signal it was not given a handler for ends it.
    /// No child runs between the two, or bash would defer the signal until it ended.
    /// It must not run `ulimit -c 0`: that replaces the rig's `RLIMIT_CORE` of 1,
    /// which is the only value that stops a piped `core_pattern` helper.
    const BARE_RANK_SCRIPT: &str = r#"#!/bin/bash
N=${SPUR_LOCALID:-0}
D="@DIR@"
echo $$ > "$D/pid.$N"
: > "$D/ready.$N"
exec sleep 600
"#;

    const WAIT_FOR_GO: &str = r#"while [ ! -e "$D/go" ]; do sleep 0.02; done
[ -e "$D/kill.$N" ] && kill -s $(cat "$D/kill.$N") $$
exit $(cat "$D/code.$N" 2>/dev/null || echo 0)"#;

    const EXIT_ON_SIGNAL_FILE: &str = r#"[ -e "$D/onsig.$N" ] && exit $(cat "$D/onsig.$N")"#;

    fn proc_text(path: &str) -> String {
        fs::read_to_string(path)
            .map(|text| text.trim().to_string())
            .unwrap_or_else(|error| format!("<{error}>"))
    }

    fn children_of(pid: u32) -> Vec<u32> {
        let Ok(tasks) = fs::read_dir(format!("/proc/{pid}/task")) else {
            return Vec::new();
        };
        tasks
            .flatten()
            .filter_map(|task| fs::read_to_string(task.path().join("children")).ok())
            .flat_map(|children| {
                children
                    .split_whitespace()
                    .filter_map(|child| child.parse().ok())
                    .collect::<Vec<u32>>()
            })
            .collect()
    }

    /// One line per process: state, parent and signal masks from `status`, the
    /// soft core limit from `limits`, and the command line.
    fn describe_process(pid: u32) -> String {
        let status = proc_text(&format!("/proc/{pid}/status"));
        let field = |name: &str| {
            status
                .lines()
                .find_map(|line| line.strip_prefix(name)?.strip_prefix(':'))
                .map(|value| value.trim().to_string())
                .unwrap_or_default()
        };
        let core_limit = proc_text(&format!("/proc/{pid}/limits"))
            .lines()
            .find(|line| line.starts_with("Max core file size"))
            .map(|line| {
                line.split_whitespace()
                    .skip(4)
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .unwrap_or_default();
        let cmdline = fs::read(format!("/proc/{pid}/cmdline"))
            .map(|raw| String::from_utf8_lossy(&raw).replace('\0', " "))
            .unwrap_or_default();
        format!(
            "pid {pid} ppid {} state {} SigBlk {} SigIgn {} SigCgt {} SigPnd {} ShdPnd {} core {core_limit} cmd {}\n",
            field("PPid"),
            field("State"),
            field("SigBlk"),
            field("SigIgn"),
            field("SigCgt"),
            field("SigPnd"),
            field("ShdPnd"),
            cmdline.trim()
        )
    }

    struct Rig {
        dir: tempfile::TempDir,
        child: Option<Child>,
        /// Which iteration of a looping test this rig serves, for failure output.
        context: String,
    }

    impl Rig {
        fn new() -> Self {
            let rig = Rig {
                dir: tempfile::tempdir().expect("tempdir"),
                child: None,
                context: String::new(),
            };
            rig.write_rank(EXIT_ON_SIGNAL_FILE, WAIT_FOR_GO);
            // Sourced by every bash the wrapper starts: records each kill the
            // wrapper issues so a test can count what the sender did.
            let log = rig.dir_str();
            rig.put(
                "env.sh",
                &format!("kill() {{ echo \"$*\" >> \"{log}/kills\"; builtin kill \"$@\"; }}\n"),
            );
            rig
        }

        fn dir_str(&self) -> String {
            self.dir.path().to_str().expect("utf8 dir").to_string()
        }

        /// Make the wrapper believe it is PID 1.
        fn pose_as_init(&self) {
            let mut env = self.read("env.sh");
            env.push_str("_spur_is_init() { return 0; }\n");
            self.put("env.sh", &env);
        }

        /// Record every `wait` the wrapper issues in `waits`.
        fn log_waits(&self) {
            let mut env = self.read("env.sh");
            let log = self.dir_str();
            env.push_str(&format!(
                "wait() {{ echo \"$*\" >> \"{log}/waits\"; builtin wait \"$@\"; }}\n"
            ));
            self.put("env.sh", &env);
        }

        fn wait_for_wait_on(&self, pid: u32) {
            let want = pid.to_string();
            for _ in 0..POLLS {
                if self.read("waits").lines().any(|line| line == want) {
                    return;
                }
                sleep(TICK);
            }
            panic!("never waited on {pid}\n{}", self.diagnostics());
        }

        fn wait_for_rank_exit(&self, rank: u32) {
            let gone = format!("/proc/{}", self.rank_pid(rank));
            for _ in 0..POLLS {
                if !std::path::Path::new(&gone).exists() {
                    return;
                }
                sleep(TICK);
            }
            panic!("rank {rank} never went away\n{}", self.diagnostics());
        }

        fn write_bare_rank(&self) {
            self.put(
                "rank.sh",
                &BARE_RANK_SCRIPT.replace("@DIR@", &self.dir_str()),
            );
        }

        fn feed_stdin(&self, text: &str) {
            self.put("stdin", text);
        }

        /// `(signal, pid)` of every `kill -s` the wrapper issued.
        fn sent(&self) -> Vec<(String, u32)> {
            self.read("kills")
                .lines()
                .filter_map(|line| {
                    let mut words = line.split_whitespace();
                    (words.next() == Some("-s")).then_some(())?;
                    let sig = words.next()?.to_string();
                    Some((sig, words.next()?.parse().ok()?))
                })
                .collect()
        }

        /// A handler-less rank must start with neither INT nor QUIT ignored. Read
        /// from the program the rank execs into: bash always ignores QUIT for
        /// itself and only restores the original disposition in what it execs.
        fn assert_int_and_quit_not_ignored(&self, rank: u32) {
            let pid = self.rank_pid(rank);
            let comm = format!("/proc/{pid}/comm");
            for _ in 0..POLLS {
                if proc_text(&comm) == "sleep" {
                    break;
                }
                sleep(TICK);
            }
            let status = proc_text(&format!("/proc/{pid}/status"));
            let ignored = status
                .lines()
                .find_map(|line| line.strip_prefix("SigIgn:"))
                .and_then(|mask| u64::from_str_radix(mask.trim(), 16).ok())
                .unwrap_or_else(|| panic!("rank {rank} has no SigIgn\n{}", self.diagnostics()));
            let int_and_quit = (1 << (libc::SIGINT - 1)) | (1 << (libc::SIGQUIT - 1));
            assert_eq!(
                ignored & int_and_quit,
                0,
                "rank {rank} (pid {pid}, comm {}) SigIgn {ignored:#x}\n{}",
                proc_text(&comm),
                self.diagnostics()
            );
        }

        fn rank_pid(&self, rank: u32) -> u32 {
            self.read(&format!("pid.{rank}"))
                .trim()
                .parse()
                .expect("rank pid")
        }

        fn assert_sent_once(&self, signal: &str, ranks: &[u32]) {
            let mut want: Vec<u32> = ranks.iter().map(|r| self.rank_pid(*r)).collect();
            want.sort_unstable();
            let mut got: Vec<u32> = self
                .sent()
                .into_iter()
                .filter(|(sig, _)| sig == signal)
                .map(|(_, pid)| pid)
                .collect();
            got.sort_unstable();
            assert_eq!(got, want, "{signal} sends: {:?}", self.sent());
        }

        /// What the supervisor's reap does after the wrapper is gone.
        fn kill_group(&self) {
            let _ = Command::new("/bin/bash")
                .args(["-c", &format!("kill -KILL -- -{}", self.pid())])
                .stderr(Stdio::null())
                .status();
        }

        fn path(&self, name: &str) -> PathBuf {
            self.dir.path().join(name)
        }

        fn put(&self, name: &str, contents: &str) {
            fs::write(self.path(name), contents).expect("write fixture");
        }

        fn write_rank(&self, on_signal: &str, tail: &str) {
            let dir = self.dir_str();
            let script = RANK_SCRIPT
                .replace("@DIR@", &dir)
                .replace(
                    "@ON_SIGNAL@",
                    if on_signal.is_empty() { ":" } else { on_signal },
                )
                .replace("@TAIL@", tail);
            self.put("rank.sh", &script);
        }

        fn rank_path(&self) -> String {
            self.path("rank.sh").to_str().expect("utf8").to_string()
        }

        fn spawn(&mut self, wrapper: &str, env: &[(&str, &str)]) {
            self.put("wrapper.sh", wrapper);
            let home = self.dir_str();
            let out = File::create(self.path("out")).expect("out");
            let err = File::create(self.path("err")).expect("err");
            let stdin = match File::open(self.path("stdin")) {
                Ok(file) => Stdio::from(file),
                Err(_) => Stdio::null(),
            };
            let mut cmd = Command::new("/bin/bash");
            cmd.arg(self.path("wrapper.sh"))
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("HOME", &home)
                .env("BASH_ENV", self.path("env.sh"))
                .envs(env.iter().copied())
                .current_dir(self.dir.path())
                .stdin(stdin)
                .stdout(out)
                .stderr(err)
                .process_group(0);
            start_like_the_agent(&mut cmd);
            self.child = Some(cmd.spawn().expect("spawn wrapper"));
        }

        fn pid(&self) -> u32 {
            self.child.as_ref().expect("spawned").id()
        }

        fn signal(&self, pid: u32, name: &str) {
            let status = Command::new("/bin/bash")
                .args(["-c", &format!("kill -s {name} {pid}")])
                .status()
                .expect("kill");
            assert!(status.success(), "kill -s {name} {pid}");
        }

        fn wait_for(&self, name: &str) {
            let path = self.path(name);
            for _ in 0..POLLS {
                if path.exists() {
                    return;
                }
                sleep(TICK);
            }
            panic!("{name} never appeared\n{}", self.diagnostics());
        }

        fn wait_for_lines(&self, name: &str, lines: usize) {
            for _ in 0..POLLS {
                if self.read(name).lines().count() >= lines {
                    return;
                }
                sleep(TICK);
            }
            panic!("{name} never reached {lines} lines\n{}", self.diagnostics());
        }

        fn read(&self, name: &str) -> String {
            fs::read_to_string(self.path(name)).unwrap_or_default()
        }

        /// The wrapper's `/proc` stat fields after its command name, starting at the state.
        fn wrapper_stat(&self) -> Option<Vec<String>> {
            let stat = fs::read_to_string(format!("/proc/{}/stat", self.pid())).ok()?;
            let close = stat.rfind(')')?;
            Some(
                stat[close + 1..]
                    .split_whitespace()
                    .map(String::from)
                    .collect(),
            )
        }

        /// The wrapper's wait status once it has exited. It is read from `/proc`,
        /// not by reaping, so its pid and process group stay ours until `Drop`.
        fn exit_status(&self) -> Option<i32> {
            let stat = self.wrapper_stat()?;
            if stat.first().map(String::as_str) != Some("Z") {
                return None;
            }
            let wait_status: i32 = stat.get(49)?.parse().ok()?;
            Some(match wait_status & 0x7f {
                0 => (wait_status >> 8) & 0xff,
                signal => 128 + signal,
            })
        }

        fn alive(&self) -> bool {
            self.exit_status().is_none()
        }

        fn wait_exit(&self) -> i32 {
            for _ in 0..POLLS {
                if let Some(code) = self.exit_status() {
                    return code;
                }
                sleep(TICK);
            }
            panic!(
                "wrapper never exited after {POLLS} polls\n{}",
                self.diagnostics()
            );
        }

        fn release(&self) {
            self.put("go", "");
        }

        fn diagnostics(&self) -> String {
            format!(
                "{}\nstderr:\n{}\nstdout:\n{}\nkills: {:?}\nmarkers: {}\n{}",
                self.context,
                self.read("err"),
                self.read("out"),
                self.sent(),
                self.markers(),
                self.process_report()
            )
        }

        fn markers(&self) -> String {
            let mut names: Vec<String> = fs::read_dir(self.dir.path())
                .into_iter()
                .flatten()
                .flatten()
                .filter_map(|entry| entry.file_name().into_string().ok())
                .collect();
            names.sort();
            names.join(" ")
        }

        /// The wrapper's process tree with the signal masks and core-dump settings
        /// that tell a rank that never got a signal from one stuck dumping core.
        fn process_report(&self) -> String {
            let mut out = String::new();
            let mut pending = vec![self.pid()];
            let mut seen = Vec::new();
            while let Some(pid) = pending.pop() {
                if seen.contains(&pid) {
                    continue;
                }
                seen.push(pid);
                out.push_str(&describe_process(pid));
                pending.extend(children_of(pid));
            }
            out.push_str(&format!(
                "test process: {}\ncore_pattern: {} core_pipe_limit: {}\n",
                describe_process(std::process::id()),
                proc_text("/proc/sys/kernel/core_pattern"),
                proc_text("/proc/sys/kernel/core_pipe_limit"),
            ));
            out
        }

        /// Processes in the wrapper's group other than the wrapper itself.
        fn group_members(&self) -> Vec<(u32, String)> {
            let pgid = self.pid();
            let mut found = Vec::new();
            let Ok(entries) = fs::read_dir("/proc") else {
                return found;
            };
            for entry in entries.flatten() {
                let Some(pid) = entry
                    .file_name()
                    .to_str()
                    .and_then(|n| n.parse::<u32>().ok())
                else {
                    continue;
                };
                let Ok(stat) = fs::read_to_string(entry.path().join("stat")) else {
                    continue;
                };
                let (Some(open), Some(close)) = (stat.find('('), stat.rfind(')')) else {
                    continue;
                };
                let comm = stat[open + 1..close].to_string();
                let rest: Vec<&str> = stat[close + 1..].split_whitespace().collect();
                if pid != pgid && rest.get(2).and_then(|g| g.parse::<u32>().ok()) == Some(pgid) {
                    found.push((pid, comm));
                }
            }
            found
        }
    }

    impl Drop for Rig {
        fn drop(&mut self) {
            if self.child.is_none() {
                return;
            }
            self.kill_group();
            if let Some(mut child) = self.child.take() {
                let _ = child.wait();
            }
        }
    }

    fn two_rank_wrapper(rig: &Rig) -> String {
        build_multi_task_wrapper(&rig.rank_path(), 2, None)
    }

    /// Starts the wrapper the way the agent does: it resets these to default
    /// before exec, and bash cannot undo a signal ignored at its start, so a
    /// runner that ignores them must not leak in. `RLIMIT_CORE` of exactly 1 is
    /// the one value that also stops a piped `core_pattern` helper, which would
    /// otherwise hold a QUIT-killed rank alive until it has taken the dump.
    fn start_like_the_agent(cmd: &mut Command) {
        use nix::sys::signal::{sigaction, SaFlags, SigAction, SigHandler, SigSet, Signal};
        // SAFETY: only async-signal-safe sigaction and setrlimit calls run between fork and exec.
        unsafe {
            cmd.pre_exec(|| {
                let dfl = SigAction::new(SigHandler::SigDfl, SaFlags::empty(), SigSet::empty());
                for sig in [
                    Signal::SIGINT,
                    Signal::SIGQUIT,
                    Signal::SIGHUP,
                    Signal::SIGPIPE,
                ] {
                    let _ = sigaction(sig, &dfl);
                }
                let one = libc::rlimit {
                    rlim_cur: 1,
                    rlim_max: 1,
                };
                libc::setrlimit(libc::RLIMIT_CORE, &one);
                Ok(())
            });
        }
    }

    fn start_two_ranks(rig: &mut Rig) {
        let wrapper = two_rank_wrapper(rig);
        rig.spawn(&wrapper, &[]);
        rig.wait_for("ready.0");
        rig.wait_for("ready.1");
    }

    #[test]
    fn every_rank_gets_the_forwarded_term() {
        let mut rig = Rig::new();
        start_two_ranks(&mut rig);

        rig.signal(rig.pid(), "TERM");
        rig.wait_for_lines("got.0", 1);
        rig.wait_for_lines("got.1", 1);

        assert!(rig.alive(), "the wrapper must outlive its running ranks");
        assert_eq!(rig.read("got.0"), "TERM\n");
        assert_eq!(rig.read("got.1"), "TERM\n");

        rig.release();
        assert_eq!(rig.wait_exit(), 0);
        assert_eq!(rig.read("got.0"), "TERM\n");
        assert_eq!(rig.read("got.1"), "TERM\n");
        rig.assert_sent_once("TERM", &[0, 1]);
    }

    #[test]
    fn a_repeated_signal_is_forwarded_each_time() {
        let mut rig = Rig::new();
        start_two_ranks(&mut rig);

        rig.signal(rig.pid(), "TERM");
        rig.wait_for_lines("got.0", 1);
        rig.wait_for_lines("got.1", 1);
        rig.signal(rig.pid(), "TERM");
        rig.wait_for_lines("got.0", 2);
        rig.wait_for_lines("got.1", 2);

        rig.release();
        assert_eq!(rig.wait_exit(), 0);
        assert_eq!(rig.read("got.0"), "TERM\nTERM\n");
        assert_eq!(rig.read("got.1"), "TERM\nTERM\n");
        let sent = rig.sent();
        for rank in 0..2 {
            let to_rank = sent
                .iter()
                .filter(|(_, p)| *p == rig.rank_pid(rank))
                .count();
            assert_eq!(to_rank, 2, "rank {rank}: {sent:?}");
        }
    }

    /// Parks every rank after the first in its GPU setup (the `tr` it runs)
    /// until the returned fifo is opened; returns the fifo and the `PATH` that
    /// finds the stand-in. Needs `SPUR_JOB_GPUS` in the wrapper's environment.
    fn hold_later_ranks(rig: &Rig) -> (PathBuf, String) {
        let dir = rig.dir_str();
        let fifo = rig.path("gate");
        let made = Command::new("mkfifo").arg(&fifo).status().expect("mkfifo");
        assert!(made.success());
        fs::create_dir(rig.path("bin")).expect("bin dir");
        let shim = format!(
            "#!/bin/bash\n\
             if [ \"${{SPUR_LOCALID:-0}}\" -ge 1 ]; then\n  touch \"{dir}/reached\"\n  read -r _ < \"{dir}/gate\"\nfi\n\
             PATH=/usr/bin:/bin exec tr \"$@\"\n"
        );
        put_executable(rig, "bin/tr", &shim);
        (fifo, format!("{dir}/bin:/usr/bin:/bin"))
    }

    #[test]
    fn late_rank_gets_the_forwarded_signal() {
        let mut rig = Rig::new();
        let (fifo, path) = hold_later_ranks(&rig);
        let wrapper = two_rank_wrapper(&rig);
        rig.spawn(&wrapper, &[("SPUR_JOB_GPUS", "0,1"), ("PATH", &path)]);
        rig.wait_for("ready.0");
        rig.wait_for("reached");

        rig.signal(rig.pid(), "USR1");
        let gate = fs::OpenOptions::new()
            .write(true)
            .open(&fifo)
            .expect("open gate");
        drop(gate);
        rig.wait_for_lines("got.0", 1);
        rig.release();

        let code = rig.wait_exit();
        let usr1: Vec<u32> = rig
            .sent()
            .into_iter()
            .filter(|(sig, _)| sig == "USR1")
            .map(|(_, pid)| pid)
            .collect();
        let mut distinct = usr1.clone();
        distinct.sort_unstable();
        distinct.dedup();
        assert_eq!(
            usr1.len(),
            2,
            "one send per rank, late rank included: {usr1:?}"
        );
        assert_eq!(distinct.len(), 2, "no rank signalled twice: {usr1:?}");
        assert!(usr1.contains(&rig.rank_pid(0)), "{usr1:?}");
        assert_eq!(rig.read("got.0"), "USR1\n", "{}", rig.diagnostics());
        let late = rig.read("got.1");
        assert!(late.lines().count() <= 1, "late rank got {late:?}");
        // A rank forked after the signal may lose it to the window before it
        // execs its program, so it either ran on, unsignalled, or was ended.
        if rig.path("ready.1").exists() {
            assert_eq!(code, 0);
        } else {
            assert_eq!(code, 128 + 10, "a rank forked after the signal ends by it");
        }
        let left: Vec<_> = rig
            .group_members()
            .into_iter()
            .filter(|(_, comm)| comm == "bash" || comm == "sleep")
            .collect();
        assert!(left.is_empty(), "stray processes: {left:?}");
    }

    #[test]
    fn wrapper_exits_with_the_worst_rank_status() {
        let mut rig = Rig::new();
        rig.put("code.0", "3");
        rig.put("code.1", "0");
        rig.release();
        let wrapper = two_rank_wrapper(&rig);
        rig.spawn(&wrapper, &[]);
        assert_eq!(rig.wait_exit(), 3);
    }

    #[test]
    fn a_signalled_rank_sets_the_status() {
        let mut rig = Rig::new();
        rig.put("kill.0", "SEGV");
        rig.release();
        let wrapper = two_rank_wrapper(&rig);
        rig.spawn(&wrapper, &[]);
        assert_eq!(rig.wait_exit(), 139);
    }

    #[test]
    fn a_rank_exiting_during_a_forward_keeps_its_own_status() {
        let mut rig = Rig::new();
        rig.put("onsig.0", "7");
        start_two_ranks(&mut rig);

        rig.signal(rig.pid(), "TERM");
        rig.wait_for_lines("got.1", 1);
        rig.release();
        assert_eq!(rig.wait_exit(), 7);
    }

    #[test]
    fn an_exited_rank_is_not_signalled_again() {
        let mut rig = Rig::new();
        rig.log_waits();
        rig.put("onsig.0", "0");
        start_two_ranks(&mut rig);

        rig.signal(rig.pid(), "TERM");
        // The wrapper only waits on rank 1 once rank 0 is reaped and dropped.
        rig.wait_for_wait_on(rig.rank_pid(1));
        // Two TERMs arriving before the rank's trap runs would coalesce into one.
        rig.wait_for_lines("got.1", 1);
        rig.signal(rig.pid(), "TERM");
        rig.wait_for_lines("got.1", 2);

        let to_dead = rig
            .sent()
            .into_iter()
            .filter(|(_, pid)| *pid == rig.rank_pid(0))
            .count();
        assert_eq!(to_dead, 1, "{:?}", rig.sent());
        rig.release();
        assert_eq!(rig.wait_exit(), 0);
    }

    /// Each rank leaves when its own `go.<rank>` appears, with `code.<rank>`.
    const EXIT_WHEN_ITS_GO_APPEARS: &str = r#"while [ ! -e "$D/go.$N" ]; do sleep 0.02; done
exit $(cat "$D/code.$N" 2>/dev/null || echo 0)"#;

    /// Rank 1 exits with 3 while rank 0 keeps running; a TERM then reaches only
    /// rank 0, and the wrapper still reports the worst status.
    fn assert_no_signal_to_a_rank_that_exited_first(
        rig: &mut Rig,
        wrapper: &str,
        env: &[(&str, &str)],
    ) {
        rig.write_rank("", EXIT_WHEN_ITS_GO_APPEARS);
        rig.put("code.1", "3");
        rig.spawn(wrapper, env);
        rig.wait_for("ready.0");
        rig.wait_for("ready.1");

        let exited = rig.rank_pid(1);
        rig.put("go.1", "");
        let gone = format!("/proc/{exited}");
        for _ in 0..POLLS {
            if !std::path::Path::new(&gone).exists() {
                break;
            }
            sleep(TICK);
        }
        assert!(
            !std::path::Path::new(&gone).exists(),
            "{}",
            rig.diagnostics()
        );

        rig.signal(rig.pid(), "TERM");
        rig.wait_for_lines("got.0", 1);
        rig.put("go.0", "");
        assert_eq!(rig.wait_exit(), 3, "{}", rig.diagnostics());

        let sent = rig.sent();
        assert!(
            sent.contains(&("TERM".to_string(), rig.rank_pid(0))),
            "{sent:?}"
        );
        assert!(
            sent.iter().all(|(_, pid)| *pid != exited),
            "signalled the exited rank {exited}: {sent:?}"
        );
    }

    #[test]
    fn a_rank_that_exited_first_out_of_order_is_not_signalled_again() {
        let mut rig = Rig::new();
        let wrapper = two_rank_wrapper(&rig);
        assert_no_signal_to_a_rank_that_exited_first(&mut rig, &wrapper, &[]);
    }

    #[test]
    fn a_pmix_rank_that_exited_first_is_not_signalled_again() {
        let mut rig = Rig::new();
        let envs = [HashMap::new(), HashMap::new()];
        let wrapper =
            build_multi_task_pmix_wrapper(&rig.rank_path(), 2, &envs, None).expect("pmix wrapper");
        assert_no_signal_to_a_rank_that_exited_first(&mut rig, &wrapper, &[]);
    }

    #[test]
    fn a_labelled_rank_that_exited_first_is_not_signalled_again() {
        let mut rig = Rig::new();
        let wrapper = two_rank_wrapper(&rig);
        assert_no_signal_to_a_rank_that_exited_first(&mut rig, &wrapper, &[("SPUR_LABEL", "1")]);
    }

    /// Lowers the wrapper's process limit to one, so that any fork it attempts
    /// fails. Not enforced for root, so the caller skips there.
    fn forbid_forks(pid: u32) {
        let one = libc::rlimit {
            rlim_cur: 1,
            rlim_max: 1,
        };
        // SAFETY: prlimit only reads the struct it is given and passes no old limit back.
        let set = unsafe {
            libc::prlimit(
                pid as libc::pid_t,
                libc::RLIMIT_NPROC,
                &one,
                std::ptr::null_mut(),
            )
        };
        assert_eq!(set, 0, "prlimit: {}", std::io::Error::last_os_error());
    }

    fn assert_a_signal_needs_no_fork(env: &[(&str, &str)]) {
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } == 0 {
            eprintln!("skipped: RLIMIT_NPROC is not enforced for root");
            return;
        }
        let mut rig = Rig::new();
        let wrapper = two_rank_wrapper(&rig);
        rig.spawn(&wrapper, env);
        rig.wait_for("ready.0");
        rig.wait_for("ready.1");

        forbid_forks(rig.pid());
        rig.signal(rig.pid(), "TERM");

        rig.wait_for_lines("got.0", 1);
        rig.wait_for_lines("got.1", 1);
        assert!(!rig.read("err").contains("fork"), "{}", rig.diagnostics());
        rig.assert_sent_once("TERM", &[0, 1]);
    }

    #[test]
    fn forwarding_a_signal_needs_no_fork() {
        assert_a_signal_needs_no_fork(&[]);
    }

    #[test]
    fn forwarding_a_signal_needs_no_fork_with_labelled_ranks() {
        assert_a_signal_needs_no_fork(&[("SPUR_LABEL", "1")]);
    }

    /// The text of the shell function `name` in the forwarding preamble.
    fn preamble_function(name: &str) -> String {
        let preamble = forwarding_preamble();
        let start = preamble
            .find(&format!("{name}() {{\n"))
            .unwrap_or_else(|| panic!("no {name} in the preamble"));
        let rest = &preamble[start..];
        rest[..rest.find("\n}\n").expect("function end") + 3].to_string()
    }

    #[test]
    fn the_signal_path_runs_only_builtins() {
        for name in [
            "_spur_on_signal",
            "_spur_flush",
            "_spur_pending",
            "_spur_forward_pass",
            "_spur_is_child",
        ] {
            let body = preamble_function(name).replace("$((", "").replace("||", "");
            for forbidden in ["$(", "`", "|", "<(", ">(", "sleep", "grep", "cat "] {
                assert!(
                    !body.contains(forbidden),
                    "{name} contains {forbidden}:\n{body}"
                );
            }
        }
    }

    #[test]
    fn without_a_usable_proc_every_recorded_rank_is_signalled() {
        let mut rig = Rig::new();
        let degraded = "_spur_proc_ok() { return 1; }\n";
        let env = rig.read("env.sh");
        rig.put("env.sh", &format!("{env}{degraded}"));
        rig.write_rank("", EXIT_WHEN_ITS_GO_APPEARS);
        let wrapper = two_rank_wrapper(&rig);
        rig.spawn(&wrapper, &[]);
        rig.wait_for("ready.0");
        rig.wait_for("ready.1");
        rig.put("go.1", "");
        rig.wait_for_rank_exit(1);

        rig.signal(rig.pid(), "TERM");
        rig.wait_for_lines("got.0", 1);
        rig.put("go.0", "");
        assert_eq!(rig.wait_exit(), 0, "{}", rig.diagnostics());
        rig.assert_sent_once("TERM", &[0, 1]);
    }

    #[test]
    fn pmix_wrapper_forwards_too() {
        let mut rig = Rig::new();
        let envs = [HashMap::new(), HashMap::new()];
        let wrapper =
            build_multi_task_pmix_wrapper(&rig.rank_path(), 2, &envs, None).expect("pmix wrapper");
        rig.spawn(&wrapper, &[]);
        rig.wait_for("ready.0");
        rig.wait_for("ready.1");

        rig.signal(rig.pid(), "TERM");
        rig.wait_for_lines("got.0", 1);
        rig.wait_for_lines("got.1", 1);
        assert!(rig.alive());
        assert_eq!(rig.read("got.0"), "TERM\n");
        assert_eq!(rig.read("got.1"), "TERM\n");

        rig.release();
        assert_eq!(rig.wait_exit(), 0);
    }

    /// Written by a child process: a file this process held open for writing
    /// while another test thread forked would fail to exec with ETXTBSY.
    fn put_executable(rig: &Rig, name: &str, contents: &str) {
        let path = rig.path(name);
        let status = Command::new("/bin/bash")
            .arg("-c")
            .arg("printf '%s' \"$1\" > \"$2\" && chmod +x \"$2\"")
            .arg("put")
            .arg(contents)
            .arg(&path)
            .status()
            .expect("write executable");
        assert!(status.success());
    }

    fn wait_for_seds(rig: &Rig, count: usize) -> Vec<u32> {
        for _ in 0..POLLS {
            let seds: Vec<u32> = rig
                .group_members()
                .into_iter()
                .filter(|(_, comm)| comm == "sed")
                .map(|(pid, _)| pid)
                .collect();
            if seds.len() == count {
                return seds;
            }
            sleep(TICK);
        }
        panic!("never saw {count} label processes\n{}", rig.diagnostics());
    }

    #[test]
    fn labelled_ranks_survive_a_stop_signal() {
        let mut rig = Rig::new();
        rig.write_rank(
            "for i in 1 2 3 4 5; do echo line$i; sleep 0.02; done; exit 0",
            WAIT_FOR_GO,
        );
        let wrapper = two_rank_wrapper(&rig);
        rig.spawn(&wrapper, &[("SPUR_LABEL", "1")]);
        rig.wait_for("ready.0");
        rig.wait_for("ready.1");

        let seds = wait_for_seds(&rig, 2);
        // Filters first: once the wrapper is told, the ranks may finish and
        // the filters go with them.
        for sed in seds {
            rig.signal(sed, "TERM");
        }
        rig.signal(rig.pid(), "TERM");

        assert_eq!(rig.wait_exit(), 0, "{}", rig.diagnostics());
        let out = rig.read("out");
        for rank in 0..2 {
            for line in 1..=5 {
                let want = format!("[{rank}] line{line}\n");
                assert!(out.contains(&want), "missing {want:?} in\n{out}");
            }
        }
    }

    const PRINT_THEN_WAIT_FOR_GO: &str =
        r#"echo "live$N"; while [ ! -e "$D/go" ]; do sleep 0.02; done; exit 0"#;

    fn wait_for_output(rig: &Rig, wanted: &[String]) {
        for _ in 0..POLLS {
            let out = rig.read("out");
            if wanted.iter().all(|line| out.contains(line.as_str())) {
                return;
            }
            sleep(TICK);
        }
        panic!("{wanted:?} never reached the output\n{}", rig.diagnostics());
    }

    fn assert_labelled_output_is_live(
        rig: &mut Rig,
        wrapper: &str,
        env: &[(&str, &str)],
        ranks: u32,
    ) {
        rig.write_rank("", PRINT_THEN_WAIT_FOR_GO);
        rig.spawn(wrapper, env);
        let wanted: Vec<String> = (0..ranks).map(|r| format!("[{r}] live{r}\n")).collect();
        wait_for_output(rig, &wanted);
        assert!(rig.alive(), "the ranks are still blocked");

        rig.release();
        assert_eq!(rig.wait_exit(), 0, "{}", rig.diagnostics());
    }

    #[test]
    fn labelled_output_is_live_while_the_rank_runs() {
        let mut rig = Rig::new();
        let wrapper = build_multi_task_wrapper(&rig.rank_path(), 1, None);
        assert_labelled_output_is_live(&mut rig, &wrapper, &[("SPUR_LABEL", "1")], 1);
    }

    #[test]
    fn labelled_output_is_live_for_two_ranks() {
        let mut rig = Rig::new();
        let wrapper = two_rank_wrapper(&rig);
        assert_labelled_output_is_live(&mut rig, &wrapper, &[("SPUR_LABEL", "1")], 2);
    }

    #[test]
    fn labelled_output_is_live_for_the_pmix_wrapper() {
        let mut rig = Rig::new();
        let envs = [HashMap::new(), HashMap::new()];
        let wrapper =
            build_multi_task_pmix_wrapper(&rig.rank_path(), 2, &envs, None).expect("pmix wrapper");
        assert_labelled_output_is_live(&mut rig, &wrapper, &[("SPUR_LABEL", "1")], 2);
    }

    #[test]
    fn labelled_output_is_live_for_a_single_rank() {
        let mut rig = Rig::new();
        let wrapper = build_single_task_wrapper(&rig.rank_path(), 0, None, true, false);
        assert_labelled_output_is_live(&mut rig, &wrapper, &[], 1);
    }

    #[test]
    fn labelled_output_written_before_a_kill_survives() {
        let mut rig = Rig::new();
        rig.write_rank(
            "",
            r#"for i in 1 2 3 4 5; do echo "line$i"; done; touch "$D/printed.$N"; sleep 600"#,
        );
        let wrapper = two_rank_wrapper(&rig);
        rig.spawn(&wrapper, &[("SPUR_LABEL", "1")]);
        rig.wait_for("printed.0");
        rig.wait_for("printed.1");
        let seds = wait_for_seds(&rig, 2);

        // Give a live filter time to pass the lines on; a buffering one never does.
        let wanted: Vec<String> = (0..2).map(|r| format!("[{r}] line5\n")).collect();
        for _ in 0..POLLS {
            let out = rig.read("out");
            if wanted.iter().all(|line| out.contains(line.as_str())) {
                break;
            }
            sleep(TICK);
        }

        for sed in seds {
            rig.signal(sed, "KILL");
        }
        for rank in 0..2 {
            rig.signal(rig.rank_pid(rank), "KILL");
        }
        rig.wait_exit();

        let out = rig.read("out");
        for rank in 0..2 {
            for line in 1..=5 {
                let want = format!("[{rank}] line{line}\n");
                assert!(out.contains(&want), "missing {want:?} in\n{out}");
            }
        }
    }

    #[test]
    fn labelled_output_is_complete_when_ranks_exit() {
        let mut rig = Rig::new();
        // Only rank 0 is chatty: two filters flushing 4 KiB blocks into one
        // file can split each other's lines.
        rig.write_rank("", "[ $N = 0 ] && seq 1 3000; exit 0");
        let wrapper = two_rank_wrapper(&rig);
        rig.spawn(&wrapper, &[("SPUR_LABEL", "1")]);
        assert_eq!(rig.wait_exit(), 0, "{}", rig.diagnostics());
        rig.kill_group();

        let out = rig.read("out");
        let numbers: Vec<u32> = out
            .lines()
            .filter_map(|l| l.strip_prefix("[0] "))
            .filter_map(|n| n.parse().ok())
            .collect();
        assert_eq!(numbers, (1..=3000).collect::<Vec<u32>>());
    }

    #[test]
    fn the_wrapper_outlives_a_label_filter_that_has_not_drained() {
        let mut rig = Rig::new();
        rig.write_rank(
            "",
            "while [ ! -e \"$D/go\" ]; do sleep 0.02; done; echo payload; exit 0",
        );
        let wrapper = two_rank_wrapper(&rig);
        rig.spawn(&wrapper, &[("SPUR_LABEL", "1")]);
        rig.wait_for("ready.0");
        rig.wait_for("ready.1");
        let seds = wait_for_seds(&rig, 2);
        // A stopped filter cannot read what its rank is about to write.
        for sed in &seds {
            rig.signal(*sed, "STOP");
        }

        rig.release();
        for rank in 0..2 {
            let proc = format!("/proc/{}", rig.rank_pid(rank));
            for _ in 0..POLLS {
                if !PathBuf::from(&proc).exists() {
                    break;
                }
                sleep(TICK);
            }
        }
        for _ in 0..30 {
            assert!(rig.alive(), "the wrapper left before its filters drained");
            sleep(TICK);
        }
        assert_eq!(rig.read("out"), "");

        for sed in &seds {
            rig.signal(*sed, "CONT");
        }
        assert_eq!(rig.wait_exit(), 0, "{}", rig.diagnostics());
        let out = rig.read("out");
        assert!(out.contains("[0] payload\n"), "{out}");
        assert!(out.contains("[1] payload\n"), "{out}");
    }

    /// A live process that is not the wrapper's child, ended on drop.
    struct Stranger(Child);

    impl Drop for Stranger {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[test]
    fn the_drain_does_not_poll_a_pid_that_is_not_the_wrappers_child() {
        let stranger = Stranger(
            Command::new("sleep")
                .arg("600")
                .stdin(Stdio::null())
                .spawn()
                .expect("spawn stranger"),
        );
        let mut rig = Rig::new();
        let wrapper = format!(
            "#!/bin/bash\nset +eu\n{}_SPUR_SEDS=({})\n{}",
            forwarding_preamble(),
            stranger.0.id(),
            forwarding_wait()
        );
        rig.spawn(&wrapper, &[]);
        assert_eq!(rig.wait_exit(), 0, "{}", rig.diagnostics());
        assert_eq!(rig.read("err"), "");
    }

    #[test]
    fn labelled_ranks_leave_stderr_empty() {
        let mut rig = Rig::new();
        rig.write_rank("", "echo hi; exit 0");
        let wrapper = build_multi_task_wrapper(&rig.rank_path(), 3, None);
        rig.spawn(&wrapper, &[("SPUR_LABEL", "1")]);
        assert_eq!(rig.wait_exit(), 0);
        assert_eq!(rig.read("err"), "");
        assert_eq!(rig.read("out").lines().count(), 3);
    }

    #[test]
    fn errexit_in_the_environment_does_not_end_the_wrapper() {
        let mut rig = Rig::new();
        rig.put("code.0", "2");
        rig.put("code.1", "7");
        rig.release();
        let wrapper = two_rank_wrapper(&rig);
        rig.spawn(&wrapper, &[("SHELLOPTS", "errexit")]);
        assert_eq!(rig.wait_exit(), 7, "{}", rig.diagnostics());
    }

    #[test]
    fn nounset_in_the_environment_does_not_end_the_wrapper() {
        let mut rig = Rig::new();
        rig.put("code.0", "2");
        rig.put("code.1", "7");
        rig.release();
        let wrapper = two_rank_wrapper(&rig);
        rig.spawn(&wrapper, &[("SHELLOPTS", "errexit:nounset")]);
        assert_eq!(rig.wait_exit(), 7, "{}", rig.diagnostics());
    }

    #[test]
    fn an_mpi_env_script_cannot_turn_errexit_or_nounset_back_on() {
        let builders: [(&str, WrapperBuilder); 3] = [
            (
                "single",
                Box::new(|path| build_single_task_wrapper(path, 0, None, false, true)),
            ),
            (
                "pmix",
                Box::new(|path| {
                    let envs = [HashMap::new(), HashMap::new()];
                    build_multi_task_pmix_wrapper(path, 2, &envs, None).expect("pmix wrapper")
                }),
            ),
            (
                "mpirun",
                Box::new(|path| build_mpi_mpirun_wrapper(&format!("bash {path}"), 2, true)),
            ),
        ];
        for (name, build) in builders {
            let mut rig = Rig::new();
            fs::create_dir_all(rig.path("spur/mpi")).expect("mpi dir");
            rig.put("spur/mpi/env.sh", "set -eu\n");
            rig.put("code.0", "3");
            rig.release();
            let mpirun = mpirun_standin(&rig);
            rig.spawn(&build(&rig.rank_path()), &[("SPUR_MPIRUN", &mpirun)]);
            assert_eq!(rig.wait_exit(), 3, "{name}\n{}", rig.diagnostics());
        }
    }

    #[test]
    fn a_bad_cpu_list_for_a_later_rank_stops_the_ranks_already_started() {
        let mut rig = Rig::new();
        let (fifo, path) = hold_later_ranks(&rig);
        put_executable(&rig, "bin/taskset", "#!/bin/bash\nshift 2\nexec \"$@\"\n");
        let env = HashMap::from([("SPUR_CPU_BIND".to_string(), "map_cpu:0".to_string())]);
        let wrapper = build_multi_task_wrapper(&rig.rank_path(), 2, Some(&env));
        rig.spawn(&wrapper, &[("SPUR_JOB_GPUS", "0,1"), ("PATH", &path)]);
        rig.wait_for("ready.0");
        rig.wait_for("reached");

        drop(
            fs::OpenOptions::new()
                .write(true)
                .open(&fifo)
                .expect("open gate"),
        );
        rig.wait_for_lines("got.0", 1);
        assert!(rig.alive(), "the wrapper must wait for the rank it stopped");
        assert!(!rig.path("ready.1").exists());

        rig.release();
        assert_eq!(rig.wait_exit(), 1, "{}", rig.diagnostics());
        assert_eq!(rig.read("got.0"), "TERM\n");
        rig.assert_sent_once("TERM", &[0]);
        assert!(
            rig.read("err").contains("map_cpu: rank 1 exceeds CPU map"),
            "{}",
            rig.diagnostics()
        );
    }

    fn assert_wrapper_execs_the_rank(wrapper: impl Fn(&str) -> String) {
        let mut rig = Rig::new();
        rig.write_rank("", ":");
        let script = wrapper(&rig.rank_path());
        rig.spawn(&script, &[]);
        let pid = rig.pid();
        assert_eq!(rig.wait_exit(), 0, "{}", rig.diagnostics());
        assert_eq!(rig.read("pid.0").trim(), pid.to_string());
    }

    #[test]
    fn single_rank_without_label_execs() {
        assert_wrapper_execs_the_rank(|path| {
            build_single_task_wrapper(path, 0, None, false, false)
        });
    }

    #[test]
    fn single_rank_with_mpi_execs_after_the_preamble() {
        assert_wrapper_execs_the_rank(|path| build_single_task_wrapper(path, 0, None, false, true));
    }

    /// `mpirun` stand-in that becomes the rank stand-in, so its pid is the rank's.
    fn mpirun_standin(rig: &Rig) -> String {
        let rank = rig.rank_path();
        put_executable(
            rig,
            "mpirun.sh",
            &format!("#!/bin/bash\nexec bash \"{rank}\"\n"),
        );
        format!("{}/mpirun.sh", rig.dir_str())
    }

    #[test]
    fn mpirun_driver_execs_mpirun() {
        for label in ["0", "1"] {
            let mut rig = Rig::new();
            rig.write_rank("", ":");
            let mpirun = mpirun_standin(&rig);
            let wrapper = build_mpi_mpirun_wrapper("true", 2, true);
            rig.spawn(&wrapper, &[("SPUR_MPIRUN", &mpirun), ("SPUR_LABEL", label)]);
            let pid = rig.pid();
            assert_eq!(rig.wait_exit(), 0, "{}", rig.diagnostics());
            assert_eq!(rig.read("pid.0").trim(), pid.to_string(), "label={label}");
        }
    }

    #[test]
    fn single_rank_with_label_forwards() {
        let mut rig = Rig::new();
        rig.put("code.0", "5");
        let wrapper = build_single_task_wrapper(&rig.rank_path(), 0, None, true, false);
        rig.spawn(&wrapper, &[]);
        rig.wait_for("ready.0");

        rig.signal(rig.pid(), "TERM");
        rig.wait_for_lines("got.0", 1);
        rig.release();

        assert_eq!(rig.wait_exit(), 5, "{}", rig.diagnostics());
        assert_eq!(rig.read("got.0"), "TERM\n");
        rig.assert_sent_once("TERM", &[0]);
    }

    const READ_ONE_LINE: &str = r#"read -r line; echo "$line" > "$D/line"; exit 0"#;

    #[test]
    fn single_labelled_rank_keeps_the_wrappers_stdin() {
        let mut rig = Rig::new();
        rig.write_rank("", READ_ONE_LINE);
        rig.feed_stdin("hello\n");
        let wrapper = build_single_task_wrapper(&rig.rank_path(), 0, None, true, false);
        rig.spawn(&wrapper, &[]);
        assert_eq!(rig.wait_exit(), 0, "{}", rig.diagnostics());
        assert_eq!(rig.read("line"), "hello\n");
    }

    /// Signals a rank without a handler ends on, with the wrapper status it yields.
    const HANDLERLESS_ENDS: [(&str, i32); 2] = [("INT", 130), ("QUIT", 131)];

    #[test]
    fn single_labelled_rank_ends_on_a_forwarded_int_or_quit() {
        for (signal, status) in HANDLERLESS_ENDS {
            let mut rig = Rig::new();
            rig.write_bare_rank();
            rig.context = format!("single labelled rank, {signal}");
            let wrapper = build_single_task_wrapper(&rig.rank_path(), 0, None, true, false);
            rig.spawn(&wrapper, &[]);
            rig.wait_for("ready.0");
            rig.assert_int_and_quit_not_ignored(0);
            rig.signal(rig.pid(), signal);
            assert_eq!(rig.wait_exit(), status, "{}", rig.diagnostics());
        }
    }

    #[test]
    fn multi_rank_wrappers_end_handlerless_ranks_on_a_forwarded_int_or_quit() {
        let wrappers: [(&str, WrapperBuilder); 3] = [
            (
                "0",
                Box::new(|path| build_multi_task_wrapper(path, 2, None)),
            ),
            (
                "1",
                Box::new(|path| build_multi_task_wrapper(path, 2, None)),
            ),
            (
                "0",
                Box::new(|path| {
                    let envs = [HashMap::new(), HashMap::new()];
                    build_multi_task_pmix_wrapper(path, 2, &envs, None).expect("pmix wrapper")
                }),
            ),
        ];
        for (index, (label, build)) in wrappers.iter().enumerate() {
            for (signal, status) in HANDLERLESS_ENDS {
                let mut rig = Rig::new();
                rig.write_bare_rank();
                rig.context = format!("multi-rank wrapper #{index}, {signal}, label={label}");
                rig.spawn(&build(&rig.rank_path()), &[("SPUR_LABEL", label)]);
                rig.wait_for("ready.0");
                rig.wait_for("ready.1");
                rig.assert_int_and_quit_not_ignored(0);
                rig.assert_int_and_quit_not_ignored(1);
                rig.signal(rig.pid(), signal);
                assert_eq!(rig.wait_exit(), status, "{}", rig.diagnostics());
            }
        }
    }

    /// A wrapper that believes it is PID 1 must keep running and forward,
    /// since an exec'd program would be PID 1 and drop unhandled signals.
    fn assert_init_wrapper_forwards(build: impl Fn(&Rig) -> (String, Vec<(&'static str, String)>)) {
        let mut rig = Rig::new();
        rig.pose_as_init();
        rig.put("code.0", "5");
        let (wrapper, env) = build(&rig);
        let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
        rig.spawn(&wrapper, &env);
        rig.wait_for("ready.0");
        assert_ne!(rig.rank_pid(0), rig.pid(), "the wrapper must not exec");

        rig.signal(rig.pid(), "TERM");
        rig.wait_for_lines("got.0", 1);
        rig.release();

        assert_eq!(rig.wait_exit(), 5, "{}", rig.diagnostics());
        assert_eq!(rig.read("got.0"), "TERM\n");
        rig.assert_sent_once("TERM", &[0]);
    }

    #[test]
    fn single_rank_as_init_forwards() {
        for mpi in [false, true] {
            assert_init_wrapper_forwards(|rig| {
                (
                    build_single_task_wrapper(&rig.rank_path(), 0, None, false, mpi),
                    Vec::new(),
                )
            });
        }
    }

    #[test]
    fn mpirun_driver_as_init_forwards() {
        assert_init_wrapper_forwards(|rig| {
            (
                build_mpi_mpirun_wrapper("true", 2, true),
                vec![("SPUR_MPIRUN", mpirun_standin(rig))],
            )
        });
    }

    #[test]
    fn single_rank_as_init_keeps_stdin_and_default_int_quit() {
        let mut rig = Rig::new();
        rig.pose_as_init();
        rig.write_rank("", READ_ONE_LINE);
        rig.feed_stdin("hello\n");
        let wrapper = build_single_task_wrapper(&rig.rank_path(), 0, None, false, false);
        rig.spawn(&wrapper, &[]);
        assert_eq!(rig.wait_exit(), 0, "{}", rig.diagnostics());
        assert_eq!(rig.read("line"), "hello\n");

        for (signal, status) in HANDLERLESS_ENDS {
            let mut rig = Rig::new();
            rig.pose_as_init();
            rig.write_bare_rank();
            rig.context = format!("single rank as init, {signal}");
            let wrapper = build_single_task_wrapper(&rig.rank_path(), 0, None, false, false);
            rig.spawn(&wrapper, &[]);
            rig.wait_for("ready.0");
            rig.assert_int_and_quit_not_ignored(0);
            rig.signal(rig.pid(), signal);
            assert_eq!(rig.wait_exit(), status, "{}", rig.diagnostics());
        }
    }
}
