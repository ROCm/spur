// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! A job's request to be a Kubernetes cluster rather than a batch script.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::job::JobId;

const MAX_NAME_LEN: usize = 63;

/// Where each cluster job's kubeconfig lives on the node hosting its cluster, one directory per
/// job. `/run` so a credential never survives a reboot.
pub const K8S_JOB_RUN_DIR: &str = "/run/spur/k8s";

pub fn kubeconfig_path(job_id: JobId) -> PathBuf {
    PathBuf::from(K8S_JOB_RUN_DIR)
        .join(job_id.to_string())
        .join("kubeconfig")
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum K8sDistro {
    #[default]
    K0s,
    /// A distro this binary does not know, so replaying a newer log entry does not fail.
    #[serde(other)]
    Unknown,
}

impl K8sDistro {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::K0s => "k0s",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct K8sJobSpec {
    pub name: String,
    #[serde(default)]
    pub distro: K8sDistro,
    pub control_plane: u32,
    /// Set only by the controller at submit, never from a client: the caller's authorization came
    /// from their credential (an admin claim or a native uid-0 mint), which the controller cannot
    /// re-read when the job starts.
    #[serde(default)]
    pub submit_grant_unverifiable: bool,
}

impl K8sJobSpec {
    /// The node count is a parameter because the job's final count is settled at submit.
    pub fn validate(&self, num_nodes: u32) -> Result<(), String> {
        validate_cluster_name(&self.name)?;
        crate::k0s::validate_control_plane_replicas(self.control_plane)?;
        if self.control_plane > num_nodes {
            return Err(format!(
                "control-plane count {} exceeds the job's node count {num_nodes}; \
                 request at least {} nodes",
                self.control_plane, self.control_plane
            ));
        }
        Ok(())
    }
}

fn validate_cluster_name(name: &str) -> Result<(), String> {
    let allowed = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-';
    let well_formed = (1..=MAX_NAME_LEN).contains(&name.len())
        && name.chars().all(allowed)
        && !name.starts_with('-')
        && !name.ends_with('-');
    if well_formed && name.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!(
            "cluster name {name:?} is only digits, which would be taken for a job id; \
             include a letter"
        ));
    }
    if well_formed {
        return Ok(());
    }
    Err(format!(
        "cluster name {name:?} must be 1 to {MAX_NAME_LEN} characters of lowercase letters, \
         digits and '-', and must not start or end with '-'"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_distro_deserializes_instead_of_failing_replay() {
        let spec: K8sJobSpec =
            serde_json::from_str(r#"{"name":"dev","distro":"talos","control_plane":1}"#).unwrap();
        assert_eq!(spec.distro, K8sDistro::Unknown);
    }

    fn spec(name: &str, control_plane: u32) -> K8sJobSpec {
        K8sJobSpec {
            name: name.into(),
            distro: K8sDistro::K0s,
            control_plane,
            submit_grant_unverifiable: false,
        }
    }

    #[test]
    fn kubeconfig_path_is_one_directory_per_job() {
        assert_eq!(
            kubeconfig_path(42),
            PathBuf::from("/run/spur/k8s/42/kubeconfig")
        );
    }

    #[test]
    fn validate_accepts_dns_label_name() {
        for name in ["a", "dev", "my-cluster-2", "0abc", &"a".repeat(63)] {
            assert_eq!(spec(name, 1).validate(1), Ok(()), "{name}");
        }
    }

    #[test]
    fn validate_rejects_uppercase_or_long_name() {
        for name in ["Dev", &"a".repeat(64), "", "-a", "a-", "a_b"] {
            let err = spec(name, 1).validate(1).unwrap_err();
            assert!(err.contains("lowercase"), "{name}: {err}");
        }
    }

    #[test]
    fn validate_rejects_a_name_of_only_digits() {
        for name in ["0", "123", "007"] {
            let err = spec(name, 1).validate(1).unwrap_err();
            assert!(err.contains("job id"), "{name}: {err}");
        }
    }

    #[test]
    fn validate_rejects_control_plane_not_in_1_3_5() {
        for count in [0, 2, 4] {
            let err = spec("dev", count).validate(8).unwrap_err();
            assert!(err.contains("1, 3, or 5"), "{count}: {err}");
        }
    }

    #[test]
    fn validate_rejects_control_plane_above_node_count() {
        let err = spec("dev", 3).validate(2).unwrap_err();
        assert!(err.contains("node count 2"), "{err}");
    }

    #[test]
    fn validate_accepts_control_plane_equal_to_node_count() {
        assert_eq!(spec("dev", 3).validate(3), Ok(()));
    }

    #[test]
    fn a_spec_written_without_the_unverifiable_grant_flag_reads_false() {
        let spec: K8sJobSpec =
            serde_json::from_str(r#"{"name":"dev","distro":"k0s","control_plane":1}"#).unwrap();
        assert!(!spec.submit_grant_unverifiable);
    }
}
