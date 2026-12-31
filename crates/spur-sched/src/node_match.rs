// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Shared node-placement matching used by both the scheduler and the
//! pending-reason classifier so the two cannot drift. Capacity is not checked
//! here: callers apply their own (scheduler vs total, pending-reason vs free).

use std::collections::HashSet;

use chrono::{DateTime, Utc};
use tracing::warn;

use spur_core::job::Job;
use spur_core::node::Node;
use spur_core::node_eligibility::NodeRefusal;
use spur_core::reservation::Reservation;
use spur_core::script_placement::ScriptPlacement;

/// Job placement constraints, parsed once and reused across all candidate nodes.
pub struct NodePlacement<'a> {
    job: &'a Job,
    /// Expanded, deduplicated `--nodelist`, whose cardinality determines
    /// whether the request is a candidate pool or an additive requirement.
    /// Falls back to `job.preferred_nodes` (a QOS/account grp-node admission
    /// credit) when the job didn't request one explicitly and this instance
    /// was built via [`new`](NodePlacement::new), so placement honors the
    /// same reuse assumption admission made. Instances built via
    /// [`new_ignoring_preferred_nodes`](NodePlacement::new_ignoring_preferred_nodes)
    /// never see that fallback.
    nodelist: Option<HashSet<String>>,
    /// `--exclude` deny-list (expanded from hostlist).
    exclude: HashSet<String>,
    /// Requested `--constraint` features (all must be present on a node).
    required_features: Vec<&'a str>,
    /// Partitions the job may run in (`--partition` OR-list).
    partitions: Vec<&'a str>,
}

impl<'a> NodePlacement<'a> {
    /// Parse a job's placement constraints once.
    pub fn new(job: &'a Job) -> Self {
        Self::build(job, true)
    }

    /// Like [`new`](Self::new), but never falls back to `job.preferred_nodes`.
    ///
    /// Admission's own reuse-credit computation (the QOS and account
    /// grp-node gates in spurctld) calls this while it is still in the
    /// middle of *computing* `job.preferred_nodes` for the same job: the
    /// account gate runs first and may already have written its own credited
    /// nodes into the field before the QOS gate runs. If that gate's own
    /// `NodePlacement` fell back to the field, the account's credit would
    /// leak in as a spurious nodelist restriction on the QOS's independent
    /// reuse computation. Use `new` (which intentionally honors
    /// `preferred_nodes`) for actual scheduling/placement, once both gates
    /// have finished computing their credits for the job.
    pub fn new_ignoring_preferred_nodes(job: &'a Job) -> Self {
        Self::build(job, false)
    }

    fn build(job: &'a Job, use_preferred_nodes: bool) -> Self {
        let nodelist = job
            .spec
            .nodelist
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(|s| HashSet::from_iter(expand_hostlist_or_split(s)))
            .or_else(|| {
                (use_preferred_nodes && !job.preferred_nodes.is_empty())
                    .then(|| job.preferred_nodes.clone())
            });

        let exclude = job
            .spec
            .exclude
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(|s| HashSet::from_iter(expand_hostlist_or_split(s)))
            .unwrap_or_default();

        let required_features =
            spur_core::constraints::Constraints::parse(job.spec.constraint.as_deref())
                .map(|constraints| constraints.features)
                // Invalid requests must not become unconstrained candidates.
                .unwrap_or_else(|_| vec![job.spec.constraint.as_deref().unwrap_or_default()]);

        let partitions = job
            .spec
            .partition
            .as_deref()
            .map(|p| p.split(',').map(str::trim).collect())
            .unwrap_or_default();

        Self {
            job,
            nodelist,
            exclude,
            required_features,
            partitions,
        }
    }

    /// True if the job's `--nodelist`/`--exclude` permit this node by name.
    /// Name-only check: no partition, feature, capacity, or state involved.
    pub fn allows_name(&self, name: &str) -> bool {
        if let Some(ref allowed) = self.nodelist {
            if !self.nodelist_is_additive() && !allowed.contains(name) {
                return false;
            }
        }
        !self.exclude.contains(name)
    }

    pub fn nodelist_is_additive(&self) -> bool {
        let Some(ref nodelist) = self.nodelist else {
            return false;
        };
        (self.job.spec.num_nodes as usize).max(1) > nodelist.len()
    }

    pub fn is_listed(&self, name: &str) -> bool {
        self.nodelist
            .as_ref()
            .is_some_and(|nodelist| nodelist.contains(name))
    }

    /// Narrows `candidates`, indices into `nodes`, to agents that launch the job as
    /// placed. `None` when an additive `--nodelist` needs one that would not.
    pub fn without_misplacing_agents(
        &self,
        nodes: &[Node],
        mut candidates: Vec<usize>,
        script_placement_default: ScriptPlacement,
    ) -> Option<Vec<usize>> {
        let misplaces = |i: usize| nodes[i].reads_placement_off_script();
        // Before the job check, which scans the script: with every agent upgraded, no pass scans.
        if !candidates.iter().any(|&i| misplaces(i))
            || !self
                .job
                .spec
                .needs_placement_aware_agents(script_placement_default)
        {
            return Some(candidates);
        }
        if self.nodelist_is_additive()
            && candidates
                .iter()
                .any(|&i| misplaces(i) && self.is_listed(&nodes[i].name))
        {
            return None;
        }
        candidates.retain(|&i| !misplaces(i));
        Some(candidates)
    }

    /// True if the node is in one of the job's requested partitions (or the job
    /// requested no partition).
    pub fn in_partition(&self, node: &Node) -> bool {
        if self.partitions.is_empty() {
            return true;
        }
        self.partitions
            .iter()
            .any(|rp| node.partitions.iter().any(|np| np == rp))
    }

    /// True if the node carries every requested `--constraint` feature.
    pub fn has_features(&self, node: &Node) -> bool {
        self.required_features
            .iter()
            .all(|f| node.features.iter().any(|nf| nf == f))
    }

    /// Load-independent placement identity: [`could_use`](Self::could_use) and reservations,
    /// ignoring node state and free capacity.
    pub fn eligible(&self, node: &Node, reservations: &[Reservation], now: DateTime<Utc>) -> bool {
        self.could_use(node) && self.reservation_ok(node, reservations, now)
    }

    /// True if the job asks for this node and the node can run such a job.
    pub fn could_use(&self, node: &Node) -> bool {
        self.asks_for(node) && self.job.spec.node_refusal(node).is_none()
    }

    fn asks_for(&self, node: &Node) -> bool {
        self.allows_name(&node.name) && self.in_partition(node) && self.has_features(node)
    }

    /// Why the job is refused by `nodes` it would otherwise be [`eligible`](Self::eligible) on,
    /// for the pending reason of a job that has too few others.
    pub fn refusal_among<'n>(
        &self,
        nodes: impl IntoIterator<Item = &'n Node>,
        reservations: &[Reservation],
        now: DateTime<Utc>,
    ) -> Option<NodeRefusal> {
        nodes
            .into_iter()
            .filter(|node| self.asks_for(node) && self.reservation_ok(node, reservations, now))
            .find_map(|node| self.job.spec.node_refusal(node))
    }

    /// [`refusal_among`](Self::refusal_among) the big enough nodes that an additive `--nodelist` names.
    /// Such a job cannot start: placing it on other nodes would silently drop the one it asked for.
    pub fn listed_node_refusal<'n>(
        &self,
        nodes: impl IntoIterator<Item = &'n Node>,
        reservations: &[Reservation],
        now: DateTime<Utc>,
        required: &spur_core::resource::ResourceRequest,
    ) -> Option<NodeRefusal> {
        if !self.nodelist_is_additive() {
            return None;
        }
        let listed = nodes
            .into_iter()
            .filter(|node| self.is_listed(&node.name) && node.can_ever_satisfy(required));
        self.refusal_among(listed, reservations, now)
    }

    /// [`eligible`](Self::eligible) plus runtime state (schedulable,
    /// exclusive-idle), still ignoring free capacity.
    pub fn matches(&self, node: &Node, reservations: &[Reservation], now: DateTime<Utc>) -> bool {
        // A node claimed by the managed k0s cluster is owned by the k8s
        // scheduler; Spur must not also place jobs on it (no GPU double-booking).
        !node.is_k0s_reserved() && self.matches_ignoring_k0s(node, reservations, now)
    }

    /// [`matches`](Self::matches) without the k0s-reservation gate, so the pending-reason
    /// classifier can ask "would this node match if it weren't reserved for k0s?".
    pub fn matches_ignoring_k0s(
        &self,
        node: &Node,
        reservations: &[Reservation],
        now: DateTime<Utc>,
    ) -> bool {
        if !self.eligible(node, reservations, now) {
            return false;
        }
        if !node.is_schedulable() {
            return false;
        }
        // Exclusive jobs need an idle node.
        if self.job.spec.exclusive
            && (node.alloc_resources.cpus > 0 || node.alloc_resources.has_devices())
        {
            return false;
        }
        true
    }

    /// Like [`matches`](Self::matches), but admits a busy-yet-up node as a
    /// candidate for a *future* reservation instead of excluding it outright.
    pub fn matches_for_reservation(
        &self,
        node: &Node,
        reservations: &[Reservation],
        now: DateTime<Utc>,
    ) -> bool {
        !node.is_k0s_reserved()
            && self.eligible(node, reservations, now)
            && node.is_up_for_work()
            && node.layout_block_reason().is_none()
    }

    /// True when a listed node can't satisfy the request in an additive
    /// nodelist — real placement rejects the whole job regardless of other idle capacity.
    pub fn additive_listed_node_unavailable<'n>(
        &self,
        nodes: impl IntoIterator<Item = &'n Node>,
        reservations: &[Reservation],
        now: DateTime<Utc>,
        required: &spur_core::resource::ResourceRequest,
    ) -> bool {
        self.nodelist_is_additive()
            && nodes.into_iter().any(|n| {
                self.is_listed(&n.name)
                    && self.eligible(n, reservations, now)
                    && n.can_ever_satisfy(required)
                    && !self.matches_for_reservation(n, reservations, now)
            })
    }

    fn reservation_ok(
        &self,
        node: &Node,
        reservations: &[Reservation],
        now: DateTime<Utc>,
    ) -> bool {
        let job_reservation = self
            .job
            .spec
            .reservation
            .as_deref()
            .filter(|s| !s.is_empty());

        let active: Vec<&Reservation> = reservations
            .iter()
            .filter(|r| r.is_active(now) && r.covers_node(&node.name))
            .collect();

        match job_reservation {
            Some(res_name) => {
                let user = &self.job.spec.user;
                let account = self.job.spec.account.as_deref();
                active
                    .iter()
                    .any(|r| r.name == res_name && r.allows_user(user, account))
            }
            // Jobs without a reservation may not use reserved nodes.
            None => active.is_empty(),
        }
    }
}

/// Expand a hostlist pattern (e.g. `node[001-003]`) into individual names.
/// Falls back to a plain comma-split if the pattern is malformed, so existing
/// behaviour is preserved for simple comma-separated lists.
pub fn expand_hostlist_or_split(pattern: &str) -> Vec<String> {
    let names = match spur_core::hostlist::expand(pattern) {
        Ok(names) => names,
        Err(e) => {
            warn!(
                pattern,
                error = %e,
                "hostlist expansion failed, falling back to comma-split"
            );
            pattern.split(',').map(|s| s.trim().to_string()).collect()
        }
    };
    names.into_iter().filter(|name| !name.is_empty()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;
    use spur_core::job::{JobOrigin, JobSpec};
    use spur_core::node::{NodeSource, NodeState, CAP_SCRIPT_PLACEMENT};
    use spur_core::resource::ResourceSet;

    fn node(name: &str) -> Node {
        let mut n = Node::new(
            name.into(),
            ResourceSet {
                cpus: 64,
                memory_mb: 256_000,
                ..Default::default()
            },
        );
        n.state = NodeState::Idle;
        n.partitions = vec!["default".into()];
        n
    }

    fn job_with(spec: JobSpec) -> Job {
        Job::new(1, spec)
    }

    fn base_spec() -> JobSpec {
        JobSpec {
            name: "j".into(),
            partition: Some("default".into()),
            user: "test".into(),
            num_nodes: 1,
            num_tasks: 1,
            cpus_per_task: 1,
            ..Default::default()
        }
    }

    #[test]
    fn k0s_reserved_node_is_not_a_scheduling_match() {
        let job = job_with(base_spec());
        let p = NodePlacement::new(&job);
        let now = Utc::now();

        let mut n = node("n1");
        assert!(p.matches(&n, &[], now), "idle node should match");

        n.k0s_role = Some(spur_core::k0s::K0sRole::Worker);
        assert!(!p.matches(&n, &[], now), "k0s worker must not match");
        // Placement identity is unchanged; only the runtime gate rejects it.
        assert!(p.eligible(&n, &[], now));

        n.k0s_role = None;
        assert!(
            p.matches(&n, &[], now),
            "cleared role reverts to schedulable"
        );
    }

    #[test]
    fn k0s_controller_and_single_are_also_excluded() {
        let job = job_with(base_spec());
        let p = NodePlacement::new(&job);
        let now = Utc::now();
        for role in [
            spur_core::k0s::K0sRole::Controller,
            spur_core::k0s::K0sRole::Single,
        ] {
            let mut n = node("n1");
            n.k0s_role = Some(role);
            assert!(!p.matches(&n, &[], now), "{role:?} must be excluded");
        }
    }

    #[test]
    fn matches_for_reservation_admits_a_fully_busy_but_healthy_node() {
        let job = job_with(base_spec());
        let p = NodePlacement::new(&job);
        let now = Utc::now();

        let mut n = node("n1");
        n.state = NodeState::Allocated;
        n.alloc_resources = spur_core::resource::ResourceAllocations::with_scalar(64, 256_000);

        assert!(!p.matches(&n, &[], now), "matches() still excludes it");
        assert!(
            p.matches_for_reservation(&n, &[], now),
            "a fully-busy Allocated node is still a valid future-reservation candidate"
        );
    }

    #[test]
    fn matches_for_reservation_still_excludes_down_and_k0s_nodes() {
        let job = job_with(base_spec());
        let p = NodePlacement::new(&job);
        let now = Utc::now();

        let mut down = node("n1");
        down.state = NodeState::Down;
        assert!(!p.matches_for_reservation(&down, &[], now));

        let mut k0s = node("n2");
        k0s.k0s_role = Some(spur_core::k0s::K0sRole::Worker);
        assert!(!p.matches_for_reservation(&k0s, &[], now));
    }

    #[test]
    fn matches_for_reservation_excludes_a_node_blocked_by_its_core_layout() {
        let job = job_with(base_spec());
        let p = NodePlacement::new(&job);
        let now = Utc::now();

        let mut bad_layout = node("n1");
        bad_layout.layout_error = Some("no CPU topology".into());
        assert!(!p.matches_for_reservation(&bad_layout, &[], now));

        let mut not_enforced = node("n2");
        not_enforced.layout_enforce_error = Some("root write failed".into());
        assert!(!p.matches_for_reservation(&not_enforced, &[], now));
    }

    #[test]
    fn malformed_hostlist_falls_back_to_comma_split() {
        // Reversed range is invalid; fallback returns the literal as one token.
        assert_eq!(
            expand_hostlist_or_split("node[003-001]"),
            vec!["node[003-001]"]
        );
        // Plain comma list is not a hostlist pattern; fallback splits it.
        assert_eq!(expand_hostlist_or_split("a,b,c"), vec!["a", "b", "c"]);
    }

    #[test]
    fn empty_hostlist_entries_are_ignored() {
        assert_eq!(
            expand_hostlist_or_split("node001,,node002,"),
            vec!["node001", "node002"]
        );

        let job = job_with(JobSpec {
            nodelist: Some("node001,".into()),
            num_nodes: 2,
            ..base_spec()
        });
        assert!(NodePlacement::new(&job).nodelist_is_additive());
    }

    #[test]
    fn nodelist_expands_brackets() {
        let job = job_with(JobSpec {
            nodelist: Some("node[001-003]".into()),
            ..base_spec()
        });
        let p = NodePlacement::new(&job);
        assert!(p.allows_name("node001"));
        assert!(p.allows_name("node003"));
        assert!(!p.allows_name("node004"));
    }

    #[test]
    fn preferred_nodes_restricts_when_it_fully_covers_num_nodes() {
        let mut job = job_with(JobSpec {
            num_nodes: 1,
            ..base_spec()
        });
        job.preferred_nodes = HashSet::from(["node001".to_string(), "node002".to_string()]);
        let p = NodePlacement::new(&job);
        assert!(!p.nodelist_is_additive());
        assert!(p.allows_name("node001"));
        assert!(p.allows_name("node002"));
        assert!(!p.allows_name("node003"));
    }

    #[test]
    fn preferred_nodes_is_additive_when_it_falls_short_of_num_nodes() {
        let mut job = job_with(JobSpec {
            num_nodes: 3,
            ..base_spec()
        });
        job.preferred_nodes = HashSet::from(["node001".to_string()]);
        let p = NodePlacement::new(&job);
        assert!(p.nodelist_is_additive());
        assert!(p.allows_name("node001"));
        assert!(
            p.allows_name("node002"),
            "additive: nodes outside the credited set are still allowed"
        );
        assert!(p.is_listed("node001"));
        assert!(!p.is_listed("node002"));
    }

    #[test]
    fn explicit_nodelist_takes_priority_over_preferred_nodes() {
        let mut job = job_with(JobSpec {
            nodelist: Some("node001".into()),
            num_nodes: 1,
            ..base_spec()
        });
        job.preferred_nodes = HashSet::from(["node002".to_string()]);
        let p = NodePlacement::new(&job);
        assert!(p.allows_name("node001"), "user's own nodelist must win");
        assert!(
            !p.allows_name("node002"),
            "preferred_nodes must not override an explicit nodelist"
        );
    }

    #[test]
    fn new_ignoring_preferred_nodes_never_falls_back_to_the_field() {
        // Admission calls this while it is still incrementally computing
        // job.preferred_nodes across two independent gates (account, then
        // QOS) for the same job. If the second gate's own placement view
        // fell back to a value the first gate already wrote, that credit
        // would leak in as a spurious restriction on the second gate's own,
        // independent reuse computation.
        let mut job = job_with(JobSpec {
            num_nodes: 1,
            ..base_spec()
        });
        job.preferred_nodes = HashSet::from(["node001".to_string()]);
        let p = NodePlacement::new_ignoring_preferred_nodes(&job);
        assert!(
            !p.nodelist_is_additive(),
            "no nodelist at all means additive() must report false (no restriction), \
             just like a job with no --nodelist and no preferred_nodes"
        );
        assert!(
            p.allows_name("node001"),
            "not restricted to the credited set"
        );
        assert!(
            p.allows_name("node999"),
            "preferred_nodes must be completely ignored: any node is allowed"
        );
    }

    #[test]
    fn new_ignoring_preferred_nodes_still_honors_an_explicit_nodelist() {
        let mut job = job_with(JobSpec {
            nodelist: Some("node001".into()),
            num_nodes: 1,
            ..base_spec()
        });
        job.preferred_nodes = HashSet::from(["node002".to_string()]);
        let p = NodePlacement::new_ignoring_preferred_nodes(&job);
        assert!(
            p.allows_name("node001"),
            "the user's own nodelist still applies"
        );
        assert!(!p.allows_name("node002"));
        assert!(!p.allows_name("node003"));
    }

    #[test]
    fn exclude_expands_brackets() {
        let job = job_with(JobSpec {
            exclude: Some("node[001-002]".into()),
            ..base_spec()
        });
        let p = NodePlacement::new(&job);
        assert!(!p.allows_name("node001"));
        assert!(!p.allows_name("node002"));
        assert!(p.allows_name("node003"));
    }

    #[test]
    fn matches_respects_nodelist() {
        let job = job_with(JobSpec {
            nodelist: Some("node001".into()),
            ..base_spec()
        });
        let p = NodePlacement::new(&job);
        let now = Utc::now();
        assert!(p.matches(&node("node001"), &[], now));
        assert!(!p.matches(&node("node002"), &[], now));
    }

    #[test]
    fn matches_requires_all_features() {
        let job = job_with(JobSpec {
            constraint: Some("mi300x,nvlink".into()),
            ..base_spec()
        });
        let p = NodePlacement::new(&job);
        let now = Utc::now();

        let mut both = node("n1");
        both.features = vec!["mi300x".into(), "nvlink".into()];
        assert!(p.matches(&both, &[], now));

        let mut one = node("n2");
        one.features = vec!["mi300x".into()];
        assert!(!p.matches(&one, &[], now));
    }

    #[test]
    fn matches_blocks_reserved_node_for_unreserved_job() {
        let job = job_with(base_spec());
        let p = NodePlacement::new(&job);
        let now = Utc::now();
        let res = Reservation {
            name: "r1".into(),
            start_time: now - Duration::hours(1),
            end_time: now + Duration::hours(1),
            nodes: vec!["node001".into()],
            accounts: Vec::new(),
            users: vec!["alice".into()],
            flags: Default::default(),
            owner: String::new(),
            partition: None,
        };
        assert!(!p.matches(&node("node001"), std::slice::from_ref(&res), now));
        assert!(p.matches(&node("node002"), &[res], now));
    }

    fn placement_aware(mut node: Node) -> Node {
        node.capabilities = vec![CAP_SCRIPT_PLACEMENT.into()];
        node
    }

    fn batch_host_runner(num_nodes: u32, nodelist: Option<&str>) -> Job {
        job_with(JobSpec {
            script: Some("#!/bin/bash\n./runner.sh\n".into()),
            script_placement: Some(ScriptPlacement::BatchHost),
            num_nodes,
            nodelist: nodelist.map(Into::into),
            ..base_spec()
        })
    }

    #[test]
    fn agents_that_would_misplace_a_script_drop_out_of_its_candidates() {
        let nodes = [
            node("n1"),
            placement_aware(node("n2")),
            placement_aware(node("n3")),
        ];
        let runner = batch_host_runner(2, None);
        assert_eq!(
            NodePlacement::new(&runner).without_misplacing_agents(
                &nodes,
                vec![0, 1, 2],
                ScriptPlacement::Auto
            ),
            Some(vec![1, 2])
        );

        let auto = job_with(JobSpec {
            script_placement: None,
            ..runner.spec.clone()
        });
        assert_eq!(
            NodePlacement::new(&auto).without_misplacing_agents(
                &nodes,
                vec![0, 1, 2],
                ScriptPlacement::Auto
            ),
            Some(vec![0, 1, 2]),
            "an older agent launches an auto job as it would anyway"
        );
    }

    #[test]
    fn a_job_pinned_to_an_agent_that_would_misplace_its_script_waits() {
        let nodes = [
            node("n1"),
            placement_aware(node("n2")),
            placement_aware(node("n3")),
        ];
        let pinned = batch_host_runner(2, Some("n1"));
        assert_eq!(
            NodePlacement::new(&pinned).without_misplacing_agents(
                &nodes,
                vec![0, 1, 2],
                ScriptPlacement::Auto
            ),
            None
        );
    }

    fn virtual_node(name: &str) -> Node {
        let mut n = node(name);
        n.source = NodeSource::Kubernetes {
            namespace: "spur".into(),
        };
        n
    }

    fn salloc(spec: JobSpec) -> Job {
        job_with(JobSpec {
            interactive: true,
            ..spec
        })
    }

    #[test]
    fn a_job_is_not_eligible_on_a_node_that_refuses_it() {
        let now = Utc::now();
        let refused = salloc(base_spec());
        let p = NodePlacement::new(&refused);
        assert!(!p.could_use(&virtual_node("k1")));
        assert!(!p.eligible(&virtual_node("k1"), &[], now));
        assert!(p.eligible(&node("n1"), &[], now));

        let spurjob = job_with(JobSpec {
            argv: vec!["./train".into()],
            origin: Some(JobOrigin::K8sOperator),
            ..base_spec()
        });
        assert!(NodePlacement::new(&spurjob).eligible(&virtual_node("k1"), &[], now));
    }

    #[test]
    fn only_a_node_the_job_would_otherwise_get_explains_why_it_waits() {
        let now = Utc::now();
        let refused = salloc(JobSpec {
            exclude: Some("k2".into()),
            ..base_spec()
        });
        let mut elsewhere = virtual_node("k3");
        elsewhere.partitions = vec!["other".into()];
        let fence = |node: &str| Reservation {
            name: "maint".into(),
            start_time: now - Duration::hours(1),
            end_time: now + Duration::hours(1),
            nodes: vec![node.into()],
            accounts: Vec::new(),
            users: Vec::new(),
            flags: Default::default(),
            owner: String::new(),
            partition: None,
        };
        let among =
            |nodes: &[Node]| NodePlacement::new(&refused).refusal_among(nodes, &[fence("k4")], now);

        let others = [
            node("n1"),
            virtual_node("k2"),
            elsewhere,
            virtual_node("k4"),
        ];
        assert_eq!(among(&others), None);
        assert_eq!(
            among(&[node("n1"), virtual_node("k1")]),
            Some(NodeRefusal::VirtualNodeRunsOnlySpurJobs)
        );
    }

    #[test]
    fn a_job_cannot_do_without_a_node_that_an_additive_list_names() {
        let mut elsewhere = virtual_node("k2");
        elsewhere.partitions = vec!["other".into()];
        let mut too_small = virtual_node("k3");
        too_small.total_resources.cpus = 1;
        let nodes = [
            virtual_node("k1"),
            elsewhere,
            too_small,
            node("n1"),
            node("n2"),
        ];
        let refusal = |nodelist: &str, num_nodes| {
            let job = salloc(JobSpec {
                nodelist: Some(nodelist.into()),
                num_nodes,
                num_tasks: num_nodes,
                cpus_per_task: 4,
                ..base_spec()
            });
            let required = crate::backfill::job_resource_request(&job);
            NodePlacement::new(&job).listed_node_refusal(&nodes, &[], Utc::now(), &required)
        };
        assert_eq!(
            refusal("k1", 2),
            Some(NodeRefusal::VirtualNodeRunsOnlySpurJobs)
        );
        assert_eq!(refusal("n1", 2), None);
        assert_eq!(refusal("k1,n1", 1), None, "a pool can do without k1");
        for left_out_anyway in ["k2", "k3"] {
            assert_eq!(refusal(left_out_anyway, 2), None, "{left_out_anyway}");
        }
    }

    #[test]
    fn the_scheduler_meets_the_launch_contract() {
        use spur_core::launch_contract::{BehaviorId, Column, Layer};

        let k8s = virtual_node("k1");
        let now = Utc::now();
        for column in Column::all() {
            let job = job_with(column.reference_spec());
            for behavior in BehaviorId::ALL {
                let observed = match behavior {
                    BehaviorId::NeedsNativeNodes => {
                        Some(!NodePlacement::new(&job).eligible(&k8s, &[], now))
                    }
                    BehaviorId::NeedsClusterCapableNodes => {
                        Some(!NodePlacement::new(&job).eligible(&node("n1"), &[], now))
                    }
                    BehaviorId::ClientAttached
                    | BehaviorId::RequeueAllowed
                    | BehaviorId::CancelledOnPrologFailure
                    | BehaviorId::NeedsCommand
                    | BehaviorId::RegistersAllocation
                    | BehaviorId::ClientEndsRun
                    | BehaviorId::PtyExitEndsRun
                    | BehaviorId::EndsCopyByCopy
                    | BehaviorId::AcceptsClusterRequest
                    | BehaviorId::RunsAgainAfterStart
                    | BehaviorId::Suspendable
                    | BehaviorId::PreemptionSuspends
                    | BehaviorId::StartReleasedAtDispatch
                    | BehaviorId::ClusterEnvironment
                    | BehaviorId::ClusterStartGate
                    | BehaviorId::BatchHostByDefault
                    | BehaviorId::OneTaskPerNode
                    | BehaviorId::HoldsForInteractiveSession => None,
                };
                assert_eq!(
                    observed.is_some(),
                    behavior.owner() == Layer::Scheduler,
                    "{behavior:?} is checked here exactly when the scheduler owns it"
                );
                if let Some(observed) = observed {
                    let expected = behavior.expected(column);
                    assert_eq!(
                        observed, expected.value,
                        "{behavior:?} for {column:?}: {}",
                        expected.reason
                    );
                }
            }
        }
    }
}
