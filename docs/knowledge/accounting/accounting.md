# Accounting Subsystem

Accounting runs inside `spurctld` (`crates/spurctld/src/accounting/`), backed
by PostgreSQL; shared models and QOS checks are in `spur-core`
(`accounting.rs`, `qos.rs`). Operator-facing behaviour (sacctmgr, limit
semantics, GrpWall, audit log, fair-share differences from Slurm) is documented
in `docs/admin-guide/accounting.rst`; this page covers what that page does not.

## Bring-up and outage semantics

- **Startup never blocks on the database.** `accounting::start()` returns the
  gRPC service immediately (reporting `UNAVAILABLE` with the current failure
  cause) and spawns `connect_with_retry`, which retries connect + migrate with
  capped exponential backoff. Only after success does `activate()` install the
  pool and spawn the notifier, reconcile, txn purge, and the four cache-refresh
  loops. Without the retry, a cold start with the database down would leave
  every cache unloaded for the life of the process.
- **Migrations are serialized across controllers.** `db::migrate` takes a
  transaction-scoped `pg_advisory_xact_lock` because it rewrites data and builds
  a unique index, so concurrent controllers sharing one database must not
  overlap. The lock releases even if the apply fails. Its two-int4 key space is
  distinct from the per-user bigint lock `add_user` takes.
- **Fail closed before the first load.** `ClusterManager::accounting_block()`
  holds jobs that name a QOS or account in `Pending` (`AccountingUnavailable`)
  until their caches have loaded once.
- **Fail open afterwards.** The QOS, association, fair-share, and GrpWall caches
  retain stale data when a refresh fails, so a later outage does not re-block
  scheduling. All four refresh on `fairshare_refresh_secs`.
- **GrpWall with no figure is unapplied.** `check_qos_limits` takes
  `consumed_wall_minutes: None` when consumption is unknown and skips the
  `grp_wall_minutes` cap, admitting jobs rather than halting the cluster.
- **Job records.** `AccountingNotifier` writes job start/end with retries; a
  write that exhausts them is left for the reconcile loop to repair.

## Job history window

- `push_active_in_window` compares the bare `end_time` column so that
  `idx_jobs_end_time` can serve it. Wrapping the column in an expression (for
  example `COALESCE`) stops the index qualifying.
- `idx_jobs_end_time` only helps a window that starts recently, where few rows
  have a later `end_time`. For a window that ends long ago the planner walks
  `idx_jobs_submit_time` back from the window end, and reads all earlier
  history when fewer rows match than the limit. No btree serves the overlap of
  two time ranges. The scan holds one connection of the pool that job start
  and end writes share.
- `get_job_history` does not cache its statement (`persistent(false)`). The
  best plan depends on the window bounds and the limit, and a cached statement
  can settle on a generic plan that ignores `idx_jobs_end_time`.
- The window sees one row per job, written only by `record_job_start` and
  `record_job_end`, so a job has none until it first starts or ends.

## Limit semantics

- **`INFINITE` vs `0`.** `spur_core::accounting::INFINITE` (`u32::MAX`) on the
  wire means "no limit" and is stored as SQL `NULL`. A literal `0` means "block
  all". A stray negative in the DB (pre-sentinel data) is treated as unset.
  `limit_from_db()` (DB to in-memory) and `limit_to_wire()` (DB to proto) own
  this mapping.
- **A TRES dimension of `0` is uncapped**, the opposite of count/wall limits.
  `grp_node_is_sole_blocker()` (idle-fill eligibility) relies on this: it
  re-runs the full check with the group node cap zeroed. Never apply that trick
  to wall time, where `0` blocks everything.
- TRES caps compare with strict `>` (at the cap is allowed); `GrpWall` uses `>=`
  (at the budget is blocked).
- `TresRecord::parse` rejects unknown types and unit-suffixed values
  (`mem=1G`) instead of silently dropping them.

## QOS lists and defaults

Implemented in `spurctld/src/accounting/qos_level.rs`. An `allowed_qos` cell
stores an edit, not the evaluated list: NULL inherits, `a,b` replaces
(`QosLevel::Exact`), and `+a,-b` adds and removes on top of the parent
(`QosLevel::Adjust`). `evaluate_accounts` folds the edits from the root down
the `parent_account` chain, and `effective_user` applies the user's edit last.
The top of the tree is "every QOS" (`EffectiveQos::unrestricted`), so a removal
with no list above starts from every existing QOS name (`list_qos_names`) and
an add there leaves access open. An exact list left empty by `-` inherits
again. `default_qos` is the user's own (an empty string counts as unset), else
the nearest account's. A stored cell that does not
parse (legacy `+`/`-` names mixed with plain ones) reads as the exact names
stored (`parse_level`); `strip_name` leaves it untouched and `apply_write`
refuses a `qos+=`/`qos-=` on it. A legacy cell of only `+`/`-` names parses,
as an edit. A parent missing from `accounts` ends the walk, treating the
account as top of the tree.

"No list" and "an empty list" are different states, and the cache keeps them
apart: `association_maps` inserts an `allowed_qos` entry, even an empty set,
whenever a list applies, and `qos_permitted` reads a missing key as any QOS
and a present empty set as none. Change both together.

Every write that changes QOS grants takes one transaction-scoped advisory lock,
`lock_qos_grants` (`SCHEMA_LOCK_CLASS`, `QOS_GRANTS_LOCK_OBJ`): account and
user writes that restate `qos`, `defaultqos` or `parent`, `delete qos`,
`delete account`, and `db::migrate`, which takes it after the schema lock;
nothing takes the two in the other order. Under it, `stage_qos_write`
(`grpc.rs`) checks the named QOS exist and applies a `qos+=`/`qos-=` to the
stored edit. `QosWrite::names_to_check` exempts a removal of a name the stored
edit still lists, so an entry naming a deleted QOS can be removed; nothing
strips such entries automatically, since that could empty an exact list and
widen it. After the write, `check_qos_grants` re-evaluates the tree in the
same transaction and refuses:

- a parent that does not exist or is a sub-account of the account
  (`parent_problem`). `root` with no such account means top of the tree
  (`IMPLICIT_ROOT`);
- a `qos-=` that emptied an exact list when nothing above sets one
  (`emptied_exact_list`, `QosTree::is_limited`), since inheriting would
  allow every QOS;
- a default off the evaluated list for the account or a user directly in it
  (`defaults_without_access`). Like released Slurm (through 25.11),
  sub-accounts are not re-checked.

`delete qos` runs `strip_qos_references`, which drops the name from every edit,
clears defaults naming it, and returns each exact list it emptied
(`EmptiedList`). The delete is refused if there is any: an emptied list
inherits, which would widen an account or user the admin never named. Slurm
strips only the lists and lets an emptied one inherit; clearing defaults is
Spur's, so the nearest account default applies instead. Refusals that name
accounts or users go through `listed`, which stops at `MAX_LISTED`: a status
message travels in an HTTP/2 header block, and an oversized one reaches the
client as a protocol error instead.

`db::migrate` clears defaults naming a QOS missing from `qos` on every start,
for rows an older controller's `delete qos` left behind. It also runs
`pin_default_only_qos_scope` once, gated by `schema_migrations`: an older
controller limited a user with a default and no list on the user or their
direct account to that default, so the migration stores the default as the
user's list. Keep it one-shot; rerunning would restore a list an admin
cleared.

`delete account` is refused while `child_accounts` or `account_users` is
non-empty; the `users` foreign key would reject it anyway, with an opaque error.

At submit, `apply_default_qos` (`cluster.rs`) resolves a job with no `--qos` to
the association's default (own, else inherited, as one value from
`AssociationCache::resolve`) when it exists in `QosCache` and is permitted. As
in Slurm, an unusable default is skipped, never replaced by an account's. Then
the only existing QOS on the list, then `accounting.default_qos` when
permitted. With a list and none of these, the job is rejected; with no list,
only `require_qos` rejects it.

## QOS enforcement points

1. **Submit gate** (`check_qos_submit_limits`): submit-count limits always deny,
   independent of `DenyOnLimit`. Resource/wall limits deny at submit only under
   `DenyOnLimit` (`check_qos_standalone_limits`).
2. **Scheduler gate** (`check_qos_limits`): every limit, against real aggregated
   load.
3. **Start check** (`LimitAdmission`, `spurctld/src/cluster/limit_admission.rs`):
   each start a pass places is re-checked on its nodes against running jobs,
   earlier starts in the same pass, and room held by in-flight evictions, then
   charged to the pass's `QuotaLedger` under its job QOS, account, and the
   partition QOS it starts in. A waiting job is charged nothing.

## Fair-share

The algorithm is `compute_fairshare` in `accounting/fairshare.rs`. Non-obvious
points:

- Billable usage is CPU and GPU seconds combined through `BillingWeights`
  (`billing_weights.bill`), decayed by half-life; usage older than
  `4 * halflife_days` is not queried.
- Accounts with a missing parent or in a parent cycle are re-rooted (flat
  shares) rather than dropped.
- `FAIRSHARE_CAP` in `compute_fairshare` applies to every factor, not only
  zero-usage users. The cap is duplicated in other crates; see
  [scheduling.md](../scheduler/scheduling.md#pass-structure-and-ordering).

## Reconciliation

`reconcile.rs` runs every `RECONCILE_INTERVAL_SECS` and re-issues writes for
jobs whose accounting rows are missing or stale.

- **Leader-only via `raft.ensure_leader()`** (consensus-backed, not the cached
  `is_leader()`), because these writes go straight to Postgres and bypass Raft:
  a partitioned former leader must not resync against a stale job store. The txn
  purge loop uses the same check. Leadership is only checked at the start of a
  pass.
- **`record_job_start` and `record_job_end` run in one transaction.**
  `record_job_start` unconditionally sets `state='RUNNING'` and wipes
  `end_time`, so committing it alone could clobber a correct terminal record if
  the following `record_job_end` failed.
- **A failed read is not a missing row.** Jobs whose accounting read failed are
  skipped that cycle, not resynced.
- **Accounting models only `RUNNING` and finalized states.** Non-finalized
  states such as `SUSPENDED` and `COMPLETING` compare as `RUNNING`; otherwise
  they would be flagged stale forever.

## Audit rows

Accounting-entity mutations (account, user, QOS) write their `txn` row on the
caller's transaction, so the audit row commits or rolls back with the change.
Coverage, retention, and the best-effort path for Raft-backed entities are in
`docs/admin-guide/accounting.rst` ("Auditing administrative actions").
