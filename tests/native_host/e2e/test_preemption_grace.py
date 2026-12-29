# Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
# SPDX-License-Identifier: Apache-2.0

"""
Black-box end-to-end tests for the preemption grace (GraceTime) and the kill waits.

A victim with a grace is warned (SIGCONT, SIGTERM to its srun steps only) and stays RUNNING
until the deadline, then the partition's preempt_mode cancels or requeues it. Needs Postgres
on node 0 for the preemption tests (accounting_cluster fixture); the time-limit test needs
only the plain cluster.

Every test runs twice, with spurd as a regular user and as root. Only a root spurd wraps a
job in namespaces behind a launcher (``unshare`` for the batch script, ``nsenter`` for an
srun step), so only that mode shows whether a warning signal reaches the work behind it.
"""

import re
import time
from datetime import datetime

import pytest

from cluster import (
    _TERMINAL_STATE_CODES, job_state, parse_job_id, wait_job, wait_job_state, wait_sacct_row, wait_until,
)

_AUTH_ROOT = {"auth": {"allow_root_jobs": True}}

_PARTITION = {
    "name": "default",
    "state": "UP",
    "default": True,
    "nodes": "ALL",
    "max_time": "24:00:00",
    "default_time": "10:00",
}

_VICTIM_QOS = "grace-victim"
_HUNTER_QOS = "grace-hunter"

_GRACE_SECS = 40
# Above the 5 s floor, and short enough that the final terminate of a victim
# that ignores SIGTERM does not dominate the run time.
_KILL_WAIT_SECS = 10
# The time-limit test uses a wait above the 30 s default so a fallback to it shows.
_LONG_TIMEOUT_KILL_WAIT_SECS = 40

# QOS cache refreshes on the accounting interval; a freshly added QOS needs a
# cycle before the scheduler acts on it.
_CACHE_WARMUP_SECS = 15

# Time for the scheduler to notice the aggressor and deliver the warning.
_WARNING_WAIT_SECS = 30
# How far before the deadline the "still in grace" assertions run. The marker is
# observed a few seconds after the signal, so this leaves room on both sides.
_DEADLINE_MARGIN_SECS = 10
# Bound on the victim's srun step starting and installing its traps once the job runs.
_STEP_READY_WAIT_SECS = 60
# Headroom for polling latency on top of an expected duration.
_SLACK_SECS = 40

# The partial-exit checkpoint must outlast every kill path: kill_wait_secs, the 30 s
# timeout wait and the agent's force-reclaim backstop at kill_wait_secs + 30 s. The
# grace is long enough that the job still ends well before the deadline.
_CHECKPOINT_SECS = 75
_PARTIAL_GRACE_SECS = 120
_BACKSTOP_SECS = 30
# Margin past the last kill path before asserting the job is still running.
_KILL_WAIT_MARGIN_SECS = 5

# The zero-grace victim must end well before a grace would: it has to stay below
# _GRACE_SECS + _KILL_WAIT_SECS, with room for scheduler and polling latency.
_ZERO_GRACE_END_BOUND = _KILL_WAIT_SECS + 20

_QUICK_SCRIPT = "#!/bin/bash\nsleep 5\n"

# One checkpoint line a second: long enough to span several polls, short enough to end
# well inside _GRACE_SECS even after the scheduler's delay in delivering the warning.
_SINGLE_NODE_CHECKPOINT_SECS = 20
_CHECKPOINT_PROGRESS_LINES = 5
# Lines come at one a second after the warning lands, so allow that plus polling latency.
_CHECKPOINT_PROGRESS_WAIT_SECS = _CHECKPOINT_PROGRESS_LINES + _SLACK_SECS

# Time limit of the stubborn job. It has to outlast the srun step starting and installing
# its traps, which is awaited after the job is already running.
_STUBBORN_TIME_LIMIT_MINUTES = 1
# A "still running" probe spans a window long enough to hold a tick at one a second. It ends
# this far before a kill wait expires: 2 s when timed from the moment the signal is requested,
# which can only be early; 9 s when timed from observing COMPLETING, which polling makes late.
_KILL_WAIT_PROBE_SPAN_SECS = 2
_PROBE_MARGIN_FROM_REQUEST_SECS = 2
_PROBE_MARGIN_FROM_OBSERVED_SECS = 9


@pytest.fixture(params=[False, True], ids=["user-spurd", "root-spurd"])
def agent_as_root(request):
    """Run every test in this module with spurd as a regular user and again as root."""
    return request.param


def _config(preempt_mode: str) -> dict:
    return {
        **_AUTH_ROOT,
        "partitions": [{**_PARTITION, "preempt_mode": preempt_mode}],
        "scheduler": {"preempt_type": "qos_priority", "kill_wait_secs": _KILL_WAIT_SECS},
    }


def _create_graced_qos_pair(cluster, grace_secs: int | None = _GRACE_SECS) -> None:
    """Victim QOS carrying GraceTime (left unset for None), plus a hunter QOS that
    allow-lists and outranks it."""
    grace = [] if grace_secs is None else [f"GraceTime={grace_secs}"]
    cluster.sacctmgr(["add", "qos", f"name={_VICTIM_QOS}", "priority=100", *grace])
    cluster.sacctmgr(["add", "qos", f"name={_HUNTER_QOS}", "priority=10000",
                      f"preempt={_VICTIM_QOS}"])
    time.sleep(_CACHE_WARMUP_SECS)


def _read(cluster, path: str) -> str:
    return cluster.read_output_all_nodes(path)


def _marker_lines(cluster, path: str) -> list[str]:
    return _read(cluster, path).split()


def _show_field(cluster, job_id: int, field: str) -> str:
    show = cluster.scontrol("show", "job", str(job_id))
    match = re.search(rf"\b{field}=(\S+)", show)
    return match.group(1) if match else ""


def _parse_scontrol_time(value: str) -> datetime:
    return datetime.strptime(value, "%Y-%m-%dT%H:%M:%S")


def _assert_scontrol_state(cluster, job_id: int, expected: str, label: str = "") -> None:
    show = cluster.scontrol("show", "job", str(job_id))
    tag = f" ({label})" if label else ""
    assert f"JobState={expected}" in show, (
        f"scontrol show job {job_id}{tag}: expected JobState={expected!r}:\n{show}"
    )


class _Victim:
    """A submitted victim plus the marker files its scripts write."""

    def __init__(self, job_id: int, step_marker: str, batch_marker: str):
        self.job_id = job_id
        self.step_marker = step_marker
        self.batch_marker = batch_marker


def _submit_victim(cluster, prefix: str, *, sbatch_args: list[str],
                   nodes: int = 1, step_on_term: str = ":") -> _Victim:
    """Submit a long-running victim under the graced QOS and wait for its steps to be ready.

    Ready means every node's srun step has installed its traps, so a warning sent right
    after this returns cannot hit a step that has not started handling signals yet.
    *step_on_term* is the shell command the srun step runs after recording SIGTERM;
    ``:`` keeps the step alive, ``exit 0`` makes it leave on the warning.
    """
    step_marker = f"{cluster.remote_dir}/{prefix}-step.marker"
    batch_marker = f"{cluster.remote_dir}/{prefix}-batch.marker"
    ready_marker = f"{cluster.remote_dir}/{prefix}-ready.marker"
    step_script = cluster.write_file(
        f"{prefix}-step.sh",
        "#!/bin/bash\n"
        f"trap 'echo CONT >> {step_marker}' CONT\n"
        f"trap 'echo TERM >> {step_marker}; {step_on_term}' TERM\n"
        f"echo READY >> {ready_marker}\n"
        "while true; do sleep 1; done\n",
        all_nodes=True,
    )
    batch_script = cluster.write_file(
        f"{prefix}-victim.sh",
        "#!/bin/bash\n"
        f"trap 'echo TERM >> {batch_marker}' TERM\n"
        f"srun -N{nodes} {step_script} &\n"
        "pid=$!\n"
        'while kill -0 "$pid" 2>/dev/null; do wait "$pid"; done\n',
    )
    job_id = parse_job_id(
        cluster.sbatch([f"-N{nodes}", "--exclusive", "-q", _VICTIM_QOS, *sbatch_args, batch_script])
    )
    assert job_id is not None, "victim submit failed"
    wait_job_state(cluster, job_id, "R", timeout=60)
    _assert_scontrol_state(cluster, job_id, "RUNNING", "victim initial")
    _wait_steps_ready(cluster, job_id, ready_marker, nodes)
    return _Victim(job_id, step_marker, batch_marker)


def _wait_steps_ready(cluster, job_id: int, ready_marker: str, nodes: int) -> None:
    wait_until(
        lambda: _marker_lines(cluster, ready_marker).count("READY") == nodes,
        timeout_s=_STEP_READY_WAIT_SECS, interval_s=1,
        desc=f"job {job_id}'s srun step to install its signal traps on {nodes} node(s)",
    )


class _StubbornJob:
    """A job whose batch script and srun step both trap SIGTERM and keep ticking."""

    def __init__(self, job_id: int, step_term: str, batch_term: str, step_ticks: str, batch_ticks: str):
        self.job_id = job_id
        self.step_term = step_term
        self.batch_term = batch_term
        self.step_ticks = step_ticks
        self.batch_ticks = batch_ticks


def _submit_stubborn(cluster, prefix: str, *, node: str, sbatch_args: list[str]) -> _StubbornJob:
    """Submit a job that records SIGTERM and carries on, then wait for its srun step's traps.

    Both scripts write a tick line a second, so a test can tell whether each is still alive
    at a given moment without relying on the job state alone. The batch ticks independently
    of its srun client, which has no SIGTERM handler and dies on the signal, so only the
    kill wait's SIGKILL ends the job.
    """
    def marker(name: str) -> str:
        return f"{cluster.remote_dir}/{prefix}-{name}.marker"

    step_script = cluster.write_file(
        f"{prefix}-step.sh",
        "#!/bin/bash\n"
        f"trap 'echo TERM >> {marker('step-term')}' TERM\n"
        f"echo READY >> {marker('ready')}\n"
        f"while true; do echo tick >> {marker('step-ticks')}; sleep 1; done\n",
        all_nodes=True,
    )
    batch_script = cluster.write_file(
        f"{prefix}-stubborn.sh",
        "#!/bin/bash\n"
        f"trap 'echo TERM >> {marker('batch-term')}' TERM\n"
        f"srun -N1 {step_script} &\n"
        f'while true; do echo tick >> {marker("batch-ticks")}; sleep 1; done\n',
    )
    job_id = parse_job_id(
        cluster.sbatch(["-N1", f"--nodelist={node}", "-J", prefix, *sbatch_args, batch_script])
    )
    assert job_id is not None, f"{prefix} submit failed"
    wait_job_state(cluster, job_id, "R", timeout=60)
    _wait_steps_ready(cluster, job_id, marker("ready"), 1)
    return _StubbornJob(job_id, marker("step-term"), marker("batch-term"),
                        marker("step-ticks"), marker("batch-ticks"))


def _tick_counts(cluster, job: _StubbornJob) -> dict[str, int]:
    return {
        "srun step": _marker_lines(cluster, job.step_ticks).count("tick"),
        "batch script": _marker_lines(cluster, job.batch_ticks).count("tick"),
    }


def _sleep_until(deadline: float) -> None:
    remaining = deadline - time.time()
    if remaining > 0:
        time.sleep(remaining)


def _assert_ticking_through_kill_wait(cluster, job: _StubbornJob, kill_wait_secs: int,
                                      event_at: float, event: str, margin_secs: int) -> None:
    """Both scripts must still tick *margin_secs* before the kill wait that began at *event_at* ends."""
    probe_end = event_at + kill_wait_secs - margin_secs
    _sleep_until(probe_end - _KILL_WAIT_PROBE_SPAN_SECS)
    earlier = _tick_counts(cluster, job)
    _sleep_until(probe_end)
    later = _tick_counts(cluster, job)
    for role, count in later.items():
        assert count > earlier[role], (
            f"job {job.job_id}'s {role} stopped ticking ({earlier[role]} lines, then {count}) "
            f"within the {kill_wait_secs}s kill wait after {event}: SIGTERM must leave it "
            f"running until the kill wait expires, so it ended early"
        )


def _assert_stubborn_got_term(cluster, job: _StubbornJob, event: str) -> None:
    """Surviving only means something if the SIGTERM really reached the scripts."""
    for role, path in (("srun step", job.step_term), ("batch script", job.batch_term)):
        assert "TERM" in _marker_lines(cluster, path), (
            f"job {job.job_id}'s {role} never recorded the SIGTERM sent on {event}"
        )


def _queue_aggressor(cluster, prefix: str, *, sbatch_args: list[str], nodes: int = 1) -> int:
    script = cluster.write_file(f"{prefix}-aggressor.sh", _QUICK_SCRIPT)
    aggressor_id = parse_job_id(
        cluster.sbatch([f"-N{nodes}", "--exclusive", "-q", _HUNTER_QOS, *sbatch_args, script])
    )
    assert aggressor_id is not None, "aggressor submit failed"
    return aggressor_id


def _wait_for_warning(cluster, victim: _Victim) -> float:
    """Block until the step has recorded SIGTERM; return the local time it was seen."""
    wait_until(
        lambda: "TERM" in _marker_lines(cluster, victim.step_marker),
        timeout_s=_WARNING_WAIT_SECS, interval_s=1,
        desc=f"the preemption warning to reach job {victim.job_id}'s step",
    )
    return time.time()


def _assert_grace_visible(cluster, victim: _Victim) -> None:
    """scontrol shows when the warning went out and a deadline one GraceTime later."""
    show = cluster.scontrol("show", "job", str(victim.job_id))
    preempt_time = re.search(r"\bPreemptTime=(\S+)", show)
    assert preempt_time, f"scontrol show job must show PreemptTime during the grace:\n{show}"
    end_time = re.search(r"\bEndTime=(\S+)", show)
    assert end_time, f"scontrol show job must show EndTime during the grace:\n{show}"
    span = (_parse_scontrol_time(end_time.group(1)) - _parse_scontrol_time(preempt_time.group(1))).total_seconds()
    assert abs(span - _GRACE_SECS) <= 2, (
        f"EndTime must be the grace deadline, {_GRACE_SECS}s after PreemptTime:\n{show}"
    )
    lines = _marker_lines(cluster, victim.step_marker)
    # Bash runs pending traps in signal-number order, so the order sent is not observable here.
    assert "CONT" in lines and "TERM" in lines, (
        f"the step must receive both SIGCONT and SIGTERM, saw {lines}"
    )


def _assert_still_in_grace(cluster, victim: _Victim, aggressor_id: int, warned_at: float) -> None:
    """Shortly before the deadline the victim is untouched and the preemptor still waits."""
    remaining = warned_at + _GRACE_SECS - _DEADLINE_MARGIN_SECS - time.time()
    if remaining > 0:
        time.sleep(remaining)
    sq = cluster.squeue_all()
    assert job_state(sq, victim.job_id) == "R", (
        "the victim must keep running until the grace deadline"
    )
    _assert_scontrol_state(cluster, victim.job_id, "RUNNING", "victim late in grace")
    assert job_state(sq, aggressor_id) == "PD", "the preemptor must wait out the grace"
    assert _marker_lines(cluster, victim.step_marker).count("TERM") == 1, (
        "the warning is sent once, not repeated during the grace"
    )
    assert not _read(cluster, victim.batch_marker).strip(), (
        "the batch script must not receive the warning, only the srun step"
    )


def _assert_no_launch_rejection(cluster) -> None:
    for index in range(len(cluster.nodes)):
        assert "rejecting launch" not in cluster.spurd_log(index), (
            f"spurd on node {index} rejected a launch while the victim was being preempted"
        )


def _assert_sacct_preempted(cluster, victim_id: int, aggressor_id: int) -> None:
    row = wait_sacct_row(cluster, victim_id, "JobID,State,PreemptedBy", timeout=90).split()
    assert row[1] == "PREEMPTED", f"sacct must record the victim as PREEMPTED, got {row}"
    assert row[2] == str(aggressor_id), f"sacct PreemptedBy must name the preemptor, got {row}"


def _finish_window() -> int:
    return _GRACE_SECS + _KILL_WAIT_SECS + _SLACK_SECS


def _cleanup(cluster, *job_ids: int) -> None:
    for job_id in job_ids:
        cluster.cli_allow_fail(["scancel", str(job_id)])


class TestGraceCancelMode:
    @pytest.fixture
    def cluster_config_overrides(self):
        return _config("cancel")

    def test_grace_cancel_mode(self, accounting_cluster):
        cluster = accounting_cluster
        node = cluster.node_names[0]
        _create_graced_qos_pair(cluster)
        victim = _submit_victim(cluster, "cancel", sbatch_args=[f"--nodelist={node}"])
        aggressor_id = _queue_aggressor(cluster, "cancel", sbatch_args=[f"--nodelist={node}"])

        try:
            warned_at = _wait_for_warning(cluster, victim)
            _assert_grace_visible(cluster, victim)
            _assert_still_in_grace(cluster, victim, aggressor_id, warned_at)

            terminal = wait_job(cluster, victim.job_id, timeout=_finish_window())
            assert terminal in ("CA", "GONE"), (
                f"victim must be cancelled once the grace and kill wait end; got {terminal!r}"
            )
            if terminal != "GONE":
                _assert_scontrol_state(cluster, victim.job_id, "CANCELLED", "victim after preemption")
                assert _show_field(cluster, victim.job_id, "PreemptedBy") == str(aggressor_id)

            wait_job_state(cluster, aggressor_id, "R", timeout=_SLACK_SECS)
            assert wait_job(cluster, aggressor_id, timeout=_SLACK_SECS) == "CD"
            _assert_no_launch_rejection(cluster)
            _assert_sacct_preempted(cluster, victim.job_id, aggressor_id)
            assert cluster.sdiag_jobs_preempted() == 1
        finally:
            _cleanup(cluster, victim.job_id, aggressor_id)


class TestGraceCheckpointSingleNode:
    @pytest.fixture
    def cluster_config_overrides(self):
        return _config("cancel")

    def test_grace_checkpoint_single_node(self, accounting_cluster):
        cluster = accounting_cluster
        node = cluster.node_names[0]
        _create_graced_qos_pair(cluster)
        checkpoint_marker = f"{cluster.remote_dir}/single-checkpoint.marker"
        on_term = (
            f"for i in $(seq 1 {_SINGLE_NODE_CHECKPOINT_SECS}); "
            f"do echo ckpt >> {checkpoint_marker}; sleep 1; done; exit 0"
        )
        victim = _submit_victim(cluster, "single", sbatch_args=[f"--nodelist={node}"],
                                step_on_term=on_term)
        aggressor_id = _queue_aggressor(cluster, "single", sbatch_args=[f"--nodelist={node}"])

        try:
            warned_at = _wait_for_warning(cluster, victim)
            wait_until(
                lambda: len(_marker_lines(cluster, checkpoint_marker)) >= _CHECKPOINT_PROGRESS_LINES
                or job_state(cluster.squeue_all(), victim.job_id) != "R",
                timeout_s=_CHECKPOINT_PROGRESS_WAIT_SECS, interval_s=1,
                desc=f"job {victim.job_id}'s step to checkpoint or its job to end",
            )
            written = len(_marker_lines(cluster, checkpoint_marker))
            state = job_state(cluster.squeue_all(), victim.job_id)
            assert state == "R" and written >= _CHECKPOINT_PROGRESS_LINES, (
                f"job {victim.job_id} (victim) was warned and its srun step is checkpointing: "
                f"expected it RUNNING with at least {_CHECKPOINT_PROGRESS_LINES} checkpoint lines, "
                f"got state {state!r} and {written} lines; the step ended during its grace "
                f"instead of being left to checkpoint"
            )
            _assert_scontrol_state(cluster, victim.job_id, "RUNNING", "victim while checkpointing")
            assert job_state(cluster.squeue_all(), aggressor_id) == "PD", (
                "the preemptor must wait while the victim's step is checkpointing"
            )

            terminal = wait_job(cluster, victim.job_id, timeout=_GRACE_SECS)
            assert time.time() - warned_at < _GRACE_SECS, (
                f"job {victim.job_id} (victim) must end before its {_GRACE_SECS}s grace deadline"
            )
            written = len(_marker_lines(cluster, checkpoint_marker))
            assert written == _SINGLE_NODE_CHECKPOINT_SECS, (
                f"job {victim.job_id}'s srun step wrote {written} of "
                f"{_SINGLE_NODE_CHECKPOINT_SECS} checkpoint lines: it was ended during its "
                f"grace instead of being allowed to finish"
            )
            assert _marker_lines(cluster, victim.step_marker).count("TERM") == 1, (
                f"job {victim.job_id}'s srun step must be warned exactly once"
            )
            assert terminal in ("CA", "GONE"), (
                f"a victim that finishes its checkpoint is preempted, not completed; got {terminal!r}"
            )
            if terminal != "GONE":
                _assert_scontrol_state(cluster, victim.job_id, "CANCELLED", "victim after checkpoint")

            wait_job_state(cluster, aggressor_id, "R", timeout=_SLACK_SECS)
            assert wait_job(cluster, aggressor_id, timeout=_SLACK_SECS) == "CD"
            _assert_no_launch_rejection(cluster)
            _assert_sacct_preempted(cluster, victim.job_id, aggressor_id)
        finally:
            _cleanup(cluster, victim.job_id, aggressor_id)


class TestGraceRequeueMode:
    @pytest.fixture
    def cluster_config_overrides(self):
        return _config("requeue")

    def test_grace_requeue_mode(self, accounting_cluster):
        cluster = accounting_cluster
        node = cluster.node_names[0]
        _create_graced_qos_pair(cluster)
        victim = _submit_victim(cluster, "requeue", sbatch_args=[f"--nodelist={node}"])
        aggressor_id = _queue_aggressor(cluster, "requeue", sbatch_args=[f"--nodelist={node}"])

        try:
            warned_at = _wait_for_warning(cluster, victim)
            _assert_grace_visible(cluster, victim)
            _assert_still_in_grace(cluster, victim, aggressor_id, warned_at)

            wait_job_state(cluster, victim.job_id, "PD", timeout=_finish_window())
            _assert_scontrol_state(cluster, victim.job_id, "PENDING", "victim after requeue")

            wait_job_state(cluster, aggressor_id, "R", timeout=_SLACK_SECS)
            assert job_state(cluster.squeue_all(), victim.job_id) == "PD", (
                "the requeued victim must wait while the preemptor holds the node"
            )
            assert wait_job(cluster, aggressor_id, timeout=_SLACK_SECS) == "CD"
            _assert_no_launch_rejection(cluster)
        finally:
            _cleanup(cluster, victim.job_id, aggressor_id)


class TestGraceAgentRestart:
    @pytest.fixture
    def cluster_config_overrides(self):
        return _config("cancel")

    def test_grace_survives_spurd_restart(self, accounting_cluster):
        cluster = accounting_cluster
        node = cluster.node_names[0]
        _create_graced_qos_pair(cluster)
        victim = _submit_victim(cluster, "restart", sbatch_args=[f"--nodelist={node}"])
        aggressor_id = _queue_aggressor(cluster, "restart", sbatch_args=[f"--nodelist={node}"])

        try:
            warned_at = _wait_for_warning(cluster, victim)

            cluster.restart_agent(0)
            cluster.wait_agent_serving(0)

            # The restarted agent must neither re-warn nor cut the grace short.
            _assert_still_in_grace(cluster, victim, aggressor_id, warned_at)

            terminal = wait_job(cluster, victim.job_id, timeout=_finish_window())
            assert terminal in ("CA", "GONE"), (
                f"victim must still be cancelled after the agent restart; got {terminal!r}"
            )
            wait_job_state(cluster, aggressor_id, "R", timeout=_SLACK_SECS)
            assert wait_job(cluster, aggressor_id, timeout=_SLACK_SECS) == "CD"
            _assert_sacct_preempted(cluster, victim.job_id, aggressor_id)
        finally:
            _cleanup(cluster, victim.job_id, aggressor_id)


class TestExitDuringGrace:
    @pytest.fixture
    def cluster_config_overrides(self):
        return _config("cancel")

    def test_exit_during_grace_is_preempted(self, accounting_cluster):
        cluster = accounting_cluster
        node = cluster.node_names[0]
        _create_graced_qos_pair(cluster)
        # A clean exit on the warning would otherwise complete the job.
        victim = _submit_victim(cluster, "exit", sbatch_args=[f"--nodelist={node}"],
                                step_on_term="exit 0")
        aggressor_id = _queue_aggressor(cluster, "exit", sbatch_args=[f"--nodelist={node}"])

        try:
            warned_at = _wait_for_warning(cluster, victim)

            terminal = wait_job(cluster, victim.job_id, timeout=_GRACE_SECS - _DEADLINE_MARGIN_SECS)
            assert time.time() - warned_at < _GRACE_SECS, "the victim must end inside its grace"
            assert terminal in ("CA", "GONE"), (
                f"a victim that exits during its grace is preempted, not completed; got {terminal!r}"
            )
            if terminal != "GONE":
                _assert_scontrol_state(cluster, victim.job_id, "CANCELLED", "victim after exit")

            wait_job_state(cluster, aggressor_id, "R", timeout=_SLACK_SECS)
            assert wait_job(cluster, aggressor_id, timeout=_SLACK_SECS) == "CD"
            _assert_sacct_preempted(cluster, victim.job_id, aggressor_id)
            assert cluster.sdiag_jobs_preempted() == 1
        finally:
            _cleanup(cluster, victim.job_id, aggressor_id)


@pytest.fixture
def two_node_accounting_cluster(ssh_nodes, agent_as_root, request):
    """accounting_cluster, skipped before any deploy when fewer than 2 nodes exist.

    Takes agent_as_root only so pytest parametrises the tests using it; the value is
    read by accounting_cluster."""
    if len(ssh_nodes) < 2:
        pytest.skip(
            f"Multi-node tests require at least 2 nodes in SPUR_TEST_NODES "
            f"(got {len(ssh_nodes)})"
        )
    return request.getfixturevalue("accounting_cluster")


class TestGracePartialExitMultiNode:
    @pytest.fixture
    def cluster_config_overrides(self):
        return _config("cancel")

    def test_grace_partial_exit_multi_node(self, two_node_accounting_cluster):
        cluster = two_node_accounting_cluster
        _create_graced_qos_pair(cluster)
        # The flag exists on the controller node only, so only the step there leaves on the warning.
        flag = cluster.write_file("partial-exit.flag", "", executable=False)
        # Both jobs share the flag's node and one other. A free third node would let the
        # preemptor start, and finish, before the victim's other node ends its kill wait.
        nodelist = [f"--nodelist={','.join(cluster.node_names[:2])}"]
        victim = _submit_victim(cluster, "partial", sbatch_args=nodelist, nodes=2,
                                step_on_term=f"[ -e {flag} ] && exit 0")
        aggressor_id = _queue_aggressor(cluster, "partial", sbatch_args=nodelist, nodes=2)

        try:
            _wait_for_warning(cluster, victim)

            terminal = wait_job(cluster, victim.job_id, timeout=_finish_window())
            assert terminal in ("CA", "GONE"), (
                f"a victim whose step left on one node must still be preempted; got {terminal!r}"
            )

            wait_job_state(cluster, aggressor_id, "R", timeout=_SLACK_SECS)
            assert "NumNodes=2" in cluster.scontrol("show", "job", str(aggressor_id)), (
                "the preemptor must get both nodes the victim held"
            )
            assert wait_job(cluster, aggressor_id, timeout=_SLACK_SECS) == "CD"
            _assert_no_launch_rejection(cluster)
            _assert_sacct_preempted(cluster, victim.job_id, aggressor_id)
        finally:
            _cleanup(cluster, victim.job_id, aggressor_id)


class TestGracePartialExitKeepsOtherRankRunning:
    @pytest.fixture
    def cluster_config_overrides(self):
        return _config("cancel")

    # On a root agent rank 0, on the batch node, runs behind `nsenter` (it joins the
    # job's namespaces), and rank 1, on the other node, behind `unshare --pid --mount
    # --fork`. That node's allocation holder is unwrapped but the step is not
    # (`would_use_namespaces`). Each rank is the survivor once, so both launchers are
    # checked as the one whose step must keep running.
    @pytest.mark.parametrize(
        "leaving_rank", [0, 1], ids=["rank0-leaves-rank1-keeps-running", "rank1-leaves-rank0-keeps-running"]
    )
    def test_grace_partial_exit_keeps_other_rank_running(self, two_node_accounting_cluster, leaving_rank):
        cluster = two_node_accounting_cluster
        _create_graced_qos_pair(cluster, grace_secs=_PARTIAL_GRACE_SECS)
        left_marker = f"{cluster.remote_dir}/rank-left.marker"
        checkpoint_marker = f"{cluster.remote_dir}/rank-checkpoint.marker"
        done_marker = f"{cluster.remote_dir}/rank-done.marker"
        # One rank leaves on the warning; the other keeps checkpointing for longer than
        # kill_wait_secs, so only a stray SIGTERM or SIGKILL could cut it short.
        on_term = (
            f'if [ "$SPUR_PROCID" = {leaving_rank} ]; then echo left >> {left_marker}; exit 0; fi; '
            f"for i in $(seq 1 {_CHECKPOINT_SECS}); do echo ckpt >> {checkpoint_marker}; sleep 1; done; "
            f"echo done >> {done_marker}; exit 0"
        )
        victim = _submit_victim(cluster, "rank", sbatch_args=[], nodes=2, step_on_term=on_term)
        aggressor_id = _queue_aggressor(cluster, "rank", sbatch_args=[], nodes=2)

        try:
            warned_at = _wait_for_warning(cluster, victim)
            wait_until(
                lambda: "left" in _read(cluster, left_marker),
                timeout_s=_DEADLINE_MARGIN_SECS, interval_s=1,
                desc=f"rank {leaving_rank} to leave on the warning",
            )

            # A rank exiting is a step event, not a node report: the job stays running and
            # the other rank is not signalled, well past the wait a kill would have used.
            probe_at = warned_at + _KILL_WAIT_SECS + _BACKSTOP_SECS + _KILL_WAIT_MARGIN_SECS
            remaining = probe_at - time.time()
            if remaining > 0:
                time.sleep(remaining)
            assert job_state(cluster.squeue_all(), victim.job_id) == "R", (
                "the victim must keep running while another rank is still checkpointing"
            )
            _assert_scontrol_state(cluster, victim.job_id, "RUNNING", f"after rank {leaving_rank} left")
            checkpoints = _marker_lines(cluster, checkpoint_marker)
            assert 0 < len(checkpoints) < _CHECKPOINT_SECS, (
                f"the other rank must still be checkpointing, saw {len(checkpoints)} of {_CHECKPOINT_SECS} lines"
            )
            assert job_state(cluster.squeue_all(), aggressor_id) == "PD", (
                "the preemptor must wait while the victim still has a rank running"
            )
            assert _marker_lines(cluster, victim.step_marker).count("TERM") == 2, (
                "each rank is warned exactly once, so a stray second SIGTERM must not appear"
            )

            wait_until(
                lambda: "done" in _read(cluster, done_marker),
                timeout_s=_CHECKPOINT_SECS + _SLACK_SECS, interval_s=2,
                desc="the other rank to finish its checkpoint",
            )
            terminal = wait_job(cluster, victim.job_id, timeout=_SLACK_SECS)
            assert time.time() - warned_at < _PARTIAL_GRACE_SECS, (
                "the job must end once its last rank is done, before the grace deadline"
            )
            assert terminal in ("CA", "GONE"), (
                f"the victim must be recorded as preempted once its script exits; got {terminal!r}"
            )
            assert _marker_lines(cluster, victim.step_marker).count("TERM") == 2, (
                "no rank may be sent a second SIGTERM"
            )
            assert len(_marker_lines(cluster, checkpoint_marker)) == _CHECKPOINT_SECS, (
                "the other rank must complete every checkpoint step, not be killed part-way"
            )

            wait_job_state(cluster, aggressor_id, "R", timeout=_SLACK_SECS)
            assert wait_job(cluster, aggressor_id, timeout=_SLACK_SECS) == "CD"
            _assert_sacct_preempted(cluster, victim.job_id, aggressor_id)
        finally:
            _cleanup(cluster, victim.job_id, aggressor_id)


def _watch_until_ended(cluster, job_id: int, timeout_s: int) -> bool:
    """Poll until the job is gone or terminal; return whether PreemptTime ever showed."""
    saw_preempt_time = False

    def ended() -> bool:
        nonlocal saw_preempt_time
        state = job_state(cluster.squeue_all(), job_id)
        if state is None or state in _TERMINAL_STATE_CODES:
            return True
        if _show_field(cluster, job_id, "PreemptTime"):
            saw_preempt_time = True
        return False

    wait_until(ended, timeout_s=timeout_s, interval_s=2,
               desc=f"job {job_id} to be preempted without a grace")
    return saw_preempt_time


def _observe_partition_grace(cluster, node: str) -> None:
    victim = _submit_victim(cluster, "pgrace", sbatch_args=[f"--nodelist={node}"])
    aggressor_id = _queue_aggressor(cluster, "pgrace", sbatch_args=[f"--nodelist={node}"])
    try:
        _wait_for_warning(cluster, victim)
        _assert_grace_visible(cluster, victim)
        assert job_state(cluster.squeue_all(), victim.job_id) == "R", (
            "a victim whose partition sets GraceTime must keep running through the grace"
        )
    finally:
        _cleanup(cluster, aggressor_id, victim.job_id)
    wait_job(cluster, victim.job_id, timeout=_KILL_WAIT_SECS + _SLACK_SECS)


def _observe_zero_grace(cluster, node: str) -> None:
    victim = _submit_victim(cluster, "pzero", sbatch_args=[f"--nodelist={node}"])
    aggressor_id = _queue_aggressor(cluster, "pzero", sbatch_args=[f"--nodelist={node}"])
    try:
        saw_preempt_time = _watch_until_ended(cluster, victim.job_id, _ZERO_GRACE_END_BOUND)
        assert not saw_preempt_time, (
            "a QOS GraceTime of 0 overrides the partition's, so no grace and no PreemptTime"
        )
        wait_job_state(cluster, aggressor_id, "R", timeout=_SLACK_SECS)
        assert wait_job(cluster, aggressor_id, timeout=_SLACK_SECS) == "CD"
        _assert_sacct_preempted(cluster, victim.job_id, aggressor_id)
    finally:
        _cleanup(cluster, victim.job_id, aggressor_id)


class TestPartitionGraceTime:
    @pytest.fixture
    def cluster_config_overrides(self):
        return _config("cancel")

    def test_partition_grace_time(self, accounting_cluster):
        cluster = accounting_cluster
        node = cluster.node_names[0]
        _create_graced_qos_pair(cluster, grace_secs=None)
        cluster.scontrol("update", "PartitionName=default", f"GraceTime={_GRACE_SECS}")
        show = cluster.scontrol("show", "partition", "default")
        assert f"GraceTime={_GRACE_SECS}" in show, f"scontrol show partition must show the GraceTime:\n{show}"

        _observe_partition_grace(cluster, node)

        cluster.sacctmgr(["modify", "qos", f"name={_VICTIM_QOS}", "set", "GraceTime=0"])
        time.sleep(_CACHE_WARMUP_SECS)
        _observe_zero_grace(cluster, node)


class TestTimeLimitKillWait:
    @pytest.fixture
    def cluster_config_overrides(self):
        return {
            **_AUTH_ROOT,
            "scheduler": {"timeout_kill_wait_secs": _LONG_TIMEOUT_KILL_WAIT_SECS},
        }

    def test_time_limit_uses_timeout_kill_wait(self, cluster):
        script = cluster.write_file(
            "kill-wait-stubborn.sh",
            "#!/bin/bash\ntrap '' TERM\nsleep 300\n",
        )
        job_id = parse_job_id(cluster.sbatch(["-J", "kill-wait-tl", "--time=1", script]))
        assert job_id is not None

        try:
            # The watchdog runs on a tick, so allow for it on top of the 60 s limit.
            wait_job_state(cluster, job_id, "CG", timeout=_SLACK_SECS + 60)
            in_completing_since = time.time()

            # kill_wait_secs stays at its 5 s default, and the 30 s default of
            # timeout_kill_wait_secs would already have ended the job by now.
            remaining = in_completing_since + 31 - time.time()
            if remaining > 0:
                time.sleep(remaining)
            assert job_state(cluster.squeue_all(), job_id) == "CG", (
                "a job ignoring SIGTERM must stay COMPLETING for the whole configured kill wait"
            )

            assert wait_job(cluster, job_id, timeout=_LONG_TIMEOUT_KILL_WAIT_SECS) == "TO", (
                f"the job must end TIMEOUT once the kill wait is over:\n{cluster.debug_job(job_id)}"
            )
            show = cluster.scontrol("show", "job", str(job_id))
            assert "JobState=TIMEOUT" in show, show
            assert "Reason=TimeLimit" in show, show
        finally:
            _cleanup(cluster, job_id)


class TestCancelKillWaitReachesSteps:
    @pytest.fixture
    def cluster_config_overrides(self):
        return {**_AUTH_ROOT, "scheduler": {"kill_wait_secs": _KILL_WAIT_SECS}}

    def test_scancel_kill_wait_reaches_srun_steps(self, cluster):
        job = _submit_stubborn(cluster, "cancel-wait", node=cluster.node_names[0], sbatch_args=[])

        try:
            cancelled_at = time.time()
            cluster.scancel(job.job_id)

            _assert_ticking_through_kill_wait(
                cluster, job, _KILL_WAIT_SECS, cancelled_at, "scancel", _PROBE_MARGIN_FROM_REQUEST_SECS,
            )
            _assert_stubborn_got_term(cluster, job, "scancel")
            assert wait_job(cluster, job.job_id, timeout=_KILL_WAIT_SECS + _SLACK_SECS) == "CA", (
                f"the job must end CANCELLED once the kill wait is over:\n{cluster.debug_job(job.job_id)}"
            )
        finally:
            _cleanup(cluster, job.job_id)


class TestTimeLimitKillWaitReachesSteps:
    @pytest.fixture
    def cluster_config_overrides(self):
        return {
            **_AUTH_ROOT,
            "scheduler": {"timeout_kill_wait_secs": _LONG_TIMEOUT_KILL_WAIT_SECS},
        }

    def test_time_limit_kill_wait_reaches_srun_steps(self, cluster):
        job = _submit_stubborn(cluster, "limit-wait", node=cluster.node_names[0],
                               sbatch_args=[f"--time={_STUBBORN_TIME_LIMIT_MINUTES}"])

        try:
            wait_job_state(cluster, job.job_id, "CG",
                           timeout=_STUBBORN_TIME_LIMIT_MINUTES * 60 + _SLACK_SECS)
            in_completing_since = time.time()

            _assert_ticking_through_kill_wait(
                cluster, job, _LONG_TIMEOUT_KILL_WAIT_SECS, in_completing_since, "the time limit",
                _PROBE_MARGIN_FROM_OBSERVED_SECS,
            )
            _assert_stubborn_got_term(cluster, job, "the time limit")
            assert job_state(cluster.squeue_all(), job.job_id) == "CG", (
                f"job {job.job_id} must stay COMPLETING for the whole {_LONG_TIMEOUT_KILL_WAIT_SECS}s "
                f"timeout kill wait while its srun step keeps running"
            )

            assert wait_job(cluster, job.job_id, timeout=_LONG_TIMEOUT_KILL_WAIT_SECS + _SLACK_SECS) == "TO", (
                f"the job must end TIMEOUT once the kill wait is over:\n{cluster.debug_job(job.job_id)}"
            )
            show = cluster.scontrol("show", "job", str(job.job_id))
            assert "JobState=TIMEOUT" in show, show
            assert "Reason=TimeLimit" in show, show
        finally:
            _cleanup(cluster, job.job_id)
