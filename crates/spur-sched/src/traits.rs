// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use spur_core::job::{Job, JobId};
use spur_core::node::Node;
use spur_core::partition::Partition;
use spur_core::partition_limits::MemoryAdjustment;
use spur_core::reservation::Reservation;
use spur_core::resource::ResourceAllocations;
use spur_core::script_placement::ScriptPlacement;
use spur_core::topology::{wants_locality, NamedTopology, TopologySet, TopologyTree};

use crate::partition_cap::PartitionNodeUsage;

/// An assignment of a job to one or more nodes.
#[derive(Debug, Clone)]
pub struct Assignment {
    pub job_id: JobId,
    pub nodes: Vec<String>,
    /// Controller-selected per-node resource allocation (real device IDs).
    pub per_node_alloc: HashMap<String, ResourceAllocations>,
    /// Partition the run is charged to, chosen among the job's candidates.
    /// `None` when no requested partition contains the assigned nodes.
    pub partition: Option<String>,
    /// The request as `partition`'s memory policy reshaped it when this placement was sized
    /// (`None` if unchanged), so the run starts with what it was planned for.
    pub memory_adjustment: Option<MemoryAdjustment>,
}

/// The topology placement uses in a partition.
#[derive(Debug, Clone, Copy)]
pub enum PartitionTopology<'a> {
    /// The partition's own topology, or the cluster default when it names none.
    Known(&'a NamedTopology),
    /// The partition names a topology this controller has not loaded. Its jobs
    /// wait rather than being placed under another topology.
    Unknown(&'a str),
}

/// The topology `partition` selects among `partitions`, looked up in
/// `topologies`; `None`, or a partition that selects none, gets the cluster
/// default.
pub fn partition_topology<'a>(
    topologies: &'a TopologySet,
    partitions: &'a [Partition],
    partition: Option<&str>,
) -> PartitionTopology<'a> {
    let selected = partition
        .and_then(|name| partitions.iter().find(|p| p.name == name))
        .and_then(|p| p.topology.as_deref());
    match selected {
        None => PartitionTopology::Known(topologies.cluster_default()),
        Some(name) => topologies
            .get(name)
            .map_or(PartitionTopology::Unknown(name), PartitionTopology::Known),
    }
}

/// Cluster state visible to the scheduler.
pub struct ClusterState<'a> {
    pub nodes: &'a [Node],
    pub partitions: &'a [Partition],
    pub reservations: &'a [Reservation],
    /// Named topologies, as in Slurm's topology.yaml; a partition selects one
    /// through [`ClusterState::topology_for`].
    pub topologies: &'a TopologySet,
    pub fabric: Option<&'a FabricSchedulingContext>,
    /// Node name -> real time its last currently-running job is expected to
    /// end. Absent entries fall back to a conservative placeholder.
    pub busy_until: &'a HashMap<String, DateTime<Utc>>,
    /// Node name -> pending preemptors whose victims freed or are freeing it.
    pub preemption_handoffs: &'a HashMap<String, Vec<JobId>>,
    /// What each partition's running jobs hold per node, charged against the
    /// partition's `max_tres_per_node` until each charge's own `until`.
    pub partition_node_usage: &'a PartitionNodeUsage,
    /// `[controller] script_placement`, for a batch job that chooses no placement.
    pub script_placement_default: ScriptPlacement,
}

impl<'a> ClusterState<'a> {
    /// The topology placement uses in `partition`. `None` is a placement not
    /// scoped to one partition and gets the cluster default.
    pub fn topology_for(&self, partition: Option<&str>) -> PartitionTopology<'a> {
        partition_topology(self.topologies, self.partitions, partition)
    }

    /// Node locality of the topology placement uses in `partition`; `None`
    /// when that topology is flat or unknown.
    pub fn locality_for(&self, partition: Option<&str>) -> Option<&'a TopologyTree> {
        match self.topology_for(partition) {
            PartitionTopology::Known(named) => named.topology.locality(),
            PartitionTopology::Unknown(_) => None,
        }
    }

    /// Distinct node localities placement of `job` consults: the topology of
    /// each candidate partition (or the cluster default when none matches) that
    /// is enforced or whose locality the job asks for.
    pub fn placement_localities(&self, job: &Job) -> Vec<&'a TopologyTree> {
        let wants = wants_locality(job.spec.topology.as_deref());
        let candidates = crate::partition_cap::candidate_partitions(job, self.partitions);
        let names: Vec<Option<&str>> = if candidates.is_empty() {
            vec![None]
        } else {
            candidates.iter().map(|p| Some(p.name.as_str())).collect()
        };
        let mut localities: Vec<&'a TopologyTree> = Vec::new();
        for name in names {
            let PartitionTopology::Known(named) = self.topology_for(name) else {
                continue;
            };
            if !(wants || named.enforced) {
                continue;
            }
            if let Some(tree) = named.topology.locality() {
                if !localities.iter().any(|seen| std::ptr::eq(*seen, tree)) {
                    localities.push(tree);
                }
            }
        }
        localities
    }

    /// Whether topology makes `job`'s placement differ between its candidate
    /// partitions, so each must be planned on its own: a partition's topology
    /// differs from the cluster default and one of the two shapes the job (it
    /// is enforced, or the job asks for locality), or the partition names a
    /// topology this controller has not loaded, which fails closed for every
    /// job since a topology from the file would be enforced.
    pub fn topology_splits_partitions(&self, job: &Job, candidates: &[&Partition]) -> bool {
        let default = self.topologies.cluster_default();
        let wants = wants_locality(job.spec.topology.as_deref());
        candidates
            .iter()
            .any(|p| match self.topology_for(Some(&p.name)) {
                PartitionTopology::Unknown(_) => true,
                PartitionTopology::Known(named) => {
                    !std::ptr::eq(named, default) && (wants || named.enforced || default.enforced)
                }
            })
    }

    /// Whether `job` may use `node`; reservation rules already shaped who owns its handoff.
    pub fn handoff_allows(&self, job: &Job, node: &str) -> bool {
        self.preemption_handoffs
            .get(node)
            .is_none_or(|owners| owners.contains(&job.job_id))
    }

    /// An additive `--nodelist` needs every listed node, so one handed-off node blocks the job.
    pub fn listed_node_handed_off(
        &self,
        job: &Job,
        placement: &crate::node_match::NodePlacement,
    ) -> bool {
        !self.preemption_handoffs.is_empty()
            && placement.nodelist_is_additive()
            && self
                .nodes
                .iter()
                .any(|n| placement.is_listed(&n.name) && !self.handoff_allows(job, &n.name))
    }
}

/// A job backfill is about to start, or plans to, on `nodes` in `partition`, running
/// from `start` to `end`. `memory_adjustment` is the partition memory policy's reshape
/// of its request, as on its [`Assignment`].
#[derive(Debug, Clone, Copy)]
pub struct JobStart<'a> {
    pub job: &'a Job,
    pub nodes: &'a [String],
    pub partition: Option<&'a str>,
    pub memory_adjustment: Option<MemoryAdjustment>,
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
}

/// Lets the caller admit or refuse each start before backfill commits it, so limits
/// are charged on the nodes a job actually gets.
///
/// Jobs are asked in placement order, each at most once per pass, and the pass returns
/// exactly the admitted starts. A heterogeneous job's components are placed one after
/// another, at its first component's queue position. Components that must wait are each
/// asked `may_reserve`; those that can start now are asked `admit` together after the
/// last one, or at the end of the pass if the depth limit cuts the group.
pub trait StartAdmission {
    /// Whether all of `starts` may start: one job, or the components of a
    /// heterogeneous job starting in this pass, which start together or not at all.
    /// Admitting is a commitment: later jobs must see the room these take.
    fn admit(&mut self, starts: &[JobStart<'_>]) -> bool;

    /// Whether a job that can't start now may reserve `slot`, the future start
    /// backfill found for it. A refused job holds no slot and releases its handoffs.
    fn may_reserve(&mut self, _slot: &JobStart<'_>) -> bool {
        true
    }
}

/// Admission without limits: every placed job starts.
#[derive(Debug, Default, Clone, Copy)]
pub struct AdmitAll;

impl StartAdmission for AdmitAll {
    fn admit(&mut self, _starts: &[JobStart<'_>]) -> bool {
        true
    }
}

/// Trait for pluggable scheduler implementations.
pub trait Scheduler: Send + Sync {
    /// Given pending jobs and current cluster state, produce assignments.
    ///
    /// Jobs are provided sorted by priority (highest first).
    /// The scheduler should return assignments for jobs it can schedule now.
    fn schedule(&mut self, pending: &[Job], cluster: &ClusterState) -> Vec<Assignment>;

    /// Name of this scheduler plugin.
    fn name(&self) -> &str;
}

/// Rebuilt from the complete live inventory each scheduling cycle.
pub struct FabricSchedulingContext {
    pub view: spur_core::fabric::FabricView,
}

impl FabricSchedulingContext {
    pub fn requires_binding(&self, job: &Job) -> bool {
        spur_core::constraints::requires_gpu_properties(&job.spec)
    }
}

#[cfg(test)]
mod tests {
    use spur_core::topology::{
        SwitchConfig, Topology, TopologySet, TopologyTree, DEFAULT_TOPOLOGY,
    };

    use super::*;

    fn with_state(topologies: &TopologySet, check: impl FnOnce(&ClusterState<'_>)) {
        let busy_until = HashMap::new();
        let handoffs = HashMap::new();
        let usage = PartitionNodeUsage::new();
        let state = ClusterState {
            nodes: &[],
            partitions: &[],
            reservations: &[],
            topologies,
            fabric: None,
            busy_until: &busy_until,
            preemption_handoffs: &handoffs,
            partition_node_usage: &usage,
            script_placement_default: ScriptPlacement::default(),
        };
        check(&state)
    }

    #[test]
    fn partitions_resolve_to_their_topology_the_default_or_unknown() {
        let tree = TopologyTree::from_switches(&[SwitchConfig {
            name: "leaf".into(),
            nodes: Some("n[0-1]".into()),
            switches: None,
        }]);
        let topologies = TopologySet::new(vec![
            spur_core::topology::NamedTopology {
                name: "flat".into(),
                cluster_default: true,
                topology: Topology::Flat,
                enforced: true,
            },
            spur_core::topology::NamedTopology {
                name: "rack".into(),
                cluster_default: false,
                topology: Topology::Tree(tree),
                enforced: true,
            },
        ])
        .expect("valid set");
        let partition = |name: &str, topology: Option<&str>| Partition {
            name: name.into(),
            topology: topology.map(str::to_string),
            ..Default::default()
        };
        let partitions = [
            partition("gpu", Some("rack")),
            partition("cpu", None),
            partition("old", Some("gone")),
        ];
        let usage = PartitionNodeUsage::new();
        let state = ClusterState {
            nodes: &[],
            partitions: &partitions,
            reservations: &[],
            topologies: &topologies,
            fabric: None,
            busy_until: &HashMap::new(),
            preemption_handoffs: &HashMap::new(),
            partition_node_usage: &usage,
            script_placement_default: ScriptPlacement::default(),
        };
        let name = |partition: Option<&str>| match state.topology_for(partition) {
            PartitionTopology::Known(named) => named.name.clone(),
            PartitionTopology::Unknown(name) => format!("unknown:{name}"),
        };
        assert_eq!(name(Some("gpu")), "rack");
        assert_eq!(name(Some("cpu")), "flat");
        assert_eq!(name(Some("unlisted")), "flat");
        assert_eq!(name(None), "flat");
        assert_eq!(name(Some("old")), "unknown:gone");
        assert!(state.locality_for(Some("gpu")).is_some());
        assert!(state.locality_for(Some("old")).is_none());
    }

    #[test]
    fn flat_default_gives_no_locality() {
        with_state(&TopologySet::default(), |state| {
            assert!(state.locality_for(None).is_none());
            assert!(state.locality_for(Some("gpu")).is_none());
        });
    }

    #[test]
    fn default_tree_gives_locality_for_every_partition() {
        let tree = TopologyTree::from_switches(&[SwitchConfig {
            name: "leaf".into(),
            nodes: Some("n[0-1]".into()),
            switches: None,
        }]);
        let topologies = TopologySet::single(DEFAULT_TOPOLOGY, Topology::Tree(tree.clone()));
        with_state(&topologies, |state| {
            for partition in [Some("a"), None] {
                assert_eq!(
                    state
                        .locality_for(partition)
                        .expect("tree locality")
                        .node_switch,
                    tree.node_switch,
                    "{partition:?}"
                );
            }
        });
    }
}
