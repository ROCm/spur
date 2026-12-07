# Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
# SPDX-License-Identifier: Apache-2.0

"""A supervisor that dies after the node accepts the job, before the script runs,
is reported as a launch failure rather than a script exit or a kill."""

import time

from cluster import job_state, parse_job_id, wait_job


TASK_PROLOG_EXITS = """\
#!/bin/bash
echo "supervisor refused this launch" >&2
exit 1
"""


def _reason_line(cluster, job_id: int) -> str:
    show = cluster.scontrol("show", "job", str(job_id))
    for line in show.splitlines():
        if "Reason=" in line:
            print(f"scontrol job {job_id}: {line.strip()}")
            return line
    print(f"scontrol job {job_id}:\n{show}")
    return show


def _exit_code_line(cluster, job_id: int) -> str:
    show = cluster.scontrol("show", "job", str(job_id))
    line = next((line for line in show.splitlines() if "ExitCode=" in line), "")
    print(f"scontrol job {job_id}: {line.strip()}")
    return line


def _prolog_failing_on(node_id: int, delay: int = 0) -> str:
    """Exits 10 + the node id on that node only, so the detail names the node."""
    return (
        "#!/bin/bash\n"
        f'if [ "$SPUR_NODEID" = "{node_id}" ]; then\n'
        f"  sleep {delay}\n"
        "  exit $((10 + SPUR_NODEID))\n"
        "fi\n"
    )


def _stdout_report(cluster, path: str) -> str:
    parts = []
    for index, node in enumerate(cluster.nodes):
        out = node.exec(
            f"if [ -e '{path}' ]; then wc -c < '{path}'; else echo MISSING; fi",
            check=False,
        )
        parts.append(f"node{index}={out.strip()}")
    report = " ".join(parts)
    print(f"stdout {path}: {report}")
    return report


def _marker_report(cluster, path: str) -> str:
    parts = []
    for index, node in enumerate(cluster.nodes):
        out = node.exec(
            f"if [ -e '{path}' ]; then echo PRESENT; else echo MISSING; fi",
            check=False,
        )
        parts.append(f"node{index}={out.strip()}")
    report = " ".join(parts)
    print(f"marker {path}: {report}")
    return report


def _sacct(cluster, job_id: int) -> str:
    if not cluster.accounting_enabled:
        print(f"sacct job {job_id}: accounting off")
        return ""
    deadline = time.time() + 30
    last = ""
    while time.time() < deadline:
        last = cluster.cli(
            [
                "spur",
                "sacct",
                "-j",
                str(job_id),
                "-n",
                "-o",
                "JobID,State,ExitCode,Reason,ReasonDetail",
            ]
        )
        rows = [line.split() for line in last.splitlines()]
        if any(row[:2] == [str(job_id), "FAILED"] for row in rows):
            print(f"sacct job {job_id}: {last.strip()}")
            return last
        time.sleep(2)
    print(f"sacct job {job_id}: no row yet\n{last}")
    return last


class TestLaunchFailureReason:
    def test_supervisor_death_is_not_a_script_failure(self, unstarted_cluster):
        cluster = unstarted_cluster
        try:
            cluster.enable_accounting()
        except RuntimeError as error:
            print(f"accounting unavailable: {error}")
        prolog = cluster.write_file(
            "hooks/task-prolog-refused.sh", TASK_PROLOG_EXITS, all_nodes=True
        )
        cluster.start({"hooks": {"task_prolog": prolog}})

        out_path = f"{cluster.remote_dir}/launch-refused.out"
        marker_path = f"{cluster.remote_dir}/never-ran"
        script = cluster.write_file(
            "never-runs.sh",
            "#!/bin/bash\n"
            "echo SCRIPT_RAN\n"
            f"echo SCRIPT_RAN > {marker_path}\n",
        )
        submitted = cluster.sbatch(
            ["-J", "launch-refused", "-N", "1", "-o", out_path, script]
        )
        job_id = parse_job_id(submitted)
        assert job_id is not None
        state = wait_job(cluster, job_id, timeout=90)
        reason = _reason_line(cluster, job_id)
        stdout = _stdout_report(cluster, out_path)
        marker = _marker_report(cluster, marker_path)
        accounting = _sacct(cluster, job_id)
        body = cluster.read_output_on_any_node(out_path)
        print(f"state={state} stdout_sizes={stdout} stdout_body={body!r}")

        assert state == "F", f"expected FAILED, got {state}"
        assert "SCRIPT_RAN" not in body
        assert "PRESENT" not in marker
        assert "JobLaunchFailure" in reason
        assert "RaisedSignal" not in reason
        if cluster.accounting_enabled:
            assert "JobLaunchFailure" in accounting
            assert "NonZeroExitCode" not in accounting

    def test_a_script_that_exits_stays_a_script_exit(self, unstarted_cluster):
        cluster = unstarted_cluster
        cluster.start()
        out_path = f"{cluster.remote_dir}/script-exit.out"
        script = cluster.write_file(
            "script-exits.sh", "#!/bin/bash\necho SCRIPT_RAN\nexit 1\n"
        )
        job_id = parse_job_id(
            cluster.sbatch(["-J", "script-exit", "-N", "1", "-o", out_path, script])
        )
        assert job_id is not None
        state = wait_job(cluster, job_id, timeout=60)
        reason = _reason_line(cluster, job_id)
        body = cluster.read_output_on_any_node(out_path)
        print(f"state={state} stdout_body={body!r}")
        assert state == "F"
        assert "SCRIPT_RAN" in body
        assert "NonZeroExitCode" in reason
        assert "JobLaunchFailure" not in reason

    def test_a_cancelled_script_is_not_a_launch_failure(self, unstarted_cluster):
        cluster = unstarted_cluster
        cluster.start()
        script = cluster.write_file("script-sleeps.sh", "#!/bin/bash\nsleep 120\n")
        job_id = parse_job_id(cluster.sbatch(["-J", "script-cancel", "-N", "1", script]))
        assert job_id is not None
        deadline = time.time() + 60
        while time.time() < deadline:
            if job_state(cluster.squeue_all(), job_id) == "R":
                break
            time.sleep(1)
        cluster.scancel(str(job_id))
        state = wait_job(cluster, job_id, timeout=60)
        reason = _reason_line(cluster, job_id)
        print(f"state={state}")
        assert state == "CA"
        assert "JobLaunchFailure" not in reason

    def test_unwritable_output_is_a_launch_failure(self, unstarted_cluster):
        cluster = unstarted_cluster
        cluster.start()
        out_path = "/root/spur-denied-out.txt"
        marker_path = f"{cluster.remote_dir}/denied-ran"
        script = cluster.write_file(
            "denied-out.sh",
            "#!/bin/bash\n"
            "echo SCRIPT_RAN\n"
            f"echo SCRIPT_RAN > {marker_path}\n",
        )
        job_id = parse_job_id(
            cluster.sbatch(["-J", "denied-out", "-N", "1", "-o", out_path, script])
        )
        assert job_id is not None
        state = wait_job(cluster, job_id, timeout=90)
        reason = _reason_line(cluster, job_id)
        marker = _marker_report(cluster, marker_path)
        body = cluster.read_output_on_any_node(out_path)
        print(f"state={state} stdout_body={body!r}")
        assert state == "F"
        assert "SCRIPT_RAN" not in body
        assert "PRESENT" not in marker
        assert "JobLaunchFailure" in reason
        assert "RaisedSignal" not in reason

    def test_a_launch_failure_while_the_agent_is_down_is_not_a_kill(self, unstarted_cluster):
        cluster = unstarted_cluster
        started = f"{cluster.remote_dir}/prolog-started"
        release = f"{cluster.remote_dir}/prolog-release"
        prolog = cluster.write_file(
            "hooks/task-prolog-held.sh",
            "#!/bin/bash\n"
            f"touch {started}\n"
            f"while [ ! -e {release} ]; do sleep 0.2; done\n"
            'echo "supervisor refused this launch" >&2\n'
            "exit 1\n",
            all_nodes=True,
        )
        cluster.start({"hooks": {"task_prolog": prolog}})
        marker_path = f"{cluster.remote_dir}/restart-ran"
        script = cluster.write_file(
            "restart-never-runs.sh",
            f"#!/bin/bash\necho SCRIPT_RAN > {marker_path}\n",
        )
        job_id = parse_job_id(cluster.sbatch(["-J", "restart-refused", "-N", "1", script]))
        assert job_id is not None
        deadline = time.time() + 60
        held = False
        while time.time() < deadline:
            running = job_state(cluster.squeue_all(), job_id) == "R"
            held = running and "PRESENT" in _marker_report(cluster, started)
            if held:
                break
            time.sleep(1)
        assert held, "the job never reached R with its prolog held"

        cluster.stop_agents()
        for node in cluster.nodes:
            node.exec(f"touch {release}")
        deadline = time.time() + 30
        settled = False
        failure = supervisors = ""
        while time.time() < deadline:
            failure = " ".join(
                node.exec_allow_fail(
                    f"find '{cluster.state_dir}' -name failure.txt -path '*/{job_id}.*' "
                    "-exec cat {} \\; 2>/dev/null"
                ).strip()
                for node in cluster.nodes
            ).strip()
            supervisors = " ".join(
                node.exec_allow_fail(
                    f"pgrep -c -f '[s]purstepd [^ ]+ {job_id} ' || true"
                ).strip()
                for node in cluster.nodes
            )
            settled = bool(failure) and supervisors.split() == ["0"] * len(cluster.nodes)
            if settled:
                break
            time.sleep(1)
        print(f"while the agents were down: failure.txt={failure!r} supervisors={supervisors}")
        assert settled, "the supervisor did not record its failure and exit while the agents were down"
        cluster.start_agents(kill_stale=False)
        for index in range(len(cluster.nodes)):
            cluster.wait_agent_serving(index)

        state = wait_job(cluster, job_id, timeout=90)
        reason = _reason_line(cluster, job_id)
        exit_line = _exit_code_line(cluster, job_id)
        marker = _marker_report(cluster, marker_path)
        lost = [
            line.strip()
            for index in range(len(cluster.nodes))
            for line in cluster.spurd_log(index).splitlines()
            if "supervisor lost while the agent was down" in line
        ]
        for line in lost:
            print(f"spurd: {line}")
        print(f"state={state}")
        assert lost, "the restarted agent never found the supervisor lost"
        assert state == "F"
        assert "PRESENT" not in marker
        assert "JobLaunchFailure" in reason
        assert "RaisedSignal" not in reason
        assert "ExitCode=1:0" in exit_line

    def _two_node_job(self, cluster, name: str, prolog: str, script: str, *args: str):
        cluster.require_nodes(2)
        hook = cluster.write_file(f"hooks/{name}-prolog.sh", prolog, all_nodes=True)
        cluster.start({"hooks": {"task_prolog": hook}})
        out_path = f"{cluster.remote_dir}/{name}.out"
        job_id = parse_job_id(
            cluster.sbatch(
                ["-J", name, "-N", "2", "-o", out_path, *args,
                 cluster.write_file(f"{name}.sh", script)]
            )
        )
        assert job_id is not None
        state = wait_job(cluster, job_id, timeout=120)
        reason = _reason_line(cluster, job_id)
        exit_line = _exit_code_line(cluster, job_id)
        body = cluster.read_output_on_any_node(out_path)
        print(f"state={state} stdout_body={body!r}")
        return state, reason, exit_line, body

    def test_a_batch_node_that_could_not_start_its_copy_is_a_launch_failure(
        self, unstarted_cluster
    ):
        # No srun, so every node runs a copy; node 1's sleep makes node 0 report first.
        state, reason, exit_line, _ = self._two_node_job(
            unstarted_cluster, "batch-copy", _prolog_failing_on(0), "#!/bin/bash\nsleep 60\n"
        )
        assert state == "F"
        assert "JobLaunchFailure" in reason
        assert "exit status: 10" in reason
        assert "ExitCode=1:0" in exit_line

    def test_the_copy_that_ended_the_job_names_the_launch_failure(self, unstarted_cluster):
        state, reason, exit_line, _ = self._two_node_job(
            unstarted_cluster, "other-copy", _prolog_failing_on(1), "#!/bin/bash\nsleep 60\n"
        )
        assert state == "F"
        assert "JobLaunchFailure" in reason
        assert "exit status: 11" in reason
        assert "ExitCode=1:0" in exit_line

    def test_a_companion_launch_failure_does_not_relabel_the_batch_script(
        self, unstarted_cluster
    ):
        state, reason, exit_line, body = self._two_node_job(
            unstarted_cluster,
            "companion",
            _prolog_failing_on(1, delay=5),
            "#!/bin/bash\necho SCRIPT_RAN\nexit 1\n",
            "--script-placement=batch-host",
        )
        assert state == "F"
        assert "SCRIPT_RAN" in body
        assert "NonZeroExitCode" in reason
        assert "JobLaunchFailure" not in reason
        assert "ExitCode=1:0" in exit_line
