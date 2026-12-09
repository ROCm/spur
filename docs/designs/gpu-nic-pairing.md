---
orphan: true
---

# Pairing a job's AI NICs with its GPUs: design

Covers SPUR-439 (report each NIC's PCIe root) and SPUR-440 (pick a job's NICs
close to its GPUs). Per-step NIC isolation (SPUR-441) is out of scope.

## Why

A partial-node job such as `--gres=gpu:2,vnic:2` gets its GPUs and NICs picked
independently, each as the lowest free stable ids. The NICs can land on another
PCIe root complex or socket than the GPUs, so GPUDirect RDMA traffic crosses
the CPU interconnect and RCCL reports the path as `SYS` instead of `PIX`, `PXB`
or `PHB`. Full-node jobs are unaffected: they hold every NIC.

## Goals

- `scontrol show node` shows each NIC's PCI address, PCIe root and NUMA node,
  as it does for GPUs.
- A job that asks for GPUs and NICs on a node gets, for each of its GPUs, a NIC
  on the same PCIe root when one is free, else on the same NUMA node.
- No new config, request syntax or persisted fields.

## Non-goals

- Changing which GPUs a job gets.
- Holding a job until well-placed NICs are free.
- Per-step NIC selection (SPUR-441).
- Admin-written affinity tables.

## Constraints

- Slurm's `gres.conf` `Links=` only relates devices of the same GRES name
  (GPU to GPU), so it cannot express GPU to NIC. `Cores=` relates a GRES to CPU
  sockets, which cannot tell two PCIe root complexes on one socket apart. Spur
  already discovers `pci_root` and `numa_node` from sysfs; Kubernetes DRA pairs
  devices on the same attribute (`resource.kubernetes.io/pcieRoot`).
- Placement only reorders free devices. It must not change whether a request
  fits, or the timeline, `can_satisfy_with_allocated` and the agent ledger would
  disagree with the allocation.

## Approaches

1. **NICs follow the GPUs (chosen).** Pick GPUs exactly as today, then pick
   NICs by closeness to those GPUs. One function, no change to GPU selection,
   fabric blocks or per-GPU reserved CPUs.
2. **Joint pick by PCIe root.** Choose GPUs and NICs together so a node whose
   free GPUs sit on a root with no free NIC can move the job to another root.
   Better on fragmented nodes, but it changes GPU selection, which interacts
   with fabric blocks and sticky `reserved_picks`. Possible follow-up.
3. **Hard constraint** (like Slurm's `--gres-flags=enforce-binding`). Delays
   jobs for placement quality. Can be added as an opt-in later.

## Design

### Reporting the PCIe root (SPUR-439)

- `amd_nic::discover_nic` records `pci_root` with `spur_devices::pci::pci_root()`
  on the function's sysfs path. A virtual function's path runs through its
  physical function's bridge, so it resolves to the same root.
- `nic_annotations` writes the `spur.amd.com/topology` annotation
  (`DeviceTopology { pci_bdf, numa_node, pci_root }`, no fabric), the same way
  GPU discovery does. The registry already turns it into `DeviceEntry.topology`,
  and `devices_from_registry` into `Device.topology`, so it reaches the
  controller over the existing proto `Device.topology` field.
- `scontrol show node` prints one line per NIC after the GPU lines:

  ```text
     NICDevice=0 Gres=nic StableId=... PCI=0000:05:00.1 PCIRoot=pci0000:00 NUMA=0 Type=pollara400
  ```

  `Gres=vnic` for virtual functions. Unknown values print `unknown`, as for GPUs.

### Picking NICs (SPUR-440)

In `build_node_allocation` (`spur-core/src/resource.rs`), which every
non-exclusive placement path ends in (uniform, per-node and fabric-narrowed):

1. Allocate GPU keys first, explicitly, rather than relying on
   `devices_typed_first`'s alphabetical order.
2. For a `nic` or `vnic` key, when the allocation already holds GPUs on this
   node, take the free NIC ids (same filter as today, so typed requests and
   anonymous holds behave the same) and assign them round-robin over the job's
   GPUs in pick order. Each GPU takes the closest NIC not yet taken:
   - same `pci_root`,
   - else same NUMA node (`Device.numa_node`, falling back to
     `topology.numa_node`),
   - else any; ties go to the lowest stable id.
   A request for more NICs than GPUs keeps cycling over the GPUs.
3. Without GPUs on the node, or without topology on either side, keep today's
   lowest-id order.

`can_satisfy_with_allocated` keeps counting free ids only; its result cannot
change, because the same number of free ids is available.

Compatibility: no proto, WAL, snapshot or config change. A NIC `Device` already
carries `numa_node`, so against agents without SPUR-439 pairing still works at
NUMA granularity. Allocations from older controllers keep their ids.

## Decided by the builder (my calls)

- Spreading virtual functions over distinct physical functions is deferred. On
  a node with one NIC per root complex, pairing by root already gives each GPU
  its own card; recording the parent function would add a new topology field
  and proto tag. Revisit if Crusoe shows several GPUs per root complex.
- Pairing is per node and per allocation; a job's later steps do not re-pair.

## Docs and knowledge base

- `docs/admin-guide/ai-nics.rst`: a "How NICs are chosen" subsection and the new
  `scontrol show node` lines.
- `docs/knowledge/scheduler/scheduling.md` (Placement): NICs follow GPUs inside
  `build_node_allocation`; reordering only, never a fit change.
- `docs/knowledge/devices/gpu-discovery.md`: NIC discovery reports `pci_root`.

## Testing

- `amd_nic` synthetic sysfs: a physical and a virtual function under different
  host bridges report their roots; a missing bridge reports none.
- `scontrol` formatting of NIC lines, including unknown fields.
- `build_node_allocation`: `gpu:2,nic:2` on a partly used node takes the NICs on
  the GPUs' roots; `vnic:2` with two GPUs on different roots takes one VF per
  root; NUMA fallback without `pci_root`; lowest ids without topology or GPUs;
  a typed NIC request; a taken same-root NIC falls through to the same NUMA
  node; `can_satisfy_with_allocated` unchanged.
- On a Crusoe MI355X + Pollara node: check that `scontrol show node` shows one
  NIC per GPU root complex, run a partial-node `gpu:2,vnic:2` job and confirm
  the NICs' roots match the GPUs' and RCCL (`NCCL_DEBUG=INFO`) shows no `SYS`
  path to the chosen NICs.

## Delivery

Two PRs: SPUR-439 first (`feat(spur-devices): report each AI NIC's PCIe root`),
then SPUR-440 (`feat(spur-core): place a job's AI NICs next to its GPUs`).
