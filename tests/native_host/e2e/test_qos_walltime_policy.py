# Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
# SPDX-License-Identifier: Apache-2.0

"""End-to-end coverage for partition and quality-of-service wall-time policy."""

import re
import time

import pytest

from cluster import parse_job_id, wait_job, wait_job_state


def _pending_reason(cluster, job_id: int) -> str:
    show = cluster.scontrol("show", "job", str(job_id))
    match = re.search(r"Reason=(\S+)", show)
    return match.group(1) if match else ""


def _wait_time_limit(cluster, job_id: int, timeout: int = 30) -> str:
    deadline = time.time() + timeout
    while time.time() < deadline:
        limit = cluster.squeue(
            ["-j", str(job_id), "-h", "-o", "%l", "-t", "all"]
        ).strip()
        if limit:
            return limit
        time.sleep(1)
    raise AssertionError(f"job {job_id} never appeared in squeue within {timeout}s")


def _wait_pending_reason(
    cluster, job_id: int, expected: str, timeout: int = 30
) -> None:
    deadline = time.time() + timeout
    while time.time() < deadline:
        if _pending_reason(cluster, job_id) == expected:
            return
        time.sleep(1)
    raise AssertionError(
        f"job {job_id} did not receive {expected!r}; "
        f"last reason was {_pending_reason(cluster, job_id)!r}"
    )


class TestPartitionAndQosWallTimePolicy:
    @pytest.fixture
    def cluster_config_overrides(self):
        return {
            "scheduler": {
                "default_time_limit_minutes": 0,
                "enforce_part_limits": "ALL",
            },
            "partitions": [
                {
                    "name": "default",
                    "state": "UP",
                    "default": True,
                    "nodes": "ALL",
                    "max_time": "00:02:00",
                }
            ],
        }

    def test_partition_ceiling_with_long_and_standard_qos(self, accounting_cluster):
        cluster = accounting_cluster
        cluster.sacctmgr(["add", "qos", "name=long-window", "maxwall=2"])
        cluster.sacctmgr(["add", "qos", "name=standard-window", "maxwall=1"])

        script = cluster.write_file("qos-walltime-policy.sh", "#!/bin/bash\nsleep 5\n")

        long_job = parse_job_id(
            cluster.sbatch_when_qos_ready(
                ["-J", "long-window", "-N", "1", "-q", "long-window", script],
            )
        )
        assert long_job is not None
        assert _wait_time_limit(cluster, long_job) == "2:00"
        assert wait_job(cluster, long_job, timeout=30) == "CD"

        standard_job = parse_job_id(
            cluster.sbatch_when_qos_ready(
                ["-J", "standard-window", "-N", "1", "-q", "standard-window", script],
            )
        )
        assert standard_job is not None
        assert _wait_time_limit(cluster, standard_job) == "1:00"
        assert wait_job(cluster, standard_job, timeout=30) == "CD"

        over_partition = cluster.cli_allow_fail(
            [
                "sbatch",
                "-J",
                "over-partition-wall",
                "-N",
                "1",
                "-q",
                "long-window",
                "-t",
                "3",
                script,
            ]
        )
        assert "Requested time limit is invalid" in over_partition, over_partition

        short_job = parse_job_id(
            cluster.sbatch_when_qos_ready(
                [
                    "-J",
                    "standard-over-wall",
                    "-N",
                    "1",
                    "-q",
                    "standard-window",
                    "-t",
                    "2",
                    script,
                ],
            )
        )
        assert short_job is not None
        try:
            wait_job_state(cluster, short_job, "PD", timeout=30)
            _wait_pending_reason(cluster, short_job, "QOSMaxWallDurationPerJobLimit")
        finally:
            cluster.cli_allow_fail(["scancel", str(short_job)])


class TestWallLimitsRejectedAtSubmit:
    @pytest.fixture
    def cluster_config_overrides(self):
        return {
            "scheduler": {"default_time_limit_minutes": 0},
            "partitions": [
                {"name": "default", "state": "UP", "default": True, "nodes": "ALL"}
            ],
        }

    def test_deny_on_limit_rejects_a_job_over_the_qos_maxwall(self, accounting_cluster):
        cluster = accounting_cluster
        cluster.sacctmgr(
            ["add", "qos", "name=deny-window", "maxwall=1", "flags=DenyOnLimit"]
        )
        script = cluster.write_file("deny-window.sh", "#!/bin/bash\nsleep 5\n")

        within = parse_job_id(
            cluster.sbatch_when_qos_ready(
                ["-J", "deny-within", "-N", "1", "-q", "deny-window", "-t", "1", script],
            )
        )
        assert within is not None
        assert wait_job(cluster, within, timeout=30) == "CD"

        code, out = cluster.cli_with_exit(
            ["sbatch", "-J", "deny-over", "-N", "1", "-q", "deny-window", "-t", "2", script]
        )
        assert code != 0, out
        assert "QOSMaxWallDurationPerJobLimit" in out, out

    def test_association_maxwall_rejects_under_a_qos_without_deny_on_limit(
        self, accounting_cluster
    ):
        cluster = accounting_cluster
        user = cluster.nodes[0].user
        cluster.sacctmgr(["add", "qos", "name=open-window"])
        cluster.sacctmgr(["add", "account", "name=wallcapped"])
        cluster.sacctmgr(
            [
                "add",
                "user",
                f"name={user}",
                "account=wallcapped",
                "maxwall=1",
                "qos=open-window",
                "defaultqos=open-window",
            ]
        )
        # Past the association cache refresh floor (10s), else the cap is not loaded.
        time.sleep(15)
        script = cluster.write_file("assoc-wall.sh", "#!/bin/bash\nsleep 5\n")

        within = parse_job_id(
            cluster.sbatch(["-J", "assoc-within", "-N", "1", "-A", "wallcapped", "-t", "1", script])
        )
        assert within is not None
        assert wait_job(cluster, within, timeout=30) == "CD"

        code, out = cluster.cli_with_exit(
            ["sbatch", "-J", "assoc-over", "-N", "1", "-A", "wallcapped", "-t", "2", script]
        )
        assert code != 0, out
        assert "AssocMaxWallDurationPerJobLimit" in out, out
