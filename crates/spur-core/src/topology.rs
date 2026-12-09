// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde::{Deserialize, Serialize};

use crate::hostlist;

mod functions;
mod set;
mod slurm_file;
pub use functions::{has_hostlist_functions, resolve_hostlist_functions, HostlistFunctionError};
pub use set::{
    wants_locality, AggregatedBlock, BlockTopology, DiscoveredBlocks, NamedTopology, Topology,
    TopologyAddr, TopologySet, TopologySetError, DEFAULT_TOPOLOGY,
};
pub use slurm_file::{TopologyFile, TopologyFileError, MAX_TOPOLOGY_FILE_BYTES};

/// A switch as a configuration declares it, before parent links are derived.
pub(crate) struct DeclaredSwitch {
    pub name: String,
    pub nodes: Vec<String>,
    pub children: Vec<String>,
    pub link_speed: Option<u32>,
}

/// A switch in the fabric hierarchy.
///
/// Leaf switches have `nodes` populated (directly attached compute nodes).
/// Non-leaf (aggregation) switches have `children` populated (child switch names).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Switch {
    pub name: String,
    /// Compute nodes directly attached to this switch (leaf switches only).
    pub nodes: Vec<String>,
    /// Child switch names (aggregation switches only).
    pub children: Vec<String>,
    /// Parent switch name (None for root switches).
    pub parent: Option<String>,
    /// Shortest distance from a root (root = 0).
    pub depth: u32,
    /// Slurm `LinkSpeed`, shown by `scontrol show topology` only; placement
    /// ignores it. Slurm's default when unset is 1.
    #[serde(default = "default_link_speed")]
    pub link_speed: u32,
}

fn default_link_speed() -> u32 {
    1
}

/// The node topology, built from configuration or observed fabric membership.
///
/// Supports two modes:
/// - **tree**: Hierarchical switch topology (fat-tree, dragonfly).
///   Nodes are grouped under leaf switches, which connect to aggregation switches.
/// - **block**: Flat grouping by explicit membership or configured block size.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TopologyTree {
    /// All switches by name.
    pub switches: HashMap<String, Switch>,
    /// node_name → leaf switch name (fast lookup).
    pub node_switch: HashMap<String, String>,
}

impl TopologyTree {
    /// Project complete whole-node fabric membership into the existing leaf model.
    pub fn from_fabric(view: &crate::fabric::FabricView) -> Self {
        let mut owners: BTreeMap<&str, BTreeSet<usize>> = BTreeMap::new();
        let mut excluded: BTreeSet<&str> = view
            .unresolved
            .iter()
            .map(|item| item.device.node.as_str())
            .collect();
        for (index, block) in view.blocks.iter().enumerate() {
            for member in &block.members {
                let node = member.device.node.as_str();
                owners.entry(node).or_default().insert(index);
                if !block.issues.is_empty() {
                    excluded.insert(node);
                }
            }
        }
        let mut groups: BTreeMap<usize, Vec<String>> = BTreeMap::new();
        for (node, blocks) in owners {
            // A node with split or incomplete GPU membership has no single leaf.
            if excluded.contains(node) || blocks.len() != 1 {
                continue;
            }
            if let Some(index) = blocks.into_iter().next() {
                groups.entry(index).or_default().push(node.to_string());
            }
        }
        let mut switches = HashMap::new();
        let mut node_switch = HashMap::new();
        for (index, nodes) in groups {
            let key = &view.blocks[index].key;
            let name = format!(
                "fabric:{}:{}{}:{}{}:{}",
                key.namespace.len(),
                key.namespace,
                key.physical_domain.len(),
                key.physical_domain,
                key.fabric_domain.len(),
                key.fabric_domain,
            );
            for node in &nodes {
                node_switch.insert(node.clone(), name.clone());
            }
            switches.insert(
                name.clone(),
                Switch {
                    name,
                    nodes,
                    children: Vec::new(),
                    parent: None,
                    depth: 0,
                    link_speed: default_link_speed(),
                },
            );
        }
        Self {
            switches,
            node_switch,
        }
    }

    /// Build a topology tree from switch config entries.
    ///
    /// Each entry defines a switch with either `nodes` (leaf) or `switches` (aggregation).
    /// Parent links and depths are computed automatically.
    pub fn from_switches(switch_configs: &[SwitchConfig]) -> Self {
        Self::from_declared(
            switch_configs
                .iter()
                .map(|sc| DeclaredSwitch {
                    name: sc.name.clone(),
                    nodes: sc
                        .nodes
                        .as_deref()
                        .map(|pattern| hostlist::expand(pattern).unwrap_or_default())
                        .unwrap_or_default(),
                    children: sc
                        .switches
                        .as_deref()
                        .map(|pattern| pattern.split(',').map(|s| s.trim().to_string()).collect())
                        .unwrap_or_default(),
                    link_speed: None,
                })
                .collect(),
        )
    }

    /// Build a tree from switches in declaration order.
    ///
    /// A switch listed as a child of several parents (redundant fat-tree
    /// uplinks) records the first parent declared as `parent`, which distances
    /// follow; membership follows every parent (`switches_above`).
    pub(crate) fn from_declared(declared: Vec<DeclaredSwitch>) -> Self {
        let mut switches = HashMap::new();
        let mut node_switch = HashMap::new();
        let mut child_to_parent: HashMap<String, String> = HashMap::new();
        for sw in &declared {
            for child in &sw.children {
                child_to_parent
                    .entry(child.clone())
                    .or_insert_with(|| sw.name.clone());
            }
        }
        for sw in declared {
            for node in &sw.nodes {
                node_switch.insert(node.clone(), sw.name.clone());
            }
            let parent = child_to_parent.get(&sw.name).cloned();
            switches.insert(
                sw.name.clone(),
                Switch {
                    name: sw.name,
                    nodes: sw.nodes,
                    children: sw.children,
                    parent,
                    depth: 0,
                    link_speed: sw.link_speed.unwrap_or_else(default_link_speed),
                },
            );
        }

        // Third pass: compute depths (BFS from roots)
        let roots: Vec<String> = switches
            .values()
            .filter(|sw| sw.parent.is_none())
            .map(|sw| sw.name.clone())
            .collect();

        let mut queue: std::collections::VecDeque<(String, u32)> =
            roots.into_iter().map(|name| (name, 0)).collect();

        // A cyclic hierarchy reachable from a root would otherwise loop forever.
        let mut placed = BTreeSet::new();
        while let Some((name, depth)) = queue.pop_front() {
            if !placed.insert(name.clone()) {
                continue;
            }
            let children = if let Some(sw) = switches.get_mut(&name) {
                sw.depth = depth;
                sw.children.clone()
            } else {
                continue;
            };
            for child in children {
                queue.push_back((child, depth + 1));
            }
        }

        Self {
            switches,
            node_switch,
        }
    }

    /// Build a topology from block config (flat rack grouping).
    ///
    /// Nodes are grouped into blocks of `block_size`, creating one switch per block.
    pub fn from_blocks(all_nodes: &[String], block_size: usize) -> Self {
        let mut switches = HashMap::new();
        let mut node_switch = HashMap::new();
        let block_size = block_size.max(1);

        for (i, chunk) in all_nodes.chunks(block_size).enumerate() {
            let name = format!("block{:03}", i);
            let nodes: Vec<String> = chunk.to_vec();
            for node in &nodes {
                node_switch.insert(node.clone(), name.clone());
            }
            switches.insert(
                name.clone(),
                Switch {
                    name,
                    nodes,
                    children: Vec::new(),
                    parent: None,
                    depth: 0,
                    link_speed: default_link_speed(),
                },
            );
        }

        Self {
            switches,
            node_switch,
        }
    }

    /// Compute the hop distance between two nodes in the switch tree.
    ///
    /// 0 = same switch, 1 = sibling switches (same parent), 2 = grandparent, etc.
    /// Returns u32::MAX if either node is unknown.
    pub fn distance(&self, a: &str, b: &str) -> u32 {
        let sw_a = match self.node_switch.get(a) {
            Some(s) => s,
            None => return u32::MAX,
        };
        let sw_b = match self.node_switch.get(b) {
            Some(s) => s,
            None => return u32::MAX,
        };

        if sw_a == sw_b {
            return 0;
        }

        // Walk up from both switches to find the lowest common ancestor
        let ancestors_a = self.ancestors(sw_a);
        let ancestors_b = self.ancestors(sw_b);

        // Find LCA
        for (depth_a, anc_a) in &ancestors_a {
            for (depth_b, anc_b) in &ancestors_b {
                if anc_a == anc_b {
                    return depth_a + depth_b;
                }
            }
        }

        // No common ancestor — different trees
        u32::MAX
    }

    /// Get the ancestor chain of a switch: [(hops_from_switch, ancestor_name), ...]
    fn ancestors(&self, switch_name: &str) -> Vec<(u32, String)> {
        let mut result = vec![(0, switch_name.to_string())];
        let mut seen = BTreeSet::from([switch_name]);
        let mut current = switch_name;
        let mut hops = 1;

        // Stop at a repeated switch: a parent cycle has no root to reach.
        while let Some(parent) = self
            .switches
            .get(current)
            .and_then(|sw| sw.parent.as_deref())
        {
            if !seen.insert(parent) {
                break;
            }
            result.push((hops, parent.to_string()));
            current = parent;
            hops += 1;
        }

        result
    }

    /// Group node names by their leaf switch.
    pub fn group_by_switch<'a>(&self, nodes: &[&'a str]) -> HashMap<String, Vec<&'a str>> {
        let mut groups: HashMap<String, Vec<&'a str>> = HashMap::new();
        for &node in nodes {
            let switch = self
                .node_switch
                .get(node)
                .cloned()
                .unwrap_or_else(|| "unknown".to_string());
            groups.entry(switch).or_default().push(node);
        }
        groups
    }

    /// Select `count` nodes from `candidates` that are topologically closest.
    ///
    /// Strategy:
    /// 1. Group candidates by leaf switch
    /// 2. Sort groups by size (largest first)
    /// 3. If the largest group has enough nodes, use it exclusively (block mode)
    /// 4. Otherwise, greedily add closest neighboring groups until we have enough
    ///
    /// Returns node names in locality order (same-switch nodes adjacent).
    pub fn select_local_nodes<'a>(&self, candidates: &[&'a str], count: usize) -> Vec<&'a str> {
        if candidates.len() <= count {
            return candidates.to_vec();
        }

        let (known, unknown): (Vec<_>, Vec<_>) = candidates
            .iter()
            .copied()
            .partition(|node| self.node_switch.contains_key(*node));
        if known.is_empty() {
            return candidates.iter().copied().take(count).collect();
        }
        let groups = self.group_by_switch(&known);
        let mut sorted_groups: Vec<(String, Vec<&'a str>)> = groups.into_iter().collect();
        sorted_groups.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then_with(|| a.0.cmp(&b.0)));

        // If the largest group has enough, use it
        if sorted_groups[0].1.len() >= count {
            return sorted_groups[0].1[..count].to_vec();
        }

        // Greedy: take from largest group first, then closest neighbors
        let seed_switch = sorted_groups[0].0.clone();
        let mut result: Vec<&'a str> = Vec::new();

        // Sort remaining groups by distance to seed switch
        let mut groups_with_dist: Vec<(u32, String, Vec<&'a str>)> = sorted_groups
            .into_iter()
            .map(|(sw_name, nodes)| {
                let dist = self.switch_distance(&seed_switch, &sw_name);
                (dist, sw_name, nodes)
            })
            .collect();
        groups_with_dist.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

        for (_, _, nodes) in groups_with_dist {
            let remaining = count - result.len();
            if remaining == 0 {
                break;
            }
            let take = remaining.min(nodes.len());
            result.extend_from_slice(&nodes[..take]);
        }
        result.extend(unknown.into_iter().take(count - result.len()));

        result
    }

    /// Slurm switch levels: leaves are 0 and a switch is one above its highest
    /// child. Iterative so a deep hierarchy cannot overflow the stack; a child
    /// already on the current path (a cycle, which both builders reject) is
    /// ignored.
    pub fn slurm_levels(&self) -> HashMap<String, u32> {
        let children_of = |name: &str| {
            self.switches
                .get(name)
                .map(|sw| sw.children.as_slice())
                .unwrap_or_default()
        };
        let mut levels: HashMap<&str, u32> = HashMap::new();
        let mut on_path: BTreeSet<&str> = BTreeSet::new();
        for root in self.switches.keys() {
            if levels.contains_key(root.as_str()) {
                continue;
            }
            // Each frame is a switch on the current path and its next child to visit.
            let mut path: Vec<(&str, usize)> = vec![(root.as_str(), 0)];
            on_path.insert(root.as_str());
            while let Some(&(name, next)) = path.last() {
                let children = children_of(name);
                if let Some(child) = children.get(next) {
                    if let Some(frame) = path.last_mut() {
                        frame.1 += 1;
                    }
                    let child = child.as_str();
                    let unvisited = self.switches.contains_key(child)
                        && !levels.contains_key(child)
                        && !on_path.contains(child);
                    if unvisited {
                        on_path.insert(child);
                        path.push((child, 0));
                    }
                    continue;
                }
                let level = children
                    .iter()
                    .filter_map(|child| levels.get(child.as_str()))
                    .map(|level| level + 1)
                    .max()
                    .unwrap_or(0);
                levels.insert(name, level);
                on_path.remove(name);
                path.pop();
            }
        }
        levels
            .into_iter()
            .map(|(name, level)| (name.to_string(), level))
            .collect()
    }

    /// Each switch mapped to itself and every switch above it through any
    /// parent, so a switch listed under several parents counts under all of
    /// them, as Slurm builds each switch's node set from all its children.
    pub fn switches_above(&self) -> HashMap<&str, Vec<&str>> {
        let mut parents: HashMap<&str, Vec<&str>> = HashMap::new();
        for sw in self.switches.values() {
            for child in &sw.children {
                if let Some((child, _)) = self.switches.get_key_value(child.as_str()) {
                    parents
                        .entry(child.as_str())
                        .or_default()
                        .push(sw.name.as_str());
                }
            }
        }
        self.switches
            .keys()
            .map(|start| {
                let mut seen = BTreeSet::from([start.as_str()]);
                let mut stack = vec![start.as_str()];
                while let Some(name) = stack.pop() {
                    for &parent in parents.get(name).into_iter().flatten() {
                        if seen.insert(parent) {
                            stack.push(parent);
                        }
                    }
                }
                (start.as_str(), seen.into_iter().collect())
            })
            .collect()
    }

    /// Every node attached at or below `switch`, sorted.
    pub fn nodes_under(&self, switch: &str) -> Vec<String> {
        let mut nodes = BTreeSet::new();
        let mut seen = BTreeSet::new();
        let mut stack = vec![switch];
        while let Some(name) = stack.pop() {
            if !seen.insert(name) {
                continue;
            }
            let Some(sw) = self.switches.get(name) else {
                continue;
            };
            nodes.extend(sw.nodes.iter().cloned());
            stack.extend(sw.children.iter().map(String::as_str));
        }
        nodes.into_iter().collect()
    }

    /// Distance between two switches (not nodes).
    fn switch_distance(&self, a: &str, b: &str) -> u32 {
        if a == b {
            return 0;
        }

        let ancestors_a = self.ancestors(a);
        let ancestors_b = self.ancestors(b);

        for (depth_a, anc_a) in &ancestors_a {
            for (depth_b, anc_b) in &ancestors_b {
                if anc_a == anc_b {
                    return depth_a + depth_b;
                }
            }
        }

        u32::MAX
    }
}

/// Configuration for a single switch (from TOML config).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SwitchConfig {
    pub name: String,
    /// Hostlist pattern of compute nodes (leaf switch).
    pub nodes: Option<String>,
    /// Comma-separated child switch names (aggregation switch).
    pub switches: Option<String>,
}

/// Top-level topology configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TopologyConfig {
    #[serde(default)]
    pub external: Option<ExternalFabricConfig>,
    /// Plugin type: "tree", "block", or "none".
    #[serde(default = "default_topo_plugin")]
    pub plugin: String,
    /// Switch definitions (for tree mode).
    #[serde(default)]
    pub switches: Vec<SwitchConfig>,
    /// Block size (for block mode): how many nodes per block/rack.
    pub block_size: Option<usize>,
    /// Slurm topology.yaml or topology.conf. Its topologies replace the
    /// legacy `plugin`, `switches` and `block_size`, which must stay unset.
    #[serde(default)]
    pub file: Option<std::path::PathBuf>,
    #[serde(skip)]
    pub loaded_file: Option<std::sync::Arc<TopologyFile>>,
    /// Slurm `TopologyParam` options. Only `TopoOptional` is supported.
    #[serde(default)]
    pub topology_param: Vec<String>,
}

impl TopologyConfig {
    /// `file` replaces the legacy keys; setting both would leave it unclear
    /// which topology placement follows.
    pub fn check_file_settings(&self) -> Result<(), crate::config::ConfigError> {
        if let Some(unknown) = self
            .topology_param
            .iter()
            .find(|param| !param.eq_ignore_ascii_case("TopoOptional"))
        {
            return Err(crate::config::ConfigError::InvalidValue {
                field: "topology.topology_param".into(),
                value: format!("unsupported option {unknown:?}; only TopoOptional is supported"),
            });
        }
        let Some(path) = &self.file else {
            return Ok(());
        };
        let invalid = |value: &str| {
            Err(crate::config::ConfigError::InvalidValue {
                field: "topology.file".into(),
                value: value.into(),
            })
        };
        if !path.is_absolute() {
            return invalid("requires an absolute file path");
        }
        if self.plugin != "none" || !self.switches.is_empty() || self.block_size.is_some() {
            return invalid(
                "cannot be combined with topology.plugin, topology.switches or topology.block_size",
            );
        }
        Ok(())
    }

    /// Whether `build_set` reads the fabric view: for discovered blocks, or
    /// a legacy block plugin or switchless tree that falls back to fabric
    /// membership. A tree with declared switches never looks at it.
    pub fn reads_fabric(&self) -> bool {
        match &self.loaded_file {
            Some(file) => file.topologies.iter().any(|named| {
                matches!(&named.topology, Topology::Block(block) if block.discovered.is_some())
            }),
            None => match self.plugin.as_str() {
                "block" => true,
                "tree" => self.switches.is_empty(),
                _ => false,
            },
        }
    }

    /// Whether `build_set` reads the node list: only legacy sized blocks name
    /// the nodes they group.
    pub fn reads_nodes(&self) -> bool {
        self.loaded_file.is_none() && self.plugin == "block"
    }

    pub fn topo_optional(&self) -> bool {
        self.topology_param
            .iter()
            .any(|param| param.eq_ignore_ascii_case("TopoOptional"))
    }

    /// Parse `file`, if set. Controller only: agents never read the topology.
    pub fn load_file(&mut self) -> Result<(), String> {
        self.loaded_file = self
            .file
            .as_deref()
            .map(|path| TopologyFile::read(path).map(std::sync::Arc::new))
            .transpose()
            .map_err(|e| format!("topology.file: {e}"))?;
        Ok(())
    }

    /// Reject a switch hierarchy with a cycle; it has no root, so no distance
    /// or locality is defined for it. Multiple parents and unknown children
    /// stay allowed.
    pub fn check_switch_hierarchy(&self) -> Result<(), crate::config::ConfigError> {
        let children: HashMap<&str, Vec<&str>> = self
            .switches
            .iter()
            .map(|sw| {
                let listed = sw
                    .switches
                    .as_deref()
                    .map(|list| list.split(',').map(str::trim).collect())
                    .unwrap_or_default();
                (sw.name.as_str(), listed)
            })
            .collect();
        let mut done = BTreeSet::new();
        for sw in &self.switches {
            if let Some(cycle) = find_cycle(&sw.name, &children, &mut done) {
                return Err(crate::config::ConfigError::InvalidValue {
                    field: "topology.switches".into(),
                    value: format!("switch hierarchy has a cycle: {}", cycle.join(" -> ")),
                });
            }
        }
        Ok(())
    }

    pub fn build(
        &self,
        nodes: &[crate::node::Node],
        view: &crate::fabric::FabricView,
    ) -> Option<TopologyTree> {
        if self.plugin == "tree" && !self.switches.is_empty() {
            return Some(TopologyTree::from_switches(&self.switches));
        }
        if !matches!(self.plugin.as_str(), "tree" | "block") {
            return None;
        }
        // Unavailable markers carry no fabric evidence, so plain clusters keep sized blocks.
        let has_membership_source = !view.blocks.is_empty()
            || view.unresolved.iter().any(|item| {
                !matches!(
                    item.issue.as_str(),
                    "missing_observation" | "unavailable_observation"
                )
            })
            || self
                .external
                .as_ref()
                .is_some_and(|external| external.block_file.is_some());
        if has_membership_source {
            return Some(TopologyTree::from_fabric(view));
        }
        if self.plugin == "tree" {
            return Some(TopologyTree::from_switches(&self.switches));
        }
        let mut names: Vec<_> = nodes.iter().map(|node| node.name.clone()).collect();
        names.sort();
        Some(TopologyTree::from_blocks(
            &names,
            self.block_size.unwrap_or(18),
        ))
    }

    /// The topologies of the loaded `file`; otherwise the legacy section as
    /// one topology named `default`, or a flat default when it configures no
    /// locality.
    pub fn build_set(
        &self,
        nodes: &[crate::node::Node],
        view: &crate::fabric::FabricView,
    ) -> TopologySet {
        if let Some(file) = &self.loaded_file {
            let topologies = file
                .topologies
                .iter()
                .map(|named| match &named.topology {
                    Topology::Block(block) if block.discovered.is_some() => NamedTopology {
                        topology: Topology::Block(block.with_fabric(view)),
                        ..named.clone()
                    },
                    _ => named.clone(),
                })
                .collect();
            match TopologySet::new(topologies) {
                Ok(set) => return set.with_topo_optional(self.topo_optional()),
                Err(error) => tracing::error!(%error, "topology file cannot form a topology set"),
            }
        }
        let Some(tree) = self.build(nodes, view) else {
            return TopologySet::flat();
        };
        let topology = if self.plugin == "block" {
            Topology::Block(BlockTopology::from_tree(tree))
        } else {
            Topology::Tree(tree)
        };
        TopologySet::single(DEFAULT_TOPOLOGY, topology)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExternalFabricConfig {
    #[serde(default)]
    pub block_file: Option<std::path::PathBuf>,
    #[serde(skip)]
    pub loaded_block_file: Option<crate::block_file::BlockFile>,
}

impl ExternalFabricConfig {
    pub fn load_block_file(&mut self) -> Result<(), String> {
        self.loaded_block_file = self
            .block_file
            .as_deref()
            .map(crate::block_file::BlockFile::read)
            .transpose()?;
        Ok(())
    }
}

/// Depth-first search from `start`; returns the first cycle found as a path that
/// starts and ends at the same switch. Iterative so a deep chain cannot
/// overflow the stack of the thread running reconfigure.
fn find_cycle<'a>(
    start: &'a str,
    children: &HashMap<&'a str, Vec<&'a str>>,
    done: &mut BTreeSet<&'a str>,
) -> Option<Vec<&'a str>> {
    if done.contains(start) {
        return None;
    }
    // Each frame is a switch on the current path and its next child to visit.
    let mut path: Vec<(&str, usize)> = vec![(start, 0)];
    let mut on_path = BTreeSet::from([start]);
    while let Some((name, index)) = path.last_mut() {
        let name = *name;
        let Some(&child) = children.get(name).and_then(|listed| listed.get(*index)) else {
            path.pop();
            on_path.remove(name);
            done.insert(name);
            continue;
        };
        *index += 1;
        if on_path.contains(child) {
            let from = path.iter().position(|&(on, _)| on == child).unwrap_or(0);
            let mut cycle: Vec<&str> = path[from..].iter().map(|&(on, _)| on).collect();
            cycle.push(child);
            return Some(cycle);
        }
        if children.contains_key(child) && !done.contains(child) {
            path.push((child, 0));
            on_path.insert(child);
        }
    }
    None
}

fn default_topo_plugin() -> String {
    "none".into()
}

impl Default for TopologyConfig {
    fn default() -> Self {
        Self {
            external: None,
            plugin: "none".into(),
            switches: Vec::new(),
            block_size: None,
            file: None,
            loaded_file: None,
            topology_param: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_tree_config() -> Vec<SwitchConfig> {
        vec![
            SwitchConfig {
                name: "rack01".into(),
                nodes: Some("node[001-004]".into()),
                switches: None,
            },
            SwitchConfig {
                name: "rack02".into(),
                nodes: Some("node[005-008]".into()),
                switches: None,
            },
            SwitchConfig {
                name: "fabric0".into(),
                nodes: None,
                switches: Some("rack01,rack02".into()),
            },
        ]
    }

    #[test]
    fn test_tree_build() {
        let tree = TopologyTree::from_switches(&make_tree_config());
        assert_eq!(tree.switches.len(), 3);
        assert_eq!(tree.node_switch.len(), 8);
        assert_eq!(tree.node_switch.get("node001").unwrap(), "rack01");
        assert_eq!(tree.node_switch.get("node005").unwrap(), "rack02");
    }

    #[test]
    fn test_distance_same_switch() {
        let tree = TopologyTree::from_switches(&make_tree_config());
        assert_eq!(tree.distance("node001", "node002"), 0);
    }

    #[test]
    fn test_distance_sibling_switches() {
        let tree = TopologyTree::from_switches(&make_tree_config());
        // node001 (rack01) → fabric0 → rack02 → node005 = 2 hops
        assert_eq!(tree.distance("node001", "node005"), 2);
    }

    #[test]
    fn test_distance_unknown_node() {
        let tree = TopologyTree::from_switches(&make_tree_config());
        assert_eq!(tree.distance("node001", "unknown"), u32::MAX);
    }

    #[test]
    fn test_block_topology() {
        let nodes: Vec<String> = (1..=10).map(|i| format!("node{:03}", i)).collect();
        let tree = TopologyTree::from_blocks(&nodes, 4);
        assert_eq!(tree.switches.len(), 3); // 4+4+2
        assert_eq!(tree.node_switch.get("node001").unwrap(), "block000");
        assert_eq!(tree.node_switch.get("node005").unwrap(), "block001");
        assert_eq!(tree.node_switch.get("node009").unwrap(), "block002");
        assert_eq!(tree.distance("node001", "node004"), 0); // same block
        assert_eq!(tree.distance("node001", "node005"), u32::MAX); // different blocks, no parent
    }

    #[test]
    fn test_select_local_from_single_switch() {
        let tree = TopologyTree::from_switches(&make_tree_config());
        let candidates: Vec<&str> = vec![
            "node001", "node002", "node003", "node004", "node005", "node006", "node007", "node008",
        ];
        let selected = tree.select_local_nodes(&candidates, 3);
        assert_eq!(selected.len(), 3);
        // All 3 should be from the same rack
        let switch = tree.node_switch.get(selected[0]).unwrap();
        for node in &selected {
            assert_eq!(tree.node_switch.get(*node).unwrap(), switch);
        }
    }

    #[test]
    fn test_select_local_spans_switches() {
        let tree = TopologyTree::from_switches(&make_tree_config());
        let candidates: Vec<&str> = vec![
            "node001", "node002", "node003", "node004", "node005", "node006", "node007", "node008",
        ];
        // Need 6 nodes — must span both racks
        let selected = tree.select_local_nodes(&candidates, 6);
        assert_eq!(selected.len(), 6);
    }

    #[test]
    fn test_group_by_switch() {
        let tree = TopologyTree::from_switches(&make_tree_config());
        let candidates: Vec<&str> = vec!["node001", "node003", "node005"];
        let groups = tree.group_by_switch(&candidates);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups.get("rack01").unwrap().len(), 2);
        assert_eq!(groups.get("rack02").unwrap().len(), 1);
    }

    #[test]
    fn test_depths() {
        let tree = TopologyTree::from_switches(&make_tree_config());
        assert_eq!(tree.switches.get("fabric0").unwrap().depth, 0);
        assert_eq!(tree.switches.get("rack01").unwrap().depth, 1);
        assert_eq!(tree.switches.get("rack02").unwrap().depth, 1);
    }

    #[test]
    fn slurm_levels_count_up_from_the_leaves() {
        let tree = TopologyTree::from_switches(&make_tree_config());
        let levels = tree.slurm_levels();
        assert_eq!(levels["rack01"], 0);
        assert_eq!(levels["rack02"], 0);
        assert_eq!(levels["fabric0"], 1);
        assert_eq!(tree.nodes_under("fabric0").len(), 8);
        assert_eq!(
            tree.nodes_under("rack01"),
            ["node001", "node002", "node003", "node004"]
        );
        assert!(tree.nodes_under("missing").is_empty());
    }

    #[test]
    fn test_parent_links() {
        let tree = TopologyTree::from_switches(&make_tree_config());
        assert_eq!(
            tree.switches.get("rack01").unwrap().parent.as_deref(),
            Some("fabric0")
        );
        assert!(tree.switches.get("fabric0").unwrap().parent.is_none());
    }
}

#[cfg(test)]
mod external_config_tests {
    use super::*;

    #[test]
    fn legacy_topology_json_omits_external_policy() {
        let config: TopologyConfig =
            serde_json::from_str(r#"{"plugin":"none","switches":[],"block_size":null}"#).unwrap();
        assert!(config.external.is_none());
        assert!(config.file.is_none());
    }

    fn file_config(path: &str) -> TopologyConfig {
        TopologyConfig {
            file: Some(path.into()),
            ..Default::default()
        }
    }

    #[test]
    fn file_replaces_legacy_keys_and_needs_an_absolute_path() {
        assert!(file_config("/etc/spur/topology.yaml")
            .check_file_settings()
            .is_ok());
        assert!(TopologyConfig::default().check_file_settings().is_ok());
        let relative = file_config("topology.yaml").check_file_settings();
        assert!(relative.unwrap_err().to_string().contains("absolute"));
        for legacy in [
            TopologyConfig {
                plugin: "tree".into(),
                ..file_config("/t.yaml")
            },
            TopologyConfig {
                block_size: Some(4),
                ..file_config("/t.yaml")
            },
            TopologyConfig {
                switches: vec![SwitchConfig {
                    name: "s".into(),
                    nodes: Some("n0".into()),
                    switches: None,
                }],
                ..file_config("/t.yaml")
            },
        ] {
            let error = legacy.check_file_settings().unwrap_err().to_string();
            assert!(error.contains("cannot be combined"), "{error}");
        }
    }

    #[test]
    fn topology_param_accepts_only_topo_optional() {
        let with = |params: &[&str]| TopologyConfig {
            topology_param: params.iter().map(|p| p.to_string()).collect(),
            ..Default::default()
        };
        assert!(with(&["TopoOptional"]).check_file_settings().is_ok());
        assert!(with(&["topooptional"]).topo_optional());
        assert!(!with(&[]).topo_optional());
        let error = with(&["Dragonfly"])
            .check_file_settings()
            .unwrap_err()
            .to_string();
        assert!(error.contains("only TopoOptional"), "{error}");
    }

    #[test]
    fn loaded_file_drives_the_topology_set() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("topology.yaml");
        std::fs::write(
            &path,
            "- topology: a\n  flat: true\n- topology: b\n  cluster_default: true\n  block:\n    blocks:\n      - block: b1\n        nodes: n[0-1]\n",
        )
        .unwrap();
        let mut config = file_config(path.to_str().unwrap());
        config.load_file().unwrap();
        let view = crate::fabric::FabricView {
            notices: vec![],
            namespace: "test".into(),
            unresolved: vec![],
            blocks: vec![],
        };
        let set = config.build_set(&[], &view);
        assert!(!set.topo_optional());
        let default = set.cluster_default();
        assert_eq!(default.name, "b");
        assert!(default.enforced);
        assert!(matches!(default.topology, Topology::Block(_)));

        std::fs::write(&path, "- topology: a\n  ring: {}\n").unwrap();
        let error = config.load_file().unwrap_err();
        assert!(error.starts_with("topology.file:"), "{error}");
    }

    #[test]
    fn legacy_sections_build_unenforced_topologies() {
        let view = crate::fabric::FabricView {
            notices: vec![],
            namespace: "test".into(),
            unresolved: vec![],
            blocks: vec![],
        };
        let set = TopologyConfig {
            plugin: "block".into(),
            block_size: Some(2),
            ..Default::default()
        }
        .build_set(&[], &view);
        assert!(!set.cluster_default().enforced);
    }
}

#[cfg(test)]
mod discovery_tests {
    use super::*;
    use crate::fabric::{
        FabricBlock, FabricBlockKey, FabricDeviceKey, FabricMember, FabricView,
        UnresolvedFabricDevice,
    };

    fn view() -> FabricView {
        FabricView {
            notices: Vec::new(),
            namespace: "test".into(),
            unresolved: vec![],
            blocks: [("rack-a", "7", ["n0", "n2"]), ("rack-b", "7", ["n1", "n3"])]
                .into_iter()
                .map(|(physical, fabric, nodes)| FabricBlock {
                    key: FabricBlockKey {
                        namespace: "test".into(),
                        physical_domain: physical.into(),
                        fabric_domain: fabric.into(),
                    },
                    members: nodes
                        .into_iter()
                        .map(|node| FabricMember {
                            device: FabricDeviceKey::gpu(node, 42),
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
        }
    }

    #[test]
    fn native_and_declared_membership_use_existing_block_and_tree_models() {
        for plugin in ["block", "tree"] {
            let config = TopologyConfig {
                plugin: plugin.into(),
                block_size: Some(4),
                ..Default::default()
            };
            for declared in [false, true] {
                let mut view = view();
                if declared {
                    for block in &mut view.blocks {
                        block.file_revision = Some("revision".into());
                    }
                }
                let tree = config.build(&[], &view).unwrap();
                assert_eq!(tree.switches.len(), 2);
                assert_eq!(tree.node_switch["n0"], tree.node_switch["n2"]);
                assert_ne!(tree.node_switch["n0"], tree.node_switch["n1"]);
                assert_eq!(tree.distance("n0", "n2"), 0);
                assert_eq!(tree.distance("n0", "n1"), u32::MAX);
                assert_eq!(
                    tree.select_local_nodes(&["n0", "n1", "n2", "n3"], 2),
                    ["n0", "n2"]
                );
                assert!(tree.switches.values().all(|switch| switch.parent.is_none()));
            }
        }
    }

    #[test]
    fn split_incomplete_and_invalid_nodes_have_no_inferred_leaf() {
        let mut view = view();
        let member = view.blocks[0].members[0].clone();
        view.blocks[1].members.push(member);
        let tree = TopologyTree::from_fabric(&view);
        assert!(!tree.node_switch.contains_key("n0"));
        assert_eq!(tree.node_switch.len(), 3);

        view.unresolved.push(UnresolvedFabricDevice {
            device: FabricDeviceKey::gpu("n2", 43),
            issue: "missing_observation".into(),
        });
        view.blocks[1].issues.push("stale_node".into());
        assert!(TopologyTree::from_fabric(&view).switches.is_empty());
        let config = TopologyConfig {
            plugin: "block".into(),
            ..Default::default()
        };
        assert!(config.build(&[], &view).unwrap().switches.is_empty());
    }

    #[test]
    fn legacy_tree_with_fabric_membership_stays_tree() {
        let config = TopologyConfig {
            plugin: "tree".into(),
            ..Default::default()
        };
        let set = config.build_set(&[], &view());
        let topology = &set.cluster_default().topology;
        assert!(matches!(topology, Topology::Tree(_)));
        assert_eq!(
            topology.locality().expect("fabric locality").node_switch,
            config.build(&[], &view()).expect("fabric tree").node_switch
        );
    }

    #[test]
    fn unreadable_fabric_evidence_keeps_an_empty_locality() {
        let config = TopologyConfig {
            plugin: "block".into(),
            ..Default::default()
        };
        let mut view = view();
        view.blocks.clear();
        view.unresolved.push(UnresolvedFabricDevice {
            device: FabricDeviceKey::gpu("n0", 42),
            issue: "missing_domain".into(),
        });
        let nodes = [crate::node::Node::new("n0".into(), Default::default())];
        let set = config.build_set(&nodes, &view);
        let locality = set
            .cluster_default()
            .topology
            .locality()
            .expect("configured block topology keeps a locality");
        assert!(locality.node_switch.is_empty());
    }

    fn discovered_config(block: &str) -> (tempfile::TempDir, TopologyConfig) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("topology.yaml");
        std::fs::write(
            &path,
            format!("- topology: fabric\n  block:\n    source: discovered\n{block}"),
        )
        .unwrap();
        let mut config = TopologyConfig {
            file: Some(path),
            ..Default::default()
        };
        config.load_file().unwrap();
        (dir, config)
    }

    fn blocks_of(set: &TopologySet) -> &BlockTopology {
        match &set.cluster_default().topology {
            Topology::Block(block) => block,
            other => panic!("expected a block topology, got {other:?}"),
        }
    }

    #[test]
    fn only_discovered_and_legacy_topologies_read_live_state() {
        let (_dir, discovered) = discovered_config("");
        assert!(discovered.reads_fabric() && !discovered.reads_nodes());

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("topology.conf");
        std::fs::write(&path, "BlockName=b0 Nodes=n[0-1]\n").unwrap();
        let mut declared = TopologyConfig {
            file: Some(path),
            ..Default::default()
        };
        declared.load_file().unwrap();
        assert!(!declared.reads_fabric() && !declared.reads_nodes());

        let legacy = |plugin: &str| TopologyConfig {
            plugin: plugin.into(),
            ..Default::default()
        };
        assert!(legacy("block").reads_fabric() && legacy("block").reads_nodes());
        assert!(legacy("tree").reads_fabric() && !legacy("tree").reads_nodes());
        let declared_tree = TopologyConfig {
            switches: vec![SwitchConfig {
                name: "leaf".into(),
                nodes: Some("n[0-1]".into()),
                switches: None,
            }],
            ..legacy("tree")
        };
        assert!(!declared_tree.reads_fabric() && !declared_tree.reads_nodes());
        assert!(!legacy("none").reads_fabric() && !legacy("none").reads_nodes());
    }

    #[test]
    fn discovered_block_entry_tracks_fabric_view() {
        let (_dir, config) = discovered_config("");
        let set = config.build_set(&[], &view());
        assert!(set.cluster_default().enforced);
        let blocks = blocks_of(&set);
        assert_eq!(blocks.order.len(), 2);
        assert_eq!(blocks.block_sizes, [2, 4]);
        assert_eq!(blocks.tree.node_switch["n0"], blocks.tree.node_switch["n2"]);
        assert_ne!(blocks.tree.node_switch["n0"], blocks.tree.node_switch["n1"]);

        let mut empty = view();
        empty.blocks.clear();
        let set = config.build_set(&[], &empty);
        assert!(blocks_of(&set).tree.switches.is_empty());
        assert!(blocks_of(&set).order.is_empty());
    }

    #[test]
    fn discovered_blocks_below_the_base_size_are_unused() {
        let (_dir, config) = discovered_config("    block_sizes: [3]\n");
        let set = config.build_set(&[], &view());
        let blocks = blocks_of(&set);
        assert_eq!(blocks.block_sizes, [3]);
        assert!(blocks.order.is_empty());
        assert!(blocks.tree.node_switch.is_empty());
    }

    #[test]
    fn only_readable_fabric_evidence_replaces_sized_blocks() {
        let config = TopologyConfig {
            plugin: "block".into(),
            ..Default::default()
        };
        let nodes = [crate::node::Node::new("n0".into(), Default::default())];
        let mut view = view();
        view.blocks.clear();
        view.unresolved.push(UnresolvedFabricDevice {
            device: FabricDeviceKey::gpu("n0", 42),
            issue: "missing_domain".into(),
        });
        assert!(config.build(&nodes, &view).unwrap().node_switch.is_empty());
        view.unresolved[0].issue = "unavailable_observation".into();
        assert_eq!(config.build(&nodes, &view).unwrap().node_switch.len(), 1);
        view.unresolved.clear();
        assert_eq!(config.build(&nodes, &view).unwrap().node_switch.len(), 1);
        let file_config = TopologyConfig {
            external: Some(ExternalFabricConfig {
                block_file: Some("/etc/spur/topology.conf".into()),
                ..Default::default()
            }),
            ..config
        };
        assert!(file_config
            .build(&nodes, &view)
            .unwrap()
            .node_switch
            .is_empty());
    }

    #[test]
    fn explicit_switch_hierarchy_and_disabled_plugin_keep_their_meaning() {
        let config = TopologyConfig {
            plugin: "tree".into(),
            switches: vec![SwitchConfig {
                name: "leaf".into(),
                nodes: Some("n[0-3]".into()),
                switches: None,
            }],
            ..Default::default()
        };
        assert_eq!(config.build(&[], &view()).unwrap().switches.len(), 1);
        assert!(TopologyConfig::default().build(&[], &view()).is_none());
    }

    #[test]
    fn legacy_sized_blocks_are_independent_of_inventory_order() {
        let config = TopologyConfig {
            plugin: "block".into(),
            block_size: Some(2),
            ..Default::default()
        };
        let mut view = view();
        view.blocks.clear();
        let mut nodes: Vec<_> = ["n3", "n0", "n2", "n1"]
            .into_iter()
            .map(|name| crate::node::Node::new(name.into(), Default::default()))
            .collect();
        let first = config.build(&nodes, &view).unwrap();
        assert_eq!(first.node_switch["n0"], first.node_switch["n1"]);
        assert_ne!(first.node_switch["n0"], first.node_switch["n2"]);
        nodes.reverse();
        assert_eq!(
            first.node_switch,
            config.build(&nodes, &view).unwrap().node_switch
        );
    }

    #[test]
    fn unknown_nodes_do_not_form_a_fake_locality_group() {
        let tree = TopologyTree::from_fabric(&view());
        assert_eq!(
            tree.select_local_nodes(&["u0", "u1", "u2", "n0", "n2"], 2),
            ["n0", "n2"]
        );
        assert_eq!(
            tree.select_local_nodes(&["u0", "u1", "u2"], 2),
            ["u0", "u1"]
        );
        assert_eq!(
            tree.select_local_nodes(&["n0", "u0", "u1"], 2),
            ["n0", "u0"]
        );
    }
}

#[cfg(test)]
mod cycle_tests {
    use super::*;

    fn switch(name: &str, nodes: Option<&str>, switches: Option<&str>) -> SwitchConfig {
        SwitchConfig {
            name: name.into(),
            nodes: nodes.map(Into::into),
            switches: switches.map(Into::into),
        }
    }

    fn leaves() -> Vec<SwitchConfig> {
        vec![
            switch("leaf0", Some("node[1-2]"), None),
            switch("leaf1", Some("node[3-4]"), None),
        ]
    }

    fn two_switch_cycle() -> Vec<SwitchConfig> {
        let mut config = leaves();
        config.push(switch("a", None, Some("leaf0,b")));
        config.push(switch("b", None, Some("leaf1,a")));
        config
    }

    fn self_listed_switch() -> Vec<SwitchConfig> {
        let mut config = leaves();
        config.push(switch("s", None, Some("leaf0,leaf1,s")));
        config
    }

    fn assert_selects_three_distinct(tree: &TopologyTree) {
        let candidates = ["node1", "node2", "node3", "node4"];
        let selected = tree.select_local_nodes(&candidates, 3);
        let distinct: BTreeSet<_> = selected.iter().collect();
        assert_eq!(selected.len(), 3);
        assert_eq!(distinct.len(), 3);
        assert!(selected.iter().all(|node| candidates.contains(node)));
    }

    #[test]
    fn select_local_nodes_terminates_on_a_switch_cycle() {
        assert_selects_three_distinct(&TopologyTree::from_switches(&two_switch_cycle()));
    }

    #[test]
    fn select_local_nodes_terminates_on_a_self_listed_switch() {
        assert_selects_three_distinct(&TopologyTree::from_switches(&self_listed_switch()));
    }

    fn tree_config(switches: Vec<SwitchConfig>) -> TopologyConfig {
        TopologyConfig {
            plugin: "tree".into(),
            switches,
            ..Default::default()
        }
    }

    fn cycle_error(path: &str) -> crate::config::ConfigError {
        crate::config::ConfigError::InvalidValue {
            field: "topology.switches".into(),
            value: format!("switch hierarchy has a cycle: {path}"),
        }
    }

    fn rejection(config: TopologyConfig) -> String {
        config
            .check_switch_hierarchy()
            .expect_err("cycle must be rejected")
            .to_string()
    }

    #[test]
    fn cyclic_switch_hierarchy_is_rejected() {
        assert_eq!(
            rejection(tree_config(two_switch_cycle())),
            cycle_error("a -> b -> a").to_string()
        );
    }

    #[test]
    fn self_listed_switch_is_rejected() {
        assert_eq!(
            rejection(tree_config(self_listed_switch())),
            cycle_error("s -> s").to_string()
        );
    }

    #[test]
    fn deep_switch_chain_is_checked_without_exhausting_the_stack() {
        let depth = 20_000;
        let mut switches: Vec<_> = (0..depth)
            .map(|i| {
                let child = format!("s{}", i + 1);
                switch(&format!("s{i}"), None, Some(&child))
            })
            .collect();
        switches.push(switch(&format!("s{depth}"), Some("node1"), None));
        let levels = TopologyTree::from_switches(&switches).slurm_levels();
        assert_eq!(levels["s0"], depth as u32);
        assert_eq!(levels[&format!("s{depth}")], 0);
        assert!(tree_config(switches).check_switch_hierarchy().is_ok());
    }

    #[test]
    fn cycle_reached_through_a_root_reports_only_the_cycle() {
        let mut config = two_switch_cycle();
        config.insert(0, switch("x", None, Some("a")));
        assert_eq!(
            rejection(tree_config(config)),
            cycle_error("a -> b -> a").to_string()
        );
    }

    #[test]
    fn acyclic_hierarchies_are_accepted() {
        let mut multi_parent = vec![
            switch("s0", Some("node[1-2]"), None),
            switch("s1", Some("node[3-4]"), None),
        ];
        multi_parent.push(switch("s4", None, Some("s0,s1")));
        multi_parent.push(switch("s5", None, Some("s0,s1")));
        let mut unknown_child = leaves();
        unknown_child.push(switch("top", None, Some("leaf0,leaf1,missing")));
        let mut fabric = leaves();
        fabric.push(switch("fabric", None, Some("leaf0,leaf1")));
        for switches in [fabric, multi_parent, unknown_child, Vec::new()] {
            let names: Vec<_> = switches.iter().map(|s| s.name.clone()).collect();
            assert!(
                tree_config(switches).check_switch_hierarchy().is_ok(),
                "{names:?}"
            );
        }
    }

    #[test]
    fn from_switches_terminates_when_a_root_reaches_a_cycle() {
        let mut config = two_switch_cycle();
        config.push(switch("r", None, Some("a")));
        let tree = TopologyTree::from_switches(&config);
        let depth = |name: &str| tree.switches[name].depth;
        assert_eq!(
            [
                depth("r"),
                depth("a"),
                depth("leaf0"),
                depth("b"),
                depth("leaf1")
            ],
            [0, 1, 2, 2, 3]
        );
    }
}
