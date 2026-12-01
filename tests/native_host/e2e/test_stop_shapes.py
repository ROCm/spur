# Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
# SPDX-License-Identifier: Apache-2.0

"""
Black-box end-to-end tests for how a stop reaches srun steps on every node of a job.

When a job is stopped with a kill wait, the supervisor that owns the job's lifetime on a node
usually finishes first (an allocation's holder exits on SIGTERM, an extern step completes on
the stop request). It must wait for the job's numbered srun steps, or a step that traps SIGTERM
is killed at once instead of after its kill wait. Needs two nodes.

Other tests cover the shapes a step can take (several ranks per node, labels, a helper started
by the task, typed steps) and which processes a stop or a warning signals in each. Every test
runs twice, with spurd as a regular user and as root, unless it names the mode it needs. Only a
root spurd puts a job behind PID namespaces, where PID 1 ignores any signal it has no handler for.
"""

import re
import time

import pytest

from cluster import job_state, parse_job_id, wait_job, wait_until

_AUTH_ROOT = {"auth": {"allow_root_jobs": True}}

# Above the 30 s default so a fallback to it shows.
_TIMEOUT_KILL_WAIT_SECS = 40
_KILL_WAIT_SECS = 10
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

_GRACE_SECS = 60
_GRACE_QOS_CACHE_WARMUP_SECS = 15
_VICTIM_QOS = "stop-victim"
_HUNTER_QOS = "stop-hunter"
# Time for the scheduler to notice the preemptor, the grace, the kill wait and polling headroom.
_GRACE_END_WAIT_SECS = 30 + _GRACE_SECS + _KILL_WAIT_SECS + 60
# Within the grace, so a step still alive at the grace deadline is not mistaken for one that left
# at the warning. The warning goes out within 30 s of the preemptor being submitted.
_STEP_ENDS_AT_WARNING_WITHIN_SECS = 50

# Long enough that only a SIGKILL ends the ticker, whatever the kill wait.
_RESTART_TICKER_LIFETIME_AFTER_TERM_SECS = 120
# A restart during the wait must neither cut it short nor stretch it past the kill wait.
_RESTART_MIN_TICKS_AFTER_TERM_SECS = _TIMEOUT_KILL_WAIT_SECS - 10
_RESTART_MAX_TICKS_AFTER_TERM_SECS = _TIMEOUT_KILL_WAIT_SECS + 10
_UPLOAD_SECS = 10
_SIGNAL_WAIT_SECS = 30
# Letting a duplicate delivery show up before the counts are read.
_SIGNAL_SETTLE_SECS = 3
# SIGWINCH: an srun client ends on SIGUSR1 (no handler) but survives this one, and the job's
# signal reaches it as a process of the batch step.
_JOB_SIGNAL = "28"

_UNTRAPPED_STEP_PROGRAM = "sleep 604"

_L1 = "on a root agent the batch node's steps lose their kill wait when the batch script exits before them"
_L2 = (
    "on a root agent an untrapped single-task step outside the job's namespace is PID 1 "
    "and ignores SIGTERM until SIGKILL"
)

_GRACE_PARTITION = {
    "name": "default",
    "state": "UP",
    "default": True,
    "nodes": "ALL",
    "max_time": "24:00:00",
    "default_time": "10:00",
    "preempt_mode": "cancel",
}


def _scheduler_config(**extra) -> dict:
    return {"timeout_kill_wait_secs": _TIMEOUT_KILL_WAIT_SECS, "kill_wait_secs": _KILL_WAIT_SECS, **extra}


def _grace_config(**overrides) -> dict:
    return {
        **_AUTH_ROOT,
        "partitions": [_GRACE_PARTITION],
        "scheduler": _scheduler_config(preempt_type="qos_priority"),
        **overrides,
    }


@pytest.fixture(params=[False, True], ids=["user-spurd", "root-spurd"])
def agent_as_root(request):
    """Run every test in this module with spurd as a regular user and again as root."""
    return request.param


@pytest.fixture
def cluster_config_overrides():
    return {**_AUTH_ROOT, "scheduler": _scheduler_config()}


@pytest.fixture
def two_node_cluster(ssh_nodes, agent_as_root, request):
    """The plain cluster, skipped before any deploy when fewer than 2 nodes exist."""
    if len(ssh_nodes) < 2:
        pytest.skip(f"needs at least 2 nodes in SPUR_TEST_NODES (got {len(ssh_nodes)})")
    return request.getfixturevalue("cluster")


@pytest.fixture
def user_spurd_cluster(agent_as_root, request):
    if agent_as_root:
        pytest.skip(
            "a signal sent while the step's process is still PID-1 setup of its namespace can be dropped"
        )
    return request.getfixturevalue("two_node_cluster")


@pytest.fixture
def grace_cluster(ssh_nodes, agent_as_root, request):
    """accounting_cluster (a preemption grace needs a QOS), skipped before any deploy when
    fewer than 2 nodes exist. Takes agent_as_root only so pytest parametrises the tests."""
    if len(ssh_nodes) < 2:
        pytest.skip(f"needs at least 2 nodes in SPUR_TEST_NODES (got {len(ssh_nodes)})")
    return request.getfixturevalue("accounting_cluster")


def _write_ticker(
    cluster, prefix: str, *, per_rank: bool = False, mirror_stdout: bool = False,
    lifetime_after_term: int = _TICKER_LIFETIME_AFTER_TERM_SECS, on_term: str = "",
) -> tuple[str, str]:
    """A step that ticks once a second until stopped, traps TERM, logs it with a timestamp and
    keeps ticking for *lifetime_after_term* seconds (by default longer than the kill wait), then
    exits 0.

    The end is only set by the TERM, so the step cannot finish before the stop arrives.
    Every rank also logs its identity. With *per_rank* each rank appends to its own
    ``<log>.rank<SLURM_PROCID>`` file, and with *mirror_stdout* each line goes to stdout as well.
    *on_term* is shell run by the TERM handler before the countdown starts.
    Returns the script and the per-node log (the base of the per-rank logs) it appends to.
    """
    log = f"{cluster.remote_dir}/{prefix}-ticker.log"
    path = f"{log}.rank${{SLURM_PROCID:-0}}" if per_rank else log
    mirror = ' echo "$*";' if mirror_stdout else ""
    trap_body = "\n".join(filter(None, [
        'say "TERM $(date +%s)"', on_term, f"end=$((SECONDS + {lifetime_after_term}))",
    ]))
    script = cluster.write_file(
        f"{prefix}-ticker.sh",
        "#!/bin/bash\n"
        f'log="{path}"\n'
        f'say() {{ echo "$*" >> "$log";{mirror} }}\n'
        'say "START $(date +%s) ${SPUR_JOB_ID:-}"\n'
        'echo "IDENT ${SLURM_PROCID:-} $(hostname)" >> "$log"\n'
        "end=999999\n"
        f"trap '{trap_body}' TERM\n"
        'while [ "$SECONDS" -lt "$end" ]; do say "TICK $(date +%s)"; sleep 1 & wait $!; done\n'
        "exit 0\n",
        all_nodes=True,
    )
    return script, log


def _write_signal_catcher(cluster, prefix: str) -> tuple[str, str, str]:
    """A step that traps SIGWINCH, logs it and runs until it is stopped, with a child of its own
    that traps and logs it too; READY marks both traps. Returns the script, the task's log and
    the child's log."""
    log = f"{cluster.remote_dir}/{prefix}-catcher.log"
    child_log = f"{cluster.remote_dir}/{prefix}-catcher.child"
    script = cluster.write_file(
        f"{prefix}-catcher.sh",
        "#!/bin/bash\n"
        f"log={log}\n"
        f"child_log={child_log}\n"
        "trap 'echo \"SIG $(date +%s)\" >> \"$log\"' WINCH\n"
        "(\n"
        "  trap 'echo \"SIG $(date +%s)\" >> \"$child_log\"' WINCH\n"
        '  echo "READY $(date +%s)" >> "$child_log"\n'
        "  while true; do sleep 1 & wait $!; done\n"
        ") &\n"
        'until grep -q "^READY" "$child_log" 2>/dev/null; do sleep 0.1; done\n'
        'echo "READY $(date +%s)" >> "$log"\n'
        "while true; do sleep 1 & wait $!; done\n",
        all_nodes=True,
    )
    return script, log, child_log


def _submit_signal_batch(
    cluster, name: str, catcher: str, *, nodes: int, placement: str | None
) -> tuple[int, str]:
    """A batch script that traps and logs SIGWINCH itself (so the job's signal does not end it) and
    keeps a background step running. Returns the job id and the script's own log."""
    script_log = f"{cluster.remote_dir}/{name}-script.log"
    job_id, _ = _submit_batch(
        cluster, name,
        f"trap 'echo SIG >> {script_log}' WINCH\n"
        f"srun -N{nodes} {catcher} &\n"
        "step=$!\n"
        'while kill -0 "$step" 2>/dev/null; do wait "$step"; done',
        nodes=nodes, placement=placement,
    )
    return job_id, script_log


def _assert_signal_scope(
    cluster, catcher_log: str, child_log: str, script_log: str, job_id: int, step_nodes: int
) -> None:
    for node, name in zip(cluster.nodes, cluster.node_names):
        got = _timestamps(node.read_file(catcher_log), "SIG")
        assert len(got) <= 1, f"{name}: the step task got the signal {len(got)} times"
        child = node.read_file(child_log)
        assert not _timestamps(child, "SIG"), f"{name}: a process the step task started was signalled:\n{child}"
    tasks = sum(len(_timestamps(node.read_file(catcher_log), "SIG")) for node in cluster.nodes)
    assert tasks == step_nodes, f"each of the {step_nodes} step tasks must log the signal once, {tasks} logged in all"
    script = sum(node.read_file(script_log).count("SIG") for node in cluster.nodes)
    assert script == 1, f"the batch script must log the signal exactly once, it logged {script}"
    state = job_state(cluster.squeue_all(), job_id)
    assert state == "R", f"a signal must not end the job, state is {state}:\n{cluster.debug_job(job_id)}"


def _write_uploader(cluster, prefix: str) -> tuple[str, str, str]:
    """A helper that traps TERM (logging it) and writes a done marker after a short while."""
    log = f"{cluster.remote_dir}/{prefix}-uploader.log"
    done = f"{cluster.remote_dir}/{prefix}-uploader.done"
    script = cluster.write_file(
        f"{prefix}-uploader.sh",
        "#!/bin/bash\n"
        f"trap 'echo \"TERM $(date +%s)\" >> {log}' TERM\n"
        f'echo "START $(date +%s)" >> {log}\n'
        f'while [ "$SECONDS" -lt {_UPLOAD_SECS} ]; do sleep 1; done\n'
        f"echo DONE >> {done}\n",
        all_nodes=True,
    )
    return script, log, done


def _timestamps(content: str, kind: str) -> list[int]:
    return [int(m.group(1)) for m in re.finditer(rf"^{kind} (\d+)(?: \d*)?$", content, re.MULTILINE)]


def _wait_tickers_started(cluster, log: str) -> None:
    wait_until(
        lambda: all(_timestamps(node.read_file(log), "START") for node in cluster.nodes),
        timeout_s=_TICKER_START_WAIT_SECS, interval_s=1,
        desc="the ticker to start on every node",
    )


def _wait_tickers_started_anywhere(cluster, log: str) -> None:
    wait_until(
        lambda: any(_timestamps(node.read_file(log), "START") for node in cluster.nodes),
        timeout_s=_TICKER_START_WAIT_SECS, interval_s=1, desc="the program to start",
    )


def _rank_logs(cluster, log: str, ranks: int) -> dict[int, list[tuple[str, str]]]:
    """Each rank's log content with the node that holds it, read from every node's own copy."""
    found: dict[int, list[tuple[str, str]]] = {}
    for node, name in zip(cluster.nodes, cluster.node_names):
        for rank in range(ranks):
            content = node.read_file(f"{log}.rank{rank}")
            if content.strip():
                found.setdefault(rank, []).append((name, content))
    return found


def _wait_ranks_started(cluster, log: str, ranks: int) -> None:
    wait_until(
        lambda: all(
            any(_timestamps(content, "START") for _, content in holders)
            for holders in (_rank_logs(cluster, log, ranks).get(rank, []) for rank in range(ranks))
        ),
        timeout_s=_TICKER_START_WAIT_SECS, interval_s=1,
        desc=f"all {ranks} ranks to start",
    )


def _assert_kept_ticking(content: str, who: str, context: str, *, single_term: bool = True) -> None:
    terms = _timestamps(content, "TERM")
    assert terms, f"{who}: the step never logged SIGTERM ({context}):\n{content}"
    if single_term:
        assert len(terms) == 1, f"{who}: the step logged SIGTERM {len(terms)} times ({context}):\n{content}"
    ticks = _timestamps(content, "TICK")
    kept = max(ticks, default=terms[0]) - terms[0]
    assert kept >= _MIN_TICKS_AFTER_TERM_SECS, (
        f"{who}: the step kept ticking only {kept}s after SIGTERM, but it must keep at least "
        f"{_MIN_TICKS_AFTER_TERM_SECS}s of its kill wait or grace ({context}):\n{content}"
    )


def _assert_kept_ticking_unless_limited(
    content: str, who: str, context: str, limitation: str | None
) -> None:
    """Like `_assert_kept_ticking`, but with a `limitation` the step is expected to lose its kill
    wait: it logs at most one SIGTERM and stops ticking well before the wait is over. Its end can
    come before its own TERM handler has run, so no SIGTERM at all counts, measured from the time
    limit. Anything else fails, the limitation not showing included, so a stale expectation is
    noticed."""
    if limitation is None:
        _assert_kept_ticking(content, who, context)
        return
    terms = _timestamps(content, "TERM")
    starts = _timestamps(content, "START")
    stopped_at = terms[0] if terms else starts[0] + _TIME_LIMIT_MINUTES * 60 if starts else 0
    kept = max(_timestamps(content, "TICK"), default=stopped_at) - stopped_at
    if len(terms) <= 1 and kept < _MIN_TICKS_AFTER_TERM_SECS:
        pytest.xfail(limitation)
    pytest.fail(
        f"{who}: expected the known limitation ({limitation}), i.e. at most one SIGTERM and under "
        f"{_MIN_TICKS_AFTER_TERM_SECS}s of ticking after the stop; saw {len(terms)} SIGTERM(s) and "
        f"{kept}s ({context}):\n{content}"
    )


def _assert_kept_ticking_after_term(
    cluster, log: str, context: str, *, single_term: bool = False
) -> None:
    for node, name in zip(cluster.nodes, cluster.node_names):
        _assert_kept_ticking(node.read_file(log), name, context, single_term=single_term)


def _assert_ranks_kept_ticking(cluster, log: str, ranks: int, context: str) -> None:
    found = _rank_logs(cluster, log, ranks)
    for rank in range(ranks):
        holders = found.get(rank, [])
        assert len(holders) == 1, f"rank {rank} must log on exactly one node ({context}), found {holders}"
        name, content = holders[0]
        _assert_kept_ticking(content, f"rank {rank} on {name}", context)


def _started_job_id(cluster, log: str) -> int | None:
    """The job id the ticker saw in its environment, from its START line."""
    for node in cluster.nodes:
        match = re.search(r"^START \d+ (\d+)$", node.read_file(log), re.MULTILINE)
        if match:
            return int(match.group(1))
    return None


def _batch_host_index(cluster, marker: str) -> int | None:
    """The index of the node whose batch script wrote *marker*, never assumed to be node 0."""
    for index, node in enumerate(cluster.nodes):
        if node.read_file(marker).strip():
            return index
    return None


def _batch_host(cluster, marker: str) -> str:
    index = _batch_host_index(cluster, marker)
    return "unknown" if index is None else cluster.node_names[index]


def _submit_batch(
    cluster, name: str, body: str, *sbatch_args: str, nodes: int = 2,
    placement: str | None = "batch-host",
) -> tuple[int, str]:
    """Submit a batch script that records which node runs it, then runs *body*.

    Returns the job id and the marker file each node running the script appends its name to.
    """
    marker = f"{cluster.remote_dir}/{name}-host.marker"
    script = cluster.write_file(f"{name}.sh", f"#!/bin/bash\nhostname >> {marker}\n{body}\n")
    placement_args = [] if placement is None else [f"--script-placement={placement}"]
    job_id = parse_job_id(cluster.sbatch([f"-N{nodes}", *placement_args, *sbatch_args, script]))
    assert job_id is not None, "submit failed"
    return job_id, marker


def _cancel(cluster, *job_ids: int) -> None:
    for job_id in job_ids:
        cluster.cli_allow_fail(["scancel", str(job_id)])


def _wait_time_limit(cluster, job_id: int) -> str:
    return wait_job(cluster, job_id, timeout=_JOB_END_WAIT_SECS)


def _create_graced_qos_pair(cluster) -> None:
    cluster.sacctmgr(["add", "qos", f"name={_VICTIM_QOS}", "priority=100", f"GraceTime={_GRACE_SECS}"])
    cluster.sacctmgr(["add", "qos", f"name={_HUNTER_QOS}", "priority=10000", f"preempt={_VICTIM_QOS}"])
    # The controller's QOS cache refreshes on the accounting interval.
    time.sleep(_GRACE_QOS_CACHE_WARMUP_SECS)


def _submit_victim(cluster, name: str, body: str, *sbatch_args: str) -> int:
    job_id, _ = _submit_batch(cluster, name, body, "--exclusive", "-q", _VICTIM_QOS, *sbatch_args)
    return job_id


def _submit_preemptor(cluster, name: str) -> int:
    script = cluster.write_file(f"{name}-preemptor.sh", "#!/bin/bash\nsleep 5\n")
    job_id = parse_job_id(cluster.sbatch(["-N2", "--exclusive", "-q", _HUNTER_QOS, script]))
    assert job_id is not None, "preemptor submit failed"
    return job_id


def _grace_keeps_every_rank_ticking(
    cluster, name: str, srun_args: str, ranks: int, *sbatch_args: str
) -> None:
    _create_graced_qos_pair(cluster)
    ticker, log = _write_ticker(cluster, name, per_rank=True)
    victim = _submit_victim(cluster, name, f"srun {srun_args} {ticker}", *sbatch_args)
    preemptor = None
    try:
        _wait_ranks_started(cluster, log, ranks)
        preemptor = _submit_preemptor(cluster, name)
        wait_job(cluster, victim, timeout=_GRACE_END_WAIT_SECS)
        _assert_ranks_kept_ticking(cluster, log, ranks, "preemption grace")
    finally:
        _cancel(cluster, *(job for job in (victim, preemptor) if job is not None))


def _time_limit_keeps_every_rank_ticking(cluster, name: str, srun_args: str, ranks: int) -> None:
    ticker, log = _write_ticker(cluster, name, per_rank=True)
    job_id, _ = _submit_batch(
        cluster, name, f"srun {srun_args} {ticker}",
        "--ntasks-per-node=3", "-t", str(_TIME_LIMIT_MINUTES),
    )
    try:
        _wait_ranks_started(cluster, log, ranks)
        state = _wait_time_limit(cluster, job_id)
        assert state == "TO", f"the job must end TIMEOUT, got {state}:\n{cluster.debug_job(job_id)}"
        _assert_ranks_kept_ticking(cluster, log, ranks, "time limit")
    finally:
        _cancel(cluster, job_id)


def _script_exits_before_its_step(cluster) -> tuple[str, int]:
    """Run a job whose batch script exits on the stop while its step goes on, until the job ends.

    Returns the ticker's log and the index of the batch host.
    """
    ticker, log = _write_ticker(cluster, "exits")
    script_term = f"{cluster.remote_dir}/exits-script-term.marker"
    job_id, marker = _submit_batch(
        cluster, "exits",
        f"trap 'echo TERM >> {script_term}; exit 0' TERM\nsrun -N2 {ticker} &\nwait",
        "-t", str(_TIME_LIMIT_MINUTES),
    )
    try:
        _wait_tickers_started(cluster, log)
        _wait_time_limit(cluster, job_id)
        host = _batch_host_index(cluster, marker)
        assert host is not None, "the batch script never recorded its host"
        return log, host
    finally:
        _cancel(cluster, job_id)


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


def test_s2_script_on_every_node_keeps_each_nodes_step_its_kill_wait(two_node_cluster):
    cluster = two_node_cluster
    ticker, log = _write_ticker(cluster, "tl-allnodes")
    job_id, _ = _submit_batch(
        cluster, "tl-allnodes", f'srun -N1 -n1 -w "$(hostname)" {ticker}', "-t", str(_TIME_LIMIT_MINUTES),
        placement="all-nodes",
    )
    try:
        _wait_tickers_started(cluster, log)
        state = _wait_time_limit(cluster, job_id)
        assert state == "TO", f"the job must end TIMEOUT, got {state}:\n{cluster.debug_job(job_id)}"
        _assert_kept_ticking_after_term(cluster, log, "time limit, script on every node", single_term=True)
    finally:
        _cancel(cluster, job_id)


def test_s5_step_exit_code_is_the_highest_rank_status(two_node_cluster):
    cluster = two_node_cluster
    script = cluster.write_file(
        "ranks-exit.sh",
        "#!/bin/bash\n"
        '[ "$SLURM_PROCID" = 1 ] && { sleep 1; exit 3; }\n'
        "exit 0\n",
        all_nodes=True,
    )

    code, out = cluster.srun_with_exit(["-N1", "--ntasks-per-node=3", script], timeout=_SRUN_WAIT_SECS)

    assert code == 3, f"srun must report the one rank's exit code 3, got {code}:\n{out}"


def test_s6_labelled_output_keeps_flowing_through_the_kill_wait(two_node_cluster):
    cluster = two_node_cluster
    ticker, log = _write_ticker(cluster, "labels", per_rank=True, mirror_stdout=True)
    out = f"{cluster.remote_dir}/labels-%j.out"
    err = f"{cluster.remote_dir}/labels-%j.err"
    job_id, _ = _submit_batch(
        cluster, "labels", f"srun -l --ntasks-per-node=2 {ticker}",
        "--ntasks-per-node=2", "-t", str(_TIME_LIMIT_MINUTES), "-o", out, "-e", err,
        nodes=1, placement=None,
    )
    try:
        _wait_ranks_started(cluster, log, 2)
        _wait_time_limit(cluster, job_id)

        _assert_ranks_kept_ticking(cluster, log, 2, "time limit, labelled output")
        output = cluster.read_output_all_nodes(out.replace("%j", str(job_id)))
        for rank in range(2):
            terms = [int(t) for t in re.findall(rf"^\[{rank}\] TERM (\d+)$", output, re.MULTILINE)]
            assert terms, f"rank {rank} has no labelled TERM line in the job's output:\n{output}"
            later = [
                t for t in map(int, re.findall(rf"^\[{rank}\] TICK (\d+)$", output, re.MULTILINE))
                if t > terms[0]
            ]
            assert len(later) >= _MIN_TICKS_AFTER_TERM_SECS, (
                f"rank {rank} wrote only {len(later)} labelled ticks after SIGTERM, so it died "
                f"while its output was still being read:\n{output}"
            )
        errors = cluster.read_output_all_nodes(err.replace("%j", str(job_id)))
        assert "wait:" not in errors and "not a child" not in errors, (
            f"the wrapper's own shell errors reached the job's stderr:\n{errors}"
        )
    finally:
        _cancel(cluster, job_id)


def test_s8_a_helper_the_term_handler_starts_is_not_signalled(two_node_cluster):
    cluster = two_node_cluster
    uploader, uploader_log, uploader_done = _write_uploader(cluster, "helper")
    ticker, log = _write_ticker(cluster, "helper", on_term=f"{uploader} >/dev/null 2>&1 &")
    job_id, _ = _submit_batch(
        cluster, "helper", f"srun -N2 {ticker}", "-t", str(_TIME_LIMIT_MINUTES)
    )
    try:
        _wait_tickers_started(cluster, log)
        _wait_time_limit(cluster, job_id)

        _assert_kept_ticking_after_term(cluster, log, "time limit, helper started on TERM")
        for node, name in zip(cluster.nodes, cluster.node_names):
            helper = node.read_file(uploader_log)
            assert _timestamps(helper, "START"), f"{name}: the TERM handler never started the helper:\n{helper}"
            assert not _timestamps(helper, "TERM"), f"{name}: the helper was sent SIGTERM:\n{helper}"
            assert "DONE" in node.read_file(uploader_done), (
                f"{name}: the helper did not finish its work:\n{helper}"
            )
    finally:
        _cancel(cluster, job_id)


def test_s11_a_job_signal_reaches_step_tasks_and_the_batch_script_not_their_children(two_node_cluster):
    cluster = two_node_cluster
    catcher, catcher_log, child_log = _write_signal_catcher(cluster, "sig")
    job_id, script_log = _submit_signal_batch(cluster, "sig", catcher, nodes=2, placement="batch-host")
    try:
        wait_until(
            lambda: all(
                re.search(r"^READY ", node.read_file(catcher_log), re.MULTILINE) for node in cluster.nodes
            ),
            timeout_s=_TICKER_START_WAIT_SECS, interval_s=1, desc="the step's signal trap on every node",
        )
        cluster.cli(["scancel", "-s", _JOB_SIGNAL, str(job_id)])
        wait_until(
            lambda: all(_timestamps(node.read_file(catcher_log), "SIG") for node in cluster.nodes),
            timeout_s=_SIGNAL_WAIT_SECS, interval_s=1, desc="every step task to log the signal",
        )
        time.sleep(_SIGNAL_SETTLE_SECS)

        _assert_signal_scope(cluster, catcher_log, child_log, script_log, job_id, step_nodes=2)
    finally:
        _cancel(cluster, job_id)
        wait_job(cluster, job_id, timeout=_KILL_WAIT_SECS + 60)


def test_s13_a_signal_right_after_the_step_is_ready_reaches_task_and_script_once(user_spurd_cluster):
    cluster = user_spurd_cluster
    catcher, catcher_log, child_log = _write_signal_catcher(cluster, "early")
    job_id, script_log = _submit_signal_batch(cluster, "early", catcher, nodes=1, placement=None)
    try:
        wait_until(
            lambda: any(
                re.search(r"^READY ", node.read_file(catcher_log), re.MULTILINE) for node in cluster.nodes
            ),
            timeout_s=_TICKER_START_WAIT_SECS, interval_s=0, desc="the step to install its signal trap",
        )
        cluster.cli(["scancel", "-s", _JOB_SIGNAL, str(job_id)])
        wait_until(
            lambda: any(_timestamps(node.read_file(catcher_log), "SIG") for node in cluster.nodes),
            timeout_s=_SIGNAL_WAIT_SECS, interval_s=1, desc="the step to log the signal",
        )
        time.sleep(_SIGNAL_SETTLE_SECS)

        _assert_signal_scope(cluster, catcher_log, child_log, script_log, job_id, step_nodes=1)
    finally:
        _cancel(cluster, job_id)
        wait_job(cluster, job_id, timeout=_KILL_WAIT_SECS + 60)


def test_s15_a_program_the_script_runs_itself_is_never_sent_the_term(two_node_cluster):
    cluster = two_node_cluster
    program, log = _write_ticker(cluster, "direct")
    job_id, _ = _submit_batch(
        cluster, "direct", program, "-t", str(_TIME_LIMIT_MINUTES), nodes=1, placement=None
    )
    try:
        _wait_tickers_started_anywhere(cluster, log)
        state = _wait_time_limit(cluster, job_id)

        assert state == "TO", f"the job must end TIMEOUT, got {state}:\n{cluster.debug_job(job_id)}"
        for node, name in zip(cluster.nodes, cluster.node_names):
            content = node.read_file(log)
            assert not _timestamps(content, "TERM"), (
                f"{name}: a program the batch script runs itself gets only the final SIGKILL, "
                f"never the SIGTERM:\n{content}"
            )
    finally:
        _cancel(cluster, job_id)


def test_s18_an_agent_restart_during_the_kill_wait_keeps_the_wait(two_node_cluster):
    cluster = two_node_cluster
    ticker, log = _write_ticker(
        cluster, "restart", lifetime_after_term=_RESTART_TICKER_LIFETIME_AFTER_TERM_SECS
    )
    job_id, marker = _submit_batch(
        cluster, "restart", f"srun -N2 {ticker}", "-t", str(_TIME_LIMIT_MINUTES)
    )
    try:
        _wait_tickers_started(cluster, log)
        host = _batch_host_index(cluster, marker)
        assert host is not None, "the batch script never recorded its host"
        restarted = 1 - host if len(cluster.nodes) == 2 else (host + 1) % len(cluster.nodes)
        node = cluster.nodes[restarted]
        wait_until(
            lambda: _timestamps(node.read_file(log), "TERM"),
            timeout_s=60 + 10 + 30, interval_s=1, desc="the stop's SIGTERM on the node to restart",
        )

        cluster.restart_agent(restarted)
        cluster.wait_agent_serving(restarted)

        state = _wait_time_limit(cluster, job_id)
        assert state == "TO", f"the job must end TIMEOUT, got {state}:\n{cluster.debug_job(job_id)}"
        content = node.read_file(log)
        term = _timestamps(content, "TERM")[0]
        kept = max(_timestamps(content, "TICK"), default=term) - term
        name = cluster.node_names[restarted]
        assert _RESTART_MIN_TICKS_AFTER_TERM_SECS <= kept <= _RESTART_MAX_TICKS_AFTER_TERM_SECS, (
            f"{name}: after the agent restart the step kept ticking {kept}s after SIGTERM, "
            f"expected about the {_TIMEOUT_KILL_WAIT_SECS}s kill wait:\n{content}"
        )
    finally:
        _cancel(cluster, job_id)


class TestGrace:
    @pytest.fixture
    def cluster_config_overrides(self):
        return _grace_config()

    def test_s1_every_rank_of_a_two_node_step_is_warned_once_and_keeps_the_grace(self, grace_cluster):
        _grace_keeps_every_rank_ticking(grace_cluster, "g1", "-N2", ranks=2)

    def test_s3_every_rank_of_a_multi_rank_step_is_warned_once_and_keeps_the_grace(self, grace_cluster):
        _grace_keeps_every_rank_ticking(grace_cluster, "g3", "-N2 --ntasks-per-node=3", 6, "--ntasks-per-node=3")


class TestGraceWithoutCgroup:
    """Without a job cgroup the supervisor finds a step's task by other means; the warning and
    the kill wait must still reach it."""

    @pytest.fixture
    def cluster_config_overrides(self):
        return _grace_config(cgroup={"enabled": False})

    def test_s24_a_two_node_step_keeps_the_grace_without_cgroups(self, grace_cluster):
        _grace_keeps_every_rank_ticking(grace_cluster, "nc1", "-N2", ranks=2)

    def test_s24_a_multi_rank_step_keeps_the_grace_without_cgroups(self, grace_cluster):
        _grace_keeps_every_rank_ticking(grace_cluster, "nc3", "-N2 --ntasks-per-node=3", 6, "--ntasks-per-node=3")


class TestTimeLimitMultiRank:
    def test_s4_every_rank_of_a_multi_rank_step_keeps_the_kill_wait(self, two_node_cluster):
        _time_limit_keeps_every_rank_ticking(two_node_cluster, "t4", "-N2 --ntasks-per-node=3", ranks=6)


class TestBatchScriptExitsBeforeItsStep:
    def test_s9_the_other_nodes_step_keeps_its_kill_wait(self, two_node_cluster):
        cluster = two_node_cluster
        log, host = _script_exits_before_its_step(cluster)

        other = 1 - host
        _assert_kept_ticking(
            cluster.nodes[other].read_file(log), cluster.node_names[other],
            "time limit, node without the batch script",
        )


class TestBatchScriptExitsBeforeItsStepOnItsHost:
    def test_s9_the_batch_hosts_step_keeps_its_kill_wait(self, two_node_cluster, agent_as_root):
        cluster = two_node_cluster
        log, host = _script_exits_before_its_step(cluster)

        _assert_kept_ticking_unless_limited(
            cluster.nodes[host].read_file(log), cluster.node_names[host],
            "time limit, batch host", _L1 if agent_as_root else None,
        )


class TestUntrappedStepOutsideTheJobNamespace:
    @pytest.fixture
    def cluster_config_overrides(self):
        return _grace_config()

    def test_s10_an_untrapped_step_on_the_other_node_ends_at_the_warning(
        self, grace_cluster, agent_as_root
    ):
        cluster = grace_cluster
        _create_graced_qos_pair(cluster)
        names = " ".join(cluster.node_names)
        victim_id, marker = _submit_batch(
            cluster, "untrapped",
            f"for n in {names}; do\n"
            '  [ "$n" = "$(hostname -s)" ] || [ "$n" = "$(hostname)" ] || other=$n\n'
            "done\n"
            f'srun -N1 -n1 -w "$other" {_UNTRAPPED_STEP_PROGRAM}',
            "--exclusive", "-q", _VICTIM_QOS,
        )
        preemptor = None
        try:
            wait_until(
                lambda: _batch_host_index(cluster, marker) is not None,
                timeout_s=_TICKER_START_WAIT_SECS, interval_s=1, desc="the batch script to start",
            )
            other = cluster.nodes[1 - _batch_host_index(cluster, marker)]
            running = f"pgrep -fx '{_UNTRAPPED_STEP_PROGRAM}' >/dev/null && echo yes || echo no"
            wait_until(
                lambda: other.exec_allow_fail(running).strip() == "yes",
                timeout_s=_TICKER_START_WAIT_SECS, interval_s=1, desc="the untrapped step to start",
            )

            preemptor = _submit_preemptor(cluster, "untrapped")

            try:
                wait_until(
                    lambda: other.exec_allow_fail(running).strip() == "no",
                    timeout_s=_STEP_ENDS_AT_WARNING_WITHIN_SECS, interval_s=1,
                    desc="the untrapped step to end at the preemption warning",
                )
            except TimeoutError:
                if not agent_as_root:
                    raise
                pytest.xfail(_L2)
            if agent_as_root:
                pytest.fail(f"expected the known limitation ({_L2}), but the step ended at the warning")
        finally:
            _cancel(cluster, *(job for job in (victim_id, preemptor) if job is not None))


class TestTypedStep:
    """A step with its own CPU share lives in a cgroup leaf only a root spurd creates."""

    def test_typed_step_keeps_the_kill_wait_on_every_node(self, cgroup_cluster):
        cluster = cgroup_cluster
        if len(cluster.nodes) < 2:
            pytest.skip(f"needs at least 2 nodes in SPUR_TEST_NODES (got {len(cluster.nodes)})")
        ticker, log = _write_ticker(cluster, "typed")
        job_id, _ = _submit_batch(
            cluster, "typed", f"srun -N2 -c 1 {ticker}", "-c", "2", "-t", str(_TIME_LIMIT_MINUTES)
        )
        try:
            _wait_tickers_started(cluster, log)
            state = _wait_time_limit(cluster, job_id)
            assert state == "TO", f"the job must end TIMEOUT, got {state}:\n{cluster.debug_job(job_id)}"
            _assert_kept_ticking_after_term(cluster, log, "time limit, typed step", single_term=True)
        finally:
            _cancel(cluster, job_id)
