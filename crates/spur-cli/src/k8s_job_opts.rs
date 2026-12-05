// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The `--k8s*` flags shared by `sbatch` and `salloc`: a job that is a
//! Kubernetes cluster rather than a batch script.

use clap::error::ErrorKind;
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
    /// The optional value is the distribution and needs `=` (--k8s=k0s): `--k8s k0s` would read
    /// k0s as the script (sbatch) or the command (salloc). Only k0s is accepted and it is the
    /// default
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
    #[arg(long = "k8s-name", value_name = "NAME", overrides_with = "k8s_name")]
    pub k8s_name: Option<String>,

    /// How many of the job's nodes are control-plane nodes: 1, 3 or 5 (default 1)
    #[arg(
        long = "k8s-control-plane",
        value_name = "N",
        overrides_with = "k8s_control_plane"
    )]
    pub k8s_control_plane: Option<u32>,

    /// Set by `resolve`, so the flags are validated once.
    #[arg(skip)]
    resolution: Resolution,
}

#[derive(Debug, Clone, Default)]
enum Resolution {
    #[default]
    Unresolved,
    Resolved(Option<K8sClusterSpec>),
}

/// The node and task request a cluster job is validated against.
#[derive(Debug, Clone, Copy)]
pub struct Layout {
    nodes: u32,
    tasks: u32,
    tasks_per_node: Option<u32>,
}

impl Layout {
    pub fn new(nodes: u32, tasks: u32, tasks_per_node: Option<u32>) -> Self {
        Self {
            nodes,
            tasks,
            tasks_per_node: tasks_per_node.filter(|&k| k > 0),
        }
    }

    /// The controller sizes the cluster from this same rule, so the check cannot drift from it.
    fn effective_nodes(self) -> u32 {
        spur_core::job::JobSpec {
            num_nodes: self.nodes,
            num_tasks: self.tasks,
            tasks_per_node: self.tasks_per_node,
            ..Default::default()
        }
        .effective_num_nodes()
    }
}

/// A bad `--k8s*` combination, carrying the clap kind so it exits like any other usage error.
#[derive(Debug)]
pub struct K8sFlagError {
    kind: ErrorKind,
    message: String,
}

impl K8sFlagError {
    fn missing(message: impl Into<String>) -> Self {
        Self {
            kind: ErrorKind::MissingRequiredArgument,
            message: message.into(),
        }
    }

    fn invalid(message: impl Into<String>) -> Self {
        Self {
            kind: ErrorKind::ValueValidation,
            message: message.into(),
        }
    }

    pub fn into_clap(self) -> clap::Error {
        clap::Error::raw(self.kind, format!("{}\n", self.message))
    }
}

impl std::fmt::Display for K8sFlagError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for K8sFlagError {}

impl K8sJobArgs {
    /// Validates the flags against the job's node layout once, before any RPC, and keeps the
    /// resulting request for `spec`.
    pub fn resolve(&mut self, layout: Layout) -> Result<(), K8sFlagError> {
        let spec = self.build(layout.nodes)?;
        if spec.is_some() && layout.effective_nodes() < layout.nodes {
            return Err(K8sFlagError::invalid(format!(
                "a cluster job gets one node per task, so {} tasks would shrink a {}-node request; \
                 drop -n/--ntasks or raise it to at least {}",
                layout.tasks, layout.nodes, layout.nodes
            )));
        }
        self.resolution = Resolution::Resolved(spec);
        Ok(())
    }

    /// The validated request; `None` for an ordinary job. Fails when cluster flags were given but
    /// `resolve` never ran, so an unvalidated request is never submitted as an ordinary job.
    pub fn spec(&self) -> anyhow::Result<Option<K8sClusterSpec>> {
        match &self.resolution {
            Resolution::Resolved(spec) => Ok(spec.clone()),
            Resolution::Unresolved if self.is_set() => {
                anyhow::bail!("the Kubernetes cluster flags were not resolved")
            }
            Resolution::Unresolved => Ok(None),
        }
    }

    fn is_set(&self) -> bool {
        self.k8s.is_some() || self.k8s_name.is_some() || self.k8s_control_plane.is_some()
    }

    fn build(&self, num_nodes: u32) -> Result<Option<K8sClusterSpec>, K8sFlagError> {
        let Some(distro) = self.k8s.as_deref() else {
            if self.k8s_name.is_some() {
                return Err(K8sFlagError::missing("--k8s-name requires --k8s"));
            }
            if self.k8s_control_plane.is_some() {
                return Err(K8sFlagError::missing("--k8s-control-plane requires --k8s"));
            }
            return Ok(None);
        };
        if distro != K8sDistro::K0s.as_str() {
            return Err(K8sFlagError::invalid(format!(
                "unsupported Kubernetes distribution {distro:?} for --k8s; \
                 the only accepted value is k0s"
            )));
        }
        let Some(name) = self.k8s_name.clone() else {
            return Err(K8sFlagError::missing(
                "--k8s requires --k8s-name NAME: the job id is not known at submit time, so the \
                 cluster is addressed by its name (spur k8s kubeconfig NAME)",
            ));
        };
        let control_plane = self.k8s_control_plane.unwrap_or(DEFAULT_CONTROL_PLANE);
        let spec = K8sJobSpec {
            name,
            distro: K8sDistro::K0s,
            control_plane,
            submit_grant_unverifiable: false,
        };
        spec.validate(num_nodes).map_err(K8sFlagError::invalid)?;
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
            resolution: Resolution::Unresolved,
        }
    }

    #[test]
    fn unresolved_flags_have_no_spec_but_an_error() {
        assert!(args(None, None, None).spec().unwrap().is_none());
        for flags in [
            args(Some("k0s"), None, None),
            args(None, Some("dev"), None),
            args(None, None, Some(3)),
        ] {
            let err = flags.spec().unwrap_err();
            assert!(err.to_string().contains("not resolved"), "{err}");
        }
        let mut flags = args(Some("k0s"), Some("dev"), None);
        flags.resolve(Layout::new(1, 1, None)).unwrap();
        assert_eq!(flags.spec().unwrap().map(|s| s.name), Some("dev".into()));
    }

    #[test]
    fn no_flags_is_an_ordinary_job() {
        assert_eq!(args(None, None, None).build(1).unwrap(), None);
    }

    #[test]
    fn control_plane_beyond_the_node_count_is_refused() {
        let err = args(Some("k0s"), Some("a"), Some(3)).build(1).unwrap_err();
        assert!(err.to_string().contains("exceeds"), "{err}");
    }

    #[test]
    fn fewer_tasks_than_nodes_is_refused_for_a_cluster_job() {
        let mut flags = args(Some("k0s"), Some("a"), Some(3));
        let err = flags.resolve(Layout::new(3, 1, None)).unwrap_err();
        assert!(err.to_string().contains("one node per task"), "{err}");
        assert!(matches!(err.kind, ErrorKind::ValueValidation));
    }

    #[test]
    fn a_cluster_job_with_enough_tasks_or_a_pinned_layout_is_accepted() {
        for layout in [Layout::new(3, 3, None), Layout::new(3, 1, Some(1))] {
            let mut flags = args(Some("k0s"), Some("a"), Some(3));
            flags.resolve(layout).unwrap();
        }
    }

    #[test]
    fn an_ordinary_job_may_have_fewer_tasks_than_nodes() {
        let mut flags = args(None, None, None);
        flags.resolve(Layout::new(3, 1, None)).unwrap();
    }
}
