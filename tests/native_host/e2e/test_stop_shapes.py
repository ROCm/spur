# Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
# SPDX-License-Identifier: Apache-2.0

"""
Black-box end-to-end tests for how a stop reaches srun steps on every node of a job.

When a job is stopped with a kill wait, the supervisor that owns the job's lifetime on a node
usually finishes first (an allocation's holder exits on SIGTERM, an extern step completes on
the stop request). It must wait for the job's numbered srun steps, or a step that traps SIGTERM
is killed at once instead of after its kill wait. Needs two nodes.

Every test runs twice, with spurd as a regular user and as root.
"""

import re
import time

import pytest

from cluster import parse_job_id, wait_job, wait_until

_AUTH_ROOT = {"auth": {"allow_root_jobs": True}}

# Above the 30 s default so a fallback to it shows.
_TIMEOUT_KILL_WAIT_SECS = 40
# After its TERM the ticker outlives the kill wait, so only the SIGKILL ends it.
_TICKER_LIFETIME_AFTER_TERM_SECS = _TIMEOUT_KILL_WAIT_SECS + 10
# How long after the TERM the ticker must still have been writing ticks. A SIGKILL at the
# start of the stop would leave none; this sits well below the kill wait to leave room for
# the tick cadence and the agent's SIGKILL timing.
_MIN_TICKS_AFTER_TERM_SECS = 25
_TIME_LIMIT_MINUTES = 1
# The time limit, the 10 s enforcement tick, the kill wait and headroom for polling.
_JOB_END_WAIT_SECS = 60 + 10 + _TIMEOUT_KILL_WAIT_SECS + 60
_SRUN_WAIT_SECS = _JOB_END_WAIT_SECS + 60
_TICKER_START_WAIT_SECS = 60


@pytest.fixture(params=[False, True], ids=["user-spurd", "root-spurd"])
def agent_as_root(request):
    """Run every test in this module with spurd as a regular user and again as root."""
    return request.param


@pytest.fixture
def cluster_config_overrides():
    return {**_AUTH_ROOT, "scheduler": {"timeout_kill_wait_secs": _TIMEOUT_KILL_WAIT_SECS}}


def _write_ticker(cluster, prefix: str) -> tuple[str, str]:
    """A step that ticks once a second until stopped, traps TERM, logs it with a timestamp and
    keeps ticking for longer than the kill wait, then exits 0.

    The end is only set by the TERM, so the step cannot finish before the stop arrives.
    Returns the script and the per-node log it appends to.
    """
    log = f"{cluster.remote_dir}/{prefix}-ticker.log"
    script = cluster.write_file(
        f"{prefix}-ticker.sh",
        "#!/bin/bash\n"
        f"log={log}\n"
        'echo "START $(date +%s) ${SPUR_JOB_ID:-}" >> "$log"\n'
        "end=999999\n"
        "trap 'echo \"TERM $(date +%s)\" >> \"$log\"; "
        f"end=$((SECONDS + {_TICKER_LIFETIME_AFTER_TERM_SECS}))' TERM\n"
        'while [ "$SECONDS" -lt "$end" ]; do echo "TICK $(date +%s)" >> "$log"; sleep 1; done\n'
        "exit 0\n",
        all_nodes=True,
    )
    return script, log


def _timestamps(content: str, kind: str) -> list[int]:
    return [int(m.group(1)) for m in re.finditer(rf"^{kind} (\d+)(?: \d*)?$", content, re.MULTILINE)]


def _wait_tickers_started(cluster, log: str) -> None:
    wait_until(
        lambda: all(_timestamps(node.read_file(log), "START") for node in cluster.nodes),
        timeout_s=_TICKER_START_WAIT_SECS, interval_s=1,
        desc="the ticker to start on every node",
    )


def _assert_kept_ticking_after_term(cluster, log: str, context: str) -> None:
    for node, name in zip(cluster.nodes, cluster.node_names):
        content = node.read_file(log)
        terms = _timestamps(content, "TERM")
        assert terms, f"{name}: the step never logged SIGTERM ({context}):\n{content}"
        ticks = _timestamps(content, "TICK")
        kept = max(ticks, default=terms[0]) - terms[0]
        assert kept >= _MIN_TICKS_AFTER_TERM_SECS, (
            f"{name}: the step kept ticking only {kept}s after SIGTERM, but its kill wait is "
            f"{_TIMEOUT_KILL_WAIT_SECS}s ({context}):\n{content}"
        )


def _started_job_id(cluster, log: str) -> int | None:
    """The job id the ticker saw in its environment, from its START line."""
    for node in cluster.nodes:
        match = re.search(r"^START \d+ (\d+)$", node.read_file(log), re.MULTILINE)
        if match:
            return int(match.group(1))
    return None


def _batch_host(cluster, marker: str) -> str:
    """The node whose batch script wrote *marker*, never assumed to be node 0."""
    for node, name in zip(cluster.nodes, cluster.node_names):
        if node.read_file(marker).strip():
            return name
    return "unknown"


def test_time_limit_kill_wait_holds_on_every_node(cluster):
    ticker, log = _write_ticker(cluster, "tl-batch")
    marker = f"{cluster.remote_dir}/tl-batch-host.marker"
    script = cluster.write_file(
        "tl-batch.sh",
        "#!/bin/bash\n"
        f"hostname >> {marker}\n"
        f"srun -N2 {ticker}\n",
    )
    job_id = parse_job_id(cluster.sbatch([
        "-N2", "--script-placement=batch-host", "-t", str(_TIME_LIMIT_MINUTES), script,
    ]))
    assert job_id is not None, "submit failed"

    try:
        _wait_tickers_started(cluster, log)
        # The batch host's ticker is a step of the job, so its log is complete only
        # once the job has ended.
        assert wait_job(cluster, job_id, timeout=_JOB_END_WAIT_SECS) == "TO", (
            f"the job must end TIMEOUT once the kill wait is over:\n{cluster.debug_job(job_id)}"
        )
        # On a root spurd the batch host's script is the namespace's init and ignores the
        # untrapped TERM, so its step keeps ticking there as well.
        _assert_kept_ticking_after_term(
            cluster, log, f"time limit, batch host {_batch_host(cluster, marker)}"
        )
    finally:
        cluster.cli_allow_fail(["scancel", str(job_id)])


def test_standalone_srun_keeps_its_kill_wait(cluster):
    ticker, log = _write_ticker(cluster, "tl-srun")

    started = time.time()
    cluster.srun_with_exit(
        ["-N2", "-t", str(_TIME_LIMIT_MINUTES), ticker], timeout=_SRUN_WAIT_SECS
    )

    assert time.time() - started >= 60, "the srun must have run into its time limit"
    job_id = _started_job_id(cluster, log)
    assert job_id is not None, "the ticker never recorded its job id"
    # srun can return before the other node's step has ended.
    state = wait_job(cluster, job_id, timeout=_JOB_END_WAIT_SECS)
    assert state == "TO", f"the job must end TIMEOUT, got {state}:\n{cluster.debug_job(job_id)}"
    _assert_kept_ticking_after_term(cluster, log, "time limit, standalone srun")
