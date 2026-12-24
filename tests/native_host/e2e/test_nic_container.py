# Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
# SPDX-License-Identifier: Apache-2.0

"""E2E tests for AI NIC injection into container jobs and steps.

The NICs come from static CDI specs over stand-in char devices (``fake_cdi``),
so the tests run on nodes without NIC hardware. A container gets a fresh
``/dev``: its allocated NIC must be openable in it, every other NIC must not,
and its NIC env must name only what it holds, whatever ``--container-env`` says.
"""

import re
import shlex
from pathlib import Path

import pytest

from cluster import parse_job_id, wait_job
from fake_cdi import NICS, start_with_fake_devices

NIC_ENV = ["NCCL_IB_HCA", "PCIDEVICE_AMD_COM_NIC", "SPUR_JOB_NICS"]
OVERRIDES = [
    "--container-env=NCCL_IB_HCA==ionic_9",
    "--container-env=PCIDEVICE_AMD_COM_NIC=0000:99:00.0",
    "--container-env=SPUR_JOB_NICS=9",
]


def _report(prefix: str = "") -> str:
    return "".join(
        f'echo "{prefix}{var}=${{{var}-unset}}"; ' for var in NIC_ENV
    ) + "".join(
        f'if [ ! -e {path} ]; then echo "{prefix}{path}=MISSING"; '
        f'elif {{ : < {path}; }} 2>/dev/null; then echo "{prefix}{path}=OPEN"; '
        f'else echo "{prefix}{path}=DENIED"; fi; '
        for path, _, _ in NICS
    )


_REPORT = _report() + "echo PROBE_DONE"


def _build_image(tmp_path: Path, cluster) -> str:
    remote_path = f"{cluster.remote_dir}/nic-container.sqsh"
    rootfs = tmp_path / "rootfs"
    local_img = tmp_path / "nic-container.sqsh"
    cluster.build_test_rootfs(
        rootfs,
        extra=f"mksquashfs \"$R\" '{local_img}' -noappend -quiet >/dev/null 2>&1",
    )
    for node in cluster.nodes:
        node.upload(str(local_img), remote_path)
    return remote_path


@pytest.fixture
def nic_container_cluster(unstarted_cluster, tmp_path):
    cluster = unstarted_cluster
    cluster.container_preflight()
    start_with_fake_devices(cluster)
    cluster.nic_container_image = _build_image(tmp_path, cluster)
    return cluster


def _parse(out: str) -> dict:
    assert "PROBE_DONE" in out, out
    return dict(re.findall(r"^(\S+?)=(\S*)$", out, re.MULTILINE))


def _srun(cluster, gres: str | None, extra: list[str] | None = None) -> dict:
    args = ["-N", "1", "-w", cluster.node_names[0], "-t", "0:02",
            f"--container-image={cluster.nic_container_image}"]
    if gres:
        args.append(f"--gres={gres}")
    code, out = cluster.srun_with_exit(args + (extra or []) + ["bash", "-c", _REPORT])
    assert code == 0, f"container srun failed (exit {code}):\n{out}"
    return _parse(out)


def _sbatch(cluster, name: str, gres: str, extra: list[str]) -> dict:
    script = cluster.write_file(f"{name}.sh", "#!/bin/bash\n" + _REPORT + "\n")
    out_path = f"{cluster.remote_dir}/{name}.out"
    job_id = parse_job_id(cluster.sbatch(
        ["-J", name, "-N", "1", "-w", cluster.node_names[0], "-o", out_path,
         f"--gres={gres}", f"--container-image={cluster.nic_container_image}"]
        + extra + [script]
    ))
    assert job_id is not None, f"sbatch {name} failed"
    wait_job(cluster, job_id, timeout=180)
    out = cluster.wait_output(out_path, "PROBE_DONE")
    assert "PROBE_DONE" in out, f"{cluster.debug_job(job_id)}\noutput:\n{out}"
    return _parse(out)


def _steps_in_allocation(cluster, name: str, job_gres: str, steps: dict) -> dict:
    """Run container steps inside a non-container batch job; their reports by name."""
    body = "#!/bin/bash\n"
    for prefix, step_args in steps.items():
        args = ["srun", "-N", "1", "-n", "1",
                f"--container-image={cluster.nic_container_image}"]
        args += step_args + OVERRIDES + ["bash", "-c", _report(f"{prefix}:")]
        body += " ".join(shlex.quote(a) for a in args) + "\n"
    script = cluster.write_file(f"{name}.sh", body + "echo PROBE_DONE\n")
    out_path = f"{cluster.remote_dir}/{name}.out"
    job_id = parse_job_id(cluster.sbatch(
        ["-J", name, "-N", "1", "-w", cluster.node_names[0], "-o", out_path,
         f"--gres={job_gres}", script]
    ))
    assert job_id is not None, f"sbatch {name} failed"
    wait_job(cluster, job_id, timeout=180)
    out = cluster.wait_output(out_path, "PROBE_DONE")
    seen = _parse(out)
    return {
        prefix: {k.removeprefix(f"{prefix}:"): v for k, v in seen.items()
                 if k.startswith(f"{prefix}:")}
        for prefix in steps
    }


def _assert_holds_only_one_nic(seen: dict) -> None:
    """The NIC the container can open is the one it holds; its env must name it."""
    reachable = [i for i, (path, _, _) in enumerate(NICS) if seen[path] == "OPEN"]
    assert len(reachable) == 1, f"expected exactly one reachable NIC: {seen}"
    nic = reachable[0]
    _, rdma, bdf = NICS[nic]
    assert seen["SPUR_JOB_NICS"] == str(nic), seen
    assert seen["NCCL_IB_HCA"] == f"={rdma}", seen
    assert seen["PCIDEVICE_AMD_COM_NIC"] == bdf, seen


class TestNicContainer:
    def test_a_container_step_reaches_only_its_own_nic(self, nic_container_cluster):
        _assert_holds_only_one_nic(_srun(nic_container_cluster, "nic:1"))

    def test_a_container_step_without_nics_reaches_none(self, nic_container_cluster):
        seen = _srun(nic_container_cluster, None)
        for var in NIC_ENV:
            assert seen[var] == "unset", seen
        for path, _, _ in NICS:
            assert seen[path] != "OPEN", f"{path} reachable without NICs: {seen}"

    def test_container_env_cannot_replace_the_nic_env(self, nic_container_cluster):
        cluster = nic_container_cluster
        _assert_holds_only_one_nic(_srun(cluster, "nic:1", OVERRIDES))
        _assert_holds_only_one_nic(_sbatch(cluster, "nic-ctr-batch", "nic:1", OVERRIDES))

    def test_container_env_reaches_a_step_without_nics(self, nic_container_cluster):
        seen = _srun(nic_container_cluster, None, [OVERRIDES[0]])
        assert seen["NCCL_IB_HCA"] == "=ionic_9", seen

    def test_container_steps_in_an_allocation_keep_their_own_nic_env(
        self, nic_container_cluster
    ):
        """A typed step keeps only the NIC env it holds, as on bare metal; an
        untyped step shares the job's NICs. --container-env changes neither."""
        steps = _steps_in_allocation(
            nic_container_cluster, "nic-ctr-steps", "gpu:1,nic:2",
            {"gpu": ["--gres=gpu:1"], "nic": ["--gres=nic:1"], "all": []},
        )
        gpu = steps["gpu"]
        for var in NIC_ENV:
            assert gpu[var] == "unset", f"a step given no NICs: {gpu}"
        for path, _, _ in NICS:
            assert gpu[path] != "OPEN", f"{path} reachable from a step given no NICs: {gpu}"
        _assert_holds_only_one_nic(steps["nic"])
        shared = steps["all"]
        for path, _, _ in NICS:
            assert shared[path] == "OPEN", f"an untyped step lost {path}: {shared}"
        assert sorted(shared["NCCL_IB_HCA"].lstrip("=").split(",")) == [
            rdma for _, rdma, _ in NICS
        ], shared
        assert sorted(shared["PCIDEVICE_AMD_COM_NIC"].split(",")) == sorted(
            bdf for _, _, bdf in NICS
        ), shared
        assert sorted(shared["SPUR_JOB_NICS"].split(",")) == ["0", "1"], shared
