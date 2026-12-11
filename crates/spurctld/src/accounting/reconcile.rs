// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use sqlx::PgPool;
use tracing::{error, info, warn};

use spur_core::job::{Job, JobId, JobState};

use crate::cluster::{ClusterManager, JobFilter};
use crate::raft::RaftHandle;

use super::db::{self, AccountingRowState};

/// How often the reconcile pass runs. Terminal-job eviction floors its
/// effective retention above this so a job's DB row can always be repaired first.
pub const RECONCILE_INTERVAL_SECS: u64 = 120;

/// Periodically re-issue accounting writes for jobs whose accounting DB
/// record is missing or stale relative to the in-memory job store. Closes
/// the gap left by a `notify_job_start`/`notify_job_end` write that
/// exhausted its retries (see `notifier.rs`).
pub fn spawn_loop(
    pool: PgPool,
    cluster: Arc<ClusterManager>,
    raft: Arc<RaftHandle>,
    interval: Duration,
) {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(interval);
        loop {
            ticker.tick().await;
            // Consensus-backed check, not the cheap cached `is_leader()`:
            // reconciliation writes bypass Raft entirely (they go straight to
            // Postgres), so a partitioned former leader with a stale local
            // view must not keep resyncing accounting state against a job
            // store the rest of the cluster has moved on from. Residual risk:
            // this only guards the start of a pass — leadership can still
            // change during the writes `run_once` issues below.
            if !raft.ensure_leader().await {
                continue;
            }
            run_once(&pool, &cluster).await;
        }
    });
}

/// Periodically delete `txn` audit rows older than `retention_days`. Like
/// reconcile, this write bypasses Raft (straight to Postgres), so it uses the
/// consensus-backed leader check rather than the cached `is_leader()`.
pub fn spawn_txn_purge_loop(
    pool: PgPool,
    raft: Arc<RaftHandle>,
    retention_days: u32,
    interval: Duration,
) {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(interval);
        loop {
            ticker.tick().await;
            if !raft.ensure_leader().await {
                continue;
            }
            let cutoff = Utc::now() - chrono::Duration::days(retention_days as i64);
            match db::purge_txn(&pool, cutoff).await {
                Ok(n) if n > 0 => info!(removed = n, "purged expired txn audit rows"),
                Ok(_) => {}
                Err(e) => warn!(error = %e, "txn audit purge failed"),
            }
        }
    });
}

/// Include finished requesters with preemption usage even when they never
/// started, so their final counters reach history before controller eviction.
async fn run_once(pool: &PgPool, cluster: &ClusterManager) {
    let candidates: Vec<Job> = cluster
        .get_jobs(&JobFilter::default())
        .into_iter()
        .filter(|j| {
            j.start_time.is_some()
                || (j.state.is_finalized() && j.preemption_usage != Default::default())
        })
        .collect();
    if candidates.is_empty() {
        return;
    }

    let expected: Vec<(JobId, String)> = candidates
        .iter()
        .map(|j| (j.job_id, accounting_state(j).display().to_owned()))
        .collect();

    let job_ids: Vec<JobId> = candidates.iter().map(|j| j.job_id).collect();
    let (mut accounting_states, unknown): (HashMap<JobId, AccountingRowState>, HashSet<JobId>) =
        match db::job_accounting_states(pool, &job_ids).await {
            Ok(rows) => (rows, HashSet::new()),
            Err(e) => {
                // A failed read is not evidence the rows are absent. Treating
                // it as "missing" would make resync_job call write_start,
                // which unconditionally resets a possibly-correct terminal
                // record to RUNNING — so every candidate is excluded from
                // resync this pass and picked up again on the next one.
                warn!(error = %e, "reconciliation: failed to query accounting state, skipping this cycle");
                (
                    HashMap::new(),
                    candidates.iter().map(|j| j.job_id).collect(),
                )
            }
        };

    // A requester cancelled before launch has no start metadata to backfill.
    for job in candidates.iter().filter(|j| j.start_time.is_none()) {
        if let Some(row) = accounting_states.get_mut(&job.job_id) {
            row.needs_start_backfill = false;
        }
    }

    let mut stale: Vec<JobId> = jobs_needing_resync(&expected, &accounting_states, &unknown);

    // Also flag in-flight jobs whose DB row has total_gpus=0 but the
    // in-memory spec has GPUs — covers the upgrade window where the row
    // predates the total_gpus column.
    for job in &candidates {
        if stale.contains(&job.job_id) || unknown.contains(&job.job_id) {
            continue;
        }
        if let Some(row) = accounting_states.get(&job.job_id) {
            let expected_gpus =
                spur_core::job::effective_gpus(&job.spec, job.spec.num_nodes) as u32;
            if (expected_gpus > 0 && row.total_gpus == 0)
                || (job.state.is_finalized() && row.preemption_usage != job.preemption_usage)
            {
                stale.push(job.job_id);
            }
        }
    }

    if stale.is_empty() {
        return;
    }
    info!(
        count = stale.len(),
        "reconciliation: resyncing jobs with missing or stale accounting records"
    );

    for job in candidates.iter().filter(|j| stale.contains(&j.job_id)) {
        let row = accounting_states.get(&job.job_id);
        let row_missing = row.is_none();
        let expected_gpus = spur_core::job::effective_gpus(&job.spec, job.spec.num_nodes) as u32;
        let needs_start_backfill = row
            .map(|r| r.needs_start_backfill || (expected_gpus > 0 && r.total_gpus == 0))
            .unwrap_or(false);
        resync_job(pool, job, row_missing, needs_start_backfill).await;
    }
}

/// What accounting should show for a job's current state. Accounting only
/// ever models `RUNNING` or a finalized state (`record_job_start` always
/// writes `RUNNING`; only `record_job_end` writes a finalized state), so
/// in-memory states it has no representation for — `SUSPENDED`, `COMPLETING`
/// — must map to `RUNNING` for comparison. Otherwise a suspended or
/// completing job would be flagged stale on every single pass for as long as
/// it stays in that state. Uses `is_finalized()`, not `is_terminal()`, so a
/// durably `Preempted` job (which `is_terminal()` excludes but which can get
/// stranded there on a partial-proposal failure) is compared against its own
/// state rather than against `RUNNING`. Finalized jobs use the end-of-run
/// state, as the live end write does; `end_of_run_state` ignores the state it
/// is given, so it must only see finalized jobs.
fn accounting_state(job: &Job) -> JobState {
    if job.state.is_finalized() {
        job.end_of_run_state(job.state)
    } else {
        JobState::Running
    }
}

/// Diff in-memory job state against known accounting state. Pure so it can
/// be unit tested without a database. `unknown` holds jobs whose accounting
/// read failed this pass — distinct from a confirmed-absent row, so they're
/// skipped rather than treated as missing.
fn jobs_needing_resync(
    expected: &[(JobId, String)],
    accounting: &HashMap<JobId, AccountingRowState>,
    unknown: &HashSet<JobId>,
) -> Vec<JobId> {
    expected
        .iter()
        .filter(|(id, _)| !unknown.contains(id))
        .filter(|(id, state)| match accounting.get(id) {
            None => true,
            Some(row) => row.needs_start_backfill || &row.state != state,
        })
        .map(|(id, _)| *id)
        .collect()
}

/// Resync one job's accounting record. `write_start` and `write_end` (when
/// both are needed) run inside a single transaction so a failure partway
/// through — including `write_start` itself failing — rolls back cleanly
/// instead of leaving the row in an intermediate state: `record_job_start`
/// unconditionally sets `state='RUNNING'` with a wiped end time and exit
/// code, and previously that reset was committed on its own statement, with
/// `write_end` relied on to fix it back up immediately after. Any failure
/// between the two — or a concurrent reader landing in the gap — could
/// observe or permanently persist a correct finalized record clobbered back
/// to `RUNNING`. The whole attempt is bounded by `ATTEMPT_TIMEOUT` so a
/// wedged connection can't stall the reconciliation loop; a timed-out job is
/// simply retried on the next pass.
async fn resync_job(pool: &PgPool, job: &Job, row_missing: bool, needs_start_backfill: bool) {
    // record_job_start unconditionally sets state='RUNNING', so only call it
    // when the row doesn't exist yet, is missing start metadata a proper
    // record_job_start would have populated (see AccountingRowState), or the
    // job hasn't reached a finalized state — otherwise it would clobber a
    // correct finalized state. The finalized case is corrected in the same
    // transaction by write_end below.
    let needs_start = job.start_time.is_some()
        && (row_missing || needs_start_backfill || !job.state.is_finalized());
    let is_finalized = job.state.is_finalized();

    let attempt = async {
        let mut tx = pool.begin().await?;
        if needs_start {
            write_start(&mut tx, job).await?;
        }
        if is_finalized {
            write_end(&mut tx, job).await?;
        }
        tx.commit().await?;
        anyhow::Ok(())
    };

    match tokio::time::timeout(super::notifier::ATTEMPT_TIMEOUT, attempt).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            error!(job_id = job.job_id, error = %e, "reconciliation: failed to resync job accounting record");
        }
        Err(_) => {
            error!(
                job_id = job.job_id,
                "reconciliation: resync timed out, will retry next cycle"
            );
        }
    }
}

async fn write_start(connection: &mut sqlx::PgConnection, job: &Job) -> anyhow::Result<()> {
    let spec = &job.spec;
    let memory_mb = job
        .allocated_resources
        .as_ref()
        .map(|r| r.memory_mb)
        .unwrap_or(0);
    let start_time = job.start_time.unwrap_or(job.submit_time);
    db::record_job_start(
        connection,
        &db::JobStartRecord {
            job_id: job.job_id,
            name: spec.name.clone(),
            user: spec.user.clone(),
            account: spec.account.clone().unwrap_or_default(),
            partition: spec.partition.clone().unwrap_or_default(),
            qos: spec.qos.clone().unwrap_or_default(),
            num_nodes: spec.num_nodes,
            num_tasks: spec.num_tasks,
            cpus_per_task: spec.cpus_per_task,
            // spec.num_nodes is already normalised to effective_num_nodes() at
            // submit time (cluster.rs:821), so it equals the allocated count.
            total_gpus: spur_core::job::effective_gpus(spec, spec.num_nodes) as u32,
            memory_mb,
            submit_time: job.submit_time,
            start_time,
            reservation: spec.reservation.clone(),
            nodelist: spur_core::hostlist::compress(&job.allocated_nodes),
            idle_fill: job.idle_fill,
            // Seconds granularity preserves sub-minute limits like --time=0:00:30.
            time_limit_secs: spec.time_limit.map(|d| d.num_seconds()),
            alloc_cpus: db::allocated_cpus(&job.per_node_alloc),
        },
    )
    .await
}

async fn write_end(connection: &mut sqlx::PgConnection, job: &Job) -> anyhow::Result<()> {
    let state = accounting_state(job);
    let (reason, reason_detail) = job.end_reason(state);
    let ended_by = job.ended_by(reason);
    db::record_job_end(
        connection,
        &db::JobEndRecord {
            preemption_usage: Some(job.preemption_usage.clone()),
            job_id: job.job_id,
            state: state.display().to_owned(),
            exit_code: job.exit_code.unwrap_or(0),
            end_time: job.end_time.unwrap_or_else(Utc::now),
            exit_signal: job.exit_signal,
            derived_exit_code: job.derived_exit_code,
            preempted_by: job.preempted_by,
            preempt_mode: job.preempt_mode.clone().unwrap_or_default(),
            preempt_qos: job.preempt_qos.clone().unwrap_or_default(),
            reason: Some(reason),
            reason_detail: reason_detail.unwrap_or_default(),
            ended_by: ended_by.map(|c| c.user.clone()).unwrap_or_default(),
            ended_by_uid: ended_by.and_then(|c| c.uid),
            nodelist: spur_core::hostlist::compress(&job.allocated_nodes),
            submission: Some(db::JobSubmission::for_job(job)),
        },
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use spur_core::job::JobSpec;
    use sqlx::Row;

    fn synced_row(state: &str) -> AccountingRowState {
        AccountingRowState {
            preemption_usage: Default::default(),
            state: state.to_string(),
            needs_start_backfill: false,
            total_gpus: 0,
        }
    }

    fn no_unknown() -> HashSet<JobId> {
        HashSet::new()
    }

    #[test]
    fn jobs_needing_resync_flags_missing_job() {
        let expected = vec![(1, "RUNNING".to_string())];
        let accounting = HashMap::new();

        let stale = jobs_needing_resync(&expected, &accounting, &no_unknown());

        assert_eq!(stale, vec![1]);
    }

    #[test]
    fn jobs_needing_resync_flags_stale_state() {
        let expected = vec![(1, "COMPLETED".to_string())];
        let mut accounting = HashMap::new();
        accounting.insert(1, synced_row("RUNNING"));

        let stale = jobs_needing_resync(&expected, &accounting, &no_unknown());

        assert_eq!(stale, vec![1]);
    }

    #[test]
    fn jobs_needing_resync_ignores_job_in_sync() {
        let expected = vec![(1, "RUNNING".to_string())];
        let mut accounting = HashMap::new();
        accounting.insert(1, synced_row("RUNNING"));

        let stale = jobs_needing_resync(&expected, &accounting, &no_unknown());

        assert!(stale.is_empty());
    }

    #[test]
    fn jobs_needing_resync_handles_mixed_batch() {
        let expected = vec![
            (1, "RUNNING".to_string()),
            (2, "COMPLETED".to_string()),
            (3, "FAILED".to_string()),
        ];
        let mut accounting = HashMap::new();
        accounting.insert(1, synced_row("RUNNING")); // in sync
        accounting.insert(2, synced_row("RUNNING")); // stale
                                                     // job 3 missing entirely

        let mut stale = jobs_needing_resync(&expected, &accounting, &no_unknown());
        stale.sort();

        assert_eq!(stale, vec![2, 3]);
    }

    // A row whose state matches but is missing start metadata (record_job_end
    // created it from scratch because record_job_start's retries exhausted)
    // must still be flagged, or the gap is permanent.
    #[test]
    fn jobs_needing_resync_flags_bare_row_even_when_state_matches() {
        let expected = vec![(1, "COMPLETED".to_string())];
        let mut accounting = HashMap::new();
        accounting.insert(
            1,
            AccountingRowState {
                preemption_usage: Default::default(),
                state: "COMPLETED".to_string(),
                needs_start_backfill: true,
                total_gpus: 0,
            },
        );

        let stale = jobs_needing_resync(&expected, &accounting, &no_unknown());

        assert_eq!(stale, vec![1]);
    }

    // A job whose read failed this pass must never be flagged as needing
    // resync, even though it's also absent from `accounting` — a
    // confirmed-absent row and a failed read are not the same thing, and
    // conflating them can clobber a correct finalized record via write_start.
    #[test]
    fn jobs_needing_resync_skips_jobs_with_unknown_read_status() {
        let expected = vec![(1, "COMPLETED".to_string()), (2, "RUNNING".to_string())];
        let accounting = HashMap::new();
        let mut unknown = HashSet::new();
        unknown.insert(1);

        let stale = jobs_needing_resync(&expected, &accounting, &unknown);

        assert_eq!(stale, vec![2]);
    }

    // Accounting only ever models RUNNING or a finalized state, so states it
    // can't represent must map to RUNNING for comparison — otherwise a
    // suspended/completing job is flagged stale forever.
    #[test]
    fn accounting_state_maps_non_finalized_states_to_running() {
        for state in [JobState::Running, JobState::Suspended, JobState::Completing] {
            assert_eq!(accounting_state(&test_job(1, state)), JobState::Running);
        }
        assert_eq!(
            accounting_state(&test_job(1, JobState::Completed)),
            JobState::Completed
        );
        assert_eq!(
            accounting_state(&test_job(1, JobState::Failed)),
            JobState::Failed
        );
    }

    // is_finalized(), not is_terminal(): a durably Preempted job (which
    // is_terminal() excludes) must compare against its own state, not get
    // mapped to RUNNING — otherwise a resync pass would clobber a correct
    // PREEMPTED record with RUNNING/no-end_time on every single cycle.
    #[test]
    fn accounting_state_uses_is_finalized_for_preempted() {
        assert!(!JobState::Preempted.is_terminal());
        assert!(JobState::Preempted.is_finalized());
        assert_eq!(
            accounting_state(&test_job(1, JobState::Preempted)),
            JobState::Preempted
        );
    }

    fn preempt_cancelled(job_id: JobId, state: JobState) -> Job {
        let mut job = test_job(job_id, state);
        job.cancel_signaled_at = Some(Utc::now());
        job.preempt_mode = Some("Cancel".into());
        job
    }

    #[test]
    fn a_finished_preempt_cancel_is_preempted_in_accounting() {
        assert_eq!(
            accounting_state(&preempt_cancelled(1, JobState::Cancelled)),
            JobState::Preempted
        );
    }

    #[test]
    fn a_preempt_cancel_still_completing_is_running_in_accounting() {
        assert_eq!(
            accounting_state(&preempt_cancelled(1, JobState::Completing)),
            JobState::Running
        );
    }

    #[test]
    fn a_user_cancel_stays_cancelled_in_accounting() {
        let mut job = test_job(1, JobState::Cancelled);
        job.cancel_signaled_at = Some(Utc::now());
        assert_eq!(accounting_state(&job), JobState::Cancelled);
    }

    #[test]
    fn jobs_needing_resync_leaves_a_preempted_row_of_a_preempt_cancel_alone() {
        let job = preempt_cancelled(1, JobState::Cancelled);
        let expected = vec![(1, accounting_state(&job).display().to_owned())];
        let mut accounting = HashMap::new();
        accounting.insert(1, synced_row("PREEMPTED"));

        assert!(jobs_needing_resync(&expected, &accounting, &no_unknown()).is_empty());
    }

    #[test]
    fn jobs_needing_resync_flags_stale_preempted_row_stuck_at_running() {
        // A durably-Preempted job whose accounting row is still RUNNING (the
        // pre-fix behavior, since is_terminal() excluded Preempted from ever
        // getting write_end'd) must be flagged for resync so it converges on
        // PREEMPTED rather than being ignored forever.
        let expected = vec![(
            1,
            accounting_state(&test_job(1, JobState::Preempted))
                .display()
                .to_owned(),
        )];
        let mut accounting = HashMap::new();
        accounting.insert(1, synced_row("RUNNING"));

        let stale = jobs_needing_resync(&expected, &accounting, &no_unknown());

        assert_eq!(stale, vec![1]);
    }

    #[test]
    fn jobs_needing_resync_ignores_suspended_job_matching_running_row() {
        let expected = vec![(
            1,
            accounting_state(&test_job(1, JobState::Suspended))
                .display()
                .to_owned(),
        )];
        let mut accounting = HashMap::new();
        accounting.insert(1, synced_row("RUNNING"));

        let stale = jobs_needing_resync(&expected, &accounting, &no_unknown());

        assert!(stale.is_empty());
    }

    fn test_job_id(slot: u32) -> u32 {
        const BASE: u32 = 9_500_000;
        BASE + (std::process::id() % 10_000) * 10 + slot
    }

    fn test_job(job_id: JobId, state: JobState) -> Job {
        let spec = JobSpec {
            name: "reconcile-test".into(),
            user: format!("spur_reconcile_user_{}", std::process::id()),
            num_nodes: 1,
            num_tasks: 2,
            cpus_per_task: 3,
            work_dir: "/tmp".into(),
            ..Default::default()
        };
        let mut job = Job::new(job_id, spec);
        let start = Utc::now() - chrono::Duration::hours(1);
        job.start_time = Some(start);
        job.state = state;
        if state.is_finalized() {
            job.end_time = Some(start + chrono::Duration::minutes(5));
            job.exit_code = Some(0);
        }
        job
    }

    async fn test_pool() -> anyhow::Result<PgPool> {
        let url = std::env::var("DATABASE_URL")?;
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(5)
            .connect(&url)
            .await?;
        db::migrate(&pool).await?;
        Ok(pool)
    }

    fn bare_end(job_id: JobId, state: &str, end_time: chrono::DateTime<Utc>) -> db::JobEndRecord {
        db::JobEndRecord {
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

    async fn delete_job(pool: &PgPool, job_id: JobId) {
        let _ = sqlx::query("DELETE FROM jobs WHERE job_id = $1")
            .bind(job_id as i64)
            .execute(pool)
            .await;
    }

    #[tokio::test]
    #[ignore = "requires DATABASE_URL and PostgreSQL"]
    async fn preemption_usage_reconciliation_archives_a_requester_that_never_started(
    ) -> anyhow::Result<()> {
        let pool = test_pool().await?;
        let job_id = 9_800_531;
        delete_job(&pool, job_id).await;
        let mut job = test_job(job_id, JobState::Cancelled);
        job.start_time = None;
        job.preemption_usage.open_one();
        job.preemption_usage.settle(Some((
            spur_core::preemption_usage::UnusedReason::Cancelled,
            spur_core::preemption_usage::PreemptionInitiator::User,
        )));
        resync_job(&pool, &job, true, false).await;
        let history = db::get_job_history(
            &pool,
            &db::JobHistoryQuery {
                job_ids: &[job_id],
                ..Default::default()
            },
        )
        .await?;
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].start_time, None);
        assert_eq!(history[0].preemption_usage, job.preemption_usage);
        delete_job(&pool, job_id).await;
        Ok(())
    }

    // End to end: simulate record_job_start's retries exhausting (only
    // record_job_end ever lands, creating a bare row), then run the
    // reconciliation resync path and confirm it backfills the row rather
    // than leaving it permanently missing user_name/start_time.
    #[tokio::test]
    #[ignore = "requires DATABASE_URL and PostgreSQL"]
    async fn resync_job_backfills_bare_row_left_by_a_missed_job_start() -> anyhow::Result<()> {
        let pool = test_pool().await?;
        let job_id = test_job_id(0);
        delete_job(&pool, job_id).await;

        let job = test_job(job_id, JobState::Completed);

        // Simulate the outage: only the end notification ever lands.
        let mut connection = pool.acquire().await?;
        db::record_job_end(
            &mut connection,
            &bare_end(job_id, job.state.display(), job.end_time.unwrap()),
        )
        .await?;
        drop(connection);

        let bare = db::job_accounting_states(&pool, &[job_id])
            .await?
            .remove(&job_id)
            .expect("bare row exists");
        assert!(bare.needs_start_backfill);
        assert_eq!(bare.state, "COMPLETED");

        // The diff must flag this job even though state already matches.
        let expected = vec![(job_id, accounting_state(&job).display().to_owned())];
        let mut accounting = HashMap::new();
        accounting.insert(job_id, bare);
        let stale = jobs_needing_resync(&expected, &accounting, &no_unknown());
        assert_eq!(stale, vec![job_id]);

        resync_job(&pool, &job, false, true).await;

        let row = sqlx::query("SELECT user_name, start_time, state FROM jobs WHERE job_id = $1")
            .bind(job_id as i64)
            .fetch_one(&pool)
            .await?;
        let user_name: String = row.get("user_name");
        let start_time: Option<chrono::DateTime<Utc>> = row.get("start_time");
        let state: String = row.get("state");
        assert_eq!(user_name, job.spec.user);
        assert!(start_time.is_some(), "start_time must be backfilled");
        assert_eq!(
            state, "COMPLETED",
            "finalized state must survive the backfill"
        );

        // Usage was skipped originally (start_time was NULL); the backfill
        // must trigger it since end_time was already present.
        let usage_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM usage WHERE user_name = $1 AND job_count > 0")
                .bind(&job.spec.user)
                .fetch_one(&pool)
                .await?;
        assert!(
            usage_count > 0,
            "usage must be backfilled along with the row"
        );

        delete_job(&pool, job_id).await;
        sqlx::query("DELETE FROM usage WHERE user_name = $1")
            .bind(&job.spec.user)
            .execute(&pool)
            .await?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires DATABASE_URL and PostgreSQL"]
    async fn resync_job_writes_a_preempt_cancel_as_preempted() -> anyhow::Result<()> {
        let pool = test_pool().await?;
        let job_id = test_job_id(7);
        delete_job(&pool, job_id).await;
        let mut job = preempt_cancelled(job_id, JobState::Cancelled);
        // Its own user, so the usage cleanup below cannot race the backfill test's.
        job.spec.user = format!("spur_reconcile_preempt_{}", std::process::id());

        resync_job(&pool, &job, true, false).await;

        let state: String = sqlx::query("SELECT state FROM jobs WHERE job_id = $1")
            .bind(job_id as i64)
            .fetch_one(&pool)
            .await?
            .get("state");
        delete_job(&pool, job_id).await;
        sqlx::query("DELETE FROM usage WHERE user_name = $1")
            .bind(&job.spec.user)
            .execute(&pool)
            .await?;
        assert_eq!(state, "PREEMPTED");
        Ok(())
    }

    // End to end: a suspended job's accounting row correctly shows RUNNING
    // (accounting has no SUSPENDED state); a resync pass must not treat that
    // as stale and must not clobber the row.
    #[tokio::test]
    #[ignore = "requires DATABASE_URL and PostgreSQL"]
    async fn suspended_job_is_not_flagged_stale_against_a_running_row() -> anyhow::Result<()> {
        let pool = test_pool().await?;
        let job_id = test_job_id(1);
        delete_job(&pool, job_id).await;

        let running_job = test_job(job_id, JobState::Running);
        resync_job(&pool, &running_job, true, false).await;

        let suspended_job = test_job(job_id, JobState::Suspended);
        let row = db::job_accounting_states(&pool, &[job_id])
            .await?
            .remove(&job_id)
            .expect("row exists");
        let expected = vec![(
            job_id,
            accounting_state(&suspended_job).display().to_owned(),
        )];
        let mut accounting = HashMap::new();
        accounting.insert(job_id, row);

        let stale = jobs_needing_resync(&expected, &accounting, &no_unknown());
        assert!(
            stale.is_empty(),
            "a suspended job matching a RUNNING row must not be flagged stale"
        );

        delete_job(&pool, job_id).await;
        Ok(())
    }

    // Regression test for the core atomicity bug: record_job_start
    // unconditionally resets state='RUNNING'/end_time=NULL, so a resync pass
    // that backfills a job already holding a correct, complete terminal
    // record must never leave that record clobbered if anything fails
    // between write_start committing its (would-be-corrupting) write and
    // write_end correcting it. write_start's own INSERT is single-statement
    // atomic on its own — a bad value in it just fails outright without
    // writing anything, old buggy code included — so this drives write_start
    // to completion for real (proving it does flip the row to RUNNING with
    // no end_time, exactly the corrupted shape the bug left behind) and then
    // forces a real SQL failure on the same transaction before commit, the
    // way a failing write_end or a dropped connection would. Only the
    // transaction's rollback — not any additional application-level fixup —
    // is what must protect the pre-existing terminal record here.
    #[tokio::test]
    #[ignore = "requires DATABASE_URL and PostgreSQL"]
    async fn resync_job_transaction_rolls_back_a_partial_backfill() -> anyhow::Result<()> {
        let pool = test_pool().await?;
        let job_id = test_job_id(2);
        delete_job(&pool, job_id).await;

        // Seed a correct, complete terminal record, as if a prior pass had
        // already recorded it successfully.
        let job = test_job(job_id, JobState::Completed);
        {
            let mut connection = pool.acquire().await?;
            db::record_job_start(
                &mut connection,
                &db::JobStartRecord {
                    job_id,
                    name: job.spec.name.clone(),
                    user: job.spec.user.clone(),
                    account: String::new(),
                    partition: String::new(),
                    qos: String::new(),
                    num_nodes: job.spec.num_nodes,
                    num_tasks: job.spec.num_tasks,
                    cpus_per_task: job.spec.cpus_per_task,
                    total_gpus: 0,
                    memory_mb: 0,
                    submit_time: job.submit_time,
                    start_time: job.start_time.unwrap(),
                    reservation: None,
                    nodelist: String::new(),
                    idle_fill: false,
                    time_limit_secs: None,
                    alloc_cpus: None,
                },
            )
            .await?;
            db::record_job_end(
                &mut connection,
                &bare_end(job_id, "COMPLETED", job.end_time.unwrap()),
            )
            .await?;
        }

        // Run write_start (the real function resync_job calls) inside a
        // transaction of our own, the same way resync_job's fix does.
        let mut tx = pool.begin().await?;
        write_start(&mut tx, &job).await?;

        // Within the uncommitted transaction, the row is now exactly the
        // corrupted shape the pre-fix bug used to leave committed: RUNNING
        // with end_time wiped out.
        let mid_row = sqlx::query("SELECT state, end_time FROM jobs WHERE job_id = $1")
            .bind(job_id as i64)
            .fetch_one(&mut *tx)
            .await?;
        let mid_state: String = mid_row.get("state");
        let mid_end_time: Option<chrono::DateTime<Utc>> = mid_row.get("end_time");
        assert_eq!(mid_state, "RUNNING");
        assert!(mid_end_time.is_none());

        // Simulate write_end failing (or a connection drop) before commit —
        // any real SQL error on the same transaction has the same effect.
        assert!(sqlx::query("SELECT 1/0").execute(&mut *tx).await.is_err());
        drop(tx); // never committed: sqlx issues ROLLBACK

        let row = sqlx::query("SELECT state, end_time FROM jobs WHERE job_id = $1")
            .bind(job_id as i64)
            .fetch_one(&pool)
            .await?;
        let state: String = row.get("state");
        let end_time: Option<chrono::DateTime<Utc>> = row.get("end_time");
        assert_eq!(
            state, "COMPLETED",
            "a rolled-back backfill must never leave the row RUNNING"
        );
        assert!(
            end_time.is_some(),
            "a rolled-back backfill must never wipe out end_time"
        );

        delete_job(&pool, job_id).await;
        Ok(())
    }
}
