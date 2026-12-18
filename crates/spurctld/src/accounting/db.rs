// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use sqlx::postgres::{PgConnection, PgRow};
use sqlx::{PgPool, QueryBuilder, Row};

use spur_core::end_reason::EndReason;
use spur_core::job::{effective_gpus, effective_memory_mb, Job, JobId};

use super::qos_level;

/// Apply the database schema, serialized across controllers by a fixed advisory
/// lock: migrate now also rewrites data (default-account dedup) and builds a
/// unique index, so concurrent runs against a shared database must not overlap.
/// The lock is transaction-scoped, so it releases even if the apply fails.
pub async fn migrate(pool: &PgPool) -> anyhow::Result<()> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock($1, $2)")
        .bind(SCHEMA_LOCK_CLASS)
        .bind(SCHEMA_LOCK_OBJ)
        .execute(&mut *tx)
        .await?;
    // `SCHEMA` rewrites QOS defaults and lists, as live grant writes do.
    lock_qos_grants(&mut tx).await?;
    sqlx::raw_sql(SCHEMA).execute(&mut *tx).await?;
    sqlx::raw_sql(super::preemption::SCHEMA)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

// Advisory-lock keys shared by every controller. The two-int4 form is a
// distinct lock space from the single-bigint per-user locks `add_user` takes,
// so the keys can never collide.
const SCHEMA_LOCK_CLASS: i32 = 0x5350_5552; // 'SPUR'
const SCHEMA_LOCK_OBJ: i32 = 1;
const QOS_GRANTS_LOCK_OBJ: i32 = 2;

/// Serialize every write that changes who may use which QOS: QOS lists,
/// defaults, account parents, and deleting a QOS or an account. Each such
/// write re-checks the whole tree after it, which is only sound when no other
/// one commits in between. Held until the caller's transaction ends.
pub async fn lock_qos_grants(conn: &mut PgConnection) -> anyhow::Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock($1, $2)")
        .bind(SCHEMA_LOCK_CLASS)
        .bind(QOS_GRANTS_LOCK_OBJ)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS jobs (
    job_id          BIGINT PRIMARY KEY,
    name            TEXT NOT NULL DEFAULT '',
    user_name       TEXT NOT NULL,
    uid             INTEGER NOT NULL DEFAULT 0,
    account         TEXT NOT NULL DEFAULT '',
    partition_name  TEXT NOT NULL DEFAULT '',
    qos             TEXT NOT NULL DEFAULT '',
    state           TEXT NOT NULL DEFAULT 'PENDING',
    exit_code       INTEGER NOT NULL DEFAULT 0,
    exit_signal     INTEGER NOT NULL DEFAULT 0,
    derived_exit_code INTEGER NOT NULL DEFAULT 0,
    num_nodes       INTEGER NOT NULL DEFAULT 1,
    num_tasks       INTEGER NOT NULL DEFAULT 1,
    cpus_per_task   INTEGER NOT NULL DEFAULT 1,
    memory_mb       BIGINT NOT NULL DEFAULT 0,
    nodelist        TEXT NOT NULL DEFAULT '',
    submit_time     TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    start_time      TIMESTAMPTZ,
    end_time        TIMESTAMPTZ,
    time_limit_secs BIGINT,
    work_dir        TEXT NOT NULL DEFAULT '',
    script_hash     TEXT NOT NULL DEFAULT ''
);

CREATE TABLE IF NOT EXISTS accounts (
    name            TEXT PRIMARY KEY,
    description     TEXT NOT NULL DEFAULT '',
    organization    TEXT NOT NULL DEFAULT '',
    parent_account  TEXT,
    fairshare_weight INTEGER NOT NULL DEFAULT 1,
    max_running_jobs INTEGER,
    grp_tres        TEXT,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE TABLE IF NOT EXISTS account_coordinators (
    user_name       TEXT NOT NULL,
    account         TEXT NOT NULL REFERENCES accounts(name),
    PRIMARY KEY (user_name, account)
);

CREATE TABLE IF NOT EXISTS users (
    name            TEXT NOT NULL,
    account         TEXT NOT NULL REFERENCES accounts(name),
    admin_level     TEXT NOT NULL DEFAULT 'none',
    default_account TEXT,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    PRIMARY KEY (name, account)
);

CREATE TABLE IF NOT EXISTS usage (
    user_name       TEXT NOT NULL,
    account         TEXT NOT NULL,
    period_start    TIMESTAMPTZ NOT NULL,
    period_end      TIMESTAMPTZ NOT NULL,
    cpu_seconds     BIGINT NOT NULL DEFAULT 0,
    gpu_seconds     BIGINT NOT NULL DEFAULT 0,
    job_count       INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (user_name, account, period_start)
);

CREATE TABLE IF NOT EXISTS qos (
    name            TEXT PRIMARY KEY,
    description     TEXT NOT NULL DEFAULT '',
    priority        INTEGER NOT NULL DEFAULT 0,
    preempt_mode    TEXT NOT NULL DEFAULT '',
    preempt         TEXT NOT NULL DEFAULT '',
    usage_factor    REAL NOT NULL DEFAULT 1.0,
    max_jobs_per_user INTEGER,
    max_submit_per_user INTEGER,
    max_submit_per_account INTEGER,
    grp_submit_jobs INTEGER,
    max_tres_per_job TEXT,
    max_tres_per_user TEXT,
    grp_tres        TEXT,
    max_wall_min    INTEGER,
    grp_wall_min    INTEGER,
    preempt_exempt_time INTEGER,
    grace_time      INTEGER,
    flags           TEXT NOT NULL DEFAULT '',
    created_at      TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE TABLE IF NOT EXISTS associations (
    id              SERIAL PRIMARY KEY,
    user_name       TEXT NOT NULL,
    account         TEXT NOT NULL REFERENCES accounts(name),
    partition_name  TEXT,
    fairshare_weight INTEGER NOT NULL DEFAULT 1,
    max_running_jobs INTEGER,
    max_submit_jobs INTEGER,
    grp_submit_jobs INTEGER,
    max_tres_per_job TEXT,
    grp_tres        TEXT,
    max_wall_min    INTEGER,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    UNIQUE (user_name, account, partition_name)
);

CREATE TABLE IF NOT EXISTS tres_usage (
    job_id          BIGINT NOT NULL,
    tres_type       TEXT NOT NULL,
    alloc_value     BIGINT NOT NULL DEFAULT 0,
    used_value      BIGINT NOT NULL DEFAULT 0,
    PRIMARY KEY (job_id, tres_type)
);

CREATE INDEX IF NOT EXISTS idx_jobs_user ON jobs(user_name);
CREATE INDEX IF NOT EXISTS idx_jobs_account ON jobs(account);
CREATE INDEX IF NOT EXISTS idx_jobs_state ON jobs(state);
CREATE INDEX IF NOT EXISTS idx_jobs_submit_time ON jobs(submit_time);
-- Read only by controllers that still select job history by start time.
CREATE INDEX IF NOT EXISTS idx_jobs_start_time ON jobs(start_time);
-- Serves a job history window that starts recently, which otherwise scans all
-- history when it matches fewer rows than the limit.
CREATE INDEX IF NOT EXISTS idx_jobs_end_time ON jobs(end_time);
-- Serves the GrpWall aggregate, which with no index on end_time scans all job history
-- per refresh; a first-refresh timeout leaves the budget unapplied. end_time leads: it
-- bounds the window.
CREATE INDEX IF NOT EXISTS idx_jobs_grp_wall_window ON jobs(end_time, qos, start_time)
    WHERE qos <> '' AND start_time IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_usage_period ON usage(period_start, period_end);
CREATE INDEX IF NOT EXISTS idx_assoc_user ON associations(user_name);
CREATE INDEX IF NOT EXISTS idx_assoc_account ON associations(account);

ALTER TABLE jobs ADD COLUMN IF NOT EXISTS exit_signal INTEGER NOT NULL DEFAULT 0;
ALTER TABLE jobs ADD COLUMN IF NOT EXISTS derived_exit_code INTEGER NOT NULL DEFAULT 0;
ALTER TABLE jobs ADD COLUMN IF NOT EXISTS reservation TEXT NOT NULL DEFAULT '';
-- No FK to qos(name): a stale reference (QOS deleted after being set as a
-- default) must degrade gracefully at read time, not be blocked here.
ALTER TABLE associations ADD COLUMN IF NOT EXISTS default_qos TEXT;
-- Comma-separated QOS names, same degrade-gracefully rationale as default_qos.
ALTER TABLE associations ADD COLUMN IF NOT EXISTS allowed_qos TEXT;
ALTER TABLE qos ADD COLUMN IF NOT EXISTS grp_wall_min INTEGER;
ALTER TABLE qos ADD COLUMN IF NOT EXISTS max_submit_per_account INTEGER;
ALTER TABLE qos ADD COLUMN IF NOT EXISTS grp_submit_jobs INTEGER;
ALTER TABLE qos ADD COLUMN IF NOT EXISTS flags TEXT NOT NULL DEFAULT '';
ALTER TABLE associations ADD COLUMN IF NOT EXISTS grp_submit_jobs INTEGER;
ALTER TABLE accounts ADD COLUMN IF NOT EXISTS grp_tres TEXT;
-- NULL inherits from the parent. A plain list replaces it. A list of
-- +name/-name adds and removes without freezing the parent's names.
-- default_qos NULL likewise inherits the nearest parent's default.
ALTER TABLE accounts ADD COLUMN IF NOT EXISTS allowed_qos TEXT;
ALTER TABLE accounts ADD COLUMN IF NOT EXISTS default_qos TEXT;
-- Older controllers deleted a QOS without clearing the defaults naming it.
-- Clear them as `delete qos` now does, so the nearest account default applies.
-- Idempotent: a no-op once clean.
UPDATE accounts SET default_qos = NULL
WHERE default_qos IS NOT NULL AND default_qos NOT IN (SELECT name FROM qos);
UPDATE associations SET default_qos = NULL
WHERE default_qos IS NOT NULL AND default_qos NOT IN (SELECT name FROM qos);
ALTER TABLE qos ADD COLUMN IF NOT EXISTS preempt TEXT NOT NULL DEFAULT '';
ALTER TABLE qos ALTER COLUMN preempt_mode SET DEFAULT '';
ALTER TABLE qos ADD COLUMN IF NOT EXISTS preempt_exempt_time INTEGER;
ALTER TABLE qos ADD COLUMN IF NOT EXISTS grace_time INTEGER;
ALTER TABLE qos ADD COLUMN IF NOT EXISTS idle_fill_preemptable BOOLEAN NOT NULL DEFAULT FALSE;
ALTER TABLE jobs ADD COLUMN IF NOT EXISTS preemption_usage JSONB NOT NULL DEFAULT '{}';
ALTER TABLE jobs ADD COLUMN IF NOT EXISTS preempted_by BIGINT;
ALTER TABLE jobs ADD COLUMN IF NOT EXISTS preempt_mode TEXT NOT NULL DEFAULT '';
ALTER TABLE jobs ADD COLUMN IF NOT EXISTS preempt_qos TEXT NOT NULL DEFAULT '';
ALTER TABLE jobs ADD COLUMN IF NOT EXISTS idle_fill BOOLEAN NOT NULL DEFAULT FALSE;
-- Rename legacy column first (before ADD COLUMN to avoid duplicate-column error).
DO $$ BEGIN
  IF EXISTS (SELECT 1 FROM information_schema.columns WHERE table_name='jobs' AND column_name='gpus_per_task') THEN
    ALTER TABLE jobs RENAME COLUMN gpus_per_task TO total_gpus;
  END IF;
END $$;
ALTER TABLE jobs ADD COLUMN IF NOT EXISTS total_gpus INTEGER NOT NULL DEFAULT 0;
ALTER TABLE jobs ADD COLUMN IF NOT EXISTS usage_recorded BOOLEAN NOT NULL DEFAULT FALSE;
ALTER TABLE jobs ADD COLUMN IF NOT EXISTS reason TEXT NOT NULL DEFAULT '';
ALTER TABLE jobs ADD COLUMN IF NOT EXISTS reason_detail TEXT NOT NULL DEFAULT '';
ALTER TABLE jobs ADD COLUMN IF NOT EXISTS ended_by TEXT NOT NULL DEFAULT '';
ALTER TABLE jobs ADD COLUMN IF NOT EXISTS ended_by_uid BIGINT;
ALTER TABLE jobs ADD COLUMN IF NOT EXISTS time_limit_secs BIGINT;
ALTER TABLE jobs ADD COLUMN IF NOT EXISTS alloc_cpus BIGINT;

-- job_id is u32 but these columns were INTEGER, so ids above i32::MAX wrapped negative onto
-- unrelated rows. Guarded: ALTER TYPE rewrites the table under ACCESS EXCLUSIVE.
DO $$
DECLARE
    target RECORD;
BEGIN
    FOR target IN
        SELECT *
        FROM (VALUES ('jobs', 'job_id'), ('jobs', 'preempted_by'), ('tres_usage', 'job_id'),
                     ('txn', 'actor_uid'))
             AS t(tbl, col)
    LOOP
        IF EXISTS (
            SELECT 1 FROM information_schema.columns
            WHERE table_schema = current_schema()
              AND table_name = target.tbl
              AND column_name = target.col
              AND data_type = 'integer'
        ) THEN
            EXECUTE format('ALTER TABLE %I ALTER COLUMN %I TYPE BIGINT', target.tbl, target.col);
        END IF;
    END LOOP;
END $$;

-- Restore the true id of a row a pre-fix controller narrowed: the u32 wrapped to a
-- negative int4, so add 2^32 back. Skip a row whose true id already exists so the
-- rewrite can never violate the primary key. No-op (and cheap on the PK) once clean.
UPDATE jobs SET job_id = job_id + 4294967296
WHERE job_id < 0
  AND NOT EXISTS (SELECT 1 FROM jobs j WHERE j.job_id = jobs.job_id + 4294967296);
UPDATE jobs SET preempted_by = preempted_by + 4294967296
WHERE preempted_by < 0;
UPDATE tres_usage t SET job_id = job_id + 4294967296
WHERE job_id < 0
  AND NOT EXISTS (
    SELECT 1 FROM tres_usage u
    WHERE u.job_id = t.job_id + 4294967296 AND u.tres_type = t.tres_type
  );

-- users.default_account is the single source of truth for a user's default
-- account (the scheduler reads it via the association cache). associations
-- once carried a redundant is_default flag that nothing read; drop it so the
-- two representations can't drift.
ALTER TABLE associations DROP COLUMN IF EXISTS is_default;

-- One default account per user. Pre-fix rows could mark several accounts
-- default; collapse each user to one (the lowest account name) before the index
-- below, which would otherwise fail to build. Idempotent: a no-op once clean.
UPDATE users u SET default_account = NULL
WHERE default_account IS NOT NULL
  AND EXISTS (
    SELECT 1 FROM users o
    WHERE o.name = u.name
      AND o.default_account IS NOT NULL
      AND o.account < u.account
  );
CREATE UNIQUE INDEX IF NOT EXISTS one_default_account_per_user
    ON users (name) WHERE default_account IS NOT NULL;

-- Administrative action / audit log: who ran a mutating action, from where, and
-- its outcome. `details` is a JSON string (sqlx has no json feature).
CREATE TABLE IF NOT EXISTS txn (
    id           BIGSERIAL PRIMARY KEY,
    ts           TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    actor        TEXT NOT NULL DEFAULT '',
    actor_uid    BIGINT,
    verified     BOOLEAN NOT NULL DEFAULT FALSE,
    source       TEXT NOT NULL DEFAULT 'api',
    action       TEXT NOT NULL,
    entity_type  TEXT NOT NULL,
    entity_name  TEXT NOT NULL DEFAULT '',
    outcome      TEXT NOT NULL DEFAULT 'success',
    details      TEXT NOT NULL DEFAULT '{}'
);
CREATE INDEX IF NOT EXISTS idx_txn_ts ON txn(ts);
CREATE INDEX IF NOT EXISTS idx_txn_actor ON txn(actor);
CREATE INDEX IF NOT EXISTS idx_txn_entity ON txn(entity_type, entity_name);
-- Added after the table shipped, so it must follow the CREATE above.
ALTER TABLE txn ADD COLUMN IF NOT EXISTS peer_addr TEXT NOT NULL DEFAULT '';

CREATE TABLE IF NOT EXISTS fairshare_usage_offsets (
    user_name       TEXT NOT NULL,
    account         TEXT NOT NULL,
    offset_cpu      BIGINT NOT NULL DEFAULT 0,
    offset_gpu      BIGINT NOT NULL DEFAULT 0,
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    PRIMARY KEY (user_name, account)
);

CREATE TABLE IF NOT EXISTS cluster_settings (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL DEFAULT ''
);

CREATE TABLE IF NOT EXISTS schema_migrations (
    id         TEXT PRIMARY KEY,
    applied_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

-- QOS 'off' used to mean "no override, defer to partition" (same as unset);
-- it now means a hard stop. Rows written by the old CLI default (before
-- preempt_mode was optional) hold the literal 'off' without ever being
-- explicitly configured, so reset them to unset once. Gated by
-- schema_migrations so it never touches an admin's later explicit 'off'.
DO $$
BEGIN
    IF NOT EXISTS (
        SELECT 1 FROM schema_migrations WHERE id = 'qos_preempt_off_defaults_to_unset'
    ) THEN
        UPDATE qos SET preempt_mode = '' WHERE preempt_mode = 'off';
        INSERT INTO schema_migrations (id) VALUES ('qos_preempt_off_defaults_to_unset');
    END IF;
END $$;

-- An older controller limited a user with a default QOS and no list (NULL or
-- '') on the user or their direct account to that default. Keep the limit as
-- a list, once: rerunning would restore a list an admin has cleared since.
DO $$
BEGIN
    IF NOT EXISTS (
        SELECT 1 FROM schema_migrations WHERE id = 'pin_default_only_qos_scope'
    ) THEN
        UPDATE associations a SET allowed_qos = a.default_qos
        FROM accounts acct
        WHERE acct.name = a.account
            AND (a.partition_name IS NULL OR a.partition_name = '')
            AND COALESCE(a.allowed_qos, acct.allowed_qos, '') = ''
            AND a.default_qos IN (SELECT name FROM qos);
        INSERT INTO schema_migrations (id) VALUES ('pin_default_only_qos_scope');
    END IF;
END $$;
"#;

/// What accounting persists when a job starts. Named fields rather than positional
/// arguments because several share a type, so a transposed pair would compile
/// silently and mis-attribute the job.
pub struct JobStartRecord {
    pub job_id: JobId,
    pub name: String,
    pub user: String,
    pub account: String,
    pub partition: String,
    pub qos: String,
    pub num_nodes: u32,
    pub num_tasks: u32,
    pub cpus_per_task: u32,
    pub total_gpus: u32,
    pub memory_mb: u64,
    pub submit_time: DateTime<Utc>,
    pub start_time: DateTime<Utc>,
    pub reservation: Option<String>,
    /// Compressed hostlist of the allocated nodes, as `sacct -o NodeList` shows it.
    pub nodelist: String,
    /// True when this run was borrowed: the job exceeded its QOS group node cap and
    /// ran on capacity nobody with a claim wanted. Reported by `sacct` so operators
    /// can tell which runs were opportunistic, and read back when the run ends to
    /// decide whether fairshare should be charged for it.
    pub idle_fill: bool,
    /// Wall-clock time limit the user requested, in seconds. `None` when unlimited.
    pub time_limit_secs: Option<i64>,
    /// CPUs allocated across all nodes, which CPU-seconds bill. `None` from
    /// callers that do not know it; usage then falls back to tasks x -c.
    pub alloc_cpus: Option<u64>,
}

/// CPUs a run holds across its nodes; `None` before it is placed.
pub fn allocated_cpus(
    per_node_alloc: &std::collections::HashMap<String, spur_core::resource::ResourceAllocations>,
) -> Option<u64> {
    let total: u64 = per_node_alloc.values().map(|a| u64::from(a.cpus)).sum();
    (total > 0).then_some(total)
}

/// Record a job start in the database.
///
/// Takes a `&mut PgConnection` (not a hard `&PgPool`) so callers can either
/// acquire a standalone connection from a pool (as the notifier does) or pass
/// one borrowed from an open `Transaction` (`Transaction` derefs to
/// `PgConnection`) to run this alongside other writes atomically, as
/// reconciliation's backfill-then-finalize does.
pub async fn record_job_start(conn: &mut PgConnection, rec: &JobStartRecord) -> anyhow::Result<()> {
    // job_id reuse after a Raft wipe means a conflict is a new, unrelated job.
    sqlx::query(
        r#"
        INSERT INTO jobs (job_id, name, user_name, account, partition_name, qos, num_nodes, num_tasks, cpus_per_task, total_gpus, memory_mb, submit_time, start_time, state, reservation, idle_fill, nodelist, time_limit_secs, alloc_cpus)
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, 'RUNNING', $14, $15, $16, $17, $18)
        ON CONFLICT (job_id) DO UPDATE SET
            name = EXCLUDED.name,
            user_name = EXCLUDED.user_name,
            account = EXCLUDED.account,
            partition_name = EXCLUDED.partition_name,
            qos = EXCLUDED.qos,
            num_nodes = EXCLUDED.num_nodes,
            num_tasks = EXCLUDED.num_tasks,
            cpus_per_task = EXCLUDED.cpus_per_task,
            alloc_cpus = EXCLUDED.alloc_cpus,
            total_gpus = EXCLUDED.total_gpus,
            memory_mb = EXCLUDED.memory_mb,
            submit_time = EXCLUDED.submit_time,
            start_time = EXCLUDED.start_time,
            state = EXCLUDED.state,
            exit_code = 0,
            exit_signal = 0,
            derived_exit_code = 0,
            end_time = NULL,
            idle_fill = EXCLUDED.idle_fill,
            nodelist = EXCLUDED.nodelist,
            time_limit_secs = EXCLUDED.time_limit_secs,
            -- A requeued job starts again on the same row, so provenance from the
            -- run that was evicted must be cleared or the job reads as
            -- `COMPLETED, PreemptMode=Requeue` forever once it finally succeeds.
            -- Reclaim makes this routine rather than rare (D12).
            preempted_by = NULL,
            preempt_mode = '',
            preempt_qos = '',
            preemption_usage = CASE WHEN jobs.submit_time = EXCLUDED.submit_time
                THEN jobs.preemption_usage ELSE '{}'::jsonb END,
            usage_recorded = FALSE,
            reason = '',
            reason_detail = '',
            ended_by = '',
            ended_by_uid = NULL
        "#,
    )
    .bind(rec.job_id as i64)
    .bind(&rec.name)
    .bind(&rec.user)
    .bind(&rec.account)
    .bind(&rec.partition)
    .bind(&rec.qos)
    .bind(rec.num_nodes as i32)
    .bind(rec.num_tasks as i32)
    .bind(rec.cpus_per_task as i32)
    .bind(rec.total_gpus as i32)
    .bind(rec.memory_mb as i64)
    .bind(rec.submit_time)
    .bind(rec.start_time)
    .bind(rec.reservation.as_deref().unwrap_or_default())
    .bind(rec.idle_fill)
    .bind(&rec.nodelist)
    .bind(rec.time_limit_secs)
    .bind(rec.alloc_cpus.map(|c| i64::try_from(c).unwrap_or(i64::MAX)))
    .execute(&mut *conn)
    .await?;

    // If end_time is already set, the end notification arrived first and skipped
    // usage computation (start_time was NULL at that point). Compute it now.
    let row = sqlx::query(
        "SELECT user_name, account, start_time, num_tasks, cpus_per_task, alloc_cpus, total_gpus, qos, end_time, state, idle_fill FROM jobs WHERE job_id = $1",
    )
    .bind(rec.job_id as i64)
    .fetch_one(&mut *conn)
    .await?;

    let end_time: Option<DateTime<Utc>> = row.get("end_time");
    if let Some(end_time) = end_time {
        update_usage(conn, row, end_time, rec.job_id as i64).await?;
    }

    Ok(())
}

/// One finished run, as `record_job_end` writes it. Named fields for the same
/// reason as `JobStartRecord`.
#[derive(Debug, Clone)]
pub struct JobEndRecord {
    pub preemption_usage: Option<spur_core::preemption_usage::PreemptionUsage>,
    pub job_id: JobId,
    /// Accounting state string; the legacy `RecordJobEnd` RPC maps its own
    /// proto values (including `UNKNOWN`), so this is not a `JobState`.
    pub state: String,
    pub exit_code: i32,
    pub end_time: DateTime<Utc>,
    pub exit_signal: i32,
    pub derived_exit_code: i32,
    pub preempted_by: Option<JobId>,
    pub preempt_mode: String,
    pub preempt_qos: String,
    /// `None` only for the external `RecordJobEnd` RPC, which knows no reason;
    /// stored as `''`, the same as a row written before the column existed.
    pub reason: Option<EndReason>,
    pub reason_detail: String,
    /// Who cancelled the run; empty unless `reason` is a cancel code.
    pub ended_by: String,
    pub ended_by_uid: Option<u32>,
    /// Compressed hostlist of the nodes the run held, empty when unknown. An
    /// empty list keeps the stored one, so this end never erases the start's.
    pub nodelist: String,
    /// Written only when this end creates the row, as for a job that never started.
    /// `None` only for the external `RecordJobEnd` RPC.
    pub submission: Option<JobSubmission>,
}

/// What a job requested at submission.
#[derive(Debug, Clone)]
pub struct JobSubmission {
    pub name: String,
    pub user: String,
    pub account: String,
    pub partition: String,
    pub qos: String,
    pub num_nodes: u32,
    pub num_tasks: u32,
    pub cpus_per_task: u32,
    pub total_gpus: u32,
    pub memory_mb: u64,
    pub submit_time: DateTime<Utc>,
    pub reservation: String,
    pub time_limit_secs: Option<i64>,
}

impl JobSubmission {
    pub fn for_job(job: &Job) -> Self {
        let spec = &job.spec;
        Self {
            name: spec.name.clone(),
            user: spec.user.clone(),
            account: spec.account.clone().unwrap_or_default(),
            partition: spec.partition.clone().unwrap_or_default(),
            qos: spec.qos.clone().unwrap_or_default(),
            num_nodes: spec.num_nodes,
            num_tasks: spec.num_tasks,
            cpus_per_task: spec.cpus_per_task,
            total_gpus: effective_gpus(spec, spec.num_nodes) as u32,
            memory_mb: effective_memory_mb(spec, spec.num_nodes),
            submit_time: job.submit_time,
            reservation: spec.reservation.clone().unwrap_or_default(),
            time_limit_secs: spec.time_limit.map(|limit| limit.num_seconds()),
        }
    }
}

/// Record a job completion in the database. See `record_job_start` for why
/// this takes a `&mut PgConnection` rather than a `&PgPool`.
pub async fn record_job_end(conn: &mut PgConnection, rec: &JobEndRecord) -> anyhow::Result<()> {
    let sub = rec.submission.as_ref();
    let preemption_usage = rec
        .preemption_usage
        .as_ref()
        .map(preemption_usage_json)
        .transpose()?;
    // RETURNING closes the record_job_start job_id-reuse race by reading in the same statement.
    let row = sqlx::query(
        r#"
        INSERT INTO jobs (job_id, state, exit_code, end_time, exit_signal, derived_exit_code,
                          preempted_by, preempt_mode, preempt_qos, reason, reason_detail,
                          ended_by, ended_by_uid, name, user_name, account, partition_name, qos,
                          num_nodes, num_tasks, cpus_per_task, total_gpus, memory_mb,
                          submit_time, reservation, time_limit_secs, preemption_usage, nodelist)
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13,
                COALESCE($14, ''), COALESCE($15, ''), COALESCE($16, ''), COALESCE($17, ''),
                COALESCE($18, ''), COALESCE($19, 1), COALESCE($20, 1), COALESCE($21, 1),
                COALESCE($22, 0), COALESCE($23, 0), COALESCE($24, NOW()), COALESCE($25, ''), $26, COALESCE($27, '{}'::jsonb),
                $28)
        ON CONFLICT (job_id) DO UPDATE SET
            state = $2,
            exit_code = $3,
            end_time = $4,
            exit_signal = $5,
            derived_exit_code = $6,
            preempted_by = $7,
            preempt_mode = $8,
            preempt_qos = $9,
            reason = $10,
            reason_detail = $11,
            ended_by = $12,
            ended_by_uid = $13,
            preemption_usage = CASE
                WHEN COALESCE((jobs.preemption_usage->>'revision')::numeric, 0)
                    <= COALESCE(($27->>'revision')::numeric, 0)
                THEN COALESCE($27, jobs.preemption_usage) ELSE jobs.preemption_usage END,
            nodelist = COALESCE(NULLIF($28, ''), jobs.nodelist)
        RETURNING user_name, account, start_time, num_tasks, cpus_per_task, alloc_cpus, total_gpus, qos, state, idle_fill
        "#,
    )
    .bind(rec.job_id as i64)
    .bind(&rec.state)
    .bind(rec.exit_code)
    .bind(rec.end_time)
    .bind(rec.exit_signal)
    .bind(rec.derived_exit_code)
    .bind(rec.preempted_by.map(|id| id as i64))
    .bind(&rec.preempt_mode)
    .bind(&rec.preempt_qos)
    .bind(rec.reason.map(EndReason::as_str).unwrap_or(""))
    .bind(&rec.reason_detail)
    .bind(&rec.ended_by)
    .bind(rec.ended_by_uid.map(i64::from))
    .bind(sub.map(|s| &s.name))
    .bind(sub.map(|s| &s.user))
    .bind(sub.map(|s| &s.account))
    .bind(sub.map(|s| &s.partition))
    .bind(sub.map(|s| &s.qos))
    .bind(sub.map(|s| s.num_nodes as i32))
    .bind(sub.map(|s| s.num_tasks as i32))
    .bind(sub.map(|s| s.cpus_per_task as i32))
    .bind(sub.map(|s| s.total_gpus as i32))
    .bind(sub.map(|s| s.memory_mb as i64))
    .bind(sub.map(|s| s.submit_time))
    .bind(sub.map(|s| &s.reservation))
    .bind(sub.and_then(|s| s.time_limit_secs))
    .bind(preemption_usage)
    .bind(&rec.nodelist)
    .fetch_one(&mut *conn)
    .await?;

    update_usage(conn, row, rec.end_time, rec.job_id as i64).await?;

    Ok(())
}

fn decode_preemption_usage(
    row: &sqlx::postgres::PgRow,
) -> spur_core::preemption_usage::PreemptionUsage {
    match row.try_get::<sqlx::types::Json<spur_core::preemption_usage::PreemptionUsage>, _>(
        "preemption_usage",
    ) {
        Ok(usage) => usage.0,
        Err(error) => {
            tracing::warn!(job_id = row.get::<i64, _>("job_id"), %error, "invalid preemption history; returning empty job counts");
            Default::default()
        }
    }
}

fn preemption_usage_json(
    usage: &spur_core::preemption_usage::PreemptionUsage,
) -> anyhow::Result<sqlx::types::Json<serde_json::Value>> {
    let mut value = serde_json::to_value(usage)?;
    value["revision"] = usage.revision().to_string().into();
    Ok(sqlx::types::Json(value))
}

/// A job row's accounting state, as seen by the reconciliation pass.
pub struct AccountingRowState {
    pub preemption_usage: spur_core::preemption_usage::PreemptionUsage,
    pub state: String,
    /// True when the row is missing metadata that a proper `record_job_start`
    /// would have populated (e.g. `record_job_end` created a bare row from
    /// scratch because `record_job_start` never landed, or the row predates
    /// the `total_gpus` column). A row in this shape needs a
    /// `record_job_start` backfill even if `state` already matches.
    pub needs_start_backfill: bool,
    pub total_gpus: u32,
}

/// The accounting DB's current state for a batch of jobs, in a single query.
/// Jobs with no row in `jobs` are simply absent from the returned map. Used
/// by the reconciliation pass to detect jobs missing or stale in accounting.
pub async fn job_accounting_states(
    pool: &PgPool,
    job_ids: &[JobId],
) -> anyhow::Result<HashMap<JobId, AccountingRowState>> {
    if job_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let stored: Vec<i64> = job_ids.iter().map(|&id| id as i64).collect();
    let rows = sqlx::query(
        "SELECT job_id, state, user_name, start_time, total_gpus, preemption_usage FROM jobs WHERE job_id = ANY($1)",
    )
    .bind(&stored)
    .fetch_all(pool)
    .await?;

    Ok(rows
        .into_iter()
        .map(|r| {
            let job_id = r.get::<i64, _>("job_id") as JobId;
            let user_name: String = r.get("user_name");
            let start_time: Option<DateTime<Utc>> = r.get("start_time");
            let total_gpus = r.get::<i32, _>("total_gpus").max(0) as u32;
            let row = AccountingRowState {
                preemption_usage: decode_preemption_usage(&r),
                state: r.get("state"),
                needs_start_backfill: user_name.is_empty() || start_time.is_none(),
                total_gpus,
            };
            (job_id, row)
        })
        .collect())
}

/// CPU-seconds a run bills: its allocated CPUs, as Slurm does, so an exclusive
/// job bills its whole nodes. Rows from before `alloc_cpus` use tasks x -c.
fn job_cpu_seconds(
    duration_secs: i64,
    num_tasks: i32,
    cpus_per_task: i32,
    alloc_cpus: Option<i64>,
) -> i64 {
    let cpus = alloc_cpus
        .filter(|c| *c > 0)
        .unwrap_or(i64::from(num_tasks) * i64::from(cpus_per_task));
    duration_secs.saturating_mul(cpus)
}

/// Update usage accounting for a completed job. Idempotent: the charge is
/// applied at most once per job via a `usage_recorded` flag on the job row,
/// so a reconcile pass that re-finalizes a job cannot double-bill it.
async fn update_usage(
    conn: &mut PgConnection,
    row: PgRow,
    end_time: DateTime<Utc>,
    job_id: i64,
) -> anyhow::Result<()> {
    let user: String = row.get("user_name");
    let account: String = row.get("account");
    let start_time: Option<DateTime<Utc>> = row.get("start_time");
    let Some(start_time) = start_time else {
        return Ok(());
    };
    let state: String = row.get("state");
    let idle_fill: bool = row.get("idle_fill");
    if idle_fill && state == "PREEMPTED" {
        return Ok(());
    }

    // Atomically claim the charge: only the first caller to flip the flag
    // proceeds; a concurrent or later attempt gets rows_affected == 0.
    let claimed = sqlx::query(
        "UPDATE jobs SET usage_recorded = TRUE WHERE job_id = $1 AND NOT usage_recorded",
    )
    .bind(job_id)
    .execute(&mut *conn)
    .await?;
    if claimed.rows_affected() == 0 {
        return Ok(());
    }

    let alloc_cpus: Option<i64> = row.get("alloc_cpus");
    let num_tasks: i32 = row.get("num_tasks");
    let cpus_per_task: i32 = row.get("cpus_per_task");
    let total_gpus: i32 = row.get("total_gpus");
    let qos_name: String = row.get("qos");

    let duration_secs = (end_time - start_time).num_seconds().max(0);
    let cpu_seconds = job_cpu_seconds(duration_secs, num_tasks, cpus_per_task, alloc_cpus);
    let gpu_seconds = duration_secs * (total_gpus as i64);

    let usage_factor: f64 = if !qos_name.is_empty() {
        sqlx::query_scalar("SELECT usage_factor FROM qos WHERE name = $1")
            .bind(&qos_name)
            .fetch_optional(&mut *conn)
            .await?
            .map(|v: f32| (v as f64).clamp(0.0, 1000.0))
            .unwrap_or(1.0)
    } else {
        1.0
    };

    let cpu_seconds = (cpu_seconds as f64 * usage_factor) as i64;
    let gpu_seconds = (gpu_seconds as f64 * usage_factor) as i64;

    let period_start = start_time
        .date_naive()
        .and_hms_opt(start_time.hour(), 0, 0)
        .unwrap()
        .and_utc();
    let period_end = period_start + chrono::Duration::hours(1);

    sqlx::query(
        r#"
        INSERT INTO usage (user_name, account, period_start, period_end, cpu_seconds, gpu_seconds, job_count)
        VALUES ($1, $2, $3, $4, $5, $6, 1)
        ON CONFLICT (user_name, account, period_start) DO UPDATE SET
            cpu_seconds = usage.cpu_seconds + $5,
            gpu_seconds = usage.gpu_seconds + $6,
            job_count = usage.job_count + 1
        "#,
    )
    .bind(&user)
    .bind(&account)
    .bind(period_start)
    .bind(period_end)
    .bind(cpu_seconds)
    .bind(gpu_seconds)
    .execute(&mut *conn)
    .await?;

    Ok(())
}

/// Job record returned from history queries.
#[derive(Debug)]
pub struct JobRecord {
    pub preemption_usage: spur_core::preemption_usage::PreemptionUsage,
    pub job_id: JobId,
    pub name: String,
    pub user_name: String,
    pub account: String,
    pub partition: String,
    pub qos: String,
    pub state: String,
    pub exit_code: i32,
    pub exit_signal: i32,
    pub derived_exit_code: i32,
    pub num_nodes: i32,
    pub num_tasks: i32,
    pub cpus_per_task: u32,
    /// CPUs the run held across its nodes; `None` on rows recorded before it was kept.
    pub alloc_cpus: Option<u64>,
    pub nodelist: String,
    pub submit_time: DateTime<Utc>,
    pub start_time: Option<DateTime<Utc>>,
    pub end_time: Option<DateTime<Utc>>,
    pub reservation: String,
    pub preempted_by: Option<JobId>,
    pub preempt_mode: String,
    pub preempt_qos: String,
    /// True when the run took borrowed capacity rather than the job's own quota.
    pub idle_fill: bool,
    pub total_gpus: i32,
    pub time_limit_secs: Option<i64>,
    pub reason: String,
    pub reason_detail: String,
    pub ended_by: String,
    pub ended_by_uid: Option<u32>,
}

/// The time window of a job history query. A `None` bound is open.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct HistoryWindow {
    /// Keeps jobs still running or ended at or after it.
    pub start: Option<DateTime<Utc>>,
    /// Keeps jobs submitted before it.
    pub end: Option<DateTime<Utc>>,
}

/// Filters for [`get_job_history`]. A `None` or empty-slice field is an
/// unconstrained dimension; the default value matches everything.
#[derive(Default)]
pub struct JobHistoryQuery<'a> {
    pub user: Option<&'a str>,
    pub account: Option<&'a str>,
    pub window: HistoryWindow,
    pub states: &'a [String],
    pub job_ids: &'a [JobId],
    pub limit: u32,
    /// Caller and the accounts they coordinate. Applied before `LIMIT`, so the
    /// page is their visible jobs rather than the cluster's newest rows.
    pub coordinated: Option<(&'a str, &'a [String])>,
}

fn coordinated_bind<'a>(
    coordinated: Option<(&'a str, &'a [String])>,
) -> (Option<&'a str>, Vec<String>) {
    match coordinated {
        Some((caller, accounts)) => (Some(caller), accounts.to_vec()),
        None => (None, Vec::new()),
    }
}

fn push_coordinated(
    qb: &mut QueryBuilder<sqlx::Postgres>,
    user_col: &str,
    account_col: &str,
    coordinated: Option<(&str, &[String])>,
) {
    let Some((caller, accounts)) = coordinated else {
        return;
    };
    qb.push(" AND (")
        .push(user_col)
        .push(" = ")
        .push_bind(caller)
        .push(" OR ")
        .push(account_col)
        .push(" = ANY(")
        .push_bind(accounts.to_vec())
        .push("))");
}

/// Keeps jobs active at any point in the window, as Slurm's `sacct -S/-E` does,
/// so a job that began before the window and ran into it is still reported.
fn push_active_in_window(qb: &mut QueryBuilder<sqlx::Postgres>, window: HistoryWindow) {
    if let Some(start) = window.start {
        qb.push(" AND (end_time IS NULL OR end_time >= ")
            .push_bind(start)
            .push(")");
    }
    if let Some(end) = window.end {
        qb.push(" AND submit_time < ").push_bind(end);
    }
}

/// The statement [`get_job_history`] runs, including the coordinator predicate
/// and the row limit. Split out so a test can check that order without a database.
fn job_history_query(query: &JobHistoryQuery<'_>) -> QueryBuilder<sqlx::Postgres> {
    let mut qb = QueryBuilder::<sqlx::Postgres>::new(
        "SELECT job_id, name, user_name, account, partition_name, qos, state, exit_code, \
         exit_signal, derived_exit_code, num_nodes, num_tasks, cpus_per_task, alloc_cpus, \
         nodelist, \
         submit_time, start_time, end_time, reservation, \
         preempted_by, preempt_mode, preempt_qos, idle_fill, total_gpus, time_limit_secs, \
         reason, reason_detail, ended_by, ended_by_uid, preemption_usage \
         FROM jobs WHERE 1=1",
    );

    if let Some(u) = query.user.filter(|u| !u.is_empty()) {
        qb.push(" AND user_name = ").push_bind(u);
    }
    if let Some(a) = query.account.filter(|a| !a.is_empty()) {
        qb.push(" AND account = ").push_bind(a);
    }
    push_active_in_window(&mut qb, query.window);
    if !query.states.is_empty() {
        qb.push(" AND state IN (");
        let mut sep = qb.separated(", ");
        for s in query.states {
            sep.push_bind(s.clone());
        }
        sep.push_unseparated(")");
    }
    if !query.job_ids.is_empty() {
        qb.push(" AND job_id IN (");
        let mut sep = qb.separated(", ");
        for id in query.job_ids {
            sep.push_bind(*id as i64);
        }
        sep.push_unseparated(")");
    }
    push_coordinated(&mut qb, "user_name", "account", query.coordinated);

    qb.push(" ORDER BY submit_time DESC LIMIT ")
        .push_bind(history_query_limit(query.limit));
    qb
}

/// Query job history.
pub async fn get_job_history(
    pool: &PgPool,
    query: &JobHistoryQuery<'_>,
) -> anyhow::Result<Vec<JobRecord>> {
    // Not cached: the best plan depends on the window and the limit, and a cached
    // statement can settle on a generic plan that reads all history.
    let rows = job_history_query(query)
        .build()
        .persistent(false)
        .fetch_all(pool)
        .await?;

    let records = rows
        .iter()
        .map(|row| JobRecord {
            preemption_usage: decode_preemption_usage(row),
            job_id: row.get::<i64, _>("job_id") as JobId,
            name: row.get("name"),
            user_name: row.get("user_name"),
            account: row.get("account"),
            partition: row.get("partition_name"),
            qos: row.get("qos"),
            state: row.get("state"),
            exit_code: row.get("exit_code"),
            exit_signal: row.get("exit_signal"),
            derived_exit_code: row.get("derived_exit_code"),
            num_nodes: row.get("num_nodes"),
            num_tasks: row.get("num_tasks"),
            cpus_per_task: u32::try_from(row.get::<i32, _>("cpus_per_task")).unwrap_or(1),
            alloc_cpus: row
                .get::<Option<i64>, _>("alloc_cpus")
                .and_then(|cpus| u64::try_from(cpus).ok()),
            nodelist: row.get("nodelist"),
            submit_time: row.get("submit_time"),
            start_time: row.get("start_time"),
            end_time: row.get("end_time"),
            reservation: row.get("reservation"),
            preempted_by: row
                .get::<Option<i64>, _>("preempted_by")
                .map(|id| id as JobId),
            preempt_mode: row.get("preempt_mode"),
            preempt_qos: row.get("preempt_qos"),
            idle_fill: row.get("idle_fill"),
            total_gpus: row.get("total_gpus"),
            time_limit_secs: row.get("time_limit_secs"),
            reason: row.get("reason"),
            reason_detail: row.get("reason_detail"),
            ended_by: row.get("ended_by"),
            ended_by_uid: row
                .get::<Option<i64>, _>("ended_by_uid")
                .and_then(|uid| u32::try_from(uid).ok()),
        })
        .collect();

    Ok(records)
}

/// A row from the `txn` audit log.
pub struct TxnRow {
    pub id: i64,
    pub ts: DateTime<Utc>,
    pub actor: String,
    pub actor_uid: Option<i64>,
    pub verified: bool,
    pub source: String,
    pub action: String,
    pub entity_type: String,
    pub entity_name: String,
    pub outcome: String,
    pub details: String,
    pub peer_addr: String,
}

/// Optional filters for `get_transactions`. Empty string filters are ignored.
#[derive(Default)]
pub struct TxnFilter<'a> {
    pub actor: Option<&'a str>,
    pub entity_type: Option<&'a str>,
    pub entity_name: Option<&'a str>,
    pub action: Option<&'a str>,
    pub outcome: Option<&'a str>,
    pub peer_addr: Option<&'a str>,
    pub start_after: Option<DateTime<Utc>>,
    pub start_before: Option<DateTime<Utc>>,
    pub limit: u32,
}

/// Insert one audit record. Takes `&mut PgConnection` for the same reason as
/// `record_job_start`: callers can acquire a standalone connection or borrow
/// one from an open transaction.
pub async fn record_txn(
    conn: &mut PgConnection,
    rec: &super::txn::TxnRecord,
) -> anyhow::Result<()> {
    sqlx::query(
        r#"
        INSERT INTO txn (ts, actor, actor_uid, verified, source, action, entity_type, entity_name, outcome, details, peer_addr)
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)
        "#,
    )
    .bind(rec.ts)
    .bind(&rec.actor)
    .bind(rec.actor_uid)
    .bind(rec.verified)
    .bind(rec.source.as_str())
    .bind(rec.action.as_str())
    .bind(rec.entity_type.as_str())
    .bind(&rec.entity_name)
    .bind(rec.outcome.as_str())
    .bind(&rec.details)
    .bind(&rec.peer_addr)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Rows returned when a caller asks for 0.
const DEFAULT_QUERY_LIMIT: u32 = 1_000;
/// Audit-log cap. Separate from the sacct history cap, so changing that page
/// size does not change `sacctmgr show txn`.
const MAX_QUERY_LIMIT: u32 = 10_000;

/// A request of 0 means [`DEFAULT_QUERY_LIMIT`]. Anything larger is clamped, not rejected.
fn clamp_query_limit(requested: u32, max: u32) -> i64 {
    let n = if requested == 0 {
        DEFAULT_QUERY_LIMIT
    } else {
        requested.min(max)
    };
    i64::from(n)
}

fn effective_query_limit(requested: u32) -> i64 {
    clamp_query_limit(requested, MAX_QUERY_LIMIT)
}

/// One row past the print cap, so `sacct` can tell a full page from a cut one.
fn history_query_limit(requested: u32) -> i64 {
    clamp_query_limit(requested, spur_core::accounting::MAX_JOB_HISTORY_FETCH)
}

/// Query the `txn` audit log, newest first.
pub async fn get_transactions(
    pool: &PgPool,
    filter: &TxnFilter<'_>,
) -> anyhow::Result<Vec<TxnRow>> {
    let mut qb = QueryBuilder::<sqlx::Postgres>::new(
        "SELECT id, ts, actor, actor_uid, verified, source, action, entity_type, \
         entity_name, outcome, details, peer_addr FROM txn WHERE 1=1",
    );
    if let Some(v) = filter.actor.filter(|s| !s.is_empty()) {
        qb.push(" AND actor = ").push_bind(v);
    }
    if let Some(v) = filter.entity_type.filter(|s| !s.is_empty()) {
        qb.push(" AND entity_type = ").push_bind(v);
    }
    if let Some(v) = filter.entity_name.filter(|s| !s.is_empty()) {
        qb.push(" AND entity_name = ").push_bind(v);
    }
    if let Some(v) = filter.action.filter(|s| !s.is_empty()) {
        qb.push(" AND action = ").push_bind(v);
    }
    if let Some(v) = filter.outcome.filter(|s| !s.is_empty()) {
        qb.push(" AND outcome = ").push_bind(v);
    }
    // Host:port boundary, not a raw prefix, so `10.0.0.4` misses `10.0.0.42`.
    // The bracketed arm covers IPv6, rendered `[addr]:port` by `SocketAddr`.
    if let Some(v) = filter.peer_addr.filter(|s| !s.is_empty()) {
        let host = escape_like(v);
        qb.push(" AND (peer_addr = ")
            .push_bind(v)
            .push(" OR peer_addr LIKE ")
            .push_bind(format!("{host}:%"))
            .push(" OR peer_addr LIKE ")
            .push_bind(format!("[{host}]:%"))
            .push(")");
    }
    if let Some(after) = filter.start_after {
        qb.push(" AND ts >= ").push_bind(after);
    }
    if let Some(before) = filter.start_before {
        qb.push(" AND ts <= ").push_bind(before);
    }

    qb.push(" ORDER BY ts DESC, id DESC LIMIT ")
        .push_bind(effective_query_limit(filter.limit));

    let rows = qb.build().fetch_all(pool).await?;
    let records = rows
        .iter()
        .map(|row| TxnRow {
            id: row.get("id"),
            ts: row.get("ts"),
            actor: row.get("actor"),
            actor_uid: row.get("actor_uid"),
            verified: row.get("verified"),
            source: row.get("source"),
            action: row.get("action"),
            entity_type: row.get("entity_type"),
            entity_name: row.get("entity_name"),
            outcome: row.get("outcome"),
            details: row.get("details"),
            peer_addr: row.get("peer_addr"),
        })
        .collect();
    Ok(records)
}

/// Neutralize `LIKE` wildcards so a filter value containing `%` or `_` matches
/// literally instead of widening the query.
fn escape_like(value: &str) -> String {
    value
        .replace('\\', r"\\")
        .replace('%', r"\%")
        .replace('_', r"\_")
}

/// Delete audit rows older than `older_than`, returning the number removed.
pub async fn purge_txn(pool: &PgPool, older_than: DateTime<Utc>) -> anyhow::Result<u64> {
    let res = sqlx::query("DELETE FROM txn WHERE ts < $1")
        .bind(older_than)
        .execute(pool)
        .await?;
    Ok(res.rows_affected())
}

/// Get usage data for fair-share calculation.
pub async fn get_usage(
    pool: &PgPool,
    user: Option<&str>,
    account: Option<&str>,
    since: DateTime<Utc>,
) -> anyhow::Result<Vec<UsageRecord>> {
    get_usage_visible(pool, user, account, since, None).await
}

pub async fn get_usage_visible(
    pool: &PgPool,
    user: Option<&str>,
    account: Option<&str>,
    since: DateTime<Utc>,
    coordinated: Option<(&str, &[String])>,
) -> anyhow::Result<Vec<UsageRecord>> {
    let (caller, accounts) = coordinated_bind(coordinated);
    let rows = sqlx::query(
        r#"
        SELECT user_name, account,
               SUM(cpu_seconds)::BIGINT as total_cpu_seconds,
               SUM(gpu_seconds)::BIGINT as total_gpu_seconds,
               SUM(job_count)::BIGINT as total_jobs,
               period_start
        FROM usage
        WHERE period_start >= $1
          AND ($2::text IS NULL OR user_name = $2)
          AND ($3::text IS NULL OR account = $3)
          AND ($4::text IS NULL OR user_name = $4 OR account = ANY($5))
        GROUP BY user_name, account, period_start
        ORDER BY period_start
        "#,
    )
    .bind(since)
    .bind(user)
    .bind(account)
    .bind(caller)
    .bind(accounts)
    .fetch_all(pool)
    .await?;

    let records = rows
        .iter()
        .map(|row| UsageRecord {
            user_name: row.get("user_name"),
            account: row.get("account"),
            cpu_seconds: row.get::<i64, _>("total_cpu_seconds"),
            gpu_seconds: row.get::<i64, _>("total_gpu_seconds"),
            job_count: row.get::<i64, _>("total_jobs") as u64,
            period_start: row.get("period_start"),
        })
        .collect();

    Ok(records)
}

/// Modify usage for a user+account via a fairshare offset. Usage rows are
/// preserved (sreport history intact). The offset is computed against the
/// decay-weighted total — the same value `sshare` displays.
///
/// `raw_usage == 0` sets offset to negate decayed usage (effective zero).
/// Positive = set to this decayed value. Negative = subtract from current
/// decayed total (clamped at 0). Returns the previous decayed total for audit.
pub async fn modify_usage(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    user: &str,
    account: &str,
    raw_usage: i64,
    halflife_days: u32,
    billing_weights: &spur_core::config::BillingWeights,
) -> anyhow::Result<i64> {
    let halflife_days = if halflife_days == 0 {
        14
    } else {
        halflife_days
    };
    let now = Utc::now();
    let since = now - chrono::Duration::days(halflife_days as i64 * 4);
    let halflife_secs = halflife_days as f64 * 86400.0;
    let decay_rate = 2.0_f64.ln() / halflife_secs;

    let rows = sqlx::query(
        "SELECT cpu_seconds, gpu_seconds, period_start FROM usage \
         WHERE ($1 = '' OR user_name = $1) AND account = $2 AND period_start >= $3",
    )
    .bind(user)
    .bind(account)
    .bind(since)
    .fetch_all(&mut **tx)
    .await?;

    let mut decayed_total = 0.0_f64;
    for row in &rows {
        let cpu: i64 = row.get("cpu_seconds");
        let gpu: i64 = row.get("gpu_seconds");
        let start: DateTime<Utc> = row.get("period_start");
        let age = (now - start).num_seconds().max(0) as f64;
        let decay = (-decay_rate * age).exp();
        decayed_total += billing_weights.bill(cpu, gpu) * decay;
    }

    let current_offset = get_fairshare_usage_offset(&mut **tx, user, account).await?;
    let current_offset_billable = billing_weights.bill(current_offset.0, current_offset.1);
    let effective_usage = (decayed_total + current_offset_billable).max(0.0);
    let prev = effective_usage.round() as i64;

    let target = if raw_usage == 0 {
        0.0
    } else if raw_usage < 0 {
        (effective_usage + raw_usage as f64).max(0.0)
    } else {
        raw_usage as f64
    };

    let delta_billable = target - decayed_total;
    let total_weight = billing_weights.cpu + billing_weights.gpu;
    let (off_cpu, off_gpu) = if total_weight > 0.0 {
        let cpu_frac = billing_weights.cpu / total_weight;
        let cpu = (delta_billable * cpu_frac / billing_weights.cpu.max(1.0)).round() as i64;
        let gpu = (delta_billable * (1.0 - cpu_frac) / billing_weights.gpu.max(1.0)).round() as i64;
        (cpu, gpu)
    } else {
        (delta_billable.round() as i64, 0)
    };

    set_fairshare_usage_offset(tx, user, account, off_cpu, off_gpu).await?;
    Ok(prev)
}

/// Reset fairshare usage cluster-wide. Sets a reset epoch so fairshare
/// ignores rows before it, while preserving usage rows for sreport.
pub async fn reset_all_usage(pool: &PgPool) -> anyhow::Result<u64> {
    set_fairshare_reset_epoch(pool, Utc::now()).await?;
    sqlx::query("DELETE FROM fairshare_usage_offsets")
        .execute(pool)
        .await?;
    Ok(0)
}

/// BFS walk to find all descendant accounts of `root` (inclusive).
pub async fn get_account_descendants(pool: &PgPool, root: &str) -> anyhow::Result<Vec<String>> {
    let accounts = list_accounts(pool).await?;
    let mut children_of: std::collections::HashMap<&str, Vec<&str>> =
        std::collections::HashMap::new();
    for a in &accounts {
        if let Some(ref parent) = a.parent {
            children_of
                .entry(parent.as_str())
                .or_default()
                .push(&a.name);
        }
    }
    let mut result = vec![root.to_string()];
    let mut queue = std::collections::VecDeque::new();
    queue.push_back(root);
    while let Some(parent) = queue.pop_front() {
        if let Some(kids) = children_of.get(parent) {
            for kid in kids {
                result.push(kid.to_string());
                queue.push_back(kid);
            }
        }
    }
    Ok(result)
}

pub async fn get_fairshare_usage_offsets(
    pool: &PgPool,
) -> anyhow::Result<std::collections::HashMap<(String, String), (i64, i64)>> {
    let rows = sqlx::query(
        "SELECT user_name, account, offset_cpu, offset_gpu FROM fairshare_usage_offsets",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .iter()
        .map(|r| {
            let key: (String, String) = (r.get("user_name"), r.get("account"));
            let val: (i64, i64) = (r.get("offset_cpu"), r.get("offset_gpu"));
            (key, val)
        })
        .collect())
}

async fn get_fairshare_usage_offset(
    conn: impl sqlx::Executor<'_, Database = sqlx::Postgres>,
    user: &str,
    account: &str,
) -> anyhow::Result<(i64, i64)> {
    let row: Option<(i64, i64)> = sqlx::query_as(
        "SELECT offset_cpu, offset_gpu FROM fairshare_usage_offsets WHERE user_name = $1 AND account = $2",
    )
    .bind(user)
    .bind(account)
    .fetch_optional(conn)
    .await?;
    Ok(row.unwrap_or((0, 0)))
}

pub async fn set_fairshare_usage_offset(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    user: &str,
    account: &str,
    offset_cpu: i64,
    offset_gpu: i64,
) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO fairshare_usage_offsets (user_name, account, offset_cpu, offset_gpu, updated_at) \
         VALUES ($1, $2, $3, $4, NOW()) \
         ON CONFLICT (user_name, account) DO UPDATE SET \
             offset_cpu = EXCLUDED.offset_cpu, \
             offset_gpu = EXCLUDED.offset_gpu, \
             updated_at = NOW()",
    )
    .bind(user)
    .bind(account)
    .bind(offset_cpu)
    .bind(offset_gpu)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

pub async fn get_fairshare_reset_epoch(pool: &PgPool) -> anyhow::Result<Option<DateTime<Utc>>> {
    let row: Option<String> = sqlx::query_scalar(
        "SELECT value FROM cluster_settings WHERE key = 'fairshare_reset_epoch'",
    )
    .fetch_optional(pool)
    .await?;
    Ok(row.and_then(|s| s.parse::<DateTime<Utc>>().ok()))
}

pub async fn set_fairshare_reset_epoch(pool: &PgPool, epoch: DateTime<Utc>) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO cluster_settings (key, value) VALUES ('fairshare_reset_epoch', $1) \
         ON CONFLICT (key) DO UPDATE SET value = $1",
    )
    .bind(epoch.to_rfc3339())
    .execute(pool)
    .await?;
    Ok(())
}

#[cfg(test)]
mod history_query_tests {
    use super::*;

    #[test]
    fn cpu_seconds_bill_the_allocated_cpus_when_recorded() {
        assert_eq!(
            job_cpu_seconds(100, 1, 1, Some(64)),
            6400,
            "an exclusive node"
        );
        assert_eq!(
            job_cpu_seconds(100, 1, 1, Some(16)),
            1600,
            "--cpus-per-gpu=8 x 2 GPUs"
        );
        assert_eq!(
            job_cpu_seconds(100, 4, 2, None),
            800,
            "rows from before the column"
        );
        assert_eq!(
            job_cpu_seconds(100, 4, 2, Some(0)),
            800,
            "an empty value falls back too"
        );
    }

    #[test]
    fn a_coordinator_filter_is_applied_before_the_row_limit() {
        let accounts = vec!["physics".to_string()];
        let query = JobHistoryQuery {
            coordinated: Some(("alice", &accounts)),
            limit: 10,
            ..Default::default()
        };
        let sql = job_history_query(&query).sql();
        let sql = sql.as_str();
        // The select list names user_name, so the predicate is the comparison.
        let pred = sql.find("user_name = ").expect("visible-row predicate");
        let limit = sql.find("ORDER BY submit_time DESC LIMIT").expect("limit");
        assert!(
            sql.contains("FROM jobs WHERE 1=1"),
            "this is the history statement, not a stand-in: {sql}"
        );
        assert!(pred < limit, "{sql}");
        assert!(sql.contains("account = ANY"), "{sql}");
    }

    #[test]
    fn the_history_statement_reads_the_qos_column() {
        let sql = job_history_query(&JobHistoryQuery::default()).sql();
        let sql = sql.as_str();
        let (select_list, _) = sql.split_once(" FROM jobs").expect("a SELECT FROM jobs");
        assert!(select_list.split(',').any(|c| c.trim() == "qos"), "{sql}");
    }

    #[test]
    fn history_query_limit_keeps_one_probe_row_past_the_cap() {
        assert_eq!(history_query_limit(0), i64::from(DEFAULT_QUERY_LIMIT));
        assert_eq!(history_query_limit(101), 101);
        assert_eq!(
            history_query_limit(spur_core::accounting::MAX_JOB_HISTORY_FETCH),
            i64::from(spur_core::accounting::MAX_JOB_HISTORY_FETCH)
        );
        assert_eq!(
            history_query_limit(1_000_000),
            i64::from(spur_core::accounting::MAX_JOB_HISTORY_FETCH)
        );
    }

    #[test]
    fn the_history_window_bounds_end_time_and_submit_time() {
        let at = DateTime::<Utc>::UNIX_EPOCH;
        let query = JobHistoryQuery {
            window: HistoryWindow {
                start: Some(at),
                end: Some(at),
            },
            ..Default::default()
        };
        let sql = job_history_query(&query).sql();
        let sql = sql.as_str();
        assert!(
            sql.contains(" AND (end_time IS NULL OR end_time >= $1)"),
            "{sql}"
        );
        assert!(sql.contains(" AND submit_time < $2"), "{sql}");
        // The select list names start_time, so only a comparison on it is ruled out.
        assert!(!sql.contains("start_time >="), "{sql}");
        assert!(!sql.contains("start_time <"), "{sql}");
    }

    #[test]
    fn each_history_window_bound_applies_on_its_own() {
        let at = DateTime::<Utc>::UNIX_EPOCH;
        let only_start = JobHistoryQuery {
            window: HistoryWindow {
                start: Some(at),
                end: None,
            },
            ..Default::default()
        };
        let sql = job_history_query(&only_start).sql();
        let sql = sql.as_str();
        assert!(sql.contains("end_time >= $1"), "{sql}");
        assert!(!sql.contains("submit_time <"), "{sql}");

        let only_end = JobHistoryQuery {
            window: HistoryWindow {
                start: None,
                end: Some(at),
            },
            ..Default::default()
        };
        let sql = job_history_query(&only_end).sql();
        let sql = sql.as_str();
        assert!(sql.contains("submit_time < $1"), "{sql}");
        assert!(!sql.contains("end_time >="), "{sql}");
    }

    #[test]
    fn job_history_reads_the_recorded_cpus() {
        let sql = job_history_query(&JobHistoryQuery::default()).sql();
        let sql = sql.as_str();
        assert!(sql.contains(" cpus_per_task, alloc_cpus,"), "{sql}");
    }
}

// A macro rather than a `const` so the EXPLAIN test can build its statement with
// `concat!`, which needs a literal on both sides.
macro_rules! consumed_wall_minutes_sql {
    () => {
        r#"
        SELECT qos,
               SUM(GREATEST(
                 EXTRACT(EPOCH FROM (
                   LEAST(COALESCE(end_time, now()), now())
                   - GREATEST(start_time, now() - make_interval(days => $1))
                 )),
                 0
               ))::BIGINT as wall_seconds
        FROM jobs
        WHERE qos <> ''
          AND start_time IS NOT NULL
          AND (end_time IS NULL OR end_time > now() - make_interval(days => $1))
        GROUP BY qos
        "#
    };
}

/// Wall-clock minutes consumed per QOS inside the trailing `window_days`, for
/// `GrpWall` enforcement. Running jobs count their elapsed time so far, and a job
/// that started before the window contributes only the part inside it.
///
/// Each row is clamped at zero inside the `SUM`, not after it: start/end times can
/// be written by callers outside the controller and can skew, and a single
/// end-before-start row would otherwise cancel real consumption in the same QOS
/// and under-report the budget.
pub async fn consumed_wall_minutes_by_qos(
    pool: &PgPool,
    window_days: u32,
) -> anyhow::Result<HashMap<String, u64>> {
    let rows = sqlx::query(consumed_wall_minutes_sql!())
        .bind(window_days as i32)
        .fetch_all(pool)
        .await?;

    let consumed = rows
        .iter()
        .map(|row| {
            let seconds = row
                .get::<Option<i64>, _>("wall_seconds")
                .unwrap_or(0)
                .max(0);
            (row.get::<String, _>("qos"), seconds as u64 / 60)
        })
        .collect();

    Ok(consumed)
}

#[derive(Debug)]
pub struct UsageRecord {
    pub user_name: String,
    pub account: String,
    pub cpu_seconds: i64,
    pub gpu_seconds: i64,
    pub job_count: u64,
    pub period_start: DateTime<Utc>,
}

use chrono::Timelike;

// ============================================================
// Account / User / QOS management (sacctmgr operations)
// ============================================================

/// A single bound value in a dynamically built accounting write. The variant
/// carries the concrete type so one builder can mix columns; the `Null*`
/// variants bind SQL `NULL` for `None`, which is how a nullable column is
/// cleared.
#[derive(Clone, Copy)]
enum SqlVal<'a> {
    Text(&'a str),
    NullText(Option<&'a str>),
    Int(i32),
    NullInt(Option<i32>),
    Real(f64),
    Bool(bool),
}

fn push_bound(qb: &mut QueryBuilder<sqlx::Postgres>, val: SqlVal<'_>) {
    match val {
        SqlVal::Bool(v) => qb.push_bind(v),
        SqlVal::Text(v) => qb.push_bind(v),
        SqlVal::NullText(v) => qb.push_bind(v),
        SqlVal::Int(v) => qb.push_bind(v),
        SqlVal::NullInt(v) => qb.push_bind(v),
        SqlVal::Real(v) => qb.push_bind(v),
    };
}

/// Which half of an upsert ran. `sacctmgr modify` reaches the same RPC as
/// `add`, so only the write itself can tell the audit log which verb to record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Upserted {
    Created,
    Updated,
    /// The row existed and the request restated nothing, so `ON CONFLICT DO
    /// NOTHING` matched without touching it.
    Unchanged,
}

/// What an upsert did, and to which columns.
pub struct Upsert {
    pub outcome: Upserted,
    /// `{column: {"from": .., "to": ..}}` for the columns the write actually
    /// changed. Empty on an insert, where there is no prior value.
    pub changed: serde_json::Value,
}

impl Upsert {
    fn unchanged() -> Self {
        Self {
            outcome: Upserted::Unchanged,
            changed: serde_json::Value::Object(serde_json::Map::new()),
        }
    }
}

/// Columns whose value differs between the two row snapshots. Both sides come
/// from `to_jsonb` on the same table, so like is compared with like.
fn changed_columns(before: &serde_json::Value, after: &serde_json::Value) -> serde_json::Value {
    let (Some(before), Some(after)) = (before.as_object(), after.as_object()) else {
        return serde_json::Value::Object(serde_json::Map::new());
    };
    let diff = after.iter().filter_map(|(col, new)| {
        let old = before.get(col)?;
        (old != new).then(|| (col.clone(), serde_json::json!({ "from": old, "to": new })))
    });
    serde_json::Value::Object(diff.collect())
}

impl Upserted {
    fn from_xmax(inserted: Option<bool>) -> Self {
        match inserted {
            Some(true) => Self::Created,
            Some(false) => Self::Updated,
            None => Self::Unchanged,
        }
    }

    /// The verb to audit. An unchanged row still existed beforehand, so
    /// recording `create` would claim something that did not happen.
    pub fn action(self) -> super::TxnAction {
        match self {
            Self::Created => super::TxnAction::Create,
            Self::Updated | Self::Unchanged => super::TxnAction::Update,
        }
    }
}

/// The tables `upsert_row` can target. A closed set of variants (not a free
/// `&str`) so the table name and ON CONFLICT target spliced into the SQL text
/// can only ever be known literals — no caller can route user input into a
/// SQL identifier position, even by mistake in future edits.
#[derive(Clone, Copy)]
enum UpsertTable {
    Accounts,
    Qos,
}

impl UpsertTable {
    fn name(self) -> &'static str {
        match self {
            UpsertTable::Accounts => "accounts",
            UpsertTable::Qos => "qos",
        }
    }

    fn conflict_target(self) -> &'static str {
        match self {
            UpsertTable::Accounts | UpsertTable::Qos => "name",
        }
    }
}

/// Insert `keys` + `updates`, updating only `updates` columns on conflict
/// (identity `keys` never overwritten; absent columns keep their stored value,
/// take the schema default on insert — the partial-patch contract). No `updates`
/// = create-if-absent. Table is a closed enum, columns `&'static str` — injection-safe.
async fn upsert_row(
    conn: &mut PgConnection,
    table: UpsertTable,
    keys: &[(&'static str, SqlVal<'_>)],
    updates: &[(&'static str, SqlVal<'_>)],
) -> anyhow::Result<Upsert> {
    // Locked so the prior row cannot change before the write lands. Not a CTE:
    // Postgres does not evaluate one referenced only from RETURNING.
    let mut pq: QueryBuilder<sqlx::Postgres> = QueryBuilder::new("SELECT to_jsonb(p) FROM ");
    pq.push(table.name()).push(" p WHERE ");
    let mut first = true;
    for (col, val) in keys {
        if !first {
            pq.push(" AND ");
        }
        first = false;
        pq.push("p.").push(*col).push(" = ");
        push_bound(&mut pq, *val);
    }
    pq.push(" FOR UPDATE");
    let before: Option<serde_json::Value> =
        pq.build_query_scalar().fetch_optional(&mut *conn).await?;

    let mut qb: QueryBuilder<sqlx::Postgres> = QueryBuilder::new("INSERT INTO ");
    qb.push(table.name()).push(" (");
    let mut first = true;
    for (col, _) in keys.iter().chain(updates.iter()) {
        if !first {
            qb.push(", ");
        }
        first = false;
        qb.push(*col);
    }
    qb.push(") VALUES (");
    first = true;
    for (_, val) in keys.iter().chain(updates.iter()) {
        if !first {
            qb.push(", ");
        }
        first = false;
        push_bound(&mut qb, *val);
    }
    qb.push(") ON CONFLICT (")
        .push(table.conflict_target())
        .push(")");
    if updates.is_empty() {
        qb.push(" DO NOTHING");
    } else {
        qb.push(" DO UPDATE SET ");
        first = true;
        for (col, _) in updates {
            if !first {
                qb.push(", ");
            }
            first = false;
            qb.push(*col).push(" = EXCLUDED.").push(*col);
        }
    }
    // `xmax` is zero only on a fresh insert, so this distinguishes the two
    // halves of the upsert in the same statement — no pre-read, no race.
    qb.push(" RETURNING (xmax = 0), to_jsonb(");
    qb.push(table.name()).push(".*)");
    let row: Option<(bool, serde_json::Value)> =
        qb.build_query_as().fetch_optional(&mut *conn).await?;

    let Some((inserted, after)) = row else {
        // `DO NOTHING` matched an existing row and returned none.
        return Ok(Upsert::unchanged());
    };
    Ok(Upsert {
        outcome: Upserted::from_xmax(Some(inserted)),
        changed: match before {
            Some(before) => changed_columns(&before, &after),
            None => serde_json::Value::Object(serde_json::Map::new()),
        },
    })
}

/// Partial-patch fields for [`upsert_account`]. Outer `None` leaves the column
/// unchanged (partial patch on modify); for nullable columns the inner `None`
/// clears it to SQL `NULL`.
#[derive(Default)]
pub struct AccountUpdate<'a> {
    pub description: Option<&'a str>,
    pub organization: Option<&'a str>,
    pub parent: Option<Option<&'a str>>,
    pub fairshare: Option<i32>,
    pub max_running_jobs: Option<Option<i32>>,
    pub grp_tres: Option<Option<&'a str>>,
    pub default_qos: Option<Option<&'a str>>,
    pub allowed_qos: Option<Option<&'a str>>,
}

/// Create or update an account, writing only the fields set in `u`. `modify`
/// sends just the restated fields, so unset columns are preserved; `add` sets
/// all of them.
pub async fn upsert_account<'a>(
    conn: &mut PgConnection,
    name: &'a str,
    u: AccountUpdate<'a>,
) -> anyhow::Result<Upsert> {
    let keys = [("name", SqlVal::Text(name))];
    let mut updates: Vec<(&'static str, SqlVal)> = Vec::new();
    if let Some(v) = u.description {
        updates.push(("description", SqlVal::Text(v)));
    }
    if let Some(v) = u.organization {
        updates.push(("organization", SqlVal::Text(v)));
    }
    if let Some(v) = u.parent {
        updates.push(("parent_account", SqlVal::NullText(v)));
    }
    if let Some(v) = u.fairshare {
        updates.push(("fairshare_weight", SqlVal::Int(v)));
    }
    if let Some(v) = u.max_running_jobs {
        updates.push(("max_running_jobs", SqlVal::NullInt(v)));
    }
    if let Some(v) = u.grp_tres {
        updates.push(("grp_tres", SqlVal::NullText(v)));
    }
    if let Some(v) = u.default_qos {
        updates.push(("default_qos", SqlVal::NullText(v)));
    }
    if let Some(v) = u.allowed_qos {
        updates.push(("allowed_qos", SqlVal::NullText(v)));
    }
    upsert_row(conn, UpsertTable::Accounts, &keys, &updates).await
}

/// Accounts whose parent is `name`.
pub async fn child_accounts(conn: &mut PgConnection, name: &str) -> anyhow::Result<Vec<String>> {
    Ok(
        sqlx::query_scalar("SELECT name FROM accounts WHERE parent_account = $1 ORDER BY name")
            .bind(name)
            .fetch_all(&mut *conn)
            .await?,
    )
}

/// Users with an association in `name`.
pub async fn account_users(conn: &mut PgConnection, name: &str) -> anyhow::Result<Vec<String>> {
    Ok(
        sqlx::query_scalar("SELECT DISTINCT name FROM users WHERE account = $1 ORDER BY name")
            .bind(name)
            .fetch_all(&mut *conn)
            .await?,
    )
}

/// Delete an account.
pub async fn delete_account(conn: &mut PgConnection, name: &str) -> anyhow::Result<()> {
    sqlx::query("DELETE FROM account_coordinators WHERE account = $1")
        .bind(name)
        .execute(&mut *conn)
        .await?;
    sqlx::query("DELETE FROM accounts WHERE name = $1")
        .bind(name)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// Rows inserted. Zero means this user already coordinates the account.
pub async fn add_coordinator(
    conn: &mut PgConnection,
    user: &str,
    account: &str,
) -> anyhow::Result<u64> {
    let res = sqlx::query(
        "INSERT INTO account_coordinators (user_name, account) VALUES ($1, $2) \
         ON CONFLICT (user_name, account) DO NOTHING",
    )
    .bind(user)
    .bind(account)
    .execute(&mut *conn)
    .await?;
    Ok(res.rows_affected())
}

pub async fn remove_coordinator(
    conn: &mut PgConnection,
    user: &str,
    account: &str,
) -> anyhow::Result<u64> {
    let res = sqlx::query("DELETE FROM account_coordinators WHERE user_name = $1 AND account = $2")
        .bind(user)
        .bind(account)
        .execute(&mut *conn)
        .await?;
    Ok(res.rows_affected())
}

pub async fn list_coordinators(pool: &PgPool) -> anyhow::Result<Vec<(String, String)>> {
    let rows = sqlx::query(
        "SELECT user_name, account FROM account_coordinators ORDER BY account, user_name",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .iter()
        .map(|r| (r.get("user_name"), r.get("account")))
        .collect())
}

/// The stored QOS edit, not the evaluated list. No row and a NULL column
/// are both "inherit". Read under [`lock_qos_grants`], so a `qos+=` applied
/// on top of it cannot lose a concurrent edit.
pub async fn account_allowed_qos(
    conn: &mut PgConnection,
    name: &str,
) -> anyhow::Result<Option<String>> {
    let row = sqlx::query("SELECT allowed_qos FROM accounts WHERE name = $1")
        .bind(name)
        .fetch_optional(&mut *conn)
        .await?;
    Ok(row.and_then(|row| row.get("allowed_qos")))
}

/// The user's own stored QOS edit on the partition-less association. Read
/// under [`lock_qos_grants`], like [`account_allowed_qos`].
pub async fn user_allowed_qos(
    conn: &mut PgConnection,
    user: &str,
    account: &str,
) -> anyhow::Result<Option<String>> {
    Ok(association_qos_cells(conn, account, Some(user))
        .await?
        .into_iter()
        .next()
        .and_then(|(_, allowed_qos, _)| allowed_qos))
}

/// List all accounts.
pub async fn list_accounts<'e>(
    exec: impl sqlx::PgExecutor<'e>,
) -> anyhow::Result<Vec<AccountRecord>> {
    let rows = sqlx::query(
        "SELECT name, description, organization, parent_account, fairshare_weight, \
         max_running_jobs, grp_tres, default_qos, allowed_qos \
         FROM accounts ORDER BY name",
    )
    .fetch_all(exec)
    .await?;

    Ok(rows
        .iter()
        .map(|r| AccountRecord {
            name: r.get("name"),
            description: r.get("description"),
            organization: r.get("organization"),
            parent: r.get("parent_account"),
            fairshare_weight: r.get("fairshare_weight"),
            max_running_jobs: r.get("max_running_jobs"),
            grp_tres: r.get("grp_tres"),
            default_qos: r.get("default_qos"),
            allowed_qos: r.get("allowed_qos"),
        })
        .collect())
}

#[derive(Debug)]
pub struct AccountRecord {
    pub name: String,
    pub description: String,
    pub organization: String,
    pub parent: Option<String>,
    pub fairshare_weight: i32,
    pub max_running_jobs: Option<i32>,
    /// Account resource allocation as a TRES string; None = unlimited.
    pub grp_tres: Option<String>,
    /// This account's own default QOS. None means inherit the parent's.
    pub default_qos: Option<String>,
    /// Raw QOS edit for the account. None means inherit. A plain list
    /// replaces the parent; `+name`/`-name` adds or removes.
    pub allowed_qos: Option<String>,
}

/// Update the partition-less association's columns, inserting the row if none
/// exists. `partition_name` is nullable (NULL != NULL), so `ON CONFLICT` can't
/// dedupe; the caller's per-user advisory lock serializes concurrent `add_user`s
/// so two can't double-insert. (`remove_user` takes no lock but only deletes.)
async fn upsert_association(
    conn: &mut PgConnection,
    user: &str,
    account: &str,
    updates: &[(&'static str, SqlVal<'_>)],
) -> anyhow::Result<()> {
    let mut qb: QueryBuilder<sqlx::Postgres> = QueryBuilder::new("UPDATE associations SET ");
    let mut first = true;
    for (col, val) in updates {
        if !first {
            qb.push(", ");
        }
        first = false;
        qb.push(*col).push(" = ");
        push_bound(&mut qb, *val);
    }
    qb.push(" WHERE user_name = ").push_bind(user);
    qb.push(" AND account = ").push_bind(account);
    qb.push(" AND (partition_name IS NULL OR partition_name = '')");
    let updated = qb.build().execute(&mut *conn).await?;
    if updated.rows_affected() > 0 {
        return Ok(());
    }

    let mut qb: QueryBuilder<sqlx::Postgres> =
        QueryBuilder::new("INSERT INTO associations (user_name, account");
    for (col, _) in updates {
        qb.push(", ").push(*col);
    }
    qb.push(") VALUES (");
    qb.push_bind(user).push(", ").push_bind(account);
    for (_, val) in updates {
        qb.push(", ");
        push_bound(&mut qb, *val);
    }
    qb.push(")");
    qb.build().execute(&mut *conn).await?;
    Ok(())
}

/// Partial-patch fields for [`add_user`]. Outer `None` leaves the field
/// unchanged (partial patch on modify); for nullable columns the inner `None`
/// clears it. Numeric limits use `None` (not 0) for "no limit", matching how
/// `list_associations`/`AssociationCache` read an unset limit back out.
#[derive(Default)]
pub struct UserUpdate<'a> {
    pub admin_level: Option<&'a str>,
    pub is_default: Option<bool>,
    pub default_qos: Option<Option<&'a str>>,
    pub allowed_qos: Option<Option<&'a str>>,
    pub max_running_jobs: Option<Option<i32>>,
    pub max_submit_jobs: Option<Option<i32>>,
    pub grp_submit_jobs: Option<Option<i32>>,
    pub max_tres_per_job: Option<Option<&'a str>>,
    pub grp_tres: Option<Option<&'a str>>,
    pub max_wall_min: Option<Option<i32>>,
}

/// Add or modify a user-account association, writing only the fields set in `u`
/// (partial patch). `is_default`: `Some(true)` makes this the default (demoting the
/// user's others), `Some(false)` clears it, `None` preserves it but still defaults a
/// brand-new user's first account. Limits/QOS live in a separate association row.
pub async fn add_user<'a>(
    conn: &mut PgConnection,
    user: &'a str,
    account: &'a str,
    u: UserUpdate<'a>,
) -> anyhow::Result<Upserted> {
    // Per-user advisory lock so concurrent modifies of two different accounts
    // for the same user serialize — otherwise both could win the demote race
    // below and end up default. Cheap: add_user is admin-path. The lock is
    // transaction-scoped, so it needs the caller's transaction to hold it.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1)::bigint)")
        .bind(user)
        .execute(&mut *conn)
        .await?;

    // Clear the default on the user's other rows *before* the upsert sets it
    // here, so the `one_default_account_per_user` unique index never sees two
    // non-null default_account rows mid-transaction.
    if u.is_default == Some(true) {
        sqlx::query(
            "UPDATE users SET default_account = NULL \
             WHERE name = $1 AND account <> $2 AND default_account IS NOT NULL",
        )
        .bind(user)
        .bind(account)
        .execute(&mut *conn)
        .await?;
    }

    // Partial-patch: COALESCE/CASE keep stored admin_level/default_account when
    // omitted ($3/$4 NULL); a brand-new user's first row still claims the default.
    let inserted: bool = sqlx::query_scalar(
        r#"
        INSERT INTO users (name, account, admin_level, default_account)
        VALUES ($1, $2, COALESCE($3, 'none'), CASE
            WHEN $4::bool THEN $2
            WHEN $4::bool IS NULL AND NOT EXISTS (
                SELECT 1 FROM users WHERE name = $1 AND default_account IS NOT NULL
            ) THEN $2
        END)
        ON CONFLICT (name, account) DO UPDATE SET
            admin_level = COALESCE($3, users.admin_level),
            default_account = CASE
                WHEN $4::bool IS NULL THEN users.default_account
                WHEN $4::bool THEN $2
                ELSE NULL
            END
        RETURNING (xmax = 0)
        "#,
    )
    .bind(user)
    .bind(account)
    .bind(u.admin_level)
    .bind(u.is_default)
    .fetch_one(&mut *conn)
    .await?;
    let outcome = Upserted::from_xmax(Some(inserted));

    let mut assoc: Vec<(&'static str, SqlVal)> = Vec::new();
    if let Some(v) = u.default_qos {
        assoc.push(("default_qos", SqlVal::NullText(v)));
    }
    if let Some(v) = u.allowed_qos {
        assoc.push(("allowed_qos", SqlVal::NullText(v)));
    }
    if let Some(v) = u.max_running_jobs {
        assoc.push(("max_running_jobs", SqlVal::NullInt(v)));
    }
    if let Some(v) = u.max_submit_jobs {
        assoc.push(("max_submit_jobs", SqlVal::NullInt(v)));
    }
    if let Some(v) = u.grp_submit_jobs {
        assoc.push(("grp_submit_jobs", SqlVal::NullInt(v)));
    }
    if let Some(v) = u.max_tres_per_job {
        assoc.push(("max_tres_per_job", SqlVal::NullText(v)));
    }
    if let Some(v) = u.grp_tres {
        assoc.push(("grp_tres", SqlVal::NullText(v)));
    }
    if let Some(v) = u.max_wall_min {
        assoc.push(("max_wall_min", SqlVal::NullInt(v)));
    }
    // Touch the association row (limits/QOS) only when a field was restated.
    if !assoc.is_empty() {
        upsert_association(&mut *conn, user, account, &assoc).await?;
    }

    Ok(outcome)
}

/// Remove a user from one account, or every account when `account` is empty.
pub async fn remove_user(
    conn: &mut PgConnection,
    user: &str,
    account: &str,
) -> anyhow::Result<u64> {
    // Same scope as the user rows. A removed user must not stay a coordinator,
    // or a later user of that name would inherit the role.
    sqlx::query(
        "DELETE FROM account_coordinators WHERE user_name = $1 AND ($2 = '' OR account = $2)",
    )
    .bind(user)
    .bind(account)
    .execute(&mut *conn)
    .await?;
    let associations =
        sqlx::query("DELETE FROM associations WHERE user_name = $1 AND ($2 = '' OR account = $2)")
            .bind(user)
            .bind(account)
            .execute(&mut *conn)
            .await?;
    let users = sqlx::query("DELETE FROM users WHERE name = $1 AND ($2 = '' OR account = $2)")
        .bind(user)
        .bind(account)
        .execute(&mut *conn)
        .await?;
    Ok(associations.rows_affected() + users.rows_affected())
}

/// List users, joining each one's own association row for `default_qos` and
/// the raw QOS edit. The returned `allowed_qos` is the evaluated list: the
/// user's edit applied on top of the account chain. `None` means no list
/// anywhere above them. `default_qos` is the user's own default, or the
/// nearest account default when they have none. `DISTINCT ON ... a.id DESC`
/// picks the newest row if legacy duplicates exist (pre-dating the add_user
/// upsert fix); it never touches the others.
pub async fn list_users(
    pool: &PgPool,
    account: Option<&str>,
    user: Option<&str>,
) -> anyhow::Result<Vec<UserRecord>> {
    list_users_visible(pool, account, user, None).await
}

pub async fn list_users_visible(
    pool: &PgPool,
    account: Option<&str>,
    user: Option<&str>,
    coordinated: Option<(&str, &[String])>,
) -> anyhow::Result<Vec<UserRecord>> {
    let (caller, accounts) = coordinated_bind(coordinated);
    let rows = sqlx::query(
        r#"
        SELECT DISTINCT ON (u.name, u.account)
            u.name, u.account, u.admin_level, u.default_account,
            a.default_qos, a.allowed_qos,
            a.max_running_jobs, a.max_submit_jobs, a.grp_submit_jobs,
            a.max_wall_min, a.max_tres_per_job, a.grp_tres,
            a.partition_name, a.fairshare_weight
        FROM users u
        LEFT JOIN associations a
            ON a.user_name = u.name AND a.account = u.account
                AND (a.partition_name IS NULL OR a.partition_name = '')
        WHERE ($1::TEXT IS NULL OR u.account = $1)
            AND ($2::TEXT IS NULL OR u.name = $2)
            AND ($3::TEXT IS NULL OR u.name = $3 OR u.account = ANY($4))
        ORDER BY u.name, u.account, a.id DESC NULLS LAST
        "#,
    )
    .bind(account)
    .bind(user)
    .bind(caller)
    .bind(accounts)
    .fetch_all(pool)
    .await?;

    let mut users: Vec<UserRecord> = rows
        .iter()
        .map(|r| UserRecord {
            name: r.get("name"),
            account: r.get("account"),
            admin_level: r.get("admin_level"),
            default_account: r.get("default_account"),
            default_qos: r.get("default_qos"),
            allowed_qos: r.get("allowed_qos"),
            max_running_jobs: r.get("max_running_jobs"),
            max_submit_jobs: r.get("max_submit_jobs"),
            grp_submit_jobs: r.get("grp_submit_jobs"),
            max_wall_min: r.get("max_wall_min"),
            max_tres_per_job: r.get("max_tres_per_job"),
            grp_tres: r.get("grp_tres"),
            partition: r.get("partition_name"),
            fairshare_weight: r.get("fairshare_weight"),
        })
        .collect();
    apply_qos_inheritance(pool, &mut users).await?;
    Ok(users)
}

/// Evaluated QOS list and default for every account, keyed by name. Takes the
/// full set so a child still inherits from a parent the caller may not see.
/// `universe` is every QOS name, from [`list_qos_names`].
pub fn account_effects(
    records: &[AccountRecord],
    universe: &[String],
) -> HashMap<String, qos_level::AccountEffect> {
    qos_level::evaluate_accounts(&account_nodes(records), universe)
}

pub fn account_nodes(records: &[AccountRecord]) -> Vec<qos_level::AccountNode<'_>> {
    records
        .iter()
        .map(|account| qos_level::AccountNode {
            name: &account.name,
            parent: account.parent.as_deref(),
            qos: account.allowed_qos.as_deref(),
            default_qos: account.default_qos.as_deref(),
        })
        .collect()
}

/// Replace each user's raw QOS edit with the evaluated list, and fill in a
/// default QOS inherited from the account chain. The raw cells stay in the
/// database; this only changes what readers see.
async fn apply_qos_inheritance(pool: &PgPool, users: &mut [UserRecord]) -> anyhow::Result<()> {
    if users.is_empty() {
        return Ok(());
    }
    let accounts = list_accounts(pool).await?;
    let universe = list_qos_names(pool).await?;
    let effects = account_effects(&accounts, &universe);
    let unrestricted = qos_level::EffectiveQos::unrestricted();
    for user in users.iter_mut() {
        let effect = effects.get(&user.account);
        let account_qos = effect.map_or(&unrestricted, |effect| &effect.qos);
        user.allowed_qos =
            qos_level::effective_user(user.allowed_qos.as_deref(), account_qos, &universe)
                .restriction();
        let own_default = user.default_qos.take().filter(|qos| !qos.is_empty());
        user.default_qos = own_default.or_else(|| effect.and_then(|e| e.default_qos.clone()));
    }
    Ok(())
}

#[derive(Debug)]
pub struct UserRecord {
    pub name: String,
    pub account: String,
    pub admin_level: String,
    pub default_account: Option<String>,
    /// The user's own default, or the account chain's when they set none.
    pub default_qos: Option<String>,
    /// Evaluated allow-list: the user's edit on top of the account chain.
    /// `None` means no list is set anywhere above them, so any QOS is allowed.
    /// `Some("")` means a list is set and every name was removed. Not the
    /// stored cell, so writing it back would pin an inherited list as the
    /// user's own.
    pub allowed_qos: Option<String>,
    pub max_running_jobs: Option<i32>,
    pub max_submit_jobs: Option<i32>,
    pub grp_submit_jobs: Option<i32>,
    pub max_wall_min: Option<i32>,
    pub max_tres_per_job: Option<String>,
    pub grp_tres: Option<String>,
    pub partition: Option<String>,
    pub fairshare_weight: Option<i32>,
}

/// List every user-account association's resource limits, one row per
/// partition-less association — the row the scheduler's admission check
/// enforces against. `DISTINCT ON ... id DESC` mirrors `list_users`: it
/// picks the newest row if legacy duplicates exist.
pub async fn list_associations(pool: &PgPool) -> anyhow::Result<Vec<AssociationRecord>> {
    let rows = sqlx::query(
        r#"
        SELECT DISTINCT ON (user_name, account)
            user_name, account, fairshare_weight, max_running_jobs, max_submit_jobs, grp_submit_jobs,
            max_tres_per_job, grp_tres, max_wall_min
        FROM associations
        WHERE partition_name IS NULL OR partition_name = ''
        ORDER BY user_name, account, id DESC
        "#,
    )
    .fetch_all(pool)
    .await?;

    Ok(rows
        .iter()
        .map(|r| AssociationRecord {
            user_name: r.get("user_name"),
            account: r.get("account"),
            fairshare_weight: r.get("fairshare_weight"),
            max_running_jobs: r.get("max_running_jobs"),
            max_submit_jobs: r.get("max_submit_jobs"),
            grp_submit_jobs: r.get("grp_submit_jobs"),
            max_tres_per_job: r.get("max_tres_per_job"),
            grp_tres: r.get("grp_tres"),
            max_wall_min: r.get("max_wall_min"),
        })
        .collect())
}

#[derive(Debug)]
pub struct AssociationRecord {
    pub user_name: String,
    pub account: String,
    pub fairshare_weight: i32,
    pub max_running_jobs: Option<i32>,
    pub max_submit_jobs: Option<i32>,
    pub grp_submit_jobs: Option<i32>,
    pub max_tres_per_job: Option<String>,
    pub grp_tres: Option<String>,
    pub max_wall_min: Option<i32>,
}

/// Partial-patch fields for [`upsert_qos`]. Outer `None` leaves the column
/// unchanged (partial patch on modify); for nullable columns the inner `None`
/// clears it to SQL `NULL`.
#[derive(Default)]
pub struct QosUpdate<'a> {
    pub description: Option<&'a str>,
    pub priority: Option<i32>,
    pub preempt_mode: Option<&'a str>,
    /// Comma-separated QOS names; `Some("")` clears the list.
    pub preempt: Option<&'a str>,
    pub usage_factor: Option<f64>,
    pub max_jobs_per_user: Option<Option<i32>>,
    pub max_wall_min: Option<Option<i32>>,
    pub max_tres_per_job: Option<Option<&'a str>>,
    pub max_submit_per_user: Option<Option<i32>>,
    pub max_submit_per_account: Option<Option<i32>>,
    pub grp_submit_jobs: Option<Option<i32>>,
    pub max_tres_per_user: Option<Option<&'a str>>,
    pub grp_tres: Option<Option<&'a str>>,
    pub grp_wall_min: Option<Option<i32>>,
    pub preempt_exempt_time: Option<Option<i32>>,
    pub grace_time: Option<Option<i32>>,
    pub idle_fill_preemptable: Option<bool>,
    pub flags: Option<&'a str>,
}

/// Create or update a QOS, writing only the fields set in `u`. `modify` sends
/// just the restated fields, so unset columns are preserved; `add` sets all of
/// them.
pub async fn upsert_qos<'a>(
    conn: &mut PgConnection,
    name: &'a str,
    u: QosUpdate<'a>,
) -> anyhow::Result<Upsert> {
    let keys = [("name", SqlVal::Text(name))];
    let mut updates: Vec<(&'static str, SqlVal)> = Vec::new();
    if let Some(v) = u.description {
        updates.push(("description", SqlVal::Text(v)));
    }
    if let Some(v) = u.priority {
        updates.push(("priority", SqlVal::Int(v)));
    }
    if let Some(v) = u.preempt_mode {
        updates.push(("preempt_mode", SqlVal::Text(v)));
    }
    if let Some(v) = u.usage_factor {
        updates.push(("usage_factor", SqlVal::Real(v)));
    }
    if let Some(v) = u.max_jobs_per_user {
        updates.push(("max_jobs_per_user", SqlVal::NullInt(v)));
    }
    if let Some(v) = u.max_wall_min {
        updates.push(("max_wall_min", SqlVal::NullInt(v)));
    }
    if let Some(v) = u.max_tres_per_job {
        updates.push(("max_tres_per_job", SqlVal::NullText(v)));
    }
    if let Some(v) = u.max_submit_per_user {
        updates.push(("max_submit_per_user", SqlVal::NullInt(v)));
    }
    if let Some(v) = u.max_submit_per_account {
        updates.push(("max_submit_per_account", SqlVal::NullInt(v)));
    }
    if let Some(v) = u.grp_submit_jobs {
        updates.push(("grp_submit_jobs", SqlVal::NullInt(v)));
    }
    if let Some(v) = u.max_tres_per_user {
        updates.push(("max_tres_per_user", SqlVal::NullText(v)));
    }
    if let Some(v) = u.grp_tres {
        updates.push(("grp_tres", SqlVal::NullText(v)));
    }
    if let Some(v) = u.grp_wall_min {
        updates.push(("grp_wall_min", SqlVal::NullInt(v)));
    }
    if let Some(v) = u.preempt {
        updates.push(("preempt", SqlVal::Text(v)));
    }
    if let Some(v) = u.idle_fill_preemptable {
        updates.push(("idle_fill_preemptable", SqlVal::Bool(v)));
    }
    if let Some(v) = u.preempt_exempt_time {
        updates.push(("preempt_exempt_time", SqlVal::NullInt(v)));
    }
    if let Some(v) = u.grace_time {
        updates.push(("grace_time", SqlVal::NullInt(v)));
    }
    if let Some(v) = u.flags {
        updates.push(("flags", SqlVal::Text(v)));
    }
    upsert_row(conn, UpsertTable::Qos, &keys, &updates).await
}

/// Delete a QOS.
pub async fn delete_qos(conn: &mut PgConnection, name: &str) -> anyhow::Result<()> {
    sqlx::query("DELETE FROM qos WHERE name = $1")
        .bind(name)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// An account (`user` is `None`) or association whose `qos=` list held only
/// the deleted QOS, so stripping it leaves the level inheriting.
#[derive(Debug, PartialEq, Eq)]
pub struct EmptiedList {
    pub account: String,
    pub user: Option<String>,
}

/// Drop a deleted QOS from every account and user list, as Slurm does, and
/// clear the defaults naming it so the nearest account default applies.
/// Otherwise a QOS created later under the same name would silently regain
/// every grant the old one had. Run under [`lock_qos_grants`].
pub async fn strip_qos_references(
    conn: &mut PgConnection,
    name: &str,
) -> anyhow::Result<Vec<EmptiedList>> {
    let mut emptied = Vec::new();
    let accounts: Vec<(String, String)> = sqlx::query_as(
        "SELECT name, allowed_qos FROM accounts WHERE allowed_qos IS NOT NULL ORDER BY name",
    )
    .fetch_all(&mut *conn)
    .await?;
    for (account, raw) in accounts {
        let Some(stripped) = stripped_edit(&raw, name) else {
            continue;
        };
        sqlx::query("UPDATE accounts SET allowed_qos = $1 WHERE name = $2")
            .bind(&stripped)
            .bind(&account)
            .execute(&mut *conn)
            .await?;
        if qos_level::emptied_exact_list(Some(&raw), stripped.as_deref()) {
            emptied.push(EmptiedList {
                account,
                user: None,
            });
        }
    }

    let associations: Vec<(i32, String, String, String)> = sqlx::query_as(
        "SELECT id, user_name, account, allowed_qos FROM associations \
         WHERE allowed_qos IS NOT NULL ORDER BY account, user_name",
    )
    .fetch_all(&mut *conn)
    .await?;
    for (id, user, account, raw) in associations {
        let Some(stripped) = stripped_edit(&raw, name) else {
            continue;
        };
        sqlx::query("UPDATE associations SET allowed_qos = $1 WHERE id = $2")
            .bind(&stripped)
            .bind(id)
            .execute(&mut *conn)
            .await?;
        if qos_level::emptied_exact_list(Some(&raw), stripped.as_deref()) {
            emptied.push(EmptiedList {
                account,
                user: Some(user),
            });
        }
    }

    for clear in [
        "UPDATE accounts SET default_qos = NULL WHERE default_qos = $1",
        "UPDATE associations SET default_qos = NULL WHERE default_qos = $1",
    ] {
        sqlx::query(clear).bind(name).execute(&mut *conn).await?;
    }
    Ok(emptied)
}

/// The new column value when `name` appears in `raw`, `None` when unchanged.
fn stripped_edit(raw: &str, name: &str) -> Option<Option<String>> {
    let stripped = qos_level::strip_name(Some(raw), name);
    (stripped.as_deref() != Some(raw)).then_some(stripped)
}

/// Every QOS name. The starting point for a `qos-=` when nothing above the
/// association sets a list.
pub async fn list_qos_names<'e>(exec: impl sqlx::PgExecutor<'e>) -> anyhow::Result<Vec<String>> {
    Ok(sqlx::query_scalar("SELECT name FROM qos ORDER BY name")
        .fetch_all(exec)
        .await?)
}

/// Raw `(user, allowed_qos, default_qos)` cells of the partition-less
/// associations in `account`, or only `user`'s when given.
pub async fn association_qos_cells(
    conn: &mut PgConnection,
    account: &str,
    user: Option<&str>,
) -> anyhow::Result<Vec<(String, Option<String>, Option<String>)>> {
    Ok(sqlx::query_as(
        "SELECT DISTINCT ON (user_name) user_name, allowed_qos, default_qos \
         FROM associations \
         WHERE account = $1 AND ($2::TEXT IS NULL OR user_name = $2) \
             AND (partition_name IS NULL OR partition_name = '') \
         ORDER BY user_name, id DESC",
    )
    .bind(account)
    .bind(user)
    .fetch_all(&mut *conn)
    .await?)
}

pub async fn user_exists(conn: &mut PgConnection, name: &str) -> anyhow::Result<bool> {
    let row = sqlx::query("SELECT 1 FROM users WHERE name = $1 LIMIT 1")
        .bind(name)
        .fetch_optional(&mut *conn)
        .await?;
    Ok(row.is_some())
}

/// Of the given QOS names, return those that don't exist, in input order.
/// A single query regardless of list length, so validating a user's allow-list
/// doesn't scale DB round-trips with the number of names in it.
pub async fn missing_qos<'e>(
    exec: impl sqlx::PgExecutor<'e>,
    names: &[&str],
) -> anyhow::Result<Vec<String>> {
    if names.is_empty() {
        return Ok(Vec::new());
    }
    let existing: Vec<String> = sqlx::query_scalar("SELECT name FROM qos WHERE name = ANY($1)")
        .bind(names)
        .fetch_all(exec)
        .await?;
    Ok(names
        .iter()
        .copied()
        .filter(|n| !existing.iter().any(|e| e == n))
        .map(str::to_string)
        .collect())
}

/// List all QOS.
pub async fn list_qos(pool: &PgPool) -> anyhow::Result<Vec<QosRecord>> {
    let rows = sqlx::query(
        "SELECT name, description, priority, preempt_mode, preempt, usage_factor, max_jobs_per_user, max_wall_min, max_tres_per_job, max_submit_per_user, max_submit_per_account, grp_submit_jobs, max_tres_per_user, grp_tres, grp_wall_min, preempt_exempt_time, grace_time, flags, idle_fill_preemptable FROM qos ORDER BY name"
    ).fetch_all(pool).await?;

    Ok(rows
        .iter()
        .map(|r| QosRecord {
            name: r.get("name"),
            description: r.get("description"),
            priority: r.get("priority"),
            preempt_mode: r.get("preempt_mode"),
            preempt: r.get::<Option<String>, _>("preempt").unwrap_or_default(),
            // Column is REAL (f32) in the schema; widen to the struct's f64.
            usage_factor: r.get::<f32, _>("usage_factor") as f64,
            max_jobs_per_user: r.get("max_jobs_per_user"),
            max_wall_min: r.get("max_wall_min"),
            max_tres_per_job: r.get("max_tres_per_job"),
            max_submit_per_user: r.get("max_submit_per_user"),
            max_submit_per_account: r.get("max_submit_per_account"),
            grp_submit_jobs: r.get("grp_submit_jobs"),
            max_tres_per_user: r.get("max_tres_per_user"),
            grp_tres: r.get("grp_tres"),
            grp_wall_min: r.get("grp_wall_min"),
            preempt_exempt_time: r.get("preempt_exempt_time"),
            grace_time: r.get("grace_time"),
            idle_fill_preemptable: r.get("idle_fill_preemptable"),
            flags: r.get("flags"),
        })
        .collect())
}

#[derive(Debug)]
pub struct QosRecord {
    pub name: String,
    pub description: String,
    pub priority: i32,
    pub preempt_mode: String,
    /// Comma-separated QOS names this QOS may preempt; empty string = none.
    pub preempt: String,
    pub usage_factor: f64,
    pub max_jobs_per_user: Option<i32>,
    pub max_wall_min: Option<i32>,
    pub max_tres_per_job: Option<String>,
    pub max_submit_per_user: Option<i32>,
    pub max_submit_per_account: Option<i32>,
    pub grp_submit_jobs: Option<i32>,
    pub max_tres_per_user: Option<String>,
    pub grp_tres: Option<String>,
    pub grp_wall_min: Option<i32>,
    pub preempt_exempt_time: Option<i32>,
    pub grace_time: Option<i32>,
    pub idle_fill_preemptable: bool,
    pub flags: String,
}

#[cfg(test)]
mod job_history_tests {
    use super::*;
    use chrono::Duration;

    fn test_job_id(slot: u32) -> JobId {
        const BASE: JobId = 9_000_000;
        BASE + (std::process::id() % 10_000) * 10 + slot
    }

    async fn test_pool() -> anyhow::Result<PgPool> {
        let url = std::env::var("DATABASE_URL")?;
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(5)
            .connect(&url)
            .await?;
        migrate(&pool).await?;
        Ok(pool)
    }

    async fn delete_jobs(pool: &PgPool, ids: &[JobId]) -> anyhow::Result<()> {
        for id in ids {
            sqlx::query("DELETE FROM jobs WHERE job_id = $1")
                .bind(*id as i64)
                .execute(pool)
                .await?;
        }
        Ok(())
    }

    /// Standalone-pool wrappers around `record_job_start`/`record_job_end`,
    /// which now take a `&mut PgConnection` so reconciliation can run them
    /// inside a transaction. Tests exercise the pool-per-call path here.
    #[allow(clippy::too_many_arguments)]
    async fn start(
        pool: &PgPool,
        job_id: JobId,
        name: &str,
        user: &str,
        account: &str,
        partition: &str,
        num_nodes: i32,
        num_tasks: i32,
        cpus_per_task: i32,
        memory_mb: i64,
        submit_time: DateTime<Utc>,
        start_time: DateTime<Utc>,
        reservation: &str,
    ) -> anyhow::Result<()> {
        start_with_qos(
            pool,
            job_id,
            name,
            user,
            account,
            partition,
            "",
            num_nodes,
            num_tasks,
            cpus_per_task,
            memory_mb,
            submit_time,
            start_time,
            reservation,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn start_with_qos(
        pool: &PgPool,
        job_id: JobId,
        name: &str,
        user: &str,
        account: &str,
        partition: &str,
        qos: &str,
        num_nodes: i32,
        num_tasks: i32,
        cpus_per_task: i32,
        memory_mb: i64,
        submit_time: DateTime<Utc>,
        start_time: DateTime<Utc>,
        reservation: &str,
    ) -> anyhow::Result<()> {
        let mut conn = pool.acquire().await?;
        record_job_start(
            &mut conn,
            &JobStartRecord {
                job_id,
                name: name.to_string(),
                user: user.to_string(),
                account: account.to_string(),
                partition: partition.to_string(),
                qos: qos.to_string(),
                num_nodes: num_nodes as u32,
                num_tasks: num_tasks as u32,
                cpus_per_task: cpus_per_task as u32,
                total_gpus: 0,
                memory_mb: memory_mb as u64,
                submit_time,
                start_time,
                reservation: Some(reservation.to_string()),
                nodelist: String::new(),
                idle_fill: false,
                time_limit_secs: None,
                alloc_cpus: None,
            },
        )
        .await
    }

    async fn end(
        pool: &PgPool,
        job_id: JobId,
        state: &str,
        exit_code: i32,
        end_time: DateTime<Utc>,
        exit_signal: i32,
        derived_exit_code: i32,
    ) -> anyhow::Result<()> {
        let mut conn = pool.acquire().await?;
        record_job_end(
            &mut conn,
            &JobEndRecord {
                exit_code,
                exit_signal,
                derived_exit_code,
                ..end_record(job_id, state, end_time)
            },
        )
        .await
    }

    #[tokio::test]
    #[ignore = "requires DATABASE_URL and PostgreSQL"]
    async fn usage_bills_the_allocated_cpus() {
        let pool = test_pool().await.unwrap();
        let job_id = test_job_id(97);
        let user = format!("alloc-billing-{job_id}");
        let start_time = Utc::now() - Duration::seconds(100);
        let mut conn = pool.acquire().await.unwrap();
        record_job_start(
            &mut conn,
            &JobStartRecord {
                job_id,
                name: "exclusive".into(),
                user: user.clone(),
                account: "acct".into(),
                partition: "gpu".into(),
                qos: String::new(),
                num_nodes: 1,
                num_tasks: 1,
                cpus_per_task: 1,
                total_gpus: 0,
                memory_mb: 0,
                submit_time: start_time,
                start_time,
                reservation: None,
                nodelist: String::new(),
                idle_fill: false,
                time_limit_secs: None,
                alloc_cpus: Some(64),
            },
        )
        .await
        .unwrap();
        record_job_end(
            &mut conn,
            &end_record(job_id, "COMPLETED", start_time + Duration::seconds(100)),
        )
        .await
        .unwrap();
        let billed: i64 = sqlx::query_scalar(
            "SELECT COALESCE(SUM(cpu_seconds), 0)::BIGINT FROM usage WHERE user_name = $1",
        )
        .bind(&user)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            billed, 6400,
            "64 allocated CPUs x 100 s, not 1 task x 1 CPU"
        );
    }

    fn end_record(job_id: JobId, state: &str, end_time: DateTime<Utc>) -> JobEndRecord {
        JobEndRecord {
            preemption_usage: None,
            job_id,
            state: state.to_string(),
            exit_code: 0,
            end_time,
            exit_signal: 0,
            derived_exit_code: 0,
            preempted_by: None,
            preempt_mode: String::new(),
            preempt_qos: String::new(),
            reason: None,
            reason_detail: String::new(),
            ended_by: String::new(),
            ended_by_uid: None,
            nodelist: String::new(),
            submission: None,
        }
    }

    /// Seeds one job through the real start/end path on `conn`, so the EXPLAIN test
    /// can build its fixture inside a transaction that rolls back. `end = None`
    /// leaves the job running with a NULL end_time.
    async fn seed_job(
        conn: &mut PgConnection,
        job_id: JobId,
        qos: &str,
        start_time: DateTime<Utc>,
        end: Option<DateTime<Utc>>,
    ) -> anyhow::Result<()> {
        record_job_start(
            conn,
            &JobStartRecord {
                job_id,
                name: "fixture".to_string(),
                user: "root".to_string(),
                account: String::new(),
                partition: String::new(),
                qos: qos.to_string(),
                num_nodes: 1,
                num_tasks: 1,
                cpus_per_task: 1,
                total_gpus: 0,
                memory_mb: 0,
                submit_time: start_time,
                start_time,
                reservation: Some(String::new()),
                nodelist: String::new(),
                idle_fill: false,
                time_limit_secs: None,
                alloc_cpus: None,
            },
        )
        .await?;
        if let Some(end_time) = end {
            record_job_end(conn, &end_record(job_id, "COMPLETED", end_time)).await?;
        }
        Ok(())
    }

    fn submitted_job(job_id: JobId) -> Job {
        let mut job = Job::new(
            job_id,
            spur_core::job::JobSpec {
                name: "never-started".into(),
                user: format!("spur_unstarted_{job_id}"),
                account: Some("proj".into()),
                partition: Some("gpu".into()),
                qos: Some("normal".into()),
                num_tasks: 6,
                cpus_per_task: 2,
                memory_per_node_mb: Some(256),
                time_limit: Some(Duration::seconds(90)),
                ..Default::default()
            },
        );
        job.submit_time = Utc::now() - Duration::hours(1);
        job
    }

    fn cancel_record(job: &Job) -> JobEndRecord {
        JobEndRecord {
            submission: Some(JobSubmission::for_job(job)),
            ..end_record(job.job_id, "CANCELLED", Utc::now())
        }
    }

    #[tokio::test]
    #[ignore = "requires DATABASE_URL and PostgreSQL"]
    async fn preemption_usage_accounting_preserves_newer_outcomes_against_delayed_end_writes(
    ) -> anyhow::Result<()> {
        let pool = test_pool().await?;
        let mut tx = pool.begin().await?;
        let job = submitted_job(9_800_530);
        let mut open = spur_core::preemption_usage::PreemptionUsage::default();
        open.open_one();
        let mut record = cancel_record(&job);
        record.preemption_usage = Some(open.clone());
        record_job_end(&mut tx, &record).await?;
        let mut settled = open.clone();
        settled.settle(Some((
            spur_core::preemption_usage::UnusedReason::Cancelled,
            spur_core::preemption_usage::PreemptionInitiator::User,
        )));
        record.preemption_usage = Some(settled.clone());
        record_job_end(&mut tx, &record).await?;
        record.preemption_usage = Some(open);
        record_job_end(&mut tx, &record).await?;
        record.preemption_usage = None;
        record_job_end(&mut tx, &record).await?;
        let stored = sqlx::query("SELECT preemption_usage FROM jobs WHERE job_id = $1")
            .bind(i64::from(job.job_id))
            .fetch_one(&mut *tx)
            .await?
            .get::<sqlx::types::Json<spur_core::preemption_usage::PreemptionUsage>, _>(
                "preemption_usage",
            )
            .0;
        assert_eq!(stored, settled);
        tx.rollback().await?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires DATABASE_URL and PostgreSQL"]
    async fn a_job_cancelled_before_it_starts_keeps_its_submission() -> anyhow::Result<()> {
        let pool = test_pool().await?;
        let mut tx = pool.begin().await?;
        let job = submitted_job(9_800_501);
        record_job_end(&mut tx, &cancel_record(&job)).await?;

        let row = sqlx::query(
            "SELECT name, user_name, account, partition_name, qos, num_tasks, cpus_per_task,
                    memory_mb, submit_time, time_limit_secs, start_time, state, usage_recorded
             FROM jobs WHERE job_id = $1",
        )
        .bind(i64::from(job.job_id))
        .fetch_one(&mut *tx)
        .await?;
        assert_eq!(row.get::<String, _>("name"), "never-started");
        assert_eq!(row.get::<String, _>("user_name"), job.spec.user);
        assert_eq!(row.get::<String, _>("account"), "proj");
        assert_eq!(row.get::<String, _>("partition_name"), "gpu");
        assert_eq!(row.get::<String, _>("qos"), "normal");
        assert_eq!(row.get::<i32, _>("num_tasks"), 6);
        assert_eq!(row.get::<i32, _>("cpus_per_task"), 2);
        assert_eq!(row.get::<i64, _>("memory_mb"), 256);
        assert_eq!(
            row.get::<DateTime<Utc>, _>("submit_time")
                .timestamp_micros(),
            job.submit_time.timestamp_micros()
        );
        assert_eq!(row.get::<Option<i64>, _>("time_limit_secs"), Some(90));
        assert_eq!(row.get::<Option<DateTime<Utc>>, _>("start_time"), None);
        assert_eq!(row.get::<String, _>("state"), "CANCELLED");
        assert!(!row.get::<bool, _>("usage_recorded"));
        tx.rollback().await?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires DATABASE_URL and PostgreSQL"]
    async fn an_end_does_not_rewrite_a_started_jobs_submission() -> anyhow::Result<()> {
        let pool = test_pool().await?;
        let mut tx = pool.begin().await?;
        let job_id = 9_800_502;
        let started = Utc::now() - Duration::minutes(5);
        seed_job(&mut tx, job_id, "", started, None).await?;
        record_job_end(&mut tx, &cancel_record(&submitted_job(job_id))).await?;

        let row =
            sqlx::query("SELECT name, user_name, start_time, state FROM jobs WHERE job_id = $1")
                .bind(i64::from(job_id))
                .fetch_one(&mut *tx)
                .await?;
        assert_eq!(row.get::<String, _>("name"), "fixture");
        assert_eq!(row.get::<String, _>("user_name"), "root");
        assert!(row.get::<Option<DateTime<Utc>>, _>("start_time").is_some());
        assert_eq!(row.get::<String, _>("state"), "CANCELLED");
        tx.rollback().await?;
        Ok(())
    }

    async fn stored_nodelist(conn: &mut PgConnection, job_id: JobId) -> anyhow::Result<String> {
        Ok(
            sqlx::query_scalar("SELECT nodelist FROM jobs WHERE job_id = $1")
                .bind(i64::from(job_id))
                .fetch_one(conn)
                .await?,
        )
    }

    #[tokio::test]
    #[ignore = "requires DATABASE_URL and PostgreSQL"]
    async fn an_end_that_creates_the_row_records_the_runs_nodes() -> anyhow::Result<()> {
        let pool = test_pool().await?;
        let mut tx = pool.begin().await?;
        let job = submitted_job(9_800_503);
        let record = JobEndRecord {
            nodelist: "node[01-02]".into(),
            ..cancel_record(&job)
        };
        record_job_end(&mut tx, &record).await?;

        assert_eq!(stored_nodelist(&mut tx, job.job_id).await?, "node[01-02]");
        tx.rollback().await?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires DATABASE_URL and PostgreSQL"]
    async fn an_end_fills_a_missing_nodelist_and_never_erases_one() -> anyhow::Result<()> {
        let pool = test_pool().await?;
        let mut tx = pool.begin().await?;
        let job_id = 9_800_504;
        let started = Utc::now() - Duration::minutes(5);
        seed_job(&mut tx, job_id, "", started, None).await?;
        let ended = |nodelist: &str| JobEndRecord {
            nodelist: nodelist.into(),
            ..end_record(job_id, "COMPLETED", Utc::now())
        };

        record_job_end(&mut tx, &ended("node07")).await?;
        assert_eq!(stored_nodelist(&mut tx, job_id).await?, "node07");

        record_job_end(&mut tx, &ended("")).await?;
        assert_eq!(stored_nodelist(&mut tx, job_id).await?, "node07");
        tx.rollback().await?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires DATABASE_URL and PostgreSQL"]
    async fn history_reports_the_qos_the_job_ran_under() -> anyhow::Result<()> {
        let pool = test_pool().await?;
        let id = test_job_id(92);
        let user = format!("spur_hist_qos_{}", std::process::id());
        delete_jobs(&pool, &[id]).await.ok();
        let t0 = Utc::now() - Duration::hours(1);
        start_with_qos(
            &pool, id, "qos", &user, "", "", "high", 1, 1, 1, 0, t0, t0, "",
        )
        .await?;
        end(&pool, id, "COMPLETED", 0, t0 + Duration::minutes(1), 0, 0).await?;

        let history = get_job_history(
            &pool,
            &JobHistoryQuery {
                job_ids: &[id],
                limit: 10,
                ..Default::default()
            },
        )
        .await;
        delete_jobs(&pool, &[id]).await.ok();
        sqlx::query("DELETE FROM usage WHERE user_name = $1")
            .bind(&user)
            .execute(&pool)
            .await?;

        let history = history?;
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].qos, "high");
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires DATABASE_URL and PostgreSQL"]
    async fn get_job_history_query_builder() -> anyhow::Result<()> {
        let pool = test_pool().await?;
        let id0 = test_job_id(0);
        let id1 = test_job_id(1);
        let id2 = test_job_id(2);
        let ids = [id0, id1, id2];

        let pid = std::process::id();
        let user_a = format!("spur_hist_a_{pid}");
        let user_b = format!("spur_hist_b_{pid}");
        let account_one = format!("spur_acct1_{pid}");
        let account_two = format!("spur_acct2_{pid}");

        let t1 = Utc::now() - Duration::hours(2);
        let t2 = Utc::now() - Duration::hours(1);

        delete_jobs(&pool, &ids).await.ok();

        start(
            &pool,
            id0,
            "job-a",
            &user_a,
            &account_one,
            "debug",
            1,
            1,
            1,
            0,
            t1,
            t1,
            "",
        )
        .await?;
        end(&pool, id0, "COMPLETED", 0, t1 + Duration::minutes(5), 0, 0).await?;

        start(
            &pool,
            id1,
            "job-b",
            &user_b,
            &account_one,
            "debug",
            1,
            1,
            1,
            0,
            t1,
            t1,
            "",
        )
        .await?;
        end(&pool, id1, "FAILED", 137, t1 + Duration::minutes(5), 9, 137).await?;

        start(
            &pool,
            id2,
            "job-c",
            &user_a,
            &account_two,
            "debug",
            1,
            1,
            1,
            0,
            t2,
            t2,
            "",
        )
        .await?;
        end(&pool, id2, "COMPLETED", 0, t2 + Duration::minutes(5), 0, 0).await?;

        let by_user = get_job_history(
            &pool,
            &JobHistoryQuery {
                user: Some(&user_a),
                limit: 100,
                ..Default::default()
            },
        )
        .await?;
        assert_eq!(by_user.len(), 2);
        assert!(by_user.iter().all(|r| r.user_name == user_a));

        let by_account = get_job_history(
            &pool,
            &JobHistoryQuery {
                account: Some(&account_one),
                limit: 100,
                ..Default::default()
            },
        )
        .await?;
        assert_eq!(
            by_account
                .iter()
                .filter(|r| ids.contains(&r.job_id))
                .count(),
            2
        );

        let completed = get_job_history(
            &pool,
            &JobHistoryQuery {
                user: Some(&user_a),
                states: &[String::from("COMPLETED")],
                limit: 100,
                ..Default::default()
            },
        )
        .await?;
        assert_eq!(completed.len(), 2);

        let failed = get_job_history(
            &pool,
            &JobHistoryQuery {
                user: Some(&user_b),
                states: &[String::from("FAILED")],
                limit: 100,
                ..Default::default()
            },
        )
        .await?;
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].job_id, id1);
        assert_eq!(failed[0].exit_signal, 9);
        assert_eq!(failed[0].derived_exit_code, 137);

        let active_since_t2 = get_job_history(
            &pool,
            &JobHistoryQuery {
                user: Some(&user_a),
                window: HistoryWindow {
                    start: Some(t2),
                    end: None,
                },
                limit: 100,
                ..Default::default()
            },
        )
        .await?;
        assert_eq!(active_since_t2.len(), 1);
        assert_eq!(active_since_t2[0].job_id, id2);

        let limited = get_job_history(
            &pool,
            &JobHistoryQuery {
                user: Some(&user_a),
                limit: 1,
                ..Default::default()
            },
        )
        .await?;
        assert_eq!(limited.len(), 1);
        assert_eq!(limited[0].job_id, id2);

        let one = get_job_history(
            &pool,
            &JobHistoryQuery {
                job_ids: &[id1],
                limit: 100,
                ..Default::default()
            },
        )
        .await?;
        assert_eq!(one.len(), 1);
        assert_eq!(one[0].job_id, id1);

        let subset = get_job_history(
            &pool,
            &JobHistoryQuery {
                job_ids: &[id0, id2],
                limit: 100,
                ..Default::default()
            },
        )
        .await?;
        let mut got: Vec<JobId> = subset
            .iter()
            .map(|r| r.job_id)
            .filter(|id| ids.contains(id))
            .collect();
        got.sort_unstable();
        assert_eq!(got, vec![id0, id2]);

        let missing = get_job_history(
            &pool,
            &JobHistoryQuery {
                job_ids: &[404_040_404],
                limit: 100,
                ..Default::default()
            },
        )
        .await?;
        assert!(missing.is_empty());

        // Filters compose: a job-ID set intersected with a user still scopes by user.
        let scoped = get_job_history(
            &pool,
            &JobHistoryQuery {
                user: Some(&user_a),
                job_ids: &[id0, id1],
                limit: 100,
                ..Default::default()
            },
        )
        .await?;
        assert_eq!(scoped.len(), 1);
        assert_eq!(scoped[0].job_id, id0);

        delete_jobs(&pool, &ids).await?;
        Ok(())
    }

    struct WindowCase {
        what: &'static str,
        submitted: DateTime<Utc>,
        /// `None` for a job cancelled while it was still pending.
        started: Option<DateTime<Utc>>,
        /// `None` for a job that is still running.
        ended: Option<DateTime<Utc>>,
        selected: bool,
    }

    async fn seed_cancelled_while_pending(
        pool: &PgPool,
        job_id: JobId,
        user: &str,
        case: &WindowCase,
    ) -> anyhow::Result<()> {
        let end_time = case
            .ended
            .ok_or_else(|| anyhow::anyhow!("a pending job has no accounting row"))?;
        let mut job = submitted_job(job_id);
        job.spec.user = user.to_string();
        job.submit_time = case.submitted;
        let cancelled = JobEndRecord {
            end_time,
            ..cancel_record(&job)
        };
        let mut conn = pool.acquire().await?;
        record_job_end(&mut conn, &cancelled).await
    }

    async fn seed_window_case(
        pool: &PgPool,
        job_id: JobId,
        user: &str,
        case: &WindowCase,
    ) -> anyhow::Result<()> {
        let Some(started) = case.started else {
            return seed_cancelled_while_pending(pool, job_id, user, case).await;
        };
        start(
            pool,
            job_id,
            "window",
            user,
            "",
            "debug",
            1,
            1,
            1,
            0,
            case.submitted,
            started,
            "",
        )
        .await?;
        let Some(ended) = case.ended else {
            return Ok(());
        };
        end(pool, job_id, "COMPLETED", 0, ended, 0, 0).await
    }

    #[tokio::test]
    #[ignore = "requires DATABASE_URL and PostgreSQL"]
    async fn job_history_window_selects_jobs_active_inside_it() -> anyhow::Result<()> {
        let pool = test_pool().await?;
        let user = format!("spur_window_{}", std::process::id());
        let hour = Duration::hours(1);
        let opens = Utc::now() - hour * 6;
        let closes = opens + hour * 2;

        let cases = [
            WindowCase {
                what: "was over before the window opened",
                submitted: opens - hour * 3,
                started: Some(opens - hour * 2),
                ended: Some(opens - hour),
                selected: false,
            },
            WindowCase {
                what: "began before the window and ran into it",
                submitted: opens - hour * 2,
                started: Some(opens - hour),
                ended: Some(opens + hour),
                selected: true,
            },
            WindowCase {
                what: "ended exactly as the window opened",
                submitted: opens - hour * 2,
                started: Some(opens - hour),
                ended: Some(opens),
                selected: true,
            },
            WindowCase {
                what: "began and ended inside the window",
                submitted: opens + hour / 4,
                started: Some(opens + hour / 2),
                ended: Some(opens + hour),
                selected: true,
            },
            WindowCase {
                what: "began inside the window and outlived it",
                submitted: closes - hour,
                started: Some(closes - hour / 2),
                ended: Some(closes + hour),
                selected: true,
            },
            WindowCase {
                what: "began before the window and is still running",
                submitted: opens - hour * 2,
                started: Some(opens - hour),
                ended: None,
                selected: true,
            },
            WindowCase {
                what: "was submitted inside the window and started after it",
                submitted: closes - hour,
                started: Some(closes + hour),
                ended: Some(closes + hour * 2),
                selected: true,
            },
            WindowCase {
                what: "was cancelled inside the window before it started",
                submitted: opens - hour,
                started: None,
                ended: Some(opens + hour),
                selected: true,
            },
            WindowCase {
                what: "was submitted exactly as the window closed",
                submitted: closes,
                started: Some(closes + hour / 2),
                ended: Some(closes + hour),
                selected: false,
            },
            WindowCase {
                what: "was submitted after the window closed and is still running",
                submitted: closes + hour,
                started: Some(closes + hour * 2),
                ended: None,
                selected: false,
            },
        ];
        let ids: Vec<JobId> = (60..).map(test_job_id).take(cases.len()).collect();

        delete_jobs(&pool, &ids).await.ok();
        let history = async {
            for (&id, case) in ids.iter().zip(&cases) {
                seed_window_case(&pool, id, &user, case).await?;
            }
            get_job_history(
                &pool,
                &JobHistoryQuery {
                    user: Some(&user),
                    window: HistoryWindow {
                        start: Some(opens),
                        end: Some(closes),
                    },
                    limit: 100,
                    ..Default::default()
                },
            )
            .await
        }
        .await;
        delete_jobs(&pool, &ids).await.ok();
        sqlx::query("DELETE FROM usage WHERE user_name = $1")
            .bind(&user)
            .execute(&pool)
            .await?;

        let history = history?;
        for (&id, case) in ids.iter().zip(&cases) {
            assert_eq!(
                history.iter().any(|r| r.job_id == id),
                case.selected,
                "a job that {}",
                case.what
            );
        }
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires DATABASE_URL and PostgreSQL"]
    async fn the_history_statement_is_not_left_prepared() -> anyhow::Result<()> {
        // One connection, so the check reads the session that ran the query.
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect(&std::env::var("DATABASE_URL")?)
            .await?;
        migrate(&pool).await?;
        let query = JobHistoryQuery {
            limit: 1,
            ..Default::default()
        };
        get_job_history(&pool, &query).await?;
        let cached = "SELECT $1::int";
        sqlx::query(cached).bind(1_i32).execute(&pool).await?;

        assert_eq!(
            prepared_statements(&pool, cached).await?,
            1,
            "with the statement cache off this test proves nothing"
        );
        let history = job_history_query(&query).sql();
        assert_eq!(prepared_statements(&pool, history.as_str()).await?, 0);
        Ok(())
    }

    async fn prepared_statements(pool: &PgPool, sql: &str) -> anyhow::Result<i64> {
        Ok(
            sqlx::query_scalar("SELECT count(*) FROM pg_prepared_statements WHERE statement = $1")
                .bind(sql)
                .fetch_one(pool)
                .await?,
        )
    }

    #[tokio::test]
    #[ignore = "requires DATABASE_URL and PostgreSQL"]
    async fn end_reason_is_stored_and_cleared_when_the_job_restarts() -> anyhow::Result<()> {
        let pool = test_pool().await?;
        let id = u32::MAX - 10;
        let user = format!("spur_end_reason_{}", std::process::id());
        delete_jobs(&pool, &[id]).await.ok();
        let t0 = Utc::now() - Duration::hours(1);
        start(&pool, id, "reason", &user, "", "", 1, 1, 1, 0, t0, t0, "").await?;

        let mut conn = pool.acquire().await?;
        record_job_end(
            &mut conn,
            &JobEndRecord {
                exit_code: 127,
                reason: Some(EndReason::NonZeroExitCode),
                reason_detail: "exit 127: command not found (shell convention)".into(),
                ended_by: "alice".into(),
                ended_by_uid: Some(1001),
                ..end_record(id, "FAILED", t0 + Duration::minutes(1))
            },
        )
        .await?;
        let row = sqlx::query(
            "SELECT reason, reason_detail, ended_by, ended_by_uid FROM jobs WHERE job_id = $1",
        )
        .bind(id as i64)
        .fetch_one(&pool)
        .await?;
        assert_eq!(row.get::<String, _>("ended_by"), "alice");
        assert_eq!(row.get::<Option<i64>, _>("ended_by_uid"), Some(1001));
        assert_eq!(row.get::<String, _>("reason"), "NonZeroExitCode");
        assert!(row
            .get::<String, _>("reason_detail")
            .contains("command not found"));

        start(&pool, id, "reason", &user, "", "", 1, 1, 1, 0, t0, t0, "").await?;
        let row = sqlx::query(
            "SELECT reason, reason_detail, ended_by, ended_by_uid FROM jobs WHERE job_id = $1",
        )
        .bind(id as i64)
        .fetch_one(&pool)
        .await?;
        delete_jobs(&pool, &[id]).await.ok();
        sqlx::query("DELETE FROM usage WHERE user_name = $1")
            .bind(&user)
            .execute(&pool)
            .await?;
        assert_eq!(row.get::<String, _>("reason"), "");
        assert_eq!(row.get::<String, _>("reason_detail"), "");
        assert_eq!(row.get::<String, _>("ended_by"), "");
        assert_eq!(row.get::<Option<i64>, _>("ended_by_uid"), None);
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires DATABASE_URL and PostgreSQL"]
    async fn nodelist_is_recorded_and_replaced_when_the_job_restarts() -> anyhow::Result<()> {
        let pool = test_pool().await?;
        let id = test_job_id(9);
        delete_jobs(&pool, &[id]).await.ok();
        let t0 = Utc::now() - Duration::hours(1);
        let record = |nodelist: &str| JobStartRecord {
            job_id: id,
            name: "nodelist".to_string(),
            user: format!("spur_nodelist_{}", std::process::id()),
            account: String::new(),
            partition: String::new(),
            qos: String::new(),
            num_nodes: 2,
            num_tasks: 2,
            cpus_per_task: 1,
            total_gpus: 0,
            memory_mb: 0,
            submit_time: t0,
            start_time: t0,
            reservation: None,
            nodelist: nodelist.to_string(),
            idle_fill: false,
            time_limit_secs: None,
            alloc_cpus: None,
        };
        let history = |pool: PgPool| async move {
            get_job_history(
                &pool,
                &JobHistoryQuery {
                    user: None,
                    account: None,
                    window: HistoryWindow::default(),
                    states: &[],
                    job_ids: &[id],
                    limit: 10,
                    coordinated: None,
                },
            )
            .await
        };

        let mut conn = pool.acquire().await?;
        record_job_start(&mut conn, &record("node[001-002]")).await?;
        let first = history(pool.clone()).await?;
        record_job_start(&mut conn, &record("node[007,010]")).await?;
        let restarted = history(pool.clone()).await?;
        drop(conn);
        delete_jobs(&pool, &[id]).await.ok();

        assert_eq!(first.len(), 1);
        assert_eq!(first[0].nodelist, "node[001-002]");
        assert_eq!(restarted.len(), 1);
        assert_eq!(restarted[0].nodelist, "node[007,010]");
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires DATABASE_URL and PostgreSQL"]
    async fn record_job_start_overwrites_reused_job_id() -> anyhow::Result<()> {
        let pool = test_pool().await?;
        let id = test_job_id(3);
        delete_jobs(&pool, &[id]).await.ok();

        let submit1 = Utc::now() - Duration::hours(3);
        let start1 = Utc::now() - Duration::hours(2);
        start(
            &pool, id, "old-job", "root", "acct-old", "debug", 2, 4, 2, 8192, submit1, start1, "",
        )
        .await?;
        end(
            &pool,
            id,
            "FAILED",
            137,
            start1 + Duration::minutes(5),
            9,
            137,
        )
        .await?;

        let submit2 = Utc::now() - Duration::minutes(90);
        let start2 = Utc::now() - Duration::hours(1);
        start(
            &pool, id, "new-job", "vm", "acct-new", "gpu", 1, 1, 1, 1024, submit2, start2, "",
        )
        .await?;

        let history = get_job_history(
            &pool,
            &JobHistoryQuery {
                limit: 100,
                ..Default::default()
            },
        )
        .await?
        .into_iter()
        .find(|r| r.job_id == id)
        .expect("reused job_id should still be queryable");
        assert_eq!(history.name, "new-job");
        assert_eq!(history.user_name, "vm");
        assert_eq!(history.account, "acct-new");
        assert_eq!(history.partition, "gpu");
        assert_eq!(history.state, "RUNNING");
        assert_eq!(history.exit_code, 0);
        assert_eq!(history.exit_signal, 0);
        assert_eq!(history.derived_exit_code, 0);
        assert!(history.end_time.is_none());
        assert_eq!(
            history.submit_time.timestamp(),
            submit2.timestamp(),
            "submit_time must not carry over from the previous job"
        );

        delete_jobs(&pool, &[id]).await?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires DATABASE_URL and PostgreSQL"]
    async fn job_ids_past_i32_survive_the_accounting_round_trip() -> anyhow::Result<()> {
        let pool = test_pool().await?;
        // The largest id the scheduler can hand out; as i32 it wrapped to -1 and,
        // job_id being the primary key, overwrote whatever row already held -1.
        let id = u32::MAX;
        let preempter = id - 1;
        let user = format!("spur_wide_id_{}", std::process::id());
        delete_jobs(&pool, &[id, preempter]).await.ok();

        let t0 = Utc::now() - Duration::hours(2);
        start(&pool, id, "wide", &user, "", "", 1, 1, 1, 0, t0, t0, "").await?;

        let mut conn = pool.acquire().await?;
        record_job_end(
            &mut conn,
            &JobEndRecord {
                preempted_by: Some(preempter),
                preempt_mode: "requeue".into(),
                preempt_qos: "high".into(),
                ..end_record(id, "PREEMPTED", Utc::now())
            },
        )
        .await?;
        drop(conn);

        let history = get_job_history(
            &pool,
            &JobHistoryQuery {
                user: Some(&user),
                limit: 100,
                ..Default::default()
            },
        )
        .await?;
        let row = history
            .iter()
            .find(|r| r.job_id == id)
            .expect("a job id above i32::MAX must be queryable under that same id");
        assert_eq!(
            row.preempted_by,
            Some(preempter),
            "the preempting job's id is a job id too, so it must survive the same width"
        );
        let states = job_accounting_states(&pool, &[id]).await?;
        assert!(
            states.contains_key(&id),
            "the reconciler looks rows up by id, so its lookup must use the same width"
        );

        delete_jobs(&pool, &[id, preempter]).await?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires DATABASE_URL and PostgreSQL"]
    async fn migrate_rewrites_a_legacy_narrowed_row_to_its_real_id() -> anyhow::Result<()> {
        let pool = test_pool().await?;
        // A pre-fix controller stored u32::MAX as -1 in the narrow columns; migrate
        // must widen and rewrite it so reads and reconciler lookups agree on the id.
        let id = u32::MAX;
        let user = format!("spur_legacy_id_{}", std::process::id());
        let outcome = migrate_rewrites_legacy_row_body(&pool, id, &user).await;
        clear_user_rows(&pool, &user).await.ok();
        let restore = widen_id_columns(&pool).await;
        outcome.and(restore)
    }

    async fn migrate_rewrites_legacy_row_body(
        pool: &PgPool,
        id: JobId,
        user: &str,
    ) -> anyhow::Result<()> {
        clear_user_rows(pool, user).await?;
        narrow_id_columns(pool).await?;
        sqlx::query(
            "INSERT INTO jobs (job_id, name, user_name, state, submit_time, preempted_by) \
             VALUES ($1, 'legacy', $2, 'COMPLETED', $3, $4)",
        )
        .bind(-1_i64)
        .bind(user)
        .bind(Utc::now())
        .bind(-2_i64)
        .execute(pool)
        .await?;

        migrate(pool).await?;

        let history = get_job_history(
            pool,
            &JobHistoryQuery {
                user: Some(user),
                limit: 100,
                ..Default::default()
            },
        )
        .await?;
        let row = history.first().expect("the migrated row must be returned");
        assert_eq!(
            row.job_id, id,
            "the narrowed id must be rewritten to its real value"
        );
        assert_eq!(row.preempted_by, Some(id - 1));

        let states = job_accounting_states(pool, &[id]).await?;
        assert!(
            states.contains_key(&id),
            "the reconciler looks the row up by its real id, so the rewrite must match it"
        );
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires DATABASE_URL and PostgreSQL"]
    async fn migrate_skips_a_legacy_id_whose_real_id_already_exists() -> anyhow::Result<()> {
        let pool = test_pool().await?;
        // Defensive: if the true id is already taken, the rewrite must skip the
        // negative row rather than duplicate it or violate the primary key.
        let user = format!("spur_guard_id_{}", std::process::id());
        clear_user_rows(&pool, &user).await.ok();
        for stored in [(u32::MAX as i64), -1_i64] {
            sqlx::query(
                "INSERT INTO jobs (job_id, name, user_name, state, submit_time) \
                 VALUES ($1, 'row', $2, 'COMPLETED', $3)",
            )
            .bind(stored)
            .bind(&user)
            .bind(Utc::now())
            .execute(&pool)
            .await?;
        }

        migrate(&pool).await?;

        let negatives: i64 =
            sqlx::query_scalar("SELECT count(*) FROM jobs WHERE user_name = $1 AND job_id < 0")
                .bind(&user)
                .fetch_one(&pool)
                .await?;
        assert_eq!(
            negatives, 1,
            "the colliding negative row must be left untouched"
        );
        let at_true_id: i64 =
            sqlx::query_scalar("SELECT count(*) FROM jobs WHERE user_name = $1 AND job_id = $2")
                .bind(&user)
                .bind(u32::MAX as i64)
                .fetch_one(&pool)
                .await?;
        assert_eq!(
            at_true_id, 1,
            "the pre-existing true-id row must be the only one"
        );

        clear_user_rows(&pool, &user).await?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires DATABASE_URL and PostgreSQL"]
    async fn migrate_widens_pre_fix_integer_job_ids() -> anyhow::Result<()> {
        let pool = test_pool().await?;
        let outcome = migrate_widens_body(&pool).await;
        // Restore the shared schema even on the failure path, so a serial `--ignored`
        // run does not leave every later test on a narrow column.
        let restore = widen_id_columns(&pool).await;
        outcome.and(restore)
    }

    async fn migrate_widens_body(pool: &PgPool) -> anyhow::Result<()> {
        // Reconstruct a pre-fix database by narrowing the three id columns back,
        // then let migrate() perform the upgrade an existing cluster would see.
        narrow_id_columns(pool).await?;
        for (table, column) in id_columns() {
            assert_eq!(
                column_type(pool, table, column).await?,
                "integer",
                "{table}.{column} must start narrow for this to test anything"
            );
        }

        migrate(pool).await?;

        for (table, column) in id_columns() {
            assert_eq!(
                column_type(pool, table, column).await?,
                "bigint",
                "migrate must widen {table}.{column} on an existing database"
            );
        }

        // Idempotent: a second run leaves the widened columns alone.
        migrate(pool).await?;
        for (table, column) in id_columns() {
            assert_eq!(column_type(pool, table, column).await?, "bigint");
        }
        Ok(())
    }

    fn id_columns() -> [(&'static str, &'static str); 3] {
        [
            ("jobs", "job_id"),
            ("jobs", "preempted_by"),
            ("tres_usage", "job_id"),
        ]
    }

    async fn narrow_id_columns(pool: &PgPool) -> anyhow::Result<()> {
        for stmt in [
            "ALTER TABLE jobs ALTER COLUMN job_id TYPE INTEGER",
            "ALTER TABLE jobs ALTER COLUMN preempted_by TYPE INTEGER",
            "ALTER TABLE tres_usage ALTER COLUMN job_id TYPE INTEGER",
        ] {
            sqlx::query(stmt).execute(pool).await?;
        }
        Ok(())
    }

    async fn widen_id_columns(pool: &PgPool) -> anyhow::Result<()> {
        for stmt in [
            "ALTER TABLE jobs ALTER COLUMN job_id TYPE BIGINT",
            "ALTER TABLE jobs ALTER COLUMN preempted_by TYPE BIGINT",
            "ALTER TABLE tres_usage ALTER COLUMN job_id TYPE BIGINT",
        ] {
            sqlx::query(stmt).execute(pool).await?;
        }
        Ok(())
    }

    async fn clear_user_rows(pool: &PgPool, user: &str) -> anyhow::Result<()> {
        sqlx::query("DELETE FROM jobs WHERE user_name = $1")
            .bind(user)
            .execute(pool)
            .await?;
        Ok(())
    }

    async fn column_type(pool: &PgPool, table: &str, column: &str) -> anyhow::Result<String> {
        Ok(sqlx::query_scalar::<_, String>(
            "SELECT data_type FROM information_schema.columns \
             WHERE table_schema = current_schema() AND table_name = $1 AND column_name = $2",
        )
        .bind(table)
        .bind(column)
        .fetch_one(pool)
        .await?)
    }

    /// GrpWall attributes consumption by the QOS recorded on each job, so a start
    /// that fails to persist it leaves every budget reading zero and the limit
    /// silently unenforced. Exercise the write and the aggregate together.
    #[tokio::test]
    #[ignore = "requires DATABASE_URL and PostgreSQL"]
    async fn consumed_wall_minutes_attributes_a_job_to_the_qos_it_ran_under() -> anyhow::Result<()>
    {
        let pool = test_pool().await?;
        let inside = test_job_id(4);
        let running = test_job_id(5);
        let expired = test_job_id(6);
        let clipped = test_job_id(7);
        let unqualified = test_job_id(8);
        let ids = [inside, running, expired, clipped, unqualified];
        delete_jobs(&pool, &ids).await.ok();

        let qos = format!("spur_gw_{}", std::process::id());
        let other = format!("{qos}_other");
        let clip = format!("{qos}_clip");
        let now = Utc::now();

        // Finished 30 minutes ago, ran 20 minutes: fully inside the window.
        start_with_qos(
            &pool,
            inside,
            "inside",
            "root",
            "",
            "",
            &qos,
            1,
            1,
            1,
            0,
            now - Duration::minutes(60),
            now - Duration::minutes(50),
            "",
        )
        .await?;
        end(
            &pool,
            inside,
            "COMPLETED",
            0,
            now - Duration::minutes(30),
            0,
            0,
        )
        .await?;

        // Still running: contributes the 10 minutes accrued so far. Seeded half a
        // minute past 10 so the truncating division cannot tip to 9 or 11 if the
        // test body takes a moment to reach the aggregate.
        start_with_qos(
            &pool,
            running,
            "running",
            "root",
            "",
            "",
            &qos,
            1,
            1,
            1,
            0,
            now - Duration::minutes(15),
            now - Duration::seconds(630),
            "",
        )
        .await?;

        // Ran a year ago under a different QOS: outside the window entirely.
        start_with_qos(
            &pool,
            expired,
            "expired",
            "root",
            "",
            "",
            &other,
            1,
            1,
            1,
            0,
            now - Duration::days(365),
            now - Duration::days(365),
            "",
        )
        .await?;
        end(
            &pool,
            expired,
            "COMPLETED",
            0,
            now - Duration::days(365) + Duration::minutes(90),
            0,
            0,
        )
        .await?;

        // Started 20 days ago and ended 2 days ago: with a 14-day window only the
        // last 12 days count. This is the only case that exercises the lower clamp
        // on `start_time`; without it, the whole 18-day run would be charged.
        start_with_qos(
            &pool,
            clipped,
            "clipped",
            "root",
            "",
            "",
            &clip,
            1,
            1,
            1,
            0,
            now - Duration::days(20),
            now - Duration::days(20),
            "",
        )
        .await?;
        end(
            &pool,
            clipped,
            "COMPLETED",
            0,
            now - Duration::days(2),
            0,
            0,
        )
        .await?;

        // No QOS: the `qos <> ''` filter is the only thing keeping every un-QOS'd
        // job in the cluster out of one shared bucket, so assert it is applied.
        start_with_qos(
            &pool,
            unqualified,
            "unqualified",
            "root",
            "",
            "",
            "",
            1,
            1,
            1,
            0,
            now - Duration::minutes(90),
            now - Duration::minutes(90),
            "",
        )
        .await?;
        end(
            &pool,
            unqualified,
            "COMPLETED",
            0,
            now - Duration::minutes(30),
            0,
            0,
        )
        .await?;

        let consumed = consumed_wall_minutes_by_qos(&pool, 14).await?;
        assert_eq!(
            consumed.get(&qos).copied(),
            Some(30),
            "20 finished + 10 accrued minutes must be attributed to the job's QOS"
        );
        assert_eq!(
            consumed.get(&other),
            None,
            "a job older than the window must not contribute"
        );
        assert_eq!(
            consumed.get(&clip).copied(),
            Some(12 * 24 * 60),
            "a job that began before the window must contribute only the part inside it"
        );
        assert_eq!(
            consumed.get(""),
            None,
            "jobs with no QOS must not collect in a shared bucket"
        );

        delete_jobs(&pool, &ids).await?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires DATABASE_URL and PostgreSQL"]
    async fn grp_wall_aggregate_is_servable_from_its_index() -> anyhow::Result<()> {
        let pool = test_pool().await?;
        let mut tx = pool.begin().await?;
        let now = Utc::now();

        // Seed a known shape inside the transaction so the plan is chosen from these
        // rows, not from ambient statistics left by sibling tests: two in-window,
        // one out-of-window, one still running (NULL end_time, the branch the
        // predicate deliberately omits), one with no QOS. ANALYZE makes it visible
        // to the planner; everything rolls back.
        let base = 9_100_000 + (std::process::id() % 10_000) * 10;
        seed_job(
            &mut tx,
            base,
            "gw",
            now - Duration::minutes(60),
            Some(now - Duration::minutes(30)),
        )
        .await?;
        seed_job(
            &mut tx,
            base + 1,
            "gw",
            now - Duration::days(5),
            Some(now - Duration::days(2)),
        )
        .await?;
        seed_job(
            &mut tx,
            base + 2,
            "gw",
            now - Duration::days(365),
            Some(now - Duration::days(364)),
        )
        .await?;
        seed_job(&mut tx, base + 3, "gw", now - Duration::minutes(15), None).await?;
        seed_job(
            &mut tx,
            base + 4,
            "",
            now - Duration::minutes(45),
            Some(now - Duration::minutes(20)),
        )
        .await?;
        sqlx::query("ANALYZE jobs").execute(&mut *tx).await?;

        // A partial index qualifies only if its predicate is implied by the query's
        // WHERE, which is the part that rots silently when either side is edited.
        // Forcing seqscan off makes the planner say whether the pairing still holds
        // on a table too small for it to prefer the index on cost alone.
        sqlx::query("SET LOCAL enable_seqscan = off")
            .execute(&mut *tx)
            .await?;
        let plan = sqlx::query(concat!("EXPLAIN ", consumed_wall_minutes_sql!()))
            .bind(14i32)
            .fetch_all(&mut *tx)
            .await?
            .iter()
            .map(|row| row.get::<String, _>(0))
            .collect::<Vec<_>>()
            .join("\n");

        assert!(
            plan.contains("idx_jobs_grp_wall_window"),
            "GrpWall consumption must be servable from idx_jobs_grp_wall_window; plan was:\n{plan}"
        );
        // A broken predicate degrades to idx_jobs_start_time (start_time IS NOT NULL is
        // indexable), not a seq scan — enable_seqscan = off is a cost penalty, not a
        // prohibition. That index scans all history, so its absence is what ties cost to the window.
        assert!(
            !plan.contains("idx_jobs_start_time"),
            "the window predicate no longer reaches idx_jobs_grp_wall_window, so the plan \
             degraded to the non-selective start_time index; plan was:\n{plan}"
        );

        tx.rollback().await?;
        Ok(())
    }

    /// The before/after pair a reader needs. Both snapshots come from `to_jsonb`
    /// on the same table, so unchanged columns compare equal and drop out.
    #[test]
    fn changed_columns_reports_only_what_moved() {
        let before = serde_json::json!({
            "name": "normal", "max_wall_min": 60, "priority": 5, "grp_tres": null
        });
        let after = serde_json::json!({
            "name": "normal", "max_wall_min": 120, "priority": 5, "grp_tres": "cpu=4"
        });

        assert_eq!(
            changed_columns(&before, &after),
            serde_json::json!({
                "max_wall_min": { "from": 60, "to": 120 },
                "grp_tres": { "from": null, "to": "cpu=4" },
            }),
            "unchanged columns must not appear"
        );
    }

    #[test]
    fn changed_columns_is_empty_when_nothing_moved() {
        let row = serde_json::json!({ "name": "normal", "max_wall_min": 60 });
        assert_eq!(changed_columns(&row, &row), serde_json::json!({}));
        // An insert has no prior snapshot at all.
        assert_eq!(
            changed_columns(&serde_json::Value::Null, &row),
            serde_json::json!({})
        );
    }

    /// `sacctmgr modify` and `add` share one RPC, so the audit verb comes from
    /// this mapping rather than the method.
    #[test]
    fn an_upsert_that_found_a_row_audits_as_an_update() {
        assert_eq!(Upserted::Created.action(), super::super::TxnAction::Create);
        assert_eq!(Upserted::Updated.action(), super::super::TxnAction::Update);
        assert_eq!(
            Upserted::Unchanged.action(),
            super::super::TxnAction::Update
        );
    }

    #[tokio::test]
    #[ignore = "requires DATABASE_URL and PostgreSQL"]
    async fn upsert_qos_reports_whether_it_created_or_updated() -> anyhow::Result<()> {
        let pool = test_pool().await?;
        let mut conn = pool.acquire().await?;
        let name = format!("spur_upsert_{}", std::process::id());
        sqlx::query("DELETE FROM qos WHERE name = $1")
            .bind(&name)
            .execute(&mut *conn)
            .await?;

        let wall = |m: i32| QosUpdate {
            max_wall_min: Some(Some(m)),
            ..Default::default()
        };

        let created = upsert_qos(&mut conn, &name, wall(60)).await?;
        assert_eq!(created.outcome, Upserted::Created, "first write inserts");
        assert_eq!(
            created.changed,
            serde_json::json!({}),
            "an insert has no prior value to diff against"
        );

        // The `sacctmgr modify qos ... set maxwall=120` case: a real UPDATE,
        // and the pair a reader needs to answer "what did it used to be".
        let updated = upsert_qos(&mut conn, &name, wall(120)).await?;
        assert_eq!(updated.outcome, Upserted::Updated);
        assert_eq!(
            updated.changed,
            serde_json::json!({ "max_wall_min": { "from": 60, "to": 120 } }),
            "only the column that moved, with both sides"
        );

        // Restating the same value touches the row but changes nothing.
        let same = upsert_qos(&mut conn, &name, wall(120)).await?;
        assert_eq!(same.outcome, Upserted::Updated);
        assert_eq!(same.changed, serde_json::json!({}), "no column moved");

        // No fields restated, so the statement is ON CONFLICT DO NOTHING.
        let untouched = upsert_qos(&mut conn, &name, QosUpdate::default()).await?;
        assert_eq!(untouched.outcome, Upserted::Unchanged);

        sqlx::query("DELETE FROM qos WHERE name = $1")
            .bind(&name)
            .execute(&mut *conn)
            .await?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires DATABASE_URL and PostgreSQL"]
    async fn list_qos_round_trips_all_limits() -> anyhow::Result<()> {
        // Regression: usage_factor is REAL (f32) in the schema; decoding it as
        // f64 panicked the worker and broke ListQos (and the controller's QoS
        // cache) until widened. Exercise the full upsert -> list path.
        let pool = test_pool().await?;
        let name = format!("spur_qos_{}", std::process::id());
        sqlx::query("DELETE FROM qos WHERE name = $1")
            .bind(&name)
            .execute(&pool)
            .await?;

        upsert_qos(
            &mut *pool.acquire().await?,
            &name,
            QosUpdate {
                idle_fill_preemptable: Some(true),
                description: Some("d"),
                priority: Some(5),
                preempt_mode: Some("cluster"),
                preempt: None,
                usage_factor: Some(1.5),
                max_jobs_per_user: Some(Some(3)),
                max_wall_min: Some(Some(60)),
                max_tres_per_job: Some(Some("cpu=2")),
                max_submit_per_user: Some(Some(4)),
                max_submit_per_account: Some(Some(7)),
                grp_submit_jobs: Some(Some(9)),
                max_tres_per_user: Some(Some("cpu=16")),
                grp_tres: Some(Some("cpu=64")),
                grp_wall_min: Some(Some(120)),
                preempt_exempt_time: None,
                grace_time: None,
                flags: Some("DenyOnLimit"),
            },
        )
        .await?;

        let got = list_qos(&pool)
            .await?
            .into_iter()
            .find(|q| q.name == name)
            .expect("qos present");
        assert_eq!(got.usage_factor, 1.5);
        assert_eq!(got.priority, 5);
        assert_eq!(got.max_jobs_per_user, Some(3));
        assert_eq!(got.max_wall_min, Some(60));
        assert_eq!(got.max_tres_per_job.as_deref(), Some("cpu=2"));
        assert_eq!(got.max_submit_per_user, Some(4));
        assert_eq!(got.max_submit_per_account, Some(7));
        assert_eq!(got.grp_submit_jobs, Some(9));
        assert_eq!(got.max_tres_per_user.as_deref(), Some("cpu=16"));
        assert_eq!(got.grp_tres.as_deref(), Some("cpu=64"));
        assert_eq!(got.grp_wall_min, Some(120));
        assert_eq!(got.flags, "DenyOnLimit");
        assert!(got.idle_fill_preemptable);

        sqlx::query("DELETE FROM qos WHERE name = $1")
            .bind(&name)
            .execute(&pool)
            .await?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires DATABASE_URL and PostgreSQL"]
    async fn qos_grace_time_unset_vs_zero_round_trips() -> anyhow::Result<()> {
        let pool = test_pool().await?;
        let name = format!("spur_qos_grace_{}", std::process::id());
        sqlx::query("DELETE FROM qos WHERE name = $1")
            .bind(&name)
            .execute(&pool)
            .await?;

        async fn grace_time_of(pool: &PgPool, name: &str) -> anyhow::Result<Option<i32>> {
            let got = list_qos(pool)
                .await?
                .into_iter()
                .find(|q| q.name == name)
                .expect("qos present");
            Ok(got.grace_time)
        }

        upsert_qos(
            &mut *pool.acquire().await?,
            &name,
            QosUpdate {
                description: Some("created without a grace time"),
                ..Default::default()
            },
        )
        .await?;
        assert_eq!(grace_time_of(&pool, &name).await?, None);

        upsert_qos(
            &mut *pool.acquire().await?,
            &name,
            QosUpdate {
                grace_time: Some(Some(600)),
                ..Default::default()
            },
        )
        .await?;
        assert_eq!(grace_time_of(&pool, &name).await?, Some(600));

        upsert_qos(
            &mut *pool.acquire().await?,
            &name,
            QosUpdate {
                description: Some("modified"),
                ..Default::default()
            },
        )
        .await?;
        assert_eq!(grace_time_of(&pool, &name).await?, Some(600));

        upsert_qos(
            &mut *pool.acquire().await?,
            &name,
            QosUpdate {
                grace_time: Some(Some(0)),
                ..Default::default()
            },
        )
        .await?;
        assert_eq!(grace_time_of(&pool, &name).await?, Some(0));

        upsert_qos(
            &mut *pool.acquire().await?,
            &name,
            QosUpdate {
                grace_time: Some(None),
                ..Default::default()
            },
        )
        .await?;
        assert_eq!(grace_time_of(&pool, &name).await?, None);

        sqlx::query("DELETE FROM qos WHERE name = $1")
            .bind(&name)
            .execute(&pool)
            .await?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires DATABASE_URL and PostgreSQL"]
    async fn add_user_round_trips_default_qos() -> anyhow::Result<()> {
        let pool = test_pool().await?;
        let pid = std::process::id();
        let user = format!("spur_qosdef_user_{pid}");
        let account = format!("spur_qosdef_acct_{pid}");
        let qos_name = format!("spur_qosdef_qos_{pid}");

        sqlx::query("DELETE FROM associations WHERE user_name = $1")
            .bind(&user)
            .execute(&pool)
            .await?;
        sqlx::query("DELETE FROM users WHERE name = $1")
            .bind(&user)
            .execute(&pool)
            .await?;
        sqlx::query("DELETE FROM accounts WHERE name = $1")
            .bind(&account)
            .execute(&pool)
            .await?;
        sqlx::query("DELETE FROM qos WHERE name = $1")
            .bind(&qos_name)
            .execute(&pool)
            .await?;

        upsert_account(
            &mut *pool.acquire().await?,
            &account,
            AccountUpdate {
                description: Some("d"),
                organization: Some("o"),
                ..Default::default()
            },
        )
        .await?;
        upsert_qos(
            &mut *pool.acquire().await?,
            &qos_name,
            QosUpdate {
                description: Some("d"),
                ..Default::default()
            },
        )
        .await?;

        add_user(
            &mut *pool.acquire().await?,
            &user,
            &account,
            UserUpdate {
                admin_level: Some("none"),
                is_default: Some(true),
                default_qos: Some(Some(&qos_name)),
                ..Default::default()
            },
        )
        .await?;
        let got = list_users(&pool, Some(&account), None)
            .await?
            .into_iter()
            .find(|u| u.name == user)
            .expect("user present");
        assert_eq!(got.default_qos.as_deref(), Some(qos_name.as_str()));

        // An unrestated default_qos must be preserved while the restated field
        // is still applied.
        add_user(
            &mut *pool.acquire().await?,
            &user,
            &account,
            UserUpdate {
                max_running_jobs: Some(Some(5)),
                ..Default::default()
            },
        )
        .await?;
        let got = list_users(&pool, Some(&account), None)
            .await?
            .into_iter()
            .find(|u| u.name == user)
            .expect("user present");
        assert_eq!(got.default_qos.as_deref(), Some(qos_name.as_str()));

        // An explicit empty default_qos clears it.
        add_user(
            &mut *pool.acquire().await?,
            &user,
            &account,
            UserUpdate {
                default_qos: Some(None),
                ..Default::default()
            },
        )
        .await?;
        let got = list_users(&pool, Some(&account), None)
            .await?
            .into_iter()
            .find(|u| u.name == user)
            .expect("user present");
        assert_eq!(got.default_qos, None);

        sqlx::query("DELETE FROM associations WHERE user_name = $1")
            .bind(&user)
            .execute(&pool)
            .await?;
        sqlx::query("DELETE FROM users WHERE name = $1")
            .bind(&user)
            .execute(&pool)
            .await?;
        sqlx::query("DELETE FROM accounts WHERE name = $1")
            .bind(&account)
            .execute(&pool)
            .await?;
        sqlx::query("DELETE FROM qos WHERE name = $1")
            .bind(&qos_name)
            .execute(&pool)
            .await?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires DATABASE_URL and PostgreSQL"]
    async fn add_user_is_default_patches_default_account_only_when_restated() -> anyhow::Result<()>
    {
        let pool = test_pool().await?;
        let pid = std::process::id();
        let user = format!("spur_defacct_user_{pid}");
        let account = format!("spur_defacct_acct_{pid}");

        sqlx::query("DELETE FROM associations WHERE user_name = $1")
            .bind(&user)
            .execute(&pool)
            .await?;
        sqlx::query("DELETE FROM users WHERE name = $1")
            .bind(&user)
            .execute(&pool)
            .await?;
        sqlx::query("DELETE FROM accounts WHERE name = $1")
            .bind(&account)
            .execute(&pool)
            .await?;

        upsert_account(
            &mut *pool.acquire().await?,
            &account,
            AccountUpdate {
                description: Some("d"),
                ..Default::default()
            },
        )
        .await?;

        let default_account = |pool: PgPool, account: String, user: String| async move {
            list_users(&pool, Some(&account), None)
                .await
                .unwrap()
                .into_iter()
                .find(|u| u.name == user)
                .expect("user present")
                .default_account
        };

        // add with is_default=true records this account as the user's default.
        add_user(
            &mut *pool.acquire().await?,
            &user,
            &account,
            UserUpdate {
                is_default: Some(true),
                ..Default::default()
            },
        )
        .await?;
        assert_eq!(
            default_account(pool.clone(), account.clone(), user.clone())
                .await
                .as_deref(),
            Some(account.as_str())
        );

        // An unrestated is_default must leave default_account untouched.
        add_user(
            &mut *pool.acquire().await?,
            &user,
            &account,
            UserUpdate {
                max_running_jobs: Some(Some(5)),
                ..Default::default()
            },
        )
        .await?;
        assert_eq!(
            default_account(pool.clone(), account.clone(), user.clone())
                .await
                .as_deref(),
            Some(account.as_str()),
            "unrestated is_default must not touch default_account"
        );

        // Restating is_default=false clears default_account.
        add_user(
            &mut *pool.acquire().await?,
            &user,
            &account,
            UserUpdate {
                is_default: Some(false),
                ..Default::default()
            },
        )
        .await?;
        assert_eq!(
            default_account(pool.clone(), account.clone(), user.clone()).await,
            None
        );

        // Restating is_default=true sets it back.
        add_user(
            &mut *pool.acquire().await?,
            &user,
            &account,
            UserUpdate {
                is_default: Some(true),
                ..Default::default()
            },
        )
        .await?;
        assert_eq!(
            default_account(pool.clone(), account.clone(), user.clone())
                .await
                .as_deref(),
            Some(account.as_str())
        );

        sqlx::query("DELETE FROM associations WHERE user_name = $1")
            .bind(&user)
            .execute(&pool)
            .await?;
        sqlx::query("DELETE FROM users WHERE name = $1")
            .bind(&user)
            .execute(&pool)
            .await?;
        sqlx::query("DELETE FROM accounts WHERE name = $1")
            .bind(&account)
            .execute(&pool)
            .await?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires DATABASE_URL and PostgreSQL"]
    async fn add_user_default_account_is_unique_per_user() -> anyhow::Result<()> {
        let pool = test_pool().await?;
        let pid = std::process::id();
        let user = format!("spur_1def_user_{pid}");
        let acct_a = format!("spur_1def_a_{pid}");
        let acct_b = format!("spur_1def_b_{pid}");

        sqlx::query("DELETE FROM associations WHERE user_name = $1")
            .bind(&user)
            .execute(&pool)
            .await?;
        sqlx::query("DELETE FROM users WHERE name = $1")
            .bind(&user)
            .execute(&pool)
            .await?;
        for a in [&acct_a, &acct_b] {
            sqlx::query("DELETE FROM accounts WHERE name = $1")
                .bind(a)
                .execute(&pool)
                .await?;
            upsert_account(
                &mut *pool.acquire().await?,
                a,
                AccountUpdate {
                    description: Some("d"),
                    ..Default::default()
                },
            )
            .await?;
        }

        // alice's default starts as account A, then B is made the default.
        add_user(
            &mut *pool.acquire().await?,
            &user,
            &acct_a,
            UserUpdate {
                is_default: Some(true),
                ..Default::default()
            },
        )
        .await?;
        add_user(
            &mut *pool.acquire().await?,
            &user,
            &acct_b,
            UserUpdate {
                is_default: Some(true),
                ..Default::default()
            },
        )
        .await?;

        // Only B remains the user's default in the users table; A is demoted.
        let users = list_users(&pool, None, Some(&user)).await?;
        let a_row = users
            .iter()
            .find(|u| u.account == acct_a)
            .expect("A row present");
        let b_row = users
            .iter()
            .find(|u| u.account == acct_b)
            .expect("B row present");
        assert_eq!(
            a_row.default_account, None,
            "A must be demoted when B becomes default"
        );
        assert_eq!(b_row.default_account.as_deref(), Some(acct_b.as_str()));

        sqlx::query("DELETE FROM associations WHERE user_name = $1")
            .bind(&user)
            .execute(&pool)
            .await?;
        sqlx::query("DELETE FROM users WHERE name = $1")
            .bind(&user)
            .execute(&pool)
            .await?;
        for a in [&acct_a, &acct_b] {
            sqlx::query("DELETE FROM accounts WHERE name = $1")
                .bind(a)
                .execute(&pool)
                .await?;
        }
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires DATABASE_URL and PostgreSQL"]
    async fn add_user_defaults_first_account_and_later_adds_dont_demote() -> anyhow::Result<()> {
        let pool = test_pool().await?;
        let pid = std::process::id();
        let user = format!("spur_defadd_user_{pid}");
        let acct_a = format!("spur_defadd_a_{pid}");
        let acct_b = format!("spur_defadd_b_{pid}");

        sqlx::query("DELETE FROM associations WHERE user_name = $1")
            .bind(&user)
            .execute(&pool)
            .await?;
        sqlx::query("DELETE FROM users WHERE name = $1")
            .bind(&user)
            .execute(&pool)
            .await?;
        for a in [&acct_a, &acct_b] {
            sqlx::query("DELETE FROM accounts WHERE name = $1")
                .bind(a)
                .execute(&pool)
                .await?;
            upsert_account(
                &mut *pool.acquire().await?,
                a,
                AccountUpdate {
                    description: Some("d"),
                    ..Default::default()
                },
            )
            .await?;
        }

        // A plain add (is_default = None) makes a user's first account the default.
        add_user(
            &mut *pool.acquire().await?,
            &user,
            &acct_a,
            UserUpdate::default(),
        )
        .await?;
        // A later plain add to another account must not demote that default.
        add_user(
            &mut *pool.acquire().await?,
            &user,
            &acct_b,
            UserUpdate::default(),
        )
        .await?;

        let users = list_users(&pool, None, Some(&user)).await?;
        let a_row = users
            .iter()
            .find(|u| u.account == acct_a)
            .expect("A row present");
        let b_row = users
            .iter()
            .find(|u| u.account == acct_b)
            .expect("B row present");
        assert_eq!(
            a_row.default_account.as_deref(),
            Some(acct_a.as_str()),
            "a user's first account must become the default"
        );
        assert_eq!(
            b_row.default_account, None,
            "a plain add must not steal the default from an existing account"
        );

        sqlx::query("DELETE FROM associations WHERE user_name = $1")
            .bind(&user)
            .execute(&pool)
            .await?;
        sqlx::query("DELETE FROM users WHERE name = $1")
            .bind(&user)
            .execute(&pool)
            .await?;
        for a in [&acct_a, &acct_b] {
            sqlx::query("DELETE FROM accounts WHERE name = $1")
                .bind(a)
                .execute(&pool)
                .await?;
        }
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires DATABASE_URL and PostgreSQL"]
    async fn migrate_upgrades_pre_fix_default_account_schema() -> anyhow::Result<()> {
        let pool = test_pool().await?;
        let pid = std::process::id();
        let user = format!("spur_dedup_user_{pid}");
        // Names chosen so acct_a sorts before acct_b: the dedup keeps the lowest.
        let acct_a = format!("spur_dedup_a_{pid}");
        let acct_b = format!("spur_dedup_b_{pid}");

        sqlx::query("DELETE FROM associations WHERE user_name = $1")
            .bind(&user)
            .execute(&pool)
            .await?;
        sqlx::query("DELETE FROM users WHERE name = $1")
            .bind(&user)
            .execute(&pool)
            .await?;
        for a in [&acct_a, &acct_b] {
            sqlx::query("DELETE FROM accounts WHERE name = $1")
                .bind(a)
                .execute(&pool)
                .await?;
            upsert_account(
                &mut *pool.acquire().await?,
                a,
                AccountUpdate {
                    description: Some("d"),
                    ..Default::default()
                },
            )
            .await?;
        }

        // Reconstruct a pre-fix database: the dead is_default column present and
        // two rows marked default (which the live index forbids). Drop the index,
        // restore the column, inject the rows, then let migrate() run the upgrade.
        sqlx::query("DROP INDEX IF EXISTS one_default_account_per_user")
            .execute(&pool)
            .await?;
        sqlx::query(
            "ALTER TABLE associations \
             ADD COLUMN IF NOT EXISTS is_default BOOLEAN NOT NULL DEFAULT false",
        )
        .execute(&pool)
        .await?;
        for a in [&acct_a, &acct_b] {
            sqlx::query(
                "INSERT INTO users (name, account, admin_level, default_account) \
                 VALUES ($1, $2, 'none', $2)",
            )
            .bind(&user)
            .bind(a)
            .execute(&pool)
            .await?;
            sqlx::query(
                "INSERT INTO associations (user_name, account, is_default) VALUES ($1, $2, true)",
            )
            .bind(&user)
            .bind(a)
            .execute(&pool)
            .await?;
        }

        // Re-running the schema drops the dead column, collapses the duplicates,
        // then rebuilds the index on the now-clean data.
        migrate(&pool).await?;

        let has_is_default: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM information_schema.columns \
             WHERE table_name = 'associations' AND column_name = 'is_default')",
        )
        .fetch_one(&pool)
        .await?;
        assert!(
            !has_is_default,
            "migrate must drop the redundant is_default column"
        );

        let users = list_users(&pool, None, Some(&user)).await?;
        let with_default: Vec<&str> = users
            .iter()
            .filter(|u| u.default_account.is_some())
            .map(|u| u.account.as_str())
            .collect();
        assert_eq!(
            with_default,
            vec![acct_a.as_str()],
            "exactly one default survives, the lowest account name"
        );

        // The rebuilt index now rejects a second default for the user.
        let dup = sqlx::query(
            "UPDATE users SET default_account = account WHERE name = $1 AND account = $2",
        )
        .bind(&user)
        .bind(&acct_b)
        .execute(&pool)
        .await;
        assert!(
            dup.is_err(),
            "unique index must reject a second default account"
        );

        sqlx::query("DELETE FROM associations WHERE user_name = $1")
            .bind(&user)
            .execute(&pool)
            .await?;
        sqlx::query("DELETE FROM users WHERE name = $1")
            .bind(&user)
            .execute(&pool)
            .await?;
        for a in [&acct_a, &acct_b] {
            sqlx::query("DELETE FROM accounts WHERE name = $1")
                .bind(a)
                .execute(&pool)
                .await?;
        }
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires DATABASE_URL and PostgreSQL"]
    async fn migrate_clears_defaults_naming_a_deleted_qos() -> anyhow::Result<()> {
        let pool = test_pool().await?;
        let pid = std::process::id();
        let live = format!("spur_staledef_live_{pid}");
        let gone = format!("spur_staledef_gone_{pid}");
        let kept = format!("spur_staledef_kept_{pid}");
        let stale = format!("spur_staledef_stale_{pid}");
        let user = format!("spur_staledef_user_{pid}");
        let cleanup = || async {
            sqlx::query("DELETE FROM associations WHERE user_name = $1")
                .bind(&user)
                .execute(&pool)
                .await?;
            sqlx::query("DELETE FROM users WHERE name = $1")
                .bind(&user)
                .execute(&pool)
                .await?;
            sqlx::query("DELETE FROM accounts WHERE name = ANY($1)")
                .bind([&kept, &stale])
                .execute(&pool)
                .await?;
            sqlx::query("DELETE FROM qos WHERE name = $1")
                .bind(&live)
                .execute(&pool)
                .await?;
            anyhow::Ok(())
        };
        cleanup().await?;

        // What an older controller left behind: defaults naming a QOS that
        // `delete qos` removed without touching them.
        upsert_qos(
            &mut *pool.acquire().await?,
            &live,
            QosUpdate {
                priority: Some(0),
                ..Default::default()
            },
        )
        .await?;
        for (account, default_qos) in [(&kept, &live), (&stale, &gone)] {
            upsert_account(
                &mut *pool.acquire().await?,
                account,
                AccountUpdate {
                    description: Some("d"),
                    default_qos: Some(Some(default_qos.as_str())),
                    ..Default::default()
                },
            )
            .await?;
        }
        add_user(
            &mut *pool.acquire().await?,
            &user,
            &kept,
            UserUpdate {
                admin_level: Some("none"),
                is_default: Some(true),
                default_qos: Some(Some(gone.as_str())),
                ..Default::default()
            },
        )
        .await?;

        for run in 1..=2 {
            migrate(&pool).await?;
            let accounts: Vec<(String, Option<String>)> = sqlx::query_as(
                "SELECT name, default_qos FROM accounts WHERE name = ANY($1) ORDER BY name",
            )
            .bind([&kept, &stale])
            .fetch_all(&pool)
            .await?;
            assert_eq!(
                accounts,
                vec![(kept.clone(), Some(live.clone())), (stale.clone(), None)],
                "run {run}: only the default naming a missing QOS is cleared"
            );
            let own: Option<String> =
                sqlx::query_scalar("SELECT default_qos FROM associations WHERE user_name = $1")
                    .bind(&user)
                    .fetch_one(&pool)
                    .await?;
            assert_eq!(own, None, "run {run}: the user's stale default is cleared");
            let users = list_users(&pool, Some(&kept), Some(&user)).await?;
            assert_eq!(
                users[0].default_qos.as_deref(),
                Some(live.as_str()),
                "run {run}: the user falls back to the account default"
            );
        }

        cleanup().await
    }

    #[tokio::test]
    #[ignore = "requires DATABASE_URL and PostgreSQL"]
    async fn migrate_pins_a_default_only_qos_scope_once() -> anyhow::Result<()> {
        let pool = test_pool().await?;
        let pid = std::process::id();
        let live = format!("spur_pin_live_{pid}");
        let other = format!("spur_pin_other_{pid}");
        let plain = format!("spur_pin_plain_{pid}");
        let listed = format!("spur_pin_listed_{pid}");
        let user = |role: &str| format!("spur_pin_{role}_{pid}");
        let users = [
            "scoped",
            "blank_list",
            "own_list",
            "account_list",
            "partitioned",
            "no_default",
            "stale",
        ]
        .map(user);
        let cleanup = || async {
            sqlx::query("DELETE FROM associations WHERE user_name = ANY($1)")
                .bind(&users)
                .execute(&pool)
                .await?;
            sqlx::query("DELETE FROM users WHERE name = ANY($1)")
                .bind(&users)
                .execute(&pool)
                .await?;
            sqlx::query("DELETE FROM accounts WHERE name = ANY($1)")
                .bind([&plain, &listed])
                .execute(&pool)
                .await?;
            sqlx::query("DELETE FROM qos WHERE name = ANY($1)")
                .bind([&live, &other])
                .execute(&pool)
                .await?;
            anyhow::Ok(())
        };
        cleanup().await?;

        for qos in [&live, &other] {
            upsert_qos(&mut *pool.acquire().await?, qos, QosUpdate::default()).await?;
        }
        for (account, allowed_qos) in [(&plain, None), (&listed, Some(other.as_str()))] {
            upsert_account(
                &mut *pool.acquire().await?,
                account,
                AccountUpdate {
                    description: Some("d"),
                    allowed_qos: Some(allowed_qos),
                    ..Default::default()
                },
            )
            .await?;
        }
        for (role, account, default_qos, allowed_qos) in [
            ("scoped", &plain, Some(live.as_str()), None),
            ("blank_list", &plain, Some(live.as_str()), None),
            (
                "own_list",
                &plain,
                Some(live.as_str()),
                Some(other.as_str()),
            ),
            ("account_list", &listed, Some(live.as_str()), None),
            ("partitioned", &plain, Some(live.as_str()), None),
            ("no_default", &plain, None, None),
            ("stale", &plain, Some("spur_pin_deleted"), None),
        ] {
            add_user(
                &mut *pool.acquire().await?,
                &user(role),
                account,
                UserUpdate {
                    admin_level: Some("none"),
                    is_default: Some(true),
                    default_qos: Some(default_qos),
                    allowed_qos: Some(allowed_qos),
                    ..Default::default()
                },
            )
            .await?;
        }
        // Rows only an older controller left: a list stored as '', which it
        // read as no list, and a per-partition row, which it never consulted.
        sqlx::query("UPDATE associations SET allowed_qos = '' WHERE user_name = $1")
            .bind(user("blank_list"))
            .execute(&pool)
            .await?;
        sqlx::query("UPDATE associations SET partition_name = 'gpu' WHERE user_name = $1")
            .bind(user("partitioned"))
            .execute(&pool)
            .await?;
        let lists = || async {
            let rows: Vec<(String, Option<String>)> = sqlx::query_as(
                "SELECT user_name, allowed_qos FROM associations WHERE user_name = ANY($1)",
            )
            .bind(&users)
            .fetch_all(&pool)
            .await?;
            anyhow::Ok(rows.into_iter().collect::<HashMap<_, _>>())
        };

        // Undo the one-time marker so these read as pre-upgrade rows.
        sqlx::query("DELETE FROM schema_migrations WHERE id = 'pin_default_only_qos_scope'")
            .execute(&pool)
            .await?;
        migrate(&pool).await?;
        assert_eq!(
            lists().await?,
            HashMap::from([
                (user("scoped"), Some(live.clone())),
                (user("blank_list"), Some(live.clone())),
                (user("own_list"), Some(other.clone())),
                (user("account_list"), None),
                (user("partitioned"), None),
                (user("no_default"), None),
                (user("stale"), None),
            ]),
            "only a default that limited its user becomes a list; a list, no default, \
             or a default naming a deleted QOS limited nothing"
        );

        add_user(
            &mut *pool.acquire().await?,
            &user("scoped"),
            &plain,
            UserUpdate {
                allowed_qos: Some(None),
                ..Default::default()
            },
        )
        .await?;
        migrate(&pool).await?;
        assert_eq!(
            lists().await?[&user("scoped")],
            None,
            "a list cleared after the upgrade stays cleared"
        );

        cleanup().await
    }

    #[tokio::test]
    #[ignore = "requires DATABASE_URL and PostgreSQL"]
    async fn migrate_resets_legacy_off_qos_but_not_a_later_explicit_off() -> anyhow::Result<()> {
        let pool = test_pool().await?;
        let name = format!("spur_qos_off_migration_{}", std::process::id());

        sqlx::query("DELETE FROM qos WHERE name = $1")
            .bind(&name)
            .execute(&pool)
            .await?;
        upsert_qos(
            &mut *pool.acquire().await?,
            &name,
            QosUpdate {
                priority: Some(0),
                preempt_mode: Some("off"),
                ..Default::default()
            },
        )
        .await?;

        // Undo the one-time marker so this row is treated as a pre-upgrade row
        // migrate() has never reset.
        sqlx::query("DELETE FROM schema_migrations WHERE id = 'qos_preempt_off_defaults_to_unset'")
            .execute(&pool)
            .await?;
        migrate(&pool).await?;
        let mode: String = sqlx::query_scalar("SELECT preempt_mode FROM qos WHERE name = $1")
            .bind(&name)
            .fetch_one(&pool)
            .await?;
        assert_eq!(
            mode, "",
            "a pre-existing literal 'off' row must reset to unset once"
        );

        // An explicit off set after the one-time reset must survive later runs.
        upsert_qos(
            &mut *pool.acquire().await?,
            &name,
            QosUpdate {
                preempt_mode: Some("off"),
                ..Default::default()
            },
        )
        .await?;
        migrate(&pool).await?;
        let mode: String = sqlx::query_scalar("SELECT preempt_mode FROM qos WHERE name = $1")
            .bind(&name)
            .fetch_one(&pool)
            .await?;
        assert_eq!(
            mode, "off",
            "an explicit off set after the one-time migration must not be reverted"
        );

        sqlx::query("DELETE FROM qos WHERE name = $1")
            .bind(&name)
            .execute(&pool)
            .await?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires DATABASE_URL and PostgreSQL"]
    async fn migrate_serializes_concurrent_runs() -> anyhow::Result<()> {
        // Two controllers booting against one database run migrate() at once;
        // the advisory lock must serialize them so neither errors nor deadlocks.
        let pool = test_pool().await?;
        let (first, second) = tokio::join!(migrate(&pool), migrate(&pool));
        first?;
        second?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires DATABASE_URL and PostgreSQL"]
    async fn missing_qos_reports_only_absent_names() -> anyhow::Result<()> {
        let pool = test_pool().await?;
        let pid = std::process::id();
        let present_a = format!("spur_mq_a_{pid}");
        let present_b = format!("spur_mq_b_{pid}");
        let absent = format!("spur_mq_absent_{pid}");

        for q in [&present_a, &present_b, &absent] {
            sqlx::query("DELETE FROM qos WHERE name = $1")
                .bind(q)
                .execute(&pool)
                .await?;
        }
        for q in [&present_a, &present_b] {
            upsert_qos(
                &mut *pool.acquire().await?,
                q,
                QosUpdate {
                    description: Some("d"),
                    ..Default::default()
                },
            )
            .await?;
        }

        // Empty input short-circuits without a query and reports nothing.
        assert!(missing_qos(&pool, &[]).await?.is_empty());

        // Only the absent name is returned, preserving input order and
        // ignoring existing names in any position.
        let missing = missing_qos(
            &pool,
            &[present_a.as_str(), absent.as_str(), present_b.as_str()],
        )
        .await?;
        assert_eq!(missing, vec![absent.clone()]);

        // All-present resolves to no missing.
        assert!(
            missing_qos(&pool, &[present_a.as_str(), present_b.as_str()])
                .await?
                .is_empty()
        );

        for q in [&present_a, &present_b, &absent] {
            sqlx::query("DELETE FROM qos WHERE name = $1")
                .bind(q)
                .execute(&pool)
                .await?;
        }
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires DATABASE_URL and PostgreSQL"]
    async fn add_user_round_trips_account_limits() -> anyhow::Result<()> {
        let pool = test_pool().await?;
        let pid = std::process::id();
        let user = format!("spur_assoclimru_user_{pid}");
        let account = format!("spur_assoclimru_acct_{pid}");

        sqlx::query("DELETE FROM associations WHERE user_name = $1")
            .bind(&user)
            .execute(&pool)
            .await?;
        sqlx::query("DELETE FROM users WHERE name = $1")
            .bind(&user)
            .execute(&pool)
            .await?;
        sqlx::query("DELETE FROM accounts WHERE name = $1")
            .bind(&account)
            .execute(&pool)
            .await?;

        upsert_account(
            &mut *pool.acquire().await?,
            &account,
            AccountUpdate {
                description: Some("d"),
                organization: Some("o"),
                ..Default::default()
            },
        )
        .await?;

        add_user(
            &mut *pool.acquire().await?,
            &user,
            &account,
            UserUpdate {
                admin_level: Some("none"),
                is_default: Some(true),
                max_running_jobs: Some(Some(2)),
                max_submit_jobs: Some(Some(4)),
                max_tres_per_job: Some(Some("cpu=8")),
                grp_tres: Some(Some("cpu=32")),
                max_wall_min: Some(Some(60)),
                ..Default::default()
            },
        )
        .await?;

        let got = list_associations(&pool)
            .await?
            .into_iter()
            .find(|a| a.user_name == user && a.account == account)
            .expect("association present");
        assert_eq!(got.max_running_jobs, Some(2));
        assert_eq!(got.max_submit_jobs, Some(4));
        assert_eq!(got.max_tres_per_job.as_deref(), Some("cpu=8"));
        assert_eq!(got.grp_tres.as_deref(), Some("cpu=32"));
        assert_eq!(got.max_wall_min, Some(60));

        // A partial update that restates only max_running_jobs must overwrite
        // that one limit while preserving every limit it didn't restate.
        add_user(
            &mut *pool.acquire().await?,
            &user,
            &account,
            UserUpdate {
                max_running_jobs: Some(Some(10)),
                ..Default::default()
            },
        )
        .await?;
        let got = list_associations(&pool)
            .await?
            .into_iter()
            .find(|a| a.user_name == user && a.account == account)
            .expect("association present");
        assert_eq!(got.max_running_jobs, Some(10));
        assert_eq!(got.max_submit_jobs, Some(4));
        assert_eq!(got.max_tres_per_job.as_deref(), Some("cpu=8"));
        assert_eq!(got.grp_tres.as_deref(), Some("cpu=32"));
        assert_eq!(got.max_wall_min, Some(60));

        // Explicitly clearing each limit (inner None) sets it back to no-limit.
        add_user(
            &mut *pool.acquire().await?,
            &user,
            &account,
            UserUpdate {
                max_running_jobs: Some(None),
                max_submit_jobs: Some(None),
                max_tres_per_job: Some(None),
                grp_tres: Some(None),
                max_wall_min: Some(None),
                ..Default::default()
            },
        )
        .await?;
        let got = list_associations(&pool)
            .await?
            .into_iter()
            .find(|a| a.user_name == user && a.account == account)
            .expect("association present");
        assert_eq!(got.max_running_jobs, None);
        assert_eq!(got.max_submit_jobs, None);
        assert_eq!(got.max_tres_per_job, None);
        assert_eq!(got.grp_tres, None);
        assert_eq!(got.max_wall_min, None);

        sqlx::query("DELETE FROM associations WHERE user_name = $1")
            .bind(&user)
            .execute(&pool)
            .await?;
        sqlx::query("DELETE FROM users WHERE name = $1")
            .bind(&user)
            .execute(&pool)
            .await?;
        sqlx::query("DELETE FROM accounts WHERE name = $1")
            .bind(&account)
            .execute(&pool)
            .await?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires DATABASE_URL and PostgreSQL"]
    async fn list_users_filters_by_user_name() -> anyhow::Result<()> {
        let pool = test_pool().await?;
        let pid = std::process::id();
        let account = format!("spur_userfilter_acct_{pid}");
        let matching_user = format!("spur_userfilter_match_{pid}");
        let other_user = format!("spur_userfilter_other_{pid}");

        sqlx::query("DELETE FROM associations WHERE user_name IN ($1, $2)")
            .bind(&matching_user)
            .bind(&other_user)
            .execute(&pool)
            .await?;
        sqlx::query("DELETE FROM users WHERE name IN ($1, $2)")
            .bind(&matching_user)
            .bind(&other_user)
            .execute(&pool)
            .await?;
        sqlx::query("DELETE FROM accounts WHERE name = $1")
            .bind(&account)
            .execute(&pool)
            .await?;

        upsert_account(
            &mut *pool.acquire().await?,
            &account,
            AccountUpdate {
                description: Some("d"),
                organization: Some("o"),
                ..Default::default()
            },
        )
        .await?;
        add_user(
            &mut *pool.acquire().await?,
            &matching_user,
            &account,
            UserUpdate {
                admin_level: Some("none"),
                is_default: Some(true),
                ..Default::default()
            },
        )
        .await?;
        add_user(
            &mut *pool.acquire().await?,
            &other_user,
            &account,
            UserUpdate {
                admin_level: Some("none"),
                is_default: Some(true),
                ..Default::default()
            },
        )
        .await?;

        let users = list_users(&pool, None, Some(&matching_user)).await?;
        assert_eq!(users.len(), 1);
        assert_eq!(users[0].name, matching_user);

        let users = list_users(&pool, Some(&account), Some(&matching_user)).await?;
        assert_eq!(users.len(), 1);
        assert_eq!(users[0].account, account);

        let users = list_users(&pool, Some(&account), Some("missing-user")).await?;
        assert!(users.is_empty());

        sqlx::query("DELETE FROM associations WHERE user_name IN ($1, $2)")
            .bind(&matching_user)
            .bind(&other_user)
            .execute(&pool)
            .await?;
        sqlx::query("DELETE FROM users WHERE name IN ($1, $2)")
            .bind(&matching_user)
            .bind(&other_user)
            .execute(&pool)
            .await?;
        sqlx::query("DELETE FROM accounts WHERE name = $1")
            .bind(&account)
            .execute(&pool)
            .await?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires DATABASE_URL and PostgreSQL"]
    async fn list_users_inherits_account_qos_unless_the_user_sets_one() -> anyhow::Result<()> {
        let pool = test_pool().await?;
        let pid = std::process::id();
        let user = format!("spur_qosinherit_user_{pid}");
        let account = format!("spur_qosinherit_acct_{pid}");

        sqlx::query("DELETE FROM associations WHERE user_name = $1")
            .bind(&user)
            .execute(&pool)
            .await?;
        sqlx::query("DELETE FROM users WHERE name = $1")
            .bind(&user)
            .execute(&pool)
            .await?;
        sqlx::query("DELETE FROM accounts WHERE name = $1")
            .bind(&account)
            .execute(&pool)
            .await?;

        upsert_account(
            &mut *pool.acquire().await?,
            &account,
            AccountUpdate {
                description: Some("d"),
                organization: Some("o"),
                allowed_qos: Some(Some("acct-qos")),
                ..Default::default()
            },
        )
        .await?;
        add_user(
            &mut *pool.acquire().await?,
            &user,
            &account,
            UserUpdate {
                admin_level: Some("none"),
                is_default: Some(true),
                ..Default::default()
            },
        )
        .await?;

        let inherited = list_users(&pool, Some(&account), Some(&user)).await?;
        assert_eq!(inherited.len(), 1);
        assert_eq!(inherited[0].allowed_qos.as_deref(), Some("acct-qos"));

        add_user(
            &mut *pool.acquire().await?,
            &user,
            &account,
            UserUpdate {
                allowed_qos: Some(Some("user-qos")),
                ..Default::default()
            },
        )
        .await?;
        let own = list_users(&pool, Some(&account), Some(&user)).await?;
        assert_eq!(own[0].allowed_qos.as_deref(), Some("user-qos"));

        add_user(
            &mut *pool.acquire().await?,
            &user,
            &account,
            UserUpdate {
                allowed_qos: Some(None),
                ..Default::default()
            },
        )
        .await?;
        let cleared = list_users(&pool, Some(&account), Some(&user)).await?;
        assert_eq!(cleared[0].allowed_qos.as_deref(), Some("acct-qos"));

        sqlx::query("DELETE FROM associations WHERE user_name = $1")
            .bind(&user)
            .execute(&pool)
            .await?;
        sqlx::query("DELETE FROM users WHERE name = $1")
            .bind(&user)
            .execute(&pool)
            .await?;
        sqlx::query("DELETE FROM accounts WHERE name = $1")
            .bind(&account)
            .execute(&pool)
            .await?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires DATABASE_URL and PostgreSQL"]
    async fn list_users_walks_the_account_tree_and_applies_edits() -> anyhow::Result<()> {
        let pool = test_pool().await?;
        let pid = std::process::id();
        let user = format!("spur_qostree_user_{pid}");
        let parent = format!("spur_qostree_parent_{pid}");
        let child = format!("spur_qostree_child_{pid}");

        let cleanup = || async {
            sqlx::query("DELETE FROM associations WHERE user_name = $1")
                .bind(&user)
                .execute(&pool)
                .await?;
            sqlx::query("DELETE FROM users WHERE name = $1")
                .bind(&user)
                .execute(&pool)
                .await?;
            sqlx::query("DELETE FROM accounts WHERE name = $1 OR name = $2")
                .bind(&parent)
                .bind(&child)
                .execute(&pool)
                .await?;
            anyhow::Ok(())
        };
        cleanup().await?;
        // The startup migration clears defaults naming a missing QOS.
        upsert_qos(&mut *pool.acquire().await?, "normal", QosUpdate::default()).await?;

        upsert_account(
            &mut *pool.acquire().await?,
            &parent,
            AccountUpdate {
                description: Some("d"),
                organization: Some("o"),
                allowed_qos: Some(Some("normal,burst")),
                default_qos: Some(Some("normal")),
                ..Default::default()
            },
        )
        .await?;
        upsert_account(
            &mut *pool.acquire().await?,
            &child,
            AccountUpdate {
                description: Some("d"),
                organization: Some("o"),
                parent: Some(Some(&parent)),
                allowed_qos: Some(Some("+expedite,-burst")),
                ..Default::default()
            },
        )
        .await?;
        add_user(
            &mut *pool.acquire().await?,
            &user,
            &child,
            UserUpdate {
                admin_level: Some("none"),
                is_default: Some(true),
                allowed_qos: Some(Some("+extra")),
                ..Default::default()
            },
        )
        .await?;

        let users = list_users(&pool, Some(&child), Some(&user)).await?;
        assert_eq!(users.len(), 1);
        assert_eq!(
            users[0].allowed_qos.as_deref(),
            Some("normal,expedite,extra")
        );
        assert_eq!(users[0].default_qos.as_deref(), Some("normal"));

        let effects = account_effects(&list_accounts(&pool).await?, &list_qos_names(&pool).await?);
        assert_eq!(effects[&child].qos.display(), "normal,expedite");
        assert_eq!(effects[&child].default_qos.as_deref(), Some("normal"));

        cleanup().await?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires DATABASE_URL and PostgreSQL"]
    async fn deleting_a_qos_strips_it_from_lists_and_defaults() -> anyhow::Result<()> {
        let pool = test_pool().await?;
        let pid = std::process::id();
        let user = format!("spur_qosstrip_user_{pid}");
        let account = format!("spur_qosstrip_acct_{pid}");
        let doomed = format!("spur_qosstrip_qos_{pid}");
        let cleanup = || async {
            sqlx::query("DELETE FROM associations WHERE user_name = $1")
                .bind(&user)
                .execute(&pool)
                .await?;
            sqlx::query("DELETE FROM users WHERE name = $1")
                .bind(&user)
                .execute(&pool)
                .await?;
            sqlx::query("DELETE FROM accounts WHERE name = $1")
                .bind(&account)
                .execute(&pool)
                .await?;
            sqlx::query("DELETE FROM qos WHERE name = $1")
                .bind(&doomed)
                .execute(&pool)
                .await?;
            anyhow::Ok(())
        };
        cleanup().await?;

        let mut conn = pool.acquire().await?;
        upsert_qos(&mut conn, &doomed, QosUpdate::default()).await?;
        upsert_account(
            &mut conn,
            &account,
            AccountUpdate {
                description: Some("d"),
                organization: Some("o"),
                allowed_qos: Some(Some(&format!("normal,{doomed}"))),
                default_qos: Some(Some(&doomed)),
                ..Default::default()
            },
        )
        .await?;
        add_user(
            &mut conn,
            &user,
            &account,
            UserUpdate {
                admin_level: Some("none"),
                is_default: Some(true),
                allowed_qos: Some(Some(&doomed)),
                default_qos: Some(Some(&doomed)),
                ..Default::default()
            },
        )
        .await?;

        delete_qos(&mut conn, &doomed).await?;
        let emptied = strip_qos_references(&mut conn, &doomed).await?;
        assert_eq!(
            emptied,
            vec![EmptiedList {
                account: account.clone(),
                user: Some(user.clone()),
            }],
            "only the user's qos= list held nothing but the deleted QOS"
        );

        let accounts = list_accounts(&pool).await?;
        let record = accounts
            .iter()
            .find(|a| a.name == account)
            .ok_or_else(|| anyhow::anyhow!("account missing"))?;
        assert_eq!(record.allowed_qos.as_deref(), Some("normal"));
        assert_eq!(record.default_qos, None);
        let cells = association_qos_cells(&mut conn, &account, Some(&user)).await?;
        assert_eq!(cells, vec![(user.clone(), None, None)]);

        drop(conn);
        cleanup().await?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires DATABASE_URL and PostgreSQL"]
    async fn the_qos_grants_lock_is_held_until_the_transaction_ends() -> anyhow::Result<()> {
        let pool = test_pool().await?;
        let try_lock = || async {
            let mut other = pool.begin().await?;
            let taken: bool = sqlx::query_scalar("SELECT pg_try_advisory_xact_lock($1, $2)")
                .bind(SCHEMA_LOCK_CLASS)
                .bind(QOS_GRANTS_LOCK_OBJ)
                .fetch_one(&mut *other)
                .await?;
            other.rollback().await?;
            anyhow::Ok(taken)
        };

        let mut editor = pool.begin().await?;
        lock_qos_grants(&mut editor).await?;
        assert!(!try_lock().await?, "a second writer must wait");
        editor.rollback().await?;
        assert!(try_lock().await?, "the lock ends with the transaction");
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires DATABASE_URL and PostgreSQL"]
    async fn add_user_never_creates_a_duplicate_association_row() -> anyhow::Result<()> {
        // Repeated add_user calls (what `sacctmgr modify user` now does)
        // must converge on one row, not accumulate duplicates.
        let pool = test_pool().await?;
        let pid = std::process::id();
        let user = format!("spur_nodupe_user_{pid}");
        let account = format!("spur_nodupe_acct_{pid}");

        sqlx::query("DELETE FROM associations WHERE user_name = $1")
            .bind(&user)
            .execute(&pool)
            .await?;
        sqlx::query("DELETE FROM users WHERE name = $1")
            .bind(&user)
            .execute(&pool)
            .await?;
        sqlx::query("DELETE FROM accounts WHERE name = $1")
            .bind(&account)
            .execute(&pool)
            .await?;

        upsert_account(
            &mut *pool.acquire().await?,
            &account,
            AccountUpdate {
                description: Some("d"),
                organization: Some("o"),
                ..Default::default()
            },
        )
        .await?;

        let base = || UserUpdate {
            admin_level: Some("none"),
            is_default: Some(true),
            max_running_jobs: Some(Some(1)),
            ..Default::default()
        };
        add_user(&mut *pool.acquire().await?, &user, &account, base()).await?;
        add_user(&mut *pool.acquire().await?, &user, &account, base()).await?;
        add_user(
            &mut *pool.acquire().await?,
            &user,
            &account,
            UserUpdate {
                default_qos: Some(Some("highprio-does-not-need-to-exist")),
                ..base()
            },
        )
        .await?;

        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM associations WHERE user_name = $1 AND account = $2",
        )
        .bind(&user)
        .bind(&account)
        .fetch_one(&pool)
        .await?;
        assert_eq!(
            count, 1,
            "repeated add_user must update in place, not accumulate rows"
        );

        sqlx::query("DELETE FROM associations WHERE user_name = $1")
            .bind(&user)
            .execute(&pool)
            .await?;
        sqlx::query("DELETE FROM users WHERE name = $1")
            .bind(&user)
            .execute(&pool)
            .await?;
        sqlx::query("DELETE FROM accounts WHERE name = $1")
            .bind(&account)
            .execute(&pool)
            .await?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires DATABASE_URL and PostgreSQL"]
    async fn remove_user_deletes_one_or_all_account_associations() -> anyhow::Result<()> {
        let pool = test_pool().await?;
        let pid = std::process::id();
        let user = format!("spur_remove_user_{pid}");
        let account_one = format!("spur_remove_acct_one_{pid}");
        let account_two = format!("spur_remove_acct_two_{pid}");

        sqlx::query("DELETE FROM associations WHERE user_name = $1")
            .bind(&user)
            .execute(&pool)
            .await?;
        sqlx::query("DELETE FROM users WHERE name = $1")
            .bind(&user)
            .execute(&pool)
            .await?;
        sqlx::query("DELETE FROM accounts WHERE name IN ($1, $2)")
            .bind(&account_one)
            .bind(&account_two)
            .execute(&pool)
            .await?;

        let acct_update = || AccountUpdate {
            description: Some("d"),
            organization: Some("o"),
            fairshare: Some(1),
            ..Default::default()
        };
        upsert_account(&mut *pool.acquire().await?, &account_one, acct_update()).await?;
        upsert_account(&mut *pool.acquire().await?, &account_two, acct_update()).await?;
        add_user(
            &mut *pool.acquire().await?,
            &user,
            &account_one,
            UserUpdate {
                admin_level: Some("none"),
                is_default: Some(true),
                max_running_jobs: Some(Some(1)),
                ..Default::default()
            },
        )
        .await?;
        add_user(
            &mut *pool.acquire().await?,
            &user,
            &account_two,
            UserUpdate {
                admin_level: Some("none"),
                is_default: Some(false),
                max_running_jobs: Some(Some(1)),
                ..Default::default()
            },
        )
        .await?;

        let deleted = remove_user(&mut *pool.acquire().await?, &user, &account_one).await?;
        assert_eq!(deleted, 2);
        let remaining = list_users(&pool, None, None).await?;
        assert!(!remaining
            .iter()
            .any(|record| record.name == user && record.account == account_one));
        assert!(remaining
            .iter()
            .any(|record| record.name == user && record.account == account_two));

        let deleted = remove_user(&mut *pool.acquire().await?, &user, "").await?;
        assert_eq!(deleted, 2);
        let remaining = list_users(&pool, None, None).await?;
        assert!(!remaining.iter().any(|record| record.name == user));
        let association_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM associations WHERE user_name = $1")
                .bind(&user)
                .fetch_one(&pool)
                .await?;
        assert_eq!(association_count, 0);

        let deleted = remove_user(&mut *pool.acquire().await?, &user, "").await?;
        assert_eq!(deleted, 0);

        sqlx::query("DELETE FROM accounts WHERE name IN ($1, $2)")
            .bind(&account_one)
            .bind(&account_two)
            .execute(&pool)
            .await?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires DATABASE_URL and PostgreSQL"]
    async fn list_users_reads_default_qos_from_a_legacy_empty_partition_row() -> anyhow::Result<()>
    {
        // The join must match partition_name = '' as well as NULL, same as
        // add_user's UPDATE, or this row's default_qos would be invisible.
        let pool = test_pool().await?;
        let pid = std::process::id();
        let user = format!("spur_emptypart_user_{pid}");
        let account = format!("spur_emptypart_acct_{pid}");

        sqlx::query("DELETE FROM associations WHERE user_name = $1")
            .bind(&user)
            .execute(&pool)
            .await?;
        sqlx::query("DELETE FROM users WHERE name = $1")
            .bind(&user)
            .execute(&pool)
            .await?;
        sqlx::query("DELETE FROM accounts WHERE name = $1")
            .bind(&account)
            .execute(&pool)
            .await?;

        upsert_account(
            &mut *pool.acquire().await?,
            &account,
            AccountUpdate {
                description: Some("d"),
                organization: Some("o"),
                ..Default::default()
            },
        )
        .await?;
        sqlx::query("INSERT INTO users (name, account, admin_level) VALUES ($1, $2, 'none')")
            .bind(&user)
            .bind(&account)
            .execute(&pool)
            .await?;
        sqlx::query(
            "INSERT INTO associations (user_name, account, partition_name, default_qos) \
             VALUES ($1, $2, '', 'highprio')",
        )
        .bind(&user)
        .bind(&account)
        .execute(&pool)
        .await?;

        let got = list_users(&pool, Some(&account), None)
            .await?
            .into_iter()
            .find(|u| u.name == user)
            .expect("user present");
        assert_eq!(got.default_qos.as_deref(), Some("highprio"));

        sqlx::query("DELETE FROM associations WHERE user_name = $1")
            .bind(&user)
            .execute(&pool)
            .await?;
        sqlx::query("DELETE FROM users WHERE name = $1")
            .bind(&user)
            .execute(&pool)
            .await?;
        sqlx::query("DELETE FROM accounts WHERE name = $1")
            .bind(&account)
            .execute(&pool)
            .await?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires DATABASE_URL and PostgreSQL"]
    async fn list_associations_reads_limit_columns() -> anyhow::Result<()> {
        let pool = test_pool().await?;
        let pid = std::process::id();
        let user = format!("spur_assoclim_user_{pid}");
        let account = format!("spur_assoclim_acct_{pid}");

        sqlx::query("DELETE FROM associations WHERE user_name = $1")
            .bind(&user)
            .execute(&pool)
            .await?;
        sqlx::query("DELETE FROM accounts WHERE name = $1")
            .bind(&account)
            .execute(&pool)
            .await?;

        upsert_account(
            &mut *pool.acquire().await?,
            &account,
            AccountUpdate {
                description: Some("d"),
                organization: Some("o"),
                ..Default::default()
            },
        )
        .await?;
        sqlx::query(
            "INSERT INTO associations \
             (user_name, account, max_running_jobs, max_submit_jobs, max_tres_per_job, grp_tres, max_wall_min) \
             VALUES ($1, $2, 3, 5, 'cpu=2', 'cpu=16', 60)",
        )
        .bind(&user)
        .bind(&account)
        .execute(&pool)
        .await?;

        let got = list_associations(&pool)
            .await?
            .into_iter()
            .find(|a| a.user_name == user && a.account == account)
            .expect("association present");
        assert_eq!(got.max_running_jobs, Some(3));
        assert_eq!(got.max_submit_jobs, Some(5));
        assert_eq!(got.max_tres_per_job.as_deref(), Some("cpu=2"));
        assert_eq!(got.grp_tres.as_deref(), Some("cpu=16"));
        assert_eq!(got.max_wall_min, Some(60));

        sqlx::query("DELETE FROM associations WHERE user_name = $1")
            .bind(&user)
            .execute(&pool)
            .await?;
        sqlx::query("DELETE FROM accounts WHERE name = $1")
            .bind(&account)
            .execute(&pool)
            .await?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires DATABASE_URL and PostgreSQL"]
    async fn account_grp_tres_preserves_on_omit_and_clears_on_explicit() -> anyhow::Result<()> {
        let pool = test_pool().await?;
        let account = format!("spur_acct_grptres_{}", std::process::id());
        sqlx::query("DELETE FROM accounts WHERE name = $1")
            .bind(&account)
            .execute(&pool)
            .await?;

        upsert_account(
            &mut *pool.acquire().await?,
            &account,
            AccountUpdate {
                description: Some("d"),
                organization: Some("o"),
                grp_tres: Some(Some("cpu=16,mem=32768,gres/gpu=8")),
                ..Default::default()
            },
        )
        .await?;
        let got = list_accounts(&pool)
            .await?
            .into_iter()
            .find(|a| a.name == account)
            .expect("account present");
        assert_eq!(got.grp_tres.as_deref(), Some("cpu=16,mem=32768,gres/gpu=8"));

        // An unrestated grp_tres must be preserved while the restated field is
        // still applied.
        upsert_account(
            &mut *pool.acquire().await?,
            &account,
            AccountUpdate {
                fairshare: Some(5),
                ..Default::default()
            },
        )
        .await?;
        let got = list_accounts(&pool)
            .await?
            .into_iter()
            .find(|a| a.name == account)
            .expect("account present");
        assert_eq!(got.grp_tres.as_deref(), Some("cpu=16,mem=32768,gres/gpu=8"));
        assert_eq!(got.fairshare_weight, 5);

        // An explicit empty grp_tres (inner None) clears it.
        upsert_account(
            &mut *pool.acquire().await?,
            &account,
            AccountUpdate {
                grp_tres: Some(None),
                ..Default::default()
            },
        )
        .await?;
        let got = list_accounts(&pool)
            .await?
            .into_iter()
            .find(|a| a.name == account)
            .expect("account present");
        assert_eq!(got.grp_tres, None);

        sqlx::query("DELETE FROM accounts WHERE name = $1")
            .bind(&account)
            .execute(&pool)
            .await?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires DATABASE_URL and PostgreSQL"]
    async fn time_limit_secs_round_trips_through_db() -> anyhow::Result<()> {
        let pool = test_pool().await?;
        let timed = test_job_id(90);
        let unlimited = test_job_id(91);
        delete_jobs(&pool, &[timed, unlimited]).await?;
        let now = Utc::now();

        let mut conn = pool.acquire().await?;
        record_job_start(
            &mut conn,
            &JobStartRecord {
                job_id: timed,
                name: "timed".to_string(),
                user: "karma-test".to_string(),
                account: String::new(),
                partition: String::new(),
                qos: String::new(),
                num_nodes: 1,
                num_tasks: 1,
                cpus_per_task: 1,
                memory_mb: 0,
                submit_time: now,
                start_time: now,
                reservation: None,
                idle_fill: false,
                nodelist: String::new(),
                total_gpus: 4,
                time_limit_secs: Some(1800),
                alloc_cpus: None,
            },
        )
        .await?;
        drop(conn);

        let mut conn = pool.acquire().await?;
        record_job_start(
            &mut conn,
            &JobStartRecord {
                job_id: unlimited,
                name: "unlimited".to_string(),
                user: "karma-test".to_string(),
                account: String::new(),
                partition: String::new(),
                qos: String::new(),
                num_nodes: 1,
                num_tasks: 1,
                cpus_per_task: 1,
                memory_mb: 0,
                submit_time: now,
                start_time: now,
                reservation: None,
                idle_fill: false,
                nodelist: String::new(),
                total_gpus: 0,
                time_limit_secs: None,
                alloc_cpus: None,
            },
        )
        .await?;
        drop(conn);

        let records = get_job_history(
            &pool,
            &JobHistoryQuery {
                user: Some("karma-test"),
                ..Default::default()
            },
        )
        .await?;
        let rec_timed = records.iter().find(|r| r.job_id == timed).unwrap();
        let rec_unlimited = records.iter().find(|r| r.job_id == unlimited).unwrap();

        assert_eq!(rec_timed.time_limit_secs, Some(1800));
        assert_eq!(rec_timed.total_gpus, 4);
        assert_eq!(rec_unlimited.time_limit_secs, None);
        assert_eq!(rec_unlimited.total_gpus, 0);

        delete_jobs(&pool, &[timed, unlimited]).await?;
        Ok(())
    }
}

#[cfg(test)]
mod txn_tests {
    use super::*;
    use crate::accounting::txn::{TxnAction, TxnEntity, TxnOutcome, TxnRecord, TxnSource};
    use chrono::Duration;

    #[test]
    fn effective_query_limit_defaults_and_caps() {
        assert_eq!(effective_query_limit(0), i64::from(DEFAULT_QUERY_LIMIT));
        assert_eq!(effective_query_limit(50), 50);
        assert_eq!(
            effective_query_limit(MAX_QUERY_LIMIT),
            i64::from(MAX_QUERY_LIMIT)
        );
        assert_eq!(effective_query_limit(1_000_000), i64::from(MAX_QUERY_LIMIT));
        assert_eq!(effective_query_limit(u32::MAX), i64::from(MAX_QUERY_LIMIT));
        assert_eq!(effective_query_limit(u32::MAX), 10_000);
    }

    async fn test_pool() -> anyhow::Result<PgPool> {
        let url = std::env::var("DATABASE_URL")?;
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(5)
            .connect(&url)
            .await?;
        migrate(&pool).await?;
        Ok(pool)
    }

    fn sample(
        entity: &str,
        action: TxnAction,
        outcome: TxnOutcome,
        ts: DateTime<Utc>,
    ) -> TxnRecord {
        TxnRecord {
            ts,
            actor: format!("actor_{}", std::process::id()),
            actor_uid: Some(1000),
            verified: true,
            peer_addr: "10.11.99.42:51234".to_string(),
            source: TxnSource::Api,
            action,
            entity_type: TxnEntity::Reservation,
            entity_name: entity.to_string(),
            outcome,
            details: r#"{"k":"v"}"#.to_string(),
        }
    }

    #[tokio::test]
    #[ignore = "requires DATABASE_URL and PostgreSQL"]
    async fn record_and_query_transactions() -> anyhow::Result<()> {
        let pool = test_pool().await?;
        let entity = format!("resv_txn_{}", std::process::id());
        let actor = format!("actor_{}", std::process::id());

        sqlx::query("DELETE FROM txn WHERE entity_name = $1")
            .bind(&entity)
            .execute(&pool)
            .await?;

        let now = Utc::now();
        let mut conn = pool.acquire().await?;
        record_txn(
            &mut conn,
            &sample(
                &entity,
                TxnAction::Create,
                TxnOutcome::Success,
                now - Duration::minutes(2),
            ),
        )
        .await?;
        record_txn(
            &mut conn,
            &sample(
                &entity,
                TxnAction::Delete,
                TxnOutcome::Denied,
                now - Duration::minutes(1),
            ),
        )
        .await?;

        // Filter by entity_name; expect newest-first ordering.
        let rows = get_transactions(
            &pool,
            &TxnFilter {
                entity_name: Some(&entity),
                ..Default::default()
            },
        )
        .await?;
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].action, "delete");
        assert_eq!(rows[0].outcome, "denied");
        assert_eq!(rows[1].action, "create");
        assert_eq!(rows[0].actor, actor);
        assert_eq!(rows[0].actor_uid, Some(1000));
        assert!(rows[0].verified);
        assert_eq!(rows[0].peer_addr, "10.11.99.42:51234");

        let denied = get_transactions(
            &pool,
            &TxnFilter {
                entity_name: Some(&entity),
                outcome: Some("denied"),
                ..Default::default()
            },
        )
        .await?;
        assert_eq!(denied.len(), 1);
        assert_eq!(denied[0].action, "delete");

        // A bare host matches whichever ephemeral port the caller used.
        let by_host = get_transactions(
            &pool,
            &TxnFilter {
                entity_name: Some(&entity),
                peer_addr: Some("10.11.99.42"),
                ..Default::default()
            },
        )
        .await?;
        assert_eq!(by_host.len(), 2);

        // But a shorter host must not match a longer one that shares its prefix.
        let near_miss = get_transactions(
            &pool,
            &TxnFilter {
                entity_name: Some(&entity),
                peer_addr: Some("10.11.99.4"),
                ..Default::default()
            },
        )
        .await?;
        assert!(
            near_miss.is_empty(),
            "10.11.99.4 must not match 10.11.99.42"
        );

        // An exact host:port still works, for narrowing to one connection.
        let exact = get_transactions(
            &pool,
            &TxnFilter {
                entity_name: Some(&entity),
                peer_addr: Some("10.11.99.42:51234"),
                ..Default::default()
            },
        )
        .await?;
        assert_eq!(exact.len(), 2);

        // IPv6 is stored bracketed by `SocketAddr`, so a bare address must
        // still find it.
        let v6_entity = format!("{entity}_v6");
        let mut v6 = sample(&v6_entity, TxnAction::Create, TxnOutcome::Success, now);
        v6.peer_addr = "[2001:db8::1]:6817".to_string();
        record_txn(&mut conn, &v6).await?;
        let by_v6_host = get_transactions(
            &pool,
            &TxnFilter {
                entity_name: Some(&v6_entity),
                peer_addr: Some("2001:db8::1"),
                ..Default::default()
            },
        )
        .await?;
        assert_eq!(
            by_v6_host.len(),
            1,
            "a bare IPv6 host must match [addr]:port"
        );
        sqlx::query("DELETE FROM txn WHERE entity_name = $1")
            .bind(&v6_entity)
            .execute(&pool)
            .await?;

        sqlx::query("DELETE FROM txn WHERE entity_name = $1")
            .bind(&entity)
            .execute(&pool)
            .await?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires DATABASE_URL and PostgreSQL"]
    async fn purge_removes_old_rows() -> anyhow::Result<()> {
        let pool = test_pool().await?;
        let entity = format!("resv_purge_{}", std::process::id());

        sqlx::query("DELETE FROM txn WHERE entity_name = $1")
            .bind(&entity)
            .execute(&pool)
            .await?;

        let now = Utc::now();
        let mut conn = pool.acquire().await?;
        record_txn(
            &mut conn,
            &sample(
                &entity,
                TxnAction::Create,
                TxnOutcome::Success,
                now - Duration::days(10),
            ),
        )
        .await?;
        record_txn(
            &mut conn,
            &sample(&entity, TxnAction::Update, TxnOutcome::Success, now),
        )
        .await?;

        let removed = purge_txn(&pool, now - Duration::days(1)).await?;
        assert!(removed >= 1);

        let rows = get_transactions(
            &pool,
            &TxnFilter {
                entity_name: Some(&entity),
                ..Default::default()
            },
        )
        .await?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].action, "update");

        sqlx::query("DELETE FROM txn WHERE entity_name = $1")
            .bind(&entity)
            .execute(&pool)
            .await?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires DATABASE_URL and PostgreSQL"]
    async fn account_round_trips_default_qos() -> anyhow::Result<()> {
        let pool = test_pool().await?;
        let pid = std::process::id();
        let account = format!("spur_acctqos_{pid}");

        sqlx::query("DELETE FROM accounts WHERE name = $1")
            .bind(&account)
            .execute(&pool)
            .await?;
        // The startup migration clears defaults naming a missing QOS.
        upsert_qos(
            &mut *pool.acquire().await?,
            "highprio",
            QosUpdate::default(),
        )
        .await?;

        upsert_account(
            &mut *pool.acquire().await?,
            &account,
            AccountUpdate {
                description: Some("d"),
                default_qos: Some(Some("highprio")),
                allowed_qos: Some(Some("highprio,normal")),
                ..Default::default()
            },
        )
        .await?;

        let got = list_accounts(&pool)
            .await?
            .into_iter()
            .find(|a| a.name == account)
            .expect("account present");
        assert_eq!(got.default_qos.as_deref(), Some("highprio"));
        assert_eq!(got.allowed_qos.as_deref(), Some("highprio,normal"));

        // Unrestated QOS fields must be preserved when other fields change.
        upsert_account(
            &mut *pool.acquire().await?,
            &account,
            AccountUpdate {
                description: Some("updated"),
                ..Default::default()
            },
        )
        .await?;
        let got = list_accounts(&pool)
            .await?
            .into_iter()
            .find(|a| a.name == account)
            .expect("account present");
        assert_eq!(got.default_qos.as_deref(), Some("highprio"));
        assert_eq!(got.description, "updated");

        // Explicitly clearing default_qos sets it to NULL.
        upsert_account(
            &mut *pool.acquire().await?,
            &account,
            AccountUpdate {
                default_qos: Some(None),
                ..Default::default()
            },
        )
        .await?;
        let got = list_accounts(&pool)
            .await?
            .into_iter()
            .find(|a| a.name == account)
            .expect("account present");
        assert_eq!(got.default_qos, None);
        assert_eq!(got.allowed_qos.as_deref(), Some("highprio,normal"));

        sqlx::query("DELETE FROM accounts WHERE name = $1")
            .bind(&account)
            .execute(&pool)
            .await?;
        Ok(())
    }
}
