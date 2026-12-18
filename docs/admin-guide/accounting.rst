Accounting, Accounts, Users, and QOS
====================================

Accounting tracks cluster usage and enforces resource limits. It is enabled by
setting ``[accounting] database_url`` (a PostgreSQL DSN) in ``spur.conf``; when
that key is empty, accounting is off and no limits are applied. All accounting
management goes through ``sacctmgr``, which talks to the controller on port 6817.
Point it at a non-default controller with ``--controller <url>`` or the
``SPUR_CONTROLLER_ADDR`` environment variable (default
``http://localhost:6817``). See :doc:`configuration` for the full
``[accounting]`` block.

.. note::

   ``sacctmgr`` is the Slurm-compatible name and is reachable directly or as
   ``spur accounts``. ``scontrol`` is likewise reachable as ``spur control``.
   This page uses the Slurm-compatible names throughout, since Spur mirrors
   Slurm's accounting model.

Concepts
--------

Spur uses Slurm's accounting model. Learn the entities in dependency order —
each builds on the one before it:

- **Cluster** — the top of the hierarchy. A Spur deployment is one cluster,
  named by ``cluster_name`` in ``spur.conf``. You do not create clusters with
  ``sacctmgr``; the cluster already exists once the controller is running.
- **Account** — a group that owns usage and limits (a project, team, or lab).
  Accounts form a tree: an account may have a **parent** account, and limits and
  fairshare flow down the hierarchy. An account may carry a QOS allow-list and a
  default QOS. Both travel down the tree: a child account and a user who set
  nothing of their own use the nearest parent's. ``qos=`` on a lower account or
  on a user replaces that inherited list. ``qos+=`` adds a name and ``qos-=``
  removes one, and a later change to the parent still flows through.
- **User** — a person who submits jobs. A user is attached to one or more
  accounts.
- **Association** — the tuple ``(cluster, account, user, partition)`` that binds
  a user to an account. Per-association limits and the QOS allow-list are carried
  on the association. Associations are created **implicitly** by
  ``sacctmgr add user`` — there is no standalone ``add association``.
- **QOS** (Quality of Service) — a named policy with its own priority,
  preemption behavior, and limits. A job runs under exactly one QOS (or none).
  QOS limits layer on top of association limits.
- **Limits / TRES** — the caps themselves. **TRES** (Trackable RESources) are
  the countable quantities — CPU, memory, GPUs, nodes — that limits are
  expressed against.

The term **association** is used throughout this page to mean the
``(cluster, account, user, partition)`` tuple defined above.

.. _limit-values:

Limit values
~~~~~~~~~~~~~

Numeric limits (job counts, wall time) share one convention throughout this
page:

- **Unset / omitted** — on ``add``, any limit you do not name defaults to no
  limit. On ``modify``, an omitted field is left unchanged (partial patch); only
  the fields you name are written. To lift an existing cap on ``modify``, set it
  to ``-1`` explicitly rather than omitting it.
- ``-1`` — clears a limit back to "no limit". Use it on ``modify`` to lift a cap.
- ``0`` — a literal value meaning **block all**: a ``maxsubmitjobs=0`` rejects
  every submission for that association (likewise ``grpsubmitjobs=0`` for the
  whole account). ``maxwall=0`` likewise blocks every job, including one that
  requests no wall time. ``0`` does **not** mean "no limit"; use ``-1`` to lift
  it.

``show`` renders an unset limit as a blank cell and a literal ``0`` as ``0``.

The ``0`` rule above covers job counts and wall time. A ``0`` inside a TRES
value behaves differently — see :ref:`tres-zero-dimension`.

Limit changes are not instant: the controller reads accounting and QOS limits
from a cache that refreshes every ``fairshare_refresh_secs`` (default 300s,
floored at 10s), so a ``sacctmgr modify`` can take up to one refresh interval
to affect new submissions.

Enabling accounting
-------------------

Accounting is configured in the ``[accounting]`` block of ``spur.conf``. It is
disabled until ``database_url`` names a reachable PostgreSQL database.

.. code-block:: toml

   [accounting]
   database_url = "postgresql://spur:spur@localhost/spur"
   default_qos = "normal"
   require_qos = false
   require_association = false
   fairshare_refresh_secs = 300
   grp_wall_window_days = 14

``database_url``
   PostgreSQL DSN for the accounting store. A non-empty value enables accounting
   and serves the ``SlurmAccounting`` API on port 6817. Empty disables accounting
   entirely.

   :Default: ``""`` (accounting off)

``default_qos``
   Cluster-wide fallback QOS applied at submit when a job otherwise resolves to
   no QOS. Mirrors Slurm's fallback QOS (its built-in ``normal``). Must name an
   existing QOS. An association with a QOS list only gets it when the list
   includes it (see `How a job's QOS is resolved`_).

   :Default: ``""`` (no fallback)

``require_qos``
   Reject at submit any job that resolves to no QOS. Mirrors Slurm's
   ``AccountingStorageEnforce=qos``.

   :Default: ``false``

``require_association``
   Reject at submit any job whose user resolves to no account — a submission
   with no ``--account`` and no default account on file. This check is
   unconditional, like ``require_qos``: it applies even before accounting has
   finished loading, so enabling it without accounting fully configured
   rejects every such submission. Mirrors Slurm's
   ``AccountingStorageEnforce=associations``. A submission naming an account
   the user is not associated with is rejected regardless of this setting,
   once the association cache has loaded.

   :Default: ``false``

``fairshare_refresh_secs``
   How often, in seconds, to refresh the fairshare and QOS caches from the
   database.

   :Default: ``300``

``grp_wall_window_days``
   Trailing window over which a QOS's wall-clock consumption is measured for
   ``grpwall``. Independent of ``scheduler.fairshare_halflife_days``; see
   `Group wall-clock budgets (GrpWall)`_.

   :Default: ``14``

.. warning::

   A ``default_qos`` that does not name an existing QOS is a hard error at submit
   time. Create the QOS first (see `QOS`_), then set ``default_qos``.

Managing accounts
-----------------

An account groups usage and limits. Create accounts with ``sacctmgr add
account``; the equivalent Slurm command is ``sacctmgr add account``.

Create a top-level account
~~~~~~~~~~~~~~~~~~~~~~~~~~~~

.. code-block:: bash

   sacctmgr add account name=research description="Research group" organization=science fairshare=100

Create a child account (hierarchy)
~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

Build the account tree with ``parent=``. An account with no parent renders as a
child of ``root``, and ``parent=root`` means the same as no parent unless you
created an account named ``root``. Any other parent must already exist, and an
account cannot be moved under one of its own sub-accounts. Running ``add
account`` again for an existing account without ``parent=`` keeps its current
parent; use ``modify account ... set parent=`` to move it.

.. code-block:: bash

   sacctmgr add account name=ml parent=research fairshare=50 grptres=gres/gpu=16

Modify an account
~~~~~~~~~~~~~~~~~~

.. code-block:: bash

   sacctmgr modify account ml set fairshare=80 qos=highprio,normal

Delete an account
~~~~~~~~~~~~~~~~~~

.. code-block:: bash

   sacctmgr delete account name=ml

An account that still has sub-accounts cannot be deleted: they would lose the
QOS list and default they inherit from it. Delete them, or move them under
another parent, first. An account that still has users cannot be deleted
either; the error names them. Remove each one with ``sacctmgr delete user
name=<user> account=<account>`` first.

Show accounts
~~~~~~~~~~~~~~

.. code-block:: bash

   sacctmgr show account

The default columns leave out the account's QOS allow-list and default QOS.
Add them with ``format=Account,DefQOS,QOS`` or ``--long``, or read them from
the account row of ``sacctmgr show association`` (see `Show associations`_).
Both columns show the evaluated values, including what the account inherits
from its parents.

With ``private_data = ["accounts"]``, a User sees an account only when they
coordinate it. A user who coordinates nothing is denied once the association
cache has loaded. While the cache is still loading, the call is unavailable
(see :ref:`private-data`).

.. code-block:: bash

   sacctmgr add coordinator account=ml names=alice

``names=`` takes one user or a comma-separated list. The user must already
exist. ``delete coordinator`` uses the same keys. ``show coordinator`` lists
the assignments, and accepts ``account=`` and ``user=`` filters. Adding or
removing a coordinator requires Administrator. A coordinator of an account
also coordinates its sub-accounts. ``show user withcoord`` and
``show account withcoord`` add a ``Coords`` column to their listings.

.. code-block:: text

   Account      Descr            Org      Parent  Share  GrpTRES
   research     Research group   science  root    100
   ml                                     research 50    gres/gpu=16

Account keys
~~~~~~~~~~~~~

.. list-table::
   :header-rows: 1
   :widths: 22 20 58

   * - Key
     - Default
     - Meaning
   * - ``name`` (alias ``account``)
     - required
     - Account name.
   * - ``description``
     - ``""``
     - Free-text description.
   * - ``organization``
     - ``""``
     - Organization the account belongs to.
   * - ``parent``
     - ``root``
     - Parent account; builds the account tree.
   * - ``fairshare``
     - ``1.0``
     - Fairshare weight. Shown in the ``Share`` column as an integer.
   * - ``maxrunningjobs`` (alias ``maxjobs``)
     - unset (no limit)
     - Maximum jobs running at once for the account. See :ref:`limit-values`.
   * - ``grptres``
     - ``""``
     - Aggregate TRES cap for the account (see `TRES`_).
   * - ``qos``
     - unset (inherit)
     - Allow-list of QOS this account may use. Unset inherits the parent's list.
       ``qos=a,b`` replaces it, for this account and anyone below who does not
       set their own. ``qos+=a`` adds a name and ``qos-=a`` removes one, keeping
       the inherited names. When nothing above sets a list, every QOS is
       allowed: ``qos+=a`` then changes nothing, and ``qos-=a`` allows every
       QOS except ``a``, including ones created later. ``qos=`` with nothing
       after it inherits again, and so does removing the last name of a list
       set with ``qos=`` (as in Slurm, that widens access to the inherited
       list). When nothing above sets a list, that removal would allow every
       QOS, so it is refused; use ``qos=`` instead. Removing every name you
       inherited leaves no QOS allowed. A user who sets nothing of
       their own uses this evaluated list, both in ``sacctmgr show`` and when a
       job is admitted. A QOS name may not start with ``+`` or ``-``, which
       mark an add or remove.
   * - ``defaultqos``
     - unset (inherit)
     - QOS used when a user in this account (or a child account) does not set
       their own and does not name one on the job. The nearest account that
       sets one wins. A write that leaves this account, or a user directly in
       it, with a default that is not on its evaluated list is rejected. Like
       released Slurm (through 25.11), sub-accounts are not re-checked; their
       jobs skip a default that is off the list (see `How a job's QOS is
       resolved`_). Set ``defaultqos=`` empty to inherit again.

.. note::

   ``modify`` sends only the fields you name; every field you omit is preserved
   (re-read from the stored record, not reset). To lift a numeric limit, set it
   to ``-1``; to clear a text field, set it empty (e.g. ``grptres=``).

Account-level QOS
~~~~~~~~~~~~~~~~~

Set ``defaultqos=`` and ``qos=`` once on an account instead of on every user.
Sub-accounts and users that set neither inherit them (see `Account keys`_).
Each QOS named must exist, and the default must be on the account's evaluated
list.

.. code-block:: bash

   sacctmgr modify account name=ml set defaultqos=normal qos=normal,highprio

A job submitted without ``--qos`` falls back to the account's ``defaultqos``
when its user sets none; see :ref:`qos-resolution` for the full order. A
default only picks a QOS for a job that names none. Neither an account's nor a
user's default permits a QOS the list leaves out, and a job skips a default
it is not permitted to use.

``sacctmgr show user`` and ``show assoc`` list each association's default,
including one inherited from an account. A submit skips a listed default that
is not in the ``QOS`` column.

Managing users
--------------

A user attached to an account **is an association**. Add users with ``sacctmgr
add user``; the equivalent Slurm command is ``sacctmgr add user``. Both ``name``
and ``account`` are required — a user cannot exist without an account.

Add a user with a QOS allow-list
~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

``qos=`` is a comma-separated allow-list of QOS the user may request;
``defaultqos=`` is the QOS applied when the user does not name one.

.. code-block:: bash

   sacctmgr add user name=alice account=ml qos=highprio,normal defaultqos=highprio

Set an admin level
~~~~~~~~~~~~~~~~~~~

``adminlevel`` takes Slurm's levels: ``None``, ``Operator``, or ``Admin``.
``Administrator`` and ``SuperUser`` are accepted as Slurm spells them and stored
as ``Administrator``, which is what ``sacctmgr show user`` displays. Anything
else is rejected, so a level that would confer nothing cannot be stored.

.. code-block:: bash

   sacctmgr add user name=bob account=research adminlevel=Admin

.. warning::

   ``adminlevel=Admin`` (or ``Administrator``) is a control-plane privilege, not
   just an accounting label: it admits the user to partitions, node drain,
   admission tokens, and reconfigure. Grant it as carefully as root. See the
   note below and :ref:`privileged-operations`.

.. note::

   ``adminlevel=Operator`` grants Operator: manage anyone's jobs, reservations,
   and accounting records, but not node drain, partitions, admission tokens, or
   reconfigure. ``Admin`` / ``Administrator`` grants Administrator (full
   control-plane). See :ref:`privileged-operations`.

Set per-association limits
~~~~~~~~~~~~~~~~~~~~~~~~~~~~

.. code-block:: bash

   sacctmgr add user name=carol account=ml maxjobs=4 maxsubmitjobs=8 maxwall=1-00:00:00 grptres=cpu=64

Modify a user
~~~~~~~~~~~~~~

.. code-block:: bash

   sacctmgr modify user name=alice account=ml set maxjobs=6

Delete a user
~~~~~~~~~~~~~~

Omit ``account=`` to remove the user from **all** accounts.

.. code-block:: bash

   sacctmgr delete user name=alice account=ml

Show users
~~~~~~~~~~~

Filter by ``account=`` or ``name=``. With ``private_data = ["users"]``, a User
sees only their own rows. ``show association`` also includes associations in
accounts the caller coordinates (see :ref:`private-data`).

.. code-block:: bash

   sacctmgr show user account=ml

``show user`` also prints the per-association limits (``MaxJobs``,
``MaxSubmit``, ``GrpSubmit``, ``MaxWall``, ``MaxTRES``, ``GrpTRES``), so you can
read back what ``add``/``modify user`` set. An unset limit renders as a blank
cell. The ``QOS`` column is the evaluated allow-list: the user's own edit
applied on top of the account chain. A blank ``QOS`` column means no list
applies, so any QOS is allowed, or that ``qos-=`` removed every name the
association inherited, so none is. ``Def QOS`` is the user's own default, or
the nearest account's when the user has none.

.. code-block:: text

   User    Account  Admin  Default Acct  QOS              Def QOS   MaxJobs  MaxSubmit  GrpSubmit  MaxWall  MaxTRES  GrpTRES
   alice   ml        None   ml            highprio,normal  highprio
   carol   ml        None   ml                                       4        8                     1440     cpu=64

Show associations
~~~~~~~~~~~~~~~~~~

``show association`` lists each account and each ``(user, account)`` association
as its own row. ``list`` is the same command as ``show``, and ``assoc`` is
accepted as ``association``. The account row has a blank ``User``. Filter by
``account=`` and/or ``user=``. A ``user=`` filter omits the account row. Use
``format=`` to select columns (for example, ``format=QOS``).

With ``private_data = ["accounts"]``, a User who coordinates no account gets
the user rows without the account rows, because account definitions are visible
only to coordinators (see `Show accounts`_). If the controller cannot list
accounts yet (for example, while it is still loading after a restart), the user
rows still print, and a warning on stderr says the account rows were omitted.

.. code-block:: bash

   sacctmgr show association account=ml

The columns are ``User``, ``Account``, ``Partition``, ``Share``, ``QOS``, and
``Default``. On a user row, ``Share`` is that association's own fairshare
weight (distinct from the account's weight — changing the account's weight
does not change it) and ``Default`` is the association's default QOS. On the
account row, ``Share`` is the account's fairshare weight and ``QOS`` is the
account's evaluated allow-list, including what it inherits from its parent.
``Default`` on that row is the account's own default QOS, or the nearest
parent's. ``Partition`` is blank for an all-partitions association.
``Share`` is blank only when the controller does not report a weight (an older
controller predating the column); a stored weight of ``0`` renders ``0``.

.. code-block:: text

   User            Account              Partition       Share      QOS                            Default
   ---------------------------------------------------------------------------------------------------------
                   ml                                   50         highprio,normal
   alice           ml                                   1          highprio,normal                highprio
   carol           ml                                   1          highprio,normal

User keys
~~~~~~~~~

.. list-table::
   :header-rows: 1
   :widths: 26 18 56

   * - Key
     - Default
     - Meaning
   * - ``name`` (alias ``user``)
     - required
     - User name.
   * - ``account`` (alias ``defaultaccount``)
     - required
     - Account to attach the user to. Using ``defaultaccount`` marks it as the
       user's default account.
   * - ``adminlevel``
     - ``none``
     - Admin level: ``None``, ``Operator``, or ``Admin`` (also spelled
       ``Administrator``/``SuperUser``). Any other value is rejected. Only the
       admin level currently confers privilege.
   * - ``defaultqos``
     - inherited
     - QOS applied when the user does not request one. When unset, the user
       uses the nearest account's ``defaultqos``. It must be on the user's
       evaluated allow-list; see the note below.
   * - ``qos``
     - inherited
     - QOS the user may request. When unset, the user uses the account's
       evaluated list, including what that account inherited. ``qos=a,b``
       replaces it. ``qos+=a`` adds a name and ``qos-=a`` removes one.
       ``qos=`` with nothing after it inherits again.
   * - ``maxrunningjobs`` (alias ``maxjobs``)
     - unset (no limit)
     - Maximum jobs running at once for this association. See
       :ref:`limit-values`.
   * - ``maxsubmitjobs``
     - unset (no limit)
     - Maximum jobs the user may have submitted (pending + running).
   * - ``grpsubmit`` (alias ``grpsubmitjobs``)
     - unset (no limit)
     - Aggregate submitted jobs (pending + running) across the association.
   * - ``maxtresperjob``
     - ``""``
     - TRES cap for a single job (see `TRES`_).
   * - ``grptres``
     - ``""``
     - Aggregate TRES cap across the association's jobs.
   * - ``maxwall`` (alias ``maxwallduration``)
     - unset (no limit)
     - Maximum wall-clock time per job. A job that asks for more is rejected at
       submit, whatever its QOS flags (see :ref:`deny-on-limit`). Also supplies
       the time limit for a job that requests none — see :ref:`maxwall-default`.

.. note::

   An ``add`` or ``modify`` that leaves an association with a default it
   cannot use is rejected with "these associations would not have access to
   their default QOS". Slurm runs this check on ``add user`` and ``modify``;
   Spur also runs it on ``add account``. The check uses the evaluated list and
   the inherited default, so ``modify user ... set qos=b`` fails when the
   account's default ``a`` is not in it. Set ``defaultqos=b`` in the same
   command.
   ``defaultqos`` alone, with no list anywhere above, is valid. It is the QOS a
   job gets when it names none, and it does not limit which QOS the user may
   name. To limit the user to it, also set ``qos=`` to that name.

.. note::

   On ``modify user``, every field you omit is **preserved**. QOS
   (``qos``/``defaultqos``) and numeric limits alike are re-read from the stored
   association rather than reset. To lift a limit, set it to ``-1``; to clear the
   QOS allow-list, set ``qos=`` empty.

QOS
---

A QOS (Quality of Service) is a named policy with its own priority, preemption
mode, usage factor, and limits. Manage QOS with ``sacctmgr add qos``; the
equivalent Slurm command is ``sacctmgr add qos``. Every limit defaults to unset
(no limit); ``0`` means block all and ``-1`` clears a limit (see
:ref:`limit-values`).

Create a high-priority QOS
~~~~~~~~~~~~~~~~~~~~~~~~~~~~

.. code-block:: bash

   sacctmgr add qos name=highprio priority=100 maxjobsperuser=8 maxwall=1-00:00:00 \
     maxtresperjob=node=2,cpu=64 grptres=gres/gpu=8 preemptmode=cancel

Modify a QOS
~~~~~~~~~~~~

.. code-block:: bash

   sacctmgr modify qos name=highprio set priority=120 usagefactor=1.5

Delete a QOS
~~~~~~~~~~~~

.. code-block:: bash

   sacctmgr delete qos name=highprio

As in Slurm, deleting a QOS also removes it from every account and user
``qos`` list. In Slurm, a list set with ``qos=`` whose only name was the
deleted QOS then inherits, which widens that account or user to the list
above it, or to every QOS when nothing above sets one. Spur refuses the delete
instead and names them, or the first of them and how many more when there are
many. Give them another ``qos=`` list first, or clear it with ``qos=`` if
they should inherit.

Spur also clears every ``defaultqos`` that names the deleted QOS, so an
account or user whose default it was falls back to the nearest account default
above it. Slurm instead leaves such an association with no usable default.

A list in a database upgraded from an older release may still name a deleted
QOS (see :doc:`/deployment/upgrading`). Such a name grants nothing.
``qos-=<name>`` removes it even though the QOS no longer exists, or replace the
whole list with ``qos=``.

Show QOS
~~~~~~~~

The default columns include ``Preempt`` (the allow-list of QOS names this QOS
may preempt), so a preemption setup can be read back without a ``format=``
override. For the full set of stored fields — ``Descr``,
``PreemptExemptTime``, ``GraceTime``, ``MaxSubmitPA``, ``GrpSubmit``,
``IdleFillPreemptable`` — pass ``--long`` (short ``-l``), equivalent to
``format=all``. ``show qos`` also accepts a ``format=`` list to select and order
columns; an explicit ``format=`` takes precedence over ``--long``. The same
``--long`` flag widens ``show account`` and ``show txn`` to their full column
sets as well. When no QOS exists and no name filter is given, Spur prints a
synthetic ``normal`` QOS (preemption off, usage factor 1.0).

.. code-block:: bash

   sacctmgr show qos
   sacctmgr show qos --long
   sacctmgr show qos name=highprio
   sacctmgr show qos format=Name,Priority,Preempt,PreemptExemptTime

QOS keys
~~~~~~~~

.. list-table::
   :header-rows: 1
   :widths: 30 18 52

   * - Key
     - Default
     - Meaning
   * - ``name`` (alias ``qos``)
     - required
     - QOS name.
   * - ``description``
     - ``""``
     - Free-text description.
   * - ``priority``
     - ``0``
     - Base priority seed for jobs submitted under this QOS. When a job is
       submitted without an explicit ``--priority``, this value becomes the
       job's base priority and is amplified by the multiplicative scheduling
       formula (fair-share × age × partition tier). Higher values run sooner.
       ``0`` leaves the job at the scheduler default (1000).

       Preemption reads this raw QOS ``priority`` directly and never the job's
       effective priority, so eligibility does not drift as fair-share and age
       change. A higher number on its own never authorizes preemption: the
       pending job's QOS must *also* list the victim's QOS in its ``preempt``
       allow-list.
   * - ``preemptmode``
     - unset
     - What happens to a job in this QOS when an eligible pending job kicks it
       out. Any explicit value overrides whatever the victim's partitions say,
       for that job only. Unset defers to the partition's ``preempt_mode``;
       ``sacctmgr show qos`` leaves the column blank when unset and prints the
       value once one is set.

       ``cancel`` — the job is stopped and removed from the queue. Its final
       state is ``CANCELLED`` (``PREEMPTED`` in accounting records).
       ``requeue`` — the job is stopped and put back in the queue. It will
       start again automatically once a slot is free.
       ``suspend`` — the job is paused, keeping its node allocation. It
       resumes automatically once the higher-priority job finishes.
       ``off`` — a real protection: the job is never preempted, regardless of
       what its partitions are configured to do. This governs **preemption**
       only; it has no bearing on idle-fill reclaim (see
       :doc:`idle-fill-scheduling`), which evicts a QOS's borrowed jobs
       whenever that QOS is also ``idle_fill_preemptable``, independent of
       ``preemptmode``.

       **Example of the override:** a partition is set to ``cancel`` but a
       specific QOS is set to ``preemptmode=requeue``. When a job in that QOS
       is kicked out, it goes back to the queue instead of being cancelled.

       **Alternative: keep it out of every allow-list.** Instead of (or in
       addition to) ``preemptmode=off``, a QOS that nobody's ``preempt``
       allow-list names is never selected as a victim in the first place,
       once ``preempt_type = "qos_priority"`` is enabled (see
       :doc:`configuration`).
   * - ``preempt``
     - ``""`` (preempt nothing)
     - Comma-separated list of QOS names that jobs in this QOS are allowed to
       preempt. Only enforced when ``scheduler.preempt_type = "qos_priority"``
       (see :doc:`configuration`). An empty value means this QOS may not preempt
       any other QOS under that mode. Example: ``preempt=low,batch`` allows jobs
       in this QOS to preempt ``low`` and ``batch`` jobs. Being listed is
       necessary but not sufficient — the preempting QOS must also have a
       strictly higher ``priority`` than the QOS it preempts, unless the two are
       the same QOS, where submit order decides instead (see
       :ref:`preempting within a QOS <qos-preempt-same-qos>`).
       To clear the list: ``sacctmgr modify qos name=<name> set preempt=``
       (empty value).
   * - ``preemptexempttime``
     - unset (inherits partition / global)
     - Per-QOS override for the minimum seconds a job must have been running
       before it is eligible for preemption. Overrides the partition-level
       ``preempt_exempt_time`` and the global ``scheduler.preempt_exempt_time``
       (see :doc:`configuration`). ``0`` means immediately preemptable (no
       exemption). To revert to inheriting from the partition or global default:
       ``sacctmgr modify qos name=<name> set clearpreemptexempttime=1``.
   * - ``gracetime``
     - unset (inherits the partition's ``GraceTime``)
     - Seconds a job in this QOS is given to wind down (checkpoint, flush
       output) between the preemption warning and the kill, when it is
       preempted in ``cancel`` or ``requeue`` mode. The *victim's* QOS value
       applies, not that of the preemptor. It is capped at the victim's remaining
       time limit. Unset inherits the partition's ``GraceTime``, and ``0``
       means no grace period. To revert to unset:
       ``sacctmgr modify qos name=<name> set cleargracetime=1``. See
       :ref:`preemption grace time <qos-preempt-grace>`.
   * - ``usagefactor``
     - ``1.0``
     - Multiplier applied to both CPU and GPU usage charged under this QOS.
       A factor of ``2.0`` doubles the usage billed for fair-share; ``0.5``
       halves it. Negative values are clamped to ``0.0`` and values above
       ``1000.0`` are clamped to ``1000.0`` to guard against misconfiguration.
   * - ``maxjobsperuser`` (alias ``maxjobspu``)
     - unset (no limit)
     - Maximum running jobs per user under this QOS. See :ref:`limit-values`.
   * - ``maxwall``
     - unset (no limit)
     - Maximum wall-clock time per job. A job that asks for more is accepted and
       pends with ``QOSMaxWallDurationPerJobLimit``; on a job QOS, set
       ``DenyOnLimit`` to reject it at submit instead (see :ref:`deny-on-limit`).
       Also supplies the time limit for a job that requests none — see
       :ref:`maxwall-default`.
   * - ``maxtresperjob``
     - ``""``
     - TRES cap for a single job (see `TRES`_).
   * - ``maxsubmitjobsperuser``
     - unset (no limit)
     - Maximum submitted jobs (pending + running) per user.
   * - ``maxsubmitjobsperaccount`` (aliases ``maxsubmitpa``, ``maxsubmitjobspa``)
     - unset (no limit)
     - Maximum submitted jobs (pending + running) per account.
   * - ``grpsubmit`` (alias ``grpsubmitjobs``)
     - unset (no limit)
     - Aggregate submitted jobs (pending + running) across all jobs under this
       QOS.
   * - ``maxtresperuser``
     - ``""``
     - TRES cap across all of one user's jobs under this QOS.
   * - ``grptres``
     - ``""``
     - Aggregate TRES cap across all jobs under this QOS. Charged when a job
       starts, on the nodes it got, so a waiting job holds none of the cap,
       except a job whose preemption is still in flight (see
       :ref:`limits-charged-at-start`). The same applies to an account's
       ``grptres``.
   * - ``grpwall``
     - unset (no limit)
     - Aggregate wall-clock budget across all jobs under this QOS. A bare integer
       is minutes; the Slurm time formats ``hh:mm``, ``hh:mm:ss``, ``d-hh:mm`` and
       ``d-hh:mm:ss`` are also accepted (seconds are truncated), so ``grpwall=600``
       and ``grpwall=10:00`` both mean ten hours. See
       `Group wall-clock budgets (GrpWall)`_ for how consumption is measured and
       where the behaviour departs from Slurm.
   * - ``flags``
     - ``""``
     - Comma-separated QOS flags. ``DenyOnLimit`` is supported (see
       :ref:`deny-on-limit`).

.. _partition-qos:

Partition QOS: capping a user across accounts
~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

A job QOS counts usage per QOS, and an association counts it per account, so a
user who submits from several accounts, each with its own team QOS, is never
summed in one place. A partition QOS closes that gap. Attach a QOS to a partition
and its limits apply to every job in the partition, in addition to the job's own
QOS, with usage counted over every job running there whatever its account or job
QOS.

.. code-block:: bash

   sacctmgr add qos name=usercap maxtresperuser=node=8,gres/gpu=64
   scontrol update PartitionName=gpu QOS=usercap

or in ``spur.conf``:

.. code-block:: toml

   [[partitions]]
   name = "gpu"
   nodes = "gpu[001-064]"
   qos = "usercap"

A user over the cap waits with the usual QOS reason (``QOSMaxNodePerUserLimit``,
``QOSMaxGRESPerUser``, …); other users and other partitions are unaffected.
``scontrol show partition`` prints the partition QOS as ``QoS=``.

How it behaves:

- Every resource and running-job limit of the partition QOS applies:
  ``MaxTRESPU``, ``MaxJobsPU``, ``MaxTRESPJ``, ``GrpTRES`` and ``MaxWall``.
  Submit-count limits (``MaxSubmitJobsPU``, ``MaxSubmitJobsPA``, ``GrpSubmit``)
  and ``GrpWall`` on a partition QOS are not enforced.
- The partition QOS limits are checked while scheduling, never at submit.
  ``DenyOnLimit`` on it has no effect, and a job that can never meet its
  ``MaxTRESPJ`` or ``MaxWall`` is accepted and pends with that limit as its reason.
- A job that requests no wall time takes the partition QOS ``MaxWall`` as its time
  limit, as it does a job QOS one (see :ref:`maxwall-default`).
- ``GrpTRES=node=N`` counts distinct nodes, as for a job QOS: a job that packs
  onto a node the partition QOS already holds needs no new node (see
  :ref:`grptres-node-packing`).
- A job submitted to several partitions (``-p gpu,cpu``) is narrowed to the
  partitions whose QOS still admits it, and waits only when none does. It is
  charged to the QOS of the partition it starts in, when it starts (see
  `When limits are charged`_). If an earlier start in the same scheduling pass
  fills that QOS, the job is refused there and runs in another of its partitions
  from the next pass.
- Idle-fill borrowed jobs count toward the partition QOS, and a job is never lent
  idle capacity past it: the cap bounds what a user holds, borrowed or not. A
  suspended job, and one still in its kill wait, count until each of their nodes
  is released.
- ``scontrol reconfigure`` keeps a partition QOS set with ``scontrol update``
  when ``spur.conf`` has no ``qos`` key for that partition, so a reload never
  lifts the cap. A ``qos`` value in ``spur.conf`` replaces it, and ``qos = ""``
  clears it.
- A partition QOS that names no defined QOS holds the partition's jobs with
  ``InvalidQOS`` rather than silently lifting the cap. While the QOS cache is
  still loading, the partition's jobs wait with ``AccountingUnavailable``.
- The same QOS may be both a partition QOS and a job QOS; both checks then apply.
- Several partitions may name the same partition QOS, and a user's usage in all of
  them adds up against it. Naming one QOS on every partition caps a user across the
  whole cluster.
- A partition QOS needs accounting. With accounting disabled no QOS is defined, so
  the partition QOS has no effect.

.. _deny-on-limit:

How limits are enforced at submit
~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

Spur checks limits at submit time, matching Slurm's ``acct_policy_validate``.
Three families behave differently:

- **Submit-count limits** (``maxsubmitjobs``, ``grpsubmit``,
  ``maxsubmitjobsperuser``, ``maxsubmitjobsperaccount``) and the association
  ``maxwall`` always **reject** the submission when breached. A rejected job is
  never queued. The submit counts include pending **and** running jobs. The
  association ``maxwall`` is stricter than Slurm here, which rejects it only
  under ``DenyOnLimit``.
- **Standalone resource limits** (per-job TRES on both the QOS **and** the
  association, plus QOS wall) reject at submit only when the governing QOS
  carries the ``DenyOnLimit`` flag; otherwise the job is accepted and **pends**
  until it fits. This matches Slurm, where ``DenyOnLimit`` applies to QOS and
  association limits alike, so a permissive QOS (``DenyOnLimit`` off) pends an
  association TRES breach instead of rejecting it. A job that resolves to **no
  QOS** is treated as ``DenyOnLimit`` on, so a request that can never fit is
  rejected rather than pending forever. When a partition's memory policy
  changes the job's CPU or memory request, the request it would get in each
  requested partition is checked, and the job is rejected only if none of them
  fits (see :doc:`partition-resource-limits`).
- **Running-count limits** (``maxjobs``, ``maxjobsperuser``) never reject at
  submit. They count only **running** jobs, so the submit is always accepted and
  the job **pends** once the running cap is reached.

When the submit gate rejects a job, the denial carries the canonical Slurm
reason code alongside a human-readable sentence. The codes the gate can emit
are: ``AssocMaxSubmitJobLimit``, ``AssocGrpSubmitJobsLimit``,
``AssocMaxWallDurationPerJobLimit``, ``QOSMaxSubmitJobPerUserLimit``,
``MaxSubmitJobsPerAccount``, ``QOSGrpSubmitJobsLimit``,
``QOSMaxWallDurationPerJobLimit``, and the QOS per-job TRES codes
(e.g. ``QOSMaxCpuPerJobLimit``, ``QOSMaxNodePerJobLimit``, ``QOSMaxMemoryPerJob``,
``QOSMaxGRESPerJob``). Running-count reasons (``AssocMaxJobsLimit``,
``QOSMaxJobsPerUserLimit``) never appear at submit; they surface as pending
reasons instead.

Set ``DenyOnLimit`` through the QOS ``flags`` key:

.. code-block:: bash

   sacctmgr modify qos name=highprio set flags=DenyOnLimit

With ``highprio`` at ``maxwall=1-00:00:00``, a ``-t 1-01:00:00`` job is then
rejected at submit instead of pending:

.. code-block:: console

   $ sbatch -q highprio -t 1-01:00:00 job.sh
   Error: job submission failed

   Caused by:
       code: 'Client specified an invalid argument', message: "the requested wall time exceeds the QOS per-job limit (QOSMaxWallDurationPerJobLimit)"

The flag covers every standalone limit of the QOS at once. A job whose own
request is over the QOS per-job, per-user or group TRES cap is rejected too.
That includes a job asking for more nodes than the QOS group node cap, which
without the flag could wait in the queue and borrow idle nodes
(see :doc:`idle-fill-scheduling`).

.. _limits-charged-at-start:

When limits are charged
~~~~~~~~~~~~~~~~~~~~~~~

The limits that count running work (``grptres``, ``maxtresperuser``,
``maxjobsperuser`` and an association's ``maxrunningjobs``) are charged when a
job starts, on the nodes it got, as in Slurm. This holds for the job QOS, the
association and the partition QOS, which is charged in the partition the job
starts in (see `Partition QOS: capping a user across accounts`_). A scheduling
pass checks each start, in the order it places jobs, against the running jobs
and the starts before it in the same pass, so no start goes over a cap.

A waiting job holds no room. A job that cannot be placed yet, for example
because it is pinned to a busy node, waits for a reservation or needs a node
that is draining, keeps its place in the queue but does not stop lower-priority
jobs under the same limit from starting.

A job that fits its limits on its own, but not after the jobs started earlier in
the same pass, is not started. It holds no future slot and starts no burst-buffer
stage-in. If backfill finds a placement and the start is refused, the job shows
its limit reason, for example ``QOSGrpNodeLimit``. If backfill cannot place it,
the job may show ``Resources`` or ``Priority`` for that pass.

A heterogeneous job's components that can start in the same pass are checked
together and start as a group if admitted. Backfill considers the components
within its queue depth together, at the highest-ranked component's position.
If the group is refused, jobs behind it can use its nodes in the same pass.

A job that preempted others keeps its share of its limits
while its eviction is in flight (see the preemption note in
:doc:`configuration`), so another job under the same limit can't take that room.
Preemption, idle-fill reclaim and federation forwarding act only for a job that
still fits its limits after the starts in the same pass and the evictions in
flight.

Licenses and burst-buffer capacity are not charged this way: a pass reserves
them when it first considers a job, before placing it, so a job that is then not
started or not staged in holds them for that pass.

.. _maxwall-default:

MaxWall as the default time limit
~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

A job that requests no wall-time takes its ``maxwall`` cap as its time limit, as
in Slurm. Without this a ``-t``-less job would carry no limit at all: it would
report ``UNLIMITED``, and the running-job watchdog — which acts on a job's own
limit — would have no deadline to enforce, so the cap would hold only for jobs
that named a limit themselves.

The QOS, the association and the partition QOS (see `Partition QOS: capping a
user across accounts`_) all carry ``maxwall``, and a job has to satisfy each, so
the smallest is what it inherits. A job that may run in several partitions takes
the smallest partition QOS ``maxwall`` among them.

The limit is filled in at submit, so ``squeue`` and ``scontrol show job`` report
it, and it is the job's own limit from then on: a later change to the QOS does
not move it.

Precedence for a job that requests nothing, first match winning:

1. The partition's ``DefaultTime``, or the chain described under
   ``default_time_limit_minutes`` in :doc:`configuration`.
2. The smallest of the QOS, association and partition QOS ``maxwall``.
3. Otherwise the job stays unbounded.

So a partition ``DefaultTime`` shorter than ``maxwall`` still wins — ``maxwall``
is a ceiling, and only supplies a default where nothing else does. The value
filled in is also held under the requested partition's ``MaxTime``, above which
the job would pend indefinitely on ``PartitionTimeLimit`` for a limit it never
asked for. A ``maxwall`` of ``0`` blocks every job it governs
(:ref:`limit-values`) and is never used as a default.

A ``job_submit`` hook may reassign the partition, account or QOS, so the default
is resolved after the hook runs and reflects the scope the job ends up in. A
hook that sets ``time_limit`` itself supplies the job's limit, and no default is
applied over it.

.. note::

   Jobs already running when this behaviour arrives keep the unbounded limit they
   were submitted with; the QOS cap applies to submissions from then on. To bound
   an existing job, set its limit directly with
   ``scontrol update JobId=<id> TimeLimit=<time>``. With ``[auth] mode =
   "required"``, only an operator or administrator can lengthen a limit this way,
   so an owner cannot run past the cap the QOS gave their job at submit. Under the
   default ``permissive`` mode, a request with no credential is trusted as before
   and can lengthen it.

.. _limits-unreadable:

When limits cannot be read
~~~~~~~~~~~~~~~~~~~~~~~~~~~

Limits are served from caches that ``spurctld`` refreshes from the accounting
database, and a freshly started controller has none until its first fetch
completes. The job queue, by contrast, is durable — a controller that restarts or
takes over as leader inherits its predecessor's pending jobs immediately.

While accounting is enabled and a cache holds no snapshot, jobs that name a QOS
or an account are **not scheduled**. They pend with reason
``AccountingUnavailable`` and start on their own once the cache loads. The
alternative is worse: a running job is never re-checked against limits, so a job
admitted during that window stays over the cap for its entire run.

The hold is **self-clearing**, including on a cold start. If the accounting
database is unreachable when ``spurctld`` starts, the controller does not give
up: it retries the connection in the background with backoff and, once the
database returns, connects, migrates, and starts the cache-refresh loops. The
next scheduling pass then reads a loaded cache and admits the held jobs. No
operator action is needed — there is deliberately no manual override, because
``AccountingUnavailable`` is not an administrative hold (``scontrol release``
does not apply to it) and clearing it by hand would admit jobs against the very
limits that could not be read. The only operator lever is the configuration
itself: fix ``database_url`` so the retry succeeds, or clear it to disable
accounting — the latter is read at startup, so it takes a controller restart.

Related cases:

- A job whose QOS no longer exists — deleted or renamed while the job sat in the
  queue — pends with ``InvalidQOS``, as in Slurm.
- With accounting disabled (an empty ``database_url``) there are no limits to
  read, so an empty cache means "no caps exist" and nothing is held.
- The hold covers QOS and association limits. Consumption figures for
  :ref:`grpwall-budgets` load separately, and a ``grpwall`` cap is unapplied
  until the first figure is read — so do not assume every accounting limit fails
  closed on restart.

``AccountingUnavailable`` has no Slurm counterpart, because Slurm keeps its
association state on disk and declines to schedule without it rather than
reaching this state. Jobs pending with it point at one thing: ``spurctld`` cannot
reach the accounting database. The controller log carries the fetch failure.

.. _grpwall-budgets:

Group wall-clock budgets (GrpWall)
~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

``grpwall`` caps the total wall-clock time a QOS may consume. Once consumption
reaches the cap, jobs in that QOS stop being scheduled and wait with reason
``QOSGrpWallLimit`` (visible in ``squeue``); they become eligible again once
consumption has fallen back below the cap *and* the next refresh has read it, not
at the moment the older usage ages out of the window.

Unlike the per-job QOS limits, ``grpwall`` is enforced only while scheduling,
never at the submit gate: an exhausted budget never rejects a submission — not
even under ``DenyOnLimit`` (see :ref:`deny-on-limit`) — so a job held back by it
is still accepted, and pends as above. The limits that do gate at submit still
reject there; only ``grpwall`` is exempt.

Consumption is summed from job history over a trailing window, set by
``grp_wall_window_days`` under ``[accounting]`` (default ``14``). Running jobs
contribute the time they have accrued so far, and a job that began before the
window contributes only the part inside it. The figure is refreshed on the same
interval as the other accounting caches, ``fairshare_refresh_secs``.

The window is deliberately independent of ``scheduler.fairshare_halflife_days``.
The half-life fades old usage for priority scoring, a soft curve that never
reaches zero; this window is a hard cutoff on a budget. Changing one must not
move the other, so a cluster can pair, say, a seven-day half-life for responsive
priority with a thirty-day window for monthly budget enforcement.

Three deliberate differences from Slurm:

* **Running jobs are never killed.** Slurm cancels running jobs when the limit is
  reached; Spur only stops admitting new ones. Work already under way finishes.
* **Consumption uses a rolling window, not decayed usage.** Slurm decays usage by
  ``PriorityDecayHalfLife``/``PriorityUsageResetPeriod``, which Spur has no
  equivalent of. A trailing window is a hard budget with no decay curve.
* **The limit applies to a QOS only.** Slurm also accepts ``GrpWall`` on an
  association; Spur does not store it there, so it cannot be set or enforced per
  account.

Four more behaviours worth knowing before relying on a budget:

* **Admission can overshoot between refreshes.** The scheduler admits on every
  pass but re-reads consumption only on the refresh interval, so with a QOS
  sitting just under its cap a large batch can start before the next read. Size
  the cap with that in mind, or shorten ``fairshare_refresh_secs``.
* **A requeue discards the job's earlier run.** Restarting a job rewrites its
  history row with the new start time and clears the end time, so the first run
  drops out of the budget entirely.
* **A job whose end is never recorded keeps accruing.** If a job's completion
  never reaches the database and reconciliation cannot repair the row, it counts
  as still running and contributes the full window from then on, which can hold a
  QOS below its cap indefinitely. ``sacct`` showing a job with no end time is the
  symptom.
* **Spend is keyed on the QOS name and cannot be reset.** Deleting and recreating
  a QOS under the same name inherits up to ``grp_wall_window_days`` of the old
  one's consumption, and there is no administrative override. The only ways out
  are a new name or waiting for the window to pass.

Enforcement needs a consumption figure, and until one has been read there is
none: with accounting disabled the budget is never applied, and scheduling
continues. Once a figure has been read, a later refresh failure leaves the last
one in place rather than discarding it, exactly as the QOS cache retains its
definitions, so a budget keeps applying across an outage — but on the last figure
read, however old that now is, and consumption accrued during the outage is
invisible until the database returns.

The same gap governs the ``0`` sentinel. Under :ref:`limit-values`, ``grpwall=0``
is a literal budget of zero — it blocks every job in the QOS rather than meaning
"no limit"; use ``-1`` to lift the cap. But because enforcement needs a figure
first, ``grpwall=0`` too blocks nothing until one has been read: with no
consumption known, no budget applies.

If the database is unreachable when the controller *starts*, the refresh loop is
never started at all: the budget is not applied for the life of that process and
does not begin applying when PostgreSQL comes back. Restart the controller once
the database is reachable. Where a budget must hold precisely, keep the accounting
database available.

.. note::

   Consumption is attributed per QOS from the QOS recorded on each job, which
   earlier releases did not store. Jobs that ran before the upgrade therefore
   count for nothing and cannot be backfilled, so a budget set immediately after
   upgrading starts from zero and fills over the following
   ``grp_wall_window_days``.

QOS preemption hierarchy
~~~~~~~~~~~~~~~~~~~~~~~~

Preemption is off by default. To restrict which QOS tiers may preempt which —
and to enable preemption at all — turn on the QOS preemption hierarchy in
``spur.conf``:

.. code-block:: toml

   [scheduler]
   preempt_type = "qos_priority"

With ``preempt_type = "qos_priority"``, a job may only preempt a running job
when the pending job's QOS lists the running job's QOS name in its ``preempt``
allow-list. An empty allow-list means the QOS may not preempt anything.

.. code-block:: text

   can_preempt =
     scheduler.preempt_type == qos_priority
     AND pending job needs a node the victim currently occupies
     AND (victim is not in an active reservation
          OR pending partition priority_tier > victim partition priority_tier)
     AND pending_qos.preempt contains victim_qos.name
     AND (pending_qos.priority > victim_qos.priority
          OR (pending_qos.name == victim_qos.name
              AND pending.submit_time > victim.submit_time))
     AND victim has been running at least its preempt_exempt_time
     AND resolved_action != off

   resolved_action =
     victim_qos.preemptmode                            if set (including off)
     else most aggressive preempt_mode among the victim's partitions
          (cancel > requeue > suspend > off)
     else off

Nothing else is consulted. Fair-share, job age, partition ``priority_tier``,
and an explicit ``--priority`` order pending jobs for scheduling but have no
bearing on preemption eligibility; the sole exception is the reservation guard
below, which compares partition tiers.

.. list-table:: Resolved victim action under ``preempt_type = "qos_priority"``
   :header-rows: 1
   :widths: 28 26 46

   * - Victim partition ``preempt_mode``
     - Victim QOS ``preemptmode``
     - Resolved action
   * - unset (default) or ``off``
     - unset (default)
     - None — the victim is skipped
   * - any
     - ``off``
     - None — the QOS action overrides the partition's, including to protect
   * - unset or ``off``
     - ``cancel`` / ``requeue`` / ``suspend``
     - The QOS action. A QOS action overrides a partition ``off``.
   * - ``cancel`` / ``requeue`` / ``suspend``
     - unset
     - The partition action
   * - ``cancel``
     - ``requeue``
     - ``requeue`` — the QOS action overrides the partition's
   * - Several partitions, e.g. ``suspend`` and ``cancel``
     - unset
     - ``cancel`` — the most aggressive matched partition action wins

The table assumes the allow-list, rank, node-overlap, reservation, and exempt-time
guards have all passed; any of those failing skips the victim regardless of the
action configured.

Victim selection also checks that releasing the selected allocations would place
the complete pending request now. Protected co-residents retain their allocations;
their presence does not shield eligible jobs sharing the node. CPU, memory, GPU
identity, exclusivity, node-list requirements, reservations, and partition resource
limits all participate in that check. Nodes flagged ``NOT_RESPONDING`` cannot
satisfy placement, even while their state remains up. Only a sufficient set of
eligible jobs is evicted, and unnecessary victims are removed from that set.

The search is bounded and deterministic, rather than an exhaustive search for a
globally smallest victim set. Reaching an internal resource or work limit defers
the pending request without evicting any jobs. Heterogeneous job groups and
requests requiring GPU property or fabric binding currently defer this victim
search as well.

A QOS's ``preemptmode`` always outranks its partitions': unset defers to the
partition action, but any explicit value — including ``off`` — wins outright.
``preemptmode=off`` on a QOS is therefore a real protection: it keeps that
QOS's jobs from being preempted no matter what its partitions are configured
to do. The other way to keep a QOS's jobs from ever being selected is to keep
its name out of every other QOS's ``preempt`` allow-list. Neither guards
against idle-fill reclaim (see :doc:`idle-fill-scheduling`), a separate
mechanism that evicts borrowed jobs under an ``idle_fill_preemptable`` QOS
regardless of ``preemptmode``.

``suspend`` is a fully selectable action: the victim is paused with SIGSTOP and
keeps its node allocation. Nothing resumes it automatically — that needs an
explicit ``scontrol resume`` — and the node stays occupied either way, so
choose ``cancel`` or ``requeue`` when the pending job needs capacity freed.

.. _qos-preempt-grace:

**Preemption grace time**

``GraceTime`` is a per-QOS value in seconds, set with
``sacctmgr modify qos name=<name> set GraceTime=600`` (keys are
case-insensitive) and shown by ``sacctmgr show qos --long`` or
``format=GraceTime``. The victim's QOS value applies, not that of the preemptor. A
partition can carry one too (``grace_time`` under ``[[partitions]]``,
``scontrol create PartitionName=<name> GraceTime=600``, or
``scontrol update PartitionName=<name> GraceTime=600`` at runtime). Resolution order, as for
``preempt_exempt_time``:

#. The victim's QOS ``GraceTime``, if set. ``GraceTime=0`` is a set value: it
   explicitly means no grace and overrides a partition's.
#. Otherwise the highest ``GraceTime`` among the partitions the victim runs in: the
   ones it requested that contain its allocated nodes. A job submitted with
   ``--partition=a,b`` that is running on ``a``'s nodes gets ``a``'s value, not ``b``'s.
   A job whose nodes belong to none of its requested partitions gets none.
#. Otherwise ``0``: the victim is preempted at once, as in earlier releases.

Both layers are honored together. Slurm instead reads one value, the QOS's under
``preempt/qos`` or the partition's under ``preempt/partition_prio``.

``sacctmgr modify qos name=<name> set cleargracetime=1`` returns a QOS to unset,
so it inherits the partition's;
``scontrol update PartitionName=<name> ClearGraceTime=yes`` does the same for a
partition. ``cleargracetime`` and ``ClearGraceTime`` take ``yes``/``1``/``true`` or
``no``/``0``/``false``; any other value is rejected (an empty ``cleargracetime=`` too).
A ``gracetime`` or ``GraceTime`` given together with a true clear is rejected as well,
by ``sacctmgr add qos``, ``sacctmgr modify qos`` and ``scontrol update``, and by the
controller for any client. ``show qos`` leaves the column blank for unset and prints ``0`` for an
explicit zero, and ``scontrol show partition`` prints ``GraceTime=`` only when one is set.

The grace a victim gets is
``min(GraceTime, time left before the victim's own time limit)``; a victim with
no time limit is not capped. It applies to
``cancel`` and ``requeue`` preemption. ``suspend`` has no grace.

When a pending job selects a victim that has a grace:

#. The victim is sent SIGCONT and then SIGTERM, **once**, as a warning. The
   signals go to the job's ``srun`` steps only, **not to the batch script**,
   as in Slurm. A process the batch script starts directly, without ``srun``,
   gets no warning and sees nothing until the final kill, so users who want
   to checkpoint on preemption must launch their work with ``srun``. The
   warning is not re-sent: if it is lost (the node's agent is unreachable, or
   the controller leader changes at that moment), the job still runs out the
   grace and is preempted at the deadline, only without having been warned.
#. The victim stays ``RUNNING`` (``R`` in ``squeue``) and keeps its nodes for
   the whole grace, until the deadline or until every node has reported the
   job finished. ``scontrol show job`` shows ``PreemptTime=`` (when the
   warning was sent) and sets ``EndTime=`` to the grace deadline.
#. At the deadline the normal preemption runs: SIGTERM to each step's task, a wait of up to ``kill_wait_secs`` (default 5 seconds; see
   :doc:`configuration`; it ends early once the processes exit), then SIGKILL.
   Which processes get the signal, and the limits on the wait, are described in
   the :ref:`kill wait note <kill-wait-steps-caveat>`. The job therefore receives a
   second SIGTERM and should tolerate it. In ``cancel`` mode the job ends
   ``CANCELLED`` (``PREEMPTED`` in ``sacct``, with ``PreemptedBy``); in
   ``requeue`` mode it returns to ``PENDING``.

Rules that follow from this:

* **No abort.** Once a grace starts, the job is preempted at the deadline even
  if the preemptor is cancelled or no longer needs the nodes.
* **A job that exits during its grace** is recorded as ``PREEMPTED`` in
  ``cancel`` mode, or re-queued in ``requeue`` mode, once every node has
  finished.
* **A node that finishes early does not end the job.** The grace is not cut
  short: the job stays ``RUNNING``, and nothing is signalled on the other
  nodes. The finished node is freed at once (the preemptor is waiting for it)
  and the other nodes are left alone. This matters for multi-node jobs where
  one rank exits early, for example after writing its checkpoint, while the
  others are still writing theirs. For a batch script that launches its ranks
  with ``srun``, ranks exiting do not end the job: it ends when the batch
  script exits, at which point the remaining nodes are stopped and the job is
  recorded ``PREEMPTED`` (or re-queued), or at the deadline, whichever comes
  first. At the deadline, only the nodes that have not yet finished are
  stopped.
* **A node lost during the grace** is an ordinary node failure, as in Slurm:
  the job ends ``NODE_FAIL`` (and is re-queued only if submitted with
  ``--requeue``, charging its requeue limit), not ``PREEMPTED``. The nodes
  that were still running are freed for the preemptor.
* **A user cancel during the grace wins.** After ``scancel`` the job ends as the
  user's cancel, not as preempted.
* **Suspending is refused.** ``scontrol suspend`` on a job in its grace fails.
* **The preemptor waits.** It stays at the front of the queue until the grace
  and kill wait finish (see the :ref:`kill wait note <kill-wait-steps-caveat>`
  for the steps' share of that wait). No other job is placed on the
  victim's nodes, no second preemptor selects the same victim, and idle-fill
  reclaim (:doc:`idle-fill-scheduling`) waits for the grace too.
* **A grace shortened by the time limit** still ends as a preemption, not a
  time limit. The deadline is fixed when the warning is sent, so lowering the
  job's ``TimeLimit`` during the grace does not shorten it. As a backstop, if
  the job is still running once its deadline and the final kill wait have both
  passed (for example because the preemption keeps failing), the time limit and
  inactivity watchdogs stop it as they would any other job.

Where no grace is given, the victim is preempted at once and the controller
continues as if ``GraceTime`` were ``0``:

* Nodes managed by the Kubernetes operator (``spur-k8s``) cannot deliver the
  warning, so a victim on such a node gets no grace.
* A node running a ``spurd`` that predates the feature does not advertise the
  ``signal-job`` capability, so a victim on it gets no grace, and the controller
  logs a warning naming the node. See :ref:`the upgrade notes
  <preempt-grace-upgrade-notes>` before setting ``GraceTime``.

The victim's nodes stay occupied for the grace plus, at worst,
``kill_wait_secs``, and the preemptor waits that long, so set ``GraceTime`` to
what a victim needs to checkpoint and no higher.

.. _qos-preempt-same-qos:

**Preempting within a QOS**

The rank test is strict, so two different QOSes with equal ``priority`` can
never preempt each other. There is one deliberate exception: a QOS that lists
*its own name* in its ``preempt`` field may preempt its own jobs. This is the
only way to express "work in this tier may displace older work in the same
tier", since a strict rank test can never hold between a QOS and itself.

.. code-block:: bash

   sacctmgr modify qos name=burst set preempt=burst

Use ``modify``, not ``add`` — the allow-list is validated against existing QOS
names, so a QOS cannot name itself in the command that creates it.

Within one QOS the rank test can never separate two jobs, so **submit order
decides**: a pending job may only displace a job submitted before it. That order
never changes, so a victim requeued by preemption can never turn around and
preempt the job that displaced it. Without that rule a self-listing QOS using
``preemptmode=requeue`` would ping-pong indefinitely and neither job would
finish.

Among the jobs that pass every guard below, the scheduler builds a set of whole
nodes that lets the pending job run, as described under *Choosing among eligible
victims* below. At most one pending job triggers preemption per scheduling
cycle.

**Guards checked before a victim is selected**

Every guard below must pass. They are checked in this order, and the first
failure moves the scheduler on to the next candidate.

.. list-table::
   :header-rows: 1
   :widths: 30 70

   * - Guard
     - Condition to pass
   * - Node overlap
     - The pending job must need a node the running job currently occupies. A
       running job elsewhere in the cluster is never a candidate.
   * - Active reservation
     - If the running job is executing inside an active reservation, the
       pending job's partition ``priority_tier`` must be **strictly greater**
       than the running job's. Outside a reservation this guard does not apply
       and tiers are not compared at all.
   * - QOS allow-list and rank
     - The pending job's QOS must list the running job's QOS in ``preempt``,
       and must either outrank it on QOS ``priority`` or be that same QOS with
       the running job submitted earlier.
   * - Exempt time
     - The running job must already have run for its effective
       ``preempt_exempt_time`` — the QOS value, else the highest override among
       its matched partitions, else the global
       ``scheduler.preempt_exempt_time``. A job with no recorded start time
       gets no protection from this guard.

**Choosing among eligible victims**

The guards decide who *may* be preempted; they do not decide who *is*. The
scheduler subtracts selected jobs' exact held CPU, memory, and device allocations
from a private projection. Protected, suspended, completing, and other retained
allocations stay charged. A small request can therefore reclaim a share of a
node without evicting its other tenants. Nothing is evicted unless immediate
placement succeeds under the normal resource, partition, reservation, topology,
and handoff rules. If an eviction later fails partway, victims already evicted
stay evicted.

The scheduler first ranks candidate nodes to choose a preferred group of
victims. The rank is:

1. The highest QOS ``priority`` among eligible jobs on the node, lowest first.
2. The keys of ``scheduler.preempt_victim_order`` (below).
3. Node name.

A multi-node victim contributes to every candidate node it covers. The ranker
counts nodes whose eligible holders would all be selected, up to the remaining
node shortfall. This is a ranking estimate; protected allocations remain charged
in the placement trials that decide whether eviction can help.

The exact allocation search grows a prefix of jobs, ordered by QOS priority,
then preference for the ranked group, then the configured keys, node name, and
job ID. It checks placement after each addition and repeatedly removes victims
whose eviction is unnecessary. Idle-fill reclaim uses the same search.
Ordering never makes a job preemptable or exempt: eligibility and
``preempt_exempt_time`` are settled first.

.. code-block:: toml

   [scheduler]
   preempt_victim_order = ["least_work", "fewest_jobs", "hash"]

The keys above are the default, so the line is only needed to change the order.
Keys apply in the order listed: the first that tells two nodes apart decides, and
later keys only break ties, with node name last. An empty list ``[]`` ranks by node
name alone, which takes victims of equal QOS priority from the lowest-named node
first. The ranking estimate and exact allocation checks apply under ``[]`` too.

``fewest_jobs`` and ``least_work`` are compared per credited node, so a wide
job's benefit is capped at the nodes still needed. When ordering individual
jobs within the preferred group, the credit is its width capped by the request's
node count.

.. list-table::
   :header-rows: 1
   :widths: 20 80

   * - Key
     - Goes first
   * - ``least_work``
     - The pick that loses the least work per node freed. Work is the current run's
       elapsed time, less time spent suspended, times the nodes the job holds, summed
       over the node's new jobs. The run time restarts on a requeue, and a job with
       no recorded start time counts as no work. Whole nodes are counted, so ten
       small jobs sharing a node count as ten node-hours per hour.
   * - ``fewest_jobs``
     - The pick that evicts the fewest new jobs per node freed. A job the set
       already holds adds nothing.
   * - ``hash``
     - The node with the lowest stable 64-bit hash of the preempting job's ID and
       the node name. This removes the bias towards low node names while keeping a
       given decision repeatable; different preempting jobs spread over different
       nodes.

None of the keys reads the accounting database or fair-share; they use only what
the controller holds in memory.

For uniform requests, the selector calculates the resource shortfall on each
eligible node, chooses sufficient victim groups, and verifies the combined set
with the normal placement rules. Other placement shapes use a bounded fallback
that prunes unnecessary victims. Neither path guarantees a globally cheapest set.

Reclaim and QOS preemption have separate budgets, each allowing 2064 placement
trials and two million work units per cycle. Input limits bound copied metadata,
4096 nodes, and 1024 selected victims. A larger eligible pool can still yield a
small sufficient set within the work and metadata limits; unusually large
metadata can reach its own limit before the node count. Exhaustion evicts nothing and logs a deferred-selection
warning, distinct from finding that no eligible victims can help. Complex requests
can remain pending at these limits. Reclaim skips the allocation snapshot when
there are no eligible borrowed jobs.

``least_work`` comes first in the default because the cost of ``fewest_jobs`` grows
with the victim's width: with one node needed, it prefers one 64-node job, 64
node-hours lost, to two 1-node jobs on a single node. List ``fewest_jobs`` first to
prefer fewer evictions over less lost work.

On upgrade, with no configuration change, the recount and the default keys change
which victims are chosen and how many jobs are evicted, not only the order among
tied nodes. Set ``preempt_victim_order = []`` for node-name order among tied nodes.

**Comparison with Slurm**

.. list-table::
   :header-rows: 1
   :widths: 30 35 35

   * -
     - Spur
     - Slurm (``PreemptType=preempt/qos``)
   * - Preemption gate
     - QOS ``preempt`` allow-list plus a strictly higher QOS priority
     - QOS ``Preempt=`` allow-list
   * - Does fair-share affect preemption?
     - No — fair-share affects scheduling order only
     - No — fair-share affects scheduling order only
   * - Does job age affect preemption?
     - No
     - No
   * - Can priority alone trigger preemption with no QOS config?
     - No — preemption is disabled unless ``preempt_type`` is set, and always
       requires an explicit allow-list
     - No — QOS preemption always requires an explicit allow-list

Eligibility is therefore fixed by configuration in both schedulers: it does not
drift on its own as usage and queue times change.

**Example: two-tier system**

.. code-block:: bash

   # "burst" pool — high-throughput, low-priority, immediately preemptable.
   sacctmgr add qos name=burst priority=100 preemptmode=cancel

   # "priority" pool — reserved capacity; may preempt burst jobs only.
   sacctmgr add qos name=priority priority=10000 preempt=burst

   # "reserved" pool — guaranteed; cannot be preempted by anyone,
   # and cannot preempt anyone (no preemptmode, no preempt list).
   sacctmgr add qos name=reserved priority=50000

With this setup:

- A ``priority`` job preempts ``burst`` jobs because its QOS priority is higher
  and its allow-list contains ``burst``.
- A ``priority`` job cannot preempt ``reserved`` jobs (``reserved`` is not in
  ``priority``'s allow-list).
- A ``burst`` job never preempts anyone (empty allow-list).
- ``reserved`` jobs are never kicked out because no other QOS lists
  ``reserved`` in its ``preempt`` field. That is what provides the protection
  — not ``preemptmode=off``, which simply means "use the partition's action".

**Minimum exempt time**

To protect recently-started jobs from being immediately evicted, set
``preempt_exempt_time`` at the global, partition, or QOS level. Resolution
order: QOS > partition > global.

.. code-block:: bash

   # Global: no job can be preempted in its first 5 minutes.
   # (Set in spur.conf: scheduler.preempt_exempt_time = 300)

   # Per-QOS: burst jobs are protected for 2 minutes regardless of global.
   sacctmgr modify qos name=burst set preemptexempttime=120

   # Per-partition via scontrol (runtime, no restart needed):
   scontrol update PartitionName=gpu PreemptExemptTime=600

   # Clear a per-QOS override (revert to partition/global):
   sacctmgr modify qos name=burst set clearpreemptexempttime=1

   # Clear a per-partition override (revert to global):
   scontrol update PartitionName=gpu ClearPreemptExemptTime=yes

**Burst QOS pattern — overflow capacity**

A common design is to give users two pools: a *normal* pool with guaranteed
capacity, and a *burst* pool they can use for extra work when the cluster has
free nodes. Burst jobs run opportunistically and are kicked out as soon as a
normal job needs the slot.

The burst QOS is not a special feature — it is just a QOS with a very low
priority (so normal jobs always outrank it) that normal-pool QOSes list in
their ``preempt`` allow-list (so they are allowed to kick it out).

.. code-block:: bash

   # In spur.conf:
   [scheduler]
   preempt_type = "qos_priority"

   # Burst pool: very low priority; requeue so burst jobs go back to the
   # queue instead of being lost when kicked out.
   sacctmgr add qos name=burst priority=-5000 preemptmode=requeue

   # Normal pool: allowed to kick out burst jobs when it needs a slot.
   sacctmgr add qos name=normal priority=0 preempt=burst

With this setup:

- Users submit overflow work with ``--qos=burst``. Those jobs run on any
  free nodes.
- When a ``normal`` job arrives and a ``burst`` job holds the only available
  node, the ``burst`` job is sent back to the queue and the ``normal`` job
  starts. The burst job will restart automatically once a node is free again.
- ``burst`` jobs can never kick out ``normal`` jobs — ``burst`` has no
  entries in its ``preempt`` allow-list.
- A QOS that no other QOS lists in its ``preempt`` field (for example, a
  ``reserved`` tier) will never have its jobs kicked out, whatever the
  priorities are. Setting ``preemptmode=off`` on that QOS adds nothing — it
  only defers the action to the partition.

.. note::

   :doc:`idle-fill-scheduling` addresses the same waste — idle nodes while work
   waits — but decides differently. This burst pattern is opt-in: the submitter
   chooses ``--qos=burst``, and you maintain the allow-lists. Idle-fill is
   automatic and derived from quota, considering any job whose only obstacle is its
   QOS group node cap, with nothing for the user to opt into and no allow-list to
   keep current.

   The two coexist. A burst job runs inside its own quota, so idle-fill does not
   stamp it and it keeps counting toward every limit as it does today. To move an
   existing burst QOS onto idle-fill's reclaim path, set
   ``idlefillpreemptable=yes`` on it, which makes its jobs reclaimable even while
   inside quota. It defaults to ``no`` on every QOS.

.. _qos-resolution:

How a job's QOS is resolved
~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

At submit, Spur resolves the job's QOS in this order, matching Slurm:

1. **Explicit** ``--qos`` on the job. The named QOS must exist **and** be
   permitted. The usable names are the user's edit applied on top of the
   account's evaluated list (itself inherited down the account tree). With no
   list set anywhere above the user, any QOS may be named; the default is only
   what the job gets when it names none. A default does not add a name that
   the list left out. Otherwise the job is rejected with ``QOS 'X' does not
   exist`` or ``QOS 'X' is not permitted for user '…' under account '…'``.
2. Otherwise the **default QOS**: the user's own, else the nearest account's,
   when it exists and is permitted by the rule above. As in Slurm, a default
   that is not usable is ignored, and the job moves on to the next step, not
   to an account's default. Deleting a QOS clears the defaults that name it
   (see `Delete a QOS`_), so a user whose own default was deleted gets the
   nearest account's from then on.
3. Otherwise, when the association's evaluated list has exactly one QOS, that
   QOS.
4. Otherwise the cluster fallback **``accounting.default_qos``**, when it is
   permitted.
5. Otherwise, when a list applies to the association, the job is **rejected**
   (``no permitted QOS resolves for user '…' under account '…'``). A restricted
   association never runs a job with no QOS.
6. Otherwise, if ``accounting.require_qos`` is ``true``, the job is **rejected**
   (``no QOS specified and no default QOS is configured for this user/account``).
   If ``require_qos`` is ``false``, the job runs with no QOS.

.. note::

   A configured ``accounting.default_qos`` that does **not** name an existing QOS
   is a hard error, not a silent fallback. Create the QOS before referencing it.

Fair-share scheduling
---------------------

Fair-share scores determine how the scheduler prioritizes pending jobs. A user
who has consumed less than their entitled share receives a boost; one who has
consumed more is penalized. The score is computed from three inputs:

- **Account hierarchy** — accounts form a tree, and each account's effective
  share is its weight divided by the sum of its sibling weights, scaled by its
  parent's share. ``sshare`` displays the resulting per-user factors.
  ``sshare -u`` and ``sshare -A`` only choose which rows to print. ``NormUsage``
  stays that row's share of the usage the caller can see, and an account row
  keeps the account's full raw usage.
- **Usage decay** — older usage fades exponentially with a half-life set by
  ``scheduler.fairshare_halflife_days`` (default 14).
- **CPU + GPU billing** — a job's billable usage is the sum of its CPU-seconds
  and GPU-seconds. GPU time is billed 1:1 with CPU time; there is no
  per-resource billing weight. This is a deliberate simplification — add a
  configurable weight if your cluster's GPU-hours are significantly more
  valuable than CPU-hours.

The ``usagefactor`` on a job's QOS multiplies both CPU and GPU billable usage.

**Differences from Slurm's fair-share:**

- Spur's fair-share factor ranges from 0 to 100 (capped), where 1.0 means "you
  have used exactly your share." Slurm's ranges from 0 to 1, with 0.5 as the
  midpoint. The **ranking** of users is the same — both agree on who is over-
  and under-using — but the raw numbers are on different scales.
- ``sshare -l`` includes a ``GPURawUsage`` column showing GPU-seconds alongside
  ``CPURawUsage``. The ``RawUsage`` column is CPU-seconds only (not the combined
  billable total).

Associations
------------

An association is the ``(cluster, account, user, partition)`` tuple. Associations
are created implicitly by ``sacctmgr add user`` — there is no standalone ``add
association`` command. ``sacctmgr show association`` lists each account and each
user association, including share, the QOS allow-list, and default QOS.
``sacctmgr show user`` lists each person with their account, default account,
effective QOS, and per-association limits.

Limits resolve in two layers:

- **Association limits.** The per-association caps set on the user
  (``maxjobs``, ``maxsubmitjobs``, ``grpsubmit``, ``maxtresperjob``,
  ``grptres``, ``maxwall``) and the association's QOS allow-list together gate
  whether a submit is accepted.
- **QOS limits.** The limits on the job's resolved QOS layer on top of the
  association limits. Both sets are enforced: the submit gate checks the
  association's submit-count and per-job wall limits first, then the QOS limits,
  and rejects on the first breach it finds. A job must satisfy both the
  association and the QOS to be accepted, so a denial may carry an ``Assoc*``
  reason even when a QOS limit also applies.

Associations are managed via ``add user`` and inspected via ``sacctmgr show
association`` or ``sacctmgr show user`` (see `Show associations`_ and
`Managing users`_).

How a job's account is resolved
~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

At submit, Spur resolves the job's account in this order, matching Slurm.
When accounting is enabled but the association cache has not yet loaded
(e.g. just after controller startup, or while the accounting database is
unreachable), account validation cannot run yet: an account-scoped submit is
refused with a *transient* error (gRPC ``Unavailable`` / REST ``503``) rather
than a permanent rejection, so clients retry once the cache is populated. With
accounting disabled there are no associations to check:

1. **Explicit** ``--account`` on the job. Once the association cache has
   loaded, it must name an account the user is associated with, or the job
   is rejected — with ``user 'X' is not associated with account 'Y'`` if the
   user has other associations, or ``user 'X' has no account associations``
   if the user has none at all.
2. Otherwise the **user's default account**, if the user has one on file.
3. Otherwise, if ``accounting.require_association`` is ``true``, the job is
   **rejected** (``no account resolved for user 'X'``) once the cache has
   loaded and the user has no default on file — even if the user does have
   associations, just none flagged as their default. Before the cache loads
   this is transient (as above), since the default may still resolve. If
   ``require_association`` is ``false`` (the default), the job runs with no
   account.

TRES
----

TRES (Trackable RESources) are the countable quantities that limits are
expressed against. Spur ships a fixed built-in TRES table; there is no TRES CRUD.
List them with ``sacctmgr show tres``.

.. list-table::
   :header-rows: 1
   :widths: 16 24 60

   * - ID
     - Type
     - Meaning
   * - 1
     - ``cpu``
     - CPU cores.
   * - 2
     - ``mem``
     - Memory (MB).
   * - 3
     - ``energy``
     - Energy consumed.
   * - 4
     - ``node``
     - Whole nodes.
   * - 1001
     - ``gres/gpu``
     - GPUs.
   * - 1002
     - ``billing``
     - Billing units.

TRES strings appear in the ``grptres``, ``maxtresperjob``, and ``maxtresperuser``
values, comma-separated:

.. code-block:: text

   grptres=cpu=16,mem=32768,gres/gpu=8
   maxtresperjob=node=2,cpu=64

The three TRES caps differ by scope:

- **GrpTRES** (``grptres``) caps **aggregate** usage across all of an entity's
  jobs at once.
- **MaxTRESPerJob** (``maxtresperjob``) caps a **single job**.
- **MaxTRESPerUser** (``maxtresperuser``) caps a **single user's** total across
  their jobs.

.. _tres-zero-dimension:

A TRES dimension of 0 is ignored, not "block all"
~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

Unlike a ``0`` job-count or wall limit (:ref:`limit-values`), a TRES dimension
set to ``0`` does not block: the gate compares only dimensions whose cap is
above zero, so ``maxtresperjob=cpu=0`` leaves CPU uncapped rather than rejecting
every job. This holds for all three TRES caps, on both QOS and account
associations, and other dimensions in the same value are still enforced —
``maxtresperjob=cpu=0,gres/gpu=4`` caps GPUs and ignores CPUs.

A resource therefore cannot be denied by capping it at ``0``. To keep jobs off a
resource, leave it out of what they request; to stop a scope from having any job
accepted, use ``maxsubmitjobs=0`` — it rejects every submission outright, so
nothing is queued.

.. _grptres-node-packing:

GrpTRES node= counts distinct nodes, not per-job node requests
~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

``grptres=node=N`` caps the number of **distinct physical nodes** a QOS or
account may occupy at once — not the sum of each running job's requested node
count. Two running jobs that share a node count that node once; jobs on
disjoint nodes each count their own. A new job is admitted if it can be
satisfied without pushing the group's distinct-node count over the cap,
whether by using brand-new nodes or by packing onto nodes the group already
occupies that still have free CPU/memory/GPU capacity — so a group is never
blocked from all further scheduling just because its existing jobs happen to
use only part of each node's resources. Placement honors this: when a job is
admitted on the basis that it can pack onto specific already-occupied nodes,
scheduling actually places it there (as if those nodes had been given as an
additive ``--nodelist``), rather than spreading it to an idle node elsewhere
in the cluster and silently exceeding the cap. The cap is checked again when
the job starts, on the nodes it got (see :ref:`limits-charged-at-start`): a
node the group already occupies adds no node, and a job whose nodes would take
the group over the cap is not started. Several jobs that fit only by packing
may be steered to the same nodes; one that no longer fits there once the
earlier ones start waits for a later pass. Packing applies only when a
node cap is configured for that QOS or account; without one, jobs are placed
as if the group held no nodes. An occupied node counts toward packing only if
the job would also fit under the
:doc:`partition cap <partition-resource-limits>` there, in one of its
partitions that contains the node. When the job packs entirely onto occupied
nodes it runs there, even if a higher ``priority_tier`` partition in its
``--partition`` list has room elsewhere: keeping within the node cap takes
precedence over tier order. ``MaxTRESPerJob``'s and
``MaxTRESPerUser``'s own ``node=`` caps are unaffected by this and always use
a job's actual requested node count, since they bound a single job's or
user's own footprint rather than group-wide capacity reuse.

Scripted output
---------------

``sacctmgr show`` prints a column-aligned table for reading. For scripts, three
Slurm flags change that rendering; they are global, so they may appear anywhere on
the command line, including after the entity and its ``key=value`` filters. The
same holds for ``add``, ``delete``, and ``modify``: a global flag among their
``key=value`` pairs is parsed as a flag, not absorbed as a pair. An
**unrecognised** token there is now an error naming the argument, where earlier
releases silently absorbed it — and, if a ``key=value`` pair followed, dropped
that pair too.

.. list-table::
   :header-rows: 1
   :widths: 26 74

   * - Flag
     - Effect
   * - ``-n``, ``--noheader``
     - Omit the header line and its dashed rule.
   * - ``-p``, ``--parsable``
     - Print fields ``|`` delimited, **with** a trailing ``|``.
   * - ``-P``, ``--parsable2``
     - Print fields ``|`` delimited, **without** a trailing ``|``.

.. code-block:: bash

   sacctmgr -n -P show qos format=Name,Priority,MaxWall
   sacctmgr -n -P show qos format=Name,Priority | cut -d'|' -f1

The trailing delimiter is the only difference between ``-p`` and ``-P``, and it
changes the field count that ``cut``, ``awk``, and ``IFS`` splitting see. Choose
one deliberately. Delimited output keeps empty fields as empty, so a row whose
last columns are unset still carries its separators and the field count stays
stable across rows.

Delimited output ignores column widths and truncation, so a long value is printed
in full rather than clipped to fit a column.

Field values are not escaped. A free-text field carrying a literal ``|`` (an
account ``Descr``/``Org``, or a transaction's ``Info``) shifts every field after
it, so ``cut -d'|'`` reads the wrong column. Slurm behaves identically; treat
delimited output as unambiguous only when the fields you select cannot contain ``|``.

.. note::

   ``-p`` and ``-P`` work for ``show account``, ``show qos``, ``show association``,
   and ``show txn``. For ``show user`` and ``show tres``, Spur does not model the
   columns, so it refuses the flag with an error naming the entity rather than
   printing padded text a script cannot parse. ``-n`` works for every entity.

   Passing both ``-p`` and ``-P`` gives ``-P``. Slurm applies whichever came
   last; the flag order is not visible here, so the no-trailing form wins.

Managing nodes at runtime
-------------------------

Change a node's state at runtime with ``scontrol update``; the equivalent Slurm
command is ``scontrol update NodeName=…``.

.. code-block:: bash

   scontrol update nodename=gpu001 state=drain reason="maintenance"
   scontrol update nodename=gpu001 state=resume
   scontrol update nodename=gpu001 state=down reason="hw fault"

Accepted node states are ``drain`` (finish running jobs, accept no new ones),
``resume`` (or ``idle`` — return to service), and ``down`` (mark unavailable). An
unrecognized state defaults to idle with a warning.
An allocated node reports ``DRAINING`` until its last CPU or device allocation
is released, then reports ``DRAINED`` in ``scontrol show node`` while keeping
the administrative reason. An empty node enters ``DRAINED`` immediately.

To remove a departed node's record, use any of these forms. Removal works
even when its agent or container no longer exists:

.. code-block:: bash

   scontrol delete NodeName=gpu001
   scontrol delete node=gpu001
   scontrol delete node gpu001
   spur node remove gpu001

These commands use the existing native node-removal RPC and its checks for
allocated running, completing, or suspended jobs. Drain a node and wait for
its jobs to finish before removing it. A removed node registers again on its
agent's next heartbeat or start unless ``admission.node_names`` excludes it; to
keep it out, use :ref:`configured-node-list`.
``NodeName=`` accepts a hostname, a comma-separated list, a hostlist such as
``gpu[001-004]``, or ``ALL`` for every registered node. A malformed hostlist with
an empty component, such as ``gpu[]`` or ``gpu[1,]``, is rejected before
connecting.
Overlapping targets are removed once, in the order of
their first appearance. A failed removal is reported per node; remaining
nodes are still attempted, and the command exits unsuccessfully if any
removal fails. An empty cluster with ``ALL`` is also an error.

``scontrol delete`` accepts one entity and one target as ``key=value`` or
``key value``. Entity keys are ``NodeName``, ``PartitionName``, and
``ReservationName``; like Slurm, they ignore case and accept any prefix of at
least three characters. For example, ``nod``, ``node``, and ``NODENAME`` all
select nodes, ``par`` and ``partition`` select partitions, and ``res`` and
``reservation`` select reservations. Target names retain their case. A target
is required: ``scontrol delete node`` alone is an error. Node targets accept
the same host lists and ``ALL`` in either syntax. Named Slurm ``NodeSet`` groups
are not expanded.

For a removal reason or to evict active jobs, use
``spur node remove <hostlist> --reason "decommissioned"`` or its ``--force``
option. Node removal requires Administrator when the caller has a verified
identity; see :ref:`privileged-operations`.

.. _removed-node-keep-out:

Removal does not stop the agent or change ``spur.conf``. A ``spurd`` that
keeps running after its node is removed stays out: its heartbeats are refused,
and it logs ``node <name> was deleted; restart its spurd to add it back``
instead of registering again (once, and again after a controller outage). A
forced removal also kills (SIGKILL) the node's evicted jobs on that ``spurd``,
and any job it still reports is killed again on each refused heartbeat.
Restarting ``spurd`` (or rebooting the host) adds the node back, as a
restarted ``slurmd`` re-creates a deleted Slurm dynamic node. To keep a host
out for good, also stop and disable ``spurd`` on it, for example with
``systemctl disable --now spurd``. This is not a security control; with token
admission, also revoke the host's admission token (``spur token revoke``).

Each ``spurd`` process sends a random instance ID, so the controller can tell
a restart from the process that was running when the node was removed. The
record of which ``spurd`` to keep out is replicated and survives a controller
restart or failover. Nodes registered by agents older than this release, or by
the Kubernetes operator, send no instance ID and register again on their next
heartbeat as before.

During a rolling upgrade, keeping a removed node out is best effort: controllers
older than this release drop the instance ID from the log entries they store
and forward. Once every controller runs this release, restart each ``spurd``
(or let a heartbeat reach the leader, which asks agents it has no instance for
to register again) before relying on removals to stick.

Slurm restricts this command to dynamic nodes without running jobs or
reservation membership; Spur uses its native registered-node removal rules and
does not currently guard reservation membership.

.. note::

   Partitions can also be created, updated, and deleted at runtime with
   ``scontrol create/update/delete PartitionName=``. These changes persist across
   restarts, but the next ``scontrol reconfigure`` resets partitions to
   ``[[partitions]]`` in ``spur.conf``. See :ref:`runtime-partitions` and
   :doc:`configuration`.

Auditing administrative actions
-------------------------------

Every mutating action a user takes against the controller is recorded in the
accounting database's ``txn`` (transaction) log, capturing **who** ran the
command, **from where**, **when**, and the **outcome**. Recording is
best-effort: a database outage never blocks the operation itself.

Coverage is a property of the RPC pipeline, not of individual commands. A single
layer in front of every controller and accounting RPC writes the row, so no
mutating action is left unaudited by omission; a newly added RPC fails the test
suite until it is explicitly classified as mutating, read-only, or internal, and
a mutating one fails until it also names the object it acts on.

That is coverage, not durability. The write itself is best-effort, so an action
can still be applied and its row lost — see `When a row is lost`_ below.

The REST API is covered by the same rule rather than a parallel one: its submit
and cancel endpoints dispatch into those controller handlers, so a REST mutation
is recorded with the same actor, target and outcome as the equivalent
``sbatch``/``scancel``, and shows ``api`` as its **Source**.

This goes well beyond stock Slurm. Slurm's ``txn_table`` records only
``slurmdbd``-side entities (accounts, users, associations, QOS, clusters, TRES);
``scontrol`` node, partition, and reservation operations appear in no table at
all. Spur records all of them, and additionally records denied and failed
attempts rather than only committed ones.

Audited entities are ``node``, ``job``, ``partition``, ``reservation``,
``account``, ``user``, ``qos``, ``token``, ``cluster`` (k0s lifecycle), and
``config`` (``scontrol reconfigure``).

Deliberately **not** recorded: daemon-to-daemon traffic (node registration,
heartbeats, job-status reports, accounting job records) and the high-rate client
calls ``srun``/``salloc`` make per step or per poll (job keepalive, step create
and complete). These would bury operator actions; enable
``logging.audit_rpcs`` (below) if you need them.

Each record captures:

- **Time** — when the action was attempted.
- **Actor** — the requesting user. Under ``auth.mode = required`` this is the
  JWT-verified identity; under the default ``permissive`` mode an unauthenticated
  caller's asserted name is used when the request carries one (see ``Verified``).
  A verified credential always wins over an asserted name.
- **Verified** — ``yes`` only when a JWT identity was cryptographically verified;
  ``no`` for permissive/disabled anonymous callers (asserted, trust-on-wire) and
  for internal ``system`` actions such as the expired-reservation purge.
- **Peer** — the address the request arrived from. Often the only attribution
  left for an unauthenticated caller under ``permissive``, and what lets a host's
  login records be matched against a Spur action.

  Under Raft HA a client may reach a non-leader, which forwards to the leader;
  the hop replaces the client's connection, so **Peer** is then the forwarding
  controller. Such rows carry ``"forwarded": true`` in **Info** so a controller
  address is never mistaken for the caller's. The caller itself is still
  attributed correctly — the credential survives the hop, so **Actor** and
  **Verified** are unaffected. To recover the client address in that case,
  enable ``logging.audit_rpcs``: the controller the client actually reached logs
  the request with its real peer.
- **Action** — ``create``, ``update``, or ``delete``. ``sacctmgr add`` and
  ``sacctmgr modify`` reach the same RPC as an upsert, so the verb recorded is
  the one the write actually performed: adding an account that already exists is
  logged as ``update``, not ``create``.
- **Where** — the target, rendered ``entity_type:entity_name`` (e.g.
  ``node:node07``). Jobs are named by their id, and credentials by their token
  id — never the secret.

  A mutating RPC records its target, and a test enforces that: a newly added one
  cannot ship with a blank name. The exceptions are the actions that have no
  single target, where the name is permanently blank — ``scontrol reconfigure``
  and bringing the embedded k0s cluster up or down. Filter those with
  ``Entity=`` rather than ``Name=``.
- **Outcome** — ``success``, ``denied`` (permission/ownership rejected), or
  ``error`` (validation or other failure). Unlike Slurm, which logs only
  committed transactions, Spur also records denied and failed attempts.
- **Info** — a JSON payload of the requested parameters (and the error message on
  failure). These are the values as requested, before server-side normalization.

  For the accounting entities, a modification also carries a ``changed`` object
  of ``{column: {from, to}}`` for the columns the write actually moved, read
  under lock in the same transaction. This is what answers "what was the QOS
  wall time before?". The Raft-backed entities record the request only; their
  prior state is not available to the handler.
  Job scripts, environments, and credential material are deliberately excluded,
  so the log can be read by anyone who can read the rest of the accounting data
  without leaking job contents or secrets. Populated alongside **Where**.
- **Source** — ``api`` for external RPC/CLI callers, ``system`` for internal
  maintenance.

.. note::

   ``spur token user`` cannot be audited. It signs a JWT locally from
   ``auth.jwt_key`` without contacting the controller, so no server-side record
   of it can exist. Treat read access to ``auth.jwt_key`` as equivalent to the
   ability to mint an admin credential.

When a row is lost
~~~~~~~~~~~~~~~~~~

This depends on where the changed object lives, and the two halves differ.

**Accounting entities (account, user, QOS) cannot be applied unrecorded.** Their
rows live in the same database as the ``txn`` table, so the audit row is written
inside the very transaction that changes them: both commit or neither does. If
the row cannot be written the command fails, which is deliberate — a cluster
whose audit backend is unreachable should stop accepting administrative changes,
not make them silently. This adds no outage exposure that was not already there,
since those commands already fail when PostgreSQL is down.

**Everything else is still best-effort.** Node, job, partition, reservation,
token and cluster state lives in the Raft log, not PostgreSQL, so there is no
shared transaction to join. Those rows are written after the fact: the write is
retried three times over roughly half a second, and a failure past that is
logged and abandoned. A controller that dies between applying the action and
finishing the write loses the row with no log line at all, because the process
is gone. Denied and failed attempts are recorded this way for every entity,
since nothing changed and no transaction was opened.

Two counters on ``/metrics/audit`` make this visible rather than leaving it to
whoever reads the controller log:

.. code-block:: text

   spur_audit_rows_written_total   rows persisted
   spur_audit_rows_dropped_total   rows abandoned after retries

Alert on ``spur_audit_rows_dropped_total`` increasing. Any increase means the
log is incomplete for that window, and the controller log names the actor,
action and entity of each row that was dropped.

Who drained a node
~~~~~~~~~~~~~~~~~~

Node state changes are recorded twice, for different questions. The ``txn`` log
holds the **history** — every drain, resume, and failed attempt, which can be
searched by actor across entities. The node record itself holds the
**current** reason's attribution, shown by ``sinfo -R`` and
``scontrol show node`` without needing
the accounting database at all:

.. code-block:: bash

   # Current state: who set the reason this node is down for, and when.
   sinfo -R

   # History: every node action, including resumes and rejected attempts.
   sacctmgr show txn Entity=node Name=node07 format=Time,Actor,Action,Outcome,Peer,Info

Viewing the log
~~~~~~~~~~~~~~~~

List records with ``sacctmgr show txn`` (aliases: ``transaction``,
``transactions``), modeled on Slurm's ``sacctmgr show transaction``:

.. code-block:: bash

   sacctmgr show txn
   sacctmgr show txn Actor=alice Action=delete
   sacctmgr show txn Entity=node Name=node07 Outcome=denied
   sacctmgr show txn Peer=10.11.99.42
   sacctmgr show txn Start=2026-01-01 End=now-1hours
   sacctmgr show txn format=Time,Actor,Action,Where,Outcome,Verified,Peer,Info

Filters are ``Actor=``, ``Action=``, ``Entity=`` (entity type), ``Name=`` (entity
name), ``Outcome=``, ``Peer=``, ``Start=``, ``End=``, and ``limit=``.
``Start``/``End`` accept the same formats as ``sacct`` (``YYYY-MM-DD``, ISO
datetime, ``now-Ndays``/``now-Nhours``). ``limit=`` defaults to 1000 and is
capped at 10000 rows per query (larger requests are clamped). The default columns
match Slurm (``Time,Action,Actor,Where,Info``); additional ``format=`` fields are
``Outcome``, ``Verified``, ``Source``, ``Peer``, ``ID``, and ``ActorUID``.

.. note::

   ``ActorUID`` is recorded only when the kernel vouched for it, which means the
   native ``spur`` plugin's peer-credential path. A JWT carries whatever UID the
   token was minted with, so under ``plugin = "jwt"`` the column is blank and
   ``Actor`` is the attribution — a blank UID never means the caller was root.
   The same rule governs the ``reason_uid`` that ``sinfo -R`` renders for a
   drained node, which shows ``Unknown`` in that case.

``Peer=`` matches on the ``host:port`` boundary, so a bare address finds every
ephemeral port that host connected from, while ``10.0.0.4`` does not also match
``10.0.0.42``. Both plain and bracketed forms are matched, so a bare IPv6
address finds the ``[2001:db8::1]:6817`` form it is stored as.

.. note::

   The controller listens dual-stack, so an IPv4 caller arrives as the mapped
   address ``::ffff:10.0.0.42``. Peers are recorded unwrapped to plain
   ``10.0.0.42``, so search for the address you know rather than the mapped
   form. Rows written before this normalization store the mapped form and are
   found by querying ``Peer=[::ffff:10.0.0.42]:<port>``.

.. note::

   Reading the log requires the **Operator** or **Administrator** role, matching
   Slurm's restriction on ``sacctmgr show transaction``. It is gated more tightly
   than ``sacct`` job history because a reader learns the cluster's full
   administrative history — every user's actions and the addresses they came
   from.

   As with the accounting mutations, an *unauthenticated* caller is still
   admitted: ``auth.mode = permissive`` and ``disabled`` trust the client by
   design. Confidentiality against untrusted callers therefore still requires
   ``mode = required``, which is what makes the role check bind.

Logging every RPC
~~~~~~~~~~~~~~~~~

The ``txn`` log covers mutations. To log every **authenticated** controller RPC,
reads included, set ``logging.audit_rpcs``:

.. code-block:: toml

   [logging]
   audit_rpcs = true

Each request emits one line on the ``audit_rpc`` tracing target with the method,
authenticated user and UID (under the same rule as above), peer address, and
outcome. This is the equivalent of
Slurm's ``DebugFlags=AuditRPCs`` and is off by default for the same reason: on a
busy cluster it is the highest-volume log Spur produces, since it includes
``squeue``/``sinfo`` polling and node heartbeats. The dedicated target lets it be
routed to its own file rather than mixed into the controller log.

.. note::

   A request whose credential is missing, malformed, expired, or forged is
   refused during authentication, before either audit tier runs, so it appears
   in neither this stream nor the ``txn`` log. Those refusals are instead logged
   **unconditionally** at warning level on the controller's main log, with the
   path, peer address, and reason — they are not gated behind ``audit_rpcs``,
   because a rejected credential is worth recording on every cluster.

   Slurm behaves the same way: its ``AUDIT_RPCS`` line prints the *authenticated*
   user and so runs only after the credential verifies, while a failure is
   reported separately as an error (``Protocol authentication error``). Refused
   credentials also get no ``txn`` row deliberately — there is no verified actor
   to attribute one to, and letting unauthenticated traffic insert rows would
   give an unauthenticated caller a way to grow the database.

Retention
~~~~~~~~~

The log grows without bound by default. Set ``accounting.txn_retention_days`` to
have the controller (leader) periodically delete records older than the given
number of days:

.. code-block:: toml

   [accounting]
   txn_retention_days = 365

Leaving it unset (the default) or ``0`` keeps records forever, matching Slurm's
default purge-off behavior; a positive value enables the purge.

.. _preemption-outcome-export:

Preemption outcome export
-------------------------

:doc:`/user-guide/monitoring-jobs` describes the preemption outcome counts.
With accounting enabled, the controller leader also exports each requesting
job's counts to PostgreSQL, where ``sreport preemptions`` reads lifetime totals
per requesting user and account.

Every ten seconds the leader exports up to 1000 jobs whose counts changed. A
job's counts and its rollups commit in one transaction, keyed by job ID
and submission time, so a repeated or older export does not count twice and a
reused job ID starts a new key. The requesting user and account are fixed at
the first export: a later account change on the job does not move counts
already recorded, and those stay visible to the original account's coordinator.

A job whose export fails is logged and skipped; later jobs keep exporting. Each
export has a 10-second attempt deadline, including connection acquisition, with
a 5-second lock wait and an 8-second statement timeout. A job whose export times
out ends that pass, and the next pass starts after it. A database connection
failure ends the pass until the next tick.

While accounting is enabled, a finished job with counts stays in the controller
past ``terminal_job_retention_secs`` until its latest counts are exported, so an
accounting outage grows controller memory and snapshots. ``sdiag`` and two
scheduler metrics show the jobs held past retention this way:

.. list-table::
   :header-rows: 1
   :widths: 50 50

   * - Metric
     - Meaning
   * - ``spur_scheduler_preemption_exports_pending``
     - Finished jobs past retention kept until their counts reach accounting.
   * - ``spur_scheduler_preemption_export_oldest_seconds``
     - Age of the oldest of those jobs, from its end time.

If a job's counts are still not exported 24 hours after
``terminal_job_retention_secs`` would have evicted it, the job is evicted anyway,
with a warning in the controller log; those counts never reach the rollups. A
rising pending count or an oldest age near that limit means exports are failing.

The controller checks up to 100 open checkpoints per pass, continuing from the
previous page and starting over after reaching the end. Retained jobs do not
prevent later checkpoints from being checked. The scan uses the same database
and client timeouts as exports; cleanup stops on the first stalled write and
resumes on the next pass. After reading each nonempty page, the controller
confirms leadership with a quorum and waits for Raft apply to catch up before
checking job history. When the controller no longer holds a job, its remaining
open observations are closed as ``ended_other`` /
``unknown``, with a warning in the controller log. This covers a job evicted by
the limit above and one evicted by an older controller. The scan position is
kept in memory; it adds no Raft writes.

Job history also stores each job's counts in ``preemption_usage``, written when
the job ends and by the accounting reconcile pass. ``sacct`` does not show them;
the ``GetJobHistory`` API returns them. Rollups survive job-history deletion,
account deletion, and fairshare resets. The per-job checkpoint table has one row
per requesting job and is not pruned.

Exports, report reads, and export acknowledgements add no Raft writes. A
requesting launch with tracked preemptions adds at most one log entry to confirm
the outcome, independent of the number of victims; a failed write is retried
without counting twice.

Declarative management with Ansible
-----------------------------------

The Spur toolkit ships an Ansible role, ``spur_accounting_mgmt`` (playbook
``manage_accounts.yml``), that applies accounting entities declaratively. Because
``sacctmgr add`` upserts, the role is idempotent across re-runs. It requires
``spur_accounting_enabled=true`` and reads three list variables —
``spur_qos``, ``spur_accounts``, and ``spur_users`` — plus their ``_absent``
counterparts for removals.

Entities are applied in dependency order — **qos → accounts → users** — and
removed in reverse — **users → accounts → qos**.

.. code-block:: yaml

   spur_qos:
     - { name: high, priority: 100, maxwall: 1440 }
   spur_accounts:
     - { name: research, description: "Research group", fairshare: 100 }
     - { name: ml, parent: research, fairshare: 50 }
   spur_users:
     - { name: alice, account: ml, defaultaccount: ml }
     - { name: bob, account: research, adminlevel: Operator }

See :doc:`/deployment/ansible` for running the toolkit playbooks.

Authentication and admission tokens
-----------------------------------

User authentication
~~~~~~~~~~~~~~~~~~~~~

The ``[auth] plugin`` field selects how the controller establishes a caller's
identity:

``none``
   Trust the caller's local UNIX identity — the ``whoami`` user with its real UID
   and GID. A caller with UID 0 is treated as admin. No cryptographic
   verification is performed.

``jwt``
   Require a signed JSON Web Token. Tokens carry the subject, UID, admin flag, and
   expiry, and are signed with the configured key (HS256). Expired tokens are
   rejected as ``token expired``; malformed ones as ``invalid token``.

.. code-block:: toml

   [auth]
   plugin = "jwt"
   jwt_key_file = "/etc/spur/jwt.key"

``jwt_key_file`` reads the signing secret from a file, ignoring a single trailing
line ending. ``jwt_key`` gives the secret inline instead — its value is used
literally, so a path written there is the secret rather than a file to read.
Setting both is rejected at startup. Only ``none`` and ``jwt`` are supported.

Admission tokens for node join
~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~

Admission tokens gate which nodes may register with the controller, distinct from
user authentication. They are enforced only when ``[admission] mode`` is
``token``; the default ``open`` lets any node register.

.. code-block:: toml

   [admission]
   mode = "token"

Manage tokens with ``spur token``, which talks to the controller on port 6817:

.. code-block:: bash

   spur token create --ttl 24h
   spur token list
   spur token revoke <token_id>

``spur token create`` prints the token to stdout. ``spur token list`` shows each
token's ID, creation time, expiry, and status (``active`` or ``revoked``).

``--ttl`` accepts a duration suffixed with ``d`` (days), ``h`` (hours), ``m``
(minutes), or ``s`` (seconds), or a bare integer number of seconds. Omitting
``--ttl`` creates a token that never expires.

See Also
--------

- :doc:`configuration`
- :doc:`/user-guide/submitting-jobs`
- :doc:`/deployment/ansible`
