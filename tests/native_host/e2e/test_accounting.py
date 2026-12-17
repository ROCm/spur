# Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
# SPDX-License-Identifier: Apache-2.0

"""E2E tests for accounting: sacct exit reporting and QoS pending reasons.

Requires Postgres on node 0 (the accounting_cluster fixture, which skips
when Docker is unavailable).
"""

import re
import time

import pytest

from cluster import (
    deep_merge,
    job_state,
    parse_job_id,
    wait_job,
    wait_job_state,
    wait_node_gone,
    wait_sacct_row,
    wait_until,
)


class TestSacctNodeFailState:
    """A job killed by a forced node eviction must be reported and filterable
    as NODE_FAIL, not silently displayed/filtered as COMPLETED."""

    def test_node_fail_state_and_filter(self, accounting_cluster):
        c = accounting_cluster
        if len(c.node_names) < 2:
            pytest.skip("node-fail accounting test requires at least 2 nodes")
        node0 = c.node_names[0]

        script = c.write_file("acct-nodefail.sh", "#!/bin/bash\nsleep 600\n")
        job_id = parse_job_id(
            c.sbatch(["-J", "acct-nodefail", "-N", "1", f"--nodelist={node0}", script])
        )
        assert job_id is not None
        wait_job_state(c, job_id, "R")
        # The RUNNING accounting row is written asynchronously after the
        # squeue state transition, so wait for it before filtering on it.
        wait_sacct_row(c, job_id, "JobID,State")

        # While still running, --state=RUNNING must match it and --state=PENDING
        # must not (a dropped filter code silently matches every job instead).
        running_out = c.sacct(["-j", str(job_id), "-n", "-o", "JobID,State", "--state=RUNNING"])
        assert str(job_id) in running_out, (
            f"sacct --state=RUNNING dropped job {job_id}: {running_out!r}"
        )
        pending_out = c.sacct(["-j", str(job_id), "-n", "-o", "JobID,State", "--state=PENDING"])
        assert str(job_id) not in pending_out, (
            f"sacct --state=PENDING must not match a running job: {pending_out!r}"
        )

        c.cli(["spur", "node", "remove", node0, "--force", "--reason", "node-fail accounting test"])

        final_state = wait_job(c, job_id, timeout=60)
        assert final_state == "NF", f"expected NODE_FAIL, got {final_state}"
        wait_node_gone(c, node0)

        # The existing RUNNING row remains visible until the asynchronous end
        # update commits its reason and state together.
        end = _wait_end(c.cli, job_id)
        assert end["reason"] == "NodeRemoved", end
        assert end["detail"] == f"node {node0}: node-fail accounting test", end

        row = wait_sacct_row(c, job_id, "JobID,State")
        assert row.split()[1] == "NODE_FAIL", f"sacct displayed {row!r}, not NODE_FAIL"

        nf_out = c.sacct(["-j", str(job_id), "-n", "-o", "JobID,State", "--state=NODE_FAIL"])
        assert str(job_id) in nf_out, (
            f"sacct --state=NODE_FAIL dropped job {job_id}: {nf_out!r}"
        )

        completed_out = c.sacct(
            ["-j", str(job_id), "-n", "-o", "JobID,State", "--state=COMPLETED"]
        )
        assert str(job_id) not in completed_out, (
            f"sacct --state=COMPLETED must not match a NODE_FAIL job: {completed_out!r}"
        )


class TestSacctExitReporting:
    def test_signal_half_and_derived_exit_code(self, accounting_cluster):
        c = accounting_cluster

        # (1) A job killed by a signal: sacct must show the signal half (0:9),
        # not 0:0. SIGKILL the batch shell itself.
        sig = c.write_file("acct-signal.sh", "#!/bin/bash\nkill -9 $$\n")
        sig_id = parse_job_id(c.sbatch(["-J", "acct-sig", "-N", "1", sig]))
        assert sig_id is not None
        wait_job(c, sig_id, timeout=60)
        row = wait_sacct_row(c, sig_id, "JobID,ExitCode")
        # ExitCode renders code:signal; the signal half is the parity fix.
        assert row.split()[1].endswith(":9"), f"expected signal half :9, got {row!r}"

        # (2) A multi-step job (steps exit 0, 7, 3): Slurm reports
        # ExitCode=last (3:0) and DerivedExitCode=max (7:0).
        multi = c.write_file(
            "acct-multi.sh",
            "#!/bin/bash\n"
            "srun bash -c 'exit 0'\n"
            "srun bash -c 'exit 7'\n"
            "srun bash -c 'exit 3'\n",
        )
        m_id = parse_job_id(c.sbatch(["-J", "acct-multi", "-N", "1", multi]))
        assert m_id is not None
        wait_job(c, m_id, timeout=90)
        row = wait_sacct_row(c, m_id, "JobID,ExitCode,DerivedExitCode")
        fields = row.split()
        assert fields[1] == "3:0", f"expected ExitCode 3:0, got {fields!r}"
        assert fields[2] == "7:0", f"expected DerivedExitCode 7:0, got {fields!r}"


def _sacct_field(run, job_id: int, field: str, width: int) -> str:
    return run(["sacct", "-n", "-j", str(job_id), f"--format={field}%{width}"]).strip()


def _wait_end(run, job_id: int, timeout: int = 90) -> dict:
    """Poll until the job's accounting row carries an end reason, then read the
    provenance fields. *run* is a CLI runner, so callers can pick the identity."""
    deadline = time.time() + timeout
    reason = ""
    while time.time() < deadline:
        reason = _sacct_field(run, job_id, "Reason", 30)
        if reason not in ("", "N/A"):
            break
        time.sleep(2)
    return {
        "reason": reason,
        "detail": _sacct_field(run, job_id, "ReasonDetail", 90),
        "ended_by": _sacct_field(run, job_id, "EndedBy", 30),
    }


def _submit(cluster, name: str, body: str, *flags: str) -> int:
    script = cluster.write_file(f"{name}.sh", f"#!/bin/bash\n{body}\n")
    job_id = parse_job_id(cluster.sbatch(["-J", name, "-N", "1", *flags, script]))
    assert job_id is not None, f"{name}: submit failed"
    return job_id


class TestSacctUnstartedMetadata:
    def test_pending_cancel_retains_submission_without_execution(self, accounting_cluster):
        c = accounting_cluster
        account = "pending_accounting"
        owner = c.nodes[0].user
        c.sacctmgr(["add", "account", f"name={account}"])
        c.sacctmgr(["add", "user", f"name={owner}", f"account={account}"])
        job_id = _submit(
            c, "pending-metadata", "exit 0", "--hold", f"--account={account}",
            "--partition=default", "--ntasks=3", "--cpus-per-task=2",
            "--mem=128", "--time=0:01:30",
        )
        submitted = c.scontrol("show", "job", str(job_id))
        submit_time = re.search(r"SubmitTime=(\S+)", submitted).group(1)
        c.scancel(job_id)
        assert _wait_end(c.cli, job_id)["reason"] == "UserCancel"

        # job_id is the int sbatch returned; psql() has no parameter binding.
        row = c.psql(
            "SELECT name,user_name,account,partition_name,state,num_nodes,num_tasks,"  # nosec B608
            "cpus_per_task,memory_mb,start_time IS NULL,reason,usage_recorded,"
            "time_limit_secs,to_char(submit_time AT TIME ZONE 'UTC',"
            "'YYYY-MM-DD\"T\"HH24:MI:SS') "
            f"FROM jobs WHERE job_id={job_id}"
        ).strip().split("|")
        assert row == [
            "pending-metadata", owner, account, "default", "CANCELLED", "1", "3",
            "2", "128", "t", "UserCancel", "f", "90", submit_time,
        ], row
        assert _sacct_field(c.cli, job_id, "Start", 30) == "Unknown"
        assert _sacct_field(c.cli, job_id, "Submit", 30) == submit_time
        assert _sacct_field(c.cli, job_id, "NodeList", 30) == "None assigned"
        output = c.sacct(["-j", str(job_id)])
        assert output.splitlines()[0].split()[-1] == "Reason", output
        assert output.splitlines()[-1].split()[-1] == "UserCancel", output


class TestSacctEndReason:
    """Each way a job fails is recorded with its own reason code."""

    def test_each_failure_records_its_reason(self, accounting_cluster):
        c = accounting_cluster
        exit1 = _submit(c, "end-exit1", "exit 1")
        exit127 = _submit(c, "end-exit127", "exit 127")
        segv = _submit(c, "end-segv", "kill -SEGV $$")
        tlimit = _submit(c, "end-tlimit", "sleep 600", "-t", "1")
        deadline = _submit(
            c, "end-deadline", "sleep 5", "--begin=now+600", "--deadline=now+30"
        )
        for job_id in (exit1, exit127, segv, tlimit, deadline):
            wait_job(c, job_id, timeout=240)

        assert _wait_end(c.cli, exit1) == {
            "reason": "NonZeroExitCode", "detail": "", "ended_by": "N/A",
        }
        end = _wait_end(c.cli, exit127)
        assert end["reason"] == "NonZeroExitCode", end
        assert end["detail"] == "exit 127: command not found (shell convention)", end
        end = _wait_end(c.cli, segv)
        assert end["reason"] == "RaisedSignal", end
        assert end["detail"] == "signal 11 (Segmentation_fault)", end
        assert _wait_end(c.cli, tlimit)["reason"] == "TimeLimit"
        assert _wait_end(c.cli, deadline)["reason"] == "DeadLine"


_JWT_KEY = "e2e-end-reason-key"
_JOB_OWNER = "root"
# Exists in NSS everywhere and is neither the owner nor an admin.
_BYSTANDER = "nobody"


class TestSacctCancelOrigin:
    """A cancel is labelled by who issued it, and only the audit log's audience
    sees the canceller's name. JWT gives each caller its own identity."""

    @pytest.fixture
    def cluster_config_overrides(self, ssh_nodes):
        return {
            "auth": {
                "plugin": "jwt",
                "jwt_key": _JWT_KEY,
                "cluster_admins": [ssh_nodes[0].user],
                "allow_root_jobs": True,
            }
        }

    def test_cancel_origin_and_canceller_visibility(self, accounting_cluster):
        c = accounting_cluster
        admin = c.nodes[0].user
        if admin == _JOB_OWNER:
            pytest.skip("SSH login is root; need a login distinct from the job owner")

        def token(user):
            out = c.cli(
                ["spur", "token", "user", f"--user={user}", f"--config={c.etc_dir}/spur.conf"]
            )
            return out.strip().split("\n")[0]

        def as_user(user):
            env = {"SPUR_AUTH_TOKEN": token(user)}
            return lambda args: c.cli_as_user(admin, args, extra_env=env, check=True)

        owner, operator, bystander = as_user(_JOB_OWNER), as_user(admin), as_user(_BYSTANDER)

        def submit_as_owner(name, body, *flags):
            script = c.write_file(f"{name}.sh", f"#!/bin/bash\n{body}\n")
            job_id = parse_job_id(owner(["sbatch", "-J", name, "-N", "1", *flags, script]))
            assert job_id is not None, f"{name}: submit failed"
            return job_id

        by_owner = submit_as_owner("cancel-owner", "sleep 5", "--begin=now+600")
        by_admin = submit_as_owner("cancel-admin", "sleep 5", "--begin=now+600")
        parent = submit_as_owner("cancel-parent", "exit 1")
        wait_job(c, parent, timeout=60)
        child = submit_as_owner("cancel-child", "sleep 5", f"--dependency=afterok:{parent}")

        owner(["scancel", str(by_owner)])
        operator(["scancel", str(by_admin)])
        for job_id in (by_owner, by_admin, child):
            wait_job(c, job_id, timeout=90)

        assert _wait_end(operator, by_owner) == {
            "reason": "UserCancel", "detail": "", "ended_by": _JOB_OWNER,
        }
        assert _wait_end(operator, by_admin) == {
            "reason": "AdminCancel", "detail": "", "ended_by": admin,
        }
        assert _wait_end(operator, child) == {
            "reason": "SystemCancel", "detail": "", "ended_by": "N/A",
        }
        hidden = _wait_end(bystander, by_admin)
        assert hidden["reason"] == "AdminCancel", hidden
        assert hidden["ended_by"] == "N/A", hidden


class TestSacctPreemptAndNodeDown:
    """A preempt-cancel stays PREEMPTED across an accounting reconcile pass, and
    an operator taking a node down records which node and why."""

    # Reconcile runs at controller start and every 120 s.
    RECONCILE_SECS = 135

    @pytest.fixture
    def cluster_config_overrides(self):
        return {
            "partitions": [
                {
                    "name": "default",
                    "state": "UP",
                    "default": True,
                    "nodes": "ALL",
                    "max_time": "24:00:00",
                    "default_time": "10:00",
                    "preempt_mode": "cancel",
                }
            ],
            "scheduler": {"preempt_type": "qos_priority"},
            "auth": {"allow_root_jobs": True},
        }

    def test_preempt_cancel_and_node_down_reasons(self, accounting_cluster):
        c = accounting_cluster
        node = c.node_names[0]
        c.sacctmgr(["add", "qos", "name=end-fragile", "priority=-1000", "preemptmode=cancel"])
        c.sacctmgr(["add", "qos", "name=end-strong", "priority=100000", "preempt=end-fragile"])
        time.sleep(15)

        victim = _submit(
            c, "end-victim", "sleep 600", "--exclusive", f"--nodelist={node}", "-q", "end-fragile"
        )
        wait_job_state(c, victim, "R", timeout=60)
        aggressor = _submit(
            c, "end-aggressor", "sleep 2", "--exclusive", f"--nodelist={node}", "-q", "end-strong"
        )
        wait_job(c, victim, timeout=90)
        wait_job(c, aggressor, timeout=90)
        preempted_at = time.time()

        # Pin to the node we take down: on a cluster with spare nodes an
        # unpinned job can land elsewhere and never see the outage.
        doomed = _submit(c, "end-doomed", "sleep 600", "--exclusive", f"--nodelist={node}")
        wait_job_state(c, doomed, "R", timeout=120)
        # This path never notifies accounting; the reconcile pass writes the row.
        c.scontrol("update", f"NodeName={node}", "State=down", "Reason=e2e-maint")

        remaining = self.RECONCILE_SECS - (time.time() - preempted_at)
        if remaining > 0:
            time.sleep(remaining)

        assert wait_sacct_row(c, victim, "JobID,State").split()[1] == "PREEMPTED"
        end = _wait_end(c.cli, victim)
        assert end["reason"] == "Preempted", end
        assert end["detail"].startswith(f"preempted by job {aggressor}"), end

        end = _wait_end(c.cli, doomed, timeout=180)
        assert end["reason"] == "NodeDown", end
        assert end["detail"].startswith(f"node {node}: e2e-maint"), end


class TestLiveJobActors:
    """scontrol show job names who suspended a job and why it was last requeued."""

    def test_suspend_resume_and_requeue_are_shown(self, accounting_cluster):
        c = accounting_cluster
        job_id = _submit(c, "end-live", "sleep 600")
        wait_job_state(c, job_id, "R", timeout=60)
        me = c.nodes[0].user

        c.scontrol("suspend", str(job_id))
        wait_job_state(c, job_id, "S", timeout=30)
        assert f"SuspendedBy={me}" in c.scontrol("show", "job", str(job_id))

        c.scontrol("resume", str(job_id))
        wait_job_state(c, job_id, "R", timeout=30)
        assert "SuspendedBy=" not in c.scontrol("show", "job", str(job_id))

        c.scontrol("requeue", str(job_id))
        deadline = time.time() + 30
        shown = ""
        while time.time() < deadline:
            shown = c.scontrol("show", "job", str(job_id))
            if "LastRequeue=" in shown:
                break
            time.sleep(2)
        assert f"LastRequeue=Admin({me})" in shown, shown
        c.cli_allow_fail(["scancel", str(job_id)])


def _allocated_nodes(cluster, job_id: int) -> str:
    show = cluster.scontrol("show", "job", str(job_id))
    # Anchored: ReqNodeList=/ExcNodeList= also contain "NodeList=".
    m = re.search(r"(?<![A-Za-z])NodeList=(\S+)", show)
    assert m, f"missing NodeList in scontrol output:\n{show}"
    return m.group(1)


def _wait_sacct_nodelist(cluster, job_id: int, want: str, timeout: int = 60) -> str:
    """Poll until sacct's NodeList for the job reads *want*; the start record
    is written asynchronously after the job starts running."""
    deadline = time.time() + timeout
    got = ""
    while time.time() < deadline:
        got = _sacct_field(cluster.cli, job_id, "NodeList", 60)
        if got == want:
            break
        time.sleep(2)
    return got


class TestSacctNodeList:
    """sacct reports the nodes a job ran on, and a requeued job's row follows
    the nodes of its latest run."""

    def test_nodelist_recorded_and_follows_requeue(self, accounting_cluster):
        c = accounting_cluster
        c.require_nodes(2)
        job_id = _submit(c, "acct-nodelist", "sleep 600")
        try:
            wait_job_state(c, job_id, "R", timeout=60)
            first = _allocated_nodes(c, job_id)
            assert first in c.node_names, first
            assert _wait_sacct_nodelist(c, job_id, first) == first

            c.scontrol("requeuehold", str(job_id))
            wait_job_state(c, job_id, "PD", timeout=60)
            c.scontrol("update", f"JobId={job_id}", f"ExcNodeList={first}")
            c.scontrol("release", str(job_id))
            wait_job_state(c, job_id, "R", timeout=90)
            second = _allocated_nodes(c, job_id)
            assert second != first, second
            assert _wait_sacct_nodelist(c, job_id, second) == second
        finally:
            c.cli_allow_fail(["scancel", str(job_id)])


class TestSacctFinishedJobRecord:
    """A finished job keeps the nodes it ran on, the QOS it ran under and when
    it was submitted, so its placement and queue wait stay recoverable."""

    def test_finished_job_reports_nodelist_qos_and_submit(self, accounting_cluster):
        c = accounting_cluster
        qos = "finished_qos"
        c.sacctmgr(["add", "qos", f"name={qos}"])
        # Long enough that the 2s squeue poll reliably sees it running.
        script = c.write_file("acct-finished.sh", "#!/bin/bash\nsleep 20\n")
        job_id = parse_job_id(
            c.sbatch_when_qos_ready(["-J", "acct-finished", "-N", "1", "-q", qos, script])
        )
        assert job_id is not None, "acct-finished: submit failed"
        wait_job_state(c, job_id, "R", timeout=60)
        node = _allocated_nodes(c, job_id)
        show = c.scontrol("show", "job", str(job_id))
        submit_time = re.search(r"SubmitTime=(\S+)", show).group(1)
        wait_job(c, job_id, timeout=90)

        # The start record lands first; poll until the end write marks it done.
        deadline = time.time() + 60
        fields = []
        while time.time() < deadline:
            row = wait_sacct_row(c, job_id, "JobID,State,NodeList%60,QOS%30,Submit")
            fields = row.split()
            if fields[1] == "COMPLETED":
                break
            time.sleep(2)
        assert fields[1:] == ["COMPLETED", node, qos, submit_time], fields


def _reason(cluster, job_id: int) -> str:
    out = cluster.scontrol("show", "job", str(job_id))
    m = re.search(r"Reason=(\S+)", out)
    return m.group(1) if m else ""


class TestSacctmgrShowQos:
    """Verify sacctmgr show qos displays TRES/node-allocation fields, honors
    format= selection, and filters by where name=."""

    def test_default_output_shows_tres_columns(self, accounting_cluster):
        c = accounting_cluster
        c.sacctmgr(["add", "qos", "name=nodeqos", "priority=50",
                    "grptres=node=4,cpu=16", "maxtresperjob=node=2"])
        time.sleep(15)
        out = c.sacctmgr(["show", "qos"])
        assert "nodeqos" in out
        assert "node=4" in out, f"GrpTRES node limit missing: {out!r}"
        assert "node=2" in out, f"MaxTRES node limit missing: {out!r}"

    def test_format_selects_specific_fields(self, accounting_cluster):
        c = accounting_cluster
        c.sacctmgr(["add", "qos", "name=fmtqos", "priority=10",
                    "grptres=cpu=32", "maxtresperjob=cpu=8"])
        time.sleep(15)
        out = c.sacctmgr(["show", "qos", "format=Name,GrpTRES,MaxTRES"])
        assert "fmtqos" in out
        assert "cpu=32" in out, f"GrpTRES missing: {out!r}"
        assert "cpu=8" in out, f"MaxTRES missing: {out!r}"
        # Priority should NOT appear since it was not in the format list.
        lines = [line for line in out.splitlines() if "fmtqos" in line]
        assert lines, f"no fmtqos row in output: {out!r}"
        assert "Priority" not in out.splitlines()[0], (
            f"Priority column should not appear: {out!r}")

    def test_where_name_filters_to_one_qos(self, accounting_cluster):
        c = accounting_cluster
        c.sacctmgr(["add", "qos", "name=alpha", "priority=1"])
        c.sacctmgr(["add", "qos", "name=beta", "priority=2"])
        time.sleep(15)
        out = c.sacctmgr(["show", "qos", "where", "name=alpha"])
        assert "alpha" in out
        assert "beta" not in out, f"name filter did not exclude beta: {out!r}"

    def test_show_qos_renders_all_limit_columns(self, accounting_cluster):
        c = accounting_cluster

        c.sacctmgr(
            [
                "add",
                "qos",
                "name=fullcap",
                "maxjobsperuser=2",
                "maxsubmitjobsperuser=4",
                "maxwall=30",
                "grpwall=60",
                "maxtresperjob=cpu=8",
                "maxtresperuser=cpu=16",
                "grptres=cpu=32",
            ]
        )
        time.sleep(15)

        out = c.sacctmgr(["show", "qos"])
        header, *rows = [line for line in out.splitlines() if line.strip()]
        for column in (
            "MaxJobsPU",
            "MaxSubmitPU",
            "MaxWall",
            "GrpWall",
            "MaxTRES",
            "MaxTRESPU",
            "GrpTRES",
        ):
            assert column in header, f"missing column {column!r} in header: {header!r}"

        row = next((r for r in rows if r.startswith("fullcap")), None)
        assert row is not None, f"fullcap row not found in: {rows!r}"
        assert "2" in row.split()
        assert "4" in row.split()
        assert "30" in row.split()
        assert "60" in row.split()
        assert "cpu=8" in row
        assert "cpu=16" in row
        assert "cpu=32" in row


class TestSacctmgrShowAccount:
    """Verify sacctmgr show account honors format= field selection, the same
    way show qos does."""

    def test_default_output_shows_legacy_columns(self, accounting_cluster):
        c = accounting_cluster
        c.sacctmgr(["add", "account", "name=physics", "description=Physics",
                    "organization=sciences", "grptres=cpu=16"])
        out = c.sacctmgr(["show", "account"])
        header = next(line for line in out.splitlines() if line.strip())
        for column in ("Account", "Descr", "Org", "Parent", "Share", "GrpTRES"):
            assert column in header, f"missing column {column!r}: {header!r}"
        assert "physics" in out

    def test_format_selects_specific_fields(self, accounting_cluster):
        c = accounting_cluster
        c.sacctmgr(["add", "account", "name=fmtacct", "description=Formatted",
                    "grptres=cpu=32"])
        out = c.sacctmgr(["show", "account", "format=Account,GrpTRES"])
        assert "fmtacct" in out
        assert "cpu=32" in out, f"GrpTRES missing: {out!r}"
        header = next(line for line in out.splitlines() if line.strip())
        assert "Descr" not in header, f"Descr should be absent: {header!r}"
        assert "Org" not in header, f"Org should be absent: {header!r}"

    def test_empty_account_list_is_header_only(self, accounting_cluster):
        """No accounts prints the header + separator only, not a placeholder or data row."""
        c = accounting_cluster
        out = c.sacctmgr(["show", "account"])
        rows = [line for line in out.splitlines() if line.strip()]
        assert len(rows) >= 2, f"expected header and separator: {out!r}"
        header, _separator, *data_rows = rows
        for column in ("Account", "Descr", "Org"):
            assert column in header, f"missing column {column!r}: {header!r}"
        assert "no accounts configured" not in out
        assert data_rows == [], f"expected no data rows: {data_rows!r}"


class TestQosLimitReasons:
    def test_wall_cap_sets_qos_pending_reason(self, accounting_cluster):
        c = accounting_cluster

        # Define a QoS that caps wall time at 1 minute.
        c.sacctmgr(["add", "qos", "name=short", "maxwall=1"])
        # Wait past the QoS cache refresh floor (10s) before submitting, else the job starts before the cap loads.
        time.sleep(15)

        # A job in that QoS asking for 1h exceeds the cap, so it stays PENDING
        # with the specific QoS reason (not generic Resources/PartitionTimeLimit).
        script = c.write_file("qos-job.sh", "#!/bin/bash\nsleep 30\n")
        job_id = parse_job_id(
            c.sbatch(["-J", "qos-wall", "-N", "1", "-q", "short", "-t", "60", script])
        )
        assert job_id is not None

        deadline = time.time() + 30
        reason = ""
        while time.time() < deadline:
            reason = _reason(c, job_id)
            if reason == "QOSMaxWallDurationPerJobLimit":
                break
            time.sleep(2)
        assert reason == "QOSMaxWallDurationPerJobLimit", (
            f"expected QOSMaxWallDurationPerJobLimit, got {reason!r}"
        )

    def test_cluster_default_qos_binds_and_enforces_no_qos_job(self, accounting_cluster):
        # A job submitted with no -q must be bound to the configured cluster
        # fallback QOS and subject to its limits, closing the "omit --qos to
        # run unenforced" bypass.
        c = accounting_cluster
        c.sacctmgr(["add", "qos", "name=capped", "maxwall=1"])
        # Merge the fallback into the on-disk config, then restart so spurctld
        # re-reads it (restart_controller alone does not re-render the config).
        deep_merge(c.config_overrides, {"accounting": {"default_qos": "capped"}})
        c._write_config()
        c.restart_controller()
        time.sleep(15)

        script = c.write_file("nodefault.sh", "#!/bin/bash\nsleep 30\n")
        job_id = parse_job_id(
            c.sbatch(["-J", "no-qos", "-N", "1", "-t", "60", script])
        )
        assert job_id is not None

        show = c.scontrol("show", "job", str(job_id))
        assert "QOS=capped" in show, f"no-qos job not bound to fallback: {show!r}"

        deadline = time.time() + 30
        reason = ""
        while time.time() < deadline:
            reason = _reason(c, job_id)
            if reason == "QOSMaxWallDurationPerJobLimit":
                break
            time.sleep(2)
        assert reason == "QOSMaxWallDurationPerJobLimit", (
            f"fallback QOS limit not enforced, got {reason!r}"
        )

    def test_node_cap_sets_qos_pending_reason(self, accounting_cluster):
        c = accounting_cluster

        # Define a QoS that caps a user to 1 node.
        c.sacctmgr(["add", "qos", "name=nodecap", "maxtresperuser=node=1"])
        time.sleep(15)

        # A job in that QoS asking for 2 nodes exceeds the per-user cap.
        script = c.write_file("qos-node-job.sh", "#!/bin/bash\nsleep 30\n")
        job_id = parse_job_id(
            c.sbatch(["-J", "qos-node", "-N", "2", "-q", "nodecap", script])
        )
        assert job_id is not None

        deadline = time.time() + 30
        reason = ""
        while time.time() < deadline:
            reason = _reason(c, job_id)
            if reason == "QOSMaxNodePerUserLimit":
                break
            time.sleep(2)
        assert reason == "QOSMaxNodePerUserLimit", (
            f"expected QOSMaxNodePerUserLimit, got {reason!r}"
        )

    def test_memory_cap_sets_qos_pending_reason(self, accounting_cluster):
        c = accounting_cluster

        # Define a QoS that caps a user to 1G of memory.
        c.sacctmgr(["add", "qos", "name=memcap", "maxtresperuser=mem=1024"])
        time.sleep(15)

        # A job in that QoS asking for 2G exceeds the per-user cap.
        script = c.write_file("qos-mem-job.sh", "#!/bin/bash\nsleep 30\n")
        job_id = parse_job_id(
            c.sbatch(
                ["-J", "qos-mem", "-N", "1", "--mem=2G", "-q", "memcap", script]
            )
        )
        assert job_id is not None

        deadline = time.time() + 30
        reason = ""
        while time.time() < deadline:
            reason = _reason(c, job_id)
            if reason == "QOSMaxMemoryPerUser":
                break
            time.sleep(2)
        assert reason == "QOSMaxMemoryPerUser", (
            f"expected QOSMaxMemoryPerUser, got {reason!r}"
        )

    def test_memory_per_cpu_cap_sets_qos_pending_reason(self, accounting_cluster):
        c = accounting_cluster

        # Same cap as test_memory_cap_sets_qos_pending_reason, but the job
        # requests memory via --mem-per-cpu instead of --mem: the QOS memory
        # check must derive the same effective total (2 CPUs * 1024 MB = 2G)
        # rather than treating a --mem-per-cpu job as requesting 0 memory.
        c.sacctmgr(["add", "qos", "name=memcappercpu", "maxtresperuser=mem=1024"])
        time.sleep(15)

        script = c.write_file("qos-mem-per-cpu-job.sh", "#!/bin/bash\nsleep 30\n")
        job_id = parse_job_id(
            c.sbatch(
                [
                    "-J",
                    "qos-mem-per-cpu",
                    "-N",
                    "1",
                    "-c",
                    "2",
                    "--mem-per-cpu=1024",
                    "-q",
                    "memcappercpu",
                    script,
                ]
            )
        )
        assert job_id is not None

        deadline = time.time() + 30
        reason = ""
        while time.time() < deadline:
            reason = _reason(c, job_id)
            if reason == "QOSMaxMemoryPerUser":
                break
            time.sleep(2)
        assert reason == "QOSMaxMemoryPerUser", (
            f"expected QOSMaxMemoryPerUser, got {reason!r}"
        )

    def test_gpu_cap_sets_qos_pending_reason(self, accounting_cluster):
        c = accounting_cluster

        # Define a QoS that caps a user to 2 GPUs.
        c.sacctmgr(["add", "qos", "name=gpucap", "maxtresperuser=gres/gpu=2"])
        time.sleep(15)

        # A job in that QoS asking for 4 GPUs exceeds the per-user cap. The QOS
        # limit check is independent of physical GPU availability, so this tags
        # the pending reason regardless of the node's actual GPU count.
        script = c.write_file("qos-gpu-job.sh", "#!/bin/bash\nsleep 30\n")
        job_id = parse_job_id(
            c.sbatch(
                ["-J", "qos-gpu", "-N", "1", "--gres=gpu:4", "-q", "gpucap", script]
            )
        )
        assert job_id is not None

        deadline = time.time() + 30
        reason = ""
        while time.time() < deadline:
            reason = _reason(c, job_id)
            if reason == "QOSMaxGRESPerUser":
                break
            time.sleep(2)
        assert reason == "QOSMaxGRESPerUser", (
            f"expected QOSMaxGRESPerUser, got {reason!r}"
        )

    def test_grp_cpu_cap_not_oversubscribed_by_concurrent_jobs(self, accounting_cluster):
        # A QOS group cap must hold across a burst of submissions, not
        # just one job. Three 1-cpu jobs each fit the grptres=cpu=2 cap on their
        # own, but a single scheduling pass must never run more than two at once
        # — the third pends with QOSGrpCpuLimit until one finishes.
        c = accounting_cluster

        # 1-cpu jobs against a cpu=2 group cap: needs >= 2 schedulable CPUs, which
        # the provisioned test nodes always have, so physical CPU is never the
        # binding constraint here — only the QOS group cap is.
        c.sacctmgr(["add", "qos", "name=grpburst", "grptres=cpu=2"])
        time.sleep(15)

        script = c.write_file("qos-grpburst.sh", "#!/bin/bash\nsleep 30\n")
        ids = []
        for i in range(3):
            job_id = parse_job_id(
                c.sbatch(["-J", "grpburst", "-N", "1", "-c", "1", "-q", "grpburst", script])
            )
            assert job_id is not None
            ids.append(job_id)

        # Poll for the steady state and assert the cap is never breached: at most
        # two of the three run concurrently, and the surplus shows QOSGrpCpuLimit.
        deadline = time.time() + 40
        running = []
        while time.time() < deadline:
            running = c.running_job_ids_by_name("grpburst")
            assert len(running) <= 2, (
                f"grptres=cpu=2 over-subscribed: {len(running)} jobs running {running}"
            )
            if len(running) == 2:
                break
            time.sleep(2)
        assert len(running) == 2, f"expected 2 jobs running under the cap, got {running}"

        blocked = [j for j in ids if j not in running]
        assert len(blocked) == 1, f"expected exactly one blocked job, got {blocked}"
        assert _reason(c, blocked[0]) == "QOSGrpCpuLimit", (
            f"blocked job {blocked[0]} reason: {_reason(c, blocked[0])!r}"
        )

    def test_a_job_the_partition_can_never_run_reserves_no_grp_node_quota(
        self, accounting_cluster
    ):
        """A job blocked on PartitionTimeLimit must not hold grp node headroom.

        Reported from a production pool sitting at 29 nodes running against a cap
        of 32 while fresh jobs were refused with QOSGrpNodeLimit: a job whose
        --time exceeds the partition MaxTime never starts, but was reserving its
        nodes every scheduling pass.
        """
        c = accounting_cluster
        # The blocked job is never placed, so it needs no node of its own.
        if len(c.node_names) < 2:
            pytest.skip("requires 2 nodes: 1 occupied, 1 that must stay usable")

        c.sacctmgr(["add", "qos", "name=phantomcap", "grptres=node=2"])
        time.sleep(15)

        # The holder outlives every wait below, so its node is never what frees a slot.
        hold = c.write_file("phantom-hold.sh", "#!/bin/bash\nsleep 900\n")
        submitted = []

        def submit(name, minutes):
            job_id = parse_job_id(
                c.sbatch(["-J", name, "-N", "1", "--exclusive", "-t", str(minutes),
                          "-q", "phantomcap", hold])
            )
            assert job_id is not None
            submitted.append(job_id)
            return job_id

        try:
            occupied = submit("ph-hold", 20)
            wait_job_state(c, occupied, "R", timeout=60)

            # Over the partition MaxTime of 24h, so it can never be placed.
            never = submit("ph-never", 1500)
            deadline = time.time() + 60
            while time.time() < deadline:
                if _reason(c, never) == "PartitionTimeLimit":
                    break
                time.sleep(2)
            assert _reason(c, never) == "PartitionTimeLimit", (
                f"fixture needs a partition-blocked job, got {_reason(c, never)!r}"
            )

            # One node running against a cap of two, so this must start. It cannot if
            # the blocked job is still reserving the second slot.
            legit = submit("ph-legit", 20)
            try:
                wait_job_state(c, legit, "R", timeout=90)
            except (AssertionError, TimeoutError) as exc:
                raise AssertionError(
                    f"a job the partition can never run reserved grp node quota: "
                    f"{_reason(c, legit)!r}\n{c.squeue(['-t', 'all', '-o', '%i %j %t %r'])}"
                ) from exc
            assert job_state(c.squeue_all(), occupied) == "R", (
                "the holder ended before ph-legit started, so its start proves nothing"
            )
        finally:
            for job_id in submitted:
                c.scancel(job_id)

    def test_a_job_waiting_for_nodes_holds_no_grp_node_quota_from_one_that_can_start(
        self, accounting_cluster
    ):
        """A job that fits the grp node cap but waits for a busy node must not hold
        the rest of the cap from a lower-priority job that can start now."""
        c = accounting_cluster
        if len(c.node_names) < 2:
            pytest.skip("requires 2 nodes: one busy, one free")
        first, second = c.node_names[0], c.node_names[1]

        c.sacctmgr(["add", "qos", "name=waitcap", "grptres=node=3"])
        time.sleep(15)

        hold = c.write_file("waitcap-hold.sh", "#!/bin/bash\nsleep 900\n")
        submitted = []

        def submit(name, nodes, minutes, nodelist=None):
            args = ["-J", name, "-N", str(nodes), "-n", str(nodes), "--exclusive",
                    "-t", str(minutes), "-q", "waitcap"]
            if nodelist:
                args += ["-w", nodelist]
            job_id = parse_job_id(c.sbatch(args + [hold]))
            assert job_id is not None
            submitted.append(job_id)
            return job_id

        try:
            occupied = submit("wc-hold", 1, 30, first)
            wait_job_state(c, occupied, "R", timeout=60)

            # 1 + 2 nodes fits the cap of 3, but it needs the busy node, so it waits
            # for the holder and is ahead of the next job in priority.
            waiting = submit("wc-wait", 2, 10, f"{first},{second}")
            time.sleep(10)
            assert job_state(c.squeue_all(), waiting) == "PD", (
                f"fixture needs the 2-node job waiting: {_reason(c, waiting)!r}"
            )

            # Short enough to end before the waiting job could start, so only a held
            # claim can stop it.
            legit = submit("wc-legit", 1, 5)
            try:
                wait_job_state(c, legit, "R", timeout=90)
            except (AssertionError, TimeoutError) as exc:
                raise AssertionError(
                    f"a job waiting for nodes held grp node quota: {_reason(c, legit)!r}\n"
                    f"{c.squeue(['-t', 'all', '-o', '%i %j %t %r'])}"
                ) from exc
            assert job_state(c.squeue_all(), occupied) == "R"
            assert job_state(c.squeue_all(), waiting) == "PD", (
                "the waiting job must keep waiting; only its quota claim was released"
            )
        finally:
            for job_id in submitted:
                c.scancel(job_id)

    def test_jobs_queued_for_a_busy_node_hold_no_grp_node_quota_and_the_started_job_does(
        self, accounting_cluster
    ):
        """Jobs pinned to a busy node fit a grp node=1 cap but cannot start, so none of
        them may hold it from a job behind them that can start on a free node. Once that
        job runs it holds the cap, so none of them start when the busy node frees."""
        c = accounting_cluster
        if len(c.node_names) < 2:
            pytest.skip("requires 2 nodes: one busy, one free")
        busy = c.node_names[0]

        c.sacctmgr(["add", "qos", "name=queuecap", "grptres=node=1"])
        time.sleep(15)

        hold = c.write_file("queuecap-hold.sh", "#!/bin/bash\nsleep 900\n")
        submitted = []

        def submit(name, minutes, *flags):
            job_id = parse_job_id(
                c.sbatch(["-J", name, "-N", "1", "--exclusive", "-t", str(minutes), *flags, hold])
            )
            assert job_id is not None
            submitted.append(job_id)
            return job_id

        try:
            # Outside the QOS, so the cap starts empty.
            occupied = submit("qc-hold", 30, "-w", busy)
            wait_job_state(c, occupied, "R", timeout=60)

            pinned = [submit(f"qc-pinned-{i}", 10, "-q", "queuecap", "-w", busy) for i in range(10)]
            free = submit("qc-free", 10, "-q", "queuecap")
            try:
                wait_job_state(c, free, "R", timeout=90)
            except (AssertionError, TimeoutError) as exc:
                raise AssertionError(
                    f"jobs queued for a busy node held grp node quota: {_reason(c, free)!r}\n"
                    f"{c.squeue(['-t', 'all', '-o', '%i %j %t %r'])}"
                ) from exc
            out = c.squeue_all()
            assert job_state(out, occupied) == "R"
            assert all(job_state(out, j) == "PD" for j in pinned), out

            c.scancel(occupied)
            wait_job(c, occupied, timeout=60)
            # Several scheduler passes with the busy node free.
            time.sleep(20)
            out = c.squeue_all()
            assert job_state(out, free) == "R", out
            started = [j for j in pinned if job_state(out, j) != "PD"]
            assert not started, f"grptres=node=1 over-subscribed by pinned jobs {started}\n{out}"
            assert _reason(c, pinned[0]) == "QOSGrpNodeLimit", (
                f"pinned job {pinned[0]} reason: {_reason(c, pinned[0])!r}"
            )
        finally:
            for job_id in submitted:
                c.cli_allow_fail(["scancel", str(job_id)])

    def test_jobs_that_can_both_start_cannot_go_over_the_grp_node_cap_together(
        self, accounting_cluster
    ):
        """Two exclusive 1-node jobs fit the free nodes, but the grp node cap has
        room for one, so the second must pend on QOSGrpNodeLimit."""
        c = accounting_cluster
        if len(c.node_names) < 2:
            pytest.skip("requires 2 free nodes so only the cap can refuse a job")

        c.sacctmgr(["add", "qos", "name=paircap", "grptres=node=1"])
        time.sleep(15)

        hold = c.write_file("paircap-hold.sh", "#!/bin/bash\nsleep 300\n")
        submitted = []
        try:
            for _ in range(2):
                job_id = parse_job_id(
                    c.sbatch(["-J", "paircap", "-N", "1", "--exclusive", "-t", "10",
                              "-q", "paircap", hold])
                )
                assert job_id is not None
                submitted.append(job_id)

            deadline = time.time() + 60
            running = []
            while time.time() < deadline:
                running = c.running_job_ids_by_name("paircap")
                assert len(running) <= 1, (
                    f"grptres=node=1 over-subscribed: {len(running)} jobs running {running}"
                )
                if running:
                    break
                time.sleep(2)
            assert len(running) == 1, f"expected one job running under the cap, got {running}"

            # Hold the window open past several scheduler passes so a later round
            # cannot start the refused job either.
            time.sleep(20)
            running = c.running_job_ids_by_name("paircap")
            assert len(running) == 1, f"grptres=node=1 over-subscribed: {running}"
            blocked = next(j for j in submitted if j not in running)
            assert _reason(c, blocked) == "QOSGrpNodeLimit", (
                f"blocked job {blocked} reason: {_reason(c, blocked)!r}"
            )
        finally:
            for job_id in submitted:
                c.scancel(job_id)

    def test_grp_node_cap_admits_job_packable_onto_already_used_nodes(self, accounting_cluster):
        # A QOS grp node=2 cap is fully occupied by two 1-cpu jobs pinned to
        # two of the three available nodes, each with plenty of spare CPU. A
        # third, unconstrained job under the same QOS must be admitted by
        # packing onto one of the two occupied nodes — not pend on
        # QOSGrpNodeLimit, and not spread onto the untouched third node
        # (which would silently exceed the cap once running).
        c = accounting_cluster
        if len(c.node_names) < 3:
            pytest.skip("requires 3 nodes: 2 to occupy the grp node cap, 1 left idle")
        n0, n1 = c.node_names[0], c.node_names[1]

        c.sacctmgr(["add", "qos", "name=packcap", "grptres=node=2"])
        time.sleep(15)

        hold_script = c.write_file("qos-pack-hold.sh", "#!/bin/bash\nsleep 60\n")
        hold_ids = []
        for node in (n0, n1):
            job_id = parse_job_id(
                c.sbatch(
                    ["-J", "pack-hold", "-N", "1", "-c", "1", "-w", node,
                     "-q", "packcap", hold_script]
                )
            )
            assert job_id is not None
            hold_ids.append(job_id)
        for jid in hold_ids:
            wait_job_state(c, jid, "R", timeout=30)

        pack_script = c.write_file("qos-pack-new.sh", "#!/bin/bash\nsleep 20\n")
        new_id = parse_job_id(
            c.sbatch(["-J", "pack-new", "-N", "1", "-c", "1", "-q", "packcap", pack_script])
        )
        assert new_id is not None

        wait_job_state(c, new_id, "R", timeout=30)
        show = c.scontrol("show", "job", str(new_id))
        # Anchored: ReqNodeList=/ExcNodeList= also contain "NodeList=".
        node_match = re.search(r"(?<![A-Za-z])NodeList=(\S+)", show)
        assert node_match, f"missing NodeList in scontrol output:\n{show}"
        landed_on = node_match.group(1)
        assert landed_on in (n0, n1), (
            f"expected the packable job to land on an already-occupied node "
            f"({n0} or {n1}), not spread to the idle third node; got {landed_on!r}"
        )


# Deadline (1 min) + watchdog tick + SIGTERM grace + reap, with slack. The
# smallest MaxWall is a minute, so this path costs roughly that in wall time.
WALLCAP_FINISH_TIMEOUT = 240


def _wait_time_limit(cluster, job_id: int, timeout: int = 30) -> str:
    """Poll squeue until the job's TIME_LIMIT column is populated, then return it.

    Defaulting runs synchronously at submit, so the row carries its limit the
    first time it is visible. ``-t all`` keeps it readable even if the job has
    already reached a terminal state.
    """
    deadline = time.time() + timeout
    while time.time() < deadline:
        out = cluster.squeue(["-j", str(job_id), "-h", "-o", "%l", "-t", "all"]).strip()
        if out:
            return out
        time.sleep(1)
    raise AssertionError(f"job {job_id} never appeared in squeue within {timeout}s")


class TestQosWallCapDefaulting:
    """A job submitted without --time under a QOS with MaxWall must inherit that
    MaxWall as its limit and actually be killed at the wall, not admitted
    unbounded and left to run forever (the live incident where 31 jobs ran ~6x
    past their cap). The QOS/account wall cap only becomes the default when the
    partition imposes no DefaultTime/MaxTime of its own, so this runs on an
    unbounded partition."""

    @pytest.fixture
    def cluster_config_overrides(self):
        return {
            "partitions": [
                {"name": "default", "state": "UP", "default": True, "nodes": "ALL"}
            ]
        }

    def test_untimed_job_inherits_qos_maxwall_and_is_killed(self, accounting_cluster):
        c = accounting_cluster

        # MaxWall granularity is minutes; 1 is the smallest meaningful cap.
        c.sacctmgr(["add", "qos", "name=wallcap", "maxwall=1"])
        # Wait past the QOS cache refresh floor (10s) so the cap loads before submit.
        time.sleep(15)

        script = c.write_file("wallcap-untimed.sh", "#!/bin/bash\nsleep 600\n")
        job_id = parse_job_id(
            c.sbatch(["-J", "wallcap-untimed", "-N", "1", "-q", "wallcap", script])
        )
        assert job_id is not None

        # Half one: the untimed job inherits MaxWall (1:00) as its limit rather
        # than being admitted UNLIMITED.
        limit = _wait_time_limit(c, job_id)
        assert limit == "1:00", (
            f"untimed job must inherit the QOS MaxWall as its limit, got {limit!r} "
            f"(UNLIMITED means defaulting never fired)"
        )

        # Half two: the wall-clock watchdog actually terminates it at the cap
        # instead of letting the 600s sleep run to completion.
        state = wait_job(c, job_id, timeout=WALLCAP_FINISH_TIMEOUT)
        assert state == "TO", (
            f"a job killed by its inherited wall limit must report TIMEOUT, got "
            f"{state}:\n{c.debug_job(job_id)}"
        )
        show = c.scontrol("show", "job", str(job_id))
        assert "JobState=TIMEOUT" in show, show
        assert "Reason=TimeLimit" in show, show


# The QOS cache refreshes every 10s and the watchdog pass runs every 10s, so a
# changed MaxWall reaches a job's limit within about 20s; the margin covers load.
REAPPLY_TIMEOUT = 75
# Long enough for two full refresh-and-watchdog cycles to have run.
REAPPLY_QUIET_SECS = 45


def _wait_limit(cluster, job_id: int, expected: str, timeout: int = REAPPLY_TIMEOUT) -> str:
    """Poll squeue until the job's limit reads ``expected``; return the last value read."""
    deadline = time.time() + timeout
    seen = ""
    while time.time() < deadline:
        seen = cluster.squeue(["-j", str(job_id), "-h", "-o", "%l", "-t", "all"]).strip()
        if seen == expected:
            break
        time.sleep(3)
    print(f"job {job_id} TimeLimit={seen}")
    return seen


def _assert_limit_holds(cluster, job_id: int, expected: str, secs: int = REAPPLY_QUIET_SECS):
    """The limit reads ``expected`` for the whole window, and the job is still running."""
    deadline = time.time() + secs
    while time.time() < deadline:
        seen = cluster.squeue(["-j", str(job_id), "-h", "-o", "%l", "-t", "all"]).strip()
        assert seen == expected, f"job {job_id} limit moved to {seen!r}, expected {expected!r}"
        time.sleep(5)
    state = cluster.squeue(["-j", str(job_id), "-h", "-o", "%t", "-t", "all"]).strip()
    print(f"job {job_id} TimeLimit={expected} held for {secs}s, state={state}")
    assert state == "R", f"job {job_id} should still be running, got {state!r}"


def _submit_untimed(cluster, name: str, qos: str, sleep_secs: int = 3000) -> int:
    script = cluster.write_file(f"{name}.sh", f"#!/bin/bash\nsleep {sleep_secs}\n")
    job_id = parse_job_id(cluster.sbatch(["-J", name, "-N", "1", "-q", qos, script]))
    assert job_id is not None
    return job_id


class _UnboundedPartition:
    @pytest.fixture
    def cluster_config_overrides(self):
        return {
            "partitions": [
                {"name": "default", "state": "UP", "default": True, "nodes": "ALL"}
            ],
            "scheduler": {"reapply_max_wall": True},
        }


class TestQosMaxWallReapplied(_UnboundedPartition):
    """With ``reapply_max_wall`` on, a changed QOS MaxWall reaches jobs already
    submitted: it lowers a limit the MaxWall supplied, bounds a job that had no
    limit, ends a running job at the new cap, and leaves alone anything a user or
    an operator chose, or any limit it would have to lengthen."""

    def test_lowering_a_qos_maxwall_ends_a_running_untimed_job(self, accounting_cluster):
        c = accounting_cluster
        c.sacctmgr(["add", "qos", "name=wallcap", "maxwall=240"])
        time.sleep(15)

        job_id = _submit_untimed(c, "reapply-untimed", "wallcap")
        assert _wait_time_limit(c, job_id) == "4:00:00"
        wait_job_state(c, job_id, "R", timeout=30)

        c.sacctmgr(["modify", "qos", "name=wallcap", "set", "maxwall=1"])

        limit = _wait_limit(c, job_id, "1:00")
        assert limit == "1:00", (
            f"a running job whose limit came from the QOS MaxWall must follow the "
            f"lowered MaxWall, got {limit!r}"
        )
        state = wait_job(c, job_id, timeout=WALLCAP_FINISH_TIMEOUT)
        show = c.scontrol("show", "job", str(job_id))
        print(f"job {job_id} state={state} reason_timelimit={'Reason=TimeLimit' in show}")
        assert state == "TO", f"expected TIMEOUT at the new cap, got {state}:\n{c.debug_job(job_id)}"
        assert "Reason=TimeLimit" in show, show

    def test_lowering_an_account_maxwall_bounds_a_running_untimed_job(self, accounting_cluster):
        c = accounting_cluster
        user = c.nodes[0].user
        c.sacctmgr(["add", "account", "name=wallacct"])
        c.sacctmgr(["add", "user", f"name={user}", "account=wallacct", "maxwall=240"])
        time.sleep(15)

        script = c.write_file("reapply-acct.sh", "#!/bin/bash\nsleep 3000\n")
        job_id = parse_job_id(
            c.sbatch(["-J", "reapply-acct", "-N", "1", "-A", "wallacct", script])
        )
        assert job_id is not None
        assert _wait_time_limit(c, job_id) == "4:00:00"
        wait_job_state(c, job_id, "R", timeout=30)

        c.sacctmgr(["modify", "user", f"name={user}", "account=wallacct", "set", "maxwall=1"])

        limit = _wait_limit(c, job_id, "1:00")
        assert limit == "1:00", f"a lowered account MaxWall must reach the running job, got {limit!r}"

    def test_a_job_with_no_limit_is_bounded_when_the_qos_gains_a_maxwall(self, accounting_cluster):
        c = accounting_cluster
        c.sacctmgr(["add", "qos", "name=wallcap"])
        time.sleep(15)

        job_id = _submit_untimed(c, "reapply-nolimit", "wallcap")
        assert _wait_time_limit(c, job_id) == "UNLIMITED"
        wait_job_state(c, job_id, "R", timeout=30)

        c.sacctmgr(["modify", "qos", "name=wallcap", "set", "maxwall=1"])

        limit = _wait_limit(c, job_id, "1:00")
        assert limit == "1:00", f"an UNLIMITED job must be bounded by the new MaxWall, got {limit!r}"
        state = wait_job(c, job_id, timeout=WALLCAP_FINISH_TIMEOUT)
        print(f"job {job_id} state={state}")
        assert state == "TO", f"expected TIMEOUT, got {state}:\n{c.debug_job(job_id)}"

    def test_a_held_pending_job_takes_the_lowered_maxwall(self, accounting_cluster):
        c = accounting_cluster
        c.sacctmgr(["add", "qos", "name=wallcap", "maxwall=240"])
        time.sleep(15)

        script = c.write_file("reapply-held.sh", "#!/bin/bash\nsleep 3000\n")
        job_id = parse_job_id(
            c.sbatch(["-J", "reapply-held", "-N", "1", "-q", "wallcap", "-H", script])
        )
        assert job_id is not None
        assert _wait_time_limit(c, job_id) == "4:00:00"

        c.sacctmgr(["modify", "qos", "name=wallcap", "set", "maxwall=1"])

        limit = _wait_limit(c, job_id, "1:00")
        assert limit == "1:00", f"a pending job must take the lowered MaxWall, got {limit!r}"
        state = c.squeue(["-j", str(job_id), "-h", "-o", "%t"]).strip()
        print(f"job {job_id} state={state}")
        assert state == "PD", f"the held job must still be pending, got {state!r}"

    def test_a_requested_or_hand_set_limit_survives_a_lower_maxwall(self, accounting_cluster):
        c = accounting_cluster
        c.sacctmgr(["add", "qos", "name=wallcap", "maxwall=240"])
        time.sleep(15)

        script = c.write_file("reapply-asked.sh", "#!/bin/bash\nsleep 3000\n")
        asked = parse_job_id(
            c.sbatch(["-J", "reapply-asked", "-N", "1", "-q", "wallcap", "-t", "120", script])
        )
        assert asked is not None
        by_hand = _submit_untimed(c, "reapply-byhand", "wallcap")
        assert _wait_time_limit(c, by_hand) == "4:00:00"
        c.scontrol("update", f"JobId={by_hand}", "TimeLimit=03:00:00")
        # The control: a job that does take the lowered cap, so the pass is
        # known to have run while the other two held.
        follows = _submit_untimed(c, "reapply-follows", "wallcap")
        for job_id in (asked, by_hand, follows):
            wait_job_state(c, job_id, "R", timeout=30)

        c.sacctmgr(["modify", "qos", "name=wallcap", "set", "maxwall=1"])

        assert _wait_limit(c, follows, "1:00") == "1:00", "the control job never followed the MaxWall"
        assert _wait_limit(c, asked, "2:00:00") == "2:00:00"
        assert _wait_limit(c, by_hand, "3:00:00") == "3:00:00"
        for job_id in (asked, by_hand):
            state = c.squeue(["-j", str(job_id), "-h", "-o", "%t"]).strip()
            print(f"job {job_id} state={state}")
            assert state == "R", f"job {job_id} must keep running, got {state!r}"

    def test_a_maxwall_that_grows_does_not_lengthen_a_limit(self, accounting_cluster):
        c = accounting_cluster
        c.sacctmgr(["add", "qos", "name=wallcap", "maxwall=240"])
        time.sleep(15)
        job_id = _submit_untimed(c, "reapply-grow", "wallcap")
        assert _wait_time_limit(c, job_id) == "4:00:00"
        wait_job_state(c, job_id, "R", timeout=30)

        c.sacctmgr(["modify", "qos", "name=wallcap", "set", "maxwall=480"])

        _assert_limit_holds(c, job_id, "4:00:00")

    def test_the_lowered_limit_survives_a_controller_restart(self, accounting_cluster):
        c = accounting_cluster
        c.sacctmgr(["add", "qos", "name=wallcap", "maxwall=240"])
        time.sleep(15)
        job_id = _submit_untimed(c, "reapply-restart", "wallcap")
        assert _wait_time_limit(c, job_id) == "4:00:00"
        wait_job_state(c, job_id, "R", timeout=30)
        c.sacctmgr(["modify", "qos", "name=wallcap", "set", "maxwall=30"])
        assert _wait_limit(c, job_id, "30:00") == "30:00"

        # Off for the restart, so only the replicated log can supply 30:00; the
        # job was submitted with 4:00:00.
        c.config_overrides["scheduler"]["reapply_max_wall"] = False
        c._write_config()
        c.restart_controller()

        _assert_limit_holds(c, job_id, "30:00", secs=20)

    def test_a_hand_set_limit_survives_a_controller_restart(self, accounting_cluster):
        c = accounting_cluster
        c.sacctmgr(["add", "qos", "name=wallcap", "maxwall=240"])
        time.sleep(15)
        by_hand = _submit_untimed(c, "reapply-byhand-restart", "wallcap")
        follows = _submit_untimed(c, "reapply-follows-restart", "wallcap")
        for job_id in (by_hand, follows):
            assert _wait_time_limit(c, job_id) == "4:00:00"
            wait_job_state(c, job_id, "R", timeout=30)
        c.scontrol("update", f"JobId={by_hand}", "TimeLimit=03:00:00")
        assert _wait_limit(c, by_hand, "3:00:00") == "3:00:00"

        # A restarted controller rebuilds jobs from the replicated log, as a new
        # leader does, so the override survives only if it went through the log.
        c.restart_controller()
        wait_until(
            lambda: c.sacctmgr(["modify", "qos", "name=wallcap", "set", "maxwall=1"]) or True,
            60,
            desc="accounting back after the restart",
            tolerate=(RuntimeError,),
        )

        assert _wait_limit(c, follows, "1:00") == "1:00", "the control job never followed the MaxWall"
        _assert_limit_holds(c, by_hand, "3:00:00", secs=20)


class TestPartitionQosMaxWallReapplied:
    """A partition QOS MaxWall is one of the caps a job inherits, so lowering it
    reaches a job that took it at submit."""

    @pytest.fixture
    def cluster_config_overrides(self):
        return {
            "partitions": [
                {
                    "name": "default",
                    "state": "UP",
                    "default": True,
                    "nodes": "ALL",
                    "qos": "partcap",
                }
            ],
            "scheduler": {"reapply_max_wall": True},
        }

    def test_lowering_a_partition_qos_maxwall_reaches_a_running_untimed_job(
        self, accounting_cluster
    ):
        c = accounting_cluster
        c.sacctmgr(["add", "qos", "name=partcap", "maxwall=240"])
        time.sleep(15)

        script = c.write_file("reapply-part.sh", "#!/bin/bash\nsleep 3000\n")
        job_id = parse_job_id(c.sbatch(["-J", "reapply-part", "-N", "1", script]))
        assert job_id is not None
        assert _wait_time_limit(c, job_id) == "4:00:00"
        wait_job_state(c, job_id, "R", timeout=30)

        c.sacctmgr(["modify", "qos", "name=partcap", "set", "maxwall=1"])

        limit = _wait_limit(c, job_id, "1:00")
        assert limit == "1:00", f"a lowered partition QOS MaxWall must reach the job, got {limit!r}"


class TestTwoPartitionQosMaxWallReapplied:
    """A job submitted to two partitions answers, once running, only to the QOS
    MaxWall of the partition it was placed in."""

    @pytest.fixture
    def cluster_config_overrides(self):
        return {
            "partitions": [
                {"name": "default", "state": "UP", "default": True, "nodes": "ALL"},
                {"name": "gpu", "state": "UP", "nodes": "ALL", "qos": "gpucap"},
                {"name": "cpu", "state": "UP", "nodes": "ALL", "qos": "cpucap"},
            ],
            "scheduler": {"reapply_max_wall": True},
        }

    def test_only_the_placed_partitions_maxwall_reaches_a_running_job(self, accounting_cluster):
        c = accounting_cluster
        for qos in ("gpucap", "cpucap"):
            c.sacctmgr(["add", "qos", f"name={qos}", "maxwall=240"])
        time.sleep(15)

        script = c.write_file("reapply-two.sh", "#!/bin/bash\nsleep 3000\n")
        job_id = parse_job_id(c.sbatch(["-J", "reapply-two", "-N", "1", "-p", "gpu,cpu", script]))
        assert job_id is not None
        assert _wait_time_limit(c, job_id) == "4:00:00"
        wait_job_state(c, job_id, "R", timeout=30)
        placed = re.search(r"EffectivePartition=(\w+)", c.scontrol("show", "job", str(job_id)))
        assert placed, c.debug_job(job_id)
        placed = placed.group(1)
        other = "cpu" if placed == "gpu" else "gpu"
        print(f"job {job_id} placed in {placed}, other partition {other}")

        c.sacctmgr(["modify", "qos", f"name={other}cap", "set", "maxwall=1"])
        _assert_limit_holds(c, job_id, "4:00:00")

        c.sacctmgr(["modify", "qos", f"name={placed}cap", "set", "maxwall=1"])
        limit = _wait_limit(c, job_id, "1:00")
        assert limit == "1:00", f"the placed partition's lowered MaxWall must reach the job, got {limit!r}"

    def test_a_deleted_placed_partition_leaves_the_other_maxwall_out(self, accounting_cluster):
        c = accounting_cluster
        for qos in ("gpucap", "cpucap"):
            c.sacctmgr(["add", "qos", f"name={qos}", "maxwall=240"])
        time.sleep(15)

        script = c.write_file("reapply-two-deleted.sh", "#!/bin/bash\nsleep 3000\n")
        job_id = parse_job_id(
            c.sbatch(["-J", "reapply-two-deleted", "-N", "1", "-p", "gpu,cpu", script])
        )
        assert job_id is not None
        assert _wait_time_limit(c, job_id) == "4:00:00"
        wait_job_state(c, job_id, "R", timeout=30)
        placed = re.search(r"EffectivePartition=(\w+)", c.scontrol("show", "job", str(job_id)))
        assert placed, c.debug_job(job_id)
        placed = placed.group(1)
        other = "cpu" if placed == "gpu" else "gpu"
        print(f"job {job_id} placed in {placed}, other partition {other}")

        print(c.scontrol("delete-partition", f"--name={placed}"))
        remaining = re.findall(r"PartitionName=(\w+)", c.scontrol("show", "partition"))
        assert placed not in remaining, f"{placed} was not deleted: {remaining}"
        c.sacctmgr(["modify", "qos", f"name={other}cap", "set", "maxwall=1"])

        _assert_limit_holds(c, job_id, "4:00:00")


class TestPartitionMaxTimeWithReapply(_UnboundedPartition):
    """A lowered partition MaxTime keeps a pending job's inherited limit
    schedulable, and leaves a running job's limit alone."""

    def test_a_lowered_max_time_reaches_only_the_pending_job(self, accounting_cluster):
        c = accounting_cluster
        c.sacctmgr(["add", "qos", "name=wallcap", "maxwall=240"])
        time.sleep(15)

        running = _submit_untimed(c, "maxtime-running", "wallcap")
        script = c.write_file("maxtime-pending.sh", "#!/bin/bash\nsleep 3000\n")
        pending = parse_job_id(
            c.sbatch(["-J", "maxtime-pending", "-N", "1", "-q", "wallcap", "-H", script])
        )
        assert pending is not None
        for job_id in (running, pending):
            assert _wait_time_limit(c, job_id) == "4:00:00"
        wait_job_state(c, running, "R", timeout=30)

        c.scontrol("update", "PartitionName=default", "MaxTime=00:30:00")

        assert _wait_limit(c, pending, "30:00") == "30:00", "the pending job must fit the new MaxTime"
        _assert_limit_holds(c, running, "4:00:00")


class TestOwnerLimitReappliedAcrossTheSwitch:
    """An owner's limit set once ``reapply_max_wall`` is on reaches a controller
    rebuilt from the log, even when it shortens a limit an operator raised before
    the switch was on and so never logged."""

    @pytest.fixture
    def cluster_config_overrides(self):
        return {
            "partitions": [
                {"name": "default", "state": "UP", "default": True, "nodes": "ALL"}
            ],
            "scheduler": {"reapply_max_wall": False},
            **AUDIT_READ_AUTH,
        }

    def test_an_owner_shortening_an_unlogged_raise_survives_a_restart(self, accounting_cluster):
        c = accounting_cluster
        c.sacctmgr(["add", "qos", "name=wallcap", "maxwall=60"])
        time.sleep(15)
        job_id = _submit_untimed(c, "owner-shortens", "wallcap")
        assert _wait_time_limit(c, job_id) == "1:00:00"
        wait_job_state(c, job_id, "R", timeout=30)
        c.scontrol("update", f"JobId={job_id}", "TimeLimit=04:00:00")
        assert _wait_limit(c, job_id, "4:00:00") == "4:00:00"

        c.config_overrides["scheduler"]["reapply_max_wall"] = True
        c._write_config()
        c.scontrol("reconfigure")
        owner = c.nodes[0].user
        as_owner = {"SPUR_AUTH_TOKEN": _audit_token(c, owner)}
        c.cli_as_user(
            owner,
            ["scontrol", "update", f"JobId={job_id}", "TimeLimit=03:00:00"],
            extra_env=as_owner,
            check=True,
        )
        assert _wait_limit(c, job_id, "3:00:00") == "3:00:00"
        refused = c.cli_as_user(
            owner, ["scontrol", "update", f"JobId={job_id}", "TimeLimit=05:00:00"], extra_env=as_owner
        )
        assert "only an operator can raise" in refused, f"the update did not run as the owner: {refused!r}"

        # A restarted controller rebuilds jobs from the replicated log, as a new
        # leader does, and so holds the unlogged four hours no more.
        c.restart_controller()

        _assert_limit_holds(c, job_id, "3:00:00", secs=20)


class TestQosMaxWallNotReappliedByDefault:
    """The default keeps the behaviour of earlier releases: a job holds the limit
    it was submitted with when its QOS MaxWall later changes."""

    @pytest.fixture
    def cluster_config_overrides(self):
        return {
            "partitions": [
                {"name": "default", "state": "UP", "default": True, "nodes": "ALL"}
            ]
        }

    def test_a_lowered_maxwall_leaves_a_running_job_alone(self, accounting_cluster):
        c = accounting_cluster
        c.sacctmgr(["add", "qos", "name=wallcap", "maxwall=240"])
        time.sleep(15)
        job_id = _submit_untimed(c, "reapply-off", "wallcap")
        assert _wait_time_limit(c, job_id) == "4:00:00"
        wait_job_state(c, job_id, "R", timeout=30)

        c.sacctmgr(["modify", "qos", "name=wallcap", "set", "maxwall=1"])

        _assert_limit_holds(c, job_id, "4:00:00")

    def test_turning_the_switch_on_with_reconfigure_lowers_the_limit(self, accounting_cluster):
        c = accounting_cluster
        c.sacctmgr(["add", "qos", "name=wallcap", "maxwall=240"])
        time.sleep(15)
        job_id = _submit_untimed(c, "reapply-reconf", "wallcap")
        assert _wait_time_limit(c, job_id) == "4:00:00"
        wait_job_state(c, job_id, "R", timeout=30)
        c.sacctmgr(["modify", "qos", "name=wallcap", "set", "maxwall=1"])
        _assert_limit_holds(c, job_id, "4:00:00", secs=20)

        c.config_overrides.setdefault("scheduler", {})["reapply_max_wall"] = True
        c._write_config()
        c.scontrol("reconfigure")

        limit = _wait_limit(c, job_id, "1:00")
        assert limit == "1:00", f"the switch turned on by reconfigure must reach the job, got {limit!r}"


class TestSacctmgrUserAssociationLimits:
    def test_maxjobs_set_via_add_user_blocks_a_second_job(self, accounting_cluster):
        c = accounting_cluster
        user = c.nodes[0].user

        # `sacctmgr add user ... maxjobs=1` is the real write path this test
        # closes the gap on: previously the only way to set this limit was
        # raw SQL against the associations table.
        c.sacctmgr(["add", "account", "name=assoccap"])
        c.sacctmgr(["add", "user", f"name={user}", "account=assoccap", "maxjobs=1"])
        # Wait past the association cache refresh floor (10s) before
        # submitting, else the job starts before the cap loads.
        time.sleep(15)

        script = c.write_file("assoc-maxjobs.sh", "#!/bin/bash\nsleep 30\n")
        first_id = parse_job_id(
            c.sbatch(["-J", "assoc-first", "-N", "1", "-A", "assoccap", script])
        )
        assert first_id is not None
        wait_job_state(c, first_id, "R", timeout=30)

        second_id = parse_job_id(
            c.sbatch(["-J", "assoc-second", "-N", "1", "-A", "assoccap", script])
        )
        assert second_id is not None

        deadline = time.time() + 30
        reason = ""
        while time.time() < deadline:
            reason = _reason(c, second_id)
            if reason == "AssocMaxJobsLimit":
                break
            time.sleep(2)
        assert reason == "AssocMaxJobsLimit", f"expected AssocMaxJobsLimit, got {reason!r}"


class TestSacctmgrQosAuthorization:
    """A user submitting an explicit --qos outside their association's
    pinned default QOS must be rejected, not silently accepted."""

    def test_submission_rejects_qos_outside_association_default(self, accounting_cluster):
        c = accounting_cluster
        user = c.nodes[0].user

        c.sacctmgr(["add", "qos", "name=authqos"])
        c.sacctmgr(["add", "qos", "name=otherqos"])
        c.sacctmgr(["add", "account", "name=qosauthz"])
        c.sacctmgr(["add", "user", f"name={user}", "account=qosauthz", "defaultqos=authqos"])
        # Wait past the association cache refresh floor (10s) before
        # submitting, else the pinned default hasn't loaded yet.
        time.sleep(15)

        script = c.write_file("qos-authz.sh", "#!/bin/bash\ntrue\n")

        out = c.cli_allow_fail(
            ["sbatch", "-J", "qos-bad", "-N", "1", "-A", "qosauthz", "--qos=otherqos", script]
        )
        assert "not permitted" in out, f"expected an authorization rejection, got {out!r}"

        good_id = parse_job_id(
            c.sbatch(["-J", "qos-good", "-N", "1", "-A", "qosauthz", "--qos=authqos", script])
        )
        assert good_id is not None
        wait_job(c, good_id, timeout=30)

    def test_submission_rejects_borrowing_qos_from_a_different_account(self, accounting_cluster):
        # A user in two accounts, each pinned to its own QOS, must not be
        # able to submit under one account while borrowing the other's QOS.
        c = accounting_cluster
        user = c.nodes[0].user

        c.sacctmgr(["add", "qos", "name=hyperloomqos"])
        c.sacctmgr(["add", "qos", "name=primusqos"])
        c.sacctmgr(["add", "account", "name=hyperloom"])
        c.sacctmgr(["add", "account", "name=primus"])
        c.sacctmgr(["add", "user", f"name={user}", "account=hyperloom", "defaultqos=hyperloomqos"])
        c.sacctmgr(["add", "user", f"name={user}", "account=primus", "defaultqos=primusqos"])
        time.sleep(15)

        script = c.write_file("qos-cross-acct.sh", "#!/bin/bash\ntrue\n")

        out = c.cli_allow_fail(
            [
                "sbatch",
                "-J",
                "qos-borrow",
                "-N",
                "1",
                "-A",
                "hyperloom",
                "--qos=primusqos",
                script,
            ]
        )
        assert "not permitted" in out, f"expected an authorization rejection, got {out!r}"

    def test_submission_allows_any_member_of_the_qos_allow_list(self, accounting_cluster):
        # sacctmgr add/modify user qos=a,b grants a set, not just one pinned
        # default — mirrors Slurm's per-association QOS allow-list.
        c = accounting_cluster
        user = c.nodes[0].user

        c.sacctmgr(["add", "qos", "name=burstqos"])
        c.sacctmgr(["add", "qos", "name=normalqos"])
        c.sacctmgr(["add", "qos", "name=otherqos"])
        c.sacctmgr(["add", "account", "name=qoslist"])
        c.sacctmgr(
            [
                "add",
                "user",
                f"name={user}",
                "account=qoslist",
                "qos=burstqos,normalqos",
                "defaultqos=normalqos",
            ]
        )
        time.sleep(15)

        script = c.write_file("qos-list.sh", "#!/bin/bash\ntrue\n")

        first_id = parse_job_id(
            c.sbatch(["-J", "qos-list-a", "-N", "1", "-A", "qoslist", "--qos=burstqos", script])
        )
        assert first_id is not None
        wait_job(c, first_id, timeout=30)

        second_id = parse_job_id(
            c.sbatch(["-J", "qos-list-b", "-N", "1", "-A", "qoslist", "--qos=normalqos", script])
        )
        assert second_id is not None
        wait_job(c, second_id, timeout=30)

        out = c.cli_allow_fail(
            ["sbatch", "-J", "qos-list-bad", "-N", "1", "-A", "qoslist", "--qos=otherqos", script]
        )
        assert "not permitted" in out, f"expected an authorization rejection, got {out!r}"

    def test_show_user_displays_qos_and_default_qos_columns(self, accounting_cluster):
        c = accounting_cluster
        user = c.nodes[0].user

        c.sacctmgr(["add", "qos", "name=showqosa"])
        c.sacctmgr(["add", "qos", "name=showqosb"])
        c.sacctmgr(["add", "account", "name=showqos"])
        c.sacctmgr(
            [
                "add",
                "user",
                f"name={user}",
                "account=showqos",
                "qos=showqosa,showqosb",
                "defaultqos=showqosb",
            ]
        )

        out = c.sacctmgr(["show", "user"])
        row = next(line for line in out.splitlines() if "showqos" in line and user in line)
        assert "showqosa,showqosb" in row, f"expected the QOS list in the row, got {row!r}"
        assert "showqosb" in row, f"expected the default QOS in the row, got {row!r}"

    def test_modify_user_without_qos_preserves_existing_allow_list(self, accounting_cluster):
        # An unrelated `modify user` must not silently widen access by
        # dropping a previously-granted QOS allow-list/default.
        c = accounting_cluster
        user = c.nodes[0].user

        c.sacctmgr(["add", "qos", "name=keepqosa"])
        c.sacctmgr(["add", "qos", "name=keepqosb"])
        c.sacctmgr(["add", "account", "name=keepqos"])
        c.sacctmgr(
            [
                "add",
                "user",
                f"name={user}",
                "account=keepqos",
                "qos=keepqosa,keepqosb",
                "defaultqos=keepqosa",
            ]
        )

        # Unrelated modify: touches only maxjobs, never mentions qos=/defaultqos=.
        c.sacctmgr(["modify", "user", f"name={user}", "account=keepqos", "set", "maxjobs=5"])

        out = c.sacctmgr(["show", "user"])
        row = next(line for line in out.splitlines() if "keepqos" in line and user in line)
        assert "keepqosa,keepqosb" in row, f"allow-list must survive an unrelated modify, got {row!r}"
        assert "keepqosa" in row, f"default QOS must survive an unrelated modify, got {row!r}"

        time.sleep(15)
        script = c.write_file("qos-preserve.sh", "#!/bin/bash\ntrue\n")
        still_allowed_id = parse_job_id(
            c.sbatch(["-J", "qos-preserve", "-N", "1", "-A", "keepqos", "--qos=keepqosb", script])
        )
        assert still_allowed_id is not None, "keepqosb must still be usable after the unrelated modify"
        wait_job(c, still_allowed_id, timeout=30)

    def test_modify_user_explicit_empty_qos_clears_the_allow_list(self, accounting_cluster):
        # The other half of the preserve-semantics fix: an *explicit* empty
        # qos= must actually clear the allow-list (unlike omitting qos=
        # entirely, which preserves it — see the test above).
        c = accounting_cluster
        user = c.nodes[0].user

        c.sacctmgr(["add", "qos", "name=clearqosa"])
        c.sacctmgr(["add", "qos", "name=clearqosb"])
        c.sacctmgr(["add", "account", "name=clearqos"])
        c.sacctmgr(
            [
                "add",
                "user",
                f"name={user}",
                "account=clearqos",
                "qos=clearqosa,clearqosb",
                "defaultqos=clearqosa",
            ]
        )

        c.sacctmgr(["modify", "user", f"name={user}", "account=clearqos", "set", "qos="])

        out = c.sacctmgr(["show", "user"])
        row = next(line for line in out.splitlines() if "clearqos" in line and user in line)
        assert "clearqosa,clearqosb" not in row, f"allow-list must be cleared, got {row!r}"
        assert "clearqosa" in row, f"pinned default must survive the explicit clear, got {row!r}"

        time.sleep(15)
        script = c.write_file("qos-cleared.sh", "#!/bin/bash\ntrue\n")

        out = c.cli_allow_fail(
            ["sbatch", "-J", "qos-cleared-bad", "-N", "1", "-A", "clearqos", "--qos=clearqosb", script]
        )
        assert "not permitted" in out, f"cleared allow-list member must now be rejected, got {out!r}"

        still_default_id = parse_job_id(
            c.sbatch(["-J", "qos-cleared-ok", "-N", "1", "-A", "clearqos", "--qos=clearqosa", script])
        )
        assert still_default_id is not None, "the pinned default must still be usable"
        wait_job(c, still_default_id, timeout=30)

    def test_stale_association_default_does_not_block_unrelated_explicit_qos(self, accounting_cluster):
        # An association's pinned default can go stale (its QOS deleted
        # cluster-wide) without disturbing authorization for an unrelated,
        # still-valid explicit --qos.
        c = accounting_cluster
        user = c.nodes[0].user

        c.sacctmgr(["add", "qos", "name=stalegoal"])
        c.sacctmgr(["add", "qos", "name=stalesurvivor"])
        c.sacctmgr(["add", "account", "name=staleacct"])
        c.sacctmgr(["add", "user", f"name={user}", "account=staleacct", "defaultqos=stalegoal"])
        c.sacctmgr(["delete", "qos", "name=stalegoal"])
        time.sleep(15)

        script = c.write_file("qos-stale-default.sh", "#!/bin/bash\ntrue\n")
        job_id = parse_job_id(
            c.sbatch(["-J", "qos-stale", "-N", "1", "-A", "staleacct", "--qos=stalesurvivor", script])
        )
        assert job_id is not None, "explicit --qos must succeed despite a stale pinned default"
        wait_job(c, job_id, timeout=30)

    def test_cluster_fallback_qos_withheld_when_outside_association_allow_list(self, accounting_cluster):
        # A restricted association omitting --qos must not silently receive
        # the cluster-wide fallback QOS when that fallback isn't in its
        # allow-list — closes the gap where the fallback chain bypassed
        # per-association authorization entirely.
        c = accounting_cluster
        user = c.nodes[0].user

        c.sacctmgr(["add", "qos", "name=fallbackqos"])
        c.sacctmgr(["add", "qos", "name=restrictedqos"])
        c.sacctmgr(["add", "account", "name=fallbackacct"])
        c.sacctmgr(["add", "user", f"name={user}", "account=fallbackacct", "qos=restrictedqos"])

        deep_merge(c.config_overrides, {"accounting": {"default_qos": "fallbackqos"}})
        c._write_config()
        c.restart_controller()
        time.sleep(15)

        script = c.write_file("qos-fallback-outside.sh", "#!/bin/bash\ntrue\n")
        job_id = parse_job_id(
            c.sbatch(["-J", "qos-fallback", "-N", "1", "-A", "fallbackacct", script])
        )
        assert job_id is not None, "job with no --qos must still be accepted"
        wait_job(c, job_id, timeout=30)

        show = c.scontrol("show", "job", str(job_id))
        assert "QOS=fallbackqos" not in show, (
            f"unauthorized cluster fallback must not be silently granted: {show!r}"
        )

    def test_update_job_qos_rejects_unauthorized_and_account_spoofing(self, accounting_cluster):
        # scontrol update job qos= must enforce the same per-association
        # authorization as submission, including when qos= and account= are
        # changed together to an account the user has no association with
        # (an account-spoofing bypass).
        c = accounting_cluster
        user = c.nodes[0].user

        c.sacctmgr(["add", "qos", "name=updateallowed"])
        c.sacctmgr(["add", "qos", "name=updateforbidden"])
        c.sacctmgr(["add", "account", "name=updateacct"])
        c.sacctmgr(["add", "account", "name=updatestranger"])
        c.sacctmgr(["add", "user", f"name={user}", "account=updateacct", "defaultqos=updateallowed"])
        time.sleep(15)

        script = c.write_file("qos-update.sh", "#!/bin/bash\nsleep 30\n")
        job_id = parse_job_id(
            c.sbatch(["-J", "qos-update", "-N", "1", "-t", "60", "-A", "updateacct", script])
        )
        assert job_id is not None

        out = c.cli_allow_fail(["scontrol", "update", f"jobid={job_id}", "qos=updateforbidden"])
        assert "not permitted" in out, f"expected an authorization rejection, got {out!r}"
        show = c.scontrol("show", "job", str(job_id))
        assert "QOS=updateallowed" in show, f"job QOS must be unchanged after rejected update: {show!r}"

        out = c.cli_allow_fail(
            ["scontrol", "update", f"jobid={job_id}", "qos=updateforbidden", "account=updatestranger"]
        )
        assert "not associated" in out, f"expected a membership rejection, got {out!r}"
        show = c.scontrol("show", "job", str(job_id))
        assert "QOS=updateallowed" in show and "Account=updateacct" in show, (
            f"job must be untouched after a rejected account-spoofing update: {show!r}"
        )

        c.scancel(str(job_id))


class TestSacctmgrDeleteUser:
    """`sacctmgr delete user` deletes the real association rows and reports
    `Done.` only when something changed, `Nothing deleted.` (exit 0) on a no-op."""

    def test_delete_user_removes_association_and_reports_truthfully(self, accounting_cluster):
        c = accounting_cluster
        user = c.nodes[0].user

        c.sacctmgr(["add", "account", "name=delone"])
        c.sacctmgr(["add", "account", "name=deltwo"])
        c.sacctmgr(["add", "user", f"name={user}", "account=delone"])
        c.sacctmgr(["add", "user", f"name={user}", "account=deltwo"])

        out = c.sacctmgr(["delete", "user", f"name={user}", "account=delone"])
        assert "Done." in out, f"a real delete must report Done., got {out!r}"

        shown = c.sacctmgr(["show", "user"])
        rows = [line for line in shown.splitlines() if user in line]
        assert any("deltwo" in line for line in rows), f"deltwo association must survive, got {rows!r}"
        assert not any("delone" in line for line in rows), f"delone association must be gone, got {rows!r}"

        # No account= targets every account; the surviving deltwo row goes too.
        out = c.sacctmgr(["delete", "user", f"name={user}"])
        assert "Done." in out, f"all-account delete must report Done., got {out!r}"
        shown = c.sacctmgr(["show", "user"])
        assert not any(user in line and ("delone" in line or "deltwo" in line)
                       for line in shown.splitlines()), "every association for the user must be gone"

    def test_delete_nonexistent_user_is_a_clean_no_op(self, accounting_cluster):
        # Regression guard: the CLI once printed Done. while nothing was
        # deleted. A no-op must say so and still exit 0 (sacctmgr() raises otherwise).
        c = accounting_cluster
        out = c.sacctmgr(["delete", "user", "name=spur_ghost_user"])
        assert "Nothing deleted." in out, f"a no-op delete must say so, got {out!r}"
        assert "Done." not in out, f"a no-op must not falsely report Done., got {out!r}"


class TestSacctmgrModifyPartialPatch:
    """`sacctmgr modify` restates only the fields it names; every unstated
    field keeps its stored value, and an explicitly empty field clears it.
    Covers accounts and QOS (the user-QOS case is covered by
    TestSacctmgrQosAuthorization)."""

    def _row(self, cluster, entity_show_args, needle):
        out = cluster.sacctmgr(entity_show_args)
        return next(
            (line for line in out.splitlines() if needle in line),
            None,
        )

    def test_modify_account_preserves_unstated_fields_and_clears_explicit(
        self, accounting_cluster
    ):
        c = accounting_cluster
        c.sacctmgr(
            [
                "add",
                "account",
                "name=patchacct",
                "description=PhysicsDept",
                "organization=Science",
                "grptres=cpu=32",
            ]
        )

        # Unrelated modify: only fairshare is restated; grptres/description
        # must survive.
        c.sacctmgr(["modify", "account", "name=patchacct", "set", "fairshare=7"])
        row = self._row(c, ["show", "account"], "patchacct")
        assert row is not None, "patchacct not found after modify"
        assert "cpu=32" in row, f"grptres cleared by an unrelated modify: {row!r}"
        assert "PhysicsDept" in row, f"description cleared by an unrelated modify: {row!r}"
        assert "7" in row.split(), f"fairshare not applied: {row!r}"

        # Explicit empty grptres clears just that field; description survives.
        c.sacctmgr(["modify", "account", "name=patchacct", "set", "grptres="])
        row = self._row(c, ["show", "account"], "patchacct")
        assert row is not None
        assert "cpu=32" not in row, f"explicit grptres= did not clear it: {row!r}"
        assert "PhysicsDept" in row, f"description lost on explicit grptres clear: {row!r}"

    def test_modify_qos_preserves_unstated_limits_and_clears_explicit(
        self, accounting_cluster
    ):
        c = accounting_cluster
        c.sacctmgr(
            [
                "add",
                "qos",
                "name=patchqos",
                "priority=10",
                "grptres=cpu=32",
                "maxwall=30",
            ]
        )

        fmt = "format=Name,Priority,GrpTRES,MaxWall"
        # Unrelated modify: only priority is restated. grptres/maxwall must
        # survive.
        c.sacctmgr(["modify", "qos", "name=patchqos", "set", "priority=99"])
        row = self._row(c, ["show", "qos", fmt], "patchqos")
        assert row is not None, "patchqos not found after modify"
        assert "cpu=32" in row, f"grptres cleared by an unrelated modify: {row!r}"
        assert "30" in row.split(), f"maxwall cleared by an unrelated modify: {row!r}"
        assert "99" in row.split(), f"priority not applied: {row!r}"

        # Explicit empty grptres clears just that field; maxwall/priority stay.
        c.sacctmgr(["modify", "qos", "name=patchqos", "set", "grptres="])
        row = self._row(c, ["show", "qos", fmt], "patchqos")
        assert row is not None
        assert "cpu=32" not in row, f"explicit grptres= did not clear it: {row!r}"
        assert "30" in row.split(), f"maxwall lost on explicit grptres clear: {row!r}"
        assert "99" in row.split(), f"priority lost on explicit grptres clear: {row!r}"


class TestSacctmgrInvalidInput:
    def test_add_qos_with_non_numeric_limit_fails_cleanly(self, accounting_cluster):
        c = accounting_cluster

        # A typo'd numeric limit must be rejected outright, not silently
        # coerced to 0 ("unlimited").
        out = c.cli_allow_fail(["sacctmgr", "add", "qos", "name=badlimit", "maxjobsperuser=abc"])
        assert "maxjobsperuser" in out, f"expected error mentioning maxjobsperuser, got {out!r}"

        show_out = c.sacctmgr(["show", "qos"])
        assert "badlimit" not in show_out, "QOS should not have been created"

    def test_add_qos_with_unit_suffixed_tres_fails_cleanly(self, accounting_cluster):
        c = accounting_cluster

        # Slurm's K/M/G unit-suffix TRES syntax isn't supported; it must be
        # rejected rather than silently dropped into a no-op limit.
        out = c.cli_allow_fail(
            ["sacctmgr", "add", "qos", "name=badtres", "maxtresperjob=mem=1G"]
        )
        assert "mem" in out, f"expected error mentioning the bad TRES token, got {out!r}"

        show_out = c.sacctmgr(["show", "qos"])
        assert "badtres" not in show_out, "QOS should not have been created"


def _parse_txn_rows(out: str, where: str) -> list[dict]:
    """Parse `sacctmgr show txn` rows into column dicts for `where`. Exact
    column matching (anchored on the Action verb, which also skips the
    header/separator) avoids the substring false positives of naive `in` checks."""
    rows = []
    for line in out.splitlines():
        f = line.split()
        if len(f) == 6 and f[1] in ("create", "update", "delete") and f[3] == where:
            rows.append(
                {
                    "id": f[0],
                    "action": f[1],
                    "actor": f[2],
                    "where": f[3],
                    "outcome": f[4],
                    "verified": f[5],
                }
            )
    return rows


def _wait_txn_rows(c, res_name: str, predicate, timeout: int = 60) -> list[dict]:
    """Poll the audit log until some row for `res_name` satisfies `predicate`
    (audit writes are async), then return all parsed rows for the reservation."""
    fmt = "format=ID,Action,Actor,Where,Outcome,Verified"
    where = f"reservation:{res_name}"
    deadline = time.time() + timeout
    last: list[dict] = []
    while time.time() < deadline:
        # Entity= as well as Name=, now that other entities share the log.
        rows = _parse_txn_rows(
            c.sacctmgr(["show", "txn", "Entity=reservation", f"Name={res_name}", fmt]), where
        )
        if any(predicate(r) for r in rows):
            return rows
        last = rows
        time.sleep(2)
    raise TimeoutError(f"txn rows for {res_name} never matched within {timeout}s (last: {last!r})")


class TestReservationAudit:
    """scontrol reservation admin actions are recorded in the accounting txn
    log with the acting user and outcome (create/update/delete + failures)."""

    def test_reservation_actions_recorded_in_txn_log(self, accounting_cluster):
        c = accounting_cluster
        node = c.node_names[0]
        res_name = f"res-audit-{int(time.time())}"

        create_args = [
            "scontrol",
            "create-reservation",
            f"--name={res_name}",
            "--start-time=now",
            "--duration=60",
            f"--nodes={node}",
            "--flags=ignore_jobs",
        ]
        try:
            assert "created" in c.cli_as_user("root", create_args).lower()

            # Duplicate create -> server rejects (AlreadyExists) -> outcome=error,
            # still audited (Spur logs failed attempts, unlike Slurm's txn_table).
            dup = c.cli_as_user("root", create_args)
            assert "created" not in dup.lower(), f"duplicate should fail: {dup}"

            assert "updated" in c.cli_as_user(
                "root",
                ["scontrol", "update-reservation", f"--name={res_name}", "--duration=120"],
            ).lower()

            assert "deleted" in c.cli_as_user(
                "root", ["scontrol", "delete-reservation", res_name]
            ).lower()

            # Delete is the last write, so waiting for it guarantees the earlier
            # create/update rows have landed too.
            rows = _wait_txn_rows(
                c, res_name, lambda r: r["action"] == "delete" and r["outcome"] == "success"
            )

            def has(action, outcome, actor=None):
                return any(
                    r["action"] == action
                    and r["outcome"] == outcome
                    and (actor is None or r["actor"] == actor)
                    for r in rows
                )

            assert has("create", "success", actor="root"), rows
            assert has("create", "error"), rows  # the rejected duplicate
            assert has("update", "success", actor="root"), rows
            assert has("delete", "success", actor="root"), rows
        finally:
            # A leaked reservation fences a node; best-effort cleanup.
            c.cli_as_user("root", ["scontrol", "delete-reservation", res_name])

    def test_denied_reservation_action_recorded(self, accounting_cluster):
        """A non-owner delete is rejected server-side and recorded as
        outcome=denied. Skips unless a privileged non-root identity (one that
        passes the CLI gate yet isn't the owner) can reach the server here."""
        c = accounting_cluster
        submit_user = c.nodes[0].user
        if submit_user == "root":
            pytest.skip("need a non-root SSH user to test a denied action")

        probe = c.cli_as_user("root", ["scontrol", "show", "reservation"])
        if "sudo" in probe.lower() and (
            "password" in probe.lower() or "not allowed" in probe.lower()
        ):
            pytest.skip(f"sudo -u unavailable in this environment: {probe.strip()}")

        node = c.node_names[0]
        res_name = f"res-audit-denied-{int(time.time())}"
        try:
            assert "created" in c.cli_as_user(
                "root",
                [
                    "scontrol",
                    "create-reservation",
                    f"--name={res_name}",
                    "--start-time=now",
                    "--duration=60",
                    f"--nodes={node}",
                    "--flags=ignore_jobs",
                    "--users=testuser",
                ],
            ).lower()

            # Only a server-side ownership denial is audited. If the delete never
            # reaches the server (the CLI privilege gate blocks a non-sudo/wheel
            # user, or sudo -u is unavailable), nothing is written -- so skip.
            del_out = c.cli_as_user(
                submit_user, ["scontrol", "delete-reservation", res_name]
            ).lower()
            if "cannot delete" not in del_out:
                pytest.skip(
                    f"server-side reservation denial not reproducible here: {del_out.strip()}"
                )

            rows = _wait_txn_rows(
                c, res_name, lambda r: r["action"] == "delete" and r["outcome"] == "denied"
            )
            denied = [r for r in rows if r["action"] == "delete" and r["outcome"] == "denied"]
            assert denied, rows
            assert denied[0]["actor"] == submit_user, denied
        finally:
            c.cli_as_user("root", ["scontrol", "delete-reservation", res_name])


class TestSshareAndSreportUnits:
    """Verify sshare and sreport display cpu-seconds, not cpu-hours."""

    def test_sshare_shows_cpu_seconds(self, accounting_cluster):
        c = accounting_cluster
        user = c.nodes[0].user
        c.sacctmgr(["add", "account", "name=unitchk", "fairshare=10"])
        c.sacctmgr(["add", "user", f"name={user}", "account=unitchk"])
        time.sleep(15)

        script = c.write_file("unit-check.sh", "#!/bin/bash\nsleep 10\n")
        job_id = parse_job_id(
            c.sbatch(["-J", "unit-chk", "-N", "1", "-n", "1", "-c", "4",
                      "--account=unitchk", script])
        )
        wait_job(c, job_id, timeout=60)
        time.sleep(15)

        out = c.sshare(["-l"])
        assert "CPURawUsage" in out, f"expected CPURawUsage header: {out}"
        for line in out.splitlines():
            if "unitchk" not in line:
                continue
            # Account row has empty User column; split() collapses it,
            # giving 7 tokens: [name, shares, norm, raw, norm, fair, cpuraw].
            fields = line.split()
            raw_usage = float(fields[3])
            assert raw_usage >= 40, (
                f"RawUsage {raw_usage} too small for a 4-CPU 10s job "
                f"(expected >=40 cpu-seconds): {line}"
            )
            assert raw_usage < 40 * 3600, (
                f"RawUsage {raw_usage} looks like cpu-hours, not "
                f"cpu-seconds: {line}"
            )
            break
        else:
            pytest.fail(f"unitchk account not found in sshare output: {out}")

    def test_sreport_shows_cpu_seconds(self, accounting_cluster):
        c = accounting_cluster
        out = c.sreport(["cluster", "AccountUtilizationByUser"])
        assert "CPU Seconds" in out, f"expected 'CPU Seconds' header: {out}"


def _wait_entity_rows(c, entity: str, name: str, fields: str, predicate,
                      timeout: int = 60) -> list[list[str]]:
    """Poll the audit log for `entity:name` until some row satisfies `predicate`.

    Pipe-delimited because Info is JSON containing spaces, which column
    splitting would tear apart. `fields` must start with Action.
    """
    width = len(fields.split(","))
    deadline = time.time() + timeout
    last: list[list[str]] = []
    while time.time() < deadline:
        out = c.sacctmgr(
            ["-P", "show", "txn", f"Entity={entity}", f"Name={name}", f"format={fields}"]
        )
        rows = [
            parts
            for line in out.splitlines()
            if len(parts := line.split("|")) == width
            and parts[0] in ("create", "update", "delete")
        ]
        if any(predicate(r) for r in rows):
            return rows
        last = rows
        time.sleep(2)
    raise TimeoutError(f"no {entity}:{name} row matched within {timeout}s (last: {last!r})")


def _delimited_txn_rows(c, node: str, fields: str) -> list[list[str]]:
    """Rows for a node. Delimited rather than column-aligned because an
    unauthenticated `UpdateNode` leaves Actor empty, which splitting would lose."""
    out = c.sacctmgr(["-P", "show", "txn", "Entity=node", f"Name={node}", f"format={fields}"])
    rows = []
    for line in out.splitlines():
        parts = line.split("|")
        if len(parts) == len(fields.split(",")) and parts[0] in ("create", "update", "delete"):
            rows.append(parts)
    return rows


class TestNodeAudit:
    """Node state changes are audited, which is the question the audit log was
    built to answer: who drained this node, and when."""

    def test_drain_recorded_in_txn_log(self, accounting_cluster):
        c = accounting_cluster
        node = c.node_names[0]
        reason = f"e2e-drain-{int(time.time())}"

        try:
            c.cli_as_user(
                "root",
                ["scontrol", "update", f"NodeName={node}", "State=DRAIN", f"Reason={reason}"],
            )

            # Audit writes are async, so poll for the row rather than racing it.
            deadline = time.time() + 60
            rows: list[list[str]] = []
            while time.time() < deadline:
                rows = _delimited_txn_rows(c, node, "Action,Where,Outcome,Peer,Info")
                if any(r[0] == "update" and r[2] == "success" for r in rows):
                    break
                time.sleep(2)

            drained = [r for r in rows if r[0] == "update" and r[2] == "success"]
            assert drained, f"no successful node update recorded: {rows}"
            _action, where, _outcome, peer, info = drained[0]
            assert where == f"node:{node}", drained
            assert reason in info, f"the requested reason must be captured: {info}"
            # No jwt_key here and no user field on UpdateNode, so the peer
            # address is the only attribution left — which is why it exists.
            assert peer, f"an unauthenticated action must still record a peer: {drained[0]}"

            # The node record's own attribution and the audit log must agree.
            assert reason in c.cli(["sinfo", "-R"]), "sinfo -R should show the drain reason"
        finally:
            # Leaving a node drained would starve every later test.
            c.cli_as_user("root", ["scontrol", "update", f"NodeName={node}", "State=RESUME"])


class TestAccountingEntityAudit:
    """`sacctmgr add` and `modify` reach one upsert RPC, so only the write knows
    which verb happened. Before this was fixed a modify logged as a create with
    no target, which reads as a different action against an unknown object."""

    def test_qos_add_modify_delete_are_named_and_distinguished(self, accounting_cluster):
        c = accounting_cluster
        qos = f"auditqos{int(time.time())}"

        try:
            c.sacctmgr(["-i", "add", "qos", f"name={qos}", "maxwall=60"])
            c.sacctmgr(["-i", "modify", "qos", f"name={qos}", "set", "maxwall=120"])
            c.sacctmgr(["-i", "delete", "qos", f"name={qos}"])

            # Delete is the last write, so its row implies the earlier two landed.
            rows = _wait_entity_rows(
                c, "qos", qos, "Action,Where,Outcome,Info",
                lambda r: r[0] == "delete" and r[2] == "success",
            )
            by_action = {r[0]: r for r in rows if r[2] == "success"}

            assert set(by_action) == {"create", "update", "delete"}, rows
            for action, row in by_action.items():
                assert row[1] == f"qos:{qos}", f"{action} must name the qos: {row}"

            # The modify is a real SQL UPDATE, so the row carries both sides —
            # this is what answers "what was the wall time before?".
            info = by_action["update"][3]
            assert '"max_wall_min":{"from":60,"to":120}' in info.replace(" ", ""), (
                f"the update must record old and new: {info}"
            )
            # An insert has no prior value, so it carries no diff.
            assert "changed" not in by_action["create"][3], by_action["create"]
        finally:
            c.cli_allow_fail(["sacctmgr", "-i", "delete", "qos", f"name={qos}"])

    def test_account_modify_is_not_recorded_as_a_creation(self, accounting_cluster):
        c = accounting_cluster
        account = f"auditacct{int(time.time())}"

        try:
            c.sacctmgr(["-i", "add", "account", f"name={account}", "description=first"])
            # Same verb as the add, against a row that now exists.
            c.sacctmgr(["-i", "add", "account", f"name={account}", "description=second"])

            rows = _wait_entity_rows(
                c, "account", account, "Action,Where,Outcome,Info",
                lambda r: r[0] == "update" and r[2] == "success",
            )
            creates = [r for r in rows if r[0] == "create" and r[2] == "success"]
            updates = [r for r in rows if r[0] == "update" and r[2] == "success"]

            assert len(creates) == 1, f"only the first add created the account: {rows}"
            assert updates, f"the second add modified it and must say so: {rows}"
            assert "second" in updates[0][3], updates
            assert updates[0][1] == f"account:{account}", updates
        finally:
            c.cli_allow_fail(["sacctmgr", "-i", "delete", "account", f"name={account}"])


class TestJobAudit:
    """A job's id is its only name, and it is assigned by the submission being
    audited — so the row has to be annotated after the job is created."""

    def test_submit_and_cancel_name_the_job_id(self, accounting_cluster):
        c = accounting_cluster
        script = c.write_file("audit-job.sh", "#!/bin/bash\nsleep 120\n")
        job_id = parse_job_id(c.sbatch(["-J", "audit-job", "-N", "1", script]))
        assert job_id, "sbatch must return a job id"

        c.cli(["scancel", str(job_id)])

        rows = _wait_entity_rows(
            c, "job", str(job_id), "Action,Where,Outcome,Info",
            lambda r: r[0] == "delete" and r[2] == "success",
        )
        by_action = {r[0]: r for r in rows if r[2] == "success"}

        assert "create" in by_action, f"the submission must be audited: {rows}"
        for action, row in by_action.items():
            assert row[1] == f"job:{job_id}", f"{action} must name the job id: {row}"
        assert "audit-job" in by_action["create"][3], (
            f"the submission should record what was asked for: {by_action['create']}"
        )


# Groups stay unset so role resolution never needs NSS on the test nodes.
AUDIT_READ_AUTH = {
    "auth": {
        "plugin": "jwt",
        "jwt_key": "e2e-audit-read-key",
        "cluster_admins": ["root"],
    },
}


def _audit_token(c, user: str) -> str:
    out = c.cli(
        ["spur", "token", "user", f"--user={user}", f"--config={c.etc_dir}/spur.conf"]
    )
    token = out.strip().split("\n")[0]
    assert token.count(".") == 2, f"unexpected token format: {out}"
    return token


class TestAuditReadAuthorization:
    """The log carries every user's actions and the addresses they came from,
    so reading it is Operator-or-above, as Slurm restricts `show transaction`."""

    @pytest.fixture
    def cluster_config_overrides(self):
        return AUDIT_READ_AUTH

    def test_identified_non_admin_cannot_read_the_log(self, accounting_cluster):
        c = accounting_cluster
        login = c.nodes[0].user

        admin = c.cli_as_user(
            login,
            ["sacctmgr", "show", "txn", "limit=1"],
            extra_env={"SPUR_AUTH_TOKEN": _audit_token(c, "root")},
        )
        assert "requires cluster operator" not in admin.lower(), (
            f"a cluster admin must still be able to read the log: {admin}"
        )

        # Same command, a token for a user bound to no role.
        denied = c.cli_as_user(
            login,
            ["sacctmgr", "show", "txn", "limit=1"],
            extra_env={"SPUR_AUTH_TOKEN": _audit_token(c, login)},
        )
        assert "requires cluster operator or administrator" in denied.lower(), (
            f"an identified non-admin must be refused: {denied}"
        )


class TestShowAssociation:
    """`sacctmgr show association` must render the association rows that exist,
    not an empty table under the header."""

    def test_show_association_lists_existing_rows(self, accounting_cluster):
        c = accounting_cluster
        c.sacctmgr(["-i", "add", "account", "name=carbonara"])
        c.sacctmgr(["-i", "add", "account", "name=aac"])
        c.sacctmgr(["-i", "add", "qos", "name=blocked"])
        c.sacctmgr(["-i", "add", "qos", "name=normal"])
        c.sacctmgr(
            ["-i", "add", "user", "name=amd", "account=carbonara",
             "defaultqos=blocked", "qos=blocked"]
        )
        c.sacctmgr(
            ["-i", "add", "user", "name=amd", "account=aac",
             "defaultqos=normal", "qos=normal"]
        )

        out = c.sacctmgr(["show", "association"])

        # The header alone is not enough: the bug was a header with no rows.
        assert "User" in out and "Account" in out, f"missing header: {out}"
        data_lines = [
            ln for ln in out.splitlines()
            if "amd" in ln and ("carbonara" in ln or "aac" in ln)
        ]
        assert len(data_lines) == 2, (
            f"expected both associations to be listed, got:\n{out}"
        )
        # The Default column carries each association's default QOS.
        joined = "\n".join(data_lines)
        assert "blocked" in joined and "normal" in joined, (
            f"association rows must carry their default QOS:\n{out}"
        )

    def test_show_association_filters_by_user(self, accounting_cluster):
        c = accounting_cluster
        c.sacctmgr(["-i", "add", "account", "name=physics"])
        c.sacctmgr(["-i", "add", "user", "name=alice", "account=physics"])
        c.sacctmgr(["-i", "add", "user", "name=bob", "account=physics"])

        only_alice = c.sacctmgr(["show", "association", "user=alice"])
        rows = [ln for ln in only_alice.splitlines() if "physics" in ln]
        assert any("alice" in ln for ln in rows), f"alice missing: {only_alice}"
        assert not any("bob" in ln for ln in rows), (
            f"user=alice filter must exclude bob: {only_alice}"
        )

    def test_account_qos_shows_without_users_and_users_inherit_it(self, accounting_cluster):
        c = accounting_cluster
        c.sacctmgr(["-i", "add", "qos", "name=amd-collectives-qos"])
        c.sacctmgr(["-i", "add", "qos", "name=amd-burst-qos"])
        c.sacctmgr(["-i", "add", "account", "name=amd-collectives"])
        c.sacctmgr(
            ["-i", "modify", "account", "name=amd-collectives", "set",
             "qos=amd-collectives-qos,amd-burst-qos"]
        )

        # The account itself is a row, even before any user is added.
        assoc = c.sacctmgr(["show", "association", "account=amd-collectives"])
        assert "amd-collectives-qos,amd-burst-qos" in assoc, (
            f"account QOS missing from show association:\n{assoc}"
        )

        c.sacctmgr(["-i", "add", "user", "name=aliceacctqos", "account=amd-collectives"])
        shown = c.sacctmgr(["show", "user", "user=aliceacctqos"])
        alice = next(ln for ln in shown.splitlines() if "aliceacctqos" in ln)
        assert "amd-collectives-qos,amd-burst-qos" in alice, (
            f"user with no qos= must show the account list:\n{shown}"
        )

        c.sacctmgr(
            ["-i", "modify", "user", "name=aliceacctqos", "account=amd-collectives",
             "set", "qos=amd-burst-qos"]
        )
        shown = c.sacctmgr(["show", "user", "user=aliceacctqos"])
        alice = next(ln for ln in shown.splitlines() if "aliceacctqos" in ln)
        assert "amd-burst-qos" in alice, f"user qos= must be kept:\n{shown}"
        assert "amd-collectives-qos" not in alice, (
            f"user qos= must replace the account list:\n{shown}"
        )


class TestSacctmgrHelpFields:
    """`sacctmgr --help` must name the valid key=value fields per entity instead
    of forcing a trial-and-error probe."""

    def test_add_help_lists_fields(self, accounting_cluster):
        c = accounting_cluster
        out = c.sacctmgr(["add", "account", "--help"])
        assert "Fields (key=value)" in out, f"help lists no fields: {out}"
        assert "fairshare" in out, f"account fields missing fairshare: {out}"

    def test_show_help_lists_filters(self, accounting_cluster):
        c = accounting_cluster
        out = c.sacctmgr(["show", "--help"])
        assert "Filters (key=value)" in out, f"show help lists no filters: {out}"
        assert "association" in out, f"show help omits association entity: {out}"


# ---------------------------------------------------------------------------
# TRES Billing Weights — rawusage management, weighted sshare, show config
# ---------------------------------------------------------------------------


class TestModifyUsage:
    """sacctmgr modify user/account set rawusage=N: set, reset, subtract."""

    def _setup_users(self, c):
        c.sacctmgr(["add", "account", "name=testacct", "description=e2e"])
        c.sacctmgr(["add", "user", "name=alice", "account=testacct"])
        c.sacctmgr(["add", "user", "name=bob", "account=testacct"])

    def test_set_and_reset_rawusage(self, accounting_cluster):
        c = accounting_cluster
        self._setup_users(c)
        out = c.sacctmgr(["modify", "user", "name=alice", "account=testacct", "set", "rawusage=50000"])
        assert "RawUsage set to 50000" in out
        out = c.sacctmgr(["modify", "user", "name=alice", "account=testacct", "set", "rawusage=0"])
        assert "RawUsage set to 0" in out

    def test_subtract_rawusage(self, accounting_cluster):
        c = accounting_cluster
        self._setup_users(c)
        c.sacctmgr(["modify", "user", "name=bob", "account=testacct", "set", "rawusage=100000"])
        out = c.sacctmgr(["modify", "user", "name=bob", "account=testacct", "set", "rawusage=-50000"])
        assert "RawUsage set to -50000" in out

    def test_account_level_reset(self, accounting_cluster):
        c = accounting_cluster
        self._setup_users(c)
        c.sacctmgr(["modify", "user", "name=alice", "account=testacct", "set", "rawusage=50000"])
        c.sacctmgr(["modify", "user", "name=bob", "account=testacct", "set", "rawusage=50000"])
        out = c.sacctmgr(["modify", "account", "name=testacct", "set", "rawusage=0"])
        assert "RawUsage set to 0" in out

    def test_nonexistent_association_rejected(self, accounting_cluster):
        c = accounting_cluster
        out = c.cli_allow_fail(
            ["spur", "sacctmgr", "modify", "user", "name=ghost", "account=nope", "set", "rawusage=1000"]
        )
        assert "not found" in out.lower() or "no association" in out.lower(), (
            f"expected NOT_FOUND for nonexistent association: {out}"
        )

    def test_add_with_rawusage_rejected(self, accounting_cluster):
        c = accounting_cluster
        c.sacctmgr(["add", "account", "name=rejectacct", "description=e2e"])
        out = c.cli_allow_fail(
            ["spur", "sacctmgr", "add", "user", "name=nobody", "account=rejectacct", "rawusage=50000"]
        )
        assert "rawusage cannot be set during add" in out.lower() or "modify" in out.lower(), (
            f"expected rejection for rawusage on add: {out}"
        )

    def test_user_without_account_rejected(self, accounting_cluster):
        c = accounting_cluster
        out = c.cli_allow_fail(
            ["spur", "sacctmgr", "modify", "user", "name=alice", "set", "rawusage=0"]
        )
        assert "account" in out.lower(), (
            f"expected account= required error: {out}"
        )


class TestSshareWeightedDisplay:
    """sshare displays weighted RawUsage when billing weights are configured."""

    def test_sshare_shows_user_after_modify(self, accounting_cluster):
        c = accounting_cluster
        c.sacctmgr(["add", "account", "name=shareacct", "description=e2e"])
        c.sacctmgr(["add", "user", "name=alice", "account=shareacct"])
        c.sacctmgr(["add", "user", "name=bob", "account=shareacct"])
        c.sacctmgr(["modify", "user", "name=alice", "account=shareacct", "set", "rawusage=10000"])
        out = c.sshare([])
        assert "alice" in out, f"sshare output missing alice: {out}"
        assert "bob" in out, f"sshare output missing bob: {out}"
        for line in out.splitlines():
            if "alice" in line:
                assert "10.000" not in line, (
                    f"alice should not have max fairshare after rawusage=10000: {line}"
                )
                break

    def test_sshare_long_shows_cpu_gpu_columns(self, accounting_cluster):
        c = accounting_cluster
        c.sacctmgr(["add", "account", "name=longacct", "description=e2e"])
        c.sacctmgr(["add", "user", "name=bob", "account=longacct"])
        c.sacctmgr(["modify", "user", "name=bob", "account=longacct", "set", "rawusage=5000"])
        out = c.sshare(["-l"])
        assert "CPURawUsage" in out, f"sshare -l missing CPURawUsage column: {out}"
        assert "GPURawUsage" in out, f"sshare -l missing GPURawUsage column: {out}"


class TestScontrolBillingConfig:
    """scontrol show config exposes TRESBillingWeights when configured."""

    def test_show_config_has_cluster_name(self, accounting_cluster):
        c = accounting_cluster
        out = c.scontrol("show", "config")
        assert "ClusterName" in out, (
            f"scontrol show config missing ClusterName: {out}"
        )

    def test_show_config_omits_billing_weights_when_unset(self, accounting_cluster):
        c = accounting_cluster
        out = c.scontrol("show", "config")
        assert "TRESBillingWeights" not in out, (
            f"TRESBillingWeights should be absent with default config: {out}"
        )
