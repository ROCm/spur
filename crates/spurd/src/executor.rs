// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::collections::HashMap;
use std::ffi::{CString, OsStr};
use std::os::fd::{FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use anyhow::{bail, Context};
use nix::sys::signal::{self, SaFlags, SigAction, SigHandler, SigSet, Signal};
use nix::unistd::Pid;
use serde::{Deserialize, Serialize};
use tokio::process::Command;
use tracing::{debug, info, warn};

use spur_core::config::{CgroupConfig, CgroupLimits, MemlockLimit};
use spur_core::job::JobId;
use spur_spank::{SpankContext, SpankHandle, SpankHost};

use crate::device_cgroup;
use crate::scratch::{ScratchDir, ScratchOwner};
use crate::step_resources::StepLimits;
use crate::task_target::{routes_to_task, TaskResolution};

/// Typed launch errors so callers can distinguish a broken node from a job that
/// simply cannot run here.
pub enum LaunchError {
    PrologFailed(anyhow::Error),
    /// The node itself cannot host work: an I/O failure in spurd's own spool
    /// tree, so every subsequent job will fail identically.
    NodeFault(anyhow::Error),
    /// Raised after the workload was spawned, so the script may already have run.
    AfterSpawn(anyhow::Error),
    Other(anyhow::Error),
}

impl std::fmt::Display for LaunchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // `{:#}` renders the whole cause chain. Plain `{}` prints only the
        // outermost context, which would reduce a drain reason to "create job
        // spool dir" and drop the errno an operator needs to act on.
        match self {
            Self::PrologFailed(e) => write!(f, "prolog failed: {e:#}"),
            Self::NodeFault(e) => write!(f, "launch failed: {e:#}"),
            Self::AfterSpawn(e) | Self::Other(e) => write!(f, "{e:#}"),
        }
    }
}

impl LaunchError {
    pub fn workload_spawned(&self) -> bool {
        matches!(self, Self::AfterSpawn(_))
    }

    /// Reason for the agent to drain itself, or `None` when the controller owns
    /// the decision. A prolog failure drains too, but the controller does it,
    /// because only the controller can pair the drain with the hold that stops
    /// the job walking the cluster.
    pub fn drain_reason(&self) -> Option<String> {
        match self {
            Self::NodeFault(_) => Some(self.to_string()),
            Self::PrologFailed(_) | Self::AfterSpawn(_) | Self::Other(_) => None,
        }
    }
}

impl From<anyhow::Error> for LaunchError {
    fn from(e: anyhow::Error) -> Self {
        Self::Other(e)
    }
}

/// True when the error chain carries a real OS-level I/O failure that the node
/// itself is responsible for.
///
/// An exclusion list, mirroring Slurm's "all others drain the node" default: the
/// spool tree is root-owned and every path under it is built from the job id
/// alone, so a submission cannot steer the errno. Requiring a real
/// `raw_os_error` keeps a plain `anyhow!("...")` out, and `EDQUOT` stays
/// excluded as a property of a user on a shared filesystem, not of the node.
fn is_node_fault_io_error(err: &anyhow::Error) -> bool {
    err.chain()
        .filter_map(|cause| cause.downcast_ref::<std::io::Error>())
        .any(is_node_fault_errno)
}

fn is_node_fault_errno(err: &std::io::Error) -> bool {
    matches!(err.raw_os_error(), Some(errno) if errno != libc::EDQUOT)
}

/// True when `dir` lives under `owned_root`, as opposed to the world-writable
/// temp fallback [`create_job_spool_dir`] drops to on a non-root dev run. Only
/// the owned tree may condemn a node: `/tmp` exhaustion is something any single
/// job can cause, so draining on it would let one runaway job take the cluster
/// down node by node.
fn is_node_owned_spool(dir: &Path, owned_root: &Path) -> bool {
    dir.starts_with(owned_root)
}

/// Classify a failed write to a job's spool directory. An I/O failure under
/// `owned_root` (the node's own spool tree) condemns the node; anything else is
/// just this job's problem.
///
/// Only spool writes may reach this. Writes to the job's `work_dir` must not use
/// it: that path is user-controlled and frequently a shared mount, where one user
/// filling their quota would otherwise drain every node in turn.
pub(crate) fn classify_spool_error(
    dir: &Path,
    owned_root: &Path,
    err: anyhow::Error,
) -> LaunchError {
    if is_node_owned_spool(dir, owned_root) && is_node_fault_io_error(&err) {
        LaunchError::NodeFault(err)
    } else {
        LaunchError::Other(err)
    }
}

use crate::container::ContainerConfig;

/// Cgroup root for slurmd-managed jobs.
pub const CGROUP_ROOT: &str = "/sys/fs/cgroup/spur";

/// Node-local spool root for spurd's per-job scratch (job script, namespace
/// wrapper). Deliberately off the user's work_dir so these root-side writes
/// never hit an NFS root_squash mount. Mirrors Slurm's SlurmdSpoolDir.
const SPOOL_ROOT: &str = "/var/spool/spur";

pub fn job_spool_root() -> &'static Path {
    Path::new(SPOOL_ROOT)
}

/// Whoever else can write a directory root reads and then acts on can swap an entry
/// between root writing it and using it, so such a directory must be root's alone.
pub fn is_root_trusted_dir(owner_uid: u32, mode: u32) -> bool {
    owner_uid == 0 && mode & 0o022 == 0
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContainerLaunchConfig {
    pub config: ContainerConfig,
    pub rootfs: PathBuf,
    /// Where the launching agent put the entry script inside the container. An agent from
    /// before the script moved never sets it, and its supervisor reads `/tmp`.
    #[serde(default)]
    pub entry_script_dir: Option<String>,
}

impl ContainerLaunchConfig {
    pub fn new(config: ContainerConfig, rootfs: PathBuf) -> Self {
        Self {
            config,
            rootfs,
            entry_script_dir: Some(spur_core::container_mount::ENTRY_SCRIPT_DIR.to_string()),
        }
    }

    pub fn entry_script(&self, job_id: u32) -> String {
        let dir = self.entry_script_dir.as_deref().unwrap_or("/tmp");
        format!("{dir}/spur_job_{job_id}.sh")
    }
}

/// Everything an agent needs to launch a job process on this node.
///
/// Groups the resolved execution parameters that come from multiple sources
/// (JobSpec, scheduler allocation, agent config) into a single value.
/// How the job's I/O is connected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum LaunchIo {
    /// Traditional file-based stdout/stderr capture.
    #[default]
    File,
    /// PTY-backed: stdout/stderr/stdin all go through a pseudo-terminal.
    /// The master fd is returned in `LaunchResult::pty_master`.
    Pty,
}

pub struct JobLaunchConfig {
    pub job_id: JobId,
    pub run_attempt: u32,
    /// Step whose processes this launch owns; its cgroup is a child of the job's.
    pub step_id: spur_core::step::StepId,
    pub script: String,
    pub work_dir: String,
    /// Needed to expand `%x`/`%u`/`%N`/`%a`/`%A` in output paths as the controller does.
    pub name: String,
    pub user: String,
    pub node: String,
    pub array_job_id: Option<JobId>,
    pub array_task_id: Option<u32>,
    pub environment: HashMap<String, String>,
    pub stdout_path: String,
    pub stderr_path: String,
    pub stdin_path: String,
    pub cpus: u32,
    pub memory_mb: u64,
    /// The node's schedulable memory, applied as the job's cgroup ceiling only
    /// when `memory_mb` is 0 (no request of its own); 0 = no ceiling known.
    pub memory_ceiling_mb: u64,
    pub devices: spur_devices::DeviceSelection,
    pub cpu_ids: Vec<u32>,
    pub open_mode: Option<String>,
    pub uid: u32,
    pub gid: u32,
    pub container: Option<ContainerLaunchConfig>,
    pub prolog_script: Option<String>,
    /// TaskProlog script, run as the job user inside the step cgroup before the
    /// workload — distinct from the node `prolog_script` (root, outside cgroups).
    pub task_prolog_script: Option<String>,
    /// TaskEpilog script. The supervisor runs it on normal teardown; `launch_job`
    /// uses it only to pair the epilog when TaskProlog ran but the launch then failed.
    pub task_epilog_script: Option<String>,
    pub partition: String,
    pub nodelist: String,
    pub mpi: String,
    /// Registry-based device injection plan for host (non-container) jobs.
    pub host_device_plan: Option<spur_devices::inject::HostInjectionPlan>,
    /// RDMA nodes the node hands out by allocation, withheld from the job
    /// unless allocated to it (see `device_cgroup::JobDevices`).
    pub gated_rdma: Vec<String>,
    /// RLIMIT_MEMLOCK to apply before exec (while still privileged).
    pub memlock: MemlockLimit,
    /// cgroup-v2 enforcement settings from `[cgroup]`.
    pub cgroup: CgroupConfig,
    /// I/O mode for the job.
    pub io_mode: LaunchIo,
    /// Direct multi-rank PMIx launch via a wrapper script (batch `--mpi=pmix`).
    pub pmix_multi_task: bool,
    /// The launch command enters a running job's namespaces itself, so wrapping
    /// it in a fresh one here would land the work in the wrong place.
    pub joins_parent_namespaces: bool,
    /// Holds a companion node's slice of an allocation and runs no user code.
    /// Isolating it would make it PID 1 of a namespace, where the kernel drops
    /// unhandled signals and nothing can then tear it down.
    pub allocation_holder: bool,
    /// What a numbered step narrows the job's limits to; empty for any other launch.
    pub step_limits: StepLimits,
}

pub struct LaunchResult {
    pub job: RunningJob,
    pub stdout_path: String,
    pub stderr_path: String,
    /// Master fd of the PTY (only set when `io_mode == LaunchIo::Pty`).
    pub pty_master: Option<OwnedFd>,
    /// The job's cgroup, released to the caller now that the launch succeeded.
    /// The caller owns its removal from here on.
    pub cgroup_path: Option<PathBuf>,
    /// The task environment after TaskProlog's `export`/`unset`, so the supervisor
    /// can run TaskEpilog with the same environment the workload saw.
    pub task_environment: HashMap<String, String>,
}

/// Owns the resolved fds for a job's stdio, built once and consumed by both
/// the container (raw fork) and non-container (tokio::Command) spawn paths.
enum JobIo {
    File {
        stdin: Option<OwnedFd>,
        stdout: OwnedFd,
        stderr: OwnedFd,
    },
    Pty {
        master: OwnedFd,
        slave: OwnedFd,
    },
}

/// `Copy` snapshot of raw fds from a `JobIo`, safe to move into a `pre_exec`
/// closure or use in a raw-fork child. The parent retains ownership of the
/// underlying `OwnedFd`s so they stay valid through the fork boundary.
#[derive(Clone, Copy)]
pub(crate) enum JobIoRaw {
    File {
        stdin: Option<RawFd>,
        stdout: RawFd,
        stderr: RawFd,
    },
    Pty {
        master: RawFd,
        slave: RawFd,
    },
}

impl JobIo {
    fn raw(&self) -> JobIoRaw {
        match self {
            JobIo::File {
                stdin,
                stdout,
                stderr,
            } => JobIoRaw::File {
                stdin: stdin.as_ref().map(|fd| fd.as_raw_fd()),
                stdout: stdout.as_raw_fd(),
                stderr: stderr.as_raw_fd(),
            },
            JobIo::Pty { master, slave } => JobIoRaw::Pty {
                master: master.as_raw_fd(),
                slave: slave.as_raw_fd(),
            },
        }
    }

    /// Parent-side: extract the PTY master fd, dropping everything else.
    fn into_master(self) -> Option<OwnedFd> {
        match self {
            JobIo::Pty { master, .. } => Some(master),
            JobIo::File { .. } => None,
        }
    }

    /// Write `bytes` (a TaskProlog `print`) before the workload, returning the count
    /// written. PTY mode truncates instead of blocking when the terminal buffer fills.
    fn write_prefix(&self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.is_empty() {
            return Ok(0);
        }
        match self {
            JobIo::File { stdout, .. } => write_fd_all(stdout.as_raw_fd(), bytes),
            JobIo::Pty { slave, .. } => write_fd_nonblocking(slave.as_raw_fd(), bytes),
        }
    }
}

fn write_fd_all(fd: RawFd, bytes: &[u8]) -> std::io::Result<usize> {
    let mut off = 0;
    while off < bytes.len() {
        let n = unsafe {
            libc::write(
                fd,
                bytes[off..].as_ptr() as *const libc::c_void,
                bytes.len() - off,
            )
        };
        if n < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if n == 0 {
            break;
        }
        off += n as usize;
    }
    Ok(off)
}

/// Non-blocking write to a PTY slave that restores the fd's flags so the forked
/// child still inherits a blocking terminal. Stops at the first `WouldBlock` (buffer
/// full, no reader yet) so it can never stall the launch.
fn write_fd_nonblocking(fd: RawFd, bytes: &[u8]) -> std::io::Result<usize> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(std::io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let mut off = 0;
    let outcome = loop {
        if off >= bytes.len() {
            break Ok(off);
        }
        let n = unsafe {
            libc::write(
                fd,
                bytes[off..].as_ptr() as *const libc::c_void,
                bytes.len() - off,
            )
        };
        if n < 0 {
            let err = std::io::Error::last_os_error();
            match err.kind() {
                std::io::ErrorKind::Interrupted => continue,
                std::io::ErrorKind::WouldBlock => break Ok(off),
                _ => break Err(err),
            }
        }
        if n == 0 {
            break Ok(off);
        }
        off += n as usize;
    };
    // Restore the original flags even on error so the child's terminal stays blocking.
    unsafe {
        libc::fcntl(fd, libc::F_SETFL, flags);
    }
    outcome
}

impl JobIoRaw {
    /// Wire this job's stdio into the current process.
    ///
    /// For File mode: dup2 stdin/stdout/stderr from the opened files.
    /// For PTY mode: setsid + TIOCSCTTY + dup2 slave + close master.
    ///
    /// # Safety
    /// Must only be called in a child process (post-fork or inside pre_exec).
    /// All operations are async-signal-safe.
    pub(crate) unsafe fn wire(self) -> std::io::Result<()> {
        match self {
            JobIoRaw::File {
                stdin,
                stdout,
                stderr,
            } => {
                if let Some(fd) = stdin {
                    crate::pty::checked_dup2(fd, libc::STDIN_FILENO)?;
                    if fd > 2 {
                        libc::close(fd);
                    }
                }
                crate::pty::checked_dup2(stdout, libc::STDOUT_FILENO)?;
                if stdout > 2 {
                    libc::close(stdout);
                }
                crate::pty::checked_dup2(stderr, libc::STDERR_FILENO)?;
                if stderr > 2 && stderr != stdout {
                    libc::close(stderr);
                }
                Ok(())
            }
            JobIoRaw::Pty { master, slave } => crate::pty::pty_pre_exec(slave, master),
        }
    }

    /// Wire stdin only (stdout/stderr stay as inherited pipe fds).
    ///
    /// Used for batch `--mpi=pmix` multi-rank wrappers: Open MPI's PMIx client
    /// initializes correctly when stdout is a pipe (srun parity) but falls back
    /// to singleton worlds when stdout is dup2'd to a regular file.
    ///
    /// # Safety
    /// Same constraints as [`Self::wire`].
    pub(crate) unsafe fn wire_stdin_only(self) -> std::io::Result<()> {
        match self {
            JobIoRaw::File { stdin, .. } => {
                if let Some(fd) = stdin {
                    crate::pty::checked_dup2(fd, libc::STDIN_FILENO)?;
                    if fd > 2 {
                        libc::close(fd);
                    }
                }
                Ok(())
            }
            JobIoRaw::Pty { .. } => self.wire(),
        }
    }
}

/// A running job process — either a tokio-managed child or a raw-forked container.
pub enum RunningJob {
    /// Non-container jobs managed by tokio::process::Child.
    Managed { child: tokio::process::Child },
    /// Container jobs: raw fork with optional pidfd for PID-recycling safety.
    Forked {
        pid: i32,
        /// Holds a kernel reference preventing PID recycling. None on kernels < 5.3.
        _pidfd: Option<OwnedFd>,
        reaped: bool,
    },
    /// Allocation registered without a batch process (standalone srun).
    AllocationOnly,
}

/// What the process a launch tracks is, relative to the user's workload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TrackedProcess {
    /// The workload itself (or the shell that runs it).
    #[default]
    Workload,
    /// A namespace launcher (`unshare`, `nsenter`, a container's waiting parent)
    /// that forks the workload and relays its exit status. It dies on signals it
    /// has no handler for, which ends the step while the workload still runs.
    Launcher,
}

/// What [`RunningJob::peek_exit`] found.
pub(crate) enum ExitPeek {
    Running,
    /// Exited and still unreaped.
    Exited(i32),
    /// No live pid to ask about, or the kernel would not say.
    Unknown,
}

impl TrackedProcess {
    /// KILL and CONT reach the launcher: `nsenter` mirrors its child's stop and
    /// resumes it only once continued itself. STOP must not, or an `nsenter`
    /// mid-mirror stops a second time and never wakes. All else would kill it.
    fn spares_launcher(self, sig: Signal) -> bool {
        self == Self::Launcher && !matches!(sig, Signal::SIGKILL | Signal::SIGCONT)
    }

    /// Whether `sig` must be delivered through the launcher's descendants rather
    /// than the tracked process's group, which would take the launcher with it.
    pub(crate) fn behind_launcher(self, sig: Signal) -> bool {
        self == Self::Launcher && sig != Signal::SIGKILL
    }

    /// Decided from the launch alone so a supervisor reading a persisted launch
    /// spec reaches the same answer as the launch that produced the process.
    pub fn of_launch(cfg: &JobLaunchConfig, is_root: bool) -> Self {
        // A container fork-waits in its parent whether or not spurd is root. A
        // joined step's script `exec`s `nsenter`, and every job a step can join
        // has a pid namespace, so `nsenter` forks and waits.
        let launcher = cfg.container.is_some()
            || cfg.joins_parent_namespaces
            || would_use_namespaces(cfg, is_root);
        match launcher {
            true => Self::Launcher,
            false => Self::Workload,
        }
    }
}

/// Split a finished process's wait status into (exit_code, signal).
/// Slurm parity: WIFEXITED -> (code, 0); WIFSIGNALED -> (0, sig).
pub fn decode_wait_status(status: nix::sys::wait::WaitStatus) -> (i32, i32) {
    match status {
        nix::sys::wait::WaitStatus::Exited(_, code) => (code, 0),
        nix::sys::wait::WaitStatus::Signaled(_, sig, _) => (0, sig as i32),
        _ => (-1, 0), // unreachable from try_wait (only Exited/Signaled reach here); -1 = shouldn't-happen sentinel
    }
}

/// Set RLIMIT_MEMLOCK in the current process. Best-effort: a non-root spurd
/// cannot raise the hard limit beyond what it inherited.
pub(crate) fn apply_memlock(limit: MemlockLimit) {
    let v = match limit {
        MemlockLimit::Inherit => return,
        MemlockLimit::Unlimited => libc::RLIM_INFINITY,
        MemlockLimit::Bytes(n) => n as libc::rlim_t,
    };
    let rl = libc::rlimit {
        rlim_cur: v,
        rlim_max: v,
    };
    if unsafe { libc::setrlimit(libc::RLIMIT_MEMLOCK, &rl) } == 0 {
        return;
    }
    // Non-root cannot raise hard limit. Fall back: raise soft to current hard.
    let mut current = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    if unsafe { libc::getrlimit(libc::RLIMIT_MEMLOCK, &mut current) } == 0 {
        let fallback = libc::rlimit {
            rlim_cur: current.rlim_max,
            rlim_max: current.rlim_max,
        };
        unsafe { libc::setrlimit(libc::RLIMIT_MEMLOCK, &fallback) };
    }
}

pub(crate) fn pidfd_open(pid: i32) -> std::io::Result<OwnedFd> {
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) } as RawFd;
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

impl RunningJob {
    #[cfg(test)]
    pub fn managed(child: tokio::process::Child) -> Self {
        Self::Managed { child }
    }

    pub fn pid(&self) -> Option<u32> {
        match self {
            RunningJob::Managed { child, .. } => child.id(),
            RunningJob::Forked { pid, .. } => Some(*pid as u32),
            RunningJob::AllocationOnly => None,
        }
    }

    pub fn is_allocation_only(&self) -> bool {
        matches!(self, RunningJob::AllocationOnly)
    }

    /// Non-blocking check for process exit. Returns (exit_code, signal) if done.
    pub fn try_wait(&mut self) -> anyhow::Result<Option<(i32, i32)>> {
        match self {
            RunningJob::Managed { child, .. } => match child.try_wait() {
                Ok(Some(status)) => {
                    use std::os::unix::process::ExitStatusExt;
                    Ok(Some((
                        status.code().unwrap_or(0),
                        status.signal().unwrap_or(0),
                    )))
                }
                Ok(None) => Ok(None),
                Err(e) => Err(e.into()),
            },
            RunningJob::Forked { pid, reaped, .. } => {
                if *reaped {
                    return Ok(None);
                }
                match nix::sys::wait::waitpid(
                    Pid::from_raw(*pid),
                    Some(nix::sys::wait::WaitPidFlag::WNOHANG),
                ) {
                    Ok(nix::sys::wait::WaitStatus::StillAlive) => Ok(None),
                    Ok(status @ nix::sys::wait::WaitStatus::Exited(_, _))
                    | Ok(status @ nix::sys::wait::WaitStatus::Signaled(_, _, _)) => {
                        *reaped = true;
                        Ok(Some(decode_wait_status(status)))
                    }
                    Ok(_) => Ok(None),
                    Err(e) => Err(e.into()),
                }
            }
            RunningJob::AllocationOnly => Ok(None),
        }
    }

    /// Send a signal to the running process.
    ///
    /// Managed jobs are spawned as their own process-group leader, so we signal
    /// the whole group (negative pid) to reach the batch shell and its children
    /// (e.g. an inner `sleep`), not just the tracked process.
    /// For container (Forked) jobs, signals the entire process subtree
    /// since the tracked PID is the intermediate parent and the actual
    /// workload runs as a grandchild inside a PID namespace.
    pub fn kill_signal(&self, sig: Signal) -> anyhow::Result<()> {
        match self {
            RunningJob::Managed { child, .. } => {
                if let Some(pid) = child.id() {
                    // Negative pid = the job's process group.
                    signal::kill(Pid::from_raw(-(pid as i32)), sig)?;
                }
                Ok(())
            }
            RunningJob::Forked { pid, reaped, .. } => {
                if *reaped {
                    return Ok(());
                }
                kill_process_tree(*pid, sig);
                Ok(())
            }
            RunningJob::AllocationOnly => Ok(()),
        }
    }

    /// The tracked pid while it can still be signalled.
    pub(crate) fn live_pid(&self) -> Option<i32> {
        match self {
            RunningJob::Managed { child } => child.id().map(|pid| pid as i32),
            RunningJob::Forked { pid, reaped, .. } => (!*reaped).then_some(*pid),
            RunningJob::AllocationOnly => None,
        }
    }

    /// Whether the tracked process has exited, without reaping it: an exited one
    /// stays a zombie that still holds its pid and process group.
    pub(crate) fn peek_exit(&self) -> ExitPeek {
        use nix::sys::wait::{waitid, Id, WaitPidFlag, WaitStatus};
        let Some(pid) = self.live_pid() else {
            return ExitPeek::Unknown;
        };
        let flags = WaitPidFlag::WEXITED | WaitPidFlag::WNOHANG | WaitPidFlag::WNOWAIT;
        match waitid(Id::Pid(Pid::from_raw(pid)), flags) {
            Ok(WaitStatus::StillAlive) => ExitPeek::Running,
            Ok(_) => ExitPeek::Exited(pid),
            Err(_) => ExitPeek::Unknown,
        }
    }

    /// Signal the user's workload. Behind a launcher this reaches every
    /// descendant of it, and the launcher itself only for the signals it must
    /// get; otherwise it is [`Self::kill_signal`].
    pub fn signal_workload(&self, sig: Signal, tracked: TrackedProcess) -> anyhow::Result<()> {
        if !tracked.behind_launcher(sig) {
            return self.kill_signal(sig);
        }
        if let Some(pid) = self.live_pid() {
            signal_launcher_tree(pid, tracked, sig);
        }
        Ok(())
    }
}

/// Launch a job script on this node.
///
/// If `container` is `Some`, the job runs inside a container via explicit
/// `fork()` + `container_init()` (namespace, mounts, pivot_root, priv drop).
/// Otherwise, it uses the standard `tokio::Command` path with optional
/// `build_namespace_wrapper()` for non-container namespace isolation.
pub async fn launch_job(
    cfg: &JobLaunchConfig,
    spank: Option<&SpankHost>,
) -> Result<LaunchResult, LaunchError> {
    // Run prolog before anything else
    if let Some(ref prolog) = cfg.prolog_script {
        spur_core::hooks::run_hook(prolog, &prolog_context(cfg))
            .await
            .map_err(LaunchError::PrologFailed)?;
    }

    spawn_job_process(cfg, spank).await
}

fn prolog_context(cfg: &JobLaunchConfig) -> spur_core::hooks::HookContext {
    spur_core::hooks::HookContext {
        job_id: cfg.job_id,
        work_dir: cfg.work_dir.clone(),
        uid: cfg.uid,
        gid: cfg.gid,
        partition: cfg.partition.clone(),
        nodelist: cfg.nodelist.clone(),
        script_context: "prolog_slurmd".into(),
        gpu_devices: cfg.devices.gpus().to_vec(),
        cpus: cfg.cpus,
        memory_mb: cfg.memory_mb,
        device_env: Default::default(),
    }
}

/// Merge the host plan's env. Behind a device filter the GPU runtimes can open
/// only the launch's own GPUs and number them from 0, so the selectors follow.
/// A step with GPUs of its own runs under its own filter or not at all; any
/// other launch, a container included, is fenced by its job's filter.
/// Only the plan's values hold node-wide ids: an inherited selector is the
/// user's, or the fenced batch job's and so already local.
fn apply_host_device_env(
    env: &mut HashMap<String, String>,
    cfg: &JobLaunchConfig,
    job_has_device_filter: bool,
) {
    let Some(plan) = &cfg.host_device_plan else {
        return;
    };
    let mut plan_env = plan.env.clone();
    if cfg.step_limits.gpus.is_some() || job_has_device_filter {
        spur_core::task_launch::localize_gpu_selectors(&mut plan_env, &plan.gpu_ids);
    }
    env.extend(plan_env);
}

/// A typed step runs under its own CPUs, not the whole job's; untyped steps
/// and the batch step keep the job's count.
fn thread_count(cpus: u32, step_limits: &StepLimits) -> u32 {
    step_limits.cpus.unwrap_or(cpus)
}

async fn spawn_job_process(
    cfg: &JobLaunchConfig,
    spank: Option<&SpankHost>,
) -> Result<LaunchResult, LaunchError> {
    let JobLaunchConfig {
        job_id,
        run_attempt,
        ref script,
        ref work_dir,
        ref environment,
        ref stdout_path,
        ref stdin_path,
        cpus,
        memory_mb,
        memory_ceiling_mb,
        devices: _,
        ref cpu_ids,
        ref open_mode,
        uid,
        gid,
        ref container,
        ..
    } = *cfg;
    info!(job_id, work_dir, "launching job");

    // Set up cgroup for isolation
    let devices = device_cgroup::JobDevices {
        allocated: allocated_device_paths(cfg.host_device_plan.as_ref()),
        gated_rdma: &cfg.gated_rdma,
    };
    let cgroup_path = CgroupGuard(setup_cgroup(
        CgroupScope {
            job_id,
            run_attempt,
            step_id: cfg.step_id,
        },
        &cfg.cgroup,
        cpus,
        memory_mb,
        memory_ceiling_mb,
        cpu_ids,
        devices,
        &cfg.step_limits,
    )?);

    // Ensure work_dir exists on this node (the submitted path may only exist on the submitting
    // node); falls back to a per-job scratch directory when it can't be created here.
    let effective_work_dir = resolve_effective_work_dir(job_id, run_attempt, work_dir, uid, gid);
    let work_dir = effective_work_dir.as_str();

    // The directive is per job, so it comes from the job's environment. Reading
    // the daemon's own env instead would only ever see a cluster-wide value.
    let script = match environment.get("SPUR_BURST_BUFFER") {
        Some(bb) if !bb.is_empty() => wrap_with_burst_buffer(script, bb),
        _ => script.to_string(),
    };
    let script = script.as_str();

    // Script + wrapper live in the node-local spool dir, not work_dir (see
    // SPOOL_ROOT), so root-side writes survive NFS root_squash work_dirs.
    let spool_dir = create_job_spool_dir(job_id, uid, gid)?;
    // Per step: a job's own script and each of its steps' share this directory,
    // and rewriting one under a running bash corrupts it mid-execution.
    let script_path = write_spool_scratch(
        &spool_dir,
        &launch_script_name(cfg.step_id),
        script,
        launch_script_owner(cfg, nix::unistd::geteuid().is_root()),
        "write job script",
    )?;

    // Build resolved output paths (empty for PTY mode since output goes to the terminal).
    let (stdout_resolved, stderr_resolved) = if cfg.io_mode == LaunchIo::Pty {
        ("/dev/null".to_string(), "/dev/null".to_string())
    } else {
        (
            resolve_output_path(cfg, work_dir, stdout_path),
            resolve_stderr_path(cfg, work_dir),
        )
    };

    // Build JobIo: a single object owning the fds for either file or PTY mode.
    let job_io = match cfg.io_mode {
        LaunchIo::Pty => {
            let (master, slave) = crate::pty::openpty_with_winsize(None).context("PTY openpty")?;
            JobIo::Pty { master, slave }
        }
        LaunchIo::File => {
            let stdin_resolved = if stdin_path.is_empty() {
                None
            } else {
                let r = resolve_output_path(cfg, work_dir, stdin_path);
                if r == stdout_resolved || r == stderr_resolved {
                    return Err(anyhow::anyhow!(
                        "stdin path {} overlaps with an output path; this would truncate the input",
                        r
                    )
                    .into());
                }
                Some(r)
            };

            let use_append = open_mode
                .as_deref()
                .map(|m| m.eq_ignore_ascii_case("append"))
                .unwrap_or(false);

            // stdin is opened read-only inside the same forked helper that opens
            // the outputs, as the job's user, so a symlink swapped in cannot make
            // root read a file the user could not — no separate check to race.
            let stdio = open_job_io(
                uid,
                gid,
                use_append,
                stdin_resolved.as_deref(),
                &stdout_resolved,
                &stderr_resolved,
            )
            .context("failed to open job stdio")?;

            JobIo::File {
                stdin: stdio.stdin.map(OwnedFd::from),
                stdout: OwnedFd::from(stdio.stdout),
                stderr: OwnedFd::from(stdio.stderr),
            }
        }
    };

    let mut env = environment.clone();

    if cfg.pmix_multi_task {
        crate::mpi_plugin::strip_launcher_mpi_env(&mut env);
    }

    // GPU isolation via registry-based device injection plan.
    let job_cgroup = expected_cgroup_path(job_id, run_attempt);
    apply_host_device_env(&mut env, cfg, device_cgroup::has_device_filter(&job_cgroup));

    // Environment-based CPU/thread limiting — works even without cgroups.
    // Well-behaved applications (OpenMP, MKL, PyTorch, etc.) read these.
    if !cfg.pmix_multi_task {
        let threads = thread_count(cpus, &cfg.step_limits);
        env.insert("OMP_NUM_THREADS".into(), threads.to_string());
        env.insert("MKL_NUM_THREADS".into(), threads.to_string());
        env.insert("OPENBLAS_NUM_THREADS".into(), threads.to_string());
        env.insert("VECLIB_MAXIMUM_THREADS".into(), threads.to_string());
        env.insert("NUMEXPR_NUM_THREADS".into(), threads.to_string());
    }

    // Run SPANK Init/TaskInit against a handle seeded with the assembled env,
    // then fold plugin edits back so both the container and command paths pick
    // them up. Hooks run in the spurd (root) process, not the forked task.
    if let Some(spank) = spank {
        if !cfg.pmix_multi_task {
            let context = SpankContext {
                job_id,
                uid,
                gid,
                ..Default::default()
            };
            let mut handle = SpankHandle::new(context, env);
            for hook in [spur_spank::SpankHook::Init, spur_spank::SpankHook::TaskInit] {
                if let Err(e) = spank.invoke_hook(hook, &mut handle) {
                    warn!(job_id, error = %e, "SPANK hook failed");
                }
            }
            env = handle.env;
        }
    }

    // In-supervisor, before the payload spawns below, so TaskProlog's env edits and
    // `print` output take effect. TaskEpilog runs post-exit in the supervisor.
    if let Some(ref task_prolog) = cfg.task_prolog_script {
        let ctx = spur_core::hooks::HookContext {
            job_id,
            work_dir: work_dir.to_string(),
            uid,
            gid,
            partition: cfg.partition.clone(),
            nodelist: cfg.nodelist.clone(),
            script_context: "prolog_task".into(),
            gpu_devices: cfg.devices.gpus().to_vec(),
            cpus,
            memory_mb,
            device_env: Default::default(),
        };
        let result = crate::task_hook::run_task_prolog(task_prolog, &ctx, env, cgroup_path.path())
            .await
            .context("TaskProlog failed")?;
        env = result.environment;
        match job_io.write_prefix(&result.printed) {
            Ok(written) if written < result.printed.len() => warn!(
                job_id,
                dropped = result.printed.len() - written,
                "TaskProlog print output truncated to avoid stalling the PTY before a reader attached"
            ),
            Ok(_) => {}
            Err(e) => warn!(job_id, error = %e, "failed to write TaskProlog print output"),
        }
    }
    // Passed back so the supervisor runs TaskEpilog with the same environment.
    let task_environment = env.clone();

    // TaskProlog succeeded above (its `?` would have returned otherwise). If the launch
    // now fails, run its paired TaskEpilog here — the supervisor's success-path teardown
    // never sees a failed launch. Captured before the launch consumes these below.
    let paired_epilog = cfg
        .task_prolog_script
        .as_ref()
        .and(cfg.task_epilog_script.clone())
        .map(|epilog| {
            let ctx = spur_core::hooks::HookContext {
                job_id,
                work_dir: work_dir.to_string(),
                uid,
                gid,
                partition: cfg.partition.clone(),
                nodelist: cfg.nodelist.clone(),
                script_context: "epilog_task".into(),
                gpu_devices: cfg.devices.gpus().to_vec(),
                cpus,
                memory_mb,
                device_env: Default::default(),
            };
            (
                epilog,
                ctx,
                cgroup_path.path().map(|p| p.to_path_buf()),
                task_environment.clone(),
            )
        });

    let launched: Result<LaunchResult, LaunchError> = async {
        // Container jobs: use explicit fork() + container_init() instead of bash wrapper.
        if let Some(ctn) = container {
            if !stdin_path.is_empty() && matches!(job_io, JobIo::File { .. }) {
                warn!(
                    job_id,
                    "stdin redirection is not supported for container jobs, ignoring"
                );
            }
            let (job, pty_master) =
                launch_container_job(cfg, ctn, &spool_dir, &env, job_io, &cgroup_path).await?;
            return Ok(LaunchResult {
                job,
                stdout_path: stdout_resolved,
                stderr_path: stderr_resolved,
                pty_master,
                cgroup_path: cgroup_path.into_inner(),
                task_environment,
            });
        }

        // --- Non-container jobs: existing tokio::Command path ---

        // If root, wrap the job in fresh namespaces. A `--mpi=pmix` multi-rank
        // wrapper stays in the host's: its PMIx server runs outside them.
        let use_namespaces = would_use_namespaces(cfg, nix::unistd::geteuid().is_root());
        let (launch_cmd, launch_args) = if use_namespaces {
            let visible_devices = cfg
                .host_device_plan
                .as_ref()
                .map(|p| p.visible_devices.as_slice())
                .unwrap_or(&[]);
            let wrapper = build_namespace_wrapper(uid, gid, visible_devices, &script_path);
            // Root runs the wrapper, so it stays root's rather than the job's.
            let wrapper_path = write_spool_scratch(
                &spool_dir,
                &namespace_wrapper_name(cfg.step_id),
                &wrapper,
                ScratchOwner::Daemon,
                "write namespace wrapper",
            )?;
            debug!(job_id, "namespace isolation wrapper created");
            (
                "/usr/bin/unshare".to_string(),
                vec![
                    "--pid".into(),
                    "--mount".into(),
                    "--fork".into(),
                    "/bin/bash".into(),
                    wrapper_path.to_string_lossy().to_string(),
                ],
            )
        } else {
            (
                "/bin/bash".to_string(),
                vec![script_path.to_string_lossy().to_string()],
            )
        };

        // Launch the process
        let piped_mpi_stdio = cfg.pmix_multi_task && cfg.io_mode == LaunchIo::File;
        let mut cmd = Command::new(&launch_cmd);
        if cfg.io_mode == LaunchIo::Pty {
            // A PTY launch's caller (`session_environ`) documents that it already
            // assembled a complete environment; without this, spurstepd's own
            // inherited process environment — which may hold daemon secrets —
            // would leak into the interactive shell.
            cmd.env_clear();
        }
        cmd.args(&launch_args).current_dir(work_dir).envs(&env);
        if cfg.io_mode != LaunchIo::Pty {
            // Always its own process group (run_command does the same for pmix step
            // launches) so signal()/kill_signal's group-kill reaches the whole job
            // regardless of PMIx — only namespace isolation is pmix-conditional above.
            // A PTY launch already gets this from wire()'s setsid(), which also
            // makes it a session leader; setsid() fails EPERM on a process that is
            // already its own process group leader, so the two are mutually exclusive.
            cmd.process_group(0);
        }
        if piped_mpi_stdio {
            cmd.stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
        } else {
            cmd.stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
        }

        // Reset signal dispositions to default before exec. spurd is launched in the
        // background (SIGINT/SIGQUIT/SIGHUP set to SIG_IGN), and a child inherits that
        // ignore mask — which would make a job's own `kill -INT $$` a no-op and break
        // Slurm-parity signal reporting (e.g. SIGINT -> RaisedSignal:2). The job must
        // start with default handlers.
        unsafe {
            cmd.pre_exec(|| {
                // Use sigaction (async-signal-safe) rather than signal() to reset
                // dispositions; pre_exec runs post-fork in a multi-threaded process.
                let dfl = SigAction::new(SigHandler::SigDfl, SaFlags::empty(), SigSet::empty());
                for sig in [
                    Signal::SIGINT,
                    Signal::SIGQUIT,
                    Signal::SIGHUP,
                    Signal::SIGPIPE,
                ] {
                    let _ = signal::sigaction(sig, &dfl);
                }
                Ok(())
            });
        }

        // RLIMIT_MEMLOCK: raise before privilege drop so RDMA/NCCL ibv_reg_mr works.
        let memlock = cfg.memlock;
        unsafe {
            cmd.pre_exec(move || {
                apply_memlock(memlock);
                Ok(())
            });
        }

        // Join pre-exec, not parent-side after spawn: under `unshare --fork` a
        // parent-side move races the fork and misses the workload's cgroup.
        let cgroup_procs = cgroup_path
            .path()
            .and_then(|p| CString::new(p.join("cgroup.procs").as_os_str().as_bytes()).ok());
        // fd 2 is redirected to the job's stdio before pre_exec runs, so hand the
        // child a dup of spurd's stderr (CLOEXEC) to report a join failure.
        let mut cgroup_log_fd: RawFd = -1;
        if let Some(procs) = cgroup_procs {
            cgroup_log_fd = dup_cloexec(libc::STDERR_FILENO);
            let log_fd = cgroup_log_fd;
            unsafe {
                cmd.pre_exec(move || {
                    // Best-effort here; `required` is enforced parent-side below via cgroup_has_pid.
                    let _ = join_cgroup_self(&procs, log_fd);
                    Ok(())
                });
            }
        }

        // Run job as the submitting user (not root).
        // Must set supplementary groups (video, render) so the process can
        // access GPU device nodes.
        //
        // Both namespace shapes drop privilege themselves via setpriv, after the
        // unshare or nsenter that needs CAP_SYS_ADMIN; dropping here fails those.
        if !use_namespaces && !cfg.joins_parent_namespaces {
            if let Some(pd) = crate::privdrop::PrivDrop::resolve_if_needed(uid, gid) {
                unsafe {
                    cmd.pre_exec(move || {
                        pd.apply()
                            .map_err(|e| std::io::Error::from_raw_os_error(e as i32))?;
                        Ok(())
                    });
                }
                debug!(
                    job_id,
                    uid, gid, "job will run as non-root user with supplementary groups"
                );
            }
        }

        // Apply seccomp-BPF syscall filter (opt-in via SPUR_SECCOMP=1).
        let enable_seccomp = std::env::var("SPUR_SECCOMP")
            .map(|v| v == "1" || v == "true")
            .unwrap_or(false);
        if enable_seccomp {
            unsafe {
                cmd.pre_exec(|| {
                    if let Err(e) = crate::seccomp::apply_seccomp_filter() {
                        eprintln!("spur: seccomp filter not applied: {e}");
                    }
                    Ok(())
                });
            }
        }

        // Apply Landlock filesystem restrictions (opt-in via SPUR_LANDLOCK=1).
        let work_dir_for_landlock = work_dir.to_string();
        let enable_landlock = std::env::var("SPUR_LANDLOCK")
            .map(|v| v == "1" || v == "true")
            .unwrap_or(false);
        if enable_landlock {
            unsafe {
                cmd.pre_exec(move || {
                    if let Err(e) = crate::landlock::apply_landlock_rules(&work_dir_for_landlock) {
                        eprintln!("spur: landlock not applied: {e}");
                    }
                    Ok(())
                });
            }
        }

        // Wire job I/O (file dup2 or PTY setsid+TIOCSCTTY+dup2) in the child.
        let raw_io = job_io.raw();
        let wire_stdin_only = piped_mpi_stdio;
        unsafe {
            cmd.pre_exec(move || {
                if wire_stdin_only {
                    raw_io.wire_stdin_only()
                } else {
                    raw_io.wire()
                }
            });
        }

        let spawn_result = cmd.spawn();
        if cgroup_log_fd >= 0 {
            unsafe {
                libc::close(cgroup_log_fd);
            }
        }
        let mut child = spawn_result.context("failed to spawn job process")?;

        if piped_mpi_stdio {
            let shared = stderr_resolved == stdout_resolved;
            let use_append = open_mode
                .as_deref()
                .map(|m| m.eq_ignore_ascii_case("append"))
                .unwrap_or(false);
            spawn_mpi_stdio_drains(
                child.stdout.take(),
                child.stderr.take(),
                MpiStdioDrainOpts {
                    uid,
                    gid,
                    stdout_path: &stdout_resolved,
                    stderr_path: &stderr_resolved,
                    shared,
                    use_append,
                },
            );
        }

        // Drop the slave fd immediately so the master gets EOF when the child exits.
        let pty_master = job_io.into_master();

        refuse_unjoined_workload(cfg.cgroup.required, cgroup_path.path(), &mut child).await?;

        debug!(
            job_id,
            pid = child.id(),
            script = %script_path.display(),
            "job process spawned"
        );

        Ok(LaunchResult {
            job: RunningJob::Managed { child },
            stdout_path: stdout_resolved,
            stderr_path: stderr_resolved,
            pty_master,
            cgroup_path: cgroup_path.into_inner(),
            task_environment,
        })
    }
    .await;

    if launched.is_err() {
        if let Some((epilog, ctx, cgroup, task_env)) = paired_epilog {
            if let Err(error) =
                crate::task_hook::run_task_epilog(&epilog, &ctx, &task_env, cgroup.as_deref()).await
            {
                warn!(job_id, %error, "paired TaskEpilog after a failed launch failed");
            }
        }
    }
    launched
}

/// The child joined its own cgroup pre-exec; confirm it landed so `required`
/// can refuse a job that would otherwise run outside every limit.
pub(crate) async fn refuse_unjoined_workload(
    required: bool,
    cgroup: Option<&Path>,
    child: &mut tokio::process::Child,
) -> Result<(), LaunchError> {
    let (true, Some(cgroup), Some(pid)) = (required, cgroup, child.id()) else {
        return Ok(());
    };
    if cgroup_has_pid(cgroup, pid) {
        return Ok(());
    }
    // Reaps as well as kills, so the guard finds the cgroup empty.
    let _ = child.kill().await;
    Err(LaunchError::AfterSpawn(anyhow::anyhow!(
        "[cgroup] required but the job did not join its cgroup"
    )))
}

/// Render a job's cgroup-v2 control files as (filename, content) pairs. Pure so
/// the layout is testable without a cgroupfs; values come from `limits_for`.
pub(crate) fn cgroup_limit_files(limits: &CgroupLimits) -> Vec<(&'static str, String)> {
    let mut files: Vec<(&'static str, String)> = Vec::new();
    if let Some(quota) = limits.cpu_quota_us {
        files.push(("cpu.max", format!("{} {}", quota, limits.cpu_period_us)));
    }
    files.extend(memory_limit_files(limits));
    files.push(("pids.max", limits.pids_max.to_string()));
    if !limits.cpuset_cpus.is_empty() {
        let cpuset = limits
            .cpuset_cpus
            .iter()
            .map(|id| id.to_string())
            .collect::<Vec<_>>()
            .join(",");
        files.push(("cpuset.cpus", cpuset));
    }
    files
}

fn memory_limit_files(limits: &CgroupLimits) -> Vec<(&'static str, String)> {
    let mut files: Vec<(&'static str, String)> = Vec::new();
    if let Some(bytes) = limits.memory_max_bytes {
        files.push(("memory.max", bytes.to_string()));
    }
    if let Some(bytes) = limits.memory_high_bytes {
        files.push(("memory.high", bytes.to_string()));
    }
    if let Some(bytes) = limits.swap_max_bytes {
        files.push(("memory.swap.max", bytes.to_string()));
    }
    if limits.oom_kill_job {
        files.push(("memory.oom.group", "1".to_string()));
    }
    files
}

/// A step's own control files. Memory is sized exactly as a job's is; the CPU
/// cap is always a quota, since the step shares its job's cpuset.
fn step_limit_files(cgroup: &CgroupConfig, step: &StepLimits) -> Vec<(&'static str, String)> {
    let mut files: Vec<(&'static str, String)> = Vec::new();
    // A typed step's memory is always an explicit value of its own (checked
    // against the job's ceiling in step_resources.rs), so it never needs the
    // node ceiling here.
    let Some(sized) =
        cgroup.limits_for(step.cpus.unwrap_or(1), step.memory_mb.unwrap_or(0), 0, &[])
    else {
        return files;
    };
    // An unpinned step has no cpuset of its own, so the quota is its only CPU bound.
    if let Some(cpus) = step
        .cpus
        .filter(|_| cgroup.cpu_quota || step.cpu_ids.is_empty())
    {
        let quota = u64::from(cpus) * sized.cpu_period_us;
        files.push(("cpu.max", format!("{quota} {}", sized.cpu_period_us)));
    }
    if !step.cpu_ids.is_empty() {
        files.push((
            "cpuset.cpus",
            spur_core::cpu_topology::format_cpu_list(&step.cpu_ids),
        ));
    }
    if step.memory_mb.is_some() {
        files.extend(memory_limit_files(&sized));
    }
    files
}

/// Narrow a step's leaf to what the step asked for. Each limit was explicitly
/// requested, so one that cannot be applied refuses the step instead of degrading.
fn apply_step_limits(
    step_path: &Path,
    cgroup: &CgroupConfig,
    step: &StepLimits,
    devices: device_cgroup::JobDevices,
) -> anyhow::Result<()> {
    let applied = (|| -> anyhow::Result<()> {
        for (name, content) in step_limit_files(cgroup, step) {
            std::fs::write(step_path.join(name), &content)
                .with_context(|| format!("write the step's {name}"))?;
        }
        // The job's filter stays attached above and the kernel requires both to
        // allow an open, so this can only take devices away from the step.
        if step.narrows_devices() {
            let paths = device_cgroup::device_paths_for_job(cgroup, devices);
            let rules =
                device_cgroup::rules_for_device_paths(&paths, device_cgroup::stat_device_node);
            device_cgroup::install_device_filter(step_path, &rules)?;
        }
        Ok(())
    })();
    if applied.is_err() {
        let _ = std::fs::remove_dir(step_path);
    }
    applied.context("[cgroup] the step's own limits could not be applied")
}

/// No injection plan means no devices were allocated, and must stay an empty list:
/// the filter allows exactly what it is handed.
fn allocated_device_paths(plan: Option<&spur_devices::inject::HostInjectionPlan>) -> &[String] {
    plan.map(|p| p.device_paths.as_slice()).unwrap_or(&[])
}

/// Set up a cgroups v2 hierarchy for a job.
// Keyed by attempt, not just job_id: a redispatch must never land in a
// still-occupied cgroup left by a not-yet-reaped prior attempt.
pub(crate) fn cgroup_path_for(cgroup_root: &Path, job_id: JobId, run_attempt: u32) -> PathBuf {
    cgroup_root.join(format!("job_{}_{}", job_id, run_attempt))
}

/// A step's leaf under its job. cgroup v2 forbids processes in a node that has
/// children with controllers enabled, so limits live on the job and every
/// step's processes live one level down — the shape Slurm uses.
pub(crate) fn step_cgroup_path_for(
    cgroup_root: &Path,
    job_id: JobId,
    run_attempt: u32,
    step_id: spur_core::step::StepId,
) -> PathBuf {
    cgroup_path_for(cgroup_root, job_id, run_attempt).join(spur_core::step::step_dir_name(step_id))
}

/// Reconstructs a job's cgroup path from its identity alone — usable even
/// when the session descriptor that would normally carry it is unreadable.
pub fn expected_cgroup_path(job_id: JobId, run_attempt: u32) -> PathBuf {
    cgroup_path_for(Path::new(CGROUP_ROOT), job_id, run_attempt)
}

/// The same reconstruction for a single step's leaf, so reaping a dead step
/// cannot reach the job node and take its live siblings with it.
pub fn expected_step_cgroup_path(
    job_id: JobId,
    run_attempt: u32,
    step_id: spur_core::step::StepId,
) -> PathBuf {
    step_cgroup_path_for(Path::new(CGROUP_ROOT), job_id, run_attempt, step_id)
}

/// Where a dead session may be reaped when its descriptor recorded no cgroup.
/// Reaping recurses and SIGKILLs, so only the job's own workload reaps the job cgroup.
pub fn reapable_cgroup_path(
    job_id: JobId,
    run_attempt: u32,
    step_id: spur_core::step::StepId,
) -> PathBuf {
    if spur_core::step::owns_job_lifetime(step_id) {
        expected_cgroup_path(job_id, run_attempt)
    } else {
        expected_step_cgroup_path(job_id, run_attempt, step_id)
    }
}

/// Place a step that doesn't own the job's lifetime in its own leaf, inheriting
/// the already-configured job cgroup's limits and device filter unchanged.
fn join_job_cgroup(
    cgroup_root: &Path,
    scope: CgroupScope,
    cgroup: &CgroupConfig,
    job_path: &Path,
) -> anyhow::Result<Option<PathBuf>> {
    let CgroupScope {
        job_id,
        run_attempt,
        step_id,
    } = scope;
    // Creating it here would produce a job cgroup carrying no device filter, so an
    // absent one means the job is uncontained and the step must not pretend otherwise.
    if !job_path.is_dir() {
        if cgroup.required {
            anyhow::bail!(
                "[cgroup] required but the job cgroup is missing: {}",
                job_path.display()
            );
        }
        warn!(
            job_id,
            step_id, "job cgroup missing; step runs without isolation"
        );
        return Ok(None);
    }

    let step_path = step_cgroup_path_for(cgroup_root, job_id, run_attempt, step_id);
    if let Err(e) = std::fs::create_dir_all(&step_path) {
        if cgroup.required {
            anyhow::bail!("[cgroup] required but the step cgroup is unavailable: {e}");
        }
        warn!(job_id, step_id, error = %e, "step cgroup unavailable; falling back to the job cgroup");
        return Ok(Some(job_path.to_path_buf()));
    }
    Ok(Some(step_path))
}

/// Which step's cgroup a launch is preparing.
#[derive(Clone, Copy)]
pub(crate) struct CgroupScope {
    pub job_id: JobId,
    pub run_attempt: u32,
    pub step_id: spur_core::step::StepId,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn setup_cgroup(
    scope: CgroupScope,
    cgroup: &CgroupConfig,
    cpus: u32,
    memory_mb: u64,
    memory_ceiling_mb: u64,
    cpu_ids: &[u32],
    devices: device_cgroup::JobDevices,
    step_limits: &StepLimits,
) -> anyhow::Result<Option<PathBuf>> {
    let CgroupScope {
        job_id,
        run_attempt,
        step_id,
    } = scope;
    let Some(mut limits) = cgroup.limits_for(cpus, memory_mb, memory_ceiling_mb, cpu_ids) else {
        if !step_limits.is_empty() {
            anyhow::bail!("[cgroup] the step asked for its own limits but cgroups are disabled");
        }
        debug!(job_id, "cgroup enforcement disabled by config");
        return Ok(None);
    };

    let cgroup_root = PathBuf::from(CGROUP_ROOT);
    let cgroup_path = cgroup_path_for(&cgroup_root, job_id, run_attempt);

    // Anything but the job's own workload joins the job's cgroup rather than
    // configuring it: the limits/device filter there describe the job.
    if !spur_core::step::owns_job_lifetime(step_id) {
        let joined = join_job_cgroup(&cgroup_root, scope, cgroup, &cgroup_path)?;
        if step_limits.is_empty() {
            return Ok(joined);
        }
        let step_path = step_cgroup_path_for(&cgroup_root, job_id, run_attempt, step_id);
        if joined.as_deref() != Some(step_path.as_path()) {
            anyhow::bail!(
                "[cgroup] the step asked for its own limits but has no cgroup of its own"
            );
        }
        apply_step_limits(&step_path, cgroup, step_limits, devices)?;
        return Ok(joined);
    }

    // Delegate controllers to children: in cgroup-v2 a child only gets
    // memory.*/cpu.*/pids.* files if the parent lists them in subtree_control;
    // without this the per-job memory limit is never enforced. Root failure fatal.
    // Steps below degrade to a warning by default; `required` turns the first
    // degrade into a refusal so a node that cannot enforce stops pretending.
    let mut degraded: Option<String> = None;
    let mut degrade = |what: &str| {
        if degraded.is_none() {
            degraded = Some(what.to_string());
        }
    };

    if let Err(e) = std::fs::create_dir_all(&cgroup_root) {
        if nix::unistd::geteuid().is_root() {
            anyhow::bail!("cgroup root creation failed as root: {}", e);
        }
        if cgroup.required {
            anyhow::bail!("[cgroup] required but the cgroup root is unavailable: {e}");
        }
        warn!(job_id, error = %e, "cgroup creation failed (not root), running without isolation");
        return Ok(None);
    }
    let subtree = cgroup_root.join("cgroup.subtree_control");
    for ctrl in ["+memory", "+cpu", "+pids", "+cpuset"] {
        if let Err(e) = std::fs::write(&subtree, ctrl) {
            warn!(job_id, controller = ctrl, error = %e, "failed to delegate cgroup controller");
            degrade(&format!("controller {ctrl} not delegated"));
        }
    }
    // io only gives each job an io.stat for disk accounting; no limits depend on
    // it, so a kernel without it is not a degrade.
    if let Err(e) = std::fs::write(&subtree, "+io") {
        debug!(job_id, error = %e, "io controller not delegated; no per-job disk I/O stats");
    }
    // Claiming reaps whatever is in the directory, which only the step owning the
    // job's lifetime may do — user steps took the join path above.
    if let Err(e) = claim_cgroup_dir(&cgroup_path) {
        match classify_cgroup_claim_failure(
            &e,
            nix::unistd::geteuid().is_root(),
            cgroup.required,
            &cgroup_path,
        ) {
            CgroupClaim::Fatal(msg) => anyhow::bail!(msg),
            CgroupClaim::Degrade => {
                warn!(job_id, error = %e, "cgroup unavailable; job runs without isolation");
                return Ok(None);
            }
        }
    }

    // Core ids may name CPUs this cgroup does not hold (offline, or excluded
    // from the root). Drop those rather than let the whole write fail.
    if !limits.cpuset_cpus.is_empty() {
        match std::fs::read_to_string(cgroup_root.join("cpuset.cpus.effective")) {
            Ok(effective) => {
                let permitted = permitted_cores(&limits.cpuset_cpus, effective.trim());
                if permitted.len() != limits.cpuset_cpus.len() {
                    warn!(
                        job_id,
                        allocated = ?limits.cpuset_cpus,
                        permitted = ?permitted,
                        effective = effective.trim(),
                        "some allocated cores lie outside the cgroup's permitted set"
                    );
                }
                limits.cpuset_cpus = permitted;
            }
            Err(e) => {
                warn!(job_id, error = %e, "cannot read cpuset.cpus.effective; writing the allocated set unchecked");
            }
        }
    }

    for (name, content) in cgroup_limit_files(&limits) {
        if let Err(e) = std::fs::write(cgroup_path.join(name), &content) {
            warn!(job_id, file = name, error = %e, "failed to write cgroup control file");
            degrade(&format!("{name} not applied"));
        }
    }

    // The cpuset is the only CPU bound once the quota is off, and a rejected write
    // reads back empty — i.e. inherit everything. Verify rather than trust.
    if cgroup.constrain_cores && !limits.cpuset_cpus.is_empty() {
        let applied = std::fs::read_to_string(cgroup_path.join("cpuset.cpus")).unwrap_or_default();
        let applied = parse_cpu_list(applied.trim());
        if applied.is_empty() {
            warn!(job_id, allocated = ?limits.cpuset_cpus, "cpuset not applied; job runs without a CPU bound");
            degrade("cpuset not applied");
        } else if applied != limits.cpuset_cpus.iter().copied().collect() {
            warn!(job_id, expected = ?limits.cpuset_cpus, applied = ?applied, "cpuset differs from the allocated cores");
            degrade("cpuset differs from the allocated cores");
        }
    } else if cgroup.constrain_cores {
        // No cpuset is written at all in this case, so the job is free to run on
        // every core on the node — the clamp above can empty a non-empty set.
        warn!(job_id, "no cores to pin; job runs without a CPU bound");
        degrade("no cores to pin");
    }

    // Attach before any of the job's processes join: the filter is consulted at
    // open(2), so a device a process already holds open stays readable regardless.
    if cgroup.constrain_devices {
        let paths = device_cgroup::device_paths_for_job(cgroup, devices);
        let rules = device_cgroup::rules_for_device_paths(&paths, device_cgroup::stat_device_node);
        if let Err(e) = device_cgroup::install_device_filter(&cgroup_path, &rules) {
            warn!(job_id, error = %e, "device filter not installed; job runs without device isolation");
            degrade("device filter not installed");
        }
    }

    if let Some(reason) = degraded {
        if cgroup.required {
            let _ = std::fs::remove_dir(&cgroup_path);
            anyhow::bail!("[cgroup] required but enforcement is incomplete: {reason}");
        }
    }

    debug!(
        job_id,
        cpus,
        memory_mb,
        path = %cgroup_path.display(),
        "cgroup created"
    );

    // cgroup v2 refuses processes in a node whose children have controllers, so
    // the job node carries the limits and each step gets a leaf of its own.
    let job_subtree = cgroup_path.join("cgroup.subtree_control");
    for ctrl in ["+memory", "+cpu", "+pids", "+cpuset"] {
        if let Err(e) = std::fs::write(&job_subtree, ctrl) {
            debug!(job_id, controller = ctrl, error = %e, "job cgroup controller not delegated to steps");
        }
    }
    let step_path = step_cgroup_path_for(&cgroup_root, job_id, run_attempt, step_id);
    if let Err(e) = std::fs::create_dir_all(&step_path) {
        if cgroup.required {
            anyhow::bail!("[cgroup] required but the step cgroup is unavailable: {e}");
        }
        warn!(job_id, step_id, error = %e, "step cgroup unavailable; falling back to the job cgroup");
        return Ok(Some(cgroup_path));
    }
    Ok(Some(step_path))
}

/// Parse a cgroup cpu list (`"0-3"`, `"0-1,4"`, `""`) into core ids.
fn parse_cpu_list(spec: &str) -> std::collections::BTreeSet<u32> {
    let mut ids = std::collections::BTreeSet::new();
    for part in spec.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        match part.split_once('-') {
            Some((lo, hi)) => {
                if let (Ok(lo), Ok(hi)) = (lo.parse::<u32>(), hi.parse::<u32>()) {
                    ids.extend(lo..=hi);
                }
            }
            None => {
                if let Ok(id) = part.parse::<u32>() {
                    ids.insert(id);
                }
            }
        }
    }
    ids
}

/// Cores from `requested` the parent cgroup permits. A child cpuset must be a
/// subset: an id the parent lacks fails ERANGE and leaves the job unpinned.
pub(crate) fn permitted_cores(requested: &[u32], parent_effective: &str) -> Vec<u32> {
    let allowed = parse_cpu_list(parent_effective);
    requested
        .iter()
        .copied()
        .filter(|id| allowed.contains(id))
        .collect()
}

/// Join the calling process to a cgroup (pid → `cgroup.procs`); `Ok(())` on success,
/// else the real errno (`ENOENT`, `EBUSY`, …) so callers can distinguish the failure.
/// Async-signal-safe (raw syscalls only) for post-fork pre-exec use; warns to `log_fd`.
fn join_cgroup_self(procs_path: &std::ffi::CStr, log_fd: RawFd) -> std::io::Result<()> {
    let pid = unsafe { libc::getpid() };

    let mut buf = [0u8; 24];
    let mut i = buf.len();
    let mut n = pid.max(0) as u64;
    loop {
        i -= 1;
        buf[i] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    let digits = &buf[i..];

    unsafe {
        let fd = libc::open(procs_path.as_ptr(), libc::O_WRONLY);
        if fd < 0 {
            let err = std::io::Error::last_os_error();
            warn_cgroup_join_failed(log_fd);
            return Err(err);
        }
        let written = libc::write(fd, digits.as_ptr() as *const libc::c_void, digits.len());
        // Capture errno before close(), which can overwrite it. cgroup.procs takes the
        // whole pid in one write or errors; a short count carries no errno of its own.
        let write_err = if written < 0 {
            Some(std::io::Error::last_os_error())
        } else if written != digits.len() as isize {
            Some(std::io::Error::from(std::io::ErrorKind::WriteZero))
        } else {
            None
        };
        libc::close(fd);
        if let Some(err) = write_err {
            warn_cgroup_join_failed(log_fd);
            return Err(err);
        }
    }
    Ok(())
}

/// Async-signal-safe warning for a failed cgroup join: a fixed message to
/// `log_fd`, or a no-op when it is negative.
fn warn_cgroup_join_failed(log_fd: RawFd) {
    if log_fd < 0 {
        return;
    }
    const MSG: &[u8] = b"spur: failed to join cgroup; job runs without resource limits\n";
    unsafe {
        libc::write(log_fd, MSG.as_ptr() as *const libc::c_void, MSG.len());
    }
}

/// Duplicate `fd` with CLOEXEC set, returning the new fd or -1. The copy is
/// usable in the pre-exec child but closes automatically at exec.
fn dup_cloexec(fd: RawFd) -> RawFd {
    unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 3) }
}

/// A child's pre-built cgroup join, ready to run from `pre_exec`. Built
/// parent-side because nothing between fork and exec may allocate.
pub(crate) struct CgroupJoin {
    procs: CString,
    log_fd: RawFd,
}

impl CgroupJoin {
    /// `None` when the job has no cgroup, which leaves the child uncontained
    /// rather than unlaunched — the degrade a non-root agent already produces.
    pub(crate) fn for_cgroup(cgroup_path: Option<&Path>) -> Option<Self> {
        let procs = CString::new(cgroup_path?.join("cgroup.procs").as_os_str().as_bytes()).ok()?;
        // fd 2 is the child's own stdio by the time pre_exec runs, so warn on a
        // dup of spurd's stderr instead of into the job's output.
        let log_fd = dup_cloexec(libc::STDERR_FILENO);
        Some(Self { procs, log_fd })
    }

    /// Call from `pre_exec`, while the child is still root: an unprivileged process
    /// cannot write another cgroup's `cgroup.procs`. Returns whether the join landed.
    pub(crate) fn join(&self) -> bool {
        join_cgroup_self(&self.procs, self.log_fd).is_ok()
    }

    /// Like [`join`](Self::join), but a failed join is an error (propagating the real
    /// errno) rather than a silent degrade — for a short-lived child (a task hook) that
    /// may exit before parent-side membership verification is meaningful. Async-signal-safe.
    pub(crate) fn join_required(&self) -> std::io::Result<()> {
        join_cgroup_self(&self.procs, self.log_fd)
    }

    #[cfg(test)]
    fn procs_path(&self) -> &std::ffi::CStr {
        &self.procs
    }
}

impl Drop for CgroupJoin {
    fn drop(&mut self) {
        if self.log_fd >= 0 {
            unsafe { libc::close(self.log_fd) };
        }
    }
}

/// Whether `pid` is in the job's cgroup. The child joins itself pre-exec, so
/// this verifies the join rather than performing it.
pub(crate) fn cgroup_has_pid(cgroup_path: &Path, pid: u32) -> bool {
    let Ok(procs) = std::fs::read_to_string(cgroup_path.join("cgroup.procs")) else {
        return false;
    };
    procs.lines().any(|line| line.trim() == pid.to_string())
}

/// Atomically SIGKILLs every process in the cgroup (cgroup-v2 `cgroup.kill`),
/// reaching descendants that detached from the signaled process group.
pub fn cgroup_kill(cgroup_path: &Path) -> std::io::Result<()> {
    std::fs::write(cgroup_path.join("cgroup.kill"), b"1")
}

/// Signals every pid in the cgroup with any signal (unlike `cgroup_kill`,
/// SIGKILL-only). Returns the count signaled; `Ok(0)` means no tracked pids.
pub fn cgroup_signal(cgroup_path: &Path, sig: Signal) -> std::io::Result<usize> {
    cgroup_signal_except(cgroup_path, sig, None)
}

/// [`cgroup_signal`] that leaves `except` alone.
pub fn cgroup_signal_except(
    cgroup_path: &Path,
    sig: Signal,
    except: Option<i32>,
) -> std::io::Result<usize> {
    Ok(signal_pids_except(
        &cgroup_member_pids(cgroup_path)?,
        sig,
        except,
    ))
}

fn cgroup_member_pids(cgroup_path: &Path) -> std::io::Result<Vec<i32>> {
    let procs = std::fs::read_to_string(cgroup_path.join("cgroup.procs"))?;
    Ok(procs
        .lines()
        .filter_map(|line| line.trim().parse().ok())
        .collect())
}

fn signal_pids_except(pids: &[i32], sig: Signal, except: Option<i32>) -> usize {
    pids.iter()
        .filter(|pid| Some(**pid) != except)
        .filter(|pid| signal::kill(Pid::from_raw(**pid), sig).is_ok())
        .count()
}

/// Delivers `sig` to a job's workload: the cgroup's processes first, since they
/// include descendants a process-group signal misses, and the tracked process's
/// own tree when the cgroup is absent, unreadable, or has nobody in it yet.
/// A launcher gets only what [`TrackedProcess::spares_launcher`] allows: KILL
/// first, so it cannot relay the worker's death as its own exit; CONT last, so
/// an `nsenter` that has not read the child's stop report never reads it.
///
/// A `task` resolved for the step narrows every signal [`routes_to_task`] to that
/// one process; without one, or when it was not found in time, all of the above
/// applies.
pub(crate) fn deliver_signal(
    cgroup_path: Option<&Path>,
    job: &RunningJob,
    tracked: TrackedProcess,
    task: Option<&TaskResolution>,
    sig: Signal,
) -> anyhow::Result<()> {
    match task.filter(|_| routes_to_task(sig)) {
        Some(TaskResolution::Found(target)) => return Ok(target.signal(sig)?),
        Some(TaskResolution::LauncherGone) => return Ok(()),
        Some(TaskResolution::NotYet) => {
            warn!(
                launcher_pid = ?job.live_pid(),
                "task not found within budget; signalling the workload tree"
            );
        }
        None => {}
    }
    let launcher = job
        .live_pid()
        .filter(|_| tracked == TrackedProcess::Launcher);
    let except = launcher.filter(|_| tracked.behind_launcher(sig));
    // Read before anything is signalled: killing the launcher first reparents
    // its children, and the fallback tree walk below could no longer find them.
    let members = cgroup_path.map(cgroup_member_pids);
    match members {
        Some(Ok(pids)) if pids.iter().any(|pid| Some(*pid) != except) => {
            if sig == Signal::SIGKILL {
                signal_launcher(launcher, tracked, sig);
            }
            signal_pids_except(&pids, sig, except);
            if sig != Signal::SIGKILL {
                signal_launcher(launcher, tracked, sig);
            }
            Ok(())
        }
        Some(Err(error)) => {
            warn!(%error, "cgroup.procs signal failed, falling back to the tracked process");
            job.signal_workload(sig, tracked)
        }
        _ => job.signal_workload(sig, tracked),
    }
}

/// Signals everything the launcher `pid` started, then the launcher itself if
/// `sig` is one it must get. That is what a signal to the launcher's process
/// group used to reach, minus the launcher, plus descendants that left the group.
pub(crate) fn signal_launcher_tree(pid: i32, tracked: TrackedProcess, sig: Signal) {
    if sig == Signal::SIGSTOP {
        stop_to_fixpoint(
            pid,
            || launcher_workload_pids(pid),
            is_stopped_or_gone,
            STOP_SETTLE_BUDGET,
        );
        return;
    }
    signal_pids_except(&launcher_workload_pids(pid), sig, None);
    signal_launcher(Some(pid), tracked, sig);
}

/// How long a stop waits for what it signalled to be stopped. A process that
/// cannot stop (uninterruptible sleep) must not hold up a caller on the async
/// runtime; a stop normally settles within a millisecond.
const STOP_SETTLE_BUDGET: Duration = Duration::from_secs(1);
const STOP_SETTLE_POLL: Duration = Duration::from_millis(1);

/// Stops the launcher's workload and returns once it is really stopped. A
/// per-pid stop only queues, and a process inside `fork()` publishes its child
/// after any scan, so it rescans until nothing new turns up. The launcher is
/// stopped only when nothing is behind it: `nsenter` mirrors its child's stop.
fn stop_to_fixpoint(
    launcher: i32,
    collect: impl Fn() -> Vec<i32>,
    is_settled: impl Fn(i32) -> bool,
    budget: Duration,
) {
    let deadline = Instant::now() + budget;
    let mut attempted = Vec::new();
    // Only a pid the signal reached can be waited for: one it was refused
    // (another user's) never stops, and would use up the whole budget.
    let mut reached = Vec::new();
    let mut round = collect();
    if round.is_empty() {
        round.push(launcher);
    }
    loop {
        for pid in round {
            if signal::kill(Pid::from_raw(pid), Signal::SIGSTOP).is_ok() {
                reached.push(pid);
            }
            attempted.push(pid);
        }
        if wait_until_settled(&reached, &is_settled, deadline) {
            round = collect()
                .into_iter()
                .filter(|pid| *pid != launcher && !attempted.contains(pid))
                .collect();
            if round.is_empty() {
                return;
            }
            if Instant::now() < deadline {
                continue;
            }
            warn!(launcher, found = ?round, "stop ran out of time with more processes to stop");
        } else {
            let unsettled: Vec<_> = reached.iter().filter(|pid| !is_settled(**pid)).collect();
            warn!(launcher, ?unsettled, "processes did not stop in time");
        }
        signal_pids_except(&collect(), Signal::SIGSTOP, Some(launcher));
        return;
    }
}

fn wait_until_settled(pids: &[i32], is_settled: &impl Fn(i32) -> bool, deadline: Instant) -> bool {
    loop {
        if pids.iter().all(|pid| is_settled(*pid)) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(STOP_SETTLE_POLL);
    }
}

/// Whether every thread of `pid` is stopped (by a signal or a tracer), a
/// zombie, or gone. A group stop reaches the threads one by one, and a thread
/// still running may be in a `fork()`.
fn is_stopped_or_gone(pid: i32) -> bool {
    let Ok(threads) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
        return true;
    };
    threads.flatten().all(|thread| {
        let state = std::fs::read_to_string(thread.path().join("stat"))
            .ok()
            .and_then(|stat| stat.rsplit_once(')')?.1.trim_start().chars().next());
        matches!(state, None | Some('T' | 't' | 'Z' | 'X'))
    })
}

/// The launcher's descendants, deepest first, then the rest of its process group
/// for whatever was reparented out of the tree.
fn launcher_workload_pids(launcher: i32) -> Vec<i32> {
    let mut pids = descendant_pids(launcher);
    for member in process_group_members(launcher) {
        if member != launcher && !pids.contains(&member) {
            pids.push(member);
        }
    }
    pids
}

fn descendant_pids(pid: i32) -> Vec<i32> {
    let mut pids = Vec::new();
    for child in get_child_pids(pid) {
        pids.extend(descendant_pids(child));
        pids.push(child);
    }
    pids
}

/// Every process in the group `leader` leads. A process that merely belongs to
/// a group does not own it, and its group may hold the supervisor and others.
pub(crate) fn process_group_members(leader: i32) -> Vec<i32> {
    if process_group_of(leader) != Some(leader) {
        return Vec::new();
    }
    processes_in_group(leader)
}

/// Every live process whose group id is `pgid`, whether or not the group's
/// leader still exists.
pub(crate) fn processes_in_group(pgid: i32) -> Vec<i32> {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| entry.file_name().to_str()?.parse::<i32>().ok())
        .filter(|pid| process_group_of(*pid) == Some(pgid))
        .collect()
}

/// The stat field after the state and parent pid, read past the closing paren
/// of the command name, which may itself contain spaces.
pub(crate) fn process_group_of(pid: i32) -> Option<i32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    stat.rsplit_once(')')?
        .1
        .split_whitespace()
        .nth(2)?
        .parse()
        .ok()
}

fn signal_launcher(launcher: Option<i32>, tracked: TrackedProcess, sig: Signal) {
    if let Some(pid) = launcher.filter(|_| !tracked.spares_launcher(sig)) {
        let _ = signal::kill(Pid::from_raw(pid), sig);
    }
}

/// Whether the job's cgroup recorded an OOM kill (cgroup-v2 `memory.events`).
/// False if the file is absent/unreadable. Call before `cleanup_cgroup`.
pub fn cgroup_oom_killed(cgroup_path: &Path) -> bool {
    let Ok(events) = std::fs::read_to_string(cgroup_path.join("memory.events")) else {
        return false;
    };
    events.lines().any(|line| {
        let mut it = line.split_whitespace();
        matches!((it.next(), it.next()), (Some("oom_kill"), Some(n)) if n != "0")
    })
}

/// Owns a job's cgroup until something else takes responsibility: a launch hands
/// it to the caller, a teardown removes it. Error returns would strand it.
#[must_use = "the cgroup is removed when this guard drops; bind it to choose when"]
pub(crate) struct CgroupGuard(Option<PathBuf>);

impl CgroupGuard {
    /// Take over a cgroup already detached from its job. Removal is deferred to
    /// the drop, so the holder picks a point where blocking is acceptable.
    pub(crate) fn new(path: Option<PathBuf>) -> Self {
        Self(path)
    }

    fn path(&self) -> Option<&Path> {
        self.0.as_deref()
    }

    /// Hand the cgroup to the caller; dropping the guard no longer removes it.
    fn into_inner(mut self) -> Option<PathBuf> {
        self.0.take()
    }
}

impl Drop for CgroupGuard {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            cleanup_cgroup(&path);
        }
    }
}

/// Bounded to 200ms: cleanup sits on the completion-reporting path, and the next
/// `setup_cgroup` clears any directory this gives up on.
const CGROUP_REMOVE_ATTEMPTS: u32 = 20;
const CGROUP_REMOVE_INTERVAL: std::time::Duration = std::time::Duration::from_millis(10);

/// Take a job's cgroup directory, clearing a leftover one first. `AlreadyExists` means the
/// leftover could not be removed, which the caller refuses to adopt: it may carry another
/// run's processes, limits and device filter.
fn claim_cgroup_dir(cgroup_path: &Path) -> std::io::Result<()> {
    if cgroup_path.exists() {
        cleanup_cgroup(cgroup_path);
    }
    std::fs::create_dir(cgroup_path)
}

/// Whether a failed cgroup claim must fail the launch or may run without isolation.
enum CgroupClaim {
    Fatal(String),
    Degrade,
}

/// A surviving or uncreatable cgroup is never adopted; the choice is only fail vs. run
/// unconstrained. Fail closed for root (a survival means live processes it should reap) or
/// `required`; else degrade, so a root-owned leftover a non-root agent cannot remove never wedges.
fn classify_cgroup_claim_failure(
    err: &std::io::Error,
    is_root: bool,
    required: bool,
    cgroup_path: &Path,
) -> CgroupClaim {
    if is_root {
        if err.kind() == std::io::ErrorKind::AlreadyExists {
            return CgroupClaim::Fatal(format!(
                "job cgroup {} could not be cleared for reuse (live processes still in it)",
                cgroup_path.display()
            ));
        }
        return CgroupClaim::Fatal(format!("cgroup creation failed as root: {err}"));
    }
    if required {
        return CgroupClaim::Fatal(format!(
            "[cgroup] required but the job cgroup could not be created: {err}"
        ));
    }
    CgroupClaim::Degrade
}

/// Kill any leftover processes in the job's cgroup and remove the directory.
/// Every cgroup this agent creates is `job_<id>_<attempt>` or a `step_<id>` leaf
/// beneath one. A path that is neither was derived wrongly — walking up from a
/// job node reaches the shared root — and reaping it would destroy a directory
/// that is not ours.
fn is_own_cgroup(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with("job_") || name.starts_with("step_"))
}

pub fn cleanup_cgroup(cgroup_path: &Path) {
    if !is_own_cgroup(cgroup_path) {
        warn!(
            path = %cgroup_path.display(),
            "refusing to reap a cgroup that is not a job or step of ours"
        );
        return;
    }

    // Steps live in leaves under the job, and rmdir only works bottom-up, so
    // reaping a job has to clear its steps first.
    if let Ok(entries) = std::fs::read_dir(cgroup_path) {
        for child in entries.flatten() {
            if child.file_type().is_ok_and(|kind| kind.is_dir()) {
                cleanup_cgroup(&child.path());
            }
        }
    }

    // Kill any remaining processes
    if let Ok(pids) = std::fs::read_to_string(cgroup_path.join("cgroup.procs")) {
        for pid_str in pids.lines() {
            if let Ok(pid) = pid_str.trim().parse::<i32>() {
                let _ = signal::kill(Pid::from_raw(pid), Signal::SIGKILL);
            }
        }
    }

    // `kill` returning does not mean the process has left the cgroup, and rmdir
    // fails EBUSY until it has. An abandoned dir strands its device program.
    for attempt in 1..=CGROUP_REMOVE_ATTEMPTS {
        match std::fs::remove_dir(cgroup_path) {
            Ok(()) => return,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
            Err(e) if attempt == CGROUP_REMOVE_ATTEMPTS => {
                warn!(error = %e, path = %cgroup_path.display(), "failed to remove cgroup");
            }
            Err(_) => std::thread::sleep(CGROUP_REMOVE_INTERVAL),
        }
    }
}

/// Recursively signal a process and all its descendants (children first).
pub(crate) fn kill_process_tree(pid: i32, sig: Signal) {
    kill_descendants(pid, sig);
    let _ = signal::kill(Pid::from_raw(pid), sig);
}

/// [`kill_process_tree`] without `pid` itself.
fn kill_descendants(pid: i32, sig: Signal) {
    for child in get_child_pids(pid) {
        kill_process_tree(child, sig);
    }
}

/// Immediate children of `pid`. Linux lists a child under the thread that forked
/// it, so every thread's file is read, not just the main thread's.
pub(crate) fn get_child_pids(pid: i32) -> Vec<i32> {
    let Ok(threads) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
        return Vec::new();
    };
    threads
        .flatten()
        .flat_map(|thread| {
            std::fs::read_to_string(thread.path().join("children"))
                .unwrap_or_default()
                .split_whitespace()
                .filter_map(|child| child.parse().ok())
                .collect::<Vec<i32>>()
        })
        .collect()
}

/// Whether output file/dir creation must be performed as the submitting user.
/// Only meaningful when spurd is root and the job targets a non-root user.
fn should_run_as_user(uid: u32) -> bool {
    uid > 0 && nix::unistd::geteuid().is_root()
}

/// Resolve and apply user credentials for container fork children.
/// Delegates to the centralized `PrivDrop` implementation.
fn resolve_user_creds(uid: u32, gid: u32) -> Option<crate::privdrop::PrivDrop> {
    crate::privdrop::PrivDrop::resolve_if_needed(uid, gid)
}

/// Open a single output file, creating parent directories. Runs in whatever
/// credentials the caller holds — as the submitting user when invoked from the
/// forked helper.
fn open_output_file(path: &str, use_append: bool) -> std::io::Result<std::fs::File> {
    if let Some(parent) = Path::new(path).parent() {
        std::fs::create_dir_all(parent).ok();
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true);
    if use_append {
        opts.append(true);
    } else {
        opts.truncate(true);
    }
    opts.open(path)
}

/// Append `line` to the job user's error stream as that user, so a symlink or a
/// path beyond their reach cannot coerce root into writing there — the boundary
/// [`open_job_io`] uses. A stream the launch never opened is left absent.
pub(crate) fn append_as_user(uid: u32, gid: u32, path: &str, line: &[u8]) -> std::io::Result<()> {
    if !should_run_as_user(uid) {
        return append_in_process(path, line);
    }
    // Resolve credentials before the fork (NSS allocates); apply in the child.
    let creds = resolve_user_creds(uid, gid);
    let path = std::ffi::CString::new(path.as_bytes())
        .map_err(|_| std::io::Error::other("error-stream path contains an interior NUL"))?;
    match unsafe { nix::unistd::fork() }.map_err(std::io::Error::other)? {
        nix::unistd::ForkResult::Child => {
            // CRITICAL: post-fork in a multi-threaded process — async-signal-safe
            // only, and _exit so no destructor touches a lock a sibling held.
            let code = append_as_user_child(creds.as_ref(), &path, line);
            unsafe { libc::_exit(code) };
        }
        nix::unistd::ForkResult::Parent { child } => match nix::sys::wait::waitpid(child, None) {
            Ok(nix::sys::wait::WaitStatus::Exited(_, 0)) => Ok(()),
            other => Err(std::io::Error::other(format!(
                "the output helper could not report to the job's error stream (status: {other:?})"
            ))),
        },
    }
}

/// Runs post-fork, so async-signal-safe only (raw syscalls, no allocation). Drops
/// to the job user and appends; opening as the user is what refuses a path they
/// cannot write. A non-zero exit tells the parent the open or write failed.
fn append_as_user_child(
    creds: Option<&crate::privdrop::PrivDrop>,
    path: &std::ffi::CStr,
    line: &[u8],
) -> i32 {
    if let Some(pd) = creds {
        if pd.apply().is_err() {
            return 1;
        }
    }
    // No O_CREAT (a stream the launch never opened stays absent) and no
    // O_NOFOLLOW (the launch itself follows the user's own links); dropping to
    // the user is the boundary, so a link they cannot write fails to open.
    let fd = unsafe {
        libc::open(
            path.as_ptr(),
            // A FIFO with no reader fails (ENXIO) rather than stalling the cleanup.
            libc::O_WRONLY | libc::O_APPEND | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return match std::io::Error::last_os_error().raw_os_error() {
            Some(libc::ENOENT) => 0,
            _ => 2,
        };
    }
    let wrote = write_all_raw(fd, line);
    unsafe { libc::close(fd) };
    if wrote {
        0
    } else {
        3
    }
}

/// `write(2)` the whole buffer, retrying short writes and `EINTR`.
/// Async-signal-safe for post-fork use.
fn write_all_raw(fd: RawFd, mut buf: &[u8]) -> bool {
    while !buf.is_empty() {
        let n = unsafe { libc::write(fd, buf.as_ptr().cast(), buf.len()) };
        if n < 0 {
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return false;
        }
        if n == 0 {
            return false;
        }
        buf = &buf[n as usize..];
    }
    true
}

/// Append in the caller's own credentials: the non-root daemon path, and the
/// in-process half of [`append_as_user`]. Never creates the stream.
fn append_in_process(path: &str, line: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    match std::fs::OpenOptions::new()
        .append(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
    {
        Ok(mut file) => file.write_all(line),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// A step's stdout/stderr spool files, open for the child to inherit and their
/// paths for the agent to tail. Steps stream through these files (StreamJobOutput
/// follows the growing file) instead of buffering their whole output in the RPC
/// response, so a step's output is bounded on the compute node and visible before
/// the step exits.
pub(crate) struct StepOutputFiles {
    pub stdout: std::fs::File,
    pub stderr: std::fs::File,
    pub stdout_path: PathBuf,
    pub stderr_path: PathBuf,
}

/// The candidate spool paths for a step's stdout or stderr. A reader that did
/// not open the file cannot see which root the writer picked, so it checks
/// every root. Keep the file names in sync with `open_step_output_files_under`.
pub fn step_output_path_candidates(job_id: JobId, step_id: u32, stderr: bool) -> Vec<PathBuf> {
    step_output_path_candidates_under(&default_job_spool_candidates(), job_id, step_id, stderr)
}

fn step_output_path_candidates_under(
    roots: &[PathBuf],
    job_id: JobId,
    step_id: u32,
    stderr: bool,
) -> Vec<PathBuf> {
    let name = format!("step{step_id}.{}", if stderr { "err" } else { "out" });
    roots
        .iter()
        .map(|base| base.join(format!("job{job_id}")).join(&name))
        .collect()
}

/// The step's spool file if it already exists on disk, so a reader can tail a
/// step that finished before it observed the step's active_steps entry.
pub(crate) fn existing_step_output_path(
    job_id: JobId,
    step_id: u32,
    stderr: bool,
) -> Option<String> {
    step_output_path_candidates(job_id, step_id, stderr)
        .into_iter()
        .find(|p| p.exists())
        .map(|p| p.to_string_lossy().into_owned())
}

fn step_output_open_error(path: &Path, error: std::io::Error) -> LaunchError {
    classify_spool_error(
        path,
        Path::new(SPOOL_ROOT),
        anyhow::Error::new(error).context(format!("open step output file {}", path.display())),
    )
}

/// The job-spool candidate roots [`create_job_spool_dir`] tries, in order.
pub(crate) fn default_job_spool_candidates() -> Vec<PathBuf> {
    job_spool_candidates(nix::unistd::geteuid().is_root())
}

/// A root agent never falls back to the temp dir: anyone can create
/// `$TMPDIR/spur` first and plant job folders in it.
pub(crate) fn job_spool_candidates(daemon_is_root: bool) -> Vec<PathBuf> {
    let owned = PathBuf::from(SPOOL_ROOT);
    if daemon_is_root {
        return vec![owned];
    }
    vec![owned, std::env::temp_dir().join("spur")]
}

/// Open a step's stdout/stderr spool files under the job spool dir, creating the
/// dir if needed. The agent (root) opens the files and hands the write fds to the
/// child via stdio redirection, so the child writes even after dropping to its
/// uid; the files stay agent-readable so `stream_job_output` can tail them.
/// Lives under the job spool tree so `cleanup_job_spool` reclaims it at job end.
pub(crate) fn open_step_output_files_under(
    candidates: &[PathBuf],
    job_id: JobId,
    step_id: u32,
    uid: u32,
    gid: u32,
) -> Result<StepOutputFiles, LaunchError> {
    let spool_dir = create_job_spool_dir_under(candidates, job_id, uid, gid)?;
    // Arbitrary user output, so private to the job's user and root. The child
    // writes through the inherited fd whatever the file's ownership.
    let owner = job_scratch_owner(uid, gid);
    let open = |name: String| -> Result<(std::fs::File, PathBuf), LaunchError> {
        let path = spool_dir.join(&name);
        let file = crate::scratch::open_scratch_output(&spool_dir, &name, owner)
            .map_err(|e| step_output_open_error(&path, e))?;
        Ok((file, path))
    };
    let (stdout, stdout_path) = open(format!("step{step_id}.out"))?;
    let (stderr, stderr_path) = open(format!("step{step_id}.err"))?;
    Ok(StepOutputFiles {
        stdout,
        stderr,
        stdout_path,
        stderr_path,
    })
}

/// Send file descriptors to a peer over a Unix socket via SCM_RIGHTS.
pub(crate) fn send_fds(sock: RawFd, fds: &[RawFd]) -> nix::Result<()> {
    use nix::sys::socket::{sendmsg, ControlMessage, MsgFlags};
    let iov = [std::io::IoSlice::new(b"F")];
    let cmsgs = [ControlMessage::ScmRights(fds)];
    sendmsg::<()>(sock, &iov, &cmsgs, MsgFlags::empty(), None)?;
    Ok(())
}

/// Receive up to `N` file descriptors sent via SCM_RIGHTS; a message carrying more
/// fails with ENOBUFS. Empty if the peer closed without sending any.
pub(crate) fn recv_fds<const N: usize>(sock: RawFd) -> nix::Result<Vec<OwnedFd>> {
    use nix::sys::socket::{recvmsg, ControlMessageOwned, MsgFlags};
    let mut buf = [0u8; 8];
    let mut iov = [std::io::IoSliceMut::new(&mut buf)];
    let mut cmsg = nix::cmsg_space!([RawFd; N]);
    let msg = recvmsg::<()>(sock, &mut iov, Some(&mut cmsg), MsgFlags::empty())?;
    let mut fds = Vec::new();
    for cmsg in msg.cmsgs()? {
        if let ControlMessageOwned::ScmRights(received) = cmsg {
            for fd in received {
                fds.push(unsafe { OwnedFd::from_raw_fd(fd) });
            }
        }
    }
    Ok(fds)
}

/// Copy a PMIx batch wrapper's piped stdout/stderr into the job output files.
///
/// Open MPI's PMIx client path matches standalone `srun` when stdio is a pipe;
/// dup2'ing stdout/stderr to regular files before `MPI_Init` yields singleton
/// worlds even with correct per-rank `PMIX_*` exports in the wrapper.
struct MpiStdioDrainOpts<'a> {
    uid: u32,
    gid: u32,
    stdout_path: &'a str,
    stderr_path: &'a str,
    shared: bool,
    use_append: bool,
}

fn spawn_mpi_stdio_drains(
    stdout_pipe: Option<impl tokio::io::AsyncRead + Unpin + Send + 'static>,
    stderr_pipe: Option<impl tokio::io::AsyncRead + Unpin + Send + 'static>,
    opts: MpiStdioDrainOpts<'_>,
) {
    let MpiStdioDrainOpts {
        uid,
        gid,
        stdout_path,
        stderr_path,
        shared,
        use_append,
    } = opts;
    let Ok(stdio) = open_job_io(uid, gid, use_append, None, stdout_path, stderr_path) else {
        warn!(
            stdout = stdout_path,
            stderr = stderr_path,
            "failed to open PMIx batch output files for pipe drain"
        );
        return;
    };
    let (out, err) = (stdio.stdout, stdio.stderr);

    if shared {
        let sink = std::sync::Arc::new(tokio::sync::Mutex::new(tokio::fs::File::from_std(out)));
        if let Some(pipe) = stdout_pipe {
            let sink = sink.clone();
            tokio::spawn(async move {
                let mut file = sink.lock().await;
                let _ = tokio::io::copy(&mut tokio::io::BufReader::new(pipe), &mut *file).await;
            });
        }
        if let Some(pipe) = stderr_pipe {
            tokio::spawn(async move {
                let mut file = sink.lock().await;
                let _ = tokio::io::copy(&mut tokio::io::BufReader::new(pipe), &mut *file).await;
            });
        }
    } else {
        if let Some(pipe) = stdout_pipe {
            let mut file = tokio::fs::File::from_std(out);
            tokio::spawn(async move {
                let _ = tokio::io::copy(&mut tokio::io::BufReader::new(pipe), &mut file).await;
            });
        }
        if let Some(pipe) = stderr_pipe {
            let mut file = tokio::fs::File::from_std(err);
            tokio::spawn(async move {
                let _ = tokio::io::copy(&mut tokio::io::BufReader::new(pipe), &mut file).await;
            });
        }
    }
}

/// A job's open stdio. `stdin` is present only when the job set `--input`.
struct JobStdio {
    stdin: Option<std::fs::File>,
    stdout: std::fs::File,
    stderr: std::fs::File,
}

/// Open a job's stdio, creating parent dirs for the outputs. A root spurd opens
/// them in a forked child dropped to the job's user, so the kernel enforces access
/// on the open — no file a job cannot reach is created, truncated or read for it.
fn open_job_io(
    uid: u32,
    gid: u32,
    use_append: bool,
    stdin_path: Option<&str>,
    stdout_path: &str,
    stderr_path: &str,
) -> anyhow::Result<JobStdio> {
    // When stderr follows stdout (same resolved path, e.g. `srun -o` with no
    // `-e`), stderr must share stdout's open file description via dup so both
    // streams advance a single shared write offset and interleave correctly.
    // Opening the path a second time would give stderr an independent offset,
    // and subsequent stdout writes would clobber whatever stderr wrote.
    let shared = stderr_path == stdout_path;

    if !should_run_as_user(uid) {
        let stdin = stdin_path
            .map(|path| {
                std::fs::File::open(path).with_context(|| format!("open stdin file {path}"))
            })
            .transpose()?;
        let stdout = open_output_file(stdout_path, use_append).context("open stdout")?;
        let stderr = if shared {
            stdout.try_clone().context("clone stdout fd for stderr")?
        } else {
            open_output_file(stderr_path, use_append).context("open stderr")?
        };
        return Ok(JobStdio {
            stdin,
            stdout,
            stderr,
        });
    }

    // Resolve credentials before the fork; see resolve_user_creds.
    open_job_io_in_helper(
        resolve_user_creds(uid, gid),
        use_append,
        stdin_path,
        stdout_path,
        stderr_path,
    )
}

/// [`open_job_io`]'s forked half. `None` creds open as the caller, so a non-root
/// test can drive the same fd passing a root agent relies on.
fn open_job_io_in_helper(
    creds: Option<crate::privdrop::PrivDrop>,
    use_append: bool,
    stdin_path: Option<&str>,
    stdout_path: &str,
    stderr_path: &str,
) -> anyhow::Result<JobStdio> {
    let shared = stderr_path == stdout_path;

    use nix::sys::socket::{socketpair, AddressFamily, SockFlag, SockType};
    let (parent_sock, child_sock) = socketpair(
        AddressFamily::Unix,
        SockType::Datagram,
        None,
        SockFlag::empty(),
    )
    .context("socketpair for stdio fd passing")?;

    match unsafe { nix::unistd::fork().context("fork for stdio open")? } {
        nix::unistd::ForkResult::Child => {
            // CRITICAL: post-fork, so synchronous + async-signal-safe only
            // (tokio is broken here). _exit skips atexit/stdio flushing that
            // could deadlock on a lock a sibling thread held at fork time.
            // Exit codes distinguish failure stages.
            drop(parent_sock);
            let code = 'open: {
                if let Some(ref pd) = creds {
                    if pd.apply().is_err() {
                        break 'open 1;
                    }
                }
                // Read-only, as the user: a path they cannot read (say a symlink
                // to a root-only file) fails here, rather than handing the job a
                // descriptor root could open on its behalf but they could not.
                let stdin = match stdin_path {
                    None => None,
                    Some(path) => match std::fs::File::open(path) {
                        Ok(file) => Some(file),
                        Err(_) => break 'open 5,
                    },
                };
                let Ok(out) = open_output_file(stdout_path, use_append) else {
                    break 'open 2;
                };
                // Same fd (dup) when stderr follows stdout; SCM_RIGHTS preserves
                // the shared open file description, so both land one offset.
                let err = if shared {
                    match out.try_clone() {
                        Ok(f) => f,
                        Err(_) => break 'open 3,
                    }
                } else {
                    match open_output_file(stderr_path, use_append) {
                        Ok(f) => f,
                        Err(_) => break 'open 3,
                    }
                };
                // stdin first when present; the parent knows whether to expect it.
                let mut fds = Vec::with_capacity(3);
                if let Some(ref file) = stdin {
                    fds.push(file.as_raw_fd());
                }
                fds.push(out.as_raw_fd());
                fds.push(err.as_raw_fd());
                if send_fds(child_sock.as_raw_fd(), &fds).is_err() {
                    break 'open 4;
                }
                0
            };
            unsafe { libc::_exit(code) };
        }
        nix::unistd::ForkResult::Parent { child } => {
            drop(child_sock);
            // Reap first: the helper sends the fds before exiting, and a datagram
            // socket buffers them past the sender's lifetime, so we can wait for
            // the exit code and only then read. Recv-first would hang on the
            // failure path — a closed datagram peer yields no reliable EOF.
            let status = nix::sys::wait::waitpid(child, None);
            match status {
                Ok(nix::sys::wait::WaitStatus::Exited(_, 0)) => {}
                Ok(nix::sys::wait::WaitStatus::Exited(_, 5)) => bail!(
                    "cannot open the job's stdin file {} as its user (missing or not readable)",
                    stdin_path.unwrap_or_default()
                ),
                other => bail!("stdio helper failed to open job stdio (status: {other:?})"),
            }
            let expected = 2 + usize::from(stdin_path.is_some());
            let fds =
                recv_fds::<3>(parent_sock.as_raw_fd()).context("receive stdio fds from helper")?;
            if fds.len() != expected {
                bail!(
                    "stdio helper returned {} fds, expected {expected}",
                    fds.len()
                );
            }
            let mut it = fds.into_iter();
            let stdin = stdin_path
                .is_some()
                .then(|| std::fs::File::from(it.next().unwrap()));
            let stdout = std::fs::File::from(it.next().unwrap());
            let stderr = std::fs::File::from(it.next().unwrap());
            Ok(JobStdio {
                stdin,
                stdout,
                stderr,
            })
        }
    }
}

/// Resolves the work_dir a job runs in. Falls back to a per-job scratch
/// directory (not shared /tmp directly) if the submitted path can't be
/// created here, since a relative output path anchored to bare /tmp can
/// collide with another job's or user's file of the same name.
fn resolve_effective_work_dir(
    job_id: JobId,
    run_attempt: u32,
    work_dir: &str,
    uid: u32,
    gid: u32,
) -> String {
    // `create_dir_all("")` is a silent no-op success (no path components to
    // create), so an empty work_dir must be checked explicitly — otherwise
    // it would be treated as already resolved instead of falling through to
    // the scratch-dir default below.
    if !work_dir.is_empty() && create_dir_as_user(Path::new(work_dir), uid, gid) {
        return work_dir.to_string();
    }
    let scratch_dir = std::env::temp_dir().join(format!("spur-job_{job_id}_{run_attempt}"));
    if create_dir_as_user(&scratch_dir, uid, gid) {
        warn!(job_id, work_dir, scratch_dir = %scratch_dir.display(),
            "work_dir unavailable on this node, using a per-job scratch directory");
        return scratch_dir.to_string_lossy().into_owned();
    }
    warn!(
        job_id,
        work_dir, "work_dir and per-job scratch directory both unavailable, using /tmp"
    );
    "/tmp".to_string()
}

/// Create `dir` and any missing parents as the submitting user (forking to drop
/// privilege when spurd is root), so directory creation resolves symlinks and
/// permissions with the user's authority. Returns whether the tree now exists.
fn create_dir_as_user(dir: &Path, uid: u32, gid: u32) -> bool {
    if !should_run_as_user(uid) {
        return std::fs::create_dir_all(dir).is_ok();
    }
    // Resolve credentials before the fork.
    let creds = resolve_user_creds(uid, gid);
    match unsafe { nix::unistd::fork() } {
        Ok(nix::unistd::ForkResult::Child) => {
            // _exit skips atexit/stdio flushing, unsafe in a post-fork child.
            let ok = creds.as_ref().map(|c| c.apply().is_ok()).unwrap_or(true)
                && std::fs::create_dir_all(dir).is_ok();
            unsafe { libc::_exit(if ok { 0 } else { 1 }) };
        }
        Ok(nix::unistd::ForkResult::Parent { child }) => {
            matches!(
                nix::sys::wait::waitpid(child, None),
                Ok(nix::sys::wait::WaitStatus::Exited(_, 0))
            )
        }
        Err(_) => false,
    }
}

/// Open a job's node-local spool directory for its scratch files, creating it if
/// needed. Prefers `SPOOL_ROOT`; an unprivileged dev run falls back to a temp dir.
pub(crate) fn create_job_spool_dir(
    job_id: JobId,
    uid: u32,
    gid: u32,
) -> Result<ScratchDir, LaunchError> {
    create_job_spool_dir_under(&default_job_spool_candidates(), job_id, uid, gid)
}

pub(crate) fn create_job_spool_dir_under(
    candidates: &[PathBuf],
    job_id: JobId,
    uid: u32,
    gid: u32,
) -> Result<ScratchDir, LaunchError> {
    let daemon_is_root = nix::unistd::geteuid().is_root();
    let mut failures = Vec::new();
    for base in candidates {
        match claim_job_spool_dir(base, job_id, uid, gid, daemon_is_root) {
            Ok(dir) => return Ok(dir),
            Err(e) => failures.push((base.join(format!("job{job_id}")), e)),
        }
    }
    Err(spool_dir_error(
        failures,
        candidates.first().map(PathBuf::as_path),
    ))
}

/// The folder stays root's and is reachable only through the job's group, as
/// Slurm's batch dir is: one the job could write would let it plant names that
/// root then writes or executes through.
fn claim_job_spool_dir(
    base: &Path,
    job_id: JobId,
    uid: u32,
    gid: u32,
    daemon_is_root: bool,
) -> std::io::Result<ScratchDir> {
    let dir = open_job_spool_root(base)?.subdir(OsStr::new(&format!("job{job_id}")), 0o750)?;
    let owner = dir.owner_uid()?;
    if !crate::scratch::may_claim_spool_dir(daemon_is_root, owner, uid) {
        warn!(
            path = %dir.path().display(),
            owner_uid = owner,
            job_uid = uid,
            "refusing a job spool folder owned by another user"
        );
        return Err(std::io::Error::from_raw_os_error(libc::EPERM));
    }
    if daemon_is_root {
        dir.set_owner(0, gid)?;
    }
    dir.set_mode(0o750)?;
    Ok(dir)
}

fn open_job_spool_root(base: &Path) -> std::io::Result<ScratchDir> {
    use nix::fcntl::{openat, AtFlags, OFlag};
    use nix::sys::stat::{fchmod, fstat, fstatat, mkdirat, Mode};
    use std::os::unix::fs::MetadataExt;

    match ScratchDir::open(base) {
        Ok(root) => return Ok(root),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let parent = base
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let name = base.file_name().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "spool root has no name")
    })?;
    let parent = open_job_spool_root(parent)?;
    match mkdirat(&parent, name, Mode::from_bits_truncate(0o755)) {
        Ok(()) => {}
        Err(nix::errno::Errno::EEXIST) => return ScratchDir::open(base),
        Err(error) => return Err(error.into()),
    }
    let expected = fstatat(&parent, name, AtFlags::AT_SYMLINK_NOFOLLOW)?;
    let directory: std::fs::File = openat(
        &parent,
        name,
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
        Mode::empty(),
    )?
    .into();
    let metadata = directory.metadata()?;
    if expected.st_dev != metadata.dev()
        || expected.st_ino != metadata.ino()
        || metadata.uid() != nix::unistd::geteuid().as_raw()
    {
        return Err(std::io::Error::other(
            "new spool root changed during creation",
        ));
    }
    // Group traversal must survive a restrictive umask without changing an existing root.
    fchmod(&directory, Mode::from_bits_truncate(0o755))?;
    let attached = fstatat(&parent, name, AtFlags::AT_SYMLINK_NOFOLLOW)?;
    let root = ScratchDir::open(base)?;
    let reopened = fstat(&root)?;
    if attached.st_dev != metadata.dev()
        || attached.st_ino != metadata.ino()
        || reopened.st_dev != metadata.dev()
        || reopened.st_ino != metadata.ino()
    {
        return Err(std::io::Error::other(
            "new spool root changed during creation",
        ));
    }
    Ok(root)
}

/// Build the error for a spool dir that could not be created under any candidate
/// root. Prefers `owned_root`'s failure over the temp fallback's, since that is
/// the one an operator configured and the only one whose failure condemns the
/// node. By convention `owned_root` is the first candidate a caller tried.
///
/// The `io::Error` must stay a source rather than be formatted into the message:
/// [`is_node_fault_io_error`] detects the fault by walking the chain, so a
/// flattened errno would silently downgrade a node fault to a job failure.
fn spool_dir_error(
    mut failures: Vec<(PathBuf, std::io::Error)>,
    owned_root: Option<&Path>,
) -> LaunchError {
    if failures.is_empty() {
        return LaunchError::Other(anyhow::anyhow!("no spool root candidates configured"));
    }
    let chosen = owned_root
        .and_then(|root| {
            failures
                .iter()
                .position(|(dir, _)| is_node_owned_spool(dir, root))
        })
        .unwrap_or(0);
    // Every candidate is named, because the one that decides the classification is
    // often not the one that blocked: a stray file at the temp fallback reads as a
    // permission failure on the node-owned root, which sends the reader to the wrong
    // path entirely.
    let (dir, err) = failures.remove(chosen);
    let err = anyhow::Error::new(err).context(spool_failure_context(&dir, &failures));
    classify_spool_error(&dir, owned_root.unwrap_or(&dir), err)
}

/// `chosen` goes last and without its errno: its error is the source, which a `{:#}`
/// render appends right after it. A root agent has a single candidate, so the
/// common case keeps the plain one-path message.
fn spool_failure_context(chosen: &Path, others: &[(PathBuf, std::io::Error)]) -> String {
    if others.is_empty() {
        return format!("create job spool dir {}", chosen.display());
    }
    let attempts = others
        .iter()
        .map(|(dir, err)| format!("{}: {err}; ", dir.display()))
        .collect::<String>();
    format!(
        "create job spool dir, tried {} candidates: {attempts}{}",
        others.len() + 1,
        chosen.display()
    )
}

/// Remove a job's spool directory (best-effort), mirroring Slurm purging its
/// batchdir after completion. Tries every candidate root since the fallback
/// location isn't recorded.
pub fn cleanup_job_spool(job_id: JobId) {
    for base in default_job_spool_candidates() {
        let Err(error) = crate::spool_fs::cleanup_job_spool_under(&base, job_id) else {
            continue;
        };
        match crate::spool_fs::kept_reason(&error) {
            Some(reason) => warn!(job_id, root = %base.display(), "kept job spool: {reason}"),
            None => warn!(job_id, root = %base.display(), %error, "failed to clean job spool"),
        }
    }
}

/// Remove just one step's output, for a supervisor that does not own the job's
/// spool — its siblings are still writing to theirs.
pub fn cleanup_step_spool(job_id: JobId, step_id: u32) {
    cleanup_step_spool_under(&default_job_spool_candidates(), job_id, step_id);
}

fn cleanup_step_spool_under(roots: &[PathBuf], job_id: JobId, step_id: u32) {
    for stderr in [false, true] {
        for path in step_output_path_candidates_under(roots, job_id, step_id, stderr) {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Scratch the job's processes read: theirs when spurd is root, so only the job
/// and root can read it, as Slurm does with the batch script.
pub(crate) fn job_scratch_owner(uid: u32, gid: u32) -> ScratchOwner {
    scratch_owner(nix::unistd::geteuid().is_root(), uid, gid)
}

fn scratch_owner(daemon_is_root: bool, uid: u32, gid: u32) -> ScratchOwner {
    if daemon_is_root && uid > 0 {
        ScratchOwner::User { uid, gid }
    } else {
        ScratchOwner::Daemon
    }
}

/// A launch script belongs to whoever runs it. Root's bash runs a joined step's
/// script and drops privilege only inside it, so that one stays root's.
fn launch_script_owner(cfg: &JobLaunchConfig, daemon_is_root: bool) -> ScratchOwner {
    if cfg.joins_parent_namespaces {
        return ScratchOwner::Daemon;
    }
    scratch_owner(daemon_is_root, cfg.uid, cfg.gid)
}

/// Write one of a job's private, executable scratch files into its spool dir,
/// classifying a failure against the node's own spool tree.
pub(crate) fn write_spool_scratch(
    dir: &ScratchDir,
    name: &str,
    content: &str,
    owner: ScratchOwner,
    what: &str,
) -> Result<PathBuf, LaunchError> {
    crate::scratch::write_scratch(dir, name, content.as_bytes(), owner, 0o700).map_err(|e| {
        classify_spool_error(
            dir.path(),
            Path::new(SPOOL_ROOT),
            anyhow::Error::new(e).context(format!("{what} {}", dir.join(name).display())),
        )
    })
}

/// The job's spool folder, read-only at its host path inside the job's container,
/// where steps that build or enter it find the scripts spurd generates later.
pub(crate) fn job_spool_mount(dir: &ScratchDir) -> crate::container::BindMount {
    let path = dir.path().display().to_string();
    crate::container::BindMount {
        source: crate::container::MountFrom::Host(path.clone()),
        target: path,
        readonly: true,
    }
}

/// Whether a launch wraps the job in fresh namespaces. A PMIx rank needs the
/// host's, a step entering a parent's brings its own, and a holder must stay
/// signalable.
pub(crate) fn would_use_namespaces(cfg: &JobLaunchConfig, is_root: bool) -> bool {
    is_root && !cfg.pmix_multi_task && !cfg.joins_parent_namespaces && !cfg.allocation_holder
}

pub(crate) fn launch_script_name(step_id: spur_core::step::StepId) -> String {
    match spur_core::step::owns_job_lifetime(step_id) {
        true => "spur_job.sh".to_string(),
        false => format!("spur_step{step_id}.sh"),
    }
}

pub(crate) fn namespace_wrapper_name(step_id: spur_core::step::StepId) -> String {
    match spur_core::step::owns_job_lifetime(step_id) {
        true => "spur_ns.sh".to_string(),
        false => format!("spur_ns_step{step_id}.sh"),
    }
}

pub(crate) fn user_script_name(step_id: spur_core::step::StepId) -> String {
    match spur_core::step::owns_job_lifetime(step_id) {
        true => "spur_user.sh".to_string(),
        false => format!("spur_user_step{step_id}.sh"),
    }
}

/// Stage the user's script in the job's spool dir, for a launch wrapper that runs it per task.
pub(crate) fn stage_user_script(
    job_id: JobId,
    step_id: spur_core::step::StepId,
    script: &str,
    uid: u32,
    gid: u32,
) -> Result<PathBuf, LaunchError> {
    stage_user_script_under(
        &default_job_spool_candidates(),
        job_id,
        step_id,
        script,
        uid,
        gid,
    )
}

fn stage_user_script_under(
    candidates: &[PathBuf],
    job_id: JobId,
    step_id: spur_core::step::StepId,
    script: &str,
    uid: u32,
    gid: u32,
) -> Result<PathBuf, LaunchError> {
    let spool_dir = create_job_spool_dir_under(candidates, job_id, uid, gid)?;
    write_spool_scratch(
        &spool_dir,
        &user_script_name(step_id),
        script,
        job_scratch_owner(uid, gid),
        "write user script",
    )
}

/// Resolve output path patterns (%j → job_id, etc.)
/// Resolve a pattern against the *effective* work_dir (may be the `/tmp`
/// fallback) via the shared resolver, so agent and controller paths match.
pub(crate) fn resolve_output_path(cfg: &JobLaunchConfig, work_dir: &str, pattern: &str) -> String {
    spur_core::job::resolve_output_pattern(
        pattern,
        &spur_core::job::OutputPathContext {
            job_id: cfg.job_id,
            name: &cfg.name,
            user: &cfg.user,
            work_dir,
            node: (!cfg.node.is_empty()).then_some(cfg.node.as_str()),
            array_job_id: cfg.array_job_id,
            array_task_id: cfg.array_task_id,
        },
    )
}

/// Without a stderr path of its own, stderr shares the stdout file, as in Slurm.
pub(crate) fn resolve_stderr_path(cfg: &JobLaunchConfig, work_dir: &str) -> String {
    let pattern = if cfg.stderr_path.is_empty() {
        &cfg.stdout_path
    } else {
        &cfg.stderr_path
    };
    resolve_output_path(cfg, work_dir, pattern)
}

/// Launch a containerized job via explicit fork() + container_init().
///
/// The child process does all container setup (namespaces, mounts, pivot_root,
/// priv drop) in Rust, then execs the job. No generated bash scripts, no
/// dependency on host binaries inside the container.
///
/// The parent tracks the child PID via a sync pipe and wraps waitpid in a
/// blocking tokio task so it doesn't stall the async runtime.
async fn launch_container_job(
    cfg: &JobLaunchConfig,
    ctn: &ContainerLaunchConfig,
    spool_dir: &ScratchDir,
    env: &HashMap<String, String>,
    job_io: JobIo,
    cgroup_path: &CgroupGuard,
) -> Result<(RunningJob, Option<OwnedFd>), LaunchError> {
    let job_id = cfg.job_id;

    // Sync pipe: child writes status, parent reads.
    // Convert OwnedFd to raw fds for manual lifecycle management across fork.
    let (pipe_r, pipe_w) = nix::unistd::pipe().context("create sync pipe")?;
    // Prevent read end from leaking into exec'd process
    nix::fcntl::fcntl(
        &pipe_r,
        nix::fcntl::FcntlArg::F_SETFD(nix::fcntl::FdFlag::FD_CLOEXEC),
    )
    .ok();
    let ready_r = pipe_r.as_raw_fd();
    let ready_w = pipe_w.as_raw_fd();
    // Owners close these; the raw copies are only for the forked child, which
    // execs or _exits without running destructors.
    let pipe_r_owner = pipe_r;
    let pipe_w_owner = pipe_w;

    // Snapshot raw I/O fds before fork — the Copy JobIoRaw can be used
    // in the child without owning the fds (parent's OwnedFds keep them alive
    // across the fork boundary).
    let raw_io = job_io.raw();

    // Snapshot everything the child needs (must not reference async state after fork)
    let mut config = ctn.config.clone();
    config.mounts.push(job_spool_mount(spool_dir));
    let rootfs = ctn.rootfs.clone();
    // The image's own config.Env is the base environment, as with docker run;
    // the job environment layers on top of it.
    let env_snapshot = spur_net::oci::container_base_env(&rootfs, env.clone());
    let container_env = config.container_env.clone();
    let entrypoint = config.entrypoint.clone();

    // Precomputed before fork; the forked child joins the cgroup itself (below).
    let cgroup_procs = cgroup_path
        .path()
        .and_then(|p| CString::new(p.join("cgroup.procs").as_os_str().as_bytes()).ok());
    // Dup spurd's stderr (CLOEXEC) so the child can report a join failure; its
    // own stderr is wired to the job before the join runs.
    let cgroup_log_fd = if cgroup_procs.is_some() {
        dup_cloexec(libc::STDERR_FILENO)
    } else {
        -1
    };

    match unsafe { nix::unistd::fork().context("fork for container job")? } {
        nix::unistd::ForkResult::Child => {
            // === CHILD PROCESS ===
            // CRITICAL: synchronous code only. Tokio runtime is broken after fork.
            unsafe {
                libc::close(ready_r);
            }

            // Reset signal handlers
            unsafe {
                libc::signal(libc::SIGCHLD, libc::SIG_DFL);
                libc::signal(libc::SIGPIPE, libc::SIG_DFL);
            }

            unsafe {
                if let Err(e) = raw_io.wire() {
                    let msg = format!("E:stdio wire failed: {:#}", e);
                    let _ = libc::write(ready_w, msg.as_ptr() as *const _, msg.len());
                    libc::_exit(1);
                }
            }

            // Join while still root, before pivot_root hides the host cgroupfs and
            // before close_inherited_fds reaps the log fd. `required` is verified
            // parent-side after readiness, so a failure here is best-effort.
            if let Some(ref procs) = cgroup_procs {
                let _ = join_cgroup_self(procs, cgroup_log_fd);
            }

            crate::container::close_inherited_fds(ready_w);

            // RLIMIT_MEMLOCK: raise while still root, before container_init drops privileges.
            apply_memlock(cfg.memlock);

            // Run container init: namespaces, mounts, pivot_root, priv drop
            let hook_env = match crate::container::container_init(&config, &rootfs) {
                Ok(env) => env,
                Err(e) => {
                    let msg = format!("E:{:#}", e);
                    unsafe {
                        libc::write(ready_w, msg.as_ptr() as *const _, msg.len());
                    }
                    std::process::exit(1);
                }
            };

            // Signal parent: setup complete
            unsafe {
                libc::write(ready_w, b"OK".as_ptr() as *const _, 2);
                libc::close(ready_w);
            }

            // Build final environment: base + container_env + hook environ.d
            let mut final_env = env_snapshot;
            for (k, v) in &container_env {
                final_env.insert(k.clone(), v.clone());
            }
            for (k, v) in hook_env {
                final_env.insert(k, v);
            }
            let c_env: Vec<CString> = final_env
                .iter()
                .filter_map(|(k, v)| CString::new(format!("{}={}", k, v)).ok())
                .collect();
            let c_env_refs: Vec<&std::ffi::CStr> = c_env.iter().map(|s| s.as_c_str()).collect();

            // Pick a shell that exists in the container
            let shell = if Path::new("/bin/bash").exists() {
                "/bin/bash"
            } else {
                "/bin/sh"
            };
            let c_shell = CString::new(shell).unwrap();
            let script = ctn.entry_script(job_id);
            let exec_args: Vec<CString> = if let Some(ref ep) = entrypoint {
                let cmd = format!("{} && {} {}", ep, shell, script);
                vec![
                    c_shell.clone(),
                    CString::new("-c").unwrap(),
                    CString::new(cmd).unwrap(),
                ]
            } else {
                vec![c_shell.clone(), CString::new(script).unwrap()]
            };
            let exec_arg_refs: Vec<&std::ffi::CStr> =
                exec_args.iter().map(|s| s.as_c_str()).collect();

            let _ = nix::unistd::execve(&c_shell, &exec_arg_refs, &c_env_refs);
            eprintln!("spur: execve failed: {}", std::io::Error::last_os_error());
            std::process::exit(1);
        }

        nix::unistd::ForkResult::Parent { child } => {
            drop(pipe_w_owner);
            unsafe {
                if cgroup_log_fd >= 0 {
                    libc::close(cgroup_log_fd);
                }
            }

            // Drop the slave fd immediately so the master gets EOF when the child exits.
            let pty_master = job_io.into_master();

            let child_pid = child.as_raw();

            // pidfd prevents PID recycling; falls back gracefully on kernels < 5.3
            let pidfd = pidfd_open(child_pid).ok();
            if pidfd.is_none() {
                debug!("pidfd_open unavailable, falling back to raw PID tracking");
            }

            let mut buf = [0u8; 512];
            let n = unsafe { libc::read(ready_r, buf.as_mut_ptr() as *mut _, buf.len()) };
            let n = n.max(0) as usize;
            drop(pipe_r_owner);

            if n < 2 || &buf[..2] != b"OK" {
                let msg = String::from_utf8_lossy(&buf[..n]);
                return Err(
                    anyhow::anyhow!("container init failed for job {}: {}", job_id, msg).into(),
                );
            }

            // Only now is the child's self-join guaranteed to have run. Verify
            // rather than write (DC2): the container tree inherits this membership.
            if cfg.cgroup.required {
                let joined = cgroup_path
                    .path()
                    .is_none_or(|cgroup| cgroup_has_pid(cgroup, child_pid as u32));
                if !joined {
                    signal::kill(Pid::from_raw(child_pid), Signal::SIGKILL).ok();
                    // Reap before returning: the guard's rmdir races an exit
                    // that has been signalled but not yet completed.
                    let _ = nix::sys::wait::waitpid(child, None);
                    return Err(LaunchError::AfterSpawn(anyhow::anyhow!(
                        "[cgroup] required but the container did not join its cgroup"
                    )));
                }
            }

            info!(
                job_id,
                pid = child_pid,
                rootfs = %ctn.rootfs.display(),
                "containerized job launched (fork + pivot_root)"
            );

            Ok((
                RunningJob::Forked {
                    pid: child_pid,
                    _pidfd: pidfd,
                    reaped: false,
                },
                pty_master,
            ))
        }
    }
}

/// Wrap a job script with burst buffer stage-in (before) and stage-out (after).
///
/// The `bb` string contains semicolon-separated directives:
///   - `stage_in:<cmd>` — run before the job
///   - `stage_out:<cmd>` — run after the job (best-effort, ignores failures)
///
/// Build the bash wrapper that runs inside the unshare PID/mount namespace.
///
/// The wrapper executes as root (the same uid as spurd), so it can perform
/// the proc/tmpfs/dri mounts that need CAP_SYS_ADMIN. Once isolation is in
/// place, it drops privilege via `setpriv --init-groups` and exec's the user
/// script.
///
/// Previously the priv drop happened in `Command::pre_exec` before
/// exec'ing unshare, which made the unshare(2) syscall fail with EPERM and
/// the mounts silently no-op. Doing the drop inside the wrapper (after the
/// mounts) keeps the unshare and mounts privileged while still landing the
/// user payload as the unprivileged uid.
fn build_namespace_wrapper(
    uid: u32,
    gid: u32,
    visible_device_paths: &[String],
    script_path: &Path,
) -> String {
    let dri_nodes: Vec<&str> = visible_device_paths
        .iter()
        .filter(|p| p.starts_with("/dev/dri/"))
        .filter_map(|p| p.rsplit('/').next())
        .filter(|b| !b.is_empty())
        .collect();
    // Gated on the mount: without the tmpfs the restore lands on the host's real
    // /dev/dri, where `cp` unlinks the node before recreating it.
    const MOUNT_DRI: &str = "mount -t tmpfs tmpfs /dev/dri 2>/dev/null";
    let mount_and_restore_dri = if dri_nodes.is_empty() {
        format!("  {MOUNT_DRI} || true\n")
    } else {
        // fd 3 keeps the host /dev/dri reachable under the tmpfs, so the nodes
        // are never staged in a host directory that outlives the job.
        let restore = dri_nodes
            .iter()
            .map(|b| format!("    cp -a /proc/self/fd/3/{b} /dev/dri/{b} 2>/dev/null || true\n"))
            .collect::<String>();
        format!("  exec 3</dev/dri\n  if {MOUNT_DRI}; then\n{restore}  fi\n  exec 3<&-\n")
    };

    let final_exec = if uid > 0 {
        format!(
            "exec setpriv --reuid={uid} --regid={gid} --init-groups -- /bin/bash {script}\n",
            uid = uid,
            gid = gid,
            script = script_path.display(),
        )
    } else {
        format!("exec /bin/bash {}\n", script_path.display())
    };

    format!(
        concat!(
            "#!/bin/bash\n",
            "# Namespace isolation wrapper — all mounts best-effort\n",
            "mount -t proc proc /proc 2>/dev/null || true\n",
            "mount -t tmpfs tmpfs /dev/shm 2>/dev/null || true\n",
            "# GPU device restriction: replace /dev/dri with a tmpfs, then copy only\n",
            "# the allocated nodes into it. Copying any other node would mknod a\n",
            "# device the cgroup device filter denies.\n",
            "if [ -d /dev/dri ]; then\n",
            "{mount_and_restore_dri}",
            "fi\n",
            "{final_exec}",
        ),
        mount_and_restore_dri = mount_and_restore_dri,
        final_exec = final_exec,
    )
}

fn wrap_with_burst_buffer(script: &str, bb: &str) -> String {
    let mut stage_in = Vec::new();
    let mut stage_out = Vec::new();

    for directive in bb.split(';') {
        let directive = directive.trim();
        if let Some(cmd) = directive.strip_prefix("stage_in:") {
            stage_in.push(cmd.trim().to_string());
        } else if let Some(cmd) = directive.strip_prefix("stage_out:") {
            stage_out.push(cmd.trim().to_string());
        }
    }

    if stage_in.is_empty() && stage_out.is_empty() {
        return script.to_string();
    }

    let mut wrapper = String::from("#!/bin/bash\n");

    // Stage-in commands (fail-fast)
    for cmd in &stage_in {
        wrapper.push_str(&format!("# Burst buffer stage-in\n{} || exit 1\n", cmd));
    }

    // The user script (inline)
    wrapper.push_str("# User script\n");
    // Remove shebang from user script if present to avoid nested shebangs
    let user_body = if script.starts_with("#!") {
        script.split_once('\n').map(|x| x.1).unwrap_or("")
    } else {
        script
    };
    wrapper.push_str(user_body);
    wrapper.push_str("\nSPUR_BB_EXIT=$?\n");

    // Stage-out commands (best-effort)
    for cmd in &stage_out {
        wrapper.push_str(&format!("# Burst buffer stage-out\n{} || true\n", cmd));
    }

    wrapper.push_str("exit $SPUR_BB_EXIT\n");
    wrapper
}

#[cfg(test)]
mod cpuset_tests {
    use super::{parse_cpu_list, permitted_cores};

    #[test]
    fn parses_ranges_lists_and_empty() {
        assert_eq!(parse_cpu_list("0-3"), [0, 1, 2, 3].into_iter().collect());
        assert_eq!(parse_cpu_list("0,2,4"), [0, 2, 4].into_iter().collect());
        assert_eq!(
            parse_cpu_list("0-1,4-5"),
            [0, 1, 4, 5].into_iter().collect()
        );
        assert!(parse_cpu_list("").is_empty());
        assert!(parse_cpu_list("\n").is_empty());
    }

    #[test]
    fn drops_cores_the_parent_cgroup_does_not_hold() {
        // Writing a CPU the parent does not hold fails ERANGE, leaving it unbounded.
        assert_eq!(permitted_cores(&[0, 1, 99], "0-3"), vec![0, 1]);
        assert_eq!(permitted_cores(&[64, 65], "0-63"), Vec::<u32>::new());
    }

    #[test]
    fn keeps_the_full_set_when_the_parent_permits_it() {
        assert_eq!(permitted_cores(&[0, 1, 2, 3], "0-3"), vec![0, 1, 2, 3]);
        assert_eq!(permitted_cores(&[2, 3], "0-1,2-3"), vec![2, 3]);
    }
}

#[cfg(test)]
mod cgroup_join_tests {
    use super::CgroupJoin;
    use std::path::Path;

    #[test]
    fn a_job_with_a_cgroup_is_wired_to_join_its_procs_file() {
        let join = CgroupJoin::for_cgroup(Some(Path::new("/sys/fs/cgroup/spur/job_7")))
            .expect("a job with a cgroup must be wired to join it");
        assert_eq!(
            join.procs_path().to_bytes(),
            b"/sys/fs/cgroup/spur/job_7/cgroup.procs"
        );
    }

    #[test]
    fn a_job_without_a_cgroup_has_nothing_to_join() {
        // Degraded, not fatal: a non-root agent creates no cgroup, and the
        // child still has to run.
        assert!(CgroupJoin::for_cgroup(None).is_none());
    }

    // Reaping recurses and SIGKILLs, so a terminal placeholder must resolve
    // to its own leaf, never the shared job cgroup.
    #[test]
    fn a_terminal_placeholder_reaps_its_own_leaf_not_the_job() {
        use super::{expected_step_cgroup_path, reapable_cgroup_path};
        let path = reapable_cgroup_path(7, 1, spur_core::step::STEP_INTERACTIVE);
        assert_eq!(
            path,
            expected_step_cgroup_path(7, 1, spur_core::step::STEP_INTERACTIVE)
        );
    }

    #[test]
    fn the_batch_step_reaps_the_whole_job_cgroup() {
        use super::{expected_cgroup_path, reapable_cgroup_path};
        let path = reapable_cgroup_path(7, 1, spur_core::step::STEP_BATCH);
        assert_eq!(path, expected_cgroup_path(7, 1));
    }
}

#[cfg(test)]
mod cgroup_guard_tests {
    use super::{cleanup_cgroup, CgroupGuard};

    #[test]
    fn dropping_the_guard_removes_the_cgroup() {
        let dir = tempfile::tempdir().unwrap();
        let cgroup = dir.path().join("job_1");
        std::fs::create_dir(&cgroup).unwrap();

        drop(CgroupGuard(Some(cgroup.clone())));
        assert!(
            !cgroup.exists(),
            "a failed launch must not strand its cgroup"
        );
    }

    #[test]
    fn releasing_the_guard_keeps_the_cgroup() {
        // The running job owns the cgroup once a launch succeeds; removing it
        // here would unbound the job it was created for.
        let dir = tempfile::tempdir().unwrap();
        let cgroup = dir.path().join("job_2");
        std::fs::create_dir(&cgroup).unwrap();

        let released = CgroupGuard(Some(cgroup.clone())).into_inner();
        assert_eq!(released.as_deref(), Some(cgroup.as_path()));
        assert!(cgroup.exists());
    }

    #[test]
    fn a_disabled_cgroup_is_a_no_op() {
        drop(CgroupGuard(None));
    }

    #[test]
    fn cleanup_removes_an_empty_cgroup() {
        let dir = tempfile::tempdir().unwrap();
        let cgroup = dir.path().join("job_3");
        std::fs::create_dir(&cgroup).unwrap();

        cleanup_cgroup(&cgroup);
        assert!(!cgroup.exists());
    }

    #[test]
    fn cleanup_gives_up_on_a_cgroup_that_never_empties() {
        // A non-empty dir fails rmdir the way a busy cgroup does, so this exhausts
        // the retry budget; reaching the assert at all is the property under test.
        let dir = tempfile::tempdir().unwrap();
        let cgroup = dir.path().join("job_4");
        std::fs::create_dir(&cgroup).unwrap();
        std::fs::write(cgroup.join("cgroup.procs"), "not-a-pid\n").unwrap();

        cleanup_cgroup(&cgroup);
        assert!(cgroup.exists());
    }

    #[test]
    fn cleanup_of_a_missing_cgroup_is_a_no_op() {
        let dir = tempfile::tempdir().unwrap();
        cleanup_cgroup(&dir.path().join("job_5"));
    }
}

#[cfg(test)]
mod step_limit_files_tests {
    use super::{setup_cgroup, step_limit_files, CgroupScope, StepLimits};
    use spur_core::config::CgroupConfig;

    fn get<'a>(files: &'a [(&'static str, String)], name: &str) -> Option<&'a str> {
        files
            .iter()
            .find(|(n, _)| *n == name)
            .map(|(_, v)| v.as_str())
    }

    #[test]
    fn a_step_that_asked_for_nothing_writes_nothing() {
        assert!(step_limit_files(&CgroupConfig::default(), &StepLimits::default()).is_empty());
    }

    #[test]
    fn an_unpinned_cpu_request_gets_a_cpu_max_without_the_quota_knob() {
        let step = StepLimits {
            cpus: Some(4),
            ..Default::default()
        };
        let files = step_limit_files(&CgroupConfig::default(), &step);
        assert_eq!(files, [("cpu.max", "400000 100000".to_string())]);
    }

    #[test]
    fn the_quota_knob_still_sizes_a_cpu_request() {
        let step = StepLimits {
            cpus: Some(3),
            ..Default::default()
        };
        let quota = CgroupConfig {
            cpu_quota: true,
            ..CgroupConfig::default()
        };
        let files = step_limit_files(&quota, &step);
        assert_eq!(files, [("cpu.max", "300000 100000".to_string())]);
    }

    #[test]
    fn a_pinned_step_gets_its_own_cpuset() {
        let step = StepLimits {
            cpus: Some(2),
            cpu_ids: vec![4, 5],
            ..Default::default()
        };
        let files = step_limit_files(&CgroupConfig::default(), &step);
        assert_eq!(get(&files, "cpuset.cpus"), Some("4-5"));
        assert_eq!(
            get(&files, "cpu.max"),
            None,
            "the cpuset pin is the step's CPU bound, not a quota"
        );
    }

    #[test]
    fn a_memory_request_is_sized_like_a_jobs_and_kills_only_the_step() {
        let cfg = CgroupConfig {
            allowed_ram_percent: 150,
            ..CgroupConfig::default()
        };
        let step = StepLimits {
            memory_mb: Some(1024),
            ..Default::default()
        };
        let files = step_limit_files(&cfg, &step);
        let high = (1024u64 * 1024 * 1024).to_string();
        let max = (1536u64 * 1024 * 1024).to_string();
        assert_eq!(get(&files, "memory.high"), Some(high.as_str()));
        assert_eq!(get(&files, "memory.max"), Some(max.as_str()));
        assert_eq!(get(&files, "memory.oom.group"), Some("1"));
        assert_eq!(get(&files, "cpu.max"), None, "no CPU request, no CPU cap");
        assert_eq!(
            get(&files, "pids.max"),
            None,
            "the job's pids.max still applies"
        );
        assert_eq!(
            get(&files, "cpuset.cpus"),
            None,
            "the step shares the job's cpuset"
        );
    }

    #[test]
    fn a_gpu_only_request_writes_no_control_files() {
        let step = StepLimits {
            gpus: Some(vec![3]),
            ..Default::default()
        };
        assert!(step_limit_files(&CgroupConfig::default(), &step).is_empty());
    }

    #[test]
    fn step_limits_are_refused_rather_than_dropped_when_cgroups_are_off() {
        let disabled = CgroupConfig {
            enabled: false,
            ..CgroupConfig::default()
        };
        let scope = CgroupScope {
            job_id: 1,
            run_attempt: 0,
            step_id: 0,
        };
        let step = StepLimits {
            memory_mb: Some(64),
            ..Default::default()
        };
        let err =
            setup_cgroup(scope, &disabled, 1, 0, 0, &[], Default::default(), &step).unwrap_err();
        assert!(err.to_string().contains("cgroups are disabled"), "{err}");
        assert_eq!(
            setup_cgroup(
                scope,
                &disabled,
                1,
                0,
                0,
                &[],
                Default::default(),
                &StepLimits::default()
            )
            .unwrap(),
            None,
            "a step without limits of its own still runs unconfined"
        );
    }
}

#[cfg(test)]
mod thread_count_tests {
    use super::{thread_count, StepLimits};

    #[test]
    fn a_typed_step_uses_its_own_cpus() {
        let step = StepLimits {
            cpus: Some(8),
            ..Default::default()
        };
        assert_eq!(thread_count(32, &step), 8);
    }

    #[test]
    fn without_step_limits_it_falls_back_to_the_jobs_cpus() {
        assert_eq!(thread_count(32, &StepLimits::default()), 32);
    }
}

#[cfg(test)]
mod cgroup_files_tests {
    use super::cgroup_limit_files;
    use spur_core::config::CgroupConfig;

    fn files_for(
        cfg: &CgroupConfig,
        cpus: u32,
        memory_mb: u64,
        cpu_ids: &[u32],
    ) -> Vec<(&'static str, String)> {
        files_for_with_ceiling(cfg, cpus, memory_mb, 0, cpu_ids)
    }

    fn files_for_with_ceiling(
        cfg: &CgroupConfig,
        cpus: u32,
        memory_mb: u64,
        ceiling_mb: u64,
        cpu_ids: &[u32],
    ) -> Vec<(&'static str, String)> {
        cgroup_limit_files(
            &cfg.limits_for(cpus, memory_mb, ceiling_mb, cpu_ids)
                .expect("enabled"),
        )
    }

    #[test]
    fn writes_defaults_without_a_cfs_quota() {
        let files = files_for(&CgroupConfig::default(), 4, 2048, &[0, 1, 2, 3]);
        let get = |k: &str| files.iter().find(|(n, _)| *n == k).map(|(_, v)| v.as_str());
        let expect_mem = (2048u64 * 1024 * 1024).to_string();
        assert_eq!(get("cpu.max"), None);
        assert_eq!(get("memory.max"), Some(expect_mem.as_str()));
        // AllowedRAMSpace=100 collapses the soft limit onto the hard one.
        assert_eq!(get("memory.high"), Some(expect_mem.as_str()));
        // Swap is unconstrained by default, as in Slurm.
        assert_eq!(get("memory.swap.max"), None);
        assert_eq!(get("memory.oom.group"), Some("1"));
        assert_eq!(get("pids.max"), Some("1024")); // max(4*256, 1024)
        assert_eq!(get("cpuset.cpus"), Some("0,1,2,3"));
    }

    #[test]
    fn cpu_quota_knob_emits_cpu_max() {
        let cfg = CgroupConfig {
            cpu_quota: true,
            ..CgroupConfig::default()
        };
        let files = files_for(&cfg, 4, 0, &[]);
        assert_eq!(
            files
                .iter()
                .find(|(n, _)| *n == "cpu.max")
                .map(|(_, v)| v.as_str()),
            Some("400000 100000")
        );
    }

    #[test]
    fn headroom_emits_a_lower_memory_high_than_memory_max() {
        let cfg = CgroupConfig {
            allowed_ram_percent: 150,
            ..CgroupConfig::default()
        };
        let files = files_for(&cfg, 1, 1024, &[]);
        let get = |k: &str| files.iter().find(|(n, _)| *n == k).map(|(_, v)| v.as_str());
        let high = (1024u64 * 1024 * 1024).to_string();
        let max = (1536u64 * 1024 * 1024).to_string();
        assert_eq!(get("memory.high"), Some(high.as_str()));
        assert_eq!(get("memory.max"), Some(max.as_str()));
    }

    #[test]
    fn omits_memory_and_swap_for_an_unbounded_job_with_no_ceiling() {
        let files = files_for(&CgroupConfig::default(), 1, 0, &[]);
        let has = |k: &str| files.iter().any(|(n, _)| *n == k);
        assert!(!has("memory.max"));
        assert!(!has("memory.high"));
        assert!(!has("memory.swap.max"));
        assert!(!has("cpuset.cpus"));
        assert!(has("pids.max"));
    }

    #[test]
    fn writes_the_node_ceiling_for_a_job_with_no_memory_request() {
        let files = files_for_with_ceiling(&CgroupConfig::default(), 1, 0, 4096, &[]);
        let get = |k: &str| files.iter().find(|(n, _)| *n == k).map(|(_, v)| v.as_str());
        let expect_mem = (4096u64 * 1024 * 1024).to_string();
        assert_eq!(get("memory.max"), Some(expect_mem.as_str()));
        assert_eq!(get("memory.high"), Some(expect_mem.as_str()));
    }

    #[test]
    fn oom_kill_job_can_be_turned_off() {
        let cfg = CgroupConfig {
            oom_kill_job: false,
            ..CgroupConfig::default()
        };
        let files = files_for(&cfg, 1, 1024, &[]);
        assert!(!files.iter().any(|(n, _)| *n == "memory.oom.group"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn container_launch_json(extra: &str) -> String {
        format!(
            r#"{{"config":{{"image":"docker://img","uid":1000,"gid":1000,
                "username":"u","home_dir":"/home/u"}},"rootfs":"/r"{extra}}}"#
        )
    }

    #[test]
    fn a_launch_from_an_agent_before_the_script_moved_reads_it_from_tmp() {
        let old_agent: ContainerLaunchConfig =
            serde_json::from_str(&container_launch_json("")).expect("legacy launch config");
        assert_eq!(old_agent.entry_script(83), "/tmp/spur_job_83.sh");

        let new_agent: ContainerLaunchConfig =
            serde_json::from_str(&container_launch_json(r#","entry_script_dir":"/.spur""#))
                .expect("current launch config");
        assert_eq!(new_agent.entry_script(83), "/.spur/spur_job_83.sh");
    }

    #[test]
    fn a_new_launch_config_names_the_reserved_script_directory() {
        let launch: ContainerLaunchConfig =
            serde_json::from_str(&container_launch_json("")).expect("launch config");
        let launch = ContainerLaunchConfig::new(launch.config, launch.rootfs);
        assert_eq!(launch.entry_script(7), "/.spur/spur_job_7.sh");
    }

    #[test]
    fn a_prolog_gets_the_stable_ids_of_the_jobs_gpus() {
        let mut cfg = launch_cfg_for_paths(1, "job", "spur", "node-a");
        cfg.devices = spur_devices::DeviceSelection::new()
            .with("gpu", vec![327680])
            .with("vnic", vec![0x900]);
        cfg.host_device_plan = Some(spur_devices::inject::HostInjectionPlan {
            env: [("SPUR_JOB_GPUS".to_string(), "0".to_string())].into(),
            ..Default::default()
        });
        let ctx = prolog_context(&cfg);
        assert_eq!(ctx.gpu_devices, vec![327680]);
        assert_eq!(ctx.script_context, "prolog_slurmd");
    }

    #[test]
    fn step_output_enospc_under_the_owned_root_is_a_node_fault() {
        let path = Path::new("/var/spool/spur/job9/step0.out");
        let err = step_output_open_error(path, std::io::Error::from_raw_os_error(libc::ENOSPC));
        assert!(matches!(err, LaunchError::NodeFault(_)));
        let reason = err.drain_reason().expect("node fault must drain");
        assert!(reason.contains("No space left on device"), "{reason}");
    }

    #[test]
    fn step_output_error_outside_the_owned_root_does_not_drain() {
        let path = std::env::temp_dir().join("spur-test").join("step0.out");
        let err = step_output_open_error(&path, std::io::Error::from_raw_os_error(libc::ENOSPC));
        assert!(matches!(err, LaunchError::Other(_)));
        assert!(err.drain_reason().is_none());
    }

    #[test]
    fn step_output_edquot_never_drains_even_under_the_owned_root() {
        let path = Path::new("/var/spool/spur/job9/step0.out");
        let err = step_output_open_error(path, std::io::Error::from_raw_os_error(libc::EDQUOT));
        assert!(matches!(err, LaunchError::Other(_)));
        assert!(err.drain_reason().is_none());
    }

    #[test]
    fn purging_one_step_leaves_its_siblings_output() {
        let root = tempfile::tempdir().expect("spool root");
        let job_dir = root.path().join("job771");
        std::fs::create_dir_all(&job_dir).expect("job spool");
        let mine = job_dir.join("step0.out");
        let sibling = job_dir.join("step1.out");
        std::fs::write(&mine, "mine").expect("mine");
        std::fs::write(&sibling, "sibling").expect("sibling");

        cleanup_step_spool_under(&[root.path().to_path_buf()], 771, 0);

        assert!(!mine.exists(), "the step's own output is purged");
        assert!(sibling.exists(), "a live sibling's output must survive");
    }

    #[test]
    fn a_root_agent_never_falls_back_to_the_temp_spool() {
        assert_eq!(job_spool_candidates(true), vec![PathBuf::from(SPOOL_ROOT)]);
        assert_eq!(
            job_spool_candidates(false),
            vec![PathBuf::from(SPOOL_ROOT), std::env::temp_dir().join("spur")]
        );
    }

    #[test]
    fn only_a_root_owned_dir_closed_to_others_is_trusted() {
        assert!(is_root_trusted_dir(0, 0o40755));
        assert!(!is_root_trusted_dir(1000, 0o40755), "its owner");
        assert!(!is_root_trusted_dir(0, 0o40775), "a group member");
        assert!(!is_root_trusted_dir(0, 0o40757), "anyone");
    }

    #[test]
    fn reaping_a_job_clears_its_step_leaves_first() {
        // rmdir is bottom-up, so a job whose steps still have directories was
        // previously left behind entirely.
        let dir = tempfile::tempdir().expect("cgroup root");
        let job = dir.path().join("job_9_1");
        let step = job.join("step_0");
        std::fs::create_dir_all(&step).expect("step leaf");

        cleanup_cgroup(&job);

        assert!(!step.exists(), "the step leaf must be removed");
        assert!(!job.exists(), "the job node must be removed once empty");
    }

    #[test]
    fn a_steps_cgroup_is_a_leaf_under_its_job() {
        let root = Path::new("/sys/fs/cgroup/spur");
        let job = cgroup_path_for(root, 4, 1);
        let batch = step_cgroup_path_for(root, 4, 1, spur_core::step::STEP_BATCH);
        let user = step_cgroup_path_for(root, 4, 1, 0);

        // Limits live on the job; every step's processes sit one level down, so
        // two steps never share a directory.
        assert_eq!(batch.parent(), Some(job.as_path()));
        assert_eq!(user.parent(), Some(job.as_path()));
        assert_ne!(batch, user);
        // Reaping the job still reaches every step.
        assert!(user.starts_with(&job));
    }

    #[test]
    fn cgroup_path_is_scoped_to_the_attempt_not_just_the_job() {
        let root = Path::new("/sys/fs/cgroup/spur");
        let first = cgroup_path_for(root, 4, 1);
        let second = cgroup_path_for(root, 4, 2);
        assert_ne!(
            first, second,
            "a redispatch must never share a cgroup with a not-yet-reaped prior attempt"
        );
        // Nor sit beneath it: reaping is recursive, so a stale attempt's cancel
        // would take a live one with it.
        assert!(
            !second.starts_with(&first),
            "{second:?} nested under {first:?}"
        );
    }

    #[test]
    fn cgroup_signal_delivers_to_every_tracked_pid() {
        use std::os::unix::process::ExitStatusExt;

        let cgroup = tempfile::tempdir().expect("cgroup directory");
        let mut child = std::process::Command::new("sleep")
            .arg("5")
            .spawn()
            .expect("spawn sleep");
        std::fs::write(cgroup.path().join("cgroup.procs"), child.id().to_string())
            .expect("seed cgroup.procs");

        let signaled =
            cgroup_signal(cgroup.path(), Signal::SIGKILL).expect("signal every tracked pid");

        assert_eq!(signaled, 1);
        let status = child.wait().expect("wait for signaled child");
        assert_eq!(status.signal(), Some(libc::SIGKILL));
    }

    #[test]
    fn cgroup_signal_except_leaves_the_named_pid_alone() {
        use std::os::unix::process::ExitStatusExt;

        let cgroup = tempfile::tempdir().expect("cgroup directory");
        let mut spared = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("spawn spared sleep");
        let mut signaled = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("spawn signaled sleep");
        std::fs::write(
            cgroup.path().join("cgroup.procs"),
            format!("{}\n{}\n", spared.id(), signaled.id()),
        )
        .expect("seed cgroup.procs");

        let count = cgroup_signal_except(cgroup.path(), Signal::SIGKILL, Some(spared.id() as i32))
            .expect("signal all but one");

        assert_eq!(count, 1);
        let status = signaled.wait().expect("wait for signaled child");
        assert_eq!(status.signal(), Some(libc::SIGKILL));
        assert!(
            spared.try_wait().expect("poll spared child").is_none(),
            "the spared pid must not have been signaled"
        );
        spared.kill().expect("clean up spared child");
        spared.wait().expect("reap spared child");
    }

    #[test]
    fn cgroup_signal_except_none_signals_everyone() {
        let cgroup = tempfile::tempdir().expect("cgroup directory");
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("spawn sleep");
        std::fs::write(cgroup.path().join("cgroup.procs"), child.id().to_string())
            .expect("seed cgroup.procs");

        let count =
            cgroup_signal_except(cgroup.path(), Signal::SIGKILL, None).expect("signal everyone");

        assert_eq!(count, 1);
        child.wait().expect("wait for signaled child");
    }

    #[test]
    fn cgroup_signal_reports_the_read_failure_when_theres_no_cgroup() {
        let missing = std::path::Path::new("/nonexistent/spur-cgroup-signal-test");
        assert!(cgroup_signal(missing, Signal::SIGTERM).is_err());
    }

    #[test]
    fn an_attemptless_cancel_names_no_live_cgroup() {
        // run_attempt is zero on a legacy cancel; a real attempt starts at one,
        // so the path it derives belongs to no running job.
        let legacy = expected_cgroup_path(5, 0);

        for attempt in 1..=4 {
            assert_ne!(legacy, expected_cgroup_path(5, attempt));
        }
    }

    #[test]
    fn a_job_or_step_cgroup_is_ours_to_reap() {
        assert!(is_own_cgroup(Path::new("/sys/fs/cgroup/spur/job_7_1")));
        assert!(is_own_cgroup(Path::new(
            "/sys/fs/cgroup/spur/job_7_1/step_0"
        )));
    }

    #[test]
    fn the_shared_root_is_never_reapable() {
        // Walking up from a job node lands here; reaping it would take out
        // every other job on the node.
        assert!(!is_own_cgroup(Path::new("/sys/fs/cgroup/spur")));
        assert!(!is_own_cgroup(Path::new("/sys/fs/cgroup")));
        assert!(!is_own_cgroup(Path::new("/")));
    }

    #[test]
    fn a_path_we_did_not_name_is_not_reapable() {
        assert!(!is_own_cgroup(Path::new("/sys/fs/cgroup/system.slice")));
        assert!(!is_own_cgroup(Path::new("/tmp/.tmpAbC123")));
    }

    struct TestDir(std::path::PathBuf);
    impl TestDir {
        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }

    #[tokio::test]
    async fn cleanup_cgroup_retries_past_a_transient_removal_failure() {
        let root = tempfile::tempdir().expect("cgroup root");
        // Named as the real thing: cleanup refuses a path that is not ours.
        let cgroup = root.path().join("job_7_1");
        std::fs::create_dir(&cgroup).expect("job cgroup");
        let cgroup = TestDir(cgroup);
        // A directory (not a plain file) at the cgroup.kill path makes the
        // write fail, so cleanup_cgroup falls back to the per-pid sweep and
        // this blocker is the only thing standing in remove_dir's way.
        let blocker = cgroup.path().join("cgroup.kill");
        std::fs::create_dir(&blocker).expect("seed blocker directory");

        let blocker_removed = blocker.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(25));
            std::fs::remove_dir(&blocker_removed).expect("clear blocker");
        });

        cleanup_cgroup(cgroup.path());

        assert!(
            !cgroup.path().exists(),
            "cleanup_cgroup must retry past a transient removal failure"
        );
    }

    #[test]
    fn decode_wait_status_splits_exit_and_signal() {
        use nix::sys::wait::WaitStatus;
        use nix::unistd::Pid;
        let p = Pid::from_raw(1);
        assert_eq!(decode_wait_status(WaitStatus::Exited(p, 7)), (7, 0));
        assert_eq!(
            decode_wait_status(WaitStatus::Signaled(
                p,
                nix::sys::signal::Signal::SIGKILL,
                false
            )),
            (0, 9)
        );
        assert_eq!(
            decode_wait_status(WaitStatus::Signaled(
                p,
                nix::sys::signal::Signal::SIGTERM,
                false
            )),
            (0, 15)
        );
        assert_eq!(decode_wait_status(WaitStatus::StillAlive), (-1, 0));
    }

    // ── launch error classification / node drain ─────────────────

    fn disk_full_error(context: &str) -> anyhow::Error {
        // Same shape the production paths produce: an io::Error from the
        // filesystem, wrapped by the call site's .context().
        anyhow::Error::new(std::io::Error::from_raw_os_error(libc::ENOSPC))
            .context(context.to_owned())
    }

    fn owned_spool() -> PathBuf {
        PathBuf::from(SPOOL_ROOT).join("job1")
    }

    fn fallback_spool() -> PathBuf {
        std::env::temp_dir().join("spur").join("job1")
    }

    #[test]
    fn spool_disk_exhaustion_is_a_node_fault_and_drains() {
        // create_job_spool_dir / write_spool_scratch target SPOOL_ROOT, which
        // spurd owns, so a full filesystem there condemns the node.
        let err = classify_spool_error(
            &owned_spool(),
            Path::new(SPOOL_ROOT),
            disk_full_error("create job spool dir"),
        );
        assert!(matches!(err, LaunchError::NodeFault(_)));
        let reason = err.drain_reason().expect("node fault must drain");
        assert!(reason.contains("No space left on device"), "{reason}");
    }

    #[test]
    fn a_full_temp_fallback_spool_does_not_drain() {
        // The fallback root is world-writable, so any single job can fill it.
        // Draining on that would let one runaway job walk the cluster, taking
        // out every node the scheduler retries it on.
        let err = classify_spool_error(
            &fallback_spool(),
            Path::new(SPOOL_ROOT),
            disk_full_error("write job script"),
        );
        assert!(matches!(err, LaunchError::Other(_)));
        assert!(
            err.drain_reason().is_none(),
            "a full world-writable /tmp must never drain the node"
        );
    }

    #[test]
    fn exhausted_spool_roots_stay_classifiable_as_a_node_fault() {
        // Every candidate root failing to mkdir is what an exhausted rootfs
        // looks like, since SPOOL_ROOT and the temp fallback usually share a
        // filesystem. Formatting the errno into the message here would hide it
        // from classification, so the node would keep accepting jobs it cannot
        // launch — the retry storm this whole path exists to stop.
        let err = spool_dir_error(
            vec![
                (
                    owned_spool(),
                    std::io::Error::from_raw_os_error(libc::ENOSPC),
                ),
                (
                    fallback_spool(),
                    std::io::Error::from_raw_os_error(libc::ENOSPC),
                ),
            ],
            Some(Path::new(SPOOL_ROOT)),
        );
        assert!(matches!(err, LaunchError::NodeFault(_)));
        let reason = err.drain_reason().expect("node fault must drain");
        assert!(
            reason.contains(&owned_spool().display().to_string()),
            "the configured spool root must be the one named, got: {reason}"
        );
    }

    #[test]
    fn an_errno_rendered_into_the_message_is_not_recoverable() {
        // Why spool_dir_error keeps the io::Error as a source. Classification
        // walks the chain, so an errno turned into text is gone for good; this
        // is how the all-roots-failed path used to lose node faults.
        let flattened = anyhow::anyhow!(
            "failed to create job spool dir: {:?}",
            std::io::Error::from_raw_os_error(libc::ENOSPC)
        );
        assert!(
            !is_node_fault_io_error(&flattened),
            "an errno in the message text must not be mistaken for a real source"
        );
    }

    #[test]
    fn every_failed_spool_candidate_is_named() {
        // The candidate that decides the classification is often not the one that
        // blocked. A stray file at the temp fallback reads as ENOTDIR there while the
        // owned root reports EACCES, and naming only the owned root sends the reader
        // to a path that is merely unwritable-by-design on a rootless agent.
        let err = spool_dir_error(
            vec![
                (
                    owned_spool(),
                    std::io::Error::from_raw_os_error(libc::EACCES),
                ),
                (
                    fallback_spool(),
                    std::io::Error::from_raw_os_error(libc::ENOTDIR),
                ),
            ],
            Some(Path::new(SPOOL_ROOT)),
        );
        let text = err.to_string();
        assert!(
            text.contains(&owned_spool().display().to_string()),
            "the owned root must still be named, got: {text}"
        );
        assert!(
            text.contains(&fallback_spool().display().to_string()),
            "the fallback that actually blocked must be named too, got: {text}"
        );
        let eacces = std::io::Error::from_raw_os_error(libc::EACCES).to_string();
        let enotdir = std::io::Error::from_raw_os_error(libc::ENOTDIR).to_string();
        assert!(
            text.contains(&format!("{}: {enotdir}", fallback_spool().display()))
                && text.ends_with(&format!("{}: {eacces}", owned_spool().display()))
                && text.matches(&eacces).count() == 1,
            "each candidate must carry its own errno once, got: {text}"
        );
    }

    #[test]
    fn a_single_spool_candidate_keeps_the_plain_message() {
        assert_eq!(
            spool_failure_context(&owned_spool(), &[]),
            format!("create job spool dir {}", owned_spool().display())
        );
    }

    #[test]
    fn two_spool_candidates_name_the_other_first_with_its_errno() {
        let enotdir = std::io::Error::from_raw_os_error(libc::ENOTDIR);
        assert_eq!(
            spool_failure_context(
                &owned_spool(),
                &[(
                    fallback_spool(),
                    std::io::Error::from_raw_os_error(libc::ENOTDIR)
                )]
            ),
            format!(
                "create job spool dir, tried 2 candidates: {}: {enotdir}; {}",
                fallback_spool().display(),
                owned_spool().display()
            )
        );
    }

    #[test]
    fn three_spool_candidates_keep_their_order_before_the_chosen_one() {
        let third = PathBuf::from("/scratch/spur/job1");
        let enotdir = std::io::Error::from_raw_os_error(libc::ENOTDIR);
        let enospc = std::io::Error::from_raw_os_error(libc::ENOSPC);
        assert_eq!(
            spool_failure_context(
                &owned_spool(),
                &[
                    (
                        fallback_spool(),
                        std::io::Error::from_raw_os_error(libc::ENOTDIR)
                    ),
                    (
                        third.clone(),
                        std::io::Error::from_raw_os_error(libc::ENOSPC)
                    ),
                ]
            ),
            format!(
                "create job spool dir, tried 3 candidates: {}: {enotdir}; {}: {enospc}; {}",
                fallback_spool().display(),
                third.display(),
                owned_spool().display()
            )
        );
    }

    #[test]
    fn a_failure_confined_to_the_fallback_root_does_not_drain() {
        // Only the world-writable fallback failed. The node's own spool is
        // fine, so this is a job failure, not grounds for taking the node out
        // of service. This is the path check doing the work, not the errno.
        let err = spool_dir_error(
            vec![(
                fallback_spool(),
                std::io::Error::from_raw_os_error(libc::ENOSPC),
            )],
            Some(Path::new(SPOOL_ROOT)),
        );
        assert!(matches!(err, LaunchError::Other(_)));
        assert!(err.drain_reason().is_none());
    }

    #[test]
    fn an_error_with_no_io_source_never_drains() {
        // Everything under the owned root drains except EDQUOT, so the errno
        // check is what keeps a plain anyhow error out. Without it a container
        // or config problem would start condemning nodes.
        let err = classify_spool_error(
            &owned_spool(),
            Path::new(SPOOL_ROOT),
            anyhow::anyhow!("spool root not configured"),
        );
        assert!(matches!(err, LaunchError::Other(_)));
        assert!(err.drain_reason().is_none());
    }

    #[test]
    fn a_permission_failure_on_the_owned_spool_root_is_a_node_fault() {
        // The spool tree is root-owned and every path under it is built by
        // spurd from the job id, so a submission cannot steer the errno. EACCES
        // there means the node is misconfigured or its filesystem is broken,
        // and leaving it eligible just feeds it more jobs to fail.
        let err = spool_dir_error(
            vec![(
                owned_spool(),
                std::io::Error::from_raw_os_error(libc::EACCES),
            )],
            Some(Path::new(SPOOL_ROOT)),
        );
        assert!(matches!(err, LaunchError::NodeFault(_)));
        assert!(err.drain_reason().is_some());
    }

    #[test]
    fn a_hardware_io_error_on_the_owned_spool_root_is_a_node_fault() {
        let err = classify_spool_error(
            &owned_spool(),
            Path::new(SPOOL_ROOT),
            anyhow::Error::new(std::io::Error::from_raw_os_error(libc::EIO))
                .context("write job script"),
        );
        assert!(matches!(err, LaunchError::NodeFault(_)));
    }

    #[test]
    fn read_only_spool_is_a_node_fault() {
        let err = classify_spool_error(
            &owned_spool(),
            Path::new(SPOOL_ROOT),
            anyhow::Error::new(std::io::Error::from_raw_os_error(libc::EROFS))
                .context("write job script"),
        );
        assert!(matches!(err, LaunchError::NodeFault(_)));
    }

    #[test]
    fn output_file_disk_exhaustion_does_not_drain() {
        // open_job_io writes to paths resolved against the job's work_dir,
        // which is user-controlled and frequently a shared mount. Its errors
        // reach the caller through `?`, i.e. From<anyhow::Error>, so they must
        // classify as Other: draining here would take a healthy node offline,
        // and the scheduler would then repeat it on every remaining node.
        let err: LaunchError = disk_full_error("failed to open job output files").into();
        assert!(matches!(err, LaunchError::Other(_)));
        assert!(
            err.drain_reason().is_none(),
            "a full user filesystem must never drain the node"
        );
    }

    #[test]
    fn user_quota_exhaustion_is_not_a_node_fault() {
        // EDQUOT is a property of a user on a shared filesystem, not of the
        // node, and no quota applies to the root-owned spool tree.
        let err = classify_spool_error(
            &owned_spool(),
            Path::new(SPOOL_ROOT),
            anyhow::Error::new(std::io::Error::from_raw_os_error(libc::EDQUOT))
                .context("write job script"),
        );
        assert!(matches!(err, LaunchError::Other(_)));
        assert!(err.drain_reason().is_none());
    }

    #[test]
    fn a_spool_failure_with_no_errno_does_not_drain() {
        let err = classify_spool_error(
            &owned_spool(),
            Path::new(SPOOL_ROOT),
            anyhow::anyhow!("container image not found"),
        );
        assert!(matches!(err, LaunchError::Other(_)));
        assert!(err.drain_reason().is_none());
    }

    #[test]
    fn the_agent_does_not_self_drain_on_a_prolog_failure() {
        // The drain still happens, but the controller issues it, so it can pair
        // it with the hold. An agent-side drain would retry the job elsewhere
        // and walk a job-caused failure across the cluster.
        let err = LaunchError::PrologFailed(anyhow::anyhow!("exit status 1"));
        assert!(err.drain_reason().is_none());
        assert_eq!(
            err.to_string(),
            "prolog failed: exit status 1",
            "this text reaches the controller as the launch error and becomes \
             the drain reason there, so it must not be double-prefixed"
        );
    }

    // These exercise the in-process (non-fork) branch of the helpers: as a
    // non-root test runner, should_run_as_user() is false, so no privilege drop
    // or fork happens and behaviour is deterministic regardless of the test uid.

    #[test]
    fn create_dir_as_user_creates_full_tree() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("a/b/c");
        let uid = nix::unistd::getuid().as_raw();
        let gid = nix::unistd::getgid().as_raw();
        assert!(create_dir_as_user(&nested, uid, gid));
        assert!(nested.is_dir());
        // Idempotent over an existing tree.
        assert!(create_dir_as_user(&nested, uid, gid));
    }

    #[test]
    fn resolve_effective_work_dir_uses_the_submitted_path_when_creatable() {
        let dir = tempfile::tempdir().unwrap();
        let work_dir = dir.path().join("job-work-dir");
        let uid = nix::unistd::getuid().as_raw();
        let gid = nix::unistd::getgid().as_raw();

        let resolved = resolve_effective_work_dir(1, 1, &work_dir.to_string_lossy(), uid, gid);

        assert_eq!(resolved, work_dir.to_string_lossy());
        assert!(work_dir.is_dir());
    }

    #[test]
    fn resolve_effective_work_dir_treats_empty_as_unset_not_already_resolved() {
        // create_dir_all("") is a silent no-op success, so an empty work_dir
        // must not be mistaken for an already-usable path.
        let uid = nix::unistd::getuid().as_raw();
        let gid = nix::unistd::getgid().as_raw();

        let resolved = resolve_effective_work_dir(9001, 2, "", uid, gid);

        let expected = std::env::temp_dir().join("spur-job_9001_2");
        assert_eq!(resolved, expected.to_string_lossy());
        assert!(expected.is_dir());
        std::fs::remove_dir(&expected).ok();
    }

    #[test]
    fn resolve_effective_work_dir_falls_back_to_a_scoped_scratch_dir_not_bare_tmp() {
        // A path nested under a plain file can never be created — deterministic,
        // uid-independent way to force the fallback branch.
        let blocker = tempfile::NamedTempFile::new().unwrap();
        let unusable_work_dir = blocker.path().join("subdir");
        let uid = nix::unistd::getuid().as_raw();
        let gid = nix::unistd::getgid().as_raw();

        let resolved =
            resolve_effective_work_dir(4242, 3, &unusable_work_dir.to_string_lossy(), uid, gid);

        let expected = std::env::temp_dir().join("spur-job_4242_3");
        assert_eq!(resolved, expected.to_string_lossy());
        assert!(expected.is_dir(), "scratch dir must actually be created");
        std::fs::remove_dir(&expected).ok();
    }

    #[test]
    fn open_job_output_creates_files_and_parent_dirs() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("sub/nested/job.out");
        let err = dir.path().join("sub/nested/job.err");
        let uid = nix::unistd::getuid().as_raw();
        let gid = nix::unistd::getgid().as_raw();
        let stdio = open_job_io(
            uid,
            gid,
            false,
            None,
            out.to_str().unwrap(),
            err.to_str().unwrap(),
        )
        .unwrap();
        let (mut of, mut ef) = (stdio.stdout, stdio.stderr);
        of.write_all(b"o").unwrap();
        ef.write_all(b"e").unwrap();
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "o");
        assert_eq!(std::fs::read_to_string(&err).unwrap(), "e");
    }

    #[test]
    fn open_job_output_append_preserves_existing_content() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("a.out");
        let err = dir.path().join("a.err");
        let uid = nix::unistd::getuid().as_raw();
        let gid = nix::unistd::getgid().as_raw();
        let (op, ep) = (out.to_str().unwrap(), err.to_str().unwrap());

        let mut of = open_job_io(uid, gid, false, None, op, ep).unwrap().stdout;
        of.write_all(b"first\n").unwrap();
        drop(of);

        let mut of = open_job_io(uid, gid, true, None, op, ep).unwrap().stdout;
        of.write_all(b"second\n").unwrap();
        drop(of);

        assert_eq!(std::fs::read_to_string(&out).unwrap(), "first\nsecond\n");
    }

    #[test]
    fn open_job_output_truncate_replaces_existing_content() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("t.out");
        let err = dir.path().join("t.err");
        let uid = nix::unistd::getuid().as_raw();
        let gid = nix::unistd::getgid().as_raw();
        let (op, ep) = (out.to_str().unwrap(), err.to_str().unwrap());

        let mut of = open_job_io(uid, gid, false, None, op, ep).unwrap().stdout;
        of.write_all(b"old content").unwrap();
        drop(of);

        let mut of = open_job_io(uid, gid, false, None, op, ep).unwrap().stdout;
        of.write_all(b"new").unwrap();
        drop(of);

        assert_eq!(std::fs::read_to_string(&out).unwrap(), "new");
    }

    // uid 0 keeps should_run_as_user() false on any runner, so these exercise the
    // in-process branch; opening stdin as the user (the forked drop) needs root.
    #[test]
    fn open_job_io_hands_back_a_readable_stdin() {
        use std::io::Read;
        let dir = tempfile::tempdir().unwrap();
        let stdin = dir.path().join("in.txt");
        std::fs::write(&stdin, b"job input\n").unwrap();
        let out = dir.path().join("j.out");
        let err = dir.path().join("j.err");

        let mut io = open_job_io(
            0,
            0,
            false,
            Some(stdin.to_str().unwrap()),
            out.to_str().unwrap(),
            err.to_str().unwrap(),
        )
        .unwrap();

        let mut read = String::new();
        io.stdin
            .as_mut()
            .expect("stdin requested")
            .read_to_string(&mut read)
            .unwrap();
        assert_eq!(read, "job input\n");
    }

    #[test]
    fn open_job_io_without_stdin_leaves_it_unset() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("j.out");
        let err = dir.path().join("j.err");

        let io = open_job_io(
            0,
            0,
            false,
            None,
            out.to_str().unwrap(),
            err.to_str().unwrap(),
        )
        .unwrap();

        assert!(io.stdin.is_none());
    }

    #[test]
    fn open_job_io_reports_a_missing_stdin_file() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("j.out");
        let err = dir.path().join("j.err");

        let result = open_job_io(
            0,
            0,
            false,
            Some(dir.path().join("absent").to_str().unwrap()),
            out.to_str().unwrap(),
            err.to_str().unwrap(),
        );

        assert!(result.is_err(), "a missing stdin file must fail the launch");
    }

    #[test]
    fn the_stdio_helper_hands_back_stdin_stdout_and_stderr_in_order() {
        use std::io::{Read, Write};
        let dir = tempfile::tempdir().unwrap();
        let stdin = dir.path().join("in.txt");
        std::fs::write(&stdin, b"job input\n").unwrap();
        let out = dir.path().join("j.out");
        let err = dir.path().join("j.err");

        let mut io = open_job_io_in_helper(
            None,
            false,
            Some(stdin.to_str().unwrap()),
            out.to_str().unwrap(),
            err.to_str().unwrap(),
        )
        .unwrap_or_else(|e| panic!("open stdio through the helper: {e:#}"));

        let mut read = String::new();
        io.stdin
            .as_mut()
            .expect("stdin requested")
            .read_to_string(&mut read)
            .unwrap();
        assert_eq!(read, "job input\n");
        io.stdout.write_all(b"o").unwrap();
        io.stderr.write_all(b"e").unwrap();
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "o");
        assert_eq!(std::fs::read_to_string(&err).unwrap(), "e");
    }

    #[test]
    fn open_job_output_shared_path_shares_offset() {
        // `srun -o file` with no `-e` makes stderr follow stdout (same path).
        // stderr must share stdout's fd (dup) so the two streams advance one
        // offset and interleave; independent offsets would clobber each other.
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let shared = dir.path().join("job.out");
        let uid = nix::unistd::getuid().as_raw();
        let gid = nix::unistd::getgid().as_raw();
        let p = shared.to_str().unwrap();

        let stdio = open_job_io(uid, gid, false, None, p, p).unwrap();
        let (mut of, mut ef) = (stdio.stdout, stdio.stderr);
        // Interleave: an out write after an err write must not overwrite it.
        of.write_all(b"out1\n").unwrap();
        of.flush().unwrap();
        ef.write_all(b"err1\n").unwrap();
        ef.flush().unwrap();
        of.write_all(b"out2\n").unwrap();
        of.flush().unwrap();
        ef.write_all(b"err2\n").unwrap();
        ef.flush().unwrap();

        let contents = std::fs::read_to_string(&shared).unwrap();
        assert_eq!(
            contents, "out1\nerr1\nout2\nerr2\n",
            "streams clobbered: {contents:?}"
        );
    }

    // uid 0 keeps should_run_as_user() false on any runner, so these exercise
    // the in-process branch deterministically; the forked drop needs root and is
    // covered the same way open_job_io's is (shared resolve_user_creds).
    #[test]
    fn append_as_user_adds_a_line_to_an_existing_stream() {
        let dir = tempfile::tempdir().unwrap();
        let stream = dir.path().join("job.err");
        std::fs::write(&stream, b"earlier output\n").unwrap();

        append_as_user(0, 0, stream.to_str().unwrap(), b"spurstepd: boom\n").unwrap();

        assert_eq!(
            std::fs::read_to_string(&stream).unwrap(),
            "earlier output\nspurstepd: boom\n"
        );
    }

    #[test]
    fn append_as_user_leaves_an_absent_stream_uncreated() {
        let dir = tempfile::tempdir().unwrap();
        let stream = dir.path().join("never-opened.err");

        append_as_user(0, 0, stream.to_str().unwrap(), b"spurstepd: boom\n").unwrap();

        assert!(
            !stream.exists(),
            "a stream the launch never opened must not be created here"
        );
    }

    // Without O_NONBLOCK both halves hang on the open, so this also guards that flag.
    #[test]
    fn a_failure_report_to_a_fifo_with_no_reader_gives_up_instead_of_blocking() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("job.err");
        nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::from_bits_truncate(0o600)).unwrap();
        let path = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();

        assert_ne!(append_as_user_child(None, &path, b"spurstepd: boom\n"), 0);
        assert!(append_as_user(0, 0, fifo.to_str().unwrap(), b"spurstepd: boom\n").is_err());
    }

    #[test]
    fn claiming_a_cgroup_dir_creates_it_when_nothing_is_there() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("job_1");
        claim_cgroup_dir(&path).expect("a fresh id must get its directory");
        assert!(path.is_dir());
    }

    #[test]
    fn claiming_a_cgroup_dir_clears_an_empty_leftover() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("job_1");
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("marker"), "stale").unwrap();
        std::fs::remove_file(path.join("marker")).unwrap();

        claim_cgroup_dir(&path).expect("an empty leftover must be cleared and remade");
        assert!(path.is_dir());
    }

    // A directory outliving its cleanup is how a live cgroup presents: rmdir fails while
    // processes remain, and adopting it would hand them this run's limits and filter.
    #[test]
    fn claiming_refuses_a_leftover_that_survives_cleanup() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("job_1");
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("occupant"), "still here").unwrap();

        let err = claim_cgroup_dir(&path).expect_err("a surviving cgroup must not be adopted");
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
    }

    // A non-root agent inheriting a root-owned leftover cgroup it cannot remove gets EEXIST from
    // the claim. Under required=false that must degrade to no isolation, not refuse the launch.
    #[test]
    fn a_nonroot_agent_degrades_when_a_leftover_cgroup_cannot_be_cleared() {
        let eexist = std::io::Error::from(std::io::ErrorKind::AlreadyExists);
        assert!(matches!(
            classify_cgroup_claim_failure(&eexist, false, false, Path::new("/x/job_1")),
            CgroupClaim::Degrade
        ));
        // A plain creation error degrades the same way for a non-root, non-required agent.
        let eperm = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        assert!(matches!(
            classify_cgroup_claim_failure(&eperm, false, false, Path::new("/x/job_1")),
            CgroupClaim::Degrade
        ));
    }

    // The safety directions the degrade must not weaken: a root agent that cannot clear a
    // leftover has live processes to reckon with, and `required` means enforce or refuse.
    #[test]
    fn a_root_or_required_agent_still_fails_on_an_unclaimable_cgroup() {
        let eexist = std::io::Error::from(std::io::ErrorKind::AlreadyExists);
        assert!(matches!(
            classify_cgroup_claim_failure(&eexist, true, false, Path::new("/x/job_1")),
            CgroupClaim::Fatal(_)
        ));
        assert!(matches!(
            classify_cgroup_claim_failure(&eexist, false, true, Path::new("/x/job_1")),
            CgroupClaim::Fatal(_)
        ));
    }

    #[test]
    fn a_job_script_is_executable_and_private() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let dir = ScratchDir::open(root.path()).unwrap();
        let uid = nix::unistd::getuid().as_raw();
        let gid = nix::unistd::getgid().as_raw();
        let path = write_spool_scratch(
            &dir,
            "spur_job.sh",
            "#!/bin/bash\necho hi\n",
            job_scratch_owner(uid, gid),
            "write job script",
        )
        .unwrap_or_else(|e| panic!("write job script: {e}"));
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "#!/bin/bash\necho hi\n"
        );
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
    }

    // Root's bash runs a joined step's script and drops privilege only inside
    // it, so a script the job could rewrite would run as root.
    #[test]
    fn a_joined_steps_launch_script_stays_roots() {
        let step = JobLaunchConfig {
            joins_parent_namespaces: true,
            uid: 1000,
            gid: 1000,
            ..holder_cfg(false)
        };
        assert_eq!(launch_script_owner(&step, true), ScratchOwner::Daemon);
    }

    #[test]
    fn a_script_the_job_runs_itself_goes_to_the_jobs_user() {
        let batch = JobLaunchConfig {
            uid: 1000,
            gid: 1000,
            ..holder_cfg(false)
        };
        assert_eq!(
            launch_script_owner(&batch, true),
            ScratchOwner::User {
                uid: 1000,
                gid: 1000
            }
        );
        assert_eq!(launch_script_owner(&batch, false), ScratchOwner::Daemon);
    }

    #[test]
    fn an_allocation_holder_is_not_isolated() {
        // PID 1 of a namespace has unhandled signals dropped by the kernel, so a
        // holder isolated that way can never be torn down.
        let cfg = holder_cfg(true);
        assert!(!would_use_namespaces(&cfg, true));

        let normal = holder_cfg(false);
        assert!(would_use_namespaces(&normal, true));
    }

    // A `--mpi=pmix` parent has no namespaces of its own, so its step joins
    // none — leaving only this term between the ranks and a fresh PID namespace
    // their server sits outside of.
    #[test]
    fn a_multi_rank_pmix_step_stays_in_the_hosts_namespaces() {
        let step = JobLaunchConfig {
            pmix_multi_task: true,
            step_id: 3,
            ..holder_cfg(false)
        };

        assert!(!would_use_namespaces(&step, true));
    }

    fn container_launch() -> ContainerLaunchConfig {
        ContainerLaunchConfig::new(
            ContainerConfig {
                image: "docker://job-image".into(),
                mounts: Vec::new(),
                workdir: None,
                name: None,
                readonly: false,
                mount_home: false,
                remap_root: false,
                gpu_devices: Vec::new(),
                environment: HashMap::new(),
                container_env: HashMap::new(),
                entrypoint: None,
                uid: 1000,
                gid: 1000,
                username: "spur".into(),
                home_dir: "/home/spur".into(),
                device_plan: None,
                withheld_socket: None,
            },
            PathBuf::from("/tmp/rootfs"),
        )
    }

    #[test]
    fn a_batch_job_under_unshare_tracks_a_launcher() {
        assert_eq!(
            TrackedProcess::of_launch(&holder_cfg(false), true),
            TrackedProcess::Launcher
        );
    }

    #[test]
    fn a_step_entering_its_jobs_namespaces_tracks_a_launcher() {
        let step = JobLaunchConfig {
            joins_parent_namespaces: true,
            step_id: 3,
            ..holder_cfg(false)
        };
        assert_eq!(
            TrackedProcess::of_launch(&step, true),
            TrackedProcess::Launcher
        );
    }

    #[test]
    fn a_container_job_tracks_a_launcher_with_or_without_root() {
        let container = JobLaunchConfig {
            container: Some(container_launch()),
            ..holder_cfg(false)
        };
        assert_eq!(
            TrackedProcess::of_launch(&container, true),
            TrackedProcess::Launcher
        );
        assert_eq!(
            TrackedProcess::of_launch(&container, false),
            TrackedProcess::Launcher
        );
    }

    #[test]
    fn a_launch_without_a_launcher_tracks_the_workload() {
        let pmix = JobLaunchConfig {
            pmix_multi_task: true,
            ..holder_cfg(false)
        };
        assert_eq!(
            TrackedProcess::of_launch(&holder_cfg(false), false),
            TrackedProcess::Workload,
            "rootless batch job"
        );
        assert_eq!(
            TrackedProcess::of_launch(&holder_cfg(true), true),
            TrackedProcess::Workload,
            "allocation holder"
        );
        assert_eq!(
            TrackedProcess::of_launch(&pmix, true),
            TrackedProcess::Workload,
            "multi-rank pmix wrapper"
        );
    }

    #[test]
    fn a_launcher_is_spared_every_signal_but_kill_and_cont() {
        for sig in [
            Signal::SIGTERM,
            Signal::SIGUSR1,
            Signal::SIGHUP,
            Signal::SIGSTOP,
        ] {
            assert!(TrackedProcess::Launcher.spares_launcher(sig), "{sig:?}");
            assert!(!TrackedProcess::Workload.spares_launcher(sig), "{sig:?}");
        }
        for sig in [Signal::SIGKILL, Signal::SIGCONT] {
            assert!(!TrackedProcess::Launcher.spares_launcher(sig), "{sig:?}");
        }
    }

    #[test]
    fn an_unprivileged_launch_is_never_isolated() {
        assert!(!would_use_namespaces(&holder_cfg(false), false));
    }

    #[test]
    fn a_step_does_not_reuse_the_jobs_script_path() {
        // A step overwriting the job's script corrupts it under a running bash.
        assert_ne!(
            launch_script_name(0),
            launch_script_name(spur_core::step::STEP_BATCH)
        );
        assert_ne!(
            namespace_wrapper_name(0),
            namespace_wrapper_name(spur_core::step::STEP_BATCH)
        );
    }

    #[test]
    fn two_steps_of_one_job_get_different_scripts() {
        assert_ne!(launch_script_name(0), launch_script_name(1));
        assert_ne!(namespace_wrapper_name(0), namespace_wrapper_name(1));
    }

    #[test]
    fn a_jobs_own_steps_keep_the_original_script_names() {
        for owning in [spur_core::step::STEP_BATCH, spur_core::step::STEP_EXTERN] {
            assert_eq!(launch_script_name(owning), "spur_job.sh");
            assert_eq!(namespace_wrapper_name(owning), "spur_ns.sh");
        }
    }

    // A terminal placeholder owns no workload of its own, so it must not
    // collide with the batch step's script the way it used to.
    #[test]
    fn a_terminal_placeholder_gets_its_own_script_name() {
        let interactive = spur_core::step::STEP_INTERACTIVE;
        assert_ne!(launch_script_name(interactive), "spur_job.sh");
        assert_ne!(namespace_wrapper_name(interactive), "spur_ns.sh");
    }

    // The wrapper is the launch script and runs the user script beside it, so one
    // overwriting the other makes the wrapper run itself.
    #[test]
    fn the_user_script_never_takes_the_launch_scripts_name() {
        for step in [
            spur_core::step::STEP_BATCH,
            spur_core::step::STEP_INTERACTIVE,
            0,
            1,
        ] {
            assert_ne!(user_script_name(step), launch_script_name(step));
            assert_ne!(user_script_name(step), namespace_wrapper_name(step));
        }
        assert_ne!(user_script_name(0), user_script_name(1));
    }

    #[test]
    fn a_staged_user_script_is_private_and_in_the_job_spool() {
        use std::os::unix::fs::PermissionsExt;
        let uid = nix::unistd::getuid().as_raw();
        let gid = nix::unistd::getgid().as_raw();
        let job_id: JobId = 987_654_322;
        let root = tempfile::tempdir().unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let roots = vec![root.path().to_owned()];
        let path = stage_user_script_under(
            &roots,
            job_id,
            spur_core::step::STEP_BATCH,
            "echo hi\n",
            uid,
            gid,
        )
        .unwrap_or_else(|e| panic!("stage user script: {e}"));
        let spool = create_job_spool_dir_under(&roots, job_id, uid, gid)
            .unwrap_or_else(|e| panic!("create spool dir: {e}"));

        assert_eq!(path.parent(), Some(spool.path()));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "echo hi\n");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
        crate::spool_fs::cleanup_job_spool_under(root.path(), job_id).unwrap();
        assert!(!path.exists());
    }

    fn runner_ids() -> (u32, u32) {
        (
            nix::unistd::getuid().as_raw(),
            nix::unistd::getgid().as_raw(),
        )
    }

    // Slurm's batch dir: the job reaches it through its group but cannot create
    // entries in it, so nothing it plants can redirect a root write.
    #[test]
    fn a_job_spool_dir_is_closed_to_other_users() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().expect("spool root");
        let (uid, gid) = runner_ids();
        let dir = create_job_spool_dir_under(&[root.path().to_path_buf()], 41, uid, gid)
            .unwrap_or_else(|e| panic!("create spool dir: {e}"));
        let mode = std::fs::metadata(dir.path()).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o750);
    }

    #[test]
    fn a_symlinked_job_spool_dir_is_refused_as_a_node_fault() {
        let root = tempfile::tempdir().expect("spool root");
        let elsewhere = tempfile::tempdir().expect("link target");
        std::os::unix::fs::symlink(elsewhere.path(), root.path().join("job42")).unwrap();
        let (uid, gid) = runner_ids();
        let err = match create_job_spool_dir_under(&[root.path().to_path_buf()], 42, uid, gid) {
            Ok(_) => panic!("a symlinked job folder must not be used"),
            Err(err) => err,
        };
        assert!(matches!(err, LaunchError::NodeFault(_)), "{err}");
    }

    #[test]
    fn step_output_files_replace_a_planted_symlink() {
        let root = tempfile::tempdir().expect("spool root");
        let outside = tempfile::tempdir().expect("link target");
        let target = outside.path().join("target");
        std::fs::write(&target, "ORIGINAL").unwrap();
        let job_dir = root.path().join("job43");
        std::fs::create_dir(&job_dir).unwrap();
        std::os::unix::fs::symlink(&target, job_dir.join("step0.out")).unwrap();
        let (uid, gid) = runner_ids();

        let files = open_step_output_files_under(&[root.path().to_path_buf()], 43, 0, uid, gid)
            .unwrap_or_else(|e| panic!("open step output: {e}"));
        drop(files);

        assert_eq!(std::fs::read_to_string(&target).unwrap(), "ORIGINAL");
    }

    #[test]
    fn a_jobs_container_sees_its_spool_folder_read_only_at_the_host_path() {
        let root = tempfile::tempdir().expect("spool root");
        let dir = ScratchDir::open(root.path()).unwrap();

        let mount = job_spool_mount(&dir);

        let folder = root.path().display().to_string();
        assert_eq!(
            mount.source,
            crate::container::MountFrom::Host(folder.clone())
        );
        assert_eq!(
            mount.target, folder,
            "generated wrappers name their scripts by host path"
        );
        assert!(
            mount.readonly,
            "the job must not write its spool through it"
        );
    }

    #[test]
    fn a_spool_write_keeps_the_errno_downcastable() {
        // Classification walks the chain for a real io::Error, so an errno
        // flattened into text would quietly stop broken nodes draining.
        let root = tempfile::tempdir().expect("spool root");
        let dir = crate::scratch::ScratchDir::open(root.path()).unwrap();
        let past_name_max = "x".repeat(300);
        let err = match write_spool_scratch(
            &dir,
            &past_name_max,
            "#!/bin/sh\n",
            crate::scratch::ScratchOwner::Daemon,
            "write job script",
        ) {
            Ok(_) => panic!("a name past NAME_MAX cannot be created"),
            Err(
                LaunchError::Other(e)
                | LaunchError::NodeFault(e)
                | LaunchError::PrologFailed(e)
                | LaunchError::AfterSpawn(e),
            ) => e,
        };
        assert!(
            err.chain()
                .any(|c| c.downcast_ref::<std::io::Error>().is_some()),
            "the io::Error must survive as a source, not be flattened into text"
        );
    }

    #[test]
    fn job_spool_dir_round_trips_create_and_cleanup() {
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::process::CommandExt;
        const CHILD: &str = "SPUR_SPOOL_ROOT_UMASK_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command
                .args([
                    "--exact",
                    "executor::tests::job_spool_dir_round_trips_create_and_cleanup",
                ])
                .env(CHILD, "1");
            unsafe {
                command.pre_exec(|| {
                    libc::umask(0o002);
                    Ok(())
                });
            }
            let output = command.output().expect("isolated spool creation test");
            assert!(
                output.status.success(),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let uid = nix::unistd::getuid().as_raw();
        let gid = nix::unistd::getgid().as_raw();
        let job_id: JobId = 987_654_321;
        let parent = tempfile::tempdir().unwrap();
        std::fs::set_permissions(parent.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let intermediate = parent.path().join("nested");
        let root = intermediate.join("spool");
        let roots = vec![root.clone()];
        // LaunchError has no Debug impl on purpose (it must not be convertible
        // back into an anyhow::Error), so report it through Display.
        let dir = create_job_spool_dir_under(&roots, job_id, uid, gid)
            .unwrap_or_else(|e| panic!("create spool dir: {e}"));
        assert_eq!(
            std::fs::metadata(&root).unwrap().permissions().mode() & 0o777,
            0o755
        );
        assert_eq!(
            std::fs::metadata(&intermediate)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o755
        );
        assert_eq!(
            std::fs::metadata(parent.path())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert!(dir.path().is_dir());
        write_spool_scratch(
            &dir,
            "spur_job.sh",
            "x",
            job_scratch_owner(uid, gid),
            "write job script",
        )
        .unwrap_or_else(|e| panic!("write job script: {e}"));
        crate::spool_fs::cleanup_job_spool_under(&root, job_id).unwrap();
        assert!(!dir.path().exists());
    }

    #[test]
    fn an_existing_unsafe_spool_root_keeps_its_mode_and_contents() {
        use std::os::unix::fs::PermissionsExt;
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("spool");
        std::fs::create_dir(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o775)).unwrap();
        std::fs::write(root.join("sentinel"), "preserved").unwrap();
        let (uid, gid) = runner_ids();
        let dir = create_job_spool_dir_under(std::slice::from_ref(&root), 41, uid, gid)
            .unwrap_or_else(|e| panic!("create spool dir: {e}"));
        std::fs::write(dir.join("sentinel"), "job data").unwrap();

        let error = crate::spool_fs::cleanup_job_spool_under(&root, 41).unwrap_err();

        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
        assert_eq!(
            std::fs::metadata(&root).unwrap().permissions().mode() & 0o777,
            0o775
        );
        assert_eq!(
            std::fs::read_to_string(root.join("sentinel")).unwrap(),
            "preserved"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("sentinel")).unwrap(),
            "job data"
        );
    }

    #[test]
    fn an_existing_symlinked_spool_root_supports_creation_and_cleanup() {
        use std::os::unix::fs::PermissionsExt;
        let parent = tempfile::tempdir().unwrap();
        let target = parent.path().join("target");
        let root = parent.path().join("spool");
        std::fs::create_dir(&target).unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(target.join("sentinel"), "preserved").unwrap();
        std::os::unix::fs::symlink(&target, &root).unwrap();
        let (uid, gid) = runner_ids();
        let dir = create_job_spool_dir_under(std::slice::from_ref(&root), 41, uid, gid)
            .unwrap_or_else(|e| panic!("create spool dir: {e}"));
        std::fs::write(dir.join("sentinel"), "job data").unwrap();

        crate::spool_fs::cleanup_job_spool_under(&root, 41).unwrap();

        assert!(std::fs::symlink_metadata(&root)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(
            std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::read_to_string(target.join("sentinel")).unwrap(),
            "preserved"
        );
        assert!(!dir.path().exists());
    }

    // send_fds/recv_fds are process-agnostic: they pass fds over any Unix
    // socket. Exercising the SCM_RIGHTS round-trip over an in-process socketpair
    // covers the fd-passing logic without needing root or a fork.
    #[test]
    fn send_recv_fds_round_trips_an_open_file() {
        use nix::sys::socket::{socketpair, AddressFamily, SockFlag, SockType};
        use std::io::{Read, Seek, Write};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("passed.txt");
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .unwrap();
        file.write_all(b"from-sender").unwrap();

        let (a, b) = socketpair(
            AddressFamily::Unix,
            SockType::Datagram,
            None,
            SockFlag::empty(),
        )
        .unwrap();

        send_fds(a.as_raw_fd(), &[file.as_raw_fd()]).unwrap();
        let received = recv_fds::<1>(b.as_raw_fd()).unwrap();
        assert_eq!(received.len(), 1);

        // The received fd refers to the same open file description: writes made
        // through it land in the same file the sender opened.
        let mut got = std::fs::File::from(received.into_iter().next().unwrap());
        got.write_all(b"-and-more").unwrap();
        got.flush().unwrap();

        let mut contents = String::new();
        file.rewind().unwrap();
        file.read_to_string(&mut contents).unwrap();
        assert_eq!(contents, "from-sender-and-more");
    }

    #[test]
    fn recv_fds_returns_empty_when_no_fds_sent() {
        use nix::sys::socket::{sendmsg, socketpair, AddressFamily, MsgFlags, SockFlag, SockType};

        let (a, b) = socketpair(
            AddressFamily::Unix,
            SockType::Datagram,
            None,
            SockFlag::empty(),
        )
        .unwrap();

        // A payload with no ancillary data — mirrors a helper that reported
        // success framing but attached no descriptors.
        let iov = [std::io::IoSlice::new(b"F")];
        sendmsg::<()>(a.as_raw_fd(), &iov, &[], MsgFlags::empty(), None).unwrap();

        let received = recv_fds::<1>(b.as_raw_fd()).unwrap();
        assert!(received.is_empty());
    }

    fn holder_cfg(allocation_holder: bool) -> JobLaunchConfig {
        JobLaunchConfig {
            allocation_holder,
            ..launch_cfg_for_paths(1, "n", "u", "node")
        }
    }

    fn launch_cfg_for_paths(job_id: JobId, name: &str, user: &str, node: &str) -> JobLaunchConfig {
        JobLaunchConfig {
            joins_parent_namespaces: false,
            allocation_holder: false,
            step_limits: Default::default(),
            step_id: spur_core::step::STEP_BATCH,
            job_id,
            run_attempt: 1,
            mpi: String::new(),
            script: String::new(),
            work_dir: String::new(),
            task_prolog_script: None,
            task_epilog_script: None,
            name: name.to_string(),
            user: user.to_string(),
            node: node.to_string(),
            array_job_id: None,
            array_task_id: None,
            environment: HashMap::new(),
            stdout_path: String::new(),
            stderr_path: String::new(),
            stdin_path: String::new(),
            cpus: 1,
            memory_mb: 0,
            memory_ceiling_mb: 0,
            devices: spur_devices::DeviceSelection::new().with("gpu", Vec::new()),
            cpu_ids: Vec::new(),
            open_mode: None,
            uid: 0,
            gid: 0,
            container: None,
            prolog_script: None,
            partition: String::new(),
            nodelist: String::new(),
            host_device_plan: None,
            gated_rdma: Vec::new(),
            memlock: MemlockLimit::Unlimited,
            cgroup: CgroupConfig::default(),
            io_mode: LaunchIo::File,
            pmix_multi_task: false,
        }
    }

    fn gpu_env(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    /// A launch whose plan holds `gpus`, in the order the runtimes number them.
    fn gpu_plan_cfg(gpus: &[u32], plan_env: &[(&str, &str)]) -> JobLaunchConfig {
        JobLaunchConfig {
            host_device_plan: Some(spur_devices::inject::HostInjectionPlan {
                env: gpu_env(plan_env),
                gpu_ids: gpus.to_vec(),
                ..Default::default()
            }),
            ..launch_cfg_for_paths(1, "n", "u", "node")
        }
    }

    fn host_device_env(
        cfg: &JobLaunchConfig,
        job_has_device_filter: bool,
    ) -> HashMap<String, String> {
        let mut env = cfg.environment.clone();
        apply_host_device_env(&mut env, cfg, job_has_device_filter);
        env
    }

    /// The filter alone hides the other GPUs from ROCr, with or without the
    /// /dev/dri tmpfs: a PMIx wrapper and a container get no tmpfs.
    #[test]
    fn a_job_behind_its_device_filter_numbers_its_gpus_from_zero() {
        let batch = gpu_plan_cfg(
            &[2, 3],
            &[("SPUR_JOB_GPUS", "2,3"), ("ROCR_VISIBLE_DEVICES", "2,3")],
        );
        let pmix = JobLaunchConfig {
            pmix_multi_task: true,
            ..gpu_plan_cfg(
                &[2, 3],
                &[("SPUR_JOB_GPUS", "2,3"), ("ROCR_VISIBLE_DEVICES", "2,3")],
            )
        };
        let container_config: crate::container::ContainerConfig = serde_json::from_value(
            serde_json::json!({"image": "t.sqsh", "uid": 1000, "gid": 1000,
                               "username": "u", "home_dir": "/home/u"}),
        )
        .unwrap();
        let container = JobLaunchConfig {
            container: Some(ContainerLaunchConfig::new(
                container_config,
                PathBuf::from("/tmp/rootfs"),
            )),
            ..gpu_plan_cfg(
                &[2, 3],
                &[("SPUR_JOB_GPUS", "2,3"), ("ROCR_VISIBLE_DEVICES", "2,3")],
            )
        };
        for cfg in [&batch, &pmix, &container] {
            let env = host_device_env(cfg, true);
            assert_eq!(env["ROCR_VISIBLE_DEVICES"], "0,1");
            assert_eq!(env["SPUR_LOCAL_GPUS"], "0,1");
            assert_eq!(env["SPUR_JOB_GPUS"], "2,3", "the node's ids stay visible");
        }

        let unfenced = host_device_env(&batch, false);
        assert_eq!(unfenced["ROCR_VISIBLE_DEVICES"], "2,3");
        assert!(!unfenced.contains_key("SPUR_LOCAL_GPUS"));
    }

    /// The agent hands a step's node-wide ids over as they are, so they are
    /// renumbered here once: GPUs 1 and 3 must not come out as `0,0`.
    #[test]
    fn a_step_with_its_own_gpus_is_renumbered_once() {
        let step = JobLaunchConfig {
            step_id: 0,
            step_limits: StepLimits {
                gpus: Some(vec![1, 3]),
                ..Default::default()
            },
            ..gpu_plan_cfg(
                &[1, 3],
                &[("SPUR_JOB_GPUS", "1,3"), ("ROCR_VISIBLE_DEVICES", "1,3")],
            )
        };
        let env = host_device_env(&step, false);
        assert_eq!(env["ROCR_VISIBLE_DEVICES"], "0,1");
        assert_eq!(env["SPUR_LOCAL_GPUS"], "0,1");
    }

    /// With `no_gpu_env` the plan sets no selector, so a step inside a fenced
    /// batch job keeps the batch job's selector, which is already local.
    #[test]
    fn an_inherited_selector_is_not_renumbered_again() {
        let step = JobLaunchConfig {
            step_id: 0,
            step_limits: StepLimits {
                gpus: Some(vec![1, 3]),
                ..Default::default()
            },
            environment: gpu_env(&[("ROCR_VISIBLE_DEVICES", "0,1")]),
            ..gpu_plan_cfg(&[1, 3], &[("SPUR_JOB_GPUS", "1,3")])
        };
        let env = host_device_env(&step, true);
        assert_eq!(env["ROCR_VISIBLE_DEVICES"], "0,1");
        assert_eq!(env["SPUR_LOCAL_GPUS"], "0,1");
    }

    /// ROCr numbers the GPUs in KFD topology order; on some nodes GPU 2 comes
    /// before GPU 1, so a job on GPUs 1 and 2 sees GPU 1 as index 1.
    #[test]
    fn gpu_numbers_follow_the_plans_runtime_order() {
        let cfg = gpu_plan_cfg(
            &[2, 1],
            &[("SPUR_JOB_GPUS", "1,2"), ("ROCR_VISIBLE_DEVICES", "1,2")],
        );
        let env = host_device_env(&cfg, true);
        assert_eq!(env["ROCR_VISIBLE_DEVICES"], "1,0");
        assert_eq!(env["SPUR_LOCAL_GPUS"], "1,0");
    }

    #[test]
    fn test_resolve_output_path() {
        let cfg = launch_cfg_for_paths(42, "train", "alice", "node7");
        assert_eq!(
            resolve_output_path(&cfg, "/home/user", "spur-%j.out"),
            "/home/user/spur-42.out"
        );
        assert_eq!(
            resolve_output_path(&cfg, "/home/user", "/var/log/job-%j.log"),
            "/var/log/job-42.log"
        );
        assert_eq!(resolve_output_path(&cfg, "/tmp", ""), "/tmp/spur-42.out");
        // Same codes as the controller (%x/%u/%N), so reported/computed never diverge.
        assert_eq!(
            resolve_output_path(&cfg, "/tmp", "out-%x-%u-%N.log"),
            "/tmp/out-train-alice-node7.log"
        );
    }

    #[test]
    fn stderr_follows_stdout_unless_set() {
        let cfg = launch_cfg_for_paths(42, "train", "alice", "node7");
        assert_eq!(resolve_stderr_path(&cfg, "/work"), "/work/spur-42.out");

        let cfg = JobLaunchConfig {
            stdout_path: "out-%j.log".into(),
            ..cfg
        };
        assert_eq!(resolve_stderr_path(&cfg, "/work"), "/work/out-42.log");

        let cfg = JobLaunchConfig {
            stderr_path: "err-%j.log".into(),
            ..cfg
        };
        assert_eq!(resolve_stderr_path(&cfg, "/work"), "/work/err-42.log");
    }

    #[test]
    fn cgroup_oom_killed_parses_memory_events() {
        let dir = tempfile::tempdir().unwrap();
        // Missing file (no cgroup isolation) -> not OOM.
        assert!(!cgroup_oom_killed(dir.path()));
        // oom_kill 0 -> not OOM.
        std::fs::write(
            dir.path().join("memory.events"),
            "low 0\nhigh 0\nmax 5\noom 0\noom_kill 0\n",
        )
        .unwrap();
        assert!(!cgroup_oom_killed(dir.path()));
        // oom_kill > 0 -> OOM.
        std::fs::write(
            dir.path().join("memory.events"),
            "low 0\nhigh 0\nmax 12\noom 1\noom_kill 1\n",
        )
        .unwrap();
        assert!(cgroup_oom_killed(dir.path()));
    }

    #[test]
    fn test_burst_buffer_wrap_stage_in_only() {
        let script = "#!/bin/bash\necho hello\n";
        let bb = "stage_in:cp /data/model.bin /tmp/";
        let wrapped = wrap_with_burst_buffer(script, bb);
        assert!(wrapped.contains("cp /data/model.bin /tmp/ || exit 1"));
        assert!(wrapped.contains("echo hello"));
        assert!(wrapped.contains("exit $SPUR_BB_EXIT"));
    }

    #[test]
    fn test_burst_buffer_wrap_stage_out_only() {
        let script = "#!/bin/bash\necho hello\n";
        let bb = "stage_out:cp /tmp/results /data/";
        let wrapped = wrap_with_burst_buffer(script, bb);
        assert!(wrapped.contains("cp /tmp/results /data/ || true"));
        assert!(wrapped.contains("echo hello"));
    }

    #[test]
    fn test_burst_buffer_wrap_both() {
        let script = "#!/bin/bash\necho hello\n";
        let bb = "stage_in:cp /data/in.bin /tmp/;stage_out:cp /tmp/out.bin /data/";
        let wrapped = wrap_with_burst_buffer(script, bb);
        assert!(wrapped.contains("cp /data/in.bin /tmp/ || exit 1"));
        assert!(wrapped.contains("cp /tmp/out.bin /data/ || true"));
        // Stage-in should come before user script, stage-out after
        let stage_in_pos = wrapped.find("stage-in").unwrap();
        let user_pos = wrapped.find("User script").unwrap();
        let stage_out_pos = wrapped.find("stage-out").unwrap();
        assert!(stage_in_pos < user_pos);
        assert!(user_pos < stage_out_pos);
    }

    #[test]
    fn test_burst_buffer_empty_passthrough() {
        let script = "#!/bin/bash\necho hello\n";
        let wrapped = wrap_with_burst_buffer(script, "");
        assert_eq!(wrapped, script);
    }

    #[test]
    fn test_burst_buffer_capacity_directive_ignored_by_wrapper() {
        // The controller consumes `capacity=NNN`; the agent's stage wrapper must
        // ignore it (it's not a stage_in/stage_out command) and only act on the
        // stage directive. The shared parser owns the capacity grammar.
        let script = "#!/bin/bash\necho run\n";
        let bb = "capacity=128;stage_in:cp /data /tmp";
        let wrapped = wrap_with_burst_buffer(script, bb);
        assert!(wrapped.contains("cp /data /tmp"));
        assert!(!wrapped.contains("capacity=128"));
        assert_eq!(spur_core::burst_buffer::parse_capacity_gb(bb), 128);
    }

    #[test]
    fn test_burst_buffer_capacity_only_is_passthrough() {
        // A BB spec with only a capacity reservation (no stage commands) leaves
        // the script unwrapped — there is nothing for the agent to run.
        let script = "#!/bin/bash\necho run\n";
        let wrapped = wrap_with_burst_buffer(script, "capacity=64");
        assert_eq!(wrapped, script);
    }

    /// When uid > 0, the wrapper must drop privilege via setpriv
    /// *after* the mounts (which need CAP_SYS_ADMIN). Dropping priv before
    /// unshare would cause unshare(2) to fail with EPERM.
    #[test]
    fn test_namespace_wrapper_drops_priv_via_setpriv() {
        let script = PathBuf::from("/work/.spur_job_42.sh");
        let wrapper = build_namespace_wrapper(1000, 1000, &[], &script);

        // setpriv must appear with both --reuid and --regid plus --init-groups
        // (so video/render supplementary groups are picked up for GPU access).
        assert!(
            wrapper.contains("setpriv --reuid=1000 --regid=1000 --init-groups"),
            "wrapper missing setpriv invocation: {wrapper}"
        );
        // The setpriv exec must be the *last* exec, after the mount commands.
        let mount_pos = wrapper.find("mount -t proc").expect("missing proc mount");
        let setpriv_pos = wrapper.find("setpriv").expect("missing setpriv");
        assert!(
            mount_pos < setpriv_pos,
            "mounts must run before priv drop:\n{wrapper}"
        );
        // No bare `exec /bin/bash` slip-through that would run as root.
        assert!(
            !wrapper.contains("exec /bin/bash /work"),
            "uid>0 wrapper must not exec bash directly as root:\n{wrapper}"
        );
    }

    /// When uid == 0 (root job), no priv drop is needed and the wrapper exec's
    /// bash directly.
    #[test]
    fn test_namespace_wrapper_root_no_setpriv() {
        let script = PathBuf::from("/work/.spur_job_7.sh");
        let wrapper = build_namespace_wrapper(0, 0, &[], &script);

        assert!(
            !wrapper.contains("setpriv"),
            "root job should not invoke setpriv:\n{wrapper}"
        );
        assert!(
            wrapper.contains("exec /bin/bash /work/.spur_job_7.sh"),
            "root wrapper should exec the job script directly:\n{wrapper}"
        );
    }

    /// GPU device restriction lines are emitted for each allocated DRI device.
    #[test]
    fn test_namespace_wrapper_gpu_mounts() {
        let script = PathBuf::from("/work/.spur_job_1.sh");
        let paths = vec!["/dev/dri/renderD128".into(), "/dev/dri/renderD130".into()];
        let wrapper = build_namespace_wrapper(1000, 1000, &paths, &script);

        assert!(wrapper.contains("renderD128"));
        assert!(wrapper.contains("renderD130"));
        assert!(!wrapper.contains("renderD129"));
        assert!(!wrapper.contains("renderD131"));
    }

    /// Non-DRI paths (e.g. /dev/nvidia*) are skipped — they can't be isolated
    /// via the /dev/dri tmpfs trick; env vars handle visibility instead.
    #[test]
    fn test_namespace_wrapper_ignores_non_dri_paths() {
        let script = PathBuf::from("/work/.spur_job_5.sh");
        let paths = vec![
            "/dev/nvidia0".into(),
            "/dev/nvidiactl".into(),
            "/dev/nvidia-uvm".into(),
            "/dev/dri/renderD128".into(),
        ];
        let wrapper = build_namespace_wrapper(1000, 1000, &paths, &script);

        assert!(wrapper.contains("renderD128"));
        assert!(!wrapper.contains("nvidia"));
    }

    /// A bulk `cp -a /dev/dri/.` recreates every host node with `mknod(2)`, which the
    /// filter denies — and that failure must not skip the tmpfs that hides them.
    #[test]
    fn test_namespace_wrapper_stages_only_allocated_dri_nodes() {
        let script = PathBuf::from("/work/.spur_job_9.sh");
        let paths = vec!["/dev/dri/renderD128".into()];
        let wrapper = build_namespace_wrapper(1000, 1000, &paths, &script);

        assert!(
            !wrapper.contains("/dev/dri/."),
            "no bulk copy of the host directory:\n{wrapper}"
        );
        assert!(
            wrapper.contains("cp -a /proc/self/fd/3/renderD128 /dev/dri/renderD128"),
            "the job's own node is copied onto the tmpfs:\n{wrapper}"
        );
        let mount = wrapper
            .find("mount -t tmpfs tmpfs /dev/dri")
            .expect("missing /dev/dri tmpfs mount");
        let restore = wrapper
            .find("cp -a /proc/self/fd/3/")
            .expect("missing restore");
        assert!(
            mount < restore,
            "the tmpfs must be mounted before nodes are restored onto it:\n{wrapper}"
        );
        assert!(
            wrapper.contains("if mount -t tmpfs tmpfs /dev/dri 2>/dev/null; then"),
            "and the restore must be gated on that mount: against the host's real \
             /dev/dri, `cp` unlinks the node before recreating it:\n{wrapper}"
        );
    }

    /// The host's /tmp is shared by every job, so the nodes must not be staged
    /// there, and the handle on the host /dev/dri must not reach the job.
    #[test]
    fn test_namespace_wrapper_stages_nothing_on_the_host() {
        let script = PathBuf::from("/work/.spur_job_11.sh");
        let paths = vec!["/dev/dri/card1".into(), "/dev/dri/renderD128".into()];
        let wrapper = build_namespace_wrapper(1000, 1000, &paths, &script);

        assert!(
            !wrapper.contains("/tmp"),
            "no staging directory in the host /tmp:\n{wrapper}"
        );
        let open = wrapper.find("exec 3</dev/dri").expect("missing fd open");
        let mount = wrapper
            .find("mount -t tmpfs tmpfs /dev/dri")
            .expect("missing /dev/dri tmpfs mount");
        let close = wrapper.find("exec 3<&-").expect("missing fd close");
        let setpriv = wrapper.find("setpriv").expect("missing setpriv");
        assert!(
            open < mount && mount < close && close < setpriv,
            "fd 3 must open before the mount and close before the job runs:\n{wrapper}"
        );
    }

    /// A job allocated no render nodes must still get the empty tmpfs; skipping the
    /// mount would leave every GPU on the node visible in `/dev/dri`.
    #[test]
    fn test_namespace_wrapper_mounts_empty_dri_tmpfs_without_gpus() {
        let script = PathBuf::from("/work/.spur_job_10.sh");
        let wrapper = build_namespace_wrapper(1000, 1000, &[], &script);

        assert!(
            wrapper.contains("mount -t tmpfs tmpfs /dev/dri"),
            "zero-GPU job must still hide the host's /dev/dri:\n{wrapper}"
        );
        assert!(
            !wrapper.contains("cp -a"),
            "nothing is staged for a job with no allocated nodes:\n{wrapper}"
        );
    }

    /// The security-critical direction: a job launched without an injection plan
    /// was allocated nothing, so the filter must be built from an empty list.
    #[test]
    fn no_injection_plan_yields_no_device_paths() {
        assert!(allocated_device_paths(None).is_empty());

        let plan = spur_devices::inject::HostInjectionPlan {
            device_paths: vec!["/dev/dri/renderD128".to_string()],
            ..Default::default()
        };
        assert_eq!(
            allocated_device_paths(Some(&plan)),
            ["/dev/dri/renderD128"],
            "a plan's paths reach the filter unchanged"
        );
    }

    #[tokio::test]
    async fn jobio_wire_pty() {
        let (master, slave) = crate::pty::openpty_with_winsize(Some(&crate::pty::WindowSize {
            rows: 24,
            cols: 80,
            xpixel: 0,
            ypixel: 0,
        }))
        .expect("openpty");

        let job_io = JobIo::Pty { master, slave };
        let raw = job_io.raw();

        let mut cmd = Command::new("/bin/echo");
        cmd.arg("pty_test_output")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        unsafe {
            cmd.pre_exec(move || raw.wire());
        }

        let mut child = cmd.spawn().expect("spawn");
        let master_fd = job_io.into_master().expect("PTY must have master");

        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        let mut buf = [0u8; 256];
        let n = unsafe { libc::read(master_fd.as_raw_fd(), buf.as_mut_ptr() as *mut _, buf.len()) };
        assert!(n > 0, "expected output from PTY master");
        let output = String::from_utf8_lossy(&buf[..n as usize]);
        assert!(
            output.contains("pty_test_output"),
            "expected 'pty_test_output' in output, got: {output}"
        );

        let status = child.wait().await.expect("wait");
        assert!(status.success());
    }

    #[test]
    fn write_prefix_pty_truncates_without_a_reader_and_restores_blocking() {
        // The deadlock guard: with nothing draining the master, a prefix larger than
        // the terminal buffer must truncate (non-blocking) rather than hang the launch.
        let (master, slave) = crate::pty::openpty_with_winsize(None).expect("openpty");
        let slave_fd = slave.as_raw_fd();
        let io = JobIo::Pty { master, slave };
        let big = vec![b'x'; 1 << 20];
        let written = io.write_prefix(&big).expect("PTY prefix must not error");
        assert!(
            written < big.len(),
            "a full terminal buffer must truncate, not block (wrote {written})"
        );
        // The forked child inherits this fd as its terminal, so it must stay blocking.
        let flags = unsafe { libc::fcntl(slave_fd, libc::F_GETFL) };
        assert_eq!(
            flags & libc::O_NONBLOCK,
            0,
            "slave must be restored to blocking"
        );
    }

    #[test]
    fn write_prefix_file_writes_every_byte() {
        use std::io::{Read, Seek};
        let mut backing = tempfile::tempfile().expect("tempfile");
        let stdout = OwnedFd::from(backing.try_clone().expect("clone stdout"));
        let stderr = OwnedFd::from(tempfile::tempfile().expect("tempfile stderr"));
        let io = JobIo::File {
            stdin: None,
            stdout,
            stderr,
        };
        let payload = b"prolog says hello\n";
        let written = io.write_prefix(payload).expect("file prefix must write");
        assert_eq!(written, payload.len());
        backing.seek(std::io::SeekFrom::Start(0)).expect("seek");
        let mut got = Vec::new();
        backing.read_to_end(&mut got).expect("read back");
        assert_eq!(got, payload);
    }

    // setsid() (in wire()'s Pty branch) fails EPERM on a process that is already
    // its own process group leader, so a real Pty launch must not also carry
    // process_group(0) — drives launch_job itself, not a reimplementation.
    #[tokio::test]
    async fn a_pty_launch_does_not_collide_with_its_own_process_group() {
        let cfg = JobLaunchConfig {
            io_mode: LaunchIo::Pty,
            script: "true".to_string(),
            uid: nix::unistd::geteuid().as_raw(),
            gid: nix::unistd::getegid().as_raw(),
            ..launch_cfg_for_paths(90001, "pty-launch", "u", "node")
        };

        match launch_job(&cfg, None).await {
            Ok(_) => {}
            Err(error) => panic!("a bare Pty launch must not fail with EPERM: {error}"),
        }
    }

    // spurstepd inherits spurd's full process environment, which may hold
    // daemon secrets; a Pty launch must start from a clean slate rather than
    // merely overlaying its own vars on top of it.
    #[tokio::test]
    async fn a_pty_launch_does_not_inherit_the_launching_processs_environment() {
        let marker_key = "SPUR_TEST_ENV_LEAK_MARKER_PTY";
        unsafe {
            std::env::set_var(marker_key, "leaked");
        }
        let capture = tempfile::NamedTempFile::new().expect("capture file");
        let capture_path = capture.path().to_path_buf();
        let mut environment = HashMap::new();
        environment.insert("SPUR_TEST_OWN_VAR".to_string(), "present".to_string());
        let cfg = JobLaunchConfig {
            io_mode: LaunchIo::Pty,
            script: format!("env > {}", capture_path.display()),
            environment,
            uid: nix::unistd::geteuid().as_raw(),
            gid: nix::unistd::getegid().as_raw(),
            ..launch_cfg_for_paths(90002, "pty-env-clear", "u", "node")
        };

        let mut result = match launch_job(&cfg, None).await {
            Ok(result) => result,
            Err(error) => panic!("pty launch: {error}"),
        };
        match result.job {
            RunningJob::Managed { ref mut child } => {
                child.wait().await.expect("wait for the script to finish");
            }
            _ => panic!("a non-container pty launch must produce a Managed child"),
        }
        unsafe {
            std::env::remove_var(marker_key);
        }

        let captured = std::fs::read_to_string(&capture_path).expect("read captured env");
        assert!(
            !captured.contains(marker_key),
            "the launching process's own environment must not reach the pty workload: {captured}"
        );
        assert!(
            captured.contains("SPUR_TEST_OWN_VAR=present"),
            "the launch's own assembled environment must still reach the workload: {captured}"
        );
    }

    #[tokio::test]
    async fn a_file_launch_without_a_stderr_path_writes_stderr_to_the_stdout_file() {
        let work_dir = tempfile::tempdir().expect("work dir");
        let cfg = JobLaunchConfig {
            script: "echo to-stdout\necho to-stderr >&2\n".to_string(),
            work_dir: work_dir.path().to_string_lossy().into_owned(),
            stdout_path: "out-%j.log".to_string(),
            uid: nix::unistd::geteuid().as_raw(),
            gid: nix::unistd::getegid().as_raw(),
            ..launch_cfg_for_paths(90003, "stderr-follows", "u", "node")
        };

        let mut result = match launch_job(&cfg, None).await {
            Ok(result) => result,
            Err(error) => panic!("file launch: {error}"),
        };
        match result.job {
            RunningJob::Managed { ref mut child } => {
                child.wait().await.expect("wait for the script to finish");
            }
            _ => panic!("a non-container file launch must produce a Managed child"),
        }

        let output = std::fs::read_to_string(work_dir.path().join("out-90003.log"))
            .expect("read the job's output file");
        assert!(
            output.contains("to-stdout") && output.contains("to-stderr"),
            "stdout and stderr must share the --output file: {output:?}"
        );
        assert!(!work_dir.path().join("spur-90003.out").exists());
    }

    #[tokio::test]
    async fn jobio_wire_file() {
        let dir = tempfile::tempdir().unwrap();
        let out_path = dir.path().join("stdout");
        let err_path = dir.path().join("stderr");

        let out_file = std::fs::File::create(&out_path).unwrap();
        let err_file = std::fs::File::create(&err_path).unwrap();

        let job_io = JobIo::File {
            stdin: None,
            stdout: OwnedFd::from(out_file),
            stderr: OwnedFd::from(err_file),
        };
        let raw = job_io.raw();

        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c")
            .arg("echo file_stdout; echo file_stderr >&2")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        unsafe {
            cmd.pre_exec(move || raw.wire());
        }

        let mut child = cmd.spawn().expect("spawn");
        assert!(job_io.into_master().is_none(), "File mode has no master");

        let status = child.wait().await.expect("wait");
        assert!(status.success());

        let stdout = std::fs::read_to_string(&out_path).unwrap();
        let stderr = std::fs::read_to_string(&err_path).unwrap();
        assert!(
            stdout.contains("file_stdout"),
            "expected 'file_stdout' in stdout, got: {stdout}"
        );
        assert!(
            stderr.contains("file_stderr"),
            "expected 'file_stderr' in stderr, got: {stderr}"
        );
    }

    #[test]
    fn wire_file_closes_originals_gt_2() {
        // After wire(), originals > 2 should be closed. Verify by checking that
        // a write to the original fd fails with EBADF.
        use std::os::fd::AsRawFd;
        let dir = tempfile::tempdir().unwrap();
        let out_path = dir.path().join("out");
        let err_path = dir.path().join("err");

        let out_file = std::fs::File::create(&out_path).unwrap();
        let err_file = std::fs::File::create(&err_path).unwrap();
        let out_fd = out_file.as_raw_fd();
        let err_fd = err_file.as_raw_fd();

        // Both fds should be > 2 since 0/1/2 are taken.
        assert!(out_fd > 2);
        assert!(err_fd > 2);

        // Fork so we don't corrupt our own stdio.
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0, "fork failed");

        if pid == 0 {
            let raw = JobIoRaw::File {
                stdin: None,
                stdout: out_fd,
                stderr: err_fd,
            };
            let result = unsafe { raw.wire() };
            // `_exit`: the runtime's own exit would flush stdout, which another
            // test thread may have locked when this process was forked.
            unsafe { libc::_exit(if result.is_ok() { 0 } else { 1 }) };
        }

        // Parent: wait for child.
        let mut status = 0i32;
        unsafe { libc::waitpid(pid, &mut status, 0) };
        assert!(
            libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0,
            "child exited with non-zero status"
        );
    }

    #[test]
    fn wire_file_bad_fd_returns_error() {
        let raw = JobIoRaw::File {
            stdin: None,
            stdout: -1,
            stderr: -1,
        };
        // Fork to avoid clobbering test process stdio.
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0, "fork failed");

        if pid == 0 {
            let result = unsafe { raw.wire() };
            unsafe { libc::_exit(if result.is_err() { 0 } else { 1 }) };
        }

        let mut status = 0i32;
        unsafe { libc::waitpid(pid, &mut status, 0) };
        assert!(
            libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0,
            "wire() should have returned an error for bad fd"
        );
    }

    #[test]
    fn join_cgroup_self_writes_own_pid() {
        // cgroup.procs is a plain "write my decimal pid" interface, so a regular
        // file exercises the hand-rolled formatting and write without a cgroup.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cgroup.procs");
        // The real cgroup.procs is kernel-created; join_cgroup_self opens it
        // without O_CREAT, so the stand-in must exist first.
        std::fs::write(&path, "").unwrap();
        let c_path = CString::new(path.as_os_str().as_bytes()).unwrap();

        assert!(
            join_cgroup_self(&c_path, -1).is_ok(),
            "a successful write must report joined"
        );

        let written = std::fs::read_to_string(&path).unwrap();
        assert_eq!(written, std::process::id().to_string());
    }

    #[test]
    fn join_cgroup_self_reports_failure_when_the_path_is_missing() {
        // A non-existent cgroup.procs must not panic and must report the miss, so the
        // caller can degrade (best-effort) or abort (`required`) as it chooses.
        let c_path = CString::new("/nonexistent/spur-test/cgroup.procs").unwrap();
        let err =
            join_cgroup_self(&c_path, -1).expect_err("a missing cgroup must report not joined");
        // The real errno must survive rather than collapse to EPERM.
        assert_eq!(err.raw_os_error(), Some(libc::ENOENT), "got: {err}");
    }

    #[test]
    fn join_cgroup_self_warns_to_log_fd_on_failure() {
        // A failed placement must surface on the log fd so an unenforced limit is
        // not silent; the child's own stderr points at the job, hence a dup here.
        let mut fds = [0 as libc::c_int; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let (read_fd, write_fd) = (fds[0], fds[1]);
        let c_path = CString::new("/nonexistent/spur-test/cgroup.procs").unwrap();

        assert!(
            join_cgroup_self(&c_path, write_fd).is_err(),
            "the failed join must be reported"
        );
        unsafe { libc::close(write_fd) };

        let mut buf = [0u8; 128];
        let n = unsafe { libc::read(read_fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
        unsafe { libc::close(read_fd) };
        assert!(n > 0, "expected a warning on the log fd");
        let msg = std::str::from_utf8(&buf[..n as usize]).unwrap();
        assert!(
            msg.contains("failed to join cgroup"),
            "unexpected message: {msg}"
        );
    }

    /// Set only by the tests below when they re-run this test binary as a
    /// multithreaded workload.
    const WORKLOAD_HELPER_ENV: &str = "SPURD_TEST_MULTITHREADED_WORKLOAD";

    /// A workload whose worker thread, not its main thread, forks the helper
    /// subprocess, which leaves the workload's process group. A no-op unless a
    /// test below re-executes the binary to run it.
    #[test]
    fn multithreaded_workload_helper() {
        use std::os::unix::process::CommandExt;
        if std::env::var_os(WORKLOAD_HELPER_ENV).is_none() {
            return;
        }
        std::thread::spawn(|| {
            let mut helper = std::process::Command::new("sleep")
                .arg("3600")
                .process_group(0)
                .spawn()
                .expect("spawn the helper");
            println!("ready {}", helper.id());
            // The forking thread has to outlive the helper, or the kernel hands
            // the helper to another thread and the listing no longer depends on it.
            let _ = helper.wait();
        });
        loop {
            std::thread::park();
        }
    }

    /// A stand-in process and the helper it announced, both killed when it goes
    /// out of scope.
    struct StandIn {
        leader: i32,
        helper: i32,
        own_group: bool,
        child: std::process::Child,
    }

    impl Drop for StandIn {
        fn drop(&mut self) {
            // The helper can sit in a group of its own, so it is killed by pid,
            // unless it is already gone and its number may belong to someone else.
            if state_of(self.helper).is_some() {
                let _ = signal::kill(Pid::from_raw(self.helper), Signal::SIGKILL);
            }
            if self.own_group {
                let _ = signal::killpg(Pid::from_raw(self.leader), Signal::SIGKILL);
            } else {
                let _ = signal::kill(Pid::from_raw(self.leader), Signal::SIGKILL);
            }
            let _ = self.child.wait();
        }
    }

    /// Starts `command` and waits for the `ready <pid>` line that names its
    /// helper. With `own_group` it leads a process group of its own.
    fn spawn_stand_in(mut command: std::process::Command, own_group: bool) -> StandIn {
        use std::io::BufRead;
        use std::os::unix::process::CommandExt;
        command
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped());
        if own_group {
            command.process_group(0);
        }
        let mut child = command.spawn().expect("spawn the stand-in");
        let leader = child.id() as i32;
        let stdout = child.stdout.take().expect("stand-in stdout");
        let helper = std::io::BufReader::new(stdout)
            .lines()
            .map_while(Result::ok)
            // The test harness leaves its own `test <name> ... ` text on the same line.
            .find_map(|line| line.rsplit_once("ready ")?.1.parse().ok())
            .expect("the stand-in announces its helper");
        StandIn {
            leader,
            helper,
            own_group,
            child,
        }
    }

    fn multithreaded_workload() -> StandIn {
        let helper_test = module_path!()
            .split_once("::")
            .map(|(_, module)| format!("{module}::multithreaded_workload_helper"))
            .expect("the tests live in a module of the crate");
        let mut command =
            std::process::Command::new(std::env::current_exe().expect("this test binary"));
        command
            .args(["--exact", &helper_test, "--nocapture", "--test-threads=1"])
            .env(WORKLOAD_HELPER_ENV, "1");
        spawn_stand_in(command, true)
    }

    /// The process state letter, or `None` once the process is gone.
    fn state_of(pid: i32) -> Option<char> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        stat.rsplit_once(')')?.1.trim_start().chars().next()
    }

    /// Polls for `want` for up to ~2s: a signal's effect lands after `kill` returns.
    fn await_state(pid: i32, want: &[Option<char>]) -> Option<char> {
        for _ in 0..200 {
            if want.contains(&state_of(pid)) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        state_of(pid)
    }

    #[test]
    fn a_child_forked_by_a_secondary_thread_is_listed_under_its_process() {
        let (forked_tx, forked_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let forker = std::thread::spawn(move || {
            let mut child = std::process::Command::new("sleep")
                .arg("3600")
                .spawn()
                .expect("spawn the child");
            forked_tx.send(child.id() as i32).expect("report the child");
            // Parked so the child stays listed under this thread.
            let _ = done_rx.recv();
            let _ = child.kill();
            let _ = child.wait();
        });
        let child = forked_rx.recv().expect("the forked child");

        let listed = get_child_pids(std::process::id() as i32);

        done_tx.send(()).expect("release the forking thread");
        forker.join().expect("forking thread");
        assert!(listed.contains(&child), "{listed:?} lacks {child}");
    }

    #[test]
    fn a_launcher_stop_reaches_a_helper_forked_by_a_worker_thread() {
        let launcher = multithreaded_workload();

        signal_launcher_tree(launcher.leader, TrackedProcess::Launcher, Signal::SIGSTOP);

        assert_eq!(await_state(launcher.helper, &[Some('T')]), Some('T'));
        assert_ne!(
            state_of(launcher.leader),
            Some('T'),
            "the launcher is spared"
        );
    }

    #[test]
    fn a_launcher_term_reaches_a_helper_forked_by_a_worker_thread() {
        let launcher = multithreaded_workload();

        signal_launcher_tree(launcher.leader, TrackedProcess::Launcher, Signal::SIGTERM);

        // Gone, or a zombie for the moment before the workload reaps it.
        let state = await_state(launcher.helper, &[Some('Z'), None]);
        assert!(matches!(state, Some('Z') | None), "{state:?}");
        assert_ne!(
            state_of(launcher.leader),
            Some('Z'),
            "the launcher is spared"
        );
    }

    #[test]
    fn a_launcher_stop_reaches_a_process_that_only_shares_its_group() {
        let mut command = std::process::Command::new("/bin/sh");
        // The subshell exits at once, so the sleep it started is no longer a
        // descendant of the launcher but is still in its group.
        command
            .arg("-c")
            .arg("(sleep 3600 & echo ready $!); sleep 3600");
        let launcher = spawn_stand_in(command, true);

        signal_launcher_tree(launcher.leader, TrackedProcess::Launcher, Signal::SIGSTOP);

        assert_eq!(await_state(launcher.helper, &[Some('T')]), Some('T'));
        assert_ne!(
            state_of(launcher.leader),
            Some('T'),
            "the launcher is spared"
        );
    }

    /// A launcher that has not forked its workload yet: it reports in, then forks
    /// once it reads a line from its stdin.
    struct UnforkedLauncher {
        child: std::process::Child,
        stdin: std::process::ChildStdin,
        output: std::io::BufReader<std::process::ChildStdout>,
    }

    impl UnforkedLauncher {
        fn spawn() -> Self {
            use std::os::unix::process::CommandExt;
            let mut child = std::process::Command::new("/bin/sh")
                .arg("-c")
                // Not `wait`: it returns when the worker stops, which a launcher does not.
                .arg("echo ready; read go; sleep 3600 & echo forked $!; while :; do sleep 0.05; done")
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .process_group(0)
                .spawn()
                .expect("spawn the launcher");
            let stdin = child.stdin.take().expect("launcher stdin");
            let output = std::io::BufReader::new(child.stdout.take().expect("launcher stdout"));
            let mut launcher = Self {
                child,
                stdin,
                output,
            };
            assert_eq!(launcher.line(), "ready");
            launcher
        }

        fn pid(&self) -> i32 {
            self.child.id() as i32
        }

        fn line(&mut self) -> String {
            use std::io::BufRead;
            let mut line = String::new();
            self.output
                .read_line(&mut line)
                .expect("read launcher output");
            line.trim().to_string()
        }

        fn fork_now(&mut self) {
            use std::io::Write;
            writeln!(self.stdin, "go").expect("tell the launcher to fork");
        }
    }

    impl Drop for UnforkedLauncher {
        fn drop(&mut self) {
            let _ = signal::killpg(Pid::from_raw(self.pid()), Signal::SIGKILL);
            let _ = self.child.wait();
        }
    }

    #[test]
    fn a_stop_before_the_launcher_forks_stops_the_launcher_until_it_is_resumed() {
        let mut launcher = UnforkedLauncher::spawn();
        let pid = launcher.pid();

        signal_launcher_tree(pid, TrackedProcess::Launcher, Signal::SIGSTOP);
        assert_eq!(await_state(pid, &[Some('T')]), Some('T'));

        // It cannot read this while stopped, so it forks nothing until resumed.
        launcher.fork_now();
        signal_launcher_tree(pid, TrackedProcess::Launcher, Signal::SIGCONT);
        let forked: i32 = launcher
            .line()
            .strip_prefix("forked ")
            .and_then(|pid| pid.parse().ok())
            .expect("the resumed launcher forks its workload");
        assert_ne!(state_of(forked), Some('T'), "the workload runs");
        assert_ne!(state_of(pid), Some('T'), "the launcher runs");
    }

    #[test]
    fn a_cgroup_holding_only_the_launcher_does_not_lose_a_stop_or_the_resume() {
        let mut launcher = UnforkedLauncher::spawn();
        let pid = launcher.pid();
        let cgroup = tempfile::tempdir().expect("tempdir");
        std::fs::write(cgroup.path().join("cgroup.procs"), format!("{pid}\n"))
            .expect("seed cgroup.procs");
        let job = RunningJob::Forked {
            pid,
            _pidfd: None,
            reaped: false,
        };
        let deliver = |sig| {
            deliver_signal(
                Some(cgroup.path()),
                &job,
                TrackedProcess::Launcher,
                None,
                sig,
            )
            .expect("deliver the signal")
        };

        deliver(Signal::SIGSTOP);
        assert_eq!(await_state(pid, &[Some('T')]), Some('T'));

        launcher.fork_now();
        deliver(Signal::SIGCONT);
        assert!(launcher.line().starts_with("forked "));
    }

    /// A child process killed and reaped when it goes out of scope.
    struct Spawned(std::process::Child);

    impl Spawned {
        fn new(program: &str, args: &[&str]) -> Self {
            Self(
                std::process::Command::new(program)
                    .args(args)
                    .spawn()
                    .expect("spawn the process"),
            )
        }

        fn pid(&self) -> i32 {
            self.0.id() as i32
        }
    }

    impl Drop for Spawned {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// Long enough that only a settled stop, never the budget, ends a test.
    const UNBOUNDED: Duration = Duration::from_secs(3600);

    #[test]
    fn a_stop_also_reaches_a_workload_that_appeared_while_the_launcher_was_being_stopped() {
        let mut launcher = UnforkedLauncher::spawn();
        let pid = launcher.pid();
        launcher.fork_now();
        let forked: i32 = launcher
            .line()
            .strip_prefix("forked ")
            .and_then(|pid| pid.parse().ok())
            .expect("the launcher forks its workload");
        // The workload was not there when the launcher was first looked at.
        let looks = std::cell::Cell::new(0);
        let collect = || {
            looks.set(looks.get() + 1);
            if looks.get() == 1 {
                Vec::new()
            } else {
                vec![forked]
            }
        };

        stop_to_fixpoint(pid, collect, is_stopped_or_gone, UNBOUNDED);

        assert_eq!(state_of(pid), Some('T'));
        assert_eq!(state_of(forked), Some('T'));
        assert_eq!(
            looks.get(),
            3,
            "looks again once the new workload is stopped"
        );
    }

    #[test]
    fn a_stop_keeps_looking_until_a_look_finds_nothing_new() {
        let mut launcher = UnforkedLauncher::spawn();
        let pid = launcher.pid();
        launcher.fork_now();
        let child: i32 = launcher
            .line()
            .strip_prefix("forked ")
            .and_then(|pid| pid.parse().ok())
            .expect("the launcher forks its workload");
        let grandchild = Spawned::new("sleep", &["3600"]);
        let looks = std::cell::Cell::new(0);
        let collect = || {
            looks.set(looks.get() + 1);
            match looks.get() {
                1 => vec![child],
                _ => vec![child, grandchild.pid()],
            }
        };

        stop_to_fixpoint(pid, collect, is_stopped_or_gone, UNBOUNDED);

        assert_eq!(state_of(child), Some('T'));
        assert_eq!(state_of(grandchild.pid()), Some('T'));
        assert_ne!(
            state_of(pid),
            Some('T'),
            "a launcher with a workload is spared"
        );
        assert_eq!(looks.get(), 3);
    }

    #[test]
    fn a_stop_that_is_never_confirmed_still_stops_what_the_last_look_finds_and_returns() {
        let launcher = Spawned::new("sleep", &["3600"]);
        let late = Spawned::new("sleep", &["3600"]);
        let looks = std::cell::Cell::new(0);
        // Nothing behind the launcher at first, a process there on the last look.
        let collect = || {
            looks.set(looks.get() + 1);
            match looks.get() {
                1 => Vec::new(),
                _ => vec![late.pid()],
            }
        };
        let never_settled = |_| false;

        stop_to_fixpoint(launcher.pid(), collect, never_settled, Duration::ZERO);

        assert_eq!(await_state(late.pid(), &[Some('T')]), Some('T'));
        assert_eq!(await_state(launcher.pid(), &[Some('T')]), Some('T'));
        assert_eq!(looks.get(), 2);
    }

    #[test]
    fn a_pid_the_stop_cannot_reach_is_not_waited_for() {
        let launcher = Spawned::new("sleep", &["3600"]);
        // No such process, so the signal fails as it does for another user's.
        let unreachable = i32::MAX;
        let polled = std::cell::Cell::new(false);
        let never_settled = |_| {
            polled.set(true);
            false
        };

        // The budget only bounds a regression, which would wait on the pid.
        stop_to_fixpoint(
            launcher.pid(),
            || vec![unreachable],
            never_settled,
            Duration::from_millis(50),
        );

        assert!(!polled.get(), "the stop waited for a pid it never reached");
    }

    #[test]
    fn a_launcher_that_has_already_exited_does_not_hold_up_a_stop() {
        let exited = Spawned::new("true", &[]);
        let pid = exited.pid();
        // Left unreaped, so it stays a zombie the stop has to treat as stopped.
        assert_eq!(await_state(pid, &[Some('Z')]), Some('Z'));

        stop_to_fixpoint(pid, Vec::new, is_stopped_or_gone, UNBOUNDED);
    }

    #[test]
    fn a_process_is_settled_when_stopped_a_zombie_or_gone_but_not_while_running() {
        let mut sleeper = Spawned::new("sleep", &["3600"]);
        let pid = sleeper.pid();
        assert!(!is_stopped_or_gone(pid));

        signal::kill(Pid::from_raw(pid), Signal::SIGSTOP).expect("stop");
        assert_eq!(await_state(pid, &[Some('T')]), Some('T'));
        assert!(is_stopped_or_gone(pid));

        signal::kill(Pid::from_raw(pid), Signal::SIGKILL).expect("kill");
        assert_eq!(await_state(pid, &[Some('Z')]), Some('Z'));
        assert!(is_stopped_or_gone(pid));

        sleeper.0.wait().expect("reap");
        assert!(is_stopped_or_gone(pid));
    }

    #[test]
    fn a_stop_with_a_workload_behind_the_launcher_spares_the_launcher() {
        let mut launcher = UnforkedLauncher::spawn();
        let pid = launcher.pid();
        launcher.fork_now();
        let forked: i32 = launcher
            .line()
            .strip_prefix("forked ")
            .and_then(|pid| pid.parse().ok())
            .expect("the launcher forks its workload");

        signal_launcher_tree(pid, TrackedProcess::Launcher, Signal::SIGSTOP);

        assert_eq!(await_state(forked, &[Some('T')]), Some('T'));
        assert_ne!(state_of(pid), Some('T'), "a launcher that mirrors stops");
    }

    /// Names the file whose appearance tells [`widened_fork_helper`] to fork.
    const WIDE_FORK_GO_ENV: &str = "SPURD_TEST_WIDE_FORK_GO";

    /// Maps and touches this many page pairs, so a fork copies tens of thousands
    /// of areas and stays inside the kernel for long enough to be signalled there.
    const WIDE_FORK_MAPPINGS: usize = 30_000;

    /// Forks a child that never exits, once told to, from a process whose fork is
    /// slow. A no-op unless a test below re-executes the binary to run it.
    #[test]
    fn widened_fork_helper() {
        let Some(go) = std::env::var_os(WIDE_FORK_GO_ENV) else {
            return;
        };
        'mapping: for _ in 0..WIDE_FORK_MAPPINGS {
            // A guard page between the writable ones keeps the kernel from
            // merging them back into one area.
            for prot in [libc::PROT_READ | libc::PROT_WRITE, libc::PROT_NONE] {
                // SAFETY: an anonymous private mapping of one page, never unmapped.
                let page = unsafe {
                    libc::mmap(
                        std::ptr::null_mut(),
                        4096,
                        prot,
                        libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                        -1,
                        0,
                    )
                };
                // Past the kernel's limit the fork is merely faster, which only
                // weakens the test.
                if page == libc::MAP_FAILED {
                    break 'mapping;
                }
                if prot != libc::PROT_NONE {
                    // SAFETY: the page was just mapped writable.
                    unsafe { page.cast::<u8>().write(1) };
                }
            }
        }
        println!("ready {}", std::process::id());
        while !Path::new(&go).exists() {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        println!("forking");
        let started = std::time::Instant::now();
        // SAFETY: the child only calls pause, which is async-signal-safe.
        let child = unsafe { libc::fork() };
        if child == 0 {
            loop {
                // SAFETY: pause has no preconditions.
                unsafe { libc::pause() };
            }
        }
        println!("forked {child} after {:?}", started.elapsed());
        loop {
            std::thread::park();
        }
    }

    /// A process whose `fork()` is in flight, optionally behind a shell that
    /// plays the launcher. Everything it started is killed when it goes out of
    /// scope.
    struct WideFork {
        leader: i32,
        helper: i32,
        go: PathBuf,
        child: std::process::Child,
        output: std::io::BufReader<std::process::ChildStdout>,
        _dir: tempfile::TempDir,
    }

    impl WideFork {
        /// With `behind_launcher` the forking process is a child of the leader
        /// shell, otherwise it is the leader.
        fn spawn(behind_launcher: bool) -> Self {
            use std::os::unix::process::CommandExt;
            let helper_test = module_path!()
                .split_once("::")
                .map(|(_, module)| format!("{module}::widened_fork_helper"))
                .expect("the tests live in a module of the crate");
            let helper_args = ["--exact", &helper_test, "--nocapture", "--test-threads=1"];
            let exe = std::env::current_exe().expect("this test binary");
            let dir = tempfile::tempdir().expect("tempdir");
            let go = dir.path().join("go");
            let mut command = if behind_launcher {
                let mut shell = std::process::Command::new("/bin/sh");
                shell
                    .arg("-c")
                    .arg("\"$0\" \"$@\" & while :; do sleep 0.05; done")
                    .arg(&exe)
                    .args(helper_args);
                shell
            } else {
                let mut helper = std::process::Command::new(&exe);
                helper.args(helper_args);
                helper
            };
            let mut child = command
                .env(WIDE_FORK_GO_ENV, &go)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .process_group(0)
                .spawn()
                .expect("spawn the forking process");
            let output = std::io::BufReader::new(child.stdout.take().expect("stdout"));
            let mut spawned = Self {
                leader: child.id() as i32,
                helper: 0,
                go,
                child,
                output,
                _dir: dir,
            };
            // The harness leaves its own `test <name> ... ` text on the same line.
            let ready = spawned.line_containing("ready ");
            spawned.helper = ready
                .rsplit_once("ready ")
                .and_then(|(_, pid)| pid.trim().parse().ok())
                .expect("the helper announces its pid");
            spawned
        }

        fn line_containing(&mut self, marker: &str) -> String {
            use std::io::BufRead;
            loop {
                let mut line = String::new();
                let read = self.output.read_line(&mut line).expect("read the helper");
                assert_ne!(read, 0, "the helper exited before printing {marker:?}");
                if line.contains(marker) {
                    return line;
                }
            }
        }

        /// Returns once the helper has been told to fork and has had a moment to
        /// enter the call, which takes it far longer than that to leave.
        fn wait_until_forking(&mut self) {
            std::fs::write(&self.go, b"").expect("tell the helper to fork");
            self.line_containing("forking");
            std::thread::sleep(std::time::Duration::from_millis(2));
        }

        /// Whether a child shows up at all within a fork's time, which tells a
        /// stop that was too late for the fork to publish its child from one that
        /// beat the fork, which then never starts.
        fn child_published_late(&self) -> bool {
            (0..30).any(|_| {
                std::thread::sleep(std::time::Duration::from_millis(10));
                !get_child_pids(self.helper).is_empty()
            })
        }
    }

    impl Drop for WideFork {
        fn drop(&mut self) {
            let _ = signal::killpg(Pid::from_raw(self.leader), Signal::SIGKILL);
            let _ = self.child.wait();
        }
    }

    const WIDE_FORK_ATTEMPTS: usize = 10;

    /// Stops a launcher tree while a process in it is inside `fork()`, and checks
    /// the child that fork publishes is stopped by the time the stop returns. A
    /// stop that lands before the fork begins publishes no child and proves
    /// nothing, so it is retried; only a child seen stopped passes.
    fn stop_through_a_fork_in_flight(behind_launcher: bool) -> WideFork {
        for _ in 0..WIDE_FORK_ATTEMPTS {
            let mut fork = WideFork::spawn(behind_launcher);
            fork.wait_until_forking();

            signal_launcher_tree(fork.leader, TrackedProcess::Launcher, Signal::SIGSTOP);

            // Read at once: a child that stops later is not one the stop reached.
            let children = get_child_pids(fork.helper);
            let states: Vec<_> = children.iter().map(|child| state_of(*child)).collect();
            if children.is_empty() {
                assert!(
                    !fork.child_published_late(),
                    "the fork published its child after the stop returned"
                );
                continue;
            }
            assert!(
                states.iter().all(|state| *state == Some('T')),
                "children {children:?} are {states:?} when the stop returned"
            );
            return fork;
        }
        panic!("the stop never landed inside the fork in {WIDE_FORK_ATTEMPTS} attempts");
    }

    #[test]
    fn a_stop_during_the_launchers_own_fork_stops_the_child_that_fork_publishes() {
        let launcher = stop_through_a_fork_in_flight(false);

        assert_eq!(state_of(launcher.leader), Some('T'));
    }

    #[test]
    fn a_stop_during_the_workloads_fork_stops_the_child_that_fork_publishes() {
        let launcher = stop_through_a_fork_in_flight(true);

        assert_eq!(state_of(launcher.helper), Some('T'));
        assert_ne!(
            state_of(launcher.leader),
            Some('T'),
            "the launcher is spared"
        );
    }

    #[test]
    fn a_launcher_that_does_not_lead_its_group_has_no_group_to_signal() {
        let mut command = std::process::Command::new("/bin/sh");
        command.arg("-c").arg("sleep 3600 & echo ready $!; wait");
        let launcher = spawn_stand_in(command, false);

        assert!(process_group_members(launcher.leader).is_empty());
        assert!(process_group_members(launcher.helper).is_empty());
        // The launcher shares the group of this test binary, which is not its own.
        assert_ne!(
            // SAFETY: getpgid only reads the process table.
            unsafe { libc::getpgid(launcher.leader) },
            launcher.leader
        );
    }
}
