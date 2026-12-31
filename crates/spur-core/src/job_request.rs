// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Builds a new job spec from what a submitter asked for, with the defaults every submitter shares
//! and the stateless validator.

use crate::job::{JobOrigin, JobSpec};
use crate::job_validate::{validate, SpecError};

/// The `sleep infinity` holder a salloc allocation runs on its nodes.
pub const HOLD_SCRIPT: &str = "#!/bin/bash\nsleep infinity\n";

/// What a submission runs. It sets every launch flag of the spec, so the spec always classifies as
/// the kind its work says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Work {
    /// A script the nodes run. An empty one is no script, and the job is refused.
    Batch { script: String, args: Vec<String> },
    /// Nodes held for salloc's shell and the steps it launches.
    Salloc,
    /// Nodes held for srun's own steps. Only srun's fallback dispatch to virtual nodes runs
    /// `script`, which carries the command.
    Srun { script: String, pty: bool },
    /// Scriptless work outside an allocation, such as a SpurJob.
    Workload { argv: Vec<String> },
}

/// How big the job is, as asked. `None` and zero both mean "not given".
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Sizing {
    pub nodes: Option<u32>,
    pub ntasks: Option<u32>,
    pub ntasks_per_node: Option<u32>,
    pub cpus_per_task: Option<u32>,
}

/// Memory in MB, in the one form the submitter settled on. Zero means "not given".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Memory {
    PerNode(u64),
    PerCpu(u64),
    PerGpu(u64),
}

/// A submission before the shared defaults.
#[derive(Debug, Clone)]
pub struct JobRequest {
    pub work: Work,
    pub sizing: Sizing,
    pub memory: Option<Memory>,
    /// Every other field, as the submitter set it. What it says about launch, sizing and memory is
    /// ignored in favor of the fields above.
    pub spec: JobSpec,
}

impl JobRequest {
    pub fn new(work: Work) -> Self {
        Self {
            work,
            sizing: Sizing::default(),
            memory: None,
            spec: JobSpec {
                // Not given: the agent gives such a job a scratch directory of its own.
                work_dir: String::new(),
                ..Default::default()
            },
        }
    }

    /// Apply the shared defaults, set the launch flags from the work, and validate: what a client
    /// does before it submits.
    pub fn into_spec(self) -> Result<JobSpec, SpecError> {
        let spec = self.build();
        validate(&spec)?;
        Ok(spec)
    }

    /// [`Self::into_spec`] without the rules, for a submitter that passes on the controller's own
    /// refusal: REST, whose refused submits are audited there, and the Kubernetes operator.
    pub fn build(self) -> JobSpec {
        let Self {
            work,
            sizing,
            memory,
            mut spec,
        } = self;
        sizing.apply(&mut spec);
        apply_memory(memory, &mut spec);
        work.apply(&mut spec);
        // Only the Kubernetes operator names another origin.
        spec.origin.get_or_insert(JobOrigin::Client);
        spec
    }
}

impl Sizing {
    fn apply(self, spec: &mut JobSpec) {
        let given = |value: Option<u32>| value.filter(|&n| n > 0);
        let nodes = given(self.nodes).unwrap_or(1);
        let ntasks_per_node = given(self.ntasks_per_node);
        let cpus_per_task = given(self.cpus_per_task);

        spec.num_nodes = nodes;
        spec.num_tasks = effective_ntasks(given(self.ntasks), ntasks_per_node, nodes);
        spec.tasks_per_node = ntasks_per_node;
        spec.cpus_per_task = cpus_per_task.unwrap_or(1);
        // Left for the controller to size: a partition's `def_cpu_per_gpu` may apply.
        spec.cpus_per_task_unset = cpus_per_task.is_none();
    }
}

fn apply_memory(memory: Option<Memory>, spec: &mut JobSpec) {
    let given = |mb: u64| (mb > 0).then_some(mb);
    let (per_node, per_cpu, per_gpu) = match memory {
        None => (None, None, None),
        Some(Memory::PerNode(mb)) => (given(mb), None, None),
        Some(Memory::PerCpu(mb)) => (None, given(mb), None),
        Some(Memory::PerGpu(mb)) => (None, None, given(mb)),
    };
    spec.memory_per_node_mb = per_node;
    spec.memory_per_cpu_mb = per_cpu;
    spec.memory_per_gpu_mb = per_gpu;
}

impl Work {
    fn apply(self, spec: &mut JobSpec) {
        let script = |script: String| (!script.is_empty()).then_some(script);
        spec.script = None;
        spec.script_args = Vec::new();
        spec.argv = Vec::new();
        spec.interactive = false;
        spec.srun_job = false;
        spec.pty = false;
        spec.client_keepalive = false;
        match self {
            Self::Batch { script: body, args } => {
                spec.script = script(body);
                spec.script_args = args;
            }
            Self::Salloc => {
                spec.script = script(HOLD_SCRIPT.to_owned());
                spec.interactive = true;
                spec.client_keepalive = true;
            }
            Self::Srun { script: body, pty } => {
                spec.script = script(body);
                spec.srun_job = true;
                spec.pty = pty;
                spec.client_keepalive = true;
            }
            Self::Workload { argv } => spec.argv = argv,
        }
    }
}

/// Slurm allocates one task per node unless `-n` is given, so the default
/// scales with `-N` instead of being a fixed 1. `--ntasks-per-node=K` raises
/// that default to `nodes * K`, keeping `SLURM_NTASKS` and accounting in step
/// with the number of tasks actually launched.
pub fn effective_ntasks(ntasks: Option<u32>, ntasks_per_node: Option<u32>, nodes: u32) -> u32 {
    if let Some(n) = ntasks {
        return n;
    }
    // Zero tasks-per-node means "unset" everywhere downstream.
    match ntasks_per_node.filter(|&k| k > 0) {
        Some(k) => nodes.saturating_mul(k),
        None => nodes,
    }
}

/// A `--mem*` value that is not a number of KB, MB or GB.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum InvalidMemory {
    #[error("invalid memory value")]
    Whole(#[from] std::num::ParseIntError),
    #[error("invalid memory value")]
    Fraction(#[from] std::num::ParseFloatError),
}

/// Megabytes in `"4G"`, `"512M"`, `"1024K"` or a plain number of MB. Only GB may be fractional.
pub fn parse_memory_mb(value: &str) -> Result<u64, InvalidMemory> {
    let value = value.trim();
    if let Some(gb) = value.strip_suffix(['G', 'g']) {
        return Ok((gb.parse::<f64>()? * 1024.0) as u64);
    }
    if let Some(kb) = value.strip_suffix(['K', 'k']) {
        return Ok(kb.parse::<u64>()? / 1024);
    }
    Ok(value.strip_suffix(['M', 'm']).unwrap_or(value).parse()?)
}

/// The request every submitter's tests express in their own input form, so a field one of them
/// maps differently shows up as a different spec.
#[cfg(any(test, feature = "launch-contract"))]
pub fn reference_request(work: Work) -> JobRequest {
    JobRequest {
        sizing: Sizing {
            nodes: Some(2),
            ntasks: Some(4),
            ntasks_per_node: None,
            cpus_per_task: Some(2),
        },
        memory: Some(Memory::PerNode(8192)),
        spec: JobSpec {
            name: "reference".into(),
            partition: Some("batch".into()),
            account: Some("research".into()),
            time_limit: Some(chrono::Duration::minutes(90)),
            work_dir: "/tmp".into(),
            ..Default::default()
        },
        ..JobRequest::new(work)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::launch_kind::{AllocationOrigin, LaunchFlags, LaunchKind};
    use crate::time_limit::TimeLimitError;

    fn batch() -> Work {
        Work::Batch {
            script: "#!/bin/bash\ntrue\n".into(),
            args: Vec::new(),
        }
    }

    fn sized(sizing: Sizing) -> JobSpec {
        let mut request = JobRequest::new(batch());
        request.sizing = sizing;
        request.into_spec().expect("a valid request")
    }

    #[test]
    fn every_work_builds_a_spec_of_its_kind() {
        let srun = |pty| Work::Srun {
            script: "hostname".into(),
            pty,
        };
        let works = [
            (batch(), LaunchKind::Batch),
            (
                Work::Salloc,
                LaunchKind::Allocation(AllocationOrigin::Salloc),
            ),
            (
                srun(false),
                LaunchKind::Allocation(AllocationOrigin::Srun { pty: false }),
            ),
            (
                srun(true),
                LaunchKind::Allocation(AllocationOrigin::Srun { pty: true }),
            ),
            (
                Work::Workload {
                    argv: vec!["true".into()],
                },
                LaunchKind::Workload,
            ),
        ];
        assert_eq!(works.len(), LaunchKind::ALL.len(), "one work per kind");
        for (work, kind) in works {
            let spec = reference_request(work).into_spec().expect("a valid spec");
            assert_eq!(spec.launch_kind(), kind);
            assert_eq!(LaunchFlags::from(&spec).contradiction(), None, "{kind:?}");
            assert_eq!(spec.client_keepalive, kind.client_attached(), "{kind:?}");
        }
    }

    #[test]
    fn a_request_is_a_clients_unless_its_submitter_says_otherwise() {
        let built = |claim| {
            let mut request = reference_request(batch());
            request.spec.origin = claim;
            request.build().origin
        };
        assert_eq!(built(None), Some(JobOrigin::Client));
        let operator = Some(JobOrigin::K8sOperator);
        assert_eq!(built(operator), operator);
    }

    #[test]
    fn a_batch_script_keeps_its_arguments() {
        let spec = JobRequest::new(Work::Batch {
            script: "echo $1".into(),
            args: vec!["one".into()],
        })
        .into_spec()
        .expect("a valid request");
        assert_eq!(spec.script.as_deref(), Some("echo $1"));
        assert_eq!(spec.script_args, ["one"]);
    }

    #[test]
    fn a_request_with_nothing_to_run_is_refused() {
        let empty_script = Work::Batch {
            script: String::new(),
            args: Vec::new(),
        };
        for work in [empty_script, Work::Workload { argv: Vec::new() }] {
            assert_eq!(
                JobRequest::new(work).into_spec().expect_err("refused"),
                SpecError::MissingCommand
            );
        }
    }

    #[test]
    fn an_unsized_request_is_one_task_on_one_node_with_cpus_left_to_the_controller() {
        let spec = sized(Sizing::default());
        assert_eq!((spec.num_nodes, spec.num_tasks), (1, 1));
        assert_eq!(spec.tasks_per_node, None);
        assert_eq!(spec.cpus_per_task, 1);
        assert!(spec.cpus_per_task_unset);
        assert_eq!(spec.to_wire().cpus_per_task, 0);
    }

    #[test]
    fn a_zero_size_means_not_given() {
        let zero = sized(Sizing {
            nodes: Some(0),
            ntasks: Some(0),
            ntasks_per_node: Some(0),
            cpus_per_task: Some(0),
        });
        assert_eq!(
            serde_json::to_value(&zero).unwrap(),
            serde_json::to_value(sized(Sizing::default())).unwrap()
        );
        assert!(zero.cpus_per_task_unset);
    }

    #[test]
    fn tasks_default_to_one_per_node_scaled_by_ntasks_per_node() {
        let tasks = |ntasks, ntasks_per_node| {
            sized(Sizing {
                nodes: Some(3),
                ntasks,
                ntasks_per_node,
                cpus_per_task: None,
            })
            .num_tasks
        };
        assert_eq!(tasks(None, None), 3);
        assert_eq!(tasks(None, Some(4)), 12);
        assert_eq!(tasks(Some(1), Some(4)), 1, "-n wins");
    }

    #[test]
    fn an_explicit_cpus_per_task_is_kept() {
        let spec = sized(Sizing {
            cpus_per_task: Some(1),
            ..Default::default()
        });
        assert_eq!(spec.cpus_per_task, 1);
        assert!(!spec.cpus_per_task_unset);
    }

    #[test]
    fn each_memory_form_fills_its_own_field() {
        let memory = |memory| {
            let mut request = JobRequest::new(batch());
            request.memory = memory;
            request.spec.gres = vec!["gpu:1".into()];
            let spec = request.into_spec().expect("a valid request");
            (
                spec.memory_per_node_mb,
                spec.memory_per_cpu_mb,
                spec.memory_per_gpu_mb,
            )
        };
        assert_eq!(memory(None), (None, None, None));
        assert_eq!(memory(Some(Memory::PerNode(1))), (Some(1), None, None));
        assert_eq!(memory(Some(Memory::PerCpu(2))), (None, Some(2), None));
        assert_eq!(memory(Some(Memory::PerGpu(3))), (None, None, Some(3)));
        assert_eq!(memory(Some(Memory::PerGpu(0))), (None, None, None));
    }

    #[test]
    fn a_request_failing_the_validator_is_refused() {
        let mut request = JobRequest::new(batch());
        request.spec.time_limit = Some(chrono::Duration::seconds(-1));
        assert_eq!(
            request.into_spec().expect_err("refused"),
            SpecError::TimeLimit(TimeLimitError::Negative)
        );
    }

    #[test]
    fn a_request_without_a_work_dir_leaves_it_to_the_agent() {
        let spec = JobRequest::new(batch()).into_spec().expect("valid");
        assert_eq!(spec.work_dir, "");
    }

    #[test]
    fn parse_memory_mb_reads_each_unit() {
        for (value, mb) in [
            ("4G", 4096),
            ("1.5g", 1536),
            ("4096M", 4096),
            ("4096m", 4096),
            (" 4096 ", 4096),
            ("1024K", 1),
            ("2048k", 2),
        ] {
            assert_eq!(parse_memory_mb(value), Ok(mb), "{value}");
        }
        for value in ["", "G", "4T", "1.5M", "-1"] {
            let err = parse_memory_mb(value).expect_err(value);
            assert_eq!(err.to_string(), "invalid memory value", "{value}");
        }
    }
}
