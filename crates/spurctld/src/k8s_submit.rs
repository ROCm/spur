// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Submit-time rules for Kubernetes cluster jobs (`JobSpec.k8s`).

use spur_core::job::{JobId, JobSpec};
use spur_core::node::{Node, CAP_K8S_JOB_CLUSTER};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum K8sSubmitDenied {
    NotExclusive,
    Requeue,
    NameInUse(JobId),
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
            Self::NameInUse(id) => format!(
                "the cluster name is already used by job {id}, which has not ended: \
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
        Some(id) => Err(K8sSubmitDenied::NameInUse(id)),
        None => Ok(()),
    }
}

/// Who may own a cluster job: its owner gets root on the job's nodes, so only an
/// Operator or Administrator may submit one, and only for themselves or another operator.
/// Without a verified caller (no-auth mode) only root or an accounting operator may own one.
pub fn k8s_submit_permitted(
    caller: Option<&str>,
    caller_operates: bool,
    owner: &str,
    owner_operates: bool,
) -> bool {
    match caller {
        Some(caller) => caller_operates && (caller == owner || owner_operates),
        None => owner == "root" || owner_operates,
    }
}

/// Whether `owner` may still run a cluster job when it starts, by user name: the submit gate
/// was checked at submit time, and an operator level or admin listing can be revoked since.
pub fn k8s_start_permitted(owner: &str, owner_operates: bool, cluster_admins: &[String]) -> bool {
    owner_operates || owner == "root" || cluster_admins.iter().any(|admin| admin == owner)
}

/// Why a cluster job cannot start on its placement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum K8sStartRefusal {
    /// The owner may no longer run a cluster job; the job ends.
    OwnerNotPermitted(String),
    /// Some agent is too old to run a cluster job; retry once it is upgraded.
    AgentsTooOld(String),
}

/// Names of the nodes whose agent does not advertise `CAP_K8S_JOB_CLUSTER`.
fn nodes_without_cluster_capability(nodes: &[Node]) -> Vec<&str> {
    nodes
        .iter()
        .filter(|node| !node.supports(CAP_K8S_JOB_CLUSTER))
        .map(|node| node.name.as_str())
        .collect()
}

/// The refusal that stops a cluster job from starting on `nodes`, if any. `None` for any other job.
pub fn k8s_start_refusal(
    spec: &JobSpec,
    nodes: &[Node],
    owner_operates: bool,
    cluster_admins: &[String],
) -> Option<K8sStartRefusal> {
    spec.k8s.as_ref()?;
    if !k8s_start_permitted(&spec.user, owner_operates, cluster_admins) {
        return Some(K8sStartRefusal::OwnerNotPermitted(format!(
            "{} is no longer permitted to run a Kubernetes cluster job",
            spec.user
        )));
    }
    let outdated = nodes_without_cluster_capability(nodes);
    if outdated.is_empty() {
        return None;
    }
    Some(K8sStartRefusal::AgentsTooOld(format!(
        "a Kubernetes cluster job needs a newer spurd on {}",
        outdated.join(",")
    )))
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

    fn node_with(name: &str, capabilities: &[&str]) -> Node {
        let mut node = Node::new(name.into(), Default::default());
        node.capabilities = capabilities.iter().map(|c| c.to_string()).collect();
        node
    }

    #[test]
    fn k8s_start_permitted_for_an_operator_root_or_a_listed_admin() {
        let admins = vec!["erin".to_string()];
        assert!(k8s_start_permitted("alice", true, &admins));
        assert!(k8s_start_permitted("root", false, &admins));
        assert!(k8s_start_permitted("erin", false, &admins));
    }

    #[test]
    fn k8s_start_permitted_refuses_anyone_else() {
        let admins = vec!["erin".to_string()];
        assert!(!k8s_start_permitted("alice", false, &admins));
        assert!(!k8s_start_permitted("", false, &[]));
        assert!(!k8s_start_permitted("erin2", false, &admins));
    }

    #[test]
    fn start_refusal_ignores_ordinary_jobs() {
        let spec = JobSpec {
            user: "alice".into(),
            ..Default::default()
        };
        let nodes = [node_with("n1", &[])];
        assert_eq!(k8s_start_refusal(&spec, &nodes, false, &[]), None);
    }

    #[test]
    fn start_refusal_names_the_agents_without_the_capability() {
        let spec = JobSpec {
            user: "root".into(),
            ..cluster_spec()
        };
        let nodes = [
            node_with("n1", &[CAP_K8S_JOB_CLUSTER]),
            node_with("n2", &[]),
            node_with("n3", &[]),
        ];
        let Some(K8sStartRefusal::AgentsTooOld(detail)) =
            k8s_start_refusal(&spec, &nodes, false, &[])
        else {
            panic!("expected an agent refusal");
        };
        assert!(
            detail.contains("n2,n3") && !detail.contains("n1"),
            "{detail}"
        );
        assert_eq!(k8s_start_refusal(&spec, &nodes[..1], false, &[]), None);
    }

    #[test]
    fn start_refusal_puts_the_owner_before_the_agents() {
        let spec = JobSpec {
            user: "alice".into(),
            ..cluster_spec()
        };
        let nodes = [node_with("n1", &[])];
        assert!(matches!(
            k8s_start_refusal(&spec, &nodes, false, &[]),
            Some(K8sStartRefusal::OwnerNotPermitted(_))
        ));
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
            Err(K8sSubmitDenied::NameInUse(42))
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
            (K8sSubmitDenied::NameInUse(77), "77"),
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
        assert!(K8sSubmitDenied::NameInUse(77)
            .message()
            .contains("cluster name"));
    }

    #[test]
    fn permitted_for_operator_caller_owning_the_job() {
        assert!(k8s_submit_permitted(Some("ops"), true, "ops", false));
    }

    #[test]
    fn denied_for_plain_caller() {
        assert!(!k8s_submit_permitted(Some("alice"), false, "alice", false));
        assert!(!k8s_submit_permitted(Some("alice"), false, "alice", true));
    }

    #[test]
    fn denied_for_operator_submitting_for_a_plain_owner() {
        assert!(!k8s_submit_permitted(Some("ops"), true, "alice", false));
    }

    #[test]
    fn permitted_for_operator_submitting_for_an_operator_owner() {
        assert!(k8s_submit_permitted(Some("ops"), true, "bob", true));
    }

    #[test]
    fn no_identity_permits_root_and_accounting_operators_only() {
        assert!(k8s_submit_permitted(None, false, "root", false));
        assert!(k8s_submit_permitted(None, false, "bob", true));
        assert!(!k8s_submit_permitted(None, false, "bob", false));
    }
}
