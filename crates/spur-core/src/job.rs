// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use thiserror::Error;

use crate::burst_buffer::BbStageState;
use crate::launch_kind::{AllocationOrigin, LaunchKind};
use crate::resource::ResourceAllocations;

/// Unique job identifier assigned by the controller.
pub type JobId = u32;

/// Base priority assigned to a job that does not request one explicitly.
/// Non-zero so the multiplicative effective-priority formula (fair-share, age,
/// partition tier) has a factor to scale, rather than collapsing to the floor.
pub const DEFAULT_PRIORITY: u32 = 1000;

/// Job states matching Slurm's state model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum JobState {
    Pending,
    Running,
    Completing,
    Completed,
    Failed,
    Cancelled,
    Timeout,
    NodeFail,
    Preempted,
    Suspended,
    Deadline,
    OutOfMemory,
    /// Finalized end-of-run for an admin requeue; like `Preempted`, the run is
    /// over but the job returns to `Pending` rather than staying terminal.
    Requeued,
}

/// Sentinel bit spurd OR's into a completion `signal` for an OOM kill, so the
/// controller maps it to `JobState::OutOfMemory`; low bits keep the real signal.
pub const OOM_SIGNAL_FLAG: i32 = 0x1000;

/// How long a launch stays admissible. The controller stamps each launch's expiry
/// with it; the agent keeps a cutoff this long so no launch it refuses outlives it.
pub const LAUNCH_LIFETIME_MS: u64 = 120_000;

/// Which run of a job something names. Attempts start at 1, so a caller holding
/// only a job id has to widen deliberately rather than pass a zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RunKey {
    job_id: JobId,
    run_attempt: Option<u32>,
}

impl RunKey {
    /// `None` for attempt 0: it names no run, so a caller that meant every
    /// attempt has to say so and one that did not has an error to report.
    pub fn new(job_id: JobId, run_attempt: u32) -> Option<Self> {
        (run_attempt > 0).then_some(Self {
            job_id,
            run_attempt: Some(run_attempt),
        })
    }

    /// Every attempt of a job, for callers that genuinely have no one attempt to
    /// name. Widening is the whole risk, so it is spelled out at the call site.
    pub fn any_attempt(job_id: JobId) -> Self {
        Self {
            job_id,
            run_attempt: None,
        }
    }

    pub fn job_id(self) -> JobId {
        self.job_id
    }

    /// The attempt this key names, or `None` when it names all of them. Anything
    /// keyed per attempt must refuse the widened form rather than invent one.
    pub fn attempt(self) -> Option<u32> {
        self.run_attempt
    }

    /// Whether `attempt` is one this key names. A widened key names them all.
    pub fn names_attempt(self, attempt: u32) -> bool {
        self.run_attempt.is_none_or(|named| named == attempt)
    }
}

/// What a node's record says about a claim it still holds, as carried on the
/// wire. Only what the record answers for: runtime evidence is a separate question.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LedgerDisposition {
    /// A live claim with nothing decided about it yet.
    Held,
    /// Teardown has finished and the slice has not gone back. Nothing is left
    /// running under it, so the claim is waiting on an answer, not on a payload.
    OverButCharged,
    /// The agent is preserving evidence it cannot resolve on its own.
    Unresolved,
}

impl LedgerDisposition {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Held => "held",
            Self::OverButCharged => "over_but_charged",
            Self::Unresolved => "unresolved",
        }
    }

    /// `None` for an unknown name (only a newer agent sends one): treat as "cannot
    /// act", never an ordinary claim. A pre-field agent sends nothing, i.e. held.
    pub fn from_wire(disposition: &str) -> Option<Self> {
        match disposition {
            "" | "held" => Some(Self::Held),
            "over_but_charged" => Some(Self::OverButCharged),
            "unresolved" => Some(Self::Unresolved),
            _ => None,
        }
    }

    /// Whether the agent has already accounted for this run itself. Its slice is
    /// owed back, not held by a payload a signal would reach.
    pub fn already_accounted_for(self) -> bool {
        matches!(self, Self::OverButCharged | Self::Unresolved)
    }

    /// Whether a claim the controller has no record of may be answered by
    /// settling it. Only a finished teardown proves there is nothing to end first.
    pub fn may_be_settled(self) -> bool {
        matches!(self, Self::OverButCharged)
    }
}

impl std::fmt::Display for RunKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.run_attempt {
            Some(attempt) => write!(f, "{}.{attempt}", self.job_id),
            None => write!(f, "{}.*", self.job_id),
        }
    }
}

impl JobState {
    /// Short code used in squeue output (matches Slurm).
    pub fn code(&self) -> &'static str {
        match self {
            Self::Pending => "PD",
            Self::Running => "R",
            Self::Completing => "CG",
            Self::Completed => "CD",
            Self::Failed => "F",
            Self::Cancelled => "CA",
            Self::Timeout => "TO",
            Self::NodeFail => "NF",
            Self::Preempted => "PR",
            Self::Suspended => "S",
            Self::Deadline => "DL",
            Self::OutOfMemory => "OOM",
            Self::Requeued => "RQ",
        }
    }

    /// Full display name (matches Slurm).
    pub fn display(&self) -> &'static str {
        match self {
            Self::Pending => "PENDING",
            Self::Running => "RUNNING",
            Self::Completing => "COMPLETING",
            Self::Completed => "COMPLETED",
            Self::Failed => "FAILED",
            Self::Cancelled => "CANCELLED",
            Self::Timeout => "TIMEOUT",
            Self::NodeFail => "NODE_FAIL",
            Self::Preempted => "PREEMPTED",
            Self::Suspended => "SUSPENDED",
            Self::Deadline => "DEADLINE",
            Self::OutOfMemory => "OUT_OF_MEMORY",
            Self::Requeued => "REQUEUED",
        }
    }

    /// Rank for `squeue -S t` in Slurm's base state order (SUSPENDED after RUNNING),
    /// which is not the enum's declaration order — hence an explicit match.
    pub fn sort_rank(&self) -> u8 {
        match self {
            Self::Pending => 0,
            Self::Running => 1,
            Self::Suspended => 2,
            Self::Completing => 3,
            Self::Completed => 4,
            Self::Cancelled => 5,
            Self::Failed => 6,
            Self::Timeout => 7,
            Self::NodeFail => 8,
            Self::Preempted => 9,
            Self::Deadline => 10,
            Self::OutOfMemory => 11,
            Self::Requeued => 12,
        }
    }

    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            Self::Completed
                | Self::Failed
                | Self::Cancelled
                | Self::Timeout
                | Self::NodeFail
                | Self::Deadline
                | Self::OutOfMemory
        )
    }

    pub fn is_active(&self) -> bool {
        matches!(self, Self::Running | Self::Completing | Self::Suspended)
    }

    /// End of a run: `is_terminal()` plus `Preempted` and `Requeued`, which
    /// finalize the current run but return the job to `Pending`.
    /// Distinct from `is_terminal()`, whose semantics must not shift.
    pub fn is_finalized(&self) -> bool {
        self.is_terminal() || matches!(self, Self::Preempted | Self::Requeued)
    }

    /// Per-node completion state implied by one exit code.
    pub fn completion_state_for_exit_code(exit_code: i32) -> Self {
        if exit_code == 0 {
            Self::Completed
        } else {
            Self::Failed
        }
    }

    /// Validate `ReportJobStatusRequest.state` for per-node completion reports.
    ///
    /// Only `Completed` and `Failed` are valid; state must match `exit_code`.
    pub fn validate_completion_report_state(
        reported: Self,
        exit_code: i32,
    ) -> Result<(), CompletionReportStateError> {
        match reported {
            Self::Completed | Self::Failed => {
                let expected = Self::completion_state_for_exit_code(exit_code);
                if reported == expected {
                    Ok(())
                } else {
                    Err(CompletionReportStateError::InvalidStateForExitCode {
                        reported,
                        exit_code,
                        expected,
                    })
                }
            }
            _ => Err(CompletionReportStateError::InvalidCompletionState { reported }),
        }
    }

    /// Every core variant, in proto discriminant order for iteration only.
    pub const ALL: [JobState; 13] = [
        Self::Pending,
        Self::Running,
        Self::Completing,
        Self::Completed,
        Self::Failed,
        Self::Cancelled,
        Self::Timeout,
        Self::NodeFail,
        Self::Preempted,
        Self::Suspended,
        Self::Deadline,
        Self::OutOfMemory,
        Self::Requeued,
    ];

    pub const COUNT: usize = Self::ALL.len();

    /// Convert a prost `JobState` enum to core.
    pub fn from_proto(p: spur_proto::proto::JobState) -> Self {
        match p {
            spur_proto::proto::JobState::JobPending => Self::Pending,
            spur_proto::proto::JobState::JobRunning => Self::Running,
            spur_proto::proto::JobState::JobCompleting => Self::Completing,
            spur_proto::proto::JobState::JobCompleted => Self::Completed,
            spur_proto::proto::JobState::JobFailed => Self::Failed,
            spur_proto::proto::JobState::JobCancelled => Self::Cancelled,
            spur_proto::proto::JobState::JobTimeout => Self::Timeout,
            spur_proto::proto::JobState::JobNodeFail => Self::NodeFail,
            spur_proto::proto::JobState::JobPreempted => Self::Preempted,
            spur_proto::proto::JobState::JobSuspended => Self::Suspended,
            spur_proto::proto::JobState::JobDeadline => Self::Deadline,
            spur_proto::proto::JobState::JobOutOfMemory => Self::OutOfMemory,
            spur_proto::proto::JobState::JobRequeued => Self::Requeued,
        }
    }

    /// Convert core state to prost `JobState`.
    pub fn to_proto(self) -> spur_proto::proto::JobState {
        match self {
            Self::Pending => spur_proto::proto::JobState::JobPending,
            Self::Running => spur_proto::proto::JobState::JobRunning,
            Self::Completing => spur_proto::proto::JobState::JobCompleting,
            Self::Completed => spur_proto::proto::JobState::JobCompleted,
            Self::Failed => spur_proto::proto::JobState::JobFailed,
            Self::Cancelled => spur_proto::proto::JobState::JobCancelled,
            Self::Timeout => spur_proto::proto::JobState::JobTimeout,
            Self::NodeFail => spur_proto::proto::JobState::JobNodeFail,
            Self::Preempted => spur_proto::proto::JobState::JobPreempted,
            Self::Suspended => spur_proto::proto::JobState::JobSuspended,
            Self::Deadline => spur_proto::proto::JobState::JobDeadline,
            Self::OutOfMemory => spur_proto::proto::JobState::JobOutOfMemory,
            Self::Requeued => spur_proto::proto::JobState::JobRequeued,
        }
    }

    /// Convert a proto wire discriminant to core.
    pub fn from_proto_i32(v: i32) -> Option<Self> {
        spur_proto::proto::JobState::try_from(v)
            .ok()
            .map(Self::from_proto)
    }

    /// Core state as proto wire discriminant.
    pub fn to_proto_i32(self) -> i32 {
        self.to_proto() as i32
    }

    /// Parse from a Slurm state code ("PD", "R") or full name ("PENDING", "RUNNING").
    pub fn from_code_or_name(s: &str) -> Option<Self> {
        let upper = s.to_uppercase();
        Self::ALL
            .iter()
            .find(|st| st.code() == upper || st.display() == upper)
            .copied()
    }
}

impl std::fmt::Display for JobState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.display())
    }
}

/// Reason a job is pending.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum PendingReason {
    #[default]
    None,
    Priority,
    Resources,
    PartitionDown,
    PartitionNodeLimit,
    /// Placing the job would push a partition past its `max_tres_per_node` cap. No Slurm
    /// counterpart; the numbers go in `pending_reason_desc`.
    PartitionTresLimit,
    PartitionTimeLimit,
    Dependency,
    NodeDown,
    Held,
    QoSMaxJobsPerUser,
    ReqNodeNotAvail,
    BeginTime,
    DeadLine,
    /// Slurm's `FAIL_TIMEOUT`: the run ended because it exhausted its wall-clock
    /// time limit. Sibling of `DeadLine`, which fires before the job ever starts.
    TimeLimit,
    Licenses,
    JobArrayTaskLimit,
    NonZeroExitCode,
    RaisedSignal,
    JobLaunchFailure,
    JobHeldAdmin,
    BadConstraints,
    PartitionInactive,
    PartitionConfig,
    DependencyNeverSatisfied,
    InvalidAccount,
    InvalidQOS,
    BootFail,
    OutOfMemory,

    // Slurm 25.11 reason-code parity additions; each maps to a WAIT_*/FAIL_*
    // reason, with the byte-exact Slurm string in display(). Only reasons with
    // a live emission path are landed here; the rest are added alongside their
    // enforcement logic to avoid dead variants accreting in the
    // Raft-snapshot deserialization contract.
    Reservation,
    QosMaxCpuPerJobLimit,
    QosMaxWallDurationPerJobLimit,
    QosMaxMemoryPerJob,
    QosMaxCpuPerUserLimit,
    QosMaxNodePerUserLimit,
    QosMaxMemoryPerUser,
    QosMaxSubmitJobPerUserLimit,
    QosMaxNodePerJobLimit,
    QosMaxGpuPerJobLimit,
    QosMaxGpuPerUserLimit,
    QosGrpCpuLimit,
    QosGrpMemLimit,
    QosGrpNodeLimit,
    QosGrpGpuLimit,
    QosGrpWallLimit,
    BurstBufferResources,
    BurstBufferStageIn,
    ReservedMaintenance,
    ReservationDeleted,
    JobHoldMaxRequeue,

    // Account/association-level limit parity (mirrors the QOS additions
    // above, one layer up the hierarchy: `AccountLimits` on an association).
    AssocMaxJobsLimit,
    AssocMaxSubmitJobLimit,
    AssocMaxCpuPerJobLimit,
    AssocMaxNodePerJobLimit,
    AssocMaxMemPerJob,
    AssocMaxGpuPerJobLimit,
    AssocGrpCpuLimit,
    AssocGrpNodeLimit,
    AssocGrpMemLimit,
    AssocGrpGpuLimit,
    AssocMaxWallDurationPerJobLimit,

    // Submit-count group limits (deny unconditionally at submission).
    AssocGrpSubmitJobsLimit,
    QosGrpSubmitJobsLimit,
    QosMaxSubmitJobPerAccountLimit,
    K8sReserved,

    /// Job was preempted and is now pending (requeue mode) or terminal (cancel mode).
    /// Replaces `BeginTime` as the pending reason for preempted-requeued jobs so the
    /// reason string is unambiguous.
    Preempted,

    /// Accounting is enabled but its caches hold no snapshot, so the job's QOS or
    /// association limits cannot be read. Has no Slurm counterpart: Slurm keeps its
    /// association state on disk and refuses to start without it, so it never
    /// schedules in this state to begin with.
    AccountingUnavailable,

    /// No eligible node could host the request even when completely empty, so
    /// neither waiting nor preemption can place it. Re-derived every pass.
    NodeConfigUnavailable,
}

impl PendingReason {
    /// True when the job is held and must not be scheduled until released.
    pub fn is_scheduling_hold(&self) -> bool {
        matches!(
            self,
            Self::Held | Self::JobHeldAdmin | Self::JobHoldMaxRequeue | Self::ReservationDeleted
        )
    }

    /// True when this reason is set alongside a `begin_time` hold to explain it.
    /// Any other reason on a held job is unrelated to the hold, so recomputing
    /// it loses nothing.
    pub fn explains_begin_hold(&self) -> bool {
        matches!(
            self,
            Self::BeginTime | Self::JobLaunchFailure | Self::Preempted
        )
    }

    pub fn display(&self) -> &'static str {
        match self {
            Self::None => "None",
            Self::Priority => "Priority",
            Self::Resources => "Resources",
            Self::PartitionDown => "PartitionDown",
            Self::PartitionNodeLimit => "PartitionNodeLimit",
            Self::PartitionTresLimit => "PartitionTresLimit",
            Self::PartitionTimeLimit => "PartitionTimeLimit",
            Self::Dependency => "Dependency",
            Self::NodeDown => "NodeDown",
            Self::Held => "JobHeldUser",
            Self::QoSMaxJobsPerUser => "QOSMaxJobsPerUserLimit",
            Self::ReqNodeNotAvail => "ReqNodeNotAvail",
            Self::BeginTime => "BeginTime",
            Self::DeadLine => "DeadLine",
            Self::TimeLimit => "TimeLimit",
            Self::Licenses => "Licenses",
            Self::JobArrayTaskLimit => "JobArrayTaskLimit",
            Self::NonZeroExitCode => "NonZeroExitCode",
            Self::RaisedSignal => "RaisedSignal",
            Self::JobLaunchFailure => "JobLaunchFailure",
            Self::JobHeldAdmin => "JobHeldAdmin",
            Self::BadConstraints => "BadConstraints",
            Self::PartitionInactive => "PartitionInactive",
            Self::PartitionConfig => "PartitionConfig",
            Self::DependencyNeverSatisfied => "DependencyNeverSatisfied",
            Self::InvalidAccount => "InvalidAccount",
            Self::InvalidQOS => "InvalidQOS",
            Self::BootFail => "BootFailure",
            Self::OutOfMemory => "OutOfMemory",
            Self::Reservation => "Reservation",
            Self::QosMaxCpuPerJobLimit => "QOSMaxCpuPerJobLimit",
            Self::QosMaxWallDurationPerJobLimit => "QOSMaxWallDurationPerJobLimit",
            Self::QosMaxMemoryPerJob => "QOSMaxMemoryPerJob",
            Self::QosMaxCpuPerUserLimit => "QOSMaxCpuPerUserLimit",
            Self::QosMaxNodePerUserLimit => "QOSMaxNodePerUserLimit",
            Self::QosMaxMemoryPerUser => "QOSMaxMemoryPerUser",
            Self::QosMaxSubmitJobPerUserLimit => "QOSMaxSubmitJobPerUserLimit",
            Self::QosMaxNodePerJobLimit => "QOSMaxNodePerJobLimit",
            Self::QosMaxGpuPerJobLimit => "QOSMaxGRESPerJob",
            Self::QosMaxGpuPerUserLimit => "QOSMaxGRESPerUser",
            Self::QosGrpCpuLimit => "QOSGrpCpuLimit",
            Self::QosGrpMemLimit => "QOSGrpMemLimit",
            Self::QosGrpNodeLimit => "QOSGrpNodeLimit",
            Self::QosGrpGpuLimit => "QOSGrpGRES",
            Self::QosGrpWallLimit => "QOSGrpWallLimit",
            Self::BurstBufferResources => "BurstBufferResources",
            Self::BurstBufferStageIn => "BurstBufferStageIn",
            Self::ReservedMaintenance => "ReqNodeNotAvail, Reserved for maintenance",
            Self::ReservationDeleted => "ReservationDeleted",
            Self::JobHoldMaxRequeue => "JobHoldMaxRequeue",
            Self::AssocMaxJobsLimit => "AssocMaxJobsLimit",
            Self::AssocMaxSubmitJobLimit => "AssocMaxSubmitJobLimit",
            Self::AssocMaxCpuPerJobLimit => "AssocMaxCpuPerJobLimit",
            Self::AssocMaxNodePerJobLimit => "AssocMaxNodePerJobLimit",
            Self::AssocMaxMemPerJob => "AssocMaxMemPerJob",
            Self::AssocMaxGpuPerJobLimit => "AssocMaxGRESPerJob",
            Self::AssocGrpCpuLimit => "AssocGrpCpuLimit",
            Self::AssocGrpNodeLimit => "AssocGrpNodeLimit",
            Self::AssocGrpMemLimit => "AssocGrpMemLimit",
            Self::AssocGrpGpuLimit => "AssocGrpGRES",
            Self::AssocMaxWallDurationPerJobLimit => "AssocMaxWallDurationPerJobLimit",
            Self::AssocGrpSubmitJobsLimit => "AssocGrpSubmitJobsLimit",
            Self::QosGrpSubmitJobsLimit => "QOSGrpSubmitJobsLimit",
            Self::QosMaxSubmitJobPerAccountLimit => "MaxSubmitJobsPerAccount",
            Self::K8sReserved => "ReqNodeNotAvail, Reserved for Kubernetes cluster",
            Self::Preempted => "Preempted",
            Self::AccountingUnavailable => "AccountingUnavailable",
            Self::NodeConfigUnavailable => {
                "ReqNodeNotAvail, Requested node configuration is not available"
            }
        }
    }

    /// Human-readable explanation for a submit-time denial, shown alongside the
    /// exact Slurm code (which `display()` yields for squeue scrapers). Reasons
    /// outside the submit gate fall back to a generic phrase.
    pub fn submit_denial_message(&self) -> &'static str {
        match self {
            Self::AssocMaxSubmitJobLimit => {
                "you have reached the maximum submitted (pending + running) jobs for your association"
            }
            Self::AssocGrpSubmitJobsLimit => {
                "your association has reached its aggregate submitted-jobs limit"
            }
            Self::AssocMaxWallDurationPerJobLimit => {
                "the requested wall time exceeds your association's per-job limit"
            }
            Self::QosMaxSubmitJobPerUserLimit => {
                "you have reached the QOS limit on submitted jobs per user"
            }
            Self::QosMaxSubmitJobPerAccountLimit => {
                "your account has reached the QOS limit on submitted jobs per account"
            }
            Self::QosGrpSubmitJobsLimit => {
                "the QOS has reached its aggregate submitted-jobs limit"
            }
            Self::QosMaxWallDurationPerJobLimit => {
                "the requested wall time exceeds the QOS per-job limit"
            }
            _ => "the job exceeds a configured accounting or QOS limit",
        }
    }
}

impl std::fmt::Display for PendingReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.display())
    }
}

/// One partition cap a job would overshoot on one node. `mem` values are MiB.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartitionTresOvershoot {
    pub node: String,
    pub resource: String,
    pub used: u64,
    pub requested: u64,
    pub limit: u64,
}

impl PartitionTresOvershoot {
    fn total(&self) -> u64 {
        self.used.saturating_add(self.requested)
    }

    fn is_over(&self) -> bool {
        self.total() > self.limit
    }

    fn report_key(&self) -> (u8, &str) {
        (
            crate::partition::tres_key_report_rank(&self.resource),
            &self.resource,
        )
    }

    /// Overshoot relative to the limit, so nodes reported on different
    /// resources compare without mixing units (CPUs vs. MiB).
    fn relative_excess_cmp(&self, other: &Self) -> std::cmp::Ordering {
        let excess = |o: &Self| u128::from(o.total() - o.limit);
        let limit = |o: &Self| u128::from(o.limit.max(1));
        (excess(self) * limit(other)).cmp(&(excess(other) * limit(self)))
    }
}

/// `pending_reason_desc` for [`PendingReason::PartitionTresLimit`]: the node closest to
/// fitting, its first over-limit key, and how many others are blocked; `None` if none is over.
pub fn partition_tres_limit_desc(
    partition: &str,
    overshoots: &[PartitionTresOvershoot],
) -> Option<String> {
    let mut per_node: BTreeMap<&str, &PartitionTresOvershoot> = BTreeMap::new();
    for o in overshoots.iter().filter(|o| o.is_over()) {
        per_node
            .entry(&o.node)
            .and_modify(|cur| {
                if o.report_key() < cur.report_key() {
                    *cur = o;
                }
            })
            .or_insert(o);
    }
    let closest = per_node
        .values()
        .min_by(|a, b| a.relative_excess_cmp(b).then_with(|| a.node.cmp(&b.node)))?;
    let others = per_node.len() - 1;

    let values = [
        closest.used,
        closest.requested,
        closest.total(),
        closest.limit,
    ];
    let is_mem = closest.resource == crate::partition::TRES_MEM;
    let unit = match is_mem {
        false => None,
        true if values.iter().all(|v| v.is_multiple_of(1024)) => Some(("G", 1024)),
        true => Some(("M", 1)),
    };
    let [used, requested, total, limit] = values.map(|v| match unit {
        Some((suffix, div)) => format!("{}{suffix}", v / div),
        None => v.to_string(),
    });
    let kind = if is_mem { " memory" } else { "" };
    let mut desc = format!(
        "Partition {partition}{kind} limit reached on {}: {} {used} in use + {requested} requested = {total} > max {limit}",
        closest.node, closest.resource,
    );
    if others > 0 {
        let noun = if others == 1 { "node" } else { "nodes" };
        desc.push_str(&format!(" ({others} other {noun} also over limit)"));
    }
    Some(desc)
}

/// Slurm `--switches=count[@time]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwitchRequest {
    /// Most leaf switches the allocation may span.
    pub count: u32,
    /// Seconds to wait for such an allocation before taking any. Resolved
    /// against `max_switch_wait_secs` at submit, so it is set on stored jobs.
    #[serde(default)]
    pub max_wait_secs: Option<u32>,
}

impl SwitchRequest {
    /// Parse `count[@time]`, with `time` in any Slurm time format.
    pub fn parse(value: &str) -> Result<Self, String> {
        let (count, wait) = match value.split_once('@') {
            Some((count, wait)) => (count, Some(wait)),
            None => (value, None),
        };
        let count = count
            .trim()
            .parse::<u32>()
            .ok()
            .filter(|&count| count > 0)
            .ok_or_else(|| format!("invalid switch count in '{value}'"))?;
        let max_wait_secs = wait
            .map(|wait| {
                crate::config::parse_time_seconds(wait)
                    .and_then(|secs| u32::try_from(secs).ok())
                    .ok_or_else(|| format!("invalid switch wait time in '{value}'"))
            })
            .transpose()?;
        Ok(Self {
            count,
            max_wait_secs,
        })
    }

    /// Cap the wait at `max_secs`, Slurm's `max_switch_wait`; an unset wait
    /// takes the cap.
    pub fn capped(self, max_secs: u32) -> Self {
        Self {
            max_wait_secs: Some(self.max_wait_secs.map_or(max_secs, |w| w.min(max_secs))),
            ..self
        }
    }

    /// When a wait that began at `since` ends.
    pub fn wait_ends(&self, since: DateTime<Utc>) -> DateTime<Utc> {
        since + chrono::Duration::seconds(i64::from(self.max_wait_secs.unwrap_or(0)))
    }
}

/// Job specification submitted by the user.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobSpec {
    /// Leader-stamped submission identity; absent in pre-upgrade entries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submitted_at: Option<DateTime<Utc>>,
    pub name: String,
    pub partition: Option<String>,
    pub account: Option<String>,
    pub user: String,
    pub uid: u32,
    pub gid: u32,

    // Resources
    pub num_nodes: u32,
    pub num_tasks: u32,
    pub tasks_per_node: Option<u32>,
    pub cpus_per_task: u32,
    pub memory_per_node_mb: Option<u64>,
    pub memory_per_cpu_mb: Option<u64>,
    /// Memory per allocated GPU (MiB): `--mem-per-gpu`, or a partition's
    /// `def_mem_per_gpu` when the job names no memory.
    #[serde(default)]
    pub memory_per_gpu_mb: Option<u64>,
    /// CPUs per allocated GPU (`--cpus-per-gpu`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpus_per_gpu: Option<u32>,
    /// `-c` was not given, so `cpus_per_task` holds the default 1 and a
    /// `def_cpu_per_gpu` may apply. Resolved at submit, never persisted.
    #[serde(skip)]
    pub cpus_per_task_unset: bool,
    pub gres: Vec<String>,
    /// GPU requests. At most one is set (see `gpu_request::resolve_gpu_demand`).
    /// `gpus` = total across the job, the others are per-node / per-task. A
    /// `gpu:` entry in `gres` is treated as an implicit `gpus_per_node`.
    #[serde(default)]
    pub gpus: Option<crate::gpu_request::GpuRequest>,
    #[serde(default)]
    pub gpus_per_node: Option<crate::gpu_request::GpuRequest>,
    #[serde(default)]
    pub gpus_per_task: Option<crate::gpu_request::GpuRequest>,

    // Execution
    pub script: Option<String>,
    pub argv: Vec<String>,
    #[serde(default)]
    pub script_args: Vec<String>,
    pub work_dir: String,
    pub stdout_path: Option<String>,
    pub stderr_path: Option<String>,
    pub stdin_path: Option<String>,
    pub environment: HashMap<String, String>,

    // Time
    /// Zero to [`MAX_TIME_LIMIT`](crate::time_limit::MAX_TIME_LIMIT), so a date can have it added.
    #[serde(default, deserialize_with = "crate::time_limit::deserialize_stored")]
    pub time_limit: Option<chrono::Duration>,
    pub time_min: Option<chrono::Duration>,

    // Scheduling
    pub qos: Option<String>,
    /// Explicit base priority request; `None` means "unset", resolved to
    /// [`DEFAULT_PRIORITY`] in [`Job::new`] (except when `hold` is set, which
    /// forces base priority to 0). Not the effective priority the scheduler
    /// ranks on (that is derived from this each cycle).
    pub priority: Option<u32>,
    pub reservation: Option<String>,
    pub dependency: Vec<String>,
    pub nodelist: Option<String>,
    pub exclude: Option<String>,
    /// Node features and optional same(gpu.fabric_domain_id) placement constraint.
    pub constraint: Option<String>,

    // MPI
    pub mpi: Option<String>,
    pub distribution: Option<String>,

    // Heterogeneous jobs
    pub het_group: Option<u32>,

    // Array
    pub array_spec: Option<String>,
    #[serde(default)]
    pub array_job_id: Option<JobId>,
    #[serde(default)]
    pub array_task_id: Option<u32>,
    #[serde(default)]
    pub array_max_concurrent: Option<u32>,

    // Flags
    pub requeue: bool,
    pub exclusive: bool,
    pub hold: bool,
    pub interactive: bool,
    /// Standalone srun: reserve nodes without a batch script; user command
    /// runs as a job step after allocation.
    #[serde(default)]
    pub srun_job: bool,
    pub mail_type: Vec<String>,
    pub mail_user: Option<String>,
    pub comment: Option<String>,
    pub wckey: Option<String>,

    // Container
    pub container_image: Option<String>,
    pub container_mounts: Vec<String>,
    pub container_workdir: Option<String>,
    pub container_name: Option<String>,
    pub container_readonly: bool,
    pub container_mount_home: bool,
    pub container_env: HashMap<String, String>,
    pub container_entrypoint: Option<String>,
    pub container_remap_root: bool,
    #[serde(default)]
    pub container_auth_socket: bool,

    // Burst buffer
    pub burst_buffer: Option<String>,

    // Deferred scheduling
    /// Earliest time the job is eligible to start.
    pub begin_time: Option<DateTime<Utc>>,
    /// If still pending after this time, cancel the job.
    pub deadline: Option<DateTime<Utc>>,

    // Scheduling strategy
    /// Spread job across least-loaded nodes.
    pub spread_job: bool,
    /// Topology-aware scheduling: "tree" (minimize switch hops) or
    /// "block" (prefer one block). None = default (no topology preference).
    pub topology: Option<String>,
    /// `--switches=count[@time]`: the most leaf switches an enforced tree
    /// placement may use while the job waits for one.
    #[serde(default)]
    pub switches: Option<SwitchRequest>,
    /// `--segment`: nodes per segment of a block topology allocation; unset
    /// takes the partition's `def_segment_size`.
    #[serde(default)]
    pub segment_size: Option<u32>,
    /// `--spread-segments`: segments never share a base block.
    #[serde(default)]
    pub spread_segments: bool,
    /// `--consolidate-segments`: every segment inside one block that holds
    /// the whole job.
    #[serde(default)]
    pub consolidate_segments: bool,
    /// `--exclusive=topo`: the job's base blocks hold no other job. Implies
    /// `exclusive`.
    #[serde(default)]
    pub exclusive_topo: bool,

    // Kubernetes pod options
    /// Enable host networking for the pod (for RDMA/NCCL).
    pub host_network: bool,
    /// Run container in privileged mode.
    pub privileged: bool,
    /// Enable host IPC namespace sharing (for NCCL shared memory).
    pub host_ipc: bool,
    /// Shared memory size (e.g., "64Gi"). Mounted as emptyDir at /dev/shm.
    pub shm_size: Option<String>,
    /// Extra device plugin resources (e.g., {"rdma/devices": "1"}).
    pub extra_resources: std::collections::HashMap<String, String>,

    // Output mode
    /// How to open stdout/stderr files: "truncate" (default) or "append".
    pub open_mode: Option<String>,

    // Interactive PTY
    #[serde(default)]
    pub pty: bool,

    /// Submit command line as invoked, shell-quoted by the CLI so word
    /// boundaries survive. Client-asserted, so advisory rather than audit.
    #[serde(default)]
    pub submit_line: Option<String>,

    /// The submitting client sends inactivity keepalives and accepts having its
    /// allocation reaped once silent past `InactiveLimit`. First-party
    /// srun/salloc set it; the operator, third-party clients, and pre-v0.9 CLIs
    /// leave it false and stay exempt.
    #[serde(default)]
    pub client_keepalive: bool,

    /// Where the batch script runs; `None` leaves it to the cluster default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub script_placement: Option<crate::script_placement::ScriptPlacement>,

    /// Present when the job is a Kubernetes cluster rather than a batch script.
    #[serde(default)]
    pub k8s: Option<crate::k8s_job::K8sJobSpec>,
}

impl Default for JobSpec {
    fn default() -> Self {
        Self {
            submitted_at: None,
            name: String::new(),
            partition: None,
            account: None,
            user: String::new(),
            uid: 0,
            gid: 0,
            num_nodes: 1,
            num_tasks: 1,
            tasks_per_node: None,
            cpus_per_task: 1,
            memory_per_node_mb: None,
            memory_per_cpu_mb: None,
            memory_per_gpu_mb: None,
            cpus_per_gpu: None,
            cpus_per_task_unset: false,
            gres: Vec::new(),
            gpus: None,
            gpus_per_node: None,
            gpus_per_task: None,
            script: None,
            argv: Vec::new(),
            script_args: Vec::new(),
            work_dir: String::from("/tmp"),
            stdout_path: None,
            stderr_path: None,
            stdin_path: None,
            environment: HashMap::new(),
            time_limit: None,
            time_min: None,
            qos: None,
            priority: None,
            reservation: None,
            dependency: Vec::new(),
            nodelist: None,
            exclude: None,
            constraint: None,
            mpi: None,
            distribution: None,
            het_group: None,
            array_spec: None,
            array_job_id: None,
            array_task_id: None,
            array_max_concurrent: None,
            requeue: false,
            exclusive: false,
            hold: false,
            interactive: false,
            srun_job: false,
            mail_type: Vec::new(),
            mail_user: None,
            comment: None,
            wckey: None,
            container_image: None,
            container_mounts: Vec::new(),
            container_workdir: None,
            container_name: None,
            container_readonly: false,
            container_mount_home: false,
            container_env: HashMap::new(),
            container_entrypoint: None,
            container_remap_root: false,
            container_auth_socket: false,
            burst_buffer: None,
            begin_time: None,
            deadline: None,
            spread_job: false,
            topology: None,
            switches: None,
            segment_size: None,
            spread_segments: false,
            consolidate_segments: false,
            exclusive_topo: false,
            host_network: false,
            privileged: false,
            host_ipc: false,
            shm_size: None,
            extra_resources: std::collections::HashMap::new(),
            open_mode: None,
            pty: false,
            submit_line: None,
            client_keepalive: false,
            script_placement: None,
            k8s: None,
        }
    }
}

impl JobSpec {
    /// Whether a started job may be put back to pending under the same id. A Kubernetes cluster job
    /// may not: its agents refuse to restart a cluster for a stopped id.
    pub fn may_run_again_after_start(&self) -> bool {
        self.k8s.is_none()
    }

    /// A batch submission (sbatch, FFI, REST). srun and salloc synthesize a
    /// script too, so its presence alone does not make one.
    pub fn is_batch(&self) -> bool {
        self.launch_kind() == LaunchKind::Batch
    }

    /// Node count to actually allocate: `min(num_nodes, num_tasks)`, since a
    /// task never spans nodes. An explicit `--ntasks-per-node` pins the layout
    /// and skips the cap.
    pub fn effective_num_nodes(&self) -> u32 {
        let nodes = self.num_nodes.max(1);
        if self.tasks_per_node.is_some() {
            nodes
        } else {
            nodes.min(self.num_tasks.max(1))
        }
    }

    /// CPUs the job needs on a node holding `tasks_on_node` of its tasks and
    /// `gpus_on_node` of its GPUs.
    pub fn cpus_on_node(&self, tasks_on_node: u32, gpus_on_node: u32) -> u32 {
        let by_task = tasks_on_node.saturating_mul(self.cpus_per_task.max(1));
        let by_gpu = self.cpus_per_gpu.unwrap_or(0).saturating_mul(gpus_on_node);
        by_task.max(by_gpu)
    }

    /// CPUs the job needs in total, for job-wide limits: each node's floor at
    /// the even task and GPU spread, so a node short of GPUs still counts its tasks.
    pub fn total_cpus(&self) -> u64 {
        let by_task = u64::from(self.num_tasks).saturating_mul(u64::from(self.cpus_per_task));
        let Some(per_gpu) = self.cpus_per_gpu else {
            return by_task;
        };
        let by_gpu = u64::from(per_gpu).saturating_mul(effective_gpus(self, self.num_nodes));
        let tasks = crate::gpu_request::tasks_per_node_counts(self, self.num_nodes.max(1));
        let by_node: u64 = tasks
            .into_iter()
            .zip(gpus_per_node_counts(self))
            .map(|(tasks, gpus)| u64::from(self.cpus_on_node(tasks, gpus)))
            .sum();
        by_task.max(by_gpu).max(by_node)
    }

    pub fn needs_native_nodes(&self) -> bool {
        self.launch_kind().needs_native_nodes()
    }

    /// Whether this job's nodes must honor its placement rather than read it off
    /// the script, as an agent without the `script-placement` capability does.
    pub fn needs_placement_aware_agents(
        &self,
        cluster_default: crate::script_placement::ScriptPlacement,
    ) -> bool {
        use crate::script_placement::{ResolvedPlacement, ScriptPlacement};

        let requested = self.script_placement.unwrap_or(cluster_default);
        // `auto` is the scan itself, so it never differs and needs no scan here.
        if !self.is_batch() || requested == ScriptPlacement::Auto {
            return false;
        }
        let script = self.script.as_deref();
        requested.resolve(script).launches_differently_from(
            ResolvedPlacement::scanned(script),
            self.num_nodes.max(1) as usize,
            self.mpi.as_deref(),
        )
    }
}

/// GPUs on each node: a job total spread evenly with the remainder on the first
/// nodes, zeros when the job asks for none or the request is invalid.
pub fn gpus_per_node_counts(spec: &JobSpec) -> Vec<u32> {
    let nodes = spec.num_nodes.max(1);
    match crate::gpu_request::resolve_gpu_demand(spec) {
        Ok(crate::gpu_request::GpuDemand::PerNode { counts, .. }) => counts,
        Ok(crate::gpu_request::GpuDemand::Total { count, .. }) => (0..nodes)
            .map(|i| count / nodes + u32::from(i < count % nodes))
            .collect(),
        Ok(crate::gpu_request::GpuDemand::None) | Err(_) => vec![0; nodes as usize],
    }
}

/// Total memory (MB) a job of `num_nodes` nodes requests: per-node, or per-CPU/per-GPU
/// applied across its total CPUs/GPUs; 0 (unconstrained) if none is set.
pub fn effective_memory_mb(spec: &JobSpec, num_nodes: u32) -> u64 {
    spec.memory_per_node_mb
        .map(|mem| mem * num_nodes as u64)
        .or_else(|| {
            spec.memory_per_cpu_mb
                .map(|mem| mem.saturating_mul(spec.total_cpus()))
        })
        .or_else(|| {
            spec.memory_per_gpu_mb
                .map(|mem| mem.saturating_mul(effective_gpus(spec, num_nodes)))
        })
        .unwrap_or(0)
}

/// Total GPUs a job requests across all its nodes.
///
/// `--gpus=N` is a job total; `--gpus-per-node=K` and `--gres=gpu:K` are
/// K per node (total `K * num_nodes`); `--gpus-per-task=K` is `K * num_tasks`.
/// Resolution (including the per-task task layout) lives in
/// [`crate::gpu_request::resolve_gpu_demand`]; this is a thin, non-failing
/// wrapper for QoS/accounting that treats an invalid request as its total.
pub fn effective_gpus(spec: &JobSpec, num_nodes: u32) -> u64 {
    let num_nodes = num_nodes.max(1);
    match crate::gpu_request::resolve_gpu_demand_for(spec, num_nodes) {
        Ok(demand) => demand.total(),
        // On conflict/invalid, fall back to the largest declared intent so
        // limits are not silently under-counted.
        Err(_) => {
            let per_node: u64 = spec
                .gres
                .iter()
                .filter_map(|g| crate::resource::parse_gres(g))
                .filter(|(name, _, _)| name == "gpu")
                .map(|(_, _, count)| count as u64)
                .sum();
            let total = spec.gpus.as_ref().map(|r| r.count as u64).unwrap_or(0);
            let pn = spec
                .gpus_per_node
                .as_ref()
                .map(|r| r.count as u64 * num_nodes as u64)
                .unwrap_or(0);
            let pt = spec
                .gpus_per_task
                .as_ref()
                .map(|r| r.count as u64 * spec.num_tasks as u64)
                .unwrap_or(0);
            total.max(pn).max(pt).max(per_node * num_nodes as u64)
        }
    }
}

/// A running job that has been warned of preemption and may keep running until
/// `deadline`. Replicated so every replica, and a new leader, honours the same
/// grace period instead of restarting it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PreemptPending {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preemption_claim: Option<crate::preemption_usage::PreemptionClaim>,
    pub signaled_at: DateTime<Utc>,
    pub deadline: DateTime<Utc>,
    pub preempted_by: JobId,
    pub preempt_qos: Option<String>,
    /// `Cancel` or `Requeue`: how the run ends once the grace is over.
    pub mode: crate::partition::PreemptMode,
    pub run_attempt: u32,
    /// Computed by the leader so a replay re-pends the job with the same hold.
    pub requeue_hold_secs: u32,
}

/// One node's completion outcome for a job: the raw process wait status,
/// split into exit code and terminating signal (0 = none).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct NodeCompletion {
    pub code: i32,
    pub signal: i32,
}

/// What a run's node reports say it ended with (see `Job::reported_outcome`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportedOutcome {
    pub state: JobState,
    pub exit_code: i32,
    /// The deciding node's signal; an OOM kill shows in `state` instead.
    pub signal: i32,
    pub reason: PendingReason,
}

/// Internal job record held by the controller.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Job {
    #[serde(default)]
    pub preemption_usage: crate::preemption_usage::PreemptionUsage,
    /// Defer eviction when the last outcome arrives after job completion.
    #[serde(default)]
    pub preemption_usage_updated_at: Option<DateTime<Utc>>,
    pub job_id: JobId,
    pub spec: JobSpec,
    pub state: JobState,
    pub pending_reason: PendingReason,
    /// Slurm's `state_desc`: overrides `pending_reason` in user-facing output
    /// when set, letting a hold say more than its reason code can. Written only
    /// through [`Job::set_pending_reason`] and
    /// [`Job::set_pending_reason_desc`], so it cannot outlive the reason it
    /// explains.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_reason_desc: Option<String>,
    pub priority: u32,

    pub submit_time: DateTime<Utc>,
    pub start_time: Option<DateTime<Utc>>,
    pub end_time: Option<DateTime<Utc>>,

    pub allocated_nodes: Vec<String>,
    pub allocated_resources: Option<ResourceAllocations>,
    /// Per-node allocation slices (for deallocation on job complete).
    #[serde(default)]
    pub per_node_alloc: HashMap<String, ResourceAllocations>,

    pub exit_code: Option<i32>,

    /// Terminating signal of the primary node's process (0 = none).
    #[serde(default)]
    pub exit_signal: i32,
    /// Slurm `DerivedExitCode`: running max over srun step exit codes (via
    /// `JobStepComplete`); 0 when the job ran no srun steps.
    #[serde(default)]
    pub derived_exit_code: i32,

    /// Number of times this job has been requeued after a dispatch failure
    /// or Timeout/NodeFail. Capped by `max_batch_requeue`.
    #[serde(default)]
    pub requeue_count: u32,
    /// Number of times this job has been requeued after preemption; tracked
    /// separately since it isn't a failure signal and never counts toward `max_batch_requeue`.
    #[serde(default)]
    pub preempt_requeue_count: u32,
    /// Number of times an admin requeued this job (`scontrol requeue`); tracked
    /// separately as it is an operator action, never a failure, and never counts
    /// toward `max_batch_requeue`.
    #[serde(default)]
    pub user_requeue_count: u32,

    /// Monotonic run epoch, bumped on every dispatch attempt (confirmed,
    /// aborted, or held). Lets the controller drop a completion report
    /// from a superseded run.
    #[serde(default)]
    pub run_attempt: u32,

    // Heterogeneous job support
    /// Links het job components to the first component's job ID.
    #[serde(default)]
    pub het_job_id: Option<JobId>,
    /// Component index within a heterogeneous job group (0 = first).
    #[serde(default)]
    pub het_group: Option<u32>,

    /// Per-node exit codes reported while the job is in Completing.
    #[serde(default)]
    pub node_completions: HashMap<String, NodeCompletion>,

    /// The first node whose copy of a per-node script failed. It ended the run,
    /// so its exit is the run's. Cleared on requeue.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_failed_node: Option<String>,

    /// Nodes whose copy of a per-node script exited cleanly while the run went
    /// on. They reported, but keep their slice until the run ends, as `spurd`
    /// keeps the allocation while any of the job's steps still run there.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub retained_nodes: BTreeSet<String>,

    /// Standalone srun: native step dispatch after allocation registration.
    #[serde(default)]
    pub srun_step_dispatch: bool,

    /// Where this run's batch script runs, recorded at dispatch. `None` before
    /// dispatch and for a run dispatched before placements were recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_placement: Option<crate::script_placement::ResolvedPlacement>,

    /// Wall-clock instant the controller signalled this run for exceeding its
    /// time limit, cleared on requeue. Replicated rather than kept in the
    /// watchdog's memory for two reasons: the completion path runs inside the
    /// Raft apply and must reach the same verdict on every replica, and a
    /// leadership change mid-grace-period would otherwise restart the grace
    /// period from scratch.
    #[serde(default)]
    pub time_limit_signaled_at: Option<DateTime<Utc>>,

    /// Instant the controller signalled this run for cancellation. Replicated so
    /// every replica reads the run as cancelled, not as a plain signal death.
    #[serde(default)]
    pub cancel_signaled_at: Option<DateTime<Utc>>,

    /// Set while the run is inside its preemption grace period.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preempt_pending: Option<PreemptPending>,

    /// Wall-clock instant the job entered Suspended (None unless currently suspended).
    #[serde(default)]
    pub suspended_at: Option<DateTime<Utc>>,
    /// Total seconds spent suspended across all suspend/resume cycles.
    #[serde(default)]
    pub suspended_secs: i64,

    /// Burst-buffer staging phase. `None` until the scheduler reserves BB
    /// capacity for this job; then `Staging` while stage-in runs and `Ready`
    /// once it completes. A BB job is held off dispatch until `Ready`.
    #[serde(default)]
    pub bb_stage_state: BbStageState,

    /// Absolute path the primary agent resolved at launch (incl. `/tmp` fallback).
    /// Best-effort advisory: set post-launch, not via WAL replay (may ride along in a
    /// snapshot). `None` before launch or after a failover that missed it, when
    /// queries fall back to `resolved_stdout`/`resolved_stderr`.
    #[serde(default)]
    pub actual_stdout_path: Option<String>,
    #[serde(default)]
    pub actual_stderr_path: Option<String>,

    /// Set when a job is evicted during PMIx bootstrap or partial dispatch.
    #[serde(default)]
    pub launch_failure_detail: Option<String>,

    /// Allocated nodes that never reported completion before the controller
    /// force-finished the run. Set only by that path, so it is the one signal
    /// that a failure was the controller giving up rather than the job's exit.
    #[serde(default)]
    pub unreported_nodes: Vec<String>,

    /// Who cancelled this run. First writer wins, like `cancel_signaled_at`.
    #[serde(default)]
    pub cancelled_by: Option<crate::end_reason::CancelProvenance>,

    /// The node failure that evicted this run.
    #[serde(default)]
    pub node_failure: Option<crate::end_reason::NodeFailure>,

    /// Who suspended the job, while it is suspended. Preemption suspends leave
    /// it empty; `preempted_by` says who preempted.
    #[serde(default)]
    pub suspended_by: Option<crate::end_reason::Actor>,

    /// Why the job last went back to the queue, and who sent it there.
    #[serde(default)]
    pub last_requeue: Option<crate::end_reason::LastRequeue>,

    /// Job ID of the higher-priority job that caused this preemption. Set on
    /// both cancel and requeue preemption; `None` for jobs never preempted.
    #[serde(default)]
    pub preempted_by: Option<JobId>,
    /// How the preemption was carried out: `"Requeue"`, `"Cancel"`, or `"Suspend"`.
    #[serde(default)]
    pub preempt_mode: Option<String>,
    /// QOS name of the preempting job, when `preempt_type = QosPriority` authorized
    /// the preemption. `None` for plain priority-based preemption.
    #[serde(default)]
    pub preempt_qos: Option<String>,

    /// This run started on spare capacity the job's QOS group node quota did not
    /// cover (idle-fill). A stamped job is borrowed: it is held outside every
    /// QOS quota aggregate and is reclaimable on demand. `#[serde(default)]` is
    /// mandatory — `Job` is serialized whole into the cluster snapshot, whose
    /// restore hard-fails on a deserialize error, so a missing default would
    /// crash a controller replaying older state.
    #[serde(default)]
    pub idle_fill: bool,

    /// Partition this run is charged to, chosen among the requested ones at start (`None`
    /// while pending); caps count its usage against it until the job ends.
    #[serde(default)]
    pub effective_partition: Option<String>,

    /// The request as submitted, kept while a partition's memory policy has adjusted the
    /// spec, so a requeued run is re-adjusted from it rather than another partition's result.
    #[serde(default)]
    pub original_request: Option<crate::partition_limits::MemoryAdjustment>,

    /// Nodes the QOS/account grp-node admission check credited this job for
    /// reusing (they had spare capacity), recomputed fresh every scheduling
    /// pass. Consulted by `NodePlacement` as a nodelist fallback so placement
    /// honors the assumption admission made. Never persisted: a same-pass hint
    /// only, meaningless once the pass that computed it ends.
    #[serde(skip)]
    pub preferred_nodes: HashSet<String>,

    /// When the scheduler last evaluated this job for placement. Not persisted:
    /// replicating a per-cycle timestamp would be a Raft write storm.
    #[serde(skip)]
    pub last_sched_eval: Option<DateTime<Utc>>,
    /// When this pending period's `--switches` wait began. In memory only,
    /// like `last_sched_eval`; a leader that never stamped it restarts the wait.
    #[serde(skip)]
    pub switch_wait_since: Option<DateTime<Utc>>,
}

/// Why a job's client may not end its run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientEndRefusal {
    /// Only an srun allocation is ended by its client.
    NotSrun,
    /// srun's fallback dispatch ran the command as a batch script, whose exit ends the run.
    NotDispatchedAsAllocation,
}

impl Job {
    pub fn new(job_id: JobId, spec: JobSpec) -> Self {
        let priority = if spec.hold {
            0
        } else {
            spec.priority.unwrap_or(DEFAULT_PRIORITY)
        };
        let state = JobState::Pending;
        let pending_reason = if spec.hold {
            PendingReason::Held
        } else {
            // Start with None — the scheduler loop's update_pending_reasons()
            // will set the actual reason (Priority, Resources, etc.) on the
            // first cycle. This avoids showing a misleading "Priority" reason
            // before the scheduler has evaluated the job.
            PendingReason::None
        };
        let submit_time = spec.submitted_at.unwrap_or_else(Utc::now);
        Self {
            preemption_usage: Default::default(),
            preemption_usage_updated_at: None,
            job_id,
            spec,
            state,
            pending_reason,
            pending_reason_desc: None,
            priority,
            submit_time,
            start_time: None,
            end_time: None,
            allocated_nodes: Vec::new(),
            allocated_resources: None,
            per_node_alloc: HashMap::new(),
            exit_code: None,
            exit_signal: 0,
            derived_exit_code: 0,
            requeue_count: 0,
            preempt_requeue_count: 0,
            user_requeue_count: 0,
            run_attempt: 0,
            het_job_id: None,
            het_group: None,
            node_completions: HashMap::new(),
            first_failed_node: None,
            retained_nodes: BTreeSet::new(),
            time_limit_signaled_at: None,
            cancel_signaled_at: None,
            preempt_pending: None,
            suspended_at: None,
            suspended_secs: 0,
            bb_stage_state: BbStageState::None,
            srun_step_dispatch: false,
            resolved_placement: None,
            actual_stdout_path: None,
            actual_stderr_path: None,
            launch_failure_detail: None,
            unreported_nodes: Vec::new(),
            cancelled_by: None,
            node_failure: None,
            suspended_by: None,
            last_requeue: None,
            preempted_by: None,
            preempt_mode: None,
            preempt_qos: None,
            idle_fill: false,
            effective_partition: None,
            original_request: None,
            preferred_nodes: HashSet::new(),
            last_sched_eval: None,
            switch_wait_since: None,
        }
    }

    /// Slurm-style state reason, including PMIx bootstrap detail when present.
    /// When `pending_reason_desc` is set it wins over the reason code, matching
    /// Slurm `state_desc` and [`Job::state_reason_display`].
    pub fn state_reason(&self) -> String {
        if let Some(ref desc) = self.pending_reason_desc {
            return desc.clone();
        }
        // A cluster job the controller failed has no pending reason; the detail is its verdict.
        if self.state == JobState::Failed && self.spec.k8s.is_some() {
            if let Some(ref detail) = self.launch_failure_detail {
                return detail.clone();
            }
        }
        if self.pending_reason == PendingReason::JobLaunchFailure {
            if let Some(ref detail) = self.launch_failure_detail {
                return format!("{} ({detail})", self.pending_reason.display());
            }
        }
        self.pending_reason.display().to_string()
    }

    /// The run's outcome from its node reports, decided by the first failed copy
    /// of a per-node script, else the batch node (the first allocated). The one
    /// selection both the last report and the completing timeout's force-finish use.
    pub fn reported_outcome(&self) -> ReportedOutcome {
        let (derived_state, exit_code, raw_signal) = Self::derived_completion(
            &self.node_completions,
            self.deciding_node().unwrap_or_default(),
        );
        // spurd flags an OOM kill with a sentinel bit in the signal; strip it so
        // the stored signal is the real SIGKILL and the state says OUT_OF_MEMORY.
        let signal = raw_signal & !OOM_SIGNAL_FLAG;
        // A recorded first failure decides alone, OOM included. Without one any
        // node's OOM counts, as on older controllers, whose logs must replay alike.
        let oom = if self.first_failed_node.is_some() {
            raw_signal & OOM_SIGNAL_FLAG != 0
        } else {
            self.reported_oom()
        };
        let (state, reason) = self.completion_verdict(derived_state, exit_code, signal, oom);
        ReportedOutcome {
            state,
            exit_code,
            signal,
            reason,
        }
    }

    /// The node whose exit is the run's: the first failed copy of a per-node
    /// script, else the batch node.
    pub fn deciding_node(&self) -> Option<&str> {
        self.first_failed_node
            .as_deref()
            .or_else(|| self.allocated_nodes.first().map(String::as_str))
    }

    /// Derive a job's `ExitCode` and state from per-node completions, matching
    /// Slurm: `ExitCode` is the primary node's raw wait status (exit_code,
    /// signal); state is `Failed` if the primary exited non-zero or was
    /// signaled, else `Completed`.
    ///
    /// If `primary_node` is absent, falls back to the worst completion (a
    /// signaled node, or the highest exit code) so a failure isn't masked.
    ///
    /// Returns `(state, exit_code, exit_signal)`. Note this does NOT compute the
    /// job's DerivedExitCode — that is the running max over srun steps maintained
    /// via `JobStepComplete`, not a node-based value.
    pub fn derived_completion(
        node_completions: &HashMap<String, NodeCompletion>,
        primary_node: &str,
    ) -> (JobState, i32, i32) {
        let primary = node_completions.get(primary_node).copied().or_else(|| {
            // No primary completion (shouldn't happen once all nodes report).
            // Pick the worst failure so the outcome is never masked: rank a
            // signaled node above a plain non-zero exit, then by exit code.
            node_completions
                .values()
                .filter(|c| c.code != 0 || c.signal != 0)
                .max_by_key(|c| (c.signal != 0, c.code, c.signal))
                .copied()
        });

        match primary {
            Some(c) => {
                let failed = c.code != 0 || c.signal != 0;
                let state = if failed {
                    JobState::Failed
                } else {
                    JobState::Completed
                };
                (state, c.code, c.signal)
            }
            None => (JobState::Completed, 0, 0),
        }
    }

    /// Reconcile the per-node completion verdict with what the controller
    /// already knows about the run, yielding its final `(state, reason)`.
    ///
    /// A run signalled for exceeding its time limit reports `Timeout` however
    /// the process itself ended: the exit signal records how it was stopped,
    /// not why. An OOM kill outranks even that, being direct kernel evidence of
    /// a distinct failure the user has to act on.
    pub fn completion_verdict(
        &self,
        derived_state: JobState,
        exit_code: i32,
        signal: i32,
        oom: bool,
    ) -> (JobState, PendingReason) {
        let state = if oom {
            JobState::OutOfMemory
        } else if self.time_limit_signaled_at.is_some() {
            JobState::Timeout
        } else if self.cancel_signaled_at.is_some() {
            JobState::Cancelled
        } else if self.launch_failure_detail.is_some() {
            JobState::Failed
        } else {
            derived_state
        };

        let reason = match state {
            JobState::OutOfMemory => PendingReason::OutOfMemory,
            JobState::Timeout => PendingReason::TimeLimit,
            // A cancel, user or scheduler, is not a fault to explain.
            JobState::Cancelled => PendingReason::None,
            JobState::Failed if self.launch_failure_detail.is_some() => {
                PendingReason::JobLaunchFailure
            }
            _ if signal != 0 => PendingReason::RaisedSignal,
            _ if exit_code != 0 => PendingReason::NonZeroExitCode,
            _ => PendingReason::None,
        };

        (state, reason)
    }

    /// State to report to accounting for a finished run. A preempt-cancelled
    /// run ends PREEMPTED in `sacct` while its live state is CANCELLED.
    pub fn end_of_run_state(&self, final_state: JobState) -> JobState {
        if self.cancel_signaled_at.is_some() && self.preempt_mode.as_deref() == Some("Cancel") {
            return JobState::Preempted;
        }
        final_state
    }

    /// Whether a node reported the kernel OOM-killing its part of the run.
    pub fn reported_oom(&self) -> bool {
        self.node_completions
            .values()
            .any(|c| c.signal & OOM_SIGNAL_FLAG != 0)
    }

    pub fn all_nodes_completed(&self) -> bool {
        !self.allocated_nodes.is_empty()
            && self.node_completions.len() == self.allocated_nodes.len()
    }

    /// Whether this node is still charged for this job. One definition, so the
    /// derived totals and the reconciled set cannot drift apart.
    pub fn is_held_on(&self, node: &str) -> bool {
        self.allocated_nodes.iter().any(|n| n == node) && self.still_charges(node)
    }

    /// The allocated nodes still charged for this job, in allocation order. What
    /// asks which nodes the job occupies now reads this, not `allocated_nodes`.
    pub fn held_node_names(&self) -> impl Iterator<Item = &str> + '_ {
        self.allocated_nodes
            .iter()
            .map(String::as_str)
            .filter(|node| self.still_charges(node))
    }

    /// An allocated node's slice goes back at its report, unless it is retained.
    fn still_charges(&self, node: &str) -> bool {
        !self.node_completions.contains_key(node) || self.retained_nodes.contains(node)
    }

    /// Whether this node has yet to report its part of the run. A node that
    /// reported may still be charged (see `retained_nodes`).
    pub fn still_runs_on(&self, node: &str) -> bool {
        self.allocated_nodes.iter().any(|n| n == node) && !self.node_completions.contains_key(node)
    }

    /// The preemption grace this run is still inside. A warning recorded for an
    /// earlier run never counts against the current one.
    pub fn preempt_grace(&self) -> Option<&PreemptPending> {
        self.preempt_pending
            .as_ref()
            .filter(|pending| pending.run_attempt == self.run_attempt)
    }

    /// The `EndTime` every job API reports: when the job ended or, while it is
    /// inside a preemption grace, the grace deadline.
    pub fn reported_end_time(&self) -> Option<DateTime<Utc>> {
        self.end_time
            .or_else(|| self.preempt_grace().map(|pending| pending.deadline))
    }

    /// Where this run's batch script runs: as recorded at dispatch, else by the
    /// `auto` rule, which is what agents that predate the record applied.
    pub fn script_placement(&self) -> crate::script_placement::ResolvedPlacement {
        self.resolved_placement.unwrap_or_else(|| {
            crate::script_placement::ResolvedPlacement::scanned(self.spec.script.as_deref())
        })
    }

    /// The allocated nodes still charged for this job, in allocation order.
    pub fn held_nodes(&self) -> Vec<String> {
        self.held_node_names().map(str::to_string).collect()
    }

    pub fn held_allocations(&self) -> impl Iterator<Item = (&String, &ResourceAllocations)> {
        let nodes = (self.allocated_nodes.len() > 2)
            .then(|| self.allocated_nodes.iter().collect::<HashSet<_>>());
        self.per_node_alloc.iter().filter(move |(node, _)| {
            let allocated = match &nodes {
                Some(nodes) => nodes.contains(node),
                None => self.allocated_nodes.contains(node),
            };
            allocated && self.still_charges(node)
        })
    }

    /// The allocated nodes that already reported, in allocation order.
    pub fn finished_nodes(&self) -> Vec<String> {
        self.allocated_nodes
            .iter()
            .filter(|node| self.node_completions.contains_key(*node))
            .cloned()
            .collect()
    }

    /// The allocated nodes still running their part of the run, in allocation order.
    pub fn running_nodes(&self) -> Vec<String> {
        self.running_node_names().map(str::to_string).collect()
    }

    /// `running_nodes` without the copies.
    pub fn running_node_names(&self) -> impl Iterator<Item = &str> + '_ {
        self.allocated_nodes
            .iter()
            .map(String::as_str)
            .filter(|node| !self.node_completions.contains_key(*node))
    }

    /// The allocated nodes whose slice already went back, in allocation order.
    pub fn released_nodes(&self) -> Vec<String> {
        self.allocated_nodes
            .iter()
            .filter(|node| !self.still_charges(node))
            .cloned()
            .collect()
    }

    /// Forget the run's node reports. Callers free every slice still charged first.
    pub fn clear_node_reports(&mut self) {
        self.node_completions.clear();
        self.retained_nodes.clear();
    }

    /// A cancel-mode preemption victim still releasing its nodes to `preempted_by`.
    pub fn is_draining_cancel_victim(&self) -> bool {
        self.state == JobState::Completing && self.preempt_mode.as_deref() == Some("Cancel")
    }

    /// Whether a placement is already charged. `reserve_placement` charges while still
    /// `Pending`, before dispatch, so "yes" here means a second placement would double-charge.
    pub fn holds_a_placement(&self) -> bool {
        self.allocated_nodes
            .iter()
            .any(|node| self.still_charges(node))
    }

    /// Drop what a reservation recorded on the job: nodes, resources, partition, and
    /// resolved placement. Freeing the nodes' side is the caller's job.
    pub fn clear_placement(&mut self) {
        self.allocated_nodes.clear();
        self.allocated_resources = None;
        self.per_node_alloc.clear();
        self.resolved_placement = None;
        self.leave_partition();
    }

    /// Whether this job currently occupies node/TRES capacity: either Running,
    /// or Pending with a reservation `reserve_placement` already charged.
    /// Quota/occupancy aggregates must use this, not a bare `== Running` check,
    /// or a reserved-but-dispatching job's charge goes uncounted.
    pub fn occupies_resources(&self) -> bool {
        self.state == JobState::Running
            || (self.state == JobState::Pending && self.holds_a_placement())
    }

    /// Whether this job still holds any of its allocation. Unlike
    /// [`Self::occupies_resources`], a suspended run and one in its kill wait count,
    /// because neither has released its nodes.
    pub fn holds_allocation(&self) -> bool {
        self.occupies_resources()
            || (matches!(self.state, JobState::Suspended | JobState::Completing)
                && self.holds_a_placement())
    }

    /// A run the controller stopped for a time or inactivity limit that is still
    /// inside its kill wait. It still holds its allocation, so a singleton or an
    /// array throttle must keep treating it as running.
    pub fn is_stopping_for_time_limit(&self) -> bool {
        self.state == JobState::Completing && self.time_limit_signaled_at.is_some()
    }

    /// Earliest time the job may start: `--begin` when it falls after submit.
    pub fn eligible_time(&self) -> DateTime<Utc> {
        match self.spec.begin_time {
            Some(begin) if begin > self.submit_time => begin,
            _ => self.submit_time,
        }
    }

    /// When the job began accruing age priority. Spur ages every pending job
    /// from submit; Slurm suspends accrual for held and dependency-blocked ones.
    pub fn accrue_time(&self) -> DateTime<Utc> {
        self.submit_time
    }

    /// Compute the run time.
    pub fn run_time(&self) -> Option<chrono::Duration> {
        self.run_time_at(Utc::now())
    }

    /// Run time as of `now`, less time spent suspended.
    pub fn run_time_at(&self, now: DateTime<Utc>) -> Option<chrono::Duration> {
        let start = self.start_time?;
        let end = self.end_time.unwrap_or(now);
        let mut suspended = self.suspended_secs;
        if let Some(since) = self.suspended_at {
            suspended += (end - since).num_seconds().max(0);
        }
        Some(((end - start) - chrono::Duration::seconds(suspended)).max(chrono::Duration::zero()))
    }

    /// Wall-clock deadline for time-limit enforcement, pushed out by time spent
    /// suspended so a job regains its full budget after resume (Slurm parity).
    pub fn effective_deadline(
        &self,
        start: DateTime<Utc>,
        time_limit: chrono::Duration,
    ) -> DateTime<Utc> {
        let mut suspended = self.suspended_secs;
        if let Some(since) = self.suspended_at {
            suspended += (Utc::now() - since).num_seconds().max(0);
        }
        start + time_limit + chrono::Duration::seconds(suspended)
    }

    /// Resolve stdout path, substituting %j/%N patterns.
    pub fn resolved_stdout(&self) -> String {
        self.resolve_path(self.spec.stdout_path.as_deref().unwrap_or("spur-%j.out"))
    }

    /// Resolve stderr path. Unset, it shares the stdout file, as in Slurm.
    pub fn resolved_stderr(&self) -> String {
        match &self.spec.stderr_path {
            Some(path) => self.resolve_path(path),
            None => self.resolved_stdout(),
        }
    }

    /// Resolve stdin path, if set. Absolute (anchored like stdout/stderr) and
    /// controller-display-only; the agent resolves stdin itself at launch.
    pub fn resolved_stdin(&self) -> Option<String> {
        self.spec
            .stdin_path
            .as_deref()
            .map(|p| self.resolve_path(p))
    }

    fn resolve_path(&self, pattern: &str) -> String {
        resolve_output_pattern(
            pattern,
            &OutputPathContext {
                job_id: self.job_id,
                name: &self.spec.name,
                user: &self.spec.user,
                work_dir: &self.spec.work_dir,
                node: self.allocated_nodes.first().map(String::as_str),
                array_job_id: self.spec.array_job_id,
                array_task_id: self.spec.array_task_id,
            },
        )
    }
}

#[deny(clippy::wildcard_enum_match_arm)]
impl Job {
    /// Whether the job's client ends this run, as srun does once its steps are done.
    pub fn client_ends_run(&self) -> Result<(), ClientEndRefusal> {
        match self.spec.launch_kind() {
            LaunchKind::Allocation(AllocationOrigin::Srun { .. }) if self.srun_step_dispatch => {
                Ok(())
            }
            LaunchKind::Allocation(AllocationOrigin::Srun { .. }) => {
                Err(ClientEndRefusal::NotDispatchedAsAllocation)
            }
            LaunchKind::Batch
            | LaunchKind::Allocation(AllocationOrigin::Salloc)
            | LaunchKind::Workload => Err(ClientEndRefusal::NotSrun),
        }
    }

    /// A standalone `srun --pty` allocation, whose shell is its workload. A salloc
    /// parent (interactive) or a batch parent keeps its own lifecycle instead.
    pub fn is_standalone_pty(&self) -> bool {
        match self.spec.launch_kind() {
            LaunchKind::Allocation(AllocationOrigin::Srun { pty: true }) => self.srun_step_dispatch,
            LaunchKind::Allocation(AllocationOrigin::Srun { pty: false })
            | LaunchKind::Allocation(AllocationOrigin::Salloc)
            | LaunchKind::Batch
            | LaunchKind::Workload => false,
        }
    }

    /// Whether the run's nodes run the job's own script rather than hold the nodes for a
    /// client: salloc holds them with a placeholder, and an srun run dispatched as an
    /// allocation runs only steps. srun's fallback dispatch runs the command as the script.
    pub fn runs_own_script(&self) -> bool {
        match self.spec.launch_kind() {
            LaunchKind::Batch | LaunchKind::Workload => true,
            LaunchKind::Allocation(AllocationOrigin::Salloc) => false,
            LaunchKind::Allocation(AllocationOrigin::Srun { .. }) => !self.srun_step_dispatch,
        }
    }
}

/// Inputs for expanding Slurm-style output path patterns. Shared by controller
/// (fallback) and agent (actual) so both resolve the same location — else
/// `scontrol` shows a path differing from the real output.
pub struct OutputPathContext<'a> {
    pub job_id: JobId,
    pub name: &'a str,
    pub user: &'a str,
    pub work_dir: &'a str,
    /// `%N`: controller passes the primary node, agent its own target (same for primary).
    pub node: Option<&'a str>,
    pub array_job_id: Option<JobId>,
    pub array_task_id: Option<u32>,
}

/// Fallback work_dir when a job specifies none; the agent launches here, so
/// path resolution anchors here too.
pub const DEFAULT_WORK_DIR: &str = "/tmp";

/// Expand `%j`/`%J`/`%x`/`%u`/`%N`/`%a`/`%A` and anchor a relative result to
/// `work_dir` (or `DEFAULT_WORK_DIR` when empty) so it is absolute, matching
/// Slurm. An empty pattern defaults to `spur-<id>.out`.
pub fn resolve_output_pattern(pattern: &str, ctx: &OutputPathContext) -> String {
    let default;
    let template: &str = if pattern.is_empty() {
        default = format!("spur-{}.out", ctx.job_id);
        &default
    } else {
        pattern
    };

    // Decide anchoring from the raw pattern, not the expanded result: a crafted
    // job name (`%x`) could otherwise inject a leading `/` and escape work_dir.
    let anchor = std::path::Path::new(template).is_relative();
    let expanded = expand_pattern_codes(template, ctx);
    if !anchor {
        return expanded;
    }

    let base = if ctx.work_dir.is_empty() {
        DEFAULT_WORK_DIR
    } else {
        ctx.work_dir
    };
    // Join by hand (not `Path::join`, which a substituted leading `/` would
    // short-circuit) so an injected absolute value still lands under `base`.
    format!(
        "{}/{}",
        base.trim_end_matches('/'),
        expanded.trim_start_matches('/')
    )
}

/// Single-pass `%`-code expansion. Unlike a chain of `str::replace`, a value
/// spliced in for one code is never rescanned for a later code. Unknown or
/// inapplicable codes (`%a`/`%A`/`%N` off an array/node) are left verbatim.
fn expand_pattern_codes(template: &str, ctx: &OutputPathContext) -> String {
    let mut out = String::with_capacity(template.len());
    let mut chars = template.chars();
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('j') | Some('J') => out.push_str(&ctx.job_id.to_string()),
            Some('x') => out.push_str(ctx.name),
            Some('u') => out.push_str(ctx.user),
            Some('a') if ctx.array_task_id.is_some() => {
                out.push_str(&ctx.array_task_id.unwrap_or_default().to_string());
            }
            Some('A') if ctx.array_task_id.is_some() => {
                out.push_str(&ctx.array_job_id.unwrap_or(ctx.job_id).to_string());
            }
            Some('N') if ctx.node.is_some() => out.push_str(ctx.node.unwrap_or_default()),
            Some(other) => {
                out.push('%');
                out.push(other);
            }
            None => out.push('%'),
        }
    }
    out
}

/// State transitions.
#[derive(Debug, Error)]
pub enum JobTransitionError {
    #[error("invalid transition from {from} to {to}")]
    Invalid { from: JobState, to: JobState },
}

/// Errors from validating completion reports from agents/operators.
#[derive(Debug, Error)]
pub enum CompletionReportStateError {
    #[error("invalid completion state {reported}; only COMPLETED or FAILED are accepted for completion reports")]
    InvalidCompletionState { reported: JobState },

    #[error(
        "completion state {reported} does not match exit_code {exit_code}; expected {expected}"
    )]
    InvalidStateForExitCode {
        reported: JobState,
        exit_code: i32,
        expected: JobState,
    },
}

/// Errors from recording a per-node job completion report.
#[derive(Debug, Error)]
pub enum NodeCompleteError {
    #[error("job {job_id} not found")]
    JobNotFound { job_id: JobId },

    #[error("node {node} is not allocated to job {job_id}")]
    NodeNotAllocated { job_id: JobId, node: String },

    #[error("raft propose failed: {source}")]
    RaftPropose {
        #[source]
        source: anyhow::Error,
    },
}

impl NodeCompleteError {
    pub fn retryable(&self) -> bool {
        match self {
            Self::JobNotFound { .. } | Self::NodeNotAllocated { .. } => false,
            Self::RaftPropose { .. } => true,
        }
    }
}

/// Result of applying a transition through the tolerant apply path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransitionOutcome {
    /// The state changed from its previous value to the requested one.
    Applied,
    /// The requested state equalled the current state; nothing changed.
    /// Expected on WAL replay / HA follower catch-up where an entry may be
    /// re-applied after it has already taken effect.
    NoOp,
}

impl Job {
    /// The id shared by a heterogeneous job's components: the first component's.
    pub fn het_key(&self) -> Option<JobId> {
        self.het_job_id
            .or((self.het_group == Some(0)).then_some(self.job_id))
    }

    /// True while a future `begin_time` defers this job's start, whether it came
    /// from `--begin`, a preemption requeue, or a launch-failure backoff.
    pub fn is_begin_held(&self, now: DateTime<Utc>) -> bool {
        self.spec.begin_time.is_some_and(|begin| now < begin)
    }

    /// True when this job's `pending_reason` exists to explain an active
    /// `begin_time` hold, so passes that recompute reasons must leave it alone:
    /// a generic wait reason would overwrite it before anyone could read it.
    ///
    /// Narrower than [`Job::is_begin_held`] on purpose. A `--begin` job still
    /// needs its real blocking reason (bad partition, unmet dependency) surfaced
    /// during the wait, and only the hold-explaining reasons are worth keeping.
    pub fn reason_explains_begin_hold(&self, now: DateTime<Utc>) -> bool {
        self.is_begin_held(now) && self.pending_reason.explains_begin_hold()
    }

    /// Close the current suspension, if any: fold its time into
    /// `suspended_secs` and forget who suspended the job.
    pub fn end_suspension(&mut self, at: DateTime<Utc>) {
        if let Some(since) = self.suspended_at.take() {
            self.suspended_secs += (at - since).num_seconds().max(0);
        }
        self.suspended_by = None;
    }

    /// Record a run's partition and reshape the spec to the request that
    /// partition's memory policy produced, keeping the submitted one.
    pub fn start_in_partition(
        &mut self,
        partition: Option<String>,
        adjustment: Option<crate::partition_limits::MemoryAdjustment>,
    ) {
        self.effective_partition = partition;
        let Some(adjustment) = adjustment else {
            return;
        };
        self.original_request
            .get_or_insert_with(|| crate::partition_limits::MemoryAdjustment::of(&self.spec));
        adjustment.apply_to(&mut self.spec);
    }

    /// Undo [`Job::start_in_partition`] when the job goes back to pending.
    pub fn leave_partition(&mut self) {
        self.effective_partition = None;
        if let Some(original) = self.original_request.take() {
            original.apply_to(&mut self.spec);
        }
    }

    /// Set the scheduling reason, dropping any description the previous reason
    /// carried. Every write to `pending_reason` goes through here or
    /// [`Job::set_pending_reason_desc`]: a description left behind by an
    /// earlier reason would mask the new one everywhere it is displayed.
    ///
    /// Clearing `launch_failure_detail` here is in-memory only; durable detail
    /// lives in the WAL (`JobLaunchFailureDetail`) until `JobStart` or a new
    /// detail proposal overwrites it.
    pub fn set_pending_reason(&mut self, reason: PendingReason) {
        if self.pending_reason == PendingReason::JobLaunchFailure
            && reason != PendingReason::JobLaunchFailure
        {
            self.launch_failure_detail = None;
        }
        self.pending_reason = reason;
        self.pending_reason_desc = None;
    }

    /// Set the reason together with a Slurm-style `state_desc` override.
    pub fn set_pending_reason_desc(&mut self, reason: PendingReason, desc: impl Into<String>) {
        if self.pending_reason == PendingReason::JobLaunchFailure
            && reason != PendingReason::JobLaunchFailure
        {
            self.launch_failure_detail = None;
        }
        self.pending_reason = reason;
        self.pending_reason_desc = Some(desc.into());
    }

    /// The reason as users see it. Mirrors Slurm, where a `state_desc` wins
    /// over the reason code in both `squeue` and `scontrol show job`.
    pub fn state_reason_display(&self) -> String {
        self.state_reason()
    }

    /// Attempt a state transition, enforcing the state machine.
    pub fn transition(&mut self, to: JobState) -> Result<(), JobTransitionError> {
        let valid = match (self.state, to) {
            (JobState::Pending, JobState::Running) => true,
            (JobState::Pending, JobState::Cancelled) => true,
            (JobState::Pending, JobState::Deadline) => true,
            (JobState::Running, JobState::Completing) => true,
            (JobState::Running, JobState::Completed) => true,
            (JobState::Running, JobState::Failed) => true,
            (JobState::Running, JobState::Cancelled) => true,
            (JobState::Running, JobState::Timeout) => true,
            (JobState::Running, JobState::NodeFail) => true,
            (JobState::Running, JobState::Preempted) => true,
            (JobState::Running, JobState::Suspended) => true,
            (JobState::Running, JobState::OutOfMemory) => true,
            (JobState::Completing, JobState::Completed) => true,
            (JobState::Completing, JobState::Failed) => true,
            (JobState::Completing, JobState::Cancelled) => true,
            // A job signalled for exceeding its time limit routes through
            // Completing like any other, so the final verdict lands from there
            // (Slurm's JOB_TIMEOUT | JOB_COMPLETING).
            (JobState::Completing, JobState::Timeout) => true,
            (JobState::Completing, JobState::NodeFail) => true,
            (JobState::Completing, JobState::OutOfMemory) => true,
            (JobState::Suspended, JobState::Running) => true,
            (JobState::Suspended, JobState::Cancelled) => true,
            // Completion routes through Completing like a running job (Slurm JOB_COMPLETING).
            (JobState::Suspended, JobState::Completing) => true,
            // A suspended job whose process dies out-of-band (OOM, external
            // kill, node loss) must still finalize rather than strand in
            // SUSPENDED. Mirrors Slurm finalizing a suspended job that exits.
            (JobState::Suspended, JobState::Completed) => true,
            (JobState::Suspended, JobState::Failed) => true,
            (JobState::Suspended, JobState::Timeout) => true,
            (JobState::Suspended, JobState::NodeFail) => true,
            (JobState::Suspended, JobState::OutOfMemory) => true,
            // Only failure/preempt states auto-requeue here; a finished or live
            // run re-pends only via the admin `requeue_to_pending`, so nothing
            // else can resurrect a finished job.
            (JobState::Timeout, JobState::Pending) => true,
            (JobState::Preempted, JobState::Pending) => true,
            (JobState::Preempted, JobState::Cancelled) => true,
            // Preempt-cancel holds the allocation until the nodes report, so the
            // killed run waits in Completing like any other (Slurm's PREEMPTED|CG).
            (JobState::Preempted, JobState::Completing) => true,
            (JobState::NodeFail, JobState::Pending) => true,
            (JobState::Failed, JobState::Pending) => true,
            _ => false,
        };

        if valid {
            self.state = to;
            if to.is_terminal() && self.end_time.is_none() {
                self.end_time = Some(Utc::now());
            }
            // Requeue: clear end_time when going back to Pending
            if to == JobState::Pending {
                self.end_time = None;
            }
            Ok(())
        } else {
            Err(JobTransitionError::Invalid {
                from: self.state,
                to,
            })
        }
    }

    /// Admin requeue (`scontrol requeue`): return a live or terminal job to
    /// Pending. Kept off the general `transition()` machine so nothing else can
    /// resurrect a finished run.
    pub fn requeue_to_pending(&mut self) -> Result<(), JobTransitionError> {
        let ok = self.state.is_terminal()
            || matches!(self.state, JobState::Running | JobState::Suspended);
        if !ok {
            return Err(JobTransitionError::Invalid {
                from: self.state,
                to: JobState::Pending,
            });
        }
        self.state = JobState::Pending;
        self.end_time = None;
        Ok(())
    }

    /// WAL-apply transition: a move to the current state is a `NoOp` (replay /
    /// follower catch-up), illegal moves still error. Live paths use
    /// `transition()`.
    pub fn apply_transition(
        &mut self,
        to: JobState,
    ) -> Result<TransitionOutcome, JobTransitionError> {
        if self.state == to {
            return Ok(TransitionOutcome::NoOp);
        }
        self.transition(to).map(|()| TransitionOutcome::Applied)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switch_requests_parse_cap_and_expire() {
        assert_eq!(
            SwitchRequest::parse("2@5:00"),
            Ok(SwitchRequest {
                count: 2,
                max_wait_secs: Some(300),
            })
        );
        let bare = SwitchRequest::parse("1").unwrap();
        assert_eq!(bare.max_wait_secs, None);
        for bad in ["0", "", "x@1", "1@later"] {
            assert!(SwitchRequest::parse(bad).is_err(), "{bad}");
        }
        assert_eq!(bare.capped(300).max_wait_secs, Some(300));
        assert_eq!(
            SwitchRequest::parse("1@1:00:00")
                .unwrap()
                .capped(300)
                .max_wait_secs,
            Some(300)
        );
        assert_eq!(
            SwitchRequest::parse("1@60").unwrap().max_wait_secs,
            Some(3600),
            "a bare number is minutes, as in Slurm"
        );
        let since = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        let waiting = SwitchRequest::parse("1@2").unwrap();
        assert_eq!(
            waiting.wait_ends(since),
            since + chrono::Duration::seconds(120)
        );
        let spec: JobSpec =
            serde_json::from_str(&serde_json::to_string(&JobSpec::default()).unwrap()).unwrap();
        assert_eq!(spec.switches, None);
    }

    #[test]
    fn job_spec_without_k8s_field_deserializes() {
        // Frozen JobSpec JSON from before `k8s` existed; never regenerate it.
        const PRE_K8S_SPEC: &str = r#"{"name":"fixture","partition":null,"account":null,"user":"alice","uid":1000,"gid":1000,"num_nodes":1,"num_tasks":1,"tasks_per_node":null,"cpus_per_task":1,"memory_per_node_mb":null,"memory_per_cpu_mb":null,"gres":[],"script":null,"argv":[],"script_args":[],"work_dir":"/home/alice","stdout_path":null,"stderr_path":null,"stdin_path":null,"environment":{},"time_limit":null,"time_min":null,"qos":null,"priority":null,"reservation":null,"dependency":[],"nodelist":null,"exclude":null,"constraint":null,"mpi":null,"distribution":null,"het_group":null,"array_spec":null,"array_job_id":null,"array_task_id":null,"array_max_concurrent":null,"requeue":false,"exclusive":false,"hold":false,"interactive":false,"mail_type":[],"mail_user":null,"comment":null,"wckey":null,"container_image":null,"container_mounts":[],"container_workdir":null,"container_name":null,"container_readonly":false,"container_mount_home":false,"container_env":{},"container_entrypoint":null,"container_remap_root":false,"burst_buffer":null,"begin_time":null,"deadline":null,"spread_job":false,"topology":null,"host_network":false,"privileged":false,"host_ipc":false,"shm_size":null,"extra_resources":{},"open_mode":null}"#;
        let spec: JobSpec = serde_json::from_str(PRE_K8S_SPEC)
            .expect("a spec without `k8s` must deserialize; the field needs #[serde(default)]");
        assert_eq!(spec.name, "fixture");
        assert_eq!(spec.k8s, None);
    }

    #[test]
    fn only_a_job_without_a_cluster_request_may_run_again_after_start() {
        assert!(JobSpec::default().may_run_again_after_start());
        let cluster = JobSpec {
            k8s: Some(crate::k8s_job::K8sJobSpec {
                name: "dev".into(),
                distro: crate::k8s_job::K8sDistro::K0s,
                control_plane: 1,
                submit_grant_unverifiable: false,
            }),
            ..Default::default()
        };
        assert!(!cluster.may_run_again_after_start());
    }

    #[test]
    fn job_spec_k8s_round_trips_json() {
        let spec = JobSpec {
            k8s: Some(crate::k8s_job::K8sJobSpec {
                name: "dev".into(),
                distro: crate::k8s_job::K8sDistro::K0s,
                control_plane: 3,
                submit_grant_unverifiable: false,
            }),
            ..JobSpec::default()
        };
        let json = serde_json::to_string(&spec).unwrap();
        assert!(json.contains(r#""distro":"k0s""#), "{json}");
        let back: JobSpec = serde_json::from_str(&json).unwrap();
        assert_eq!(back.k8s, spec.k8s);
    }

    fn make_job() -> Job {
        Job::new(
            1,
            JobSpec {
                name: "test".into(),
                user: "alice".into(),
                ..Default::default()
            },
        )
    }

    const SALLOC: LaunchKind = LaunchKind::Allocation(AllocationOrigin::Salloc);
    const SRUN: LaunchKind = LaunchKind::Allocation(AllocationOrigin::Srun { pty: false });
    const SRUN_PTY: LaunchKind = LaunchKind::Allocation(AllocationOrigin::Srun { pty: true });

    fn run_of(kind: LaunchKind, dispatched_as_allocation: bool) -> Job {
        let mut spec = JobSpec {
            script: Some("#!/bin/bash\ntrue\n".into()),
            ..Default::default()
        };
        match kind {
            LaunchKind::Batch => {}
            LaunchKind::Allocation(AllocationOrigin::Salloc) => spec.interactive = true,
            LaunchKind::Allocation(AllocationOrigin::Srun { pty }) => {
                spec.srun_job = true;
                spec.pty = pty;
            }
            LaunchKind::Workload => spec.script = None,
        }
        assert_eq!(spec.launch_kind(), kind);
        let mut job = Job::new(1, spec);
        job.srun_step_dispatch = dispatched_as_allocation;
        job
    }

    #[test]
    fn only_an_srun_run_dispatched_as_an_allocation_is_ended_by_its_client() {
        assert_eq!(run_of(SRUN, true).client_ends_run(), Ok(()));
        assert_eq!(run_of(SRUN_PTY, true).client_ends_run(), Ok(()));
        assert_eq!(
            run_of(SRUN, false).client_ends_run(),
            Err(ClientEndRefusal::NotDispatchedAsAllocation),
            "srun's fallback dispatch ends with its batch script"
        );
        for kind in [LaunchKind::Batch, SALLOC, LaunchKind::Workload] {
            assert_eq!(
                run_of(kind, false).client_ends_run(),
                Err(ClientEndRefusal::NotSrun),
                "{kind:?}"
            );
        }
    }

    #[test]
    fn salloc_and_an_srun_run_dispatched_as_an_allocation_run_no_script_of_their_own() {
        assert!(run_of(LaunchKind::Batch, false).runs_own_script());
        assert!(run_of(LaunchKind::Workload, false).runs_own_script());
        assert!(
            run_of(SRUN, false).runs_own_script(),
            "srun's fallback dispatch runs the command as the script"
        );
        assert!(!run_of(SRUN, true).runs_own_script());
        assert!(!run_of(SRUN_PTY, true).runs_own_script());
        assert!(!run_of(SALLOC, false).runs_own_script());
    }

    #[test]
    fn effective_memory_mb_defaults_to_zero_when_unset() {
        let spec = JobSpec::default();
        assert_eq!(effective_memory_mb(&spec, 1), 0);
    }

    #[test]
    fn occupies_resources_counts_a_reserved_but_pending_job() {
        let mut job = make_job();
        job.state = JobState::Pending;
        assert!(
            !job.occupies_resources(),
            "a Pending job with nothing charged occupies nothing"
        );

        job.allocated_nodes = vec!["n1".into()];
        assert!(
            job.occupies_resources(),
            "reserve_placement charges a Pending job before it ever reaches Running"
        );

        job.node_completions
            .insert("n1".into(), NodeCompletion { code: 0, signal: 0 });
        assert!(
            !job.occupies_resources(),
            "a node that already reported completion is no longer charged"
        );
    }

    #[test]
    fn reported_oom_sees_the_flag_on_any_node() {
        let mut job = make_job();
        job.node_completions
            .insert("n1".into(), NodeCompletion { code: 0, signal: 9 });
        assert!(!job.reported_oom());

        job.node_completions.insert(
            "n2".into(),
            NodeCompletion {
                code: 0,
                signal: 9 | OOM_SIGNAL_FLAG,
            },
        );
        assert!(job.reported_oom());
    }

    #[test]
    fn held_nodes_leaves_out_the_nodes_that_reported() {
        let mut job = make_job();
        job.allocated_nodes = vec!["n1".into(), "n2".into(), "n3".into()];
        job.node_completions
            .insert("n2".into(), NodeCompletion { code: 0, signal: 0 });

        assert_eq!(job.held_nodes(), ["n1".to_string(), "n3".to_string()]);
    }

    #[test]
    fn held_allocations_exclude_completed_and_unassigned_nodes_without_duplicates() {
        let mut job = make_job();
        job.allocated_nodes = vec!["n3".into(), "n2".into(), "n1".into(), "n3".into()];
        job.node_completions
            .insert("n2".into(), NodeCompletion::default());
        for (name, cpus) in [("n1", 1), ("n2", 2), ("n3", 3), ("other", 4)] {
            job.per_node_alloc
                .insert(name.into(), ResourceAllocations::with_scalar(cpus, 0));
        }
        let allocations: HashMap<_, _> = job
            .held_allocations()
            .map(|(node, slice)| (node.as_str(), slice.cpus))
            .collect();
        assert_eq!(allocations, [("n1", 1), ("n3", 3)].into());
        assert_eq!(job.held_allocations().count(), 2);
        assert_eq!(job.held_nodes(), ["n3", "n1", "n3"]);
        assert!(job.holds_a_placement());
        for name in ["n1", "n3"] {
            job.node_completions
                .insert(name.into(), NodeCompletion::default());
        }
        assert!(!job.holds_a_placement());
        assert!(job.held_nodes().is_empty());
        assert_eq!(job.held_allocations().count(), 0);
    }

    #[test]
    fn small_held_allocations_exclude_completed_and_unassigned_nodes() {
        for names in [vec!["n1"], vec!["n1", "n2"]] {
            let mut job = make_job();
            job.allocated_nodes = names.into_iter().map(String::from).collect();
            for name in ["n1", "n2", "other"] {
                job.per_node_alloc
                    .insert(name.into(), ResourceAllocations::with_scalar(1, 0));
            }
            job.node_completions
                .insert("n2".into(), NodeCompletion::default());
            let held: Vec<_> = job
                .held_allocations()
                .map(|(name, _)| name.as_str())
                .collect();
            assert_eq!(held, ["n1"]);
        }
    }

    #[test]
    fn a_retained_node_reported_but_is_still_charged() {
        let mut job = make_job();
        job.allocated_nodes = vec!["n1".into(), "n2".into(), "n3".into()];
        for node in ["n1", "n2"] {
            job.node_completions
                .insert(node.into(), NodeCompletion { code: 0, signal: 0 });
        }
        job.retained_nodes.insert("n2".into());

        assert_eq!(job.held_nodes(), ["n2".to_string(), "n3".to_string()]);
        assert_eq!(job.held_node_names().collect::<Vec<_>>(), ["n2", "n3"]);
        assert_eq!(job.running_nodes(), ["n3".to_string()]);
        assert_eq!(job.released_nodes(), ["n1".to_string()]);
        assert!(job.is_held_on("n2") && !job.still_runs_on("n2"));

        for node in ["n1", "n2", "n3"] {
            job.per_node_alloc
                .insert(node.into(), ResourceAllocations::with_scalar(1, 0));
        }
        let mut held: Vec<_> = job
            .held_allocations()
            .map(|(node, _)| node.as_str())
            .collect();
        held.sort_unstable();
        assert_eq!(held, ["n2", "n3"]);

        job.node_completions
            .insert("n3".into(), NodeCompletion { code: 0, signal: 0 });
        assert!(job.holds_a_placement());

        job.clear_node_reports();
        assert!(job.node_completions.is_empty() && job.retained_nodes.is_empty());
    }

    #[test]
    fn finished_nodes_are_the_allocated_ones_that_reported() {
        let mut job = make_job();
        job.allocated_nodes = vec!["n1".into(), "n2".into(), "n3".into()];
        job.node_completions
            .insert("n3".into(), NodeCompletion { code: 0, signal: 0 });
        job.node_completions
            .insert("n2".into(), NodeCompletion { code: 1, signal: 0 });

        assert_eq!(job.finished_nodes(), ["n2".to_string(), "n3".to_string()]);
    }

    // A snapshot from before the field existed must still restore.
    #[test]
    fn a_job_without_a_first_failed_node_still_deserializes() {
        let mut job = make_job();
        job.first_failed_node = Some("n2".into());
        let mut value = serde_json::to_value(&job).unwrap();
        value.as_object_mut().unwrap().remove("first_failed_node");

        let back: Job = serde_json::from_value(value).unwrap();
        assert_eq!(back.first_failed_node, None);
    }

    #[test]
    fn a_job_without_retained_nodes_still_deserializes() {
        let mut job = make_job();
        job.retained_nodes.insert("n1".into());
        let mut value = serde_json::to_value(&job).unwrap();
        assert!(value.get("retained_nodes").is_some());
        value.as_object_mut().unwrap().remove("retained_nodes");

        let back: Job = serde_json::from_value(value).unwrap();
        assert!(back.retained_nodes.is_empty());
    }

    #[test]
    fn the_first_failed_copy_decides_the_reported_outcome() {
        let mut job = make_job();
        job.allocated_nodes = vec!["n1".into(), "n2".into()];
        job.node_completions.insert(
            "n1".into(),
            NodeCompletion {
                code: 0,
                signal: 15,
            },
        );
        job.node_completions
            .insert("n2".into(), NodeCompletion { code: 3, signal: 0 });
        assert_eq!(
            job.reported_outcome().signal,
            15,
            "without a failed copy the batch node decides"
        );

        job.first_failed_node = Some("n2".into());

        let outcome = job.reported_outcome();
        assert_eq!(
            (outcome.state, outcome.exit_code, outcome.signal),
            (JobState::Failed, 3, 0)
        );
        assert_eq!(outcome.reason, PendingReason::NonZeroExitCode);
    }

    #[test]
    fn a_reported_oom_kill_shows_in_the_state_not_the_signal() {
        let mut job = make_job();
        job.allocated_nodes = vec!["n1".into()];
        job.node_completions.insert(
            "n1".into(),
            NodeCompletion {
                code: 0,
                signal: 9 | OOM_SIGNAL_FLAG,
            },
        );

        let outcome = job.reported_outcome();

        assert_eq!(outcome.state, JobState::OutOfMemory);
        assert_eq!(outcome.signal, 9);
    }

    fn oom_kill() -> NodeCompletion {
        NodeCompletion {
            code: 0,
            signal: 9 | OOM_SIGNAL_FLAG,
        }
    }

    #[test]
    fn a_later_oom_kill_cannot_override_the_first_failure() {
        let mut job = make_job();
        job.allocated_nodes = vec!["n1".into(), "n2".into(), "n3".into()];
        job.first_failed_node = Some("n2".into());
        job.node_completions.insert(
            "n1".into(),
            NodeCompletion {
                code: 0,
                signal: 15,
            },
        );
        job.node_completions
            .insert("n2".into(), NodeCompletion { code: 3, signal: 0 });
        job.node_completions.insert("n3".into(), oom_kill());

        let outcome = job.reported_outcome();

        assert_eq!(
            (outcome.state, outcome.exit_code, outcome.signal),
            (JobState::Failed, 3, 0)
        );
    }

    #[test]
    fn a_first_failure_that_was_an_oom_kill_ends_the_run_as_one() {
        let mut job = make_job();
        job.allocated_nodes = vec!["n1".into(), "n2".into()];
        job.first_failed_node = Some("n2".into());
        job.node_completions.insert(
            "n1".into(),
            NodeCompletion {
                code: 0,
                signal: 15,
            },
        );
        job.node_completions.insert("n2".into(), oom_kill());

        let outcome = job.reported_outcome();

        assert_eq!((outcome.state, outcome.signal), (JobState::OutOfMemory, 9));
    }

    /// Older controllers apply this rule to every log they write, so a run
    /// without a recorded first failure must keep it.
    #[test]
    fn without_a_recorded_first_failure_any_nodes_oom_kill_counts() {
        let mut job = make_job();
        job.allocated_nodes = vec!["n1".into(), "n2".into()];
        job.node_completions
            .insert("n1".into(), NodeCompletion { code: 0, signal: 0 });
        job.node_completions.insert("n2".into(), oom_kill());

        assert_eq!(job.reported_outcome().state, JobState::OutOfMemory);
    }

    #[test]
    fn a_run_without_a_recorded_placement_follows_its_script() {
        use crate::script_placement::ResolvedPlacement;

        let mut job = make_job();
        job.spec.script = Some("#!/bin/bash\nsrun ./train\n".into());
        assert_eq!(job.script_placement(), ResolvedPlacement::BatchHost);

        job.spec.script = Some("#!/bin/bash\n./train\n".into());
        assert_eq!(job.script_placement(), ResolvedPlacement::AllNodes);
    }

    #[test]
    fn a_run_with_a_recorded_placement_keeps_it_whatever_its_script() {
        use crate::script_placement::ResolvedPlacement;

        let mut job = make_job();
        job.spec.script = Some("#!/bin/bash\nsrun ./train\n".into());
        job.resolved_placement = Some(ResolvedPlacement::AllNodes);

        assert_eq!(job.script_placement(), ResolvedPlacement::AllNodes);
    }

    fn runner_spec(
        num_nodes: u32,
        requested: Option<crate::script_placement::ScriptPlacement>,
    ) -> JobSpec {
        JobSpec {
            script: Some("#!/bin/bash\n./runner.sh\n".into()),
            script_placement: requested,
            num_nodes,
            ..Default::default()
        }
    }

    #[test]
    fn a_placement_the_scan_would_miss_on_several_nodes_needs_aware_agents() {
        use crate::script_placement::ScriptPlacement::{Auto, BatchHost};

        assert!(runner_spec(2, Some(BatchHost)).needs_placement_aware_agents(Auto));
        assert!(
            runner_spec(2, None).needs_placement_aware_agents(BatchHost),
            "the cluster default applies to a job that chose nothing"
        );
        let pmix = JobSpec {
            mpi: Some("pmix".into()),
            ..runner_spec(1, Some(BatchHost))
        };
        assert!(
            pmix.needs_placement_aware_agents(Auto),
            "a PMIx batch host runs the script as a rank or a driver"
        );
    }

    #[test]
    fn a_launch_the_placement_does_not_change_needs_no_aware_agents() {
        use crate::script_placement::ScriptPlacement::{AllNodes, Auto, BatchHost};

        assert!(!runner_spec(2, None).needs_placement_aware_agents(Auto));
        assert!(
            !runner_spec(2, Some(AllNodes)).needs_placement_aware_agents(BatchHost),
            "the scan already runs this script on every node"
        );
        assert!(
            !runner_spec(1, Some(BatchHost)).needs_placement_aware_agents(Auto),
            "one node runs the script once either way"
        );
        let srun = JobSpec {
            srun_job: true,
            ..runner_spec(2, Some(BatchHost))
        };
        assert!(!srun.needs_placement_aware_agents(Auto));
    }

    #[test]
    fn every_batch_job_needs_native_nodes() {
        use crate::script_placement::ScriptPlacement::AllNodes;

        assert!(runner_spec(1, None).needs_native_nodes());
        assert!(runner_spec(2, Some(AllNodes)).needs_native_nodes());
        let spurjob = JobSpec {
            script: None,
            argv: vec!["./train".into()],
            ..runner_spec(2, None)
        };
        assert!(
            !spurjob.needs_native_nodes(),
            "a SpurJob carries no script, so the operator can launch it"
        );
    }

    #[test]
    fn a_requested_placement_round_trips_through_the_spec() {
        use crate::script_placement::ScriptPlacement;

        let spec = JobSpec {
            script_placement: Some(ScriptPlacement::BatchHost),
            ..Default::default()
        };
        let json = serde_json::to_value(&spec).unwrap();
        assert_eq!(json["script_placement"], "batch-host");
        let back: JobSpec = serde_json::from_value(json).unwrap();
        assert_eq!(back.script_placement, Some(ScriptPlacement::BatchHost));
    }

    // Pre-placement JobSpec and Job must still deserialize, or spurctld crashes on replay.
    #[test]
    fn a_spec_and_job_without_placements_still_deserialize() {
        let mut job = make_job();
        job.spec.script_placement = Some(crate::script_placement::ScriptPlacement::AllNodes);
        job.resolved_placement = Some(crate::script_placement::ResolvedPlacement::AllNodes);
        let mut value = serde_json::to_value(&job).unwrap();
        value.as_object_mut().unwrap().remove("resolved_placement");
        value["spec"]
            .as_object_mut()
            .unwrap()
            .remove("script_placement");

        let back: Job = serde_json::from_value(value).unwrap();
        assert_eq!(back.spec.script_placement, None);
        assert_eq!(back.resolved_placement, None);
    }

    #[test]
    fn occupies_resources_is_true_for_running_regardless_of_placement() {
        let mut job = make_job();
        job.state = JobState::Running;
        assert!(job.occupies_resources());
    }

    // Pre-`pty` JobSpec must still deserialize, or spurctld crashes on replay.
    #[test]
    fn job_spec_deserializes_without_pty_field() {
        let mut value = serde_json::to_value(JobSpec::default()).unwrap();
        value.as_object_mut().unwrap().remove("pty");
        let spec: JobSpec = serde_json::from_value(value).unwrap();
        assert!(!spec.pty);
    }

    // A job logged by an older controller decodes as not keepalive-capable, so
    // its allocation stays exempt from InactiveLimit reaping.
    #[test]
    fn job_spec_deserializes_without_client_keepalive_field() {
        let mut value = serde_json::to_value(JobSpec::default()).unwrap();
        value.as_object_mut().unwrap().remove("client_keepalive");
        let spec: JobSpec = serde_json::from_value(value).unwrap();
        assert!(!spec.client_keepalive);
    }

    #[test]
    fn resolved_stdout_default_is_absolute_under_work_dir() {
        let job = Job::new(
            7,
            JobSpec {
                work_dir: "/home/alice".into(),
                ..Default::default()
            },
        );
        assert_eq!(job.resolved_stdout(), "/home/alice/spur-7.out");
        assert_eq!(job.resolved_stderr(), "/home/alice/spur-7.out");
    }

    #[test]
    fn resolved_stdout_empty_work_dir_anchors_to_default() {
        let job = Job::new(
            7,
            JobSpec {
                work_dir: String::new(),
                ..Default::default()
            },
        );
        // Matches where the agent launches the job, so reported/computed paths agree.
        assert_eq!(
            job.resolved_stdout(),
            format!("{}/spur-7.out", DEFAULT_WORK_DIR)
        );
    }

    #[test]
    fn resolved_stdout_relative_pattern_joined_and_substituted() {
        let job = Job::new(
            42,
            JobSpec {
                work_dir: "/work".into(),
                stdout_path: Some("out-%j.log".into()),
                ..Default::default()
            },
        );
        assert_eq!(job.resolved_stdout(), "/work/out-42.log");
    }

    #[test]
    fn resolved_stderr_follows_stdout_unless_set() {
        let mut job = Job::new(
            42,
            JobSpec {
                work_dir: "/work".into(),
                stdout_path: Some("out-%j.log".into()),
                ..Default::default()
            },
        );
        assert_eq!(job.resolved_stderr(), "/work/out-42.log");

        job.spec.stderr_path = Some("err-%j.log".into());
        assert_eq!(job.resolved_stderr(), "/work/err-42.log");
    }

    #[test]
    fn resolved_stdout_absolute_pattern_passes_through() {
        let job = Job::new(
            9,
            JobSpec {
                work_dir: "/work".into(),
                stdout_path: Some("/shared/job-%j.out".into()),
                ..Default::default()
            },
        );
        assert_eq!(job.resolved_stdout(), "/shared/job-9.out");
    }

    // A crafted job name must not turn a relative pattern absolute and escape
    // work_dir: relativity is judged on the pattern, not the substituted value.
    #[test]
    fn resolved_stdout_injected_absolute_name_stays_under_work_dir() {
        let job = Job::new(
            5,
            JobSpec {
                name: "/abs/evil".into(),
                work_dir: "/work".into(),
                stdout_path: Some("%x.out".into()),
                ..Default::default()
            },
        );
        assert_eq!(job.resolved_stdout(), "/work/abs/evil.out");
    }

    // A `%` code appearing inside a substituted value is not re-expanded.
    #[test]
    fn resolved_stdout_substituted_value_not_re_expanded() {
        let job = Job::new(
            7,
            JobSpec {
                name: "%u".into(),
                user: "bob".into(),
                work_dir: "/work".into(),
                stdout_path: Some("%x.out".into()),
                ..Default::default()
            },
        );
        assert_eq!(job.resolved_stdout(), "/work/%u.out");
    }

    // Absoluteness is guaranteed at submission (CLI cwd, agent /tmp fallback),
    // not fabricated here: a relative work_dir yields a relative path.
    #[test]
    fn resolved_stdout_relative_work_dir_anchored_as_is() {
        let job = Job::new(
            3,
            JobSpec {
                work_dir: "relwork".into(),
                stdout_path: Some("out.log".into()),
                ..Default::default()
            },
        );
        assert_eq!(job.resolved_stdout(), "relwork/out.log");
    }

    #[test]
    fn effective_num_nodes_caps_at_task_count() {
        let spec = JobSpec {
            num_nodes: 4,
            num_tasks: 1,
            tasks_per_node: None,
            ..Default::default()
        };
        assert_eq!(spec.effective_num_nodes(), 1);
    }

    #[test]
    fn effective_num_nodes_caps_at_partial_task_count() {
        let spec = JobSpec {
            num_nodes: 4,
            num_tasks: 3,
            tasks_per_node: None,
            ..Default::default()
        };
        assert_eq!(spec.effective_num_nodes(), 3);
    }

    #[test]
    fn effective_num_nodes_keeps_exact_fit() {
        let spec = JobSpec {
            num_nodes: 4,
            num_tasks: 4,
            tasks_per_node: None,
            ..Default::default()
        };
        assert_eq!(spec.effective_num_nodes(), 4);
    }

    #[test]
    fn effective_num_nodes_does_not_grow_beyond_request() {
        let spec = JobSpec {
            num_nodes: 4,
            num_tasks: 8,
            tasks_per_node: None,
            ..Default::default()
        };
        assert_eq!(spec.effective_num_nodes(), 4);
    }

    #[test]
    fn effective_num_nodes_honors_explicit_tasks_per_node() {
        let spec = JobSpec {
            num_nodes: 4,
            num_tasks: 1,
            tasks_per_node: Some(2),
            ..Default::default()
        };
        assert_eq!(spec.effective_num_nodes(), 4);
    }

    #[test]
    fn effective_num_nodes_floors_at_one() {
        let spec = JobSpec {
            num_nodes: 0,
            num_tasks: 0,
            tasks_per_node: None,
            ..Default::default()
        };
        assert_eq!(spec.effective_num_nodes(), 1);
    }

    #[test]
    fn effective_memory_mb_uses_per_node_when_set() {
        let spec = JobSpec {
            memory_per_node_mb: Some(1024),
            ..Default::default()
        };
        assert_eq!(effective_memory_mb(&spec, 3), 3072);
    }

    #[test]
    fn effective_memory_mb_falls_back_to_per_cpu() {
        let spec = JobSpec {
            memory_per_node_mb: None,
            memory_per_cpu_mb: Some(512),
            num_tasks: 4,
            cpus_per_task: 2,
            ..Default::default()
        };
        // 4 tasks * 2 cpus/task * 512 MB/cpu
        assert_eq!(effective_memory_mb(&spec, 1), 4096);
    }

    #[test]
    fn effective_memory_mb_falls_back_to_per_gpu_over_the_gpu_total() {
        let spec = JobSpec {
            memory_per_gpu_mb: Some(1024),
            num_nodes: 2,
            num_tasks: 2,
            gpus: Some(crate::gpu_request::GpuRequest {
                count: 3,
                gpu_type: None,
            }),
            ..Default::default()
        };
        assert_eq!(effective_memory_mb(&spec, 2), 3072);
    }

    #[test]
    fn cpus_on_node_takes_the_larger_of_task_and_gpu_sizing() {
        let mut spec = JobSpec {
            cpus_per_task: 2,
            ..Default::default()
        };
        assert_eq!(
            spec.cpus_on_node(4, 2),
            8,
            "no cpus_per_gpu: task sizing only"
        );
        spec.cpus_per_task = 1;
        spec.cpus_per_gpu = Some(16);
        assert_eq!(spec.cpus_on_node(1, 2), 32);
        spec.cpus_per_task = 64;
        spec.cpus_per_gpu = Some(4);
        assert_eq!(
            spec.cpus_on_node(1, 1),
            64,
            "-c dominates a small per-GPU count"
        );
    }

    #[test]
    fn total_cpus_sizes_a_per_gpu_job_by_its_gpus() {
        let spec = JobSpec {
            num_nodes: 1,
            num_tasks: 1,
            cpus_per_task: 1,
            cpus_per_gpu: Some(8),
            gres: vec!["gpu:4".into()],
            ..Default::default()
        };
        assert_eq!(spec.total_cpus(), 32);
    }

    #[test]
    fn total_cpus_sums_each_nodes_task_and_gpu_floor() {
        // -N2 -n10 --gpus=3 --cpus-per-gpu=4: GPUs [2,1], tasks [5,5] -> [8,5].
        let spec = JobSpec {
            num_nodes: 2,
            num_tasks: 10,
            cpus_per_task: 1,
            cpus_per_gpu: Some(4),
            gpus: Some(crate::gpu_request::GpuRequest {
                count: 3,
                gpu_type: None,
            }),
            ..Default::default()
        };
        assert_eq!(spec.total_cpus(), 13);
    }

    #[test]
    fn total_cpus_without_cpus_per_gpu_is_tasks_times_cpus_per_task() {
        let spec = JobSpec {
            num_nodes: 2,
            num_tasks: 3,
            cpus_per_task: 4,
            ..Default::default()
        };
        assert_eq!(spec.total_cpus(), 12);
    }

    #[test]
    fn gpus_per_node_counts_spreads_a_total_evenly() {
        let spec = JobSpec {
            num_nodes: 2,
            gpus: Some(crate::gpu_request::GpuRequest::new(3, None)),
            ..Default::default()
        };
        assert_eq!(gpus_per_node_counts(&spec), vec![2, 1]);
        let none = JobSpec {
            num_nodes: 2,
            ..Default::default()
        };
        assert_eq!(gpus_per_node_counts(&none), vec![0, 0]);
    }

    #[test]
    fn effective_memory_mb_per_cpu_uses_the_per_gpu_cpu_count() {
        let spec = JobSpec {
            num_nodes: 1,
            num_tasks: 1,
            cpus_per_task: 1,
            cpus_per_gpu: Some(8),
            memory_per_cpu_mb: Some(100),
            gres: vec!["gpu:2".into()],
            ..Default::default()
        };
        assert_eq!(effective_memory_mb(&spec, 1), 1600);
    }

    #[test]
    fn cpus_per_task_unset_is_never_persisted_and_cpus_per_gpu_is() {
        let spec = JobSpec {
            cpus_per_task_unset: true,
            cpus_per_gpu: Some(8),
            ..Default::default()
        };
        let back: JobSpec = serde_json::from_str(&serde_json::to_string(&spec).unwrap()).unwrap();
        assert!(!back.cpus_per_task_unset);
        assert_eq!(back.cpus_per_gpu, Some(8));
    }

    #[test]
    fn effective_memory_mb_prefers_per_node_over_per_cpu() {
        let spec = JobSpec {
            memory_per_node_mb: Some(2048),
            memory_per_cpu_mb: Some(512),
            num_tasks: 4,
            cpus_per_task: 2,
            ..Default::default()
        };
        assert_eq!(effective_memory_mb(&spec, 1), 2048);
    }

    #[test]
    fn effective_gpus_zero_when_no_gres() {
        let spec = JobSpec::default();
        assert_eq!(effective_gpus(&spec, 1), 0);
    }

    #[test]
    fn effective_gpus_counts_per_node_times_nodes() {
        let spec = JobSpec {
            gres: vec!["gpu:3".into()],
            ..Default::default()
        };
        assert_eq!(effective_gpus(&spec, 1), 3);
        assert_eq!(effective_gpus(&spec, 2), 6);
    }

    #[test]
    fn effective_gpus_handles_typed_and_ignores_non_gpu() {
        let spec = JobSpec {
            gres: vec!["gpu:mi300x:4".into(), "bandwidth:lustre:100".into()],
            ..Default::default()
        };
        assert_eq!(effective_gpus(&spec, 1), 4);
    }

    #[test]
    fn effective_gpus_sums_multiple_gpu_entries() {
        let spec = JobSpec {
            gres: vec!["gpu:2".into(), "gpu:mi300x:1".into()],
            ..Default::default()
        };
        assert_eq!(effective_gpus(&spec, 1), 3);
    }

    #[test]
    fn effective_gpus_total_is_not_multiplied_by_nodes() {
        // --gpus=N is a job total, not per-node.
        let spec = JobSpec {
            num_nodes: 2,
            gpus: Some(crate::gpu_request::GpuRequest::new(8, None)),
            ..Default::default()
        };
        assert_eq!(effective_gpus(&spec, 2), 8);
    }

    #[test]
    fn effective_gpus_per_task_scales_with_tasks() {
        let spec = JobSpec {
            num_nodes: 2,
            num_tasks: 4,
            tasks_per_node: Some(2),
            gpus_per_task: Some(crate::gpu_request::GpuRequest::new(1, None)),
            ..Default::default()
        };
        assert_eq!(effective_gpus(&spec, 2), 4);
    }

    #[test]
    fn suspended_time_excluded_from_run_time() {
        let mut job = make_job();
        job.start_time = Some(Utc::now() - chrono::Duration::seconds(100));
        job.end_time = Some(Utc::now());
        job.suspended_secs = 30;
        let rt = job.run_time().unwrap().num_seconds();
        assert!((68..=72).contains(&rt), "expected ~70s, got {rt}");
    }

    #[test]
    fn in_progress_suspension_excluded_from_run_time() {
        let mut job = make_job();
        job.start_time = Some(Utc::now() - chrono::Duration::seconds(100));
        job.end_time = None;
        job.suspended_at = Some(Utc::now() - chrono::Duration::seconds(40));
        let rt = job.run_time().unwrap().num_seconds();
        assert!((58..=62).contains(&rt), "expected ~60s, got {rt}");
    }

    #[test]
    fn effective_deadline_extends_by_suspended_time() {
        let mut job = make_job();
        let start = Utc::now();
        job.suspended_secs = 50;
        let dl = job.effective_deadline(start, chrono::Duration::seconds(100));
        assert_eq!((dl - start).num_seconds(), 150);
    }

    #[test]
    fn test_state_transitions() {
        let mut job = make_job();
        assert_eq!(job.state, JobState::Pending);

        job.transition(JobState::Running).unwrap();
        assert_eq!(job.state, JobState::Running);
        assert!(job.start_time.is_none()); // start_time set externally

        job.transition(JobState::Completed).unwrap();
        assert_eq!(job.state, JobState::Completed);
        assert!(job.end_time.is_some());
    }

    #[test]
    fn node_completion_defaults_and_construct() {
        let c = NodeCompletion { code: 7, signal: 0 };
        assert_eq!(c.code, 7);
        assert_eq!(c.signal, 0);
        let d = NodeCompletion::default();
        assert_eq!(d.code, 0);
        assert_eq!(d.signal, 0);
    }

    #[test]
    fn job_has_exit_signal_field_default_none() {
        let job = Job::new(1, JobSpec::default());
        assert_eq!(job.exit_signal, 0);
        assert_eq!(job.derived_exit_code, 0);
        assert!(job.node_completions.is_empty());
    }

    #[test]
    fn derived_completion_primary_exit() {
        let mut nc = HashMap::new();
        nc.insert("n0".to_string(), NodeCompletion { code: 2, signal: 0 });
        nc.insert("n1".to_string(), NodeCompletion { code: 7, signal: 0 });
        let (state, code, signal) = Job::derived_completion(&nc, "n0");
        assert_eq!(state, JobState::Failed);
        assert_eq!(code, 2);
        assert_eq!(signal, 0);
    }

    #[test]
    fn derived_completion_primary_signaled() {
        let mut nc = HashMap::new();
        nc.insert("n0".to_string(), NodeCompletion { code: 0, signal: 9 });
        let (state, code, signal) = Job::derived_completion(&nc, "n0");
        assert_eq!(state, JobState::Failed);
        assert_eq!(code, 0);
        assert_eq!(signal, 9);
    }

    #[test]
    fn derived_completion_clean_success() {
        let mut nc = HashMap::new();
        nc.insert("n0".to_string(), NodeCompletion { code: 0, signal: 0 });
        let (state, code, signal) = Job::derived_completion(&nc, "n0");
        assert_eq!(state, JobState::Completed);
        assert_eq!(code, 0);
        assert_eq!(signal, 0);
    }

    #[test]
    fn derived_completion_missing_primary_falls_back() {
        let mut nc = HashMap::new();
        nc.insert("nX".to_string(), NodeCompletion { code: 4, signal: 0 });
        let (state, code, _signal) = Job::derived_completion(&nc, "n0");
        assert_eq!(state, JobState::Failed);
        assert_eq!(code, 4);
    }

    #[test]
    fn derived_completion_missing_primary_prefers_signaled() {
        // Missing primary, a signaled node and a higher plain-exit node: the
        // signaled node wins so the signal isn't masked by the higher code.
        let mut nc = HashMap::new();
        nc.insert("a".to_string(), NodeCompletion { code: 9, signal: 0 });
        nc.insert(
            "b".to_string(),
            NodeCompletion {
                code: 0,
                signal: 11,
            },
        );
        let (state, code, signal) = Job::derived_completion(&nc, "missing");
        assert_eq!(state, JobState::Failed);
        assert_eq!(code, 0);
        assert_eq!(signal, 11);
    }

    #[test]
    fn derived_completion_empty_map_is_clean() {
        let nc = HashMap::new();
        let (state, code, signal) = Job::derived_completion(&nc, "n0");
        assert_eq!(state, JobState::Completed);
        assert_eq!((code, signal), (0, 0));
    }

    #[test]
    fn derived_completion_primary_mixed_code_and_signal() {
        // A single node that both exited non-zero AND was signaled: both propagate.
        let mut nc = HashMap::new();
        nc.insert(
            "n0".to_string(),
            NodeCompletion {
                code: 5,
                signal: 11,
            },
        );
        let (state, code, signal) = Job::derived_completion(&nc, "n0");
        assert_eq!(state, JobState::Failed);
        assert_eq!(code, 5);
        assert_eq!(signal, 11);
    }

    #[test]
    fn only_a_completing_run_signalled_for_a_limit_is_stopping_for_the_time_limit() {
        let mut job = timed_out_job();
        job.state = JobState::Running;
        assert!(!job.is_stopping_for_time_limit());
        job.state = JobState::Completing;
        assert!(job.is_stopping_for_time_limit());
        job.time_limit_signaled_at = None;
        job.cancel_signaled_at = Some(Utc::now());
        assert!(!job.is_stopping_for_time_limit());
    }

    /// A job whose run the watchdog signalled for exhausting its time limit.
    fn timed_out_job() -> Job {
        let mut job = make_job();
        job.time_limit_signaled_at = Some(Utc::now());
        job
    }

    #[test]
    fn completion_verdict_reports_timeout_for_a_job_killed_by_its_time_limit() {
        // The regression: SIGTERM from the watchdog looks exactly like any other
        // signal death to derived_completion, which reports Failed.
        let (state, reason) = timed_out_job().completion_verdict(JobState::Failed, 0, 15, false);
        assert_eq!(state, JobState::Timeout);
        assert_eq!(reason, PendingReason::TimeLimit);
    }

    #[test]
    fn completion_verdict_reports_timeout_when_the_job_exits_cleanly_on_sigterm() {
        // A script that traps SIGTERM, checkpoints, and exits 0 still ran out of
        // time; the run's outcome is not the handler's exit status.
        let (state, reason) = timed_out_job().completion_verdict(JobState::Completed, 0, 0, false);
        assert_eq!(state, JobState::Timeout);
        assert_eq!(reason, PendingReason::TimeLimit);
    }

    #[test]
    fn completion_verdict_names_a_launch_failure_unless_something_stronger_ended_the_run() {
        let mut job = make_job();
        job.launch_failure_detail = Some("pivot_root failed".into());

        let (state, reason) = job.completion_verdict(JobState::Completed, 0, 0, false);
        assert_eq!(state, JobState::Failed);
        assert_eq!(reason, PendingReason::JobLaunchFailure);

        let (state, _) = job.completion_verdict(JobState::Failed, 1, 0, true);
        assert_eq!(state, JobState::OutOfMemory);

        job.time_limit_signaled_at = Some(chrono::Utc::now());
        let (state, reason) = job.completion_verdict(JobState::Failed, 0, 15, false);
        assert_eq!(state, JobState::Timeout);
        assert_eq!(reason, PendingReason::TimeLimit);
    }

    #[test]
    fn completion_verdict_leaves_an_unsignalled_death_alone() {
        // Nothing to do with the time limit: a job killed by an external SIGKILL
        // must keep reporting Failed / RaisedSignal.
        let (state, reason) = make_job().completion_verdict(JobState::Failed, 0, 9, false);
        assert_eq!(state, JobState::Failed);
        assert_eq!(reason, PendingReason::RaisedSignal);

        let (state, reason) = make_job().completion_verdict(JobState::Failed, 42, 0, false);
        assert_eq!(state, JobState::Failed);
        assert_eq!(reason, PendingReason::NonZeroExitCode);

        let (state, reason) = make_job().completion_verdict(JobState::Completed, 0, 0, false);
        assert_eq!(state, JobState::Completed);
        assert_eq!(reason, PendingReason::None);
    }

    #[test]
    fn completion_verdict_lets_an_oom_kill_outrank_the_time_limit() {
        // Kernel evidence of a specific failure the user must act on beats the
        // controller's own reason for signalling the job.
        let (state, reason) = timed_out_job().completion_verdict(JobState::Failed, 0, 9, true);
        assert_eq!(state, JobState::OutOfMemory);
        assert_eq!(reason, PendingReason::OutOfMemory);
    }

    fn cancelled_job() -> Job {
        let mut job = make_job();
        job.cancel_signaled_at = Some(Utc::now());
        job
    }

    #[test]
    fn completion_verdict_reports_cancelled_for_a_signalled_run() {
        // Without the marker the SIGTERM death reads as Failed and the user who
        // ran scancel is told their job crashed.
        let (state, reason) = cancelled_job().completion_verdict(JobState::Failed, 0, 15, false);
        assert_eq!(state, JobState::Cancelled);
        assert_eq!(reason, PendingReason::None);
    }

    #[test]
    fn completion_verdict_reports_cancelled_when_the_job_exits_cleanly_on_sigterm() {
        let (state, _) = cancelled_job().completion_verdict(JobState::Completed, 0, 0, false);
        assert_eq!(state, JobState::Cancelled);
    }

    #[test]
    fn completion_verdict_lets_the_time_limit_and_oom_outrank_a_cancel() {
        let mut job = cancelled_job();
        job.time_limit_signaled_at = Some(Utc::now());
        let (state, _) = job.completion_verdict(JobState::Failed, 0, 15, false);
        assert_eq!(state, JobState::Timeout);

        let (state, _) = cancelled_job().completion_verdict(JobState::Failed, 0, 9, true);
        assert_eq!(state, JobState::OutOfMemory);
    }

    #[test]
    fn end_of_run_state_reports_a_preempt_cancel_as_preempted() {
        let mut job = cancelled_job();
        job.preempt_mode = Some("Cancel".into());
        assert_eq!(
            job.end_of_run_state(JobState::Cancelled),
            JobState::Preempted
        );

        // A plain scancel, and a preempt-requeue, keep their own verdict.
        assert_eq!(
            cancelled_job().end_of_run_state(JobState::Cancelled),
            JobState::Cancelled
        );
        let mut requeued = cancelled_job();
        requeued.preempt_mode = Some("Requeue".into());
        assert_eq!(
            requeued.end_of_run_state(JobState::Cancelled),
            JobState::Cancelled
        );
    }

    #[test]
    fn a_preempt_cancelled_run_may_wait_in_completing() {
        let mut job = make_job();
        job.state = JobState::Preempted;
        job.transition(JobState::Completing).unwrap();
        assert_eq!(job.state, JobState::Completing);
        job.transition(JobState::Cancelled).unwrap();
    }

    /// A job as an older controller serialized it, before `cancel_signaled_at` and
    /// `preempt_pending` existed. Never regenerate: a failure means the new field
    /// needs a default, not a new fixture.
    const FROZEN_PRE_GRACE_JOB: &str = r#"{
            "job_id": 7,
            "spec": {
                "name": "old", "user": "alice", "uid": 0, "gid": 0,
                "cpus_per_task": 1, "num_nodes": 1, "num_tasks": 1,
                "gres": [],
                "argv": [],
                "environment": {},
                "dependency": [],
                "requeue": false,
                "exclusive": false,
                "hold": false,
                "interactive": false,
                "mail_type": [],
                "container_mounts": [],
                "container_readonly": false,
                "container_mount_home": false,
                "container_env": {},
                "container_remap_root": false,
                "spread_job": false,
                "host_network": false,
                "privileged": false,
                "host_ipc": false,
                "extra_resources": {},
                "work_dir": "/tmp"
            },
            "state": "RUNNING",
            "pending_reason": "None",
            "priority": 1000,
            "submit_time": "2026-01-02T03:04:05Z",
            "start_time": null,
            "end_time": null,
            "allocated_nodes": ["n1"],
            "allocated_resources": null,
            "exit_code": null,
            "exit_signal": 0,
            "derived_exit_code": 0,
            "requeue_count": 0,
            "preempt_requeue_count": 0,
            "user_requeue_count": 0,
            "run_attempt": 0,
            "node_completions": {},
            "time_limit_signaled_at": null,
            "suspended_secs": 0
        }"#;

    // Replay of an older Raft log or snapshot must still deserialize, or
    // spurctld crashes on restart.
    #[test]
    fn job_deserializes_without_cancel_signaled_at_field() {
        let json = FROZEN_PRE_GRACE_JOB;
        let job: Job = serde_json::from_str(json).unwrap();
        assert_eq!(job.job_id, 7);
        assert_eq!(job.state, JobState::Running);
        assert_eq!(job.allocated_nodes, vec!["n1".to_string()]);
        assert!(job.cancel_signaled_at.is_none());
    }

    #[test]
    fn a_frozen_job_from_before_preempt_pending_has_no_grace() {
        let job: Job = serde_json::from_str(FROZEN_PRE_GRACE_JOB).unwrap();
        assert!(job.preempt_pending.is_none());
        assert!(job.spec.submitted_at.is_none());
        assert!(job.preempt_grace().is_none());
        assert_eq!(job.preemption_usage, Default::default());
    }

    #[test]
    fn a_job_without_a_grace_omits_preempt_pending_when_serialized() {
        let json = serde_json::to_value(make_job()).unwrap();
        assert!(json.get("preempt_pending").is_none());
    }

    #[test]
    fn a_pending_preemption_round_trips_on_the_job() {
        let at = DateTime::parse_from_rfc3339("2026-03-04T05:06:07Z")
            .expect("fixture instant")
            .with_timezone(&Utc);
        let pending = PreemptPending {
            preemption_claim: None,
            signaled_at: at,
            deadline: at + chrono::Duration::seconds(90),
            preempted_by: 9,
            preempt_qos: Some("high".into()),
            mode: crate::partition::PreemptMode::Requeue,
            run_attempt: 3,
            requeue_hold_secs: 30,
        };
        let mut job = make_job();
        job.preempt_pending = Some(pending.clone());
        let back: Job = serde_json::from_str(&serde_json::to_string(&job).unwrap()).unwrap();
        assert_eq!(back.preempt_pending, Some(pending));
    }

    #[test]
    fn preempt_grace_ignores_a_warning_recorded_for_an_earlier_run() {
        let at = DateTime::parse_from_rfc3339("2026-03-04T05:06:07Z")
            .expect("fixture instant")
            .with_timezone(&Utc);
        let mut job = make_job();
        job.run_attempt = 2;
        assert!(job.preempt_grace().is_none());

        job.preempt_pending = Some(PreemptPending {
            preemption_claim: None,
            signaled_at: at,
            deadline: at + chrono::Duration::seconds(90),
            preempted_by: 9,
            preempt_qos: None,
            mode: crate::partition::PreemptMode::Cancel,
            run_attempt: 1,
            requeue_hold_secs: 0,
        });
        assert!(job.preempt_grace().is_none());

        job.run_attempt = 1;
        assert_eq!(job.preempt_grace().map(|p| p.preempted_by), Some(9));
    }

    #[test]
    fn a_timed_out_job_finalizes_from_completing() {
        // The completion path routes every job through Completing, so without
        // this transition a timed-out job could not reach its verdict.
        let mut job = make_job();
        job.transition(JobState::Running).unwrap();
        job.transition(JobState::Completing).unwrap();
        job.transition(JobState::Timeout).unwrap();
        assert_eq!(job.state, JobState::Timeout);
    }

    #[test]
    fn completion_state_for_exit_code_maps_expected_states() {
        assert_eq!(
            JobState::completion_state_for_exit_code(0),
            JobState::Completed
        );
        assert_eq!(
            JobState::completion_state_for_exit_code(42),
            JobState::Failed
        );
        assert_eq!(
            JobState::completion_state_for_exit_code(-1),
            JobState::Failed
        );
    }

    #[test]
    fn validate_completion_report_state_accepts_aligned_pairs() {
        assert!(JobState::validate_completion_report_state(JobState::Completed, 0).is_ok());
        assert!(JobState::validate_completion_report_state(JobState::Failed, 7).is_ok());
    }

    #[test]
    fn validate_completion_report_state_rejects_mismatch() {
        let err = JobState::validate_completion_report_state(JobState::Completed, 9).unwrap_err();
        assert!(matches!(
            err,
            CompletionReportStateError::InvalidStateForExitCode {
                reported: JobState::Completed,
                exit_code: 9,
                expected: JobState::Failed
            }
        ));
    }

    #[test]
    fn validate_completion_report_state_rejects_other_terminal_states() {
        let err = JobState::validate_completion_report_state(JobState::Cancelled, 0).unwrap_err();
        assert!(matches!(
            err,
            CompletionReportStateError::InvalidCompletionState {
                reported: JobState::Cancelled
            }
        ));
    }

    #[test]
    fn validate_completion_report_state_rejects_completing() {
        let err = JobState::validate_completion_report_state(JobState::Completing, 0).unwrap_err();
        assert!(matches!(
            err,
            CompletionReportStateError::InvalidCompletionState {
                reported: JobState::Completing
            }
        ));
    }

    #[test]
    fn validate_completion_report_state_rejects_running() {
        let err = JobState::validate_completion_report_state(JobState::Running, 0).unwrap_err();
        assert!(matches!(
            err,
            CompletionReportStateError::InvalidCompletionState {
                reported: JobState::Running
            }
        ));
    }

    #[test]
    fn node_complete_error_retryable() {
        assert!(!NodeCompleteError::JobNotFound { job_id: 1 }.retryable());
        assert!(!NodeCompleteError::NodeNotAllocated {
            job_id: 1,
            node: "n1".into(),
        }
        .retryable());
        assert!(NodeCompleteError::RaftPropose {
            source: anyhow::anyhow!("test"),
        }
        .retryable());
    }

    #[test]
    fn completing_to_cancelled() {
        let mut job = make_job();
        job.transition(JobState::Running).unwrap();
        job.transition(JobState::Completing).unwrap();
        job.transition(JobState::Cancelled).unwrap();
        assert_eq!(job.state, JobState::Cancelled);
        assert!(job.end_time.is_some());
    }

    #[test]
    fn test_invalid_transition() {
        let mut job = make_job();
        assert!(job.transition(JobState::Completed).is_err());
    }

    #[test]
    fn apply_transition_idempotent_terminal_is_noop() {
        // WAL replay / HA follower catch-up re-applies committed entries. A
        // completed job re-completing must be a silent NoOp, not an error.
        let mut job = make_job();
        job.transition(JobState::Running).unwrap();
        job.transition(JobState::Completed).unwrap();

        let outcome = job
            .apply_transition(JobState::Completed)
            .expect("re-applying the current terminal state must not error");
        assert_eq!(outcome, TransitionOutcome::NoOp);
        assert_eq!(job.state, JobState::Completed);
    }

    #[test]
    fn apply_transition_reports_applied_for_real_move() {
        let mut job = make_job();
        let outcome = job
            .apply_transition(JobState::Running)
            .expect("Pending -> Running is legal");
        assert_eq!(outcome, TransitionOutcome::Applied);
        assert_eq!(job.state, JobState::Running);
    }

    #[test]
    fn apply_transition_still_rejects_illegal_move() {
        // Idempotency tolerance must not weaken the state machine: a genuinely
        // illegal move (Completed -> Running) still errors on the apply path.
        let mut job = make_job();
        job.transition(JobState::Running).unwrap();
        job.transition(JobState::Completed).unwrap();
        assert!(job.apply_transition(JobState::Running).is_err());
        assert_eq!(job.state, JobState::Completed);
    }

    #[test]
    fn is_finalized_covers_terminal_and_preempted_but_not_active() {
        // Distinct from is_terminal(): Preempted is finalized (end of run) but
        // NOT terminal (it may be requeued to Pending).
        assert!(JobState::Preempted.is_finalized());
        assert!(!JobState::Preempted.is_terminal());
        assert!(JobState::Completed.is_finalized());
        assert!(JobState::Cancelled.is_finalized());
        // Active / schedulable states are not finalized.
        assert!(!JobState::Running.is_finalized());
        assert!(!JobState::Completing.is_finalized());
        assert!(!JobState::Suspended.is_finalized());
        assert!(!JobState::Pending.is_finalized());
    }

    #[test]
    fn requeued_is_finalized_but_not_terminal() {
        // Like Preempted, Requeued ends a run for accounting but returns the
        // job to Pending, so it must not be treated as terminal.
        assert!(JobState::Requeued.is_finalized());
        assert!(!JobState::Requeued.is_terminal());
        assert!(!JobState::Requeued.is_active());
        assert_eq!(JobState::Requeued.display(), "REQUEUED");
        assert_eq!(JobState::Requeued.code(), "RQ");
        assert_eq!(
            JobState::from_proto(JobState::Requeued.to_proto()),
            JobState::Requeued
        );
    }

    #[test]
    fn a_running_run_can_end_preempted_and_then_re_pend() {
        let mut job = make_job();
        job.transition(JobState::Running).unwrap();

        job.transition(JobState::Preempted).unwrap();
        job.transition(JobState::Pending).unwrap();

        assert_eq!(job.state, JobState::Pending);
    }

    #[test]
    fn requeue_to_pending_covers_live_and_terminal_states() {
        // A live run finalizes through Requeued to Pending.
        let mut job = make_job();
        job.transition(JobState::Running).unwrap();
        job.requeue_to_pending().unwrap();
        assert_eq!(job.state, JobState::Pending);
        assert!(job.end_time.is_none(), "re-pend clears end_time");

        // Every terminal batch state can be put back in the queue.
        for terminal in [
            JobState::Completed,
            JobState::Cancelled,
            JobState::Failed,
            JobState::Timeout,
            JobState::NodeFail,
            JobState::OutOfMemory,
            JobState::Deadline,
        ] {
            let mut j = make_job();
            j.state = terminal;
            j.requeue_to_pending()
                .unwrap_or_else(|e| panic!("{terminal:?} must be requeue-able: {e}"));
            assert_eq!(j.state, JobState::Pending);
        }
    }

    #[test]
    fn general_transition_never_resurrects_a_finished_job() {
        // The invariant the guarded requeue path preserves: no ordinary
        // `transition()` caller can move a finished run back to Pending.
        for terminal in [
            JobState::Completed,
            JobState::Cancelled,
            JobState::OutOfMemory,
            JobState::Deadline,
        ] {
            let mut j = make_job();
            j.state = terminal;
            assert!(
                j.transition(JobState::Pending).is_err(),
                "{terminal:?} -> Pending must not be a general transition"
            );
        }
        // Requeuing a Pending or Completing job is likewise rejected.
        let mut pending = make_job();
        assert!(pending.requeue_to_pending().is_err());
    }

    #[test]
    fn apply_transition_noop_on_non_terminal_repeat() {
        let mut job = make_job();
        job.transition(JobState::Running).unwrap();
        let outcome = job.apply_transition(JobState::Running).unwrap();
        assert_eq!(outcome, TransitionOutcome::NoOp);
        assert_eq!(job.state, JobState::Running);
    }

    #[test]
    fn suspended_routes_through_completing() {
        // A suspended job's completion can route through Completing (Slurm JOB_COMPLETING).
        let mut job = make_job();
        job.transition(JobState::Running).unwrap();
        job.transition(JobState::Suspended).unwrap();
        job.transition(JobState::Completing).unwrap();
        job.transition(JobState::Completed).unwrap();
        assert_eq!(job.state, JobState::Completed);
    }

    #[test]
    fn deadline_state_is_terminal_and_reachable_only_from_pending() {
        // Terminal flag is what tells the dep engine and the requeue logic
        // that this state can never come back to Pending.
        assert!(JobState::Deadline.is_terminal());
        assert!(!JobState::Deadline.is_active());
        assert_eq!(JobState::Deadline.code(), "DL");
        assert_eq!(JobState::Deadline.display(), "DEADLINE");

        // Pending -> Deadline is the only legal entry. Running/Suspended/
        // already-terminal jobs must NOT silently fall into DEADLINE — those
        // would mask the real reason the job ended.
        let mut p = make_job();
        assert_eq!(p.state, JobState::Pending);
        p.transition(JobState::Deadline).unwrap();
        assert_eq!(p.state, JobState::Deadline);
        assert!(p.end_time.is_some());

        let mut r = make_job();
        r.transition(JobState::Running).unwrap();
        assert!(r.transition(JobState::Deadline).is_err());

        let mut done = make_job();
        done.transition(JobState::Running).unwrap();
        done.transition(JobState::Completed).unwrap();
        assert!(done.transition(JobState::Deadline).is_err());
    }

    #[test]
    fn partition_limit_reasons_match_slurm_strings() {
        // squeue displays these verbatim; verified byte-exact against
        // slurm 25.11.6 (`(PartitionNodeLimit)`), so they must not abbreviate.
        assert_eq!(
            PendingReason::PartitionNodeLimit.display(),
            "PartitionNodeLimit"
        );
        assert_eq!(
            PendingReason::PartitionTimeLimit.display(),
            "PartitionTimeLimit"
        );
    }

    #[test]
    fn out_of_memory_state_terminal_and_reachable_from_active() {
        assert!(JobState::OutOfMemory.is_terminal());
        assert!(!JobState::OutOfMemory.is_active());
        assert_eq!(JobState::OutOfMemory.code(), "OOM");
        assert_eq!(JobState::OutOfMemory.display(), "OUT_OF_MEMORY");

        // Running -> OutOfMemory (direct), Completing -> OutOfMemory, and
        // Suspended -> OutOfMemory are all legal; Pending is not.
        let mut r = make_job();
        r.transition(JobState::Running).unwrap();
        r.transition(JobState::OutOfMemory).unwrap();
        assert_eq!(r.state, JobState::OutOfMemory);
        assert!(r.end_time.is_some());

        let mut c = make_job();
        c.transition(JobState::Running).unwrap();
        c.transition(JobState::Completing).unwrap();
        c.transition(JobState::OutOfMemory).unwrap();
        assert_eq!(c.state, JobState::OutOfMemory);

        let mut p = make_job();
        assert!(p.transition(JobState::OutOfMemory).is_err());
    }

    #[test]
    #[allow(clippy::assertions_on_constants)]
    fn oom_signal_flag_is_outside_real_signal_range() {
        // The sentinel must not collide with any real terminating signal (1..=64)
        // and must be cleanly strippable to recover the underlying SIGKILL.
        assert!(OOM_SIGNAL_FLAG > 64);
        let encoded = OOM_SIGNAL_FLAG | 9;
        assert_ne!(encoded & OOM_SIGNAL_FLAG, 0);
        assert_eq!(encoded & !OOM_SIGNAL_FLAG, 9);
    }

    #[test]
    fn deadline_reason_displays_slurm_string() {
        // Slurm reports this exact string ("DeadLine", note the cap D and L).
        // squeue scrapers and Slurm-compat clients pattern-match on it.
        assert_eq!(PendingReason::DeadLine.display(), "DeadLine");
    }

    /// (variant, exact Slurm 25.11.6 string) for every parity addition.
    const REASON_VOCAB: &[(PendingReason, &str)] = &[
        (PendingReason::PartitionConfig, "PartitionConfig"),
        (PendingReason::PartitionInactive, "PartitionInactive"),
        (PendingReason::Reservation, "Reservation"),
        (PendingReason::QosMaxCpuPerJobLimit, "QOSMaxCpuPerJobLimit"),
        (
            PendingReason::QosMaxWallDurationPerJobLimit,
            "QOSMaxWallDurationPerJobLimit",
        ),
        (PendingReason::QosMaxMemoryPerJob, "QOSMaxMemoryPerJob"),
        (
            PendingReason::QosMaxCpuPerUserLimit,
            "QOSMaxCpuPerUserLimit",
        ),
        (
            PendingReason::QosMaxNodePerUserLimit,
            "QOSMaxNodePerUserLimit",
        ),
        (PendingReason::QosMaxMemoryPerUser, "QOSMaxMemoryPerUser"),
        (
            PendingReason::QosMaxSubmitJobPerUserLimit,
            "QOSMaxSubmitJobPerUserLimit",
        ),
        (
            PendingReason::QosMaxNodePerJobLimit,
            "QOSMaxNodePerJobLimit",
        ),
        (PendingReason::QosMaxGpuPerJobLimit, "QOSMaxGRESPerJob"),
        (PendingReason::QosMaxGpuPerUserLimit, "QOSMaxGRESPerUser"),
        (PendingReason::QosGrpCpuLimit, "QOSGrpCpuLimit"),
        (PendingReason::QosGrpMemLimit, "QOSGrpMemLimit"),
        (PendingReason::QosGrpNodeLimit, "QOSGrpNodeLimit"),
        (PendingReason::QosGrpGpuLimit, "QOSGrpGRES"),
        (PendingReason::QosGrpWallLimit, "QOSGrpWallLimit"),
        (PendingReason::BurstBufferResources, "BurstBufferResources"),
        (PendingReason::BurstBufferStageIn, "BurstBufferStageIn"),
        (PendingReason::JobHoldMaxRequeue, "JobHoldMaxRequeue"),
        (PendingReason::TimeLimit, "TimeLimit"),
        (PendingReason::JobArrayTaskLimit, "JobArrayTaskLimit"),
        (PendingReason::AssocMaxJobsLimit, "AssocMaxJobsLimit"),
        (
            PendingReason::AssocMaxSubmitJobLimit,
            "AssocMaxSubmitJobLimit",
        ),
        (
            PendingReason::AssocMaxCpuPerJobLimit,
            "AssocMaxCpuPerJobLimit",
        ),
        (
            PendingReason::AssocMaxNodePerJobLimit,
            "AssocMaxNodePerJobLimit",
        ),
        (PendingReason::AssocMaxMemPerJob, "AssocMaxMemPerJob"),
        (PendingReason::AssocMaxGpuPerJobLimit, "AssocMaxGRESPerJob"),
        (PendingReason::AssocGrpCpuLimit, "AssocGrpCpuLimit"),
        (PendingReason::AssocGrpNodeLimit, "AssocGrpNodeLimit"),
        (PendingReason::AssocGrpMemLimit, "AssocGrpMemLimit"),
        (PendingReason::AssocGrpGpuLimit, "AssocGrpGRES"),
        (
            PendingReason::AssocMaxWallDurationPerJobLimit,
            "AssocMaxWallDurationPerJobLimit",
        ),
        (
            PendingReason::AssocGrpSubmitJobsLimit,
            "AssocGrpSubmitJobsLimit",
        ),
        (
            PendingReason::QosGrpSubmitJobsLimit,
            "QOSGrpSubmitJobsLimit",
        ),
        (
            PendingReason::QosMaxSubmitJobPerAccountLimit,
            "MaxSubmitJobsPerAccount",
        ),
    ];

    #[test]
    fn reason_vocab_display_matches_slurm_25_11() {
        for (reason, expected) in REASON_VOCAB {
            assert_eq!(reason.display(), *expected, "Display for {reason:?}");
            assert_eq!(format!("{reason}"), *expected, "fmt for {reason:?}");
        }
    }

    #[test]
    fn job_array_task_limit_reason_serializes_by_name() {
        let encoded = serde_json::to_string(&PendingReason::JobArrayTaskLimit).unwrap();
        assert_eq!(encoded, r#""JobArrayTaskLimit""#);
        assert_eq!(
            serde_json::from_str::<PendingReason>(&encoded).unwrap(),
            PendingReason::JobArrayTaskLimit
        );
    }

    #[test]
    fn submit_denial_message_is_human_readable_and_not_the_bare_code() {
        // Submit-count reasons get a specific sentence, distinct from the
        // machine-facing Slurm code.
        let per_account = PendingReason::QosMaxSubmitJobPerAccountLimit;
        assert_ne!(per_account.submit_denial_message(), per_account.display());
        assert!(per_account
            .submit_denial_message()
            .contains("submitted jobs per account"));

        // Reasons outside the submit gate fall back to a generic sentence.
        assert_eq!(
            PendingReason::BurstBufferResources.submit_denial_message(),
            "the job exceeds a configured accounting or QOS limit"
        );
    }

    #[test]
    fn reason_vocab_serde_roundtrips() {
        for (reason, _) in REASON_VOCAB {
            let json = serde_json::to_string(reason).expect("serialize reason");
            let back: PendingReason = serde_json::from_str(&json).expect("deserialize reason");
            assert_eq!(&back, reason, "serde roundtrip for {reason:?}");
        }
    }

    #[test]
    fn preempted_reason_displays_correctly_and_explains_begin_hold() {
        assert_eq!(PendingReason::Preempted.display(), "Preempted");
        assert!(
            PendingReason::Preempted.explains_begin_hold(),
            "Preempted must be treated as a begin-time hold so it is not clobbered"
        );
    }

    // The variant reaches the Raft log through `WalOperation`, so its serialized
    // name is a compatibility surface: renaming or reordering must fail here rather
    // than on a controller replaying a log it cannot parse.
    #[test]
    fn accounting_unavailable_reason_displays_and_roundtrips() {
        assert_eq!(
            PendingReason::AccountingUnavailable.display(),
            "AccountingUnavailable"
        );
        let json = serde_json::to_string(&PendingReason::AccountingUnavailable).unwrap();
        assert_eq!(json, "\"AccountingUnavailable\"");
        let back: PendingReason = serde_json::from_str(&json).unwrap();
        assert_eq!(back, PendingReason::AccountingUnavailable);
    }

    // Same compatibility surface as the variant above.
    #[test]
    fn node_config_unavailable_reason_displays_and_roundtrips() {
        assert_eq!(
            PendingReason::NodeConfigUnavailable.display(),
            "ReqNodeNotAvail, Requested node configuration is not available"
        );
        let json = serde_json::to_string(&PendingReason::NodeConfigUnavailable).unwrap();
        assert_eq!(json, "\"NodeConfigUnavailable\"");
        let back: PendingReason = serde_json::from_str(&json).unwrap();
        assert_eq!(back, PendingReason::NodeConfigUnavailable);
    }

    #[test]
    fn pending_reason_exit_vocabulary_display() {
        assert_eq!(PendingReason::NonZeroExitCode.display(), "NonZeroExitCode");
        assert_eq!(PendingReason::RaisedSignal.display(), "RaisedSignal");
        assert_eq!(
            PendingReason::JobLaunchFailure.display(),
            "JobLaunchFailure"
        );
        assert_eq!(PendingReason::OutOfMemory.display(), "OutOfMemory");
        assert_eq!(PendingReason::BootFail.display(), "BootFailure");
    }

    #[test]
    fn a_description_overrides_the_reason_code_in_user_facing_output() {
        // Mirrors Slurm, where squeue and scontrol print state_desc when it is
        // set and fall back to the state_reason code when it is not.
        let mut job = make_job();
        job.set_pending_reason(PendingReason::Held);
        assert_eq!(job.state_reason_display(), "JobHeldUser");

        job.set_pending_reason_desc(PendingReason::Held, "launch failed requeued held");
        assert_eq!(job.state_reason_display(), "launch failed requeued held");
        assert_eq!(job.state_reason(), "launch failed requeued held");
        assert_eq!(
            job.pending_reason,
            PendingReason::Held,
            "the description explains the code, it does not replace it"
        );
    }

    #[test]
    fn state_reason_shows_launch_failure_detail_while_pending() {
        let mut job = make_job();
        job.state = JobState::Pending;
        job.set_pending_reason(PendingReason::JobLaunchFailure);
        job.launch_failure_detail = Some("PMIx prepare failed: n1: connect failed".into());
        assert_eq!(
            job.state_reason(),
            "JobLaunchFailure (PMIx prepare failed: n1: connect failed)"
        );
        assert_eq!(
            job.state_reason_display(),
            "JobLaunchFailure (PMIx prepare failed: n1: connect failed)"
        );
    }

    #[test]
    fn a_failed_ordinary_job_does_not_show_the_launch_failure_detail_as_its_reason() {
        let mut job = make_job();
        assert!(job.spec.k8s.is_none());
        job.launch_failure_detail = Some("PMIx prepare failed: n1: connect failed".into());
        job.state = JobState::Failed;
        assert_eq!(job.state_reason(), job.pending_reason.display());

        job.set_pending_reason(PendingReason::JobLaunchFailure);
        job.launch_failure_detail = Some("PMIx prepare failed: n1: connect failed".into());
        assert_eq!(
            job.state_reason(),
            "JobLaunchFailure (PMIx prepare failed: n1: connect failed)"
        );
    }

    #[test]
    fn state_reason_omits_stale_launch_failure_detail_after_requeue() {
        let mut job = make_job();
        job.state = JobState::Pending;
        job.set_pending_reason(PendingReason::JobLaunchFailure);
        job.launch_failure_detail = Some("PMIx prepare failed: n1: connect failed".into());
        job.set_pending_reason(PendingReason::Priority);
        assert_eq!(job.state_reason(), "Priority");
        assert!(job.launch_failure_detail.is_none());
    }

    #[test]
    fn job_dispatch_backoff_preserves_launch_failure_detail() {
        let mut job = make_job();
        job.set_pending_reason(PendingReason::JobLaunchFailure);
        job.launch_failure_detail = Some("PMIx prepare failed: n1: timeout".into());
        job.requeue_count += 1;
        job.set_pending_reason(PendingReason::JobLaunchFailure);
        assert_eq!(
            job.state_reason(),
            "JobLaunchFailure (PMIx prepare failed: n1: timeout)"
        );
    }

    #[test]
    fn a_new_reason_never_inherits_the_previous_description() {
        // The whole point of routing writes through the setters: a description
        // left behind by an earlier hold would masquerade as the current reason
        // everywhere the job is displayed.
        let mut job = make_job();
        job.set_pending_reason_desc(PendingReason::Held, "launch failed requeued held");

        job.set_pending_reason(PendingReason::JobHoldMaxRequeue);

        assert_eq!(job.pending_reason_desc, None);
        assert_eq!(job.state_reason_display(), "JobHoldMaxRequeue");
    }

    #[test]
    fn a_job_snapshot_without_a_description_still_deserializes() {
        // Pre-upgrade snapshots carry no pending_reason_desc; they must load
        // with the field absent rather than failing the whole replay.
        let mut job = make_job();
        job.set_pending_reason(PendingReason::Held);

        let mut value = serde_json::to_value(&job).expect("serialize job");
        assert!(
            value.get("pending_reason_desc").is_none(),
            "an absent description must not be written out"
        );
        value.as_object_mut().unwrap().remove("pending_reason_desc");

        let back: Job = serde_json::from_value(value).expect("deserialize job");
        assert_eq!(back.pending_reason_desc, None);
        assert_eq!(back.state_reason_display(), "JobHeldUser");
    }

    #[test]
    fn is_begin_held_tracks_the_hold_window_regardless_of_reason() {
        let now = Utc::now();
        let mut job = make_job();

        assert!(!job.is_begin_held(now), "no begin_time means not held");

        job.spec.begin_time = Some(now + chrono::Duration::seconds(30));
        assert!(job.is_begin_held(now));

        // The predicate is keyed on the hold window alone: a launch-failure
        // backoff must be recognised as held even though its reason is not
        // BeginTime, otherwise the reason gets overwritten while it waits.
        job.pending_reason = PendingReason::JobLaunchFailure;
        assert!(job.is_begin_held(now));

        job.spec.begin_time = Some(now - chrono::Duration::seconds(1));
        assert!(!job.is_begin_held(now), "a lapsed hold no longer defers");
    }

    #[test]
    fn test_path_resolution() {
        let mut job = make_job();
        job.job_id = 42;
        job.spec.name = "train".into();
        job.spec.user = "bob".into();
        job.spec.work_dir = "/work".into();

        // Relative patterns are anchored to work_dir (absolute), matching Slurm.
        assert_eq!(job.resolve_path("spur-%j.out"), "/work/spur-42.out");
        assert_eq!(
            job.resolve_path("output-%x-%u.log"),
            "/work/output-train-bob.log"
        );
        // Absolute patterns pass through unchanged.
        assert_eq!(job.resolve_path("/abs/out-%j.log"), "/abs/out-42.log");
    }

    #[test]
    fn all_is_complete_and_ordered() {
        use std::collections::HashSet;
        let mut seen = HashSet::new();
        assert_eq!(JobState::ALL.len(), JobState::COUNT);
        for state in &JobState::ALL {
            assert!(seen.insert(state), "duplicate variant in ALL: {state}");
        }
    }

    #[test]
    fn job_state_proto_discriminants_match_core() {
        use spur_proto::proto::JobState as P;

        const TABLE: &[(P, JobState)] = &[
            (P::JobPending, JobState::Pending),
            (P::JobRunning, JobState::Running),
            (P::JobCompleting, JobState::Completing),
            (P::JobCompleted, JobState::Completed),
            (P::JobFailed, JobState::Failed),
            (P::JobCancelled, JobState::Cancelled),
            (P::JobTimeout, JobState::Timeout),
            (P::JobNodeFail, JobState::NodeFail),
            (P::JobPreempted, JobState::Preempted),
            (P::JobSuspended, JobState::Suspended),
            (P::JobDeadline, JobState::Deadline),
            (P::JobOutOfMemory, JobState::OutOfMemory),
            (P::JobRequeued, JobState::Requeued),
        ];

        assert_eq!(TABLE.len(), JobState::COUNT);
        for &(proto, core) in TABLE {
            let wire = proto as i32;
            assert_eq!(P::try_from(wire).ok(), Some(proto));
            assert_eq!(JobState::from_proto_i32(wire), Some(core));
            assert_eq!(
                JobState::ALL.iter().position(|&s| s == core),
                Some(wire as usize),
                "ALL position for {core:?}"
            );
        }
    }

    #[test]
    fn job_state_proto_try_from_unknown_wire_values() {
        use spur_proto::proto::JobState as P;

        for bad in [-1, JobState::COUNT as i32, 99, i32::MAX] {
            assert_eq!(JobState::from_proto_i32(bad), None);
            assert!(P::try_from(bad).is_err());
        }
    }

    #[test]
    fn job_state_core_proto_roundtrip() {
        for &core in &JobState::ALL {
            assert_eq!(JobState::from_proto_i32(core.to_proto_i32()), Some(core));
            assert_eq!(JobState::from_proto(core.to_proto()), core);
        }
    }

    #[test]
    fn job_state_from_code_or_name_roundtrip() {
        for &state in &JobState::ALL {
            assert_eq!(JobState::from_code_or_name(state.code()), Some(state));
            assert_eq!(JobState::from_code_or_name(state.display()), Some(state));
        }
    }

    #[test]
    fn resolved_stdin_expands_pattern() {
        let spec = JobSpec {
            stdin_path: Some("input-%j.txt".into()),
            work_dir: "/work".into(),
            ..Default::default()
        };
        let job = Job::new(42, spec);
        // Relative stdin is anchored to work_dir, mirroring stdout/stderr.
        assert_eq!(job.resolved_stdin(), Some("/work/input-42.txt".into()));
    }

    #[test]
    fn resolved_stdin_none_when_unset() {
        let job = Job::new(1, JobSpec::default());
        assert_eq!(job.resolved_stdin(), None);
    }

    #[test]
    fn sort_rank_follows_slurm_state_order_not_enum_order() {
        // SUSPENDED ranks right after RUNNING and before COMPLETING, unlike the
        // enum's declaration order (Completing before Suspended).
        assert!(JobState::Running.sort_rank() < JobState::Suspended.sort_rank());
        assert!(JobState::Suspended.sort_rank() < JobState::Completing.sort_rank());
        assert_eq!(JobState::Pending.sort_rank(), 0);
        // Ranks are unique across all states.
        let mut ranks: Vec<u8> = JobState::ALL.iter().map(|s| s.sort_rank()).collect();
        ranks.sort_unstable();
        ranks.dedup();
        assert_eq!(ranks.len(), JobState::ALL.len());
    }

    #[test]
    fn eligible_time_is_submit_time_without_a_begin_constraint() {
        let job = Job::new(1, JobSpec::default());
        assert_eq!(job.eligible_time(), job.submit_time);
        assert_eq!(job.accrue_time(), job.submit_time);
    }

    #[test]
    fn eligible_time_follows_a_future_begin_time() {
        let begin = Utc::now() + chrono::Duration::hours(2);
        let job = Job::new(
            1,
            JobSpec {
                begin_time: Some(begin),
                ..Default::default()
            },
        );
        assert_eq!(job.eligible_time(), begin);
    }

    #[test]
    fn eligible_time_ignores_a_begin_time_already_past() {
        let begin = Utc::now() - chrono::Duration::hours(2);
        let job = Job::new(
            1,
            JobSpec {
                begin_time: Some(begin),
                ..Default::default()
            },
        );
        assert_eq!(job.eligible_time(), job.submit_time);
    }

    fn overshoot(
        node: &str,
        resource: &str,
        used: u64,
        requested: u64,
        limit: u64,
    ) -> PartitionTresOvershoot {
        PartitionTresOvershoot {
            node: node.into(),
            resource: resource.into(),
            used,
            requested,
            limit,
        }
    }

    #[test]
    fn partition_tres_limit_displays_its_own_code() {
        assert_eq!(
            PendingReason::PartitionTresLimit.display(),
            "PartitionTresLimit"
        );
    }

    #[test]
    fn descriptive_pending_reason_cpu_overshoot() {
        let desc =
            partition_tres_limit_desc("cpu", &[overshoot("n03", "cpu", 48, 24, 64)]).unwrap();
        assert_eq!(
            desc,
            "Partition cpu limit reached on n03: cpu 48 in use + 24 requested = 72 > max 64"
        );

        let mut job = make_job();
        job.set_pending_reason_desc(PendingReason::PartitionTresLimit, desc.clone());
        assert_eq!(job.state_reason(), desc);
        assert_eq!(job.state_reason_display(), desc);
    }

    #[test]
    fn descriptive_pending_reason_typed_gpu_overshoot() {
        let desc = partition_tres_limit_desc("gpu", &[overshoot("n07", "gres/gpu:a100", 2, 1, 2)]);
        assert_eq!(
            desc.as_deref(),
            Some(
                "Partition gpu limit reached on n07: gres/gpu:a100 2 in use + 1 requested = 3 > max 2"
            )
        );
    }

    #[test]
    fn descriptive_pending_reason_memory_overshoot_closest_node() {
        let gib = 1024;
        let mut blocked = vec![overshoot("n03", "mem", 120 * gib, 16 * gib, 128 * gib)];
        for (i, used) in (121..128).enumerate() {
            blocked.push(overshoot(
                &format!("n1{i}"),
                "mem",
                used * gib,
                16 * gib,
                128 * gib,
            ));
        }
        assert_eq!(
            partition_tres_limit_desc("cpu", &blocked).as_deref(),
            Some(
                "Partition cpu memory limit reached on n03: mem 120G in use + 16G requested = 136G > max 128G (7 other nodes also over limit)"
            )
        );

        assert_eq!(
            partition_tres_limit_desc("cpu", &blocked[..1]).as_deref(),
            Some(
                "Partition cpu memory limit reached on n03: mem 120G in use + 16G requested = 136G > max 128G"
            )
        );
        assert!(partition_tres_limit_desc("cpu", &blocked[..2])
            .unwrap()
            .ends_with("(1 other node also over limit)"));
    }

    #[test]
    fn descriptive_pending_reason_resource_ordering_multiple_keys() {
        let gpu = overshoot("n05", "gres/gpu:a100", 4, 4, 1);
        let mem = overshoot("n05", "mem", 100, 30, 128);
        let cpu = overshoot("n05", "cpu", 60, 5, 64);

        let all = partition_tres_limit_desc("p", &[gpu.clone(), mem.clone(), cpu]).unwrap();
        assert!(all.contains(": cpu 60 in use"), "{all}");

        let no_cpu = partition_tres_limit_desc("p", &[gpu.clone(), mem]).unwrap();
        assert!(no_cpu.contains(": mem 100M in use"), "{no_cpu}");

        let gpu_only = partition_tres_limit_desc("p", &[gpu]).unwrap();
        assert!(gpu_only.contains(": gres/gpu:a100 4 in use"), "{gpu_only}");
    }

    #[test]
    fn descriptive_pending_reason_ranks_nodes_by_relative_overshoot() {
        // n01 is over by 1 CPU of 64; n02 by 2 MiB of 128 GiB. Comparing the
        // raw numbers would pick n01, but n02 is far closer to fitting.
        let blocked = [
            overshoot("n01", "cpu", 64, 1, 64),
            overshoot("n02", "mem", 131072, 2, 131072),
        ];
        let desc = partition_tres_limit_desc("p", &blocked).unwrap();
        assert!(desc.contains("reached on n02"), "{desc}");
        assert!(desc.ends_with("(1 other node also over limit)"), "{desc}");
    }

    #[test]
    fn descriptive_pending_reason_ties_break_on_node_name() {
        let blocked = [
            overshoot("n09", "cpu", 8, 1, 8),
            overshoot("n02", "cpu", 8, 1, 8),
        ];
        let desc = partition_tres_limit_desc("p", &blocked).unwrap();
        assert!(desc.contains("reached on n02"), "{desc}");
    }

    #[test]
    fn descriptive_pending_reason_uses_one_memory_unit_per_line() {
        let desc =
            partition_tres_limit_desc("p", &[overshoot("n1", "mem", 120 * 1024, 1500, 120 * 1024)])
                .unwrap();
        assert!(
            desc.ends_with("mem 122880M in use + 1500M requested = 124380M > max 122880M"),
            "{desc}"
        );
    }

    #[test]
    fn descriptive_pending_reason_zero_limit_reports_the_request() {
        let desc = partition_tres_limit_desc("cpu", &[overshoot("n1", "gres/gpu", 0, 2, 0)]);
        assert_eq!(
            desc.as_deref(),
            Some("Partition cpu limit reached on n1: gres/gpu 0 in use + 2 requested = 2 > max 0")
        );
    }

    #[test]
    fn descriptive_pending_reason_ignores_entries_within_the_limit() {
        assert_eq!(partition_tres_limit_desc("p", &[]), None);
        let fits = overshoot("n1", "cpu", 32, 32, 64);
        assert_eq!(
            partition_tres_limit_desc("p", std::slice::from_ref(&fits)),
            None
        );

        let over = overshoot("n2", "cpu", 60, 8, 64);
        let desc = partition_tres_limit_desc("p", &[fits, over]).unwrap();
        assert!(desc.contains("reached on n2"), "{desc}");
        assert!(!desc.contains("other"), "{desc}");
    }

    #[test]
    fn descriptive_pending_reason_saturates_instead_of_overflowing() {
        let desc =
            partition_tres_limit_desc("p", &[overshoot("n1", "cpu", u64::MAX, 1, 64)]).unwrap();
        assert!(desc.contains(&format!("= {} > max 64", u64::MAX)), "{desc}");
    }

    #[test]
    fn effective_partition_defaults_to_none_and_survives_snapshot_round_trip() {
        let mut job = make_job();
        assert_eq!(job.effective_partition, None);

        job.effective_partition = Some("cpu".into());
        let value = serde_json::to_value(&job).expect("serialize job");
        let back: Job = serde_json::from_value(value).expect("deserialize job");
        assert_eq!(back.effective_partition.as_deref(), Some("cpu"));
    }

    #[test]
    fn leaving_a_partition_restores_the_submitted_request() {
        use crate::partition_limits::MemoryAdjustment;
        let mut job = make_job();
        let submitted = MemoryAdjustment::of(&job.spec);
        let adjusted = MemoryAdjustment {
            cpus_per_task: 6,
            memory_per_node_mb: None,
            memory_per_cpu_mb: Some(1707),
            memory_per_gpu_mb: None,
            cpus_per_gpu: None,
        };

        job.start_in_partition(Some("a".into()), Some(adjusted));
        assert_eq!(MemoryAdjustment::of(&job.spec), adjusted);
        job.leave_partition();
        assert_eq!(job.effective_partition, None);
        assert_eq!(MemoryAdjustment::of(&job.spec), submitted);
        assert_eq!(job.original_request, None);

        job.start_in_partition(Some("b".into()), None);
        assert_eq!(job.effective_partition.as_deref(), Some("b"));
        assert_eq!(MemoryAdjustment::of(&job.spec), submitted);
    }

    #[test]
    fn a_job_snapshot_without_an_effective_partition_still_deserializes() {
        let mut value = serde_json::to_value(make_job()).expect("serialize job");
        value
            .as_object_mut()
            .expect("job serializes as an object")
            .remove("effective_partition");
        let back: Job = serde_json::from_value(value).expect("deserialize job");
        assert_eq!(back.effective_partition, None);
    }

    #[test]
    fn partition_tres_limit_round_trips_through_serde() {
        let mut job = make_job();
        job.set_pending_reason(PendingReason::PartitionTresLimit);
        let json = serde_json::to_string(&job).expect("serialize job");
        let back: Job = serde_json::from_str(&json).expect("deserialize job");
        assert_eq!(back.pending_reason, PendingReason::PartitionTresLimit);
    }

    // The variant name is the persisted and API-visible code; renaming it
    // breaks WAL replay and every client matching on the reason.
    #[test]
    fn partition_tres_limit_has_a_stable_wire_name() {
        assert_eq!(
            serde_json::to_value(PendingReason::PartitionTresLimit).unwrap(),
            serde_json::json!("PartitionTresLimit")
        );
        let back: PendingReason =
            serde_json::from_value(serde_json::json!("PartitionTresLimit")).unwrap();
        assert_eq!(back, PendingReason::PartitionTresLimit);
    }

    #[test]
    fn a_job_snapshot_from_before_partition_limits_deserializes_with_defaults() {
        let mut value = serde_json::to_value(make_job()).expect("serialize job");
        let fields = value.as_object_mut().expect("job serializes as an object");
        for field in ["effective_partition", "original_request"] {
            assert!(fields.remove(field).is_some(), "{field} must serialize");
        }
        let back: Job = serde_json::from_value(value).expect("deserialize job");
        assert_eq!(back.effective_partition, None);
        assert_eq!(back.original_request, None);
    }
}
