// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use super::tests::{holds_a_slot, Asked, Recorder};
use super::*;
use crate::traits::FabricSchedulingContext;
use spur_core::device::Device;
use spur_core::fabric::FabricView;
use spur_core::gpu_request::GpuRequest;
use spur_core::job::JobSpec;
use spur_core::node::NodeState;
use spur_core::partition::Partition;
use spur_core::resource::{AllocatedDevice, DeviceTopology, ResourceSet};

fn now() -> chrono::DateTime<Utc> {
    chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap()
}

fn nodes(count: usize) -> Vec<Node> {
    (0..count)
        .map(|index| {
            let mut node = Node::new(
                format!("n{index}"),
                ResourceSet {
                    cpus: 8,
                    memory_mb: 1024,
                    generation: 7,
                    fabric_binding_version: 1,
                    block_file_revision: None,
                    devices: (0..2)
                        .map(|local| {
                            let endpoint = (index % 2 * 2 + local).to_string();
                            Device {
                                gres_name: "gpu".into(),
                                device_type: "test".into(),
                                stable_id: local as u64 + 42,
                                index: local as u32,
                                topology: Some(DeviceTopology {
                                    pci_bdf: Some(format!("000{}:04:00.0", local + 1)),
                                    fabric: Some(spur_core::fabric::FabricObservation {
                                        source: "test".into(),
                                        status: spur_core::fabric::ObservationStatus::Consistent,
                                        physical_domain_id: Some(format!("rack-{}", index / 2)),
                                        fabric_domain_id: Some("7".into()),
                                        endpoint_id: Some(endpoint),
                                        physical_capacity: Some(8),
                                        fabric_capacity: Some(4),
                                        active_endpoints: (0..4).map(|id| id.to_string()).collect(),
                                        local_endpoints: (index % 2 * 2..index % 2 * 2 + 2)
                                            .map(|id| id.to_string())
                                            .collect(),
                                        ..Default::default()
                                    }),
                                    ..Default::default()
                                }),
                                numa_node: None,
                                affinity_cpus: Vec::new(),
                            }
                        })
                        .collect(),
                    ..Default::default()
                },
            );
            node.state = NodeState::Idle;
            node.partitions = vec!["rack".into()];
            node.last_heartbeat = Some(now());
            node
        })
        .collect()
}

fn job(id: u32, node_count: u32, gpus: u32) -> Job {
    Job::new(
        id,
        JobSpec {
            partition: Some("rack".into()),
            user: "test".into(),
            num_nodes: node_count,
            num_tasks: node_count,
            gpus: Some(GpuRequest::new(gpus, None)),
            time_limit: Some(Duration::seconds(30)),
            ..Default::default()
        },
    )
}

fn run(nodes: &[Node], jobs: &[Job]) -> (BackfillScheduler, Vec<Assignment>) {
    run_with_policy(nodes, jobs, true)
}

fn run_with_policy(
    nodes: &[Node],
    jobs: &[Job],
    enforce: bool,
) -> (BackfillScheduler, Vec<Assignment>) {
    let view = FabricView::from_nodes("test", nodes, now(), 90);
    run_with_view(nodes, jobs, enforce, view)
}

fn run_with_view(
    nodes: &[Node],
    jobs: &[Job],
    enforce: bool,
    view: FabricView,
) -> (BackfillScheduler, Vec<Assignment>) {
    run_admitting(nodes, jobs, enforce, view, &mut AdmitAll)
}

fn run_admitting(
    nodes: &[Node],
    jobs: &[Job],
    enforce: bool,
    view: FabricView,
    admission: &mut dyn StartAdmission,
) -> (BackfillScheduler, Vec<Assignment>) {
    let partitions = [Partition {
        name: "rack".into(),
        is_default: true,
        nodes: "ALL".into(),
        ..Default::default()
    }];
    let context = FabricSchedulingContext { view };
    let topology = spur_core::topology::TopologyConfig {
        plugin: "block".into(),
        ..Default::default()
    }
    .build_set(nodes, &context.view);
    let busy: HashMap<_, _> = nodes
        .iter()
        .filter(|node| node.alloc_resources.has_devices())
        .map(|node| (node.name.clone(), now() + Duration::seconds(60)))
        .collect();
    let cluster = ClusterState {
        preemption_handoffs: &std::collections::HashMap::new(),
        nodes,
        partitions: &partitions,
        reservations: &[],
        topologies: &topology,
        fabric: enforce.then_some(&context),
        busy_until: &busy,
        partition_node_usage: &Default::default(),
        script_placement_default: Default::default(),
    };
    let mut scheduler = BackfillScheduler::new(100);
    let jobs: Vec<_> = jobs
        .iter()
        .cloned()
        .map(|mut job| {
            if enforce
                && (job.spec.exclusive || resolve_gpu_demand(&job.spec).is_ok_and(|d| !d.is_none()))
            {
                job.spec.constraint = Some(match job.spec.constraint {
                    Some(features) => format!("{features},same(gpu.fabric_domain_id)"),
                    None => "same(gpu.fabric_domain_id)".into(),
                });
            }
            job
        })
        .collect();
    let assignments = scheduler.schedule_with(&jobs, &cluster, now(), admission);
    (scheduler, assignments)
}

#[test]
fn discovered_blocks_drive_existing_locality_flags_without_a_hard_requirement() {
    let mut nodes = nodes(4);
    nodes[1].name = "n2".into();
    nodes[2].name = "n1".into();
    for node in &mut nodes {
        node.weight = match node.name.as_str() {
            "n0" => 40,
            "n1" => 30,
            "n2" => 20,
            _ => 10,
        };
    }
    for hint in ["block", "tree", "none"] {
        let mut request = job(1, 2, 3);
        request.spec.topology = Some(hint.into());
        let (_, assignments) = run_with_policy(&nodes, &[request], false);
        assert_eq!(assignments.len(), 1, "{hint}");
        let expected = if hint == "none" {
            vec!["n0", "n1"]
        } else {
            vec!["n0", "n2"]
        };
        assert_eq!(assignments[0].nodes, expected, "{hint}");
        assert!(assignments[0]
            .per_node_alloc
            .values()
            .all(|alloc| alloc.fabric_binding.is_none()));
    }
}

#[test]
fn locality_flags_allow_spanning_but_cannot_override_a_hard_requirement() {
    let nodes = nodes(4);
    for hint in ["block", "tree", "none"] {
        let mut request = job(1, 4, 6);
        request.spec.topology = Some(hint.into());
        assert_eq!(
            run_with_policy(&nodes, &[request.clone()], false).1.len(),
            1,
            "{hint}"
        );
        assert!(run(&nodes, &[request]).1.is_empty(), "{hint}");
    }
}

#[test]
fn live_membership_rebuild_changes_locality_selection() {
    let mut nodes = nodes(4);
    let mut request = job(1, 2, 3);
    request.spec.topology = Some("block".into());
    let before = run_with_policy(&nodes, &[request.clone()], false).1;
    assert_eq!(
        before[0]
            .nodes
            .iter()
            .cloned()
            .collect::<std::collections::BTreeSet<_>>(),
        ["n0".into(), "n1".into()].into()
    );
    nodes[1].name = "n2".into();
    nodes[2].name = "n1".into();
    let after = run_with_policy(&nodes, &[request], false).1;
    assert_eq!(
        after[0]
            .nodes
            .iter()
            .cloned()
            .collect::<std::collections::BTreeSet<_>>(),
        ["n0".into(), "n2".into()].into()
    );
}

#[test]
fn total_gpu_demand_uses_exact_members_from_one_block() {
    let nodes = nodes(4);
    let (_, assignments) = run(&nodes, &[job(1, 2, 3)]);
    assert_eq!(assignments.len(), 1);
    assert_eq!(assignments[0].nodes, ["n0", "n1"]);
    assert_eq!(
        assignments[0]
            .per_node_alloc
            .values()
            .map(|a| a.total_device_count("gpu"))
            .sum::<u64>(),
        3
    );
    for (node, allocation) in &assignments[0].per_node_alloc {
        let binding = allocation.fabric_binding.as_ref().unwrap();
        assert_eq!(binding.key.physical_domain, "rack-0");
        binding
            .validate(
                "test",
                node,
                &nodes
                    .iter()
                    .find(|n| n.name == *node)
                    .unwrap()
                    .total_resources,
                allocation,
            )
            .unwrap();
    }
}

#[test]
fn count_capacity_and_topology_hint_cannot_cross_blocks() {
    let mut request = job(1, 3, 4);
    request.spec.topology = Some("none".into());
    let (scheduler, assignments) = run(&nodes(4), &[request]);
    assert!(assignments.is_empty());
    assert_eq!(scheduler.fabric_unavailable_jobs(), [1]);
}

#[test]
fn multiple_blocks_on_a_node_do_not_merge_device_capacity() {
    let mut nodes = nodes(2);
    for node in &mut nodes {
        for (local, gpu) in node.total_resources.gpus_mut().enumerate() {
            let observation = gpu.topology.as_mut().unwrap().fabric.as_mut().unwrap();
            observation.physical_domain_id = Some(format!("rack-{local}"));
            observation.active_endpoints = vec![local.to_string(), (local + 2).to_string()];
            observation.local_endpoints = vec![observation.endpoint_id.clone().unwrap()];
            observation.fabric_capacity = Some(2);
        }
    }
    assert!(run(&nodes, &[job(1, 1, 2)]).1.is_empty());
    let (_, assignments) = run(&nodes, &[job(2, 2, 2)]);
    assert_eq!(assignments.len(), 1);
    assert!(assignments[0]
        .per_node_alloc
        .values()
        .all(|a| a.device_ids("gpu") == [42]));
    let mut exclusive = job(3, 1, 1);
    exclusive.spec.exclusive = true;
    assert!(run(&nodes, &[exclusive]).1.is_empty());
}

#[test]
fn a_non_gpu_member_never_admits_the_gpu_that_shares_its_id() {
    let nodes = nodes(2);
    let mut view = FabricView::from_nodes("test", &nodes, now(), 90);
    for member in &mut view.blocks[0].members {
        if member.device.stable_id == 42 {
            member.device.gres_name = "nic".into();
        }
    }
    let (scheduler, assignments) = run_with_view(&nodes, &[job(1, 2, 2)], true, view);
    assert!(scheduler.fabric_unavailable_jobs().is_empty());
    assert_eq!(assignments.len(), 1);
    assert!(assignments[0]
        .per_node_alloc
        .values()
        .all(|a| a.device_ids("gpu") == [43]));
}

#[test]
fn non_gpu_members_do_not_make_a_block_look_larger() {
    let nodes = nodes(4);
    let mut view = FabricView::from_nodes("test", &nodes, now(), 90);
    let rack0 = &mut view.blocks[0];
    assert_eq!(rack0.key.physical_domain, "rack-0");
    let mut nics: Vec<_> = rack0.members.clone();
    for (offset, member) in nics.iter_mut().enumerate() {
        member.device.gres_name = "nic".into();
        member.device.stable_id = 90 + offset as u64;
    }
    rack0.members.extend(nics);
    let (_, assignments) = run_with_view(&nodes, &[job(1, 2, 2)], true, view);
    assert_eq!(assignments.len(), 1);
    assert_eq!(assignments[0].nodes, ["n0", "n1"]);
}

#[test]
fn unsupported_agent_cannot_satisfy_mandatory_policy() {
    let mut nodes = nodes(2);
    nodes[0].total_resources.fabric_binding_version = 0;
    assert!(run(&nodes, &[job(1, 2, 2)]).1.is_empty());
}

#[test]
fn backfill_preserves_exact_future_devices_and_admits_only_a_short_gap() {
    let mut nodes = nodes(2);
    nodes[0].alloc_resources = ResourceAllocations {
        cpus: 1,
        devices: [(
            "gpu".into(),
            vec![
                AllocatedDevice::injectable(42),
                AllocatedDevice::injectable(43),
            ],
        )]
        .into(),
        ..Default::default()
    };
    nodes[0].state = NodeState::Mixed;
    let (scheduler, assignments) = run(&nodes, &[job(1, 2, 4), job(2, 1, 1)]);
    assert_eq!(
        assignments.iter().map(|a| a.job_id).collect::<Vec<_>>(),
        [2]
    );
    assert!(scheduler.timelines.iter().all(|t| t
        .intervals
        .iter()
        .any(|i| i.job_id == Some(1) && i.start == now() + Duration::seconds(60))));
    let mut long = job(3, 1, 1);
    long.spec.time_limit = Some(Duration::seconds(90));
    assert!(run(&nodes, &[job(1, 2, 4), long]).1.is_empty());
}

#[test]
fn a_fabric_job_starting_now_is_admitted_once_and_never_for_its_probes() {
    let mut nodes = nodes(2);
    nodes[0].alloc_resources = ResourceAllocations {
        cpus: 1,
        devices: [(
            "gpu".into(),
            vec![
                AllocatedDevice::injectable(42),
                AllocatedDevice::injectable(43),
            ],
        )]
        .into(),
        ..Default::default()
    };
    nodes[0].state = NodeState::Mixed;
    let view = FabricView::from_nodes("test", &nodes, now(), 90);
    let mut admission = Recorder::default();

    let (_, assignments) = run_admitting(
        &nodes,
        &[job(1, 2, 4), job(2, 1, 1)],
        true,
        view,
        &mut admission,
    );

    assert_eq!(
        assignments.iter().map(|a| a.job_id).collect::<Vec<_>>(),
        [2]
    );
    assert_eq!(
        admission.asked,
        [vec![Asked {
            job_id: 2,
            nodes: assignments[0].nodes.clone(),
            start: now(),
            end: now() + Duration::seconds(30),
        }]]
    );
}

#[test]
fn a_refused_fabric_job_reserves_nothing_and_leaves_its_block_to_later_jobs() {
    let nodes = nodes(4);
    let view = FabricView::from_nodes("test", &nodes, now(), 90);
    let mut admission = Recorder::refusing(1);

    let (scheduler, assignments) = run_admitting(
        &nodes,
        &[job(1, 2, 3), job(2, 2, 3)],
        true,
        view,
        &mut admission,
    );

    assert_eq!(
        assignments
            .iter()
            .map(|a| (a.job_id, a.nodes.clone()))
            .collect::<Vec<_>>(),
        [(2, vec!["n0".to_string(), "n1".to_string()])]
    );
    assert_eq!(
        scheduler.last_outcome[&1].kind,
        UnplacedKind::RefusedAtStart
    );
    assert!(scheduler.fabric_unavailable_jobs().is_empty());
    assert!(!holds_a_slot(&scheduler, 1));
}

#[test]
fn a_fabric_job_refused_its_future_slot_holds_none_and_leaves_the_gap_to_a_longer_job() {
    let mut nodes = nodes(2);
    nodes[0].alloc_resources = ResourceAllocations {
        cpus: 1,
        devices: [(
            "gpu".into(),
            vec![
                AllocatedDevice::injectable(42),
                AllocatedDevice::injectable(43),
            ],
        )]
        .into(),
        ..Default::default()
    };
    nodes[0].state = NodeState::Mixed;
    let view = FabricView::from_nodes("test", &nodes, now(), 90);
    let mut admission = Recorder {
        refused_slots: HashSet::from([1]),
        ..Default::default()
    };
    let mut long = job(2, 1, 1);
    long.spec.time_limit = Some(Duration::seconds(90));

    let (scheduler, assignments) =
        run_admitting(&nodes, &[job(1, 2, 4), long], true, view, &mut admission);

    assert_eq!(
        admission.slots_asked,
        [Asked {
            job_id: 1,
            nodes: vec!["n0".to_string(), "n1".to_string()],
            start: now() + Duration::seconds(60),
            end: now() + Duration::seconds(90),
        }]
    );
    assert_eq!(
        scheduler.last_outcome[&1].kind,
        UnplacedKind::RefusedAtStart
    );
    assert!(!holds_a_slot(&scheduler, 1));
    assert_eq!(
        assignments.iter().map(|a| a.job_id).collect::<Vec<_>>(),
        [2]
    );
}

#[test]
fn required_nodelist_and_node_exclusivity_are_preserved() {
    let nodes = nodes(4);
    let mut request = job(1, 2, 2);
    request.spec.nodelist = Some("n0,n2".into());
    assert!(run(&nodes, &[request]).1.is_empty());
    let mut exclusive = job(2, 1, 1);
    exclusive.spec.exclusive = true;
    let (_, assignments) = run(&nodes, &[exclusive]);
    assert_eq!(assignments.len(), 1);
    let allocation = assignments[0].per_node_alloc.values().next().unwrap();
    assert_eq!(allocation.cpus, 8);
    assert_eq!(allocation.total_device_count("gpu"), 2);
}

#[test]
fn partial_gpu_occupancy_still_reserves_total_demand_after_release() {
    let mut nodes = nodes(2);
    for node in &mut nodes {
        node.state = NodeState::Mixed;
        node.alloc_resources = ResourceAllocations {
            cpus: 1,
            devices: [("gpu".into(), vec![AllocatedDevice::injectable(42)])].into(),
            ..Default::default()
        };
    }
    for enforce in [false, true] {
        let (scheduler, assignments) =
            run_with_policy(&nodes, &[job(1, 2, 4), job(2, 1, 1)], enforce);
        assert_eq!(
            assignments.iter().map(|a| a.job_id).collect::<Vec<_>>(),
            [2]
        );
        for timeline in &scheduler.timelines {
            let reserved = timeline
                .intervals
                .iter()
                .find(|i| i.job_id == Some(1))
                .expect("total GPU demand must hold a future slot");
            assert_eq!(reserved.start, now() + Duration::seconds(60));
            assert_eq!(reserved.resources.device_ids("gpu"), [42, 43]);
        }
    }
}

#[test]
fn future_total_gpu_reservation_routes_long_job_to_another_block() {
    let mut nodes = nodes(4);
    for node in &mut nodes[..2] {
        node.state = NodeState::Mixed;
        node.alloc_resources = ResourceAllocations {
            cpus: 1,
            devices: [("gpu".into(), vec![AllocatedDevice::injectable(42)])].into(),
            ..Default::default()
        };
    }
    let mut reserved = job(1, 2, 4);
    reserved.spec.nodelist = Some("n0,n1".into());
    let mut long = job(2, 2, 2);
    long.spec.time_limit = Some(Duration::seconds(90));
    let file = spur_core::block_file::BlockFile::parse(
        "BlockName=a Nodes=n[0-1]\nBlockName=b Nodes=n[2-3]",
    )
    .unwrap();
    for node in &mut nodes {
        node.total_resources.fabric_binding_version = 2;
        node.total_resources.block_file_revision = Some(file.revision.clone());
    }
    for declared in [false, true] {
        let mut nodes = nodes.clone();
        let view = if declared {
            for node in &mut nodes {
                for gpu in node.total_resources.gpus_mut() {
                    gpu.topology = None;
                }
            }
            file.view("test", &nodes, now(), 90, true)
        } else {
            FabricView::from_nodes("test", &nodes, now(), 90)
        };
        let (scheduler, assignments) =
            run_with_view(&nodes, &[reserved.clone(), long.clone()], true, view);
        assert_eq!(assignments.len(), 1);
        assert_eq!(assignments[0].job_id, 2);
        assert_eq!(assignments[0].nodes, ["n2", "n3"]);
        let planned: Vec<_> = scheduler
            .timelines
            .iter()
            .flat_map(|t| {
                t.intervals
                    .iter()
                    .filter(|i| i.job_id == Some(1))
                    .map(|i| (t.node_name.as_str(), i.start))
            })
            .collect();
        assert_eq!(
            planned,
            [
                ("n0", now() + Duration::seconds(60)),
                ("n1", now() + Duration::seconds(60)),
            ]
        );
    }
}

#[test]
fn file_blocks_schedule_exact_devices_and_fence_mismatched_agents() {
    use spur_core::block_file::BlockFile;
    let file = BlockFile::parse("BlockName=a Nodes=n[0-1]\nBlockName=b Nodes=n[2-3]").unwrap();
    let mut nodes = nodes(4);
    for node in &mut nodes {
        node.total_resources.fabric_binding_version = 2;
        node.total_resources.block_file_revision = Some(file.revision.clone());
        for gpu in node.total_resources.gpus_mut() {
            gpu.topology = None;
        }
    }
    let view = file.view("test", &nodes, now(), 90, true);
    let (_, assignments) = run_with_view(&nodes, &[job(1, 2, 3), job(2, 2, 3)], true, view.clone());
    assert_eq!(assignments.len(), 2);
    for (assignment, block) in assignments.iter().zip(["a", "b"]) {
        for (name, allocation) in &assignment.per_node_alloc {
            let binding = allocation.fabric_binding.as_ref().unwrap();
            assert_eq!(binding.version, 2);
            assert_eq!(binding.key.fabric_domain, block);
            let node = nodes.iter().find(|n| n.name == *name).unwrap();
            binding
                .validate("test", name, &node.total_resources, allocation)
                .unwrap();
        }
    }
    assert!(run_with_view(&nodes, &[job(3, 3, 6)], true, view.clone())
        .1
        .is_empty());
    assert_eq!(
        run_with_view(&nodes, &[job(3, 3, 6)], false, view).1.len(),
        1
    );
    for mismatch in [false, true] {
        if mismatch {
            nodes[0].total_resources.block_file_revision = None;
        } else {
            nodes[0].total_resources.fabric_binding_version = 1;
        }
        let view = file.view("test", &nodes, now(), 90, true);
        let (_, assignments) = run_with_view(&nodes, &[job(4, 2, 3)], true, view);
        assert_eq!(assignments.len(), 1);
        assert_eq!(assignments[0].nodes, ["n2", "n3"]);
    }
}

#[test]
fn native_block_ties_ignore_declared_names_across_physical_domains() {
    let file = spur_core::block_file::BlockFile::parse(
        "BlockName=a Nodes=n[2-3]\nBlockName=b Nodes=n[0-1]",
    )
    .unwrap();
    let mut nodes = nodes(4);
    for node in &mut nodes {
        node.total_resources.fabric_binding_version = 2;
        node.total_resources.block_file_revision = Some(file.revision.clone());
    }
    let view = file.view("test", &nodes, now(), 90, true);
    let (_, assignments) = run_with_view(&nodes, &[job(1, 2, 3)], true, view);
    assert_eq!(assignments[0].nodes, ["n0", "n1"]);
    assert_eq!(
        assignments[0].per_node_alloc["n0"]
            .fabric_binding
            .as_ref()
            .unwrap()
            .key
            .fabric_domain,
        "7"
    );
}

#[test]
fn native_precedence_keeps_both_vpods_schedulable_with_stale_or_conflicting_files() {
    let mut nodes = nodes(4);
    for (index, node) in nodes.iter_mut().enumerate() {
        for (slot, gpu) in node.total_resources.gpus_mut().enumerate() {
            let fabric = gpu.topology.as_mut().unwrap().fabric.as_mut().unwrap();
            fabric.physical_domain_id = Some("rack".into());
            fabric.fabric_domain_id = Some((15 + index / 2).to_string());
            fabric.endpoint_id = Some((index * 2 + slot).to_string());
            fabric.active_endpoints = (index / 2 * 4..index / 2 * 4 + 4)
                .map(|e| e.to_string())
                .collect();
            fabric.local_endpoints = (index * 2..index * 2 + 2).map(|e| e.to_string()).collect();
        }
    }
    for text in [
        "BlockName=a Nodes=n[0-1]",
        "BlockName=a Nodes=n0,n2",
        "BlockName=a Nodes=n0",
    ] {
        let file = spur_core::block_file::BlockFile::parse(text).unwrap();
        for hint in ["block", "tree", "none"] {
            let view = file.view("test", &nodes, now(), 90, true);
            let mut jobs = [job(1, 2, 3), job(2, 2, 3)];
            for job in &mut jobs {
                job.spec.topology = Some(hint.into());
            }
            let (_, assignments) = run_with_view(&nodes, &jobs, true, view.clone());
            assert_eq!(assignments.len(), 2, "{text} {hint}");
            assert_eq!(assignments[0].nodes, ["n0", "n1"]);
            assert_eq!(assignments[1].nodes, ["n2", "n3"]);
            for assignment in assignments {
                for allocation in assignment.per_node_alloc.values() {
                    assert_eq!(allocation.fabric_binding.as_ref().unwrap().version, 1);
                    assert!(allocation
                        .fabric_binding
                        .as_ref()
                        .unwrap()
                        .file_revision
                        .is_none());
                }
            }
            let mut spanning = job(3, 3, 6);
            spanning.spec.topology = Some(hint.into());
            assert!(
                run_with_view(&nodes, std::slice::from_ref(&spanning), true, view.clone())
                    .1
                    .is_empty()
            );
            assert_eq!(run_with_view(&nodes, &[spanning], false, view).1.len(), 1);
        }
    }
}

#[test]
fn mixed_fleet_schedules_native_and_file_blocks_with_independent_revision_checks() {
    let file = spur_core::block_file::BlockFile::parse("BlockName=b Nodes=n[2-3]").unwrap();
    let mut nodes = nodes(4);
    for node in &mut nodes[2..] {
        node.total_resources.fabric_binding_version = 2;
        node.total_resources.block_file_revision = Some(file.revision.clone());
        for gpu in node.total_resources.gpus_mut() {
            gpu.topology = None;
        }
    }
    let view = file.view("test", &nodes, now(), 90, true);
    let (_, assignments) = run_with_view(&nodes, &[job(1, 2, 3), job(2, 2, 3)], true, view);
    assert_eq!(assignments.len(), 2);
    let versions: std::collections::BTreeSet<_> = assignments
        .iter()
        .flat_map(|a| a.per_node_alloc.values())
        .map(|a| a.fabric_binding.as_ref().unwrap().version)
        .collect();
    assert_eq!(versions, [1, 2].into());
    nodes[2].total_resources.block_file_revision = None;
    let view = file.view("test", &nodes, now(), 90, true);
    let (_, assignments) = run_with_view(&nodes, &[job(3, 2, 3)], true, view);
    assert_eq!(assignments[0].nodes, ["n0", "n1"]);
    nodes[2].total_resources.block_file_revision = Some(file.revision.clone());
    nodes[0].total_resources.devices[0]
        .topology
        .as_mut()
        .unwrap()
        .fabric
        .as_mut()
        .unwrap()
        .fabric_domain_id = None;
    let view = file.view("test", &nodes, now(), 90, true);
    let (_, assignments) = run_with_view(&nodes, &[job(4, 2, 3)], true, view);
    assert_eq!(assignments[0].nodes, ["n2", "n3"]);
}

#[test]
fn explicit_requirements_bind_only_constrained_jobs_in_one_partition() {
    let nodes = nodes(4);
    let context = FabricSchedulingContext {
        view: FabricView::from_nodes("test", &nodes, now(), 90),
    };
    let topology = spur_core::topology::TopologyTree::from_fabric(&context.view);
    let parts = [Partition {
        name: "rack".into(),
        nodes: "ALL".into(),
        is_default: true,
        ..Default::default()
    }];
    let busy = HashMap::new();
    let cluster = ClusterState {
        preemption_handoffs: &std::collections::HashMap::new(),
        nodes: &nodes,
        partitions: &parts,
        reservations: &[],
        topologies: &spur_core::topology::TopologySet::single(
            spur_core::topology::DEFAULT_TOPOLOGY,
            spur_core::topology::Topology::Block(spur_core::topology::BlockTopology::from_tree(
                topology,
            )),
        ),
        fabric: Some(&context),
        busy_until: &busy,
        partition_node_usage: &Default::default(),
        script_placement_default: Default::default(),
    };
    let plain = job(1, 4, 6);
    let mut scheduler = BackfillScheduler::new(100);
    let assignments =
        scheduler.schedule_with(std::slice::from_ref(&plain), &cluster, now(), &mut AdmitAll);
    assert_eq!(assignments.len(), 1);
    assert!(assignments[0]
        .per_node_alloc
        .values()
        .all(|a| a.fabric_binding.is_none()));
    for field in ["vpod_id", "fabric_domain_id"] {
        let mut same = plain.clone();
        same.spec.constraint = Some(format!("same(gpu.{field})"));
        let mut scheduler = BackfillScheduler::new(100);
        assert!(scheduler
            .schedule_with(std::slice::from_ref(&same), &cluster, now(), &mut AdmitAll)
            .is_empty());
        same.spec.num_nodes = 2;
        same.spec.num_tasks = 2;
        same.spec.gpus = Some(GpuRequest::new(3, None));
        let assignments =
            scheduler.schedule_with(std::slice::from_ref(&same), &cluster, now(), &mut AdmitAll);
        assert_eq!(assignments.len(), 1);
        assert!(assignments[0]
            .per_node_alloc
            .values()
            .all(|a| a.fabric_binding.is_some()));
        let unavailable = ClusterState {
            preemption_handoffs: &std::collections::HashMap::new(),
            fabric: None,
            ..cluster
        };
        assert!(scheduler
            .schedule_with(&[same], &unavailable, now(), &mut AdmitAll)
            .is_empty());
    }
}

#[test]
fn same_fabric_prefers_smallest_suitable_block_at_equal_start() {
    let mut nodes = nodes(3);
    for gpu in nodes[2].total_resources.gpus_mut() {
        let fabric = gpu.topology.as_mut().unwrap().fabric.as_mut().unwrap();
        fabric.active_endpoints = vec!["0".into(), "1".into()];
        fabric.fabric_capacity = Some(2);
    }
    let (_, assignments) = run(&nodes, &[job(1, 1, 2)]);
    assert_eq!(assignments.len(), 1);
    assert_eq!(assignments[0].nodes, ["n2"]);
}

fn property_nodes(count: usize) -> Vec<Node> {
    let mut nodes = nodes(count);
    for node in &mut nodes {
        node.total_resources.fabric_binding_version =
            spur_core::gpu_binding::GPU_PROPERTIES_CAPABILITY;
        for (i, gpu) in node.total_resources.gpus_mut().enumerate() {
            let t = gpu.topology.as_mut().unwrap();
            t.vram_bytes = Some((if i == 0 { 24 } else { 192 }) * 1024_u64.pow(3));
            t.numa_node = Some(0);
            t.pci_root = Some("pci0001:00".into());
        }
    }
    nodes
}

fn property_run(nodes: &[Node], jobs: &[Job]) -> (BackfillScheduler, Vec<Assignment>) {
    property_run_with_handoffs(nodes, jobs, &HashMap::new())
}

fn property_run_with_handoffs(
    nodes: &[Node],
    jobs: &[Job],
    handoffs: &HashMap<String, Vec<JobId>>,
) -> (BackfillScheduler, Vec<Assignment>) {
    property_run_in(Partition::default(), nodes, jobs, handoffs)
}

/// [`property_run_with_handoffs`] with `policy`'s limits on the `rack` partition.
fn property_run_in(
    policy: Partition,
    nodes: &[Node],
    jobs: &[Job],
    handoffs: &HashMap<String, Vec<JobId>>,
) -> (BackfillScheduler, Vec<Assignment>) {
    let context = FabricSchedulingContext {
        view: FabricView::from_nodes("test", nodes, now(), 90),
    };
    let partitions = [Partition {
        name: "rack".into(),
        is_default: true,
        nodes: "ALL".into(),
        ..policy
    }];
    let busy = nodes
        .iter()
        .filter(|n| n.alloc_resources.has_devices())
        .map(|n| (n.name.clone(), now() + Duration::seconds(60)))
        .collect();
    let cluster = ClusterState {
        preemption_handoffs: handoffs,
        nodes,
        partitions: &partitions,
        reservations: &[],
        topologies: &spur_core::topology::TopologySet::default(),
        fabric: Some(&context),
        busy_until: &busy,
        partition_node_usage: &Default::default(),
        script_placement_default: Default::default(),
    };
    let mut scheduler = BackfillScheduler::new(100);
    let assignments = scheduler.schedule_with(jobs, &cluster, now(), &mut AdmitAll);
    (scheduler, assignments)
}

#[test]
fn gpu_properties_filter_devices_without_imposing_a_fabric_boundary() {
    let nodes = property_nodes(4);
    let mut request = job(1, 4, 4);
    request.spec.constraint = Some("gpu.type=test&gpu.vram>=192GiB".into());
    let (_, assignments) = property_run(&nodes, &[request.clone()]);
    assert_eq!(assignments.len(), 1);
    for alloc in assignments[0].per_node_alloc.values() {
        assert_eq!(alloc.device_ids("gpu"), vec![43]);
        assert!(alloc.gpu_binding.is_some());
        assert!(alloc.fabric_binding.is_none());
    }
    request.spec.constraint = Some("gpu.type=test&gpu.vram>=192GiB&same(gpu.vpod_id)".into());
    assert!(property_run(&nodes, &[request]).1.is_empty());
}

#[test]
fn gpu_bound_placement_applies_the_partition_memory_policy() {
    let nodes = property_nodes(1);
    let mut request = job(1, 1, 1);
    request.spec.constraint = Some("gpu.type=test&gpu.vram>=192GiB".into());
    request.spec.cpus_per_task = 1;
    request.spec.memory_per_cpu_mb = Some(300);
    let policy = Partition {
        max_mem_per_cpu: Some(100),
        ..Default::default()
    };
    let (_, assignments) = property_run_in(policy, &nodes, &[request], &HashMap::new());
    assert_eq!(assignments.len(), 1);
    assert_eq!(assignments[0].partition.as_deref(), Some("rack"));
    let alloc = &assignments[0].per_node_alloc["n0"];
    assert!(alloc.gpu_binding.is_some());
    assert_eq!((alloc.cpus, alloc.memory_mb), (3, 300));
}

#[test]
fn gpu_bound_placement_skips_a_partition_whose_max_mem_per_node_is_exceeded() {
    let nodes = property_nodes(1);
    let mut request = job(1, 1, 1);
    request.spec.constraint = Some("gpu.type=test&gpu.vram>=192GiB".into());
    request.spec.memory_per_node_mb = Some(512);
    let policy = Partition {
        max_mem_per_node: Some(256),
        ..Default::default()
    };
    assert!(property_run_in(policy, &nodes, &[request], &HashMap::new())
        .1
        .is_empty());
}

#[test]
fn gpu_root_and_numa_selection_enforce_scope_and_unknowns() {
    for field in ["pcie_root_id", "numa_node_id"] {
        let mut nodes = property_nodes(2);
        let mut request = job(1, 1, 2);
        request.spec.constraint = Some(format!("same(gpu.{field})"));
        assert_eq!(property_run(&nodes, &[request.clone()]).1.len(), 1);
        request.spec.num_nodes = 2;
        request.spec.num_tasks = 2;
        assert!(property_run(&nodes, &[request.clone()]).1.is_empty());
        request.spec.num_nodes = 1;
        request.spec.num_tasks = 1;
        for node in &mut nodes {
            let t = node.total_resources.devices[1].topology.as_mut().unwrap();
            if field == "pcie_root_id" {
                t.pci_root = None;
            } else {
                t.numa_node = None;
            }
        }
        assert!(property_run(&nodes, &[request]).1.is_empty());
    }
}

#[test]
fn property_projection_restores_nodes_between_candidate_groups() {
    let mut nodes = property_nodes(2);
    nodes[0].total_resources.devices[1]
        .topology
        .as_mut()
        .unwrap()
        .pci_root = Some("pci0002:00".into());
    for containment in [false, true] {
        let mut request = job(1, 1, 2);
        request.spec.exclusive = true;
        request.spec.constraint = Some(if containment {
            "same(gpu.pcie_root_id)&same(gpu.vpod_id)".into()
        } else {
            "same(gpu.pcie_root_id)".into()
        });
        let (_, assignments) = property_run(&nodes, &[request.clone()]);
        assert_eq!(assignments.len(), 1);
        assert_eq!(assignments[0].nodes, ["n1"]);
        assert_eq!(
            assignments[0].per_node_alloc["n1"].device_ids("gpu"),
            [42, 43]
        );
        let mut unavailable = nodes.clone();
        unavailable[1].state = spur_core::node::NodeState::Down;
        assert!(property_run(&unavailable, &[request]).1.is_empty());
    }
}

#[test]
fn every_gpu_must_match_even_for_exclusive_nodes() {
    let nodes = property_nodes(2);
    for exclusive in [false, true] {
        let mut request = job(1, 1, 2);
        request.spec.exclusive = exclusive;
        request.spec.constraint = Some("gpu.vram>=192GiB".into());
        assert!(property_run(&nodes, &[request]).1.is_empty());
    }
}

#[test]
fn physical_and_vpod_filters_respect_scoped_blocks() {
    let nodes = property_nodes(4);
    for expr in [
        "gpu.physical_pod_id=rack-1",
        "gpu.physical_pod_id!=rack-0",
        "same(gpu.physical_pod_id)&gpu.physical_pod_id=rack-1",
        "gpu.vpod_id=7&gpu.physical_pod_id=rack-1",
    ] {
        let mut request = job(1, 2, 3);
        request.spec.constraint = Some(expr.into());
        let (_, a) = property_run(&nodes, &[request]);
        assert_eq!(a.len(), 1, "{expr}");
        assert_eq!(a[0].nodes, vec!["n2", "n3"], "{expr}");
    }
    let mut request = job(1, 4, 5);
    request.spec.constraint = Some("gpu.vpod_id=7".into());
    assert!(property_run(&nodes, &[request]).1.is_empty());
}

#[test]
fn gpu_properties_keep_exact_ids_reserved_through_future_intervals() {
    let mut nodes = property_nodes(1);
    nodes[0]
        .alloc_resources
        .devices
        .insert("gpu".into(), vec![AllocatedDevice::injectable(43)]);
    let mut request = job(1, 1, 1);
    request.spec.constraint = Some("gpu.vram>=192GiB".into());
    let (scheduler, a) = property_run(&nodes, &[request]);
    assert!(a.is_empty());
    let interval = scheduler.timelines[0]
        .intervals
        .iter()
        .find(|i| i.job_id == Some(1))
        .unwrap();
    assert_eq!(interval.start, now() + Duration::seconds(60));
    assert_eq!(interval.resources.device_ids("gpu"), vec![43]);
    assert!(interval.resources.gpu_binding.is_some());
}

fn handoff_owner(id: u32, node: &str) -> Job {
    let mut owner = job(id, 1, 0);
    owner.spec.gpus = None;
    owner.spec.nodelist = Some(node.into());
    owner
}

fn property_job_on(id: u32, node: &str) -> Job {
    let mut request = job(id, 1, 1);
    request.spec.nodelist = Some(node.into());
    request.spec.constraint = Some("gpu.vram>=192GiB".into());
    request
}

#[test]
fn property_job_uses_a_node_its_handoff_owner_left_unused() {
    let nodes = property_nodes(2);
    let handoffs = HashMap::from([("n1".to_string(), vec![1])]);
    let jobs = [handoff_owner(1, "n0"), property_job_on(2, "n1")];
    let (scheduler, assignments) = property_run_with_handoffs(&nodes, &jobs, &handoffs);
    let placed: Vec<_> = assignments
        .iter()
        .map(|a| (a.job_id, a.nodes.clone()))
        .collect();
    assert_eq!(
        placed,
        [(1, vec!["n0".to_string()]), (2, vec!["n1".to_string()])]
    );
    assert_eq!(scheduler.released_handoffs(), [("n1".to_string(), 1)]);
}

#[test]
fn property_job_waits_for_its_handoff_owner_start_on_a_held_node() {
    let mut nodes = property_nodes(2);
    nodes[0].alloc_resources.cpus = 8;
    nodes[0].alloc_resources.devices.insert(
        "gpu".into(),
        vec![
            AllocatedDevice::injectable(42),
            AllocatedDevice::injectable(43),
        ],
    );
    let handoffs = HashMap::from([("n0".to_string(), vec![1])]);
    let jobs = [handoff_owner(1, "n0"), property_job_on(2, "n0")];
    let (scheduler, assignments) = property_run_with_handoffs(&nodes, &jobs, &handoffs);
    assert!(assignments.is_empty());
    let start_of = |id| {
        scheduler.timelines[0]
            .intervals
            .iter()
            .find(|i| i.job_id == Some(id))
            .map(|i| i.start)
    };
    let owner_start = start_of(1).expect("owner is planned");
    assert_eq!(owner_start, now() + Duration::seconds(60));
    assert_eq!(start_of(2), Some(owner_start));
}

#[test]
fn property_job_stays_off_a_node_whose_owner_is_not_planned() {
    let nodes = property_nodes(2);
    let handoffs = HashMap::from([("n1".to_string(), vec![1])]);
    let mut owner = handoff_owner(1, "n1");
    owner.spec.num_nodes = 3;
    owner.spec.num_tasks = 3;
    let jobs = [owner, property_job_on(2, "n1")];
    let (scheduler, assignments) = property_run_with_handoffs(&nodes, &jobs, &handoffs);
    assert!(assignments.is_empty());
    assert!(scheduler.timelines[1]
        .intervals
        .iter()
        .all(|i| i.job_id != Some(2)));
}

#[test]
fn property_owner_places_on_its_own_handed_off_node() {
    let nodes = property_nodes(2);
    let handoffs = HashMap::from([("n0".to_string(), vec![2])]);
    let (_, assignments) =
        property_run_with_handoffs(&nodes, &[property_job_on(2, "n0")], &handoffs);
    assert_eq!(assignments.len(), 1);
    assert_eq!(assignments[0].nodes, ["n0"]);
}

#[test]
fn property_co_owner_places_beside_an_unplanned_owner() {
    let nodes = property_nodes(2);
    let handoffs = HashMap::from([("n0".to_string(), vec![1, 2])]);
    let mut other = handoff_owner(1, "n0");
    other.spec.num_nodes = 3;
    other.spec.num_tasks = 3;
    let jobs = [other, property_job_on(2, "n0")];
    let (scheduler, assignments) = property_run_with_handoffs(&nodes, &jobs, &handoffs);
    assert_eq!(assignments.len(), 1);
    assert_eq!(assignments[0].job_id, 2);
    assert!(scheduler.released_handoffs().is_empty());
}

#[test]
fn property_owner_releases_its_unused_handed_off_node() {
    let nodes = property_nodes(2);
    let handoffs = HashMap::from([("n0".to_string(), vec![1]), ("n1".to_string(), vec![1])]);
    let jobs = [property_job_on(1, "n0"), handoff_owner(2, "n1")];
    let (scheduler, assignments) = property_run_with_handoffs(&nodes, &jobs, &handoffs);
    let ids: Vec<_> = assignments.iter().map(|a| a.job_id).collect();
    assert_eq!(ids, [1, 2]);
    assert_eq!(scheduler.released_handoffs(), [("n1".to_string(), 1)]);
}

#[test]
fn property_job_needs_every_owner_of_a_node_planned() {
    let nodes = property_nodes(2);
    let handoffs = HashMap::from([("n1".to_string(), vec![1, 2])]);
    let mut stuck = handoff_owner(2, "n1");
    stuck.spec.num_nodes = 3;
    stuck.spec.num_tasks = 3;
    let jobs = [handoff_owner(1, "n0"), stuck, property_job_on(3, "n1")];
    let (_, assignments) = property_run_with_handoffs(&nodes, &jobs, &handoffs);
    assert_eq!(
        assignments.iter().map(|a| a.job_id).collect::<Vec<_>>(),
        [1]
    );

    let jobs = [
        handoff_owner(1, "n0"),
        handoff_owner(2, "n0"),
        property_job_on(3, "n1"),
    ];
    let (_, assignments) = property_run_with_handoffs(&nodes, &jobs, &handoffs);
    assert_eq!(
        assignments.iter().map(|a| a.job_id).collect::<Vec<_>>(),
        [1, 2, 3]
    );
}

#[test]
fn property_job_listed_before_its_owner_stays_off_the_node() {
    let nodes = property_nodes(2);
    let handoffs = HashMap::from([("n1".to_string(), vec![1])]);
    let jobs = [property_job_on(2, "n1"), handoff_owner(1, "n0")];
    let (scheduler, assignments) = property_run_with_handoffs(&nodes, &jobs, &handoffs);
    assert_eq!(
        assignments.iter().map(|a| a.job_id).collect::<Vec<_>>(),
        [1]
    );
    assert!(scheduler.timelines[1]
        .intervals
        .iter()
        .all(|i| i.job_id != Some(2)));
}

#[test]
fn nics_follow_the_gpus_a_gpu_property_job_finally_gets() {
    let mut nodes = property_nodes(1);
    let root = |i: usize| format!("pci0000:{:02x}", i * 0x10);
    let numa = |i: usize| (i / 4) as u32;
    let template = nodes[0].total_resources.devices[1].clone();
    let mut devices = Vec::new();
    for i in 0..8 {
        let mut gpu = template.clone();
        gpu.stable_id = 0x1000 + i as u64;
        gpu.index = i as u32;
        let t = gpu.topology.as_mut().unwrap();
        t.pci_root = Some(root(i));
        t.numa_node = Some(numa(i));
        t.pci_bdf = Some(format!("0000:{:02x}:00.0", i + 1));
        t.fabric = None;
        devices.push(gpu);
    }
    for i in 0..8 {
        let mut nic = Device::new("nic", "pollara400", 0x2000 + i as u64, i as u32);
        nic.numa_node = Some(numa(i));
        nic.topology = Some(DeviceTopology {
            pci_root: Some(root(i)),
            numa_node: Some(numa(i)),
            ..Default::default()
        });
        devices.push(nic);
    }
    nodes[0].total_resources.devices = devices;
    // Held until +60 s, when the 7-GPU job is planned, so only GPU 7 is free
    // for the whole window of the 120 s job.
    nodes[0].alloc_resources = ResourceAllocations {
        cpus: 1,
        devices: [(
            "gpu".into(),
            vec![
                AllocatedDevice::injectable(0x1004),
                AllocatedDevice::injectable(0x1005),
            ],
        )]
        .into(),
        ..Default::default()
    };
    nodes[0].state = NodeState::Mixed;
    let higher = job(1, 1, 7);
    let mut paired = job(2, 1, 1);
    paired.spec.constraint = Some("gpu.type=test".into());
    paired.spec.gres = vec!["nic:1".into()];
    paired.spec.time_limit = Some(Duration::seconds(120));

    let (_, assignments) = property_run(&nodes, &[higher, paired]);

    let alloc = &assignments
        .iter()
        .find(|a| a.job_id == 2)
        .expect("the GPU-property job backfills now")
        .per_node_alloc["n0"];
    let numa_of = |ids: Vec<u64>, base: u64| -> Vec<u32> {
        ids.iter().map(|id| numa((id - base) as usize)).collect()
    };
    assert_eq!(
        numa_of(alloc.device_ids("nic"), 0x2000),
        numa_of(alloc.device_ids("gpu"), 0x1000),
        "NICs should sit beside the GPUs the job gets"
    );
}

#[test]
fn an_exclusive_gpu_property_job_keeps_every_nic() {
    let mut nodes = property_nodes(1);
    let nics = [0x2000_u64, 0x2001];
    for (index, id) in nics.iter().enumerate() {
        nodes[0]
            .total_resources
            .devices
            .push(Device::new("nic", "pollara400", *id, index as u32));
    }
    let mut exclusive = job(1, 1, 1);
    exclusive.spec.exclusive = true;
    exclusive.spec.constraint = Some("gpu.type=test".into());

    let (_, assignments) = property_run(&nodes, &[exclusive]);

    let alloc = &assignments
        .iter()
        .find(|a| a.job_id == 1)
        .expect("the exclusive GPU-property job starts")
        .per_node_alloc["n0"];
    assert_eq!(alloc.device_ids("nic"), nics.to_vec());
}
