# Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
# SPDX-License-Identifier: Apache-2.0

"""
Spur native-host cluster management for E2E tests.

Handles SSH connections, binary deployment, cluster startup/teardown,
and CLI wrappers for interacting with the running cluster.
"""

import concurrent.futures
import copy
import contextlib
import os
import re
import shlex
import shutil
import subprocess  # nosec B404
import time
import logging
from pathlib import Path

import paramiko
import pytest
import tomli_w

logger = logging.getLogger(__name__)

BINARIES = ["spurctld", "spurd", "spur", "spurstepd", "spurauthd"]
CLI_SYMLINKS = ["sbatch", "srun", "squeue", "scancel", "sinfo", "scontrol"]
ACCOUNTING_SYMLINKS = ["sacct", "sacctmgr", "sshare", "sreport"]

CONTROLLER_PORT = int(os.environ.get("SPUR_TEST_CONTROLLER_PORT", "6817"))
AGENT_PORT = int(os.environ.get("SPUR_TEST_AGENT_PORT", "6818"))
# HA chaos-test timings. The blip repro needs heartbeat_timeout < blip < tick,
# and heartbeat_timeout must clear spurd's fixed 30s send interval so ordinary
# cadence jitter can never be mistaken for the grace-window bug.
HA_HEARTBEAT_TIMEOUT_SECS = 35
HA_HEALTH_TICK_SECS = 60

# Injected into spurd's own environment (only) at launch so a test can prove the
# daemon's environment does not leak into jobs or into sessions that enter a
# running job (spur exec, srun --overlap, srun --overlap --pty). Job clients run
# over separate SSH exec channels and never see this var, so its presence in a
# session means it leaked from spurd.
DAEMON_ENV_CANARY = "spurd-private-do-not-leak"

# A cluster job's k0s runs as one of these spurd-written systemd units.
K0S_UNITS = ("k0scontroller", "k0sworker")
# Where spurd installs a cluster job's kubeconfig: <dir>/<job id>/kubeconfig.
K8S_JOB_RUN_DIR = "/run/spur/k8s"
K0S_DATA_DIR = "/var/lib/k0s"

# Extracts just the numeric host port for 5432/tcp. inspect returns structured
# data, so this sidesteps parsing the multi-line, IPv4/IPv6-variant `docker port`
# output. Dual-stack publishes both families on the same port, so index 0 suffices.
DOCKER_PORT_INSPECT_FMT = (
    '{{(index (index .NetworkSettings.Ports "5432/tcp") 0).HostPort}}'
)

# Pinned by digest: the mirror intermittently 404s blobs of a re-pushed tag
# whose index it still serves stale. Every registry serves the same digest.
POSTGRES_DIGEST = (
    "sha256:f4610795587492cd4fb887c2dc3de301b813278bb6f616992061141b5f15ac36"
)
POSTGRES_IMAGES = tuple(
    f"{repo}:16-alpine@{POSTGRES_DIGEST}"
    for repo in (
        "mirror.gcr.io/library/postgres",
        "public.ecr.aws/docker/library/postgres",
        "docker.io/library/postgres",
    )
)
IMAGE_PULL_ATTEMPTS = 2
IMAGE_PULL_BACKOFF_SECS = 5


def log_tail_is_leader(log: str) -> bool:
    """Whether *log* ends in a "become leader" not yet followed by "quit leader".
    Takes text, not a node index: offsets from two reads aren't comparable."""
    become = log.rfind("become leader")
    return become != -1 and become > log.rfind("quit leader")


def parse_published_port(inspect_output: str) -> int:
    """Host port from ``docker inspect --format DOCKER_PORT_INSPECT_FMT`` output."""
    port = inspect_output.strip()
    if not port.isdigit():
        raise RuntimeError(f"no published port in docker inspect output: {inspect_output!r}")
    return int(port)


def ensure_docker_image(node: "SshNode", image: str):
    """Pull *image* on *node* unless already present, retrying transient
    registry failures (blob timeouts, 5xx) that would otherwise fail the
    whole fixture."""
    quoted = shlex.quote(image)
    if node.exec_with_exit(f"docker image inspect {quoted} >/dev/null 2>&1")[0] == 0:
        return
    output = ""
    for attempt in range(1, IMAGE_PULL_ATTEMPTS + 1):
        code, output = node.exec_with_exit(f"docker pull -q {quoted}", timeout=300)
        if code == 0:
            return
        logger.warning("docker pull %s failed (attempt %d/%d): %s",
                       image, attempt, IMAGE_PULL_ATTEMPTS, output.strip())
        if attempt < IMAGE_PULL_ATTEMPTS:
            time.sleep(IMAGE_PULL_BACKOFF_SECS * attempt)
    raise RuntimeError(
        f"docker pull {image} failed on {node.host} after {IMAGE_PULL_ATTEMPTS} attempts:\n{output}"
    )


def ensure_any_docker_image(node: "SshNode", images: tuple[str, ...]) -> str:
    """Return the first of *images* that is present or pullable on *node*."""
    for image in images:
        try:
            ensure_docker_image(node, image)
            return image
        except RuntimeError as err:
            logger.warning("%s", err)
    raise RuntimeError(f"none of {images} could be pulled on {node.host}")


# Every cluster's remote working directory starts with this, so processes and job state of
# an earlier test run are recognisable.
E2E_DIR_PREFIX = "/tmp/spur-e2e-"  # nosec B108


def make_remote_dir() -> str:
    """Generate a unique remote working directory path."""
    # Lives on the disposable test VMs, unique per run and removed at teardown.
    return f"{E2E_DIR_PREFIX}{os.getpid()}-{time.time_ns()}"


def deep_merge(base: dict, overrides: dict) -> dict:
    """Deep-merge *overrides* into *base* (mutates and returns *base*).

    - Dicts are merged recursively.
    - Everything else (scalars, lists) is replaced outright.
    """
    for key, value in overrides.items():
        if key in base and isinstance(base[key], dict) and isinstance(value, dict):
            deep_merge(base[key], value)
        else:
            base[key] = value
    return base


@contextlib.contextmanager
def block_agent_port(cluster: "SpurCluster", node_index: int, port: int = AGENT_PORT):
    """Drop the controller's outbound traffic to one node's agent port.

    Blocks on the controller's own OUTPUT chain rather than stopping the
    target's spurd or dropping its inbound traffic, so the node keeps
    heartbeating and stays schedulable — every dispatch to it genuinely
    fails at the RPC layer instead of the node going administratively DOWN.
    Always removes the rule on exit, including when the body raises.
    """
    controller = cluster.nodes[0]
    target = cluster.nodes[node_index].address
    rule_args = f"-d {target} -p tcp --dport {port} -j DROP"
    controller.exec(f"sudo iptables -A OUTPUT {rule_args}")
    try:
        yield
    finally:
        controller.exec_allow_fail(f"sudo iptables -D OUTPUT {rule_args}")


@contextlib.contextmanager
def cut_off_node(cluster: "SpurCluster", node_index: int):
    """Drop one node's heartbeats and the controller's RPCs to it, at the controller.
    Inserted first so an earlier ESTABLISHED accept rule cannot keep live connections up."""
    controller = cluster.nodes[0]
    target = cluster.nodes[node_index].address
    rules = [
        f"INPUT -s {target} -p tcp --dport {CONTROLLER_PORT} -j DROP",
        f"OUTPUT -d {target} -p tcp --dport {AGENT_PORT} -j DROP",
    ]
    added = []
    try:
        for rule in rules:
            controller.exec(f"sudo iptables -I {rule}")
            added.append(rule)
        yield
    finally:
        for rule in added:
            controller.exec_allow_fail(f"sudo iptables -D {rule}")


@contextlib.contextmanager
def block_heartbeats_from(cluster: "SpurCluster", node_index: int, port: int = CONTROLLER_PORT):
    """Drop one node's outbound traffic to every controller's client port, so its
    agent cannot heartbeat but controllers can still reach it. Always undone on exit."""
    node = cluster.nodes[node_index]
    rule_args = f"-p tcp --dport {port} -j DROP"
    node.exec(f"sudo iptables -I OUTPUT {rule_args}")
    try:
        yield
    finally:
        node.exec_allow_fail(f"sudo iptables -D OUTPUT {rule_args}")


@contextlib.contextmanager
def block_controller_port(cluster: "SpurCluster", node_index: int, port: int = CONTROLLER_PORT):
    """Drop inbound traffic to one controller's client port from every node, so no
    heartbeat reaches it while Raft and its calls to agents keep working.
    Always undone on exit."""
    controller = cluster.nodes[node_index]
    sources = ",".join(node.host for node in cluster.nodes)
    rule_args = f"-p tcp --dport {port} -s {sources} -j DROP"
    controller.exec(f"sudo iptables -I INPUT {rule_args}")
    try:
        yield
    finally:
        controller.exec_allow_fail(f"sudo iptables -D INPUT {rule_args}")


@contextlib.contextmanager
def isolate_controller(cluster: "SpurCluster", node_index: int):
    """Cut one controller off from every node both ways, keeping Raft up, so it can
    neither hear a heartbeat nor probe an agent. Always undone on exit."""
    controller = cluster.nodes[node_index]
    hosts = ",".join(node.host for node in cluster.nodes)
    rules = [
        f"INPUT -p tcp --dport {CONTROLLER_PORT} -s {hosts} -j DROP",
        f"OUTPUT -p tcp --dport {AGENT_PORT} -d {hosts} -j DROP",
    ]
    added = []
    try:
        for rule in rules:
            controller.exec(f"sudo iptables -I {rule}")
            added.append(rule)
        yield
    finally:
        for rule in added:
            controller.exec_allow_fail(f"sudo iptables -D {rule}")


# The product's per-job cgroup parent (CGROUP_ROOT in crates/spurd/src/executor.rs);
# a non-root agent has no delegated location of its own, it just fails to create there.
SPUR_CGROUP_ROOT = "/sys/fs/cgroup/spur"

# Where spurd keeps `job<ID>` spool directories (`job_spool_candidates` in
# crates/spurd/src/executor.rs): the first for a root agent, both for a regular user.
# The product fixes them, so a test cluster cannot be given a spool of its own.
SPUR_SPOOL_ROOTS = ("/var/spool/spur", "/tmp/spur")

# Written under remote_dir on each node: the start stamp (its mtime, on the node's own
# clock, is when this cluster's agents were first launched) and the `job_<id>_<attempt>`
# names of the job cgroups whose supervisors were seen alive during teardown.
START_STAMP_NAME = "started.stamp"
OWNED_CGROUPS_NAME = "owned-cgroups"

# The scheduler defaults (crates/spur-core/src/config.rs) the drain bound falls back to,
# the floor spurd applies to a configured kill wait, the slack on top of the longest wait,
# and the cap on the whole drain.
DEFAULT_KILL_WAIT_SECS = 5
DEFAULT_TIMEOUT_KILL_WAIT_SECS = 30
MIN_KILL_WAIT_SECS = 5
DRAIN_MARGIN_SECS = 15
DRAIN_CAP_SECS = 60

# Upper bounds (seconds) for the remote commands of one phase. The scripts bound their
# own loops; these only guard against an ssh channel that never answers.
PROBE_TIMEOUT = 30
FINAL_CLEANUP_TIMEOUT = 90
STALE_CLEANUP_TIMEOUT = 90

# Processes whose command line may mention a cluster directory but that are never
# job workload: container/k8s runtimes, the database, sshd.
_SWEEP_PROTECTED_COMM = (
    "sshd|k0s|kubelet|containerd*|dockerd|docker-proxy|runc|etcd|kube-*|postgres*"
)

# Shell functions shared by the teardown and the start-up cleanup. A caller sets `cg_root`
# (the parent of the `job_<id>_<attempt>` cgroups) first. They never act outside
# `$cg_root/job_*`, never rm -rf a cgroup (cgroupfs control files cannot be removed) and
# treat a cgroup as populated while any pid it lists still has a /proc entry.
_JOB_STATE_FUNCTIONS = r"""
cg_members() {
  local d
  for d in $(find "$1" -type d 2>/dev/null); do cat "$d/cgroup.procs" 2>/dev/null; done
}
cg_populated() {
  local p
  for p in $(cg_members "$1"); do [ -d "/proc/$p" ] && return 0; done
  return 1
}
cg_kill() {
  local j=$1 d pid
  for d in $(find "$j" -type d 2>/dev/null); do echo 0 > "$d/cgroup.freeze" 2>/dev/null; done
  if [ -e "$j/cgroup.kill" ] && echo 1 > "$j/cgroup.kill" 2>/dev/null; then return 0; fi
  for pid in $(cg_members "$j"); do
    if [ "$pid" -gt 1 ] && [ "$pid" != "$$" ]; then kill -KILL "$pid" 2>/dev/null; fi
  done
}
cg_reap() {
  local i=0 pending j
  while [ "$i" -lt 100 ]; do
    pending=0
    for j in "$@"; do
      if cg_populated "$j"; then
        pending=1
        if [ $((i % 20)) -eq 0 ]; then cg_kill "$j"; fi
      fi
    done
    [ "$pending" -eq 0 ] && break
    sleep 0.1
    i=$((i + 1))
  done
}
cg_remove() {
  local d err rc=0
  for d in $(find "$1" -depth -type d 2>/dev/null); do
    case $d in "$cg_root"/job_*) ;; *) continue;; esac
    if err=$(rmdir "$d" 2>&1); then
      echo "REMOVED cgroup $d"
    else
      echo "WARN could not remove cgroup $d: $err"; rc=1
    fi
  done
  return $rc
}
cg_job_dirs() {
  local j
  [ -d "$cg_root" ] || return 0
  for j in "$cg_root"/job_[0-9]*_[0-9]*; do
    if [ -d "$j" ] && [ ! -L "$j" ] && [[ ${j##*/} =~ ^job_[0-9]+_[0-9]+$ ]]; then echo "$j"; fi
  done
}
refers_to() {
  local p=$1 dir=$2 cwd
  grep -aqF -- "$dir" "/proc/$p/cmdline" "/proc/$p/environ" 2>/dev/null && return 0
  cwd=$(readlink "/proc/$p/cwd" 2>/dev/null) || return 1
  case $cwd in "$dir"|"$dir"/*) return 0;; esac
  return 1
}
any_member_refers_to() {
  local p
  for p in $(cg_members "$1"); do refers_to "$p" "$2" && return 0; done
  return 1
}
reap_procs() {
  local pids=$* p alive i=0
  [ -n "$pids" ] || return 0
  kill -CONT $pids 2>/dev/null; kill -TERM $pids 2>/dev/null
  while [ "$i" -lt 10 ]; do
    alive=""
    for p in $pids; do kill -0 "$p" 2>/dev/null && alive="$alive $p"; done
    [ -n "$alive" ] || return 0
    sleep 0.2
    i=$((i + 1))
  done
  kill -KILL $alive 2>/dev/null
}
spool_holders() {
  find /proc/[0-9]*/cwd /proc/[0-9]*/fd -maxdepth 1 -lname '*' -printf '%l\n' 2>/dev/null
}
spool_dirs() {
  local root d
  for root in "$@"; do
    for d in "$root"/job[0-9]*; do
      if [ -d "$d" ] && [ ! -L "$d" ] && [[ ${d##*/} =~ ^job[0-9]+$ ]]; then echo "$d"; fi
    done
  done
}
spool_held() {
  local l
  while IFS= read -r l; do
    case $l in "$1"|"$1"/*) return 0;; esac
  done <<< "$holders"
  return 1
}
spool_remove() {
  if [ -n "$holders" ] && spool_held "$1"; then echo "LEFT spool $1: a live process has it open"; return 0; fi
  rm -rf -- "$1" 2>/dev/null
  if [ -e "$1" ]; then echo "WARN could not remove spool $1"; else echo "REMOVED spool $1"; fi
}
"""

# Run as `bash -c SCRIPT _ STEPD_RE AGENT_RE STATE_DIR OWNED_FILE`. Reports whether this
# cluster's agent is up and how many of its supervisors run (`STEPDS live=N stopped=M`,
# stopped meaning SIGSTOPped), and records the cgroup each supervisor owns (its command line
# is `spurstepd STATE_DIR JOB_ID ATTEMPT ...`) so that teardown can tell this cluster's job
# cgroups from anyone else's after the supervisors are gone.
STEPD_PROBE_SCRIPT = r"""
sre=$1; are=$2; state=$3; owned=$4
if pgrep -f -- "$are" >/dev/null 2>&1; then echo "AGENT alive"; else echo "AGENT dead"; fi
live=0; stopped=0
for p in $(pgrep -f -- "$sre"); do
  st=$(ps -o stat= -p "$p" 2>/dev/null) || continue
  case $st in T*) stopped=$((stopped + 1));; *) live=$((live + 1));; esac
  mapfile -t a < <(tr '\0' '\n' < "/proc/$p/cmdline" 2>/dev/null)
  if [ "${a[1]}" = "$state" ] && [ -n "${a[2]}" ] && [ -n "${a[3]}" ]; then
    echo "job_${a[2]}_${a[3]}" >> "$owned"
  fi
done
echo "STEPDS live=$live stopped=$stopped"
"""

# Run as `bash -c SCRIPT _ MODE BUDGET STEPD_RE BIN_DIR` with the CLI environment set. MODE
# `jobs` first cancels every unfinished job and waits for the controller to list none; both
# modes then wait for this cluster's supervisors on the node to be gone, so each one finishes
# its own teardown (cgroup, spool, epilog). Bounded by BUDGET seconds; always exits 0 unless
# the controller cannot be asked.
DRAIN_SCRIPT = r"""
mode=$1; budget=$2; sre=$3; bin=$4
end=$((SECONDS + budget))
live_stepds() {
  local p st n=0
  for p in $(pgrep -f -- "$sre"); do
    st=$(ps -o stat= -p "$p" 2>/dev/null) || continue
    case $st in T*) ;; *) n=$((n + 1));; esac
  done
  echo $n
}
if [ "$mode" = jobs ]; then
  ids=$(timeout 10 "$bin/squeue" -h -o %i 2>/dev/null) || { echo "DRAIN controller-unreachable"; exit 3; }
  ids=$(echo $ids)
  if [ -n "$ids" ]; then
    echo "DRAIN cancelling $ids"
    timeout 30 "$bin/scancel" $ids >/dev/null 2>&1
  fi
  left=""
  while [ "$SECONDS" -lt "$end" ]; do
    left=$(timeout 10 "$bin/squeue" -h -o %i 2>/dev/null) || { echo "DRAIN lost-controller"; left=""; break; }
    [ -z "$left" ] && break
    sleep 0.3
  done
  [ -z "$left" ] || echo "DRAIN jobs-left $(echo $left)"
fi
while [ "$SECONDS" -lt "$end" ]; do
  [ "$(live_stepds)" -eq 0 ] && break
  sleep 0.3
done
echo "DRAIN stepds-left $(live_stepds)"
"""

# Run as `bash -c SCRIPT _ REMOTE_DIR STEPD_RE CG_ROOT STAMP OWNED_FILE SPOOL_ROOT...` once the
# daemons are dead. Kills this cluster's supervisors, then acts on what is still left, each time
# only with evidence that it is this cluster's:
#  - a `job_*` cgroup is killed and removed if a process below it refers to REMOTE_DIR (command
#    line, environment or cwd), or if its name is in OWNED_FILE and it was created at or after the
#    STAMP file's mtime (an older namesake is someone else's); an empty one is removed only if it
#    was created at or after that mtime; any other is left alone;
#  - a `job<N>` spool dir created at or after STAMP is removed unless a live process has its
#    cwd or an open file in it.
# Prints REMOVED / LEFT / WARN lines.
FINAL_CLEANUP_SCRIPT = (
    _JOB_STATE_FUNCTIONS
    + r"""
remote=$1; sre=$2; cg_root=$3; stamp=$4; owned=$5; shift 5
reap_procs $(pgrep -f -- "$sre")

stamp_epoch=$(stat -c %Y "$stamp" 2>/dev/null) || stamp_epoch=""
born_at_or_after_stamp() {
  local b
  [ -n "$stamp_epoch" ] || return 1
  b=$(stat -c %W "$1" 2>/dev/null)
  case $b in ''|0|*[!0-9]*) b=$(stat -c %Z "$1" 2>/dev/null);; esac
  case $b in ''|*[!0-9]*) return 1;; esac
  [ "$b" -ge "$stamp_epoch" ]
}

targets=()
for j in $(cg_job_dirs); do
  if any_member_refers_to "$j" "$remote"; then
    targets+=("$j")
  elif grep -qxF -- "${j##*/}" "$owned" 2>/dev/null && born_at_or_after_stamp "$j"; then
    targets+=("$j")
  elif ! cg_populated "$j" && born_at_or_after_stamp "$j"; then
    targets+=("$j")
  else
    echo "LEFT cgroup $j: no evidence it belongs to this test cluster"
  fi
done
if [ "${#targets[@]}" -gt 0 ]; then
  cg_reap "${targets[@]}"
  for j in "${targets[@]}"; do cg_remove "$j"; done
fi

holders=$(spool_holders)
for d in $(spool_dirs "$@"); do
  if born_at_or_after_stamp "$d"; then
    spool_remove "$d"
  else
    echo "LEFT spool $d: not created by this test cluster"
  fi
done
exit 0
"""
)

# Run as `bash -c SCRIPT _ CG_ROOT E2E_PREFIX STEPD_RE SPOOL_ROOT...` before a cluster starts, to
# clear what a dead earlier run left that would collide with this cluster's job ids (they
# restart at 1):
#  - supervisors of an earlier e2e cluster (command line under E2E_PREFIX) are killed;
#  - a populated `job_*` cgroup is killed and removed only if a process in it refers to
#    E2E_PREFIX, else it is left; an empty one is removed;
#  - a `job<N>` spool dir is removed unless a live process has its cwd or an open file in it.
STALE_CLEANUP_SCRIPT = (
    _JOB_STATE_FUNCTIONS
    + r"""
cg_root=$1; prefix=$2; sre=$3; shift 3
reap_procs $(pgrep -f -- "$sre")

targets=()
for j in $(cg_job_dirs); do
  if ! cg_populated "$j"; then
    targets+=("$j")
  elif any_member_refers_to "$j" "$prefix"; then
    targets+=("$j")
  else
    echo "LEFT cgroup $j: populated, with no sign of an earlier test cluster"
  fi
done
if [ "${#targets[@]}" -gt 0 ]; then
  cg_reap "${targets[@]}"
  for j in "${targets[@]}"; do cg_remove "$j"; done
fi

holders=$(spool_holders)
for d in $(spool_dirs "$@"); do spool_remove "$d"; done
exit 0
"""
)

# Run as `bash -c SCRIPT _ DIR REGEX`. Finds processes tied to the cluster dir DIR
# by command line / environment (REGEX, bracketed so grep cannot match itself) or
# by cwd (DIR as a glob prefix), never the collecting shell, its ancestors, their
# direct children, pid 1 or protected runtimes. CONT+TERM, bounded wait, KILL.
PROCESS_SWEEP_SCRIPT = r"""
dir=$1; re=$2
ppid_of() { local s; s=$(cat /proc/$1/stat 2>/dev/null) || return 1; s=${s##*) }; set -- $s; echo "$2"; }
anc=" $$ "; p=$$
while :; do
  p=$(ppid_of "$p") || break
  [ "${p:-0}" -gt 1 ] || break
  anc="$anc$p "
done
cand=$(
  { grep -alE -- "$re" /proc/[0-9]*/cmdline /proc/[0-9]*/environ 2>/dev/null | sed 's#^/proc/\([0-9]*\)/.*#\1#'
    find /proc/[0-9]* -maxdepth 1 -name cwd -lname "$dir*" 2>/dev/null | sed 's#^/proc/\([0-9]*\)/.*#\1#'
  } | sort -un
)
pids=""
for p in $cand; do
  [ "$p" -gt 1 ] || continue
  case $anc in *" $p "*) continue;; esac
  pp=$(ppid_of "$p") || continue
  case $anc in *" $pp "*) continue;; esac
  comm=$(cat /proc/$p/comm 2>/dev/null) || continue
  case $comm in @COMM@) continue;; esac
  pids="$pids $p"
done
[ -n "$pids" ] || exit 0
echo "sweeping:$pids"
kill -CONT $pids 2>/dev/null; kill -TERM $pids 2>/dev/null
i=0
while [ "$i" -lt 25 ]; do
  alive=""
  for p in $pids; do kill -0 "$p" 2>/dev/null && alive="$alive $p"; done
  [ -n "$alive" ] || exit 0
  sleep 0.2
  i=$((i + 1))
done
echo "killing:$alive"
kill -KILL $alive 2>/dev/null
exit 0
""".replace("@COMM@", _SWEEP_PROTECTED_COMM)


def bracket_regex(text: str) -> str:
    """An ERE matching *text* literally whose own text cannot match itself
    (the first character is bracketed, as is every non-word character)."""
    out = []
    for i, ch in enumerate(text):
        out.append(f"[{ch}]" if (i == 0 or not (ch.isalnum() or ch == "_")) else ch)
    return "".join(out)


def bash_script_command(script: str, *args: str, runner: str = "") -> str:
    """A remote command running *script* with *args* as `$1`, `$2`, ... under *runner*."""
    quoted = " ".join(shlex.quote(a) for a in args)
    return f"{runner}bash -c {shlex.quote(script)} _ {quoted}".rstrip()


def privilege_probe(sudo_prefix: str, always: bool) -> str:
    """Shell that defines `priv`, which runs its arguments as root when sudo works on the node
    (always, for a root agent) and as the ssh user otherwise, with one probe per call."""
    elevated = f'priv() {{ {sudo_prefix}"$@"; }}'
    if always:
        return elevated
    return f'if {sudo_prefix}true >/dev/null 2>&1; then {elevated}; else priv() {{ "$@"; }}; fi'


def stepd_regex(state_dir: str) -> str:
    """Matches the command line of a supervisor spurd started with *state_dir*."""
    return bracket_regex(f"spurstepd {state_dir} ")


def kill_wait_bound_secs(scheduler_overrides: dict) -> int:
    """How long a teardown waits for jobs to stop: the longest kill wait the cluster is
    configured with, plus a margin, capped."""
    waits = (
        scheduler_overrides.get("kill_wait_secs", DEFAULT_KILL_WAIT_SECS),
        scheduler_overrides.get("timeout_kill_wait_secs", DEFAULT_TIMEOUT_KILL_WAIT_SECS),
    )
    longest = max(max(int(w), MIN_KILL_WAIT_SECS) for w in waits)
    return min(longest + DRAIN_MARGIN_SECS, DRAIN_CAP_SECS)


def process_sweep_command(remote_dir: str, sudo_prefix: str = "") -> str:
    """Remote command that kills job processes that belong to the cluster in *remote_dir*."""
    return bash_script_command(
        PROCESS_SWEEP_SCRIPT, remote_dir, bracket_regex(remote_dir), runner=sudo_prefix
    )


class SshNode:
    """SSH connection to a single test node."""

    def __init__(self, host: str, user: str, password: str | None = None,
                 key_path: str | None = None, port: int = 22, address: str | None = None):
        self.host = host
        # Where other nodes/daemons reach this node, e.g. the underlay IP
        # behind an SSH tunnel's `localhost`. Defaults to `host`.
        self.address = address or host
        self.user = user
        self.client = paramiko.SSHClient()
        # Test nodes are disposable VMs re-provisioned per run, so there is no stable host key to pin.
        self.client.set_missing_host_key_policy(paramiko.AutoAddPolicy())  # nosec B507

        connect_kwargs = {"hostname": host, "port": port, "username": user}
        if key_path:
            connect_kwargs["key_filename"] = key_path
        elif password:
            connect_kwargs["password"] = password
        else:
            connect_kwargs["allow_agent"] = True

        self.client.connect(**connect_kwargs)
        self._sftp = None

    @property
    def sftp(self) -> paramiko.SFTPClient:
        if self._sftp is None:
            self._sftp = self.client.open_sftp()
        return self._sftp

    def _run(self, cmd: str, timeout: int | None = None) -> tuple[int, str, str]:
        """Run a command via SSH. Returns (exit_code, stdout, stderr). The one
        place that drives the channel; higher-level helpers shape the result.

        With *timeout* (seconds), the channel is closed at the deadline and the
        exit code is -1, with whatever output arrived until then."""
        # Running shell commands on the disposable test VMs is the harness's job;
        # inputs come from harness constants and test fixtures.
        _, stdout, stderr = self.client.exec_command(cmd)  # nosec B601
        if timeout is not None:
            deadline = time.time() + timeout
            while not stdout.channel.exit_status_ready():
                if time.time() > deadline:
                    stdout.channel.close()
                    return -1, stdout.read().decode(), stderr.read().decode()
                time.sleep(0.1)
        exit_code = stdout.channel.recv_exit_status()
        return exit_code, stdout.read().decode(), stderr.read().decode()

    def exec(self, cmd: str, check: bool = True) -> str:
        """Run a command via SSH. Returns stdout. Raises on non-zero exit if check=True."""
        exit_code, out, err = self._run(cmd)
        if check and exit_code != 0:
            raise RuntimeError(
                f"Command failed on {self.host} (exit {exit_code}): {cmd}\n"
                f"stdout: {out}\nstderr: {err}"
            )
        return out

    def exec_allow_fail(self, cmd: str) -> str:
        """Run a command, returning stdout+stderr regardless of exit code."""
        _, out, err = self._run(cmd)
        return out + err

    def exec_with_exit(self, cmd: str, timeout: int | None = None) -> tuple[int, str]:
        """Run a command, returning (exit_code, combined stdout+stderr)."""
        exit_code, out, err = self._run(cmd, timeout=timeout)
        return exit_code, out + err

    def upload(self, local_path: str, remote_path: str):
        """Upload a local file to the remote node."""
        self.sftp.put(local_path, remote_path)

    def write_file(self, remote_path: str, content: str, mode: int | None = None):
        """Write string content to a remote file, optionally setting permissions."""
        with self.sftp.open(remote_path, "w") as f:
            f.write(content)
        if mode is not None:
            self.sftp.chmod(remote_path, mode)

    def read_file(self, remote_path: str) -> str:
        """Read a remote file. Returns empty string if file doesn't exist."""
        return self.exec(f"cat '{remote_path}' 2>/dev/null || true", check=False)

    def close(self):
        if self._sftp:
            self._sftp.close()
        self.client.close()


def _upload_binary(nodes: list[SshNode], local_path: Path, bin_dir: str, name: str):
    local_size = local_path.stat().st_size
    for node in nodes:
        remote_path = f"{bin_dir}/{name}"
        remote_size = node.exec_allow_fail(
            f"stat -c%s '{remote_path}' 2>/dev/null || echo 0"
        ).strip()
        if remote_size == str(local_size):
            logger.debug("Binary %s already present on %s", name, node.host)
            continue
        logger.info("Uploading %s to %s", name, node.host)
        node.upload(str(local_path), remote_path)
        node.exec(f"chmod +x '{remote_path}'")


def ensure_bins(nodes: list[SshNode], binaries_dir: str, bin_dir: str,
                with_accounting: bool = False, with_mpi_plugin: bool = False):
    """
    Upload binaries to all nodes if not already present (or size differs).
    bin_dir is the remote directory where binaries are installed.

    When *with_accounting* is True, also create accounting CLI symlinks.
    """
    for node in nodes:
        node.exec(f"mkdir -p '{bin_dir}'")

    binaries = BINARIES
    symlinks = CLI_SYMLINKS + (ACCOUNTING_SYMLINKS if with_accounting else [])

    for name in binaries:
        local_path = Path(binaries_dir) / name
        if not local_path.is_file():
            raise FileNotFoundError(
                f"Missing binary: {local_path}\n"
                f"Set SPUR_TEST_BINARIES_DIR or run: cargo build --release"
            )
        _upload_binary(nodes, local_path, bin_dir, name)

    # Create CLI symlinks
    symlink_cmd = (
        f"cd '{bin_dir}' && "
        + " && ".join(f"ln -sf spur {cmd} 2>/dev/null || true" for cmd in symlinks)
    )
    for node in nodes:
        node.exec_allow_fail(symlink_cmd)

    if with_mpi_plugin:
        plugin_local = os.environ.get("SPUR_TEST_MPI_PLUGIN", "").strip()
        if not plugin_local:
            plugin_local = str(Path(binaries_dir).parent / "lib" / "spur" / "spur_mpi_pmix.so")
            if not Path(plugin_local).is_file():
                plugin_local = str(Path(binaries_dir) / "libspur_mpi_pmix.so")
        plugin_path = Path(plugin_local)
        if not plugin_path.is_file():
            raise FileNotFoundError(
                f"Missing MPI plugin: {plugin_path}\n"
                "Build with: cargo build --release -p spur-mpi-pmix\n"
                "Or set SPUR_TEST_MPI_PLUGIN"
            )
        remote_plugin_dir = str(Path(bin_dir).parent / "lib" / "spur")
        for node in nodes:
            node.exec(f"mkdir -p '{remote_plugin_dir}'")
            remote_plugin = f"{remote_plugin_dir}/spur_mpi_pmix.so"
            node.upload(str(plugin_path), remote_plugin)

    logger.info("Binaries ready at %s on all nodes", bin_dir)


class SpurCluster:
    """
    Manages a Spur cluster lifecycle on remote nodes.

    Starts controller + agents in a unique working directory,
    waits for the cluster to become ready, and tears everything down.
    """

    # Payload carried by build_imported_container_image(): a directory that
    # exists only inside the image, so a bare command name resolves there
    # only when the image's own PATH reaches the container.
    IMAGE_ONLY_BIN_DIR = "/opt/img/bin"
    IMAGE_PAYLOAD = "img-payload"
    IMAGE_PAYLOAD_MARKER = "IMAGE_PAYLOAD_OK"

    # Real public image pulled by pull_container_image(). Its config.Env holds
    # PATH (first entry below), LANG and PYTHON_VERSION, none of which the job
    # environment supplies. Pinned so those expectations stay true.
    TEST_IMAGE = "mirror.gcr.io/library/python:3.11-slim"
    TEST_IMAGE_REGISTRY = "mirror.gcr.io"
    TEST_IMAGE_PATH_HEAD = "/usr/local/bin"

    def __init__(self, nodes: list[SshNode], remote_dir: str, bin_dir: str):
        self.nodes = nodes
        self.node_names: list[str] = []
        self.remote_dir = remote_dir
        self.bin_dir = bin_dir
        self.etc_dir = f"{remote_dir}/etc"
        self.state_dir = f"{remote_dir}/state"
        self.log_dir = f"{remote_dir}/log"
        self.controller_addr = f"http://{nodes[0].address}:{CONTROLLER_PORT}"
        self.config_overrides: dict = {}
        self.agent_as_root: bool = False
        self.agent_labels: dict[int, dict[str, str]] = {}
        # Extra environment variables injected into spurd's own launch env (e.g.
        # SPUR_INVENTORY_REFRESH_SECS to drive the inventory-refresh loop fast in
        # tests). Applied by _spurd_start_cmd for both fresh start and restart.
        self.agent_env: dict[str, str] = {}
        self.agent_token: str | None = None
        self.accounting_enabled: bool = False
        self._pg_container = f"spur-e2e-pg-{os.getpid()}-{time.time_ns()}"
        self._pg_port: int | None = None
        self.cli_env: dict[str, str] = {}
        # Cluster jobs (sbatch --k8s) a test submitted, so its fixture can end them.
        self.k8s_job_ids: list[int] = []
        # Whether this cluster ever launched a controller / agents. Teardown only drains jobs and
        # cleans job cgroups and spool dirs for a cluster that did.
        self._controller_started = False
        self._agents_started = False
        self.daemon_env: dict[str, str] = {}
        self.controller_env: dict[str, str] = {}
        # Node indices running spurctld. Only index 0 outside start_ha().
        self._controller_node_indices: list[int] = [0]
        self._raft_port = 6821
        # Wall-clock (this process's clock) when start_ha()'s first leader was
        # observed — lets a test wait out the grace window from a known origin.
        self.ha_leader_elected_at: float | None = None
        # When the HA controllers were launched. Health ticks run from process
        # start, so this is the phase origin for aligning a chaos window.
        self.ha_controllers_started_at: float | None = None

    @property
    def ha_controller_count(self) -> int:
        return len(self._controller_node_indices)

    @property
    def _db_url(self) -> str:
        if self._pg_port is None:
            raise RuntimeError(
                "Postgres host port unresolved: _start_postgres() must run before "
                "the controller config is written"
            )
        return f"postgresql://spur:spur@127.0.0.1:{self._pg_port}/spur"

    # --- Lifecycle ---

    def provision(self):
        """Create remote dirs and resolve hostnames.

        After this call the cluster infrastructure is ready (dirs exist,
        hostnames known) but no daemons are running.  Call :meth:`start`
        to bring up the cluster with a specific configuration.
        """
        self._create_dirs()
        self._resolve_hostnames()
        logger.info("Cluster provisioned: %s", self.node_names)

    def start(
        self,
        config_overrides: dict | None = None,
        kill_stale: bool = True,
        agent_as_root: bool = False,
        agent_labels: dict[int, dict[str, str]] | None = None,
    ):
        """Write config and start all daemons.

        *config_overrides* is deep-merged into the default config.
        Requires :meth:`provision` to have been called first.

        When *kill_stale* is True (default), any lingering spurctld/spurd
        processes on the nodes are killed before starting fresh.

        When *agent_as_root* is True, spurd is launched via sudo on each
        node (rootful agent). spurctld always runs as the SSH user.

        *agent_labels* maps node index to a dict of labels that will be
        passed as ``--label key=value`` args to spurd on that node.
        """
        if not self.node_names:
            raise RuntimeError("provision() must be called before start()")
        self.agent_as_root = agent_as_root
        self.agent_labels = agent_labels or {}
        if kill_stale:
            self._kill_controller(broad=True)
            self._kill_agents(use_sudo=False, broad=True)
            self._kill_agents(use_sudo=True, broad=True)  # best-effort for rootful
            self._clear_stale_job_state()
        if self.accounting_enabled:
            self._start_postgres()
        self.start_controller(config_overrides, kill_stale=False)
        self.start_agents(kill_stale=False)
        self.wait_ready()
        logger.info(
            "Cluster ready: %s (agent_as_root=%s)",
            self.node_names,
            self.agent_as_root,
        )

    def stop(self):
        """Kill all daemons but keep the working directory intact."""
        self.stop_agents()
        self.stop_controller()
        self._kill_mint()
        if self.accounting_enabled:
            self._stop_postgres()

    def start_controller(self, config_overrides: dict | None = None, kill_stale: bool = True):
        """Start only spurctld. Writes config and waits for it to be ready.

        Use :meth:`start_agents` afterward to bring up agents separately.
        """
        if not self.node_names:
            raise RuntimeError("provision() must be called first")
        self.config_overrides = config_overrides or {}
        if kill_stale:
            self._kill_controller()
        self._write_config()
        self._start_controller()
        time.sleep(2)

    def start_agents(self, token: str | None = None, kill_stale: bool = True):
        """Start spurd on all nodes, optionally with a join token."""
        self.agent_token = token
        if kill_stale:
            self._kill_agents(use_sudo=self.agent_as_root)
        self._start_agents()

    def enable_accounting(self):
        """Opt in to accounting + Postgres. Call before provision()/start().

        Requires Docker on node 0.
        Raises RuntimeError if the prerequisites are missing — callers (the
        accounting_cluster fixture) translate that into a pytest skip.
        """
        node = self.nodes[0]
        # `docker info` (not `command -v docker`) so an unreachable daemon socket skips, not errors.
        if node.exec_allow_fail("docker info >/dev/null 2>&1 && echo ok").strip() != "ok":
            raise RuntimeError("docker not usable on node 0; cannot run accounting")
        self.accounting_enabled = True

    def stop_controller(self):
        """Kill spurctld only."""
        self._kill_controller()

    def stop_agents(self):
        """Kill spurd on all nodes only."""
        self._kill_agents(use_sudo=self.agent_as_root)

    def deploy(
        self,
        config_overrides: dict | None = None,
        agent_as_root: bool = False,
        agent_labels: dict[int, dict[str, str]] | None = None,
    ):
        """Provision + start in one call."""
        self.provision()
        if agent_as_root:
            self.root_agent_preflight()
        self.start(config_overrides, agent_as_root=agent_as_root, agent_labels=agent_labels)

    def teardown(self):
        """Stop jobs gracefully, kill all daemons, clean what is left and remove the working
        directory. Best effort: a failure of the cleanup is logged, never raised."""
        if self._agents_started:
            self._drain_jobs()
        self.stop()
        if self._agents_started:
            self._final_cleanup()
        else:
            self._on_all_nodes(
                "remove the working dir", lambda i: self._privileged(i, [f"rm -rf '{self.remote_dir}'"]),
                PROBE_TIMEOUT,
            )
        logger.info("Cluster torn down")

    # --- Teardown and start-up cleanup ---

    def _node_label(self, index: int) -> str:
        return self.node_names[index] if index < len(self.node_names) else self.nodes[index].host

    def _on_all_nodes(
        self, what: str, command_for, timeout: int, indices: list[int] | None = None
    ) -> dict[int, tuple[int, str]]:
        """Run `command_for(index)` on the nodes in parallel, one bounded ssh command each.
        Returns each answering node's (exit code, output); a node that fails is logged."""
        targets = list(range(len(self.nodes))) if indices is None else indices
        if not targets:
            return {}

        def run(index: int):
            try:
                return index, self.nodes[index].exec_with_exit(command_for(index), timeout=timeout)
            except Exception as e:  # cleanup must not mask the test's own result
                logger.warning("%s on %s failed: %s", what, self._node_label(index), e)
                return index, None

        with concurrent.futures.ThreadPoolExecutor(max_workers=len(targets)) as pool:
            return {i: r for i, r in pool.map(run, targets) if r is not None}

    def _privileged(self, index: int, commands: list[str]) -> str:
        """One remote command line running each of *commands* through `priv` (root when sudo is
        available on the node, always for a root agent)."""
        probe = privilege_probe(self._sudo_prefix(), always=self.agent_as_root)
        return "; ".join([probe, *(f"priv {c}" for c in commands)])

    def _state_paths(self) -> tuple[str, str]:
        return f"{self.remote_dir}/{START_STAMP_NAME}", f"{self.remote_dir}/{OWNED_CGROUPS_NAME}"

    def _log_cleanup_output(self, index: int, output: str):
        for line in output.splitlines():
            if line.startswith("WARN "):
                logger.warning("job state cleanup on %s: %s", self._node_label(index), line[5:])
            elif line.startswith(("REMOVED ", "LEFT ", "DRAIN ")):
                logger.info("job state cleanup on %s: %s", self._node_label(index), line)

    def _drain_jobs(self):
        """Cancel every unfinished job and wait, bounded, until no job is listed and none of this
        cluster's supervisors is left, so each supervisor removes its own cgroup and spool dir.

        Skipped when there is nobody to drain through: no controller was started, the controller
        does not answer, an agent that hosts a supervisor is down, or a supervisor is frozen
        (the kill below handles those)."""
        _, owned = self._state_paths()
        probes = self._on_all_nodes(
            "supervisor probe",
            lambda i: bash_script_command(
                STEPD_PROBE_SCRIPT, stepd_regex(self.state_dir),
                bracket_regex(f"spurd -f {self.etc_dir}/spur.conf"), self.state_dir, owned,
            ),
            PROBE_TIMEOUT,
        )
        hosting, stopped, agent_down = [], False, False
        for i, (_, out) in probes.items():
            live = re.search(r"STEPDS live=(\d+) stopped=(\d+)", out)
            if not live or (int(live.group(1)) + int(live.group(2))) == 0:
                continue
            hosting.append(i)
            stopped = stopped or int(live.group(2)) > 0
            agent_down = agent_down or "AGENT alive" not in out
        if not hosting:
            return
        if not self._controller_started or stopped or agent_down:
            logger.info(
                "not draining jobs (controller started: %s, frozen supervisor: %s, agent down: %s)",
                self._controller_started, stopped, agent_down,
            )
            return
        budget = kill_wait_bound_secs(self.config_overrides.get("scheduler", {}))
        regex = stepd_regex(self.state_dir)
        env = " ".join(self._cli_env_assignments())

        def drain(index: int, mode: str) -> str:
            return f"{env} " + bash_script_command(DRAIN_SCRIPT, mode, str(budget), regex, self.bin_dir)

        first = self._on_all_nodes("job drain", lambda i: drain(i, "jobs"), budget + 60, indices=[0])
        for i, (code, out) in first.items():
            self._log_cleanup_output(i, out)
        if not first or first[0][0] == 3:
            return
        rest = [i for i in hosting if i != 0]
        for i, (_, out) in self._on_all_nodes(
            "supervisor drain", lambda i: drain(i, "stepds"), budget + 20, indices=rest
        ).items():
            self._log_cleanup_output(i, out)

    def _final_cleanup(self):
        """Kill this cluster's supervisors, clean job cgroups and spool dirs that are provably
        this cluster's, sweep its stray processes and remove the working directory."""
        stamp, owned = self._state_paths()

        def command(index: int) -> str:
            final = bash_script_command(
                FINAL_CLEANUP_SCRIPT, self.remote_dir, stepd_regex(self.state_dir),
                SPUR_CGROUP_ROOT, stamp, owned, *SPUR_SPOOL_ROOTS,
            )
            sweep = process_sweep_command(self.remote_dir)
            return self._privileged(index, [final, sweep, f"rm -rf '{self.remote_dir}'"])

        for i, (_, out) in self._on_all_nodes("final cleanup", command, FINAL_CLEANUP_TIMEOUT).items():
            self._log_cleanup_output(i, out)

    def _clear_stale_job_state(self):
        """Before a cluster starts: remove what a dead earlier run left that would collide with
        this cluster's job ids (they restart at 1). Populated job cgroups with no sign of an
        earlier test cluster, and spool dirs a live process has open, are left and logged."""

        def command(index: int) -> str:
            stale = bash_script_command(
                STALE_CLEANUP_SCRIPT, SPUR_CGROUP_ROOT, E2E_DIR_PREFIX,
                bracket_regex(f"spurstepd {E2E_DIR_PREFIX}"), *SPUR_SPOOL_ROOTS,
            )
            return self._privileged(index, [stale])

        for i, (_, out) in self._on_all_nodes(
            "stale job state cleanup", command, STALE_CLEANUP_TIMEOUT
        ).items():
            self._log_cleanup_output(i, out)

    # --- CLI wrappers ---

    def _cli_env_assignments(self, controller_addr: str | None = None) -> list[str]:
        parts = [
            f"SPUR_CONTROLLER_ADDR={shlex.quote(controller_addr or self.controller_addr)}",
            f"PATH={shlex.quote(self.bin_dir)}:$PATH",
            f"SPUR_CONF={shlex.quote(self.etc_dir)}/spur.conf",
        ]
        for key, value in self.cli_env.items():
            parts.append(f"{key}={shlex.quote(str(value))}")
        return parts

    def _cli_command(
        self,
        args: list[str],
        controller_addr: str | None = None,
        run_as: str | None = None,
        extra_env: dict[str, str] | None = None,
        close_stdin: bool = False,
    ) -> str:
        """Build the remote command line for a CLI invocation. With *run_as*
        set, wrap it in ``sudo -u <user> env ...`` so the controller derives the
        invoking account from that user. With *close_stdin* the CLI's own stdin
        is ``/dev/null``: under sudo the redirect is inside ``sh -c``, so a
        password line piped to ``sudo -S`` can never reach the CLI."""
        parts = self._cli_env_assignments(controller_addr)
        for key, value in (extra_env or {}).items():
            parts.append(f"{key}={shlex.quote(str(value))}")
        parts.append(shlex.quote(f"{self.bin_dir}/{args[0]}"))
        parts.extend(shlex.quote(a) for a in args[1:])
        cmd = " ".join(parts)
        if run_as is None:
            return f"{cmd} </dev/null" if close_stdin else cmd
        if close_stdin:
            inner = shlex.quote(f"exec env {cmd} </dev/null")
            return f"{self._sudo_prefix()}-u {shlex.quote(run_as)} sh -c {inner}"
        return f"{self._sudo_prefix()}-u {shlex.quote(run_as)} env {cmd}"

    def cli(self, args: list[str], controller_addr: str | None = None) -> str:
        """Run a spur CLI command on the controller node.

        *controller_addr* overrides the endpoint(s) passed via
        ``SPUR_CONTROLLER_ADDR`` (e.g. a comma-separated failover list).
        """
        return self.nodes[0].exec(self._cli_command(args, controller_addr))

    def cli_allow_fail(self, args: list[str], controller_addr: str | None = None) -> str:
        """Run a spur CLI command, returning stdout+stderr regardless of exit
        code. Use to assert on expected submission rejections.

        *controller_addr* overrides ``SPUR_CONTROLLER_ADDR`` as in :meth:`cli`.
        """
        return self.nodes[0].exec_allow_fail(self._cli_command(args, controller_addr))

    def cli_as_user(
        self,
        run_as: str,
        args: list[str],
        controller_addr: str | None = None,
        extra_env: dict[str, str] | None = None,
        check: bool = False,
    ) -> str:
        """Run a spur CLI command as a specific UNIX user via sudo.

        Commands that carry an identity (reservation create/update/delete,
        job cancel, ...) derive it from the invoking account (``whoami``), so
        this is how a test exercises owner-vs-non-owner behavior end to end.

        *extra_env* adds variables to the environment. Pass ``SPUR_AUTH_TOKEN`` to
        separate the identity the controller verifies from the invoking account.

        With *check* set, a non-zero exit raises ``RuntimeError``; otherwise the
        combined stdout+stderr is returned regardless of exit code.
        """
        cmd = self._cli_command(
            args, controller_addr, run_as=run_as, extra_env=extra_env
        )
        if not check:
            return self.nodes[0].exec_allow_fail(cmd)
        code, out = self.nodes[0].exec_with_exit(cmd)
        if code != 0:
            raise RuntimeError(
                f"Command failed as {run_as} (exit {code}): {cmd}\n{out}"
            )
        return out

    def cli_with_exit(
        self, args: list[str], controller_addr: str | None = None
    ) -> tuple[int, str]:
        """Run a spur CLI command and return (exit_code, combined stdout+stderr)."""
        return self.nodes[0].exec_with_exit(self._cli_command(args, controller_addr))

    def sbatch(self, args: list[str]) -> str:
        return self.cli(["sbatch"] + args)

    def sbatch_when_qos_ready(self, args: list[str], timeout: int = 15) -> str:
        """``sbatch`` that retries while the controller's QoS cache has not yet
        loaded a QoS created moments earlier via ``sacctmgr``."""
        return retry_until_qos_ready(lambda: self.sbatch(args), timeout)

    def sbatch_with_exit(self, args: list[str]) -> tuple[int, str]:
        """Run sbatch and return (exit_code, combined stdout+stderr)."""
        cmd_parts = [
            f"SPUR_CONTROLLER_ADDR={shlex.quote(self.controller_addr)}",
            f"PATH={shlex.quote(self.bin_dir)}:$PATH",
            shlex.quote(f"{self.bin_dir}/sbatch"),
        ]
        cmd_parts.extend(shlex.quote(a) for a in args)
        return self.nodes[0].exec_with_exit(" ".join(cmd_parts))

    def srun_with_exit(
        self, args: list[str], *, timeout: int | None = None
    ) -> tuple[int, str]:
        """Run srun and return (exit_code, combined stdout+stderr).

        *timeout* (seconds) guards against GPU collectives that hang
        indefinitely; the channel is closed after the deadline and the
        method returns (-1, partial_output).
        """
        cmd_parts = self._cli_env_assignments()
        cmd_parts.append(shlex.quote(f"{self.bin_dir}/srun"))
        cmd_parts.extend(shlex.quote(a) for a in args)
        return self.nodes[0].exec_with_exit(" ".join(cmd_parts), timeout=timeout)

    def srun_in_allocation(
        self,
        job_id: int,
        args: list[str],
        extra_env: dict[str, str] | None = None,
        unset_env: list[str] | None = None,
    ) -> tuple[int, str]:
        """Run srun inside an existing allocation (step mode, as after salloc).

        *extra_env* can set ``SPUR_JOB_USER`` / ``SPUR_AUTH_TOKEN`` to exercise
        step-mode identity separately from the invoking account.  *unset_env*
        removes variables (via ``env -u``) so an empty value does not fall through
        to ``~/.spur/token``.
        """
        cmd_parts = self._cli_env_assignments()
        cmd_parts.append(f"SPUR_JOB_ID={job_id}")
        for key, value in (extra_env or {}).items():
            cmd_parts.append(f"{key}={shlex.quote(str(value))}")
        cmd_parts.append(shlex.quote(f"{self.bin_dir}/srun"))
        cmd_parts.extend(shlex.quote(a) for a in args)
        cmd = " ".join(cmd_parts)
        if unset_env:
            unset = " ".join(f"-u {shlex.quote(name)}" for name in unset_env)
            cmd = f"env {unset} {cmd}"
        return self.nodes[0].exec_with_exit(cmd)

    def salloc_run(
        self,
        shell_body: str,
        *,
        salloc_args: list[str] | None = None,
        extra_env: dict[str, str] | None = None,
        all_nodes: bool = False,
        tty: bool = False,
    ) -> tuple[int, str]:
        """Run salloc with *shell_body* as the allocation shell (via ``SHELL``).

        salloc exports allocation env vars into the shell, then cancels the job
        when the shell exits.  Returns ``(exit_code, combined_output)``.
        Set *all_nodes* when the shell runs on an allocated node rather than
        here (``salloc --interactive-step``), and *tty* to give salloc a
        terminal for stdin instead of the harness's non-TTY SSH channel.
        """
        cmd = self.salloc_command(shell_body, salloc_args=salloc_args,
                                  extra_env=extra_env, all_nodes=all_nodes)
        if tty:
            cmd = f"script -qec {shlex.quote(cmd)} /dev/null"
        return self.nodes[0].exec_with_exit(cmd)

    def salloc_command(
        self,
        shell_body: str,
        *,
        salloc_args: list[str] | None = None,
        extra_env: dict[str, str] | None = None,
        all_nodes: bool = False,
    ) -> str:
        """The command line :meth:`salloc_run` runs, for tests that drive it."""
        script_path = self.write_file(
            f"salloc-shell-{time.time_ns()}.sh",
            f"#!/bin/bash\nset -euo pipefail\n{shell_body}\n",
            all_nodes=all_nodes,
        )

        cmd_parts = self._cli_env_assignments()
        cmd_parts.append(f"SHELL={shlex.quote(script_path)}")
        for key, value in (extra_env or {}).items():
            cmd_parts.append(f"{key}={shlex.quote(str(value))}")
        cmd_parts.append(shlex.quote(f"{self.bin_dir}/spur"))
        cmd_parts.append("salloc")
        cmd_parts.extend(shlex.quote(a) for a in (salloc_args or ["-N", "1", "-t", "0:05"]))
        return " ".join(cmd_parts)

    def squeue(self, args: list[str]) -> str:
        return self.cli(["squeue"] + args)

    def squeue_all(self) -> str:
        return self.cli(["squeue", "-t", "all"])

    def running_job_ids_by_name(self, name: str) -> list[int]:
        """Return running job IDs matching *name* (uses server-side name filter)."""
        out = self.squeue(["-n", name, "-t", "R", "-h", "-o", "%i"])
        ids: list[int] = []
        for line in out.splitlines():
            line = line.strip()
            if not line:
                continue
            try:
                ids.append(int(line.split()[0]))
            except ValueError:
                continue
        return ids

    def sinfo(self) -> str:
        return self.cli(["sinfo"])

    def sinfo_nodes(self, controller_addr: str | None = None) -> dict[str, str]:
        """Map node name to state via node-oriented sinfo.

        ``sinfo -N`` emits one line per node with the full, uncompressed name,
        so this is agnostic to NODELIST hostlist compression (``node[1-4]``).
        The state is the short form (idle/mix/alloc/down/drain/resv), with any
        trailing ``*`` (non-responding marker) stripped.

        *controller_addr* overrides the endpoint(s) as in :meth:`cli`.
        """
        out = self.cli(["sinfo", "-N", "-h", "-o", "%N %t"],
                       controller_addr=controller_addr)
        states: dict[str, str] = {}
        for line in out.splitlines():
            fields = line.split()
            if len(fields) >= 2:
                states[fields[0]] = fields[1].rstrip("*")
        return states

    def nodes_in_partition(self, partition: str) -> set[str]:
        """Return the set of node names belonging to *partition*.

        Uses node-oriented sinfo so membership is exact even when the default
        output would compress several nodes into one bracketed hostlist. A node
        in multiple partitions appears once per partition. The partition name
        carries a trailing ``*`` when it is the default, so that is stripped.
        """
        out = self.cli(["sinfo", "-N", "-h", "-o", "%N %P"])
        members: set[str] = set()
        for line in out.splitlines():
            fields = line.split()
            if len(fields) >= 2 and fields[1].rstrip("*") == partition:
                members.add(fields[0])
        return members

    def scancel(self, job_id: int | str) -> str:
        return self.cli(["scancel", str(job_id)])

    def scontrol(self, *args: str) -> str:
        return self.cli(["scontrol"] + list(args))

    def sdiag(self) -> str:
        return self.cli(["spur", "diag"])

    def sdiag_jobs_preempted(self) -> int:
        """Return the jobs_preempted counter from spur diag scheduler stats."""
        import re
        output = self.sdiag()
        match = re.search(r"Jobs preempted\s+:\s+(\d+)", output)
        if match is None:
            raise AssertionError(
                f"'Jobs preempted' not found in spur diag output:\n{output}"
            )
        return int(match.group(1))

    # --- Native k0s cluster (spur k8s) wrappers ---

    def k8s_up(self, args: list[str] | None = None) -> str:
        # k0s up/down are admin-gated; run as root so they pass without accounting.
        return self.cli_as_user("root", ["spur", "k8s", "up"] + (args or []))

    def k8s_down(self, reset: bool = True) -> str:
        extra = ["--reset"] if reset else []
        return self.cli_as_user("root", ["spur", "k8s", "down"] + extra)

    def k8s_add_nodes(self, args: list[str]) -> str:
        # add-nodes is admin-gated; run as root so it passes without accounting.
        return self.cli_as_user("root", ["spur", "k8s", "add-nodes"] + args)

    def k8s_remove_nodes(self, args: list[str]) -> str:
        # remove-nodes is admin-gated; run as root so it passes without accounting.
        return self.cli_as_user("root", ["spur", "k8s", "remove-nodes"] + args)

    def k8s_status(self) -> str:
        return self.cli(["spur", "k8s", "status"])

    def k8s_member_list(self) -> list[str]:
        """Parse `members:` into a name list; empty list means "all nodes" (whole inventory)."""
        members = self.k8s_members()
        if not members or members == "all nodes":
            return []
        return [n.strip() for n in members.split(",") if n.strip()]

    def k8s_control_planes(self) -> list[str]:
        """Parse the control-plane node list from `spur k8s status`."""
        for line in self.k8s_status().splitlines():
            if line.startswith("control-plane:"):
                names = line.split(":", 1)[1].strip()
                return [n.strip() for n in names.split(",") if n.strip()]
        return []

    def k8s_members(self) -> str:
        """Parse the `members:` line from `spur k8s status` ("all nodes" or a name list)."""
        for line in self.k8s_status().splitlines():
            if line.startswith("members:"):
                return line.split(":", 1)[1].strip()
        return ""

    def k8s_apply(self, manifest: str, name: str, what: str,
                  node_index: int | None = None) -> None:
        """Apply *manifest* with k0s kubectl and assert kubectl accepted it.

        Runs on *node_index*, or on the first control plane by default. The
        manifest is written under remote_dir, which is unique per cluster, so
        concurrent runs cannot collide on it. It goes through a file because
        the sudo prefix may already use stdin for the password (sudo -S)."""
        if node_index is None:
            cp_nodes = self.k8s_control_planes()
            node_index = self.node_names.index(cp_nodes[0]) if cp_nodes else 0
        node = self.nodes[node_index]
        manifest_dir = f"{self.remote_dir}/k8s"
        path = f"{manifest_dir}/{name}.yaml"
        node.exec(f"mkdir -p '{manifest_dir}'")
        node.write_file(path, manifest)
        out = node.exec_allow_fail(f"{self._sudo_prefix()}k0s kubectl apply -f '{path}' 2>&1")
        # kubectl prints created, configured or unchanged depending on prior state.
        assert "created" in out or "configured" in out or "unchanged" in out, (
            f"kubectl apply for {what} did not succeed:\n{out}"
        )

    def k8s_active_controllers(self, status: str | None = None) -> list[str]:
        """Node names whose `spur k8s status` row is role=controller/single and active."""
        if status is None:
            status = self.k8s_status()
        out = []
        for line in status.splitlines():
            fields = line.split()
            if len(fields) >= 3 and fields[1] in ("controller", "single") and fields[2] == "active":
                out.append(fields[0])
        return out

    def wait_k8s_phase(self, phase: str, timeout: int = 600, *,
                       active_controllers: list[str] | None = None) -> str:
        """Poll for the phase and, optionally, the expected active controller identities."""
        deadline = time.time() + timeout
        expected = None if active_controllers is None else set(active_controllers)
        last = ""
        while time.time() < deadline:
            last = self.k8s_status()
            phase_reached = any(
                line.startswith("phase:") and line.split(":", 1)[1].strip() == phase
                for line in last.splitlines()
            )
            # A restored ready phase can precede recovery of live agent probes.
            if phase_reached and (
                expected is None or set(self.k8s_active_controllers(last)) == expected
            ):
                return last
            time.sleep(5)
        requirement = f"phase {phase}"
        if active_controllers is not None:
            requirement += f" with active controllers {active_controllers}"
        raise TimeoutError(f"k0s did not reach {requirement} within {timeout}s:\n{last}")

    # --- Kubernetes cluster jobs (sbatch --k8s) ---
    # Fixtures run with auth disabled and submit as root: a cluster job's owner gets root on its nodes,
    # so a verified owner is required, and the harness has no identity provider.

    def cli_as_user_with_exit(
        self, run_as: str | None, args: list[str], *, close_stdin: bool = False,
        extra_env: dict[str, str] | None = None,
    ) -> tuple[int, str]:
        """Like :meth:`cli_as_user`, but returns ``(exit_code, stdout+stderr)``.

        *close_stdin* gives the command an empty stdin, so ``sbatch`` with no script cannot read a
        sudo password line as the job script."""
        cmd = self._cli_command(args, run_as=run_as, extra_env=extra_env, close_stdin=close_stdin)
        return self.nodes[0].exec_with_exit(cmd)

    def k8s_job_output_path(self, name: str) -> str:
        return f"{self.remote_dir}/{name}.out"

    def k8s_job_submit(
        self, name: str, *, nodes: int = 1, nodelist: list[str] | None = None,
        control_plane: int | None = None, minutes: int = 20, script: str | None = None,
        extra: tuple[str, ...] = (), run_as: str = "root",
    ) -> int:
        """Submit ``sbatch --k8s --k8s-name <name> --exclusive`` and return the job id.

        With no *script* the job only holds the cluster up. The submission must succeed; use
        :meth:`cli_as_user_with_exit` to test a refusal."""
        # Both streams go to the job's own file: a root job's default stderr file in the
        # shared home (spur-<jobid>.out) would block a later test's job with the same id.
        output = self.k8s_job_output_path(name)
        args = ["sbatch", "--k8s", "--k8s-name", name, "-J", name, "-N", str(nodes),
                "--exclusive", "-t", str(minutes), "-o", output, "-e", output]
        if nodelist:
            args += ["-w", ",".join(nodelist)]
        if control_plane is not None:
            args += ["--k8s-control-plane", str(control_plane)]
        args += list(extra)
        if script:
            args.append(script)
        code, out = self.cli_as_user_with_exit(run_as, args, close_stdin=True)
        job_id = parse_job_id(out) if code == 0 else None
        assert job_id is not None, f"sbatch --k8s {name} was refused (exit {code}):\n{out}"
        self.k8s_job_ids.append(job_id)
        return job_id

    def k8s_job_cancel(self, job_id: int | str) -> str:
        # Without verified identities only the owner (root) may cancel a cluster job.
        return self.cli_as_user("root", ["scancel", str(job_id)])

    def k8s_job_show(self, job_id: int | str) -> dict[str, str]:
        """The fields of ``scontrol show job`` a cluster job test reads; a missing one is ``""``.
        ``raw`` is the whole output, for assertion messages."""
        out = self.scontrol("show", "job", str(job_id))
        fields = {"raw": out}
        for key in ("JobState", "K8sCluster", "K8sDistro", "K8sPhase", "K8sControlPlane",
                    "K8sApi", "NodeList", "StartTime", "EndTime"):
            match = re.search(rf"\b{key}=(\S+)", out)
            fields[key] = match.group(1) if match else ""
        # The reason is free text, so it is read up to the next field.
        match = re.search(r"\bReason=(.*?)\s+Dependency=", out)
        fields["Reason"] = match.group(1).strip() if match else ""
        return fields

    def wait_k8s_job_phase(self, job_id: int | str, phase: str, timeout: int = 600) -> dict[str, str]:
        """Wait for ``K8sPhase=<phase>`` on the job and return its fields. ``ready`` only
        means the k0s units are active; the job's script is what waits for nodes Ready."""
        try:
            return wait_until(
                lambda: (f := self.k8s_job_show(job_id))["K8sPhase"] == phase and f,
                timeout_s=timeout, interval_s=2,
                desc=f"job {job_id} K8sPhase={phase}", tolerate=(Exception,),
            )
        except TimeoutError as error:
            raise TimeoutError(f"{error}\n{self.debug_job(int(job_id))}") from error

    def wait_k8s_job_output(self, job_id: int, name: str, marker: str, timeout: int = 600) -> str:
        """Wait for *marker* in the job's output, or for the job to end. Returns the output;
        the caller asserts on it, so a job that failed shows its reason instead of a timeout."""
        path = self.k8s_job_output_path(name)

        def settled() -> bool:
            if marker in self.read_output_on_any_node(path):
                return True
            return job_state(self.squeue_all(), job_id) in _TERMINAL_STATE_CODES

        wait_until(settled, timeout_s=timeout, interval_s=3,
                   desc=f"{marker!r} in the output of job {job_id}", tolerate=(Exception,))
        return self.read_output_on_any_node(path)

    def k8s_node_leftovers(self, node_index: int, job_id: int | str | None = None) -> list[str]:
        """What a finished cluster job left of k0s on a node (empty when clean). ``/etc/k0s`` is not
        checked: a reset leaves its config files behind."""
        paths = [K0S_DATA_DIR]
        if job_id is not None:
            paths.append(f"{K8S_JOB_RUN_DIR}/{job_id}")
        script = "\n".join(
            [f'for u in {" ".join(K0S_UNITS)}; do',
             '  echo "state $u $(systemctl is-active $u 2>/dev/null)"',
             '  f=$(systemctl show $u -p FragmentPath --value 2>/dev/null)',
             '  if [ -n "$f" ] && grep -q "managed by spurd" "$f" 2>/dev/null; then echo "unitfile $f"; fi',
             'done',
             f'for d in {" ".join(paths)}; do',
             '  if [ -e "$d" ]; then echo "exists $d"; fi',
             'done'])
        found = []
        for line in self.nodes[node_index].exec_allow_fail(script).splitlines():
            parts = line.split()
            if len(parts) == 3 and parts[0] == "state":
                if parts[2] not in ("inactive", "failed", "unknown"):
                    found.append(f"unit {parts[1]} is {parts[2]}")
            elif len(parts) == 2 and parts[0] in ("unitfile", "exists"):
                found.append(f"{parts[0]} {parts[1]}")
        return found

    def wait_k8s_node_clean(self, node_index: int, job_id: int | str | None = None,
                            timeout: int = 240) -> None:
        """Wait until :meth:`k8s_node_leftovers` finds nothing; a failure lists what is left."""
        try:
            wait_until(lambda: not self.k8s_node_leftovers(node_index, job_id),
                       timeout_s=timeout, interval_s=3,
                       desc=f"k0s gone from {self.node_names[node_index]}", tolerate=(Exception,))
        except TimeoutError as error:
            left = self.k8s_node_leftovers(node_index, job_id)
            raise TimeoutError(f"{error}; still there: {left}") from error

    def k8s_job_slices(self, node_index: int, job_id: int | str = "*") -> list[str]:
        """The slice unit files and cgroups of cluster jobs (``spurk8s_<id>.slice``) on a node,
        for one job or, by default, any job. Empty when there is none."""
        name = f"spurk8s_{job_id}.slice"
        out = self.nodes[node_index].exec_allow_fail(
            f"ls -d /run/systemd/system/{name} /sys/fs/cgroup/{name} 2>/dev/null"
        )
        return out.split()

    def k0s_reset_by_hand(self, node_index: int) -> tuple[int, str]:
        """What an administrator runs on a node whose k0s the controller never confirmed stopped:
        stop the units, then ``k0s reset`` by its full path. Returns ``(exit code, output)``."""
        sudo = self._sudo_prefix()
        node = self.nodes[node_index]
        node.exec_allow_fail(f"{sudo}systemctl stop k0scontroller k0sworker 2>&1")
        k0s = '"$(command -v k0s || echo /usr/local/bin/k0s)"'
        return node.exec_with_exit(f"{sudo}{k0s} reset 2>&1")

    def k0s_unit_pid(self, node_index: int, unit: str = "k0scontroller") -> str:
        """Main PID of a k0s unit; ``0`` when it is not running. Equal PIDs before and after
        an event mean the same process survived it."""
        return self.nodes[node_index].exec_allow_fail(
            f"systemctl show {unit} -p MainPID --value 2>/dev/null"
        ).strip()

    def wait_node_schedulable(self, node_name: str, timeout: int = 240) -> None:
        """Prove a node takes work again by running an ordinary job pinned to it. ``sinfo``
        shows a node idle while k0s is still being torn down, so it is not evidence."""
        out = self.sbatch(["-N", "1", "-w", node_name, "-t", "2", "--wrap", "true"])
        job_id = parse_job_id(out)
        assert job_id is not None, f"probe job on {node_name} was not accepted: {out}"
        state = wait_job(self, job_id, timeout=timeout)
        assert state == "CD", (
            f"an ordinary job pinned to {node_name} should complete once its cluster is gone, "
            f"got {state}:\n{self.debug_job(job_id)}"
        )

    def k8s_job_kubeconfig_to_file(
        self, ref: str, path: str, *, run_as: str = "root", node_index: int = 0,
    ) -> tuple[int, int, str]:
        """``spur k8s kubeconfig <ref>`` as *run_as*, written to *path* on a node (mode 0600).
        Returns ``(exit code, bytes written, stderr)``; the credential is never returned."""
        cmd = self._cli_command(["spur", "k8s", "kubeconfig", ref], run_as=run_as)
        code, out = self.nodes[node_index].exec_with_exit(
            f"(umask 077; {cmd} > '{path}' 2> '{path}.err'); rc=$?; "
            f"echo size=$(wc -c < '{path}'); cat '{path}.err'; rm -f '{path}.err'; exit $rc"
        )
        size_line, _, err = out.partition("\n")
        size = int(size_line[len("size="):]) if size_line.startswith("size=") else 0
        return code, size, err

    def k8s_job_kubectl(self, kubeconfig_path: str, args: str, node_index: int = 0) -> tuple[int, str]:
        """``k0s kubectl`` against a fetched kubeconfig, run on a node as the ssh user."""
        k0s = "$(command -v k0s || echo /usr/local/bin/k0s)"
        return self.nodes[node_index].exec_with_exit(
            f"{k0s} kubectl --kubeconfig '{kubeconfig_path}' {args} 2>&1 </dev/null",
            timeout=60,
        )

    def etcd_member_count(self) -> int:
        """Ground-truth etcd quorum size via `k0s etcd member-list`. Runs on a control-plane node
        (etcd only exists there; node 0 may be a worker since CPs are chosen by lexical order)."""
        cps = set(self.k8s_control_planes())
        for i, name in enumerate(self.node_names):
            if name not in cps:
                continue
            out = self.nodes[i].exec_allow_fail(
                f"{self._sudo_prefix()}k0s etcd member-list 2>/dev/null"
            )
            members = re.findall(r"https?://[^\"]+:2380", out)
            if members:
                return len(members)
        return 0

    def wait_etcd_members(self, count: int, timeout: int = 120) -> int:
        """Poll until etcd reports `count` members. The `ready` phase only means every
        k0scontroller unit is systemd-active; etcd quorum converges shortly after."""
        deadline = time.time() + timeout
        last = 0
        while time.time() < deadline:
            last = self.etcd_member_count()
            if last >= count:
                return last
            time.sleep(3)
        return last

    def sacct(self, args: list[str]) -> str:
        return self.cli(["sacct"] + args)

    def sacctmgr(self, args: list[str]) -> str:
        return self.cli(["sacctmgr"] + args)

    def sshare(self, args: list[str]) -> str:
        return self.cli(["sshare"] + args)

    def sreport(self, args: list[str]) -> str:
        return self.cli(["sreport"] + args)

    def write_file(self, name: str, body: str, *,
                   all_nodes: bool = False, executable: bool = True) -> str:
        """Write a file under remote_dir. Returns the absolute remote path.

        By default the file is written to the controller node only and
        made executable.  Set *all_nodes=True* to write on every node,
        and *executable=False* for non-script files.
        """
        path = f"{self.remote_dir}/{name}"
        # Even non-executable files get an explicit mode, not the remote umask:
        # the job_submit hook refuses a group/world-writable file, so an umask
        # of 002 would otherwise stop the controller from starting.
        mode = 0o755 if executable else 0o644
        targets = self.nodes if all_nodes else self.nodes[:1]
        parent = path.rsplit("/", 1)[0]
        for node in targets:
            node.exec(f"mkdir -p '{parent}'")
            node.write_file(path, body, mode=mode)
        return path

    def read_output_on_any_node(self, path: str) -> str:
        """Try to read a file from any node (controller first)."""
        for node in self.nodes:
            content = node.read_file(path)
            if content.strip():
                return content
        return ""

    def read_output_all_nodes(self, path: str) -> str:
        """Read a file from all nodes and combine."""
        combined = []
        for node in self.nodes:
            content = node.read_file(path)
            if content.strip():
                combined.append(content)
        return "\n".join(combined)

    def install_native_jwks(self) -> dict[str, str]:
        """Generate native JWKS under ``remote_dir/jwks`` on every node."""
        jwks_dir = f"{self.remote_dir}/jwks"
        spur = f"{self.bin_dir}/spur"
        n0 = self.nodes[0]
        n0.exec(f"mkdir -p '{jwks_dir}'")
        n0.exec(f"'{spur}' auth-keys hmac --kid auth-1 --out '{jwks_dir}/auth.jwks'")
        n0.exec(
            f"'{spur}' auth-keys ed25519 --kid cred-1 "
            f"--signing '{jwks_dir}/cred-signing.jwks' "
            f"--verify '{jwks_dir}/cred-verification.jwks'"
        )
        n0.exec(
            f"'{spur}' auth-keys ed25519 --kid ctrl-1 "
            f"--signing '{jwks_dir}/controller-signing.jwks' "
            f"--verify '{jwks_dir}/controller-verification.jwks'"
        )
        n0.exec(
            f"'{spur}' auth-keys ed25519 --kid node-1 "
            f"--signing '{jwks_dir}/node-signing.jwks' "
            f"--verify '{jwks_dir}/node-verification.jwks'"
        )
        names = [
            "auth.jwks",
            "cred-signing.jwks",
            "cred-verification.jwks",
            "controller-signing.jwks",
            "controller-verification.jwks",
            "node-signing.jwks",
            "node-verification.jwks",
        ]
        for name in names:
            path = f"{jwks_dir}/{name}"
            n0.exec(f"chmod 600 '{path}'")
        # Signing material stays on the controller host. Agents get verification
        # JWKS plus the HMAC auth set (needed to run spurauthd locally).
        agent_names = [
            "auth.jwks",
            "cred-verification.jwks",
            "controller-verification.jwks",
            "node-verification.jwks",
        ]
        for name in agent_names:
            path = f"{jwks_dir}/{name}"
            body = n0.read_file(path)
            for node in self.nodes[1:]:
                node.exec(f"mkdir -p '{jwks_dir}'")
                node.write_file(path, body, mode=0o600)
        return {name.rsplit(".", 1)[0]: f"{jwks_dir}/{name}" for name in names}

    def start_native_mint(self, jwks: str, socket: str):
        """Start ``spurauthd`` on every node so agents can mint controller RPCs."""
        self._kill_mint()
        for node, name in zip(self.nodes, self.node_names):
            cmd = (
                f"nohup '{self.bin_dir}/spurauthd' --cluster e2e-test "
                f"--jwks {shlex.quote(jwks)} --socket {shlex.quote(socket)} "
                f"> '{self.log_dir}/spurauthd.log' 2>&1 & echo $!"
            )
            pid = node.exec(cmd).strip()
            logger.info("spurauthd started on %s (pid %s)", name, pid)

    def job_node_indices(self, job_id: int) -> list[int]:
        """Indices into ``self.nodes`` of the nodes the job is allocated, from its NodeList.

        Empty while the job has no allocation yet. Raises if the controller names a node
        the cluster does not know, rather than guessing.
        """
        show = self.scontrol("show", "job", str(job_id))
        # Anchored: ReqNodeList=/ExcNodeList= also contain "NodeList=".
        match = re.search(r"(?<![A-Za-z])NodeList=(\S+)", show)
        if not match or match.group(1) == "(null)":
            return []
        indices = []
        for name in expand_nodelist(match.group(1)):
            if name not in self.node_names:
                raise RuntimeError(f"job {job_id} NodeList names {name!r}, not one of {self.node_names}")
            indices.append(self.node_names.index(name))
        return sorted(indices)

    def debug_job(self, job_id: int) -> str:
        """Collect diagnostic info for a failed job."""
        lines = [f"=== DEBUG job {job_id} ==="]

        for label, collect in (
            ("scontrol show job", lambda: self.scontrol("show", "job", str(job_id))),
            ("sinfo", self.sinfo),
            ("squeue", self.squeue_all),
        ):
            lines.append(f"{label}:")
            try:
                lines.append(collect())
            except Exception as error:
                lines.append(f"<{label} failed: {error}>")

        ctrl_log = f"{self.log_dir}/spurctld.log"
        log = self.nodes[0].exec_allow_fail(f"tail -30 '{ctrl_log}'")
        if log.strip():
            lines.append(f"spurctld.log (last 30 lines):\n{log}")

        for i, node in enumerate(self.nodes):
            agent_log = f"{self.log_dir}/spurd.log"
            log = node.exec_allow_fail(f"tail -40 '{agent_log}'")
            if log.strip():
                lines.append(f"spurd.log on {self.node_names[i]} (last 40 lines):\n{log}")

        # Most tests assert on -o only, so a failure written to the job's
        # stderr is otherwise invisible.
        try:
            match = re.search(r"StdErr=(\S+)", self.scontrol("show", "job", str(job_id)))
            if match:
                err = self.read_output_on_any_node(match.group(1))
                if err.strip():
                    lines.append(f"job stderr ({match.group(1)}):\n{err}")
        except Exception as error:
            lines.append(f"<job stderr unavailable: {error}>")

        return "\n".join(lines)

    def ship_file_to_all(self, local_path: Path, remote_name: str):
        """SCP a local file to all nodes under remote_dir."""
        for node in self.nodes:
            node.upload(str(local_path), f"{self.remote_dir}/{remote_name}")

    def gpu_preflight(self, min_nodes: int):
        """Verify that at least min_nodes have GPU hardware. Skips test if not."""
        gpu_nodes = []
        for i, node in enumerate(self.nodes):
            probe = node.exec_allow_fail(
                "{ ls /dev/kfd 2>/dev/null && echo HAS_GPU; } || "
                "{ nvidia-smi -L 2>/dev/null && echo HAS_GPU; } || "
                "echo NO_GPU"
            )
            if "HAS_GPU" in probe:
                gpu_nodes.append(self.node_names[i])

        if len(gpu_nodes) < min_nodes:
            pytest.skip(
                f"GPU preflight: need {min_nodes} GPU node(s), "
                f"found {len(gpu_nodes)} ({gpu_nodes})"
            )

    def root_agent_preflight(self):
        """Verify passwordless (or password-backed) sudo for rootful spurd. Skips if not."""
        for i, node in enumerate(self.nodes):
            try:
                node.exec(f"{self._sudo_prefix()}true")
            except RuntimeError:
                pytest.skip(
                    f"rootful spurd requires sudo on {self.node_names[i]} "
                    f"(set SPUR_TEST_SSH_PASSWORD or configure NOPASSWD sudo)"
                )

    def require_nodes(self, min_nodes: int):
        """Skip the test if fewer than min_nodes are configured."""
        if len(self.nodes) < min_nodes:
            pytest.skip(
                f"Need at least {min_nodes} nodes in SPUR_TEST_NODES "
                f"(got {len(self.nodes)})"
            )

    @staticmethod
    def devices_config(auto_detect: bool = True, **extra) -> dict:
        """Return config_overrides for spur-devices CDI auto-detect."""
        devices = {"auto_detect": auto_detect, **extra}
        return {"devices": devices}

    def spurd_log(self, node_index: int = 0) -> str:
        raw = self.nodes[node_index].read_file(f"{self.log_dir}/spurd.log")
        return re.sub(r"\x1b\[[0-9;]*m", "", raw)

    def spurctld_log(self, node_index: int = 0) -> str:
        raw = self.nodes[node_index].read_file(f"{self.log_dir}/spurctld.log")
        return re.sub(r"\x1b\[[0-9;]*m", "", raw)

    def spurd_registry_gpu_count(self, node_index: int = 0) -> int | None:
        """Parse cdi_devices count from spurd startup log."""
        log = self.spurd_log(node_index)
        match = re.search(r"cdi_devices=(\d+)", log)
        if match:
            return int(match.group(1))
        match = re.search(r"resources discovered.*?gpus=(\d+)", log)
        if match:
            return int(match.group(1))
        return None

    def assert_spurd_registry(self, node_index: int = 0, min_gpus: int = 1):
        log = self.spurd_log(node_index)
        assert "device registry initialized" in log, (
            f"spurd on {self.node_names[node_index]} must initialize device registry\n"
            f"log tail:\n{log[-2000:]}"
        )
        count = self.spurd_registry_gpu_count(node_index)
        assert count is not None and count >= min_gpus, (
            f"expected >= {min_gpus} CDI GPUs on {self.node_names[node_index]}, "
            f"got {count}\nlog tail:\n{log[-2000:]}"
        )

    def scontrol_show_node(self, node_name: str) -> str:
        return self.scontrol("show", "node", node_name)

    def node_gpu_count(self, node_name: str) -> int:
        """Return schedulable GPU count from scontrol show node."""
        out = self.scontrol_show_node(node_name)
        for line in out.splitlines():
            if "Gres=" not in line:
                continue
            gres = line.split("Gres=", 1)[1].strip()
            # One `gpu[:type]:count` entry per GPU type.
            return sum(int(n) for n in re.findall(r"(?:^|,)gpu:(?:[^,:]+:)?(\d+)", gres))
        return 0

    def node_real_memory_mb(self, node_name: str) -> int:
        """Return the node's schedulable memory (MB) from scontrol show node.

        This is the same figure spurctld sends agents as a job's memory
        ceiling when it has no memory request of its own, so tests can assert
        against it without hardcoding a node's memory size.
        """
        out = self.scontrol_show_node(node_name)
        for line in out.splitlines():
            match = re.search(r"RealMemory=(\d+)", line)
            if match:
                return int(match.group(1))
        return 0

    def assert_sinfo_gpus(self, min_per_node: int = 1):
        for name in self.node_names:
            count = self.node_gpu_count(name)
            assert count >= min_per_node, (
                f"node {name} must expose >= {min_per_node} GPU(s) in scontrol, "
                f"got {count}\n{self.scontrol_show_node(name)}"
            )

    def ship_fixture(self, fixture_name: str) -> str:
        """Ship a file from the fixtures/ directory to remote_dir on all nodes."""
        fixtures_dir = Path(__file__).resolve().parent / "fixtures"
        local_path = fixtures_dir / fixture_name
        if not local_path.is_file():
            raise FileNotFoundError(f"Missing fixture: {local_path}")
        self.ship_file_to_all(local_path, fixture_name)
        return f"{self.remote_dir}/{fixture_name}"

    def compile_hip_fixture(self, hip_filename: str) -> str:
        """Ship and compile a HIP fixture on all nodes. Returns remote binary path."""
        self.ship_fixture(hip_filename)
        bin_name = hip_filename.rsplit(".", 1)[0]
        remote_bin = f"{self.remote_dir}/{bin_name}"
        remote_hip = f"{self.remote_dir}/{hip_filename}"
        for node in self.nodes:
            node.exec_allow_fail(
                f"export PATH=/opt/rocm/bin:$PATH; "
                f"command -v hipcc >/dev/null && "
                f"hipcc -o '{remote_bin}' '{remote_hip}' 2>/dev/null || true"
            )
            if not node.exec_allow_fail(f"test -x '{remote_bin}' && echo OK").strip():
                pytest.skip(f"hipcc could not build {hip_filename} on {node.host}")
        return remote_bin

    def mpi_preflight(self, min_nodes: int = 1):
        """Skip unless MPI plugin, libpmix, and mpicc are available."""
        missing = []
        plugin_local = os.environ.get("SPUR_TEST_MPI_PLUGIN", "").strip()
        if not plugin_local:
            binaries_dir = os.environ.get(
                "SPUR_TEST_BINARIES_DIR",
                str(Path(__file__).resolve().parents[3] / "target" / "release"),
            )
            candidates = [
                Path(binaries_dir).parent / "lib" / "spur" / "spur_mpi_pmix.so",
                Path(binaries_dir) / "libspur_mpi_pmix.so",
            ]
            plugin_local = next((str(p) for p in candidates if p.is_file()), "")
        if not plugin_local or not Path(plugin_local).is_file():
            missing.append("spur_mpi_pmix.so (build -p spur-mpi-pmix or set SPUR_TEST_MPI_PLUGIN)")

        if len(self.nodes) < min_nodes:
            pytest.skip(
                f"MPI tests require at least {min_nodes} node(s) "
                f"(got {len(self.nodes)})"
            )

        for i, node in enumerate(self.nodes[:min_nodes]):
            libpmix = node.exec_allow_fail(
                "ldconfig -p 2>/dev/null | grep -q libpmix && echo OK || echo MISSING"
            )
            if "OK" not in libpmix:
                missing.append(f"libpmix on {self.node_names[i]}")

        mpicc = os.environ.get("SPUR_TEST_MPICC", "mpicc").strip() or "mpicc"
        build_node = self.nodes[0]
        mpicc_ok = build_node.exec_allow_fail(
            f"command -v {shlex.quote(mpicc)} >/dev/null && echo OK || echo MISSING"
        )
        if "OK" not in mpicc_ok:
            missing.append(f"{mpicc} on controller node {self.node_names[0]}")

        if missing:
            pytest.skip("MPI preflight failed: " + "; ".join(missing))

    def compile_mpi_fixture(self, source_name: str = "hello_mpi.c") -> str:
        """Ship and compile an MPI C fixture on all nodes. Returns remote binary path."""
        self.mpi_preflight(1)
        self.ship_fixture(source_name)
        bin_name = source_name.rsplit(".", 1)[0]
        remote_src = f"{self.remote_dir}/{source_name}"
        remote_bin = f"{self.remote_dir}/{bin_name}"
        mpicc = os.environ.get("SPUR_TEST_MPICC", "mpicc").strip() or "mpicc"
        for node in self.nodes:
            node.exec(
                f"{shlex.quote(mpicc)} -o {shlex.quote(remote_bin)} {shlex.quote(remote_src)}"
            )
            if not node.exec_allow_fail(f"test -x '{remote_bin}' && echo OK").strip():
                pytest.skip(f"{mpicc} could not build {source_name} on {node.host}")
        return remote_bin

    def rccl_preflight(self, min_nodes: int = 1) -> tuple[str, str]:
        """Skip unless the nodes already carry the ROCm toolchain RCCL needs.

        Provisioning belongs to the host image; this only reports what is absent.
        Returns node 0's hipcc and ROCm include root, which the build needs.
        """
        self.gpu_preflight(min_nodes)
        self.mpi_preflight(min_nodes)

        include_probe = (
            'for d in "${ROCM_PATH:-/opt/rocm}/include" /opt/rocm/include; do '
            '[ -f "$d/rccl/rccl.h" ] && { echo "$d"; break; }; done'
        )
        missing: list[str] = []
        paths: list[tuple[str, str]] = []
        for i in range(min(min_nodes, len(self.nodes))):
            node, name = self.nodes[i], self.node_names[i]
            hipcc = node.exec_allow_fail("command -v hipcc").strip()
            include = node.exec_allow_fail(include_probe).strip()
            paths.append((hipcc, include))
            if not hipcc:
                missing.append(f"hipcc on {name}")
            if not include:
                missing.append(f"rccl/rccl.h on {name}")
            if not node.exec_allow_fail("ldconfig -p | grep -q librccl && echo y").strip():
                missing.append(f"librccl on {name}")

        if missing:
            pytest.skip("RCCL toolchain missing: " + "; ".join(missing))
        return paths[0]

    def compile_rccl_fixture(self, source_name: str = "rccl_all_reduce.c") -> str:
        """Build the MPI+RCCL fixture on every node, with that node's own toolchain."""
        hipcc, rocm_include = self.rccl_preflight(len(self.nodes))
        self.ship_fixture(source_name)
        remote_src = f"{self.remote_dir}/{source_name}"
        remote_bin = remote_src.rsplit(".", 1)[0]
        mpicc = os.environ.get("SPUR_TEST_MPICC", "mpicc").strip() or "mpicc"
        # OMPI_CC points the MPI wrapper at hipcc, so it contributes its own include
        # and link flags. The macro is needed because this payload is plain C.
        build = (
            f"OMPI_CC={shlex.quote(hipcc)} {shlex.quote(mpicc)} "
            f"-o {shlex.quote(remote_bin)} {shlex.quote(remote_src)} "
            f"-I{shlex.quote(rocm_include)} -D__HIP_PLATFORM_AMD__ -lrccl"
        )
        for node in self.nodes:
            node.exec(build)
        return remote_bin

    def restart_agent(self, node_index: int = 0):
        """Restart spurd on one node without touching the controller."""
        node = self.nodes[node_index]
        self._pkill(node, f"{self.bin_dir}/spurd", use_sudo=self.agent_as_root)
        self._wait_port_free(node, AGENT_PORT)
        node.exec(self._spurd_start_cmd(node_index))
        time.sleep(5)

    def _wait_port_free(self, node: SshNode, port: int, timeout: int = 10):
        """A killed spurd holding a live stepd across the restart still has to
        tear down its listener; starting the replacement before the kernel
        releases the port binds nothing and fails with EADDRINUSE.
        """
        deadline = time.time() + timeout
        while time.time() < deadline:
            busy = node.exec_allow_fail(
                f"ss -ltn 'sport = :{port}' 2>/dev/null | grep -q LISTEN && echo busy || true"
            ).strip()
            if busy != "busy":
                return
            time.sleep(0.2)

    def wait_agent_serving(self, node_index: int = 0, timeout: int = 60):
        """Block until a restarted spurd is answering RPCs again.

        The agent adopts its supervisors before it starts serving, so this is
        also the earliest a step may be launched into an adopted job.
        """
        deadline = time.time() + timeout
        while time.time() < deadline:
            if "agent gRPC server listening" in self.spurd_log(node_index):
                return
            time.sleep(1)
        raise TimeoutError(
            f"spurd on {self.node_names[node_index]} did not start serving "
            f"within {timeout}s"
        )

    def restart_controller(self, *, expected_nodes: list[str] | None = None):
        """Restart spurctld only and wait until ``expected_nodes`` (default: all)
        are listed again; nodes need not be idle."""
        if self.ha_controller_count > 1:
            # Node 0 is hardcoded below, and sinfo would be answered by any
            # peer, so the readiness poll proves nothing under HA.
            raise RuntimeError("restart_controller() does not support HA clusters")
        self._pkill(self.nodes[0], f"{self.bin_dir}/spurctld", use_sudo=False)
        time.sleep(1)
        self._start_controller()
        expected = set(self.node_names if expected_nodes is None else expected_nodes)
        wait_until(
            lambda: expected <= self.sinfo_nodes().keys(),
            timeout_s=60, interval_s=2,
            desc="controller recovery after restart", tolerate=(Exception,),
        )

    def spurd_agent_user(self, node_index: int = 0) -> str:
        """Return the user owning the spurd process on a node."""
        node = self.nodes[node_index]
        return node.exec_allow_fail(
            f"ps -o user= -p $(pgrep -f '{self.bin_dir}/spurd' | head -1) "
            f"2>/dev/null || echo unknown"
        ).strip()

    def wait_output(self, path: str, marker: str, timeout: int = 120) -> str:
        """Poll job output file until marker appears or timeout."""
        deadline = time.time() + timeout
        while time.time() < deadline:
            content = self.read_output_on_any_node(path)
            if marker in content:
                return content
            if "MISSING" in content or "HIP error" in content:
                return content
            time.sleep(2)
        return self.read_output_on_any_node(path)

    def container_preflight(self):
        """Check container prerequisites. Skips test if anything is missing."""
        if not shutil.which("mksquashfs"):
            pytest.skip("mksquashfs not found on test runner (apt install squashfs-tools)")

        for i, node in enumerate(self.nodes):
            probe = node.exec_allow_fail(
                "command -v unsquashfs >/dev/null && echo OK || echo MISSING"
            )
            if "OK" not in probe:
                pytest.skip(
                    f"unsquashfs not found on {self.node_names[i]} "
                    f"(apt install squashfs-tools)"
                )

    def build_test_rootfs(self, rootfs: Path, extra: str = "") -> None:
        """
        Populate *rootfs* locally with a minimal userland: host binaries plus
        the libraries ldd reports for them. *extra* is shell appended to the
        build script, run with $R pointing at the rootfs.
        """
        build_script = f"""set -e
R='{rootfs}'
mkdir -p "$R/bin" "$R/usr/bin" "$R/lib" "$R/lib64" \
  "$R/etc" "$R/dev" "$R/proc" "$R/sys" "$R/tmp" \
  "$R/run" "$R/home" "$R/mnt"
for b in bash cat echo sleep hostname id df env stat ls wc head tail tr touch mkdir getent pwd grep awk sed seq; do
  src=$(which "$b" 2>/dev/null) || continue
  [ -f "$src" ] && cp "$src" "$R/usr/bin/"
done
ln -sf /usr/bin/bash "$R/bin/bash"
ln -sf /usr/bin/bash "$R/bin/sh"
for f in "$R/usr/bin/"*; do
  ldd "$f" 2>/dev/null | grep '=>' | awk '{{print $3}}' | while read -r lib; do
    if [ -f "$lib" ]; then
      dir=$(dirname "$lib")
      mkdir -p "$R$dir"
      cp -n "$lib" "$R$lib" 2>/dev/null || true
    fi
  done
done
for nsslib in libnss_dns.so.2 libnss_files.so.2 libresolv.so.2; do
  src="/lib/x86_64-linux-gnu/$nsslib"
  [ -f "$src" ] && mkdir -p "$R/lib/x86_64-linux-gnu" && cp -n "$src" "$R/lib/x86_64-linux-gnu/" 2>/dev/null || true
done
[ -f /lib64/ld-linux-x86-64.so.2 ] && cp -n /lib64/ld-linux-x86-64.so.2 "$R/lib64/" 2>/dev/null || true
for f in /etc/passwd /etc/group /etc/nsswitch.conf; do
  [ -f "$f" ] && cp "$f" "$R/etc/"
done
{extra}
"""
        # The script is built from harness constants and pytest tmp paths only.
        result = subprocess.run(  # nosec B603
            ["/bin/sh", "-c", build_script],
            capture_output=True, text=True,
        )
        if result.returncode != 0:
            raise RuntimeError(f"rootfs build failed: {result.stderr}")

    def build_container_image(self, tmp_path: Path) -> str:
        """
        Build a minimal squashfs container image locally, ship to all nodes.
        Returns the remote path to the .sqsh file.
        """
        remote_path = f"{self.remote_dir}/test-container.sqsh"
        rootfs = tmp_path / "rootfs"
        local_img = tmp_path / "test-container.sqsh"
        self.build_test_rootfs(
            rootfs,
            extra=f"""mksquashfs "$R" '{local_img}' -noappend -quiet >/dev/null 2>&1""",
        )

        for node in self.nodes:
            node.upload(str(local_img), remote_path)

        return remote_path

    def build_imported_container_image(
        self,
        tmp_path: Path,
        image_env: list[str],
        tag: str = "spur-e2e-imgenv:test",
    ) -> str:
        """
        Build an image through the real `spur image import` path, so the image
        config recorded at import time is on the rootfs when a job launches.
        *image_env* becomes the image's config.Env.

        The rootfs carries a payload binary under IMAGE_ONLY_BIN_DIR, a
        directory that exists nowhere on the host, so it is reachable only if
        the image's own PATH survives into the container. It is a copy of a
        real ELF rather than a shebang script, so the job's execve resolves a
        binary the way `torchrun` from a venv image would.

        Skips the test when docker or mksquashfs is unusable on node 0, where
        both the docker build and the import run. Returns the remote .sqsh.
        """
        node = self.nodes[0]
        # `docker info` (not `command -v docker`) so an unreachable daemon socket skips.
        if node.exec_allow_fail("docker info >/dev/null 2>&1 && echo ok").strip() != "ok":
            pytest.skip("docker not usable on node 0; cannot run `spur image import`")

        rootfs = tmp_path / "import-rootfs"
        local_tar = tmp_path / "import-rootfs.tar.gz"
        payload = f"{self.IMAGE_ONLY_BIN_DIR}/{self.IMAGE_PAYLOAD}"
        self.build_test_rootfs(rootfs, extra=f"""
mkdir -p "$R{self.IMAGE_ONLY_BIN_DIR}"
cp "$R/usr/bin/echo" "$R{payload}"
tar -C "$R" -czf '{local_tar}' .
""")

        remote_tar = f"{self.remote_dir}/import-rootfs.tar.gz"
        node.upload(str(local_tar), remote_tar)

        # docker mints the config.Env; `spur image import` is what records it.
        changes = " ".join(f"--change {shlex.quote('ENV ' + v)}" for v in image_env)
        node.exec_allow_fail(f"docker rmi -f {shlex.quote(tag)}")
        node.exec(f"docker import {changes} '{remote_tar}' {shlex.quote(tag)}")
        return self.import_container_image(f"dockerd://{tag}", "dockerd")

    def pull_container_image(self) -> str:
        """
        Import TEST_IMAGE straight from its registry, so the pull path rather
        than `docker save` is what records the config. Skips when the registry
        is unreachable. Returns the remote .sqsh path on node 0.
        """
        probe = self.nodes[0].exec_allow_fail(
            f"getent hosts {self.TEST_IMAGE_REGISTRY} >/dev/null && echo ok"
        )
        if "ok" not in probe:
            pytest.skip(f"{self.TEST_IMAGE_REGISTRY} unreachable from node 0")
        return self.import_container_image(self.TEST_IMAGE, "registry")

    def import_container_image(self, uri: str, slug: str) -> str:
        """
        Run the real `spur image import` on node 0. Each import gets its own
        image directory, so the .sqsh it produced is the only one there and
        this does not have to reproduce spur's image naming rules.

        Unlike build_container_image, the result lands on node 0 alone, so a
        job using it has to be pinned there with `-w`.
        """
        node = self.nodes[0]
        if "ok" not in node.exec_allow_fail("command -v mksquashfs >/dev/null && echo ok"):
            pytest.skip("mksquashfs not found on node 0 (apt install squashfs-tools)")
        image_dir = f"{self.remote_dir}/images/{slug}"
        node.exec(f"mkdir -p '{image_dir}'")
        node.exec(
            f"SPUR_IMAGE_DIR='{image_dir}' '{self.bin_dir}/spur' image import {shlex.quote(uri)}"
        )
        images = node.exec(f"ls '{image_dir}'/*.sqsh").split()
        if len(images) != 1:
            raise RuntimeError(f"expected one imported image under {image_dir}, got {images}")
        return images[0]

    # --- Internal helpers ---

    def _create_dirs(self):
        # Job ids restart at 1 on every cluster, and a spurd killed before job
        # end leaves its job spool behind. A step can then pick up a previous
        # cluster's spool file, so a live tail of its output ends empty.
        spool_jobs = '/var/spool/spur/job* "${TMPDIR:-/tmp}"/spur/job*'
        for node in self.nodes:
            node.exec_allow_fail(
                f"{self._sudo_prefix()}rm -rf {spool_jobs} 2>/dev/null || rm -rf {spool_jobs}"
            )
            node.exec_allow_fail(f"rm -rf '{self.remote_dir}'")
            node.exec(f"mkdir -p '{self.remote_dir}' '{self.etc_dir}' '{self.state_dir}' '{self.log_dir}'")

    def _resolve_hostnames(self):
        style = os.environ.get("SPUR_TEST_HOSTNAME_STYLE", "short")
        self.node_names = []
        for node in self.nodes:
            if style == "short":
                name = node.exec("hostname -s").strip()
            else:
                name = node.exec("hostname -f").strip()
            if not name:
                name = node.host
            self.node_names.append(name)

    def _default_config(self) -> dict:
        nodes_list = ",".join(self.node_names)
        cfg = {
            "cluster_name": "e2e-test",
            "scheduler": {"interval_secs": 1, "plugin": "backfill"},
            "auth": {"plugin": "none"},
            "network": {"wg_enabled": False, "agent_port": AGENT_PORT},
            "partitions": [
                {
                    "name": "default",
                    "state": "UP",
                    "default": True,
                    "nodes": nodes_list,
                    "max_time": "24:00:00",
                    "default_time": "10:00",
                }
            ],
            "nodes": [
                {"names": name, "cpus": 64, "memory_mb": 262144}
                for name in self.node_names
            ],
        }
        if self.accounting_enabled:
            cfg["accounting"] = {
                "database_url": self._db_url,
                "fairshare_refresh_secs": 10,
            }
        return cfg

    def _write_config(self):
        cfg = self._default_config()
        deep_merge(cfg, self.config_overrides)
        config = tomli_w.dumps(cfg)

        for node in self.nodes:
            node.write_file(f"{self.etc_dir}/spur.conf", config)

    def _daemon_env_assignments(self, extra: dict[str, str] | None = None) -> str:
        merged = {**self.daemon_env, **(extra or {})}
        if not merged:
            return ""
        return " ".join(
            f"{key}={shlex.quote(str(value))}" for key, value in merged.items()
        ) + " "

    def _start_controller(self):
        self._start_controller_on(0)

    def _start_controller_on(self, index: int):
        self._controller_started = True
        self._wait_port_free(self.nodes[index], CONTROLLER_PORT)
        listen = f"[::]:{CONTROLLER_PORT}"
        extra = self._daemon_env_assignments(self.controller_env)
        cmd = (
            f"nohup env {extra}'{self.bin_dir}/spurctld' "
            f"-f '{self.etc_dir}/spur.conf' "
            f"--listen '{listen}' --state-dir '{self.state_dir}' --log-level info -D "
            f"> '{self.log_dir}/spurctld.log' 2>&1 & echo $!"
        )
        pid = self.nodes[index].exec(cmd).strip()
        logger.info("spurctld started on %s (pid %s)", self.node_names[index], pid)

    def _write_ha_controller_config(
        self, index: int, peers: list[str], node_id: int, raft_port: int
    ):
        """Per-node spur.conf for an HA controller: same cluster config as
        ``_write_config``, but with this node's own Raft identity spliced in."""
        cfg = self._default_config()
        deep_merge(cfg, self.config_overrides)
        cfg["controller"] = {
            **cfg.get("controller", {}),
            "peers": peers,
            "node_id": node_id,
            "raft_listen_addr": f"[::]:{raft_port}",
        }
        config = tomli_w.dumps(cfg)
        self.nodes[index].write_file(f"{self.etc_dir}/spur.conf", config)

    def start_ha(
        self,
        n_controllers: int,
        config_overrides: dict | None = None,
        raft_port: int = 6821,
        kill_stale: bool = True,
    ):
        """Start an n-controller Raft HA cluster: spurctld on nodes[0:n_controllers]
        (explicit ``controller.node_id``/``peers``, bypassing hostname matching),
        spurd on every node. ``controller_addr`` becomes the full comma-separated
        endpoint list, so CLI/agent traffic uses the real failover and
        follower-forwarding paths rather than a test-only shortcut.
        """
        if not self.node_names:
            raise RuntimeError("provision() must be called before start_ha()")
        if n_controllers > len(self.nodes):
            raise RuntimeError(
                f"start_ha({n_controllers}) needs that many nodes, have {len(self.nodes)}"
            )
        if CONTROLLER_PORT != 6817:
            # spurctld hardcodes :6817 for follower-forwarding destinations
            # (server.rs build_service); a non-default port breaks forwarding.
            raise RuntimeError(
                "start_ha() does not support SPUR_TEST_CONTROLLER_PORT overrides"
            )
        self._controller_node_indices = list(range(n_controllers))
        self._raft_port = raft_port
        if kill_stale:
            self._kill_controller(broad=True)
            self._kill_agents(use_sudo=False, broad=True)
            self._kill_agents(use_sudo=True, broad=True)  # best-effort for rootful
            self._clear_stale_job_state()
        self.config_overrides = config_overrides or {}
        # Agent-only hosts (beyond n_controllers) never get the HA rewrite
        # below, so write the shared config everywhere first.
        self._write_config()
        peers = [f"{self.nodes[i].address}:{raft_port}" for i in range(n_controllers)]
        for i in range(n_controllers):
            self._write_ha_controller_config(i, peers, i + 1, raft_port)
        self.ha_controllers_started_at = time.time()
        for i in range(n_controllers):
            self._start_controller_on(i)
        self.controller_addr = ",".join(
            f"http://{self.nodes[i].address}:{CONTROLLER_PORT}" for i in range(n_controllers)
        )
        # spurd's registration has no retry, so agents must not start until a
        # real election has produced a leader (a fixed sleep is too racy).
        self._wait_leader_elected()
        self.ha_leader_elected_at = time.time()
        self.start_agents(kill_stale=False)
        self.wait_ready()

    def rewrite_ha_controller_config(self, index: int, config_overrides: dict):
        """Rewrite one HA controller's spur.conf with *config_overrides* merged over
        the cluster's own. Every other controller keeps the file it has."""
        peers = [
            f"{self.nodes[i].address}:{self._raft_port}"
            for i in self._controller_node_indices
        ]
        cluster_overrides = self.config_overrides
        self.config_overrides = deep_merge(
            copy.deepcopy(cluster_overrides), config_overrides
        )
        try:
            self._write_ha_controller_config(index, peers, index + 1, self._raft_port)
        finally:
            self.config_overrides = cluster_overrides

    def restart_ha_controller(self, index: int):
        """Kill and start one HA controller on the spur.conf it has on disk."""
        self.signal_controller(index, "KILL")
        self._start_controller_on(index)

    def _current_raft_leader(self) -> int | None:
        """Index of the single controller whose log ends in "become leader",
        or None when zero or several claim it (a split vote mid-election)."""
        leaders = [
            i
            for i in self._controller_node_indices
            if log_tail_is_leader(self.spurctld_log(i))
        ]
        return leaders[0] if len(leaders) == 1 else None

    def _wait_leader_elected(self, timeout: int = 60, settle: float = 5.0):
        """A read like ``sinfo`` isn't proof of a leader (reads fall back to
        local state); poll each controller's own log for "become leader".

        Controllers start together and can split the first vote, so the first
        "become leader" is often superseded a few seconds later. Requires the
        same leader to hold for *settle* (> openraft's 3s leader lease), or
        writes submitted in the re-election gap fail with "not the Raft leader".
        """
        deadline = time.time() + timeout
        while time.time() < deadline:
            leader = self._current_raft_leader()
            if leader is not None:
                stable_until = time.time() + settle
                while time.time() < stable_until:
                    time.sleep(0.5)
                    if self._current_raft_leader() != leader:
                        leader = None
                        break
                if leader is not None:
                    return
            time.sleep(1)
        raise TimeoutError(f"no stable controller leader within {timeout}s")

    def _start_postgres(self):
        """Bring up Postgres (Docker) on node 0. Accounting runs inside spurctld."""
        node = self.nodes[0]
        node.exec_allow_fail(
            "c=$(docker ps -aq --filter name=spur-e2e-pg-); "
            "[ -n \"$c\" ] && docker rm -f $c || true"
        )
        image = ensure_any_docker_image(node, POSTGRES_IMAGES)
        node.exec(
            f"docker run -d --name '{self._pg_container}' "
            f"-e POSTGRES_USER=spur -e POSTGRES_PASSWORD=spur -e POSTGRES_DB=spur "
            f"-p 0:5432 {image}"
        )
        self._pg_port = parse_published_port(
            node.exec(
                f"docker inspect --format '{DOCKER_PORT_INSPECT_FMT}' "
                f"'{self._pg_container}'"
            )
        )
        logger.info("postgres published on host port %d", self._pg_port)
        self._wait_pg(node)
        logger.info("postgres ready on %s, spurctld handles accounting", self.node_names[0])

    def _wait_pg(self, node: SshNode, timeout: int = 60):
        deadline = time.time() + timeout
        while time.time() < deadline:
            ready = node.exec_allow_fail(
                f"docker exec '{self._pg_container}' pg_isready -U spur 2>/dev/null "
                f"&& echo ready || true"
            )
            if "ready" in ready:
                return
            time.sleep(2)
        raise RuntimeError("Postgres did not become ready in time")

    def pause_accounting(self):
        """Stop database progress without changing its published port."""
        if not self.accounting_enabled:
            raise RuntimeError("pause_accounting() requires accounting")
        self.nodes[0].exec(f"docker pause {shlex.quote(self._pg_container)}")

    def resume_accounting(self):
        self.nodes[0].exec(f"docker unpause {shlex.quote(self._pg_container)}")
        self._wait_pg(self.nodes[0])

    def psql(self, sql: str) -> str:
        """Run *sql* against the accounting database and return stdout.

        Lets a test plant accounting rows that would otherwise take real
        workload hours to accumulate — fair-share usage in particular.
        """
        if not self.accounting_enabled:
            raise RuntimeError("psql() requires the accounting_cluster fixture")
        escaped = sql.replace("'", "'\"'\"'")
        return self.nodes[0].exec(
            f"docker exec '{self._pg_container}' "
            f"psql -U spur -d spur -tAc '{escaped}'"
        )

    def _stop_postgres(self):
        node = self.nodes[0]
        node.exec_allow_fail(f"docker rm -f '{self._pg_container}' 2>/dev/null || true")
        # Next container gets a fresh ephemeral port; drop the resolved one.
        self._pg_port = None

    def _sudo_prefix(self) -> str:
        pw = os.environ.get("SPUR_TEST_SSH_PASSWORD", "")
        if pw:
            escaped = pw.replace("'", "'\"'\"'")
            return f"echo '{escaped}' | sudo -S "
        return "sudo -n "

    def _pkill(self, node: SshNode, pattern: str, *, use_sudo: bool = False, sig: str | None = None):
        prefix = self._sudo_prefix() if use_sudo else ""
        # Bracket the first character so this pattern can't match the shell
        # invocation that embeds it literally (classic pkill -f self-match: a
        # STOP would then freeze that shell forever, since it never sees CONT).
        safe_pattern = f"[{pattern[0]}]{pattern[1:]}" if pattern else pattern
        if sig:
            node.exec_allow_fail(f"{prefix}pkill -{sig} -f '{safe_pattern}' 2>/dev/null || true")
            return
        # A prior STOP (e.g. a chaos test's signal_controller) leaves TERM queued
        # but undelivered; CONT first so a frozen process actually dies.
        node.exec_allow_fail(
            f"{prefix}pkill -CONT -f '{safe_pattern}' 2>/dev/null; "
            f"{prefix}pkill -f '{safe_pattern}' 2>/dev/null; true"
        )

    def _kill_controller(self, broad: bool = False):
        for i in self._controller_node_indices:
            self._pkill(self.nodes[i], f"{self.bin_dir}/spurctld")
            # A spurctld from a previous session lives under a different bin_dir,
            # so the pattern misses it while it still holds the ports.
            if broad:
                self.nodes[i].exec_allow_fail(
                    f"fuser -k {CONTROLLER_PORT}/tcp {self._raft_port}/tcp 2>/dev/null || true"
                )

    def signal_controller(self, index: int, sig: str):
        """Send *sig* (e.g. ``STOP``/``CONT``) to the spurctld on nodes[index]."""
        self._pkill(self.nodes[index], f"{self.bin_dir}/spurctld", sig=sig)

    def signal_agent(self, index: int, sig: str):
        """Send *sig* (e.g. ``KILL``) to the spurd on nodes[index]."""
        self._pkill(
            self.nodes[index], f"{self.bin_dir}/spurd", use_sudo=self.agent_as_root, sig=sig
        )

    def _kill_mint(self):
        for node in self.nodes:
            self._pkill(node, f"{self.bin_dir}/spurauthd")

    def _kill_agents(self, use_sudo: bool = False, broad: bool = False):
        for node in self.nodes:
            self._pkill(node, f"{self.bin_dir}/spurd", use_sudo=use_sudo)
            # Kill any process holding the agent port, even from a different
            # bin_dir (e.g. a stale spurd left by a previous pytest session).
            if broad:
                prefix = self._sudo_prefix() if use_sudo else ""
                node.exec_allow_fail(
                    f"{prefix}fuser -k {AGENT_PORT}/tcp 2>/dev/null || true"
                )

    def _spurd_start_cmd(self, node_index: int) -> str:
        node = self.nodes[node_index]
        hostname = self.node_names[node_index]
        address = node.address
        agent_listen = f"0.0.0.0:{AGENT_PORT}"
        # `env VAR=val` runs under any sudo prefix, so the canary lands in spurd's
        # own environment in both the rootless and rootful launch shapes. Any
        # test-supplied agent_env vars are appended to the same `env` invocation.
        daemon_env = (
            f"env SPUR_DAEMON_ENV_CANARY={DAEMON_ENV_CANARY} {self._daemon_env_assignments(self.agent_env)}"
        )
        spurd_bin = (
            f"{self._sudo_prefix()}{daemon_env} '{self.bin_dir}/spurd'"
            if self.agent_as_root
            else f"{daemon_env} '{self.bin_dir}/spurd'"
        )
        label_args = ""
        labels = self.agent_labels.get(node_index, {})
        if labels:
            label_args = " ".join(f"--label '{k}={v}'" for k, v in labels.items())
            label_args = f" {label_args}"
        token_arg = f" --token '{self.agent_token}'" if self.agent_token else ""
        return (
            f"nohup {spurd_bin} "
            f"-f '{self.etc_dir}/spur.conf' "
            f"--controller '{self.controller_addr}' "
            f"--listen '{agent_listen}' "
            f"--state-dir '{self.state_dir}' "
            f"--hostname '{hostname}' --address '{address}' --log-level info -D"
            f"{label_args}{token_arg} "
            f"> '{self.log_dir}/spurd.log' 2>&1 & echo $!"
        )

    def _start_agents(self):
        self._agents_started = True
        stamp, _ = self._state_paths()
        for i, node in enumerate(self.nodes):
            # The first launch stamps the node's own clock: job state older than this is not this cluster's.
            cmd = f"[ -e '{stamp}' ] || touch '{stamp}'; {self._spurd_start_cmd(i)}"
            pid = node.exec(cmd).strip()
            logger.info(
                "spurd started on %s (pid %s, root=%s)",
                self.node_names[i],
                pid,
                self.agent_as_root,
            )

    def wait_ready(self, timeout: int = 120):
        """Poll sinfo until all provisioned nodes appear idle."""
        deadline = time.time() + timeout
        last_error = None
        while time.time() < deadline:
            try:
                if self._cluster_is_ready():
                    return
            except Exception as error:
                last_error = error
            time.sleep(2)
        raise TimeoutError(
            f"Cluster not ready after {timeout}s. "
            f"Expected {len(self.node_names)} idle nodes.\n"
            f"sinfo output:\n{self.sinfo()}"
        ) from last_error

    def _cluster_is_ready(self) -> bool:
        states = self.sinfo_nodes()
        if not all(name in states for name in self.node_names):
            return False
        idle = sum(
            1 for name in self.node_names if states[name].startswith("idle")
        )
        return idle >= len(self.node_names)


# --- CPU / GPU resource helpers ---

# Prints the caller's CPU affinity, its own and its job's cgroup memory limit,
# and the per-GPU sizing variables, one KEY=value per line.
RESOURCE_PROBE = r"""#!/bin/bash
CG=""
while IFS= read -r line; do
  case "$line" in 0::*) CG="${line#0::}" ;; esac
done < /proc/self/cgroup
JOB_CG="$CG"
case "$CG" in */step_*) JOB_CG="${CG%/step_*}" ;; esac
echo "CGROUP_PATH=$CG"
echo "CPUS=$(awk '/^Cpus_allowed_list:/ {print $2}' /proc/self/status)"
echo "NPROC=$(nproc)"
echo "MEM_MAX=$(cat "/sys/fs/cgroup$CG/memory.max" 2>/dev/null || echo UNREADABLE)"
echo "JOB_MEM_MAX=$(cat "/sys/fs/cgroup$JOB_CG/memory.max" 2>/dev/null || echo UNREADABLE)"
for v in SPUR_CPUS_ON_NODE SPUR_CPUS_PER_GPU SLURM_CPUS_PER_GPU SPUR_MEM_PER_GPU \
         SLURM_MEM_PER_GPU SPUR_JOB_GPUS ROCR_VISIBLE_DEVICES OMP_NUM_THREADS; do
  echo "$v=${!v-unset}"
done
echo RESOURCE_PROBE_OK
"""


def expand_nodelist(nodelist: str) -> list[str]:
    """Expand a compressed hostlist such as ``node[1-3,5]`` into node names.

    Commas inside brackets separate ranges; only top-level commas separate entries.
    """
    names: list[str] = []
    for part in re.split(r",(?![^\[]*\])", nodelist):
        part = part.strip()
        match = re.match(r"^(.*)\[([^\]]+)\](.*)$", part)
        if not match:
            if part:
                names.append(part)
            continue
        prefix, ranges, suffix = match.groups()
        for token in ranges.split(","):
            lo, _, hi = token.strip().partition("-")
            width = len(lo)
            for n in range(int(lo), int(hi or lo) + 1):
                names.append(f"{prefix}{str(n).zfill(width)}{suffix}")
    return names


def key_values(output: str) -> dict[str, str]:
    """Parse ``KEY=value`` lines (the last occurrence of a key wins)."""
    values = {}
    for line in output.splitlines():
        key, sep, value = line.partition("=")
        if sep:
            values[key.strip()] = value.strip()
    return values


def expand_cpulist(cpulist: str) -> set[int]:
    """Expand a kernel CPU list like ``0-2,5`` into a set of CPU IDs."""
    cpus: set[int] = set()
    for part in cpulist.split(","):
        part = part.strip()
        if not part:
            continue
        low, _, high = part.partition("-")
        cpus.update(range(int(low), int(high or low) + 1))
    return cpus


def numa_cpus(node: SshNode) -> list[set[int]]:
    """CPU set of each NUMA node on *node*."""
    out = node.exec("cat /sys/devices/system/node/node*/cpulist")
    return [expand_cpulist(line) for line in out.split() if line]


def threads_per_core(node: SshNode) -> int:
    """Hardware threads per core on *node* (SMT siblings)."""
    cpus = int(node.exec("nproc --all").strip())
    cores = int(node.exec("lscpu -p=CORE,SOCKET | grep -v '^#' | sort -u | wc -l").strip())
    return max(1, cpus // max(1, cores))


def restricted_cores_config(node: SshNode, per_gpu: int = 8) -> dict:
    """Config overrides reserving cores for every GPU on *node*.

    Halves *per_gpu* until the reserved cores leave a general pool, and skips
    the test when even one core per GPU does not fit.
    """
    gpus = int(node.exec("ls /dev/dri/renderD* 2>/dev/null | wc -l").strip())
    if gpus == 0:
        pytest.skip("no GPU render nodes on node 0")
    cpus = int(node.exec("nproc --all").strip())
    threads = threads_per_core(node)
    while per_gpu and gpus * per_gpu * threads >= cpus:
        per_gpu //= 2
    if not per_gpu:
        pytest.skip(f"{cpus} CPUs leave no general pool beside {gpus} GPUs' reserved cores")
    return {"nodes": [{"names": "ALL", "restricted_cores_per_gpu": per_gpu}]}


def node_reserved_cpus(show_node: str) -> tuple[int, set[int]]:
    """``RestrictedCoresPerGPU=<R>(CPUs:<list>)`` from ``scontrol show node``."""
    m = re.search(r"RestrictedCoresPerGPU=(\d+)\(CPUs:([^)]*)\)", show_node)
    assert m, f"no GPU-reserved CPUs shown:\n{show_node}"
    return int(m.group(1)), expand_cpulist(m.group(2))


# --- Job helpers ---


def parse_job_id(sbatch_output: str) -> int | None:
    """Extract job ID from sbatch output like 'Submitted batch job 42'."""
    parts = sbatch_output.split()
    if parts:
        try:
            return int(parts[-1])
        except ValueError:
            pass
    return None


# Every canonical ST code (mirrors JobState::code in spur-core).
_JOB_STATE_CODES = frozenset(
    {"PD", "R", "CG", "CD", "F", "CA", "TO", "NF", "PR", "S", "DL", "OOM", "RQ"}
)

# Codes that end a run for good (mirrors JobState::is_terminal). PR/RQ requeue
# back to pending, so they are deliberately not terminal.
_TERMINAL_STATE_CODES = frozenset({"CD", "F", "CA", "TO", "NF", "DL", "OOM"})

# The default `%.2t` squeue column truncates the only three-character code.
_TRUNCATED_STATE_CODES = {"OO": "OOM"}


def job_state(squeue_output: str, job_id: int) -> str | None:
    """Parse job state from squeue -t all output."""
    lines = squeue_output.splitlines()
    if not lines:
        return None
    try:
        state_index = lines[0].split().index("ST")
    except ValueError:
        return None

    id_str = str(job_id)
    for line in lines[1:]:
        fields = line.split()
        if not fields or fields[0] != id_str:
            continue
        if state_index >= len(fields):
            return None
        state = _TRUNCATED_STATE_CODES.get(fields[state_index], fields[state_index])
        return state if state in _JOB_STATE_CODES else None
    return None


def wait_until(predicate, timeout_s: int, interval_s: int = 3,
               desc: str = "condition",
               tolerate: tuple[type[Exception], ...] = ()):
    """Poll *predicate* until it returns a truthy value, and return that value.

    Exceptions of a *tolerate* type count as "not yet", e.g. a CLI call while
    the controller restarts. The last one is chained to the TimeoutError so a
    timeout still says why the condition never held."""
    deadline = time.time() + timeout_s
    last_error = None
    while time.time() < deadline:
        try:
            result = predicate()
            if result:
                return result
        except tolerate as error:
            last_error = error
        time.sleep(interval_s)
    raise TimeoutError(f"timed out after {timeout_s}s waiting for: {desc}") from last_error


def wait_node_state(cluster: "SpurCluster", node_name: str, target_states,
                    timeout: int = 60) -> str:
    """Poll sinfo until *node_name* reaches a state starting with one of
    *target_states*, and return that state."""
    def reached():
        state = cluster.sinfo_nodes().get(node_name)
        if state is not None and state.startswith(tuple(target_states)):
            return state
        return None

    return wait_until(reached, timeout_s=timeout, interval_s=2,
                      desc=f"node {node_name} reaching {target_states}",
                      tolerate=(Exception,))


def wait_node_gone(cluster: "SpurCluster", node_name: str, timeout: int = 60) -> None:
    """Poll sinfo until *node_name* no longer appears."""
    wait_until(lambda: node_name not in cluster.sinfo_nodes(),
               timeout_s=timeout, interval_s=2,
               desc=f"node {node_name} disappearing", tolerate=(Exception,))


def retry_until_qos_ready(submit, timeout: int = 15) -> str:
    """Retry *submit* while the controller's QoS cache has not yet loaded a QoS
    created moments earlier via ``sacctmgr``. The cache refreshes on a fixed
    interval (``fairshare_refresh_secs``), not on write.

    Handles both a checked submit that raises ``RuntimeError`` (``cluster.sbatch``)
    and an unchecked one that returns the error text (``cli_as_user``)."""
    deadline = time.time() + timeout
    while True:
        try:
            out = submit()
        except RuntimeError as error:
            if "does not exist" not in str(error) or time.time() >= deadline:
                raise
            time.sleep(1)
            continue
        if "does not exist" in out and time.time() < deadline:
            time.sleep(1)
            continue
        return out


def wait_job_state(
    cluster: SpurCluster, job_id: int, state: str, timeout: int = 120
) -> None:
    """Wait until the job reaches the given squeue state (e.g. PD, R)."""
    deadline = time.time() + timeout
    while time.time() < deadline:
        sq = cluster.squeue_all()
        if job_state(sq, job_id) == state:
            return
        time.sleep(2)
    raise TimeoutError(
        f"Job {job_id} did not reach state {state} within {timeout}s"
    )


def wait_job(cluster: SpurCluster, job_id: int, timeout: int = 120) -> str:
    """
    Wait for a job to reach a terminal state. Returns the final state string.
    Returns "GONE" if the job disappears from the queue after being seen.
    Raises TimeoutError if the job doesn't finish within the timeout.
    """
    deadline = time.time() + timeout
    last = ""
    seen = False
    while time.time() < deadline:
        sq = cluster.squeue_all()
        state = job_state(sq, job_id)
        if state in _TERMINAL_STATE_CODES:
            return state
        if state is None:
            if seen:
                return last if last else "GONE"
            # Job not visible yet — give scheduler a moment
            time.sleep(1)
            continue
        seen = True
        last = state
        time.sleep(2)
    raise TimeoutError(
        f"Job {job_id} did not finish within {timeout}s (last state: {last})"
    )


def wait_sacct_row(cluster: SpurCluster, job_id: int, fmt: str,
                   timeout: int = 60) -> str:
    """Poll `sacct -j <id> -n -o <fmt>` until the job's row appears.

    Job history is recorded asynchronously after the job ends, so callers
    must poll. Returns the matching row (whitespace-joined). Raises TimeoutError.
    """
    deadline = time.time() + timeout
    id_str = str(job_id)
    last = ""
    while time.time() < deadline:
        out = cluster.sacct(["-j", id_str, "-n", "-o", fmt])
        for line in out.splitlines():
            fields = line.split()
            if fields and fields[0] == id_str:
                return " ".join(fields)
        last = out
        time.sleep(2)
    raise TimeoutError(
        f"Job {job_id} did not appear in sacct within {timeout}s (last: {last!r})"
    )
