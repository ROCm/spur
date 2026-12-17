// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use nix::sys::signal::Signal;
use tracing::{debug, error, info, warn};

use spur_core::node::{Node, NodeSource};
use spur_core::script_placement::{ResolvedPlacement, ScriptPlacement};
use spur_core::task_launch::batch_dispatched_multi_node_pmix;
use spur_proto::proto::slurm_controller_client::SlurmControllerClient;
use spur_proto::proto::{
    AgentCancelJobRequest, AgentSignalJobRequest, AgentSuspendJobRequest, JobSpec as ProtoJobSpec,
    LaunchJobRequest, RegisterJobAllocationRequest, SignalTarget, SubmitJobRequest,
};
use spur_sched::backfill::{self, BackfillScheduler};
use spur_sched::partition_cap::{
    candidate_partitions, is_capped, job_typed_gpu, PartitionNodeUsage, RunningCharge, TresCharge,
};
use spur_sched::traits::{Assignment, ClusterState, Scheduler, StartAdmission};

use crate::cluster::{
    ClassifiedPass, ClusterManager, JobEndFacts, JobFilter, LimitAdmission,
    LAUNCH_FAILURE_HELD_DESC,
};
use crate::pmix_dispatch::{self, PmixPrepareNode};
use crate::raft::RaftHandle;
use crate::victim_order::{victim_facts, RankKey, VictimOrder};

mod preemption;
use preemption::{
    awaits_cluster_teardown, satisfiable_victim_set, Snapshot as PreemptionSnapshot, VictimPool,
};
use spur_sched::immediate::SearchBudget;

/// Upper bound on a single CancelJob RPC (connect + call) when the caller
/// awaits delivery. Best-effort cleanup must not stall eviction on an
/// unreachable agent.
pub(crate) const CANCEL_RPC_TIMEOUT: Duration = Duration::from_secs(5);

fn node_comm_socket(node: &Node) -> Option<String> {
    let host = node.comm_addr()?;
    Some(spur_net::format_comm_socket(host, node.port))
}

pub(crate) fn node_comm_http_url(node: &Node) -> Option<String> {
    let host = node.comm_addr()?;
    Some(spur_net::format_comm_http_url(host, node.port))
}

/// Whether enough time has passed under the live term that this leader can
/// trust its own (empty-at-first) view of what's in flight. Filtering by
/// `live_term` is what makes a coalesced lose-then-regain (A -> B -> A, all
/// within one tick's await) safe: a published term the live term has since
/// moved past is rejected rather than read as still-current grace.
fn past_dispatch_grace(
    leader_since: Option<crate::raft::LeaderSince>,
    live_term: u64,
    grace: Duration,
) -> bool {
    leader_since
        .filter(|since| since.term == live_term)
        .is_some_and(|since| since.at.elapsed() >= grace)
}

/// A disabled dispatch timeout (`deadline = None`) has no bound to wait out,
/// so the sweep must stay off rather than fall back to a guessed grace.
fn should_sweep_orphaned_placements(
    deadline: Option<Duration>,
    leader_since: Option<crate::raft::LeaderSince>,
    live_term: u64,
) -> bool {
    match deadline {
        // Doubled: a multi-node PMIx dispatch is prepare then launch, each
        // phase getting its own full deadline, so the grace must outlast
        // the whole sequence, not one RPC's slice of it.
        Some(grace) => past_dispatch_grace(leader_since, live_term, grace * 2),
        None => false,
    }
}

/// Floor for the stall threshold; see `stall_threshold` for what raises it.
const MIN_STALL_THRESHOLD: Duration = Duration::from_secs(300);
const STALL_CHECK_INTERVAL: Duration = Duration::from_secs(30);

/// Long enough to cover an idle tick and one PMIx dispatch (prepare plus launch)
/// that runs to its deadline, so a slow but moving loop is not reported as stalled.
fn stall_threshold(interval: Duration, dispatch_deadline: Option<Duration>) -> Duration {
    let dispatch = dispatch_deadline.map_or(Duration::ZERO, |d| d * 2 + STALL_CHECK_INTERVAL);
    MIN_STALL_THRESHOLD.max(interval * 2).max(dispatch)
}

/// A node that leads by its own account but cannot confirm it is not making
/// progress, even though its loop keeps waking.
fn wake_is_progress(confirmed_leader: bool, believes_leader: bool) -> bool {
    confirmed_leader || !believes_leader
}

/// Last time the scheduler loop made progress: a wake that was not blocked on
/// leadership, or an assignment it moved past.
#[derive(Clone)]
struct ProgressMark(Arc<parking_lot::Mutex<Instant>>);

impl Default for ProgressMark {
    fn default() -> Self {
        Self(Arc::new(parking_lot::Mutex::new(Instant::now())))
    }
}

impl ProgressMark {
    fn mark(&self) {
        *self.0.lock() = Instant::now();
    }

    fn last(&self) -> Instant {
        *self.0.lock()
    }
}

/// Rate-limits stall reports to one per threshold window.
#[derive(Default)]
struct StallReporter {
    last_report: Option<Instant>,
}

impl StallReporter {
    /// Returns how long the loop has been stalled when a report is due.
    fn observe(
        &mut self,
        last_progress: Instant,
        now: Instant,
        is_leader: bool,
        threshold: Duration,
    ) -> Option<Duration> {
        let stalled_for = now.saturating_duration_since(last_progress);
        if stalled_for < threshold {
            return None;
        }
        let recently_reported = self
            .last_report
            .is_some_and(|at| now.saturating_duration_since(at) < threshold);
        if !is_leader || recently_reported {
            return None;
        }
        self.last_report = Some(now);
        Some(stalled_for)
    }
}

async fn watch_scheduler_progress(
    cluster: Arc<ClusterManager>,
    raft: Arc<RaftHandle>,
    progress: ProgressMark,
    interval: Duration,
) {
    let mut ticker = tokio::time::interval(STALL_CHECK_INTERVAL);
    let mut reporter = StallReporter::default();
    loop {
        ticker.tick().await;
        let threshold = stall_threshold(interval, dispatch_deadline(&cluster));
        let Some(stalled_for) =
            reporter.observe(progress.last(), Instant::now(), raft.is_leader(), threshold)
        else {
            continue;
        };
        error!(
            stalled_secs = stalled_for.as_secs(),
            "scheduler loop has made no progress; jobs may not be getting scheduled"
        );
    }
}

/// Drop everything a former leader may no longer speak for.
pub(crate) fn relinquish_leadership(
    cluster: &Arc<ClusterManager>,
    scheduler: &mut BackfillScheduler,
) {
    cluster.set_planned_reservations(HashMap::new());
    cluster.set_planned_job_starts(HashMap::new());
    scheduler.clear_outcomes();
}

/// Spawn the time-limit enforcement watchdog and power manager alongside the scheduler loop.
pub async fn run(cluster: Arc<ClusterManager>, raft: Arc<RaftHandle>) {
    // Watch-driven, not polled off a plain leader/follower bool: a term flip
    // coalesced entirely within one tick's dispatch await (A -> B -> A) is
    // still observed, so the grace below can't anchor off a stale term.
    let leader_since_rx = raft.spawn_leadership_watcher();
    let enforcer_cluster = cluster.clone();
    let enforcer_raft = raft.clone();
    tokio::spawn(async move {
        enforce_time_limits(enforcer_cluster, enforcer_raft).await;
    });
    let completing_cluster = cluster.clone();
    let completing_raft = raft.clone();
    tokio::spawn(async move {
        enforce_completing_timeout(completing_cluster, completing_raft).await;
    });
    let power_cluster = cluster.clone();
    let power_raft = raft.clone();
    tokio::spawn(async move {
        manage_power(power_cluster, power_raft).await;
    });
    let inactive_cluster = cluster.clone();
    let inactive_raft = raft.clone();
    tokio::spawn(async move {
        enforce_inactive_limits(inactive_cluster, inactive_raft).await;
    });
    // The tick interval and per-cycle job cap require a controller restart;
    // topology is rebuilt from the current configuration each cycle.
    let startup_config = cluster.config();
    let interval_secs = startup_config.scheduler.interval_secs.max(1) as u64;
    let max_jobs = startup_config.scheduler.max_jobs_per_cycle as usize;
    let progress = ProgressMark::default();
    let watcher_cluster = cluster.clone();
    let watcher_raft = raft.clone();
    let watcher_progress = progress.clone();
    tokio::spawn(async move {
        watch_scheduler_progress(
            watcher_cluster,
            watcher_raft,
            watcher_progress,
            Duration::from_secs(interval_secs),
        )
        .await;
    });

    let mut scheduler = BackfillScheduler::new(max_jobs);

    info!(
        interval_secs,
        max_jobs,
        plugin = scheduler.name(),
        topology = startup_config
            .topology
            .as_ref()
            .map(|config| config.plugin.as_str()),
        topology_file = startup_config
            .topology
            .as_ref()
            .and_then(|config| config.file.as_deref())
            .map(|path| path.display().to_string()),
        "scheduler loop started (event-driven wake enabled)"
    );
    cluster.warn_partition_cap_overcommits();

    let mut interval = tokio::time::interval(tokio::time::Duration::from_secs(interval_secs));
    let scheduler_notify = cluster.scheduler_notify.clone();
    // Nodes freed by reclaim are held out of dispatch for the agent's kill grace, so
    // the next pass cannot see them and would conclude the reclaimer still needs
    // capacity -- taking a second victim for a shortfall already closed. That extra
    // eviction is not just churn: it defeats the priority order, because the cheapest
    // victim goes first and the dearer one follows a second later anyway. Remember
    // which reclaimer has capacity in flight and leave it alone until it lands.
    let mut reclaim_in_flight: HashMap<spur_core::job::JobId, ReclaimInFlight> = HashMap::new();
    let mut was_leader = false;

    loop {
        // Event-driven wake: sleep until EITHER a job is submitted OR the periodic tick fires.
        // This eliminates the up-to-`interval_secs` polling delay for new submissions while
        // preserving a periodic wake for resource-freed events and node state changes.
        tokio::select! {
            _ = scheduler_notify.notified() => {}
            _ = interval.tick() => {}
        }

        // Consensus-backed: a restart can briefly restore a stale-term leadership.
        let confirmed = raft.ensure_leader().await;
        if wake_is_progress(confirmed, raft.is_leader()) {
            progress.mark();
        }
        if !confirmed {
            // A former leader must not keep serving planned-reservation info
            // from before it lost leadership.
            relinquish_leadership(&cluster, &mut scheduler);
            was_leader = false;
            continue;
        }

        if !was_leader {
            // Lossy: a concurrent record_submitted may be wiped. increase() absorbs the reset.
            cluster.reset_karma_stats();
            was_leader = true;
        }

        // Finalize never-satisfiable deps before pending_jobs() so they drop
        // out of this cycle instead of sitting PENDING forever.
        cluster.cancel_unsatisfiable_dependency_jobs();

        // Free completed stage-in capacity before classification selects new
        // stage candidates. Real agent-side data movement is a follow-up;
        // drive_bb_stage_in() is the controller-side seam only.
        cluster.drive_bb_stage_in();
        // Held back for twice dispatch_timeout_secs after a leadership change so an old
        // leader's in-flight RPC can land or time out; a backstop to the sweep's agent cancel.
        let leader_since = *leader_since_rx.borrow();
        let dispatches_quiescent = should_sweep_orphaned_placements(
            dispatch_deadline(&cluster),
            leader_since,
            raft.current_term(),
        );
        if let Err(error) = cluster.recover_preemption_confirmations(dispatches_quiescent) {
            warn!(%error, "could not recover preemption confirmations");
        }
        if dispatches_quiescent {
            sweep_orphaned_placements(&cluster).await;
        }
        cluster.purge_expired_reservations();
        cluster.purge_invalid_reservations();
        cluster.enforce_reservation_end_times();
        cluster.evict_expired_terminal_jobs();
        // Age preempt-freed-node earmarks by one pass before they are read for
        // hoisting below, so each earmark survives a fixed number of real
        // scheduling passes rather than a wall-clock window.
        cluster.tick_preempt_freed_earmarks();
        finalize_expired_graces(&cluster, Utc::now()).await;

        // Submit due node health checks as exclusive whole-node jobs and enforce
        // the starvation drain/resume. Runs leader-only, alongside the other
        // per-tick maintenance.
        cluster.run_node_health_pass();

        // Classify once and apply reasons. Run before the empty-check so reasons
        // stay fresh even with nothing schedulable.
        let ClassifiedPass {
            jobs: mut pending,
            mut idle_fill_candidates,
            mut limits,
            stage_in,
        } = cluster.apply_classification(cluster.classify_pending_jobs());
        hold_for_reclaims_in_flight(
            &mut reclaim_in_flight,
            Utc::now(),
            &mut pending,
            &mut idle_fill_candidates,
            |job| cluster.resolve_qos(job),
            |id| job_is_pending(&cluster, id),
        );
        if pending.is_empty() && idle_fill_candidates.is_empty() {
            cluster.stage_in_and_report_refusals(&stage_in, &mut limits);
            // Nothing pending means nothing can be planned either.
            cluster.set_planned_reservations(HashMap::new());
            cluster.set_planned_job_starts(HashMap::new());
            scheduler.clear_outcomes();
            continue;
        }
        let hit_depth_limit = pending.len() > max_jobs;

        let cycle_start = Instant::now();
        let view = PassView::read(&cluster, &pending);

        // Append the borrow candidates below every in-quota job, strictly after the
        // node set and the depth metric are derived from the in-quota list alone. A
        // candidate's `--nodelist` would otherwise unpin a node held back by dispatch
        // cooldown, and an in-quota job could then be placed on it (§5.3, D16).
        //
        // Tail position is real precedence: the pass walks the list in caller order
        // and either places a job now, reserving its nodes on the timeline, or
        // reserves the future slot it would need. A tail job is therefore offered
        // exactly the capacity left after every in-quota job has taken what it can
        // start on and reserved what it is waiting for — the definition of spare
        // capacity, computed by the code that already owns the question (§5.1).
        let borrow_ids: HashSet<spur_core::job::JobId> =
            idle_fill_candidates.iter().map(|j| j.job_id).collect();
        // The appended copies carry the stamp so the pass itself can tell a candidate
        // from an in-quota job — that is how the future-slot reservation is suppressed
        // (D15). These are clones; the stored job is stamped only if it actually
        // starts, through the `borrowed` flag threaded into the dispatch below.
        pending.extend(idle_fill_candidates.into_iter().map(|mut job| {
            job.idle_fill = true;
            job
        }));
        if pending.is_empty() {
            cluster.set_planned_reservations(HashMap::new());
            cluster.set_planned_job_starts(HashMap::new());
            scheduler.clear_outcomes();
            continue;
        }

        if view.nodes.is_empty() {
            debug!("no schedulable nodes, skipping scheduling cycle");
            cluster.stage_in_and_report_refusals(&stage_in, &mut limits);
            cluster.set_planned_reservations(HashMap::new());
            cluster.set_planned_job_starts(HashMap::new());
            scheduler.clear_outcomes();
            continue;
        }

        let cluster_state = view.state();
        let schedule_start = Instant::now();
        let planned = plan_pass(
            &cluster,
            &mut scheduler,
            &pending,
            &cluster_state,
            &mut limits,
            &stage_in,
        );
        let schedule_time_us = schedule_start.elapsed().as_micros().min(u64::MAX as u128) as u64;
        let Some(assignments) = planned else {
            let cycle_time_us = cycle_start.elapsed().as_micros().min(u64::MAX as u128) as u64;
            cluster.record_sched_cycle(cycle_time_us, schedule_time_us, 0, hit_depth_limit);
            continue;
        };
        let placement = Placement {
            pending: &pending,
            assignments: &assignments,
            borrowers: &borrow_ids,
        };
        match placement
            .resolve_unstarted(
                &cluster,
                &view,
                &scheduler,
                &mut limits,
                &mut reclaim_in_flight,
                interval_secs,
            )
            .await
        {
            DispatchDecision::Reclaimed => continue,
            DispatchDecision::Dispatch { forward } if !forward.is_empty() => {
                let cluster = cluster.clone();
                tokio::spawn(async move { forward_to_federation(&cluster, &forward).await });
            }
            DispatchDecision::Dispatch { .. } => {}
        }

        let jobs_started_cycle = start_assignments(
            &cluster,
            &placement,
            |user| async move {
                crate::owner_group_lookup::lookup_owner_groups_in_child(
                    user,
                    OWNER_GROUP_LOOKUP_TIMEOUT,
                )
                .await
                .map_err(|e| e.to_string())
            },
            OWNER_GROUP_PASS_BACKSTOP,
            || raft.ensure_leader(),
            &progress,
        )
        .await;

        let cycle_time_us = cycle_start.elapsed().as_micros().min(u64::MAX as u128) as u64;
        cluster.record_sched_cycle(
            cycle_time_us,
            schedule_time_us,
            jobs_started_cycle,
            hit_depth_limit,
        );
    }
}

/// Starts a pass's assignments one after another and returns how many jobs started. The owners'
/// groups are read once up front, so a slow group source delays the pass by one lookup bound
/// instead of one per cluster job.
async fn start_assignments<L, LFut, C, Fut>(
    cluster: &Arc<ClusterManager>,
    placement: &Placement<'_>,
    lookup: L,
    lookup_deadline: Duration,
    still_leader: C,
    progress: &ProgressMark,
) -> u64
where
    L: Fn(String) -> LFut,
    LFut: std::future::Future<Output = Result<Vec<String>, String>> + Send + 'static,
    C: Fn() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let owners = cluster_job_owners(
        &cluster.config().auth,
        placement.pending,
        placement.assignments,
    );
    let waited_on_lookups = !owners.is_empty();
    let owner_groups = resolve_owner_groups(owners, lookup, lookup_deadline).await;
    if waited_on_lookups {
        // The lookups can take as long as the bound, and openraft never steps down on lost quorum.
        progress.mark();
        if !still_leader().await {
            info!("leadership not confirmed after the group lookups; leaving the assignments");
            return 0;
        }
    }

    let mut started_count = 0u64;
    let total = placement.assignments.len();
    for (done, assignment) in placement.assignments.iter().cloned().enumerate() {
        // `Assignment` carries no tier information, but this loop appended the
        // candidates, so results are tagged by job-ID membership rather than by
        // changing the scheduler's signature (§5.2).
        let borrowed = placement.borrowers.contains(&assignment.job_id);
        let started =
            process_assignment(cluster.clone(), assignment, borrowed, &owner_groups).await;
        progress.mark();
        if started {
            started_count += 1;
            continue;
        }
        // openraft never steps down on lost quorum, so re-confirm before the
        // next assignment's prolog and placement write.
        if !still_leader().await {
            info!(
                skipped = total - done - 1,
                "leadership not confirmed mid-pass; leaving the remaining assignments"
            );
            break;
        }
    }
    started_count
}

/// Process one scheduler assignment: dispatch/confirm on its nodes, start the
/// job, and run `PrologSlurmctld`. Returns whether the job actually started
/// (fed into the caller's `jobs_started_cycle` count).
///
/// Extracted from `run`'s assignment loop so this — including the
/// `confirm_dispatch_on_nodes`/`start_job` ordering the srun-step startup fix
/// depends on — is directly testable without driving the whole scheduler
/// loop (which needs a live Raft cluster, a real `interval`/`scheduler_notify`
/// wake, and the three watchdog tasks `run` also spawns).
async fn process_assignment(
    cluster: Arc<ClusterManager>,
    assignment: spur_sched::traits::Assignment,
    borrowed: bool,
    owner_groups: &OwnerGroups,
) -> bool {
    let mut attempt = None;
    let job_id = assignment.job_id;
    let observation = cluster.preemption_observation(job_id);
    let released = process_assignment_inner(
        cluster.clone(),
        assignment,
        borrowed,
        owner_groups,
        observation,
        &mut attempt,
    )
    .await;
    if let Some(attempt) = attempt {
        if let Err(error) =
            cluster.confirm_preemption_observation(job_id, attempt, observation, released)
        {
            warn!(job_id, attempt, %error, "could not persist preemption launch outcome");
        }
    }
    released
}

async fn process_assignment_inner(
    cluster: Arc<ClusterManager>,
    assignment: spur_sched::traits::Assignment,
    borrowed: bool,
    owner_groups: &OwnerGroups,
    observation: Option<u64>,
    actual_attempt: &mut Option<u32>,
) -> bool {
    let job = match cluster.get_job(assignment.job_id) {
        Some(j) => j,
        None => return false,
    };

    let resources = compute_job_allocation(&job, &assignment.nodes, &assignment.per_node_alloc);

    let job_id = assignment.job_id;
    let mut attribution = crate::cluster::RunAttribution::for_assignment(&assignment, borrowed);
    // Dispatch and the prolog must see the request the placement was sized
    // for, not one recomputed from a memory policy changed since.
    let mut spec = job.spec.clone();
    if let Some(adjustment) = &attribution.memory_adjustment {
        adjustment.apply_to(&mut spec);
    }
    let all_nodes = assignment.nodes.clone();
    let per_node_allocs = assignment.per_node_alloc.clone();
    let dispatch_nodes = all_nodes.clone();
    let allocated_nodelist = all_nodes.join(",");

    let srun_step_dispatch = spec.srun_job
        && dispatch_nodes.iter().all(|name| {
            cluster
                .get_node(name)
                .is_some_and(|n| n.source == NodeSource::NativeHost)
        });

    if spec.srun_job && !srun_step_dispatch && spec.script.as_deref().unwrap_or("").is_empty() {
        warn!(
            job_id,
            "srun batch fallback requires a script in the job spec"
        );
        if let Err(e) = cluster.requeue_job(job_id) {
            error!(job_id, error = %e, "failed to requeue srun job without script");
        }
        return false;
    }

    let placement_nodes: Vec<Node> = all_nodes
        .iter()
        .filter_map(|name| cluster.get_node(name))
        .collect();
    match crate::script_placement::resolve_run_placement(
        &spec,
        &placement_nodes,
        cluster.config().controller.script_placement,
    ) {
        Ok(placement) => attribution.resolved_placement = Some(placement),
        Err(refusal) => {
            refuse_run_placement(&cluster, &job, refusal);
            return false;
        }
    }
    if let Err(refusal) = crate::container_mounts::require_tmpfs_support(&spec, &placement_nodes) {
        refuse_run_placement(&cluster, &job, refusal);
        return false;
    }

    if let Some(refusal) =
        cluster_job_start_refusal(&cluster, &spec, &placement_nodes, owner_groups)
    {
        refuse_cluster_job_start(&cluster, &job, refusal);
        return false;
    }

    // Run PrologSlurmctld before any node is touched. In Slurm it gates node
    // access: a failure must abort admission before allocations are registered,
    // the node prolog (prolog_slurmd) runs, or anything launches. The job is
    // still Pending here, so a failure just requeues it (batch) or cancels it
    // (interactive) — nothing on any node to tear down.
    if let Some(prolog_ctld) = cluster.config().hooks.prolog_slurmctld.clone() {
        let ctx = spur_core::hooks::HookContext {
            job_id: assignment.job_id,
            work_dir: job.spec.work_dir.clone(),
            uid: job.spec.uid,
            gid: job.spec.gid,
            partition: job.spec.partition.clone().unwrap_or_default(),
            nodelist: assignment.nodes.join(","),
            script_context: "prolog_slurmctld".into(),
            gpu_devices: Vec::new(),
            cpus: crate::cluster::hook_cpus(&spec, &per_node_allocs),
            memory_mb: crate::cluster::hook_memory_mb(&spec, &per_node_allocs),
            device_env: Default::default(),
        };
        if let Err(e) = spur_core::hooks::run_hook(&prolog_ctld, &ctx).await {
            error!(
                job_id = assignment.job_id,
                error = %e,
                "PrologSlurmctld failed"
            );
            if job.spec.interactive {
                if let Err(ce) = cluster.cancel_job_as_system(assignment.job_id) {
                    error!(job_id = assignment.job_id, error = %ce, "failed to cancel job after PrologSlurmctld failure");
                }
            } else if let Err(re) = cluster.requeue_job(assignment.job_id) {
                error!(job_id = assignment.job_id, error = %re, "failed to requeue job after PrologSlurmctld failure");
            }
            return false;
        }
    }

    // Build peer_nodes list with addresses for cross-node communication.
    // Pure controller-local lookups, no I/O — resolved before `reserve_placement`
    // so a missing node/address is a validation failure, not something that
    // needs unwinding a charge that was never made.
    let peer_addrs: Vec<String> = {
        let mut addrs = Vec::with_capacity(all_nodes.len());
        for name in &all_nodes {
            let Some(n) = cluster.get_node(name) else {
                warn!(
                    job_id,
                    node = %name,
                    "node missing while building peer list"
                );
                return false;
            };
            let Some(addr) = node_comm_socket(&n) else {
                warn!(
                    job_id,
                    node = %name,
                    "no comm address for peer list"
                );
                return false;
            };
            addrs.push(addr);
        }
        addrs
    };

    // Reserved first, before any dispatch RPC on either path below: a leader
    // change in the window that follows then finds the slice already charged,
    // so a new leader cannot place a second job onto these cores. The run
    // epoch below is the one `reserve_placement` actually persisted, not a
    // value recomputed separately — the two must never be able to diverge.
    let run_attempt = match cluster.reserve_placement_for_observation(
        job_id,
        assignment.nodes.clone(),
        resources.clone(),
        assignment.per_node_alloc.clone(),
        srun_step_dispatch,
        attribution,
        observation,
    ) {
        Ok(run_attempt) => run_attempt,
        Err(e) => {
            warn!(job_id, error = %e, "could not reserve the placement");
            return false;
        }
    };

    *actual_attempt = Some(run_attempt);

    if spec.srun_job && srun_step_dispatch {
        match register_allocation_on_nodes(
            cluster.clone(),
            job_id,
            dispatch_nodes.clone(),
            &spec,
            per_node_allocs.clone(),
            allocated_nodelist.clone(),
            run_attempt,
        )
        .await
        {
            // With a deadline in play, even "all failed" can mean every node registered and
            // answered too late, so none of them may be left holding one — cancel wide regardless.
            AllocationRegisterOutcome::Failed { prolog_failed } => {
                cancel_job_on_nodes(&cluster, job_id, run_attempt, &all_nodes, 9).await;
                let detail = "srun allocation registration failed".to_string();
                let _ = cluster.set_job_launch_failure_detail(job_id, detail.clone());
                // A prolog failure drains the node and holds the job, as the launch path does;
                // otherwise the job never left Pending, so the same Pending-aware backoff the
                // launch path uses is what actually throttles a retry.
                if !settle_prolog_failures(
                    &cluster,
                    job_id,
                    &spec,
                    &prolog_failed,
                    &detail,
                    run_attempt,
                ) {
                    if let Err(e) = cluster.backoff_pending_job_after_dispatch_failure(
                        job_id,
                        run_attempt,
                        false,
                    ) {
                        error!(job_id, error = %e, "failed to back off after registration failure");
                    }
                }
                return false;
            }
            AllocationRegisterOutcome::AllSucceeded => {}
        }
    }

    let tasks_per_node = if let Some(tpn) = spec.tasks_per_node {
        tpn
    } else {
        (spec.num_tasks / spec.num_nodes.max(1)).max(1)
    };

    // Batch dispatch (plain sbatch jobs, and the srun-as-batch-script
    // fallback) must have every assigned node confirm its LaunchJob
    // *before* start_job flips the job to Running — otherwise squeue
    // reports Running while a node may still be mid-launch (the race
    // an earlier mitigation only papered over with a retry window on
    // the agent side). The pure interactive srun_step_dispatch case
    // has nothing left to dispatch here: register_allocation_on_nodes
    // above already confirmed the allocation, and the actual step
    // launch is a later RunCommand, not this LaunchJob RPC.
    //
    // `task_fanout` distinguishes the two dispatched cases for the agent:
    // true only for the srun-as-batch-script fallback, where the dispatched
    // "script" is the literal command srun was asked to run tasks_per_node
    // times on this node (real srun semantics). False for a genuine sbatch
    // batch script, which runs exactly once per node regardless of
    // tasks_per_node, matching Slurm.
    let (dispatch_spec, task_fanout) = if !spec.srun_job {
        (Some(spec.clone()), false)
    } else if !srun_step_dispatch {
        let mut batch_spec = spec.clone();
        batch_spec.srun_job = false;
        (Some(batch_spec), true)
    } else {
        (None, false)
    };

    let dispatched = dispatch_spec.is_some();
    if let Some(mut dspec) = dispatch_spec {
        // The stored spec keeps the user's environment; only what reaches the agent is rewritten.
        if let Some(k8s) = dspec.k8s.clone() {
            let api_host = crate::k8s_job_lifecycle::planned_api_host(&cluster, &k8s, &all_nodes);
            crate::k8s_job_lifecycle::apply_k8s_job_env(&mut dspec, job_id, &api_host);
        }
        match confirm_dispatch_on_nodes(
            cluster.clone(),
            job_id,
            dispatch_nodes.clone(),
            dspec,
            peer_addrs.clone(),
            per_node_allocs.clone(),
            allocated_nodelist.clone(),
            tasks_per_node,
            run_attempt,
            task_fanout,
        )
        .await
        {
            DispatchConfirmOutcome::Aborted => return false,
            DispatchConfirmOutcome::Confirmed => {}
        }
    }

    // Transition job to Running. Reached only once every assigned node
    // has confirmed (LaunchJob for batch dispatch above, or
    // RegisterJobAllocation for the pure interactive case above that). The
    // placement itself is already in the log (see `reserve_placement` above).
    // No tracker guard is held here: safe only because the orphan sweep runs in this same task.
    let start_result = cluster.activate_job(
        job_id,
        run_attempt,
        assignment.nodes.clone(),
        resources,
        assignment.per_node_alloc.clone(),
        srun_step_dispatch,
        borrowed,
    );
    if let Err(e) = start_result {
        abort_placement(&cluster, job_id, run_attempt);
        // Confirmation above already registered the allocation or
        // launched real processes on dispatch_nodes; stop them so an
        // activate_job failure here (e.g. the job was cancelled out from
        // under us between assignment and this point) doesn't leave
        // orphans.
        cancel_job_on_nodes(&cluster, job_id, run_attempt, &dispatch_nodes, 0).await;
        debug!(
            job_id = assignment.job_id,
            error = %e,
            "failed to start job"
        );
        return false;
    }

    // A cluster job's script waits for its cluster; the lifecycle loop releases it.
    let released_here = dispatched && job.spec.k8s.is_none();
    // The job is Running and committed, so anything it launches can now be
    // resolved by the controller. Only here is the workload let go.
    if released_here && !start_job_on_nodes(&cluster, job_id, run_attempt, &dispatch_nodes).await {
        cancel_job_on_nodes(&cluster, job_id, run_attempt, &dispatch_nodes, 0).await;
        // Already Running, so without a transition it would hold its nodes. Both
        // calls name this attempt: the awaits above give a requeue time to land.
        let detail = format!(
            "job started but was not released on every node ({})",
            dispatch_nodes.join(",")
        );
        if let Err(e) = cluster.evict_job_attempt(job_id, Some(run_attempt), Some(detail)) {
            error!(job_id, error = %e, "failed to evict a job that could not be released");
        }
        return false;
    }

    true
}

/// Release every dispatched node's workload, reporting whether all of them
/// took it. A node that does not leaves its supervisor at the gate, where it
/// times out — so the caller has to tear the run down rather than leave a job
/// Running with nothing behind it on some of its nodes.
pub(crate) async fn start_job_on_nodes(
    cluster: &Arc<ClusterManager>,
    job_id: spur_core::job::JobId,
    run_attempt: u32,
    node_names: &[String],
) -> bool {
    let mut set = tokio::task::JoinSet::new();
    for agent_addr in cancel_agent_addrs(cluster, job_id, node_names) {
        set.spawn(start_one_agent(agent_addr, job_id, run_attempt));
    }
    let mut released = 0usize;
    let mut expected = 0usize;
    while let Some(outcome) = set.join_next().await {
        expected += 1;
        if outcome.unwrap_or(false) {
            released += 1;
        }
    }
    if released != expected || expected != node_names.len() {
        warn!(
            job_id,
            run_attempt,
            released,
            expected = node_names.len(),
            "could not release the job on every node"
        );
        return false;
    }
    true
}

async fn start_one_agent(
    agent_addr: String,
    job_id: spur_core::job::JobId,
    run_attempt: u32,
) -> bool {
    use spur_proto::proto::AgentStartJobRequest;

    let attempt = async {
        let mut client = crate::agent_client::connect(agent_addr.clone())
            .await
            .ok()?;
        client
            .start_job(AgentStartJobRequest {
                job_id,
                run_attempt,
            })
            .await
            .ok()
    };
    match tokio::time::timeout(CANCEL_RPC_TIMEOUT, attempt).await {
        Ok(Some(_)) => true,
        Ok(None) => {
            warn!(job_id, node_addr = %agent_addr, "failed to release the job on node");
            false
        }
        Err(_) => {
            warn!(job_id, node_addr = %agent_addr, "timed out releasing the job on node");
            false
        }
    }
}

/// Compute the resource set to record against the cluster for an assignment:
/// the sum of the scheduler's per-node slices in `per_node_alloc`.
///
/// For an exclusive job each slice already holds the node's full cpus / gpus /
/// generic gres, with memory at the request (matches Slurm semantics), so the
/// node shows as fully allocated and backfill's CPU-saturation check fires for
/// subsequent jobs. With no slices at all, an exclusive job falls back to a
/// memory-only allocation.
pub(crate) fn compute_job_allocation(
    job: &spur_core::job::Job,
    assignment_nodes: &[String],
    per_node_alloc: &std::collections::HashMap<String, spur_core::resource::ResourceAllocations>,
) -> spur_core::resource::ResourceAllocations {
    use spur_core::resource::{
        aggregate_allocations, build_exclusive_allocation, ResourceAllocations,
    };

    if job.spec.exclusive {
        let mut total = ResourceAllocations::default();
        let per_node_req = backfill::job_resource_request(job);
        for name in assignment_nodes {
            if let Some(alloc) = per_node_alloc.get(name) {
                total.add(alloc);
            }
        }
        if total.is_empty() {
            // Fallback if scheduler did not populate per-node slices.
            total = build_exclusive_allocation(
                &spur_core::resource::ResourceSet::default(),
                per_node_req.memory_mb,
            );
        }
        total
    } else {
        aggregate_allocations(
            assignment_nodes
                .iter()
                .filter_map(|name| per_node_alloc.get(name).cloned()),
        )
    }
}

/// Pass-start handoffs minus the holds placement freed; the victim search would otherwise
/// evict for nodes that are already free.
pub(crate) fn without_released(
    handoffs: &HashMap<String, Vec<spur_core::job::JobId>>,
    released: &[(String, spur_core::job::JobId)],
) -> HashMap<String, Vec<spur_core::job::JobId>> {
    handoffs
        .iter()
        .filter_map(|(node, owners)| {
            let held: Vec<_> = owners
                .iter()
                .copied()
                .filter(|owner| !released.iter().any(|(n, o)| n == node && o == owner))
                .collect();
            (!held.is_empty()).then(|| (node.clone(), held))
        })
        .collect()
}

/// The cluster as one scheduling pass places against it, read once.
pub(crate) struct PassView {
    pub(crate) nodes: Vec<Node>,
    partitions: Vec<spur_core::partition::Partition>,
    reservations: Vec<spur_core::reservation::Reservation>,
    pub(crate) handoffs: HashMap<String, Vec<spur_core::job::JobId>>,
    busy_until: HashMap<String, DateTime<Utc>>,
    partition_node_usage: PartitionNodeUsage,
    pub(crate) fabric: spur_sched::traits::FabricSchedulingContext,
    topologies: spur_core::topology::TopologySet,
    script_placement_default: spur_core::script_placement::ScriptPlacement,
}

impl PassView {
    /// Read for `in_quota`, the jobs classification admitted, before any borrower
    /// joins: only they own handoffs or lift a node's dispatch cooldown.
    pub(crate) fn read(cluster: &ClusterManager, in_quota: &[spur_core::job::Job]) -> Self {
        let config = cluster.config();
        let nodes = cluster.nodes_off_dispatch_cooldown(in_quota);
        let reservations = cluster.get_reservations();
        let handoffs = cluster.preemption_handoffs(in_quota, &nodes, &reservations);
        let view = cluster.fabric_view(Utc::now());
        let topologies = config
            .topology
            .as_ref()
            .map(|config| config.build_set(&cluster.get_nodes(), &view))
            .unwrap_or_default();
        Self {
            nodes,
            partitions: cluster.get_partitions(),
            reservations,
            handoffs,
            busy_until: running_jobs_busy_until(cluster),
            partition_node_usage: running_partition_usage(cluster),
            fabric: spur_sched::traits::FabricSchedulingContext { view },
            topologies,
            script_placement_default: config.controller.script_placement,
        }
    }

    pub(crate) fn state(&self) -> ClusterState<'_> {
        ClusterState {
            fabric: Some(&self.fabric),
            nodes: &self.nodes,
            partitions: &self.partitions,
            reservations: &self.reservations,
            topologies: &self.topologies,
            busy_until: &self.busy_until,
            preemption_handoffs: &self.handoffs,
            partition_node_usage: &self.partition_node_usage,
            script_placement_default: self.script_placement_default,
        }
    }
}

/// Places `pending` on `state`, charging each start to `limits`, then stages in the
/// `stage_in` jobs still within their limits and publishes the plan and refusals. If the
/// scheduler panics, none of it can be trusted: the plan is cleared and it returns `None`.
pub(crate) fn plan_pass(
    cluster: &ClusterManager,
    scheduler: &mut BackfillScheduler,
    pending: &[spur_core::job::Job],
    state: &ClusterState<'_>,
    limits: &mut LimitAdmission<'_>,
    stage_in: &[spur_core::job::Job],
) -> Option<Vec<Assignment>> {
    plan_pass_with(
        cluster,
        scheduler,
        limits,
        stage_in,
        |scheduler, admission| scheduler.schedule_with(pending, state, Utc::now(), admission),
    )
}

/// [`plan_pass`] with the placement made by `place`.
pub(crate) fn plan_pass_with(
    cluster: &ClusterManager,
    scheduler: &mut BackfillScheduler,
    limits: &mut LimitAdmission<'_>,
    stage_in: &[spur_core::job::Job],
    place: impl FnOnce(&mut BackfillScheduler, &mut dyn StartAdmission) -> Vec<Assignment>,
) -> Option<Vec<Assignment>> {
    let placed =
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| place(scheduler, limits)));
    match placed {
        Ok(assignments) => {
            cluster.set_planned_reservations(scheduler.planned_starts());
            cluster.set_planned_job_starts(scheduler.planned_job_starts());
            cluster.stage_in_and_report_refusals(stage_in, limits);
            Some(assignments)
        }
        Err(e) => {
            error!(
                "scheduler panicked: {:?} — skipping cycle",
                e.downcast_ref::<String>()
                    .map(|s| s.as_str())
                    .or_else(|| e.downcast_ref::<&str>().copied())
                    .unwrap_or("unknown")
            );
            cluster.set_planned_reservations(HashMap::new());
            cluster.set_planned_job_starts(HashMap::new());
            scheduler.clear_outcomes();
            None
        }
    }
}

/// Names why each of `unscheduled` didn't start this pass. A job refused at start
/// keeps the limit that refused it.
pub(crate) fn report_unscheduled(
    cluster: &ClusterManager,
    unscheduled: &[&spur_core::job::Job],
    limits: &LimitAdmission<'_>,
    state: &ClusterState<'_>,
    scheduler: &BackfillScheduler,
) {
    let unplaced: Vec<_> = unscheduled
        .iter()
        .copied()
        .filter(|job| !limits.refused(job.job_id))
        .collect();
    cluster.update_pending_reasons(&unplaced, state);
    cluster.annotate_partition_cap_pending(&unplaced, scheduler.partition_cap_blocks());
    cluster.annotate_fabric_pending(&scheduler.fabric_unavailable_jobs());
}

/// A pass's `assignments` for `pending`, whose `borrowers` are its idle-fill candidates.
struct Placement<'a> {
    pending: &'a [spur_core::job::Job],
    assignments: &'a [Assignment],
    borrowers: &'a HashSet<spur_core::job::JobId>,
}

/// What the loop does with a pass's assignments after its unstarted jobs are handled.
pub(crate) enum DispatchDecision {
    /// Reclaim freed nodes: nothing is dispatched and the next pass replans.
    Reclaimed,
    /// Dispatch the assignments and forward `forward` to federated peers.
    Dispatch { forward: Vec<spur_core::job::Job> },
}

impl Placement<'_> {
    /// Reports why the unstarted jobs didn't start, then reclaims idle-fill capacity
    /// or preempts for them. A preemptor's eviction is charged to `limits` before the
    /// jobs to forward are chosen.
    async fn resolve_unstarted(
        &self,
        cluster: &Arc<ClusterManager>,
        view: &PassView,
        scheduler: &BackfillScheduler,
        limits: &mut LimitAdmission<'_>,
        reclaim_in_flight: &mut HashMap<spur_core::job::JobId, ReclaimInFlight>,
        interval_secs: u64,
    ) -> DispatchDecision {
        if self.assignments.len() == self.pending.len() {
            return DispatchDecision::Dispatch {
                forward: Vec::new(),
            };
        }
        // Borrowers retain their quota reason and can reclaim opportunistic work,
        // but have no claim on capacity through preemption or federation.
        let mut unscheduled: Vec<_> = self
            .pending
            .iter()
            .filter(|job| !self.borrowers.contains(&job.job_id))
            .filter(|job| !self.assignments.iter().any(|a| a.job_id == job.job_id))
            .collect();
        let state = view.state();
        if !unscheduled.is_empty() {
            report_unscheduled(cluster, &unscheduled, limits, &state, scheduler);
        }
        unscheduled.retain(|job| !view.fabric.requires_binding(job));
        let handoffs = without_released(&view.handoffs, scheduler.released_handoffs());
        let state = ClusterState {
            preemption_handoffs: &handoffs,
            ..state
        };
        // Reclaim runs before preemption, even when only borrowers are unplaced:
        // recovering lent capacity is preferable to evicting a job with a claim to it.
        let config = cluster.config();
        if config.scheduler.idle_fill_enabled {
            let reclaimers = reclaimers(
                self.pending,
                self.assignments,
                reclaim_in_flight,
                limits,
                &view.fabric,
            );
            if let Some(reclaim) = reclaim_for_unplaced(
                cluster,
                &reclaimers,
                self.borrowers,
                &state,
                &config.scheduler,
                self.assignments,
                &mut SearchBudget::default(),
                |job| limits.fits(job),
            )
            .await
            {
                // Cancel delivery precedes workload exit. Give the owner the kill
                // grace plus a scheduler tick before looking for another victim.
                let kill_wait = cluster.config().scheduler.effective_kill_wait_secs();
                for node in &reclaim.freed_nodes {
                    cluster.cool_down_node_for(node, Duration::from_secs(kill_wait as u64));
                }
                let settle = chrono::Duration::seconds(kill_wait as i64 + interval_secs as i64 + 1);
                let until = Utc::now() + settle;
                let reject_cooldown = config.controller.dispatch_reject_cooldown_secs;
                let cap = until + chrono::Duration::seconds(reject_cooldown as i64);
                reclaim_in_flight
                    .insert(reclaim.reclaimer, ReclaimInFlight::new(reclaim, until, cap));
                return DispatchDecision::Reclaimed;
            }
        }

        let mut forward = Vec::new();
        if !unscheduled.is_empty() {
            if let Some(preemptor) = try_preempt_with_handoffs(
                cluster,
                &state,
                &unscheduled,
                self.assignments,
                &cluster.config().scheduler,
                &mut SearchBudget::default(),
                |job| limits.fits(job),
            )
            .await
            {
                limits.record_eviction(preemptor);
            }
            if !cluster.config().federation.clusters.is_empty() {
                forward = federation_candidates(limits, &unscheduled);
            }
        }
        DispatchDecision::Dispatch { forward }
    }
}

/// The loop's placement of `pending` over the cluster's current state, asking
/// `admission` before each start; nothing is dispatched.
#[cfg(test)]
pub(crate) fn place(
    cluster: &ClusterManager,
    scheduler: &mut BackfillScheduler,
    pending: &[spur_core::job::Job],
    admission: &mut dyn spur_sched::traits::StartAdmission,
) -> Vec<Assignment> {
    let in_quota: Vec<_> = pending.iter().filter(|j| !j.idle_fill).cloned().collect();
    let view = PassView::read(cluster, &in_quota);
    scheduler.schedule_with(pending, &view.state(), Utc::now(), admission)
}

/// One pass as the loop runs it, up to dispatch.
#[cfg(test)]
pub(crate) struct TestPass<'a> {
    /// The in-quota jobs classification admitted, as classified, in placement order.
    pub(crate) pending: Vec<spur_core::job::Job>,
    /// The borrow candidates placed after them, stamped `idle_fill`.
    pub(crate) borrowers: Vec<spur_core::job::Job>,
    pub(crate) assignments: Vec<Assignment>,
    /// The limits after this pass's starts, refusals applied as pending reasons.
    pub(crate) limits: LimitAdmission<'a>,
    pub(crate) scheduler: BackfillScheduler,
    view: PassView,
}

#[cfg(test)]
impl TestPass<'_> {
    pub(crate) fn state(&self) -> ClusterState<'_> {
        self.view.state()
    }

    pub(crate) fn admitted(&self) -> Vec<spur_core::job::JobId> {
        self.pending.iter().map(|job| job.job_id).collect()
    }

    pub(crate) fn borrowed(&self) -> Vec<spur_core::job::JobId> {
        self.borrowers.iter().map(|job| job.job_id).collect()
    }

    pub(crate) fn started(&self) -> Vec<spur_core::job::JobId> {
        self.assignments.iter().map(|a| a.job_id).collect()
    }

    pub(crate) fn unstarted(&self) -> Vec<&spur_core::job::Job> {
        self.pending
            .iter()
            .filter(|job| !self.assignments.iter().any(|a| a.job_id == job.job_id))
            .collect()
    }
}

#[cfg(test)]
pub(crate) fn test_pass(cluster: &ClusterManager) -> TestPass<'_> {
    test_pass_with_reclaims(cluster, &mut HashMap::new(), Utc::now())
}

/// [`test_pass`] with `in_flight` held as the loop holds it at `now`.
#[cfg(test)]
pub(crate) fn test_pass_with_reclaims<'a>(
    cluster: &'a ClusterManager,
    in_flight: &mut HashMap<spur_core::job::JobId, ReclaimInFlight>,
    now: DateTime<Utc>,
) -> TestPass<'a> {
    let ClassifiedPass {
        jobs: mut pending,
        mut idle_fill_candidates,
        mut limits,
        stage_in,
    } = cluster.apply_classification(cluster.classify_pending_jobs());
    hold_for_reclaims_in_flight(
        in_flight,
        now,
        &mut pending,
        &mut idle_fill_candidates,
        |job| cluster.resolve_qos(job),
        |id| job_is_pending(cluster, id),
    );
    let in_quota = pending.len();
    let view = PassView::read(cluster, &pending);
    pending.extend(idle_fill_candidates.into_iter().map(|mut job| {
        job.idle_fill = true;
        job
    }));
    let mut scheduler =
        BackfillScheduler::new(cluster.config().scheduler.max_jobs_per_cycle as usize);
    let assignments = plan_pass(
        cluster,
        &mut scheduler,
        &pending,
        &view.state(),
        &mut limits,
        &stage_in,
    )
    .expect("the scheduler panicked");
    let borrowers = pending.split_off(in_quota);
    TestPass {
        pending,
        borrowers,
        assignments,
        limits,
        scheduler,
        view,
    }
}

#[cfg(test)]
impl TestPass<'_> {
    /// The loop's decision after this pass, with no reclaim in flight.
    pub(crate) async fn after_placement(
        &mut self,
        cluster: &Arc<ClusterManager>,
    ) -> DispatchDecision {
        let pending: Vec<_> = self
            .pending
            .iter()
            .chain(&self.borrowers)
            .cloned()
            .collect();
        let borrowers = self.borrowed().into_iter().collect();
        Placement {
            pending: &pending,
            assignments: &self.assignments,
            borrowers: &borrowers,
        }
        .resolve_unstarted(
            cluster,
            &self.view,
            &self.scheduler,
            &mut self.limits,
            &mut HashMap::new(),
            cluster.config().scheduler.interval_secs.max(1) as u64,
        )
        .await
    }
}

/// Real per-node "free again at" times derived from running jobs, so backfill
/// doesn't fall back to a flat placeholder for every busy node.
pub(crate) fn running_jobs_busy_until(cluster: &ClusterManager) -> HashMap<String, DateTime<Utc>> {
    let running = cluster.get_jobs(&JobFilter {
        states: &[
            spur_core::job::JobState::Running,
            spur_core::job::JobState::Completing,
        ],
        ..Default::default()
    });
    let scheduler = &cluster.config().scheduler;
    busy_until_from_running_jobs(
        &running,
        scheduler.complete_wait_secs,
        scheduler.effective_kill_wait_secs(),
        scheduler.effective_timeout_kill_wait_secs(),
    )
}

/// Slack past a grace deadline's kill wait before backfill counts the nodes free.
const BUSY_UNTIL_MARGIN_SECS: i64 = 5;

/// The waits that bound how long a stopping job keeps its nodes.
#[derive(Clone, Copy, Debug)]
struct ReleaseWaits {
    complete_wait_secs: u32,
    kill_wait_secs: u32,
    timeout_kill_wait_secs: u32,
}

impl ReleaseWaits {
    fn of(scheduler: &spur_core::config::SchedulerConfig) -> Self {
        Self {
            complete_wait_secs: scheduler.complete_wait_secs,
            kill_wait_secs: scheduler.effective_kill_wait_secs(),
            timeout_kill_wait_secs: scheduler.effective_timeout_kill_wait_secs(),
        }
    }
}

/// Pure core of [`running_jobs_busy_until`], split out so it's testable
/// without a full `ClusterManager` harness.
fn busy_until_from_running_jobs(
    running: &[spur_core::job::Job],
    complete_wait_secs: u32,
    kill_wait_secs: u32,
    timeout_kill_wait_secs: u32,
) -> HashMap<String, DateTime<Utc>> {
    let waits = ReleaseWaits {
        complete_wait_secs,
        kill_wait_secs,
        timeout_kill_wait_secs,
    };
    let now = Utc::now();
    let mut busy_until: HashMap<String, DateTime<Utc>> = HashMap::new();
    for job in running {
        let end = job_expected_end(job, now, waits);
        for node in job.held_nodes() {
            busy_until
                .entry(node)
                .and_modify(|e| *e = (*e).max(end))
                .or_insert(end);
        }
    }
    busy_until
}

/// When a running job is expected to release its nodes. Never before `now`.
fn job_expected_end(
    job: &spur_core::job::Job,
    now: DateTime<Utc>,
    waits: ReleaseWaits,
) -> DateTime<Utc> {
    use spur_sched::UNLIMITED_JOB_DURATION as UNLIMITED_FALLBACK;

    let far_future = now + UNLIMITED_FALLBACK;
    // A job tearing down is bounded by the completing timeout, not by its
    // own time limit — an unlimited one would otherwise read as a year out.
    if job.state == spur_core::job::JobState::Completing {
        let since = job.end_time.unwrap_or(now);
        return since
            .checked_add_signed(chrono::Duration::seconds(waits.complete_wait_secs as i64))
            .unwrap_or(far_future)
            .max(now);
    }
    let start = job.start_time.unwrap_or(now);
    let mut suspended = job.suspended_secs;
    if let Some(since) = job.suspended_at {
        suspended = suspended.saturating_add((now - since).num_seconds().max(0));
    }
    // Saturating i64 math, clamped once at the end: avoids the panicking
    // Duration + Duration path (a huge suspended_secs alone can overflow it).
    let time_limit_secs = job
        .spec
        .time_limit
        .map(|d| d.num_seconds())
        .unwrap_or(UNLIMITED_FALLBACK.num_seconds());
    let slack_secs = time_limit_secs
        .saturating_add(suspended)
        .saturating_add(waits.timeout_kill_wait_secs as i64)
        .min(UNLIMITED_FALLBACK.num_seconds());
    // A long-unbounded job outliving UNLIMITED_FALLBACK would otherwise
    // compute an `end` already in the past, producing a backwards interval.
    let mut end = start
        .checked_add_signed(chrono::Duration::seconds(slack_secs))
        .unwrap_or(far_future);
    // A job in its grace is killed at the deadline, so its nodes free by then
    // even when its time limit is further out.
    if let Some(pending) = job.preempt_grace() {
        let free_after_kill = pending
            .deadline
            .checked_add_signed(chrono::Duration::seconds(
                waits.kill_wait_secs as i64 + BUSY_UNTIL_MARGIN_SECS,
            ))
            .unwrap_or(far_future);
        end = end.min(free_after_kill);
    }
    end.max(now)
}

/// What each capped partition's running jobs hold per node, so backfill can
/// keep new placements within `max_tres_per_node`.
pub(crate) fn running_partition_usage(cluster: &ClusterManager) -> PartitionNodeUsage {
    let partitions = cluster.get_partitions();
    if !partitions.iter().any(is_capped) {
        return PartitionNodeUsage::new();
    }
    let waits = ReleaseWaits::of(&cluster.config().scheduler);
    cluster
        .with_jobs(|jobs| partition_usage_from_jobs(jobs.values(), &partitions, Utc::now(), waits))
}

/// What each capped partition's jobs hold on each node at `now`, as backfill
/// sees it, for callers already holding the job map.
pub(crate) fn partition_usage_at<'a>(
    jobs: impl IntoIterator<Item = &'a spur_core::job::Job>,
    partitions: &[spur_core::partition::Partition],
    scheduler: &spur_core::config::SchedulerConfig,
    now: DateTime<Utc>,
) -> HashMap<String, HashMap<String, TresCharge>> {
    if !partitions.iter().any(is_capped) {
        return HashMap::new();
    }
    let usage = partition_usage_from_jobs(jobs, partitions, now, ReleaseWaits::of(scheduler));
    usage
        .into_iter()
        .map(|(partition, by_node)| {
            let held = by_node.into_iter().map(|(node, running)| {
                let mut total = TresCharge::default();
                for charge in running.iter().filter(|c| c.until > now) {
                    total.add(&charge.tres);
                }
                (node, total)
            });
            (partition, held.collect())
        })
        .collect()
}

/// Pure core of [`running_partition_usage`]. Idle-fill and suspended runs hold real cores,
/// so they keep charging; a node the job already finished on was released and stops.
fn partition_usage_from_jobs<'a>(
    jobs: impl IntoIterator<Item = &'a spur_core::job::Job>,
    partitions: &[spur_core::partition::Partition],
    now: DateTime<Utc>,
    waits: ReleaseWaits,
) -> PartitionNodeUsage {
    let mut usage = PartitionNodeUsage::new();
    for job in jobs.into_iter().filter(|j| j.holds_allocation()) {
        let Some(partition) = charged_partition(job, partitions).filter(|p| is_capped(p)) else {
            continue;
        };
        // A run overdue to exit still holds its cores, so its charge must not
        // end at `now` and vanish from the cap.
        let until = job_expected_end(job, now, waits)
            .max(now + chrono::Duration::seconds(BUSY_UNTIL_MARGIN_SECS));
        let typed_gpu = job_typed_gpu(job);
        let by_node = usage.entry(partition.name.clone()).or_default();
        for (node, alloc) in job.held_allocations() {
            by_node
                .entry(node.clone())
                .or_default()
                .push(RunningCharge {
                    job_id: job.job_id,
                    tres: TresCharge::from_allocation(alloc, typed_gpu.as_deref()),
                    until,
                });
        }
    }
    usage
}

/// Partition a running job is charged to: the one recorded at start, or for
/// a run started before that was recorded, its highest-tier requested one.
pub(crate) fn charged_partition<'a>(
    job: &spur_core::job::Job,
    partitions: &'a [spur_core::partition::Partition],
) -> Option<&'a spur_core::partition::Partition> {
    if let Some(name) = job.effective_partition.as_deref() {
        return partitions.iter().find(|p| p.name == name);
    }
    candidate_partitions(job, partitions)
        .into_iter()
        .min_by_key(|p| (std::cmp::Reverse(p.priority_tier), p.name.as_str()))
}

/// Resolve the effective PreemptMode for a job: an explicit QOS mode (including
/// `Off`) wins outright; unset falls back to the most aggressive matched
/// partition. See `qos_preempt_override`.
fn job_preempt_mode(
    job: &spur_core::job::Job,
    partitions: &[spur_core::partition::Partition],
    qos: &spur_core::accounting::Qos,
) -> spur_core::partition::PreemptMode {
    use spur_core::partition::PreemptMode;

    if let Some(mode) = spur_core::qos::qos_preempt_override(qos) {
        return mode;
    }

    spur_core::partition::matched_partitions(job.spec.partition.as_deref(), partitions)
        .into_iter()
        .filter_map(|p| p.preempt_mode)
        .max_by_key(|m| m.aggressiveness())
        .unwrap_or(PreemptMode::Off)
}

/// Within one self-listing QOS rank can never separate two jobs, so submit order
/// decides; being immutable across a requeue, it cannot cycle.
fn qos_preempt_allowed(
    pending: &spur_core::job::Job,
    pending_qos: &spur_core::accounting::Qos,
    victim: &spur_core::job::Job,
    victim_qos: &spur_core::accounting::Qos,
) -> bool {
    if !pending_qos.preempt.contains(&victim_qos.name) {
        return false;
    }
    if pending_qos.name != victim_qos.name {
        return pending_qos.priority > victim_qos.priority;
    }
    pending.submit_time > victim.submit_time
}

fn qos_priority_preemption_enabled(sched: &spur_core::config::SchedulerConfig) -> bool {
    sched.preempt_type == spur_core::partition::PreemptType::QosPriority
}

/// Effective preempt-exempt seconds for a running job: QOS > partition > global.
/// When the job spans multiple partitions, the maximum partition override wins
/// (most protective), consistent with how `job_preempt_mode` uses the most
/// aggressive mode across partitions.
fn effective_exempt_secs(
    job: &spur_core::job::Job,
    partitions: &[spur_core::partition::Partition],
    qos: &spur_core::accounting::Qos,
    sched: &spur_core::config::SchedulerConfig,
) -> u32 {
    if let Some(t) = qos.limits.preempt_exempt_time {
        return t;
    }
    spur_core::partition::matched_partitions(job.spec.partition.as_deref(), partitions)
        .into_iter()
        .filter_map(|p| p.preempt_exempt_time)
        .max()
        .unwrap_or(sched.preempt_exempt_time)
}

/// The requested partitions that host the job's allocated nodes, i.e. the ones it
/// runs in. Placement is per node, so a `--partition=a,b` job records no single
/// partition; one named partition needs no lookup.
fn partitions_running<'a>(
    job: &spur_core::job::Job,
    partitions: &'a [spur_core::partition::Partition],
    nodes: &[Node],
) -> Vec<&'a spur_core::partition::Partition> {
    let requested =
        spur_core::partition::matched_partitions(job.spec.partition.as_deref(), partitions);
    if requested.len() <= 1 {
        return requested;
    }
    let hosts = |partition: &spur_core::partition::Partition| {
        job.allocated_nodes.iter().any(|name| {
            nodes
                .iter()
                .any(|n| &n.name == name && n.partitions.contains(&partition.name))
        })
    };
    requested.into_iter().filter(|p| hosts(p)).collect()
}

/// Configured preemption grace for a running job: the QOS value if set (so an
/// explicit 0 disables a partition's grace), else the highest value among the
/// partitions it runs in, else 0.
fn effective_grace_time(
    job: &spur_core::job::Job,
    partitions: &[spur_core::partition::Partition],
    nodes: &[Node],
    qos: &spur_core::accounting::Qos,
) -> u32 {
    if let Some(t) = qos.limits.grace_time {
        return t;
    }
    partitions_running(job, partitions, nodes)
        .into_iter()
        .filter_map(|p| p.grace_time)
        .max()
        .unwrap_or(0)
}

/// Preempt running jobs to make room for pending ones. Only runs under
/// `preempt_type = qos_priority`; eligibility and mode resolution follow the
/// decision table in the admin guide. Victim selection proves the eviction
/// would actually place the pending job; a non-`gone` failure mid-set leaves
/// the already-evicted victims evicted with the pending job still unplaced.
#[cfg(test)]
pub(crate) async fn try_preempt(
    cluster: &Arc<ClusterManager>,
    partitions: &[spur_core::partition::Partition],
    cluster_nodes: &[spur_core::node::Node],
    unscheduled: &[&spur_core::job::Job],
    sched: &spur_core::config::SchedulerConfig,
) {
    try_preempt_beside(cluster, partitions, cluster_nodes, unscheduled, &[], sched).await;
}

/// `try_preempt` in a pass that has already assigned `assigned`.
#[cfg(test)]
pub(crate) async fn try_preempt_beside(
    cluster: &Arc<ClusterManager>,
    partitions: &[spur_core::partition::Partition],
    cluster_nodes: &[spur_core::node::Node],
    unscheduled: &[&spur_core::job::Job],
    assigned: &[Assignment],
    sched: &spur_core::config::SchedulerConfig,
) {
    let reservations = cluster.get_reservations();
    let handoffs =
        cluster.preemption_handoffs(&cluster.pending_jobs(), cluster_nodes, &reservations);
    let usage = running_partition_usage(cluster);
    let state = ClusterState {
        nodes: cluster_nodes,
        partitions,
        reservations: &reservations,
        topologies: &spur_core::topology::TopologySet::default(),
        fabric: None,
        busy_until: &HashMap::new(),
        preemption_handoffs: &handoffs,
        partition_node_usage: &usage,
        script_placement_default: Default::default(),
    };
    try_preempt_with_handoffs(
        cluster,
        &state,
        unscheduled,
        assigned,
        sched,
        &mut SearchBudget::default(),
        |_| true,
    )
    .await;
}

/// Idle-fill reclaim for `unplaced` over the cluster's current state, as the loop runs it.
#[cfg(test)]
pub(crate) async fn reclaim_for(
    cluster: &Arc<ClusterManager>,
    unplaced: &[&spur_core::job::Job],
) -> Vec<String> {
    let nodes = cluster.get_nodes();
    let partitions = cluster.get_partitions();
    let reservations = cluster.get_reservations();
    let usage = running_partition_usage(cluster);
    let state = ClusterState {
        nodes: &nodes,
        partitions: &partitions,
        reservations: &reservations,
        topologies: &spur_core::topology::TopologySet::default(),
        fabric: None,
        busy_until: &HashMap::new(),
        preemption_handoffs: &HashMap::new(),
        partition_node_usage: &usage,
        script_placement_default: Default::default(),
    };
    let mut sched = cluster.config().scheduler.clone();
    sched.idle_fill_exempt_secs = 0;
    reclaim_for_unplaced(
        cluster,
        unplaced,
        &HashSet::new(),
        &state,
        &sched,
        &[],
        &mut SearchBudget::default(),
        |_| true,
    )
    .await
    .map(|reclaim| reclaim.freed_nodes)
    .unwrap_or_default()
}

/// The victim search over a given pass state, as the scheduler loop runs it.
#[cfg(test)]
pub(crate) async fn try_preempt_in(
    cluster: &Arc<ClusterManager>,
    state: &ClusterState<'_>,
    unscheduled: &[&spur_core::job::Job],
    assigned: &[Assignment],
) {
    let sched = cluster.config().scheduler.clone();
    try_preempt_with_handoffs(
        cluster,
        state,
        unscheduled,
        assigned,
        &sched,
        &mut SearchBudget::default(),
        |_| true,
    )
    .await;
}

/// Preempt running jobs so a pending one can be placed (`preempt_type = qos_priority` only).
/// A non-`gone` failure mid-set leaves the already-evicted victims evicted, job still unplaced.
/// Only a job that `fits` its limits evicts anyone. Returns the job that evicted.
async fn try_preempt_with_handoffs<'j>(
    cluster: &Arc<ClusterManager>,
    state: &ClusterState<'_>,
    unscheduled: &[&'j spur_core::job::Job],
    assigned: &[Assignment],
    sched: &spur_core::config::SchedulerConfig,
    budget: &mut SearchBudget,
    fits: impl Fn(&spur_core::job::Job) -> bool,
) -> Option<&'j spur_core::job::Job> {
    use spur_core::job::JobState;
    use spur_core::partition::{Partition, PreemptMode, PreemptType};
    use spur_core::reservation::job_runs_in_active_reservation;

    if !qos_priority_preemption_enabled(sched) {
        return None;
    }

    let now = chrono::Utc::now();
    let partitions = state.partitions;
    // The pass's own node view: a node on dispatch cooldown would prove a refused placement.
    let cluster_nodes = state.nodes;
    let reservations = state.reservations;

    // Only the reservation tier check reads this, so pick the highest tier.
    let partition_for = |job: &spur_core::job::Job| -> Option<&Partition> {
        spur_core::partition::matched_partitions(job.spec.partition.as_deref(), partitions)
            .into_iter()
            .max_by_key(|partition| partition.priority_tier)
    };

    let Some(snapshot) = PreemptionSnapshot::capture(cluster, state, assigned, now, budget) else {
        warn!("preemption snapshot deferred: input limit, work limit, or inconsistent allocation records");
        return None;
    };
    let snapshot_state = snapshot.state(state);
    let state = &snapshot_state;
    let holders = &snapshot.holders;
    let mut running: Vec<_> = holders
        .iter()
        .filter(|j| j.state == JobState::Running && j.preempt_grace().is_none())
        .collect();
    // Ranking and eviction must use the same resolved QOS policy.
    let running_qos: std::collections::HashMap<spur_core::job::JobId, spur_core::accounting::Qos> =
        running
            .iter()
            .map(|j| (j.job_id, cluster.resolve_qos(j)))
            .collect();
    // Snapshot holders come from a HashMap; stable ordering breaks eligibility ties.
    running.sort_by_key(|j| (running_qos[&j.job_id].priority, j.job_id));
    // Lets the satisfiability search spend the lowest-QOS-priority victims
    // first; eligibility already proved each candidate a legal victim, so
    // only QOS rank (not fair-share-inflated job priority) should break ties.
    let victim_cost: HashMap<spur_core::job::JobId, i32> = running_qos
        .iter()
        .map(|(id, qos)| (*id, qos.priority))
        .collect();
    let victim_keys = &sched.preempt_victim_order;
    let facts = (!victim_keys.is_empty()).then(|| victim_facts(holders, now));

    // Pending job's QOS is resolved once per pending job; used for the
    // QosPriority hierarchy check.
    let pending_qos_map: std::collections::HashMap<
        spur_core::job::JobId,
        spur_core::accounting::Qos,
    > = unscheduled
        .iter()
        .map(|j| (j.job_id, cluster.resolve_qos(j)))
        .collect();

    // Victims of an earlier tick that are still tearing down or running out their
    // grace. Their nodes stay allocated until each agent reports, so their
    // preemptor must not kill again.
    let draining_victims: Vec<_> = holders
        .iter()
        .filter(|j| preemptor_awaiting_release(j).is_some())
        .collect();

    for pending in unscheduled {
        let preemptor = *pending;
        let Some(prepared) = spur_sched::immediate::PlacementRequest::new(pending, state, budget)
        else {
            warn!(
                job_id = pending.job_id,
                "preemption request deferred: unsupported input or search limit"
            );
            continue;
        };
        let pending = prepared.job();
        // Scoped to the nodes this job could actually use: a victim wedged
        // elsewhere must not block preemption across the whole cluster.
        let mut waiting_on_release = false;
        for victim in &draining_victims {
            if preemptor_awaiting_release(victim) != Some(pending.job_id) {
                continue;
            }
            let overlaps = prepared.scope().overlaps(victim, budget)?;
            if overlaps {
                waiting_on_release = true;
                break;
            }
        }
        if !waiting_on_release {
            waiting_on_release = awaits_cluster_teardown(
                &snapshot.tearing_down,
                pending.job_id,
                |_| Some(prepared.scope()),
                budget,
            )?;
        }
        if waiting_on_release {
            continue;
        }
        let Some(pending_part) = partition_for(pending) else {
            continue;
        };
        let pending_tier = pending_part.priority_tier;
        let pending_qos = &pending_qos_map[&pending.job_id];

        // Merely permitted, not chosen: which of these actually go is decided
        // below, by whether their removal would place the job.
        let mut eligible: Vec<(&spur_core::job::Job, PreemptMode)> = Vec::new();
        for candidate in &running {
            let overlaps = prepared.scope().overlaps(candidate, budget)?;
            if !overlaps {
                continue;
            }

            if job_runs_in_active_reservation(candidate, reservations, now) {
                let candidate_tier = partition_for(candidate)
                    .map(|p| p.priority_tier)
                    .unwrap_or(1);
                if pending_tier <= candidate_tier {
                    continue;
                }
            }

            // QOS hierarchy: pending job may only preempt candidate when the
            // pending QOS explicitly lists the candidate's QOS in its allow-list.
            let candidate_qos = &running_qos[&candidate.job_id];
            if !qos_preempt_allowed(pending, pending_qos, candidate, candidate_qos) {
                continue;
            }

            // Exempt time: skip candidates that haven't been running long enough.
            // A missing start_time is treated as immediately preemptable — we
            // can't know when it started, so we don't grant extra protection.
            let exempt_secs = effective_exempt_secs(candidate, partitions, candidate_qos, sched);
            if exempt_secs > 0 {
                if let Some(started_at) = candidate.start_time {
                    let running_for = (now - started_at).num_seconds().max(0) as u32;
                    if running_for < exempt_secs {
                        continue;
                    }
                }
            }

            let mode = job_preempt_mode(candidate, partitions, candidate_qos);
            if matches!(mode, PreemptMode::Off | PreemptMode::Suspend) {
                continue;
            }
            eligible.push((candidate, mode));
        }
        // Evicting for a job its limits would refuse at start preempts its victims for nothing.
        if eligible.is_empty() || !fits(preemptor) {
            continue;
        }

        let pool_ids = eligible.iter().map(|(job, _)| job.job_id).collect();
        let Some(victims) = satisfiable_victim_set(
            pending,
            &VictimPool {
                evictable: &pool_ids,
                holders,
                priority: &victim_cost,
                max_priority: None,
                order: facts
                    .as_ref()
                    .map(|facts| VictimOrder::new(victim_keys, facts, pending.job_id)),
            },
            state,
            now,
            budget,
        )
        .unwrap_or_else(|_| {
            warn!(
                job_id = pending.job_id,
                work_left = budget.work_left,
                calls_left = budget.calls_left,
                "preemption selection deferred: input or search limit"
            );
            None
        }) else {
            continue;
        };

        let preempt_qos = if sched.preempt_type == PreemptType::QosPriority {
            Some(pending_qos.name.clone())
        } else {
            None
        };
        let observation_id = cluster.next_preemption_observation(pending.job_id);
        let mut preempted = false;
        let mut evicted_so_far = Vec::new();
        for (candidate, mode) in eligible.iter().filter(|(j, _)| victims.contains(&j.job_id)) {
            let candidate_qos = &running_qos[&candidate.job_id];
            info!(
                preempted_job = candidate.job_id,
                preempted_qos = %candidate_qos.name,
                preempted_qos_priority = candidate_qos.priority,
                pending_job = pending.job_id,
                pending_qos = %pending_qos.name,
                pending_qos_priority = pending_qos.priority,
                mode = ?mode,
                "preempting job"
            );
            let grace_secs = victim_grace_secs(
                candidate,
                *mode,
                effective_grace_time(candidate, partitions, cluster_nodes, candidate_qos),
                cluster_nodes,
                now,
            );
            let outcome = if grace_secs > 0 {
                let grace = PreemptionGrace {
                    preemptor: pending.job_id,
                    observation_id: Some(observation_id),
                    preempt_qos: preempt_qos.clone(),
                    mode: *mode,
                    secs: grace_secs,
                    now,
                };
                start_preemption_grace(cluster, candidate, grace).await
            } else {
                preempt_victim_now(
                    cluster,
                    candidate,
                    *mode,
                    pending.job_id,
                    preempt_qos.clone(),
                    Some(observation_id),
                )
                .await
                .map(|()| PreemptStart::Started)
            };
            match victim_step(cluster, candidate.job_id, outcome) {
                VictimStep::Preempted => {
                    preempted = true;
                    evicted_so_far.push(candidate.job_id);
                }
                VictimStep::Skip => {}
                VictimStep::Abandon => {
                    error!(
                        job_id = candidate.job_id,
                        already_evicted = ?evicted_so_far,
                        "failed to preempt job, abandoning the rest of its victim set"
                    );
                    break;
                }
            }
        }
        if preempted {
            // Rebuild after a real mutation before promising capacity to another job.
            return Some(preemptor);
        }
    }
    None
}

/// How the victim loop proceeds after one victim's preemption attempt.
#[derive(Debug, PartialEq, Eq)]
enum VictimStep {
    Preempted,
    /// The victim needs nothing from this pass; the rest of the set still applies.
    Skip,
    Abandon,
}

/// Whether a victim was preempted, or its run had already ended or been replaced.
#[derive(Debug, PartialEq, Eq)]
enum PreemptStart {
    Started,
    Superseded,
}

fn victim_step(
    cluster: &ClusterManager,
    victim_id: spur_core::job::JobId,
    outcome: anyhow::Result<PreemptStart>,
) -> VictimStep {
    match outcome {
        Ok(PreemptStart::Started) => VictimStep::Preempted,
        Ok(PreemptStart::Superseded) => {
            warn!(
                job_id = victim_id,
                "victim's run was replaced or already warned — skipping it"
            );
            VictimStep::Skip
        }
        Err(e) => {
            // A victim gone since the snapshot already released its node, so
            // the set still holds. Any other failure leaves it held.
            let gone = cluster
                .get_job(victim_id)
                .is_none_or(|j| j.state != spur_core::job::JobState::Running);
            if !gone {
                return VictimStep::Abandon;
            }
            warn!(job_id = victim_id, error = %e, "failed to preempt job already gone");
            VictimStep::Skip
        }
    }
}

/// SIGCONT first so a stopped step can run its handler, then SIGTERM as the warning.
const PREEMPT_WARNING_SIGNALS: [i32; 2] = [Signal::SIGCONT as i32, Signal::SIGTERM as i32];

/// The grace a victim is allowed: its resolved `GraceTime` (QOS, else partition),
/// capped so it never outlives the time limit. No time limit means no cap.
fn effective_grace_secs(grace_time: u32, job: &spur_core::job::Job, now: DateTime<Utc>) -> u32 {
    let (Some(time_limit), Some(start_time)) = (job.spec.time_limit, job.start_time) else {
        return grace_time;
    };
    let remaining = (job.effective_deadline(start_time, time_limit) - now).num_seconds();
    grace_time.min(u32::try_from(remaining.max(0)).unwrap_or(u32::MAX))
}

/// Whether a victim can be warned and left running: not suspend, and every
/// node it holds is a native agent that takes `SignalJob`. Anything else is
/// preempted at once, as before.
fn grace_eligible(
    job: &spur_core::job::Job,
    mode: spur_core::partition::PreemptMode,
    nodes: &[Node],
) -> bool {
    if mode == spur_core::partition::PreemptMode::Suspend {
        return false;
    }
    job.allocated_nodes.iter().all(|name| {
        let Some(node) = nodes.iter().find(|n| &n.name == name) else {
            warn!(job_id = job.job_id, node = %name, "node unknown — preempting without a grace period");
            return false;
        };
        if matches!(node.source, NodeSource::Kubernetes { .. }) {
            return false;
        }
        let capable = node.supports(spur_core::node::CAP_SIGNAL_JOB);
        if !capable {
            warn!(
                job_id = job.job_id,
                node = %name,
                "agent cannot take SignalJob — preempting without a grace period"
            );
        }
        capable
    })
}

/// Seconds of grace to give a victim, `0` meaning preempt it now.
fn victim_grace_secs(
    victim: &spur_core::job::Job,
    mode: spur_core::partition::PreemptMode,
    grace_time: u32,
    nodes: &[Node],
    now: DateTime<Utc>,
) -> u32 {
    let secs = effective_grace_secs(grace_time, victim, now);
    if secs == 0 || !grace_eligible(victim, mode, nodes) {
        return 0;
    }
    secs
}

async fn preempt_victim_now(
    cluster: &Arc<ClusterManager>,
    victim: &spur_core::job::Job,
    mode: spur_core::partition::PreemptMode,
    preemptor: spur_core::job::JobId,
    preempt_qos: Option<String>,
    observation_id: Option<u64>,
) -> anyhow::Result<()> {
    use crate::cluster::PreemptOutcome;

    match cluster.preempt_job_for_observation(
        victim.job_id,
        victim.run_attempt,
        mode,
        preemptor,
        preempt_qos,
        observation_id,
    ) {
        Ok(PreemptOutcome::Killed) => {
            // Signal 0 = graceful cancel (SIGTERM then SIGKILL). Nodes that
            // already reported during a grace have nothing left to stop.
            send_cancel_to_nodes(
                cluster,
                victim.job_id,
                victim.run_attempt,
                &victim.held_nodes(),
                0,
            )
            .await;
            Ok(())
        }
        Ok(PreemptOutcome::Suspended) => {
            send_suspend_to_agents(cluster, victim, false).await;
            Ok(())
        }
        Err(e) => {
            let follow_up = if mode == spur_core::partition::PreemptMode::Suspend {
                VictimFollowUp::Suspend(Box::new(victim.clone()))
            } else {
                VictimFollowUp::Cancel {
                    job_id: victim.job_id,
                    run_attempt: victim.run_attempt,
                    nodes: victim.held_nodes(),
                }
            };
            follow_late_preemption(cluster, &e, follow_up);
            Err(e)
        }
    }
}

/// What a grace commits the victim to, fixed when the warning goes out.
struct PreemptionGrace {
    observation_id: Option<u64>,
    preemptor: spur_core::job::JobId,
    preempt_qos: Option<String>,
    mode: spur_core::partition::PreemptMode,
    secs: u32,
    now: DateTime<Utc>,
}

/// Warns `victim` instead of ending it: records the deadline in the Raft log
/// and signals its steps. The victim keeps running and keeps its nodes; the
/// preemption itself is finalized at the deadline.
async fn start_preemption_grace(
    cluster: &Arc<ClusterManager>,
    victim: &spur_core::job::Job,
    grace: PreemptionGrace,
) -> anyhow::Result<PreemptStart> {
    let deadline = grace.now + chrono::Duration::seconds(i64::from(grace.secs));
    let pending = spur_core::job::PreemptPending {
        preemption_claim: Some(
            cluster.preemption_claim(
                victim,
                grace
                    .observation_id
                    .unwrap_or_else(|| cluster.next_preemption_observation(grace.preemptor)),
            ),
        ),
        signaled_at: grace.now,
        deadline,
        preempted_by: grace.preemptor,
        preempt_qos: grace.preempt_qos.clone(),
        mode: grace.mode,
        run_attempt: victim.run_attempt,
        requeue_hold_secs: u32::try_from(cluster.requeue_hold_secs()).unwrap_or(u32::MAX),
    };
    let applied = match cluster.signal_preemption(pending, victim.job_id) {
        Ok(applied) => applied,
        Err(e) => {
            follow_late_preemption(
                cluster,
                &e,
                VictimFollowUp::Warn {
                    job_id: victim.job_id,
                    run_attempt: victim.run_attempt,
                    nodes: victim.allocated_nodes.clone(),
                },
            );
            return Err(e);
        }
    };
    // The run ended or was replaced since the snapshot: warning it now would
    // signal a different run than the one chosen as victim.
    if !applied {
        return Ok(PreemptStart::Superseded);
    }
    info!(
        preempted_job = victim.job_id,
        pending_job = grace.preemptor,
        pending_qos = ?grace.preempt_qos,
        %deadline,
        "preemption grace period started"
    );
    send_preemption_warning(
        cluster,
        victim.job_id,
        victim.run_attempt,
        &victim.allocated_nodes,
    )
    .await;
    Ok(PreemptStart::Started)
}

/// Ends the preemption of every job whose grace period is over, exactly as an
/// immediate preemption would have, using the mode and provenance recorded when
/// the victim was warned.
async fn finalize_expired_graces(cluster: &Arc<ClusterManager>, now: DateTime<Utc>) {
    for job in &cluster.jobs_past_grace_deadline(now) {
        finalize_running_grace(cluster, job).await;
    }
}

async fn finalize_running_grace(cluster: &Arc<ClusterManager>, job: &spur_core::job::Job) {
    let Some(pending) = job.preempt_grace() else {
        return;
    };
    info!(
        job_id = job.job_id,
        preempted_by = pending.preempted_by,
        mode = ?pending.mode,
        "preemption grace period over — preempting"
    );
    if let Err(e) = preempt_victim_now(
        cluster,
        job,
        pending.mode,
        pending.preempted_by,
        pending.preempt_qos.clone(),
        pending
            .preemption_claim
            .as_ref()
            .map(|claim| claim.observation_id),
    )
    .await
    {
        warn!(job_id = job.job_id, error = %e, "failed to preempt job at the end of its grace period");
    }
}

/// Warns the victim's `srun` steps, never the batch script.
async fn send_preemption_warning(
    cluster: &Arc<ClusterManager>,
    job_id: spur_core::job::JobId,
    run_attempt: u32,
    nodes: &[String],
) {
    send_signal_to_nodes(
        cluster,
        job_id,
        run_attempt,
        nodes,
        &PREEMPT_WARNING_SIGNALS,
        SignalTarget::Steps,
    )
    .await;
}

/// A borrowed run that reclaim is permitted to evict, and the nodes it holds.
struct ReclaimableRun {
    job_id: spur_core::job::JobId,
    run_attempt: u32,
    nodes: Vec<String>,
    /// The QOS priority, which is what the design means by standing within the
    /// opportunistic tier. Deliberately not `Job::priority`: that is
    /// `base * fair_share * age_factor * partition_tier`, so a long-waiting burst
    /// job would outrank a high-priority borrowed run purely for having queued
    /// longer. A burst QOS sits at a large negative delta by construction, so QOS
    /// priority sorts it ahead of stamped idle-fill without special-casing.
    priority: i32,
}

/// The minimum time a borrowed job runs before it may be reclaimed.
///
/// `preempt_exempt_time` is deliberately not reused: it resolves through the QOS,
/// then the most protective matched partition, then a cluster fallback, and is
/// unbounded — so an ordinary cluster-wide hour would make every borrowed job
/// unreclaimable for an hour, leaving a job with a real claim waiting for capacity
/// that was lent away. Worse, a user can raise their own window with
/// `--partition=fast,protected`, since the maximum across matched partitions wins,
/// and that needs no privilege (D10).
///
/// The window doubles per eviction. The anti-thrash hold elsewhere is five seconds
/// at defaults — exactly the agent's SIGTERM-to-SIGKILL grace — so without this a
/// job could be lent, evicted and re-lent every five seconds indefinitely,
/// completing nothing while each round costs a Raft entry, an epilog, an accounting
/// upsert and an agent RPC. Doubling turns unbounded churn into a converging series
/// (D11).
fn idle_fill_exempt_window(base_secs: u32, preempt_requeue_count: u32) -> i64 {
    const CAP_SECS: i64 = 3600;
    (base_secs as i64)
        .saturating_mul(1i64 << preempt_requeue_count.min(16))
        .min(CAP_SECS)
}

/// A reclaim whose freed capacity stays held for its reclaimer until `until`: the kill
/// wait, one scheduler interval and 1 s after the reclaim. While the reclaimer is still
/// pending the hold lasts up to `cap`, which adds `dispatch_reject_cooldown_secs`: a
/// first dispatch the agent rejects (the victim still holds the GPUs) puts the
/// reclaimer in a back-off, and without the hold its victim would retake the nodes.
pub(crate) struct ReclaimInFlight {
    until: DateTime<Utc>,
    cap: DateTime<Utc>,
    reclaim: Reclaim,
}

impl ReclaimInFlight {
    pub(crate) fn new(reclaim: Reclaim, until: DateTime<Utc>, cap: DateTime<Utc>) -> Self {
        Self {
            until,
            cap,
            reclaim,
        }
    }
}

/// Drops the reclaims settled by `now` and holds the capacity of the others for their
/// reclaimers. A requeued victim is pending again, and when it sorts ahead of its
/// reclaimer (equal priority, lower job ID, or a burst QOS with a higher priority) it
/// would retake the freed capacity, and the reclaimer would reclaim it again after
/// the exempt window, forever. Any other pending job the reclaimer may evict starts
/// the same loop, so it is kept off the freed nodes. `qos` resolves a job's QOS.
/// A reclaim settles at `until`, or at `cap` while `is_pending` says its reclaimer is
/// still pending. `is_pending` reads the job state, not the pass lists: a reclaimer in
/// its dispatch back-off is pending but absent from them.
pub(crate) fn hold_for_reclaims_in_flight(
    in_flight: &mut HashMap<spur_core::job::JobId, ReclaimInFlight>,
    now: DateTime<Utc>,
    in_quota: &mut Vec<spur_core::job::Job>,
    borrowers: &mut Vec<spur_core::job::Job>,
    qos: impl Fn(&spur_core::job::Job) -> spur_core::accounting::Qos,
    is_pending: impl Fn(spur_core::job::JobId) -> bool,
) {
    in_flight.retain(|reclaimer, r| r.until > now || (r.cap > now && is_pending(*reclaimer)));
    if in_flight.is_empty() {
        return;
    }
    let victims: HashSet<spur_core::job::JobId> = in_flight
        .values()
        .flat_map(|r| r.reclaim.victims.iter().copied())
        .collect();
    for (jobs, borrowed) in [(in_quota, false), (borrowers, true)] {
        jobs.retain(|job| !victims.contains(&job.job_id));
        for job in jobs.iter_mut() {
            let qos = qos(job);
            if !borrowed && !qos.idle_fill_preemptable {
                continue;
            }
            let freed = in_flight
                .iter()
                .filter(|(reclaimer, r)| {
                    **reclaimer != job.job_id && r.reclaim.ceiling.is_none_or(|c| qos.priority < c)
                })
                .flat_map(|(_, r)| r.reclaim.freed_nodes.iter().map(String::as_str));
            let exclude: Vec<&str> = job
                .spec
                .exclude
                .as_deref()
                .filter(|e| !e.is_empty())
                .into_iter()
                .chain(freed)
                .collect();
            if !exclude.is_empty() {
                job.spec.exclude = Some(exclude.join(","));
            }
        }
    }
}

fn job_is_pending(cluster: &ClusterManager, id: spur_core::job::JobId) -> bool {
    cluster
        .get_job(id)
        .is_some_and(|job| job.state == spur_core::job::JobState::Pending)
}

/// The outcome of one reclaim: the nodes freed, which the caller holds out of the
/// next cycle for the kill wait, and the jobs evicted.
pub(crate) struct Reclaim {
    reclaimer: spur_core::job::JobId,
    freed_nodes: Vec<String>,
    victims: Vec<spur_core::job::JobId>,
    /// An opportunistic reclaimer's QOS priority: it evicts only work strictly below it.
    ceiling: Option<i32>,
}

/// The jobs in `pending` the pass didn't start that idle-fill reclaim may free nodes
/// for. Nodes can't help a job its limits refused: freeing them would evict a
/// borrowed run for nothing.
fn reclaimers<'j>(
    pending: &'j [spur_core::job::Job],
    assignments: &[Assignment],
    in_flight: &HashMap<spur_core::job::JobId, ReclaimInFlight>,
    limits: &LimitAdmission<'_>,
    fabric: &spur_sched::traits::FabricSchedulingContext,
) -> Vec<&'j spur_core::job::Job> {
    pending
        .iter()
        .filter(|p| !assignments.iter().any(|a| a.job_id == p.job_id))
        .filter(|j| !in_flight.contains_key(&j.job_id))
        .filter(|j| !limits.refused(j.job_id))
        .filter(|job| !fabric.requires_binding(job))
        .collect()
}

/// The unscheduled jobs to forward to federated peers: those still within their
/// limits after this pass's starts and the evictions in flight. A cluster job stays
/// home: an older peer drops the cluster request and would run it as an ordinary job.
pub(crate) fn federation_candidates(
    limits: &LimitAdmission<'_>,
    unscheduled: &[&spur_core::job::Job],
) -> Vec<spur_core::job::Job> {
    limits
        .fitting(
            unscheduled
                .iter()
                .copied()
                .filter(|job| job.spec.k8s.is_none()),
        )
        .into_iter()
        .cloned()
        .collect()
}

fn reclaim_may_help(
    cluster: &ClusterManager,
    exempt_secs: u32,
    now: chrono::DateTime<Utc>,
) -> bool {
    let (preemptable, stamped_qos) = cluster.with_allocation_records(|jobs, _| {
        let mut stamped_qos = HashSet::new();
        for job in jobs
            .values()
            .filter(|job| job.state == spur_core::job::JobState::Running)
        {
            if job.allocated_nodes.is_empty()
                || job.preempt_grace().is_some()
                || job
                    .start_time
                    .map_or(0, |start| (now - start).num_seconds())
                    < idle_fill_exempt_window(exempt_secs, job.preempt_requeue_count)
            {
                continue;
            }
            if job.idle_fill {
                if let Some(qos) = &job.spec.qos {
                    stamped_qos.insert(qos.clone());
                }
            } else if cluster.resolve_qos(job).idle_fill_preemptable {
                return (true, stamped_qos);
            }
        }
        (false, stamped_qos)
    });
    preemptable
        || stamped_qos
            .iter()
            .any(|qos| cluster.qos_over_node_quota(qos))
}

/// Reclaim capacity lent to borrowed jobs, on behalf of in-quota jobs the pass could
/// not place.
///
/// Separate from `try_preempt`: the pool is borrowed runs, an opportunistic
/// reclaimer sits under a QOS priority ceiling, and the eviction is always
/// `Requeue`. Both prove the shortfall closes first (D2, §8.1), and reclaim only for a
/// job that `fits` its limits.
#[expect(
    clippy::too_many_arguments,
    reason = "search budget and start admission are independent constraints on the pass"
)]
pub(crate) async fn reclaim_for_unplaced(
    cluster: &Arc<ClusterManager>,
    unplaced: &[&spur_core::job::Job],
    // Pending jobs that are themselves opportunistic: the stamped borrow candidates.
    // A job whose QOS is `idle_fill_preemptable` is opportunistic too, and is
    // recognised from its QOS rather than needing to be listed here.
    opportunistic: &HashSet<spur_core::job::JobId>,
    cluster_state: &ClusterState<'_>,
    sched: &spur_core::config::SchedulerConfig,
    assigned: &[Assignment],
    budget: &mut SearchBudget,
    fits: impl Fn(&spur_core::job::Job) -> bool,
) -> Option<Reclaim> {
    let exempt_secs = sched.idle_fill_exempt_secs;
    let now = Utc::now();
    if unplaced.is_empty() || !reclaim_may_help(cluster, exempt_secs, now) {
        return None;
    }
    let Some(snapshot) = PreemptionSnapshot::capture(cluster, cluster_state, assigned, now, budget)
    else {
        warn!("reclaim snapshot deferred: input limit, work limit, or inconsistent allocation records");
        return None;
    };
    let snapshot_state = snapshot.state(cluster_state);
    let cluster_state = &snapshot_state;
    let holders = &snapshot.holders;
    let running = holders
        .iter()
        .filter(|job| job.state == spur_core::job::JobState::Running);

    // Both sources of "borrowed" (§4.1): jobs stamped `idle_fill` because they
    // exceeded their own quota, and jobs whose QOS is marked
    // `idle_fill_preemptable` — the migration path for the burst pattern, which
    // never exceeds a quota and so is never stamped.
    // The became-legitimate question is asked once per QOS, not once per run. Asking it
    // per run is wrong the moment a QOS has two or more borrowed runs: each measures
    // itself against the same headroom, all of them read as legitimate, and the
    // reclaimable set is empty while the team sits over its cap. Cached because several
    // runs usually share a QOS and the answer walks every job.
    let mut over_quota: HashMap<String, bool> = HashMap::new();
    let mut reclaimable: Vec<ReclaimableRun> = Vec::new();
    for job in running {
        // Requeuing a run in its grace would end the grace early; its preemptor
        // waits for the deadline like any other.
        if job.allocated_nodes.is_empty() || job.preempt_grace().is_some() {
            continue;
        }
        let borrowed = if job.idle_fill {
            match job.spec.qos.as_deref() {
                Some(qos) => *over_quota
                    .entry(qos.to_string())
                    .or_insert_with(|| cluster.qos_over_node_quota(qos)),
                // No QOS means no cap to exceed, so nothing to reclaim.
                None => false,
            }
        } else {
            cluster.resolve_qos(job).idle_fill_preemptable
        };
        if !borrowed {
            continue;
        }
        let ran_for = job
            .start_time
            .map(|start| (now - start).num_seconds())
            .unwrap_or(0);
        if ran_for < idle_fill_exempt_window(exempt_secs, job.preempt_requeue_count) {
            continue;
        }
        reclaimable.push(ReclaimableRun {
            priority: cluster.resolve_qos(job).priority,
            job_id: job.job_id,
            run_attempt: job.run_attempt,
            nodes: job.allocated_nodes.clone(),
        });
    }
    if reclaimable.is_empty() {
        return None;
    }

    let reclaimable_ids: HashSet<spur_core::job::JobId> =
        reclaimable.iter().map(|r| r.job_id).collect();
    let victim_priority: HashMap<spur_core::job::JobId, i32> =
        reclaimable.iter().map(|r| (r.job_id, r.priority)).collect();
    let victim_keys = &sched.preempt_victim_order;
    let facts = (!victim_keys.is_empty()).then(|| victim_facts(holders, now));

    for reclaimer in unplaced {
        if !fits(reclaimer) {
            continue;
        }
        let tearing = awaits_cluster_teardown(
            &snapshot.tearing_down,
            reclaimer.job_id,
            |b| spur_sched::immediate::PlacementScope::new(reclaimer, &snapshot.nodes, b),
            budget,
        );
        if tearing != Some(false) {
            continue;
        }
        // An opportunistic reclaimer displaces only opportunistic work strictly
        // below it. A job with a genuine quota claim has no such ceiling: borrowed
        // capacity is a loan and anyone with a claim can call it in.
        let reclaimer_is_opportunistic = opportunistic.contains(&reclaimer.job_id)
            || cluster.resolve_qos(reclaimer).idle_fill_preemptable;
        let ceiling = reclaimer_is_opportunistic.then(|| cluster.resolve_qos(reclaimer).priority);

        let Some(victims) = satisfiable_victim_set(
            reclaimer,
            &VictimPool {
                evictable: &reclaimable_ids,
                holders,
                priority: &victim_priority,
                max_priority: ceiling,
                order: facts
                    .as_ref()
                    .map(|facts| VictimOrder::new(victim_keys, facts, reclaimer.job_id)),
            },
            cluster_state,
            now,
            budget,
        )
        .unwrap_or_else(|_| {
            warn!(
                job_id = reclaimer.job_id,
                work_left = budget.work_left,
                calls_left = budget.calls_left,
                "reclaim selection deferred: input or search limit"
            );
            None
        }) else {
            continue;
        };

        let mut freed = Vec::new();
        let mut evicted = Vec::new();
        for victim in reclaimable.iter().filter(|r| victims.contains(&r.job_id)) {
            // Always requeue, whatever PreemptMode the victim's QOS or partition
            // configures. Suspend never releases the allocation, which is the one
            // thing reclaim needs, and cancel destroys work the run had no claim to
            // lose when requeue preserves it at no cost to the reclaimer.
            match cluster.reclaim_job_with_provenance(
                victim.job_id,
                victim.run_attempt,
                spur_core::partition::PreemptMode::Requeue,
                Some(reclaimer.job_id),
                None,
            ) {
                Ok(_) => {
                    info!(
                        reclaimed_job = victim.job_id,
                        for_job = reclaimer.job_id,
                        nodes = ?victim.nodes,
                        "reclaimed a borrowed job for a job with a quota claim"
                    );
                    // Await the kill before the caller may reuse these nodes. The
                    // requeue apply deallocates inside Raft and only then fires a
                    // fire-and-forget cancel, while the agent does SIGTERM, waits five
                    // seconds, then SIGKILL. At a one-second cycle the reclaimer would
                    // otherwise be dispatched onto a node whose victim still holds GPU
                    // memory and its cgroup — failing in exactly the case this feature
                    // exists for (D3).
                    cancel_job_on_nodes(
                        cluster,
                        victim.job_id,
                        victim.run_attempt,
                        &victim.nodes,
                        0,
                    )
                    .await;
                    freed.extend(victim.nodes.iter().cloned());
                    evicted.push(victim.job_id);
                }
                Err(e) => {
                    follow_late_preemption(
                        cluster,
                        &e,
                        VictimFollowUp::Cancel {
                            job_id: victim.job_id,
                            run_attempt: victim.run_attempt,
                            nodes: victim.nodes.clone(),
                        },
                    );
                    warn!(job_id = victim.job_id, error = %e, "failed to reclaim borrowed job");
                }
            }
        }
        if !freed.is_empty() {
            // One reclaim per cycle: the next pass re-derives everything from the
            // committed state rather than reasoning about a half-applied plan.
            return Some(Reclaim {
                reclaimer: reclaimer.job_id,
                freed_nodes: freed,
                victims: evicted,
                ceiling,
            });
        }
    }
    None
}

/// A heap entry: QOS cost, then the configured order, then node name. The index and
/// version identify the entry, so a re-ranked node's older entries are skipped.
type SearchEntry<'a> = std::cmp::Reverse<(i32, Option<RankKey>, &'a str, usize, u32)>;

/// Greedy pick over per-node victim groups, re-ranking only groups a pick changes.
struct VictimSearch<'s, 'a> {
    evacuable: &'s [(&'a Node, &'a [spur_core::job::JobId])],
    order: Option<&'s VictimOrder<'s>>,
    costs: Vec<i32>,
    nodes_of_job: HashMap<spur_core::job::JobId, Vec<usize>>,
    taken: Vec<bool>,
    victims: HashSet<spur_core::job::JobId>,
    #[cfg(test)]
    ranked: std::cell::Cell<usize>,
    #[cfg(test)]
    walked: std::cell::Cell<usize>,
}

impl<'s, 'a> VictimSearch<'s, 'a> {
    fn new(
        evacuable: &'s [(&'a Node, &'a [spur_core::job::JobId])],
        priority: &HashMap<spur_core::job::JobId, i32>,
        order: Option<&'s VictimOrder<'s>>,
    ) -> Self {
        // Rank by the most expensive victim so cheaper tenants cannot hide a costly one.
        let costs = evacuable
            .iter()
            .map(|(_, jobs)| {
                jobs.iter()
                    .map(|id| priority.get(id).copied().unwrap_or(0))
                    .max()
                    .unwrap_or(0)
            })
            .collect();
        let mut nodes_of_job: HashMap<_, Vec<usize>> = HashMap::new();
        for (i, (_, jobs)) in evacuable.iter().enumerate() {
            for id in *jobs {
                nodes_of_job.entry(*id).or_default().push(i);
            }
        }
        Self {
            evacuable,
            order,
            costs,
            nodes_of_job,
            taken: vec![false; evacuable.len()],
            victims: HashSet::new(),
            #[cfg(test)]
            ranked: Default::default(),
            #[cfg(test)]
            walked: Default::default(),
        }
    }

    /// Picks nodes until `short` more are free: the victims and the nodes they empty.
    fn run(
        mut self,
        short: usize,
        budget: &mut SearchBudget,
    ) -> Option<(HashSet<spur_core::job::JobId>, Vec<&'a Node>)> {
        self.pick(short, budget)?;
        let emptied = (0..self.evacuable.len())
            .filter(|&i| self.taken[i])
            .map(|i| self.evacuable[i].0)
            .collect();
        Some((self.victims, emptied))
    }

    fn pick(&mut self, mut short: usize, budget: &mut SearchBudget) -> Option<()> {
        let n = self.evacuable.len();
        let mut version = vec![0u32; n];
        let mut freed_of = vec![1u32; n];
        let mut heap = std::collections::BinaryHeap::with_capacity(n);
        let mut memo = HashMap::new();
        for i in 0..n {
            heap.push(self.entry(i, short, 0, &mut memo, &mut freed_of, budget)?);
        }
        let mut wide: HashSet<usize> = (0..n).filter(|&i| freed_of[i] > 1).collect();
        while short > 0 {
            budget.spend(1)?;
            let std::cmp::Reverse((.., i, ver)) = heap.pop()?;
            if self.taken[i] || ver != version[i] {
                continue;
            }
            let (freed, touched) = self.take(i, budget)?;
            short = short.saturating_sub(freed);
            if short == 0 || self.order.is_none() {
                continue;
            }
            // A pick changes what nearby nodes add and free; a smaller shortfall caps wide picks.
            budget.spend(wide.len())?;
            wide.retain(|&j| !self.taken[j] && freed_of[j] > 1);
            let mut stale: HashSet<usize> = touched.into_iter().collect();
            stale.extend(
                wide.iter()
                    .copied()
                    .filter(|&j| freed_of[j] as usize > short),
            );
            memo.clear();
            for j in stale.into_iter().filter(|&j| !self.taken[j]) {
                version[j] += 1;
                // Retired ranks must not accumulate across overlapping picks.
                if heap.len() >= n * 2 {
                    budget.spend(heap.len())?;
                    heap.retain(|std::cmp::Reverse((.., index, generation))| {
                        !self.taken[*index] && *generation == version[*index]
                    });
                }
                heap.push(self.entry(j, short, version[j], &mut memo, &mut freed_of, budget)?);
                if freed_of[j] > 1 {
                    wide.insert(j);
                }
            }
        }
        Some(())
    }

    fn entry(
        &self,
        i: usize,
        short: usize,
        version: u32,
        memo: &mut HashMap<&'a [spur_core::job::JobId], usize>,
        freed_of: &mut [u32],
        budget: &mut SearchBudget,
    ) -> Option<SearchEntry<'a>> {
        let (node, jobs) = self.evacuable[i];
        budget.spend(jobs.len().checked_add(node.name.len())?.checked_add(1)?)?;
        #[cfg(test)]
        self.ranked.set(self.ranked.get() + 1);
        let key = if let Some(order) = self.order {
            let freed = if let Some(&freed) = memo.get(jobs) {
                freed
            } else {
                let freed = self.freed_by(i, short, budget)?;
                memo.insert(jobs, freed);
                freed
            };
            freed_of[i] = freed as u32;
            let new_jobs: Vec<_> = self.new_jobs(i).collect();
            Some(order.key(&order.rank(order.hash(&node.name), &new_jobs, freed as u32)))
        } else {
            None
        };
        Some(std::cmp::Reverse((
            self.costs[i],
            key,
            node.name.as_str(),
            i,
            version,
        )))
    }

    fn new_jobs(&self, i: usize) -> impl Iterator<Item = spur_core::job::JobId> + '_ {
        self.evacuable[i]
            .1
            .iter()
            .copied()
            .filter(|id| !self.victims.contains(id))
    }

    fn covered(&self, j: usize, adding: &[spur_core::job::JobId]) -> bool {
        self.evacuable[j]
            .1
            .iter()
            .all(|id| self.victims.contains(id) || adding.contains(id))
    }

    /// Nodes that taking `i` empties, itself included, counted up to `cap`: nodes past
    /// what the preemptor still needs free nothing it uses.
    fn freed_by(&self, i: usize, cap: usize, budget: &mut SearchBudget) -> Option<usize> {
        let adding: Vec<_> = self.new_jobs(i).collect();
        let mut counted = HashSet::from([i]);
        for j in adding
            .iter()
            .flat_map(|id| self.nodes_of_job.get(id).into_iter().flatten())
        {
            if counted.len() >= cap {
                break;
            }
            budget.spend(
                self.evacuable[*j]
                    .1
                    .len()
                    .checked_mul(adding.len().checked_add(1)?)?
                    .checked_add(1)?,
            )?;
            #[cfg(test)]
            self.walked.set(self.walked.get() + 1);
            if !self.taken[*j] && self.covered(*j, &adding) {
                counted.insert(*j);
            }
        }
        Some(counted.len().min(cap))
    }

    /// Credit only complete victim groups; partially covered neighbours also need re-ranking.
    fn take(&mut self, i: usize, budget: &mut SearchBudget) -> Option<(usize, Vec<usize>)> {
        let adding: Vec<_> = self.new_jobs(i).collect();
        budget.spend(adding.len())?;
        for id in &adding {
            budget.spend(self.nodes_of_job.get(id).map_or(0, Vec::len))?;
        }
        self.victims.extend(adding.iter().copied());
        let neighbours: HashSet<usize> = adding
            .iter()
            .flat_map(|id| self.nodes_of_job.get(id).into_iter().flatten().copied())
            .collect();
        let mut freed = 0;
        let mut touched = HashSet::new();
        for j in neighbours {
            budget.spend(self.evacuable[j].1.len().checked_add(1)?)?;
            if self.taken[j] {
                continue;
            }
            if self.covered(j, &[]) {
                self.taken[j] = true;
                freed += 1;
                continue;
            }
            touched.insert(j);
            for id in self.evacuable[j]
                .1
                .iter()
                .filter(|id| !self.victims.contains(id))
            {
                budget.spend(self.nodes_of_job.get(id).map_or(0, Vec::len))?;
                touched.extend(self.nodes_of_job.get(id).into_iter().flatten().copied());
            }
        }
        touched.retain(|&j| !self.taken[j]);
        Some((freed, touched.into_iter().collect()))
    }
}

/// The pending job a victim is being cleared out for while it still holds its
/// nodes: one tearing down after a kill, or one running out its grace.
pub(crate) fn preemptor_awaiting_release(
    job: &spur_core::job::Job,
) -> Option<spur_core::job::JobId> {
    use spur_core::job::JobState;

    match job.state {
        JobState::Completing if job.is_draining_cancel_victim() => job.preempted_by,
        JobState::Running => job.preempt_grace().map(|p| p.preempted_by),
        _ => None,
    }
}

/// True when `candidate` occupies a node the pending job could target.
pub(crate) fn preempt_overlaps_pending_nodes(
    pending: &spur_core::job::Job,
    candidate: &spur_core::job::Job,
    nodes: &[spur_core::node::Node],
) -> bool {
    let mut budget = SearchBudget::default();
    spur_sched::immediate::PlacementScope::new(pending, nodes, &mut budget)
        .and_then(|scope| scope.overlaps(candidate, &mut budget))
        .unwrap_or(false)
}

/// Forward unschedulable jobs to federation peer clusters.
///
/// Tries each peer in order; stops forwarding a job as soon as one peer accepts it.
/// Failed peer connections are logged as warnings and skipped.
async fn forward_to_federation(cluster: &ClusterManager, jobs: &[spur_core::job::Job]) {
    let config = cluster.config();
    let peers = &config.federation.clusters;
    for job in jobs {
        for peer in peers {
            match SlurmControllerClient::connect(peer.address.clone())
                .await
                .map(|c| {
                    c.max_decoding_message_size(spur_proto::MAX_GRPC_MESSAGE_SIZE)
                        .max_encoding_message_size(spur_proto::MAX_GRPC_REQUEST_SIZE)
                }) {
                Ok(mut client) => {
                    let req = SubmitJobRequest {
                        spec: Some(core_spec_to_proto(&job.spec)),
                    };
                    match client.submit_job(req).await {
                        Ok(resp) => {
                            let remote_id = resp.into_inner().job_id;
                            info!(
                                job_id = job.job_id,
                                peer = %peer.name,
                                remote_id,
                                "forwarded unschedulable job to federation peer"
                            );
                            break; // accepted by this peer — don't try others
                        }
                        Err(e) => {
                            warn!(
                                job_id = job.job_id,
                                peer = %peer.name,
                                error = %e,
                                "federation peer rejected job"
                            );
                        }
                    }
                }
                Err(e) => {
                    warn!(
                        peer = %peer.name,
                        error = %e,
                        "could not connect to federation peer"
                    );
                }
            }
        }
    }
}

/// Convert a core JobSpec to its proto representation for cross-cluster forwarding.
fn core_spec_to_proto(s: &spur_core::job::JobSpec) -> ProtoJobSpec {
    // Split licenses back out of GRES (stored as "license:<entry>")
    let mut gres = Vec::new();
    let mut licenses = Vec::new();
    for g in &s.gres {
        if let Some(lic) = g.strip_prefix("license:") {
            licenses.push(lic.to_string());
        } else {
            gres.push(g.clone());
        }
    }

    ProtoJobSpec {
        name: s.name.clone(),
        partition: s.partition.clone().unwrap_or_default(),
        account: s.account.clone().unwrap_or_default(),
        user: s.user.clone(),
        uid: s.uid,
        gid: s.gid,
        num_nodes: s.num_nodes,
        num_tasks: s.num_tasks,
        tasks_per_node: s.tasks_per_node.unwrap_or(0),
        cpus_per_task: s.cpus_per_task,
        memory_per_node_mb: s.memory_per_node_mb.unwrap_or(0),
        memory_per_cpu_mb: s.memory_per_cpu_mb.unwrap_or(0),
        gres,
        gpus: s.gpus.as_ref().map(Into::into),
        gpus_per_node: s.gpus_per_node.as_ref().map(Into::into),
        gpus_per_task: s.gpus_per_task.as_ref().map(Into::into),
        licenses,
        script: s.script.clone().unwrap_or_default(),
        argv: s.argv.clone(),
        script_args: s.script_args.clone(),
        work_dir: s.work_dir.clone(),
        stdout_path: s.stdout_path.clone().unwrap_or_default(),
        stderr_path: s.stderr_path.clone().unwrap_or_default(),
        stdin_path: s.stdin_path.clone().unwrap_or_default(),
        environment: s.environment.clone(),
        time_limit: s.time_limit.map(|d| prost_types::Duration {
            seconds: d.num_seconds(),
            nanos: 0,
        }),
        time_min: s.time_min.map(|d| prost_types::Duration {
            seconds: d.num_seconds(),
            nanos: 0,
        }),
        qos: s.qos.clone().unwrap_or_default(),
        // Proto `priority` is non-optional; 0 encodes "unset", not a base
        // priority of zero. The receiver decodes 0 back to `None`, which
        // `Job::new` then resolves to the default.
        priority: s.priority.unwrap_or(0),
        reservation: s.reservation.clone().unwrap_or_default(),
        dependency: s.dependency.clone(),
        nodelist: s.nodelist.clone().unwrap_or_default(),
        exclude: s.exclude.clone().unwrap_or_default(),
        constraint: s.constraint.clone().unwrap_or_default(),
        mpi: s.mpi.clone().unwrap_or_default(),
        distribution: s.distribution.clone().unwrap_or_default(),
        het_group: s.het_group.unwrap_or(0),
        array_spec: s.array_spec.clone().unwrap_or_default(),
        requeue: s.requeue,
        exclusive: s.exclusive,
        hold: s.hold,
        interactive: s.interactive,
        srun_job: s.srun_job,
        mail_type: s.mail_type.clone(),
        mail_user: s.mail_user.clone().unwrap_or_default(),
        comment: s.comment.clone().unwrap_or_default(),
        wckey: s.wckey.clone().unwrap_or_default(),
        container_image: s.container_image.clone().unwrap_or_default(),
        container_mounts: s.container_mounts.clone(),
        container_workdir: s.container_workdir.clone().unwrap_or_default(),
        container_name: s.container_name.clone().unwrap_or_default(),
        container_readonly: s.container_readonly,
        container_mount_home: s.container_mount_home,
        container_env: s.container_env.clone(),
        container_entrypoint: s.container_entrypoint.clone().unwrap_or_default(),
        container_remap_root: s.container_remap_root,
        container_auth_socket: s.container_auth_socket,
        burst_buffer: s.burst_buffer.clone().unwrap_or_default(),
        begin_time: s.begin_time.map(|dt| prost_types::Timestamp {
            seconds: dt.timestamp(),
            nanos: 0,
        }),
        deadline: s.deadline.map(|dt| prost_types::Timestamp {
            seconds: dt.timestamp(),
            nanos: 0,
        }),
        spread_job: s.spread_job,
        topology: s.topology.clone().unwrap_or_default(),
        host_network: s.host_network,
        privileged: s.privileged,
        host_ipc: s.host_ipc,
        shm_size: s.shm_size.clone().unwrap_or_default(),
        extra_resources: s.extra_resources.clone(),
        open_mode: s.open_mode.clone().unwrap_or_default(),
        pty: s.pty,
        initial_winsize: None,
        submit_line: s.submit_line.clone().unwrap_or_default(),
        client_keepalive: s.client_keepalive,
        cpus_per_gpu: s.cpus_per_gpu,
        memory_per_gpu_mb: s.memory_per_gpu_mb.unwrap_or(0),
        script_placement: ScriptPlacement::to_wire(s.script_placement),
        k8s: s.k8s.as_ref().map(crate::server::k8s_spec_to_proto),
    }
}

/// Parameters for dispatching a job to a single node agent.
struct AgentDispatchParams<'a> {
    job_id: u32,
    spec: &'a spur_core::job::JobSpec,
    peer_nodes: &'a [String],
    peer_hosts: &'a [String],
    node_index: u32,
    task_offset: u32,
    target_node: &'a str,
    allocated: &'a spur_core::resource::ResourceAllocations,
    allocated_nodelist: &'a str,
    run_attempt: u32,
    pmix_tmpdir: &'a str,
    /// See `LaunchJobRequest.task_fanout` in slurm.proto: true only for a
    /// standalone `srun` request routed through this batch dispatch path
    /// (e.g. a Kubernetes-inclusive allocation), where the dispatched
    /// "script" is the literal command `srun` was asked to fan out.
    task_fanout: bool,
    modex_connect_timeout_secs: u32,
    modex_fence_timeout_secs: u32,
    modex_verify_timeout_secs: u32,
    pmix_prepared: bool,
    execution_credential: &'a str,
    /// The target node's current core layout and its revision, so a job
    /// launched between re-registrations still lands under enforced spec cores.
    core_layout: Option<spur_proto::proto::CoreLayout>,
    layout_revision: spur_proto::proto::LayoutRevision,
    /// The target node's schedulable memory, so a job with no memory budget of
    /// its own gets a ceiling instead of running unbounded. 0 if the node is
    /// unknown at dispatch time.
    node_memory_ceiling_mb: u64,
    script_placement: ResolvedPlacement,
    /// 0 keeps the agent's default gate timeout; a cluster job holds its script far longer.
    start_gate_timeout_secs: u32,
}

/// Resolved output paths reported by an agent after a successful launch.
struct LaunchOutcome {
    stdout_path: String,
    stderr_path: String,
}

/// A failed dispatch, keeping the agent's classification of the failure so the
/// controller can choose a response rather than string-matching the message.
enum DispatchError {
    /// The node ran the job's prolog and it failed. The prolog sees the job's
    /// own context, so the same failure recurs everywhere: Slurm drains the node
    /// and holds the job instead of retrying it onto the next one.
    PrologFailed(String),
    /// The agent cannot provide the allocated resources right now: they are in use
    /// locally, or a prior job's cleanup still holds the node. Carries the agent's reason.
    ResourcesUnavailable(String),
    /// The agent refused because a GPU's reserved CPUs are still held by a job
    /// from before a core-layout change: not the job's doing, so it does not
    /// spend the requeue budget. Carries the agent's reason.
    ReservedCpusHeld(String),
    /// Connect failed, or the RPC timed out without a response, as opposed to
    /// the agent responding with an explicit rejection.
    Unreachable(anyhow::Error),
    /// The agent held the call for the whole dispatch deadline. Distinct from `Unreachable`, which
    /// a refused connection also produces in milliseconds and must not earn the same long cooldown.
    TimedOut(Duration),
    /// The agent explicitly rejected the launch for a reason it does not have
    /// a `LaunchFailureKind` for yet.
    AgentRejected(String),
    Other(anyhow::Error),
}

impl DispatchError {
    /// A short, stable label for grouping failures across nodes into one
    /// job-level reason instead of a raw per-node error dump.
    fn category(&self) -> &'static str {
        match self {
            Self::PrologFailed(_) => "prolog failure",
            Self::ResourcesUnavailable(_) => "resources unavailable on agent",
            Self::ReservedCpusHeld(_) => "reserved CPUs held under an older layout",
            Self::Unreachable(_) => "agent unreachable",
            Self::TimedOut(_) => "agent timed out",
            Self::AgentRejected(_) => "agent rejected launch",
            Self::Other(_) => "dispatch error",
        }
    }

    /// The agent's own explanation, which the category alone cannot convey.
    fn agent_reason(&self) -> Option<&str> {
        match self {
            Self::ResourcesUnavailable(reason)
            | Self::ReservedCpusHeld(reason)
            | Self::AgentRejected(reason) => Some(reason),
            _ => None,
        }
    }
}

impl std::fmt::Display for DispatchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PrologFailed(reason) => write!(f, "agent rejected job: {reason}"),
            Self::ResourcesUnavailable(reason) => {
                write!(f, "agent rejected job: resources unavailable: {reason}")
            }
            Self::ReservedCpusHeld(reason) => {
                write!(f, "agent rejected job: reserved CPUs held: {reason}")
            }
            Self::Unreachable(e) => write!(f, "agent unreachable: {e:#}"),
            Self::TimedOut(limit) => {
                write!(f, "agent did not answer within {}s", limit.as_secs())
            }
            Self::AgentRejected(reason) => write!(f, "agent rejected job: {reason}"),
            Self::Other(e) => write!(f, "{e:#}"),
        }
    }
}

impl<E: Into<anyhow::Error>> From<E> for DispatchError {
    fn from(e: E) -> Self {
        Self::Other(e.into())
    }
}

const MAX_REPORTED_AGENT_REASONS: usize = 3;

/// Ceiling on one agent RPC in a fan-out that is drained to completion. `0` disables it, matching
/// the sibling `dispatch_reject_cooldown_secs` knob.
pub(crate) fn dispatch_deadline(cluster: &ClusterManager) -> Option<Duration> {
    match cluster.config().controller.dispatch_timeout_secs {
        0 => None,
        secs => Some(Duration::from_secs(secs)),
    }
}

/// Classify a failed LaunchJob call. A held-reserved-CPUs refusal rides as a
/// trailer on `ResourceExhausted`, so an older controller keeps the plain path.
fn dispatch_error_from_status(s: tonic::Status) -> DispatchError {
    match s.code() {
        tonic::Code::ResourceExhausted if spur_proto::is_reserved_cpus_held_refusal(&s) => {
            DispatchError::ReservedCpusHeld(s.message().to_string())
        }
        tonic::Code::ResourceExhausted => {
            DispatchError::ResourcesUnavailable(s.message().to_string())
        }
        tonic::Code::Unavailable | tonic::Code::DeadlineExceeded => {
            DispatchError::Unreachable(s.into())
        }
        // The agent answered and refused. Reporting this as unreachable sent
        // the operator looking for a network fault that does not exist.
        tonic::Code::NotFound | tonic::Code::FailedPrecondition => {
            DispatchError::AgentRejected(s.message().to_string())
        }
        _ => DispatchError::Other(s.into()),
    }
}

/// Send a LaunchJob RPC to a node agent.
async fn dispatch_to_agent(
    agent_addr: &str,
    params: &AgentDispatchParams<'_>,
) -> Result<LaunchOutcome, DispatchError> {
    // Logged before the call, not just on its outcome: a launch that never returns is otherwise
    // invisible for as long as it hangs, which is exactly when an operator needs to see it.
    info!(
        job_id = params.job_id,
        node = params.target_node,
        agent = agent_addr,
        run_attempt = params.run_attempt,
        "dispatching job to agent"
    );
    let mut client = crate::agent_client::connect(agent_addr.to_string())
        .await
        .map_err(|e| DispatchError::Unreachable(e.into()))?;

    let spec = params.spec;

    // The scheduler distributes GPUs per node (a --gpus total may be uneven
    // across nodes). Rewrite this node's `gres` to its concrete GPU count so the
    // agent's fallback and any display see the real per-node figure; the agent
    // itself binds the exact device IDs from `allocated`.
    let node_gpu_count = params.allocated.total_device_count("gpu") as u32;
    let gpu_type = spur_core::gpu_request::resolve_gpu_demand(spec)
        .ok()
        .and_then(|d| d.gpu_type().map(str::to_string));
    let mut per_node_gres: Vec<String> = spec
        .gres
        .iter()
        .filter(|g| !(g.starts_with("gpu:") || g.as_str() == "gpu"))
        .cloned()
        .collect();
    if node_gpu_count > 0 {
        per_node_gres.push(match &gpu_type {
            Some(t) => format!("gpu:{}:{}", t, node_gpu_count),
            None => format!("gpu:{}", node_gpu_count),
        });
    }

    let tasks_per_node = if spec.tasks_per_node.unwrap_or(0) > 0 {
        spec.tasks_per_node.unwrap_or(1)
    } else {
        (spec.num_tasks / spec.num_nodes.max(1)).max(1)
    };
    let pmix_plan = build_pmix_plan_proto(params, spec, tasks_per_node)
        .map_err(|e| anyhow::anyhow!("invalid PMIx launch plan: {e}"))?;
    let proto_spec = ProtoJobSpec {
        name: spec.name.clone(),
        partition: spec.partition.clone().unwrap_or_default(),
        account: spec.account.clone().unwrap_or_default(),
        user: spec.user.clone(),
        uid: spec.uid,
        gid: spec.gid,
        num_nodes: spec.num_nodes,
        num_tasks: spec.num_tasks,
        tasks_per_node: spec.tasks_per_node.unwrap_or(0),
        cpus_per_task: spec.cpus_per_task,
        memory_per_node_mb: spec.memory_per_node_mb.unwrap_or(0),
        memory_per_cpu_mb: spec.memory_per_cpu_mb.unwrap_or(0),
        gres: per_node_gres,
        // Per-node count is carried in `gres` above; the explicit GPU request
        // fields are controller-side scheduling inputs the agent does not use.
        gpus: None,
        gpus_per_node: None,
        gpus_per_task: None,
        script: spec.script.clone().unwrap_or_default(),
        argv: spec.argv.clone(),
        script_args: spec.script_args.clone(),
        work_dir: spec.work_dir.clone(),
        stdout_path: spec.stdout_path.clone().unwrap_or_default(),
        stderr_path: spec.stderr_path.clone().unwrap_or_default(),
        stdin_path: spec.stdin_path.clone().unwrap_or_default(),
        environment: spec.environment.clone(),
        time_limit: spec.time_limit.map(|d| prost_types::Duration {
            seconds: d.num_seconds(),
            nanos: 0,
        }),
        time_min: None,
        qos: spec.qos.clone().unwrap_or_default(),
        // Proto `priority` is non-optional; 0 encodes "unset". The agent does
        // not schedule, so this value is carried for fidelity only.
        priority: spec.priority.unwrap_or(0),
        reservation: spec.reservation.clone().unwrap_or_default(),
        dependency: spec.dependency.clone(),
        nodelist: params.allocated_nodelist.to_string(),
        exclude: spec.exclude.clone().unwrap_or_default(),
        constraint: spec.constraint.clone().unwrap_or_default(),
        mpi: spec.mpi.clone().unwrap_or_default(),
        distribution: spec.distribution.clone().unwrap_or_default(),
        het_group: spec.het_group.unwrap_or(0),
        array_spec: spec.array_spec.clone().unwrap_or_default(),
        requeue: spec.requeue,
        exclusive: spec.exclusive,
        hold: spec.hold,
        interactive: spec.interactive,
        srun_job: spec.srun_job,
        comment: spec.comment.clone().unwrap_or_default(),
        wckey: spec.wckey.clone().unwrap_or_default(),
        container_image: spec.container_image.clone().unwrap_or_default(),
        container_mounts: spec.container_mounts.clone(),
        container_workdir: spec.container_workdir.clone().unwrap_or_default(),
        container_name: spec.container_name.clone().unwrap_or_default(),
        container_readonly: spec.container_readonly,
        container_mount_home: spec.container_mount_home,
        container_env: spec.container_env.clone(),
        container_entrypoint: spec.container_entrypoint.clone().unwrap_or_default(),
        container_remap_root: spec.container_remap_root,
        container_auth_socket: spec.container_auth_socket,
        burst_buffer: spec.burst_buffer.clone().unwrap_or_default(),
        licenses: Vec::new(),
        mail_type: spec.mail_type.clone(),
        mail_user: spec.mail_user.clone().unwrap_or_default(),
        begin_time: spec.begin_time.map(|dt| prost_types::Timestamp {
            seconds: dt.timestamp(),
            nanos: dt.timestamp_subsec_nanos() as i32,
        }),
        deadline: spec.deadline.map(|dt| prost_types::Timestamp {
            seconds: dt.timestamp(),
            nanos: dt.timestamp_subsec_nanos() as i32,
        }),
        spread_job: spec.spread_job,
        topology: spec.topology.clone().unwrap_or_default(),
        host_network: spec.host_network,
        privileged: spec.privileged,
        host_ipc: spec.host_ipc,
        shm_size: spec.shm_size.clone().unwrap_or_default(),
        extra_resources: spec.extra_resources.clone(),
        open_mode: spec.open_mode.clone().unwrap_or_default(),
        pty: spec.pty,
        initial_winsize: None,
        submit_line: spec.submit_line.clone().unwrap_or_default(),
        client_keepalive: spec.client_keepalive,
        cpus_per_gpu: spec.cpus_per_gpu,
        memory_per_gpu_mb: spec.memory_per_gpu_mb.unwrap_or(0),
        script_placement: ScriptPlacement::to_wire(spec.script_placement),
        // The agent runs the job's script; the controller alone drives the cluster.
        k8s: None,
    };

    let response = client
        .launch_job(LaunchJobRequest {
            job_id: params.job_id,
            spec: Some(proto_spec),
            allocated: Some(crate::server::allocations_to_proto(params.allocated)),
            peer_nodes: params.peer_nodes.to_vec(),
            task_offset: params.task_offset,
            target_node: params.target_node.to_string(),
            // Controller-assigned at array expansion; consumed agent-side.
            array_job_id: spec.array_job_id.unwrap_or(0),
            array_task_id: spec.array_task_id.unwrap_or(0),
            run_attempt: params.run_attempt,
            pmix_plan,
            task_fanout: params.task_fanout,
            pmix_prepared: params.pmix_prepared,
            execution_credential: params.execution_credential.to_string(),
            core_layout: params.core_layout.clone(),
            layout_revision: Some(params.layout_revision),
            node_memory_ceiling_mb: params.node_memory_ceiling_mb,
            script_placement: params.script_placement.to_string(),
            start_gate_timeout_secs: params.start_gate_timeout_secs,
        })
        .await
        .map_err(dispatch_error_from_status)?;

    let inner = response.into_inner();
    if !inner.success {
        // An agent predating the classification sends UNSPECIFIED, which falls
        // through to the generic requeue this has always done.
        return Err(
            if inner.failure_kind
                == spur_proto::proto::LaunchFailureKind::LaunchFailureProlog as i32
            {
                DispatchError::PrologFailed(inner.error)
            } else {
                DispatchError::AgentRejected(inner.error)
            },
        );
    }
    info!(
        job_id = params.job_id,
        "job dispatched to agent successfully"
    );

    Ok(LaunchOutcome {
        stdout_path: inner.stdout_path,
        stderr_path: inner.stderr_path,
    })
}

fn build_pmix_plan_proto(
    params: &AgentDispatchParams<'_>,
    spec: &spur_core::job::JobSpec,
    tasks_per_node: u32,
) -> Result<Option<spur_proto::proto::PmixLaunchPlan>, String> {
    let mpi = spec.mpi.as_deref().unwrap_or("");
    spur_core::mpi::build_validated_pmix_plan_proto(
        mpi,
        spur_core::mpi::PmixLocalDispatch {
            job_id: params.job_id,
            // The batch dispatch always launches the batch step on the agent.
            step_id: spur_core::step::STEP_BATCH,
            universe_size: spec.num_tasks,
            task_offset: params.task_offset,
            local_count: tasks_per_node,
            tmpdir: params.pmix_tmpdir.to_string(),
            job_uid: spec.uid,
            job_gid: spec.gid,
            num_nodes: spec.num_nodes,
            node_index: params.node_index,
            peer_hosts: params.peer_hosts.to_vec(),
            modex_connect_timeout_secs: params.modex_connect_timeout_secs,
            modex_fence_timeout_secs: params.modex_fence_timeout_secs,
            modex_verify_timeout_secs: params.modex_verify_timeout_secs,
        },
    )
}

/// Outcome of parallel RegisterJobAllocation RPCs for a standalone srun job.
pub(crate) enum AllocationRegisterOutcome {
    AllSucceeded,
    // Any node failed to register. Full and partial failure tear down the job
    // identically, so they share one arm; `prolog_failed` carries the nodes
    // whose prolog rejected the allocation, for drain+hold.
    Failed {
        prolog_failed: Vec<(String, String)>,
    },
}

/// Why one RegisterJobAllocation RPC did not succeed. Split so the caller can tell a node that
/// burned the whole deadline from one that failed fast, and cool each for the span it earned.
enum RegisterError {
    Failed(anyhow::Error),
    TimedOut(Duration),
    // The node ran the job's prolog and it failed. Kept distinct from Failed so
    // the caller drains+holds instead of cooling the node and retrying srun onto
    // it, matching the LaunchJob path's DispatchError::PrologFailed handling.
    PrologFailed(String),
}

impl std::fmt::Display for RegisterError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Failed(e) => write!(f, "{e}"),
            Self::TimedOut(limit) => {
                write!(f, "allocation register RPC exceeded {}s", limit.as_secs())
            }
            Self::PrologFailed(reason) => write!(f, "prolog failed: {reason}"),
        }
    }
}

/// Parameters for registering a srun-only allocation on a single node agent.
struct AllocationRegisterParams {
    job_id: u32,
    partition: String,
    uid: u32,
    gid: u32,
    user: String,
    mpi: String,
    allocated_nodelist: String,
    allocated: spur_core::resource::ResourceAllocations,
    work_dir: String,
    run_attempt: u32,
    /// The node's schedulable memory; see `AgentDispatchParams::node_memory_ceiling_mb`.
    node_memory_ceiling_mb: u64,
}

/// Register a srun-only allocation on a node agent without launching a batch process.
async fn register_allocation_to_agent(
    agent_addr: &str,
    params: &AllocationRegisterParams,
) -> Result<(), RegisterError> {
    let mut client = crate::agent_client::connect(agent_addr.to_string())
        .await
        .map_err(|e| RegisterError::Failed(e.into()))?;

    #[allow(deprecated)]
    let response = client
        .register_job_allocation(RegisterJobAllocationRequest {
            job_id: params.job_id,
            partition: params.partition.clone(),
            nodelist: params.allocated_nodelist.clone(),
            uid: params.uid,
            gid: params.gid,
            cpus: params.allocated.cpus,
            memory_mb: params.allocated.memory_mb,
            gpu_devices: params
                .allocated
                .device_ids("gpu")
                .into_iter()
                .map(|id| id.to_string())
                .collect(),
            allocated: Some(crate::server::allocations_to_proto(&params.allocated)),
            mpi: params.mpi.clone(),
            work_dir: params.work_dir.clone(),
            user: params.user.clone(),
            run_attempt: params.run_attempt,
            node_memory_ceiling_mb: params.node_memory_ceiling_mb,
        })
        .await
        .map_err(|s| RegisterError::Failed(s.into()))?
        .into_inner();

    // A prolog failure comes back as a successful RPC carrying a typed
    // failure_kind (mirroring LaunchJobResponse), not a gRPC error, so it is not
    // conflated with an unreachable/rejecting node.
    if response.failure_kind == spur_proto::proto::LaunchFailureKind::LaunchFailureProlog as i32 {
        return Err(RegisterError::PrologFailed(response.error));
    }

    info!(
        job_id = params.job_id,
        "srun allocation registered on agent successfully"
    );

    Ok(())
}

/// Drain every node whose prolog failed and settle the job under
/// `hold_on_prolog_fail`, shared by the LaunchJob (`confirm_dispatch_on_nodes`)
/// and the srun-allocation (`register_allocation_on_nodes`) paths so they cannot
/// re-diverge. Slurm semantics: hold a detached batch job rather than walk it
/// onto the same failing node; cancel one with a client blocking on it (salloc's
/// `interactive`, or a standalone `srun` waiting on its step), which would
/// otherwise hang forever on a held job with nothing to release it. The drain is
/// issued here, not by the agent, because only the controller can pair it with
/// the hold.
///
/// Returns true when it applied a hold/cancel and the caller should do nothing
/// more; false when the caller should fall back to its generic dispatch-failure
/// backoff (no prolog failures, or `hold_on_prolog_fail` disabled).
fn settle_prolog_failures(
    cluster: &ClusterManager,
    job_id: spur_core::job::JobId,
    spec: &spur_core::job::JobSpec,
    prolog_failed: &[(String, String)],
    detail: &str,
    run_attempt: u32,
) -> bool {
    if prolog_failed.is_empty() {
        return false;
    }
    for (node_name, reason) in prolog_failed {
        warn!(job_id, node = %node_name, reason = %reason, "draining node after prolog failure");
        if let Err(e) = cluster.drain_node(node_name, Some(reason.clone()), Some(0)) {
            error!(job_id, node = %node_name, error = %e, "failed to drain node after prolog failure");
        }
    }
    if !cluster.config().controller.hold_on_prolog_fail {
        return false;
    }
    if spec.interactive || spec.srun_job {
        if let Err(e) = cluster.cancel_job_as_system(job_id) {
            error!(job_id, error = %e, "failed to cancel client-attached job after prolog failure");
        }
        return true;
    }
    let reason = launch_failure_held_reason(detail);
    if let Err(e) = cluster.hold_job_for_launch_failure(job_id, Some(&reason), run_attempt) {
        error!(job_id, error = %e, "failed to hold job after prolog failure");
    }
    true
}

/// Slurm's fixed reason first, so clients can match a launch-failure hold
/// without parsing the dispatch detail that follows it.
fn launch_failure_held_reason(detail: &str) -> String {
    format!("{LAUNCH_FAILURE_HELD_DESC}: {detail}")
}

/// Register a srun-only allocation on every assigned node.
async fn register_allocation_on_nodes(
    cluster: Arc<ClusterManager>,
    job_id: spur_core::job::JobId,
    dispatch_nodes: Vec<String>,
    spec: &spur_core::job::JobSpec,
    per_node_allocs: std::collections::HashMap<String, spur_core::resource::ResourceAllocations>,
    allocated_nodelist: String,
    run_attempt: u32,
) -> AllocationRegisterOutcome {
    let mut successes = 0u32;
    let mut failures = 0u32;
    let total = dispatch_nodes.len() as u32;
    let dispatch_timeout = dispatch_deadline(&cluster);

    let mut set = tokio::task::JoinSet::new();
    for node_name in &dispatch_nodes {
        let node_info = cluster.get_node(node_name);
        let agent_addr = match node_info {
            Some(ref n) => match node_comm_http_url(n) {
                Some(url) => url,
                None => {
                    warn!(
                        job_id,
                        node = %node_name,
                        "no comm address for node, skipping allocation registration"
                    );
                    failures += 1;
                    continue;
                }
            },
            _ => {
                warn!(
                    job_id,
                    node = %node_name,
                    "no agent address for node, skipping allocation registration"
                );
                failures += 1;
                continue;
            }
        };

        let result_node = node_name.clone();
        let allocated = per_node_allocs.get(node_name).cloned().unwrap_or_default();
        let node_memory_ceiling_mb = node_info
            .as_ref()
            .map(|n| n.total_resources.memory_mb)
            .unwrap_or(0);
        let params = AllocationRegisterParams {
            job_id,
            partition: spec.partition.clone().unwrap_or_default(),
            uid: spec.uid,
            gid: spec.gid,
            user: spec.user.clone(),
            mpi: spec.mpi.clone().unwrap_or_default(),
            allocated_nodelist: allocated_nodelist.clone(),
            allocated,
            work_dir: spec.work_dir.clone(),
            run_attempt,
            node_memory_ceiling_mb,
        };
        // Held for the whole call: a cut taken before this lands must not read
        // this job's absence as meaningful — the node's own answer is what the
        // claim it takes partway through the call can be trusted about.
        let in_flight = cluster.dispatch_tracker().begin(node_name, job_id);
        set.spawn(async move {
            let _in_flight = in_flight;
            let register = register_allocation_to_agent(&agent_addr, &params);
            let result = match dispatch_timeout {
                Some(limit) => match tokio::time::timeout(limit, register).await {
                    Ok(inner) => inner,
                    Err(_) => Err(RegisterError::TimedOut(limit)),
                },
                None => register.await,
            };
            (result_node, result)
        });
    }

    let mut prolog_failed: Vec<(String, String)> = Vec::new();
    while let Some(result) = set.join_next().await {
        match result {
            Ok((_node_name, Ok(()))) => {
                successes += 1;
            }
            Ok((node_name, Err(e))) => {
                error!(
                    job_id,
                    node = %node_name,
                    error = %e,
                    "allocation registration on agent failed"
                );
                // Mirrors the launch fan-out: an unreachable node is cooled briefly, one that
                // burned a deadline is held for it, so neither is re-picked on the next tick. A
                // prolog failure is deferred to the caller, which drains the node and holds the job.
                match e {
                    RegisterError::TimedOut(limit) => cluster.cool_down_node_for(&node_name, limit),
                    RegisterError::Failed(_) => cluster.cool_down_node(&node_name),
                    RegisterError::PrologFailed(reason) => prolog_failed.push((node_name, reason)),
                }
                failures += 1;
            }
            Err(e) => {
                error!(job_id, error = %e, "allocation registration task panicked");
                failures += 1;
            }
        }
    }

    if successes == 0 && total > 0 {
        error!(job_id, failures, "all allocation registrations failed");
        AllocationRegisterOutcome::Failed { prolog_failed }
    } else if failures > 0 {
        warn!(
            job_id,
            successes, failures, "partial allocation registration failure"
        );
        AllocationRegisterOutcome::Failed { prolog_failed }
    } else {
        AllocationRegisterOutcome::AllSucceeded
    }
}

/// Release standalone srun allocations on agents after CompleteJob.
pub async fn release_srun_allocation_on_agents(
    cluster: &Arc<ClusterManager>,
    job: &spur_core::job::Job,
) {
    send_cancel_to_agents(cluster, job, 0).await;
}

/// Outcome of [`confirm_dispatch_on_nodes`]: either every assigned node
/// confirmed its LaunchJob (the job may now become visibly Running), or
/// admission was aborted and the job — which never left Pending — has
/// already been settled (requeued, held, or cancelled as appropriate).
enum DispatchConfirmOutcome {
    Confirmed,
    Aborted,
}

/// Leave a job whose run cannot be placed as resolved Pending: held when the
/// user has to change it, backed off when an agent upgrade will fix it.
fn refuse_run_placement(
    cluster: &ClusterManager,
    job: &spur_core::job::Job,
    refusal: crate::script_placement::PlacementRefusal,
) {
    use crate::script_placement::PlacementRefusal;

    let job_id = job.job_id;
    // The attempt this dispatch would have reserved.
    let run_attempt = job.run_attempt.saturating_add(1);
    match refusal {
        PlacementRefusal::Hold(detail) => {
            warn!(job_id, "{detail}");
            if let Err(e) = cluster.hold_job_for_launch_failure(job_id, Some(&detail), run_attempt)
            {
                error!(job_id, error = %e, "failed to hold job for unsupported script placement");
            }
        }
        PlacementRefusal::Backoff(detail) => {
            warn!(job_id, "{detail}");
            let _ = cluster.set_job_launch_failure_detail(job_id, detail);
            // An agent too old for the placement is not the job's fault.
            let spare_requeue_budget = cluster.take_spared_dispatch(job_id);
            if let Err(e) = cluster.backoff_pending_job_after_dispatch_failure(
                job_id,
                run_attempt,
                spare_requeue_budget,
            ) {
                error!(job_id, error = %e, "failed to back off a job whose placement was refused");
            }
        }
    }
}

/// Bound on one owner's group lookup, at submit and at start; its child is killed at the bound.
/// Past it the groups count as unreadable: a job waits at start, and submit judges the owner on
/// the other sources.
pub(crate) const OWNER_GROUP_LOOKUP_TIMEOUT: Duration = Duration::from_secs(5);

/// Backstop on a whole pass of lookups: the bound, the time to reap a killed child, and a margin.
/// Only a lookup that ignores its own bound reaches it.
const OWNER_GROUP_PASS_BACKSTOP: Duration = OWNER_GROUP_LOOKUP_TIMEOUT
    .saturating_add(crate::owner_group_lookup::REAP_GRACE)
    .saturating_add(Duration::from_secs(1));

/// Assignments earlier in the pass (prolog, dispatch) can take long, and a permission answer must
/// not be acted on long after it was read.
const OWNER_GROUPS_MAX_AGE: Duration = Duration::from_secs(10);

/// The owners' group answers one scheduler pass read before its first assignment.
#[derive(Debug)]
pub(crate) struct OwnerGroups {
    answers: HashMap<String, Result<Vec<String>, String>>,
    read_at: Instant,
}

impl OwnerGroups {
    fn from_answers_at<I>(answers: I, read_at: Instant) -> Self
    where
        I: IntoIterator<Item = (String, Result<Vec<String>, String>)>,
    {
        Self {
            answers: answers.into_iter().collect(),
            read_at,
        }
    }

    #[cfg(test)]
    pub(crate) fn from_answers<I>(answers: I) -> Self
    where
        I: IntoIterator<Item = (String, Result<Vec<String>, String>)>,
    {
        Self::from_answers_at(answers, Instant::now())
    }

    #[cfg(test)]
    pub(crate) fn none() -> Self {
        Self::from_answers(std::iter::empty())
    }

    /// Fails closed: an owner nobody looked up, or an answer that has grown stale, is unreadable.
    pub(crate) fn for_owner(&self, user: &str) -> Result<Vec<String>, String> {
        self.for_owner_at(user, Instant::now())
    }

    fn for_owner_at(&self, user: &str, now: Instant) -> Result<Vec<String>, String> {
        if now.saturating_duration_since(self.read_at) > OWNER_GROUPS_MAX_AGE {
            return Err("the owner's groups were read too long ago to rely on".to_string());
        }
        self.answers
            .get(user)
            .cloned()
            .unwrap_or_else(|| Err(format!("the groups of {user} were not looked up")))
    }
}

/// The owners whose groups this pass's start checks must read: those of assigned cluster jobs
/// whose grant does not already stand without evidence.
fn cluster_job_owners(
    auth: &spur_core::config::AuthConfig,
    pending: &[spur_core::job::Job],
    assignments: &[Assignment],
) -> BTreeSet<String> {
    if !crate::k8s_submit::owner_groups_wanted(auth) {
        return BTreeSet::new();
    }
    let auth_disabled = auth.mode == spur_core::config::AuthMode::Disabled;
    let assigned: HashSet<_> = assignments.iter().map(|a| a.job_id).collect();
    pending
        .iter()
        .filter(|job| assigned.contains(&job.job_id))
        .filter_map(|job| Some((job, job.spec.k8s.as_ref()?)))
        .filter(|(job, k8s)| {
            !crate::k8s_submit::grant_stands_without_evidence(
                &job.spec.user,
                auth_disabled,
                k8s.submit_grant_unverifiable,
            )
        })
        .map(|(job, _)| job.spec.user.clone())
        .collect()
}

/// Looks every owner up at once. A lookup that fails, panics or is still running at `deadline`
/// (its task is aborted) is an `Err` for that owner only.
async fn resolve_owner_groups<L, LFut>(
    owners: BTreeSet<String>,
    lookup: L,
    deadline: Duration,
) -> OwnerGroups
where
    L: Fn(String) -> LFut,
    LFut: std::future::Future<Output = Result<Vec<String>, String>> + Send + 'static,
{
    let read_at = Instant::now();
    let started: Vec<_> = owners
        .into_iter()
        .map(|owner| {
            let handle = tokio::spawn(lookup(owner.clone()));
            (owner, handle)
        })
        .collect();
    let deadline = tokio::time::Instant::now() + deadline;
    let mut answers = Vec::with_capacity(started.len());
    for (owner, mut handle) in started {
        let answer = match tokio::time::timeout_at(deadline, &mut handle).await {
            Ok(joined) => joined.unwrap_or_else(|e| Err(e.to_string())),
            Err(_) => {
                handle.abort();
                Err("the group lookup did not answer in time".to_string())
            }
        };
        if let Err(error) = &answer {
            debug!(%owner, %error, "could not read the owner's groups");
        }
        answers.push((owner, answer));
    }
    OwnerGroups::from_answers_at(answers, read_at)
}

/// Re-checked at start: the owner's permission may have been revoked since submit, and an agent
/// that cannot run a cluster job must not be charged for one.
pub(crate) fn cluster_job_start_refusal(
    cluster: &ClusterManager,
    spec: &spur_core::job::JobSpec,
    nodes: &[Node],
    owner_groups: &OwnerGroups,
) -> Option<crate::k8s_submit::K8sStartRefusal> {
    let k8s = spec.k8s.as_ref()?;
    // Checked here as well as at submit: a failover can leave a controller that booted without
    // the lifecycle loop.
    if !cluster.cluster_loops_started() {
        return Some(crate::k8s_submit::K8sStartRefusal::FeatureOff(
            crate::k8s_submit::FEATURE_OFF_MESSAGE.to_string(),
        ));
    }
    let config = cluster.config();
    // Honour disabled auth at start as submit does: the site turned identity off, so the owner
    // name is client-asserted and the start must not cancel what submit admitted.
    let auth_disabled = config.auth.mode == spur_core::config::AuthMode::Disabled;
    let needs_groups = crate::k8s_submit::owner_groups_wanted(&config.auth)
        && !crate::k8s_submit::grant_stands_without_evidence(
            &spec.user,
            auth_disabled,
            k8s.submit_grant_unverifiable,
        );
    let groups = if needs_groups {
        owner_groups.for_owner(&spec.user)
    } else {
        Ok(Vec::new())
    };
    let lookup_error = groups.as_ref().err().cloned();
    let evidence = crate::k8s_submit::read_owner_evidence(cluster, spec, groups);
    let refusal = crate::k8s_submit::k8s_start_refusal(spec, nodes, evidence, auth_disabled);
    if let (Some(reason), Some(crate::k8s_submit::K8sStartRefusal::OwnerUndetermined(_))) =
        (&lookup_error, &refusal)
    {
        warn!(owner = %spec.user, %reason, "the owner's groups are unreadable");
    }
    refusal
}

/// Waits for a condition outside the job's control without spending the requeue budget, so the job
/// resumes once it clears instead of parking at `max_batch_requeue`.
fn defer_job_without_spending_requeues(
    cluster: &ClusterManager,
    job: &spur_core::job::Job,
    detail: String,
) {
    let job_id = job.job_id;
    warn!(job_id, "{detail}");
    let _ = cluster.set_job_launch_failure_detail(job_id, detail);
    let run_attempt = job.run_attempt.saturating_add(1);
    if let Err(e) = cluster.backoff_pending_job_after_dispatch_failure(job_id, run_attempt, true) {
        error!(job_id, error = %e, "failed to defer a cluster job that cannot start yet");
    }
}

/// An owner who may no longer run a cluster job, or a controller that does not run them, ends the
/// job; a condition that can clear only delays it.
fn refuse_cluster_job_start(
    cluster: &ClusterManager,
    job: &spur_core::job::Job,
    refusal: crate::k8s_submit::K8sStartRefusal,
) {
    use crate::k8s_submit::K8sStartRefusal;

    let job_id = job.job_id;
    let detail = match refusal {
        K8sStartRefusal::OwnerUndetermined(detail) | K8sStartRefusal::AgentsUnsupported(detail) => {
            return defer_job_without_spending_requeues(cluster, job, detail);
        }
        K8sStartRefusal::OwnerNotPermitted(detail) | K8sStartRefusal::FeatureOff(detail) => detail,
    };
    warn!(job_id, "{detail}");
    let run_attempt = job.run_attempt.saturating_add(1);
    if let Err(e) = cluster.hold_job_for_launch_failure(job_id, Some(&detail), run_attempt) {
        error!(job_id, error = %e, "failed to record why a cluster job was refused");
    }
    if let Err(e) = cluster.cancel_job_as_system(job_id) {
        error!(job_id, error = %e, reason = %detail, "failed to cancel a refused cluster job");
    }
}

fn abort_pending_pmix_dispatch(
    cluster: &ClusterManager,
    job_id: spur_core::job::JobId,
    detail: String,
    run_attempt: u32,
) -> DispatchConfirmOutcome {
    let _ = cluster.set_job_launch_failure_detail(job_id, detail);
    if let Err(e) = cluster.backoff_pending_job_after_dispatch_failure(job_id, run_attempt, false) {
        error!(job_id, error = %e, "failed to back off after PMIx dispatch failure");
    }
    DispatchConfirmOutcome::Aborted
}

/// Dispatch a batch job to every assigned node and *wait* for every LaunchJob
/// RPC to resolve before returning anything the caller can use to flip the
/// job to Running.
///
/// The caller awaits this *before* `ClusterManager::activate_job`, so a step
/// can never target a node whose own `LaunchJob` is still in flight (the
/// srun-step startup race). Same pattern as `register_allocation_on_nodes`
/// uses for standalone srun/salloc allocations, but confirming the heavier
/// `LaunchJob` RPC (which spawns the job's process) rather than the
/// lightweight `RegisterJobAllocation`.
///
/// This closes the race for every consumer that gates on `job.state ==
/// Running` before targeting a node, not just the step-dispatch path
/// (`run_step`/`run_command`) it was written for: `exec_in_job` and
/// `create_job_step` (spurctld/server.rs) both check `job.state == Running`
/// before forwarding to an agent, and back `exec_in_job`/`interactive_session`
/// (spurd/agent_server.rs's `job_entry`) and `stream_job_output`'s attach
/// path respectively. Since Running is the single, sole signal all of these
/// checks (and the CLI's own client-side checks, for the RPCs that have no
/// controller-side proxy) rely on, and it is now unreachable before every
/// node's registration completes, none of run_command/job_entry/
/// stream_job_output's node-side lookups need a retry of their own — see the
/// comments at each of those lookups.
///
/// The job is still Pending here, so there is no Running/Failed/NodeFail
/// detour to route a partial failure through:
///   - A node whose own prolog rejected the job is drained (a per-node action,
///     independent of the job's state).
///   - If `hold_on_prolog_fail` is set (the default) and applies, the job is
///     parked the same way `scontrol hold` parks a Pending job
///     (`ClusterManager::hold_job_for_launch_failure`), since a
///     Running→Failed→Held path isn't reachable from Pending. Interactive
///     jobs are cancelled instead.
///   - Otherwise (no prolog failure, or holding is disabled) the job stays
///     Pending and is backed off by
///     `ClusterManager::backoff_pending_job_after_dispatch_failure`, as on the
///     srun-allocation path: `requeue_count` is bumped and `begin_time` pushed
///     out exponentially, and a job already at `max_batch_requeue` is held
///     (`JobHoldMaxRequeue`) instead. A dispatch whose every failed node
///     refused over reserved CPUs held under an older layout spares that budget.
#[allow(clippy::too_many_arguments)]
async fn confirm_dispatch_on_nodes(
    cluster: Arc<ClusterManager>,
    job_id: spur_core::job::JobId,
    dispatch_nodes: Vec<String>,
    spec: spur_core::job::JobSpec,
    peer_addrs: Vec<String>,
    per_node_allocs: std::collections::HashMap<String, spur_core::resource::ResourceAllocations>,
    allocated_nodelist: String,
    tasks_per_node: u32,
    run_attempt: u32,
    task_fanout: bool,
) -> DispatchConfirmOutcome {
    let mut successes = 0u32;
    let mut failures = 0u32;
    let mut reserved_held = 0u32;
    let mut prolog_failed: Vec<(String, String)> = Vec::new();
    let mut failure_categories: std::collections::BTreeMap<&'static str, u32> = Default::default();
    let mut agent_reasons = std::collections::BTreeSet::new();
    let total = dispatch_nodes.len() as u32;

    // Batch stdout/stderr live on the primary node (task_offset == 0). Capture
    // only its resolved paths; the JoinSet completes out of order, so select by
    // this flag rather than arrival order.
    let mut primary_outcome: Option<LaunchOutcome> = None;

    let pmix_tmpdir = cluster.config().mpi.pmix_tmpdir.clone();
    let modex_connect_timeout_secs = cluster.config().mpi.modex_connect_timeout_secs;
    let modex_fence_timeout_secs = cluster.config().mpi.modex_fence_timeout_secs;
    let modex_verify_timeout_secs = cluster.config().mpi.modex_verify_timeout_secs;
    let dispatch_timeout = dispatch_deadline(&cluster);

    let start_gate_timeout_secs = crate::k8s_job_lifecycle::start_gate_timeout_for(
        &spec,
        cluster.k8s_provisioning_timeout_secs(),
    );

    // As this run's reservation recorded it.
    let script_placement = cluster.get_job(job_id).map_or_else(
        || ResolvedPlacement::scanned(spec.script.as_deref()),
        |job| job.script_placement(),
    );
    let needs_pmix_prepare =
        batch_dispatched_multi_node_pmix(spec.mpi.as_deref(), spec.num_nodes, script_placement);

    let mut peer_hosts: Vec<String> = Vec::new();
    let mut node_agents: Vec<(String, String)> = Vec::new();
    for node_name in dispatch_nodes.iter() {
        let node_info = cluster.get_node(node_name);
        let (comm_host, agent_addr) = match node_info {
            Some(ref n) => match (n.comm_addr(), node_comm_http_url(n)) {
                (Some(host), Some(url)) => (host.to_string(), url),
                _ => {
                    warn!(
                        job_id,
                        node = %node_name,
                        "no comm address for node, skipping dispatch confirmation"
                    );
                    failures += 1;
                    *failure_categories.entry("no agent address").or_insert(0) += 1;
                    continue;
                }
            },
            None => {
                warn!(
                    job_id,
                    node = %node_name,
                    "no agent address for node, skipping dispatch confirmation"
                );
                failures += 1;
                *failure_categories.entry("no agent address").or_insert(0) += 1;
                continue;
            }
        };
        peer_hosts.push(comm_host);
        node_agents.push((node_name.clone(), agent_addr));
    }

    // Held across PMIx prepare (a real RPC round trip to every node, awaited
    // below before any node's per-dispatch guard opens): without this, a
    // multi-node PMIx job spends that whole window with no in-flight coverage,
    // and an orphan sweep could free the reservation mid-prepare.
    let _pmix_prepare_in_flight: Vec<_> = node_agents
        .iter()
        .map(|(node_name, _)| cluster.dispatch_tracker().begin(node_name, job_id))
        .collect();

    let execution_credential = match crate::native_keys::sign_dispatch_credential(
        &cluster.config().cluster_name,
        job_id,
        run_attempt,
        &spec,
        &per_node_allocs,
        node_agents.iter().map(|(n, _)| n.as_str()),
    ) {
        Ok(token) => token,
        Err(e) => {
            error!(job_id, error = %e, "failed to sign job execution credential");
            return abort_pending_pmix_dispatch(
                &cluster,
                job_id,
                format!("failed to sign job execution credential: {e}"),
                run_attempt,
            );
        }
    };

    let mut pmix_prepare_guard = None;

    if needs_pmix_prepare {
        if failures > 0 || node_agents.len() != dispatch_nodes.len() {
            error!(
                job_id,
                failures,
                agents = node_agents.len(),
                expected = dispatch_nodes.len(),
                "incomplete agent set for multi-node PMIx — aborting dispatch"
            );
            let detail = format!(
                "incomplete PMIx agent set: {} of {} nodes reachable",
                node_agents.len(),
                dispatch_nodes.len()
            );
            return abort_pending_pmix_dispatch(&cluster, job_id, detail, run_attempt);
        }

        if let Some(detail) = pmix_dispatch::multi_node_pmix_unsupported(
            dispatch_nodes
                .iter()
                .filter_map(|name| cluster.get_node(name).map(|node| node.source.clone())),
        ) {
            error!(job_id, "{detail}");
            let _ = cluster.set_job_launch_failure_detail(job_id, detail.clone());
            // The Held apply frees the reservation along with the hold.
            if let Err(e) = cluster.hold_job_for_launch_failure(job_id, Some(&detail), run_attempt)
            {
                error!(job_id, error = %e, "failed to hold job for unsupported multi-node PMIx");
            }
            return DispatchConfirmOutcome::Aborted;
        }

        let mut prepare_nodes = Vec::with_capacity(node_agents.len());
        for (node_idx, (node_name, agent_addr)) in node_agents.iter().enumerate() {
            let task_offset = node_idx as u32 * tasks_per_node;
            let allocated = per_node_allocs.get(node_name).cloned().unwrap_or_default();
            let delivery = cluster.node_layout_delivery(node_name);
            let node_memory_ceiling_mb = cluster
                .get_node(node_name)
                .map(|n| n.total_resources.memory_mb)
                .unwrap_or(0);
            let params = AgentDispatchParams {
                job_id,
                spec: &spec,
                peer_nodes: &peer_addrs,
                peer_hosts: &peer_hosts,
                node_index: node_idx as u32,
                task_offset,
                target_node: node_name,
                allocated: &allocated,
                allocated_nodelist: &allocated_nodelist,
                run_attempt,
                pmix_tmpdir: &pmix_tmpdir,
                task_fanout,
                modex_connect_timeout_secs,
                modex_fence_timeout_secs,
                modex_verify_timeout_secs,
                pmix_prepared: false,
                execution_credential: "",
                core_layout: delivery.layout.clone(),
                layout_revision: delivery.revision,
                node_memory_ceiling_mb,
                script_placement,
                start_gate_timeout_secs,
            };
            let pmix_plan = match build_pmix_plan_proto(&params, &spec, tasks_per_node) {
                Ok(Some(plan)) => plan,
                Ok(None) => {
                    let detail = format!("job is not configured for PMIx on node {node_name}");
                    error!(job_id, node = %node_name, "{detail}");
                    return abort_pending_pmix_dispatch(&cluster, job_id, detail, run_attempt);
                }
                Err(detail) => {
                    let detail = format!("invalid PMIx launch plan for node {node_name}: {detail}");
                    error!(job_id, node = %node_name, "{detail}");
                    return abort_pending_pmix_dispatch(&cluster, job_id, detail, run_attempt);
                }
            };
            prepare_nodes.push(PmixPrepareNode {
                node_name: node_name.clone(),
                agent_addr: agent_addr.clone(),
                pmix_plan,
            });
        }

        if let Err(detail) = pmix_dispatch::prepare_pmix_on_nodes(
            job_id,
            run_attempt,
            prepare_nodes,
            dispatch_timeout,
        )
        .await
        {
            error!(job_id, error = %detail, "PMIx prepare failed — aborting dispatch");
            return abort_pending_pmix_dispatch(
                &cluster,
                job_id,
                format!("PMIx prepare failed: {detail}"),
                run_attempt,
            );
        }
        let agent_addrs: Vec<String> = node_agents.iter().map(|(_, addr)| addr.clone()).collect();
        pmix_prepare_guard = Some(pmix_dispatch::PmixPreparedReleaseGuard::new(
            job_id,
            agent_addrs,
        ));
    }

    let mut set = tokio::task::JoinSet::new();
    for (node_idx, (node_name, agent_addr)) in node_agents.iter().enumerate() {
        let spec = spec.clone();
        let peer_addrs = peer_addrs.clone();
        let peer_hosts = peer_hosts.clone();
        let task_offset = node_idx as u32 * tasks_per_node;
        let node_index = node_idx as u32;
        let is_primary = task_offset == 0;
        let target_node = node_name.clone();
        let result_node = node_name.clone();
        let allocated = per_node_allocs.get(node_name).cloned().unwrap_or_default();
        let allocated_nodelist = allocated_nodelist.clone();
        let pmix_tmpdir = pmix_tmpdir.clone();
        let agent_addr = agent_addr.clone();
        let execution_credential = execution_credential.clone();
        let delivery = cluster.node_layout_delivery(node_name);
        let node_memory_ceiling_mb = cluster
            .get_node(node_name)
            .map(|n| n.total_resources.memory_mb)
            .unwrap_or(0);
        // Held for the whole call: a cut taken before this lands is silent about
        // the job for reasons that have nothing to do with the node dropping it.
        let in_flight = cluster.dispatch_tracker().begin(node_name, job_id);
        set.spawn(async move {
            let _in_flight = in_flight;
            let params = AgentDispatchParams {
                job_id,
                spec: &spec,
                peer_nodes: &peer_addrs,
                peer_hosts: &peer_hosts,
                node_index,
                task_offset,
                target_node: &target_node,
                allocated: &allocated,
                allocated_nodelist: &allocated_nodelist,
                run_attempt,
                pmix_tmpdir: &pmix_tmpdir,
                task_fanout,
                modex_connect_timeout_secs,
                modex_fence_timeout_secs,
                modex_verify_timeout_secs,
                pmix_prepared: needs_pmix_prepare,
                execution_credential: &execution_credential,
                core_layout: delivery.layout.clone(),
                layout_revision: delivery.revision,
                node_memory_ceiling_mb,
                script_placement,
                start_gate_timeout_secs,
            };
            let dispatch = dispatch_to_agent(&agent_addr, &params);
            // The join below drains every node, so one agent that accepts the call and never answers
            // would otherwise hold the whole scheduler loop, not just this job.
            let result = match dispatch_timeout {
                Some(limit) => match tokio::time::timeout(limit, dispatch).await {
                    Ok(result) => result,
                    Err(_) => Err(DispatchError::TimedOut(limit)),
                },
                None => dispatch.await,
            };
            (result_node, is_primary, result)
        });
    }

    while let Some(result) = set.join_next().await {
        match result {
            Ok((_node_name, is_primary, Ok(outcome))) => {
                successes += 1;
                if is_primary {
                    primary_outcome = Some(outcome);
                }
            }
            Ok((node_name, _, Err(e))) => {
                error!(job_id, node = %node_name, error = %e, "dispatch confirmation failed");
                failures += 1;
                *failure_categories.entry(e.category()).or_insert(0) += 1;
                if let Some(reason) = e.agent_reason() {
                    agent_reasons.insert(reason.to_string());
                }
                match e {
                    DispatchError::PrologFailed(reason) => {
                        prolog_failed.push((node_name, reason));
                    }
                    // Until the next heartbeat reports the blocked count, the
                    // cooldown keeps re-dispatch to this node bounded.
                    DispatchError::ReservedCpusHeld(_) => {
                        reserved_held += 1;
                        cluster.cool_down_node(&node_name)
                    }
                    DispatchError::ResourcesUnavailable(_) | DispatchError::Unreachable(_) => {
                        cluster.cool_down_node(&node_name)
                    }
                    // Held for the deadline it actually burned: while assignments are processed
                    // serially, re-picking this node stalls every job behind it, not just this one.
                    DispatchError::TimedOut(limit) => cluster.cool_down_node_for(&node_name, limit),
                    DispatchError::AgentRejected(_) | DispatchError::Other(_) => {}
                }
            }
            Err(e) => {
                error!(job_id, error = %e, "dispatch confirmation task panicked");
                failures += 1;
                *failure_categories
                    .entry("dispatch task panicked")
                    .or_insert(0) += 1;
            }
        }
    }

    if failures == 0 {
        if let Some(guard) = pmix_prepare_guard.as_mut() {
            guard.disarm();
        }
        if let Some(outcome) = primary_outcome {
            cluster.set_job_output_paths(job_id, outcome.stdout_path, outcome.stderr_path);
        }
        return DispatchConfirmOutcome::Confirmed;
    }

    warn!(
        job_id,
        successes, failures, total,
        "one or more nodes failed to confirm dispatch — aborting admission instead of partially running"
    );

    if needs_pmix_prepare {
        if let Some(guard) = pmix_prepare_guard.as_mut() {
            guard.disarm();
        }
        let agent_addrs: Vec<String> = node_agents.iter().map(|(_, addr)| addr.clone()).collect();
        pmix_dispatch::release_pmix_on_agents(&agent_addrs, job_id).await;
    }

    let mut category_summary = failure_categories
        .iter()
        .map(|(category, count)| format!("{count} {category}"))
        .collect::<Vec<_>>()
        .join(", ");
    if !agent_reasons.is_empty() {
        // Bounded: per-node reasons can differ (e.g. device ids) across a wide job.
        let shown = agent_reasons
            .iter()
            .take(MAX_REPORTED_AGENT_REASONS)
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join("; ");
        category_summary.push_str(&format!("; agent reported: {shown}"));
    }
    let confirmation_detail = if needs_pmix_prepare {
        format!(
            "PMIx dispatch confirmation failed ({successes}/{total} confirmed): {category_summary}"
        )
    } else {
        format!("dispatch confirmation failed ({successes}/{total} confirmed): {category_summary}")
    };
    let _ = cluster.set_job_launch_failure_detail(job_id, confirmation_detail.clone());

    // Every dispatched node, not just the confirmed ones: a node that timed out may have launched
    // anyway and is the likeliest to be orphaned. CancelJob is idempotent, so cancelling wide is safe.
    cancel_job_on_nodes(&cluster, job_id, run_attempt, &dispatch_nodes, 9).await;

    // Drain+hold the prolog-failing nodes before deciding the job's fate, so a
    // failing node is already out of the candidate set on the next attempt.
    if !settle_prolog_failures(
        &cluster,
        job_id,
        &spec,
        &prolog_failed,
        &confirmation_detail,
        run_attempt,
    ) {
        // Spare the budget only when every node that failed refused over
        // older-layout leftovers. The job did not cause a node's held-reserved
        // refusal, so nodes that confirmed don't matter.
        let spare_requeue_budget =
            reserved_held == failures && cluster.take_spared_dispatch(job_id);
        if let Err(e) = cluster.backoff_pending_job_after_dispatch_failure(
            job_id,
            run_attempt,
            spare_requeue_budget,
        ) {
            error!(job_id, error = %e, "failed to back off after dispatch confirmation failure");
        }
    }

    DispatchConfirmOutcome::Aborted
}

/// Watchdog: terminate running jobs that exceed their time limit.
///
/// A job past its deadline moves to COMPLETING in one replicated step, then gets
/// the graceful cancel. The agent keeps the kill-wait clock, so the controller
/// holds no timer; a job stuck in COMPLETING is the completing timeout's.
///
/// Runs every 10 seconds.
async fn enforce_time_limits(cluster: Arc<ClusterManager>, raft: Arc<RaftHandle>) {
    let mut interval = tokio::time::interval(tokio::time::Duration::from_secs(10));

    loop {
        interval.tick().await;

        if !raft.ensure_leader().await {
            continue;
        }

        let now = Utc::now();

        // Deadline enforcement: mark pending jobs whose deadline has passed
        {
            let pending = cluster.get_jobs(&JobFilter {
                states: &[spur_core::job::JobState::Pending],
                ..Default::default()
            });
            for job in &pending {
                if let Some(deadline) = job.spec.deadline {
                    if now > deadline {
                        if let Err(e) = cluster.deadline_job(job.job_id) {
                            warn!(job_id = job.job_id, error = %e, "failed to mark job DEADLINE");
                        }
                    }
                }
            }
        }

        let running = cluster.get_jobs(&JobFilter {
            states: &[spur_core::job::JobState::Running],
            ..Default::default()
        });

        for job in &running {
            expire_job_if_overdue(&cluster, job, now).await;
        }
    }
}

/// Whether the grace finalizer still owns `job`: a second kill sequence from a
/// watchdog would race it. Once the deadline and the final kill wait have both
/// passed the finalizer has failed, and the watchdogs take over as the backstop.
fn inside_preemption_grace(
    sched: &spur_core::config::SchedulerConfig,
    job: &spur_core::job::Job,
    now: DateTime<Utc>,
) -> bool {
    job.preempt_grace().is_some_and(|pending| {
        let wait = chrono::Duration::seconds(i64::from(graceful_kill_wait_secs(sched, job)));
        now < pending.deadline + wait
    })
}

/// Terminate `job` if it has outlived its time limit as of `now`. A job holding
/// no nodes will never report, so it is finalized here instead of waiting.
async fn expire_job_if_overdue(
    cluster: &Arc<ClusterManager>,
    job: &spur_core::job::Job,
    now: DateTime<Utc>,
) {
    if inside_preemption_grace(&cluster.config().scheduler, job, now) {
        return;
    }
    let (Some(time_limit), Some(start_time)) = (job.spec.time_limit, job.start_time) else {
        return;
    };
    if now < job.effective_deadline(start_time, time_limit) {
        return;
    }

    info!(
        job_id = job.job_id,
        elapsed_secs = (now - start_time).num_seconds(),
        limit_secs = time_limit.num_seconds(),
        "time limit exceeded — completing"
    );

    expire_run(cluster, job, now).await;
}

/// Record that `job`'s run timed out and stop it with the graceful cancel. The
/// kill wait is the agent's to keep; a run holding no nodes will never report,
/// so it is finalized here instead.
async fn expire_run(cluster: &Arc<ClusterManager>, job: &spur_core::job::Job, now: DateTime<Utc>) {
    match cluster.expire_time_limit(job.job_id, job.run_attempt, now) {
        Ok(true) => send_cancel_to_agents(cluster, job, 0).await,
        Ok(false) => finalize_timed_out_without_nodes(cluster, job),
        Err(e) => warn!(job_id = job.job_id, error = %e, "failed to record time limit expiry"),
    }
}

/// Finish a run the expiry left Running because it holds no nodes. Re-reads the
/// job: `false` from the expiry also means it ended or was requeued meanwhile,
/// and the replacement run must not inherit this run's timeout.
fn finalize_timed_out_without_nodes(cluster: &ClusterManager, expired: &spur_core::job::Job) {
    let still_this_run = cluster.get_job(expired.job_id).is_some_and(|job| {
        job.state == spur_core::job::JobState::Running
            && job.run_attempt == expired.run_attempt
            && job.allocated_nodes.is_empty()
    });
    if !still_this_run {
        return;
    }
    if let Err(e) = cluster.complete_job(expired.job_id, -1, spur_core::job::JobState::Timeout) {
        warn!(job_id = expired.job_id, error = %e, "failed to mark job as timed out");
    }
}

/// Reap interactive allocations (salloc/srun) whose client stopped sending
/// keepalives, mirroring Slurm's `InactiveLimit`. An idle allocation is stopped
/// the way a time limit stops a job: it moves to COMPLETING and gets the
/// graceful cancel, then ends TIMEOUT. Disabled when `inactive_limit_secs == 0`.
async fn enforce_inactive_limits(cluster: Arc<ClusterManager>, raft: Arc<RaftHandle>) {
    use spur_core::job::{JobId, JobState};

    let mut interval = tokio::time::interval(tokio::time::Duration::from_secs(10));

    // The keepalive map is not tied to a leadership term, so it is reset on a
    // follower -> leader transition (below) to drop a prior stint's stale state.
    let mut was_leader = false;

    loop {
        interval.tick().await;

        if !raft.is_leader() {
            was_leader = false;
            continue;
        }
        // A failed confirmation only skips this tick; resetting the keepalive
        // map on it would hand every idle allocation a fresh window.
        if !raft.ensure_leader().await {
            continue;
        }

        if !was_leader {
            // (Re)gained leadership: drop stale keepalives so the reap check
            // below reseeds every running allocation to a full window.
            cluster.reset_interactive_last_seen();
            was_leader = true;
        }

        let limit_secs = cluster.config().scheduler.inactive_limit_secs;
        let now = Utc::now();

        let running: Vec<_> = cluster
            .get_jobs(&JobFilter {
                states: &[JobState::Running],
                ..Default::default()
            })
            .into_iter()
            .filter(|j| j.spec.interactive || j.spec.srun_job)
            .collect();
        let ids: Vec<JobId> = running.iter().map(|j| j.job_id).collect();
        let keepalive_capable: HashSet<JobId> = running
            .iter()
            .filter(|j| j.spec.client_keepalive)
            .map(|j| j.job_id)
            .collect();

        // Prunes the keepalive map every tick; returns candidates only when
        // the limit is enabled and the client is keepalive-capable.
        let stale = cluster.interactive_reap_candidates(&ids, &keepalive_capable, now, limit_secs);

        let by_id: HashMap<JobId, &spur_core::job::Job> =
            running.iter().map(|j| (j.job_id, j)).collect();

        for job_id in stale {
            let Some(job) = by_id.get(&job_id) else {
                continue;
            };
            reap_inactive_job(&cluster, job, limit_secs, now).await;
        }
    }
}

/// Stop one idle allocation: it leaves Running at once, so it is not a
/// candidate again and a client that reconnects later cannot save it.
async fn reap_inactive_job(
    cluster: &Arc<ClusterManager>,
    job: &spur_core::job::Job,
    limit_secs: u32,
    now: DateTime<Utc>,
) {
    if inside_preemption_grace(&cluster.config().scheduler, job, now) {
        return;
    }
    info!(
        job_id = job.job_id,
        limit_secs, "interactive allocation idle past InactiveLimit — completing"
    );
    expire_run(cluster, job, now).await;
}

/// Force-finish jobs stuck in COMPLETING past `complete_wait_secs`.
async fn enforce_completing_timeout(cluster: Arc<ClusterManager>, raft: Arc<RaftHandle>) {
    let mut interval = tokio::time::interval(tokio::time::Duration::from_secs(10));

    loop {
        interval.tick().await;

        if !raft.ensure_leader().await {
            continue;
        }

        let now = Utc::now();
        let wait = chrono::Duration::seconds(cluster.config().scheduler.complete_wait_secs as i64);

        let completing = cluster.get_jobs(&JobFilter {
            states: &[spur_core::job::JobState::Completing],
            ..Default::default()
        });

        for job in completing {
            if !completing_job_is_overdue(&job, now, wait) {
                crate::server::confirm_steps_on_kept_nodes(&cluster, &job);
                continue;
            }
            if job.end_time.is_none() {
                warn!(
                    job_id = job.job_id,
                    "job is COMPLETING with no end time — force-finishing"
                );
            }
            force_finish_completing_job(&cluster, &job).await;
        }
    }
}

/// Whether a COMPLETING job has waited long enough to be force-finished. No
/// production path leaves the end time unset, so a missing one is corrupt state.
fn completing_job_is_overdue(
    job: &spur_core::job::Job,
    now: DateTime<Utc>,
    wait: chrono::Duration,
) -> bool {
    let Some(end_time) = job.end_time else {
        return true;
    };
    now - end_time >= wait
}

/// Force-finishes a job stuck in Completing past `complete_wait_secs`. Cancels
/// unconfirmed nodes in the background so a slow cancel can't race this verdict.
async fn force_finish_completing_job(cluster: &Arc<ClusterManager>, job: &spur_core::job::Job) {
    let missing: Vec<_> = job
        .allocated_nodes
        .iter()
        .filter(|n| !job.node_completions.contains_key(*n))
        .cloned()
        .collect();
    // A node kept for a step that never ended is as unconfirmed as one that never reported.
    let unconfirmed: Vec<String> = missing.iter().chain(&job.retained_nodes).cloned().collect();

    for node in &unconfirmed {
        if let Err(error) = cluster.quarantine_node(
            node,
            "job cleanup was not confirmed before completion timeout",
        ) {
            warn!(job_id = job.job_id, node, %error, "cannot quarantine unconfirmed node; retaining job resources");
            return;
        }
    }

    let spur_core::job::ReportedOutcome {
        mut state,
        mut exit_code,
        mut signal,
        ..
    } = job.reported_outcome();
    if job.node_completions.is_empty() {
        state = spur_core::job::JobState::Failed;
        exit_code = -1;
        signal = 0;
    } else if !missing.is_empty() {
        warn!(
            job_id = job.job_id,
            missing = ?missing,
            reported = job.node_completions.len(),
            expected = job.allocated_nodes.len(),
            "completing timeout — not all nodes reported"
        );
        // A node that never confirmed its cleanup cannot let the run end as a
        // success, though what the reports did say is kept.
        if state == spur_core::job::JobState::Completed {
            state = spur_core::job::JobState::Failed;
        }
        if exit_code == 0 && signal == 0 {
            exit_code = 1;
        }
    }

    let unreported_nodes = missing;
    if !unconfirmed.is_empty() {
        let cluster = cluster.clone();
        let job_id = job.job_id;
        let run_attempt = job.run_attempt;
        tokio::spawn(async move {
            cancel_job_on_nodes(&cluster, job_id, run_attempt, &unconfirmed, 9).await;
        });
    }

    info!(
        job_id = job.job_id,
        state = ?state,
        exit_code,
        signal,
        "completing timeout expired — force-finishing job"
    );

    if let Err(e) = cluster.complete_job_with(
        job.job_id,
        exit_code,
        state,
        JobEndFacts {
            unreported_nodes,
            signal: Some(signal),
            ..Default::default()
        },
    ) {
        warn!(
            job_id = job.job_id,
            error = %e,
            "failed to force-finish job after completing timeout"
        );
    }
}

fn spawn_power_command(cmd: &str, node_name: &str, action: &str) {
    let cmd = cmd.to_owned();
    let node_name = node_name.to_owned();
    let action = action.to_owned();
    tokio::spawn(async move {
        if let Err(e) = tokio::process::Command::new("sh")
            .args(["-c", &cmd])
            .status()
            .await
        {
            warn!(node = %node_name, error = %e, action = %action, "power command failed");
        }
    });
}

/// Power management: suspend idle nodes and resume them when jobs are pending.
///
/// Disabled when `power.suspend_timeout_secs` is not set in the config.
async fn manage_power(cluster: Arc<ClusterManager>, raft: Arc<RaftHandle>) {
    // Whether power management runs at all (and its idle timeout) is decided
    // once here; toggling power on/off or changing the timeout needs a restart.
    // The suspend/resume *commands* below are read live each cycle.
    let suspend_timeout = match cluster.config().power.suspend_timeout_secs {
        Some(t) => t,
        None => return,
    };

    let mut interval = tokio::time::interval(tokio::time::Duration::from_secs(60));
    info!(suspend_timeout, "power management enabled");

    loop {
        interval.tick().await;

        if !raft.ensure_leader().await {
            continue;
        }

        let now = Utc::now();
        let nodes = cluster.get_nodes();

        // Suspend idle nodes that have been idle longer than the timeout
        for node in &nodes {
            if node.state != spur_core::node::NodeState::Idle {
                continue;
            }
            let Some(last_busy) = node.last_busy else {
                continue;
            };
            if (now - last_busy).num_seconds() as u64 <= suspend_timeout {
                continue;
            }
            info!(node = %node.name, "suspending idle node (power saving)");
            let _ = cluster.update_node_state(
                &node.name,
                spur_core::node::NodeState::Suspended,
                Some("Power saving".into()),
                Some(0),
            );
            if let Some(ref cmd) = cluster.config().power.suspend_command {
                spawn_power_command(&cmd.replace("{node}", &node.name), &node.name, "suspend");
            }
        }

        // Resume suspended nodes if there are pending jobs
        let pending = cluster.pending_jobs();
        if !pending.is_empty() {
            for node in &nodes {
                if node.state != spur_core::node::NodeState::Suspended {
                    continue;
                }
                info!(node = %node.name, "resuming suspended node for pending jobs");
                let _ = cluster.update_node_state(
                    &node.name,
                    spur_core::node::NodeState::Idle,
                    None,
                    None,
                );
                if let Some(ref cmd) = cluster.config().power.resume_command {
                    spawn_power_command(&cmd.replace("{node}", &node.name), &node.name, "resume");
                }
            }
        }
    }
}

/// What a preemption owes the victim's agents once its write applies.
enum VictimFollowUp {
    Cancel {
        job_id: spur_core::job::JobId,
        run_attempt: u32,
        nodes: Vec<String>,
    },
    Suspend(Box<spur_core::job::Job>),
    /// Only owed if the grace entry applied: a replayed or superseded one has
    /// no warning to send.
    Warn {
        job_id: spur_core::job::JobId,
        run_attempt: u32,
        nodes: Vec<String>,
    },
}

impl VictimFollowUp {
    /// Whether the entry's apply took effect: one that was refused (the run
    /// moved on, or an admin suspend won the race) leaves nothing to follow up.
    fn owed(&self, resp: &crate::raft::ClientResponse) -> bool {
        match self {
            Self::Cancel { .. } => resp.preempt_applied,
            Self::Suspend(_) => resp.suspend_applied,
            Self::Warn { .. } => resp.preempt_signal_applied,
        }
    }
}

/// Carries out a preemption whose write applied only after `propose` gave up waiting.
fn follow_late_preemption(
    cluster: &Arc<ClusterManager>,
    err: &anyhow::Error,
    then: VictimFollowUp,
) {
    let Some(late) = err.downcast_ref::<crate::cluster::OutcomeUnknown>() else {
        return;
    };
    let cluster = cluster.clone();
    late.on_late_apply(move |resp| async move {
        cluster.run_all_finalized_side_effects(&resp);
        if !then.owed(&resp) {
            return;
        }
        match then {
            VictimFollowUp::Cancel {
                job_id,
                run_attempt,
                nodes,
            } => cancel_job_on_nodes(&cluster, job_id, run_attempt, &nodes, 0).await,
            VictimFollowUp::Suspend(job) => send_suspend_to_agents(&cluster, &job, false).await,
            VictimFollowUp::Warn {
                job_id,
                run_attempt,
                nodes,
            } => send_preemption_warning(&cluster, job_id, run_attempt, &nodes).await,
        }
    });
}

/// Cancels the old run of an admin requeue whose write applied after its RPC gave up.
pub(crate) fn follow_late_requeue(
    cluster: &Arc<ClusterManager>,
    late: &crate::cluster::LateRequeue,
) {
    let Some(killed) = late.killed.clone() else {
        return;
    };
    let cluster = cluster.clone();
    late.write.on_late_apply(move |resp| async move {
        finish_late_requeue(&cluster, &killed, &resp).await;
    });
}

/// The job may already be running again by now, so the cancel goes to the old attempt only.
async fn finish_late_requeue(
    cluster: &Arc<ClusterManager>,
    killed: &spur_core::job::Job,
    resp: &crate::raft::ClientResponse,
) {
    cluster.run_all_finalized_side_effects(resp);
    if !resp
        .jobs_finalized
        .iter()
        .any(|f| f.job_id == killed.job_id)
    {
        return;
    }
    cluster.scheduler_notify.notify_one();
    send_cancel_to_agents(cluster, killed, 0).await;
}

/// Sends the signal of a suspend or resume whose write applied late, if the job is still in `want`.
pub(crate) fn follow_late_suspend(
    cluster: &Arc<ClusterManager>,
    err: &anyhow::Error,
    job_id: spur_core::job::JobId,
    want: spur_core::job::JobState,
) {
    let Some(late) = err.downcast_ref::<crate::cluster::OutcomeUnknown>() else {
        return;
    };
    let cluster = cluster.clone();
    late.on_late_apply(move |_| async move {
        let Some(job) = cluster.get_job(job_id).filter(|j| j.state == want) else {
            return;
        };
        let resume = want == spur_core::job::JobState::Running;
        send_suspend_to_agents(&cluster, &job, resume).await;
    });
}

/// Send CancelJob RPC to all agents for a job with a specific signal.
pub async fn send_cancel_to_agents(
    cluster: &Arc<ClusterManager>,
    job: &spur_core::job::Job,
    signal: i32,
) {
    send_cancel_to_nodes(
        cluster,
        job.job_id,
        job.run_attempt,
        &job.allocated_nodes,
        signal,
    )
    .await;
}

/// Send CancelJob RPC to an explicit set of nodes for a job with a specific
/// signal. Callers that already know which nodes ran the job (e.g. a dispatch
/// loop) should use this instead of `send_cancel_to_agents` so the cancel
/// isn't at the mercy of `job.allocated_nodes` having been mutated in the
/// meantime (e.g. cleared by a requeue-on-eviction side effect).
///
/// Fire-and-forget: each node's cancel runs on its own task and this returns
/// immediately. Use `cancel_job_on_nodes` when the cancel must be delivered
/// before subsequent work (e.g. a requeue that could re-dispatch the job).
pub async fn send_cancel_to_nodes(
    cluster: &Arc<ClusterManager>,
    job_id: spur_core::job::JobId,
    run_attempt: u32,
    node_names: &[String],
    signal: i32,
) {
    let kill_wait_secs = cancel_kill_wait_secs(cluster, job_id, signal);
    for agent_addr in cancel_agent_addrs(cluster, job_id, node_names) {
        tokio::spawn(cancel_one_agent(
            agent_addr,
            job_id,
            run_attempt,
            signal,
            kill_wait_secs,
        ));
    }
}

pub(crate) const SIGKILL: i32 = 9;
/// Caps the kills one removed-node report can trigger.
const MAX_REMOVED_NODE_KILLS: usize = 64;

/// SIGKILL `runs` at `node`'s address, for a node already gone from the node table.
pub fn spawn_kill_runs_on_node(node: &Node, runs: &[(spur_core::job::JobId, u32)]) {
    let Some(agent_addr) = node_comm_http_url(node) else {
        warn!(node = %node.name, "no comm address — cannot kill runs on removed node");
        return;
    };
    spawn_kill_runs_at(agent_addr, runs);
}

/// SIGKILL `runs` at `agent_addr` over one connection, deduplicated and capped.
pub fn spawn_kill_runs_at(agent_addr: String, runs: &[(spur_core::job::JobId, u32)]) {
    let mut runs = runs.to_vec();
    runs.sort_unstable();
    runs.dedup();
    runs.truncate(MAX_REMOVED_NODE_KILLS);
    if runs.is_empty() {
        return;
    }
    tokio::spawn(async move {
        let kill = async {
            let mut client = crate::agent_client::connect(agent_addr.clone()).await?;
            for (job_id, run_attempt) in runs {
                client
                    .cancel_job(AgentCancelJobRequest {
                        job_id,
                        signal: SIGKILL,
                        run_attempt,
                        kill_wait_secs: 0,
                    })
                    .await?;
                debug!(job_id, run_attempt, agent = %agent_addr, "killed run on removed node");
            }
            anyhow::Ok(())
        };
        match tokio::time::timeout(CANCEL_RPC_TIMEOUT, kill).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                warn!(agent = %agent_addr, %error, "could not kill runs on removed node")
            }
            Err(_) => warn!(agent = %agent_addr, "killing runs on removed node timed out"),
        }
    });
}

/// The kill wait a cancel carries: only a graceful cancel (`signal == 0`) has a
/// window. The job is read at send time, so a run since marked timed out gets
/// the timeout wait.
fn cancel_kill_wait_secs(
    cluster: &ClusterManager,
    job_id: spur_core::job::JobId,
    signal: i32,
) -> u32 {
    if signal != 0 {
        return 0;
    }
    let sched = &cluster.config().scheduler;
    match cluster.get_job(job_id) {
        Some(job) => graceful_kill_wait_secs(sched, &job),
        None => sched.effective_kill_wait_secs(),
    }
}

/// The SIGTERM-to-SIGKILL wait of a graceful cancel: a run stopped by its time
/// or inactivity limit gets the timeout wait, every other cancel the kill wait.
pub(crate) fn graceful_kill_wait_secs(
    sched: &spur_core::config::SchedulerConfig,
    job: &spur_core::job::Job,
) -> u32 {
    if job.time_limit_signaled_at.is_some() {
        sched.effective_timeout_kill_wait_secs()
    } else {
        sched.effective_kill_wait_secs()
    }
}

/// Like `send_cancel_to_nodes`, but awaits delivery of every cancel before
/// returning so the caller can establish a happens-before ordering against
/// later actions. Each RPC is bounded by `CANCEL_RPC_TIMEOUT` so an
/// unreachable agent can't stall the caller indefinitely.
pub async fn cancel_job_on_nodes(
    cluster: &Arc<ClusterManager>,
    job_id: spur_core::job::JobId,
    run_attempt: u32,
    node_names: &[String],
    signal: i32,
) {
    let kill_wait_secs = cancel_kill_wait_secs(cluster, job_id, signal);
    let mut set = tokio::task::JoinSet::new();
    for agent_addr in cancel_agent_addrs(cluster, job_id, node_names) {
        set.spawn(cancel_one_agent(
            agent_addr,
            job_id,
            run_attempt,
            signal,
            kill_wait_secs,
        ));
    }
    while set.join_next().await.is_some() {}
}

/// Cancel every orphaned reservation's old attempt on its nodes before freeing
/// the charge, so a `RegisterJobAllocation` an agent already accepted is told
/// to let go instead of surviving a redispatch under a new attempt.
pub async fn sweep_orphaned_placements(cluster: &Arc<ClusterManager>) {
    for (job_id, run_attempt, nodes) in cluster.orphaned_placements() {
        cancel_job_on_nodes(cluster, job_id, run_attempt, &nodes, 9).await;
    }
    cluster.abort_orphaned_placements();
}

/// Give up a reservation whose dispatch never confirmed, or the slice stays
/// charged to a job that never got past this attempt. A dispatch-confirmation
/// failure before `activate_job` releases the same charge via
/// `backoff_pending_job_after_dispatch_failure` instead of this helper.
fn abort_placement(cluster: &Arc<ClusterManager>, job_id: spur_core::job::JobId, run_attempt: u32) {
    if let Err(error) = cluster.abort_placement(job_id, run_attempt, false) {
        warn!(job_id, %error, "could not give up a reservation; it stays charged");
    }
}

/// Cancel an in-flight srun step on the given nodes without tearing down the
/// allocation job process (batch script / companion hold).
pub async fn cancel_step_on_nodes(
    cluster: &Arc<ClusterManager>,
    job_id: spur_core::job::JobId,
    run_attempt: u32,
    step_id: u32,
    node_names: &[String],
    signal: i32,
) {
    let mut set = tokio::task::JoinSet::new();
    for agent_addr in cancel_agent_addrs(cluster, job_id, node_names) {
        set.spawn(cancel_one_step_agent(
            agent_addr,
            job_id,
            run_attempt,
            step_id,
            signal,
        ));
    }
    while set.join_next().await.is_some() {}
}

/// Deliver one CancelStep RPC, bounded by `CANCEL_RPC_TIMEOUT`.
async fn cancel_one_step_agent(
    agent_addr: String,
    job_id: spur_core::job::JobId,
    run_attempt: u32,
    step_id: u32,
    signal: i32,
) {
    use spur_proto::proto::CancelStepRequest;

    let attempt = async {
        match crate::agent_client::connect(agent_addr.clone()).await {
            Ok(mut client) => {
                if let Err(e) = client
                    .cancel_step(CancelStepRequest {
                        job_id,
                        step_id,
                        signal,
                        run_attempt,
                    })
                    .await
                {
                    warn!(
                        job_id,
                        step_id,
                        signal,
                        agent = %agent_addr,
                        error = %e,
                        "CancelStep RPC failed"
                    );
                } else {
                    info!(job_id, step_id, signal, agent = %agent_addr, "sent CancelStep");
                }
            }
            Err(e) => {
                warn!(
                    job_id,
                    step_id,
                    agent = %agent_addr,
                    error = %e,
                    "failed to connect to agent for step cancel"
                );
            }
        }
    };
    if tokio::time::timeout(CANCEL_RPC_TIMEOUT, attempt)
        .await
        .is_err()
    {
        warn!(
            job_id,
            step_id,
            agent = %agent_addr,
            "CancelStep RPC timed out"
        );
    }
}

/// Resolve `node_names` to agent URLs, logging and skipping any node whose
/// address is unknown.
fn cancel_agent_addrs(
    cluster: &Arc<ClusterManager>,
    job_id: spur_core::job::JobId,
    node_names: &[String],
) -> Vec<String> {
    resolve_agents(cluster, job_id, node_names)
        .into_iter()
        .map(|(addr, _)| addr)
        .collect()
}

/// Like `cancel_agent_addrs`, but keeps each node so callers can look at what
/// its agent supports.
fn resolve_agents(
    cluster: &Arc<ClusterManager>,
    job_id: spur_core::job::JobId,
    node_names: &[String],
) -> Vec<(String, Node)> {
    let mut agents = Vec::with_capacity(node_names.len());
    for node_name in node_names {
        let Some(node) = cluster.get_node(node_name) else {
            warn!(
                job_id,
                node = %node_name,
                "no agent address — cannot reach node for job"
            );
            continue;
        };
        let Some(url) = node_comm_http_url(&node) else {
            warn!(
                job_id,
                node = %node_name,
                "no comm address — cannot reach node for job"
            );
            continue;
        };
        agents.push((url, node));
    }
    agents
}

/// Deliver one CancelJob RPC, bounded by `CANCEL_RPC_TIMEOUT`. Errors and
/// timeouts are logged, never propagated: a cancel is best-effort cleanup and
/// must not block the caller past the timeout.
async fn cancel_one_agent(
    agent_addr: String,
    job_id: spur_core::job::JobId,
    run_attempt: u32,
    signal: i32,
    kill_wait_secs: u32,
) {
    let attempt = async {
        match crate::agent_client::connect(agent_addr.clone()).await {
            Ok(mut client) => {
                if let Err(e) = client
                    .cancel_job(AgentCancelJobRequest {
                        job_id,
                        signal,
                        run_attempt,
                        kill_wait_secs,
                    })
                    .await
                {
                    warn!(
                        job_id,
                        signal,
                        agent = %agent_addr,
                        error = %e,
                        "CancelJob RPC failed"
                    );
                } else {
                    info!(job_id, signal, agent = %agent_addr, "sent CancelJob");
                }
            }
            Err(e) => {
                warn!(
                    job_id,
                    agent = %agent_addr,
                    error = %e,
                    "failed to connect to agent for cancel"
                );
            }
        }
    };
    if tokio::time::timeout(CANCEL_RPC_TIMEOUT, attempt)
        .await
        .is_err()
    {
        warn!(
            job_id,
            agent = %agent_addr,
            "CancelJob RPC timed out"
        );
    }
}

/// Deliver `signals`, in order, to every node in `node_names` without any of the
/// agent's termination escalation. Nodes run concurrently on their own tasks and
/// this returns immediately; each RPC is bounded by `CANCEL_RPC_TIMEOUT`.
pub(crate) async fn send_signal_to_nodes(
    cluster: &Arc<ClusterManager>,
    job_id: spur_core::job::JobId,
    run_attempt: u32,
    node_names: &[String],
    signals: &[i32],
    target: SignalTarget,
) {
    for (agent_addr, node) in resolve_agents(cluster, job_id, node_names) {
        if !node.supports(spur_core::node::CAP_SIGNAL_JOB) {
            warn!(
                job_id,
                node = %node.name,
                ?target,
                "agent does not support SignalJob — skipping signal"
            );
            continue;
        }
        tokio::spawn(signal_one_agent(
            agent_addr,
            job_id,
            run_attempt,
            signals.to_vec(),
            target,
        ));
    }
}

/// What a `SignalJob` reply means for the run it was meant to warn.
#[derive(Debug, PartialEq, Eq)]
enum SignalOutcome {
    Delivered,
    /// The agent holds nothing of the job, so nobody was warned.
    NoSuchJob,
    Failed(String),
}

fn signal_outcome<T>(result: Result<T, tonic::Status>) -> SignalOutcome {
    match result {
        Ok(_) => SignalOutcome::Delivered,
        Err(status) if status.code() == tonic::Code::NotFound => SignalOutcome::NoSuchJob,
        Err(status) => SignalOutcome::Failed(status.to_string()),
    }
}

/// Deliver `signals` to one agent through `SignalJob`, in order. A failed
/// signal is logged and the rest still go out: they are independent warnings,
/// not steps that depend on each other.
async fn signal_one_agent(
    agent_addr: String,
    job_id: spur_core::job::JobId,
    run_attempt: u32,
    signals: Vec<i32>,
    target: SignalTarget,
) {
    for signal in signals {
        let attempt = async {
            let mut client = match crate::agent_client::connect(agent_addr.clone()).await {
                Ok(client) => client,
                Err(e) => {
                    warn!(
                        job_id,
                        agent = %agent_addr,
                        error = %e,
                        "failed to connect to agent for signal"
                    );
                    return;
                }
            };
            let request = AgentSignalJobRequest {
                job_id,
                run_attempt,
                signal,
                target: target as i32,
            };
            match signal_outcome(client.signal_job(request).await) {
                SignalOutcome::Delivered => {
                    info!(job_id, signal, ?target, agent = %agent_addr, "sent SignalJob")
                }
                SignalOutcome::NoSuchJob => warn!(
                    job_id,
                    signal,
                    agent = %agent_addr,
                    "agent has no such job — SignalJob delivered nothing"
                ),
                SignalOutcome::Failed(e) => warn!(
                    job_id,
                    signal,
                    agent = %agent_addr,
                    error = %e,
                    "SignalJob RPC failed"
                ),
            }
        };
        if tokio::time::timeout(CANCEL_RPC_TIMEOUT, attempt)
            .await
            .is_err()
        {
            warn!(job_id, signal, agent = %agent_addr, "SignalJob RPC timed out");
        }
    }
}

/// Dispatch suspend (SIGSTOP) or resume (SIGCONT) to every allocated node.
pub async fn send_suspend_to_agents(
    cluster: &Arc<ClusterManager>,
    job: &spur_core::job::Job,
    resume: bool,
) {
    for node_name in &job.allocated_nodes {
        let node_info = cluster.get_node(node_name);
        let agent_addr = match node_info {
            Some(ref n) => match node_comm_http_url(n) {
                Some(url) => url,
                None => {
                    warn!(job_id = job.job_id, node = %node_name,
                        "no comm address — cannot suspend/resume job on node");
                    continue;
                }
            },
            _ => {
                warn!(job_id = job.job_id, node = %node_name,
                    "no agent address — cannot suspend/resume job on node");
                continue;
            }
        };
        let job_id = job.job_id;
        tokio::spawn(async move {
            match crate::agent_client::connect(agent_addr.clone()).await {
                Ok(mut client) => {
                    if let Err(e) = client
                        .suspend_job(AgentSuspendJobRequest { job_id, resume })
                        .await
                    {
                        warn!(job_id, resume, agent = %agent_addr, error = %e, "SuspendJob RPC failed");
                    } else {
                        info!(job_id, resume, agent = %agent_addr, "sent SuspendJob");
                    }
                }
                Err(e) => {
                    warn!(job_id, agent = %agent_addr, error = %e,
                        "failed to connect to agent for suspend/resume");
                }
            }
        });
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use spur_core::device::Device;
    use spur_core::job::{Job, JobSpec};
    use spur_core::resource::{
        build_exclusive_allocation, build_node_allocation, ResourceAllocations, ResourceSet,
    };
    use std::collections::HashMap;

    #[test]
    fn federation_forward_conversion_carries_the_k8s_request() {
        let spec = JobSpec {
            k8s: Some(spur_core::k8s_job::K8sJobSpec {
                name: "dev".into(),
                distro: spur_core::k8s_job::K8sDistro::K0s,
                control_plane: 3,
                submit_grant_unverifiable: false,
            }),
            ..Default::default()
        };
        let wire = core_spec_to_proto(&spec)
            .k8s
            .expect("k8s request forwarded");
        assert_eq!(wire.name, "dev");
        assert_eq!(wire.distro, "k0s");
        assert_eq!(wire.control_plane, 3);
        assert!(core_spec_to_proto(&JobSpec::default()).k8s.is_none());
    }

    #[test]
    fn stall_reporter_reports_a_stalled_leader_once_per_window() {
        let threshold = Duration::from_secs(300);
        let mark = Instant::now();
        let stalled = mark + threshold;
        let mut reporter = StallReporter::default();

        assert_eq!(reporter.observe(mark, mark, true, threshold), None);
        assert_eq!(
            reporter.observe(mark, stalled, true, threshold),
            Some(threshold)
        );
        assert_eq!(
            reporter.observe(mark, stalled + Duration::from_secs(1), true, threshold),
            None,
            "already reported within this window"
        );
        let next_window = stalled + threshold;
        assert_eq!(
            reporter.observe(mark, next_window, true, threshold),
            Some(next_window - mark)
        );
    }

    #[test]
    fn stall_reporter_stays_quiet_on_a_follower() {
        let threshold = Duration::from_secs(300);
        let mark = Instant::now();
        let mut reporter = StallReporter::default();
        assert_eq!(
            reporter.observe(mark, mark + threshold * 3, false, threshold),
            None
        );
    }

    #[test]
    fn stall_threshold_outlasts_an_idle_tick_and_a_full_dispatch() {
        let secs = Duration::from_secs;
        assert_eq!(stall_threshold(secs(1), None), MIN_STALL_THRESHOLD);
        assert_eq!(stall_threshold(secs(600), None), secs(1200));
        assert_eq!(
            stall_threshold(secs(1), Some(secs(300))),
            secs(600) + STALL_CHECK_INTERVAL
        );
    }

    #[test]
    fn unconfirmed_leadership_is_not_progress() {
        assert!(wake_is_progress(true, true));
        assert!(
            wake_is_progress(false, false),
            "a follower has nothing to do"
        );
        assert!(
            !wake_is_progress(false, true),
            "a leader that cannot confirm itself schedules nothing"
        );
    }

    fn job_with_spec(mut spec: JobSpec) -> Job {
        spec.cpus_per_task = spec.cpus_per_task.max(1);
        spec.num_tasks = spec.num_tasks.max(1);
        spec.num_nodes = spec.num_nodes.max(1);
        Job::new(1, spec)
    }

    const TEST_KILL_WAIT_SECS: u32 = 30;
    const TEST_TIMEOUT_KILL_WAIT_SECS: u32 = 45;

    fn running_job_on(node: &str, start: DateTime<Utc>, minutes: i64) -> Job {
        let mut job = job_with_spec(JobSpec {
            time_limit: Some(chrono::Duration::minutes(minutes)),
            ..Default::default()
        });
        job.state = spur_core::job::JobState::Running;
        job.start_time = Some(start);
        job.allocated_nodes = vec![node.to_string()];
        job
    }

    #[test]
    fn effective_grace_caps_at_remaining_time() {
        let now = Utc::now();
        let job = running_job_on("n1", now - chrono::Duration::seconds(480), 10);
        assert_eq!(effective_grace_secs(600, &job, now), 120);
    }

    #[test]
    fn effective_grace_keeps_a_grace_shorter_than_the_remaining_time() {
        let now = Utc::now();
        let job = running_job_on("n1", now, 10);
        assert_eq!(effective_grace_secs(90, &job, now), 90);
    }

    #[test]
    fn effective_grace_without_time_limit_is_uncapped() {
        let now = Utc::now();
        let mut job = running_job_on("n1", now, 10);
        job.spec.time_limit = None;
        assert_eq!(effective_grace_secs(600, &job, now), 600);
    }

    #[test]
    fn effective_grace_is_zero_past_the_limit() {
        let now = Utc::now();
        let job = running_job_on("n1", now - chrono::Duration::minutes(11), 10);
        assert_eq!(effective_grace_secs(600, &job, now), 0);
    }

    #[test]
    fn effective_grace_extends_the_cap_by_suspended_time() {
        let now = Utc::now();
        let mut job = running_job_on("n1", now - chrono::Duration::seconds(480), 10);
        job.suspended_secs = 60;
        assert_eq!(effective_grace_secs(600, &job, now), 180);
    }

    fn node_with(name: &str, source: NodeSource, capabilities: &[&str]) -> Node {
        let mut node = Node::new(name.into(), spur_core::resource::ResourceSet::default());
        node.source = source;
        node.capabilities = capabilities.iter().map(|c| c.to_string()).collect();
        node
    }

    #[test]
    fn grace_is_eligible_on_capable_native_nodes() {
        use spur_core::partition::PreemptMode;
        let job = running_job_on("n1", Utc::now(), 10);
        let nodes = [node_with(
            "n1",
            NodeSource::NativeHost,
            &[spur_core::node::CAP_SIGNAL_JOB],
        )];
        assert!(grace_eligible(&job, PreemptMode::Cancel, &nodes));
        assert!(grace_eligible(&job, PreemptMode::Requeue, &nodes));
    }

    #[test]
    fn grace_is_never_eligible_for_suspend() {
        use spur_core::partition::PreemptMode;
        let job = running_job_on("n1", Utc::now(), 10);
        let nodes = [node_with(
            "n1",
            NodeSource::NativeHost,
            &[spur_core::node::CAP_SIGNAL_JOB],
        )];
        assert!(!grace_eligible(&job, PreemptMode::Suspend, &nodes));
    }

    #[test]
    fn grace_is_not_eligible_on_a_kubernetes_node() {
        use spur_core::partition::PreemptMode;
        let job = running_job_on("n1", Utc::now(), 10);
        let nodes = [node_with(
            "n1",
            NodeSource::Kubernetes {
                namespace: "ns".into(),
            },
            &[spur_core::node::CAP_SIGNAL_JOB],
        )];
        assert!(!grace_eligible(&job, PreemptMode::Cancel, &nodes));
    }

    #[test]
    fn grace_needs_every_allocated_node_to_support_signal_job() {
        use spur_core::partition::PreemptMode;
        let mut job = running_job_on("n1", Utc::now(), 10);
        job.allocated_nodes.push("n2".into());
        let nodes = [
            node_with(
                "n1",
                NodeSource::NativeHost,
                &[spur_core::node::CAP_SIGNAL_JOB],
            ),
            node_with("n2", NodeSource::NativeHost, &[]),
        ];
        assert!(!grace_eligible(&job, PreemptMode::Cancel, &nodes));
    }

    #[test]
    fn grace_is_not_eligible_when_an_allocated_node_is_unknown() {
        use spur_core::partition::PreemptMode;
        let job = running_job_on("n1", Utc::now(), 10);
        assert!(!grace_eligible(&job, PreemptMode::Cancel, &[]));
    }

    #[test]
    fn a_victim_grace_of_zero_stays_zero_whatever_the_nodes() {
        use spur_core::partition::PreemptMode;
        let now = Utc::now();
        let job = running_job_on("n1", now, 10);
        let nodes = [node_with(
            "n1",
            NodeSource::NativeHost,
            &[spur_core::node::CAP_SIGNAL_JOB],
        )];
        assert_eq!(
            victim_grace_secs(&job, PreemptMode::Cancel, 0, &nodes, now),
            0
        );
        assert_eq!(
            victim_grace_secs(&job, PreemptMode::Cancel, 45, &nodes, now),
            45
        );
        assert_eq!(
            victim_grace_secs(&job, PreemptMode::Suspend, 45, &nodes, now),
            0
        );
    }

    #[test]
    fn a_completing_job_with_no_end_time_is_already_overdue() {
        // The silent-skip bug: an unstamped job was never force-finished, so a
        // node that stopped reporting stranded its allocation forever.
        let now = Utc::now();
        let mut job = running_job_on("node001", now, 10);
        job.state = spur_core::job::JobState::Completing;
        job.end_time = None;
        assert!(completing_job_is_overdue(
            &job,
            now,
            chrono::Duration::seconds(300)
        ));
    }

    #[test]
    fn a_completing_job_is_overdue_only_after_the_wait_elapses() {
        let now = Utc::now();
        let wait = chrono::Duration::seconds(300);
        let mut job = running_job_on("node001", now, 10);
        job.state = spur_core::job::JobState::Completing;

        job.end_time = Some(now - chrono::Duration::seconds(299));
        assert!(!completing_job_is_overdue(&job, now, wait));

        job.end_time = Some(now - chrono::Duration::seconds(300));
        assert!(completing_job_is_overdue(&job, now, wait));
    }

    #[test]
    fn busy_until_uses_the_timeout_wait_for_running_jobs() {
        let now = Utc::now();
        let job = |kill_wait, timeout_wait| {
            busy_until_from_running_jobs(
                &[running_job_on("node001", now, 10)],
                300,
                kill_wait,
                timeout_wait,
            )["node001"]
        };

        assert_eq!(
            job(5, 120) - job(5, 30),
            chrono::Duration::seconds(90),
            "the slack past the time limit is the timeout wait"
        );
        assert_eq!(
            job(120, 30),
            job(5, 30),
            "the kill wait does not move a job that is not in a grace"
        );
    }

    #[test]
    fn graceful_wait_is_timeout_wait_for_a_timed_out_run() {
        let sched = spur_core::config::SchedulerConfig {
            kill_wait_secs: 7,
            timeout_kill_wait_secs: 40,
            ..Default::default()
        };
        let mut job = running_job_on("node001", Utc::now(), 10);
        job.time_limit_signaled_at = Some(Utc::now());

        assert_eq!(graceful_kill_wait_secs(&sched, &job), 40);
    }

    #[test]
    fn graceful_wait_is_kill_wait_otherwise() {
        let sched = spur_core::config::SchedulerConfig {
            kill_wait_secs: 7,
            timeout_kill_wait_secs: 40,
            ..Default::default()
        };
        let mut job = running_job_on("node001", Utc::now(), 10);
        job.cancel_signaled_at = Some(Utc::now());

        assert_eq!(graceful_kill_wait_secs(&sched, &job), 7);
    }

    fn in_grace(mut job: Job, deadline: DateTime<Utc>) -> Job {
        job.preempt_pending = Some(spur_core::job::PreemptPending {
            preemption_claim: None,
            signaled_at: deadline - chrono::Duration::seconds(60),
            deadline,
            preempted_by: 99,
            preempt_qos: None,
            mode: spur_core::partition::PreemptMode::Cancel,
            run_attempt: job.run_attempt,
            requeue_hold_secs: 30,
        });
        job
    }

    #[test]
    fn busy_until_uses_the_grace_deadline() {
        let now = Utc::now();
        let deadline = now + chrono::Duration::seconds(120);
        let job = in_grace(running_job_on("node001", now, 600), deadline);

        let busy_until = busy_until_from_running_jobs(&[job], 300, 30, 90);

        assert_eq!(
            busy_until["node001"] - deadline,
            chrono::Duration::seconds(35),
            "nodes free at the deadline plus the kill wait and the five-second margin"
        );
    }

    #[test]
    fn a_warning_left_by_an_earlier_run_is_not_a_grace() {
        let now = Utc::now();
        let plain = running_job_on("node001", now, 10);
        let mut stale = in_grace(plain.clone(), now + chrono::Duration::seconds(20));
        stale.run_attempt += 1;

        assert_eq!(preemptor_awaiting_release(&stale), None);
        assert_eq!(
            busy_until_from_running_jobs(&[stale], 300, 30, 90),
            busy_until_from_running_jobs(&[plain], 300, 30, 90),
        );
    }

    #[test]
    fn busy_until_skips_the_nodes_a_grace_victim_already_released() {
        let now = Utc::now();
        let mut job = in_grace(
            running_job_on("node001", now, 600),
            now + chrono::Duration::seconds(120),
        );
        job.allocated_nodes.push("node002".into());
        job.node_completions.insert(
            "node001".into(),
            spur_core::job::NodeCompletion { code: 0, signal: 0 },
        );

        let busy_until = busy_until_from_running_jobs(&[job], 300, 30, 90);

        assert_eq!(busy_until.keys().collect::<Vec<_>>(), ["node002"]);
    }

    #[test]
    fn busy_until_keeps_the_time_limit_when_it_ends_before_the_grace_deadline() {
        let now = Utc::now();
        let deadline = now + chrono::Duration::hours(2);
        let plain = running_job_on("node001", now, 10);
        let graced = in_grace(plain.clone(), deadline);

        assert_eq!(
            busy_until_from_running_jobs(&[graced], 300, 30, 90),
            busy_until_from_running_jobs(&[plain], 300, 30, 90)
        );
    }

    #[test]
    fn busy_until_bounds_a_completing_job_by_the_completing_timeout() {
        // An unlimited job tearing down would otherwise read as a year out and
        // block every backfill reservation on its nodes.
        let now = Utc::now();
        let mut job = running_job_on("node001", now - chrono::Duration::days(2), 0);
        job.spec.time_limit = None;
        job.state = spur_core::job::JobState::Completing;
        job.end_time = Some(now);

        let busy_until = busy_until_from_running_jobs(
            &[job],
            300,
            TEST_KILL_WAIT_SECS,
            TEST_TIMEOUT_KILL_WAIT_SECS,
        );
        let got = busy_until["node001"];
        assert!(
            (got - (now + chrono::Duration::seconds(300)))
                .num_seconds()
                .abs()
                < 2,
            "expected the completing timeout to bound it, got {got}"
        );
    }

    #[test]
    fn busy_until_takes_the_max_across_jobs_sharing_a_node() {
        let now = Utc::now();
        let sooner = running_job_on("node001", now, 10);
        let later = running_job_on("node001", now, 60);

        // Larger-ending job processed first: a "last wins" bug (instead of a
        // true max) would incorrectly keep the smaller value here.
        let busy_until = busy_until_from_running_jobs(
            &[later, sooner],
            300,
            TEST_KILL_WAIT_SECS,
            TEST_TIMEOUT_KILL_WAIT_SECS,
        );

        let expected = now
            + chrono::Duration::minutes(60)
            + chrono::Duration::seconds(TEST_TIMEOUT_KILL_WAIT_SECS as i64);
        let got = busy_until["node001"];
        assert!(
            (got - expected).num_seconds().abs() < 2,
            "expected the later job's end time to win, got {got}, expected ~{expected}"
        );
    }

    #[test]
    fn busy_until_saturates_instead_of_panicking_on_an_extreme_suspended_secs() {
        let now = Utc::now();
        let mut job = running_job_on("node001", now, 60);
        job.suspended_secs = i64::MAX;

        let busy_until = busy_until_from_running_jobs(
            &[job],
            300,
            TEST_KILL_WAIT_SECS,
            TEST_TIMEOUT_KILL_WAIT_SECS,
        );
        let got = busy_until["node001"];
        assert!(got > now, "expected a sane future timestamp, got {got}");
    }

    #[test]
    fn busy_until_does_not_go_backwards_for_a_long_unbounded_job() {
        let now = Utc::now();
        let mut job = running_job_on("node001", now - chrono::Duration::days(400), 0);
        job.spec.time_limit = None;

        let busy_until = busy_until_from_running_jobs(
            &[job],
            300,
            TEST_KILL_WAIT_SECS,
            TEST_TIMEOUT_KILL_WAIT_SECS,
        );
        let got = busy_until["node001"];
        assert!(
            got >= now,
            "busy_until must never be in the past relative to now, got {got}, now {now}"
        );
    }

    fn capped(name: &str, tier: u32) -> spur_core::partition::Partition {
        spur_core::partition::Partition {
            name: name.into(),
            priority_tier: tier,
            max_tres_per_node: [("cpu".to_string(), 64)].into(),
            ..Default::default()
        }
    }

    fn holding(partition: &str, effective: Option<&str>, cpus: u32, start: DateTime<Utc>) -> Job {
        let mut job = running_job_on("n1", start, 60);
        job.spec.partition = Some(partition.into());
        job.effective_partition = effective.map(str::to_string);
        job.per_node_alloc = [("n1".to_string(), ResourceAllocations::with_scalar(cpus, 0))].into();
        job
    }

    const TEST_WAITS: ReleaseWaits = ReleaseWaits {
        complete_wait_secs: 300,
        kill_wait_secs: TEST_KILL_WAIT_SECS,
        timeout_kill_wait_secs: TEST_TIMEOUT_KILL_WAIT_SECS,
    };

    fn charged(usage: &PartitionNodeUsage, partition: &str) -> Vec<(u64, DateTime<Utc>)> {
        usage
            .get(partition)
            .and_then(|by_node| by_node.get("n1"))
            .map(|charges| {
                charges
                    .iter()
                    .map(|c| (c.tres.get("cpu"), c.until))
                    .collect()
            })
            .unwrap_or_default()
    }

    #[test]
    fn partition_usage_charges_each_run_to_its_effective_partition_until_its_own_end() {
        let now = Utc::now();
        let partitions = [capped("cpu", 1), capped("gpu", 1)];
        let mut borrowed = holding("cpu,gpu", Some("gpu"), 2, now);
        borrowed.idle_fill = true;
        let jobs = [holding("cpu,gpu", Some("cpu"), 4, now), borrowed];

        let usage = partition_usage_from_jobs(&jobs, &partitions, now, TEST_WAITS);
        let end = now
            + chrono::Duration::minutes(60)
            + chrono::Duration::seconds(TEST_TIMEOUT_KILL_WAIT_SECS.into());
        assert_eq!(charged(&usage, "cpu"), [(4, end)]);
        assert_eq!(
            charged(&usage, "gpu"),
            [(2, end)],
            "an idle-fill run counts toward its partition's cap"
        );
    }

    #[test]
    fn partition_usage_falls_back_to_the_highest_tier_requested_partition() {
        let now = Utc::now();
        let partitions = [capped("low", 1), capped("high", 5)];
        let usage = partition_usage_from_jobs(
            &[holding("low,high", None, 3, now)],
            &partitions,
            now,
            TEST_WAITS,
        );
        assert_eq!(charged(&usage, "high").len(), 1);
        assert!(charged(&usage, "low").is_empty());
    }

    #[test]
    fn partition_usage_skips_uncapped_partitions_and_jobs_holding_nothing() {
        let now = Utc::now();
        let partitions = [
            capped("cpu", 1),
            spur_core::partition::Partition {
                name: "free".into(),
                ..Default::default()
            },
        ];
        let mut pending = holding("cpu", Some("cpu"), 4, now);
        pending.state = spur_core::job::JobState::Pending;
        pending.allocated_nodes.clear();
        let uncapped = holding("free", Some("free"), 4, now);

        let usage = partition_usage_from_jobs(&[pending, uncapped], &partitions, now, TEST_WAITS);
        assert!(usage.is_empty(), "{usage:?}");
    }

    #[test]
    fn partition_usage_keeps_charging_a_run_overdue_to_exit() {
        let now = Utc::now();
        let partitions = [capped("cpu", 1)];
        let jobs = [holding(
            "cpu",
            Some("cpu"),
            4,
            now - chrono::Duration::hours(3),
        )];

        let usage = partition_usage_from_jobs(&jobs, &partitions, now, TEST_WAITS);

        let margin = now + chrono::Duration::seconds(BUSY_UNTIL_MARGIN_SECS);
        assert_eq!(charged(&usage, "cpu"), [(4, margin)]);
        let held = partition_usage_at(&jobs, &partitions, &Default::default(), now);
        assert_eq!(held["cpu"]["n1"].get("cpu"), 4);
    }

    #[test]
    fn partition_usage_charges_a_job_in_its_grace_until_it_is_killed() {
        let now = Utc::now();
        let deadline = now + chrono::Duration::seconds(120);
        let job = in_grace(holding("cpu", Some("cpu"), 4, now), deadline);

        let usage = partition_usage_from_jobs(&[job], &[capped("cpu", 1)], now, TEST_WAITS);

        let killed = deadline
            + chrono::Duration::seconds(i64::from(TEST_KILL_WAIT_SECS) + BUSY_UNTIL_MARGIN_SECS);
        assert_eq!(
            charged(&usage, "cpu"),
            [(4, killed)],
            "the cap stays charged through the grace, ending with the busy_until free time"
        );
    }

    #[test]
    fn busy_until_accounts_for_currently_suspended_time() {
        let now = Utc::now();
        let mut job = running_job_on("node001", now, 10);
        job.suspended_at = Some(now - chrono::Duration::minutes(5));

        let busy_until = busy_until_from_running_jobs(
            &[job],
            300,
            TEST_KILL_WAIT_SECS,
            TEST_TIMEOUT_KILL_WAIT_SECS,
        );
        let expected = now
            + chrono::Duration::minutes(10)
            + chrono::Duration::minutes(5)
            + chrono::Duration::seconds(TEST_TIMEOUT_KILL_WAIT_SECS as i64);
        let got = busy_until["node001"];
        assert!(
            (got - expected).num_seconds().abs() < 2,
            "expected suspended time folded in, got {got}, expected ~{expected}"
        );
    }

    #[test]
    fn busy_until_falls_back_to_now_when_start_time_is_missing() {
        let now = Utc::now();
        let mut job = running_job_on("node001", now, 10);
        job.start_time = None;

        let busy_until = busy_until_from_running_jobs(
            &[job],
            300,
            TEST_KILL_WAIT_SECS,
            TEST_TIMEOUT_KILL_WAIT_SECS,
        );
        let expected = now
            + chrono::Duration::minutes(10)
            + chrono::Duration::seconds(TEST_TIMEOUT_KILL_WAIT_SECS as i64);
        let got = busy_until["node001"];
        assert!(
            (got - expected).num_seconds().abs() < 2,
            "expected now-based fallback, got {got}, expected ~{expected}"
        );
    }

    fn node_total(cpus: u32, memory_mb: u64, gpus: Vec<Device>) -> ResourceSet {
        ResourceSet {
            fabric_binding_version: 0,
            block_file_revision: None,
            cpus,
            memory_mb,
            devices: gpus,
            generic: HashMap::new(),
            generation: 0,
            topology: None,
        }
    }

    fn gpu(device_id: u32, gpu_type: &str) -> Device {
        Device {
            numa_node: None,
            affinity_cpus: Vec::new(),
            gres_name: "gpu".into(),
            device_type: gpu_type.into(),
            stable_id: device_id as u64,
            index: device_id,
            topology: None,
        }
    }

    fn exclusive_per_node(
        nodes: &[String],
        totals: &HashMap<String, ResourceSet>,
        memory_mb: u64,
    ) -> HashMap<String, ResourceAllocations> {
        nodes
            .iter()
            .filter_map(|name| {
                totals
                    .get(name)
                    .map(|inv| (name.clone(), build_exclusive_allocation(inv, memory_mb)))
            })
            .collect()
    }

    fn request_per_node(
        nodes: &[String],
        totals: &HashMap<String, ResourceSet>,
        request: &spur_core::resource::ResourceRequest,
    ) -> HashMap<String, ResourceAllocations> {
        nodes
            .iter()
            .filter_map(|name| {
                totals.get(name).map(|inv| {
                    (
                        name.clone(),
                        build_node_allocation(inv, &ResourceAllocations::default(), request),
                    )
                })
            })
            .collect()
    }

    // ── --exclusive enforcement ───────────────────────────────────
    //
    // Repro of the reported bug: an exclusive job that requests 1 CPU
    // would only record 1 CPU as allocated against the node. Backfill's
    // `alloc.cpus >= total.cpus` saturation check would never fire,
    // letting other jobs schedule onto the node. compute_job_allocation
    // must bump cpus / gpus / generic to the sum of node totals.

    #[test]
    fn exclusive_job_bumps_cpus_to_node_total() {
        let spec = JobSpec {
            cpus_per_task: 2,
            num_tasks: 1,
            num_nodes: 1,
            exclusive: true,
            ..Default::default()
        };
        let job = job_with_spec(spec);

        let nodes = vec!["n1".to_string()];
        let totals = HashMap::from([("n1".to_string(), node_total(64, 256_000, vec![]))]);
        let per_node = exclusive_per_node(&nodes, &totals, 0);
        let alloc = compute_job_allocation(&job, &nodes, &per_node);

        assert_eq!(
            alloc.cpus, 64,
            "exclusive job must record full node CPU count, not requested"
        );
    }

    #[test]
    fn exclusive_job_bumps_cpus_across_multiple_nodes() {
        let spec = JobSpec {
            cpus_per_task: 1,
            num_nodes: 2,
            exclusive: true,
            ..Default::default()
        };
        let job = job_with_spec(spec);

        let nodes = vec!["n1".to_string(), "n2".to_string()];
        let totals = HashMap::from([
            ("n1".to_string(), node_total(64, 256_000, vec![])),
            ("n2".to_string(), node_total(48, 128_000, vec![])),
        ]);
        let per_node = exclusive_per_node(&nodes, &totals, 0);
        let alloc = compute_job_allocation(&job, &nodes, &per_node);

        assert_eq!(alloc.cpus, 112, "exclusive job must sum CPUs across nodes");
    }

    #[test]
    fn exclusive_job_takes_all_gpus_from_each_node() {
        let spec = JobSpec {
            exclusive: true,
            ..Default::default()
        };
        let job = job_with_spec(spec);

        let nodes = vec!["n1".to_string()];
        let totals = HashMap::from([(
            "n1".to_string(),
            node_total(64, 256_000, vec![gpu(0, "mi300x"), gpu(1, "mi300x")]),
        )]);
        let per_node = exclusive_per_node(&nodes, &totals, 0);
        let alloc = compute_job_allocation(&job, &nodes, &per_node);

        assert_eq!(
            alloc.total_device_count("gpu"),
            2,
            "exclusive job must take every GPU"
        );
        assert_eq!(alloc.device_ids("gpu"), vec![0, 1]);
    }

    #[test]
    fn exclusive_job_keeps_memory_at_request_not_node_total() {
        let spec = JobSpec {
            cpus_per_task: 1,
            exclusive: true,
            memory_per_node_mb: Some(4096),
            ..Default::default()
        };
        let job = job_with_spec(spec);

        let nodes = vec!["n1".to_string()];
        let totals = HashMap::from([("n1".to_string(), node_total(64, 256_000, vec![]))]);
        let per_node = exclusive_per_node(&nodes, &totals, 4096);
        let alloc = compute_job_allocation(&job, &nodes, &per_node);

        assert_eq!(
            alloc.memory_mb, 4096,
            "exclusive memory must stay at request, not node total"
        );
    }

    #[test]
    fn exclusive_job_sums_generic_gres_from_each_node() {
        let spec = JobSpec {
            exclusive: true,
            ..Default::default()
        };
        let job = job_with_spec(spec);

        let mut gen_a = HashMap::new();
        gen_a.insert("license:fluent".to_string(), 5u64);
        let total_a = ResourceSet {
            fabric_binding_version: 0,
            block_file_revision: None,
            cpus: 64,
            memory_mb: 256_000,
            devices: vec![],
            generic: gen_a,
            generation: 0,
            topology: None,
        };

        let mut gen_b = HashMap::new();
        gen_b.insert("license:fluent".to_string(), 3u64);
        let total_b = ResourceSet {
            fabric_binding_version: 0,
            block_file_revision: None,
            cpus: 64,
            memory_mb: 256_000,
            devices: vec![],
            generic: gen_b,
            generation: 0,
            topology: None,
        };

        let nodes = vec!["n1".to_string(), "n2".to_string()];
        let totals = HashMap::from([("n1".to_string(), total_a), ("n2".to_string(), total_b)]);
        let per_node = exclusive_per_node(&nodes, &totals, 0);
        let alloc = compute_job_allocation(&job, &nodes, &per_node);

        assert_eq!(
            alloc
                .devices
                .get("license:fluent")
                .map(|d| d.iter().map(|x| x.count).sum::<u64>()),
            Some(8)
        );
    }

    #[test]
    fn non_exclusive_job_records_request_not_node_total() {
        let spec = JobSpec {
            cpus_per_task: 2,
            num_tasks: 1,
            num_nodes: 1,
            exclusive: false,
            ..Default::default()
        };
        let job = job_with_spec(spec);

        let nodes = vec!["n1".to_string()];
        let totals = HashMap::from([("n1".to_string(), node_total(64, 256_000, vec![]))]);
        let request = backfill::job_resource_request(&job);
        let per_node = request_per_node(&nodes, &totals, &request);
        let alloc = compute_job_allocation(&job, &nodes, &per_node);

        assert_eq!(
            alloc.cpus, 2,
            "non-exclusive job must record exactly what was requested"
        );
    }

    #[test]
    fn exclusive_job_handles_missing_node_metadata() {
        let spec = JobSpec {
            exclusive: true,
            ..Default::default()
        };
        let job = job_with_spec(spec);

        let nodes = vec!["n1".to_string(), "ghost".to_string()];
        let totals = HashMap::from([("n1".to_string(), node_total(64, 256_000, vec![]))]);
        let per_node = exclusive_per_node(&nodes, &totals, 0);
        let alloc = compute_job_allocation(&job, &nodes, &per_node);

        assert_eq!(alloc.cpus, 64);
    }

    fn partition_with_mode(
        name: &str,
        mode: spur_core::partition::PreemptMode,
    ) -> spur_core::partition::Partition {
        spur_core::partition::Partition {
            name: name.into(),
            preempt_mode: Some(mode),
            ..Default::default()
        }
    }

    fn job_in_partitions(partition: &str) -> Job {
        job_with_spec(JobSpec {
            partition: Some(partition.into()),
            ..Default::default()
        })
    }

    fn qos_with_mode(mode: spur_core::accounting::QosPreemptMode) -> spur_core::accounting::Qos {
        spur_core::accounting::Qos {
            preempt_mode: Some(mode),
            ..Default::default()
        }
    }

    fn no_qos_override() -> spur_core::accounting::Qos {
        spur_core::accounting::Qos::default()
    }

    fn sched_config_default() -> spur_core::config::SchedulerConfig {
        spur_core::config::SchedulerConfig::default()
    }

    fn sched_config_with_exempt(secs: u32) -> spur_core::config::SchedulerConfig {
        spur_core::config::SchedulerConfig {
            preempt_exempt_time: secs,
            ..Default::default()
        }
    }

    fn partition_with_exempt(name: &str, secs: u32) -> spur_core::partition::Partition {
        spur_core::partition::Partition {
            name: name.into(),
            preempt_exempt_time: Some(secs),
            ..Default::default()
        }
    }

    fn qos_with_exempt(secs: u32) -> spur_core::accounting::Qos {
        spur_core::accounting::Qos {
            limits: spur_core::accounting::QosLimits {
                preempt_exempt_time: Some(secs),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn partition_with_grace(name: &str, secs: u32) -> spur_core::partition::Partition {
        spur_core::partition::Partition {
            name: name.into(),
            grace_time: Some(secs),
            ..Default::default()
        }
    }

    fn qos_with_grace(secs: u32) -> spur_core::accounting::Qos {
        spur_core::accounting::Qos {
            limits: spur_core::accounting::QosLimits {
                grace_time: Some(secs),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn qos_with_preempt_list(names: &[&str]) -> spur_core::accounting::Qos {
        spur_core::accounting::Qos {
            preempt: names.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn effective_exempt_secs_falls_back_to_global() {
        let job = job_in_partitions("gpu");
        let parts = vec![partition_with_mode(
            "gpu",
            spur_core::partition::PreemptMode::Cancel,
        )];
        let qos = no_qos_override();
        let sched = sched_config_with_exempt(120);
        assert_eq!(effective_exempt_secs(&job, &parts, &qos, &sched), 120);
    }

    #[test]
    fn effective_exempt_secs_partition_overrides_global() {
        let job = job_in_partitions("gpu");
        let parts = vec![partition_with_exempt("gpu", 60)];
        let qos = no_qos_override();
        let sched = sched_config_with_exempt(300);
        assert_eq!(effective_exempt_secs(&job, &parts, &qos, &sched), 60);
    }

    #[test]
    fn effective_exempt_secs_qos_overrides_partition_and_global() {
        let job = job_in_partitions("gpu");
        let parts = vec![partition_with_exempt("gpu", 60)];
        let qos = qos_with_exempt(10);
        let sched = sched_config_with_exempt(300);
        assert_eq!(effective_exempt_secs(&job, &parts, &qos, &sched), 10);
    }

    fn node_in(name: &str, partitions: &[&str]) -> Node {
        let mut node = Node::new(name.into(), spur_core::resource::ResourceSet::default());
        node.partitions = partitions.iter().map(|p| p.to_string()).collect();
        node
    }

    fn job_running_on(partition: &str, nodes: &[&str]) -> Job {
        let mut job = job_in_partitions(partition);
        job.allocated_nodes = nodes.iter().map(|n| n.to_string()).collect();
        job
    }

    #[test]
    fn grace_time_prefers_the_qos_value() {
        let job = job_in_partitions("gpu");
        let parts = vec![partition_with_grace("gpu", 600)];
        assert_eq!(
            effective_grace_time(&job, &parts, &[], &qos_with_grace(30)),
            30
        );
    }

    #[test]
    fn grace_time_comes_from_the_partition_the_job_runs_in() {
        let job = job_running_on("a,b", &["n1"]);
        let parts = vec![
            partition_with_grace("a", 120),
            partition_with_grace("b", 600),
        ];
        let nodes = vec![node_in("n1", &["a"]), node_in("n2", &["b"])];
        assert_eq!(
            effective_grace_time(&job, &parts, &nodes, &no_qos_override()),
            120
        );

        let on_b = job_running_on("a,b", &["n2"]);
        assert_eq!(
            effective_grace_time(&on_b, &parts, &nodes, &no_qos_override()),
            600
        );
    }

    #[test]
    fn grace_time_takes_the_highest_among_the_partitions_hosting_the_job() {
        let parts = vec![
            partition_with_grace("a", 120),
            partition_with_grace("b", 600),
            partition_with_grace("other", 9000),
        ];
        let nodes = vec![node_in("n1", &["a", "b", "other"]), node_in("n2", &["a"])];

        let in_both = job_running_on("a,b", &["n1"]);
        assert_eq!(
            effective_grace_time(&in_both, &parts, &nodes, &no_qos_override()),
            600,
            "a node in both partitions hosts the job in both; an unrequested one never counts"
        );

        let spanning = job_running_on("a,b", &["n2", "n1"]);
        assert_eq!(
            effective_grace_time(&spanning, &parts, &nodes, &no_qos_override()),
            600
        );
    }

    #[test]
    fn grace_time_is_zero_when_no_requested_partition_hosts_the_job() {
        let job = job_running_on("a,b", &["n1"]);
        let parts = vec![
            partition_with_grace("a", 120),
            partition_with_grace("b", 600),
        ];
        let moved = vec![node_in("n1", &["elsewhere"])];
        assert_eq!(
            effective_grace_time(&job, &parts, &moved, &no_qos_override()),
            0
        );
        assert_eq!(
            effective_grace_time(&job, &parts, &[], &no_qos_override()),
            0
        );
    }

    #[test]
    fn a_single_requested_partition_needs_no_node_lookup() {
        let job = job_in_partitions("gpu");
        let parts = vec![partition_with_grace("gpu", 600)];
        assert_eq!(
            effective_grace_time(&job, &parts, &[], &no_qos_override()),
            600
        );
    }

    #[test]
    fn qos_zero_overrides_a_partition_grace() {
        let job = job_in_partitions("gpu");
        let parts = vec![partition_with_grace("gpu", 600)];
        assert_eq!(
            effective_grace_time(&job, &parts, &[], &qos_with_grace(0)),
            0
        );
    }

    #[test]
    fn grace_time_defaults_to_zero() {
        let job = job_in_partitions("gpu");
        let unset = vec![partition_with_mode(
            "gpu",
            spur_core::partition::PreemptMode::Cancel,
        )];
        assert_eq!(
            effective_grace_time(&job, &unset, &[], &no_qos_override()),
            0
        );
        assert_eq!(effective_grace_time(&job, &[], &[], &no_qos_override()), 0);
    }

    #[test]
    fn effective_exempt_secs_zero_global_and_no_overrides_is_zero() {
        let job = job_in_partitions("gpu");
        let parts = vec![partition_with_mode(
            "gpu",
            spur_core::partition::PreemptMode::Cancel,
        )];
        let qos = no_qos_override();
        let sched = sched_config_default();
        assert_eq!(effective_exempt_secs(&job, &parts, &qos, &sched), 0);
    }

    #[test]
    fn qos_preempt_allow_list_permits_listed_qos() {
        let pending_qos = qos_with_preempt_list(&["low", "batch"]);
        let candidate_qos = spur_core::accounting::Qos {
            name: "low".into(),
            ..Default::default()
        };
        // Simulate the allow-list check from try_preempt.
        let permitted = pending_qos.preempt.contains(&candidate_qos.name);
        assert!(permitted);
    }

    #[test]
    fn qos_preempt_allow_list_blocks_unlisted_qos() {
        let pending_qos = qos_with_preempt_list(&["low"]);
        let candidate_qos = spur_core::accounting::Qos {
            name: "medium".into(),
            ..Default::default()
        };
        let permitted = pending_qos.preempt.contains(&candidate_qos.name);
        assert!(!permitted);
    }

    #[test]
    fn qos_preempt_empty_allow_list_blocks_all() {
        let pending_qos = qos_with_preempt_list(&[]);
        let candidate_qos = spur_core::accounting::Qos {
            name: "low".into(),
            ..Default::default()
        };
        let permitted = pending_qos.preempt.contains(&candidate_qos.name);
        assert!(!permitted);
    }

    fn job_submitted_at(secs: i64) -> spur_core::job::Job {
        let mut job = job_with_spec(JobSpec::default());
        job.submit_time = chrono::DateTime::from_timestamp(secs, 0).unwrap();
        job
    }

    #[test]
    fn qos_preempt_requires_a_strictly_higher_stable_qos_priority() {
        let (older, newer) = (job_submitted_at(100), job_submitted_at(200));
        let victim = spur_core::accounting::Qos {
            name: "victim".into(),
            priority: 100,
            ..Default::default()
        };
        let listed = |priority| spur_core::accounting::Qos {
            name: "hunter".into(),
            priority,
            preempt: vec!["victim".into()],
            ..Default::default()
        };

        assert!(qos_preempt_allowed(&newer, &listed(101), &older, &victim));
        assert!(!qos_preempt_allowed(&newer, &listed(100), &older, &victim));
        assert!(!qos_preempt_allowed(&newer, &listed(99), &older, &victim));

        let not_listed = spur_core::accounting::Qos {
            name: "hunter".into(),
            priority: 500,
            ..Default::default()
        };
        assert!(!qos_preempt_allowed(&newer, &not_listed, &older, &victim));

        // Rank alone decides across different QOS; submit order is irrelevant.
        assert!(qos_preempt_allowed(&older, &listed(101), &newer, &victim));
    }

    #[test]
    fn qos_that_lists_itself_preempts_only_older_jobs() {
        let self_listed = spur_core::accounting::Qos {
            name: "burst".into(),
            priority: 100,
            preempt: vec!["burst".into()],
            ..Default::default()
        };
        let (older, newer) = (job_submitted_at(100), job_submitted_at(200));

        assert!(qos_preempt_allowed(
            &newer,
            &self_listed,
            &older,
            &self_listed
        ));
        // The reverse must never hold, or a requeued victim would preempt its
        // own preemptor back and neither job would ever finish.
        assert!(!qos_preempt_allowed(
            &older,
            &self_listed,
            &newer,
            &self_listed
        ));
        assert!(!qos_preempt_allowed(
            &older,
            &self_listed,
            &older,
            &self_listed
        ));

        let not_self_listed = spur_core::accounting::Qos {
            preempt: vec!["other".into()],
            ..self_listed.clone()
        };
        assert!(!qos_preempt_allowed(
            &newer,
            &not_self_listed,
            &older,
            &not_self_listed
        ));
    }

    #[test]
    fn only_qos_priority_enables_preemption() {
        use spur_core::partition::PreemptType;
        assert!(!qos_priority_preemption_enabled(&sched_config_default()));
        let enabled = spur_core::config::SchedulerConfig {
            preempt_type: PreemptType::QosPriority,
            ..Default::default()
        };
        assert!(qos_priority_preemption_enabled(&enabled));
    }

    #[test]
    fn job_preempt_mode_single_partition() {
        use spur_core::partition::PreemptMode;
        let parts = vec![partition_with_mode("gpu", PreemptMode::Requeue)];
        assert_eq!(
            job_preempt_mode(&job_in_partitions("gpu"), &parts, &no_qos_override()),
            PreemptMode::Requeue
        );
    }

    #[test]
    fn job_preempt_mode_unset_or_unknown_is_off() {
        use spur_core::partition::PreemptMode;
        let parts = vec![partition_with_mode("gpu", PreemptMode::Cancel)];
        assert_eq!(
            job_preempt_mode(
                &job_with_spec(JobSpec::default()),
                &parts,
                &no_qos_override()
            ),
            PreemptMode::Off
        );
        assert_eq!(
            job_preempt_mode(&job_in_partitions("nope"), &parts, &no_qos_override()),
            PreemptMode::Off
        );
    }

    #[test]
    fn job_preempt_mode_multi_partition_picks_most_aggressive() {
        use spur_core::partition::PreemptMode;
        // A job spanning gpu,cpu must resolve a mode (was Off before the fix,
        // making multi-partition jobs unpreemptable). Cancel > Requeue.
        let parts = vec![
            partition_with_mode("gpu", PreemptMode::Requeue),
            partition_with_mode("cpu", PreemptMode::Cancel),
        ];
        assert_eq!(
            job_preempt_mode(&job_in_partitions("gpu, cpu"), &parts, &no_qos_override()),
            PreemptMode::Cancel
        );
    }

    #[test]
    fn job_preempt_mode_multi_partition_off_when_none_configured() {
        use spur_core::partition::PreemptMode;
        let parts = vec![
            partition_with_mode("gpu", PreemptMode::Off),
            partition_with_mode("cpu", PreemptMode::Off),
        ];
        assert_eq!(
            job_preempt_mode(&job_in_partitions("gpu,cpu"), &parts, &no_qos_override()),
            PreemptMode::Off
        );
    }

    #[test]
    fn job_preempt_mode_unset_partition_matches_explicit_off() {
        use spur_core::partition::PreemptMode;
        let unset = vec![spur_core::partition::Partition {
            name: "gpu".into(),
            ..Default::default()
        }];
        let explicit = vec![partition_with_mode("gpu", PreemptMode::Off)];
        let job = job_in_partitions("gpu");
        assert_eq!(unset[0].preempt_mode, None);
        assert_eq!(
            job_preempt_mode(&job, &unset, &no_qos_override()),
            job_preempt_mode(&job, &explicit, &no_qos_override()),
        );
        assert_eq!(
            job_preempt_mode(&job, &unset, &no_qos_override()),
            PreemptMode::Off
        );
    }

    #[test]
    fn job_preempt_mode_qos_action_works_without_partition_action() {
        use spur_core::accounting::QosPreemptMode;
        use spur_core::partition::PreemptMode;
        let parts = vec![spur_core::partition::Partition {
            name: "gpu".into(),
            ..Default::default()
        }];
        assert_eq!(
            job_preempt_mode(
                &job_in_partitions("gpu"),
                &parts,
                &qos_with_mode(QosPreemptMode::Requeue),
            ),
            PreemptMode::Requeue
        );
    }

    #[test]
    fn a_released_handoff_drops_only_that_owner() {
        let handoffs = HashMap::from([("n1".to_string(), vec![1, 2]), ("n2".to_string(), vec![1])]);
        let released = [("n1".to_string(), 1), ("n2".to_string(), 1)];
        let left = without_released(&handoffs, &released);
        assert_eq!(left, HashMap::from([("n1".to_string(), vec![2])]));
    }

    #[test]
    fn a_victim_does_not_occupy_a_node_it_already_released() {
        use spur_core::job::{Job, JobSpec, JobState, NodeCompletion};

        let mut candidate = Job::new(1, JobSpec::default());
        candidate.state = JobState::Running;
        candidate.allocated_nodes = vec!["n1".into(), "n2".into()];
        candidate
            .node_completions
            .insert("n1".into(), NodeCompletion { code: 0, signal: 0 });
        let mut pending = Job::new(
            2,
            JobSpec {
                nodelist: Some("n1".into()),
                ..Default::default()
            },
        );

        let nodes: Vec<_> = ["n1", "n2"]
            .into_iter()
            .map(|name| {
                spur_core::node::Node::new(name.into(), spur_core::resource::ResourceSet::default())
            })
            .collect();

        assert!(!preempt_overlaps_pending_nodes(
            &pending, &candidate, &nodes
        ));
        pending.spec.nodelist = Some("n2".into());
        assert!(preempt_overlaps_pending_nodes(&pending, &candidate, &nodes));
    }

    mod idle_fill_reclaim_tests {
        use super::*;
        use crate::victim_order::VictimFacts;
        use spur_core::partition::{VictimOrderKey, DEFAULT_VICTIM_ORDER};

        struct TestVictimPool<'a> {
            evictable: &'a HashSet<spur_core::job::JobId>,
            occupants: &'a HashMap<&'a str, Vec<spur_core::job::JobId>>,
            priority: &'a HashMap<spur_core::job::JobId, i32>,
            max_priority: Option<i32>,
            order: Option<VictimOrder<'a>>,
        }

        fn allocation_fixture(pool: &TestVictimPool<'_>, nodes: &[Node]) -> (Vec<Node>, Vec<Job>) {
            let mut nodes = nodes.to_vec();
            let mut holders = HashMap::new();
            for node in &mut nodes {
                let Some(ids) = pool.occupants.get(node.name.as_str()) else {
                    continue;
                };
                node.alloc_resources = Default::default();
                for (index, id) in ids.iter().enumerate() {
                    let cpus = node.total_resources.cpus / ids.len() as u32
                        + u32::from((index as u32) < node.total_resources.cpus % ids.len() as u32);
                    let mut allocation =
                        spur_core::resource::ResourceAllocations::with_scalar(cpus, 0);
                    let gpus: Vec<_> = node
                        .total_resources
                        .gpus()
                        .enumerate()
                        .filter(|(gpu, _)| gpu % ids.len() == index)
                        .map(|(_, gpu)| gpu.stable_id)
                        .collect();
                    allocation.add(&spur_core::resource::ResourceAllocations::from_device_ids(
                        "gpu", &gpus,
                    ));
                    node.alloc_resources.add(&allocation);
                    let job = holders
                        .entry(*id)
                        .or_insert_with(|| Job::new(*id, JobSpec::default()));
                    job.state = spur_core::job::JobState::Running;
                    job.allocated_nodes.push(node.name.clone());
                    job.per_node_alloc.insert(node.name.clone(), allocation);
                }
            }
            (nodes, holders.into_values().collect())
        }

        #[test]
        fn protected_cotenant_does_not_shield_reclaimable_cpu() {
            let mut nodes = vec![node("n1", 4)];
            nodes[0].alloc_resources.cpus = 4;
            let occupants = HashMap::from([("n1", vec![7, 9])]);
            let reclaimable = HashSet::from([7]);
            let pool = TestVictimPool {
                evictable: &reclaimable,
                occupants: &occupants,
                priority: &no_priorities(),
                max_priority: None,
                order: None,
            };
            assert_eq!(
                victim_set_without_handoffs(&reclaimer(1, 1), &pool, &nodes, &[], Utc::now()),
                Some(HashSet::from([7]))
            );
        }

        #[test]
        fn small_cpu_request_spares_unnecessary_cotenants() {
            let mut nodes = vec![node("n1", 4)];
            nodes[0].alloc_resources.cpus = 4;
            let occupants = HashMap::from([("n1", vec![7, 8, 9, 10])]);
            let reclaimable = HashSet::from([7, 8, 9, 10]);
            let pool = TestVictimPool {
                evictable: &reclaimable,
                occupants: &occupants,
                priority: &no_priorities(),
                max_priority: None,
                order: None,
            };
            assert_eq!(
                victim_set_without_handoffs(&reclaimer(1, 1), &pool, &nodes, &[], Utc::now()),
                Some(HashSet::from([7]))
            );
        }

        fn no_priorities() -> HashMap<spur_core::job::JobId, i32> {
            HashMap::new()
        }

        fn victim_set_with_handoffs(
            reclaimer: &Job,
            pool: &TestVictimPool<'_>,
            nodes: &[Node],
            handoffs: &HashMap<String, Vec<spur_core::job::JobId>>,
        ) -> Option<HashSet<spur_core::job::JobId>> {
            let (nodes, holders) = allocation_fixture(pool, nodes);
            let state = ClusterState {
                fabric: None,
                nodes: &nodes,
                partitions: &[],
                reservations: &[],
                topologies: &spur_core::topology::TopologySet::default(),
                busy_until: &HashMap::new(),
                preemption_handoffs: handoffs,
                partition_node_usage: &Default::default(),
                script_placement_default: Default::default(),
            };
            satisfiable_victim_set(
                reclaimer,
                &VictimPool {
                    evictable: pool.evictable,
                    holders: &holders,
                    priority: pool.priority,
                    max_priority: pool.max_priority,
                    order: pool.order,
                },
                &state,
                Utc::now(),
                &mut SearchBudget::default(),
            )
            .ok()
            .flatten()
        }

        fn victim_set_without_handoffs(
            reclaimer: &Job,
            pool: &TestVictimPool<'_>,
            nodes: &[Node],
            reservations: &[spur_core::reservation::Reservation],
            now: DateTime<Utc>,
        ) -> Option<HashSet<spur_core::job::JobId>> {
            let (nodes, holders) = allocation_fixture(pool, nodes);
            let state = ClusterState {
                fabric: None,
                nodes: &nodes,
                partitions: &[],
                reservations,
                topologies: &spur_core::topology::TopologySet::default(),
                busy_until: &HashMap::new(),
                preemption_handoffs: &HashMap::new(),
                partition_node_usage: &Default::default(),
                script_placement_default: Default::default(),
            };
            satisfiable_victim_set(
                reclaimer,
                &VictimPool {
                    evictable: pool.evictable,
                    holders: &holders,
                    priority: pool.priority,
                    max_priority: pool.max_priority,
                    order: pool.order,
                },
                &state,
                now,
                &mut SearchBudget::default(),
            )
            .ok()
            .flatten()
        }

        #[test]
        fn reclaim_does_not_count_a_node_handed_to_another_job() {
            let nodes = vec![node("n1", 4), node("n2", 4)];
            let occupants: HashMap<&str, Vec<spur_core::job::JobId>> =
                [("n2", vec![7])].into_iter().collect();
            let reclaimable: HashSet<spur_core::job::JobId> = [7].into_iter().collect();
            let pool = TestVictimPool {
                evictable: &reclaimable,
                occupants: &occupants,
                priority: &no_priorities(),
                max_priority: None,
                order: None,
            };
            let two_nodes = reclaimer(2, 4);
            assert!(victim_set_with_handoffs(&two_nodes, &pool, &nodes, &HashMap::new()).is_some());
            let other = two_nodes.job_id + 1;
            let held_by = |owners: Vec<_>| HashMap::from([("n1".to_string(), owners)]);
            let handed_off = held_by(vec![other]);
            assert!(victim_set_with_handoffs(&two_nodes, &pool, &nodes, &handed_off).is_none());
            let own = held_by(vec![two_nodes.job_id]);
            assert!(victim_set_with_handoffs(&two_nodes, &pool, &nodes, &own).is_some());
            let co_owned = held_by(vec![other, two_nodes.job_id]);
            assert!(victim_set_with_handoffs(&two_nodes, &pool, &nodes, &co_owned).is_some());
        }

        #[test]
        fn reclaim_frees_no_node_whose_agent_would_misplace_the_script() {
            use spur_core::node::CAP_SCRIPT_PLACEMENT;
            use spur_core::script_placement::ScriptPlacement;

            let mut nodes = vec![node("n1", 4), node("n2", 4)];
            nodes[0].capabilities = vec![CAP_SCRIPT_PLACEMENT.into()];
            let occupants: HashMap<&str, Vec<spur_core::job::JobId>> =
                [("n2", vec![7])].into_iter().collect();
            let reclaimable: HashSet<spur_core::job::JobId> = [7].into_iter().collect();
            let pool = TestVictimPool {
                evictable: &reclaimable,
                occupants: &occupants,
                priority: &no_priorities(),
                max_priority: None,
                order: None,
            };
            let mut runner = reclaimer(2, 4);
            runner.spec.script = Some("#!/bin/bash\n./runner.sh\n".into());
            runner.spec.script_placement = Some(ScriptPlacement::BatchHost);

            assert!(
                victim_set_with_handoffs(&runner, &pool, &nodes, &HashMap::new()).is_none(),
                "n2's agent would run the script itself, so evicting job 7 helps nobody"
            );
            nodes[1].capabilities = vec![CAP_SCRIPT_PLACEMENT.into()];
            assert_eq!(
                victim_set_with_handoffs(&runner, &pool, &nodes, &HashMap::new()),
                Some([7].into_iter().collect())
            );
        }

        fn node(name: &str, cpus: u32) -> Node {
            let mut n = Node::new(
                name.into(),
                ResourceSet {
                    cpus,
                    memory_mb: 16000,
                    ..Default::default()
                },
            );
            n.state = spur_core::node::NodeState::Idle;
            n
        }

        fn reclaimer(num_nodes: u32, cpus_per_task: u32) -> Job {
            job_with_spec(JobSpec {
                num_nodes,
                num_tasks: num_nodes,
                cpus_per_task,
                time_limit: Some(chrono::Duration::minutes(10)),
                ..Default::default()
            })
        }

        #[test]
        fn reclaim_skips_a_node_whose_general_pool_never_fits_the_job() {
            use spur_core::core_layout::{CoreLayout, GpuReservedCpus};
            // 8 CPUs, but 4 of them are a GPU's reserved cores: a 6-CPU CPU-only
            // job can never run here, so evicting the occupant would help no one.
            let mut layout_node = node("n1", 8);
            layout_node.core_layout = Some(CoreLayout {
                spec_cpus: vec![],
                mem_spec_mb: 0,
                gpu_reserved: vec![GpuReservedCpus {
                    stable_id: 1,
                    cpus: vec![0, 1, 2, 3],
                }],
                general_cpus: vec![4, 5, 6, 7],
                daemons_off_spec: false,
                trimmed_cpus: vec![],
            });
            let occupants: HashMap<&str, Vec<spur_core::job::JobId>> =
                [("n1", vec![7])].into_iter().collect();
            let reclaimable: HashSet<spur_core::job::JobId> = [7].into_iter().collect();
            let pool = TestVictimPool {
                evictable: &reclaimable,
                occupants: &occupants,
                priority: &no_priorities(),
                max_priority: None,
                order: None,
            };
            let nodes = [layout_node];
            let big = reclaimer(1, 6);
            assert!(victim_set_with_handoffs(&big, &pool, &nodes, &HashMap::new()).is_none());
            let fits = reclaimer(1, 4);
            assert!(victim_set_with_handoffs(&fits, &pool, &nodes, &HashMap::new()).is_some());
        }

        fn queued(id: spur_core::job::JobId, qos: Option<&str>) -> Job {
            let mut job = reclaimer(1, 1);
            job.job_id = id;
            job.spec.qos = qos.map(String::from);
            job
        }

        fn in_flight(
            reclaimer: spur_core::job::JobId,
            victims: Vec<spur_core::job::JobId>,
            ceiling: Option<i32>,
            until: DateTime<Utc>,
        ) -> (spur_core::job::JobId, ReclaimInFlight) {
            let reclaim = Reclaim {
                reclaimer,
                freed_nodes: vec!["n1".into()],
                victims,
                ceiling,
            };
            (reclaimer, ReclaimInFlight::new(reclaim, until, until))
        }

        /// `burst` (priority 5) and `dear` (priority 20) are reclaimable through
        /// their QOS flag; every other job's QOS is the default.
        fn test_qos(job: &Job) -> spur_core::accounting::Qos {
            let priority = match job.spec.qos.as_deref() {
                Some("burst") => 5,
                Some("dear") => 20,
                _ => return Default::default(),
            };
            spur_core::accounting::Qos {
                priority,
                idle_fill_preemptable: true,
                ..Default::default()
            }
        }

        fn job_ids(jobs: &[Job]) -> Vec<spur_core::job::JobId> {
            jobs.iter().map(|j| j.job_id).collect()
        }

        fn excluded(jobs: &[Job]) -> Vec<Option<&str>> {
            jobs.iter().map(|j| j.spec.exclude.as_deref()).collect()
        }

        #[test]
        fn a_reclaim_holds_its_victims_until_it_expires() {
            let now = Utc::now();
            let until = now + chrono::Duration::seconds(10);
            let mut reclaims = HashMap::from([in_flight(2, vec![1], None, until)]);
            let mut pending = vec![queued(1, None), queued(2, None), queued(3, None)];

            hold_for_reclaims_in_flight(
                &mut reclaims,
                now,
                &mut pending,
                &mut vec![],
                test_qos,
                |_| true,
            );
            assert_eq!(
                job_ids(&pending),
                vec![2, 3],
                "the victim must not compete with its reclaimer"
            );

            let mut pending = vec![queued(1, None)];
            hold_for_reclaims_in_flight(
                &mut reclaims,
                until,
                &mut pending,
                &mut vec![],
                test_qos,
                |_| true,
            );
            assert_eq!(
                job_ids(&pending),
                vec![1],
                "a settled reclaim holds nothing back"
            );
            assert!(reclaims.is_empty());
        }

        #[test]
        fn a_reclaim_holds_its_victims_past_the_timer_while_its_reclaimer_is_pending() {
            let now = Utc::now();
            let until = now + chrono::Duration::seconds(10);
            let cap = until + chrono::Duration::seconds(30);
            let held = || {
                let (claim, r) = in_flight(2, vec![1], None, until);
                HashMap::from([(claim, ReclaimInFlight { cap, ..r })])
            };
            // The rejected reclaimer waits out its back-off, so it is not in the pass.
            let pass = |reclaims: &mut HashMap<_, _>, at, pending: bool| {
                let mut jobs = vec![queued(1, None), queued(3, None)];
                hold_for_reclaims_in_flight(reclaims, at, &mut jobs, &mut vec![], test_qos, |_| {
                    pending
                });
                job_ids(&jobs)
            };

            let mut reclaims = held();
            assert_eq!(pass(&mut reclaims, until, true), vec![3]);
            assert_eq!(
                pass(&mut reclaims, cap, true),
                vec![1, 3],
                "released at the cap"
            );
            assert!(reclaims.is_empty());

            let mut reclaims = held();
            assert_eq!(
                pass(&mut reclaims, until, false),
                vec![1, 3],
                "released when the reclaimer has left Pending"
            );
        }

        #[test]
        fn overlapping_reclaims_hold_all_victims_without_reordering_other_jobs() {
            let now = Utc::now();
            let mut reclaims = HashMap::from([
                in_flight(5, vec![1, 2], None, now + chrono::Duration::seconds(10)),
                in_flight(6, vec![2, 3], None, now + chrono::Duration::seconds(20)),
            ]);
            let candidates: Vec<_> = [6, 1, 4, 2, 5, 3].map(|id| queued(id, None)).into();

            let mut pending = candidates.clone();
            hold_for_reclaims_in_flight(
                &mut reclaims,
                now,
                &mut pending,
                &mut vec![],
                test_qos,
                |_| true,
            );
            assert_eq!(job_ids(&pending), vec![6, 4, 5]);

            let mut pending = candidates;
            let later = now + chrono::Duration::seconds(15);
            hold_for_reclaims_in_flight(
                &mut reclaims,
                later,
                &mut pending,
                &mut vec![],
                test_qos,
                |_| true,
            );
            assert_eq!(job_ids(&pending), vec![6, 1, 4, 5]);
        }

        #[test]
        fn a_reclaim_keeps_every_job_its_reclaimer_may_evict_off_the_freed_nodes() {
            let now = Utc::now();
            let until = now + chrono::Duration::seconds(10);
            let mut reclaims = HashMap::from([in_flight(9, vec![1], None, until)]);
            let mut burst_elsewhere = queued(3, Some("burst"));
            burst_elsewhere.spec.exclude = Some("n9".into());
            let mut pending = vec![queued(2, Some("burst")), burst_elsewhere, queued(4, None)];
            let mut borrowers = vec![queued(5, None)];

            hold_for_reclaims_in_flight(
                &mut reclaims,
                now,
                &mut pending,
                &mut borrowers,
                test_qos,
                |_| true,
            );
            assert_eq!(excluded(&pending), vec![Some("n1"), Some("n9,n1"), None]);
            assert_eq!(excluded(&borrowers), vec![Some("n1")]);

            let mut pending = vec![queued(2, Some("burst"))];
            hold_for_reclaims_in_flight(
                &mut reclaims,
                until,
                &mut pending,
                &mut vec![],
                test_qos,
                |_| true,
            );
            assert_eq!(
                excluded(&pending),
                vec![None],
                "an expired reclaim frees the nodes"
            );
        }

        #[test]
        fn an_opportunistic_reclaim_keeps_off_only_the_jobs_below_its_priority() {
            let now = Utc::now();
            let until = now + chrono::Duration::seconds(10);
            let mut reclaims = HashMap::from([in_flight(9, vec![1], Some(10), until)]);
            let mut pending = vec![queued(2, Some("burst")), queued(3, Some("dear"))];
            let mut borrowers = vec![queued(9, Some("burst")), queued(4, Some("dear"))];

            hold_for_reclaims_in_flight(
                &mut reclaims,
                now,
                &mut pending,
                &mut borrowers,
                test_qos,
                |_| true,
            );
            assert_eq!(excluded(&pending), vec![Some("n1"), None]);
            assert_eq!(
                excluded(&borrowers),
                vec![None, None],
                "nor the reclaimer itself"
            );
        }

        #[test]
        fn an_unplaceable_job_evicts_nothing_however_long_it_waits() {
            // The denial-of-service `try_preempt` would have allowed (D2): a job that
            // can never be placed anywhere must have no satisfiable victim set, so it
            // evicts nothing — not one borrowed job per cycle, forever.
            let nodes = vec![node("n1", 4)];
            let mut occupants = HashMap::new();
            occupants.insert("n1", vec![7]);
            let reclaimable: HashSet<spur_core::job::JobId> = [7].into_iter().collect();

            // Wants 16 CPUs on one node; the only node has 4. No eviction can help.
            let greedy = reclaimer(1, 16);
            assert!(
                victim_set_without_handoffs(
                    &greedy,
                    &TestVictimPool {
                        evictable: &reclaimable,
                        occupants: &occupants,
                        priority: &no_priorities(),
                        max_priority: None,
                        order: None,
                    },
                    &nodes,
                    &[],
                    Utc::now()
                )
                .is_none(),
                "an unplaceable job must never find a victim set"
            );

            // Control: a job that fits does find one, so the refusal above is caused by
            // unplaceability and not by the fixture being unsatisfiable for everyone.
            let fits = reclaimer(1, 2);
            assert_eq!(
                victim_set_without_handoffs(
                    &fits,
                    &TestVictimPool {
                        evictable: &reclaimable,
                        occupants: &occupants,
                        priority: &no_priorities(),
                        max_priority: None,
                        order: None,
                    },
                    &nodes,
                    &[],
                    Utc::now()
                ),
                Some([7].into_iter().collect())
            );
        }

        #[test]
        fn a_victim_set_that_cannot_close_the_shortfall_evicts_nothing() {
            // Atomicity: the reclaimer needs two nodes but only one can be evacuated,
            // so nothing is touched. A partial eviction destroys work without helping.
            let nodes = vec![node("n1", 4), node("n2", 4)];
            let mut occupants = HashMap::new();
            occupants.insert("n1", vec![7]); // borrowed, evacuable
            occupants.insert("n2", vec![9]); // in-quota, not evacuable
            let reclaimable: HashSet<spur_core::job::JobId> = [7].into_iter().collect();

            assert!(
                victim_set_without_handoffs(
                    &reclaimer(2, 1),
                    &TestVictimPool {
                        evictable: &reclaimable,
                        occupants: &occupants,
                        priority: &no_priorities(),
                        max_priority: None,
                        order: None,
                    },
                    &nodes,
                    &[],
                    Utc::now()
                )
                .is_none(),
                "one evacuable node cannot satisfy a two-node job, so evict nothing"
            );

            // Both evacuable: now the whole allocation is recoverable and both go.
            let mut occupants = HashMap::new();
            occupants.insert("n1", vec![7]);
            occupants.insert("n2", vec![8]);
            let reclaimable: HashSet<spur_core::job::JobId> = [7, 8].into_iter().collect();
            let victims = victim_set_without_handoffs(
                &reclaimer(2, 1),
                &TestVictimPool {
                    evictable: &reclaimable,
                    occupants: &occupants,
                    priority: &no_priorities(),
                    max_priority: None,
                    order: None,
                },
                &nodes,
                &[],
                Utc::now(),
            )
            .expect("both nodes recoverable");
            assert_eq!(victims, [7, 8].into_iter().collect());
        }

        #[test]
        fn reclaim_spends_the_lowest_priority_opportunistic_run_first() {
            // The design's eviction order: "lowest-priority opportunistic jobs first
            // (typically burst), then higher-priority idle-fill if still insufficient."
            // Previously victims were taken in node-iteration order, so a legitimate
            // claim could evict a high-priority borrowed run while a low-priority burst
            // job on another node kept running.
            let nodes = vec![node("n1", 4), node("n2", 4)];
            let mut occupants = HashMap::new();
            occupants.insert("n1", vec![7]); // high-priority idle-fill
            occupants.insert("n2", vec![9]); // low-priority burst
            let reclaimable: HashSet<spur_core::job::JobId> = [7, 9].into_iter().collect();
            let priorities: HashMap<spur_core::job::JobId, i32> =
                [(7, 5000), (9, 10)].into_iter().collect();

            // One node needed, so exactly one victim: the cheaper one.
            let victims = victim_set_without_handoffs(
                &reclaimer(1, 1),
                &TestVictimPool {
                    evictable: &reclaimable,
                    occupants: &occupants,
                    priority: &priorities,
                    max_priority: None,
                    order: None,
                },
                &nodes,
                &[],
                Utc::now(),
            )
            .expect("one evacuable node is enough");
            assert_eq!(
                victims,
                [9].into_iter().collect(),
                "the low-priority burst run must be evicted, not the high-priority borrower"
            );

            // n1 is listed first, so a node-order implementation would have picked 7.
            assert!(
                !victims.contains(&7),
                "high-priority borrower must be spared"
            );
        }

        #[test]
        fn reclaim_climbs_to_a_costlier_victim_only_when_it_must() {
            // Two nodes needed and only two available, so both go regardless of
            // priority -- the ordering decides *which first*, never whether enough is
            // taken to satisfy the claim.
            let nodes = vec![node("n1", 4), node("n2", 4)];
            let mut occupants = HashMap::new();
            occupants.insert("n1", vec![7]);
            occupants.insert("n2", vec![9]);
            let reclaimable: HashSet<spur_core::job::JobId> = [7, 9].into_iter().collect();
            let priorities: HashMap<spur_core::job::JobId, i32> =
                [(7, 5000), (9, 10)].into_iter().collect();

            let victims = victim_set_without_handoffs(
                &reclaimer(2, 1),
                &TestVictimPool {
                    evictable: &reclaimable,
                    occupants: &occupants,
                    priority: &priorities,
                    max_priority: None,
                    order: None,
                },
                &nodes,
                &[],
                Utc::now(),
            )
            .expect("both nodes recoverable");
            assert_eq!(victims, [7, 9].into_iter().collect());
        }

        #[test]
        fn an_opportunistic_reclaimer_cannot_displace_dearer_opportunistic_work() {
            // Rule (B): "A burst job (low priority, idle_fill_preemptable = true)
            // cannot displace a higher-priority idle-fill job." The ceiling is the
            // reclaimer's own priority, so a cheap opportunistic job finds no victim
            // set at all when the only candidate outranks it.
            let nodes = vec![node("n1", 4)];
            let mut occupants = HashMap::new();
            occupants.insert("n1", vec![7]); // dear borrowed run
            let reclaimable: HashSet<spur_core::job::JobId> = [7].into_iter().collect();
            let priorities: HashMap<spur_core::job::JobId, i32> = [(7, 6000)].into_iter().collect();

            let cheap = reclaimer(1, 1); // priority 0 in the fixture
            assert!(
                victim_set_without_handoffs(
                    &cheap,
                    &TestVictimPool {
                        evictable: &reclaimable,
                        occupants: &occupants,
                        priority: &priorities,
                        // An opportunistic reclaimer at burst priority.
                        max_priority: Some(1001),
                        order: None,
                    },
                    &nodes,
                    &[],
                    Utc::now()
                )
                .is_none(),
                "a low-priority opportunistic job must not evict a dearer one"
            );

            // Control: with no ceiling -- a job holding a real quota claim -- the same
            // victim is fair game, so the refusal above is the ceiling and not the
            // fixture being unsatisfiable.
            assert_eq!(
                victim_set_without_handoffs(
                    &cheap,
                    &TestVictimPool {
                        evictable: &reclaimable,
                        occupants: &occupants,
                        priority: &priorities,
                        max_priority: None,
                        order: None,
                    },
                    &nodes,
                    &[],
                    Utc::now()
                ),
                Some([7].into_iter().collect()),
                "a legitimate claim may reclaim any borrowed capacity"
            );
        }

        #[test]
        fn an_opportunistic_reclaimer_may_displace_strictly_cheaper_work() {
            // The other half of rule (B): a higher-priority idle-fill job does outrank
            // a lower-priority burst job. Strictly lower, so an equal-priority victim
            // is still protected.
            let nodes = vec![node("n1", 4)];
            let mut occupants = HashMap::new();
            occupants.insert("n1", vec![9]); // cheap burst victim
            let reclaimable: HashSet<spur_core::job::JobId> = [9].into_iter().collect();
            let priorities: HashMap<spur_core::job::JobId, i32> = [(9, 1001)].into_iter().collect();

            let dear = reclaimer(1, 1);
            assert_eq!(
                victim_set_without_handoffs(
                    &dear,
                    &TestVictimPool {
                        evictable: &reclaimable,
                        occupants: &occupants,
                        priority: &priorities,
                        max_priority: Some(6000),
                        order: None,
                    },
                    &nodes,
                    &[],
                    Utc::now()
                ),
                Some([9].into_iter().collect()),
                "a dearer opportunistic job displaces a strictly cheaper one"
            );

            // Equal priority is not "strictly lower", so nothing moves.
            assert!(
                victim_set_without_handoffs(
                    &dear,
                    &TestVictimPool {
                        evictable: &reclaimable,
                        occupants: &occupants,
                        priority: &priorities,
                        max_priority: Some(1001),
                        order: None,
                    },
                    &nodes,
                    &[],
                    Utc::now()
                )
                .is_none(),
                "equal priority must not be displaced"
            );
        }

        #[test]
        fn victim_order_is_deterministic_when_priorities_tie() {
            // Equal priority must not leave the choice to node registration order.
            let nodes = vec![node("n2", 4), node("n1", 4)];
            let mut occupants = HashMap::new();
            occupants.insert("n1", vec![7]);
            occupants.insert("n2", vec![9]);
            let reclaimable: HashSet<spur_core::job::JobId> = [7, 9].into_iter().collect();
            let priorities: HashMap<spur_core::job::JobId, i32> =
                [(7, 100), (9, 100)].into_iter().collect();

            let victims = victim_set_without_handoffs(
                &reclaimer(1, 1),
                &TestVictimPool {
                    evictable: &reclaimable,
                    occupants: &occupants,
                    priority: &priorities,
                    max_priority: None,
                    order: None,
                },
                &nodes,
                &[],
                Utc::now(),
            )
            .expect("one evacuable node is enough");
            assert_eq!(
                victims,
                [7].into_iter().collect(),
                "ties break on node name, so n1's occupant goes even though n2 is listed first"
            );
        }

        fn facts(elapsed_secs: u64, nodes: u32) -> VictimFacts {
            VictimFacts {
                elapsed_secs,
                nodes,
            }
        }

        /// The victims a preemptor needing `needed` nodes evicts from `layout` under
        /// `keys`; every job is evictable at 100 unless `priorities` says otherwise.
        fn choose(
            keys: &[VictimOrderKey],
            facts: &[(spur_core::job::JobId, VictimFacts)],
            layout: &[(&str, &[spur_core::job::JobId])],
            needed: u32,
            preemptor: spur_core::job::JobId,
            priorities: &[(spur_core::job::JobId, i32)],
        ) -> Option<HashSet<spur_core::job::JobId>> {
            let nodes: Vec<Node> = layout.iter().rev().map(|(name, _)| node(name, 4)).collect();
            let occupants: HashMap<&str, Vec<spur_core::job::JobId>> = layout
                .iter()
                .map(|(name, jobs)| (*name, jobs.to_vec()))
                .collect();
            let evictable: HashSet<spur_core::job::JobId> = layout
                .iter()
                .flat_map(|(_, jobs)| jobs.iter().copied())
                .collect();
            let priority: HashMap<spur_core::job::JobId, i32> = evictable
                .iter()
                .map(|id| (*id, 100))
                .chain(priorities.iter().copied())
                .collect();
            let facts: HashMap<_, _> = facts.iter().copied().collect();
            let mut pending = reclaimer(needed, 4);
            pending.job_id = preemptor;
            victim_set_without_handoffs(
                &pending,
                &TestVictimPool {
                    evictable: &evictable,
                    occupants: &occupants,
                    priority: &priority,
                    max_priority: None,
                    order: Some(VictimOrder::new(keys, &facts, preemptor)),
                },
                &nodes,
                &[],
                Utc::now(),
            )
        }

        fn ids(ids: &[spur_core::job::JobId]) -> HashSet<spur_core::job::JobId> {
            ids.iter().copied().collect()
        }

        #[test]
        fn a_multi_node_burst_job_already_chosen_is_credited_for_every_node_it_frees() {
            // Two nodes needed, two 4-node burst jobs: one is enough for any preemptor.
            let layout: &[(&str, &[spur_core::job::JobId])] = &[
                ("n1", &[100]),
                ("n2", &[100]),
                ("n3", &[100]),
                ("n4", &[100]),
                ("n5", &[200]),
                ("n6", &[200]),
                ("n7", &[200]),
                ("n8", &[200]),
            ];
            for keys in [
                &[VictimOrderKey::Hash][..],
                &[][..],
                &DEFAULT_VICTIM_ORDER[..],
            ] {
                for preemptor in 1..=64 {
                    let victims = choose(keys, &[], layout, 2, preemptor, &[])
                        .expect("one burst job is enough");
                    assert_eq!(victims.len(), 1, "preemptor {preemptor} under {keys:?}");
                }
            }
        }

        #[test]
        fn the_recount_stops_at_the_nodes_needed_and_still_takes_every_job_on_them() {
            // Job 100 spans n1 and n2, and n2 also holds 101: both are taken, then n3.
            let layout: &[(&str, &[spur_core::job::JobId])] = &[
                ("n1", &[100]),
                ("n2", &[100, 101]),
                ("n3", &[200]),
                ("n4", &[300]),
            ];
            let victims = choose(&[], &[], layout, 3, 1, &[]).unwrap();
            assert_eq!(victims, ids(&[100, 101, 200]));
        }

        #[test]
        fn fewest_jobs_takes_the_node_that_adds_fewer_jobs() {
            let layout: &[(&str, &[spur_core::job::JobId])] = &[("n1", &[7, 8]), ("n2", &[9])];
            assert_eq!(
                choose(&[], &[], layout, 1, 1, &[]),
                Some(ids(&[7, 8])),
                "control: without a key, node name picks n1"
            );
            assert_eq!(
                choose(&[VictimOrderKey::FewestJobs], &[], layout, 1, 1, &[]),
                Some(ids(&[9]))
            );
        }

        #[test]
        fn least_work_takes_the_cheaper_work_first() {
            let layout: &[(&str, &[spur_core::job::JobId])] = &[("n1", &[7]), ("n2", &[9])];
            let facts = [(7, facts(3600, 1)), (9, facts(60, 1))];
            assert_eq!(
                choose(&[], &facts, layout, 1, 1, &[]),
                Some(ids(&[7])),
                "control: without a key, node name picks n1"
            );
            assert_eq!(
                choose(&[VictimOrderKey::LeastWork], &facts, layout, 1, 1, &[]),
                Some(ids(&[9]))
            );
        }

        #[test]
        fn a_hash_order_stops_favouring_the_lowest_node_name() {
            // The pinned hash puts n2 ahead of n1 for preemptor 1, and n1 ahead for 2.
            let layout: &[(&str, &[spur_core::job::JobId])] = &[("n1", &[7]), ("n2", &[9])];
            let keys = [VictimOrderKey::Hash];
            assert_eq!(choose(&keys, &[], layout, 1, 1, &[]), Some(ids(&[9])));
            assert_eq!(choose(&keys, &[], layout, 1, 2, &[]), Some(ids(&[7])));
        }

        #[test]
        fn the_default_order_weighs_work_before_jobs() {
            // n1 holds one old job; n2 two fresh ones. Less work wins.
            let layout: &[(&str, &[spur_core::job::JobId])] = &[("n2", &[8, 9]), ("n1", &[7])];
            let facts = [(7, facts(7200, 1)), (8, facts(10, 1)), (9, facts(10, 1))];
            assert_eq!(
                choose(&DEFAULT_VICTIM_ORDER, &facts, layout, 1, 1, &[]),
                Some(ids(&[8, 9]))
            );
        }

        #[test]
        fn a_wide_job_is_not_evicted_to_free_one_node() {
            // One node needed: n0 holds two 1-node jobs, n1..n64 one 64-node job, all an
            // hour old. The wide job frees one useful node for 64 node-hours of work.
            let names: Vec<String> = (0..=64).map(|i| format!("n{i:02}")).collect();
            let mut layout: Vec<(&str, &[spur_core::job::JobId])> = vec![(&names[0], &[1, 2])];
            layout.extend(names[1..].iter().map(|n| (n.as_str(), &[100][..])));
            let facts = [
                (1, facts(3600, 1)),
                (2, facts(3600, 1)),
                (100, facts(3600, 64)),
            ];
            assert_eq!(
                choose(&DEFAULT_VICTIM_ORDER, &facts, &layout, 1, 1, &[]),
                Some(ids(&[1, 2]))
            );
            assert_eq!(
                choose(&[VictimOrderKey::FewestJobs], &facts, &layout, 1, 1, &[]),
                Some(ids(&[100])),
                "control: fewest_jobs first takes the wide job"
            );
        }

        #[test]
        fn a_pick_is_credited_only_with_the_nodes_still_needed() {
            // One node needed: job 10 has run an hour on n1-n4, job 20 two hours on n5.
            // Credited for all four nodes, job 10 would look like a quarter-hour per node.
            let layout: &[(&str, &[spur_core::job::JobId])] = &[
                ("n1", &[10]),
                ("n2", &[10]),
                ("n3", &[10]),
                ("n4", &[10]),
                ("n5", &[20]),
            ];
            let facts = [(10, facts(3600, 4)), (20, facts(7200, 1))];
            assert_eq!(
                choose(&[VictimOrderKey::LeastWork], &facts, layout, 1, 1, &[]),
                Some(ids(&[20]))
            );
        }

        #[test]
        fn a_wide_job_is_taken_for_the_nodes_it_frees_not_node_by_node() {
            // Four nodes needed: a 4-node job on n1-n4 and four 1-node jobs on n5-n8, all
            // an hour old. Same nodes, same work, one eviction instead of four.
            let layout: &[(&str, &[spur_core::job::JobId])] = &[
                ("n1", &[100]),
                ("n2", &[100]),
                ("n3", &[100]),
                ("n4", &[100]),
                ("n5", &[5]),
                ("n6", &[6]),
                ("n7", &[7]),
                ("n8", &[8]),
            ];
            let facts = [
                (100, facts(3600, 4)),
                (5, facts(3600, 1)),
                (6, facts(3600, 1)),
                (7, facts(3600, 1)),
                (8, facts(3600, 1)),
            ];
            for keys in [
                &DEFAULT_VICTIM_ORDER[..],
                &[VictimOrderKey::FewestJobs, VictimOrderKey::LeastWork][..],
                &[VictimOrderKey::LeastWork, VictimOrderKey::FewestJobs][..],
            ] {
                assert_eq!(
                    choose(keys, &facts, layout, 4, 1, &[]),
                    Some(ids(&[100])),
                    "{keys:?}"
                );
            }
        }

        #[test]
        fn no_set_is_enough_even_with_an_order_set() {
            // Three nodes are needed but only two can be evacuated.
            let layout: &[(&str, &[spur_core::job::JobId])] = &[("n1", &[7]), ("n2", &[8])];
            for keys in [&DEFAULT_VICTIM_ORDER[..], &[VictimOrderKey::Hash][..]] {
                assert_eq!(choose(keys, &[], layout, 3, 1, &[]), None, "{keys:?}");
            }
        }

        /// Runs the search alone over `layout`, every job at equal priority, and returns
        /// how many ranks it computed and how many nodes it walked counting freed nodes.
        fn search_work(
            keys: &[VictimOrderKey],
            layout: &[(&str, Vec<spur_core::job::JobId>)],
            short: usize,
        ) -> (usize, usize) {
            let nodes: Vec<Node> = layout.iter().map(|(name, _)| node(name, 4)).collect();
            let evacuable: Vec<(&Node, &[spur_core::job::JobId])> = nodes
                .iter()
                .zip(layout)
                .map(|(node, (_, jobs))| (node, jobs.as_slice()))
                .collect();
            let facts = HashMap::new();
            let pool = TestVictimPool {
                evictable: &HashSet::new(),
                occupants: &HashMap::new(),
                priority: &HashMap::new(),
                max_priority: None,
                order: Some(VictimOrder::new(keys, &facts, 1)),
            };
            let mut search = VictimSearch::new(&evacuable, pool.priority, pool.order.as_ref());
            search
                .pick(short, &mut SearchBudget::default())
                .expect("the layout has enough nodes");
            (search.ranked.get(), search.walked.get())
        }

        #[test]
        fn one_wide_victim_is_walked_once_not_once_per_node() {
            let layout: Vec<_> = (0..4000).map(|i| (format!("n{i:04}"), vec![7])).collect();
            let layout: Vec<(&str, Vec<_>)> = layout
                .iter()
                .map(|(n, j)| (n.as_str(), j.clone()))
                .collect();
            let (ranked, walked) = search_work(&DEFAULT_VICTIM_ORDER, &layout, 1);
            assert_eq!(ranked, 4000, "every node ranked once");
            assert!(
                walked <= 1,
                "walked {walked} nodes for a one-node shortfall"
            );
            let (_, walked) = search_work(&DEFAULT_VICTIM_ORDER, &layout, 1000);
            assert!(
                walked <= 1000,
                "walked {walked}: the job is counted once, up to the cap"
            );
        }

        #[test]
        fn picks_re_rank_only_the_nodes_they_change() {
            // 3000 one-job nodes and a 1000-node shortfall: no pick changes any other node.
            let layout: Vec<_> = (0..3000)
                .map(|i| (format!("n{i:04}"), vec![i as spur_core::job::JobId + 1]))
                .collect();
            let layout: Vec<(&str, Vec<_>)> = layout
                .iter()
                .map(|(n, j)| (n.as_str(), j.clone()))
                .collect();
            let (ranked, _) = search_work(&DEFAULT_VICTIM_ORDER, &layout, 1000);
            assert_eq!(ranked, 3000);
        }

        /// The same greedy choice without the search's shortcuts: every node re-ranked
        /// from scratch after every pick.
        fn full_re_rank(
            evacuable: &[(&Node, &[spur_core::job::JobId])],
            order: &VictimOrder<'_>,
            mut short: usize,
        ) -> HashSet<spur_core::job::JobId> {
            let mut victims = HashSet::new();
            let mut taken = vec![false; evacuable.len()];
            let covered = |j: usize, victims: &HashSet<_>, adding: &[_]| {
                evacuable[j]
                    .1
                    .iter()
                    .all(|id| victims.contains(id) || adding.contains(id))
            };
            while short > 0 {
                let adding_at = |i: usize| -> Vec<spur_core::job::JobId> {
                    evacuable[i]
                        .1
                        .iter()
                        .copied()
                        .filter(|id| !victims.contains(id))
                        .collect()
                };
                let best = (0..evacuable.len())
                    .filter(|&i| !taken[i])
                    .min_by_key(|&i| {
                        let adding = adding_at(i);
                        let freed = (0..evacuable.len())
                            .filter(|&j| !taken[j] && covered(j, &victims, &adding))
                            .count()
                            .min(short);
                        let name = &evacuable[i].0.name;
                        let rank = order.rank(order.hash(name), &adding, freed as u32);
                        (order.key(&rank), name.clone())
                    })
                    .expect("every node is evacuable");
                victims.extend(adding_at(best));
                for (j, done) in taken.iter_mut().enumerate() {
                    if !*done && covered(j, &victims, &[]) {
                        *done = true;
                        short = short.saturating_sub(1);
                    }
                }
            }
            victims
        }

        #[test]
        fn the_search_matches_a_full_re_rank_after_every_pick() {
            // Seeded layouts of overlapping multi-node jobs; a fixed LCG keeps them repeatable.
            let mut seed: u64 = 0x5eed;
            let mut next = |bound: u64| {
                seed = seed
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                (seed >> 33) % bound
            };
            let orders: [&[VictimOrderKey]; 4] = [
                &DEFAULT_VICTIM_ORDER,
                &[
                    VictimOrderKey::FewestJobs,
                    VictimOrderKey::LeastWork,
                    VictimOrderKey::Hash,
                ],
                &[VictimOrderKey::FewestJobs],
                &[VictimOrderKey::LeastWork],
            ];
            for case in 0..400 {
                let n = 3 + next(7) as usize;
                let mut on_node: Vec<Vec<spur_core::job::JobId>> = vec![Vec::new(); n];
                let mut facts_of = HashMap::new();
                for job in 1..=(n as spur_core::job::JobId + next(4) as spur_core::job::JobId) {
                    let span = 1 + next(3) as usize;
                    let first = next(n as u64) as usize;
                    for k in 0..span.min(n) {
                        on_node[(first + k * (1 + next(2) as usize)) % n].push(job);
                    }
                    facts_of.insert(job, facts(600 * (1 + next(10)), span as u32));
                }
                for (i, jobs) in on_node.iter_mut().enumerate() {
                    jobs.sort_unstable();
                    jobs.dedup();
                    if jobs.is_empty() {
                        jobs.push(1000 + i as spur_core::job::JobId);
                    }
                }
                let nodes: Vec<Node> = (0..n).map(|i| node(&format!("n{i}"), 4)).collect();
                let evacuable: Vec<(&Node, &[spur_core::job::JobId])> = nodes
                    .iter()
                    .zip(&on_node)
                    .map(|(n, j)| (n, j.as_slice()))
                    .collect();
                let keys = orders[case % orders.len()];
                let short = 1 + next(n as u64) as usize;
                let pool = TestVictimPool {
                    evictable: &HashSet::new(),
                    occupants: &HashMap::new(),
                    priority: &HashMap::new(),
                    max_priority: None,
                    order: Some(VictimOrder::new(keys, &facts_of, 1)),
                };
                let mut search = VictimSearch::new(&evacuable, pool.priority, pool.order.as_ref());
                search
                    .pick(short, &mut SearchBudget::default())
                    .expect("every node is evacuable");
                let expected = full_re_rank(&evacuable, pool.order.as_ref().unwrap(), short);
                assert_eq!(
                    search.victims, expected,
                    "case {case}: {on_node:?} short {short} {keys:?}"
                );
            }
        }

        #[test]
        fn a_one_node_gpu_total_asks_one_node_for_all_of_it() {
            let mut one = reclaimer(1, 1);
            one.spec.gpus = Some(spur_core::gpu_request::GpuRequest::new(8, None));
            one.spec.memory_per_gpu_mb = Some(1000);
            let request = backfill::job_resource_request(&one);
            assert_eq!((request.device_count("gpu"), request.memory_mb), (8, 8000));

            let mut two = one.clone();
            two.spec.num_nodes = 2;
            let request = backfill::job_resource_request(&two);
            assert_eq!(
                (request.device_count("gpu"), request.memory_mb),
                (1, 1000),
                "spread over two nodes, each node only needs one"
            );
        }

        #[test]
        fn victim_search_continues_when_its_ranked_seed_cannot_place_the_job() {
            let gpu_node = |name: &str, count: u32| {
                let mut n = node(name, 4);
                n.total_resources.devices = (0..count)
                    .map(|i| spur_core::device::Device::gpu(u64::from(i) + 1, "mi300x", i))
                    .collect();
                n
            };
            let nodes = vec![gpu_node("a1", 1), gpu_node("a2", 1), gpu_node("z9", 8)];
            let occupants: HashMap<&str, Vec<spur_core::job::JobId>> =
                [("a1", vec![1]), ("a2", vec![2]), ("z9", vec![3])]
                    .into_iter()
                    .collect();
            let evictable: HashSet<spur_core::job::JobId> = [1, 2, 3].into_iter().collect();
            let pool = TestVictimPool {
                evictable: &evictable,
                occupants: &occupants,
                priority: &no_priorities(),
                max_priority: None,
                order: None,
            };
            let mut wants = reclaimer(2, 1);
            wants.spec.gpus = Some(spur_core::gpu_request::GpuRequest::new(9, None));
            let set = victim_set_without_handoffs(&wants, &pool, &nodes, &[], Utc::now());
            assert_eq!(set, Some(ids(&[1, 3])));

            wants.spec.gpus = Some(spur_core::gpu_request::GpuRequest::new(2, None));
            let set = victim_set_without_handoffs(&wants, &pool, &nodes, &[], Utc::now());
            assert_eq!(set, Some(ids(&[1, 2])), "control: two GPUs fit");
        }

        #[test]
        fn qos_priority_still_outranks_every_key() {
            // n1's single job is dearer, n2's two jobs are cheaper: the cheaper QOS is
            // spent first even though fewer jobs would favour n1.
            let layout: &[(&str, &[spur_core::job::JobId])] = &[("n1", &[7]), ("n2", &[8, 9])];
            assert_eq!(
                choose(&DEFAULT_VICTIM_ORDER, &[], layout, 1, 1, &[(7, 200)]),
                Some(ids(&[8, 9]))
            );
        }

        #[test]
        fn keys_with_nothing_to_separate_fall_back_to_node_name() {
            let layout: &[(&str, &[spur_core::job::JobId])] = &[("n1", &[7]), ("n2", &[9])];
            let keys = [VictimOrderKey::FewestJobs, VictimOrderKey::LeastWork];
            assert_eq!(choose(&keys, &[], layout, 1, 1, &[]), Some(ids(&[7])));
        }

        #[test]
        fn protected_cpu_allocation_cannot_be_recovered() {
            let nodes = vec![node("n1", 4)];
            let mut occupants = HashMap::new();
            occupants.insert("n1", vec![7, 9]); // 7 borrowed, 9 has a claim
            let reclaimable: HashSet<spur_core::job::JobId> = [7].into_iter().collect();

            assert!(victim_set_without_handoffs(
                &reclaimer(1, 3),
                &TestVictimPool {
                    evictable: &reclaimable,
                    occupants: &occupants,
                    priority: &no_priorities(),
                    max_priority: None,
                    order: None,
                },
                &nodes,
                &[],
                Utc::now()
            )
            .is_none());
        }

        #[test]
        fn the_exempt_window_doubles_per_eviction_and_is_capped() {
            // A borrowed job evicted repeatedly is protected for longer each time, so
            // lend/evict/re-lend converges instead of spinning every five seconds (D11).
            assert_eq!(idle_fill_exempt_window(60, 0), 60);
            assert_eq!(idle_fill_exempt_window(60, 1), 120);
            assert_eq!(idle_fill_exempt_window(60, 4), 960);
            // Capped, and an absurd count must not overflow into a panic.
            assert_eq!(idle_fill_exempt_window(60, 20), 3600);
            assert_eq!(idle_fill_exempt_window(u32::MAX, u32::MAX), 3600);
        }
    }

    pub(crate) mod dispatch_trigger_tests {
        use super::*;
        use spur_core::config::SlurmConfig;
        use spur_core::node::{NodeSource, NodeState};
        use std::sync::atomic::{AtomicU32, Ordering};
        use tempfile::TempDir;
        use tonic::transport::server::TcpIncoming;
        use tonic::transport::Server;

        /// Minimal SlurmAgent: counts cancel_job calls, so tests can assert the
        /// controller actually tried to stop the job on nodes that did launch
        /// it. `reject_launch_as` makes launch_job fail with a given
        /// classification instead of succeeding. `launch_delay` sleeps inside
        /// `launch_job` before responding, standing in for the node-side work
        /// (resource allocation, GPU device-injection planning, process
        /// spawn) a real agent does — used to measure confirmation latency
        /// under a synthetic per-node launch cost rather than estimating it.
        struct MockAgent {
            cancel_calls: Arc<AtomicU32>,
            release_pmix_calls: Arc<AtomicU32>,
            reject_launch_as: Option<spur_proto::proto::LaunchFailureKind>,
            launch_delay: Duration,
            register_delay: Duration,
            /// Sleeps inside `cancel_job` before acknowledging, standing in for a slow
            /// agent — used to race a real completion report against force-finish.
            cancel_delay: Duration,
            /// launch_job fails with this gRPC status instead of answering, for
            /// example ResourceExhausted from a node whose local allocation table
            /// already holds the GPUs, or NotFound from an operator with no SpurJob.
            reject_with_status: Option<tonic::Status>,
            /// Records each `LaunchJobRequest.task_fanout` this agent receives,
            /// so tests can assert on it without a real spurd behind the RPC.
            fanout_calls: Option<Arc<std::sync::Mutex<Vec<bool>>>>,
            launch_requests:
                Option<Arc<std::sync::Mutex<Vec<spur_proto::proto::LaunchJobRequest>>>>,
            /// start_job fails, standing in for a node that confirmed its
            /// launch but could not then release the workload.
            reject_start: bool,
            start_calls: Arc<AtomicU32>,
            cancelled_attempts: Arc<std::sync::Mutex<Vec<u32>>>,
            cancel_requests: Arc<std::sync::Mutex<Vec<spur_proto::proto::AgentCancelJobRequest>>>,
            signal_requests: Arc<std::sync::Mutex<Vec<spur_proto::proto::AgentSignalJobRequest>>>,
            suspend_calls: Arc<AtomicU32>,
            /// Hostname `ping` answers with, as a real agent reports its node name.
            ping_hostname: String,
            /// Records each `node_memory_ceiling_mb` this agent receives on
            /// `LaunchJob`/`RegisterJobAllocation`, so tests can assert the
            /// controller filled it without a real spurd behind the RPC.
            captured_node_memory_ceiling_mb: Option<Arc<std::sync::Mutex<Vec<u64>>>>,
        }

        #[tonic::async_trait]
        impl spur_proto::proto::slurm_agent_server::SlurmAgent for MockAgent {
            type StreamJobOutputStream =
                tonic::codegen::BoxStream<spur_proto::proto::StreamJobOutputChunk>;
            type InteractiveSessionStream =
                tonic::codegen::BoxStream<spur_proto::proto::InteractiveOutput>;

            async fn start_job(
                &self,
                _request: tonic::Request<spur_proto::proto::AgentStartJobRequest>,
            ) -> Result<tonic::Response<()>, tonic::Status> {
                self.start_calls.fetch_add(1, Ordering::SeqCst);
                if self.reject_start {
                    return Err(tonic::Status::internal("job has not been started yet"));
                }
                Ok(tonic::Response::new(()))
            }

            async fn ping(
                &self,
                _request: tonic::Request<()>,
            ) -> Result<tonic::Response<spur_proto::proto::PingResponse>, tonic::Status>
            {
                Ok(tonic::Response::new(spur_proto::proto::PingResponse {
                    hostname: self.ping_hostname.clone(),
                    ..Default::default()
                }))
            }

            async fn await_step(
                &self,
                _request: tonic::Request<spur_proto::proto::AwaitStepRequest>,
            ) -> Result<tonic::Response<spur_proto::proto::RunCommandResponse>, tonic::Status>
            {
                Err(tonic::Status::unimplemented("not used in tests"))
            }

            async fn launch_job(
                &self,
                request: tonic::Request<spur_proto::proto::LaunchJobRequest>,
            ) -> Result<tonic::Response<spur_proto::proto::LaunchJobResponse>, tonic::Status>
            {
                if !self.launch_delay.is_zero() {
                    tokio::time::sleep(self.launch_delay).await;
                }
                if let Some(status) = &self.reject_with_status {
                    return Err(status.clone());
                }
                if let Some(kind) = self.reject_launch_as {
                    return Ok(tonic::Response::new(spur_proto::proto::LaunchJobResponse {
                        success: false,
                        error: "prolog failed: prolog_slurmd script exited with exit status: 1"
                            .into(),
                        failure_kind: kind as i32,
                        ..Default::default()
                    }));
                }
                // Echo a path keyed by task_offset so tests can assert the
                // controller keeps the primary node's (task_offset == 0) path.
                let req = request.into_inner();
                if let Some(sink) = &self.fanout_calls {
                    sink.lock().unwrap().push(req.task_fanout);
                }
                if let Some(sink) = &self.captured_node_memory_ceiling_mb {
                    sink.lock().unwrap().push(req.node_memory_ceiling_mb);
                }
                if let Some(sink) = &self.launch_requests {
                    sink.lock().unwrap().push(req.clone());
                }
                let path = format!("/spool/off{}/spur.out", req.task_offset);
                Ok(tonic::Response::new(spur_proto::proto::LaunchJobResponse {
                    success: true,
                    error: String::new(),
                    stdout_path: path.clone(),
                    stderr_path: path,
                    ..Default::default()
                }))
            }

            async fn prepare_pmix(
                &self,
                _request: tonic::Request<spur_proto::proto::PreparePmixRequest>,
            ) -> Result<tonic::Response<spur_proto::proto::PreparePmixResponse>, tonic::Status>
            {
                Ok(tonic::Response::new(
                    spur_proto::proto::PreparePmixResponse {
                        success: true,
                        error: String::new(),
                    },
                ))
            }

            async fn release_pmix(
                &self,
                _request: tonic::Request<spur_proto::proto::ReleasePmixRequest>,
            ) -> Result<tonic::Response<spur_proto::proto::ReleasePmixResponse>, tonic::Status>
            {
                self.release_pmix_calls.fetch_add(1, Ordering::SeqCst);
                Ok(tonic::Response::new(
                    spur_proto::proto::ReleasePmixResponse {},
                ))
            }

            async fn signal_job(
                &self,
                request: tonic::Request<spur_proto::proto::AgentSignalJobRequest>,
            ) -> Result<tonic::Response<()>, tonic::Status> {
                self.signal_requests
                    .lock()
                    .unwrap()
                    .push(*request.get_ref());
                Ok(tonic::Response::new(()))
            }

            async fn cancel_job(
                &self,
                request: tonic::Request<spur_proto::proto::AgentCancelJobRequest>,
            ) -> Result<tonic::Response<()>, tonic::Status> {
                if !self.cancel_delay.is_zero() {
                    tokio::time::sleep(self.cancel_delay).await;
                }
                self.cancelled_attempts
                    .lock()
                    .unwrap()
                    .push(request.get_ref().run_attempt);
                self.cancel_requests
                    .lock()
                    .unwrap()
                    .push(*request.get_ref());
                self.cancel_calls.fetch_add(1, Ordering::SeqCst);
                Ok(tonic::Response::new(()))
            }

            async fn suspend_job(
                &self,
                _request: tonic::Request<spur_proto::proto::AgentSuspendJobRequest>,
            ) -> Result<tonic::Response<()>, tonic::Status> {
                self.suspend_calls.fetch_add(1, Ordering::SeqCst);
                Ok(tonic::Response::new(()))
            }

            async fn get_node_resources(
                &self,
                _request: tonic::Request<()>,
            ) -> Result<tonic::Response<spur_proto::proto::NodeResourcesResponse>, tonic::Status>
            {
                Ok(tonic::Response::new(Default::default()))
            }

            async fn probe_stepd(
                &self,
                _request: tonic::Request<spur_proto::proto::StepdProbeRequest>,
            ) -> Result<tonic::Response<spur_proto::proto::StepdProbeResponse>, tonic::Status>
            {
                Ok(tonic::Response::new(Default::default()))
            }

            async fn exec_in_job(
                &self,
                _request: tonic::Request<spur_proto::proto::ExecInJobRequest>,
            ) -> Result<tonic::Response<spur_proto::proto::ExecInJobResponse>, tonic::Status>
            {
                Ok(tonic::Response::new(Default::default()))
            }

            async fn run_command(
                &self,
                _request: tonic::Request<spur_proto::proto::RunCommandRequest>,
            ) -> Result<tonic::Response<spur_proto::proto::RunCommandResponse>, tonic::Status>
            {
                Ok(tonic::Response::new(Default::default()))
            }

            async fn cancel_step(
                &self,
                _request: tonic::Request<spur_proto::proto::CancelStepRequest>,
            ) -> Result<tonic::Response<()>, tonic::Status> {
                Ok(tonic::Response::new(()))
            }

            async fn claim_step(
                &self,
                _request: tonic::Request<spur_proto::proto::ClaimStepRequest>,
            ) -> Result<tonic::Response<()>, tonic::Status> {
                Ok(tonic::Response::new(()))
            }

            async fn register_job_allocation(
                &self,
                request: tonic::Request<spur_proto::proto::RegisterJobAllocationRequest>,
            ) -> Result<
                tonic::Response<spur_proto::proto::RegisterJobAllocationResponse>,
                tonic::Status,
            > {
                if !self.register_delay.is_zero() {
                    tokio::time::sleep(self.register_delay).await;
                }
                if let Some(sink) = &self.captured_node_memory_ceiling_mb {
                    sink.lock()
                        .unwrap()
                        .push(request.get_ref().node_memory_ceiling_mb);
                }
                // A prolog-rejecting node fails both dispatch paths the same way:
                // register_job_allocation carries the typed failure_kind, just as
                // launch_job does, so the controller drains+holds either way.
                if let Some(kind) = self.reject_launch_as {
                    return Ok(tonic::Response::new(
                        spur_proto::proto::RegisterJobAllocationResponse {
                            failure_kind: kind as i32,
                            error: "mock prolog failure".into(),
                        },
                    ));
                }
                Ok(tonic::Response::new(Default::default()))
            }

            async fn stream_job_output(
                &self,
                _request: tonic::Request<spur_proto::proto::StreamJobOutputRequest>,
            ) -> Result<tonic::Response<Self::StreamJobOutputStream>, tonic::Status> {
                Err(tonic::Status::unimplemented("not used in tests"))
            }

            async fn interactive_session(
                &self,
                _request: tonic::Request<tonic::Streaming<spur_proto::proto::InteractiveInput>>,
            ) -> Result<tonic::Response<Self::InteractiveSessionStream>, tonic::Status>
            {
                Err(tonic::Status::unimplemented("not used in tests"))
            }

            // k0s cluster-component + mesh RPCs: not exercised by these scheduler tests.
            async fn start_cluster_component(
                &self,
                _request: tonic::Request<spur_proto::proto::StartClusterComponentRequest>,
            ) -> Result<
                tonic::Response<spur_proto::proto::StartClusterComponentResponse>,
                tonic::Status,
            > {
                Err(tonic::Status::unimplemented("not used in tests"))
            }

            async fn stop_cluster_component(
                &self,
                _request: tonic::Request<spur_proto::proto::StopClusterComponentRequest>,
            ) -> Result<
                tonic::Response<spur_proto::proto::StopClusterComponentResponse>,
                tonic::Status,
            > {
                Err(tonic::Status::unimplemented("not used in tests"))
            }

            async fn get_cluster_component_status(
                &self,
                _request: tonic::Request<spur_proto::proto::GetClusterComponentStatusRequest>,
            ) -> Result<
                tonic::Response<spur_proto::proto::GetClusterComponentStatusResponse>,
                tonic::Status,
            > {
                Err(tonic::Status::unimplemented("not used in tests"))
            }

            async fn install_k8s_kubeconfig(
                &self,
                _request: tonic::Request<spur_proto::proto::InstallK8sKubeconfigRequest>,
            ) -> Result<
                tonic::Response<spur_proto::proto::InstallK8sKubeconfigResponse>,
                tonic::Status,
            > {
                Err(tonic::Status::unimplemented("not used in tests"))
            }

            async fn create_k0s_join_token(
                &self,
                _request: tonic::Request<spur_proto::proto::CreateK0sJoinTokenRequest>,
            ) -> Result<tonic::Response<spur_proto::proto::CreateK0sJoinTokenResponse>, tonic::Status>
            {
                Err(tonic::Status::unimplemented("not used in tests"))
            }

            async fn drain_k8s_node(
                &self,
                _request: tonic::Request<spur_proto::proto::DrainK8sNodeRequest>,
            ) -> Result<tonic::Response<spur_proto::proto::DrainK8sNodeResponse>, tonic::Status>
            {
                Err(tonic::Status::unimplemented("not used in tests"))
            }

            async fn delete_k8s_node(
                &self,
                _request: tonic::Request<spur_proto::proto::DeleteK8sNodeRequest>,
            ) -> Result<tonic::Response<spur_proto::proto::DeleteK8sNodeResponse>, tonic::Status>
            {
                Err(tonic::Status::unimplemented("not used in tests"))
            }

            async fn list_k8s_nodes(
                &self,
                _request: tonic::Request<spur_proto::proto::ListK8sNodesRequest>,
            ) -> Result<tonic::Response<spur_proto::proto::ListK8sNodesResponse>, tonic::Status>
            {
                Err(tonic::Status::unimplemented("not used in tests"))
            }

            async fn get_kubeconfig(
                &self,
                _request: tonic::Request<spur_proto::proto::GetKubeconfigRequest>,
            ) -> Result<tonic::Response<spur_proto::proto::GetKubeconfigResponse>, tonic::Status>
            {
                Err(tonic::Status::unimplemented("not used in tests"))
            }

            async fn apply_mesh(
                &self,
                _request: tonic::Request<spur_proto::proto::MeshMembership>,
            ) -> Result<tonic::Response<spur_proto::proto::ApplyMeshResponse>, tonic::Status>
            {
                Err(tonic::Status::unimplemented("not used in tests"))
            }
        }

        /// Spawn a real MockAgent gRPC server on an OS-assigned localhost
        /// port. Returns the bound address and the shared cancel-call counter.
        async fn spawn_mock_agent() -> (std::net::SocketAddr, Arc<AtomicU32>) {
            spawn_mock_agent_rejecting(None).await
        }

        async fn spawn_mock_agent_rejecting(
            reject_launch_as: Option<spur_proto::proto::LaunchFailureKind>,
        ) -> (std::net::SocketAddr, Arc<AtomicU32>) {
            spawn_mock_agent_full(reject_launch_as, Duration::ZERO).await
        }

        /// Like [`spawn_mock_agent`], but `launch_job` sleeps `delay` before
        /// accepting — a synthetic stand-in for a real agent's launch pipeline,
        /// so latency tests measure a real (if synthetic) number instead of
        /// guessing one.
        async fn spawn_mock_agent_with_delay(
            delay: Duration,
        ) -> (std::net::SocketAddr, Arc<AtomicU32>) {
            spawn_mock_agent_full(None, delay).await
        }

        /// Like [`spawn_mock_agent_with_delay`], but the delay lands on
        /// `register_job_allocation` — the srun allocation path, not the batch launch.
        async fn spawn_mock_agent_with_register_delay(
            delay: Duration,
        ) -> (std::net::SocketAddr, Arc<AtomicU32>) {
            let (addr, cancel_calls, _, _) = spawn_mock_agent_capturing_fanout(
                None,
                Duration::ZERO,
                delay,
                false,
                Duration::ZERO,
            )
            .await;
            (addr, cancel_calls)
        }

        async fn spawn_mock_agent_full(
            reject_launch_as: Option<spur_proto::proto::LaunchFailureKind>,
            launch_delay: Duration,
        ) -> (std::net::SocketAddr, Arc<AtomicU32>) {
            let (addr, cancel_calls, _, _) = spawn_mock_agent_capturing_fanout(
                reject_launch_as,
                launch_delay,
                Duration::ZERO,
                false,
                Duration::ZERO,
            )
            .await;
            (addr, cancel_calls)
        }

        /// Like [`spawn_mock_agent`], but `cancel_job` sleeps `delay` before
        /// acknowledging, widening the window before the agent's release lands.
        async fn spawn_mock_agent_with_cancel_delay(
            delay: Duration,
        ) -> (std::net::SocketAddr, Arc<AtomicU32>) {
            let (addr, cancel_calls, _, _) = spawn_mock_agent_capturing_fanout(
                None,
                Duration::ZERO,
                Duration::ZERO,
                false,
                delay,
            )
            .await;
            (addr, cancel_calls)
        }

        /// Like [`spawn_mock_agent`], but also records every
        /// `LaunchJobRequest.task_fanout` this agent receives when `capture` is
        /// true, so a test can assert on it — `spawn_mock_agent`/`_rejecting`/
        /// `_with_delay` don't need this, so they pass `capture: false` and
        /// discard the (empty) sink.
        /// Mock agent that records `node_memory_ceiling_mb` from every
        /// `LaunchJob`/`RegisterJobAllocation` request it receives.
        async fn spawn_mock_agent_capturing_memory_ceiling(
        ) -> (std::net::SocketAddr, Arc<std::sync::Mutex<Vec<u64>>>) {
            let incoming = TcpIncoming::bind("127.0.0.1:0".parse().unwrap()).unwrap();
            let addr = incoming.local_addr().unwrap();
            let captured = Arc::new(std::sync::Mutex::new(Vec::new()));
            let agent = MockAgent {
                cancel_calls: Arc::new(AtomicU32::new(0)),
                release_pmix_calls: Arc::new(AtomicU32::new(0)),
                reject_launch_as: None,
                launch_delay: Duration::ZERO,
                register_delay: Duration::ZERO,
                reject_with_status: None,
                fanout_calls: None,
                launch_requests: None,
                reject_start: false,
                start_calls: Default::default(),
                cancel_delay: Duration::ZERO,
                cancelled_attempts: Default::default(),
                cancel_requests: Default::default(),
                signal_requests: Default::default(),
                suspend_calls: Default::default(),
                ping_hostname: String::new(),
                captured_node_memory_ceiling_mb: Some(captured.clone()),
            };
            tokio::spawn(async move {
                let _ = Server::builder()
                    .add_service(
                        spur_proto::proto::slurm_agent_server::SlurmAgentServer::new(agent),
                    )
                    .serve_with_incoming(incoming)
                    .await;
            });
            (addr, captured)
        }

        async fn spawn_mock_agent_capturing_fanout(
            reject_launch_as: Option<spur_proto::proto::LaunchFailureKind>,
            launch_delay: Duration,
            register_delay: Duration,
            capture: bool,
            cancel_delay: Duration,
        ) -> (
            std::net::SocketAddr,
            Arc<AtomicU32>,
            Arc<AtomicU32>,
            Arc<std::sync::Mutex<Vec<bool>>>,
        ) {
            let incoming = TcpIncoming::bind("127.0.0.1:0".parse().unwrap()).unwrap();
            let addr = incoming.local_addr().unwrap();
            let cancel_calls = Arc::new(AtomicU32::new(0));
            let release_pmix_calls = Arc::new(AtomicU32::new(0));
            let fanout_calls = Arc::new(std::sync::Mutex::new(Vec::new()));
            let agent = MockAgent {
                cancel_calls: cancel_calls.clone(),
                release_pmix_calls: release_pmix_calls.clone(),
                reject_launch_as,
                launch_delay,
                register_delay,
                reject_with_status: None,
                fanout_calls: capture.then(|| fanout_calls.clone()),
                launch_requests: None,
                reject_start: false,
                start_calls: Default::default(),
                cancel_delay,
                cancelled_attempts: Default::default(),
                cancel_requests: Default::default(),
                signal_requests: Default::default(),
                suspend_calls: Default::default(),
                ping_hostname: String::new(),
                captured_node_memory_ceiling_mb: None,
            };
            tokio::spawn(async move {
                let _ = Server::builder()
                    .add_service(
                        spur_proto::proto::slurm_agent_server::SlurmAgentServer::new(agent),
                    )
                    .serve_with_incoming(incoming)
                    .await;
            });
            (addr, cancel_calls, release_pmix_calls, fanout_calls)
        }

        async fn spawn_mock_agent_capturing_launches() -> (
            std::net::SocketAddr,
            Arc<std::sync::Mutex<Vec<spur_proto::proto::LaunchJobRequest>>>,
        ) {
            let (addr, launches, _) = spawn_mock_agent_counting_starts().await;
            (addr, launches)
        }

        async fn spawn_mock_agent_counting_starts() -> (
            std::net::SocketAddr,
            Arc<std::sync::Mutex<Vec<spur_proto::proto::LaunchJobRequest>>>,
            Arc<AtomicU32>,
        ) {
            let incoming = TcpIncoming::bind("127.0.0.1:0".parse().unwrap()).unwrap();
            let addr = incoming.local_addr().unwrap();
            let launches = Arc::new(std::sync::Mutex::new(Vec::new()));
            let starts = Arc::new(AtomicU32::new(0));
            let agent = MockAgent {
                cancel_calls: Arc::new(AtomicU32::new(0)),
                release_pmix_calls: Arc::new(AtomicU32::new(0)),
                reject_launch_as: None,
                launch_delay: Duration::ZERO,
                register_delay: Duration::ZERO,
                reject_with_status: None,
                fanout_calls: None,
                launch_requests: Some(launches.clone()),
                reject_start: false,
                start_calls: starts.clone(),
                cancel_delay: Duration::ZERO,
                cancelled_attempts: Default::default(),
                cancel_requests: Default::default(),
                signal_requests: Default::default(),
                suspend_calls: Default::default(),
                ping_hostname: String::new(),
                captured_node_memory_ceiling_mb: None,
            };
            tokio::spawn(async move {
                let _ = Server::builder()
                    .add_service(
                        spur_proto::proto::slurm_agent_server::SlurmAgentServer::new(agent),
                    )
                    .serve_with_incoming(incoming)
                    .await;
            });
            (addr, launches, starts)
        }

        /// Mock agent whose launch_job always fails with `status`.
        async fn spawn_mock_agent_rejecting_with_status(
            status: tonic::Status,
        ) -> std::net::SocketAddr {
            let incoming = TcpIncoming::bind("127.0.0.1:0".parse().unwrap()).unwrap();
            let addr = incoming.local_addr().unwrap();
            let agent = MockAgent {
                cancel_calls: Arc::new(AtomicU32::new(0)),
                reject_launch_as: None,
                launch_delay: Duration::ZERO,
                register_delay: Duration::ZERO,
                reject_with_status: Some(status),
                release_pmix_calls: Arc::new(AtomicU32::new(0)),
                fanout_calls: None,
                launch_requests: None,
                reject_start: false,
                start_calls: Default::default(),
                cancel_delay: Duration::ZERO,
                cancelled_attempts: Default::default(),
                cancel_requests: Default::default(),
                signal_requests: Default::default(),
                suspend_calls: Default::default(),
                ping_hostname: String::new(),
                captured_node_memory_ceiling_mb: None,
            };
            tokio::spawn(async move {
                let _ = Server::builder()
                    .add_service(
                        spur_proto::proto::slurm_agent_server::SlurmAgentServer::new(agent),
                    )
                    .serve_with_incoming(incoming)
                    .await;
            });
            addr
        }

        /// Mock agent whose `ping` answers with `hostname`, for liveness probes.
        pub(crate) async fn spawn_mock_agent_answering_ping(
            hostname: &str,
        ) -> std::net::SocketAddr {
            let incoming = TcpIncoming::bind("127.0.0.1:0".parse().unwrap()).unwrap();
            let addr = incoming.local_addr().unwrap();
            let agent = MockAgent {
                cancel_calls: Arc::new(AtomicU32::new(0)),
                reject_launch_as: None,
                launch_delay: Duration::ZERO,
                register_delay: Duration::ZERO,
                reject_with_status: None,
                release_pmix_calls: Arc::new(AtomicU32::new(0)),
                fanout_calls: None,
                launch_requests: None,
                reject_start: false,
                start_calls: Default::default(),
                cancel_delay: Duration::ZERO,
                cancelled_attempts: Default::default(),
                cancel_requests: Default::default(),
                signal_requests: Default::default(),
                suspend_calls: Default::default(),
                ping_hostname: hostname.to_string(),
                captured_node_memory_ceiling_mb: None,
            };
            tokio::spawn(async move {
                let _ = Server::builder()
                    .add_service(
                        spur_proto::proto::slurm_agent_server::SlurmAgentServer::new(agent),
                    )
                    .serve_with_incoming(incoming)
                    .await;
            });
            addr
        }

        /// Mock agent that confirms its launch but refuses the release that
        /// follows, leaving the controller with a job already committed Running.
        async fn spawn_mock_agent_rejecting_start() -> (std::net::SocketAddr, Arc<AtomicU32>) {
            let incoming = TcpIncoming::bind("127.0.0.1:0".parse().unwrap()).unwrap();
            let addr = incoming.local_addr().unwrap();
            let cancel_calls = Arc::new(AtomicU32::new(0));
            let agent = MockAgent {
                cancel_calls: cancel_calls.clone(),
                reject_launch_as: None,
                launch_delay: Duration::ZERO,
                register_delay: Duration::ZERO,
                reject_with_status: None,
                release_pmix_calls: Arc::new(AtomicU32::new(0)),
                fanout_calls: None,
                launch_requests: None,
                reject_start: true,
                start_calls: Default::default(),
                cancel_delay: Duration::ZERO,
                cancelled_attempts: Default::default(),
                cancel_requests: Default::default(),
                signal_requests: Default::default(),
                suspend_calls: Default::default(),
                ping_hostname: String::new(),
                captured_node_memory_ceiling_mb: None,
            };
            tokio::spawn(async move {
                let _ = Server::builder()
                    .add_service(
                        spur_proto::proto::slurm_agent_server::SlurmAgentServer::new(agent),
                    )
                    .serve_with_incoming(incoming)
                    .await;
            });
            (addr, cancel_calls)
        }

        /// Mock agent that records the run attempt of each cancel and counts suspend/resume calls.
        async fn spawn_mock_agent_recording() -> (
            std::net::SocketAddr,
            Arc<std::sync::Mutex<Vec<u32>>>,
            Arc<AtomicU32>,
        ) {
            let incoming = TcpIncoming::bind("127.0.0.1:0".parse().unwrap()).unwrap();
            let addr = incoming.local_addr().unwrap();
            let cancelled_attempts = Arc::new(std::sync::Mutex::new(Vec::new()));
            let suspend_calls = Arc::new(AtomicU32::new(0));
            let agent = MockAgent {
                cancel_calls: Arc::new(AtomicU32::new(0)),
                reject_launch_as: None,
                launch_delay: Duration::ZERO,
                register_delay: Duration::ZERO,
                reject_with_status: None,
                release_pmix_calls: Arc::new(AtomicU32::new(0)),
                fanout_calls: None,
                launch_requests: None,
                reject_start: false,
                start_calls: Default::default(),
                cancel_delay: Duration::ZERO,
                cancelled_attempts: cancelled_attempts.clone(),
                cancel_requests: Default::default(),
                signal_requests: Default::default(),
                suspend_calls: suspend_calls.clone(),
                ping_hostname: String::new(),
                captured_node_memory_ceiling_mb: None,
            };
            tokio::spawn(async move {
                let _ = Server::builder()
                    .add_service(
                        spur_proto::proto::slurm_agent_server::SlurmAgentServer::new(agent),
                    )
                    .serve_with_incoming(incoming)
                    .await;
            });
            (addr, cancelled_attempts, suspend_calls)
        }

        /// Mock agent that keeps every `CancelJob` and `SignalJob` request it receives.
        async fn spawn_mock_agent_recording_requests() -> (
            std::net::SocketAddr,
            Arc<std::sync::Mutex<Vec<spur_proto::proto::AgentCancelJobRequest>>>,
            Arc<std::sync::Mutex<Vec<spur_proto::proto::AgentSignalJobRequest>>>,
        ) {
            let incoming = TcpIncoming::bind("127.0.0.1:0".parse().unwrap()).unwrap();
            let addr = incoming.local_addr().unwrap();
            let cancel_requests = Arc::new(std::sync::Mutex::new(Vec::new()));
            let signal_requests = Arc::new(std::sync::Mutex::new(Vec::new()));
            let agent = MockAgent {
                cancel_calls: Arc::new(AtomicU32::new(0)),
                reject_launch_as: None,
                launch_delay: Duration::ZERO,
                register_delay: Duration::ZERO,
                reject_with_status: None,
                release_pmix_calls: Arc::new(AtomicU32::new(0)),
                fanout_calls: None,
                launch_requests: None,
                reject_start: false,
                start_calls: Default::default(),
                cancel_delay: Duration::ZERO,
                cancelled_attempts: Default::default(),
                cancel_requests: cancel_requests.clone(),
                signal_requests: signal_requests.clone(),
                suspend_calls: Default::default(),
                ping_hostname: String::new(),
                captured_node_memory_ceiling_mb: None,
            };
            tokio::spawn(async move {
                let _ = Server::builder()
                    .add_service(
                        spur_proto::proto::slurm_agent_server::SlurmAgentServer::new(agent),
                    )
                    .serve_with_incoming(incoming)
                    .await;
            });
            (addr, cancel_requests, signal_requests)
        }

        /// Mock agent whose launch_job always rejects with ResourceExhausted,
        /// standing in for a node whose local allocation table already holds the GPUs.
        async fn spawn_mock_agent_rejecting_resources() -> std::net::SocketAddr {
            spawn_mock_agent_rejecting_with_status(tonic::Status::resource_exhausted(
                "controller-allocated GPUs unavailable on this node",
            ))
            .await
        }

        /// Reserve a localhost port with nothing listening on it, so a
        /// connection attempt to it deterministically fails fast (connection
        /// refused) instead of hanging.
        async fn unreachable_addr() -> std::net::SocketAddr {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            drop(listener);
            addr
        }

        fn test_config() -> SlurmConfig {
            SlurmConfig {
                cluster_name: "test".into(),
                controller: spur_core::config::ControllerConfig {
                    first_job_id: 1,
                    ..Default::default()
                },
                accounting: Default::default(),
                scheduler: Default::default(),
                auth: Default::default(),
                partitions: vec![spur_core::config::PartitionConfig {
                    name: "default".into(),
                    default: true,
                    state: "UP".into(),
                    nodes: "ALL".into(),
                    selector: Default::default(),
                    max_time: None,
                    default_time: None,
                    max_nodes: None,
                    min_nodes: 1,
                    allow_accounts: Vec::new(),
                    allow_groups: Vec::new(),
                    deny_accounts: Vec::new(),
                    qos: None,
                    allow_qos: Vec::new(),
                    deny_qos: Vec::new(),
                    priority_tier: 1,
                    preempt_mode: String::new(),
                    preempt_exempt_time: None,
                    grace_time: None,
                    max_tres_per_node: Default::default(),
                    max_cpus_per_node: None,
                    max_mem_per_node: None,
                    max_mem_per_cpu: None,
                    def_mem_per_node: None,
                    def_mem_per_cpu: None,
                    def_mem_per_gpu: None,
                    def_cpu_per_gpu: None,
                }],
                nodes: Vec::new(),
                network: Default::default(),
                logging: Default::default(),
                kubernetes: Default::default(),
                cluster: Default::default(),
                notifications: Default::default(),
                power: Default::default(),
                federation: Default::default(),
                topology: None,
                isolation: Default::default(),
                licenses: HashMap::new(),
                burst_buffer: Default::default(),
                update: Default::default(),
                metrics: Default::default(),
                rest_api: Default::default(),
                hooks: Default::default(),
                devices: Default::default(),
                admission: Default::default(),
                rlimits: Default::default(),
                cgroup: Default::default(),
                mpi: Default::default(),
                health: Default::default(),
                spurd: Default::default(),
                salloc: Default::default(),
            }
        }

        async fn test_cluster(dir: &TempDir) -> Arc<ClusterManager> {
            test_cluster_with_config(dir, test_config()).await
        }

        async fn test_cluster_with_config(
            dir: &TempDir,
            config: SlurmConfig,
        ) -> Arc<ClusterManager> {
            test_cluster_with_raft(dir, config).await.0
        }

        async fn test_cluster_with_raft(
            dir: &TempDir,
            config: SlurmConfig,
        ) -> (Arc<ClusterManager>, crate::raft::SpurRaft) {
            let cm = Arc::new(ClusterManager::new(config, dir.path()).unwrap());
            let handle = crate::raft::start_raft(1, &["[::1]:0".into()], dir.path(), cm.clone())
                .await
                .unwrap();
            handle
                .raft
                .wait(Some(std::time::Duration::from_secs(5)))
                .metrics(|m| m.current_leader == Some(1), "leader elected")
                .await
                .expect("single-node raft did not self-elect within 5s");
            cm.set_raft(handle.raft.clone());
            (cm, handle.raft)
        }

        /// Spin until an async mutation (Raft-committed state, or a
        /// fire-and-forget cancel RPC) is visible. Bounded retry, not an
        /// open-ended wait: fails loudly if the condition never holds.
        fn wait_for<F: Fn() -> bool>(label: &str, f: F) {
            for _ in 0..200 {
                if f() {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            panic!("timed out waiting for: {label}");
        }

        fn register_node_at(cm: &ClusterManager, name: &str, addr: std::net::SocketAddr) {
            register_node_with_capabilities(cm, name, addr, Vec::new());
        }

        fn register_node_with_capabilities(
            cm: &ClusterManager,
            name: &str,
            addr: std::net::SocketAddr,
            capabilities: Vec<String>,
        ) {
            register_node_from(cm, name, addr, NodeSource::NativeHost, capabilities);
        }

        fn register_node_from(
            cm: &ClusterManager,
            name: &str,
            addr: std::net::SocketAddr,
            source: NodeSource,
            capabilities: Vec<String>,
        ) {
            cm.register_node(
                name.into(),
                name.into(),
                ResourceSet {
                    cpus: 4,
                    memory_mb: 8000,
                    ..Default::default()
                },
                addr.ip().to_string(),
                addr.port(),
                String::new(),
                String::new(),
                source,
                HashMap::new(),
                capabilities,
                true,
            )
            .unwrap();
            let n = name.to_string();
            wait_for(&format!("node '{n}' registered"), || {
                cm.get_node(&n).is_some()
            });
        }

        fn register_node_without_comm_addr(cm: &ClusterManager, name: &str) {
            use crate::raft::StateMachineApply;
            use spur_core::wal::WalOperation;

            cm.apply_operation(&WalOperation::NodeRegister {
                name: name.into(),
                hostname: name.into(),
                resources: ResourceSet {
                    cpus: 4,
                    memory_mb: 8000,
                    ..Default::default()
                },
                address: String::new(),
                port: 6818,
                wg_pubkey: String::new(),
                version: String::new(),
                labels: HashMap::new(),
                source: NodeSource::NativeHost,
                capabilities: Vec::new(),
                agent_instance: String::new(),
            });
            let n = name.to_string();
            wait_for(
                &format!("node '{n}' registered without comm address"),
                || {
                    cm.get_node(&n)
                        .is_some_and(|node| node.comm_addr().is_none())
                },
            );
        }

        fn submit_and_wait(cm: &ClusterManager, spec: JobSpec) -> spur_core::job::JobId {
            let id = cm.submit_job(spec).unwrap().job_id;
            wait_for(&format!("job {id} applied"), || cm.get_job(id).is_some());
            id
        }

        fn settle(
            cm: &ClusterManager,
            job_id: spur_core::job::JobId,
            expected: spur_core::job::JobState,
        ) {
            wait_for(&format!("job {job_id} -> {expected:?}"), || {
                cm.get_job(job_id).is_some_and(|j| j.state == expected)
            });
        }

        #[test]
        fn a_late_follow_up_is_owed_only_if_its_entry_applied() {
            use crate::raft::ClientResponse;

            let with = |set: fn(&mut ClientResponse)| {
                let mut resp = ClientResponse::default();
                set(&mut resp);
                resp
            };
            let cancel = VictimFollowUp::Cancel {
                job_id: 1,
                run_attempt: 2,
                nodes: vec!["n1".into()],
            };
            let suspend =
                VictimFollowUp::Suspend(Box::new(spur_core::job::Job::new(1, JobSpec::default())));
            let warn = VictimFollowUp::Warn {
                job_id: 1,
                run_attempt: 2,
                nodes: vec!["n1".into()],
            };
            let skipped = ClientResponse::default();

            assert!(cancel.owed(&with(|r| r.preempt_applied = true)));
            assert!(!cancel.owed(&skipped));
            assert!(!cancel.owed(&with(|r| r.suspend_applied = true)));
            assert!(suspend.owed(&with(|r| r.suspend_applied = true)));
            assert!(!suspend.owed(&skipped));
            assert!(warn.owed(&with(|r| r.preempt_signal_applied = true)));
            assert!(!warn.owed(&skipped));
        }

        fn preempt_for_assignment(cm: &Arc<ClusterManager>, owner: spur_core::job::JobId) {
            let victim = submit_and_wait(cm, batch_spec("usage-victim", 1));
            let allocation = ResourceAllocations::with_scalar(1, 0);
            let attempt = cm
                .start_job(
                    victim,
                    vec!["n1".into()],
                    allocation.clone(),
                    [("n1".into(), allocation)].into_iter().collect(),
                )
                .expect("victim start");
            cm.preempt_job_for_observation(
                victim,
                attempt,
                spur_core::partition::PreemptMode::Requeue,
                owner,
                None,
                None,
            )
            .expect("preemption");
            assert_eq!(cm.preemption_usage().open, 1);
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn preemption_usage_confirms_success_through_process_assignment() {
            let dir = TempDir::new().expect("temporary state");
            let cm = test_cluster(&dir).await;
            let (addr, _) = spawn_mock_agent().await;
            register_node_at(&cm, "n1", addr);
            let owner = submit_and_wait(&cm, batch_spec("usage-owner", 1));
            preempt_for_assignment(&cm, owner);
            assert!(
                process_assignment(
                    cm.clone(),
                    assignment(owner, &["n1"]),
                    false,
                    &OwnerGroups::none()
                )
                .await
            );
            assert_eq!(cm.preemption_usage().used, 1);
            assert_eq!(cm.preemption_usage().open, 0);
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_preemption_that_applies_late_still_cancels_the_victim() {
            use spur_core::job::JobState;
            use spur_core::partition::PreemptMode;

            let dir = TempDir::new().unwrap();
            let (cm, gate) = crate::cluster::gated::cluster(&dir, test_config()).await;
            let (addr, cancel_calls) = spawn_mock_agent().await;
            register_node_at(&cm, "n1", addr);
            let spec = JobSpec {
                name: "victim".into(),
                user: "testuser".into(),
                work_dir: "/tmp".into(),
                ..Default::default()
            };
            let job_id = submit_and_wait(&cm, spec);
            let alloc = ResourceAllocations::with_scalar(1, 0);
            let per_node = HashMap::from([("n1".to_string(), alloc.clone())]);
            cm.start_job(job_id, vec!["n1".into()], alloc, per_node)
                .unwrap();
            settle(&cm, job_id, JobState::Running);
            let victim = cm.get_job(job_id).unwrap();

            let closed = gate.close();
            let err = cm
                .preempt_job_with_provenance(
                    job_id,
                    victim.run_attempt,
                    PreemptMode::Requeue,
                    Some(99),
                    None,
                )
                .expect_err("the requeue cannot apply while the gate is closed");
            follow_late_preemption(
                &cm,
                &err,
                VictimFollowUp::Cancel {
                    job_id,
                    run_attempt: victim.run_attempt,
                    nodes: victim.allocated_nodes.clone(),
                },
            );
            assert_eq!(cancel_calls.load(Ordering::SeqCst), 0);

            drop(closed);
            wait_for("victim cancelled once the requeue applies", || {
                cancel_calls.load(Ordering::SeqCst) == 1
            });
            settle(&cm, job_id, JobState::Pending);
        }

        fn run_on(cm: &ClusterManager, name: &str, node: &str) -> spur_core::job::Job {
            let spec = JobSpec {
                name: name.into(),
                user: "testuser".into(),
                work_dir: "/tmp".into(),
                ..Default::default()
            };
            let job_id = submit_and_wait(cm, spec);
            start_on(cm, job_id, node);
            cm.get_job(job_id).unwrap()
        }

        fn start_on(cm: &ClusterManager, job_id: spur_core::job::JobId, node: &str) {
            let alloc = ResourceAllocations::with_scalar(1, 0);
            let per_node = HashMap::from([(node.to_string(), alloc.clone())]);
            cm.start_job(job_id, vec![node.into()], alloc, per_node)
                .unwrap();
            settle(cm, job_id, spur_core::job::JobState::Running);
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_requeue_that_applies_late_still_cancels_the_old_run() {
            let dir = TempDir::new().unwrap();
            let (cm, gate) = crate::cluster::gated::cluster(&dir, test_config()).await;
            let (addr, cancelled, _) = spawn_mock_agent_recording().await;
            register_node_at(&cm, "n1", addr);
            let job = run_on(&cm, "requeued", "n1");

            let closed = gate.close();
            let err = cm
                .requeue_job_by_user(job.job_id, "", true, false)
                .expect_err("the requeue cannot apply while the gate is closed");
            let late = err
                .downcast_ref::<crate::cluster::LateRequeue>()
                .expect("a timed-out requeue hands off its write");
            follow_late_requeue(&cm, late);
            assert!(cancelled.lock().unwrap().is_empty());

            drop(closed);
            wait_for("old run cancelled once the requeue applies", || {
                *cancelled.lock().unwrap() == [job.run_attempt]
            });
            settle(&cm, job.job_id, spur_core::job::JobState::Pending);
        }

        /// A heartbeat reclaim names the run the node reported, so the agent can ignore the
        /// cancel if a newer run has replaced that one.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_heartbeat_reclaim_cancels_the_run_the_node_reported() {
            let dir = TempDir::new().unwrap();
            let cm = test_cluster(&dir).await;
            let (addr, cancelled, _) = spawn_mock_agent_recording().await;
            register_node_at(&cm, "n1", addr);
            let job = run_on(&cm, "requeued", "n1");
            assert_ne!(job.run_attempt, 0);
            cm.requeue_job_by_user(job.job_id, "", true, true).unwrap();
            settle(&cm, job.job_id, spur_core::job::JobState::Pending);
            let report = spur_proto::proto::RunningJobStatus {
                job_id: job.job_id,
                run_attempt: job.run_attempt,
                ..Default::default()
            };

            crate::server::cancel_stale_runs(cm.clone(), "n1".into(), vec![report]).await;

            assert_eq!(*cancelled.lock().unwrap(), [job.run_attempt]);
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_graceful_cancel_carries_the_configured_kill_wait() {
            let dir = TempDir::new().unwrap();
            let cm = crate::cluster::gated::cluster(&dir, test_config()).await.0;
            let (addr, requests, _) = spawn_mock_agent_recording_requests().await;
            register_node_at(&cm, "n1", addr);
            let job = run_on(&cm, "graceful", "n1");

            cancel_job_on_nodes(&cm, job.job_id, job.run_attempt, &["n1".to_string()], 0).await;
            cancel_job_on_nodes(&cm, job.job_id, job.run_attempt, &["n1".to_string()], 9).await;

            let seen: Vec<(i32, u32)> = requests
                .lock()
                .unwrap()
                .iter()
                .map(|r| (r.signal, r.kill_wait_secs))
                .collect();
            assert_eq!(
                seen,
                [(0, 5), (9, 0)],
                "only the graceful cancel carries the kill wait"
            );
        }

        fn distinct_wait_config() -> SlurmConfig {
            let mut config = test_config();
            config.scheduler.kill_wait_secs = 5;
            config.scheduler.timeout_kill_wait_secs = 30;
            config
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn scancel_carries_the_kill_wait() {
            let dir = TempDir::new().unwrap();
            let cm = crate::cluster::gated::cluster(&dir, distinct_wait_config())
                .await
                .0;
            let (addr, requests, _) = spawn_mock_agent_recording_requests().await;
            register_node_at(&cm, "n1", addr);
            let job = run_on(&cm, "cancelled", "n1");
            cm.cancel_job(job.job_id, "testuser").unwrap();
            let cancelled = cm.get_job(job.job_id).unwrap();

            send_cancel_to_agents(&cm, &cancelled, 0).await;
            wait_for("graceful cancel delivered", || {
                !requests.lock().unwrap().is_empty()
            });

            assert!(cancelled.time_limit_signaled_at.is_none());
            let seen: Vec<(i32, u32)> = requests
                .lock()
                .unwrap()
                .iter()
                .map(|r| (r.signal, r.kill_wait_secs))
                .collect();
            assert_eq!(seen, [(0, 5)]);
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn time_limit_cancel_carries_the_timeout_wait() {
            let dir = TempDir::new().unwrap();
            let cm = crate::cluster::gated::cluster(&dir, distinct_wait_config())
                .await
                .0;
            let (addr, requests, _) = spawn_mock_agent_recording_requests().await;
            register_node_at(&cm, "n1", addr);
            let job = run_with_time_limit(&cm, "n1");
            let start = job.start_time.expect("a running job has a start time");

            expire_job_if_overdue(&cm, &job, start + chrono::Duration::minutes(2)).await;
            wait_for("graceful cancel delivered", || {
                !requests.lock().unwrap().is_empty()
            });

            let seen: Vec<(i32, u32)> = requests
                .lock()
                .unwrap()
                .iter()
                .map(|r| (r.signal, r.kill_wait_secs))
                .collect();
            assert_eq!(seen, [(0, 30)]);
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_recancel_by_job_id_follows_the_jobs_current_record() {
            let dir = TempDir::new().unwrap();
            let cm = crate::cluster::gated::cluster(&dir, distinct_wait_config())
                .await
                .0;
            let (addr, requests, _) = spawn_mock_agent_recording_requests().await;
            register_node_at(&cm, "n1", addr);
            let job = run_with_time_limit(&cm, "n1");
            let start = job.start_time.expect("a running job has a start time");
            expire_job_if_overdue(&cm, &job, start + chrono::Duration::minutes(2)).await;
            wait_for("first cancel delivered", || {
                requests.lock().unwrap().len() == 1
            });

            let nodes = ["n1".to_string()];
            cancel_job_on_nodes(&cm, job.job_id, 0, &nodes, 0).await;
            cancel_job_on_nodes(&cm, job.job_id + 1000, 0, &nodes, 0).await;

            let seen: Vec<u32> = requests
                .lock()
                .unwrap()
                .iter()
                .map(|r| r.kill_wait_secs)
                .collect();
            assert_eq!(
                seen,
                [30, 30, 5],
                "a timed-out run keeps the timeout wait on a resend; an unknown job gets the kill wait"
            );
        }

        fn run_with_time_limit(cm: &ClusterManager, node: &str) -> spur_core::job::Job {
            let spec = JobSpec {
                name: "limited".into(),
                user: "testuser".into(),
                work_dir: "/tmp".into(),
                time_limit: Some(chrono::Duration::minutes(1)),
                ..Default::default()
            };
            let job_id = submit_and_wait(cm, spec);
            start_on(cm, job_id, node);
            cm.get_job(job_id).unwrap()
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn an_expired_time_limit_sends_one_graceful_cancel_and_no_sigkill() {
            use spur_core::job::JobState;
            let dir = TempDir::new().unwrap();
            let cm = crate::cluster::gated::cluster(&dir, test_config()).await.0;
            let (addr, requests, _) = spawn_mock_agent_recording_requests().await;
            register_node_at(&cm, "n1", addr);
            let job = run_with_time_limit(&cm, "n1");
            let start = job.start_time.expect("a running job has a start time");

            expire_job_if_overdue(&cm, &job, start + chrono::Duration::seconds(30)).await;
            assert_eq!(cm.get_job(job.job_id).unwrap().state, JobState::Running);

            let overdue = start + chrono::Duration::minutes(2);
            expire_job_if_overdue(&cm, &job, overdue).await;
            wait_for("graceful cancel delivered", || {
                !requests.lock().unwrap().is_empty()
            });

            assert_eq!(cm.get_job(job.job_id).unwrap().state, JobState::Completing);
            let seen: Vec<(i32, u32)> = requests
                .lock()
                .unwrap()
                .iter()
                .map(|r| (r.signal, r.kill_wait_secs))
                .collect();
            assert_eq!(seen, [(0, 30)]);
        }

        const SIGNAL_JOB_CAPABILITY: &str = spur_core::node::CAP_SIGNAL_JOB;

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn inactive_limit_cancel_carries_the_timeout_wait() {
            use spur_core::job::JobState;
            let dir = TempDir::new().unwrap();
            let cm = crate::cluster::gated::cluster(&dir, distinct_wait_config())
                .await
                .0;
            let (addr, cancels, signals) = spawn_mock_agent_recording_requests().await;
            register_node_with_capabilities(&cm, "n1", addr, vec![SIGNAL_JOB_CAPABILITY.into()]);
            let job = run_on(&cm, "idle", "n1");

            reap_inactive_job(&cm, &job, 300, Utc::now()).await;
            wait_for("graceful cancel delivered", || {
                !cancels.lock().unwrap().is_empty()
            });

            let expired = cm.get_job(job.job_id).unwrap();
            assert_eq!(expired.state, JobState::Completing);
            assert!(expired.time_limit_signaled_at.is_some());
            let seen: Vec<(i32, u32)> = cancels
                .lock()
                .unwrap()
                .iter()
                .map(|r| (r.signal, r.kill_wait_secs))
                .collect();
            assert_eq!(seen, [(0, 30)]);
            assert!(signals.lock().unwrap().is_empty());
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn inactive_limit_reconnect_after_expiry_does_not_save_the_job() {
            use spur_core::job::JobState;
            let dir = TempDir::new().unwrap();
            let cm = crate::cluster::gated::cluster(&dir, test_config()).await.0;
            let (addr, cancels, _) = spawn_mock_agent_recording_requests().await;
            register_node_at(&cm, "n1", addr);
            let job = run_on(&cm, "idle", "n1");
            let now = Utc::now();

            reap_inactive_job(&cm, &job, 300, now).await;
            wait_for("graceful cancel delivered", || {
                !cancels.lock().unwrap().is_empty()
            });
            cm.record_job_keepalive(job.job_id);

            let running = cm.get_jobs(&JobFilter {
                states: &[JobState::Running],
                ..Default::default()
            });
            assert!(
                running.iter().all(|j| j.job_id != job.job_id),
                "the reaper only considers Running jobs"
            );
            assert_eq!(cm.get_job(job.job_id).unwrap().state, JobState::Completing);

            cm.node_complete(job.job_id, "n1", 0, 0, 0).unwrap();
            settle(&cm, job.job_id, JobState::Timeout);
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn inactive_limit_no_nodes_finalizes_timeout() {
            use crate::raft::StateMachineApply;
            use spur_core::job::JobState;
            let dir = TempDir::new().unwrap();
            let cm = crate::cluster::gated::cluster(&dir, test_config()).await.0;
            let spec = JobSpec {
                name: "idle-no-nodes".into(),
                user: "testuser".into(),
                work_dir: "/tmp".into(),
                interactive: true,
                client_keepalive: true,
                ..Default::default()
            };
            let job_id = submit_and_wait(&cm, spec);
            cm.apply_operation(&spur_core::wal::WalOperation::job_state_change(
                job_id,
                JobState::Pending,
                JobState::Running,
            ));
            let job = cm.get_job(job_id).unwrap();

            reap_inactive_job(&cm, &job, 300, Utc::now()).await;

            settle(&cm, job_id, JobState::Timeout);
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn signals_reach_each_node_in_order_and_skip_agents_without_signal_job() {
            use spur_proto::proto::SignalTarget;
            let dir = TempDir::new().unwrap();
            let cm = crate::cluster::gated::cluster(&dir, test_config()).await.0;
            let (new_addr, new_cancels, new_signals) = spawn_mock_agent_recording_requests().await;
            let (old_addr, old_cancels, old_signals) = spawn_mock_agent_recording_requests().await;
            register_node_with_capabilities(
                &cm,
                "new",
                new_addr,
                vec![SIGNAL_JOB_CAPABILITY.into()],
            );
            register_node_at(&cm, "old", old_addr);
            let nodes = ["new".to_string(), "old".to_string()];

            send_signal_to_nodes(&cm, 7, 3, &nodes, &[18, 15], SignalTarget::Steps).await;
            wait_for("both signals reach the capable node", || {
                new_signals.lock().unwrap().len() == 2
            });
            let seen: Vec<(i32, i32, u32)> = new_signals
                .lock()
                .unwrap()
                .iter()
                .map(|r| (r.signal, r.target, r.run_attempt))
                .collect();
            let steps = SignalTarget::Steps as i32;
            assert_eq!(seen, [(18, steps, 3), (15, steps, 3)]);
            assert!(old_signals.lock().unwrap().is_empty());
            assert!(
                old_cancels.lock().unwrap().is_empty(),
                "skipped, not cancelled"
            );
            assert!(new_cancels.lock().unwrap().is_empty());

            send_signal_to_nodes(&cm, 7, 3, &nodes, &[18, 15], SignalTarget::Full).await;
            wait_for("both signals reach the capable node again", || {
                new_signals.lock().unwrap().len() == 4
            });
            assert!(
                old_cancels.lock().unwrap().is_empty(),
                "an agent without SignalJob is skipped for every target"
            );
            assert!(old_signals.lock().unwrap().is_empty());
        }

        #[test]
        fn a_not_found_signal_reply_is_reported_apart_from_a_delivery_and_a_failure() {
            assert_eq!(signal_outcome(Ok(())), SignalOutcome::Delivered);
            assert_eq!(
                signal_outcome::<()>(Err(tonic::Status::not_found("no such job"))),
                SignalOutcome::NoSuchJob
            );
            assert!(matches!(
                signal_outcome::<()>(Err(tonic::Status::unavailable("down"))),
                SignalOutcome::Failed(_)
            ));
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_time_limited_run_holding_no_nodes_is_finalized_by_the_watchdog() {
            use crate::raft::StateMachineApply;
            use spur_core::job::JobState;
            let dir = TempDir::new().unwrap();
            let cm = crate::cluster::gated::cluster(&dir, test_config()).await.0;
            let spec = JobSpec {
                name: "limited-no-nodes".into(),
                user: "testuser".into(),
                work_dir: "/tmp".into(),
                time_limit: Some(chrono::Duration::minutes(1)),
                ..Default::default()
            };
            let job_id = submit_and_wait(&cm, spec);
            cm.apply_operation(&spur_core::wal::WalOperation::job_state_change(
                job_id,
                JobState::Pending,
                JobState::Running,
            ));
            let job = cm.get_job(job_id).unwrap();
            let start = job.start_time.expect("a running job has a start time");

            expire_job_if_overdue(&cm, &job, start + chrono::Duration::minutes(2)).await;

            settle(&cm, job_id, JobState::Timeout);
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_late_requeue_cancels_the_old_run_even_after_the_job_runs_again() {
            let dir = TempDir::new().unwrap();
            let (cm, gate) = crate::cluster::gated::cluster(&dir, test_config()).await;
            let (addr, cancelled, _) = spawn_mock_agent_recording().await;
            register_node_at(&cm, "n1", addr);
            let job = run_on(&cm, "requeued", "n1");

            let closed = gate.close();
            let err = cm
                .requeue_job_by_user(job.job_id, "", true, false)
                .expect_err("the requeue cannot apply while the gate is closed");
            let (tx, rx) = tokio::sync::oneshot::channel();
            err.downcast_ref::<crate::cluster::LateRequeue>()
                .expect("a timed-out requeue hands off its write")
                .write
                .on_late_apply(move |resp| async move {
                    let _ = tx.send(resp);
                });
            drop(closed);
            let resp = rx.await.expect("the requeue applies once the gate opens");

            start_on(&cm, job.job_id, "n1");
            assert_ne!(cm.get_job(job.job_id).unwrap().run_attempt, job.run_attempt);
            finish_late_requeue(&cm, &job, &resp).await;
            wait_for("only the old run is cancelled", || {
                *cancelled.lock().unwrap() == [job.run_attempt]
            });
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_suspend_that_applies_late_still_signals_the_agent() {
            use spur_core::job::JobState;

            let dir = TempDir::new().unwrap();
            let (cm, gate) = crate::cluster::gated::cluster(&dir, test_config()).await;
            let (addr, _, suspend_calls) = spawn_mock_agent_recording().await;
            register_node_at(&cm, "n1", addr);
            let job = run_on(&cm, "suspended", "n1");

            let closed = gate.close();
            let err = cm
                .suspend_job_for(job.job_id, "", true)
                .expect_err("the suspend cannot apply while the gate is closed");
            follow_late_suspend(&cm, &err, job.job_id, JobState::Suspended);
            assert_eq!(suspend_calls.load(Ordering::SeqCst), 0);

            drop(closed);
            wait_for("agent told to suspend once the write applies", || {
                suspend_calls.load(Ordering::SeqCst) == 1
            });
            settle(&cm, job.job_id, JobState::Suspended);
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_suspend_preemption_the_apply_refuses_leaves_the_victim_running() {
            use spur_core::job::{JobState, PreemptPending};
            use spur_core::partition::PreemptMode;

            let dir = TempDir::new().unwrap();
            let cm = test_cluster(&dir).await;
            let (addr, _, suspend_calls) = spawn_mock_agent_recording().await;
            register_node_at(&cm, "n1", addr);
            let victim = run_on(&cm, "victim", "n1");
            let signaled_at = Utc::now();
            let pending = PreemptPending {
                preemption_claim: None,
                signaled_at,
                deadline: signaled_at + chrono::Duration::seconds(90),
                preempted_by: 99,
                preempt_qos: None,
                mode: PreemptMode::Requeue,
                run_attempt: victim.run_attempt,
                requeue_hold_secs: 0,
            };
            assert!(cm.signal_preemption(pending, victim.job_id).unwrap());

            let err = preempt_victim_now(&cm, &victim, PreemptMode::Suspend, 7, None, None)
                .await
                .expect_err("a victim in its grace is not suspended");

            assert!(err.to_string().contains("preemption grace period"), "{err}");
            let after = cm.get_job(victim.job_id).unwrap();
            assert_eq!(after.state, JobState::Running);
            assert!(after.preempt_grace().is_some());
            assert_eq!(suspend_calls.load(Ordering::SeqCst), 0);
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn reclaim_reports_evicted_jobs_and_leaves_unplaceable_requests_alone() {
            use spur_core::accounting::Qos;
            use spur_core::job::JobState;

            let dir = TempDir::new().unwrap();
            let cm = test_cluster(&dir).await;
            let (addr, cancel_calls) = spawn_mock_agent().await;
            register_node_at(&cm, "n1", addr);
            cm.qos_cache().insert(Qos {
                name: "burst".into(),
                idle_fill_preemptable: true,
                ..Default::default()
            });
            let victim = submit_and_wait(
                &cm,
                JobSpec {
                    user: "testuser".into(),
                    qos: Some("burst".into()),
                    cpus_per_task: 4,
                    ..Default::default()
                },
            );
            let allocation = ResourceAllocations::with_scalar(4, 0);
            cm.start_job(
                victim,
                vec!["n1".into()],
                allocation.clone(),
                HashMap::from([("n1".into(), allocation)]),
            )
            .unwrap();
            settle(&cm, victim, JobState::Running);
            let reclaimer_id = submit_and_wait(
                &cm,
                JobSpec {
                    user: "testuser".into(),
                    cpus_per_task: 4,
                    ..Default::default()
                },
            );
            let mut reclaimer = cm.get_job(reclaimer_id).unwrap();
            let nodes = cm.get_nodes();
            let state = ClusterState {
                nodes: &nodes,
                partitions: &[],
                reservations: &[],
                topologies: &spur_core::topology::TopologySet::default(),
                fabric: None,
                busy_until: &HashMap::new(),
                preemption_handoffs: &HashMap::new(),
                partition_node_usage: &Default::default(),
                script_placement_default: Default::default(),
            };
            let mut sched = cm.config().scheduler.clone();
            sched.idle_fill_exempt_secs = 0;

            reclaimer.spec.cpus_per_task = 5;
            assert!(reclaim_for_unplaced(
                &cm,
                &[&reclaimer],
                &HashSet::new(),
                &state,
                &sched,
                &[],
                &mut SearchBudget::default(),
                |_| true,
            )
            .await
            .is_none());
            assert_eq!(cm.get_job(victim).unwrap().state, JobState::Running);
            assert_eq!(cancel_calls.load(Ordering::SeqCst), 0);

            reclaimer.spec.cpus_per_task = 4;
            let reclaim = reclaim_for_unplaced(
                &cm,
                &[&reclaimer],
                &HashSet::new(),
                &state,
                &sched,
                &[],
                &mut SearchBudget::default(),
                |_| true,
            )
            .await
            .expect("the claim can run after the burst job is requeued");
            assert_eq!(reclaim.reclaimer, reclaimer_id);
            assert_eq!(reclaim.freed_nodes, vec!["n1"]);
            assert_eq!(reclaim.victims, vec![victim]);
            assert!(cancel_calls.load(Ordering::SeqCst) >= 1);
            settle(&cm, victim, JobState::Pending);
            let requeued = cm.get_job(victim).unwrap();
            assert_eq!(requeued.preempt_requeue_count, 1);
            assert!(requeued.allocated_nodes.is_empty());

            assert!(reclaim_for_unplaced(
                &cm,
                &[&reclaimer],
                &HashSet::new(),
                &state,
                &sched,
                &[],
                &mut SearchBudget::default(),
                |_| true,
            )
            .await
            .is_none());
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_second_burst_job_does_not_take_the_capacity_reclaimed_for_a_claim() {
            use spur_core::accounting::Qos;
            use spur_core::job::JobState;

            let dir = TempDir::new().unwrap();
            let cm = test_cluster(&dir).await;
            let (addr, _) = spawn_mock_agent().await;
            register_node_at(&cm, "n1", addr);
            cm.qos_cache().insert(Qos {
                name: "burst".into(),
                idle_fill_preemptable: true,
                ..Default::default()
            });
            let spec = |qos: Option<&str>| JobSpec {
                user: "testuser".into(),
                qos: qos.map(String::from),
                cpus_per_task: 4,
                time_limit: Some(chrono::Duration::minutes(10)),
                ..Default::default()
            };
            let running = submit_and_wait(&cm, spec(Some("burst")));
            let allocation = ResourceAllocations::with_scalar(4, 0);
            cm.start_job(
                running,
                vec!["n1".into()],
                allocation.clone(),
                HashMap::from([("n1".into(), allocation)]),
            )
            .unwrap();
            settle(&cm, running, JobState::Running);
            let queued_burst = submit_and_wait(&cm, spec(Some("burst")));
            let claim = submit_and_wait(&cm, spec(None));

            let nodes = cm.get_nodes();
            let state = ClusterState {
                nodes: &nodes,
                partitions: &[],
                reservations: &[],
                topologies: &spur_core::topology::TopologySet::default(),
                fabric: None,
                busy_until: &HashMap::new(),
                preemption_handoffs: &HashMap::new(),
                partition_node_usage: &Default::default(),
                script_placement_default: Default::default(),
            };
            let mut sched = cm.config().scheduler.clone();
            sched.idle_fill_exempt_secs = 0;
            let reclaim = reclaim_for_unplaced(
                &cm,
                &[&cm.get_job(claim).unwrap()],
                &HashSet::new(),
                &state,
                &sched,
                &[],
                &mut SearchBudget::default(),
                |_| true,
            )
            .await
            .expect("the claim can run after the running burst job is requeued");
            assert_eq!(reclaim.victims, vec![running]);
            settle(&cm, running, JobState::Pending);

            let now = Utc::now();
            let until = now + chrono::Duration::seconds(10);
            let mut reclaims =
                HashMap::from([(claim, ReclaimInFlight::new(reclaim, until, until))]);
            assert_eq!(
                test_pass_with_reclaims(&cm, &mut reclaims, now).started(),
                vec![claim],
                "neither burst job may take the reclaimed node"
            );
            let started = test_pass_with_reclaims(&cm, &mut reclaims, until).started();
            assert!(
                started.contains(&queued_burst) || started.contains(&running),
                "without the hold a burst job sorts first and retakes the node: {started:?}"
            );
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn partial_dispatch_confirmation_aborts_admission_and_cancels_the_node_that_launched()
        {
            use spur_core::job::JobState;

            let dir = TempDir::new().unwrap();
            let cm = test_cluster(&dir).await;

            let (good_addr, cancel_calls) = spawn_mock_agent().await;
            let bad_addr = unreachable_addr().await;
            register_node_at(&cm, "n1", good_addr);
            register_node_at(&cm, "n2", bad_addr);

            let spec = JobSpec {
                name: "partial-dispatch".into(),
                user: "testuser".into(),
                num_nodes: 2,
                num_tasks: 2,
                cpus_per_task: 1,
                work_dir: "/tmp".into(),
                ..Default::default()
            };
            let job_id = submit_and_wait(&cm, spec.clone());
            let spec = cm.get_job(job_id).unwrap().spec;

            let nodes = vec!["n1".to_string(), "n2".to_string()];
            let per_node_allocs: HashMap<String, ResourceAllocations> = nodes
                .iter()
                .map(|n| (n.clone(), ResourceAllocations::with_scalar(1, 0)))
                .collect();

            // The same call `process_assignment` awaits before `activate_job`:
            // real network dispatch to both nodes, real JoinSet
            // success/failure counting, and the real abort on a partial
            // failure. n1 (real agent) accepts, n2 (nothing listening) fails.
            let outcome = confirm_dispatch_on_nodes(
                cm.clone(),
                job_id,
                nodes,
                spec,
                Vec::new(),
                per_node_allocs,
                "n1,n2".into(),
                1,
                1,
                false,
            )
            .await;

            assert!(matches!(outcome, DispatchConfirmOutcome::Aborted));

            // Admission aborted before any Running transition, so the job is
            // still Pending and holds no nodes.
            let job = cm.get_job(job_id).unwrap();
            assert_eq!(job.state, JobState::Pending);
            assert!(job.allocated_nodes.is_empty());

            // n1 actually launched the job, so the controller must tell its
            // agent to stop it instead of leaving an orphaned process behind.
            // The cancel is awaited inside confirm_dispatch_on_nodes, so it
            // has already been delivered by the time that call returned.
            assert_eq!(
                cancel_calls.load(Ordering::SeqCst),
                1,
                "n1 must have been cancelled before confirm_dispatch_on_nodes returned"
            );
        }

        // Force-finish cancels the unreported node in the background so a slow
        // agent can't delay the Failed verdict long enough for a race to win instead.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn completing_timeout_cancels_only_the_unreported_node() {
            use spur_core::job::JobState;

            let dir = TempDir::new().unwrap();
            let cm = test_cluster(&dir).await;

            let (addr1, cancel1) = spawn_mock_agent().await;
            let (addr2, cancel2) = spawn_mock_agent().await;
            register_node_at(&cm, "n1", addr1);
            register_node_at(&cm, "n2", addr2);

            let spec = JobSpec {
                name: "completing-timeout".into(),
                script: Some("#!/bin/bash\nsrun ./train\n".into()),
                user: "testuser".into(),
                num_nodes: 2,
                num_tasks: 2,
                cpus_per_task: 1,
                work_dir: "/tmp".into(),
                ..Default::default()
            };
            let job_id = submit_and_wait(&cm, spec);

            let nodes = vec!["n1".to_string(), "n2".to_string()];
            let per_node_allocs: HashMap<String, ResourceAllocations> = nodes
                .iter()
                .map(|n| (n.clone(), ResourceAllocations::with_scalar(1, 0)))
                .collect();
            let run_attempt = cm
                .start_job(
                    job_id,
                    nodes,
                    ResourceAllocations::with_scalar(2, 0),
                    per_node_allocs,
                )
                .unwrap();
            settle(&cm, job_id, JobState::Running);

            // n1 reports completion; n2 never does, so the job stays Completing.
            cm.node_complete(job_id, "n1", 0, 0, run_attempt).unwrap();
            settle(&cm, job_id, JobState::Completing);

            let job = cm.get_job(job_id).unwrap();
            force_finish_completing_job(&cm, &job).await;
            assert_eq!(
                cm.get_job(job_id).unwrap().unreported_nodes,
                vec!["n2".to_string()]
            );
            let missing = cm.get_node("n2").unwrap();
            assert_eq!(missing.state, NodeState::Drain);
            assert!(missing.admin_locked);
            assert!(cm.get_node("n1").unwrap().is_schedulable());

            wait_for("n2 cancelled", || cancel2.load(Ordering::SeqCst) == 1);
            assert_eq!(
                cancel1.load(Ordering::SeqCst),
                0,
                "the node that already reported must not be cancelled"
            );
        }

        /// A Running job on mock-agent nodes; `script` decides where it runs.
        async fn running_on_mock_agents(
            cm: &Arc<ClusterManager>,
            nodes: &[&str],
            script: &str,
        ) -> (spur_core::job::JobId, u32) {
            for node in nodes {
                let (addr, _) = spawn_mock_agent().await;
                register_node_at(cm, node, addr);
            }
            let count = nodes.len() as u32;
            let spec = JobSpec {
                name: "completing-verdict".into(),
                script: Some(script.into()),
                user: "testuser".into(),
                num_nodes: count,
                num_tasks: count,
                cpus_per_task: 1,
                work_dir: "/tmp".into(),
                ..Default::default()
            };
            let job_id = submit_and_wait(cm, spec);
            let names: Vec<String> = nodes.iter().map(|n| n.to_string()).collect();
            let per_node_allocs = names
                .iter()
                .map(|n| (n.clone(), ResourceAllocations::with_scalar(1, 0)))
                .collect();
            let run_attempt = cm
                .start_job(
                    job_id,
                    names,
                    ResourceAllocations::with_scalar(count, 0),
                    per_node_allocs,
                )
                .unwrap();
            settle(cm, job_id, spur_core::job::JobState::Running);
            (job_id, run_attempt)
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn completing_timeout_keeps_the_first_failed_copys_exit() {
            use spur_core::job::JobState;

            let dir = TempDir::new().unwrap();
            let cm = test_cluster(&dir).await;
            let (job_id, attempt) =
                running_on_mock_agents(&cm, &["n1", "n2", "n3"], "#!/bin/bash\n./train\n").await;
            cm.node_complete(job_id, "n2", 3, 0, attempt).unwrap();
            cm.node_complete(job_id, "n1", 0, 15, attempt).unwrap();

            let job = cm.get_job(job_id).unwrap();
            force_finish_completing_job(&cm, &job).await;

            let job = cm.get_job(job_id).unwrap();
            assert_eq!(job.state, JobState::Failed);
            assert_eq!((job.exit_code, job.exit_signal), (Some(3), 0));
            assert_eq!(job.unreported_nodes, ["n3".to_string()]);
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn completing_timeout_keeps_the_deciding_nodes_signal() {
            use spur_core::job::JobState;

            let dir = TempDir::new().unwrap();
            let cm = test_cluster(&dir).await;
            let (job_id, attempt) =
                running_on_mock_agents(&cm, &["n1", "n2"], "#!/bin/bash\nsrun ./train\n").await;
            cm.node_complete(job_id, "n1", 0, 9, attempt).unwrap();

            let job = cm.get_job(job_id).unwrap();
            force_finish_completing_job(&cm, &job).await;

            let job = cm.get_job(job_id).unwrap();
            assert_eq!(job.state, JobState::Failed);
            assert_eq!(
                (job.exit_code, job.exit_signal),
                (Some(0), 9),
                "an exit 1 would hide that the batch host was killed"
            );
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn completing_timeout_quarantines_a_finished_copys_node_still_running_a_step() {
            use spur_core::job::JobState;

            let dir = TempDir::new().unwrap();
            let cm = test_cluster(&dir).await;
            let (job_id, attempt) =
                running_on_mock_agents(&cm, &["n1", "n2"], "#!/bin/bash\n./train\n").await;
            cm.create_step(spur_core::step::JobStep {
                job_id,
                step_id: 0,
                name: "eval".into(),
                state: spur_core::step::StepState::Running,
                num_tasks: 1,
                cpus_per_task: 1,
                resources: ResourceAllocations::default(),
                nodes: vec!["n1".into()],
                distribution: spur_core::step::TaskDistribution::Block,
                start_time: None,
                end_time: None,
                exit_code: None,
                pty: false,
                job_shell: false,
            })
            .unwrap();
            cm.node_complete(job_id, "n1", 0, 0, attempt).unwrap();
            cm.node_complete(job_id, "n2", 0, 0, attempt).unwrap();

            let job = cm.get_job(job_id).unwrap();
            assert_eq!(job.state, JobState::Completing);
            force_finish_completing_job(&cm, &job).await;

            let job = cm.get_job(job_id).unwrap();
            assert_eq!(job.state, JobState::Completed, "every copy exited cleanly");
            assert!(job.unreported_nodes.is_empty());
            let kept = cm.get_node("n1").unwrap();
            assert_eq!(kept.state, NodeState::Drain);
            assert!(kept.admin_locked);
            assert!(cm.get_node("n2").unwrap().is_schedulable());
        }

        // When no node reported (e.g. a suspended job's tasks died out-of-band),
        // every allocated node is unreported and must be cancelled on force-finish.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn completing_timeout_cancels_all_nodes_when_none_reported() {
            use spur_core::job::JobState;

            let dir = TempDir::new().unwrap();
            let cm = test_cluster(&dir).await;

            let (addr1, cancel1) = spawn_mock_agent().await;
            let (addr2, cancel2) = spawn_mock_agent().await;
            register_node_at(&cm, "n1", addr1);
            register_node_at(&cm, "n2", addr2);

            let spec = JobSpec {
                name: "completing-none".into(),
                user: "testuser".into(),
                num_nodes: 2,
                num_tasks: 2,
                cpus_per_task: 1,
                work_dir: "/tmp".into(),
                ..Default::default()
            };
            let job_id = submit_and_wait(&cm, spec);

            let nodes = vec!["n1".to_string(), "n2".to_string()];
            let per_node_allocs: HashMap<String, ResourceAllocations> = nodes
                .iter()
                .map(|n| (n.clone(), ResourceAllocations::with_scalar(1, 0)))
                .collect();
            cm.start_job(
                job_id,
                nodes,
                ResourceAllocations::with_scalar(2, 0),
                per_node_allocs,
            )
            .unwrap();
            settle(&cm, job_id, JobState::Running);

            // Suspend routes through Completing; no node reports completion.
            cm.suspend_job_for(job_id, "", true).unwrap();
            settle(&cm, job_id, JobState::Suspended);
            let mut job = cm.get_job(job_id).unwrap();
            job.transition(JobState::Completing).unwrap();

            force_finish_completing_job(&cm, &job).await;

            for name in ["n1", "n2"] {
                let node = cm.get_node(name).unwrap();
                assert_eq!(node.state, NodeState::Drain);
                assert!(node.admin_locked);
            }
            wait_for("n1 cancelled", || cancel1.load(Ordering::SeqCst) == 1);
            wait_for("n2 cancelled", || cancel2.load(Ordering::SeqCst) == 1);
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn completing_timeout_retains_resources_when_quarantine_fails() {
            use spur_core::job::JobState;

            let dir = TempDir::new().unwrap();
            let cm = test_cluster(&dir).await;
            let (addr, _) = spawn_mock_agent().await;
            register_node_at(&cm, "n1", addr);
            register_node_at(&cm, "n2", addr);
            let job_id = submit_and_wait(
                &cm,
                JobSpec {
                    name: "completing-missing-node".into(),
                    script: Some("#!/bin/bash\nsrun ./train\n".into()),
                    user: "testuser".into(),
                    num_nodes: 3,
                    num_tasks: 3,
                    ..Default::default()
                },
            );
            let nodes = vec![
                "n1".to_string(),
                "n2".to_string(),
                "missing-node".to_string(),
            ];
            let per_node_allocs = nodes
                .iter()
                .map(|name| (name.clone(), ResourceAllocations::with_scalar(1, 0)))
                .collect();
            let run_attempt = cm
                .start_job(
                    job_id,
                    nodes,
                    ResourceAllocations::with_scalar(3, 0),
                    per_node_allocs,
                )
                .unwrap();
            cm.node_complete(job_id, "n1", 0, 0, run_attempt).unwrap();
            let job = cm.get_job(job_id).unwrap();
            assert_eq!(job.state, JobState::Completing);
            let allocated_cpus = cm.get_node("n2").unwrap().alloc_resources.cpus;
            assert!(allocated_cpus > 0);

            force_finish_completing_job(&cm, &job).await;

            assert_eq!(cm.get_job(job_id).unwrap().state, JobState::Completing);
            assert_eq!(
                cm.get_node("n2").unwrap().alloc_resources.cpus,
                allocated_cpus
            );
        }

        // A completion report for the unreported node landing mid-force-finish must
        // not flip the Failed verdict to Completed via derived_completion.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn completing_timeout_survives_a_completion_report_racing_the_cancel() {
            use spur_core::job::JobState;

            let dir = TempDir::new().unwrap();
            let cm = test_cluster(&dir).await;

            let (addr1, _) = spawn_mock_agent().await;
            // n2's mock agent holds its `CancelJob` ack open, standing in for a slow
            // release — the window this test's racing report is timed to land inside.
            let (addr2, _) = spawn_mock_agent_with_cancel_delay(Duration::from_millis(200)).await;
            register_node_at(&cm, "n1", addr1);
            register_node_at(&cm, "n2", addr2);

            let spec = JobSpec {
                name: "completing-race".into(),
                script: Some("#!/bin/bash\nsrun ./train\n".into()),
                user: "testuser".into(),
                num_nodes: 2,
                num_tasks: 2,
                cpus_per_task: 1,
                work_dir: "/tmp".into(),
                ..Default::default()
            };
            let job_id = submit_and_wait(&cm, spec);

            let nodes = vec!["n1".to_string(), "n2".to_string()];
            let per_node_allocs: HashMap<String, ResourceAllocations> = nodes
                .iter()
                .map(|n| (n.clone(), ResourceAllocations::with_scalar(1, 0)))
                .collect();
            let run_attempt = cm
                .start_job(
                    job_id,
                    nodes,
                    ResourceAllocations::with_scalar(2, 0),
                    per_node_allocs,
                )
                .unwrap();
            settle(&cm, job_id, JobState::Running);

            // n1 (the primary) reports a clean exit; n2 never does.
            cm.node_complete(job_id, "n1", 0, 0, run_attempt).unwrap();
            settle(&cm, job_id, JobState::Completing);

            let job = cm.get_job(job_id).unwrap();
            // Races force-finish (blocked on n2's slow cancel ack) against n2's own
            // belated report, spawned so it lands mid-flight rather than after.
            let finisher = tokio::spawn({
                let cm = cm.clone();
                async move { force_finish_completing_job(&cm, &job).await }
            });
            let racer = tokio::spawn({
                let cm = cm.clone();
                async move {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    let _ = cm.node_complete(job_id, "n2", 0, 0, run_attempt);
                }
            });
            let _ = tokio::join!(finisher, racer);

            settle(&cm, job_id, JobState::Failed);
        }

        // Mock agents echo an offset-keyed path; the stored path must be the
        // primary's (task_offset == 0) regardless of which response arrives
        // first. Confirmed *before* start_job now, so the job is still
        // Pending when the path lands.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn clean_dispatch_confirmation_stores_primary_node_output_path() {
            let dir = TempDir::new().unwrap();
            let cm = test_cluster(&dir).await;

            let (addr1, _) = spawn_mock_agent().await;
            let (addr2, _) = spawn_mock_agent().await;
            register_node_at(&cm, "n1", addr1);
            register_node_at(&cm, "n2", addr2);

            let spec = JobSpec {
                name: "multi-out".into(),
                user: "testuser".into(),
                num_nodes: 2,
                num_tasks: 2,
                cpus_per_task: 1,
                work_dir: "/tmp".into(),
                ..Default::default()
            };
            let job_id = submit_and_wait(&cm, spec.clone());
            let spec = cm.get_job(job_id).unwrap().spec;

            let nodes = vec!["n1".to_string(), "n2".to_string()];
            let per_node_allocs: HashMap<String, ResourceAllocations> = nodes
                .iter()
                .map(|n| (n.clone(), ResourceAllocations::with_scalar(1, 0)))
                .collect();

            let outcome = confirm_dispatch_on_nodes(
                cm.clone(),
                job_id,
                nodes,
                spec,
                Vec::new(),
                per_node_allocs,
                "n1,n2".into(),
                1,
                1,
                false,
            )
            .await;

            assert!(matches!(outcome, DispatchConfirmOutcome::Confirmed));

            let job = cm.get_job(job_id).unwrap();
            assert_eq!(
                job.actual_stdout_path.as_deref(),
                Some("/spool/off0/spur.out"),
                "must store the primary (task_offset==0) node's path"
            );
            assert_eq!(
                job.actual_stderr_path.as_deref(),
                Some("/spool/off0/spur.out")
            );
        }

        // If the primary node fails to launch, admission is aborted and no
        // output path is recorded, so queries fall back to the computed path.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn failed_primary_leaves_output_path_unset() {
            let dir = TempDir::new().unwrap();
            let cm = test_cluster(&dir).await;

            // Primary (n1) is unreachable; secondary (n2) accepts.
            let bad_addr = unreachable_addr().await;
            let (good_addr, _) = spawn_mock_agent().await;
            register_node_at(&cm, "n1", bad_addr);
            register_node_at(&cm, "n2", good_addr);

            let spec = JobSpec {
                name: "primary-fail".into(),
                user: "testuser".into(),
                num_nodes: 2,
                num_tasks: 2,
                cpus_per_task: 1,
                work_dir: "/tmp".into(),
                ..Default::default()
            };
            let job_id = submit_and_wait(&cm, spec.clone());
            let spec = cm.get_job(job_id).unwrap().spec;

            let nodes = vec!["n1".to_string(), "n2".to_string()];
            let per_node_allocs: HashMap<String, ResourceAllocations> = nodes
                .iter()
                .map(|n| (n.clone(), ResourceAllocations::with_scalar(1, 0)))
                .collect();

            let outcome = confirm_dispatch_on_nodes(
                cm.clone(),
                job_id,
                nodes,
                spec,
                Vec::new(),
                per_node_allocs,
                "n1,n2".into(),
                1,
                1,
                false,
            )
            .await;

            assert!(matches!(outcome, DispatchConfirmOutcome::Aborted));

            let job = cm.get_job(job_id).unwrap();
            assert!(
                job.actual_stdout_path.is_none(),
                "a failed dispatch confirmation must not record an output path"
            );
            assert!(job.actual_stderr_path.is_none());
        }

        // A secondary-node failure (primary succeeds) still aborts admission,
        // so the `failures == 0` gate must skip storing the primary's path.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn secondary_failure_leaves_output_path_unset() {
            let dir = TempDir::new().unwrap();
            let cm = test_cluster(&dir).await;

            // Primary (n1) accepts; secondary (n2) is unreachable.
            let (good_addr, _) = spawn_mock_agent().await;
            let bad_addr = unreachable_addr().await;
            register_node_at(&cm, "n1", good_addr);
            register_node_at(&cm, "n2", bad_addr);

            let spec = JobSpec {
                name: "secondary-fail".into(),
                user: "testuser".into(),
                num_nodes: 2,
                num_tasks: 2,
                cpus_per_task: 1,
                work_dir: "/tmp".into(),
                ..Default::default()
            };
            let job_id = submit_and_wait(&cm, spec.clone());
            let spec = cm.get_job(job_id).unwrap().spec;

            let nodes = vec!["n1".to_string(), "n2".to_string()];
            let per_node_allocs: HashMap<String, ResourceAllocations> = nodes
                .iter()
                .map(|n| (n.clone(), ResourceAllocations::with_scalar(1, 0)))
                .collect();

            let outcome = confirm_dispatch_on_nodes(
                cm.clone(),
                job_id,
                nodes,
                spec,
                Vec::new(),
                per_node_allocs,
                "n1,n2".into(),
                1,
                1,
                false,
            )
            .await;

            assert!(matches!(outcome, DispatchConfirmOutcome::Aborted));

            let job = cm.get_job(job_id).unwrap();
            assert!(
                job.actual_stdout_path.is_none(),
                "a partial dispatch failure must not record an output path"
            );
            assert!(job.actual_stderr_path.is_none());
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn partial_multinode_pmix_dispatch_releases_on_all_agents() {
            let dir = TempDir::new().unwrap();
            let cm = test_cluster(&dir).await;

            let (good_addr, cancel_calls, release_pmix_good, _) =
                spawn_mock_agent_capturing_fanout(
                    None,
                    Duration::ZERO,
                    Duration::ZERO,
                    false,
                    Duration::ZERO,
                )
                .await;
            let (bad_addr, _, release_pmix_bad, _) = spawn_mock_agent_capturing_fanout(
                Some(spur_proto::proto::LaunchFailureKind::LaunchFailureUnspecified),
                Duration::ZERO,
                Duration::ZERO,
                false,
                Duration::ZERO,
            )
            .await;
            register_node_at(&cm, "n1", good_addr);
            register_node_at(&cm, "n2", bad_addr);

            let spec = JobSpec {
                name: "pmix-partial-dispatch".into(),
                user: "testuser".into(),
                num_nodes: 2,
                num_tasks: 2,
                cpus_per_task: 1,
                work_dir: "/tmp".into(),
                mpi: Some(spur_core::mpi::MPI_PMIX.into()),
                ..Default::default()
            };
            let job_id = submit_and_wait(&cm, spec.clone());
            let spec = cm.get_job(job_id).unwrap().spec;

            let nodes = vec!["n1".to_string(), "n2".to_string()];
            let per_node_allocs: HashMap<String, ResourceAllocations> = nodes
                .iter()
                .map(|n| (n.clone(), ResourceAllocations::with_scalar(1, 0)))
                .collect();

            let outcome = confirm_dispatch_on_nodes(
                cm.clone(),
                job_id,
                nodes,
                spec,
                Vec::new(),
                per_node_allocs,
                "n1,n2".into(),
                1,
                1,
                false,
            )
            .await;

            assert!(matches!(outcome, DispatchConfirmOutcome::Aborted));
            assert_eq!(
                cancel_calls.load(Ordering::SeqCst),
                1,
                "n1 launched the job, so it must be stopped before the job settles"
            );
            assert_eq!(
                release_pmix_good.load(Ordering::SeqCst),
                1,
                "PMIx must be released on every agent that participated in prepare, including the one that launched"
            );
            assert_eq!(
                release_pmix_bad.load(Ordering::SeqCst),
                1,
                "PMIx must be released on every agent that participated in prepare, including the one whose launch failed"
            );
        }

        // ── prolog failure: drain the node, hold the job ──
        //
        // All of these confirm dispatch on a still-Pending job (never
        // started), matching what `run()` now does: the job is never visible
        // as Running before these outcomes are decided.

        /// Submit `spec` (via the caller) and run the real dispatch
        /// confirmation against `nodes` on the still-Pending job.
        async fn confirm_dispatch_pending_job(
            cm: &Arc<ClusterManager>,
            job_id: spur_core::job::JobId,
            nodes: &[&str],
        ) -> DispatchConfirmOutcome {
            let nodes: Vec<String> = nodes.iter().map(|n| n.to_string()).collect();
            let per_node_allocs: HashMap<String, ResourceAllocations> = nodes
                .iter()
                .map(|n| (n.clone(), ResourceAllocations::with_scalar(1, 0)))
                .collect();
            let spec = cm.get_job(job_id).unwrap().spec;
            let nodelist = nodes.join(",");
            confirm_dispatch_on_nodes(
                cm.clone(),
                job_id,
                nodes,
                spec,
                Vec::new(),
                per_node_allocs,
                nodelist,
                1,
                1,
                false,
            )
            .await
        }

        fn batch_spec(name: &str, num_nodes: u32) -> JobSpec {
            JobSpec {
                name: name.into(),
                user: "testuser".into(),
                num_nodes,
                num_tasks: num_nodes,
                cpus_per_task: 1,
                work_dir: "/tmp".into(),
                ..Default::default()
            }
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn dispatch_aborts_when_node_has_no_comm_address() {
            let dir = TempDir::new().unwrap();
            let cm = test_cluster(&dir).await;

            register_node_without_comm_addr(&cm, "n1");

            let job_id = submit_and_wait(&cm, batch_spec("no-comm-addr", 1));
            let outcome = confirm_dispatch_pending_job(&cm, job_id, &["n1"]).await;
            assert!(matches!(outcome, DispatchConfirmOutcome::Aborted));
            assert!(
                cm.get_job(job_id)
                    .unwrap()
                    .state_reason()
                    .contains("no agent address"),
                "a node skipped before dispatch even starts must still get a category, \
                 not an empty summary"
            );
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn dispatch_to_an_unreachable_agent_reports_that_category() {
            let dir = TempDir::new().unwrap();
            let cm = test_cluster(&dir).await;

            let bad_addr = unreachable_addr().await;
            register_node_at(&cm, "n1", bad_addr);

            let job_id = submit_and_wait(&cm, batch_spec("unreachable-agent", 1));
            let outcome = confirm_dispatch_pending_job(&cm, job_id, &["n1"]).await;
            assert!(matches!(outcome, DispatchConfirmOutcome::Aborted));
            assert!(
                cm.get_job(job_id)
                    .unwrap()
                    .state_reason()
                    .contains("agent unreachable"),
                "a connect failure must be reported as its own category"
            );
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn mixed_failure_categories_are_all_reported() {
            let dir = TempDir::new().unwrap();
            let cm = test_cluster(&dir).await;

            let (prolog_addr, _) = spawn_mock_agent_rejecting(Some(
                spur_proto::proto::LaunchFailureKind::LaunchFailureProlog,
            ))
            .await;
            let resources_addr = spawn_mock_agent_rejecting_resources().await;
            register_node_at(&cm, "n1", prolog_addr);
            register_node_at(&cm, "n2", resources_addr);

            let spec = JobSpec {
                name: "mixed-categories".into(),
                user: "testuser".into(),
                num_nodes: 2,
                num_tasks: 2,
                cpus_per_task: 1,
                work_dir: "/tmp".into(),
                ..Default::default()
            };
            let job_id = submit_and_wait(&cm, spec.clone());
            let spec = cm.get_job(job_id).unwrap().spec;
            let nodes = vec!["n1".to_string(), "n2".to_string()];
            let per_node_allocs: HashMap<String, ResourceAllocations> = nodes
                .iter()
                .map(|n| (n.clone(), ResourceAllocations::with_scalar(1, 0)))
                .collect();

            let outcome = confirm_dispatch_on_nodes(
                cm.clone(),
                job_id,
                nodes,
                spec,
                Vec::new(),
                per_node_allocs,
                "n1,n2".into(),
                1,
                1,
                false,
            )
            .await;
            assert!(matches!(outcome, DispatchConfirmOutcome::Aborted));

            let reason = cm.get_job(job_id).unwrap().state_reason();
            assert!(
                reason.contains("1 prolog failure")
                    && reason.contains("1 resources unavailable on agent"),
                "both failure categories from the two nodes must show up, not just one: {reason}"
            );
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_prolog_failure_drains_the_node_and_parks_the_job() {
            use spur_core::job::{JobState, PendingReason};

            let dir = TempDir::new().unwrap();
            let cm = test_cluster(&dir).await;

            let (addr, _) = spawn_mock_agent_rejecting(Some(
                spur_proto::proto::LaunchFailureKind::LaunchFailureProlog,
            ))
            .await;
            register_node_at(&cm, "n1", addr);

            let job_id = submit_and_wait(&cm, batch_spec("prolog-fail", 1));
            preempt_for_assignment(&cm, job_id);
            assert!(
                !process_assignment(
                    cm.clone(),
                    assignment(job_id, &["n1"]),
                    false,
                    &OwnerGroups::none()
                )
                .await
            );
            assert_eq!(
                cm.preemption_usage().unused_count(
                    spur_core::preemption_usage::UnusedReason::LaunchFailed,
                    spur_core::preemption_usage::PreemptionInitiator::System
                ),
                1
            );

            let node = cm.get_node("n1").unwrap();
            assert!(
                node.state.is_admin_hold(),
                "the node that ran the failing prolog must stop taking work"
            );
            assert!(
                node.state_reason
                    .as_deref()
                    .is_some_and(|r| r.contains("prolog")),
                "operators need the prolog's own failure, got {:?}",
                node.state_reason
            );

            // The hold is what bounds the drain to one node: without it the
            // job retries onto the next node and drains that one too. The job
            // never reached Running, so this hold is applied directly on the
            // still-Pending job (`hold_job_for_launch_failure`) rather than
            // via the old Running->Failed->Held detour — same end state
            // (Pending, priority 0, Held) with the dispatch failure detail
            // surfaced in state_reason_display.
            let job = cm.get_job(job_id).unwrap();
            assert_eq!(job.state, JobState::Pending);
            assert_eq!(job.pending_reason, PendingReason::Held);
            assert_eq!(job.priority, 0);
            assert_eq!(
                job.state_reason_display(),
                "launch failed requeued held: dispatch confirmation failed (0/1 confirmed): 1 prolog failure"
            );
            assert_eq!(
                job.state_reason(),
                "launch failed requeued held: dispatch confirmation failed (0/1 confirmed): 1 prolog failure"
            );
            assert!(
                !cm.pending_jobs().iter().any(|j| j.job_id == job_id),
                "a held job must not be scheduled anywhere"
            );
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn an_srun_allocation_prolog_failure_drains_the_node_and_cancels_the_job() {
            use spur_core::job::JobState;

            let dir = TempDir::new().unwrap();
            let cm = test_cluster(&dir).await;

            // A node whose prolog rejects the standalone-srun RegisterJobAllocation
            // (not LaunchJob). Before the fix this came back as a generic error, so
            // the node was only cooled and srun could be re-dispatched onto it.
            // Driven through process_assignment (not register_allocation_on_nodes
            // directly) so the whole dispatch arm — the wide cancel and the failure
            // detail alongside settle_prolog_failures — is exercised.
            let (addr, cancel_calls) = spawn_mock_agent_rejecting(Some(
                spur_proto::proto::LaunchFailureKind::LaunchFailureProlog,
            ))
            .await;
            register_node_at(&cm, "n1", addr);

            let mut spec = batch_spec("srun-prolog-fail", 1);
            spec.srun_job = true;
            let job_id = submit_and_wait(&cm, spec);

            let started = process_assignment(
                cm.clone(),
                assignment(job_id, &["n1"]),
                false,
                &OwnerGroups::none(),
            )
            .await;
            assert!(!started, "a prolog failure must not start the job");

            assert!(
                cm.get_node("n1").unwrap().state.is_admin_hold(),
                "the node that ran the failing prolog must stop taking srun work too"
            );
            // A standalone srun has a blocking client: holding it would hang srun
            // forever with nothing to release it, so it is cancelled, not held.
            settle(&cm, job_id, JobState::Cancelled);
            // The dispatch arm also cancels wide across every assigned node, so a
            // node that registered before another failed is not left holding one.
            wait_for("allocation rolled back with a wide cancel", || {
                cancel_calls.load(Ordering::SeqCst) >= 1
            });
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn an_srun_allocation_prolog_failure_backs_off_when_hold_is_disabled() {
            use spur_core::job::{JobState, PendingReason};

            let dir = TempDir::new().unwrap();
            let mut config = test_config();
            config.controller.hold_on_prolog_fail = false;
            let cm = test_cluster_with_config(&dir, config).await;

            let (addr, _) = spawn_mock_agent_rejecting(Some(
                spur_proto::proto::LaunchFailureKind::LaunchFailureProlog,
            ))
            .await;
            register_node_at(&cm, "n1", addr);

            let mut spec = batch_spec("srun-prolog-nohold", 1);
            spec.srun_job = true;
            let job_id = submit_and_wait(&cm, spec);

            let started = process_assignment(
                cm.clone(),
                assignment(job_id, &["n1"]),
                false,
                &OwnerGroups::none(),
            )
            .await;
            assert!(!started);

            // nohold_on_prolog_fail: the node still drains (the prolog gates access
            // regardless), but the job is backed off for a retry rather than held —
            // the srun-allocation twin of hold_on_prolog_fail_off_retries_the_job_instead.
            assert!(cm.get_node("n1").unwrap().state.is_admin_hold());
            let job = cm.get_job(job_id).unwrap();
            assert_eq!(job.state, JobState::Pending);
            assert_eq!(job.pending_reason, PendingReason::JobLaunchFailure);
            assert_eq!(job.requeue_count, 1);
            assert!(
                job.spec.begin_time.is_some_and(|t| t > chrono::Utc::now()),
                "nohold retries with a backoff, not an unconditional immediate retry"
            );
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn an_operator_can_release_a_job_held_for_a_prolog_failure() {
            let dir = TempDir::new().unwrap();
            let cm = test_cluster(&dir).await;

            let (addr, _) = spawn_mock_agent_rejecting(Some(
                spur_proto::proto::LaunchFailureKind::LaunchFailureProlog,
            ))
            .await;
            register_node_at(&cm, "n1", addr);
            // The prolog failure drains n1, so a second healthy node is needed for the
            // released job to be genuinely placeable rather than just no-longer-held.
            register_node_without_comm_addr(&cm, "n2");

            let job_id = submit_and_wait(&cm, batch_spec("prolog-release", 1));
            confirm_dispatch_pending_job(&cm, job_id, &["n1"]).await;

            cm.release_job(job_id).unwrap();
            wait_for("job released", || {
                cm.get_job(job_id).is_some_and(|j| j.priority > 0)
            });

            let job = cm.get_job(job_id).unwrap();
            assert_eq!(
                job.pending_reason_desc, None,
                "the release must clear the description with the reason"
            );
            assert!(cm.pending_jobs().iter().any(|j| j.job_id == job_id));
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn hold_on_prolog_fail_off_retries_the_job_instead() {
            use spur_core::job::{JobState, PendingReason};

            let dir = TempDir::new().unwrap();
            let mut config = test_config();
            config.controller.hold_on_prolog_fail = false;
            let cm = test_cluster_with_config(&dir, config).await;

            let (addr, _) = spawn_mock_agent_rejecting(Some(
                spur_proto::proto::LaunchFailureKind::LaunchFailureProlog,
            ))
            .await;
            register_node_at(&cm, "n1", addr);

            let job_id = submit_and_wait(&cm, batch_spec("prolog-retry", 1));
            let outcome = confirm_dispatch_pending_job(&cm, job_id, &["n1"]).await;
            assert!(matches!(outcome, DispatchConfirmOutcome::Aborted));

            // nohold_on_prolog_fail: retry rather than hold, but "retry" is the
            // same bounded backoff as any dispatch failure, not an immediate one.
            let job = cm.get_job(job_id).unwrap();
            assert_eq!(job.state, JobState::Pending);
            assert_eq!(job.pending_reason, PendingReason::JobLaunchFailure);
            assert_eq!(job.requeue_count, 1);
            assert!(
                job.spec.begin_time.is_some_and(|t| t > chrono::Utc::now()),
                "nohold_on_prolog_fail retries with a backoff, not an unconditional immediate retry"
            );
            assert!(cm.get_node("n1").unwrap().state.is_admin_hold());
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_requeueable_job_is_held_like_any_other() {
            use spur_core::job::{JobState, PendingReason};

            let dir = TempDir::new().unwrap();
            let cm = test_cluster(&dir).await;
            assert!(cm.config().controller.hold_on_prolog_fail);

            let (addr, _) = spawn_mock_agent_rejecting(Some(
                spur_proto::proto::LaunchFailureKind::LaunchFailureProlog,
            ))
            .await;
            register_node_at(&cm, "n1", addr);

            let mut spec = batch_spec("prolog-requeue", 1);
            spec.requeue = true;
            let job_id = submit_and_wait(&cm, spec);
            let outcome = confirm_dispatch_pending_job(&cm, job_id, &["n1"]).await;
            assert!(matches!(outcome, DispatchConfirmOutcome::Aborted));

            let job = cm.get_job(job_id).unwrap();
            assert_eq!(job.state, JobState::Pending);
            assert_eq!(job.pending_reason, PendingReason::Held);
            assert_eq!(job.priority, 0, "--requeue must not skip the hold");
            assert!(job
                .state_reason()
                .starts_with("launch failed requeued held: "));
            assert_eq!(job.requeue_count, 0);
            assert!(cm.get_node("n1").unwrap().state.is_admin_hold());
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn an_interactive_job_is_cancelled_rather_than_held() {
            use spur_core::job::JobState;

            let dir = TempDir::new().unwrap();
            let cm = test_cluster(&dir).await;

            let (addr, _) = spawn_mock_agent_rejecting(Some(
                spur_proto::proto::LaunchFailureKind::LaunchFailureProlog,
            ))
            .await;
            register_node_at(&cm, "n1", addr);

            // Holding an interactive job would leave its srun waiting forever
            // with nothing to wait for. Slurm cancels these too.
            let mut spec = batch_spec("prolog-interactive", 1);
            spec.interactive = true;
            let job_id = submit_and_wait(&cm, spec);
            let outcome = confirm_dispatch_pending_job(&cm, job_id, &["n1"]).await;
            assert!(matches!(outcome, DispatchConfirmOutcome::Aborted));

            settle(&cm, job_id, JobState::Cancelled);

            assert!(
                cm.get_node("n1").unwrap().state.is_admin_hold(),
                "the node is broken regardless of what happens to the job"
            );
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn an_unclassified_rejection_backs_off_without_draining_the_node() {
            use spur_core::job::{JobState, PendingReason};

            let dir = TempDir::new().unwrap();
            let cm = test_cluster(&dir).await;

            // What an agent predating the classification sends.
            let (addr, _) = spawn_mock_agent_rejecting(Some(
                spur_proto::proto::LaunchFailureKind::LaunchFailureUnspecified,
            ))
            .await;
            register_node_at(&cm, "n1", addr);

            let job_id = submit_and_wait(&cm, batch_spec("unclassified", 1));
            let outcome = confirm_dispatch_pending_job(&cm, job_id, &["n1"]).await;
            assert!(matches!(outcome, DispatchConfirmOutcome::Aborted));

            let job = cm.get_job(job_id).unwrap();
            assert_eq!(job.state, JobState::Pending);
            // A non-prolog failure gets a bounded backoff rather than a drain:
            // eligible again once the hold lapses, but not reassigned to the
            // same broken node next tick.
            assert_eq!(job.pending_reason, PendingReason::JobLaunchFailure);
            assert_eq!(
                job.requeue_count, 1,
                "the backoff must count against max_batch_requeue like any other launch failure"
            );
            assert!(
                job.spec.begin_time.is_some_and(|t| t > chrono::Utc::now()),
                "the backoff hold must defer the job into the future, not just tag it"
            );
            assert!(
                !cm.get_node("n1").unwrap().state.is_admin_hold(),
                "an unclassified rejection is not grounds to drain"
            );
            assert!(
                job.state_reason().contains("agent rejected launch"),
                "an explicit non-prolog rejection must get its own category, got {:?}",
                job.state_reason()
            );
        }

        // Repeated failures against an unreachable node must cross
        // max_batch_requeue and hold the job, not back off forever.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn repeated_dispatch_failures_are_bounded_by_max_batch_requeue() {
            use spur_core::job::{JobState, PendingReason};

            let dir = TempDir::new().unwrap();
            let mut config = test_config();
            config.controller.max_batch_requeue = 2;
            let cm = test_cluster_with_config(&dir, config).await;

            let bad_addr = unreachable_addr().await;
            register_node_at(&cm, "n1", bad_addr);

            let job_id = submit_and_wait(&cm, batch_spec("bounded-retry", 1));

            for attempt in 1..=2u32 {
                let outcome = confirm_dispatch_pending_job(&cm, job_id, &["n1"]).await;
                assert!(matches!(outcome, DispatchConfirmOutcome::Aborted));
                let job = cm.get_job(job_id).unwrap();
                assert_eq!(job.state, JobState::Pending);
                assert_eq!(job.requeue_count, attempt, "attempt {attempt}");
                assert_eq!(job.pending_reason, PendingReason::JobLaunchFailure);
            }

            // The next failure crosses max_batch_requeue: held for an
            // operator instead of backing off yet again.
            let outcome = confirm_dispatch_pending_job(&cm, job_id, &["n1"]).await;
            assert!(matches!(outcome, DispatchConfirmOutcome::Aborted));
            let job = cm.get_job(job_id).unwrap();
            assert_eq!(job.state, JobState::Pending);
            assert_eq!(job.pending_reason, PendingReason::JobHoldMaxRequeue);
            assert_eq!(job.priority, 0);
            assert!(
                !cm.pending_jobs().iter().any(|j| j.job_id == job_id),
                "a held job must not be scheduled anywhere, closing the retry loop for good"
            );
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn only_the_node_whose_prolog_failed_drains() {
            use spur_core::job::{JobState, PendingReason};

            let dir = TempDir::new().unwrap();
            let cm = test_cluster(&dir).await;

            let (good_addr, cancel_calls) = spawn_mock_agent().await;
            let (bad_addr, _) = spawn_mock_agent_rejecting(Some(
                spur_proto::proto::LaunchFailureKind::LaunchFailureProlog,
            ))
            .await;
            register_node_at(&cm, "n1", good_addr);
            register_node_at(&cm, "n2", bad_addr);

            let job_id = submit_and_wait(&cm, batch_spec("prolog-partial", 2));
            let outcome = confirm_dispatch_pending_job(&cm, job_id, &["n1", "n2"]).await;
            assert!(matches!(outcome, DispatchConfirmOutcome::Aborted));

            assert!(!cm.get_node("n1").unwrap().state.is_admin_hold());
            assert!(cm.get_node("n2").unwrap().state.is_admin_hold());

            // The partial branch must hold like the total one, and — unlike
            // the pre-fix behavior — the job must never have been visible as
            // Running in between.
            let job = cm.get_job(job_id).unwrap();
            assert_eq!(job.state, JobState::Pending);
            assert_eq!(job.pending_reason, PendingReason::Held);
            assert_eq!(job.priority, 0);

            assert_eq!(
                cancel_calls.load(Ordering::SeqCst),
                1,
                "n1 launched the job, so it must be stopped before the job settles"
            );
        }

        // ── measured admission latency ──
        //
        // Answers "how much slower does job start get?" with a real number
        // instead of an estimate: every node's LaunchJob is confirmed
        // concurrently via JoinSet, so the added latency this fix introduces
        // should track the *slowest* node's own launch time, not the sum
        // across all assigned nodes.

        /// Confirm dispatch across `count` freshly-registered nodes, each of
        /// whose mock agent sleeps `delay` before accepting the launch, and
        /// return how long the whole confirmation actually took.
        async fn measure_confirm_latency(
            cm: &Arc<ClusterManager>,
            count: usize,
            delay: Duration,
        ) -> Duration {
            let mut nodes = Vec::with_capacity(count);
            for i in 0..count {
                let name = format!("latency-n{i}");
                let (addr, _) = spawn_mock_agent_with_delay(delay).await;
                register_node_at(cm, &name, addr);
                nodes.push(name);
            }

            let spec = batch_spec(&format!("latency-{count}"), count as u32);
            let job_id = submit_and_wait(cm, spec);
            let spec = cm.get_job(job_id).unwrap().spec;
            let per_node_allocs: HashMap<String, ResourceAllocations> = nodes
                .iter()
                .map(|n| (n.clone(), ResourceAllocations::with_scalar(1, 0)))
                .collect();
            let nodelist = nodes.join(",");

            let start = std::time::Instant::now();
            let outcome = confirm_dispatch_on_nodes(
                cm.clone(),
                job_id,
                nodes,
                spec,
                Vec::new(),
                per_node_allocs,
                nodelist,
                1,
                1,
                false,
            )
            .await;
            let elapsed = start.elapsed();

            assert!(matches!(outcome, DispatchConfirmOutcome::Confirmed));
            elapsed
        }

        /// A refused connection fails in milliseconds and must not buy the long deadline cooldown,
        /// or a rolling agent restart sidelines the whole cluster at once.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_fast_dispatch_failure_does_not_earn_the_deadline_cooldown() {
            let dir = TempDir::new().unwrap();
            let mut config = test_config();
            // Disabling the short cooldown makes the two paths distinguishable: only
            // cool_down_node_for can put a node in the map now.
            // Non-zero so the assertion is two-sided: the node must land on the SHORT cooldown,
            // not merely stay off the long one (which "cools nothing at all" would also satisfy).
            config.controller.dispatch_reject_cooldown_secs = 30;
            config.controller.dispatch_timeout_secs = 300;
            let cm = test_cluster_with_config(&dir, config).await;

            register_node_at(&cm, "n-dead", unreachable_addr().await);

            let nodes = vec!["n-dead".to_string()];
            let spec = batch_spec("fast-fail", 1);
            let job_id = submit_and_wait(&cm, spec);
            let spec = cm.get_job(job_id).unwrap().spec;
            let per_node_allocs: HashMap<String, ResourceAllocations> = nodes
                .iter()
                .map(|n| (n.clone(), ResourceAllocations::with_scalar(1, 0)))
                .collect();
            let nodelist = nodes.join(",");

            let outcome = confirm_dispatch_on_nodes(
                cm.clone(),
                job_id,
                nodes,
                spec,
                Vec::new(),
                per_node_allocs,
                nodelist,
                1,
                1,
                false,
            )
            .await;

            assert!(!matches!(outcome, DispatchConfirmOutcome::Confirmed));
            assert!(
                cm.nodes_on_dispatch_cooldown().contains("n-dead"),
                "a connect failure must still cool the node down"
            );
            assert!(
                cm.dispatch_cooldown_remaining("n-dead")
                    .is_some_and(|left| left <= Duration::from_secs(30)),
                "it must use the 30s reject cooldown, not the 300s dispatch deadline"
            );
        }

        #[test]
        fn a_zero_dispatch_timeout_disables_the_deadline() {
            let dir = TempDir::new().unwrap();
            let mut config = test_config();
            config.controller.dispatch_timeout_secs = 0;
            let cm = ClusterManager::new(config, dir.path()).unwrap();
            assert_eq!(dispatch_deadline(&cm), None);

            let dir2 = TempDir::new().unwrap();
            let mut config = test_config();
            config.controller.dispatch_timeout_secs = 7;
            let cm = ClusterManager::new(config, dir2.path()).unwrap();
            assert_eq!(dispatch_deadline(&cm), Some(Duration::from_secs(7)));
        }

        /// The node that timed out is the one most likely to have launched anyway, so it is the one
        /// that must be cancelled — cancelling only the confirmed nodes orphans it.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_node_whose_launch_times_out_is_still_cancelled() {
            let dir = TempDir::new().unwrap();
            let mut config = test_config();
            config.controller.dispatch_timeout_secs = 1;
            let cm = test_cluster_with_config(&dir, config).await;

            let (fast_addr, fast_cancels) = spawn_mock_agent().await;
            let (slow_addr, slow_cancels) =
                spawn_mock_agent_with_delay(Duration::from_secs(30)).await;
            register_node_at(&cm, "n-fast", fast_addr);
            register_node_at(&cm, "n-slow", slow_addr);

            let nodes = vec!["n-fast".to_string(), "n-slow".to_string()];
            let spec = batch_spec("timeout-cancel", 2);
            let job_id = submit_and_wait(&cm, spec);
            let spec = cm.get_job(job_id).unwrap().spec;
            let per_node_allocs: HashMap<String, ResourceAllocations> = nodes
                .iter()
                .map(|n| (n.clone(), ResourceAllocations::with_scalar(1, 0)))
                .collect();
            let nodelist = nodes.join(",");

            let outcome = confirm_dispatch_on_nodes(
                cm.clone(),
                job_id,
                nodes,
                spec,
                Vec::new(),
                per_node_allocs,
                nodelist,
                1,
                1,
                false,
            )
            .await;

            assert!(
                !matches!(outcome, DispatchConfirmOutcome::Confirmed),
                "a node that never answered must not count as confirmed"
            );
            assert!(
                slow_cancels.load(Ordering::SeqCst) > 0,
                "the timed-out node received no cancel and would keep running the job"
            );
            assert!(
                fast_cancels.load(Ordering::SeqCst) > 0,
                "the confirmed node must still be cancelled when admission aborts"
            );
        }

        /// Counterpart to [`a_fast_dispatch_failure_does_not_earn_the_deadline_cooldown`]: with the
        /// reject cooldown off, only the deadline path can put the node on cooldown at all.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_node_that_burns_the_launch_deadline_is_held_for_it() {
            let dir = TempDir::new().unwrap();
            let mut config = test_config();
            config.controller.dispatch_reject_cooldown_secs = 0;
            config.controller.dispatch_timeout_secs = 1;
            let cm = test_cluster_with_config(&dir, config).await;

            let (slow_addr, _) = spawn_mock_agent_with_delay(Duration::from_secs(30)).await;
            register_node_at(&cm, "n-slow", slow_addr);

            let nodes = vec!["n-slow".to_string()];
            let spec = batch_spec("launch-deadline-cooldown", 1);
            let job_id = submit_and_wait(&cm, spec);
            let spec = cm.get_job(job_id).unwrap().spec;
            let per_node_allocs: HashMap<String, ResourceAllocations> = nodes
                .iter()
                .map(|n| (n.clone(), ResourceAllocations::with_scalar(1, 0)))
                .collect();
            let nodelist = nodes.join(",");

            let outcome = confirm_dispatch_on_nodes(
                cm.clone(),
                job_id,
                nodes,
                spec,
                Vec::new(),
                per_node_allocs,
                nodelist,
                1,
                1,
                false,
            )
            .await;

            assert!(!matches!(outcome, DispatchConfirmOutcome::Confirmed));
            assert!(
                cm.dispatch_cooldown_remaining("n-slow").is_some(),
                "a node that burned the whole deadline must not be re-picked on the next tick"
            );
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 16)]
        async fn confirm_dispatch_latency_tracks_the_slowest_node_not_the_node_count() {
            let dir = TempDir::new().unwrap();
            let cm = test_cluster(&dir).await;

            // A generous, deliberately-visible stand-in for a real agent's
            // launch pipeline (resource allocation, GPU device-injection
            // planning, process spawn) — real hardware is faster than this,
            // but the point is the shape of the curve (flat vs. linear in
            // node count), not the absolute number.
            const PER_NODE_LAUNCH_DELAY: Duration = Duration::from_millis(150);

            let two_nodes = measure_confirm_latency(&cm, 2, PER_NODE_LAUNCH_DELAY).await;
            let eight_nodes = measure_confirm_latency(&cm, 8, PER_NODE_LAUNCH_DELAY).await;
            let sixty_four_nodes = measure_confirm_latency(&cm, 64, PER_NODE_LAUNCH_DELAY).await;

            eprintln!(
                "confirm_dispatch_on_nodes latency — 2 nodes: {two_nodes:?}, \
                 8 nodes: {eight_nodes:?}, 64 nodes: {sixty_four_nodes:?} \
                 (synthetic per-node launch delay: {PER_NODE_LAUNCH_DELAY:?})"
            );

            // Lower bound only: proves per-node work wasn't skipped. Concurrency
            // (64 nodes near one node's delay) is left to the eprintln! above — a
            // wall-clock ceiling is flaky under CI load.
            assert!(two_nodes >= PER_NODE_LAUNCH_DELAY);
            assert!(eight_nodes >= PER_NODE_LAUNCH_DELAY);
            assert!(sixty_four_nodes >= PER_NODE_LAUNCH_DELAY);
        }

        // ── process_assignment: the glue `run()` awaits per assignment ──
        //
        // confirm_dispatch_pending_job above calls confirm_dispatch_on_nodes
        // directly, standing in for what `run()` used to fire off in the
        // background. These tests instead go through process_assignment
        // itself — the peer_addrs/tasks_per_node build, the dispatch_spec
        // decision (plain batch vs. srun-as-batch-fallback vs. pure
        // interactive), and start_job — the same call `run()` makes once per
        // assignment every cycle.

        fn register_k8s_node_at(cm: &ClusterManager, name: &str, addr: std::net::SocketAddr) {
            cm.register_node(
                name.into(),
                name.into(),
                ResourceSet {
                    cpus: 4,
                    memory_mb: 8000,
                    ..Default::default()
                },
                addr.ip().to_string(),
                addr.port(),
                String::new(),
                String::new(),
                NodeSource::Kubernetes {
                    namespace: "spur-test".into(),
                },
                HashMap::new(),
                Vec::new(),
                true,
            )
            .unwrap();
            let n = name.to_string();
            wait_for(&format!("node '{n}' registered"), || {
                cm.get_node(&n).is_some()
            });
        }

        fn assignment(
            job_id: spur_core::job::JobId,
            nodes: &[&str],
        ) -> spur_sched::traits::Assignment {
            let per_node_alloc: HashMap<String, ResourceAllocations> = nodes
                .iter()
                .map(|n| (n.to_string(), ResourceAllocations::with_scalar(1, 0)))
                .collect();
            spur_sched::traits::Assignment {
                job_id,
                nodes: nodes.iter().map(|n| n.to_string()).collect(),
                per_node_alloc,
                partition: None,
                memory_adjustment: None,
            }
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn process_assignment_starts_a_plain_batch_job() {
            use spur_core::job::JobState;

            let dir = TempDir::new().unwrap();
            let cm = test_cluster(&dir).await;
            let (addr, _) = spawn_mock_agent().await;
            register_node_at(&cm, "n1", addr);

            // An explicit --ntasks-per-node so this also covers the "user
            // supplied one" branch of the effective-tasks-per-node
            // computation, not just its num_tasks/num_nodes fallback.
            let mut spec = batch_spec("plain-batch", 1);
            spec.tasks_per_node = Some(2);
            let job_id = submit_and_wait(&cm, spec);
            let started = process_assignment(
                cm.clone(),
                assignment(job_id, &["n1"]),
                false,
                &OwnerGroups::none(),
            )
            .await;

            assert!(started, "a clean single-node batch dispatch must start");
            let job = cm.get_job(job_id).unwrap();
            assert_eq!(job.state, JobState::Running);
            assert_eq!(job.allocated_nodes, vec!["n1".to_string()]);
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn process_assignment_stamps_idle_fill_on_a_borrowed_dispatch() {
            use spur_core::job::JobState;

            let dir = TempDir::new().unwrap();
            let cm = test_cluster(&dir).await;
            let (addr, _) = spawn_mock_agent().await;
            register_node_at(&cm, "n1", addr);

            let job_id = submit_and_wait(&cm, batch_spec("borrowed-batch", 1));
            let started = process_assignment(
                cm.clone(),
                assignment(job_id, &["n1"]),
                true,
                &OwnerGroups::none(),
            )
            .await;

            assert!(started, "a clean single-node batch dispatch must start");
            let job = cm.get_job(job_id).unwrap();
            assert_eq!(job.state, JobState::Running);
            assert!(
                job.idle_fill,
                "reserve_placement/activate_job must thread `borrowed` through as idle_fill"
            );
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn process_assignment_starts_the_request_its_placement_was_planned_for() {
            let dir = TempDir::new().unwrap();
            let cm = test_cluster(&dir).await;
            let (addr, _) = spawn_mock_agent().await;
            cm.create_partition(spur_core::partition::Partition {
                name: "p".into(),
                nodes: "ALL".into(),
                def_mem_per_node: Some(4096),
                ..Default::default()
            })
            .unwrap();
            register_node_at(&cm, "n1", addr);
            let job_id = submit_and_wait(
                &cm,
                JobSpec {
                    partition: Some("p".into()),
                    ..batch_spec("planned-memory", 1)
                },
            );
            let partitions = cm.get_partitions();
            let mut planned = assignment(job_id, &["n1"]);
            planned.partition = Some("p".into());
            planned.memory_adjustment = spur_sched::partition_cap::planned_memory_adjustment(
                &cm.get_job(job_id).unwrap(),
                partitions.iter().find(|p| p.name == "p"),
            );

            let raise = spur_core::partition_limits::PartitionLimitsUpdate {
                def_mem_per_node: Some(Some(8192)),
                ..Default::default()
            };
            cm.update_partition(
                "p", None, None, None, None, None, None, None, false, None, None, None, None, None,
                None, None, None, None, None, raise, None,
            )
            .unwrap();
            assert!(process_assignment(cm.clone(), planned, false, &OwnerGroups::none()).await);

            let job = cm.get_job(job_id).unwrap();
            assert_eq!(job.spec.memory_per_node_mb, Some(4096));
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn process_assignment_returns_false_for_a_job_that_no_longer_exists() {
            let dir = TempDir::new().unwrap();
            let cm = test_cluster(&dir).await;

            // No submit_job call: this job_id was never assigned, standing in
            // for an assignment computed against a snapshot that's since gone
            // stale (e.g. the job was deleted/expired between scheduling and
            // this call).
            let started = process_assignment(
                cm.clone(),
                assignment(999, &["n1"]),
                false,
                &OwnerGroups::none(),
            )
            .await;

            assert!(!started);
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn process_assignment_aborts_a_plain_batch_job_when_confirmation_fails() {
            use spur_core::job::JobState;

            let dir = TempDir::new().unwrap();
            let cm = test_cluster(&dir).await;
            let bad_addr = unreachable_addr().await;
            register_node_at(&cm, "n1", bad_addr);

            let job_id = submit_and_wait(&cm, batch_spec("plain-batch-unreachable", 1));
            let started = process_assignment(
                cm.clone(),
                assignment(job_id, &["n1"]),
                false,
                &OwnerGroups::none(),
            )
            .await;

            assert!(
                !started,
                "a plain batch job must not start if its only node can't be reached"
            );
            assert_eq!(cm.get_job(job_id).unwrap().state, JobState::Pending);
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn process_assignment_requeues_srun_batch_fallback_without_a_script() {
            use spur_core::job::JobState;

            let dir = TempDir::new().unwrap();
            let cm = test_cluster(&dir).await;
            // Kubernetes-sourced, so srun_step_dispatch is false and this
            // takes the srun-as-batch-script-fallback branch, which requires
            // a script.
            let (addr, _) = spawn_mock_agent().await;
            register_k8s_node_at(&cm, "k1", addr);

            let mut spec = batch_spec("srun-no-script", 1);
            spec.srun_job = true;
            assert!(spec.script.is_none());
            let job_id = submit_and_wait(&cm, spec);

            let started = process_assignment(
                cm.clone(),
                assignment(job_id, &["k1"]),
                false,
                &OwnerGroups::none(),
            )
            .await;

            assert!(
                !started,
                "an srun batch fallback with no script must not start"
            );
            // requeue_job on a job that never left Pending is a no-op by
            // design (nothing to unwind), so the meaningful assertion is
            // that it never started, not a visible state change here.
            assert_eq!(cm.get_job(job_id).unwrap().state, JobState::Pending);
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn process_assignment_dispatches_srun_batch_fallback_with_a_script() {
            use spur_core::job::JobState;

            let dir = TempDir::new().unwrap();
            let cm = test_cluster(&dir).await;
            let (addr, _) = spawn_mock_agent().await;
            register_k8s_node_at(&cm, "k1", addr);

            let mut spec = batch_spec("srun-with-script", 1);
            spec.srun_job = true;
            spec.script = Some("#!/bin/bash\necho hi\n".into());
            let job_id = submit_and_wait(&cm, spec);

            let started = process_assignment(
                cm.clone(),
                assignment(job_id, &["k1"]),
                false,
                &OwnerGroups::none(),
            )
            .await;

            assert!(
                started,
                "an srun batch fallback with a script confirms and starts like a plain batch job"
            );
            let job = cm.get_job(job_id).unwrap();
            assert_eq!(job.state, JobState::Running);
            assert!(
                !job.srun_step_dispatch,
                "the batch-script fallback launches like sbatch, not a native srun step"
            );
        }

        // task_fanout: the agent-facing signal distinguishing a genuine sbatch
        // batch script (runs once per node, regardless of tasks_per_node or
        // mpi) from a standalone srun request routed through this same batch
        // dispatch path (the dispatched "script" is the literal command srun
        // was asked to run tasks_per_node times — real srun semantics).

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn process_assignment_dispatches_a_plain_batch_job_with_task_fanout_false() {
            let dir = TempDir::new().unwrap();
            let cm = test_cluster(&dir).await;
            let (addr, _, _, fanout_calls) = spawn_mock_agent_capturing_fanout(
                None,
                Duration::ZERO,
                Duration::ZERO,
                true,
                Duration::ZERO,
            )
            .await;
            register_node_at(&cm, "n1", addr);

            let mut spec = batch_spec("plain-batch-fanout", 1);
            spec.tasks_per_node = Some(4);
            let job_id = submit_and_wait(&cm, spec);
            let started = process_assignment(
                cm.clone(),
                assignment(job_id, &["n1"]),
                false,
                &OwnerGroups::none(),
            )
            .await;

            assert!(started, "a clean single-node batch dispatch must start");
            assert_eq!(
                *fanout_calls.lock().unwrap(),
                vec![false],
                "a genuine sbatch job must dispatch with task_fanout=false"
            );
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn process_assignment_dispatches_srun_batch_fallback_with_task_fanout_true() {
            let dir = TempDir::new().unwrap();
            let cm = test_cluster(&dir).await;
            let (addr, _, _, fanout_calls) = spawn_mock_agent_capturing_fanout(
                None,
                Duration::ZERO,
                Duration::ZERO,
                true,
                Duration::ZERO,
            )
            .await;
            register_k8s_node_at(&cm, "k1", addr);

            let mut spec = batch_spec("srun-fanout-with-script", 1);
            spec.srun_job = true;
            spec.tasks_per_node = Some(4);
            spec.script = Some("#!/bin/bash\necho hi\n".into());
            let job_id = submit_and_wait(&cm, spec);
            let started = process_assignment(
                cm.clone(),
                assignment(job_id, &["k1"]),
                false,
                &OwnerGroups::none(),
            )
            .await;

            assert!(
                started,
                "an srun batch fallback with a script confirms and starts like a plain batch job"
            );
            assert_eq!(
                *fanout_calls.lock().unwrap(),
                vec![true],
                "the srun-as-batch-fallback path must dispatch with task_fanout=true"
            );
        }

        fn cluster_jobs_config() -> SlurmConfig {
            let mut config = test_config();
            config.cluster.enabled = true;
            config
        }

        fn cluster_job_spec(name: &str, owner: &str) -> JobSpec {
            JobSpec {
                user: owner.into(),
                exclusive: true,
                k8s: Some(spur_core::k8s_job::K8sJobSpec {
                    name: name.into(),
                    distro: spur_core::k8s_job::K8sDistro::K0s,
                    control_plane: 1,
                    submit_grant_unverifiable: false,
                }),
                ..batch_spec(name, 1)
            }
        }

        fn cluster_capable() -> Vec<String> {
            vec![spur_core::node::CAP_K8S_JOB_CLUSTER.to_string()]
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn job_start_fails_when_owner_is_no_longer_an_operator() {
            use spur_core::job::JobState;

            let dir = TempDir::new().unwrap();
            let mut config = cluster_jobs_config();
            config.auth.cluster_admins = vec!["erin".into()];
            let cm = test_cluster_with_config(&dir, config).await;
            let (addr, _) = spawn_mock_agent().await;
            register_node_with_capabilities(&cm, "n1", addr, cluster_capable());
            cm.association_cache()
                .insert_admin_level("alice", "Operator");

            let revoked = submit_and_wait(&cm, cluster_job_spec("revoked", "alice"));
            cm.association_cache().insert_admin_level("alice", "None");
            assert!(
                !process_assignment(
                    cm.clone(),
                    assignment(revoked, &["n1"]),
                    false,
                    &OwnerGroups::none()
                )
                .await,
                "the loaded accounting cache no longer grants the owner an operator level"
            );
            wait_for("cluster job cancelled", || {
                cm.get_job(revoked)
                    .is_some_and(|j| j.state == JobState::Cancelled)
            });
            let job = cm.get_job(revoked).unwrap();
            assert!(
                job.state_reason().contains("no longer permitted"),
                "{}",
                job.state_reason()
            );
            assert!(!job.holds_a_placement());

            for owner in ["root", "erin"] {
                let id = submit_and_wait(&cm, cluster_job_spec(&format!("ok-{owner}"), owner));
                assert!(
                    process_assignment(
                        cm.clone(),
                        assignment(id, &["n1"]),
                        false,
                        &OwnerGroups::none()
                    )
                    .await
                );
                cm.cancel_job_as_system(id).unwrap();
            }
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_cluster_job_starts_for_a_cached_operator() {
            let dir = TempDir::new().unwrap();
            let cm = test_cluster_with_config(&dir, cluster_jobs_config()).await;
            let (addr, _) = spawn_mock_agent().await;
            register_node_with_capabilities(&cm, "n1", addr, cluster_capable());
            cm.association_cache()
                .insert_admin_level("olga", "Operator");

            let id = submit_and_wait(&cm, cluster_job_spec("op", "olga"));
            assert!(
                process_assignment(
                    cm.clone(),
                    assignment(id, &["n1"]),
                    false,
                    &OwnerGroups::none()
                )
                .await
            );
            assert!(cm.get_job(id).unwrap().holds_a_placement());
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn the_start_gate_keeps_the_timeout_the_controller_booted_with() {
            let dir = TempDir::new().unwrap();
            let cm = test_cluster_with_config(&dir, cluster_jobs_config()).await;
            let booted = cm.config().cluster.k8s_provisioning_timeout_secs;
            let (addr, launches, _) = spawn_mock_agent_counting_starts().await;
            register_node_with_capabilities(&cm, "n1", addr, cluster_capable());
            cm.association_cache()
                .insert_admin_level("olga", "Operator");
            let mut lowered = (*cm.config()).clone();
            lowered.cluster.k8s_provisioning_timeout_secs = 1;
            cm.replace_config_for_test(lowered);

            let id = submit_and_wait(&cm, cluster_job_spec("dev", "olga"));
            assert!(
                process_assignment(
                    cm.clone(),
                    assignment(id, &["n1"]),
                    false,
                    &OwnerGroups::none()
                )
                .await
            );

            let launches = launches.lock().unwrap();
            assert_eq!(
                launches[0].start_gate_timeout_secs as u64,
                booted + crate::k8s_job_lifecycle::START_GATE_SLACK_SECS
            );
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_cluster_job_is_not_released_at_dispatch() {
            use spur_core::job::JobState;

            let dir = TempDir::new().unwrap();
            let cm = test_cluster_with_config(&dir, cluster_jobs_config()).await;
            let (addr, launches, starts) = spawn_mock_agent_counting_starts().await;
            register_node_with_capabilities(&cm, "n1", addr, cluster_capable());
            cm.association_cache()
                .insert_admin_level("olga", "Operator");

            let mut spec = cluster_job_spec("dev", "olga");
            spec.environment
                .insert("KUBECONFIG".into(), "/tmp/mine".into());
            let id = submit_and_wait(&cm, spec);
            assert!(
                process_assignment(
                    cm.clone(),
                    assignment(id, &["n1"]),
                    false,
                    &OwnerGroups::none()
                )
                .await
            );

            let job = cm.get_job(id).unwrap();
            assert_eq!(job.state, JobState::Running);
            assert_eq!(starts.load(Ordering::SeqCst), 0);
            assert_eq!(
                job.spec.environment.get("KUBECONFIG").map(String::as_str),
                Some("/tmp/mine"),
                "the stored spec keeps the user's value"
            );
            let launches = launches.lock().unwrap();
            assert_eq!(launches.len(), 1);
            let request = &launches[0];
            assert_eq!(
                request.start_gate_timeout_secs as u64,
                cm.config().cluster.k8s_provisioning_timeout_secs
                    + crate::k8s_job_lifecycle::START_GATE_SLACK_SECS
            );
            let env = &request.spec.as_ref().unwrap().environment;
            assert_eq!(env["KUBECONFIG"], format!("/run/spur/k8s/{id}/kubeconfig"));
            assert_eq!(env["SPUR_K8S_NAME"], "dev");
            assert!(env["SPUR_K8S_API"].starts_with("https://"));
            assert!(env["SPUR_K8S_API"].ends_with(":6443"));
            let k8s = job.spec.k8s.as_ref().unwrap();
            let planned = crate::k8s_job_lifecycle::planned_api_host(&cm, k8s, &["n1".into()]);
            assert_eq!(
                env["SPUR_K8S_API"],
                crate::k8s_job_lifecycle::api_endpoint(&planned)
            );
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn an_ordinary_job_is_released_at_dispatch_as_before() {
            use spur_core::job::JobState;

            let dir = TempDir::new().unwrap();
            let cm = test_cluster(&dir).await;
            let (addr, launches, starts) = spawn_mock_agent_counting_starts().await;
            register_node_at(&cm, "n1", addr);

            let id = submit_and_wait(&cm, batch_spec("plain", 1));
            assert!(
                process_assignment(
                    cm.clone(),
                    assignment(id, &["n1"]),
                    false,
                    &OwnerGroups::none()
                )
                .await
            );

            assert_eq!(cm.get_job(id).unwrap().state, JobState::Running);
            assert_eq!(starts.load(Ordering::SeqCst), 1);
            let launches = launches.lock().unwrap();
            assert_eq!(launches[0].start_gate_timeout_secs, 0);
            assert!(launches[0].spec.as_ref().unwrap().environment.is_empty());
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_cluster_job_waits_while_the_accounting_cache_is_cold() {
            use spur_core::job::{JobState, PendingReason};

            let dir = TempDir::new().unwrap();
            let mut config = cluster_jobs_config();
            config.accounting.database_url = "postgres://unused".into();
            let cm = test_cluster_with_config(&dir, config).await;
            let (addr, launches) = spawn_mock_agent_capturing_launches().await;
            register_node_with_capabilities(&cm, "n1", addr, cluster_capable());
            assert!(!cm.association_cache().is_loaded());

            let id = submit_and_wait(&cm, cluster_job_spec("cold", "olga"));
            assert!(
                !process_assignment(
                    cm.clone(),
                    assignment(id, &["n1"]),
                    false,
                    &OwnerGroups::none()
                )
                .await
            );
            wait_for("back-off applied", || {
                cm.get_job(id)
                    .is_some_and(|j| j.pending_reason == PendingReason::JobLaunchFailure)
            });
            let job = cm.get_job(id).unwrap();
            assert_eq!(job.state, JobState::Pending);
            assert!(!job.holds_a_placement());
            assert!(
                job.state_reason().contains("waiting to check"),
                "{}",
                job.state_reason()
            );
            assert!(launches.lock().unwrap().is_empty());
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_group_lookup_that_does_not_answer_is_undetermined() {
            use crate::k8s_submit::K8sStartRefusal;

            let dir = TempDir::new().unwrap();
            let mut config = cluster_jobs_config();
            config.auth.operator_groups = vec!["ops".into()];
            let cm = test_cluster_with_config(&dir, config).await;
            let spec = cluster_job_spec("hung", "gina");
            let owner_groups = OwnerGroups::from_answers([(
                "gina".to_string(),
                Err("the group lookup did not answer in time".to_string()),
            )]);
            assert!(matches!(
                cluster_job_start_refusal(&cm, &spec, &[], &owner_groups),
                Some(K8sStartRefusal::OwnerUndetermined(_))
            ));
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn an_undetermined_owner_never_spends_the_requeue_budget() {
            use spur_core::job::{JobState, PendingReason};

            let dir = TempDir::new().unwrap();
            let mut config = cluster_jobs_config();
            config.accounting.database_url = "postgres://unused".into();
            let cm = test_cluster_with_config(&dir, config).await;
            let (addr, _) = spawn_mock_agent().await;
            register_node_with_capabilities(&cm, "n1", addr, cluster_capable());

            let id = submit_and_wait(&cm, cluster_job_spec("patient", "olga"));
            let refusals = crate::cluster::MAX_SPARED_DISPATCHES + 4;
            for attempt in 1..=refusals {
                assert!(
                    !process_assignment(
                        cm.clone(),
                        assignment(id, &["n1"]),
                        false,
                        &OwnerGroups::none()
                    )
                    .await
                );
                wait_for("deferral recorded", || {
                    cm.get_job(id).is_some_and(|j| j.run_attempt >= attempt)
                });
            }
            let job = cm.get_job(id).unwrap();
            assert_eq!(job.state, JobState::Pending);
            assert_eq!(job.requeue_count, 0);
            assert_eq!(job.pending_reason, PendingReason::JobLaunchFailure);
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_cluster_job_starts_for_a_group_based_operator() {
            use crate::k8s_submit::K8sStartRefusal;

            let dir = TempDir::new().unwrap();
            let mut config = cluster_jobs_config();
            config.auth.operator_groups = vec!["ops".into()];
            let cm = test_cluster_with_config(&dir, config).await;
            let spec = cluster_job_spec("grp", "gina");
            let refusal = |answer: Result<Vec<String>, String>| {
                let owner_groups = OwnerGroups::from_answers([("gina".to_string(), answer)]);
                cluster_job_start_refusal(&cm, &spec, &[], &owner_groups)
            };

            assert_eq!(refusal(Ok(vec!["ops".into()])), None);
            assert!(matches!(
                refusal(Ok(vec!["users".into()])),
                Some(K8sStartRefusal::OwnerNotPermitted(_))
            ));
            assert!(matches!(
                refusal(Err("nss unreachable".into())),
                Some(K8sStartRefusal::OwnerUndetermined(_))
            ));
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_cluster_job_is_not_started_when_the_feature_is_off() {
            use crate::k8s_submit::K8sStartRefusal;
            use spur_core::job::JobState;

            let dir = TempDir::new().unwrap();
            let mut config = test_config();
            config.cluster.enabled = false;
            let cm = test_cluster_with_config(&dir, config).await;
            let (addr, launches) = spawn_mock_agent_capturing_launches().await;
            register_node_with_capabilities(&cm, "n1", addr, cluster_capable());

            // A controller that never accepted the job, e.g. one reached by a failover.
            let id = 50;
            let spec = cluster_job_spec("off", "root");
            crate::raft::StateMachineApply::apply_operation(
                &*cm,
                &spur_core::wal::WalOperation::JobSubmit {
                    job_id: id,
                    spec: Box::new(spec.clone()),
                },
            );
            assert!(matches!(
                cluster_job_start_refusal(&cm, &spec, &[], &OwnerGroups::none()),
                Some(K8sStartRefusal::FeatureOff(_))
            ));

            assert!(
                !process_assignment(
                    cm.clone(),
                    assignment(id, &["n1"]),
                    false,
                    &OwnerGroups::none()
                )
                .await
            );
            wait_for("job cancelled", || {
                cm.get_job(id)
                    .is_some_and(|j| j.state == JobState::Cancelled)
            });
            assert!(launches.lock().unwrap().is_empty());

            let ordinary = submit_and_wait(&cm, batch_spec("ordinary", 1));
            assert!(
                process_assignment(
                    cm.clone(),
                    assignment(ordinary, &["n1"]),
                    false,
                    &OwnerGroups::none()
                )
                .await
            );
        }

        const TEST_DEADLINE: Duration = Duration::from_secs(60);

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_lookup_that_never_completes_is_an_error_at_the_deadline() {
            let lookup = |_user: String| std::future::pending::<Result<Vec<String>, String>>();

            let groups = resolve_owner_groups(owners(&["stuck"]), lookup, Duration::ZERO).await;

            assert!(groups.for_owner("stuck").is_err());
        }

        fn owners(names: &[&str]) -> BTreeSet<String> {
            names.iter().map(|n| n.to_string()).collect()
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn owner_lookups_of_one_pass_run_at_the_same_time() {
            let barrier = Arc::new(tokio::sync::Barrier::new(3));
            let lookup = move |_user: String| {
                let barrier = barrier.clone();
                async move {
                    barrier.wait().await;
                    Ok(vec!["ops".to_string()])
                }
            };

            let groups =
                resolve_owner_groups(owners(&["amy", "bob", "cy"]), lookup, TEST_DEADLINE).await;

            for user in ["amy", "bob", "cy"] {
                assert_eq!(
                    groups.for_owner(user),
                    Ok(vec!["ops".to_string()]),
                    "{user}"
                );
            }
        }

        fn jobs_and_assignments(
            specs: Vec<JobSpec>,
        ) -> (
            Vec<spur_core::job::Job>,
            Vec<spur_sched::traits::Assignment>,
        ) {
            let jobs: Vec<_> = specs
                .into_iter()
                .zip(1u32..)
                .map(|(spec, id)| spur_core::job::Job::new(id, spec))
                .collect();
            let assignments = jobs.iter().map(|j| assignment(j.job_id, &["n1"])).collect();
            (jobs, assignments)
        }

        #[test]
        fn one_owner_is_collected_per_distinct_cluster_job_owner() {
            let mut auth = cluster_jobs_config().auth;
            auth.operator_groups = vec!["ops".into()];
            let (jobs, assignments) = jobs_and_assignments(vec![
                cluster_job_spec("one", "amy"),
                cluster_job_spec("two", "amy"),
                cluster_job_spec("three", "bob"),
                batch_spec("plain", 1),
            ]);

            let wanted = cluster_job_owners(&auth, &jobs, &assignments);
            assert_eq!(wanted, owners(&["amy", "bob"]));
            assert!(cluster_job_owners(&auth, &jobs, &assignments[3..]).is_empty());
            assert_eq!(
                cluster_job_owners(&auth, &jobs, &assignments[..1]),
                owners(&["amy"]),
                "only assigned jobs contribute"
            );

            auth.operator_groups = Vec::new();
            auth.admin_groups = Vec::new();
            assert!(cluster_job_owners(&auth, &jobs, &assignments).is_empty());
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn each_distinct_owner_is_looked_up_once() {
            let calls: Arc<std::sync::Mutex<HashMap<String, u32>>> = Arc::default();
            let counted = calls.clone();
            let lookup = move |user: String| {
                *counted.lock().unwrap().entry(user).or_default() += 1;
                std::future::ready(Ok(Vec::new()))
            };
            resolve_owner_groups(owners(&["amy", "bob"]), lookup, TEST_DEADLINE).await;
            let calls = calls.lock().unwrap();
            assert_eq!(calls.len(), 2);
            assert!(calls.values().all(|&n| n == 1), "{calls:?}");
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn an_owner_whose_grant_stands_is_not_looked_up_and_still_starts() {
            let mut cases = Vec::new();
            let mut unverifiable = cluster_job_spec("unverifiable", "olga");
            if let Some(k8s) = unverifiable.k8s.as_mut() {
                k8s.submit_grant_unverifiable = true;
            }
            cases.push((cluster_jobs_config(), unverifiable));
            cases.push((cluster_jobs_config(), cluster_job_spec("root", "root")));
            let mut disabled = cluster_jobs_config();
            disabled.auth.mode = spur_core::config::AuthMode::Disabled;
            cases.push((disabled, cluster_job_spec("disabled", "olga")));

            for (mut config, spec) in cases {
                config.auth.operator_groups = vec!["ops".into()];
                let name = spec
                    .k8s
                    .as_ref()
                    .map(|k| k.name.clone())
                    .unwrap_or_default();
                let (jobs, assignments) = jobs_and_assignments(vec![spec.clone()]);
                assert!(
                    cluster_job_owners(&config.auth, &jobs, &assignments).is_empty(),
                    "{name}"
                );

                let dir = TempDir::new().unwrap();
                let cm = test_cluster_with_config(&dir, config).await;
                assert_eq!(
                    cluster_job_start_refusal(&cm, &spec, &[], &OwnerGroups::none()),
                    None,
                    "{name}"
                );
            }
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn no_owners_spawn_no_lookup() {
            let lookup = |_user: String| async {
                panic!("no owner was asked for");
                #[allow(unreachable_code)]
                Ok(Vec::new())
            };
            let groups = resolve_owner_groups(BTreeSet::new(), lookup, TEST_DEADLINE).await;
            assert!(groups.for_owner("amy").is_err());
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_panicking_lookup_fails_only_its_owner() {
            let lookup = |user: String| async move {
                if user == "bad" {
                    panic!("nss crashed");
                }
                Ok(vec!["ops".to_string()])
            };

            let groups =
                resolve_owner_groups(owners(&["bad", "good"]), lookup, TEST_DEADLINE).await;

            assert!(groups.for_owner("bad").is_err());
            assert_eq!(groups.for_owner("good"), Ok(vec!["ops".to_string()]));
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn owner_answers_fail_closed_when_absent_or_stale() {
            use crate::k8s_submit::K8sStartRefusal;

            let read_at = Instant::now();
            let groups = OwnerGroups::from_answers_at(
                [("gina".to_string(), Ok(vec!["ops".to_string()]))],
                read_at,
            );
            assert_eq!(
                groups.for_owner_at("gina", read_at + OWNER_GROUPS_MAX_AGE),
                Ok(vec!["ops".to_string()])
            );
            assert!(groups.for_owner_at("someone-else", read_at).is_err());
            let later = read_at + OWNER_GROUPS_MAX_AGE + Duration::from_secs(1);
            assert!(groups.for_owner_at("gina", later).is_err());

            let dir = TempDir::new().unwrap();
            let mut config = cluster_jobs_config();
            config.auth.operator_groups = vec!["ops".into()];
            let cm = test_cluster_with_config(&dir, config).await;
            let spec = cluster_job_spec("late", "gina");
            assert!(matches!(
                cluster_job_start_refusal(&cm, &spec, &[], &OwnerGroups::none()),
                Some(K8sStartRefusal::OwnerUndetermined(_))
            ));
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_cluster_job_starts_or_waits_on_the_pass_answer() {
            use spur_core::job::JobState;

            let dir = TempDir::new().unwrap();
            let mut config = cluster_jobs_config();
            config.auth.operator_groups = vec!["ops".into()];
            let cm = test_cluster_with_config(&dir, config).await;
            let (addr, _) = spawn_mock_agent().await;
            register_node_with_capabilities(&cm, "n1", addr, cluster_capable());

            let waiting = submit_and_wait(&cm, cluster_job_spec("waits", "wendy"));
            let unreadable = OwnerGroups::from_answers([("wendy".to_string(), Err("down".into()))]);
            assert!(
                !process_assignment(cm.clone(), assignment(waiting, &["n1"]), false, &unreadable)
                    .await
            );
            wait_for("deferral recorded", || {
                cm.get_job(waiting).is_some_and(|j| j.run_attempt >= 1)
            });
            let job = cm.get_job(waiting).unwrap();
            assert_eq!(job.state, JobState::Pending);
            assert_eq!(job.requeue_count, 0);

            let starting = submit_and_wait(&cm, cluster_job_spec("starts", "olga"));
            let permitted =
                OwnerGroups::from_answers([("olga".to_string(), Ok(vec!["ops".to_string()]))]);
            assert!(
                process_assignment(cm.clone(), assignment(starting, &["n1"]), false, &permitted)
                    .await
            );
            assert_eq!(cm.get_job(starting).unwrap().state, JobState::Running);
        }

        struct PassRun {
            started: u64,
            lookups: HashMap<String, u32>,
            leader_checks: u32,
        }

        async fn run_start_assignments(
            cm: &Arc<ClusterManager>,
            ids: &[spur_core::job::JobId],
            answer: Result<Vec<String>, String>,
            leader: bool,
        ) -> PassRun {
            let pending: Vec<_> = ids.iter().filter_map(|id| cm.get_job(*id)).collect();
            let assignments: Vec<_> = ids
                .iter()
                .zip(["n1", "n2", "n3"])
                .map(|(id, node)| assignment(*id, &[node]))
                .collect();
            let borrowers = HashSet::new();
            let placement = Placement {
                pending: &pending,
                assignments: &assignments,
                borrowers: &borrowers,
            };
            let lookups: Arc<std::sync::Mutex<HashMap<String, u32>>> = Arc::default();
            let counted = lookups.clone();
            let lookup = move |user: String| {
                *counted.lock().unwrap().entry(user).or_default() += 1;
                std::future::ready(answer.clone())
            };
            let checks = Arc::new(std::sync::atomic::AtomicU32::new(0));
            let counted_checks = checks.clone();
            let still_leader = move || {
                counted_checks.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                std::future::ready(leader)
            };

            let started = start_assignments(
                cm,
                &placement,
                lookup,
                TEST_DEADLINE,
                still_leader,
                &ProgressMark::default(),
            )
            .await;
            let lookups = lookups.lock().unwrap().clone();
            PassRun {
                started,
                lookups,
                leader_checks: checks.load(std::sync::atomic::Ordering::SeqCst),
            }
        }

        async fn pass_cluster(dir: &TempDir) -> Arc<ClusterManager> {
            let mut config = cluster_jobs_config();
            config.auth.operator_groups = vec!["ops".into()];
            let cm = test_cluster_with_config(dir, config).await;
            let (addr, _) = spawn_mock_agent().await;
            for node in ["n1", "n2", "n3"] {
                register_node_with_capabilities(&cm, node, addr, cluster_capable());
            }
            cm
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_pass_looks_each_owner_up_once_and_starts_every_job() {
            let dir = TempDir::new().unwrap();
            let cm = pass_cluster(&dir).await;
            let first = submit_and_wait(&cm, cluster_job_spec("one", "amy"));
            let second = submit_and_wait(&cm, cluster_job_spec("two", "amy"));
            let ordinary = submit_and_wait(&cm, batch_spec("plain", 1));

            let run = run_start_assignments(
                &cm,
                &[first, second, ordinary],
                Ok(vec!["ops".to_string()]),
                true,
            )
            .await;

            assert_eq!(run.started, 3);
            assert_eq!(run.lookups, HashMap::from([("amy".to_string(), 1)]));
            assert_eq!(run.leader_checks, 1, "one re-check after the lookups");
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn an_unreadable_owner_makes_only_its_job_wait() {
            use spur_core::job::JobState;

            let dir = TempDir::new().unwrap();
            let cm = pass_cluster(&dir).await;
            let cluster_job = submit_and_wait(&cm, cluster_job_spec("one", "amy"));
            let ordinary = submit_and_wait(&cm, batch_spec("plain", 1));

            let run =
                run_start_assignments(&cm, &[cluster_job, ordinary], Err("nss down".into()), true)
                    .await;

            assert_eq!(run.started, 1);
            wait_for("deferral recorded", || {
                cm.get_job(cluster_job).is_some_and(|j| j.run_attempt >= 1)
            });
            let waiting = cm.get_job(cluster_job).unwrap();
            assert_eq!(waiting.state, JobState::Pending);
            assert_eq!(waiting.requeue_count, 0);
            assert_eq!(cm.get_job(ordinary).unwrap().state, JobState::Running);
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_pass_starts_nothing_when_leadership_is_lost_during_the_lookups() {
            use spur_core::job::JobState;

            let dir = TempDir::new().unwrap();
            let cm = pass_cluster(&dir).await;
            let cluster_job = submit_and_wait(&cm, cluster_job_spec("one", "amy"));
            let ordinary = submit_and_wait(&cm, batch_spec("plain", 1));

            let run = run_start_assignments(
                &cm,
                &[cluster_job, ordinary],
                Ok(vec!["ops".to_string()]),
                false,
            )
            .await;

            assert_eq!(run.started, 0);
            assert_eq!(run.leader_checks, 1);
            for id in [cluster_job, ordinary] {
                let job = cm.get_job(id).unwrap();
                assert_eq!(job.state, JobState::Pending);
                assert_eq!(job.run_attempt, 0);
                assert!(!job.holds_a_placement());
            }
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_pass_without_cluster_jobs_neither_looks_up_nor_checks_leadership() {
            let dir = TempDir::new().unwrap();
            let cm = pass_cluster(&dir).await;
            let ordinary = submit_and_wait(&cm, batch_spec("plain", 1));

            let run = run_start_assignments(&cm, &[ordinary], Ok(Vec::new()), true).await;

            assert_eq!(run.started, 1);
            assert!(run.lookups.is_empty());
            assert_eq!(run.leader_checks, 0);
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_cluster_job_is_not_started_on_an_agent_without_the_capability() {
            use spur_core::job::{JobState, PendingReason};

            let dir = TempDir::new().unwrap();
            let cm = test_cluster_with_config(&dir, cluster_jobs_config()).await;
            let (old, old_launches) = spawn_mock_agent_capturing_launches().await;
            let (current, _) = spawn_mock_agent_capturing_launches().await;
            register_node_with_capabilities(&cm, "n1", old, Vec::new());
            register_node_with_capabilities(&cm, "n2", current, cluster_capable());

            let id = submit_and_wait(&cm, cluster_job_spec("needs-agent", "root"));
            assert!(
                !process_assignment(
                    cm.clone(),
                    assignment(id, &["n1", "n2"]),
                    false,
                    &OwnerGroups::none()
                )
                .await
            );
            wait_for("back-off applied", || {
                cm.get_job(id)
                    .is_some_and(|j| j.pending_reason == PendingReason::JobLaunchFailure)
            });
            let job = cm.get_job(id).unwrap();
            assert_eq!(job.state, JobState::Pending);
            assert!(!job.holds_a_placement());
            assert!(
                job.state_reason().contains(
                    "the spurd on n1 does not support Kubernetes cluster jobs: \
                     it must be a version that supports them and run as root"
                ),
                "{}",
                job.state_reason()
            );
            assert!(old_launches.lock().unwrap().is_empty());

            let ordinary = submit_and_wait(&cm, batch_spec("ordinary", 1));
            assert!(
                process_assignment(
                    cm.clone(),
                    assignment(ordinary, &["n1"]),
                    false,
                    &OwnerGroups::none()
                )
                .await
            );
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_cluster_job_on_unsupported_agents_never_spends_the_requeue_budget() {
            use spur_core::job::{JobState, PendingReason};

            let dir = TempDir::new().unwrap();
            let cm = test_cluster_with_config(&dir, cluster_jobs_config()).await;
            let (old, _) = spawn_mock_agent().await;
            register_node_with_capabilities(&cm, "n1", old, Vec::new());

            let id = submit_and_wait(&cm, cluster_job_spec("needs-agent", "root"));
            let refusals = crate::cluster::MAX_SPARED_DISPATCHES
                + cm.config().controller.max_batch_requeue
                + 3;
            for attempt in 1..=refusals {
                assert!(
                    !process_assignment(
                        cm.clone(),
                        assignment(id, &["n1"]),
                        false,
                        &OwnerGroups::none()
                    )
                    .await
                );
                wait_for("deferral recorded", || {
                    cm.get_job(id).is_some_and(|j| j.run_attempt >= attempt)
                });
            }
            let job = cm.get_job(id).unwrap();
            assert_eq!(job.state, JobState::Pending);
            assert_eq!(job.requeue_count, 0);
            assert_eq!(job.pending_reason, PendingReason::JobLaunchFailure);
            assert!(
                job.state_reason()
                    .contains("the spurd on n1 does not support"),
                "{}",
                job.state_reason()
            );
        }

        fn placement_capable() -> Vec<String> {
            vec![spur_core::node::CAP_SCRIPT_PLACEMENT.to_string()]
        }

        fn runner_spec(name: &str, num_nodes: u32) -> JobSpec {
            let mut spec = batch_spec(name, num_nodes);
            spec.script = Some("#!/bin/bash\n./runner.sh\n".into());
            spec
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn process_assignment_tells_every_agent_the_resolved_placement() {
            use spur_core::script_placement::{ResolvedPlacement, ScriptPlacement};

            let dir = TempDir::new().unwrap();
            let cm = test_cluster(&dir).await;
            let (a1, launches1) = spawn_mock_agent_capturing_launches().await;
            let (a2, launches2) = spawn_mock_agent_capturing_launches().await;
            register_node_with_capabilities(&cm, "n1", a1, placement_capable());
            register_node_with_capabilities(&cm, "n2", a2, placement_capable());

            let mut spec = runner_spec("runner", 2);
            spec.script_placement = Some(ScriptPlacement::BatchHost);
            let job_id = submit_and_wait(&cm, spec);

            assert!(
                process_assignment(
                    cm.clone(),
                    assignment(job_id, &["n1", "n2"]),
                    false,
                    &OwnerGroups::none()
                )
                .await
            );
            for launches in [launches1, launches2] {
                let launches = launches.lock().unwrap();
                assert_eq!(launches.len(), 1);
                assert_eq!(launches[0].script_placement, "batch-host");
                assert_eq!(
                    launches[0].spec.as_ref().unwrap().script_placement,
                    "batch-host"
                );
            }
            assert_eq!(
                cm.get_job(job_id).unwrap().resolved_placement,
                Some(ResolvedPlacement::BatchHost)
            );
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn process_assignment_applies_the_cluster_default_to_an_unset_placement() {
            use spur_core::script_placement::{ResolvedPlacement, ScriptPlacement};

            let dir = TempDir::new().unwrap();
            let mut config = test_config();
            config.controller.script_placement = ScriptPlacement::BatchHost;
            let cm = test_cluster_with_config(&dir, config).await;
            let (addr, launches) = spawn_mock_agent_capturing_launches().await;
            register_node_with_capabilities(&cm, "n1", addr, placement_capable());

            let job_id = submit_and_wait(&cm, runner_spec("defaulted", 1));

            assert!(
                process_assignment(
                    cm.clone(),
                    assignment(job_id, &["n1"]),
                    false,
                    &OwnerGroups::none()
                )
                .await
            );
            assert_eq!(launches.lock().unwrap()[0].script_placement, "batch-host");
            let job = cm.get_job(job_id).unwrap();
            assert_eq!(job.spec.script_placement, None, "kept as submitted");
            assert_eq!(job.resolved_placement, Some(ResolvedPlacement::BatchHost));
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn process_assignment_holds_a_batch_job_placed_on_k8s_agents() {
            use spur_core::job::{JobState, PendingReason};

            let dir = TempDir::new().unwrap();
            let cm = test_cluster(&dir).await;
            let (k1, launches1) = spawn_mock_agent_capturing_launches().await;
            let (k2, launches2) = spawn_mock_agent_capturing_launches().await;
            register_k8s_node_at(&cm, "k1", k1);
            register_k8s_node_at(&cm, "k2", k2);

            let job_id = submit_and_wait(&cm, runner_spec("k8s-runner", 2));

            assert!(
                !process_assignment(
                    cm.clone(),
                    assignment(job_id, &["k1", "k2"]),
                    false,
                    &OwnerGroups::none()
                )
                .await
            );
            wait_for("hold applied", || {
                cm.get_job(job_id).is_some_and(|j| j.priority == 0)
            });
            let job = cm.get_job(job_id).unwrap();
            assert_eq!(job.state, JobState::Pending);
            assert_eq!(job.pending_reason, PendingReason::Held);
            assert!(
                job.state_reason().contains("K8s virtual agents"),
                "{}",
                job.state_reason()
            );
            assert!(!job.holds_a_placement());
            assert!(launches1.lock().unwrap().is_empty());
            assert!(launches2.lock().unwrap().is_empty());
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn process_assignment_backs_off_a_placement_an_old_agent_would_get_wrong() {
            use spur_core::job::PendingReason;
            use spur_core::script_placement::ScriptPlacement;

            let dir = TempDir::new().unwrap();
            let cm = test_cluster(&dir).await;
            let (a1, launches1) = spawn_mock_agent_capturing_launches().await;
            let (a2, launches2) = spawn_mock_agent_capturing_launches().await;
            register_node_with_capabilities(&cm, "n1", a1, placement_capable());
            register_node_at(&cm, "n2", a2);

            let mut spec = runner_spec("old-agent", 2);
            spec.script_placement = Some(ScriptPlacement::BatchHost);
            let job_id = submit_and_wait(&cm, spec);

            let spared = crate::cluster::MAX_SPARED_DISPATCHES;
            for refusal in 1..=spared + 1 {
                assert!(
                    !process_assignment(
                        cm.clone(),
                        assignment(job_id, &["n1", "n2"]),
                        false,
                        &OwnerGroups::none()
                    )
                    .await
                );
                wait_for("backoff applied", || {
                    cm.get_job(job_id).is_some_and(|j| j.run_attempt == refusal)
                });
                assert_eq!(
                    cm.get_job(job_id).unwrap().requeue_count,
                    u32::from(refusal > spared),
                    "only a refusal past the spared ones charges the budget (refusal {refusal})"
                );
            }
            let job = cm.get_job(job_id).unwrap();
            assert_eq!(job.pending_reason, PendingReason::JobLaunchFailure);
            let reason = job.state_reason();
            assert!(reason.contains("n2") && !reason.contains("n1"), "{reason}");
            assert!(launches1.lock().unwrap().is_empty());
            assert!(launches2.lock().unwrap().is_empty());
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_tmpfs_job_placed_on_an_old_agent_is_backed_off_then_held() {
            use spur_core::job::PendingReason;

            let dir = TempDir::new().unwrap();
            let cm = test_cluster(&dir).await;
            let (old, old_launches) = spawn_mock_agent_capturing_launches().await;
            let (new, new_launches) = spawn_mock_agent_capturing_launches().await;
            register_node_with_capabilities(&cm, "n1", old, placement_capable());
            let mut tmpfs_capable = placement_capable();
            tmpfs_capable.push(spur_core::node::CAP_CONTAINER_TMPFS.to_string());
            register_node_with_capabilities(&cm, "n2", new, tmpfs_capable);
            let tmpfs_job = |name: &str| {
                let mut spec = runner_spec(name, 1);
                spec.container_mounts = vec!["tmpfs:/cache:size=64M".into()];
                submit_and_wait(&cm, spec)
            };

            let job_id = tmpfs_job("tmpfs-on-old-agent");
            let retries =
                crate::cluster::MAX_SPARED_DISPATCHES + cm.config().controller.max_batch_requeue;
            for refusal in 1..=retries {
                assert!(
                    !process_assignment(
                        cm.clone(),
                        assignment(job_id, &["n1"]),
                        false,
                        &OwnerGroups::none()
                    )
                    .await
                );
                wait_for("backoff applied", || {
                    cm.get_job(job_id).is_some_and(|j| j.run_attempt == refusal)
                });
            }
            let reason = cm.get_job(job_id).unwrap().state_reason();
            assert_eq!(
                reason,
                "JobLaunchFailure (a tmpfs container mount needs a newer spurd on n1)"
            );
            assert!(
                !process_assignment(
                    cm.clone(),
                    assignment(job_id, &["n1"]),
                    false,
                    &OwnerGroups::none()
                )
                .await
            );
            wait_for("held at the requeue limit", || {
                cm.get_job(job_id)
                    .is_some_and(|j| j.pending_reason == PendingReason::JobHoldMaxRequeue)
            });
            assert!(old_launches.lock().unwrap().is_empty());

            let upgraded = tmpfs_job("tmpfs-on-new-agent");
            assert!(
                process_assignment(
                    cm.clone(),
                    assignment(upgraded, &["n2"]),
                    false,
                    &OwnerGroups::none()
                )
                .await
            );
            assert_eq!(new_launches.lock().unwrap().len(), 1);
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn launch_job_carries_the_nodes_schedulable_memory_as_the_ceiling() {
            let dir = TempDir::new().unwrap();
            let cm = test_cluster(&dir).await;
            let (addr, captured) = spawn_mock_agent_capturing_memory_ceiling().await;
            register_node_at(&cm, "n1", addr);
            assert_eq!(
                cm.get_node("n1").unwrap().total_resources.memory_mb,
                8000,
                "precondition: the node's schedulable memory this test asserts against"
            );

            let job_id = submit_and_wait(&cm, batch_spec("batch-memory-ceiling", 1));
            let started = process_assignment(
                cm.clone(),
                assignment(job_id, &["n1"]),
                false,
                &OwnerGroups::none(),
            )
            .await;

            assert!(started, "a clean single-node batch dispatch must start");
            assert_eq!(
                *captured.lock().unwrap(),
                vec![8000],
                "LaunchJobRequest.node_memory_ceiling_mb must carry the node's schedulable memory"
            );
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn register_job_allocation_carries_the_nodes_schedulable_memory_as_the_ceiling() {
            let dir = TempDir::new().unwrap();
            let cm = test_cluster(&dir).await;
            let (addr, captured) = spawn_mock_agent_capturing_memory_ceiling().await;
            register_node_at(&cm, "n1", addr);

            // No script: a standalone srun allocation, dispatched via
            // RegisterJobAllocation rather than LaunchJob.
            let mut spec = batch_spec("srun-memory-ceiling", 1);
            spec.srun_job = true;
            let job_id = submit_and_wait(&cm, spec);
            let started = process_assignment(
                cm.clone(),
                assignment(job_id, &["n1"]),
                false,
                &OwnerGroups::none(),
            )
            .await;

            assert!(started, "a clean single-node srun allocation must start");
            assert_eq!(
                *captured.lock().unwrap(),
                vec![8000],
                "RegisterJobAllocationRequest.node_memory_ceiling_mb must carry the node's \
                 schedulable memory"
            );
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn process_assignment_completes_pure_interactive_srun_without_a_launch_job_dispatch()
        {
            use spur_core::job::JobState;

            let dir = TempDir::new().unwrap();
            let cm = test_cluster(&dir).await;
            // NativeHost, so srun_step_dispatch is true: register_allocation_on_nodes
            // (not this test's mock agent's launch_job) is what has to succeed.
            let (addr, _) = spawn_mock_agent().await;
            register_node_at(&cm, "n1", addr);

            let mut spec = batch_spec("pure-interactive", 1);
            spec.srun_job = true;
            let job_id = submit_and_wait(&cm, spec);

            let started = process_assignment(
                cm.clone(),
                assignment(job_id, &["n1"]),
                false,
                &OwnerGroups::none(),
            )
            .await;

            assert!(
                started,
                "a native srun allocation on its own node must start"
            );
            let job = cm.get_job(job_id).unwrap();
            assert_eq!(job.state, JobState::Running);
            assert!(
                job.srun_step_dispatch,
                "the pure interactive path must record itself as step-dispatch, \
                 not the batch-script fallback"
            );
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn process_assignment_registers_a_stored_salloc_srun_spec_as_an_srun_allocation() {
            use spur_core::job::JobState;

            let dir = TempDir::new().unwrap();
            let cm = test_cluster(&dir).await;
            let (addr, _) = spawn_mock_agent().await;
            register_node_at(&cm, "n1", addr);

            // SubmitJob refuses interactive with srun_job, but an older controller may
            // have stored such a spec.
            let mut spec = batch_spec("stored-salloc-srun", 1);
            spec.srun_job = true;
            spec.interactive = true;
            let job_id = submit_and_wait(&cm, spec);

            let started = process_assignment(cm.clone(), assignment(job_id, &["n1"]), false).await;

            assert!(started, "a stored salloc+srun spec must still start");
            let job = cm.get_job(job_id).unwrap();
            assert_eq!(job.state, JobState::Running);
            assert!(
                job.srun_step_dispatch,
                "a stored salloc+srun spec is registered as an srun allocation, not launched"
            );
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn process_assignment_requeues_when_all_srun_allocation_registrations_fail() {
            use spur_core::job::JobState;

            let dir = TempDir::new().unwrap();
            let cm = test_cluster(&dir).await;
            let bad_addr = unreachable_addr().await;
            register_node_at(&cm, "n1", bad_addr);

            let mut spec = batch_spec("srun-alloc-all-fail", 1);
            spec.srun_job = true;
            let job_id = submit_and_wait(&cm, spec);

            let started = process_assignment(
                cm.clone(),
                assignment(job_id, &["n1"]),
                false,
                &OwnerGroups::none(),
            )
            .await;

            assert!(!started);
            assert_eq!(cm.get_job(job_id).unwrap().state, JobState::Pending);
            assert!(
                cm.dispatch_cooldown_remaining("n1")
                    .is_some_and(|left| left <= Duration::from_secs(30)),
                "an unreachable node must take the short reject cooldown — not be re-picked \
                 every tick, and not be held for the whole dispatch deadline"
            );
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn process_assignment_cancels_the_launched_node_on_partial_srun_allocation_failure() {
            use spur_core::job::JobState;

            let dir = TempDir::new().unwrap();
            let cm = test_cluster(&dir).await;
            let (good_addr, cancel_calls) = spawn_mock_agent().await;
            let bad_addr = unreachable_addr().await;
            register_node_at(&cm, "n1", good_addr);
            register_node_at(&cm, "n2", bad_addr);

            let mut spec = batch_spec("srun-alloc-partial-fail", 2);
            spec.srun_job = true;
            let job_id = submit_and_wait(&cm, spec);

            let started = process_assignment(
                cm.clone(),
                assignment(job_id, &["n1", "n2"]),
                false,
                &OwnerGroups::none(),
            )
            .await;

            assert!(!started);
            assert_eq!(cm.get_job(job_id).unwrap().state, JobState::Pending);
            wait_for("n1 registration rolled back with a cancel", || {
                cancel_calls.load(Ordering::SeqCst) >= 1
            });
        }

        /// Every node answering just past the deadline is the production shape of "all failed":
        /// each may still be holding the allocation it registered, so none can be left uncancelled,
        /// and none may be re-picked on the next tick to burn the deadline again.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn every_node_timing_out_on_register_is_cancelled_cooled_and_backed_off() {
            use spur_core::job::JobState;

            let dir = TempDir::new().unwrap();
            let mut config = test_config();
            config.controller.dispatch_reject_cooldown_secs = 0;
            config.controller.dispatch_timeout_secs = 1;
            let cm = test_cluster_with_config(&dir, config).await;

            let (addr1, cancel1) =
                spawn_mock_agent_with_register_delay(Duration::from_secs(30)).await;
            let (addr2, cancel2) =
                spawn_mock_agent_with_register_delay(Duration::from_secs(30)).await;
            register_node_at(&cm, "n1", addr1);
            register_node_at(&cm, "n2", addr2);

            let mut spec = batch_spec("srun-alloc-all-timeout", 2);
            spec.srun_job = true;
            let job_id = submit_and_wait(&cm, spec);

            let started = process_assignment(
                cm.clone(),
                assignment(job_id, &["n1", "n2"]),
                false,
                &OwnerGroups::none(),
            )
            .await;

            assert!(!started);
            let job = cm.get_job(job_id).unwrap();
            assert_eq!(job.state, JobState::Pending);
            assert!(
                job.spec.begin_time.is_some_and(|t| t > Utc::now()),
                "a registration failure must back the job off, not retry it on the next tick"
            );
            for name in ["n1", "n2"] {
                assert!(
                    cm.dispatch_cooldown_remaining(name).is_some(),
                    "{name} burned the deadline and must be skipped for it"
                );
            }
            wait_for("both timed-out nodes were cancelled", || {
                cancel1.load(Ordering::SeqCst) >= 1 && cancel2.load(Ordering::SeqCst) >= 1
            });
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn process_assignment_rejects_a_malformed_assignment_before_dispatching_anything() {
            use spur_core::job::JobState;

            let dir = TempDir::new().unwrap();
            let cm = test_cluster(&dir).await;
            let (addr1, cancel1) = spawn_mock_agent().await;
            let (addr2, cancel2) = spawn_mock_agent().await;
            register_node_at(&cm, "n1", addr1);
            register_node_at(&cm, "n2", addr2);

            let job_id = submit_and_wait(&cm, batch_spec("start-job-inconsistent", 2));

            // A malformed assignment: confirm_dispatch_on_nodes tolerates a
            // missing per_node_alloc entry (falls back to a default
            // allocation), but `reserve_placement` validates every assigned
            // node has one and rejects the whole call otherwise. Reserved
            // before either dispatch path runs, so a scheduler/assignment bug
            // producing inconsistent data is caught before anything is ever
            // sent to a node — unlike the pre-raft-first design (where this
            // same validation lived in the post-dispatch `start_job`), there
            // is nothing on either node to tear back down here.
            let mut bad_assignment = assignment(job_id, &["n1", "n2"]);
            bad_assignment.per_node_alloc.remove("n2");

            let started =
                process_assignment(cm.clone(), bad_assignment, false, &OwnerGroups::none()).await;

            assert!(
                !started,
                "reserve_placement's own validation must still block on inconsistent per-node data"
            );
            assert_eq!(
                cm.get_job(job_id).unwrap().state,
                JobState::Pending,
                "a reserve_placement failure must not leave the job Running with no confirmed nodes"
            );
            assert_eq!(
                cancel1.load(Ordering::SeqCst),
                0,
                "n1 was never dispatched to, so there is nothing to cancel"
            );
            assert_eq!(
                cancel2.load(Ordering::SeqCst),
                0,
                "n2 was never dispatched to, so there is nothing to cancel"
            );
        }

        fn leader_since(at: Instant, term: u64) -> crate::raft::LeaderSince {
            crate::raft::LeaderSince { at, term }
        }

        /// `None` on a host booted less than `secs` ago, whose monotonic clock
        /// cannot represent an instant that far back; the caller skips.
        fn instant_ago(secs: u64) -> Option<Instant> {
            Instant::now().checked_sub(Duration::from_secs(secs))
        }

        #[test]
        fn past_dispatch_grace_holds_off_until_the_grace_elapses() {
            let grace = Duration::from_secs(300);
            assert!(
                !past_dispatch_grace(Some(leader_since(Instant::now(), 1)), 1, grace),
                "just entered leadership: nothing has had time to land or time out yet"
            );
            let Some(long_ago) = instant_ago(301) else {
                return;
            };
            assert!(
                past_dispatch_grace(Some(leader_since(long_ago, 1)), 1, grace),
                "grace window has elapsed"
            );
            assert!(
                !past_dispatch_grace(None, 1, grace),
                "no recorded term (never leader, or just relinquished) has nothing to trust"
            );
            assert!(
                !past_dispatch_grace(Some(leader_since(long_ago, 1)), 2, grace),
                "a coalesced A -> B -> A flip moves the live term past the published one; \
                 that stale term's old timestamp must not read as elapsed grace"
            );
        }

        #[test]
        fn should_sweep_orphaned_placements_never_fires_with_a_disabled_dispatch_timeout() {
            let Some(long_ago) = instant_ago(10_000).map(|at| leader_since(at, 1)) else {
                return;
            };
            let long_ago = Some(long_ago);
            assert!(
                !should_sweep_orphaned_placements(None, long_ago, 1),
                "dispatch_timeout_secs = 0 means no RPC timeout, so there is no bound to wait out"
            );
            assert!(
                should_sweep_orphaned_placements(Some(Duration::from_secs(300)), long_ago, 1),
                "a finite deadline that has elapsed must still sweep"
            );
            assert!(
                !should_sweep_orphaned_placements(Some(Duration::from_secs(300)), long_ago, 2),
                "a live term past the published one must not sweep off its stale timestamp"
            );
        }

        #[test]
        fn should_sweep_orphaned_placements_waits_out_a_two_phase_pmix_dispatch() {
            // A multi-node PMIx dispatch is prepare-then-launch, each phase
            // getting a full dispatch_timeout_secs budget — one elapsed
            // budget is not proof the whole sequence is done.
            let deadline = Duration::from_secs(100);
            let (Some(one_ago), Some(two_ago)) = (instant_ago(150), instant_ago(250)) else {
                return;
            };
            let one_budget_elapsed = Some(leader_since(one_ago, 1));
            assert!(
                !should_sweep_orphaned_placements(Some(deadline), one_budget_elapsed, 1),
                "only one of the two legitimate phases has had time to run"
            );
            let both_budgets_elapsed = Some(leader_since(two_ago, 1));
            assert!(
                should_sweep_orphaned_placements(Some(deadline), both_budgets_elapsed, 1),
                "both phases have now had their full budget"
            );
        }

        // Proves the grace mechanism `run`'s tick body uses, with a short real
        // grace window so the boundary is crossed with a bounded sleep.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn abort_orphaned_placements_is_skipped_until_the_dispatch_grace_elapses() {
            let dir = TempDir::new().unwrap();
            let cm = test_cluster(&dir).await;
            let (addr, _) = spawn_mock_agent().await;
            register_node_at(&cm, "n1", addr);
            let job_id = submit_and_wait(&cm, batch_spec("entering-term", 1));

            let res = ResourceAllocations::with_scalar(1, 0);
            cm.reserve_placement(
                job_id,
                vec!["n1".into()],
                res.clone(),
                [("n1".to_string(), res)].into_iter().collect(),
                false,
                false,
            )
            .expect("reserve");
            wait_for("charged", || {
                cm.get_job(job_id)
                    .is_some_and(|j| !j.allocated_nodes.is_empty())
            });

            let grace = Duration::from_millis(200);
            let since = Some(leader_since(Instant::now(), 1));

            if past_dispatch_grace(since, 1, grace) {
                cm.abort_orphaned_placements();
            }
            assert!(
                cm.get_job(job_id)
                    .is_some_and(|j| !j.allocated_nodes.is_empty()),
                "freshly elected, still inside the grace window: must not sweep"
            );

            tokio::time::sleep(grace + Duration::from_millis(50)).await;
            if past_dispatch_grace(since, 1, grace) {
                cm.abort_orphaned_placements();
            }
            assert!(
                cm.get_job(job_id)
                    .is_some_and(|j| j.allocated_nodes.is_empty()),
                "grace window elapsed: the sweep must run"
            );
            // The cancelled epoch must be persisted too, or a retry re-presents
            // the same now-poisoned run_attempt and reproduces the wedge.
            wait_for("run_attempt backed off after start_job failure", || {
                cm.get_job(job_id).is_some_and(|j| j.run_attempt == 1)
            });
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn sweep_orphaned_placements_cancels_on_the_node_before_freeing_the_charge() {
            // An agent that already accepted a RegisterJobAllocation for the
            // orphaned attempt must be told to let go, or it rejects the retry's
            // new attempt as a duplicate and never releases the old one.
            let dir = TempDir::new().unwrap();
            let cm = test_cluster(&dir).await;
            let (addr, cancel_calls) = spawn_mock_agent().await;
            register_node_at(&cm, "n1", addr);
            let job_id = submit_and_wait(&cm, batch_spec("orphaned-srun", 1));

            let res = ResourceAllocations::with_scalar(1, 0);
            cm.reserve_placement(
                job_id,
                vec!["n1".into()],
                res.clone(),
                [("n1".to_string(), res)].into_iter().collect(),
                true,
                false,
            )
            .expect("reserve");

            sweep_orphaned_placements(&cm).await;

            assert_eq!(
                cancel_calls.load(Ordering::SeqCst),
                1,
                "the agent must be told to drop the attempt it may have accepted"
            );
            assert!(
                cm.get_job(job_id)
                    .is_some_and(|j| j.allocated_nodes.is_empty()),
                "the charge must still be freed"
            );
        }

        // The release runs after the job is committed Running, so a node that
        // refuses it strands the allocation unless the job is explicitly moved on.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn process_assignment_evicts_a_job_no_node_would_release() {
            use spur_core::job::JobState;

            let dir = TempDir::new().unwrap();
            let cm = test_cluster(&dir).await;
            let (addr, cancel_calls) = spawn_mock_agent_rejecting_start().await;
            register_node_at(&cm, "n1", addr);

            let job_id = submit_and_wait(&cm, batch_spec("unreleasable", 1));
            preempt_for_assignment(&cm, job_id);
            let started = process_assignment(
                cm.clone(),
                assignment(job_id, &["n1"]),
                false,
                &OwnerGroups::none(),
            )
            .await;
            assert_eq!(
                cm.preemption_usage().unused_count(
                    spur_core::preemption_usage::UnusedReason::LaunchFailed,
                    spur_core::preemption_usage::PreemptionInitiator::System
                ),
                1
            );
            assert_eq!(cm.preemption_usage().used, 0);

            assert!(!started, "a job no node released must not count as started");
            wait_for("n1 cancelled after refusing the release", || {
                cancel_calls.load(Ordering::SeqCst) >= 1
            });
            let job = cm.get_job(job_id).unwrap();
            assert_eq!(
                job.state,
                JobState::NodeFail,
                "the job would hold its allocation forever if left Running"
            );
            assert!(
                job.launch_failure_detail
                    .as_deref()
                    .is_some_and(|detail| detail.contains("n1")),
                "the eviction must say which nodes would not take the job, got {:?}",
                job.launch_failure_detail
            );
            assert!(
                cm.get_node("n1")
                    .expect("n1 registered")
                    .alloc_resources
                    .is_empty(),
                "the node's resources must be given back, not left allocated"
            );
        }

        // The cancel above is awaited, which is long enough for a requeue to
        // land; evicting then would take down a run that is doing nothing wrong.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn evicting_a_superseded_attempt_leaves_the_current_run_alone() {
            use spur_core::job::JobState;

            let dir = TempDir::new().unwrap();
            let cm = test_cluster(&dir).await;
            let (addr, _) = spawn_mock_agent().await;
            register_node_at(&cm, "n1", addr);

            let job_id = submit_and_wait(&cm, batch_spec("superseded", 1));
            assert!(
                process_assignment(
                    cm.clone(),
                    assignment(job_id, &["n1"]),
                    false,
                    &OwnerGroups::none()
                )
                .await,
                "the job must reach Running first"
            );
            let current = cm.get_job(job_id).unwrap().run_attempt;

            cm.evict_job_attempt(job_id, Some(current.wrapping_sub(1)), Some("stale".into()))
                .expect("a stale eviction must be a no-op, not an error");

            let job = cm.get_job(job_id).unwrap();
            assert_eq!(
                job.state,
                JobState::Running,
                "an eviction naming an older attempt must not touch the current run"
            );
            assert_eq!(job.run_attempt, current);
        }

        fn make_script(body: &str) -> tempfile::TempPath {
            use std::io::Write;
            let mut f = tempfile::NamedTempFile::new().unwrap();
            writeln!(f, "#!/bin/bash\n{}", body).unwrap();
            let path = f.into_temp_path();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            path
        }

        fn test_config_with_prolog_slurmctld(script: &std::path::Path) -> SlurmConfig {
            let mut config = test_config();
            config.hooks.prolog_slurmctld = Some(script.to_string_lossy().into_owned());
            config
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn prolog_slurmctld_sees_the_memory_a_per_gpu_job_was_allocated() {
            let script = make_script(r#"test "$SPUR_JOB_MEMORY_MB" = 4096"#);
            let dir = TempDir::new().unwrap();
            let cm =
                test_cluster_with_config(&dir, test_config_with_prolog_slurmctld(&script)).await;
            let (addr, _) = spawn_mock_agent().await;
            register_node_at(&cm, "n1", addr);
            let job_id = submit_and_wait(&cm, batch_spec("per-gpu-memory", 1));
            let mut planned = assignment(job_id, &["n1"]);
            planned.per_node_alloc =
                [("n1".to_string(), ResourceAllocations::with_scalar(1, 4096))].into();
            planned.memory_adjustment = Some(spur_core::partition_limits::MemoryAdjustment {
                cpus_per_task: 1,
                memory_per_node_mb: None,
                memory_per_cpu_mb: None,
                memory_per_gpu_mb: Some(2048),
                cpus_per_gpu: None,
            });

            assert!(process_assignment(cm.clone(), planned, false, &OwnerGroups::none()).await);
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn process_assignment_cancels_interactive_job_when_prolog_slurmctld_fails() {
            use spur_core::job::JobState;

            let script = make_script("exit 1");
            let dir = TempDir::new().unwrap();
            let cm =
                test_cluster_with_config(&dir, test_config_with_prolog_slurmctld(&script)).await;
            let (addr, cancel_calls) = spawn_mock_agent().await;
            register_node_at(&cm, "n1", addr);

            let mut spec = batch_spec("prolog-slurmctld-interactive", 1);
            spec.interactive = true;
            let job_id = submit_and_wait(&cm, spec);

            let started = process_assignment(
                cm.clone(),
                assignment(job_id, &["n1"]),
                false,
                &OwnerGroups::none(),
            )
            .await;

            assert!(
                !started,
                "a job whose PrologSlurmctld fails must not count as started"
            );
            // Slurm cancels an interactive job here rather than holding it —
            // holding would strand its waiting srun with nothing to wait for.
            settle(&cm, job_id, JobState::Cancelled);
            // PrologSlurmctld runs before dispatch, so no node was ever
            // launched — there is nothing to tear down.
            assert_eq!(
                cancel_calls.load(Ordering::SeqCst),
                0,
                "no node should have been launched when PrologSlurmctld fails pre-dispatch"
            );
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn process_assignment_requeues_batch_job_when_prolog_slurmctld_fails() {
            use spur_core::job::JobState;

            let script = make_script("exit 1");
            let dir = TempDir::new().unwrap();
            let cm =
                test_cluster_with_config(&dir, test_config_with_prolog_slurmctld(&script)).await;
            let (addr, cancel_calls) = spawn_mock_agent().await;
            register_node_at(&cm, "n1", addr);
            register_node_at(&cm, "n2", addr);

            let job_id = submit_and_wait(&cm, batch_spec("prolog-slurmctld-batch", 1));

            let victim = submit_and_wait(&cm, batch_spec("draining-victim", 2));
            let allocation = assignment(victim, &["n1", "n2"]);
            let victim_attempt = cm
                .start_job(
                    victim,
                    allocation.nodes,
                    ResourceAllocations::with_scalar(2, 0),
                    allocation.per_node_alloc,
                )
                .expect("victim start");
            cm.preempt_job_for_observation(
                victim,
                victim_attempt,
                spur_core::partition::PreemptMode::Cancel,
                job_id,
                None,
                None,
            )
            .expect("preemption");
            cm.node_complete(victim, "n1", 0, 0, victim_attempt)
                .expect("partial release");
            assert_eq!(cm.preemption_usage().open, 1);
            let first_observation = cm
                .preemption_observation(job_id)
                .expect("first observation");
            let started = process_assignment(
                cm.clone(),
                assignment(job_id, &["n1"]),
                false,
                &OwnerGroups::none(),
            )
            .await;
            assert!(
                !started,
                "a job whose PrologSlurmctld fails must not count as started"
            );
            let usage = cm.preemption_usage();
            assert_eq!((usage.used, usage.unused_total(), usage.open), (0, 0, 1));
            // Unlike the interactive case, a batch job is requeued (it has no
            // waiting srun to strand). PrologSlurmctld runs before dispatch, so
            // the job never left Pending and no node was launched.
            settle(&cm, job_id, JobState::Pending);
            assert_eq!(
                cancel_calls.load(Ordering::SeqCst),
                0,
                "no node should have been launched when PrologSlurmctld fails pre-dispatch"
            );
            assert_eq!(cm.get_job(job_id).expect("requester").run_attempt, 0);
            assert_eq!(
                cm.get_job(victim).expect("victim").state,
                JobState::Completing
            );

            std::fs::write(&script, "#!/bin/bash\nexit 0\n").expect("successful retry prolog");
            assert_eq!(cm.preemption_observation(job_id), Some(first_observation));
            assert!(
                process_assignment(
                    cm.clone(),
                    assignment(job_id, &["n1"]),
                    false,
                    &OwnerGroups::none()
                )
                .await
            );
            cm.node_complete(victim, "n2", 0, 0, victim_attempt)
                .expect("late victim release");
            let usage = cm.preemption_usage();
            assert_eq!((usage.used, usage.unused_total(), usage.open), (1, 0, 0));
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn process_assignment_survives_a_cancel_that_races_prolog_slurmctld_failure() {
            use spur_core::job::JobState;

            // A deliberate delay so the concurrent cancel below has a real,
            // generous window to land while the (pre-dispatch) PrologSlurmctld
            // script is still running — the same synthetic-delay idiom used to
            // make a concurrency test deterministic instead of racy.
            let script = make_script("sleep 0.2\nexit 1");
            let dir = TempDir::new().unwrap();
            let cm =
                test_cluster_with_config(&dir, test_config_with_prolog_slurmctld(&script)).await;
            let (addr, _) = spawn_mock_agent().await;
            register_node_at(&cm, "n1", addr);

            let mut spec = batch_spec("prolog-slurmctld-double-cancel", 1);
            spec.interactive = true;
            let job_id = submit_and_wait(&cm, spec);

            let cm_task = cm.clone();
            let handle = tokio::spawn(async move {
                process_assignment(
                    cm_task,
                    assignment(job_id, &["n1"]),
                    false,
                    &OwnerGroups::none(),
                )
                .await
            });

            // Simulate a concurrent scancel landing while the (delayed)
            // PrologSlurmctld script is still running: by the time
            // process_assignment's own interactive-job cancel_job call fires,
            // the job is already terminal, so that call fails and must just be
            // logged — not panic or otherwise corrupt the outcome.
            cm.cancel_job(job_id, "testuser").unwrap();

            let started = handle.await.unwrap();

            assert!(!started);
            assert_eq!(
                cm.get_job(job_id).unwrap().state,
                JobState::Cancelled,
                "the job must stay exactly as the earlier, real cancel left it"
            );
        }

        // confirm_dispatch_on_nodes's own interactive-prolog-failure cleanup
        // calls cancel_job — which can itself fail if the job was already
        // cancelled by something else (e.g. a concurrent scancel) while the
        // prolog check was in flight. That must not panic or otherwise
        // corrupt the outcome; it's just logged.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn confirm_dispatch_on_nodes_survives_a_cancel_that_races_prolog_failure() {
            use spur_core::job::JobState;

            let dir = TempDir::new().unwrap();
            let cm = test_cluster(&dir).await;

            let (addr, _) = spawn_mock_agent_rejecting(Some(
                spur_proto::proto::LaunchFailureKind::LaunchFailureProlog,
            ))
            .await;
            register_node_at(&cm, "n1", addr);

            let mut spec = batch_spec("prolog-interactive-double-cancel", 1);
            spec.interactive = true;
            let job_id = submit_and_wait(&cm, spec);

            // Simulate a concurrent scancel landing before the prolog
            // rejection is processed: the job is already terminal by the
            // time confirm_dispatch_on_nodes tries to cancel it itself.
            cm.cancel_job(job_id, "testuser").unwrap();
            settle(&cm, job_id, JobState::Cancelled);

            let outcome = confirm_dispatch_pending_job(&cm, job_id, &["n1"]).await;

            assert!(matches!(outcome, DispatchConfirmOutcome::Aborted));
            assert_eq!(
                cm.get_job(job_id).unwrap().state,
                JobState::Cancelled,
                "the job must stay exactly as the earlier, real cancel left it"
            );
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn cleanup_admission_hold_retries_the_job_and_cools_down_the_node() {
            let dir = TempDir::new().unwrap();
            let cm = test_cluster(&dir).await;
            let addr = spawn_mock_agent_rejecting_with_status(tonic::Status::resource_exhausted(
                "node has unfinished job cgroup cleanup",
            ))
            .await;
            register_node_at(&cm, "n1", addr);
            let job_id = submit_and_wait(&cm, batch_spec("cleanup-admission-hold", 1));

            let outcome = confirm_dispatch_pending_job(&cm, job_id, &["n1"]).await;

            assert!(matches!(outcome, DispatchConfirmOutcome::Aborted));
            assert!(cm.nodes_on_dispatch_cooldown().contains("n1"));
            let job = cm.get_job(job_id).unwrap();
            assert_eq!(job.state, spur_core::job::JobState::Pending);
            assert_eq!(job.requeue_count, 1);
            assert!(job.allocated_nodes.is_empty());
            assert_eq!(
                job.state_reason(),
                "JobLaunchFailure (dispatch confirmation failed (0/1 confirmed): \
                 1 resources unavailable on agent; \
                 agent reported: node has unfinished job cgroup cleanup)"
            );
        }

        /// The refusal an upgraded agent sends when a GPU's reserved CPUs are
        /// held by a job from before a layout change.
        fn held_reserved_cpus_status() -> tonic::Status {
            let mut status =
                tonic::Status::resource_exhausted("reserved CPUs of GPU 1 are held by another job");
            status.metadata_mut().insert(
                spur_proto::LAUNCH_REFUSAL_HEADER,
                tonic::metadata::MetadataValue::from_static(spur_proto::REFUSAL_RESERVED_CPUS_HELD),
            );
            status
        }

        #[test]
        fn a_refusal_trailer_maps_to_reserved_cpus_held() {
            assert!(matches!(
                dispatch_error_from_status(held_reserved_cpus_status()),
                DispatchError::ReservedCpusHeld(_)
            ));
            assert!(matches!(
                dispatch_error_from_status(tonic::Status::resource_exhausted("busy")),
                DispatchError::ResourcesUnavailable(_)
            ));
            let mut unknown = tonic::Status::resource_exhausted("busy");
            unknown.metadata_mut().insert(
                spur_proto::LAUNCH_REFUSAL_HEADER,
                tonic::metadata::MetadataValue::from_static("something-else"),
            );
            assert!(
                matches!(
                    dispatch_error_from_status(unknown),
                    DispatchError::ResourcesUnavailable(_)
                ),
                "an unknown refusal keeps today's path"
            );
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_dispatch_failing_only_on_held_reserved_cpus_spares_the_budget() {
            use spur_core::job::{JobState, PendingReason};
            let dir = TempDir::new().unwrap();
            let mut config = test_config();
            config.controller.max_batch_requeue = 1;
            let cm = test_cluster_with_config(&dir, config).await;
            let first = spawn_mock_agent_rejecting_with_status(held_reserved_cpus_status()).await;
            let second = spawn_mock_agent_rejecting_with_status(held_reserved_cpus_status()).await;
            register_node_at(&cm, "n1", first);
            register_node_at(&cm, "n2", second);
            let job_id = submit_and_wait(&cm, batch_spec("held-reserved", 2));
            // At the cap already: an ordinary failure now would hold the job.
            cm.backoff_pending_job_after_dispatch_failure(job_id, 1, false)
                .unwrap();

            let outcome = confirm_dispatch_pending_job(&cm, job_id, &["n1", "n2"]).await;

            assert!(matches!(outcome, DispatchConfirmOutcome::Aborted));
            let job = cm.get_job(job_id).unwrap();
            assert_eq!(job.state, JobState::Pending);
            assert_eq!(job.pending_reason, PendingReason::JobLaunchFailure);
            assert_eq!(job.requeue_count, 1);
            assert!(job.priority > 0, "never held at max requeue for this");
            assert!(job.spec.begin_time.is_some_and(|t| t > chrono::Utc::now()));
            assert!(cm.nodes_on_dispatch_cooldown().contains("n1"));
            assert!(cm.nodes_on_dispatch_cooldown().contains("n2"));
            assert!(
                job.state_reason()
                    .contains("2 reserved CPUs held under an older layout"),
                "{}",
                job.state_reason()
            );
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_mixed_failure_still_spends_the_budget() {
            use spur_core::job::{JobState, PendingReason};
            let dir = TempDir::new().unwrap();
            let mut config = test_config();
            config.controller.max_batch_requeue = 1;
            let cm = test_cluster_with_config(&dir, config).await;
            let held = spawn_mock_agent_rejecting_with_status(held_reserved_cpus_status()).await;
            let busy = spawn_mock_agent_rejecting_resources().await;
            register_node_at(&cm, "n1", held);
            register_node_at(&cm, "n2", busy);
            let job_id = submit_and_wait(&cm, batch_spec("mixed-refusal", 2));
            cm.backoff_pending_job_after_dispatch_failure(job_id, 1, false)
                .unwrap();

            let outcome = confirm_dispatch_pending_job(&cm, job_id, &["n1", "n2"]).await;

            assert!(matches!(outcome, DispatchConfirmOutcome::Aborted));
            let job = cm.get_job(job_id).unwrap();
            assert_eq!(job.state, JobState::Pending);
            assert_eq!(job.pending_reason, PendingReason::JobHoldMaxRequeue);
            assert_eq!(job.priority, 0);
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn resources_unavailable_reject_cools_down_the_node() {
            let dir = TempDir::new().unwrap();
            let cm = test_cluster(&dir).await;

            let addr = spawn_mock_agent_rejecting_resources().await;
            register_node_at(&cm, "n1", addr);

            let job_id = submit_and_wait(&cm, batch_spec("resource-reject", 1));

            assert!(cm.nodes_on_dispatch_cooldown().is_empty());
            let outcome = confirm_dispatch_pending_job(&cm, job_id, &["n1"]).await;
            assert!(matches!(outcome, DispatchConfirmOutcome::Aborted));
            assert!(
                cm.nodes_on_dispatch_cooldown().contains("n1"),
                "a resources-unavailable reject must put the node on cooldown"
            );
            let job = cm.get_job(job_id).unwrap();
            assert_eq!(
                job.state_reason(),
                "JobLaunchFailure (dispatch confirmation failed (0/1 confirmed): \
                 1 resources unavailable on agent; \
                 agent reported: controller-allocated GPUs unavailable on this node)",
                "operators need the specific failure category, not a generic count"
            );
        }

        /// An agent that answers NOT_FOUND or FAILED_PRECONDITION was reached and
        /// refused the launch. The job fails as rejected, and the node keeps
        /// taking work: a cooldown here would hide a healthy node for a fault
        /// that belongs to the job.
        async fn assert_status_is_agent_rejected_without_cooldown(
            status: tonic::Status,
            job_name: &str,
        ) {
            let dir = TempDir::new().unwrap();
            let cm = test_cluster(&dir).await;

            let agent_message = status.message().to_string();
            let addr = spawn_mock_agent_rejecting_with_status(status).await;
            register_node_at(&cm, "n1", addr);

            let job_id = submit_and_wait(&cm, batch_spec(job_name, 1));

            let outcome = confirm_dispatch_pending_job(&cm, job_id, &["n1"]).await;
            assert!(matches!(outcome, DispatchConfirmOutcome::Aborted));
            assert!(
                cm.nodes_on_dispatch_cooldown().is_empty(),
                "a rejected launch must not put the node on cooldown"
            );
            let job = cm.get_job(job_id).unwrap();
            assert_eq!(
                job.state_reason(),
                format!(
                    "JobLaunchFailure (dispatch confirmation failed (0/1 confirmed): \
                     1 agent rejected launch; agent reported: {agent_message})"
                ),
                "a refused launch must not read as an unreachable agent"
            );
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn not_found_reject_is_agent_rejected_and_does_not_cool_down_the_node() {
            assert_status_is_agent_rejected_without_cooldown(
                tonic::Status::not_found("no SpurJob carries the label spur.amd.com/job-id=1"),
                "not-found-reject",
            )
            .await;
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn failed_precondition_reject_is_agent_rejected_and_does_not_cool_down_the_node() {
            assert_status_is_agent_rejected_without_cooldown(
                tonic::Status::failed_precondition(
                    "multiple SpurJobs carry spur.amd.com/job-id=1; refusing to guess",
                ),
                "failed-precondition-reject",
            )
            .await;
        }

        mod preemption_grace {
            use super::*;
            use crate::raft::StateMachineApply;
            use spur_core::accounting::{Qos, QosLimits};
            use spur_core::job::{JobState, PreemptPending};
            use spur_core::partition::{PreemptMode, PreemptType};
            use spur_proto::proto::{AgentCancelJobRequest, AgentSignalJobRequest};

            type Cancels = Arc<std::sync::Mutex<Vec<AgentCancelJobRequest>>>;
            type Signals = Arc<std::sync::Mutex<Vec<AgentSignalJobRequest>>>;

            const SIGCONT: i32 = 18;
            const SIGTERM: i32 = 15;

            fn preempting_config(mode: &str) -> SlurmConfig {
                let mut config = test_config();
                config.partitions[0].preempt_mode = mode.into();
                config.scheduler.preempt_type = PreemptType::QosPriority;
                config.scheduler.kill_wait_secs = 5;
                config
            }

            fn insert_qos_pair(cm: &ClusterManager, victim_grace: u32) {
                insert_qos_pair_with_grace(cm, Some(victim_grace));
            }

            fn insert_qos_pair_with_grace(cm: &ClusterManager, victim_grace: Option<u32>) {
                cm.qos_cache().insert(Qos {
                    name: "low".into(),
                    priority: 100,
                    limits: QosLimits {
                        grace_time: victim_grace,
                        ..Default::default()
                    },
                    ..Default::default()
                });
                cm.qos_cache().insert(Qos {
                    name: "high".into(),
                    priority: 10_000,
                    preempt: vec!["low".into()],
                    ..Default::default()
                });
            }

            fn run_victim(
                cm: &ClusterManager,
                name: &str,
                node: &str,
                time_limit: Option<chrono::Duration>,
            ) -> Job {
                let spec = JobSpec {
                    name: name.into(),
                    user: "testuser".into(),
                    work_dir: "/tmp".into(),
                    qos: Some("low".into()),
                    time_limit,
                    ..Default::default()
                };
                let job_id = submit_and_wait(cm, spec);
                start_on(cm, job_id, node);
                cm.get_job(job_id).unwrap()
            }

            fn submit_preemptor(cm: &ClusterManager) -> Job {
                submit_preemptor_with_exclusive(cm, true)
            }

            fn submit_preemptor_with_exclusive(cm: &ClusterManager, exclusive: bool) -> Job {
                let spec = JobSpec {
                    name: "hunter".into(),
                    user: "testuser".into(),
                    work_dir: "/tmp".into(),
                    qos: Some("high".into()),
                    exclusive,
                    ..Default::default()
                };
                let job_id = submit_and_wait(cm, spec);
                cm.get_job(job_id).unwrap()
            }

            async fn preempt_for(cm: &Arc<ClusterManager>, preemptor: &Job) {
                let partitions = cm.get_partitions();
                try_preempt(
                    cm,
                    &partitions,
                    &cm.get_nodes(),
                    &[preemptor],
                    &cm.config().scheduler,
                )
                .await;
            }

            fn pending_for(victim: &Job, preemptor: &Job) -> PreemptPending {
                pending_due(victim, preemptor, PreemptMode::Cancel, Utc::now())
            }

            /// A grace recorded at `signaled_at` that runs 600 s.
            fn pending_due(
                victim: &Job,
                preemptor: &Job,
                mode: PreemptMode,
                signaled_at: DateTime<Utc>,
            ) -> PreemptPending {
                PreemptPending {
                    preemption_claim: None,
                    signaled_at,
                    deadline: signaled_at + chrono::Duration::seconds(600),
                    preempted_by: preemptor.job_id,
                    preempt_qos: Some("high".into()),
                    mode,
                    run_attempt: victim.run_attempt,
                    requeue_hold_secs: 30,
                }
            }

            fn signals_seen(signals: &Signals) -> Vec<(i32, i32)> {
                signals
                    .lock()
                    .unwrap()
                    .iter()
                    .map(|r| (r.signal, r.target))
                    .collect()
            }

            fn assert_killed_without_grace(cm: &ClusterManager, victim: &Job, cancels: &Cancels) {
                wait_for("graceful cancel delivered", || {
                    !cancels.lock().unwrap().is_empty()
                });
                let seen: Vec<(i32, u32)> = cancels
                    .lock()
                    .unwrap()
                    .iter()
                    .map(|r| (r.signal, r.kill_wait_secs))
                    .collect();
                assert_eq!(seen, [(0, 5)]);
                let job = cm.get_job(victim.job_id).unwrap();
                assert_ne!(job.state, JobState::Running);
                assert!(job.preempt_pending.is_none());
            }

            fn last_log_index(raft: &crate::raft::SpurRaft) -> Option<u64> {
                raft.metrics().borrow().last_log_index
            }

            fn claim_node_for_cluster_job(
                cm: &ClusterManager,
                job_id: spur_core::job::JobId,
                node: &str,
            ) {
                use spur_core::k0s::{K0sPhase, K0sRole};
                use spur_core::wal::WalOperation;

                for phase in [K0sPhase::Provisioning, K0sPhase::Ready] {
                    cm.apply_operation(&WalOperation::K8sJobClusterSet {
                        job_id,
                        name: "train".into(),
                        phase,
                        control_plane_nodes: vec![node.into()],
                        member_nodes: vec![node.into()],
                        reset_requested: false,
                        script_released: false,
                    });
                }
                cm.apply_operation(&WalOperation::NodeK0sAssign {
                    name: node.into(),
                    role: K0sRole::Controller,
                    mesh_ip: "10.44.0.1".into(),
                    pod_cidr: "10.42.1.0/24".into(),
                    cluster_job: Some(job_id),
                });
            }

            /// A preempted cluster job on n1 whose node still holds its role, an ordinary job on
            /// n2 that either path could evict instead, and the job the cluster was evicted for.
            async fn preempted_cluster_awaiting_teardown(
                cm: &Arc<ClusterManager>,
            ) -> (spur_core::job::JobId, Job, Job) {
                let (addr, _cancels, _signals) = spawn_mock_agent_recording_requests().await;
                register_node_with_capabilities(cm, "n1", addr, cluster_capable());
                register_node_with_capabilities(cm, "n2", addr, cluster_capable());
                insert_qos_pair(cm, 0);
                let mut cluster_spec = cluster_job_spec("train", "testuser");
                cluster_spec.qos = Some("low".into());
                let cluster_job = submit_and_wait(cm, cluster_spec);
                start_on(cm, cluster_job, "n1");
                claim_node_for_cluster_job(cm, cluster_job, "n1");
                let bystander = run_victim(cm, "bystander", "n2", None);
                let hunter = submit_preemptor(cm);

                let attempt = cm.get_job(cluster_job).unwrap().run_attempt;
                cm.preempt_job_for_observation(
                    cluster_job,
                    attempt,
                    PreemptMode::Cancel,
                    hunter.job_id,
                    None,
                    None,
                )
                .expect("preempt the cluster job");
                cm.node_complete(cluster_job, "n1", 0, 0, attempt)
                    .expect("release the cluster job's node");
                assert!(!cm.get_job(cluster_job).unwrap().holds_allocation());
                assert!(cm.get_node("n1").unwrap().is_k0s_reserved());
                (cluster_job, bystander, hunter)
            }

            fn pinned_hunter(cm: &ClusterManager, nodes: Option<&str>) -> Job {
                let spec = JobSpec {
                    name: "hunter".into(),
                    user: "testuser".into(),
                    work_dir: "/tmp".into(),
                    qos: Some("high".into()),
                    cpus_per_task: 4,
                    nodelist: nodes.map(Into::into),
                    ..Default::default()
                };
                let job_id = submit_and_wait(cm, spec);
                cm.get_job(job_id).unwrap()
            }

            /// The loop's pass, then its evictions, for whatever is pending. Returns what the
            /// pass started.
            async fn evict_in_pass(cm: &Arc<ClusterManager>) -> Vec<spur_core::job::JobId> {
                let mut pass = test_pass(cm);
                pass.after_placement(cm).await;
                pass.started()
            }

            async fn pass_cluster(mode: &str) -> (TempDir, Arc<ClusterManager>) {
                let mut config = preempting_config(mode);
                config.cluster.enabled = true;
                let dir = TempDir::new().unwrap();
                let cm = test_cluster_with_config(&dir, config).await;
                (dir, cm)
            }

            async fn cluster_victim_on(
                cm: &Arc<ClusterManager>,
                qos: &str,
                nodes: &[&str],
            ) -> spur_core::job::JobId {
                let (addr, _cancels, _signals) = spawn_mock_agent_recording_requests().await;
                for node in nodes {
                    register_node_with_capabilities(cm, node, addr, cluster_capable());
                }
                let mut spec = cluster_job_spec("train", "testuser");
                spec.qos = Some(qos.into());
                spec.cpus_per_task = 4;
                spec.nodelist = Some(nodes.join(","));
                spec.num_nodes = nodes.len() as u32;
                spec.num_tasks = nodes.len() as u32;
                let job = submit_and_wait(cm, spec);
                let alloc = ResourceAllocations::with_scalar(4, 0);
                let per_node = nodes
                    .iter()
                    .map(|n| (n.to_string(), alloc.clone()))
                    .collect();
                let names = nodes.iter().map(|n| n.to_string()).collect();
                cm.start_job(job, names, alloc, per_node).unwrap();
                settle(cm, job, JobState::Running);
                for node in nodes {
                    claim_node_for_cluster_job(cm, job, node);
                }
                job
            }

            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn a_pass_preempts_an_ordinary_victim_for_a_pinned_preemptor() {
                let (_dir, cm) = pass_cluster("cancel").await;
                let (addr, _c, _s) = spawn_mock_agent_recording_requests().await;
                register_node_at(&cm, "node1", addr);
                insert_qos_pair(&cm, 0);
                let victim = run_victim(&cm, "victim", "node1", None);
                let hunter = pinned_hunter(&cm, Some("node1"));

                assert!(evict_in_pass(&cm).await.is_empty());

                let victim = cm.get_job(victim.job_id).unwrap();
                assert_eq!(victim.preempted_by, Some(hunter.job_id));
            }

            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn a_pass_preempts_a_running_cluster_job_for_a_pinned_preemptor() {
                let (_dir, cm) = pass_cluster("cancel").await;
                insert_qos_pair(&cm, 0);
                let victim = cluster_victim_on(&cm, "low", &["node1"]).await;
                let hunter = pinned_hunter(&cm, Some("node1"));

                assert!(evict_in_pass(&cm).await.is_empty());

                let victim = cm.get_job(victim).unwrap();
                assert_eq!(victim.preempted_by, Some(hunter.job_id));
            }

            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn a_pass_cancels_a_cluster_job_whose_qos_would_requeue_an_ordinary_job() {
                let (_dir, cm) = pass_cluster("cancel").await;
                insert_qos_pair(&cm, 0);
                cm.qos_cache().insert(Qos {
                    name: "lowrq".into(),
                    priority: 100,
                    preempt_mode: Some(spur_core::accounting::QosPreemptMode::Requeue),
                    ..Default::default()
                });
                let mut high = cm.qos_cache().get("high").expect("high QOS inserted");
                high.preempt.push("lowrq".into());
                cm.qos_cache().insert(high);
                let victim = cluster_victim_on(&cm, "lowrq", &["node1"]).await;
                let hunter = pinned_hunter(&cm, Some("node1"));

                assert!(evict_in_pass(&cm).await.is_empty());

                let victim = cm.get_job(victim).unwrap();
                assert_eq!(victim.preempted_by, Some(hunter.job_id));
                assert_ne!(victim.state, JobState::Pending);
                assert!(!victim.spec.may_run_again_after_start());
            }

            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn a_pass_preempts_the_whole_cluster_job_for_one_of_its_nodes() {
                let (_dir, cm) = pass_cluster("cancel").await;
                insert_qos_pair(&cm, 0);
                let victim = cluster_victim_on(&cm, "low", &["node1", "node2"]).await;
                let hunter = pinned_hunter(&cm, Some("node1"));

                assert!(evict_in_pass(&cm).await.is_empty());

                let victim = cm.get_job(victim).unwrap();
                assert_eq!(victim.preempted_by, Some(hunter.job_id));
                assert_ne!(victim.state, JobState::Running);
            }

            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn a_pass_starts_an_unpinned_preemptor_on_a_free_node_and_preempts_nothing() {
                let (_dir, cm) = pass_cluster("cancel").await;
                insert_qos_pair(&cm, 0);
                let victim = cluster_victim_on(&cm, "low", &["node1"]).await;
                let (addr, _c, _s) = spawn_mock_agent_recording_requests().await;
                register_node_at(&cm, "node2", addr);
                let hunter = pinned_hunter(&cm, None);

                assert_eq!(evict_in_pass(&cm).await, vec![hunter.job_id]);

                let victim = cm.get_job(victim).unwrap();
                assert_eq!(victim.preempted_by, None);
                assert_eq!(victim.state, JobState::Running);
            }

            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn a_pass_leaves_a_legacy_clusters_node_alone() {
                use spur_core::k0s::K0sRole;

                let (_dir, cm) = pass_cluster("cancel").await;
                let (addr, _c, _s) = spawn_mock_agent_recording_requests().await;
                register_node_at(&cm, "node1", addr);
                insert_qos_pair(&cm, 0);
                let bystander = run_victim(&cm, "bystander", "node1", None);
                cm.apply_operation(&spur_core::wal::WalOperation::NodeK0sAssign {
                    name: "node1".into(),
                    role: K0sRole::Controller,
                    mesh_ip: "10.44.0.1".into(),
                    pod_cidr: "10.42.1.0/24".into(),
                    cluster_job: None,
                });
                pinned_hunter(&cm, Some("node1"));

                assert!(evict_in_pass(&cm).await.is_empty());

                let bystander = cm.get_job(bystander.job_id).unwrap();
                assert_eq!(bystander.preempted_by, None);
                assert_eq!(bystander.state, JobState::Running);
            }

            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn a_pass_leaves_a_cluster_job_its_preemptor_may_not_preempt() {
                let (_dir, cm) = pass_cluster("cancel").await;
                insert_qos_pair(&cm, 0);
                cm.qos_cache().insert(Qos {
                    name: "other".into(),
                    priority: 100,
                    ..Default::default()
                });
                let victim = cluster_victim_on(&cm, "other", &["node1"]).await;
                pinned_hunter(&cm, Some("node1"));

                assert!(evict_in_pass(&cm).await.is_empty());

                let victim = cm.get_job(victim).unwrap();
                assert_eq!(victim.preempted_by, None);
                assert_eq!(victim.state, JobState::Running);
            }

            fn mark_down(cm: &ClusterManager, node: &str) {
                cm.apply_operation(&spur_core::wal::WalOperation::NodeStateChange {
                    name: node.into(),
                    old_state: NodeState::Idle,
                    new_state: NodeState::Down,
                    reason: Some("heartbeat timeout".into()),
                    admin_locked: false,
                    reason_uid: None,
                    reason_time: None,
                    at: None,
                });
            }

            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn a_preemptor_waits_for_a_preempted_clusters_teardown_instead_of_evicting_another_job(
            ) {
                let mut config = preempting_config("cancel");
                config.cluster.enabled = true;
                let dir = TempDir::new().unwrap();
                let cm = test_cluster_with_config(&dir, config).await;
                let (_, bystander, hunter) = preempted_cluster_awaiting_teardown(&cm).await;

                preempt_for(&cm, &hunter).await;

                let bystander = cm.get_job(bystander.job_id).unwrap();
                assert_eq!(bystander.state, JobState::Running);
                assert_eq!(bystander.preempted_by, None);
            }

            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn a_down_node_of_a_preempted_cluster_does_not_hold_the_preemptor_back() {
                let mut config = preempting_config("cancel");
                config.cluster.enabled = true;
                let dir = TempDir::new().unwrap();
                let cm = test_cluster_with_config(&dir, config).await;
                let (_, bystander, hunter) = preempted_cluster_awaiting_teardown(&cm).await;
                mark_down(&cm, "n1");
                assert!(cm.get_node("n1").unwrap().is_k0s_reserved());

                preempt_for(&cm, &hunter).await;

                let bystander = cm.get_job(bystander.job_id).unwrap();
                assert_ne!(bystander.state, JobState::Running);
                assert_eq!(bystander.preempted_by, Some(hunter.job_id));
            }

            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn a_reclaimer_waits_for_a_reclaimed_clusters_teardown_instead_of_evicting_another_job(
            ) {
                let mut config = preempting_config("cancel");
                config.cluster.enabled = true;
                let dir = TempDir::new().unwrap();
                let cm = test_cluster_with_config(&dir, config).await;
                let (_, bystander, hunter) = preempted_cluster_awaiting_teardown(&cm).await;
                cm.qos_cache().insert(Qos {
                    name: "low".into(),
                    priority: 1,
                    idle_fill_preemptable: true,
                    ..Default::default()
                });

                assert!(reclaim_once(&cm, &hunter).await.is_none());
                let bystander = cm.get_job(bystander.job_id).unwrap();
                assert_eq!(bystander.state, JobState::Running);
            }

            async fn reclaim_once(cm: &Arc<ClusterManager>, reclaimer: &Job) -> Option<Reclaim> {
                let nodes = cm.get_nodes();
                let partitions = cm.get_partitions();
                let reservations = cm.get_reservations();
                let busy_until = HashMap::new();
                let partition_node_usage = PartitionNodeUsage::new();
                let state = ClusterState {
                    nodes: &nodes,
                    partitions: &partitions,
                    reservations: &reservations,
                    topologies: &spur_core::topology::TopologySet::default(),
                    fabric: None,
                    busy_until: &busy_until,
                    preemption_handoffs: &HashMap::new(),
                    partition_node_usage: &partition_node_usage,
                    script_placement_default: Default::default(),
                };
                let mut sched = cm.config().scheduler.clone();
                sched.idle_fill_exempt_secs = 0;
                reclaim_for_unplaced(
                    cm,
                    &[reclaimer],
                    &HashSet::new(),
                    &state,
                    &sched,
                    &[],
                    &mut SearchBudget::default(),
                    |_| true,
                )
                .await
            }

            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn try_preempt_with_zero_grace_is_unchanged() {
                let dir = TempDir::new().unwrap();
                let cm = test_cluster_with_config(&dir, preempting_config("cancel")).await;
                let (addr, cancels, signals) = spawn_mock_agent_recording_requests().await;
                register_node_with_capabilities(
                    &cm,
                    "n1",
                    addr,
                    vec![SIGNAL_JOB_CAPABILITY.into()],
                );
                insert_qos_pair(&cm, 0);
                let victim = run_victim(&cm, "victim", "n1", None);
                let hunter = submit_preemptor(&cm);

                preempt_for(&cm, &hunter).await;

                assert_killed_without_grace(&cm, &victim, &cancels);
                assert_eq!(
                    cm.get_job(victim.job_id).unwrap().preempted_by,
                    Some(hunter.job_id)
                );
                assert!(signals.lock().unwrap().is_empty());
            }

            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn try_preempt_with_grace_signals_instead_of_killing() {
                let dir = TempDir::new().unwrap();
                let cm = test_cluster_with_config(&dir, preempting_config("cancel")).await;
                let (addr, cancels, signals) = spawn_mock_agent_recording_requests().await;
                register_node_with_capabilities(
                    &cm,
                    "n1",
                    addr,
                    vec![SIGNAL_JOB_CAPABILITY.into()],
                );
                insert_qos_pair(&cm, 600);
                let victim = run_victim(&cm, "victim", "n1", None);
                let hunter = submit_preemptor(&cm);
                let before = Utc::now();

                preempt_for(&cm, &hunter).await;

                wait_for("both warning signals delivered", || {
                    signals.lock().unwrap().len() == 2
                });
                let steps = SignalTarget::Steps as i32;
                assert_eq!(signals_seen(&signals), [(SIGCONT, steps), (SIGTERM, steps)]);
                assert!(cancels.lock().unwrap().is_empty());
                let job = cm.get_job(victim.job_id).unwrap();
                assert_eq!(job.state, JobState::Running);
                let pending = job.preempt_pending.expect("the grace is recorded");
                let until_deadline = (pending.deadline - before).num_seconds();
                assert!(
                    (599..=601).contains(&until_deadline),
                    "deadline is the grace after the pass, got {until_deadline}s"
                );
                assert_eq!(pending.preempted_by, hunter.job_id);
                assert_eq!(pending.preempt_qos.as_deref(), Some("high"));
                assert_eq!(pending.mode, PreemptMode::Cancel);
                assert_eq!(pending.run_attempt, victim.run_attempt);
                assert_eq!(i64::from(pending.requeue_hold_secs), cm.requeue_hold_secs());
            }

            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn try_preempt_uses_partition_grace_when_qos_unset() {
                let dir = TempDir::new().unwrap();
                let mut config = preempting_config("cancel");
                config.partitions[0].grace_time = Some(600);
                let cm = test_cluster_with_config(&dir, config).await;
                let (addr, cancels, signals) = spawn_mock_agent_recording_requests().await;
                register_node_with_capabilities(
                    &cm,
                    "n1",
                    addr,
                    vec![SIGNAL_JOB_CAPABILITY.into()],
                );
                insert_qos_pair_with_grace(&cm, None);
                let victim = run_victim(&cm, "victim", "n1", None);
                let hunter = submit_preemptor(&cm);

                preempt_for(&cm, &hunter).await;

                wait_for("both warning signals delivered", || {
                    signals.lock().unwrap().len() == 2
                });
                assert!(cancels.lock().unwrap().is_empty());
                let job = cm.get_job(victim.job_id).unwrap();
                assert_eq!(job.state, JobState::Running);
                assert!(job.preempt_pending.is_some(), "the partition grace applies");
            }

            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn a_victim_in_its_grace_charges_the_partition_cap_until_its_kill_deadline() {
                let dir = TempDir::new().unwrap();
                let mut config = preempting_config("cancel");
                config.partitions[0].max_tres_per_node = [("cpu".to_string(), 1)].into();
                let cm = test_cluster_with_config(&dir, config).await;
                let (addr, _cancels, signals) = spawn_mock_agent_recording_requests().await;
                register_node_with_capabilities(
                    &cm,
                    "n1",
                    addr,
                    vec![SIGNAL_JOB_CAPABILITY.into()],
                );
                insert_qos_pair(&cm, 600);
                let victim = run_victim(&cm, "victim", "n1", None);
                let hunter = submit_preemptor_with_exclusive(&cm, false);

                preempt_for(&cm, &hunter).await;

                wait_for("both warning signals delivered", || {
                    signals.lock().unwrap().len() == 2
                });
                let pending = cm
                    .get_job(victim.job_id)
                    .unwrap()
                    .preempt_pending
                    .expect("the grace is recorded");
                let killed =
                    pending.deadline + chrono::Duration::seconds(5 + BUSY_UNTIL_MARGIN_SECS);
                let usage = running_partition_usage(&cm);
                let charges: Vec<_> = usage["default"]["n1"]
                    .iter()
                    .map(|charge| (charge.tres.get("cpu"), charge.until))
                    .collect();
                assert_eq!(charges, [(1, killed)], "the victim keeps its cap share");
                assert_eq!(
                    running_jobs_busy_until(&cm)["n1"],
                    killed,
                    "the cap share frees when the node does"
                );
            }

            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn a_multi_partition_victim_gets_the_grace_of_the_partition_it_runs_in() {
                let dir = TempDir::new().unwrap();
                let mut config = preempting_config("cancel");
                config.partitions[0].name = "a".into();
                config.partitions[0].nodes = "n1".into();
                config.partitions[0].grace_time = Some(120);
                let mut b = config.partitions[0].clone();
                b.name = "b".into();
                b.default = false;
                b.nodes = "n2".into();
                b.grace_time = Some(600);
                config.partitions.push(b);
                let cm = test_cluster_with_config(&dir, config).await;
                let (addr, _cancels, signals) = spawn_mock_agent_recording_requests().await;
                for node in ["n1", "n2"] {
                    register_node_with_capabilities(
                        &cm,
                        node,
                        addr,
                        vec![SIGNAL_JOB_CAPABILITY.into()],
                    );
                }
                insert_qos_pair_with_grace(&cm, None);
                let spec = JobSpec {
                    name: "victim".into(),
                    user: "testuser".into(),
                    work_dir: "/tmp".into(),
                    qos: Some("low".into()),
                    partition: Some("a,b".into()),
                    ..Default::default()
                };
                let victim_id = submit_and_wait(&cm, spec);
                start_on(&cm, victim_id, "n1");
                let hunter = submit_preemptor(&cm);

                preempt_for(&cm, &hunter).await;

                wait_for("both warning signals delivered", || {
                    signals.lock().unwrap().len() == 2
                });
                let pending = cm
                    .get_job(victim_id)
                    .unwrap()
                    .preempt_pending
                    .expect("the victim is in a grace");
                assert_eq!(
                    pending.deadline - pending.signaled_at,
                    chrono::Duration::seconds(120),
                    "partition a hosts the victim; b's larger grace does not apply"
                );
            }

            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn in_grace_victim_is_not_picked_again() {
                let dir = TempDir::new().unwrap();
                let (cm, raft) = test_cluster_with_raft(&dir, preempting_config("cancel")).await;
                let (addr, cancels, signals) = spawn_mock_agent_recording_requests().await;
                register_node_with_capabilities(
                    &cm,
                    "n1",
                    addr,
                    vec![SIGNAL_JOB_CAPABILITY.into()],
                );
                insert_qos_pair(&cm, 600);
                run_victim(&cm, "victim", "n1", None);
                let hunter = submit_preemptor(&cm);
                preempt_for(&cm, &hunter).await;
                wait_for("both warning signals delivered", || {
                    signals.lock().unwrap().len() == 2
                });
                let log_before = last_log_index(&raft);

                preempt_for(&cm, &hunter).await;

                assert_eq!(last_log_index(&raft), log_before, "no new log entry");
                assert_eq!(signals.lock().unwrap().len(), 2);
                assert!(cancels.lock().unwrap().is_empty());
            }

            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn second_preemptor_does_not_evict_another_job_for_in_grace_nodes() {
                let dir = TempDir::new().unwrap();
                let (cm, raft) = test_cluster_with_raft(&dir, preempting_config("cancel")).await;
                let (addr, cancels, signals) = spawn_mock_agent_recording_requests().await;
                register_node_with_capabilities(
                    &cm,
                    "n1",
                    addr,
                    vec![SIGNAL_JOB_CAPABILITY.into()],
                );
                insert_qos_pair(&cm, 600);
                let in_grace = run_victim(&cm, "in-grace", "n1", None);
                let bystander = run_victim(&cm, "bystander", "n1", None);
                let first = submit_preemptor(&cm);
                let applied = cm
                    .signal_preemption(pending_for(&in_grace, &first), in_grace.job_id)
                    .unwrap();
                assert!(applied);
                let second = submit_preemptor(&cm);
                let log_before = last_log_index(&raft);

                preempt_for(&cm, &second).await;

                let bystander = cm.get_job(bystander.job_id).unwrap();
                assert_eq!(bystander.state, JobState::Running);
                assert!(bystander.preempt_pending.is_none());
                assert_eq!(last_log_index(&raft), log_before, "no new log entry");
                assert!(signals.lock().unwrap().is_empty());
                assert!(cancels.lock().unwrap().is_empty());
            }

            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn preemptor_waits_for_its_in_grace_victim() {
                let dir = TempDir::new().unwrap();
                let (cm, raft) = test_cluster_with_raft(&dir, preempting_config("cancel")).await;
                let (addr, cancels, signals) = spawn_mock_agent_recording_requests().await;
                for node in ["n1", "n2"] {
                    register_node_with_capabilities(
                        &cm,
                        node,
                        addr,
                        vec![SIGNAL_JOB_CAPABILITY.into()],
                    );
                }
                insert_qos_pair(&cm, 600);
                let in_grace = run_victim(&cm, "in-grace", "n1", None);
                let bystander = run_victim(&cm, "bystander", "n2", None);
                let hunter = submit_preemptor(&cm);
                let applied = cm
                    .signal_preemption(pending_for(&in_grace, &hunter), in_grace.job_id)
                    .unwrap();
                assert!(applied);
                let log_before = last_log_index(&raft);

                preempt_for(&cm, &hunter).await;

                let bystander = cm.get_job(bystander.job_id).unwrap();
                assert_eq!(bystander.state, JobState::Running);
                assert!(bystander.preempt_pending.is_none());
                assert_eq!(last_log_index(&raft), log_before, "no new log entry");
                assert!(signals.lock().unwrap().is_empty());
                assert!(cancels.lock().unwrap().is_empty());
            }

            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn reclaim_skips_an_in_grace_job() {
                let dir = TempDir::new().unwrap();
                let cm = test_cluster_with_config(&dir, preempting_config("cancel")).await;
                let (addr, cancels, _) = spawn_mock_agent_recording_requests().await;
                register_node_at(&cm, "n1", addr);
                insert_qos_pair(&cm, 600);
                cm.qos_cache().insert(Qos {
                    name: "burst".into(),
                    priority: 1,
                    idle_fill_preemptable: true,
                    ..Default::default()
                });
                let borrowed = submit_and_wait(
                    &cm,
                    JobSpec {
                        name: "borrowed".into(),
                        user: "testuser".into(),
                        work_dir: "/tmp".into(),
                        qos: Some("burst".into()),
                        ..Default::default()
                    },
                );
                start_on(&cm, borrowed, "n1");
                let hunter = submit_preemptor(&cm);
                let borrowed_job = cm.get_job(borrowed).unwrap();
                let applied = cm
                    .signal_preemption(pending_for(&borrowed_job, &hunter), borrowed)
                    .unwrap();
                assert!(applied);
                let nodes = cm.get_nodes();
                let partitions = cm.get_partitions();
                let reservations = cm.get_reservations();
                let busy_until = HashMap::new();
                let partition_node_usage = PartitionNodeUsage::new();
                let state = ClusterState {
                    nodes: &nodes,
                    partitions: &partitions,
                    reservations: &reservations,
                    topologies: &spur_core::topology::TopologySet::default(),
                    fabric: None,
                    busy_until: &busy_until,
                    preemption_handoffs: &HashMap::new(),
                    partition_node_usage: &partition_node_usage,
                    script_placement_default: Default::default(),
                };

                let mut sched = cm.config().scheduler.clone();
                sched.idle_fill_exempt_secs = 0;
                let reclaim = reclaim_for_unplaced(
                    &cm,
                    &[&hunter],
                    &HashSet::new(),
                    &state,
                    &sched,
                    &[],
                    &mut SearchBudget::default(),
                    |_| true,
                )
                .await;

                assert!(reclaim.is_none());
                let job = cm.get_job(borrowed).unwrap();
                assert_eq!(job.state, JobState::Running);
                assert!(job.preempt_pending.is_some());
                assert!(cancels.lock().unwrap().is_empty());
            }

            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn kubernetes_victim_gets_no_grace() {
                let dir = TempDir::new().unwrap();
                let cm = test_cluster_with_config(&dir, preempting_config("cancel")).await;
                let (addr, cancels, signals) = spawn_mock_agent_recording_requests().await;
                register_node_from(
                    &cm,
                    "n1",
                    addr,
                    NodeSource::Kubernetes {
                        namespace: "ns".into(),
                    },
                    vec![SIGNAL_JOB_CAPABILITY.into()],
                );
                insert_qos_pair(&cm, 600);
                let victim = run_victim(&cm, "victim", "n1", None);
                let hunter = submit_preemptor(&cm);

                preempt_for(&cm, &hunter).await;

                assert_killed_without_grace(&cm, &victim, &cancels);
                assert!(signals.lock().unwrap().is_empty());
            }

            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn victim_on_node_without_capability_gets_no_grace() {
                let dir = TempDir::new().unwrap();
                let cm = test_cluster_with_config(&dir, preempting_config("cancel")).await;
                let (addr, cancels, signals) = spawn_mock_agent_recording_requests().await;
                register_node_at(&cm, "n1", addr);
                insert_qos_pair(&cm, 600);
                let victim = run_victim(&cm, "victim", "n1", None);
                let hunter = submit_preemptor(&cm);

                preempt_for(&cm, &hunter).await;

                assert_killed_without_grace(&cm, &victim, &cancels);
                assert!(signals.lock().unwrap().is_empty());
            }

            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn suspend_mode_victim_gets_no_grace() {
                let dir = TempDir::new().unwrap();
                let cm = test_cluster_with_config(&dir, preempting_config("suspend")).await;
                let (addr, cancels, signals) = spawn_mock_agent_recording_requests().await;
                register_node_with_capabilities(
                    &cm,
                    "n1",
                    addr,
                    vec![SIGNAL_JOB_CAPABILITY.into()],
                );
                insert_qos_pair(&cm, 600);
                let victim = run_victim(&cm, "victim", "n1", None);
                let hunter = submit_preemptor(&cm);

                preempt_for(&cm, &hunter).await;

                let job = cm.get_job(victim.job_id).unwrap();
                assert_eq!(job.state, JobState::Running);
                assert!(job.preempt_pending.is_none());
                assert!(signals.lock().unwrap().is_empty());
                assert!(cancels.lock().unwrap().is_empty());
            }

            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn grace_capped_to_zero_preempts_immediately() {
                let dir = TempDir::new().unwrap();
                let cm = test_cluster_with_config(&dir, preempting_config("cancel")).await;
                let (addr, cancels, signals) = spawn_mock_agent_recording_requests().await;
                register_node_with_capabilities(
                    &cm,
                    "n1",
                    addr,
                    vec![SIGNAL_JOB_CAPABILITY.into()],
                );
                insert_qos_pair(&cm, 600);
                let victim = run_victim(&cm, "victim", "n1", Some(chrono::Duration::seconds(1)));
                let hunter = submit_preemptor(&cm);

                preempt_for(&cm, &hunter).await;

                assert_killed_without_grace(&cm, &victim, &cancels);
                assert!(signals.lock().unwrap().is_empty());
            }

            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn a_grace_that_applies_late_still_warns_the_victim() {
                let dir = TempDir::new().unwrap();
                let (cm, gate) =
                    crate::cluster::gated::cluster(&dir, preempting_config("cancel")).await;
                let (addr, _, signals) = spawn_mock_agent_recording_requests().await;
                register_node_with_capabilities(
                    &cm,
                    "n1",
                    addr,
                    vec![SIGNAL_JOB_CAPABILITY.into()],
                );
                insert_qos_pair(&cm, 600);
                let victim = run_victim(&cm, "victim", "n1", None);
                let hunter = submit_preemptor(&cm);

                let closed = gate.close();
                let err = cm
                    .signal_preemption(pending_for(&victim, &hunter), victim.job_id)
                    .expect_err("the grace cannot apply while the gate is closed");
                follow_late_preemption(
                    &cm,
                    &err,
                    VictimFollowUp::Warn {
                        job_id: victim.job_id,
                        run_attempt: victim.run_attempt,
                        nodes: victim.allocated_nodes.clone(),
                    },
                );
                assert!(signals.lock().unwrap().is_empty());

                drop(closed);
                wait_for("both warning signals delivered", || {
                    signals.lock().unwrap().len() == 2
                });
                assert!(cm.get_job(victim.job_id).unwrap().preempt_pending.is_some());
            }

            struct GraceFixture {
                cm: Arc<ClusterManager>,
                victim: Job,
                hunter: Job,
                signaled_at: DateTime<Utc>,
                grace_deadline: DateTime<Utc>,
                cancels: Cancels,
                signals: Signals,
                _dir: TempDir,
            }

            impl GraceFixture {
                fn deadline(&self) -> DateTime<Utc> {
                    self.grace_deadline
                }

                fn cancel_summary(&self) -> Vec<(i32, u32, u32)> {
                    self.cancels
                        .lock()
                        .unwrap()
                        .iter()
                        .map(|r| (r.signal, r.kill_wait_secs, r.run_attempt))
                        .collect()
                }
            }

            /// A running victim on `n1` that has been warned and owes its nodes to
            /// the hunter in `mode` once the grace ends.
            async fn victim_in_grace(
                mode: PreemptMode,
                time_limit: Option<chrono::Duration>,
            ) -> GraceFixture {
                victim_in_grace_ending(mode, time_limit, |_, signaled_at| {
                    signaled_at + chrono::Duration::seconds(600)
                })
                .await
            }

            /// Like `victim_in_grace`, with the grace ending at `deadline_of(victim, signaled_at)`.
            async fn victim_in_grace_ending(
                mode: PreemptMode,
                time_limit: Option<chrono::Duration>,
                deadline_of: fn(&Job, DateTime<Utc>) -> DateTime<Utc>,
            ) -> GraceFixture {
                let dir = TempDir::new().unwrap();
                let cm = test_cluster_with_config(&dir, preempting_config("cancel")).await;
                let (addr, cancels, signals) = spawn_mock_agent_recording_requests().await;
                register_node_with_capabilities(
                    &cm,
                    "n1",
                    addr,
                    vec![SIGNAL_JOB_CAPABILITY.into()],
                );
                insert_qos_pair(&cm, 600);
                let victim = run_victim(&cm, "victim", "n1", time_limit);
                let hunter = submit_preemptor(&cm);
                let signaled_at = Utc::now();
                let mut pending = pending_due(&victim, &hunter, mode, signaled_at);
                pending.deadline = deadline_of(&victim, signaled_at);
                let grace_deadline = pending.deadline;
                assert!(cm.signal_preemption(pending, victim.job_id).unwrap());
                let victim = cm.get_job(victim.job_id).unwrap();
                GraceFixture {
                    cm,
                    victim,
                    hunter,
                    signaled_at,
                    grace_deadline,
                    cancels,
                    signals,
                    _dir: dir,
                }
            }

            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn warning_a_victim_already_in_grace_is_superseded_not_an_error() {
                let f = victim_in_grace(PreemptMode::Cancel, None).await;
                let grace = PreemptionGrace {
                    observation_id: None,
                    preemptor: f.hunter.job_id,
                    preempt_qos: None,
                    mode: PreemptMode::Cancel,
                    secs: 30,
                    now: f.signaled_at,
                };

                let outcome = start_preemption_grace(&f.cm, &f.victim, grace).await;

                assert_eq!(outcome.unwrap(), PreemptStart::Superseded);
                assert!(f.signals.lock().unwrap().is_empty(), "no second warning");
            }

            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn a_superseded_victim_does_not_end_the_victim_set() {
                let f = victim_in_grace(PreemptMode::Cancel, None).await;
                let victim = f.victim.job_id;

                assert_eq!(
                    victim_step(&f.cm, victim, Ok(PreemptStart::Superseded)),
                    VictimStep::Skip
                );
                assert_eq!(
                    victim_step(&f.cm, victim, Ok(PreemptStart::Started)),
                    VictimStep::Preempted
                );
            }

            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn a_failed_preemption_abandons_the_set_unless_the_victim_is_gone() {
                let f = victim_in_grace(PreemptMode::Cancel, None).await;
                let failed = || Err(anyhow::anyhow!("propose failed"));

                assert_eq!(
                    victim_step(&f.cm, f.victim.job_id, failed()),
                    VictimStep::Abandon
                );
                assert_eq!(victim_step(&f.cm, 987_654, failed()), VictimStep::Skip);
            }

            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn grace_does_nothing_before_the_deadline() {
                let f = victim_in_grace(PreemptMode::Cancel, None).await;
                let just_before = f.deadline() - chrono::Duration::seconds(1);
                finalize_expired_graces(&f.cm, just_before).await;

                let job = f.cm.get_job(f.victim.job_id).unwrap();
                assert_eq!(job.state, JobState::Running);
                assert!(job.preempt_pending.is_some());
                assert!(f.cancels.lock().unwrap().is_empty());
            }

            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn grace_preempts_at_the_deadline_with_the_stored_mode() {
                let f = victim_in_grace(PreemptMode::Cancel, None).await;
                finalize_expired_graces(&f.cm, f.deadline()).await;

                wait_for("graceful cancel delivered", || {
                    !f.cancels.lock().unwrap().is_empty()
                });
                assert_eq!(f.cancel_summary(), [(0, 5, f.victim.run_attempt)]);
                let job = f.cm.get_job(f.victim.job_id).unwrap();
                assert_eq!(job.state, JobState::Completing);
                assert_eq!(job.preempted_by, Some(f.hunter.job_id));
                assert_eq!(job.preempt_qos.as_deref(), Some("high"));
                assert!(job.preempt_pending.is_none());
                assert!(f.signals.lock().unwrap().is_empty());
            }

            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn grace_requeues_at_the_deadline_when_that_was_the_stored_mode() {
                let f = victim_in_grace(PreemptMode::Requeue, None).await;
                finalize_expired_graces(&f.cm, f.deadline()).await;

                wait_for("graceful cancel delivered", || {
                    !f.cancels.lock().unwrap().is_empty()
                });
                assert_eq!(f.cancel_summary(), [(0, 5, f.victim.run_attempt)]);
                let job = f.cm.get_job(f.victim.job_id).unwrap();
                assert_eq!(job.state, JobState::Pending);
                assert_eq!(job.preempted_by, Some(f.hunter.job_id));
                assert!(job.preempt_pending.is_none());
            }

            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn grace_finalizer_skips_a_stale_attempt() {
                let f = victim_in_grace(PreemptMode::Cancel, None).await;
                let mut snapshot: serde_json::Value =
                    serde_json::from_slice(&f.cm.snapshot_state().unwrap()).unwrap();
                let pending = snapshot["jobs"]
                    .as_array_mut()
                    .unwrap()
                    .iter_mut()
                    .map(|job| &mut job["preempt_pending"])
                    .find(|pending| !pending.is_null())
                    .expect("the victim carries its grace");
                pending["run_attempt"] = (f.victim.run_attempt + 1).into();
                let dir = TempDir::new().unwrap();
                let restored = test_cluster_with_config(&dir, preempting_config("cancel")).await;
                restored
                    .restore_from_snapshot(&serde_json::to_vec(&snapshot).unwrap())
                    .unwrap();
                finalize_expired_graces(&restored, f.deadline()).await;

                let job = restored.get_job(f.victim.job_id).unwrap();
                assert_eq!(job.state, JobState::Running);
                assert!(job.preempt_pending.is_some());
                assert!(f.cancels.lock().unwrap().is_empty());
            }

            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn new_leader_finalizes_from_replicated_state() {
                let f = victim_in_grace(PreemptMode::Cancel, None).await;
                let snapshot = f.cm.snapshot_state().unwrap();
                let dir = TempDir::new().unwrap();
                let successor = test_cluster_with_config(&dir, preempting_config("cancel")).await;
                successor.restore_from_snapshot(&snapshot).unwrap();
                finalize_expired_graces(&successor, f.deadline()).await;

                wait_for("graceful cancel delivered", || {
                    !f.cancels.lock().unwrap().is_empty()
                });
                assert_eq!(f.cancel_summary(), [(0, 5, f.victim.run_attempt)]);
                let job = successor.get_job(f.victim.job_id).unwrap();
                assert_eq!(job.state, JobState::Completing);
                assert_eq!(job.preempted_by, Some(f.hunter.job_id));
                assert!(
                    f.signals.lock().unwrap().is_empty(),
                    "the warning was sent by the previous leader"
                );
            }

            /// A two-node victim in grace whose `n1` has already reported, and a
            /// bystander job that took over `n1` once it was freed.
            async fn victim_with_a_partial_exit(mode: PreemptMode) -> (PartialExitFixture, Job) {
                let dir = TempDir::new().unwrap();
                let cm = test_cluster_with_config(&dir, preempting_config("cancel")).await;
                let (n1_addr, n1_cancels, _) = spawn_mock_agent_recording_requests().await;
                let (n2_addr, n2_cancels, _) = spawn_mock_agent_recording_requests().await;
                for (node, addr) in [("n1", n1_addr), ("n2", n2_addr)] {
                    register_node_with_capabilities(
                        &cm,
                        node,
                        addr,
                        vec![SIGNAL_JOB_CAPABILITY.into()],
                    );
                }
                insert_qos_pair(&cm, 600);
                let job_id = submit_and_wait(
                    &cm,
                    JobSpec {
                        name: "wide".into(),
                        user: "testuser".into(),
                        work_dir: "/tmp".into(),
                        qos: Some("low".into()),
                        num_nodes: 2,
                        ..Default::default()
                    },
                );
                let per_node = HashMap::from([
                    ("n1".to_string(), ResourceAllocations::with_scalar(1, 0)),
                    ("n2".to_string(), ResourceAllocations::with_scalar(1, 0)),
                ]);
                cm.start_job(
                    job_id,
                    vec!["n1".into(), "n2".into()],
                    ResourceAllocations::with_scalar(2, 0),
                    per_node,
                )
                .unwrap();
                settle(&cm, job_id, JobState::Running);
                let victim = cm.get_job(job_id).unwrap();
                let hunter = submit_preemptor(&cm);
                let signaled_at = Utc::now();
                let pending = pending_due(&victim, &hunter, mode, signaled_at);
                assert!(cm.signal_preemption(pending, job_id).unwrap());
                cm.node_complete(job_id, "n1", 0, 0, victim.run_attempt)
                    .unwrap();
                let bystander = run_victim(&cm, "bystander", "n1", None);
                let victim = cm.get_job(job_id).unwrap();
                let after_deadline = signaled_at + chrono::Duration::seconds(601);
                (
                    PartialExitFixture {
                        _dir: dir,
                        cm,
                        n1_cancels,
                        n2_cancels,
                        hunter,
                        bystander,
                        after_deadline,
                    },
                    victim,
                )
            }

            struct PartialExitFixture {
                /// Keeps the controller's state directory alive for later writes.
                _dir: TempDir,
                cm: Arc<ClusterManager>,
                /// What each node's agent was told to stop.
                n1_cancels: Cancels,
                n2_cancels: Cancels,
                hunter: Job,
                /// Holds one cpu of `n1` after the victim's early exit freed it.
                bystander: Job,
                after_deadline: DateTime<Utc>,
            }

            impl PartialExitFixture {
                fn cpus_in_use(&self, node: &str) -> u32 {
                    self.cm.get_node(node).unwrap().alloc_resources.cpus
                }

                /// The run attempts `n2` was told to stop, once it has been told,
                /// and the number `n1` was told (the node that already reported,
                /// which is spawned first, so it would have arrived by now).
                fn stops_after_deadline(&self) -> (Vec<u32>, usize) {
                    wait_for("the terminate is delivered to n2", || {
                        !self.n2_cancels.lock().unwrap().is_empty()
                    });
                    let n2: Vec<u32> = self
                        .n2_cancels
                        .lock()
                        .unwrap()
                        .iter()
                        .map(|r| r.run_attempt)
                        .collect();
                    (n2, self.n1_cancels.lock().unwrap().len())
                }
            }

            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn the_deadline_preempts_only_the_unreported_nodes() {
                let (f, victim) = victim_with_a_partial_exit(PreemptMode::Cancel).await;
                assert_eq!(victim.state, JobState::Running);
                assert_eq!(victim.held_nodes(), ["n2".to_string()]);
                assert_eq!(f.cpus_in_use("n1"), 1, "the bystander's cpu");
                assert_eq!(f.cpus_in_use("n2"), 1);

                finalize_expired_graces(&f.cm, f.after_deadline).await;

                assert_eq!(
                    f.stops_after_deadline(),
                    (vec![victim.run_attempt], 0),
                    "one terminate, for the node still running"
                );
                let job = f.cm.get_job(victim.job_id).unwrap();
                assert_eq!(job.state, JobState::Completing);
                assert_eq!(job.preempted_by, Some(f.hunter.job_id));
                assert!(job.preempt_pending.is_none());
                assert_eq!(f.cpus_in_use("n1"), 1, "n1 is not subtracted a second time");

                let result =
                    f.cm.node_complete(victim.job_id, "n2", -1, 15, victim.run_attempt)
                        .unwrap();

                assert!(matches!(
                    result,
                    crate::cluster::NodeCompleteResult::AllDone {
                        state: JobState::Preempted,
                        ..
                    }
                ));
                let job = f.cm.get_job(victim.job_id).unwrap();
                assert_eq!(job.state, JobState::Cancelled);
                assert_eq!(job.preempt_mode.as_deref(), Some("Cancel"));
                assert_eq!(f.cpus_in_use("n1"), 1, "still only the bystander");
                assert_eq!(f.cpus_in_use("n2"), 0);
                assert_eq!(
                    f.cm.get_job(f.bystander.job_id).unwrap().state,
                    JobState::Running
                );
            }

            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn the_deadline_requeues_a_partially_exited_requeue_victim() {
                let (f, victim) = victim_with_a_partial_exit(PreemptMode::Requeue).await;

                finalize_expired_graces(&f.cm, f.after_deadline).await;

                assert_eq!(
                    f.stops_after_deadline(),
                    (vec![victim.run_attempt], 0),
                    "one terminate, for the node still running"
                );
                let job = f.cm.get_job(victim.job_id).unwrap();
                assert_eq!(job.state, JobState::Pending);
                assert_eq!(job.preempted_by, Some(f.hunter.job_id));
                assert!(job.preempt_pending.is_none());
                assert!(job.allocated_nodes.is_empty());
                assert_eq!(f.cpus_in_use("n1"), 1, "only the bystander still holds n1");
                assert_eq!(f.cpus_in_use("n2"), 0);
            }

            /// A victim warned for the whole remainder of its 1 minute limit, so the
            /// grace ends at the limit itself, as the cap makes it.
            async fn victim_in_a_capped_grace(mode: PreemptMode) -> GraceFixture {
                victim_in_grace_ending(mode, Some(chrono::Duration::minutes(1)), |victim, _| {
                    victim.start_time.expect("a running job has a start time")
                        + chrono::Duration::minutes(1)
                })
                .await
            }

            fn after_the_final_kill_wait(f: &GraceFixture) -> DateTime<Utc> {
                f.deadline() + chrono::Duration::seconds(5)
            }

            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn time_limit_watchdog_leaves_a_capped_grace_to_the_finalizer_until_its_kill_wait_ends(
            ) {
                let f = victim_in_a_capped_grace(PreemptMode::Cancel).await;
                let still_inside = after_the_final_kill_wait(&f) - chrono::Duration::seconds(1);

                expire_job_if_overdue(&f.cm, &f.victim, still_inside).await;

                let job = f.cm.get_job(f.victim.job_id).unwrap();
                assert_eq!(job.state, JobState::Running);
                assert!(job.preempt_pending.is_some());
                assert!(f.cancels.lock().unwrap().is_empty());
            }

            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn time_limit_watchdog_expires_a_capped_grace_the_finalizer_never_ended() {
                let f = victim_in_a_capped_grace(PreemptMode::Cancel).await;

                expire_job_if_overdue(&f.cm, &f.victim, after_the_final_kill_wait(&f)).await;

                wait_for("graceful cancel delivered", || {
                    !f.cancels.lock().unwrap().is_empty()
                });
                let job = f.cm.get_job(f.victim.job_id).unwrap();
                assert_eq!(job.state, JobState::Completing);
                assert!(job.time_limit_signaled_at.is_some());
                assert!(job.preempt_pending.is_none());
            }

            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn time_limit_watchdog_expires_a_grace_whose_time_limit_was_lowered_after_it_started(
            ) {
                let f =
                    victim_in_grace(PreemptMode::Cancel, Some(chrono::Duration::hours(1))).await;
                let mut lowered = f.victim.clone();
                lowered.spec.time_limit = Some(chrono::Duration::minutes(1));

                expire_job_if_overdue(&f.cm, &lowered, f.deadline() + chrono::Duration::seconds(5))
                    .await;

                let job = f.cm.get_job(f.victim.job_id).unwrap();
                assert_eq!(job.state, JobState::Completing);
                assert!(job.time_limit_signaled_at.is_some());
            }

            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn inactive_watchdog_skips_an_in_grace_job_until_its_kill_wait_ends() {
                let f = victim_in_grace(PreemptMode::Cancel, None).await;
                let still_inside = after_the_final_kill_wait(&f) - chrono::Duration::seconds(1);

                reap_inactive_job(&f.cm, &f.victim, 300, still_inside).await;

                let job = f.cm.get_job(f.victim.job_id).unwrap();
                assert_eq!(job.state, JobState::Running);
                assert!(job.preempt_pending.is_some());
                assert!(f.cancels.lock().unwrap().is_empty());
            }

            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn inactive_watchdog_expires_a_grace_the_finalizer_never_ended() {
                let f = victim_in_grace(PreemptMode::Cancel, None).await;

                reap_inactive_job(&f.cm, &f.victim, 300, after_the_final_kill_wait(&f)).await;

                let job = f.cm.get_job(f.victim.job_id).unwrap();
                assert_eq!(job.state, JobState::Completing);
                assert!(job.time_limit_signaled_at.is_some());
            }
        }
    }

    #[test]
    fn job_preempt_mode_qos_override_wins_over_partition() {
        use spur_core::accounting::QosPreemptMode;
        use spur_core::partition::PreemptMode;
        let parts = vec![partition_with_mode("gpu", PreemptMode::Cancel)];
        let qos = qos_with_mode(QosPreemptMode::Requeue);
        assert_eq!(
            job_preempt_mode(&job_in_partitions("gpu"), &parts, &qos),
            PreemptMode::Requeue
        );
    }

    #[test]
    fn job_preempt_mode_qos_unset_falls_back_to_partition() {
        use spur_core::partition::PreemptMode;
        let parts = vec![partition_with_mode("gpu", PreemptMode::Cancel)];
        assert_eq!(
            job_preempt_mode(&job_in_partitions("gpu"), &parts, &no_qos_override()),
            PreemptMode::Cancel
        );
    }

    #[test]
    fn job_preempt_mode_qos_explicit_off_is_hard_stop() {
        use spur_core::accounting::QosPreemptMode;
        use spur_core::partition::PreemptMode;
        let parts = vec![partition_with_mode("gpu", PreemptMode::Cancel)];
        let qos = qos_with_mode(QosPreemptMode::Off);
        assert_eq!(
            job_preempt_mode(&job_in_partitions("gpu"), &parts, &qos),
            PreemptMode::Off
        );
    }
}
