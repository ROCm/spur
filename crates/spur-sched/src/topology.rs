// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Topology-aware ordering of placement candidates.

use std::collections::{BTreeSet, HashMap};

use chrono::{DateTime, Utc};
use spur_core::topology::{wants_locality, BlockTopology, NamedTopology, Topology, TopologyTree};

/// No switch subtree of an enforced tree can hold the job's nodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TopologyUnplaced;

/// The tree placement must stay inside, or `None` when `named` only hints at
/// locality. With Slurm's `TopoOptional`, only jobs asking for a switch count
/// are held to the tree.
pub fn enforced_tree(
    named: &NamedTopology,
    topo_optional: bool,
    requests_switches: bool,
) -> Option<&TopologyTree> {
    if !named.enforced || (topo_optional && !requests_switches) {
        return None;
    }
    match &named.topology {
        Topology::Tree(tree) => Some(tree),
        Topology::Block(_) | Topology::Flat => None,
    }
}

/// Whether the job asks for a maximum leaf-switch count (`--switches`).
pub fn requests_switches(job: &spur_core::job::Job) -> bool {
    job.spec.switches.is_some()
}

/// The block topology placement must stay inside, or `None` when `named` is
/// not an enforced block topology. `TopoOptional` does not apply: Slurm's
/// block plugin ignores it.
pub fn enforced_blocks(named: &NamedTopology) -> Option<&BlockTopology> {
    if !named.enforced {
        return None;
    }
    match &named.topology {
        Topology::Block(blocks) => Some(blocks),
        Topology::Tree(_) | Topology::Flat => None,
    }
}

/// Place a job inside one block of an enforced block topology, as Slurm's
/// topology/block does.
///
/// The job uses the smallest `block_sizes` level that can hold it; a level is
/// made of aligned runs of consecutive base blocks in declaration order. A job
/// larger than the biggest level may use the whole topology. Either way it
/// spans at most its size over the next smaller level's size (rounded up) of
/// those smaller blocks, as Slurm limits it. Among blocks that
/// can hold the job, the earliest start wins, then the fewest available nodes
/// (best fit). Inside the block, base blocks are drawn so the job spans as few
/// lower-level blocks and base blocks as it can. Nodes in no base block are
/// never used, and nodes `required` by an additive node list must all fall in
/// the chosen block. Returns exactly the chosen nodes, required ones first.
pub fn place_in_blocks<'a, T>(
    candidates: Vec<(T, DateTime<Utc>)>,
    needed_nodes: usize,
    blocks: &BlockTopology,
    options: BlockOptions,
    required: impl Fn(&T) -> bool,
    name_of: impl Fn(&T) -> &'a str,
) -> Result<Vec<(T, DateTime<Utc>)>, TopologyUnplaced> {
    let search = BlockSearch::new(
        &candidates,
        needed_nodes,
        blocks,
        options,
        required,
        name_of,
    )?;
    let picked: BTreeSet<usize> = search.first_placement().ok_or(TopologyUnplaced)?;
    let (mut first, mut rest): (Vec<_>, Vec<_>) = candidates
        .into_iter()
        .enumerate()
        .filter(|(i, _)| picked.contains(i))
        .partition(|(i, _)| search.required_ids.contains(i));
    first.append(&mut rest);
    Ok(first.into_iter().map(|(_, candidate)| candidate).collect())
}

/// One job's block placement inputs, indexed like its candidates.
struct BlockSearch {
    /// Base block of each candidate, `None` outside every block.
    bblock_of: Vec<Option<usize>>,
    starts: Vec<DateTime<Utc>>,
    required_ids: BTreeSet<usize>,
    required_ready: Option<DateTime<Utc>>,
    levels: BlockLevels,
    /// The job's segments and the level each one is placed at, as a job of
    /// the segment's size.
    segments: Option<(SegmentPlan, BlockLevels)>,
    /// Nodes in each base block, for a job that uses only entirely free ones.
    whole_block_sizes: Option<Vec<usize>>,
    needed: usize,
    block_count: usize,
}

impl BlockSearch {
    fn new<'a, T>(
        candidates: &[(T, DateTime<Utc>)],
        needed: usize,
        blocks: &BlockTopology,
        options: BlockOptions,
        required: impl Fn(&T) -> bool,
        name_of: impl Fn(&T) -> &'a str,
    ) -> Result<Self, TopologyUnplaced> {
        let index: HashMap<&str, usize> = blocks
            .order
            .iter()
            .enumerate()
            .map(|(i, name)| (name.as_str(), i))
            .collect();
        let bblock_of: Vec<Option<usize>> = candidates
            .iter()
            .map(|(item, _)| {
                blocks
                    .tree
                    .node_switch
                    .get(name_of(item))
                    .and_then(|block| index.get(block.as_str()).copied())
            })
            .collect();
        let required_ids: BTreeSet<usize> = candidates
            .iter()
            .enumerate()
            .filter(|(_, (item, _))| required(item))
            .map(|(i, _)| i)
            .collect();
        if required_ids.iter().any(|&i| bblock_of[i].is_none()) || required_ids.len() > needed {
            return Err(TopologyUnplaced);
        }
        let segments = options
            .segments
            .filter(|plan| plan.size > 0 && plan.size < needed);
        if let Some(plan) = segments {
            // Slurm does not support a partial node list beside segments.
            if !needed.is_multiple_of(plan.size) || !required_ids.is_empty() {
                return Err(TopologyUnplaced);
            }
        }
        let whole_block_sizes = options.whole_blocks.then(|| {
            blocks
                .order
                .iter()
                .map(|name| {
                    blocks
                        .tree
                        .switches
                        .get(name)
                        .map_or(0, |sw| sw.nodes.len())
                })
                .collect()
        });
        let starts: Vec<DateTime<Utc>> = candidates.iter().map(|(_, start)| *start).collect();
        Ok(Self {
            required_ready: required_ids.iter().map(|&i| starts[i]).max(),
            levels: BlockLevels::new(blocks, needed),
            segments: segments.map(|plan| (plan, BlockLevels::new(blocks, plan.size))),
            whole_block_sizes,
            block_count: blocks.order.len(),
            bblock_of,
            starts,
            required_ids,
            needed,
        })
    }

    /// Start times of block nodes, ascending and distinct.
    fn distinct_starts(&self) -> Vec<DateTime<Utc>> {
        let mut times: Vec<DateTime<Utc>> = self
            .bblock_of
            .iter()
            .zip(&self.starts)
            .filter(|(block, _)| block.is_some())
            .map(|(_, start)| *start)
            .collect();
        times.sort();
        times.dedup();
        times
    }

    /// The nodes of the earliest start that holds the job.
    fn first_placement(&self) -> Option<BTreeSet<usize>> {
        let times = self.distinct_starts();
        // Fit only improves as more nodes become free, so the first start a
        // block can hold the job is found by bisection.
        let first = times.partition_point(|&time| !self.fits_at(time));
        let picked = self.placement_at(*times.get(first)?)?;
        Some(picked.into_iter().collect())
    }

    fn fits_at(&self, time: DateTime<Utc>) -> bool {
        match self.segments {
            Some(_) => self.segments_at(time).is_some(),
            None => self.group_at(time).is_some(),
        }
    }

    fn placement_at(&self, time: DateTime<Utc>) -> Option<Vec<usize>> {
        if self.segments.is_some() {
            return self.segments_at(time);
        }
        let (group, available) = self.group_at(time)?;
        Some(self.levels.pick_in_group(
            group,
            &available,
            &self.required_ids,
            &self.bblock_of,
            self.needed,
        ))
    }

    /// Nodes free by `time` per base block, `None` before every required node
    /// is. A whole-block job sees only base blocks free in full.
    fn available_at(&self, time: DateTime<Utc>) -> Option<Vec<Vec<usize>>> {
        if self.required_ready.is_some_and(|ready| ready > time) {
            return None;
        }
        let mut available: Vec<Vec<usize>> = vec![Vec::new(); self.block_count];
        for (i, block) in self.bblock_of.iter().enumerate() {
            if let Some(block) = block.filter(|_| self.starts[i] <= time) {
                available[block].push(i);
            }
        }
        if let Some(sizes) = &self.whole_block_sizes {
            for (nodes, &size) in available.iter_mut().zip(sizes) {
                if nodes.len() < size {
                    nodes.clear();
                }
            }
        }
        Some(available)
    }

    /// The block that holds the job with the nodes free by `time`, and those
    /// nodes per base block.
    fn group_at(&self, time: DateTime<Utc>) -> Option<(usize, Vec<Vec<usize>>)> {
        let available = self.available_at(time)?;
        let group =
            self.levels
                .best_group(&available, &self.required_ids, &self.bblock_of, self.needed)?;
        Some((group, available))
    }

    fn segments_at(&self, time: DateTime<Utc>) -> Option<Vec<usize>> {
        let (plan, segment_levels) = self.segments.as_ref()?;
        place_segments(
            *plan,
            &self.levels,
            segment_levels,
            self.available_at(time)?,
            self.needed,
        )
    }
}

/// The segments a job is placed as in a block topology: its own `--segment`,
/// else the partition's `DefSegmentSize`. `None` when no size applies or the
/// size holds the whole job, which then places as one piece.
pub fn segment_plan(
    job: &spur_core::job::Job,
    partition: Option<&spur_core::partition::Partition>,
) -> Option<SegmentPlan> {
    let size = job
        .spec
        .segment_size
        .or_else(|| partition.and_then(|p| p.def_segment_size))
        .filter(|&size| size > 0 && size < job.spec.num_nodes.max(1))?;
    Some(SegmentPlan {
        size: size as usize,
        spread: job.spec.spread_segments,
        consolidate: job.spec.consolidate_segments,
    })
}

/// What a block placement must also honor.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BlockOptions {
    pub segments: Option<SegmentPlan>,
    /// `--exclusive=topo`: only base blocks whose every node is free.
    pub whole_blocks: bool,
}

/// How a job splits into segments of a block topology (Slurm `--segment`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SegmentPlan {
    pub size: usize,
    /// Segments never share a base block (`--spread-segments`).
    pub spread: bool,
    /// Every segment inside one block that can hold the whole job
    /// (`--consolidate-segments`).
    pub consolidate: bool,
}

/// Place `needed / plan.size` segments, each like a job of `plan.size` nodes
/// in its own block (`levels`, with its own limit on lower blocks), from the
/// nodes `available` per base block.
fn place_segments(
    plan: SegmentPlan,
    whole: &BlockLevels,
    levels: &BlockLevels,
    mut available: Vec<Vec<usize>>,
    needed: usize,
) -> Option<Vec<usize>> {
    let none = BTreeSet::new();
    let unblocked: Vec<Option<usize>> = Vec::new();
    if plan.consolidate {
        // Every block that holds the job is tried, not only the best fitting
        // one, so fit never turns off as more nodes free up.
        return whole
            .fitting_groups(&available, &none, &unblocked, needed)
            .into_iter()
            .find_map(|group| {
                let keep = group..(group + whole.group).min(available.len());
                let inside = available
                    .iter()
                    .enumerate()
                    .map(|(b, nodes)| {
                        if keep.contains(&b) {
                            nodes.clone()
                        } else {
                            Vec::new()
                        }
                    })
                    .collect();
                let loose = SegmentPlan {
                    consolidate: false,
                    ..plan
                };
                place_segments(loose, whole, levels, inside, needed)
            });
    }
    let mut picked = Vec::with_capacity(needed);
    for _ in 0..needed / plan.size {
        let group = levels.best_group(&available, &none, &unblocked, plan.size)?;
        let segment = levels.pick_in_group(group, &available, &none, &unblocked, plan.size);
        for nodes in &mut available {
            let used = nodes.iter().any(|i| segment.contains(i));
            if plan.spread && used {
                nodes.clear();
            } else {
                nodes.retain(|i| !segment.contains(i));
            }
        }
        picked.extend(segment);
    }
    Some(picked)
}

/// The block level a job of a given size uses, in base blocks per block.
struct BlockLevels {
    /// Base blocks per block at the chosen level.
    group: usize,
    /// Base blocks per block one enforced level below, to keep the job on as
    /// few of those as possible.
    lower: usize,
    /// Most of those lower blocks the job may span: its size over theirs,
    /// rounded up, as Slurm limits it. This also binds a job past the largest
    /// level, which otherwise may use the whole topology.
    max_lower: usize,
}

impl BlockLevels {
    /// Levels come from `BlockTopology::level_units`, the same ones
    /// `scontrol show topology` prints as aggregated blocks.
    fn new(blocks: &BlockTopology, needed: usize) -> Self {
        let base = blocks.block_sizes.first().copied().unwrap_or(1).max(1);
        let units = blocks.level_units();
        let needed_units = needed.div_ceil(base).max(1).next_power_of_two();
        let group = units
            .iter()
            .copied()
            .filter(|&u| u >= needed_units)
            .min()
            .unwrap_or(blocks.order.len().max(1));
        let lower = units
            .iter()
            .copied()
            .filter(|&u| u < group)
            .max()
            .unwrap_or(1);
        let max_lower = needed.div_ceil(lower * base).max(1);
        Self {
            group,
            lower,
            max_lower,
        }
    }

    /// Available nodes in each lower block of the block starting at `start`,
    /// keyed by the lower block's first base block.
    fn lower_counts(&self, start: usize, available: &[Vec<usize>]) -> Vec<(usize, usize)> {
        let end = (start + self.group).min(available.len());
        (start..end)
            .step_by(self.lower)
            .map(|lower| {
                let stop = (lower + self.lower).min(end);
                (lower, available[lower..stop].iter().map(Vec::len).sum())
            })
            .collect()
    }

    /// Whether the block starting at `start` holds the job within `max_lower`
    /// of its lower blocks: those with required nodes, then the fullest.
    /// `None` when the required nodes alone span too many, which no later
    /// start changes.
    fn fits_within_lower_limit(
        &self,
        start: usize,
        available: &[Vec<usize>],
        forced: &BTreeSet<usize>,
        needed: usize,
    ) -> Option<bool> {
        let lower_of = |b: usize| start + (b - start) / self.lower * self.lower;
        let forced_lowers: BTreeSet<usize> = forced.iter().map(|&b| lower_of(b)).collect();
        if forced_lowers.len() > self.max_lower {
            return None;
        }
        let (mut forced_counts, mut rest): (Vec<_>, Vec<_>) = self
            .lower_counts(start, available)
            .into_iter()
            .partition(|(lower, _)| forced_lowers.contains(lower));
        rest.sort_unstable_by_key(|&(_, count)| std::cmp::Reverse(count));
        forced_counts.extend(rest.into_iter().take(self.max_lower - forced_lowers.len()));
        Some(forced_counts.iter().map(|(_, count)| count).sum::<usize>() >= needed)
    }

    /// The block (first base block index) that can hold the job with the
    /// fewest available nodes, required nodes included.
    fn best_group(
        &self,
        available: &[Vec<usize>],
        required: &BTreeSet<usize>,
        bblock_of: &[Option<usize>],
        needed: usize,
    ) -> Option<usize> {
        self.holding_groups(available, required, bblock_of, needed)
            .min_by_key(|&(total, _)| total)
            .map(|(_, start)| start)
    }

    /// Every block that can hold the job, best fitting first.
    fn fitting_groups(
        &self,
        available: &[Vec<usize>],
        required: &BTreeSet<usize>,
        bblock_of: &[Option<usize>],
        needed: usize,
    ) -> Vec<usize> {
        let mut groups: Vec<(usize, usize)> = self
            .holding_groups(available, required, bblock_of, needed)
            .collect();
        groups.sort_by_key(|&(total, _)| total);
        groups.into_iter().map(|(_, start)| start).collect()
    }

    /// Blocks that can hold the job, as (available nodes, first base block),
    /// in block order.
    fn holding_groups<'s>(
        &'s self,
        available: &'s [Vec<usize>],
        required: &'s BTreeSet<usize>,
        bblock_of: &'s [Option<usize>],
        needed: usize,
    ) -> impl Iterator<Item = (usize, usize)> + 's {
        let forced: BTreeSet<usize> = required.iter().filter_map(|&i| bblock_of[i]).collect();
        (0..available.len())
            .step_by(self.group)
            .filter_map(move |start| {
                let range = start..(start + self.group).min(available.len());
                if !required
                    .iter()
                    .all(|&i| bblock_of[i].is_some_and(|b| range.contains(&b)))
                {
                    return None;
                }
                if self.fits_within_lower_limit(start, available, &forced, needed) != Some(true) {
                    return None;
                }
                let total: usize = available[range].iter().map(Vec::len).sum();
                (total >= needed).then_some((total, start))
            })
    }

    fn pick_in_group(
        &self,
        group: usize,
        available: &[Vec<usize>],
        required: &BTreeSet<usize>,
        bblock_of: &[Option<usize>],
        needed: usize,
    ) -> Vec<usize> {
        let end = (group + self.group).min(available.len());
        let forced: BTreeSet<usize> = required.iter().filter_map(|&i| bblock_of[i]).collect();
        let mut picked: Vec<usize> = required.iter().copied().collect();
        let lowers = self.lower_counts(group, available);
        let forced_lowers: BTreeSet<usize> = forced
            .iter()
            .map(|&b| group + (b - group) / self.lower * self.lower)
            .collect();
        let chosen_lowers = fewest_units(&lowers, &forced_lowers, needed);
        let bblocks: Vec<(usize, usize)> = chosen_lowers
            .iter()
            .flat_map(|&start| start..(start + self.lower).min(end))
            .map(|b| (b, available[b].len()))
            .collect();
        for b in fewest_units(&bblocks, &forced, needed) {
            for &i in &available[b] {
                if picked.len() == needed {
                    return picked;
                }
                if !required.contains(&i) {
                    picked.push(i);
                }
            }
        }
        picked
    }
}

/// Units (id, available nodes) to cover `needed` with as few as possible, as
/// Slurm chooses them: forced units first, then the smallest unit that alone
/// covers what remains, else the largest.
fn fewest_units(units: &[(usize, usize)], forced: &BTreeSet<usize>, needed: usize) -> Vec<usize> {
    let mut chosen: Vec<usize> = forced.iter().copied().collect();
    let mut remaining = needed.saturating_sub(
        units
            .iter()
            .filter(|(id, _)| forced.contains(id))
            .map(|(_, count)| count)
            .sum(),
    );
    let mut rest: Vec<(usize, usize)> = units
        .iter()
        .copied()
        .filter(|(id, count)| !forced.contains(id) && *count > 0)
        .collect();
    while remaining > 0 && !rest.is_empty() {
        let pick = rest
            .iter()
            .enumerate()
            .filter(|(_, (_, count))| *count >= remaining)
            .min_by_key(|(_, (id, count))| (*count, *id))
            .or_else(|| {
                rest.iter()
                    .enumerate()
                    .max_by_key(|(_, (id, count))| (*count, std::cmp::Reverse(*id)))
            })
            .map(|(pos, _)| pos);
        let Some(pos) = pick else { break };
        let (id, count) = rest.remove(pos);
        chosen.push(id);
        remaining = remaining.saturating_sub(count);
    }
    chosen
}

/// Place a multi-node job under one switch of an enforced tree, as Slurm's
/// topology/tree does: never across leaves without a common parent.
///
/// `candidates` are in placement order (earliest start first). Among switches
/// that can hold the job, the one with the earliest start wins, then the
/// lowest level, then the fewest candidates free by that start (best fit). Nodes `required` by an
/// additive node list must all fall under the chosen switch. Returns exactly
/// the chosen nodes, required ones first.
pub fn place_in_tree<'a, T>(
    candidates: Vec<(T, DateTime<Utc>)>,
    needed_nodes: usize,
    tree: &TopologyTree,
    max_leaves: Option<usize>,
    required: impl Fn(&T) -> bool,
    name_of: impl Fn(&T) -> &'a str,
) -> Result<Vec<(T, DateTime<Utc>)>, TopologyUnplaced> {
    if needed_nodes <= 1 {
        return Ok(candidates);
    }
    let required_ids: BTreeSet<usize> = candidates
        .iter()
        .enumerate()
        .filter(|(_, (item, _))| required(item))
        .map(|(index, _)| index)
        .collect();
    if required_ids.len() > needed_nodes {
        return Err(TopologyUnplaced);
    }
    let members = subtree_members(&candidates, tree, &name_of);
    let levels = tree.slurm_levels();
    let mut best: Option<(SwitchRank, Vec<usize>)> = None;
    for (switch, under) in &members {
        if under.len() < needed_nodes || !required_ids.iter().all(|id| under.contains(id)) {
            continue;
        }
        let picked = match max_leaves {
            None => pick_under(
                &candidates,
                under,
                &required_ids,
                needed_nodes,
                tree,
                &name_of,
            ),
            Some(limit) => {
                let few = pick_on_few_leaves(
                    &candidates,
                    under,
                    &required_ids,
                    needed_nodes,
                    limit,
                    tree,
                    &name_of,
                );
                match few {
                    Some(picked) => picked,
                    None => continue,
                }
            }
        };
        let Some(start) = picked.iter().map(|&i| candidates[i].1).max() else {
            continue;
        };
        let free_at_start = under.iter().filter(|&&i| candidates[i].1 <= start).count();
        let key = (
            start,
            levels.get(*switch).copied().unwrap_or(0),
            free_at_start,
            *switch,
        );
        if best.as_ref().is_none_or(|(held, _)| key < *held) {
            best = Some((key, picked));
        }
    }
    let Some((_, picked)) = best else {
        return Err(TopologyUnplaced);
    };
    let picked: BTreeSet<usize> = picked.into_iter().collect();
    let (mut first, mut rest): (Vec<_>, Vec<_>) = candidates
        .into_iter()
        .enumerate()
        .filter(|(index, _)| picked.contains(index))
        .partition(|(index, _)| required_ids.contains(index));
    first.append(&mut rest);
    Ok(first.into_iter().map(|(_, candidate)| candidate).collect())
}

/// How a switch that can hold the job ranks: earliest start, then lowest
/// level, then fewest candidates free by that start (best fit, as Slurm counts
/// only nodes available at the evaluated time), then name.
type SwitchRank<'a> = (DateTime<Utc>, u32, usize, &'a str);

/// Switch name -> indexes of candidates attached at or below it, in candidate
/// order. Candidates the tree does not know belong to no switch.
fn subtree_members<'a, 't, T>(
    candidates: &[(T, DateTime<Utc>)],
    tree: &'t TopologyTree,
    name_of: &impl Fn(&T) -> &'a str,
) -> HashMap<&'t str, Vec<usize>> {
    let above = tree.switches_above();
    let mut members: HashMap<&'t str, Vec<usize>> = HashMap::new();
    for (index, (item, _)) in candidates.iter().enumerate() {
        let Some(leaf) = tree.node_switch.get(name_of(item)) else {
            continue;
        };
        for &switch in above.get(leaf.as_str()).into_iter().flatten() {
            members.entry(switch).or_default().push(index);
        }
    }
    members
}

/// The `needed` candidates under one switch drawn from at most `limit` leaf
/// switches (Slurm `--switches`), at the earliest start that allows it.
///
/// Whether a start allows it only turns from no to yes as the start grows: leaves
/// only gain free nodes. So the earliest one is binary-searched over the distinct
/// starts, at O((U + L log L) log U) for U candidates on L leaves.
fn pick_on_few_leaves<'a, T>(
    candidates: &[(T, DateTime<Utc>)],
    under: &[usize],
    required: &BTreeSet<usize>,
    needed: usize,
    limit: usize,
    tree: &TopologyTree,
    name_of: &impl Fn(&T) -> &'a str,
) -> Option<Vec<usize>> {
    let leaves: Vec<(usize, &str)> = under
        .iter()
        .filter_map(|&i| {
            let leaf = tree.node_switch.get(name_of(&candidates[i].0))?;
            Some((i, leaf.as_str()))
        })
        .collect();
    let required_leaves: BTreeSet<&str> = leaves
        .iter()
        .filter(|(i, _)| required.contains(i))
        .map(|&(_, leaf)| leaf)
        .collect();
    if required_leaves.len() > limit {
        return None;
    }
    let required_ready = required.iter().map(|&i| candidates[i].1).max();
    let pick_at = |time: DateTime<Utc>| -> Option<Vec<usize>> {
        if required_ready.is_some_and(|ready| ready > time) {
            return None;
        }
        let mut by_leaf: HashMap<&str, Vec<usize>> = HashMap::new();
        for &(i, leaf) in leaves.iter().filter(|(i, _)| candidates[*i].1 <= time) {
            by_leaf.entry(leaf).or_default().push(i);
        }
        let mut others: Vec<(&str, usize)> = by_leaf
            .iter()
            .filter(|(leaf, _)| !required_leaves.contains(*leaf))
            .map(|(leaf, members)| (*leaf, members.len()))
            .collect();
        others.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
        let chosen: Vec<&str> = required_leaves
            .iter()
            .copied()
            .chain(others.iter().map(|(leaf, _)| *leaf))
            .take(limit)
            .collect();
        let pool: usize = chosen
            .iter()
            .map(|leaf| by_leaf.get(leaf).map_or(0, Vec::len))
            .sum();
        if pool < needed {
            return None;
        }
        let mut picked: Vec<usize> = required.iter().copied().collect();
        for &i in chosen
            .iter()
            .flat_map(|leaf| by_leaf.get(leaf).into_iter().flatten())
        {
            if picked.len() == needed {
                break;
            }
            if !required.contains(&i) {
                picked.push(i);
            }
        }
        Some(picked)
    };
    let mut times: Vec<DateTime<Utc>> = under.iter().map(|&i| candidates[i].1).collect();
    times.sort();
    times.dedup();
    let first = times.partition_point(|&time| pick_at(time).is_none());
    pick_at(*times.get(first)?)
}

/// The `needed` candidates under one switch: required ones, then the earliest
/// others, preferring as few leaf switches as the start time allows.
fn pick_under<'a, T>(
    candidates: &[(T, DateTime<Utc>)],
    under: &[usize],
    required: &BTreeSet<usize>,
    needed: usize,
    tree: &TopologyTree,
    name_of: &impl Fn(&T) -> &'a str,
) -> Vec<usize> {
    let optional: Vec<usize> = under
        .iter()
        .copied()
        .filter(|i| !required.contains(i))
        .collect();
    let wanted = needed - required.len();
    let Some(&cutoff) = optional.get(wanted.saturating_sub(1)) else {
        return required.iter().copied().collect();
    };
    let window_start = candidates[cutoff].1.max(
        required
            .iter()
            .map(|&i| candidates[i].1)
            .max()
            .unwrap_or(candidates[cutoff].1),
    );
    let window: Vec<usize> = optional
        .iter()
        .copied()
        .filter(|&i| candidates[i].1 <= window_start)
        .collect();
    let names: Vec<&str> = window.iter().map(|&i| name_of(&candidates[i].0)).collect();
    let local = tree.select_local_nodes(&names, wanted);
    let mut picked: Vec<usize> = required.iter().copied().collect();
    for name in local {
        if let Some(&index) = window
            .iter()
            .find(|&&i| name_of(&candidates[i].0) == name && !picked.contains(&i))
        {
            picked.push(index);
        }
    }
    picked
}

/// Move the topologically closest `needed_nodes` candidates to the front.
///
/// `candidates` are in placement order (earliest start first). Entries the
/// topology does not pick keep their relative order behind the picked ones.
/// The input is returned unchanged unless a multi-node job requests "tree" or
/// "block" locality and a topology is configured.
pub fn order_by_locality<'a, T>(
    mut candidates: Vec<(T, DateTime<Utc>)>,
    needed_nodes: usize,
    request: Option<&str>,
    topology: Option<&TopologyTree>,
    name_of: impl Fn(&T) -> &'a str,
) -> Vec<(T, DateTime<Utc>)> {
    if needed_nodes <= 1 || !wants_locality(request) {
        return candidates;
    }
    let Some(topology) = topology else {
        return candidates;
    };
    let Some(&(_, earliest_window)) = candidates.get(needed_nodes - 1) else {
        return candidates;
    };

    // Locality must not delay a placement that can start sooner.
    let window_names: Vec<&str> = candidates
        .iter()
        .take_while(|(_, start)| *start <= earliest_window)
        .map(|(item, _)| name_of(item))
        .collect();
    let local_order = topology.select_local_nodes(&window_names, needed_nodes);

    let mut reordered = Vec::with_capacity(candidates.len());
    for name in local_order {
        if let Some(pos) = candidates
            .iter()
            .position(|(item, _)| name_of(item) == name)
        {
            reordered.push(candidates.remove(pos));
        }
    }
    reordered.extend(candidates);
    reordered
}

#[cfg(test)]
mod tests {
    use chrono::Duration;
    use spur_core::topology::SwitchConfig;

    use super::*;

    fn at(minutes: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_800_000_000, 0).expect("fixture time")
            + Duration::minutes(minutes)
    }

    /// rack01 = node001-002, rack02 = node003-005, both under one fabric switch.
    fn tree() -> TopologyTree {
        TopologyTree::from_switches(&[
            SwitchConfig {
                name: "rack01".into(),
                nodes: Some("node[001-002]".into()),
                switches: None,
            },
            SwitchConfig {
                name: "rack02".into(),
                nodes: Some("node[003-005]".into()),
                switches: None,
            },
            SwitchConfig {
                name: "fabric".into(),
                nodes: None,
                switches: Some("rack01,rack02".into()),
            },
        ])
    }

    fn blocks(count: usize, size: usize) -> TopologyTree {
        let names: Vec<String> = (1..=count).map(|i| format!("node{i:03}")).collect();
        TopologyTree::from_blocks(&names, size)
    }

    fn order(
        candidates: &[(&'static str, i64)],
        needed_nodes: usize,
        request: Option<&str>,
        topology: Option<&TopologyTree>,
    ) -> Vec<(&'static str, i64)> {
        let candidates = candidates
            .iter()
            .map(|&(name, minutes)| (name, at(minutes)))
            .collect();
        order_by_locality(candidates, needed_nodes, request, topology, |name| *name)
            .into_iter()
            .map(|(name, start)| (name, (start - at(0)).num_minutes()))
            .collect()
    }

    fn names(candidates: &[(&'static str, i64)]) -> Vec<&'static str> {
        candidates.iter().map(|(name, _)| *name).collect()
    }

    /// leaf0 = n1-n2, leaf1 = n3-n5, and optionally a spine over both.
    fn enforced(spine: bool) -> TopologyTree {
        let mut switches = vec![
            SwitchConfig {
                name: "leaf0".into(),
                nodes: Some("n[1-2]".into()),
                switches: None,
            },
            SwitchConfig {
                name: "leaf1".into(),
                nodes: Some("n[3-5]".into()),
                switches: None,
            },
        ];
        if spine {
            switches.push(SwitchConfig {
                name: "spine".into(),
                nodes: None,
                switches: Some("leaf0,leaf1".into()),
            });
        }
        TopologyTree::from_switches(&switches)
    }

    fn switch(name: &str, nodes: Option<&str>, children: Option<&str>) -> SwitchConfig {
        SwitchConfig {
            name: name.into(),
            nodes: nodes.map(str::to_string),
            switches: children.map(str::to_string),
        }
    }

    fn place(
        candidates: &[(&'static str, i64)],
        needed: usize,
        tree: &TopologyTree,
        required: &[&str],
    ) -> Result<Vec<(&'static str, i64)>, TopologyUnplaced> {
        let candidates = candidates
            .iter()
            .map(|&(name, minutes)| (name, at(minutes)))
            .collect();
        place_in_tree(
            candidates,
            needed,
            tree,
            None,
            |name| required.contains(name),
            |name| *name,
        )
        .map(|placed| {
            placed
                .into_iter()
                .map(|(name, start)| (name, (start - at(0)).num_minutes()))
                .collect()
        })
    }

    fn sorted(placed: Vec<(&'static str, i64)>) -> Vec<&'static str> {
        let mut names = names(&placed);
        names.sort();
        names
    }

    const ALL_NOW: [(&str, i64); 5] = [("n1", 0), ("n3", 0), ("n2", 0), ("n4", 0), ("n5", 0)];

    #[test]
    fn enforced_tree_places_on_the_lowest_best_fitting_switch() {
        let tree = enforced(true);
        assert_eq!(
            sorted(place(&ALL_NOW, 2, &tree, &[]).unwrap()),
            ["n1", "n2"]
        );
        assert_eq!(
            sorted(place(&ALL_NOW, 3, &tree, &[]).unwrap()),
            ["n3", "n4", "n5"]
        );
        let spanning = sorted(place(&ALL_NOW, 4, &tree, &[]).unwrap());
        assert_eq!(spanning.len(), 4);
        assert!(
            ["n3", "n4", "n5"].iter().all(|n| spanning.contains(n)),
            "{spanning:?}"
        );
    }

    #[test]
    fn best_fit_counts_only_nodes_free_at_the_start() {
        let tree = TopologyTree::from_switches(&[
            switch("idle", Some("a[1-4]"), None),
            switch("busy", Some("b[01-16]"), None),
        ]);
        let mut candidates: Vec<(&'static str, i64)> = vec![
            ("a1", 0),
            ("a2", 0),
            ("a3", 0),
            ("a4", 0),
            ("b01", 0),
            ("b02", 0),
        ];
        const LATER: [&str; 14] = [
            "b03", "b04", "b05", "b06", "b07", "b08", "b09", "b10", "b11", "b12", "b13", "b14",
            "b15", "b16",
        ];
        candidates.extend(LATER.iter().map(|&name| (name, 60)));
        let placed = place(&candidates, 2, &tree, &[]).unwrap();
        assert_eq!(
            sorted(placed),
            ["b01", "b02"],
            "the fully idle leaf stays whole"
        );
    }

    #[test]
    fn a_dual_homed_leaf_counts_under_every_parent() {
        let tree = TopologyTree::from_switches(&[
            switch("l0", Some("n0"), None),
            switch("l1", Some("n1"), None),
            switch("l2", Some("n2"), None),
            switch("s0", None, Some("l0,l1")),
            switch("s1", None, Some("l1,l2")),
        ]);
        let placed = place(&[("n1", 0), ("n2", 0)], 2, &tree, &[]);
        assert_eq!(sorted(placed.expect("s1 holds l1 and l2")), ["n1", "n2"]);
    }

    #[test]
    fn enforced_tree_never_spans_disconnected_leaves() {
        assert_eq!(
            place(&ALL_NOW, 4, &enforced(false), &[]),
            Err(TopologyUnplaced)
        );
        assert_eq!(
            sorted(place(&ALL_NOW, 3, &enforced(false), &[]).unwrap()),
            ["n3", "n4", "n5"]
        );
    }

    #[test]
    fn enforced_tree_waits_for_a_switch_instead_of_spanning() {
        let tree = enforced(false);
        let candidates = [("n1", 0), ("n3", 0), ("n2", 10), ("n4", 20), ("n5", 30)];
        let placed = place(&candidates, 2, &tree, &[]).unwrap();
        assert_eq!(sorted(placed.clone()), ["n1", "n2"]);
        assert_eq!(placed.iter().map(|(_, start)| *start).max(), Some(10));
    }

    #[test]
    fn enforced_tree_keeps_required_nodes_and_their_switch() {
        let tree = enforced(false);
        let placed = place(&ALL_NOW, 2, &tree, &["n4"]).unwrap();
        assert_eq!(placed[0].0, "n4", "required nodes lead");
        assert_eq!(sorted(placed), ["n3", "n4"]);
        assert_eq!(
            place(&ALL_NOW, 2, &tree, &["n1", "n3"]),
            Err(TopologyUnplaced)
        );
    }

    #[test]
    fn enforced_tree_ignores_nodes_outside_the_topology() {
        let tree = enforced(false);
        let candidates = [("u1", 0), ("u2", 0), ("n4", 0), ("n5", 0)];
        assert_eq!(
            sorted(place(&candidates, 2, &tree, &[]).unwrap()),
            ["n4", "n5"]
        );
        assert_eq!(
            place(&[("u1", 0), ("u2", 0)], 2, &tree, &[]),
            Err(TopologyUnplaced)
        );
        assert_eq!(place(&[("u1", 0)], 1, &tree, &[]).unwrap(), [("u1", 0)]);
    }

    /// Three two-node leaves under one spine.
    fn three_leaves() -> TopologyTree {
        TopologyTree::from_switches(&[
            SwitchConfig {
                name: "a".into(),
                nodes: Some("n[1-2]".into()),
                switches: None,
            },
            SwitchConfig {
                name: "b".into(),
                nodes: Some("n[3-4]".into()),
                switches: None,
            },
            SwitchConfig {
                name: "c".into(),
                nodes: Some("n[5-6]".into()),
                switches: None,
            },
            SwitchConfig {
                name: "spine".into(),
                nodes: None,
                switches: Some("a,b,c".into()),
            },
        ])
    }

    fn place_limited(
        candidates: &[(&'static str, i64)],
        needed: usize,
        limit: usize,
    ) -> Result<Vec<(&'static str, i64)>, TopologyUnplaced> {
        let candidates = candidates
            .iter()
            .map(|&(name, minutes)| (name, at(minutes)))
            .collect();
        place_in_tree(
            candidates,
            needed,
            &three_leaves(),
            Some(limit),
            |_| false,
            |name| *name,
        )
        .map(|placed| {
            placed
                .into_iter()
                .map(|(name, start)| (name, (start - at(0)).num_minutes()))
                .collect()
        })
    }

    #[test]
    fn switch_limit_caps_the_leaves_a_placement_uses() {
        // n2 and n4 are busy: three leaves are needed for four nodes now.
        let candidates = [
            ("n1", 0),
            ("n3", 0),
            ("n5", 0),
            ("n6", 0),
            ("n2", 30),
            ("n4", 60),
        ];
        let any = sorted(place_limited(&candidates, 4, 3).unwrap());
        assert_eq!(any, ["n1", "n3", "n5", "n6"]);
        let two = place_limited(&candidates, 4, 2).unwrap();
        assert_eq!(sorted(two.clone()), ["n1", "n2", "n5", "n6"]);
        assert_eq!(two.iter().map(|(_, start)| *start).max(), Some(30));
        assert_eq!(place_limited(&candidates, 4, 1), Err(TopologyUnplaced));
    }

    /// Reference for `pick_on_few_leaves`: try every distinct start time in order.
    fn pick_on_few_leaves_by_scan<'a, T>(
        candidates: &[(T, DateTime<Utc>)],
        under: &[usize],
        required: &BTreeSet<usize>,
        needed: usize,
        limit: usize,
        tree: &TopologyTree,
        name_of: &impl Fn(&T) -> &'a str,
    ) -> Option<Vec<usize>> {
        let leaf_of = |i: usize| {
            tree.node_switch
                .get(name_of(&candidates[i].0))
                .map(String::as_str)
        };
        let required_leaves: BTreeSet<&str> = required.iter().filter_map(|&i| leaf_of(i)).collect();
        if required_leaves.len() > limit {
            return None;
        }
        let required_ready = required.iter().map(|&i| candidates[i].1).max();
        let mut times: Vec<DateTime<Utc>> = under.iter().map(|&i| candidates[i].1).collect();
        times.sort();
        times.dedup();
        for time in times {
            if required_ready.is_some_and(|ready| ready > time) {
                continue;
            }
            let mut by_leaf: HashMap<&str, Vec<usize>> = HashMap::new();
            for &i in under.iter().filter(|&&i| candidates[i].1 <= time) {
                if let Some(leaf) = leaf_of(i) {
                    by_leaf.entry(leaf).or_default().push(i);
                }
            }
            let mut others: Vec<(&str, usize)> = by_leaf
                .iter()
                .filter(|(leaf, _)| !required_leaves.contains(*leaf))
                .map(|(leaf, members)| (*leaf, members.len()))
                .collect();
            others.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
            let chosen: Vec<&str> = required_leaves
                .iter()
                .copied()
                .chain(others.iter().map(|(leaf, _)| *leaf))
                .take(limit)
                .collect();
            let pool: usize = chosen
                .iter()
                .map(|leaf| by_leaf.get(leaf).map_or(0, Vec::len))
                .sum();
            if pool < needed {
                continue;
            }
            let mut picked: Vec<usize> = required.iter().copied().collect();
            for &i in chosen
                .iter()
                .flat_map(|leaf| by_leaf.get(leaf).into_iter().flatten())
            {
                if picked.len() == needed {
                    break;
                }
                if !picked.contains(&i) {
                    picked.push(i);
                }
            }
            return Some(picked);
        }
        None
    }

    #[test]
    fn leaf_search_picks_what_a_scan_of_every_start_picks() {
        let tree = TopologyTree::from_switches(&[
            switch("l0", Some("n[0-3]"), None),
            switch("l1", Some("n[4-7]"), None),
            switch("l2", Some("n[8-11]"), None),
            switch("l3", Some("n[12-15]"), None),
            switch("l4", Some("n[16-19]"), None),
            switch("spine", None, Some("l0,l1,l2,l3,l4")),
        ]);
        let names: Vec<String> = (0..20).map(|n| format!("n{n}")).collect();
        let mut seed: u64 = 0x5eed;
        let mut next = |bound: usize| {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (seed >> 33) as usize % bound
        };
        fn name_of<'n>(name: &&'n str) -> &'n str {
            name
        }
        for _ in 0..3000 {
            let mut candidates: Vec<(&str, DateTime<Utc>)> = Vec::new();
            for name in &names {
                if next(5) != 0 {
                    candidates.push((name.as_str(), at(next(6) as i64)));
                }
            }
            candidates.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(b.0)));
            let under: Vec<usize> = (0..candidates.len()).collect();
            let mut required = BTreeSet::new();
            for _ in 0..next(3) {
                if !under.is_empty() {
                    required.insert(next(under.len()));
                }
            }
            let needed = (1 + next(candidates.len().max(1))).max(required.len());
            for limit in 1..=6 {
                assert_eq!(
                    pick_on_few_leaves(
                        &candidates,
                        &under,
                        &required,
                        needed,
                        limit,
                        &tree,
                        &name_of
                    ),
                    pick_on_few_leaves_by_scan(
                        &candidates,
                        &under,
                        &required,
                        needed,
                        limit,
                        &tree,
                        &name_of
                    ),
                    "{candidates:?} required {required:?} needed {needed} limit {limit}"
                );
            }
        }
    }

    /// b0 = n1-n4, b1 = n5-n8, b2 = n9-n12, b3 = n13-n16.
    fn four_blocks(sizes: &str) -> BlockTopology {
        let file = spur_core::topology::TopologyFile::parse_conf(&format!(
            "BlockName=b0 Nodes=n[1-4]\nBlockName=b1 Nodes=n[5-8]\n\
             BlockName=b2 Nodes=n[9-12]\nBlockName=b3 Nodes=n[13-16]\nBlockSizes={sizes}\n"
        ))
        .expect("valid blocks");
        match file.topologies.into_iter().next().map(|t| t.topology) {
            Some(Topology::Block(blocks)) => blocks,
            other => panic!("expected blocks, got {other:?}"),
        }
    }

    fn free_except(busy: &[&str]) -> Vec<(&'static str, i64)> {
        const NODES: [&str; 18] = [
            "n1", "n2", "n3", "n4", "n5", "n6", "n7", "n8", "n9", "n10", "n11", "n12", "n13",
            "n14", "n15", "n16", "u1", "u2",
        ];
        NODES
            .into_iter()
            .map(|n| (n, if busy.contains(&n) { 60 } else { 0 }))
            .collect()
    }

    fn block_place(
        candidates: &[(&'static str, i64)],
        needed: usize,
        blocks: &BlockTopology,
        required: &[&str],
    ) -> Result<Vec<(&'static str, i64)>, TopologyUnplaced> {
        let candidates = candidates
            .iter()
            .map(|&(name, minutes)| (name, at(minutes)))
            .collect();
        place_in_blocks(
            candidates,
            needed,
            blocks,
            BlockOptions::default(),
            |n| required.contains(n),
            |n| *n,
        )
        .map(|placed| {
            placed
                .into_iter()
                .map(|(name, start)| (name, (start - at(0)).num_minutes()))
                .collect()
        })
    }

    fn segment_place(
        busy: &[&str],
        needed: usize,
        sizes: &str,
        plan: SegmentPlan,
    ) -> Result<Vec<&'static str>, TopologyUnplaced> {
        let candidates = free_except(busy)
            .into_iter()
            .map(|(name, minutes)| (name, at(minutes)))
            .collect();
        place_in_blocks(
            candidates,
            needed,
            &four_blocks(sizes),
            BlockOptions {
                segments: Some(plan),
                whole_blocks: false,
            },
            |_| false,
            |n| *n,
        )
        .map(|placed| {
            let mut names: Vec<_> = placed.into_iter().map(|(name, _)| name).collect();
            names.sort();
            names
        })
    }

    fn plan(size: usize, spread: bool, consolidate: bool) -> SegmentPlan {
        SegmentPlan {
            size,
            spread,
            consolidate,
        }
    }

    fn blocks_used(names: &[&str]) -> BTreeSet<usize> {
        names
            .iter()
            .map(|n| (n[1..].parse::<usize>().unwrap() - 1) / 4)
            .collect()
    }

    #[test]
    fn exclusive_topology_only_uses_entirely_free_base_blocks() {
        let candidates = free_except(&["n1"])
            .into_iter()
            .map(|(name, minutes)| (name, at(minutes)))
            .collect();
        let options = BlockOptions {
            segments: None,
            whole_blocks: true,
        };
        let placed =
            place_in_blocks(candidates, 2, &four_blocks("4"), options, |_| false, |n| *n).unwrap();
        let names: Vec<&str> = placed.iter().map(|(name, _)| *name).collect();
        assert_eq!(
            blocks_used(&names),
            BTreeSet::from([1]),
            "b0 has a busy node"
        );
        assert!(placed.iter().all(|(_, start)| *start == at(0)));
    }

    #[test]
    fn segments_each_fill_their_own_block() {
        let placed = segment_place(&["n1"], 8, "4,8,16", plan(4, false, false)).unwrap();
        assert_eq!(placed.len(), 8);
        assert_eq!(blocks_used(&placed), BTreeSet::from([1, 2]), "{placed:?}");
        assert_eq!(
            segment_place(&[], 6, "4,8,16", plan(4, false, false)),
            Err(TopologyUnplaced),
            "6 nodes do not split into segments of 4"
        );
        let whole = segment_place(&[], 4, "4,8,16", plan(8, false, false)).unwrap();
        assert_eq!(
            blocks_used(&whole),
            BTreeSet::from([0]),
            "a segment as big as the job is ignored"
        );
    }

    #[test]
    fn spread_segments_never_share_a_base_block() {
        let packed = segment_place(&[], 4, "4", plan(2, false, false)).unwrap();
        assert_eq!(blocks_used(&packed).len(), 1);
        let spread = segment_place(&[], 4, "4", plan(2, true, false)).unwrap();
        assert_eq!(blocks_used(&spread).len(), 2, "{spread:?}");
    }

    #[test]
    fn consolidated_segments_stay_in_one_block_that_holds_the_job() {
        let loose = segment_place(&["n5"], 8, "4,8,16", plan(4, false, false)).unwrap();
        assert_eq!(blocks_used(&loose), BTreeSet::from([0, 2]));
        let together = segment_place(&["n5"], 8, "4,8,16", plan(4, false, true)).unwrap();
        assert_eq!(blocks_used(&together), BTreeSet::from([2, 3]));
    }

    #[test]
    fn consolidated_segments_try_each_block_that_holds_the_job() {
        // b0+b1 fits the job best, but b1's two free nodes hold no segment of 3.
        let placed = segment_place(&["n7", "n8", "n9"], 6, "4,8", plan(3, false, true)).unwrap();
        assert_eq!(blocks_used(&placed), BTreeSet::from([2, 3]), "{placed:?}");
    }

    /// Reference for `place_in_blocks`: try every distinct start time in order.
    fn place_in_blocks_by_scan<'a, T>(
        candidates: Vec<(T, DateTime<Utc>)>,
        needed_nodes: usize,
        blocks: &BlockTopology,
        options: BlockOptions,
        required: impl Fn(&T) -> bool,
        name_of: impl Fn(&T) -> &'a str,
    ) -> Result<Vec<(T, DateTime<Utc>)>, TopologyUnplaced> {
        let index: HashMap<&str, usize> = blocks
            .order
            .iter()
            .enumerate()
            .map(|(i, name)| (name.as_str(), i))
            .collect();
        let bblock_of: Vec<Option<usize>> = candidates
            .iter()
            .map(|(item, _)| {
                blocks
                    .tree
                    .node_switch
                    .get(name_of(item))
                    .and_then(|block| index.get(block.as_str()).copied())
            })
            .collect();
        let required_ids: BTreeSet<usize> = candidates
            .iter()
            .enumerate()
            .filter(|(_, (item, _))| required(item))
            .map(|(i, _)| i)
            .collect();
        if required_ids.iter().any(|&i| bblock_of[i].is_none()) || required_ids.len() > needed_nodes
        {
            return Err(TopologyUnplaced);
        }
        let segments = options
            .segments
            .filter(|plan| plan.size > 0 && plan.size < needed_nodes);
        if segments
            .is_some_and(|plan| !needed_nodes.is_multiple_of(plan.size) || !required_ids.is_empty())
        {
            return Err(TopologyUnplaced);
        }
        let levels = BlockLevels::new(blocks, needed_nodes);
        let required_ready = required_ids.iter().map(|&i| candidates[i].1).max();
        let mut times: Vec<DateTime<Utc>> = bblock_of
            .iter()
            .zip(&candidates)
            .filter(|(block, _)| block.is_some())
            .map(|(_, (_, start))| *start)
            .collect();
        times.sort();
        times.dedup();
        for time in times {
            if required_ready.is_some_and(|ready| ready > time) {
                continue;
            }
            let mut available: Vec<Vec<usize>> = vec![Vec::new(); blocks.order.len()];
            for (i, block) in bblock_of.iter().enumerate() {
                if let Some(block) = block.filter(|_| candidates[i].1 <= time) {
                    available[block].push(i);
                }
            }
            if options.whole_blocks {
                for (name, nodes) in blocks.order.iter().zip(&mut available) {
                    if blocks.tree.switches.get(name).map(|sw| sw.nodes.len()) != Some(nodes.len())
                    {
                        nodes.clear();
                    }
                }
            }
            let picked = match segments {
                Some(plan) => {
                    let segment_levels = BlockLevels::new(blocks, plan.size);
                    let Some(picked) =
                        place_segments(plan, &levels, &segment_levels, available, needed_nodes)
                    else {
                        continue;
                    };
                    picked
                }
                None => {
                    let Some(group) =
                        levels.best_group(&available, &required_ids, &bblock_of, needed_nodes)
                    else {
                        continue;
                    };
                    levels.pick_in_group(group, &available, &required_ids, &bblock_of, needed_nodes)
                }
            };
            let picked: BTreeSet<usize> = picked.into_iter().collect();
            let (mut first, mut rest): (Vec<_>, Vec<_>) = candidates
                .into_iter()
                .enumerate()
                .filter(|(i, _)| picked.contains(i))
                .partition(|(i, _)| required_ids.contains(i));
            first.append(&mut rest);
            return Ok(first.into_iter().map(|(_, candidate)| candidate).collect());
        }
        Err(TopologyUnplaced)
    }

    /// Seeded block topologies: 5 base blocks of 3 nodes (`n0`-`n14`, the
    /// last level partial) under varied `block_sizes`, and 6 of 4 nodes, each
    /// with one node outside every block. Nodes have a few distinct starts,
    /// some are required, half the jobs are in segments, and some use only
    /// whole base blocks.
    fn random_block_cases(
        mut check: impl FnMut(&BlockTopology, &[(&str, DateTime<Utc>)], usize, &[&str], BlockOptions),
    ) {
        let names: Vec<String> = (0..25).map(|n| format!("n{n}")).collect();
        let mut seed: u64 = 0xb10c;
        let mut next = |bound: usize| {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (seed >> 33) as usize % bound
        };
        let shapes = [(5, 3, "3"), (5, 3, "3,6"), (5, 3, "3,12"), (5, 3, "3,6,12")];
        for (count, size, sizes) in shapes.into_iter().chain([(6, 4, "4,8")]) {
            let conf: String = (0..count)
                .map(|b| {
                    let first = b * size;
                    format!("BlockName=b{b} Nodes=n[{first}-{}]\n", first + size - 1)
                })
                .chain(std::iter::once(format!("BlockSizes={sizes}\n")))
                .collect();
            let file = spur_core::topology::TopologyFile::parse_conf(&conf).expect("valid blocks");
            let Some(Topology::Block(blocks)) =
                file.topologies.into_iter().next().map(|t| t.topology)
            else {
                panic!("expected blocks");
            };
            for _ in 0..800 {
                let mut candidates: Vec<(&str, DateTime<Utc>)> = Vec::new();
                for name in &names[..=count * size] {
                    if next(6) != 0 {
                        candidates.push((name.as_str(), at(next(5) as i64 * 10)));
                    }
                }
                candidates.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(b.0)));
                let mut required: Vec<&str> = Vec::new();
                for _ in 0..next(3) {
                    if !candidates.is_empty() {
                        required.push(candidates[next(candidates.len())].0);
                    }
                }
                let needed = 1 + next(12);
                let segments = (next(2) == 0).then(|| SegmentPlan {
                    size: 1 + next(needed),
                    spread: next(2) == 0,
                    consolidate: next(2) == 0,
                });
                if segments.is_some() && next(2) == 0 {
                    required.clear();
                }
                let options = BlockOptions {
                    segments,
                    whole_blocks: next(3) == 0,
                };
                check(&blocks, &candidates, needed, &required, options);
            }
        }
    }

    fn name_of_str<'n>(name: &&'n str) -> &'n str {
        name
    }

    #[test]
    fn block_search_places_as_a_scan_of_every_start_would() {
        random_block_cases(|blocks, candidates, needed, required, options| {
            let is_required = |name: &&str| required.contains(name);
            assert_eq!(
                place_in_blocks(
                    candidates.to_vec(),
                    needed,
                    blocks,
                    options,
                    is_required,
                    name_of_str
                ),
                place_in_blocks_by_scan(
                    candidates.to_vec(),
                    needed,
                    blocks,
                    options,
                    is_required,
                    name_of_str
                ),
                "{candidates:?} needed {needed} required {required:?} {options:?} sizes {:?}",
                blocks.block_sizes
            );
        });
    }

    #[test]
    fn block_fit_never_turns_off_as_time_passes() {
        random_block_cases(|blocks, candidates, needed, required, options| {
            let is_required = |name: &&str| required.contains(name);
            let Ok(search) = BlockSearch::new(
                candidates,
                needed,
                blocks,
                options,
                is_required,
                name_of_str,
            ) else {
                return;
            };
            let fits: Vec<bool> = search
                .distinct_starts()
                .into_iter()
                .map(|time| search.fits_at(time))
                .collect();
            assert!(
                fits.windows(2).all(|pair| pair[0] <= pair[1]),
                "{fits:?} for {candidates:?} needed {needed} required {required:?} {options:?} \
                 sizes {:?}",
                blocks.block_sizes
            );
        });
    }

    #[test]
    fn block_job_fits_in_the_best_fitting_base_block() {
        let blocks = four_blocks("4,8,16");
        let placed = block_place(&free_except(&[]), 4, &blocks, &[]).unwrap();
        assert_eq!(sorted(placed), ["n1", "n2", "n3", "n4"]);
        let placed = block_place(&free_except(&["n8"]), 3, &blocks, &[]).unwrap();
        assert_eq!(
            sorted(placed),
            ["n5", "n6", "n7"],
            "fewest free nodes that fit"
        );
    }

    #[test]
    fn block_job_uses_the_smallest_level_and_never_splits_it() {
        let blocks = four_blocks("4,8,16");
        // Six nodes need the 8-node level: (b0,b1) or (b2,b3), never b1+b2.
        let busy = ["n1", "n2"];
        let placed = sorted(block_place(&free_except(&busy), 6, &blocks, &[]).unwrap());
        assert_eq!(placed.len(), 6);
        assert!(
            placed
                .iter()
                .all(|n| ["n3", "n4", "n5", "n6", "n7", "n8"].contains(n)),
            "{placed:?}"
        );
        let busy = ["n1", "n2", "n3", "n4", "n13", "n14", "n15", "n16"];
        let placed = block_place(&free_except(&busy), 6, &blocks, &[]).unwrap();
        let latest = placed.iter().map(|(_, start)| *start).max();
        assert_eq!(latest, Some(60), "waits instead of b1+b2");
        let first_half = ["n1", "n2", "n3", "n4", "n5", "n6", "n7", "n8"];
        let names = sorted(placed);
        let in_first: Vec<bool> = names.iter().map(|n| first_half.contains(n)).collect();
        assert!(
            in_first.iter().all(|&x| x) || in_first.iter().all(|&x| !x),
            "{names:?}"
        );
    }

    #[test]
    fn block_job_beyond_the_largest_level_uses_the_whole_topology() {
        let blocks = four_blocks("4,8");
        let busy = ["n1", "n2", "n3", "n4", "n5"];
        let placed = sorted(block_place(&free_except(&busy), 10, &blocks, &[]).unwrap());
        assert_eq!(placed.len(), 10);
        assert!(placed.iter().all(|n| !n.starts_with('u')), "{placed:?}");
    }

    fn base_blocks_of(placed: &[(&'static str, i64)]) -> BTreeSet<usize> {
        placed
            .iter()
            .map(|(name, _)| (name[1..].parse::<usize>().expect("node number") - 1) / 4)
            .collect()
    }

    #[test]
    fn block_job_spans_at_most_its_size_over_the_smaller_block_size() {
        // Sizes skip a doubling, as Slurm's 30,120: 8 nodes use the 16-node
        // level but at most ceil(8 / 4) = 2 of its base blocks.
        let blocks = four_blocks("4,16");
        let busy = ["n1", "n2", "n5", "n6", "n9", "n10", "n13", "n14"];
        let placed = block_place(&free_except(&busy), 8, &blocks, &[]).unwrap();
        let latest = placed.iter().map(|(_, start)| *start).max();
        assert_eq!(
            latest,
            Some(60),
            "waits rather than spreading over 4 blocks"
        );
        assert_eq!(base_blocks_of(&placed).len(), 2, "{placed:?}");
    }

    #[test]
    fn required_nodes_beyond_the_smaller_block_limit_never_fit() {
        let blocks = four_blocks("4,16");
        assert_eq!(
            block_place(&free_except(&[]), 8, &blocks, &["n1", "n5", "n9"]),
            Err(TopologyUnplaced)
        );
    }

    #[test]
    fn a_job_past_the_only_block_size_spans_few_racks() {
        // 8 racks of 18 with 5 free in each: a 36-node job waits for 2 racks
        // instead of starting across all 8, as in Slurm.
        let names: Vec<String> = (0..8)
            .flat_map(|r| (1..=18).map(move |n| format!("r{r}n{n}")))
            .collect();
        let conf: String = (0..8)
            .map(|r| format!("BlockName=b{r} Nodes=r{r}n[1-18]\n"))
            .chain(std::iter::once("BlockSizes=18\n".to_string()))
            .collect();
        let file = spur_core::topology::TopologyFile::parse_conf(&conf).expect("valid blocks");
        let Some(Topology::Block(blocks)) = file.topologies.into_iter().next().map(|t| t.topology)
        else {
            panic!("expected blocks");
        };
        let candidates: Vec<(&str, DateTime<Utc>)> = names
            .iter()
            .map(|name| {
                let n: usize = name.split('n').nth(1).unwrap().parse().unwrap();
                (name.as_str(), at(if n <= 5 { 0 } else { 60 }))
            })
            .collect();
        fn name_of<'n>(name: &&'n str) -> &'n str {
            name
        }
        let placed = place_in_blocks(
            candidates,
            36,
            &blocks,
            BlockOptions::default(),
            |_| false,
            name_of,
        )
        .unwrap();
        assert_eq!(placed.iter().map(|(_, start)| *start).max(), Some(at(60)));
        let racks: BTreeSet<&str> = placed.iter().map(|(name, _)| &name[..2]).collect();
        assert_eq!(racks.len(), 2, "{racks:?}");
    }

    #[test]
    fn block_levels_stop_at_the_first_that_holds_every_block() {
        // As in Slurm, levels beyond the one holding all four blocks are dropped.
        let blocks = four_blocks("4,8,16,32,64");
        assert_eq!(blocks.level_units(), [1, 2, 4]);
        let placed = sorted(block_place(&free_except(&[]), 12, &blocks, &[]).unwrap());
        let used: BTreeSet<&str> = placed
            .iter()
            .map(|n| &blocks.tree.node_switch[*n][..])
            .collect();
        assert_eq!(used.len(), 3, "whole base blocks: {placed:?}");
        let whole = sorted(block_place(&free_except(&[]), 16, &blocks, &[]).unwrap());
        assert_eq!(whole.len(), 16);
    }

    #[test]
    fn block_placement_ignores_nodes_outside_every_block() {
        let blocks = four_blocks("4");
        let only_outside = [("u1", 0), ("u2", 0)];
        assert_eq!(
            block_place(&only_outside, 1, &blocks, &[]),
            Err(TopologyUnplaced)
        );
        assert_eq!(
            block_place(&free_except(&[]), 1, &blocks, &["u1"]),
            Err(TopologyUnplaced)
        );
    }

    #[test]
    fn block_placement_keeps_required_nodes_in_one_block() {
        let blocks = four_blocks("4,8");
        let placed = block_place(&free_except(&[]), 6, &blocks, &["n10"]).unwrap();
        assert_eq!(placed[0].0, "n10");
        assert!(sorted(placed)
            .iter()
            .all(|n| ["n9", "n10", "n11", "n12", "n13", "n14", "n15", "n16"].contains(n)));
        assert_eq!(
            block_place(&free_except(&[]), 4, &blocks, &["n1", "n9"]),
            Err(TopologyUnplaced)
        );
    }

    #[test]
    fn only_enforced_trees_constrain_placement() {
        let named = |topology: Topology, enforced: bool| NamedTopology {
            name: "t".into(),
            cluster_default: true,
            topology,
            enforced,
        };
        let tree = named(Topology::Tree(enforced(true)), true);
        assert!(enforced_tree(&tree, false, false).is_some());
        assert!(
            enforced_tree(&tree, true, false).is_none(),
            "TopoOptional without --switches"
        );
        assert!(enforced_tree(&tree, true, true).is_some());
        assert!(
            enforced_tree(&named(Topology::Tree(enforced(true)), false), false, true).is_none()
        );
        assert!(enforced_tree(&named(Topology::Flat, true), false, true).is_none());
    }

    #[test]
    fn single_node_job_is_unchanged() {
        let input = [
            ("node003", 0),
            ("node001", 0),
            ("node004", 0),
            ("node002", 0),
        ];
        let topology = blocks(4, 2);
        assert_eq!(
            names(&order(&input, 1, Some("block"), Some(&topology))),
            ["node003", "node001", "node004", "node002"]
        );
    }

    #[test]
    fn no_topology_is_unchanged() {
        let input = [("node001", 0), ("node003", 0), ("node002", 0)];
        assert_eq!(
            names(&order(&input, 2, Some("tree"), None)),
            ["node001", "node003", "node002"]
        );
    }

    #[test]
    fn non_locality_requests_are_unchanged() {
        let input = [("node001", 0), ("node003", 0), ("node002", 0)];
        let topology = tree();
        for request in [None, Some("none"), Some("TREE"), Some("dragonfly")] {
            assert_eq!(
                names(&order(&input, 2, request, Some(&topology))),
                ["node001", "node003", "node002"],
                "{request:?}"
            );
        }
    }

    #[test]
    fn tree_prefers_one_switch_and_keeps_leftovers_in_order() {
        let input = [
            ("node001", 0),
            ("node003", 0),
            ("node002", 0),
            ("node004", 0),
            ("node005", 0),
        ];
        let topology = tree();
        assert_eq!(
            names(&order(&input, 2, Some("tree"), Some(&topology))),
            ["node003", "node004", "node001", "node002", "node005"]
        );
    }

    #[test]
    fn block_prefers_one_block_with_name_ordered_ties() {
        let input = [
            ("node001", 0),
            ("node003", 0),
            ("node004", 0),
            ("node002", 0),
        ];
        let topology = blocks(4, 2);
        assert_eq!(
            names(&order(&input, 2, Some("block"), Some(&topology))),
            ["node001", "node002", "node003", "node004"]
        );
    }

    #[test]
    fn spanning_switches_keeps_group_and_leftover_order() {
        let input = [
            ("node005", 0),
            ("node001", 0),
            ("node003", 0),
            ("node002", 0),
            ("node004", 0),
        ];
        let topology = tree();
        assert_eq!(
            names(&order(&input, 4, Some("tree"), Some(&topology))),
            ["node005", "node003", "node004", "node001", "node002"]
        );
    }

    #[test]
    fn later_start_is_never_promoted_past_the_earliest_window() {
        let topology = blocks(3, 2);
        assert_eq!(
            order(
                &[("node001", 0), ("node003", 0), ("node002", 10)],
                2,
                Some("block"),
                Some(&topology),
            ),
            [("node001", 0), ("node003", 0), ("node002", 10)]
        );
        assert_eq!(
            order(
                &[("node001", 0), ("node003", 0), ("node002", 0)],
                2,
                Some("block"),
                Some(&topology),
            ),
            [("node001", 0), ("node002", 0), ("node003", 0)]
        );
    }

    #[test]
    fn unknown_nodes_do_not_form_a_locality_group() {
        let topology = tree();
        assert_eq!(
            names(&order(
                &[("u0", 0), ("u1", 0), ("node001", 0), ("node002", 0)],
                2,
                Some("tree"),
                Some(&topology),
            )),
            ["node001", "node002", "u0", "u1"]
        );
        assert_eq!(
            names(&order(
                &[("u0", 0), ("node001", 0), ("u1", 0)],
                2,
                Some("tree"),
                Some(&topology),
            )),
            ["node001", "u0", "u1"]
        );
    }

    #[test]
    fn zero_needed_nodes_is_unchanged() {
        let input = [("node003", 0), ("node001", 0)];
        let topology = tree();
        assert_eq!(
            names(&order(&input, 0, Some("tree"), Some(&topology))),
            ["node003", "node001"]
        );
    }

    #[test]
    fn too_few_candidates_is_unchanged() {
        let input = [("node003", 0), ("node001", 0)];
        let topology = tree();
        assert_eq!(
            names(&order(&input, 3, Some("tree"), Some(&topology))),
            ["node003", "node001"]
        );
    }
}
