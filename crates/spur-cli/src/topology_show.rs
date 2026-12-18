// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! `scontrol show topology [topology_name] [unit=NAME] [node=NAME]`, in Slurm's format.

use std::collections::BTreeSet;

use anyhow::{bail, Context, Result};
use spur_proto::proto::{GetTopologiesResponse, TopologyInfo};

/// What `scontrol show topology` was asked for.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct TopologyQuery {
    pub topology: Option<String>,
    pub unit: Option<String>,
    pub nodes: Option<String>,
}

impl TopologyQuery {
    /// Slurm accepts the topology name and `unit=`/`node=` filters in any order.
    pub fn parse<'a>(args: impl IntoIterator<Item = &'a str>) -> Result<Self> {
        let mut query = Self::default();
        for arg in args {
            let target = match arg.split_once('=') {
                Some((key, value)) if key.eq_ignore_ascii_case("unit") => (&mut query.unit, value),
                Some((key, value)) if key.eq_ignore_ascii_case("node") => (&mut query.nodes, value),
                Some((key, _)) => bail!("show topology: unknown filter '{key}'"),
                None => (&mut query.topology, arg),
            };
            if target.0.replace(target.1.to_string()).is_some() {
                bail!("show topology: '{arg}' repeats an argument");
            }
        }
        Ok(query)
    }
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
    let wanted: BTreeSet<String> = match &query.nodes {
        Some(nodes) => spur_core::hostlist::expand(nodes)
            .with_context(|| format!("invalid node list '{nodes}'"))?
            .into_iter()
            .collect(),
        None => BTreeSet::new(),
    };
    let matches = |name: &str, nodes: &str| -> bool {
        if query.unit.as_deref().is_some_and(|unit| unit != name) {
            return false;
        }
        if wanted.is_empty() {
            return true;
        }
        let have: BTreeSet<String> = spur_core::hostlist::expand(nodes)
            .unwrap_or_default()
            .into_iter()
            .collect();
        wanted.is_subset(&have)
    };

    let mut out = String::new();
    let (records, unit_kind) = match topology.kind.as_str() {
        "tree" => {
            for sw in topology
                .switches
                .iter()
                .filter(|sw| matches(&sw.name, &sw.nodes))
            {
                out.push_str(&format!(
                    "SwitchName={} Level={} LinkSpeed=1",
                    sw.name, sw.level
                ));
                if !sw.nodes.is_empty() {
                    out.push_str(&format!(" Nodes={}", sw.nodes));
                }
                if !sw.switches.is_empty() {
                    out.push_str(&format!(" Switches={}", sw.switches));
                }
                out.push('\n');
            }
            (topology.switches.len(), "switch")
        }
        "block" => {
            for block in topology
                .blocks
                .iter()
                .filter(|b| matches(&b.name, &b.nodes))
            {
                out.push_str(&format!(
                    "BlockName={} BlockIndex={} Nodes={} BlockSize={}\n",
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
                        },
                        TopologySwitchInfo {
                            name: "s1".into(),
                            level: 0,
                            nodes: "tux[2-3]".into(),
                            switches: String::new(),
                        },
                        TopologySwitchInfo {
                            name: "s2".into(),
                            level: 1,
                            nodes: "tux[0-3]".into(),
                            switches: "s[0-1]".into(),
                        },
                    ],
                    blocks: vec![],
                },
                TopologyInfo {
                    name: "rack".into(),
                    kind: "block".into(),
                    blocks: vec![TopologyBlockInfo {
                        name: "b1".into(),
                        index: 0,
                        nodes: "tux[0-3]".into(),
                        size: 4,
                    }],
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
             SwitchName=s2 Level=1 LinkSpeed=1 Nodes=tux[0-3] Switches=s[0-1]\n"
        );
        assert_eq!(diagnostic, None);
    }

    #[test]
    fn prints_a_named_block_topology() {
        let (out, _) = render(&response(), &query(&["rack"])).unwrap();
        assert_eq!(
            out,
            "BlockName=b1 BlockIndex=0 Nodes=tux[0-3] BlockSize=4\n"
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
        assert!(TopologyQuery::parse(["switch=x"]).is_err());
        assert_eq!(
            query(&["Unit=s0", "rack", "NODE=n1"]),
            TopologyQuery {
                topology: Some("rack".into()),
                unit: Some("s0".into()),
                nodes: Some("n1".into()),
            }
        );
    }
}
