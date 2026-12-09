// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Slurm `topology.yaml` and `topology.conf` parsing into named topologies.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::{
    BlockTopology, DeclaredSwitch, NamedTopology, Topology, TopologyTree, DEFAULT_TOPOLOGY,
};

pub const MAX_TOPOLOGY_FILE_BYTES: usize = 1024 * 1024;
/// Node and child switch names one topology may list.
const MAX_TOPOLOGY_NAMES: usize = 65_536;
/// Names the whole file may list, so a small file cannot expand without bound.
const MAX_FILE_NAMES: usize = 262_144;
const MAX_NODE_NAME_BYTES: usize = 255;
/// Slurm rejects longer switch names.
const MAX_SWITCH_NAME_BYTES: usize = 64;

/// A parsed topology file.
#[derive(Debug, Clone)]
pub struct TopologyFile {
    /// Digest of the parsed content: comments, whitespace and hostlist
    /// spelling do not change it.
    pub revision: String,
    pub topologies: Vec<NamedTopology>,
    /// Slurm settings that are accepted but have no effect in Spur.
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct TopologyFileError(String);

impl TopologyFileError {
    fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl TopologyFile {
    /// Read a topology file. `.yaml` and `.yml` files use the topology.yaml
    /// schema; anything else is read as topology.conf.
    pub fn read(path: &Path) -> Result<Self, TopologyFileError> {
        let text = read_bounded(path)?;
        let is_yaml = path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| matches!(ext, "yaml" | "yml"));
        if is_yaml {
            Self::parse_yaml(&text)
        } else {
            Self::parse_conf(&text)
        }
    }

    pub fn parse_yaml(text: &str) -> Result<Self, TopologyFileError> {
        check_size(text)?;
        let raw: Vec<RawTopology> = serde_saphyr::from_str(text)
            .map_err(|e| TopologyFileError::new(format!("invalid topology.yaml: {e}")))?;
        let mut warnings = Vec::new();
        let specs = raw
            .into_iter()
            .map(|raw| raw.into_spec(&mut warnings))
            .collect::<Result<Vec<_>, _>>()?;
        build(specs, warnings)
    }

    pub fn parse_conf(text: &str) -> Result<Self, TopologyFileError> {
        check_size(text)?;
        build(vec![parse_conf_records(text)?], Vec::new())
    }
}

fn check_size(text: &str) -> Result<(), TopologyFileError> {
    if text.len() > MAX_TOPOLOGY_FILE_BYTES {
        return Err(TopologyFileError::new("topology file exceeds 1 MiB"));
    }
    Ok(())
}

fn read_bounded(path: &Path) -> Result<String, TopologyFileError> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NONBLOCK)
        .open(path)
        .map_err(|e| TopologyFileError::new(format!("cannot open {}: {e}", path.display())))?;
    let is_file = file
        .metadata()
        .map_err(|e| TopologyFileError::new(e.to_string()))?
        .is_file();
    if !is_file {
        return Err(TopologyFileError::new(
            "topology file must be a regular file",
        ));
    }
    let mut text = String::new();
    file.take(MAX_TOPOLOGY_FILE_BYTES as u64 + 1)
        .read_to_string(&mut text)
        .map_err(|e| TopologyFileError::new(format!("cannot read {}: {e}", path.display())))?;
    Ok(text)
}

struct TopologySpec {
    name: String,
    cluster_default: bool,
    kind: KindSpec,
}

enum KindSpec {
    Tree(Vec<SwitchSpec>),
    Block {
        sizes: Option<Vec<usize>>,
        blocks: Vec<BlockSpec>,
    },
    DiscoveredBlocks {
        sizes: Option<Vec<usize>>,
    },
    Flat,
}

struct SwitchSpec {
    name: String,
    nodes: Option<String>,
    children: Option<String>,
    link_speed: Option<u32>,
}

struct BlockSpec {
    name: String,
    nodes: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTopology {
    topology: String,
    #[serde(default)]
    cluster_default: bool,
    #[serde(default)]
    enable_one_node_select: Option<bool>,
    #[serde(default)]
    tree: Option<RawTree>,
    #[serde(default)]
    block: Option<RawBlock>,
    #[serde(default)]
    flat: Option<RawFlat>,
    #[serde(default)]
    ring: Option<serde::de::IgnoredAny>,
    #[serde(default)]
    torus3d: Option<serde::de::IgnoredAny>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RawFlat {
    Enabled(bool),
    Options(RawFlatOptions),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawFlatOptions {
    #[serde(default)]
    alpha_step_rank: Option<bool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTree {
    switches: Vec<RawSwitch>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSwitch {
    switch: String,
    #[serde(default)]
    children: Option<NameList>,
    #[serde(default)]
    nodes: Option<NameList>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawBlock {
    #[serde(default)]
    block_sizes: Option<Vec<usize>>,
    #[serde(default)]
    blocks: Option<Vec<RawBlockEntry>>,
    /// Spur extension: `discovered` takes the blocks from observed fabric
    /// membership instead of a `blocks` list.
    #[serde(default)]
    source: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawBlockEntry {
    block: String,
    nodes: NameList,
}

/// A hostlist expression, or a YAML list of them.
#[derive(Deserialize)]
#[serde(untagged)]
enum NameList {
    One(String),
    Many(Vec<String>),
}

impl NameList {
    fn into_expression(self) -> String {
        match self {
            Self::One(expression) => expression,
            Self::Many(items) => items.join(","),
        }
    }
}

impl RawTopology {
    fn into_spec(self, warnings: &mut Vec<String>) -> Result<TopologySpec, TopologyFileError> {
        let name = self.topology;
        let context =
            |message: &str| TopologyFileError::new(format!("topology {name:?}: {message}"));
        if self.ring.is_some() {
            return Err(context("ring topologies are not supported"));
        }
        if self.torus3d.is_some() {
            return Err(context("torus3d topologies are not supported"));
        }
        if self.enable_one_node_select.is_some() {
            warnings.push(format!(
                "topology {name:?}: enable_one_node_select has no effect in Spur"
            ));
        }
        let flat = match self.flat {
            None | Some(RawFlat::Enabled(false)) => false,
            Some(RawFlat::Enabled(true)) => true,
            Some(RawFlat::Options(options)) => {
                if options.alpha_step_rank.is_some() {
                    warnings.push(format!(
                        "topology {name:?}: alpha_step_rank has no effect in Spur"
                    ));
                }
                true
            }
        };
        let kind = match (self.tree, self.block, flat) {
            (Some(tree), None, false) => KindSpec::Tree(
                tree.switches
                    .into_iter()
                    .map(|sw| SwitchSpec {
                        name: sw.switch,
                        nodes: sw.nodes.map(NameList::into_expression),
                        children: sw.children.map(NameList::into_expression),
                        link_speed: None,
                    })
                    .collect(),
            ),
            (None, Some(block), false) => match (block.source.as_deref(), block.blocks) {
                (Some("discovered"), None) => KindSpec::DiscoveredBlocks {
                    sizes: block.block_sizes,
                },
                (Some("discovered"), Some(_)) => {
                    return Err(context("a discovered block topology cannot list blocks"));
                }
                (Some(other), _) => {
                    return Err(context(&format!(
                        "unknown block source {other:?}; only \"discovered\" is supported"
                    )));
                }
                (None, blocks) => KindSpec::Block {
                    sizes: block.block_sizes,
                    blocks: blocks
                        .unwrap_or_default()
                        .into_iter()
                        .map(|b| BlockSpec {
                            name: b.block,
                            nodes: b.nodes.into_expression(),
                        })
                        .collect(),
                },
            },
            (None, None, true) => KindSpec::Flat,
            (None, None, false) => {
                return Err(context("must define one of tree, block or flat"));
            }
            _ => return Err(context("defines more than one of tree, block and flat")),
        };
        Ok(TopologySpec {
            name,
            cluster_default: self.cluster_default,
            kind,
        })
    }
}

fn parse_conf_records(text: &str) -> Result<TopologySpec, TopologyFileError> {
    let mut switches = Vec::new();
    let mut blocks = Vec::new();
    let mut sizes = None;
    let mut continued = String::new();
    let mut continuing = false;
    let mut start_line = 0;
    for (index, raw) in text.lines().enumerate() {
        let line = raw.split('#').next().unwrap_or("").trim_end();
        if !continuing {
            start_line = index + 1;
        }
        // As Slurm's `_strip_continuation`: the next line joins right where
        // the backslash was, so a hostlist can be split across lines.
        if let Some(prefix) = line.strip_suffix('\\') {
            continued.push_str(prefix);
            continuing = true;
            continue;
        }
        continuing = false;
        continued.push_str(line);
        let record = std::mem::take(&mut continued);
        if record.trim().is_empty() {
            continue;
        }
        let fail = |why: &str| TopologyFileError::new(format!("line {start_line}: {why}"));
        let mut fields: Vec<(String, String)> = Vec::new();
        for token in record.split_whitespace() {
            let (key, value) = token
                .split_once('=')
                .ok_or_else(|| fail("expected Key=Value"))?;
            if value.is_empty() {
                return Err(fail(&format!("{key} has an empty value")));
            }
            let key = key.to_ascii_lowercase();
            if fields.iter().any(|(k, _)| *k == key) {
                return Err(fail(&format!("duplicate {key}")));
            }
            fields.push((key, value.to_string()));
        }
        let take = |fields: &mut Vec<(String, String)>, key: &str| {
            fields
                .iter()
                .position(|(k, _)| k == key)
                .map(|pos| fields.remove(pos).1)
        };
        let leading = fields[0].0.clone();
        match leading.as_str() {
            "switchname" => {
                let name = take(&mut fields, "switchname").unwrap_or_default();
                let nodes = take(&mut fields, "nodes");
                let children = take(&mut fields, "switches");
                let link_speed = take(&mut fields, "linkspeed")
                    .map(|speed| {
                        speed
                            .parse::<u32>()
                            .map_err(|_| fail(&format!("LinkSpeed {speed:?} is not a number")))
                    })
                    .transpose()?;
                reject_leftover(&fields, &fail)?;
                switches.push(SwitchSpec {
                    name,
                    nodes,
                    children,
                    link_speed,
                });
            }
            "blockname" => {
                let name = take(&mut fields, "blockname").unwrap_or_default();
                let nodes = take(&mut fields, "nodes").ok_or_else(|| fail("Nodes is required"))?;
                reject_leftover(&fields, &fail)?;
                blocks.push(BlockSpec { name, nodes });
            }
            "blocksizes" => {
                let value = take(&mut fields, "blocksizes").unwrap_or_default();
                reject_leftover(&fields, &fail)?;
                if sizes.is_some() {
                    return Err(fail("BlockSizes is set more than once"));
                }
                let parsed = value
                    .split(',')
                    .map(|size| size.trim().parse::<usize>())
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|_| fail("BlockSizes must be a comma-separated list of counts"))?;
                sizes = Some(parsed);
            }
            "ringname" => return Err(fail("ring topologies are not supported")),
            other => {
                return Err(fail(&format!(
                    "unsupported field {other}; expected SwitchName, BlockName or BlockSizes"
                )))
            }
        }
    }
    if continuing {
        return Err(TopologyFileError::new(
            "topology.conf ends in an unfinished continuation",
        ));
    }
    let kind = match (switches.is_empty(), blocks.is_empty()) {
        (false, true) if sizes.is_none() => KindSpec::Tree(switches),
        (false, true) => {
            return Err(TopologyFileError::new(
                "BlockSizes applies only to block topologies",
            ))
        }
        (true, false) => KindSpec::Block { sizes, blocks },
        (false, false) => {
            return Err(TopologyFileError::new(
                "topology.conf mixes SwitchName and BlockName records",
            ))
        }
        (true, true) => {
            return Err(TopologyFileError::new(
                "topology.conf defines no switches or blocks",
            ))
        }
    };
    Ok(TopologySpec {
        name: DEFAULT_TOPOLOGY.into(),
        cluster_default: true,
        kind,
    })
}

fn reject_leftover(
    fields: &[(String, String)],
    fail: &impl Fn(&str) -> TopologyFileError,
) -> Result<(), TopologyFileError> {
    match fields.first() {
        Some((key, _)) => Err(fail(&format!("unsupported field {key}"))),
        None => Ok(()),
    }
}

fn build(
    specs: Vec<TopologySpec>,
    mut warnings: Vec<String>,
) -> Result<TopologyFile, TopologyFileError> {
    if specs.is_empty() {
        return Err(TopologyFileError::new(
            "topology file defines no topologies",
        ));
    }
    let mut digest = Sha256::new();
    digest.update(b"spur-topology-file-v1\0");
    let mut names = HashSet::new();
    let mut budget = NodeBudget::default();
    let mut default_name: Option<&str> = None;
    for spec in &specs {
        check_name(&spec.name, usize::MAX).map_err(|why| {
            TopologyFileError::new(format!("topology name {:?}: {why}", spec.name))
        })?;
        if !names.insert(spec.name.as_str()) {
            return Err(TopologyFileError::new(format!(
                "duplicate topology name {:?}",
                spec.name
            )));
        }
        if spec.cluster_default {
            match default_name {
                None => default_name = Some(&spec.name),
                Some(first) => warnings.push(format!(
                    "topology {:?} also sets cluster_default; {first:?} stays the default",
                    spec.name
                )),
            }
        }
    }
    let mut topologies = Vec::with_capacity(specs.len());
    for spec in specs {
        budget.start_topology();
        let context = |message: String| {
            TopologyFileError::new(format!("topology {:?}: {message}", spec.name))
        };
        digest.update(spec.name.as_bytes());
        digest.update([0, u8::from(spec.cluster_default)]);
        let topology = match &spec.kind {
            KindSpec::Tree(switches) => {
                Topology::Tree(build_tree(switches, &mut budget, &mut digest).map_err(context)?)
            }
            KindSpec::Block { sizes, blocks } => Topology::Block(
                build_blocks(sizes.as_deref(), blocks, &mut budget, &mut digest)
                    .map_err(context)?,
            ),
            KindSpec::DiscoveredBlocks { sizes } => {
                Topology::Block(discovered_blocks(sizes.as_deref(), &mut digest).map_err(context)?)
            }
            KindSpec::Flat => {
                digest.update(b"flat\0");
                Topology::Flat
            }
        };
        topologies.push(NamedTopology {
            name: spec.name,
            cluster_default: spec.cluster_default,
            topology,
            enforced: true,
        });
    }
    Ok(TopologyFile {
        revision: hex(digest.finalize().as_slice()),
        topologies,
        warnings,
    })
}

#[derive(Default)]
struct NodeBudget {
    topology: usize,
    file: usize,
}

impl NodeBudget {
    fn start_topology(&mut self) {
        self.topology = 0;
    }

    fn expand(&mut self, expression: &str) -> Result<Vec<String>, String> {
        let topology_left = MAX_TOPOLOGY_NAMES.saturating_sub(self.topology);
        let file_left = MAX_FILE_NAMES.saturating_sub(self.file);
        let remaining = topology_left.min(file_left);
        let over = || {
            if topology_left <= file_left {
                format!("more than {MAX_TOPOLOGY_NAMES} names in this topology")
            } else {
                format!("more than {MAX_FILE_NAMES} names in the topology file")
            }
        };
        let names =
            match crate::hostlist::expand_bounded(expression, remaining, MAX_NODE_NAME_BYTES) {
                Ok(names) => names,
                Err(crate::hostlist::HostlistError::TooLarge { .. }) => return Err(over()),
                Err(e) => return Err(e.to_string()),
            };
        if names.is_empty() {
            return Err(format!("{expression:?} names no nodes"));
        }
        if names.len() > remaining {
            return Err(over());
        }
        self.topology += names.len();
        self.file += names.len();
        for name in &names {
            check_name(name, MAX_NODE_NAME_BYTES).map_err(|why| format!("{name:?}: {why}"))?;
        }
        Ok(names)
    }
}

fn check_name(name: &str, max_bytes: usize) -> Result<(), &'static str> {
    if name.is_empty() {
        return Err("empty name");
    }
    if name.len() > max_bytes {
        return Err("name too long");
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
    {
        return Err("names may contain only letters, digits, '_', '.' and '-'");
    }
    Ok(())
}

fn build_tree(
    specs: &[SwitchSpec],
    budget: &mut NodeBudget,
    digest: &mut Sha256,
) -> Result<TopologyTree, String> {
    if specs.is_empty() {
        return Err("a tree needs at least one switch".into());
    }
    digest.update(b"tree\0");
    let mut declared: Vec<DeclaredSwitch> = Vec::with_capacity(specs.len());
    let mut owner: HashMap<String, String> = HashMap::new();
    for spec in specs {
        check_name(&spec.name, MAX_SWITCH_NAME_BYTES)
            .map_err(|why| format!("switch {:?}: {why}", spec.name))?;
        if declared.iter().any(|sw| sw.name == spec.name) {
            return Err(format!("duplicate switch name {:?}", spec.name));
        }
        let mut nodes = match &spec.nodes {
            Some(expression) => budget
                .expand(expression)
                .map_err(|why| format!("switch {:?}: {why}", spec.name))?,
            None => Vec::new(),
        };
        let children = match &spec.children {
            Some(expression) => budget
                .expand(expression)
                .map_err(|why| format!("switch {:?}: {why}", spec.name))?,
            None => Vec::new(),
        };
        if nodes.is_empty() && children.is_empty() {
            return Err(format!(
                "switch {:?} lists neither nodes nor child switches",
                spec.name
            ));
        }
        for node in &nodes {
            if let Some(previous) = owner.insert(node.clone(), spec.name.clone()) {
                return Err(format!(
                    "node {node:?} is on both switch {previous:?} and switch {:?}",
                    spec.name
                ));
            }
        }
        nodes.sort();
        let mut sorted_children = children.clone();
        sorted_children.sort();
        digest.update(spec.name.as_bytes());
        digest.update([0]);
        for name in nodes.iter().chain([&String::new()]).chain(&sorted_children) {
            digest.update(name.as_bytes());
            digest.update([0]);
        }
        digest.update([1]);
        declared.push(DeclaredSwitch {
            name: spec.name.clone(),
            nodes,
            children,
            link_speed: spec.link_speed,
        });
    }
    let known: HashSet<&str> = declared.iter().map(|sw| sw.name.as_str()).collect();
    for sw in &declared {
        if let Some(missing) = sw.children.iter().find(|c| !known.contains(c.as_str())) {
            return Err(format!(
                "switch {:?} lists unknown child switch {missing:?}",
                sw.name
            ));
        }
    }
    if let Some(cycle) = find_cycle(&declared) {
        return Err(format!(
            "switch hierarchy has a cycle: {}",
            cycle.join(" -> ")
        ));
    }
    Ok(TopologyTree::from_declared(declared))
}

/// The first cycle of child links, as the switches along it.
fn find_cycle(declared: &[DeclaredSwitch]) -> Option<Vec<String>> {
    let children: HashMap<&str, Vec<&str>> = declared
        .iter()
        .map(|sw| {
            (
                sw.name.as_str(),
                sw.children.iter().map(String::as_str).collect(),
            )
        })
        .collect();
    let mut done = BTreeSet::new();
    declared.iter().find_map(|sw| {
        super::find_cycle(&sw.name, &children, &mut done)
            .map(|cycle| cycle.into_iter().map(str::to_string).collect())
    })
}

fn build_blocks(
    sizes: Option<&[usize]>,
    specs: &[BlockSpec],
    budget: &mut NodeBudget,
    digest: &mut Sha256,
) -> Result<BlockTopology, String> {
    if specs.is_empty() {
        return Err("a block topology needs at least one block".into());
    }
    digest.update(b"block\0");
    let mut declared: Vec<DeclaredSwitch> = Vec::with_capacity(specs.len());
    let mut owner: HashMap<String, String> = HashMap::new();
    for spec in specs {
        check_name(&spec.name, MAX_NODE_NAME_BYTES)
            .map_err(|why| format!("block {:?}: {why}", spec.name))?;
        if declared.iter().any(|b| b.name == spec.name) {
            return Err(format!("duplicate block name {:?}", spec.name));
        }
        let mut nodes = budget
            .expand(&spec.nodes)
            .map_err(|why| format!("block {:?}: {why}", spec.name))?;
        for node in &nodes {
            if let Some(previous) = owner.insert(node.clone(), spec.name.clone()) {
                return Err(format!(
                    "node {node:?} is in both block {previous:?} and block {:?}",
                    spec.name
                ));
            }
        }
        nodes.sort();
        declared.push(DeclaredSwitch {
            name: spec.name.clone(),
            nodes,
            children: Vec::new(),
            link_speed: None,
        });
    }
    let smallest = declared.iter().map(|b| b.nodes.len()).min().unwrap_or(1);
    let total: usize = declared.iter().map(|b| b.nodes.len()).sum();
    let block_sizes = match sizes {
        Some(sizes) => {
            check_block_sizes(sizes)?;
            if let Some(short) = declared.iter().find(|b| b.nodes.len() < sizes[0]) {
                return Err(format!(
                    "block {:?} has {} nodes, fewer than the base block size {}",
                    short.name,
                    short.nodes.len(),
                    sizes[0]
                ));
            }
            sizes.to_vec()
        }
        None => default_block_sizes(smallest, total),
    };
    for size in &block_sizes {
        digest.update(size.to_le_bytes());
    }
    digest.update([0]);
    for block in &declared {
        digest.update(block.name.as_bytes());
        digest.update([0]);
        for node in &block.nodes {
            digest.update(node.as_bytes());
            digest.update([0]);
        }
        digest.update([1]);
    }
    let order = declared.iter().map(|b| b.name.clone()).collect();
    Ok(BlockTopology {
        tree: TopologyTree::from_declared(declared),
        block_sizes,
        order,
        discovered: None,
    })
}

fn discovered_blocks(
    sizes: Option<&[usize]>,
    digest: &mut Sha256,
) -> Result<BlockTopology, String> {
    digest.update(b"discovered\0");
    if let Some(sizes) = sizes {
        check_block_sizes(sizes)?;
        for size in sizes {
            digest.update(size.to_le_bytes());
        }
    }
    digest.update([0]);
    Ok(BlockTopology::discovered(sizes.map(<[usize]>::to_vec)))
}

fn check_block_sizes(sizes: &[usize]) -> Result<(), String> {
    let Some(&base) = sizes.first() else {
        return Err("block_sizes is empty".into());
    };
    if base == 0 {
        return Err("block sizes must be positive".into());
    }
    for pair in sizes.windows(2) {
        let (lower, upper) = (pair[0], pair[1]);
        if upper <= lower || upper % lower != 0 || !(upper / lower).is_power_of_two() {
            return Err(format!(
                "block size {upper} is not a power-of-two multiple of {lower}"
            ));
        }
    }
    Ok(())
}

/// Without `BlockSizes` the smallest block is the base size and every
/// power-of-two aggregation up to the whole topology is a level.
pub(super) fn default_block_sizes(base: usize, total: usize) -> Vec<usize> {
    let base = base.max(1);
    let mut sizes = vec![base];
    let mut size = base;
    while let Some(next) = size.checked_mul(2) {
        if next > total {
            break;
        }
        sizes.push(next);
        size = next;
    }
    sizes
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SLURM_DOC_YAML: &str = "\
---
- topology: topo1
  cluster_default: true
  tree:
    switches:
      - switch: sw_root
        children: s[1-2]
      - switch: s1
        nodes: node[01-02]
      - switch: s2
        nodes: node[03-04]
- topology: topo2
  cluster_default: false
  block:
    block_sizes:
      - 4
      - 16
    blocks:
      - block: b1
        nodes: node[01-04]
      - block: b2
        nodes: node[05-08]
      - block: b3
        nodes: node[09-12]
      - block: b4
        nodes: node[13-16]
- topology: topo3
  cluster_default: false
  flat: true
- topology: topo3a
  cluster_default: false
  flat:
    alpha_step_rank: true
";

    fn error(result: Result<TopologyFile, TopologyFileError>) -> String {
        result.expect_err("parse should fail").to_string()
    }

    fn tree_of(file: &TopologyFile, name: &str) -> TopologyTree {
        match &file
            .topologies
            .iter()
            .find(|t| t.name == name)
            .unwrap()
            .topology
        {
            Topology::Tree(tree) => tree.clone(),
            other => panic!("{name} is not a tree: {other:?}"),
        }
    }

    fn blocks_of(file: &TopologyFile, name: &str) -> BlockTopology {
        match &file
            .topologies
            .iter()
            .find(|t| t.name == name)
            .unwrap()
            .topology
        {
            Topology::Block(block) => block.clone(),
            other => panic!("{name} is not a block topology: {other:?}"),
        }
    }

    #[test]
    fn parses_slurm_doc_yaml_example() {
        let file = TopologyFile::parse_yaml(SLURM_DOC_YAML).expect("valid yaml");
        let names: Vec<_> = file.topologies.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["topo1", "topo2", "topo3", "topo3a"]);
        assert!(file.topologies.iter().all(|t| t.enforced));

        let tree = tree_of(&file, "topo1");
        assert_eq!(tree.node_switch["node01"], "s1");
        assert_eq!(tree.switches["s2"].parent.as_deref(), Some("sw_root"));
        assert_eq!(tree.distance("node01", "node03"), 2);

        let blocks = blocks_of(&file, "topo2");
        assert_eq!(blocks.block_sizes, [4, 16]);
        assert_eq!(blocks.order, ["b1", "b2", "b3", "b4"]);
        assert_eq!(blocks.tree.node_switch["node09"], "b3");

        assert!(matches!(file.topologies[2].topology, Topology::Flat));
        assert!(matches!(file.topologies[3].topology, Topology::Flat));
        assert_eq!(file.warnings.len(), 1, "{:?}", file.warnings);
        assert!(file.warnings[0].contains("alpha_step_rank"));
    }

    #[test]
    fn parses_tree_conf_with_aggregation_switch() {
        let file = TopologyFile::parse_conf(
            "# Switch Configuration\n\
             SwitchName=s0 Nodes=tux[0-3]   LinkSpeed=900\n\
             SwitchName=s1 Nodes=tux[4-7]   LinkSpeed=900\n\
             SwitchName=s4 Switches=s[0-1]  LinkSpeed=1800\n\
             SwitchName=s5 Switches=s[0-1]  LinkSpeed=1800\n",
        )
        .expect("valid conf");
        assert_eq!(file.topologies.len(), 1);
        let topology = &file.topologies[0];
        assert_eq!(topology.name, DEFAULT_TOPOLOGY);
        assert!(topology.cluster_default && topology.enforced);
        let tree = tree_of(&file, DEFAULT_TOPOLOGY);
        // Redundant parents collapse onto the first declared one.
        assert_eq!(tree.switches["s0"].parent.as_deref(), Some("s4"));
        assert_eq!(tree.switches["s1"].parent.as_deref(), Some("s4"));
        assert_eq!(tree.distance("tux0", "tux7"), 2);
        assert_eq!(tree.switches["s0"].link_speed, 900);
        assert_eq!(tree.switches["s4"].link_speed, 1800);
    }

    #[test]
    fn link_speed_defaults_to_one_and_must_be_a_number() {
        let file = TopologyFile::parse_conf("SwitchName=s0 Nodes=tux0\n").expect("valid conf");
        assert_eq!(
            tree_of(&file, DEFAULT_TOPOLOGY).switches["s0"].link_speed,
            1
        );
        let error = TopologyFile::parse_conf("SwitchName=s0 Nodes=tux0 LinkSpeed=fast\n")
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("LinkSpeed \"fast\" is not a number"),
            "{error}"
        );
    }

    #[test]
    fn parses_block_conf_with_block_sizes() {
        let file = TopologyFile::parse_conf(
            "BlockName=block1 Nodes=node[1-32]\n\
             BlockName=block2 Nodes=node[33-64]\n\
             BlockName=block3 Nodes=node[65-96]\n\
             BlockName=block4 Nodes=node[97-128]\n\
             BlockSizes=30,120\n",
        )
        .expect("valid conf");
        let blocks = blocks_of(&file, DEFAULT_TOPOLOGY);
        assert_eq!(blocks.block_sizes, [30, 120]);
        assert_eq!(blocks.order, ["block1", "block2", "block3", "block4"]);
    }

    #[test]
    fn block_sizes_default_to_doubling_from_smallest_block() {
        let file = TopologyFile::parse_conf(
            "BlockName=a Nodes=n[1-4]\nBlockName=b Nodes=n[5-8]\nBlockName=c Nodes=n[9-12]\n",
        )
        .expect("valid conf");
        assert_eq!(blocks_of(&file, DEFAULT_TOPOLOGY).block_sizes, [4, 8]);
    }

    #[test]
    fn rejects_non_power_of_two_block_size_step() {
        let message = error(TopologyFile::parse_conf(
            "BlockName=a Nodes=n[1-4]\nBlockSizes=4,12\n",
        ));
        assert!(message.contains("power-of-two multiple"), "{message}");
    }

    #[test]
    fn rejects_block_smaller_than_base() {
        let message = error(TopologyFile::parse_conf(
            "BlockName=a Nodes=n[1-4]\nBlockName=b Nodes=n[5-6]\nBlockSizes=4\n",
        ));
        assert!(
            message.contains("fewer than the base block size"),
            "{message}"
        );
    }

    #[test]
    fn rejects_node_in_two_leaves() {
        let message = error(TopologyFile::parse_conf(
            "SwitchName=a Nodes=n[1-2]\nSwitchName=b Nodes=n[2-3]\n",
        ));
        assert!(message.contains("\"n2\""), "{message}");
        let message = error(TopologyFile::parse_conf(
            "BlockName=a Nodes=n[1-2]\nBlockName=b Nodes=n2\n",
        ));
        assert!(message.contains("in both block"), "{message}");
    }

    #[test]
    fn rejects_unknown_child_switch() {
        let message = error(TopologyFile::parse_conf(
            "SwitchName=leaf Nodes=n1\nSwitchName=root Switches=leaf,ghost\n",
        ));
        assert!(
            message.contains("unknown child switch \"ghost\""),
            "{message}"
        );
    }

    #[test]
    fn rejects_switch_cycle() {
        let message = error(TopologyFile::parse_conf(
            "SwitchName=a Nodes=n1 Switches=b\nSwitchName=b Switches=a\n",
        ));
        assert!(message.contains("cycle"), "{message}");
        let message = error(TopologyFile::parse_conf(
            "SwitchName=a Nodes=n1 Switches=a\n",
        ));
        assert!(message.contains("cycle"), "{message}");
    }

    #[test]
    fn first_cluster_default_wins_with_warning() {
        let file = TopologyFile::parse_yaml(
            "- topology: a\n  flat: true\n\
             - topology: b\n  cluster_default: true\n  flat: true\n\
             - topology: c\n  cluster_default: true\n  flat: true\n",
        )
        .expect("valid yaml");
        let set = super::super::TopologySet::new(file.topologies).expect("valid set");
        assert_eq!(set.cluster_default().name, "b");
        assert_eq!(file.warnings.len(), 1);
        assert!(file.warnings[0].contains("\"c\""), "{:?}", file.warnings);
    }

    #[test]
    fn ring_and_torus_are_unsupported() {
        let message = error(TopologyFile::parse_yaml(
            "- topology: r\n  ring:\n    rings:\n      - ring: r0\n        nodes: n[1-4]\n",
        ));
        assert!(
            message.contains("ring topologies are not supported"),
            "{message}"
        );
        let message = error(TopologyFile::parse_yaml(
            "- topology: t\n  torus3d:\n    toruses: []\n",
        ));
        assert!(message.contains("torus3d"), "{message}");
        let message = error(TopologyFile::parse_conf("RingName=r0 Nodes=n[1-4]\n"));
        assert!(message.contains("line 1"), "{message}");
    }

    #[test]
    fn unknown_key_reports_line() {
        let message = error(TopologyFile::parse_conf(
            "SwitchName=a Nodes=n1\n\nSwitchName=b Nodes=n2 Bandwidth=9\n",
        ));
        assert!(message.starts_with("line 3:"), "{message}");
        let message = error(TopologyFile::parse_yaml(
            "- topology: a\n  flat: true\n  weight: 3\n",
        ));
        assert!(message.contains("weight"), "{message}");
        assert!(message.contains('3'), "line number expected: {message}");
    }

    #[test]
    fn enable_one_node_select_warns() {
        let file = TopologyFile::parse_yaml(
            "- topology: a\n  enable_one_node_select: true\n  flat: true\n",
        )
        .expect("valid yaml");
        assert!(file.warnings[0].contains("enable_one_node_select"));
    }

    #[test]
    fn topology_needs_exactly_one_kind() {
        let message = error(TopologyFile::parse_yaml("- topology: a\n"));
        assert!(message.contains("one of tree, block or flat"), "{message}");
        let message = error(TopologyFile::parse_yaml(
            "- topology: a\n  flat: true\n  block:\n    blocks:\n      - block: b\n        nodes: n1\n",
        ));
        assert!(message.contains("more than one"), "{message}");
        let message = error(TopologyFile::parse_conf(
            "SwitchName=a Nodes=n1\nBlockName=b Nodes=n2\n",
        ));
        assert!(message.contains("mixes"), "{message}");
    }

    #[test]
    fn duplicate_names_are_rejected() {
        let message = error(TopologyFile::parse_yaml(
            "- topology: a\n  flat: true\n- topology: a\n  flat: true\n",
        ));
        assert!(message.contains("duplicate topology name"), "{message}");
        let message = error(TopologyFile::parse_conf(
            "BlockName=a Nodes=n1\nBlockName=a Nodes=n2\n",
        ));
        assert!(message.contains("duplicate block name"), "{message}");
    }

    #[test]
    fn oversized_input_rejected() {
        let text = format!("# {}\n", "x".repeat(MAX_TOPOLOGY_FILE_BYTES));
        assert!(error(TopologyFile::parse_conf(&text)).contains("1 MiB"));
        let message = error(TopologyFile::parse_conf("BlockName=a Nodes=n[1-70000]\n"));
        assert!(message.contains("block \"a\""), "{message}");
    }

    #[test]
    fn yaml_node_lists_may_be_sequences() {
        let file = TopologyFile::parse_yaml(
            "- topology: a\n  block:\n    blocks:\n      - block: b\n        nodes: [n1, \"n[2-3]\"]\n",
        )
        .expect("valid yaml");
        assert_eq!(
            blocks_of(&file, "a").tree.switches["b"].nodes,
            ["n1", "n2", "n3"]
        );
    }

    #[test]
    fn revision_ignores_comments_and_spelling_but_not_membership() {
        let base = TopologyFile::parse_conf("SwitchName=a Nodes=n[1-2]\n").unwrap();
        let same =
            TopologyFile::parse_conf("# rack a\nSwitchName=a   Nodes=n1,n2  # leaf\n").unwrap();
        let moved = TopologyFile::parse_conf("SwitchName=a Nodes=n[1-3]\n").unwrap();
        let renamed = TopologyFile::parse_conf("SwitchName=b Nodes=n[1-2]\n").unwrap();
        assert_eq!(base.revision, same.revision);
        assert_ne!(base.revision, moved.revision);
        assert_ne!(base.revision, renamed.revision);

        let leaves = "SwitchName=s1 Nodes=n1\nSwitchName=s2 Nodes=n2\nSwitchName=s3 Nodes=n3\n";
        let spine = |children: &str| {
            TopologyFile::parse_conf(&format!("{leaves}SwitchName=top Switches={children}\n"))
                .unwrap()
                .revision
        };
        assert_eq!(spine("s[1-2]"), spine("s2,s1"));
        assert_ne!(spine("s[1-2]"), spine("s[1-3]"));
    }

    #[test]
    fn continuation_joins_the_next_line_like_slurm() {
        let file = TopologyFile::parse_conf("SwitchName=a Nodes=n[1-2],\\\nn[3-4]\n").unwrap();
        assert_eq!(
            tree_of(&file, DEFAULT_TOPOLOGY).switches["a"].nodes.len(),
            4
        );

        let unfinished = TopologyFile::parse_conf(
            "SwitchName=a \\   \n   Nodes=n[1-2]\nSwitchName=b Nodes=n3 \\\n",
        );
        let error = unfinished.unwrap_err().to_string();
        assert!(error.contains("unfinished continuation"), "{error}");

        let spaced = TopologyFile::parse_conf("SwitchName=a \\   \n   Nodes=n[1-2]  \n").unwrap();
        assert_eq!(
            tree_of(&spaced, DEFAULT_TOPOLOGY).switches["a"].nodes.len(),
            2
        );

        let error = TopologyFile::parse_conf("SwitchName=a Nodes=n1\n\\\n")
            .unwrap_err()
            .to_string();
        assert!(error.contains("unfinished continuation"), "{error}");
    }

    #[test]
    fn name_limits_apply_per_topology_and_per_file() {
        let block = |name: &str, nodes: &str| {
            format!("- topology: {name}\n  block:\n    blocks:\n      - block: b\n        nodes: {nodes}\n")
        };
        let two = format!("{}{}", block("a", "n[1-40000]"), block("b", "n[1-40000]"));
        assert_eq!(TopologyFile::parse_yaml(&two).unwrap().topologies.len(), 2);

        let error = TopologyFile::parse_yaml(&block("a", "n[1-65537]"))
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("more than 65536 names in this topology"),
            "{error}"
        );

        let five: String = (0..5)
            .map(|i| block(&format!("t{i}"), "n[1-60000]"))
            .collect();
        let error = TopologyFile::parse_yaml(&five).unwrap_err().to_string();
        assert!(
            error.contains("more than 262144 names in the topology file"),
            "{error}"
        );
    }

    #[test]
    fn read_picks_format_from_extension() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = dir.path().join("topology.yaml");
        std::fs::write(&yaml, "- topology: a\n  flat: true\n").unwrap();
        assert_eq!(TopologyFile::read(&yaml).unwrap().topologies[0].name, "a");
        let conf = dir.path().join("topology.conf");
        std::fs::write(&conf, "SwitchName=a Nodes=n1\n").unwrap();
        assert_eq!(
            TopologyFile::read(&conf).unwrap().topologies[0].name,
            DEFAULT_TOPOLOGY
        );
        assert!(TopologyFile::read(dir.path()).is_err());
    }

    #[test]
    fn discovered_and_explicit_blocks_exclusive() {
        let file = TopologyFile::parse_yaml(
            "- topology: fabric\n  block:\n    source: discovered\n    block_sizes: [2, 4]\n",
        )
        .unwrap();
        let blocks = blocks_of(&file, "fabric");
        assert!(blocks.order.is_empty());
        assert_eq!(
            blocks.discovered,
            Some(super::super::DiscoveredBlocks {
                block_sizes: Some(vec![2, 4])
            })
        );

        let both = "- topology: fabric\n  block:\n    source: discovered\n    blocks:\n      - block: b0\n        nodes: n[0-1]\n";
        let error = TopologyFile::parse_yaml(both).unwrap_err().to_string();
        assert!(error.contains("cannot list blocks"), "{error}");

        let unknown = "- topology: fabric\n  block:\n    source: lldp\n";
        let error = TopologyFile::parse_yaml(unknown).unwrap_err().to_string();
        assert!(error.contains("unknown block source"), "{error}");

        let sizes =
            "- topology: fabric\n  block:\n    source: discovered\n    block_sizes: [2, 3]\n";
        let error = TopologyFile::parse_yaml(sizes).unwrap_err().to_string();
        assert!(error.contains("power-of-two"), "{error}");

        let neither = "- topology: fabric\n  block: {}\n";
        let error = TopologyFile::parse_yaml(neither).unwrap_err().to_string();
        assert!(error.contains("at least one block"), "{error}");
    }

    #[test]
    fn discovered_block_sizes_change_the_revision() {
        let revision = |sizes: &str| {
            TopologyFile::parse_yaml(&format!(
                "- topology: fabric\n  block:\n    source: discovered\n{sizes}"
            ))
            .unwrap()
            .revision
        };
        assert_ne!(revision(""), revision("    block_sizes: [2]\n"));
    }
}
