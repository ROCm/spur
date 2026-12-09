// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! A job's request to be a Kubernetes cluster rather than a batch script.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::config::CgroupConfig;
use crate::job::JobId;

const MAX_NAME_LEN: usize = 63;

/// Where each cluster job's kubeconfig lives on the node hosting its cluster, one directory per
/// job. `/run` so a credential never survives a reboot.
pub const K8S_JOB_RUN_DIR: &str = "/run/spur/k8s";

const MIB: u64 = 1024 * 1024;

/// Memory of the slice that lives outside the pods' cgroup: k0s, the kubelet and containerd.
/// Measured about 0.3 GiB on a worker. Holding it back keeps the pods' cap below the slice's
/// limit, so eviction and the pods' own OOM kill act before the slice thrashes.
pub const WORKER_OVERHEAD_RESERVE_BYTES: u64 = 512 * MIB;

/// What a control-plane node (etcd, the API server, the controllers) holds beside the kubelet's
/// slice overhead: measured 0.7 GiB idle and up to 1.5 GiB with pods running on a single node.
pub const CONTROL_PLANE_OVERHEAD_RESERVE_BYTES: u64 = 1024 * MIB;

/// A single-node cluster runs the whole control plane beside the pods.
pub const SINGLE_NODE_OVERHEAD_RESERVE_BYTES: u64 =
    WORKER_OVERHEAD_RESERVE_BYTES + CONTROL_PLANE_OVERHEAD_RESERVE_BYTES;

/// The pods need at least this much above the overhead reserve to be worth starting; a
/// control-plane-only node has no pods and keeps the same margin.
pub const MIN_POD_HEADROOM_BYTES: u64 = 256 * MIB;

/// A node's memory limit must exceed this to host a Kubernetes node and any pod.
pub fn memory_floor_bytes(single_node: bool) -> u64 {
    let overhead = if single_node {
        SINGLE_NODE_OVERHEAD_RESERVE_BYTES
    } else {
        WORKER_OVERHEAD_RESERVE_BYTES
    };
    overhead + MIN_POD_HEADROOM_BYTES
}

/// A control-plane-only node's memory limit must exceed this to keep etcd and the API server
/// from being OOM-killed.
pub fn control_plane_memory_floor_bytes() -> u64 {
    CONTROL_PLANE_OVERHEAD_RESERVE_BYTES + MIN_POD_HEADROOM_BYTES
}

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
    /// Set only by the controller at submit, never from a client: the grant came from the caller's
    /// credential, which the controller cannot re-read at start.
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

    /// Refuses a per-node memory request whose limit cannot hold a Kubernetes node. Only a request
    /// of `--mem` per node is judged: the memory of `--mem-per-cpu` or `--mem-per-gpu` depends on
    /// the cores or GPUs each node ends up with, so it is left to the agent's own check at start.
    /// Every multi-node job has a control-plane node, and the control-plane floor is the stricter
    /// of the two, so it is the one that applies.
    pub fn validate_memory(
        &self,
        num_nodes: u32,
        memory_per_node_mb: Option<u64>,
        cgroup: &CgroupConfig,
    ) -> Result<(), String> {
        let Some(memory_mb) = memory_per_node_mb else {
            return Ok(());
        };
        let Some(limit) = cgroup
            .for_cluster_job()
            .limits_for(1, memory_mb, 0, &[])
            .and_then(|limits| limits.memory_max_bytes)
        else {
            return Ok(());
        };
        let (floor, role) = if num_nodes <= 1 {
            (memory_floor_bytes(true), "a single-node Kubernetes cluster")
        } else {
            (
                control_plane_memory_floor_bytes().max(memory_floor_bytes(false)),
                "a Kubernetes control-plane node",
            )
        };
        if limit > floor {
            return Ok(());
        }
        Err(format!(
            "--mem={memory_mb}M gives each node a memory limit of {} MiB, which is too small \
             for {role}: it must be more than {} MiB; request more memory per node",
            limit / MIB,
            floor / MIB
        ))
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
    fn a_single_node_cluster_needs_more_than_its_floor() {
        let cgroup = CgroupConfig::default();
        let check = |mb| spec("dev", 1).validate_memory(1, Some(mb), &cgroup);
        let err = check(1500).unwrap_err();
        assert!(err.contains("1500M") && err.contains("1792 MiB"), "{err}");
        assert!(check(1792).is_err(), "the floor itself is refused");
        assert_eq!(check(1793), Ok(()));
        assert_eq!(check(8192), Ok(()));
    }

    #[test]
    fn a_multi_node_cluster_needs_more_than_the_control_plane_floor() {
        let cgroup = CgroupConfig::default();
        for control_planes in [1, 3] {
            let check = |mb| spec("dev", control_planes).validate_memory(3, Some(mb), &cgroup);
            let err = check(1024).unwrap_err();
            assert!(
                err.contains("control-plane") && err.contains("1280 MiB"),
                "{control_planes}: {err}"
            );
            assert!(check(1280).is_err(), "the floor itself is refused");
            assert_eq!(check(1281), Ok(()), "{control_planes}");
            assert_eq!(check(4096), Ok(()));
        }
    }

    #[test]
    fn the_floors_derive_from_the_overhead_constants() {
        assert_eq!(memory_floor_bytes(false), 768 * MIB);
        assert_eq!(memory_floor_bytes(true), 1792 * MIB);
        assert_eq!(control_plane_memory_floor_bytes(), 1280 * MIB);
        assert_eq!(
            SINGLE_NODE_OVERHEAD_RESERVE_BYTES,
            WORKER_OVERHEAD_RESERVE_BYTES + CONTROL_PLANE_OVERHEAD_RESERVE_BYTES
        );
    }

    #[test]
    fn no_explicit_memory_has_no_floor() {
        let cgroup = CgroupConfig::default();
        assert_eq!(spec("dev", 1).validate_memory(1, None, &cgroup), Ok(()));
        assert_eq!(spec("dev", 3).validate_memory(3, None, &cgroup), Ok(()));
    }

    #[test]
    fn the_floor_applies_to_the_limit_the_request_gives() {
        let generous = CgroupConfig {
            allowed_ram_percent: 150,
            ..CgroupConfig::default()
        };
        // 1000M at 150% is 1500 MiB, above the control-plane floor.
        assert_eq!(
            spec("dev", 1).validate_memory(3, Some(1000), &generous),
            Ok(())
        );
        assert!(spec("dev", 1)
            .validate_memory(3, Some(800), &generous)
            .is_err());
        let strict = CgroupConfig {
            allowed_ram_percent: 50,
            ..CgroupConfig::default()
        };
        assert!(spec("dev", 1)
            .validate_memory(3, Some(2000), &strict)
            .is_err());
        let unconstrained = CgroupConfig {
            constrain_ram_space: false,
            ..CgroupConfig::default()
        };
        assert!(spec("dev", 1)
            .validate_memory(1, Some(1500), &unconstrained)
            .is_err());
    }

    #[test]
    fn a_spec_written_without_the_unverifiable_grant_flag_reads_false() {
        let spec: K8sJobSpec =
            serde_json::from_str(r#"{"name":"dev","distro":"k0s","control_plane":1}"#).unwrap();
        assert!(!spec.submit_grant_unverifiable);
    }
}
