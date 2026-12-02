// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The process a step's non-KILL/STOP/CONT signals are delivered to: the step's
//! task, which is the tracked process itself or the one child of its launcher.

use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::time::{Duration, Instant};

use nix::sys::signal::{self, Signal};
use nix::unistd::Pid;
use tracing::warn;

use crate::executor::{get_child_pids, pidfd_open};
use crate::stepd::process_start_ticks;

/// How long a signal waits for a launcher to fork its task before falling back
/// to the whole workload tree.
pub(crate) const TASK_RESOLVE_BUDGET: Duration = Duration::from_secs(2);

const RESOLVE_POLL: Duration = Duration::from_millis(5);

/// Bound on the enumerations `Leftovers::kill` repeats to reach members forked meanwhile.
const KILL_PASSES: usize = 8;

/// KILL, STOP and CONT must reach the whole workload: a task cannot be trusted
/// to forward them, and a stopped or killed task cannot forward anything.
pub(crate) fn routes_to_task(sig: Signal) -> bool {
    !matches!(sig, Signal::SIGKILL | Signal::SIGSTOP | Signal::SIGCONT)
}

pub(crate) struct TaskTarget {
    pid: i32,
    pidfd: Option<OwnedFd>,
    start_ticks: u64,
}

impl TaskTarget {
    /// Pins `pid` against reuse: the start time read before and after opening the
    /// pidfd must agree, and `still_expected` must hold once the pidfd is open.
    fn capture(pid: i32, still_expected: impl Fn() -> bool) -> Option<Self> {
        let before = start_ticks(pid)?;
        let pidfd = pidfd_open(pid).ok();
        if start_ticks(pid)? != before || !still_expected() {
            return None;
        }
        Some(Self {
            pid,
            pidfd,
            start_ticks: before,
        })
    }

    /// A task that is already gone is not an error.
    pub(crate) fn signal(&self, sig: Signal) -> io::Result<()> {
        let sent = match &self.pidfd {
            Some(pidfd) => send_through_pidfd(pidfd, sig),
            None => self.send_if_same_process(sig),
        };
        match sent {
            Err(error) if error.raw_os_error() == Some(libc::ESRCH) => Ok(()),
            Err(error) => {
                warn!(pid = self.pid, ?sig, %error, "signalling the step's task failed");
                Err(error)
            }
            Ok(()) => Ok(()),
        }
    }

    /// A target whose every delivery fails with something other than ESRCH.
    #[cfg(test)]
    pub(crate) fn unsignalable(pid: i32) -> Self {
        let not_a_pidfd = std::fs::File::open("/dev/null").expect("open /dev/null");
        Self {
            pid,
            pidfd: Some(not_a_pidfd.into()),
            start_ticks: 0,
        }
    }

    /// Without a pidfd, a start time that no longer matches means the pid was
    /// reused.
    fn send_if_same_process(&self, sig: Signal) -> io::Result<()> {
        if start_ticks(self.pid) != Some(self.start_ticks) {
            return Ok(());
        }
        signal::kill(Pid::from_raw(self.pid), sig).map_err(io::Error::from)
    }
}

/// What a workload's process group held when its leader exited, pinned so that
/// killing it later cannot hit a process that merely reused a pid.
pub(crate) struct Leftovers {
    pgid: i32,
    members: Vec<TaskTarget>,
}

impl Leftovers {
    /// Must be called while the leader is still unreaped: a zombie leader keeps
    /// the group id from being reused. A leader that does not lead a group, or
    /// leads the supervisor's own, leaves nothing to capture.
    pub(crate) fn capture(leader: i32) -> Self {
        let own_group = unsafe { libc::getpgrp() };
        let members = if leader == own_group || leader == std::process::id() as i32 {
            Vec::new()
        } else {
            crate::executor::process_group_members(leader)
                .into_iter()
                .filter(|member| *member != leader)
                .filter_map(|member| {
                    TaskTarget::capture(member, || {
                        crate::executor::process_group_of(member) == Some(leader)
                    })
                })
                .collect()
        };
        Self {
            pgid: leader,
            members,
        }
    }

    /// SIGKILLs the group's members, each through its own pin and never by group
    /// number: once the last member is gone the id may belong to an unrelated group.
    ///
    /// A process found in the group at kill time is accepted only if a previously
    /// pinned member is still alive and still in the group after the new one was
    /// pinned. A group id is not reused while any member is in it, so that member
    /// proves the id named this step's group throughout, and the new one was in it
    /// when pinned. Everything signalled is therefore a pinned process of the group.
    pub(crate) fn kill(&self) {
        let mut found = Vec::new();
        if !self.holder_alive(&found) {
            return;
        }
        self.pin_until_settled(&mut found, false);
        for member in self.members.iter().chain(&found) {
            let _ = member.signal(Signal::SIGKILL);
        }
        self.pin_until_settled(&mut found, true);
    }

    fn holder_alive(&self, found: &[TaskTarget]) -> bool {
        self.members.iter().chain(found).any(|member| {
            start_ticks(member.pid) == Some(member.start_ticks)
                && crate::executor::process_group_of(member.pid) == Some(self.pgid)
        })
    }

    /// Pins members that appeared since the capture until a pass finds none, at
    /// most `KILL_PASSES` times; `kill_new` kills each batch as it is pinned.
    fn pin_until_settled(&self, found: &mut Vec<TaskTarget>, kill_new: bool) {
        for _ in 0..KILL_PASSES {
            let fresh = self.pin_new_members(found);
            if fresh.is_empty() {
                return;
            }
            if kill_new {
                for member in &fresh {
                    let _ = member.signal(Signal::SIGKILL);
                }
            }
            found.extend(fresh);
        }
    }

    fn pin_new_members(&self, found: &[TaskTarget]) -> Vec<TaskTarget> {
        let fresh: Vec<TaskTarget> =
            crate::executor::processes_in_group(self.pgid)
                .into_iter()
                .filter(|pid| {
                    !self.members.iter().chain(found).any(|known| {
                        known.pid == *pid && start_ticks(*pid) == Some(known.start_ticks)
                    })
                })
                .filter_map(|pid| {
                    TaskTarget::capture(pid, || {
                        crate::executor::process_group_of(pid) == Some(self.pgid)
                    })
                })
                .collect();
        if fresh.is_empty() || !self.holder_alive(found) {
            return Vec::new();
        }
        fresh
    }
}

fn start_ticks(pid: i32) -> Option<u64> {
    process_start_ticks(u32::try_from(pid).ok()?).ok()
}

fn send_through_pidfd(pidfd: &OwnedFd, sig: Signal) -> io::Result<()> {
    let sent = unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            pidfd.as_raw_fd(),
            sig as libc::c_int,
            std::ptr::null::<libc::siginfo_t>(),
            0u32,
        )
    };
    match sent {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

pub(crate) enum TaskResolution {
    Found(TaskTarget),
    LauncherGone,
    NotYet,
}

/// The supervisor's own child cannot be reused while it is unreaped, so only a
/// process that is gone can fail to be captured.
pub(crate) fn workload_target(pid: i32) -> TaskResolution {
    match TaskTarget::capture(pid, || true) {
        Some(target) => TaskResolution::Found(target),
        None => TaskResolution::LauncherGone,
    }
}

/// Finds the one child of a launcher, waiting up to `budget` for it to appear.
/// `launcher_ticks`, read while the launcher was known to be unreaped, pins it:
/// once its pid is reused, the children listed under it are someone else's.
pub(crate) async fn resolve_launcher_child(
    launcher: i32,
    launcher_ticks: u64,
    budget: Duration,
) -> TaskResolution {
    let deadline = Instant::now() + budget;
    loop {
        if let Some(resolution) = try_launcher_child(launcher, launcher_ticks) {
            return resolution;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return TaskResolution::NotYet;
        }
        tokio::time::sleep(left.min(RESOLVE_POLL)).await;
    }
}

fn try_launcher_child(launcher: i32, launcher_ticks: u64) -> Option<TaskResolution> {
    let is_launcher = || start_ticks(launcher) == Some(launcher_ticks);
    if !is_launcher() {
        return Some(TaskResolution::LauncherGone);
    }
    if let [child] = get_child_pids(launcher)[..] {
        let target = TaskTarget::capture(child, || {
            is_launcher() && get_child_pids(launcher).contains(&child)
        });
        return target.map(TaskResolution::Found);
    }
    is_gone_or_zombie(launcher).then_some(TaskResolution::LauncherGone)
}

fn is_gone_or_zombie(pid: i32) -> bool {
    let state = std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|stat| stat.rsplit_once(')')?.1.trim_start().chars().next());
    matches!(state, None | Some('Z' | 'X'))
}

/// Forked process trees that record every signal they catch, standing in for a
/// namespace launcher, its task and the task's descendants.
#[cfg(test)]
pub(crate) mod tree {
    use std::os::fd::{FromRawFd, OwnedFd};
    use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

    use libc::c_int;

    static RECORD_FD: AtomicI32 = AtomicI32::new(-1);
    static LAUNCHER_PID: AtomicI32 = AtomicI32::new(0);
    static HELPER_ON_TERM: AtomicBool = AtomicBool::new(false);

    const READY: c_int = 0;
    const CAUGHT: [c_int; 5] = [
        libc::SIGTERM,
        libc::SIGUSR1,
        libc::SIGUSR2,
        libc::SIGHUP,
        libc::SIGWINCH,
    ];
    /// Delivered after every signal under test: a lower-numbered signal pending
    /// on the same process is handled first, so seeing this one recorded means
    /// the earlier ones have been.
    const BARRIER: c_int = libc::SIGWINCH;

    fn append_record(first: i32, second: i32) {
        let entry = [first, second];
        unsafe {
            libc::write(RECORD_FD.load(Ordering::Relaxed), entry.as_ptr().cast(), 8);
        }
    }

    extern "C" fn record(sig: c_int) {
        append_record(unsafe { libc::getpid() }, sig);
        let task_of_launcher = unsafe { libc::getppid() } == LAUNCHER_PID.load(Ordering::Relaxed);
        if sig == libc::SIGTERM && HELPER_ON_TERM.load(Ordering::Relaxed) && task_of_launcher {
            spawn_helper();
        }
    }

    /// The helper inherits the recording handlers and reports its birth as
    /// `(parent, -helper)`.
    fn spawn_helper() {
        match unsafe { libc::fork() } {
            0 => unsafe {
                let mut none: libc::sigset_t = std::mem::zeroed();
                libc::sigemptyset(&mut none);
                libc::sigprocmask(libc::SIG_SETMASK, &none, std::ptr::null_mut());
                pause_forever()
            },
            helper if helper > 0 => append_record(unsafe { libc::getpid() }, -helper),
            _ => {}
        }
    }

    unsafe fn pause_forever() -> ! {
        loop {
            libc::pause();
        }
    }

    #[derive(Clone, Copy)]
    pub(crate) struct Shape {
        gated: bool,
        forks_task: bool,
        grandchild: bool,
        helper_on_term: bool,
    }

    impl Shape {
        /// Launcher, task and grandchild, all there from the start.
        pub(crate) fn full() -> Self {
            Self {
                gated: false,
                forks_task: true,
                grandchild: true,
                helper_on_term: false,
            }
        }

        /// Launcher and task only.
        pub(crate) fn without_grandchild(self) -> Self {
            Self {
                grandchild: false,
                ..self
            }
        }

        /// The launcher forks its task only once `Tree::release` is called.
        pub(crate) fn gated(self) -> Self {
            Self {
                gated: true,
                ..self
            }
        }

        /// The launcher exits without ever forking.
        pub(crate) fn never_forks(self) -> Self {
            Self {
                forks_task: false,
                ..self
            }
        }

        /// The task's TERM handler starts a helper process.
        pub(crate) fn helper_on_term(self) -> Self {
            Self {
                helper_on_term: true,
                ..self
            }
        }
    }

    pub(crate) struct Tree {
        dir: tempfile::TempDir,
        pub(crate) launcher: i32,
        gate: OwnedFd,
    }

    impl Tree {
        /// Returns once the launcher has installed its handlers.
        pub(crate) fn spawn(shape: Shape) -> Self {
            let dir = tempfile::tempdir().expect("tempdir");
            let path = std::ffi::CString::new(
                dir.path()
                    .join("records")
                    .to_str()
                    .expect("utf-8 temp path"),
            )
            .expect("path");
            let record_fd = unsafe {
                libc::open(
                    path.as_ptr(),
                    libc::O_CREAT | libc::O_WRONLY | libc::O_APPEND | libc::O_CLOEXEC,
                    0o600,
                )
            };
            assert!(record_fd >= 0, "open the record file");
            let mut gate = [0 as c_int; 2];
            assert_eq!(
                unsafe { libc::pipe2(gate.as_mut_ptr(), libc::O_CLOEXEC) },
                0,
                "pipe"
            );
            let launcher = unsafe { libc::fork() };
            assert!(launcher >= 0, "fork the launcher");
            if launcher == 0 {
                unsafe { launcher_main(shape, record_fd, gate[0]) }
            }
            unsafe {
                libc::close(record_fd);
                libc::close(gate[0]);
                libc::setpgid(launcher, launcher);
            }
            let tree = Self {
                dir,
                launcher,
                gate: unsafe { OwnedFd::from_raw_fd(gate[1]) },
            };
            tree.wait_for(launcher, READY, 1);
            tree
        }

        pub(crate) fn release(&self) {
            let written = unsafe {
                libc::write(
                    std::os::fd::AsRawFd::as_raw_fd(&self.gate),
                    b"g".as_ptr().cast(),
                    1,
                )
            };
            assert_eq!(written, 1, "release the launcher");
        }

        pub(crate) fn recorded(&self) -> Vec<(i32, i32)> {
            let bytes = std::fs::read(self.dir.path().join("records")).unwrap_or_default();
            bytes
                .chunks_exact(8)
                .map(|entry| {
                    let first = i32::from_ne_bytes(entry[..4].try_into().expect("4 bytes"));
                    let second = i32::from_ne_bytes(entry[4..].try_into().expect("4 bytes"));
                    (first, second)
                })
                .collect()
        }

        pub(crate) fn count(&self, pid: i32, sig: c_int) -> usize {
            self.recorded().iter().filter(|e| **e == (pid, sig)).count()
        }

        pub(crate) fn wait_for(&self, pid: i32, sig: c_int, at_least: usize) {
            for _ in 0..1000 {
                if self.count(pid, sig) >= at_least {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            panic!(
                "pid {pid} never recorded signal {sig}: {:?}",
                self.recorded()
            );
        }

        /// Returns once everything signalled to `pid` so far has been handled.
        pub(crate) fn settle(&self, pid: i32) {
            let seen = self.count(pid, BARRIER);
            assert_eq!(unsafe { libc::kill(pid, BARRIER) }, 0, "barrier signal");
            self.wait_for(pid, BARRIER, seen + 1);
        }

        /// The helper a TERM handler started, as reported by its parent.
        pub(crate) fn helper_of(&self, parent: i32) -> i32 {
            for _ in 0..1000 {
                if let Some((_, born)) = self
                    .recorded()
                    .into_iter()
                    .find(|(pid, sig)| *pid == parent && *sig < 0)
                {
                    return -born;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            panic!("no helper was started by {parent}");
        }

        pub(crate) fn task(&self) -> i32 {
            only_child_of(self.launcher)
        }

        pub(crate) fn grandchild(&self) -> i32 {
            only_child_of(self.task())
        }
    }

    fn only_child_of(pid: i32) -> i32 {
        for _ in 0..1000 {
            let children = crate::executor::get_child_pids(pid);
            if let [child] = children[..] {
                return child;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        panic!("{pid} never had exactly one child");
    }

    impl Drop for Tree {
        fn drop(&mut self) {
            unsafe {
                libc::killpg(self.launcher, libc::SIGKILL);
                libc::waitpid(self.launcher, std::ptr::null_mut(), 0);
            }
        }
    }

    /// Runs in the forked launcher: only async-signal-safe calls.
    unsafe fn launcher_main(shape: Shape, record_fd: c_int, gate: c_int) -> ! {
        libc::setpgid(0, 0);
        RECORD_FD.store(record_fd, Ordering::Relaxed);
        LAUNCHER_PID.store(libc::getpid(), Ordering::Relaxed);
        HELPER_ON_TERM.store(shape.helper_on_term, Ordering::Relaxed);
        for sig in CAUGHT {
            libc::signal(sig, record as extern "C" fn(c_int) as usize);
        }
        append_record(libc::getpid(), READY);
        if shape.gated {
            let mut byte = 0u8;
            while libc::read(gate, (&mut byte as *mut u8).cast(), 1) < 0 {}
        }
        if !shape.forks_task {
            libc::_exit(0);
        }
        let task = libc::fork();
        if task == 0 {
            if shape.grandchild && libc::fork() == 0 {
                pause_forever();
            }
            pause_forever();
        }
        while libc::waitpid(task, std::ptr::null_mut(), 0) != task {}
        libc::_exit(0)
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use std::os::unix::process::CommandExt;

    use nix::sys::signal::Signal;

    use super::tree::{Shape, Tree};
    use super::*;
    use crate::executor::{deliver_signal, RunningJob, TrackedProcess};

    const TERM: i32 = libc::SIGTERM;
    const USR1: i32 = libc::SIGUSR1;

    fn forked(pid: i32) -> RunningJob {
        RunningJob::Forked {
            pid,
            _pidfd: None,
            reaped: false,
        }
    }

    fn fake_cgroup(dir: &Path, pids: &[i32]) {
        let procs: Vec<String> = pids.iter().map(i32::to_string).collect();
        std::fs::write(dir.join("cgroup.procs"), procs.join("\n")).expect("seed cgroup.procs");
    }

    fn state_of(pid: i32) -> Option<char> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        stat.rsplit_once(')')?.1.trim_start().chars().next()
    }

    fn await_state(pid: i32, want: &[Option<char>]) -> Option<char> {
        for _ in 0..400 {
            if want.contains(&state_of(pid)) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        state_of(pid)
    }

    async fn resolve_task_target(
        tracked_pid: i32,
        tracked: TrackedProcess,
        budget: Duration,
    ) -> TaskResolution {
        match tracked {
            TrackedProcess::Workload => workload_target(tracked_pid),
            TrackedProcess::Launcher => match start_ticks(tracked_pid) {
                Some(ticks) => resolve_launcher_child(tracked_pid, ticks, budget).await,
                None => TaskResolution::LauncherGone,
            },
        }
    }

    async fn resolve(tree: &Tree) -> TaskResolution {
        resolve_task_target(tree.launcher, TrackedProcess::Launcher, TASK_RESOLVE_BUDGET).await
    }

    fn found(resolution: TaskResolution) -> TaskTarget {
        match resolution {
            TaskResolution::Found(target) => target,
            TaskResolution::LauncherGone => panic!("expected Found, got LauncherGone"),
            TaskResolution::NotYet => panic!("expected Found, got NotYet"),
        }
    }

    fn send(
        tree: &Tree,
        cgroup: Option<&Path>,
        tracked: TrackedProcess,
        task: Option<&TaskResolution>,
        sig: Signal,
    ) {
        deliver_signal(cgroup, &forked(tree.launcher), tracked, task, sig).expect("deliver");
    }

    #[test]
    fn routes_to_task_matches_slurm() {
        for sig in [Signal::SIGKILL, Signal::SIGSTOP, Signal::SIGCONT] {
            assert!(!routes_to_task(sig), "{sig:?}");
        }
        for sig in [
            Signal::SIGTERM,
            Signal::SIGINT,
            Signal::SIGHUP,
            Signal::SIGQUIT,
            Signal::SIGUSR1,
            Signal::SIGUSR2,
            Signal::SIGALRM,
        ] {
            assert!(routes_to_task(sig), "{sig:?}");
        }
    }

    #[tokio::test]
    async fn workload_tracking_targets_the_tracked_pid() {
        let tree = Tree::spawn(Shape::full());

        let resolution = resolve_task_target(
            tree.launcher,
            TrackedProcess::Workload,
            std::time::Duration::ZERO,
        )
        .await;

        assert_eq!(found(resolution).pid, tree.launcher);
    }

    #[tokio::test]
    async fn term_reaches_the_task_not_its_child() {
        let tree = Tree::spawn(Shape::full());
        let (task, grandchild) = (tree.task(), tree.grandchild());
        let cgroup = tempfile::tempdir().expect("tempdir");
        fake_cgroup(cgroup.path(), &[tree.launcher, task, grandchild]);
        let resolution = resolve(&tree).await;
        assert_eq!(found_pid(&resolution), task);

        send(
            &tree,
            Some(cgroup.path()),
            TrackedProcess::Launcher,
            Some(&resolution),
            Signal::SIGTERM,
        );

        tree.wait_for(task, TERM, 1);
        tree.settle(grandchild);
        tree.settle(tree.launcher);
        assert_eq!(tree.count(task, TERM), 1);
        assert_eq!(tree.count(grandchild, TERM), 0);
        assert_eq!(tree.count(tree.launcher, TERM), 0);
        assert!(state_of(tree.launcher).is_some_and(|state| state != 'Z'));
    }

    fn found_pid(resolution: &TaskResolution) -> i32 {
        match resolution {
            TaskResolution::Found(target) => target.pid,
            _ => panic!("expected Found"),
        }
    }

    #[tokio::test]
    async fn a_workload_task_is_signalled_alone() {
        let tree = Tree::spawn(Shape::full().without_grandchild());
        let child = tree.task();
        let cgroup = tempfile::tempdir().expect("tempdir");
        fake_cgroup(cgroup.path(), &[tree.launcher, child]);
        let resolution = resolve_task_target(
            tree.launcher,
            TrackedProcess::Workload,
            std::time::Duration::ZERO,
        )
        .await;

        send(
            &tree,
            Some(cgroup.path()),
            TrackedProcess::Workload,
            Some(&resolution),
            Signal::SIGTERM,
        );

        tree.wait_for(tree.launcher, TERM, 1);
        tree.settle(child);
        assert_eq!(tree.count(child, TERM), 0);
        assert_eq!(tree.count(tree.launcher, TERM), 1);
    }

    #[tokio::test]
    async fn a_helper_started_by_the_handler_is_not_signalled() {
        let tree = Tree::spawn(Shape::full().without_grandchild().helper_on_term());
        let task = tree.task();
        let cgroup = tempfile::tempdir().expect("tempdir");
        fake_cgroup(cgroup.path(), &[tree.launcher, task]);
        let resolution = resolve(&tree).await;

        send(
            &tree,
            Some(cgroup.path()),
            TrackedProcess::Launcher,
            Some(&resolution),
            Signal::SIGTERM,
        );
        let helper = tree.helper_of(task);
        send(
            &tree,
            Some(cgroup.path()),
            TrackedProcess::Launcher,
            Some(&resolution),
            Signal::SIGUSR1,
        );

        tree.wait_for(task, USR1, 1);
        tree.settle(helper);
        assert_eq!(tree.count(helper, TERM), 0);
        assert_eq!(tree.count(helper, USR1), 0);
        assert_eq!(tree.count(task, TERM), 1);
    }

    #[tokio::test]
    async fn stop_and_cont_still_reach_the_whole_tree() {
        let tree = Tree::spawn(Shape::full());
        let (task, grandchild) = (tree.task(), tree.grandchild());
        let resolution = resolve(&tree).await;

        send(
            &tree,
            None,
            TrackedProcess::Launcher,
            Some(&resolution),
            Signal::SIGSTOP,
        );

        assert_eq!(await_state(task, &[Some('T')]), Some('T'));
        assert_eq!(await_state(grandchild, &[Some('T')]), Some('T'));
        assert_ne!(state_of(tree.launcher), Some('T'), "the launcher is spared");

        send(
            &tree,
            None,
            TrackedProcess::Launcher,
            Some(&resolution),
            Signal::SIGCONT,
        );

        for pid in [task, grandchild] {
            assert_ne!(await_state(pid, &[Some('S')]), Some('T'), "{pid} resumed");
        }
    }

    #[tokio::test]
    async fn launcher_exit_before_fork_makes_the_signal_a_no_op() {
        let tree = Tree::spawn(Shape::full().never_forks());
        let bystander = Tree::spawn(Shape::full());
        let cgroup = tempfile::tempdir().expect("tempdir");
        fake_cgroup(cgroup.path(), &[bystander.launcher, bystander.task()]);

        let resolution = resolve(&tree).await;

        assert!(matches!(resolution, TaskResolution::LauncherGone));
        send(
            &tree,
            Some(cgroup.path()),
            TrackedProcess::Launcher,
            Some(&resolution),
            Signal::SIGTERM,
        );
        bystander.settle(bystander.launcher);
        bystander.settle(bystander.task());
        assert_eq!(bystander.count(bystander.launcher, TERM), 0);
        assert_eq!(bystander.count(bystander.task(), TERM), 0);
    }

    #[tokio::test]
    async fn an_unresolved_task_falls_back_and_is_resolved_later() {
        let tree = Tree::spawn(Shape::full().without_grandchild().gated());

        let early = resolve_task_target(
            tree.launcher,
            TrackedProcess::Launcher,
            std::time::Duration::from_millis(20),
        )
        .await;

        assert!(matches!(early, TaskResolution::NotYet));
        send(
            &tree,
            None,
            TrackedProcess::Launcher,
            Some(&early),
            Signal::SIGUSR1,
        );
        tree.settle(tree.launcher);
        assert_eq!(tree.count(tree.launcher, USR1), 0, "the launcher is spared");

        tree.release();
        let task = tree.task();
        let later = resolve(&tree).await;
        assert_eq!(found_pid(&later), task);
        send(
            &tree,
            None,
            TrackedProcess::Launcher,
            Some(&later),
            Signal::SIGUSR1,
        );
        tree.wait_for(task, USR1, 1);
        tree.settle(tree.launcher);
        assert_eq!(tree.count(tree.launcher, USR1), 0);
    }

    #[test]
    fn a_reused_pid_is_not_signalled() {
        let tree = Tree::spawn(Shape::full().without_grandchild());
        let task = tree.task();
        let real_ticks = crate::stepd::process_start_ticks(task as u32).expect("start ticks");

        let stale = TaskTarget {
            pid: task,
            pidfd: None,
            start_ticks: real_ticks + 1,
        };
        stale
            .signal(Signal::SIGUSR1)
            .expect("a stale target is a no-op");
        tree.settle(task);
        assert_eq!(tree.count(task, USR1), 0);

        let current = TaskTarget {
            pid: task,
            pidfd: None,
            start_ticks: real_ticks,
        };
        current.signal(Signal::SIGUSR1).expect("signal the task");
        tree.wait_for(task, USR1, 1);
    }

    #[tokio::test]
    async fn a_launcher_whose_pid_was_reused_captures_nothing() {
        let tree = Tree::spawn(Shape::full());
        let _task = tree.task();
        let real_ticks = crate::stepd::process_start_ticks(tree.launcher as u32).expect("ticks");

        let resolution = resolve_launcher_child(
            tree.launcher,
            real_ticks + 1,
            std::time::Duration::from_millis(100),
        )
        .await;

        assert!(matches!(resolution, TaskResolution::LauncherGone));
    }

    #[tokio::test]
    async fn a_target_with_a_pidfd_reaches_its_process() {
        let tree = Tree::spawn(Shape::full().without_grandchild());
        let task = tree.task();
        let target = found(resolve(&tree).await);
        assert!(target.pidfd.is_some());

        target
            .signal(Signal::SIGUSR1)
            .expect("signal through the pidfd");

        tree.wait_for(task, USR1, 1);
    }

    #[tokio::test]
    async fn kill_still_reaches_everything() {
        let tree = Tree::spawn(Shape::full());
        let (task, grandchild) = (tree.task(), tree.grandchild());
        let resolution = resolve(&tree).await;

        send(
            &tree,
            None,
            TrackedProcess::Launcher,
            Some(&resolution),
            Signal::SIGKILL,
        );

        for pid in [tree.launcher, task, grandchild] {
            let state = await_state(pid, &[Some('Z'), None]);
            assert!(matches!(state, Some('Z') | None), "{pid}: {state:?}");
        }
    }

    struct Sleepers(Vec<std::process::Child>);

    impl Sleepers {
        /// A `sleep` in the group `pgid`, or in a new group it leads when `pgid` is 0.
        fn start(&mut self, pgid: i32) -> i32 {
            let child = std::process::Command::new("sleep")
                .arg("300")
                .process_group(pgid)
                .spawn()
                .expect("spawn sleep");
            let pid = child.id() as i32;
            self.0.push(child);
            pid
        }

        fn reap(&mut self, pid: i32) {
            let at = self.0.iter().position(|c| c.id() as i32 == pid);
            let mut child = self.0.remove(at.expect("a spawned sleep"));
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    impl Drop for Sleepers {
        fn drop(&mut self) {
            for child in &mut self.0 {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    #[test]
    fn a_member_forked_into_the_group_after_the_capture_is_killed() {
        let mut sleepers = Sleepers(Vec::new());
        let leader = sleepers.start(0);
        let captured = sleepers.start(leader);
        let leftovers = Leftovers::capture(leader);
        assert_eq!(leftovers.members.len(), 1);
        let late = sleepers.start(leader);

        leftovers.kill();

        for pid in [captured, late] {
            let state = await_state(pid, &[Some('Z'), None]);
            assert!(matches!(state, Some('Z') | None), "{pid}: {state:?}");
        }
    }

    #[test]
    fn no_member_is_signalled_once_every_captured_one_has_exited() {
        let mut sleepers = Sleepers(Vec::new());
        let leader = sleepers.start(0);
        let member = sleepers.start(leader);
        let mut leftovers = Leftovers::capture(leader);
        sleepers.reap(member);
        sleepers.reap(leader);
        let bystander = sleepers.start(0);
        leftovers.pgid = bystander;

        leftovers.kill();

        std::thread::sleep(std::time::Duration::from_millis(200));
        assert_eq!(state_of(bystander), Some('S'));
    }

    #[test]
    fn a_group_that_only_a_late_member_remains_in_is_left_alone() {
        let mut sleepers = Sleepers(Vec::new());
        let leader = sleepers.start(0);
        let member = sleepers.start(leader);
        let leftovers = Leftovers::capture(leader);
        sleepers.reap(member);
        let late = sleepers.start(leader);

        leftovers.kill();

        std::thread::sleep(std::time::Duration::from_millis(200));
        assert_eq!(state_of(late), Some('S'));
    }
}
