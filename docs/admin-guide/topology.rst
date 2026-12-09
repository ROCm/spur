Network topology
================

Spur reads Slurm's network topology files so jobs can be placed on nodes that
are close on the network. One controller-side file defines one or more named
topologies; each is a switch tree, a set of node blocks, or flat (no
locality).

Agents never read this file. Each controller in a high-availability set loads
its own copy at startup and when ``scontrol reconfigure`` runs: install the same
file on every controller.

Configuring the file
--------------------

Point ``[topology] file`` at a Slurm ``topology.yaml`` or ``topology.conf``:

.. code-block:: toml

   [topology]
   file = "/etc/spur/topology.yaml"

The path must be absolute. Files ending in ``.yaml`` or ``.yml`` use the
``topology.yaml`` schema; any other name is read as ``topology.conf``. The file
replaces the legacy ``plugin``, ``switches`` and ``block_size`` keys, so setting
both is a configuration error. ``[topology.external] block_file`` (see
:doc:`fabric-observation`) is a separate feature and may be set alongside it.

topology.yaml
~~~~~~~~~~~~~

The schema is Slurm's `topology.yaml(5)
<https://slurm.schedmd.com/topology.yaml.html>`__. Spur supports the ``tree``,
``block`` and ``flat`` topology types:

.. code-block:: yaml

   - topology: ib
     cluster_default: true
     tree:
       switches:
         - switch: spine
           children: leaf[0-1]
         - switch: leaf0
           nodes: gpu[001-016]
         - switch: leaf1
           nodes: gpu[017-032]

   - topology: rack
     block:
       block_sizes: [8, 16, 32]
       blocks:
         - block: b0
           nodes: gpu[001-008]
         - block: b1
           nodes: gpu[009-016]
         - block: b2
           nodes: gpu[017-024]
         - block: b3
           nodes: gpu[025-032]

   - topology: none
     flat: true

The first topology with ``cluster_default: true`` is the cluster default; with
none marked, the first topology is. Node and switch lists accept Slurm hostlist
expressions or YAML lists.

topology.conf
~~~~~~~~~~~~~

A ``topology.conf`` holds one topology, named ``default``, as Slurm names it:

.. code-block:: text

   SwitchName=leaf0 Nodes=gpu[001-016] LinkSpeed=900
   SwitchName=leaf1 Nodes=gpu[017-032] LinkSpeed=900
   SwitchName=spine Switches=leaf[0-1]

or blocks:

.. code-block:: text

   BlockName=b0 Nodes=gpu[001-008]
   BlockName=b1 Nodes=gpu[009-016]
   BlockSizes=8,16

Field names are case insensitive, ``#`` starts a comment and a trailing
backslash continues a line. A file cannot mix switches and blocks.

Discovered blocks
~~~~~~~~~~~~~~~~~

A Spur extension to ``topology.yaml`` takes the blocks of a block topology from the
fabric membership the agents report (see :doc:`fabric-observation`) instead of
listing them:

.. code-block:: yaml

   - topology: fabric
     cluster_default: true
     block:
       source: discovered
       block_sizes: [4, 8]

Each fabric block whose nodes belong wholly to it becomes a base block, and the
blocks follow fabric changes on every scheduling pass without reloading the
file. ``source: discovered`` cannot be combined with a ``blocks`` list, and
``topology.conf`` has no equivalent. With ``block_sizes``, a discovered block
with fewer nodes than the base size is not used; without it, the smallest
discovered block is the base size. Discovered blocks aggregate in the order of
their fabric names. Nodes with split, incomplete or unhealthy fabric membership
belong to no block, so block placement does not use them until the fabric
reports them again. Until any fabric is reported, the topology has no blocks
and jobs placed with it wait. ``scontrol show topology`` lists the blocks as
currently discovered.

Unlike a topology that lists its blocks, a discovered topology applies to every
job in its partitions, even one none of whose possible nodes is in a block at
the moment: a node leaves the blocks when its fabric breaks, so jobs wait for
the fabric rather than run without it. This includes jobs that can only use
nodes without fabric devices, such as ``[health]`` checks on CPU nodes. Give a
partition that should not use the blocks a ``flat`` topology (see `Selecting a
topology per partition`_).

Rules
~~~~~

- Topology, switch and block names are unique and use letters, digits, ``_``,
  ``.`` and ``-``. Switch names are at most 64 bytes.
- A node belongs to at most one leaf switch or block per topology.
- Every child switch must be defined, and the switch hierarchy cannot have a
  cycle. A switch listed under several parents (redundant uplinks) counts
  under each of them, as in Slurm.
- The first ``block_sizes`` entry is the base block size. Each later entry is
  the previous one multiplied by a power of two, and every block has at least
  the base size in nodes. Without ``block_sizes``, the smallest block is the
  base size and every doubling up to the node count of the topology is a level.
- ``LinkSpeed`` is only displayed by ``scontrol show topology``; as in Slurm,
  placement ignores it. Like Slurm, ``topology.yaml`` has no link speed.
  ``enable_one_node_select`` and ``alpha_step_rank`` are accepted with a warning
  and have no effect. ``ring`` and ``torus3d`` topologies are rejected.
- Files are limited to 1 MiB, 65,536 node and switch names per topology, and
  262,144 names in total.

Validating and reloading
------------------------

Check a candidate before installing it:

.. code-block:: console

   $ scontrol topology validate --format slurm /etc/spur/topology.yaml.new
   TopologyName=ib Type=tree Default=yes Units=3
     UnknownNodes=gpu[031-032]
   Valid: revision 5f0c2d1e9a7b. Validation does not install this file.

Parse errors name the line or topology at fault. Node names the controller has
not registered are listed but do not fail validation, since nodes may register
later. The revision is a digest of the parsed content; comments and whitespace
do not change it.

``scontrol reconfigure`` parses the leader's copy before applying anything. An
invalid file there fails the reconfigure and the running topology stays in place.
An invalid copy on another controller is logged, and that controller keeps its
running topology. The
controller logs the loaded revision and any warnings.

Placement in a tree topology
----------------------------

A tree topology loaded from ``[topology] file`` is enforced the way Slurm's
topology/tree plugin enforces it. A job that needs several nodes
is placed under a single switch: the switch whose nodes are free soonest, so
topology never delays a job that could start earlier elsewhere in the tree,
then the lowest such switch, then the one with the fewest nodes free by that
time (best fit). Within that switch the job takes the leaf with the most
eligible nodes first, then the leaves closest to it. A switch listed under
several parents counts under each of them.

A job never spans leaf switches that have no common parent. When a switch can
hold the job but its nodes are busy, the job gets a planned start on that
switch like any other waiting job. When no switch can ever hold it, because it
needs more nodes than any switch connects, it stays pending with reason
``Resources`` and a description pointing to ``scontrol show topology``.
Single-node jobs and nodes outside the topology are unaffected; a multi-node
job only uses nodes the topology lists. Nodes named with an additive
``--nodelist`` must all sit under the chosen switch. ``--topology`` has no
effect on a job the tree holds; a job ``TopoOptional`` exempts still uses it as
a locality hint.

A job submitted with ``--switches=count[@time]`` is placed on at most
``count`` leaf switches while its wait lasts. After that it may use any leaves
under one switch, like other multi-node jobs in the tree (with ``TopoOptional``
too, since the switch request is what holds it to the tree). The
wait is capped by ``[scheduler] max_switch_wait_secs`` (300 seconds by
default) and starts when the scheduler first considers the job; a requeue
(other than after a failed launch) starts it over. While waiting, the job reserves a placement
within the tree for the end of its wait, and a job that could start now on more
leaves never preempts or reclaims nodes for its switch count. See
:doc:`/user-guide/submitting-jobs`.

``topology_param = ["TopoOptional"]`` in ``[topology]`` matches Slurm's
``TopologyParam=TopoOptional``: jobs are held to the tree only when they
request a switch count with ``--switches``; other jobs are placed without it.
As in Slurm, it does not apply to block topologies.

.. code-block:: toml

   [topology]
   file = "/etc/spur/topology.yaml"
   topology_param = ["TopoOptional"]

Placement in a block topology
-----------------------------

A block topology from ``[topology] file`` is enforced the way Slurm's
topology/block plugin enforces it. ``block_sizes`` lists the base block size
followed by the larger sizes that are enforced; a block at a larger size is an
aligned run of consecutive base blocks in file order. With
``block_sizes: [8, 16, 32]``, a 16-node block is ``b0+b1`` or ``b2+b3``, never
``b1+b2``.

A job is placed inside one block of the smallest size that can hold it. Among
blocks that can, the one whose nodes are free soonest wins, then the one with
the fewest available nodes, which keeps large blocks free for large jobs.
Slurm instead ranks blocks by node weight first; Spur ranks by start time so a
block never delays a job that could start sooner in another. Inside that block the job takes as few smaller blocks and base blocks as it
can, and never more of the next smaller blocks than its node count divided by
their size, rounded up, as Slurm limits it. With ``block_sizes: [18]`` and eight
18-node racks with 5 free nodes each, a 36-node job waits for two racks rather
than spreading over all eight. A job larger than the biggest enforced size may
use any blocks of the topology, within that limit. When a
block can hold the job but its nodes are busy, the job gets a planned start in
that block like any other waiting job. When no block can ever hold it, it stays
pending with reason ``Resources`` and a description pointing to ``scontrol show
topology``.

A job can ask for its nodes in equal segments with ``--segment=N``; each
segment is placed like a job of ``N`` nodes, in its own block, and is limited
in the smaller blocks it spans by its own size. ``--spread-segments`` keeps
segments on separate base blocks, and ``--consolidate-segments`` keeps every
segment inside one block that can hold the whole job. A partition's
``def_segment_size`` (Slurm ``DefSegmentSize``) applies to jobs that request no
segment size; ``--segment=0`` opts out. A job whose node count is larger than
its segment size and not a multiple of it is rejected at submission, and a
segment size at least as large as the job is ignored. Segments need a block
topology; tree topologies ignore them, and they have no effect for a job none
of whose possible nodes is in a block (see below). As in Slurm, a job with
segments cannot also name only some of its nodes with an additive
``--nodelist``.

``--exclusive=topo`` gives a job its base blocks alone, as in Slurm: the job
only starts in base blocks no other job is using, and the rest of each base
block it uses stays empty until it ends. It implies ``--exclusive``. A
partition's ``exclusive_topo = true`` (``scontrol`` ``Exclusive=TOPO``, or the
deprecated ``ExclusiveTopo=YES``) applies it to every job submitted there; the
setting is resolved when the job is submitted. Only block topologies support
it: a job asking for it in a partition without a block topology from the
topology file is rejected. A job none of whose possible nodes is in a block
(see below) only gets whole nodes, as with plain ``--exclusive``.

A job that could use some node listed in a block, single-node jobs included,
only runs on block nodes. A job none of whose possible nodes (by partition,
``--nodelist``, ``--exclude``, ``--constraint`` and ``--reservation``) is in a
block is placed as if the partition had no topology, as in Slurm. So a CPU
partition that a ``topology.conf`` listing only GPU racks covers keeps working,
and so do ``[health]`` checks on its nodes. The controller logs the nodes no
block lists, as Slurm does, once per node: when the topology loads or the node
registers.

Spur decides this from every node the job could use, busy or not, so a job in a
partition that mixes block nodes and other nodes waits for a block even while
only the other nodes are free. Slurm decides from the nodes free at that moment,
so it may start such a job outside the blocks. To keep a partition out of the
blocks entirely, give it a ``flat`` topology in ``topology.yaml`` (see
`Selecting a topology per partition`_).

Nodes named with an additive ``--nodelist`` must all fall in the chosen block. A
job whose additive ``--nodelist`` names a node in no block can never run there;
it stays pending with reason ``Resources`` and a description saying so.
``TopoOptional`` does not relax block topologies, and ``--topology`` has no
effect in them.

Inspecting topologies
---------------------

``scontrol show topology`` prints the cluster default topology in Slurm's
format; name another topology to print it instead, and filter with
``unit=`` (a switch or block name) or ``node=`` (records containing every listed
node). As in Slurm, ``switch=``, ``block=`` and ``ring=`` also name a unit,
``nodes=`` is the same as ``node=``, and keys may be abbreviated (``n=``).
Unlike Slurm, which keeps the last value, giving a filter twice is an error.
For example:

.. code-block:: console

   $ scontrol show topology
   SwitchName=leaf0 Level=0 LinkSpeed=1 Nodes=gpu[001-016]
   SwitchName=leaf1 Level=0 LinkSpeed=1 Nodes=gpu[017-032]
   SwitchName=spine Level=1 LinkSpeed=1 Nodes=gpu[001-032] Switches=leaf[0-1]
   $ scontrol show topology rack node=gpu010
   BlockName=b1 BlockIndex=1 Nodes=gpu[009-016] BlockSize=8
   AggregatedBlock=b[0-1] BlockIndex=4 Nodes=gpu[001-016] BlockSize=16
   AggregatedBlock=b[0-3] BlockIndex=5 Nodes=gpu[001-032] BlockSize=32

As in Slurm, a switch's ``Nodes`` lists every node below it, ``LinkSpeed`` is
the configured value (``1`` when unset, and always for ``topology.yaml``), and
``BlockSize`` is the node count of a full block at that level.
``AggregatedBlock`` records are the higher ``block_sizes`` levels placement
uses: aligned runs of base blocks in file order. A flat topology prints
``No topology information available``. Without a topology file the legacy
configuration is shown as the topology ``default``. GPU fabric
membership is shown by ``scontrol topology show`` (see :doc:`fabric-observation`).

Job environment and REST
------------------------

As in Slurm, every job and step gets the address of the node it runs on in the
cluster default topology:

- ``SLURM_TOPOLOGY_ADDR`` (and ``SPUR_TOPOLOGY_ADDR``): in a tree, the node's
  switches level by level from the top, then the node, e.g.
  ``spine.leaf0.gpu001``; a level with several switches above the node (redundant
  uplinks) is a hostlist. In a block topology, ``b0.gpu001``. Otherwise the node
  name.
- ``SLURM_TOPOLOGY_ADDR_PATTERN``: what each part names, e.g.
  ``switch.switch.node``, ``block.node`` or ``node``.

``SLURM_JOB_SEGMENT_SIZE`` holds the segment size a batch job was placed with in
a block topology, from ``--segment`` or the ``def_segment_size`` of the partition
it runs in, and is unset when no segment applies. A step started after its node's ``spurd`` restarted gets no topology
address, rather than one inherited from another node.

The REST job object reports ``required_switches``, ``wait_for_switch``
(seconds), ``segment_size``, ``spread_segments``, ``consolidate_segments`` and
``exclusive_topo``; the partition object reports ``topology``,
``def_segment_size`` and ``exclusive_topo``. Unset values are ``null``.

Hostlist functions
------------------

Where the controller reads a node list, Slurm's topology hostlist functions can
stand in for node names, alone or mixed with ordinary hostlist entries:

- ``block{b1}`` and ``switch{leaf0}`` name every node in that block, or below
  that switch.
- ``blockwith{gpu010}`` and ``switchwith{gpu010}`` name every node in the block
  or leaf switch of that node.

They resolve against the cluster default topology, the counterpart of the
first topology Slurm uses, and, as in Slurm, ``block{}`` and ``switch{}`` both
accept any unit name. They work in ``--nodelist`` and ``--exclude`` (at
submission), ``scontrol update JobId=... ExcludeNodes=``, a partition's
``nodes`` (in ``spur.conf``, and with ``scontrol create`` or
``scontrol update PartitionName=``), and ``sinfo -n`` / ``scontrol show node``.

Functions resolve once, when the list is given: a job or partition keeps the
node names they expanded to, and later topology changes do not move it. A
partition in ``spur.conf`` resolves when the controller loads its
configuration, before any fabric is observed, so it cannot name discovered
blocks. An unknown unit or node, a flat default topology, or a unit with no
nodes is an error. ``scontrol update NodeName=`` does not accept functions.

Selecting a topology per partition
----------------------------------

A partition uses the cluster default topology unless it names another, as
Slurm's ``Topology=`` partition option does:

.. code-block:: toml

   [[partitions]]
   name = "gpu"
   nodes = "gpu[001-032]"
   topology = "rack"

or at runtime:

.. code-block:: console

   $ scontrol update PartitionName=gpu Topology=rack
   $ scontrol update PartitionName=gpu Topology=     # back to the cluster default
   $ scontrol show partition gpu | grep Topology
      Topology=rack

A block topology from the file applies to every job in the partition that could
use a block node, and a tree topology from the file to every multi-node job, as
described above. A ``flat`` topology opts a partition out:

.. code-block:: yaml

   - topology: none
     flat: true

.. code-block:: console

   $ scontrol update PartitionName=cpu Topology=none

The legacy ``default`` topology only affects jobs that ask for locality with
``--topology tree`` or ``--topology block``.

A partition can only name a topology that the running configuration defines.
``scontrol create`` and ``scontrol update`` reject an unknown name, and
``scontrol reconfigure`` is refused while a partition it keeps, including one
it cannot remove because jobs still run there, names a topology the new file
drops. A job submitted to several partitions is placed with the topology of
whichever partition it runs in.

The partition's topology name is stored in the Raft log, but the topology file
is not: on ``reconfigure`` each controller loads its own copy. A leader that
does not define a partition's topology, such as a follower whose copy of the
file was missing or stale when ``reconfigure`` ran, does not place that
partition's jobs with another topology. They wait, with a pending reason naming
the partition and the topology, and the leader logs a warning. Deploy the same
file to every controller before running ``reconfigure``; if one was missed,
install it there and run ``reconfigure`` again.

Legacy topology configuration
-----------------------------

Without ``[topology] file``, the ``plugin``, ``switches`` and ``block_size``
keys described in :doc:`configuration` build a single topology named
``default``. Its locality is only a hint that jobs opt into with
``--topology tree|block``, exactly as before.
Topologies from the legacy keys are never enforced.
