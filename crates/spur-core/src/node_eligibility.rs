// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Which nodes can never run a job, whatever their state and load.

#![deny(clippy::wildcard_enum_match_arm)]

use crate::job::{JobOrigin, JobSpec};
use crate::launch_kind::LaunchKind;
use crate::node::Node;

/// Why a node can never run a job, worded for the job's owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum NodeRefusal {
    #[error("batch scripts cannot run on K8s virtual agents, which launch only SpurJobs")]
    VirtualNodeRunsNoScript,
    #[error("this job cannot run on K8s virtual agents, which launch only SpurJobs")]
    VirtualNodeRunsOnlySpurJobs,
}

impl JobSpec {
    /// Why the Kubernetes operator's virtual nodes cannot run this job: their agent looks up the
    /// SpurJob behind every launch and refuses a job that has none.
    pub fn virtual_node_refusal(&self) -> Option<NodeRefusal> {
        match self.launch_kind() {
            LaunchKind::Batch => Some(NodeRefusal::VirtualNodeRunsNoScript),
            LaunchKind::Allocation(_) => Some(NodeRefusal::VirtualNodeRunsOnlySpurJobs),
            LaunchKind::Workload => match self.origin {
                Some(JobOrigin::Client) => Some(NodeRefusal::VirtualNodeRunsOnlySpurJobs),
                // An operator that predates the field sends no origin.
                Some(JobOrigin::K8sOperator) | None => None,
            },
        }
    }

    pub fn node_refusal(&self, node: &Node) -> Option<NodeRefusal> {
        node.is_kubernetes()
            .then(|| self.virtual_node_refusal())
            .flatten()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::launch_contract::Column;
    use crate::launch_kind::AllocationOrigin;
    use crate::node::NodeSource;

    const ORIGINS: [Option<JobOrigin>; 3] =
        [None, Some(JobOrigin::Client), Some(JobOrigin::K8sOperator)];

    fn job(kind: LaunchKind, origin: Option<JobOrigin>) -> JobSpec {
        let column = Column {
            kind,
            cluster: false,
        };
        JobSpec {
            origin,
            ..column.reference_spec()
        }
    }

    fn virtual_node() -> Node {
        let mut node = Node::new("k1".into(), Default::default());
        node.source = NodeSource::Kubernetes {
            namespace: "spur".into(),
        };
        node
    }

    #[test]
    fn a_virtual_node_runs_no_script_and_holds_no_allocation_for_anyone() {
        let refusal = |kind, origin| job(kind, origin).node_refusal(&virtual_node());
        for origin in ORIGINS {
            assert_eq!(
                refusal(LaunchKind::Batch, origin),
                Some(NodeRefusal::VirtualNodeRunsNoScript),
                "{origin:?}"
            );
            for holder in [
                AllocationOrigin::Salloc,
                AllocationOrigin::Srun { pty: false },
                AllocationOrigin::Srun { pty: true },
            ] {
                assert_eq!(
                    refusal(LaunchKind::Allocation(holder), origin),
                    Some(NodeRefusal::VirtualNodeRunsOnlySpurJobs),
                    "{holder:?} from {origin:?}"
                );
            }
        }
    }

    #[test]
    fn a_virtual_node_runs_a_command_that_no_client_submitted() {
        let refusal = |origin| job(LaunchKind::Workload, origin).node_refusal(&virtual_node());
        assert_eq!(refusal(Some(JobOrigin::K8sOperator)), None);
        assert_eq!(refusal(None), None, "it may be an older operator's");
        assert_eq!(
            refusal(Some(JobOrigin::Client)),
            Some(NodeRefusal::VirtualNodeRunsOnlySpurJobs)
        );
    }

    #[test]
    fn a_native_node_refuses_nothing() {
        let native = Node::new("n1".into(), Default::default());
        for kind in LaunchKind::ALL {
            for origin in ORIGINS {
                assert_eq!(job(kind, origin).node_refusal(&native), None, "{kind:?}");
            }
        }
    }
}
