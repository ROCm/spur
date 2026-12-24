AMD AI NICs
===========

Spur schedules AMD Pensando Pollara AI NICs per job, the same way it schedules
GPUs: a node reports each NIC, the scheduler allocates specific NICs, and the
job is given the RDMA device nodes and environment of the NICs it holds.
This page covers native (bare-metal) nodes. Kubernetes nodes are not covered
yet.

Prerequisites
-------------

On each node, load the NIC driver with RDMA support and the user-space verbs
interfaces:

* ``ionic`` and ``ionic_rdma``
* ``ib_uverbs`` (``/dev/infiniband/uverbsN``)
* ``rdma_ucm`` (``/dev/infiniband/rdma_cm``)

``ibv_devices`` lists one ``ionic_N`` device per NIC once these are loaded.

Discovery
---------

With ``[devices] auto_detect = true`` (the default), ``spurd`` finds every
PCI function from vendor ``0x1dd8`` that is bound to ``ionic`` and exposes an
RDMA device. These names match the AMD network device plugin for Kubernetes:

.. list-table::
   :header-rows: 1
   :widths: 18 18 20 44

   * - PCI device
     - CDI kind
     - GRES
     - Notes
   * - ``0x1002``
     - ``amd.com/nic``
     - ``nic:pollara400``
     - Physical function.
   * - ``0x1003``
     - ``amd.com/vnic``
     - ``vnic:pollara400``
     - SR-IOV virtual function.

A physical function with virtual functions enabled (``sriov_numvfs`` above 0
in sysfs) is not scheduled, so one job does not hold a card while another holds
a slice of it. This is the same rule as the AMD network device plugin, and it
applies whatever driver the virtual functions use: a host that passes them to
virtual machines does not schedule the physical function either. ``spurd`` logs
the change at ``info``. Such a physical function is also not RDMA-gated (see
`Isolation`_).

Change ``sriov_numvfs`` only on a drained node. Changing it goes through 0,
which tears down the virtual functions already in use, and while a job holds
the physical function or one of its virtual functions, the next refresh can
offer both: a held physical function stays reported until its job ends, beside
the new virtual functions. Keep the node drained and idle until
``scontrol show node`` shows the NICs you expect (for example no ``nic`` and
the new ``vnic`` entries): ``spurd`` publishes a changed set of NICs only after
two refreshes agree, so a node resumed earlier can still hand out the old
physical function.

To schedule the physical functions anyway, list every one of them in an on-disk
CDI spec of kind ``amd.com/nic``. That spec replaces discovery for the whole
kind, and it lets a job hold a physical function while another job holds one of
its virtual functions.

With discovery on, do not name the ``uverbs`` node of a physical function with
virtual functions enabled in a ``[[devices.gres]]`` entry, including through a
range such as ``uverbs[0-8]``. Such an entry conflicts with discovery and is
not supported: it has no discovered NIC to apply to, so it brings the physical
function back next to its virtual functions as a NIC configured by hand,
without ``NCCL_IB_HCA`` or ``PCIDEVICE_AMD_COM_NIC``. To manage NICs yourself,
see `Configuring NICs by hand`_.

Every RDMA-enabled ``ionic`` function is claimed this way, whether it sits on a
Pollara card or on another Pensando card such as a storage NIC, and is typed
``pollara400``. ``spurd`` logs the NICs it claims at ``info`` when the set
changes, and once when it no longer claims any. A function without a
``uverbs`` node is skipped, with a warning when that changes. A function
without an RDMA device is an Ethernet-only function and is skipped quietly,
unless no ``ionic`` function on the node has one, which logs a single warning
(is ``ionic_rdma`` loaded?). The stable id of a NIC comes from its PCI address,
so it survives reboots and driver reloads. An on-disk CDI spec of kind
``amd.com/nic`` or ``amd.com/vnic`` replaces discovery for that kind, and
discovery does not log the functions of a kind it replaces.

``scontrol show node`` lists the NICs with the node's other GRES, then one line
per NIC with its PCI address, PCIe root (host bridge) and NUMA node:

.. code-block:: text

   Gres=gpu:mi300x:8,nic:pollara400:8
   ...
   NICDevice=0 NICGres=nic StableId=327680 PCI=0000:05:00.0 PCIRoot=pci0000:00 NUMA=0 NICType=pollara400

Values discovery could not read print as ``unknown``. A NIC from an on-disk CDI
spec gets a ``NICDevice=`` line only if the spec carries the
``spur.amd.com/topology`` annotation, and a node whose ``spurd`` predates this
reporting shows no ``NICDevice=`` lines.

Requesting NICs
---------------

.. code-block:: bash

   sbatch --gres=gpu:8,nic:8 train.sh
   srun -N 1 --gres=nic:pollara400:2 ./ib_test

An untyped request (``nic:2``) matches NICs of any type. Steps of a job get
the job's NICs as described in :ref:`step-nics`.

Once ``spurd`` has handed out NICs by device, it keeps doing so until it
restarts. If every NIC disappears (for example ``ionic_rdma`` is unloaded), the
node reports no NICs and jobs that request them pend; a count-only ``nic``
entry in ``spur.conf`` does not take over. Restarting ``spurd`` re-evaluates.

How NICs are chosen
-------------------

When a job gets GPUs and NICs on the same node, each GPU in turn takes the
free NIC closest to it: one on the same PCIe root (host bridge), else one on
the same NUMA node, else the next free NIC. A request for fewer NICs than GPUs
serves GPUs on different NUMA nodes first, then on different PCIe roots: when
a job's ``gpu:4`` spans two sockets, ``vnic:2`` gets one NIC on each. A
request for more NICs than GPUs keeps going round the GPUs, and ``nic`` and
``vnic`` share one round. ``--gres=gpu:2,vnic:2`` on a node with one NIC card
per PCIe root therefore gets a virtual function on each GPU's card, so
GPUDirect RDMA traffic stays off the CPU interconnect.

This is a preference, not a requirement: a job never waits for a closer NIC,
and the GPUs it gets do not depend on which NICs are free. A job that takes the
whole node, or asks for NICs without GPUs, gets NICs as before. Pairing by PCIe
root needs the ``PCIRoot=`` that ``scontrol show node`` reports; without it
NICs are paired by NUMA node only.

.. _step-nics:

NICs for srun steps
-------------------

An ``srun`` step inside an allocation follows Slurm's rule for step GRES:

* A step that names no device (no ``--gpus*`` and no ``--gres``), or only CPUs
  and memory, gets all of the job's NICs on its node.
* A step that names a GPU or NIC kind gets only the GPU and NIC kinds it names;
  other ``--gres`` kinds stay shared. ``--gpus=2`` gets two GPUs and **no
  NICs**; ``--gres=vnic:2`` gets two virtual functions and no GPUs. Ask for both
  to get both:

  .. code-block:: bash

     sbatch --gres=gpu:8,nic:8 train.sh
     # ...in train.sh: two steps, each with four GPUs and the four NICs nearest them
     srun --gpus=4 --gres=nic:4 ./rank_group.sh &
     srun --gpus=4 --gres=nic:4 ./rank_group.sh &
     wait

The count is per node, like a job's ``--gres``. ``nic:0`` means none of that
kind, and a type (``nic:pollara400:2``) takes only the job's NICs of that type.
A step names each NIC kind once, so it takes one type per kind; an entry that
does not parse is refused. The step's GPUs are picked first; then each of them takes the free job NIC
closest to it, the same way a job's NICs are chosen above, with ``nic`` and
``vnic`` sharing one round.

A step's NICs are kept from every other step of the job that also names
devices, until it ends, including across an ``spurd`` restart. A step whose NICs
are not free waits like a step waiting for GPUs (see :ref:`step-own-share`);
asking for more than the job holds on the node is refused at once. An
``--overlap`` step is narrowed the same way but holds nothing.

The step's environment (``NCCL_IB_HCA``, ``PCIDEVICE_AMD_COM_NIC``/``VNIC``,
``SPUR_JOB_NICS``/``VNICS``) lists only its own NICs, even when the job script
exported other values, and its device filter lets it open only their ``uverbs``
nodes. That needs ``[cgroup] constrain_devices``;
a node without it refuses the step. With ``constrain_rdma_devices = false``, or
for a job started before its node recorded which RDMA nodes it hands out, the
environment is still narrowed and NICs are still held apart from other steps,
but every ``uverbs`` node stays open, as it does for the job.

The controller refuses a step that names NICs on a node whose ``spurd`` predates
per-step NICs ("upgrade spurd on <node>"), and ``srun`` refuses it against an
older controller. An older ``spurd`` still gives a GPU-only step every NIC.

Job environment
---------------

For the NICs it holds on a node, a job gets:

.. list-table::
   :header-rows: 1
   :widths: 28 72

   * - Variable
     - Value
   * - ``NCCL_IB_HCA``
     - ``=ionic_0,ionic_3``: the job's RDMA devices. NCCL and RCCL read it; the
       leading ``=`` makes them match names exactly, so ``ionic_1`` does not
       also select ``ionic_10``.
   * - ``PCIDEVICE_AMD_COM_NIC``
     - PCI addresses of the job's NICs, as the AMD network device plugin sets
       it. ``PCIDEVICE_AMD_COM_VNIC`` for virtual functions.
   * - ``SPUR_JOB_NICS``
     - Positional indices of the job's NICs on the node. ``SPUR_JOB_VNICS`` for
       virtual functions.

These replace any value the job sets itself, in a container job too: a
``--container-env`` entry for one of them is ignored when the job or step holds
NICs, and in a step given its own NICs or none (``srun --gres=gpu:1`` inside a
NIC allocation), so it cannot point RCCL at NICs the job or step was not given.
A job or untyped step without NICs keeps its own values. GPU visibility
variables are not affected by NICs.

Isolation
---------

With ``[cgroup] constrain_devices`` and ``constrain_rdma_devices`` (both on by
default), a job on a NIC node can open the ``uverbs`` node of a NIC only if the
NIC is allocated to it. Opening another job's NIC fails with ``EPERM``, and a
job that requested no NICs reaches none of them. RDMA nodes Spur does not
allocate stay open to every job: ``rdma_cm``, and the devices of HCAs Spur does
not manage, such as another vendor's HCA. An RDMA-enabled ``ionic`` storage NIC
is claimed and gated like any other. To keep all of ``/dev/infiniband/`` open to
every job instead:

.. code-block:: toml

   [cgroup]
   constrain_rdma_devices = false

The ``EPERM`` needs the cgroup v2 BPF device filter. If installing it fails,
``spurd`` warns and runs the job without device isolation, unless
``[cgroup] required = true``, which refuses the job instead.

Limits of RDMA gating:

* The RDMA devices a job cannot open are fixed when the job starts, from the
  NICs the node had discovered then, and apply to all of its steps. A step that
  names devices can open only its own NICs' nodes among them.
* A NIC whose ``uverbs`` node appears before discovery has picked it up (about
  two refresh intervals after ``ionic_rdma`` loads) is not withheld from jobs
  started in that window.
* A virtual function Spur did not hand out when a job started stays open to
  that job for its whole run, even once a later refresh adds it and Spur
  allocates it to another job. This covers virtual functions created after the
  job started and those left out of a private CDI spec. Keep a private spec
  complete, and requeue jobs that started before NICs were added.
* Renaming or renumbering RDMA devices, or reloading ``ionic_rdma``, while
  ``spurd`` runs is not picked up: restart ``spurd`` afterwards.
* Gating compares paths under ``/dev/infiniband/``. A device node for the same
  RDMA device elsewhere is not withheld.
* A physical function that discovery leaves out because its virtual functions
  are enabled is not gated: its ``uverbs`` node is open to any job on that
  node, whether or not the job holds one of its virtual functions, as a device
  not configured as a GRES is under Slurm's ``ConstrainDevices``. With
  virtual functions bound to ``vfio-pci``, the physical function is also no
  longer scheduled there.
* Gating does not reset the RDMA state of a NIC between jobs; see below.

Clearing queue pairs between jobs
---------------------------------

Queue pairs a job leaves on a NIC are not cleared when the NIC goes to the next
job. The AMD network device plugin clears them on Kubernetes; on Spur, a node
prolog can.

The node prolog and epilog get ``PCIDEVICE_AMD_COM_NIC`` and
``PCIDEVICE_AMD_COM_VNIC`` with the PCI addresses of the job's NICs on the
node, as the job does. A hook never sees these variables from ``spurd``'s own
environment, so a job holding no NICs of a kind has none for it. Only NICs
discovered with a PCI address are listed, so a file-backed GRES NIC (below) is
not.

``examples/hooks/gpu-node/nic-prolog.sh`` is a reference for such a step, not
something Spur runs: the ``gpu-node`` ``prolog.sh`` does not call it. It does
what the device plugin does: it maps each of the job's NICs to its LIF with
``nicctl show card device -j`` and runs
``nicctl clear rdma internal queue-pair --lif <id>`` for each. To use it,
install it with the other hooks, adapt it to the platform, validate it on one
node, and call it from the node prolog, for example after ``prolog-main.sh`` in
the ``gpu-node`` ``prolog.sh``:

.. code-block:: bash

   "${HOOKS}/nic-prolog.sh"

Once provisioned, the example:

* Clears nothing and lets the job start on a virtual machine, as the device
  plugin does: ``nicctl`` manages the card through its physical function, which
  a virtual machine does not see.
* Refuses the job (prolog exit 1) when ``nicctl``, ``python3`` or ``flock`` is
  missing on bare metal, ``nicctl`` fails, a NIC has no LIF or several in
  ``nicctl``, a LIF id starts with ``-``, or a clear does not report success. It
  checks every NIC before clearing any.
* Clears one LIF at a time under the node-wide lock ``SPUR_NIC_LOCK``, so
  overlapping prolog runs never call ``nicctl`` at once. It waits up to
  ``SPUR_HOOK_NIC_TIMEOUT`` for the lock and for each ``nicctl`` call.

A refusal drains the node, and by default a batch job is held until
``scontrol release`` while ``salloc`` and standalone ``srun`` jobs are cancelled
(see :ref:`prolog-failure`). If failures are confined to one node, such as one
card in a bad state, ``[controller] hold_on_prolog_fail = false`` retries the
job elsewhere. Keep the hold on when the cause could repeat on every node, such
as a ``nicctl`` or firmware version that lists no LIF for virtual functions.
Set ``SPUR_NIC_QP_CLEAR_REQUIRED=0`` in ``common-env.sh`` to log a failure and
start the job anyway.

Discovery does not schedule a physical function whose virtual functions are
enabled (see `Discovery`_), so the example does not clear a card's physical
function while another job uses one of its virtual functions. An on-disk CDI
spec that lists such a physical function brings that back; whether clearing its
queue pairs affects a virtual function in use has not been verified.

Configuring NICs by hand
------------------------

There are two ways to choose the NICs a node schedules yourself, for example to
pick which physical and virtual functions to offer:

* An on-disk CDI spec of kind ``amd.com/nic`` (and ``amd.com/vnic``) with the
  ``spur.amd.com/rdma-device`` and ``spur.amd.com/pci-bdf`` annotations. It
  replaces discovery for that kind only: GPUs are still discovered, and jobs
  still get ``NCCL_IB_HCA`` and ``PCIDEVICE_AMD_COM_NIC``. This is the
  preferred way.
* ``[devices] auto_detect = false`` with the NICs listed as a file-backed GRES.

For the second, each file is one NIC:

.. code-block:: toml

   [devices]
   auto_detect = false

   [[devices.gres]]
   name = "nic"
   type = "pollara400"
   file = "/dev/infiniband/uverbs[0-7]"

A job then gets the ``uverbs`` nodes it was allocated and ``SPUR_JOB_NICS``,
and the nodes are RDMA-gated, but it gets neither ``NCCL_IB_HCA`` nor
``PCIDEVICE_AMD_COM_NIC``, as a GRES entry has no RDMA device name or PCI
address. Without a PCI address, the node prolog cannot clear its queue
pairs, and without a PCIe root or NUMA node, NICs are not paired with GPUs.
``auto_detect = false`` also stops GPU discovery, so list the GPUs too, or
describe them in an on-disk CDI spec.

A count-only ``nic`` entry is not used while the node discovers NICs. Once
every physical function on the node has virtual functions enabled and
``spurd`` restarts, it is used again, and jobs requesting ``nic`` start without
a NIC. Remove such entries.
