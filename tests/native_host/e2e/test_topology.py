# Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
# SPDX-License-Identifier: Apache-2.0

"""Slurm network topologies: topology files, placement and job options.

The 4-node layout used throughout: leaf0 = nodes 0-1, leaf1 = nodes 2-3,
and blocks b0 = nodes 0-1, b1 = nodes 2-3.
"""

import re

import pytest

from cluster import parse_job_id, wait_job_state


def _require_four(cluster):
    if len(cluster.node_names) < 4:
        pytest.skip("requires four compute nodes")
    return cluster.node_names[:4]


def _tree_yaml(names, spine=True):
    leaf0, leaf1 = ",".join(names[:2]), ",".join(names[2:4])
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
