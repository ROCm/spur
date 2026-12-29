// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Whether the controller knows what a request asks for. An older one ignores fields it does not
//! know, and would run something else without a word.

use anyhow::{bail, Context, Result};

/// Bounds a `Ping` used only to check a capability before deciding whether to
/// refuse — not worth the user's full patience if the controller is wedged.
const CAPABILITY_PING_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(spur_core::config::CAPABILITY_PING_TIMEOUT_SECS);

/// Confirm the controller advertises `cap` before sending a request it would
/// otherwise silently weaken or drop; refuses with `refusal` when absent.
pub(crate) async fn require_controller_capability(
    client: &mut spur_proto::proto::slurm_controller_client::SlurmControllerClient<
        spur_client::auth::AuthChannel,
    >,
    cap: &str,
    refusal: &str,
) -> Result<()> {
    let ping = tokio::time::timeout(CAPABILITY_PING_TIMEOUT, client.ping(()))
        .await
        .context("ping to controller timed out")?
        .context("ping to controller failed")?
        .into_inner();
    if !ping.capabilities.iter().any(|c| c == cap) {
        bail!("{refusal}");
    }
    Ok(())
}

/// Refuses `--cpus-per-gpu`/`--mem-per-gpu` against a controller that would
/// drop them (and run the job with 1 CPU per task) rather than enforce them.
/// Shared by sbatch, salloc and standalone srun, which all submit a `JobSpec`.
pub(crate) async fn require_per_gpu_options_capability(
    client: &mut spur_proto::proto::slurm_controller_client::SlurmControllerClient<
        spur_client::auth::AuthChannel,
    >,
    cpus_per_gpu: Option<u32>,
    memory_per_gpu_mb: u64,
) -> Result<()> {
    if cpus_per_gpu.is_none() && memory_per_gpu_mb == 0 {
        return Ok(());
    }
    require_controller_capability(
        client,
        spur_core::node::CAP_PER_GPU_OPTIONS,
        "the controller does not support --cpus-per-gpu/--mem-per-gpu; upgrade spurctld or submit without them",
    )
    .await
}

/// A controller that predates cluster jobs would run `--k8s` as an ordinary job, silently, and
/// would answer a job-addressed `spur k8s status|kubeconfig` for the `spur k8s up` cluster.
pub(crate) async fn require_k8s_job_capability(
    client: &mut spur_proto::proto::slurm_controller_client::SlurmControllerClient<
        spur_client::auth::AuthChannel,
    >,
    needed: bool,
) -> Result<()> {
    if !needed {
        return Ok(());
    }
    require_controller_capability(
        client,
        spur_core::node::CAP_K8S_JOB_CLUSTER,
        "the controller does not support Kubernetes cluster jobs yet; upgrade spurctld",
    )
    .await
}
