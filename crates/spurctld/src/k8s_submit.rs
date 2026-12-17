// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Submit-time rules for Kubernetes cluster jobs (`JobSpec.k8s`).

use spur_core::auth::Identity;
use spur_core::config::{AuthConfig, CgroupConfig};
use spur_core::job::{JobId, JobSpec};
use spur_core::node::{Node, CAP_K8S_JOB_CLUSTER};
use spur_core::rbac::resolve_role;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum K8sSubmitDenied {
    FeatureOff,
    NotExclusive,
    Requeue,
    Srun,
    NameInUse { name: String, job: JobId },
    Unsupported(&'static str),
    Invalid(String),
}

/// Cluster jobs are driven by loops that only run under `[cluster] enabled`.
pub const FEATURE_OFF_MESSAGE: &str = "Kubernetes cluster jobs need [cluster] enabled = true in \
     spur.conf on the controller; set it on every controller and restart spurctld";

impl K8sSubmitDenied {
    /// A message that names the problem and what to change.
    pub fn message(&self) -> String {
        match self {
            Self::FeatureOff => FEATURE_OFF_MESSAGE.into(),
            Self::NotExclusive => "a Kubernetes cluster job needs whole nodes: \
                 add --exclusive"
                .into(),
            Self::Requeue => "a Kubernetes cluster job cannot be requeued: \
                 remove --requeue"
                .into(),
            Self::Srun => "a Kubernetes cluster job cannot be run as an srun command; \
                 submit it with sbatch or allocate it with salloc --k8s"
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
/// `cluster_enabled` is whether this controller booted with the cluster loops running.
/// `cgroup` is the site's limits config, which turns a memory request into the limit a node gets.
pub fn k8s_submit_ruling(
    spec: &JobSpec,
    name_owner: Option<JobId>,
    cluster_enabled: bool,
    cgroup: &CgroupConfig,
) -> Result<(), K8sSubmitDenied> {
    let Some(k8s) = spec.k8s.as_ref() else {
        return Ok(());
    };
    if !cluster_enabled {
        return Err(K8sSubmitDenied::FeatureOff);
    }
    k8s.validate(spec.num_nodes)
        .map_err(K8sSubmitDenied::Invalid)?;
    k8s.validate_memory(spec.num_nodes, spec.memory_per_node_mb, cgroup)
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
    // An `srun`-dispatched job runs a command, not a held batch script the cluster hands over; the
    // lifecycle's `still_running`/`cluster_usable` handover does not cover it. A `salloc --k8s`
    // allocation is interactive without `srun_job`, so this does not block it.
    if spec.srun_job {
        return Err(K8sSubmitDenied::Srun);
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
    evidence_for(
        &identity,
        auth,
        accounting_level,
        accounting_readable,
        groups,
    )
}

fn evidence_for(
    identity: &Identity,
    auth: &AuthConfig,
    accounting_level: Option<&str>,
    accounting_readable: bool,
    groups: Result<Vec<String>, String>,
) -> OwnerEvidence {
    let groups_read = groups.is_ok();
    let role = resolve_role(
        identity,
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
    // Read before the level: a cache load landing in between can then only defer, never pair a
    // stale "none" level with readable=true.
    let readable = cluster.association_limits_readable();
    owner_evidence(
        spec,
        &cluster.config().auth,
        cache.admin_level(&spec.user).as_deref(),
        readable,
        groups,
    )
}

/// Everything the submit gate reads, gathered once so the verdict and the recorded flag cannot
/// come from two different reads.
pub struct SubmitInputs<'a> {
    pub caller: Option<&'a Identity>,
    pub owner: &'a str,
    /// Whether `[auth] mode = "disabled"`. With no verified caller, a cluster job is admitted
    /// only then, since the owner name is otherwise client-asserted.
    pub auth_disabled: bool,
    /// The caller's accounting level; `None` when unset or not loaded.
    pub accounting_level: Option<String>,
    pub accounting_readable: bool,
    /// The caller's NSS groups; an `Err` is read as no groups, as the role resolver does.
    pub groups: Result<Vec<String>, String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SubmitGrant {
    pub permitted: bool,
    /// The grant rests on the caller's credential alone, which a start cannot re-read.
    pub unverifiable: bool,
}

/// The submit verdict plus whether the grant is unverifiable. The flag needs positive evidence; an
/// unreadable source never sets it, since that would make a revocable grant permanent.
pub fn k8s_submit_grant(auth: &AuthConfig, inputs: SubmitInputs<'_>) -> SubmitGrant {
    let SubmitInputs {
        caller,
        owner,
        auth_disabled,
        accounting_level,
        accounting_readable,
        groups,
    } = inputs;
    let Some(caller) = caller else {
        return SubmitGrant {
            permitted: k8s_submit_permitted(None, false, owner, auth_disabled),
            unverifiable: false,
        };
    };
    let level = accounting_level.as_deref();
    let role = resolve_role(
        caller,
        auth,
        level,
        accounting_readable,
        &groups.clone().unwrap_or_default(),
        false,
    );
    let permitted = k8s_submit_permitted(
        Some(&caller.user),
        role.operates_jobs(),
        owner,
        auth_disabled,
    );
    let credential_granted = caller.is_admin
        || (auth.allow_uid_zero_administrator && caller.uid == 0 && caller.trusted_unix);
    let rebuildable = Identity::posix(caller.user.clone(), caller.uid, caller.gid, false);
    let evidence = evidence_for(&rebuildable, auth, level, accounting_readable, groups);
    let unverifiable = permitted
        && caller.user == owner
        && credential_granted
        && evaluate_grant(owner, evidence, auth_disabled, false) == StartGrant::Refused;
    SubmitGrant {
        permitted,
        unverifiable,
    }
}

/// Whether the owner's grant stands whatever the evidence says, so reading it is pointless.
pub fn grant_stands_without_evidence(
    owner: &str,
    auth_disabled: bool,
    submit_grant_unverifiable: bool,
) -> bool {
    auth_disabled || submit_grant_unverifiable || owner == "root"
}

/// The owner-privilege re-check, run at start and at submit to decide whether the submit verdict can
/// be re-read. It catches a revoked owner; an unreadable source defers rather than cancels.
pub fn evaluate_grant(
    owner: &str,
    evidence: OwnerEvidence,
    auth_disabled: bool,
    submit_grant_unverifiable: bool,
) -> StartGrant {
    if grant_stands_without_evidence(owner, auth_disabled, submit_grant_unverifiable)
        || evidence.permits
    {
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
    /// Nothing on this controller drives a cluster job's cluster; the job ends rather than hold
    /// its nodes forever.
    FeatureOff(String),
    /// The owner may no longer run a cluster job; the job ends.
    OwnerNotPermitted(String),
    /// The owner's permission cannot be read yet; the job waits.
    OwnerUndetermined(String),
    /// Some agent cannot host a cluster job (too old, or not running as root); the job waits.
    AgentsUnsupported(String),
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
    auth_disabled: bool,
) -> Option<K8sStartRefusal> {
    let k8s = spec.k8s.as_ref()?;
    match evaluate_grant(
        &spec.user,
        evidence,
        auth_disabled,
        k8s.submit_grant_unverifiable,
    ) {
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
    Some(K8sStartRefusal::AgentsUnsupported(format!(
        "the spurd on {} does not support Kubernetes cluster jobs: \
         it must be a version that supports them and run as root",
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
    fn evaluate_grant_permits_a_granted_owner_and_root() {
        assert_eq!(
            evaluate_grant("alice", FOUND, false, false),
            StartGrant::Permitted
        );
        assert_eq!(
            evaluate_grant("root", DENIED, false, false),
            StartGrant::Permitted
        );
        assert_eq!(
            evaluate_grant("root", UNREAD, false, false),
            StartGrant::Permitted
        );
    }

    #[test]
    fn evaluate_grant_refuses_only_when_every_source_was_read() {
        assert_eq!(
            evaluate_grant("alice", DENIED, false, false),
            StartGrant::Refused
        );
        assert_eq!(
            evaluate_grant("", DENIED, false, false),
            StartGrant::Refused
        );
    }

    #[test]
    fn evaluate_grant_defers_while_a_source_is_unreadable() {
        assert_eq!(
            evaluate_grant("alice", UNREAD, false, false),
            StartGrant::Undetermined
        );
    }

    #[test]
    fn evaluate_grant_unverifiable_grant_wins_over_a_negative_answer() {
        assert_eq!(
            evaluate_grant("alice", DENIED, false, true),
            StartGrant::Permitted
        );
        assert_eq!(
            evaluate_grant("alice", UNREAD, false, true),
            StartGrant::Permitted
        );
    }

    #[test]
    fn evaluate_grant_permits_any_owner_when_auth_is_disabled() {
        assert_eq!(
            evaluate_grant("alice", DENIED, true, false),
            StartGrant::Permitted
        );
        assert_eq!(
            evaluate_grant("alice", UNREAD, true, false),
            StartGrant::Permitted
        );
    }

    fn caller(user: &str, is_admin: bool) -> Identity {
        Identity {
            user: user.into(),
            uid: 1000,
            gid: 1000,
            is_admin,
            trusted_unix: true,
        }
    }

    fn submit_inputs<'a>(
        caller: &'a Identity,
        level: Option<&str>,
        readable: bool,
        groups: Result<Vec<String>, String>,
    ) -> SubmitInputs<'a> {
        SubmitInputs {
            caller: Some(caller),
            owner: &caller.user,
            auth_disabled: false,
            accounting_level: level.map(str::to_string),
            accounting_readable: readable,
            groups,
        }
    }

    fn grant_auth() -> AuthConfig {
        AuthConfig {
            cluster_admins: vec!["erin".into()],
            operator_groups: vec!["ops".into()],
            ..Default::default()
        }
    }

    const GRANTED: SubmitGrant = SubmitGrant {
        permitted: true,
        unverifiable: false,
    };

    #[test]
    fn submit_grant_from_a_rebuildable_source_is_not_flagged() {
        let auth = grant_auth();
        let alice = caller("alice", false);
        let by_accounting = submit_inputs(&alice, Some("Operator"), true, groups(&[]));
        assert_eq!(k8s_submit_grant(&auth, by_accounting), GRANTED);
        let by_group = submit_inputs(&alice, None, true, groups(&["ops"]));
        assert_eq!(k8s_submit_grant(&auth, by_group), GRANTED);
        let erin = caller("erin", false);
        let listed = submit_inputs(&erin, None, true, groups(&[]));
        assert_eq!(k8s_submit_grant(&auth, listed), GRANTED);
    }

    #[test]
    fn submit_grant_by_credential_alone_is_flagged_when_everything_was_read() {
        let auth = grant_auth();
        let carol = caller("carol", true);
        let inputs = submit_inputs(&carol, Some("None"), true, groups(&["users"]));
        assert_eq!(
            k8s_submit_grant(&auth, inputs),
            SubmitGrant {
                permitted: true,
                unverifiable: true
            }
        );
    }

    #[test]
    fn submit_grant_by_native_uid_zero_is_flagged() {
        let auth = AuthConfig {
            allow_uid_zero_administrator: true,
            ..Default::default()
        };
        let mut zero = caller("zed", false);
        zero.uid = 0;
        let inputs = submit_inputs(&zero, None, true, groups(&[]));
        assert!(k8s_submit_grant(&auth, inputs).unverifiable);
    }

    #[test]
    fn submit_grant_by_credential_and_a_group_is_not_flagged() {
        let auth = grant_auth();
        let carol = caller("carol", true);
        let inputs = submit_inputs(&carol, None, true, groups(&["ops"]));
        assert_eq!(k8s_submit_grant(&auth, inputs), GRANTED);
    }

    #[test]
    fn submit_grant_with_a_failed_group_lookup_is_never_flagged() {
        let auth = grant_auth();
        let alice = caller("alice", false);
        let by_accounting = submit_inputs(&alice, Some("Operator"), true, Err("nss".into()));
        assert_eq!(k8s_submit_grant(&auth, by_accounting), GRANTED);
        let nothing = submit_inputs(&alice, None, true, Err("nss".into()));
        assert!(!k8s_submit_grant(&auth, nothing).permitted);

        let carol = caller("carol", true);
        let credential = submit_inputs(&carol, None, true, Err("nss".into()));
        let grant = k8s_submit_grant(&auth, credential);
        assert!(grant.permitted && !grant.unverifiable);
    }

    #[test]
    fn submit_grant_by_credential_during_a_cold_cache_is_not_flagged() {
        let auth = grant_auth();
        let carol = caller("carol", true);
        let inputs = submit_inputs(&carol, None, false, groups(&[]));
        let grant = k8s_submit_grant(&auth, inputs);
        assert!(grant.permitted && !grant.unverifiable);
    }

    #[test]
    fn submit_grant_is_denied_when_nothing_grants_the_caller() {
        let auth = grant_auth();
        let alice = caller("alice", false);
        let inputs = submit_inputs(&alice, Some("None"), true, groups(&["users"]));
        assert_eq!(
            k8s_submit_grant(&auth, inputs),
            SubmitGrant {
                permitted: false,
                unverifiable: false
            }
        );
    }

    #[test]
    fn submit_grant_without_a_caller_is_admitted_only_when_auth_is_disabled() {
        let auth = grant_auth();
        let inputs = |owner: &'static str, auth_disabled| SubmitInputs {
            caller: None,
            owner,
            auth_disabled,
            accounting_level: None,
            accounting_readable: true,
            groups: Ok(Vec::new()),
        };
        assert!(k8s_submit_grant(&auth, inputs("root", true)).permitted);
        assert!(k8s_submit_grant(&auth, inputs("bob", true)).permitted);
        assert!(!k8s_submit_grant(&auth, inputs("root", false)).permitted);
        assert!(!k8s_submit_grant(&auth, inputs("bob", false)).permitted);
    }

    #[test]
    fn submit_grant_for_another_owner_is_refused() {
        let auth = grant_auth();
        let carol = caller("carol", true);
        let mut inputs = submit_inputs(&carol, None, true, groups(&[]));
        inputs.owner = "olga";
        assert!(!k8s_submit_grant(&auth, inputs).permitted);
    }

    #[test]
    fn submit_and_start_agree_for_the_same_evidence() {
        let auth = grant_auth();

        // A verified Operator: submit permits without flagging, and the start re-check reaches the
        // same verdict over the same evidence.
        let alice = caller("alice", false);
        let grant = k8s_submit_grant(
            &auth,
            submit_inputs(&alice, Some("Operator"), true, groups(&[])),
        );
        assert_eq!(grant, GRANTED);
        let op_evidence = owner_evidence(
            &owner_spec("alice"),
            &auth,
            Some("Operator"),
            true,
            groups(&[]),
        );
        assert_eq!(
            evaluate_grant("alice", op_evidence, false, grant.unverifiable),
            StartGrant::Permitted
        );

        // A verified non-operator submitting as themselves: submit refuses, and the start agrees
        // (nothing grants the owner).
        let bob = caller("bob", false);
        let refused = k8s_submit_grant(
            &auth,
            submit_inputs(&bob, Some("None"), true, groups(&["users"])),
        );
        assert!(!refused.permitted);
        let bob_evidence = owner_evidence(
            &owner_spec("bob"),
            &auth,
            Some("None"),
            true,
            groups(&["users"]),
        );
        assert_eq!(
            evaluate_grant("bob", bob_evidence, false, refused.unverifiable),
            StartGrant::Refused
        );

        // Unverified caller under permissive auth: submit refuses (owner name is client-asserted).
        let unverified = k8s_submit_grant(
            &auth,
            SubmitInputs {
                caller: None,
                owner: "bob",
                auth_disabled: false,
                accounting_level: None,
                accounting_readable: true,
                groups: Ok(Vec::new()),
            },
        );
        assert!(!unverified.permitted);

        // Disabled auth: submit admits a non-root owner with no grant, and the start must not
        // cancel it, because the start honours the same disabled mode.
        let disabled = k8s_submit_grant(
            &auth,
            SubmitInputs {
                caller: None,
                owner: "bob",
                auth_disabled: true,
                accounting_level: None,
                accounting_readable: true,
                groups: Ok(Vec::new()),
            },
        );
        assert!(disabled.permitted && !disabled.unverifiable);
        assert_eq!(
            evaluate_grant("bob", bob_evidence, true, disabled.unverifiable),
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
            k8s_start_refusal(&owner_spec("alice"), &nodes, DENIED, false),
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
        let Some(K8sStartRefusal::AgentsUnsupported(detail)) =
            k8s_start_refusal(&spec, &nodes, DENIED, false)
        else {
            panic!("expected an agent refusal");
        };
        assert!(
            detail.contains("n2,n3") && !detail.contains("n1"),
            "{detail}"
        );
        assert_eq!(
            detail,
            "the spurd on n2,n3 does not support Kubernetes cluster jobs: \
             it must be a version that supports them and run as root"
        );
        assert_eq!(k8s_start_refusal(&spec, &nodes[..1], DENIED, false), None);
    }

    #[test]
    fn start_refusal_puts_the_owner_before_the_agents() {
        let spec = JobSpec {
            user: "alice".into(),
            ..cluster_spec()
        };
        let nodes = [node_with("n1", &[])];
        assert!(matches!(
            k8s_start_refusal(&spec, &nodes, DENIED, false),
            Some(K8sStartRefusal::OwnerNotPermitted(_))
        ));
        assert!(matches!(
            k8s_start_refusal(&spec, &nodes, UNREAD, false),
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
        assert_eq!(k8s_start_refusal(&spec, &nodes, DENIED, false), None);
    }

    #[test]
    fn ruling_ignores_ordinary_jobs() {
        let spec = JobSpec {
            requeue: true,
            array_spec: Some("1-3".into()),
            ..Default::default()
        };
        assert_eq!(
            k8s_submit_ruling(&spec, Some(9), true, &CgroupConfig::default()),
            Ok(())
        );
    }

    #[test]
    fn ruling_rejects_invalid_cluster_request() {
        let bad_name = JobSpec {
            k8s: k8s("Bad_Name", 1),
            ..cluster_spec()
        };
        assert!(matches!(
            k8s_submit_ruling(&bad_name, None, true, &CgroupConfig::default()),
            Err(K8sSubmitDenied::Invalid(_))
        ));
        let too_many_cp = JobSpec {
            num_nodes: 2,
            k8s: k8s("dev", 3),
            ..cluster_spec()
        };
        assert!(matches!(
            k8s_submit_ruling(&too_many_cp, None, true, &CgroupConfig::default()),
            Err(K8sSubmitDenied::Invalid(_))
        ));
    }

    #[test]
    fn ruling_refuses_a_memory_request_below_the_nodes_floor() {
        let cgroup = CgroupConfig::default();
        let single = JobSpec {
            num_nodes: 1,
            memory_per_node_mb: Some(1500),
            ..cluster_spec()
        };
        let Err(K8sSubmitDenied::Invalid(msg)) = k8s_submit_ruling(&single, None, true, &cgroup)
        else {
            panic!("a request below the floor is refused");
        };
        assert!(msg.contains("1792 MiB"), "{msg}");
        let roomy = JobSpec {
            memory_per_node_mb: Some(4096),
            ..single.clone()
        };
        assert_eq!(k8s_submit_ruling(&roomy, None, true, &cgroup), Ok(()));
        let none = JobSpec {
            memory_per_node_mb: None,
            ..single
        };
        assert_eq!(k8s_submit_ruling(&none, None, true, &cgroup), Ok(()));
    }

    #[test]
    fn ruling_rejects_non_exclusive() {
        let spec = JobSpec {
            exclusive: false,
            ..cluster_spec()
        };
        assert_eq!(
            k8s_submit_ruling(&spec, None, true, &CgroupConfig::default()),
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
            k8s_submit_ruling(&spec, None, true, &CgroupConfig::default()),
            Err(K8sSubmitDenied::Requeue)
        );
    }

    #[test]
    fn ruling_rejects_an_srun_job() {
        let spec = JobSpec {
            srun_job: true,
            ..cluster_spec()
        };
        assert_eq!(
            k8s_submit_ruling(&spec, None, true, &CgroupConfig::default()),
            Err(K8sSubmitDenied::Srun)
        );
        assert!(K8sSubmitDenied::Srun.message().contains("srun"));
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
            k8s_submit_ruling(&array, None, true, &CgroupConfig::default()),
            Err(K8sSubmitDenied::Unsupported("job arrays"))
        );
        assert_eq!(
            k8s_submit_ruling(&het, None, true, &CgroupConfig::default()),
            Err(K8sSubmitDenied::Unsupported("heterogeneous jobs"))
        );
        assert_eq!(
            k8s_submit_ruling(&container, None, true, &CgroupConfig::default()),
            Err(K8sSubmitDenied::Unsupported("container images"))
        );
    }

    #[test]
    fn ruling_rejects_name_in_use() {
        assert_eq!(
            k8s_submit_ruling(&cluster_spec(), Some(42), true, &CgroupConfig::default()),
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
            k8s_submit_ruling(&spec, Some(1), true, &CgroupConfig::default()),
            Err(K8sSubmitDenied::Invalid(_))
        ));
    }

    #[test]
    fn ruling_refuses_a_cluster_job_when_the_feature_is_off() {
        assert_eq!(
            k8s_submit_ruling(&cluster_spec(), None, false, &CgroupConfig::default()),
            Err(K8sSubmitDenied::FeatureOff)
        );
        assert_eq!(
            k8s_submit_ruling(&JobSpec::default(), None, false, &CgroupConfig::default()),
            Ok(())
        );
    }

    #[test]
    fn ruling_accepts_valid_exclusive_cluster_job() {
        assert_eq!(
            k8s_submit_ruling(&cluster_spec(), None, true, &CgroupConfig::default()),
            Ok(())
        );
    }

    #[test]
    fn denial_messages_name_the_fix() {
        let cases = [
            (K8sSubmitDenied::FeatureOff, "[cluster] enabled = true"),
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
