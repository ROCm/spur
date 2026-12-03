// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Ties a Kubernetes cluster to the life of the job it belongs to.

use spur_core::job::{JobId, JobSpec};

/// How long past the provisioning timeout a cluster job's script is held at the agent's start
/// gate, so the controller's own timeout always fires first.
pub(crate) const START_GATE_SLACK_SECS: u64 = 120;

const API_PORT: u16 = 6443;

/// Points a cluster job's script at its cluster. Replaces a user value of the same name.
pub(crate) fn apply_k8s_job_env(spec: &mut JobSpec, job_id: JobId, api_host: &str) {
    let Some(k8s) = &spec.k8s else {
        return;
    };
    let host = if api_host.contains(':') {
        format!("[{api_host}]")
    } else {
        api_host.to_string()
    };
    let vars = [
        (
            "KUBECONFIG",
            spur_core::k8s_job::kubeconfig_path(job_id)
                .to_string_lossy()
                .into_owned(),
        ),
        ("SPUR_K8S_NAME", k8s.name.clone()),
        ("SPUR_K8S_API", format!("https://{host}:{API_PORT}")),
    ];
    for (key, value) in vars {
        spec.environment.insert(key.to_string(), value);
    }
}

/// Seconds the agent holds a launched script at its start gate; 0 keeps the agent's default.
pub(crate) fn start_gate_timeout_for(spec: &JobSpec, provisioning_timeout_secs: u64) -> u32 {
    if spec.k8s.is_none() {
        return 0;
    }
    let secs = provisioning_timeout_secs.saturating_add(START_GATE_SLACK_SECS);
    u32::try_from(secs).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use spur_core::k8s_job::{K8sDistro, K8sJobSpec};

    fn cluster_spec(name: &str) -> JobSpec {
        JobSpec {
            k8s: Some(K8sJobSpec {
                name: name.into(),
                distro: K8sDistro::K0s,
                control_plane: 1,
                submit_grant_unverifiable: false,
            }),
            ..Default::default()
        }
    }

    #[test]
    fn k8s_job_env_sets_the_three_variables() {
        let mut spec = cluster_spec("dev");
        apply_k8s_job_env(&mut spec, 42, "10.0.0.5");
        assert_eq!(
            spec.environment["KUBECONFIG"],
            "/run/spur/k8s/42/kubeconfig"
        );
        assert_eq!(spec.environment["SPUR_K8S_NAME"], "dev");
        assert_eq!(spec.environment["SPUR_K8S_API"], "https://10.0.0.5:6443");
        assert_eq!(spec.environment.len(), 3);
    }

    #[test]
    fn k8s_job_env_overrides_a_user_value() {
        let mut spec = cluster_spec("dev");
        spec.environment
            .insert("KUBECONFIG".into(), "/tmp/mine".into());
        spec.environment.insert("KEEP".into(), "1".into());
        apply_k8s_job_env(&mut spec, 7, "n1");
        assert_eq!(spec.environment["KUBECONFIG"], "/run/spur/k8s/7/kubeconfig");
        assert_eq!(spec.environment["KEEP"], "1");
    }

    #[test]
    fn k8s_job_env_brackets_an_ipv6_address() {
        let mut spec = cluster_spec("dev");
        apply_k8s_job_env(&mut spec, 7, "fd00::5");
        assert_eq!(spec.environment["SPUR_K8S_API"], "https://[fd00::5]:6443");
    }

    #[test]
    fn k8s_job_env_leaves_an_ordinary_job_alone() {
        let mut spec = JobSpec::default();
        apply_k8s_job_env(&mut spec, 7, "n1");
        assert!(spec.environment.is_empty());
    }

    #[test]
    fn start_gate_timeout_for_a_cluster_job_adds_the_slack() {
        assert_eq!(start_gate_timeout_for(&cluster_spec("dev"), 600), 720);
    }

    #[test]
    fn start_gate_timeout_for_an_ordinary_job_is_zero() {
        assert_eq!(start_gate_timeout_for(&JobSpec::default(), 600), 0);
    }

    #[test]
    fn start_gate_timeout_for_saturates() {
        assert_eq!(
            start_gate_timeout_for(&cluster_spec("dev"), u64::MAX),
            u32::MAX
        );
    }
}
