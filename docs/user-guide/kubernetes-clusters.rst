Kubernetes Clusters as Jobs
===========================

You can run a Kubernetes cluster as a Spur job. Submit it with ``sbatch --k8s``
(or ``salloc --k8s``). Spur schedules it like any other job, brings up a
`k0s <https://k0sproject.io>`_ cluster on exactly the nodes the job receives,
runs your script against that cluster, and destroys the cluster when the job
ends for any reason.

Before you submit, you need:

- A site where an administrator has enabled cluster jobs. See
  :ref:`k8s-job-admin`.
- The Operator or Administrator role. Spur refuses a cluster job from anyone
  else. See :doc:`/admin-guide/rbac`.
- Whole nodes. A cluster job must use ``--exclusive``.
- ``spurd`` running as root on every node of the job. If a node's agent is not
  root (or is too old), the job stays pending with a reason that names the
  node, for as long as that holds, and it starts by itself once an
  administrator fixes the agent. The scheduler does not steer clear of such
  nodes; see :ref:`k8s-job-admin` for how to keep a job off them.
- ``kubectl``, to use the cluster. Your script runs on the job's nodes. To use the
  cluster from another machine, that machine must reach the control-plane node
  on port 6443.

.. warning::

   The owner of a cluster job has **root on every node of the cluster**. k0s
   runs on each node as a systemd unit, as the host's root user, on the host
   network, and the owner receives the cluster's admin kubeconfig. A workload
   that mounts the host filesystem or runs privileged is root on that node.
   Spur limits who may submit a cluster job for this reason. Do not run a
   cluster job for anyone you would not give root on those nodes.

Submit a cluster
----------------

.. code-block:: bash

   sbatch --k8s --k8s-name dev -N 3 --exclusive --time=2:00:00

With no script, the job only keeps the cluster up until you run ``scancel`` or
the time limit passes. Give a script, a ``--wrap`` command, or a piped script
to run something against the cluster; it starts once the cluster is up.

When standard input is not a terminal (under ``ssh host ...``, in CI, or in a
wrapper script), ``sbatch`` reads the script from it and waits. To submit with
no script from there, close standard input:

.. code-block:: bash

   sbatch --k8s --k8s-name dev -N 3 --exclusive --time=2:00:00 </dev/null

.. list-table::
   :header-rows: 1
   :widths: 30 70

   * - Option
     - Meaning
   * - ``--k8s[=k0s]``
     - Run this job as a Kubernetes cluster. ``k0s`` is the only distribution
       and the default. The value needs ``=``: write ``--k8s=k0s``, because
       ``--k8s k0s`` makes ``sbatch`` read ``k0s`` as the script name.
   * - ``--k8s-name <NAME>``
     - The cluster's name. Required with ``--k8s``. It is a DNS label: 1 to 63
       lowercase letters, digits, and ``-``, not starting or ending with ``-``,
       and not only digits (a name of only digits would look like a job ID).
       You use it in ``spur k8s kubeconfig <NAME>``.
   * - ``--k8s-control-plane <N>``
     - How many of the job's nodes are control-plane nodes: 1, 3, or 5.
       Default 1. It cannot exceed the job's node count.

A cluster job gets one node per task. If you give ``-n``/``--ntasks``, it must be
at least the node count ``-N`` unless ``--ntasks-per-node`` is also given;
otherwise ``sbatch`` and ``salloc`` refuse the job and ask you to drop ``-n`` or
raise it.

``salloc`` accepts the same three options. ``--k8s-name`` and
``--k8s-control-plane`` without ``--k8s`` are errors.

Spur refuses the submission, with a message that says what to change, when:

- ``--exclusive`` is missing.
- ``--requeue`` is given. A cluster job is never requeued.
- The job is a job array, a heterogeneous job, or uses a container image.
- A job that has not ended already uses the cluster name.
- Another cluster job is being submitted at that moment. Retry shortly.
- Cluster jobs are not enabled on the controller, or you are not an Operator or
  Administrator.

Script and directives
~~~~~~~~~~~~~~~~~~~~~

- A script file, ``--wrap`` command, or script piped on standard input runs once
  the cluster is up. If the piped input is empty, the job just keeps the
  cluster up.
- ``#SBATCH --k8s``, ``#SBATCH --k8s-name=NAME``, and
  ``#SBATCH --k8s-control-plane=N`` work in a script file. Directives are not
  read from a script piped on standard input.
- ``sbatch`` parses options placed after the script name. If your script takes
  its own ``--k8s...`` arguments, put ``--`` before them:
  ``sbatch --k8s --k8s-name dev -N 3 --exclusive job.sh -- --k8s-mode fast``.

Node roles
~~~~~~~~~~

The first ``--k8s-control-plane`` nodes of the allocation are control-plane
nodes. The rest are workers. In a cluster of more than one node the
control-plane nodes run no pods, as with ``spur k8s up``. A one-node cluster is
control plane and worker in one.

So ``-N 4 --k8s-control-plane 1`` gives one control-plane node and three
workers. ``-N 3 --k8s-control-plane 3`` gives a cluster with no worker, which
cannot run your pods.

While the cluster runs
----------------------

The job is ``RUNNING`` from the moment its nodes are allocated. Bringing up the
cluster takes time (a node that has no k0s downloads it first), and that time
counts against the job's time limit.

Your script starts only after every node has joined. A control-plane node of a
cluster with more than one node has joined when its k0s component is active. A
worker node, and the node of a one-node cluster, has joined when the cluster's
API lists it as Ready. If that does not happen within the provisioning timeout
(10 minutes by default; the administrator sets
``cluster.k8s_provisioning_timeout_secs``), the job ends ``FAILED``. When the
timeout passes, the reason names the nodes that did not join, each followed by
its last start error when one was recorded. If the cluster degrades before the
timeout, the reason says that instead. ``scontrol show job`` prints the full
reason as ``Reason=``; ``sacct`` shows only a generic one.

Your script runs once, on the first node of the job, which is the cluster's first
control-plane node. The other nodes hold their share of the allocation while the
cluster runs. An explicit ``--script-placement`` is honoured, so
``--script-placement all-nodes`` runs the script on every node, and so is a
``[controller] script_placement`` other than ``auto`` that the administrator
configured.

Your script's environment
~~~~~~~~~~~~~~~~~~~~~~~~~

.. list-table::
   :header-rows: 1
   :widths: 25 75

   * - Variable
     - Value
   * - ``KUBECONFIG``
     - ``/run/spur/k8s/<job id>/kubeconfig``. An admin kubeconfig, installed on
       every node of the job and readable only by the job's user. It is removed
       with the cluster. This replaces any ``KUBECONFIG`` you set.
   * - ``SPUR_K8S_NAME``
     - The cluster's name.
   * - ``SPUR_K8S_API``
     - ``https://<first control-plane node>:6443``.

An interactive ``salloc`` allocation gets none of these. Fetch the kubeconfig
with ``spur k8s kubeconfig``, below.

Inspect the cluster
~~~~~~~~~~~~~~~~~~~

``squeue`` marks a cluster job by adding ``K8S_CLUSTER`` and ``K8S_PHASE``
columns whenever one of the listed jobs is a cluster job. The check runs after
the filters and your read scope, so a queue that holds a cluster job you do not
see does not change the columns. The nodes are in ``NODELIST``:

.. code-block:: text

                JOBID PARTITION     NAME     USER ST       TIME  NODES NODELIST(REASON)     K8S_CLUSTER          K8S_PHASE
                   41       gpu  dev-job    alice  R       5:02      3 gpu[01-03]           dev                  ready

Without ``-h``, the last column of a plain ``squeue`` line for a cluster job
is the phase. ``squeue -h`` keeps the plain columns, and scripts should select
columns with ``-o`` or ``-O``.

``squeue --k8s`` lists only cluster jobs and adds ``K8S_CONTROL_PLANE``. It
combines with the other filters, such as ``--me``:

.. code-block:: text

   $ squeue --k8s --me
                JOBID PARTITION     NAME     USER ST       TIME  NODES K8S_CLUSTER          K8S_PHASE    K8S_CONTROL_PLANE    NODELIST(REASON)
                   41       gpu  dev-job    alice  R       5:02      3 dev                  ready        gpu01                gpu[01-03]

``K8S_PHASE`` shows ``-`` until the controller reports one. The columns are also
available as ``-O`` fields (``K8sCluster``, ``K8sPhase``, ``K8sControlPlane``,
``K8sApi``); see :ref:`squeue-k8s`.

``scontrol show job`` adds a line for a cluster job:

.. code-block:: text

   K8sCluster=dev K8sDistro=k0s K8sPhase=ready K8sControlPlane=gpu01 K8sApi=https://192.0.2.11:6443

``K8sPhase`` is ``provisioning``, ``ready``, ``degraded``, or ``down``. It and
the fields after it read ``(null)`` until the cluster exists. ``ready`` means
the k0s components are active. The phase can trail the cluster by up to the
controller's 30-second reconcile interval, so your script can start while it
still reads ``provisioning``. Your script starting is what tells you that
every node has joined.

``spur k8s status <job id | cluster name>`` shows the phase and each node's
role and state, and, while the job is alive, a node's last start error.
Anyone who can see the job can run it.

``spur k8s kubeconfig <job id | cluster name>`` prints the cluster's admin
kubeconfig to standard output. Redirect it to a file. Only the job's owner and
Spur Administrators may fetch it. Fetching is refused while the cluster is
being torn down, and fails with an "unavailable" error while the control plane
is still coming up; retry. ``--user`` and ``--admin`` do not apply to a job's
cluster. With no argument, both commands still refer to the ``spur k8s up``
cluster.

.. note::

   Without verified identities (``[auth] mode`` of ``permissive`` or
   ``disabled``) the controller serves a job cluster's kubeconfig only when
   ``[cluster] allow_admin_kubeconfig = true``, because the caller's name is
   then only a claim. See :doc:`/deployment/managed-kubernetes`.

Resource limits
---------------

The cluster may use what your job was allocated on each node, and no more.
Because a cluster job is exclusive, that is every CPU the administrator has not
set aside for node services and the node's schedulable memory. The limit covers
the whole cluster on that node: Kubernetes itself and every pod, including
privileged pods. For people who look, the node holds them in a systemd slice
named ``spurk8s_<job id>.slice``.

- **CPUs.** The cluster runs only on the CPUs your job was allocated on that
  node.
- **Memory.** The cluster may use at most your job's memory on that node. The
  limit is hard, and the cluster cannot use swap. A pod that allocates past it
  is killed for running out of memory, and the node and the rest of the cluster
  keep running. Memory is always limited for a cluster job, even where the
  administrator has turned memory limits off for ordinary jobs
  (``constrain_ram_space = false``). The limit is never more than the memory
  the node can give jobs, even if the administrator allows jobs to exceed their
  request (``allowed_ram_percent`` above 100).
- **A request that is too small is refused.** If you ask for memory with
  ``--mem``, the job is refused at submit when the limit it gives each node
  cannot hold Kubernetes: more than 1792 MiB is needed on a one-node cluster
  and more than 768 MiB on a worker. The message names the minimum. A request
  made with ``--mem-per-cpu`` or ``--mem-per-gpu``, or no request, is not
  checked at submit; a node whose allocation is too small then fails at start.
  A node that only runs the control plane (in a cluster of more than one node)
  has no minimum, so a small ``--mem`` can leave too little for the control
  plane, and the job then fails at the provisioning timeout. Request at least
  2 GiB per node.
- **Kubernetes sees the allocation.** ``kubectl describe node`` shows the
  allocation as the node's ``Allocatable``, so the scheduler places pods within
  it. ``Capacity`` still shows the whole machine. On each node part of the
  allocation's memory is held back for Kubernetes itself: 512 MiB on a worker
  and 1536 MiB on a one-node cluster. ``Allocatable`` is lower than the
  allocation by that much plus the usual 100 MiB eviction margin. A pod that
  outgrows what is left is evicted or killed.
- **Your script is limited separately.** The job script runs in the job's own
  cgroup under the same numbers, so the script and the cluster do not share one
  budget: each may reach the limit. Together they can use up to twice the job's
  memory on a node. A single shared limit is planned.

A cluster that was started before the Spur version that added these limits is
not limited, and stays that way until its job ends. Cancel the job and submit
it again to get the limits.

Not limited: disk I/O, network bandwidth, and devices (an exclusive job holds
every device of its nodes, so a pod can use any of them). The number of
processes is not limited either. You have root on the nodes, so the limit keeps
a cluster within its allocation and is not a security boundary against you.

The cluster from ``spur k8s up`` is not limited this way.

Worked example
--------------

Write ``smoke.sh``:

.. code-block:: bash

   #!/bin/bash
   #SBATCH --job-name=dev-cluster
   #SBATCH --k8s
   #SBATCH --k8s-name=dev
   #SBATCH --nodes=3
   #SBATCH --exclusive
   #SBATCH --time=01:00:00

   kubectl get nodes -o wide
   kubectl create deployment web --image=nginx
   kubectl rollout status deployment/web --timeout=300s
   kubectl get pods -o wide

Submit it, and watch it come up:

.. code-block:: bash

   sbatch smoke.sh
   squeue --me
   scontrol show job <job id> | grep K8s
   spur k8s status dev

The script reads ``$KUBECONFIG``, so ``kubectl`` needs no further setup. With
``-N 3`` and the default one control-plane node, the cluster has two workers.

To use the cluster from your own shell while the job runs, fetch its kubeconfig
and point ``kubectl`` at it from a machine that can reach the control-plane
node on port 6443:

.. code-block:: bash

   spur k8s kubeconfig dev > dev.conf
   KUBECONFIG=$PWD/dev.conf kubectl get nodes

When the script exits, the job ends and Spur tears the cluster down. To end it
earlier, or to end a job with no script:

.. code-block:: bash

   scancel <job id>

To keep a cluster up for interactive use instead, submit with no script and a
time limit, then fetch the kubeconfig as above:

.. code-block:: bash

   sbatch --k8s --k8s-name dev -N 3 --exclusive --time=8:00:00 </dev/null

When the cluster ends
---------------------

Spur destroys the cluster (k0s is stopped and reset on every node of the job,
which deletes its etcd data, images, and certificates) when:

- the script exits,
- you run ``scancel``,
- the job reaches its time limit,
- the job is preempted, or
- any node of the job is lost.

Nothing in the cluster survives. Use a QOS that cannot be preempted for a
cluster that must not be destroyed.

A node returns to the pool only after k0s is stopped and its cluster data is
removed; see :ref:`k8s-job-nodes-after`. ``sinfo`` can show a node ``idle``
while its k0s is still being stopped. A job pinned to that node shows
``Reserved for Kubernetes cluster`` as its reason until the node returns.

A cluster job is never requeued or suspended. ``scontrol requeue`` and
``scontrol suspend`` are refused. A preemption that would requeue the job
cancels it instead. Under suspend-mode preemption a cluster job is not
preempted and keeps running. The job that preempts a cluster job starts only
after the cluster's teardown on those nodes has finished, and it does not
preempt other jobs in the meantime. A cluster job is not forwarded to
federation peers.

Beside ``spur k8s up``
----------------------

A cluster job and the cluster from ``spur k8s up`` can exist at the same time
on different nodes. ``spur k8s down`` does not affect a job's cluster. See
:ref:`k8s-job-admin` for how the two share nodes.

Limitations
-----------

- A running cluster cannot grow or shrink. Submit a new job with the node
  count you need.
- Nodes must be exclusive. A cluster cannot run on shared nodes.
- k0s is the only distribution.
- ``squeue --k8s`` lists the clusters, including pending cluster jobs that have
  no cluster yet. No command deletes a cluster other than ``scancel``.
- A node that still holds Kubernetes data from another cluster cannot start a
  cluster job, and the job fails at the provisioning timeout. An administrator
  must clear the node; see :ref:`k8s-job-admin`.
- ``spur k8s add-nodes`` and ``remove-nodes`` apply only to the ``spur k8s up``
  cluster.
- A cluster job cannot be a job array or heterogeneous job, use a container
  image, or be requeued.
