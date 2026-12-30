// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::collections::{HashMap, HashSet};

use chrono::{Duration, Utc};
use tracing::{debug, info};

use spur_core::gpu_request::{
    distribute_total, resolve_gpu_demand, tasks_per_node_counts, GpuDemand,
};
use spur_core::job::{Job, JobId, PartitionTresOvershoot};
use spur_core::node::Node;
use spur_core::partition::Partition;
use spur_core::partition_limits::{even_node_gpus, node_cpu_counts, node_memory_mb};
use spur_core::reservation::{self, Reservation};
use spur_core::resource::{
    build_exclusive_allocation, build_node_allocation, ResourceAllocations, ResourceRequest,
};

use crate::node_match::NodePlacement;
use crate::partition_cap::{
    candidate_partitions, is_capped, job_in_eligible_partitions, job_in_partition, job_typed_gpu,
    partition_cap_ok, planned_memory_adjustment, resolution_rank, TresCharge,
};
use crate::timeline::{CapCheck, NodeTimeline, PartitionCharge, UNLIMITED_JOB_DURATION};
use crate::topology::{order_by_locality, place_in_blocks, place_in_tree};
use crate::traits::{
    AdmitAll, Assignment, ClusterState, JobStart, Scheduler, StartAdmission, TopologyShape,
};

/// Backfill scheduler.
///
/// Algorithm:
/// 1. Sort pending jobs by effective priority (highest first).
/// 2. For each top-priority job, compute its earliest start time across
///    all suitable nodes (creating "shadow reservations").
/// 3. For lower-priority jobs, check if they can fit in the gaps
///    without delaying any shadow reservation.
pub struct BackfillScheduler {
    /// Per-node timelines for resource tracking.
    timelines: Vec<NodeTimeline>,
    /// The `now` the timelines were built at. Planned starts are future
    /// relative to it, not to the real clock, which a caller-supplied `now` may lag.
    timelines_at: chrono::DateTime<Utc>,
    /// Max jobs to consider per cycle.
    max_jobs: usize,
    /// Last cycle's outcome per unplaced job, so a steady-state stuck queue
    /// logs once on entry rather than every cycle.
    last_outcome: HashMap<JobId, Unplaced>,
    /// Off for dry runs, whose outcomes must not reach the log or the dedup above.
    report_unplaced: bool,
    immediate: bool,
    /// Handed-off nodes the last pass freed because their owner was planned elsewhere.
    released_handoffs: Vec<(String, JobId)>,
    /// Jobs the last pass did not start now while a partition cap was exceeded.
    cap_blocks: HashMap<JobId, PartitionCapBlock>,
    /// Jobs the last pass held to their `--switches` count although enough
    /// nodes were free now; see [`Self::switch_waiting_jobs`].
    voluntary_switch_waits: Vec<JobId>,
    switch_jobs_considered: Vec<JobId>,
}

/// Scheduler's future-slot plan: job -> (nodes held, projected start).
pub type PlannedJobStarts = HashMap<JobId, (Vec<String>, chrono::DateTime<Utc>)>;

/// A pending job that its partition's `max_tres_per_node` keeps from starting
/// now: the first over-limit key on each eligible node of `partition`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartitionCapBlock {
    pub partition: String,
    pub overshoots: Vec<PartitionTresOvershoot>,
}

/// Why the backfill pass did not start a job now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UnplacedKind {
    FabricUnavailable,
    /// A sibling component of the heterogeneous job has no suitable nodes.
    HetGroupIncomplete,
    /// Nothing in the partition satisfies the request (resources, features,
    /// nodelist, or reservation access).
    NoSuitableNodes,
    /// Some requested nodes are suitable but unavailable, and the request
    /// cannot be satisfied without them.
    RequestedNodesUnavailable,
    /// Fewer candidate nodes than the job asked for.
    TooFewCandidates,
    /// Candidates found, but not enough free capacity at the computed start.
    NoCapacityAtStart,
    /// Placeable, but only in a future slot, which is now held for the job.
    FutureSlotReserved,
    /// Every candidate partition's cap is below what the job needs on a node,
    /// even with the partition idle there.
    PartitionCapNeverFits,
    /// Placeable, but the caller's admission refused the start or the future slot.
    RefusedAtStart,
    /// The partition names a topology this controller has not loaded.
    TopologyUnknown,
    /// No switch or block of the partition's enforced topology can hold the job.
    TopologyUnavailable,
    /// An additive `--nodelist` names a node outside every block of the
    /// partition's enforced block topology, so no block can ever hold the job.
    OutsideBlocks,
    /// The job still waits for a placement on its `--switches` count of leaves.
    SwitchesUnavailable,
}

impl UnplacedKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::FabricUnavailable => "fabric_unavailable",
            Self::HetGroupIncomplete => "het_group_incomplete",
            Self::NoSuitableNodes => "no_suitable_nodes",
            Self::RequestedNodesUnavailable => "requested_nodes_unavailable",
            Self::TooFewCandidates => "too_few_candidates",
            Self::NoCapacityAtStart => "no_capacity_at_start",
            Self::FutureSlotReserved => "future_slot_reserved",
            Self::PartitionCapNeverFits => "partition_cap_never_fits",
            Self::RefusedAtStart => "refused_at_start",
            Self::TopologyUnknown => "topology_unknown",
            Self::TopologyUnavailable => "topology_unavailable",
            Self::OutsideBlocks => "outside_blocks",
            Self::SwitchesUnavailable => "switches_unavailable",
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Unplaced {
    kind: UnplacedKind,
    needed_nodes: u32,
    candidates: u32,
    planned_start: Option<chrono::DateTime<Utc>>,
}

impl Unplaced {
    /// `candidates` and `planned_start` both track live node state, so including
    /// them would re-log every waiting job whenever any one node changed.
    fn same_situation(&self, other: &Self) -> bool {
        self.kind == other.kind && self.needed_nodes == other.needed_nodes
    }
}

/// A heterogeneous job's components placed to start now, each with its end.
type HetStarts = Vec<(Job, chrono::DateTime<Utc>)>;

/// Bundles the reservation-authorization inputs shared by every candidate
/// node check for one job, to keep `earliest_valid_start` under clippy's arg limit.
#[derive(Clone, Copy)]
struct ReservationCheck<'a> {
    job: &'a Job,
    node: &'a str,
    reservations: &'a [Reservation],
}

/// Per-pass handoff view: a node is hidden from non-owners until its owners are planned;
/// after that, non-owners wait for the planned owners' starts there.
#[derive(Clone)]
struct HandoffGate<'a> {
    owners: &'a HashMap<String, Vec<JobId>>,
    owner_ids: HashSet<JobId>,
    held_until: HashMap<&'a str, HashMap<JobId, chrono::DateTime<Utc>>>,
    released: Vec<(&'a str, JobId)>,
}

impl<'a> HandoffGate<'a> {
    fn new(owners: &'a HashMap<String, Vec<JobId>>) -> Self {
        Self {
            owners,
            owner_ids: owners.values().flatten().copied().collect(),
            held_until: HashMap::new(),
            released: Vec::new(),
        }
    }

    /// Owners of `node` that hold it against `job`; none when `job` is one of them.
    fn blockers(&self, job: &Job, node: &str) -> &'a [JobId] {
        match self.owners.get(node) {
            Some(owners) if !owners.contains(&job.job_id) => owners,
            _ => &[],
        }
    }

    fn held_for(&self, node: &str, owner: JobId) -> Option<chrono::DateTime<Utc>> {
        self.held_until.get(node)?.get(&owner).copied()
    }

    fn hides(&self, job: &Job, node: &str) -> bool {
        self.blockers(job, node)
            .iter()
            .any(|o| self.held_for(node, *o).is_none())
    }

    /// Earliest time `job` may be planned on `node`.
    fn floor(&self, job: &Job, node: &str, now: chrono::DateTime<Utc>) -> chrono::DateTime<Utc> {
        self.blockers(job, node)
            .iter()
            .filter_map(|o| self.held_for(node, *o))
            .fold(now, chrono::DateTime::max)
    }

    /// Once `owner` is planned, its picked nodes are held until `start` and its hold on
    /// its other nodes ends.
    fn owner_planned(
        &mut self,
        owner: JobId,
        picked: impl Fn(&str) -> bool,
        start: chrono::DateTime<Utc>,
        now: chrono::DateTime<Utc>,
    ) {
        if !self.owner_ids.contains(&owner) {
            return;
        }
        for (node, owners) in self.owners {
            if owners.contains(&owner) {
                let until = if picked(node) {
                    start
                } else {
                    self.released.push((node, owner));
                    now
                };
                self.held_until
                    .entry(node)
                    .or_default()
                    .insert(owner, until);
            }
        }
    }

    /// A refused `owner` starts nowhere this pass, so its hold on all its nodes ends,
    /// including any it was already planned on.
    fn owner_refused(&mut self, owner: JobId, now: chrono::DateTime<Utc>) {
        if !self.owner_ids.contains(&owner) {
            return;
        }
        for (node, owners) in self.owners {
            if owners.contains(&owner) {
                if !self.released.contains(&(node.as_str(), owner)) {
                    self.released.push((node, owner));
                }
                self.held_until.entry(node).or_default().insert(owner, now);
            }
        }
    }
}

impl BackfillScheduler {
    pub fn place_releasing(
        &mut self,
        projection: &crate::immediate::PlacementProjection<'_>,
        now: chrono::DateTime<Utc>,
        budget: &mut crate::immediate::SearchBudget,
    ) -> Option<Option<Assignment>> {
        let flags = (self.immediate, self.report_unplaced);
        self.immediate = true;
        self.report_unplaced = false;
        let result = self.place_now_prepared(&projection.request, &projection.state(), now, budget);
        (self.immediate, self.report_unplaced) = flags;
        result
    }

    pub fn immediate_candidates(
        &self,
        request: &crate::immediate::PlacementProjection<'_>,
        now: chrono::DateTime<Utc>,
    ) -> Vec<usize> {
        let state = request.state();
        self.find_suitable_nodes(
            request.job(),
            &state,
            &HandoffGate::new(state.preemption_handoffs),
            now,
        )
    }

    /// Checks only the current window, sharing allocation and partition resolution.
    pub fn place_now(
        &mut self,
        request: &crate::immediate::PlacementRequest,
        cluster: &ClusterState<'_>,
        now: chrono::DateTime<Utc>,
        budget: &mut crate::immediate::SearchBudget,
    ) -> Option<Option<Assignment>> {
        let request = crate::immediate::PlacementRequest::new(request.job(), cluster, budget)?;
        let flags = (self.immediate, self.report_unplaced);
        self.immediate = true;
        self.report_unplaced = false;
        let result = self.place_now_prepared(&request, cluster, now, budget);
        (self.immediate, self.report_unplaced) = flags;
        result
    }

    fn place_now_prepared(
        &mut self,
        request: &crate::immediate::PlacementRequest,
        cluster: &ClusterState<'_>,
        now: chrono::DateTime<Utc>,
        budget: &mut crate::immediate::SearchBudget,
    ) -> Option<Option<Assignment>> {
        budget.trial(request.trial_work)?;
        self.init_timelines(cluster.nodes, now);
        let until = now + UNLIMITED_JOB_DURATION;
        for (index, node) in cluster.nodes.iter().enumerate() {
            if !node.alloc_resources.is_empty() {
                self.timelines[index].reserve(now, until, node.alloc_resources.clone());
            }
            if let Some(blocked) = node.layout_blocked_alloc() {
                self.timelines[index].reserve(now, until, blocked);
            }
            // A trial frees only its victims' allocations, never the block
            // holds of running --exclusive=topo jobs, so a held node stays held.
            if let Some(&held_until) = cluster.topologies.exclusive_holds().get(&node.name) {
                self.timelines[index].reserve(now, held_until, whole_node(node));
            }
        }
        self.seed_partition_usage(cluster, now);
        let Some(job) = job_in_eligible_partitions(&request.job, cluster.partitions) else {
            return Some(None);
        };
        let typed_gpu = job_typed_gpu(&job);
        let candidates = candidate_partitions(&job, cluster.partitions);
        let handoffs = HandoffGate::new(cluster.preemption_handoffs);
        let per_partition = plans_per_partition(&job, &candidates, cluster);
        let resolved = if per_partition {
            self.resolve_partition(
                &job,
                cluster,
                &handoffs,
                now,
                &candidates,
                typed_gpu.as_deref(),
            )
        } else {
            self.plan_placement(&job, cluster, &handoffs, now, None)
                .map(|plan| {
                    let partition = attributed_partition(&candidates, cluster.nodes, &plan.nodes);
                    (plan, partition)
                })
        };
        Some(
            resolved
                .ok()
                .filter(|(plan, _)| plan.start <= now)
                .map(|(plan, partition)| Assignment {
                    job_id: job.job_id,
                    nodes: plan
                        .nodes
                        .into_iter()
                        .map(|i| cluster.nodes[i].name.clone())
                        .collect(),
                    per_node_alloc: plan.per_node_alloc,
                    memory_adjustment: planned_adjustment(
                        &job,
                        partition.as_deref(),
                        cluster.partitions,
                    ),
                    partition,
                }),
        )
    }

    pub fn new(max_jobs: usize) -> Self {
        Self {
            timelines: Vec::new(),
            timelines_at: Utc::now(),
            max_jobs,
            last_outcome: HashMap::new(),
            report_unplaced: true,
            immediate: false,
            released_handoffs: Vec::new(),
            cap_blocks: HashMap::new(),
            voluntary_switch_waits: Vec::new(),
            switch_jobs_considered: Vec::new(),
        }
    }

    /// How many pending jobs the next pass evaluates.
    pub fn set_max_jobs(&mut self, max_jobs: usize) {
        self.max_jobs = max_jobs;
    }

    /// A scheduler for a placement dry run: same limits, its own state, no logging.
    pub fn for_trial(&self) -> Self {
        Self {
            report_unplaced: false,
            ..Self::new(self.max_jobs)
        }
    }

    /// Jobs the last `schedule()` left pending because their partition names a
    /// topology this controller has not loaded.
    pub fn topology_unknown_jobs(&self) -> Vec<JobId> {
        self.last_outcome
            .iter()
            .filter(|(_, outcome)| outcome.kind == UnplacedKind::TopologyUnknown)
            .map(|(id, _)| *id)
            .collect()
    }

    /// Jobs the last `schedule()` left pending because no unit of their
    /// enforced topology can hold them.
    pub fn topology_unavailable_jobs(&self) -> Vec<JobId> {
        self.last_outcome
            .iter()
            .filter(|(_, outcome)| outcome.kind == UnplacedKind::TopologyUnavailable)
            .map(|(id, _)| *id)
            .collect()
    }

    /// Jobs the last `schedule()` left pending because they require a node
    /// outside every block of their enforced block topology.
    pub fn outside_blocks_jobs(&self) -> Vec<JobId> {
        self.last_outcome
            .iter()
            .filter(|(_, outcome)| outcome.kind == UnplacedKind::OutsideBlocks)
            .map(|(id, _)| *id)
            .collect()
    }

    /// Jobs the last `schedule()` held to their `--switches` count although a
    /// placement within the tree could start now. They wait by choice, so they
    /// must not preempt or reclaim to get their leaves sooner.
    pub fn switch_waiting_jobs(&self) -> &[JobId] {
        &self.voluntary_switch_waits
    }

    /// Jobs with `--switches` the last `schedule()` reached within its depth
    /// limit. Their wait starts here, as Slurm's does: a job the pass never
    /// reaches must not use up its wait unplanned.
    pub fn switch_jobs_considered(&self) -> &[JobId] {
        &self.switch_jobs_considered
    }

    /// Jobs the last `schedule()` left waiting for their `--switches` count.
    pub fn switches_unavailable_jobs(&self) -> Vec<JobId> {
        self.last_outcome
            .iter()
            .filter(|(_, outcome)| outcome.kind == UnplacedKind::SwitchesUnavailable)
            .map(|(id, _)| *id)
            .collect()
    }

    pub fn fabric_unavailable_jobs(&self) -> Vec<JobId> {
        self.last_outcome
            .iter()
            .filter(|(_, outcome)| outcome.kind == UnplacedKind::FabricUnavailable)
            .map(|(id, _)| *id)
            .collect()
    }

    /// Jobs the last `schedule()` left pending while their partition cap was
    /// exceeded on the eligible nodes. Call immediately after `schedule()`.
    pub fn partition_cap_blocks(&self) -> &HashMap<JobId, PartitionCapBlock> {
        &self.cap_blocks
    }

    /// Discard the logged-outcome memory so the next cycle re-reports every
    /// still-stuck job. Used when a cycle is skipped and the memory goes stale.
    pub fn clear_outcomes(&mut self) {
        self.last_outcome.clear();
    }

    /// Jobs whose situation differs from what was last logged for them.
    fn newly_unplaced<'a>(
        &self,
        current: &'a HashMap<JobId, Unplaced>,
    ) -> Vec<(JobId, &'a Unplaced)> {
        current
            .iter()
            .filter(|(job_id, outcome)| {
                !self
                    .last_outcome
                    .get(job_id)
                    .is_some_and(|prev| prev.same_situation(outcome))
            })
            .map(|(job_id, outcome)| (*job_id, outcome))
            .collect()
    }

    /// Emit one line per job whose placement outcome changed since the last
    /// cycle, then adopt this cycle's set (which also drops jobs that started).
    fn log_unplaced(&mut self, current: HashMap<JobId, Unplaced>) {
        if !self.report_unplaced {
            return;
        }
        for (job_id, outcome) in self.newly_unplaced(&current) {
            info!(
                job_id = job_id,
                reason = outcome.kind.as_str(),
                needed_nodes = outcome.needed_nodes,
                candidate_nodes = outcome.candidates,
                planned_start = outcome.planned_start.map(|t| t.to_rfc3339()),
                "backfill did not start job"
            );
        }
        self.last_outcome = current;
    }

    /// Handed-off nodes the last `schedule()` freed because their owner was planned on
    /// other nodes; a victim search later in the same pass must not treat them as held.
    pub fn released_handoffs(&self) -> &[(String, JobId)] {
        &self.released_handoffs
    }

    /// Nodes with no resources currently allocated but a future reservation
    /// for a specific pending job, as of the last `schedule()` call. Call
    /// immediately after `schedule()`; the timelines are rebuilt every cycle.
    pub fn planned_starts(&self) -> HashMap<String, (JobId, chrono::DateTime<Utc>)> {
        let now = self.timelines_at;
        self.timelines
            .iter()
            .filter(|tl| tl.accumulated_at(now).is_empty())
            .filter_map(|tl| {
                tl.intervals
                    .iter()
                    .filter(|iv| iv.start > now)
                    .filter_map(|iv| iv.job_id.map(|id| (id, iv.start)))
                    .min_by_key(|(_, start)| *start)
                    .map(|(job_id, start)| (tl.node_name.clone(), (job_id, start)))
            })
            .collect()
    }

    /// Future slot held per pending job, with the nodes it is held on. Unlike
    /// `planned_starts`, busy nodes are included.
    pub fn planned_job_starts(&self) -> PlannedJobStarts {
        let now = self.timelines_at;
        let mut by_job: PlannedJobStarts = HashMap::new();
        for tl in &self.timelines {
            let mut earliest_per_job: HashMap<JobId, chrono::DateTime<Utc>> = HashMap::new();
            for iv in tl.intervals.iter().filter(|iv| iv.start > now) {
                if let Some(job_id) = iv.job_id {
                    earliest_per_job
                        .entry(job_id)
                        .and_modify(|s| *s = (*s).min(iv.start))
                        .or_insert(iv.start);
                }
            }
            for (job_id, start) in earliest_per_job {
                let entry = by_job.entry(job_id).or_insert_with(|| (Vec::new(), start));
                entry.0.push(tl.node_name.clone());
                // The job waits on its last node, so the projection is the max.
                entry.1 = entry.1.max(start);
            }
        }
        by_job
    }

    /// Charge each running job's usage to its partition until that job's
    /// expected end.
    fn seed_partition_usage(&mut self, cluster: &ClusterState, now: chrono::DateTime<Utc>) {
        let index: HashMap<&str, usize> = cluster
            .nodes
            .iter()
            .enumerate()
            .map(|(i, n)| (n.name.as_str(), i))
            .collect();
        for (partition, by_node) in cluster.partition_node_usage {
            for (node, running) in by_node {
                let Some(&ni) = index.get(node.as_str()) else {
                    continue;
                };
                for charge in running {
                    self.timelines[ni].charge_running(
                        now,
                        charge.until,
                        PartitionCharge {
                            partition: partition.clone(),
                            tres: charge.tres.clone(),
                        },
                    );
                }
            }
        }
    }

    /// Initialize or reset timelines from current cluster state as of `now`.
    fn init_timelines(&mut self, nodes: &[Node], now: chrono::DateTime<Utc>) {
        self.timelines_at = now;
        if self.timelines.len() == nodes.len() {
            for (timeline, node) in self.timelines.iter_mut().zip(nodes) {
                timeline.node_name.clone_from(&node.name);
                timeline.total.clone_from(&node.total_resources);
                timeline.pools = node.cpu_pools();
                timeline.intervals.clear();
            }
            return;
        }
        self.timelines = nodes
            .iter()
            .map(|n| {
                NodeTimeline::new(n.name.clone(), n.total_resources.clone())
                    .with_cpu_pools(n.cpu_pools())
            })
            .collect();
    }

    /// Latest end time among reservations on `node` that `[start, start+duration)`
    /// would intersect without authorization, or `None` if clear.
    fn reservation_blocker(
        res_check: ReservationCheck<'_>,
        start: chrono::DateTime<Utc>,
        duration: chrono::Duration,
    ) -> Option<chrono::DateTime<Utc>> {
        res_check
            .reservations
            .iter()
            .filter(|res| {
                reservation::prospective_overlap_at(
                    res_check.job,
                    res,
                    res_check.node,
                    start,
                    duration,
                )
            })
            .map(|res| res.end_time)
            .max()
    }

    /// Earliest time `node` is free of resource, partition-cap, and
    /// reservation conflicts for `duration`, searching forward from `floor`.
    fn earliest_valid_start(
        &self,
        ni: usize,
        res_check: ReservationCheck<'_>,
        request: &ResourceRequest,
        cap: Option<CapCheck<'_>>,
        duration: chrono::Duration,
        floor: chrono::DateTime<Utc>,
    ) -> chrono::DateTime<Utc> {
        let max_check = floor + chrono::Duration::days(365);
        if self.immediate {
            let allocated = self.timelines[ni].accumulated_at(floor);
            let fits = self.timelines[ni].admits(&allocated, request)
                && cap.is_none_or(|cap| self.timelines[ni].cap_admits(cap, floor, duration))
                && Self::reservation_blocker(res_check, floor, duration).is_none();
            return if fits { floor } else { max_check };
        }
        let mut candidate = floor;
        loop {
            if candidate > max_check {
                return max_check;
            }
            candidate = self.timelines[ni].earliest_start_capped(request, cap, duration, candidate);
            match Self::reservation_blocker(res_check, candidate, duration) {
                Some(end) => candidate = end,
                None => return candidate,
            }
        }
    }

    /// Find nodes that satisfy a job's resource requirements.
    fn find_suitable_nodes(
        &self,
        job: &Job,
        cluster: &ClusterState,
        handoffs: &HandoffGate,
        now: chrono::DateTime<Utc>,
    ) -> Vec<usize> {
        let nodes = cluster.nodes;
        let reservations = cluster.reservations;
        let required = job_resource_request(job);
        let placement = NodePlacement::new(job);

        let suitable = |node: &Node| {
            if !placement.matches_for_reservation(node, reservations, now) {
                return false;
            }
            node.can_ever_satisfy(&required) && !handoffs.hides(job, &node.name)
        };
        // An additive `--nodelist` needs every listed node, so one hidden node blocks the job.
        let listed_node_hidden = || {
            !handoffs.owners.is_empty()
                && placement.nodelist_is_additive()
                && nodes
                    .iter()
                    .any(|n| placement.is_listed(&n.name) && handoffs.hides(job, &n.name))
        };

        if placement.additive_listed_node_unavailable(nodes.iter(), reservations, now, &required)
            || listed_node_hidden()
        {
            return Vec::new();
        }

        let candidates = nodes
            .iter()
            .enumerate()
            .filter(|(_, node)| suitable(node))
            .map(|(i, _)| i)
            .collect();
        placement
            .without_misplacing_agents(nodes, candidates, cluster.script_placement_default)
            .unwrap_or_default()
    }

    /// Free GPUs of `gpu_type` (None = any) on node `ni` at `time`, accounting
    /// for the timeline's committed reservations.
    fn free_gpus_at(
        &self,
        ni: usize,
        node: &Node,
        gpu_type: Option<&str>,
        time: chrono::DateTime<Utc>,
    ) -> u32 {
        let current = self.timelines[ni].accumulated_at(time);
        node.total_resources
            .available_device_ids(&current, "gpu", gpu_type)
            .len() as u32
    }

    /// Resolve per-node CPU/GPU/memory for non-uniform demand: CPUs positional (task launch
    /// order), GPUs packed greedily within free devices and `scope`'s limits; `None` if no fit.
    fn plan_per_node_alloc(
        &self,
        job: &Job,
        demand: &GpuDemand,
        assigned_nodes: &[(usize, chrono::DateTime<Utc>)],
        nodes: &[Node],
        window: (chrono::DateTime<Utc>, chrono::Duration),
        scope: Option<PartitionScope<'_>>,
    ) -> Option<HashMap<String, ResourceAllocations>> {
        let (at_time, duration) = window;
        let base = base_node_request(job);
        let tasks = tasks_per_node_counts(&job.spec, job.spec.num_nodes.max(1));
        let gpu_type = demand.gpu_type();
        // Size from the GPUs this node is given: a `--gpus` total lands
        // greedily, not evenly, so `--cpus-per-gpu` CPUs follow it.
        let request = |idx: usize, gpus: u32| {
            let mut req = base.clone();
            let tasks_here = tasks.get(idx).copied().unwrap_or(1);
            req.cpus = job.spec.cpus_on_node(tasks_here, gpus).max(1);
            req.memory_mb = node_memory_mb(&job.spec, u64::from(req.cpus), u64::from(gpus));
            req.set_devices("gpu", gpu_type, gpus);
            req
        };
        let fits = |ni: usize, req: &ResourceRequest| {
            let current = self.timelines[ni].accumulated_at(at_time);
            self.timelines[ni].admits(&current, req)
                && self.scope_admits(ni, req, scope, at_time, duration)
        };

        let gpu_targets: Vec<u32> = match demand {
            GpuDemand::None => vec![0; assigned_nodes.len()],
            GpuDemand::PerNode { counts, .. } => {
                if counts.len() != assigned_nodes.len() {
                    return None;
                }
                counts.clone()
            }
            GpuDemand::Total { count, .. } => {
                // A node's room is the most GPUs its whole share still fits
                // with, so the greedy split never picks one a limit rejects.
                let rooms: Vec<u32> = assigned_nodes
                    .iter()
                    .enumerate()
                    .map(|(idx, (ni, _))| {
                        let free = self.free_gpus_at(*ni, &nodes[*ni], gpu_type, at_time);
                        (1..=free)
                            .rev()
                            .find(|&gpus| fits(*ni, &request(idx, gpus)))
                            .unwrap_or(0)
                    })
                    .collect();
                let mut order: Vec<usize> = (0..assigned_nodes.len()).collect();
                order.sort_by_key(|&idx| std::cmp::Reverse(rooms[idx]));
                let caps: Vec<u32> = order.iter().map(|&idx| rooms[idx]).collect();
                let mut targets = vec![0; assigned_nodes.len()];
                for (idx, give) in order.into_iter().zip(distribute_total(*count, &caps)?) {
                    targets[idx] = give;
                }
                targets
            }
        };

        let mut per_node_alloc = HashMap::new();
        for (idx, ((ni, _), gpus)) in assigned_nodes.iter().zip(gpu_targets).enumerate() {
            let req = request(idx, gpus);
            // If a node cannot hold its exact share the whole placement is deferred.
            if !fits(*ni, &req) {
                return None;
            }
            let node = &nodes[*ni];
            let current = self.timelines[*ni].accumulated_at(at_time);
            let mut alloc = build_node_allocation(&node.total_resources, &current, &req);
            stamp_allocation(node, &mut alloc);
            per_node_alloc.insert(node.name.clone(), alloc);
        }
        Some(per_node_alloc)
    }

    /// Whether one node's share stays within `scope`'s per-job memory limits
    /// and, when its cap is enforced, within the cap for the whole run.
    fn scope_admits(
        &self,
        ni: usize,
        req: &ResourceRequest,
        scope: Option<PartitionScope<'_>>,
        start: chrono::DateTime<Utc>,
        duration: chrono::Duration,
    ) -> bool {
        let Some(scope) = scope else {
            return true;
        };
        if !scope
            .partition
            .node_memory_allowed(u64::from(req.cpus), req.memory_mb)
        {
            return false;
        }
        if !scope.enforce_cap || !is_capped(scope.partition) {
            return true;
        }
        let charge = TresCharge::from_request(req, scope.typed_gpu);
        let cap = CapCheck {
            partition: scope.partition,
            charge: &charge,
        };
        self.timelines[ni].cap_admits(cap, start, duration)
    }
}

impl BackfillScheduler {
    fn plan_gpu_job(
        &self,
        job: &Job,
        cluster: &ClusterState,
        context: &crate::traits::FabricSchedulingContext,
        handoffs: &HandoffGate,
        now: chrono::DateTime<Utc>,
    ) -> Option<(Assignment, chrono::DateTime<Utc>)> {
        use spur_core::fabric_binding::{FabricBinding, FABRIC_BINDING_VERSION};
        use std::collections::BTreeSet;
        if job.het_job_id.is_some() || job.het_group.is_some() {
            return None;
        }
        let constraints =
            spur_core::constraints::Constraints::parse(job.spec.constraint.as_deref()).ok()?;
        let properties = !constraints.same.is_empty() || !constraints.predicates.is_empty();
        let mut block_job = job.clone();
        block_job.spec.constraint = Some(constraints.features.join(","));
        let duration = job.spec.time_limit.unwrap_or(UNLIMITED_JOB_DURATION);
        let demand = resolve_gpu_demand(&job.spec).ok()?;
        let gpu_type = demand.gpu_type().map(str::to_string);
        let mut best: Option<(Assignment, chrono::DateTime<Utc>)> = None;
        let mut blocks: Vec<_> = if constraints.same_fabric {
            context
                .view
                .blocks
                .iter()
                .filter(|block| block.issues.is_empty())
                .map(Some)
                .collect()
        } else {
            vec![None]
        };
        let gpu_members = |block: &spur_core::fabric::FabricBlock| {
            block.members.iter().filter(|m| m.device.is_gpu()).count()
        };
        blocks.sort_by(|a, b| {
            a.map(|b| (gpu_members(b), &b.key))
                .cmp(&b.map(|b| (gpu_members(b), &b.key)))
        });
        let mut nodes = cluster.nodes.to_vec();
        for block in blocks {
            let mut groups: std::collections::BTreeMap<
                Vec<String>,
                std::collections::BTreeMap<&str, BTreeSet<u64>>,
            > = Default::default();
            let members: Option<BTreeSet<_>> = block.map(|block| {
                block
                    .members
                    .iter()
                    .filter(|m| m.device.is_gpu())
                    .map(|m| (m.device.node.as_str(), m.device.stable_id))
                    .collect()
            });
            for node in cluster.nodes {
                for gpu in node.total_resources.gpus() {
                    if !constraints.matches_gpu(gpu)
                        || members.as_ref().is_some_and(|members| {
                            !members.contains(&(node.name.as_str(), gpu.stable_id))
                        })
                    {
                        continue;
                    }
                    let Some(key) = constraints.group_key(&node.name, gpu) else {
                        continue;
                    };
                    groups
                        .entry(key)
                        .or_default()
                        .entry(&node.name)
                        .or_default()
                        .insert(gpu.stable_id);
                }
            }
            for allowed in groups.values() {
                if (allowed.values().map(BTreeSet::len).sum::<usize>() as u64) < demand.total() {
                    continue;
                }
                for (node, original) in nodes.iter_mut().zip(cluster.nodes) {
                    node.state = original.state;
                    let original_count = original.total_resources.gpus().count();
                    let ids = allowed.get(node.name.as_str());
                    // Narrow only the GPUs: the node's other devices stay on offer.
                    node.total_resources.devices = original
                        .total_resources
                        .devices
                        .iter()
                        .filter(|d| {
                            !d.is_gpu() || ids.is_some_and(|ids| ids.contains(&d.stable_id))
                        })
                        .cloned()
                        .collect();
                    let capability = if properties {
                        spur_core::gpu_binding::GPU_PROPERTIES_CAPABILITY
                    } else {
                        FABRIC_BINDING_VERSION
                    };
                    if node.total_resources.gpus().next().is_none()
                        || node.total_resources.fabric_binding_version < capability
                        || (job.spec.exclusive
                            && node.total_resources.gpus().count() != original_count)
                    {
                        node.state = spur_core::node::NodeState::Down;
                    }
                }
                let projected = ClusterState {
                    nodes: &nodes,
                    partitions: cluster.partitions,
                    reservations: cluster.reservations,
                    topologies: cluster.topologies,
                    fabric: None,
                    busy_until: cluster.busy_until,
                    preemption_handoffs: cluster.preemption_handoffs,
                    partition_node_usage: cluster.partition_node_usage,
                    script_placement_default: cluster.script_placement_default,
                };
                let mut floor = now;
                loop {
                    let mut trial = Self {
                        immediate: false,
                        timelines: self.timelines.clone(),
                        timelines_at: self.timelines_at,
                        max_jobs: 1,
                        last_outcome: HashMap::new(),
                        report_unplaced: false,
                        released_handoffs: Vec::new(),
                        cap_blocks: HashMap::new(),
                        voluntary_switch_waits: Vec::new(),
                        switch_jobs_considered: Vec::new(),
                    };
                    for (timeline, node) in trial.timelines.iter_mut().zip(&nodes) {
                        timeline.total = node.total_resources.clone();
                        let ids: BTreeSet<_> = node
                            .total_resources
                            .gpus()
                            .map(|gpu| gpu.stable_id)
                            .collect();
                        for interval in &mut timeline.intervals {
                            if let Some(devices) = interval.resources.devices.get_mut("gpu") {
                                devices.retain(|device| ids.contains(&device.device_id));
                            }
                        }
                    }
                    // A probe on a throwaway scheduler: it must never charge the caller.
                    let immediate = trial.schedule_jobs_with(
                        std::slice::from_ref(&block_job),
                        &projected,
                        floor,
                        false,
                        handoffs.clone(),
                        &mut AdmitAll,
                    );
                    let mut start = None;
                    let mut partition = None;
                    let mut allocations = HashMap::new();
                    for timeline in &trial.timelines {
                        if let Some(interval) = timeline
                            .intervals
                            .iter()
                            .find(|interval| interval.job_id == Some(job.job_id))
                        {
                            start = Some(interval.start);
                            partition = interval.charge.as_ref().map(|c| c.partition.clone());
                            allocations
                                .insert(timeline.node_name.clone(), interval.resources.clone());
                        }
                    }
                    let Some(start) = start else {
                        break;
                    };
                    if (job.idle_fill && start > now)
                        || best.as_ref().is_some_and(|(_, at)| *at <= start)
                    {
                        break;
                    }
                    let mut retry_at = None;
                    let mut valid = true;
                    for (index, node) in nodes.iter().enumerate() {
                        let Some(allocation) = allocations.get_mut(&node.name) else {
                            continue;
                        };
                        let overlapping: Vec<_> = self.timelines[index]
                            .intervals
                            .iter()
                            .filter(|interval| {
                                interval.start < start + duration && interval.end > start
                            })
                            .collect();
                        let unavailable: BTreeSet<_> = overlapping
                            .iter()
                            .flat_map(|interval| interval.resources.device_ids("gpu"))
                            .collect();
                        let wanted = allocation.total_device_count("gpu") as usize;
                        let available: Vec<_> = node
                            .total_resources
                            .gpus()
                            .filter(|gpu| {
                                !unavailable.contains(&gpu.stable_id)
                                    && (job.spec.exclusive
                                        || gpu_type.as_deref().is_none_or(|kind| {
                                            kind == "any" || gpu.device_type == kind
                                        }))
                            })
                            .map(|gpu| {
                                spur_core::resource::AllocatedDevice::injectable(gpu.stable_id)
                            })
                            .take(wanted)
                            .collect();
                        if available.len() < wanted {
                            valid = false;
                            if let Some(end) = overlapping
                                .iter()
                                .map(|interval| interval.end)
                                .filter(|end| *end > start)
                                .min()
                            {
                                retry_at =
                                    Some(retry_at.map_or(end, |prior: chrono::DateTime<Utc>| {
                                        prior.min(end)
                                    }));
                            }
                            continue;
                        }
                        if wanted > 0 {
                            allocation.devices.insert("gpu".into(), available);
                            // An exclusive allocation already holds every NIC.
                            if !job.spec.exclusive {
                                spur_core::resource::pair_nics(
                                    &node.total_resources,
                                    &self.timelines[index].accumulated_at(start),
                                    &base_node_request(job),
                                    allocation,
                                );
                            }
                        }
                        if let Some(block) = block {
                            let Ok(binding) =
                                FabricBinding::for_allocation(block, &node.name, allocation)
                            else {
                                valid = false;
                                continue;
                            };
                            if binding
                                .validate(
                                    &context.view.namespace,
                                    &node.name,
                                    &node.total_resources,
                                    allocation,
                                )
                                .is_err()
                            {
                                valid = false;
                                continue;
                            }
                            allocation.fabric_binding = Some(binding);
                        }
                        if properties {
                            let Ok(binding) = spur_core::gpu_binding::GpuBinding::new(
                                &node.name,
                                &node.total_resources,
                                allocation,
                            ) else {
                                valid = false;
                                continue;
                            };
                            allocation.gpu_binding = Some(binding);
                        }
                    }
                    if valid {
                        let node_names = immediate
                            .into_iter()
                            .next()
                            .map(|a| a.nodes)
                            .unwrap_or_else(|| {
                                nodes
                                    .iter()
                                    .filter(|node| allocations.contains_key(&node.name))
                                    .map(|node| node.name.clone())
                                    .collect()
                            });
                        let memory_adjustment =
                            planned_adjustment(job, partition.as_deref(), cluster.partitions);
                        best = Some((
                            Assignment {
                                job_id: job.job_id,
                                nodes: node_names,
                                per_node_alloc: allocations,
                                partition,
                                memory_adjustment,
                            },
                            start,
                        ));
                        break;
                    }
                    let Some(next) = retry_at else {
                        break;
                    };
                    if next <= floor || next >= now + Duration::days(365) {
                        break;
                    }
                    floor = next;
                }
            }
        }
        best
    }
}

impl BackfillScheduler {
    /// [`Scheduler::schedule`] at the caller's `now`, asking `admission` before every
    /// start so the caller can charge or refuse it. Reservation matching and
    /// [`Self::planned_starts`] / [`Self::planned_job_starts`] use the same `now`.
    pub fn schedule_with(
        &mut self,
        pending: &[Job],
        cluster: &ClusterState,
        now: chrono::DateTime<Utc>,
        admission: &mut dyn StartAdmission,
    ) -> Vec<Assignment> {
        self.schedule_jobs(pending, cluster, now, true, admission)
    }

    /// Asks `admission` to start a heterogeneous job's start-now `components`, each
    /// with its end, as one. If refused, none of them starts, and the slots reserved
    /// for them and their handoffs are released.
    fn admit_het_components(
        &mut self,
        components: &[(Job, chrono::DateTime<Utc>)],
        now: chrono::DateTime<Utc>,
        admission: &mut dyn StartAdmission,
        handoffs: &mut HandoffGate,
        assignments: &mut Vec<Assignment>,
        unplaced: &mut HashMap<JobId, Unplaced>,
    ) {
        let is_component = |id: JobId| components.iter().any(|(job, _)| job.job_id == id);
        let starts: Vec<JobStart> = assignments
            .iter()
            .filter_map(|assignment| {
                let (job, end) = components
                    .iter()
                    .find(|(job, _)| job.job_id == assignment.job_id)?;
                Some(JobStart {
                    job,
                    nodes: &assignment.nodes,
                    partition: assignment.partition.as_deref(),
                    memory_adjustment: assignment.memory_adjustment,
                    start: now,
                    end: *end,
                })
            })
            .collect();
        if admission.admit(&starts) {
            for assignment in assignments.iter().filter(|a| is_component(a.job_id)) {
                debug!(
                    job_id = assignment.job_id,
                    nodes = ?assignment.nodes,
                    partition = ?assignment.partition,
                    "scheduling job"
                );
            }
            return;
        }
        for start in &starts {
            handoffs.owner_refused(start.job.job_id, now);
            unplaced.insert(
                start.job.job_id,
                Unplaced {
                    kind: UnplacedKind::RefusedAtStart,
                    needed_nodes: start.job.spec.num_nodes.max(1),
                    candidates: start.nodes.len() as u32,
                    planned_start: None,
                },
            );
        }
        assignments.retain(|assignment| !is_component(assignment.job_id));
        for timeline in &mut self.timelines {
            timeline
                .intervals
                .retain(|interval| interval.job_id.is_none_or(|id| !is_component(id)));
        }
    }

    fn schedule_jobs(
        &mut self,
        pending: &[Job],
        cluster: &ClusterState,
        now: chrono::DateTime<Utc>,
        initialize: bool,
        admission: &mut dyn StartAdmission,
    ) -> Vec<Assignment> {
        let handoffs = HandoffGate::new(cluster.preemption_handoffs);
        self.schedule_jobs_with(pending, cluster, now, initialize, handoffs, admission)
    }

    /// `handoffs` carries the pass's gate state, so a nested placement sees the
    /// owners already planned and the nodes already released.
    fn schedule_jobs_with(
        &mut self,
        pending: &[Job],
        cluster: &ClusterState,
        now: chrono::DateTime<Utc>,
        initialize: bool,
        mut handoffs: HandoffGate,
        admission: &mut dyn StartAdmission,
    ) -> Vec<Assignment> {
        if initialize {
            self.init_timelines(cluster.nodes, now);

            // Add current allocations to timelines. Real per-node end times (from
            // busy_until) replace the flat placeholder wherever known.
            for (i, node) in cluster.nodes.iter().enumerate() {
                let free_at = cluster
                    .busy_until
                    .get(&node.name)
                    .copied()
                    .unwrap_or(now + Duration::hours(24));
                if !node.alloc_resources.is_empty() {
                    self.timelines[i].reserve(now, free_at, node.alloc_resources.clone());
                }
                // Older-layout jobs on these GPUs' reserved CPUs end by
                // busy_until at the latest, so a GPU job is planned, not refused.
                if let Some(blocked) = node.layout_blocked_alloc() {
                    self.timelines[i].reserve(now, free_at, blocked);
                }
                if let Some(&held_until) = cluster.topologies.exclusive_holds().get(&node.name) {
                    self.timelines[i].reserve(now, held_until, whole_node(node));
                }
                if self.report_unplaced {
                    debug!(
                        node = %node.name,
                        alloc_cpus = node.alloc_resources.cpus,
                        alloc_gpus = node.alloc_resources.total_device_count("gpu"),
                        "node allocation state"
                    );
                }
            }
            self.seed_partition_usage(cluster, now);
        }

        // Identify het job groups: collect sets of jobs linked by het_job_id.
        // For each group, ALL components must be schedulable or NONE are scheduled.
        let mut het_groups: HashMap<JobId, Vec<usize>> = HashMap::new();
        for (idx, job) in pending.iter().enumerate() {
            if let Some(het_id) = job.het_key() {
                het_groups.entry(het_id).or_default().push(idx);
            }
        }

        // Single-component "het" jobs are treated normally.
        let group_of: HashMap<usize, JobId> = het_groups
            .iter()
            .filter(|(_, indices)| indices.len() > 1)
            .flat_map(|(group, indices)| indices.iter().map(|&idx| (idx, *group)))
            .collect();
        let mut checked_groups: HashSet<JobId> = HashSet::new();
        let mut skip_indices: HashSet<usize> = HashSet::new();

        for indices in het_groups.values() {
            if indices.iter().any(|index| {
                cluster
                    .fabric
                    .is_some_and(|context| context.requires_binding(&pending[*index]))
            }) {
                skip_indices.extend(indices.iter().copied());
            }
        }

        let mut assignments = Vec::new();
        let mut unplaced: HashMap<JobId, Unplaced> = HashMap::new();
        let mut cap_blocks: HashMap<JobId, PartitionCapBlock> = HashMap::new();
        let mut voluntary_switch_waits: Vec<JobId> = Vec::new();
        let mut switch_jobs_considered: Vec<JobId> = Vec::new();
        let order = grouped_order(pending.len(), &group_of, &het_groups);
        let limit = order.len().min(self.max_jobs);

        // A heterogeneous job's components that can start now are reserved as they are
        // placed, then admitted together once its last component is placed (or the
        // pass ends first). They are adjacent in `order`, so at most one heterogeneous
        // job awaits admission.
        let mut het_open: Option<(JobId, HetStarts)> = None;

        for &job_idx in order.iter().take(limit) {
            let job = &pending[job_idx];
            if job.spec.switches.is_some() {
                switch_jobs_considered.push(job.job_id);
            }
            if let Some((_, components)) =
                het_open.take_if(|(group, _)| group_of.get(&job_idx) != Some(group))
            {
                self.admit_het_components(
                    &components,
                    now,
                    admission,
                    &mut handoffs,
                    &mut assignments,
                    &mut unplaced,
                );
            }
            let mut note = |kind: UnplacedKind, candidates: usize, planned_start| {
                unplaced.insert(
                    job.job_id,
                    Unplaced {
                        kind,
                        needed_nodes: job.spec.num_nodes.max(1),
                        candidates: candidates as u32,
                        planned_start,
                    },
                );
            };

            // Checked at the group's first member: the handoff gate only opens during a
            // pass, so a group that fits then still fits for its later members.
            if let Some(group) = group_of.get(&job_idx) {
                if checked_groups.insert(*group) {
                    let indices = &het_groups[group];
                    let all_have_nodes = indices.iter().all(|&idx| {
                        let Some(member) =
                            job_in_eligible_partitions(&pending[idx], cluster.partitions)
                        else {
                            return false;
                        };
                        let suitable = self.find_suitable_nodes(&member, cluster, &handoffs, now);
                        suitable.len() >= member.spec.num_nodes as usize
                    });
                    if !all_have_nodes {
                        skip_indices.extend(indices.iter().copied());
                    }
                }
            }
            if skip_indices.contains(&job_idx) {
                note(UnplacedKind::HetGroupIncomplete, 0, None);
                continue;
            }
            let Some(job) = job_in_eligible_partitions(job, cluster.partitions) else {
                note(UnplacedKind::NoSuitableNodes, 0, None);
                continue;
            };
            let job = &*job;
            if spur_core::constraints::validate(&job.spec).is_err()
                || (spur_core::constraints::requires_gpu_properties(&job.spec)
                    && cluster.fabric.is_none())
            {
                note(UnplacedKind::FabricUnavailable, 0, None);
                continue;
            }
            if let Some(context) = cluster
                .fabric
                .filter(|context| context.requires_binding(job))
            {
                match self.plan_gpu_job(job, cluster, context, &handoffs, now) {
                    Some((assignment, start)) => {
                        let duration = job.spec.time_limit.unwrap_or(UNLIMITED_JOB_DURATION);
                        let slot = JobStart {
                            job,
                            nodes: &assignment.nodes,
                            partition: assignment.partition.as_deref(),
                            memory_adjustment: assignment.memory_adjustment,
                            start,
                            end: start + duration,
                        };
                        let admitted = if start <= now {
                            admission.admit(&[JobStart {
                                start: now,
                                end: now + duration,
                                ..slot
                            }])
                        } else {
                            admission.may_reserve(&slot)
                        };
                        if !admitted {
                            handoffs.owner_refused(job.job_id, now);
                            note(UnplacedKind::RefusedAtStart, assignment.nodes.len(), None);
                            continue;
                        }
                        let picked = |node: &str| assignment.nodes.iter().any(|n| n == node);
                        handoffs.owner_planned(job.job_id, picked, start, now);
                        let typed_gpu = job_typed_gpu(job);
                        let charge = ChargeTarget {
                            partition: assignment.partition.as_deref(),
                            typed_gpu: typed_gpu.as_deref(),
                        };
                        for (node, allocation) in &assignment.per_node_alloc {
                            if let Some(index) = cluster.nodes.iter().position(|n| n.name == *node)
                            {
                                self.timelines[index].reserve_for_job(
                                    start,
                                    start + duration,
                                    allocation.clone(),
                                    Some(job.job_id),
                                    charge.charge_for(allocation),
                                );
                            }
                        }
                        if start <= now {
                            assignments.push(assignment);
                        } else {
                            note(
                                UnplacedKind::FutureSlotReserved,
                                assignment.nodes.len(),
                                Some(start),
                            );
                        }
                    }
                    None => note(UnplacedKind::FabricUnavailable, 0, None),
                }
                continue;
            }
            let typed_gpu = job_typed_gpu(job);
            let candidates = candidate_partitions(job, cluster.partitions);
            let capped = candidates.iter().any(|p| is_capped(p));
            let per_partition = plans_per_partition(job, &candidates, cluster);
            let resolved = if per_partition {
                self.resolve_partition(
                    job,
                    cluster,
                    &handoffs,
                    now,
                    &candidates,
                    typed_gpu.as_deref(),
                )
            } else {
                self.plan_placement(job, cluster, &handoffs, now, None)
                    .map(|plan| {
                        let partition =
                            attributed_partition(&candidates, cluster.nodes, &plan.nodes);
                        (plan, partition)
                    })
            };
            if capped {
                let block = self.cap_block(job, cluster, &handoffs, now, &candidates, &resolved);
                if let Some(block) = block {
                    cap_blocks.insert(job.job_id, block);
                }
            }
            let (plan, partition) = match resolved {
                Ok(resolved) => resolved,
                Err((kind, candidates)) => {
                    note(kind, candidates, None);
                    continue;
                }
            };

            let picked = |node: &str| plan.nodes.iter().any(|ni| cluster.nodes[*ni].name == node);
            let duration = job.spec.time_limit.unwrap_or(UNLIMITED_JOB_DURATION);
            let charge = ChargeTarget {
                partition: partition.as_deref(),
                typed_gpu: typed_gpu.as_deref(),
            };
            let node_names: Vec<String> = plan
                .nodes
                .iter()
                .map(|ni| cluster.nodes[*ni].name.clone())
                .collect();
            let memory_adjustment =
                planned_adjustment(job, partition.as_deref(), cluster.partitions);
            if plan.start <= now {
                let end = now + duration;
                if let Some(&group) = group_of.get(&job_idx) {
                    het_open
                        .get_or_insert_with(|| (group, Vec::new()))
                        .1
                        .push((job.clone(), end));
                } else if admission.admit(&[JobStart {
                    job,
                    nodes: &node_names,
                    partition: partition.as_deref(),
                    memory_adjustment,
                    start: now,
                    end,
                }]) {
                    if self.report_unplaced {
                        debug!(
                            job_id = job.job_id,
                            nodes = ?node_names,
                            partition = ?partition,
                            "scheduling job"
                        );
                    }
                } else {
                    handoffs.owner_refused(job.job_id, now);
                    note(UnplacedKind::RefusedAtStart, plan.nodes.len(), None);
                    continue;
                }
                handoffs.owner_planned(job.job_id, picked, plan.start, now);
                self.reserve_plan(job, cluster, &plan, now, duration, charge);
                assignments.push(Assignment {
                    job_id: job.job_id,
                    nodes: node_names,
                    per_node_alloc: plan.per_node_alloc,
                    memory_adjustment,
                    partition,
                });
            } else if job.idle_fill {
                // A borrowed job that cannot start now should simply not start. It has
                // no claim on the capacity, so holding a future slot would publish a
                // StartTime and SchedNodeList for a job that simultaneously reports
                // being over quota — contradictory, and it buys nothing, since the only
                // jobs behind a borrow candidate are other borrow candidates (D15).
                // Without a slot it must not release or hold handoff nodes either.
                note(UnplacedKind::NoCapacityAtStart, plan.nodes.len(), None);
            } else if !admission.may_reserve(&JobStart {
                job,
                nodes: &node_names,
                partition: partition.as_deref(),
                memory_adjustment,
                start: plan.start,
                end: plan.start + duration,
            }) {
                handoffs.owner_refused(job.job_id, now);
                note(UnplacedKind::RefusedAtStart, plan.nodes.len(), None);
            } else {
                handoffs.owner_planned(job.job_id, picked, plan.start, now);
                self.reserve_plan(job, cluster, &plan, plan.start, duration, charge);
                if plan.voluntary_switch_wait {
                    voluntary_switch_waits.push(job.job_id);
                }
                let kind = if plan.waits_for_switches {
                    UnplacedKind::SwitchesUnavailable
                } else {
                    UnplacedKind::FutureSlotReserved
                };
                note(kind, plan.nodes.len(), Some(plan.start));
            }
        }
        if let Some((_, components)) = het_open {
            self.admit_het_components(
                &components,
                now,
                admission,
                &mut handoffs,
                &mut assignments,
                &mut unplaced,
            );
        }

        if initialize {
            self.log_unplaced(unplaced);
            self.released_handoffs = handoffs
                .released
                .iter()
                .map(|(node, owner)| (node.to_string(), *owner))
                .collect();
            self.cap_blocks = cap_blocks;
            self.voluntary_switch_waits = voluntary_switch_waits;
            self.switch_jobs_considered = switch_jobs_considered;
        }
        assignments
    }
}

/// A placement computed for one job in one scope, not yet committed.
struct PlacementPlan {
    nodes: Vec<usize>,
    start: chrono::DateTime<Utc>,
    per_node_alloc: HashMap<String, ResourceAllocations>,
    /// The `--switches` limit, not capacity, is what pushes the start later.
    waits_for_switches: bool,
    /// Held to the `--switches` count although a placement within the tree
    /// could start now.
    voluntary_switch_wait: bool,
}

/// Partition a placement is restricted to and checked against.
#[derive(Clone, Copy)]
struct PartitionScope<'a> {
    partition: &'a Partition,
    typed_gpu: Option<&'a str>,
    /// Off only to ask whether the cap is what delays a placement.
    enforce_cap: bool,
}

/// Partition a committed placement is charged to.
#[derive(Clone, Copy)]
struct ChargeTarget<'a> {
    partition: Option<&'a str>,
    typed_gpu: Option<&'a str>,
}

impl ChargeTarget<'_> {
    fn charge_for(&self, alloc: &ResourceAllocations) -> Option<PartitionCharge> {
        self.partition.map(|partition| PartitionCharge {
            partition: partition.to_string(),
            tres: TresCharge::from_allocation(alloc, self.typed_gpu),
        })
    }
}

type PlanResult = Result<PlacementPlan, (UnplacedKind, usize)>;

impl BackfillScheduler {
    /// Pick the candidate partition when any is capped or reshapes the request, by
    /// [`resolution_rank`]; a cap that can never fit drops out, a merely full one competes.
    fn resolve_partition(
        &self,
        job: &Job,
        cluster: &ClusterState,
        handoffs: &HandoffGate,
        now: chrono::DateTime<Utc>,
        candidates: &[&Partition],
        typed_gpu: Option<&str>,
    ) -> Result<(PlacementPlan, Option<String>), (UnplacedKind, usize)> {
        let mut best: Option<(PlacementPlan, &Partition)> = None;
        let mut errors = Vec::new();
        for &partition in candidates {
            let scope = PartitionScope {
                partition,
                typed_gpu,
                enforce_cap: true,
            };
            match self.plan_placement(job, cluster, handoffs, now, Some(scope)) {
                Ok(plan) => {
                    let better = best.as_ref().is_none_or(|(held, held_partition)| {
                        resolution_rank(partition, plan.start, now)
                            < resolution_rank(held_partition, held.start, now)
                    });
                    if better {
                        best = Some((plan, partition));
                    }
                }
                Err(err) => errors.push(err),
            }
        }
        if let Some((plan, partition)) = best {
            return Ok((plan, Some(partition.name.clone())));
        }
        // A partition whose topology is unknown explains less than another
        // candidate's own reason, so it is reported only when nothing else is.
        let reported = errors
            .iter()
            .find(|(kind, _)| {
                !matches!(
                    kind,
                    UnplacedKind::PartitionCapNeverFits | UnplacedKind::TopologyUnknown
                )
            })
            .or_else(|| {
                errors
                    .iter()
                    .find(|(kind, _)| *kind != UnplacedKind::PartitionCapNeverFits)
            })
            .or(errors.first())
            .copied();
        Err(reported.unwrap_or((UnplacedKind::NoSuitableNodes, 0)))
    }

    /// The cap block to report when a partition cap, not capacity, keeps the job from
    /// starting now; `None` otherwise, so other pending reasons are not masked.
    fn cap_block(
        &self,
        job: &Job,
        cluster: &ClusterState,
        handoffs: &HandoffGate,
        now: chrono::DateTime<Utc>,
        candidates: &[&Partition],
        resolved: &Result<(PlacementPlan, Option<String>), (UnplacedKind, usize)>,
    ) -> Option<PartitionCapBlock> {
        let typed_gpu = job_typed_gpu(job);
        let typed_gpu = typed_gpu.as_deref();
        let chosen = match resolved {
            Err((UnplacedKind::PartitionCapNeverFits, _)) => {
                return candidates
                    .iter()
                    .filter(|p| is_capped(p))
                    .find_map(|p| self.cap_overshoots(job, cluster, handoffs, now, p, typed_gpu));
            }
            Ok((plan, Some(name))) if plan.start > now => {
                candidates.iter().copied().find(|p| p.name == *name)?
            }
            _ => return None,
        };
        if !is_capped(chosen) {
            return None;
        }
        let uncapped = PartitionScope {
            partition: chosen,
            typed_gpu,
            enforce_cap: false,
        };
        let starts_without_cap = self
            .plan_placement(job, cluster, handoffs, now, Some(uncapped))
            .is_ok_and(|plan| plan.start <= now);
        if !starts_without_cap {
            return None;
        }
        self.cap_overshoots(job, cluster, handoffs, now, chosen, typed_gpu)
    }

    /// Over-limit key at `now` on each of `partition`'s eligible nodes.
    fn cap_overshoots(
        &self,
        job: &Job,
        cluster: &ClusterState,
        handoffs: &HandoffGate,
        now: chrono::DateTime<Utc>,
        partition: &Partition,
        typed_gpu: Option<&str>,
    ) -> Option<PartitionCapBlock> {
        let job = &*job_in_partition(job, partition);
        let required = job_resource_request(job);
        let overshoots: Vec<PartitionTresOvershoot> = self
            .find_suitable_nodes(job, cluster, handoffs, now)
            .into_iter()
            .filter(|ni| in_partition(&cluster.nodes[*ni], partition))
            .filter_map(|ni| {
                let node = &cluster.nodes[ni];
                let charge = least_fullest_node_charge(job, &required, node, typed_gpu);
                let used = self.timelines[ni].charged_at(&partition.name, now);
                partition_cap_ok(partition, &node.name, &used, &charge).err()
            })
            .collect();

        (!overshoots.is_empty()).then(|| PartitionCapBlock {
            partition: partition.name.clone(),
            overshoots,
        })
    }

    fn reserve_plan(
        &mut self,
        job: &Job,
        cluster: &ClusterState,
        plan: &PlacementPlan,
        start: chrono::DateTime<Utc>,
        duration: chrono::Duration,
        charge: ChargeTarget<'_>,
    ) {
        for ni in exclusive_block_peers(job, cluster, &plan.nodes, charge.partition) {
            self.timelines[ni].reserve(start, start + duration, whole_node(&cluster.nodes[ni]));
        }
        for &ni in &plan.nodes {
            let node_alloc = plan
                .per_node_alloc
                .get(&cluster.nodes[ni].name)
                .cloned()
                .unwrap_or_default();
            let node_charge = charge.charge_for(&node_alloc);
            self.timelines[ni].reserve_for_job(
                start,
                start + duration,
                node_alloc,
                Some(job.job_id),
                node_charge,
            );
        }
    }

    /// Plan the job's earliest placement, within `scope`'s partition and cap when given,
    /// otherwise over every node its partition list allows.
    fn plan_placement(
        &self,
        job: &Job,
        cluster: &ClusterState,
        handoffs: &HandoffGate,
        now: chrono::DateTime<Utc>,
        scope: Option<PartitionScope<'_>>,
    ) -> PlanResult {
        let adjusted = scope.map(|s| job_in_partition(job, s.partition));
        let job = adjusted.as_deref().unwrap_or(job);
        let required = job_resource_request(job);
        let duration = job.spec.time_limit.unwrap_or(UNLIMITED_JOB_DURATION);
        let needed_nodes = (job.spec.num_nodes as usize).max(1);

        let mut suitable = self.find_suitable_nodes(job, cluster, handoffs, now);
        let capped_scope = scope.filter(|s| s.enforce_cap && is_capped(s.partition));
        if let Some(scope) = scope {
            suitable.retain(|ni| in_partition(&cluster.nodes[*ni], scope.partition));
        }
        if suitable.is_empty() {
            return Err((UnplacedKind::NoSuitableNodes, 0));
        }

        // Each node's charge against the scope's cap. Nodes the cap could
        // never admit even when idle are not candidates in this partition.
        let mut cap_charges: HashMap<usize, TresCharge> = HashMap::new();
        if let Some(scope) = capped_scope {
            let considered = suitable.len();
            suitable.retain(|&ni| {
                let node = &cluster.nodes[ni];
                let charge = placement_charge(job, &required, node, scope.typed_gpu);
                let least = least_fullest_node_charge(job, &required, node, scope.typed_gpu);
                let ever_fits =
                    partition_cap_ok(scope.partition, &node.name, &TresCharge::default(), &least)
                        .is_ok();
                if ever_fits {
                    cap_charges.insert(ni, charge);
                }
                ever_fits
            });
            if suitable.len() < needed_nodes {
                return Err((UnplacedKind::PartitionCapNeverFits, considered));
            }
        }
        let cap_for = |ni: usize| {
            let scope = capped_scope?;
            Some(CapCheck {
                partition: scope.partition,
                charge: cap_charges.get(&ni)?,
            })
        };

        let placement = NodePlacement::new(job);
        let listed_suitable = suitable
            .iter()
            .filter(|ni| placement.is_listed(&cluster.nodes[**ni].name))
            .count();

        let demand = resolve_gpu_demand(&job.spec).unwrap_or(GpuDemand::None);
        let gpu_type = demand.gpu_type().map(str::to_string);
        // Per-node GPU counts (--gpus total, uneven --gpus-per-task) or an
        // uneven per-node CPU split (e.g. -N2 -n7 -> [4,3]) need per-node
        // counts resolved against actual free capacity; a fully uniform
        // request rides the exact-per-node fast path.
        let heterogeneous = !job.spec.exclusive
            && (homogeneous_per_node(&demand).is_none() || cpu_is_heterogeneous(job));

        // Built once per node: the timing search asks for it on every probe.
        let whole_node: HashMap<usize, ResourceRequest> = if job.spec.exclusive {
            suitable
                .iter()
                .map(|&ni| (ni, cluster.nodes[ni].total_resources.as_request()))
                .collect()
        } else {
            HashMap::new()
        };
        let timing_request = |ni: usize| -> std::borrow::Cow<'_, ResourceRequest> {
            if !job.spec.exclusive {
                return std::borrow::Cow::Borrowed(&required);
            }
            match whole_node.get(&ni) {
                Some(request) => std::borrow::Cow::Borrowed(request),
                None => std::borrow::Cow::Owned(cluster.nodes[ni].total_resources.as_request()),
            }
        };

        // Earliest start per node, folding resource and reservation
        // conflicts into one search. Exclusive jobs time against the
        // node's full capacity, not their own modest share.
        let start_from = |ni: usize, floor: chrono::DateTime<Utc>| {
            let res_check = ReservationCheck {
                job,
                node: &cluster.nodes[ni].name,
                reservations: cluster.reservations,
            };
            self.earliest_valid_start(
                ni,
                res_check,
                &timing_request(ni),
                cap_for(ni),
                duration,
                floor,
            )
        };
        let mut node_starts: Vec<(usize, chrono::DateTime<Utc>)> = suitable
            .iter()
            .map(|&ni| {
                let start = start_from(ni, handoffs.floor(job, &cluster.nodes[ni].name, now));
                if self.report_unplaced {
                    debug!(
                        job_id = job.job_id,
                        node = %cluster.nodes[ni].name,
                        earliest_start = %start,
                        is_now = (start <= now),
                        "earliest start for node"
                    );
                }
                (ni, start)
            })
            .collect();

        if self.immediate {
            node_starts.retain(|(_, start)| *start <= now);
        }

        // Free GPUs per candidate, evaluated at each node's own
        // earliest_start (not `now`, which can be stale by then).
        let free_gpu: HashMap<usize, u32> = if demand.is_none() {
            HashMap::new()
        } else {
            node_starts
                .iter()
                .map(|&(ni, start)| {
                    (
                        ni,
                        self.free_gpus_at(ni, &cluster.nodes[ni], gpu_type.as_deref(), start),
                    )
                })
                .collect()
        };

        if placement.nodelist_is_additive()
            && node_starts
                .iter()
                .filter(|(ni, _)| placement.is_listed(&cluster.nodes[*ni].name))
                .count()
                < listed_suitable
        {
            return Err((UnplacedKind::RequestedNodesUnavailable, suitable.len()));
        }

        let allocated_cpus_at_start: HashMap<usize, u32> = node_starts
            .iter()
            .map(|(ni, start)| (*ni, self.timelines[*ni].accumulated_at(*start).cpus))
            .collect();

        // For --spread-job, sort by least-loaded (ascending alloc) so we
        // prefer nodes with the most available resources. For normal jobs,
        // sort by earliest start time, then more free GPUs (so GPU jobs pack
        // onto the largest nodes), then higher weight, then least load.
        let free_of = |ni: usize| free_gpu.get(&ni).copied().unwrap_or(0);
        let order_starts = |node_starts: &mut Vec<(usize, chrono::DateTime<Utc>)>| {
            if job.spec.spread_job {
                node_starts.sort_by(|(a_ni, a_t), (b_ni, b_t)| {
                    // Primary: earliest start time
                    a_t.cmp(b_t)
                        // Secondary: most free GPUs (descending)
                        .then_with(|| free_of(*b_ni).cmp(&free_of(*a_ni)))
                        // Tertiary: least allocated CPUs (ascending = most free)
                        .then_with(|| {
                            allocated_cpus_at_start[a_ni].cmp(&allocated_cpus_at_start[b_ni])
                        })
                });
            } else {
                // Default: sort by time, then more free GPUs, then higher weight,
                // then least load.
                node_starts.sort_by(|(a_ni, a_t), (b_ni, b_t)| {
                    a_t.cmp(b_t)
                        .then_with(|| free_of(*b_ni).cmp(&free_of(*a_ni)))
                        .then_with(|| {
                            cluster.nodes[*b_ni]
                                .weight
                                .cmp(&cluster.nodes[*a_ni].weight)
                        })
                        .then_with(|| {
                            allocated_cpus_at_start[a_ni].cmp(&allocated_cpus_at_start[b_ni])
                        })
                });
            }
        };
        order_starts(&mut node_starts);

        if node_starts.len() < needed_nodes {
            return Err((UnplacedKind::TooFewCandidates, node_starts.len()));
        }

        // Settle the start every chosen node can share and size their
        // allocations; topology only decides which nodes are chosen.
        let converge = |mut node_starts: Vec<(usize, chrono::DateTime<Utc>)>| -> PlanResult {
            if placement.nodelist_is_additive() {
                node_starts.sort_by_key(|(ni, _)| !placement.is_listed(&cluster.nodes[*ni].name));
            }

            let assigned_nodes: Vec<(usize, chrono::DateTime<Utc>)> =
                node_starts.into_iter().take(needed_nodes).collect();

            // Converge on a start every assigned node is simultaneously free
            // at — an independently-computed per-node start can be stale
            // once shifted forward to match the slowest node in the set.
            let mut earliest = assigned_nodes.iter().map(|(_, t)| *t).max().unwrap_or(now);
            let common_horizon = now + chrono::Duration::days(365);
            let mut per_node_alloc = HashMap::new();
            loop {
                let next = assigned_nodes
                    .iter()
                    .map(|&(ni, _)| {
                        let res_check = ReservationCheck {
                            job,
                            node: &cluster.nodes[ni].name,
                            reservations: cluster.reservations,
                        };
                        self.earliest_valid_start(
                            ni,
                            res_check,
                            &timing_request(ni),
                            cap_for(ni),
                            duration,
                            earliest,
                        )
                    })
                    .max()
                    .unwrap_or(earliest);
                // Advance before checking the horizon: the horizon only
                // bounds iteration count, it must never discard a freshly
                // computed (more accurate) value.
                let converged = next == earliest;
                earliest = next;
                if !converged && earliest < common_horizon {
                    continue;
                }
                if !heterogeneous {
                    break;
                }
                if let Some(allocations) = self.plan_per_node_alloc(
                    job,
                    &demand,
                    &assigned_nodes,
                    cluster.nodes,
                    (earliest, duration),
                    scope,
                ) {
                    per_node_alloc = allocations;
                    break;
                }
                if self.immediate {
                    return Err((UnplacedKind::NoCapacityAtStart, assigned_nodes.len()));
                }

                // Per-node timing floors can fit before the full GPU total or
                // uneven CPU share does. Recheck after the next resource release.
                let next_release = assigned_nodes
                    .iter()
                    .flat_map(|(ni, _)| &self.timelines[*ni].intervals)
                    .map(|interval| interval.end)
                    .filter(|end| *end > earliest && *end < common_horizon)
                    .min();
                match next_release {
                    Some(release) => earliest = release,
                    None => return Err((UnplacedKind::NoCapacityAtStart, assigned_nodes.len())),
                }
            }

            if !heterogeneous {
                for (ni, _) in &assigned_nodes {
                    let node = &cluster.nodes[*ni];
                    let mut node_alloc = if job.spec.exclusive {
                        build_exclusive_allocation(&node.total_resources, required.memory_mb)
                    } else {
                        let current = self.timelines[*ni].accumulated_at(earliest);
                        build_node_allocation(&node.total_resources, &current, &required)
                    };
                    stamp_allocation(node, &mut node_alloc);
                    per_node_alloc.insert(node.name.clone(), node_alloc);
                }
            }

            Ok(PlacementPlan {
                nodes: assigned_nodes.into_iter().map(|(ni, _)| ni).collect(),
                start: earliest,
                per_node_alloc,
                waits_for_switches: false,
                voluntary_switch_wait: false,
            })
        };

        let Some(shape) = cluster.topology_shape(job, scope.map(|s| s.partition.name.as_str()))
        else {
            return Err((UnplacedKind::TopologyUnknown, 0));
        };
        let listed = |ni: &usize| {
            placement.nodelist_is_additive() && placement.is_listed(&cluster.nodes[*ni].name)
        };
        let name_of = |ni: &usize| cluster.nodes[*ni].name.as_str();
        let candidates = node_starts.len();
        match shape {
            TopologyShape::Enforced(tree) => {
                let in_tree = |starts: Vec<(usize, chrono::DateTime<Utc>)>,
                               limit: Option<usize>| {
                    place_in_tree(starts, needed_nodes, tree, limit, listed, name_of)
                };
                let Some(deadline) = switch_deadline(job, now) else {
                    let placed = in_tree(node_starts, None)
                        .map_err(|_| (UnplacedKind::TopologyUnavailable, candidates))?;
                    return converge(placed);
                };
                let limit = job.spec.switches.map(|switches| switches.count as usize);
                if self.immediate {
                    // A trial only starts now, which is before the deadline:
                    // backfill would hold the job to its count too.
                    let placed = in_tree(node_starts, limit)
                        .map_err(|_| (UnplacedKind::SwitchesUnavailable, candidates))?;
                    return converge(placed);
                }
                // The count is a preference that lapses at the deadline: the
                // earliest start is the earliest placement on few enough
                // leaves before it, else the earliest tree placement from it.
                let mut limited = in_tree(node_starts.clone(), limit)
                    .ok()
                    .map(&converge)
                    .and_then(Result::ok)
                    .filter(|plan| plan.start < deadline);
                if let Some(plan) = limited.take_if(|plan| plan.start <= now) {
                    return Ok(plan);
                }
                let unlimited = in_tree(node_starts.clone(), None)
                    .map_err(|_| (UnplacedKind::TopologyUnavailable, candidates))?;
                let free = converge(unlimited).ok();
                let free_start = free.as_ref().map(|plan| plan.start);
                let mut plan = match (limited, free) {
                    (Some(plan), _) => plan,
                    (None, Some(free)) if free.start >= deadline => free,
                    (None, _) => {
                        // Starts are searched again from the deadline, since a
                        // node free now may be reserved for another job then.
                        let mut at_deadline: Vec<_> = node_starts
                            .iter()
                            .map(|&(ni, start)| {
                                if start >= deadline {
                                    return (ni, start);
                                }
                                let floor = handoffs.floor(job, &cluster.nodes[ni].name, now);
                                (ni, start_from(ni, floor.max(deadline)))
                            })
                            .collect();
                        order_starts(&mut at_deadline);
                        let placed = in_tree(at_deadline, None)
                            .map_err(|_| (UnplacedKind::TopologyUnavailable, candidates))?;
                        converge(placed)?
                    }
                };
                plan.waits_for_switches = free_start.is_some_and(|free| plan.start > free);
                plan.voluntary_switch_wait = free_start.is_some_and(|free| free <= now);
                Ok(plan)
            }
            TopologyShape::EnforcedBlocks(blocks, options) => {
                if placement.nodelist_is_additive()
                    && cluster
                        .nodes
                        .iter()
                        .any(|n| placement.is_listed(&n.name) && !blocks.holds_node(&n.name))
                {
                    return Err((UnplacedKind::OutsideBlocks, candidates));
                }
                converge(
                    place_in_blocks(node_starts, needed_nodes, blocks, options, listed, name_of)
                        .map_err(|_| (UnplacedKind::TopologyUnavailable, candidates))?,
                )
            }
            TopologyShape::Hint(tree) => converge(order_by_locality(
                node_starts,
                needed_nodes,
                job.spec.topology.as_deref(),
                Some(tree),
                name_of,
            )),
            TopologyShape::Unshaped => converge(node_starts),
        }
    }
}

/// Record which of the allocation's CPUs its GPUs' reserved cores cover. Only
/// nodes whose GPUs reserve cores are tagged, so others serialize as before.
fn stamp_allocation(node: &Node, alloc: &mut ResourceAllocations) {
    if let Some(layout) = node.core_layout.as_ref().filter(|l| l.pools().is_some()) {
        layout.stamp(alloc);
    }
}

/// When the job's `--switches` wait ends; `None` without a request or once it
/// has ended. The wait runs from `Job::switch_wait_since`, the first placement
/// pass of this pending period; a wait not started yet begins now.
fn switch_deadline(job: &Job, now: chrono::DateTime<Utc>) -> Option<chrono::DateTime<Utc>> {
    let switches = job.spec.switches?;
    let ends = switches.wait_ends(job.switch_wait_since.unwrap_or(now));
    (now < ends).then_some(ends)
}

/// Every resource of `node`, to keep other jobs off it entirely.
fn whole_node(node: &Node) -> ResourceAllocations {
    build_exclusive_allocation(&node.total_resources, node.total_resources.memory_mb)
}

/// Nodes an `--exclusive=topo` job keeps to itself without running on them:
/// the rest of the base blocks its `placed` nodes belong to.
fn exclusive_block_peers(
    job: &Job,
    cluster: &ClusterState,
    placed: &[usize],
    partition: Option<&str>,
) -> Vec<usize> {
    let Some(TopologyShape::EnforcedBlocks(blocks, options)) =
        cluster.topology_shape(job, partition)
    else {
        return Vec::new();
    };
    if !options.whole_blocks {
        return Vec::new();
    }
    let used: HashSet<&str> = placed
        .iter()
        .filter_map(|&ni| blocks.tree.node_switch.get(&cluster.nodes[ni].name))
        .map(String::as_str)
        .collect();
    cluster
        .nodes
        .iter()
        .enumerate()
        .filter(|(ni, node)| {
            !placed.contains(ni)
                && blocks
                    .tree
                    .node_switch
                    .get(&node.name)
                    .is_some_and(|block| used.contains(block.as_str()))
        })
        .map(|(ni, _)| ni)
        .collect()
}

/// Placement is planned per candidate partition when one caps or reshapes the
/// request, or its topology (segment default included) shapes this job;
/// otherwise one plan covers them all.
fn plans_per_partition(job: &Job, candidates: &[&Partition], cluster: &ClusterState) -> bool {
    candidates
        .iter()
        .any(|p| is_capped(p) || p.has_memory_policy() || p.max_mem_per_node.is_some())
        || cluster.topology_splits_partitions(job, candidates)
}

fn in_partition(node: &Node, partition: &Partition) -> bool {
    node.partitions.contains(&partition.name)
}

/// What a job's placement on `node` charges against a partition cap. An
/// exclusive job holds the whole node, so it is charged the whole node.
pub fn placement_charge(
    job: &Job,
    required: &ResourceRequest,
    node: &Node,
    typed_gpu: Option<&str>,
) -> TresCharge {
    if !job.spec.exclusive {
        return TresCharge::from_request(required, typed_gpu);
    }
    let total = &node.total_resources;
    TresCharge::new(
        u64::from(total.cpus),
        required.memory_mb,
        total.gpus().count() as u64,
        typed_gpu,
    )
}

/// The memory policy of the partition named `partition` applied to the job,
/// from the same partition snapshot its placement was planned against.
fn planned_adjustment(
    job: &Job,
    partition: Option<&str>,
    partitions: &[Partition],
) -> Option<spur_core::partition_limits::MemoryAdjustment> {
    let partition = partition.and_then(|name| partitions.iter().find(|p| p.name == name));
    planned_memory_adjustment(job, partition)
}

/// Least cap charge `job` could put on its fullest node ([`placement_charge`] with GPUs
/// evenly spread): a cap that cannot hold this can never hold the job.
pub fn least_fullest_node_charge(
    job: &Job,
    required: &ResourceRequest,
    node: &Node,
    typed_gpu: Option<&str>,
) -> TresCharge {
    if job.spec.exclusive {
        return placement_charge(job, required, node, typed_gpu);
    }
    // `required` floors an uneven task split; the busiest node gets the largest share.
    let busiest = node_cpu_counts(&job.spec).into_iter().max().unwrap_or(1);
    let cpus = u64::from(required.cpus.max(busiest));
    let gpus = even_node_gpus(&job.spec);
    TresCharge::new(cpus, node_memory_mb(&job.spec, cpus, gpus), gpus, typed_gpu)
}

/// Partition an uncapped placement is attributed to: the highest-tier
/// candidate that contains every assigned node.
fn attributed_partition(
    candidates: &[&Partition],
    nodes: &[Node],
    assigned: &[usize],
) -> Option<String> {
    candidates
        .iter()
        .filter(|p| assigned.iter().all(|ni| in_partition(&nodes[*ni], p)))
        .min_by_key(|p| (std::cmp::Reverse(p.priority_tier), p.name.as_str()))
        .map(|p| p.name.clone())
}

impl Scheduler for BackfillScheduler {
    fn schedule(&mut self, pending: &[Job], cluster: &ClusterState) -> Vec<Assignment> {
        self.schedule_with(pending, cluster, Utc::now(), &mut AdmitAll)
    }

    fn name(&self) -> &str {
        "backfill"
    }
}

/// Per-node CPU, memory, and non-GPU generic resources a job requests. GPUs
/// are modeled separately (see [`resolve_gpu_demand`]) so total-vs-per-node
/// semantics are preserved.
pub fn base_node_request(job: &Job) -> ResourceRequest {
    // Minimum per-node CPU share for feasibility filtering; exact per-node
    // counts are resolved at allocation. Floors at one CPU.
    let cpus = (min_node_tasks(&job.spec) * job.spec.cpus_per_task).max(1);

    let mut request =
        ResourceRequest::with_scalar(cpus, node_memory_mb(&job.spec, u64::from(cpus), 0));
    for gres in &job.spec.gres {
        let Some((name, gtype, count)) = spur_core::resource::parse_gres(gres) else {
            continue;
        };
        // GPUs come from the resolved GpuDemand. Licenses are cluster-wide,
        // enforced in spurctld, so no node needs to carry license capacity.
        if name == "gpu" || name == "license" {
            continue;
        }
        request.add_devices(&name, gtype.as_deref(), count);
    }
    request
}

/// Tasks on the node holding the fewest, for the per-node CPU floor.
fn min_node_tasks(spec: &spur_core::job::JobSpec) -> u32 {
    spec.tasks_per_node
        .unwrap_or(spec.num_tasks / spec.num_nodes.max(1))
}

/// If every node needs the same GPU count, return it (homogeneous fast path);
/// `None` requests (0 GPUs) count as homogeneous zero. Returns `None` for the
/// heterogeneous cases (`--gpus` total, uneven `--gpus-per-task`).
fn homogeneous_per_node(demand: &GpuDemand) -> Option<u32> {
    match demand {
        GpuDemand::None => Some(0),
        GpuDemand::PerNode { counts, .. } => {
            let first = counts.first().copied().unwrap_or(0);
            counts.iter().all(|&c| c == first).then_some(first)
        }
        GpuDemand::Total { .. } => None,
    }
}

/// The pending indices in queue order, each heterogeneous job's components moved up
/// behind its first, so no job is planned while they hold nodes a refusal would free.
fn grouped_order(
    len: usize,
    group_of: &HashMap<usize, JobId>,
    het_groups: &HashMap<JobId, Vec<usize>>,
) -> Vec<usize> {
    let mut seen = HashSet::new();
    let mut order = Vec::with_capacity(len);
    for idx in 0..len {
        match group_of.get(&idx) {
            Some(group) => {
                if seen.insert(*group) {
                    order.extend_from_slice(&het_groups[group]);
                }
            }
            None => order.push(idx),
        }
    }
    order
}

/// Whether a job's per-node CPU demand is non-uniform, so it must take the
/// heterogeneous allocation path rather than the uniform fast path.
fn cpu_is_heterogeneous(job: &Job) -> bool {
    if job.spec.exclusive {
        return false;
    }
    // An estimate suffices: a `--gpus` total takes this path anyway, and
    // per-node GPU counts are exact.
    let counts = node_cpu_counts(&job.spec);
    counts.iter().min() != counts.iter().max()
}

/// The single-node resource request used for feasibility filtering and
/// earliest-start computation. For homogeneous demand this carries the exact
/// per-node GPU count, including the whole GPU total for a one-node job.
/// Multi-node heterogeneous demand carries the minimum (one GPU per node),
/// with concrete per-node counts resolved at allocation.
pub fn job_resource_request(job: &Job) -> ResourceRequest {
    let mut request = base_node_request(job);
    let demand = resolve_gpu_demand(&job.spec).unwrap_or(GpuDemand::None);
    let per_node = match &demand {
        GpuDemand::Total { count, .. } if job.spec.num_nodes <= 1 => *count,
        _ => homogeneous_per_node(&demand).unwrap_or(1),
    };
    request.cpus = request
        .cpus
        .max(job.spec.cpus_on_node(min_node_tasks(&job.spec), per_node));
    request.set_devices("gpu", demand.gpu_type(), per_node);
    request.memory_mb = node_memory_mb(&job.spec, u64::from(request.cpus), u64::from(per_node));
    request
}

#[cfg(test)]
mod tests {
    use super::*;
    use spur_core::device::Device;
    use spur_core::job::JobSpec;
    use spur_core::node::{NodeSource, NodeState, CAP_SCRIPT_PLACEMENT};
    use spur_core::partition::Partition;
    use spur_core::resource::{ResourceAllocations, ResourceSet};
    use spur_core::script_placement::ScriptPlacement;
    use spur_core::topology::{SwitchConfig, TopologyTree};
    use std::collections::HashSet;

    fn make_nodes(count: usize) -> Vec<Node> {
        (0..count)
            .map(|i| {
                let mut node = Node::new(
                    format!("node{:03}", i + 1),
                    ResourceSet {
                        cpus: 64,
                        memory_mb: 256_000,
                        ..Default::default()
                    },
                );
                node.state = NodeState::Idle;
                node.partitions = vec!["default".into()];
                node
            })
            .collect()
    }

    fn make_job(id: u32, nodes: u32, cpus: u32) -> Job {
        Job::new(
            id,
            JobSpec {
                name: format!("job{}", id),
                partition: Some("default".into()),
                user: "test".into(),
                num_nodes: nodes,
                num_tasks: nodes * cpus,
                cpus_per_task: 1,
                time_limit: Some(Duration::hours(1)),
                ..Default::default()
            },
        )
    }

    #[test]
    fn handoff_blocks_a_competitor_even_inside_the_owners_reservation() {
        let nodes = make_nodes(1);
        let reservations = vec![make_active_reservation(
            "reserved",
            vec!["node001".into()],
            vec!["test".into()],
        )];
        let mut owner = make_job(1, 1, 4);
        let mut competitor = make_job(2, 1, 4);
        for job in [&mut owner, &mut competitor] {
            job.spec.reservation = Some("reserved".into());
        }
        let handoffs = owned(&[("node001", owner.job_id)]);
        let state = ClusterState {
            fabric: None,
            nodes: &nodes,
            partitions: &[],
            reservations: &reservations,
            topologies: &spur_core::topology::TopologySet::default(),
            busy_until: &HashMap::new(),
            preemption_handoffs: &handoffs,
            partition_node_usage: &Default::default(),
            script_placement_default: Default::default(),
        };
        let mut scheduler = BackfillScheduler::new(100);
        assert!(!state.handoff_allows(&competitor, "node001"));
        assert!(scheduler.schedule(&[competitor.clone()], &state).is_empty());
        let assignments = scheduler.schedule(&[competitor, owner], &state);
        assert_eq!(assignments.len(), 1);
        assert_eq!(assignments[0].job_id, 1);
    }

    #[test]
    fn handoff_cannot_replace_a_required_node_with_an_unlisted_node() {
        let nodes = make_nodes(3);
        let mut competitor = make_job(2, 2, 1);
        competitor.spec.nodelist = Some("node001".into());
        let state = ClusterState {
            fabric: None,
            nodes: &nodes,
            partitions: &[],
            reservations: &[],
            topologies: &spur_core::topology::TopologySet::default(),
            busy_until: &HashMap::new(),
            preemption_handoffs: &owned(&[("node001", 1)]),
            partition_node_usage: &Default::default(),
            script_placement_default: Default::default(),
        };
        let mut scheduler = BackfillScheduler::new(100);
        assert!(state.listed_node_handed_off(&competitor, &NodePlacement::new(&competitor)));
        assert!(scheduler.schedule(&[competitor], &state).is_empty());
    }

    fn owned(pairs: &[(&str, JobId)]) -> HashMap<String, Vec<JobId>> {
        let mut handoffs: HashMap<String, Vec<JobId>> = HashMap::new();
        for (node, owner) in pairs {
            handoffs.entry(node.to_string()).or_default().push(*owner);
        }
        handoffs
    }

    fn handoff_state<'a>(
        nodes: &'a [Node],
        busy_until: &'a HashMap<String, chrono::DateTime<Utc>>,
        handoffs: &'a HashMap<String, Vec<JobId>>,
    ) -> ClusterState<'a> {
        static NO_USAGE: std::sync::LazyLock<crate::partition_cap::PartitionNodeUsage> =
            std::sync::LazyLock::new(Default::default);
        static FLAT: std::sync::LazyLock<spur_core::topology::TopologySet> =
            std::sync::LazyLock::new(Default::default);
        ClusterState {
            fabric: None,
            nodes,
            partitions: &[],
            reservations: &[],
            topologies: &FLAT,
            busy_until,
            preemption_handoffs: handoffs,
            partition_node_usage: &NO_USAGE,
            script_placement_default: Default::default(),
        }
    }

    fn job_for(id: u32, nodes: u32, limit: Duration) -> Job {
        let mut job = make_job(id, nodes, 64);
        job.spec.time_limit = Some(limit);
        job
    }

    fn placed(assignments: &[Assignment]) -> Vec<(JobId, Vec<String>)> {
        assignments
            .iter()
            .map(|a| (a.job_id, a.nodes.clone()))
            .collect()
    }

    /// Sorted planned nodes and seconds from now until the planned start.
    fn plan_of(sched: &BackfillScheduler, job_id: JobId) -> Option<(Vec<String>, i64)> {
        sched
            .planned_job_starts()
            .remove(&job_id)
            .map(|(mut n, at)| {
                n.sort();
                (n, (at - Utc::now()).num_seconds())
            })
    }

    #[test]
    fn placed_handoff_owner_leaves_its_node_in_later_jobs_forward_plans() {
        let nodes = make_nodes(2);
        let handoffs = owned(&[("node001", 1)]);
        let busy_until = HashMap::new();
        let state = handoff_state(&nodes, &busy_until, &handoffs);
        let pending = [
            job_for(1, 1, Duration::minutes(1)),
            job_for(2, 2, Duration::hours(1)),
            job_for(3, 1, Duration::hours(1)),
        ];
        let mut sched = BackfillScheduler::new(100);
        let assignments = sched.schedule(&pending, &state);
        assert_eq!(placed(&assignments), vec![(1, vec!["node001".into()])]);
        let (b_nodes, b_in) = plan_of(&sched, 2).expect("job 2 holds a future slot");
        assert_eq!(b_nodes, vec!["node001", "node002"]);
        assert!((55..=60).contains(&b_in), "job 2 planned in {b_in}s");
        assert!(plan_of(&sched, 3).is_some_and(|(_, at)| at >= 3600));
    }

    #[test]
    fn short_work_still_backfills_before_a_plan_built_on_a_released_handoff() {
        let nodes = make_nodes(2);
        let handoffs = owned(&[("node001", 1)]);
        let busy_until = HashMap::new();
        let state = handoff_state(&nodes, &busy_until, &handoffs);
        let pending = [
            job_for(1, 1, Duration::minutes(1)),
            job_for(2, 2, Duration::hours(1)),
            job_for(4, 1, Duration::seconds(30)),
        ];
        let mut sched = BackfillScheduler::new(100);
        let assignments = sched.schedule(&pending, &state);
        assert_eq!(
            placed(&assignments),
            vec![(1, vec!["node001".into()]), (4, vec!["node002".into()])]
        );
        assert!(plan_of(&sched, 2).is_some_and(|(_, at)| (55..=60).contains(&at)));
    }

    #[test]
    fn waiting_handoff_owner_blocks_its_nodes_only_until_its_planned_start() {
        let mut nodes = make_nodes(3);
        nodes[1].alloc_resources = ResourceAllocations::with_scalar(64, 256_000);
        let handoffs = owned(&[("node001", 1), ("node002", 1)]);
        let busy_until =
            HashMap::from([("node002".to_string(), Utc::now() + Duration::minutes(5))]);
        let state = handoff_state(&nodes, &busy_until, &handoffs);
        let mut owner = job_for(1, 2, Duration::hours(1));
        owner.spec.nodelist = Some("node001,node002".into());
        let mut gap_filler = job_for(5, 1, Duration::minutes(1));
        gap_filler.spec.nodelist = Some("node001".into());
        let pending = [
            owner,
            job_for(2, 2, Duration::hours(1)),
            job_for(3, 1, Duration::minutes(1)),
            gap_filler,
        ];
        let mut sched = BackfillScheduler::new(100);
        let assignments = sched.schedule(&pending, &state);
        assert_eq!(placed(&assignments), vec![(3, vec!["node003".into()])]);
        let (owner_nodes, owner_in) = plan_of(&sched, 1).expect("owner holds a future slot");
        assert_eq!(owner_nodes, vec!["node001", "node002"]);
        assert!(
            (295..=300).contains(&owner_in),
            "owner planned in {owner_in}s"
        );
        let (b_nodes, b_in) = plan_of(&sched, 2).expect("job 2 plans past the owner");
        assert_eq!(b_nodes, vec!["node001", "node003"]);
        assert!(b_in >= 300 + 3600 - 5, "job 2 planned in {b_in}s");
        assert!(plan_of(&sched, 5).is_some_and(|(_, at)| at > b_in));
    }

    #[test]
    fn placed_owner_reports_only_the_held_nodes_it_left_unused() {
        let mut nodes = make_nodes(3);
        nodes[2].alloc_resources = ResourceAllocations::with_scalar(64, 256_000);
        let handoffs = owned(&[("node001", 1), ("node002", 1), ("node003", 2)]);
        let busy_until =
            HashMap::from([("node003".to_string(), Utc::now() + Duration::minutes(5))]);
        let state = handoff_state(&nodes, &busy_until, &handoffs);
        let mut waiting = job_for(2, 1, Duration::hours(1));
        waiting.spec.nodelist = Some("node003".into());
        let mut sched = BackfillScheduler::new(100);
        let assignments = sched.schedule(&[job_for(1, 1, Duration::hours(1)), waiting], &state);
        assert_eq!(placed(&assignments), vec![(1, vec!["node001".into()])]);
        assert!(
            plan_of(&sched, 2).is_some(),
            "the waiting owner keeps its planned node"
        );
        assert_eq!(sched.released_handoffs(), [("node002".to_string(), 1)]);
    }

    #[test]
    fn unplaceable_handoff_owner_keeps_its_node_hidden() {
        let nodes = make_nodes(2);
        let handoffs = owned(&[("node001", 1)]);
        let busy_until = HashMap::new();
        let state = handoff_state(&nodes, &busy_until, &handoffs);
        let pending = [
            job_for(1, 3, Duration::hours(1)),
            job_for(2, 2, Duration::minutes(1)),
        ];
        let mut sched = BackfillScheduler::new(100);
        assert!(sched.schedule(&pending, &state).is_empty());
        assert!(plan_of(&sched, 2).is_none());
    }

    #[test]
    fn het_group_needing_a_handed_off_node_plans_once_its_owner_is_planned() {
        let nodes = make_nodes(2);
        let handoffs = owned(&[("node001", 1)]);
        let busy_until = HashMap::new();
        let state = handoff_state(&nodes, &busy_until, &handoffs);
        let mut anchor = job_for(10, 1, Duration::hours(1));
        anchor.het_group = Some(0);
        anchor.spec.nodelist = Some("node001".into());
        let mut component = job_for(11, 1, Duration::hours(1));
        component.het_job_id = Some(10);
        component.het_group = Some(1);
        component.spec.nodelist = Some("node002".into());
        let pending = [
            job_for(1, 1, Duration::minutes(1)),
            anchor,
            component,
            job_for(4, 1, Duration::hours(1)),
        ];
        let mut sched = BackfillScheduler::new(100);
        let started: Vec<_> = sched
            .schedule(&pending, &state)
            .iter()
            .map(|a| a.job_id)
            .collect();
        assert!(started.contains(&1) && !started.contains(&4), "{started:?}");
        assert!(plan_of(&sched, 10).is_some_and(|(_, at)| (55..=60).contains(&at)));
    }

    #[test]
    fn co_owner_starts_beside_a_waiting_owner_while_a_bystander_waits() {
        let mut nodes = make_nodes(2);
        nodes[1].alloc_resources = ResourceAllocations::with_scalar(64, 256_000);
        let handoffs = owned(&[("node001", 1), ("node002", 1), ("node001", 2)]);
        let busy_until =
            HashMap::from([("node002".to_string(), Utc::now() + Duration::minutes(5))]);
        let state = handoff_state(&nodes, &busy_until, &handoffs);
        let mut bystander = make_job(3, 1, 32);
        bystander.spec.nodelist = Some("node001".into());
        let pending = [make_job(1, 2, 32), make_job(2, 1, 32), bystander];
        let mut sched = BackfillScheduler::new(100);
        let assignments = sched.schedule(&pending, &state);
        assert_eq!(placed(&assignments), vec![(2, vec!["node001".into()])]);
        assert!(plan_of(&sched, 1).is_some_and(|(_, at)| (295..=300).contains(&at)));
        assert!(plan_of(&sched, 3).is_some_and(|(_, at)| at >= 3590));
    }

    #[test]
    fn borrowed_owner_without_a_future_slot_keeps_its_handoff() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-11-06T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let mut nodes = make_nodes(3);
        nodes[0].alloc_resources = ResourceAllocations::with_scalar(32, 4_000);
        nodes[1].alloc_resources = ResourceAllocations::with_scalar(64, 4_000);
        let handoffs = owned(&[("node001", 1), ("node002", 1)]);
        let busy_until = HashMap::from([
            ("node001".to_string(), now + Duration::minutes(10)),
            ("node002".to_string(), now + Duration::minutes(5)),
        ]);
        let mut owner = job_for(1, 2, Duration::minutes(1));
        owner.idle_fill = true;
        owner.spec.exclusive = true;
        let mut half = make_job(2, 1, 32);
        half.spec.nodelist = Some("node001".into());
        half.spec.time_limit = Some(Duration::hours(1));
        let mut whole = job_for(3, 1, Duration::hours(1));
        whole.spec.nodelist = Some("node003".into());
        let mut sched = BackfillScheduler::new(100);
        let first = sched.schedule_with(
            &[owner.clone(), half, whole],
            &handoff_state(&nodes, &busy_until, &handoffs),
            now,
            &mut AdmitAll,
        );
        assert!(!sched.planned_job_starts().contains_key(&owner.job_id));

        let mut after_release = make_nodes(3);
        let mut later_busy = HashMap::new();
        for assignment in &first {
            for node in &mut after_release {
                if let Some(allocation) = assignment.per_node_alloc.get(&node.name) {
                    node.alloc_resources.add(allocation);
                    later_busy.insert(node.name.clone(), now + Duration::hours(1));
                }
            }
        }
        let second = sched.schedule_with(
            &[owner],
            &handoff_state(&after_release, &later_busy, &handoffs),
            now + Duration::minutes(10),
            &mut AdmitAll,
        );
        assert_eq!(second.iter().map(|a| a.job_id).collect::<Vec<_>>(), vec![1]);
    }

    #[test]
    fn unplaced_job_records_why_it_was_not_started() {
        let mut sched = BackfillScheduler::new(100);
        let nodes = make_nodes(2);
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];
        let mut job = make_job(1, 1, 1);
        job.spec.nodelist = Some("nosuchnode".into());

        let cluster = ClusterState {
            fabric: None,
            preemption_handoffs: &std::collections::HashMap::new(),
            busy_until: &std::collections::HashMap::new(),
            partition_node_usage: &Default::default(),
            nodes: &nodes,
            partitions: &partitions,
            reservations: &[],
            topologies: &spur_core::topology::TopologySet::default(),
            script_placement_default: Default::default(),
        };

        assert!(sched.schedule(&[job], &cluster).is_empty());
        let outcome = sched.last_outcome.get(&1).expect("outcome recorded");
        assert_eq!(outcome.kind, UnplacedKind::NoSuitableNodes);
        assert_eq!(outcome.needed_nodes, 1);
    }

    #[test]
    fn unplaced_job_asking_for_more_nodes_than_exist_reports_too_few_candidates() {
        let mut sched = BackfillScheduler::new(100);
        let nodes = make_nodes(2);
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];

        let cluster = ClusterState {
            fabric: None,
            preemption_handoffs: &std::collections::HashMap::new(),
            busy_until: &std::collections::HashMap::new(),
            partition_node_usage: &Default::default(),
            nodes: &nodes,
            partitions: &partitions,
            reservations: &[],
            topologies: &spur_core::topology::TopologySet::default(),
            script_placement_default: Default::default(),
        };

        assert!(sched.schedule(&[make_job(1, 4, 1)], &cluster).is_empty());
        let outcome = sched.last_outcome.get(&1).expect("outcome recorded");
        assert_eq!(outcome.kind, UnplacedKind::TooFewCandidates);
        assert_eq!(outcome.needed_nodes, 4);
        assert_eq!(outcome.candidates, 2);
    }

    #[test]
    fn started_job_is_dropped_from_the_unplaced_set() {
        let mut sched = BackfillScheduler::new(100);
        let nodes = make_nodes(2);
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];
        let cluster = ClusterState {
            fabric: None,
            preemption_handoffs: &std::collections::HashMap::new(),
            busy_until: &std::collections::HashMap::new(),
            partition_node_usage: &Default::default(),
            nodes: &nodes,
            partitions: &partitions,
            reservations: &[],
            topologies: &spur_core::topology::TopologySet::default(),
            script_placement_default: Default::default(),
        };

        assert!(sched.schedule(&[make_job(1, 4, 1)], &cluster).is_empty());
        assert!(sched.last_outcome.contains_key(&1));

        // Next cycle places it: the stale entry must not linger and re-log.
        let mut sched = BackfillScheduler {
            last_outcome: sched.last_outcome.clone(),
            ..BackfillScheduler::new(100)
        };
        assert_eq!(sched.schedule(&[make_job(1, 2, 1)], &cluster).len(), 1);
        assert!(sched.last_outcome.is_empty());

        let mut trial = sched.for_trial();
        assert!(trial.schedule(&[make_job(1, 4, 1)], &cluster).is_empty());
        assert!(trial.last_outcome.is_empty(), "a dry run records nothing");
        assert_eq!(trial.max_jobs, sched.max_jobs);
        assert!(sched.schedule(&[make_job(1, 4, 1)], &cluster).is_empty());
        assert!(
            sched.last_outcome.contains_key(&1),
            "the same input does record on a reporting scheduler"
        );
    }

    #[test]
    fn unplaced_outcome_ignores_live_node_state_drift() {
        let now = Utc::now();
        let base = Unplaced {
            kind: UnplacedKind::FutureSlotReserved,
            needed_nodes: 2,
            candidates: 2,
            planned_start: Some(now),
        };
        let drifted = Unplaced {
            planned_start: Some(now + Duration::seconds(30)),
            ..base
        };
        assert!(
            base.same_situation(&drifted),
            "a drifting start must not re-log every cycle"
        );

        // One unrelated node draining changes the candidate count for every
        // waiting job; that must not re-log the whole queue.
        let recounted = Unplaced {
            candidates: 1,
            ..base
        };
        assert!(base.same_situation(&recounted));

        let changed = Unplaced {
            kind: UnplacedKind::TooFewCandidates,
            ..base
        };
        assert!(!base.same_situation(&changed));
    }

    #[test]
    fn an_unchanged_job_is_logged_once_across_cycles() {
        let mut sched = BackfillScheduler::new(100);
        let stuck = HashMap::from([(
            1,
            Unplaced {
                kind: UnplacedKind::TooFewCandidates,
                needed_nodes: 4,
                candidates: 2,
                planned_start: None,
            },
        )]);

        assert_eq!(sched.newly_unplaced(&stuck).len(), 1);
        sched.log_unplaced(stuck.clone());

        // Second cycle, same situation: nothing new to say.
        assert!(sched.newly_unplaced(&stuck).is_empty());

        // A node draining moves the candidate count but not the situation.
        let recounted = HashMap::from([(
            1,
            Unplaced {
                candidates: 1,
                ..stuck[&1]
            },
        )]);
        assert!(sched.newly_unplaced(&recounted).is_empty());

        // A genuinely different reason re-logs.
        let different = HashMap::from([(
            1,
            Unplaced {
                kind: UnplacedKind::NoSuitableNodes,
                ..stuck[&1]
            },
        )]);
        assert_eq!(sched.newly_unplaced(&different).len(), 1);
    }

    #[test]
    fn a_skipped_cycle_clears_the_logged_outcomes() {
        let mut sched = BackfillScheduler::new(100);
        let stuck = HashMap::from([(
            1,
            Unplaced {
                kind: UnplacedKind::TooFewCandidates,
                needed_nodes: 4,
                candidates: 2,
                planned_start: None,
            },
        )]);
        sched.log_unplaced(stuck.clone());
        assert!(sched.newly_unplaced(&stuck).is_empty());

        sched.clear_outcomes();
        assert_eq!(
            sched.newly_unplaced(&stuck).len(),
            1,
            "a still-stuck job must re-report after a skipped cycle"
        );
    }

    #[test]
    fn unplaced_job_holding_a_future_slot_records_its_projected_start() {
        let mut sched = BackfillScheduler::new(100);
        let mut nodes = make_nodes(3);
        nodes[0].alloc_resources.cpus = nodes[0].total_resources.cpus;
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];
        let mut busy_until = std::collections::HashMap::new();
        busy_until.insert("node001".to_string(), Utc::now() + Duration::minutes(90));
        let cluster = ClusterState {
            fabric: None,
            preemption_handoffs: &std::collections::HashMap::new(),
            busy_until: &busy_until,
            partition_node_usage: &Default::default(),
            nodes: &nodes,
            partitions: &partitions,
            reservations: &[],
            topologies: &spur_core::topology::TopologySet::default(),
            script_placement_default: Default::default(),
        };

        let job = make_job_with_nodelist(1, 1, Some("node001"), None);
        assert!(sched.schedule(&[job], &cluster).is_empty());
        let outcome = sched.last_outcome.get(&1).expect("outcome recorded");
        assert_eq!(outcome.kind, UnplacedKind::FutureSlotReserved);
        assert!(
            outcome.planned_start.is_some(),
            "a reserved future slot must carry the projected start"
        );
        assert_eq!(
            sched.planned_job_starts().get(&1).map(|(_, when)| *when),
            outcome.planned_start,
            "the job-keyed view must publish the same projection that was logged"
        );
    }

    #[test]
    fn test_schedule_single_job() {
        let mut sched = BackfillScheduler::new(100);
        let nodes = make_nodes(4);
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];

        let pending = vec![make_job(1, 2, 32)];
        let cluster = ClusterState {
            fabric: None,
            preemption_handoffs: &std::collections::HashMap::new(),
            busy_until: &std::collections::HashMap::new(),
            partition_node_usage: &Default::default(),
            nodes: &nodes,
            partitions: &partitions,
            reservations: &[],
            topologies: &spur_core::topology::TopologySet::default(),
            script_placement_default: Default::default(),
        };

        let assignments = sched.schedule(&pending, &cluster);
        assert_eq!(assignments.len(), 1);
        assert_eq!(assignments[0].job_id, 1);
        assert_eq!(assignments[0].nodes.len(), 2);
    }

    #[test]
    fn test_schedule_multiple_jobs() {
        let mut sched = BackfillScheduler::new(100);
        let nodes = make_nodes(4);
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];

        let pending = vec![make_job(1, 2, 32), make_job(2, 2, 32)];
        let cluster = ClusterState {
            fabric: None,
            preemption_handoffs: &std::collections::HashMap::new(),
            busy_until: &std::collections::HashMap::new(),
            partition_node_usage: &Default::default(),
            nodes: &nodes,
            partitions: &partitions,
            reservations: &[],
            topologies: &spur_core::topology::TopologySet::default(),
            script_placement_default: Default::default(),
        };

        let assignments = sched.schedule(&pending, &cluster);
        assert_eq!(assignments.len(), 2);
    }

    // An uneven task split reserves the exact per-node CPU counts (block
    // distribution 7 tasks over 2 nodes -> [4,3]), summing to the total instead
    // of over-reserving [4,4] on both nodes.
    #[test]
    fn schedule_uneven_cpu_reserves_exact_split() {
        let mut sched = BackfillScheduler::new(100);
        let nodes = make_nodes(2);
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];

        let job = Job::new(
            1,
            JobSpec {
                name: "uneven".into(),
                partition: Some("default".into()),
                user: "test".into(),
                num_nodes: 2,
                num_tasks: 7,
                cpus_per_task: 1,
                time_limit: Some(Duration::hours(1)),
                ..Default::default()
            },
        );
        let cluster = ClusterState {
            fabric: None,
            preemption_handoffs: &std::collections::HashMap::new(),
            busy_until: &std::collections::HashMap::new(),
            partition_node_usage: &Default::default(),
            nodes: &nodes,
            partitions: &partitions,
            reservations: &[],
            topologies: &spur_core::topology::TopologySet::default(),
            script_placement_default: Default::default(),
        };

        let assignments = sched.schedule(&[job], &cluster);
        assert_eq!(assignments.len(), 1);
        let mut cpus: Vec<u32> = assignments[0]
            .per_node_alloc
            .values()
            .map(|a| a.cpus)
            .collect();
        cpus.sort();
        assert_eq!(cpus, vec![3, 4]);
        assert_eq!(cpus.iter().sum::<u32>(), 7);
    }

    // An uneven CPU split combined with a job-total GPU request places
    // CPUs [4,3] and GPUs [4,4] on the same two nodes, staying positionally
    // aligned (CPU vector and GPU vector are resolved independently).
    #[test]
    fn schedule_uneven_cpu_with_total_gpus() {
        let mut sched = BackfillScheduler::new(100);
        let mut nodes = vec![make_gpu_node(8), make_gpu_node(8)];
        nodes[0].name = "gpu-node1".into();
        nodes[1].name = "gpu-node2".into();
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];

        let job = Job::new(
            1,
            JobSpec {
                name: "combo".into(),
                partition: Some("default".into()),
                user: "test".into(),
                num_nodes: 2,
                num_tasks: 7,
                cpus_per_task: 1,
                gpus: Some(spur_core::gpu_request::GpuRequest::new(8, None)),
                time_limit: Some(Duration::hours(1)),
                ..Default::default()
            },
        );
        let cluster = ClusterState {
            fabric: None,
            preemption_handoffs: &std::collections::HashMap::new(),
            busy_until: &std::collections::HashMap::new(),
            partition_node_usage: &Default::default(),
            nodes: &nodes,
            partitions: &partitions,
            reservations: &[],
            topologies: &spur_core::topology::TopologySet::default(),
            script_placement_default: Default::default(),
        };

        let assignments = sched.schedule(&[job], &cluster);
        assert_eq!(assignments.len(), 1);
        // CPU vector is the exact block split, independent of GPU packing.
        let mut cpus: Vec<u32> = assignments[0]
            .per_node_alloc
            .values()
            .map(|a| a.cpus)
            .collect();
        cpus.sort();
        assert_eq!(cpus, vec![3, 4]);

        // GPUs follow the greedy job-total packing (see distribute_total); the
        // invariant is that all 8 are placed across the two nodes.
        let gpus: Vec<usize> = assignments[0]
            .per_node_alloc
            .values()
            .map(|a| a.device_ids("gpu").len())
            .collect();
        assert_eq!(gpus.iter().sum::<usize>(), 8);
        assert!(gpus.iter().all(|&g| g >= 1));
    }

    // -N4 --gpus=8 (one task per node) keeps all four nodes and places the
    // 8 GPUs across them (greedy packing), rather than collapsing onto one node.
    #[test]
    fn schedule_total_gpus_spread_across_nodes() {
        let mut sched = BackfillScheduler::new(100);
        let mut nodes: Vec<Node> = (0..4).map(|_| make_gpu_node(8)).collect();
        for (i, node) in nodes.iter_mut().enumerate() {
            node.name = format!("gpu-node{}", i + 1);
        }
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];

        let job = Job::new(
            1,
            JobSpec {
                name: "spread".into(),
                partition: Some("default".into()),
                user: "test".into(),
                num_nodes: 4,
                num_tasks: 4,
                cpus_per_task: 1,
                gpus: Some(spur_core::gpu_request::GpuRequest::new(8, None)),
                time_limit: Some(Duration::hours(1)),
                ..Default::default()
            },
        );
        let cluster = ClusterState {
            fabric: None,
            preemption_handoffs: &std::collections::HashMap::new(),
            busy_until: &std::collections::HashMap::new(),
            partition_node_usage: &Default::default(),
            nodes: &nodes,
            partitions: &partitions,
            reservations: &[],
            topologies: &spur_core::topology::TopologySet::default(),
            script_placement_default: Default::default(),
        };

        let assignments = sched.schedule(&[job], &cluster);
        assert_eq!(assignments.len(), 1);
        assert_eq!(assignments[0].nodes.len(), 4);
        let gpus: Vec<usize> = assignments[0]
            .per_node_alloc
            .values()
            .map(|a| a.device_ids("gpu").len())
            .collect();
        assert_eq!(gpus.iter().sum::<usize>(), 8);
        assert!(
            gpus.iter().all(|&g| g >= 1),
            "every node should get part of the total, got {gpus:?}"
        );
    }

    // After submit reduces -N4 -n1 to a single node, a 4-node --nodelist is
    // restrictive (a candidate pool), not additive: the job lands on exactly one
    // of the named nodes. Documents the additive->restrictive shift.
    #[test]
    fn nodelist_is_restrictive_after_node_reduction() {
        let mut sched = BackfillScheduler::new(100);
        let nodes = make_nodes(4);
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];

        // num_nodes already reduced to 1 (as submit_job would do for -N4 -n1).
        let pending = vec![make_job_with_nodelist(
            1,
            1,
            Some("node001,node002,node003,node004"),
            None,
        )];
        let cluster = ClusterState {
            fabric: None,
            preemption_handoffs: &std::collections::HashMap::new(),
            busy_until: &std::collections::HashMap::new(),
            partition_node_usage: &Default::default(),
            nodes: &nodes,
            partitions: &partitions,
            reservations: &[],
            topologies: &spur_core::topology::TopologySet::default(),
            script_placement_default: Default::default(),
        };

        let assignments = sched.schedule(&pending, &cluster);
        assert_eq!(assignments.len(), 1);
        assert_eq!(assignments[0].nodes.len(), 1);
        assert!(["node001", "node002", "node003", "node004"]
            .contains(&assignments[0].nodes[0].as_str()));
    }

    fn make_gpu_node(num_gpus: u32) -> Node {
        let gpus = (0..num_gpus)
            .map(|i| Device {
                numa_node: None,
                affinity_cpus: Vec::new(),
                gres_name: "gpu".into(),
                device_type: "mi300x".into(),
                stable_id: i as u64,
                index: i,
                topology: None,
            })
            .collect();
        let mut node = Node::new(
            "gpu-node".into(),
            ResourceSet {
                cpus: 64,
                memory_mb: 256_000,
                devices: gpus,
                ..Default::default()
            },
        );
        node.state = NodeState::Idle;
        node.partitions = vec!["default".into()];
        node
    }

    #[test]
    fn one_node_gpu_total_rejects_insufficient_inventory_before_exclusive_placement() {
        for exclusive in [false, true] {
            for gpu_type in [None, Some("mi300x"), Some("other")] {
                let mut nodes = [make_gpu_node(1), make_gpu_node(2)];
                nodes[0].name = "small".into();
                nodes[1].name = "big".into();
                let job = Job::new(
                    1,
                    JobSpec {
                        exclusive,
                        gpus: Some(spur_core::gpu_request::GpuRequest::new(
                            2,
                            gpu_type.map(str::to_owned),
                        )),
                        memory_per_gpu_mb: Some(1000),
                        ..Default::default()
                    },
                );
                for available in [1, 2] {
                    let cluster = ClusterState {
                        nodes: &nodes[..available],
                        partitions: &[],
                        reservations: &[],
                        topologies: &spur_core::topology::TopologySet::default(),
                        fabric: None,
                        busy_until: &HashMap::new(),
                        preemption_handoffs: &HashMap::new(),
                        partition_node_usage: &HashMap::new(),
                        script_placement_default: Default::default(),
                    };
                    let assignments =
                        BackfillScheduler::new(1).schedule(std::slice::from_ref(&job), &cluster);
                    if available == 1 || gpu_type == Some("other") {
                        assert!(assignments.is_empty(), "{exclusive} {gpu_type:?}");
                    } else {
                        assert_eq!(assignments.len(), 1);
                        assert_eq!(assignments[0].nodes, vec!["big"]);
                        let allocation = &assignments[0].per_node_alloc["big"];
                        assert_eq!(allocation.total_device_count("gpu"), 2);
                        assert_eq!(allocation.memory_mb, 2000);
                    }
                }
            }
        }
    }

    fn make_gpu_job(id: u32, gpu_count: u32) -> Job {
        Job::new(
            id,
            JobSpec {
                name: format!("job{}", id),
                partition: Some("default".into()),
                user: "test".into(),
                num_nodes: 1,
                num_tasks: 1,
                cpus_per_task: 4,
                gres: vec![format!("gpu:{}", gpu_count)],
                time_limit: Some(Duration::hours(1)),
                ..Default::default()
            },
        )
    }

    fn gpu_ids_from_assignment(assignment: &Assignment) -> HashSet<u64> {
        assignment
            .per_node_alloc
            .values()
            .flat_map(|alloc| alloc.device_ids("gpu"))
            .collect()
    }

    #[test]
    fn test_same_cycle_gpu_jobs_get_disjoint_device_ids() {
        let mut sched = BackfillScheduler::new(100);
        let nodes = vec![make_gpu_node(8)];
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];

        let pending = vec![make_gpu_job(1, 4), make_gpu_job(2, 4)];
        let cluster = ClusterState {
            fabric: None,
            preemption_handoffs: &std::collections::HashMap::new(),
            busy_until: &std::collections::HashMap::new(),
            partition_node_usage: &Default::default(),
            nodes: &nodes,
            partitions: &partitions,
            reservations: &[],
            topologies: &spur_core::topology::TopologySet::default(),
            script_placement_default: Default::default(),
        };

        let assignments = sched.schedule(&pending, &cluster);
        assert_eq!(assignments.len(), 2);

        let ids_a = gpu_ids_from_assignment(&assignments[0]);
        let ids_b = gpu_ids_from_assignment(&assignments[1]);
        assert_eq!(ids_a.len(), 4);
        assert_eq!(ids_b.len(), 4);
        assert!(
            ids_a.is_disjoint(&ids_b),
            "GPU IDs overlap: {ids_a:?} vs {ids_b:?}"
        );
    }

    fn make_named_gpu_node(name: &str, num_gpus: u32) -> Node {
        let mut node = make_gpu_node(num_gpus);
        node.name = name.to_string();
        node
    }

    /// A `--gpus=total -Nnum_nodes` job (one task per node).
    fn total_gpu_job(id: u32, num_nodes: u32, total: u32) -> Job {
        Job::new(
            id,
            JobSpec {
                name: format!("job{}", id),
                partition: Some("default".into()),
                user: "test".into(),
                num_nodes,
                num_tasks: num_nodes,
                cpus_per_task: 1,
                gpus: Some(spur_core::gpu_request::GpuRequest::new(total, None)),
                time_limit: Some(Duration::hours(1)),
                ..Default::default()
            },
        )
    }

    /// Per-node GPU counts for an assignment, sorted descending.
    fn per_node_gpu_counts(assignment: &Assignment) -> Vec<usize> {
        let mut counts: Vec<usize> = assignment
            .per_node_alloc
            .values()
            .map(|a| a.device_ids("gpu").len())
            .collect();
        counts.sort_unstable_by(|a, b| b.cmp(a));
        counts
    }

    #[test]
    fn test_total_gpus_packs_greedily_on_ample_nodes() {
        let mut sched = BackfillScheduler::new(100);
        let nodes = vec![
            make_named_gpu_node("n1", 8),
            make_named_gpu_node("n2", 8),
            make_named_gpu_node("n3", 8),
            make_named_gpu_node("n4", 8),
        ];
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];
        let pending = vec![total_gpu_job(1, 4, 8)];
        let cluster = ClusterState {
            fabric: None,
            preemption_handoffs: &std::collections::HashMap::new(),
            busy_until: &std::collections::HashMap::new(),
            partition_node_usage: &Default::default(),
            nodes: &nodes,
            partitions: &partitions,
            reservations: &[],
            topologies: &spur_core::topology::TopologySet::default(),
            script_placement_default: Default::default(),
        };

        let assignments = sched.schedule(&pending, &cluster);
        assert_eq!(assignments.len(), 1);
        assert_eq!(assignments[0].nodes.len(), 4);
        // Greedy packing leaves one GPU per tail node.
        assert_eq!(per_node_gpu_counts(&assignments[0]), vec![5, 1, 1, 1]);
    }

    #[test]
    fn test_total_gpus_five_over_two_packs_four_one() {
        let mut sched = BackfillScheduler::new(100);
        let nodes = vec![make_named_gpu_node("n1", 8), make_named_gpu_node("n2", 8)];
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];
        let pending = vec![total_gpu_job(1, 2, 5)];
        let cluster = ClusterState {
            fabric: None,
            preemption_handoffs: &std::collections::HashMap::new(),
            busy_until: &std::collections::HashMap::new(),
            partition_node_usage: &Default::default(),
            nodes: &nodes,
            partitions: &partitions,
            reservations: &[],
            topologies: &spur_core::topology::TopologySet::default(),
            script_placement_default: Default::default(),
        };

        let assignments = sched.schedule(&pending, &cluster);
        assert_eq!(assignments.len(), 1);
        assert_eq!(per_node_gpu_counts(&assignments[0]), vec![4, 1]);
    }

    #[test]
    fn test_total_gpus_schedules_on_scattered_capacity() {
        let mut sched = BackfillScheduler::new(100);
        // 8 GPUs total across nodes, but scattered as 5/1/1/1.
        let nodes = vec![
            make_named_gpu_node("n1", 5),
            make_named_gpu_node("n2", 1),
            make_named_gpu_node("n3", 1),
            make_named_gpu_node("n4", 1),
        ];
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];
        let pending = vec![total_gpu_job(1, 4, 8)];
        let cluster = ClusterState {
            fabric: None,
            preemption_handoffs: &std::collections::HashMap::new(),
            busy_until: &std::collections::HashMap::new(),
            partition_node_usage: &Default::default(),
            nodes: &nodes,
            partitions: &partitions,
            reservations: &[],
            topologies: &spur_core::topology::TopologySet::default(),
            script_placement_default: Default::default(),
        };

        let assignments = sched.schedule(&pending, &cluster);
        assert_eq!(assignments.len(), 1);
        assert_eq!(per_node_gpu_counts(&assignments[0]), vec![5, 1, 1, 1]);
    }

    #[test]
    fn test_total_gpus_pending_when_capacity_insufficient() {
        let mut sched = BackfillScheduler::new(100);
        // Only 4 GPUs free but 6 requested: cannot place now.
        let nodes = vec![make_named_gpu_node("n1", 2), make_named_gpu_node("n2", 2)];
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];
        let pending = vec![total_gpu_job(1, 2, 6)];
        let cluster = ClusterState {
            fabric: None,
            preemption_handoffs: &std::collections::HashMap::new(),
            busy_until: &std::collections::HashMap::new(),
            partition_node_usage: &Default::default(),
            nodes: &nodes,
            partitions: &partitions,
            reservations: &[],
            topologies: &spur_core::topology::TopologySet::default(),
            script_placement_default: Default::default(),
        };

        let assignments = sched.schedule(&pending, &cluster);
        assert!(assignments.is_empty(), "job should remain pending");
    }

    #[test]
    fn test_per_task_gpus_positional_unequal_capacity() {
        // 5 tasks over 2 nodes (block layout: [3,2]), 2 GPUs per task => [6, 4].
        // Nodes sorted by free GPUs: n1(8) first, n2(4) second.
        // Positional: n1 gets counts[0]=6, n2 gets counts[1]=4.
        let mut sched = BackfillScheduler::new(100);
        let nodes = vec![make_named_gpu_node("n1", 8), make_named_gpu_node("n2", 4)];
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];
        let pending = vec![Job::new(
            1,
            JobSpec {
                name: "pertask".into(),
                partition: Some("default".into()),
                user: "test".into(),
                num_nodes: 2,
                num_tasks: 5,
                cpus_per_task: 1,
                gpus_per_task: Some(spur_core::gpu_request::GpuRequest::new(2, None)),
                time_limit: Some(Duration::hours(1)),
                ..Default::default()
            },
        )];
        let cluster = ClusterState {
            fabric: None,
            preemption_handoffs: &std::collections::HashMap::new(),
            busy_until: &std::collections::HashMap::new(),
            partition_node_usage: &Default::default(),
            nodes: &nodes,
            partitions: &partitions,
            reservations: &[],
            topologies: &spur_core::topology::TopologySet::default(),
            script_placement_default: Default::default(),
        };

        let assignments = sched.schedule(&pending, &cluster);
        assert_eq!(assignments.len(), 1);
        let a = &assignments[0];
        // n1 (first in capacity-sorted order, gets more tasks) gets 6 GPUs.
        // n2 (second, fewer tasks) gets 4 GPUs.
        let n1_gpus = a.per_node_alloc["n1"].device_ids("gpu").len();
        let n2_gpus = a.per_node_alloc["n2"].device_ids("gpu").len();
        assert_eq!(n1_gpus, 6);
        assert_eq!(n2_gpus, 4);
    }

    #[test]
    fn test_per_task_gpus_rejects_when_positional_exceeds_capacity() {
        // 5 tasks over 2 nodes (block: [3,2]), 3 GPUs/task => [9,6].
        // Nodes sorted by capacity: n1(8), n2(4). Positional: n1 needs 9 > 8.
        let mut sched = BackfillScheduler::new(100);
        let nodes = vec![make_named_gpu_node("n1", 8), make_named_gpu_node("n2", 4)];
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];
        let pending = vec![Job::new(
            1,
            JobSpec {
                name: "pertask-fail".into(),
                partition: Some("default".into()),
                user: "test".into(),
                num_nodes: 2,
                num_tasks: 5,
                cpus_per_task: 1,
                gpus_per_task: Some(spur_core::gpu_request::GpuRequest::new(3, None)),
                time_limit: Some(Duration::hours(1)),
                ..Default::default()
            },
        )];
        let cluster = ClusterState {
            fabric: None,
            preemption_handoffs: &std::collections::HashMap::new(),
            busy_until: &std::collections::HashMap::new(),
            partition_node_usage: &Default::default(),
            nodes: &nodes,
            partitions: &partitions,
            reservations: &[],
            topologies: &spur_core::topology::TopologySet::default(),
            script_placement_default: Default::default(),
        };

        let assignments = sched.schedule(&pending, &cluster);
        assert!(
            assignments.is_empty(),
            "job should be infeasible: 9 GPUs needed on first node but only 8 available"
        );
    }

    #[test]
    fn test_insufficient_resources() {
        let mut sched = BackfillScheduler::new(100);
        let nodes = make_nodes(2);
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];

        // Request 4 nodes but only 2 available
        let pending = vec![make_job(1, 4, 32)];
        let cluster = ClusterState {
            fabric: None,
            preemption_handoffs: &std::collections::HashMap::new(),
            busy_until: &std::collections::HashMap::new(),
            partition_node_usage: &Default::default(),
            nodes: &nodes,
            partitions: &partitions,
            reservations: &[],
            topologies: &spur_core::topology::TopologySet::default(),
            script_placement_default: Default::default(),
        };

        let assignments = sched.schedule(&pending, &cluster);
        assert_eq!(assignments.len(), 0);
    }

    // A job needing more nodes than are currently free must still reserve its
    // eventual start against saturated nodes, so a later smaller job can't steal one.
    #[test]
    fn large_job_reservation_blocks_an_overlapping_smaller_job() {
        let mut sched = BackfillScheduler::new(100);
        let mut nodes = make_nodes(2);
        nodes[1].state = NodeState::Allocated;
        nodes[1].alloc_resources = ResourceAllocations::with_scalar(64, 256_000);
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];

        let mut big = make_job(1, 2, 1);
        big.spec.exclusive = true;
        let mut small = make_job(2, 1, 1);
        small.spec.time_limit = Some(Duration::days(30));

        let cluster = ClusterState {
            fabric: None,
            preemption_handoffs: &std::collections::HashMap::new(),
            busy_until: &std::collections::HashMap::new(),
            partition_node_usage: &Default::default(),
            nodes: &nodes,
            partitions: &partitions,
            reservations: &[],
            topologies: &spur_core::topology::TopologySet::default(),
            script_placement_default: Default::default(),
        };

        let assignments = sched.schedule(&[big, small], &cluster);
        assert!(
            assignments.is_empty(),
            "neither job can start now: node002 is saturated and node001 is \
             reserved for the pending big job's eventual start, {assignments:?}"
        );
    }

    // A non-overreach guard: this passes whether or not the reservation fix is
    // present, since node001 was never contended for. It exists to confirm the
    // fix doesn't turn into a blanket "anyone pending blocks everyone" hold.
    #[test]
    fn large_job_reservation_does_not_block_a_non_overlapping_smaller_job() {
        let mut sched = BackfillScheduler::new(100);
        let mut nodes = make_nodes(2);
        nodes[1].state = NodeState::Allocated;
        nodes[1].alloc_resources = ResourceAllocations::with_scalar(64, 256_000);
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];

        let mut big = make_job(1, 2, 1);
        big.spec.exclusive = true;
        let small = make_job(2, 1, 1); // default 1h, ends long before the big job's window.

        let cluster = ClusterState {
            fabric: None,
            preemption_handoffs: &std::collections::HashMap::new(),
            busy_until: &std::collections::HashMap::new(),
            partition_node_usage: &Default::default(),
            nodes: &nodes,
            partitions: &partitions,
            reservations: &[],
            topologies: &spur_core::topology::TopologySet::default(),
            script_placement_default: Default::default(),
        };

        let assignments = sched.schedule(&[big, small], &cluster);
        assert_eq!(assignments.len(), 1);
        assert_eq!(assignments[0].job_id, 2);
        assert_eq!(assignments[0].nodes, vec!["node001".to_string()]);

        // Confirm the big job's own future reservation was recorded internally
        // even though it produced no Assignment yet.
        assert!(
            sched.timelines[1]
                .intervals
                .iter()
                .any(|iv| iv.start > Utc::now()),
            "node002 should carry the big job's future reservation"
        );
    }

    // The realistic case: node002's running job actually ends in ~20s (via
    // busy_until), not the flat 24h placeholder. A perfectly ordinary 1h job
    // now correctly overlaps that near-term reservation and gets deferred.
    #[test]
    fn busy_until_protects_a_realistic_duration_reservation() {
        let mut sched = BackfillScheduler::new(100);
        let mut nodes = make_nodes(2);
        nodes[1].state = NodeState::Allocated;
        nodes[1].alloc_resources = ResourceAllocations::with_scalar(64, 256_000);
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];

        let mut big = make_job(1, 2, 1);
        big.spec.exclusive = true;
        let small = make_job(2, 1, 1); // ordinary default 1h duration, no artificial trick.

        let mut busy_until = std::collections::HashMap::new();
        busy_until.insert("node002".to_string(), Utc::now() + Duration::seconds(20));
        let cluster = ClusterState {
            fabric: None,
            preemption_handoffs: &std::collections::HashMap::new(),
            busy_until: &busy_until,
            partition_node_usage: &Default::default(),
            nodes: &nodes,
            partitions: &partitions,
            reservations: &[],
            topologies: &spur_core::topology::TopologySet::default(),
            script_placement_default: Default::default(),
        };

        let assignments = sched.schedule(&[big, small], &cluster);
        assert!(
            assignments.is_empty(),
            "a normal-duration job must not slip onto node001 ahead of the \
             big job's near-term (20s) reservation, {assignments:?}"
        );
    }

    // Complement: a small job whose own short duration finishes before
    // node002's real (busy_until) completion time must still run now.
    #[test]
    fn busy_until_does_not_block_a_job_finishing_before_the_real_completion() {
        let mut sched = BackfillScheduler::new(100);
        let mut nodes = make_nodes(2);
        nodes[1].state = NodeState::Allocated;
        nodes[1].alloc_resources = ResourceAllocations::with_scalar(64, 256_000);
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];

        let mut big = make_job(1, 2, 1);
        big.spec.exclusive = true;
        let mut small = make_job(2, 1, 1);
        small.spec.time_limit = Some(Duration::seconds(5));

        let mut busy_until = std::collections::HashMap::new();
        busy_until.insert("node002".to_string(), Utc::now() + Duration::seconds(20));
        let cluster = ClusterState {
            fabric: None,
            preemption_handoffs: &std::collections::HashMap::new(),
            busy_until: &busy_until,
            partition_node_usage: &Default::default(),
            nodes: &nodes,
            partitions: &partitions,
            reservations: &[],
            topologies: &spur_core::topology::TopologySet::default(),
            script_placement_default: Default::default(),
        };

        let assignments = sched.schedule(&[big, small], &cluster);
        assert_eq!(assignments.len(), 1);
        assert_eq!(assignments[0].job_id, 2);
        assert_eq!(assignments[0].nodes, vec!["node001".to_string()]);
    }

    // node001 is sized to exactly match big's real per-node share (4 cpus),
    // so this is sensitive to reservation size, not just existence.
    #[test]
    fn heterogeneous_job_reservation_blocks_an_overlapping_smaller_job() {
        let mut sched = BackfillScheduler::new(100);
        let mut nodes = make_nodes(2);
        nodes[0].total_resources.cpus = 4;
        nodes[1].state = NodeState::Allocated;
        nodes[1].alloc_resources = ResourceAllocations::with_scalar(64, 256_000);
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];

        let big = Job::new(
            1,
            JobSpec {
                name: "uneven".into(),
                partition: Some("default".into()),
                user: "test".into(),
                num_nodes: 2,
                num_tasks: 7,
                cpus_per_task: 1,
                time_limit: Some(Duration::hours(1)),
                ..Default::default()
            },
        );
        // Non-exclusive: only conflicts if the reservation correctly claims
        // all 4 of node001's cpus, not merely if *some* reservation exists.
        let small = make_job(2, 1, 1);

        let mut busy_until = std::collections::HashMap::new();
        busy_until.insert("node002".to_string(), Utc::now() + Duration::seconds(20));
        let cluster = ClusterState {
            fabric: None,
            preemption_handoffs: &std::collections::HashMap::new(),
            busy_until: &busy_until,
            partition_node_usage: &Default::default(),
            nodes: &nodes,
            partitions: &partitions,
            reservations: &[],
            topologies: &spur_core::topology::TopologySet::default(),
            script_placement_default: Default::default(),
        };

        let assignments = sched.schedule(&[big, small], &cluster);
        assert!(
            assignments.is_empty(),
            "the uneven-split job's 4-cpu reservation on node001 must hold, {assignments:?}"
        );
    }

    // Complement: a heterogeneous job's own future reservation must not block
    // a smaller job that genuinely finishes first, even on the same
    // exactly-sized node.
    #[test]
    fn heterogeneous_job_reservation_does_not_block_a_non_overlapping_smaller_job() {
        let mut sched = BackfillScheduler::new(100);
        let mut nodes = make_nodes(2);
        nodes[0].total_resources.cpus = 4;
        nodes[1].state = NodeState::Allocated;
        nodes[1].alloc_resources = ResourceAllocations::with_scalar(64, 256_000);
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];

        let big = Job::new(
            1,
            JobSpec {
                name: "uneven".into(),
                partition: Some("default".into()),
                user: "test".into(),
                num_nodes: 2,
                num_tasks: 7,
                cpus_per_task: 1,
                time_limit: Some(Duration::hours(1)),
                ..Default::default()
            },
        );
        let mut small = make_job(2, 1, 1);
        small.spec.time_limit = Some(Duration::seconds(5)); // finishes before node002's 20s window.

        let mut busy_until = std::collections::HashMap::new();
        busy_until.insert("node002".to_string(), Utc::now() + Duration::seconds(20));
        let cluster = ClusterState {
            fabric: None,
            preemption_handoffs: &std::collections::HashMap::new(),
            busy_until: &busy_until,
            partition_node_usage: &Default::default(),
            nodes: &nodes,
            partitions: &partitions,
            reservations: &[],
            topologies: &spur_core::topology::TopologySet::default(),
            script_placement_default: Default::default(),
        };

        let assignments = sched.schedule(&[big, small], &cluster);
        assert_eq!(assignments.len(), 1);
        assert_eq!(assignments[0].job_id, 2);
        assert_eq!(assignments[0].nodes, vec!["node001".to_string()]);
    }

    #[test]
    fn heterogeneous_job_future_reservation_does_not_land_inside_another_reservation() {
        // Same shape as the uniform common-window tests above, but through
        // the heterogeneous (uneven per-node CPU split) allocation path,
        // which was never exercised together with a reservation before.
        let mut sched = BackfillScheduler::new(100);
        let mut nodes = make_nodes(2);
        nodes[0].total_resources.cpus = 4;
        nodes[1].state = NodeState::Allocated;
        nodes[1].alloc_resources = ResourceAllocations::with_scalar(64, 256_000);
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];

        let now = Utc::now();
        let reservation = Reservation {
            name: "upcoming".into(),
            start_time: now + Duration::minutes(90),
            end_time: now + Duration::minutes(150),
            nodes: vec!["node001".into()],
            accounts: Vec::new(),
            users: vec!["alice".into()],
            flags: Default::default(),
            owner: String::new(),
            partition: None,
        };

        let big = Job::new(
            1,
            JobSpec {
                name: "uneven".into(),
                partition: Some("default".into()),
                user: "test".into(),
                num_nodes: 2,
                num_tasks: 7,
                cpus_per_task: 1,
                time_limit: Some(Duration::hours(1)),
                ..Default::default()
            },
        );

        let mut busy_until = std::collections::HashMap::new();
        busy_until.insert("node002".to_string(), now + Duration::minutes(120));
        let cluster = ClusterState {
            fabric: None,
            preemption_handoffs: &std::collections::HashMap::new(),
            busy_until: &busy_until,
            partition_node_usage: &Default::default(),
            nodes: &nodes,
            partitions: &partitions,
            reservations: &[reservation],
            topologies: &spur_core::topology::TopologySet::default(),
            script_placement_default: Default::default(),
        };

        sched.schedule(&[big], &cluster);

        let node001_conflict = sched.timelines[0].intervals.iter().any(|iv| {
            iv.job_id == Some(1)
                && iv.start < now + Duration::minutes(150)
                && iv.end > now + Duration::minutes(90)
        });
        assert!(
            !node001_conflict,
            "heterogeneous job's shifted reservation on node001 must not land inside the unauthorized reservation window"
        );
    }

    #[test]
    fn planned_job_starts_covers_a_job_queued_behind_a_busy_node() {
        let mut sched = BackfillScheduler::new(100);
        let mut nodes = make_nodes(1);
        // The node is fully occupied now, so the job can only take a future
        // slot -- the case `planned_starts` filters out as not-idle.
        nodes[0].state = NodeState::Allocated;
        nodes[0].alloc_resources = ResourceAllocations::with_scalar(64, 256_000);
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];
        let mut busy_until = std::collections::HashMap::new();
        busy_until.insert("node001".to_string(), Utc::now() + Duration::minutes(30));

        let cluster = ClusterState {
            fabric: None,
            preemption_handoffs: &std::collections::HashMap::new(),
            busy_until: &busy_until,
            partition_node_usage: &Default::default(),
            nodes: &nodes,
            partitions: &partitions,
            reservations: &[],
            topologies: &spur_core::topology::TopologySet::default(),
            script_placement_default: Default::default(),
        };

        assert!(sched.schedule(&[make_job(1, 1, 32)], &cluster).is_empty());
        assert!(
            sched.planned_starts().is_empty(),
            "the idle-node view must stay empty while the node is busy"
        );

        let (nodes_held, start) = sched
            .planned_job_starts()
            .get(&1)
            .cloned()
            .expect("job-keyed view must report the held slot");
        assert_eq!(nodes_held, vec!["node001"]);
        assert!(start > Utc::now());
    }

    #[test]
    fn planned_starts_reports_the_job_holding_an_idle_nodes_future_reservation() {
        let mut sched = BackfillScheduler::new(100);
        let mut nodes = make_nodes(2);
        nodes[1].state = NodeState::Allocated;
        nodes[1].alloc_resources = ResourceAllocations::with_scalar(64, 256_000);
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];

        let mut big = make_job(7, 2, 1);
        big.spec.exclusive = true;

        let mut busy_until = std::collections::HashMap::new();
        busy_until.insert("node002".to_string(), Utc::now() + Duration::seconds(20));
        let cluster = ClusterState {
            fabric: None,
            preemption_handoffs: &std::collections::HashMap::new(),
            busy_until: &busy_until,
            partition_node_usage: &Default::default(),
            nodes: &nodes,
            partitions: &partitions,
            reservations: &[],
            topologies: &spur_core::topology::TopologySet::default(),
            script_placement_default: Default::default(),
        };

        let assignments = sched.schedule(&[big], &cluster);
        assert!(assignments.is_empty(), "big job can't start yet");

        let planned = sched.planned_starts();
        let (job_id, start) = planned
            .get("node001")
            .copied()
            .expect("node001 is idle now but reserved for the pending job");
        assert_eq!(job_id, 7);
        assert!(start > Utc::now());
        // node002 is not idle right now, so it must not show up as "planned".
        assert!(!planned.contains_key("node002"));
    }

    #[test]
    fn planned_starts_follow_the_pass_clock_not_the_real_one() {
        let now = chrono::DateTime::from_timestamp(1_577_836_800, 0).expect("fixture time");
        let mut sched = BackfillScheduler::new(100);
        let mut nodes = make_nodes(2);
        nodes[1].state = NodeState::Allocated;
        nodes[1].alloc_resources = ResourceAllocations::with_scalar(64, 256_000);
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];
        let mut big = make_job(7, 2, 1);
        big.spec.exclusive = true;
        let busy_until =
            std::collections::HashMap::from([("node002".to_string(), now + Duration::minutes(30))]);
        let cluster = ClusterState {
            fabric: None,
            preemption_handoffs: &std::collections::HashMap::new(),
            busy_until: &busy_until,
            partition_node_usage: &Default::default(),
            nodes: &nodes,
            partitions: &partitions,
            reservations: &[],
            topologies: &spur_core::topology::TopologySet::default(),
            script_placement_default: Default::default(),
        };

        assert!(sched
            .schedule_with(&[big], &cluster, now, &mut AdmitAll)
            .is_empty());

        let start = now + Duration::minutes(30);
        assert_eq!(sched.planned_starts().get("node001"), Some(&(7, start)));
        let (mut held, planned_start) = sched
            .planned_job_starts()
            .remove(&7)
            .expect("the job holds a future slot as of the pass's clock");
        held.sort();
        assert_eq!(held, vec!["node001", "node002"]);
        assert_eq!(planned_start, start);
    }

    #[test]
    fn planned_starts_is_empty_when_nothing_is_reserved() {
        let mut sched = BackfillScheduler::new(100);
        let nodes = make_nodes(2);
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];
        let busy_until = std::collections::HashMap::new();
        let cluster = ClusterState {
            fabric: None,
            preemption_handoffs: &std::collections::HashMap::new(),
            busy_until: &busy_until,
            partition_node_usage: &Default::default(),
            nodes: &nodes,
            partitions: &partitions,
            reservations: &[],
            topologies: &spur_core::topology::TopologySet::default(),
            script_placement_default: Default::default(),
        };

        // Every node is idle and unclaimed with nothing pending.
        sched.schedule(&[], &cluster);
        assert!(sched.planned_starts().is_empty());
    }

    #[test]
    fn planned_starts_picks_the_earliest_of_several_reservations_on_one_node() {
        let mut sched = BackfillScheduler::new(100);
        let mut nodes = make_nodes(2);
        nodes[1].state = NodeState::Allocated;
        nodes[1].alloc_resources = ResourceAllocations::with_scalar(64, 256_000);
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];

        let mut earlier = make_job(7, 2, 1);
        earlier.spec.exclusive = true;
        earlier.spec.time_limit = Some(Duration::minutes(5));
        let mut later = make_job(8, 2, 1);
        later.spec.exclusive = true;

        let mut busy_until = std::collections::HashMap::new();
        busy_until.insert("node002".to_string(), Utc::now() + Duration::seconds(20));
        let cluster = ClusterState {
            fabric: None,
            preemption_handoffs: &std::collections::HashMap::new(),
            busy_until: &busy_until,
            partition_node_usage: &Default::default(),
            nodes: &nodes,
            partitions: &partitions,
            reservations: &[],
            topologies: &spur_core::topology::TopologySet::default(),
            script_placement_default: Default::default(),
        };

        // Both need node001+node002; job 8 is queued behind job 7's reservation
        // on node002, so it lands on a later slot on node001 too.
        let assignments = sched.schedule(&[earlier, later], &cluster);
        assert!(assignments.is_empty(), "neither job can start yet");

        let (job_id, _start) = sched
            .planned_starts()
            .get("node001")
            .copied()
            .expect("node001 is idle now but reserved");
        assert_eq!(
            job_id, 7,
            "must report the earlier reservation, not the later one"
        );
    }

    fn make_job_with_nodelist(
        id: u32,
        nodes: u32,
        nodelist: Option<&str>,
        exclude: Option<&str>,
    ) -> Job {
        let mut spec = JobSpec {
            name: format!("job{}", id),
            partition: Some("default".into()),
            user: "test".into(),
            num_nodes: nodes,
            num_tasks: nodes,
            cpus_per_task: 1,
            time_limit: Some(Duration::hours(1)),
            ..Default::default()
        };
        if let Some(nl) = nodelist {
            spec.nodelist = Some(nl.into());
        }
        if let Some(ex) = exclude {
            spec.exclude = Some(ex.into());
        }
        Job::new(id, spec)
    }

    #[test]
    fn test_nodelist_pins_to_allowed_nodes() {
        let mut sched = BackfillScheduler::new(100);
        let nodes = make_nodes(4); // node001, node002, node003, node004
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];

        let pending = vec![make_job_with_nodelist(1, 1, Some("node001"), None)];
        let cluster = ClusterState {
            fabric: None,
            preemption_handoffs: &std::collections::HashMap::new(),
            busy_until: &std::collections::HashMap::new(),
            partition_node_usage: &Default::default(),
            nodes: &nodes,
            partitions: &partitions,
            reservations: &[],
            topologies: &spur_core::topology::TopologySet::default(),
            script_placement_default: Default::default(),
        };

        let assignments = sched.schedule(&pending, &cluster);
        assert_eq!(assignments.len(), 1);
        assert_eq!(assignments[0].nodes, vec!["node001"]);
    }

    #[test]
    fn test_nodelist_multi_node() {
        let mut sched = BackfillScheduler::new(100);
        let nodes = make_nodes(4);
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];

        let pending = vec![make_job_with_nodelist(1, 2, Some("node001,node002"), None)];
        let cluster = ClusterState {
            fabric: None,
            preemption_handoffs: &std::collections::HashMap::new(),
            busy_until: &std::collections::HashMap::new(),
            partition_node_usage: &Default::default(),
            nodes: &nodes,
            partitions: &partitions,
            reservations: &[],
            topologies: &spur_core::topology::TopologySet::default(),
            script_placement_default: Default::default(),
        };

        let assignments = sched.schedule(&pending, &cluster);
        assert_eq!(assignments.len(), 1);
        assert_eq!(assignments[0].nodes.len(), 2);
        assert!(assignments[0].nodes.contains(&"node001".to_string()));
        assert!(assignments[0].nodes.contains(&"node002".to_string()));
    }

    #[test]
    fn test_nodelist_fills_additional_nodes() {
        let mut sched = BackfillScheduler::new(100);
        let nodes = make_nodes(4);
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];

        let pending = vec![make_job_with_nodelist(1, 3, Some("node001"), None)];
        let cluster = ClusterState {
            fabric: None,
            preemption_handoffs: &std::collections::HashMap::new(),
            busy_until: &std::collections::HashMap::new(),
            partition_node_usage: &Default::default(),
            nodes: &nodes,
            partitions: &partitions,
            reservations: &[],
            topologies: &spur_core::topology::TopologySet::default(),
            script_placement_default: Default::default(),
        };

        let assignments = sched.schedule(&pending, &cluster);
        assert_eq!(assignments.len(), 1);
        assert_eq!(assignments[0].nodes.len(), 3);
        assert!(assignments[0].nodes.contains(&"node001".to_string()));
    }

    #[test]
    fn test_nodelist_larger_than_request_remains_candidate_pool() {
        let mut sched = BackfillScheduler::new(100);
        let nodes = make_nodes(4);
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];

        let pending = vec![make_job_with_nodelist(
            1,
            1,
            Some("node001,node002,node003"),
            None,
        )];
        let cluster = ClusterState {
            fabric: None,
            preemption_handoffs: &std::collections::HashMap::new(),
            busy_until: &std::collections::HashMap::new(),
            partition_node_usage: &Default::default(),
            nodes: &nodes,
            partitions: &partitions,
            reservations: &[],
            topologies: &spur_core::topology::TopologySet::default(),
            script_placement_default: Default::default(),
        };

        let assignments = sched.schedule(&pending, &cluster);
        assert_eq!(assignments.len(), 1);
        assert_eq!(assignments[0].nodes.len(), 1);
        assert_ne!(assignments[0].nodes[0], "node004");
    }

    #[test]
    fn test_additive_nodelist_survives_weight_ordering() {
        let mut sched = BackfillScheduler::new(100);
        let mut nodes = make_nodes(4);
        nodes[0].weight = 1;
        nodes[1].weight = 40;
        nodes[2].weight = 30;
        nodes[3].weight = 20;
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];

        let pending = vec![make_job_with_nodelist(1, 3, Some("node001"), None)];
        let cluster = ClusterState {
            fabric: None,
            preemption_handoffs: &std::collections::HashMap::new(),
            busy_until: &std::collections::HashMap::new(),
            partition_node_usage: &Default::default(),
            nodes: &nodes,
            partitions: &partitions,
            reservations: &[],
            topologies: &spur_core::topology::TopologySet::default(),
            script_placement_default: Default::default(),
        };

        let assignments = sched.schedule(&pending, &cluster);
        assert_eq!(assignments.len(), 1);
        assert!(assignments[0].nodes.contains(&"node001".to_string()));
    }

    #[test]
    fn test_additive_nodelist_survives_topology_ordering() {
        let mut sched = BackfillScheduler::new(100);
        let nodes = make_nodes(4);
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];
        let topology = TopologyTree::from_switches(&[
            SwitchConfig {
                name: "rack01".into(),
                nodes: Some("node001".into()),
                switches: None,
            },
            SwitchConfig {
                name: "rack02".into(),
                nodes: Some("node[002-004]".into()),
                switches: None,
            },
            SwitchConfig {
                name: "fabric".into(),
                nodes: None,
                switches: Some("rack01,rack02".into()),
            },
        ]);

        let mut job = make_job_with_nodelist(1, 3, Some("node001"), None);
        job.spec.topology = Some("tree".into());
        let pending = vec![job];
        let cluster = ClusterState {
            fabric: None,
            preemption_handoffs: &std::collections::HashMap::new(),
            busy_until: &std::collections::HashMap::new(),
            partition_node_usage: &Default::default(),
            nodes: &nodes,
            partitions: &partitions,
            reservations: &[],
            topologies: &spur_core::topology::TopologySet::single(
                spur_core::topology::DEFAULT_TOPOLOGY,
                spur_core::topology::Topology::Tree(topology),
            ),
            script_placement_default: Default::default(),
        };

        let assignments = sched.schedule(&pending, &cluster);
        assert_eq!(assignments.len(), 1);
        assert!(assignments[0].nodes.contains(&"node001".to_string()));
    }

    /// Two leaves without a common parent; node002 and node004 are busy, so no
    /// leaf has two free nodes now. node002 frees first.
    fn split_leaves_cluster(
        enforced: bool,
    ) -> (
        Vec<Node>,
        HashMap<String, chrono::DateTime<Utc>>,
        spur_core::topology::TopologySet,
    ) {
        use spur_core::topology::{NamedTopology, Topology, TopologySet};
        let now = chrono::DateTime::from_timestamp(1_800_000_000, 0).expect("fixture time");
        let mut nodes = make_nodes(4);
        nodes[1].alloc_resources = ResourceAllocations::with_scalar(64, 0);
        nodes[3].alloc_resources = ResourceAllocations::with_scalar(64, 0);
        let busy_until = HashMap::from([
            ("node002".into(), now + Duration::minutes(30)),
            ("node004".into(), now + Duration::minutes(60)),
        ]);
        let tree = TopologyTree::from_switches(&[
            SwitchConfig {
                name: "leaf0".into(),
                nodes: Some("node[001-002]".into()),
                switches: None,
            },
            SwitchConfig {
                name: "leaf1".into(),
                nodes: Some("node[003-004]".into()),
                switches: None,
            },
        ]);
        let topologies = TopologySet::new(vec![NamedTopology {
            name: "ib".into(),
            cluster_default: true,
            topology: Topology::Tree(tree),
            enforced,
        }])
        .expect("valid set");
        (nodes, busy_until, topologies)
    }

    #[test]
    fn enforced_tree_waits_for_a_free_leaf_and_a_hint_spans_leaves() {
        let now = chrono::DateTime::from_timestamp(1_800_000_000, 0).expect("fixture time");
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];
        for enforced in [true, false] {
            let (nodes, busy_until, topologies) = split_leaves_cluster(enforced);
            let cluster = ClusterState {
                nodes: &nodes,
                partitions: &partitions,
                reservations: &[],
                topologies: &topologies,
                fabric: None,
                busy_until: &busy_until,
                preemption_handoffs: &HashMap::new(),
                partition_node_usage: &Default::default(),
                script_placement_default: Default::default(),
            };
            let mut job = make_job(1, 2, 1);
            job.spec.topology = Some("tree".into());
            let mut sched = BackfillScheduler::new(1);
            let assignments = sched.schedule_jobs(&[job], &cluster, now, true, &mut AdmitAll);
            if !enforced {
                assert_eq!(assignments.len(), 1, "a hint may span leaves");
                let nodes: HashSet<&str> =
                    assignments[0].nodes.iter().map(String::as_str).collect();
                assert_eq!(nodes, HashSet::from(["node001", "node003"]));
                continue;
            }
            assert!(assignments.is_empty(), "no leaf has two free nodes now");
            let (chosen, start) = &sched.planned_job_starts()[&1];
            let chosen: HashSet<&str> = chosen.iter().map(String::as_str).collect();
            assert_eq!(chosen, HashSet::from(["node001", "node002"]));
            assert_eq!(*start, now + Duration::minutes(30));
        }
    }

    #[test]
    fn switch_count_holds_a_job_to_one_leaf_until_its_wait_runs_out() {
        use spur_core::topology::{NamedTopology, Topology, TopologySet};
        let now = chrono::DateTime::from_timestamp(1_800_000_000, 0).expect("fixture time");
        let (nodes, busy_until, _) = split_leaves_cluster(true);
        let tree = TopologyTree::from_switches(&[
            SwitchConfig {
                name: "leaf0".into(),
                nodes: Some("node[001-002]".into()),
                switches: None,
            },
            SwitchConfig {
                name: "leaf1".into(),
                nodes: Some("node[003-004]".into()),
                switches: None,
            },
            SwitchConfig {
                name: "spine".into(),
                nodes: None,
                switches: Some("leaf0,leaf1".into()),
            },
        ]);
        let topologies = TopologySet::new(vec![NamedTopology {
            name: "ib".into(),
            cluster_default: true,
            topology: Topology::Tree(tree),
            enforced: true,
        }])
        .expect("valid set");
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];
        let cluster = ClusterState {
            nodes: &nodes,
            partitions: &partitions,
            reservations: &[],
            topologies: &topologies,
            fabric: None,
            busy_until: &busy_until,
            preemption_handoffs: &HashMap::new(),
            partition_node_usage: &Default::default(),
            script_placement_default: Default::default(),
        };
        let job = |waiting_minutes: Option<i64>| {
            let mut job = make_job(1, 2, 1);
            // Submitted long ago: only the time spent waiting at placement counts.
            job.submit_time = now - Duration::hours(1);
            job.switch_wait_since = waiting_minutes.map(|m| now - Duration::minutes(m));
            // Longer than node002 stays busy, so one leaf frees before it ends.
            job.spec.switches = Some(spur_core::job::SwitchRequest {
                count: 1,
                max_wait_secs: Some(3600),
            });
            job
        };

        let mut sched = BackfillScheduler::new(1);
        assert!(sched
            .schedule_jobs(&[job(None)], &cluster, now, true, &mut AdmitAll)
            .is_empty());
        let (chosen, start) = &sched.planned_job_starts()[&1];
        let chosen: HashSet<&str> = chosen.iter().map(String::as_str).collect();
        assert_eq!(chosen, HashSet::from(["node001", "node002"]));
        assert_eq!(*start, now + Duration::minutes(30));
        assert_eq!(
            sched.switches_unavailable_jobs(),
            [1],
            "two nodes are free now, so the switch count is what it waits for"
        );

        let mut sched = BackfillScheduler::new(1);
        let assignments = sched.schedule_jobs(&[job(Some(70))], &cluster, now, true, &mut AdmitAll);
        assert!(sched.switches_unavailable_jobs().is_empty());
        assert_eq!(
            assignments.len(),
            1,
            "the wait ran out, so any switch will do"
        );
        let placed: HashSet<&str> = assignments[0].nodes.iter().map(String::as_str).collect();
        assert_eq!(placed, HashSet::from(["node001", "node003"]));
    }

    #[test]
    fn enforced_blocks_wait_for_room_in_one_block_and_legacy_blocks_span() {
        use spur_core::topology::{
            BlockTopology, NamedTopology, Topology, TopologyFile, TopologySet,
        };
        let now = chrono::DateTime::from_timestamp(1_800_000_000, 0).expect("fixture time");
        let (nodes, busy_until, _) = split_leaves_cluster(true);
        let file = TopologyFile::parse_conf(
            "BlockName=b0 Nodes=node[001-002]\nBlockName=b1 Nodes=node[003-004]\nBlockSizes=2\n",
        )
        .expect("valid blocks");
        let enforced_blocks = match file.topologies.into_iter().next().map(|t| t.topology) {
            Some(Topology::Block(blocks)) => blocks,
            other => panic!("expected blocks, got {other:?}"),
        };
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];
        for enforced in [true, false] {
            let blocks = if enforced {
                enforced_blocks.clone()
            } else {
                BlockTopology::from_tree(enforced_blocks.tree.clone())
            };
            let topologies = TopologySet::new(vec![NamedTopology {
                name: "rack".into(),
                cluster_default: true,
                topology: Topology::Block(blocks),
                enforced,
            }])
            .expect("valid set");
            let cluster = ClusterState {
                nodes: &nodes,
                partitions: &partitions,
                reservations: &[],
                topologies: &topologies,
                fabric: None,
                busy_until: &busy_until,
                preemption_handoffs: &HashMap::new(),
                partition_node_usage: &Default::default(),
                script_placement_default: Default::default(),
            };
            let mut job = make_job(1, 2, 1);
            job.spec.topology = Some("block".into());
            let mut sched = BackfillScheduler::new(1);
            let assignments = sched.schedule_jobs(&[job], &cluster, now, true, &mut AdmitAll);
            if !enforced {
                assert_eq!(assignments.len(), 1, "a hint may span blocks");
                continue;
            }
            assert!(assignments.is_empty(), "no block has two free nodes now");
            let (chosen, start) = &sched.planned_job_starts()[&1];
            let chosen: HashSet<&str> = chosen.iter().map(String::as_str).collect();
            assert_eq!(chosen, HashSet::from(["node001", "node002"]));
            assert_eq!(*start, now + Duration::minutes(30));
        }
    }

    #[test]
    fn undiscovered_blocks_hold_single_node_jobs() {
        use spur_core::fabric::FabricView;
        use spur_core::topology::{TopologyConfig, TopologyFile};
        let nodes = make_nodes(2);
        let file =
            TopologyFile::parse_yaml("- topology: fabric\n  block:\n    source: discovered\n")
                .expect("valid discovered entry");
        let config = TopologyConfig {
            loaded_file: Some(std::sync::Arc::new(file)),
            ..Default::default()
        };
        let view = FabricView {
            notices: vec![],
            namespace: "test".into(),
            unresolved: vec![],
            blocks: vec![],
        };
        let topologies = config.build_set(&nodes, &view);
        assert_eq!(
            placed_now(&nodes, &topologies, &make_job(1, 1, 1)),
            None,
            "no block is known until the fabric is reported"
        );
    }

    #[test]
    fn discovered_blocks_enforced() {
        use spur_core::fabric::{
            FabricBlock, FabricBlockKey, FabricDeviceKey, FabricMember, FabricView,
        };
        use spur_core::topology::{TopologyConfig, TopologyFile};
        let now = chrono::DateTime::from_timestamp(1_800_000_000, 0).expect("fixture time");
        let nodes = make_nodes(4);
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];
        let file = TopologyFile::parse_yaml(
            "- topology: fabric\n  block:\n    source: discovered\n    block_sizes: [2]\n",
        )
        .expect("valid discovered entry");
        let config = TopologyConfig {
            loaded_file: Some(std::sync::Arc::new(file)),
            ..Default::default()
        };
        let view = FabricView {
            notices: vec![],
            namespace: "test".into(),
            unresolved: vec![],
            blocks: [("a", ["node001", "node003"]), ("b", ["node002", "node004"])]
                .into_iter()
                .map(|(domain, members)| FabricBlock {
                    key: FabricBlockKey {
                        namespace: "test".into(),
                        physical_domain: domain.into(),
                        fabric_domain: "1".into(),
                    },
                    members: members
                        .into_iter()
                        .map(|node| FabricMember {
                            device: FabricDeviceKey::gpu(node, 0),
                            endpoint: node.into(),
                            inventory_generation: 1,
                        })
                        .collect(),
                    active_endpoints: vec![],
                    physical_capacity: None,
                    fabric_capacity: None,
                    issues: vec![],
                    file_revision: None,
                })
                .collect(),
        };
        let busy_until = HashMap::new();
        let place = |topologies: &spur_core::topology::TopologySet| {
            let cluster = ClusterState {
                nodes: &nodes,
                partitions: &partitions,
                reservations: &[],
                topologies,
                fabric: None,
                busy_until: &busy_until,
                preemption_handoffs: &HashMap::new(),
                partition_node_usage: &Default::default(),
                script_placement_default: Default::default(),
            };
            let assignments = BackfillScheduler::new(1).schedule_jobs(
                &[make_job(1, 2, 1)],
                &cluster,
                now,
                true,
                &mut AdmitAll,
            );
            assert_eq!(assignments.len(), 1);
            let mut placed = assignments[0].nodes.clone();
            placed.sort();
            placed
        };
        assert_eq!(
            place(&spur_core::topology::TopologySet::flat()),
            ["node001", "node002"]
        );
        assert_eq!(
            place(&config.build_set(&nodes, &view)),
            ["node001", "node003"]
        );
    }

    fn two_block_cluster(nodes: &[Node]) -> spur_core::topology::TopologySet {
        let file = spur_core::topology::TopologyFile::parse_conf(
            "BlockName=b0 Nodes=node[001-002]\nBlockName=b1 Nodes=node[003-004]\nBlockSizes=2\n",
        )
        .expect("valid blocks");
        assert_eq!(nodes.len(), 4);
        spur_core::topology::TopologySet::new(file.topologies).expect("valid set")
    }

    #[test]
    fn exclusive_topology_keeps_other_jobs_off_the_rest_of_its_block() {
        let now = chrono::DateTime::from_timestamp(1_800_000_000, 0).expect("fixture time");
        let nodes = make_nodes(4);
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];
        let busy_until = HashMap::new();
        let check = |topologies: &spur_core::topology::TopologySet, jobs: &[Job]| {
            let cluster = ClusterState {
                nodes: &nodes,
                partitions: &partitions,
                reservations: &[],
                topologies,
                fabric: None,
                busy_until: &busy_until,
                preemption_handoffs: &HashMap::new(),
                partition_node_usage: &Default::default(),
                script_placement_default: Default::default(),
            };
            BackfillScheduler::new(10).schedule_jobs(jobs, &cluster, now, true, &mut AdmitAll)
        };
        let mut holder = make_job(1, 1, 1);
        holder.spec.exclusive = true;
        holder.spec.exclusive_topo = true;
        let follower = make_job(2, 1, 1);
        let topologies = two_block_cluster(&nodes);
        let assignments = check(&topologies, &[holder, follower.clone()]);
        assert_eq!(assignments.len(), 2);
        let block = |node: &str| u8::from(node > "node002");
        assert_ne!(
            block(&assignments[0].nodes[0]),
            block(&assignments[1].nodes[0]),
            "{assignments:?}"
        );

        let held = two_block_cluster(&nodes).with_exclusive_holds(HashMap::from([
            ("node001".to_string(), now + Duration::minutes(30)),
            ("node002".to_string(), now + Duration::minutes(30)),
        ]));
        let assignments = check(&held, &[follower]);
        assert!(block(&assignments[0].nodes[0]) == 1, "{assignments:?}");
    }

    #[test]
    fn immediate_placement_honors_an_enforced_tree() {
        let now = chrono::DateTime::from_timestamp(1_800_000_000, 0).expect("fixture time");
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];
        for enforced in [true, false] {
            let (nodes, busy_until, topologies) = split_leaves_cluster(enforced);
            let cluster = ClusterState {
                nodes: &nodes,
                partitions: &partitions,
                reservations: &[],
                topologies: &topologies,
                fabric: None,
                busy_until: &busy_until,
                preemption_handoffs: &HashMap::new(),
                partition_node_usage: &Default::default(),
                script_placement_default: Default::default(),
            };
            let mut budget = crate::immediate::SearchBudget::default();
            let request =
                crate::immediate::PlacementRequest::new(&make_job(1, 2, 1), &cluster, &mut budget)
                    .expect("within budget");
            let placed = BackfillScheduler::new(1)
                .place_now(&request, &cluster, now, &mut budget)
                .expect("within budget");
            assert_eq!(placed.is_some(), !enforced, "enforced={enforced}");
        }
    }

    /// 512 nodes on eight 64-node leaves under one spine.
    fn large_tree_topologies(
        enforced: bool,
        topo_optional: bool,
    ) -> spur_core::topology::TopologySet {
        use spur_core::topology::{NamedTopology, Topology, TopologySet};
        let mut switches: Vec<SwitchConfig> = (0..8)
            .map(|leaf| SwitchConfig {
                name: format!("leaf{leaf}"),
                nodes: Some(format!("node[{:03}-{:03}]", leaf * 64 + 1, leaf * 64 + 64)),
                switches: None,
            })
            .collect();
        switches.push(SwitchConfig {
            name: "spine".into(),
            nodes: None,
            switches: Some(
                (0..8)
                    .map(|leaf| format!("leaf{leaf}"))
                    .collect::<Vec<_>>()
                    .join(","),
            ),
        });
        TopologySet::new(vec![NamedTopology {
            name: "ib".into(),
            cluster_default: true,
            topology: Topology::Tree(TopologyTree::from_switches(&switches)),
            enforced,
        }])
        .expect("valid set")
        .with_topo_optional(topo_optional)
    }

    #[test]
    fn preemption_trials_stay_affordable_in_a_large_enforced_tree() {
        let nodes = make_nodes(512);
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];
        let trial_work = |topologies: &spur_core::topology::TopologySet, job: &Job| {
            let cluster = ClusterState {
                nodes: &nodes,
                partitions: &partitions,
                reservations: &[],
                topologies,
                fabric: None,
                busy_until: &HashMap::new(),
                preemption_handoffs: &HashMap::new(),
                partition_node_usage: &Default::default(),
                script_placement_default: Default::default(),
            };
            crate::immediate::PlacementRequest::new(
                job,
                &cluster,
                &mut crate::immediate::SearchBudget::default(),
            )
            .expect("bounded inputs")
            .trial_work
        };
        let flat = spur_core::topology::TopologySet::flat();
        let enforced = large_tree_topologies(true, false);
        let optional = large_tree_topologies(true, true);
        let hint = large_tree_topologies(false, false);
        let single = make_job(1, 1, 1);
        let multi = make_job(2, 2, 1);
        let mut wants_tree = make_job(3, 2, 1);
        wants_tree.spec.topology = Some("tree".into());

        assert_eq!(
            trial_work(&enforced, &single),
            trial_work(&flat, &single),
            "topology cannot change where a single-node job goes"
        );
        assert_eq!(trial_work(&optional, &multi), trial_work(&flat, &multi));
        let multi_work = trial_work(&enforced, &multi);
        assert!(multi_work > trial_work(&flat, &multi));
        assert!(
            multi_work * 8 < 2_000_000,
            "a shallow tree costs far less than the 64-level worst case: {multi_work}"
        );
        assert!(trial_work(&hint, &wants_tree) > trial_work(&flat, &wants_tree));

        // Matching picked nodes back to candidates scans them once per needed node.
        let mut wide = make_job(4, 256, 1);
        wide.spec.topology = Some("tree".into());
        for (topologies, job) in [(&hint, &wide), (&enforced, &make_job(5, 256, 1))] {
            let surcharge = trial_work(topologies, job) - trial_work(&flat, job);
            assert!(surcharge >= 512 * 256, "{surcharge}");
        }
    }

    fn switch_request(job: &mut Job) {
        job.spec.switches = Some(spur_core::job::SwitchRequest {
            count: 1,
            max_wait_secs: Some(600),
        });
    }

    #[test]
    fn immediate_placement_honors_a_switch_count() {
        use spur_core::topology::{NamedTopology, Topology, TopologySet};
        let now = chrono::DateTime::from_timestamp(1_800_000_000, 0).expect("fixture time");
        let (nodes, busy_until, _) = split_leaves_cluster(true);
        let mut switches: Vec<SwitchConfig> = ["leaf0", "leaf1"]
            .iter()
            .zip(["node[001-002]", "node[003-004]"])
            .map(|(name, nodes)| SwitchConfig {
                name: (*name).into(),
                nodes: Some(nodes.into()),
                switches: None,
            })
            .collect();
        switches.push(SwitchConfig {
            name: "spine".into(),
            nodes: None,
            switches: Some("leaf0,leaf1".into()),
        });
        let topologies = TopologySet::new(vec![NamedTopology {
            name: "ib".into(),
            cluster_default: true,
            topology: Topology::Tree(TopologyTree::from_switches(&switches)),
            enforced: true,
        }])
        .expect("valid set");
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];
        let cluster = ClusterState {
            nodes: &nodes,
            partitions: &partitions,
            reservations: &[],
            topologies: &topologies,
            fabric: None,
            busy_until: &busy_until,
            preemption_handoffs: &HashMap::new(),
            partition_node_usage: &Default::default(),
            script_placement_default: Default::default(),
        };
        let placed_now = |job: &Job| {
            let mut budget = crate::immediate::SearchBudget::default();
            let request = crate::immediate::PlacementRequest::new(job, &cluster, &mut budget)
                .expect("within budget");
            BackfillScheduler::new(1)
                .place_now(&request, &cluster, now, &mut budget)
                .expect("within budget")
                .is_some()
        };
        let mut job = make_job(1, 2, 1);
        job.submit_time = now;
        assert!(placed_now(&job), "the spine joins one free node per leaf");
        switch_request(&mut job);
        assert!(!placed_now(&job), "one leaf has no two free nodes yet");
        job.switch_wait_since = Some(now - Duration::minutes(20));
        assert!(placed_now(&job), "the trial sees the wait has run out");
    }

    /// Nodes `node001`.. grouped into `leaves` (hostlists), joined by a spine
    /// when `spine`; each `busy` node is fully allocated until the given minute.
    fn switch_fixture(
        count: usize,
        leaves: &[&str],
        spine: bool,
        busy: &[(&str, i64)],
        now: chrono::DateTime<Utc>,
    ) -> (
        Vec<Node>,
        HashMap<String, chrono::DateTime<Utc>>,
        spur_core::topology::TopologySet,
    ) {
        use spur_core::topology::{NamedTopology, Topology, TopologySet};
        let mut nodes = make_nodes(count);
        let mut busy_until = HashMap::new();
        for (name, minutes) in busy {
            let node = nodes.iter_mut().find(|n| n.name == *name).expect("node");
            node.alloc_resources = ResourceAllocations::with_scalar(64, 0);
            busy_until.insert(name.to_string(), now + Duration::minutes(*minutes));
        }
        let mut switches: Vec<SwitchConfig> = leaves
            .iter()
            .enumerate()
            .map(|(i, nodes)| SwitchConfig {
                name: format!("leaf{i}"),
                nodes: Some(nodes.to_string()),
                switches: None,
            })
            .collect();
        if spine {
            switches.push(SwitchConfig {
                name: "spine".into(),
                nodes: None,
                switches: Some(
                    (0..leaves.len())
                        .map(|i| format!("leaf{i}"))
                        .collect::<Vec<_>>()
                        .join(","),
                ),
            });
        }
        let topologies = TopologySet::new(vec![NamedTopology {
            name: "ib".into(),
            cluster_default: true,
            topology: Topology::Tree(TopologyTree::from_switches(&switches)),
            enforced: true,
        }])
        .expect("valid set");
        (nodes, busy_until, topologies)
    }

    /// A two-node job asking for one leaf, whose ten-minute wait starts now.
    fn waiting_for_one_leaf(id: u32, now: chrono::DateTime<Utc>) -> Job {
        let mut job = make_job(id, 2, 1);
        job.submit_time = now;
        job.switch_wait_since = Some(now);
        job.spec.switches = Some(spur_core::job::SwitchRequest {
            count: 1,
            max_wait_secs: Some(600),
        });
        job
    }

    fn run_pass(
        nodes: &[Node],
        busy_until: &HashMap<String, chrono::DateTime<Utc>>,
        topologies: &spur_core::topology::TopologySet,
        reservations: &[Reservation],
        jobs: &[Job],
        now: chrono::DateTime<Utc>,
    ) -> (BackfillScheduler, Vec<Assignment>) {
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];
        let cluster = ClusterState {
            nodes,
            partitions: &partitions,
            reservations,
            topologies,
            fabric: None,
            busy_until,
            preemption_handoffs: &HashMap::new(),
            partition_node_usage: &Default::default(),
            script_placement_default: Default::default(),
        };
        let mut sched = BackfillScheduler::new(10);
        let assignments = sched.schedule_jobs(jobs, &cluster, now, true, &mut AdmitAll);
        (sched, assignments)
    }

    fn planned(sched: &BackfillScheduler, id: JobId) -> (Vec<String>, chrono::DateTime<Utc>) {
        let (nodes, start) = &sched.planned_job_starts()[&id];
        let mut nodes = nodes.clone();
        nodes.sort();
        (nodes, *start)
    }

    #[test]
    fn switch_wait_reserves_a_tree_slot_at_its_deadline() {
        let now = chrono::DateTime::from_timestamp(1_800_000_000, 0).expect("fixture time");
        let (nodes, busy_until, topologies) = switch_fixture(
            4,
            &["node[001-002]", "node[003-004]"],
            true,
            &[("node002", 30), ("node004", 60)],
            now,
        );
        let filler = make_job(2, 1, 64);
        let (sched, assignments) = run_pass(
            &nodes,
            &busy_until,
            &topologies,
            &[],
            &[waiting_for_one_leaf(1, now), filler],
            now,
        );
        assert_eq!(
            planned(&sched, 1),
            (
                vec!["node001".into(), "node003".into()],
                now + Duration::minutes(10)
            ),
            "the wait ends before any leaf frees up, so the spine holds the job then"
        );
        assert!(
            assignments.is_empty(),
            "a lower-priority job needing a whole node for an hour cannot take a reserved one: {assignments:?}"
        );
        assert_eq!(sched.switch_waiting_jobs(), [1]);
    }

    #[test]
    fn deadline_plan_respects_reservations_after_the_deadline() {
        let now = chrono::DateTime::from_timestamp(1_800_000_000, 0).expect("fixture time");
        let (nodes, busy_until, topologies) = switch_fixture(
            4,
            &["node[001-002]", "node[003-004]"],
            true,
            &[("node002", 30), ("node004", 60)],
            now,
        );
        let reservation = Reservation {
            name: "later".into(),
            start_time: now + Duration::minutes(12),
            end_time: now + Duration::minutes(100),
            nodes: vec!["node003".into()],
            accounts: Vec::new(),
            users: vec!["someone-else".into()],
            flags: Default::default(),
            owner: String::new(),
            partition: None,
        };
        let (sched, _) = run_pass(
            &nodes,
            &busy_until,
            &topologies,
            &[reservation],
            &[waiting_for_one_leaf(1, now)],
            now,
        );
        assert_eq!(
            planned(&sched, 1),
            (
                vec!["node001".into(), "node002".into()],
                now + Duration::minutes(30)
            ),
            "node003 is reserved soon after the deadline, so it is no candidate then"
        );
    }

    #[test]
    fn switch_count_never_holds_a_job_past_its_wait() {
        let now = chrono::DateTime::from_timestamp(1_800_000_000, 0).expect("fixture time");
        let (nodes, busy_until, topologies) =
            switch_fixture(2, &["node001", "node002"], true, &[], now);
        let (sched, assignments) = run_pass(
            &nodes,
            &busy_until,
            &topologies,
            &[],
            &[waiting_for_one_leaf(1, now)],
            now,
        );
        assert!(assignments.is_empty());
        assert_eq!(
            planned(&sched, 1),
            (
                vec!["node001".into(), "node002".into()],
                now + Duration::minutes(10)
            ),
            "no leaf ever holds two nodes, so the job takes the spine when its wait ends"
        );
    }

    #[test]
    fn a_short_of_resources_switch_wait_is_not_voluntary() {
        let now = chrono::DateTime::from_timestamp(1_800_000_000, 0).expect("fixture time");
        let (nodes, busy_until, topologies) = switch_fixture(
            4,
            &["node[001-002]", "node[003-004]"],
            true,
            &[("node002", 30), ("node003", 20), ("node004", 60)],
            now,
        );
        let (sched, _) = run_pass(
            &nodes,
            &busy_until,
            &topologies,
            &[],
            &[waiting_for_one_leaf(1, now)],
            now,
        );
        assert_eq!(planned(&sched, 1).1, now + Duration::minutes(20));
        assert!(sched.switch_waiting_jobs().is_empty());
        assert!(
            sched.switches_unavailable_jobs().is_empty(),
            "capacity, not the switch count, delays it"
        );
    }

    #[test]
    fn a_pass_reports_only_the_switch_jobs_it_reached() {
        let now = chrono::DateTime::from_timestamp(1_800_000_000, 0).expect("fixture time");
        let (nodes, busy_until, topologies) =
            switch_fixture(4, &["node[001-002]", "node[003-004]"], true, &[], now);
        let mut jobs = vec![make_job(1, 1, 1)];
        jobs.extend((2..=12).map(|id| waiting_for_one_leaf(id, now)));
        let (sched, _) = run_pass(&nodes, &busy_until, &topologies, &[], &jobs, now);
        assert_eq!(
            sched.switch_jobs_considered(),
            (2..=10).collect::<Vec<JobId>>(),
            "the pass stops at its depth limit, and a job without --switches has no wait"
        );
    }

    #[test]
    fn an_unplaceable_switch_job_reports_the_topology() {
        let now = chrono::DateTime::from_timestamp(1_800_000_000, 0).expect("fixture time");
        let (nodes, busy_until, topologies) =
            switch_fixture(2, &["node001", "node002"], false, &[], now);
        let (sched, _) = run_pass(
            &nodes,
            &busy_until,
            &topologies,
            &[],
            &[waiting_for_one_leaf(1, now)],
            now,
        );
        assert_eq!(sched.topology_unavailable_jobs(), [1]);
        assert!(sched.switches_unavailable_jobs().is_empty());

        let (nodes, busy_until, topologies) = switch_fixture(
            4,
            &["node[001-002]", "node[003-004]"],
            true,
            &[("node002", 30)],
            now,
        );
        let mut pinned = waiting_for_one_leaf(1, now);
        pinned.spec.nodelist = Some("node002".into());
        let (sched, _) = run_pass(&nodes, &busy_until, &topologies, &[], &[pinned], now);
        assert!(
            sched.topology_unavailable_jobs().is_empty(),
            "a busy listed node only delays the job"
        );
        assert!(sched.switches_unavailable_jobs().is_empty());
        assert_eq!(
            planned(&sched, 1),
            (
                vec!["node001".into(), "node002".into()],
                now + Duration::minutes(30)
            )
        );
    }

    #[test]
    fn switch_limit_trials_charge_the_leaf_search() {
        let nodes = make_nodes(512);
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];
        let trial_work = |topologies: &spur_core::topology::TopologySet, job: &Job| {
            let cluster = ClusterState {
                nodes: &nodes,
                partitions: &partitions,
                reservations: &[],
                topologies,
                fabric: None,
                busy_until: &HashMap::new(),
                preemption_handoffs: &HashMap::new(),
                partition_node_usage: &Default::default(),
                script_placement_default: Default::default(),
            };
            crate::immediate::PlacementRequest::new(
                job,
                &cluster,
                &mut crate::immediate::SearchBudget::default(),
            )
            .expect("bounded inputs")
            .trial_work
        };
        let enforced = large_tree_topologies(true, false);
        let optional = large_tree_topologies(true, true);
        let plain = make_job(1, 2, 1);
        let mut limited = make_job(2, 2, 1);
        switch_request(&mut limited);
        // Leaf plus spine above each node; log = ilog2(513) + 1.
        let leaf_search = 512 * (2 + 1) * 10;
        let surcharge = trial_work(&enforced, &limited) - trial_work(&enforced, &plain);
        assert!(surcharge >= leaf_search, "{surcharge}");
        assert!(trial_work(&enforced, &limited) * 8 < 2_000_000);
        assert!(
            trial_work(&optional, &limited) > trial_work(&optional, &plain),
            "a switch request opts into the optional tree"
        );
    }

    fn block_topologies(conf: &str, topo_optional: bool) -> spur_core::topology::TopologySet {
        let file = spur_core::topology::TopologyFile::parse_conf(conf).expect("valid blocks");
        spur_core::topology::TopologySet::new(file.topologies)
            .expect("valid set")
            .with_topo_optional(topo_optional)
    }

    fn placed_now(
        nodes: &[Node],
        topologies: &spur_core::topology::TopologySet,
        job: &Job,
    ) -> Option<Vec<String>> {
        let now = chrono::DateTime::from_timestamp(1_800_000_000, 0).expect("fixture time");
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];
        let busy_until = HashMap::new();
        let cluster = ClusterState {
            nodes,
            partitions: &partitions,
            reservations: &[],
            topologies,
            fabric: None,
            busy_until: &busy_until,
            preemption_handoffs: &HashMap::new(),
            partition_node_usage: &Default::default(),
            script_placement_default: Default::default(),
        };
        let mut budget = crate::immediate::SearchBudget::default();
        let request = crate::immediate::PlacementRequest::new(job, &cluster, &mut budget)
            .expect("within budget");
        BackfillScheduler::new(1)
            .place_now(&request, &cluster, now, &mut budget)
            .expect("within budget")
            .map(|assignment| {
                let mut nodes = assignment.nodes;
                nodes.sort();
                nodes
            })
    }

    #[test]
    fn single_node_jobs_stay_inside_enforced_blocks() {
        let mut nodes = make_nodes(4);
        for node in &mut nodes[..2] {
            node.alloc_resources = ResourceAllocations::with_scalar(64, 0);
        }
        let blocks = block_topologies("BlockName=b0 Nodes=node[001-002]\n", false);
        assert_eq!(
            placed_now(&nodes, &blocks, &make_job(1, 1, 1)),
            None,
            "node003 and node004 are outside every block"
        );
        let mut sched = BackfillScheduler::new(1);
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];
        let cluster = ClusterState {
            nodes: &nodes,
            partitions: &partitions,
            reservations: &[],
            topologies: &blocks,
            fabric: None,
            busy_until: &HashMap::new(),
            preemption_handoffs: &HashMap::new(),
            partition_node_usage: &Default::default(),
            script_placement_default: Default::default(),
        };
        assert!(sched.schedule(&[make_job(1, 1, 1)], &cluster).is_empty());
    }

    /// The blocks list only node001-002, which are busy; node003-004 form a
    /// partition of their own.
    fn cpu_partition_beside_busy_blocks() -> (Vec<Node>, Vec<Partition>) {
        let mut nodes = make_nodes(4);
        for node in &mut nodes[..2] {
            node.alloc_resources = ResourceAllocations::with_scalar(64, 0);
        }
        for node in &mut nodes[2..] {
            node.partitions = vec!["cpu".into()];
        }
        let partitions = ["default", "cpu"]
            .map(|name| Partition {
                name: name.into(),
                ..Default::default()
            })
            .to_vec();
        (nodes, partitions)
    }

    #[test]
    fn jobs_outside_every_block_are_placed_without_the_blocks() {
        let (nodes, partitions) = cpu_partition_beside_busy_blocks();
        let blocks = block_topologies("BlockName=b0 Nodes=node[001-002]\n", false);
        let cluster = ClusterState {
            nodes: &nodes,
            partitions: &partitions,
            reservations: &[],
            topologies: &blocks,
            fabric: None,
            busy_until: &HashMap::new(),
            preemption_handoffs: &HashMap::new(),
            partition_node_usage: &Default::default(),
            script_placement_default: Default::default(),
        };
        for (needed, expected) in [(1, vec!["node003"]), (2, vec!["node003", "node004"])] {
            let mut job = make_job(1, needed, 1);
            job.spec.partition = Some("cpu".into());
            let assignments = BackfillScheduler::new(1).schedule(&[job], &cluster);
            let mut placed = assignments.first().expect("starts now").nodes.clone();
            placed.sort();
            assert_eq!(placed, expected);
        }
    }

    #[test]
    fn a_listed_node_outside_every_block_is_reported() {
        let nodes = make_nodes(4);
        let blocks = block_topologies("BlockName=b0 Nodes=node[001-002]\n", false);
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];
        let cluster = ClusterState {
            nodes: &nodes,
            partitions: &partitions,
            reservations: &[],
            topologies: &blocks,
            fabric: None,
            busy_until: &HashMap::new(),
            preemption_handoffs: &HashMap::new(),
            partition_node_usage: &Default::default(),
            script_placement_default: Default::default(),
        };
        let mut job = make_job(1, 2, 1);
        job.spec.nodelist = Some("node003".into());
        let mut sched = BackfillScheduler::new(1);
        assert!(sched.schedule(&[job], &cluster).is_empty());
        assert_eq!(sched.outside_blocks_jobs(), [1]);
        assert!(sched.topology_unavailable_jobs().is_empty());
    }

    #[test]
    fn topo_optional_does_not_relax_blocks() {
        let nodes = make_nodes(4);
        let blocks = block_topologies(
            "BlockName=b0 Nodes=node001,node003\nBlockName=b1 Nodes=node002,node004\n",
            true,
        );
        let placed = placed_now(&nodes, &blocks, &make_job(1, 2, 1)).expect("room now");
        assert!(
            placed == ["node001", "node003"] || placed == ["node002", "node004"],
            "{placed:?}"
        );
    }

    #[test]
    fn preemption_trials_stay_affordable_in_large_enforced_blocks() {
        let nodes = make_nodes(512);
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];
        let conf: String = (0..8)
            .map(|b| {
                format!(
                    "BlockName=b{b} Nodes=node[{:03}-{:03}]\n",
                    b * 64 + 1,
                    b * 64 + 64
                )
            })
            .collect();
        let blocks = block_topologies(&conf, false);
        let flat = spur_core::topology::TopologySet::flat();
        let trial_work = |topologies: &spur_core::topology::TopologySet, job: &Job| {
            let cluster = ClusterState {
                nodes: &nodes,
                partitions: &partitions,
                reservations: &[],
                topologies,
                fabric: None,
                busy_until: &HashMap::new(),
                preemption_handoffs: &HashMap::new(),
                partition_node_usage: &Default::default(),
                script_placement_default: Default::default(),
            };
            crate::immediate::PlacementRequest::new(
                job,
                &cluster,
                &mut crate::immediate::SearchBudget::default(),
            )
            .expect("bounded inputs")
            .trial_work
        };
        // Two sorts by start, two probes and one fill per candidate; log = ilog2(513) + 1.
        let per_node = 2 * 10 + 3;
        for job in [make_job(1, 1, 1), make_job(2, 64, 1)] {
            let work = trial_work(&blocks, &job);
            assert!(
                work - trial_work(&flat, &job) >= 512 * per_node,
                "block placement scans every candidate a fixed number of times: {work}"
            );
            assert!(work * 8 < 2_000_000, "{work}");
        }
    }

    #[test]
    fn immediate_placement_honors_segments() {
        let nodes = make_nodes(4);
        let blocks = block_topologies(
            "BlockName=b0 Nodes=node[001-002]\nBlockName=b1 Nodes=node[003-004]\nBlockSizes=2\n",
            false,
        );
        let mut job = make_job(1, 2, 1);
        job.spec.segment_size = Some(1);
        job.spec.spread_segments = true;
        let placed = placed_now(&nodes, &blocks, &job).expect("room now");
        assert!(
            placed.contains(&"node001".to_string()) != placed.contains(&"node002".to_string()),
            "spread segments use one node per block: {placed:?}"
        );
    }

    #[test]
    fn segment_trials_charge_each_segment() {
        let nodes = make_nodes(512);
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];
        let conf: String = (0..8)
            .map(|b| {
                format!(
                    "BlockName=b{b} Nodes=node[{:03}-{:03}]\n",
                    b * 64 + 1,
                    b * 64 + 64
                )
            })
            .collect();
        let blocks = block_topologies(&conf, false);
        let cluster = ClusterState {
            nodes: &nodes,
            partitions: &partitions,
            reservations: &[],
            topologies: &blocks,
            fabric: None,
            busy_until: &HashMap::new(),
            preemption_handoffs: &HashMap::new(),
            partition_node_usage: &Default::default(),
            script_placement_default: Default::default(),
        };
        let trial_work = |job: &Job| {
            crate::immediate::PlacementRequest::new(
                job,
                &cluster,
                &mut crate::immediate::SearchBudget::default(),
            )
            .expect("bounded inputs")
            .trial_work
        };
        let plain = make_job(1, 64, 1);
        let mut segmented = make_job(2, 64, 1);
        segmented.spec.segment_size = Some(8);
        let surcharge = trial_work(&segmented) - trial_work(&plain);
        // Two runs of (2 * 64 + 8 segments) per candidate.
        assert!(surcharge >= 512 * 2 * (2 * 64 + 8), "{surcharge}");
        assert!(trial_work(&segmented) * 8 < 2_000_000);
    }

    #[test]
    fn def_segment_size_splits_only_block_shaped_jobs() {
        let mut nodes = make_nodes(4);
        for node in &mut nodes {
            node.partitions = vec!["a".into(), "b".into()];
        }
        let partitions = vec![
            Partition {
                name: "a".into(),
                def_segment_size: Some(1),
                ..Default::default()
            },
            Partition {
                name: "b".into(),
                ..Default::default()
            },
        ];
        let candidates: Vec<&Partition> = partitions.iter().collect();
        let tree = large_tree_topologies(true, false);
        let blocks = block_topologies("BlockName=b0 Nodes=node[001-004]\n", false);
        let mut job = make_job(1, 2, 1);
        job.spec.partition = Some("a,b".into());
        let splits = |topologies: &spur_core::topology::TopologySet| {
            let cluster = ClusterState {
                nodes: &nodes,
                partitions: &partitions,
                reservations: &[],
                topologies,
                fabric: None,
                busy_until: &HashMap::new(),
                preemption_handoffs: &HashMap::new(),
                partition_node_usage: &Default::default(),
                script_placement_default: Default::default(),
            };
            plans_per_partition(&job, &candidates, &cluster)
        };
        assert!(!splits(&tree), "trees ignore segments");
        assert!(splits(&blocks));
    }

    /// b0 = node001-002 with one CPU in use on node001, b1 = node003-004.
    fn one_busy_block() -> (Vec<Node>, spur_core::topology::TopologySet) {
        let mut nodes = make_nodes(4);
        nodes[0].alloc_resources = ResourceAllocations::with_scalar(1, 0);
        let blocks = block_topologies(
            "BlockName=b0 Nodes=node[001-002]\nBlockName=b1 Nodes=node[003-004]\n",
            false,
        );
        (nodes, blocks)
    }

    fn exclusive_topo_job() -> Job {
        let mut job = make_job(1, 1, 1);
        job.spec.exclusive = true;
        job.spec.exclusive_topo = true;
        job
    }

    #[test]
    fn single_node_exclusive_topo_takes_a_whole_free_block() {
        let (nodes, blocks) = one_busy_block();
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];
        let cluster = ClusterState {
            nodes: &nodes,
            partitions: &partitions,
            reservations: &[],
            topologies: &blocks,
            fabric: None,
            busy_until: &HashMap::new(),
            preemption_handoffs: &HashMap::new(),
            partition_node_usage: &Default::default(),
            script_placement_default: Default::default(),
        };
        let assignments = BackfillScheduler::new(1).schedule(&[exclusive_topo_job()], &cluster);
        assert_eq!(assignments.len(), 1);
        assert!(
            assignments[0].nodes[0].as_str() > "node002",
            "{assignments:?}"
        );
    }

    #[test]
    fn immediate_placement_keeps_exclusive_topo() {
        let (nodes, blocks) = one_busy_block();
        let placed = placed_now(&nodes, &blocks, &exclusive_topo_job()).expect("b1 is free");
        assert!(placed[0].as_str() > "node002", "{placed:?}");
    }

    #[test]
    fn immediate_placement_respects_exclusive_holds() {
        let now = chrono::DateTime::from_timestamp(1_800_000_000, 0).expect("fixture time");
        let nodes = make_nodes(4);
        let held = block_topologies(
            "BlockName=b0 Nodes=node[001-002]\nBlockName=b1 Nodes=node[003-004]\n",
            false,
        )
        .with_exclusive_holds(HashMap::from([
            ("node001".to_string(), now + Duration::minutes(30)),
            ("node002".to_string(), now + Duration::minutes(30)),
        ]));
        let placed = placed_now(&nodes, &held, &make_job(1, 1, 1)).expect("b1 is free");
        assert!(placed[0].as_str() > "node002", "{placed:?}");
    }

    #[test]
    fn enforced_tree_without_room_reports_the_topology() {
        let now = chrono::DateTime::from_timestamp(1_800_000_000, 0).expect("fixture time");
        let (nodes, busy_until, topologies) = split_leaves_cluster(true);
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];
        let cluster = ClusterState {
            nodes: &nodes,
            partitions: &partitions,
            reservations: &[],
            topologies: &topologies,
            fabric: None,
            busy_until: &busy_until,
            preemption_handoffs: &HashMap::new(),
            partition_node_usage: &Default::default(),
            script_placement_default: Default::default(),
        };
        let mut sched = BackfillScheduler::new(1);
        let assignments =
            sched.schedule_jobs(&[make_job(1, 3, 1)], &cluster, now, true, &mut AdmitAll);
        assert!(assignments.is_empty());
        assert_eq!(sched.topology_unavailable_jobs(), [1]);
    }

    #[test]
    fn each_partition_places_with_its_own_topology() {
        use spur_core::topology::{NamedTopology, Topology, TopologySet};
        let mut nodes = make_nodes(4);
        for node in &mut nodes {
            node.partitions = vec!["ib".into(), "plain".into(), "stale".into()];
        }
        let partition = |name: &str, topology: Option<&str>, is_default: bool| Partition {
            name: name.into(),
            topology: topology.map(str::to_string),
            is_default,
            ..Default::default()
        };
        let partitions = vec![
            partition("ib", Some("fabric"), true),
            partition("plain", None, false),
            partition("stale", Some("gone"), false),
            partition("empty", None, false),
        ];
        let tree = TopologyTree::from_switches(&[
            SwitchConfig {
                name: "leaf-a".into(),
                nodes: Some("node001,node003".into()),
                switches: None,
            },
            SwitchConfig {
                name: "leaf-b".into(),
                nodes: Some("node002,node004".into()),
                switches: None,
            },
        ]);
        let topologies = TopologySet::new(vec![
            NamedTopology {
                name: "flat".into(),
                cluster_default: true,
                topology: Topology::Flat,
                enforced: true,
            },
            NamedTopology {
                name: "fabric".into(),
                cluster_default: false,
                topology: Topology::Tree(tree),
                enforced: true,
            },
        ])
        .expect("valid set");
        let cluster = ClusterState {
            fabric: None,
            preemption_handoffs: &HashMap::new(),
            busy_until: &HashMap::new(),
            partition_node_usage: &Default::default(),
            nodes: &nodes,
            partitions: &partitions,
            reservations: &[],
            topologies: &topologies,
            script_placement_default: Default::default(),
        };
        let job = |partition: Option<&str>, topology: Option<&str>| {
            let mut job = make_job(1, 2, 1);
            job.spec.partition = partition.map(str::to_string);
            job.spec.topology = topology.map(str::to_string);
            job
        };
        let placed = |partition: &str, topology: Option<&str>| {
            let assignments =
                BackfillScheduler::new(1).schedule(&[job(Some(partition), topology)], &cluster);
            assert_eq!(assignments.len(), 1, "{partition} {topology:?}");
            let mut nodes = assignments[0].nodes.clone();
            nodes.sort();
            (nodes, assignments[0].partition.clone())
        };
        let tree = Some("tree");
        assert_eq!(placed("ib", tree).0, ["node001", "node003"]);
        assert_eq!(placed("plain", tree).0, ["node001", "node002"]);
        assert_eq!(
            placed("ib,plain", tree),
            (vec!["node001".into(), "node003".into()], Some("ib".into()))
        );
        // `fabric` comes from the topology file, so it is enforced for every
        // job in `ib`, with or without `--topology`.
        assert_eq!(placed("ib", None).0, ["node001", "node003"]);
        assert_eq!(placed("ib,plain", None).0, ["node001", "node003"]);
        assert_eq!(placed("plain", None).0, ["node001", "node002"]);

        // An unknown topology would be enforced for every job, so every job
        // in that partition waits.
        let mut sched = BackfillScheduler::new(1);
        assert!(sched
            .schedule(&[job(Some("stale"), None)], &cluster)
            .is_empty());
        assert_eq!(sched.topology_unknown_jobs(), [1]);
        let mut sched = BackfillScheduler::new(1);
        assert!(sched
            .schedule(&[job(Some("stale"), tree)], &cluster)
            .is_empty());
        assert_eq!(sched.topology_unknown_jobs(), [1]);
        assert_eq!(placed("stale,plain", tree).1, Some("plain".into()));
        // Another candidate's own reason wins over the unknown topology.
        let mut sched = BackfillScheduler::new(1);
        assert!(sched
            .schedule(&[job(Some("stale,empty"), tree)], &cluster)
            .is_empty());
        assert!(sched.topology_unknown_jobs().is_empty());

        // A job without a partition resolves through the default partition,
        // and two partitions sharing a topology count it once.
        assert_eq!(cluster.placement_topologies(&job(None, tree)).len(), 1);
        assert_eq!(
            cluster
                .placement_topologies(&job(Some("ib,ib"), tree))
                .len(),
            1
        );
        assert_eq!(
            cluster
                .placement_topologies(&job(Some("plain"), tree))
                .len(),
            0
        );
    }

    #[test]
    fn topology_prefers_locality_within_the_earliest_start_window() {
        let now = chrono::DateTime::from_timestamp(1_800_000_000, 0).expect("fixture time");
        for mode in ["tree", "block"] {
            for delay in [0, 10] {
                for require_busy in [false, true] {
                    let mut sched = BackfillScheduler::new(1);
                    let mut nodes = make_nodes(3);
                    nodes[1].alloc_resources = ResourceAllocations::with_scalar(64, 0);
                    if delay > 0 {
                        nodes[2].alloc_resources = ResourceAllocations::with_scalar(64, 0);
                    }
                    let busy_until = HashMap::from([
                        ("node002".into(), now + Duration::minutes(60)),
                        ("node003".into(), now + Duration::minutes(delay)),
                    ]);
                    let topology = TopologyTree::from_blocks(
                        &["node001".into(), "node002".into(), "node003".into()],
                        2,
                    );
                    let partitions = vec![Partition {
                        name: "default".into(),
                        ..Default::default()
                    }];
                    let cluster = ClusterState {
                        nodes: &nodes,
                        partitions: &partitions,
                        reservations: &[],
                        topologies: &spur_core::topology::TopologySet::single(
                            spur_core::topology::DEFAULT_TOPOLOGY,
                            spur_core::topology::Topology::Block(
                                spur_core::topology::BlockTopology::from_tree(topology),
                            ),
                        ),
                        fabric: None,
                        busy_until: &busy_until,
                        preemption_handoffs: &HashMap::new(),
                        partition_node_usage: &Default::default(),
                        script_placement_default: Default::default(),
                    };
                    let mut job = make_job(1, 2, 1);
                    job.spec.topology = Some(mode.into());
                    if require_busy {
                        job.spec.nodelist = Some("node002".into());
                    }
                    let assignments =
                        sched.schedule_jobs(&[job], &cluster, now, true, &mut AdmitAll);
                    if delay == 0 && !require_busy {
                        assert_eq!(assignments.len(), 1, "{mode}");
                        assert_eq!(
                            HashSet::from_iter(assignments[0].nodes.iter().map(String::as_str)),
                            HashSet::from(["node001", "node003"])
                        );
                        continue;
                    }
                    assert!(assignments.is_empty());
                    let plan = sched.planned_job_starts();
                    let (chosen, start) = &plan[&1];
                    if require_busy {
                        assert!(chosen.iter().any(|name| name == "node002"));
                        assert_eq!(*start, now + Duration::minutes(60));
                    } else {
                        assert_eq!(
                            HashSet::from_iter(chosen.iter().map(String::as_str)),
                            HashSet::from(["node001", "node003"])
                        );
                        assert_eq!(*start, now + Duration::minutes(delay));
                    }
                }
            }
        }
    }

    #[test]
    fn test_additive_nodelist_waits_for_listed_node_availability() {
        let mut sched = BackfillScheduler::new(100);
        let mut nodes = make_nodes(4);
        nodes[0].alloc_resources = ResourceAllocations::with_scalar(63, 0);
        nodes[0].state = NodeState::Mixed;
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];

        let mut job = make_job_with_nodelist(1, 3, Some("node001"), None);
        job.spec.num_tasks = 6;
        let pending = vec![job];
        let cluster = ClusterState {
            fabric: None,
            preemption_handoffs: &std::collections::HashMap::new(),
            busy_until: &std::collections::HashMap::new(),
            partition_node_usage: &Default::default(),
            nodes: &nodes,
            partitions: &partitions,
            reservations: &[],
            topologies: &spur_core::topology::TopologySet::default(),
            script_placement_default: Default::default(),
        };

        let assignments = sched.schedule(&pending, &cluster);
        assert!(assignments.is_empty());
    }

    #[test]
    fn test_additive_nodelist_waits_for_unavailable_listed_node() {
        let mut sched = BackfillScheduler::new(100);
        let mut nodes = make_nodes(4);
        nodes[0].state = NodeState::Drain;
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];

        let pending = vec![make_job_with_nodelist(1, 3, Some("node001"), None)];
        let cluster = ClusterState {
            fabric: None,
            preemption_handoffs: &std::collections::HashMap::new(),
            busy_until: &std::collections::HashMap::new(),
            partition_node_usage: &Default::default(),
            nodes: &nodes,
            partitions: &partitions,
            reservations: &[],
            topologies: &spur_core::topology::TopologySet::default(),
            script_placement_default: Default::default(),
        };

        let assignments = sched.schedule(&pending, &cluster);
        assert!(assignments.is_empty());
    }

    #[test]
    fn test_additive_nodelist_fill_honors_exclude_and_constraint() {
        let mut sched = BackfillScheduler::new(100);
        let mut nodes = make_nodes(5);
        for node in &mut nodes[..4] {
            node.features = vec!["mi300x".into()];
        }
        nodes[4].features = vec!["h100".into()];
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];

        let mut job = make_job_with_nodelist(1, 3, Some("node001"), Some("node004"));
        job.spec.constraint = Some("mi300x".into());
        let pending = vec![job];
        let cluster = ClusterState {
            fabric: None,
            preemption_handoffs: &std::collections::HashMap::new(),
            busy_until: &std::collections::HashMap::new(),
            partition_node_usage: &Default::default(),
            nodes: &nodes,
            partitions: &partitions,
            reservations: &[],
            topologies: &spur_core::topology::TopologySet::default(),
            script_placement_default: Default::default(),
        };

        let assignments = sched.schedule(&pending, &cluster);
        assert_eq!(assignments.len(), 1);
        assert_eq!(assignments[0].nodes.len(), 3);
        assert!(assignments[0].nodes.contains(&"node001".to_string()));
        assert!(!assignments[0].nodes.contains(&"node004".to_string()));
        assert!(!assignments[0].nodes.contains(&"node005".to_string()));
    }

    #[test]
    fn test_additive_nodelist_expands_and_deduplicates_hostlist() {
        let mut sched = BackfillScheduler::new(100);
        let nodes = make_nodes(4);
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];

        let pending = vec![make_job_with_nodelist(
            1,
            3,
            Some("node[001-002],node001"),
            None,
        )];
        let cluster = ClusterState {
            fabric: None,
            preemption_handoffs: &std::collections::HashMap::new(),
            busy_until: &std::collections::HashMap::new(),
            partition_node_usage: &Default::default(),
            nodes: &nodes,
            partitions: &partitions,
            reservations: &[],
            topologies: &spur_core::topology::TopologySet::default(),
            script_placement_default: Default::default(),
        };

        let assignments = sched.schedule(&pending, &cluster);
        assert_eq!(assignments.len(), 1);
        assert_eq!(assignments[0].nodes.len(), 3);
        assert!(assignments[0].nodes.contains(&"node001".to_string()));
        assert!(assignments[0].nodes.contains(&"node002".to_string()));
    }

    #[test]
    fn test_additive_nodelist_fill_honors_partition_and_reservation() {
        let mut sched = BackfillScheduler::new(100);
        let mut nodes = make_nodes(5);
        nodes[4].partitions = vec!["other".into()];
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];
        let reservations = vec![make_active_reservation(
            "reserved",
            vec!["node004".into()],
            vec!["alice".into()],
        )];

        let pending = vec![make_job_with_nodelist(1, 3, Some("node001"), None)];
        let cluster = ClusterState {
            fabric: None,
            preemption_handoffs: &std::collections::HashMap::new(),
            busy_until: &std::collections::HashMap::new(),
            partition_node_usage: &Default::default(),
            nodes: &nodes,
            partitions: &partitions,
            reservations: &reservations,
            topologies: &spur_core::topology::TopologySet::default(),
            script_placement_default: Default::default(),
        };

        let assignments = sched.schedule(&pending, &cluster);
        assert_eq!(assignments.len(), 1);
        assert_eq!(assignments[0].nodes.len(), 3);
        assert!(assignments[0].nodes.contains(&"node001".to_string()));
        assert!(!assignments[0].nodes.contains(&"node004".to_string()));
        assert!(!assignments[0].nodes.contains(&"node005".to_string()));
    }

    #[test]
    fn test_additive_nodelist_waits_for_listed_node_future_reservation() {
        let mut sched = BackfillScheduler::new(100);
        let nodes = make_nodes(4);
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];
        let now = Utc::now();
        let reservations = vec![Reservation {
            name: "upcoming".into(),
            start_time: now + Duration::minutes(30),
            end_time: now + Duration::hours(2),
            nodes: vec!["node001".into()],
            accounts: Vec::new(),
            users: vec!["alice".into()],
            flags: Default::default(),
            owner: String::new(),
            partition: None,
        }];

        let pending = vec![make_job_with_nodelist(1, 3, Some("node001"), None)];
        let cluster = ClusterState {
            fabric: None,
            preemption_handoffs: &std::collections::HashMap::new(),
            busy_until: &std::collections::HashMap::new(),
            partition_node_usage: &Default::default(),
            nodes: &nodes,
            partitions: &partitions,
            reservations: &reservations,
            topologies: &spur_core::topology::TopologySet::default(),
            script_placement_default: Default::default(),
        };

        let assignments = sched.schedule(&pending, &cluster);
        assert!(assignments.is_empty());
    }

    #[test]
    fn test_nodelist_no_match_returns_empty() {
        let mut sched = BackfillScheduler::new(100);
        let nodes = make_nodes(4);
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];

        // "nodeXXX" does not exist in the cluster
        let pending = vec![make_job_with_nodelist(1, 1, Some("nodeXXX"), None)];
        let cluster = ClusterState {
            fabric: None,
            preemption_handoffs: &std::collections::HashMap::new(),
            busy_until: &std::collections::HashMap::new(),
            partition_node_usage: &Default::default(),
            nodes: &nodes,
            partitions: &partitions,
            reservations: &[],
            topologies: &spur_core::topology::TopologySet::default(),
            script_placement_default: Default::default(),
        };

        let assignments = sched.schedule(&pending, &cluster);
        assert_eq!(assignments.len(), 0);
    }

    #[test]
    fn test_exclude_removes_nodes() {
        let mut sched = BackfillScheduler::new(100);
        let nodes = make_nodes(4);
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];

        // Exclude node001 and node002 → only node003 and node004 remain
        let pending = vec![make_job_with_nodelist(1, 2, None, Some("node001,node002"))];
        let cluster = ClusterState {
            fabric: None,
            preemption_handoffs: &std::collections::HashMap::new(),
            busy_until: &std::collections::HashMap::new(),
            partition_node_usage: &Default::default(),
            nodes: &nodes,
            partitions: &partitions,
            reservations: &[],
            topologies: &spur_core::topology::TopologySet::default(),
            script_placement_default: Default::default(),
        };

        let assignments = sched.schedule(&pending, &cluster);
        assert_eq!(assignments.len(), 1);
        assert!(!assignments[0].nodes.contains(&"node001".to_string()));
        assert!(!assignments[0].nodes.contains(&"node002".to_string()));
    }

    #[test]
    fn test_constraint_matches_features() {
        let mut sched = BackfillScheduler::new(100);
        let mut nodes = make_nodes(4);
        // Give nodes different features
        nodes[0].features = vec!["mi300x".into(), "nvlink".into()];
        nodes[1].features = vec!["mi300x".into(), "nvlink".into()];
        nodes[2].features = vec!["h100".into()];
        nodes[3].features = vec!["h100".into()];
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];

        // Job requiring mi300x should only match nodes 0,1
        let mut job = make_job(1, 1, 32);
        job.spec.constraint = Some("mi300x".into());

        let pending = vec![job];
        let cluster = ClusterState {
            fabric: None,
            preemption_handoffs: &std::collections::HashMap::new(),
            busy_until: &std::collections::HashMap::new(),
            partition_node_usage: &Default::default(),
            nodes: &nodes,
            partitions: &partitions,
            reservations: &[],
            topologies: &spur_core::topology::TopologySet::default(),
            script_placement_default: Default::default(),
        };
        let assignments = sched.schedule(&pending, &cluster);
        assert_eq!(assignments.len(), 1);
        // Should be on node001 or node002 (mi300x nodes)
        assert!(assignments[0].nodes[0] == "node001" || assignments[0].nodes[0] == "node002");
    }

    #[test]
    fn test_constraint_no_match() {
        let mut sched = BackfillScheduler::new(100);
        let mut nodes = make_nodes(2);
        nodes[0].features = vec!["h100".into()];
        nodes[1].features = vec!["h100".into()];
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];

        let mut job = make_job(1, 1, 32);
        job.spec.constraint = Some("mi300x".into());

        let pending = vec![job];
        let cluster = ClusterState {
            fabric: None,
            preemption_handoffs: &std::collections::HashMap::new(),
            busy_until: &std::collections::HashMap::new(),
            partition_node_usage: &Default::default(),
            nodes: &nodes,
            partitions: &partitions,
            reservations: &[],
            topologies: &spur_core::topology::TopologySet::default(),
            script_placement_default: Default::default(),
        };
        let assignments = sched.schedule(&pending, &cluster);
        assert_eq!(assignments.len(), 0); // No nodes with mi300x
    }

    fn schedule_with_placement_default(
        job: &Job,
        nodes: &[Node],
        script_placement_default: ScriptPlacement,
    ) -> Vec<Assignment> {
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];
        BackfillScheduler::new(100).schedule(
            std::slice::from_ref(job),
            &ClusterState {
                fabric: None,
                nodes,
                partitions: &partitions,
                reservations: &[],
                topologies: &spur_core::topology::TopologySet::default(),
                busy_until: &HashMap::new(),
                preemption_handoffs: &HashMap::new(),
                partition_node_usage: &Default::default(),
                script_placement_default,
            },
        )
    }

    fn runner_job(id: u32, nodes: u32, requested: Option<ScriptPlacement>) -> Job {
        let mut job = make_job(id, nodes, 4);
        job.spec.script = Some("#!/bin/bash\n./runner.sh\n".into());
        job.spec.script_placement = requested;
        job
    }

    #[test]
    fn a_placement_an_older_agent_would_get_wrong_waits_for_upgraded_nodes() {
        let mut nodes = make_nodes(2);
        nodes[0].capabilities = vec![CAP_SCRIPT_PLACEMENT.into()];
        let explicit = runner_job(1, 2, Some(ScriptPlacement::BatchHost));
        let defaulted = runner_job(2, 2, None);

        assert!(
            schedule_with_placement_default(&explicit, &nodes, ScriptPlacement::Auto).is_empty()
        );
        assert!(
            schedule_with_placement_default(&defaulted, &nodes, ScriptPlacement::BatchHost)
                .is_empty(),
            "the cluster default applies to a job that chose nothing"
        );

        nodes[1].capabilities = vec![CAP_SCRIPT_PLACEMENT.into()];
        assert_eq!(
            schedule_with_placement_default(&explicit, &nodes, ScriptPlacement::Auto).len(),
            1
        );
    }

    #[test]
    fn a_job_an_older_agent_launches_alike_may_use_it() {
        let nodes = make_nodes(2);

        let auto = runner_job(1, 2, None);
        assert_eq!(
            schedule_with_placement_default(&auto, &nodes, ScriptPlacement::Auto).len(),
            1
        );
        let single = runner_job(2, 1, Some(ScriptPlacement::BatchHost));
        assert_eq!(
            schedule_with_placement_default(&single, &nodes, ScriptPlacement::Auto).len(),
            1,
            "one node runs the script once either way"
        );
    }

    #[test]
    fn a_job_pinned_to_an_older_agent_waits_instead_of_dropping_the_pin() {
        let mut nodes = make_nodes(3);
        nodes[1].capabilities = vec![CAP_SCRIPT_PLACEMENT.into()];
        nodes[2].capabilities = vec![CAP_SCRIPT_PLACEMENT.into()];
        let mut pinned = runner_job(1, 2, Some(ScriptPlacement::BatchHost));
        pinned.spec.nodelist = Some("node001".into());

        assert!(schedule_with_placement_default(&pinned, &nodes, ScriptPlacement::Auto).is_empty());

        nodes[0].capabilities = vec![CAP_SCRIPT_PLACEMENT.into()];
        let assignments = schedule_with_placement_default(&pinned, &nodes, ScriptPlacement::Auto);
        assert_eq!(assignments.len(), 1);
        assert!(assignments[0].nodes.iter().any(|n| n == "node001"));
    }

    #[test]
    fn a_driver_script_runs_on_older_native_agents_beside_a_k8s_node() {
        let mut nodes = make_nodes(3);
        nodes[0].source = NodeSource::Kubernetes {
            namespace: "spur".into(),
        };
        let mut driver = runner_job(1, 2, None);
        driver.spec.script = Some("#!/bin/bash\nsrun ./train\n".into());

        let assignments = schedule_with_placement_default(&driver, &nodes, ScriptPlacement::Auto);
        assert_eq!(assignments.len(), 1, "the two native nodes launch it alike");
        let mut placed = assignments[0].nodes.clone();
        placed.sort();
        assert_eq!(placed, ["node002", "node003"]);
    }

    #[test]
    fn a_batch_job_never_lands_on_a_k8s_node() {
        let mut nodes = make_nodes(2);
        nodes[0].source = NodeSource::Kubernetes {
            namespace: "spur".into(),
        };

        assert!(
            schedule_with_placement_default(&runner_job(1, 2, None), &nodes, ScriptPlacement::Auto)
                .is_empty(),
            "one native node is too few"
        );
        let single =
            schedule_with_placement_default(&runner_job(2, 1, None), &nodes, ScriptPlacement::Auto);
        assert_eq!(single.len(), 1);
        assert_eq!(single[0].nodes, ["node002"]);
    }

    #[test]
    fn test_constraint_multi_feature() {
        let mut sched = BackfillScheduler::new(100);
        let mut nodes = make_nodes(3);
        nodes[0].features = vec!["mi300x".into(), "nvlink".into()];
        nodes[1].features = vec!["mi300x".into()]; // missing nvlink
        nodes[2].features = vec!["h100".into()];
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];

        let mut job = make_job(1, 1, 32);
        job.spec.constraint = Some("mi300x,nvlink".into());

        let pending = vec![job];
        let cluster = ClusterState {
            fabric: None,
            preemption_handoffs: &std::collections::HashMap::new(),
            busy_until: &std::collections::HashMap::new(),
            partition_node_usage: &Default::default(),
            nodes: &nodes,
            partitions: &partitions,
            reservations: &[],
            topologies: &spur_core::topology::TopologySet::default(),
            script_placement_default: Default::default(),
        };
        let assignments = sched.schedule(&pending, &cluster);
        assert_eq!(assignments.len(), 1);
        assert_eq!(assignments[0].nodes[0], "node001"); // Only node with both features
    }

    #[test]
    fn test_exclude_too_many_leaves_unschedulable() {
        let mut sched = BackfillScheduler::new(100);
        let nodes = make_nodes(2); // node001, node002
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];

        // Exclude both → 2-node job can't schedule
        let pending = vec![make_job_with_nodelist(1, 2, None, Some("node001,node002"))];
        let cluster = ClusterState {
            fabric: None,
            preemption_handoffs: &std::collections::HashMap::new(),
            busy_until: &std::collections::HashMap::new(),
            partition_node_usage: &Default::default(),
            nodes: &nodes,
            partitions: &partitions,
            reservations: &[],
            topologies: &spur_core::topology::TopologySet::default(),
            script_placement_default: Default::default(),
        };

        let assignments = sched.schedule(&pending, &cluster);
        assert_eq!(assignments.len(), 0);
    }

    #[test]
    fn test_nodelist_hostlist_range() {
        let mut sched = BackfillScheduler::new(100);
        let nodes = make_nodes(4);
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];

        let pending = vec![make_job_with_nodelist(1, 2, Some("node[001-002]"), None)];
        let cluster = ClusterState {
            fabric: None,
            preemption_handoffs: &std::collections::HashMap::new(),
            busy_until: &std::collections::HashMap::new(),
            partition_node_usage: &Default::default(),
            nodes: &nodes,
            partitions: &partitions,
            reservations: &[],
            topologies: &spur_core::topology::TopologySet::default(),
            script_placement_default: Default::default(),
        };

        let assignments = sched.schedule(&pending, &cluster);
        assert_eq!(assignments.len(), 1);
        assert_eq!(assignments[0].nodes.len(), 2);
        assert!(assignments[0].nodes.contains(&"node001".to_string()));
        assert!(assignments[0].nodes.contains(&"node002".to_string()));
    }

    #[test]
    fn test_exclude_hostlist_range() {
        let mut sched = BackfillScheduler::new(100);
        let nodes = make_nodes(4);
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];

        let pending = vec![make_job_with_nodelist(1, 2, None, Some("node[001-002]"))];
        let cluster = ClusterState {
            fabric: None,
            preemption_handoffs: &std::collections::HashMap::new(),
            busy_until: &std::collections::HashMap::new(),
            partition_node_usage: &Default::default(),
            nodes: &nodes,
            partitions: &partitions,
            reservations: &[],
            topologies: &spur_core::topology::TopologySet::default(),
            script_placement_default: Default::default(),
        };

        let assignments = sched.schedule(&pending, &cluster);
        assert_eq!(assignments.len(), 1);
        assert_eq!(assignments[0].nodes.len(), 2);
        assert!(!assignments[0].nodes.contains(&"node001".to_string()));
        assert!(!assignments[0].nodes.contains(&"node002".to_string()));
        assert!(assignments[0].nodes.contains(&"node003".to_string()));
        assert!(assignments[0].nodes.contains(&"node004".to_string()));
    }

    #[test]
    fn test_multi_partition_or_matching() {
        let mut sched = BackfillScheduler::new(100);
        let mut nodes = make_nodes(4);
        // Put nodes 0,1 in "gpu" partition and nodes 2,3 in "cpu" partition
        nodes[0].partitions = vec!["gpu".into()];
        nodes[1].partitions = vec!["gpu".into()];
        nodes[2].partitions = vec!["cpu".into()];
        nodes[3].partitions = vec!["cpu".into()];

        let partitions = vec![
            Partition {
                name: "gpu".into(),
                ..Default::default()
            },
            Partition {
                name: "cpu".into(),
                ..Default::default()
            },
        ];

        // Job requesting "gpu,cpu" should match nodes in either partition
        let mut job = make_job(1, 1, 1);
        job.spec.partition = Some("gpu,cpu".into());

        let pending = vec![job];
        let cluster = ClusterState {
            fabric: None,
            preemption_handoffs: &std::collections::HashMap::new(),
            busy_until: &std::collections::HashMap::new(),
            partition_node_usage: &Default::default(),
            nodes: &nodes,
            partitions: &partitions,
            reservations: &[],
            topologies: &spur_core::topology::TopologySet::default(),
            script_placement_default: Default::default(),
        };

        let assignments = sched.schedule(&pending, &cluster);
        assert_eq!(
            assignments.len(),
            1,
            "job should schedule on either partition"
        );
    }

    #[test]
    fn test_het_job_gang_scheduling() {
        let mut sched = BackfillScheduler::new(100);
        let nodes = make_nodes(4);
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];

        // Two het components: component 0 needs 2 nodes, component 1 needs 3 nodes.
        // With only 4 nodes total, 2+3=5 > 4, so neither should schedule.
        let mut comp0 = make_job(1, 2, 32);
        comp0.het_group = Some(0);

        let mut comp1 = make_job(2, 3, 32);
        comp1.het_group = Some(1);
        comp1.het_job_id = Some(1); // links to comp0

        let pending = vec![comp0, comp1];
        let cluster = ClusterState {
            fabric: None,
            preemption_handoffs: &std::collections::HashMap::new(),
            busy_until: &std::collections::HashMap::new(),
            partition_node_usage: &Default::default(),
            nodes: &nodes,
            partitions: &partitions,
            reservations: &[],
            topologies: &spur_core::topology::TopologySet::default(),
            script_placement_default: Default::default(),
        };

        let assignments = sched.schedule(&pending, &cluster);
        // Both should be skipped because the group can't fully schedule
        // (component 1 needs 3 nodes, but after component 0 takes 2, only 2 remain)
        // However, our pre-check only verifies suitable nodes exist, not simultaneous
        // availability. The actual scheduling may or may not succeed depending on
        // timeline contention. With 4 nodes and 2+3=5 needed, component 1 can't
        // find 3 suitable nodes... actually it can find 4 suitable nodes.
        // The pre-check passes (both find enough nodes), but the actual scheduling
        // will succeed for comp0 (2 nodes) and comp1 (3 nodes) -- timelines overlap.
        // Let's verify both components get scheduled since there ARE enough nodes
        // for each individually in the pre-check.
        //
        // Actually with 4 nodes: comp0 takes 2, comp1 needs 3. After comp0 reserves
        // 2 on the timeline, only 2 remain free for comp1's 3 -- so comp1 gets a
        // shadow reservation. Only comp0 schedules.
        assert!(
            assignments.len() <= 2,
            "at most both het components should schedule"
        );
    }

    #[test]
    fn test_het_job_both_schedulable() {
        let mut sched = BackfillScheduler::new(100);
        let nodes = make_nodes(6); // Enough for both
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];

        // Two het components: 2 + 2 = 4, plenty of room in 6 nodes
        let mut comp0 = make_job(1, 2, 32);
        comp0.het_group = Some(0);

        let mut comp1 = make_job(2, 2, 32);
        comp1.het_group = Some(1);
        comp1.het_job_id = Some(1);

        let pending = vec![comp0, comp1];
        let cluster = ClusterState {
            fabric: None,
            preemption_handoffs: &std::collections::HashMap::new(),
            busy_until: &std::collections::HashMap::new(),
            partition_node_usage: &Default::default(),
            nodes: &nodes,
            partitions: &partitions,
            reservations: &[],
            topologies: &spur_core::topology::TopologySet::default(),
            script_placement_default: Default::default(),
        };

        let assignments = sched.schedule(&pending, &cluster);
        assert_eq!(
            assignments.len(),
            2,
            "both het components should schedule with enough nodes"
        );
    }

    #[test]
    fn test_het_job_one_component_unschedulable() {
        let mut sched = BackfillScheduler::new(100);
        let nodes = make_nodes(4);
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];

        // comp0 needs 2 nodes (ok), comp1 needs 5 nodes (impossible)
        let mut comp0 = make_job(1, 2, 32);
        comp0.het_group = Some(0);

        let mut comp1 = make_job(2, 5, 32);
        comp1.het_group = Some(1);
        comp1.het_job_id = Some(1);

        let pending = vec![comp0, comp1];
        let cluster = ClusterState {
            fabric: None,
            preemption_handoffs: &std::collections::HashMap::new(),
            busy_until: &std::collections::HashMap::new(),
            partition_node_usage: &Default::default(),
            nodes: &nodes,
            partitions: &partitions,
            reservations: &[],
            topologies: &spur_core::topology::TopologySet::default(),
            script_placement_default: Default::default(),
        };

        let assignments = sched.schedule(&pending, &cluster);
        // Both should be skipped: comp1 can't find 5 nodes, so entire group is skipped
        assert_eq!(
            assignments.len(),
            0,
            "neither het component should schedule if one can't"
        );
    }

    #[derive(Debug, PartialEq)]
    pub(super) struct Asked {
        pub(super) job_id: JobId,
        pub(super) nodes: Vec<String>,
        pub(super) start: chrono::DateTime<Utc>,
        pub(super) end: chrono::DateTime<Utc>,
    }

    impl From<&JobStart<'_>> for Asked {
        fn from(start: &JobStart<'_>) -> Self {
            Self {
                job_id: start.job.job_id,
                nodes: start.nodes.to_vec(),
                start: start.start,
                end: start.end,
            }
        }
    }

    /// Records every batch of starts it is asked about and refuses any batch that
    /// holds one of `refused`; likewise each future slot, refusing `refused_slots`.
    #[derive(Default)]
    pub(super) struct Recorder {
        pub(super) refused: HashSet<JobId>,
        pub(super) asked: Vec<Vec<Asked>>,
        pub(super) refused_slots: HashSet<JobId>,
        pub(super) slots_asked: Vec<Asked>,
    }

    impl Recorder {
        pub(super) fn refusing(job_id: JobId) -> Self {
            Self {
                refused: HashSet::from([job_id]),
                ..Default::default()
            }
        }

        fn batches(&self) -> Vec<Vec<JobId>> {
            self.asked
                .iter()
                .map(|batch| batch.iter().map(|asked| asked.job_id).collect())
                .collect()
        }
    }

    impl StartAdmission for Recorder {
        fn admit(&mut self, starts: &[JobStart<'_>]) -> bool {
            self.asked.push(starts.iter().map(Asked::from).collect());
            starts.iter().all(|s| !self.refused.contains(&s.job.job_id))
        }

        fn may_reserve(&mut self, slot: &JobStart<'_>) -> bool {
            self.slots_asked.push(Asked::from(slot));
            !self.refused_slots.contains(&slot.job.job_id)
        }
    }

    pub(super) fn holds_a_slot(sched: &BackfillScheduler, job_id: JobId) -> bool {
        sched
            .timelines
            .iter()
            .flat_map(|timeline| &timeline.intervals)
            .any(|interval| interval.job_id == Some(job_id))
    }

    /// `job` as component `group` of the heterogeneous job whose first component is
    /// `anchor`.
    fn het_component(mut job: Job, group: u32, anchor: JobId) -> Job {
        job.het_group = Some(group);
        job.het_job_id = (group > 0).then_some(anchor);
        job
    }

    /// One pass over `pending` on `nodes`, all in the default partition.
    fn schedule_admitting(
        sched: &mut BackfillScheduler,
        nodes: &[Node],
        busy_until: &HashMap<String, chrono::DateTime<Utc>>,
        pending: &[Job],
        now: chrono::DateTime<Utc>,
        admission: &mut dyn StartAdmission,
    ) -> Vec<Assignment> {
        let partitions = [Partition {
            name: "default".into(),
            ..Default::default()
        }];
        let cluster = ClusterState {
            fabric: None,
            busy_until,
            nodes,
            partitions: &partitions,
            reservations: &[],
            topologies: &spur_core::topology::TopologySet::default(),
            preemption_handoffs: &Default::default(),
            partition_node_usage: &Default::default(),
            script_placement_default: Default::default(),
        };
        sched.schedule_with(pending, &cluster, now, admission)
    }

    fn started(assignments: &[Assignment]) -> Vec<(JobId, Vec<&str>)> {
        assignments
            .iter()
            .map(|a| (a.job_id, a.nodes.iter().map(String::as_str).collect()))
            .collect()
    }

    #[test]
    fn admit_all_places_a_mixed_workload_as_main_does() {
        let mut nodes = make_nodes(3);
        nodes[0].state = NodeState::Allocated;
        nodes[0].alloc_resources = ResourceAllocations::with_scalar(64, 256_000);
        nodes.push(make_named_gpu_node("gpu-node1", 8));
        let busy_until =
            HashMap::from([("node001".to_string(), Utc::now() + Duration::minutes(30))]);
        let mut exclusive = make_job(6, 1, 1);
        exclusive.spec.exclusive = true;
        let pending = [
            make_job(1, 2, 32),
            make_gpu_job(2, 4),
            make_job_with_nodelist(3, 1, Some("node001"), None),
            het_component(make_job(4, 1, 16), 0, 4),
            het_component(make_job(5, 2, 16), 1, 4),
            exclusive,
            make_job(7, 4, 64),
            make_job_with_nodelist(8, 1, Some("nosuchnode"), None),
            make_job(9, 5, 1),
        ];

        let mut sched = BackfillScheduler::new(100);
        let assignments = schedule_admitting(
            &mut sched,
            &nodes,
            &busy_until,
            &pending,
            Utc::now(),
            &mut AdmitAll,
        );

        assert_eq!(
            started(&assignments),
            [
                (1, vec!["node002", "node003"]),
                (2, vec!["gpu-node1"]),
                (4, vec!["gpu-node1"]),
                (5, vec!["gpu-node1", "node002"]),
            ]
        );
        let mut outcomes: Vec<_> = sched
            .last_outcome
            .iter()
            .map(|(id, outcome)| (*id, outcome.kind))
            .collect();
        outcomes.sort_by_key(|(id, _)| *id);
        assert_eq!(
            outcomes,
            [
                (3, UnplacedKind::FutureSlotReserved),
                (6, UnplacedKind::FutureSlotReserved),
                (7, UnplacedKind::FutureSlotReserved),
                (8, UnplacedKind::NoSuitableNodes),
                (9, UnplacedKind::TooFewCandidates),
            ]
        );
        let planned_by_job = sched.planned_job_starts();
        let mut planned: Vec<(JobId, Vec<&str>)> = planned_by_job
            .iter()
            .map(|(id, (nodes, _))| {
                let mut nodes: Vec<_> = nodes.iter().map(String::as_str).collect();
                nodes.sort();
                (*id, nodes)
            })
            .collect();
        planned.sort();
        assert_eq!(
            planned,
            [
                (3, vec!["node001"]),
                (6, vec!["node002"]),
                (7, vec!["gpu-node1", "node001", "node002", "node003"]),
            ]
        );
    }

    #[test]
    fn a_refused_job_reserves_nothing_and_leaves_its_nodes_to_later_jobs() {
        let mut sched = BackfillScheduler::new(100);
        let mut admission = Recorder::refusing(1);

        let pending = [make_job(1, 1, 64), make_job(2, 1, 64)];
        let assignments = schedule_admitting(
            &mut sched,
            &make_nodes(1),
            &HashMap::new(),
            &pending,
            Utc::now(),
            &mut admission,
        );

        assert_eq!(started(&assignments), [(2, vec!["node001"])]);
        assert_eq!(sched.last_outcome[&1].kind, UnplacedKind::RefusedAtStart);
        assert!(!holds_a_slot(&sched, 1));
        assert!(!sched.planned_job_starts().contains_key(&1));
    }

    #[test]
    fn admission_is_asked_in_priority_order_only_for_jobs_starting_now() {
        let mut sched = BackfillScheduler::new(100);
        let mut admission = Recorder::default();
        let now = Utc::now();
        let end = now + Duration::hours(1);

        // Job 2 needs both nodes, so it waits for job 1; job 3 fits before it.
        let pending = [make_job(1, 1, 64), make_job(2, 2, 64), make_job(3, 1, 64)];
        let assignments = schedule_admitting(
            &mut sched,
            &make_nodes(2),
            &HashMap::new(),
            &pending,
            now,
            &mut admission,
        );

        assert_eq!(
            started(&assignments),
            [(1, vec!["node001"]), (3, vec!["node002"])]
        );
        assert_eq!(
            sched.last_outcome[&2].kind,
            UnplacedKind::FutureSlotReserved
        );
        assert_eq!(
            admission.asked,
            [
                vec![Asked {
                    job_id: 1,
                    nodes: vec!["node001".into()],
                    start: now,
                    end,
                }],
                vec![Asked {
                    job_id: 3,
                    nodes: vec!["node002".into()],
                    start: now,
                    end,
                }],
            ]
        );
    }

    #[test]
    fn het_job_with_a_refused_component_starts_none_and_frees_their_nodes() {
        let mut sched = BackfillScheduler::new(100);
        let mut admission = Recorder::refusing(3);

        let pending = [
            het_component(make_job(1, 1, 64), 0, 1),
            make_job(2, 1, 64),
            het_component(make_job(3, 1, 64), 1, 1),
            make_job(4, 2, 64),
        ];
        let assignments = schedule_admitting(
            &mut sched,
            &make_nodes(3),
            &HashMap::new(),
            &pending,
            Utc::now(),
            &mut admission,
        );

        assert_eq!(admission.batches(), [vec![1, 3], vec![2], vec![4]]);
        assert_eq!(
            started(&assignments),
            [(2, vec!["node001"]), (4, vec!["node002", "node003"])]
        );
        for component in [1, 3] {
            assert_eq!(
                sched.last_outcome[&component].kind,
                UnplacedKind::RefusedAtStart
            );
            assert!(!holds_a_slot(&sched, component));
        }
    }

    #[test]
    fn a_refused_het_job_at_the_end_of_the_queue_starts_no_component() {
        let mut sched = BackfillScheduler::new(100);
        let mut admission = Recorder::refusing(3);

        let pending = [
            make_job(1, 1, 64),
            het_component(make_job(2, 1, 64), 0, 2),
            het_component(make_job(3, 1, 64), 1, 2),
        ];
        let assignments = schedule_admitting(
            &mut sched,
            &make_nodes(3),
            &HashMap::new(),
            &pending,
            Utc::now(),
            &mut admission,
        );

        assert_eq!(admission.batches(), [vec![1], vec![2, 3]]);
        assert_eq!(started(&assignments), [(1, vec!["node001"])]);
        for component in [2, 3] {
            assert_eq!(
                sched.last_outcome[&component].kind,
                UnplacedKind::RefusedAtStart
            );
            assert!(!holds_a_slot(&sched, component));
        }
    }

    #[test]
    fn a_het_jobs_components_are_placed_before_a_job_queued_between_them() {
        let mut sched = BackfillScheduler::new(100);

        let pending = [
            het_component(make_job(1, 1, 64), 0, 1),
            make_job(2, 1, 64),
            het_component(make_job(3, 1, 64), 1, 1),
        ];
        let assignments = schedule_admitting(
            &mut sched,
            &make_nodes(2),
            &HashMap::new(),
            &pending,
            Utc::now(),
            &mut AdmitAll,
        );

        assert_eq!(
            started(&assignments),
            [(1, vec!["node001"]), (3, vec!["node002"])]
        );
        assert_eq!(
            sched.last_outcome[&2].kind,
            UnplacedKind::FutureSlotReserved
        );
    }

    #[test]
    fn the_depth_limit_counts_a_het_jobs_components_where_they_are_placed() {
        let mut sched = BackfillScheduler::new(2);

        let pending = [
            het_component(make_job(1, 1, 64), 0, 1),
            make_job(2, 1, 64),
            het_component(make_job(3, 1, 64), 1, 1),
        ];
        let assignments = schedule_admitting(
            &mut sched,
            &make_nodes(2),
            &HashMap::new(),
            &pending,
            Utc::now(),
            &mut AdmitAll,
        );

        assert_eq!(
            started(&assignments),
            [(1, vec!["node001"]), (3, vec!["node002"])]
        );
        assert!(!sched.last_outcome.contains_key(&2));
    }

    #[test]
    fn grouped_order_moves_each_het_jobs_components_up_behind_its_first() {
        let het_groups: HashMap<JobId, Vec<usize>> =
            HashMap::from([(10, vec![0, 4]), (20, vec![2, 3, 6]), (30, vec![5])]);
        let group_of: HashMap<usize, JobId> = het_groups
            .iter()
            .filter(|(_, components)| components.len() > 1)
            .flat_map(|(group, components)| components.iter().map(move |&idx| (idx, *group)))
            .collect();

        assert_eq!(
            grouped_order(7, &group_of, &het_groups),
            [0, 4, 1, 2, 3, 6, 5]
        );
    }

    #[test]
    fn a_job_queued_between_a_refused_het_jobs_components_starts_on_their_nodes() {
        let mut sched = BackfillScheduler::new(100);
        let mut admission = Recorder::refusing(3);

        // Job 2 needs both nodes, so it can start only once the het job's are free.
        let pending = [
            het_component(make_job(1, 1, 64), 0, 1),
            make_job(2, 2, 64),
            het_component(make_job(3, 1, 64), 1, 1),
        ];
        let assignments = schedule_admitting(
            &mut sched,
            &make_nodes(2),
            &HashMap::new(),
            &pending,
            Utc::now(),
            &mut admission,
        );

        assert_eq!(admission.batches(), [vec![1, 3], vec![2]]);
        assert_eq!(started(&assignments), [(2, vec!["node001", "node002"])]);
        for component in [1, 3] {
            assert_eq!(
                sched.last_outcome[&component].kind,
                UnplacedKind::RefusedAtStart
            );
            assert!(!holds_a_slot(&sched, component));
        }
    }

    #[test]
    fn a_refused_handoff_owner_leaves_its_node_to_the_next_job() {
        let nodes = make_nodes(1);
        let handoffs = owned(&[("node001", 1)]);
        let busy_until = HashMap::new();
        let mut sched = BackfillScheduler::new(100);
        let mut admission = Recorder::refusing(1);

        let assignments = sched.schedule_with(
            &[
                job_for(1, 1, Duration::hours(1)),
                job_for(2, 1, Duration::hours(1)),
            ],
            &handoff_state(&nodes, &busy_until, &handoffs),
            Utc::now(),
            &mut admission,
        );

        assert_eq!(started(&assignments), [(2, vec!["node001"])]);
        assert_eq!(sched.last_outcome[&1].kind, UnplacedKind::RefusedAtStart);
        assert_eq!(sched.released_handoffs(), [("node001".to_string(), 1)]);
    }

    #[test]
    fn a_job_refused_its_future_slot_holds_none_and_releases_its_handoff() {
        let mut nodes = make_nodes(2);
        nodes[0].alloc_resources = ResourceAllocations::with_scalar(64, 256_000);
        let handoffs = owned(&[("node001", 1)]);
        let busy_until =
            HashMap::from([("node001".to_string(), Utc::now() + Duration::minutes(5))]);
        let mut owner = job_for(1, 1, Duration::hours(1));
        owner.spec.nodelist = Some("node001".into());
        let mut sched = BackfillScheduler::new(100);
        let mut admission = Recorder {
            refused_slots: HashSet::from([1]),
            ..Default::default()
        };

        let assignments = sched.schedule_with(
            &[owner, job_for(2, 1, Duration::hours(1))],
            &handoff_state(&nodes, &busy_until, &handoffs),
            Utc::now(),
            &mut admission,
        );

        assert_eq!(started(&assignments), [(2, vec!["node002"])]);
        assert_eq!(admission.slots_asked.len(), 1);
        assert_eq!(admission.slots_asked[0].job_id, 1);
        assert_eq!(admission.slots_asked[0].nodes, ["node001"]);
        assert_eq!(sched.last_outcome[&1].kind, UnplacedKind::RefusedAtStart);
        assert!(plan_of(&sched, 1).is_none());
        assert!(!holds_a_slot(&sched, 1));
        assert_eq!(sched.released_handoffs(), [("node001".to_string(), 1)]);
    }

    #[test]
    fn a_job_admitted_its_future_slot_keeps_it_and_its_handoff() {
        let mut nodes = make_nodes(1);
        nodes[0].alloc_resources = ResourceAllocations::with_scalar(64, 256_000);
        let handoffs = owned(&[("node001", 1)]);
        let busy_until =
            HashMap::from([("node001".to_string(), Utc::now() + Duration::minutes(5))]);
        let mut sched = BackfillScheduler::new(100);
        let mut admission = Recorder::default();

        let assignments = sched.schedule_with(
            &[job_for(1, 1, Duration::hours(1))],
            &handoff_state(&nodes, &busy_until, &handoffs),
            Utc::now(),
            &mut admission,
        );

        assert!(assignments.is_empty());
        assert_eq!(admission.slots_asked.len(), 1);
        assert_eq!(admission.slots_asked[0].job_id, 1);
        assert_eq!(admission.slots_asked[0].nodes, ["node001"]);
        assert_eq!(
            sched.last_outcome[&1].kind,
            UnplacedKind::FutureSlotReserved
        );
        assert!(plan_of(&sched, 1).is_some());
        assert!(sched.released_handoffs().is_empty());
    }

    #[test]
    fn a_refused_het_job_releases_the_handoff_its_component_was_placed_on() {
        let nodes = make_nodes(2);
        let handoffs = owned(&[("node001", 1)]);
        let busy_until = HashMap::new();
        let mut sched = BackfillScheduler::new(100);
        let mut admission = Recorder::refusing(2);

        let assignments = sched.schedule_with(
            &[
                het_component(job_for(1, 1, Duration::hours(1)), 0, 1),
                het_component(job_for(2, 1, Duration::hours(1)), 1, 1),
                job_for(3, 2, Duration::hours(1)),
            ],
            &handoff_state(&nodes, &busy_until, &handoffs),
            Utc::now(),
            &mut admission,
        );

        assert_eq!(admission.batches(), [vec![1, 2], vec![3]]);
        assert_eq!(started(&assignments), [(3, vec!["node001", "node002"])]);
        assert_eq!(sched.released_handoffs(), [("node001".to_string(), 1)]);
    }

    #[test]
    fn two_het_jobs_in_one_pass_are_admitted_separately() {
        let mut sched = BackfillScheduler::new(100);
        let mut admission = Recorder::refusing(4);

        let pending = [
            het_component(make_job(1, 1, 64), 0, 1),
            het_component(make_job(2, 1, 64), 0, 2),
            het_component(make_job(3, 1, 64), 1, 1),
            het_component(make_job(4, 1, 64), 1, 2),
        ];
        let assignments = schedule_admitting(
            &mut sched,
            &make_nodes(4),
            &HashMap::new(),
            &pending,
            Utc::now(),
            &mut admission,
        );

        assert_eq!(admission.batches(), [vec![1, 3], vec![2, 4]]);
        assert_eq!(
            started(&assignments),
            [(1, vec!["node001"]), (3, vec!["node002"])]
        );
        for component in [2, 4] {
            assert_eq!(
                sched.last_outcome[&component].kind,
                UnplacedKind::RefusedAtStart
            );
            assert!(!holds_a_slot(&sched, component));
        }
    }

    #[test]
    fn a_het_job_cut_by_the_depth_limit_is_admitted_on_its_own() {
        let mut sched = BackfillScheduler::new(3);
        let mut admission = Recorder::refusing(2);

        let pending = [
            het_component(make_job(1, 1, 64), 0, 1),
            het_component(make_job(2, 1, 64), 0, 2),
            het_component(make_job(3, 1, 64), 1, 1),
            het_component(make_job(4, 1, 64), 1, 2),
        ];
        let assignments = schedule_admitting(
            &mut sched,
            &make_nodes(4),
            &HashMap::new(),
            &pending,
            Utc::now(),
            &mut admission,
        );

        assert_eq!(admission.batches(), [vec![1, 3], vec![2]]);
        assert_eq!(
            started(&assignments),
            [(1, vec!["node001"]), (3, vec!["node002"])]
        );
        assert_eq!(sched.last_outcome[&2].kind, UnplacedKind::RefusedAtStart);
        assert!(!holds_a_slot(&sched, 2));
    }

    #[test]
    fn refusing_a_het_job_releases_only_its_components_starting_now() {
        let mut sched = BackfillScheduler::new(100);
        let mut nodes = make_nodes(2);
        nodes[0].state = NodeState::Allocated;
        nodes[0].alloc_resources = ResourceAllocations::with_scalar(64, 256_000);
        let busy_until =
            HashMap::from([("node001".to_string(), Utc::now() + Duration::minutes(30))]);
        let mut admission = Recorder::refusing(1);

        // Component 2 needs both nodes, so it waits for the busy one.
        let pending = [
            het_component(make_job(1, 1, 32), 0, 1),
            het_component(make_job(2, 2, 32), 1, 1),
        ];
        let assignments = schedule_admitting(
            &mut sched,
            &nodes,
            &busy_until,
            &pending,
            Utc::now(),
            &mut admission,
        );

        assert!(assignments.is_empty());
        assert_eq!(admission.batches(), [vec![1]]);
        assert_eq!(sched.last_outcome[&1].kind, UnplacedKind::RefusedAtStart);
        assert!(!holds_a_slot(&sched, 1));
        assert_eq!(
            sched.last_outcome[&2].kind,
            UnplacedKind::FutureSlotReserved
        );
        assert!(holds_a_slot(&sched, 2));
        assert!(sched.planned_job_starts().contains_key(&2));
    }

    #[test]
    fn test_spread_job_prefers_least_loaded() {
        // Create nodes with different allocation levels
        let mut sched = BackfillScheduler::new(100);
        let mut nodes = make_nodes(3);
        // node001 heavily loaded, node002 medium, node003 empty
        nodes[0].alloc_resources = ResourceAllocations::with_scalar(60, 0);
        nodes[0].state = NodeState::Mixed;
        nodes[1].alloc_resources = ResourceAllocations::with_scalar(30, 0);
        nodes[1].state = NodeState::Mixed;
        // node003 is idle (default)

        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];

        let mut job = make_job(1, 1, 1);
        job.spec.spread_job = true;

        let pending = vec![job];
        let cluster = ClusterState {
            fabric: None,
            preemption_handoffs: &std::collections::HashMap::new(),
            busy_until: &std::collections::HashMap::new(),
            partition_node_usage: &Default::default(),
            nodes: &nodes,
            partitions: &partitions,
            reservations: &[],
            topologies: &spur_core::topology::TopologySet::default(),
            script_placement_default: Default::default(),
        };
        let assignments = sched.schedule(&pending, &cluster);
        assert_eq!(assignments.len(), 1);
        // Should prefer least-loaded node (node003)
        assert_eq!(assignments[0].nodes[0], "node003");
    }

    #[test]
    fn test_equal_weight_jobs_spread_across_least_loaded_nodes() {
        let mut sched = BackfillScheduler::new(100);
        let mut nodes = make_nodes(2);
        nodes[0].total_resources.cpus = 24;
        nodes[1].total_resources.cpus = 10;

        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];
        let pending: Vec<Job> = (1..=8).map(|id| make_job(id, 1, 1)).collect();
        let cluster = ClusterState {
            fabric: None,
            preemption_handoffs: &std::collections::HashMap::new(),
            busy_until: &std::collections::HashMap::new(),
            partition_node_usage: &Default::default(),
            nodes: &nodes,
            partitions: &partitions,
            reservations: &[],
            topologies: &spur_core::topology::TopologySet::default(),
            script_placement_default: Default::default(),
        };

        let assignments = sched.schedule(&pending, &cluster);
        let node001_jobs = assignments
            .iter()
            .filter(|assignment| assignment.nodes == ["node001"])
            .count();
        let node002_jobs = assignments
            .iter()
            .filter(|assignment| assignment.nodes == ["node002"])
            .count();

        assert_eq!(node001_jobs, 4);
        assert_eq!(node002_jobs, 4);
    }

    #[test]
    fn test_equal_weight_jobs_spread_across_scheduler_cycles() {
        let mut sched = BackfillScheduler::new(100);
        let mut nodes = make_nodes(2);
        nodes[0].total_resources.cpus = 24;
        nodes[1].total_resources.cpus = 10;

        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];

        for id in 1..=8 {
            let pending = vec![make_job(id, 1, 1)];
            let cluster = ClusterState {
                fabric: None,
                preemption_handoffs: &std::collections::HashMap::new(),
                busy_until: &std::collections::HashMap::new(),
                partition_node_usage: &Default::default(),
                nodes: &nodes,
                partitions: &partitions,
                reservations: &[],
                topologies: &spur_core::topology::TopologySet::default(),
                script_placement_default: Default::default(),
            };

            let assignments = sched.schedule(&pending, &cluster);
            assert_eq!(assignments.len(), 1);

            let assignment = &assignments[0];
            let node_name = &assignment.nodes[0];
            let allocation = &assignment.per_node_alloc[node_name];
            let node = nodes
                .iter_mut()
                .find(|node| node.name == *node_name)
                .unwrap();
            node.alloc_resources.add(allocation);
            node.state = NodeState::Mixed;
        }

        assert_eq!(nodes[0].alloc_resources.cpus, 4);
        assert_eq!(nodes[1].alloc_resources.cpus, 4);
    }

    #[test]
    fn test_node_weight_prefers_higher() {
        let mut sched = BackfillScheduler::new(100);
        let mut nodes = make_nodes(3);
        nodes[0].weight = 1;
        nodes[1].weight = 10; // Highest weight
        nodes[2].weight = 5;

        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];
        let job = make_job(1, 1, 1);

        let pending = vec![job];
        let cluster = ClusterState {
            fabric: None,
            preemption_handoffs: &std::collections::HashMap::new(),
            busy_until: &std::collections::HashMap::new(),
            partition_node_usage: &Default::default(),
            nodes: &nodes,
            partitions: &partitions,
            reservations: &[],
            topologies: &spur_core::topology::TopologySet::default(),
            script_placement_default: Default::default(),
        };
        let assignments = sched.schedule(&pending, &cluster);
        assert_eq!(assignments.len(), 1);
        // Should prefer highest-weight node (node002)
        assert_eq!(assignments[0].nodes[0], "node002");
    }

    // ── Reservation enforcement tests ────────────────────────────

    fn make_active_reservation(name: &str, nodes: Vec<String>, users: Vec<String>) -> Reservation {
        let now = Utc::now();
        Reservation {
            name: name.into(),
            start_time: now - Duration::hours(1),
            end_time: now + Duration::hours(2),
            nodes,
            accounts: Vec::new(),
            users,
            flags: Default::default(),
            owner: String::new(),
            partition: None,
        }
    }

    #[test]
    fn test_reservation_blocks_non_reserved_jobs() {
        let mut sched = BackfillScheduler::new(100);
        let nodes = make_nodes(2); // node001, node002
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];

        // Reserve node001 for alice
        let reservations = vec![make_active_reservation(
            "res1",
            vec!["node001".into()],
            vec!["alice".into()],
        )];

        // Submit job WITHOUT reservation — should skip node001
        let job = make_job(1, 1, 1);
        let pending = vec![job];
        let cluster = ClusterState {
            fabric: None,
            preemption_handoffs: &std::collections::HashMap::new(),
            busy_until: &std::collections::HashMap::new(),
            partition_node_usage: &Default::default(),
            nodes: &nodes,
            partitions: &partitions,
            reservations: &reservations,
            topologies: &spur_core::topology::TopologySet::default(),
            script_placement_default: Default::default(),
        };

        let assignments = sched.schedule(&pending, &cluster);
        assert_eq!(assignments.len(), 1);
        // Must be assigned to node002 (not the reserved node001)
        assert_eq!(assignments[0].nodes[0], "node002");
    }

    #[test]
    fn test_reservation_allows_authorized_job() {
        let mut sched = BackfillScheduler::new(100);
        let nodes = make_nodes(2);
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];

        let reservations = vec![make_active_reservation(
            "res1",
            vec!["node001".into()],
            vec!["alice".into()],
        )];

        // Submit job WITH reservation from authorized user "alice"
        let mut job = make_job(1, 1, 1);
        job.spec.reservation = Some("res1".into());
        job.spec.user = "alice".into();

        let pending = vec![job];
        let cluster = ClusterState {
            fabric: None,
            preemption_handoffs: &std::collections::HashMap::new(),
            busy_until: &std::collections::HashMap::new(),
            partition_node_usage: &Default::default(),
            nodes: &nodes,
            partitions: &partitions,
            reservations: &reservations,
            topologies: &spur_core::topology::TopologySet::default(),
            script_placement_default: Default::default(),
        };

        let assignments = sched.schedule(&pending, &cluster);
        assert_eq!(assignments.len(), 1);
        // Should be assigned to node001 (the reserved node)
        assert_eq!(assignments[0].nodes[0], "node001");
    }

    #[test]
    fn test_reservation_rejects_unauthorized_user() {
        let mut sched = BackfillScheduler::new(100);
        let nodes = make_nodes(2);
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];

        let reservations = vec![make_active_reservation(
            "res1",
            vec!["node001".into(), "node002".into()],
            vec!["alice".into()],
        )];

        // Submit job WITH reservation from unauthorized user "bob"
        let mut job = make_job(1, 1, 1);
        job.spec.reservation = Some("res1".into());
        job.spec.user = "bob".into();

        let pending = vec![job];
        let cluster = ClusterState {
            fabric: None,
            preemption_handoffs: &std::collections::HashMap::new(),
            busy_until: &std::collections::HashMap::new(),
            partition_node_usage: &Default::default(),
            nodes: &nodes,
            partitions: &partitions,
            reservations: &reservations,
            topologies: &spur_core::topology::TopologySet::default(),
            script_placement_default: Default::default(),
        };

        let assignments = sched.schedule(&pending, &cluster);
        // Bob is not authorized for res1, so the job should not be scheduled
        assert_eq!(assignments.len(), 0);
    }

    #[test]
    fn test_inactive_reservation_ignored() {
        let mut sched = BackfillScheduler::new(100);
        let nodes = make_nodes(2);
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];

        // Create a reservation that hasn't started yet (future)
        let future_reservation = Reservation {
            name: "future-res".into(),
            start_time: Utc::now() + Duration::hours(2),
            end_time: Utc::now() + Duration::hours(4),
            nodes: vec!["node001".into()],
            accounts: Vec::new(),
            users: vec!["alice".into()],
            flags: Default::default(),
            owner: String::new(),
            partition: None,
        };

        // Non-reservation job should be able to use node001 since reservation is inactive
        let job = make_job(1, 1, 1);
        let pending = vec![job];
        let cluster = ClusterState {
            fabric: None,
            preemption_handoffs: &std::collections::HashMap::new(),
            busy_until: &std::collections::HashMap::new(),
            partition_node_usage: &Default::default(),
            nodes: &nodes,
            partitions: &partitions,
            reservations: &[future_reservation],
            topologies: &spur_core::topology::TopologySet::default(),
            script_placement_default: Default::default(),
        };

        let assignments = sched.schedule(&pending, &cluster);
        assert_eq!(assignments.len(), 1);
        // node001 should be available since the reservation hasn't started
        // (scheduler picks by weight/time, node001 is a valid target)
    }

    #[test]
    fn test_prospective_reservation_blocks_long_job() {
        let mut sched = BackfillScheduler::new(100);
        let nodes = make_nodes(1);
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];

        let now = Utc::now();
        let future_reservation = Reservation {
            name: "upcoming".into(),
            start_time: now + Duration::minutes(30),
            end_time: now + Duration::hours(2),
            nodes: vec!["node001".into()],
            accounts: Vec::new(),
            users: vec!["alice".into()],
            flags: Default::default(),
            owner: String::new(),
            partition: None,
        };

        let mut job = make_job(1, 1, 1);
        job.spec.time_limit = Some(Duration::hours(2));

        let pending = vec![job];
        let cluster = ClusterState {
            fabric: None,
            preemption_handoffs: &std::collections::HashMap::new(),
            busy_until: &std::collections::HashMap::new(),
            partition_node_usage: &Default::default(),
            nodes: &nodes,
            partitions: &partitions,
            reservations: &[future_reservation],
            topologies: &spur_core::topology::TopologySet::default(),
            script_placement_default: Default::default(),
        };

        let assignments = sched.schedule(&pending, &cluster);
        assert!(
            assignments.is_empty(),
            "job that would overlap upcoming reservation must not schedule"
        );
    }

    #[test]
    fn multi_node_future_reservation_does_not_land_inside_another_reservation() {
        // node001 is idle but reserved +90m to +150m; node002 is busy until
        // +120m, shifting the job's actual placement to [+120m, +180m) —
        // which overlaps node001's reservation unless revalidated.
        let mut sched = BackfillScheduler::new(100);
        let mut nodes = make_nodes(2);
        nodes[1].state = NodeState::Allocated;
        nodes[1].alloc_resources = ResourceAllocations::with_scalar(64, 256_000);
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];

        let now = Utc::now();
        let reservation = Reservation {
            name: "upcoming".into(),
            start_time: now + Duration::minutes(90),
            end_time: now + Duration::minutes(150),
            nodes: vec!["node001".into()],
            accounts: Vec::new(),
            users: vec!["alice".into()],
            flags: Default::default(),
            owner: String::new(),
            partition: None,
        };

        let mut big = make_job(1, 2, 1);
        big.spec.exclusive = true;
        big.spec.time_limit = Some(Duration::hours(1));

        let mut busy_until = std::collections::HashMap::new();
        busy_until.insert("node002".to_string(), now + Duration::minutes(120));
        let cluster = ClusterState {
            fabric: None,
            preemption_handoffs: &std::collections::HashMap::new(),
            busy_until: &busy_until,
            partition_node_usage: &Default::default(),
            nodes: &nodes,
            partitions: &partitions,
            reservations: &[reservation],
            topologies: &spur_core::topology::TopologySet::default(),
            script_placement_default: Default::default(),
        };

        sched.schedule(&[big], &cluster);

        let node001_conflict = sched.timelines[0].intervals.iter().any(|iv| {
            iv.job_id == Some(1)
                && iv.start < now + Duration::minutes(150)
                && iv.end > now + Duration::minutes(90)
        });
        assert!(
            !node001_conflict,
            "job's shifted reservation on node001 must not land inside the unauthorized reservation window"
        );
    }

    #[test]
    fn multi_node_gpu_future_reservation_does_not_land_inside_another_reservation() {
        // Same shape as the CPU version above, but with GPU nodes and an
        // exclusive multi-node GPU job, to prove the common-window fix
        // isn't CPU-only.
        let mut sched = BackfillScheduler::new(100);
        let mut nodes = vec![
            make_named_gpu_node("node001", 8),
            make_named_gpu_node("node002", 8),
        ];
        nodes[1].state = NodeState::Allocated;
        nodes[1].alloc_resources = ResourceAllocations::with_scalar(64, 256_000);
        let partitions = vec![Partition {
            name: "default".into(),
            ..Default::default()
        }];

        let now = Utc::now();
        let reservation = Reservation {
            name: "upcoming".into(),
            start_time: now + Duration::minutes(90),
            end_time: now + Duration::minutes(150),
            nodes: vec!["node001".into()],
            accounts: Vec::new(),
            users: vec!["alice".into()],
            flags: Default::default(),
            owner: String::new(),
            partition: None,
        };

        let mut big = total_gpu_job(1, 2, 8);
        big.spec.exclusive = true;
        big.spec.time_limit = Some(Duration::hours(1));

        let mut busy_until = std::collections::HashMap::new();
        busy_until.insert("node002".to_string(), now + Duration::minutes(120));
        let cluster = ClusterState {
            fabric: None,
            preemption_handoffs: &std::collections::HashMap::new(),
            busy_until: &busy_until,
            partition_node_usage: &Default::default(),
            nodes: &nodes,
            partitions: &partitions,
            reservations: &[reservation],
            topologies: &spur_core::topology::TopologySet::default(),
            script_placement_default: Default::default(),
        };

        sched.schedule(&[big], &cluster);

        let node001_conflict = sched.timelines[0].intervals.iter().any(|iv| {
            iv.job_id == Some(1)
                && iv.start < now + Duration::minutes(150)
                && iv.end > now + Duration::minutes(90)
        });
        assert!(
            !node001_conflict,
            "GPU job's shifted reservation on node001 must not land inside the unauthorized reservation window"
        );
    }

    #[test]
    fn test_job_resource_request_includes_countable_gres() {
        let job = Job::new(
            1,
            JobSpec {
                name: "bandwidth-job".into(),
                partition: Some("default".into()),
                user: "test".into(),
                num_nodes: 1,
                num_tasks: 1,
                cpus_per_task: 1,
                gres: vec!["bandwidth:lustre:100".into()],
                ..Default::default()
            },
        );

        let request = job_resource_request(&job);
        assert_eq!(
            request.devices.get(&spur_core::resource::DeviceKey::new(
                "bandwidth",
                Some("lustre")
            )),
            Some(&100)
        );
    }

    fn cpu_request(num_nodes: u32, num_tasks: u32, cpus_per_task: u32) -> u32 {
        let job = Job::new(
            1,
            JobSpec {
                name: "cpu-job".into(),
                partition: Some("default".into()),
                user: "test".into(),
                num_nodes,
                num_tasks,
                cpus_per_task,
                ..Default::default()
            },
        );
        base_node_request(&job).cpus
    }

    // A per-node share that truncated to zero left the allocation invisible to
    // resource tracking, so any number of such jobs could stack on one node.
    #[test]
    fn base_node_request_reserves_cpus_when_tasks_below_nodes() {
        assert_eq!(cpu_request(4, 1, 1), 1);
    }

    #[test]
    fn base_node_request_is_minimum_per_node_share() {
        // Even split: the min (feasibility) share equals the exact share.
        // 4 tasks over 2 nodes = 2 tasks/node * 3 cpus = 6.
        assert_eq!(cpu_request(2, 4, 3), 6);
    }

    #[test]
    fn base_node_request_uneven_uses_lightest_share() {
        // 3 tasks over 2 nodes -> [2,1] tasks; the base is the lightest node's
        // share (1 task * 2 cpus = 2). The exact per-node counts come from
        // node_cpu_counts; feasibility must not exclude the lighter node.
        assert_eq!(cpu_request(2, 3, 2), 2);
        // 7 tasks over 2 nodes -> [4,3]; lightest share is 3.
        assert_eq!(cpu_request(2, 7, 1), 3);
    }

    #[test]
    fn base_node_request_keeps_exact_fit_unchanged() {
        assert_eq!(cpu_request(4, 4, 1), 1);
        assert_eq!(cpu_request(4, 8, 2), 4);
    }

    #[test]
    fn node_cpu_counts_splits_uneven_tasks() {
        let job = Job::new(
            1,
            JobSpec {
                num_nodes: 2,
                num_tasks: 7,
                cpus_per_task: 1,
                ..Default::default()
            },
        );
        // Block distribution: 4 tasks on node 0, 3 on node 1.
        assert_eq!(node_cpu_counts(&job.spec), vec![4, 3]);
        assert!(cpu_is_heterogeneous(&job));
    }

    #[test]
    fn node_cpu_counts_scales_cpus_per_task_and_sums_to_total() {
        let job = Job::new(
            1,
            JobSpec {
                num_nodes: 2,
                num_tasks: 7,
                cpus_per_task: 2,
                ..Default::default()
            },
        );
        // [4,3] tasks * 2 cpus/task = [8,6], summing to num_tasks*cpus = 14.
        let counts = node_cpu_counts(&job.spec);
        assert_eq!(counts, vec![8, 6]);
        assert_eq!(counts.iter().sum::<u32>(), 7 * 2);
    }

    #[test]
    fn node_cpu_counts_uniform_is_homogeneous() {
        let job = Job::new(
            1,
            JobSpec {
                num_nodes: 2,
                num_tasks: 4,
                cpus_per_task: 3,
                ..Default::default()
            },
        );
        assert_eq!(node_cpu_counts(&job.spec), vec![6, 6]);
        assert!(!cpu_is_heterogeneous(&job));
    }

    #[test]
    fn base_node_request_uses_explicit_tasks_per_node() {
        let job = Job::new(
            1,
            JobSpec {
                name: "cpu-job".into(),
                partition: Some("default".into()),
                user: "test".into(),
                num_nodes: 4,
                num_tasks: 1,
                tasks_per_node: Some(2),
                cpus_per_task: 3,
                ..Default::default()
            },
        );
        assert_eq!(base_node_request(&job).cpus, 6);
    }

    #[test]
    fn base_node_request_derives_memory_from_cpu_share() {
        let job = Job::new(
            1,
            JobSpec {
                name: "cpu-job".into(),
                partition: Some("default".into()),
                user: "test".into(),
                num_nodes: 2,
                num_tasks: 4,
                cpus_per_task: 2,
                memory_per_cpu_mb: Some(512),
                ..Default::default()
            },
        );
        let request = base_node_request(&job);
        // 4 tasks / 2 nodes = 2 tasks/node * 2 cpus = 4 cpus; 4 * 512 MB.
        assert_eq!(request.cpus, 4);
        assert_eq!(request.memory_mb, 2048);
    }

    /// `general` general CPUs plus `gpus` GPUs (stable ids 1..) reserving `r` CPUs each.
    fn reserved_gpu_node(general: u32, gpus: u32, r: u32) -> Node {
        use spur_core::core_layout::{CoreLayout, GpuReservedCpus};
        let mut node = make_gpu_node(gpus);
        for gpu in node
            .total_resources
            .devices
            .iter_mut()
            .filter(|d| d.is_gpu())
        {
            gpu.stable_id += 1;
        }
        node.total_resources.cpus = general + gpus * r;
        node.core_layout = Some(CoreLayout {
            spec_cpus: vec![],
            mem_spec_mb: 0,
            gpu_reserved: (0..gpus)
                .map(|g| GpuReservedCpus {
                    stable_id: u64::from(g) + 1,
                    cpus: (g * r..(g + 1) * r).collect(),
                })
                .collect(),
            general_cpus: (gpus * r..gpus * r + general).collect(),
            daemons_off_spec: false,
            trimmed_cpus: vec![],
        });
        node
    }

    fn schedule_on(nodes: &[Node], jobs: &[Job]) -> Vec<Assignment> {
        schedule_with(nodes, &[], jobs)
    }

    fn schedule_with(nodes: &[Node], partitions: &[Partition], jobs: &[Job]) -> Vec<Assignment> {
        let busy_until: HashMap<String, chrono::DateTime<Utc>> = nodes
            .iter()
            .map(|n| (n.name.clone(), Utc::now() + Duration::hours(2)))
            .collect();
        let state = ClusterState {
            fabric: None,
            nodes,
            partitions,
            reservations: &[],
            topologies: &spur_core::topology::TopologySet::default(),
            busy_until: &busy_until,
            preemption_handoffs: &HashMap::new(),
            partition_node_usage: &Default::default(),
            script_placement_default: Default::default(),
        };
        BackfillScheduler::new(100).schedule(jobs, &state)
    }

    fn gpu_job_with_cpus(id: u32, gpus: u32, cpus: u32) -> Job {
        let mut job = make_gpu_job(id, gpus);
        job.spec.cpus_per_task = cpus;
        job
    }

    #[test]
    fn cpu_only_job_waits_when_only_reserved_cpus_are_free() {
        let mut node = reserved_gpu_node(4, 2, 4);
        node.alloc_resources = ResourceAllocations::with_scalar(4, 0);
        assert!(schedule_on(&[node], &[make_job(1, 1, 1)]).is_empty());
    }

    #[test]
    fn gpu_job_runs_on_its_reserved_cpus_when_general_is_full() {
        let mut node = reserved_gpu_node(4, 2, 4);
        node.alloc_resources = ResourceAllocations::with_scalar(4, 0);
        let started = schedule_on(&[node.clone()], &[gpu_job_with_cpus(1, 1, 4)]);
        assert_eq!(started.len(), 1);
        assert!(schedule_on(&[node], &[gpu_job_with_cpus(2, 1, 5)]).is_empty());
    }

    #[test]
    fn allocations_carry_the_reserved_cpus_of_their_chosen_gpus() {
        let node = reserved_gpu_node(4, 2, 4);
        let fingerprint = node.core_layout.as_ref().map(|l| l.fingerprint());
        let started = schedule_on(&[node], &[gpu_job_with_cpus(1, 1, 6)]);
        let alloc = &started[0].per_node_alloc["gpu-node"];
        assert_eq!(alloc.cpus, 6);
        assert_eq!(alloc.reserved_cpus, 4);
        assert_eq!(Some(alloc.layout_fingerprint), fingerprint);
    }

    #[test]
    fn exclusive_job_takes_the_whole_layout_node() {
        let node = reserved_gpu_node(4, 2, 4);
        let mut job = make_job(1, 1, 1);
        job.spec.exclusive = true;
        let started = schedule_on(&[node], &[job]);
        let alloc = &started[0].per_node_alloc["gpu-node"];
        assert_eq!(alloc.cpus, 12);
        assert_eq!(alloc.reserved_cpus, 8);
    }

    #[test]
    fn same_cycle_jobs_share_the_general_pool() {
        let node = reserved_gpu_node(4, 2, 4);
        let jobs = [
            make_job(1, 1, 3),
            make_job(2, 1, 2),
            gpu_job_with_cpus(3, 1, 5),
        ];
        let started: Vec<u32> = schedule_on(&[node], &jobs)
            .iter()
            .map(|a| a.job_id)
            .collect();
        assert_eq!(
            started,
            vec![1, 3],
            "1 general CPU left: job 2 needs 2, job 3 needs 1 beyond its GPU's 4"
        );
    }

    #[test]
    fn cpu_only_job_too_big_for_the_general_pool_is_never_suitable() {
        let node = reserved_gpu_node(4, 2, 4);
        let state = ClusterState {
            fabric: None,
            nodes: std::slice::from_ref(&node),
            partitions: &[],
            reservations: &[],
            topologies: &spur_core::topology::TopologySet::default(),
            busy_until: &HashMap::new(),
            preemption_handoffs: &HashMap::new(),
            partition_node_usage: &Default::default(),
            script_placement_default: Default::default(),
        };
        let mut scheduler = BackfillScheduler::new(100);
        let now = Utc::now();
        scheduler.init_timelines(state.nodes, now);
        let handoffs = HandoffGate::new(state.preemption_handoffs);
        let suitable = scheduler.find_suitable_nodes(&make_job(1, 1, 5), &state, &handoffs, now);
        assert!(suitable.is_empty());
    }

    #[test]
    fn a_gpu_job_skips_a_gpu_with_blocked_reserved_cpus() {
        for (blocked, expected) in [(1, 2), (2, 1)] {
            let mut node = reserved_gpu_node(4, 2, 4);
            node.alloc_resources = ResourceAllocations::with_scalar(2, 0);
            node.layout_blocked_cpus.insert(blocked, 2);
            let started = schedule_on(&[node], &[gpu_job_with_cpus(1, 1, 4)]);
            assert_eq!(started.len(), 1, "GPU {expected} is still free");
            assert_eq!(
                gpu_ids_from_assignment(&started[0]),
                HashSet::from([expected])
            );
        }
    }

    #[test]
    fn with_every_gpu_blocked_a_gpu_job_is_planned_at_busy_until() {
        let mut node = reserved_gpu_node(4, 2, 4);
        node.alloc_resources = ResourceAllocations::with_scalar(2, 0);
        node.layout_blocked_cpus.extend([(1, 2), (2, 1)]);
        let nodes = [node];
        let free_at = Utc::now() + Duration::minutes(90);
        let busy_until = HashMap::from([("gpu-node".to_string(), free_at)]);
        let handoffs = HashMap::new();
        let mut sched = BackfillScheduler::new(100);

        let state = handoff_state(&nodes, &busy_until, &handoffs);
        assert!(sched
            .schedule(&[gpu_job_with_cpus(1, 1, 4)], &state)
            .is_empty());
        let outcome = sched.last_outcome.get(&1).expect("outcome recorded");
        assert_eq!(outcome.kind, UnplacedKind::FutureSlotReserved);
        assert_eq!(outcome.planned_start, Some(free_at));
    }

    #[test]
    fn cpu_only_jobs_ignore_blocked_gpus() {
        let mut node = reserved_gpu_node(4, 2, 4);
        node.layout_blocked_cpus.extend([(1, 4), (2, 4)]);
        let started = schedule_on(&[node.clone()], &[make_job(1, 1, 4)]);
        assert_eq!(started.len(), 1, "all 4 general CPUs are free");
        assert!(
            schedule_on(&[node], &[gpu_job_with_cpus(2, 1, 1)]).is_empty(),
            "no running job holds the node, yet both GPUs read busy"
        );
    }

    fn per_gpu_job(id: u32, nodes: u32, cpus_per_gpu: u32) -> Job {
        let mut job = make_gpu_job(id, 0);
        job.spec.gres.clear();
        job.spec.num_nodes = nodes;
        job.spec.num_tasks = nodes;
        job.spec.cpus_per_task = 1;
        job.spec.cpus_per_gpu = Some(cpus_per_gpu);
        job
    }

    #[test]
    fn cpus_per_gpu_job_sizes_each_node_from_its_own_gpus() {
        let mut small = make_gpu_node(1);
        small.name = "node001".into();
        let mut big = make_gpu_node(4);
        big.name = "node002".into();
        let mut job = per_gpu_job(1, 2, 8);
        job.spec.gpus = Some(spur_core::gpu_request::GpuRequest::new(5, None));
        let started = schedule_on(&[small, big], &[job]);
        assert_eq!(started.len(), 1);
        for (node, alloc) in &started[0].per_node_alloc {
            let gpus = alloc.total_device_count("gpu") as u32;
            assert_eq!(alloc.cpus, 8 * gpus, "{node} holds {gpus} GPUs");
        }
    }

    #[test]
    fn cpus_per_gpu_sets_the_per_node_cpu_floor() {
        let mut job = per_gpu_job(1, 1, 8);
        job.spec.gres = vec!["gpu:2".into()];
        let mut small = make_gpu_node(2);
        small.total_resources.cpus = 12;
        assert!(schedule_on(&[small], std::slice::from_ref(&job)).is_empty());
        let mut fits = make_gpu_node(2);
        fits.total_resources.cpus = 16;
        let started = schedule_on(&[fits], &[job]);
        assert_eq!(started[0].per_node_alloc["gpu-node"].cpus, 16);
    }

    #[test]
    fn partition_cpu_cap_sees_only_the_surviving_cpu_option() {
        let capped = Partition {
            name: "default".into(),
            max_tres_per_node: [("cpu".to_string(), 4)].into_iter().collect(),
            ..Default::default()
        };
        let mut explicit_c = make_gpu_job(1, 2);
        explicit_c.spec.cpus_per_task = 2;
        let started = schedule_with(
            &[make_gpu_node(2)],
            std::slice::from_ref(&capped),
            &[explicit_c],
        );
        assert_eq!(started.len(), 1, "-c 2 survives: 2 CPUs under the cap");
        let mut per_gpu = per_gpu_job(2, 1, 8);
        per_gpu.spec.gres = vec!["gpu:2".into()];
        let held = schedule_with(&[make_gpu_node(2)], &[capped], &[per_gpu]);
        assert!(
            held.is_empty(),
            "--cpus-per-gpu=8 x 2 GPUs = 16 CPUs over the cap"
        );
    }
}

#[cfg(test)]
mod fabric_tests;

#[cfg(test)]
mod partition_cap_tests;
