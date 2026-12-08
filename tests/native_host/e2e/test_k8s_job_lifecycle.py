# Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
# SPDX-License-Identifier: Apache-2.0

"""E2E: what ends, interrupts or authorises a Kubernetes cluster job (``sbatch|salloc --k8s``).

Covers the paths ``test_k8s_job.py`` leaves out: verified identities, a lost node and a dead agent,
preemption, a ``spurd`` restart while the cluster is up, and ``salloc --k8s``. The promises are in
``docs/user-guide/kubernetes-clusters.rst``, ``docs/deployment/managed-kubernetes.rst`` and
``docs/admin-guide/rbac.rst``. Helpers and conventions are those of ``test_k8s_job.py``.

Needs rootful spurd (sudo) and k0s on the nodes or the internet to fetch it. The identity tests
and the preemption tests also need Docker on node 0 for Postgres, and skip without it; the node
loss tests need 2 nodes.
"""

from __future__ import annotations

import threading
import time
from dataclasses import dataclass

import pytest

from cluster import (
    job_state,
    key_values,
    parse_job_id,
    retry_until_qos_ready,
    wait_job,
    wait_node_gone,
    wait_node_state,
    wait_until,
)
from test_k8s_job import (
    BRING_UP_SECS,
    IMAGE_PULL_FAILURES,
    TEARDOWN_SECS,
    _assert_all_ready,
    _drop,
    _end_job,
    _fetch_kubeconfig,
    _fetch_served_kubeconfig,
    _first_script_view,
    _is_host,
    _script_runs,
    _status_nodes,
    _submit,
    _wait_api,
)
from test_upgrade_k0s import BUSYBOX_IMAGE, _restart_agent_and_wait

# The controller marks a silent node down after the fixture's heartbeat timeout (60 s) and two
# failed probes a health tick (30 s) apart; the margin covers a slow tick.
NODE_LOSS_SECS = 300
# How long a preemptor that must not start is watched.
GUARD_SECS = 20

ROLE_REFUSAL = "verified Operator or Administrator identity"
UNIT_UP_STATES = ("active", "activating", "deactivating", "reloading")


# --- helpers ----------------------------------------------------------------


@dataclass
class _Sample:
    at: float
    k0s_up: bool
    states: dict[int, str | None]


class _Watch:
    """Samples one node's k0s units, on the node's own clock, together with the queue state of
    some jobs, so a test can order a job's start against the end of the cluster."""

    def __init__(self, c, node_index: int, job_ids: list[int]):
        self.c = c
        self.node = c.nodes[node_index]
        self.job_ids = job_ids
        self.samples: list[_Sample] = []

    def sample(self) -> None:
        # The queue is read first: a job seen running with k0s still up in the reading after it
        # started too early; the reverse order could blame a job that started after k0s left.
        queue = self.c.squeue_all()
        states = {job: job_state(queue, job) for job in self.job_ids}
        words = self.node.exec_allow_fail("date +%s.%N; systemctl is-active k0scontroller k0sworker 2>&1").split()
        try:
            at = float(words[0])
        except (IndexError, ValueError):
            return
        self.samples.append(_Sample(at, any(w in UNIT_UP_STATES for w in words[1:]), states))

    def sample_for(self, secs: int) -> None:
        deadline = time.time() + secs

        def window_over() -> bool:
            self.sample()
            return time.time() >= deadline

        wait_until(window_over, timeout_s=secs + 60, interval_s=1, tolerate=(Exception,),
                   desc=f"{secs} s of samples")

    def until_started(self, out_path: str, desc: str, timeout: int = TEARDOWN_SECS) -> float:
        """Sample until a job that writes ``date +%s.%N`` to *out_path* has run; return that time."""
        def started() -> bool:
            self.sample()
            return bool(self.node.read_file(out_path).strip())

        wait_until(started, timeout_s=timeout, interval_s=1, tolerate=(Exception,), desc=desc)
        return float(self.node.read_file(out_path).split()[0])

    def assert_started_after_k0s_left(self, job_id: int, started: float) -> None:
        up = [s.at for s in self.samples if s.k0s_up]
        assert up, (
            f"expected k0s to be running when sampling began, so that the hold is exercised; "
            f"samples (time, k0s up, states): {[(s.at, s.k0s_up, s.states) for s in self.samples]}"
        )
        early = [s for s in self.samples if s.k0s_up and s.states.get(job_id) == "R"]
        assert not early, f"expected job {job_id} not to run while k0s was up, saw {early}"
        # Samples are one second apart and each timestamp precedes its unit reading.
        assert started >= max(up), (
            f"expected job {job_id} to start only after k0s was gone, but it started at {started} "
            f"and k0s was seen up at {max(up)}"
        )


def _two_node_cluster_up(c, name: str) -> tuple[int, int, int]:
    """A two-node cluster job with its script released; ``(job id, control-plane index, worker index)``."""
    c.require_nodes(2)
    nodes = c.node_names[:2]
    job = _submit(c, name, nodelist=nodes, control_plane=1)
    _first_script_view(c, job, name)
    c.wait_k8s_job_phase(job, "ready", timeout=60)
    control_plane = c.k8s_job_show(job)["K8sControlPlane"]
    assert control_plane in nodes, f"expected the control plane to be one of {nodes}, got {control_plane!r}"
    control_index = nodes.index(control_plane)
    return job, control_index, 1 - control_index


def _lose_the_worker(c, name: str) -> tuple[int, int, int]:
    """Bring a two-node cluster up and kill the worker's agent; wait for the job to end and for the
    surviving node to be torn down. Returns ``(job id, survivor index, lost index)``."""
    job, survivor, lost = _two_node_cluster_up(c, name)
    had_slice = bool(c.k8s_job_slices(survivor, job))
    c.signal_agent(lost, "KILL")

    state = wait_job(c, job, timeout=NODE_LOSS_SECS)
    assert state in ("NF", "F"), (
        f"expected the job to end NODE_FAIL when its worker's agent died, got {state}:\n{c.debug_job(job)}"
    )
    c.wait_k8s_node_clean(survivor, job, timeout=TEARDOWN_SECS)
    if had_slice:
        wait_until(lambda: not c.k8s_job_slices(survivor, job), timeout_s=60, interval_s=3,
                   desc=f"the slice of job {job} gone from {c.node_names[survivor]}")
    return job, survivor, lost


def _assert_lost_node_is_held(c, job: int, lost: int) -> None:
    """k0s still runs on the node whose agent died, so the controller must keep the node out."""
    left = c.k8s_node_leftovers(lost, job)
    assert any("is active" in item for item in left), (
        f"expected k0s to still run on {c.node_names[lost]}, whose agent could not stop it, found {left}"
    )
    code, out = c.cli_with_exit(["spur", "node", "remove", c.node_names[lost]])
    assert code != 0 and f"belongs to the Kubernetes cluster of job {job}" in out and "--force" in out, (
        f"expected a plain removal of {c.node_names[lost]} to be refused while job {job}'s cluster "
        f"holds it, and the message to name --force, got exit {code}:\n{out}"
    )


# --- 1: verified identities -------------------------------------------------

ACCOUNT = "k8s-e2e"
PLAIN_USER = "nobody"


def _spare_account(c, taken: set[str]) -> str:
    """An account that exists on node 0 and is none of *taken*, to be the second Operator."""
    for name in ("daemon", "bin", "sys"):
        if name not in taken and c.nodes[0].exec_allow_fail(f"getent passwd {name}").strip():
            return name
    pytest.skip("no spare system account (daemon, bin, sys) to act as a second Operator")


@pytest.mark.k0s
class TestVerifiedIdentity:
    def test_only_a_verified_operator_or_administrator_may_submit_and_read_the_kubeconfig(
        self, k8s_job_auth_cluster
    ):
        """Under ``mode = "required"`` with the native plugin: a plain user's submit is refused, an
        Operator's runs, and the kubeconfig goes to its owner and an Administrator only."""
        c = k8s_job_auth_cluster
        owner = c.nodes[0].user
        if owner == "root":
            pytest.skip("SSH login is root, the Administrator here; need a distinct Operator account")
        other = _spare_account(c, {owner, "root", PLAIN_USER})
        admin = "root"
        node = c.node_names[0]
        name = "verified"

        def sacctmgr(*args):
            c.cli_as_user(admin, ["sacctmgr", "-i", *args], check=True)

        sacctmgr("add", "account", f"name={ACCOUNT}")
        for user in (owner, other):
            sacctmgr("add", "user", f"name={user}", f"account={ACCOUNT}", "adminlevel=Operator")
        sacctmgr("add", "user", f"name={PLAIN_USER}", f"account={ACCOUNT}")

        # The controller reads the Operator level from accounting on a refresh interval, and refuses
        # until it has: retry until the grant is visible, then every later refusal is a real one.
        job = wait_until(lambda: c.k8s_job_submit(name, nodelist=[node], run_as=owner),
                         timeout_s=90, interval_s=3, tolerate=(AssertionError,),
                         desc=f"the Operator {owner} is admitted once accounting is read")

        code, out = c.cli_as_user_with_exit(
            PLAIN_USER,
            ["sbatch", "--k8s", "--k8s-name", "plain", "-N", "1", "--exclusive", "-t", "5", "--wrap", "sleep 1"],
            close_stdin=True,
        )
        assert code != 0 and ROLE_REFUSAL in out, (
            f"expected the plain user {PLAIN_USER} to be refused a cluster job, got exit {code}:\n{out}"
        )
        rows = [row for row in c.squeue_all().splitlines()[1:] if row.strip()]
        assert len(rows) == 1, f"expected only the Operator's job to be queued, got:\n{rows}"

        c.wait_k8s_job_phase(job, "ready", timeout=BRING_UP_SECS)
        for who in (owner, admin):
            code, size, err, path = _fetch_served_kubeconfig(c, str(job), f"granted-{who}", who)
            try:
                assert code == 0 and size > 0, (
                    f"expected {who} to be served the kubeconfig (the owner, or an Administrator), "
                    f"got exit {code}, {size} bytes:\n{err}"
                )
                _assert_all_ready(_wait_api(c, path, expect_rows=1), 1, "")
            finally:
                _drop(c, path)

        for who in (other, PLAIN_USER):
            for ref in (str(job), name):
                code, size, err, path = _fetch_kubeconfig(c, ref, f"refused-{who}-{ref}", who)
                try:
                    assert code != 0 and size == 0 and "owner" in err, (
                        f"expected {who} to be refused the kubeconfig by {ref!r}: it is for the job's "
                        f"owner or an Administrator; got exit {code}, {size} bytes:\n{err}"
                    )
                finally:
                    _drop(c, path)

        assert _end_job(c, job, [0]) == "CA"


# --- 2: node loss and a dead agent ------------------------------------------


@pytest.mark.k0s
class TestNodeLoss:
    def test_losing_the_worker_ends_the_job_and_the_node_returns_after_teardown(
        self, k8s_job_node_loss_cluster
    ):
        """The job ends, the survivor is torn down, and the lost node stays held until its agent is
        back and k0s on it is confirmed stopped."""
        c = k8s_job_node_loss_cluster
        job, _, lost = _lose_the_worker(c, "loss-a")
        lost_name = c.node_names[lost]
        _assert_lost_node_is_held(c, job, lost)

        probe_out = f"{c.remote_dir}/loss-probe.out"
        probe = parse_job_id(c.sbatch(["-J", "loss-probe", "-N", "1", "-w", lost_name, "-t", "2",
                                       "-o", probe_out, "--wrap", "date +%s.%N"]))
        assert probe is not None, "the probe job pinned to the lost node was not accepted"
        watch = _Watch(c, lost, [probe])
        watch.sample()
        _restart_agent_and_wait(c, lost)
        started = watch.until_started(probe_out, f"the job pinned to {lost_name} starts")
        watch.assert_started_after_k0s_left(probe, started)

        assert wait_job(c, probe, timeout=TEARDOWN_SECS) == "CD"
        c.wait_k8s_node_clean(lost, job, timeout=TEARDOWN_SECS)

    def test_node_with_a_dead_agent_is_released_only_by_a_forced_removal(self, k8s_job_node_loss_cluster):
        """With the agent gone for good, ``spur node remove`` is refused and names ``--force``;
        ``--force`` drops the node and then the job's cluster record."""
        c = k8s_job_node_loss_cluster
        job, _, lost = _lose_the_worker(c, "loss-b")
        lost_name = c.node_names[lost]
        _assert_lost_node_is_held(c, job, lost)

        status = c.cli(["spur", "k8s", "status", str(job)])
        assert lost_name in _status_nodes(status), (
            f"expected `spur k8s status {job}` to list the held node {lost_name}, got:\n{status}"
        )

        code, out = c.cli_with_exit(["spur", "node", "remove", "--force", lost_name,
                                     "--reason", "agent lost"])
        assert code == 0, f"expected `spur node remove --force {lost_name}` to succeed, got exit {code}:\n{out}"
        wait_node_gone(c, lost_name, timeout=60)

        def record_dropped():
            code, out = c.cli_with_exit(["spur", "k8s", "status", str(job)])
            return code != 0 and "is not up" in out

        wait_until(record_dropped, timeout_s=TEARDOWN_SECS, interval_s=3, tolerate=(Exception,),
                   desc=f"the cluster record of job {job} dropped once no node holds it")

        # Spur never confirmed the stop, so k0s still runs there: an administrator resets it by hand.
        code, out = c.k0s_reset_by_hand(lost)
        assert code == 0, f"expected `k0s reset` on {lost_name} to succeed (exit {code}):\n{out}"
        running = [item for item in c.k8s_node_leftovers(lost, job) if item.startswith("unit ")]
        assert not running, f"expected no k0s unit running on {lost_name} after the reset, found {running}"

        # The killed agent left the job's supervisor state on this host. A returning agent lets the
        # controller reclaim it, and a job that runs there proves later tests get a healthy node.
        _restart_agent_and_wait(c, lost)
        wait_node_state(c, lost_name, ("idle",), timeout=120)
        probe = parse_job_id(c.sbatch(["-J", "rejoin-probe", "-N", "1", "-w", lost_name, "-t", "2",
                                       "-o", f"{c.remote_dir}/rejoin-probe.out", "--wrap", "true"]))
        assert probe is not None, f"the probe job pinned to {lost_name} was not accepted"
        assert wait_job(c, probe, timeout=TEARDOWN_SECS) == "CD", (
            f"expected a job on the rejoined node {lost_name} to complete:\n{c.debug_job(probe)}"
        )


# --- 3: preemption ----------------------------------------------------------

VICTIM_QOS = "k8s-victim"
HUNTER_QOS = "k8s-hunter"


def _start_victim(c) -> int:
    """A one-node cluster job in a preemptible QOS, ready. The QOS pair is created first so the
    controller's cache has read it by the time the cluster is up."""
    c.sacctmgr(["add", "qos", f"name={VICTIM_QOS}", "priority=100"])
    c.sacctmgr(["add", "qos", f"name={HUNTER_QOS}", "priority=10000", f"preempt={VICTIM_QOS}"])
    victim = wait_until(
        lambda: c.k8s_job_submit("victim", nodelist=[c.node_names[0]], extra=("-q", VICTIM_QOS)),
        timeout_s=60, interval_s=2, tolerate=(AssertionError,), desc=f"QOS {VICTIM_QOS} known")
    c.wait_k8s_job_phase(victim, "ready", timeout=BRING_UP_SECS)
    return victim


def _submit_preemptor(c) -> tuple[int, str]:
    """A job in the QOS that outranks the victim's, pinned to its node; it records when it starts."""
    out_path = f"{c.remote_dir}/preemptor.out"
    out = retry_until_qos_ready(lambda: c.sbatch([
        "-J", "preemptor", "-N", "1", "--exclusive", "-w", c.node_names[0], "-q", HUNTER_QOS,
        "-t", "2", "-o", out_path, "--wrap", "date +%s.%N; sleep 3"]))
    preemptor = parse_job_id(out)
    assert preemptor is not None, f"the preemptor was not accepted:\n{out}"
    return preemptor, out_path


@pytest.mark.k0s
class TestPreemption:
    @pytest.mark.parametrize("k8s_job_preempt_cluster", ["cancel", "requeue"], indirect=True)
    def test_preempted_cluster_job_ends_and_the_preemptor_starts_after_teardown(
        self, k8s_job_preempt_cluster
    ):
        """In cancel mode, and in requeue mode where a cluster job is cancelled instead, the job
        ends CANCELLED and is never requeued; the preemptor runs only once k0s is gone."""
        c = k8s_job_preempt_cluster
        victim = _start_victim(c)
        preemptor, out_path = _submit_preemptor(c)
        try:
            watch = _Watch(c, 0, [victim, preemptor])
            started = watch.until_started(out_path, "the preemptor starts")
            watch.assert_started_after_k0s_left(preemptor, started)

            seen = {s.states[victim] for s in watch.samples}
            assert not seen & {"PD", "S", "RQ"}, (
                f"expected the preempted cluster job never to be requeued or suspended, saw states {seen}"
            )
            assert wait_job(c, victim, timeout=60) == "CA"
            show = c.k8s_job_show(victim)
            assert show["JobState"] == "CANCELLED", f"expected the victim CANCELLED:\n{show['raw']}"

            assert wait_job(c, preemptor, timeout=120) == "CD"
            assert job_state(c.squeue_all(), victim) == "CA", "expected the cancelled victim not to come back"
            c.wait_k8s_node_clean(0, victim, timeout=TEARDOWN_SECS)
        finally:
            c.cli_allow_fail(["scancel", str(preemptor)])

    @pytest.mark.parametrize("k8s_job_preempt_cluster", ["suspend"], indirect=True)
    def test_suspend_mode_does_not_preempt_a_cluster_job(self, k8s_job_preempt_cluster):
        """Suspend-mode preemption skips a cluster job: it keeps running and the preemptor waits."""
        c = k8s_job_preempt_cluster
        victim = _start_victim(c)
        pid = c.k0s_unit_pid(0)
        preemptor, _ = _submit_preemptor(c)
        try:
            watch = _Watch(c, 0, [victim, preemptor])
            watch.sample_for(GUARD_SECS)

            assert len(watch.samples) >= GUARD_SECS // 2, f"expected samples across {GUARD_SECS} s"
            bad = [s for s in watch.samples
                   if s.states[victim] != "R" or s.states[preemptor] != "PD" or not s.k0s_up]
            assert not bad, f"expected the victim running with k0s up and the preemptor pending, saw {bad}"
            assert c.k0s_unit_pid(0) == pid, "expected the same k0s process"
            show = c.k8s_job_show(victim)
            assert show["JobState"] == "RUNNING" and show["K8sPhase"] == "ready", show["raw"]
        finally:
            c.cli_allow_fail(["scancel", str(preemptor)])


# --- 4: spurd restart -------------------------------------------------------

POD_HOLD_TAIL = f"""
kc run restart-pod --image={BUSYBOX_IMAGE} --image-pull-policy=IfNotPresent --restart=Never -- sleep 3600 2>&1
kc wait --for=condition=Ready pod/restart-pod --timeout=240s 2>&1
echo "POD_PHASE=$(kc get pod restart-pod -o jsonpath='{{.status.phase}}' 2>&1)"
echo "POD_UID=$(kc get pod restart-pod -o jsonpath='{{.metadata.uid}}' 2>&1)"
echo "POD_WAITING=$(kc get pod restart-pod -o jsonpath='{{.status.containerStatuses[0].state.waiting.reason}}' 2>&1)"
echo "SCRIPT_DONE"
sleep 900
"""


@pytest.mark.k0s
class TestAgentRestart:
    def test_restarting_spurd_leaves_the_cluster_and_its_pod_untouched(self, k8s_job_cluster):
        """A node holding the script has a supervisor, so the agent keeps its registration across a
        restart; k0s, a pod started before it, and the job's teardown are unaffected."""
        c = k8s_job_cluster
        node_name = c.node_names[0]
        name = "agent-restart"
        job = _submit(c, name, nodelist=[node_name], tail=POD_HOLD_TAIL)
        out = c.wait_k8s_job_output(job, name, "SCRIPT_DONE", timeout=BRING_UP_SECS + 300)
        assert "SCRIPT_DONE" in out, f"expected the script to create its pod, got:\n{out!r}\n{c.debug_job(job)}"
        values = key_values(out)
        if values.get("POD_PHASE") != "Running" and values.get("POD_WAITING") in IMAGE_PULL_FAILURES:
            pytest.skip(f"the node cannot pull {BUSYBOX_IMAGE}")
        assert values.get("POD_PHASE") == "Running", f"expected the pod to run before the restart:\n{out}"
        pod_uid = values["POD_UID"]
        c.wait_k8s_job_phase(job, "ready", timeout=60)
        pid = c.k0s_unit_pid(0)
        assert pid not in ("", "0"), f"expected k0s running on {node_name}"

        _restart_agent_and_wait(c, 0)

        def still_ready():
            show = c.k8s_job_show(job)
            return show if show["JobState"] == "RUNNING" and show["K8sPhase"] == "ready" else None

        wait_until(still_ready, timeout_s=120, interval_s=3, tolerate=(Exception,),
                   desc=f"job {job} RUNNING and ready after the agent restart")
        assert c.k0s_unit_pid(0) == pid, f"expected the same k0s process (PID {pid}), now {c.k0s_unit_pid(0)}"
        status = c.cli(["spur", "k8s", "status", str(job)])
        assert "phase: ready" in status and c.k8s_active_controllers(status) == [node_name], (
            f"expected `spur k8s status {job}` to still show a ready cluster, got:\n{status}"
        )
        assert _script_runs(c, name) == {node_name: 1}, "expected the script not to run again"

        code, size, err, path = _fetch_served_kubeconfig(c, str(job), "agent-restart", "root")
        try:
            assert code == 0 and size > 0, f"expected the kubeconfig to be served (exit {code}):\n{err}"
            _wait_api(c, path, expect_rows=1)
            code, pod = c.k8s_job_kubectl(
                path, "get pod restart-pod -o jsonpath='{.metadata.uid} {.status.phase} "
                      "{.status.containerStatuses[0].restartCount}'")
            assert code == 0 and pod.strip() == f"{pod_uid} Running 0", (
                f"expected the same pod ({pod_uid}), Running with no container restart, got exit {code}: {pod!r}"
            )
        finally:
            _drop(c, path)

        assert _end_job(c, job, [0]) == "CA"


# --- 5: salloc --k8s --------------------------------------------------------


@pytest.mark.k0s
class TestSallocCluster:
    def test_allocation_holds_a_cluster_that_exiting_the_shell_tears_down(self, k8s_job_cluster):
        """``salloc --k8s`` runs the cluster for the shell's lifetime, gives the shell no cluster
        environment, and the kubeconfig comes from ``spur k8s kubeconfig``. Runs as the SSH user, the
        job's owner, since an unverified caller may cancel only its own cluster job."""
        c = k8s_job_cluster
        owner = c.nodes[0].user
        node_name = c.node_names[0]
        name = "salloc-k8s"
        release = f"{c.remote_dir}/{name}.release"
        shell = (
            'case "${KUBECONFIG-}" in /run/spur/k8s/*) echo "K8S_ENV=present" ;; *) echo "K8S_ENV=absent" ;; esac\n'
            'echo "NAME_IN_ENV=${SPUR_K8S_NAME-unset}"\n'
            f"for _ in $(seq 1 {BRING_UP_SECS + 180}); do\n"
            f'  if [ -e "{release}" ]; then break; fi\n'
            "  sleep 1\n"
            "done\n"
        )
        args = ["-N", "1", "--exclusive", "-t", "20", "-w", node_name, "-J", name,
                "--k8s", "--k8s-name", name]
        result: dict[str, object] = {}

        def run():
            result["code"], result["out"] = c.salloc_run(shell, salloc_args=args)

        thread = threading.Thread(target=run)
        thread.start()
        job = None
        try:
            job = wait_until(lambda: (ids := c.running_job_ids_by_name(name)) and ids[0],
                             timeout_s=120, interval_s=2, tolerate=(Exception,),
                             desc="the salloc allocation reaches RUNNING")
            show = c.wait_k8s_job_phase(job, "ready", timeout=BRING_UP_SECS)
            assert show["JobState"] == "RUNNING" and show["K8sCluster"] == name, show["raw"]
            status = c.cli(["spur", "k8s", "status", name])
            assert "phase: ready" in status and c.k8s_active_controllers(status) == [node_name], (
                f"expected `spur k8s status {name}` to show a ready cluster, got:\n{status}"
            )

            code, size, err, path = _fetch_served_kubeconfig(c, name, "salloc", owner)
            try:
                assert code == 0 and size > 0, (
                    f"expected the owner to fetch the allocation's kubeconfig (exit {code}):\n{err}"
                )
                rows = _wait_api(c, path, expect_rows=1)
                _assert_all_ready(rows, 1, "")
                assert _is_host(c, rows[0][0], 0), (
                    f"expected the Kubernetes node to be this host, got {rows}"
                )
            finally:
                _drop(c, path)
        finally:
            c.nodes[0].exec_allow_fail(f"touch '{release}'")
            thread.join(timeout=TEARDOWN_SECS)
            if job is not None and thread.is_alive():
                c.cli_as_user(owner, ["scancel", str(job)])

        assert not thread.is_alive(), "expected salloc to return once its shell exited"
        assert result.get("code") == 0, result.get("out")
        output = str(result["out"])
        assert "K8S_ENV=absent" in output and "NAME_IN_ENV=unset" in output, (
            f"expected the interactive shell to get no cluster environment, got:\n{output}"
        )
        # salloc cancels the allocation when its shell exits.
        assert wait_job(c, job, timeout=TEARDOWN_SECS) in ("CA", "CD")
        c.wait_k8s_node_clean(0, job, timeout=TEARDOWN_SECS)
        c.wait_node_schedulable(node_name)
