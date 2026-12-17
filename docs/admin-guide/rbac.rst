Roles and operators
===================

This page is the long form of ``[auth]`` roles in :doc:`configuration`.

Spur binds a verified identity to one of four roles. Sites assign those roles;
they cannot invent new ones. The role set is the same whichever
authentication plugin is in use.

* **User** — submit and manage own jobs.
* **Coordinator** — reserved for a future grant hierarchy. Not assigned today.
* **Operator** — manage jobs, reservations, and accounting records. Cannot
  drain/remove nodes, change partitions, mint admission tokens, or reconfigure
  the cluster.
* **Administrator** — full control-plane tenancy.

Binding
-------

Spur checks several sources for each authenticated caller and grants the
highest role any of them yields. A caller who matches nothing is a User.

Three sources apply whether ``[auth] plugin`` is ``"jwt"`` or ``"spur"``:

``[auth] cluster_admins``
   Usernames listed in ``spur.conf`` are Administrator.

``[auth] admin_groups`` and ``[auth] operator_groups``
   Group names listed in ``spur.conf``. A caller in a listed group is
   Administrator or Operator respectively. Membership is read from the
   verifying host's own user directory (``/etc/group``, LDAP, SSSD — whatever
   NSS is configured to use there), so the controller and each agent must be
   able to resolve the caller's groups. Names are matched case-insensitively.

Accounting admin level
   The controller also grants Operator or Administrator to a user whose
   accounting record says so — ``sacctmgr modify user name=bob set
   adminlevel=Operator`` (or ``Admin``); see :doc:`accounting`. ``spurctld``
   reads these records from PostgreSQL into an in-memory cache rather than
   querying the database on every RPC. Until the first successful load — the
   first moments after startup, or if the database never answers — accounting
   is not consulted and the caller is treated as a plain User. Spur denies
   rather than guesses, so a privileged command may be refused briefly after a
   restart; retry once the controller has finished loading. After that first
   load, a later database outage keeps the last snapshot.

The remaining source depends on the plugin.

With ``plugin = "spur"``, the credential mint takes the caller's UID from the
kernel and never marks anyone an administrator, so there is no admin flag to
grant a role. Instead, a caller the mint verified as UID 0 (root on the local
host) becomes Administrator, but only if you opt in by setting
``allow_uid_zero_administrator = true`` under ``[auth]`` in ``spur.conf``. It
is off by default: root on a login node is not automatically root on the
cluster. JWT user tokens, including ``spur token user --admin``, are refused
on this plugin.

With ``plugin = "jwt"``, a token carrying the ``admin`` claim — minted by
``spur token user --admin`` — is Administrator. ``allow_uid_zero_administrator``
has no effect here, because a JWT only asserts a UID; nothing has verified it
against the kernel.

Agents apply the same rules, except that they have no accounting database, so
the accounting admin level never applies on a node. They use
``cluster_admins``, the two group lists, and — depending on the plugin — the
JWT ``admin`` claim or verified UID 0, when deciding who may attach to, exec
in, or stream a job.

By default every caller sees every job, every user and account, every
reservation, and every ``scontrol show assoc_mgr`` scope, as a stock
``slurm.conf`` does. ``[auth] private_data`` narrows this, matching Slurm's
``PrivateData``: ``"jobs"`` pins a User's job reads, including ``sacct``,
``sprio``, and ``sreport job`` sizes, to their own jobs, ``"usage"`` pins
``scontrol show assoc_mgr`` and the usage and fairshare figures in ``sshare``
and ``sreport`` utilization (the user and account rows of those commands follow
``"users"`` and ``"accounts"``; see :ref:`private-data`), ``"users"`` pins
``sacctmgr show user`` to the caller, ``"accounts"`` shows a coordinator only
the accounts they coordinate, and ``"reservations"`` pins ``scontrol show
reservation``. A coordinator also sees jobs, usage, and associations in those
accounts. Operators and Administrators are exempt. A caller with no verified
identity is not restricted
either, so ``private_data`` is enforceable only under ``plugin = "spur"`` with
``mode = "required"``. See :ref:`private-data` for the full list of affected
commands. ``sreport preemptions`` applies both ``jobs`` and ``usage`` privacy:
either setting limits a User to their own rows and the accounts they coordinate.
These lifetime reports retain the requesting association from the first export,
even if the job's account is subsequently changed. ``"jobs"`` also limits what a
compute node sees, so ``spurd`` keeps other users' leftover job spools at startup
unless its own identity (``root`` on a standard install) is an Operator or
Administrator.

``CancelJob`` with no verified identity and an empty ``user`` is treated as the
in-cluster daemon (the Kubernetes operator) and can cancel any job. A named
unauthenticated user is still an ordinary owner check. REST cancel always
requires a Bearer token, so it does not have this hole. On a native-host
controller, do not leave gRPC reachable under ``permissive``: set
``mode = "required"`` so an unauthenticated empty-user cancel never reaches
the handler, and restrict port 6817 at the network layer either way.

Controller-to-agent RPCs carry a separate controller identity rather than a
user credential, and are not subject to any of the above. Each token is minted
for one agent: the controller Pings that agent, then stamps
``spur/<cluster>/agent/<hostname>`` and the advertised boot epoch. A captured
token is not valid on another agent.

See :ref:`privileged-operations` in :doc:`configuration` for which operations
require which role, and :doc:`/developer/native-credential-mint` for how
native credentials are issued and verified.

.. _rbac-k8s-jobs:

Kubernetes cluster jobs
-----------------------

``sbatch --k8s`` and ``salloc --k8s`` run a Kubernetes cluster as a job, and
the job's owner has root on its nodes. Only a **verified** Operator or
**Administrator** may submit one, from any binding source above, and only as
themselves: the owner is always the submitter. Anyone else is refused with
``PermissionDenied``.

Spur checks this again when the job starts, using the owner's accounting level,
root, ``cluster_admins``, and group membership. An owner who has lost the role
has the job cancelled with a reason. If accounting has not loaded or the group
lookup fails, the job waits instead. A grant that rested only on the submitter's
credential (a JWT ``admin`` claim or a native UID 0 credential) cannot be
re-read at start and stands.

When ``admin_groups`` or ``operator_groups`` is set, the controller reads the
groups of a cluster job's owner in a short-lived child process of its own
binary, at submit and at start. The child shows in ``ps`` and in process
accounting as ``spurctld --owner-groups <user>``. The controller needs ``/proc``
and permission to run its own binary for this. If the lookup cannot run, or does
not answer within five seconds, the job waits at start. At submit, the job
fails with an error that asks for a retry, but only when no other source grants
the role. A lookup that ran and reported an error, for example an unknown user,
counts as no groups.

A job cluster's admin kubeconfig (``spur k8s kubeconfig <job id | name>``) goes
to the job's owner and to Administrators, not to other Operators.

A verified identity is required. With none (``[auth] mode`` permissive) the owner
name is client-asserted, so the submit is refused; only ``mode = "disabled"``,
which turns authentication off entirely, admits a cluster job without one, and
then the start check permits the owner as well. See
:doc:`/deployment/managed-kubernetes` for the prerequisites and
:doc:`/user-guide/kubernetes-clusters` for the user view.
