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
use spur_core::topology::{
    wants_locality, BlockTopology, NamedTopology, TopologySet, TopologyTree,
};

use crate::partition_cap::PartitionNodeUsage;
use crate::topology::BlockOptions;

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

/// How a partition's topology shapes where one job is placed.
#[derive(Debug, Clone, Copy)]
pub enum TopologyShape<'a> {
    /// Placement must stay under one switch of this tree.
    Enforced(&'a TopologyTree),
    /// Placement must stay inside one block (or aggregated level) of these
    /// blocks, never uses nodes outside every block, and honors these options
    /// (segments, whole blocks). Only a job that could use some block node
    /// gets this shape.
    EnforcedBlocks(&'a BlockTopology, BlockOptions),
    /// Placement prefers nodes close together in this tree.
    Hint(&'a TopologyTree),
    /// Topology does not change where the job goes.
    Unshaped,
}

impl<'a> TopologyShape<'a> {
    fn same_as(self, other: Self) -> bool {
        match (self, other) {
            (Self::Enforced(a), Self::Enforced(b)) | (Self::Hint(a), Self::Hint(b)) => {
                std::ptr::eq(a, b)
            }
            (Self::EnforcedBlocks(a, sa), Self::EnforcedBlocks(b, sb)) => {
                std::ptr::eq(a, b) && sa == sb
            }
            (Self::Unshaped, Self::Unshaped) => true,
            (Self::Enforced(_) | Self::EnforcedBlocks(..) | Self::Hint(_) | Self::Unshaped, _) => {
                false
            }
        }
    }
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

    /// How the topology of `partition` shapes the placement of `job`, or
    /// `None` when the partition names a topology this controller has not
    /// loaded. An enforced block topology shapes every job that could use one
    /// of its nodes, single-node jobs included. Otherwise a single node has no
    /// locality, so only multi-node jobs are shaped: by an enforced tree (unless
    /// `TopoOptional` exempts the job), or by any topology's locality when the
    /// job asks for it.
    pub fn topology_shape(&self, job: &Job, partition: Option<&str>) -> Option<TopologyShape<'a>> {
        let PartitionTopology::Known(named) = self.topology_for(partition) else {
            return None;
        };
        if let Some(blocks) = crate::topology::enforced_blocks(named)
            .filter(|blocks| self.could_use_a_block(job, partition, blocks))
        {
            let partition =
                partition.and_then(|name| self.partitions.iter().find(|p| p.name == name));
            let options = BlockOptions {
                segments: crate::topology::segment_plan(job, partition),
                whole_blocks: job.spec.exclusive_topo,
            };
            return Some(TopologyShape::EnforcedBlocks(blocks, options));
        }
        if job.spec.num_nodes <= 1 {
            return Some(TopologyShape::Unshaped);
        }
        let requests_switches = crate::topology::requests_switches(job);
        if let Some(tree) = crate::topology::enforced_tree(
            named,
            self.topologies.topo_optional(),
            requests_switches,
        ) {
            return Some(TopologyShape::Enforced(tree));
        }
        Some(match named.topology.locality() {
            Some(tree) if wants_locality(job.spec.topology.as_deref()) => TopologyShape::Hint(tree),
            _ => TopologyShape::Unshaped,
        })
    }

    /// Whether any node `job` could ever use in `partition` is in a block. As
    /// in Slurm, a job with no such node is placed as if the blocks did not
    /// exist. Node state, time and packing hints are ignored so placement,
    /// trial cost and the per-partition split always agree. Discovered blocks
    /// hold every job: a node leaves them when its fabric breaks, and jobs
    /// wait for the fabric rather than run without it.
    fn could_use_a_block(
        &self,
        job: &Job,
        partition: Option<&str>,
        blocks: &BlockTopology,
    ) -> bool {
        if blocks.discovered.is_some() {
            return true;
        }
        let placement = crate::node_match::NodePlacement::new_ignoring_preferred_nodes(job);
        let reservation = job
            .spec
            .reservation
            .as_deref()
            .filter(|name| !name.is_empty())
            .and_then(|name| self.reservations.iter().find(|r| r.name == name));
        let in_scope = |node: &Node| match partition {
            Some(name) => node.partitions.iter().any(|p| p == name),
            None => placement.in_partition(node),
        };
        self.nodes.iter().any(|node| {
            blocks.holds_node(&node.name)
                && placement.allows_name(&node.name)
                && in_scope(node)
                && placement.has_features(node)
                && reservation.is_none_or(|r| r.covers_node(&node.name))
                && !(node.is_kubernetes() && job.spec.needs_native_nodes())
        })
    }

    /// Nodes in a partition whose enforced block topology lists them in no
    /// block, so the blocks do not apply to jobs that can only use them.
    /// Discovered topologies are skipped: their blocks follow the fabric, and
    /// they apply to every job.
    pub fn nodes_outside_blocks(&self) -> Vec<&'a str> {
        self.nodes
            .iter()
            .filter(|node| {
                node.partitions
                    .iter()
                    .any(|partition| match self.topology_for(Some(partition)) {
                        PartitionTopology::Known(named) => crate::topology::enforced_blocks(named)
                            .is_some_and(|blocks| {
                                blocks.discovered.is_none() && !blocks.holds_node(&node.name)
                            }),
                        PartitionTopology::Unknown(_) => false,
                    })
            })
            .map(|node| node.name.as_str())
            .collect()
    }

    /// Distinct topologies that shape placement of `job` in its candidate
    /// partitions (or the cluster default when none matches).
    pub fn placement_topologies(&self, job: &Job) -> Vec<TopologyShape<'a>> {
        let candidates = crate::partition_cap::candidate_partitions(job, self.partitions);
        let names: Vec<Option<&str>> = if candidates.is_empty() {
            vec![None]
        } else {
            candidates.iter().map(|p| Some(p.name.as_str())).collect()
        };
        let mut shapes: Vec<TopologyShape<'a>> = Vec::new();
        for name in names {
            let Some(shape) = self.topology_shape(job, name) else {
                continue;
            };
            let shaped = !matches!(shape, TopologyShape::Unshaped);
            if shaped && !shapes.iter().any(|seen| seen.same_as(shape)) {
                shapes.push(shape);
            }
        }
        shapes
    }

    /// Whether topology makes `job`'s placement differ between its candidate
    /// partitions, so each must be planned on its own: a partition shapes the
    /// job differently from the cluster default, or names a topology this
    /// controller has not loaded, which fails closed for every job since a
    /// topology from the file would be enforced.
    pub fn topology_splits_partitions(&self, job: &Job, candidates: &[&Partition]) -> bool {
        let default = self.topology_shape(job, None);
        candidates.iter().any(
            |p| match (self.topology_shape(job, Some(&p.name)), default) {
                (Some(shape), Some(default)) => !shape.same_as(default),
                _ => true,
            },
        )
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
    fn only_jobs_a_topology_shapes_are_planned_per_partition() {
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
        let job = |num_nodes| {
            Job::new(
                1,
                spur_core::job::JobSpec {
                    num_nodes,
                    ..Default::default()
                },
            )
        };
        let splits = |num_nodes, names: &[&str]| {
            let candidates: Vec<&Partition> = names
                .iter()
                .map(|name| partitions.iter().find(|p| p.name == *name).unwrap())
                .collect();
            state.topology_splits_partitions(&job(num_nodes), &candidates)
        };
        assert!(
            !splits(1, &["gpu", "cpu"]),
            "a tree cannot move a single-node job"
        );
        assert!(splits(2, &["gpu", "cpu"]));
        assert!(
            splits(1, &["gpu", "old"]),
            "an unknown topology fails closed"
        );
    }

    #[test]
    fn a_switch_request_opts_into_an_optional_tree() {
        let tree = TopologyTree::from_switches(&[SwitchConfig {
            name: "leaf".into(),
            nodes: Some("n[0-1]".into()),
            switches: None,
        }]);
        let topologies = TopologySet::new(vec![spur_core::topology::NamedTopology {
            name: "rack".into(),
            cluster_default: true,
            topology: Topology::Tree(tree),
            enforced: true,
        }])
        .expect("valid set")
        .with_topo_optional(true);
        with_state(&topologies, |state| {
            let mut job = Job::new(
                1,
                spur_core::job::JobSpec {
                    num_nodes: 2,
                    ..Default::default()
                },
            );
            assert!(matches!(
                state.topology_shape(&job, None),
                Some(TopologyShape::Unshaped)
            ));
            job.spec.switches = Some(spur_core::job::SwitchRequest {
                count: 1,
                max_wait_secs: None,
            });
            assert!(matches!(
                state.topology_shape(&job, None),
                Some(TopologyShape::Enforced(_))
            ));
        });
    }

    fn node_in(name: &str, partitions: &[&str]) -> Node {
        let mut node = Node::new(name.into(), Default::default());
        node.partitions = partitions.iter().map(|p| p.to_string()).collect();
        node
    }

    fn partition(name: &str, topology: Option<&str>) -> Partition {
        Partition {
            name: name.into(),
            topology: topology.map(str::to_string),
            ..Default::default()
        }
    }

    #[test]
    fn enforced_blocks_shape_single_node_jobs() {
        let file = spur_core::topology::TopologyFile::parse_conf("BlockName=b0 Nodes=n[0-1]\n")
            .expect("valid blocks");
        let mut entries = file.topologies;
        entries[0].cluster_default = false;
        entries.push(spur_core::topology::NamedTopology {
            name: "flat".into(),
            cluster_default: true,
            topology: Topology::Flat,
            enforced: true,
        });
        let topologies = TopologySet::new(entries).expect("valid set");
        let partitions = [
            partition("blocks", Some(DEFAULT_TOPOLOGY)),
            partition("cpu", None),
        ];
        let nodes = [node_in("n0", &["blocks"]), node_in("n2", &["cpu"])];
        let usage = PartitionNodeUsage::new();
        let state = ClusterState {
            nodes: &nodes,
            partitions: &partitions,
            reservations: &[],
            topologies: &topologies,
            fabric: None,
            busy_until: &HashMap::new(),
            preemption_handoffs: &HashMap::new(),
            partition_node_usage: &usage,
            script_placement_default: ScriptPlacement::default(),
        };
        let single = Job::new(1, Default::default());
        assert!(matches!(
            state.topology_shape(&single, Some("blocks")),
            Some(TopologyShape::EnforcedBlocks(..))
        ));
        let candidates: Vec<&Partition> = partitions.iter().collect();
        assert!(state.topology_splits_partitions(&single, &candidates));
    }

    /// `topology.conf` lists only n0 and n1, and is the default for every
    /// partition: `gpu` is n0-n1, `cpu` is n2-n3, `all` is every node.
    #[test]
    fn blocks_shape_only_jobs_that_could_use_a_block() {
        let file = spur_core::topology::TopologyFile::parse_conf("BlockName=b0 Nodes=n[0-1]\n")
            .expect("valid blocks");
        let topologies = TopologySet::new(file.topologies).expect("valid set");
        let partitions = [
            partition("gpu", None),
            partition("cpu", None),
            partition("all", None),
        ];
        let nodes = [
            node_in("n0", &["gpu", "all"]),
            node_in("n1", &["gpu", "all"]),
            node_in("n2", &["cpu", "all"]),
            node_in("n3", &["cpu", "all"]),
        ];
        let now = chrono::DateTime::from_timestamp(1_800_000_000, 0).expect("fixture time");
        let reservation = |name: &str, nodes: &[&str]| Reservation {
            name: name.into(),
            start_time: now,
            end_time: now + chrono::Duration::hours(1),
            nodes: nodes.iter().map(|n| n.to_string()).collect(),
            accounts: Vec::new(),
            users: Vec::new(),
            flags: Default::default(),
            owner: String::new(),
            partition: None,
        };
        let reservations = [
            reservation("cpus", &["n2", "n3"]),
            reservation("gpus", &["n1"]),
        ];
        let usage = PartitionNodeUsage::new();
        let state = ClusterState {
            nodes: &nodes,
            partitions: &partitions,
            reservations: &reservations,
            topologies: &topologies,
            fabric: None,
            busy_until: &HashMap::new(),
            preemption_handoffs: &HashMap::new(),
            partition_node_usage: &usage,
            script_placement_default: ScriptPlacement::default(),
        };
        let job = |partition: &str, num_nodes: u32, edit: fn(&mut spur_core::job::JobSpec)| {
            let mut spec = spur_core::job::JobSpec {
                partition: Some(partition.into()),
                num_nodes,
                ..Default::default()
            };
            edit(&mut spec);
            Job::new(1, spec)
        };
        let blocks = |job: &Job, partition: Option<&str>| {
            matches!(
                state.topology_shape(job, partition),
                Some(TopologyShape::EnforcedBlocks(..))
            )
        };
        let plain: fn(&mut spur_core::job::JobSpec) = |_| {};

        assert!(blocks(&job("gpu", 1, plain), Some("gpu")));
        assert!(blocks(&job("all", 2, plain), Some("all")));
        for num_nodes in [1, 2] {
            let cpu = job("cpu", num_nodes, plain);
            assert!(
                !blocks(&cpu, Some("cpu")),
                "{num_nodes} nodes outside every block"
            );
            assert!(!blocks(&cpu, None), "scoped by the job's own partitions");
        }
        let pinned = job("all", 1, |spec| spec.nodelist = Some("n2".into()));
        assert!(
            !blocks(&pinned, Some("all")),
            "a health check pinned outside the blocks"
        );
        let reserved = job("all", 1, |spec| spec.reservation = Some("cpus".into()));
        assert!(!blocks(&reserved, Some("all")));
        let reserved = job("all", 1, |spec| spec.reservation = Some("gpus".into()));
        assert!(blocks(&reserved, Some("all")));
        let excluded = job("all", 1, |spec| spec.exclude = Some("n[0-1]".into()));
        assert!(!blocks(&excluded, Some("all")));
        let additive = job("all", 2, |spec| spec.nodelist = Some("n2".into()));
        assert!(
            blocks(&additive, Some("all")),
            "other block nodes are still candidates"
        );

        let both = job("gpu,cpu", 1, plain);
        let candidates: Vec<&Partition> = partitions[..2].iter().collect();
        assert!(state.topology_splits_partitions(&both, &candidates));
        assert_eq!(state.placement_topologies(&both).len(), 1);
    }

    #[test]
    fn nodes_outside_blocks_are_those_a_block_partition_cannot_use() {
        let file = spur_core::topology::TopologyFile::parse_conf("BlockName=b0 Nodes=n[0-1]\n")
            .expect("valid blocks");
        let mut entries = file.topologies;
        entries.push(spur_core::topology::NamedTopology {
            name: "flat".into(),
            cluster_default: false,
            topology: Topology::Flat,
            enforced: true,
        });
        let topologies = TopologySet::new(entries).expect("valid set");
        let partitions = [partition("all", None), partition("opted-out", Some("flat"))];
        let nodes = [
            node_in("n0", &["all"]),
            node_in("n2", &["all"]),
            node_in("n3", &["opted-out"]),
        ];
        let usage = PartitionNodeUsage::new();
        let state = ClusterState {
            nodes: &nodes,
            partitions: &partitions,
            reservations: &[],
            topologies: &topologies,
            fabric: None,
            busy_until: &HashMap::new(),
            preemption_handoffs: &HashMap::new(),
            partition_node_usage: &usage,
            script_placement_default: ScriptPlacement::default(),
        };
        assert_eq!(state.nodes_outside_blocks(), ["n2"]);
    }

    #[test]
    fn discovered_blocks_hold_jobs_whose_nodes_left_the_fabric() {
        let topologies = TopologySet::new(vec![spur_core::topology::NamedTopology {
            name: "fabric".into(),
            cluster_default: true,
            topology: Topology::Block(spur_core::topology::BlockTopology::discovered(None)),
            enforced: true,
        }])
        .expect("valid set");
        let partitions = [partition("gpu", None)];
        let nodes = [node_in("n0", &["gpu"])];
        let usage = PartitionNodeUsage::new();
        let state = ClusterState {
            nodes: &nodes,
            partitions: &partitions,
            reservations: &[],
            topologies: &topologies,
            fabric: None,
            busy_until: &HashMap::new(),
            preemption_handoffs: &HashMap::new(),
            partition_node_usage: &usage,
            script_placement_default: ScriptPlacement::default(),
        };
        let job = Job::new(
            1,
            spur_core::job::JobSpec {
                partition: Some("gpu".into()),
                ..Default::default()
            },
        );
        assert!(matches!(
            state.topology_shape(&job, Some("gpu")),
            Some(TopologyShape::EnforcedBlocks(..))
        ));
        assert!(state.nodes_outside_blocks().is_empty());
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
