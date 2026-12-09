// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Topology-aware ordering of placement candidates.

use std::collections::{BTreeSet, HashMap};

use chrono::{DateTime, Utc};
use spur_core::topology::{wants_locality, NamedTopology, Topology, TopologyTree};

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
