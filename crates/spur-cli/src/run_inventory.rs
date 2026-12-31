// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Pins how sbatch --wait, salloc and srun wait and end: what they print, what they ask of the
//! controller, and their exit status. The last only shows at the end of a process, so each run is
//! a process of its own.

use std::net::SocketAddr;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use nix::sys::signal::SigHandler;
use nix::sys::signal::Signal::{self, SIGHUP, SIGINT, SIGTERM};
use nix::unistd::Pid;
use spur_proto::proto::{JobInfo, JobState, RunStepResponse};
use tonic::Code;

use crate::mock_agent::{self, ScriptedSession, StreamCapture};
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
    /// How often the job has no room for the step.
    refusals: usize,
    /// The controller restarts before the job ends.
    restarts: bool,
    /// srun has a prolog and an epilog.
    hooks: bool,
    /// Nobody reads what it says once the signal comes, as when its terminal is gone.
    unheard: bool,
    interrupt: Option<Interrupt>,
}

enum Interrupt {
    /// Before the command knows the number of its job.
    Submitting(Signal),
    /// While the job waits for its nodes, or sbatch for the job.
    Waiting(Signal),
    /// While the shell, the command or the step runs.
    Running(Signal),
    /// While the epilog runs, which then takes longer than anyone wants to wait.
    Epilog(Signal),
}

impl Interrupt {
    fn signal(&self) -> Signal {
        match self {
            Self::Submitting(signal)
            | Self::Waiting(signal)
            | Self::Running(signal)
            | Self::Epilog(signal) => *signal,
        }
    }
}

const SBATCH: &[&str] = &["sbatch", "--wait", "--wrap=true"];
const SALLOC: &[&str] = &["salloc"];
const SRUN: &[&str] = &["srun", "hostname"];
const PTY: &[&str] = &["srun", "--pty", "bash"];
const ATTACH: &[&str] = &["srun", "--jobid=42", "--overlap", "bash"];
const SHELL_ON_NODE: &[&str] = &["salloc", "--interactive-step"];
const SALLOC_SOON: &[&str] = &["salloc", "--immediate=60"];
const SALLOC_NOW: &[&str] = &["salloc", "--immediate"];
const SRUN_NOW: &[&str] = &["srun", "--immediate", "hostname"];
/// Nobody listens there.
const SRUN_LOST: &[&str] = &["srun", "--controller=http://127.0.0.1:1", "hostname"];
const NOHUP_SRUN: &[&str] = &["nohup", "srun", "hostname"];
const IN_A_JOB: &[(&str, &str)] = &[("SPUR_JOB_ID", "42")];
const NO_SHELL: &[(&str, &str)] = &[("SHELL", "/nonexistent")];
const IN_ANOTHER_JOB: &[(&str, &str)] = &[("SPUR_JOB_ID", "7")];
const IN_A_JOB_FOR_SLURM: &[(&str, &str)] = &[("SLURM_JOB_ID", "42")];

fn run<const N: usize>(argv: &'static [&str], what: &'static str, history: [Answer; N]) -> Run {
    Run {
        argv,
        env: &[],
        what,
        history: history.into(),
        inner: 0,
        refusals: 0,
        restarts: false,
        hooks: false,
        unheard: false,
        interrupt: None,
    }
}

impl Run {
    fn inner(self, inner: i32) -> Self {
        Self { inner, ..self }
    }

    /// The job never has room for the step: more often than any run asks.
    fn busy(self) -> Self {
        Self {
            refusals: 100,
            ..self
        }
    }

    fn busy_once(self) -> Self {
        Self {
            refusals: 1,
            ..self
        }
    }

    fn restarts(self) -> Self {
        let restarts = true;
        Self { restarts, ..self }
    }

    fn unheard(self) -> Self {
        let unheard = true;
        Self { unheard, ..self }
    }

    fn hooks(self) -> Self {
        Self {
            hooks: true,
            ..self
        }
    }

    fn env(self, env: &'static [(&'static str, &'static str)]) -> Self {
        Self { env, ..self }
    }

    fn interrupt(self, interrupt: Interrupt) -> Self {
        let interrupt = Some(interrupt);
        Self { interrupt, ..self }
    }
}

fn runs() -> Vec<Run> {
    use Interrupt::{Epilog, Running, Submitting, Waiting};
    use JobState::*;
    let queued = || waiting("Resources");
    let running = || job(JobRunning, 0);
    let ended = |state| job(state, 0);
    let lost = || Err(Code::Unavailable);
    let dispatched = || without_nodes(JobRunning);
    let of_bob = || {
        running().map(|job| JobInfo {
            user: "bob".into(),
            uid: job.uid + 1,
            ..job
        })
    };

    let completes = [queued(), running(), ended(JobCompleted)];
    let requeued = || [ended(JobFailed), queued(), running()];
    let outage = [running(), lost(), lost(), ended(JobCompleted)];
    let interrupted = [
        running(),
        ended(JobSuspended),
        ended(JobPreempted),
        queued(),
        job(JobCompleted, 7),
    ];
    // A look that fails asks again over a new connection, so it takes two answers.
    let refused = || Err(Code::Unauthenticated);
    let full = || Err(Code::ResourceExhausted);
    let restart = || {
        let refused = [refused(), refused(), refused(), refused()];
        let [first, second, third, fourth] = refused;
        [
            queued(),
            lost(),
            lost(),
            first,
            second,
            third,
            fourth,
            running(),
        ]
    };
    let failover = [queued(), lost(), Err(Code::NotFound), running()];
    let reasons = || [queued(), queued(), waiting("Priority"), running()];
    let cancelled = || [queued(), ended(JobCancelled)];
    let unknown = || [Err(Code::NotFound)];
    vec![
        run(SBATCH, "a job that completes", completes),
        run(SBATCH, "a job that fails with 5", [job(JobFailed, 5)]),
        run(
            SBATCH,
            "a job that fails without a status",
            [ended(JobFailed)],
        ),
        run(SBATCH, "a cancelled job", [ended(JobCancelled)]),
        run(
            SBATCH,
            "a job that times out",
            [running(), ended(JobTimeout)],
        ),
        run(SBATCH, "a job out of memory", [ended(JobOutOfMemory)]),
        run(
            SBATCH,
            "a job that is suspended, then preempted",
            interrupted,
        ),
        run(
            SBATCH,
            "a job that is requeued",
            [ended(JobFailed), queued(), ended(JobCompleted)],
        ),
        run(SBATCH, "a controller that goes away for a moment", outage),
        run(SBATCH, "a job the controller does not know", unknown()),
        run(SALLOC, "a shell that exits with 3", reasons()).inner(3),
        run(
            SALLOC,
            "a controller that restarts while the shell runs",
            [running()],
        )
        .restarts(),
        run(
            SALLOC,
            "a job that waits for its nodes",
            [dispatched(), dispatched(), running()],
        ),
        run(
            SALLOC,
            "a job that is requeued before it starts",
            requeued(),
        ),
        run(
            SALLOC,
            "a job that is cancelled while it waits",
            cancelled(),
        ),
        run(
            SALLOC,
            "a job that misses its --deadline",
            [queued(), ended(JobDeadline)],
        ),
        run(SALLOC, "a new leader that is still catching up", failover),
        run(
            SALLOC,
            "a controller that restarts while the job waits",
            restart(),
        ),
        run(SALLOC, "a job the controller does not know", unknown()),
        run(
            SALLOC,
            "a controller that refuses to show the job",
            [queued(), full(), full(), full(), full(), running()],
        ),
        run(
            SALLOC,
            "a job that ends before the shell",
            [running(), ended(JobTimeout)],
        ),
        run(SALLOC, "a shell that cannot start", [running()]).env(NO_SHELL),
        run(SRUN, "a command that succeeds", reasons()),
        run(SRUN, "a command that exits with 7", [running()]).inner(7),
        run(
            SRUN,
            "a controller that restarts while the command runs",
            [running()],
        )
        .restarts(),
        run(SRUN, "a job that is requeued before it starts", requeued()),
        run(SRUN, "a job that is cancelled while it waits", cancelled()),
        run(
            SRUN,
            "a controller that restarts while the job waits",
            restart(),
        ),
        run(SRUN, "a job the controller does not know", unknown()),
        run(SRUN, "a step that succeeds", [running()]).env(IN_A_JOB),
        run(SRUN, "a step that exits with 7", [running()])
            .env(IN_A_JOB)
            .inner(7),
        run(SRUN, "a step that exits with 7", [running()])
            .env(IN_A_JOB_FOR_SLURM)
            .inner(7),
        run(SRUN, "a command with hooks", [running()]).hooks(),
        run(SRUN, "a step with hooks", [running()])
            .env(IN_A_JOB)
            .hooks(),
        run(
            SRUN_NOW,
            "a step with hooks that finds no room in time",
            [running()],
        )
        .env(IN_A_JOB)
        .busy()
        .hooks(),
        run(SRUN_LOST, "a step with hooks and no controller", [])
            .env(IN_A_JOB)
            .hooks(),
        run(ATTACH, "a command in another user's job", [of_bob()]),
        run(
            ATTACH,
            "a command with hooks, from another job",
            [running()],
        )
        .env(IN_ANOTHER_JOB)
        .inner(7)
        .hooks(),
        run(
            SALLOC_SOON,
            "a job that starts in time",
            [queued(), running()],
        ),
        run(SALLOC_NOW, "a job that does not start in time", [queued()]),
        run(SRUN_NOW, "a job that does not start in time", [queued()]),
        run(SRUN_NOW, "a step that finds no room in time", [running()])
            .env(IN_A_JOB)
            .busy(),
        run(
            SRUN_NOW,
            "a step that finds room at the last moment",
            [running()],
        )
        .env(IN_A_JOB)
        .busy_once(),
        run(SHELL_ON_NODE, "a shell that exits with 3", [running()]).inner(3),
        run(PTY, "a command that exits with 7", [running()]).inner(7),
        run(PTY, "a step that exits with 7", [running()])
            .env(IN_A_JOB)
            .inner(7),
        run(SBATCH, "SIGINT while it waits", [running()]).interrupt(Waiting(SIGINT)),
        run(SBATCH, "SIGTERM while it waits", [running()]).interrupt(Waiting(SIGTERM)),
        run(SALLOC, "SIGTERM while it submits the job", [waiting("")])
            .interrupt(Submitting(SIGTERM)),
        run(SRUN, "SIGINT while it submits the job", [waiting("")]).interrupt(Submitting(SIGINT)),
        run(SRUN, "SIGHUP while the job waits, unheard", [queued()])
            .interrupt(Waiting(SIGHUP))
            .unheard(),
        run(SALLOC, "SIGHUP while the shell runs, unheard", [running()])
            .interrupt(Running(SIGHUP))
            .unheard(),
        run(SALLOC, "SIGINT while the job waits", [queued()]).interrupt(Waiting(SIGINT)),
        run(SALLOC, "SIGTERM while the job waits", [queued()]).interrupt(Waiting(SIGTERM)),
        run(SALLOC, "SIGHUP while the job waits", [queued()]).interrupt(Waiting(SIGHUP)),
        run(SALLOC, "SIGHUP while the shell runs", [running()]).interrupt(Running(SIGHUP)),
        run(SRUN, "SIGINT while the job waits", [queued()]).interrupt(Waiting(SIGINT)),
        run(SRUN, "SIGTERM while the job waits", [queued()]).interrupt(Waiting(SIGTERM)),
        run(SRUN, "SIGHUP while the job waits", [queued()]).interrupt(Waiting(SIGHUP)),
        run(SRUN, "SIGTERM while the command runs", [running()]).interrupt(Running(SIGTERM)),
        run(PTY, "SIGTERM while the command runs", [running()]).interrupt(Running(SIGTERM)),
        run(
            NOHUP_SRUN,
            "SIGHUP while the job waits",
            [queued(), queued(), queued(), running()],
        )
        .interrupt(Waiting(SIGHUP)),
        run(SRUN, "SIGTERM while a step runs", [running()])
            .env(IN_A_JOB)
            .interrupt(Running(SIGTERM)),
        run(PTY, "SIGHUP while a step runs", [running()])
            .env(IN_A_JOB)
            .interrupt(Running(SIGHUP)),
        run(ATTACH, "SIGTERM while the command runs", [running()]).interrupt(Running(SIGTERM)),
        run(SRUN, "SIGTERM while the epilog of a step runs", [running()])
            .env(IN_A_JOB)
            .hooks()
            .interrupt(Epilog(SIGTERM)),
        run(PTY, "SIGHUP while the epilog of a step runs", [running()])
            .env(IN_A_JOB)
            .hooks()
            .interrupt(Epilog(SIGHUP)),
        run(ATTACH, "SIGINT while the epilog runs", [running()])
            .hooks()
            .interrupt(Epilog(SIGINT)),
    ]
}

fn job(state: JobState, exit_code: i32) -> Answer {
    Ok(JobInfo {
        job_id: JOB,
        user: "alice".into(),
        uid: nix::unistd::geteuid().as_raw(),
        nodelist: "n[1-2]".into(),
        state: state.into(),
        exit_code,
        srun_step_dispatch: true,
        ..Default::default()
    })
}

fn without_nodes(state: JobState) -> Answer {
    job(state, 0).map(|job| JobInfo {
        nodelist: String::new(),
        ..job
    })
}

fn waiting(reason: &str) -> Answer {
    without_nodes(JobState::JobPending).map(|job| JobInfo {
        state_reason: reason.into(),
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
    if run.restarts {
        // Longer than one round of asking takes.
        capture.refuse_next_ends_of_job(5);
    }
    (0..run.refusals).for_each(|_| capture.push_run_step_busy("Requested nodes are busy"));
    let submitting = matches!(run.interrupt, Some(Interrupt::Submitting(_)));
    let submission = submitting.then(|| capture.hang_submit_job());
    let busy = matches!(run.interrupt, Some(Interrupt::Running(_)));
    let _never_ends = busy.then(|| capture.gate_next_run_step());
    let (agent, sessions) = mock_agent::spawn().await;
    capture.set_create_step_node_addr(agent.to_string());
    sessions.script_sessions(vec![match busy {
        true => ScriptedSession::Open,
        false => ScriptedSession::Exit(run.inner),
    }]);
    let dir = tempfile::tempdir().expect("a directory");
    let script = |name: &str, body: String| {
        let path = dir.path().join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("a script");
        let executable = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        std::fs::set_permissions(&path, executable).expect("executable");
        path
    };
    let pause = if busy { "sleep 1" } else { "" };
    let shell = script("shell", format!("{pause}\nexit {}", run.inner));

    let mut command = command(run.argv, controller);
    command.env("SHELL", &shell).envs(run.env.iter().copied());
    let hook_log = dir.path().join("hooks");
    if run.hooks {
        let note = |name| format!("echo \"$ {name} job=$SPUR_JOB_ID\" >> {hook_log:?}");
        let mut epilog = note("epilog");
        if matches!(run.interrupt, Some(Interrupt::Epilog(_))) {
            // Ten seconds, or until the directory of this run is gone.
            epilog += "\nfor i in $(seq 100); do [ -e \"$0\" ] || exit; sleep 0.1; done";
        }
        command.env("SPUR_PROLOG", script("prolog", note("prolog")));
        command.env("SPUR_EPILOG", script("epilog", epilog));
    }
    let mut process = command.stderr(Stdio::piped()).spawn().expect("a process");
    if let Some(interrupt) = run.interrupt {
        let pid = Pid::from_raw(process.id().expect("a pid") as i32);
        let has_terminal = [PTY, ATTACH].contains(&run.argv);
        let sessions = has_terminal.then_some(&sessions);
        while !reached(&interrupt, &capture, sessions, &hook_log) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        if run.unheard {
            drop(process.stderr.take());
        }
        nix::sys::signal::kill(pid, interrupt.signal()).expect("a running process");
        if let Some(submission) = submission {
            submission.notify_one();
        }
    }
    let output = process.wait_with_output().await.expect("the process ends");
    let stderr = String::from_utf8(output.stderr).expect("UTF-8");
    // Of an error only its first line: the rest has the headers of the reply, with the time.
    let said = |line: &&str| {
        let speakers = ["sbatch: ", "salloc: ", "srun: ", "Error: "];
        speakers.iter().any(|speaker| line.starts_with(speaker))
    };
    let lines = stderr.lines().filter(said).map(str::to_owned);
    let end = match output.status.signal() {
        Some(signal) => format!("killed by signal {signal}"),
        None => format!("exit {}", output.status.code().unwrap_or_default()),
    };
    let hooks = std::fs::read_to_string(hook_log).unwrap_or_default();
    let environments = sessions.session_envs().into_iter().map(|env| {
        let whose = match env.contains_key("HOME") {
            true => "the user's",
            false => "the job's",
        };
        format!("> InteractiveSession in {whose} environment")
    });
    let text = lines
        .chain(hooks.lines().map(str::to_owned))
        .chain(environments)
        .chain(requests(&capture))
        .map(|line| format!("    {line}\n"))
        .collect::<String>();
    let argv = run.argv.join(" ");
    let env: String = run.env.iter().map(|(k, v)| format!("{k}={v} ")).collect();
    format!("{env}{argv} | {}\n{text}    {end}\n", run.what)
}

/// `sessions` is for a command that runs in a terminal of its own.
fn reached(
    interrupt: &Interrupt,
    capture: &StepCapture,
    sessions: Option<&StreamCapture>,
    hook_log: &Path,
) -> bool {
    match (interrupt, sessions) {
        (Interrupt::Submitting(_), _) => capture.submit_job_calls() > 0,
        (Interrupt::Waiting(_), _) => capture.get_job_calls() > 1,
        (Interrupt::Running(_), Some(sessions)) => sessions.session_count() > 0,
        // A shell shows itself by nothing but the keepalive that starts with it.
        (Interrupt::Running(_), None) => {
            capture.run_step_calls() > 0 || !capture.keepalive_peers().is_empty()
        }
        (Interrupt::Epilog(_), _) => {
            let log = std::fs::read_to_string(hook_log);
            log.is_ok_and(|log| log.contains("epilog"))
        }
    }
}

/// What ended a job or a step, in the order of the kinds of request.
fn requests(capture: &StepCapture) -> Vec<String> {
    let cancels = capture.cancel_job_requests().into_iter().map(|cancel| {
        let (signal, user) = (cancel.signal, cancel.user);
        format!("> CancelJob signal={signal} user={user}")
    });
    let steps = capture.cancelled_step_calls().into_iter();
    let steps = steps.map(|step| format!("> CompleteJobStep step={step} cancelled"));
    let completions = capture.complete_job_calls().into_iter();
    let completions = completions
        .map(|(_, exit_code, user)| format!("> CompleteJob exit_code={exit_code} user={user}"));
    cancels.chain(steps).chain(completions).collect()
}

/// `argv` as a process that knows only `controller`: this test binary, running only [`child`].
fn command(argv: &[&str], controller: SocketAddr) -> tokio::process::Command {
    let this = std::env::current_exe().expect("a path");
    let mut command = tokio::process::Command::new("/bin/sh");
    let (nohup, argv) = match argv {
        ["nohup", argv @ ..] => ("trap '' HUP; ", argv),
        argv => ("", argv),
    };
    command
        .args(["-c", &format!("{nohup}exec \"$0\" \"$@\"")])
        .arg(this)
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
        .stdout(Stdio::null())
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
    crate::job_runtime::TEST_POLL_INTERVAL.set(std::time::Duration::from_millis(10));
    // Longer than any run waits, so a step is tried again only when its time is over.
    crate::srun::TEST_BUSY_STEP_DELAY.set(Some(Duration::from_secs(60)));
    // As `main` does.
    // SAFETY: the default action runs no code of ours.
    let _ = unsafe { nix::sys::signal::signal(Signal::SIGPIPE, SigHandler::SigDfl) };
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
