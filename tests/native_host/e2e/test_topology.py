# Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
# SPDX-License-Identifier: Apache-2.0

"""Slurm network topologies: topology files, placement and job options.

The 4-node layout used throughout: leaf0 = nodes 0-1, leaf1 = nodes 2-3,
and blocks b0 = nodes 0-1, b1 = nodes 2-3.
"""

import re

import pytest

from cluster import parse_job_id, wait_job_state, wait_node_state, wait_until


def _require_four(cluster):
    if len(cluster.node_names) < 4:
        pytest.skip("requires four compute nodes")
    return cluster.node_names[:4]


def _tree_yaml(names, spine=True, leaves=((0, 1), (2, 3))):
    leaf0, leaf1 = (",".join(names[i] for i in leaf) for leaf in leaves)
    lines = [
        "- topology: ib",
        "  cluster_default: true",
        "  tree:",
        "    switches:",
        "      - switch: leaf0",
        f"        nodes: {leaf0}",
        "      - switch: leaf1",
        f"        nodes: {leaf1}",
    ]
    if spine:
        lines += ["      - switch: spine", "        children: leaf0,leaf1"]
    return "\n".join(lines) + "\n"


def _write_topology(cluster, body, name="topology.yaml"):
    return cluster.write_file(name, body, executable=False)


def _submit(cluster, *args, seconds=120):
    out = cluster.sbatch([*args, "--wrap", f"sleep {seconds}"])
    job_id = parse_job_id(out)
    assert job_id, out
    return job_id


def _allocated(cluster, job_id):
    show = cluster.scontrol("show", "job", str(job_id))
    nodelist = re.search(r"\bNodeList=([^\s]+)", show).group(1)
    return set(cluster.scontrol("show", "hostnames", nodelist).split())


def _cancel(cluster, *job_ids):
    if job_ids:
        cluster.cli(["scancel", *(str(job_id) for job_id in job_ids)])


def _wait_idle(cluster, names):
    """A cancelled job holds its nodes until it completes; placement checks
    that follow need every node free again."""
    for name in names:
        wait_node_state(cluster, name, ("idle",))


def _partition(cluster, name):
    """The named partition's record; ``show partition NAME`` prints them all."""
    show = cluster.scontrol("show", "partition", name)
    records = re.split(r"\n(?=PartitionName=)", show)
    return next(r for r in records if r.startswith(f"PartitionName={name}\n")
                or r.startswith(f"PartitionName={name} "))


def test_legacy_topology_keeps_hint_only_placement(unstarted_cluster):
    """E1: a legacy [topology] section still lets a job span leaves."""
    c = unstarted_cluster
    names = _require_four(c)
    c.start({"topology": {"plugin": "tree", "switches": [
        {"name": "leaf0", "nodes": ",".join(names[:2])},
        {"name": "leaf1", "nodes": ",".join(names[2:4])},
    ]}})
    plain = _submit(c, "-N", "3")
    wait_job_state(c, plain, "R", timeout=60)
    assert len(_allocated(c, plain)) == 3
    _cancel(c, plain)
    hinted = _submit(c, "-N", "3", "--topology=tree")
    wait_job_state(c, hinted, "R", timeout=60)
    assert len(_allocated(c, hinted)) == 3
    _cancel(c, hinted)


def test_reconfigure_keeps_the_last_valid_topology_file(unstarted_cluster):
    """E7: an invalid topology file is rejected and the running one stays."""
    c = unstarted_cluster
    names = _require_four(c)
    path = _write_topology(c, _tree_yaml(names))
    c.start({"topology": {"file": path}})

    code, out = c.cli_with_exit(["scontrol", "topology", "validate", "--format", "slurm", path])
    assert code == 0, out
    assert "TopologyName=ib Type=tree Default=yes" in out, out

    _write_topology(c, "- topology: broken\n  ring: {}\n")
    code, out = c.cli_with_exit(["scontrol", "reconfigure"])
    assert code != 0, out
    assert "ring" in out, out

    _write_topology(c, _tree_yaml(names))
    code, out = c.cli_with_exit(["scontrol", "reconfigure"])
    assert code == 0, out


def test_each_partition_uses_its_own_topology(unstarted_cluster):
    """E3: a partition names its topology; another keeps the cluster default."""
    c = unstarted_cluster
    names = _require_four(c)
    # Leaves pair nodes 0+2 and 1+3, so locality differs from plain node order.
    body = "\n".join([
        "- topology: flat",
        "  cluster_default: true",
        "  flat: true",
        "- topology: ib",
        "  tree:",
        "    switches:",
        "      - switch: leaf-a",
        f"        nodes: {names[0]},{names[2]}",
        "      - switch: leaf-b",
        f"        nodes: {names[1]},{names[3]}",
    ]) + "\n"
    path = _write_topology(c, body)
    all_nodes = ",".join(names)
    partition = {"state": "UP", "nodes": all_nodes, "max_time": "24:00:00",
                 "default_time": "10:00"}
    c.start({
        "topology": {"file": path},
        "partitions": [
            {"name": "default", "default": True, **partition},
            {"name": "ib", "topology": "ib", **partition},
        ],
    })
    assert "Topology=ib" in _partition(c, "ib")
    assert "Topology=" not in _partition(c, "default")

    code, out = c.cli_with_exit(["scontrol", "update", "PartitionName=default", "Topology=nope"])
    assert code != 0 and "unknown topology" in out, out

    leaves = ({names[0], names[2]}, {names[1], names[3]})
    job = _submit(c, "-p", "ib", "-N", "2", "--topology=tree")
    wait_job_state(c, job, "R", timeout=60)
    assert _allocated(c, job) in leaves
    _cancel(c, job)
    _wait_idle(c, names)

    # The flat default partition places without the ib topology.
    job = _submit(c, "-N", "2", "--topology=tree")
    wait_job_state(c, job, "R", timeout=60)
    assert len(_allocated(c, job)) == 2
    _cancel(c, job)
    _wait_idle(c, names)

    c.scontrol("update", "PartitionName=default", "Topology=ib")
    assert "Topology=ib" in _partition(c, "default")
    job = _submit(c, "-N", "2", "--topology=tree")
    wait_job_state(c, job, "R", timeout=60)
    assert _allocated(c, job) in leaves
    _cancel(c, job)
    c.scontrol("update", "PartitionName=default", "Topology=")
    assert "Topology=" not in _partition(c, "default")


def test_show_topology_prints_slurm_records(unstarted_cluster):
    """E6: scontrol show topology uses Slurm's format; the fabric view moved."""
    c = unstarted_cluster
    names = _require_four(c)
    path = _write_topology(c, _tree_yaml(names))
    c.start({"topology": {"file": path}})

    out = c.scontrol("show", "topology")
    lines = out.strip().splitlines()
    assert any(line.startswith("SwitchName=leaf0 Level=0 LinkSpeed=1 Nodes=") for line in lines), out
    spine = [line for line in lines if line.startswith("SwitchName=spine ")]
    assert spine and "Level=1" in spine[0] and "Switches=leaf[0-1]" in spine[0], out
    spine_nodes = re.search(r"\bNodes=(\S+)", spine[0])
    assert spine_nodes, out
    assert set(c.scontrol("show", "hostnames", spine_nodes.group(1)).split()) == set(names), out

    out = c.scontrol("show", "topology", f"node={names[3]}")
    assert "SwitchName=leaf0" not in out and "SwitchName=leaf1" in out, out
    out = c.scontrol("show", "topology", "switch=leaf1")
    assert out.startswith("SwitchName=leaf1 "), out

    code, out = c.cli_with_exit(["scontrol", "topology", "show"])
    assert code == 0, out
    assert all(field in out for field in ("Namespace=", "Blocks=", "UnresolvedGPUs=")), out
    assert "SwitchName=" not in out, out


def test_tree_topology_is_enforced(unstarted_cluster):
    """E2: jobs stay under one switch; leaves without a common parent never combine."""
    c = unstarted_cluster
    names = _require_four(c)
    # Leaves pair nodes 0+2 and 1+3, so plain node order would span them.
    paired = ((0, 2), (1, 3))
    path = _write_topology(c, _tree_yaml(names, spine=False, leaves=paired))
    c.start({"topology": {"file": path}})

    pair = _submit(c, "-N", "2")
    wait_job_state(c, pair, "R", timeout=60)
    assert _allocated(c, pair) in ({names[0], names[2]}, {names[1], names[3]}), _allocated(c, pair)
    _cancel(c, pair)

    wide = _submit(c, "-N", "3")

    def topology_reason():
        show = c.scontrol("show", "job", str(wide))
        return show if "topology" in show.lower() else None

    show = wait_until(topology_reason, timeout_s=60,
                      desc="topology pending description")
    assert "JobState=PENDING" in show, show

    _write_topology(c, _tree_yaml(names, spine=True, leaves=paired))
    code, out = c.cli_with_exit(["scontrol", "reconfigure"])
    assert code == 0, out
    wait_job_state(c, wide, "R", timeout=60)
    assert len(_allocated(c, wide)) == 3
    _cancel(c, wide)


def test_switches_waits_for_one_leaf_then_spans(unstarted_cluster):
    """E4: --switches holds a job to one leaf until its wait runs out."""
    c = unstarted_cluster
    names = _require_four(c)
    path = _write_topology(c, _tree_yaml(names, spine=True))
    c.start({"topology": {"file": path}})

    busy = [_submit(c, "-N", "1", "--exclusive", "-w", node) for node in (names[1], names[3])]
    for job in busy:
        wait_job_state(c, job, "R", timeout=60)

    job = _submit(c, "-N", "2", "--switches=1@1")
    wait_job_state(c, job, "PD", timeout=30)

    def switch_reason():
        show = c.scontrol("show", "job", str(job))
        return show if "leaf switch" in show else None

    show = wait_until(switch_reason, timeout_s=30, desc="switch pending description")
    assert "Switches=1@00:01:00" in show, show
    wait_job_state(c, job, "R", timeout=150)
    assert _allocated(c, job) == {names[0], names[2]}
    _cancel(c, job, *busy)


def _block_yaml(names, sizes="[2, 4]"):
    return "\n".join([
        "- topology: rack",
        "  cluster_default: true",
        "  block:",
        f"    block_sizes: {sizes}",
        "    blocks:",
        "      - block: b0",
        f"        nodes: {names[0]},{names[1]}",
        "      - block: b1",
        f"        nodes: {names[2]},{names[3]}",
    ]) + "\n"


def _block_of(names, node):
    return 0 if node in names[:2] else 1


def test_show_topology_prints_aggregated_blocks(unstarted_cluster):
    """E5d: a node filter spanning both base blocks matches their aggregate."""
    c = unstarted_cluster
    names = _require_four(c)
    path = _write_topology(c, _block_yaml(names))
    c.start({"topology": {"file": path}})

    out = c.scontrol("show", "topology", f"node={names[1]},{names[2]}")
    assert out.startswith("AggregatedBlock=b[0-1] BlockIndex=2 "), out
    assert out.rstrip().endswith(" BlockSize=4"), out
    assert "BlockName=" not in out, out


def test_block_topology_is_enforced(unstarted_cluster):
    """E5a: a job stays inside one block while one fits it."""
    c = unstarted_cluster
    names = _require_four(c)
    path = _write_topology(c, _block_yaml(names, sizes="[2]"))
    c.start({"topology": {"file": path}})

    pair = _submit(c, "-N", "2")
    wait_job_state(c, pair, "R", timeout=60)
    assert len({_block_of(names, node) for node in _allocated(c, pair)}) == 1
    _cancel(c, pair)

    busy = [_submit(c, "-N", "1", "--exclusive", "-w", node) for node in (names[1], names[3])]
    for job in busy:
        wait_job_state(c, job, "R", timeout=60)
    waiting = _submit(c, "-N", "2")
    wait_job_state(c, waiting, "PD", timeout=30)
    _cancel(c, busy[0])
    wait_job_state(c, waiting, "R", timeout=60)
    assert _allocated(c, waiting) == {names[0], names[1]}
    _cancel(c, waiting, busy[1])


def test_segments_split_a_job_across_blocks(unstarted_cluster):
    """E5b: --segment puts each segment in its own block."""
    c = unstarted_cluster
    names = _require_four(c)
    path = _write_topology(c, _block_yaml(names, sizes="[2, 4]"))
    c.start({"topology": {"file": path}})

    job = _submit(c, "-N", "4", "--segment=2")
    wait_job_state(c, job, "R", timeout=60)
    assert _allocated(c, job) == set(names)
    assert "SegmentSize=2" in c.scontrol("show", "job", str(job))
    _cancel(c, job)

    code, out = c.sbatch_with_exit(["-N", "3", "--segment=2", "--wrap", "true"])
    assert code != 0 and "segment size 2" in out, out


def test_exclusive_topo_keeps_its_base_block(unstarted_cluster):
    """E5c: --exclusive=topo holds the rest of its base block."""
    c = unstarted_cluster
    names = _require_four(c)
    path = _write_topology(c, _block_yaml(names, sizes="[2]"))
    c.start({"topology": {"file": path}})

    holder = _submit(c, "-N", "1", "--exclusive=topo")
    wait_job_state(c, holder, "R", timeout=60)
    (held,) = _allocated(c, holder)
    other = [_submit(c, "-N", "1") for _ in range(2)]
    for job in other:
        wait_job_state(c, job, "R", timeout=60)
        (node,) = _allocated(c, job)
        assert _block_of(names, node) != _block_of(names, held), (node, held)
    _cancel(c, holder, *other)


def test_hostlist_functions_name_topology_units(unstarted_cluster):
    """E8: block{}/blockwith{} in partitions, --nodelist, --exclude and sinfo."""
    c = unstarted_cluster
    names = _require_four(c)
    path = _write_topology(c, _block_yaml(names, sizes="[2]"))
    partition = {"state": "UP", "max_time": "24:00:00", "default_time": "10:00"}
    c.start({
        "topology": {"file": path},
        "partitions": [
            {"name": "default", "default": True, "nodes": ",".join(names), **partition},
            {"name": "rack1", "nodes": "block{b1}", **partition},
        ],
    })
    show = _partition(c, "rack1")
    nodes = re.search(r"\bNodes=([^\s]+)", show).group(1)
    assert set(c.scontrol("show", "hostnames", nodes).split()) == set(names[2:4]), show

    sinfo = c.cli(["sinfo", "-h", "-N", "-o", "%N", "-n", f"blockwith{{{names[0]}}}"])
    assert set(sinfo.split()) == set(names[:2]), sinfo

    pinned = _submit(c, "-N", "2", "--exclusive", "-w", f"blockwith{{{names[3]}}}")
    wait_job_state(c, pinned, "R", timeout=60)
    assert _allocated(c, pinned) == set(names[2:4])

    spared = _submit(c, "-N", "1", "-x", "block{b0}")
    wait_job_state(c, spared, "PD", timeout=30)
    _cancel(c, pinned)
    wait_job_state(c, spared, "R", timeout=60)
    assert _allocated(c, spared) <= set(names[2:4])
    _cancel(c, spared)

    code, out = c.cli_with_exit(["sbatch", "-w", "block{nope}", "--wrap", "true"])
    assert code != 0 and "no unit" in out, out


def test_jobs_see_their_topology_address(unstarted_cluster):
    """E9: SLURM_TOPOLOGY_ADDR(_PATTERN) and SLURM_JOB_SEGMENT_SIZE."""
    c = unstarted_cluster
    names = _require_four(c)
    path = _write_topology(c, _tree_yaml(names))
    c.start({"topology": {"file": path}})

    out = f"{c.remote_dir}/topo-addr.out"
    job = c.sbatch([
        "-N", "1", "-w", names[3], "-o", out, "--wrap",
        'echo "ADDR=$SLURM_TOPOLOGY_ADDR PATTERN=$SLURM_TOPOLOGY_ADDR_PATTERN"; '
        'srun -N 1 sh -c \'echo "STEP=$SLURM_TOPOLOGY_ADDR"\'; echo TOPO_DONE',
    ])
    assert parse_job_id(job), job
    content = c.wait_output(out, "TOPO_DONE", timeout=120)
    assert f"ADDR=spine.leaf1.{names[3]} PATTERN=switch.switch.node" in content, content
    assert f"STEP=spine.leaf1.{names[3]}" in content, content


def test_segment_size_reaches_the_job_environment(unstarted_cluster):
    """E9: a block job sees its segment size and block address."""
    c = unstarted_cluster
    names = _require_four(c)
    path = _write_topology(c, _block_yaml(names, sizes="[2]"))
    c.start({"topology": {"file": path}})

    out = f"{c.remote_dir}/segment-env.out"
    job = c.sbatch([
        "-N", "2", "--segment=2", "-o", out, "--wrap",
        'echo "SEG=$SLURM_JOB_SEGMENT_SIZE PATTERN=$SLURM_TOPOLOGY_ADDR_PATTERN"; echo SEG_DONE',
    ])
    assert parse_job_id(job), job
    content = c.wait_output(out, "SEG_DONE", timeout=120)
    assert "SEG=2 PATTERN=block.node" in content, content
