// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Reads an owner's groups in a short-lived child of this binary. A thread blocked in an NSS call
//! cannot be cancelled, but a process can be killed, so a hung directory costs one reaped child
//! per lookup instead of a thread stuck in the runtime's blocking pool.

use std::ffi::OsString;
use std::fmt;
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, Command};
use tokio::sync::Semaphore;
use tokio::time::Instant;

/// First argument of the child. Private: not a clap flag, so it never shows in `--help`.
const HELPER_MARKER: &str = "--owner-groups";

/// Exit code of a helper that ran and reported an error. Any other failing exit (a signal, a
/// panic, a loader error) means the lookup itself did not run properly.
pub(crate) const HELPER_FAILURE_EXIT: i32 = 1;

/// Bounds what a misbehaving child can make the controller buffer.
const OUTPUT_CAP: usize = 256 * 1024;
const STDERR_IN_ERROR_CHARS: usize = 512;

/// Children alive at once, so a burst of submits cannot fork without limit.
const MAX_CONCURRENT_LOOKUPS: usize = 32;
static LOOKUP_PERMITS: Semaphore = Semaphore::const_new(MAX_CONCURRENT_LOOKUPS);

/// How long to wait for a killed child to be reaped. A child stuck in an uninterruptible kernel
/// wait survives SIGKILL; past this it is abandoned (`kill_on_drop` leaves the reap to the runtime).
pub(crate) const REAP_GRACE: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LookupError {
    /// No answer within the bound, permit wait included.
    TimedOut,
    /// The lookup could not be run, or its answer could not be read.
    Unavailable(String),
    /// The child ran and reported a failure.
    Failed(String),
}

impl fmt::Display for LookupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TimedOut => f.write_str("the group lookup did not answer in time"),
            Self::Unavailable(text) | Self::Failed(text) => f.write_str(text),
        }
    }
}

/// Child side. `None` when `args` (without the program name) do not select helper mode, else
/// the text for stdout (`Ok`) or stderr (`Err`).
pub(crate) fn run_helper<I, L>(args: I, lookup: L) -> Option<Result<String, String>>
where
    I: IntoIterator<Item = OsString>,
    L: FnOnce(&str) -> Result<Vec<String>, String>,
{
    let mut args = args.into_iter();
    if args.next()? != HELPER_MARKER {
        return None;
    }
    Some(render_answer(args.next(), lookup))
}

fn render_answer<L>(user: Option<OsString>, lookup: L) -> Result<String, String>
where
    L: FnOnce(&str) -> Result<Vec<String>, String>,
{
    let user = user.ok_or("no user name given")?;
    let user = user.to_str().ok_or("the user name is not valid UTF-8")?;
    let groups = lookup(user)?;
    serde_json::to_string(&groups).map_err(|e| e.to_string())
}

/// The user travels as one argv element, never through a shell. `/proc/self/exe` is the running
/// binary even when an upgrade replaced the file on disk.
fn lookup_command(user: &str) -> Command {
    let mut command = Command::new("/proc/self/exe");
    command
        .arg(HELPER_MARKER)
        .arg(user)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    command
}

pub(crate) async fn lookup_owner_groups_in_child(
    user: String,
    bound: Duration,
) -> Result<Vec<String>, LookupError> {
    // Under `cargo test` `/proc/self/exe` is the test binary, not the controller, so the child
    // would not be the helper.
    if cfg!(test) {
        return Err(LookupError::Unavailable(
            "the child lookup is not available in tests".into(),
        ));
    }
    run_lookup(lookup_command(&user), &LOOKUP_PERMITS, bound).await
}

/// Like `lookup_owner_groups_in_child`, but in its own task: if the caller is dropped (a client
/// that hung up) the kill-and-reap of the child still completes.
pub(crate) async fn lookup_owner_groups_in_task(
    user: String,
    bound: Duration,
) -> Result<Vec<String>, LookupError> {
    tokio::spawn(lookup_owner_groups_in_child(user, bound))
        .await
        .unwrap_or_else(|e| Err(LookupError::Unavailable(e.to_string())))
}

/// `bound` covers the wait for a permit and the child's run.
async fn run_lookup(
    mut command: Command,
    permits: &Semaphore,
    bound: Duration,
) -> Result<Vec<String>, LookupError> {
    let deadline = Instant::now() + bound;
    let _permit = match tokio::time::timeout_at(deadline, permits.acquire()).await {
        Ok(Ok(permit)) => permit,
        Ok(Err(e)) => return Err(LookupError::Unavailable(e.to_string())),
        Err(_) => return Err(LookupError::TimedOut),
    };
    let child = command
        .spawn()
        .map_err(|e| LookupError::Unavailable(format!("could not start the group lookup: {e}")))?;
    let remaining = deadline.saturating_duration_since(Instant::now());
    collect_answer(child, remaining).await
}

/// Past `bound`, or on an oversized answer, the child is killed and reaped (for at most
/// `REAP_GRACE`) before this returns.
async fn collect_answer(child: Child, bound: Duration) -> Result<Vec<String>, LookupError> {
    collect_answer_capped(child, bound, OUTPUT_CAP).await
}

async fn collect_answer_capped(
    mut child: Child,
    bound: Duration,
    cap: usize,
) -> Result<Vec<String>, LookupError> {
    let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
        return Err(LookupError::Unavailable(
            "the group lookup has no output pipes".into(),
        ));
    };
    let finished = async {
        tokio::try_join!(read_capped(stdout, cap), read_capped(stderr, cap), async {
            child
                .wait()
                .await
                .map_err(|e| LookupError::Unavailable(e.to_string()))
        })
    };
    let (out, err, status) = match tokio::time::timeout(bound, finished).await {
        Ok(Ok(done)) => done,
        Ok(Err(error)) => {
            kill_and_reap(&mut child).await;
            return Err(error);
        }
        Err(_) => {
            kill_and_reap(&mut child).await;
            return Err(LookupError::TimedOut);
        }
    };
    if status.code() == Some(HELPER_FAILURE_EXIT) {
        let stderr = String::from_utf8_lossy(&err);
        let stderr: String = stderr.trim().chars().take(STDERR_IN_ERROR_CHARS).collect();
        return Err(LookupError::Failed(format!(
            "the group lookup failed: {stderr}"
        )));
    }
    if !status.success() {
        return Err(LookupError::Unavailable(format!(
            "the group lookup ended abnormally ({status})"
        )));
    }
    serde_json::from_slice::<Vec<String>>(&out).map_err(|e| {
        LookupError::Unavailable(format!("the group lookup gave an unreadable answer: {e}"))
    })
}

async fn kill_and_reap(child: &mut Child) {
    // `kill` waits for the exit, so within the grace no zombie outlives the call.
    let _ = tokio::time::timeout(REAP_GRACE, child.kill()).await;
}

async fn read_capped<R: AsyncRead + Unpin>(reader: R, cap: usize) -> Result<Vec<u8>, LookupError> {
    let mut buf = Vec::new();
    // One byte past the cap tells an answer of exactly `cap` from a larger one.
    let limit = u64::try_from(cap).unwrap_or(u64::MAX).saturating_add(1);
    // A read error leaves a partial buffer, which then fails to parse or is reported as stderr.
    let _ = reader.take(limit).read_to_end(&mut buf).await;
    if buf.len() > cap {
        // The same answer comes back on a retry, so this is not `Unavailable`.
        return Err(LookupError::Failed(
            "the group lookup answer is too large".into(),
        ));
    }
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shell(script: &str) -> Command {
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", script])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        command
    }

    const NOT_BOUNDED: Duration = Duration::from_secs(600);

    fn answer_of(
        command: Command,
        bound: Duration,
    ) -> impl std::future::Future<Output = Result<Vec<String>, LookupError>> {
        run_lookup(command, &LOOKUP_PERMITS, bound)
    }

    fn process_exists(pid: u32) -> bool {
        std::path::Path::new(&format!("/proc/{pid}")).exists()
    }

    #[tokio::test]
    async fn a_child_that_prints_a_json_array_gives_the_groups() {
        let answer = answer_of(shell(r#"echo '["ops","dev"]'"#), NOT_BOUNDED).await;
        assert_eq!(answer, Ok(vec!["ops".to_string(), "dev".to_string()]));
    }

    #[tokio::test]
    async fn a_child_with_the_helper_failure_exit_reports_its_stderr() {
        let script = format!("echo 'directory down' >&2; exit {HELPER_FAILURE_EXIT}");
        let answer = answer_of(shell(&script), NOT_BOUNDED).await;
        let Err(LookupError::Failed(text)) = answer else {
            panic!("expected a failure, got {answer:?}");
        };
        assert!(text.contains("directory down"), "{text}");
    }

    #[tokio::test]
    async fn any_other_failing_exit_is_unavailable() {
        for script in ["exit 3", "echo boom >&2; exit 101", "kill -9 $$"] {
            let answer = answer_of(shell(script), NOT_BOUNDED).await;
            assert!(
                matches!(answer, Err(LookupError::Unavailable(_))),
                "{script}: {answer:?}"
            );
        }
    }

    #[tokio::test]
    async fn output_that_is_not_a_json_array_of_strings_is_unavailable() {
        for script in ["echo hello", "echo '[1,2]'", "echo '{\"a\":1}'", "true"] {
            let answer = answer_of(shell(script), NOT_BOUNDED).await;
            assert!(
                matches!(answer, Err(LookupError::Unavailable(_))),
                "{script}: {answer:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_program_that_cannot_be_spawned_is_unavailable() {
        let command = Command::new("/nonexistent/spur-test-program");
        let answer = answer_of(command, NOT_BOUNDED).await;
        assert!(
            matches!(answer, Err(LookupError::Unavailable(_))),
            "{answer:?}"
        );
    }

    #[tokio::test]
    async fn a_child_that_overruns_the_bound_is_killed_and_reaped() {
        let child = shell("exec sleep 3600").spawn().expect("spawn sh");
        let pid = child.id().expect("a running child has a pid");
        assert!(process_exists(pid));

        let answer = collect_answer(child, Duration::ZERO).await;

        assert_eq!(answer, Err(LookupError::TimedOut));
        assert!(!process_exists(pid), "the child must be gone, not a zombie");
    }

    #[tokio::test]
    async fn an_oversized_answer_ends_the_child_at_once() {
        let child = shell("exec head -c 300000 /dev/zero")
            .spawn()
            .expect("spawn sh");
        let pid = child.id().expect("a running child has a pid");

        let answer = collect_answer(child, NOT_BOUNDED).await;

        assert_eq!(
            answer,
            Err(LookupError::Failed(
                "the group lookup answer is too large".into()
            ))
        );
        assert!(!process_exists(pid));
    }

    #[tokio::test]
    async fn no_permit_within_the_bound_times_out_before_anything_is_spawned() {
        let none = Semaphore::new(0);
        let command = Command::new("/nonexistent/spur-test-program");

        let answer = run_lookup(command, &none, Duration::ZERO).await;

        assert_eq!(answer, Err(LookupError::TimedOut));
    }

    #[tokio::test]
    async fn the_permit_is_returned_when_the_lookup_ends() {
        let one = Semaphore::new(1);
        let first = run_lookup(shell(r#"echo '[]'"#), &one, NOT_BOUNDED).await;
        let second = run_lookup(shell(r#"echo '[]'"#), &one, NOT_BOUNDED).await;
        assert_eq!((first, second), (Ok(Vec::new()), Ok(Vec::new())));
    }

    #[tokio::test]
    async fn the_lookup_command_passes_the_user_as_one_argument() {
        let command = lookup_command("a b; rm -rf /");
        let std_command = command.as_std();
        assert_eq!(std_command.get_program(), "/proc/self/exe");
        let args: Vec<_> = std_command.get_args().collect();
        assert_eq!(args, [HELPER_MARKER, "a b; rm -rf /"]);
    }

    fn args(items: &[&str]) -> Vec<OsString> {
        items.iter().map(OsString::from).collect()
    }

    #[test]
    fn the_helper_renders_what_the_parent_parses() {
        let rendered = run_helper(args(&[HELPER_MARKER, "amy"]), |user| {
            assert_eq!(user, "amy");
            Ok(vec!["ops".to_string(), "dev".to_string()])
        })
        .expect("helper mode")
        .expect("a lookup answer");
        assert_eq!(
            serde_json::from_str::<Vec<String>>(&rendered).expect("a JSON array of strings"),
            ["ops", "dev"]
        );
    }

    #[test]
    fn a_failed_lookup_is_the_helper_failure() {
        let outcome = run_helper(args(&[HELPER_MARKER, "amy"]), |_| {
            Err("no such user".to_string())
        });
        assert_eq!(outcome, Some(Err("no such user".to_string())));
    }

    #[test]
    fn the_helper_needs_the_marker_and_a_user() {
        let unused = |_: &str| -> Result<Vec<String>, String> { panic!("no lookup expected") };
        assert!(run_helper(args(&["--version"]), unused).is_none());
        assert!(run_helper(args(&[]), unused).is_none());
        assert!(matches!(
            run_helper(args(&[HELPER_MARKER]), unused),
            Some(Err(_))
        ));
    }
}
