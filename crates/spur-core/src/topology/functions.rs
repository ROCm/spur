// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Slurm hostlist functions over a topology: `block{unit}`, `switch{unit}`,
//! `blockwith{node}` and `switchwith{node}`.

use super::NamedTopology;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct HostlistFunctionError(String);

pub fn has_hostlist_functions(pattern: &str) -> bool {
    pattern.contains('{')
}

/// `pattern` with every topology function replaced by the nodes it names in
/// `topology`; other entries are kept as written. As in Slurm, the function
/// name does not have to match the topology type: `block{x}` and `switch{x}`
/// both name unit `x`.
pub fn resolve_hostlist_functions(
    pattern: &str,
    topology: &NamedTopology,
) -> Result<String, HostlistFunctionError> {
    if !has_hostlist_functions(pattern) {
        return Ok(pattern.to_string());
    }
    let mut resolved = Vec::new();
    for part in split_top_level(pattern)? {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        if !has_hostlist_functions(part) {
            resolved.push(part.to_string());
            continue;
        }
        let nodes = expand_function(part, topology)?;
        resolved.push(crate::hostlist::compress(&nodes));
    }
    Ok(resolved.join(","))
}

fn expand_function(
    part: &str,
    topology: &NamedTopology,
) -> Result<Vec<String>, HostlistFunctionError> {
    let fail = |why: String| HostlistFunctionError(format!("hostlist function {part:?}: {why}"));
    let (function, arg) = part
        .strip_suffix('}')
        .and_then(|body| body.split_once('{'))
        .filter(|(_, arg)| !arg.is_empty() && !arg.contains(['{', '}', ',']))
        .ok_or_else(|| fail("expected name{argument}".into()))?;
    let tree = topology.topology.locality().ok_or_else(|| {
        fail(format!(
            "topology {:?} is flat and has no units",
            topology.name
        ))
    })?;
    let nodes = match function {
        "block" | "switch" => {
            if !tree.switches.contains_key(arg) {
                return Err(fail(format!(
                    "no unit {arg:?} in topology {:?}",
                    topology.name
                )));
            }
            tree.nodes_under(arg)
        }
        "blockwith" | "switchwith" => {
            let unit = tree.node_switch.get(arg).ok_or_else(|| {
                fail(format!(
                    "node {arg:?} is in no unit of topology {:?}",
                    topology.name
                ))
            })?;
            tree.nodes_under(unit)
        }
        other => return Err(fail(format!("unsupported function {other:?}"))),
    };
    // An empty result must not turn `--nodelist` into no constraint at all.
    if nodes.is_empty() {
        return Err(fail("names no nodes".into()));
    }
    Ok(nodes)
}

/// Split at commas outside `[]` and `{}`.
fn split_top_level(pattern: &str) -> Result<Vec<&str>, HostlistFunctionError> {
    let mut parts = Vec::new();
    let (mut brackets, mut braces, mut start) = (0usize, 0usize, 0);
    for (i, c) in pattern.char_indices() {
        match c {
            '[' => brackets += 1,
            ']' => brackets = brackets.saturating_sub(1),
            '{' => braces += 1,
            '}' => {
                braces = braces.checked_sub(1).ok_or_else(|| {
                    HostlistFunctionError(format!("unbalanced '}}' in {pattern:?}"))
                })?
            }
            ',' if brackets == 0 && braces == 0 => {
                parts.push(&pattern[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    if braces != 0 {
        return Err(HostlistFunctionError(format!(
            "missing closing '}}' in {pattern:?}"
        )));
    }
    parts.push(&pattern[start..]);
    Ok(parts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::topology::TopologyFile;

    fn topology(text: &str) -> NamedTopology {
        TopologyFile::parse_conf(text)
            .expect("valid topology")
            .topologies
            .remove(0)
    }

    fn blocks() -> NamedTopology {
        topology("BlockName=b0 Nodes=n[0-1]\nBlockName=b1 Nodes=n[2-3]\n")
    }

    fn tree() -> NamedTopology {
        topology(
            "SwitchName=leaf0 Nodes=n[0-1]\nSwitchName=leaf1 Nodes=n[2-3]\nSwitchName=spine Switches=leaf[0-1]\n",
        )
    }

    #[test]
    fn block_function_expands_members() {
        assert_eq!(
            resolve_hostlist_functions("block{b1}", &blocks()).unwrap(),
            "n[2-3]"
        );
        assert_eq!(
            resolve_hostlist_functions("switch{spine}", &tree()).unwrap(),
            "n[0-3]"
        );
        assert_eq!(
            resolve_hostlist_functions("blockwith{n0}", &blocks()).unwrap(),
            "n[0-1]"
        );
    }

    #[test]
    fn switchwith_function_expands_siblings() {
        assert_eq!(
            resolve_hostlist_functions("switchwith{n3}", &tree()).unwrap(),
            "n[2-3]"
        );
    }

    #[test]
    fn unknown_unit_errors() {
        let cases = [
            ("block{b9}", blocks(), "no unit \"b9\""),
            ("blockwith{n9}", blocks(), "node \"n9\" is in no unit"),
            ("ring{r0}", blocks(), "unsupported function \"ring\""),
            ("block{}", blocks(), "expected name{argument}"),
            ("block{b0", blocks(), "missing closing"),
            ("block{b0}}", blocks(), "unbalanced"),
            ("block{b0}", topology_flat(), "flat and has no units"),
        ];
        for (pattern, topology, expected) in cases {
            let error = resolve_hostlist_functions(pattern, &topology)
                .unwrap_err()
                .to_string();
            assert!(error.contains(expected), "{pattern}: {error}");
        }
    }

    fn topology_flat() -> NamedTopology {
        TopologyFile::parse_yaml("- topology: none\n  flat: true\n")
            .expect("valid topology")
            .topologies
            .remove(0)
    }

    #[test]
    fn mixed_functions_and_ranges() {
        assert_eq!(
            resolve_hostlist_functions("x[1-2],block{b0}, y1 ,switchwith{n2}", &blocks()).unwrap(),
            "x[1-2],n[0-1],y1,n[2-3]"
        );
    }

    #[test]
    fn patterns_without_functions_are_unchanged() {
        assert_eq!(
            resolve_hostlist_functions("n[0-1], n3", &topology_flat()).unwrap(),
            "n[0-1], n3"
        );
    }
}
