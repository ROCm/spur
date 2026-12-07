// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Controller policy for which nodes can apply a job's container mounts.

use spur_core::container_mount::wants_tmpfs;
use spur_core::job::JobSpec;
use spur_core::node::{Node, CAP_CONTAINER_TMPFS};

use crate::script_placement::PlacementRefusal;

/// Keeps a job that mounts a tmpfs off agents that cannot apply it: an older agent
/// binds a relative `tmpfs` path and fails, or drops a four-field entry and runs
/// without it. Retried once those agents are upgraded.
pub fn require_tmpfs_support(spec: &JobSpec, nodes: &[Node]) -> Result<(), PlacementRefusal> {
    if !wants_tmpfs(&spec.container_mounts) {
        return Ok(());
    }
    let outdated: Vec<&str> = nodes
        .iter()
        .filter(|node| !node.supports(CAP_CONTAINER_TMPFS))
        .map(|node| node.name.as_str())
        .collect();
    if outdated.is_empty() {
        return Ok(());
    }
    Err(PlacementRefusal::Backoff(format!(
        "a tmpfs container mount needs a newer spurd on {}",
        outdated.join(",")
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(image: Option<&str>, mounts: &[&str]) -> JobSpec {
        JobSpec {
            container_image: image.map(str::to_string),
            container_mounts: mounts.iter().map(|m| m.to_string()).collect(),
            ..Default::default()
        }
    }

    fn node(name: &str, capable: bool) -> Node {
        let mut node = Node::new(name.into(), Default::default());
        if capable {
            node.capabilities = vec![CAP_CONTAINER_TMPFS.into()];
        }
        node
    }

    #[test]
    fn a_tmpfs_job_waits_for_every_node_to_be_upgraded() {
        let nodes = [node("n1", true), node("n2", false), node("n3", false)];
        let job = spec(Some("img.sqsh"), &["/a:/a,tmpfs:/cache:size=64M"]);

        assert_eq!(
            require_tmpfs_support(&job, &nodes),
            Err(PlacementRefusal::Backoff(
                "a tmpfs container mount needs a newer spurd on n2,n3".into()
            ))
        );
        assert_eq!(require_tmpfs_support(&job, &nodes[..1]), Ok(()));
    }

    #[test]
    fn jobs_without_a_tmpfs_mount_are_not_held_back() {
        let old = [node("n1", false)];

        assert_eq!(
            require_tmpfs_support(&spec(Some("img.sqsh"), &["/a:/a"]), &old),
            Ok(())
        );
        assert_eq!(
            require_tmpfs_support(&spec(Some("img.sqsh"), &[]), &old),
            Ok(())
        );
    }

    #[test]
    fn a_tmpfs_mount_gates_a_job_without_an_image_too() {
        let old = [node("n1", false)];

        assert!(require_tmpfs_support(&spec(None, &["tmpfs:/cache"]), &old).is_err());
        assert!(require_tmpfs_support(&spec(Some(""), &["tmpfs:/cache"]), &old).is_err());
    }

    #[test]
    fn a_tmpfs_entry_with_spaces_around_its_fields_is_gated() {
        let old = [node("n1", false)];

        assert!(require_tmpfs_support(
            &spec(Some("img.sqsh"), &["tmpfs :/cache:size=64M:ro"]),
            &old
        )
        .is_err());
    }
}
