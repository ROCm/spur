// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Submit-time rules for Kubernetes cluster jobs (`JobSpec.k8s`).

use spur_core::job::{JobId, JobSpec};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum K8sSubmitDenied {
    NotExclusive,
    Requeue,
    NameInUse { name: String, job: JobId },
    Unsupported(&'static str),
    Invalid(String),
}

impl K8sSubmitDenied {
    /// A message that names the problem and what to change.
    pub fn message(&self) -> String {
        match self {
            Self::NotExclusive => "a Kubernetes cluster job needs whole nodes: \
                 add --exclusive"
                .into(),
            Self::Requeue => "a Kubernetes cluster job cannot be requeued: \
                 remove --requeue"
                .into(),
            Self::NameInUse { name, job } => format!(
                "the cluster name {name:?} is already used by job {job}, which has not ended: \
                 choose another cluster name or wait for that job to end"
            ),
            Self::Unsupported(what) => {
                format!("a Kubernetes cluster job cannot be combined with {what}: remove them")
            }
            Self::Invalid(msg) => msg.clone(),
        }
    }
}

/// Structural rules. `Ok(())` when `spec.k8s` is `None`.
/// `name_owner` is the id of a job that has not ended and already uses this cluster name, if any.
pub fn k8s_submit_ruling(spec: &JobSpec, name_owner: Option<JobId>) -> Result<(), K8sSubmitDenied> {
    let Some(k8s) = spec.k8s.as_ref() else {
        return Ok(());
    };
    k8s.validate(spec.num_nodes)
        .map_err(K8sSubmitDenied::Invalid)?;
    if !spec.exclusive {
        return Err(K8sSubmitDenied::NotExclusive);
    }
    if spec.requeue {
        return Err(K8sSubmitDenied::Requeue);
    }
    if spec.array_spec.is_some() {
        return Err(K8sSubmitDenied::Unsupported("job arrays"));
    }
    if spec.het_group.is_some() {
        return Err(K8sSubmitDenied::Unsupported("heterogeneous jobs"));
    }
    if spec.container_image.is_some() {
        return Err(K8sSubmitDenied::Unsupported("container images"));
    }
    match name_owner {
        Some(job) => Err(K8sSubmitDenied::NameInUse {
            name: k8s.name.clone(),
            job,
        }),
        None => Ok(()),
    }
}

/// Who may own a cluster job: its owner gets root on the job's nodes, so only a verified
/// Operator or Administrator may submit one, and only as themselves. Without a verified
/// caller the owner name is client-asserted, so that is accepted only when auth is disabled.
pub fn k8s_submit_permitted(
    caller: Option<&str>,
    caller_operates: bool,
    owner: &str,
    auth_disabled: bool,
) -> bool {
    match caller {
        Some(caller) => caller_operates && caller == owner,
        None => auth_disabled,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use spur_core::k8s_job::{K8sDistro, K8sJobSpec};

    fn k8s(name: &str, control_plane: u32) -> Option<K8sJobSpec> {
        Some(K8sJobSpec {
            name: name.into(),
            distro: K8sDistro::K0s,
            control_plane,
        })
    }

    fn cluster_spec() -> JobSpec {
        JobSpec {
            num_nodes: 3,
            exclusive: true,
            k8s: k8s("dev", 1),
            ..Default::default()
        }
    }

    #[test]
    fn ruling_ignores_ordinary_jobs() {
        let spec = JobSpec {
            requeue: true,
            array_spec: Some("1-3".into()),
            ..Default::default()
        };
        assert_eq!(k8s_submit_ruling(&spec, Some(9)), Ok(()));
    }

    #[test]
    fn ruling_rejects_invalid_cluster_request() {
        let bad_name = JobSpec {
            k8s: k8s("Bad_Name", 1),
            ..cluster_spec()
        };
        assert!(matches!(
            k8s_submit_ruling(&bad_name, None),
            Err(K8sSubmitDenied::Invalid(_))
        ));
        let too_many_cp = JobSpec {
            num_nodes: 2,
            k8s: k8s("dev", 3),
            ..cluster_spec()
        };
        assert!(matches!(
            k8s_submit_ruling(&too_many_cp, None),
            Err(K8sSubmitDenied::Invalid(_))
        ));
    }

    #[test]
    fn ruling_rejects_non_exclusive() {
        let spec = JobSpec {
            exclusive: false,
            ..cluster_spec()
        };
        assert_eq!(
            k8s_submit_ruling(&spec, None),
            Err(K8sSubmitDenied::NotExclusive)
        );
    }

    #[test]
    fn ruling_rejects_requeue() {
        let spec = JobSpec {
            requeue: true,
            ..cluster_spec()
        };
        assert_eq!(
            k8s_submit_ruling(&spec, None),
            Err(K8sSubmitDenied::Requeue)
        );
    }

    #[test]
    fn ruling_rejects_array_het_and_container() {
        let array = JobSpec {
            array_spec: Some("1-3".into()),
            ..cluster_spec()
        };
        let het = JobSpec {
            het_group: Some(1),
            ..cluster_spec()
        };
        let container = JobSpec {
            container_image: Some("alpine".into()),
            ..cluster_spec()
        };
        assert_eq!(
            k8s_submit_ruling(&array, None),
            Err(K8sSubmitDenied::Unsupported("job arrays"))
        );
        assert_eq!(
            k8s_submit_ruling(&het, None),
            Err(K8sSubmitDenied::Unsupported("heterogeneous jobs"))
        );
        assert_eq!(
            k8s_submit_ruling(&container, None),
            Err(K8sSubmitDenied::Unsupported("container images"))
        );
    }

    #[test]
    fn ruling_rejects_name_in_use() {
        assert_eq!(
            k8s_submit_ruling(&cluster_spec(), Some(42)),
            Err(K8sSubmitDenied::NameInUse {
                name: "dev".into(),
                job: 42
            })
        );
    }

    #[test]
    fn ruling_order_reports_invalid_before_exclusive() {
        let spec = JobSpec {
            exclusive: false,
            requeue: true,
            k8s: k8s("Bad_Name", 1),
            ..cluster_spec()
        };
        assert!(matches!(
            k8s_submit_ruling(&spec, Some(1)),
            Err(K8sSubmitDenied::Invalid(_))
        ));
    }

    #[test]
    fn ruling_accepts_valid_exclusive_cluster_job() {
        assert_eq!(k8s_submit_ruling(&cluster_spec(), None), Ok(()));
    }

    #[test]
    fn denial_messages_name_the_fix() {
        let cases = [
            (K8sSubmitDenied::NotExclusive, "--exclusive"),
            (K8sSubmitDenied::Requeue, "--requeue"),
            (
                K8sSubmitDenied::NameInUse {
                    name: "dev".into(),
                    job: 77,
                },
                "77",
            ),
            (K8sSubmitDenied::Unsupported("job arrays"), "job arrays"),
            (
                K8sSubmitDenied::Invalid("cluster name \"x\" bad".into()),
                "cluster name",
            ),
        ];
        for (denied, needle) in cases {
            let message = denied.message();
            assert!(message.contains(needle), "{denied:?}: {message}");
        }
        let in_use = K8sSubmitDenied::NameInUse {
            name: "dev".into(),
            job: 77,
        };
        assert!(in_use.message().contains("\"dev\""));
    }

    #[test]
    fn permitted_for_operator_caller_owning_the_job() {
        assert!(k8s_submit_permitted(Some("ops"), true, "ops", false));
    }

    #[test]
    fn denied_for_plain_caller() {
        assert!(!k8s_submit_permitted(Some("alice"), false, "alice", false));
    }

    #[test]
    fn denied_for_operator_submitting_for_another_owner() {
        assert!(!k8s_submit_permitted(Some("ops"), true, "alice", false));
        assert!(!k8s_submit_permitted(Some("ops"), true, "bob", false));
    }

    #[test]
    fn without_verified_identity_only_disabled_auth_permits() {
        assert!(k8s_submit_permitted(None, false, "bob", true));
        assert!(!k8s_submit_permitted(None, false, "root", false));
        assert!(!k8s_submit_permitted(None, false, "bob", false));
    }
}
