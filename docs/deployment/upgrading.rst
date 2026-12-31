Upgrading Spur
==============

This page covers upgrading Spur binaries, whether on a single host or across a whole
cluster. It describes the ``spur self-update`` self-updater, re-running ``install.sh``,
and the Ansible playbooks that upgrade a running cluster with or without an outage.

.. note::

   There are two upgrade scopes: **upgrading the binaries on a single host** and
   **upgrading a whole cluster**. There is **no in-process hot-swap** that preserves
   running jobs inside a single daemon process. ``spur self-update`` only swaps the
   binaries on disk — it does **not** restart the daemons. The drain-aware, jobs-preserving
   cluster path is the Ansible ``rolling_upgrade.yml`` playbook (see below).

Jobs on Kubernetes operator nodes
---------------------------------

Nodes managed by the Kubernetes operator launch only SpurJobs. The scheduler
already kept batch jobs off them (:ref:`upgrading-k8s-batch-jobs`) and now does
the same for ``salloc`` and ``srun``. Such a job was placed there and refused at
launch until it was held with ``JobHoldMaxRequeue``. It now runs on native nodes,
or waits with a reason that says so when there are too few. A ``--nodelist`` that
leaves it too few native nodes is refused at submit. A job that is held already
stays held until you release it.

The same goes for a gRPC client that submits a command without a script. If it
sends no credential, it has to set ``JobSpec.origin`` to ``JOB_ORIGIN_CLIENT``:
the controller cannot tell its job from a SpurJob otherwise.

SpurJobs still run there, also those that were waiting during the upgrade and
those of an operator that is not upgraded yet.

``[health]`` checks no longer go to these nodes. They never ran there, but each
such node took a place under ``max_unavailable``, and one that stayed busy for
``max_wait_secs`` was drained. A node drained for that reason goes back in
service. A check that is still waiting there no longer takes a place; remove it
from the queue with ``scancel`` (its name is ``_spur-health.<number>.<node>``). A
percentage in ``max_unavailable`` now counts native nodes only.

Nodes of a Kubernetes cluster job
---------------------------------

The scheduler now places a cluster job (``sbatch --k8s``) only on nodes whose
``spurd`` supports cluster jobs and runs as root. It used to pick any node, and a
job that got another one went back to the queue, often for the same node. Users no
longer have to exclude the other nodes.

The reason of a job that waits because of this has changed. It used to name the
nodes at fault. It now says what a node needs, and ``scontrol show node`` lists
``k8s-job-cluster`` under ``Capabilities=`` for the nodes that have it.

Time limits of sbatch
---------------------

``sbatch`` now rounds ``--time`` up to a whole minute, as Slurm, ``srun`` and
``salloc`` do. ``--time=0:30`` used to give a job 30 seconds and now gives it a
minute, so a job that counts on a shorter limit to end it runs longer.

``--time-min`` used to be ignored and is now checked. A script that asks for a
minimum longer than its ``--time``, or for one that cannot be read, is refused.

Input environment variables of sbatch, salloc and srun
------------------------------------------------------

The commands now read more of the variables that Slurm documents. One that a
login script or a CI job already exports used to do nothing. It now applies to
every submission that does not set the option on the command line, also from
inside a job, and beats the same option on a ``#SBATCH`` line:

- ``sbatch``: ``SBATCH_ARRAY_INX``, ``SBATCH_CONTAINER``, ``SBATCH_EXCLUSIVE``,
  ``SBATCH_GPUS``, ``SBATCH_GPUS_PER_NODE``, ``SBATCH_GPUS_PER_TASK``,
  ``SBATCH_MEM_PER_NODE``, ``SBATCH_NO_REQUEUE``, ``SBATCH_OPEN_MODE``,
  ``SBATCH_REQUEUE``, ``SBATCH_SPREAD_JOB`` and ``SBATCH_WAIT``. Also
  ``SPUR_CONTAINER``, ``SPUR_EXCLUSIVE``, ``SPUR_GPUS``, ``SPUR_GPUS_PER_NODE``
  and ``SPUR_GPUS_PER_TASK``, which ``srun`` or ``salloc`` already read.
- ``salloc``: ``SALLOC_MEM_PER_CPU`` and ``SPUR_MEM_PER_CPU``, for its new
  ``--mem-per-cpu``.
- ``srun``: ``SLURM_EXCLUSIVE``, ``SLURM_NTASKS_PER_NODE`` and ``SLURM_OVERLAP``,
  and the same names with ``SPUR_``.

:ref:`submit-input-variables` lists every variable and the option it sets. Unset
the ones that should not apply, and look out for these:

- ``SPUR_CONTAINER``: the batch script itself now runs in that image, not only
  its ``srun`` steps, and the image may have no ``srun``. Export
  ``SRUN_CONTAINER`` instead to keep it to the steps.
- ``SBATCH_CONTAINER``: Spur expects an image, not an OCI bundle as Slurm does.
- Two variables that ask for GPUs, such as ``SBATCH_GPUS`` and
  ``SBATCH_GPUS_PER_NODE``, or two that ask for memory: a job that does not ask
  itself is refused, because Spur takes one request.
- ``SBATCH_ARRAY_INX``, ``SBATCH_REQUEUE`` and the container variables:
  ``sbatch --k8s`` is refused with them, as with their options.

Container images of srun
------------------------

``srun --container-image`` now finds an imported image in the
``$SPUR_IMAGE_DIR`` of the shell where you run it, as ``sbatch`` does. Unless the
nodes had the same setting, such an image used to work for ``sbatch`` only. If a
node has a file of its own for the same name, the step now gets yours, provided
the node can read it.

SpurJob CPU and GPU requests
----------------------------

A ``SpurJob`` that leaves out ``cpusPerTask`` is now sized like ``srun`` without
``-c``: ``def_cpu_per_gpu`` applies to a GPU job, and any other job gets one CPU
per task. The old CRD filled in ``1``, which counts as an explicit request and
turned that default off. Reapply the CRD with the operator
(``kubectl apply -f examples/k8s/spurjob-crd.yaml``); until then the API server
keeps filling in ``1``. Objects already stored keep their value.

The Pod requests the CPUs its job gets. A job for every GPU of a node can now ask
for all of the node's CPUs, and the kubelet rejects a Pod that does not fit beside
the others on the node. Leave room for those in ``def_cpu_per_gpu``, or set
``cpusPerTask`` on such jobs.

``gpus.count`` now reaches the controller as a per-node GPU request
(``gpus_per_node``) instead of a ``gpu`` entry in ``gres``, as it does for
``sbatch --gpus-per-node``. A ``job_submit`` hook that reads a SpurJob's GPUs
from ``gres`` must read ``gpus_per_node``. It cannot change them there: a hook
that adds a ``gpu`` entry to ``gres`` makes the submission fail, and one that
clears ``gres`` leaves the GPUs in place, so a hook that must limit them has to
reject the job.

C FFI library
-------------

Calls through ``libspur_compat.so`` now carry the credential the CLI would use,
so the library works under ``[auth] mode = "required"``. They also name the user
running the program, which counts where no credential is needed. They used to be
anonymous. What changes for programs:

- Jobs submitted through the library belong to that user and run as that user.
  They used to be submitted as uid 0, which agents refuse by default.
- ``slurm_kill_job`` cancels only what that user may cancel. Without a credential
  it used to cancel any job.
- With a credential, ``slurm_load_jobs`` returns only what that user may see.
- A call that cannot authenticate returns ``-1``: the token is invalid or
  expired, or ``plugin = "spur"`` is set and ``spurauthd`` is not running on the
  host.

A program that does not set ``SLURM_CONTROLLER_ADDR`` now reaches the controller
the CLI would (``SPUR_CONTROLLER_ADDR``, then ``[controller] hosts`` in
``spur.conf``) instead of always ``localhost``. If none of these is set, it still
tries ``localhost``, but without the credential, because any user of the host may
be listening there. On a single-node cluster that requires authentication, set
``hosts = ["localhost"]``.

The descriptor's ``priority`` is sent instead of dropped. ``NO_VAL`` and
``INFINITE`` mean "not set" in every numeric field, so a job whose ``time_limit``
is ``INFINITE`` now gets the partition's default. It used to ask for about 8,000
years, which in practice was no limit.

A call that has no answer after 60 seconds returns ``-1``. ``slurm_get_errno``
now tells why the last call that failed on the same thread did; it used to return
``0`` after every failure. The codes are the library's own, not those of Slurm:

- ``-8``: there was no definite answer, for example because the controller could
  not be reached or the 60 seconds ran out. A submission may still have been
  accepted, so look for the job before submitting it again.
- ``-10``: the user could not be authenticated, or may not do this.
- ``-1``: the request was refused, or never sent.

``slurm_init_job_desc_msg`` now marks an unset ``num_tasks`` with Slurm's own
``NO_VAL`` (``0xfffffffe``); it used to write ``0xffffffff``. A submission treats
both as not set, so only a program that compares the field with its own copy of
the old value has to change.

Client configuration and tokens
-------------------------------

On a cluster that sets ``[auth] jwt_key_file``, commands run by ordinary users
ignored ``spur.conf``: loading it opened the key, which only the controller's
account can read. They now load it without the key, so the client settings in it
apply to them, such as ``[controller] hosts`` and the ``srun`` hooks. An
unreadable ``spur.conf`` is still ignored.

A token that contains a line break or another control character now makes a
command fail. It used to be dropped, and the command ran without a credential.

Read-only containers over gRPC
------------------------------

``SubmitJob``, ``CreateJobStep`` and ``RunStep`` now refuse a request that asks
for a read-only container (``container_readonly``, or ``readonly`` in a step's
container), as the CLI refuses ``--container-readonly``. Spur does not support
one, and such a job used to run with a writable root filesystem without saying
so.

``scontrol reconfigure`` applies on every controller
----------------------------------------------------

``scontrol reconfigure`` now saves the live settings of ``spur.conf`` in the Raft
log, and every controller applies them, so a leader change no longer reverts
them. What changes for operators:

- Finish upgrading every controller before the first ``reconfigure``. An older
  controller cannot read the new log entry and stops applying the log until it
  is upgraded. With a majority of older controllers the entry could not commit
  and every later write would wait behind it, so an upgraded leader refuses the
  first ``reconfigure`` unless it and the controllers that confirm they can read
  the entry make a majority. The error starts with ``reconfigure refused: too few
  controllers can read saved live settings``; run it again once the upgrade is
  done.
- If ``reconfigure`` reports ``partitions were applied``, the partition changes
  are in force but the live settings were not saved, or the save timed out and
  may still complete. Run it again.
- ``cluster_name`` is a Restart field: ``reconfigure`` no longer changes it.
- Once a ``reconfigure`` has run, a restarted controller applies the saved
  settings rather than a newer edit of its file. Editing a Live field and
  restarting is no longer enough; run ``scontrol reconfigure``. This includes
  ``deploy.yml`` with ``spur_overwrite_conf=true``: follow it with
  ``reconfigure``.
- ``reconfigure`` no longer loads Restart fields at all. A few of them used to
  take partial effect on the leader (``auth.mode``,
  ``controller.heartbeat_timeout_secs``); they now change only on restart.
- ``scheduler.interval_secs`` and ``scheduler.max_jobs_per_cycle`` are now Live
  fields: ``reconfigure`` applies them without a restart, on every controller. An
  edit to either that was waiting for a restart takes effect at the next
  ``reconfigure``, and a restart alone no longer applies it. The requeue hold and
  the launch backoff follow ``interval_secs`` at once.
- The ``[auth]`` role lists (``cluster_admins``, ``admin_groups``,
  ``operator_groups``, ``allow_uid_zero_administrator``) are Live fields: a
  ``reconfigure`` grants or revokes them on every controller.
- Do not downgrade a controller after a ``reconfigure`` has run on the new
  release: the older binary cannot read the saved-settings entry in its log.

See :ref:`the configuration reference <reconfigure-ha>`.

Preemption search limits
------------------------

The search for jobs to preempt or reclaim is now bounded for each pending job. Before,
all pending jobs shared one amount per pass, so jobs at the front of the queue could use
it up on every pass and a preemptor behind them never evicted. On a busy cluster, expect
preemptions that did not happen before. Clusters of more than 4096 nodes, where nothing
was preempted, are now supported.

The limits are now settings in ``[scheduler]``: ``preempt_search_per_job_effort``,
``preempt_search_per_pass_ms``, ``preempt_max_victims_per_job`` and
``preempt_max_hosts_per_job``. The defaults suit most
clusters. A pass may now spend longer on the search. After ``preempt_search_per_pass_ms``,
2 seconds by default, it starts no further search, but it finishes the one in progress
and always runs two searches each for reclaim and for QOS preemption. On a large
cluster where jobs that may be evicted run on several nodes, one search can take
seconds: about 4 seconds was measured with 1000 nodes and about 19 with 4000. A pass
can then take tens of seconds. Lower ``preempt_search_per_pass_ms`` if passes become
too long. If a single search takes too long, lower ``preempt_search_per_job_effort``.
Jobs that need more effort then evict nothing.

Update log alerts that match the old warnings:

- ``preemption request deferred`` and ``preemption selection deferred`` are now
  ``preemption search deferred``.
- ``reclaim selection deferred`` is now ``reclaim search deferred``.
- ``preemption pass stopped`` and ``reclaim pass stopped`` are new.
- ``preemption snapshot deferred`` and ``reclaim snapshot deferred`` no longer say
  ``input limit, work limit, or``. The text after the colon is now
  ``inconsistent allocation records``.

See :ref:`search limits <preempt-search-limits>`.

AI NIC physical functions with virtual functions
------------------------------------------------

``spurd`` no longer schedules an AI NIC physical function whose virtual
functions are enabled (``sriov_numvfs`` above 0), as the AMD network device
plugin does (:doc:`/admin-guide/ai-nics`). After ``spurd`` is upgraded,
``Gres=`` in ``scontrol show node`` stops listing ``nic`` on a node where every
physical function has virtual functions, and jobs that request ``--gres=nic``
no longer start there; request ``--gres=vnic`` instead. Jobs already queued
with ``--gres=nic`` for such a node stay pending with ``Reason=Resources``. To
keep scheduling the physical functions, list every one of them in an on-disk
CDI spec of kind ``amd.com/nic``.

Before upgrading, remove from ``spur.conf`` on such nodes any count-only
``nic`` entry, and any ``[[devices.gres]]`` entry (including a range) that
names the ``uverbs`` node of a physical function with virtual functions
enabled. Otherwise the upgraded ``spurd`` uses them to offer ``nic`` again,
without a real NIC behind a count-only entry and without the NIC environment
behind a file-backed one; neither is supported with discovery on.

Drain such nodes before upgrading ``spurd``. A job that holds a physical
function with virtual functions enabled keeps it across the upgrade, but it
cannot start new ``srun`` steps on it, because the upgraded ``spurd`` no longer
discovers that function.

**Rollback.** An older ``spurd`` schedules the physical function and its virtual
functions again, so one job can hold the card while another holds one of its
virtual functions.

``scontrol show topology`` output
---------------------------------

``scontrol show topology`` now prints the network topology in Slurm's format
(``SwitchName=`` and ``BlockName=`` records), so tools written for Slurm can
parse it. It used to print the GPU fabric membership view, which is still
available from ``scontrol topology show`` and ``spur control topology show``;
update scripts that read the old output to use those commands. The new output
needs an upgraded controller.

Job switch requests
-------------------

``--switches`` is stored with the job in the Raft log. Upgrade every controller
before using it: an older controller that becomes leader ignores the request
and places the job without it. Clients built before this release reject the
option.

Partition topologies
--------------------

``[[partitions]] topology`` and ``scontrol update PartitionName=... Topology=``
store the selection with the partition in the Raft log. Upgrade every
controller before using them: an older follower ignores the field, so if it
becomes leader the partition falls back to the cluster default until the next
``scontrol reconfigure`` on an upgraded leader reapplies the configured value.
A runtime selection made with ``scontrol update`` has to be set again.

Preemption accounting compatibility
-----------------------------------

The preemption-outcome feature adds a ``preemption_usage`` column to accounting
job history and PostgreSQL checkpoint, aggregate, and cause tables.
The accounting service creates these automatically; its database role needs the
same schema-update permissions as for other migrations. Back up the database
and controller state before upgrading. Counting starts with the upgrade:
earlier preemptions are not counted.

Upgrade every controller before relying on preemption totals. Older controllers
can read the new log and snapshot entries but do not update the counts or hold
finished jobs for export. While an older controller leads, it can evict a
finished job whose latest counts were never exported; those counts are lost
from the ``sreport preemptions`` totals for good, and any of its observations
still open there are closed as ``ended_other`` / ``unknown``.

**Rollback.** An older controller drops the preemption counts from its next
snapshot: live totals, open observations, and per-job counts reset, and finished
jobs held for export can be evicted before their counts reach PostgreSQL. The
PostgreSQL tables and rollups already written stay in place and are ignored by
the older controller; upgrading again resumes counting from zero in Raft while
keeping the existing rollups. A job that lives across the rollback and the
re-upgrade restarts its counts from zero, and its new counts reach the rollups
only once they exceed what was already exported for it.

Rollups survive job-history cleanup and fairshare resets. Accounting outages
keep affected finished jobs in the controller, up to 24 hours past
``terminal_job_retention_secs``, which can increase controller memory and
snapshot size. See :ref:`preemption-outcome-export`.

Account QOS allow-list compatibility
------------------------------------

Account QOS allow-lists (``sacctmgr add/modify account ... qos=``) add an
``allowed_qos`` column to the ``accounts`` table, created automatically at
startup. Upgrade every controller before setting one. An older controller
ignores the field: ``sacctmgr`` reports the account as added or modified, but no
list is stored.

**Rollback.** An older controller leaves the column in place but does not read
it. Users who have no ``qos=`` of their own stop inheriting the account's list
and may again use any QOS. Lists set directly on users are unaffected.

Kubernetes cluster jobs
-----------------------

A cluster job (``sbatch --k8s``) writes log entries that an older controller
cannot read. Upgrade every controller before the first cluster job is
submitted. A controller that is not upgraded stops applying the log when it
reaches one of these entries and does not recover until it is upgraded. Every
node of a cluster job must also run a ``spurd`` that supports cluster jobs; see
:doc:`managed-kubernetes`.

A cluster that was already running when ``spurd`` was upgraded to the version
with resource limits is not confined to its job's allocation, and stays that way
until its job ends. Cancel the job and submit it again to get the limits; see
:ref:`Resource limits <managed-kubernetes-resource-limits>`.

A multi-node cluster job whose explicit ``--mem`` gives each node a limit of
1280 MiB or less is now refused at submit, because a control-plane node needs
more. Such a job that was already pending at the upgrade fails when it starts,
with the minimum in its reason. A cluster that was already running with less
keeps running, but if its control plane on a node is stopped when ``spurd`` is
upgraded, that node refuses to start it again until the job ends.

Account default QOS compatibility
---------------------------------

Account default QOS (``sacctmgr add/modify account ... defaultqos=``) adds a
``default_qos`` column to the ``accounts`` table, created automatically at
startup. Upgrade every controller before setting one. An older controller
ignores the field: ``sacctmgr`` reports the account as added or modified, but no
default is stored.

**Rollback.** An older controller leaves the column in place but does not read
it. Jobs without ``--qos`` whose user has no default of their own fall through
to the cluster ``accounting.default_qos`` again.

Single-Host: ``spur self-update``
---------------------------------

``spur self-update`` downloads the latest release and replaces the ``spur``, ``spurctld``,
``spurd``, ``spurstepd``, and ``spurauthd`` binaries on the current host. It is a
single-host convenience: it does not restart daemons and gives no drain or quorum
protection, so it is not a substitute for the cluster playbooks below.

Check whether an update is available:

.. code-block:: bash

   spur version --check

.. code-block:: text

   update available: 0.14.0 → v0.15.0
   Run `spur self-update` to install.

Install the update:

.. code-block:: bash

   spur self-update

``spur update`` is an alias for ``spur self-update``. Add ``--nightly`` to pull from the
nightly channel instead of the latest stable release:

.. code-block:: bash

   spur self-update --nightly

Both aliases accept ``--help`` (or ``-h``) without checking for updates or changing
files. Unknown options and positional arguments are rejected before an update
starts. ``spur update`` always means a binary upgrade; use ``spur control update``
to change a job or node.

The updater downloads the release tarball, verifies it against its published SHA256
checksum, then replaces each binary atomically: the current binary is renamed to
``<name>.spur-old`` as a backup, the new binary is copied into place, and the backups are
deleted on success. If any copy fails, the ``.spur-old`` backup is restored. The install
directory is auto-detected as wherever the running ``spur`` binary already lives.

After a successful update the CLI prints:

.. code-block:: text

   Updated spur to v0.15.0
   Note: Restart running daemons (spurctld, spurd, spurauthd) to use the new version.

.. warning::

   ``spur self-update`` never restarts daemons. Running ``spurctld`` and ``spurd``
   processes keep executing the old binary until you restart them yourself:

   .. code-block:: bash

      sudo systemctl restart spurctld spurd

   If you run ``spurauthd``, restart it too.

The ``[update]`` config block
~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

The optional ``[update]`` block in ``spur.conf`` controls the daemon startup update check.
Its fields are:

.. list-table::
   :header-rows: 1

   * - Field
     - Default
     - Effect
   * - ``check_on_startup``
     - ``true``
     - Check the GitHub releases API when the daemon starts and log if an update exists.
   * - ``auto_update``
     - ``false``
     - Download and install an available update automatically. Even when ``true``, the
       daemon is **never** auto-restarted.
   * - ``channel``
     - ``"stable"``
     - Release channel to check: ``"stable"`` or ``"nightly"``.
   * - ``cache_dir``
     - ``"/var/cache/spur"``
     - Directory for the update-check cache (1-hour TTL).

.. note::

   Even with ``auto_update = true``, a new binary on disk does not take effect until the
   daemon is restarted. The config block applies to ``spurctld``; ``spurd`` never
   auto-installs updates.

See :doc:`/admin-guide/configuration` for the full ``[update]`` field reference.

Single-Host: Re-running ``install.sh``
--------------------------------------

Re-running the one-line installer upgrades an existing single-host install in place. It
downloads the requested release, verifies its checksum, and copies the binaries over the
install directory (default ``~/.local/bin``):

.. code-block:: bash

   curl -fsSL https://raw.githubusercontent.com/ROCm/spur/main/install.sh | bash

Pass ``nightly`` or a pinned ``vX.Y.Z`` to select a specific release, or set
``INSTALL_DIR`` to install elsewhere:

.. code-block:: bash

   curl -fsSL https://raw.githubusercontent.com/ROCm/spur/main/install.sh | bash -s -- nightly
   curl -fsSL https://raw.githubusercontent.com/ROCm/spur/main/install.sh | bash -s -- v0.15.0

Like ``spur self-update``, ``install.sh`` does not manage systemd units or restart
daemons. Restart ``spurctld`` and ``spurd`` yourself after re-installing.

Cluster Upgrades with Ansible
-----------------------------

For a multi-node cluster, the Ansible toolkit is the recommended upgrade path. Two
playbooks are supported; both reuse the same install, config, and health-check roles as
``deploy.yml``, so their behavior stays consistent.

Rebuild all binaries from the same source tree together — they share a Raft
write-ahead-log schema, and mixing binaries from different builds can leave a controller
unable to parse a log written by a differently-versioned peer:

.. code-block:: bash

   cargo build --release -p spur-cli -p spurctld -p spurd -p spur-stepd -p spurauthd

Binaries roll out by content, not version string: Ansible compares checksums, so an
unchanged re-run is a near no-op.

Full convergence (``deploy.yml``)
~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

``deploy.yml`` is the simplest upgrade: it re-installs binaries and restarts every daemon
on every host in one play. This causes a **brief cluster-wide outage** — in-flight jobs are
disrupted, and in an HA setup all controllers bounce together, briefly losing the Raft
leader. It is non-destructive by default (state is preserved). Use it for topology changes
or when a short blip is acceptable:

.. code-block:: bash

   ansible-playbook playbooks/deploy.yml -i inventory/hosts.ini -e spur_binary_src=/path/to/target/release

.. note::

   Spur has no online Raft membership change. Adding, removing, or reordering a
   **controller** fails early unless you also pass ``-e spur_wipe_state=true`` (a Raft
   reinit that wipes state). Compute agents are not Raft members, so they can be added or
   removed freely without a wipe.

Rolling upgrade (``rolling_upgrade.yml``)
~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

``rolling_upgrade.yml`` is the seamless, no-full-outage path: it upgrades one host at a
time so the cluster keeps scheduling and running jobs throughout.

.. code-block:: bash

   ansible-playbook playbooks/rolling_upgrade.yml -i inventory/hosts.ini -e spur_binary_src=/path/to/target/release

The playbook proceeds in order:

1. **Guard rails.** Abort if ``spur_wipe_state=true`` (never wipe Raft mid-upgrade), if
   ``spur_transport=wireguard`` (not yet supported by this playbook), or if the cluster is
   not already healthy (``spur nodes`` must return success).
2. **Upgrade controllers one at a time** (``serial: 1``, no failures tolerated), preserving
   Raft quorum. On a multi-controller cluster the playbook probes each controller first and
   upgrades **the Raft leader last** (see :ref:`upgrading-leader-last`). Each controller's
   binaries are force-reinstalled and the daemon restarted; the "wait for Raft leader" step
   is the health gate before moving to the next controller. The existing ``spur.conf`` is
   preserved unless you pass ``-e spur_overwrite_conf=true``.
3. **Drain and upgrade agents in batches.** For each agent: drain it from the controller
   (``spur node drain <node> --reason "ansible rolling upgrade"``), wait until its state is
   ``DRAINED`` or ``DOWN`` (running jobs finish first — drain never force-kills), swap the
   binary, restart ``spurd``, wait for the node to re-register, then resume it
   (``scontrol update NodeName=<node> State=RESUME``).

   ``spur_in_place_upgrade=true`` changes this step: the node is **never drained and never
   resumed**, so it stays schedulable for the whole swap. See :ref:`upgrading-in-place`.
4. **Verify.** Submit a real test job to confirm the upgraded cluster schedules work.

Until every controller is upgraded, a node removed with ``spur node remove`` or
``scontrol delete NodeName=`` may register again; see :ref:`keeping a removed node out <removed-node-keep-out>`.

The rolling upgrade is controlled with these ``-e`` flags:

.. list-table::
   :header-rows: 1

   * - Flag
     - Default
     - Effect
   * - ``spur_binary_src=<dir>``
     - *(unset)*
     - Directory of pre-built ``spur``/``spurctld``/``spurd`` binaries to roll out.
       Unset → install the published release via ``install.sh`` (``spur_version``).
   * - ``spur_rolling_batch_size=<N>``
     - ``1``
     - Agents upgraded per batch. Controllers are always upgraded one at a time regardless.
   * - ``spur_ignore_unreachable_agents=true``
     - ``false``
     - Skip agents unreachable over SSH instead of aborting.
   * - ``spur_skip_busy_agents=true``
     - ``false``
     - Leave a still-busy node on its current binary and continue, rather than aborting.
   * - ``spur_force_upgrade_busy_agents=true``
     - ``false``
     - Kill running jobs and containers on a busy node and upgrade it anyway. Affected jobs
       are marked ``NODE_FAIL``.
   * - ``spur_in_place_upgrade=true``
     - ``false``
     - Non-disruptive mode: never drain any agent, and upgrade a busy node's ``spurd``
       without killing its running job, trusting ``spurstepd`` to carry it across.
       Ignores ``spur_drain_wait_secs`` — nothing drains, so there is no wait.
       Mutually exclusive with the two flags above. See :ref:`upgrading-in-place`.
   * - ``spur_overwrite_conf=true``
     - ``false``
     - Re-render ``spur.conf`` from the Ansible template. Needed only when inventory
       variables changed; otherwise the existing config is preserved.

.. note::

   A larger ``spur_rolling_batch_size`` upgrades faster but drains more capacity at once. A
   single-controller cluster still has a short outage while its own controller restarts —
   true zero-downtime requires an HA quorum of 3 or more controllers.

.. _upgrading-in-place:

Non-disruptive in-place upgrade
~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

.. code-block:: bash

   ansible-playbook playbooks/rolling_upgrade.yml -i inventory/hosts.ini \
     -e spur_binary_src=/path/to/target/release -e spur_in_place_upgrade=true

Every other busy-node strategy drains the node first and resumes it afterwards, which makes
it unschedulable for the length of the swap. ``spur_in_place_upgrade=true`` issues neither,
so the controller's view of the node never changes and an operator's own pre-existing drain
is never cleared.

A running job is carried across by ``spurstepd``, the per-job supervisor that lives outside
``spurd``'s process lifetime: ``spurd`` restarts, the new binary rediscovers the live
session and re-adopts it, and the payload is never signalled. The mode still refuses a busy
node that has no ``spurstepd`` installed yet — trusting a supervisor that is not there would
be unsafe — and is mutually exclusive with ``spur_skip_busy_agents`` and
``spur_force_upgrade_busy_agents``.

The trade-off runs the opposite way from the drained modes. Because nothing stops the
scheduler, a **new** job can be dispatched onto the node while ``spurd`` is down or still
running its startup cleanup (up to about a minute, see :doc:`native-host`) and may fail to
launch. Already-running supervised work is unaffected.

Two further consequences of not draining:

- ``spur_rolling_batch_size`` behaves differently. Elsewhere it trades speed for drained
  capacity; here nothing drains, so a batch of N instead puts N agents' ``spurd`` down
  simultaneously while all N stay schedulable, widening the dispatch window above N-fold
  rather than serialising it. Keep the default of ``1``.
- An agent unreachable over SSH is left schedulable and not upgraded. Every other mode still
  drains it, because the drain is a controller-side call that works on a host Ansible cannot
  reach. That is usually desirable — a node whose ``spurd`` is healthy but whose SSH is down
  should keep taking work — but a genuinely dead node is flagged not-responding (taking no
  new work) once its heartbeats go stale, then marked ``DOWN`` once the leader confirms it
  is unreachable (see :ref:`node-liveness`).

.. note::

   ``sbatch`` work — plain, containerised and multi-node — rides the swap
   untouched. A buffered ``srun`` client reconnects after a controller restart
   while its allocation remains active, making up to 30 attempts with a two-second
   backoff (roughly a minute, plus connection and RPC time). If the controller
   returns within that retry window, the client resumes waiting for the step
   or retrieves its recorded result. A longer outage can exhaust the retries
   and leave a live payload without its client; ``scancel`` reaps it cleanly.
   This is more likely on a single-controller cluster, where there is no peer
   to fail over to. See :ref:`srun-controller-restart` for output retention and
   replay limits.

.. _upgrading-leader-last:

Controller order: the leader goes last
~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

On a multi-controller cluster ``rolling_upgrade.yml`` probes each controller before touching
any of them and upgrades the Raft leader **last**. This applies to every busy-node mode, not
only ``spur_in_place_upgrade``: it is gated solely on there being more than one controller
and no explicit ``spur_controller_upgrade_order``.

This matters because of how a mixed-version cluster replicates. ``WalOperation`` is an
externally tagged enum with no tolerant unknown-variant path, and the Raft transport
deserializes an entire ``AppendEntries`` payload in one call. If a release adds a WAL
variant and the new build reaches the leader first, every still-old follower rejects the
appends carrying that variant and **stops replicating** until it is itself upgraded. On a
three-controller cluster that costs quorum. While the leader is still on the old build it
cannot emit a new variant at all, which is what closes the window.

``Ping``'s advertised ``capabilities`` are the leader's: a follower queries the leader
before answering, narrowing its own list to whatever the leader also supports, so a
typed step's capability check reflects whichever controller is actually in charge, not
whichever one ``srun`` happens to reach. A follower that cannot reach a leader
advertises none, rather than guessing. Until every controller in the cluster is
upgraded, avoid the per-GPU options and typed steps these capabilities gate.

Detection is a read-only ``GET`` to each controller's own loopback metrics listener
(``http://127.0.0.1:6822/metrics/nodes``), which answers ``200`` on the leader and ``503``
on a follower. It never blocks the upgrade: if no controller answers as leader, or more than
one does, the playbook warns and falls back to inventory order. Pass
``-e spur_controller_upgrade_order=ctl-2,ctl-0,ctl-1`` to override it entirely.

.. warning::

   Leader-last shrinks the mixed-version window but cannot remove it. If leadership moves
   onto an already-upgraded controller mid-run and something then writes a new WAL variant —
   ``scancel`` and preemption are the usual triggers — a not-yet-upgraded follower stalls.
   Quorum survives, and the stalled follower catches up as soon as it is upgraded, so this
   is degraded-but-self-healing rather than an outage. The stalled follower logs nothing
   itself; the rejection is only visible on the leader.

Safe Upgrade Order
~~~~~~~~~~~~~~~~~~~

Follow this order for any cluster upgrade:

1. **Rebuild all binaries together** from the same source tree — they share a Raft
   WAL schema and must stay version-matched.
2. **Upgrade controllers before agents.** Both playbooks do this automatically, one
   controller at a time to preserve quorum. A controller older than the agent
   never reports authoritative job state, so agents remove no leftover job
   spools until every controller is upgraded (see :doc:`native-host`).
   Completion and startup cleanup now refuse a spool root that is not owned by
   the ``spurd`` user or is writable by group or others, and job spools then
   pile up. Before upgrading, check ``/var/spool/spur`` (and ``/tmp/spur`` for
   non-root agents) and make it owned by the user ``spurd`` runs as and not
   writable by others, for example
   ``chown root /var/spool/spur && chmod 755 /var/spool/spur`` for a root
   agent.
3. **Drain agents before swapping binaries.** The rolling playbook drains automatically; a
   running job blocks the swap unless you force it. The exception is
   ``spur_in_place_upgrade=true``, which deliberately never drains and relies on
   ``spurstepd`` to carry running jobs across instead (see :ref:`upgrading-in-place`).
4. **Never wipe state during an upgrade.** Keep the default ``spur_wipe_state=false``.
   Wiping resets the Raft job-id counter and destroys accounting history.
5. **HA membership is fixed at init.** You can roll new binaries onto the
   existing controller set freely, but changing *which* hosts are controllers requires
   ``deploy.yml -e spur_wipe_state=true``.
6. **Only roll forward across an accounting schema migration.** The first upgraded
   controller applies pending PostgreSQL migrations on startup, so upgrade controllers
   before agents and let each migration finish before the next controller starts. One
   such migration widens the ``jobs`` job-id columns to 64-bit: it rewrites the table
   under an ``ACCESS EXCLUSIVE`` lock, so its duration scales with the row count and
   accounting writes block until it completes. **Rolling back to a pre-migration
   controller is not supported** — an older controller reads the widened columns as
   32-bit and its accounting queries fail against a migrated database. Take a database
   backup before upgrading if you need a recovery path.
7. **Roll forward, not back.** The Raft log gains entries — new job states, pending
   reasons, operations — as Spur evolves, and a controller replaying a log written by a
   newer build cannot parse them. A newer controller reads older logs fine, so the
   supported recovery from a bad upgrade is to roll forward, not to reinstall the
   previous version over a log the new one has already written.

.. warning::

   **Upgrading to the release that introduces** ``spurstepd`` **requires an empty
   cluster.** Drain every node and let all running jobs finish, or cancel them,
   before swapping binaries. Sessions written by the previous build are not
   adopted, the two builds disagree on where a step's processes live, and a
   mixed-version cluster is not supported across this upgrade — a new controller
   dispatching to a not-yet-upgraded agent tears the job down. Upgrade every
   controller and agent in the same maintenance window.

   ``spurstepd`` is a new binary and must be installed next to ``spurd`` on every
   compute node. The agent resolves it beside its own executable and does not
   search ``$PATH``, so if it is missing every job launch on that node fails.

   ``spur_mpi_pmix.so`` is versioned against the binaries that load it, and this
   release bumps that version. Replace the plugin in ``[mpi].plugin_dir`` in the
   same window, or ``--mpi=pmix`` jobs fail with ``unsupported MPI plugin API
   version``. The plugin is now loaded by ``spurstepd`` rather than ``spurd``, for
   steps as well as jobs.

.. note::

   *Once this release is in place*, restarting ``spurd`` no longer kills the work
   on that node: jobs, ``srun`` steps and held allocations run under supervisors
   that outlive the agent, and the restarted agent re-adopts them. This requires
   ``KillMode=process`` in the ``spurd`` unit — the systemd default,
   ``control-group``, kills the whole cgroup on stop and takes the supervisors
   with it. See :doc:`native-host` for the unit file and for the two launches
   that remain unsupervised. Draining first is still the recommended order
   because it keeps new work off a node mid-swap.

Behavior Changes Between Releases
---------------------------------

Some releases change how an existing ``spur.conf`` behaves without that file being
edited. Review these before rolling binaries out.

.. _gpu-cores-upgrade-notes:

Reserved cores per GPU, per-step shares and CPU billing
~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

- **Upgrade every controller and agent before setting** ``restricted_cores_per_gpu``
  or ``def_cpu_per_gpu``. An older controller ignores them; an older agent does
  not report which cores sit near each GPU, so the node drains with a
  ``core-layout:`` reason.
- **Steps that ask for their own CPU, memory or GPU share** (``srun`` with
  ``--cpus-per-task``, ``--mem``, ``--gpus`` and the per-GPU forms inside an
  allocation) are refused on a node whose ``spurd`` predates this release, with
  "upgrade spurd on <node>". Plain steps still run there. Inside a job, ``srun``
  resolves to the node agent's own installation first, so on a node whose
  ``spurd`` is not yet upgraded a job's ``srun`` is the older one: its ``-c``,
  ``--mem`` and ``--gpus`` steps are refused the same way, and it rejects the
  per-GPU options and ``--mem-per-cpu`` as unknown. Upgrade the agents before
  relying on per-step limits. The previous controller forwarded these steps,
  so the refusal itself is new while versions are mixed.
- A node whose ``[[nodes]]`` entry sets only ``restricted_cores_per_gpu`` (no
  spec cores) now has its ``spur`` cgroup root managed too: without a
  ``cpus =`` cap, ``spurd`` resets any ``cpuset.cpus``/``memory.*`` limits an
  operator had set on that root by hand, back to unconfined; with a cap that
  trims CPUs, ``cpuset.cpus`` instead excludes the trimmed CPUs, so a job
  cannot land on them even with ``[cgroup] required = false``. ``memory.*``
  stays unconfined either way: ``reserved_memory_mb`` is scheduling-only on a
  node with no spec cores — it is never written as a root cgroup limit; a job
  with no memory request of its own is capped per job instead, at the node's
  schedulable memory (see :ref:`cgroup-upgrade-notes` below).
- **A job with no memory request of its own is now capped at the node's
  schedulable memory** instead of running unbounded, matching Slurm. The
  controller sends the ceiling (``node_memory_ceiling_mb``) on every launch;
  an older controller sends 0, and the agent falls back to its own detected
  total memory, so the job is still capped against a controller that
  predates the field. Set ``constrain_ram_space = false`` to opt back out, as
  for a job that does set ``--mem``.
- **A step killed for running out of memory ends** ``OUT_OF_MEMORY``, also when
  its whole job runs out of memory. An older controller cannot read that state,
  either from the log or from a snapshot, so follow the leader-last order in
  :ref:`upgrading-leader-last`. Once an upgraded leader has recorded one, roll
  forward rather than back.
- **A step that gives up waiting on ends** ``CANCELLED``, and ``srun``
  reports it to the controller as exit code ``0`` with ``cancelled`` set. A
  controller from before this release ignores the new ``cancelled`` field and
  shows the step ``COMPLETED`` instead (not ``FAILED`` — the reported exit code
  really is ``0``). This is not only a rollback concern: it also applies to an
  old controller that has not yet been upgraded, paired with a new ``spur-cli``.
- **An older** ``sbatch``/``salloc``/``srun`` **always sends** ``-c 1``, so a
  partition's (or ``[scheduler]``'s) ``def_cpu_per_gpu`` only takes effect for
  jobs submitted with an upgraded ``spur-cli`` — upgrade ``spur-cli`` on login
  nodes before relying on it.
- **An older** ``srun``'s **typed step that hits a busy share fails** instead of
  waiting and retrying; only an upgraded ``srun`` backs off and retries as
  described above. An upgraded controller also records that busy step
  ``CANCELLED`` right away, since it has no way to tell an older client will
  retry, so the step never sits ``RUNNING`` for a client that already gave up.
- **A new** ``srun`` **refuses typed steps** (``-c``, ``--mem*``, ``--gpus*``, the
  per-GPU forms) until the controllers are upgraded; plain steps still run.
- **A client's** ``CompleteJobStep`` **now only cancels a step or closes a**
  ``PTY`` **step**; ``srun`` never reports anything else this way. A custom
  client that reported the exit code of any other step now gets
  ``InvalidArgument`` instead.
- **Upgrade the controllers before** ``spur-cli``. An older controller has no
  per-GPU job fields: it would drop ``--cpus-per-gpu``/``--mem-per-gpu`` and
  run the job with 1 CPU per task, so an upgraded ``sbatch``/``salloc``/``srun``
  refuses those options against it.
- **Combining** ``--mem`` **with** ``--mem-per-cpu`` **or** ``--mem-per-gpu``
  **is now rejected**, by ``spur-cli`` and, as a backstop, the controller. An
  older ``sbatch`` that sets both (for example ``#SBATCH --mem`` in the script
  plus ``--mem-per-cpu`` on the command line) now fails the submission; it
  previously ran with the per-node value winning.
- **Inside a step that holds its own GPUs,** ``SPUR_JOB_GPUS`` **keeps the
  node's GPU ids, and the local, zero-based numbering moved to**
  ``SPUR_LOCAL_GPUS``. A script that set ``HIP_VISIBLE_DEVICES=$SPUR_JOB_GPUS``
  to match what such a step's own GPU runtime sees now breaks there; point it
  at ``SPUR_LOCAL_GPUS`` instead.
- **CPU-seconds bill allocated CPUs.** Fair-share and ``sreport`` usage for jobs
  started after the upgrade count the CPUs each job was allocated, so an
  ``--exclusive`` job bills its whole nodes. The accounting database gains an
  ``alloc_cpus`` column automatically; jobs recorded before it keep their old
  ``tasks x cpus-per-task`` charge.
- ``SPUR_CPUS_ON_NODE``/``SLURM_CPUS_ON_NODE`` **now report the CPUs allocated
  on the node**, not ``cpus_per_task``. An ``--exclusive -n 4`` job now sees
  its whole node's CPU count there instead of ``4``.
- **Controller hooks report allocated CPUs.** ``PrologSlurmctld`` and
  ``EpilogSlurmctld`` now see ``SLURM_CPUS_ON_NODE`` as the job's allocated CPUs
  on its fullest node, not ``cpus_per_task`` alone. A plain ``-n4 -c2`` job placed
  on one node previously reported ``2`` to both hooks; it now reports ``8``
  (four tasks' worth of CPUs) to both.
- **Queued GPU jobs wait out a core-layout change only once agents are
  upgraded.** After a restart that changes spec cores, ``restricted_cores_per_gpu``
  or a node's GPUs, an upgraded ``spurd`` reports which GPUs' new reserved CPUs
  are still held by older jobs, and the controller keeps GPU jobs off those GPUs
  until they free. An older ``spurd`` reports nothing, so such a job can still be
  refused at launch and requeued, counting toward ``max_batch_requeue``; an
  older controller ignores the report. Do not change GPUs or layout settings
  while controllers run mixed versions: replicas agree on each GPU's reserved
  cores only while those inputs stay unchanged. Rolling controllers back
  removes per-GPU reservations; see the ``OUT_OF_MEMORY`` note above.
- **Running jobs keep their CPUs and memory limits across a core-layout change
  only on upgraded agents.** An older ``spurd`` shrinks the ``spur`` root to the
  new layout at once, so a running job can lose CPUs it was bound to (it keeps
  only those still in the new layout) and is throttled under a lowered
  ``memory.high``. Upgrade every ``spurd`` before changing spec cores,
  ``reserved_memory_mb``, ``restricted_cores_per_gpu`` or a node's GPUs while
  jobs run.
- ``[[devices.gres]]`` ``type`` and ``cores`` **now override what discovery
  reports** for the devices an entry names, so an existing entry can
  change a GPU's type on upgrade. Device nodes of an entry that belong to none
  of the devices it names are dropped with a warning in the ``spurd`` log, and
  an entry that shares a device node with a discovered or CDI device is
  dropped.

.. _cgroup-upgrade-notes:

Job resource enforcement (``[cgroup]``)
~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

The release introducing the ``[cgroup]`` section changed what ``spurd`` writes for
a config that has **no** ``[cgroup]`` section. The first two can affect jobs that
ran fine before the upgrade; the rest relax an existing bound.

.. list-table::
   :header-rows: 1
   :widths: 22 26 26 26

   * - Control file
     - Before
     - After
     - Effect
   * - ``memory.max``
     - unset for ``--mem-per-cpu`` jobs
     - the memory the scheduler allocated
     - **A ``--mem-per-cpu`` job that ran unbounded is now capped, and is
       OOM-killed if it overruns.** Only the per-node request was read before,
       which those jobs do not set.
   * - ``memory.high``
     - unset
     - equal to ``memory.max``
     - **Memory-heavy jobs stall in reclaim before the OOM kill**, costing
       throughput.
   * - ``cpu.max``
     - CFS quota sized from ``--cpus-per-task``
     - unset
     - Relaxed: the cpuset is the CPU bound, as in Slurm.
   * - ``cpuset.cpus``
     - sized from ``--cpus-per-task``
     - sized from the node allocation
     - Relaxed: a multi-task job gets all the cores it was granted, not one
       task's worth.

To keep the previous behavior, put this in ``spur.conf`` on every compute node
**before** restarting ``spurd``:

.. code-block:: toml

   [cgroup]
   cpu_quota = true  # restore the CFS quota

``spurd`` reads ``[cgroup]`` only at startup, so this has to be in place before the
restart — ``scontrol reconfigure`` will not apply it afterwards.

.. note::

   Neither memory change has a knob of its own: ``memory.max`` and ``memory.high``
   are both written whenever ``constrain_ram_space`` is on, matching Slurm's
   ``cgroup/v2`` plugin. Setting ``constrain_ram_space = false`` restores the old
   behaviour but drops the memory ceiling for *every* job, not just the
   ``--mem-per-cpu`` ones. Prefer raising ``allowed_ram_percent`` (for example
   ``125``), which gives jobs headroom above their allocation and starts reclaim
   there, over turning memory constraints off.

Rolling back is safe with the section left in place: older binaries do not know
``[cgroup]`` and ignore it.

Job device access (``constrain_devices``)
~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

The release introducing ``constrain_devices`` attaches a default-deny BPF device
filter to every job cgroup, and it defaults to **on** — including for a
``spur.conf`` with no ``[cgroup]`` section, or one written before the field
existed.

**Effect:** a batch payload can open only the device nodes its allocation granted,
plus the base pseudo-devices and a built-in host-infrastructure set. A job that had
been reaching a GPU it was not allocated — by re-exporting ``ROCR_VISIBLE_DEVICES``,
or because it never read the variable — now fails that ``open`` with ``EPERM``.

**A job can also be denied a host device node its allocation never covered**, and
that is the risk to plan the rollout around. Some device nodes belong to the node
rather than to any job, so no allocation hands them out and nothing puts them in the
allow-list. The main case is RDMA/InfiniBand verbs under ``/dev/infiniband/`` —
needed by MPI, and by NCCL or RCCL over InfiniBand, which makes this reach
**non-GPU** jobs. These are allowed by default, so the common cases keep working with
no configuration; see :ref:`device-filter-implicit-allow` for the full implicit set.

The vendor control nodes a GPU runtime initializes through, such as ``/dev/nvidiactl``
and ``/dev/nvidia-uvm``, reach a job through its allocation's CDI device edits. A node
configured through GRES rather than a CDI spec does not list them as devices, so a GPU
job there fails with ``EPERM`` on those nodes until they are named in
``extra_device_paths``.

A site whose jobs open some other host device node will still see ``EPERM``. Name
those paths rather than turning the filter off:

.. code-block:: toml

   [cgroup]
   extra_device_paths = ["/dev/some-site-device"]

Roll the agent out node by node and watch job output for ``EPERM`` on device paths.
To defer the change entirely:

.. code-block:: toml

   [cgroup]
   constrain_devices = false

Installing the filter needs ``CAP_BPF`` and ``CAP_NET_ADMIN`` (or ``CAP_SYS_ADMIN``);
a cgroup-device program is a net-admin program type, so ``CAP_BPF`` alone is not enough.
An agent without them logs ``device filter not installed`` and runs the job with no
device isolation, so an unprivileged ``spurd`` behaves as before — unless ``required = true``, which
turns that degradation into a refused launch.

Job spool folders (``/var/spool/spur/job<id>``)
~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

``spurd`` keeps each job's generated scripts and step output in a per-job spool
folder. When ``spurd`` runs as root, that folder is now owned by root with the job's
group and mode ``0750``, as Slurm's batch directory is, instead of belonging to the
job's user. ``spurd`` creates every file in it through an open directory handle and
replaces an existing file rather than rewriting it in place.

**Effect on jobs:**

* A job can still read its own scripts in the folder, but can no longer create,
  rename or remove entries there. A script that wrote files next to itself
  (``$(dirname "$0")``) must write to its work dir or ``$TMPDIR`` instead.
* ``srun`` steps that ``spurd`` wraps in generated scripts (several tasks per node,
  ``--label``, ``--mpi=pmix``) keep those scripts in the spool folder, not in a
  ``.spur_step_<id>`` folder in the work dir. Such steps now also run when root cannot
  write the work dir, for example on an NFS export with ``root_squash``. A job's
  containers, its batch job's and any a step builds, see the spool folder mounted
  read-only at the same path, which is how a step inside one reaches its scripts.
* A root ``spurd`` no longer falls back to ``$TMPDIR/spur`` when it cannot create the
  spool folder. The failure drains the node, like any other fault in the spool tree.

A folder created by an older ``spurd`` for a job still running across the upgrade is
taken over by root the next time the new agent writes to it, so no drain is needed.

**Spool root ownership.** With a root ``spurd``, ``/var/spool/spur`` should be owned by
root and not writable by group or others; ``spurd`` logs a warning at startup when it is
not. If ``spurctld`` runs as an unprivileged user on the same node and shares that
directory, move its state out first; see :ref:`spool root ownership <spool-root-ownership>`.

GPU numbers behind the device filter
~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

When ``[cgroup] constrain_devices`` fences a job with its device filter, which a
root ``spurd`` does by default, the GPU runtimes in the job can open only its own
GPUs and number them from zero. ``ROCR_VISIBLE_DEVICES``, ``CUDA_VISIBLE_DEVICES``,
``GPU_DEVICE_ORDINAL`` and ``ZE_AFFINITY_MASK`` in the batch job, its ``srun``
steps, its interactive sessions and its containers now hold these local numbers,
and ``SPUR_LOCAL_GPUS`` holds the local number of each GPU in ``SPUR_JOB_GPUS``.
Before, only a step with GPUs of its own got local numbers, so a job whose GPUs
did not start at ordinal 0 saw only some of its GPUs, or none.

The local numbers follow the order of the GPUs' KFD topology nodes, which is the
order in which ROCr numbers them. This also changes a step with GPUs of its own,
which was numbered in the order of ``SPUR_JOB_GPUS``. On a node where the two
orders differ, a step on GPUs 1 and 2 now gets ``ROCR_VISIBLE_DEVICES=1,0``
instead of ``0,1``, and each task runs on the GPU that ``SPUR_JOB_GPUS`` names for
it.

A script that reads these variables to learn which GPUs it holds should read
``SPUR_JOB_GPUS``, which keeps the node-wide ordinals. A job without the filter,
such as one under an unprivileged ``spurd``, keeps the node-wide ordinals.

Reserved step IDs aligned to Slurm
~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

This release changes the integer IDs of the reserved batch, extern, and interactive
steps to Slurm's exact ``slurm.h`` sentinels (``SLURM_BATCH_SCRIPT``,
``SLURM_EXTERN_CONT``, ``SLURM_INTERACTIVE_STEP``). These IDs are persisted in the Raft
snapshot, embedded in each node's stepd runtime state (session directory names, launch
descriptors, PMIx namespaces), and carried on the gRPC wire, so old and new builds
disagree on which integer means which step.

.. warning::

   **This upgrade requires an empty cluster.** Drain every node and let all running jobs
   finish, or cancel them, before swapping binaries, and upgrade every controller and
   agent in the same window. A job in flight across the upgrade has its reserved step
   recorded under the old ID: the new build no longer recognizes it as
   batch/extern/interactive, so it reports the raw integer and its supervisor and cgroup
   are not reaped correctly. Rolling back is not supported once a new controller has
   written a snapshot carrying the new IDs.

On a drained cluster the change is invisible: user-facing output already renders these
steps as ``batch``/``extern``/``interactive`` rather than the integer, so no scripts or
CLI output change.

Job and usage visibility (``private_data``)
~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

Earlier releases pinned identified callers with no way to turn it off:

- v0.9 to v0.14 pinned the gRPC job list (``squeue``, ``sprio``) to the caller's
  own jobs, Operators included through v0.12.
- v0.11 to v0.14 pinned ``scontrol show assoc_mgr`` to the caller's own scopes.
- v0.13 and v0.14 also pinned REST ``/jobs`` and returned not found for another
  user's job from ``scontrol show job``, ``scontrol show step``, ``sstat``, and
  REST ``/job/{id}``.

The release introducing :ref:`[auth] private_data <private-data>` makes this
opt-in and defaults to Slurm's behavior: every user sees every job and every
assoc_mgr scope.

**Effect:** with an unchanged ``spur.conf``, a User now sees other tenants' jobs
and steps, including their command (the first non-comment line of the batch
script), working directory, and output paths. A step command such as
``srun --jobid`` against another user's job now fails with a permission error
instead of "job not found". To keep the previous visibility, set this on every
controller **before** upgrading:

.. code-block:: toml

   [auth]
   private_data = ["jobs", "usage"]

.. warning::

   ``rolling_upgrade.yml`` and ``deploy.yml`` regenerate ``spur.conf`` from the
   toolkit template, which has no ``[auth]`` section, and restart the controllers.
   On a toolkit-managed cluster that has never run ``scontrol reconfigure``, every
   job is visible from that restart until you re-add ``private_data`` and run
   ``scontrol reconfigure``. Once a ``reconfigure`` has saved the setting it
   survives the restart, but the next ``reconfigure`` on the regenerated file
   drops it, so re-add it to the file after every run of either playbook.

A request from a User that names another user no longer falls back to the caller's
own jobs. In v0.14, ``squeue -u bob``, ``sprio -u bob``, and REST
``/jobs?user=bob`` returned the caller's own jobs, and ``scancel -u bob``
cancelled them. Under ``"jobs"`` these now return nothing and cancel nothing, as
in Slurm. Without ``private_data`` they list bob's jobs.

Without ``private_data``, ``scancel -p``, ``-A``, or ``-n`` also selects other
users' jobs. Each one the caller does not own is refused and reported on
``stderr``.

A cluster that already sets ``"jobs"`` now also hides other users' ``sacct``
history and ``sreport job`` sizes. A cluster that already sets ``"usage"`` now
also hides other users' ``sshare`` and ``sreport`` utilization figures. ``sprio``
stays with ``"jobs"``. Set the categories only where that narrower view is what
you want, and upgrade ``spur-cli`` together with ``spurctld``.

``scontrol reconfigure`` applies ``private_data`` on every controller once all of
them are upgraded. During a rolling upgrade, visibility depends on which
controller serves the request, but it is never wider than the new configuration
allows.

``spurctld`` refuses to start on a category it does not support. Agents and the CLI
ignore the field, so a ``spur.conf`` naming a category from a newer release still
loads on them.

Rolling back to v0.13 or v0.14 is safe with the field left in place: those releases
ignore it and pin Users to their own jobs and assoc_mgr scopes regardless. v0.12 and
earlier also pin Operators to their own job list, but leave REST ``/jobs`` and
``scontrol show job`` unpinned.

scancel exit status on a refused cancel
~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

This release makes ``scancel`` exit ``1`` when the controller refuses a cancel or signal
(for example, cancelling a job you do not own). It previously always exited ``0`` and only
printed to ``stderr``. Scripts that call ``scancel`` and branch on its exit code now see the
failure. A job that is already finished or unknown still does not fail a plain cancel (or
``-s KILL``), and ``--quiet``/``-Q`` hides the report but not the exit status.
Job preemption policy (``preempt_type``)
~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

The release introducing ``scheduler.preempt_type`` makes preemption **opt-in**
and narrows what makes a running job eligible. Both changes apply to a
``spur.conf`` that is not edited.

.. list-table::
   :header-rows: 1
   :widths: 22 26 26 26

   * - Behavior
     - Before
     - After
     - Effect
   * - Whether preemption runs
     - On whenever the pending job's partition set a non-``off``
       ``preempt_mode``
     - Off unless ``scheduler.preempt_type = "qos_priority"``
     - **A cluster that preempted before stops preempting entirely** until the
       new field is set.
   * - What makes a job eligible
     - An effective-priority gap of more than 2×
     - The pending job's QOS lists the victim's QOS in ``preempt`` **and** has
       a strictly higher QOS ``priority``
     - **Preemption no longer fires without a QOS allow-list.** Fair-share, job
       age, and ``--priority`` no longer affect eligibility at all;
       ``priority_tier`` matters only for the active-reservation guard.

To restore preemption, enable the engine in ``spur.conf`` on the controller:

.. code-block:: toml

   [scheduler]
   preempt_type = "qos_priority"

then give each preempting QOS an allow-list and a higher priority than the QOS
it should displace:

.. code-block:: bash

   sacctmgr modify qos name=burst set priority=100
   sacctmgr modify qos name=normal set priority=10000 preempt=burst

Both are live: ``preempt_type`` applies on ``scontrol reconfigure``, and QOS
changes take effect without a restart. A victim still needs a resolved action
that is not ``off``: its QOS ``preemptmode`` if set, else the most aggressive
of its partitions' ``preempt_mode``. See :doc:`/admin-guide/accounting` for
the full decision table.

A pending job's own partition ``preempt_mode`` no longer gates whether it may
preempt. Previously a job sitting in an ``off`` partition could never trigger
preemption; now only the victim's scope decides. Partitions used to hold
pending work away from preemption need their *victims* protected instead.

**QOS ``preemptmode=off`` is now a real protection, not a no-op.** It used to
mean "no QOS override, defer to the partition"; it now always wins over the
partition, including to protect a job the partition would otherwise let
through. Every pre-upgrade row holding the literal ``off`` behaved as unset
under the old resolution rule, so a one-time migration resets those rows back
to unset — they keep deferring to their partition exactly as before. Only a
QOS an admin sets to ``off`` *after* upgrading gains the new protection.

Leaving ``preempt_type`` at its ``"none"`` default is safe but silent: nothing
logs that preemption was skipped, so verify with a test job rather than
assuming the old behavior carried over.

.. _inactive-limit-upgrade-notes:

Reaping abandoned interactive allocations (``inactive_limit_secs``)
~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

This release turns ``scheduler.inactive_limit_secs`` on by default (``300``),
including for a ``spur.conf`` with no such line. It defaulted to ``0`` (off).

.. list-table::
   :header-rows: 1
   :widths: 22 26 26 26

   * - Behavior
     - Before
     - After
     - Effect
   * - An ``salloc`` or standalone ``srun`` whose client is gone or stopped
     - Held its nodes until the time limit
     - Reaped once its client has been silent for 300 seconds; the job ends
       ``TIMEOUT``
     - **A non-PTY standalone ``srun`` whose client is gone no longer runs to
       completion**, for example ``srun ./train.sh &`` started from an SSH
       session that then closed.
   * - Which allocations a set limit reaps
     - Every interactive allocation
     - Only allocations whose client sends keepalives: ``salloc``/``srun`` from
       this release, or an older v0.9+ CLI once it has pinged
     - The K8s operator, third-party API clients that do not send keepalives,
       and CLIs older than v0.9 stay exempt.
   * - A session that outlives its user's token under ``plugin = "jwt"``
     - Ran to its time limit
     - Reaped about 300 seconds after the token expires, even with its client
       still running
     - Issue user tokens that outlive the longest interactive time limit. A
       token's lifetime counts from when it was minted.

To keep the previous behavior, set the limit to ``0`` in ``spur.conf`` on the
controller **before** upgrading:

.. code-block:: toml

   [scheduler]
   inactive_limit_secs = 0

The field is live and applies on ``scontrol reconfigure``. Jobs submitted while
an older controller ran carry no keepalive mark, so they are reaped only if
their client pings the upgraded controller. ``scontrol show config`` prints the
value in effect as ``InactiveLimit``. See :ref:`inactive-limit`.

GPU partition identities (CPX, QPX, DPX)
~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

This release changes the allocation id (``stable_id``) of partitions 1 and up of a
GPU that runs in a partitioned compute mode. Partition 0 and GPUs in SPX mode keep
their ids. The id is the GPU allocation key in the Raft log and in the job state of
``spurd``. Old log entries still deserialize.

The ids change when ``spurd`` regenerates the CDI spec (``spur k8s up``), or at a
restart on a node that has no ``/etc/cdi/amd.json``. A binary swap alone does not
change them while that file exists.

.. note::

   ``spurd`` carries a running job's GPU ids across this change, both at a
   restart and when it rewrites the CDI spec: it saves the last
   controller-acknowledged inventory to disk and recognizes the old encoding
   against it, or, on the first restart after upgrade with no saved inventory
   yet, recognizes the old encoding directly. When the node re-registers, the
   controller remaps the job's allocation to the new ids. Upgrade the
   controllers before the agents: an older controller does not remap
   allocations when a node re-registers, and an upgraded agent then rejects
   dispatches with
   ``controller-allocated GPUs are not in this node's gpu inventory``.
   With the controllers upgraded first, jobs keep running, no
   dispatch rejection or ``JobHoldMaxRequeue`` hold results, and draining
   nodes is no longer required for the GPU id change. See
   :ref:`gpu-partition-mode-change` for the separate, still-destructive case
   of actually switching a GPU's partition mode.

GPU card nodes in the auto-detected CDI spec
~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

Discovery now grants a GPU its ``/dev/dri/card<N>`` node only when sysfs links
that card to the GPU's render node. Older builds guessed ``card<index>`` when no
link was found, which could name another device's card.

* On upgrade, ``spurd`` rewrites a Spur-owned ``/etc/cdi/amd.json`` (one carrying
  Spur's ``auto-detected`` annotation) that grants other device nodes than live
  discovery finds. A spec without that annotation is left alone; regenerate it
  yourself. Manual edits to a Spur-owned spec are reverted the same way.
* Jobs running at upgrade keep the device access they started with.
* With ``[devices] auto_detect = false``, the spec is never rewritten.
* Rolling ``spurd`` back to an older build brings the guessed card node back.

GPU auto-detection per device kind
~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

With ``[devices] auto_detect`` on (the default), ``spurd`` now discovers each
device kind live unless an on-disk CDI spec supplies devices of that kind, under
any CDI kind name. Before, any on-disk spec turned live GPU discovery off, so an
on-disk spec of another device kind no longer hides the node's GPUs. Discovered
GPUs win over GPUs you configured another way:

* **GRES GPUs on nodes with discovered GPUs.** A ``[[devices.gres]]`` GPU whose
  ``file`` names a discovered GPU is merged into it instead of being reported
  as a second GPU. Its ``type`` and ``cores``, where set, replace the
  discovered ones, so jobs that request the configured type keep matching. The
  GPU uses the discovered device nodes.
* **GPU ids on nodes with GRES GPUs and a CDI spec of a non-GPU kind.** Such a node
  used to keep positional GPU ids; it now discovers its GPUs live and reports
  PCI-encoded ids. **Drain these nodes before upgrading ``spurd``**, so no
  running job holds a positional id.
* **GPU specs under another CDI kind.** A site spec supplying GPUs under a
  kind other than ``amd.com/gpu`` (for example ``hpc.example.org/gpu``) keeps
  GPU discovery off, as before: the node reports only the spec's GPUs. ``spurd``
  now logs a warning that ``auto_detect`` is on but on-disk specs supply that
  kind. If you describe all of a node's devices yourself, set
  ``auto_detect = false``.

Bounded controller shutdown (``shutdown_grace_secs``)
~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

After ``SIGTERM``, ``spurctld`` now waits at most ``[controller] shutdown_grace_secs``
(default 10s) for in-flight RPCs to drain, then flushes accounting and exits. Previously it
waited on every in-flight RPC with no bound, and an ``srun`` step holds its RPC open for the
step's whole runtime, so restarting a controller while a step ran (for example during
``rolling_upgrade.yml``) hung until systemd's ``TimeoutStopSec`` killed it, skipping the
accounting flush.

A step still running when the grace period ends keeps running on its node. A buffered
``srun`` re-attaches to it if it reconnects to the restarted controller within its retry
window, and otherwise exits with an error while the step runs on; see
:ref:`srun-controller-restart`. ``srun --pty`` follows a different path and is not covered.
Accounting for requests still in flight at that point is best-effort: anything they write
after the flush is lost.

The default suits most sites. Keep it well below ``heartbeat_timeout_secs``: the controller
answers no heartbeats while it drains, so a grace within about 35 seconds of that timeout
lets a full drain flag nodes not-responding and mark operator-managed nodes, which it cannot
probe, ``DOWN``. ``0`` restores the unbounded wait,
which can run past that timeout too, and which a repeated ``SIGTERM`` or ``SIGINT`` does not
end; only ``SIGKILL`` does. ``spurctld`` warns at startup in either case. Keep the grace,
plus up to 5 seconds for the accounting flush, below ``TimeoutStopSec``. A step that
finishes during the drain does not end it, so raising the value mostly lengthens the
restart. A new value takes effect at the next start.

.. _node-liveness-upgrade-notes:

Confirmed node ``DOWN`` and the not-responding flag
~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

The leader no longer marks a node ``DOWN`` as soon as its heartbeats pass
``controller.heartbeat_timeout_secs``. It flags the node not-responding (``*`` in ``sinfo``),
which keeps new work off it, and asks the node's agent directly. See :ref:`node-liveness`.

- **A dead node goes** ``DOWN`` **one pass later.** Its agent must fail to answer on two
  health passes at least ``controller.health_tick_secs`` apart, so ``NODE_FAIL`` and the
  requeue of a ``--requeue`` job come about one pass later than before. Nodes managed by the
  Kubernetes operator are not probed and keep the timeout rule.
- **A node whose heartbeats cannot reach a controller is no longer marked** ``DOWN``. If its
  agent answers, it stays up and flagged, keeping its running jobs, until its heartbeats
  resume. Such an agent often cannot report job completions either, so its finished jobs can
  stay running. The leader warns about the node every 10 minutes and the new
  ``spur_nodes_silent_answering`` gauge counts it. ``spur_nodes_not_responding`` counts
  every node the leader is not hearing, ``DOWN`` ones included, so alert on the new gauge.
- **A mass silence marks no node** ``DOWN``. The suspects in a pass are the nodes that fail
  their probe, operator-managed nodes past the heartbeat timeout, and, in a pass with
  either of those, nodes that have missed a heartbeat. When they exceed
  ``controller.max_stale_node_fraction`` (default ``0.5``) of the watched nodes, rounded
  down but never below one node (so a single silent node never trips it), the leader
  assumes the fault is its own and marks none of them ``DOWN``. A real mass failure then
  needs ``scontrol update nodename=<nodes> state=down``. Alert on
  ``spur_nodes_liveness_breaker_tripped``, or set the fraction to ``1`` to turn the check
  off.
- **Node state strings can carry the flag.** ``sinfo`` ``%t`` and ``%T`` add a trailing
  ``*`` (``idle*``, ``down*``), ``scontrol show node`` adds ``+NOT_RESPONDING`` to
  ``State=``, and ``spur health`` stars the node. A ``DOWN`` node the leader has not heard
  from since shows as ``down*``, which covers every node marked ``DOWN`` for not responding.
  Scripts that compare ``sinfo -h -o %t`` to ``down`` or ``idle`` must strip a trailing
  ``*``.
- **Mixed versions do not show the flag.** It is a new field in the node reply, so an
  ``sinfo`` or ``scontrol`` from an earlier release shows no ``*`` or ``+NOT_RESPONDING`` and
  lacks ``-d``, ``-r``, and ``-t no_respond``. A new client against an older controller
  shows no ``*`` either, and ``sinfo -d`` and ``-t no_respond`` match no node, because an
  older controller never sets the flag.

No configuration change is needed. The flag lives only in the leader's memory, so no Raft
entry is added and rolling back is safe; an older controller ignores
``max_stale_node_fraction``.

.. _requeued-run-upgrade-notes:

Stopping a requeued job's run on a recovered node
~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

When a node is marked Down after missing heartbeats, its jobs end ``NODE_FAIL``
and a job submitted with ``--requeue`` goes back to the queue, but the job's
nodes are not told to stop when they go Down. From this release, the controller stops that run when a
node heartbeats again, even while the job is still waiting in the queue. Before,
a node kept the run and its GPUs until the job ended or ran again, and refused
every job placed on those GPUs in the meantime.

Stopping the run on heartbeat needs both an upgraded controller and an upgraded
agent on that node, which reports the run it holds; with either side from an
earlier release, the old behavior stays. The recovery hold that keeps a returning
node ``DOWN`` until it reports a clean job list applies to earlier agents too: one
that still reports a job the controller ended is held, and drained at the cap if
that job does not stop. A node drained at the cap is admin-locked, with reason
``Kill task failed (JobId=...)`` or ``Agent job list unavailable``, and takes no work
until an operator runs ``scontrol update nodename=<node> state=resume``, so scripts that
watch ``sinfo -R`` or resume nodes automatically should expect these reasons. Only
upgraded agents report ``running_jobs_incomplete`` when they cannot list their jobs
in full, though. An earlier agent sends an empty list when its job map is busy,
which reads as clean, so its hold can end while an ended run is still going. A job
entry with run attempt ``0`` (an agent too old to report the run sends ``0`` for every
job) is judged like any other: it holds the node if the controller ended the job or
placed it on other nodes. The exception is a job back in the queue: its entry is
neither stopped (a cancel without an attempt could hit the job's next launch) nor held
for, so it reads as clean. An upgraded agent also stops the old run's
processes, including its ``srun`` steps, when the job is placed back on the same node,
which an earlier agent could miss for a run without a cgroup
(``[cgroup] enabled = false``, or ``spurd`` cannot create cgroups, for example when not
running as root).

Before accepting a replacement attempt, the agent fences every older attempt
it can discover in its tracked sessions, persisted session descriptors, and
``/sys/fs/cgroup/spur/job_<id>_<attempt>`` directories. This includes attempts
with reused step IDs after a restart and orphan cgroups without descriptors.
It kills old workloads and removes their complete cgroup trees, including the
parent job cgroup. Same or newer attempts and other jobs are left alone.
Batch launches and allocation registration are refused if an old cgroup cannot
be removed or an old session descriptor cannot be read; the old reservation is
not replaced. Step startup is serialized with this cleanup so an old step
cannot recreate a cgroup during replacement.
Completed steps keep their recorded exit status when a replacement reclaims
their retained sessions. An unreadable exit record also refuses replacement.

.. _kill-wait-upgrade-notes:

Kill waits and the time-limit completing state (``kill_wait_secs``, ``timeout_kill_wait_secs``)
~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

This release makes the wait between SIGTERM and SIGKILL configurable with two
settings. ``scheduler.kill_wait_secs`` (default ``5``) covers ``scancel``,
``scontrol requeue``, the final kill of a preemption, idle-fill reclaim,
reservation end, the stop of a finished batch script's other nodes and the other
graceful stops. ``scheduler.timeout_kill_wait_secs``
(default ``30``) covers the stops that end ``TIMEOUT``: the time limit and the
inactivity limit. Both changes apply to a ``spur.conf`` that is not edited, and
with the defaults most waits are the ones a job had before.
``scontrol show config`` prints both values in effect as ``KillWait`` and
``TimeoutKillWait`` (in seconds, floor applied); against a controller older than
this release it omits them rather than showing a misleading ``0``.

.. list-table::
   :header-rows: 1
   :widths: 22 26 26 26

   * - Behavior
     - Before
     - After
     - Effect
   * - ``scancel`` and the final preemption kill
     - SIGKILL 5 seconds after SIGTERM
     - SIGKILL up to ``kill_wait_secs`` (5 seconds) after SIGTERM; a job that
       exits on SIGTERM is gone as soon as it exits
     - Unchanged by default. Raise ``kill_wait_secs`` to give such jobs longer.
   * - A batch job at its time limit
     - Stayed ``RUNNING`` for 30 seconds after SIGTERM, then ended ``TIMEOUT``
       and was SIGKILLed
     - Moves to ``COMPLETING`` (``CG``) at once, waits up to
       ``timeout_kill_wait_secs`` (30 seconds), then ends ``TIMEOUT`` with
       reason ``TimeLimit``
     - ``squeue`` shows ``CG`` instead of ``R`` during the wait. The final state,
       reason, timing, and ``--requeue`` behavior are unchanged. The job also
       waits for its ``srun`` steps on the node, with the limits in the
       :ref:`kill wait note <kill-wait-steps-caveat>`.
       The kill is now the agent's, so a
       job on a hung or unreachable agent stays in ``CG`` for up to
       ``complete_wait_secs`` (300 seconds by default) before it ends ``TIMEOUT``,
       where the controller used to end it 30 seconds after SIGTERM.
   * - An idle interactive allocation reaped by ``inactive_limit_secs``
     - Stayed ``RUNNING`` for 30 seconds after SIGTERM, then ended ``TIMEOUT``
       and was SIGKILLed
     - Ends ``TIMEOUT`` once its ``srun`` steps have exited, spending up to
       the wait in ``COMPLETING`` if they do not stop on SIGTERM (:ref:`kill
       wait note <kill-wait-steps-caveat>`). Like the batch row above, it stays
       ``CG`` for up to ``complete_wait_secs`` on a hung or unreachable agent.
     - ``--requeue`` does not apply.
   * - A requeued job (requeue-mode preemption, ``scontrol requeue``)
     - Held out of the queue for ``2 x interval_secs + 3`` seconds (5 seconds
       with the default 1 second interval)
     - Held for the larger of that and ``kill_wait_secs``: still 5 seconds with
       the defaults
     - Unchanged by default. Raising ``kill_wait_secs`` raises the hold with it,
       so the job does not restart into its own old run's kill wait.
   * - An unsupervised ``srun`` step on cancel or at a time limit
     - SIGKILL after 2 seconds
     - SIGKILL after the full kill wait that applies: 5 seconds on cancel, 30
       at a time limit
     - A step that handles SIGTERM now has time to shut down cleanly, where a
       stop reaches it (:ref:`kill wait note <kill-wait-steps-caveat>`).

Keep ``complete_wait_secs`` above the floor described for it in
:doc:`/admin-guide/configuration` (the larger of the two waits plus the step
margin, ``[cgroup] cleanup_timeout_secs`` and the epilog bound). A node reports
only after the job is killed and its cgroup cleanup finishes, so a shorter
``complete_wait_secs`` force-finishes the job while healthy nodes are still
working, and every node that has not reported is drained. The controller logs a
warning on startup and on reconfigure. The warning uses the
``[cgroup] cleanup_timeout_secs`` in the controllers' ``spur.conf``, so set it
there to the largest value any node uses. ``kill_wait_secs`` and ``timeout_kill_wait_secs`` both accept
``0``-``65533``, and a value below 5 acts as 5. See
:doc:`/admin-guide/configuration` for the fields, including a
known issue with requeue: a requeued job frees its nodes while the old run is
still in its kill wait, so keep ``kill_wait_secs`` low if that matters with
requeue-mode preemption.

**Upgrade the leader last.** Every time limit and every inactivity-limit
expiry now writes a new Raft log entry, ``JobTimeLimitExpired``. A controller
that predates it cannot parse the entry and stops replicating until it is
upgraded, so the order in :ref:`upgrading-leader-last` applies, and a rollback
after the entry has been written is not supported: roll forward.

**Time-limited jobs during the rolling upgrade.** The controller sends the kill
wait with each cancel, and an agent that predates it ignores the value and
waits a fixed 5 seconds. Controllers are upgraded before agents, so a job that
reaches its time limit on a node that is not yet upgraded gets 5 seconds
between SIGTERM and SIGKILL instead of the 30 it had before, which can be too
short for a checkpoint. Upgrade the agents promptly, or drain the nodes still
on the old build before their jobs' limits arrive. Once a node is upgraded the
job gets the full ``timeout_kill_wait_secs``.

.. _preempt-grace-upgrade-notes:

Preemption grace time (``GraceTime``)
~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

This release makes the per-QOS ``GraceTime`` take effect and adds a per-partition
``GraceTime`` (see :ref:`preemption grace time <qos-preempt-grace>`). A victim's
grace is its QOS value if set, else the highest value among the partitions it runs
in, else ``0``. Nothing is set by default, so nothing changes until an administrator sets
one.

**Upgrade every controller before setting a partition ``GraceTime``.** The
partition's ``grace_time`` is a new field in the partition entries of the Raft
log and snapshots, including the entry that
``scontrol update partition GraceTime=`` writes. A controller that predates it ignores the field, so a
change applied while a follower is not upgraded is lost on that follower, which
would lack the grace if it became leader, until it replays from a new snapshot.
This is already required before setting a QOS ``GraceTime`` (see below).

**Upgrade the leader last.** The first preemption that starts a grace writes a
new Raft log entry, ``JobPreemptSignaled``. A controller that predates it
cannot parse the entry and stops replicating until it is upgraded, so the order
in :ref:`upgrading-leader-last` applies, and a rollback after the entry has been
written is not supported: roll forward. The entry is written only when a
``GraceTime`` greater than ``0`` is in use.

**Upgrade controllers and agents before setting ``GraceTime``.** A node whose
``spurd`` predates this release does not advertise the ``signal-job``
capability. A victim on such a node gets no grace and is preempted at once, and
the controller logs a warning naming the node, so setting ``GraceTime`` before
the agents are upgraded silently does nothing for jobs on those nodes.

**Kubernetes operator nodes get no grace.** Victims on nodes managed by
``spur-k8s`` are preempted at once whatever the QOS or partition ``GraceTime``.

The ``grace_time`` column is added to the QOS table automatically with
``ADD COLUMN IF NOT EXISTS``, and a controller that predates this release
ignores it.

Signals reach a step's task, not every process (behavior change)
~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

A signal other than SIGKILL, SIGSTOP and SIGCONT is now delivered
only to a step's task processes, as Slurm's ``proctrack/cgroup`` does when `SignalChildrenProcesses <https://slurm.schedmd.com/cgroup.conf.html>`_ in ``cgroup.conf`` is ``no`` (the default): each program ``srun`` launched, and the batch
script for the batch step. Processes a task starts itself no longer receive it
unless the task forwards it. SIGKILL, SIGSTOP and SIGCONT still reach every
process of the step. The signal also no longer goes to the *namespace launcher*,
the ``unshare``, ``nsenter`` or container parent that a batch script or ``srun``
step has on agents running as root, and every container job or step has on any
agent, so a launcher that died on SIGTERM no longer ends a step whose workload
runs on. See :ref:`which processes a stop signals <stop-signal-scope>` for the
full rule.

- **A program the batch script runs directly gets no SIGTERM.** On a time
  limit or ``scancel`` it is killed with SIGKILL as soon as its task exits (at the
  latest at the end of the kill wait), and so are a rank's own children, when the
  step's task exits (for a multi-rank or labelled step, its wrapper, once the last
  rank has exited). On an
  agent not running as root a batch script with no trap dies at the SIGTERM, so its
  direct program is killed when the job's teardown on that node runs: at once if no
  ``srun`` step is still running there, otherwise once those steps have ended (at
  the latest the kill wait plus 5 seconds). Launch it with ``srun``, or run it in the background and forward the
  signal from a ``trap`` followed by ``wait`` (bash runs a trap only after a
  foreground command returns, so a ``trap`` before a foreground program forwards
  nothing); the working pattern is in
  :ref:`which processes a stop signals <stop-signal-scope>`. With ``exec``, the
  program must handle SIGTERM itself on root agents and in containers. The
  ``srun`` client inside a batch script is no longer signalled by a job stop, so a
  foreground ``srun`` keeps waiting and its step keeps its kill wait.
- **In an interactive step (``srun --pty``), a program run from the shell gets
  no SIGTERM on a stop**, only the SIGKILL: the task is the shell, which ignores
  SIGTERM. Without cgroup enforcement it gets neither, because it runs in its own
  job-control process group, and it can outlive the job.
- **Without cgroup enforcement, a step's leftover processes are killed when its
  task ends.** On a node with cgroups disabled, or an agent not running as root
  without a delegated cgroup, the step's process group is killed with SIGKILL when its task
  ends. A process that left the group (``setsid``, ``setpgid``), or was forked into
  it only after every process that was in it at the task's exit had ended, or while the kill
  runs (a group that keeps forking can outlast its bounded passes), can still outlive
  the job.
- **On agents running as root, and in container jobs on any agent, a batch
  script with no ``trap`` ignores SIGTERM** and carries on with its next command
  until it ends or the SIGKILL arrives. The script is PID 1 of its PID namespace, so a
  job with no ``srun`` steps and no ``trap`` runs until the SIGKILL at the end of
  the kill wait: ``scancel`` or a time limit of such a job now takes the full
  wait.
  ``scancel`` uses ``scheduler.kill_wait_secs`` (5 seconds by default) and a time
  or inactivity limit uses ``scheduler.timeout_kill_wait_secs`` (30 seconds by
  default); both have a 5 second floor. An administrator can lower
  ``timeout_kill_wait_secs`` to shorten the wait, at the cost of shortening every
  job's window to react to SIGTERM (see :doc:`/admin-guide/configuration`). For
  one job, a ``trap`` in the script, or running the work through ``srun``, avoids
  the wait.
- **A step that traps SIGTERM keeps its grace and kill wait.** This now holds
  for steps with several tasks per node, labelled output (``srun -l``) and
  ``--mpi``: the generated wrapper forwards SIGTERM, SIGINT, SIGHUP, SIGQUIT,
  SIGUSR1 and SIGUSR2 to every rank and waits for all of them. Labelled lines are
  written as they are produced, so lines printed before the final SIGKILL are
  kept. A failed rank now fails its step: the step exits with
  the highest rank status (``128+N`` for a rank killed by signal N). Each rank is
  signalled once per signal the wrapper receives, except that a signal arriving as
  a rank starts can end that rank or be lost. A rank program without a SIGINT or
  SIGQUIT handler ends on the forwarded signal; a rank that is a shell script
  waiting on a foreground command is not ended by either while that command
  runs.
- **A stop waits for the node's steps.** During a stop with a kill wait, a node
  keeps each step's full wait even when the job's own process there ends first
  (the placeholder on a ``batch-host`` job's other nodes, a batch script that
  exits on SIGTERM, a standalone ``srun`` or ``salloc`` allocation), except in a
  batch job with ``--container-image`` (see the limits below). The job's supervisor waits for the node's steps
  for up to the kill wait plus 5 seconds, so a job can stay ``COMPLETING`` for up
  to the kill wait plus 5 seconds, plus cleanup and the epilog, and a preemptor
  starts later. An idle allocation reaped for inactivity now ends ``TIMEOUT``
  after its steps exit, not within a moment of the SIGTERM.
- **The default ``complete_wait_secs`` floor is 226.** The floor now includes
  the 5 second margin (see ``complete_wait_secs`` in :doc:`/admin-guide/configuration`). A
  ``complete_wait_secs`` at or below it logs a warning at startup and on
  reconfigure; it does not stop the controller from starting.
- **A container command without a SIGTERM handler runs until the SIGKILL.** In a
  container that is created fresh, the first process is PID 1 of its PID namespace
  (the command, or the generated wrapper of a multi-task, labelled or ``--mpi``
  step, which forwards signals to its ranks), so a command ignores a signal it has
  no handler for. It used to end when SIGTERM killed
  the waiting parent, with signal 15; it now ends at the SIGKILL, with signal 9,
  as under ``docker stop``. This applies to rootless agents too. A step joins its
  job's container through ``nsenter`` on every node where the job runs a process
  in it (every node of a batch job: the script under ``all-nodes``, the
  placeholder under ``batch-host``); there it is not PID 1, so a SIGTERM it does
  not trap ends it as usual. A step creates a container of its own, with its
  command as PID 1, only where the job has no container process: the nodes of a
  standalone ``srun`` or ``salloc`` allocation, or a batch job without an image.
- **The fix needs upgraded agents.** A job or ``srun`` step launched before its
  node's agent was upgraded keeps the old behavior until it ends, because its
  supervisor keeps running through the upgrade. A step launched after the upgrade
  inside such a job gets its grace, but a stop still ends it at once: the job's
  older supervisor reaps the whole job right away, which ends the new step.

Known limits that remain, all on the kill-wait and grace paths:

- In a batch job with ``--container-image``, steps share the job's PID namespace on every
  node, on any agent, and end when the job's process there exits. On a
  ``batch-host`` job's other nodes that process is the placeholder, which exits at
  the stop's first SIGTERM, so those steps get no kill wait.
- On agents running as root, steps on the node that runs the batch script end when
  the script exits, because they share its PID namespace, so they lose the rest of
  their kill wait if the script exits first.
- During a stop the agent tells a job's supervisors to stop one after another, the
  batch supervisor last. If a step ends immediately and that makes the batch script
  exit before the agent has reached the batch supervisor, that supervisor does not
  yet know a stop is in progress, skips its wait for sibling steps and tears the job
  down, so another step on that node that is still reacting to SIGTERM loses the
  rest of its kill wait. This needs a job with more than one step on the node.
- On agents running as root, a single-task step without ``-l`` or ``--mpi`` and
  with no SIGTERM handler is PID 1 and ignores SIGTERM until the SIGKILL when it
  runs outside the job's namespace: on the other nodes of a ``batch-host`` job, in
  a standalone ``srun``, and in the steps of an ``salloc`` allocation. A labelled
  or ``--mpi`` single-task step runs behind a wrapper that stays PID 1 and
  forwards the signal, so it reacts.
- A freshly created container's command is PID 1 and, without a SIGTERM handler,
  runs until the SIGKILL.
- With cgroups, ``scontrol suspend`` stops a snapshot of the step's processes, so a
  process in the middle of ``fork`` can escape a suspend.
- The ``scancel -b`` and ``--full`` signal scopes are not supported.
- On agents running as root and in containers, a signal sent in the first moments
  of a step, before its program has started, can be dropped.
- ``scancel -s`` (``--signal``) does not deliver its signal: the controller cancels
  the job as a plain ``scancel`` does, with SIGTERM and then SIGKILL after the
  kill wait, whatever signal was named, and records the signal only in its audit
  entry. Delivering the named signal is not part of this release.

Preemption handoff
~~~~~~~~~~~~~~~~~~

Cancel and requeue preemption now hold the nodes they free for the job that
triggered the eviction, so other pending jobs no longer take them in the gap
(see :doc:`../admin-guide/configuration`). No configuration change is needed
and no new Raft entry type is added: the requeue entry gains an optional
``handoff`` field that a controller predating it ignores.

During a rolling upgrade a controller that predates this release does not hold
the nodes, so the protection applies only once the leader runs the new build.
Victim selection also counts nodes that a draining job has already released,
which changes ordinary preemption as well.

.. _upgrading-partition-resource-limits:

Partition resource limits
~~~~~~~~~~~~~~~~~~~~~~~~~

This release adds per-partition resource caps and memory limits (see
:doc:`/admin-guide/partition-resource-limits`). Existing ``spur.conf`` files
behave as before: with no limit set, nothing changes, and
``enforce_part_limits`` keeps its meaning for wall time.

Jobs already running when you upgrade have no recorded partition. Once a cap
is set, each one is charged to the highest-``priority_tier`` partition it
requested, which is the partition it ran in unless it listed several.

.. warning::

   **Upgrade every controller replica before you configure any cap or memory
   knob**, whether in ``spur.conf``, with ``scontrol``, or through the API.
   An older replica ignores the new fields, so it diverges from the leader:

   - It schedules without the caps if it becomes leader.
   - It ignores the adjusted request a ``def_mem_*`` or ``max_mem_*`` knob
     records when a job starts, so its copy of the job keeps the original
     CPU and memory request.
   - It cannot load a Raft snapshot holding a job blocked by a cap, whose
     ``PartitionTresLimit`` pending reason it does not know, either on
     restart or when the leader sends one to catch it up.

**Rolling back.** Once a cap has blocked a job, a controller from an earlier
release cannot load the snapshot. To downgrade:

#. Remove every cap and memory knob (``spur.conf`` plus ``scontrol
   reconfigure``, or ``scontrol update``).
#. Wait until no job carries the ``PartitionTresLimit`` reason. A job keeps
   its last pending reason after it ends, so this includes finished jobs:
   wait until no pending job shows the reason, then at least
   ``controller.terminal_job_retention_secs`` (default one hour) more, so
   finished jobs that had it are evicted.
#. Wait for a new Raft snapshot: on every controller,
   ``<state_dir>/raft/snapshot.json`` must be newer than the end of the
   previous step. A snapshot is taken every 5000 Raft log entries, so on a
   quiet cluster this can take a while; job submissions and completions
   move it along.
#. Downgrade the controllers.

.. _upgrading-node-names:

Configured node list (``admission.node_names``)
~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

This release adds the optional ``[admission] node_names`` list (see
:ref:`configured-node-list`). Only ``scontrol reconfigure`` writes its new Raft
log entry, ``NodeInventoryUpdate``, and only when the list in the edited file
differs from the saved one, or when no list is saved yet and the file the
controller started with has one. A removed field counts as no list. Every
``scontrol reconfigure`` first waits for earlier Raft writes to apply, so on a
heavily loaded controller it can fail with a timeout; rerun it.

**Upgrade every controller before running scontrol reconfigure with a list.** A
controller that predates ``NodeInventoryUpdate`` cannot parse it and stops
replicating until it is upgraded, and it ignores the list in a snapshot. If the
controllers that predate it are a majority, the entry cannot commit and every
later write stalls. Adding ``node_names`` to the file during a rolling upgrade is
safe only until the next ``scontrol reconfigure``, even one made for a partition
change, so add the field after every controller is upgraded. Restarts and agent
registrations never write it. A rollback after the entry has been written is not
supported because older controllers cannot replay it: roll forward.

.. _upgrading-script-placement:

Batch script placement (``script_placement``)
~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

This release adds ``sbatch --script-placement`` and the ``[controller]
script_placement`` default (see :ref:`submit-script-placement`). Until a job asks for
a placement or a default is set, every job runs its script where it did before,
whatever release each controller, agent, and client runs. Placement itself adds no
new Raft entry type: the entries it touches only gain optional fields. The same
release does add one for batch scripts that run on every node, which ordinary
multi-node jobs write with no placement configured, so its upgrade order applies to
every cluster (see :ref:`upgrading-per-node-runs`).

**Upgrade every controller before using a placement**: before setting the
``[controller]`` default, and before users get an ``sbatch`` that accepts
``--script-placement``. A controller that predates this release ignores the new
fields in requests, Raft log entries, and snapshots, and places the script by the
text scan that ``auto`` uses:

- A job submitted through it loses its placement, even when it only forwards the
  request to an upgraded leader.
- If it becomes leader before such a job starts, the script runs where the scan
  says, so a script whose ``srun`` or ``mpirun`` is hidden in another script runs on every node.
- If it becomes leader while a ``batch-host`` job runs, it stops the job's other
  nodes when the script exits only if the script itself calls ``srun``,
  ``mpirun``, or ``mpiexec``. Otherwise the job stays ``COMPLETING`` for
  ``scheduler.complete_wait_secs`` (default 300 seconds), then ends ``FAILED``,
  and those nodes are drained until an administrator resumes them. An
  ``all-nodes`` job whose script calls ``srun`` has the reverse problem: the first
  copy to finish stops the others.

Jobs that used a placement during the upgrade can stay affected after it: a
controller upgraded partway through restarts from the snapshot it wrote before its
upgrade, which lacks their placement.

**Upgrade agents before relying on a placement.** A node whose ``spurd`` predates
this release places the script by the text scan. The scheduler keeps a job off such
nodes when the scan would launch it differently, which only happens for a
multi-node or ``--mpi=pmix`` job. Such a job waits until enough upgraded nodes are
free, including any node it names with ``--nodelist``. Every other job still runs
on any node.

.. _upgrading-k8s-batch-jobs:

Batch jobs and Kubernetes operator nodes
~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

Nodes managed by the Kubernetes operator launch only SpurJobs, so a batch job
placed on one was refused at launch. The scheduler no longer offers them to batch
jobs: in a partition that mixes them with native nodes, a batch job runs on the
native nodes, or waits with a reason when there are too few. ``sbatch`` now
rejects a ``--nodelist`` that leaves too few native nodes, so scripts that pin
batch jobs to operator nodes fail at submit; submit that work as a SpurJob instead.
SpurJobs are unaffected.

.. _upgrading-reservation-partition:

Reservation partitions (``PartitionName=``)
~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

``scontrol create ReservationName=... PartitionName=...`` now binds the
reservation to the partition instead of failing with
``specify only one of PartitionName= or ReservationName=``
(see :doc:`/admin-guide/reservations`).
Existing reservations replay unchanged with no partition.

The CLI refuses a reservation partition unless the controller advertises the
``reservation-partition`` capability, so an older controller never silently
creates an unbound reservation. Upgrade every controller replica before
creating partition-bound reservations: an older replica that applies the create
drops the partition from its copy.

.. _upgrading-per-node-runs:

Batch scripts that run on every node
~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

This release changes how a job ends when its script runs on every node, which
includes an ``auto`` job whose script does not call ``srun``, ``mpirun``, or
``mpiexec`` (see :ref:`submit-script-placement`). A copy that exits cleanly now
leaves the job running, its node still allocated to the job until the job ends,
and the first copy that fails ends the job with its exit code. When the job ends,
a step still running on a finished copy's node is stopped, and the job stays
``COMPLETING`` until it exits. No configuration change is needed.

**Upgrade the leader last.** When a job's script runs on more than one node, each
copy that exits while the job is still running writes a new Raft log entry,
``JobCopyExited``. A controller that predates it
cannot parse the entry and stops replicating until it is upgraded, so the order
in :ref:`upgrading-leader-last` applies, and a rollback after the entry has been
written is not supported: roll forward. A Raft snapshot taken while such a job
has a finished copy's node still allocated, or has had a copy fail, is refused by
an older controller in the same way, so a follower that needs a snapshot to catch
up also stays stalled until it is upgraded.

Until the leader runs this release, such a job still ends when its first copy
exits: it moves to ``COMPLETING``, then after ``scheduler.complete_wait_secs``
fails and drains the nodes still running a copy. Its outcome is taken from the
first node alone. Every controller applies these older entries the same way, so
controllers on different releases never disagree about a job.

RDMA device access on AI NIC nodes (``constrain_rdma_devices``)
~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

Spur now discovers AMD Pollara AI NICs and schedules them per job
(:doc:`/admin-guide/ai-nics`). On a node that hands out RDMA devices per job, a
job can open those devices only if they are allocated to it. This covers a node
with Pollara NICs and ``auto_detect`` on, and a node with a ``[[devices.gres]]``
entry whose files are under ``/dev/infiniband/``. RDMA nodes Spur does not
allocate, such as ``rdma_cm`` or another vendor's HCA, stay open.

**Effect:** a job on such a node that uses those NICs without requesting them,
for example MPI over verbs, now fails to open their ``/dev/infiniband/uverbsN``
with ``EPERM``. Add a NIC request of the kind ``scontrol show node`` lists under
``Gres``: ``--gres=nic:N`` for physical functions, ``--gres=vnic:N`` for virtual
functions. A ``nic`` request never matches a node that has only virtual
functions. To keep RDMA open to every job, as before:

.. code-block:: toml

   [cgroup]
   constrain_rdma_devices = false

A job that uses NCCL or RCCL may not fail at all: when it cannot open the
verbs device, NCCL and RCCL can silently fall back to TCP sockets, which is
much slower. Check job logs on NIC nodes after the upgrade.

Other nodes are not affected. Jobs already running when ``spurd`` is upgraded
keep the access they started with, so until they end they can still reach
NICs the scheduler now allocates to new jobs. Drain NIC nodes before upgrading
``spurd``, or requeue those jobs, if a NIC must not be shared.

NICs for srun steps (behavior change)
~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

An ``srun`` step inside an allocation now gets NICs the way Slurm gives a step
GRES (:ref:`step-nics`): a step that names a GPU or NIC kind gets only the GPU
and NIC kinds it names. Other ``--gres`` kinds stay shared.

**Effect:** inside a job that holds NICs, a step that asks only for GPUs
(``srun --gpus=N``, ``--gres=gpu:N``) gets **no NICs**: its ``NCCL_IB_HCA`` and
``PCIDEVICE_AMD_COM_*`` are unset, and opening the ``uverbsN`` of a NIC fails
with ``EPERM`` (unless ``constrain_rdma_devices = false``, which leaves the
device nodes open). NCCL and RCCL may then fall back to TCP sockets without
failing. Add the NICs to the step's request, for example
``srun --gpus=4 --gres=nic:4``. A step that names no device, or only CPUs and
memory, still gets every NIC of its job.

Upgrade every controller and agent before relying on per-step NICs. ``srun``
refuses a step that names NICs against an older controller, and the controller
refuses one on a node whose ``spurd`` is older ("upgrade spurd on <node>"). While
versions are mixed:

- The change takes effect per node, as its ``spurd`` is upgraded. On an older
  ``spurd`` a GPU-only step keeps every NIC of its job, as before, so a
  multi-node GPU-only step that spans both gets no NICs on upgraded nodes and
  every NIC on older ones.
- An older ``srun`` (for example on a login node not yet upgraded) does not send
  ``--gres=nic:N`` for a step, so ``srun --gpus=4 --gres=nic:4`` runs as a
  GPU-only step and gets no NICs on an upgraded node, without an error.
- A step already running when ``spurd`` is upgraded keeps the NICs it started
  with.

Generic device inventory
~~~~~~~~~~~~~~~~~~~~~~~~

Node inventory now lists every allocatable device, of every kind, in
``ResourceSet.devices`` (``gres_name``, ``device_type``, ``stable_id``,
``index``, ``topology``, ``numa_node``, ``affinity_cpus``). GPUs are entries with ``gres_name = "gpu"``.

* **Deprecated: ``ResourceSet.gpus``, ``GpuResource`` and ``GpuLinkType``.** The gRPC API still
  fills the GPU-only ``gpus`` list for this release, so existing clients keep
  working, but it will be removed in a future release. Read ``devices``.
  ``GpuResource.peer_gpus`` is now always empty and ``link_type`` always PCIe,
  whatever the GPUs' real links: an ``XGMI`` node reports PCIe, so treat both as
  unknown. ``memory_mb`` is derived from the device's VRAM
  (``topology.vram_bytes``).
* **Deprecated: ``RegisterJobAllocationRequest.gpu_devices``.** Still filled
  for this release; read ``allocated``.
* **Raft log and snapshots.** A controller reads node inventories written by
  earlier releases, and keeps writing the old ``gpus`` list next to
  ``devices``, so you can roll back to the previous release.
* **Agent state files.** An upgraded ``spurd`` reads the
  ``inventory-baseline.json`` and ``inventory-fences.json`` an earlier release
  wrote, and writes both in a shape an older ``spurd`` reads, so a rollback
  keeps withholding repartitioned GPUs. Supervisors of running jobs keep
  working across the upgrade and a rollback: their state still records the
  job's GPUs in the old form.
* **Node GRES output is aggregated.** ``Gres=`` in ``scontrol show node`` and
  ``%G`` in ``sinfo`` print one ``name[:type]:count`` entry per name and type:
  GPUs first in inventory order, then other device kinds by name, then
  countable pools. ``gpu:mi300x:8`` replaces eight ``gpu:mi300x:1`` entries,
  and a node with only countable pools no longer shows ``(null)``. Scripts that
  count entries must read the count.
* **Exclusive jobs take every device.** An ``--exclusive`` job is allocated
  every device of every kind on its node, not only the GPUs. A node holding a
  device id its inventory no longer reports offers no exclusive placement until
  the job holding it ends. On a node with NICs, an exclusive job holds every
  NIC, so jobs that need NICs wait for it.
* **Kubernetes GPU lines.** On a Kubernetes node with
  ``spur.amd.com/gpu-memory-mb`` set, ``scontrol show node`` prints one
  ``GPUDevice=`` line per GPU, with only its type and VRAM known.
* **File-backed GRES of any kind are schedulable.** A ``[[devices.gres]]``
  entry with ``file`` and a name other than ``gpu`` was never reported, so jobs
  requesting it could not run. It is now reported, allocated per device, and
  injected like a GPU.
* **Every injectable CDI kind is schedulable.** A node reports the devices of
  every CDI kind it can inject, including kinds from your own specs under
  ``/etc/cdi`` or ``/var/run/cdi``, and jobs can request them as GRES. An
  ``--exclusive`` job is allocated and injected with all of them.
* **Count-only pools named like discovered devices are ignored.** On a node
  where Spur reports a kind by device (for example NICs it discovers), a
  count-only ``[[devices.gres]]`` entry with the same name is ignored, with a
  warning whenever the set of ignored entries changes. Remove such ``nic`` and
  ``vnic`` entries from ``spur.conf``. A count-only ``gpu`` entry is always
  ignored: GPUs are only scheduled by device. Once ``spurd`` has handed a kind
  out by device, it keeps doing so until it restarts: if every device of that
  kind disappears, the node reports none and jobs that request it pend instead
  of falling back to the count-only entry. A restart of ``spurd`` re-evaluates
  this.
* **Per-GPU CPU placement is carried by every device.** A device's NUMA node
  and its ``cores=`` CPUs are reported on the generic ``Device`` (gRPC fields
  ``numa_node`` and ``affinity_cpus``) and still written to the legacy
  ``GpuResource``, so reserved cores per GPU keep working while controllers and
  agents of both versions run. Only GPUs reserve cores; NIC-only jobs use the
  general pool. Set ``restricted_cores_per_gpu`` or ``def_cpu_per_gpu`` only
  after every controller and agent is upgraded; see
  :ref:`gpu-cores-upgrade-notes`.
* **Rollback order.** Roll back the agents on nodes with NICs or other non-GPU
  devices before the controllers, or drain those nodes first. An older
  controller does not see those devices, so it cannot allocate them, and the
  upgraded agent keeps ignoring count-only ``[[devices.gres]]`` entries of the
  same name, so jobs that request them pend. On a node with Pollara NICs the
  upgraded agent also keeps withholding their RDMA devices from jobs that were
  not allocated them: such jobs fail to open them with ``EPERM``, or NCCL and
  RCCL silently fall back to TCP. An older agent ignores allocations
  of device kinds other than GPUs, so a job allocated NICs before the rollback
  keeps running without them claimed on the node. If the older agent
  rewrites a running job's state, which it does when GPU ids change, the job's
  NICs and its RDMA restriction are dropped from it: after rolling forward,
  other jobs can still be allocated those NICs and the job's later steps can
  open every RDMA device. After the controllers are rolled back, restart each
  older agent once: an agent that registered with an upgraded controller lost
  its count-only pools of any kind that controller hands out by device (such
  as ``vnic``), and the older controller only sees them again once the agent
  registers with it. Until then, jobs that request those pools pend.
  Upgrade in the opposite order: controllers first.
* **No longer used.** The ``spur.amd.com/gpu-link`` Kubernetes node label and
  the ``links`` field of ``[[devices.gres]]`` are accepted but have no effect;
  both only fed ``peer_gpus`` and ``link_type``. The
  ``spur.amd.com/memory-mb``, ``spur.amd.com/links`` and
  ``spur.amd.com/link-type`` CDI annotations are still written, so an older
  agent reads them, but are not read.

Node epilog after a failed launch
~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

The node ``epilog`` now also runs when a launch fails after the node
``prolog`` ran but before the job's supervisor started, before the agent
reports the failure. Before, nothing undid the prolog for such a job, so
whatever it wrote, such as the exporter label files in
:doc:`/admin-guide/dme-integration`, stayed on the node. An epilog that
assumes the job ran, for example one that reads the job's output, now also
sees jobs that never started. It gets the same environment as the prolog.
The job's resources on the node stay held until it exits, even if the job is
cancelled meanwhile; if it fails, they stay held until the controller has
drained the node, and the node refuses new work until then.

When an ``epilog`` is configured, the agent keeps this obligation in
``launch-holds/`` under its state directory, from the moment the ``prolog``
starts. If ``spurd`` restarts before the job's supervisor started or the
``epilog`` finished, the new agent holds the job's resources again before it
serves, kills a ``prolog`` or ``epilog`` the old agent left running, and runs
the ``epilog``, again if it had already started. An interrupted ``epilog``
therefore can run twice for one job, so it must be safe to repeat. If the
``epilog`` had already failed, or the job's resources cannot be held again, the
new agent asks the controller to drain the node instead, and refuses new work
until it does. The node ``prolog`` now runs in its
own process group, and sees ``SPUR_HOOK_GROUP_TOKEN`` as the ``epilog`` does.

A launch that fails after the supervisor started, and a supervisor the agent
loses, still do not run the node ``epilog``.

.. _upgrading-history-window:

Job history time window (``sacct -S``/``-E``)
~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

``sacct -S``/``-E`` now list every job active at any point in the window, as in
Slurm: a job still running or ended at or after ``-S``, and submitted before
``-E``. Before, they listed the jobs that started inside the window. Three
kinds of job are listed now that were left out:

- a job that began before ``-S`` and was still running at ``-S``;
- a job submitted before ``-E`` that started after it;
- a job cancelled before it started, which has no start time.

A job is therefore listed in every window between its submission and its end,
each time with its whole ``Elapsed``. A script that adds up ``Elapsed`` over
consecutive windows, for example one report per day, now counts a job once per
window, where it used to count it once, on the day it started.

``-S`` later than ``-E`` is now an error, as in Slurm. Before, it printed no
jobs.

The controller that answers ``sacct`` applies the rule. Until every controller
is upgraded, the same command lists different jobs depending on which
controller it reaches. A client that calls ``GetJobHistory`` itself gets the
same rule: ``start_after`` later than ``start_before`` is ``INVALID_ARGUMENT``,
and ``selected_by_overlap`` in the response tells which rule answered.

The first upgraded controller adds an index on the end time of the job records
when it starts. Until the index is built, which takes longer the more job
history there is, that controller answers accounting requests as unavailable
and job start and end records wait. A record that waits longer than about 30
seconds is written by a later reconcile pass, except the end of a job that
never started, which is then missing from job history.

The index serves a window that starts recently. A window that ends long ago
and matches fewer jobs than ``--limit`` reads all the history before ``-E``, so
it can be slower than it was.

Rolling back needs no database change: an older controller leaves the index in
place and lists the jobs that started inside the window again.

Maximum time limit
~~~~~~~~~~~~~~~~~~

A job's time limit can be at most 35791394 minutes (about 68 years). A longer
one is refused at submission and by ``scontrol update``, and a SpurJob that asks
for one fails. A script that uses a huge ``--time`` to mean "no limit" can pass
``--time=35791394`` to keep that effect. ``--time=UNLIMITED`` asks for no limit, so
the job gets the default one where the partition, the cluster or a QOS sets it
(:ref:`maxwall-default`).

Jobs already queued or running with a longer limit are kept, with the limit
shortened to the maximum. A limit that a job takes from a partition, QOS or
cluster default is shortened in the same way.

``sbatch``, ``srun``, ``salloc`` and the REST API now also refuse a time limit
that they cannot read, such as ``--time="1 hour"`` or an empty ``--time=``. They
used to ignore it, so the job ran with the default limit or without one. A SpurJob
fails in the same way if its ``timeLimit`` is not a duration such as ``4h`` or
``1h30m``: ``4:00:00`` was ignored before.

See Also
--------

- :doc:`ansible`
- :doc:`uninstalling`
- :doc:`/admin-guide/configuration`
