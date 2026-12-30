// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Pins how sbatch --wait, salloc and srun wait and end: what they print, what they ask of the
//! controller, and their exit status. The last only shows at the end of a process, so each run is
//! a process of its own.

use std::net::SocketAddr;
use std::process::Stdio;

use spur_proto::proto::{JobInfo, JobState, RunStepResponse};
use tonic::Code;

use crate::mock_controller::{self, StepCapture};
use crate::snapshot;

const FILE: &str = "runs.txt";
const ARGV: &str = "SPUR_TEST_ARGV";
const JOB: u32 = 42;

/// What the controller says about the job, one answer per request. The last one repeats.
type Answer = Result<JobInfo, Code>;

struct Run {
    argv: &'static [&'static str],
    env: &'static [(&'static str, &'static str)],
    what: &'static str,
    history: Vec<Answer>,
    /// The exit status of the shell that salloc starts, or of the step that srun runs.
    inner: i32,
}

const SBATCH: &[&str] = &["sbatch", "--wait", "--wrap=true"];
const SALLOC: &[&str] = &["salloc"];
const SRUN: &[&str] = &["srun", "hostname"];
const IN_A_JOB: &[(&str, &str)] = &[("SPUR_JOB_ID", "42")];

fn run<const N: usize>(argv: &'static [&str], what: &'static str, history: [Answer; N]) -> Run {
    Run {
        argv,
        env: &[],
        what,
        history: history.into(),
        inner: 0,
    }
}

impl Run {
    fn inner(self, inner: i32) -> Self {
        Self { inner, ..self }
    }

    fn env(self, env: &'static [(&'static str, &'static str)]) -> Self {
        Self { env, ..self }
    }
}

fn runs() -> Vec<Run> {
    use JobState::*;
    let queued = || waiting("Resources");
    let running = || job(JobRunning, 0);
    let ended = |state| job(state, 0);
    let lost = || Err(Code::Unavailable);
    let requeued = [JobFailed, JobPending, JobCompleted].map(requeueable);

    let completes = [queued(), running(), ended(JobCompleted)];
    let outage = [running(), lost(), lost(), ended(JobCompleted)];
    let reasons = [queued(), queued(), waiting("Priority"), running()];
    let cancelled = || [queued(), ended(JobCancelled)];
    vec![
        run(SBATCH, "a job that completes", completes),
        run(SBATCH, "a job that fails with 5", [job(JobFailed, 5)]),
        run(
            SBATCH,
            "a job that fails without a status",
            [ended(JobFailed)],
        ),
        run(SBATCH, "a cancelled job", [ended(JobCancelled)]),
        run(SBATCH, "a job out of memory", [ended(JobOutOfMemory)]),
        run(SBATCH, "a job that is requeued", requeued),
        run(SBATCH, "a controller that goes away for a moment", outage),
        run(
            SBATCH,
            "a job the controller no longer knows",
            [Err(Code::NotFound)],
        ),
        run(SALLOC, "a shell that exits with 3", reasons).inner(3),
        run(
            SALLOC,
            "a job that is cancelled while it waits",
            cancelled(),
        ),
        run(
            SALLOC,
            "a controller that goes away while the job waits",
            [lost(), lost(), running()],
        ),
        run(SRUN, "a command that succeeds", [queued(), running()]),
        run(SRUN, "a command that exits with 7", [running()]).inner(7),
        run(SRUN, "a job that is cancelled while it waits", cancelled()),
        run(
            SRUN,
            "a controller that goes away while the job waits",
            [queued(), lost()],
        ),
        run(SRUN, "a step that succeeds", [running()]).env(IN_A_JOB),
        run(SRUN, "a step that exits with 7", [running()])
            .env(IN_A_JOB)
            .inner(7),
    ]
}

fn job(state: JobState, exit_code: i32) -> Answer {
    Ok(JobInfo {
        job_id: JOB,
        user: "alice".into(),
        nodelist: "n[1-2]".into(),
        state: state.into(),
        exit_code,
        srun_step_dispatch: true,
        ..Default::default()
    })
}

fn waiting(reason: &str) -> Answer {
    job(JobState::JobPending, 0).map(|job| JobInfo {
        nodelist: String::new(),
        state_reason: reason.into(),
        ..job
    })
}

fn requeueable(state: JobState) -> Answer {
    job(state, 0).map(|job| JobInfo {
        requeue: true,
        ..job
    })
}

/// Carries out the run and describes it.
async fn transcript(run: Run) -> String {
    let (controller, capture) = mock_controller::spawn().await;
    capture.set_submit_job_id(JOB);
    capture.set_get_job_script(run.history);
    capture.set_run_step_response(RunStepResponse {
        exit_code: run.inner,
        ..Default::default()
    });
    let dir = tempfile::tempdir().expect("a directory");
    let shell = dir.path().join("shell");
    std::fs::write(&shell, format!("#!/bin/sh\nexit {}\n", run.inner)).expect("a shell");
    let executable = std::os::unix::fs::PermissionsExt::from_mode(0o755);
    std::fs::set_permissions(&shell, executable).expect("executable");

    let mut command = command(run.argv, controller);
    command.env("SHELL", &shell).envs(run.env.iter().copied());
    let output = command.output().await.expect("the command runs");
    let stderr = String::from_utf8(output.stderr).expect("UTF-8");
    // Of an error only its first line: the rest has the headers of the reply, with the time.
    let said = |line: &&str| {
        let speakers = ["sbatch: ", "salloc: ", "srun: ", "Error: "];
        speakers.iter().any(|speaker| line.starts_with(speaker))
    };
    let lines = stderr.lines().filter(said).map(str::to_owned);
    let status = output.status.code().expect("an exit status");
    let text = lines
        .chain(requests(&capture))
        .map(|line| format!("    {line}\n"))
        .collect::<String>();
    let argv = run.argv.join(" ");
    let env: String = run.env.iter().map(|(k, v)| format!("{k}={v} ")).collect();
    format!("{env}{argv} | {}\n{text}    exit {status}\n", run.what)
}

/// What ended a job or a step, in the order of the kinds of request.
fn requests(capture: &StepCapture) -> Vec<String> {
    let cancels = capture.cancel_job_requests().into_iter().map(|cancel| {
        let (signal, user) = (cancel.signal, cancel.user);
        format!("> CancelJob signal={signal} user={user}")
    });
    let completions = capture.complete_job_calls().into_iter();
    let completions = completions
        .map(|(_, exit_code, user)| format!("> CompleteJob exit_code={exit_code} user={user}"));
    cancels.chain(completions).collect()
}

/// `argv` as a process that knows only `controller`: this test binary, running only [`child`].
fn command(argv: &[&str], controller: SocketAddr) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(std::env::current_exe().expect("a path"));
    command
        .args([
            "--exact",
            "run_inventory::child",
            "--ignored",
            "--nocapture",
        ])
        .env_clear()
        .envs(std::env::var_os("LLVM_PROFILE_FILE").map(|path| ("LLVM_PROFILE_FILE", path)))
        .env(ARGV, serde_json::to_string(argv).expect("JSON"))
        .env("SPUR_CONTROLLER_ADDR", format!("http://{controller}"))
        .env("SPUR_AUTH_PLUGIN", "jwt")
        .env("SPUR_AUTH_TOKEN", "a-token")
        .env("SPUR_CONF", "/nonexistent/spur.conf")
        .env("HOME", "/nonexistent")
        .env("PATH", "/usr/bin:/bin")
        .stdin(Stdio::null())
        .kill_on_drop(true);
    command
}

#[tokio::test]
#[ignore = "is a command that another test runs"]
async fn child() {
    let Ok(argv) = std::env::var(ARGV) else {
        return;
    };
    let argv: Vec<String> = serde_json::from_str(&argv).expect("JSON");
    let ended = match argv[0].as_str() {
        "sbatch" => crate::sbatch::main_with_args(argv).await,
        "salloc" => crate::salloc::main_with_args(argv).await,
        _ => crate::srun::main_with_args(argv).await,
    };
    // As the standard library does for `main`.
    if let Err(error) = &ended {
        eprintln!("Error: {error:?}");
    }
    std::process::exit(ended.is_err().into());
}

async fn inventory() -> String {
    let runs: Vec<_> = runs()
        .into_iter()
        .map(transcript)
        .map(tokio::spawn)
        .collect();
    let mut text = String::new();
    for run in runs {
        text += &run.await.expect("a transcript");
    }
    text
}

#[tokio::test]
async fn runs_are_pinned() {
    snapshot::check(FILE, &inventory().await);
}

#[tokio::test]
#[ignore = "rewrites testdata/runs.txt"]
async fn bless_runs() {
    snapshot::bless(FILE, &inventory().await);
}
