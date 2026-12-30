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

    /// Whether some base block lists `node`.
    pub fn holds_node(&self, node: &str) -> bool {
        self.tree.node_switch.contains_key(node)
    }

    /// Base blocks per block at each level, base level first. As in Slurm,
    /// levels stop at the first one that holds every base block.
    pub fn level_units(&self) -> Vec<usize> {
        let base = self.block_sizes.first().copied().unwrap_or(1).max(1);
        let mut units = Vec::new();
        for size in &self.block_sizes {
            let unit = (size / base).max(1);
            units.push(unit);
            if unit >= self.order.len() {
                break;
            }
        }
        if units.is_empty() {
            units.push(1);
        }
        units
    }

    /// Slurm's aggregated block records: each level above the base groups
    /// aligned runs of base blocks in file order. A trailing run no larger than
    /// one block of the level below is left out, as it would repeat that
    /// block. Indexes continue after the base blocks, in creation order, and
    /// records are ordered by level.
    pub fn aggregated_blocks(&self) -> Vec<AggregatedBlock> {
        let units = self.level_units();
        let base_nodes = self.block_sizes.first().copied().unwrap_or(0);
        let count = self.order.len();
        let mut records: Vec<AggregatedBlock> = Vec::new();
        let mut open: Vec<Option<usize>> = vec![None; units.len()];
        for (i, name) in self.order.iter().enumerate() {
            for level in 1..units.len() {
                if i % units[level] != 0 {
                    if let Some(record) = open[level] {
                        records[record].blocks.push(name.clone());
                    }
                    continue;
                }
                let remaining = count - i;
                if units[level] > remaining && units[level - 1] >= remaining {
                    open[level] = None;
                    continue;
                }
                open[level] = Some(records.len());
                records.push(AggregatedBlock {
                    index: count + records.len(),
                    level,
                    blocks: vec![name.clone()],
                    nodes: Vec::new(),
                    size: base_nodes * units[level],
                });
            }
        }
        records.sort_by_key(|record| record.level);
        for record in &mut records {
            let mut nodes: Vec<String> = record
                .blocks
                .iter()
                .filter_map(|block| self.tree.switches.get(block))
                .flat_map(|block| block.nodes.iter().cloned())
                .collect();
            nodes.sort();
            record.nodes = nodes;
        }
        records
    }
}

/// A block above the base level, as Slurm's `AggregatedBlock=` record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AggregatedBlock {
    pub index: usize,
    pub level: usize,
    /// Base block names, in file order.
    pub blocks: Vec<String>,
    pub nodes: Vec<String>,
    /// Node count of a full block at this level.
    pub size: usize,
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
    fn topologies_are_found_by_name() {
        let set = TopologySet::new(vec![named("a", false), named("b", true)]).expect("valid set");
        assert_eq!(set.get("a").map(|t| t.name.as_str()), Some("a"));
        assert!(set.get("gone").is_none());
        let names: Vec<_> = set.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["a", "b"]);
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

    fn blocks(text: &str) -> BlockTopology {
        match crate::topology::TopologyFile::parse_conf(text)
            .expect("valid blocks")
            .topologies
            .remove(0)
            .topology
        {
            Topology::Block(blocks) => blocks,
            other => panic!("expected blocks, got {other:?}"),
        }
    }

    #[test]
    fn aggregated_blocks_follow_slurm() {
        let two = blocks("BlockName=b0 Nodes=n[0-1]\nBlockName=b1 Nodes=n[2-3]\nBlockSizes=2,4\n");
        assert_eq!(two.level_units(), [1, 2]);
        assert_eq!(
            two.aggregated_blocks(),
            [AggregatedBlock {
                index: 2,
                level: 1,
                blocks: vec!["b0".into(), "b1".into()],
                nodes: vec!["n0".into(), "n1".into(), "n2".into(), "n3".into()],
                size: 4,
            }]
        );

        // Three base blocks: the level-1 run starting at b2 would only repeat
        // b2, so Slurm skips it; level 2 stops the levels and keeps a partial run.
        let three = blocks(
            "BlockName=b0 Nodes=n[0-1]\nBlockName=b1 Nodes=n[2-3]\nBlockName=b2 Nodes=n[4-5]\n\
             BlockSizes=2,4,8,16\n",
        );
        assert_eq!(three.level_units(), [1, 2, 4]);
        let records: Vec<_> = three
            .aggregated_blocks()
            .into_iter()
            .map(|r| (r.index, r.level, r.blocks.join(","), r.size))
            .collect();
        assert_eq!(
            records,
            [
                (3, 1, "b0,b1".to_string(), 4),
                (4, 2, "b0,b1,b2".to_string(), 8)
            ]
        );

        let legacy = BlockTopology::from_tree(two.tree.clone());
        assert!(legacy.aggregated_blocks().is_empty());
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
