// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! `scontrol show topology [topology_name] [unit=NAME] [node=NAME]`, in Slurm's format.

use std::collections::{BTreeSet, HashMap};

use anyhow::{bail, Context, Result};
use spur_proto::proto::{GetTopologiesResponse, TopologyInfo, TopologySwitchInfo};

/// What `scontrol show topology` was asked for.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct TopologyQuery {
    pub topology: Option<String>,
    pub unit: Option<String>,
    pub nodes: Option<String>,
    /// `nodes`, expanded while parsing so a bad list fails before connecting.
    pub node_set: BTreeSet<String>,
}

impl TopologyQuery {
    /// Slurm accepts the topology name and the filters in any order. Filter
    /// keys match as Slurm's do: any case-insensitive prefix of `node`/`nodes`,
    /// or of `switch`/`block`/`ring`/`unit` for a unit name.
    pub fn parse<'a>(args: impl IntoIterator<Item = &'a str>) -> Result<Self> {
        let mut query = Self::default();
        for arg in args {
            let target = match arg.split_once('=') {
                Some((key, value)) if ["node", "nodes"].iter().any(|w| abbreviates(key, w)) => {
                    (&mut query.nodes, value)
                }
                Some((key, value))
                    if ["switch", "block", "ring", "unit"]
                        .iter()
                        .any(|w| abbreviates(key, w)) =>
                {
                    (&mut query.unit, value)
                }
                Some((key, _)) => bail!("show topology: unknown filter '{key}'"),
                None => (&mut query.topology, arg),
            };
            if target.0.replace(target.1.to_string()).is_some() {
                bail!("show topology: '{arg}' repeats an argument");
            }
        }
        if let Some(nodes) = &query.nodes {
            query.node_set = spur_core::hostlist::expand(nodes)
                .with_context(|| format!("show topology: invalid node list '{nodes}'"))?
                .into_iter()
                .collect();
        }
        Ok(query)
    }
}

fn abbreviates(key: &str, word: &str) -> bool {
    !key.is_empty()
        && word
            .get(..key.len())
            .is_some_and(|w| w.eq_ignore_ascii_case(key))
}

pub async fn show(controller: &str, query: &TopologyQuery) -> Result<()> {
    let channel = crate::authclient::connect(controller)
        .await
        .context("failed to connect to spurctld")?;
    let mut client = spur_proto::controller_client(channel);
    let mut request = tonic::Request::new(());
    request.set_timeout(std::time::Duration::from_secs(30));
    let response = client
        .get_topologies(request)
        .await
        .context("failed to get topologies (requires controller support)")?
        .into_inner();
    let (out, diagnostic) = render(&response, query)?;
    print!("{out}");
    if let Some(diagnostic) = diagnostic {
        eprintln!("{diagnostic}");
    }
    Ok(())
}

/// Records of the selected topology, plus Slurm's stderr diagnostic when
/// nothing matches. Like Slurm, an empty result is not an error.
pub fn render(
    response: &GetTopologiesResponse,
    query: &TopologyQuery,
) -> Result<(String, Option<String>)> {
    let topology = select(response, query.topology.as_deref())?;
    let wanted = &query.node_set;
    let matches = |name: &str, have: &BTreeSet<String>| -> bool {
        if query.unit.as_deref().is_some_and(|unit| unit != name) {
            return false;
        }
        wanted.is_subset(have)
    };

    let mut out = String::new();
    let (records, unit_kind) = match topology.kind.as_str() {
        "tree" => {
            let below = nodes_below(&topology.switches);
            for sw in &topology.switches {
                let nodes = &below[sw.name.as_str()];
                if !matches(&sw.name, nodes) {
                    continue;
                }
                out.push_str(&format!(
                    "SwitchName={} Level={} LinkSpeed={}",
                    sw.name, sw.level, sw.link_speed
                ));
                if !nodes.is_empty() {
                    let nodes: Vec<String> = nodes.iter().cloned().collect();
                    out.push_str(&format!(" Nodes={}", spur_core::hostlist::compress(&nodes)));
                }
                if !sw.switches.is_empty() {
                    out.push_str(&format!(" Switches={}", sw.switches));
                }
                out.push('\n');
            }
            (topology.switches.len(), "switch")
        }
        "block" => {
            for block in topology.blocks.iter().filter(|b| {
                let have = spur_core::hostlist::expand(&b.nodes)
                    .unwrap_or_default()
                    .into_iter()
                    .collect();
                matches(&b.name, &have)
            }) {
                let kind = if block.aggregated {
                    "AggregatedBlock"
                } else {
                    "BlockName"
                };
                out.push_str(&format!(
                    "{kind}={} BlockIndex={} Nodes={} BlockSize={}\n",
                    block.name, block.index, block.nodes, block.size
                ));
            }
            (topology.blocks.len(), "block")
        }
        _ => (0, "unit"),
    };
    if records == 0 {
        return Ok((out, Some("No topology information available".into())));
    }
    if !out.is_empty() {
        return Ok((out, None));
    }
    let mut diagnostic = format!("Topology information contains no {unit_kind}");
    if let Some(unit) = &query.unit {
        diagnostic.push_str(&format!(" named {unit}"));
    }
    if let Some(nodes) = &query.nodes {
        diagnostic.push_str(&format!(" with nodes {nodes}"));
    }
    Ok((out, Some(diagnostic)))
}

/// Every node at or below each switch, as Slurm prints it. The controller sends
/// only directly attached nodes; a switch's level is above its children's, so
/// visiting switches by ascending level sees every child first.
fn nodes_below(switches: &[TopologySwitchInfo]) -> HashMap<&str, BTreeSet<String>> {
    let mut order: Vec<&TopologySwitchInfo> = switches.iter().collect();
    order.sort_by_key(|sw| sw.level);
    let mut below: HashMap<&str, BTreeSet<String>> = HashMap::new();
    for sw in order {
        let mut nodes: BTreeSet<String> = spur_core::hostlist::expand(&sw.nodes)
            .unwrap_or_default()
            .into_iter()
            .collect();
        for child in spur_core::hostlist::expand(&sw.switches).unwrap_or_default() {
            if let Some(child_nodes) = below.get(child.as_str()) {
                nodes.extend(child_nodes.iter().cloned());
            }
        }
        below.insert(&sw.name, nodes);
    }
    below
}

fn select<'a>(response: &'a GetTopologiesResponse, name: Option<&str>) -> Result<&'a TopologyInfo> {
    let found = match name {
        Some(name) => response.topologies.iter().find(|t| t.name == name),
        None => response.topologies.iter().find(|t| t.cluster_default),
    };
    match (found, name) {
        (Some(topology), _) => Ok(topology),
        (None, Some(name)) => bail!("show topology: no topology named '{name}'"),
        (None, None) => bail!("show topology: the controller reported no topologies"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use spur_proto::proto::{TopologyBlockInfo, TopologySwitchInfo};

    fn response() -> GetTopologiesResponse {
        GetTopologiesResponse {
            revision: "abc".into(),
            topologies: vec![
                TopologyInfo {
                    name: "ib".into(),
                    kind: "tree".into(),
                    cluster_default: true,
                    enforced: true,
                    switches: vec![
                        TopologySwitchInfo {
                            name: "s0".into(),
                            level: 0,
                            nodes: "tux[0-1]".into(),
                            switches: String::new(),
                            link_speed: 1,
                        },
                        TopologySwitchInfo {
                            name: "s1".into(),
                            level: 0,
                            nodes: "tux[2-3]".into(),
                            switches: String::new(),
                            link_speed: 1,
                        },
                        TopologySwitchInfo {
                            name: "s2".into(),
                            level: 1,
                            nodes: String::new(),
                            switches: "s[0-1]".into(),
                            link_speed: 1800,
                        },
                    ],
                    blocks: vec![],
                },
                TopologyInfo {
                    name: "rack".into(),
                    kind: "block".into(),
                    blocks: vec![
                        TopologyBlockInfo {
                            name: "b0".into(),
                            index: 0,
                            nodes: "tux[0-1]".into(),
                            size: 2,
                            aggregated: false,
                        },
                        TopologyBlockInfo {
                            name: "b1".into(),
                            index: 1,
                            nodes: "tux[2-3]".into(),
                            size: 2,
                            aggregated: false,
                        },
                        TopologyBlockInfo {
                            name: "b[0-1]".into(),
                            index: 2,
                            nodes: "tux[0-3]".into(),
                            size: 4,
                            aggregated: true,
                        },
                    ],
                    ..Default::default()
                },
                TopologyInfo {
                    name: "none".into(),
                    kind: "flat".into(),
                    ..Default::default()
                },
            ],
        }
    }

    fn query(args: &[&str]) -> TopologyQuery {
        TopologyQuery::parse(args.iter().copied()).expect("valid query")
    }

    #[test]
    fn prints_the_default_tree_in_slurm_format() {
        let (out, diagnostic) = render(&response(), &query(&[])).unwrap();
        assert_eq!(
            out,
            "SwitchName=s0 Level=0 LinkSpeed=1 Nodes=tux[0-1]\n\
             SwitchName=s1 Level=0 LinkSpeed=1 Nodes=tux[2-3]\n\
             SwitchName=s2 Level=1 LinkSpeed=1800 Nodes=tux[0-3] Switches=s[0-1]\n"
        );
        assert_eq!(diagnostic, None);
    }

    #[test]
    fn prints_a_named_block_topology() {
        let (out, _) = render(&response(), &query(&["rack"])).unwrap();
        assert_eq!(
            out,
            "BlockName=b0 BlockIndex=0 Nodes=tux[0-1] BlockSize=2\n\
             BlockName=b1 BlockIndex=1 Nodes=tux[2-3] BlockSize=2\n\
             AggregatedBlock=b[0-1] BlockIndex=2 Nodes=tux[0-3] BlockSize=4\n"
        );
        let (out, _) = render(&response(), &query(&["rack", "node=tux[1-2]"])).unwrap();
        assert_eq!(
            out,
            "AggregatedBlock=b[0-1] BlockIndex=2 Nodes=tux[0-3] BlockSize=4\n"
        );
    }

    #[test]
    fn filters_by_unit_and_by_nodes() {
        let (out, _) = render(&response(), &query(&["unit=s1"])).unwrap();
        assert_eq!(out, "SwitchName=s1 Level=0 LinkSpeed=1 Nodes=tux[2-3]\n");
        let (out, _) = render(&response(), &query(&["node=tux[2-3]"])).unwrap();
        assert!(
            out.starts_with("SwitchName=s1 ") && out.contains("SwitchName=s2 "),
            "{out}"
        );
        assert!(!out.contains("SwitchName=s0"), "{out}");
        let (out, diagnostic) = render(&response(), &query(&["node=tux9", "unit=s0"])).unwrap();
        assert!(out.is_empty());
        assert_eq!(
            diagnostic.as_deref(),
            Some("Topology information contains no switch named s0 with nodes tux9")
        );
    }

    #[test]
    fn a_switch_lists_every_node_below_it_once() {
        let switch = |name: &str, level, nodes: &str, switches: &str| TopologySwitchInfo {
            name: name.into(),
            level,
            nodes: nodes.into(),
            switches: switches.into(),
            link_speed: 1,
        };
        let response = GetTopologiesResponse {
            topologies: vec![TopologyInfo {
                name: "ib".into(),
                kind: "tree".into(),
                cluster_default: true,
                // Redundant uplinks: both spines and the core share leaf1.
                switches: vec![
                    switch("leaf0", 0, "n[0-1]", ""),
                    switch("leaf1", 0, "n[2-3]", ""),
                    switch("spine0", 1, "", "leaf[0-1]"),
                    switch("spine1", 1, "n9", "leaf1"),
                    switch("core", 2, "", "spine[0-1]"),
                ],
                ..Default::default()
            }],
            ..Default::default()
        };
        let (out, _) = render(&response, &query(&[])).unwrap();
        assert_eq!(
            out,
            "SwitchName=leaf0 Level=0 LinkSpeed=1 Nodes=n[0-1]\n\
             SwitchName=leaf1 Level=0 LinkSpeed=1 Nodes=n[2-3]\n\
             SwitchName=spine0 Level=1 LinkSpeed=1 Nodes=n[0-3] Switches=leaf[0-1]\n\
             SwitchName=spine1 Level=1 LinkSpeed=1 Nodes=n[2-3,9] Switches=leaf1\n\
             SwitchName=core Level=2 LinkSpeed=1 Nodes=n[0-3,9] Switches=spine[0-1]\n"
        );
        let (out, _) = render(&response, &query(&["node=n[1-2]"])).unwrap();
        assert_eq!(
            out.lines()
                .map(|l| l.split(' ').next().unwrap())
                .collect::<Vec<_>>(),
            ["SwitchName=spine0", "SwitchName=core"]
        );
    }

    #[test]
    fn flat_topology_has_no_records() {
        let (out, diagnostic) = render(&response(), &query(&["none"])).unwrap();
        assert!(out.is_empty());
        assert_eq!(
            diagnostic.as_deref(),
            Some("No topology information available")
        );
    }

    #[test]
    fn unknown_topology_and_bad_arguments_fail() {
        assert!(render(&response(), &query(&["missing"])).is_err());
        assert!(TopologyQuery::parse(["a", "b"]).is_err());
        assert!(TopologyQuery::parse(["x=1"]).is_err());
        assert!(TopologyQuery::parse(["=1"]).is_err());
        assert!(TopologyQuery::parse(["unitx=s0"]).is_err());
        assert!(TopologyQuery::parse(["unit=s0", "switch=s1"]).is_err());
        assert_eq!(
            query(&["Unit=s0", "rack", "NODE=n1"]),
            TopologyQuery {
                topology: Some("rack".into()),
                unit: Some("s0".into()),
                nodes: Some("n1".into()),
                node_set: BTreeSet::from(["n1".to_string()]),
            }
        );
    }

    #[test]
    fn filter_keys_accept_slurm_aliases_and_abbreviations() {
        for key in ["switch", "block", "ring", "unit", "SW", "b", "u"] {
            assert_eq!(
                query(&[&format!("{key}=s1")]).unit.as_deref(),
                Some("s1"),
                "{key}"
            );
        }
        for key in ["node", "nodes", "Nodes", "n", "no"] {
            assert_eq!(
                query(&[&format!("{key}=tux1")]).nodes.as_deref(),
                Some("tux1"),
                "{key}"
            );
        }
        let (out, _) = render(&response(), &query(&["switch=s1"])).unwrap();
        assert_eq!(out, "SwitchName=s1 Level=0 LinkSpeed=1 Nodes=tux[2-3]\n");
    }

    #[test]
    fn a_malformed_node_list_fails_while_parsing() {
        let error = TopologyQuery::parse(["node=n[3-1]"])
            .unwrap_err()
            .to_string();
        assert!(error.contains("invalid node list 'n[3-1]'"), "{error}");
    }
}
