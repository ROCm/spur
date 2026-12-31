// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! How sbatch --wait, salloc and srun wait for a job, and what its end means to them.

use std::fmt;
use std::future::Future;
use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use spur_proto::proto::slurm_controller_client::SlurmControllerClient;
use spur_proto::proto::{
    CancelJobRequest, CompleteJobRequest, CompleteJobStepRequest, GetJobRequest, JobInfo, JobState,
};
use tonic::{Code, Status};

use crate::interrupt::eprintln;
use crate::job_opts::StartLimit;

pub(crate) type Controller = SlurmControllerClient<spur_client::auth::AuthChannel>;

const POLL_INTERVAL: Duration = Duration::from_secs(1);

/// Bounds one request, so that a controller which hangs does not stop a wait, or keep another one
/// from being asked within [`GIVE_UP_TIMEOUT`].
const REQUEST_TIMEOUT: Duration = Duration::from_secs(3);

// Real sockets defeat `start_paused`, so the tests poll faster instead.
#[cfg(test)]
thread_local! {
    pub(crate) static TEST_POLL_INTERVAL: std::cell::Cell<Duration> =
        const { std::cell::Cell::new(POLL_INTERVAL) };
}

fn poll_interval() -> Duration {
    #[cfg(test)]
    return TEST_POLL_INTERVAL.get();
    #[cfg(not(test))]
    POLL_INTERVAL
}

/// How a job or a step ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Ended {
    pub(crate) state: JobState,
    pub(crate) exit_code: i32,
}

impl Ended {
    /// The end of a command that ran and exited with `exit_code`.
    pub(crate) fn exited(exit_code: i32) -> Self {
        let state = match exit_code {
            0 => JobState::JobCompleted,
            _ => JobState::JobFailed,
        };
        Self { state, exit_code }
    }

    /// `None` while the job may still run.
    fn of(state: JobState, job: &JobInfo) -> Option<Self> {
        let ended = spur_core::job::JobState::from_proto(state).is_terminal();
        ended.then_some(Self {
            state,
            exit_code: job.exit_code,
        })
    }

    /// The exit status of the command that waited for it.
    pub(crate) fn exit_status(self) -> i32 {
        match self.state {
            JobState::JobCompleted => self.exit_code,
            JobState::JobFailed => self.exit_code.max(1),
            _ => 1,
        }
    }
}

/// Follows the name of the job: "job 42 timed out".
impl fmt::Display for Ended {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.state {
            JobState::JobCompleted => write!(f, "completed"),
            JobState::JobFailed => write!(f, "failed with exit code {}", self.exit_code),
            JobState::JobCancelled => write!(f, "cancelled"),
            JobState::JobTimeout => write!(f, "timed out"),
            JobState::JobNodeFail => write!(f, "failed (node failure)"),
            JobState::JobDeadline => write!(f, "hit its --deadline"),
            JobState::JobOutOfMemory => write!(f, "ran out of memory"),
            state => write!(f, "ended with state {state:?}"),
        }
    }
}

/// Waits until the job has its nodes, and says why it does not have them yet. A job that still
/// waits for resources when `limit` is over is cancelled.
pub(crate) async fn wait_for_start(
    client: &mut Controller,
    controllers: &str,
    job_id: u32,
    submit_user: &str,
    tool: &str,
    limit: &StartLimit,
) -> Result<JobInfo> {
    let mut watch = Watch::new(client, controllers, job_id, tool);
    let mut reason = String::new();
    loop {
        let (state, job) = match watch.next().await {
            Ok(news) => news,
            Err(status) => {
                if status.code() != Code::NotFound {
                    withdraw(watch.client, controllers, job_id, submit_user, tool).await;
                }
                return Err(cannot_follow(job_id, &status));
            }
        };
        if let Some(ended) = Ended::of(state, &job) {
            bail!("job {job_id} {ended} before it started");
        }
        // It is Running, but without nodes, while the controller still dispatches it.
        if state == JobState::JobRunning && !job.nodelist.is_empty() {
            return Ok(job);
        }
        if state != JobState::JobPending {
            continue;
        }
        let news = !matches!(job.state_reason.as_str(), "" | "None") && job.state_reason != reason;
        if news {
            reason = job.state_reason;
            eprintln!("{tool}: job {job_id} pending ({reason})");
        }
        // A job keeps waiting for its nodes to be prepared once it has them. And only an answer
        // counts: while no controller gives one, the job could not be cancelled.
        if limit.is_over() && job.nodelist.is_empty() {
            withdraw(watch.client, controllers, job_id, submit_user, tool).await;
            bail!("job {job_id} {limit}");
        }
    }
}

pub(crate) async fn wait_for_end(
    client: &mut Controller,
    controllers: &str,
    job_id: u32,
    tool: &str,
) -> Result<Ended> {
    let mut watch = Watch::new(client, controllers, job_id, tool);
    loop {
        let news = watch.next().await;
        let (state, job) = news.map_err(|status| cannot_follow(job_id, &status))?;
        if let Some(ended) = Ended::of(state, &job) {
            return Ok(ended);
        }
    }
}

/// Cancels a job that would otherwise start with nobody waiting for it.
async fn withdraw(
    client: &mut Controller,
    controllers: &str,
    job_id: u32,
    submit_user: &str,
    tool: &str,
) {
    eprintln!("{tool}: cancelling job {job_id}...");
    cancel(client, controllers, job_id, submit_user, tool).await;
}

fn cannot_follow(job_id: u32, status: &Status) -> anyhow::Error {
    anyhow!("cannot follow job {job_id}: {}", status.message())
}

/// Looks at a job once a second.
struct Watch<'a> {
    client: &'a mut Controller,
    controllers: &'a str,
    job_id: u32,
    tool: &'a str,
    ticks: tokio::time::Interval,
    /// What the last look brought.
    bad_news: bool,
    /// Said once for each time the controller goes away.
    said_lost: bool,
    said_unknown_state: bool,
}

impl<'a> Watch<'a> {
    fn new(client: &'a mut Controller, controllers: &'a str, job_id: u32, tool: &'a str) -> Self {
        let mut ticks = tokio::time::interval(poll_interval());
        // Or the looks that a slow answer held up would follow it at once, and see the same twice.
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        Self {
            client,
            controllers,
            job_id,
            tool,
            ticks,
            bad_news: false,
            said_lost: false,
            said_unknown_state: false,
        }
    }

    /// Bad news has to show twice. A requeue takes the job through FAILED on its way back to
    /// PENDING, and a controller that was just elected may not know the job yet.
    async fn next(&mut self) -> Result<(JobState, JobInfo), Status> {
        loop {
            self.ticks.tick().await;
            let Some(news) = self.look().await.transpose() else {
                continue;
            };
            let bad = match &news {
                Ok((JobState::JobCompleted, _)) => false,
                Ok((state, job)) => Ended::of(*state, job).is_some(),
                Err(_) => true,
            };
            let confirmed = std::mem::replace(&mut self.bad_news, bad);
            if confirmed || !bad {
                return news;
            }
        }
    }

    /// `None` while no controller answers, or if this version cannot read the answer.
    async fn look(&mut self) -> Result<Option<(JobState, JobInfo)>, Status> {
        let job_id = self.job_id;
        let look =
            |mut client: Controller| async move { client.get_job(GetJobRequest { job_id }).await };
        let status = match ask(self.client, self.controllers, look).await {
            Ok(job) => {
                self.said_lost = false;
                return Ok(self.read(job.into_inner()));
            }
            Err(status) => status,
        };
        if is_final(&status) {
            return Err(status);
        }
        self.warn_of_lost_controller(&status);
        Ok(None)
    }

    fn read(&mut self, job: JobInfo) -> Option<(JobState, JobInfo)> {
        match JobState::try_from(job.state) {
            Ok(state) => Some((state, job)),
            Err(_) => {
                self.warn_of_unknown_state(job.state);
                None
            }
        }
    }

    fn warn_of_lost_controller(&mut self, status: &Status) {
        if !std::mem::replace(&mut self.said_lost, true) {
            let (tool, job_id, why) = (self.tool, self.job_id, status.message());
            eprintln!(
                "{tool}: warning: lost the controller ({why}); still waiting for job {job_id}"
            );
        }
    }

    fn warn_of_unknown_state(&mut self, state: i32) {
        if !std::mem::replace(&mut self.said_unknown_state, true) {
            let (tool, job_id) = (self.tool, self.job_id);
            eprintln!(
                "{tool}: warning: job {job_id} has unrecognized state {state} \
                 (controller may be newer than client)"
            );
        }
    }
}

/// Bounds giving a job or a step up, so that a stuck controller does not keep the user's shell.
/// Nothing is stranded: a job without its client ends with InactiveLimit or its time limit.
pub(crate) const GIVE_UP_TIMEOUT: Duration = Duration::from_secs(10);

/// Ends the job with the exit status of what its client ran in it. If the controller refuses that,
/// cancels it, so that it does not keep its nodes.
pub(crate) async fn complete(
    client: &mut Controller,
    controllers: &str,
    job_id: u32,
    owner: &str,
    exit_code: i32,
    tool: &str,
) {
    let request = |mut client: Controller| {
        let user = owner.to_owned();
        async move {
            let request = CompleteJobRequest {
                job_id,
                exit_code,
                user,
            };
            client.complete_job(request).await
        }
    };
    if let Err(status) = insist(client, controllers, request).await {
        let failure = status.message();
        eprintln!("{tool}: warning: could not complete job {job_id}, cancelling it: {failure}");
        cancel(client, controllers, job_id, owner, tool).await;
    }
}

/// Cancels the job, or says that it could not.
pub(crate) async fn cancel(
    client: &mut Controller,
    controllers: &str,
    job_id: u32,
    submit_user: &str,
    tool: &str,
) {
    let request = |mut client: Controller| {
        let submit_user = submit_user.to_owned();
        async move {
            // The controller can have the owner under another name than the one that submitted the
            // job, for example that of a JWT.
            let job = client.get_job(GetJobRequest { job_id }).await;
            let owner = job.map(|job| job.into_inner().user).unwrap_or_default();
            let request = CancelJobRequest {
                job_id,
                // Any other signal is one to send to the job.
                signal: 0,
                user: Some(owner).filter(|o| !o.is_empty()).unwrap_or(submit_user),
            };
            client.cancel_job(request).await
        }
    };
    let cancelled = insist(client, controllers, request).await;
    warn_unless_over(tool, format_args!("job {job_id}"), cancelled);
}

/// Closes a step that its client gives up, which also stops it on its nodes.
pub(crate) async fn give_up_step(
    client: &mut Controller,
    controllers: &str,
    job_id: u32,
    step_id: u32,
    user: &str,
) {
    let request = |mut client: Controller| {
        let user = user.to_owned();
        async move {
            let request = CompleteJobStepRequest {
                job_id,
                step_id,
                exit_code: 0,
                user,
                uid: nix::unistd::geteuid().as_raw(),
                cancelled: true,
            };
            client.complete_job_step(request).await
        }
    };
    let closed = insist(client, controllers, request).await;
    warn_unless_over("srun", format_args!("step {job_id}.{step_id}"), closed);
}

/// That something has ended already is no failure to end it.
fn warn_unless_over<T>(tool: &str, what: fmt::Arguments<'_>, ended: Result<T, Status>) {
    let Err(status) = ended else {
        return;
    };
    if !matches!(status.code(), Code::NotFound | Code::FailedPrecondition) {
        let failure = status.message();
        eprintln!("{tool}: warning: could not cancel {what}: {failure}");
    }
}

/// [`ask`]s until a controller answers, but no longer than [`GIVE_UP_TIMEOUT`]. A new leader may not
/// know the job yet, so that has to show twice, as in [`Watch::next`].
async fn insist<T, F>(
    client: &mut Controller,
    controllers: &str,
    request: impl Fn(Controller) -> F,
) -> Result<T, Status>
where
    F: Future<Output = Result<T, Status>>,
{
    let mut failure = Status::deadline_exceeded("timed out");
    let asking = async {
        loop {
            let status = match ask(client, controllers, &request).await {
                Ok(answer) => return Ok(answer),
                Err(status) => status,
            };
            let known_before = failure.code() != Code::NotFound;
            let first_unknown = status.code() == Code::NotFound && known_before;
            if is_final(&status) && !first_unknown {
                return Err(status);
            }
            failure = status;
            tokio::time::sleep(poll_interval()).await;
        }
    };
    let answer = tokio::time::timeout(GIVE_UP_TIMEOUT, asking).await;
    answer.unwrap_or(Err(failure))
}

/// Makes a request of the controller. If that fails, asks each configured one over a new connection,
/// and stays with the first that answers. A restarted controller refuses the credentials of an old
/// connection, and a follower that lost the leader still accepts a new one.
pub(crate) async fn ask<T, F>(
    client: &mut Controller,
    controllers: &str,
    request: impl Fn(Controller) -> F,
) -> Result<T, Status>
where
    F: Future<Output = Result<T, Status>>,
{
    let bounded = |client: &Controller| {
        let answer = tokio::time::timeout(REQUEST_TIMEOUT, request(client.clone()));
        async {
            answer
                .await
                .unwrap_or_else(|_| Err(Status::deadline_exceeded("timed out")))
        }
    };
    let mut failure = match bounded(client).await {
        Ok(answer) => return Ok(answer),
        // Never final: it may be about the connection.
        Err(status) => Status::unavailable(status.message()),
    };
    for controller in endpoints(controllers) {
        let dial = spur_client::auth::connect(&controller);
        let Ok(Ok(channel)) = tokio::time::timeout(REQUEST_TIMEOUT, dial).await else {
            continue;
        };
        let fresh = spur_proto::controller_client(channel);
        match bounded(&fresh).await {
            Ok(answer) => {
                *client = fresh;
                return Ok(answer);
            }
            Err(status) if !is_final(&failure) => failure = status,
            Err(_) => {}
        }
    }
    Err(failure)
}

/// Whether the status is an answer rather than a failure to get one. `Unauthenticated` is not one
/// either: the service that mints our credentials may be restarting.
fn is_final(status: &Status) -> bool {
    !spur_proto::controller_rpc_retryable(status) && status.code() != Code::Unauthenticated
}

/// The configured controllers in order. An empty list still yields the raw string, so that the
/// dial fails visibly.
fn endpoints(controllers: &str) -> Vec<String> {
    let parsed = spur_client::parse_endpoints(controllers);
    if parsed.is_empty() {
        return vec![controllers.to_string()];
    }
    parsed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock_controller;

    #[test]
    fn an_end_decides_the_message_and_the_exit_status() {
        use JobState::*;
        let ends = [
            (JobCompleted, 0, "completed", 0),
            (JobCompleted, 42, "completed", 42),
            (JobFailed, 5, "failed with exit code 5", 5),
            (JobFailed, 0, "failed with exit code 0", 1),
            (JobFailed, -1, "failed with exit code -1", 1),
            (JobCancelled, 0, "cancelled", 1),
            (JobTimeout, 0, "timed out", 1),
            (JobNodeFail, 0, "failed (node failure)", 1),
            (JobDeadline, 0, "hit its --deadline", 1),
            (JobOutOfMemory, 9, "ran out of memory", 1),
        ];
        for (state, exit_code, text, status) in ends {
            let job = JobInfo {
                exit_code,
                ..Default::default()
            };
            let ended = Ended::of(state, &job).expect("an end");
            assert_eq!(
                (ended.to_string().as_str(), ended.exit_status()),
                (text, status)
            );
        }
        for state in [
            JobPending,
            JobRunning,
            JobCompleting,
            JobSuspended,
            JobPreempted,
            JobRequeued,
        ] {
            assert_eq!(Ended::of(state, &JobInfo::default()), None, "{state:?}");
        }
    }

    /// `--immediate` asks for resources. The controller gives a job its nodes while it is still
    /// pending, and then runs the prolog on them.
    #[tokio::test]
    async fn only_a_job_without_resources_is_given_up_when_the_time_is_over() {
        let look = |state: JobState, nodelist: &str| {
            Ok(JobInfo {
                state: state.into(),
                nodelist: nodelist.into(),
                user: "alice".into(),
                ..Default::default()
            })
        };
        let running = || look(JobState::JobRunning, "n1");
        let prepared = || look(JobState::JobPending, "n1");
        let dispatched = || look(JobState::JobRunning, "");
        let queued = || look(JobState::JobPending, "");
        for (looks, cancels) in [
            (vec![running()], 0),
            (vec![prepared(), running()], 0),
            (vec![dispatched(), running()], 0),
            (vec![queued(), running()], 1),
            (vec![prepared(), queued(), running()], 1),
        ] {
            TEST_POLL_INTERVAL.set(Duration::from_millis(1));
            let (addr, capture) = mock_controller::spawn().await;
            capture.set_get_job_script(looks);
            let mut client = mock_controller::client(addr).await;
            let controllers = addr.to_string();
            let limit = StartLimit::over();
            let started =
                wait_for_start(&mut client, &controllers, 3, "uday", "srun", &limit).await;
            assert_eq!(started.is_err() as usize, cancels);
            assert_eq!(capture.cancel_job_requests().len(), cancels);
        }
    }

    #[tokio::test]
    async fn a_job_is_cancelled_in_the_name_of_its_owner() {
        let unknown = Err(Code::NotFound);
        for (owner, user) in [(Ok("alice"), "alice"), (Ok(""), "uday"), (unknown, "uday")] {
            let (addr, capture) = mock_controller::spawn().await;
            match owner {
                Ok(owner) => capture.set_get_job_user(owner),
                Err(code) => capture.set_get_job_error(code),
            }
            let mut client = mock_controller::client(addr).await;
            cancel(&mut client, &addr.to_string(), 3, "uday", "salloc").await;
            let (job_id, signal, user) = (3, 0, user.into());
            let expected = CancelJobRequest {
                job_id,
                signal,
                user,
            };
            assert_eq!(capture.cancel_job_requests(), [expected]);
        }
    }

    #[tokio::test]
    async fn a_job_that_cannot_be_completed_is_cancelled() {
        for refusal in [None, Some(Code::FailedPrecondition)] {
            let (addr, capture) = mock_controller::spawn().await;
            if let Some(code) = refusal {
                capture.set_complete_job_error(code);
            }
            let mut client = mock_controller::client(addr).await;
            complete(&mut client, &addr.to_string(), 3, "alice", 137, "srun").await;
            let completions = capture.complete_job_calls();
            assert_eq!(completions[0], (3, 137, "alice".to_owned()));
            let cancels = capture.cancel_job_requests().len();
            assert_eq!(cancels, refusal.is_some() as usize);
        }
    }

    async fn get_job(client: &mut Controller, controllers: &str) -> Result<JobInfo, Code> {
        let look =
            |mut client: Controller| async move { client.get_job(GetJobRequest::default()).await };
        let answer = ask(client, controllers, look).await;
        answer
            .map(|job| job.into_inner())
            .map_err(|status| status.code())
    }

    /// As after a restart that is not over yet: the old connection only knows that its credential
    /// is refused.
    #[tokio::test]
    async fn an_old_connection_never_has_the_last_word() {
        let (addr, capture) = mock_controller::spawn().await;
        capture.set_get_job_error(Code::Unauthenticated);
        let mut client = mock_controller::client(addr).await;
        let gone = mock_controller::unreachable_addr().await.to_string();
        assert_eq!(get_job(&mut client, &gone).await, Err(Code::Unavailable));
        let restarted = addr.to_string();
        assert_eq!(
            get_job(&mut client, &restarted).await,
            Err(Code::Unauthenticated)
        );
    }

    #[tokio::test]
    async fn an_answer_outranks_a_controller_that_cannot_give_one() {
        let (knows, capture) = mock_controller::spawn().await;
        capture.set_get_job_error(Code::NotFound);
        let (cut_off, capture) = mock_controller::spawn().await;
        capture.set_get_job_error(Code::Unavailable);
        let mut client = mock_controller::client(cut_off).await;
        for controllers in [format!("{knows},{cut_off}"), format!("{cut_off},{knows}")] {
            assert_eq!(
                get_job(&mut client, &controllers).await,
                Err(Code::NotFound)
            );
        }
    }
}
