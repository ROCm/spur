// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! What each kind-dependent behavior does for every launch kind, with and without a Kubernetes
//! cluster request. Every behavior has one owning layer, whose conformance test drives its real
//! code for each [`Column`] and checks the outcome against [`BehaviorId::expected`].

#![deny(clippy::wildcard_enum_match_arm)]

use crate::job::JobSpec;
use crate::k8s_job::{K8sDistro, K8sJobSpec};
use crate::launch_kind::{AllocationOrigin, LaunchKind};

/// The crate whose code makes a behavior's decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layer {
    /// spurctld: submit, dispatch, requeue, suspend and preemption.
    Controller,
    /// spur-sched: which nodes a job may be placed on.
    Scheduler,
    /// spurd: how a node runs what it is launched.
    Agent,
}

/// A launch kind, plain or with a cluster request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Column {
    pub kind: LaunchKind,
    pub cluster: bool,
}

/// What a behavior does in one column, and why.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Expected {
    pub value: bool,
    pub reason: &'static str,
    /// A planned change that will flip this cell, or a deliberate exception to one.
    pub change: Option<Change>,
}

/// Planned changes the table already marks, so each one updates its cells and their
/// conformance tests together.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    /// salloc will register its allocation and hold it with an extern step, as srun does.
    SallocRegistersAllocation,
    /// The exception to [`Change::SallocRegistersAllocation`]: `salloc --k8s` keeps its held
    /// launch, because the cluster lifecycle starts the work by releasing that script.
    SallocK8sKeepsHeldLaunch,
    /// Only jobs the Kubernetes operator submitted will run on its virtual nodes.
    VirtualNodesOnlyForOperatorJobs,
}

/// A kind-dependent behavior: one row of the contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BehaviorId {
    /// The scheduler keeps the job off Kubernetes virtual nodes.
    NeedsNativeNodes,
    /// `JobKeepalive` keeps the job alive, and `InactiveLimit` reaps it once its client goes
    /// quiet.
    ClientAttached,
    /// `RequeueJob` may send the job's run back to the queue.
    RequeueAllowed,
    /// A failed prolog cancels the job instead of keeping it for another attempt.
    CancelledOnPrologFailure,
    /// Submit rejects the job when its argv is empty.
    NeedsCommand,
    /// Dispatch to native nodes registers an allocation instead of launching the job.
    RegistersAllocation,
    /// Submit accepts a Kubernetes cluster request.
    AcceptsClusterRequest,
    /// A started run may go back to the queue: by a requeue, a preemption or a failed launch.
    RunsAgainAfterStart,
    /// The running job may be suspended.
    Suspendable,
    /// A suspend-mode preemption suspends the job instead of cancelling it.
    PreemptionSuspends,
    /// Dispatch releases what it launched (`StartJob`).
    StartReleasedAtDispatch,
    /// The launch carries the job cluster's environment (`KUBECONFIG`, `SPUR_K8S_NAME`,
    /// `SPUR_K8S_API`).
    ClusterEnvironment,
    /// The launch's start gate waits as long as the job's cluster may take to come up.
    ClusterStartGate,
    /// With no placement requested and an `auto` default, the script runs only on the batch
    /// host.
    BatchHostByDefault,
    /// Submit refuses fewer tasks than nodes instead of dropping the surplus nodes.
    OneTaskPerNode,
    /// A launch only holds its node for an interactive session that starts later.
    HoldsForInteractiveSession,
}

const fn yes(reason: &'static str) -> Expected {
    Expected {
        value: true,
        reason,
        change: None,
    }
}

const fn no(reason: &'static str) -> Expected {
    Expected {
        value: false,
        reason,
        change: None,
    }
}

impl Expected {
    const fn changing(self, change: Change) -> Self {
        Self {
            change: Some(change),
            ..self
        }
    }
}

const RELEASED_AT_DISPATCH: Expected = yes("nothing but dispatch waits to release the launch");
const HELD_FOR_CLUSTER: Expected =
    no("the cluster lifecycle releases the held launch once the cluster is up");

impl Column {
    /// Every kind plain, and with a cluster request where submit accepts one.
    pub fn all() -> Vec<Self> {
        LaunchKind::ALL
            .into_iter()
            .flat_map(|kind| {
                let plain = Self {
                    kind,
                    cluster: false,
                };
                let cluster = BehaviorId::AcceptsClusterRequest
                    .expected(plain)
                    .value
                    .then_some(Self {
                        kind,
                        cluster: true,
                    });
                std::iter::once(plain).chain(cluster)
            })
            .collect()
    }

    /// The smallest spec of this column: one task on one node, a script that launches no steps
    /// (a workload runs `argv` instead), and for a cluster column a one-control-plane cluster on
    /// whole nodes. Tests set the owner and whatever else their case needs.
    pub fn reference_spec(self) -> JobSpec {
        let mut spec = JobSpec {
            name: "reference".into(),
            num_nodes: 1,
            num_tasks: 1,
            cpus_per_task: 1,
            work_dir: "/tmp".into(),
            script: Some("#!/bin/bash\ntrue\n".into()),
            ..Default::default()
        };
        match self.kind {
            LaunchKind::Batch => {}
            LaunchKind::Allocation(AllocationOrigin::Salloc) => spec.interactive = true,
            LaunchKind::Allocation(AllocationOrigin::Srun { pty }) => {
                spec.srun_job = true;
                spec.pty = pty;
            }
            LaunchKind::Workload => {
                spec.script = None;
                spec.argv = vec!["true".into()];
            }
        }
        if self.cluster {
            spec.exclusive = true;
            spec.k8s = Some(K8sJobSpec {
                name: "reference".into(),
                distro: K8sDistro::K0s,
                control_plane: 1,
                submit_grant_unverifiable: false,
            });
        }
        spec
    }

    /// [`Self::reference_spec`] in its wire form, as a submit or a launch carries it.
    pub fn reference_proto_spec(self) -> spur_proto::proto::JobSpec {
        let spec = self.reference_spec();
        spur_proto::proto::JobSpec {
            name: spec.name,
            num_nodes: spec.num_nodes,
            num_tasks: spec.num_tasks,
            cpus_per_task: spec.cpus_per_task,
            work_dir: spec.work_dir,
            script: spec.script.unwrap_or_default(),
            argv: spec.argv,
            interactive: spec.interactive,
            srun_job: spec.srun_job,
            pty: spec.pty,
            exclusive: spec.exclusive,
            k8s: spec.k8s.map(|k8s| spur_proto::proto::K8sClusterSpec {
                name: k8s.name,
                distro: k8s.distro.as_str().into(),
                control_plane: k8s.control_plane,
            }),
            ..Default::default()
        }
    }
}

impl BehaviorId {
    pub const ALL: [Self; 16] = [
        Self::NeedsNativeNodes,
        Self::ClientAttached,
        Self::RequeueAllowed,
        Self::CancelledOnPrologFailure,
        Self::NeedsCommand,
        Self::RegistersAllocation,
        Self::AcceptsClusterRequest,
        Self::RunsAgainAfterStart,
        Self::Suspendable,
        Self::PreemptionSuspends,
        Self::StartReleasedAtDispatch,
        Self::ClusterEnvironment,
        Self::ClusterStartGate,
        Self::BatchHostByDefault,
        Self::OneTaskPerNode,
        Self::HoldsForInteractiveSession,
    ];

    pub fn owner(self) -> Layer {
        match self {
            Self::NeedsNativeNodes => Layer::Scheduler,
            Self::HoldsForInteractiveSession => Layer::Agent,
            Self::ClientAttached
            | Self::RequeueAllowed
            | Self::CancelledOnPrologFailure
            | Self::NeedsCommand
            | Self::RegistersAllocation
            | Self::AcceptsClusterRequest
            | Self::RunsAgainAfterStart
            | Self::Suspendable
            | Self::PreemptionSuspends
            | Self::StartReleasedAtDispatch
            | Self::ClusterEnvironment
            | Self::ClusterStartGate
            | Self::BatchHostByDefault
            | Self::OneTaskPerNode => Layer::Controller,
        }
    }

    pub fn expected(self, column: Column) -> Expected {
        let Column { kind, cluster } = column;
        match self {
            Self::NeedsNativeNodes => match kind {
                LaunchKind::Batch => {
                    yes("a virtual node's agent launches only SpurJob Pods, never a script")
                }
                LaunchKind::Allocation(_) | LaunchKind::Workload => {
                    no("virtual nodes take every job but a batch script")
                        .changing(Change::VirtualNodesOnlyForOperatorJobs)
                }
            },
            Self::ClientAttached => match kind {
                LaunchKind::Allocation(_) => {
                    yes("the client holding the allocation keeps it alive")
                }
                LaunchKind::Batch | LaunchKind::Workload => no("no client waits on the job"),
            },
            Self::RequeueAllowed => match kind {
                LaunchKind::Batch | LaunchKind::Workload => {
                    yes("the run starts over from its script or command")
                }
                LaunchKind::Allocation(_) => {
                    no("the client attached to the allocation cannot follow it into a new run")
                }
            },
            Self::CancelledOnPrologFailure => match kind {
                LaunchKind::Allocation(_) => yes("its client waits on a launch that will not come"),
                LaunchKind::Batch | LaunchKind::Workload => {
                    no("no client waits on it, so it is kept for another attempt")
                }
            },
            Self::NeedsCommand => match kind {
                LaunchKind::Workload => yes("with no script, argv is all it runs"),
                LaunchKind::Batch | LaunchKind::Allocation(_) => {
                    no("it runs its script, or the steps its client launches")
                }
            },
            Self::RegistersAllocation => match kind {
                LaunchKind::Allocation(AllocationOrigin::Srun { .. }) => {
                    yes("srun runs its command as a step of the allocation it registers")
                }
                LaunchKind::Allocation(AllocationOrigin::Salloc) if cluster => {
                    no("the cluster lifecycle starts the work by releasing salloc's held script")
                        .changing(Change::SallocK8sKeepsHeldLaunch)
                }
                LaunchKind::Allocation(AllocationOrigin::Salloc) => {
                    no("salloc holds its nodes with a placeholder script")
                        .changing(Change::SallocRegistersAllocation)
                }
                LaunchKind::Batch | LaunchKind::Workload => {
                    no("the job's own work is launched on its nodes")
                }
            },
            Self::AcceptsClusterRequest => match kind {
                LaunchKind::Allocation(AllocationOrigin::Srun { .. }) => no(
                    "an srun allocation runs a command, not a held launch the cluster \
                     lifecycle can release",
                ),
                LaunchKind::Batch
                | LaunchKind::Allocation(AllocationOrigin::Salloc)
                | LaunchKind::Workload => {
                    yes("the cluster lifecycle releases the held launch once the cluster is up")
                }
            },
            Self::RunsAgainAfterStart if cluster => no(
                "agents refuse a second cluster start for a job id they stopped, and a Down \
                 cluster record is final",
            ),
            Self::RunsAgainAfterStart => yes("nothing outlives the run, so it can start over"),
            Self::Suspendable if cluster => {
                no("its cluster runs outside the job's processes, so a suspend would stop nothing")
            }
            Self::Suspendable => yes("stopping the job's processes stops its work"),
            Self::PreemptionSuspends if cluster => {
                no("its cluster runs outside the job's processes, so it is cancelled instead")
            }
            Self::PreemptionSuspends => yes("stopping the job's processes stops its work"),
            Self::StartReleasedAtDispatch => match kind {
                LaunchKind::Allocation(AllocationOrigin::Srun { .. }) => {
                    no("a registered allocation launches nothing for dispatch to release")
                }
                LaunchKind::Allocation(AllocationOrigin::Salloc) if cluster => {
                    HELD_FOR_CLUSTER.changing(Change::SallocK8sKeepsHeldLaunch)
                }
                LaunchKind::Allocation(AllocationOrigin::Salloc) => {
                    RELEASED_AT_DISPATCH.changing(Change::SallocRegistersAllocation)
                }
                LaunchKind::Batch | LaunchKind::Workload if cluster => HELD_FOR_CLUSTER,
                LaunchKind::Batch | LaunchKind::Workload => RELEASED_AT_DISPATCH,
            },
            Self::ClusterEnvironment if cluster => yes("the job's work talks to its own cluster"),
            Self::ClusterEnvironment => no("the job has no cluster"),
            Self::ClusterStartGate if cluster => {
                yes("its launch stays held until the cluster is up")
            }
            Self::ClusterStartGate => no("the job has no cluster to wait for"),
            Self::BatchHostByDefault => match kind {
                LaunchKind::Batch if cluster => yes(
                    "the script drives one cluster, so it runs once, on the first \
                     (control-plane) node",
                ),
                LaunchKind::Batch => {
                    no("`auto` runs a script that launches no steps on every node")
                }
                LaunchKind::Allocation(_) | LaunchKind::Workload => {
                    no("only a batch script has a placement")
                }
            },
            Self::OneTaskPerNode if cluster => {
                yes("each node runs a cluster member, which needs a task of its own")
            }
            Self::OneTaskPerNode => {
                no("a task never spans nodes, so nodes beyond the task count are dropped")
            }
            Self::HoldsForInteractiveSession => match kind {
                LaunchKind::Allocation(AllocationOrigin::Srun { pty: true }) => {
                    yes("its command runs in an interactive session that joins the held node")
                }
                LaunchKind::Allocation(AllocationOrigin::Srun { pty: false })
                | LaunchKind::Allocation(AllocationOrigin::Salloc)
                | LaunchKind::Batch
                | LaunchKind::Workload => no("the launch runs a script or command of its own"),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::launch_kind::{LaunchFlags, PrologFailure};

    fn every_cell() -> impl Iterator<Item = (BehaviorId, Column)> {
        BehaviorId::ALL
            .into_iter()
            .flat_map(|behavior| Column::all().into_iter().map(move |c| (behavior, c)))
    }

    #[test]
    fn all_lists_every_behavior_once_in_order() {
        // An exhaustive match: a new behavior does not compile here until it is placed in `ALL`,
        // and `owner` and `expected` do not compile until it has a row.
        fn position(behavior: BehaviorId) -> usize {
            match behavior {
                BehaviorId::NeedsNativeNodes => 0,
                BehaviorId::ClientAttached => 1,
                BehaviorId::RequeueAllowed => 2,
                BehaviorId::CancelledOnPrologFailure => 3,
                BehaviorId::NeedsCommand => 4,
                BehaviorId::RegistersAllocation => 5,
                BehaviorId::AcceptsClusterRequest => 6,
                BehaviorId::RunsAgainAfterStart => 7,
                BehaviorId::Suspendable => 8,
                BehaviorId::PreemptionSuspends => 9,
                BehaviorId::StartReleasedAtDispatch => 10,
                BehaviorId::ClusterEnvironment => 11,
                BehaviorId::ClusterStartGate => 12,
                BehaviorId::BatchHostByDefault => 13,
                BehaviorId::OneTaskPerNode => 14,
                BehaviorId::HoldsForInteractiveSession => 15,
            }
        }
        let positions: Vec<usize> = BehaviorId::ALL.into_iter().map(position).collect();
        assert_eq!(positions, (0..BehaviorId::ALL.len()).collect::<Vec<_>>());
    }

    #[test]
    fn every_launch_kind_has_a_column() {
        let columns = Column::all();
        for kind in LaunchKind::ALL {
            assert!(
                columns.contains(&Column {
                    kind,
                    cluster: false
                }),
                "{kind:?}"
            );
        }
    }

    #[test]
    fn every_kind_but_an_srun_allocation_has_a_cluster_column() {
        let cluster_kinds: Vec<LaunchKind> = Column::all()
            .into_iter()
            .filter(|column| column.cluster)
            .map(|column| column.kind)
            .collect();
        assert_eq!(
            cluster_kinds,
            [
                LaunchKind::Batch,
                LaunchKind::Allocation(AllocationOrigin::Salloc),
                LaunchKind::Workload,
            ]
        );
    }

    #[test]
    fn every_reference_spec_is_its_column() {
        for column in Column::all() {
            let spec = column.reference_spec();
            assert_eq!(spec.launch_kind(), column.kind, "{column:?}");
            assert_eq!(LaunchFlags::from(&spec).contradiction(), None, "{column:?}");
            assert_eq!(spec.k8s.is_some(), column.cluster, "{column:?}");
            if let Some(k8s) = &spec.k8s {
                assert_eq!(k8s.validate(spec.num_nodes), Ok(()), "{column:?}");
            }

            let wire = column.reference_proto_spec();
            assert_eq!(LaunchFlags::from(&wire).kind(), column.kind, "{column:?}");
            assert_eq!(wire.k8s.is_some(), column.cluster, "{column:?}");
        }
    }

    #[test]
    fn decisions_made_in_spur_core_agree_with_the_contract() {
        for (behavior, column) in every_cell() {
            let kind = column.kind;
            let spec = column.reference_spec();
            let decided = match behavior {
                BehaviorId::NeedsNativeNodes => Some(kind.needs_native_nodes()),
                BehaviorId::ClientAttached => Some(kind.client_attached()),
                BehaviorId::RequeueAllowed => Some(kind.requeue_allowed()),
                BehaviorId::CancelledOnPrologFailure => {
                    Some(kind.on_prolog_failure() == PrologFailure::Cancel)
                }
                BehaviorId::NeedsCommand => Some(kind.needs_command()),
                BehaviorId::RegistersAllocation => Some(kind.registers_allocation(true)),
                BehaviorId::RunsAgainAfterStart => Some(spec.may_run_again_after_start()),
                BehaviorId::HoldsForInteractiveSession => {
                    Some(LaunchFlags::from(&spec).holds_for_interactive_session())
                }
                // Decided in the owning layer's code; its conformance test checks them.
                BehaviorId::AcceptsClusterRequest
                | BehaviorId::Suspendable
                | BehaviorId::PreemptionSuspends
                | BehaviorId::StartReleasedAtDispatch
                | BehaviorId::ClusterEnvironment
                | BehaviorId::ClusterStartGate
                | BehaviorId::BatchHostByDefault
                | BehaviorId::OneTaskPerNode => None,
            };
            if let Some(decided) = decided {
                assert_eq!(
                    decided,
                    behavior.expected(column).value,
                    "{behavior:?} for {column:?}"
                );
            }
        }
    }

    #[test]
    fn every_cell_gives_a_reason() {
        for (behavior, column) in every_cell() {
            assert!(
                !behavior.expected(column).reason.is_empty(),
                "{behavior:?} for {column:?}"
            );
        }
    }

    #[test]
    fn every_planned_change_marks_a_cell() {
        // An exhaustive match: a new change does not compile here until it is listed.
        fn position(change: Change) -> usize {
            match change {
                Change::SallocRegistersAllocation => 0,
                Change::SallocK8sKeepsHeldLaunch => 1,
                Change::VirtualNodesOnlyForOperatorJobs => 2,
            }
        }
        let changes = [
            Change::SallocRegistersAllocation,
            Change::SallocK8sKeepsHeldLaunch,
            Change::VirtualNodesOnlyForOperatorJobs,
        ];
        assert_eq!(changes.map(position), [0, 1, 2]);
        for change in changes {
            assert!(
                every_cell()
                    .any(|(behavior, column)| behavior.expected(column).change == Some(change)),
                "{change:?} marks no cell"
            );
        }
    }
}
