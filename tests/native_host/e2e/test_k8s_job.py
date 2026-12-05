# Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
# SPDX-License-Identifier: Apache-2.0

"""E2E: a Kubernetes (k0s) cluster as a job (``sbatch --k8s --k8s-name NAME --exclusive``).

Spur brings up k0s on exactly the job's nodes, holds the job's script until every node has
joined, and tears the cluster down when the job ends. See
``docs/user-guide/kubernetes-clusters.rst``.

Conventions of this file:

- The harness runs ``auth = none``. With no verified identities only root may own a cluster
  job, so cluster jobs are submitted as root (``allow_root_jobs`` is on) and the ssh user is the
  "other, unprivileged" account. ``[cluster] allow_admin_kubeconfig`` is on, otherwise the
  owner could not fetch the job's kubeconfig over RPC.
- Spur node names come from the harness (``cluster.node_names``); the Kubernetes node name can
  differ (an FQDN), so a test reads the OS hostname where it compares against ``kubectl``.
- ``K8sPhase=ready`` only means the k0s units are active, and it lags the cluster by up to the
  controller's 30 s reconcile tick, so the script can run while it still reads ``provisioning``.
  Tests wait for the phase instead of reading it once. The script gate is what waits for
  nodes Ready, so tests read ``kubectl get nodes`` from the script's own first lines.
- In a multi-node cluster the control-plane node runs no pods and is not in
  ``kubectl get nodes``.
- Fixtures end every submitted cluster job, the admin cluster, and force a k0s reset on every
  node afterwards, so a failed test cannot leave k0s on a shared node (see conftest).

Needs rootful spurd (sudo), k0s on the nodes or the internet to fetch it, and the internet for
workload images. 1 node runs most scenarios; those marked in the test docstrings need 2.
``test_cluster_job_beside_a_previous_release_admin_cluster`` is off unless
``SPUR_TEST_BASELINE_BINARIES_DIR`` points at a previous release's binaries.
"""

from __future__ import annotations

import re
import time

import pytest

from cluster import (
    K8S_JOB_RUN_DIR,
    expand_cpulist,
    key_values,
    wait_job,
    wait_job_state,
    wait_until,
)
from test_upgrade_k0s import (
    BUSYBOX_IMAGE,
    _get_baseline_binaries_dir,
    _get_upgrade_binaries_dir,
    _restart_agent_and_wait,
    _swap_binaries,
)

# A job's script is released once k0s is up: allow the provisioning timeout the fixture sets
# (300 s) plus the 30 s reconcile tick, so a job that failed to start shows its reason first.
BRING_UP_SECS = 420
# A job ends and the cluster is torn down: stop, reset, then the role is cleared on a later tick.
TEARDOWN_SECS = 240
# A cluster that cannot start fails at the fixture's 60 s provisioning timeout, found on the
# controller's 30 s tick; the margin covers a slow tick and the job's teardown.
K8S_FAIL_WAIT_SECS = 300

IMAGE_PULL_FAILURES = ("ErrImagePull", "ImagePullBackOff", "ErrImageNeverPull")

# The first lines of a cluster job's script. The values are what the job's environment held and
# what the cluster looked like at the moment the gate released the script.
PROBE_HEAD = """#!/bin/bash
K0S="$(command -v k0s || echo /usr/local/bin/k0s)"
kc() { if command -v kubectl >/dev/null 2>&1; then kubectl "$@"; else "$K0S" kubectl "$@"; fi; }
echo "KUBECONFIG=$KUBECONFIG"
echo "SPUR_K8S_NAME=$SPUR_K8S_NAME"
echo "SPUR_K8S_API=$SPUR_K8S_API"
echo "KUBECONFIG_STAT=$(stat -c '%a %U' "$KUBECONFIG" 2>&1)"
echo "SCRIPT_HOST=$(hostname)"
echo "NODES_BEGIN"
kc get nodes --no-headers 2>&1
echo "NODES_END"
hostname >> "@RUNS@"
"""

POD_TAIL = f"""
kc create configmap job-cm --from-literal=k=v 2>&1
echo "CONFIGMAP_RC=$?"
kc run job-pod --image={BUSYBOX_IMAGE} --image-pull-policy=IfNotPresent --restart=Never -- sleep 60 2>&1
kc wait --for=condition=Ready pod/job-pod --timeout=240s 2>&1
echo "POD_PHASE=$(kc get pod job-pod -o jsonpath='{{.status.phase}}' 2>&1)"
echo "POD_NODE=$(kc get pod job-pod -o jsonpath='{{.spec.nodeName}}' 2>&1)"
echo "POD_WAITING=$(kc get pod job-pod -o jsonpath='{{.status.containerStatuses[0].state.waiting.reason}}' 2>&1)"
echo "SCRIPT_DONE"
"""

HOLD_TAIL = 'echo "SCRIPT_DONE"\nsleep 900\n'
EXIT_TAIL = 'echo "SCRIPT_DONE"\n'


# --- helpers ----------------------------------------------------------------


MIB = 1024 * 1024
WORKER_OVERHEAD_BYTES = 512 * MIB
KUBELET_EVICTION_MARGIN_BYTES = 100 * MIB


def _submit(c, name, *, nodelist, tail=HOLD_TAIL, script=True, **kwargs) -> int:
    """Submit a cluster job pinned to *nodelist*. With *script* its first lines are
    :data:`PROBE_HEAD`, then *tail*; with ``script=False`` it holds the cluster up."""
    path = None
    if script:
        body = PROBE_HEAD.replace("@RUNS@", _runs_path(c, name)) + tail
        path = c.write_file(f"{name}.sh", body)
    return c.k8s_job_submit(name, nodes=len(nodelist), nodelist=nodelist, script=path, **kwargs)


def _runs_path(c, name) -> str:
    return f"{c.remote_dir}/{name}.runs"


def _script_runs(c, name) -> dict[str, int]:
    """How many times the job's script ran, by node name. It appends its host to a file."""
    runs = {}
    for index, node in enumerate(c.nodes):
        lines = [x for x in node.read_file(_runs_path(c, name)).splitlines() if x.strip()]
        if lines:
            runs[c.node_names[index]] = len(lines)
    return runs


def _script_nodes(output: str) -> list[tuple[str, str]]:
    """``(name, status)`` of each row the script's first ``kubectl get nodes`` printed."""
    rows = []
    inside = False
    for line in output.splitlines():
        if line.strip() == "NODES_BEGIN":
            inside = True
        elif line.strip() == "NODES_END":
            break
        elif inside and line.split():
            fields = line.split()
            rows.append((fields[0], fields[1] if len(fields) > 1 else ""))
    return rows


def _status_nodes(status: str) -> set[str]:
    """The node names in the rows of ``spur k8s status`` output."""
    return {line.split()[0] for line in status.splitlines() if line[:1].isspace() and line.split()}


def _os_hostname(c, index: int) -> str:
    return c.nodes[index].exec("hostname").strip()


def _is_host(c, k8s_node_name: str, index: int) -> bool:
    """Whether a Kubernetes node name is the OS host *index*. The Spur node name can differ from
    both, and Kubernetes may use the FQDN, so only the first label is compared."""
    return k8s_node_name.split(".")[0].lower() == _os_hostname(c, index).split(".")[0].lower()


def _end_job(c, job_id: int, node_indices: list[int]) -> str:
    """Cancel a cluster job, wait for it to end and for k0s to leave its nodes."""
    c.k8s_job_cancel(job_id)
    state = wait_job(c, job_id, timeout=TEARDOWN_SECS)
    for index in node_indices:
        c.wait_k8s_node_clean(index, job_id, timeout=TEARDOWN_SECS)
    return state


def _assert_nodes_clean(c, node_indices, job_id=None) -> None:
    for index in node_indices:
        left = c.k8s_node_leftovers(index, job_id)
        assert not left, f"expected no k0s left on {c.node_names[index]}, found {left}"


def _fetch_kubeconfig(c, ref: str, tag: str, run_as: str) -> tuple[int, int, str, str]:
    """Fetch a job's kubeconfig to a private file on node 0; ``(rc, size, stderr, path)``."""
    directory = f"{c.remote_dir}/k8s"
    c.nodes[0].exec(f"mkdir -p '{directory}'")
    path = f"{directory}/{tag}.kubeconfig"
    code, size, err = c.k8s_job_kubeconfig_to_file(ref, path, run_as=run_as)
    return code, size, err, path


def _fetch_served_kubeconfig(c, ref: str, tag: str, run_as: str) -> tuple[int, int, str, str]:
    """Like :func:`_fetch_kubeconfig`, for a fetch that must succeed: the controller can answer
    "unavailable" while the control plane comes up, so it retries; the last attempt is returned."""
    attempts = []

    def attempt() -> bool:
        attempts.append(_fetch_kubeconfig(c, ref, tag, run_as))
        return attempts[-1][0] == 0 and attempts[-1][1] > 0

    try:
        wait_until(attempt, timeout_s=90, interval_s=3, desc=f"the kubeconfig of {ref!r} is served")
    except TimeoutError:
        pass
    return attempts[-1]


def _drop(c, path: str) -> None:
    c.nodes[0].exec_allow_fail(f"rm -f '{path}'")


def _kubectl_nodes(c, path: str) -> list[tuple[str, str]]:
    code, out = c.k8s_job_kubectl(path, "get nodes --no-headers")
    assert code == 0, f"kubectl get nodes with the fetched kubeconfig failed (exit {code}):\n{out}"
    return [(f[0], f[1]) for f in (line.split() for line in out.splitlines()) if len(f) > 1]


def _wait_api(c, path: str, *, expect_rows: int) -> list[tuple[str, str]]:
    """Wait until the cluster's API answers ``kubectl get nodes`` with *expect_rows* Ready rows."""
    def rows():
        code, out = c.k8s_job_kubectl(path, "get nodes --no-headers")
        got = [(f[0], f[1]) for f in (line.split() for line in out.splitlines()) if len(f) > 1]
        return got if code == 0 and len(got) == expect_rows and all(s == "Ready" for _, s in got) else None

    return wait_until(rows, timeout_s=180, interval_s=3, desc="the job's API answers, node Ready",
                      tolerate=(Exception,))


def _first_script_view(c, job_id, name, *, timeout=BRING_UP_SECS) -> tuple[str, dict[str, str]]:
    out = c.wait_k8s_job_output(job_id, name, "NODES_END", timeout=timeout)
    assert "NODES_END" in out, (
        f"expected the script of job {job_id} to run once the cluster was up, got:\n{out!r}\n"
        f"{c.debug_job(job_id)}"
    )
    return out, key_values(out)


def _assert_probe_environment(c, job_id, name, out, values) -> None:
    assert values.get("KUBECONFIG") == f"{K8S_JOB_RUN_DIR}/{job_id}/kubeconfig", (
        f"expected KUBECONFIG={K8S_JOB_RUN_DIR}/{job_id}/kubeconfig in the script, got {values.get('KUBECONFIG')!r}"
    )
    assert values.get("SPUR_K8S_NAME") == name, f"expected SPUR_K8S_NAME={name}, output:\n{out}"
    api = values.get("SPUR_K8S_API", "")
    assert re.fullmatch(r"https://\S+:6443", api), f"expected SPUR_K8S_API like https://<host>:6443, got {api!r}"
    assert values.get("KUBECONFIG_STAT") == "600 root", (
        f"expected the kubeconfig to be mode 600 owned by the job's user (root), got "
        f"{values.get('KUBECONFIG_STAT')!r}"
    )


def _assert_all_ready(rows, expect: int, out: str) -> None:
    assert len(rows) == expect and all(status == "Ready" for _, status in rows), (
        f"expected {expect} node(s), all Ready, in the script's first `kubectl get nodes` "
        f"(the script is held until every node has joined), got {rows}\noutput:\n{out}"
    )


# --- scenario 1: refusals ---------------------------------------------------


# (case, sbatch arguments, text the refusal must contain). One deployment checks them all.
SUBMIT_REFUSALS = [
    ("not-exclusive",
     ["--k8s", "--k8s-name", "refuse-a", "-N", "1", "-t", "5", "--wrap", "sleep 1"],
     "add --exclusive"),
    ("requeue",
     ["--k8s", "--k8s-name", "refuse-b", "-N", "1", "--exclusive", "--requeue", "-t", "5",
      "--wrap", "sleep 1"],
     "cannot be requeued"),
    ("no-name",
     ["--k8s", "-N", "1", "--exclusive", "-t", "5", "--wrap", "sleep 1"],
     "--k8s requires --k8s-name"),
    ("digits-only-name",
     ["--k8s", "--k8s-name", "12345", "-N", "1", "--exclusive", "-t", "5", "--wrap", "sleep 1"],
     "only digits"),
    ("more-control-planes-than-nodes",
     ["--k8s", "--k8s-name", "refuse-c", "--k8s-control-plane", "3", "-N", "1", "--exclusive",
      "-t", "5", "--wrap", "sleep 1"],
     "exceeds"),
]


@pytest.mark.k0s
class TestSubmitRefusals:
    """A refused cluster job never reaches a node. Independent of the agent, so the invalid
    requests run with spurd as root and as a regular user."""

    def test_invalid_request_is_refused_at_submit(self, k8s_job_cluster_by_agent):
        c = k8s_job_cluster_by_agent
        problems = []
        for case, args, message in SUBMIT_REFUSALS:
            code, out = c.cli_as_user_with_exit("root", ["sbatch"] + args, close_stdin=True)
            if code == 0 or message not in out:
                problems.append(
                    f"{case}: expected sbatch {' '.join(args)} to be refused with {message!r}, "
                    f"got exit {code}:\n{out}"
                )
        assert not problems, "\n".join(problems)
        queue = c.squeue_all().splitlines()[1:]
        assert not [row for row in queue if row.strip()], f"a refused submit left a job queued:\n{queue}"
        _assert_nodes_clean(c, range(len(c.nodes)))

    def test_plain_user_is_refused(self, k8s_job_cluster):
        """Without verified identities only root (or an accounting operator) may own a cluster
        job, so the unprivileged ssh user is refused even with a correct request."""
        c = k8s_job_cluster
        user = c.nodes[0].user
        if user == "root":
            pytest.skip("SSH login is root; there is no unprivileged account to submit as")
        args = ["sbatch", "--k8s", "--k8s-name", "plain-user", "-N", "1", "--exclusive", "-t", "5",
                "--wrap", "sleep 1"]
        code, out = c.cli_as_user_with_exit(user, args, close_stdin=True)
        assert code != 0 and "limited to Spur Operators and Administrators" in out, (
            f"expected {user} to be refused a cluster job (Operators and Administrators only), "
            f"got exit {code}:\n{out}"
        )
        _assert_nodes_clean(c, range(len(c.nodes)))

    def test_duplicate_name_is_refused_until_the_first_job_ends(self, k8s_job_cluster):
        c = k8s_job_cluster
        node = c.node_names[0]
        first = c.k8s_job_submit("dup", nodelist=[node])
        args = ["sbatch", "--k8s", "--k8s-name", "dup", "-N", "1", "--exclusive", "-t", "5",
                "--wrap", "sleep 1"]
        code, out = c.cli_as_user_with_exit("root", args, close_stdin=True)
        assert code != 0 and f"already used by job {first}" in out, (
            f"expected the name of the live job {first} to be refused, got exit {code}:\n{out}"
        )

        state = _end_job(c, first, [0])
        assert state == "CA", f"expected job {first} CANCELLED, got {state}"
        second = c.k8s_job_submit("dup", nodelist=[node])
        assert second != first
        assert _end_job(c, second, [0]) == "CA"


# --- scenario 2: single node, script, kubeconfig ----------------------------


@pytest.mark.k0s
class TestSingleNodeClusterJob:
    def test_script_sees_a_ready_cluster_and_the_owner_can_use_it(self, k8s_job_cluster):
        c = k8s_job_cluster
        node = c.node_names[0]
        job = _submit(c, "smoke", nodelist=[node])
        out, values = _first_script_view(c, job, "smoke")

        _assert_probe_environment(c, job, "smoke", out, values)
        _assert_all_ready(_script_nodes(out), 1, out)
        assert _is_host(c, _script_nodes(out)[0][0], 0), (
            f"expected the Kubernetes node to be this host ({_os_hostname(c, 0)}), got {_script_nodes(out)}"
        )

        show = c.wait_k8s_job_phase(job, "ready", timeout=60)
        assert show["JobState"] == "RUNNING" and show["K8sCluster"] == "smoke", show["raw"]
        assert show["K8sApi"] == values["SPUR_K8S_API"], (
            f"expected scontrol K8sApi to equal the script's SPUR_K8S_API, got {show['K8sApi']} "
            f"vs {values['SPUR_K8S_API']}"
        )

        for ref in (str(job), "smoke"):
            status = c.cli(["spur", "k8s", "status", ref])
            assert "phase: ready" in status and c.k8s_active_controllers(status) == [node], (
                f"expected `spur k8s status {ref}` to show a ready cluster with {node} active, got:\n{status}"
            )

        for ref in (str(job), "smoke"):
            code, size, err, path = _fetch_served_kubeconfig(c, ref, f"owner-{ref}", "root")
            try:
                assert code == 0 and size > 0, (
                    f"expected the owner to fetch the kubeconfig by {ref!r}, got exit {code}, {size} bytes:\n{err}"
                )
                _assert_all_ready(_wait_api(c, path, expect_rows=1), 1, "")
            finally:
                _drop(c, path)

        assert _end_job(c, job, [0]) == "CA"

    def test_kubeconfig_is_refused_to_another_user(self, k8s_job_cluster):
        c = k8s_job_cluster
        other = c.nodes[0].user
        if other == "root":
            pytest.skip("SSH login is root; there is no unprivileged account to refuse")
        job = c.k8s_job_submit("kc-refuse", nodelist=[c.node_names[0]])
        c.wait_k8s_job_phase(job, "ready", timeout=BRING_UP_SECS)

        for ref in (str(job), "kc-refuse"):
            code, size, err, path = _fetch_kubeconfig(c, ref, f"other-{ref}", other)
            try:
                assert code != 0 and size == 0 and "owner" in err, (
                    f"expected {other} to be refused the kubeconfig of root's cluster by {ref!r} "
                    f"(available to the job's owner or a cluster admin), got exit {code}, {size} bytes:\n{err}"
                )
            finally:
                _drop(c, path)
        assert _end_job(c, job, [0]) == "CA"


# --- scenario 3: teardown by scancel ----------------------------------------


@pytest.mark.k0s
class TestTeardownByScancel:
    def test_node_is_held_until_k0s_is_gone(self, k8s_job_cluster):
        c = k8s_job_cluster
        node, node_name = c.nodes[0], c.node_names[0]
        job = c.k8s_job_submit("tear", nodelist=[node_name])
        c.wait_k8s_job_phase(job, "ready", timeout=BRING_UP_SECS)
        up = c.k8s_node_leftovers(0, job)
        assert any("k0scontroller" in x for x in up), f"expected k0s running before the cancel, found {up}"

        c.k8s_job_cancel(job)
        probe_out = f"{c.remote_dir}/tear-probe.out"
        probe = c.sbatch(["-N", "1", "-w", node_name, "-t", "2", "-o", probe_out, "--wrap", "date +%s.%N"])
        assert probe.strip().startswith("Submitted"), probe

        samples: list[tuple[float, bool]] = []

        def probe_started() -> bool:
            # One command reads the node's clock and the units, so both come from the same clock.
            words = node.exec_allow_fail("date +%s.%N; systemctl is-active k0scontroller k0sworker 2>&1").split()
            samples.append((float(words[0]), any(w in ("active", "activating", "deactivating") for w in words[1:])))
            return bool(node.read_file(probe_out).strip())

        wait_until(probe_started, timeout_s=TEARDOWN_SECS, interval_s=1,
                   desc=f"the ordinary job pinned to {node_name} starts after the cancel")
        started = float(node.read_file(probe_out).split()[0])
        active_at = [t for t, active in samples if active]
        assert active_at, (
            f"expected k0s to still be running when sampling began after the cancel, so that the hold "
            f"is exercised; samples (time, active): {samples}"
        )
        # Samples are one second apart and each timestamp precedes its unit reading, so a job that
        # started before the last sample that saw k0s running started while the unit was up.
        assert started >= max(active_at), (
            f"expected the ordinary job to start only after k0s was gone, but it started at {started} "
            f"and k0s was seen running at {max(active_at)}; samples: {samples}"
        )
        assert wait_job(c, job, timeout=TEARDOWN_SECS) == "CA"
        _assert_nodes_clean(c, [0], job)


# --- scenario 4: time limit, no script --------------------------------------


@pytest.mark.k0s
class TestTeardownByTimeLimit:
    def test_cluster_stays_up_until_the_limit_then_the_node_returns(self, k8s_job_cluster):
        c = k8s_job_cluster
        node_name = c.node_names[0]
        # No script: sbatch reads none from the closed stdin and the job only holds the cluster.
        job = c.k8s_job_submit("limit", nodelist=[node_name], minutes=4)
        show = c.wait_k8s_job_phase(job, "ready", timeout=BRING_UP_SECS)
        assert show["JobState"] == "RUNNING", f"expected the job to hold the cluster up:\n{show['raw']}"

        code, size, err, path = _fetch_served_kubeconfig(c, str(job), "limit", "root")
        try:
            assert code == 0 and size > 0, f"expected to fetch the kubeconfig (exit {code}):\n{err}"
            _assert_all_ready(_wait_api(c, path, expect_rows=1), 1, "")
        finally:
            _drop(c, path)

        state = wait_job(c, job, timeout=420)
        assert state == "TO", f"expected a time-limit job to end TIMEOUT, got {state}:\n{c.debug_job(job)}"
        ended = c.k8s_job_show(job)
        assert ended["JobState"] == "TIMEOUT" and ended["Reason"] == "TimeLimit", ended["raw"]
        c.wait_k8s_node_clean(0, job, timeout=TEARDOWN_SECS)
        c.wait_node_schedulable(node_name)


# --- scenario 5: two clusters at once ---------------------------------------


@pytest.mark.k0s
class TestTwoClusterJobs:
    def test_clusters_are_separate_and_one_ends_without_touching_the_other(self, k8s_job_cluster):
        c = k8s_job_cluster
        c.require_nodes(2)
        names = ["alpha", "beta"]
        jobs = [_submit(c, n, nodelist=[c.node_names[i]]) for i, n in enumerate(names)]
        views = [_first_script_view(c, j, n) for j, n in zip(jobs, names)]

        apis = set()
        for index, (job, name, (out, values)) in enumerate(zip(jobs, names, views)):
            _assert_probe_environment(c, job, name, out, values)
            rows = _script_nodes(out)
            _assert_all_ready(rows, 1, out)
            assert _is_host(c, rows[0][0], index), (
                f"expected {name}'s cluster to list only its own node ({_os_hostname(c, index)}), got {rows}"
            )
            apis.add(values["SPUR_K8S_API"])
        assert len(apis) == 2, f"expected two different API addresses, got {apis}"
        assert views[0][1]["KUBECONFIG"] != views[1][1]["KUBECONFIG"]

        pid_b = c.k0s_unit_pid(1)
        assert pid_b not in ("", "0"), f"expected k0s running on {c.node_names[1]}"
        assert _end_job(c, jobs[0], [0]) == "CA"
        assert c.k0s_unit_pid(1) == pid_b, (
            f"expected cancelling {names[0]} to leave {names[1]}'s k0s untouched (main PID {pid_b}), "
            f"now {c.k0s_unit_pid(1)}"
        )
        code, size, err, path = _fetch_served_kubeconfig(c, names[1], "beta", "root")
        try:
            assert code == 0, f"expected {names[1]}'s kubeconfig to still be served (exit {code}):\n{err}"
            _assert_all_ready(_wait_api(c, path, expect_rows=1), 1, "")
        finally:
            _drop(c, path)
        assert _end_job(c, jobs[1], [1]) == "CA"


# --- scenario 6: one two-node cluster ---------------------------------------


@pytest.mark.k0s
class TestTwoNodeClusterJob:
    def test_script_runs_once_on_the_first_node_and_a_workload_runs_on_the_worker(self, k8s_job_cluster):
        c = k8s_job_cluster
        c.require_nodes(2)
        nodes = c.node_names[:2]
        job = _submit(c, "pair", nodelist=nodes, control_plane=1, tail=POD_TAIL + EXIT_TAIL)
        _first_script_view(c, job, "pair")
        # Read while the script still waits on its pod: the K8s fields read (null) once the job ends.
        show = c.k8s_job_show(job)
        out = c.wait_k8s_job_output(job, "pair", "SCRIPT_DONE", timeout=TEARDOWN_SECS)
        assert "SCRIPT_DONE" in out, f"expected the script to finish, got:\n{out!r}\n{c.debug_job(job)}"
        values = key_values(out)
        control_plane = show["K8sControlPlane"]
        assert control_plane in nodes, f"expected the control plane to be one of {nodes}:\n{show['raw']}"
        worker_index = 1 - nodes.index(control_plane)

        _assert_probe_environment(c, job, "pair", out, values)
        rows = _script_nodes(out)
        _assert_all_ready(rows, 1, out)
        assert _is_host(c, rows[0][0], worker_index), (
            f"expected only the worker ({_os_hostname(c, worker_index)}) in kubectl get nodes, "
            f"as the control plane runs no pods; got {rows}"
        )
        runs = _script_runs(c, "pair")
        assert runs == {control_plane: 1}, (
            f"expected the script to run once, on the first control-plane node {control_plane}, got {runs}"
        )

        assert values.get("CONFIGMAP_RC") == "0", f"expected the ConfigMap write to succeed:\n{out}"
        phase = values.get("POD_PHASE", "")
        if phase != "Running" and values.get("POD_WAITING") in IMAGE_PULL_FAILURES:
            _finish_pair(c, job)
            pytest.skip(f"the nodes cannot pull {BUSYBOX_IMAGE}; the ConfigMap write was verified")
        assert phase == "Running", f"expected the pod to run on the worker, got phase {phase!r}:\n{out}"
        assert _is_host(c, values.get("POD_NODE", ""), worker_index), (
            f"expected the pod on the worker {_os_hostname(c, worker_index)}, got {values.get('POD_NODE')!r}"
        )
        _finish_pair(c, job)


def _finish_pair(c, job) -> None:
    state = wait_job(c, job, timeout=TEARDOWN_SECS)
    assert state == "CD", f"expected the script's exit to end the job COMPLETED, got {state}:\n{c.debug_job(job)}"
    for index in (0, 1):
        c.wait_k8s_node_clean(index, job, timeout=TEARDOWN_SECS)


# --- scenario 7: beside the admin cluster -----------------------------------


@pytest.mark.k0s
class TestBesideTheAdminCluster:
    def test_job_cluster_and_spur_k8s_up_cluster_coexist(self, k8s_job_cluster):
        c = k8s_job_cluster
        c.require_nodes(2)
        admin_node, job_node = c.node_names[0], c.node_names[1]
        out = c.k8s_up(["--nodes", admin_node, "--control-plane-node", admin_node])
        assert "provisioning requested" in out or "already" in out, out
        c.wait_k8s_phase("ready", timeout=600)
        admin_pid = c.k0s_unit_pid(0)
        assert admin_pid not in ("", "0"), f"expected the admin cluster's k0s on {admin_node}"

        job = _submit(c, "beside", nodelist=[job_node])
        text, values = _first_script_view(c, job, "beside")
        _assert_all_ready(_script_nodes(text), 1, text)
        assert c.k8s_job_slices(0) == [], (
            f"expected the admin cluster on {admin_node} to run outside any cluster-job slice, "
            f"found {c.k8s_job_slices(0)}"
        )

        status = c.k8s_status()
        assert _status_nodes(status) == {admin_node} and c.k8s_control_planes() == [admin_node], (
            f"expected `spur k8s status` with no argument to show only the admin cluster on {admin_node}, "
            f"got:\n{status}"
        )
        by_job = c.cli(["spur", "k8s", "status", str(job)])
        assert _status_nodes(by_job) == {job_node}, f"expected the job's cluster to be on {job_node}:\n{by_job}"

        assert _end_job(c, job, [1]) == "CA"
        assert c.k0s_unit_pid(0) == admin_pid, (
            f"expected the job's end to leave the admin cluster's k0s untouched (main PID {admin_pid}), "
            f"now {c.k0s_unit_pid(0)}"
        )
        c.wait_k8s_phase("ready", timeout=60)

        c.k8s_down(reset=True)
        c.wait_k8s_phase("down", timeout=180)
        c.wait_k8s_node_clean(0, timeout=TEARDOWN_SECS)


# --- scenario 8: controller restart -----------------------------------------


def _assert_released_once_and_done(c, job, name, node_indices) -> None:
    state = wait_job(c, job, timeout=BRING_UP_SECS + 120)
    assert state == "CD", (
        f"expected the script to be released and the job to complete, got {state}:\n{c.debug_job(job)}"
    )
    runs = _script_runs(c, name)
    assert sum(runs.values()) == 1, f"expected the script to run exactly once, got {runs}"
    for index in node_indices:
        c.wait_k8s_node_clean(index, job, timeout=TEARDOWN_SECS)


@pytest.mark.k0s
class TestControllerRestart:
    def test_restart_right_after_the_job_is_running(self, k8s_job_cluster):
        c = k8s_job_cluster
        index = len(c.nodes) - 1
        job = _submit(c, "restart-a", nodelist=[c.node_names[index]], tail=EXIT_TAIL)
        wait_job_state(c, job, "R", timeout=120)
        c.restart_controller()
        _assert_released_once_and_done(c, job, "restart-a", [index])
        c.wait_node_schedulable(c.node_names[index])

    def test_restart_a_few_seconds_into_bring_up(self, k8s_job_cluster):
        c = k8s_job_cluster
        index = len(c.nodes) - 1
        job = _submit(c, "restart-b", nodelist=[c.node_names[index]], tail=EXIT_TAIL)
        # Once the controller has assigned the k0s role (phase is set), the agent is starting k0s.
        wait_until(lambda: c.k8s_job_show(job)["K8sPhase"] not in ("", "(null)"), timeout_s=120,
                   interval_s=1, desc=f"job {job} K8sPhase set", tolerate=(Exception,))
        c.restart_controller()
        _assert_released_once_and_done(c, job, "restart-b", [index])
        c.wait_node_schedulable(c.node_names[index])

    def test_restart_right_after_scancel_still_tears_down(self, k8s_job_cluster):
        c = k8s_job_cluster
        index = len(c.nodes) - 1
        job = c.k8s_job_submit("restart-c", nodelist=[c.node_names[index]])
        c.wait_k8s_job_phase(job, "ready", timeout=BRING_UP_SECS)
        c.k8s_job_cancel(job)
        c.restart_controller()
        assert wait_job(c, job, timeout=TEARDOWN_SECS) == "CA"
        c.wait_k8s_node_clean(index, job, timeout=TEARDOWN_SECS)
        c.wait_node_schedulable(c.node_names[index])


# --- scenario 9: suspend and requeue ----------------------------------------


@pytest.mark.k0s
class TestSuspendAndRequeueRefused:
    def test_cluster_job_cannot_be_suspended_or_requeued(self, k8s_job_cluster):
        c = k8s_job_cluster
        job = _submit(c, "norequeue", nodelist=[c.node_names[0]])
        _first_script_view(c, job, "norequeue")
        c.wait_k8s_job_phase(job, "ready", timeout=60)
        pid = c.k0s_unit_pid(0)

        for verb, message in (("suspend", "cannot be suspended"), ("requeue", "cannot be requeued")):
            code, out = c.cli_as_user_with_exit("root", ["scontrol", verb, str(job)])
            assert code != 0 and message in out, (
                f"expected `scontrol {verb} {job}` to be refused ({message!r}), got exit {code}:\n{out}"
            )

        show = c.k8s_job_show(job)
        assert show["JobState"] == "RUNNING" and show["K8sPhase"] == "ready", (
            f"expected the job to be unaffected by the refused requests:\n{show['raw']}"
        )
        assert c.k0s_unit_pid(0) == pid, f"expected the same k0s process (PID {pid}), now {c.k0s_unit_pid(0)}"
        assert _script_runs(c, "norequeue") == {c.node_names[0]: 1}
        assert _end_job(c, job, [0]) == "CA"


# --- scenario 10: provisioning failure --------------------------------------


@pytest.mark.k0s
class TestProvisioningFailure:
    def test_cluster_that_cannot_start_fails_cleanly(self, k8s_job_unstartable_cluster):
        """k0s is neither at its configured path nor installable on any node (see the fixture),
        so no node joins. The job ends FAILED at the short provisioning timeout. A node's last
        start error may be part of the reason; it is not required here."""
        c = k8s_job_unstartable_cluster
        count = min(2, len(c.nodes))
        nodes = c.node_names[:count]
        job = _submit(c, "unstartable", nodelist=nodes, control_plane=1)

        state = wait_job(c, job, timeout=K8S_FAIL_WAIT_SECS)
        show = c.k8s_job_show(job)
        assert state == "F", f"expected the job to end FAILED, got {state}:\n{show['raw']}"
        reason = show["Reason"]
        assert "Kubernetes cluster provisioning" in reason, (
            f"expected a reason that names Kubernetes cluster provisioning, got {reason!r}"
        )
        # The reconcile loop can mark the cluster degraded before the timeout fires; that reason
        # names no node. Only the timeout form lists the nodes that did not join.
        if "timed out" in reason:
            for node in nodes:
                assert node in reason, f"expected the timeout reason to name {node}, which did not join: {reason!r}"
        assert not _script_runs(c, "unstartable"), "expected the held script never to run"

        for index in range(count):
            c.wait_k8s_node_clean(index, job, timeout=TEARDOWN_SECS)
            c.wait_node_schedulable(nodes[index])


# --- scenario 11: regular-user spurd ----------------------------------------


@pytest.mark.k0s
class TestRegularUserAgent:
    def test_cluster_job_on_a_non_root_agent_stays_pending_and_names_the_node(self, k8s_job_user_cluster):
        """k0s needs root. A non-root spurd does not advertise cluster job support, so the job is
        refused at start: it stays pending with a reason that names the node, nothing reaches the
        node, and it can be cancelled."""
        c = k8s_job_user_cluster
        node = c.node_names[0]
        if c.nodes[0].user == "root":
            pytest.skip("SSH login is root; there is no non-root agent to refuse the job")
        job = _submit(c, "no-root", nodelist=[node])

        def refused():
            show = c.k8s_job_show(job)
            return show if "does not support Kubernetes cluster jobs" in show["Reason"] else None

        show = wait_until(refused, timeout_s=90, interval_s=3, tolerate=(Exception,),
                          desc=f"job {job} is refused because the agent on {node} is not root")
        assert show["JobState"] == "PENDING", f"expected the refused job to stay PENDING:\n{show['raw']}"
        assert node in show["Reason"], f"expected the reason to name {node}, got {show['Reason']!r}"
        assert not _script_runs(c, "no-root"), "expected the held script never to run"
        _assert_nodes_clean(c, [0], job)

        c.k8s_job_cancel(job)
        assert wait_job(c, job, timeout=TEARDOWN_SECS) == "CA"
        c.wait_node_schedulable(node)


# --- scenario 12: upgrade from the previous release -------------------------


@pytest.mark.k0s
class TestUpgradeKeepsAdminClusterBesideJobs:
    def test_cluster_job_beside_a_previous_release_admin_cluster(self, k8s_job_upgrade_cluster):
        """Start the admin cluster on a previous release's binaries, upgrade, and run a cluster
        job beside it: the admin cluster stays the same process throughout."""
        # The fixture skips without baseline binaries.
        baseline = _get_baseline_binaries_dir()
        c = k8s_job_upgrade_cluster
        c.require_nodes(2)
        admin_node, job_node = c.node_names[0], c.node_names[1]
        try:
            _swap_binaries(c, baseline)
            c.restart_controller()
            for index in range(len(c.nodes)):
                _restart_agent_and_wait(c, index)
            c.wait_ready(timeout=120)

            out = c.k8s_up(["--nodes", admin_node, "--control-plane-node", admin_node])
            assert "provisioning requested" in out or "already" in out, out
            c.wait_k8s_phase("ready", timeout=600)
            admin_pid = c.k0s_unit_pid(0)
            assert admin_pid not in ("", "0"), f"expected the admin cluster's k0s on {admin_node}"

            _swap_binaries(c, _get_upgrade_binaries_dir())
            c.restart_controller()
            for index in range(len(c.nodes)):
                _restart_agent_and_wait(c, index)
            c.wait_ready(timeout=120)
            c.wait_k8s_phase("ready", timeout=120)
            assert c.k0s_unit_pid(0) == admin_pid, (
                f"expected the upgrade to leave the admin cluster's k0s running (main PID {admin_pid}), "
                f"now {c.k0s_unit_pid(0)}"
            )

            job = _submit(c, "upgraded", nodelist=[job_node])
            text, _ = _first_script_view(c, job, "upgraded")
            _assert_all_ready(_script_nodes(text), 1, text)
            status = c.k8s_status()
            assert _status_nodes(status) == {admin_node}, (
                f"expected `spur k8s status` to show only the admin cluster, got:\n{status}"
            )
            assert _end_job(c, job, [1]) == "CA"
            assert c.k0s_unit_pid(0) == admin_pid, (
                f"expected the job's end to leave the admin cluster untouched (main PID {admin_pid}), "
                f"now {c.k0s_unit_pid(0)}"
            )
            c.k8s_down(reset=True)
            c.wait_k8s_phase("down", timeout=180)
        finally:
            _swap_binaries(c, _get_upgrade_binaries_dir())


# --- scenario 13: resource limits -------------------------------------------


def _slice_dir(job_id: int) -> str:
    return f"/sys/fs/cgroup/spurk8s_{job_id}.slice"


def _cgroup_value(c, index: int, path: str) -> str:
    return c.nodes[index].exec_allow_fail(f"cat '{path}' 2>&1").strip()


def _job_cgroup_dir(c, index: int, job_id: int) -> str:
    """The job's own cgroup on a node; the attempt number is globbed, not assumed."""
    out = c.nodes[index].exec_allow_fail(f"ls -d /sys/fs/cgroup/spur/job_{job_id}_* 2>/dev/null").split()
    assert out, f"expected a job cgroup /sys/fs/cgroup/spur/job_{job_id}_* on {c.node_names[index]}"
    return out[0]


def _top_level_kubepods(c, index: int) -> set[str]:
    return set(c.nodes[index].exec_allow_fail("ls -d /sys/fs/cgroup/kubepods* 2>/dev/null").split())


def _k0s_pids(c, index: int, process: str) -> list[str]:
    """PIDs of the processes named exactly *process* (``comm`` is cut at 15 characters) whose
    command line refers to k0s's directories, so a kubelet or container shim of another runtime
    on the host (Docker, a host kubelet) is not counted."""
    script = (f"for p in $(pgrep -x {process}); do "
              "if tr '\\0' ' ' < /proc/$p/cmdline 2>/dev/null | grep -q -e /run/k0s -e /var/lib/k0s; "
              "then echo $p; fi; done")
    return c.nodes[index].exec_allow_fail(script).split()


def _slice_processes(c, index: int, job_id: int) -> list[str]:
    """``<pid> <name>`` of every process whose cgroup is under the job's slice."""
    script = (f"for f in $(grep -ls 'spurk8s_{job_id}.slice' /proc/[0-9]*/cgroup); do "
              "p=${f#/proc/}; p=${p%/cgroup}; echo \"$p $(cat /proc/$p/comm 2>/dev/null)\"; done")
    return [line.strip() for line in c.nodes[index].exec_allow_fail(script).splitlines() if line.strip()]


def _cgroup_of_pid(c, index: int, pid: str) -> str:
    return c.nodes[index].exec_allow_fail(f"cat /proc/{pid}/cgroup 2>/dev/null").strip()


def _pod_cgroups(c, index: int, job_id: int) -> list[str]:
    """Pod cgroups under the slice's ``kubepods``, for either cgroup driver's naming."""
    return c.nodes[index].exec_allow_fail(
        f"find {_slice_dir(job_id)}/kubepods* -mindepth 1 -type d -name '*pod[0-9a-f_-]*' 2>/dev/null"
    ).split()


def _cpu_quantity(text: str) -> float:
    """Kubernetes CPU quantity in cores: ``4`` or ``3500m``."""
    return float(text[:-1]) / 1000 if text.endswith("m") else float(text)


def _memory_quantity(text: str) -> int:
    """Kubernetes memory quantity in bytes: plain, ``Ki``/``Mi``/``Gi``/``Ti`` or ``K``/``M``/``G``/``T``."""
    match = re.fullmatch(r"(\d+)([KMGT]i?)?", text)
    assert match, f"unexpected Kubernetes memory quantity {text!r}"
    units = {"K": 1000, "M": 1000**2, "G": 1000**3, "T": 1000**4,
             "Ki": 1024, "Mi": 1024**2, "Gi": 1024**3, "Ti": 1024**4}
    return int(match.group(1)) * units.get(match.group(2), 1)


def _node_jsonpath(c, path: str, node: str, expression: str) -> str:
    code, out = c.k8s_job_kubectl(path, f"get node {node} -o jsonpath='{expression}'")
    assert code == 0, f"kubectl get node {node} failed (exit {code}):\n{out}"
    return out.strip()


def _create_deployment(c, path: str, name: str, replicas: int, command: str) -> None:
    code, out = c.k8s_job_kubectl(
        path, f"create deployment {name} --image={BUSYBOX_IMAGE} --replicas={replicas} -- sh -c '{command}'"
    )
    assert code == 0, f"expected deployment {name} to be created (exit {code}):\n{out}"


def _wait_deployment_ready(c, path: str, name: str, replicas: int, timeout: int = 300) -> None:
    def ready() -> bool:
        code, out = c.k8s_job_kubectl(path, f"get deployment {name} -o jsonpath='{{.status.readyReplicas}}'")
        return code == 0 and out.strip() == str(replicas)

    try:
        wait_until(ready, timeout_s=timeout, interval_s=3, tolerate=(Exception,),
                   desc=f"deployment {name} has {replicas} ready replica(s)")
    except TimeoutError as error:
        _, reasons = c.k8s_job_kubectl(
            path, "get pods -o jsonpath='{.items[*].status.containerStatuses[*].state.waiting.reason}'")
        if any(failure in reasons for failure in IMAGE_PULL_FAILURES):
            pytest.skip(f"the nodes cannot pull {BUSYBOX_IMAGE}")
        _, pods = c.k8s_job_kubectl(path, "get pods -o wide")
        raise TimeoutError(f"{error}\n{pods}") from error


def _assert_pod_stays_within_slice_cpus(c, index: int, job_id: int, path: str, cpus: int) -> None:
    """Run a pod with more busy threads than the slice has CPUs, and check the slice's CPU use."""
    node = c.node_names[index]
    slice_dir = _slice_dir(job_id)
    threads = cpus + 2
    _create_deployment(c, path, "burner", 1, f"for i in $(seq {threads}); do (while :; do :; done) & done; wait")
    _wait_deployment_ready(c, path, "burner", 1)

    def read_usage() -> tuple[float, int]:
        out = c.nodes[index].exec(f"date +%s.%N; grep '^usage_usec' {slice_dir}/cpu.stat").split()
        return float(out[0]), int(out[-1])

    window_secs = 20
    start, used_before = read_usage()
    wait_until(lambda: time.time() >= start + window_secs, timeout_s=window_secs + 30, interval_s=2,
               desc=f"a {window_secs} s measuring window on {node}")
    end, used_after = read_usage()
    rate = (used_after - used_before) / 1e6 / (end - start)
    assert rate <= cpus * 1.1, (
        f"expected a pod with {threads} busy threads to use at most the slice's {cpus} CPUs (+10%), "
        f"the slice used {rate:.2f} CPUs on average over {end - start:.0f} s"
    )
    assert rate >= cpus * 0.5, (
        f"expected the burner to keep at least half of the slice's {cpus} CPUs busy, got {rate:.2f}; "
        "the test would prove nothing"
    )


def _assert_slice_matches_job_cgroup(c, index: int, job_id: int) -> None:
    node = c.node_names[index]
    slice_dir = _slice_dir(job_id)
    state = c.nodes[index].exec_allow_fail(f"systemctl is-active spurk8s_{job_id}.slice").strip()
    assert state == "active", f"expected the slice spurk8s_{job_id}.slice to be active on {node}, got {state!r}"

    job_dir = _job_cgroup_dir(c, index, job_id)
    slice_cpus = _cgroup_value(c, index, f"{slice_dir}/cpuset.cpus.effective")
    job_cpus = _cgroup_value(c, index, f"{job_dir}/cpuset.cpus.effective")
    assert slice_cpus and expand_cpulist(slice_cpus) == expand_cpulist(job_cpus), (
        f"expected the slice on {node} to have the CPUs of the job's cgroup ({job_cpus!r}), got {slice_cpus!r}"
    )
    slice_memory = _cgroup_value(c, index, f"{slice_dir}/memory.max")
    job_memory = _cgroup_value(c, index, f"{job_dir}/memory.max")
    assert slice_memory.isdigit() and slice_memory == job_memory, (
        f"expected the slice's memory.max on {node} to be a hard limit equal to the job cgroup's "
        f"({job_memory!r}), got {slice_memory!r}"
    )
    high = _cgroup_value(c, index, f"{slice_dir}/memory.high")
    assert high == "max", f"expected no soft memory limit (memory.high) on the slice on {node}, got {high!r}"


def _assert_worker_inside_slice(c, index: int, job_id: int) -> None:
    node = c.node_names[index]
    prefix = f"0::/spurk8s_{job_id}.slice"
    # The pods of the system components appear a moment after the node is Ready.
    wait_until(lambda: _pod_cgroups(c, index, job_id), timeout_s=120, interval_s=3,
               desc=f"a pod cgroup under {_slice_dir(job_id)}/kubepods* on {node}", tolerate=(Exception,))
    for process in ("kubelet", "containerd-shim"):
        pids = _k0s_pids(c, index, process)
        assert pids, f"expected a k0s {process} process on {node}"
        for pid in pids:
            cgroup = _cgroup_of_pid(c, index, pid)
            assert cgroup.startswith(prefix), (
                f"expected {process} (pid {pid}) on {node} to run inside {prefix}, got {cgroup!r}"
            )


def _container_residue(c, index: int, job_id: int) -> list[str]:
    """What a cluster job's teardown must have removed besides the k0s units and data
    directory (see :meth:`k8s_node_leftovers`): its processes, mounts and slice. Processes are
    those whose cgroup is under the job's slice, so containers of other software on the host
    are not counted."""
    found = [f"process {line} is still in the slice" for line in _slice_processes(c, index, job_id)]
    mounts = c.nodes[index].exec_allow_fail("grep -E ' (/var/lib/k0s|/run/k0s)(/| )' /proc/mounts")
    found += [f"mount {line}" for line in mounts.splitlines() if line.strip()]
    found += [f"slice {path}" for path in c.k8s_job_slices(index, job_id)]
    return found


@pytest.mark.k0s
class TestClusterResourceLimits:
    """The whole cluster runs inside a systemd slice ``spurk8s_<job>.slice`` limited to the job's
    allocation on each node. See ``docs/user-guide/kubernetes-clusters.rst``."""

    def test_the_cluster_is_limited_to_a_slice_sized_to_the_job_and_kubernetes_reports_it_as_allocatable(
        self, k8s_job_cluster,
    ):
        """The slice, Allocatable and, on a node with CPUs set aside, the CPU limit of a pod share
        one two-node cluster, because the cluster fixture is per test and a bring-up is slow."""
        c = k8s_job_cluster
        c.require_nodes(2)
        nodes = c.node_names[:2]
        kubepods_before = [_top_level_kubepods(c, index) for index in (0, 1)]
        job = _submit(c, "slice", nodelist=nodes, control_plane=1)
        _first_script_view(c, job, "slice")
        show = c.k8s_job_show(job)
        control_plane = show["K8sControlPlane"]
        assert control_plane in nodes, f"expected the control plane to be one of {nodes}:\n{show['raw']}"
        worker_index = 1 - nodes.index(control_plane)

        for index in (0, 1):
            _assert_slice_matches_job_cgroup(c, index, job)
            gained = _top_level_kubepods(c, index) - kubepods_before[index]
            assert not gained, (
                f"expected the cluster's pods to live under the slice, but {c.node_names[index]} gained "
                f"{sorted(gained)} at the top level of the cgroup tree"
            )
        _assert_worker_inside_slice(c, worker_index, job)

        slice_dir = _slice_dir(job)
        cpus = len(expand_cpulist(_cgroup_value(c, worker_index, f"{slice_dir}/cpuset.cpus.effective")))
        memory = int(_cgroup_value(c, worker_index, f"{slice_dir}/memory.max"))
        online = int(c.nodes[worker_index].exec("getconf _NPROCESSORS_ONLN").strip())
        code, size, err, path = _fetch_served_kubeconfig(c, str(job), "slice", "root")
        try:
            assert code == 0 and size > 0, f"expected to fetch the kubeconfig (exit {code}):\n{err}"
            worker = _wait_api(c, path, expect_rows=1)[0][0]
            allocatable_cpu = _cpu_quantity(_node_jsonpath(c, path, worker, "{.status.allocatable.cpu}"))
            allocatable_memory = _memory_quantity(_node_jsonpath(c, path, worker, "{.status.allocatable.memory}"))
            assert allocatable_cpu == cpus, (
                f"expected Allocatable cpu of {worker} to equal the {cpus} CPUs of the slice, got {allocatable_cpu}"
            )
            expected = memory - WORKER_OVERHEAD_BYTES - KUBELET_EVICTION_MARGIN_BYTES
            assert abs(allocatable_memory - expected) <= 16 * MIB, (
                f"expected Allocatable memory of {worker} to be the slice's memory.max ({memory}) less the "
                f"worker's overhead reserve and the eviction margin ({expected}), got {allocatable_memory}"
            )
            pods_cap = c.nodes[worker_index].exec_allow_fail(
                f"cat {slice_dir}/kubepods*/memory.max 2>&1").split()
            assert pods_cap and pods_cap[0].isdigit() and int(pods_cap[0]) < memory, (
                f"expected the pods' memory.max on {worker} to be below the slice's ({memory}), got {pods_cap}"
            )
            # A CPU limit shows only on a node with CPUs set aside; a job that gets every CPU has none to see.
            if cpus < online:
                _assert_pod_stays_within_slice_cpus(c, worker_index, job, path, cpus)
        finally:
            _drop(c, path)
        assert _end_job(c, job, [0, 1]) == "CA"

    def test_teardown_removes_the_slice_and_every_container(self, k8s_job_cluster):
        c = k8s_job_cluster
        count = min(2, len(c.nodes))
        nodes = c.node_names[:count]
        indices = list(range(count))
        job = c.k8s_job_submit("slice-tear", nodes=count, nodelist=nodes,
                               control_plane=1 if count == 2 else None)
        c.wait_k8s_job_phase(job, "ready", timeout=BRING_UP_SECS)
        code, size, err, path = _fetch_served_kubeconfig(c, str(job), "slice-tear", "root")
        try:
            assert code == 0 and size > 0, f"expected to fetch the kubeconfig (exit {code}):\n{err}"
            _wait_api(c, path, expect_rows=1)
            _create_deployment(c, path, "sleepers", 2, "sleep 3600")
            _wait_deployment_ready(c, path, "sleepers", 2)
        finally:
            _drop(c, path)
        for index in indices:
            assert c.k8s_job_slices(index, job), f"expected the job's slice on {c.node_names[index]} while it runs"
        assert any(line.endswith("containerd-shim") for index in indices
                   for line in _slice_processes(c, index, job)), (
            f"expected containers running on {nodes} before the cancel"
        )

        c.k8s_job_cancel(job)
        assert wait_job(c, job, timeout=TEARDOWN_SECS) == "CA"
        for index in indices:
            c.wait_k8s_node_clean(index, job, timeout=TEARDOWN_SECS)
            wait_until(lambda: not _container_residue(c, index, job), timeout_s=TEARDOWN_SECS,
                       interval_s=3, tolerate=(Exception,),
                       desc=f"no container, mount or slice of job {job} left on {c.node_names[index]}")
        for node in nodes:
            c.wait_node_schedulable(node)
