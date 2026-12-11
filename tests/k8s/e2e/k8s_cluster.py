# Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
# SPDX-License-Identifier: Apache-2.0

"""Kubernetes cluster management for Spur E2E tests."""

from __future__ import annotations

import base64
import logging
import os
import shlex
import time
from dataclasses import dataclass
from pathlib import Path
from typing import Callable

import yaml
from kubernetes import client, config
from kubernetes.client.rest import ApiException
from kubernetes.stream import stream
from kubernetes.utils import create_from_dict

logger = logging.getLogger(__name__)

# Deploy the same manifests users apply, so e2e exercises them as shipped.
# ci.yml packs examples/k8s beside tests/, so this also resolves in e2e-assets.
_MANIFESTS_DIR = Path(__file__).resolve().parents[3] / "examples" / "k8s"
_DEFAULT_IMAGE = "ghcr.io/rocm/spur:ci"
_WORKLOAD_KINDS = frozenset({"StatefulSet", "Deployment"})

SPUR_JOB_GROUP = "spur.amd.com"
SPUR_JOB_VERSION = "v1alpha1"
SPUR_JOB_PLURAL = "spurjobs"
CRD_NAME = f"{SPUR_JOB_PLURAL}.{SPUR_JOB_GROUP}"
DEFAULT_TIMEOUT = 60
WAIT_INTERVAL = 2
HA_TIMEOUT = 90
# The operator registers the nodes only after it reaches a ready controller;
# measured at about three minutes after the controller Pods are ready.
NODE_REGISTER_TIMEOUT = 300
CLUSTER_SCOPED_KINDS = frozenset({"ClusterRole", "ClusterRoleBinding"})
ADMIN_POD = "spur-admin"
RAFT_SEED_JWT_KEY = "e2e-raft-membership-key"


def wait_until(
    check_fn: Callable[[], bool],
    timeout: int,
    msg: str,
    interval: int = WAIT_INTERVAL,
) -> None:
    """Poll until check_fn returns True or timeout expires."""
    deadline = time.time() + timeout
    while time.time() < deadline:
        if check_fn():
            return
        time.sleep(interval)
    raise TimeoutError(f"timed out after {timeout}s: {msg}")


def spur_namespace() -> str:
    if ns := os.environ.get("SPUR_TEST_NS"):
        return ns
    if run_id := os.environ.get("GITHUB_RUN_ID"):
        return f"spur-test-{run_id}"
    return f"spur-ci-{os.getpid()}-{int(time.time())}"


def cross_namespace_name(primary_namespace: str) -> str:
    return f"{primary_namespace}-user1"


def _load_kube_config() -> None:
    try:
        config.load_kube_config()
    except config.ConfigException:
        config.load_incluster_config()


def verify_kube_access() -> None:
    """Fail fast with a clear message when the cluster API is unreachable."""
    import pytest

    try:
        _load_kube_config()
    except config.ConfigException as exc:
        pytest.exit(
            f"kubeconfig not available — cannot run K8s E2E tests: {exc}",
            returncode=1,
        )
    try:
        client.CoreV1Api().list_namespace(limit=1)
    except ApiException as exc:
        pytest.exit(
            f"Kubernetes API unreachable — cannot run K8s E2E tests: {exc}",
            returncode=1,
        )


def _is_not_found(exc: ApiException) -> bool:
    return exc.status == 404


def _is_already_exists(exc: ApiException) -> bool:
    return exc.status == 409


def _is_conflict(exc: ApiException) -> bool:
    return exc.status == 409


def patch_namespace_in_value(value: dict, namespace: str) -> dict:
    if namespace == "spur":
        return value
    import json
    import re

    json_str = json.dumps(value)
    patched = re.sub(
        r'"namespace"\s*:\s*"spur"',
        f'"namespace": "{namespace}"',
        json_str,
    ).replace(
        ".spur.svc.cluster.local",
        f".{namespace}.svc.cluster.local",
    )
    return json.loads(patched)


def _override_workload(value: dict, image: str, replicas: int | None) -> None:
    if value.get("kind") not in _WORKLOAD_KINDS:
        return
    spec = value["spec"]
    if replicas is not None:
        spec["replicas"] = replicas
    pod_spec = spec["template"]["spec"]
    for container in pod_spec.get("initContainers", []) + pod_spec["containers"]:
        container["image"] = image
        # Test images are usually side-loaded into containerd. A :latest or
        # untagged one would default to Always and ignore the local copy.
        container["imagePullPolicy"] = "IfNotPresent"


@dataclass
class FixtureConfig:
    replicas: int
    image: str
    config_toml: str
    # Must equal [auth] jwt_key in config_toml. The operator gets it too, or it
    # rejects the credential the controller then presents to it.
    jwt_key: str | None = None

    @classmethod
    def single_node(cls) -> FixtureConfig:
        image = os.environ.get("SPUR_CI_IMAGE", _DEFAULT_IMAGE)
        return cls(
            replicas=1,
            image=image,
            config_toml="""
cluster_name = "k8s-ci"

[scheduler]
interval_secs = 1
plugin = "backfill"

[[partitions]]
name = "default"
state = "UP"
default = true
nodes = "ALL"
max_time = "1h"
default_time = "10m"
""".strip(),
        )

    @classmethod
    def raft_seed(cls) -> FixtureConfig:
        """One controller that names only itself, so that a later replica is a
        node past the seed list and has to be added at runtime. It has a JWT key
        because the raft membership commands need a verified credential."""
        image = os.environ.get("SPUR_CI_IMAGE", _DEFAULT_IMAGE)
        return cls(
            replicas=1,
            image=image,
            jwt_key=RAFT_SEED_JWT_KEY,
            config_toml=f"""
cluster_name = "k8s-ci-raft-seed"

[auth]
jwt_key = "{RAFT_SEED_JWT_KEY}"

[controller]
peers = [
  "spurctld-0.spurctld.spur.svc.cluster.local:6821",
]

[scheduler]
interval_secs = 1
plugin = "backfill"

[[partitions]]
name = "default"
state = "UP"
default = true
nodes = "ALL"
max_time = "1h"
default_time = "10m"
""".strip(),
        )

    @classmethod
    def raft_ha(cls) -> FixtureConfig:
        image = os.environ.get("SPUR_CI_IMAGE", _DEFAULT_IMAGE)
        return cls(
            replicas=3,
            image=image,
            config_toml="""
cluster_name = "k8s-ci-raft"

[controller]
peers = [
  "spurctld-0.spurctld.spur.svc.cluster.local:6821",
  "spurctld-1.spurctld.spur.svc.cluster.local:6821",
  "spurctld-2.spurctld.spur.svc.cluster.local:6821",
]

[scheduler]
interval_secs = 1
plugin = "backfill"

[[partitions]]
name = "default"
state = "UP"
default = true
nodes = "ALL"
max_time = "1h"
default_time = "10m"
""".strip(),
        )


class SuiteContext:
    def __init__(self, namespace: str):
        self.namespace = namespace
        self.core_v1 = client.CoreV1Api()
        self.ext_v1 = client.ApiextensionsV1Api()

    @classmethod
    def setup(cls) -> SuiteContext:
        verify_kube_access()
        namespace = spur_namespace()
        ctx = cls(namespace)
        ctx.apply_namespace()
        ctx.apply_crd()
        return ctx

    def teardown(self) -> None:
        # Delete the cross-ns namespace first while the operator in the primary
        # namespace is still running, so SpurJob finalizers can be cleared.
        delete_namespace(cross_namespace_name(self.namespace), wait=True)

        try:
            self.core_v1.delete_namespace(self.namespace)
        except ApiException as exc:
            if not _is_not_found(exc):
                raise

        try:
            self.ext_v1.delete_custom_resource_definition(CRD_NAME)
        except ApiException as exc:
            if not _is_not_found(exc):
                raise

        logger.info("suite teardown complete for namespace %s", self.namespace)

    def apply_namespace(self) -> None:
        body = client.V1Namespace(
            metadata=client.V1ObjectMeta(
                name=self.namespace,
                labels={"app.kubernetes.io/part-of": "spur"},
            )
        )
        try:
            self.core_v1.create_namespace(body)
        except ApiException as exc:
            if not _is_already_exists(exc):
                raise
        logger.info("namespace ensured: %s", self.namespace)

    def apply_crd(self) -> None:
        crd_path = _MANIFESTS_DIR / "spurjob-crd.yaml"
        with crd_path.open() as f:
            crd_body = yaml.safe_load(f)
        try:
            self.ext_v1.create_custom_resource_definition(crd_body)
        except ApiException as exc:
            if not _is_already_exists(exc):
                raise
            self._replace_crd(crd_body)
        logger.info("SpurJob CRD applied")

    def _replace_crd(self, crd_body: dict) -> None:
        # A replace needs the live resourceVersion, which can move between the
        # read and the write, so try once more on a conflict.
        for attempt in range(2):
            live = self.ext_v1.read_custom_resource_definition(CRD_NAME)
            if live.metadata.deletion_timestamp is not None:
                # The previous session's teardown is still removing the CRD. A
                # replace would land on an object that vanishes mid-run.
                self._wait_crd_gone()
                self.ext_v1.create_custom_resource_definition(crd_body)
                return
            crd_body["metadata"]["resourceVersion"] = live.metadata.resource_version
            try:
                self.ext_v1.replace_custom_resource_definition(CRD_NAME, crd_body)
                return
            except ApiException as exc:
                if not _is_conflict(exc) or attempt == 1:
                    raise

    def _wait_crd_gone(self) -> None:
        def gone() -> bool:
            try:
                self.ext_v1.read_custom_resource_definition(CRD_NAME)
                return False
            except ApiException as exc:
                return _is_not_found(exc)

        wait_until(gone, DEFAULT_TIMEOUT * 2, "CRD still terminating")


class ClusterFixture:
    def __init__(self, suite: SuiteContext, cfg: FixtureConfig):
        _load_kube_config()
        self.suite = suite
        self.namespace = suite.namespace
        self.config = cfg
        self.core_v1 = client.CoreV1Api()
        self.apps_v1 = client.AppsV1Api()
        self.custom_api = client.CustomObjectsApi()

    @classmethod
    def deploy(cls, suite: SuiteContext, cfg: FixtureConfig) -> ClusterFixture:
        fixture = cls(suite, cfg)
        fixture.teardown_workloads()
        fixture.apply_rbac()
        fixture.apply_config()
        fixture.apply_controller()
        fixture.apply_operator()
        fixture.wait_ready()
        return fixture

    def apply_config(self) -> None:
        config_toml = self.config.config_toml.replace(
            ".spur.svc.cluster.local",
            f".{self.namespace}.svc.cluster.local",
        )
        body = client.V1Secret(
            metadata=client.V1ObjectMeta(
                name="spur-config",
                namespace=self.namespace,
            ),
            string_data={"spur.conf": config_toml},
        )
        try:
            self.core_v1.create_namespaced_secret(self.namespace, body)
        except ApiException as exc:
            if not _is_already_exists(exc):
                raise
            self.core_v1.replace_namespaced_secret("spur-config", self.namespace, body)
        logger.info("Secret spur-config applied")

    def _force_delete_pods(self, label_selector: str) -> None:
        pods = self.core_v1.list_namespaced_pod(
            self.namespace, label_selector=label_selector
        )
        for pod in pods.items:
            name = pod.metadata.name
            try:
                self.core_v1.delete_namespaced_pod(
                    name,
                    self.namespace,
                    grace_period_seconds=0,
                    propagation_policy="Background",
                )
            except ApiException as exc:
                if not _is_not_found(exc):
                    raise

    def _wait_pods_gone(
        self,
        label_selector: str,
        timeout: int = 60,
        *,
        raise_on_timeout: bool = True,
    ) -> None:
        try:
            wait_until(
                lambda: not self.core_v1.list_namespaced_pod(
                    self.namespace, label_selector=label_selector
                ).items,
                timeout,
                f"pods still present for selector {label_selector!r}",
            )
        except TimeoutError:
            if raise_on_timeout:
                raise
            remaining = self.core_v1.list_namespaced_pod(
                self.namespace, label_selector=label_selector
            ).items
            logger.warning(
                "timed out waiting for pods to terminate (selector=%r, remaining=%s)",
                label_selector,
                [p.metadata.name for p in remaining],
            )

    def _delete_resource(self, kind: str, name: str) -> None:
        delete_kwargs = {
            "grace_period_seconds": 0,
            "propagation_policy": "Background",
        }
        try:
            if kind == "Service":
                self.core_v1.delete_namespaced_service(name, self.namespace)
            elif kind == "StatefulSet":
                self.apps_v1.delete_namespaced_stateful_set(
                    name, self.namespace, **delete_kwargs
                )
            elif kind == "Deployment":
                self.apps_v1.delete_namespaced_deployment(
                    name, self.namespace, **delete_kwargs
                )
        except ApiException as exc:
            if not _is_not_found(exc):
                raise

    def _apply_yaml_docs(self, yaml_path: Path, replicas: int | None) -> None:
        api_client = client.ApiClient()
        for value in yaml.safe_load_all(yaml_path.read_text()):
            if not value:
                continue
            value = patch_namespace_in_value(value, self.namespace)
            value.setdefault("metadata", {})["namespace"] = self.namespace
            _override_workload(value, self.config.image, replicas)
            if self.config.jwt_key and value.get("kind") == "Deployment":
                container = value["spec"]["template"]["spec"]["containers"][0]
                container.setdefault("env", []).append(
                    {"name": "SPUR_JWT_KEY", "value": self.config.jwt_key}
                )
            kind = value.get("kind", "")
            name = value["metadata"]["name"]
            self._delete_resource(kind, name)
            create_from_dict(api_client, value, namespace=self.namespace)

    def apply_rbac(self) -> None:
        api_client = client.ApiClient()
        rbac_api = client.RbacAuthorizationV1Api()
        for value in yaml.safe_load_all((_MANIFESTS_DIR / "rbac.yaml").read_text()):
            if not value:
                continue
            value = patch_namespace_in_value(value, self.namespace)
            kind = value.get("kind", "")
            name = value["metadata"]["name"]
            if kind not in CLUSTER_SCOPED_KINDS:
                value.setdefault("metadata", {})["namespace"] = self.namespace
            try:
                if kind == "ClusterRole":
                    rbac_api.delete_cluster_role(name)
                elif kind == "ClusterRoleBinding":
                    rbac_api.delete_cluster_role_binding(name)
                elif kind == "ServiceAccount":
                    self.core_v1.delete_namespaced_service_account(name, self.namespace)
            except ApiException as exc:
                if not _is_not_found(exc):
                    raise
            if kind in CLUSTER_SCOPED_KINDS:
                create_from_dict(api_client, value)
            else:
                create_from_dict(api_client, value, namespace=self.namespace)
        logger.info("RBAC applied for namespace %s", self.namespace)

    def apply_controller(self) -> None:
        self._apply_yaml_docs(_MANIFESTS_DIR / "spurctld.yaml", self.config.replicas)
        logger.info(
            "controller StatefulSet applied (replicas=%s, image=%s)",
            self.config.replicas,
            self.config.image,
        )

    def apply_operator(self) -> None:
        self._apply_yaml_docs(_MANIFESTS_DIR / "operator.yaml", None)
        logger.info("operator Deployment applied (image=%s)", self.config.image)

    def wait_ready(self, timeout: int = 120) -> None:
        wait_until(
            lambda: self._operator_available(),
            timeout,
            "operator deployment not ready",
            interval=3,
        )

        expected = self.config.replicas
        wait_until(
            lambda: self._ready_controller_count() >= expected,
            timeout,
            f"expected {expected} ready controller pod(s)",
            interval=3,
        )
        logger.info("controller pod(s) ready: %s", self._ready_controller_count())

        wait_until(
            lambda: self._registered_node_count() >= 1,
            NODE_REGISTER_TIMEOUT,
            "no node registered with the controller",
            interval=5,
        )
        logger.info("node(s) registered: %s", self._registered_node_count())

    def _operator_available(self) -> bool:
        try:
            dep = self.apps_v1.read_namespaced_deployment(
                "spur-k8s-operator", self.namespace
            )
            return (dep.status.available_replicas or 0) >= 1
        except ApiException:
            return False

    def _ready_controller_count(self) -> int:
        return count_ready_pods(self.namespace, "app=spurctld")

    def _registered_node_count(self) -> int:
        """Nodes the controller lists; a follower answers this from local state."""
        try:
            out = exec_in_pod(self.namespace, "spurctld-0", ["spur", "nodes", "-N", "-h"])
        except ApiException:
            return 0
        return sum(1 for line in out.splitlines() if line.strip())

    def teardown_workloads(self) -> None:
        self._force_delete_pods("app=spurctld")
        self._force_delete_pods(f"app={ADMIN_POD}")
        self._force_delete_pods("app=spur-k8s-operator")

        for delete_fn in [
            lambda: self.apps_v1.delete_namespaced_deployment(
                "spur-k8s-operator",
                self.namespace,
                grace_period_seconds=0,
                propagation_policy="Background",
            ),
            lambda: self.apps_v1.delete_namespaced_stateful_set(
                "spurctld",
                self.namespace,
                grace_period_seconds=0,
                propagation_policy="Background",
            ),
            lambda: self.core_v1.delete_namespaced_service("spurctld", self.namespace),
            lambda: self.core_v1.delete_namespaced_service(
                "spurctld-client", self.namespace
            ),
            lambda: self.core_v1.delete_namespaced_service(
                "spur-k8s-operator", self.namespace
            ),
            lambda: self.core_v1.delete_namespaced_secret("spur-config", self.namespace),
        ]:
            try:
                delete_fn()
            except ApiException as exc:
                if not _is_not_found(exc):
                    raise

        for i in range(3):
            try:
                self.core_v1.delete_namespaced_persistent_volume_claim(
                    f"spool-spurctld-{i}", self.namespace
                )
            except ApiException as exc:
                if not _is_not_found(exc):
                    raise

        self._wait_pods_gone("app=spurctld")
        self._wait_pods_gone("app=spur-k8s-operator")
        self._wait_pods_gone(f"app={ADMIN_POD}")
        logger.info("workload teardown complete")

    def cleanup_test_workloads(self) -> None:
        """Remove SpurJobs and their pods between tests; keep controller/operator."""
        try:
            jobs = self.custom_api.list_namespaced_custom_object(
                group=SPUR_JOB_GROUP,
                version=SPUR_JOB_VERSION,
                namespace=self.namespace,
                plural=SPUR_JOB_PLURAL,
            )
        except ApiException:
            jobs = {"items": []}

        for item in jobs.get("items", []):
            name = item.get("metadata", {}).get("name")
            if name:
                self.delete_spurjob(name)

        self._force_delete_pods("spur.amd.com/job-name")
        self._wait_pods_gone(
            "spur.amd.com/job-name", timeout=30, raise_on_timeout=False
        )

    def ensure_controllers_ready(self, timeout: int = 90) -> None:
        expected = self.config.replicas
        wait_until(
            lambda: self._ready_controller_count() >= expected,
            timeout,
            f"expected {expected} ready controller pod(s)",
        )
        wait_until(
            lambda: self._operator_available(),
            timeout,
            "operator deployment not ready",
        )

    def create_spurjob(self, body: dict) -> dict:
        return self.custom_api.create_namespaced_custom_object(
            group=SPUR_JOB_GROUP,
            version=SPUR_JOB_VERSION,
            namespace=self.namespace,
            plural=SPUR_JOB_PLURAL,
            body=body,
        )

    def get_spurjob(self, name: str, namespace: str | None = None) -> dict:
        ns = namespace or self.namespace
        return self.custom_api.get_namespaced_custom_object(
            group=SPUR_JOB_GROUP,
            version=SPUR_JOB_VERSION,
            namespace=ns,
            plural=SPUR_JOB_PLURAL,
            name=name,
        )

    def delete_spurjob(self, name: str, namespace: str | None = None) -> None:
        ns = namespace or self.namespace
        try:
            self.custom_api.delete_namespaced_custom_object(
                group=SPUR_JOB_GROUP,
                version=SPUR_JOB_VERSION,
                namespace=ns,
                plural=SPUR_JOB_PLURAL,
                name=name,
            )
        except ApiException as exc:
            if not _is_not_found(exc):
                raise


def base_spec(name: str, command: list[str], num_nodes: int = 1) -> dict:
    return {
        "name": name,
        "image": "mirror.gcr.io/library/busybox:latest",
        "gpus": {},
        "numNodes": num_nodes,
        "tasksPerNode": 1,
        "cpusPerTask": 1,
        "memoryPerNode": "100Mi",
        "command": command,
        "args": [],
        "env": {},
        "secretEnv": {},
        "volumes": [],
        "hostNetwork": False,
        "privileged": False,
        "hostIpc": False,
        "extraResources": {},
        "tolerations": [],
        "nodeSelector": {},
        "dependencies": [],
    }


def spurjob_body(name: str, spec: dict) -> dict:
    return {
        "apiVersion": f"{SPUR_JOB_GROUP}/{SPUR_JOB_VERSION}",
        "kind": "SpurJob",
        "metadata": {"name": name},
        "spec": spec,
    }


def simple_spurjob(name: str, command: list[str]) -> dict:
    return spurjob_body(name, base_spec(name, command, 1))


def spurjob_with_env(name: str, command: list[str], env: dict[str, str]) -> dict:
    spec = base_spec(name, command, 1)
    spec["env"] = env
    return spurjob_body(name, spec)


def multinode_spurjob(name: str, command: list[str], num_nodes: int) -> dict:
    return spurjob_body(name, base_spec(name, command, num_nodes))


def wait_spurjob_state(
    fixture: ClusterFixture,
    name: str,
    target: str,
    timeout: int = DEFAULT_TIMEOUT,
    namespace: str | None = None,
) -> dict:
    ns = namespace or fixture.namespace
    terminal = {"Completed", "Failed", "Cancelled", "Timeout", "NodeFail"}
    result: dict = {}

    def check() -> bool:
        nonlocal result
        job = fixture.get_spurjob(name, namespace=ns)
        state = (job.get("status") or {}).get("state", "")
        if state == target:
            result = job
            return True
        if state in terminal and state != target:
            raise RuntimeError(
                f"SpurJob {name} reached terminal state '{state}', wanted '{target}'"
            )
        return False

    wait_until(check, timeout, f"SpurJob {name} did not reach state '{target}'")
    return result


def read_spurjob_pod_logs(
    fixture: ClusterFixture,
    name: str,
    namespace: str | None = None,
) -> str:
    ns = namespace or fixture.namespace
    pods = fixture.core_v1.list_namespaced_pod(
        ns, label_selector=f"spur.amd.com/job-name={name}"
    )
    if not pods.items:
        raise AssertionError(f"no pods found for SpurJob {name} in namespace {ns}")
    pod_name = pods.items[0].metadata.name
    return fixture.core_v1.read_namespaced_pod_log(pod_name, ns)


def assert_leader_elected(namespace: str, replica_count: int = 3) -> None:
    def check() -> bool:
        for i in range(replica_count):
            vote = read_file_from_pod(
                namespace, f"spurctld-{i}", "/var/spool/spur/raft/vote.json"
            )
            if '"committed":true' in vote.replace(" ", ""):
                return True
        return False

    assert_eventually(HA_TIMEOUT, WAIT_INTERVAL, "no committed leader vote", check)


def wait_spurjob_pods_exist(
    fixture: ClusterFixture,
    name: str,
    timeout: int = DEFAULT_TIMEOUT,
) -> None:
    """Wait until the operator has created at least one pod for the SpurJob."""
    wait_until(
        lambda: bool(
            fixture.core_v1.list_namespaced_pod(
                fixture.namespace,
                label_selector=f"spur.amd.com/job-name={name}",
            ).items
        ),
        timeout,
        f"no pods created for SpurJob {name}",
    )


def ensure_namespace(name: str) -> None:
    _load_kube_config()
    core = client.CoreV1Api()
    body = client.V1Namespace(metadata=client.V1ObjectMeta(name=name))
    try:
        core.create_namespace(body)
    except ApiException as exc:
        if not _is_already_exists(exc):
            raise


def delete_namespace(name: str, *, wait: bool = False, timeout: int = 120) -> None:
    _load_kube_config()
    core = client.CoreV1Api()
    try:
        core.delete_namespace(name)
    except ApiException as exc:
        if not _is_not_found(exc):
            raise

    if not wait:
        return

    def gone() -> bool:
        try:
            core.read_namespace(name)
            return False
        except ApiException as exc:
            return _is_not_found(exc)

    try:
        wait_until(gone, timeout, f"namespace {name} not deleted")
    except TimeoutError:
        logger.warning("timed out waiting for namespace %s to be deleted", name)


def exec_in_pod(namespace: str, pod_name: str, command: list[str]) -> str:
    _load_kube_config()
    core = client.CoreV1Api()
    resp = stream(
        core.connect_get_namespaced_pod_exec,
        pod_name,
        namespace,
        command=command,
        stderr=False,
        stdin=False,
        stdout=True,
        tty=False,
    )
    return resp


def read_file_from_pod(namespace: str, pod_name: str, path: str) -> str:
    # kubernetes.stream rewrites JSON-looking exec stdout into Python dict syntax,
    # so read the raw bytes via base64 instead of cat.
    quoted = shlex.quote(path)
    encoded = exec_in_pod(
        namespace,
        pod_name,
        ["sh", "-c", f"base64 {quoted} | tr -d '\\n'"],
    )
    return base64.b64decode(encoded.strip()).decode()


def delete_pod(namespace: str, name: str) -> None:
    _load_kube_config()
    core = client.CoreV1Api()
    core.delete_namespaced_pod(
        name,
        namespace,
        grace_period_seconds=0,
        propagation_policy="Background",
    )


def wait_pod_ready(namespace: str, pod_name: str, timeout: int = 120) -> None:
    _load_kube_config()
    core = client.CoreV1Api()

    def ready() -> bool:
        try:
            pod = core.read_namespaced_pod(pod_name, namespace)
        except ApiException as exc:
            if _is_not_found(exc):
                return False
            raise
        return any(
            c.type == "Ready" and c.status == "True"
            for c in (pod.status.conditions or [])
        )

    wait_until(ready, timeout, f"pod {pod_name} not ready")


def count_ready_pods(namespace: str, label_selector: str) -> int:
    _load_kube_config()
    core = client.CoreV1Api()
    pods = core.list_namespaced_pod(namespace, label_selector=label_selector)
    return sum(
        1
        for pod in pods.items
        if any(
            c.type == "Ready" and c.status == "True"
            for c in (pod.status.conditions or [])
        )
    )


def assert_eventually(
    timeout: int,
    interval: int,
    msg: str,
    check_fn: Callable[[], bool],
) -> None:
    try:
        wait_until(check_fn, timeout, msg, interval=interval)
    except TimeoutError as exc:
        raise AssertionError(str(exc)) from exc


def pod_state(namespace: str, pod_name: str) -> tuple[str, bool, int]:
    """Phase, readiness and restart count of one pod; ("Missing", False, 0) if absent."""
    _load_kube_config()
    core = client.CoreV1Api()
    try:
        pod = core.read_namespaced_pod(pod_name, namespace)
    except ApiException as exc:
        if _is_not_found(exc):
            return "Missing", False, 0
        raise
    ready = any(
        c.type == "Ready" and c.status == "True"
        for c in (pod.status.conditions or [])
    )
    restarts = sum(c.restart_count for c in (pod.status.container_statuses or []))
    return pod.status.phase or "", ready, restarts


def service_endpoint_pods(namespace: str, service: str) -> set[str]:
    """Names of the pods a Service currently routes to."""
    _load_kube_config()
    core = client.CoreV1Api()
    try:
        endpoints = core.read_namespaced_endpoints(service, namespace)
    except ApiException as exc:
        if _is_not_found(exc):
            return set()
        raise
    return {
        addr.target_ref.name
        for subset in (endpoints.subsets or [])
        for addr in (subset.addresses or [])
        if addr.target_ref is not None
    }


def scale_controllers(namespace: str, replicas: int) -> None:
    _load_kube_config()
    client.AppsV1Api().patch_namespaced_stateful_set_scale(
        "spurctld", namespace, {"spec": {"replicas": replicas}}
    )


def set_controller_ordinals(namespace: str, start: int, replicas: int) -> None:
    """Keep only the controller Pods with ordinals start..start+replicas-1."""
    _load_kube_config()
    client.AppsV1Api().patch_namespaced_stateful_set(
        "spurctld",
        namespace,
        {"spec": {"ordinals": {"start": start}, "replicas": replicas}},
    )


def delete_pvc(namespace: str, name: str) -> None:
    _load_kube_config()
    try:
        client.CoreV1Api().delete_namespaced_persistent_volume_claim(name, namespace)
    except ApiException as exc:
        if not _is_not_found(exc):
            raise


def start_admin_pod(namespace: str, image: str) -> None:
    """A long-lived pod that runs the CLI as root.

    The controller image runs as an unprivileged user, and the raft membership
    commands need an operator: root, or a member of sudo/wheel. The controller
    resolves the caller by name on its own host, where root always exists.
    """
    _load_kube_config()
    core = client.CoreV1Api()
    body = client.V1Pod(
        metadata=client.V1ObjectMeta(
            name=ADMIN_POD, namespace=namespace, labels={"app": ADMIN_POD}
        ),
        spec=client.V1PodSpec(
            restart_policy="Never",
            security_context=client.V1PodSecurityContext(run_as_user=0),
            containers=[
                client.V1Container(
                    name="cli",
                    image=image,
                    image_pull_policy="IfNotPresent",
                    command=["sleep", "infinity"],
                )
            ],
        ),
    )
    try:
        core.create_namespaced_pod(namespace, body)
    except ApiException as exc:
        if not _is_already_exists(exc):
            raise
    wait_until(
        lambda: pod_state(namespace, ADMIN_POD)[0] == "Running",
        DEFAULT_TIMEOUT * 2,
        f"admin pod {ADMIN_POD} not running",
    )


def give_admin_pod_a_root_token(namespace: str, controller_pod: str) -> None:
    """Mint a JWT for root on a controller, which holds the signing key, and
    store it as the admin pod's ~/.spur/token. Without a credential the raft
    membership commands are refused."""
    out = exec_in_pod(
        namespace,
        controller_pod,
        ["spur", "token", "user", "--user=root", "--config=/etc/spur/spur.conf"],
    )
    token = out.strip().split("\n")[0]
    assert token.count(".") == 2, f"unexpected token output: {out}"
    exec_in_pod(
        namespace,
        ADMIN_POD,
        [
            "sh",
            "-c",
            f"umask 077 && mkdir -p ~/.spur && printf %s {shlex.quote(token)} > ~/.spur/token",
        ],
    )


def spur_admin(namespace: str, controller_pod: str, args: list[str]) -> str:
    """Run `spur admin ...` from the admin pod against one controller pod."""
    controller = f"http://{controller_pod}.spurctld.{namespace}.svc.cluster.local:6817"
    return exec_in_pod(
        namespace,
        ADMIN_POD,
        ["spur", "admin", "--controller", controller, *args],
    )
