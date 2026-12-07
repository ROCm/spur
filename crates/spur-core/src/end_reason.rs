// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Why a job's run ended, as recorded in accounting.

use serde::{Deserialize, Serialize};

use crate::job::{Job, JobId, JobState, PendingReason};

/// Who cancelled a run, carried on the WAL entry that records the cancel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CancelProvenance {
    /// `"User"`, `"Admin"` or `"System"`. A string so a later origin cannot make
    /// an older replica fail to read the entry.
    pub origin: String,
    pub user: String,
    #[serde(default)]
    pub uid: Option<u32>,
}

impl CancelProvenance {
    pub fn system() -> Self {
        Self {
            origin: "System".into(),
            user: String::new(),
            uid: None,
        }
    }
}

/// A person who acted on a job: the authoritative user and, when the kernel
/// vouched for it, their uid.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Actor {
    pub user: String,
    #[serde(default)]
    pub uid: Option<u32>,
}

/// Why the job last went back to the queue, shown while it is live.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastRequeue {
    /// `"Failure"`, `"Preempt"` or `"Admin"`, as a string for the same reason
    /// as `CancelProvenance::origin`.
    pub kind: String,
    #[serde(default)]
    pub by: Option<Actor>,
}

/// The node failure that ended a run, copied from the node record when the
/// run was evicted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeFailure {
    pub node: String,
    pub reason: String,
    #[serde(default)]
    pub reason_uid: Option<u32>,
    /// The node was removed from the cluster rather than marked down.
    #[serde(default)]
    pub removed: bool,
}

impl NodeFailure {
    fn detail(&self) -> String {
        let mut detail = format!("node {}", self.node);
        if !self.reason.is_empty() {
            detail.push_str(": ");
            detail.push_str(&self.reason);
        }
        if let Some(uid) = self.reason_uid {
            detail.push_str(&format!(" (set by uid {uid})"));
        }
        detail
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EndReason {
    #[default]
    None,
    NonZeroExitCode,
    RaisedSignal,
    TimeLimit,
    DeadLine,
    OutOfMemory,
    Preempted,
    Cancelled,
    Requeued,
    NodeDown,
    JobLaunchFailure,
    CompletingTimeout,
    UserCancel,
    AdminCancel,
    SystemCancel,
    NodeRemoved,
}

impl EndReason {
    /// Stored in accounting and grouped on by reports, so a rename breaks them.
    /// Spellings match `PendingReason::display` where both name the same cause.
    pub fn as_str(self) -> &'static str {
        match self {
            EndReason::None => "None",
            EndReason::NonZeroExitCode => "NonZeroExitCode",
            EndReason::RaisedSignal => "RaisedSignal",
            EndReason::TimeLimit => "TimeLimit",
            EndReason::DeadLine => "DeadLine",
            EndReason::OutOfMemory => "OutOfMemory",
            EndReason::Preempted => "Preempted",
            EndReason::Cancelled => "Cancelled",
            EndReason::Requeued => "Requeued",
            EndReason::NodeDown => "NodeDown",
            EndReason::JobLaunchFailure => "JobLaunchFailure",
            EndReason::CompletingTimeout => "CompletingTimeout",
            EndReason::UserCancel => "UserCancel",
            EndReason::AdminCancel => "AdminCancel",
            EndReason::SystemCancel => "SystemCancel",
            EndReason::NodeRemoved => "NodeRemoved",
        }
    }

    fn is_cancel(self) -> bool {
        matches!(
            self,
            EndReason::UserCancel | EndReason::AdminCancel | EndReason::SystemCancel
        )
    }
}

impl Job {
    /// Why this run ended. `final_state` is the state accounting records,
    /// i.e. after `end_of_run_state`.
    pub fn end_reason(&self, final_state: JobState) -> (EndReason, Option<String>) {
        match final_state {
            JobState::Completed => (EndReason::None, None),
            JobState::Failed => self.failure_reason(),
            JobState::Timeout => (EndReason::TimeLimit, None),
            JobState::Deadline => (EndReason::DeadLine, None),
            JobState::OutOfMemory => (EndReason::OutOfMemory, None),
            JobState::Preempted => (
                EndReason::Preempted,
                Some(preemption_summary(
                    self.preempted_by,
                    self.preempt_qos.as_deref(),
                )),
            ),
            JobState::Cancelled => (self.cancel_reason(), None),
            JobState::Requeued => (EndReason::Requeued, None),
            JobState::NodeFail if self.pending_reason == PendingReason::JobLaunchFailure => (
                EndReason::JobLaunchFailure,
                self.launch_failure_detail.clone(),
            ),
            JobState::NodeFail => match &self.node_failure {
                Some(failure) if failure.removed => {
                    (EndReason::NodeRemoved, Some(failure.detail()))
                }
                Some(failure) => (EndReason::NodeDown, Some(failure.detail())),
                None => (EndReason::NodeDown, None),
            },
            JobState::Pending | JobState::Running | JobState::Completing | JobState::Suspended => {
                (EndReason::None, None)
            }
        }
    }

    /// The canceller, only when the run ended as one of the cancel codes; a
    /// cancel that lost to a time limit or an OOM names nobody.
    pub fn ended_by(&self, reason: EndReason) -> Option<&CancelProvenance> {
        self.cancelled_by.as_ref().filter(|_| reason.is_cancel())
    }

    fn cancel_reason(&self) -> EndReason {
        match self.cancelled_by.as_ref().map(|c| c.origin.as_str()) {
            Some("User") => EndReason::UserCancel,
            Some("Admin") => EndReason::AdminCancel,
            Some("System") => EndReason::SystemCancel,
            _ => EndReason::Cancelled,
        }
    }

    fn failure_reason(&self) -> (EndReason, Option<String>) {
        // Only the supervisor knows the script never started: an exit code
        // cannot, since the same 127 is a missing command inside the script.
        if self.pending_reason == PendingReason::JobLaunchFailure {
            return (
                EndReason::JobLaunchFailure,
                self.launch_failure_detail.clone(),
            );
        }
        if !self.unreported_nodes.is_empty() {
            let nodes = self.unreported_nodes.join(",");
            return (
                EndReason::CompletingTimeout,
                Some(format!("no completion reported by {nodes}")),
            );
        }
        if self.exit_signal != 0 {
            let signal = self.exit_signal;
            return (
                EndReason::RaisedSignal,
                Some(format!("signal {signal} ({})", signal_name(signal))),
            );
        }
        // Shell convention only: spurd also exits 127 when it cannot exec the
        // shell, and a script may exit 127 itself, so this is a hint, not a code.
        let hint = match self.exit_code {
            Some(126) => Some("exit 126: command not executable (shell convention)"),
            Some(127) => Some("exit 127: command not found (shell convention)"),
            _ => None,
        };
        (EndReason::NonZeroExitCode, hint.map(str::to_owned))
    }
}

/// Longest launch-failure detail kept. It goes into the Raft log and the
/// accounting row, and a node controls its length.
pub const MAX_LAUNCH_FAILURE_DETAIL_BYTES: usize = 1024;

/// A node's launch-failure detail as recorded: trimmed, cut on a character
/// boundary at [`MAX_LAUNCH_FAILURE_DETAIL_BYTES`], `None` when empty.
pub fn recorded_launch_failure_detail(detail: &str) -> Option<String> {
    let detail = detail.trim();
    let detail = &detail[..detail.floor_char_boundary(MAX_LAUNCH_FAILURE_DETAIL_BYTES)];
    (!detail.is_empty()).then(|| detail.to_string())
}

/// Human-readable name for a terminating signal, spelled as Slurm prints it in
/// `RaisedSignal:N(name)`.
pub fn signal_name(sig: i32) -> String {
    let name = match sig {
        1 => "Hangup",
        2 => "Interrupt",
        6 => "Aborted",
        9 => "Killed",
        11 => "Segmentation_fault",
        13 => "Broken_pipe",
        15 => "Terminated",
        _ => return format!("Signal {}", sig),
    };
    name.to_string()
}

/// Who preempted a job, as shown in its pending reason and its accounting detail.
pub fn preemption_summary(preempted_by: Option<JobId>, preempt_qos: Option<&str>) -> String {
    match (preempted_by, preempt_qos) {
        (Some(by), Some(qos)) => format!("preempted by job {by} (QOS: {qos})"),
        (Some(by), None) => format!("preempted by job {by}"),
        (None, _) => "preempted".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::job::JobSpec;

    fn job() -> Job {
        Job::new(1, JobSpec::default())
    }

    fn failed(exit_code: i32, exit_signal: i32) -> Job {
        let mut job = job();
        job.exit_code = Some(exit_code);
        job.exit_signal = exit_signal;
        job
    }

    #[test]
    fn every_reason_keeps_its_stored_spelling() {
        let pinned = [
            (EndReason::None, "None"),
            (EndReason::NonZeroExitCode, "NonZeroExitCode"),
            (EndReason::RaisedSignal, "RaisedSignal"),
            (EndReason::TimeLimit, "TimeLimit"),
            (EndReason::DeadLine, "DeadLine"),
            (EndReason::OutOfMemory, "OutOfMemory"),
            (EndReason::Preempted, "Preempted"),
            (EndReason::Cancelled, "Cancelled"),
            (EndReason::Requeued, "Requeued"),
            (EndReason::NodeDown, "NodeDown"),
            (EndReason::JobLaunchFailure, "JobLaunchFailure"),
            (EndReason::CompletingTimeout, "CompletingTimeout"),
            (EndReason::UserCancel, "UserCancel"),
            (EndReason::AdminCancel, "AdminCancel"),
            (EndReason::SystemCancel, "SystemCancel"),
            (EndReason::NodeRemoved, "NodeRemoved"),
        ];
        for (reason, spelling) in pinned {
            assert_eq!(reason.as_str(), spelling);
        }
    }

    #[test]
    fn shared_causes_are_spelled_like_the_pending_reason() {
        assert_eq!(
            EndReason::TimeLimit.as_str(),
            PendingReason::TimeLimit.display()
        );
        assert_eq!(
            EndReason::DeadLine.as_str(),
            PendingReason::DeadLine.display()
        );
        assert_eq!(
            EndReason::OutOfMemory.as_str(),
            PendingReason::OutOfMemory.display()
        );
        assert_eq!(
            EndReason::JobLaunchFailure.as_str(),
            PendingReason::JobLaunchFailure.display()
        );
    }

    #[test]
    fn a_clean_run_has_no_reason() {
        assert_eq!(
            job().end_reason(JobState::Completed),
            (EndReason::None, None)
        );
    }

    #[test]
    fn a_non_zero_exit_is_non_zero_exit_code_without_detail() {
        assert_eq!(
            failed(1, 0).end_reason(JobState::Failed),
            (EndReason::NonZeroExitCode, None)
        );
    }

    #[test]
    fn exit_126_and_127_carry_a_shell_hint_but_keep_the_code() {
        let (code, detail) = failed(127, 0).end_reason(JobState::Failed);
        assert_eq!(code, EndReason::NonZeroExitCode);
        assert!(detail.unwrap().contains("command not found"));
        let (code, detail) = failed(126, 0).end_reason(JobState::Failed);
        assert_eq!(code, EndReason::NonZeroExitCode);
        assert!(detail.unwrap().contains("not executable"));
    }

    #[test]
    fn a_signalled_failure_is_raised_signal_with_the_signal_named() {
        assert_eq!(
            failed(0, 11).end_reason(JobState::Failed),
            (
                EndReason::RaisedSignal,
                Some("signal 11 (Segmentation_fault)".into())
            )
        );
    }

    #[test]
    fn signal_name_lookup() {
        assert_eq!(signal_name(9), "Killed");
        assert_eq!(signal_name(15), "Terminated");
        // Multi-word names use underscores to match Slurm (e.g. 25.11.6).
        assert_eq!(signal_name(11), "Segmentation_fault");
        assert_eq!(signal_name(13), "Broken_pipe");
        assert_eq!(signal_name(99), "Signal 99");
    }

    #[test]
    fn a_preemption_names_the_preemptor_and_its_qos() {
        let mut job = job();
        job.preempted_by = Some(42);
        job.preempt_qos = Some("high".into());
        assert_eq!(
            job.end_reason(JobState::Preempted),
            (
                EndReason::Preempted,
                Some("preempted by job 42 (QOS: high)".into())
            )
        );
        assert_eq!(preemption_summary(Some(42), None), "preempted by job 42");
        assert_eq!(preemption_summary(None, None), "preempted");
    }

    #[test]
    fn a_force_finish_names_the_nodes_that_never_reported() {
        let mut job = failed(1, 0);
        job.unreported_nodes = vec!["node2".into(), "node3".into()];
        let (code, detail) = job.end_reason(JobState::Failed);
        assert_eq!(code, EndReason::CompletingTimeout);
        assert_eq!(
            detail.as_deref(),
            Some("no completion reported by node2,node3")
        );
    }

    #[test]
    fn the_accounting_state_decides_before_the_exit_detail() {
        let killed = failed(0, 9);
        assert_eq!(killed.end_reason(JobState::Timeout).0, EndReason::TimeLimit);
        assert_eq!(
            killed.end_reason(JobState::OutOfMemory).0,
            EndReason::OutOfMemory
        );
        assert_eq!(
            killed.end_reason(JobState::Preempted).0,
            EndReason::Preempted
        );
        assert_eq!(
            killed.end_reason(JobState::Cancelled).0,
            EndReason::Cancelled
        );
    }

    fn cancelled_by(origin: &str) -> Job {
        let mut job = job();
        job.cancelled_by = Some(CancelProvenance {
            origin: origin.into(),
            user: "alice".into(),
            uid: Some(1001),
        });
        job
    }

    #[test]
    fn a_cancel_is_labelled_by_who_issued_it() {
        for (origin, code) in [
            ("User", EndReason::UserCancel),
            ("Admin", EndReason::AdminCancel),
            ("System", EndReason::SystemCancel),
        ] {
            assert_eq!(cancelled_by(origin).end_reason(JobState::Cancelled).0, code);
        }
    }

    #[test]
    fn a_cancel_with_no_or_unknown_origin_stays_cancelled() {
        assert_eq!(
            job().end_reason(JobState::Cancelled).0,
            EndReason::Cancelled
        );
        assert_eq!(
            cancelled_by("Robot").end_reason(JobState::Cancelled).0,
            EndReason::Cancelled
        );
    }

    #[test]
    fn only_a_cancel_code_names_the_canceller() {
        let job = cancelled_by("User");
        assert_eq!(
            job.ended_by(EndReason::UserCancel).map(|c| c.user.as_str()),
            Some("alice")
        );
        assert!(job.ended_by(EndReason::TimeLimit).is_none());
        assert!(job.ended_by(EndReason::Cancelled).is_none());
    }

    #[test]
    fn deadline_and_requeue_have_their_own_codes() {
        assert_eq!(job().end_reason(JobState::Deadline).0, EndReason::DeadLine);
        assert_eq!(job().end_reason(JobState::Requeued).0, EndReason::Requeued);
    }

    #[test]
    fn a_launch_eviction_carries_the_launch_detail() {
        let mut job = job();
        job.set_pending_reason(PendingReason::JobLaunchFailure);
        job.launch_failure_detail = Some("pmix bootstrap timed out".into());
        assert_eq!(
            job.end_reason(JobState::NodeFail),
            (
                EndReason::JobLaunchFailure,
                Some("pmix bootstrap timed out".into())
            )
        );
    }

    #[test]
    fn any_other_node_fail_is_node_down() {
        let mut job = job();
        job.set_pending_reason(PendingReason::NodeDown);
        assert_eq!(
            job.end_reason(JobState::NodeFail),
            (EndReason::NodeDown, None)
        );
    }

    fn node_failed(reason: &str, reason_uid: Option<u32>, removed: bool) -> Job {
        let mut job = job();
        job.set_pending_reason(PendingReason::NodeDown);
        job.node_failure = Some(NodeFailure {
            node: "node7".into(),
            reason: reason.into(),
            reason_uid,
            removed,
        });
        job
    }

    #[test]
    fn a_node_down_names_the_node_and_why_it_went_down() {
        assert_eq!(
            node_failed("Not responding", None, false).end_reason(JobState::NodeFail),
            (
                EndReason::NodeDown,
                Some("node node7: Not responding".into())
            )
        );
        assert_eq!(
            node_failed("maintenance", Some(0), false)
                .end_reason(JobState::NodeFail)
                .1
                .as_deref(),
            Some("node node7: maintenance (set by uid 0)")
        );
        assert_eq!(
            node_failed("", None, false)
                .end_reason(JobState::NodeFail)
                .1
                .as_deref(),
            Some("node node7")
        );
    }

    #[test]
    fn a_removed_node_is_node_removed() {
        assert_eq!(
            node_failed("decommissioned", None, true)
                .end_reason(JobState::NodeFail)
                .0,
            EndReason::NodeRemoved
        );
    }

    #[test]
    fn a_stale_scheduling_reason_does_not_leak_into_a_failure() {
        let mut job = failed(2, 0);
        job.set_pending_reason(PendingReason::Priority);
        assert_eq!(
            job.end_reason(JobState::Failed).0,
            EndReason::NonZeroExitCode
        );
    }

    #[test]
    fn a_launch_failure_before_the_script_is_not_a_script_exit() {
        let mut job = failed(0, 9);
        job.pending_reason = PendingReason::JobLaunchFailure;
        job.launch_failure_detail = Some("open stdout: permission denied".into());
        assert_eq!(
            job.end_reason(JobState::Failed),
            (
                EndReason::JobLaunchFailure,
                Some("open stdout: permission denied".into())
            )
        );
    }

    #[test]
    fn a_launch_failure_detail_is_kept_up_to_the_cap() {
        let at_cap = "x".repeat(MAX_LAUNCH_FAILURE_DETAIL_BYTES);
        assert_eq!(
            recorded_launch_failure_detail(&at_cap).as_deref(),
            Some(at_cap.as_str())
        );
        let over = format!("{at_cap}tail");
        assert_eq!(
            recorded_launch_failure_detail(&over).as_deref(),
            Some(at_cap.as_str())
        );
        assert_eq!(
            recorded_launch_failure_detail("  open stdout: denied\n").as_deref(),
            Some("open stdout: denied")
        );
        assert_eq!(recorded_launch_failure_detail(" \n"), None);
    }

    #[test]
    fn a_launch_failure_detail_is_cut_on_a_character_boundary() {
        let straddling = format!("{}é", "x".repeat(MAX_LAUNCH_FAILURE_DETAIL_BYTES - 1));
        let recorded = recorded_launch_failure_detail(&straddling).expect("non-empty detail");
        assert_eq!(recorded, "x".repeat(MAX_LAUNCH_FAILURE_DETAIL_BYTES - 1));
    }

    #[test]
    fn a_script_exit_stays_a_script_exit() {
        assert_eq!(
            failed(1, 0).end_reason(JobState::Failed).0,
            EndReason::NonZeroExitCode
        );
        assert_eq!(
            failed(0, 9).end_reason(JobState::Failed).0,
            EndReason::RaisedSignal
        );
    }

    #[test]
    fn a_job_that_has_not_ended_has_no_reason() {
        for state in [
            JobState::Pending,
            JobState::Running,
            JobState::Completing,
            JobState::Suspended,
        ] {
            assert_eq!(job().end_reason(state), (EndReason::None, None));
        }
    }
}
