// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::collections::{HashMap, HashSet};

use super::TopologyTree;

/// Name of the topology built from the legacy `[topology]` section, as Slurm
/// names the topology it loads from `topology.conf`.
pub const DEFAULT_TOPOLOGY: &str = "default";

#[derive(Debug, Clone)]
pub enum Topology {
    Tree(TopologyTree),
    Block(BlockTopology),
    Flat,
}

impl Topology {
    /// Switch or block membership used to keep a job's nodes close; flat has none.
    pub fn locality(&self) -> Option<&TopologyTree> {
        match self {
            Self::Tree(tree) => Some(tree),
            Self::Block(block) => Some(&block.tree),
            Self::Flat => None,
        }
    }
}

/// Base blocks, each a parentless switch in `tree`, and the aggregation levels
/// that Slurm's `BlockSizes` enforces over them.
#[derive(Debug, Clone)]
pub struct BlockTopology {
    pub tree: TopologyTree,
    /// Node counts of the enforced levels, base block size first. Empty when
    /// the topology came from legacy config, which enforces no levels.
    pub block_sizes: Vec<usize>,
    /// Base block names in declaration order; adjacent blocks aggregate.
    pub order: Vec<String>,
    /// Set for a `source: discovered` entry, whose blocks are rebuilt from
    /// the fabric view every pass. Holds its declared `block_sizes`.
    pub discovered: Option<DiscoveredBlocks>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredBlocks {
    pub block_sizes: Option<Vec<usize>>,
}

impl BlockTopology {
    /// Blocks without declared levels or order, as legacy config and fabric
    /// discovery produce them.
    pub fn from_tree(tree: TopologyTree) -> Self {
        let mut order: Vec<String> = tree.switches.keys().cloned().collect();
        order.sort();
        Self {
            tree,
            block_sizes: Vec::new(),
            order,
            discovered: None,
        }
    }

    /// A discovered entry before any fabric has been observed: no blocks.
    pub fn discovered(block_sizes: Option<Vec<usize>>) -> Self {
        Self {
            tree: TopologyTree {
                switches: HashMap::new(),
                node_switch: HashMap::new(),
            },
            block_sizes: Vec::new(),
            order: Vec::new(),
            discovered: Some(DiscoveredBlocks { block_sizes }),
        }
    }

    /// This entry with its blocks taken from `view`; declared entries are
    /// returned unchanged. A block with fewer nodes than the base block size
    /// is left out, so its nodes stay unused like nodes outside every block.
    pub fn with_fabric(&self, view: &crate::fabric::FabricView) -> Self {
        let Some(discovered) = &self.discovered else {
            return self.clone();
        };
        let mut tree = TopologyTree::from_fabric(view);
        let block_sizes = match &discovered.block_sizes {
            Some(sizes) => {
                let base = sizes.first().copied().unwrap_or(1);
                tree.switches.retain(|_, sw| sw.nodes.len() >= base);
                sizes.clone()
            }
            None => {
                let smallest = tree.switches.values().map(|sw| sw.nodes.len()).min();
                let total = tree.switches.values().map(|sw| sw.nodes.len()).sum();
                super::slurm_file::default_block_sizes(smallest.unwrap_or(1), total)
            }
        };
        let switches = &tree.switches;
        tree.node_switch.retain(|_, sw| switches.contains_key(sw));
        let mut order: Vec<String> = tree.switches.keys().cloned().collect();
        order.sort();
        Self {
            tree,
            block_sizes,
            order,
            discovered: Some(discovered.clone()),
        }
    }
}

#[derive(Debug, Clone)]
pub struct NamedTopology {
    pub name: String,
    pub cluster_default: bool,
    pub topology: Topology,
    /// Placement must honor this topology (Slurm semantics). Topologies from
    /// the legacy `[topology]` section are only a locality hint.
    pub enforced: bool,
}

/// A node's place in a topology, as Slurm's `SLURM_TOPOLOGY_ADDR` and
/// `SLURM_TOPOLOGY_ADDR_PATTERN` report it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TopologyAddr {
    pub addr: String,
    pub pattern: String,
}

impl NamedTopology {
    /// Slurm's node addresses: a tree gives one hostlist of the node's
    /// switches per level, top level first (`spine.leaf0.n1`,
    /// `switch.switch.node`); a block gives `b0.n1` (`block.node`); a flat
    /// topology, or a node in no block, gives the bare node name (`node`).
    pub fn node_addrs<'a>(
        &self,
        nodes: impl IntoIterator<Item = &'a str>,
    ) -> HashMap<String, TopologyAddr> {
        let bare = |node: &str| TopologyAddr {
            addr: node.to_string(),
            pattern: "node".into(),
        };
        match &self.topology {
            Topology::Tree(tree) if !tree.switches.is_empty() => {
                let levels = tree.slurm_levels();
                let top = levels.values().copied().max().unwrap_or(0);
                let mut parents: HashMap<&str, Vec<&str>> = HashMap::new();
                for sw in tree.switches.values() {
                    for child in &sw.children {
                        parents.entry(child.as_str()).or_default().push(&sw.name);
                    }
                }
                let pattern = format!("{}node", "switch.".repeat(top as usize + 1));
                nodes
                    .into_iter()
                    .map(|node| {
                        let mut by_level: Vec<Vec<String>> = vec![Vec::new(); top as usize + 1];
                        let mut seen = HashSet::new();
                        let mut stack: Vec<&str> = tree
                            .node_switch
                            .get(node)
                            .map(String::as_str)
                            .into_iter()
                            .collect();
                        while let Some(name) = stack.pop() {
                            if !seen.insert(name) {
                                continue;
                            }
                            if let Some(&level) = levels.get(name) {
                                by_level[level as usize].push(name.to_string());
                            }
                            stack.extend(parents.get(name).into_iter().flatten());
                        }
                        let mut addr: String = by_level
                            .iter()
                            .rev()
                            .map(|names| format!("{}.", crate::hostlist::compress(names)))
                            .collect();
                        addr.push_str(node);
                        let addr = TopologyAddr {
                            addr,
                            pattern: pattern.clone(),
                        };
                        (node.to_string(), addr)
                    })
                    .collect()
            }
            Topology::Block(blocks) => nodes
                .into_iter()
                .map(|node| {
                    let addr = match blocks.tree.node_switch.get(node) {
                        Some(block) => TopologyAddr {
                            addr: format!("{block}.{node}"),
                            pattern: "block.node".into(),
                        },
                        None => bare(node),
                    };
                    (node.to_string(), addr)
                })
                .collect(),
            _ => nodes
                .into_iter()
                .map(|node| (node.to_string(), bare(node)))
                .collect(),
        }
    }
}

/// Named topologies, shaped like Slurm's `topology.yaml`.
///
/// Never empty: without topology configuration it holds one flat `default`,
/// as Slurm falls back to flat without a topology plugin. The first entry
/// flagged `cluster_default` is the default (as in Slurm); with none flagged,
/// the first entry is.
#[derive(Debug, Clone)]
pub struct TopologySet {
    entries: Vec<NamedTopology>,
    default: usize,
    /// Partition name -> index of the topology it selects.
    by_partition: HashMap<String, usize>,
    /// Slurm `TopologyParam=TopoOptional`: only jobs that request a switch
    /// count are held to an enforced tree.
    topo_optional: bool,
    /// Node -> until when a running `--exclusive=topo` job keeps it free of
    /// other jobs because it shares that job's base block.
    exclusive_holds: HashMap<String, chrono::DateTime<chrono::Utc>>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TopologySetError {
    #[error("no topologies defined")]
    Empty,
    #[error("duplicate topology name {0:?}")]
    DuplicateName(String),
}

impl TopologySet {
    pub fn new(entries: Vec<NamedTopology>) -> Result<Self, TopologySetError> {
        if entries.is_empty() {
            return Err(TopologySetError::Empty);
        }
        let mut names = HashSet::new();
        if let Some(duplicate) = entries.iter().find(|e| !names.insert(e.name.as_str())) {
            return Err(TopologySetError::DuplicateName(duplicate.name.clone()));
        }
        let default = entries.iter().position(|e| e.cluster_default).unwrap_or(0);
        Ok(Self {
            entries,
            default,
            by_partition: HashMap::new(),
            topo_optional: false,
            exclusive_holds: HashMap::new(),
        })
    }

    pub fn single(name: &str, topology: Topology) -> Self {
        Self {
            entries: vec![NamedTopology {
                name: name.into(),
                cluster_default: true,
                topology,
                enforced: false,
            }],
            default: 0,
            by_partition: HashMap::new(),
            topo_optional: false,
            exclusive_holds: HashMap::new(),
        }
    }

    pub fn flat() -> Self {
        Self::single(DEFAULT_TOPOLOGY, Topology::Flat)
    }

    pub fn cluster_default(&self) -> &NamedTopology {
        &self.entries[self.default]
    }

    pub fn with_topo_optional(mut self, topo_optional: bool) -> Self {
        self.topo_optional = topo_optional;
        self
    }

    pub fn topo_optional(&self) -> bool {
        self.topo_optional
    }

    pub fn with_exclusive_holds(
        mut self,
        holds: HashMap<String, chrono::DateTime<chrono::Utc>>,
    ) -> Self {
        self.exclusive_holds = holds;
        self
    }

    pub fn exclusive_holds(&self) -> &HashMap<String, chrono::DateTime<chrono::Utc>> {
        &self.exclusive_holds
    }

    pub fn get(&self, name: &str) -> Option<&NamedTopology> {
        self.entries.iter().find(|e| e.name == name)
    }

    pub fn iter(&self) -> impl Iterator<Item = &NamedTopology> {
        self.entries.iter()
    }

    /// Point each `(partition, topology)` at its named topology. Returns the
    /// topology names this set lacks; those partitions keep the default.
    pub fn assign_partitions<'a>(
        &mut self,
        selections: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> Vec<String> {
        let mut unknown = Vec::new();
        for (partition, topology) in selections {
            match self.entries.iter().position(|e| e.name == topology) {
                Some(index) => {
                    self.by_partition.insert(partition.to_string(), index);
                }
                None => unknown.push(topology.to_string()),
            }
        }
        unknown
    }

    /// The topology placement uses in `partition`; `None` is a placement not
    /// scoped to one partition and gets the cluster default, as does a
    /// partition that selects none.
    pub fn for_partition(&self, partition: Option<&str>) -> &NamedTopology {
        partition
            .and_then(|name| self.by_partition.get(name))
            .map_or_else(|| self.cluster_default(), |&index| &self.entries[index])
    }
}

impl Default for TopologySet {
    fn default() -> Self {
        Self::flat()
    }
}

/// Whether a job's `--topology` request asks for node locality.
pub fn wants_locality(request: Option<&str>) -> bool {
    matches!(request, Some("tree" | "block"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fabric::FabricView;
    use crate::node::Node;
    use crate::topology::{SwitchConfig, TopologyConfig, TopologyTree};

    fn tree() -> TopologyTree {
        TopologyTree::from_switches(&[SwitchConfig {
            name: "leaf".into(),
            nodes: Some("n[0-1]".into()),
            switches: None,
        }])
    }

    fn named(name: &str, cluster_default: bool) -> NamedTopology {
        NamedTopology {
            name: name.into(),
            cluster_default,
            topology: Topology::Flat,
            enforced: false,
        }
    }

    fn empty_view() -> FabricView {
        FabricView {
            notices: vec![],
            namespace: "test".into(),
            unresolved: vec![],
            blocks: vec![],
        }
    }

    fn config(plugin: &str) -> TopologyConfig {
        TopologyConfig {
            plugin: plugin.into(),
            ..Default::default()
        }
    }

    #[test]
    fn legacy_tree_config_becomes_one_default_tree() {
        let config = TopologyConfig {
            switches: vec![SwitchConfig {
                name: "leaf".into(),
                nodes: Some("n[0-1]".into()),
                switches: None,
            }],
            ..config("tree")
        };
        let set = config.build_set(&[], &empty_view());
        let default = set.cluster_default();
        assert_eq!(default.name, DEFAULT_TOPOLOGY);
        assert!(matches!(default.topology, Topology::Tree(_)));
        assert_eq!(
            default
                .topology
                .locality()
                .expect("tree locality")
                .node_switch["n0"],
            "leaf"
        );
    }

    #[test]
    fn legacy_block_config_becomes_one_default_block() {
        let config = TopologyConfig {
            block_size: Some(2),
            ..config("block")
        };
        let nodes: Vec<Node> = ["n0", "n1", "n2", "n3"]
            .into_iter()
            .map(|name| Node::new(name.into(), Default::default()))
            .collect();
        let set = config.build_set(&nodes, &empty_view());
        let default = set.cluster_default();
        assert_eq!(default.name, DEFAULT_TOPOLOGY);
        assert!(matches!(default.topology, Topology::Block(_)));
        assert_eq!(
            default
                .topology
                .locality()
                .expect("block locality")
                .switches
                .len(),
            2
        );
    }

    #[test]
    fn legacy_tree_without_switches_keeps_an_empty_locality() {
        let set = config("tree").build_set(&[], &empty_view());
        let topology = &set.cluster_default().topology;
        assert!(matches!(topology, Topology::Tree(_)));
        assert!(topology
            .locality()
            .expect("tree locality")
            .switches
            .is_empty());
    }

    #[test]
    fn unconfigured_topology_is_a_flat_default() {
        let built: Vec<TopologySet> = ["none", "Tree", "fabric"]
            .into_iter()
            .map(|plugin| config(plugin).build_set(&[], &empty_view()))
            .collect();
        for set in built.iter().chain([&TopologySet::default()]) {
            let default = set.cluster_default();
            assert_eq!(default.name, DEFAULT_TOPOLOGY);
            assert!(matches!(default.topology, Topology::Flat));
            assert!(default.topology.locality().is_none());
        }
    }

    #[test]
    fn empty_set_is_rejected() {
        assert_eq!(
            TopologySet::new(vec![]).unwrap_err(),
            TopologySetError::Empty
        );
    }

    #[test]
    fn duplicate_names_are_rejected() {
        assert_eq!(
            TopologySet::new(vec![named("a", false), named("a", false)]).unwrap_err(),
            TopologySetError::DuplicateName("a".into())
        );
    }

    #[test]
    fn first_cluster_default_wins() {
        let set = TopologySet::new(vec![named("a", false), named("b", true), named("c", true)])
            .expect("valid set");
        assert_eq!(set.cluster_default().name, "b");
    }

    #[test]
    fn unflagged_set_defaults_to_first_entry() {
        let set = TopologySet::new(vec![named("a", false), named("b", false)]).expect("valid set");
        assert_eq!(set.cluster_default().name, "a");
    }

    #[test]
    fn partitions_resolve_to_their_topology_or_the_default() {
        let mut set =
            TopologySet::new(vec![named("a", false), named("b", true), named("c", false)])
                .expect("valid set");
        let unknown = set.assign_partitions([("gpu", "c"), ("cpu", "a"), ("old", "gone")]);
        assert_eq!(unknown, ["gone"]);
        assert_eq!(set.for_partition(Some("gpu")).name, "c");
        assert_eq!(set.for_partition(Some("cpu")).name, "a");
        assert_eq!(set.for_partition(Some("old")).name, "b");
        assert_eq!(set.for_partition(Some("unlisted")).name, "b");
        assert_eq!(set.for_partition(None).name, "b");
        assert_eq!(set.get("c").map(|t| t.name.as_str()), Some("c"));
        assert!(set.get("gone").is_none());
        let names: Vec<_> = set.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["a", "b", "c"]);
    }

    #[test]
    fn every_partition_gets_the_cluster_default() {
        let set = TopologySet::new(vec![named("a", false), named("b", true)]).expect("valid set");
        for partition in [Some("gpu"), Some("cpu"), None] {
            assert_eq!(set.for_partition(partition).name, "b", "{partition:?}");
        }
    }

    #[test]
    fn flat_has_no_locality() {
        assert!(Topology::Flat.locality().is_none());
        assert!(Topology::Tree(tree()).locality().is_some());
    }

    #[test]
    fn wants_locality_only_for_tree_and_block() {
        assert!(wants_locality(Some("tree")));
        assert!(wants_locality(Some("block")));
        for request in [None, Some("none"), Some("TREE"), Some("flat")] {
            assert!(!wants_locality(request), "{request:?}");
        }
    }

    fn addr(topology: &NamedTopology, node: &str) -> (String, String) {
        let addr = topology.node_addrs([node]).remove(node).expect("address");
        (addr.addr, addr.pattern)
    }

    #[test]
    fn topology_addr_for_tree_node() {
        let file = crate::topology::TopologyFile::parse_conf(
            "SwitchName=leaf0 Nodes=n[0-1]\nSwitchName=leaf1 Nodes=n[2-3]\n\
             SwitchName=spine0 Switches=leaf[0-1]\nSwitchName=spine1 Switches=leaf1\n\
             SwitchName=core Switches=spine[0-1]\n",
        )
        .expect("valid tree");
        let tree = &file.topologies[0];
        assert_eq!(
            addr(tree, "n0"),
            (
                "core.spine0.leaf0.n0".into(),
                "switch.switch.switch.node".into()
            )
        );
        assert_eq!(addr(tree, "n3").0, "core.spine[0-1].leaf1.n3");
        assert_eq!(addr(tree, "n9").0, "...n9");
    }

    #[test]
    fn topology_addr_for_block_node() {
        let file = crate::topology::TopologyFile::parse_conf("BlockName=b0 Nodes=n[0-1]\n")
            .expect("valid blocks");
        let blocks = &file.topologies[0];
        assert_eq!(addr(blocks, "n1"), ("b0.n1".into(), "block.node".into()));
        assert_eq!(addr(blocks, "n7"), ("n7".into(), "node".into()));
    }

    #[test]
    fn no_topology_addr_without_tree() {
        assert_eq!(
            addr(&named("flat", true), "n0"),
            ("n0".into(), "node".into())
        );
        let empty = NamedTopology {
            topology: Topology::Tree(TopologyTree::from_switches(&[])),
            ..named("tree", true)
        };
        assert_eq!(addr(&empty, "n0"), ("n0".into(), "node".into()));
    }
}
