// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Submit-time rules for Kubernetes cluster jobs (`JobSpec.k8s`).

use spur_core::auth::Identity;
use spur_core::config::AuthConfig;
use spur_core::job::{JobId, JobSpec};
use spur_core::node::{Node, CAP_K8S_JOB_CLUSTER};
use spur_core::rbac::resolve_role;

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

/// What the sources the controller can re-read at start say about a cluster job's owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OwnerEvidence {
    /// Some source grants the owner Operator or Administrator.
    pub permits: bool,
    /// Every source could be read: accounting is loaded (or off) and the group lookup worked.
    pub complete: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartGrant {
    Permitted,
    /// Nothing permits yet and a source was unreadable: wait, never cancel.
    Undetermined,
    /// Every source was read and none permits.
    Refused,
}

/// Whether evaluating the owner needs their NSS groups.
pub fn owner_groups_wanted(auth: &AuthConfig) -> bool {
    !auth.admin_groups.is_empty() || !auth.operator_groups.is_empty()
}

/// Runs the submit-time resolver on the owner named in the spec. The credential claims
/// (`is_admin`, a native uid-0 mint) are not in the spec, so they are never part of this.
pub fn owner_evidence(
    spec: &JobSpec,
    auth: &AuthConfig,
    accounting_level: Option<&str>,
    accounting_readable: bool,
    groups: Result<Vec<String>, String>,
) -> OwnerEvidence {
    let identity = Identity::posix(spec.user.clone(), spec.uid, spec.gid, false);
    let groups_read = groups.is_ok();
    let role = resolve_role(
        &identity,
        auth,
        accounting_level,
        accounting_readable,
        &groups.unwrap_or_default(),
        false,
    );
    OwnerEvidence {
        permits: role.operates_jobs(),
        complete: accounting_readable && groups_read,
    }
}

/// The owner's NSS groups, read the way the submit-time resolver reads them.
pub fn lookup_owner_groups(user: &str) -> Result<Vec<String>, String> {
    spur_core::privilege::named_user_groups(user).map_err(|e| e.to_string())
}

/// Reads every re-readable source for the owner of `spec` from the controller's own state.
pub fn read_owner_evidence(
    cluster: &crate::cluster::ClusterManager,
    spec: &JobSpec,
    groups: Result<Vec<String>, String>,
) -> OwnerEvidence {
    let cache = cluster.association_cache();
    owner_evidence(
        spec,
        &cluster.config().auth,
        cache.admin_level(&spec.user).as_deref(),
        cluster.association_limits_readable(),
        groups,
    )
}

/// Whether the owner's permission rests on something the start cannot re-read, which is the case
/// when the sources the controller can read would not have granted it on their own.
pub fn submit_grant_unverifiable(
    cluster: &crate::cluster::ClusterManager,
    spec: &JobSpec,
    groups: Result<Vec<String>, String>,
) -> bool {
    let evidence = read_owner_evidence(cluster, spec, groups);
    k8s_start_grant(&spec.user, evidence, false) != StartGrant::Permitted
}

/// The start-time decision: the check exists to catch a revoked owner, so a grant that came from
/// the caller's credential (`submit_grant_unverifiable`) stands, and an unreadable source defers.
pub fn k8s_start_grant(
    owner: &str,
    evidence: OwnerEvidence,
    submit_grant_unverifiable: bool,
) -> StartGrant {
    if submit_grant_unverifiable || owner == "root" || evidence.permits {
        return StartGrant::Permitted;
    }
    if evidence.complete {
        return StartGrant::Refused;
    }
    StartGrant::Undetermined
}

/// Why a cluster job cannot start on its placement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum K8sStartRefusal {
    /// The owner may no longer run a cluster job; the job ends.
    OwnerNotPermitted(String),
    /// The owner's permission cannot be read yet; the job waits.
    OwnerUndetermined(String),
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
    evidence: OwnerEvidence,
) -> Option<K8sStartRefusal> {
    let k8s = spec.k8s.as_ref()?;
    match k8s_start_grant(&spec.user, evidence, k8s.submit_grant_unverifiable) {
        StartGrant::Permitted => {}
        StartGrant::Refused => {
            return Some(K8sStartRefusal::OwnerNotPermitted(format!(
                "{} is no longer permitted to run a Kubernetes cluster job",
                spec.user
            )))
        }
        StartGrant::Undetermined => {
            return Some(K8sStartRefusal::OwnerUndetermined(format!(
                "waiting to check that {} may run a Kubernetes cluster job: \
                 accounting or the group lookup is not available yet",
                spec.user
            )))
        }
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
            submit_grant_unverifiable: false,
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

    const FOUND: OwnerEvidence = OwnerEvidence {
        permits: true,
        complete: true,
    };
    const DENIED: OwnerEvidence = OwnerEvidence {
        permits: false,
        complete: true,
    };
    const UNREAD: OwnerEvidence = OwnerEvidence {
        permits: false,
        complete: false,
    };

    fn owner_spec(user: &str) -> JobSpec {
        JobSpec {
            user: user.into(),
            uid: 1000,
            gid: 1000,
            ..Default::default()
        }
    }

    fn groups(names: &[&str]) -> Result<Vec<String>, String> {
        Ok(names.iter().map(|g| g.to_string()).collect())
    }

    #[test]
    fn k8s_start_grant_permits_a_granted_owner_and_root() {
        assert_eq!(
            k8s_start_grant("alice", FOUND, false),
            StartGrant::Permitted
        );
        assert_eq!(
            k8s_start_grant("root", DENIED, false),
            StartGrant::Permitted
        );
        assert_eq!(
            k8s_start_grant("root", UNREAD, false),
            StartGrant::Permitted
        );
    }

    #[test]
    fn k8s_start_grant_refuses_only_when_every_source_was_read() {
        assert_eq!(k8s_start_grant("alice", DENIED, false), StartGrant::Refused);
        assert_eq!(k8s_start_grant("", DENIED, false), StartGrant::Refused);
    }

    #[test]
    fn k8s_start_grant_defers_while_a_source_is_unreadable() {
        assert_eq!(
            k8s_start_grant("alice", UNREAD, false),
            StartGrant::Undetermined
        );
    }

    #[test]
    fn k8s_start_grant_unverifiable_grant_wins_over_a_negative_answer() {
        assert_eq!(
            k8s_start_grant("alice", DENIED, true),
            StartGrant::Permitted
        );
        assert_eq!(
            k8s_start_grant("alice", UNREAD, true),
            StartGrant::Permitted
        );
    }

    #[test]
    fn evidence_reads_accounting_cluster_admins_and_groups() {
        let auth = AuthConfig {
            cluster_admins: vec!["erin".into()],
            operator_groups: vec!["ops".into()],
            ..Default::default()
        };
        let spec = owner_spec("alice");

        let accounting = owner_evidence(&spec, &auth, Some("Operator"), true, groups(&[]));
        assert_eq!(accounting, FOUND);
        let by_group = owner_evidence(&spec, &auth, None, true, groups(&["ops"]));
        assert_eq!(by_group, FOUND);
        let listed = owner_evidence(&owner_spec("erin"), &auth, None, true, groups(&[]));
        assert_eq!(listed, FOUND);
        let nobody = owner_evidence(&spec, &auth, Some("None"), true, groups(&["users"]));
        assert_eq!(nobody, DENIED);
    }

    #[test]
    fn evidence_is_incomplete_for_a_cold_cache_or_a_failed_group_lookup() {
        let auth = AuthConfig {
            operator_groups: vec!["ops".into()],
            ..Default::default()
        };
        let spec = owner_spec("alice");

        let cold = owner_evidence(&spec, &auth, None, false, groups(&["users"]));
        assert_eq!(cold, UNREAD);
        let lookup_failed = owner_evidence(&spec, &auth, None, true, Err("nss down".into()));
        assert_eq!(lookup_failed, UNREAD);
    }

    #[test]
    fn evidence_does_not_take_uid_zero_as_an_administrator() {
        let auth = AuthConfig {
            allow_uid_zero_administrator: true,
            ..Default::default()
        };
        let spec = JobSpec {
            uid: 0,
            ..owner_spec("alice")
        };
        assert_eq!(
            owner_evidence(&spec, &auth, None, true, groups(&[])),
            DENIED
        );
    }

    #[test]
    fn owner_groups_are_wanted_only_when_a_group_list_is_configured() {
        let mut auth = AuthConfig::default();
        assert!(!owner_groups_wanted(&auth));
        auth.admin_groups = vec!["wheel".into()];
        assert!(owner_groups_wanted(&auth));
    }

    #[test]
    fn start_refusal_ignores_ordinary_jobs() {
        let nodes = [node_with("n1", &[])];
        assert_eq!(
            k8s_start_refusal(&owner_spec("alice"), &nodes, DENIED),
            None
        );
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
        let Some(K8sStartRefusal::AgentsTooOld(detail)) = k8s_start_refusal(&spec, &nodes, DENIED)
        else {
            panic!("expected an agent refusal");
        };
        assert!(
            detail.contains("n2,n3") && !detail.contains("n1"),
            "{detail}"
        );
        assert_eq!(k8s_start_refusal(&spec, &nodes[..1], DENIED), None);
    }

    #[test]
    fn start_refusal_puts_the_owner_before_the_agents() {
        let spec = JobSpec {
            user: "alice".into(),
            ..cluster_spec()
        };
        let nodes = [node_with("n1", &[])];
        assert!(matches!(
            k8s_start_refusal(&spec, &nodes, DENIED),
            Some(K8sStartRefusal::OwnerNotPermitted(_))
        ));
        assert!(matches!(
            k8s_start_refusal(&spec, &nodes, UNREAD),
            Some(K8sStartRefusal::OwnerUndetermined(_))
        ));
    }

    #[test]
    fn start_refusal_honours_a_grant_recorded_at_submit() {
        let mut spec = JobSpec {
            user: "alice".into(),
            ..cluster_spec()
        };
        if let Some(k8s) = spec.k8s.as_mut() {
            k8s.submit_grant_unverifiable = true;
        }
        let nodes = [node_with("n1", &[CAP_K8S_JOB_CLUSTER])];
        assert_eq!(k8s_start_refusal(&spec, &nodes, DENIED), None);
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
