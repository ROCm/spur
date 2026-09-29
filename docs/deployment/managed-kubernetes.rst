Spur-Managed Kubernetes (k0s)
=============================

Spur can **provision and own** a Kubernetes cluster across its own nodes using
`k0s <https://k0sproject.io>`_. This is the inverse of :doc:`kubernetes` (running
Spur *inside* an existing cluster): here ``spur k8s up`` builds the cluster and a
spurd-owned systemd unit keeps k0s running on each node.

One command assigns roles, mesh IPs and pod CIDRs, installs a pinned k0s on every
node, brings up the control plane, mints join tokens, joins the workers, and
(optionally) programs a WireGuard-native CNI — all driven by the existing
spurctld/spurd control plane.

.. note::

   This feature is gated on ``[cluster].enabled``. With it off (the default),
   spurd never touches systemd or k0s, and nothing here applies. ``spurctld``
   reads it once, at startup: a controller started with it off refuses
   ``spur k8s up`` and ``add-nodes``, and ``down`` while any node holds a k0s
   role. Changing it takes a ``spurctld``
   restart on every controller; ``scontrol reconfigure`` does not apply it.

Overview
--------

- **spurctld** (on the head node) owns the cluster lifecycle: role/IP/CIDR
  assignment and phase, replicated through Raft so it survives a restart.
- **spurd** (on every node) owns that node's k0s systemd unit: it installs k0s if
  missing, writes the config/join-token, and reconciles the unit. k0s is never a
  Spur job, so it survives a spurd restart (spurd re-adopts it on startup).
- **Roles** are assigned automatically: a single node becomes an all-in-one
  ``controller --single``; with two or more nodes the control-plane node becomes a
  ``controller`` and the rest become ``worker`` s.

For Administrators
------------------

Prerequisites
~~~~~~~~~~~~~~

- A working native-host Spur deployment — ``spurctld`` on the head node and
  ``spurd`` on every node, all registered. See :doc:`native-host`.
- ``spurd`` must run as root (it manages systemd units).
- Outbound HTTPS to ``github.com`` on each node for the k0s download (or
  pre-stage the binary — see `Installing k0s`_).
- For the mesh-native CNI only: a WireGuard mesh (``spur0``) already established
  across the nodes via ``spur net join`` / ``spur net mesh``.

Configure the cluster
~~~~~~~~~~~~~~~~~~~~~~~

Add a ``[cluster]`` section to ``spur.conf`` on every node (spurd reads
``k0s_version`` / ``cni`` from it; spurctld reads the CIDRs and control-plane
choice):

.. code-block:: toml

   [network]
   wg_cidr = "10.44.0.0/16"          # mesh CIDR; node mesh IPs are allocated from here

   [cluster]
   enabled = true
   control_plane_node = "head-node"  # hostname of the k0s control plane (else: first node)
   pod_cidr = "10.42.0.0/16"         # per-node /24s are carved from this
   service_cidr = "10.43.0.0/16"
   cni = "kuberouter"                # "kuberouter" (default) or "calico" (see Networking)
   cni_mtu = 1450                    # Calico MTU; headroom for WireGuard overhead on the mesh
   storage_provisioner = "local-path"  # default StorageClass for PVCs; or "none"
   # local_path_dir = "/mnt/scratch/local-path"  # point local-path at a big disk (default /var/lib)
   k0s_version = "v1.36.5+k0s.0"     # pinned; or "latest"

Installing k0s
~~~~~~~~~~~~~~~

``spur k8s up`` auto-installs the pinned k0s on any node that is missing it, so
usually you do nothing. To pre-stage it (e.g. for an air-gapped or
network-restricted node), run on that node **as root**:

.. code-block:: bash

   sudo spur k8s install-k0s                     # the pinned version -> /usr/local/bin/k0s
   sudo spur k8s install-k0s --version latest    # newest k0s release
   sudo spur k8s install-k0s --version v1.36.5+k0s.0 --path /opt/bin/k0s --force

The binary is downloaded from the official k0s GitHub release and SHA-256
verified before it is installed.

Bring the cluster up
~~~~~~~~~~~~~~~~~~~~~~

From the head node (or any host that can reach ``spurctld``):

.. code-block:: bash

   spur k8s up --controller http://localhost:6817

This is idempotent and asynchronous — spurctld reconciles toward ``Ready``:
control plane first, then workers join with freshly minted tokens. A fresh
cluster typically reaches ``Ready`` in one to two minutes (mostly the k0s
download + control-plane bootstrap). ``spur k8s up`` requires cluster admin
(``root``, or an accounting admin — see `Access control`_).

Scope the cluster to a subset of nodes
''''''''''''''''''''''''''''''''''''''

By default ``spur k8s up`` enrolls every registered node. To build a smaller
cluster, scope it with ``--nodes`` (a hostlist), ``--partition``, and/or
``--selector`` (repeatable ``key=value``, ANDed) — the three are unioned
together and resolved once, at up-time:

.. code-block:: bash

   spur k8s up --nodes "gpu[01-08]"
   spur k8s up --partition batch
   spur k8s up --selector zone=z1 --selector gpu=mi300

A scoped cluster's membership is frozen until you grow or shrink it with
``add-nodes`` / ``remove-nodes`` (see `Adding and removing worker nodes`_).

High-availability control plane
'''''''''''''''''''''''''''''''''

By default the cluster runs a single control-plane node (``control_plane_node``
in ``spur.conf``, or the first node). For HA, request 3 or 5 control planes:

.. code-block:: bash

   spur k8s up --replicas 3                                    # lowest-named 3 nodes
   spur k8s up --control-plane-nodes cp-1,cp-2,cp-3             # explicit set; overrides --replicas

``--control-plane-nodes`` (or a single ``--control-plane-node``) always wins
over ``--replicas``. The first control-plane node is the etcd bootstrap.

.. important::

   Every control-plane node — whether picked automatically, named with
   ``--control-plane-node``, or listed in ``--control-plane-nodes`` — **must be
   part of the cluster's node scope**. If you also pass ``--nodes``,
   ``--partition``, or ``--selector``, make sure the control-plane node(s) are
   included in that selection; otherwise ``spur k8s up`` is rejected with
   ``control-plane node <name> is not a registered node`` (explicit list) or
   ``control-plane node <name> is not among the selected cluster nodes``
   (auto-picked). Leave ``--nodes``/``--partition``/``--selector`` unset to
   scope the cluster to the whole inventory, which trivially satisfies this —
   any registered node is then a valid control-plane choice.

On a multi-control-plane mesh cluster there is no floating VIP — a VRRP address
cannot follow WireGuard cryptokey routing — so ``spur k8s up`` enables k0s
node-local load balancing (``nodeLocalLoadBalancing`` with ``EnvoyProxy``) on
every control plane. This gives each node a local Envoy that round-robins across
all controllers, so konnectivity has a cluster-wide ``:8132`` endpoint instead of
pinning every agent to a single controller. It is on automatically for any
multi-control-plane count (today 3 or 5) and off for a single control plane (no
balancing needed).

.. note::

   k0s does not hot-reload node-local load balancing, and Spur only writes a
   controller's ``k0s.yaml`` while bringing that controller up — an
   already-active control plane is never rewritten in place. A fresh
   ``spur k8s up --replicas 3`` is therefore unaffected (controllers render the
   setting before any worker joins), but an **existing** HA cluster cannot pick
   up the fix by restarting workers alone: reprovision the control plane with
   ``spur k8s down --reset`` followed by ``spur k8s up``.

Check status
~~~~~~~~~~~~~

.. code-block:: bash

   spur k8s status
   # phase: ready
   # control-plane: head-node
   #   head-node   controller  active   enabled=true
   #   node-2      worker      active   enabled=true
   #   ...

``phase`` moves ``down -> provisioning -> ready``. Per-node ``component_state`` is
queried live from each agent.

Networking / CNI
~~~~~~~~~~~~~~~~~

**kuberouter** (default) — the built-in k0s CNI. The control-plane API is advertised
on the node's primary interface and workers join over it. No mesh required.
``pod_cidr``/``service_cidr`` are applied the same as under ``calico``. SPUR runs
kube-router with ``overlay-type=full``, so every pod packet travels in the IPIP tunnel
with the node address on the outside. kube-router's own default (``subnet``) sends pod
packets unencapsulated between nodes of the same subnet, and a cloud NIC (OCI VNIC, AWS
ENI, ...) drops a packet whose source is a pod address unless source/destination checking
is disabled on the interface. Full overlay works on any underlay, at the cost of the IPIP
header between same-subnet nodes. The tunnel is IP protocol 4 (IPIP) between nodes, and
kube-router peers over BGP (TCP 179); open both if a host or cloud firewall (OCI security
list, AWS security group, ...) default-denies them.

.. note::

   Clusters built by a SPUR release before 0.12 with ``cni = "kuberouter"`` run on the k0s
   default CIDRs (``10.244.0.0/16`` pods, ``10.96.0.0/12`` services) in ``subnet`` overlay
   mode. The k0s config is rendered once per control plane when it first starts, so those
   nodes keep running as they are. A control plane added or re-joined later receives the
   ``[cluster]`` CIDRs, and k0s requires the same CIDRs on every control plane. To move such
   a cluster to the pinned CIDRs and full overlay, reprovision it (``spur k8s down --reset``
   then ``spur k8s up``), or set ``pod_cidr = "10.244.0.0/16"`` and
   ``service_cidr = "10.96.0.0/12"`` before adding control planes.

**calico** (``cni = "calico"``) — with the WireGuard mesh enabled
(``network.wg_enabled = true``), ``spur k8s up`` generates a k0s config that
advertises the API on the control-plane's **mesh IP** and runs Calico in
``bird`` (BGP, no overlay) mode, setting each worker's kubelet ``--node-ip`` to
its mesh IP so pod traffic routes over the WireGuard mesh. This requires the
``spur0`` mesh to be up first (``spur net join``); membership reconciliation
only maintains the peer set + ``AllowedIPs``, it does not create the tunnel.

The controller continuously reconciles the full-mesh membership to every node
(pruning peers for departed nodes), so a reboot, a WireGuard restart, or a
control-plane failover self-heals.

With the mesh disabled (``network.wg_enabled = false``), Calico instead
advertises the API on each node's real underlay address and runs in ``vxlan``
mode — Calico's own overlay, requiring no mesh. Standard VXLAN (UDP 4789)
between nodes; open that port if a host firewall default-denies it.

.. list-table:: CNI-specific managed-k0s behavior
   :header-rows: 1
   :widths: 30 35 35

   * - Setting or behavior
     - ``kuberouter``
     - ``calico``
   * - ``pod_cidr`` / ``service_cidr``
     - Passed to k0s
     - Passed to k0s
   * - ``cni_mtu``
     - Ignored
     - Emitted in the Calico configuration
   * - API address and SANs
     - k0s default interface selection
     - Configured after an advertised address is available
   * - Kubelet ``--node-ip``
     - k0s default interface selection
     - Pinned to the advertised address
   * - ``network.wg_enabled``
     - No CNI configuration effect
     - Selects ``bird`` (enabled) or ``vxlan`` (disabled)

.. note::

   Like ``nodeLocalLoadBalancing`` above, the generated network config is
   rendered once per control plane as it is brought up and does not
   hot-reload. This applies to either CNI: an **existing** cluster picks up
   neither a changed ``pod_cidr``/``service_cidr`` nor a
   ``network.wg_enabled`` toggle (which would otherwise switch Calico between
   ``bird`` and ``vxlan``) on upgrade alone. Reprovision with
   ``spur k8s down --reset`` followed by ``spur k8s up`` to pick up the change.

.. note::

   By default the kubelet pulls one image at a time, so a small image can wait
   behind large model images. To pull images in parallel, set
   ``serialize_image_pulls`` and ``max_parallel_image_pulls`` in ``[cluster]``.
   Like the network config, the setting does not hot-reload. To apply it to a
   running cluster without ``--reset``, see the procedure in
   :ref:`the configuration reference <image-pulls>`.

Storage
~~~~~~~

k0s bundles no storage, so a plain cluster has no ``StorageClass`` and any
``PersistentVolumeClaim`` stays ``Pending``. By default Spur ships the
`local-path-provisioner <https://github.com/rancher/local-path-provisioner>`_
(``storage_provisioner = "local-path"``) as the cluster's **default**
StorageClass — RWO, node-local — so PVC workloads bind out of the box. The
control-plane agent writes the manifest into the k0s manifest-deployer directory,
which k0s applies automatically (no in-cluster client).

Local-path stores volumes under ``local_path_dir`` (default
``/var/lib/local-path-provisioner``, on the root filesystem). If PVCs will hold
much data — model caches, datasets — point it at a large scratch disk:

.. code-block:: ini

   [cluster]
   local_path_dir = "/mnt/scratch/local-path"

Set ``storage_provisioner = "none"`` to bring your own storage.

Adding and removing worker nodes
~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

How a worker joins depends on how the cluster was scoped at ``spur k8s up``:

**Whole-inventory cluster** (``spur k8s up`` with no scope flags) — every
registered node is a member. Start ``spurd`` on the new node (registered to the
same controller) and, if using the mesh CNI, join it to the mesh first. On the
next reconcile tick it is assigned a role + mesh IP + pod CIDR and joins
automatically. No further command is needed.

**Scoped cluster** (``spur k8s up --nodes/--partition/--selector``) — membership
is frozen at up-time, so a newly-registered node stays *outside* the cluster until
you add it explicitly. Grow the cluster online, no ``down``/``--reset`` needed:

.. code-block:: bash

   spur k8s add-nodes --nodes gpu[09-12]        # or --partition <p> / --selector k=v
   spur k8s status                              # the new workers converge to active

Added nodes are workers; they are unioned into the member set and enrolled by the
reconcile loop exactly as an in-scope node is. Adding a node already in the
cluster is a no-op.

Remove a worker gracefully — cordon, drain (evict pods, PDB-aware), then stop and
``k0s reset`` the node:

.. code-block:: bash

   spur k8s remove-nodes --nodes gpu12
   spur k8s remove-nodes --nodes gpu12 --drain-timeout 180
   spur k8s remove-nodes --nodes gpu12 --force   # proceed past running jobs / a blocked drain

.. warning::

   ``remove-nodes`` is **destructive**: it runs ``k0s reset`` on the departing
   node, wiping its k0s state (etcd/kine data, pulled images, containerd state,
   certs). Re-adding the same node later re-downloads k0s and re-seeds state
   (~262 MB plus an image re-pull). For a temporary "stop scheduling here", use
   ``spur node drain`` (the SPUR-scheduling layer) instead — it does not touch k0s.

   ``--force`` only skips the running-jobs guard (the jobs keep running) and lets
   the drain proceed past a ``PodDisruptionBudget`` or its timeout — it can evict
   pods that would otherwise block. ``remove-nodes`` refuses a control-plane node,
   the last remaining worker (would empty the member set), and any node not in a
   scoped cluster.

``spur k8s remove-nodes`` is distinct from ``spur node remove``: the former is the
graceful, k0s-aware path for shrinking a running cluster (drain + reset); the
latter is inventory-only (it does not drain pods or stop k0s) and is for
decommissioning a host from SPUR entirely. Use ``k8s remove-nodes`` first, then
``node remove`` if the host is also leaving SPUR.

.. _k0s-membership-drift:

Membership drift
~~~~~~~~~~~~~~~~

``spurctld`` records which nodes belong to the cluster and the k0s role each one
runs, and checks that record against what each node's agent reports. Three kinds
of disagreement are reported:

- ``out_of_scope``: k0s is running on a node outside a scoped cluster's members.
  On a whole-inventory cluster every node is a member, so this cannot occur.
- ``role_mismatch``: a node runs a different role than the one recorded for it,
  for example a worker where the controller expects a control plane. A node
  recorded as ``single`` that reports ``controller`` is not a mismatch, since
  both run the same unit.
- ``not_running``: in a ``degraded`` cluster, a node with a role that was
  running when the cluster degraded and no longer is. Nothing restarts nodes in
  ``degraded``, so this is reported rather than corrected; recovery is
  ``spur k8s down`` then ``spur k8s up``.

While the cluster is ``ready`` or ``degraded``, every node with a role, and every
node outside a scoped cluster, is checked at least once every ten minutes; on a
large scoped inventory, where at most 16 nodes are checked per 30-second tick,
the sweep takes ``ceil(candidates / 16) × 30`` seconds instead. A node that
joins behind the sweep may wait one extra sweep. Nodes that are down, drained,
draining, in error, suspended, in an unknown state, or being taken out by
``k8s remove-nodes`` are skipped. A disagreement is reported only when two
successive readings of the same node agree, and once per episode: as a warning
in the ``spurctld`` log naming the node and the roles involved, and on
``spur_k8s_drift_detected_total`` (see :doc:`/user-guide/monitoring-jobs`). A
node that stops being checked, a cluster that leaves ``ready`` or
``degraded``, or a controller restart or leader change starts its readings over.
A leader change while ``k8s remove-nodes`` is draining a node can surface one
``out_of_scope`` report for that node.

Correcting a stray
''''''''''''''''''

One kind of drift is corrected automatically: a k0s **worker that spurd
installed**, still running on a node that is **outside a scoped cluster** and
has **no role recorded**. This is what a node left behind looks like, for
example one that was unreachable during ``spur k8s down`` and came back with
its k0s still running. ``spurctld`` stops and disables that unit, without
``k0s reset``. Everything else is reported and left alone:

- a k0s controller outside the cluster, which may still hold etcd quorum for
  the live cluster;
- a k0s unit spurd did not write, such as one from ``k0s install``; agents
  older than the controller never claim a unit, so mixed versions stop nothing;
- a node outside the scope that still has a role recorded, such as a
  half-finished ``remove-nodes``;
- every ``role_mismatch`` and ``not_running``.

Before each stop, the controller confirms it is still the leader with a quorum
round and that no election happened since it decided, then re-reads the node
and the cluster record and gives up if either changed. It stops at most one
node per tick and at most five per ten minutes, and holds back entirely while
more than three stoppable strays are in view and they also outnumber a quarter
of the nodes it compares them against (nodes with a role, plus nodes outside the
cluster seen running k0s), because then the record is more likely wrong than the
fleet. A few strays left behind on a small cluster are always let through, still
one per tick. A node stopped
before waits ten minutes before another stop, doubling to an hour. A stop
counts as done only when the next two checks find the unit stopped; if it
comes back, that is counted separately and the wait keeps growing.

Turn this off with ``k8s_drift_correction = false`` under ``[cluster]``; drift
is then report-only, and the change takes effect on a config reload. Once both
the controller and the stray's agent run a release with this on, strays that
are already being reported are stopped within their first two checks; an older
agent never claims its unit, so its node is left alone until it is upgraded.

Starting nodes that should run
''''''''''''''''''''''''''''''

While the cluster is ``provisioning`` or ``ready``, the controller starts k0s on
every node with a role that is not running it, and does not send another start
while one is still running. A start that fails, or that gets no answer within
fifteen minutes (long enough for the k0s download), is recorded as the node's
reason in ``spur k8s status`` and counted on ``spur_k8s_start_failures_total``.
During ``provisioning`` the provisioning timeout (ten minutes by default)
usually applies first.
While ``ready``, a node that keeps failing, or whose unit systemd gave up on,
is retried after one minute, doubling to ten; the wait is dropped once the node
runs, or when it comes back from ``down``.

systemd adds its own limit. It restarts a crashed k0s after 10 seconds, but
after at most five start attempts within five minutes it marks the unit
``failed``. The start requests from Spur count toward these five. systemd then
refuses every start, also the starts from Spur, until five minutes have passed
since the first of those attempts. A repaired k0s therefore stays down until
the interval ends and the next start attempt runs.
Recovery is automatic: spurd tries
to start the unit every 30 seconds, and the controller retries as described
above. If spurd restarted during the crash loop, only the controller retries.
To start k0s at once after you repair the fault, clear the limit on that node:

.. code-block:: bash

   # k0scontroller.service on a controller or single node
   sudo systemctl reset-failed k0sworker.service
   sudo systemctl start k0sworker.service

Tear down
~~~~~~~~~

.. code-block:: bash

   spur k8s down            # stop + disable the k0s unit on every node
   spur k8s down --reset    # also `k0s reset` (destructive: wipes cluster state)

``--reset`` removes ``/var/lib/k0s`` on every node, along with the spurd-owned
systemd unit and cached join token, but leaves the WireGuard mesh (``spur0``)
intact. Purging the join token matters: a token minted against the torn-down
cluster's CA would fail the next join with a ``kubernetes-ca`` verification
error. To switch the CNI, tear down with ``--reset`` and bring the cluster back
up with the new ``cni`` setting.

For Users
---------

Users do not need Spur access — they interact with the cluster through the
standard Kubernetes tooling.

Get a kubeconfig
~~~~~~~~~~~~~~~~~

.. code-block:: bash

   spur k8s kubeconfig > mine.conf
   export KUBECONFIG=$PWD/mine.conf
   kubectl get nodes

A bare ``spur k8s kubeconfig`` mints a ServiceAccount kubeconfig scoped to
**your own** SPUR user/account namespace — no admin access required. It prints
to stdout so it can be redirected to a file.

Access control
'''''''''''''''

.. list-table::
   :header-rows: 1
   :widths: 30 20 50

   * - Command
     - Who
     - Result
   * - ``spur k8s kubeconfig``
     - anyone
     - Own scoped kubeconfig (namespace = own SPUR account).
   * - ``spur k8s kubeconfig --user <name>``
     - cluster admin
     - ``<name>``'s scoped kubeconfig. Requesting anyone but yourself needs admin.
   * - ``spur k8s kubeconfig --admin``
     - cluster admin
     - The k0s cluster-admin kubeconfig (full access). Mutually exclusive with ``--user``.

"Cluster admin" is ``root``, or a user the accounting layer marks as an admin
association (see :doc:`../admin-guide/accounting`). ``--admin`` additionally
requires ``[cluster] allow_admin_kubeconfig = true`` in ``spur.conf`` — it is
``false`` by default, since the admin check on ``caller`` is not yet backed by
authenticated identity. With it off, get the cluster-admin kubeconfig directly
on the control-plane node instead: ``k0s kubeconfig admin``.

Run a workload
~~~~~~~~~~~~~~~

Use ``kubectl`` normally:

.. code-block:: bash

   kubectl get nodes -o wide
   kubectl create deployment web --image=nginx
   kubectl run -it --rm probe --image=busybox -- sh

Request GPUs
~~~~~~~~~~~~~

GPU worker nodes advertise ``amd.com/gpu`` (containerd injects the devices from a
CDI spec spurd writes on join). Request them in a pod spec:

.. code-block:: yaml

   apiVersion: v1
   kind: Pod
   metadata:
     name: gpu-probe
   spec:
     restartPolicy: Never
     containers:
       - name: rocm
         image: rocm/dev-ubuntu-24.04:latest
         command: ["rocm-smi"]
         resources:
           limits:
             amd.com/gpu: 1

.. _k8s-job-admin:

Running a cluster as a job
--------------------------

``spur k8s up`` builds one cluster that you own and keep running. A user can
also run a cluster **as a job**: ``sbatch --k8s --k8s-name NAME -N <n>
--exclusive`` schedules a job like any other (queue, priority, limits,
preemption, accounting). When it starts, Spur brings up k0s on exactly the
job's nodes. When it ends for any reason, Spur tears the cluster down. Users
see :doc:`/user-guide/kubernetes-clusters`.

The two paths coexist. Several job clusters run side by side on different
nodes, alongside the ``spur k8s up`` cluster. A node held by a job cluster
cannot join the ``spur k8s up`` cluster, and ``spur k8s down`` leaves job
clusters alone. A job cluster uses the same ``[cluster]`` settings as
``spur k8s up`` (k0s version, CNI, CIDRs, storage). Nothing about ``spur k8s
up`` changes.

.. warning::

   k0s runs on a job cluster's nodes as it does for ``spur k8s up``: a systemd
   unit, as the host's root user, on the host network. **The owner of a
   cluster job has root on the job's nodes.** This is why only Operators and
   Administrators may submit one.

Cluster job prerequisites
~~~~~~~~~~~~~~~~~~~~~~~~~~~

- ``[cluster] enabled = true`` in the config **every controller is started
  with**. Spur starts the cluster loops at boot, so enabling it takes a
  ``spurctld`` restart, and every controller must have the same value. After a
  failover to a controller started with it off, cluster-job submits are
  refused, a pending cluster job is cancelled when it would start, and a
  running one is neither released nor torn down there.
- Upgrade every controller before the first cluster job is submitted. An older
  controller cannot read the log entries a cluster job writes.
- Every node of a cluster job must run a ``spurd`` that supports cluster jobs.
  If a node's agent does not, the job stays pending for as long as that holds,
  with this reason:

  .. code-block:: text

     JobLaunchFailure (the spurd on <nodes> does not support Kubernetes cluster jobs: it must be a version that supports them and run as root)

  It is never held and starts by itself once the agents are fixed. Upgrade
  those agents.
- ``spurd`` must run as root on the job's nodes: k0s needs root, and the
  kubeconfig is installed owned by the job's user. A ``spurd`` that is not
  root does not advertise cluster job support, so the job stays pending with
  the same reason naming the node, rather than failing when the provisioning
  timeout passes. Run that agent as root, or keep the job off the node.
- The scheduler does not avoid nodes whose agent cannot run cluster jobs. In a
  pool that mixes them with good nodes, tell users to exclude those nodes
  (``--exclude`` or ``-w``).
- ``spurd``'s state directory (``--state-dir``, falling back to ``[controller]
  state_dir``, default ``/var/spool/spur``) on a node that hosts cluster jobs
  must survive reboots, so not a tmpfs: the record of which job a node's k0s
  belongs to is kept under ``<state dir>/k8s-cluster/``.
  If that record is damaged, the node refuses cluster jobs and a ``spur k8s up``
  start until you remove the ``job`` file there. Leave the ``stopped`` file in
  place.
- A node must hold no Kubernetes data from another cluster. A cluster job is not
  started on a node left that way, for example by ``spur k8s down`` without
  ``--reset``; the node's start is refused and the job fails at the provisioning
  timeout. On that node, as root, run ``k0s reset`` by its full path (default
  ``/usr/local/bin/k0s``, which ``sudo`` may leave out of its ``PATH``) or
  remove ``/var/lib/k0s``.
  A second ``spur k8s down --reset`` does not help, because it reaches only
  nodes that still hold a role; run with ``--reset`` the first time to avoid
  the situation.
- Without verified identities, an owner can fetch a job cluster's kubeconfig
  with ``spur k8s kubeconfig`` only if ``[cluster] allow_admin_kubeconfig =
  true``. The ``KUBECONFIG`` inside the job works either way.
- Nodes that lack k0s download it when the job starts, and the download counts
  against the provisioning timeout. Pre-stage it with
  ``spur k8s install-k0s`` (see `Installing k0s`_) on nodes that are slow or
  offline.
- ``[cluster] k8s_provisioning_timeout_secs`` (default ``600``) is how long a
  cluster may take to come up. When it passes, the job ends ``FAILED``.

What a cluster job may request
~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

- The job must be ``--exclusive``, cannot be requeued, and cannot be an array, a
  heterogeneous job, or a container job.
- The job needs at least one task per node. A request such as ``-N3 -n1`` is
  refused rather than shrunk to one node.
- The cluster name must be a DNS label and unique among jobs that have not ended.
  A duplicate is refused with the gRPC code ``AlreadyExists`` and the message
  names the job holding the name.

Who may submit
~~~~~~~~~~~~~~

Only Spur Operators and Administrators, checked at submit and again when the
job starts. See :ref:`rbac-k8s-jobs`. Run the controller with ``[auth] mode =
"required"``; without verified identities the owner name is client-asserted and
the restriction cannot be enforced (``mode = "disabled"`` also admits a submit,
since it turns authentication off entirely).

.. _k8s-job-nodes-after:

Nodes after a job ends
~~~~~~~~~~~~~~~~~~~~~~

A node returns to scheduling only after its agent confirms that k0s is stopped
and its cluster data is removed. If stopping k0s fails, or the agent cannot be
reached, the node stays out of scheduling and the stop is retried until it
succeeds. ``scontrol delete node`` is refused for the node in the meantime.
Bring the agent back; the controller then retries the stop. The k0s
configuration files under ``/etc/k0s`` stay on the node.

If the reset keeps failing with ``directory not empty`` under ``/run/k0s``,
mounts of the old cluster are still in place while its data directory is
already gone. On that node, as root, run ``umount`` on everything mounted under
``/run/k0s`` and ``/var/lib/k0s``; the next retry then succeeds and the node
returns. ``spur k8s status <job id>`` shows the reset error while the job is
known, and the ``spurd`` log shows it afterwards.

A node that kept the record of a job the controller no longer knows (for
example after the controller state was rebuilt) refuses every cluster job and
legacy ``spur k8s up`` start, because no stop for that job arrives. Clear the
node's cluster data as the refusal message says, then restart ``spurd``: at
startup, with no k0s unit and an empty ``/var/lib/k0s``, it drops the record.
While a reset is still owed the record is kept; see the
:ref:`reset debt <k8s-job-reset-owed>` below.

.. _managed-kubernetes-resource-limits:

Resource limits
~~~~~~~~~~~~~~~

On every node of a job, ``spurd`` runs the whole cluster (k0s, the kubelet,
containerd and every pod) inside a systemd slice named
``spurk8s_<job id>.slice``, limited to the job's allocation on that node:

- ``AllowedCPUs=`` is the CPUs the job was allocated there. With ``[cgroup]
  enabled = false`` no CPU set is written and the slice is not limited in CPUs.
- ``MemoryMax=`` is the job's memory limit there, and it is always set. A
  cluster job is limited in memory even when ``[cgroup] constrain_ram_space``
  is ``false``, and the limit is never above the memory the node can give jobs:
  the job's node memory ceiling, which already excludes ``reserved_memory_mb``,
  else the ``memory.max`` of the ``spur`` cgroup when it is set, else the
  machine's memory. This matters when ``allowed_ram_percent`` is above 100,
  because the slice sits outside the ``spur`` cgroup and nothing above it
  limits it. There is no soft limit (``MemoryHigh=``) and no task limit.
- ``MemorySwapMax=0``: the cluster cannot use swap, so a pod that outgrows the
  limit is killed instead of slowing the node down.

For an exclusive job the numbers are every CPU not set aside for node services
and the node's schedulable memory, so the ``[[nodes]]`` settings that carve out
a node (``core_spec_count``, ``cpu_spec_list``, ``reserved_memory_mb``,
``cpus`` and ``memory_mb``) are already in them; see
:doc:`/admin-guide/configuration`. The partition's per-node caps
(``max_tres_per_node``, ``max_mem_per_node``) decide whether an exclusive job
may run on a node; they do not shrink it, so the cluster gets the whole
allocation. See :doc:`/admin-guide/partition-resource-limits`.

The kubelet is told to build its pods under the slice and to reserve the rest
of the machine, so Kubernetes reports the allocation, less a memory margin, as
the node's ``Allocatable`` while ``Capacity`` stays the machine's. On each node
part of the allocation's memory is held back for Kubernetes itself (k0s, the
kubelet and containerd): 512 MiB on a worker, 1536 MiB on a one-node cluster,
which also runs the control plane. ``Allocatable`` is lower than the allocation
by that much plus the usual 100 MiB eviction margin. The pods' own memory limit
is the allocation minus the held-back part, so a pod that outgrows what is left
is evicted or killed before the slice itself runs short. A job whose memory on a
node is not larger than the held-back part plus 256 MiB is refused at start. A
pod, privileged or not, cannot exceed the slice. Disk I/O, network and devices
are not limited. The job script runs in the job's own cgroup, limited
separately to the same numbers, so the script and the cluster do not share one
limit and together can use up to twice the job's memory on a node. A single
shared limit is planned.

The controller refuses a cluster job at submit when its ``--mem`` request gives
a node a limit that is not above the minimum: 1792 MiB for a one-node cluster,
and 1280 MiB for a cluster of more than one node, where every job has a
control-plane node (1024 MiB held back for etcd and the API server, plus the
same 256 MiB margin). A worker alone needs more than 768 MiB, which the agent
checks at start; at submit the stricter control-plane minimum applies. The
controller uses its own ``[cgroup]`` settings to turn the request into a limit.
Jobs without ``--mem``, or with ``--mem-per-cpu`` or ``--mem-per-gpu``, are
admitted and checked by the agent at start, which applies the minimum of the
node's own role, control-plane-only nodes included. A node whose allocation is
too small refuses to start, and the controller then fails the job at once with
the agent's reason (the node and the minimum), while its script is still held,
instead of retrying until the provisioning timeout; a controller or agent from before this change retries
until the timeout. Other start failures are still retried.

A cluster started before an upgrade to the version with these limits has no
slice and is not limited. It stays that way until its job ends; cancel the job
and submit it again to get the limits.

.. _k8s-job-reset-owed:

The slice unit file is ``/run/systemd/system/spurk8s_<job id>.slice``. It is
removed at teardown after ``k0s reset``. Teardown kills any process still in the
slice and returns the node only once the slice is empty. A node that started a
job's cluster owes a reset until one has succeeded, so if the reset fails the
agent kills whatever is left in the job's slice and resets again, and the node
returns only after a reset has succeeded. The debt is the file
``/run/systemd/system/spurk8s_<job id>.slice.reset-owed``; no new cluster starts
on the node while it exists. If the k0s binary is gone, run ``k0s reset`` by hand
and remove that file; the same applies when the reset keeps failing. ``spurd``
retries a debt that no job record names at each start and then every five
minutes while no cluster job is recorded on the node, and a start is refused
(and retried by the controller) until it has succeeded. After removing the
file by hand, restart ``spurd`` if the node still reports that it belongs to a
cluster job. Killing the slice's processes needs Linux 5.14 or later.
``spurd`` removes the slices of
jobs that no longer exist when it starts. The job's k0s unit refuses to start
when that file is gone, which is what happens after a reboot, so a node never
runs a cluster without its limits; the next start of the job writes the slice
again.

The limit keeps a cluster within its allocation. It is not a security boundary
against the cluster's owner, who has root on the job's nodes. Clusters from
``spur k8s up`` are not confined.

If a start is refused because the agent has no record of the job yet, nothing
needs doing: the controller retries it by itself.

Releasing a stuck cluster-job node
~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

When a cluster job ends, the controller stops k0s on each of its nodes and frees
a node only after its agent confirms the stop. A node whose agent has died keeps
its Kubernetes role, stays out of scheduling, and its reason appears in
``spur k8s status``; the controller logs a warning and retries every tick.

If the agent will not come back, an Administrator can release the node:

.. code-block:: bash

   spur node remove --force <node>

Without ``--force`` the removal is refused while a job cluster holds the node.
With it, the node is removed from Spur, any jobs on it are evicted, and the
job's cluster record is dropped once no node holds it. Spur never confirmed the
stop, so k0s may still be running on the host. Run ``k0s reset`` on it before it
rejoins, or it will register as schedulable while still running Kubernetes.
``spur k8s down`` manages the legacy cluster only and does not reach it.

Command reference
-----------------

.. list-table::
   :header-rows: 1
   :widths: 36 64

   * - Command
     - Purpose
   * - ``spur k8s up [--nodes <hostlist>] [--partition <p>] [--selector k=v] [--control-plane-node <h> | --control-plane-nodes <h1,h2,h3>] [--replicas 1|3|5]``
     - Provision + start the cluster (idempotent). Admin only. Control-plane
       node(s) must lie within the ``--nodes``/``--partition``/``--selector``
       scope (or leave that scope empty for the whole inventory).
   * - ``spur k8s add-nodes --nodes <hostlist> | --partition <p> | --selector k=v``
     - Add worker nodes to a running scoped cluster (no down/reset). Admin only.
   * - ``spur k8s remove-nodes --nodes <hostlist> [--drain-timeout <secs>] [--force]``
     - Drain + ``k0s reset`` + remove a worker (destructive; re-add re-seeds state). Admin only.
   * - ``spur k8s status [<job id | cluster name>]``
     - Cluster phase + per-node component state. With a job ID or cluster name, that cluster job's cluster.
   * - ``spur k8s kubeconfig [--user <name>] [--admin] [<job id | cluster name>]``
     - Print a kubeconfig (redirect to a file). Bare = own scope; ``--user``/``--admin`` need admin. With a job ID or cluster name, that job cluster's admin kubeconfig (owner or Administrator; ``--user`` and ``--admin`` do not apply).
   * - ``spur k8s down [--reset]``
     - Stop the cluster; ``--reset`` also wipes k0s state. Admin only.
   * - ``spur k8s install-k0s [--version <tag>|latest] [--path <p>] [--force]``
     - Install the k0s binary on this node (local; run as root).

Configuration reference (``[cluster]``)
---------------------------------------

.. list-table::
   :header-rows: 1
   :widths: 26 22 52

   * - Key
     - Default
     - Meaning
   * - ``enabled``
     - ``false``
     - Enable Spur-managed k0s, including clusters run as jobs (see :ref:`k8s-job-admin`). When off, spurd never touches systemd/k0s.
   * - ``distro``
     - ``k0s``
     - Kubernetes distribution SPUR manages. Only ``k0s`` is supported today.
   * - ``control_plane_node``
     - (first node)
     - Hostname of the k0s control plane.
   * - ``control_plane_replicas``
     - ``1``
     - HA control-plane count (1, 3, or 5). Overridden per-invocation by ``spur k8s up --replicas``.
   * - ``pod_cidr``
     - ``10.42.0.0/16``
     - Pod network; per-node /24s are carved from it.
   * - ``service_cidr``
     - ``10.43.0.0/16``
     - Service network.
   * - ``cni``
     - ``kuberouter``
     - ``kuberouter`` or ``calico`` (``bird`` over the mesh if enabled, else ``vxlan``).
   * - ``cni_mtu``
     - ``1450``
     - Calico MTU emitted into the generated k0s config (leaves WireGuard headroom); ignored by ``kuberouter``.
   * - ``storage_provisioner``
     - ``local-path``
     - Storage Spur ships as the default StorageClass (``local-path`` or ``none``).
   * - ``local_path_dir``
     - ``/var/lib/local-path-provisioner``
     - On-node directory local-path stores PVs in; point at a big disk for data-heavy PVCs.
   * - ``k0s_version``
     - pinned
     - k0s release to install/run (a tag or ``latest``).
   * - ``k0s_binary``
     - ``/usr/local/bin/k0s``
     - Install path for the k0s binary.
   * - ``k8s_provisioning_timeout_secs``
     - ``600``
     - Seconds a node may stay non-``active`` during provisioning before the cluster is marked ``degraded``. For a cluster job it is also how long the job waits for every node to join before it ends ``FAILED``.
   * - ``k8s_drift_correction``
     - ``true``
     - Stop a spurd-installed k0s worker left running on a node outside a scoped cluster with no role (see :ref:`k0s-membership-drift`). ``false`` reports only.
   * - ``allow_admin_kubeconfig``
     - ``false``
     - Allow ``spur k8s kubeconfig --admin`` to serve the cluster-admin kubeconfig over RPC. Without verified identities it also lets the owner of a cluster job fetch that job's kubeconfig.
