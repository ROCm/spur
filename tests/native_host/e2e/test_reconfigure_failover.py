# Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
# SPDX-License-Identifier: Apache-2.0

"""Settings applied with ``scontrol reconfigure`` must survive a leader change.
Only the leader's file is edited, so a follower can learn them only through Raft."""

import re

from cluster import log_tail_is_leader, parse_job_id, wait_job, wait_until

CAPPED_CPUS = 1
NEW_LEADER_TIMEOUT_SECS = 60
APPLY_TIMEOUT_SECS = 30
# Longer than the harness partition's 24h max_time.
OVER_LIMIT_MINUTES = "1500"
APPLIED_LINE = "applied the live settings saved by"
OVERRIDDEN_LINE = "differ from those saved"
KARMA_ROUTE = "http://127.0.0.1:6822/metrics/jobs-users-accts"
HOOK_LUA = """\
function slurm_job_submit(job_desc, submit_uid)
  job_desc.comment = 'reconfigured-hook'
  return slurm.SUCCESS
end
"""


def _leader(cluster) -> int:
    cluster._wait_leader_elected()
    leader = cluster._current_raft_leader()
    assert leader is not None, "no stable leader"
    return leader


def _followers(cluster, leader: int) -> list[int]:
    return [i for i in range(cluster.ha_controller_count) if i != leader]


def _reconfigure_from(cluster, leader: int, overrides: dict):
    """Edit only the leader's spur.conf, then reconfigure."""
    cluster.rewrite_ha_controller_config(leader, overrides)
    cluster.scontrol("reconfigure")


def _kill_leader(cluster, leader: int) -> int:
    """Kill the leader and return the controller that takes over."""
    others = _followers(cluster, leader)
    log_lens = {i: len(cluster.spurctld_log(i)) for i in others}
    cluster.signal_controller(leader, "KILL")

    def new_leader():
        for i in others:
            if log_tail_is_leader(cluster.spurctld_log(i)[log_lens[i]:]):
                return i + 1
        return None

    return wait_until(
        new_leader,
        timeout_s=NEW_LEADER_TIMEOUT_SECS,
        interval_s=1,
        desc="a follower to take over after the leader was killed",
    ) - 1


def _applied_count(cluster, index: int) -> int:
    return cluster.spurctld_log(index).count(APPLIED_LINE)


def _wait_applied(cluster, indices: list[int], count: int):
    wait_until(
        lambda: all(_applied_count(cluster, i) >= count for i in indices),
        timeout_s=APPLY_TIMEOUT_SECS,
        interval_s=1,
        desc=f"controllers {indices} to apply the saved settings",
    )


def _wait_logged(cluster, index: int, line: str):
    """File checks run after the entry is applied, so their log lines follow it."""
    wait_until(
        lambda: line in cluster.spurctld_log(index),
        timeout_s=APPLY_TIMEOUT_SECS,
        interval_s=1,
        desc=f"controller {index} to log {line!r}",
    )


def _karma_route(cluster, index: int) -> tuple[str, str]:
    """HTTP status and body of the karma route as this controller answers it."""
    out = cluster.nodes[index].exec_allow_fail(
        f"curl -s -m 10 -w '\\n%{{http_code}}' {KARMA_ROUTE}"
    )
    body, _, status = out.rpartition("\n")
    return status.strip(), body


def _wait_karma_enabled(cluster, follower: int):
    """A follower with the flag on refuses as a non-leader; with it off, as disabled."""
    wait_until(
        lambda: _karma_route(cluster, follower)[0] == "503",
        timeout_s=APPLY_TIMEOUT_SECS,
        interval_s=1,
        desc=f"controller {follower} to enable karma metrics",
    )


def _cpu_tot(cluster, node_name: str) -> int | None:
    match = re.search(r"CPUTot=(\d+)", cluster.scontrol_show_node(node_name))
    return int(match.group(1)) if match else None


def _capped_nodes(cluster) -> list[dict]:
    return [
        {"names": name, "cpus": CAPPED_CPUS, "memory_mb": 262144}
        for name in cluster.node_names
    ]


def _submit(cluster, name: str, *extra: str) -> str:
    script = cluster.write_file(f"{name}.sh", "#!/bin/bash\ntrue\n")
    return cluster.cli_allow_fail(["sbatch", "-J", name, "-N", "1", *extra, script])


class TestReconfigureFailover:
    def test_node_cap_and_admission_policy_survive_a_leader_change(self, ha_cluster):
        cluster = ha_cluster
        target = cluster.node_names[0]
        leader = _leader(cluster)
        before = _cpu_tot(cluster, target)
        assert before is not None and before > CAPPED_CPUS, f"CPUTot={before}"
        accepted = parse_job_id(_submit(cluster, "over-before", "-t", OVER_LIMIT_MINUTES))
        assert accepted is not None, "an over-limit job is admitted before the change"
        cluster.cli(["scancel", str(accepted)])

        hook = cluster.write_file(
            "hooks/job_submit.lua", HOOK_LUA, all_nodes=True, executable=False
        )
        _reconfigure_from(
            cluster,
            leader,
            {
                "nodes": _capped_nodes(cluster),
                "scheduler": {"enforce_part_limits": "ALL"},
                "hooks": {"job_submit_lua": hook},
            },
        )
        assert _cpu_tot(cluster, target) == CAPPED_CPUS
        _kill_leader(cluster, leader)

        # The first read can land mid-election; only an answer counts.
        after = wait_until(
            lambda: _cpu_tot(cluster, target),
            timeout_s=NEW_LEADER_TIMEOUT_SECS,
            interval_s=1,
            desc="the new leader to answer scontrol show node",
            tolerate=(Exception,),
        )
        assert after == CAPPED_CPUS, f"the CPU cap was lost on the leader change: {after}"
        rejected = _submit(cluster, "over-after", "-t", OVER_LIMIT_MINUTES)
        assert parse_job_id(rejected) is None and "MaxTime" in rejected, (
            f"enforce_part_limits was lost on the leader change:\n{rejected}"
        )
        job_id = parse_job_id(_submit(cluster, "hooked"))
        assert job_id is not None
        detail = cluster.scontrol("show", "job", str(job_id))
        assert "reconfigured-hook" in detail, f"the submit hook was lost:\n{detail}"

    def test_karma_enablement_survives_a_leader_change(self, ha_cluster):
        cluster = ha_cluster
        leader = _leader(cluster)
        status, body = _karma_route(cluster, leader)
        assert status == "404" and "high_cardinality" in body, (status, body)

        _reconfigure_from(cluster, leader, {"metrics": {"high_cardinality": True}})
        assert _karma_route(cluster, leader)[0] == "200"
        for follower in _followers(cluster, leader):
            _wait_karma_enabled(cluster, follower)
            # Its own file still has the flag off, which it must say.
            _wait_logged(cluster, follower, OVERRIDDEN_LINE)

        new_leader = _kill_leader(cluster, leader)
        user = cluster.nodes[0].user or "root"
        counter = re.compile(
            rf'^spur_karma_jobs_submitted_total\{{username="{re.escape(user)}"\}}\s+(\S+)',
            re.MULTILINE,
        )

        # A new leader zeroes the counters on its first scheduler pass, so a job
        # submitted before that pass is not counted; submit until one is.
        def counted_submission():
            job_id = parse_job_id(_submit(cluster, "karma-after"))
            if job_id is None:
                return None
            wait_job(cluster, job_id, timeout=60)
            status, body = _karma_route(cluster, new_leader)
            assert status == "200", f"karma metrics were lost on the leader change: {body}"
            match = counter.search(body)
            return match if match and float(match.group(1)) >= 1 else None

        wait_until(
            counted_submission,
            timeout_s=NEW_LEADER_TIMEOUT_SECS,
            interval_s=2,
            desc="the new leader to count a submission in its karma metrics",
        )

    def test_restarted_controller_keeps_the_saved_settings(self, ha_cluster):
        cluster = ha_cluster
        leader = _leader(cluster)
        stale = _followers(cluster, leader)[0]
        _reconfigure_from(cluster, leader, {"metrics": {"high_cardinality": True}})
        _wait_applied(cluster, [stale], 1)

        # Its own file still has the flag off, and the restart starts a new log.
        cluster.restart_ha_controller(stale)
        _wait_applied(cluster, [stale], 1)

        assert _karma_route(cluster, stale)[0] == "503", (
            "a restart on a stale spur.conf dropped the saved settings"
        )
        _wait_logged(cluster, stale, OVERRIDDEN_LINE)

    def test_unchanged_reconfigure_writes_nothing_to_followers(self, ha_cluster):
        cluster = ha_cluster
        leader = _leader(cluster)
        followers = _followers(cluster, leader)

        cluster.scontrol("reconfigure")
        _wait_applied(cluster, followers, 1)
        cluster.scontrol("reconfigure")
        _reconfigure_from(cluster, leader, {"metrics": {"high_cardinality": True}})
        # Entries apply in order: once the last one is in force, any earlier one was counted.
        for follower in followers:
            _wait_karma_enabled(cluster, follower)

        assert [_applied_count(cluster, i) for i in followers] == [2, 2]

    def test_controller_without_the_hook_script_stays_up_and_refuses_jobs(self, ha_cluster):
        cluster = ha_cluster
        leader = _leader(cluster)
        followers = _followers(cluster, leader)
        hook = f"{cluster.remote_dir}/hooks/leader-only.lua"
        cluster.nodes[leader].exec(f"mkdir -p '{cluster.remote_dir}/hooks'")
        cluster.nodes[leader].write_file(hook, HOOK_LUA, mode=0o644)

        _reconfigure_from(cluster, leader, {"hooks": {"job_submit_lua": hook}})
        _wait_applied(cluster, followers, 1)
        for follower in followers:
            _wait_logged(cluster, follower, "saved submit hook is not usable")
        assert parse_job_id(_submit(cluster, "hooked")) is not None

        _kill_leader(cluster, leader)

        def refusal():
            out = _submit(cluster, "no-hook")
            return out if "hook" in out else None

        refused = wait_until(
            refusal,
            timeout_s=NEW_LEADER_TIMEOUT_SECS,
            interval_s=2,
            desc="the new leader to refuse a job for the missing hook script",
        )
        assert parse_job_id(refused) is None, refused
