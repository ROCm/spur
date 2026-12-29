// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Rules a submitted job spec must pass that need no cluster state, whichever client built it.
//! The controller re-runs them, so a client that skips them gains nothing, and has more of its
//! own, such as the syntax of dependencies and arrays.

use spur_proto::proto::ContainerSpec;

use crate::gpu_request::{check_single_form, resolve_gpu_demand, GpuDemand, GpuRequestError};
use crate::job::JobSpec;
use crate::job_wire::{normalize_mounts, WireError};
use crate::launch_kind::{LaunchContradiction, LaunchFlags};
use crate::time_limit::{check_time_limit, TimeLimitError};

/// Why a submitted spec is refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SpecError {
    #[error(transparent)]
    ContainerMounts(#[from] WireError),
    #[error(transparent)]
    Contradiction(#[from] LaunchContradiction),
    #[error("job script or argv is required")]
    MissingCommand,
    #[error(
        "--container-readonly is not yet implemented; the container root would be \
         writable despite the flag. Omit it rather than rely on a read-only rootfs."
    )]
    ReadOnlyContainer,
    #[error(transparent)]
    GpuRequest(#[from] GpuRequestError),
    #[error(transparent)]
    TimeLimit(#[from] TimeLimitError),
    #[error("time_min: {0}")]
    TimeMin(TimeLimitError),
    #[error("--time-min must not be longer than --time")]
    MinimumAboveLimit,
    #[error("--mem, --mem-per-cpu, and --mem-per-gpu are mutually exclusive")]
    MemoryForms,
    #[error("--cpus-per-gpu must be at least 1")]
    ZeroCpusPerGpu,
    #[error("--cpus-per-gpu cannot be combined with --cpus-per-task (-c)")]
    CpusPerGpuWithCpusPerTask,
    #[error("{0} requires a GPU request")]
    NeedsGpus(&'static str),
}

/// Every rule here: what a client runs before it submits.
pub fn validate(spec: &JobSpec) -> Result<(), SpecError> {
    check_submitted(spec)?;
    check_per_gpu(spec)
}

/// The rules for a spec as it was submitted, which the controller runs before anything else. A new
/// rule goes here, or into [`check_per_gpu`] if a `job_submit` hook can break it.
pub fn check_submitted(spec: &JobSpec) -> Result<(), SpecError> {
    normalize_mounts(&spec.container_mounts)?;
    check_launch(spec)?;
    check_container(spec)?;
    check_time_limits(spec)?;
    Ok(check_single_form(spec)?)
}

/// The launch flags describe one kind of job, and that kind has something to run.
fn check_launch(spec: &JobSpec) -> Result<(), SpecError> {
    let flags = LaunchFlags::from(spec);
    if let Some(contradiction) = flags.contradiction() {
        return Err(contradiction.into());
    }
    if flags.kind().needs_command() && spec.argv.is_empty() {
        return Err(SpecError::MissingCommand);
    }
    Ok(())
}

/// Refuse what the runtime would silently not enforce.
fn check_container(spec: &JobSpec) -> Result<(), SpecError> {
    refuse_read_only(spec.container_readonly)
}

/// [`check_container`] for a container a step asks for itself.
pub fn check_step_container(container: &ContainerSpec) -> Result<(), SpecError> {
    refuse_read_only(container.readonly)
}

fn refuse_read_only(read_only: bool) -> Result<(), SpecError> {
    if read_only {
        return Err(SpecError::ReadOnlyContainer);
    }
    Ok(())
}

fn check_time_limits(spec: &JobSpec) -> Result<(), SpecError> {
    if let Some(limit) = spec.time_limit {
        check_time_limit(limit)?;
    }
    if let Some(minimum) = spec.time_min {
        check_time_limit(minimum).map_err(SpecError::TimeMin)?;
        if spec.time_limit.is_some_and(|limit| minimum > limit) {
            return Err(SpecError::MinimumAboveLimit);
        }
    }
    Ok(())
}

/// The memory forms and per-GPU options against what they exclude and need. The controller runs
/// this after the `job_submit` hook, which may drop the GPUs that the per-GPU options need.
pub fn check_per_gpu(spec: &JobSpec) -> Result<(), SpecError> {
    let memory_forms = [
        spec.memory_per_node_mb.is_some(),
        spec.memory_per_cpu_mb.is_some(),
        spec.memory_per_gpu_mb.is_some(),
    ];
    if memory_forms.iter().filter(|set| **set).count() > 1 {
        return Err(SpecError::MemoryForms);
    }
    if spec.cpus_per_gpu == Some(0) {
        return Err(SpecError::ZeroCpusPerGpu);
    }
    if spec.cpus_per_gpu.is_some() && !spec.cpus_per_task_unset {
        return Err(SpecError::CpusPerGpuWithCpusPerTask);
    }
    if !matches!(resolve_gpu_demand(spec), Ok(GpuDemand::None)) {
        return Ok(());
    }
    if spec.cpus_per_gpu.is_some() {
        return Err(SpecError::NeedsGpus("--cpus-per-gpu"));
    }
    if spec.memory_per_gpu_mb.is_some() {
        return Err(SpecError::NeedsGpus("--mem-per-gpu"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time_limit::MAX_TIME_LIMIT;
    use chrono::Duration;

    /// A script job that passes every rule.
    fn batch() -> JobSpec {
        JobSpec {
            script: Some("#!/bin/bash\ntrue\n".into()),
            ..Default::default()
        }
    }

    fn message(result: Result<(), SpecError>) -> String {
        result.expect_err("refused").to_string()
    }

    #[test]
    fn a_plain_batch_job_passes() {
        assert_eq!(validate(&batch()), Ok(()));
    }

    #[test]
    fn contradictory_flags_are_refused() {
        let salloc_and_srun = JobSpec {
            interactive: true,
            srun_job: true,
            ..batch()
        };
        assert_eq!(
            validate(&salloc_and_srun),
            Err(LaunchContradiction::InteractiveWithSrun.into())
        );
        let pty_alone = JobSpec {
            pty: true,
            ..batch()
        };
        assert_eq!(
            validate(&pty_alone),
            Err(LaunchContradiction::PtyWithoutSrun.into())
        );
    }

    #[test]
    fn a_workload_needs_argv() {
        let workload = |argv: &[&str]| JobSpec {
            script: None,
            argv: argv.iter().map(|a| a.to_string()).collect(),
            ..batch()
        };
        assert_eq!(
            message(validate(&workload(&[]))),
            "job script or argv is required"
        );
        assert_eq!(validate(&workload(&["true"])), Ok(()));
    }

    #[test]
    fn a_time_limit_out_of_range_is_refused_by_the_field_that_has_it() {
        let limited = |limit| JobSpec {
            time_limit: Some(limit),
            ..batch()
        };
        let with_minimum = |minimum| JobSpec {
            time_min: Some(minimum),
            ..batch()
        };
        for (limit, refusal) in [
            (
                Duration::seconds(-1),
                "requested time limit must not be negative",
            ),
            (
                MAX_TIME_LIMIT + Duration::seconds(1),
                "requested time limit must be at most 35791394 minutes",
            ),
        ] {
            assert_eq!(message(validate(&limited(limit))), refusal);
            assert_eq!(
                message(validate(&with_minimum(limit))),
                format!("time_min: {refusal}")
            );
        }
        for limit in [Duration::zero(), MAX_TIME_LIMIT] {
            assert_eq!(validate(&limited(limit)), Ok(()), "{limit}");
            assert_eq!(validate(&with_minimum(limit)), Ok(()), "{limit}");
        }
    }

    #[test]
    fn a_minimum_above_the_time_limit_is_refused() {
        let timed = |limit: Option<i64>, minimum| JobSpec {
            time_limit: limit.map(Duration::minutes),
            time_min: Some(Duration::minutes(minimum)),
            ..batch()
        };
        assert_eq!(
            message(validate(&timed(Some(10), 20))),
            "--time-min must not be longer than --time"
        );
        assert_eq!(validate(&timed(Some(10), 10)), Ok(()));
        assert_eq!(validate(&timed(None, 20)), Ok(()), "no limit was asked for");
    }

    #[test]
    fn a_malformed_mount_is_refused_with_the_decoders_message() {
        let spec = JobSpec {
            container_mounts: vec!["/scratch".into()],
            ..batch()
        };
        let decoder = JobSpec::from_wire(spec.to_wire()).expect_err("the decoder refuses it too");
        assert_eq!(message(validate(&spec)), decoder.to_string());
    }

    #[test]
    fn a_read_only_container_is_refused_for_a_job_and_for_a_step() {
        let job = JobSpec {
            container_readonly: true,
            ..batch()
        };
        let step = |readonly| ContainerSpec {
            readonly,
            ..Default::default()
        };
        assert_eq!(validate(&job), Err(SpecError::ReadOnlyContainer));
        assert_eq!(
            check_step_container(&step(true)),
            Err(SpecError::ReadOnlyContainer)
        );
        assert_eq!(check_step_container(&step(false)), Ok(()));
    }

    #[test]
    fn every_pair_of_gpu_forms_is_refused() {
        use crate::gpu_request::GpuRequest;

        let forms: [fn(&mut JobSpec); 4] = [
            |s| s.gpus = Some(GpuRequest::new(2, None)),
            |s| s.gpus_per_node = Some(GpuRequest::new(2, None)),
            |s| s.gpus_per_task = Some(GpuRequest::new(2, None)),
            |s| s.gres = vec!["gpu:2".into()],
        ];
        for (i, first) in forms.iter().enumerate() {
            let mut alone = batch();
            first(&mut alone);
            assert_eq!(validate(&alone), Ok(()), "form {i}");
            for second in &forms[i + 1..] {
                let mut both = alone.clone();
                second(&mut both);
                assert_eq!(validate(&both), Err(GpuRequestError::Conflict.into()));
            }
        }
    }

    #[test]
    fn a_gpu_count_is_not_judged_before_the_node_count_is_final() {
        let spec = JobSpec {
            num_nodes: 4,
            num_tasks: 1,
            gpus: Some(crate::gpu_request::GpuRequest::new(2, None)),
            ..batch()
        };
        assert_eq!(validate(&spec), Ok(()));
    }

    #[test]
    fn every_pair_of_memory_forms_is_refused() {
        let forms: [fn(&mut JobSpec); 3] = [
            |s| s.memory_per_node_mb = Some(1024),
            |s| s.memory_per_cpu_mb = Some(512),
            |s| s.memory_per_gpu_mb = Some(2048),
        ];
        let gpu_job = || JobSpec {
            gres: vec!["gpu:1".into()],
            ..batch()
        };
        for (i, first) in forms.iter().enumerate() {
            let mut alone = gpu_job();
            first(&mut alone);
            assert_eq!(validate(&alone), Ok(()), "form {i}");
            for second in &forms[i + 1..] {
                let mut both = alone.clone();
                second(&mut both);
                assert_eq!(
                    message(validate(&both)),
                    "--mem, --mem-per-cpu, and --mem-per-gpu are mutually exclusive"
                );
            }
        }
    }

    #[test]
    fn cpus_per_gpu_must_be_positive_and_excludes_cpus_per_task() {
        let spec = |cpus_per_gpu, cpus_per_task_unset| JobSpec {
            gres: vec!["gpu:2".into()],
            cpus_per_gpu: Some(cpus_per_gpu),
            cpus_per_task_unset,
            ..batch()
        };
        assert_eq!(validate(&spec(8, true)), Ok(()));
        assert_eq!(
            message(validate(&spec(0, true))),
            "--cpus-per-gpu must be at least 1"
        );
        assert_eq!(
            message(validate(&spec(8, false))),
            "--cpus-per-gpu cannot be combined with --cpus-per-task (-c)"
        );
    }

    #[test]
    fn per_gpu_options_need_a_gpu_request() {
        let cpus = JobSpec {
            cpus_per_gpu: Some(8),
            cpus_per_task_unset: true,
            ..batch()
        };
        assert_eq!(
            message(validate(&cpus)),
            "--cpus-per-gpu requires a GPU request"
        );
        let memory = JobSpec {
            memory_per_gpu_mb: Some(1024),
            ..batch()
        };
        assert_eq!(
            message(validate(&memory)),
            "--mem-per-gpu requires a GPU request"
        );
    }
}
