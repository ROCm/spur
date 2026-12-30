// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Bounded inputs for immediate, read-only placement trials.

use std::collections::{HashMap, HashSet};

use spur_core::config::SchedulerConfig;
use spur_core::hostlist::{expand_bounded, HostlistError};
use spur_core::job::{Job, JobSpec};
use spur_core::node::{Node, NodeSource};
use spur_core::resource::{ResourceAllocations, ResourceSet};
use spur_core::script_placement::ResolvedPlacement;

use crate::node_match::NodePlacement;

/// Longest host name DNS allows.
const MAX_NAME: usize = 255;

/// Bounds on one job's victim search, from the `[scheduler]` settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SearchLimits {
    pub job_work: usize,
    pub max_victims: usize,
    /// A host list is expanded before it can be charged, so its size has its own bound.
    pub max_hosts: usize,
}

impl SearchLimits {
    /// The bounds in a cluster of this size, so that growing it never ends preemption.
    pub fn new(sched: &SchedulerConfig, nodes: usize, running_jobs: usize) -> Self {
        let size = |value: u64| usize::try_from(value).unwrap_or(usize::MAX);
        Self {
            job_work: size(sched.preempt_search_per_job_effort)
                .saturating_mul(nodes.saturating_add(running_jobs).max(1)),
            max_victims: size(sched.preempt_max_victims_per_job.into()),
            max_hosts: size(sched.preempt_max_hosts_per_job.into()).max(nodes),
        }
    }
}

/// The defaults in a small cluster, for tests; a pass sizes its own.
impl Default for SearchLimits {
    fn default() -> Self {
        Self::new(&SchedulerConfig::default(), 16, 0)
    }
}

pub fn job_work(job: &Job) -> Option<usize> {
    (job.spec.num_nodes as usize)
        .checked_add(job.spec.gres.len())?
        .checked_add(job.preferred_nodes.len())?
        .checked_add(1)?
        .checked_mul(8)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchLimit {
    Hosts,
    Victims,
    Work,
}

/// What one pending job may still spend on its search.
#[derive(Debug)]
pub struct SearchBudget {
    pub work_left: usize,
    /// Placements tried so far.
    pub trials: usize,
    /// The limit that ended the search; unset when the request itself is unsupported.
    pub exhausted: Option<SearchLimit>,
    pub limits: SearchLimits,
}

impl Default for SearchBudget {
    fn default() -> Self {
        Self::new(SearchLimits::default())
    }
}

impl SearchBudget {
    pub fn new(limits: SearchLimits) -> Self {
        Self {
            work_left: limits.job_work,
            trials: 0,
            exhausted: None,
            limits,
        }
    }

    pub fn spend(&mut self, work: usize) -> Option<()> {
        let Some(left) = self.work_left.checked_sub(work) else {
            self.exhausted = Some(SearchLimit::Work);
            return None;
        };
        self.work_left = left;
        Some(())
    }

    pub fn trial(&mut self, work: usize) -> Option<()> {
        self.trials += 1;
        self.spend(work)
    }
}

/// Whether the allocation's device counts are ones a trial can release and re-add.
pub fn check_allocation(alloc: &ResourceAllocations) -> Option<()> {
    for (name, devices) in &alloc.devices {
        if name == "gpu" && devices.iter().any(|device| device.count != 1) {
            return None;
        }
        devices
            .iter()
            .try_fold(0u64, |total, device| total.checked_add(device.count))?;
    }
    Some(())
}

/// The size of the metadata a search copies, which is charged to its budget as work.
#[derive(Default)]
pub struct InputSize {
    entries: usize,
    text: usize,
}

impl InputSize {
    pub fn entries(&mut self, count: usize) -> Option<()> {
        self.entries = self.entries.checked_add(count)?;
        Some(())
    }

    pub fn text(&mut self, value: &str) -> Option<()> {
        self.text_bytes(value.len())
    }

    fn text_bytes(&mut self, len: usize) -> Option<()> {
        self.text = self.text.checked_add(len)?;
        Some(())
    }

    pub fn strings<'a>(&mut self, values: impl IntoIterator<Item = &'a String>) -> Option<()> {
        for value in values {
            self.entries(1)?;
            self.text(value)?;
        }
        Some(())
    }

    pub fn allocation(&mut self, alloc: &ResourceAllocations) -> Option<()> {
        check_allocation(alloc)?;
        self.entries(1)?;
        for (name, devices) in &alloc.devices {
            self.text(name)?;
            self.entries(devices.len().checked_add(1)?)?;
        }
        Some(())
    }

    pub fn inventory(&mut self, inventory: &ResourceSet) -> Option<()> {
        self.entries(inventory.devices.len().checked_add(1)?)?;
        for device in &inventory.devices {
            self.text(&device.device_type)?;
        }
        self.strings(inventory.generic.keys())
    }

    pub fn node(&mut self, node: &Node) -> Option<()> {
        self.entries(6)?;
        if let Some(layout) = &node.core_layout {
            self.entries(layout.spec_cpus.len())?;
            self.entries(layout.general_cpus.len())?;
            self.entries(layout.trimmed_cpus.len())?;
            self.entries(layout.gpu_reserved.len())?;
            for gpu in &layout.gpu_reserved {
                self.entries(gpu.cpus.len())?;
            }
        }
        self.entries(node.layout_blocked_cpus.len())?;
        self.text(&node.name)?;
        self.strings(&node.partitions)?;
        self.strings(&node.features)?;
        self.strings(&node.capabilities)?;
        if let NodeSource::Kubernetes { namespace } = &node.source {
            self.text(namespace)?;
        }
        self.strings(
            [&node.layout_error, &node.layout_enforce_error]
                .into_iter()
                .flatten(),
        )?;
        self.inventory(&node.total_resources)?;
        self.allocation(&node.alloc_resources)
    }

    pub fn job(&mut self, job: &Job) -> Option<()> {
        self.entries(8)?;
        let spec = &job.spec;
        self.text(&spec.user)?;
        self.strings(
            [
                &spec.partition,
                &spec.account,
                &spec.qos,
                &spec.reservation,
                &spec.nodelist,
                &spec.exclude,
                &spec.constraint,
                &spec.distribution,
                &spec.topology,
                &spec.mpi,
            ]
            .into_iter()
            .flatten(),
        )?;
        self.strings(&spec.gres)?;
        self.strings(&job.preferred_nodes)?;
        for request in [&spec.gpus, &spec.gpus_per_node, &spec.gpus_per_task]
            .into_iter()
            .flatten()
        {
            if let Some(name) = &request.gpu_type {
                self.text(name)?;
            }
        }
        // Resolving the demand multiplies these as u32.
        if let Some(request) = &spec.gpus_per_task {
            let tasks = spec.tasks_per_node.unwrap_or(spec.num_tasks);
            request.count.checked_mul(tasks)?;
        }
        let demand = spur_core::gpu_request::resolve_gpu_demand(spec).ok()?;
        let type_len = demand.gpu_type().unwrap_or("any").len();
        let largest = match demand {
            spur_core::gpu_request::GpuDemand::None => 0,
            spur_core::gpu_request::GpuDemand::Total { count, .. } => count,
            spur_core::gpu_request::GpuDemand::PerNode { counts, .. } => {
                counts.into_iter().max().unwrap_or(0)
            }
        };
        self.entries(largest as usize)?;
        // Capacity probes copy the type into each placeholder before rejecting a node.
        self.text_bytes((largest as usize).checked_mul(type_len)?)
    }
}

fn canonicalize_hostlists(
    job: &mut Job,
    size: &mut InputSize,
    budget: &mut SearchBudget,
) -> Option<()> {
    let host_cap = budget.limits.max_hosts;
    for pattern in [&mut job.spec.nodelist, &mut job.spec.exclude] {
        if let Some(value) = pattern.as_deref().filter(|v| !v.is_empty()) {
            // A host costs at least one unit, so more than the budget could not be paid for.
            let max_hosts = budget.work_left.min(host_cap);
            let names = match expand_bounded(value, max_hosts, MAX_NAME) {
                Ok(names) => names,
                Err(error) => {
                    if matches!(error, HostlistError::TooLarge { .. }) {
                        let over_budget = max_hosts < host_cap;
                        budget.exhausted = Some(if over_budget {
                            SearchLimit::Work
                        } else {
                            SearchLimit::Hosts
                        });
                    }
                    return None;
                }
            };
            let before = size.entries.checked_add(size.text)?;
            size.strings(&names)?;
            budget.spend(size.entries.checked_add(size.text)?.checked_sub(before)?)?;
            *pattern = Some(names.join(","));
        }
    }
    Some(())
}

/// Static placement scope, independent of resources that a victim could release.
pub struct PlacementScope {
    nodes: HashSet<String>,
    scan_work: usize,
}

impl PlacementScope {
    pub fn new(job: &Job, nodes: &[Node], budget: &mut SearchBudget) -> Option<Self> {
        // No such job can be placed, and sizing it allocates per requested node.
        if job.spec.num_nodes as usize > nodes.len() {
            return None;
        }
        budget.spend(job_work(job)?)?;
        let mut size = InputSize::default();
        size.job(job)?;
        for node in nodes {
            budget.spend(1)?;
            size.text(&node.name)?;
            size.strings(&node.partitions)?;
            size.strings(&node.features)?;
        }
        budget.spend(size.entries.checked_add(size.text)?)?;
        let mut job = placement_job(job);
        canonicalize_hostlists(&mut job, &mut size, budget)?;
        Self::from_prepared(&job, nodes, budget)
    }

    fn from_prepared(job: &Job, nodes: &[Node], budget: &mut SearchBudget) -> Option<Self> {
        let partitions =
            spur_core::partition::requested_partition_names(job.spec.partition.as_deref()).count();
        let features = spur_core::constraints::Constraints::parse(job.spec.constraint.as_deref())
            .map_or(1, |constraints| constraints.features.len());
        let work = nodes.iter().try_fold(0usize, |work, node| {
            node.partitions.iter().try_fold(
                work.checked_add(node.name.len().checked_add(1)?)?,
                |work, partition| work.checked_add(partition.len().checked_add(1)?),
            )
        })?;
        let feature_work = nodes.iter().try_fold(0usize, |work, node| {
            node.features.iter().try_fold(work, |work, feature| {
                work.checked_add(feature.len().checked_add(1)?)
            })
        })?;
        let scan_work = work
            .checked_mul(partitions.max(1))?
            .checked_add(feature_work.checked_mul(features)?)?;
        budget.spend(scan_work)?;
        let placement = NodePlacement::new(job);
        let mut targets = HashSet::new();
        for node in nodes {
            if placement.allows_name(&node.name)
                && (partitions == 0 || placement.in_partition(node))
                && placement.has_features(node)
            {
                targets.try_reserve(1).ok()?;
                targets.insert(node.name.clone());
            }
        }
        Some(Self {
            nodes: targets,
            scan_work,
        })
    }

    pub fn overlaps(&self, candidate: &Job, budget: &mut SearchBudget) -> Option<bool> {
        let work = candidate
            .allocated_nodes
            .iter()
            .try_fold(0usize, |work, node| {
                work.checked_add(node.len().checked_add(1)?)
            })?;
        budget.spend(work)?;
        Some(
            candidate
                .held_node_names()
                .any(|node| self.nodes.contains(node)),
        )
    }
}

pub struct PlacementRequest {
    pub(crate) job: Job,
    pub(crate) trial_work: usize,
    scope: PlacementScope,
}

/// Keeps static inputs fixed while trials only release allocations and charges.
pub struct PlacementProjection<'a> {
    pub(crate) request: PlacementRequest,
    original: crate::traits::ClusterState<'a>,
    nodes: Vec<Node>,
    indices: HashMap<String, usize>,
    usage: crate::partition_cap::PartitionNodeUsage,
}

impl<'a> PlacementProjection<'a> {
    pub fn new(
        job: &Job,
        state: &crate::traits::ClusterState<'a>,
        budget: &mut SearchBudget,
        size: InputSize,
    ) -> Option<Self> {
        let request = PlacementRequest::with_size(job, state, budget, size)?;
        let nodes: Vec<_> = state.nodes.iter().map(placement_node).collect();
        let indices = nodes
            .iter()
            .enumerate()
            .map(|(i, n)| (n.name.clone(), i))
            .collect();
        Some(Self {
            request,
            original: crate::traits::ClusterState {
                nodes: state.nodes,
                ..*state
            },
            nodes,
            indices,
            usage: state.partition_node_usage.clone(),
        })
    }

    pub fn job(&self) -> &Job {
        self.request.job()
    }

    pub fn reset(&mut self) {
        for (node, original) in self.nodes.iter_mut().zip(self.original.nodes) {
            node.alloc_resources.cpus = original.alloc_resources.cpus;
            node.alloc_resources.memory_mb = original.alloc_resources.memory_mb;
            node.alloc_resources.reserved_cpus = original.alloc_resources.reserved_cpus;
            node.alloc_resources.layout_fingerprint = original.alloc_resources.layout_fingerprint;
            node.alloc_resources
                .devices
                .clone_from(&original.alloc_resources.devices);
            node.k0s_role = original.k0s_role;
        }
        self.usage.clone_from(self.original.partition_node_usage);
    }

    pub fn release(&mut self, name: &str, allocation: &ResourceAllocations) {
        if let Some(&i) = self.indices.get(name) {
            self.nodes[i].release(allocation);
        }
    }

    /// Treats a node as no longer claimed by k0s for this trial; `reset` restores the claim.
    pub fn release_k0s_role(&mut self, name: &str) {
        if let Some(&i) = self.indices.get(name) {
            self.nodes[i].k0s_role = None;
        }
    }

    pub fn release_charges(&mut self, selected: &HashSet<spur_core::job::JobId>) {
        for by_node in self.usage.values_mut() {
            for charges in by_node.values_mut() {
                charges.retain(|charge| !selected.contains(&charge.job_id));
            }
        }
    }

    pub(crate) fn state(&self) -> crate::traits::ClusterState<'_> {
        crate::traits::ClusterState {
            nodes: &self.nodes,
            partition_node_usage: &self.usage,
            ..self.original
        }
    }
}

pub fn placement_node(node: &Node) -> Node {
    let mut copy = Node::new(node.name.clone(), Default::default());
    copy.total_resources = consumable_inventory(&node.total_resources);
    copy.alloc_resources = consumable_allocation(&node.alloc_resources);
    copy.state = node.state;
    copy.not_responding = node.not_responding;
    copy.partitions = node.partitions.clone();
    copy.features = node.features.clone();
    copy.source = node.source.clone();
    copy.capabilities = node.capabilities.clone();
    copy.weight = node.weight;
    copy.k0s_role = node.k0s_role;
    copy.k0s_cluster_job = node.k0s_cluster_job;
    copy.layout_error = node.layout_error.clone();
    copy.layout_enforce_error = node.layout_enforce_error.clone();
    copy.core_layout = node.core_layout.clone();
    copy.layout_blocked_cpus = node.layout_blocked_cpus.clone();
    copy
}

impl PlacementRequest {
    pub fn job(&self) -> &Job {
        &self.job
    }

    pub fn scope(&self) -> &PlacementScope {
        &self.scope
    }

    pub fn new(
        job: &Job,
        state: &crate::traits::ClusterState<'_>,
        budget: &mut SearchBudget,
    ) -> Option<Self> {
        let size = InputSize::default();
        Self::with_size(job, state, budget, size)
    }

    pub fn with_size(
        job: &Job,
        state: &crate::traits::ClusterState<'_>,
        budget: &mut SearchBudget,
        mut size: InputSize,
    ) -> Option<Self> {
        let oversized = job.spec.num_nodes as usize > state.nodes.len();
        if oversized || job.het_job_id.is_some() || job.het_group.is_some() {
            return None;
        }
        let before_request = size.entries.checked_add(size.text)?;
        budget.spend(job_work(job)?)?;
        size.job(job)?;
        let request_work = size
            .entries
            .checked_add(size.text)?
            .checked_sub(before_request)?;
        if spur_core::constraints::requires_gpu_properties(&job.spec) {
            return None;
        }
        for node in state.nodes {
            budget.spend(1)?;
            size.node(node)?;
        }
        let before_policy = size.entries;
        for partition in state.partitions {
            budget.spend(1)?;
            size.text(&partition.name)?;
            size.strings(&partition.allow_accounts)?;
            size.strings(&partition.allow_groups)?;
            size.strings(&partition.allow_qos)?;
            size.strings(&partition.deny_accounts)?;
            size.strings(&partition.deny_qos)?;
            size.strings(partition.max_tres_per_node.keys())?;
        }
        for reservation in state.reservations {
            budget.spend(1)?;
            size.text(&reservation.name)?;
            size.strings(&reservation.nodes)?;
            size.strings(&reservation.users)?;
            size.strings(&reservation.accounts)?;
        }
        // Each candidate node is matched against these by entry; their text is read once.
        let policy_work = size.entries.checked_sub(before_policy)?;
        for (node, owners) in state.preemption_handoffs {
            size.text(node)?;
            size.entries(owners.len())?;
        }
        for node in state.topologies.exclusive_holds().keys() {
            budget.spend(1)?;
            size.text(node)?;
        }
        for (partition, nodes) in state.partition_node_usage {
            size.text(partition)?;
            for (node, charges) in nodes {
                size.text(node)?;
                size.entries(charges.len())?;
                for charge in charges {
                    size.strings(charge.tres.keys())?;
                }
            }
        }
        // Per candidate node: a locality hint compares ancestor chains once per
        // leaf (depth^2) and matches each needed node back to the candidates
        // (needed); an enforced tree repeats both under every switch above the
        // node, which redundant uplinks can make more than depth. Enforced
        // blocks sort candidates by start twice, scan them in each of the two
        // probes a trial's single start time needs and once more to fill, on
        // top of per-block bookkeeping charged once per trial.
        let needed = (job.spec.num_nodes as usize).max(1);
        let log = state.nodes.len().checked_add(1)?.ilog2() as usize + 1;
        // Whether a block topology applies is decided per candidate partition,
        // plus once unscoped, by a scan of every node.
        if state
            .topologies
            .iter()
            .any(|named| crate::topology::enforced_blocks(named).is_some())
        {
            let scopes = crate::partition_cap::candidate_partitions(job, state.partitions)
                .len()
                .checked_add(1)?;
            budget.spend(state.nodes.len().checked_mul(scopes)?)?;
        }
        let mut topology_work = 0usize;
        let mut block_work = 0usize;
        for shape in state.placement_topologies(job) {
            use crate::traits::TopologyShape;
            let (topology, blocks, enforced) = match shape {
                TopologyShape::Enforced(tree) => (tree, None, true),
                TopologyShape::EnforcedBlocks(blocks, options) => {
                    (&blocks.tree, Some((blocks, options)), true)
                }
                TopologyShape::Hint(tree) => (tree, None, false),
                TopologyShape::Unshaped => continue,
            };
            let mut depth = 0usize;
            for (name, switch) in &topology.switches {
                budget.spend(64)?;
                size.text(name)?;
                size.strings(&switch.nodes)?;
                size.strings(&switch.children)?;
                size.strings([&switch.parent].into_iter().flatten())?;
                let mut current = Some(name.as_str());
                let mut chain = 0usize;
                for _ in 0..64 {
                    chain += 1;
                    current = current
                        .and_then(|name| topology.switches.get(name))
                        .and_then(|switch| switch.parent.as_deref());
                    if current.is_none() {
                        break;
                    }
                }
                if current.is_some() {
                    return None;
                }
                depth = depth.max(chain);
            }
            let chain_work = depth.checked_mul(depth)?.checked_add(needed)?;
            let per_node = if let Some((blocks, options)) = blocks {
                let segments = options.segments;
                let count = blocks.order.len();
                let squared = count.checked_mul(count)?;
                let (segment_work, segment_scans) = match segments {
                    Some(plan) => {
                        let segments = needed / plan.size.max(1);
                        // Consolidated segments are tried in each block that holds the job.
                        let tries = if plan.consolidate { count } else { 1 };
                        let work = count
                            .checked_add(squared)?
                            .checked_mul(segments)?
                            .checked_mul(tries)?;
                        // Each segment picks a block and rescans the remaining
                        // nodes, in the probe and in the fill of a single start.
                        let scans = needed
                            .checked_mul(2)?
                            .checked_add(segments)?
                            .checked_mul(2)?;
                        (count.checked_add(work)?, scans)
                    }
                    None => (0, 0),
                };
                // Whole blocks: per-block sizes, then a whole-block filter in
                // both runs of a single start.
                let whole_work = if options.whole_blocks {
                    count.checked_mul(3)?
                } else {
                    0
                };
                block_work = block_work.max(
                    count
                        .checked_mul(needed.checked_add(1)?)?
                        .checked_add(squared)?
                        .checked_add(segment_work)?
                        .checked_add(whole_work)?,
                );
                log.checked_mul(2)?
                    .checked_add(3)?
                    .checked_add(segment_scans)?
            } else if enforced {
                let above = topology.switches_above().values().map(Vec::len).max();
                let above = above.unwrap_or(1);
                // A switch count binary-searches each switch's distinct starts,
                // scanning its candidates per probe.
                let leaf_search = if job.spec.switches.is_some() {
                    above.checked_add(1)?.checked_mul(log)?
                } else {
                    0
                };
                chain_work.checked_mul(above)?.checked_add(leaf_search)?
            } else {
                chain_work
            };
            topology_work = topology_work.max(per_node);
            for (node, switch) in &topology.node_switch {
                size.text(node)?;
                size.text(switch)?;
            }
        }
        budget.spend(size.entries.checked_add(size.text)?)?;
        let mut job = request_job(job);
        let before_hostlists = size.entries.checked_add(size.text)?;
        canonicalize_hostlists(&mut job, &mut size, budget)?;
        let hostlist_work = size
            .entries
            .checked_add(size.text)?
            .checked_sub(before_hostlists)?;
        let scope = PlacementScope::from_prepared(&job, state.nodes, budget)?;
        let mut n = 0usize;
        let mut device_work = 0usize;
        for node in state.nodes {
            budget.spend(1)?;
            let devices = node
                .alloc_resources
                .devices
                .values()
                .map(Vec::len)
                .sum::<usize>();
            let gpus = node.total_resources.gpus().count();
            device_work = device_work.checked_add(
                node.layout_blocked_cpus
                    .len()
                    .checked_mul(gpus.checked_add(devices)?.checked_add(1)?)?,
            )?;
            if !scope.nodes.contains(&node.name) {
                continue;
            }
            n = n.checked_add(1)?;
            let gpu_work = gpus
                .checked_mul(gpus)?
                .checked_mul(if job.spec.gpus.is_some() {
                    gpus.max(1)
                } else {
                    1
                })?;
            device_work = device_work
                .checked_add(gpu_work)?
                .checked_add(devices.checked_mul(devices)?)?;
        }
        // Aggregate node and charge metadata is scanned once, not for every candidate.
        let matching_work = request_work
            .checked_add(policy_work)?
            .checked_add(hostlist_work)?;
        let mut charges_by_node: HashMap<&str, usize> = HashMap::new();
        for by_node in state.partition_node_usage.values() {
            for (node, charges) in by_node {
                let count = charges_by_node.entry(node).or_default();
                *count = count.checked_add(charges.len())?;
            }
        }
        let seed_work = charges_by_node.values().try_fold(0usize, |work, count| {
            work.checked_add(count.checked_add(1)?.checked_mul(count.checked_add(1)?)?)
        })?;
        let requested =
            spur_core::partition::requested_partition_names(job.spec.partition.as_deref()).count();
        let partition_work = state
            .partitions
            .iter()
            .try_fold(0usize, |work, partition| {
                work.checked_add(partition.name.len().checked_add(1)?)
            })?
            .checked_mul(requested.max(1))?;
        budget.spend(partition_work)?;
        let partitions = crate::partition_cap::candidate_partitions(&job, state.partitions).len();
        // Separate candidate work from the scans and copies every node incurs.
        let trial_work = n
            .checked_mul(n.checked_add(1)?.ilog2() as usize + 1)?
            .checked_add(size.entries)?
            .checked_add(size.text)?
            .checked_add(scope.scan_work)?
            .checked_add(partition_work)?
            .checked_add(seed_work)?
            .checked_add(device_work)?
            .checked_add(n.checked_mul(topology_work)?)?
            .checked_add(block_work)?
            .checked_add(n.checked_mul(matching_work)?)?
            .checked_mul(partitions.max(1))?;
        Some(Self {
            job,
            trial_work,
            scope,
        })
    }
}

/// Copies placement and policy inputs without copying scripts, environment, or history.
pub fn placement_job(job: &Job) -> Job {
    let s = &job.spec;
    let spec = JobSpec {
        partition: s.partition.clone(),
        account: s.account.clone(),
        user: s.user.clone(),
        uid: s.uid,
        gid: s.gid,
        num_nodes: s.num_nodes,
        num_tasks: s.num_tasks,
        tasks_per_node: s.tasks_per_node,
        cpus_per_task: s.cpus_per_task,
        cpus_per_gpu: s.cpus_per_gpu,
        memory_per_node_mb: s.memory_per_node_mb,
        memory_per_cpu_mb: s.memory_per_cpu_mb,
        memory_per_gpu_mb: s.memory_per_gpu_mb,
        gres: s.gres.clone(),
        gpus: s.gpus.clone(),
        gpus_per_node: s.gpus_per_node.clone(),
        gpus_per_task: s.gpus_per_task.clone(),
        time_limit: s.time_limit,
        qos: s.qos.clone(),
        reservation: s.reservation.clone(),
        nodelist: s.nodelist.clone(),
        exclude: s.exclude.clone(),
        constraint: s.constraint.clone(),
        distribution: s.distribution.clone(),
        exclusive: s.exclusive,
        spread_job: s.spread_job,
        topology: s.topology.clone(),
        switches: s.switches,
        exclusive_topo: s.exclusive_topo,
        segment_size: s.segment_size,
        spread_segments: s.spread_segments,
        consolidate_segments: s.consolidate_segments,
        requeue: s.requeue,
        begin_time: s.begin_time,
        deadline: s.deadline,
        ..Default::default()
    };
    let mut copy = Job::new(job.job_id, spec);
    copy.submit_time = job.submit_time;
    copy.switch_wait_since = job.switch_wait_since;
    copy.priority = job.priority;
    copy.preferred_nodes = job.preferred_nodes.clone();
    copy.het_job_id = job.het_job_id;
    copy.het_group = job.het_group;
    copy
}

/// [`placement_job`] for the job being placed, which also keeps what placement reads
/// off its batch script: the launcher scan, as a stand-in, but never the script.
fn request_job(job: &Job) -> Job {
    let s = &job.spec;
    let mut copy = placement_job(job);
    copy.spec.script = s.script.as_deref().map(|script| {
        ResolvedPlacement::scanned(Some(script))
            .stand_in_script()
            .into()
    });
    copy.spec.script_placement = s.script_placement;
    copy.spec.mpi = s.mpi.clone();
    copy.spec.srun_job = s.srun_job;
    copy.spec.interactive = s.interactive;
    copy
}

pub fn consumable_allocation(alloc: &ResourceAllocations) -> ResourceAllocations {
    ResourceAllocations {
        cpus: alloc.cpus,
        memory_mb: alloc.memory_mb,
        devices: alloc.devices.clone(),
        generation: alloc.generation,
        reserved_cpus: alloc.reserved_cpus,
        layout_fingerprint: alloc.layout_fingerprint,
        ..Default::default()
    }
}

pub fn consumable_inventory(inventory: &ResourceSet) -> ResourceSet {
    ResourceSet {
        cpus: inventory.cpus,
        memory_mb: inventory.memory_mb,
        devices: inventory
            .devices
            .iter()
            .map(|device| spur_core::device::Device {
                topology: device
                    .topology
                    .as_ref()
                    .and_then(|t| t.vram_bytes)
                    .map(|vram_bytes| spur_core::device::DeviceTopology {
                        vram_bytes: Some(vram_bytes),
                        ..Default::default()
                    }),
                numa_node: None,
                affinity_cpus: Vec::new(),
                ..device.clone()
            })
            .collect(),
        generic: inventory.generic.clone(),
        generation: inventory.generation,
        ..Default::default()
    }
}
