// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! What a signal does to a command that has a job or a step to give up.

use std::fmt;
use std::future::{poll_fn, Future};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::task::Poll;

use anyhow::{Context, Result};
use nix::libc;
use nix::sys::signal::{SigHandler, Signal::SIGPIPE};
use tokio::signal::unix::{signal, Signal, SignalKind};
use tokio::task::JoinHandle;

use crate::job_runtime::{self, Controller};

/// For a command that has a job to give back. The standard one panics if it cannot write, as to a
/// terminal that was closed.
macro_rules! eprintln {
    ($($line:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr(), $($line)*);
    }};
}
pub(crate) use eprintln;

/// The signals that end the command. None is lost from here on, whenever someone asks for it.
pub(crate) struct Signals {
    caught: Vec<(SignalKind, Signal)>,
    /// One that came during a submission, for whoever gives up the job.
    early: Option<i32>,
}

impl Signals {
    /// SIGINT, SIGTERM, and SIGHUP unless the command was started with `nohup`.
    pub(crate) fn all() -> Result<Self> {
        let hangup = (!ignores_hangup()).then_some(SignalKind::hangup());
        let kinds = [SignalKind::interrupt(), SignalKind::terminate()];
        Self::catch(kinds.into_iter().chain(hangup))
    }

    /// Only SIGINT, for a command whose job goes on without it.
    pub(crate) fn interrupt() -> Result<Self> {
        Self::catch([SignalKind::interrupt()])
    }

    fn catch(kinds: impl IntoIterator<Item = SignalKind>) -> Result<Self> {
        let catch = |kind| Ok((kind, signal(kind).context("cannot catch signals")?));
        let caught = kinds.into_iter().map(catch).collect::<Result<_>>()?;
        let early = None;
        Ok(Self { caught, early })
    }

    /// The number of the next one.
    pub(crate) async fn next(&mut self) -> i32 {
        if let Some(signal) = self.early.take() {
            return signal;
        }
        poll_fn(|cx| {
            let raised = self.caught.iter_mut().find_map(|(kind, signal)| {
                let raised = signal.poll_recv(cx).is_ready();
                raised.then(|| kind.as_raw_value())
            });
            raised.map_or(Poll::Pending, Poll::Ready)
        })
        .await
    }

    /// The answer to a submission, also after a signal: the controller may have the job already,
    /// and only the answer names it. The next caller of [`Self::next`] then gets the signal.
    pub(crate) async fn answer_to<T>(&mut self, submission: impl Future<Output = T>) -> T {
        tokio::pin!(submission);
        let signal = tokio::select! {
            biased;
            answer = &mut submission => return answer,
            signal = self.next() => signal,
        };
        tokio::select! {
            answer = tokio::time::timeout(job_runtime::GIVE_UP_TIMEOUT, submission) => {
                if let Ok(answer) = answer {
                    self.early = Some(signal);
                    return answer;
                }
            }
            _ = self.next() => {}
        }
        std::process::exit(exit_status(signal))
    }
}

/// As a shell reports a command that a signal ended.
pub(crate) fn exit_status(signal: i32) -> i32 {
    128 + signal
}

fn ignores_hangup() -> bool {
    // SAFETY: a null action only reads the current one, into a zeroed `sigaction`, which is valid.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        libc::sigaction(libc::SIGHUP, std::ptr::null(), &mut action) == 0
            && action.sa_sigaction == libc::SIG_IGN
    }
}

/// A signal cancels the job and ends the command, until this is dropped.
pub(crate) struct CancelsJob(JoinHandle<()>);

impl Drop for CancelsJob {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl CancelsJob {
    pub(crate) fn on(
        mut signals: Signals,
        mut client: Controller,
        controllers: String,
        job_id: u32,
        submit_user: String,
        tool: &'static str,
    ) -> Self {
        Self(tokio::spawn(async move {
            let signal = signals.next().await;
            announce(tool, format_args!("job {job_id}"));
            tokio::select! {
                () = job_runtime::cancel(&mut client, &controllers, job_id, &submit_user, tool) => {}
                // Whoever asks twice does not wait for the controller.
                _ = signals.next() => {}
            }
            std::process::exit(exit_status(signal));
        }))
    }
}

/// The step that a signal has to give up, while there is one.
#[derive(Default)]
pub(crate) struct OpenStep(Mutex<Option<Step>>);

struct Step {
    client: Controller,
    user: String,
    id: u32,
}

impl OpenStep {
    pub(crate) fn open(&self, client: &Controller, user: &str, id: u32) {
        let (client, user) = (client.clone(), user.to_owned());
        *self.lock() = Some(Step { client, user, id });
    }

    pub(crate) fn close(&self) {
        *self.lock() = None;
    }

    pub(crate) fn id(&self) -> Option<u32> {
        self.lock().as_ref().map(|step| step.id)
    }

    fn lock(&self) -> MutexGuard<'_, Option<Step>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Does all that srun still has to do for a step of a job that goes on without it, the epilog
/// included. A signal gives up the step, if it is still open, and ends srun. What comes after this
/// would ignore signals: their default action does not come back once they were caught.
pub(crate) async fn or_give_up_step<T>(
    controllers: &str,
    job_id: u32,
    open: &OpenStep,
    work: impl Future<Output = Result<T>>,
) -> Result<T> {
    let mut signals = Signals::all()?;
    let signal = tokio::select! {
        result = work => return result,
        signal = signals.next() => signal,
    };
    let step = open.lock().take();
    if let Some(mut step) = step {
        announce("srun", format_args!("step {job_id}.{}", step.id));
        let (client, user) = (&mut step.client, &step.user);
        tokio::select! {
            () = job_runtime::give_up_step(client, controllers, job_id, step.id, user) => {}
            _ = signals.next() => {}
        }
    }
    std::process::exit(exit_status(signal))
}

/// Says what a signal ends. The command exits after it.
fn announce(tool: &str, what: fmt::Arguments<'_>) {
    // The same signal may have ended the reader of our output, as in `srun ... | tee log`.
    // SAFETY: ignoring a signal runs no code of ours.
    let _ = unsafe { nix::sys::signal::signal(SIGPIPE, SigHandler::SigIgn) };
    // `exit` drops nothing, and a session may have the terminal in raw mode.
    let _ = crossterm::terminal::disable_raw_mode();
    eprintln!("\n{tool}: cancelling {what}...");
}
