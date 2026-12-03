Manual Deployment (systemd)
===========================

Deploy Spur by hand across physical or virtual machines: install the binaries, write a
config file, and run the daemons as systemd services. This page is the no-Ansible path.

.. note::

   For production clusters, use the Ansible toolkit instead — see :doc:`ansible`. It
   automates everything below, including systemd units, symlinks, and PostgreSQL
   accounting. Follow this page to understand the internals or to stand up a small,
   ad-hoc cluster.

Get the Binaries
----------------

Install the latest stable release with the one-line installer. By default it installs
to ``~/.local/bin`` (no sudo required):

.. code-block:: bash

   curl -fsSL https://raw.githubusercontent.com/ROCm/spur/main/install.sh | bash
   export PATH="$HOME/.local/bin:$PATH"

This installs ``spur``, ``spurctld``, ``spurd``, the per-job supervisor ``spurstepd``,
and the credential mint ``spurauthd`` (needed only for
:ref:`native credentials <native-auth-plugin>`), and makes the CLI reachable under its
Slurm-compatible names (``sbatch``, ``squeue``, ``sinfo``, …).

For ``--mpi=pmix``, use a **nightly** tarball (includes ``spur_mpi_pmix.so``);
see :ref:`mpi-pmix-install`.

To build from source instead, install the Rust toolchain and ``protobuf-compiler``, then
build the binaries:

.. code-block:: bash

   git clone https://github.com/ROCm/spur.git && cd spur
   curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y && source "$HOME/.cargo/env"
   sudo apt install -y protobuf-compiler build-essential
   cargo build --release -p spur-cli -p spurctld -p spurd -p spur-stepd -p spurauthd

The binaries land in ``target/release/``. For a fuller build walkthrough see
:doc:`/developer/building`.

.. note::

   Ports used across hosts: **6817** (controller gRPC API and accounting), **6818**
   (agent gRPC), and **6821** (Raft, controller-to-controller). Open these between the
   relevant hosts.

Daemon Flags
------------

The two daemons are configured with command-line flags. The most common are below.

``spurctld``
~~~~~~~~~~~~

.. list-table::
   :header-rows: 1

   * - Flag
     - Default
     - Meaning
   * - ``-f, --config <PATH>``
     - ``/etc/spur/spur.conf``
     - Config file. If it does not exist, built-in defaults are used.
   * - ``--listen <ADDR>``
     - *(from config)*
     - gRPC listen address; overrides the config file.
   * - ``--state-dir <PATH>``
     - ``/var/spool/spur``
     - Raft and scheduler state directory.
   * - ``--log-level <LEVEL>``
     - ``info``
     - Log verbosity.
   * - ``-D, --foreground``
     - off
     - Run in the foreground instead of daemonizing.

``spurd``
~~~~~~~~~

.. list-table::
   :header-rows: 1

   * - Flag
     - Default
     - Meaning
   * - ``-f, --config <PATH>``
     - ``/etc/spur/spur.conf``
     - Config file for local agent settings (see the note below).
   * - ``--controller <ADDR>``
     - ``http://localhost:6817``
     - Controller endpoint(s). Accepts a comma-separated list for HA failover.
   * - ``-N, --hostname <NAME>``
     - *(system hostname)*
     - Node name as it appears in ``spur nodes``.
   * - ``--address <IP>``
     - *(auto-detected)*
     - Advertised IP the controller uses to reach this agent.
   * - ``--listen <ADDR>``
     - ``[::]:6818``
     - Agent gRPC listen address.
   * - ``--state-dir <PATH>``
     - *(*\ ``[controller] state_dir``\ *, then* ``/var/spool/spur`` *)*
     - Directory for this agent's own persisted runtime state (job supervisor
       sessions that survive an ``spurd`` restart). Falls back to
       ``[controller] state_dir`` from the config file. Also settable via
       ``SPUR_STEPD_STATE_DIR``. A root ``spurd`` reads each session's launch
       spec from the ``runtime/`` subdirectory here and runs it as root, so this
       directory must be root-owned and not writable by others — ``spurd`` warns
       at startup when it is not (see :ref:`spool root ownership
       <spool-root-ownership>`). Do not point
       it at a directory a non-root ``spurctld`` owns; give ``spurctld`` its own
       ``--state-dir`` and keep this one root-owned. Give each ``spurd`` its own
       path when co-locating multiple agents on one host — two must not share one.
   * - ``--log-level <LEVEL>``
     - ``info``
     - Log verbosity.

.. note::

   Work runs under a supervisor — one per job, plus one per numbered ``srun``
   step — so batch, container, allocation and MPI jobs and the steps inside
   them keep running across an ``spurd`` restart or upgrade. A step's exit
   status is reported over the reconnect, so a job whose agent restarted
   mid-step still completes with the right exit code.

   One launch is still unsupervised and does **not** survive a restart: an
   ``srun --pty`` that allocates its own job. A terminal opened *inside* an
   existing allocation is supervised — see :doc:`../user-guide/interactive`. A
   step given its own ``--container-image`` is supervised like any other step.

   ``--mpi=pmix`` work survives a restart the same way: a job and an inner
   ``srun --mpi=pmix`` step each host their PMIx server inside their own
   supervisor.

   Before the controller will *fence* a supervisor belonging to a superseded
   run, the reporting node has to prove its identity, and that takes **two**
   settings together: ``[auth] jwt_key`` (or ``jwt_key_file``) **and**
   ``[admission] mode = "token"``. The credential a recovery report is checked
   against is only minted when an agent registers with an admission token, so
   a signing key on its own — the common case, since admission defaults to
   ``open`` — proves nothing.

   With either setting missing, recovery still works and is simply taken on
   trust: the agent supervises and re-adopts as normal, and the controller
   keeps the job alive rather than dropping a supervisor it cannot verify. What
   it will not do is fence one, so a supervisor left over from a superseded run
   is not torn down by this path. See :doc:`../admin-guide/configuration` for
   both settings, and note that without a signing key no node credential is
   issued or demanded at all, so node identity is unattested cluster-wide.

.. note::

   Node identity and networking (controller address, hostname, listen address) come
   from CLI flags. ``spurd`` also reads ``spur.conf`` for local agent settings —
   ``[hooks]``, ``[devices]`` (GRES and CDI), ``rlimits.memlock``, ``[cgroup]``,
   ``[cluster]``, and ``[mpi]``. If the file is absent, the agent logs a warning and
   falls back to defaults for those sections, which is fine when none of them are
   in use. ``[devices]`` inventory is also re-discovered periodically after
   startup; see :doc:`../admin-guide/configuration`.

Orphan job spool and container rootfs cleanup
^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^

Each job keeps its script and step output in ``/var/spool/spur/job<id>``. A
``spurd`` not running as root falls back to ``/tmp/spur/job<id>``
(``$TMPDIR/spur`` if set) when the first cannot be created. The directory is
removed when the job finishes. Directories left behind by a crash or a lost job
are removed once, each time ``spurd`` starts, before it accepts work:

* A directory is removed only after the leader controller confirms the job has
  finished, or confirms it no longer exists and its id is below the next id the
  controller will issue. Any doubt keeps it.
* Running work keeps its directory: jobs and steps tracked by the agent, a
  surviving ``spurstepd`` for the job, a populated job cgroup, any process with
  ``SPUR_JOB_ID``, ``SPUR_JOBID``, ``SLURM_JOB_ID`` or ``SLURM_JOBID`` set to
  the job's id, or any process with its working directory or an open file
  inside it. Bind mounts that export a spool subtree or an alias of its parent
  also protect the source, even without an open file or working directory there.
* A spool root is scanned only if it is owned by the ``spurd`` user and not
  writable by group or others; otherwise ``skipped unsafe or unreadable spool
  root`` is logged and it is left alone.
* The pass is skipped when ``[cgroup] enabled = false``; on a cgroup v1 host it
  runs but removes nothing except leftover container trash. It stops after 60
  seconds, keeping whatever it has not decided, and the next start continues.
  Heartbeats run during the pass, so a launch sent to the node in that window is
  refused and retried later, possibly on the same node, and new steps of jobs
  already running there fail until the pass ends.
* After each controller reply, ``spurd`` inspects every thread's environment,
  working directory, root, descriptors and mount namespace before taking job
  locks. Missing task inventories or pinned mount namespaces absent from the scan keep
  the candidates. Without ``CAP_SYS_PTRACE`` these reads can fail and the
  directories are retained. A stuck process read holds no job lock. Contention
  on a job's lifecycle also keeps its directories rather than waiting with an
  outdated activity snapshot. Every holder is pinned with ``O_PATH`` so its
  path, mount and inode identity describe the same object, including working
  directories, roots and descriptors. Pinned inode identities use cached
  metadata without requesting a filesystem refresh, even for network/FUSE
  holders or mounts absent from a chroot view.
  Tasks sharing a mount namespace can have different chroot views. Cleanup
  inspects each distinct root view and retains candidates if a complete view
  of a foreign namespace cannot be established. An unprivileged agent can
  retain data when another process with the same user identity denies these
  reads; private storage alone does not prove that process holds no files.
* Newly created spool roots use mode ``0755`` regardless of the daemon's
  umask. Existing roots retain their permissions; an unsafe parent requires
  an administrator to correct it before cleanup can proceed.
* Before deleting contents, Spur takes each directory through its pinned handle
  into daemon ownership with mode ``0700``, starting at the job directory and
  proceeding under already protected parents. This prevents a different job
  user moving an opened descendant outside the deletion boundary. Attachment
  checks stop traversal when a directory has moved. A failed fence retains the
  remaining tree, which can already be partly removed or have changed directory
  permissions. Completion cleanup also refuses unsafe parent roots.
  These permission fences protect against different user identities; processes
  with the daemon's identity or host administration privileges remain trusted.
  Do not modify Spur's internal directories while cleanup is running.
* Symlinks in the spool path (for example ``/var/spool`` on another disk) are
  followed. A ``job<id>`` entry that is itself a symlink, a spool containing a
  mount point, or a tree deeper than 256 levels is logged with ``kept job
  spool: <reason>`` for manual removal; a deep tree may be partly removed.
* With ``[auth] plugin = "spur"`` and ``private_data`` including ``jobs``,
  ``spurd`` calls the controller as ``root``, which sees only root's own jobs
  unless it is an Operator or Administrator. Other users' directories are then
  kept. Give root the Operator role (for example through ``operator_groups``)
  to let cleanup proceed; ``allow_uid_zero_administrator = true`` also works but
  makes root on every node a cluster Administrator.
* Run one ``spurd`` per host. The spool, container and cgroup roots are fixed,
  so a second agent from another cluster on the same host could remove the
  first agent's leftover directories.

The same pass handles automatically created container root filesystems in the
container directory: ``$SPUR_CONTAINER_DIR`` if set for ``spurd``, else
``/var/spool/spur/containers`` (created if missing) if writable, else
``$HOME/.spur/containers``. Container setup and cleanup require that directory
to be owned by the ``spurd`` user and not writable by group or others.

* Spur records each root filesystem's ownership outside the image, in
  ``spur:owners/<directory-name>``. The records distinguish automatic job/step
  directories from persistent named containers and identify the directory by
  its device and inode. Spur creates this metadata directory with mode ``0700``
  and its regular record files with mode ``0600``, owned by the daemon.
* Only directories named ``job_<id>`` or ``step_<id>_<step>`` with a valid,
  matching automatic ownership record are candidates. Named containers persist,
  including names with those forms. Existing directories without records, or
  with unreadable, malformed, unsupported or mismatched records, are retained.
  This applies to job-end cleanup as well as startup. Legacy directories are
  not classified as automatic from their names during an upgrade.
* Automatic roots use overlay mounts only when their parent mount has private
  propagation and the guarded cleanup system calls are available. Otherwise Spur
  extracts the image before creating any layer mounts. Extraction uses more
  disk space than a mounted image; the same ownership and cleanup checks apply.
* A new automatic launch requires a fresh directory. It refuses to reuse an
  existing rootfs, including a proven automatic root that cleanup retained
  because it was busy or unsafe. Explicit named-container reuse can record a
  legacy directory as named; it cannot adopt a recorded automatic directory.
  Spur writes automatic ownership before populating a new rootfs, so a failed
  extraction still has provenance for later cleanup.
* The controller confirmation and local job checks above also apply. A process
  using the rootfs as its working directory, through an open file beneath its
  path, or as its root keeps it. Each process is checked against its own mount
  namespace. Bind mounts of the underlying rootfs directory or its subtrees
  and aliases of their parent directories protect reachable roots across visible
  process mount namespaces, even when a foreign
  namespace uses the same destination path as the agent. A mount table that
  cannot be read keeps every candidate.
* Mounts at or beneath a confirmed rootfs are handled deepest-first. The agent
  pins each mount through directory handles, moves it into a private temporary
  stage under ``spur:trash``, and unmounts it without lazy detach. This avoids
  unmounting a different mount after a path is replaced. If the kernel cannot
  safely relocate a mount, including shared-parent propagation restrictions,
  the rootfs is kept. A busy mount is restored when its source directory is
  unchanged. If restoration is unsafe, the mount stays in the private stage
  and an error is logged; later cleanup does not cross that mount.
* When the rootfs directory itself is a mount point, the agent verifies its
  underlying device and inode against the ownership record using a
  nonrecursive ``open_tree`` clone. It pins that underlying directory before
  unmounting and accepts only the same directory afterward. If this proof is
  unavailable, the mounted entry is retained. Mounted cleanup needs the Linux
  ``open_tree`` and ``move_mount`` system calls and mount privileges; ordinary
  unmounted cleanup does not.
  Normal job-end cleanup uses the same guarded mount removal and retirement.
  Holder checks and descriptor-relative deletion run afterward in the background;
  an uncertain inventory keeps the retired tree.
* A process can hold a detached mount descriptor for an extracted rootfs
  descendant without listing that mount in any inspected mount namespace.
  When its source cannot be resolved, Spur conservatively retains rootfs
  candidates on the same underlying filesystem. References on other
  filesystems do not retain those candidates. Releasing the descriptor lets
  the next cleanup pass reclaim the tree.
* The pass then renames the confirmed, unmounted rootfs into ``spur:trash``,
  still under its job's lock, freeing the job's path before the agent accepts
  work. The trash must be daemon-owned and accessible only to that owner;
  Spur creates it that way and checks it before unmounting. A failed move keeps
  the rootfs. A changed entry is moved back when possible; if that also fails,
  it remains quarantined and the error is logged. Before moving the tree,
  Spur persists its expected inode in a private retirement record under
  ``spur:owners/spur:retired:<trash-name>``. A mismatch never gains authority
  from the contents currently occupying that name.
* The trash is emptied in the background after ``spurd`` starts serving,
  without a job lock or a deletion time limit. Each tree gets a fresh thread
  and bind-source check after retirement and before deletion. These checks use
  the retired path and inode, so a new run with the same job id does not keep
  unrelated old trash. A held tree or an uncertain inventory remains in trash.
  Stopping ``spurd`` halts traversal at its next boundary. The next startup
  resumes only entries matching trusted retirement records, with the same
  holder checks; unmarked or mismatched leftovers remain for administrator
  recovery. A busy mount left in staging is never crossed.
  Normal and recovered container completions also schedule background trash
  cleanup, so root filesystems retired after startup can be reclaimed.
  The cleanup epoch is guarded from configuration through startup and the
  serving lifetime. An early startup error or cancellation stops queued
  reclamation even before the background handle is spawned.
* Failed overlay preparation uses guarded rollback before extraction fallback.
  An unsafe unmount or changed ownership stops setup and retains the partial
  tree. Successful rollback retires that tree and extraction uses a fresh
  directory; holders of the old tree are checked before background deletion.
  Overlay writes and the work directory share one tmpfs.

Container rootfs decisions are logged as ``retained container rootfs:
<reason>``, ``retained locally owned container rootfs``, ``kept container
rootfs: <reason>``, ``queued orphan container rootfs for background deletion``,
``deleting orphan container rootfs``, ``deleted orphan container rootfs`` or
``failed to delete orphan container rootfs; will reconsider on next startup``. A
trash that is unsafe logs ``kept container rootfs: the trash is unusable`` for
each rootfs (left as it was) and ``skipped unsafe or unreadable container
trash`` for its contents; an entry in it that cannot be opened logs ``skipped
unexpected container trash entry``. A finished background run logs ``background
container rootfs cleanup finished deleted=<n> kept=<n> failed=<n>``.

Directories kept because the activity inventory was uncertain, or the
controller did not confirm them (per batch of 128 job ids), are logged with a
count (``retained directories: <reason>``); directories left when the time runs out
log ``retained remaining directories`` with the reason. Each path is logged at
debug level. Directories still in use log ``retained locally owned job spool``
or ``retained job spool: runtime session, cgroup or process still holds it``;
removals log ``deleted orphan job spool``. The pass ends with ``startup job
spool cleanup finished deleted=<n> retained=<n> errors=<n> queued_rootfs=<n>``,
where ``queued_rootfs`` counts trash entries left for the background run,
including those from an earlier start.

Quick Start: Two-Node Cluster
-----------------------------

The fastest way to get a two-node cluster running — one controller node and one
compute node, no WireGuard, plain LAN.

**On the controller node** (e.g. ``10.0.0.1``):

.. code-block:: toml

   # /etc/spur/spur.conf
   cluster_name = "my-cluster"

   [scheduler]
   plugin = "backfill"
   interval_secs = 1

   [[partitions]]
   name = "default"
   default = true
   nodes = "ALL"
   max_time = "24:00:00"

.. code-block:: bash

   sudo mkdir -p /var/spool/spur
   spurctld -D -f /etc/spur/spur.conf    # starts in the foreground; Ctrl-C to stop
                                          # use systemd for production (see below)

**On the compute node** (e.g. ``10.0.0.2``), the same ``spur.conf`` is fine or
omit it entirely — identity and networking come from flags:

.. code-block:: bash

   spurd -D \
       --controller http://10.0.0.1:6817 \
       --hostname compute-1 \
       --address 10.0.0.2

**Verify both are up**:

.. code-block:: bash

   sinfo          # shows compute-1 in idle state
   srun hostname  # runs on the compute node and prints its name

.. note::

   Ports to open between the two machines: **6817** (controller API) and **6818**
   (agent). If you add more controllers for HA, also open **6821** (Raft).

.. note::

   By default ``spurd`` refuses to run jobs submitted as UID 0 (root). This is a
   safety guard for shared clusters. On a private dev cluster where all submitters
   are trusted, enable it in ``spur.conf``:

   .. code-block:: toml

      [auth]
      allow_root_jobs = true

Setting Up the Controller
-------------------------

Initialize the network for encrypted node-to-node communication (skip this for a direct
LAN deployment):

.. code-block:: bash

   sudo spur net init --cidr 10.44.0.0/16 --port 51820

This sets up a WireGuard mesh, prints the server public key, and outputs a join command
template for workers.

.. note::

   The steps below cover a single-controller mesh by hand. For the full mesh reference —
   why ``net add-peer --endpoint`` is required for worker↔worker connectivity, node
   removal with ``net remove-peer``, HA over the mesh, and k0s inside the mesh — see
   :doc:`wireguard`.

Create ``/etc/spur/spur.conf``. The repository includes ``examples/spur.conf`` with the
full annotated set of fields. A minimal example:

.. code-block:: toml

   cluster_name = "gpu-cluster"

   [controller]
   listen_addr = "[::]:6817"
   hosts = ["10.44.0.1"]
   state_dir = "/var/spool/spur"

   [scheduler]
   plugin = "backfill"
   interval_secs = 1

   [network]
   wg_enabled = true
   wg_interface = "spur0"
   agent_port = 6818
   # reject_loopback_comm_addr = true   # optional: refuse agent registrations whose comm address is loopback or link-local

   [[partitions]]
   name = "gpu"
   default = true
   nodes = "gpu-node-[1-2]"
   max_time = "72:00:00"

   [[nodes]]
   names = "gpu-node-[1-2]"
   cpus = 128
   memory_mb = 512000
   gres = ["gpu:mi300x:8"]
   # address = "10.44.0.2"   # optional default comm address before the agent registers

Start the controller in the foreground to check it comes up:

.. code-block:: bash

   sudo mkdir -p /var/spool/spur
   spurctld -D -f /etc/spur/spur.conf

For production, run it as a systemd service. Copy the binary to ``/usr/local/bin`` and
use ``/var/spool/spur`` for state (the daemon default):

.. code-block:: ini

   # /etc/systemd/system/spurctld.service
   [Unit]
   Description=Spur Controller Daemon (spurctld)
   After=network-online.target
   Wants=network-online.target

   [Service]
   Type=simple
   ExecStart=/usr/local/bin/spurctld -f /etc/spur/spur.conf --state-dir /var/spool/spur --log-level info
   Restart=on-failure
   RestartSec=3
   User=root
   LimitNOFILE=65536

   [Install]
   WantedBy=multi-user.target

Enable and start it:

.. code-block:: bash

   systemctl daemon-reload
   systemctl enable --now spurctld

.. _spool-root-ownership:

.. note::

   On a node that also runs a root ``spurd``, ``/var/spool/spur`` holds every job's
   spool folder and, in its ``runtime/`` subdirectory, each supervisor's launch spec
   (the uid and script root runs). Keep it owned by root and not writable by group or
   others: the account that can write it can swap a job's folder or a launch spec and
   so act as root on that node. ``spurd`` logs a warning at startup when the spool root
   or its ``--state-dir`` is not. To run ``spurctld`` as an unprivileged user on such a
   node, give it its own state directory instead of handing it ``/var/spool/spur``:

   .. code-block:: bash

      sudo install -d -o spur -g spur -m 700 /var/lib/spur
      spurctld -f /etc/spur/spur.conf --state-dir /var/lib/spur

   An existing controller keeps its Raft log in ``<state-dir>/raft``; stop it and move
   that directory to the new location before restarting with the new ``--state-dir``.

.. _spurctld-fatal-raft-error:

.. important::

   If Raft hits an unrecoverable error (for example a failed write to the state
   directory, or an internal Raft panic), ``spurctld`` logs ``Raft core hit an
   unrecoverable error`` and exits non-zero instead of running on as a stale
   leader. ``Restart=on-failure`` makes the supervisor restart it, and it recovers
   from the Raft log and snapshot on disk. With multiple controllers the cluster
   re-elects a leader meanwhile; a single controller is unavailable until it is
   back. A persistent fault restart-loops: check free space and permissions on the
   state directory and ``journalctl -u spurctld``.

.. note::

   A request that changes cluster state (for example ``sbatch``, ``scancel``, or a node
   registering) fails after 30 seconds with ``raft propose timed out ... outcome unknown``
   if the controller cannot commit it in time. The change may still take effect
   afterwards. If a requeue, suspend, resume, or preemption does, the controller still
   sends the job's nodes the matching cancel or signal. An array requeue stops at the
   first task that times out and reports the rest as not attempted. Check with
   ``squeue`` before retrying or resubmitting. If the leader's scheduler
   loop makes no progress for at least 5 minutes (longer when
   ``controller.dispatch_timeout_secs`` or ``scheduler.interval_secs`` is large),
   ``spurctld`` logs ``scheduler loop has made no progress`` at error level and repeats it
   while the stall lasts; restart ``spurctld`` on that controller to recover. The 30-second
   and 5-minute values are fixed, not configurable.

.. note::

   The one-line installer places binaries in ``~/.local/bin`` by default. If you install
   that way, adjust ``ExecStart`` to match — this unit assumes ``/usr/local/bin``.

.. important::

   After ``SIGTERM``, ``spurctld`` waits at most ``[controller] shutdown_grace_secs``
   (default 10s) for in-flight RPCs to drain, then flushes accounting for up to 5 seconds
   and exits. An ``srun`` step holds its RPC open for the step's whole runtime, so this is
   what keeps ``systemctl restart spurctld`` short while steps are running. Keep the grace
   well below ``heartbeat_timeout_secs``, since the draining controller answers no
   heartbeats and would flag every node not-responding (see :ref:`node-liveness`), and
   avoid ``0``, which removes the bound. Keep ``TimeoutStopSec`` above the
   grace plus those 5 seconds: systemd's default of 90s, which the unit above leaves
   unchanged, covers the default grace. A ``SIGKILL`` at that timeout skips the accounting
   flush.

High Availability
~~~~~~~~~~~~~~~~~

For HA, run ``spurctld`` on 3 (or 5) nodes with Raft consensus. Add all controller
addresses, in the same order on every controller, to the ``peers`` list in the config
(Raft uses port 6821):

.. code-block:: toml

   [controller]
   peers = [
     "10.44.0.1:6821",
     "10.44.0.2:6821",
     "10.44.0.3:6821",
   ]

Raft automatically elects a leader. Workers connect to any controller and are redirected
to the current leader.

Each controller writes its Raft snapshot atomically, so ``state_dir`` needs free space for
about two copies of ``raft/snapshot.json`` (the current file plus the new temporary one).

.. _node-liveness:

Node Liveness
~~~~~~~~~~~~~

Each agent sends a heartbeat every 30 seconds, and only the Raft leader records them. A
silent node is not always a dead one: in an HA cluster heartbeats often reach the leader
through a follower, and a broken forward or an overloaded leader looks the same as a dead
host. So when a node's heartbeats stop reaching the leader for
``controller.heartbeat_timeout_secs`` (default 90), it is flagged not-responding (shown as
a ``*`` suffix in ``sinfo`` and ``+NOT_RESPONDING`` in ``scontrol show node``), which stops
new work landing on it while its running jobs continue, and the leader asks the node's
agent directly before marking it down. The probe is a gRPC ``Ping``, which is exempt from
authentication, so it carries no controller credential and works in every auth mode. The
agent must answer with the node's own name to count as alive:

- **The agent answers.** The node and its jobs are kept and it is not marked ``DOWN``,
  though it stays not-responding and takes no new work until its heartbeats resume. This
  lasts as long as the agent keeps answering, with no automatic drain, and an agent whose
  heartbeats cannot reach the leader often cannot report job completions either, so its
  finished jobs can stay running. The leader logs a warning naming the node and how long
  it has been silent (``silent_for``), saying its heartbeats are not reaching the leader
  but its agent still answers. The warning repeats about every 10 minutes while the
  condition lasts, and the leader's ``spur_nodes_silent_answering`` gauge counts such
  nodes; ``spur_nodes_not_responding`` counts every node the leader is not hearing,
  ``DOWN`` ones included (see :ref:`node-metrics`). Look for ``heartbeat failed`` in the
  agent's log to find the broken path, and drain the node if it cannot be fixed soon.
- **The agent does not answer on two consecutive health passes**
  (``controller.health_tick_secs``, default 30; the second failed probe counts only if it
  ran at least one pass after the first, and only if no heartbeat arrived between the two).
  The node is marked ``DOWN`` with reason ``Not responding``, and its jobs end
  ``NODE_FAIL``, or are requeued if they were submitted with ``--requeue``.
- **Many nodes go silent at once.** Each pass probes every silent node first, then counts
  the suspects: nodes that failed their probe, operator-managed nodes past the timeout
  (they cannot be probed), and nodes not yet past the timeout that have missed a
  heartbeat. A node has missed a heartbeat once it has been silent for longer than
  ``heartbeat_timeout_secs`` minus ``health_tick_secs``, kept between 35 and 45 seconds
  (45 at the defaults). When that comes to under 45, such a node goes past the timeout
  within about one pass; at the 45-second cap it can take longer. With
  ``heartbeat_timeout_secs`` of 35 or less, no node counts this way, because it is past the
  timeout first. Those nodes count
  only in a pass where a probe failed or an operator-managed node is past the timeout, so
  an outage in which every agent answers does not trip the limit. A node whose agent
  answered is never a suspect. One dead node beside healthy nodes that have only missed a
  heartbeat can still trip the limit for a pass; a trip discards failed probes, so that node
  goes ``DOWN`` about a pass later. When the suspects exceed
  ``controller.max_stale_node_fraction`` (default half) of the watched nodes, rounded down
  but never below one, the leader assumes the fault is on its side, marks none of them
  ``DOWN``, logs ``suspecting the control plane`` at error level (on the trip, then about
  every 10 minutes while it lasts), and sets the ``spur_nodes_liveness_breaker_tripped``
  gauge to ``1`` until a pass that does not trip, which logs ``the silent-node limit is no
  longer exceeded``. A leadership change while the limit is tripped resets this log, so
  that trip gets no such line; the gauge stays accurate. Watched nodes are those not
  ``DOWN``, drained (``drain``), or suspended; draining (``drng``) and operator-managed
  nodes are watched. Draining part of the cluster to ``drain`` lowers the number of suspects
  it takes. Silent nodes are still
  probed every pass, so once the fault clears a node that is really gone goes ``DOWN`` by
  the two-probe rule above. To mark nodes down sooner, use
  ``scontrol update nodename=<node> state=down``.

Nodes managed by the Kubernetes operator are not probed; they are marked ``DOWN`` on the
heartbeat timeout alone. They count toward the limit above, and while it is tripped they
are held up like every other node.

The not-responding flag is the current leader's view: each leader builds it from the
heartbeats it receives, and a controller that loses leadership drops its flags. After a
leadership change the flag stays blank for a grace window of
``controller.heartbeat_timeout_secs`` (at least one health pass), while the new leader
waits to hear from the agents, so a silent node can still take new work in that window;
nodes are not marked ``DOWN`` in it either. Once it ends, a ``DOWN`` node the leader has
not heard from shows as ``down*``.

A node marked ``DOWN`` for not responding returns to service on the next health pass after
its heartbeats resume and it reports a clean job list. If it still runs work the controller
no longer assigns to it, such as a job that ended or the old run of a job that was
requeued, for example because it was unreachable at the time, the controller cancels that
work again and keeps the node ``DOWN`` until it reports clean, so no new job lands beside
it. A heartbeat that cannot enumerate the node's jobs (a momentarily contended agent lock)
does not count as clean, and neither does a registration before its first heartbeat. After a
leadership change, a ``DOWN`` node stays down until its first heartbeat to the new leader
reports a clean job list.

The hold gives the node time to finish killing and cleaning up: it lasts the longer of
``controller.heartbeat_timeout_secs`` and the node's kill, cleanup, and epilog budget plus
one 30-second heartbeat interval for the clean report to arrive. That budget is the larger of
``scheduler.kill_wait_secs`` and ``scheduler.timeout_kill_wait_secs``, plus
``cgroup.cleanup_timeout_secs``, plus the ``hooks.epilog_timeout_secs`` bound, so the hold
lasts about four minutes at defaults. The cap is checked when each health pass applies,
after it probes any silent nodes, so a hold can run past it by up to one
``controller.health_tick_secs`` plus the time a pass spends probing. If that work still
has not cleared by then, usually a process that will not die, the node is drained rather
than returned (it shows as ``DRAINED``), with reason ``Kill task failed (JobId=...)``
naming up to five jobs and a count of the rest, or with ``Agent job list unavailable``
when it cannot report its jobs at all. The node takes no new work until an operator
clears it with ``scontrol update nodename=<node> state=resume`` once it is sound; reclaim
cancels keep running in the meantime.

While held, the node shows as ``down`` (or ``error``, for a node held in that state) with no
``*``, since its heartbeats arrive, and keeps the reason it went down with, usually ``Not
responding``. The leader logs ``holding node recovery until it reports a clean job list``
once when the hold starts, with the jobs it is waiting on (``StaleJobs``) or ``Unknown``
when the node has not yet sent this leader a complete job list: at registration, after a
leadership change, or when it could not list its jobs.

The hold's clock runs only while the node keeps sending heartbeats and stays held. A node that
goes silent again, is resumed by an operator, or is removed starts a fresh hold if it later
returns still reporting such work.

Joining Worker Nodes
--------------------

On each worker, join the WireGuard mesh (skip for a direct LAN deployment):

.. code-block:: bash

   sudo spur net join \
       --endpoint 192.168.1.100:51820 \
       --server-key <controller-pubkey> \
       --address 10.44.0.2

Then register the worker on the controller:

.. code-block:: bash

   sudo spur net add-peer \
       --key <node-pubkey> \
       --allowed-ip 10.44.0.2/32 \
       --endpoint 192.168.1.101:51820

Start the agent:

.. code-block:: bash

   spurd -D \
       --controller http://10.44.0.1:6817 \
       --hostname gpu-node-1 \
       --address 10.44.0.2 \
       --listen [::]:6818

``--address`` sets the advertised comm address. Alternatively, set the
``SPUR_NODE_ADDRESS`` environment variable. Pass a routable IP or FQDN,
not the short hostname alone when ``/etc/hosts`` maps it to loopback.

The agent auto-detects CPUs, memory, and GPUs, then registers with the controller over the mesh.

For an HA quorum, pass every controller as a comma-separated list so the agent and CLI
fail over to a surviving node if one is unreachable. The same format works for the
``SPUR_CONTROLLER_ADDR`` environment variable:

.. code-block:: bash

   --controller http://10.44.0.1:6817,http://10.44.0.2:6817,http://10.44.0.3:6817

Repeat for each worker, incrementing the WireGuard address.

For production, run the agent as a systemd service:

.. code-block:: ini

   # /etc/systemd/system/spurd.service
   [Unit]
   Description=Spur Node Agent (spurd)
   After=network-online.target
   Wants=network-online.target

   [Service]
   Type=simple
   ExecStart=/usr/local/bin/spurd --controller http://10.44.0.1:6817 --hostname gpu-node-1 --address 10.44.0.2 --listen 0.0.0.0:6818 --log-level info
   Restart=on-failure
   RestartSec=3
   KillMode=process
   User=root
   LimitMEMLOCK=infinity
   LimitNOFILE=65536

   [Install]
   WantedBy=multi-user.target

.. important::

   ``KillMode=process`` is required for jobs to survive an agent restart.
   systemd's default, ``control-group``, signals every process in the unit's
   cgroup on stop or restart. Job supervisors are deliberately detached from
   the agent — their own session, reparented to init — so that
   ``systemctl restart spurd`` leaves running work untouched. They nonetheless
   remain in the unit's cgroup, so the default kill mode terminates them and
   the next agent startup reclaims the now-orphaned job.

Verify:

.. code-block:: bash

   spur net status    # WireGuard peers and handshake times (mesh only)
   spur nodes         # All registered nodes

Resource Limits (rlimits)
-------------------------

By default, ``spurd`` raises ``RLIMIT_MEMLOCK`` to unlimited for every job step
before dropping to the submitting user. This is required for InfiniBand/RDMA
verbs (``ibv_reg_mr``, ``ibv_create_cq``) and NCCL collective communication.
Without it, jobs fail with ``Cannot allocate memory`` from libibverbs.

The default can be changed in ``spur.conf``:

.. code-block:: toml

   [rlimits]
   memlock = "unlimited"   # default: RDMA/NCCL just works
   # memlock = "inherit"   # keep whatever spurd inherited
   # memlock = "1073741824" # fixed cap in bytes

.. note::

   With the default ``"unlimited"`` setting, a **root** ``spurd`` raises memlock
   itself while still privileged, so ``LimitMEMLOCK`` on the unit is optional.
   An unprivileged agent cannot raise the hard limit. Set
   ``LimitMEMLOCK=infinity`` on the systemd unit in that case: systemd applies
   it before dropping to ``User=``. See MPI (PMIx) below.

.. note::

   ``spurd`` also raises its **own** ``RLIMIT_MEMLOCK`` at startup, because kernels
   before 5.11 charge the memory for a job's BPF device filter against it rather
   than against the memory cgroup.

   This raise is **unconditional**: it happens before the configuration is read, so
   a node with ``constrain_devices = false``, or with ``[cgroup]`` off entirely,
   still gets it. That is deliberate — the agent's limit is then the same value
   whether or not a BPF load ever happens — but it does mean that deferring the
   device filter does **not** defer the change described next.

   This changes what ``memlock = "inherit"`` yields. ``"inherit"`` means "do not
   call ``setrlimit``, keep whatever ``spurd`` has", so an ``inherit`` job now
   inherits the raised limit instead of the one the systemd unit granted. The
   default ``"unlimited"`` sets the job's limit outright and is unaffected, so only
   a site that explicitly chose ``"inherit"`` sees a difference.

   A site that would rather own the value can set ``LimitMEMLOCK=infinity`` on the
   ``spurd`` unit and get the same effective limit from systemd. That is also the
   fallback when ``spurd`` cannot raise it itself: lifting the *hard* limit needs
   ``CAP_SYS_RESOURCE``, and without it the agent can only raise the soft limit to
   meet the existing hard one and logs that it could not go further.

CPU, Memory, and Device Limits (cgroups)
----------------------------------------

``spurd`` puts the processes it starts for a job into a cgroup-v2 group at
``/sys/fs/cgroup/spur/job_<id>_<attempt>`` and enforces the **per-node budget the
controller allocated** — the cores and memory the scheduler actually granted this
node, not what the job asked for. The attempt suffix keys the cgroup by run
attempt rather than job ID alone, so a job launched again after a failure never
lands in a still-occupied cgroup left by a prior attempt that has not been
reaped yet.

This covers every process the agent starts for a job: ``sbatch`` scripts,
``--pty`` jobs, containerized jobs (a container's process tree inherits the job
cgroup), ``srun`` steps, ``spur exec``, and interactive attach. An interactive
allocation (``salloc``, standalone ``srun``) launches no payload of its own, so
its cgroup is created when the allocation is registered — the first step to
arrive then has one to join. What is left outside it is narrow, and is described
under :ref:`cgroup-containment-gaps` below.

Out of the box the job's cgroup gets:

- ``cpuset.cpus`` pinned to its allocated cores.
- ``memory.max`` at its allocated memory, with ``memory.high`` at the same value so
  the kernel reclaims against the job before killing it.
- ``memory.swap.max`` left alone: swap is unconstrained by default, as in Slurm, so
  ``memory.max`` bounds resident memory only. Set ``constrain_swap`` to make
  ``--mem`` a hard cap.
- ``memory.oom.group`` set, so an OOM kills the whole job rather than one process.
- ``pids.max`` as a fork-bomb guard.
- A default-deny BPF device filter attached to the cgroup, so the job can open its
  allocated device nodes, the base pseudo-devices, and the shared host-infrastructure
  nodes (RDMA verbs, MIG capability nodes) listed under
  :ref:`device-filter-implicit-allow` — and nothing else. Name any device the list
  misses in ``extra_device_paths``, or turn the filter off with
  ``constrain_devices``.

A job submitted without ``--mem`` has no memory budget of its own, so its memory
ceilings are capped at the node's schedulable memory instead.

Job termination waits for all processes in the owned cgroup, including
children that outlive the batch shell. The ``[cgroup] cleanup_timeout_secs``
setting defaults to 60 seconds, matching Slurm's ``UnkillableStepTimeout``. The node agent blocks new launches while cleanup
is pending. At the deadline, it requests a node drain independently of job
completion, including when a supervisor is still busy with cleanup or exit hooks. An unreadable cgroup is treated as unresolved cleanup, rather than
as empty.

Pending cleanup is recorded on disk and retried after an agent or supervisor
restart. The original deadline is preserved during recovery; the agent's
force-reclaim timer does not prove that the workload has exited. The controller
also drains unreported nodes before force-finishing a job at
``complete_wait_secs``, so keep that above the larger kill wait plus
``cleanup_timeout_secs``. The controller's warning for this uses its own
``[cgroup] cleanup_timeout_secs``, so set it there to the largest value any
node uses.
The node remains drained for administrator investigation and explicit resume;
resuming it does not bypass the agent's outstanding cleanup check.
These guarantees require cgroup containment to be enabled and successfully
established for the job. Upgrade controllers before node agents and supervisors
so completion and timeout handling both enforce quarantine. A running job
keeps the cleanup timeout captured at launch; changing the configuration applies
to new jobs after the agent restarts.

The node ``epilog`` is part of that teardown. While a job's supervisor is
waiting for its cgroup to empty or running the epilog, it holds a lease that
stops the agent from force-killing it, so a cancelled job's node is not handed
back mid-epilog. The exception is a supervisor re-adopted after a ``spurd``
restart: its job can be reported complete before its epilog runs, so its node
can be released mid-epilog. The epilog is bounded by
``[hooks] epilog_timeout_secs`` (default 120 seconds): its process group is
terminated at the limit and the node is drained.
A supervisor lost after the job exits but before its epilog finishes has any
orphaned epilog killed and its node drained. See
:ref:`the epilog timeout <epilog-timeout>` for the drain reasons and how this
interacts with ``complete_wait_secs``.

Inspect what a running job actually got:

.. code-block:: bash

   ls /sys/fs/cgroup/spur/                            # one dir per running job attempt
   cat /sys/fs/cgroup/spur/job_1234_1/cpuset.cpus
   cat /sys/fs/cgroup/spur/job_1234_1/memory.max
   cat /sys/fs/cgroup/spur/job_1234_1/memory.swap.max
   bpftool cgroup show /sys/fs/cgroup/spur/job_1234_1 # the device filter, if attached
   ls /sys/fs/cgroup/spur/job_1234_1/                 # one step_<n> leaf per step
   cat /sys/fs/cgroup/spur/job_1234_1/step_0/cpu.stat # that step's own CPU usage

The job directory normally holds the limits and no processes — those live in the
leaves; a step whose leaf could not be created falls back into the job directory
itself. ``srun`` steps are numbered from ``step_0``, while a job's own lifetime
runs in Slurm-named reserved leaves — ``step_batch`` for the batch payload and
``step_extern`` for an allocation's holder.

Enforcement requires ``spurd`` to run as root. An unprivileged agent logs a warning
and runs jobs unconstrained. Every knob — including turning enforcement off
entirely — lives in the ``[cgroup]`` section; see
:doc:`/admin-guide/configuration` for the full field list and the mapping from
Slurm's ``cgroup.conf``.

.. _cgroup-containment-gaps:

What is not contained yet
~~~~~~~~~~~~~~~~~~~~~~~~~

Every process the agent starts for a job is confined beneath ``job_<id>_<attempt>``
— the batch payload, ``srun`` steps, ``spur exec``, and interactive attach alike
— so all of them are bounded by the job's limits and checked against its device
filter. Each step runs in its own ``step_<n>`` leaf under that directory: cgroup
v2 refuses to hold processes in a node whose children have controllers enabled,
so the job node carries the limits and the steps sit beneath it. What remains is
a granularity gap *inside* the job rather than a hole between jobs:

.. list-table::
   :header-rows: 1
   :widths: 32 68

   * - What is missing
     - Where it stands
   * - Per-step **limits**
     - Each step gets its own ``step_<n>`` cgroup. A step that types
       ``--cpus-per-task``, ``--mem`` or a GPU count gets those as limits of
       its own on that leaf (:ref:`step-own-share`); any other step's leaf
       carries no budget of its own: it inherits the job's limits and device
       filter, so those steps still draw on one shared budget. Where the host lets
       the job delegate its controllers, per-step CPU and memory *readings* show
       up in the leaf's ``cpu.stat`` and ``memory.current``; Spur does not yet
       collect them into step accounting.
   * - Precise kill-by-step
     - Cancelling one step signals its process tree rather than its cgroup, so a
       step process that leaves that tree (``setsid``) is missed even though the
       step now has a cgroup that would catch it. Cancelling the whole *job* is
       exact, because that is a cgroup operation.

A step's ``task_prolog`` and ``task_epilog`` run as the job user inside the
step's own ``step_<n>`` cgroup under its ``spurstepd``, whether or not the step
gives its own ``--container-image``.

Node-level ``prolog`` and ``epilog`` run uncontained, and that is by design:
they run before the job's cgroup exists and after it is gone, and their purpose is
node-wide setup and teardown.

.. note::

   **A step now counts against the job's budget.** An ``srun`` step used to run
   outside ``job_<id>_<attempt>``, with no memory ceiling and no CPU pinning of its own; it
   now shares the job's ``memory.max``, ``memory.high``, and ``cpuset.cpus``. A
   site whose steps routinely overrun what the job asked for will start seeing
   OOM kills where the same workload previously ran. Size ``--mem`` for the whole
   job — steps included — or raise ``allowed_ram_percent`` to open a headroom
   band above the allocation.

Practically: a user cannot exceed their job's memory or core budget, or reach a
GPU the job was not allocated, from *any* process the agent starts for them —
batch script, step, or interactive shell. That holds only where enforcement
actually applied, though: an unprivileged agent, or one that could not create the
cgroup, runs the job unenforced with a warning. Set ``[cgroup] required = true``
to refuse the work instead, which is what makes these limits a boundary you can
rely on between users on a shared node.

MPI (PMIx)
----------

Spur supports Open MPI jobs via ``--mpi=pmix`` on **single-node and multi-node**
allocations. The controller and CLI do not link libpmix; each compute node loads
``spur_mpi_pmix.so`` from ``[mpi].plugin_dir`` when a PMIx job starts.

The PMIx server runs inside the supervisor (``spurstepd``) that owns the ranks —
one per ``(job, step)``, so a job and each of its ``srun --mpi=pmix`` steps get
their own — rather than inside ``spurd``. It lives and dies with the ranks it
serves, not with the node agent. The supervisor inherits the agent's
environment, so ``[Service]`` settings such as ``Environment=PMIX_MCA_gds=hash``
still reach the server. The plugin is loaded by the supervisor and must be
readable at ``[mpi].plugin_dir`` on every agent.

.. _mpi-pmix-install:

Install Spur with the MPI plugin
~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

**Use published tarballs** (GitHub nightly releases or your internal artifactory
mirror of the same artifact). Do **not** copy ``cargo build`` artifacts from a
developer laptop unless you have verified glibc compatibility (see
:doc:`/developer/building`).

Nightly and **stable release** tarballs include ``lib/spur/spur_mpi_pmix.so``
(``BUILD_MPI_PLUGIN=1`` in the release pipeline). After install, confirm the
plugin is present:

.. code-block:: bash

   ls "${INSTALL_ROOT}/lib/spur/spur_mpi_pmix.so"

where ``INSTALL_ROOT`` is the directory that contains ``bin/`` (see layout
below).

**On the controller and every compute agent:**

.. code-block:: bash

   # Example: install under ~/spur (binaries in ~/spur/bin)
   mkdir -p ~/spur/bin ~/spur/etc
   curl -fsSL https://raw.githubusercontent.com/ROCm/spur/main/install.sh \
     | INSTALL_DIR="$HOME/spur/bin" bash -s -- nightly

   # Or pin a specific nightly tag from GitHub / artifactory:
   # ... bash -s -- nightly-YYYYMMDD-<sha>

   export PATH="$HOME/spur/bin:$PATH"
   spur --version
   ls "$HOME/spur/lib/spur/spur_mpi_pmix.so"

``spurstepd`` and ``spurauthd`` also answer ``-V``/``--version`` directly
(``spurstepd --version``, ``spurauthd --version``), without needing the
positional/``--cluster`` arguments they otherwise require to run — useful for
confirming a deployed binary's version without standing up a job or a
credential-mint socket.

``install.sh`` layout (when ``INSTALL_DIR=$HOME/spur/bin``):

.. list-table::
   :header-rows: 1

   * - Path
     - Contents
   * - ``~/spur/bin/``
     - ``spur``, ``spurctld``, ``spurd``, ``spurstepd``, ``spurauthd``, Slurm-compat
       symlinks
   * - ``~/spur/lib/spur/``
     - ``spur_mpi_pmix.so`` (when shipped in the tarball)

For a system-wide install (``INSTALL_DIR=/opt/spur/bin``), the plugin lands in
``/opt/spur/lib/spur/``.

**Agent OS prerequisites** (not bundled in the Spur tarball):

- **OpenPMIx runtime** — ``libpmix.so`` on the agent (Spur's plugin links
  against it at load time). Version must satisfy ``[mpi].pmix_min_version``.
  Confirm with ``ldd spur_mpi_pmix.so | grep pmix``. Sites that ship HPC-X /
  vendor Open MPI often have a **second** ``libpmix.so.2`` under
  ``/usr/mpi/...`` (PMIx 3.x). The plugin must load the **same** OpenPMIx the
  ``.so`` was linked against (typically distro OpenPMIx 5, e.g. Debian
  ``/usr/lib/x86_64-linux-gnu/pmix2/lib/libpmix.so.2``). Do not point
  ``LD_LIBRARY_PATH`` at the vendor PMIx for the plugin or the ranks.
- **Open MPI** — libraries matching how application binaries were built
  (``mpicc``, ``LD_LIBRARY_PATH``, ``OPAL_PREFIX``).

Add ``[mpi]`` to ``spur.conf`` on **all** hosts (controller and agents), with
``plugin_dir`` matching **where the ``.so`` actually is**. The code default is
``/usr/lib/spur``; ``install.sh`` with ``INSTALL_DIR=/opt/spur/bin`` places the
plugin in ``/opt/spur/lib/spur``. Copying the plugin to one path while leaving
``plugin_dir`` at the other means ``--mpi=pmix`` never loads it. Use an
**absolute path** — TOML does not expand ``$HOME``:

.. code-block:: toml

   [mpi]
   plugin_dir = "/usr/lib/spur"   # or /opt/spur/lib/spur — must match the installed .so
   pmix_tmpdir = "/tmp/spur-pmix"
   pmix_min_version = "4.1.0"

   [rlimits]
   memlock = "unlimited"

Create the PMIx scratch dir on every agent: ``sudo mkdir -p /tmp/spur-pmix && sudo chmod 1777 /tmp/spur-pmix``.

**``spurd`` for MPI.** Prefer a root agent. ``[rlimits] memlock`` only raises
the limit while ``spurd`` is still privileged. For an unprivileged agent
(a systemd ``User=`` other than root), set ``LimitMEMLOCK=infinity`` on the
unit so systemd raises the hard limit before dropping privileges. Without
root or that unit limit, ranks often keep a small hard memlock (often 8 MiB);
UCX then spins in ``ibv_reg_mr`` and ``MPI_Init`` never finishes. Register
``--address`` with a hostname/IP **other nodes can reach** (not a name that
resolves to ``127.0.0.1``, and not an internal name if peers use a different
FQDN). On Ubuntu ``libpmix2t64``, set hash GDS on the **server** (``spurd``
environment) as well as in rank ``env.sh`` (see below).

.. code-block:: ini

   [Service]
   User=root
   LimitMEMLOCK=infinity
   Environment=PMIX_MCA_gds=hash

**Start or restart daemons** after install or upgrade (controller first, then
agents). Example on an agent:

.. code-block:: bash

   pkill -x spurd || true
   nohup spurd --listen=[::]:6818 --config=/etc/spur/spur.conf \
     --controller http://controller.example:6817 >> /var/log/spurd.log 2>&1 &

Agent MPI environment (before the first job)
~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

Spur's rank wrapper sources ``${HOME}/spur/mpi/env.sh`` if that file exists
(submitter's home on the agent). Install it on **every** compute node; homes
are often not shared. Ubuntu ``libpmix2t64`` needs **hash GDS** on both
``spurd`` and the ranks — default shmem GDS fails against Spur's PMIx server.

On multi-NIC hosts, pin Open MPI TCP to the IPv4 interface that reaches peer
agents (``ip -br addr``). Unpinned ``btl=tcp`` may pick docker, overlay, or
IPv6-only NICs; **several tasks per node across two nodes** then hangs in
``MPI_Init`` even though a single-node or 1-task-per-node run may succeed.

GPU collectives need the same treatment one layer up. RCCL chooses its transport
independently of Open MPI, so ``OMPI_MCA_btl_tcp_if_include`` does not constrain
it, and ``NCCL_SOCKET_IFNAME`` must name the same NIC. Left unpinned, the symptom
matches the Open MPI one: one rank per host works and several ranks per host
across two hosts hangs.

.. code-block:: bash

   mkdir -p "$HOME/spur/mpi"
   cat > "$HOME/spur/mpi/env.sh" <<'EOF'
   export PMIX_MCA_gds=hash                          # Ubuntu libpmix2t64; omit if GDS already works
   export OPAL_PREFIX=/opt/openmpi                  # prefix used to build the application
   export LD_LIBRARY_PATH="${OPAL_PREFIX}/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
   export OMPI_MCA_btl_tcp_if_include=eth0           # fabric NIC that reaches peer agents
   export OMPI_MCA_oob_tcp_if_include=eth0
   export NCCL_SOCKET_IFNAME=eth0                    # RCCL sockets; the same NIC
   EOF

Build the application **on each agent** with that prefix's ``mpicc`` (the
controller often has no MPI compiler). The binary path in the batch script
must exist on every allocated node.

**Verify MPI wiring** from a host with CLI access **after** ``env.sh`` and
the MPI binary are in place:

.. code-block:: bash

   scontrol ping
   sinfo                                    # all agents idle/ready
   srun --mpi=list                          # expect: none, pmix
   srun --mpi=pmix -n4 /path/to/hello_mpi   # single-node smoke test
   srun --mpi=pmix -N2 -n2 /path/to/hello_mpi   # one rank per node: the layout most sensitive to a broken env.sh
   srun --mpi=pmix -N2 -n4 /path/to/hello_mpi   # 4 ranks total (2 per node)
   # Stronger multi-node check (same layout as a typical sbatch):
   # srun --mpi=pmix -N2 -n8 /path/to/hello_mpi
   # or: sbatch with -N 2 --ntasks-per-node=4 --mpi=pmix then srun --mpi=pmix ./hello_mpi

Multi-node ``--mpi=pmix`` requires a **uniform task layout**: ``-n`` must be
evenly divisible by ``-N`` (same number of tasks on every node). For example,
``-N2 -n4`` (two tasks per node) is valid; ``-N2 -n3`` is rejected at prepare
time because ranks cannot be split evenly across nodes.

For multi-node ``srun``, the command path and any binaries or scripts it
``exec``\ s must exist at the **same path on every participating agent** (for
example ``/tmp/hello_mpi`` on each node, not only on the submission host).

Expected ``hello_mpi`` output for ``-n4``: four lines with ``rank=0`` …
``rank=3`` and ``size=4`` on each.

Upgrade / rollout
~~~~~~~~~~~~~~~~~

1. Pick the new nightly (or pinned) tarball on GitHub or artifactory.
2. **Stop** ``spurctld`` and ``spurd`` on each host before replacing binaries
   (SCP or ``install.sh`` fails with "text file busy" while daemons are running).
   When copying manually, stage to ``/tmp`` then ``mv`` into ``~/spur/bin/``.
3. Run ``install.sh`` with the **same** ``INSTALL_DIR`` on the controller and
   **every** agent (replaces binaries and ``spur_mpi_pmix.so`` together).
4. Restart ``spurctld`` on the controller, then ``spurd`` on each agent.
5. Re-run the smoke tests above before returning the cluster to users.

Keep ``spurctld``, ``spurd``, and ``spur_mpi_pmix.so`` on the **same build**
across the cluster during an upgrade.

Architecture
~~~~~~~~~~~~

1. **``spurd``** loads ``spur_mpi_pmix.so`` and calls ``PMIx_server_init`` when a
   job with ``mpi = pmix`` is launched.
2. The plugin registers a namespace (``spur.<job_id>``) with Slurm-style
   topology metadata (``PMIX_NODE_MAP``, ``PMIX_PROC_MAP``, job/local size
   keys, ``PMIX_LOCAL_PEERS``, ``PMIX_LOCALLDR``, ``PMIX_TMPDIR``), then serves
   PMIx to application processes.
3. ``spurd`` runs every rank through a bash wrapper, including a node's only
   rank, because the wrapper is the one place ``env.sh`` and the aliases below
   are applied. A batch script that calls ``srun`` itself is a driver, not a
   rank, and runs unwrapped. With several ranks on a node the wrapper **forks
   one process per rank**, and each child receives a full
   ``PMIx_server_setup_fork`` environment (Slurm ``mpi_p_slurmstepd_task``
   parity) via ``spur_mpi_pmix_setup_fork_env`` in the plugin.
4. The wrapper sources ``env.sh`` and exports ``PMIX_SERVER_URI4`` /
   ``PMIX_SERVER_URI3`` aliases. Slurm-compatible ``SLURM_*`` twins remain set
   (same as Slurm under ``--mpi=pmix``).

The embedded PMIx server registers ``fence_nb`` once at ``PMIx_server_init``.
Single-node jobs never call it (OpenPMIx GDS handles modex locally). Multi-node
jobs use ``fence_nb`` to exchange modex blobs over TCP between agents (peer
addresses come from the controller allocation). The plugin does **not**
finalize/reinit PMIx when switching between single- and multi-node jobs on the
same agent.

Multi-node bootstrap uses a **two-phase** controller dispatch:

1. **PreparePmix** — each agent starts its PMIx server, binds the modex TCP
   listener, and verifies peer reachability before any rank exec.
2. **LaunchJob** with ``pmix_prepared=true`` — joins the prepared namespace and
   starts user processes.

If prepare fails on any node, the controller rolls back with **ReleasePmix** on
agents that succeeded and evicts the job with a descriptive ``state_reason``.
Partial launch failures also release prepared-but-unlaunched agents.

Modex timeouts are configurable under ``[mpi]`` (seconds; ``0`` = built-in default):

.. code-block:: toml

   modex_connect_timeout_secs = 5
   modex_fence_timeout_secs = 120
   modex_verify_timeout_secs = 30

Build the plugin from source (fallback)
~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

Use this only when the tarball plugin cannot load on your agents (missing
``libpmix.so``, undefined PMIx symbols, or libpmix version skew). **Build on the
same OS/glibc as the agent**, linking against the **agent's** ``libpmix.so``.

With libpmix development files (``pkg-config pmix``):

.. code-block:: bash

   cargo build --release -p spur-mpi-pmix
   sudo install -D target/release/spur_mpi_pmix.so /usr/lib/spur/spur_mpi_pmix.so

If ``pkg-config pmix`` is unavailable, compile on the agent against **that
node's** ``libpmix.so``. Include **and** link the **same** tree. Mixing vendor
Open MPI PMIx **headers** (``/usr/mpi/gcc/openmpi-*/include``, often PMIx 3.x)
with distro ``libpmix.so.2`` (OpenPMIx 5) produces a plugin that ``dlopen``s
then fails at runtime (``pmix_min_version``, missing symbols, or
``pmix_value_load`` crashes). Prefer Debian-style OpenPMIx:

- ``/usr/lib/x86_64-linux-gnu/pmix2/include`` (Debian/Ubuntu ``libpmix-dev``)

Example (adjust ``-I`` and ``libpmix`` paths for your agent):

.. code-block:: bash

   gcc -fPIC -Wall -O2 -shared -o spur_mpi_pmix.so \
     c/pmix_server.c c/modex_exchange.c \
     -Ic -Iinclude \
     -I/usr/lib/x86_64-linux-gnu/pmix2/include \
     /usr/lib/x86_64-linux-gnu/pmix2/lib/libpmix.so.2 \
     -pthread -Wl,-rpath,/usr/lib/x86_64-linux-gnu/pmix2/lib
   sudo install -D spur_mpi_pmix.so /usr/lib/spur/spur_mpi_pmix.so

Copying a plugin built on a mismatched dev environment (wrong glibc or
libpmix) can crash ``spurd`` at ``dlopen`` time.

Runtime requirements
~~~~~~~~~~~~~~~~~~~~

- **OpenPMIx** on the agent (plugin links ``libpmix`` at load time).
- **Open MPI** runtime libraries matching the application build (``mpicc`` /
  ``LD_LIBRARY_PATH`` / ``OPAL_PREFIX``). Spur does **not** invoke ``mpirun``
  for ``--mpi=pmix`` (Slurm direct-launch parity).
- Application binaries built against the **same** Open MPI install you use at
  runtime (consistent ``LD_LIBRARY_PATH`` / ``OPAL_PREFIX``).

``plugin_dir`` must match where the ``.so`` lives. The code default is
``/usr/lib/spur``. ``install.sh`` with ``INSTALL_DIR=/opt/spur/bin`` uses
``/opt/spur/lib/spur`` — set ``plugin_dir`` to that path, or copy the plugin
to ``/usr/lib/spur``.

Complete ``[mpi]`` plus ``env.sh``, hash GDS, and (on multi-NIC hosts) TCP
interface pinning **before** the first job; see **Agent MPI environment** above.

Submit PMIx jobs
~~~~~~~~~~~~~~~~

Finish the agent environment first. Then:

.. code-block:: bash

   srun --mpi=pmix -n4 ./hello_mpi
   srun --mpi=pmix -N2 -n8 ./hello_mpi    # 4 ranks/node × 2 nodes; needs TCP NIC pin on multi-NIC hosts

Typical batch script (binary must exist at this path on **every** allocated node):

.. code-block:: bash

   #!/bin/bash
   #SBATCH -J hello-mpi
   #SBATCH -N 2
   #SBATCH --ntasks-per-node=4
   #SBATCH -t 01:00:00
   #SBATCH --mpi=pmix

   cd "$SLURM_SUBMIT_DIR"
   srun --mpi=pmix ./hello_mpi

Submit from a host with ``PATH`` and ``SPUR_CONTROLLER_ADDR`` set. Look for
``spur-<jobid>.out`` on an allocated agent if homes are not shared. Expect
eight ``rank=… size=8`` lines.

Inside an interactive allocation (``salloc``), enable PMIx per step:

.. code-block:: bash

   srun --mpi=pmix -n4 ./hello_mpi

Minimal ``hello_mpi`` (build on the agent with ``mpicc``):

.. code-block:: c

   #include <mpi.h>
   #include <stdio.h>
   int main(int argc, char **argv) {
       int rank, size;
       MPI_Init(&argc, &argv);
       MPI_Comm_rank(MPI_COMM_WORLD, &rank);
       MPI_Comm_size(MPI_COMM_WORLD, &size);
       printf("rank=%d size=%d\n", rank, size);
       MPI_Finalize();
       return 0;
   }

Expected result for ``-n4``: four lines with ``rank=0`` … ``rank=3`` and
``size=4`` on each.

Application scripts should **avoid**:

- ``OMPI_MCA_ess=env`` — conflicts with Spur's embedded PMIx server.
- Forcing ``OMPI_MCA_pmix=ext3x`` on Open MPI 4.1 (use the default ``pmix3x``
  component, or omit the variable).
- Mixing library paths from different Open MPI installations.
- Putting distro ``libpmix`` on the application's ``LD_LIBRARY_PATH`` when the
  binary was built against vendor Open MPI ``pmix3x`` (and the reverse).

Operational notes
~~~~~~~~~~~~~~~~~

- Set ``SPUR_MPI_DEBUG=1`` in ``spurd`` environment for plugin debug logs.
- Each agent holds at most 64 active PMIx namespaces; additional concurrent
  ``--mpi=pmix`` jobs on the same node fail until a job finishes.
- Single-node and multi-node PMIx jobs can run back-to-back on the same agent
  (for example a single-node smoke test followed by a multi-node job). Single-node
  jobs use local GDS modex; multi-node jobs use TCP modex via ``fence_nb``.
- Multi-node ``--mpi=pmix`` is not supported on K8s virtual agents (the
  ``spur-k8s`` in-cluster agent returns ``Unimplemented`` for ``PreparePmix``).
- Multi-node ``--mpi=pmix`` requires agent addresses in the cluster registry to
  be reachable from every node in the allocation. Hostnames and IPv4 literals
  are resolved via DNS; modex TCP listens on a port hashed from the job and step
  ids into ``16819``-``24818``. Unrelated steps can hash onto the same port. The
  step that loses the race fails to start and logs ``modex bind port <port> for
  job <j> step <s> failed: Address already in use``; the step already holding the
  port keeps running, because every modex frame is checked against the listener's
  job and step before it is acted on.
- Modex timeouts travel with ``PreparePmix`` in ``PmixLaunchPlan`` (``0`` =
  agent ``[mpi]`` defaults). Keep ``[mpi]`` modex timeout settings identical
  across all agents when not passing explicit values.
- Multi-rank ``--mpi=pmix`` steps use the same per-rank fork + ``setup_fork``
  path as batch jobs. Spur CPU bind (``--cpu-bind``) and per-rank GPU
  partitioning (of ``SPUR_LOCAL_GPUS`` in a step with GPUs of its own, else
  ``SPUR_JOB_GPUS``) apply through the fork wrapper.
- Batch stdout (``spur-<jobid>.out``) is often written on an **allocated agent**,
  not the submission host, when those filesystems are not shared.
- A job may sit in ``COMPLETING`` after ranks have already printed and
  ``ExitCode=0:0``. Check the ``.out`` file before assuming ``MPI_Init`` hung.
  A hang looks like ~100 % CPU on the rank processes and an empty ``.out``
  until cancel.

.. _mpirun-setup:

MPI via mpirun
--------------

``--mpi=mpirun`` launches ``mpirun`` as an external process and lets PRRTE
place daemons via ``srun`` (``plm:slurm``).  No Spur PMIx plugin is needed on
this path — PRRTE hosts its own PMIx server.

Agent prerequisites
~~~~~~~~~~~~~~~~~~~

Install on **every agent** that will run ``--mpi=mpirun`` jobs:

.. code-block:: bash

   # Ubuntu / Debian
   sudo apt-get install -y libopenmpi-dev openmpi-bin libpmix-dev

   # RHEL / Rocky / Alma
   sudo dnf install -y openmpi openmpi-devel pmix-devel
   # then: source /etc/profile.d/modules.sh && module load mpi/openmpi-x86_64

Verify the Slurm integration plugins are compiled in (``plm:slurm`` places
daemons via ``srun``; ``ras:slurm`` reads the allocation from
``SLURM_NODELIST`` / ``SLURM_TASKS_PER_NODE``):

.. code-block:: bash

   ompi_info --all 2>/dev/null | grep -E 'plm.*slurm|ras.*slurm'
   # expected: plm: slurm  and  ras: slurm

Without ``plm:slurm``, PRRTE falls back to SSH for daemon placement
(``plm:rsh``), which requires passwordless SSH between compute nodes.

Validated versions: Open MPI 4.1.6 (ORTE) and Open MPI 5.0.7 (PRRTE).  Both
select ``plm:slurm`` when ``SLURM_JOBID`` is in the environment.  Spur's
``srun --version`` outputs ``slurm 23.11.0 (spur X.Y.Z)``, which satisfies
PRRTE's ``plm:slurm`` version check.

Submit mpirun jobs
~~~~~~~~~~~~~~~~~~

.. code-block:: bash

   # srun launches mpirun on node 0; PRRTE places daemons via srun
   srun --mpi=mpirun -N 2 -n 8 --gres=gpu:8 ./hello_mpi

   # Batch: the script calls mpirun directly; PRRTE auto-detects the allocation
   sbatch -N 2 -n 8 --gres=gpu:8 train.sh
   # inside train.sh:  mpirun -np 8 --bind-to none ./hello_mpi

Spur sets ``SLURM_TASKS_PER_NODE`` in the ``N(xM)`` format that ``ras:slurm``
requires.  No hostfile is needed.

``--mpi=mpirun`` appears in ``srun --mpi=list``.

Submitting Jobs
---------------

.. code-block:: bash

   cat > train.sh << 'EOF'
   #!/bin/bash
   #SBATCH --job-name=distributed-training
   #SBATCH -N 2
   #SBATCH --ntasks-per-node=8
   #SBATCH --gres=gpu:mi300x:8
   #SBATCH --time=4:00:00
   #SBATCH --script-placement=all-nodes

   torchrun \
       --nnodes=$SPUR_NNODES \
       --node_rank=$SPUR_NODE_RANK \
       --master_addr=$(echo $SPUR_PEER_NODES | cut -d: -f1) \
       --master_port=29500 \
       --nproc_per_node=$SPUR_TASKS_PER_NODE \
       train.py
   EOF

   spur submit train.sh

The script starts one ``torchrun`` per node, so it asks to run on every node.
Without ``--script-placement=all-nodes`` a cluster whose default is
``batch-host`` would run it on the first node only, and ``torchrun`` would wait
forever for the other ranks. See :ref:`submit-script-placement`.

Environment Variables
---------------------

Each node that runs the script in a multi-node job receives:

.. list-table::
   :header-rows: 1

   * - Variable
     - Example
     - Description
   * - ``SPUR_JOB_ID``
     - ``42``
     - Job ID
   * - ``SPUR_NNODES``
     - ``2``
     - Total nodes in allocation
   * - ``SPUR_TASK_OFFSET``
     - ``0`` or ``8``
     - This node's starting task index
   * - ``SPUR_PEER_NODES``
     - ``10.44.0.2:6818,10.44.0.3:6818``
     - All nodes in the allocation
   * - ``SPUR_CPUS_ON_NODE``
     - ``128``
     - CPUs allocated on this node

GPU Isolation
-------------

Spur restricts a job to its allocated GPUs in two layers:

- **Visibility.** The allocated device ordinals are exported into the standard GPU
  runtime variables — ``ROCR_VISIBLE_DEVICES``, ``CUDA_VISIBLE_DEVICES``, and
  ``GPU_DEVICE_ORDINAL``, plus ``HIP_VISIBLE_DEVICES`` counting from zero because
  ROCr renumbers what it leaves visible. This layer is advisory: a job that
  overwrites them sees
  every GPU on the node again. A root ``spurd`` additionally runs the batch payload
  in a mount namespace where ``/dev/dri`` is replaced by a tmpfs carrying only the
  job's own render nodes, so a job allocated no GPUs finds that directory empty.
  Every mount there is best-effort and none of it is a boundary — that is the next
  layer's job.
- **Access.** With ``[cgroup] constrain_devices`` (on by default) the job's cgroup
  carries a default-deny BPF device filter, so opening the device node of a GPU the
  job was not allocated fails with ``EPERM`` in the kernel, whatever the
  environment says.

The filter is attached to the job's cgroup, so it covers every process the agent
starts for the job: the batch payload, ``srun`` steps, ``spur exec``, and
interactive attach alike. Installing it needs ``CAP_BPF`` and ``CAP_NET_ADMIN`` (or
``CAP_SYS_ADMIN``) — a cgroup-device program is a net-admin program type, so ``CAP_BPF``
alone is not enough. An agent without them logs a warning and runs the job with no
device isolation, unless ``[cgroup] required`` is set, which refuses the job instead. See
:ref:`cgroup-containment-gaps`.

See Also
--------

- :doc:`ansible`
- :doc:`upgrading`
- :doc:`uninstalling`
- :doc:`/admin-guide/configuration`
