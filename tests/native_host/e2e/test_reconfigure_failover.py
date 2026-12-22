# Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
# SPDX-License-Identifier: Apache-2.0

"""Settings applied with ``scontrol reconfigure`` must survive a leader change.
Only the leader's file is edited, so a follower can learn them only through Raft."""

import re

from cluster import log_tail_is_leader, wait_until

CAPPED_CPUS = 1
NEW_LEADER_TIMEOUT_SECS = 60


def _cpu_tot(cluster, node_name: str) -> int | None:
    match = re.search(r"CPUTot=(\d+)", cluster.scontrol_show_node(node_name))
    return int(match.group(1)) if match else None


def _lower_cpu_caps_on(cluster, controller: int):
    node = cluster.nodes[controller]
    path = f"{cluster.etc_dir}/spur.conf"
    before = node.read_file(path)
    after = re.sub(r"\bcpus = \d+", f"cpus = {CAPPED_CPUS}", before)
    assert after != before, f"no [[nodes]] cpus cap to lower in:\n{before}"
    node.write_file(path, after)


class TestReconfigureFailover:
    def test_reconfigured_settings_survive_a_leader_change(self, ha_cluster):
        cluster = ha_cluster
        target = cluster.node_names[0]
        cluster._wait_leader_elected()
        leader = cluster._current_raft_leader()
        assert leader is not None, "no stable leader"
        before = _cpu_tot(cluster, target)
        assert before is not None and before > CAPPED_CPUS, f"CPUTot={before}"

        _lower_cpu_caps_on(cluster, leader)
        cluster.scontrol("reconfigure")
        assert _cpu_tot(cluster, target) == CAPPED_CPUS

        others = [i for i in range(cluster.ha_controller_count) if i != leader]
        log_lens = {i: len(cluster.spurctld_log(i)) for i in others}
        cluster.signal_controller(leader, "KILL")
        wait_until(
            lambda: any(
                log_tail_is_leader(cluster.spurctld_log(i)[log_lens[i]:]) for i in others
            ),
            timeout_s=NEW_LEADER_TIMEOUT_SECS,
            interval_s=1,
            desc="a follower to take over after the leader was killed",
        )

        # The first read can land mid-election; only an answer counts.
        after = wait_until(
            lambda: _cpu_tot(cluster, target),
            timeout_s=NEW_LEADER_TIMEOUT_SECS,
            interval_s=1,
            desc="the new leader to answer scontrol show node",
            tolerate=(Exception,),
        )
        assert after == CAPPED_CPUS, (
            f"the CPU cap applied by reconfigure was lost on the leader change: CPUTot={after}"
        )
