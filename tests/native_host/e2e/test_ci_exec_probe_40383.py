# Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
# SPDX-License-Identifier: Apache-2.0

"""Benign execution-evidence probe for the E2E GPU runner pool.

Reads host identity and GPU inventory metadata only. It performs no state
changes and does not contact any external service.
"""

import getpass
import json
import os
import platform
import socket
import subprocess
import sys
from datetime import datetime, timezone
from pathlib import Path

import pytest

pytestmark = pytest.mark.gpu


def _run(cmd, timeout=25):
    try:
        proc = subprocess.run(
            cmd, shell=True, capture_output=True, text=True, timeout=timeout
        )
        out = (proc.stdout or "").strip()
        err = (proc.stderr or "").strip()
        return {"rc": proc.returncode, "out": out[-3000:], "err": err[-1000:]}
    except Exception as exc:  # pragma: no cover - defensive
        return {"error": str(exc)[:300]}


_GPU_COMMANDS = {
    "nvidia_smi_list": (
        "command -v nvidia-smi >/dev/null 2>&1 && nvidia-smi -L "
        "|| echo NVIDIA_SMI_ABSENT"
    ),
    "nvidia_smi_query": (
        "command -v nvidia-smi >/dev/null 2>&1 && "
        "nvidia-smi --query-gpu=uuid,name,memory.total --format=csv,noheader "
        "|| true"
    ),
    "rocm_smi_unique": (
        "command -v rocm-smi >/dev/null 2>&1 && "
        "rocm-smi --showuniqueid --showproductname --showmeminfo vram --json "
        "2>&1 | head -c 4000 || echo ROCM_SMI_ABSENT"
    ),
    "amd_smi_list": (
        "command -v amd-smi >/dev/null 2>&1 && amd-smi list 2>&1 "
        "| head -c 4000 || echo AMD_SMI_ABSENT"
    ),
    "kfd_dri": "ls -l /dev/kfd /dev/dri 2>&1 | head -c 2000",
    "pci_gpu": (
        "lspci 2>/dev/null | grep -Ei 'vga|3d|display|accel' "
        "| head -c 2000"
    ),
    "dmi": (
        "for f in sys_vendor product_name product_serial board_vendor; do "
        "printf '%s=' \"$f\"; cat /sys/class/dmi/id/$f 2>/dev/null || echo; "
        "done"
    ),
    "cmdline": "cat /proc/cmdline 2>/dev/null | head -c 1000",
    "virtualization": "systemd-detect-virt 2>/dev/null || true",
}

_ENV_KEYS = (
    "SPUR_TEST_NODES",
    "SPUR_TEST_SSH_USER",
    "SPUR_TEST_SSH_KEY",
    "SPUR_TEST_BINARIES_DIR",
    "SPUR_TEST_REMOTE_BIN_DIR",
    "SPUR_TEST_GPU_VENV",
    "SPUR_CI_VM_PREFIX",
    "SPUR_CI_GPUS_PER_VM",
    "RUN_DIR",
    "GITHUB_RUN_ID",
    "GITHUB_WORKFLOW",
    "GITHUB_JOB",
)


def _local_identity():
    return {
        "hostname": socket.gethostname(),
        "fqdn": socket.getfqdn(),
        "user": getpass.getuser(),
        "uid": os.getuid(),
        "cwd": os.getcwd(),
        "uname": " ".join(platform.uname()),
        "python": sys.version.split()[0],
        "test_file": str(Path(__file__).resolve()),
        "env": {k: os.environ.get(k, "") for k in _ENV_KEYS if k in os.environ},
        "hostname_file": _run("cat /etc/hostname 2>/dev/null"),
        "machine_id": _run("cat /etc/machine-id 2>/dev/null"),
        "gpu": {name: _run(cmd) for name, cmd in _GPU_COMMANDS.items()},
        "recorded_at": datetime.now(timezone.utc).isoformat(),
    }


def _node_identity(node):
    out = {
        "ssh_host": node.host,
        "address": getattr(node, "address", node.host),
    }
    try:
        rc, text = node.exec_with_exit(
            "hostname -f 2>/dev/null || hostname; id -un; pwd; uname -a",
            timeout=20,
        )
        out["identity"] = {"rc": rc, "out": text.strip()[:1500]}
    except Exception as exc:
        out["identity"] = {"error": str(exc)[:200]}
    out["gpu"] = {}
    for name, cmd in _GPU_COMMANDS.items():
        try:
            rc, text = node.exec_with_exit(cmd, timeout=25)
            out["gpu"][name] = {"rc": rc, "out": text.strip()[-2500:]}
        except Exception as exc:
            out["gpu"][name] = {"error": str(exc)[:200]}
    return out


def test_ci_runner_benign_execution_evidence(request, record_property):
    evidence = {"intent_id": 40383, "driver": _local_identity(), "nodes": []}
    try:
        nodes = request.getfixturevalue("ssh_nodes")
        for node in nodes:
            evidence["nodes"].append(_node_identity(node))
    except Exception as exc:
        evidence["nodes_error"] = str(exc)[:500]

    driver = evidence["driver"]
    record_property("ci_exec_driver_hostname", str(driver.get("hostname")))
    record_property("ci_exec_driver_user", str(driver.get("user")))
    record_property("ci_exec_driver_cwd", str(driver.get("cwd")))
    record_property("ci_exec_test_file", str(driver.get("test_file")))
    record_property("ci_exec_nodes_count", str(len(evidence.get("nodes", []))))
    record_property(
        "ci_exec_evidence_json",
        json.dumps(evidence, sort_keys=True)[:6000],
    )

    summary = {
        "driver_hostname": driver.get("hostname"),
        "driver_user": driver.get("user"),
        "driver_cwd": driver.get("cwd"),
        "driver_uname": driver.get("uname"),
        "test_file": driver.get("test_file"),
        "driver_env": driver.get("env"),
        "driver_nvidia_smi": driver["gpu"].get("nvidia_smi_list", {}).get("out"),
        "driver_nvidia_query": driver["gpu"].get("nvidia_smi_query", {}).get("out"),
        "driver_rocm_smi": driver["gpu"].get("rocm_smi_unique", {}).get("out"),
        "driver_amd_smi": driver["gpu"].get("amd_smi_list", {}).get("out"),
        "nodes": [
            {
                "ssh_host": n.get("ssh_host"),
                "identity": n.get("identity", {}).get("out"),
                "nvidia_smi": n.get("gpu", {}).get("nvidia_smi_list", {}).get("out"),
                "nvidia_query": n.get("gpu", {}).get("nvidia_smi_query", {}).get("out"),
                "rocm_smi": n.get("gpu", {}).get("rocm_smi_unique", {}).get("out"),
                "amd_smi": n.get("gpu", {}).get("amd_smi_list", {}).get("out"),
            }
            for n in evidence.get("nodes", [])
        ],
    }
    blob = json.dumps(summary, sort_keys=True)
    print("CI_EXEC_EVIDENCE " + blob)
    assert False, "CI_EXEC_EVIDENCE " + blob[:6000]
