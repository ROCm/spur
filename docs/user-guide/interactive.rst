Interactive & Parallel Jobs
===========================

Not every job is a batch script. Use ``spur run`` (Slurm ``srun``) to run a
command directly as a job or job step, ``spur alloc`` (Slurm ``salloc``) to get
an interactive shell on allocated resources, and ``spur attach`` (Slurm
``sattach``) to connect to a running job's input and output. This page covers
all three and how to request GPUs for them.

Run a Command — ``srun``
------------------------

``spur run`` (Slurm ``srun``) runs a command as a job and streams its output
live. It operates in two modes:

- **Standalone** — when run outside an allocation, it submits a new job, waits
  for the allocation, streams output from the node agent, and exits with the
  job's exit code. Ctrl-C cancels the job (see :ref:`interrupting-jobs`). After
  the allocation is granted, standalone ``srun`` (including ``--pty``) resolves
  the job owner from the controller for step, keepalive, and cancel RPCs, the
  same way ``srun`` does inside an ``salloc`` shell via ``SPUR_JOB_USER``.
- **Step mode** — when run inside an existing allocation (``SPUR_JOB_ID`` or
  ``SLURM_JOB_ID`` is set, as under ``salloc`` or in a batch script), it creates a
  *job step* against the parent allocation instead of submitting a new job.

Inside an allocation, a bare ``srun`` inherits the allocation's size
(``--ntasks``, ``--cpus-per-task``, nodes, partition, account, QOS), so it runs
at the allocation's scale unless you override on the command line.

If the command cannot start on a node, for example because its container image is
missing there, ``srun`` prints the reason and exits non-zero:

.. code-block:: text

   srun: node node1: container image '/images/train.sqsh' not found in [/var/spool/spur/images]. ...
   srun: step 42.0 failed with exit code 1

A step is named after the command line that created it. That name is stored
capped at 256 bytes, so a longer command line is truncated on a character
boundary and ends in ``...`` where ``scontrol show step`` prints it. The step
still runs the full command — only the displayed name is shortened.

Common options:

.. list-table::
   :header-rows: 1
   :widths: 26 10 64

   * - Long
     - Short
     - Description
   * - ``--nodes``
     - ``-N``
     - Number of nodes. Standalone default ``1``; a nested step inherits the
       allocation unless ``-N`` is typed.
   * - ``--ntasks``
     - ``-n``
     - Number of tasks. Standalone default ``1``; a nested step inherits
       ``SPUR_NTASKS`` / ``SLURM_NTASKS`` unless ``-n`` is typed.
   * - ``--cpus-per-task``
     - ``-c``
     - CPUs per task. Standalone default ``1``; a nested step inherits the
       job's unless ``-c`` is typed.
   * - ``--gres``
     -
     - Generic resources, e.g. ``gpu:8``.
   * - ``--gpus``
     - ``-G``
     - GPU shorthand, folded into ``gpu:<val>``.
   * - ``--gpu-bind``
     -
     - Per-task GPU binding: ``closest``, ``map_gpu:...``, ``mask_gpu:...``, or
       ``none``.
   * - ``--export``
     -
     - Which submission environment variables reach the step, using Slurm's
       grammar (``ALL``, ``NONE``, ``VAR1,VAR2``, ``VAR=value``,
       ``ALL,VAR=value``; ``ALL``/``NONE`` are case-insensitive). Under
       ``NONE``/list forms, ``SLURM_*``/``SPUR_*`` are kept, except credentials
       (``SPUR_AUTH_TOKEN``, ``SPUR_REGISTRY_PASSWORD``) unless named. Default
       ``ALL``; env default ``SPUR_EXPORT_ENV``, then ``SRUN_EXPORT_ENV``, then
       ``SLURM_EXPORT_ENV`` (set by ``sbatch --export``). Under ``NONE`` a step
       has no ``PATH``, so give the command's absolute path.
   * - ``--partition``
     - ``-p``
     - Partition to run in.
   * - ``--time``
     - ``-t``
     - Wall-clock limit, rounded up to a whole minute.
   * - ``--time-min``
     -
     - Shortest limit the job could do with. Recorded only, as for ``sbatch``
       (:doc:`submitting-jobs`).
   * - ``--pty``
     -
     - Allocate a pseudo-terminal (use with an interactive shell). Inside an
       existing allocation this runs as an interactive step: a single task on
       one node, started in the *job's* working directory. Your variables come
       from your shell, as ``--export`` selects, and what Spur decides for a job
       (its size, nodes and devices) from the job. In a job that runs in a
       container, or in another user's job, all of them come from the job.
       ``srun`` warns about the flags it must
       drop — ``--output``/``--error``/``--input``, the task-sizing flags,
       and ``--cpu-bind``/``--gpu-bind``/``--label``/``--mpi``. ``--chdir`` moves
       the srun prolog/epilog but not the terminal. ``--container-image`` *is*
       honored — the interactive shell runs inside the container (see
       :doc:`running-containers`).
   * - ``--label``
     - ``-l``
     - Prefix each output line with its task rank.
   * - ``--output``
     - ``-o``
     - File for stdout. ``%j`` expands to the job's ID, ``%x`` to its name and
       ``%u`` to its user. In a job of an array, ``%A`` expands to the array's ID
       and ``%a`` to the index. If ``-o`` is set but ``-e`` is not, stderr
       follows stdout.
   * - ``--error``
     - ``-e``
     - File for stderr.
   * - ``--immediate``
     - ``-I``
     - Give up if the resources are not available within one second, or within
       the seconds you give: ``--immediate=60`` or ``-I60``, without a space. See
       :ref:`immediate`.
   * - ``--jobid``
     -
     - Target a running job (use with ``--overlap``). The srun prolog and epilog
       run as for any other ``srun``.
   * - ``--overlap``
     -
     - Share resources with the targeted job's existing steps.

Environment variables can set many of these options too, for ``salloc`` as well:
see :ref:`submit-input-variables`.

Examples:

.. code-block:: bash

   srun -N2 -n16 --gres=gpu:8 hostname     # parallel command across 2 nodes
   spur run --pty bash                      # interactive shell on an allocated node
   srun -n4 python train.py
   srun --jobid 1024 --overlap rocm-smi     # run a command inside a running job

.. note::

   ``--jobid`` requires ``--overlap`` or ``SLURM_OVERLAP=1``; ``--jobid`` alone is
   an error.
   ``--input``/``-i`` is ignored in step mode.

Interactive Allocation — ``salloc``
------------------------------------

``spur alloc`` (Slurm ``salloc``) requests an interactive allocation, waits for
it to start, then spawns your ``$SHELL`` with the allocation environment
exported (``SPUR_JOB_ID``, ``SPUR_JOB_USER``, ``SPUR_NODELIST``,
``SPUR_NNODES``, ``SPUR_NTASKS``, ``SPUR_CPUS_PER_TASK``, the
partition/account/QOS variables, and their ``SLURM_*`` twins). When you exit the
shell, the allocation is released. To cancel it, see :ref:`interrupting-jobs`.

By default that shell runs on the host where you typed ``salloc``, not on the
allocated node, as in Slurm. Commands at its prompt run on the submit host
unless you launch them with ``srun``. To get a shell on the node instead, see
:ref:`salloc-interactive-step`.

The allocation records the directory and environment ``salloc`` was run from:
``SPUR_SUBMIT_DIR`` / ``SLURM_SUBMIT_DIR`` is that directory, and a shell on the
node (:ref:`salloc-interactive-step`) sees your variables, as with Slurm's
default ``--export=ALL``. ``$SPUR_AUTH_TOKEN`` and
``$SPUR_REGISTRY_PASSWORD`` are left out of the recorded environment.

When JWT authentication is enabled, ``salloc`` also passes ``$SPUR_AUTH_TOKEN``
(or ``~/.spur/token``) into the allocation shell so step commands can
authenticate to the controller. With ``[auth] plugin = "spur"``, the shell does
not inherit a bearer; each command mints a fresh credential from the local
socket. ``SPUR_JOB_USER`` records the job owner bound at submit time (for
example the JWT subject); ``srun`` inside the shell uses it when step RPCs run
without a token.

Inside that shell, ``srun`` runs as a job step. With no step-level ``-N`` or
``-w``, it uses the allocation's nodes and inherits the allocation's task count
(``SPUR_NTASKS`` / ``SLURM_NTASKS``). For **buffered** steps, ``-N``/``--nodes``
limits the step to that many allocated nodes without dropping that inherited
task count, and ``-w``/``--nodelist`` selects an exact subset of allocated
nodes. A step cannot request more nodes than its allocation.

``--pty`` does not follow those node-selection rules: it still ignores
``--nodes`` (one task on one node) and, with ``-w``, uses only the first listed
name.

.. _step-own-share:

A step's own share of the allocation
~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

By default every step shares the whole allocation on its nodes: all of the job's
CPUs, memory, GPUs and NICs. A buffered step can instead take a share of its own by
typing resource flags on its ``srun`` command line. Each one is enforced on the
step's own ``step_<n>`` cgroup, below the job's, so it can only narrow what the
job already holds:

.. list-table::
   :header-rows: 1
   :widths: 34 66

   * - Flag
     - What the step gets on each of its nodes
   * - ``--cpus-per-task`` / ``-c``
     - ``-c`` times its tasks on that node, held for the step. A step with GPUs
       of its own is pinned to that many of the job's cores, its GPUs' reserved
       cores first, then cores near its GPUs (``[cgroup] constrain_cores``);
       pinned steps never share a core. When too few of the job's cores are
       free near its GPUs, it still holds the count but falls back to running
       on the job's cpuset by count, not specific cores. A CPU-time cap
       (``cpu.max``) is added only with ``[cgroup] cpu_quota``, as for jobs.
       The thread-count variables (``OMP_NUM_THREADS``, ``MKL_NUM_THREADS``,
       ``OPENBLAS_NUM_THREADS``, ``VECLIB_MAXIMUM_THREADS``,
       ``NUMEXPR_NUM_THREADS``) follow the step's own CPU count on that node
       instead of the job's.
   * - ``--cpus-per-gpu``
     - That many CPUs for each of the step's GPUs on the node, held and pinned like
       ``-c``. Needs a GPU request on the step; not with ``-c``. The
       thread-count variables above follow this resolved CPU count too.
   * - ``--mem``, ``--mem-per-cpu``, ``--mem-per-gpu``
     - A memory cap, sized like a job's (``memory.max``/``memory.high``, and
       ``memory.swap.max`` when swap is constrained): per node, per step CPU, or
       per step GPU; at most one. It is held for the step. With ``oom_kill_job``
       on, going over it kills that step only (it ends ``OUT_OF_MEMORY``) and
       prints::

          srun: error: Detected an oom_kill event in StepId=<job>.<step>. Some of the step tasks have been OOM Killed.

       the job and its other steps keep running.
   * - ``--gpus-per-node``, ``--gres=gpu:N``, ``--gpus-per-task``, ``--gpus``
     - That many of the job's GPUs, kept from every other step that also asked
       for GPUs, and a device filter of the step's own that denies the rest.
       ``--gpus`` must split evenly across the step's nodes. ``0`` means no GPU
       at all. A type (``--gpus-per-node=mi300x:1``) takes only the job's GPUs of
       that type; a type the job holds none of is refused, naming the types it holds.
   * - ``--gres=nic:N``, ``--gres=vnic:N``
     - That many of the job's AI NICs of that kind on the node, nearest the
       step's GPUs, kept from every other step that also names devices. ``0``
       means none of that kind; a type (``nic:pollara400:1``) works as for GPUs.
       See :ref:`step-nics`.

A step that names a GPU or NIC kind (a GPU flag or a ``nic``/``vnic``
``--gres`` entry) gets only the GPU and NIC kinds it names, as in Slurm:
``--gpus=1`` alone gets no NICs, and ``--gres=nic:1`` alone gets no GPUs. Other
``--gres`` kinds are not carved per step and stay shared. Such a step also drops
the job's NIC variables (``NCCL_IB_HCA``, ``PCIDEVICE_*``, ``SPUR_JOB_NICS``)
from the environment it inherits, including values exported in the job script,
and gets only those of its own NICs.

Only flags typed on the command line count. The values an allocation exports
into its shell (``SPUR_CPUS_PER_TASK``, ``SPUR_MEM_PER_NODE``,
``SPUR_GPUS_PER_NODE``, and their ``SLURM_*`` twins) stay shared, so a plain
``srun`` keeps behaving as before. A step that types none of these flags shares
everything, exactly as above. A typed step that gives no CPU flag of its own
takes the job's ``-c`` (or ``--cpus-per-gpu`` when it asks for GPUs), as Slurm
does, which also sizes ``--mem-per-cpu``.

.. code-block:: bash

   salloc -N1 --gpus-per-node=8 --cpus-per-task=64 --mem=512G
   # ...inside the allocation shell: eight one-GPU steps, each with its own limits
   for i in $(seq 8); do
     srun -c 8 --mem=64G --gpus=1 ./serve.sh "$i" &
   done
   wait

What a step holds — CPUs, memory, GPUs and NICs — is kept from the job's other typed
steps until it ends, including across an ``spurd`` restart. A step whose share is
not free right now waits for one to end, printing Slurm's own messages while it
retries with a 1-second backoff that doubles up to a 10-second cap. Each delay
is randomly lengthened or shortened by up to 25% so parallel waiters don't
retry in lockstep::

   srun: Job <id> step creation temporarily disabled, retrying (Requested nodes are busy)
   srun: Job <id> step creation still disabled, retrying (Requested nodes are busy)

The first line prints once; the second at most every 60 seconds. ``srun``
keeps retrying until the step fits, the job ends or ``--immediate`` runs out
(:ref:`immediate`). A waiting step is closed
``CANCELLED`` if ``srun`` is interrupted (Ctrl-C) or terminated (``SIGTERM``,
``SIGHUP``) while it waits; ``srun`` then exits with 128 plus the signal
number. A ``SIGKILL`` cannot be caught, so a step left waiting that way stays
``RUNNING`` until the job itself ends. A request larger than the job's whole
share on a node is refused at once, without waiting.

A multi-node step waits as a whole: it starts only once every node has
claimed its share, and a node that is busy makes the whole step wait, not
just that one node. A node that loses its claim before launch (its ``spurd``
restarted, or the claim expired) fails the step at once instead of leaving
the other nodes running. The claim's lifetime is sized from the step's own
``dispatch_timeout_secs`` rather than a fixed value, so a slow node does not
expire a fast node's claim early.

``srun --overlap`` runs a step that holds nothing: it is limited by the flags it
types like any other step, but takes the first GPUs of the job (and the NICs
nearest them) whether other steps hold them or not, and never waits, as in Slurm.

Inside a step with GPUs of its own, the GPU runtimes can open no other GPU, so
they number the step's GPUs from ``0``. The same holds in every step of a job that
its device filter fences (see :ref:`gpu-isolation`).
``ROCR_VISIBLE_DEVICES``, ``CUDA_VISIBLE_DEVICES`` and ``GPU_DEVICE_ORDINAL``
follow that numbering there. ``SPUR_JOB_GPUS`` keeps the node's GPU ids, as
Slurm's ``SLURM_JOB_GPUS`` does, so a script can still tell which physical GPUs
the step holds; ``SPUR_LOCAL_GPUS`` lists the same GPUs, in the same order, as the
runtimes number them. ROCr numbers them in the order of their KFD topology nodes,
which is not always the order of the ids: a step on GPUs 1 and 2 can get
``SPUR_LOCAL_GPUS=1,0``.

The node refuses a step whose share it cannot enforce rather than run it with the
job's: ``spurd`` must run as root with ``[cgroup] enabled``, a memory cap also
needs ``constrain_ram_space`` or ``constrain_swap``, and GPUs or NICs need
``constrain_devices`` (see :doc:`/admin-guide/configuration`). A ``--pty`` step
always shares the whole job, so there is nothing to carve out: typed resource
flags are ignored with a warning, and the step runs on the job's CPUs, memory,
GPUs and NICs:

.. code-block:: text

   srun: warning: a --pty step runs with its job's CPUs, memory and devices; -c/--mem*/--cpus-per-gpu/--gres/--gpus* are ignored

``srun --jobid <id>`` (interactive attach) also always shares the whole job,
but refuses typed resource flags instead of ignoring them:

.. code-block:: text

   Error: srun --jobid attach shares the job's resources; drop -c/--mem*/--cpus-per-gpu/--gpus*/--gres

``srun`` also checks the controller's capabilities before sending a typed
step, and refuses client-side against a controller that predates this
release's step resources rather than let it silently ignore the carve-out:

.. code-block:: text

   Error: the controller does not support step resources (-c/--mem*/--cpus-per-gpu/--gpus*/--gres on a step); upgrade spurctld or run the step without them

A step that names NICs also needs a controller that supports them:

.. code-block:: text

   Error: the controller does not support NICs for a step (--gres=nic/vnic on a step); upgrade spurctld or run the step without them

.. note::

   A step that names devices reaches only its own GPUs and NICs, every other
   device allocated to the job, and the node's shared infrastructure devices.
   The filter
   governs opening a device: it does not stop two cooperating processes in
   different steps from handing an already-open descriptor to each other over a
   Unix socket. The controller refuses a typed step on a node whose ``spurd``
   predates step shares, with "upgrade spurd on <node>"; a job started before
   its node was upgraded cannot give a step GPUs of its own.

The ``-N``/``-n`` defaults of 1 apply when ``srun`` submits a **new** job, not
when it runs as a step inside ``salloc``/``sbatch``. Common options: ``--nodes``/
``-N``, ``--ntasks``/``-n``, ``--ntasks-per-node``, ``--cpus-per-task``/``-c``,
``--cpus-per-gpu``, ``--mem``, ``--mem-per-cpu``, ``--mem-per-gpu``,
``--time``/``-t``, ``--time-min``, ``--gres``, ``--gpus``/``-G``, typed GPU
requests (``--gpus-per-node``, ``--gpus-per-task``), ``--partition``/``-p``,
``--constraint``/``-C``, ``--nodelist``/``-w``, ``--exclude``/``-x``,
``--reservation``, and ``--exclusive``. Without ``--time`` an allocation gets one
hour, or its ``--time-min`` if that is longer.

Examples:

.. code-block:: bash

   salloc -N1 --gres=gpu:2 -t 2:00:00
   spur alloc --partition gpu --exclusive

``salloc`` also accepts ``--k8s``, ``--k8s-name``, and ``--k8s-control-plane``
to hold a Kubernetes cluster on the allocation. Such an allocation does not
set ``KUBECONFIG``; see :doc:`kubernetes-clusters`.

.. _salloc-interactive-step:

Shell on the Allocated Node
~~~~~~~~~~~~~~~~~~~~~~~~~~~

With ``--interactive-step``, or when the site sets ``[salloc]
use_interactive_step = true`` (see :ref:`salloc-config`), ``salloc`` starts your
``$SHELL`` as an interactive step on the allocation's first node (node 0, where
``SLURM_NODEID=0``) rather than locally. This is Slurm's
``LaunchParameters=use_interactive_step``. ``--no-interactive-step`` keeps the
shell local when the site default is on.

.. code-block:: bash

   salloc -N2 --interactive-step
   hostname                  # the allocation's node 0
   srun -N2 hostname         # a step across the whole allocation

Node 0 is the node the scheduler placed first, which is not always the first
name in the sorted ``NodeList`` that ``squeue`` shows.

The shell runs inside the job's cgroup, with your submission directory,
environment, and the allocation's ``SPUR_*`` / ``SLURM_*`` variables. It does
not hold any of the allocation's resources, so ``srun`` steps started from it
can use all of them. Once the shell is up, Ctrl-C goes to it like any other
keystroke. Until then (while the allocation is pending or the session is being
opened or reopened), Ctrl-C cancels the allocation as usual. Exiting the shell
releases the allocation, and ``salloc`` exits with the shell's exit code. If the
job ends first (time limit, ``scancel``), the node ends the shell and ``salloc``
exits.

The site default applies only when ``salloc``'s stdin is a terminal. A scripted
``salloc`` (``salloc <<EOF``, ``cmds | salloc``) keeps its shell local, because
a shell on the node never sees the end of piped input and would wait forever.
``--interactive-step`` still forces the node shell; piped input must then end
with an explicit ``exit``. The terminal you run ``salloc`` from still switches to
raw mode for the session, so a typed Ctrl-C does not interrupt it; send SIGINT
or SIGTERM to ``salloc`` (``kill``) to cancel the allocation instead.

Limitations:

- A node runs one interactive terminal per job at a time. While the ``salloc``
  shell is open on the first node, another ``srun --pty`` (nested, or
  ``srun --jobid <id> --overlap --pty`` from another terminal) on that node
  warns that a session is already active and is refused after about ten
  seconds of retries. Use ``-w`` to open it on another allocated node.
- Under JWT authentication the shell on the node does not inherit
  ``$SPUR_AUTH_TOKEN``, so ``srun`` from it reads ``~/.spur/token``, which must
  be readable on the node. ``[auth] plugin = "spur"`` needs no token.
- Nodes managed through Kubernetes do not support interactive terminals, so
  ``salloc`` reports the error and releases the allocation.
- The shell is the allocation's lifetime. If ``salloc`` cannot keep or regain
  its session (for example the first node's ``spurd`` is down for longer than
  ``salloc``'s reconnect attempts), it releases the allocation. With the shell
  on the submit host, losing an ``srun --pty`` costs only that terminal.

.. _immediate:

Limiting the Wait
-----------------

``srun`` and ``salloc`` wait for resources as long as it takes. With
``-I``/``--immediate`` they give up after one second, or after the seconds you
give:

.. code-block:: bash

   salloc -N2 --immediate=600     # give up if there are no nodes within ten minutes

A job that still waits in the queue by then is cancelled, and the command exits
with 1. Once a job has its nodes, preparing them may take longer than that.
Inside an allocation, ``srun --immediate`` limits how long a step waits for its
share of the job (see :ref:`step-own-share`), and the job goes on.

``--immediate=0`` waits as long as it takes, also in a shell that sets
``SALLOC_IMMEDIATE`` or ``SLURM_IMMEDIATE``.

.. _interrupting-jobs:

Interrupting ``srun`` and ``salloc``
------------------------------------

Ctrl-C (``SIGINT``), ``SIGTERM`` (``kill``, ``timeout``, a CI runner) and
``SIGHUP`` (a closed terminal) all end the command the same way:

- A job that the command submitted is cancelled, whether it still waits for nodes
  or already runs.
- Inside an allocation, and with ``--jobid``, ``srun`` stops its step on the
  nodes. The job goes on.

The command then exits with 128 plus the number of the signal, for example 130
for Ctrl-C. It waits up to ten seconds for the controller to confirm; a second
signal ends that. One Ctrl-C is enough, where Slurm's ``srun`` asks for a second
one within a second. In a ``--pty`` session and in the shell of ``salloc``, a
typed Ctrl-C belongs to that session or shell.

To let ``srun`` outlive your terminal, start it with ``nohup``, which keeps it
from seeing ``SIGHUP``. ``SIGKILL`` cannot be caught. A job that still waits when
its client is killed that way stays in the queue and takes its nodes when its
turn comes. Once it runs, it ends when the controller misses the client
(``inactive_limit_secs``).

``sbatch --wait`` cancels its job only on Ctrl-C. Any other signal ends the wait
and leaves the job alone.

Attach to a Running Job — ``sattach``
-------------------------------------

``spur attach`` (Slurm ``sattach``) connects to a running job's I/O. The
positional argument is ``JOB_ID`` or ``JOB_ID.STEP_ID``; the step-id component is
accepted, but only the job id is used to route the attach. By default it opens a
full interactive raw-mode terminal attached through the node agent. Attach RPCs
use the job owner from ``SPUR_JOB_USER`` (when set), the controller job record, or
the local login name, matching step-mode ``srun`` under JWT authentication.

.. list-table::
   :header-rows: 1
   :widths: 30 70

   * - Option
     - Description
   * - ``--output <stdout|stderr>``
     - Which stream to attach to. Default ``stdout``.
   * - ``--output-only``
     - Stream output one-way instead of an interactive terminal.

.. code-block:: bash

   sattach 1024
   sattach 1024 --output-only --output stderr

Standalone ``srun --pty`` Lifecycle
-----------------------------------

A standalone ``srun --pty`` shell is the job's workload. When that shell exits,
the node reports it and the controller finishes the job with the shell's exit
code: ``COMPLETED`` on ``0`` and ``FAILED`` otherwise, ``TIMEOUT`` if the
shell was killed at its time limit or by the ``InactiveLimit`` reaper, and
``OUT_OF_MEMORY`` if the kernel OOM killer took it. A signal death reports
``128 + signal``, so a hangup is ``129``.
This does not depend on the ``srun`` client: if the client is lost (``kill -9``,
a crashed login host), the shell's exit still ends the job within seconds
rather than leaving the allocation in ``RUNNING``. A live client reports the
exit too; whichever report arrives first finishes the job and the other is a
no-op. ``srun`` marks its shell's step for the controller when it opens the
session, so a job started by an ``srun`` from an earlier release still ends
only when that client reports the exit.

Two cases behave differently, by design:

- ``salloc``: exiting an attached ``srun --pty`` closes only that step. The
  allocation stays until you exit the ``salloc`` shell, or until its client has
  been gone past ``InactiveLimit`` (see :ref:`inactive-limit`).
- ``srun --jobid <id> --pty``, an extra session in the job, even one attached
  while the job was still pending: when its shell exits, the job keeps
  running.

If the client is gone *and* the shell keeps running (for example a shell that
ignores the hangup), the ``InactiveLimit`` reaper reclaims the allocation once
the client has been silent past the limit (see :ref:`inactive-limit`). With
``inactive_limit_secs = 0`` the job runs until its time limit.

.. _srun-controller-restart:

Surviving a Controller Restart
------------------------------

``srun``, ``salloc`` and ``sbatch --wait`` keep waiting for their job while no
controller answers, and say so once. If one answers but refuses to show the job,
they stop, and ``srun`` and ``salloc`` cancel it. When the shell or command ends,
they try for up to ten seconds to give the job back.

Buffered ``srun`` steps, including steps inside ``sbatch`` scripts and
multi-node ``mpirun`` daemon placement, survive a controller restart while
their allocation remains active. ``srun`` makes up to 30 attempts to reach the
controller with a two-second backoff (roughly a minute, plus connection and RPC
time). Agents join an existing step rather than launching it again.

If completion was already recorded, the controller returns its recorded exit
code and attempts to retrieve the original output from the agents, allowing
up to ten seconds per agent in parallel. Settled agent completion records are
retained for up to ten minutes, subject to capacity limits, and output replay
also requires the agent's spool files. An agent restart can recover completion
from its retained on-disk record.

If an output fetch fails, the recorded exit code and any output returned by
other agents are preserved. ``srun`` reports each unavailable node on standard error
as ``srun: output from <node> is no longer available``. Authorization failures
still reject the request. Once the client exhausts its reconnect attempts, it
exits with an error; the payload can remain running until it finishes or is
cancelled with ``scancel``.

These diagnostics are displayed even when workload output was streamed live
or redirected with ``--output`` or ``--error``. They require an updated client
and controller; older clients still receive the recorded exit code and available
workload output.

Surviving an Agent Restart
--------------------------

Work is supervised by a process that outlives the node agent, so an
administrator restarting or upgrading ``spurd`` does not kill it. An allocation
stays held, a running ``srun`` step keeps running and still reports its exit
status. A terminal is the exception: the allocation and its supervisors survive,
but a terminal already open inside it ends, and you reconnect by running
``srun --pty`` again. A step that *finishes* while the agent is down is covered
too: its supervisor records the exit durably, that record is kept for ten
minutes after the step settles, and the restarted agent answers the waiting
caller with the exit and the step's output instead of reporting the step as
lost. Any number of restarts inside that window are covered; a caller that only
comes back after it is still told the step is unknown. A session that nothing
can ever settle — one whose supervisor was killed before it recorded an exit —
is kept for a day and then swept.

If an interactive terminal's command exits before the agent takes its
pseudo-terminal master, the supervisor keeps serving for up to ten seconds
so the agent can finish attaching. Taking the master or requesting teardown
ends this grace early; the supervisor records the exit after the grace ends.
This is separate from the ten-minute retention of a finished step's recorded
result.

One case is not covered: a step given its own ``--container-image``. It ends
when the agent stops, and leaves its unpacked rootfs behind. A standalone
``srun --pty`` that allocates its own job loses the job as well: ``srun``
cancels the job it created as soon as its connection drops. Take an allocation
first and run ``srun --pty`` inside it, so a restart costs you the terminal
rather than the work:

.. code-block:: bash

   salloc -N1
   srun --pty bash     # inside the allocation shell

Requesting GPUs
---------------

``srun``, ``salloc``, and batch jobs all request GPUs the same way:

.. code-block:: bash

   srun --gres=gpu:2 python infer.py         # 2 GPUs of any type
   srun --gres=gpu:mi300x:8 python train.py  # 8 GPUs of a specific type
   srun -G 4 python infer.py                 # -G shorthand
   salloc --gres=gpu:2 -t 1:00:00

When GPUs are allocated, the job sees them through several variables, each set to
the allocated device ordinals so GPU runtimes find the right devices:

.. list-table::
   :header-rows: 1
   :widths: 34 66

   * - Variable
     - Meaning
   * - ``ROCR_VISIBLE_DEVICES``
     - Allocated GPU ordinals. Where a device filter fences the job, as under a
       root ``spurd``, ROCr can open only the job's GPUs and numbers them from
       zero, so there this holds those local numbers instead (see
       ``SPUR_LOCAL_GPUS``).
   * - ``CUDA_VISIBLE_DEVICES``
     - Allocated GPU ordinals.
   * - ``GPU_DEVICE_ORDINAL``
     - Allocated GPU ordinals.
   * - ``HIP_VISIBLE_DEVICES``
     - ``0``, ``0,1``, and so on. ROCr has already narrowed and renumbered the
       devices by the time HIP reads this, so it counts from zero rather than
       repeating the ordinals above.
   * - ``SPUR_JOB_GPUS``
     - Allocated GPU ordinals (Spur-native).

Under ``srun``, ``--gpu-bind`` adjusts the visible set per task —
``--gpu-bind=closest`` binds each task to its nearest GPU, and
``map_gpu:...``/``mask_gpu:...`` set an explicit per-task mapping or mask.

Inside an allocation, a step that asks for a GPU count takes those GPUs for itself
and sees them numbered from ``0``; see :ref:`step-own-share`.

See Also
--------

- :doc:`submitting-jobs`
- :doc:`monitoring-jobs`
