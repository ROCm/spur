// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! What a signal does to a command that has a job or a step to give up.

use std::future::{poll_fn, Future};
use std::task::Poll;

use anyhow::{Context, Result};
use nix::libc;
use tokio::signal::unix::{signal, Signal, SignalKind};
use tokio::task::JoinHandle;

use crate::job_runtime::{self, Controller};

/// The signals that end the command. None is lost from here on, whenever someone asks for it.
pub(crate) struct Signals(Vec<(SignalKind, Signal)>);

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
        kinds
            .into_iter()
            .map(catch)
            .collect::<Result<_>>()
            .map(Self)
    }

    /// The number of the next one.
    pub(crate) async fn next(&mut self) -> i32 {
        poll_fn(|cx| {
            let raised = self.0.iter_mut().find_map(|(kind, signal)| {
                let raised = signal.poll_recv(cx).is_ready();
                raised.then(|| kind.as_raw_value())
            });
            raised.map_or(Poll::Pending, Poll::Ready)
        })
        .await
    }

    /// Waits for something that has to come before there is a job to give up.
    pub(crate) async fn or_exit<T>(&mut self, pending: impl Future<Output = T>) -> T {
        tokio::select! {
            biased;
            done = pending => done,
            signal = self.next() => std::process::exit(exit_status(signal)),
        }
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
            // `exit` drops nothing, and a session may have the terminal in raw mode.
            let _ = crossterm::terminal::disable_raw_mode();
            eprintln!("\n{tool}: cancelling job {job_id}...");
            job_runtime::cancel(&mut client, &controllers, job_id, &submit_user, tool).await;
            std::process::exit(exit_status(signal));
        }))
    }
}
