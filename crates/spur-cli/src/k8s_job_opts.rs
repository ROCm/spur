// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The `--k8s*` flags shared by `sbatch` and `salloc`: a job that is a
//! Kubernetes cluster rather than a batch script.

use anyhow::{bail, Result};
use clap::Args;
use spur_core::k8s_job::{K8sDistro, K8sJobSpec};
use spur_proto::proto::K8sClusterSpec;

const DEFAULT_CONTROL_PLANE: u32 = 1;

/// Submitted by `sbatch --k8s` with no script: the cluster lives until `scancel` or the time
/// limit. `exec` so SIGTERM reaches `sleep` itself instead of waiting on a shell.
pub(crate) const WAIT_SCRIPT: &str = "#!/bin/sh\nexec sleep infinity\n";

#[derive(Args, Debug, Clone, Default)]
#[command(next_help_heading = "Kubernetes cluster job")]
pub struct K8sJobArgs {
    /// Run this job as a Kubernetes cluster on its nodes (requires --exclusive and --k8s-name).
    /// The optional value is the distribution; only k0s is accepted and it is the default
    #[arg(
        long = "k8s",
        value_name = "DISTRO",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "k0s",
        overrides_with = "k8s"
    )]
    pub k8s: Option<String>,

    /// The cluster's name, a DNS label; addresses it in `spur k8s kubeconfig NAME`
    #[arg(long = "k8s-name", overrides_with = "k8s_name")]
    pub k8s_name: Option<String>,

    /// How many of the job's nodes are control-plane nodes: 1, 3 or 5 (default 1)
    #[arg(long = "k8s-control-plane", overrides_with = "k8s_control_plane")]
    pub k8s_control_plane: Option<u32>,
}

impl K8sJobArgs {
    /// The proto request, or `None` for an ordinary job. Fails before any RPC so a bad flag
    /// combination never reaches the controller.
    pub fn to_spec(&self, num_nodes: u32) -> Result<Option<K8sClusterSpec>> {
        let Some(distro) = self.k8s.as_deref() else {
            if self.k8s_name.is_some() {
                bail!("--k8s-name requires --k8s");
            }
            if self.k8s_control_plane.is_some() {
                bail!("--k8s-control-plane requires --k8s");
            }
            return Ok(None);
        };
        if distro != K8sDistro::K0s.as_str() {
            bail!(
                "unsupported Kubernetes distribution {distro:?} for --k8s; \
                 the only accepted value is k0s"
            );
        }
        let Some(name) = self.k8s_name.clone() else {
            bail!(
                "--k8s requires --k8s-name NAME: the job id is not known at submit time, so the \
                 cluster is addressed by its name (spur k8s kubeconfig NAME)"
            );
        };
        let control_plane = self.k8s_control_plane.unwrap_or(DEFAULT_CONTROL_PLANE);
        let spec = K8sJobSpec {
            name,
            distro: K8sDistro::K0s,
            control_plane,
            submit_grant_unverifiable: false,
        };
        spec.validate(num_nodes).map_err(anyhow::Error::msg)?;
        Ok(Some(K8sClusterSpec {
            name: spec.name,
            distro: spec.distro.as_str().to_string(),
            control_plane,
        }))
    }

    /// Takes each flag from `fallback` unless the command line set it; merges `#SBATCH`
    /// directives under the command line.
    pub fn merge_under(&mut self, cli_set: impl Fn(&str) -> bool, fallback: K8sJobArgs) {
        if !cli_set("k8s") {
            self.k8s = fallback.k8s;
        }
        if !cli_set("k8s_name") {
            self.k8s_name = fallback.k8s_name;
        }
        if !cli_set("k8s_control_plane") {
            self.k8s_control_plane = fallback.k8s_control_plane;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(distro: Option<&str>, name: Option<&str>, cp: Option<u32>) -> K8sJobArgs {
        K8sJobArgs {
            k8s: distro.map(String::from),
            k8s_name: name.map(String::from),
            k8s_control_plane: cp,
        }
    }

    #[test]
    fn no_flags_is_an_ordinary_job() {
        assert_eq!(args(None, None, None).to_spec(1).unwrap(), None);
    }

    #[test]
    fn control_plane_beyond_the_node_count_is_refused() {
        let err = args(Some("k0s"), Some("a"), Some(3))
            .to_spec(1)
            .unwrap_err();
        assert!(err.to_string().contains("exceeds"), "{err}");
    }
}
