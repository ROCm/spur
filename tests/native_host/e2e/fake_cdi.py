# Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
# SPDX-License-Identifier: Apache-2.0

"""Static CDI specs for two AMD GPUs and two AMD AI NICs on nodes without them.

Each device is backed by a world-openable stand-in char device, so the cgroup
device filter can be checked by opening the stand-ins.
"""

import json

import pytest

GPUS = [  # (stand-in node, PCI address)
    ("/dev/vfio/vfio", "0000:11:00.0"),
    ("/dev/rfkill", "0000:12:00.0"),
]
NICS = [  # (stand-in node, RDMA device, PCI address)
    ("/dev/net/tun", "ionic_0", "0000:05:00.0"),
    ("/dev/vsock", "ionic_1", "0000:85:00.0"),
]
ALL_NODES = [path for path, _ in GPUS] + [path for path, _, _ in NICS]


def _device(name: str, path: str, annotations: dict) -> dict:
    return {
        "name": name,
        "annotations": annotations,
        "containerEdits": {"deviceNodes": [{"path": path}]},
    }


def gpu_spec() -> dict:
    return {
        "cdiVersion": "0.6.0",
        "kind": "amd.com/gpu",
        "devices": [
            _device(
                str(i),
                path,
                {"spur.amd.com/gpu-type": "mi300x", "spur.amd.com/pci-bdf": bdf},
            )
            for i, (path, bdf) in enumerate(GPUS)
        ],
    }


def nic_spec() -> dict:
    return {
        "cdiVersion": "0.6.0",
        "kind": "amd.com/nic",
        "devices": [
            _device(
                str(i),
                path,
                {
                    "spur.amd.com/device-type": "pollara400",
                    "spur.amd.com/rdma-device": rdma,
                    "spur.amd.com/pci-bdf": bdf,
                },
            )
            for i, (path, rdma, bdf) in enumerate(NICS)
        ],
    }


def start_with_fake_devices(cluster) -> None:
    """Start *cluster* with a rootful agent that discovers the fake devices."""
    node = cluster.nodes[0]
    for path in ALL_NODES:
        if "OPEN" not in node.exec_allow_fail(f": < {path} 2>/dev/null && echo OPEN"):
            pytest.skip(f"{path} is not openable by the test user on node 0")
    cdi_dir = f"{cluster.remote_dir}/cdi"
    for i, spec in enumerate([gpu_spec(), nic_spec()]):
        cluster.write_file(f"cdi/fake-{i}.json", json.dumps(spec), all_nodes=True,
                           executable=False)
    cluster.root_agent_preflight()
    cluster.start(
        {"devices": {"auto_detect": True, "cdi_spec_dirs": [cdi_dir]}},
        agent_as_root=True,
    )
    assert cluster.spurd_agent_user(0) == "root", "the device filter needs a rootful agent"
