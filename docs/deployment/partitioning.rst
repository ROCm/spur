Partitioning
============

Partitions (Slurm's queues) group nodes so jobs can target a subset of the
cluster with ``-p/--partition``. A node joins a partition if it matches
**either** the partition's hostlist **or** its label selector. The two
mechanisms are independent and combine as a union, so you can mix them.

Label-Based Membership (Recommended)
-------------------------------------

A partition's ``selector`` is a set of ``key = value`` label pairs. A node
joins the partition when it carries **all** of those labels. Nodes declare
their own labels when the agent starts:

.. code-block:: bash

   spurd -D --controller http://10.44.0.1:6817 \
       --label pool=gpu --label rack=a

Repeat ``--label`` once per label to set several. The ``SPUR_NODE_LABELS``
environment variable sets a **single** label only (it is not comma-split), so
setting multiple labels requires repeated ``--label`` flags.

Define the partition by selector:

.. code-block:: toml

   [[partitions]]
   name = "gpu"
   selector = { pool = "gpu" }

Every node started with ``pool=gpu`` joins the ``gpu`` partition, regardless of
its hostname.

**Why this is the recommended approach:** partition membership is decoupled
from hostnames. Adding, replacing, renaming, or scaling nodes needs no change
to the controller config, the node simply advertises its labels on
registration. This suits dynamic or elastic clusters and heterogeneous
hardware, where grouping by role (``pool=gpu``, ``tier=spot``) is clearer and
more durable than enumerating hostnames.

Hostlist-Based Membership
-------------------------

A partition's ``nodes`` field is a Slurm-style hostlist pattern, matched by
exact hostname after expansion. It is **not** a regular expression.

.. code-block:: toml

   [[partitions]]
   name = "cpu"
   nodes = "cpu-node-[1-64]"

Supported forms:

- Bracket ranges and lists: ``node[001-003]``, ``node[1,3,5-7]``
- Comma-joined patterns: ``gpu[01-04],cpu[01-02]``

The special value ``ALL`` (case-insensitive) is not expanded; it short-circuits
to match every node.

Hostlists are convenient for small, static clusters with stable naming.

Combining Both
--------------

Set both fields on one partition and membership is the union: a node joins if
it matches the hostlist **or** the selector.

.. code-block:: toml

   [[partitions]]
   name = "mixed"
   nodes = "gpu-node-4"
   selector = { rack = "a" }

Here ``gpu-node-4`` joins via the hostlist, and every node labeled ``rack=a``
joins via the selector.

The same dual-path matching applies to ``[[nodes]]`` config blocks (which set
features and weight; see :doc:`native-host`), keyed by ``names`` (hostlist) or
``selector`` (labels).

.. _runtime-partitions:

Managing Partitions at Runtime
------------------------------

``scontrol`` creates, updates, and deletes partitions on a running controller
with Slurm's inline syntax:

.. code-block:: bash

   scontrol create PartitionName=gpu Nodes=gpu-node-[1-4] MaxTime=24:00:00 State=UP
   scontrol update PartitionName=gpu MaxTime=48:00:00 State=DRAIN
   scontrol delete PartitionName=gpu

The inline syntax sets hostlist membership only. For label-based membership use
the long-form subcommands, which take ``--selector`` as comma-separated
``key=value`` pairs:

.. code-block:: bash

   scontrol create-partition --name gpu --selector pool=gpu
   scontrol update-partition --name gpu --selector pool=gpu,rack=a
   scontrol delete-partition --name gpu

All three require the **Administrator** role (see
:ref:`privileged-operations`). ``delete`` refuses a partition that an unfinished
job still uses, or that a reservation is bound to with ``PartitionName=`` (see
:doc:`/admin-guide/reservations`; delete the reservation first). The error names
the lowest-numbered such job and its state:

.. code-block:: text

   partition 'cpu' in use by job 1042 (PENDING)

A job uses every partition in its ``--partition`` list, and the one it runs in,
until it reaches a final state (completed, failed, cancelled, timed out, node
failure, deadline, or out of memory). Pending, held, running, completing,
suspended, requeued, and preempted jobs all count. Cancel the job, move it with
``scontrol update JobId=<id> Partition=<other>``, or wait for it to finish.

This is stricter than Slurm in two places, because Spur does not rewrite a job's
partition list when a partition is deleted:

- A running job blocks every partition it listed, not just the one it runs in.
  Otherwise a requeue or preemption would send it back to pending with a name
  that no longer exists.
- A completing job still blocks deletion; Slurm treats it as finished.

``scontrol delete`` of the default partition is allowed and logs a warning; jobs
submitted without ``-p`` then go to the first remaining partition. ``scontrol requeue`` of a
finished job that names a deleted partition is refused with the missing name;
update the job's partition first.

When ``spur.conf`` drops a partition that an unfinished job uses,
``scontrol reconfigure`` keeps the partition, logs a warning naming the job, and
tries again on the next reconfigure. Slurm instead kills the running jobs in it,
and fails pending jobs left with no valid partition; Spur never ends a job
because of a config edit.

A pending job left behind by a deletion made before this check existed shows the
reason ``PartitionConfig`` and never starts. Free it with
``scontrol update JobId=<id> Partition=<existing>``, or cancel it.

A GPU partition can give GPU jobs a default number of CPUs per GPU with
``def_cpu_per_gpu`` (Slurm's ``DefCpuPerGPU``; see
:doc:`/admin-guide/configuration`). It applies, at submit, to GPU jobs that set
neither ``-c`` nor ``--cpus-per-gpu``. Set or change it at runtime with
``scontrol update partition``; ``DefCpuPerGPU=0`` clears it:

.. code-block:: bash

   scontrol update PartitionName=gpu DefCpuPerGPU=4
   scontrol update PartitionName=gpu DefCpuPerGPU=0   # clears it

Runtime changes are written to the controller's Raft log, so they replicate to
follower controllers and survive a restart. A partition deleted at runtime stays
deleted after a restart even if ``spur.conf`` still defines it. A restart does
not reliably apply ``[[partitions]]`` edits. Once the controller has taken a
Raft snapshot, a restart restores the partition table from that snapshot and
ignores ``[[partitions]]`` entirely, including partitions newly added to the
file. Before the first snapshot, runtime changes in the log are replayed on top
of the file. Use ``scontrol reconfigure`` to apply file edits.

``spur.conf`` is not rewritten. The next ``scontrol reconfigure`` makes the file
authoritative again: it overwrites runtime edits to partitions the file defines
(except a runtime ``PreemptExemptTime`` or ``GraceTime`` the file leaves
unset), recreates file
partitions deleted at runtime, and deletes runtime-created partitions the file
does not define unless they still have active jobs. Reservations bound to a
partition it deletes are deleted with it, unless one is used by a running job,
in which case the partition and its reservations are kept. Copy any runtime
change you want to keep into ``spur.conf`` before running
``scontrol reconfigure``.

Applying Config Changes
-----------------------

After editing ``spur.conf``, apply the changes to the running controller:

.. code-block:: bash

   scontrol reconfigure

``reconfigure`` re-reads ``spur.conf`` and makes the file authoritative:
runtime-only changes not reflected in the file are overwritten.

Partition changes apply immediately, and they are the only part of the file that
also replicates to follower controllers. Many other sections apply live too, but
some are read once at daemon startup and some are consumed by ``spurd`` on each
compute node — see :ref:`the configuration reference <reload-scope>` for the
per-field breakdown, the leader-only caveat, and the behaviour when a partition
being removed still has active jobs (drain it first).

Verifying Membership
--------------------

.. code-block:: bash

   # Nodes grouped by partition
   sinfo -o "%P %N"

   # Partitions each node belongs to
   sinfo -N -o "%N %P"

Sharing Nodes Between Partitions
--------------------------------

A node can belong to several partitions. To stop one partition from using up
resources another one depends on (for example, CPU jobs taking every core of a
GPU node), cap what each partition may use per node. See
:doc:`/admin-guide/partition-resource-limits`.
