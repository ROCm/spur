# Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
# SPDX-License-Identifier: Apache-2.0

"""Startup cleanup of orphaned job spools and container rootfs (rootful agent, real cgroups).
Plants dirs under the real /var/spool/spur as root, so the nodes must be disposable."""

import json
import logging
from pathlib import PurePosixPath
import re
import shlex
import threading

import pytest

from cluster import SpurCluster, make_remote_dir, parse_job_id, wait_job, wait_job_state, wait_until

logger = logging.getLogger(__name__)

SPOOL = "/var/spool/spur"
CONTAINERS = f"{SPOOL}/containers"
OWNERS = f"{CONTAINERS}/spur:owners"
CGROUPS = "/sys/fs/cgroup/spur"
OUTSIDE = "/var/spool/nhe2e-outside"
# Ids below FIRST_JOB_ID read as issued then purged; NEVER_ISSUED sits above the controller's counter.
FIRST_JOB_ID = 1000
ABSENT = 501
NEVER_ISSUED = 900001
OVER_LIMIT_DEPTH = 300


MOVED_SPOOL = f"{SPOOL}.nhe2e-real"


def as_root(cluster, script):
    return cluster.nodes[0].exec_allow_fail(f"{cluster._sudo_prefix()}bash -c {shlex.quote(script)}")


def scrub(path):
    mounts = f"awk -v p={path}/ 'index($5, p) == 1 {{print $5}}' /proc/self/mountinfo | sort -r"
    return (
        f"chattr -R -i {path} 2>/dev/null; {mounts} | while read -r m; do umount -l \"$m\"; done; "
        f"rm -rf --one-file-system {path}"
    )


def repair_leftovers(cluster):
    as_root(
        cluster,
        f"if [ -L {SPOOL} ]; then rm {SPOOL}; fi; "
        f"if [ -d {MOVED_SPOOL} ] && [ ! -e {SPOOL} ]; then mv {MOVED_SPOOL} {SPOOL}; fi; "
        f"if [ -d {SPOOL} ] && [ -d {MOVED_SPOOL} ]; then rm -rf --one-file-system {MOVED_SPOOL}; fi; "
        f"rm -rf --one-file-system {OUTSIDE} /var/spool/nhe2e-alias; "
        + "; ".join(scrub(f"{SPOOL}/job{job_id}") for job_id in (ABSENT, 502, 503))
        + f"; {scrub(f'{CONTAINERS}/job_502')}",
    )


def container_mount_id(cluster):
    script = f'exec 3< {CONTAINERS}; awk \'$1 == "mnt_id:" {{print $2}}\' /proc/self/fdinfo/3'
    return int(cluster.nodes[0].exec(f"{cluster._sudo_prefix()}bash -c {shlex.quote(script)}").strip())


@pytest.fixture(scope="module")
def spool_cluster(ssh_nodes, remote_bin_dir):
    node = ssh_nodes[0]
    if "cgroup2fs" not in node.exec_allow_fail("stat -fc %T /sys/fs/cgroup"):
        pytest.skip("startup spool cleanup needs cgroup v2 on node 0")
    cluster = SpurCluster(ssh_nodes[:1], make_remote_dir(), remote_bin_dir)
    mounted_containers = False
    containers_mount_id = None
    try:
        cluster.provision()
        cluster.root_agent_preflight()
        as_root(cluster, f"mkdir -p {SPOOL} && chmod 755 {SPOOL}")
        repair_leftovers(cluster)
        node.exec(f"{cluster._sudo_prefix()}mkdir -p {CONTAINERS}")
        node.exec(f"{cluster._sudo_prefix()}chmod 755 {CONTAINERS}")
        node.exec(f"{cluster._sudo_prefix()}mount --bind {CONTAINERS} {CONTAINERS}")
        mounted_containers = True
        containers_mount_id = container_mount_id(cluster)
        # Mount relocation needs a private parent; binding only containers preserves spool renames.
        node.exec(f"{cluster._sudo_prefix()}mount --make-private {CONTAINERS}")
        cluster.start(config_overrides={"controller": {"first_job_id": FIRST_JOB_ID}}, agent_as_root=True)
        assert cluster.spurd_agent_user(0) == "root", "the startup pass needs a rootful agent"
        cluster.spool_mode = as_root(cluster, f"stat -c %a {SPOOL}").strip()
        assert cluster.spool_mode.isdigit() and cluster.spool_mode != "777", cluster.spool_mode
        yield cluster
    finally:
        try:
            cluster.teardown()
        finally:
            if mounted_containers:
                if containers_mount_id is not None:
                    assert container_mount_id(cluster) == containers_mount_id, "container fixture mount changed"
                node.exec(f"{cluster._sudo_prefix()}umount {CONTAINERS}")


class Host:
    def __init__(self, cluster):
        self.cluster = cluster
        self.node = cluster.nodes[0]
        self.sudo = cluster._sudo_prefix()
        self.undo = []
        self.jobs = []
        self.holders = 0
        self.tainted = False

    def root(self, script):
        return self.node.exec(f"{self.sudo}bash -c {shlex.quote(script)}")

    def root_ok(self, script):
        return self.node.exec_allow_fail(f"{self.sudo}bash -c {shlex.quote(script)}")

    def cleanup_later(self, action):
        self.undo.append(action)

    def exists(self, path):
        return self.root(f"if [ -e {path} ] || [ -L {path} ]; then echo y; else echo n; fi").strip() == "y"

    def is_link(self, path):
        return self.root(f"if [ -L {path} ]; then echo y; else echo n; fi").strip() == "y"

    def read(self, path):
        return self.root(f"cat {path}")

    def plant(self, job_id):
        path = f"{SPOOL}/job{job_id}"
        self.root(f"{scrub(path)}; mkdir -p {path} && echo 'job {job_id}' > {path}/sentinel")
        self.cleanup_later(f"rm -rf --one-file-system {path}")
        return path

    def restart(self):
        self.cluster.restart_agent(0)
        self.cluster.wait_agent_serving(0, timeout=90)
        log = self.cluster.spurd_log(0)
        summary = "startup job spool cleanup finished"
        assert log.count(summary) == 1, log
        assert log.index(summary) < log.index("agent gRPC server listening"), log
        return log

    def wait_settled(self, job_id):
        runtime = f"{self.cluster.state_dir}/runtime"
        gone = f"if [ -e {SPOOL}/job{job_id} ] || ls {runtime} | grep -q '^{job_id}[.]'; then echo n; else echo y; fi"
        wait_until(lambda: self.root(gone).strip() == "y", 60, 1, f"job {job_id} spool and session removed")

    def submit_held(self):
        job_id = parse_job_id(self.cluster.sbatch(["--hold", "--wrap", "true"]))
        self.jobs.append(job_id)
        return job_id

    def hold(self, *, env="", cwd=None, fd=None):
        self.holders += 1
        pidfile = f"{self.cluster.remote_dir}/holder-{self.holders}.pid"
        self.cleanup_later(f"kill $(cat {pidfile}) 2>/dev/null; rm -f {pidfile}")
        self.root(f"rm -f {pidfile}")
        steps = (f"cd {cwd} && " if cwd else "") + (f"exec 3< {fd}; " if fd else "")
        inner = f"{steps}echo $$ > {pidfile}; exec sleep 3600"
        self.root(f"{env}setsid -f bash -c {shlex.quote(inner)} </dev/null >/dev/null 2>&1")
        pid = wait_until(lambda: self.root(f"cat {pidfile} 2>/dev/null || true").strip(), 15, 1, "holder pid")
        assert pid.isdigit(), pid
        return pid

    def hold_thread(self, mode, source, destination=""):
        self.holders += 1
        pidfile = f"{self.cluster.remote_dir}/thread-holder-{self.holders}.pid"
        ready = f"{pidfile}.ready"
        log = f"{pidfile}.log"
        self.cleanup_later(f"kill $(cat {pidfile}) 2>/dev/null; rm -f {pidfile} {ready} {log}")
        script = """
import ctypes, os, pathlib, sys, threading
libc = ctypes.CDLL(None, use_errno=True)
libc.mount.argtypes = [ctypes.c_char_p, ctypes.c_char_p, ctypes.c_char_p, ctypes.c_ulong, ctypes.c_void_p]
pidfile, mode, source, destination = sys.argv[1:]
pathlib.Path(pidfile).write_text(str(os.getpid()))
def check(result):
    if result != 0:
        raise OSError(ctypes.get_errno(), 'namespace operation failed')
def worker():
    try:
        check(libc.unshare(0x400 if mode == 'fd' else 0x200))
        if mode == 'cwd':
            os.chdir(source)
        elif mode == 'fd':
            os.open(source, os.O_RDONLY)
        else:
            check(libc.unshare(0x20000))
            check(libc.mount(None, b'/', None, (1 << 14) | (1 << 18), None))
            check(libc.mount(source.encode(), destination.encode(), None, 4096, None))
        pathlib.Path(pidfile + '.ready').write_text('ready')
        threading.Event().wait()
    except Exception as error:
        pathlib.Path(pidfile + '.ready').write_text(str(error))
thread = threading.Thread(target=worker)
thread.start()
thread.join()
"""
        args = " ".join(shlex.quote(value) for value in (pidfile, mode, source, destination))
        self.root(f"setsid -f python3 -c {shlex.quote(script)} {args} </dev/null >{log} 2>&1")
        wait_until(lambda: self.exists(ready), 15, 1, "thread holder ready")
        assert self.read(ready) == "ready", self.read(log)
        pid = self.read(pidfile).strip()
        assert pid.isdigit(), pid
        return pid

    def release(self, pid):
        self.root(f"kill {pid}")
        wait_until(lambda: not self.alive(pid), 15, 1, "holder exit")

    def alive(self, pid):
        return self.root(f"if kill -0 {pid} 2>/dev/null; then echo y; else echo n; fi").strip() == "y"

    def spool_root_problem(self):
        intact = f"[ -d {SPOOL} ] && [ ! -L {SPOOL} ] && [ ! -e {MOVED_SPOOL} ]"
        if self.root(f"if {intact}; then echo y; else echo n; fi").strip() != "y":
            return "the spool root is not a plain directory again"
        mode = self.root(f"stat -c %a {SPOOL}").strip()
        return None if mode == self.cluster.spool_mode else f"the spool root mode is {mode}"

    def finish(self):
        failures = []
        for job_id in self.jobs:
            self.cluster.cli_allow_fail(["scancel", str(job_id)])
        for action in reversed(self.undo):
            try:
                if callable(action):
                    action()
                else:
                    self.root_ok(action)
            except Exception as error:
                failures.append(f"cleanup step {action!r}: {error}")
        try:
            problem = self.spool_root_problem()
            if self.tainted:
                self.restart()
        except Exception as error:
            problem = f"the node could not be checked or its agent restarted: {error}"
        if problem:
            failures.append(problem)
        for failure in failures:
            logger.error(failure)
        assert not failures, failures


@pytest.fixture
def host(spool_cluster):
    handle = Host(spool_cluster)
    yield handle
    handle.finish()


def deleted(log, kind, job_id):
    return re.search(rf"deleted orphan {kind} job_id={job_id}\b", log) is not None


@pytest.mark.parametrize("terminal_state", ["CANCELLED", "COMPLETED"])
def test_startup_removes_terminal_and_absent_spools_but_keeps_pending(host, terminal_state):
    cluster = host.cluster
    if terminal_state == "CANCELLED":
        terminal = host.submit_held()
        cluster.scancel(terminal)
    else:
        terminal = parse_job_id(cluster.sbatch(["--wrap", "true"]))
        host.jobs.append(terminal)
        assert wait_job(cluster, terminal) == "CD"
        host.wait_settled(terminal)
    assert f"JobState={terminal_state}" in cluster.scontrol("show", "job", str(terminal))
    pending = host.submit_held()
    stale = host.plant(terminal)
    absent = host.plant(ABSENT)
    held = host.plant(pending)
    never_issued = host.plant(NEVER_ISSUED)
    log = host.restart()
    assert deleted(log, "job spool", terminal), log
    assert deleted(log, "job spool", ABSENT), log
    assert not host.exists(stale), log
    assert not host.exists(absent), log
    assert host.read(f"{held}/sentinel") == f"job {pending}\n"
    assert host.read(f"{never_issued}/sentinel") == f"job {NEVER_ISSUED}\n", log


def test_startup_deletion_does_not_follow_symlinks_or_noncanonical_names(host):
    host.root(f"mkdir -p {CONTAINERS} {OUTSIDE} && chmod 755 {CONTAINERS}")
    host.root(f"echo 'outside spool' > {OUTSIDE}/sentinel")
    host.cleanup_later(f"rm -rf --one-file-system {OUTSIDE}")
    orphan = host.plant(ABSENT)
    host.root(f"ln -s {OUTSIDE} {orphan}/nested-link")
    linked_job = f"{SPOOL}/job502"
    host.root(f"ln -s {OUTSIDE} {linked_job}")
    host.cleanup_later(f"rm -f {linked_job}")
    names = ["job0", "job01", "job-1", "job4294967296", "jobs"]
    for name in names:
        host.root(f"mkdir -p {SPOOL}/{name}")
        host.cleanup_later(f"rmdir {SPOOL}/{name}")
    log = host.restart()
    assert not host.exists(orphan), log
    assert host.is_link(linked_job)
    assert host.read(f"{OUTSIDE}/sentinel") == "outside spool\n"
    for name in names + ["containers"]:
        assert host.exists(f"{SPOOL}/{name}"), name


def test_deletion_error_is_retried_only_after_restart(host):
    orphan = host.plant(ABSENT)
    host.cleanup_later(f"chattr -i {orphan}/sentinel")
    if host.node.exec_with_exit(f"{host.sudo}chattr +i {orphan}/sentinel")[0]:
        pytest.skip("the node's filesystem has no immutable attribute")
    log = host.restart()
    assert host.exists(orphan), log
    failure = "failed to delete orphan job spool; will reconsider on next startup"
    assert re.search(rf"{failure} job_id={ABSENT}\b", log), log
    host.root(f"chattr -i {orphan}/sentinel")
    host.cluster.sinfo()
    unchanged = host.cluster.spurd_log(0)
    assert unchanged.count(failure) == 1 and unchanged.count("startup job spool cleanup finished") == 1, unchanged
    assert host.exists(orphan)
    log = host.restart()
    assert deleted(log, "job spool", ABSENT), log
    assert not host.exists(orphan)


def inject_fault(host, fault):
    cluster = host.cluster
    if fault == "disabled-cgroups":
        path = f"{cluster.etc_dir}/spur.conf"
        original = host.node.read_file(path)
        host.node.write_file(path, original + "\n[cgroup]\nenabled = false\n")
        return lambda: host.node.write_file(path, original)
    if fault == "writable-root":
        host.root(f"chmod 777 {SPOOL}")
        return lambda: host.root_ok(f"chmod {cluster.spool_mode} {SPOOL}")
    runtime = f"{cluster.state_dir}/runtime"
    host.root(f"mkdir -p {runtime}/unidentified && chmod 700 {runtime}")
    return lambda: host.root_ok(f"rmdir {runtime}/unidentified")


FAULT_REASONS = {
    "disabled-cgroups": "skipped startup job spool cleanup: cgroups are disabled",
    "writable-root": "skipped unsafe or unreadable spool root",
    "unknown-runtime": "retained directories: activity inventory uncertain",
}


@pytest.mark.parametrize("fault", list(FAULT_REASONS))
def test_uncertain_or_unsafe_startup_inventory_retains_spools(host, fault):
    host.tainted = True
    orphan = host.plant(ABSENT)
    restore = inject_fault(host, fault)
    host.cleanup_later(restore)
    log = host.restart()
    assert FAULT_REASONS[fault] in log, log
    assert host.read(f"{orphan}/sentinel") == f"job {ABSENT}\n", log
    assert not deleted(log, "job spool", ABSENT), log
    restore()
    log = host.restart()
    assert deleted(log, "job spool", ABSENT), log
    host.tainted = False


def test_symlinked_spool_root_is_followed_but_nothing_beneath_it(host):
    host.tainted = True
    moved = MOVED_SPOOL
    assert not host.exists(moved), f"{moved} is left over from an earlier run"
    host.cleanup_later(
        f"if [ -L {SPOOL} ]; then rm {SPOOL}; fi; if [ -d {moved} ] && [ ! -e {SPOOL} ]; then mv {moved} {SPOOL}; fi"
    )
    host.root(f"mv {SPOOL} {moved} && ln -s {moved} {SPOOL}")
    host.root(f"mkdir -p {OUTSIDE} && echo 'outside spool' > {OUTSIDE}/sentinel")
    host.cleanup_later(f"rm -rf --one-file-system {OUTSIDE}")
    orphan = host.plant(ABSENT)
    held = host.plant(502)
    host.root(f"ln -s {OUTSIDE} {SPOOL}/job503")
    host.cleanup_later(f"rm -f {SPOOL}/job503")
    holder = host.hold(cwd=held)
    log = host.restart()
    assert not host.exists(orphan), log
    assert host.exists(held), log
    assert host.is_link(f"{SPOOL}/job503")
    assert host.read(f"{OUTSIDE}/sentinel") == "outside spool\n"
    assert "kept job spool: entry is a symlink, not followed" in log, log
    host.release(holder)


def test_spool_with_a_mount_inside_is_kept_and_nothing_beneath_the_mount_is_touched(host):
    host.root(f"mkdir -p {OUTSIDE} && echo 'outside spool' > {OUTSIDE}/sentinel")
    host.cleanup_later(f"rm -rf --one-file-system {OUTSIDE}")
    kept = host.plant(ABSENT)
    gone = host.plant(502)
    mount = f"{kept}/mnt"
    host.root(f"mkdir -p {mount}")
    host.cleanup_later(f"umount {mount} 2>/dev/null || umount -l {mount} 2>/dev/null; true")
    host.root(f"mount --bind {OUTSIDE} {mount}")
    log = host.restart()
    assert not host.exists(gone), log
    assert host.exists(kept), log
    assert "kept job spool: contains a mount point, not crossed" in log, log
    assert host.read(f"{OUTSIDE}/sentinel") == "outside spool\n"


@pytest.mark.parametrize("holder", ["environment", "cwd", "fd", "hardlink-fd"])
def test_real_process_owners_protect_only_their_spool_until_restart(host, holder):
    held = host.plant(ABSENT)
    absent = host.plant(502)
    arguments = {}
    if holder == "environment":
        arguments["env"] = f"SLURM_JOB_ID={ABSENT} "
    elif holder == "cwd":
        arguments["cwd"] = held
    elif holder == "fd":
        arguments["fd"] = f"{held}/sentinel"
    else:
        alias = "/var/spool/nhe2e-alias"
        host.cleanup_later(f"rm -f {alias}")
        if host.node.exec_with_exit(f"{host.sudo}ln {held}/sentinel {alias}")[0]:
            pytest.skip("the spool root is on its own filesystem, so it cannot be hardlinked from outside")
        arguments["fd"] = alias
    pid = host.hold(**arguments)
    log = host.restart()
    assert host.exists(held), log
    assert not host.exists(absent), log
    assert host.alive(pid)
    host.release(pid)
    assert host.exists(held)
    log = host.restart()
    assert deleted(log, "job spool", ABSENT), log
    assert not host.exists(held), log


def test_populated_cgroup_protects_its_spool_until_it_empties(host):
    held = host.plant(ABSENT)
    empty = host.plant(502)
    leftovers = f"{CGROUPS}/job_501_1 {CGROUPS}/job_502_1"
    stale = f"[ -d {CGROUPS}/job_501_1 ] || [ -d {CGROUPS}/job_502_1 ]"
    host.cleanup_later(f"for i in 1 2 3 4 5 6 7 8; do rmdir {leftovers} 2>/dev/null; {stale} || break; sleep 1; done")
    host.root(f"mkdir -p {CGROUPS}/job_501_1 {CGROUPS}/job_502_1")
    pid = host.hold()
    host.root(f"echo {pid} > {CGROUPS}/job_501_1/cgroup.procs")
    log = host.restart()
    assert host.exists(held), log
    assert not host.exists(empty), log
    protected = "retained job spool: runtime session, cgroup or process still holds it"
    assert re.search(rf"{protected} job_id={ABSENT}\b", log), log
    host.release(pid)
    log = host.restart()
    assert deleted(log, "job spool", ABSENT), log
    assert not host.exists(held), log


def test_spools_created_after_startup_wait_for_the_next_daemon_start(host):
    cluster = host.cluster
    host.restart()
    orphan = host.plant(ABSENT)
    job = parse_job_id(cluster.sbatch(["--wrap", "true"]))
    host.jobs.append(job)
    assert wait_job(cluster, job) == "CD"
    assert host.exists(orphan)
    assert cluster.spurd_log(0).count("startup job spool cleanup finished") == 1
    log = host.restart()
    assert not host.exists(orphan), log


def test_running_batch_and_step_survive_an_agent_restart_with_spool_and_output(host):
    cluster = host.cluster
    release = f"{cluster.remote_dir}/batch-release"
    step_release = f"{cluster.remote_dir}/step-release"
    output = f"{cluster.remote_dir}/batch.out"
    script = cluster.write_file(
        "spool-batch.sh",
        f"#!/bin/bash\necho START\nwhile [ ! -e {release} ]; do sleep 0.2; done\necho DONE\n",
    )
    job = parse_job_id(cluster.sbatch(["-J", "spool-batch", "-o", output, script]))
    host.jobs.append(job)
    wait_job_state(cluster, job, "R")
    wait_until(lambda: "START" in host.node.read_file(output), 30, 1, "batch output")
    spool = f"{SPOOL}/job{job}"
    assert host.exists(spool)
    step_body = f"echo STEP_START; while [ ! -e {step_release} ]; do sleep 0.2; done; echo STEP_DONE"
    step = {}
    thread = threading.Thread(
        target=lambda: step.update(result=cluster.srun_in_allocation(job, ["--overlap", "bash", "-c", step_body])),
        daemon=True,
    )
    thread.start()
    host.cleanup_later(f"touch {step_release} {release}")
    wait_until(lambda: "STEP_START" in host.root_ok(f"cat {spool}/step*.out"), 30, 1, "step output")
    sessions = host.root(f"ls {cluster.state_dir}/runtime").split()
    runtime = f"{cluster.state_dir}/runtime"
    descriptors = [f"{runtime}/{name}/descriptor.json" for name in sessions if name.startswith(f"{job}.")]
    assert len(descriptors) == 2, sessions
    pids = [json.loads(host.read(path))["pid"] for path in descriptors]
    assert all(host.alive(pid) for pid in pids)
    unrelated = host.plant(ABSENT)
    log = host.restart()
    assert host.exists(spool), log
    assert not host.exists(unrelated), log
    assert all(host.alive(pid) for pid in pids)
    assert "JobState=RUNNING" in cluster.scontrol("show", "job", str(job))
    host.root(f"touch {step_release}")
    thread.join(timeout=60)
    assert not thread.is_alive() and step, "the step did not finish after the agent restart"
    code, step_output = step["result"]
    assert code == 0, step_output
    assert "STEP_START" in step_output and "STEP_DONE" in step_output, step_output
    host.root(f"touch {release}")
    assert wait_job(cluster, job) == "CD"
    wait_until(lambda: not host.exists(spool), 30, 1, "the finished job's spool is removed")
    assert host.node.read_file(output).splitlines() == ["START", "DONE"]


def test_deep_spool_is_kept_without_aborting_daemon_startup(host):
    orphan = host.plant(ABSENT)
    shallow = host.plant(502)
    builder = f"{host.cluster.remote_dir}/deep.py"
    host.node.write_file(
        builder,
        "import os, sys\n"
        "fd = os.open(sys.argv[1], os.O_RDONLY | os.O_DIRECTORY)\n"
        "for _ in range(int(sys.argv[2])):\n"
        "    os.mkdir('d', dir_fd=fd)\n"
        "    child = os.open('d', os.O_RDONLY | os.O_DIRECTORY, dir_fd=fd)\n"
        "    os.close(fd)\n"
        "    fd = child\n",
    )
    host.root(f"python3 {builder} {orphan} {OVER_LIMIT_DEPTH}")
    log = host.restart()
    assert host.exists(orphan), log
    assert not host.exists(shallow), log
    assert "kept job spool: deeper than the traversal limit" in log, log


def rootfs_owner_path(base):
    return f"{OWNERS}/{PurePosixPath(base).name}"


def write_rootfs_owner(host, base, kind="automatic"):
    device, inode = map(int, host.root(f"stat -c '%d %i' {shlex.quote(base)}").split())
    record = json.dumps({"version": 1, "kind": kind, "device": device, "inode": inode})
    path = shlex.quote(rootfs_owner_path(base))
    host.root(
        f"mkdir -p {OWNERS} && chmod 700 {OWNERS} && rm -f {path} && "
        f"(umask 077; printf %s {shlex.quote(record)} > {path})"
    )


def make_rootfs(host, base, owner="automatic"):
    host.cleanup_later(f"{scrub(base)}; rm -f {shlex.quote(rootfs_owner_path(base))}")
    host.root(f"mkdir -p {base}/usr/lib && echo image > {base}/usr/lib/site.py")
    host.root(f"ln -s usr/lib {base}/lib && ln -s {OUTSIDE} {base}/host")
    if owner is not None:
        write_rootfs_owner(host, base, owner)
    return base


def hold_detached_mount(host, source):
    host.holders += 1
    ready = f"{host.cluster.remote_dir}/detached-{host.holders}.json"
    log = ready + ".log"
    script = """
import ctypes, errno, json, os, pathlib, platform, signal, sys
ready, source = sys.argv[1:]
try:
    if platform.machine() not in {'x86_64', 'aarch64'}:
        raise OSError(errno.ENOSYS, 'unsupported syscall architecture')
    libc = ctypes.CDLL(None, use_errno=True)
    libc.syscall.restype = ctypes.c_long
    source_fd = os.open(source, os.O_PATH | os.O_DIRECTORY)
    fd = libc.syscall(ctypes.c_long(428), ctypes.c_int(source_fd),
                      ctypes.c_char_p(b''), ctypes.c_uint(0x1000 | 1 | os.O_CLOEXEC))
    os.close(source_fd)
    if fd < 0:
        raise OSError(ctypes.get_errno(), 'open_tree failed')
    mount_id = next(line.split()[1] for line in pathlib.Path(f'/proc/self/fdinfo/{fd}').read_text().splitlines()
                    if line.startswith('mnt_id:'))
    assert all(line.split()[0] != mount_id for line in pathlib.Path('/proc/self/mountinfo').read_text().splitlines())
    start = pathlib.Path('/proc/self/stat').read_text().rsplit(')', 1)[1].split()[19]
    pathlib.Path(ready).write_text(json.dumps(dict(pid=os.getpid(), start=start, fd=fd)))
    signal.pause()
except OSError as error:
    pathlib.Path(ready).write_text(json.dumps(dict(error=str(error), errno=error.errno)))
"""
    args = " ".join(shlex.quote(value) for value in (ready, source))
    host.root(f"setsid -f python3 -c {shlex.quote(script)} {args} </dev/null >{log} 2>&1")
    wait_until(lambda: host.exists(ready), 15, 1, "detached mount holder ready")
    result = json.loads(host.read(ready))
    host.cleanup_later(f"rm -f {ready} {log}")
    if "error" in result:
        if result["errno"] in {1, 22, 38, 95}:
            pytest.skip(f"detached mount fixture unavailable: {result['error']}")
        pytest.fail(result["error"])
    host.cleanup_later(lambda: release_detached_mount(host, result))
    return result, f"/proc/{result['pid']}/fd/{result['fd']}"


def release_detached_mount(host, holder):
    script = """
import os, pathlib, signal, sys
pid, expected = sys.argv[1:]
try:
    descriptor = os.pidfd_open(int(pid))
except ProcessLookupError:
    sys.exit(0)
try:
    try:
        fields = pathlib.Path(f'/proc/{pid}/stat').read_text().rsplit(')', 1)[1].split()
    except FileNotFoundError:
        sys.exit(0)
    if fields[19] == expected and fields[0] not in {'Z', 'X'}:
        signal.pidfd_send_signal(descriptor, signal.SIGTERM)
finally:
    os.close(descriptor)
"""
    args = " ".join(shlex.quote(str(value)) for value in (holder["pid"], holder["start"]))
    host.root(f"python3 -c {shlex.quote(script)} {args}")
    path = f"/proc/{holder['pid']}/fd/{holder['fd']}"
    wait_until(lambda: not host.exists(path), 15, 1, "detached mount released")


def test_detached_descendant_mount_preserves_startup_rootfs_until_released(host):
    kept = make_rootfs(host, f"{CONTAINERS}/job_{ABSENT}")
    holder, alias = hold_detached_mount(host, f"{kept}/usr")
    log = host.restart()
    assert not deleted(log, "container rootfs", ABSENT), log
    assert host.exists(kept)
    assert host.read(f"{alias}/lib/site.py") == "image\n"
    release_detached_mount(host, holder)
    host.restart()
    wait_until(lambda: not host.exists(kept), 60, 1, "rootfs removed after detached mount release")


def test_orphan_container_rootfs_is_unmounted_and_removed_after_serving(host):
    cluster = host.cluster
    host.root(f"mkdir -p {CONTAINERS} {OUTSIDE} && chmod 755 {CONTAINERS} && echo host > {OUTSIDE}/sentinel")
    host.cleanup_later(f"rm -rf --one-file-system {OUTSIDE}")
    extracted = make_rootfs(host, f"{CONTAINERS}/job_{ABSENT}")
    overlay = make_rootfs(host, f"{CONTAINERS}/job_502")
    host.root(f"mkdir -p {overlay}/lower {overlay}/upper {overlay}/work {overlay}/merged")
    upper = f"{overlay}/upper"
    host.cleanup_later(f"umount {upper} 2>/dev/null || umount -l {upper} 2>/dev/null; true")
    host.root(f"mount -t tmpfs tmpfs {upper}")
    first_step = make_rootfs(host, f"{CONTAINERS}/step_{ABSENT}_0")
    decoy = make_rootfs(host, f"{CONTAINERS}/job_0{ABSENT}", owner=None)
    named = make_rootfs(host, f"{CONTAINERS}/my-image", owner="named")
    never_issued = make_rootfs(host, f"{CONTAINERS}/job_{NEVER_ISSUED}")
    log = host.restart()
    assert "queued orphan container rootfs for background deletion" in log, log
    finished = "background container rootfs cleanup finished"
    wait_until(lambda: finished in cluster.spurd_log(0), 120, 1, "rootfs deletion")
    log = cluster.spurd_log(0)
    assert deleted(log, "container rootfs", 502), log
    assert deleted(log, "container rootfs", ABSENT), log
    assert log.index("agent gRPC server listening") < log.index("deleting orphan container rootfs"), log
    assert not host.exists(extracted)
    assert not host.exists(first_step)
    assert not host.exists(overlay)
    assert host.exists(decoy)
    assert host.root(f"grep -c ' {overlay}/upper ' /proc/self/mountinfo || true").strip() == "0"
    assert host.read(f"{named}/usr/lib/site.py") == "image\n"
    assert host.read(f"{never_issued}/usr/lib/site.py") == "image\n"
    assert host.read(f"{OUTSIDE}/sentinel") == "host\n"


@pytest.fixture(scope="module")
def spool_container_image(spool_cluster, tmp_path_factory):
    spool_cluster.container_preflight()
    return spool_cluster.build_container_image(tmp_path_factory.mktemp("startup-container-image"))


def job_descriptor(host, job):
    runtime = f"{host.cluster.state_dir}/runtime"
    names = [name for name in host.root(f"ls {runtime}").split() if name.startswith(f"{job}.")]
    assert len(names) == 1, names
    return json.loads(host.read(f"{runtime}/{names[0]}/descriptor.json"))


def assert_supervisor_alive(host, descriptor):
    pid = descriptor["pid"]
    fields = host.read(f"/proc/{pid}/stat").rsplit(")", 1)[1].split()
    assert fields[0] not in {"Z", "X"}, fields
    assert int(fields[19]) == descriptor["process_start_ticks"], fields


def test_running_container_rootfs_survives_two_agent_restarts(host, spool_container_image):
    cluster = host.cluster
    release = f"{cluster.remote_dir}/container-release"
    output = f"{cluster.remote_dir}/container-survival.out"
    host.root(f"rm -f {release}")
    host.cleanup_later(f"touch {release}")
    script = cluster.write_file(
        "container-survival.sh",
        "#!/bin/bash\necho CONTAINER_READY\n"
        "while [ ! -e /control/container-release ]; do sleep 0.2; done\n"
        "cat /tmp/startup-survival-marker\necho CONTAINER_DONE\n",
    )
    job = parse_job_id(cluster.sbatch([
        "-J", "startup-container-survival", "-o", output,
        f"--container-image={spool_container_image}",
        f"--container-mounts={cluster.remote_dir}:/control", script,
    ]))
    host.jobs.append(job)
    wait_job_state(cluster, job, "R")
    wait_until(lambda: "CONTAINER_READY" in host.node.read_file(output), 60, 1, "container startup")
    descriptor = job_descriptor(host, job)
    base = f"{CONTAINERS}/job_{job}"
    tree = f"{base}/merged" if descriptor["container_rootfs_mode"] == "Overlay" else base
    marker = f"{tree}/tmp/startup-survival-marker"
    host.root(f"echo ROOTFS_SURVIVED > {marker}")
    identity = host.root(f"stat -c '%d %i' {base}").strip()
    assert json.loads(host.read(rootfs_owner_path(base)))["kind"] == "automatic"
    for _ in range(2):
        unrelated = make_rootfs(host, f"{CONTAINERS}/job_{ABSENT}")
        log = host.restart()
        assert_supervisor_alive(host, descriptor)
        assert host.root(f"stat -c '%d %i' {base}").strip() == identity, log
        assert host.read(marker) == "ROOTFS_SURVIVED\n", log
        assert "JobState=RUNNING" in cluster.scontrol("show", "job", str(job)), log
        wait_until(lambda: not host.exists(unrelated), 60, 1, "unrelated orphan rootfs removed")
    host.root(f"touch {release}")
    assert wait_job(cluster, job) == "CD"
    wait_until(lambda: not host.exists(base), 60, 1, "completed container rootfs removed")
    assert host.node.read_file(output).splitlines() == ["CONTAINER_READY", "ROOTFS_SURVIVED", "CONTAINER_DONE"]


@pytest.mark.parametrize("name", ["nhe2e-persistent", f"job_{ABSENT}", f"step_{ABSENT}_0"])
def test_named_container_rootfs_survives_startup(host, spool_container_image, name):
    cluster = host.cluster
    base = f"{CONTAINERS}/{name}"
    host.cleanup_later(f"{scrub(base)}; rm -f {shlex.quote(rootfs_owner_path(base))}")
    job = parse_job_id(cluster.sbatch([
        f"--container-image={spool_container_image}", f"--container-name={name}", "--wrap", "true",
    ]))
    host.jobs.append(job)
    assert wait_job(cluster, job) == "CD"
    host.wait_settled(job)
    assert host.exists(base)
    record = host.read(rootfs_owner_path(base))
    assert json.loads(record)["kind"] == "named", record
    marker = f"{base}/startup-persistent-marker"
    host.root(f"echo NAMED_SURVIVED > {marker}")
    identity = host.root(f"stat -c '%d %i' {base}").strip()
    log = host.restart()
    assert host.root(f"stat -c '%d %i' {base}").strip() == identity, log
    assert host.read(marker) == "NAMED_SURVIVED\n", log


@pytest.mark.parametrize("fault", ["unmarked", "mismatched-inode", "future-version", "readable-record"])
def test_unproven_rootfs_is_kept_while_a_proven_orphan_is_removed(host, fault):
    kept = make_rootfs(host, f"{CONTAINERS}/job_{ABSENT}", owner=None if fault == "unmarked" else "automatic")
    gone = make_rootfs(host, f"{CONTAINERS}/job_502")
    record = rootfs_owner_path(kept)
    if fault == "readable-record":
        host.root(f"chmod 644 {shlex.quote(record)}")
    elif fault != "unmarked":
        content = json.loads(host.read(record))
        if fault == "mismatched-inode":
            content["inode"] += 1
        else:
            content["version"] += 1
        host.root(f"printf %s {shlex.quote(json.dumps(content))} > {shlex.quote(record)}")
    log = host.restart()
    assert host.read(f"{kept}/usr/lib/site.py") == "image\n", log
    assert not deleted(log, "container rootfs", ABSENT), log
    wait_until(lambda: not host.exists(gone), 60, 1, "proven orphan rootfs removed")


def test_idle_foreign_bind_with_the_same_path_prefix_keeps_its_source_rootfs(host):
    code, _ = host.node.exec_with_exit(f"{host.sudo}unshare --mount --propagation private true")
    if code:
        pytest.skip("foreign rootfs mount test needs a root mount namespace")
    kept = make_rootfs(host, f"{CONTAINERS}/job_{ABSENT}")
    gone = make_rootfs(host, f"{CONTAINERS}/job_502")
    remote = host.cluster.remote_dir
    staging = f"{remote}/foreign-bind-staging"
    pidfile = f"{remote}/foreign-bind.pid"
    ready = f"{remote}/foreign-bind.ready"
    child_log = f"{remote}/foreign-bind.log"
    target = f"{kept}/data"
    host.cleanup_later(f"kill $(cat {pidfile}) 2>/dev/null; rm -f {pidfile} {ready}")
    host.root(f"mkdir -p {staging}")
    script = (
        f"set -e; mount --bind {kept}/usr {staging}; "
        f"mount -t tmpfs tmpfs {CONTAINERS}; mkdir -p {target}; "
        f"mount --move {staging} {target}; cd /; echo $$ > {pidfile}; touch {ready}; exec sleep 3600"
    )
    host.root(
        f"setsid -f unshare --mount --propagation private bash -c {shlex.quote(script)} "
        f"</dev/null >{child_log} 2>&1"
    )
    wait_until(lambda: host.exists(ready), 30, 1, "foreign bind holder ready")
    pid = host.read(pidfile).strip()
    assert pid.isdigit(), host.read(child_log)
    read_bound = f"nsenter -t {pid} -m -- cat {target}/lib/site.py"
    assert host.root(read_bound) == "image\n"
    log = host.restart()
    assert host.alive(pid), log
    assert host.read(f"{kept}/usr/lib/site.py") == "image\n", log
    assert host.root(read_bound) == "image\n", log
    wait_until(lambda: not host.exists(gone), 60, 1, "unrelated rootfs removed")
    host.release(pid)
    host.restart()
    wait_until(lambda: not host.exists(kept), 60, 1, "rootfs removed after the bind owner exits")


@pytest.mark.parametrize("owner", ["automatic", "mounted-only", "unmarked"])
def test_base_mount_is_removed_only_with_proven_underlying_rootfs_ownership(host, owner):
    base = make_rootfs(host, f"{CONTAINERS}/job_{ABSENT}", owner="automatic" if owner == "automatic" else None)
    host.cleanup_later(f"umount {base} 2>/dev/null || umount -l {base} 2>/dev/null; true")
    host.root(f"mount -t tmpfs tmpfs {base}; echo MOUNTED_SENTINEL > {base}/mounted-marker")
    if owner == "mounted-only":
        write_rootfs_owner(host, base)
    log = host.restart()
    if owner == "automatic":
        wait_until(lambda: not host.exists(base), 60, 1, "proven mounted rootfs removed")
        assert host.root(f"grep -c ' {base} ' /proc/self/mountinfo || true").strip() == "0", log
    else:
        assert host.read(f"{base}/mounted-marker") == "MOUNTED_SENTINEL\n", log
        assert host.root(f"grep -c ' {base} ' /proc/self/mountinfo || true").strip() == "1", log
        host.root(f"umount {base}")
        assert host.read(f"{base}/usr/lib/site.py") == "image\n", log


@pytest.mark.parametrize("fault", ["symlink", "readable", "group-writable"])
def test_unsafe_container_trash_keeps_rootfs_and_outside_sentinels(host, fault):
    trash = f"{CONTAINERS}/spur:trash"
    saved = f"{host.cluster.remote_dir}/saved-container-trash"
    outside = f"{OUTSIDE}/trash-target"
    marker = f"{outside}/job_502.1.0/sentinel"
    kept = make_rootfs(host, f"{CONTAINERS}/job_{ABSENT}")
    host.root(f"mkdir -p {outside}/job_502.1.0; echo OUTSIDE_SURVIVED > {marker}")
    host.cleanup_later(f"rm -rf --one-file-system {OUTSIDE}")
    restored = False

    def restore():
        nonlocal restored
        if restored:
            return
        host.root(
            f"if [ -L {trash} ]; then rm {trash}; else rm -rf --one-file-system {trash}; fi; "
            f"if [ -d {saved} ]; then mv {saved} {trash}; fi"
        )
        restored = True

    host.cleanup_later(restore)
    host.root(f"if [ -d {trash} ]; then mv {trash} {saved}; fi")
    if fault == "symlink":
        host.root(f"ln -s {outside} {trash}")
    else:
        mode = "755" if fault == "readable" else "770"
        host.root(f"mkdir -p {trash}; chmod {mode} {trash}")
    log = host.restart()
    assert "the trash is unusable" in log, log
    assert host.read(f"{kept}/usr/lib/site.py") == "image\n", log
    assert host.read(marker) == "OUTSIDE_SURVIVED\n", log
    restore()
    host.restart()
    wait_until(lambda: not host.exists(kept), 60, 1, "orphan rootfs removed after trash repair")
    assert host.read(marker) == "OUTSIDE_SURVIVED\n"


@pytest.mark.parametrize("holder", ["cwd", "fd"])
def test_nonleader_threads_keep_their_spool_until_they_exit(host, holder):
    kept = host.plant(ABSENT)
    gone = host.plant(502)
    source = kept if holder == "cwd" else f"{kept}/sentinel"
    pid = host.hold_thread(holder, source)
    log = host.restart()
    assert host.exists(kept) and host.alive(pid), log
    assert not host.exists(gone), log
    assert host.read(f"{kept}/sentinel") == f"job {ABSENT}\n"
    host.release(pid)
    log = host.restart()
    assert not host.exists(kept), log


def test_user_owned_spool_trees_are_fenced_and_removed_without_touching_outside_data(host):
    orphan = host.plant(ABSENT)
    uid = host.node.exec("id -u").strip()
    gid = host.node.exec("id -g").strip()
    host.root(f"mkdir -p {orphan}/tmp/home {OUTSIDE} && echo outside > {OUTSIDE}/sentinel; "
              f"chmod 1777 {orphan}/tmp && chown -R {uid}:{gid} {orphan}; "
              f"echo orphan > {orphan}/tmp/home/data")
    host.cleanup_later(f"rm -rf --one-file-system {OUTSIDE}")
    log = host.restart()
    assert not host.exists(orphan), log
    assert host.read(f"{OUTSIDE}/sentinel") == "outside\n"


@pytest.mark.parametrize("holder", ["cwd", "fd", "bind"])
def test_nonleader_threads_keep_automatic_rootfs_and_private_bind_sources(host, holder):
    kept = make_rootfs(host, f"{CONTAINERS}/job_{ABSENT}")
    gone = make_rootfs(host, f"{CONTAINERS}/job_502")
    alias = f"{host.cluster.remote_dir}/thread-bind-alias"
    host.root(f"mkdir -p {alias}")
    host.cleanup_later(f"rm -rf --one-file-system {alias}")
    source = kept if holder == "cwd" else (f"{kept}/usr" if holder == "bind" else f"{kept}/usr/lib/site.py")
    pid = host.hold_thread(holder, source, alias)
    log = host.restart()
    assert host.alive(pid) and host.exists(kept), log
    assert host.read(f"{kept}/usr/lib/site.py") == "image\n", log
    wait_until(lambda: not host.exists(gone), 60, 1, "unrelated rootfs removed")
    host.release(pid)
    host.restart()
    wait_until(lambda: not host.exists(kept), 60, 1, "rootfs removed after all threads exit")


def test_unmarked_and_mismatched_trash_is_preserved_across_restarts(host):
    trash = f"{CONTAINERS}/spur:trash"
    host.root(f"mkdir -p {trash} && chmod 700 {trash}")
    for marked in (False, True):
        name = f"job_502.1.{int(marked)}"
        entry = f"{trash}/{name}"
        record_path = f"{OWNERS}/spur:retired:{name}"
        host.cleanup_later(f"rm -rf --one-file-system {entry}; rm -f {shlex.quote(record_path)}")
        host.root(f"mkdir -p {entry} && echo user-data > {entry}/sentinel")
        if marked:
            record = json.dumps({"version": 1, "kind": "automatic", "device": 0, "inode": 0})
            host.root(f"mkdir -p {OWNERS} && chmod 700 {OWNERS}; "
                      f"(umask 077; printf %s {shlex.quote(record)} > {shlex.quote(record_path)})")
    for _ in range(2):
        host.restart()
        for marked in (False, True):
            assert host.read(f"{trash}/job_502.1.{int(marked)}/sentinel") == "user-data\n"


def test_a_private_bind_of_the_container_parent_preserves_all_reachable_rootfs(host):
    first = make_rootfs(host, f"{CONTAINERS}/job_{ABSENT}")
    second = make_rootfs(host, f"{CONTAINERS}/job_502")
    alias = f"{host.cluster.remote_dir}/container-parent-alias"
    host.root(f"mkdir -p {alias}")
    host.cleanup_later(f"rm -rf --one-file-system {alias}")
    pid = host.hold_thread("bind", CONTAINERS, alias)
    log = host.restart()
    assert host.alive(pid), log
    assert host.read(f"{first}/usr/lib/site.py") == "image\n", log
    assert host.read(f"{second}/usr/lib/site.py") == "image\n", log
    host.release(pid)
    host.restart()
    wait_until(
        lambda: not host.exists(first) and not host.exists(second), 60, 1,
        "rootfs removed after parent alias exits",
    )


@pytest.mark.parametrize("export", ["local-subtree", "thread-subtree", "thread-parent"])
def test_exported_spool_binds_preserve_source_data_until_the_export_is_released(host, export):
    kept = host.plant(ABSENT)
    unrelated = host.plant(502)
    alias = f"{host.cluster.remote_dir}/spool-export"
    host.root(f"mkdir -p {kept}/subdir {alias} {OUTSIDE}; "
              f"echo exported > {kept}/subdir/sentinel; echo outside > {OUTSIDE}/sentinel")
    host.cleanup_later(f"rm -rf --one-file-system {OUTSIDE} {alias}")
    source = SPOOL if export == "thread-parent" else f"{kept}/subdir"
    if export == "local-subtree":
        host.root(f"mount --bind {source} {alias}")
        host.cleanup_later(f"umount {alias}")
        pid = None
    else:
        pid = host.hold_thread("bind", source, alias)
    log = host.restart()
    assert host.read(f"{kept}/subdir/sentinel") == "exported\n", log
    assert host.read(f"{OUTSIDE}/sentinel") == "outside\n", log
    if export == "thread-parent":
        assert host.read(f"{unrelated}/sentinel") == "job 502\n", log
    else:
        assert not host.exists(unrelated), log
    if pid is None:
        assert host.read(f"{alias}/sentinel") == "exported\n", log
        host.root(f"umount {alias}")
    else:
        assert host.alive(pid), log
        host.release(pid)
    log = host.restart()
    assert not host.exists(kept) and not host.exists(unrelated), log
    assert host.read(f"{OUTSIDE}/sentinel") == "outside\n", log


def hold_chrooted_export(host, source, full_view):
    remote = host.cluster.remote_dir
    alias, jail, ready = (f"{remote}/{name}" for name in ("chroot-export", "chroot-jail", "chroot-ready"))
    host.root(f"mkdir -p {alias} {jail}")
    host.cleanup_later(f"rm -rf --one-file-system {alias} {jail} {ready}")
    script = """
import ctypes, json, os, signal, sys
libc = ctypes.CDLL(None, use_errno=True)
libc.mount.argtypes = [ctypes.c_char_p, ctypes.c_char_p, ctypes.c_char_p, ctypes.c_ulong, ctypes.c_void_p]
source, alias, jail, ready, full = sys.argv[1:]
def check(result):
    if result != 0:
        raise OSError(ctypes.get_errno(), 'namespace setup failed')
check(libc.unshare(0x20000))
check(libc.mount(None, b'/', None, (1 << 14) | (1 << 18), None))
check(libc.mount(source.encode(), alias.encode(), None, 4096, None))
check(libc.mount(b'tmpfs', jail.encode(), b'tmpfs', 0, None))
signal.signal(signal.SIGCHLD, signal.SIG_IGN)
parent = os.getpid()
child = os.fork() if full == 'True' else 0
if full == 'True' and child == 0:
    os.chdir('/')
    while True:
        signal.pause()
fd = os.open(ready, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
os.chroot(jail)
os.chdir('/')
os.write(fd, json.dumps([parent, child]).encode())
os.close(fd)
while True:
    signal.pause()
"""
    args = " ".join(shlex.quote(value) for value in (source, alias, jail, ready, str(full_view)))
    host.root(f"setsid -f python3 -c {shlex.quote(script)} {args} </dev/null >/dev/null 2>&1")
    pids = wait_until(
        lambda: json.loads(host.read(ready)) if host.exists(ready) and host.read(ready) else None,
        15, 1, "chrooted export ready",
    )
    pids = [str(pid) for pid in pids if pid]
    host.cleanup_later("kill " + " ".join(pids) + " 2>/dev/null")
    return pids


@pytest.mark.parametrize("full_view", [False, True])
def test_chrooted_mount_namespace_views_cannot_hide_exported_spool_sources(host, full_view):
    kept = host.plant(ABSENT)
    unrelated = host.plant(502)
    host.root(f"mkdir -p {kept}/subdir {OUTSIDE}; "
              f"echo exported > {kept}/subdir/sentinel; echo outside > {OUTSIDE}/sentinel")
    host.cleanup_later(f"rm -rf --one-file-system {OUTSIDE}")
    pids = hold_chrooted_export(host, f"{kept}/subdir", full_view)
    log = host.restart()
    assert host.read(f"{kept}/subdir/sentinel") == "exported\n", log
    assert host.read(f"{OUTSIDE}/sentinel") == "outside\n", log
    assert all(host.alive(pid) for pid in pids), log
    if full_view:
        assert not host.exists(unrelated), log
    else:
        assert host.read(f"{unrelated}/sentinel") == "job 502\n", log
    for pid in reversed(pids):
        host.release(pid)
    log = host.restart()
    assert not host.exists(kept) and not host.exists(unrelated), log
    assert host.read(f"{OUTSIDE}/sentinel") == "outside\n", log


@pytest.mark.parametrize("full_view", [False, True])
def test_chrooted_namespace_views_cannot_hide_exported_automatic_rootfs(host, full_view):
    kept = make_rootfs(host, f"{CONTAINERS}/job_{ABSENT}")
    unrelated = make_rootfs(host, f"{CONTAINERS}/job_502")
    host.root(f"mkdir -p {OUTSIDE}; echo outside > {OUTSIDE}/sentinel")
    host.cleanup_later(f"rm -rf --one-file-system {OUTSIDE}")
    pids = hold_chrooted_export(host, f"{kept}/usr", full_view)
    log = host.restart()
    assert host.read(f"{kept}/usr/lib/site.py") == "image\n", log
    assert host.read(f"{OUTSIDE}/sentinel") == "outside\n", log
    assert all(host.alive(pid) for pid in pids), log
    if full_view:
        wait_until(lambda: not host.exists(unrelated), 60, 1, "unrelated rootfs removed")
    else:
        assert host.read(f"{unrelated}/usr/lib/site.py") == "image\n", log
    for pid in reversed(pids):
        host.release(pid)
    host.restart()
    wait_until(lambda: not host.exists(kept) and not host.exists(unrelated), 60, 1, "exported rootfs removed")
    assert host.read(f"{OUTSIDE}/sentinel") == "outside\n"


def test_shared_parent_uses_extraction_and_allows_same_job_id_reuse(host, spool_container_image):
    cluster = host.cluster
    host.root(f"mount --make-shared {CONTAINERS}")
    host.cleanup_later(f"mount --make-private {CONTAINERS}")
    legacy = f"{CONTAINERS}/nhe2e-shared-parent-legacy"
    host.root(f"mkdir -p {legacy} {OUTSIDE}; "
              f"echo legacy > {legacy}/sentinel; echo outside > {OUTSIDE}/sentinel")
    host.cleanup_later(f"rm -rf --one-file-system {legacy} {OUTSIDE}")
    job = parse_job_id(cluster.sbatch([
        f"--container-image={spool_container_image}", "--wrap", "echo READY; sleep 3600",
    ]))
    host.jobs.append(job)
    base = f"{CONTAINERS}/job_{job}"
    marker = f"{base}/nhe2e-run-marker"
    for run in range(2):
        wait_job_state(cluster, job, "R")
        descriptor = job_descriptor(host, job)
        assert descriptor["container_rootfs_mode"] == "Extracted", descriptor
        assert not host.exists(marker)
        host.root(f"echo {run} > {marker}")
        mounts = host.root("cat /proc/self/mountinfo")
        assert not any(line.split()[4].startswith(base + "/") for line in mounts.splitlines()), mounts
        cluster.scancel(str(job))
        assert wait_job(cluster, job) == "CA"
        wait_until(lambda: not host.exists(base), 60, 1, "shared-parent rootfs retired")
        assert host.read(f"{legacy}/sentinel") == "legacy\n"
        assert host.read(f"{OUTSIDE}/sentinel") == "outside\n"
        if run == 0:
            cluster.scontrol("requeuehold", str(job))
            wait_job_state(cluster, job, "PD")
            cluster.scontrol("release", str(job))


def test_detached_descendant_mount_preserves_retired_and_resumed_container_contents(host, spool_container_image):
    cluster = host.cluster
    host.root(f"mount --make-shared {CONTAINERS}")
    host.cleanup_later(f"mount --make-private {CONTAINERS}")
    job = parse_job_id(cluster.sbatch([
        f"--container-image={spool_container_image}", "--wrap", "sleep 3600",
    ]))
    host.jobs.append(job)
    wait_job_state(cluster, job, "R")
    assert job_descriptor(host, job)["container_rootfs_mode"] == "Extracted"
    base = f"{CONTAINERS}/job_{job}"
    host.root(f"echo detached-preserved > {base}/usr/nhe2e-detached-sentinel")
    holder, alias = hold_detached_mount(host, f"{base}/usr")
    cluster.scancel(str(job))
    assert wait_job(cluster, job) == "CA"
    wait_until(lambda: not host.exists(base), 60, 1, "container rootfs retired")
    held = "kept container rootfs: a process or bind still holds the retired tree"

    def retired_tree_is_held():
        return any(held in line and f"{CONTAINERS}/spur:trash/job_{job}." in line
                   for line in cluster.spurd_log(0).splitlines())

    wait_until(retired_tree_is_held, 60, 1, "retired rootfs holder check")
    assert host.read(f"{alias}/nhe2e-detached-sentinel") == "detached-preserved\n"
    retired = f"{OWNERS}/spur:retired:job_{job}.*"
    assert host.root(f"ls {retired}").strip()
    host.restart()
    wait_until(retired_tree_is_held, 60, 1, "resumed rootfs holder check")
    assert host.read(f"{alias}/nhe2e-detached-sentinel") == "detached-preserved\n"
    assert host.root(f"ls {retired}").strip()
    release_detached_mount(host, holder)
    host.restart()
    gone = f"if compgen -G {shlex.quote(retired)} >/dev/null; then echo n; else echo y; fi"
    wait_until(lambda: host.root(gone).strip() == "y", 60, 1, "retired rootfs reclaimed after release")
