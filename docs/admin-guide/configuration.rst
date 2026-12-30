Configuration Reference (spur.conf)
===================================

``spur.conf`` is a TOML file describing controller, node, accounting, scheduling,
and network settings. The default location is ``/etc/spur/spur.conf`` (the Ansible
layout installs it at ``<spur_home>/etc/spur.conf``). Only ``cluster_name`` is
required; every section has a default and may be omitted, and unknown keys are
silently ignored. The controller validates the file on load.

The sections below are grouped by subsystem. Every field lists its type, default,
and meaning.

.. note::

   ``spurctld`` reads every section of ``spur.conf``. ``spurd`` reads the same file
   but only for local agent settings (``[hooks]``, ``[devices]``, ``rlimits.memlock``,
   ``[cgroup]``, ``[cluster]``, ``[mpi]``, and ``[spurd]``); its identity and
   networking come from CLI flags.
   Node CPU, memory, and GRES are reported by each agent when it registers;
   ``[[nodes]]`` overlays scheduling policy onto nodes that have already registered.
   The exception is ``cpus`` / ``memory_mb`` / ``reserved_memory_mb``, which cap the
   agent-reported CPU and memory (see the ``[[nodes]]`` table below); GRES is always
   agent-reported.

Minimal configuration
----------------------

A working single-node configuration needs a cluster name and one partition; nodes
join by registering, so the ``[[nodes]]`` block below is optional and only tags
them for ``--constraint`` matching. Accounting, WireGuard, and the k0s cluster
manager are all off unless explicitly configured.

.. code-block:: toml

   cluster_name = "mi300x-cluster"

   [controller]
   listen_addr = "[::]:6817"
   state_dir = "/var/spool/spur"
   max_batch_requeue = 5

   [scheduler]
   plugin = "backfill"
   interval_secs = 1
   max_jobs_per_cycle = 10000
   fairshare_halflife_days = 14

   [accounting]
   database_url = "postgresql://spur:spur@localhost/spur"

   [auth]
   plugin = "none"

   [[partitions]]
   name = "gpu"
   default = true
   state = "UP"
   nodes = "mi300,mi300-2"
   max_time = "7-00:00:00"
   default_time = "1:00:00"
   min_nodes = 1
   priority_tier = 1

   [[nodes]]
   names = "mi300,mi300-2"
   features = ["mi300x", "rocm6"]
   weight = 1

The full annotated example — including label selectors, account restrictions, and
the k0s cluster manager — lives at ``examples/spur.conf`` in the repository.

.. _reload-scope:

Applying configuration changes
------------------------------

After editing ``spur.conf``, ``scontrol reconfigure`` re-reads the file and applies
it to the running controller, which makes the file authoritative: runtime-only
changes made with ``scontrol update`` are overwritten by the file's values.
``spurctld`` does not reload on ``SIGHUP`` — ``scontrol reconfigure`` is the only
trigger.

Not every field can be applied to a running daemon. Each section below records what
its fields need in a **Reload** column — or, where every field in a section shares
the same scope, in a single ``Reload:`` line above the table:

.. list-table::
   :header-rows: 1
   :widths: 22 78

   * - Reload
     - Meaning
   * - Live
     - Applied by ``scontrol reconfigure``; no restart needed.
   * - Restart
     - Read once when ``spurctld`` starts. ``reconfigure`` re-reads the value but
       does not apply it; restart the controller.
   * - Agent restart
     - Consumed by ``spurd`` on each compute node. ``reconfigure`` reaches only the
       controller, so restart ``spurd`` on every node.
   * - Client
     - Read by the ``spur`` CLI from the submitting host on each invocation. Neither
       ``reconfigure`` nor a daemon restart applies.
   * - Not implemented
     - Parsed and validated, but no code consumes it. Setting it has no effect.

The restart-only set mirrors Slurm, where ports, ``StateSaveLocation``, ``AuthType``,
and the plugin set also require a daemon restart.

.. _reconfigure-ha:

**In an HA cluster, live settings apply on every controller.** ``reconfigure`` is
handled by the Raft leader, which reads its own ``spur.conf`` and saves every
**Live** field through the write-ahead log. Each controller applies the saved
settings when the entry commits, so a leader change keeps them in force, including
node features, weight and resource caps from ``[[nodes]]``. ``[[partitions]]`` and
the optional ``admission.node_names`` list replicate the same way.

The saved settings then take precedence over the file for Live fields:

- A controller that restarts applies the saved settings, not a newer edit of its
  file. A controller whose file differs from the saved settings logs a warning,
  after startup and each time settings are saved. Editing ``spur.conf`` and
  restarting a controller no longer applies a Live field; run
  ``scontrol reconfigure``.
- Before the first ``reconfigure`` nothing is saved and each controller uses its own
  file, as in earlier releases. The first ``reconfigure`` always saves the settings,
  even when the leader's file is unchanged, so that followers started on an older
  file converge.
- **Restart** fields are never saved, which keeps ``accounting.database_url``,
  ``auth.jwt_key`` and ``auth.jwt_key_file`` out of the log. Each controller keeps
  the value it started with; ``reconfigure`` does not load a new one. The same goes
  for fields only ``spurd`` or the CLI reads, such as ``[hooks] prolog``.
- Live fields are saved as they are written. A ``[notifications] webhook_url`` or
  ``smtp_command``, a ``[power]`` command or a health-check command that embeds a
  credential is stored in the Raft log and snapshots under
  ``controller.state_dir``, next to the job scripts already kept there. Keep that
  directory readable by the controller's user only.
- Saved settings include commands the controllers run and the ``[auth]`` role
  lists, and every controller applies what the Raft log says. Allow connections
  to ``controller.raft_listen_addr`` from the other controllers only.
- The file that is read is the current leader's. Keep ``spur.conf`` identical on
  every controller, or each one that differs logs the warning above.
- To undo a change, restore the file on the leader and run ``reconfigure`` again.
  Nothing clears the saved settings.

What does not travel is the content of files that ``spur.conf`` only names:

- ``[topology] file`` and ``[topology.external] block_file``: each controller loads
  its own copy when ``reconfigure`` runs. The leader loads its copy before saving;
  the others load theirs just after they apply the settings, and until then keep
  the topology they were running. A controller whose copy is missing or invalid
  keeps its running topology and logs an error (see :doc:`topology`); the
  ``reconfigure`` itself still succeeds. Fix the file there and run ``reconfigure``
  again, which makes every controller reload its copy.
- ``[hooks] job_submit`` and ``job_submit_lua``: only the leader checks the script
  before applying. A controller without the script logs an error and, once it
  leads, fails submissions until the script is installed.

Install these files on every controller before running ``reconfigure``.

A ``[[nodes]]`` change to spec cores or ``restricted_cores_per_gpu`` still needs a
restart of every controller. While controllers differ in those fields, each keeps
its own ``[[nodes]]`` blocks, Live fields such as ``features`` and ``cpus``
included, and logs a warning; the other saved settings apply. Run ``reconfigure``
once every controller has restarted on the new file.

Finish a controller upgrade before running ``reconfigure``: a controller older
than this feature cannot read the saved-settings entry and stops applying the log
until it is upgraded. It also refuses a snapshot that carries saved settings,
rather than dropping them. While a majority of the controllers is that old the
entry could not commit at all, and every later write, job submissions included,
would wait behind it. Before the first save the leader therefore asks the other
controllers, and refuses the ``reconfigure`` unless it and the controllers that
confirm they can read the entry make a majority. One that does not answer is not
counted as confirmed. The refusal starts with ``reconfigure refused: too few
controllers can read saved live settings`` and lists the controllers that are
older and those that did not answer.

Resource caps are applied by the controller when it stores a node's inventory, so a
controller that predates cap support stores the raw agent-reported inventory
uncapped. During a rolling upgrade, caps are only guaranteed once **every**
controller runs a cap-aware build; until then a failover to an old controller can
admit against the uncapped inventory. Finish the controller upgrade before relying
on caps for oversubscription/OOM protection.

.. warning::

   A partition removed from ``spur.conf`` is skipped rather than deleted when it
   still has active jobs, or when a reservation bound to it is used by a running
   job. Otherwise its bound reservations are deleted with it (see
   :doc:`reservations`). ``scontrol reconfigure`` reports success either way, and
   the skip is recorded only in the controller log. Drain a partition before
   removing it from the file.

Top-level keys
--------------

.. list-table::
   :header-rows: 1
   :widths: 18 18 14 14 36

   * - Field
     - Type
     - Default
     - Reload
     - Description
   * - ``cluster_name``
     - string
     - **(required)**
     - Restart
     - Cluster name. An empty value fails to load with ``missing required field:
       cluster_name``. Reported by ``scontrol show config``, which reads it from
       the live controller rather than the login node's local config. The signing
       keys are bound to it at startup, so restart every controller to change it.
   * - ``licenses``
     - table<string, integer>
     - ``{}``
     - Live
     - Cluster-wide license pool, e.g. ``{ fluent = 20, comsol = 5 }``. Jobs
       consume licenses via ``--licenses``. Availability is derived as total minus
       in-use, so changing a total cannot strand a running job's holding.

``[controller]``
----------------

Controller daemon (``spurctld``) network endpoints, state storage, job-ID range,
and Raft high-availability topology.

For what ``spurctld`` does on an unrecoverable Raft error, see
:ref:`the native-host deployment guide <spurctld-fatal-raft-error>`.

.. list-table::
   :header-rows: 1
   :widths: 24 12 18 14 32

   * - Field
     - Type
     - Default
     - Reload
     - Description
   * - ``listen_addr``
     - string
     - ``"[::]:6817"``
     - Restart
     - gRPC listen address serving ``SlurmController`` and ``SlurmAccounting``.
   * - ``rest_addr``
     - string
     - ``"[::]:6820"``
     - Restart
     - REST API listen address.
   * - ``hosts``
     - [string]
     - ``["localhost"]``
     - Client
     - Controller hostname(s); the first is primary. The CLI builds failover
       endpoints from these hosts plus the port of ``listen_addr``. Read by the
       CLI on each invocation, not by ``spurctld``.
   * - ``state_dir``
     - string
     - ``"/var/spool/spur"``
     - Restart
     - Ignored by ``spurctld``, which always uses its ``--state-dir`` flag
       (itself defaulting to ``/var/spool/spur``). A root ``spurd`` keeps job spool
       folders in ``/var/spool/spur``, so it must stay root-owned; see
       :ref:`spool root ownership <spool-root-ownership>`. Read by ``spurd`` as the
       fallback root for the supervisor session spool that lets running jobs
       survive an agent restart, used when neither the agent's ``--state-dir``
       flag nor ``SPUR_STEPD_STATE_DIR`` is set. Changing it relocates that
       spool on every node sharing this file, so restarted agents no longer
       find the sessions they left behind; drain the nodes before changing it.
   * - ``max_job_id``
     - integer
     - ``999999999``
     - Not implemented
     - Intended as the job-ID wrap point. No code consumes it. Job IDs are 32-bit
       unsigned and stored as 64-bit in the accounting database, so ids above
       ``i32::MAX`` are recorded correctly; the counter still wraps to zero past
       ``u32::MAX`` and would re-issue ids that collide with existing rows.
   * - ``first_job_id``
     - integer
     - ``1``
     - Restart
     - Job ID assigned to the first submitted job.
   * - ``peers``
     - [string]
     - ``[]``
     - Restart
     - Raft HA peers as ``"host:port"``. Empty means single-node. The list must be
       identically ordered on every controller — node IDs derive from position.
       Example: ``["node1:6821", "node2:6821", "node3:6821"]``.
   * - ``node_id``
     - integer
     - none
     - Restart
     - This controller's Raft ID. Normally unset (single-node always uses ``1``).
       When set it must fall in ``1..=peers.len()`` and equal this host's position
       in ``peers``.
   * - ``raft_listen_addr``
     - string
     - ``"[::]:6821"``
     - Restart
     - Internal Raft gRPC listen address, separate from the client API.
   * - ``heartbeat_timeout_secs``
     - integer
     - none
     - Restart
     - Seconds without a heartbeat before the leader flags a node not-responding
       (no new work, running jobs untouched) and checks on it. Unset by default;
       the controller applies a 90-second fallback when absent. A ``spurd`` node
       whose agent still answers is kept; one that fails the check on two
       consecutive health passes is marked Down. Jobs on a Down node end as
       ``NODE_FAIL`` (``CANCELLED`` if already being cancelled); a job submitted
       with ``--requeue`` goes back to the queue, and is held there after
       ``max_batch_requeue`` requeues. Any run the job's nodes kept going is
       stopped when they heartbeat again, or when the job is relaunched there
       (see :ref:`requeued-run-upgrade-notes` for older agents). Also bounds how
       long a returning node's recovery is held while it still reports runs the
       controller ended or requeued, after which it is drained for an operator:
       the hold lasts this long, or the node's kill, cleanup, and epilog budget
       plus one heartbeat interval if that is longer. See :ref:`node-liveness`.
   * - ``health_tick_secs``
     - integer
     - ``30``
     - Restart
     - Seconds between node-health passes. After winning a Raft election the
       controller withholds DOWN marking for ``max(heartbeat_timeout_secs,
       health_tick_secs)`` so heartbeats can refresh. No node is flagged
       not-responding in that window, so a silent node can still take new work.
       Must be ``>= 1``.
   * - ``max_stale_node_fraction``
     - float
     - ``0.5``
     - Restart
     - Largest fraction of watched nodes that may be suspect in one health
       pass: nodes that fail their liveness probe, operator-managed nodes past
       the heartbeat timeout, and, when either of those is present, nodes that
       have missed a heartbeat (silent for ``heartbeat_timeout_secs`` minus
       ``health_tick_secs``, kept between 35 and 45 seconds). Nodes whose agent
       answers do not count. Watched nodes exclude ``DOWN``, drained
       (``drain``), and suspended ones; draining (``drng``) and operator-managed
       nodes are watched. Above the limit (rounded down, never below one node,
       so a single silent node never trips it), the leader assumes the fault is
       on its side, marks none of them Down, operator-managed ones included,
       and logs an error. Must be greater than ``0`` and at most ``1``; ``1``
       turns the check off. See :ref:`node-liveness`.
   * - ``max_batch_requeue``
     - integer
     - ``5``
     - Live
     - Maximum automatic requeues (excluding preemption) before a job is held with
       ``JobHoldMaxRequeue``. A held job's resources are released at once; a
       node that still runs its process is told to stop it on the node's next
       heartbeat (see
       :ref:`held jobs still running <held-job-still-running>`). Must be
       ``>= 1``; ``0`` is a validation error.
   * - ``max_launch_backoff_secs``
     - integer
     - ``300``
     - Live
     - Upper bound on the exponential backoff applied before retrying a failed
       job launch.
   * - ``hold_on_prolog_fail``
     - bool
     - ``true``
     - Live
     - Hold a batch job whose compute-node ``prolog`` fails instead of retrying
       it on another node, with or without ``--requeue``. Slurm's equivalent is
       the inverse, ``SchedulerParameters=nohold_on_prolog_fail``. See
       :ref:`prolog-failure`.
   * - ``terminal_job_retention_secs``
     - integer
     - ``3600``
     - Live
     - How long a completed job stays in controller memory before eviction.
       Accounting rows in PostgreSQL are unaffected. With accounting enabled, a
       job whose preemption counts are not yet exported can stay up to 24 hours
       longer (see :ref:`preemption-outcome-export`).
   * - ``dispatch_reject_cooldown_secs``
     - integer
     - ``30``
     - Live
     - How long a node is skipped for dispatch after rejecting a launch or
       failing to be reached.
   * - ``agent_connect_timeout_secs``
     - integer
     - ``5``
     - Live
     - Budget for establishing a controller-to-agent connection. Range 0-600.
       ``0`` falls back to the operating system's TCP timeout, which is
       typically around two minutes and is not configurable from here.
   * - ``agent_keepalive_interval_secs``
     - integer
     - ``10``
     - Live
     - HTTP/2 ping interval on an open agent connection. Range 0-600. ``0``
       disables keepalive entirely. Pings are sent while a request is in flight, so
       this is what detects a node that accepted the connection and then went
       silent — total detection time is roughly this plus
       ``agent_keepalive_timeout_secs``. Lower it for faster detection at the
       cost of more ping traffic per node; raise it if an agent
       implementation objects to frequent pings.
   * - ``agent_keepalive_timeout_secs``
     - integer
     - ``10``
     - Live
     - How long to wait for a ping response before dropping the connection.
       Range 1-600 whenever keepalive is on; ``0`` is rejected because it
       marks every ping overdue the moment it is sent. Ignored entirely when
       ``agent_keepalive_interval_secs`` is ``0``.
   * - ``dispatch_timeout_secs``
     - integer
     - ``300``
     - Live
     - Ceiling on a single launch, allocation-register, or multi-node PMIx
       prepare RPC to an agent. The agent runs the node prolog and any
       container image unpack before it answers, and the node epilog too when
       the launch then fails, so this must exceed your slowest prolog plus
       ``[hooks] epilog_timeout_secs`` and 11 seconds. Range 0-86400;
       ``0`` disables it. A node that has died or become unreachable is
       detected sooner by channel keepalive, when keepalive is enabled; an
       agent that is still running but whose launch never completes is
       bounded only by this value. A node that exceeds it is skipped for new
       dispatch for the same span, and is not marked down, so it still
       appears available in ``sinfo`` while being skipped.

       Also sets how long a newly elected leader waits before reclaiming a
       placement reserved by a dispatch the previous leader never
       confirmed: ``2 ×`` this value, to cover a two-phase PMIx dispatch
       where each phase gets its own full budget. Raising this value
       toward its max therefore also raises how long a node can sit
       idle-but-charged after a failover.
   * - ``shutdown_grace_secs``
     - integer
     - ``10``
     - Restart
     - How long ``spurctld`` waits, after ``SIGTERM`` or ``SIGINT``, for
       in-flight RPCs to drain before forcing shutdown. An ``srun`` step holds
       its RPC open for the step's whole runtime, so this bounds how long a
       restart takes while steps are running. Range 0-86400; ``0`` waits
       indefinitely, and a repeated ``SIGTERM`` or ``SIGINT`` does not end that
       wait, only ``SIGKILL`` does.

       The default suits most sites. Keep it well below
       ``heartbeat_timeout_secs``: the draining controller answers no
       heartbeats but still checks node health, so a grace within 35 seconds of
       that timeout (one heartbeat interval plus the flush) lets a full drain
       flag nodes not-responding and mark operator-managed nodes, which it
       cannot probe, ``DOWN``. So can ``0``, whose drain has no bound.
       ``spurctld`` warns at startup in either case. Also keep the grace,
       plus up to 5 seconds for the accounting flush that follows, below your
       service manager's stop timeout (systemd ``TimeoutStopSec``, Kubernetes
       ``terminationGracePeriodSeconds``): a ``SIGKILL`` from that timeout skips
       the flush. Requests still running when the grace period ends are only cut
       off at exit, so the flush is best-effort for accounting rows they write
       late.
   * - ``script_placement``
     - string
     - ``"auto"``
     - Live
     - Where a batch script runs when its job does not say: ``"auto"`` (on the
       first allocated node when the script itself calls ``srun``, ``mpirun``, or
       ``mpiexec``, otherwise on every node), ``"batch-host"`` (on the first
       allocated node only, as in Slurm), or ``"all-nodes"``. For a Kubernetes
       cluster job ``"auto"`` means ``"batch-host"``. Users override it
       per job with ``sbatch --script-placement`` or ``SBATCH_SCRIPT_PLACEMENT``.
       Applied when a job is dispatched, so a reconfigure reaches every job that
       has not started yet. Batch jobs never run on Kubernetes operator nodes.
       ``"batch-host"`` and ``"all-nodes"`` need every node's ``spurd`` to be this
       release or newer: until a node is upgraded, a job it would launch
       differently waits for upgraded nodes instead of running there. See
       :ref:`submit-script-placement` and :ref:`upgrading-script-placement`.

``[spurd]``
-----------

``spurd``'s own channel and RPC tuning for its connection to the controller — the
inverse direction of ``[controller] agent_connect_timeout_secs`` /
``agent_keepalive_interval_secs`` / ``agent_keepalive_timeout_secs`` above, which
bound the controller's connections to agents instead.

**Reload: Agent restart.**

.. list-table::
   :header-rows: 1
   :widths: 28 10 12 50

   * - Field
     - Type
     - Default
     - Description
   * - ``controller_connect_timeout_secs``
     - integer
     - ``2``
     - Budget for establishing spurd's connection to the controller. Range 0-600;
       ``0`` falls back to the OS TCP timeout. Deliberately shorter than
       ``[controller] agent_connect_timeout_secs``'s default of ``5``: this only
       bounds the dial, which a controller that accepts TCP and never engages at
       the app layer still completes quickly, so a short budget just means
       spurd fails over to another configured endpoint sooner.
   * - ``controller_keepalive_interval_secs``
     - integer
     - ``10``
     - HTTP/2 ping interval on spurd's open connection to the controller. Range
       0-600. ``0`` disables keepalive entirely. This is what detects a
       controller that accepted the connection and then went silent — total
       detection time is roughly this plus ``controller_keepalive_timeout_secs``.
   * - ``controller_keepalive_timeout_secs``
     - integer
     - ``5``
     - How long spurd waits for a ping response before dropping the connection.
       Range 1-600 whenever keepalive is on; ``0`` is rejected because it marks
       every ping overdue the moment it is sent. Ignored entirely when
       ``controller_keepalive_interval_secs`` is ``0``.
   * - ``controller_rpc_timeout_secs``
     - integer
     - ``10``
     - Ceiling on a single register/heartbeat/deregister/recovery RPC to the
       controller. These are fast, bounded calls — unlike a controller-to-agent
       launch — so a hung one means wedged, not slow. Range 1-86400; ``0`` is
       rejected (it would fail every RPC instantly rather than bound a hang).
   * - ``controller_failover_cooldown_secs``
     - integer
     - ``60``
     - How long a controller endpoint that just failed to dial or answer is
       deprioritized in favor of another configured endpoint, so it can't
       "recapture" every reconnect attempt before the next one is due. A
       heartbeat that fails this way is retried at once on the next endpoint,
       so one broken controller does not cost the node a beat. Range 0-86400;
       ``0`` disables the cooldown and that retry.
   * - ``native_mint_timeout_secs``
     - integer
     - ``5``
     - Ceiling on one native-auth credential mint over the local Unix socket.
       Only consulted under ``[auth] plugin = "spur"``. The mint read runs
       inside a synchronous tonic interceptor, so this is the only thing that
       bounds a mint that accepts the connection and never replies — an
       ``async`` timeout around the RPC cannot preempt it. Range 1-60 (a fast
       local call, bounded tighter than the RPC/cooldown fields above).

``[accounting]``
----------------

PostgreSQL-backed accounting, fairshare, and QOS enforcement. Accounting runs
in-process inside ``spurctld`` (served on port 6817) — there is no separate
``slurmdbd``.

.. list-table::
   :header-rows: 1
   :widths: 24 10 20 14 32

   * - Field
     - Type
     - Default
     - Reload
     - Description
   * - ``database_url``
     - string
     - ``""``
     - Restart
     - PostgreSQL connection string. A non-empty value enables accounting; empty
       disables it entirely. Example: ``"postgresql://spur:spur@localhost/spur"``.
       The controller connects in the background and retries with backoff, so an
       unreachable database at startup does not stop it from connecting later.
   * - ``fairshare_refresh_secs``
     - integer
     - ``300``
     - Restart
     - How often (seconds) to refresh fairshare and QOS caches from the database.
       The interval is baked into the refresh loops when they are spawned.
   * - ``grp_wall_window_days``
     - integer
     - ``14``
     - Restart
     - Trailing window over which a QOS's wall-clock consumption is measured for
       the ``grpwall`` limit. Must be between ``1`` and ``3650``; a zero window
       would measure nothing and silently stop every ``grpwall`` budget applying,
       so it is rejected at startup. Independent of
       ``scheduler.fairshare_halflife_days``: that fades usage for priority
       scoring, this is a hard budget cutoff.
   * - ``default_qos``
     - string
     - ``""``
     - Live
     - Cluster-wide fallback QOS, applied at submit when a job resolves to no QOS
       (the analog of Slurm's ``normal``). Must name an existing QOS; empty means
       no fallback.
   * - ``require_qos``
     - bool
     - ``false``
     - Live
     - Reject at submit any job that still has no QOS after the resolution chain.
       Mirrors Slurm's ``AccountingStorageEnforce=qos``.
   * - ``require_association``
     - bool
     - ``false``
     - Live
     - Reject at submit any job whose user resolves to no account: no
       ``--account`` given and no default account on file. Unconditional, like
       ``require_qos``. Mirrors Slurm's ``AccountingStorageEnforce=associations``.
   * - ``txn_retention_days``
     - integer
     - unset
     - Restart
     - Delete admin audit-log (``txn``) rows older than this many days. Unset (the
       default) or ``0`` disables purging (rows kept forever, matching Slurm's
       default purge-off behavior); a positive value enables it. See :doc:`accounting`.

See :doc:`accounting` for how ``default_qos`` and ``require_qos`` interact with the
per-job QOS resolution chain, and how ``require_association`` interacts with the
per-job account resolution chain.

``[scheduler]``
---------------

Scheduling loop cadence, per-cycle limits, and fairshare decay.

.. list-table::
   :header-rows: 1
   :widths: 28 10 16 14 32

   * - Field
     - Type
     - Default
     - Reload
     - Description
   * - ``plugin``
     - string
     - ``"backfill"``
     - Restart
     - Scheduler plugin name. Backfill is the only implemented scheduler; this
       value is a display label reported by ``sdiag`` and does not select an
       algorithm.
   * - ``interval_secs``
     - integer
     - ``1``
     - Live
     - How long, in seconds, the scheduler sleeps before it runs again when nothing
       wakes it. A job submission or a ``scontrol reconfigure`` wakes it at once. It
       does not bound how long a pass takes: after a longer pass, the next one
       starts right away. Also used for the requeue hold
       (``2 x interval_secs + 3``) and the launch backoff.
   * - ``max_jobs_per_cycle``
     - integer
     - ``10000``
     - Live
     - Maximum number of pending jobs a pass tries to place, in priority order.
       Applies from the next pass.
   * - ``fairshare_halflife_days``
     - integer
     - ``14``
     - Restart
     - Fairshare usage decay half-life, in days.
   * - ``def_cpu_per_gpu``
     - integer
     - unset
     - Live
     - Cluster-wide default CPUs per allocated GPU for a GPU job that sets neither
       ``-c`` nor ``--cpus-per-gpu`` and whose partition sets no
       ``def_cpu_per_gpu``. Must be greater than ``0``.
   * - ``max_switch_wait_secs``
     - integer
     - ``300``
     - Live
     - Slurm's ``max_switch_wait``: the longest a job submitted with
       ``--switches`` may wait for its switch count, and the wait of one that
       names no time. Applied when the job is submitted.
   * - ``default_time_limit_minutes``
     - integer
     - ``0``
     - Live
     - Cluster-wide fallback wall-time (minutes) for a job that sets no ``-t`` and
       lands on a partition with no ``DefaultTime``. ``0`` disables the fallback,
       leaving such jobs unbounded. Set > 0 to bound otherwise-unlimited jobs.
       When enabled, a ``-t``-less job on a partition that has a finite ``MaxTime``
       but no ``DefaultTime`` defaults to that partition's ``MaxTime`` (for a
       multi-partition request, the smallest ``MaxTime`` among them), not this
       flat value. Prior to this release the setting was inert (never applied);
       it now takes effect, and its default changed from ``60`` to ``0`` so
       ``-t``-less jobs stay unbounded exactly as before. A site that had set it
       expecting an effect will now see that effect. A job the partitions leave
       unbounded still takes its QOS or association ``MaxWall`` when one is set —
       see :ref:`maxwall-default`.
   * - ``enforce_part_limits``
     - string
     - ``NO``
     - Live
     - Whether partition limits are enforced at submit: wall time,
       ``max_mem_per_node``, and requests a partition's per-node resource cap
       could never hold (see :doc:`partition-resource-limits`). ``NO`` admits
       over-limit jobs and lets them pend (``PartitionTimeLimit``,
       ``PartitionConfig``, or ``PartitionTresLimit``). ``ALL`` rejects unless
       the job fits every requested partition; ``ANY`` rejects only when it fits
       none. A job over a cap only because of current load always pends,
       whatever the setting. Mirrors Slurm's ``EnforcePartLimits``.
   * - ``complete_wait_secs``
     - integer
     - ``300``
     - Live
     - Maximum seconds a job may sit in COMPLETING before it is force-finished.
       Nodes that have not confirmed completion are drained before their
       resources are released. If that drain cannot be committed, the job
       retains its allocation and the controller retries. A node reports only
       after the job is killed, its cgroup cleanup finishes, and its node
       epilog ends, so this should exceed the larger kill wait
       (``kill_wait_secs`` or ``timeout_kill_wait_secs``) plus 5 seconds (the
       time a job's supervisor waits for its other steps past the kill wait)
       plus ``[cgroup] cleanup_timeout_secs`` plus ``[hooks] epilog_timeout_secs``
       and its 11 second kill sequence. The default floor is
       30 + 5 + 60 + 120 + 11 = 226. The check is advisory: the controller logs a
       warning at startup and on reconfigure when the value does not exceed the
       floor, and still starts. See :ref:`the epilog timeout <epilog-timeout>`.
   * - ``kill_wait_secs``
     - integer
     - ``5``
     - Live
     - Seconds between SIGTERM and SIGKILL when Spur stops a job for any reason
       other than a time or inactivity limit: ``scancel``, ``scontrol requeue``,
       preemption, idle-fill reclaim, reservation end, stopping the other nodes
       of a job whose batch script has exited, and other graceful stops.
       Ends early once the job's processes exit. Valid ``0``-``65533``; values
       below 5 act as 5. Keep ``complete_wait_secs`` above its floor, described
       in that row, or a healthy node still being killed, cleaned up, or in its
       epilog is drained when the job is force-finished.
       Known issue: a requeued job (requeue-mode preemption,
       ``scontrol requeue``) frees its nodes at once, while the old run is
       still in its kill wait, so another job can be dispatched onto them
       during that window. The window
       can last up to ``kill_wait_secs``, so keep it low if that matters with
       requeue-mode preemption. A requeued job itself is held out of the queue
       for the larger of ``2 x interval_secs + 3`` and ``kill_wait_secs``
       seconds (5 with the defaults); both terms follow ``reconfigure``.
       Mirrors Slurm's ``KillWait`` for these stops. A node keeps each
       ``srun`` step's wait even when the job's own process exits first, with
       the limits in the :ref:`kill wait note <kill-wait-steps-caveat>`.
       ``scontrol show config`` prints the value in effect, floor applied, as
       ``KillWait``.
   * - ``timeout_kill_wait_secs``
     - integer
     - ``30``
     - Live
     - The same wait for a job stopped by its time limit or the inactivity limit
       (``inactive_limit_secs``), the stops that end ``TIMEOUT``. A
       time-limited batch job moves to COMPLETING straight away and spends this
       wait there before ending ``TIMEOUT``. Valid ``0``-``65533``; values below
       5 act as 5. Keep ``complete_wait_secs`` above its floor, which uses the
       larger of the two kill waits. In
       Slurm, ``KillWait`` also covers time limits; here that part is this
       setting. Steps keep their wait as described for ``kill_wait_secs``
       (:ref:`kill wait note <kill-wait-steps-caveat>`). ``scontrol show config``
       prints the value in effect, floor applied, as ``TimeoutKillWait``.
   * - ``max_user_priority``
     - integer
     - ``1000``
     - Live
     - Highest base priority a non-admin may request, at submit (``--priority``)
       or via ``scontrol update``. Requests above this are clamped down, not
       rejected; at submit the clamp is returned to the caller as a warning, while
       on the ``scontrol update`` path (which has no response field) it is only
       logged. Defaults to the base priority (``1000``), so a non-admin can lower
       but not raise priority, matching Slurm, where boosting priority is
       operator-only. Raise it to grant users a band above the baseline. The
       ceiling applies only to identified non-admin callers: admins are exempt, and
       so are callers with no verified identity (``auth.mode = disabled``, or
       ``permissive`` with no credential), where the cluster trusts the client as
       before.
   * - ``inactive_limit_secs``
     - integer
     - ``300``
     - Live
     - Reap an interactive allocation (``salloc``, or a standalone ``srun`` with
       or without ``--pty``) whose client has sent no keepalive for this many
       seconds, freeing the nodes. The reaper sends SIGTERM, then SIGKILLs after
       up to ``timeout_kill_wait_secs``; the job ends ``TIMEOUT`` once its
       ``srun`` steps have exited (:ref:`kill wait note <kill-wait-steps-caveat>`).
       ``0`` disables reaping.
       Mirrors Slurm's ``InactiveLimit``; the value in effect is shown by
       ``scontrol show config``. Must be at least twice the client keepalive
       interval (60 seconds); smaller non-zero values are rejected at startup so a
       live client is never reaped between pings. See :ref:`inactive-limit`.
   * - ``resv_overrun_minutes``
     - integer
     - ``0``
     - Live
     - Grace minutes after a reservation ends before its still-running jobs are
       cancelled.
   * - ``preempt_type``
     - string
     - ``"none"``
     - Live
     - Selects the preemption engine. ``"none"`` (the default; ``"off"`` is
       accepted as a synonym) disables preemption entirely.
       ``"qos_priority"`` is the only value that enables it: a pending job may
       then preempt a running job when the pending job's QOS lists the running
       job's QOS name in its ``preempt`` allow-list **and** has a strictly
       higher QOS ``priority``. An empty allow-list means the QOS may not
       preempt anything. Mirrors Slurm's ``PreemptType=preempt/qos``. See
       :doc:`accounting` for the QOS ``preempt`` field and the full decision
       table.
   * - ``preempt_exempt_time``
     - integer
     - ``0``
     - Live
     - Cluster-wide minimum number of seconds a job must have been running before
       it becomes eligible for preemption. ``0`` (default) means a job is
       immediately eligible. Can be overridden per-partition (``preempt_exempt_time``
       in ``[[partitions]]``) and per-QOS (``preemptexempttime`` via
       ``sacctmgr``); the most specific value wins (QOS > partition > global).
       Mirrors Slurm's ``PreemptExemptTime``. Does not apply to idle-fill reclaim,
       which uses ``idle_fill_exempt_secs`` instead.
   * - ``preempt_victim_order``
     - list of strings
     - ``["least_work", "fewest_jobs", "hash"]``
     - Live
     - Order among preemption victims of equal QOS priority, as keys in precedence
       order: ``"least_work"`` (lose the least work per node freed: run time,
       less time suspended, times nodes), ``"fewest_jobs"`` (evict the fewest jobs
       per node freed) and ``"hash"`` (a stable hash of the preempting job and the
       node). Node name breaks any remaining tie, and ``[]`` ranks by node name alone. The keys only
       rank jobs that are already eligible. A key may be listed once. Also applies to
       idle-fill reclaim. See :doc:`accounting`.
   * - ``preempt_search_per_job_effort``
     - integer
     - ``150000``
     - Live
     - How hard the controller searches, for each pending job, for running jobs to
       evict, in QOS preemption and in idle-fill reclaim. The effort allowed is
       this value multiplied by the sum of nodes and jobs holding nodes, so it grows
       with the cluster. It is the only setting that bounds how long one search
       takes. A job whose search needs more evicts nothing in that pass, and the
       controller logs a warning. Must be at least ``1``. See
       :ref:`search limits <preempt-search-limits>`.
   * - ``preempt_search_per_pass_ms``
     - integer
     - ``2000``
     - Live
     - Time, in milliseconds, after which a scheduling pass starts no further
       search. Most passes need far less. The jobs not reached get turns in the next
       passes. A search that has started is always finished, and a pass searches for
       at least two jobs if that many are waiting, so a pass can take longer. A pass
       stops searching once one job has evicted others. Jobs placed in the same pass
       start after the search, or in the next pass when reclaim evicted. QOS
       preemption and idle-fill reclaim each have their own limit. Must be at least
       ``1``.
   * - ``preempt_max_victims_per_job``
     - integer
     - ``1024``
     - Live
     - Most jobs one pending job may evict at once. A job that would need to evict
       more evicts none, and the controller logs a warning. Must be at least ``1``.
   * - ``preempt_max_hosts_per_job``
     - integer
     - ``8192``
     - Live
     - Most hosts the ``--nodelist`` or the ``--exclude`` of a pending job may name
       for the job to preempt or reclaim. The cluster's node count is used instead
       when it is higher. A job naming more evicts none, and the controller logs a
       warning. Must be at least ``1``.
   * - ``idle_fill_enabled``
     - boolean
     - ``false``
     - Live
     - Let a job that has exceeded its QOS group node quota run anyway, on nodes
       no job with a quota claim wants. Such a run is *borrowed*: it consumes no
       quota, and it is reclaimed when a job that does hold a claim needs the
       capacity. Off by default; enabling it narrows a preemption guarantee, so
       read :doc:`idle-fill-scheduling` before turning it on.
   * - ``idle_fill_exempt_secs``
     - integer
     - ``60``
     - Live
     - Minimum number of seconds a borrowed job runs before it may be reclaimed,
       and the only guard standing between a borrowed job and reclaim. The window
       doubles on each successive eviction of the same job, capped at one hour, so
       repeated lend-and-reclaim converges instead of churning. Deliberately
       separate from ``preempt_exempt_time``, which is unbounded and which a user
       can raise for their own job by submitting to several partitions.
   * - ``idle_fill_max_borrow_factor``
     - float
     - ``0.0``
     - Live
     - Ceiling on how many nodes one QOS may hold on loan at once, as a multiple
       of that QOS's own group node cap: ``2.0`` lets a QOS capped at 4 nodes
       borrow 8 more. ``0.0`` means no ceiling from this dimension. Bounds a
       single team's blast radius. The ceiling only ever denies a *new* loan, so
       lowering it never evicts a run that is already borrowing.
   * - ``idle_fill_max_cluster_fraction``
     - float
     - ``0.0``
     - Live
     - Ceiling on how many nodes one QOS may hold on loan at once, as a fraction
       of the cluster's registered nodes: ``0.25`` on a 100-node cluster allows 25.
       ``0.0`` means no ceiling from this dimension. Needed alongside the factor
       because a multiple of a large quota can still swallow the cluster. When
       both are set the tighter one wins, and fractions floor, so a ceiling never
       overshoots.

.. note::

   A pending job that needs more nodes than currently have free capacity is
   re-evaluated every scheduling cycle, but does not hold a reservation on
   any node while it waits (except nodes freed by its own cancel or requeue
   preemption, described below). In practice this means: as soon as any node the
   job could use becomes free, that capacity is available to any other
   pending job that fits it right now — including one submitted after the
   larger job and with lower priority. A large multi-node job can therefore
   sit pending indefinitely behind a steady stream of smaller jobs, even
   though it has higher priority than every one of them individually,
   because none of them is ever compared against it directly; each is only
   checked against whatever capacity is free at that moment.

   The reliable way to guarantee a high-priority job is not indefinitely
   delayed by lower-priority ones is preemption, not priority alone.
   Priority only affects the order pending jobs are considered for
   available capacity — it does not reclaim capacity already given to a
   running job. Configure:

   - ``preempt_type = "qos_priority"``. Preemption is disabled by default.
   - A QOS for the pending job that lists the running job's QOS in its
     ``preempt`` allow-list and has a strictly higher QOS ``priority``
     (see :doc:`accounting`).
   - A non-``off`` action for the running job, from either its QOS
     ``preemptmode`` or the ``preempt_mode`` of a partition it runs in. Use
     ``cancel`` or ``requeue`` if the capacity must actually be freed —
     ``suspend`` pauses the victim but leaves its nodes allocated.

   With those policy settings in place, a pending job that cannot find free
   capacity can preempt an eligible lower-QOS job holding the capacity it needs.

   Cancel and requeue preemption hand the freed nodes to the job that
   triggered the eviction; suspend preemption frees nothing and hands nothing
   off. While the victims run out their preemption grace or drain, and for at
   least two scheduling passes after the last one releases its resources,
   other pending jobs cannot be placed on those nodes. A pass runs every
   ``interval_secs``, or sooner when a submission wakes the scheduler, so the
   post-release window can be well under ``interval_secs``. This protects a multi-node
   preemptor whose victims finish at different times. Jobs queued behind the
   preemptor still plan future starts on those nodes once the preemptor has a
   planned start, but none of them starts there before it.

   The handoff is held for the whole node, not only the released resources.
   On nodes shared by several jobs, capacity left over beside the victim stays
   unused by other pending jobs until every preemptor holding the node is
   placed or its handoff ends.

   Heterogeneous jobs are handled per component.

   The exception is other preemptors whose own victims ran on the same node:
   each of them may use the node, and they are not ordered against each other.
   A job whose QOS could evict the preemptor is held off like any other job;
   once the preemptor starts, it may preempt it under the usual rules.

   A handoff ends when its preemptor starts, is cancelled or held, or is still
   unplaced after the post-release passes. It is skipped for any pass in which
   the preemptor is over its QOS group node quota or no longer fits the node. A
   node in an active reservation is handed off only to a preemptor allowed to
   use that reservation, and idle-fill reclaim creates no handoff.

   While its victims run out their grace or drain, and for the post-release
   passes, the preemptor also keeps its share of its QOS and account
   ``grptres`` caps, so another job under the same cap can't take that room.
   The claim ends if its node list, exclusions or partitions
   rule out all of the nodes being freed or held for it.

   A handoff whose victims are still running out a grace, or draining after
   cancel preemption, survives a controller restart. Once a requeue takes effect, its
   victim releases the remaining nodes at once, so the handoff is post-release
   only. Post-release handoffs are kept in controller memory, so a restart or
   leader change can drop one, or renew it for two more passes (longer if the
   preemptor still has other victims in grace or draining). A renewed handoff
   can also put back a preemptor whose hold had already ended, so it again
   shares the node with any newer preemptor there.

   Eviction eligibility uses the QOS allow-list and priority, plus the preempt
   mode, exempt-time and reservation-tier rules. Fair-share and age only order the
   queue; they never make a job eligible to preempt.

.. note::

   Backfill protection for a large multi-node job (holding a node against
   smaller jobs until the job it's waiting on can start) is only as good as
   the wall-time information available for the jobs already running. A job
   with no wall-time is assumed to run for up to a year, but that number is
   only a placeholder used to size the *reservation itself*; it is not
   compared against how long an incoming job actually needs the node, so a
   fully unbounded cluster gets little practical protection from this
   mechanism — a large job can still be starved by a continuous stream of
   equally unbounded smaller jobs. Setting ``default_time_limit_minutes``
   (or a per-partition ``DefaultTime``/``MaxTime``) so jobs carry real
   wall-time information makes backfill reservations meaningful. For a job
   that must not be starved by anything wall-time can't bound, use
   preemption (``preempt_type``, above) instead.

.. _inactive-limit:

Reaping abandoned interactive allocations (``inactive_limit_secs``)
~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

``salloc`` and standalone ``srun`` (with or without ``--pty``) ping the
controller every 30 seconds for as long as the client is running. When the pings
stop for ``inactive_limit_secs`` (default ``300``; ``0`` disables reaping), the
allocation is reaped: SIGTERM, then SIGKILL after up to
``timeout_kill_wait_secs`` (default 30 seconds). An allocation's own process
exits on SIGTERM and its work runs in ``srun`` steps, which keep their wait
(:ref:`kill wait note <kill-wait-steps-caveat>`), so an allocation with steps that
do not stop on SIGTERM spends up to the wait in ``COMPLETING`` (``CG``). The
SIGTERM is final: a client that reconnects after it does not save the allocation, and the job ends ``TIMEOUT``
however its processes exit. With the defaults, an abandoned allocation is
signalled 270 to 310 seconds after its client is lost (the last ping can be up
to 30 seconds old).

The limit measures the client, not the job. A busy job whose client is gone is
reaped, and so is one whose client is only stopped, such as a foreground
``srun`` suspended with Ctrl-Z or paused in a debugger. A client whose keepalive
fails rebuilds its connection and retries at once, re-running the auth
handshake. It tries each configured controller and keeps a connection only
after that controller accepts the keepalive, so a controller that accepts the
dial but cannot reach the leader is skipped in favor of one that can serve the
ping. A controller restart, or a follower cut off from the leader, does not
reap a session whose client can still reach a controller that accepts the
keepalive. The session is reaped when every configured controller rejects it
for the whole limit.

Each keepalive carries the caller's credential. Under ``plugin = "jwt"`` that
is the user's token, and an expired token is refused even in ``permissive``
mode, so a session that outlives its user's token is reaped about one limit
after the token expires, with its client still running. A token's lifetime
counts from when it was minted, not from when the session started. Issue
tokens that outlive the longest interactive time limit
(``spur token user --ttl``), or set ``inactive_limit_secs = 0``. A failed
keepalive re-reads ``~/.spur/token``, so replacing that file before the session
is reaped keeps it. A token in ``$SPUR_AUTH_TOKEN`` takes precedence over the
file and cannot change in a running client. ``plugin = "spur"`` mints a fresh
credential for every call and is not affected.

Only allocations whose client sends keepalives are reaped:

- Jobs submitted by ``spur`` ``salloc``/``srun`` are marked keepalive-capable at
  submit, so they are covered from the start and across a controller failover.
- A v0.9-or-later client that sends keepalives but predates that mark is
  covered once it pings. After a failover it is exempt again until its next
  ping.
- The K8s operator, third-party REST/gRPC clients that do not send keepalives,
  and CLIs older than v0.9 are exempt, so their allocations behave as before.

``scontrol show config`` prints the value in effect as ``InactiveLimit``. For
what changed when this default was introduced, and how to keep the old
behavior, see :ref:`inactive-limit-upgrade-notes`.

``[auth]``
----------

Two settings decide how callers are authenticated. ``plugin`` picks the kind of
credential the cluster accepts, and ``mode`` decides how strictly one is
demanded. Who may drain a node or touch another user's job is configured in the
same section, under `Roles and access control`_.

Each plugin below is documented on its own: what it gives you, what it does not,
every field it needs, and a complete example. Read only the one you intend to
run.

Choosing a plugin
~~~~~~~~~~~~~~~~~

.. list-table::
   :header-rows: 1
   :widths: 14 29 28 29

   * - Plugin
     - What the caller presents
     - What you get
     - What it costs
   * - ``"none"``
     - Nothing. The username in the request is believed as sent.
     - Nothing to install, nothing to distribute.
     - No enforcement. Anyone who can reach the port can act as any user.
   * - ``"jwt"`` (default)
     - A bearer token minted by ``spur token user``, kept in ``~/.spur/token``
       or ``$SPUR_AUTH_TOKEN``.
     - Verified usernames from one shared secret held on the controller, and
       node identity for token-based admission.
     - Tokens are copyable files valid until they expire. Revoking one means
       rotating the key and reissuing every token.
   * - ``"spur"``
     - A short-lived credential minted for that one call by a local
       ``spurauthd``, which reads the caller's UID from the kernel.
     - Identity that cannot be copied, forwarded, or handed to a colleague,
       plus signed job and step launch credentials.
     - ``spurauthd`` and key files must be installed on every host that makes
       or verifies calls.

Choose ``"none"`` only where the network is the real boundary: a laptop, a CI
sandbox, a single-user test rig. Choose ``"jwt"`` when you need enforcement
without running another daemon on every host, or when nodes join using
admission tokens. Choose ``"spur"`` for a shared cluster where people log in to
a submit host — the credential comes from their Unix session, so there is
nothing for a user to leak and nothing for you to hand out per person.

``"munge"`` is recognised but not implemented. It, and any unrecognised value,
is rejected at startup rather than quietly ignored.

Authentication modes
~~~~~~~~~~~~~~~~~~~~

``mode`` means the same thing whichever plugin is selected.

``"disabled"``
   Credentials are ignored, even valid ones. Every caller is anonymous and its
   asserted username is trusted.

``"permissive"`` (default)
   A request carrying no credential is allowed, and its asserted username is
   trusted. A request that does carry one must pass verification — an invalid,
   expired, or malformed credential is refused in this mode too, so presenting
   a forgery is never better than presenting nothing. An unauthenticated
   caller is never subject to :ref:`private_data <private-data>`, so they can
   list and fetch every job. This is the migration setting: start here, watch
   the logs name each caller that is still unauthenticated, then tighten.

``"required"``
   Every request must carry a valid credential. Unauthenticated callers are
   refused before any handler runs.

Liveness checks are exempt in every mode: gRPC ``Ping`` and REST ``/ping``
never need a credential.

An unauthenticated gRPC ``CancelJob`` that sends an empty user is treated as
the in-cluster daemon and can cancel any job. REST cancel still demands a
bearer token. That applies to ``"disabled"`` and credential-less ``"permissive"``
under every plugin, including default ``jwt``, not only ``"none"``.

``plugin = "none"``
~~~~~~~~~~~~~~~~~~~

Use ``mode = "disabled"``. Then no caller is identified: job ownership,
reservation management, and who may read another tenant's job all rest on the
username the client chose to send.

**You get:** a cluster that runs with zero authentication setup.

**You do not get:** any enforcement. With no verified identity, role bindings
such as ``cluster_admins`` have nothing to bind to, so every privileged
operation is open to every caller that reaches the port. Leave this plugin on
``"permissive"`` and a presented bearer token is still verified — including
against a built-in key when no ``jwt_key`` is set (see the warning below).

.. list-table::
   :header-rows: 1
   :widths: 18 10 16 14 42

   * - Field
     - Type
     - Default
     - Reload
     - Description
   * - ``plugin``
     - string
     - ``"jwt"``
     - Restart
     - Set to ``"none"``.
   * - ``mode``
     - string
     - ``"permissive"``
     - Restart
     - Use ``"disabled"``. ``"required"`` is refused at startup, because no
       credential exists to require.

.. code-block:: toml

   [auth]
   plugin = "none"
   mode = "disabled"

.. warning::

   Restrict the controller port (6817) at the network layer — it is the only
   boundary this configuration has. ``spurctld`` warns at startup whenever it
   binds a non-loopback address without ``mode = "required"``. An
   unauthenticated gRPC ``CancelJob`` that sends an empty user is treated as
   the in-cluster daemon and can cancel any job; REST cancel still demands a
   bearer token.

   Prefer ``mode = "disabled"`` over ``"permissive"`` here. ``"none"`` does not
   switch the verification path off: under ``"permissive"`` a request that
   presents a bearer token is still checked, and with no ``jwt_key`` configured
   that check falls back to a built-in key, so a token signed with that
   well-known value verifies as a real identity — including an admin one.

``plugin = "jwt"``
~~~~~~~~~~~~~~~~~~

Callers present a bearer token signed with one secret that the controller
holds. The token carries a username, an expiry, and an optional admin claim.
The controller re-resolves the UID from the username through NSS, so a UID
inside a token cannot influence what a job runs as.

**You get:** verified usernames with no extra daemon anywhere, plus attested
node identity when ``[admission] mode = "token"`` is in use — the same key
signs both.

**You do not get:** containment of a leaked token. It is a file; whoever reads
it is that user until it expires. There is no per-token revocation for user
credentials — rotating the signing key invalidates all of them at once.

Fields
""""""

.. list-table::
   :header-rows: 1
   :widths: 18 10 16 14 42

   * - Field
     - Type
     - Default
     - Reload
     - Description
   * - ``plugin``
     - string
     - ``"jwt"``
     - Restart
     - Already the default; set explicitly for clarity.
   * - ``mode``
     - string
     - ``"permissive"``
     - Restart
     - ``"required"`` to enforce, ``"permissive"`` while rolling tokens out.
   * - ``jwt_key``
     - string
     - none
     - Restart
     - The signing secret, inline. Used literally: a path written here is the
       secret itself, not a file to read. Required only when
       ``mode = "required"``.
   * - ``jwt_key_file``
     - string
     - none
     - Restart
     - Path to a regular file whose contents are the secret, to keep it out of
       ``spur.conf``. One trailing line ending is ignored. Alternative to
       ``jwt_key``; same ``mode = "required"`` rule.

Set at most one of ``jwt_key`` or ``jwt_key_file``; setting both is rejected at
startup, and so is ``mode = "required"`` with neither. Neither is reloadable:
``scontrol reconfigure`` keeps the key captured at startup, because adopting a
new one live would invalidate every outstanding token at once.

Under the default ``mode = "permissive"``, a missing key is allowed: the
controller still verifies any bearer token that is presented, falling back to a
built-in signing key. A token signed with that well-known value is accepted as
a real identity, including an admin one. Set an explicit key before you issue
tokens, even while still on ``"permissive"``.

Example
"""""""

.. code-block:: toml

   [auth]
   plugin = "jwt"
   mode = "required"
   jwt_key_file = "/etc/spur/jwt.key"

Issuing user credentials
""""""""""""""""""""""""

Run this on a controller host — it signs locally from the configured key rather
than calling the controller, so it still works under ``mode = "required"``:

.. code-block:: console

   $ spur token user --user alice --ttl 24h
   $ spur token user --user erin --admin

The token is printed on stdout; everything else goes to ``stderr``, so it can be
redirected straight into a file. Users store it as ``~/.spur/token`` with mode
``0600`` or export it as ``$SPUR_AUTH_TOKEN``. A token file readable by other
users is ignored with a warning rather than used. The default lifetime is 24
hours; ``--ttl`` accepts values like ``24h``, ``7d``, or ``3600s``.

Rolling this out to a live cluster
""""""""""""""""""""""""""""""""""

Start with ``mode = "permissive"`` and a key configured, distribute tokens,
then restart with ``mode = "required"`` once the logs no longer name
unauthenticated callers.

.. note::

   Token-based node admission is attested by this same key. With
   ``[admission] mode = "token"`` but no key set, join tokens still gate which
   nodes may register, yet registered agents are issued no node credential and
   none is demanded afterwards — so a caller that reaches the controller port
   can act as any registered node. ``spurctld`` warns at startup in that state.

.. _native-auth-plugin:

``plugin = "spur"``
~~~~~~~~~~~~~~~~~~~

Spur's native plugin. There is no token to hand out: on every call the CLI (or
``spurd``) asks a local ``spurauthd`` over a Unix socket for a fresh
credential, and ``spurauthd`` takes the caller's UID, GID, and PID straight
from the kernel (PID is not on the wire). The credential is bound to one
verifier: its audience and boot epoch. A nonce is remembered until it expires,
so the same credential cannot be accepted twice at that audience.

**You get:** an identity a user cannot copy, forward, or lend; automatic
expiry with no distribution step; signed job and step launch credentials that
agents verify before executing anything; and a separate controller identity
for controller-to-agent calls.

**You do not get:** JWT compatibility — ``spur token user`` refuses to mint
against this plugin and JWT user tokens are rejected on the wire. Every host
that makes calls needs ``spurauthd`` running and the caller must be resolvable
by NSS on that host.

Step 1 — generate the key sets
""""""""""""""""""""""""""""""

Run as root on one controller. Files are written mode ``0600``:

.. code-block:: console

   $ spur auth-keys hmac --kid auth-1 --out /etc/spur/auth.jwks
   $ spur auth-keys ed25519 --kid ctrl-1 \
       --signing /etc/spur/controller-signing.jwks \
       --verify  /etc/spur/controller-verification.jwks
   $ spur auth-keys ed25519 --kid cred-1 \
       --signing /etc/spur/cred-signing.jwks \
       --verify  /etc/spur/cred-verification.jwks
   $ spur auth-keys ed25519 --kid node-1 \
       --signing /etc/spur/node-signing.jwks \
       --verify  /tmp/node-verification.jwks

Step 2 — distribute them
""""""""""""""""""""""""

Copy only what each host needs. A host that is both controller and agent needs
both sets. A missing required file stops the daemon at startup.

.. list-table::
   :header-rows: 1
   :widths: 34 12 12 12 30

   * - File (under ``/etc/spur``)
     - Controller
     - Agent
     - Login node
     - Purpose
   * - ``auth.jwks``
     - yes
     - yes
     - yes
     - Mints and verifies user credentials.
   * - ``controller-signing.jwks``
     - yes
     - no
     - no
     - Signs controller-to-agent calls and forwarded identities.
   * - ``controller-verification.jwks``
     - no
     - yes
     - no
     - Lets an agent verify the controller.
   * - ``cred-signing.jwks``
     - yes
     - no
     - no
     - Signs job and step launch credentials.
   * - ``cred-verification.jwks``
     - no
     - yes
     - no
     - Lets an agent verify a launch credential.
   * - ``node-signing.jwks``
     - yes
     - no
     - no
     - Attests node identity at admission. The controller both signs and
       verifies these, so the matching verification file is not distributed.

Step 3 — run ``spurauthd`` on every host that makes calls
"""""""""""""""""""""""""""""""""""""""""""""""""""""""""

That means login nodes (for the CLI) and compute nodes (``spurd`` authenticates
its own register, heartbeat, and completion calls). Controllers need it too if
anyone runs the CLI there:

.. code-block:: console

   $ spurauthd --cluster mi300x-cluster --jwks /etc/spur/auth.jwks

It listens on ``/run/spur/<cluster-name>/auth.sock``, mode ``0666`` so ordinary
users can connect; the signing keys stay in ``/etc/spur`` and are never
readable through the socket. Run it under systemd so it starts before
``spurctld`` and ``spurd``. Without a reachable mint, ``mode = "required"``
rejects those callers.

``spurauthd`` ships in the release and nightly tarballs, so ``install.sh``
installs it with the other binaries. From source, build it with
``cargo build --release -p spurauthd``.

Step 4 — configure the cluster
""""""""""""""""""""""""""""""

.. list-table::
   :header-rows: 1
   :widths: 18 10 16 14 42

   * - Field
     - Type
     - Default
     - Reload
     - Description
   * - ``plugin``
     - string
     - ``"jwt"``
     - Restart
     - Set to ``"spur"``.
   * - ``mode``
     - string
     - ``"permissive"``
     - Restart
     - ``"required"`` to enforce. ``jwt_key`` is **not** needed for this plugin,
       in any mode.

.. code-block:: toml

   [auth]
   plugin = "spur"
   mode = "required"

The same values go in ``spur.conf`` on controllers and agents. Where no config
file is present, set ``$SPUR_AUTH_PLUGIN=spur`` and ``$SPUR_CLUSTER_NAME``
instead; the cluster name is mandatory there and startup fails without it.

.. warning::

   With ``mode = "required"``, ``spurctld`` refuses to start when the REST API
   is enabled on a non-loopback address, because REST has no mint handshake.
   Bind ``controller.rest_addr`` to loopback, or set
   ``[rest_api] allow_non_loopback = true`` if a trusted gateway sits in front
   of it.

.. note::

   Each ``spurctld`` or ``spurd`` restart picks a new random boot epoch, and
   credentials minted against the previous one stop verifying. Clients re-learn
   the epoch on their next ``Ping`` and mint again, so this is invisible in
   normal use — but it does mean an in-flight credential is never valid across
   a restart.

Roles and access control
~~~~~~~~~~~~~~~~~~~~~~~~

Every authenticated caller resolves to exactly one of four fixed roles. Sites
assign them; new roles cannot be defined. A caller with no verified identity is
not a User. For visibility that only matters once :ref:`private_data
<private-data>` is set: by default every caller, identified or not, sees every
job and every assoc_mgr scope. An unauthenticated caller is the path
``"disabled"`` and credential-less ``"permissive"`` take, including the default
``jwt`` configuration until you set ``mode = "required"``.

.. list-table::
   :header-rows: 1
   :widths: 18 82

   * - Role
     - May do
   * - User
     - Submit and manage their own jobs. Sees every tenant's jobs and assoc_mgr
       scopes by default; see :ref:`private-data` to pin their view to their
       own.
   * - Coordinator
     - Reserved for a future grant hierarchy. Not assigned today.
   * - Operator
     - Everything a User may do, plus manage anyone's jobs and reservations and
       change accounting records. May not drain or remove nodes, edit
       partitions, mint admission tokens, or reconfigure the cluster.
   * - Administrator
     - Full control of the cluster, including every operation listed under
       `Privileged operations`_.

Spur checks each source below and grants the highest role any of them yields; a
caller matching none is a User.

.. list-table::
   :header-rows: 1
   :widths: 26 10 14 50

   * - Field
     - Type
     - Reload
     - Grants
   * - ``cluster_admins``
     - list of strings
     - Live
     - Administrator to these usernames, whatever accounting says.
   * - ``admin_groups``
     - list of strings
     - Live
     - Administrator to members of these groups. Matched case-insensitively.
   * - ``operator_groups``
     - list of strings
     - Live
     - Operator to members of these groups. Matched case-insensitively.
   * - ``allow_uid_zero_administrator``
     - bool
     - Live
     - Administrator to a caller the native mint verified as UID 0. Applies to
       ``plugin = "spur"`` only, and is off by default: root on a login node is
       not automatically root on the cluster.

.. code-block:: toml

   [auth]
   plugin = "spur"
   mode = "required"
   cluster_admins = ["erin"]
   admin_groups = ["gpu-admins"]
   operator_groups = ["acct-ops"]
   allow_uid_zero_administrator = false

Two sources live outside this section. A user whose accounting record sets an
admin level — ``sacctmgr modify user name=bob set adminlevel=Operator``, or
``Admin`` for Administrator — gets that role as well. And under
``plugin = "jwt"``, a token minted with ``spur token user --admin`` is
Administrator on its own.

Group membership is read through NSS on the host doing the verifying, so both
the controller and every agent must be able to resolve the caller's groups
(``/etc/group``, LDAP, SSSD — whatever is configured there). Agents have no
accounting database, so on a node only the config lists and the plugin's own
admin signal apply.

.. note::

   Accounting-derived roles are read from an in-memory cache. Until the first
   successful load — the first moments after a restart, or if PostgreSQL never
   answers — accounting is not consulted and the caller is treated as a plain
   User. Spur denies rather than guesses, so a privileged command may be
   refused briefly after a restart. Retry once the controller has finished
   loading. After that first load, a later PostgreSQL outage keeps the last
   snapshot: cached Operator and Administrator bindings still apply until a
   refresh succeeds. Under ``private_data``, an Operator whose role comes only
   from accounting sees just their own jobs during that window.

.. _private-data:

Job and usage visibility (``private_data``)
~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

By default every caller sees every job, every user and account, every
reservation, and every ``scontrol show assoc_mgr`` scope, as a stock
``slurm.conf`` does. That includes each job's ``command``, the first
non-comment line of its batch script, so a credential written there is
readable by every user. ``private_data`` under ``[auth]`` is the equivalent of
Slurm's ``PrivateData`` and narrows what a User sees.

.. list-table::
   :header-rows: 1
   :widths: 18 10 10 10 52

   * - Field
     - Type
     - Default
     - Reload
     - Description
   * - ``private_data``
     - list of strings
     - ``[]``
     - Live
     - Categories to hide from Users. Must be a TOML list:
       ``private_data = "jobs,usage"`` is a parse error.

.. list-table::
   :header-rows: 1
   :widths: 18 82

   * - Category
     - Hides from a User
   * - ``"jobs"``
     - Other users' jobs and steps: ``squeue``/``spur queue``, ``sprio``,
       ``sstat``, ``sacct``/``spur history``, ``scontrol show job``/``step``,
       the jobs that ``scancel -p``, ``-A``, or ``-n`` selects, and REST
       ``/jobs`` and ``/job/{id}``. ``sreport job`` sizes follow the same rule
       and total the jobs the caller can see. ``sreport preemptions`` is scoped
       when either ``"jobs"`` or ``"usage"`` is private. A coordinator also sees jobs in
       ``sacct`` and those reports for the accounts they coordinate. ``squeue``
       stays the caller's own jobs. ``squeue -u other``, ``squeue -j``,
       ``sacct -u other``, ``sacct -j`` for another user's job, and
       ``scontrol show job`` print nothing; ``sstat``, ``scontrol show step``,
       and REST ``/job/{id}`` report it as not found.
   * - ``"usage"``
     - ``scontrol show assoc_mgr`` lists only the QOS and accounts the User takes
       part in, and only their own ``User=`` lines. A ``users=`` selector is
       replaced with their own name. ``Grp*`` totals still include every user's
       jobs. ``sshare`` omits other users' rows and keeps the User's own,
       showing zero usage in an account they have not used. Account rows stay,
       and their raw usage, account and cluster totals, ``NormUsage``, and
       ``% of Tot`` are left blank rather than computed from the User's rows
       alone.
       ``sreport`` utilization leaves those same cells blank.
       A coordinator also sees usage for the accounts they coordinate; those
       rows are filled in, and cluster totals stay blank. A coordinator keeps
       their own rows in other accounts too.
       ``sreport preemptions`` shows only the caller's rows and coordinated
       accounts. Preemption totals in ``sdiag`` and ``/metrics/scheduler`` are
       cluster-wide aggregates and are not scoped.
       ``sprio`` and ``sreport job`` sizes follow ``"jobs"``, not ``"usage"``.
       ``"users"`` also drops other users from ``sshare``.
   * - ``"users"``
     - ``sacctmgr show user`` lists only the caller, including for a coordinator.
       ``show association`` lists the caller's rows, and a coordinator also sees
       every association in the accounts they coordinate. ``user=`` for someone
       else prints nothing unless that user is in a coordinated account.
       ``sshare`` leaves the per-user ``NormShares`` blank when the list is not
       the whole cluster.
   * - ``"accounts"``
     - ``sacctmgr show account`` lists only accounts the caller coordinates,
       including sub-accounts of those accounts. A user who coordinates nothing
       is denied. Until the association cache has loaded, the call returns
       unavailable. ``sshare`` is not filtered by this category: it keeps the
       full share tree, as in Slurm. Add a coordinator with
       ``sacctmgr add coordinator account=<name> names=<user>``. The user must
       already exist. ``show user withcoord`` and ``show account withcoord``
       add a ``Coords`` column; ``show coordinator`` lists the same assignments.
   * - ``"reservations"``
     - ``scontrol show reservation`` lists reservations the caller is named on,
       or whose accounts include one of the caller's. A reservation with no
       users and no accounts stays visible. An account-only reservation is
       hidden until the association cache has loaded. ``scontrol show node``
       omits ``ActiveReservation`` for a hidden reservation, but ``sinfo`` and
       ``smd`` still show the node as ``resv`` or ``maint``.

``sacct`` and ``sreport job`` sizes follow ``"jobs"``. ``sshare`` and
``sreport`` utilization follow ``"usage"``. ``sprio`` follows ``"jobs"``.
The user rows ``sshare`` and ``sreport`` list follow ``"users"``. ``sreport``
account rows follow ``"accounts"``. ``sshare`` account rows are the share
tree and stay when ``"accounts"`` is set. QOS definitions
(``sacctmgr show qos``) stay visible. A coordinator is not an operator: the
extra rows are the accounts they coordinate, including sub-accounts. Set
``"jobs"`` and ``"usage"`` for the visibility closest to what Spur v0.13 and
v0.14 enforced:

.. code-block:: toml

   [auth]
   plugin = "spur"
   mode = "required"
   private_data = ["jobs", "usage"]

Operators and Administrators are exempt. Root is exempt only through a role
(``cluster_admins``, ``admin_groups``, an accounting admin level, or
``allow_uid_zero_administrator``). An account coordinator is not exempt from a
category; they see the accounts they coordinate and the accounts under those,
as in Slurm. ``sshare`` still shows the full share tree.

.. warning::

   ``private_data`` restricts identified callers only. Under ``"permissive"`` or
   ``"disabled"``, a caller that sends no credential is not restricted at all,
   and ``spurctld`` logs a warning at startup and on ``reconfigure``. Use the
   native plugin with ``mode = "required"``, as above. Under ``plugin = "jwt"``,
   ``spurd`` presents no credential to the controller, so ``"required"`` stops
   agents from registering; on a JWT cluster ``private_data`` only hides data
   from users who keep their token set.

``scontrol reconfigure`` applies a change on every controller (see
:ref:`live settings in an HA cluster <reconfigure-ha>`), so reads a follower answers itself (accounting reads,
REST, and controller reads while the leader is unreachable) use the new value
once that follower has applied the entry.
Upgrade ``sshare`` together with ``spurctld`` before enabling ``"users"`` or
``"accounts"``. An older controller does not set ``scoped_to_user`` on those
lists, so this ``sshare`` would divide by the filtered weights and print
``NormShares`` as if they were the cluster total.
``spurctld`` refuses to start, or to reconfigure, on a category it does not
support; agents and the CLI ignore unknown category names.

.. _privileged-operations:

Privileged operations
~~~~~~~~~~~~~~~~~~~~~

These control-plane mutations define cluster tenancy and require
**Administrator**:

* partitions;
* node state and labels — ``scontrol update NodeName=``, ``spur node drain``,
  ``spur node remove``, ``scontrol delete NodeName=``;
* ``scontrol reconfigure``;
* admission tokens;
* the k0s cluster manager.

Managing anyone's jobs and reservations, and writing accounting records,
requires **Operator** or above — as does *reading* the ``txn`` audit log with
``sacctmgr show txn``, which exposes every user's actions and the addresses they
came from. After a user, account, or QOS write, the association cache is
refreshed immediately so a new role binding takes effect without waiting for the
next poll.

A caller whose verified role is below the bar is refused with
``PermissionDenied``. A caller with *no* verified identity is allowed through,
so that ``disabled`` and credential-less ``permissive`` deployments keep
working — which is exactly why those modes are not a security boundary. Under
``mode = "required"`` every caller is authenticated, so the bar binds everyone.

Reservations are the one exception, and are stricter in two ways. An
unidentified caller is **not** waved through, and membership of ``sudo`` or
``wheel`` also qualifies. Creating, updating, or deleting a reservation is
allowed when any of these holds:

* the caller is a cluster admin, as above;
* the caller resolves to UID 0 on the controller;
* the caller is a member of the ``sudo`` or ``wheel`` group, as the controller's
  own NSS resolves the name — so a site using LDAP or SSSD grants this by group
  membership, and a controller with no shared user directory can only resolve
  local accounts.

Anyone else is refused, as is a name the controller cannot resolve at all — a
caller it cannot vouch for is denied, not allowed. The rule mirrors the one the
CLI applies locally before it ever connects, which is the point — a client that
does not go through the CLI cannot skip it. The cost is that a ``sudo``/``wheel``
operator must be resolvable *on the controller*, not only on the login node.

Ownership is not part of this decision. The creator is recorded as ``Owner`` for
attribution and shown by ``scontrol show reservation``, but any operator may
update or delete any reservation, matching Slurm's operator semantics. Listing
is separate: with ``private_data = ["reservations"]``, a User's
``scontrol show reservation`` returns only reservations they can use (see
:ref:`private-data`).

.. warning::

   Without a credential the controller can only check the username the client
   asserted, so under ``permissive`` this stops an unprivileged client but not a
   deliberately crafted request. ``mode = "required"`` is what makes it a
   boundary, because there the name comes from the verified credential.

Running jobs as root
~~~~~~~~~~~~~~~~~~~~

One field in this section is about what a job may run as, not about who the
caller is. It is read by ``spurd``, so it applies whichever plugin is selected.

.. list-table::
   :header-rows: 1
   :widths: 18 10 16 14 42

   * - Field
     - Type
     - Default
     - Reload
     - Description
   * - ``allow_root_jobs``
     - bool
     - ``false``
     - Agent restart
     - Permit jobs to execute as UID 0.

The UID arrives as part of the job spec, so enable this only on a cluster where
everyone allowed to submit is already trusted with root on the compute nodes.

``[[partitions]]``
------------------

An array of tables — one ``[[partitions]]`` block per partition (queue). Membership
is the union of the ``nodes`` hostlist pattern and the ``selector`` label match.

**Reload: Live** for every field below. ``reconfigure`` applies partitions through
the write-ahead log, so they replicate to every controller. A partition still running
jobs is skipped rather than deleted (see :ref:`reload-scope`).

Time values for ``max_time`` and ``default_time`` accept ``minutes``,
``minutes:seconds``, ``hours:minutes:seconds``, ``days-hours``,
``days-hours:minutes``, and ``days-hours:minutes:seconds``, as well as values
with suffixes and ``INFINITE`` / ``UNLIMITED``. Partition limits round up to whole
minutes. Seconds fields carry into whole minutes before rounding: ``0:0:90`` is
two minutes, and ``2-0:0:90`` is two days and two minutes.

.. warning::

   Two-field colon values now mean minutes:seconds, not hours:minutes. When
   upgrading from the previous interpretation, replace values intended as
   hours:minutes with explicit ``HH:MM:SS`` in partition configuration and job
   ``--time`` arguments. For example, use ``30:00:00`` for thirty hours;
   ``30:00`` now means thirty minutes. Bare ``days-hours`` values such as
   ``2-12`` now produce a finite duration of two days and twelve hours.

.. list-table::
   :header-rows: 1
   :widths: 22 18 20 40

   * - Field
     - Type
     - Default
     - Description
   * - ``name``
     - string
     - **(required)**
     - Partition (queue) name.
   * - ``default``
     - bool
     - ``false``
     - Mark this as the cluster default partition.
   * - ``state``
     - string
     - ``"UP"``
     - Partition state, parsed case-insensitively: ``UP``, ``DOWN``, ``DRAIN``;
       anything else becomes Inactive.
   * - ``nodes``
     - string
     - ``""``
     - Hostlist pattern of member nodes, e.g. ``"gpu[001-008]"`` or
       ``"mi300,mi300-2"``. Topology hostlist functions such as ``block{b0}``
       resolve when the configuration loads; see :doc:`topology`.
   * - ``selector``
     - table<string, string>
     - ``{}``
     - Label selector; a node joins if it matches **all** key=value pairs. Unioned
       with ``nodes``.
   * - ``max_time``
     - string
     - UNLIMITED
     - Maximum wall time. Slurm format: ``"72:00:00"``, ``"7-00:00:00"``, ``"60"``
       (minutes), or ``INFINITE`` / ``UNLIMITED``. Suffixed durations are also
       accepted: ``"1h"``, ``"90m"``, ``"1h40m"``, ``"2d12h"``, ``"30s"``.
   * - ``default_time``
     - string
     - UNLIMITED
     - Default wall time for jobs that omit ``--time``. Same format as ``max_time``.
   * - ``max_nodes``
     - integer
     - none
     - Maximum nodes per job.
   * - ``min_nodes``
     - integer
     - ``1``
     - Minimum nodes per job.
   * - ``allow_accounts``
     - [string]
     - ``[]``
     - Accounts permitted to submit to this partition (allow-list).
   * - ``deny_accounts``
     - [string]
     - ``[]``
     - Accounts denied submission to this partition (deny-list).
   * - ``qos``
     - string or null
     - ``null`` (none)
     - Partition QOS. Its limits apply to every job in the partition on top of the
       job's own QOS, and its usage is counted across all accounts and job QOSes,
       so ``MaxTRESPU`` on it caps what one user holds in the partition however
       many accounts they submit from. See :ref:`partition-qos`. Set at runtime
       with ``scontrol update PartitionName=<name> QOS=<qos>``; ``QOS=`` clears it.
       ``scontrol reconfigure`` leaves a runtime QOS in place when this key is
       absent; ``qos = ""`` clears it.
   * - ``topology``
     - string or null
     - ``null`` (cluster default)
     - Named topology placement uses in this partition (Slurm ``Topology=``).
       Must name a topology from ``[topology] file``, or ``default`` without
       one. See :doc:`topology`. Set at runtime with ``scontrol update
       PartitionName=<name> Topology=<name>``; ``Topology=`` restores the cluster
       default. ``scontrol reconfigure`` leaves a runtime value in place when
       this key is absent; ``topology = ""`` clears it.
   * - ``def_segment_size``
     - integer or null
     - ``null`` (none)
     - Slurm ``DefSegmentSize``: the segment size of a job that requests none
       (see :doc:`topology`). Set at runtime with ``scontrol update
       PartitionName=<name> DefSegmentSize=<n>`` or ``JobDefaults=DefSegmentSize=<n>``;
       ``0`` clears it. ``scontrol reconfigure`` applies it only when the file
       sets it.
   * - ``exclusive_topo``
     - bool
     - ``false``
     - Slurm ``Exclusive=TOPO``: every job submitted here holds its topology
       base blocks alone, as with ``--exclusive=topo``. Needs a block topology
       from ``[topology] file``. Set at runtime with ``scontrol update
       PartitionName=<name> Exclusive=TOPO`` (or ``ExclusiveTopo=YES``).
   * - ``priority_tier``
     - integer
     - ``0``
     - Priority ranking for this partition. Jobs on a higher-tier partition are
       treated as more urgent than jobs on a lower-tier partition, even if their
       raw submitted priority is the same. This allows a "premium" partition to
       bump jobs off a "standard" partition without the admin manually adjusting
       job priorities. A job that spans multiple partitions inherits the highest
       tier among them.
   * - ``preempt_mode``
     - string
     - unset
     - What the scheduler does to a running job in this partition when an
       eligible pending job needs its node.

       ``"cancel"`` — the running job is stopped and removed from the queue.
       ``"requeue"`` — the running job is stopped and put back in the queue;
       it will start again automatically once a node is free.
       ``"suspend"`` — the running job is paused (not stopped). It keeps its
       node allocation and continues automatically once the higher-priority job
       finishes. Because the node stays occupied, any other job that also needs
       that node exclusively will have to wait until the paused job either
       finishes or is cancelled.
       unset (default) — nothing configured, so this partition supplies no
       action. ``"off"`` — an explicit no-action; for this field the two
       resolve identically, differing only in that ``scontrol show partition``
       reports ``PreemptMode=NONE`` versus ``PreemptMode=OFF``, so you can
       tell whether anyone configured it.

       A running job's QOS ``preemptmode`` always overrides this field,
       including ``off`` (see ``preemptmode`` in :doc:`accounting`), so a
       QOS can shield its jobs from preemption regardless of what this field
       says. Set the field back to unset with ``PreemptMode=NONE`` (or an
       empty value) via ``scontrol update``.

       When a job spans several partitions, the most aggressive
       ``preempt_mode`` among them wins (``cancel`` > ``requeue`` >
       ``suspend`` > ``off``). Whether preemption is attempted at all is
       governed by ``scheduler.preempt_type``, not by this field. See
       :doc:`accounting` for the complete decision table.

       .. important::

          This setting governs **preemption**, and preemption arbitrates between
          two jobs that both hold a claim on the capacity. It does not cover
          :doc:`idle-fill-scheduling`, which is a different question: a borrowed
          job holds no claim at all, having exceeded its QOS group node quota and
          run only on capacity nobody with a claim wanted.

          Reclaim therefore consults none of ``preempt_mode``, the priority gap,
          the QOS allow list, or ``preempt_exempt_time``. With idle-fill enabled,
          the guarantee narrows from "running jobs in this partition are never
          kicked out" to **"jobs with a quota claim are never kicked out"**. The
          only guard on a borrowed job is ``idle_fill_exempt_secs``.

          A borrowed job is *defined* by being reclaimable, so shielding it would
          not produce a safer job — it would produce capacity that was lent out
          and can never be recovered, which is worse than never lending it. Two
          things bound the change: ``idle_fill_enabled`` is off by default, so no
          existing cluster behaves differently until an operator turns it on, and
          for every job running inside its quota, unset/``off`` on this field
          still means no preemption from the partition side — though a QOS can
          still shield or preempt independently of it.
   * - ``preempt_exempt_time``
     - integer or null
     - ``null`` (inherit global)
     - Per-partition override for the minimum seconds a job must have been running
       before it is eligible for preemption. Overrides ``scheduler.preempt_exempt_time``
       for jobs in this partition. Can be further overridden per-QOS by the QOS's
       ``preemptexempttime`` field. Can also be set at runtime without restart via
       ``scontrol update PartitionName=<name> PreemptExemptTime=<secs>``;
       use ``scontrol update PartitionName=<name> ClearPreemptExemptTime=yes``
       to revert to the global default.
   * - ``grace_time``
     - integer or null
     - ``null`` (unset)
     - Seconds a job preempted from this partition is given to wind down between
       the preemption warning and the kill. It applies only when the victim's QOS
       leaves ``GraceTime`` unset, and the QOS value wins otherwise, including an
       explicit ``0``. A job requested in several partitions takes the highest value
       among the ones its nodes belong to, so ``--partition=a,b`` running on
       ``a`` gets ``a``'s value only. ``0`` means no grace; unset contributes none. Applies to ``cancel`` and
       ``requeue`` preemption and is capped at the victim's remaining time limit. A value in
       ``spur.conf`` is applied on startup and ``scontrol reconfigure``; omitting
       it later does not clear a value already set at runtime. Set it at runtime with
       ``scontrol update PartitionName=<name> GraceTime=<secs>`` and revert it with
       ``scontrol update PartitionName=<name> ClearGraceTime=yes``. See
       :ref:`preemption grace time <qos-preempt-grace>`.
   * - ``max_tres_per_node``
     - table<string, integer>
     - ``{}`` (unlimited)
     - Cumulative cap on what all of this partition's jobs together may hold on
       one node. Keys: ``cpu``, ``mem`` (MiB), ``"gres/gpu"``,
       ``"gres/gpu:<type>"``; any other key is a load error. A missing key is
       unlimited; ``0`` forbids that resource. Binds even on an idle node. See
       :doc:`partition-resource-limits`.
   * - ``max_cpus_per_node``
     - integer
     - unset (unlimited)
     - Shorthand for ``max_tres_per_node.cpu`` (Slurm ``MaxCPUsPerNode``).
       Setting both is a load error, even when the values agree.
   * - ``max_mem_per_node``
     - integer (MiB)
     - unset
     - Largest memory one job may use on one node (per job, not cumulative).
       Mutually exclusive with ``max_mem_per_cpu``.
   * - ``max_mem_per_cpu``
     - integer (MiB)
     - unset
     - Largest memory per allocated CPU. A job asking for more is given more
       CPUs rather than rejected. Mutually exclusive with ``max_mem_per_node``.
   * - ``def_mem_per_node`` / ``def_mem_per_cpu`` / ``def_mem_per_gpu``
     - integer (MiB)
     - unset
     - Memory a job gets in this partition when it requests none. At most one
       of the three may be set.
   * - ``def_cpu_per_gpu``
     - integer
     - unset
     - CPUs per allocated GPU for a GPU job that sets neither ``-c`` nor
       ``--cpus-per-gpu`` — Slurm's ``DefCpuPerGPU``. Resolved when the job is
       submitted; a job listing several partitions uses it only if they all
       agree. Falls back to ``[scheduler] def_cpu_per_gpu``. Must be greater
       than ``0``.

``max_cpus_per_node`` and the five memory knobs above must be greater than
``0``; a ``0`` is a load error. Omit the key for no limit. ``scontrol`` and the
API read ``0`` as "unset", so a ``0`` here would change meaning once shown and
set again through them. To forbid a resource, set its key to ``0`` in
``max_tres_per_node``.

``[[nodes]]``
-------------

An array of tables overlaying scheduling policy onto nodes. Match nodes by hostlist
pattern (``names``) or by label (``selector``); an entry applies if **either**
matches, and the first matching entry wins.

.. list-table::
   :header-rows: 1
   :widths: 20 16 12 16 36

   * - Field
     - Type
     - Default
     - Reload
     - Description
   * - ``names``
     - string
     - ``""``
     - Live
     - Hostlist pattern, e.g. ``"gpu[001-008]"``, or the literal ``ALL``. Optional
       when ``selector`` is used.
   * - ``selector``
     - table<string, string>
     - ``{}``
     - Live
     - Apply this entry to nodes matching **all** key=value pairs.
   * - ``cpus``
     - integer
     - ``0``
     - Live; Restart on an entry that sets ``restricted_cores_per_gpu``
     - Cap on schedulable CPUs. The agent autodetects the host; a configured value
       below the detected count wins, a value above it is ignored (config cannot
       invent hardware). ``0`` means unset (use detected). Set this to the core
       count you want to schedule regardless of the host's BIOS SMT setting — it
       is the equivalent of Slurm's ``CPUs=``.
   * - ``memory_mb``
     - integer
     - ``0``
     - Live
     - Cap on schedulable memory in MB. Applied like ``cpus``: a value below
       detected wins, above is ignored. ``0`` means unset. Equivalent of Slurm's
       ``RealMemory=``. See also ``reserved_memory_mb``.
   * - ``reserved_memory_mb``
     - integer
     - ``0``
     - Live; Restart on an entry that sets spec cores or ``restricted_cores_per_gpu``
     - Memory in MB held back from the detected total for the OS and runtime
       (e.g. ROCm), so jobs cannot be packed into headroom the host needs. Applied
       together with ``memory_mb``; the smaller resulting value wins. Must be less
       than ``memory_mb`` when both are set (rejected at config load otherwise).
       Accepts the Slurm name ``mem_spec_limit`` as an alias. When the node also
       sets spec cores it is enforced on the ``spur`` cgroup root, and changing it
       is restart-only (see `Core and memory specialization`_).
   * - ``core_spec_count``
     - integer
     - ``0``
     - Restart
     - Number of physical cores reserved for node services (e.g. a WEKA client)
       and excluded from jobs — Slurm's ``CoreSpecCount``. Reserves whole cores
       (every hyperthread), picked as Slurm does: the highest core index within a
       socket first, alternating across sockets. ``CPUSpecList`` in
       ``scontrol show node`` shows the CPUs chosen. ``0`` means unset. Mutually
       exclusive with ``cpu_spec_list``.
   * - ``cpu_spec_list``
     - string
     - ``""``
     - Restart
     - Specific OS CPU IDs reserved for node services, e.g. ``"127,255"`` —
       Slurm's ``CpuSpecList`` (OS CPU IDs, not abstract indices). Every listed
       CPU must be online, and the list is widened to whole cores, so a CPU's
       hyperthread siblings are reserved with it. Mutually exclusive with
       ``core_spec_count``.
   * - ``daemons_off_spec``
     - bool
     - ``true``
     - Restart
     - Keep ``spurd``'s threads off the spec cores, so the daemon does not
       contend with the service that owns them. ``spurstepd`` supervisors inherit
       the mask in effect when they start; running supervisors are not re-pinned
       when the setting changes. This differs from Slurm, where the daemons run
       *on* the specialized cores unless ``SlurmdOffSpec`` is set: Spur defaults
       to keeping them off, since the service that owns the cores (e.g. a WEKA
       client) expects them to itself.
   * - ``restricted_cores_per_gpu``
     - integer
     - ``0``
     - Restart
     - Cores reserved next to each GPU for jobs that hold that GPU — Slurm's
       ``RestrictedCoresPerGPU``. Each GPU, in stable-id order, takes the
       lowest cores of its affinity that are not spec cores or another GPU's:
       the ``cores`` of its ``[[devices.gres]]`` entry if set (see
       ``[devices]`` below), else the cores of its NUMA node. Jobs without GPUs
       never get these cores. Requires ``[cgroup] enabled = true`` and
       ``constrain_cores = true`` (a load error otherwise). A node whose GPUs
       have no affinity, or too few free cores near them, is excluded from
       scheduling with a ``core-layout:`` reason. ``0`` means unset. Unlike
       Slurm, GPUs are taken in stable-id order rather than gres.conf order,
       and a node with the setting but no GPUs keeps all its cores for jobs
       instead of being marked down. With it, a ``cpus`` cap shrinks the CPUs
       jobs may use to whole cores and, as with Slurm's configured core count,
       keeps the lowest cores in socket-major order (the last socket's highest
       cores go first; spec cores are set aside before counting). Reserved
       cores per GPU are chosen inside what remains; a cap too small to leave
       each GPU its reserved cores is a ``core-layout:`` error, and changing
       ``cpus`` on such an entry needs a restart. Once picked, a GPU keeps its
       reserved cores when the layout is recomputed (a GPU added, removed or
       repartitioned, a spec or cap change) when possible: only new GPUs, or
       GPUs whose cores are no longer near them or usable, take the lowest
       free cores near them. If keeping every GPU's cores would leave some
       GPU too few, every GPU is re-picked lowest-first, as before.
   * - ``gres``
     - [string]
     - ``[]``
     - Not implemented
     - Generic resources. Reported by the agent at registration; declare local
       GRES pools under ``[devices]`` on the node instead.
   * - ``features``
     - [string]
     - ``[]``
     - Live
     - Node features/tags for ``--constraint`` matching. A node matching no entry
       has its features cleared.
   * - ``address``
     - string
     - none
     - Live
     - Fallback address used until the agent registers one. It never overrides an
       address an agent has already reported.
   * - ``weight``
     - integer
     - ``1``
     - Live
     - Scheduling weight; higher is preferred. Reset to ``1`` for a node matching
       no entry.

.. note::

   ``[[nodes]]`` does not list the nodes in the cluster. A node joins the
   cluster when ``spurd`` registers with the controller, so adding a block here
   does not create a node, and removing one does not remove a node — it only
   clears that node's features, weight, and resource caps (reverting to the
   agent-detected inventory). Remove a node with ``spur node remove <node>``,
   which takes a :ref:`cluster admin <privileged-operations>`. When ``spurd``
   stops, the node stays in the inventory as ``down`` with the reason
   ``agent shutdown``. It returns to service when the agent registers and sends
   heartbeats again. An operator drain is kept through the restart. A removed
   node stays out while its ``spurd`` keeps running and returns when ``spurd``
   restarts (older agents return at once); see :ref:`keeping a removed node out <removed-node-keep-out>`. This differs
   from Slurm, where ``NodeName=`` lines in ``slurm.conf`` define the node set.
   For configuration-driven removal in Spur, see :ref:`configured-node-list`.

Resuming a node with ``scontrol update NodeName=<node> State=RESUME`` (or
``State=IDLE``) clears its administrative hold. The displayed state reflects
its current allocations: ``IDLE`` when neither CPUs nor devices are allocated;
otherwise ``ALLOCATED`` when the allocated CPU count meets or exceeds the node's
reported CPU capacity, and ``MIXED`` when it is below that capacity. Explicit
``State=MIXED`` and ``State=ALLOCATED`` requests use the same derivation.
Running jobs keep their allocations and continue executing.

These service states are also reconciled whenever the controller applies node
resource policy, including live ``scontrol reconfigure``, agent inventory updates,
and snapshot restore. Restored states reflect the current controller's resource
caps; unavailable and administratively held states are preserved.

Core and memory specialization
~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

``core_spec_count`` / ``cpu_spec_list`` and ``reserved_memory_mb`` reserve CPUs
and memory on a node for services that run alongside jobs — a WEKA client
frontend, for example. The controller computes the node's core layout from the
CPU topology the agent reports, and ``spurd`` enforces it on the ``spur`` cgroup
root, which every job runs under:

* ``cpuset.cpus`` excludes the spec CPUs, so no job can land on them.
* ``memory.high`` is set to the node's memory minus ``reserved_memory_mb``. It
  only throttles jobs. ``memory.max`` is lowered to the same value once no job
  that was running when ``spurd`` took up the current layout (or started) is
  still running, because lowering a hard limit below a running job's usage can
  OOM-kill it. Until then the reservation is pending (throttled, not
  hard-capped). For jobs running at a layout change, ``memory.high`` and
  ``memory.max`` are held at their previous values until those jobs end; a
  change that leaves jobs more memory applies at once. A restarted ``spurd``
  keeps a ``memory.max`` its predecessor set. Without ``reserved_memory_mb`` the
  root's memory limits stay at ``max``.

The service itself still has to pin to the reserved CPUs (e.g. WEKA's own
``isolate_cpusets`` / frontend core setting); Spur guarantees only that jobs stay
off them.

**Prerequisites.** ``[cgroup] enabled = true`` is required: jobs join the
enforced root only through managed cgroups, so spec cores with cgroups disabled
are rejected at config load. A node refuses launches (``failed_precondition``)
until its layout is written to the root.

**Showing it.** ``scontrol show node`` reports ``CPUTot`` (all CPUs),
``CPUEfctv`` (CPUs left for jobs), ``CoreSpecCount``, ``CPUSpecList`` (the source
of truth for which CPUs are reserved), ``MemSpecLimit`` and, when
``restricted_cores_per_gpu`` is set, ``RestrictedCoresPerGPU=<cores>(CPUs:<list>)``
(the ``(CPUs:...)`` part, the union over all GPUs, is omitted when the node has no
GPUs to reserve cores for). Each GPU's own picks are on its ``GPUDevice=`` line as
``ReservedCPUs=<list>``, next to ``AffinityCPUs=<list>``, the CPUs they are
drawn from (its ``[[devices.gres]] cores=``, else its NUMA node's). The
``CPUTot=`` line carries ``Sockets=``, ``CoresPerSocket=`` and ``ThreadsPerCore=``
from the node's reported topology.

**Changing it.** ``core_spec_count``, ``cpu_spec_list``, ``daemons_off_spec`` and
``restricted_cores_per_gpu`` are restart-only, and so are ``reserved_memory_mb``
on an entry that sets spec cores or ``restricted_cores_per_gpu`` and ``cpus`` on
an entry that sets ``restricted_cores_per_gpu``, because the layout is part of
the inventory agent and controller agree on.
``scontrol reconfigure`` with such a change is rejected as a whole and applies
nothing, including unrelated live edits in the same file. Change the settings and
restart the controllers, then run ``scontrol reconfigure`` so the saved
``[[nodes]]`` match (see :ref:`live settings in an HA cluster <reconfigure-ha>`);
agents pick up the new layout when they re-register.

A GPU whose new reserved CPUs are still held by jobs that started before the
change is not used until those jobs end: queued jobs that need it wait with
pending reason ``Resources``; that wait does not count toward
``max_batch_requeue``. A launch refused because those CPUs are still held is
spared up to 5 times before it counts. CPU-only jobs are not affected.

Running jobs keep their CPUs and memory limits until they end: ``spurd`` never
removes a CPU a running job is bound to from the ``spur`` root, and holds the
root's ``memory.high`` and ``memory.max`` at their previous values while jobs
from before the change run. The root narrows to the new layout as those jobs
end.

**When it cannot be enforced.** A node is excluded from scheduling and shown as
``DRAIN`` with a ``core-layout:`` reason (in ``sinfo -R``, ``scontrol show node``
and the REST API) when:

* its settings cannot yield a layout — spec cores covering every core, a listed
  CPU that is offline, no reported topology, or ``reserved_memory_mb`` covering
  all of the node's memory. The node keeps the last layout it enforced, so running
  jobs stay off the reserved CPUs;
* ``spurd`` reports it cannot enforce the layout (``core-layout: not enforced:``),
  for example because the root is not writable or the node's own ``[cgroup]`` is
  disabled. A corrected policy still reaches such a node when it re-registers.

This is derived state, not an operator drain, and clears once the cause is fixed.
A restarted ``spurd`` leaves the root exactly as it found it until it has
received the node's policy; if the controller cannot compute it, ``spurd`` keeps
the existing limits and refuses new jobs. ``spurd`` resets root limits it wrote
itself (a marker in its state directory records them, and is removed if the root
is gone after a reboot), and also resets a root it finds already narrower than
its current layout allows, even without that marker, as long as the node holds
a core layout. Limits an operator set on the ``spur`` root on a node without
specialization — neither spec cores nor ``restricted_cores_per_gpu`` configured —
are left alone; on a node with either, ``spurd`` owns the root and resets limits
it did not set itself.

``[network]``
-------------

WireGuard mesh networking and the agent port.

.. list-table::
   :header-rows: 1
   :widths: 24 10 18 16 32

   * - Field
     - Type
     - Default
     - Reload
     - Description
   * - ``wg_enabled``
     - bool
     - ``false``
     - Restart
     - Enable WireGuard mesh networking. For a managed k0s cluster using Calico,
       selects ``bird`` native routing when enabled or ``vxlan`` when disabled;
       it does not change kuberouter's CNI configuration.
   * - ``wg_cidr``
     - string
     - ``"10.44.0.0/16"``
     - Restart
     - CIDR for WireGuard address allocation. Validated as an IPv4 CIDR when
       ``[cluster]`` is enabled.
   * - ``wg_interface``
     - string
     - ``"spur0"``
     - Restart, Agent restart
     - WireGuard mesh interface name. ``spurd`` uses it to detect its mesh
       address, report its mesh public key, and apply pushed mesh membership
       to the live interface. The ``SPUR_WG_INTERFACE`` environment variable
       overrides it for ``spurd``. With ``[cluster]`` and ``wg_enabled`` on,
       ``spurctld`` reads peer endpoints from it. ``spur net`` takes
       ``--interface`` instead and does not read this field.
   * - ``wg_port``
     - integer
     - ``51820``
     - Not implemented
     - Intended as the WireGuard listen port. No code reads it.
   * - ``agent_port``
     - integer
     - ``6818``
     - Not implemented
     - Each agent advertises its own port at registration, and the controller
       falls back to ``6818`` when it does not. Set the agent's port through its
       ``--listen`` address instead.
   * - ``reject_loopback_comm_addr``
     - bool
     - ``false``
     - Live
     - Reject a node registration whose advertised address is a loopback
       address, which would otherwise make the node unreachable from the
       controller.

``[logging]``
-------------

.. list-table::
   :header-rows: 1
   :widths: 18 12 12 18 40

   * - Field
     - Type
     - Reload
     - Default
     - Description
   * - ``level``
     - string
     - Not implemented
     - ``"info"``
     - Intended log level. Use the ``--log-level`` flag or the ``RUST_LOG``
       environment variable instead. ``spurd`` logs the command line of a job
       step or an exec into a running job only at ``debug``, because arguments
       can carry credentials.
   * - ``format``
     - string
     - Not implemented
     - ``"text"``
     - Intended log format. Output format is not configurable.
   * - ``file``
     - string
     - Not implemented
     - none
     - Intended log file path. Logging to a file is not implemented; daemons log
       to stderr, so redirect via the service manager (for example systemd's
       journal) instead.
   * - ``audit_rpcs``
     - bool
     - Restart
     - ``false``
     - Log every authenticated controller RPC, reads included, on the
       ``audit_rpc`` tracing target with the method, authenticated user, peer
       address, and outcome. Slurm's ``DebugFlags=AuditRPCs``. Off by default
       because it is the highest-volume log Spur emits. Requests refused during
       authentication are logged unconditionally on the main log instead, so
       they do not depend on this setting. The controller reads this at startup,
       so changing it needs a restart rather than ``scontrol reconfigure``. See
       :doc:`accounting`.

.. note::

   **Diagnosing a message that failed to decode.** If a controller cannot decode
   a request, it logs a warning naming the message type, its length, its SHA-256,
   and the underlying decode error. For an invalid-UTF-8 field such as a corrupted
   job script it adds a *candidate* location — the field path and the byte offset
   of the first non-UTF-8 byte — flagged as a heuristic, because a non-UTF-8 byte
   can fall in a legitimate binary field rather than at the real fault. A hex
   window of the bytes at that offset is logged only at debug level, because it is
   request content such as a job script or environment that can carry
   credentials; enable it with ``RUST_LOG=info,spur_proto::codec=debug`` while
   diagnosing. The bytes never go back to the client; the client's error carries
   the message type, the decode error, the length, and the candidate offset. A
   second warning, from the controller's RPC layer, records the method, the peer,
   and whether the request was ``forwarded``, so together they tell a corrupted
   direct request from a corrupted forwarded one (the ``audit_rpcs`` log does not
   carry that flag). One case reads differently: when the leader cannot decode a
   request a follower forwarded, the follower passes the leader's error back to
   its client and also logs the RPC-layer warning, with ``forwarded=false`` and
   no codec warning beside it; the codec warning for that request is in the
   leader's log.

``[rlimits]``
-------------

POSIX ``RLIMIT_*`` values ``spurd`` applies to job steps at launch.

**Reload: Agent restart.**

.. list-table::
   :header-rows: 1
   :widths: 18 12 22 48

   * - Field
     - Type
     - Default
     - Description
   * - ``memlock``
     - string
     - ``"unlimited"``
     - ``RLIMIT_MEMLOCK`` for job processes. ``"unlimited"`` (also ``""`` or
       ``"0"``) sets ``RLIM_INFINITY``; ``"inherit"`` leaves whatever ``spurd``
       inherited; a byte-count string (e.g. ``"1073741824"`` for 1 GiB) sets a fixed
       cap. An invalid value errors at parse time.

.. note::

   ``memlock = "unlimited"`` lets RDMA and NCCL workloads pin memory out of the box.
   Lower it only when a hard cap is required.

.. _salloc-config:

``[salloc]``
------------

How ``salloc`` (``spur alloc``) behaves once its allocation is granted. ``salloc``
reads this from ``spur.conf`` on the host it runs on, so set it on every login
node.

**Reload: none.** Each ``salloc`` invocation reads the file.

.. list-table::
   :header-rows: 1
   :widths: 24 10 10 56

   * - Field
     - Type
     - Default
     - Description
   * - ``use_interactive_step``
     - bool
     - ``false``
     - Start the shell as an interactive step on the allocation's first node
       instead of on the submit host, so the work typed at the prompt runs on
       the allocated hardware and inside the job's cgroup. Slurm
       ``LaunchParameters=use_interactive_step``. Applies only when
       ``salloc``'s stdin is a terminal, so scripted ``salloc`` runs keep a
       local shell. Users override it per invocation with
       ``--interactive-step`` / ``--no-interactive-step``. See
       :ref:`salloc-interactive-step`.

``[mpi]``
---------

PMIx plugin settings for ``--mpi=pmix`` jobs (batch launch and ``srun`` steps).

Plugin loading happens on the node, so those fields need an agent restart; the
per-step directory and timeouts are sent by the controller with each dispatch and
are reloadable.

.. list-table::
   :header-rows: 1
   :widths: 26 10 18 16 30

   * - Field
     - Type
     - Default
     - Reload
     - Description
   * - ``plugin_dir``
     - string
     - ``"/usr/lib/spur"``
     - Agent restart
     - Directory searched for the PMIx plugin when ``pmix_plugin`` is unset.
   * - ``pmix_plugin``
     - string
     - ``""``
     - Agent restart
     - Explicit path to the PMIx plugin. When empty, the plugin resolves to
       ``<plugin_dir>/spur_mpi_pmix.so``.
   * - ``pmix_min_version``
     - string
     - ``"4.1.0"``
     - Agent restart
     - Minimum PMIx library version accepted when loading the plugin.
   * - ``pmix_tmpdir``
     - string
     - ``"/tmp/spur-pmix"``
     - Live
     - Base directory for per-step PMIx scratch (namespace and rank state).
   * - ``modex_connect_timeout_secs``
     - integer
     - ``5``
     - Live
     - Timeout for a step's initial connection to the PMIx modex.
   * - ``modex_fence_timeout_secs``
     - integer
     - ``120``
     - Live
     - Timeout for a collective fence across the step's ranks.
   * - ``modex_verify_timeout_secs``
     - integer
     - ``30``
     - Live
     - Timeout for post-fence modex verification.

.. note::

   ``plugin_dir`` defaults to ``/usr/lib/spur``. Tarball installs
   (``INSTALL_DIR=/opt/spur/bin``) put ``spur_mpi_pmix.so`` in
   ``/opt/spur/lib/spur`` — set ``plugin_dir`` to that directory or install the
   ``.so`` under the default path. Create ``pmix_tmpdir`` on every agent
   (``chmod 1777``). Ubuntu ``libpmix2t64`` needs ``PMIX_MCA_gds=hash`` on
   ``spurd`` and in ``$HOME/spur/mpi/env.sh``. Full MPI bring-up, including
   Open MPI TCP interface pinning on multi-NIC nodes, is in
   :doc:`/deployment/native-host`.

``[update]``
------------

Startup update checks and optional auto-download.

**Reload: Restart** for every field below — the controller configures its update
checker once at startup.

.. note::

   These fields apply to ``spurctld`` only. ``spurd`` runs its own startup update
   check with built-in defaults and does not read this section, so
   ``check_on_startup = false`` does not stop agents from checking.

.. list-table::
   :header-rows: 1
   :widths: 22 12 22 44

   * - Field
     - Type
     - Default
     - Description
   * - ``check_on_startup``
     - bool
     - ``true``
     - Check for updates on daemon startup.
   * - ``auto_update``
     - bool
     - ``false``
     - Automatically download and install updates.
   * - ``channel``
     - string
     - ``"stable"``
     - Release channel: ``"stable"`` or ``"nightly"``.
   * - ``cache_dir``
     - string
     - ``"/var/cache/spur"``
     - Directory for the update-check cache file.

.. note::

   Daemons never auto-restart, even with ``auto_update = true``. A downloaded update
   takes effect on the next manual restart.

``[admission]``
---------------

Controls which nodes may register with the controller.

**Reload: Live.**

.. list-table::
   :header-rows: 1
   :widths: 16 12 16 56

   * - Field
     - Type
     - Default
     - Description
   * - ``mode``
     - string
     - ``"open"``
     - Node admission mode. ``open`` requires no join token; ``token`` requires a
       registering ``spurd`` to present a valid admission token. Job completion
       reports are not node-authenticated: in either mode, any caller that
       passes RPC authentication can report a job finished by naming one of its
       allocated nodes. The one exception is the report that an ``srun --pty``
       session exited: with ``token`` and an ``[auth]`` signing key, the
       controller acts on it only when it carries the reporting node's own node
       token. Every other completion report, including one for the same
       ``srun --pty`` job, is taken on trust.

   * - ``node_names``
     - string[]
     - unset
     - Optional list of the nodes allowed in the cluster, expressed as node
       names or Slurm hostlist expressions. Applies in both admission modes.
       Unset (and no list saved) means no name filter: any node that passes
       the admission mode registers. An explicit empty list permits no nodes.
       See :ref:`configured-node-list`.

See :doc:`accounting` for managing admission tokens with ``spur token``.

.. _configured-node-list:

Configuration-driven node removal
~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

By default ``node_names`` is unset, so registration is not filtered by name:
any node that passes the admission mode registers, and registered nodes remain
in the inventory until explicitly removed with ``spur node remove <node>``. ``[[nodes]]`` entries describe resource limits
and scheduling policy; deleting one does not delete a registered node.

To manage the inventory through ``spur.conf``, list the allowed nodes:

.. code-block:: toml

   [admission]
   mode = "open"  # or "token"; node_names is enforced in either mode
   node_names = ["compute[01-04]", "service-a"]

``node_names`` takes effect through ``scontrol reconfigure``, which saves the list
in Raft and is the only operation that deletes nodes for it; a restart never
saves the list or deletes a node. List each node under the name it registers
with: ``spurd --hostname``, or the host's own hostname, which may be a fully
qualified name. ``sinfo`` shows the registered names.

On ``scontrol reconfigure``, registered nodes absent from the new list are
deleted, including DOWN nodes whose agent or container is already gone. The
controller refuses the whole reconfigure, every section included, if any node to
be deleted still holds job allocations, has allocated resources, belongs to a
reservation, or belongs to the managed Kubernetes cluster. Drain those nodes, wait
for their allocations to finish, and remove reservation and Kubernetes membership
first. ``spur k8s remove-nodes`` removes workers from a cluster brought up with
``spur k8s up --nodes``, ``--partition``, or ``--selector`` while it is up. A
control-plane node, the last members, a degraded cluster, or a cluster brought up
without a scope (which spans every node) needs ``spur k8s down``. Node roles clear
once the teardown finishes, so retry the reconfigure if it reports that the
teardown has not finished. In the same change, remove a deleted node from any
partition ``nodes`` list and external block file that names it, and cancel
pending jobs that request it by name; such jobs otherwise stay pending, and a
block file that still names it makes every later ``scontrol reconfigure`` fail.

On each deleted host, stop and disable ``spurd``. A still-running agent keeps
retrying registration and logging the refusal, and a restarted one exits, so a
service manager that restarts it loops. Remove the host's mesh peer as described
in :ref:`wireguard-remove-node`.

The list and its deletions commit together, before any partition change in the
same reconfigure, so a refusal leaves the list, the nodes, and the partitions
unchanged. A reconfigure that fails or times out after submitting the list may
still save it and delete nodes, and some partition changes and the rest of the new
configuration may be unapplied. Fix the cause and rerun ``scontrol reconfigure``,
which is safe to repeat, to reach a known state.

Once saved, the list rejects later registration of an excluded name, so a
still-running or recreated agent cannot recreate a deleted record. To admit it
again, restore its name and reconfigure. ``spur node remove`` of a node that is
still listed does not keep it out: its agent registers again on its next
heartbeat. Adding names does not create node records: each permitted agent must
register. While a saved list is in force (not a cleared one), reservations,
Kubernetes membership, and job placement also refuse nodes that are excluded or
not yet registered. A token is
still required when ``mode = "token"``. The list applies to all node sources;
there is no mode that mixes listed and unlisted nodes. Names match exactly,
including case. ``spurctld`` refuses to start, and ``scontrol reconfigure``
fails, if the list is invalid; other programs that read the same file ignore it.
Before a rolling restart, run ``scontrol reconfigure`` on the edited file so a
typo is caught while the controllers are still running; a valid list is then
saved and applied, deleting unlisted nodes as described above.

``node_names = []`` deliberately deletes every registered node, subject to the
same refusals, and rejects every new registration. Removing the field and running
``scontrol reconfigure`` saves a cleared list: dynamic registration resumes and
nothing is refused for being unregistered. Deleted records are not restored, but
any agent still running on a deleted host registers again on its next heartbeat.
Removing the field without running ``scontrol reconfigure`` keeps a saved list in
force. Names support letters, digits, dots, underscores, and hyphens; the list is
bounded to 100,000 distinct names of at most 255 bytes each, and to 1,000,000
names counted before duplicates are removed. Wildcards and label selectors belong
in ``[[nodes]]`` and ``[[partitions]]``, not here.

Before the first ``scontrol reconfigure`` saves a list, the current leader refuses
names that are neither in the list it loaded at startup nor already registered.
On the first registration it accepts, it logs once per controller process that
the list is not saved yet. Registered nodes missing from the list are kept, and
job placement, reservations, and Kubernetes membership are not checked against
it. A failover can change which list applies, so give every controller the same
file. Once any list has been saved or cleared, it is restored from Raft and
snapshots and remains authoritative across leader changes and controller
restarts. A different list in the file is logged the same way and ignored until
``scontrol reconfigure``, which reads the leader's file; a file without
``node_names`` logs nothing. A refused agent logs ``is not allowed by
admission.node_names`` when it starts; a running agent only logs that its
re-registration failed.

In Slurm, the ``NodeName=`` lines in ``slurm.conf`` define the node set; there is
no separate deletion-enabling knob. In Slurm 24.11 and later, a node is removed by
draining it, removing it from ``slurm.conf`` on every host, and running
``scontrol reconfigure``. Slurm 24.05 and earlier require stopping ``slurmctld``,
updating ``slurm.conf`` everywhere, restarting every ``slurmd``, and then starting
``slurmctld``. See the `Slurm node-removal FAQ
<https://slurm.schedmd.com/faq.html#rem_nodes>`_. Slurm `dynamic nodes
<https://slurm.schedmd.com/dynamic_nodes.html>`_ are not defined in
``slurm.conf`` and are removed with ``scontrol delete nodename``. Spur makes this
list explicit to preserve existing deployments that discover nodes dynamically.
Upgrade every controller before setting it; see :ref:`upgrading-node-names`.

``[devices]``
-------------

GPU and generic-resource discovery.

**Reload: Agent restart** for every field below, including each
``[[devices.gres]]`` entry — the device registry built from these settings is
first read when ``spurd`` starts. After startup, ``spurd`` periodically
re-discovers the live device inventory and re-registers with the controller
when the schedulable inventory changed, so ``scontrol show node`` GRES
converges to hardware changes without an agent restart — see
`Node inventory convergence`_ below.

.. list-table::
   :header-rows: 1
   :widths: 20 16 16 48

   * - Field
     - Type
     - Default
     - Description
   * - ``auto_detect``
     - bool
     - ``true``
     - Discover devices from sysfs (AMD GPUs via KFD, AMD Pollara AI NICs as
       ``nic`` and their virtual functions as ``vnic``) for every device kind
       (``gpu``, ``nic``, ``vnic``) that no on-disk CDI spec supplies. An
       on-disk spec supplying a kind, under any CDI kind name (``amd.com/gpu``
       or ``hpc.example.org/gpu`` both supply ``gpu``), turns off discovery of
       that kind only, and ``spurd`` logs a warning saying so. For an on-disk
       ``amd.com/gpu`` spec, only refresh topology for its matching AMD
       devices; see :doc:`fabric-observation`.
   * - ``cdi_spec_dirs``
     - [string]
     - ``[]``
     - Extra directories to scan for CDI specs, beyond ``/etc/cdi`` and
       ``/var/run/cdi``.
   * - ``gres``
     - [table]
     - ``[]``
     - File-based or countable GRES pools; see below.

Each ``[[devices.gres]]`` entry uses Slurm GRES syntax with fields ``name``
(required), ``type``, ``file``, ``multiple_files``, ``count``, ``cores`` and
``flags`` ([string]). ``links`` is accepted for Slurm compatibility but has no
effect. An entry with ``file`` is a set of devices of any kind: the
node reports each one, the scheduler hands out specific devices, and a job is
given the device nodes it was allocated. Examples:

.. code-block:: toml

   [[devices.gres]]
   name = "gpu"
   file = "/dev/dri/renderD[128-129]"
   flags = ["amd_gpu_env"]

   [[devices.gres]]
   name = "nic"
   type = "pollara400"
   file = "/dev/infiniband/uverbs[0-1]"

   [[devices.gres]]
   name = "bandwidth"
   type = "lustre"
   count = 4096
   flags = ["count_only"]

``cores`` lists the cores near a device, by core index as in Slurm's
``gres.conf Cores=`` (for example ``"0-63"``). Only GPUs use it, to place their
reserved cores; on other kinds it is accepted and has no effect. To set
``type`` or ``cores`` on a device Spur already knows from CDI (auto-detected,
or from a CDI spec), give an entry of the same ``name`` that names one of its
device nodes, for example a GPU's render node or the ``uverbs`` node of a NIC. The
entry is merged into the devices it names instead of adding a device: its
``type`` and ``cores``, where set, replace what discovery or the CDI annotations
reported, and each device keeps its discovered device nodes.
``/dev/kfd`` and other nodes every device of a kind shares do not name a
device. A node several devices share, such as the ``/dev/dri/cardN`` of a
partitioned GPU, names all of them unless the entry also names a node of only
one. Device nodes of the entry outside the devices it names are dropped, with
a warning in the ``spurd`` log. An entry that names no known device is a device
of its own, unless it shares a device node with a discovered or CDI device;
then it is dropped with a warning. Entries may share nodes with each other,
such as a partitioned GPU's card node or a vendor control node. A GPU with no ``cores`` uses the CPUs of its NUMA
node. Each partition of a partitioned GPU has its own render node, so give one
entry per partition to set them apart.

.. code-block:: toml

   [[devices.gres]]
   name = "gpu"
   file = "/dev/dri/renderD128"
   cores = "0-15"

A count-only entry named like a kind the node hands out by device (for example
``gpu``, or ``nic`` on a node with discovered NICs) is ignored. Once a kind was
handed out by device, it stays so until ``spurd`` restarts, even if all of its
devices disappear; a restart re-evaluates it.

Node inventory convergence
~~~~~~~~~~~~~~~~~~~~~~~~~~

Beyond the startup scan, ``spurd`` re-discovers device inventory on an interval
and re-registers with the controller whenever the schedulable inventory
changed. This is how an out-of-band AMD MI300X compute-partition switch
(SPX/CPX, via ``amd-smi``) reaches the controller: ``scontrol show node`` GRES
converges to the new device count without restarting ``spurd``.

* The refresh interval defaults to 60s and is overridable per-agent with the
  ``SPUR_INVENTORY_REFRESH_SECS`` environment variable.
* A partition switch is a hardware constraint: it must be performed on a
  **drained, idle** node. Once the switch completes, the agent's next refresh
  picks up the new inventory and converges automatically.
* Each partition of a partitioned GPU is one device. Its
  ``spur.amd.com/pci-bdf`` annotation is the address of the parent GPU, which is
  the same for all partitions and is the address that ``lspci`` shows. Its
  ``spur.amd.com/stable-id`` annotation is different for each partition.

.. note::

   With ``auto_detect = true``, matching AMD devices receive live topology
   observations even when on-disk CDI specs supply their injection edits.
   Device selection and other static CDI metadata still require regenerating
   those specs. With ``auto_detect = false``, all CDI metadata is re-read from
   disk and changes only when the specs change. See :doc:`fabric-observation`
   for the read-only fabric observation contract and its scheduling limits.
   With ``auto_detect = false`` and no on-disk CDI specs, GPU inventory is empty;
   GPU-property constraints require automatic discovery or equivalent CDI specs
   containing the requested GPU properties.

.. _gpu-partition-mode-change:

Changing a GPU's partition mode
~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

A compute-partition change (SPX/CPX/QPX/DPX, in any direction) or a
memory-partition change that reshapes the compute partitions is destructive to
silicon identity. Perform it only on a node with no GPU jobs running.

* ``spurd`` needs no restart: its periodic inventory refresh (see above)
  picks up the new partitions and re-registers the node, and the controller
  then schedules against the new layout.
* With ``auto_detect = true``, ``spurd`` rewrites ``/etc/cdi/amd.json`` to
  match the new hardware, but only if that file carries the
  ``spur.amd.com/auto-detected: "true"`` annotation, which ``spur k8s up``
  writes. A spec written by another tool is left untouched; ``spurd`` logs a
  warning, and that tool must regenerate the spec itself.
* If GPU jobs are still running when the partitions change, ``spurd`` keeps
  reporting each partition they hold under its old id and advertises none of
  that GPU's new partitions, nor an old partition a finished job released,
  until every job that held the GPU before the change ends. This holds across
  a ``spurd`` restart. The jobs themselves are not failed or requeued.

**What an operator sees.** A fenced GPU shows up as fewer GPU GRES in
``scontrol show node`` than the hardware has, and as an entry in
``inventory-fences.json`` (below). When the change removes a partition a job
holds, ``spurd`` also logs
``allocated device changed; pinning held gpus, converging free pool only``;
when the held partition keeps its id in the new layout, the fence is applied
without that warning. If a fence outlasts the warning threshold (one hour),
``spurd`` warns that a job may be leaking its pre-change partition.

**State on disk.** ``spurd`` keeps two files under ``<state_dir>/runtime/``
(``state_dir`` defaults to ``/var/spool/spur``):

* ``inventory-baseline.json``: the last inventory the controller acknowledged.
  A restart compares the fresh discovery against it to tell a re-encoding of
  the same partitions from a partition change.
* ``inventory-fences.json``: the fenced GPUs and the partitions their
  pre-change jobs still hold.

Neither file needs editing. If the baseline is missing, ``spurd`` falls back
to the legacy id rule and still honours the fence file.

**How a fence clears.** It lifts on its own when the last job that held the
GPU before the change exits; the next refresh then advertises the new
partitions. A ``spurd`` restart with no such job still running also drops it.
To clear one held by a leaked job, cancel that job.

**Known limits.**

* A new ``srun`` step into a job whose GPU stayed fenced across a ``spurd``
  restart is refused; the job's existing steps keep running.
* A job already queued when the last holder of a fenced GPU exits can be
  refused once on the released partition; it runs after the next refresh.

``[isolation]``
---------------

Job isolation layers.

.. warning::

   **Reload: Not implemented** for every field in this section. ``spurd`` does not
   read ``[isolation]``, so none of these values changes any behaviour — including
   setting one to ``false`` to disable a layer. Do not treat this section as a
   security control. The table below records the intended meaning of each field
   and how the corresponding behaviour is actually selected today.

.. list-table::
   :header-rows: 1
   :widths: 18 12 14 56

   * - Field
     - Type
     - Default
     - Intended meaning / actual behaviour
   * - ``setuid``
     - bool
     - ``true``
     - Run jobs as the submitting user's UID/GID. Always applied when ``spurd``
       runs as root; not gated by this field.
   * - ``namespaces``
     - bool
     - ``true``
     - PID and mount namespace isolation. Applied whenever ``spurd`` runs as
       root, except for multi-rank ``--mpi=pmix`` wrappers which stay in the host
       namespace; not gated by this field.
   * - ``seccomp``
     - bool
     - ``true``
     - seccomp-BPF syscall filter. Opt-in via the ``SPUR_SECCOMP=1``
       environment variable on ``spurd`` and **off** unless that is set.
   * - ``landlock``
     - bool
     - ``true``
     - Landlock filesystem access control. Actually opt-in via the
       ``SPUR_LANDLOCK=1`` environment variable on ``spurd`` and **off** unless
       that is set.

``[cgroup]``
------------

cgroup-v2 resource enforcement that ``spurd`` applies to native-host jobs. Every
process the agent starts for a job — the batch payload, ``srun`` steps, ``spur
exec``, and interactive attach — is confined beneath
``/sys/fs/cgroup/spur/job_<id>_<attempt>``. That directory carries the limits and
the device filter; each step runs in its own ``step_<n>`` leaf underneath it and
inherits both, because cgroup v2 will not hold processes in a node whose
children have controllers enabled. The limits are derived from the **per-node
budget the controller allocated** — not from the ``--cpus-per-task`` / ``--mem``
the user requested. A step that asks for a share of its own adds a CPU cap,
memory cap or device filter to its leaf on top of the job's
(:ref:`step-own-share`); that needs root, ``enabled``, and the matching
``constrain_*`` setting, or the step is refused. Kubernetes jobs are unaffected:
there the kubelet owns the cgroups.

``spurd`` also enables the ``io`` controller for job directories, so each
``job_<id>_<attempt>`` has an ``io.stat`` with the job's block-device I/O.
No I/O limits are set; a kernel without the controller only loses those
statistics.

.. warning::

   These settings bound a job only when ``spurd`` runs as root, and with the
   default ``required = false`` a host that cannot apply a constraint — missing
   ``CAP_NET_ADMIN`` for the device filter, say — logs a warning and runs the work
   unconstrained. Set ``required = true`` to make that case fail closed instead.
   See :ref:`cgroup-containment-gaps` for what remains even then: a step leaf
   carries no budget of its own unless the step asks for one, and the
   site-supplied task hooks run outside the job cgroup.

.. note::

   Upgrading a cluster whose ``spur.conf`` has no ``[cgroup]`` section changes
   what gets enforced — see :ref:`cgroup-upgrade-notes`.

.. list-table::
   :header-rows: 1
   :widths: 20 8 10 14 48

   * - Field
     - Type
     - Default
     - Reload
     - Description
   * - ``enabled``
     - bool
     - ``true``
     - Agent restart
     - Master switch. When ``false``, no cgroup is created and no limit is
       applied.
   * - ``required``
     - bool
     - ``false``
     - Agent restart
     - Refuse the work when a requested constraint cannot be applied, instead of
       warning and running it unconstrained. This gates a batch launch, the
       registration of an interactive allocation (``salloc``, standalone
       ``srun``), and a step that did not end up in its job's cgroup. See the
       note below.
   * - ``constrain_cores``
     - bool
     - ``true``
     - Agent restart
     - Pin the job to its allocated cores via ``cpuset.cpus``. With
       ``cpu_quota`` off this is the only CPU bound, so a job whose allocation
       yields no cores runs CPU-unconstrained and ``spurd`` logs a warning.
   * - ``cpu_quota``
     - bool
     - ``false``
     - Agent restart
     - Additionally cap CPU time with a CFS quota (``cpu.max``). Off because the
       cpuset already bounds whole-core allocations; enabling it adds a hard
       throttle on top.
   * - ``constrain_ram_space``
     - bool
     - ``true``
     - Agent restart
     - Cap memory via ``memory.max`` and ``memory.high``. Costs some per-node job
       throughput — see the note below.
   * - ``allowed_ram_percent``
     - int
     - ``100``
     - Agent restart
     - Hard ceiling (``memory.max``) as a percentage of the allocated memory.
       ``memory.high`` stays at 100% of the allocation, so the default makes the
       two equal and a value above 100 opens a soft-throttle band. Must be at
       least 1. Ignored when ``constrain_ram_space`` is ``false``, where it
       reverts to 100%.
   * - ``constrain_swap``
     - bool
     - ``false``
     - Agent restart
     - Bound swap via ``memory.swap.max``. Off by default, as in Slurm: while
       off, ``memory.max`` bounds resident memory only and a job that outgrows
       ``--mem`` swaps instead of being killed. Turning it on with
       ``constrain_ram_space`` off still bounds memory — see below.
   * - ``allowed_swap_percent``
     - int
     - ``0``
     - Agent restart
     - Swap allowance as a percentage of the allocated memory. ``0`` means no
       swap. Not capped at 100 — a swap-rich node may grant more swap than RAM,
       and Slurm places no upper bound on ``AllowedSwapSpace`` either.
   * - ``min_ram_mb``
     - int
     - ``30``
     - Agent restart
     - Floor for the memory ceilings, in MiB. Guards against a tiny ``--mem``
       creating a cgroup so small the job dies during its own startup.
   * - ``cleanup_timeout_secs``
     - integer
     - ``60``
     - Agent restart (new jobs)
     - Seconds to wait for job cgroup cleanup before requesting a node drain.
       ``0`` requests a drain immediately if cleanup is incomplete. Cleanup
       continues after the deadline; it does not authorize resource reuse.
       Raise it on nodes where teardown is slow (large-memory jobs, GPU reset,
       network filesystem unmounts), but keep ``[scheduler] complete_wait_secs``
       above the floor described for it in the ``[scheduler]`` table, which includes this
       value, so the agent, not a
       force-finish, drains the node. The controller's warning checks the
       ``[cgroup] cleanup_timeout_secs`` in the controllers' ``spur.conf``, which
       ``scontrol reconfigure`` applies on every controller, while each agent uses
       the value in its node's ``spur.conf`` (read at agent start). Set the
       controllers' value to the largest any node uses.
   * - ``oom_kill_job``
     - bool
     - ``true``
     - Agent restart
     - On OOM, kill every process in the job (``memory.oom.group``) instead of
       letting the kernel pick one.
   * - ``constrain_devices``
     - bool
     - ``true``
     - Agent restart
     - Restrict the job to the device nodes its allocation granted, using a
       cgroup-v2 BPF device filter. Default-deny: a job allocated no GPUs can open
       only the nodes listed under :ref:`device-filter-implicit-allow` below, and
       opening an unallocated GPU fails with ``EPERM`` whatever the job sets
       ``ROCR_VISIBLE_DEVICES`` to. Installing the filter needs ``CAP_BPF`` and
       ``CAP_NET_ADMIN`` (or ``CAP_SYS_ADMIN``) — ``CAP_BPF`` alone is insufficient for a
       cgroup-device program; without them the job runs with no device isolation.
   * - ``constrain_rdma_devices``
     - bool
     - ``true``
     - Agent restart
     - On a node that hands out RDMA devices per job (AI NICs, or a
       ``[[devices.gres]]`` entry with files under ``/dev/infiniband/``), a job
       can open those RDMA devices only if they are allocated to it; other
       ``/dev/infiniband/`` nodes stay open. ``false`` keeps all of
       ``/dev/infiniband/`` open to every job. The devices a job cannot open
       are fixed when it starts. No effect
       on other nodes, or with ``constrain_devices = false``, or when the device
       filter cannot be installed (see ``required``). See :doc:`ai-nics`.
   * - ``extra_device_paths``
     - [string]
     - ``[]``
     - Agent restart
     - Additional device node paths **every** job on this node may open, on top of
       its allocation and the implicit set below. The escape hatch for a site
       device the defaults miss, short of turning the filter off. A path that is
       not a device node is ignored, so an entry for hardware this node lacks is
       harmless. Read once at agent startup, like the rest of ``[cgroup]``.

A job submitted without ``--mem``, ``--mem-per-cpu``, or ``--mem-per-gpu``
(and whose partition sets no ``def_mem_per_*`` either) has no memory budget
of its own, but is not left unbounded: ``memory.max`` and ``memory.high`` are
both capped at the node's schedulable memory instead, with no
``allowed_ram_percent`` scaling — matching Slurm's ``task/cgroup`` for a job
with no ``--mem``. Swap is sized from that ceiling the same way as for an
explicit budget. Only when the node's own schedulable memory cannot be
determined either are ``memory.max``, ``memory.high``, and
``memory.swap.max`` left at the kernel default; constraining swap to zero
while memory stayed unlimited would be incoherent.

The two ``constrain_*`` memory switches interact, matching Slurm. Constraining
swap on its own does **not** leave RAM unlimited: the RAM ceiling becomes the
combined RAM+swap total, so the sum a job can reach stays bounded.

.. list-table::
   :header-rows: 1
   :widths: 18 16 22 22 22

   * - ``constrain_ram_space``
     - ``constrain_swap``
     - ``memory.max``
     - ``memory.high``
     - ``memory.swap.max``
   * - ``false``
     - ``false``
     - unset
     - unset
     - unset
   * - ``true``
     - ``false``
     - ``allowed_ram_percent``\ % of the allocation
     - the allocation
     - unset
   * - ``false``
     - ``true``
     - allocation + ``allowed_swap_percent``\ %
     - the allocation
     - ``0``
   * - ``true``
     - ``true``
     - ``allowed_ram_percent``\ % of the allocation
     - the allocation
     - ``allowed_swap_percent``\ % of the allocation

Every ceiling is floored at ``min_ram_mb``, and ``memory.high`` never exceeds
``memory.max``.

.. _device-filter-implicit-allow:

What the device filter allows without an allocation
~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

A job's allow-list is its allocated device nodes plus two fixed sets. Both are
granted to every job, including one that requested no GPUs, so they are part of the
isolation boundary and worth knowing:

- **Base pseudo-devices**, which virtually every program needs: ``/dev/null``,
  ``/dev/zero``, ``/dev/full``, ``/dev/random``, ``/dev/urandom``, ``/dev/tty``,
  ``/dev/console``, ``/dev/ptmx`` and ``/dev/pts/*``.
- **Host infrastructure** — device nodes shared by the whole node rather than handed
  out per job, so no allocation can ever grant them: ``/dev/fuse`` (used by
  Apptainer and Singularity, which run *inside* the batch job), everything under
  ``/dev/infiniband/`` (RDMA verbs, for MPI and for NCCL or RCCL over InfiniBand),
  and the MIG capability nodes under ``/dev/nvidia-caps/``. Every one is resolved by
  path when the filter is built, so a node without that hardware grants nothing extra.
  On a node that hands out RDMA devices per job, ``constrain_rdma_devices`` takes
  those devices out of this set, so each comes only with an allocation.

The vendor control nodes a GPU runtime initializes through — ``/dev/nvidiactl``,
``/dev/nvidia-uvm`` and the like — are **not** in this set. They reach a job through
its allocation's CDI device edits, the same path as the per-GPU compute nodes, so a
job with no GPU never gets them. A node configured through GRES rather than a CDI
spec does not enumerate them as devices, so name them in ``extra_device_paths`` there.

**The per-GPU compute nodes are not in that set.** ``/dev/nvidia<N>``, ``/dev/kfd``
and the ``/dev/dri`` render and card nodes reach a job only through its allocation —
that gating is the entire point of the filter. Putting one of them in
``extra_device_paths`` hands every job on the node a GPU.

When enforcement fails
~~~~~~~~~~~~~~~~~~~~~~

By default every step degrades to a warning: a controller that could not be
delegated, a rejected control-file write, a cpuset that did not apply, a device
filter that could not be attached, or a process that could not join the cgroup
all leave the job **running unconstrained**. Grep the
agent log for these to find silently-unenforced nodes:

.. code-block:: text

   failed to delegate cgroup controller
   failed to write cgroup control file
   cpuset not applied; job runs without a CPU bound
   device filter not installed; job runs without device isolation
   allocation registered without cgroup enforcement
   failed to join cgroup; job runs without resource limits

Set ``required = true`` to refuse the work instead. A batch launch fails, an
interactive allocation is refused at registration (so ``salloc`` and standalone
``srun`` error out rather than handing back an unenforceable allocation), and a
step that did not join its job's cgroup is killed and refused. Each fails rather
than running outside its limits, which is the right trade on a shared node where
the limits are the isolation boundary. It also means a host that cannot enforce
stops accepting work, so roll it out only once the agent runs as root and the
cgroup tree is confirmed writable.

.. note::

   **Memory constraints cost throughput.** ``memory.high`` makes the kernel
   reclaim against a job approaching its ceiling rather than failing the
   allocation outright. At the default ``allowed_ram_percent = 100`` that
   pressure starts at the same point the OOM kill would, so a job that overruns
   its budget slows down before it dies. Sites that would rather have headroom
   than reclaim stalls should raise ``allowed_ram_percent`` (e.g. ``125``) rather
   than turn ``constrain_ram_space`` off.

Verify what a running job actually got:

.. code-block:: bash

   cat /sys/fs/cgroup/spur/job_1234_1/cpuset.cpus       # allocated cores
   cat /sys/fs/cgroup/spur/job_1234_1/memory.max        # hard ceiling, bytes
   cat /sys/fs/cgroup/spur/job_1234_1/memory.high       # reclaim threshold
   cat /sys/fs/cgroup/spur/job_1234_1/memory.swap.max   # swap ceiling
   bpftool cgroup show /sys/fs/cgroup/spur/job_1234_1   # attached device filter

Migrating from ``cgroup.conf``
~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

The memory ceilings are computed exactly as Slurm's ``cgroup/v2`` plugin computes
them, so a site's existing percentages carry over directly.

.. list-table::
   :header-rows: 1
   :widths: 34 34 32

   * - Slurm ``cgroup.conf``
     - Spur ``[cgroup]``
     - Notes
   * - ``ConstrainCores``
     - ``constrain_cores``
     -
   * - ``ConstrainDevices``
     - ``constrain_devices``
     - Both deny by ``major:minor``. Slurm takes the allow-list from
       ``gres.conf``; Spur takes it from the device registry's injection plan,
       plus the implicit set above and ``extra_device_paths``.
   * - ``ConstrainRAMSpace``
     - ``constrain_ram_space``
     -
   * - ``AllowedRAMSpace``
     - ``allowed_ram_percent``
     - Integer only; Slurm accepts ``101.5``.
   * - ``ConstrainSwapSpace``
     - ``constrain_swap``
     -
   * - ``AllowedSwapSpace``
     - ``allowed_swap_percent``
     - Integer only. Values above 100 carry over unchanged.
   * - ``MinRAMSpace``
     - ``min_ram_mb``
     -
   * - ``OOMKillStep``
     - ``oom_kill_job``
     - Applies to the whole job, and to just the step when a step that set its
       own ``--mem`` goes over it.

Deliberate differences from Slurm:

- **Spur constrains cores, RAM, and devices by default.** Every Slurm
  ``Constrain*`` defaults to ``no``, so a job that overran ``--mem`` under a stock
  Slurm configuration will be reclaimed against, or killed, on Spur, and one that
  reached a GPU it was not allocated now gets ``EPERM``. Swap is the exception and
  stays off, matching Slurm: bounding it turns a job that completed slowly into
  one that is killed outright.
- **``allowed_ram_percent = 0`` is rejected**, where Slurm would accept it and
  floor every job at ``MinRAMSpace``. That silently caps a whole cluster at
  30 MiB per job, so Spur treats it as the typo it almost certainly is. Every
  other percentage carries over from ``cgroup.conf`` unchanged.
- **Whole-job OOM kill by default.** Slurm's default kills one process and lets
  the step keep running; set ``oom_kill_job = false`` for that behaviour.
- **No CFS quota.** Slurm never writes ``cpu.max``; neither does Spur by default.
  ``cpu_quota`` exists for sites that want one.
- **No plugin selectors.** ``CgroupPlugin``, ``TaskPlugin``, and ``ProctrackType``
  have no Spur equivalent — the mechanism is not pluggable.
- **Raising ``allowed_ram_percent`` above 100 over-commits the node** and can
  trigger a system-wide OOM, the same warning Slurm gives for ``AllowedRAMSpace``.

``[metrics]``
-------------

OpenMetrics HTTP export from ``spurctld``.

.. list-table::
   :header-rows: 1
   :widths: 22 10 18 14 36

   * - Field
     - Type
     - Default
     - Reload
     - Description
   * - ``enabled``
     - bool
     - ``true``
     - Restart
     - Start the metrics HTTP server.
   * - ``listen_addr``
     - string
     - ``"[::]:6822"``
     - Restart
     - Metrics HTTP listen address; the port is used when ``bind = "loopback"``.
   * - ``bind``
     - string
     - ``"loopback"``
     - Restart
     - ``loopback`` binds ``127.0.0.1:<port>``; ``all`` uses ``listen_addr`` as-is.
   * - ``high_cardinality``
     - bool
     - ``false``
     - Live
     - Serve the per-job/user/account metrics route. While ``false`` that route
       returns 404. High cardinality on a busy cluster; enable deliberately.

``[rest_api]``
--------------

.. list-table::
   :header-rows: 1
   :widths: 16 10 14 14 46

   * - Field
     - Type
     - Default
     - Reload
     - Description
   * - ``enabled``
     - bool
     - ``false``
     - Restart
     - Start the Slurm-compatible REST server (default port 6820). Off by
       default. REST uses the same ``[auth]`` plugin and mode as gRPC: list and
       cancel require a Bearer credential when ``mode = required``, and submit
       binds the job to that identity. Submit and cancel dispatch into the same
       controller handlers the gRPC surface uses, so they share its
       authorization, validation, leader forwarding and ``txn`` audit row.
       Enable it only where that policy is acceptable.
   * - ``allow_non_loopback``
     - bool
     - ``false``
     - Restart
     - Permit REST on a non-loopback ``controller.rest_addr`` when
       ``[auth] plugin = "spur"`` and ``mode = "required"``. Without this,
       ``spurctld`` refuses to start. Set it only behind a trusted gateway.

``[hooks]``
-----------

Prolog/epilog and job-submit scripts. Each field is an optional fully-qualified
path; unset means no hook. The prolog/epilog fields map one-to-one to Slurm's
parameters. A multi-tenant GPU node example is in ``examples/hooks/gpu-node/``.

Reload scope follows whichever process executes the hook: controller hooks are
live, node hooks need an agent restart, and ``srun`` hooks are read from the
submitting host on each invocation.

.. warning::

   Each hook is validated before it runs, or refused: it must be a
   **fully-qualified absolute path** (a relative one could resolve through
   ``$PATH``), **not group- or world-writable**, and **owned by root or by the
   account that launches it**. That launching account varies by hook: the
   compute-node agent (root) launches ``prolog``/``epilog`` and
   ``task_prolog``/``task_epilog`` — so these must be root-owned, though task
   hooks then drop to the job user inside the step cgroup; the controller launches
   ``prolog_slurmctld``, ``epilog_slurmctld``, ``job_submit``, and
   ``job_submit_lua`` as its own account (root or a service user); and
   ``srun_prolog``/``srun_epilog`` are launched by the invoking user, whose own
   scripts are accepted.

.. list-table::
   :header-rows: 1
   :widths: 22 24 32 22

   * - Spur field
     - Slurm equivalent
     - Runs on
     - Reload
   * - ``prolog``
     - ``Prolog``
     - compute node, before job launch — once per job on each allocated node, for every submission method (``sbatch``, ``salloc``, and standalone ``srun``)
     - Agent restart
   * - ``epilog``
     - ``Epilog``
     - compute node, at job termination — and when a launch fails after the ``prolog`` ran but before the job's supervisor started, before the failure is reported
     - Agent restart
   * - ``prolog_slurmctld``
     - ``PrologSlurmctld``
     - controller, at allocation
     - Live
   * - ``epilog_slurmctld``
     - ``EpilogSlurmctld``
     - controller, at termination
     - Live
   * - ``task_prolog``
     - ``TaskProlog``
     - compute node, before each step — as the job user in the step cgroup; supports ``export``/``unset``/``print``
     - Agent restart
   * - ``task_epilog``
     - ``TaskEpilog``
     - compute node, after each step — as the job user in the step cgroup
     - Agent restart
   * - ``srun_prolog``
     - ``SrunProlog``
     - srun node, before step dispatch
     - Client
   * - ``srun_epilog``
     - ``SrunEpilog``
     - srun node, after step completion
     - Client
   * - ``job_submit``
     - ``JobSubmitPlugin``
     - controller, at submit
     - Live
   * - ``job_submit_lua``
     - ``job_submit.lua``
     - controller, at submit
     - Live

.. note::

   ``reconfigure`` validates ``job_submit`` and ``job_submit_lua`` on the leader
   before saving anything, so a broken submit hook is rejected rather than applied:
   the previous configuration stays in place and the command reports an error.
   Other controllers do not get that check; install the script on each of them
   first (see :ref:`live settings in an HA cluster <reconfigure-ha>`).

.. _prolog-failure:

Prolog failure
~~~~~~~~~~~~~~

When the compute-node ``prolog`` exits non-zero, the node is drained with a
reason naming the prolog script and its exit status (the ``stderr`` of the
prolog goes to the node agent's log), and the job does not start there. What happens
to the job depends on ``[controller] hold_on_prolog_fail`` and the kind of job;
``--requeue`` does not change it:

- **Batch job, default.** The job stays pending at priority 0, held with the
  reason ``launch failed requeued held: <dispatch detail>``; the prefix is
  Slurm's reason for this hold. Nothing releases it automatically: a prolog
  sees the job's own context, so a failure caused by the job would recur on
  every node it tried and drain each one. ``scontrol release <jobid>`` puts it
  back in the queue.
- **Batch job when** ``hold_on_prolog_fail = false``. The job goes back to
  pending and is retried on another eligible node after an exponential backoff
  capped at ``max_launch_backoff_secs``. Each retry counts against
  ``max_batch_requeue``. A job that runs out is held with ``JobHoldMaxRequeue``.
- **Interactive** ``salloc`` **or standalone** ``srun``, **with the hold on**.
  The job is cancelled, since its client would otherwise wait on a hold
  forever. With the hold off it is retried like a batch job.

Turn the hold off when prolog failures are node-local, for example a prolog
that refuses a node with leftover GPU processes. Keep it on when a failure
would recur on every node, such as a check on the job's user or requested
resources, or a shared file every node's prolog sources.

When ``prolog_slurmctld`` exits non-zero, the job has not reached any node yet,
so no node is drained and ``hold_on_prolog_fail`` does not apply. An
interactive ``salloc`` or standalone ``srun`` is cancelled, as in Slurm, where
only batch jobs are requeued. Any other job stays pending to be tried again.

.. _epilog-timeout:

Epilog timeout
~~~~~~~~~~~~~~

.. list-table::
   :header-rows: 1
   :widths: 20 16 10 10 14 30

   * - Field
     - Slurm equivalent
     - Type
     - Default
     - Reload
     - Description
   * - ``epilog_timeout_secs``
     - ``PrologEpilogTimeout``
     - integer
     - ``120``
     - Agent restart (new jobs)
     - Seconds the compute-node ``epilog`` may run, from 1 to 86400. At the
       limit its whole process group gets ``SIGTERM``, and whatever remains of
       the group 5 seconds later gets ``SIGKILL``. A timed-out epilog counts
       as a failed one. A running job keeps the value captured at launch.

Slurm leaves ``PrologEpilogTimeout`` unset, so its epilog may run forever.
Spur bounds it because a job's node stays held until its epilog ends. The
epilog is finished when the script's own process exits. Anything it leaves
running in the background does not hold the node, and its ``stderr`` is logged
for one more second.

A cancelled or finished job's node is not released while its teardown is
still running, with one exception after a ``spurd`` restart: a supervisor the
restarted agent re-adopts has its job reported complete once the workload
exits, possibly before its epilog runs. That node can be released mid-epilog,
and an epilog failure may not drain it.

The node agent normally force-reclaims a job's supervisor 30 seconds after a
cancel. A supervisor waiting for its cgroup to empty, or running the node
epilog, holds a lease that defers that reclaim:

- The cleanup lease lasts what remains of ``[cgroup] cleanup_timeout_secs``,
  plus 30 seconds for rootfs and spool removal.
- The epilog lease lasts ``epilog_timeout_secs`` plus 11 seconds for the kill
  sequence and output drain, plus 30 seconds for the SPANK exit hooks and the
  completion report. A node with SPANK plugins but no epilog script gets the
  30 seconds alone.

When a supervisor drops a lease the reclaim was waiting on, the agent gives it
another 30 seconds to report before reclaiming it. However long a supervisor's
leases claim, the agent stops deferring after a full cleanup timeout plus the
longest allowed epilog.

The node is drained when its teardown does not confirm it is ready for
another job. The drain reason is one of:

``epilog script failed``
   The epilog exited non-zero or hit ``epilog_timeout_secs``. The ``spurd`` log
   says which.

``job teardown did not complete before its supervisor was lost``
   The supervisor that runs the node epilog (the batch or allocation step's)
   recorded the job's exit, then was lost (crashed, or force-reclaimed) before
   recording the epilog result. This covers every stage of teardown, including
   ``task_epilog``, the cgroup wait, and the epilog itself. If the epilog was
   running, its orphaned process group is killed first. The node also drains
   with this reason when the agent cannot read or update the lost
   supervisor's teardown record; the ``spurd`` log has the error.

The agent recognizes the process group of an orphaned epilog by the random
``SPUR_HOOK_GROUP_TOKEN`` each epilog run receives in its environment. A
group none of whose processes still carry it is left running, since the agent
cannot tell it from an unrelated group that reused the ID.

``task_epilog`` has no timeout, as in Slurm. If a batch step's
``task_epilog`` is still running when its supervisor is force-reclaimed after a
cancel, the node is drained with the second reason.

.. note::

   Keep ``[scheduler] complete_wait_secs`` above the floor described for it in
   the ``[scheduler]`` table (the default floor is 226, under 300).
   Otherwise the controller force-finishes the job and drains the node before
   a slow but healthy epilog has finished. The controller's warning checks its
   own ``epilog_timeout_secs``, so set it to the largest any node uses.

.. warning::

   Upgrading from a release without this setting bounds every node epilog at
   120 seconds. Before upgrading, raise ``epilog_timeout_secs`` on nodes
   whose epilog can take longer, and ``complete_wait_secs`` with it.

``[notifications]``
-------------------

Job-event notification transports.

**Reload: Live** for every field below.

.. list-table::
   :header-rows: 1
   :widths: 22 12 16 50

   * - Field
     - Type
     - Default
     - Description
   * - ``webhook_url``
     - string
     - none
     - URL to POST job-event notifications to.
   * - ``smtp_command``
     - string
     - none
     - SMTP command for mail, e.g. ``"/usr/sbin/sendmail -t"``.
   * - ``from_address``
     - string
     - none
     - From address, e.g. ``"spur@cluster.local"``.

``[power]``
-----------

Idle-node suspend and resume.

.. list-table::
   :header-rows: 1
   :widths: 26 10 14 14 36

   * - Field
     - Type
     - Default
     - Reload
     - Description
   * - ``suspend_timeout_secs``
     - integer
     - none
     - Restart
     - Idle seconds before a node is suspended. Unset disables power management
       entirely. Read once when the power-management loop starts, so
       ``reconfigure`` can neither enable, disable, nor retime it.
   * - ``suspend_command``
     - string
     - none
     - Live
     - Suspend command; ``{node}`` is replaced with the node name, e.g.
       ``"systemctl suspend"``.
   * - ``resume_command``
     - string
     - none
     - Live
     - Resume command; ``{node}`` is replaced, e.g. ``"ipmitool chassis power on"``.

.. note::

   Because ``suspend_timeout_secs`` is restart-only, turning power management on
   for the first time requires a controller restart. Once running, the suspend and
   resume commands can be changed live.

Kubernetes modes
----------------

Spur has two distinct, mutually exclusive Kubernetes modes. ``[kubernetes]`` lets
Spur run **inside** an existing cluster and accept ``SpurJob`` CRDs; ``[cluster]``
lets Spur **own** and provision a k0s cluster.

``[kubernetes]``
~~~~~~~~~~~~~~~~

.. warning::

   **Reload: Not implemented** for every field in this section. The
   ``spur-k8s-operator`` binary does not read ``spur.conf`` at all; it takes its
   node selector from the ``--node-selector`` flag, its namespace from the
   ``POD_NAMESPACE`` environment variable, and its credentials from the ambient
   kubeconfig or in-cluster service account. Configure the operator through its
   deployment manifest, not here.

.. list-table::
   :header-rows: 1
   :widths: 26 12 30 32

   * - Field
     - Type
     - Default
     - Description
   * - ``enabled``
     - bool
     - ``false``
     - Enable K8s integration (accept ``SpurJob`` CRDs).
   * - ``kubeconfig``
     - string
     - none
     - Path to a kubeconfig; empty uses in-cluster config.
   * - ``namespace``
     - string
     - ``"spur"``
     - Namespace for ``SpurJob`` CRDs and Pods.
   * - ``node_label_selector``
     - string
     - ``"spur.amd.com/managed=true"``
     - Label selector for nodes in the Spur pool.

``[cluster]``
~~~~~~~~~~~~~

Spur-managed k0s cluster. When disabled (the default), ``spurd`` never touches
systemd or k0s.

This section is split across both daemons: the controller reads the network and
control-plane fields at startup, while ``spurd`` reads the on-node fields at its
own startup. Only ``allow_admin_kubeconfig`` is reloadable.

.. list-table::
   :header-rows: 1
   :widths: 26 10 20 16 28

   * - Field
     - Type
     - Default
     - Reload
     - Description
   * - ``enabled``
     - bool
     - ``false``
     - Restart
     - Enable the Spur-managed k0s cluster. Requires restarting the controller
       **and** every agent. A controller started with it off refuses
       ``spur k8s up`` and ``add-nodes``, and ``down`` while any node holds a
       k0s role. It also gates clusters run as jobs (``sbatch --k8s``); see
       :ref:`k8s-job-admin`.
   * - ``distro``
     - string
     - ``"k0s"``
     - Not implemented
     - Intended to select a Kubernetes distribution. Validated as ``"k0s"`` on
       load but otherwise unused; k0s is always the distribution.
   * - ``pod_cidr``
     - string
     - ``"10.42.0.0/16"``
     - Restart
     - Pod network CIDR passed to k0s for either CNI. Prefix must be ``<= /24``
       (per-node /24 carving).
   * - ``service_cidr``
     - string
     - ``"10.43.0.0/16"``
     - Restart
     - Service network CIDR passed to k0s for either CNI.
   * - ``cni``
     - string
     - ``"kuberouter"``
     - Restart
     - CNI mode: ``"kuberouter"`` (k0s default interface selection) or ``"calico"``
       (``bird`` native routing over the mesh when WireGuard is enabled, otherwise
       ``vxlan``; pins kubelet ``--node-ip`` to the advertised address).
   * - ``cni_mtu``
     - integer
     - ``1450``
     - Restart
     - Calico MTU, leaving headroom for WireGuard overhead. Ignored by ``kuberouter``.
   * - ``control_plane_node``
     - string
     - none
     - Restart
     - Hostname running the k0s control plane; empty picks one from inventory.
   * - ``control_plane_replicas``
     - integer
     - ``1``
     - Restart
     - Number of control-plane members to provision.
   * - ``k8s_provisioning_timeout_secs``
     - integer
     - ``600``
     - Restart
     - How long a node may stay in provisioning before it is marked Degraded.
       For a cluster job, also how long the job waits for every node to join
       before it ends ``FAILED``. Capped at ``21480`` (6 hours minus the agent
       start-gate slack); a larger value is clamped, with a warning at startup,
       so the controller timeout always fires before the agent gives up.
   * - ``k8s_drift_correction``
     - bool
     - ``true``
     - Live
     - Stop a spurd-installed k0s worker left running on a node outside a scoped
       cluster with no role. ``false`` keeps drift report-only. See
       :ref:`k0s-membership-drift`.

       .. warning::

          On by default, including for an existing cluster on upgrade. Once the
          controller and agents are upgraded, the controller stops and disables
          spurd-written k0s **worker** units on nodes outside a scoped cluster
          with no role (no ``k0s reset``), within two checks of each. Set it to
          ``false`` before upgrading to keep drift report-only.
   * - ``allow_admin_kubeconfig``
     - bool
     - ``false``
     - Live
     - Allow the controller to hand out a cluster-admin kubeconfig. Without
       verified identities it also lets the owner of a cluster job fetch that
       job's kubeconfig. Reloadable, so it can be turned off without a restart.
   * - ``k0s_version``
     - string
     - pinned
     - Agent restart
     - k0s release the agent installs.
   * - ``k0s_binary``
     - string
     - built-in path
     - Agent restart
     - Path to the ``k0s`` binary on the node.
   * - ``storage_provisioner``
     - string
     - ``"local-path"``
     - Agent restart
     - ``"local-path"`` ships a default node-local StorageClass; ``"none"`` disables
       it. Other values are rejected.
   * - ``local_path_dir``
     - string
     - ``/var/lib/local-path-provisioner``
     - Agent restart
     - On-node directory for local-path PVs. Must be absolute and free of quotes,
       backslashes, whitespace, and control characters.

See :doc:`/deployment/managed-kubernetes` for provisioning a Spur-owned cluster
and for running a cluster as a job.

``[federation]``, ``[topology]``, ``[burst_buffer]``
----------------------------------------------------

``[federation]``
   **Reload: Live.** Peer clusters for cross-cluster job routing. Each
   ``[[federation.clusters]]`` entry has ``name`` (string) and ``address``
   (string, e.g. ``"http://peer-ctrl:6817"``). Defaults to no peers.

``[topology]``
   **Reload: Live** on the controller; agents read the ``external.block_file``
   path at startup and re-read the file's contents during inventory refresh. Optional block/tree configuration for locality-aware scheduling.
   ``plugin`` (string, default ``"none"``) selects the model: ``"tree"`` for a
   switch hierarchy, ``"block"`` for flat groups, or ``"none"`` to disable.
   In tree mode, each ``[[topology.switches]]`` entry has ``name`` (string),
   ``nodes`` (hostlist pattern for a leaf switch), and ``switches`` (comma-separated
   child switch names for an aggregation switch). The hierarchy cannot contain a
   cycle, including a switch that lists itself: ``spurctld`` refuses to start
   with one, and ``reconfigure`` rejects it and keeps the running configuration.
   Automatic native discovery or the optional block file supplies whole-node
   leaves in block mode, and in tree mode when no explicit switches are configured. Membership is refreshed each
   scheduling cycle. In block mode without a membership source, ``block_size``
   (integer, default ``18``) sets the number of nodes per block. It is not used to
   infer vPods. ``[topology.external] block_file`` (absolute path, default unset)
   adds whole-node ``BlockName=... Nodes=...`` groups for nodes without native
   fabric observations; native discovery takes precedence. Defaults to no
   topology. Jobs require single-block placement with
   ``--constraint='same(gpu.fabric_domain_id)'``; see :doc:`fabric-observation`.
   ``file`` (absolute path, default unset) loads a Slurm ``topology.yaml`` or
   ``topology.conf`` with named topologies instead; it cannot be combined with
   ``plugin``, ``switches`` or ``block_size``, and agents never read it. Its
   tree and block topologies are enforced. ``topology_param`` (list of strings,
   default empty) accepts ``"TopoOptional"``, which enforces trees (not blocks)
   only for jobs that request ``--switches``. See :doc:`topology`.

``[burst_buffer]``
   **Reload: Live.** Burst-buffer capacity. ``total_gb`` (integer, default ``0``)
   sets total capacity
   in GiB; jobs reserve via ``--bb capacity=NNN``. ``0`` disables burst buffers, and
   requesting jobs stay pending with ``BurstBufferResources``.

Validation
----------

The controller validates ``spur.conf`` on load and refuses to start on error:

- ``cluster_name`` must be non-empty.
- ``controller.max_batch_requeue`` must be ``>= 1``.
- ``controller.max_stale_node_fraction`` must be greater than ``0`` and at most ``1``.
- With ``[topology] plugin = "tree"``, ``[[topology.switches]]`` must not form a cycle.
- ``[topology] file`` must be an absolute path to a valid topology file, and
  cannot be combined with ``plugin``, ``switches`` or ``block_size``.
- When ``[cluster]`` is enabled:

  - ``distro`` must be ``"k0s"``.
  - ``network.wg_cidr``, ``cluster.pod_cidr``, and ``cluster.service_cidr`` must be
    valid IPv4 CIDRs, and ``pod_cidr`` must be ``<= /24``.
  - The three CIDRs must not overlap.
  - ``storage_provisioner`` must be ``local-path`` or ``none``.
  - ``local_path_dir`` must be absolute and clean when the local-path provisioner is
    used.

Environment overrides
---------------------

.. note::

   Config-file fields are **not** overridable by environment variables.
   ``SPUR_CONTROLLER_ADDR`` is a CLI-level override that sets the controller address
   for client commands (``sacctmgr``, ``scontrol``, ``spur token``) and the C FFI
   library; it does not affect any ``spur.conf`` field.

See Also
--------

- :doc:`accounting`
- :doc:`/deployment/ansible`
- :doc:`/deployment/native-host`
