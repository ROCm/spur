# Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
# SPDX-License-Identifier: Apache-2.0

"""
Pytest configuration and fixtures for Spur native-host E2E tests.

See docs/developer/building.rst for full environment variable reference.
"""

import logging
import os
import warnings
from pathlib import Path

import pytest

from cluster import (
    HA_HEALTH_TICK_SECS,
    HA_HEARTBEAT_TIMEOUT_SECS,
    SshNode,
    SpurCluster,
    deep_merge,
    ensure_bins,
    make_remote_dir,
)
from wg_cluster import MESH_CIDR, WG_IFACE, WgMesh, wg_available

logger = logging.getLogger(__name__)

_REPO_ROOT = Path(__file__).resolve().parents[3]


# Requesting any of these fixtures (directly or transitively) makes a test a GPU
# test; conftest auto-marks it `gpu` so CI can route it without a manual tag.
_GPU_FIXTURES = frozenset({"gpu_cluster", "gpu_container_cluster"})


def pytest_configure(config):
    config.addinivalue_line(
        "markers",
        "mpi: MPI end-to-end tests requiring spur_mpi_pmix.so, libpmix, and mpicc",
    )
    config.addinivalue_line(
        "markers",
        "k0s: native spur-managed k0s cluster tests (rootful spurd + systemd + etcd; slow)",
    )
    config.addinivalue_line(
        "markers",
        "gpu: requires GPU hardware on the nodes (auto-applied to tests using GPU fixtures)",
    )


# tryfirst so the marker lands before pytest's built-in `-m` deselection runs.
@pytest.hookimpl(tryfirst=True)
def pytest_collection_modifyitems(items):
    for item in items:
        if _GPU_FIXTURES.intersection(getattr(item, "fixturenames", ())):
            item.add_marker("gpu")


def _get_nodes_config() -> list[str]:
    raw = os.environ.get("SPUR_TEST_NODES", "")
    nodes = [n.strip() for n in raw.split(",") if n.strip()]
    if not nodes:
        pytest.exit("SPUR_TEST_NODES not set — cannot run E2E tests", returncode=1)
    return nodes


def _get_ssh_user() -> str:
    user = os.environ.get("SPUR_TEST_SSH_USER", "")
    if not user:
        pytest.exit("SPUR_TEST_SSH_USER not set — cannot run E2E tests", returncode=1)
    return user


def _get_ssh_password() -> str | None:
    return os.environ.get("SPUR_TEST_SSH_PASSWORD") or None


def _get_ssh_key() -> str | None:
    key = os.environ.get("SPUR_TEST_SSH_KEY", "")
    return key if key else None


def _parse_node_entry(entry: str, default_user: str) -> tuple[str, str, int, str]:
    """Split a ``[user@]host[:port][=address]`` node entry into
    (host, user, ssh_port, address).

    Lets a bed mix SSH identities per node (e.g. a login/controller host
    reachable as one user and a lab GPU worker reachable as another) without
    requiring uniform credentials across SPUR_TEST_NODES. The port only applies
    to the SSH connection (e.g. a node reached through a tunnel). The optional
    ``=address`` is what the daemons advertise to each other, for beds where
    the SSH host (e.g. a tunnel's ``localhost``) isn't a reachable cluster
    address; it defaults to ``host`` when omitted.
    """
    user = default_user
    if "@" in entry:
        user, entry = entry.split("@", 1)
    address = ""
    if "=" in entry:
        entry, address = entry.split("=", 1)
    host, sep, port = entry.rpartition(":")
    if sep and port.isdigit() and ":" not in host:
        return host, user, int(port), address or host
    return entry, user, 22, address or entry


def _get_binaries_dir() -> str:
    return os.environ.get(
        "SPUR_TEST_BINARIES_DIR",
        str(_REPO_ROOT / "target" / "release"),
    )


@pytest.fixture(scope="session")
def ssh_nodes():
    """
    Session-scoped SSH connections to all nodes.
    Stays open for the entire test run.
    """
    nodes_config = _get_nodes_config()
    default_user = _get_ssh_user()
    ssh_password = _get_ssh_password()
    ssh_key = _get_ssh_key()

    nodes = []
    for entry in nodes_config:
        host, user, port, address = _parse_node_entry(entry, default_user)
        node = SshNode(host, user, password=ssh_password, key_path=ssh_key, port=port,
                       address=address)
        nodes.append(node)

    yield nodes

    for node in nodes:
        node.close()


@pytest.fixture(scope="session")
def remote_bin_dir(ssh_nodes, tmp_path_factory):
    """
    Session-scoped remote directory for binaries.

    If SPUR_TEST_REMOTE_BIN_DIR is set, uses that fixed path (not cleaned up).
    This is useful for CI where a predictable path is needed for AppArmor profiles.

    Otherwise, generates an ephemeral path from tmp_path_factory and cleans up
    at session end.
    """
    fixed = os.environ.get("SPUR_TEST_REMOTE_BIN_DIR", "")
    if fixed:
        yield fixed
        return

    session_tmp = tmp_path_factory.getbasetemp()
    # Lives on the disposable test VMs and is removed at session end.
    remote_path = f"/tmp/spur-e2e-bin-{session_tmp.name}"  # nosec B108

    yield remote_path

    for node in ssh_nodes:
        node.exec_allow_fail(f"rm -rf '{remote_path}'")


@pytest.fixture(scope="session", autouse=True)
def _ensure_bins(ssh_nodes, remote_bin_dir):
    """
    Session-scoped: uploads binaries to all nodes once.
    Skips upload if binary already exists with matching size.
    """
    ensure_bins(ssh_nodes, _get_binaries_dir(), remote_bin_dir)


def _deploy_cluster(ssh_nodes, remote_bin_dir, *, agent_as_root: bool = False,
                    config_overrides: dict | None = None,
                    agent_labels: dict[int, dict[str, str]] | None = None):
    """Helper: create, deploy, and return a SpurCluster. Tears down on deploy failure or skip."""
    c = SpurCluster(ssh_nodes, make_remote_dir(), remote_bin_dir)
    try:
        c.deploy(config_overrides=config_overrides, agent_as_root=agent_as_root,
                 agent_labels=agent_labels)
    except BaseException:
        c.teardown()
        raise
    return c


def _assert_agent_runs_as_root(c: SpurCluster) -> None:
    """Fail a root-mode run whose spurd is not root: it would use no namespaces, no launcher,
    and pass without exercising the root path."""
    agent_user = c.spurd_agent_user(0)
    if agent_user != "root":
        c.teardown()
        pytest.fail(f"agent_as_root needs a rootful spurd, got user {agent_user!r}")


def _provision_cluster(ssh_nodes, remote_bin_dir):
    """Helper: create and provision (but do not start) a SpurCluster."""
    c = SpurCluster(ssh_nodes, make_remote_dir(), remote_bin_dir)
    try:
        c.provision()
    except Exception:
        c.teardown()
        raise
    return c


@pytest.fixture
def cluster_config_overrides():
    """Override this fixture in tests/classes to customise the cluster config.

    Return a dict that will be deep-merged into the default config before
    spurctld starts.  The default (no overrides) returns None.
    """
    return None


@pytest.fixture
def agent_as_root():
    """Override this fixture in tests/modules to run spurd as root (via sudo).

    Read by the ``cluster`` and ``accounting_cluster`` fixtures. Defaults to a
    regular-user spurd, so a file that does not override it is unaffected.
    """
    return False


@pytest.fixture
def cluster(ssh_nodes, remote_bin_dir, cluster_config_overrides, agent_as_root):
    """
    Per-test fixture: a fully running Spur cluster with default config.
    Torn down (processes killed, dirs removed) after the test.
    """
    spur_cluster = _deploy_cluster(ssh_nodes, remote_bin_dir,
                                   agent_as_root=agent_as_root,
                                   config_overrides=cluster_config_overrides)
    if agent_as_root:
        _assert_agent_runs_as_root(spur_cluster)
    yield spur_cluster
    spur_cluster.teardown()


@pytest.fixture
def unstarted_cluster(ssh_nodes, remote_bin_dir):
    """
    Per-test fixture: a provisioned cluster (dirs created, hostnames
    resolved) but **not started**.

    The test should write any scripts or files it needs, then call
    ``cluster.start(config_overrides)`` to bring up the daemons with
    the desired configuration.
    """
    spur_cluster = _provision_cluster(ssh_nodes, remote_bin_dir)
    yield spur_cluster
    spur_cluster.teardown()


@pytest.fixture
def multi_node_cluster(ssh_nodes, remote_bin_dir, cluster_config_overrides):
    """
    Per-test fixture for multi-node tests.
    Skips if fewer than 2 nodes are configured.
    """
    if len(ssh_nodes) < 2:
        pytest.skip(
            f"Multi-node tests require at least 2 nodes in SPUR_TEST_NODES "
            f"(got {len(ssh_nodes)})"
        )

    spur_cluster = _deploy_cluster(ssh_nodes, remote_bin_dir,
                                   config_overrides=cluster_config_overrides)
    yield spur_cluster
    spur_cluster.teardown()


@pytest.fixture
def cgroup_cluster(ssh_nodes, remote_bin_dir, cluster_config_overrides):
    """
    Per-test fixture for cgroup enforcement tests: a rootful, non-GPU cluster.

    spurd must be root to create ``/sys/fs/cgroup/spur/job_<id>_<attempt>``; an
    unprivileged agent degrades to "no isolation" and every limit assertion
    would then pass vacuously, so the agent's user is checked up front.
    """
    if len(ssh_nodes) < 1:
        pytest.skip("cgroup tests require at least one node in SPUR_TEST_NODES")
    fstype = ssh_nodes[0].exec_allow_fail("stat -fc %T /sys/fs/cgroup").strip()
    if "cgroup2fs" not in fstype:
        pytest.skip(f"node 0 is not running cgroup v2 (/sys/fs/cgroup is {fstype!r})")

    c = _deploy_cluster(ssh_nodes, remote_bin_dir, agent_as_root=True,
                        config_overrides=cluster_config_overrides)
    try:
        agent_user = c.spurd_agent_user(0)
        assert agent_user == "root", (
            f"cgroup enforcement needs a rootful agent, got user {agent_user!r}"
        )
        yield c
    finally:
        c.teardown()


@pytest.fixture
def k8s_multicp_cluster(ssh_nodes, remote_bin_dir):
    """Native k0s enabled, spurd rootful. Skips unless >= 3 nodes (etcd quorum) + sudo."""
    if len(ssh_nodes) < 3:
        pytest.skip(
            f"multi-CP k0s tests require at least 3 nodes for an etcd quorum "
            f"(got {len(ssh_nodes)})"
        )
    c = SpurCluster(ssh_nodes, make_remote_dir(), remote_bin_dir)
    c.provision()
    c.root_agent_preflight()
    try:
        c.start(
            config_overrides={"cluster": {"enabled": True, "cni": "kuberouter"}},
            agent_as_root=True,
        )
    except Exception:
        c.teardown()
        raise
    yield c
    try:
        c.k8s_down(reset=True)
        c.wait_k8s_phase("down", timeout=180)
    except Exception:
        logger.warning("k8s teardown failed; continuing cluster teardown", exc_info=True)
    c.teardown()


@pytest.fixture
def k8s_calico_direct_cluster(ssh_nodes, remote_bin_dir):
    """Native k0s, calico CNI, WireGuard mesh OFF (`network.wg_enabled` unset ->
    False). A single control plane needs no etcd quorum, so this only needs 2
    nodes — unlike ``k8s_multicp_cluster``'s HA scenarios."""
    if len(ssh_nodes) < 2:
        pytest.skip(
            f"a single-CP k0s cluster needs at least 2 nodes (got {len(ssh_nodes)})"
        )
    c = SpurCluster(ssh_nodes, make_remote_dir(), remote_bin_dir)
    c.provision()
    c.root_agent_preflight()
    _reset_k0s_all_nodes(c)
    try:
        c.start(
            config_overrides={"cluster": {"enabled": True, "cni": "calico"}},
            agent_as_root=True,
        )
    except Exception:
        c.teardown()
        raise
    yield c
    try:
        c.k8s_down(reset=True)
        c.wait_k8s_phase("down", timeout=180)
    except Exception:
        logger.warning("k8s teardown failed; continuing cluster teardown", exc_info=True)
    c.teardown()
    _reset_k0s_all_nodes(c)


# Kubernetes cluster jobs (`sbatch --k8s`). A cluster job needs a verified owner, so these run with
# auth disabled (any owner) and submit as root. The long default leaves room for a node downloading k0s.
K8S_JOB_PROVISIONING_SECS = 300
K8S_JOB_SHORT_PROVISIONING_SECS = 60
# A release that does not exist: spurd's install fails at the checksum manifest, before any download.
NO_SUCH_K0S_VERSION = "v0.0.0+k0s.0"


def _start_k8s_job_cluster(ssh_nodes, remote_bin_dir, *, agent_as_root: bool,
                           provisioning_secs: int, unreachable_k0s: bool = False,
                           admin_kubeconfig: bool = True, auth_mode: str = "disabled",
                           accounting: bool = False, native_auth: bool = False,
                           config_overrides: dict | None = None):
    c = SpurCluster(ssh_nodes, make_remote_dir(), remote_bin_dir)
    if accounting:
        _enable_accounting_or_skip(c, ssh_nodes, remote_bin_dir)
    c.provision()
    # Every test submits as root with ``sudo -u root``, whatever user spurd runs as.
    c.root_agent_preflight()
    try:
        _reset_k0s_all_nodes(c, strict=True)
    except Exception:
        c.teardown()
        raise
    cluster = {
        "enabled": True,
        "cni": "kuberouter",
        "k8s_provisioning_timeout_secs": provisioning_secs,
    }
    if admin_kubeconfig:
        cluster["allow_admin_kubeconfig"] = True
    if unreachable_k0s:
        # No binary at this path and no such release to install: k0s cannot start on any node.
        cluster["k0s_binary"] = f"{c.remote_dir}/no-such-k0s"
        cluster["k0s_version"] = NO_SUCH_K0S_VERSION
    # A cluster job needs a verified owner and the default harness has no identity provider, so it
    # runs with auth disabled; the refusal test uses permissive mode to observe the no-identity refusal.
    auth = {"allow_root_jobs": True, "mode": auth_mode}
    if native_auth:
        # Callers are verified by the kernel's view of them; UID 0 is the Administrator.
        auth.update({"plugin": "spur", "allow_uid_zero_administrator": True})
    overrides = deep_merge({"cluster": cluster, "auth": auth}, config_overrides or {})
    try:
        if native_auth:
            _enable_native_auth(c)
        c.start(config_overrides=overrides, agent_as_root=agent_as_root)
    except Exception:
        c.teardown()
        raise
    return c


def _enable_accounting_or_skip(c, ssh_nodes, remote_bin_dir):
    """Opt *c* in to accounting, skipping with the reason when Docker or the binaries are absent."""
    try:
        ensure_bins(ssh_nodes[:1], _get_binaries_dir(), remote_bin_dir, with_accounting=True)
    except FileNotFoundError as e:
        pytest.skip(f"accounting binaries unavailable: {e}")
    try:
        c.enable_accounting()
    except RuntimeError as e:
        pytest.skip(str(e))


def _enable_native_auth(c):
    """Point the CLI and daemons of a provisioned, unstarted cluster at ``spurauthd`` and the
    native keys, as ``test_native_plugin.py`` does."""
    paths = c.install_native_jwks()
    sock = f"{c.remote_dir}/auth.sock"
    c.cli_env = {
        "SPUR_AUTH_PLUGIN": "spur",
        "SPUR_AUTH_SOCKET": sock,
        "SPUR_CLUSTER_NAME": "e2e-test",
    }
    c.daemon_env = {
        "SPUR_AUTH_JWKS": paths["auth"],
        "SPUR_CRED_VERIFICATION_JWKS": paths["cred-verification"],
        "SPUR_CONTROLLER_VERIFICATION_JWKS": paths["controller-verification"],
        "SPUR_AUTH_SOCKET": sock,
        "SPUR_CLUSTER_NAME": "e2e-test",
    }
    c.controller_env = {
        "SPUR_CRED_SIGNING_JWKS": paths["cred-signing"],
        "SPUR_CONTROLLER_SIGNING_JWKS": paths["controller-signing"],
        "SPUR_NODE_SIGNING_JWKS": paths["node-signing"],
    }
    c.start_native_mint(paths["auth"], sock)


def _finish_k8s_job_cluster(c):
    """End every cluster job and the admin cluster while the controller still runs. A forced reset
    after the daemons stop is the backstop, so a failed test cannot leave k0s on a shared node."""
    try:
        for job_id in c.k8s_job_ids:
            c.k8s_job_cancel(job_id)
        c.k8s_down(reset=True)
        c.wait_k8s_phase("down", timeout=180)
        for index in range(len(c.nodes)):
            c.wait_k8s_node_clean(index, timeout=240)
    except Exception:
        logger.warning("cluster job teardown did not converge; forcing a k0s reset", exc_info=True)
    c.teardown()
    _reset_k0s_all_nodes(c, strict=True)


@pytest.fixture
def k8s_job_cluster(ssh_nodes, remote_bin_dir):
    """Cluster jobs enabled, spurd as root. Single-node cluster jobs need 1 node, multi-node
    ones need more (the tests call ``require_nodes``). Skips without sudo."""
    c = _start_k8s_job_cluster(ssh_nodes, remote_bin_dir, agent_as_root=True,
                               provisioning_secs=K8S_JOB_PROVISIONING_SECS)
    yield c
    _finish_k8s_job_cluster(c)


@pytest.fixture
def k8s_job_cluster_permissive(ssh_nodes, remote_bin_dir):
    """Like ``k8s_job_cluster`` but with the default permissive auth mode, so a cluster-job submit
    with no verified identity is refused. For the no-identity refusal test only."""
    c = _start_k8s_job_cluster(ssh_nodes, remote_bin_dir, agent_as_root=True,
                               provisioning_secs=K8S_JOB_SHORT_PROVISIONING_SECS,
                               auth_mode="permissive")
    yield c
    _finish_k8s_job_cluster(c)


@pytest.fixture(params=["root-spurd", "user-spurd"])
def k8s_job_cluster_by_agent(request, ssh_nodes, remote_bin_dir):
    """Like ``k8s_job_cluster``, run once with spurd as root and once as the ssh user. For
    scenarios whose outcome does not depend on the agent, such as a refused submit."""
    as_root = request.param == "root-spurd"
    c = _start_k8s_job_cluster(
        ssh_nodes, remote_bin_dir, agent_as_root=as_root,
        provisioning_secs=K8S_JOB_PROVISIONING_SECS if as_root else K8S_JOB_SHORT_PROVISIONING_SECS)
    yield c
    _finish_k8s_job_cluster(c)


@pytest.fixture
def k8s_job_user_cluster(ssh_nodes, remote_bin_dir):
    """Cluster jobs enabled, spurd as the (non-root) ssh user. Such an agent does not advertise
    cluster job support, so a cluster job stays pending."""
    c = _start_k8s_job_cluster(ssh_nodes, remote_bin_dir, agent_as_root=False,
                               provisioning_secs=K8S_JOB_SHORT_PROVISIONING_SECS)
    yield c
    _finish_k8s_job_cluster(c)


@pytest.fixture
def k8s_job_unstartable_cluster(ssh_nodes, remote_bin_dir):
    """Cluster jobs enabled, spurd as root, but k0s cannot be found or installed on any node,
    and a short provisioning timeout. Only this cluster's config changes; nothing on a node."""
    c = _start_k8s_job_cluster(ssh_nodes, remote_bin_dir, agent_as_root=True,
                               provisioning_secs=K8S_JOB_SHORT_PROVISIONING_SECS,
                               unreachable_k0s=True)
    yield c
    _finish_k8s_job_cluster(c)


@pytest.fixture
def k8s_job_upgrade_cluster(ssh_nodes, remote_bin_dir):
    """For the upgrade test: skips unless ``SPUR_TEST_BASELINE_BINARIES_DIR`` is set. The config
    leaves out ``allow_admin_kubeconfig``, which a previous release may not know."""
    if not os.environ.get("SPUR_TEST_BASELINE_BINARIES_DIR", "").strip():
        pytest.skip(
            "off by default: CI does not provide baseline binaries; set "
            "SPUR_TEST_BASELINE_BINARIES_DIR to a prior release's binaries to run the upgrade test"
        )
    c = _start_k8s_job_cluster(ssh_nodes, remote_bin_dir, agent_as_root=True,
                               provisioning_secs=K8S_JOB_PROVISIONING_SECS, admin_kubeconfig=False)
    yield c
    _finish_k8s_job_cluster(c)


@pytest.fixture
def k8s_job_auth_cluster(ssh_nodes, remote_bin_dir):
    """Cluster jobs under verified identities: native plugin, ``mode = "required"``, accounting
    for the Operator role, UID 0 as Administrator. Skips without Docker (Postgres on node 0)."""
    c = _start_k8s_job_cluster(ssh_nodes, remote_bin_dir, agent_as_root=True,
                               provisioning_secs=K8S_JOB_PROVISIONING_SECS, auth_mode="required",
                               native_auth=True, accounting=True, admin_kubeconfig=False)
    yield c
    _finish_k8s_job_cluster(c)


# Spurd heartbeats every 30 s, so a timeout at or below that makes a live node look dead.
K8S_JOB_HEARTBEAT_TIMEOUT_SECS = 60
K8S_JOB_HEALTH_TICK_SECS = 30


@pytest.fixture
def k8s_job_node_loss_cluster(ssh_nodes, remote_bin_dir):
    """``k8s_job_cluster`` with a heartbeat timeout short enough to detect a dead agent in minutes."""
    c = _start_k8s_job_cluster(
        ssh_nodes, remote_bin_dir, agent_as_root=True, provisioning_secs=K8S_JOB_PROVISIONING_SECS,
        config_overrides={"controller": {"heartbeat_timeout_secs": K8S_JOB_HEARTBEAT_TIMEOUT_SECS,
                                         "health_tick_secs": K8S_JOB_HEALTH_TICK_SECS}})
    yield c
    _finish_k8s_job_cluster(c)


@pytest.fixture
def k8s_job_preempt_cluster(request, ssh_nodes, remote_bin_dir):
    """``k8s_job_cluster`` with QOS-priority preemption in the partition mode of ``request.param``
    (``cancel``, ``requeue`` or ``suspend``). Eligibility comes from QOS, so it needs accounting
    and skips without Docker."""
    partition = {
        "name": "default", "state": "UP", "default": True, "nodes": "ALL",
        "max_time": "24:00:00", "default_time": "10:00", "preempt_mode": request.param,
    }
    c = _start_k8s_job_cluster(
        ssh_nodes, remote_bin_dir, agent_as_root=True, provisioning_secs=K8S_JOB_PROVISIONING_SECS,
        accounting=True,
        config_overrides={"partitions": [partition], "scheduler": {"preempt_type": "qos_priority"}})
    yield c
    _finish_k8s_job_cluster(c)


@pytest.fixture
def ha_cluster(ssh_nodes, remote_bin_dir):
    """3-controller Raft HA cluster: spurctld on every node (real election,
    real peers), spurd on every node. Skips unless >= 3 nodes are configured."""
    if len(ssh_nodes) < 3:
        pytest.skip(f"HA controller tests require >= 3 nodes (got {len(ssh_nodes)})")
    c = SpurCluster(ssh_nodes, make_remote_dir(), remote_bin_dir)
    c.provision()
    try:
        c.start_ha(
            3,
            config_overrides={
                "controller": {
                    "heartbeat_timeout_secs": HA_HEARTBEAT_TIMEOUT_SECS,
                    "health_tick_secs": HA_HEALTH_TICK_SECS,
                }
            },
        )
    except Exception:
        c.teardown()
        raise
    yield c
    c.teardown()


@pytest.fixture
def accounting_cluster(ssh_nodes, remote_bin_dir, cluster_config_overrides, agent_as_root):
    """
    Per-test fixture: a running cluster with Postgres on node 0.

    Accounting runs inside spurctld. Skips if node 0 lacks Docker.
    """
    if len(ssh_nodes) < 1:
        pytest.skip("accounting tests require at least one node")
    try:
        ensure_bins(ssh_nodes[:1], _get_binaries_dir(), remote_bin_dir,
                    with_accounting=True)
    except FileNotFoundError as e:
        pytest.skip(f"accounting binaries unavailable: {e}")

    c = SpurCluster(ssh_nodes, make_remote_dir(), remote_bin_dir)
    try:
        c.enable_accounting()
    except RuntimeError as e:
        pytest.skip(str(e))
    try:
        c.deploy(config_overrides=cluster_config_overrides, agent_as_root=agent_as_root)
    except BaseException:
        c.teardown()
        raise
    if agent_as_root:
        _assert_agent_runs_as_root(c)
    yield c
    c.teardown()


def _any_node_has_gpu(nodes: list[SshNode]) -> bool:
    for node in nodes:
        probe = node.exec_allow_fail(
            "ls /dev/kfd /dev/dri/card* /dev/dri/renderD* 2>/dev/null | head -1"
        )
        if probe.strip():
            return True
    return False


@pytest.fixture
def gpu_cluster(request, ssh_nodes, remote_bin_dir, cluster_config_overrides):
    """
    Per-test fixture for GPU tests.

    Skips the entire test if no node has GPU device nodes.
    Decorate a test with ``@pytest.mark.rootful`` to launch spurd via sudo.
    Honours ``cluster_config_overrides`` like ``cluster``.
    """
    if len(ssh_nodes) < 1:
        pytest.skip("GPU tests require at least one node in SPUR_TEST_NODES")
    if not _any_node_has_gpu(ssh_nodes):
        pytest.skip("no GPU device nodes (/dev/kfd, /dev/dri/card*, /dev/dri/renderD*) on any node")

    as_root = request.node.get_closest_marker("rootful") is not None
    c = _deploy_cluster(ssh_nodes, remote_bin_dir, agent_as_root=as_root,
                        config_overrides=cluster_config_overrides)
    yield c
    c.teardown()


@pytest.fixture
def gpu_pmix_cluster(request, ssh_nodes, remote_bin_dir):
    """Like gpu_cluster, but also deploys and wires up the pmix plugin."""
    if len(ssh_nodes) < 1:
        pytest.skip("GPU tests require at least one node in SPUR_TEST_NODES")
    if not _any_node_has_gpu(ssh_nodes):
        pytest.skip("no GPU device nodes (/dev/kfd, /dev/dri/card*, /dev/dri/renderD*) on any node")
    try:
        ensure_bins(ssh_nodes, _get_binaries_dir(), remote_bin_dir, with_mpi_plugin=True)
    except FileNotFoundError as exc:
        pytest.skip(str(exc))

    plugin_dir = str(Path(remote_bin_dir).parent / "lib" / "spur")
    as_root = request.node.get_closest_marker("rootful") is not None
    c = _deploy_cluster(
        ssh_nodes,
        remote_bin_dir,
        agent_as_root=as_root,
        config_overrides={"mpi": {"plugin_dir": plugin_dir}},
    )
    yield c
    c.teardown()


@pytest.fixture(scope="class")
def label_cluster(ssh_nodes, remote_bin_dir):
    """Class-scoped cluster for node label and partition selector tests."""
    if len(ssh_nodes) < 2:
        pytest.skip(
            f"Label cluster requires at least 2 nodes in SPUR_TEST_NODES "
            f"(got {len(ssh_nodes)})"
        )

    c = _deploy_cluster(
        ssh_nodes,
        remote_bin_dir,
        config_overrides={
            "partitions": [
                {
                    "name": "gpu",
                    "state": "UP",
                    "selector": {"gpu": "mi300x"},
                    "max_time": "1:00:00",
                },
                {
                    "name": "catchall",
                    "state": "UP",
                    "default": True,
                    "nodes": "ALL",
                    "max_time": "1:00:00",
                },
            ],
        },
        agent_labels={0: {"gpu": "mi300x"}},
    )
    yield c
    c.teardown()


@pytest.fixture
def mpi_multi_node_cluster(ssh_nodes, remote_bin_dir, cluster_config_overrides):
    """Multi-node MPI tests with spur_mpi_pmix.so deployed."""
    if len(ssh_nodes) < 2:
        pytest.skip(
            f"Multi-node MPI tests require at least 2 nodes in SPUR_TEST_NODES "
            f"(got {len(ssh_nodes)})"
        )
    try:
        ensure_bins(
            ssh_nodes,
            _get_binaries_dir(),
            remote_bin_dir,
            with_mpi_plugin=True,
        )
    except FileNotFoundError as exc:
        pytest.skip(str(exc))

    plugin_dir = str(Path(remote_bin_dir).parent / "lib" / "spur")
    mpi_cfg = {
        "mpi": {
            "plugin_dir": plugin_dir,
        }
    }
    overrides = cluster_config_overrides or {}
    merged = deep_merge(dict(overrides), mpi_cfg) if isinstance(overrides, dict) else mpi_cfg

    c = _deploy_cluster(ssh_nodes, remote_bin_dir, config_overrides=merged)
    c.mpi_preflight(2)
    yield c
    c.teardown()


@pytest.fixture
def mpi_cluster(ssh_nodes, remote_bin_dir, cluster_config_overrides):
    """Single-node MPI tests with spur_mpi_pmix.so deployed."""
    if len(ssh_nodes) < 1:
        pytest.skip("MPI tests require at least one node in SPUR_TEST_NODES")
    try:
        ensure_bins(
            ssh_nodes,
            _get_binaries_dir(),
            remote_bin_dir,
            with_mpi_plugin=True,
        )
    except FileNotFoundError as exc:
        pytest.skip(str(exc))

    plugin_dir = str(Path(remote_bin_dir).parent / "lib" / "spur")
    mpi_cfg = {
        "mpi": {
            "plugin_dir": plugin_dir,
        }
    }
    overrides = cluster_config_overrides or {}
    merged = deep_merge(dict(overrides), mpi_cfg) if isinstance(overrides, dict) else mpi_cfg

    c = _deploy_cluster(ssh_nodes, remote_bin_dir, config_overrides=merged)
    c.mpi_preflight(1)
    yield c
    c.teardown()


# --- WireGuard mesh fixtures -------------------------------------------------
#
# WireGuard tests run wherever the nodes can run a real mesh — no opt-in env var
# (mirroring gpu_cluster / k8s_multicp_cluster, which auto-run on capable beds).
# The fixtures flip network.wg_enabled on in config and stand up the spur0 mesh;
# they DETECT the wg data plane and skip cleanly when it is absent (a test does
# not install its own dependencies — nodes are expected to ship WireGuard).

# Test pod / service CIDRs, clear of the mesh CIDR and the CI runner underlay.
POD_CIDR = "10.47.0.0/16"
SERVICE_CIDR = "10.48.0.0/16"


def _wg_addresses() -> dict[int, str] | None:
    """Optional explicit per-node mesh addresses, positional like SPUR_TEST_NODES.

    Mirrors spur-toolkit's per-node ``spur_wg_address`` inventory var. Example:
    ``SPUR_TEST_WG_ADDRESSES=10.46.0.1,10.46.0.2,10.46.0.3``. When unset, WgMesh
    falls back to its default assignment. When set, the count must match
    SPUR_TEST_NODES.
    """
    raw = os.environ.get("SPUR_TEST_WG_ADDRESSES", "").strip()
    if not raw:
        return None
    addrs = [a.strip() for a in raw.split(",") if a.strip()]
    nodes = _get_nodes_config()
    if len(addrs) != len(nodes):
        pytest.exit(
            f"SPUR_TEST_WG_ADDRESSES has {len(addrs)} entries but SPUR_TEST_NODES "
            f"has {len(nodes)} — they must match", returncode=1
        )
    return {i: a for i, a in enumerate(addrs)}


def _require_wireguard(cluster: SpurCluster) -> None:
    """Skip unless every node can run a real WireGuard mesh.

    Checks ``wg``/``wg-quick`` plus a usable data plane (kernel module or the
    ``wireguard-go`` userspace fallback) via :func:`wg_available`. Nodes are
    expected to ship WireGuard (CI bakes it into the image); a test does not
    install its own dependencies, so a node without it skips rather than failing.
    """
    sudo = cluster._sudo_prefix()
    for node in cluster.nodes:
        ok, reason = wg_available(node, sudo)
        if not ok:
            pytest.skip(f"WireGuard unavailable on {node.host}: {reason}")


@pytest.fixture
def raw_wg_mesh(ssh_nodes, remote_bin_dir):
    """A raw WireGuard mesh across all nodes (no spur daemons).

    Provisions a :class:`SpurCluster` only to resolve node names, then stands up
    the ``spur0`` interface via ``net init`` on node 0 and ``net join`` on the
    rest, promoted to a full mesh. Unlike the other WG fixtures, no spurctld/spurd
    runs underneath. Fully torn down (interfaces + confs removed) after the test
    so a shared node is left clean.
    """
    if len(ssh_nodes) < 2:
        pytest.skip(f"WG mesh needs >= 2 nodes (got {len(ssh_nodes)})")
    c = SpurCluster(ssh_nodes, make_remote_dir(), remote_bin_dir)
    c.provision()  # resolves node_names; no daemons started
    c.root_agent_preflight()  # rootful: spur0 needs wg/ip via sudo; skips if none
    _require_wireguard(c)
    mesh = WgMesh(ssh_nodes, c.node_names, remote_bin_dir, c._sudo_prefix(),
                  iface=WG_IFACE, wg_addresses=_wg_addresses())
    indices = list(range(len(ssh_nodes)))
    try:
        mesh.bring_up(indices)
    except Exception:
        mesh.teardown(indices)
        c.teardown()
        raise
    yield mesh
    mesh.teardown(indices)
    c.teardown()


# Where spurd keeps a cluster job's per-node state outside its own state dir: the slice units
# (``spurk8s_<job>.slice``, with a ``.reset-owed`` marker beside each) and the kubeconfig directory.
_JOB_SLICE_GLOB = "/run/systemd/system/spurk8s_*"
_JOB_SLICE_CGROUP_GLOB = "/sys/fs/cgroup/spurk8s_*.slice"
_JOB_RUN_DIR = "/run/spur/k8s"


def _job_slice_leftovers(node) -> list[str]:
    """Slice units, reset-owed markers and slice cgroups of cluster jobs on *node*; empty on a
    tree that has none."""
    out = node.exec_allow_fail(f"ls -d {_JOB_SLICE_GLOB} {_JOB_SLICE_CGROUP_GLOB} 2>/dev/null")
    return [path for path in out.split() if "spurk8s_" in path]


def _holds_k0s_state(node) -> bool:
    """Whether *node* has k0s data or a k0s unit, so that a reset has something to do."""
    if node.exec_allow_fail("test -e /var/lib/k0s && echo yes || echo no").strip() == "yes":
        return True
    loaded = node.exec_allow_fail(
        "for u in k0scontroller k0sworker; do systemctl show $u -p LoadState --value 2>/dev/null; done"
    )
    return "loaded" in loaded.split()


def _spurd_unit_files(node) -> list[str]:
    """The k0s unit files spurd wrote on *node*. Spurd removes them itself at teardown, so a
    killed agent leaves them behind."""
    out = node.exec_allow_fail(
        "for u in k0scontroller k0sworker; do "
        'f=$(systemctl show $u -p FragmentPath --value 2>/dev/null); '
        'if [ -n "$f" ] && grep -q "(managed by spurd)" "$f" 2>/dev/null; then echo "$f"; fi; done'
    )
    return out.split()


def _reset_k0s_node(sudo: str, node) -> str | None:
    """Reset k0s on one node and clear what cluster jobs left beside it. Returns why it could not,
    leaving the node's data untouched: removing /var/lib/k0s under a failed reset can strand
    kubelet mounts that only a manual umount clears."""
    unit_files = _spurd_unit_files(node)
    node.exec_allow_fail(f"{sudo}systemctl stop k0scontroller k0sworker 2>/dev/null || true")
    slices = _job_slice_leftovers(node)
    if slices:
        node.exec_allow_fail(f"{sudo}systemctl stop 'spurk8s_*.slice' 2>/dev/null || true")

    if _holds_k0s_state(node):
        # `sudo` can drop /usr/local/bin from PATH, so the binary is resolved before it.
        k0s = '"$(command -v k0s || echo /usr/local/bin/k0s)"'
        node.exec_allow_fail(f"{sudo}{k0s} stop 2>/dev/null || true")
        code, out = node.exec_with_exit(f"{sudo}{k0s} reset 2>&1")
        if code != 0:
            return f"k0s reset exited {code}: {out.strip()[-400:]}"
        node.exec_allow_fail(f"{sudo}rm -rf /var/lib/k0s 2>/dev/null || true")
        if node.exec_allow_fail("test -e /var/lib/k0s && echo DIRTY || echo CLEAN").strip() != "CLEAN":
            return "k0s reset left /var/lib/k0s behind"

    node.exec_allow_fail(f"{sudo}rm -rf /etc/k0s /run/k0s {_JOB_RUN_DIR} 2>/dev/null || true")
    if unit_files:
        node.exec_allow_fail(f"{sudo}rm -f {' '.join(unit_files)} 2>/dev/null || true")
        node.exec_allow_fail(f"{sudo}systemctl daemon-reload 2>/dev/null || true")
    if slices:
        node.exec_allow_fail(f"{sudo}sh -c 'rm -rf {_JOB_SLICE_GLOB}' 2>/dev/null || true")
        node.exec_allow_fail(f"{sudo}systemctl daemon-reload 2>/dev/null || true")
        node.exec_allow_fail(f"{sudo}sh -c 'rmdir {_JOB_SLICE_CGROUP_GLOB} 2>/dev/null; true'")
        left = _job_slice_leftovers(node)
        if left:
            return f"cluster job slices remain: {left}"
    return None


def _reset_k0s_all_nodes(c, *, strict: bool = False):
    """Reset k0s on every node, independent of the controller, so every test starts clean.

    `spur k8s down --reset` only flags phase=Down and the controller stops k0s asynchronously, so
    killing the daemons right after cuts it off and the next test inherits k0s units and etcd data.
    A node whose reset failed keeps its data and is reported: with *strict* as an error after every
    node was tried, otherwise as a warning.
    """
    sudo = c._sudo_prefix()
    failures = {}
    for node in c.nodes:
        reason = _reset_k0s_node(sudo, node)
        if reason:
            failures[node.host] = reason
    if not failures:
        return
    detail = "; ".join(f"{host}: {reason}" for host, reason in failures.items())
    message = f"k0s was not reset, so the next test may inherit its state ({detail})"
    if strict:
        raise RuntimeError(message)
    logger.error(message)
    warnings.warn(message, RuntimeWarning, stacklevel=2)


def _deploy_wg_k0s(ssh_nodes, remote_bin_dir, *, control_plane_index: int = 0):
    """Deploy a rootful, WG-enabled, calico k0s cluster over the mesh.

    Returns a running SpurCluster (daemons up, k0s NOT yet `up`) with the mesh
    established. ``wg_enabled=true`` only tells spurd to *read* its mesh key/IP
    from ``spur0`` — it does not create the interface, so the mesh is stood up
    (``net init``/``join``) before the daemons start, else spurd reports no
    ``wg_pubkey`` and the reconcile runs meshless.

    The live :class:`WgMesh` is attached as ``c.wg_mesh`` so the fixture can tear
    it down; ``c.wg_mesh_indices`` records which nodes it covers.
    """
    c = SpurCluster(ssh_nodes, make_remote_dir(), remote_bin_dir)
    c.provision()
    c.root_agent_preflight()  # skips if no sudo
    _require_wireguard(c)

    # Start from a clean k0s slate: a prior test (or a crashed run) can leave k0s
    # services + an etcd datadir behind, which corrupts this cluster's membership.
    _reset_k0s_all_nodes(c)

    # Establish the mesh first (spur0 up on every node) so spurd reads its
    # wg_pubkey + mesh IP at startup and the reconcile has a real mesh to
    # converge. bring_up() idempotently pre-cleans any stale interface.
    indices = list(range(len(ssh_nodes)))
    mesh = WgMesh(ssh_nodes, c.node_names, remote_bin_dir, c._sudo_prefix(),
                  iface=WG_IFACE, wg_addresses=_wg_addresses())
    try:
        mesh.bring_up(indices)
    except Exception:
        mesh.teardown(indices)
        c.teardown()
        raise
    c.wg_mesh = mesh
    c.wg_mesh_indices = indices

    overrides = {
        "network": {"wg_enabled": True, "wg_cidr": MESH_CIDR},
        "cluster": {"enabled": True, "cni": "calico",
                    "control_plane_node": c.node_names[control_plane_index],
                    "pod_cidr": POD_CIDR, "service_cidr": SERVICE_CIDR},
    }
    try:
        c.start(config_overrides=overrides, agent_as_root=True)
    except Exception:
        mesh.teardown(indices)
        c.teardown()
        raise
    return c


def _teardown_wg_k0s(c):
    """Tear down a cluster from _deploy_wg_k0s: daemons first, then k0s, then mesh."""
    # Ask the controller to bring k0s down (best effort), but do NOT rely on the
    # async reset completing — force a direct per-node k0s reset below.
    try:
        c.k8s_down(reset=True)
        c.wait_k8s_phase("down", timeout=120)
    except Exception:
        logger.warning("k8s_down failed; forcing per-node k0s reset", exc_info=True)
    # Kill spurctld/spurd BEFORE the manual k0s reset: k8s_down(reset=True) kicks
    # off an async reconcile that stops the k0s components itself, so if the
    # daemons are still alive while _reset_k0s_all_nodes runs its `k0s reset`/
    # `rm -rf`, that reconcile races the manual cleanup. Tearing the daemons down
    # first leaves nothing contending with it.
    c.teardown()
    _reset_k0s_all_nodes(c)
    mesh = getattr(c, "wg_mesh", None)
    if mesh is not None:
        mesh.teardown(getattr(c, "wg_mesh_indices", []))


@pytest.fixture
def wg_k0s_cluster(ssh_nodes, remote_bin_dir):
    """Rootful k0s-over-WireGuard cluster (calico, wg_enabled). Needs >= 3 nodes
    for an etcd quorum path and rootful sudo. Tears k0s + mesh down on exit."""
    if len(ssh_nodes) < 3:
        pytest.skip(f"k0s-over-mesh needs >= 3 nodes for quorum (got {len(ssh_nodes)})")
    c = _deploy_wg_k0s(ssh_nodes, remote_bin_dir)
    yield c
    _teardown_wg_k0s(c)


@pytest.fixture
def wg_login_cluster(ssh_nodes, remote_bin_dir):
    """k0s-over-mesh cluster wired for the login-node reachability scenario:

      node0 = spur controller (spurctld + spurd, mesh head, NOT in k0s scope)
      node1 = k8s control-plane (spurd, k0s control plane)
      node2 = login node (spurd, meshed, NOT in k0s scope)

    All three are meshed; only node1 is in the k0s scope. Same running
    :class:`SpurCluster` as ``wg_k0s_cluster``, just with the control plane pinned
    to node1.
    """
    if len(ssh_nodes) < 3:
        pytest.skip(f"login-node topology needs 3 nodes (got {len(ssh_nodes)})")
    c = _deploy_wg_k0s(ssh_nodes, remote_bin_dir, control_plane_index=1)
    yield c
    _teardown_wg_k0s(c)
