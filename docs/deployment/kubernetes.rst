Kubernetes Deployment
=====================

Deploy Spur on an existing Kubernetes cluster. The controller runs as a StatefulSet with Raft consensus, and compute nodes are managed by the ``spur-k8s-operator``.

Prerequisites
-------------

- Kubernetes cluster with ``kubectl`` configured

Build and load container images:

.. code-block:: bash

   # Build
   docker build --target runtime -t spur:<tag> .

   # Load onto each node (if not using a registry)
   docker save spur:<tag> -o spur.tar
   # SCP to each node, then:
   sudo ctr -n k8s.io images import spur.tar

Components
----------

- **spurctld** — Controller. Runs as a StatefulSet with Raft consensus for high availability. Handles accounting (backed by PostgreSQL via ``accounting.database_url``) and serves the Slurm-compatible REST API on port 6820.
- **spurd** — Node agent. Runs on each compute node (DaemonSet or Deployment).
- **spur-k8s-operator** — Watches ``SpurJob`` custom resources and submits them to the controller.

Example manifests for production-style deployment live in ``examples/k8s/``.

Deploy
------

.. note::

   Before applying, review the manifests and update namespaces, image names/tags, resource limits, and storage classes to match your environment. Ensure the ``--controller`` argument in ``spurd.yaml`` includes the ``http://`` scheme (e.g. ``http://spurctld-client.spur.svc.cluster.local:6817``).

.. warning::

   **Set the final replica count of** ``spurctld`` **before the first apply.** It cannot
   be raised later. Each new StatefulSet ordinal starts with an empty volume from
   ``volumeClaimTemplates``. An empty replica that finds a running cluster which does not
   list it does not form a second Raft cluster: it waits, logs a warning and stays not
   ready. If the count was raised by mistake, scale the StatefulSet back right away. To
   change the count, rebuild every controller from empty volumes and set
   ``controller.first_job_id`` above the highest job id in accounting.

   Only the first ``controller.peers`` entry creates the cluster, so that entry must be
   ``spurctld-0`` and it must be up for the first start. The other replicas wait until it
   leads.

Apply manifests in order:

.. code-block:: bash

   kubectl apply -f examples/k8s/namespace.yaml
   kubectl apply -f examples/k8s/rbac.yaml
   kubectl apply -f examples/k8s/spurjob-crd.yaml

``spurctld`` reads ``spur.conf`` from a Secret, because the file carries the
accounting database password. Fill in ``database_url`` in
``examples/k8s/spur.conf`` and build the Secret from it before you apply the
controller:

.. code-block:: bash

   kubectl create secret generic spur-config \
     --from-file=spur.conf=examples/k8s/spur.conf -n spur

.. code-block:: bash

   kubectl apply -f examples/k8s/spurctld.yaml
   kubectl apply -f examples/k8s/spurd.yaml
   kubectl apply -f examples/k8s/operator.yaml
   kubectl apply -f examples/k8s/pdb.yaml

Controller Services and probes
~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

``spurctld.yaml`` creates two Services for the same Pods:

- ``spurctld`` is headless and is for Raft peer discovery only. It sets
  ``publishNotReadyAddresses: true``: the replicas must resolve each other to
  elect a leader, and readiness waits for that leader, so without it a cold
  start never finishes. Because of this setting it also returns replicas that
  are not ready.
- ``spurctld-client`` honours readiness. Point every client at it: ``spurd``
  (``--controller``), the operator (``--controller-addr``) and the CLI.

The probes are HTTP on port ``6823``: ``/livez`` for liveness and ``/readyz``
for readiness. ``/readyz`` fails while a replica knows no leader, and on a
leader that has lost its quorum, so ``spurctld-client`` sends no traffic to a
replica that cannot answer. See :doc:`/user-guide/monitoring-jobs` for what
each route checks.

Configuration
-------------

``examples/k8s/spur.conf`` is the controller configuration. The controllers
run with the Secret ``spur-config`` that you build from it. The whole file goes
into the Secret, not only the password: the configuration loader reads one TOML
file and has no separate source for ``accounting.database_url`` or
``auth.jwt_key``. A cluster with no accounting and no ``auth.jwt_key`` can hold
the same file in a ConfigMap instead, built with
``kubectl create configmap --from-file``. The file sets:

.. code-block:: toml

   cluster_name = "spur-k8s"

   [controller]
   peers = [
     "spurctld-0.spurctld.spur.svc.cluster.local:6821",
     "spurctld-1.spurctld.spur.svc.cluster.local:6821",
     "spurctld-2.spurctld.spur.svc.cluster.local:6821",
   ]

   [scheduler]
   interval_secs = 2
   plugin = "backfill"

   [[partitions]]
   name = "default"
   state = "UP"
   default = true

Raft peers use StatefulSet DNS names. The node ID is auto-derived from each pod's
position in ``peers`` by matching the pod hostname (e.g. ``spurctld-0``) against
each entry's host part, so ``controller.node_id`` never needs to be set. Each
pod's hostname must correspond to its own ``peers`` entry.

Resolution precedence is: explicit ``controller.node_id`` -> position in
``peers`` -> hostname ordinal. An explicit id is any positive number. A derived
id must match a peer entry, or be the next ordinal of the same StatefulSet as a
peer (``spurctld-3`` with three peers is node 4, a replica that waits to be
added to the cluster), or, when every peer is an IP address, fall within
``1..=len(peers)``. Any other derived id, including a hostname that matches more
than one entry, makes the controller fail fast at startup rather than join with
a wrong ID.

Adjust partition definitions to match your cluster hardware. Once the controller
is running, ``scontrol reconfigure`` applies many sections live, while others
need a controller or agent restart — see
:ref:`the configuration reference <reload-scope>` for the per-field breakdown.
``reconfigure`` runs on the Raft leader only — followers keep their startup
config until restarted, at which point they re-read this same Secret and
converge. To roll all controllers onto an updated Secret, restart the
StatefulSet pods.

Pod security
------------

``spurctld`` and ``spur-k8s-operator`` run under a restricted security context in
``examples/k8s/``. Both pods:

- run as the image's non-root ``spur`` user (UID and GID ``10001``), with
  ``runAsNonRoot: true``;
- use the ``RuntimeDefault`` seccomp profile;
- drop all Linux capabilities and disallow privilege escalation;
- run with a read-only root filesystem.

This meets the Kubernetes ``restricted`` Pod Security Standard.

Both pods pin the image to a released tag (``rocm/spur:<version>``) and declare
CPU and memory requests and limits. The defaults suit a lightly loaded cluster;
raise them to match your scheduling load.

Each pod gets a small writable ``emptyDir`` at ``/tmp``. ``spurctld`` keeps all
of its state, including the Raft log, in its ``--state-dir`` (default
``/var/spool/spur``), which is mounted from each pod's ``spool`` persistent
volume claim. ``runAsUser`` and ``runAsGroup`` must match the user that owns the
files in the image, so change them (and ``fsGroup`` on ``spurctld``) if you build
an image with a different user. If you add a component that writes outside
``/tmp`` or the ``--state-dir`` volume, mount a volume for that path.

.. warning::

   The image user moved from UID/GID ``1001`` to ``10001`` to stay clear of
   real host accounts. Whether an existing ``spool`` PVC migrates on upgrade
   depends on the storage backend:

   - Storage that honors ``fsGroup`` (most CSI drivers, e.g. EBS or Ceph RBD)
     re-groups the volume to the new ``fsGroup`` on the next mount
     (``fsGroupChangePolicy: OnRootMismatch``), so controller state carries
     over with no action.
   - Storage that ignores ``fsGroup`` (``hostPath``, ``local``, local-path
     provisioners, NFS without fsGroup support) does not re-group the volume.
     ``spurctld`` then reads the old Raft log but cannot write to it, which
     wedges the controller. Before upgrading, chown the state on each
     controller's node (``chown -R 10001:10001 <pv-path>/raft``), or recreate
     the controllers on fresh volumes if losing state is acceptable.

   Any hook script you mount into ``spurctld`` must be owned by root or UID
   ``10001``, or the controller rejects it.

``spurd`` in ``examples/k8s/spurd.yaml`` stays privileged with ``hostPID``,
because it launches jobs on the host and manages host devices such as GPUs.

Submitting Jobs
---------------

Jobs are submitted as ``SpurJob`` custom resources:

.. code-block:: yaml

   apiVersion: spur.amd.com/v1alpha1
   kind: SpurJob
   metadata:
     name: training-run
   spec:
     script: |
       #!/bin/bash
       #SBATCH --job-name=train
       #SBATCH -N 2
       #SBATCH --gres=gpu:8
       torchrun --nnodes=2 train.py

Apply with ``kubectl``:

.. code-block:: bash

   kubectl apply -f job.yaml

The operator watches SpurJob resources, submits them to the controller, and updates status fields as the job progresses.

Pod sizing with ``--cpus-per-gpu``
~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

A job's pod gets its ``cpu`` request and limit from the controller's allocation, which already
sizes a ``--cpus-per-gpu`` job by its GPUs. ``SPUR_CPUS_ON_NODE`` (and its ``SLURM_CPUS_ON_NODE``
twin) in the pod's environment follow the same rule: the allocation's CPU count when the
controller set one, else the larger of ``tasks_per_node × cpus_per_task`` and
``cpus_per_gpu × gpus_on_node``. ``--cpus-per-gpu`` and ``--mem-per-gpu``, as requested, are also
exported as ``SPUR_CPUS_PER_GPU``/``SLURM_CPUS_PER_GPU`` and ``SPUR_MEM_PER_GPU``/
``SLURM_MEM_PER_GPU`` when the job sets them.

``restricted_cores_per_gpu`` and the rest of a native node's core layout (``[[nodes]]`` reserved
cores, general-pool sizing) apply only to native-host nodes. Kubernetes-backed nodes have no core
layout of their own — the pod's CPU request is the only sizing the Kubernetes scheduler and
kubelet see.

The node's no-``--mem`` memory ceiling (see :doc:`native-host`) applies to native-host jobs only:
a pod whose job sets no ``--mem`` gets neither ``requests.memory`` nor ``limits.memory``.
Kubernetes copies a set limit into an unset request, so giving such a pod a limit alone would make
it request the node's whole memory and could make the kubelet reject a second such pod. The pod's
CPU request remains the only sizing for a job without ``--mem``.

Steps that ask for their own share (``srun`` with ``-c``, ``--mem*``,
``--cpus-per-gpu`` or ``--gpus*`` inside an allocation) are not supported on
Kubernetes-backed nodes and are refused; plain steps run as before.

Operator connection to the controller
~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

The operator opens each channel to ``spurctld`` with these bounds:

- A connect timeout of 10 s. A Service with no ready endpoint drops the connection attempt, and
  the kernel retries it for more than two minutes. The operator stops earlier and connects again
  when the controller is ready.
- HTTP/2 keepalive pings every 10 s. A ping with no answer in 5 s closes the channel.
- A bound of 30 s on each request.

The job controller and the node watcher each keep one channel open. After a transport error they
drop the channel and open a new one on the next call. A refusal from the controller, for example
``NOT_FOUND``, is an answer and keeps the channel. A request that reaches the 30 s bound is a
transport error and is retried.

The node watcher registers each Kubernetes node with the controller. A transport error during a
registration restarts the node watcher, which lists every node again. A refusal that is not a
transport error, for example a missing admission token, is written to the log. The node watcher
tries the registration again at the next event of that node.

Authenticating the operator agent surface
~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

The operator serves a virtual-agent gRPC surface on ``--listen`` (port 6818) that carries a
cluster-wide pod-create privilege, so reaching it must not be enough to ask the operator to run
work. Authentication mirrors the cluster ``[auth] mode``:

- ``--auth-mode disabled`` does not authenticate callers at all; treat the port as an
  administrative boundary if you use this.
- ``--auth-mode permissive`` (default) verifies a credential when one is presented and otherwise
  logs and allows — the migration default.
- ``--auth-mode required`` rejects every call that carries no credential. It refuses to start
  without a key.
- ``--jwt-key`` / ``SPUR_JWT_KEY`` is the cluster's signing key — ``[auth] jwt_key``, or the
  contents of the file ``[auth] jwt_key_file`` points at — that the operator verifies credentials
  against; source it from a Secret. In ``permissive`` mode with no key, a controller
  that *does* present a credential is rejected (there is no key to verify it), so set the key before
  controllers start sending one.

See the commented ``--auth-mode`` / ``SPUR_JWT_KEY`` lines in ``examples/k8s/operator.yaml``.

Operator service account
~~~~~~~~~~~~~~~~~~~~~~~~

The operator's cluster-wide permissions are bound to its own ServiceAccount,
``spur-operator``, defined in ``examples/k8s/rbac.yaml``. Only the operator
Deployment uses this account. ``spurctld`` and ``spurd`` never use a pod token
to call the Kubernetes API, so their pods run with
``automountServiceAccountToken: false``.

The grants are scoped to what the operator does: full management of ``pods``
(it creates and deletes the pods backing each job) and the job ``Service``\ s,
read-only ``get`` on ``pods/log`` for streaming, ``watch`` on ``nodes``, and
full management of ``SpurJob`` resources and ``PodDisruptionBudget``\ s. It
holds no access to ``configmaps`` or ``secrets``.

Older versions of ``rbac.yaml`` bound these permissions to the ``default``
ServiceAccount in the ``spur`` namespace, which every pod there (including
``spurctld``) uses unless it names another. To upgrade, apply the new
``rbac.yaml``, then ``operator.yaml``, ``spurctld.yaml`` and ``spurd.yaml``. The
binding moves to ``spur-operator``. The running operator loses its permissions
as soon as ``rbac.yaml`` is applied, until its replacement pod is ready.
Applying ``spurctld.yaml`` and ``spurd.yaml`` changes their pod templates, so
each controller pod and node agent restarts in turn.

Enforcing account quotas
~~~~~~~~~~~~~~~~~~~~~~~~

``--enable-quota`` turns on a reconciler that projects each SPUR account's ``GrpTRES`` allocation
into a per-account ``ResourceQuota``/``LimitRange``. An account with no ``GrpTRES`` set gets a
**closed** quota (``pods: 0``) rather than an uncapped one, so pods submitted under it are rejected
until an allocation is granted:

.. code-block:: bash

   sacctmgr modify account name=myaccount set grptres=cpu=16,mem=32768,gres/gpu=8

Verify
------

.. code-block:: bash

   # All pods running
   kubectl get pods -n spur

   # Controller logs (check Raft leader election)
   kubectl logs statefulset/spurctld -n spur

   # Node registration
   kubectl exec -n spur spurctld-0 -- spur nodes
