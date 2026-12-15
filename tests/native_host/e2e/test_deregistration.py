# Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
# SPDX-License-Identifier: Apache-2.0

"""
E2E tests for node deregistration.

Covers: graceful drain+remove, forced eviction, dead-node auto-cleanup,
agent shutdown keeping the node as down, and the bug fix for failing jobs
on downed nodes.
"""

import time

import pytest

from cluster import (
    parse_job_id, job_state, wait_node_gone, wait_node_state, wait_until,
)


def _wait_job_terminal(cluster, job_id, timeout=120):
    """Wait for a job to reach any terminal state including NODE_FAIL."""
    terminal = {"CD", "F", "CA", "TO", "NF", "PR", "DL", "OOM"}
    deadline = time.time() + timeout
    last = ""
    while time.time() < deadline:
        sq = cluster.squeue_all()
        state = job_state(sq, job_id)
        if state in terminal:
            return state
        if state is not None:
            last = state
        time.sleep(2)
    raise TimeoutError(
        f"Job {job_id} did not reach terminal state within {timeout}s (last: {last})"
    )


def _kill_agent(cluster, node_index):
    """Kill the spurd process on a specific node (SIGKILL, no deregister)."""
    node = cluster.nodes[node_index]
    prefix = cluster._sudo_prefix() if cluster.agent_as_root else ""
    node.exec_allow_fail(
        f"{prefix}pkill -9 -f '{cluster.bin_dir}/spurd' 2>/dev/null || true"
    )


def _sigterm_agent(cluster, node_index):
    """Send SIGTERM to spurd on a specific node (graceful deregister)."""
    node = cluster.nodes[node_index]
    prefix = cluster._sudo_prefix() if cluster.agent_as_root else ""
    node.exec_allow_fail(
        f"{prefix}pkill -TERM -f '{cluster.bin_dir}/spurd' 2>/dev/null || true"
    )


class TestDrainAndRemove:
    """Test graceful drain + remove path."""

    def test_drain_and_remove(self, multi_node_cluster):
        cluster = multi_node_cluster
        node0 = cluster.node_names[0]

        cluster.cli(["spur", "node", "drain", node0, "--reason", "maintenance"])
        wait_node_state(cluster, node0, ["drain"])

        out = cluster.sinfo()
        assert "drain" in out.lower()

        reasons = cluster.cli(["sinfo", "-R"])
        assert "maintenance" in reasons and node0 in reasons, reasons

        script = cluster.write_file(
            "drain_test.sh", "#!/bin/bash\nsleep 1\necho done\n"
        )
        sbatch_out = cluster.sbatch(["-N1", script])
        job_id = parse_job_id(sbatch_out)
        assert job_id is not None
        state = _wait_job_terminal(cluster, job_id)
        assert state == "CD", f"expected COMPLETED, got {state}"

        cluster.cli(["spur", "node", "remove", node0])
        wait_node_gone(cluster, node0)


class TestForcedEviction:
    """Test forced node removal with running jobs."""

    def test_force_remove_kills_jobs(self, multi_node_cluster):
        cluster = multi_node_cluster
        node0 = cluster.node_names[0]

        script = cluster.write_file(
            "long_sleep.sh", "#!/bin/bash\nsleep 600\n"
        )
        sbatch_out = cluster.sbatch(["-N1", f"--nodelist={node0}", script])
        job_id = parse_job_id(sbatch_out)
        assert job_id is not None

        deadline = time.time() + 30
        while time.time() < deadline:
            sq = cluster.squeue_all()
            if job_state(sq, job_id) == "R":
                break
            time.sleep(1)
        assert job_state(cluster.squeue_all(), job_id) == "R"

        cluster.cli([
            "spur", "node", "remove", node0, "--force",
            "--reason", "eviction test",
        ])

        state = _wait_job_terminal(cluster, job_id)
        assert state == "NF", f"expected NODE_FAIL, got {state}"
        wait_node_gone(cluster, node0)

    def test_remove_blocked_by_running_jobs(self, multi_node_cluster):
        cluster = multi_node_cluster
        node0 = cluster.node_names[0]

        script = cluster.write_file(
            "block_sleep.sh", "#!/bin/bash\nsleep 600\n"
        )
        sbatch_out = cluster.sbatch(["-N1", f"--nodelist={node0}", script])
        job_id = parse_job_id(sbatch_out)
        assert job_id is not None

        deadline = time.time() + 30
        while time.time() < deadline:
            sq = cluster.squeue_all()
            if job_state(sq, job_id) == "R":
                break
            time.sleep(1)

        out = cluster.cli_allow_fail(["spur", "node", "remove", node0])
        assert "running jobs" in out.lower() or "failed_precondition" in out.lower(), (
            f"expected rejection, got: {out}"
        )

        assert node0 in cluster.sinfo_nodes()
        cluster.scancel(str(job_id))


class TestAgentSelfDeregistration:
    """A SIGTERM'd agent leaves its node in the inventory as down, and the
    node returns to idle once the agent is back."""

    def test_agent_sigterm_marks_node_down_and_keeps_it(self, multi_node_cluster):
        cluster = multi_node_cluster
        node1 = cluster.node_names[1]

        _sigterm_agent(cluster, 1)
        wait_node_state(cluster, node1, ["down"], timeout=30)
        assert node1 in cluster.sinfo_nodes()
        reasons = cluster.cli(["sinfo", "-R"])
        assert "agent shutdown" in reasons and node1 in reasons, reasons

        # One health tick (30s) must pass without the node flapping to idle
        # while no agent is running.
        time.sleep(35)
        assert cluster.sinfo_nodes().get(node1, "").startswith("down")

        # WAL replay stamps a heartbeat on every node; the restarted
        # controller must still hold the node down with its reason.
        cluster.restart_controller()
        reasons = cluster.cli(["sinfo", "-R"])
        assert "agent shutdown" in reasons and node1 in reasons, reasons
        time.sleep(35)
        assert cluster.sinfo_nodes().get(node1, "").startswith("down")

        cluster.restart_agent(1)
        wait_node_state(cluster, node1, ["idle"], timeout=90)

    def test_agent_sigterm_during_startup_marks_node_down(self, multi_node_cluster):
        cluster = multi_node_cluster
        node1 = cluster.node_names[1]
        node = cluster.nodes[1]

        # spurd's k0s probes run after it registers and before it serves, so a slow
        # systemctl (under its 10s probe bound) holds a registered agent in startup.
        real_systemctl = node.exec("command -v systemctl").strip()
        shim = cluster.write_file(
            "slow-systemctl/systemctl",
            f'#!/bin/sh\nsleep 8\nexec {real_systemctl} "$@"\n',
            all_nodes=True,
        )
        path = node.exec('printf %s "$PATH"').strip()
        cluster.agent_env = {"PATH": f"{shim.rsplit('/', 1)[0]}:{path}"}

        # SIGKILL keeps the node idle: a deregistered node returns only on a later
        # health tick, after the new agent has finished starting.
        _kill_agent(cluster, 1)
        cluster.restart_agent(1)
        wait_until(
            lambda: "registered with controller" in cluster.spurd_log(1),
            timeout_s=60, interval_s=1, desc="restarted agent registration",
        )
        assert "agent gRPC server listening" not in cluster.spurd_log(1), (
            "spurd finished starting before the SIGTERM:\n" + cluster.spurd_log(1)
        )
        _sigterm_agent(cluster, 1)

        wait_node_state(cluster, node1, ["down"], timeout=60)
        reasons = cluster.cli(["sinfo", "-R"])
        assert "agent shutdown" in reasons and node1 in reasons, reasons


class TestDownNodeFailsJobs:
    """Verify the bug fix: jobs on downed nodes transition to NODE_FAIL."""

    # Agents heartbeat every 30s (hardcoded in spurd); a value at or below
    # that makes a live node's heartbeat look stale to most health ticks and
    # it never recovers. Keep well above 30s so only a truly dead agent trips it.
    HB_TIMEOUT = 60
    # Pinned so the DOWN budget below is exact: DOWN needs two failed probes a
    # health pass apart.
    HEALTH_TICK = 30

    @pytest.fixture
    def cluster_config_overrides(self):
        return {
            "controller": {
                "heartbeat_timeout_secs": self.HB_TIMEOUT,
                "health_tick_secs": self.HEALTH_TICK,
            }
        }

    def test_down_node_fails_jobs(self, multi_node_cluster):
        cluster = multi_node_cluster
        node0 = cluster.node_names[0]

        # A freshly-elected leader withholds DOWN-marking until HB_TIMEOUT has
        # elapsed since leadership was observed, and that observation can miss
        # the first health tick — wait it out so detection below measures
        # normal operation, not the startup grace window.
        time.sleep(2 * self.HB_TIMEOUT)

        script = cluster.write_file(
            "down_sleep.sh", "#!/bin/bash\nsleep 600\n"
        )
        sbatch_out = cluster.sbatch(["-N1", f"--nodelist={node0}", script])
        job_id = parse_job_id(sbatch_out)
        assert job_id is not None

        deadline = time.time() + 30
        while time.time() < deadline:
            sq = cluster.squeue_all()
            if job_state(sq, job_id) == "R":
                break
            time.sleep(1)
        assert job_state(cluster.squeue_all(), job_id) == "R"

        _kill_agent(cluster, 0)

        # Timeout to stale, then two failed probes one health pass apart.
        budget = self.HB_TIMEOUT + 2 * self.HEALTH_TICK + 30
        state = _wait_job_terminal(cluster, job_id, timeout=budget)
        assert state == "NF", f"expected NODE_FAIL, got {state}"
