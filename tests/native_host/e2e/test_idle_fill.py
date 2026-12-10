# Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
# SPDX-License-Identifier: Apache-2.0

"""
Black-box end-to-end tests for idle-fill scheduling.

Idle-fill lets a job that has exceeded its QOS group node cap run anyway, on
nodes no job with a quota claim wants.  Such a run is *borrowed*: it is outside
every quota aggregate, it is flagged through ``squeue %W`` and
``sacct --format=Borrowed``, and it is reclaimed when a job that does hold a claim
needs the capacity.

Requires:
  - Postgres on node 0 (accounting_cluster fixture, skips when Docker is absent)
  - enough nodes to stage the scenario; each test skips when short

Every test fills the cluster before asking for the behaviour under test.  That is
not incidental: with an idle node left over, a waiting job is satisfied directly
and no reclaim ever fires, so a test that forgets to fill the cluster passes
while asserting nothing.
"""

import re
import time

import pytest

from cluster import job_state, parse_job_id, wait_job_state

_SLEEP = "#!/bin/bash\nsleep 900\n"

# Long enough that the grace period is not the thing under test, short enough not
# to pad every test: reclaim waits idle_fill_exempt_secs before touching a run.
_EXEMPT_SECS = 5
_WAIT_RECLAIM = 180
# Several scheduler cycles at the default one-second interval. Used wherever the
# assertion is "nothing happened", which needs time to have been given a chance.
_GUARD_SECS = 20


def _config(
    *,
    enabled: bool = True,
    default_time: str | None = "10:00",
    exempt_secs: int = _EXEMPT_SECS,
    borrow_factor: float | None = None,
    cluster_fraction: float | None = None,
) -> dict:
    partition = {
        "name": "default",
        "state": "UP",
        "default": True,
        "nodes": "ALL",
        "max_time": "24:00:00",
        "preempt_mode": "off",
    }
    if default_time is not None:
        partition["default_time"] = default_time
    cfg = {
        "partitions": [partition],
        "scheduler": {
            "idle_fill_enabled": enabled,
            "idle_fill_exempt_secs": exempt_secs,
            # 0 means "no cluster-wide default", so a job submitted without -t has
            # no effective time limit. test_no_time_limit depends on this.
            "default_time_limit_minutes": 0,
        },
        "auth": {"plugin": "none", "allow_root_jobs": True},
    }
    if borrow_factor is not None:
        cfg["scheduler"]["idle_fill_max_borrow_factor"] = borrow_factor
    if cluster_fraction is not None:
        cfg["scheduler"]["idle_fill_max_cluster_fraction"] = cluster_fraction
    return cfg


def _require_nodes(cluster, count: int) -> list[str]:
    if len(cluster.node_names) < count:
        pytest.skip(
            f"needs {count} nodes to stage the scenario, "
            f"inventory has {len(cluster.node_names)}"
        )
    return cluster.node_names


def _borrowed(cluster, job_id: int) -> str | None:
    """The Borrowed column for one job, as squeue reports it ('yes' / 'no')."""
    out = cluster.squeue(["-t", "all", "-o", "%i %W"])
    for line in out.splitlines()[1:]:
        parts = line.split()
        if len(parts) >= 2 and parts[0] == str(job_id):
            return parts[1]
    return None


def _diagnostics(cluster) -> str:
    """Everything needed to tell a scheduling decision apart from a dead cluster."""
    parts = [
        f"squeue:\n{cluster.squeue(['-t', 'all', '-o', '%i %j %u %t %N %W %r'])}",
        f"sinfo:\n{cluster.sinfo()}",
    ]
    try:
        log = cluster.nodes[0].read_file(f"{cluster.log_dir}/spurctld.log")
        parts.append(f"spurctld.log tail:\n{log[-4000:]}")
    except Exception as e:  # noqa: BLE001 - diagnostics must never mask the failure
        parts.append(f"spurctld.log unavailable: {e}")
    for i in range(len(cluster.nodes)):
        try:
            parts.append(
                f"spurd.log on {cluster.node_names[i]}:\n{cluster.spurd_log(i)[-2500:]}"
            )
        except Exception as e:  # noqa: BLE001
            parts.append(f"spurd.log[{i}] unavailable: {e}")
    return "\n\n".join(parts)


def _await_running(cluster, job_id: int, timeout: int = _WAIT_RECLAIM) -> None:
    """wait_job_state, but report the cluster's state when it times out. A bare
    'did not reach R' cannot distinguish a scheduling decision from a dead agent."""
    try:
        wait_job_state(cluster, job_id, "R", timeout=timeout)
    except TimeoutError:
        raise AssertionError(
            f"job {job_id} never started within {timeout}s\n\n{_diagnostics(cluster)}"
        ) from None


def _assert_state(cluster, job_id: int, expected: str, label: str = "") -> None:
    show = cluster.scontrol("show", "job", str(job_id))
    tag = f" ({label})" if label else ""
    assert f"JobState={expected}" in show, (
        f"scontrol show job {job_id}{tag}: expected JobState={expected!r}:\n{show}"
    )


def _submit(cluster, name: str, qos: str, *extra: str) -> int:
    script = cluster.write_file(f"{name}.sh", _SLEEP)
    args = ["-N1", "--exclusive", "-q", qos, f"--job-name={name}"]
    args.extend(extra)
    args.append(script)
    job_id = parse_job_id(cluster.sbatch(args))
    assert job_id is not None, f"{name} submit failed"
    return job_id


def _fill_remaining(cluster, qos: str, tag: str, limit: int = 8) -> list[int]:
    """Occupy every idle node with in-quota jobs, so nothing is left spare."""
    filled = []
    for i in range(limit):
        if _idle_nodes(cluster) == 0:
            break
        job_id = _submit(cluster, f"{tag}{i}", qos, "-t", "30")
        wait_job_state(cluster, job_id, "R", timeout=60)
        filled.append(job_id)
    assert _idle_nodes(cluster) == 0, "cluster must be full before asking for reclaim"
    return filled


def _idle_nodes(cluster) -> int:
    return sum(
        1
        for state in cluster.sinfo_nodes().values()
        if state.lower().startswith("idle")
    )


def _cancel_all(cluster, job_ids) -> None:
    for job_id in job_ids:
        if job_id is not None:
            cluster.cli_allow_fail(["scancel", str(job_id)])


class TestIdleFillSwitchedOffChangesNothing:
    """The regression guard. With the master switch off, an over-quota job must
    pend with QOSGrpNodeLimit and must not be lent the idle node sitting next to
    it. This is the assertion that the feature is genuinely opt-in."""

    @pytest.fixture
    def cluster_config_overrides(self):
        return _config(enabled=False)

    def test_over_quota_job_still_pends_when_idle_fill_is_disabled(self, accounting_cluster):
        c = accounting_cluster
        _require_nodes(c, 2)
        c.sacctmgr(["add", "qos", "name=offcap", "grptres=node=1"])
        time.sleep(15)

        ids = []
        try:
            legit = _submit(c, "off-legit", "offcap", "-t", "30")
            ids.append(legit)
            wait_job_state(c, legit, "R", timeout=60)

            over = _submit(c, "off-over", "offcap", "-t", "30")
            ids.append(over)
            wait_job_state(c, over, "PD", timeout=60)

            # A node is genuinely free, so only the switch is keeping this job down.
            assert _idle_nodes(c) > 0, "fixture needs a spare node to be meaningful"

            time.sleep(_GUARD_SECS)
            assert job_state(c.squeue_all(), over) == "PD", (
                "with idle_fill_enabled=false an over-quota job must never be lent a node"
            )
            _assert_state(c, over, "PENDING", "switch off")
            show = c.scontrol("show", "job", str(over))
            assert "QOSGrpNodeLimit" in show, (
                f"reason must stay the group node cap:\n{show}"
            )
            assert _borrowed(c, over) == "no", "nothing may be flagged borrowed"
        finally:
            _cancel_all(c, ids)


class TestOverQuotaJobBorrowsIdleCapacity:
    """With the switch on, the same job runs on the spare node and is flagged
    borrowed, while the in-quota job beside it is not."""

    @pytest.fixture
    def cluster_config_overrides(self):
        return _config()

    def test_over_quota_job_runs_on_idle_capacity_and_is_flagged(self, accounting_cluster):
        c = accounting_cluster
        _require_nodes(c, 2)
        c.sacctmgr(["add", "qos", "name=borrowcap", "grptres=node=1"])
        time.sleep(15)

        ids = []
        try:
            legit = _submit(c, "b-legit", "borrowcap", "-t", "30")
            ids.append(legit)
            wait_job_state(c, legit, "R", timeout=60)
            assert _borrowed(c, legit) == "no", "an in-quota run is not borrowed"

            over = _submit(c, "b-over", "borrowcap", "-t", "30")
            ids.append(over)
            wait_job_state(c, over, "R", timeout=60)
            _assert_state(c, over, "RUNNING", "borrowed")
            assert _borrowed(c, over) == "yes", (
                "a run that only started because capacity was spare must be flagged borrowed"
            )

            # The stamp must also reach accounting, which is where a completed run is
            # inspected after the fact.
            out = c.sacct(["-j", str(over), "--format=JobID,Borrowed"])
            assert "yes" in out, f"sacct must report the run as borrowed:\n{out}"
        finally:
            _cancel_all(c, ids)


class TestLegitimateClaimReclaimsABorrowedNode:
    """A job holding a real quota claim recovers a borrowed node. The borrowed run
    is requeued with its spec intact, and the in-quota run beside it is untouched.

    The victim's QOS sets preemptmode=cancel deliberately: reclaim must still
    requeue it, because that setting governs preemption between two jobs that both
    hold a claim, and a borrowed run holds none."""

    @pytest.fixture
    def cluster_config_overrides(self):
        return _config()

    def test_borrowed_node_is_reclaimed_and_requeued_not_cancelled(self, accounting_cluster):
        c = accounting_cluster
        _require_nodes(c, 2)
        c.sacctmgr(["add", "qos", "name=rcteam", "grptres=node=1", "preemptmode=cancel"])
        c.sacctmgr(["add", "qos", "name=rcclaim", "grptres=node=8"])
        time.sleep(15)

        ids = []
        try:
            legit = _submit(c, "rc-legit", "rcteam", "-t", "30")
            ids.append(legit)
            wait_job_state(c, legit, "R", timeout=60)

            borrowed = _submit(c, "rc-borrow", "rcteam", "-t", "30")
            ids.append(borrowed)
            wait_job_state(c, borrowed, "R", timeout=60)
            assert _borrowed(c, borrowed) == "yes", "fixture needs a borrowed run"

            ids.extend(_fill_remaining(c, "rcclaim", "rc-fill"))
            time.sleep(_EXEMPT_SECS + 3)

            claim = _submit(c, "rc-claim", "rcclaim", "-t", "30")
            ids.append(claim)

            # The borrowed run must be requeued, not cancelled, despite
            # preemptmode=cancel on its QOS.
            wait_job_state(c, borrowed, "PD", timeout=_WAIT_RECLAIM)
            _assert_state(c, borrowed, "PENDING", "after reclaim")
            assert _borrowed(c, borrowed) == "yes", (
                "a requeued borrowed run keeps its stamp"
            )

            _await_running(c, claim)
            _assert_state(c, claim, "RUNNING", "claim placed")

            # The job with a claim was never a candidate for eviction.
            assert job_state(c.squeue_all(), legit) == "R", (
                "a run inside its quota must never be reclaimed"
            )
            _assert_state(c, legit, "RUNNING", "in-quota untouched")

            # Spec intact through the requeue: same node count and time limit.
            show = c.scontrol("show", "job", str(borrowed))
            assert "NumNodes=1" in show, f"requeued spec must be intact:\n{show}"
            assert "TimeLimit=00:30:00" in show, f"requeued spec must be intact:\n{show}"

            # And the reclaimed run is visible as borrowed in accounting.
            out = c.sacct(["-j", str(borrowed), "--format=JobID,State,Borrowed"])
            assert "yes" in out, f"sacct must flag the reclaimed run:\n{out}"
        finally:
            _cancel_all(c, ids)


class TestMultiBorrowReclaim:
    """The permanent guard for the multi-borrow defect: a QOS holding two or more
    borrowed runs must still yield capacity to a legitimate claim.

    A per-run over-quota test lets every borrower measure itself against the same
    slice of headroom, so all of them read as legitimate and the reclaimable pool
    comes back empty. Both cases below hold two borrowed runs at once; the second
    is the one a per-run test provably fails, because with the team's legitimate
    usage back to zero each borrower on its own fits the cap."""

    @pytest.fixture
    def cluster_config_overrides(self):
        return _config()

    def test_two_borrowers_yield_to_a_legitimate_claim(self, accounting_cluster):
        c = accounting_cluster
        _require_nodes(c, 3)
        c.sacctmgr(["add", "qos", "name=mbteam", "grptres=node=1"])
        c.sacctmgr(["add", "qos", "name=mbclaim", "grptres=node=8"])
        time.sleep(15)

        ids = []
        try:
            legit = _submit(c, "mb-legit", "mbteam", "-t", "30")
            ids.append(legit)
            wait_job_state(c, legit, "R", timeout=60)

            borrowers = []
            for i in (1, 2):
                job_id = _submit(c, f"mb-borrow{i}", "mbteam", "-t", "30")
                ids.append(job_id)
                borrowers.append(job_id)
                wait_job_state(c, job_id, "R", timeout=60)
                assert _borrowed(c, job_id) == "yes", f"mb-borrow{i} must be borrowed"

            ids.extend(_fill_remaining(c, "mbclaim", "mb-fill"))
            time.sleep(_EXEMPT_SECS + 3)

            claim = _submit(c, "mb-claim", "mbclaim", "-t", "30")
            ids.append(claim)
            _await_running(c, claim)

            # Exactly one borrower gives up its node: the claim needed one node, and
            # reclaim evicts the minimum that closes the shortfall.
            sq = c.squeue_all()
            states = [job_state(sq, b) for b in borrowers]
            assert states.count("PD") == 1, (
                f"exactly one borrower must be reclaimed, got {states}"
            )
            assert states.count("R") == 1, (
                f"the other borrower must keep running, got {states}"
            )
            assert job_state(sq, legit) == "R", "the in-quota run must be untouched"
        finally:
            _cancel_all(c, ids)

    def test_two_borrowers_with_no_legitimate_sibling_are_still_reclaimable(
        self, accounting_cluster
    ):
        c = accounting_cluster
        _require_nodes(c, 3)
        c.sacctmgr(["add", "qos", "name=mzteam", "grptres=node=1"])
        c.sacctmgr(["add", "qos", "name=mzclaim", "grptres=node=8"])
        time.sleep(15)

        ids = []
        try:
            # The legitimate run exists only to push the siblings over the cap, so
            # that they are stamped. It goes away in a moment.
            legit = _submit(c, "mz-legit", "mzteam", "-t", "30")
            ids.append(legit)
            wait_job_state(c, legit, "R", timeout=60)

            borrowers = []
            for i in (1, 2):
                job_id = _submit(c, f"mz-borrow{i}", "mzteam", "-t", "30")
                ids.append(job_id)
                borrowers.append(job_id)
                wait_job_state(c, job_id, "R", timeout=60)
                assert _borrowed(c, job_id) == "yes", f"mz-borrow{i} must be borrowed"

            ids.extend(_fill_remaining(c, "mzclaim", "mz-fill"))

            # Drop the team's legitimate usage to zero while both borrowed runs keep
            # their nodes. Each borrower now fits the cap on its own, which is exactly
            # the state a per-run over-quota test mistakes for "became legitimate".
            c.cli_allow_fail(["scancel", str(legit)])
            ids.remove(legit)
            time.sleep(8)
            ids.extend(_fill_remaining(c, "mzclaim", "mz-refill"))
            time.sleep(_EXEMPT_SECS + 3)

            for job_id in borrowers:
                assert job_state(c.squeue_all(), job_id) == "R", (
                    "both borrowed runs must still hold their nodes at this point"
                )

            claim = _submit(c, "mz-claim", "mzclaim", "-t", "30")
            ids.append(claim)
            _await_running(c, claim)

            sq = c.squeue_all()
            states = [job_state(sq, b) for b in borrowers]
            assert states.count("PD") == 1, (
                "a team holding two nodes on a cap of one is over quota, so a "
                f"legitimate claim must reclaim one of its borrowed runs, got {states}"
            )
        finally:
            _cancel_all(c, ids)


class TestUnplaceableJobEvictsNothing:
    """A job that can never be placed must not evict a borrowed run, however long
    it waits. Without this, a job asking for the impossible would requeue one
    borrowed job per scheduler cycle forever."""

    @pytest.fixture
    def cluster_config_overrides(self):
        return _config()

    def test_a_job_that_can_never_be_placed_reclaims_nothing(self, accounting_cluster):
        c = accounting_cluster
        _require_nodes(c, 2)
        c.sacctmgr(["add", "qos", "name=upteam", "grptres=node=1"])
        c.sacctmgr(["add", "qos", "name=upclaim", "grptres=node=8"])
        time.sleep(15)

        ids = []
        try:
            legit = _submit(c, "up-legit", "upteam", "-t", "30")
            ids.append(legit)
            wait_job_state(c, legit, "R", timeout=60)

            borrowed = _submit(c, "up-borrow", "upteam", "-t", "30")
            ids.append(borrowed)
            wait_job_state(c, borrowed, "R", timeout=60)
            assert _borrowed(c, borrowed) == "yes", "fixture needs a borrowed run"

            ids.extend(_fill_remaining(c, "upclaim", "up-fill"))
            time.sleep(_EXEMPT_SECS + 3)

            # More CPUs than any node has, so no eviction can ever help it.
            greedy = _submit(c, "up-greedy", "upclaim", "-t", "30", "-c", "9999")
            ids.append(greedy)
            wait_job_state(c, greedy, "PD", timeout=60)

            # Several cycles: the borrowed run must survive all of them.
            time.sleep(_GUARD_SECS)
            sq = c.squeue_all()
            assert job_state(sq, borrowed) == "R", (
                "an unplaceable job must not evict a borrowed run"
            )
            _assert_state(c, borrowed, "RUNNING", "survived the unplaceable job")
            assert job_state(sq, greedy) == "PD", "the unplaceable job stays pending"
        finally:
            _cancel_all(c, ids)


class TestNoTimeLimitIsRefusedIdleFill:
    """A job with no effective time limit is never lent capacity. An unbounded
    borrowed run could hold its node forever, and the team whose quota it borrowed
    would have no recourse."""

    @pytest.fixture
    def cluster_config_overrides(self):
        # No partition default_time and no cluster default, so a job submitted
        # without -t genuinely has no limit.
        return _config(default_time=None)

    def test_a_job_with_no_time_limit_does_not_borrow(self, accounting_cluster):
        c = accounting_cluster
        _require_nodes(c, 2)
        c.sacctmgr(["add", "qos", "name=ntcap", "grptres=node=1"])
        time.sleep(15)

        ids = []
        try:
            legit = _submit(c, "nt-legit", "ntcap", "-t", "30")
            ids.append(legit)
            wait_job_state(c, legit, "R", timeout=60)

            # Deliberately no -t.
            unbounded = _submit(c, "nt-unbounded", "ntcap")
            ids.append(unbounded)
            wait_job_state(c, unbounded, "PD", timeout=60)

            assert _idle_nodes(c) > 0, "fixture needs a spare node to be meaningful"
            time.sleep(_GUARD_SECS)

            assert job_state(c.squeue_all(), unbounded) == "PD", (
                "a job with no effective time limit must not be lent a node"
            )
            show = c.scontrol("show", "job", str(unbounded))
            assert "TimeLimit=UNLIMITED" in show, (
                f"fixture must produce an unbounded job:\n{show}"
            )
            assert "QOSGrpNodeLimit" in show, (
                f"it stays blocked by the group node cap:\n{show}"
            )
            assert _borrowed(c, unbounded) == "no", "and it is not flagged borrowed"
        finally:
            _cancel_all(c, ids)


class TestReclaimEvictsLowestPriorityFirst:
    """A legitimate claim must spend the cheapest opportunistic run first.

    The design's eviction order is "lowest-priority opportunistic jobs first
    (typically burst), then higher-priority idle-fill if still insufficient". With
    one node needed and two candidates available -- a low-priority burst job and a
    high-priority borrowed run -- the burst job is the one that must go.

    Node-order selection passes or fails this by luck depending on which node the
    scheduler happens to walk first, so the burst job is deliberately placed on the
    node the in-quota run did *not* take.
    """

    @pytest.fixture
    def cluster_config_overrides(self):
        return _config()

    def test_a_low_priority_burst_job_is_evicted_before_a_borrowed_run(
        self, accounting_cluster
    ):
        c = accounting_cluster
        _require_nodes(c, 3)
        # teamcap: cap 1, so its second run borrows. Priority well above burst.
        c.sacctmgr(["add", "qos", "name=pteam", "grptres=node=1", "priority=5000"])
        # burst: inside its own quota, reclaimable only via the flag, lowest priority.
        c.sacctmgr(["add", "qos", "name=pburst", "grptres=node=8",
                    "priority=1", "idlefillpreemptable=yes"])
        c.sacctmgr(["add", "qos", "name=pclaim", "grptres=node=8", "priority=100"])
        time.sleep(15)

        ids = []
        try:
            legit = _submit(c, "p-legit", "pteam", "-t", "30")
            ids.append(legit)
            wait_job_state(c, legit, "R", timeout=60)

            borrowed = _submit(c, "p-borrow", "pteam", "-t", "30")
            ids.append(borrowed)
            wait_job_state(c, borrowed, "R", timeout=60)
            assert _borrowed(c, borrowed) == "yes", "fixture needs a borrowed run"

            burst = _submit(c, "p-burst", "pburst", "-t", "30")
            ids.append(burst)
            wait_job_state(c, burst, "R", timeout=60)
            assert _borrowed(c, burst) == "no", (
                "a burst job runs inside its quota and is not stamped"
            )

            assert _idle_nodes(c) == 0, "cluster must be full before the claim"
            time.sleep(_EXEMPT_SECS + 3)

            claim = _submit(c, "p-claim", "pclaim", "-t", "30")
            ids.append(claim)
            _await_running(c, claim)

            # The cheap victim went; the expensive borrowed run kept its node.
            sq = c.squeue_all()
            assert job_state(sq, burst) == "PD", (
                "the low-priority burst job is the cheapest victim and must be evicted"
            )
            assert job_state(sq, borrowed) == "R", (
                "a higher-priority borrowed run must be spared while a cheaper "
                "opportunistic victim is available"
            )
            assert job_state(sq, legit) == "R", "the in-quota run is never a victim"
        finally:
            _cancel_all(c, ids)


class TestBorrowFactorCeiling:
    """`idle_fill_max_borrow_factor` caps borrowing at a multiple of the QOS's own
    group node cap. At 1.0 against a cap of one node, the first loan is allowed and
    the second is refused even though capacity is free."""

    @pytest.fixture
    def cluster_config_overrides(self):
        return _config(borrow_factor=1.0)

    def test_a_second_loan_is_refused_at_the_ceiling(self, accounting_cluster):
        c = accounting_cluster
        _require_nodes(c, 3)
        c.sacctmgr(["add", "qos", "name=bfteam", "grptres=node=1"])
        time.sleep(15)

        ids = []
        try:
            legit = _submit(c, "bf-legit", "bfteam", "-t", "30")
            ids.append(legit)
            wait_job_state(c, legit, "R", timeout=60)

            first = _submit(c, "bf-borrow1", "bfteam", "-t", "30")
            ids.append(first)
            wait_job_state(c, first, "R", timeout=60)
            assert _borrowed(c, first) == "yes", "the first loan is within the ceiling"

            second = _submit(c, "bf-borrow2", "bfteam", "-t", "30")
            ids.append(second)
            wait_job_state(c, second, "PD", timeout=60)

            # A node is genuinely free, so only the ceiling is holding this job.
            assert _idle_nodes(c) > 0, "fixture needs spare capacity to be meaningful"
            time.sleep(_GUARD_SECS)

            assert job_state(c.squeue_all(), second) == "PD", (
                "a second loan must be refused at a ceiling of 1x the node cap"
            )
            assert _borrowed(c, second) == "no", "a refused loan is not stamped"
            show = c.scontrol("show", "job", str(second))
            assert "QOSGrpNodeLimit" in show, (
                f"it stays blocked by its group node cap:\n{show}"
            )
        finally:
            _cancel_all(c, ids)


class TestBorrowFactorAdmitsBelowTheCeiling:
    """The control for the test above: the same second loan is admitted when the
    ceiling allows two. Without this, a bug that refused *all* borrowing would pass
    the refusal test."""

    @pytest.fixture
    def cluster_config_overrides(self):
        return _config(borrow_factor=2.0)

    def test_a_second_loan_is_admitted_below_the_ceiling(self, accounting_cluster):
        c = accounting_cluster
        _require_nodes(c, 3)
        c.sacctmgr(["add", "qos", "name=b2team", "grptres=node=1"])
        time.sleep(15)

        ids = []
        try:
            legit = _submit(c, "b2-legit", "b2team", "-t", "30")
            ids.append(legit)
            wait_job_state(c, legit, "R", timeout=60)

            for i in (1, 2):
                job_id = _submit(c, f"b2-borrow{i}", "b2team", "-t", "30")
                ids.append(job_id)
                wait_job_state(c, job_id, "R", timeout=60)
                assert _borrowed(c, job_id) == "yes", (
                    f"loan {i} is within a ceiling of 2x the node cap"
                )
        finally:
            _cancel_all(c, ids)


class TestClusterFractionCeiling:
    """`idle_fill_max_cluster_fraction` caps borrowing as a share of the cluster,
    which the factor cannot do because it scales with the team's own quota. A
    fraction small enough to floor to one node must refuse the second loan even
    though the factor alone would allow four."""

    @pytest.fixture
    def cluster_config_overrides(self):
        # 0.34 of a 3-node cluster floors to 1; the factor would allow 4. The
        # tighter of the two must win.
        return _config(borrow_factor=4.0, cluster_fraction=0.34)

    def test_the_tighter_of_the_two_ceilings_wins(self, accounting_cluster):
        c = accounting_cluster
        nodes = _require_nodes(c, 3)
        if len(nodes) != 3:
            pytest.skip(
                f"fraction arithmetic in this test assumes exactly 3 nodes, got {len(nodes)}"
            )
        c.sacctmgr(["add", "qos", "name=cfteam", "grptres=node=1"])
        time.sleep(15)

        ids = []
        try:
            legit = _submit(c, "cf-legit", "cfteam", "-t", "30")
            ids.append(legit)
            wait_job_state(c, legit, "R", timeout=60)

            first = _submit(c, "cf-borrow1", "cfteam", "-t", "30")
            ids.append(first)
            wait_job_state(c, first, "R", timeout=60)
            assert _borrowed(c, first) == "yes", "one node is within the fraction"

            second = _submit(c, "cf-borrow2", "cfteam", "-t", "30")
            ids.append(second)
            wait_job_state(c, second, "PD", timeout=60)
            assert _idle_nodes(c) > 0, "fixture needs spare capacity to be meaningful"
            time.sleep(_GUARD_SECS)

            assert job_state(c.squeue_all(), second) == "PD", (
                "the cluster fraction is the tighter ceiling and must refuse the loan, "
                "even though the factor alone would admit it"
            )
        finally:
            _cancel_all(c, ids)


class TestExemptWindowProtectsAFreshBorrow:
    """`idle_fill_exempt_secs` protects a borrowed run for its first seconds. The
    existing tests only wait it out; this one asserts the protection itself, which is
    the half that could silently regress to zero."""

    @pytest.fixture
    def cluster_config_overrides(self):
        # Long enough to observe the protection without making the test slow.
        return _config(exempt_secs=45)

    def test_a_borrowed_run_is_not_reclaimed_inside_the_window(self, accounting_cluster):
        c = accounting_cluster
        _require_nodes(c, 3)
        c.sacctmgr(["add", "qos", "name=exteam", "grptres=node=1"])
        c.sacctmgr(["add", "qos", "name=exclaim", "grptres=node=8"])
        time.sleep(15)

        ids = []
        try:
            legit = _submit(c, "ex-legit", "exteam", "-t", "30")
            ids.append(legit)
            wait_job_state(c, legit, "R", timeout=60)

            borrowed = _submit(c, "ex-borrow", "exteam", "-t", "30")
            ids.append(borrowed)
            wait_job_state(c, borrowed, "R", timeout=60)
            assert _borrowed(c, borrowed) == "yes", "fixture needs a borrowed run"

            ids.extend(_fill_remaining(c, "exclaim", "ex-fill"))

            # Claim immediately, well inside the 45s window.
            claim = _submit(c, "ex-claim", "exclaim", "-t", "30")
            ids.append(claim)
            time.sleep(_GUARD_SECS)

            sq = c.squeue_all()
            assert job_state(sq, borrowed) == "R", (
                "a borrowed run must be protected for its exempt window, so the claim "
                "waits rather than evicting a run that just started"
            )
            assert job_state(sq, claim) == "PD", (
                "the claim waits while the window protects the borrowed run"
            )

            # And once the window passes, the reclaim does happen -- otherwise this
            # test would also pass if reclaim were broken entirely.
            _await_running(c, claim)
            assert job_state(c.squeue_all(), borrowed) == "PD", (
                "after the window the borrowed run is reclaimed"
            )
        finally:
            _cancel_all(c, ids)


class TestOpportunisticReclaimsFromCheaperOpportunistic:
    """Rule (B): an opportunistic job may displace only cheaper opportunistic work.

    Distinct from the eviction-order case above, where the reclaimer holds a quota
    claim. Here the reclaimer is itself over quota and has no claim, so the only
    thing entitling it to a node is being dearer than what sits there.
    """

    @pytest.fixture
    def cluster_config_overrides(self):
        return _config()

    def test_a_dearer_idle_fill_job_displaces_a_cheaper_burst_job(
        self, accounting_cluster
    ):
        c = accounting_cluster
        _require_nodes(c, 3)
        # Cap 1, so this QOS's second run borrows. Dearer than burst.
        c.sacctmgr(["add", "qos", "name=bteam", "grptres=node=1", "priority=5000"])
        c.sacctmgr(["add", "qos", "name=bburst", "grptres=node=8",
                    "priority=1", "idlefillpreemptable=yes"])
        time.sleep(15)

        ids = []
        try:
            legit = _submit(c, "b-legit", "bteam", "-t", "30")
            ids.append(legit)
            wait_job_state(c, legit, "R", timeout=60)

            burst = _submit(c, "b-burst", "bburst", "-t", "30")
            ids.append(burst)
            wait_job_state(c, burst, "R", timeout=60)

            cheap_ids = [burst] + _fill_remaining(c, "bburst", "b-fill")
            ids += cheap_ids
            assert _idle_nodes(c) == 0, "cluster must be full before the reclaimer"
            time.sleep(_EXEMPT_SECS + 3)

            # Over its own cap, so it can only run by borrowing, and the only
            # capacity is held by work cheaper than it.
            borrower = _submit(c, "b-borrow", "bteam", "-t", "30")
            ids.append(borrower)

            deadline = time.time() + _WAIT_RECLAIM
            displaced = None
            while time.time() < deadline and displaced is None:
                rows = c.squeue(["-t", "all", "-o", "%i %t %r"]).splitlines()[1:]
                for row in rows:
                    parts = row.split(maxsplit=2)
                    if len(parts) == 3 and f"job {borrower}" in parts[2]:
                        displaced = int(parts[0])
                        break
                if displaced is None:
                    time.sleep(2)

            assert displaced in cheap_ids, (
                f"a dearer idle-fill job must displace cheaper opportunistic work, "
                f"got {displaced}\n{_diagnostics(c)}"
            )
            assert job_state(c.squeue_all(), legit) == "R", (
                "the in-quota run is never a victim"
            )
        finally:
            _cancel_all(c, ids)

    def test_a_cheaper_burst_job_cannot_displace_a_dearer_borrowed_run(
        self, accounting_cluster
    ):
        """The negative control. Without it a reclaimer that ignores the ceiling
        entirely would pass the positive case."""
        c = accounting_cluster
        _require_nodes(c, 3)
        c.sacctmgr(["add", "qos", "name=nteam", "grptres=node=1", "priority=5000"])
        # Over its own cap so it must borrow, but cheaper than every borrowed run.
        c.sacctmgr(["add", "qos", "name=nburst", "grptres=node=1",
                    "priority=1", "idlefillpreemptable=yes"])
        time.sleep(15)

        ids = []
        try:
            legit = _submit(c, "n-legit", "nteam", "-t", "30")
            ids.append(legit)
            wait_job_state(c, legit, "R", timeout=60)

            borrowed = _submit(c, "n-borrow", "nteam", "-t", "30")
            ids.append(borrowed)
            wait_job_state(c, borrowed, "R", timeout=60)
            assert _borrowed(c, borrowed) == "yes", "fixture needs a borrowed run"

            ids += _fill_remaining(c, "nteam", "n-fill")
            assert _idle_nodes(c) == 0, "cluster must be full before the reclaimer"
            time.sleep(_EXEMPT_SECS + 3)

            cheap = _submit(c, "n-cheap", "nburst", "-t", "30")
            ids.append(cheap)
            time.sleep(_WAIT_RECLAIM)

            sq = c.squeue_all()
            assert job_state(sq, cheap) == "PD", (
                f"a cheaper opportunistic job must not displace a dearer one"
                f"\n{_diagnostics(c)}"
            )
            assert job_state(sq, borrowed) == "R", (
                f"the dearer borrowed run must keep its node\n{_diagnostics(c)}"
            )
        finally:
            _cancel_all(c, ids)


class TestReclaimedBurstJobYieldsToItsReclaimer:
    """Capacity reclaimed for a claim must go to that claim.

    A burst job is reclaimable only through its QOS flag, so it is not a borrow
    candidate and is scheduled in normal priority order. At equal priority the
    requeued burst job has the lower job ID, and a burst QOS can also have a
    higher priority. If the scheduler offers it the freed capacity first, it
    starts again, the claim stays pending, and the next reclaim repeats the
    cycle. A second burst job queued before the claim starts the same cycle.

    The jobs run on one node: every other node is excluded, so the claim cannot
    start on an idle node without a reclaim. The sizes overlap on any node with
    two or more CPUs. CPUs only, so GPUs cannot hide the outcome.
    """

    @pytest.fixture
    def cluster_config_overrides(self):
        return _config()

    @pytest.mark.parametrize(
        "burst_priority", [10, 20, 5], ids=["equal", "burst-higher", "burst-lower"]
    )
    def test_the_claim_starts_and_the_burst_job_waits(
        self, accounting_cluster, burst_priority
    ):
        self._reclaim_for_the_claim(accounting_cluster, burst_priority, 1)

    def test_a_second_burst_job_does_not_take_the_reclaimed_capacity(
        self, accounting_cluster
    ):
        self._reclaim_for_the_claim(accounting_cluster, 10, 2)

    @staticmethod
    def _reclaim_for_the_claim(c, burst_priority: int, burst_jobs: int) -> None:
        node, *others = c.node_names
        cpus = int(re.search(r"CPUTot=(\d+)", c.scontrol_show_node(node)).group(1))
        if cpus < 2:
            pytest.skip(f"{node} has {cpus} CPU, too few to stage the overlap")
        claim_cpus = cpus // 2
        burst_cpus = cpus - claim_cpus + 1
        pin = [f"--exclude={','.join(others)}"] if others else []
        c.sacctmgr(["add", "qos", "name=yburst", f"priority={burst_priority}",
                    "idlefillpreemptable=yes"])
        c.sacctmgr(["add", "qos", "name=yclaim", "priority=10"])
        time.sleep(15)

        def submit(name: str, qos: str, n_cpus: int) -> int:
            script = c.write_file(f"{name}.sh", _SLEEP)
            job_id = parse_job_id(c.sbatch(
                ["-N1", "-c", str(n_cpus), "-q", qos, "-t", "30", *pin,
                 f"--job-name={name}", script]))
            assert job_id is not None, f"{name} submit failed"
            return job_id

        ids = []
        try:
            first = submit("y-burst-0", "yburst", burst_cpus)
            ids.append(first)
            _await_running(c, first, timeout=60)
            # Two burst jobs cannot share the node, so the later ones queue.
            ids.extend(submit(f"y-burst-{i}", "yburst", burst_cpus)
                       for i in range(1, burst_jobs))
            time.sleep(_EXEMPT_SECS + 3)

            claim = submit("y-claim", "yclaim", claim_cpus)
            ids.append(claim)
            _await_running(c, claim)

            # The claim holds the node until it ends, so burst jobs that are
            # still pending a guard period later have really yielded.
            time.sleep(_GUARD_SECS)
            sq = c.squeue_all()
            assert job_state(sq, claim) == "R", (
                f"the claim must keep the reclaimed capacity\n\n{_diagnostics(c)}"
            )
            for burst in ids[:-1]:
                assert job_state(sq, burst) == "PD", (
                    f"burst job {burst} must wait\n\n{_diagnostics(c)}"
                )
        finally:
            _cancel_all(c, ids)
