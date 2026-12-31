// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::collections::HashMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::Mutex;

use crate::executor::RunningJob;
use crate::task_target::{
    resolve_launcher_child, routes_to_task, workload_target, TaskResolution, TASK_RESOLVE_BUDGET,
};
use crate::teardown_lease::{self, TeardownLease, TeardownPhase};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StepdLaunchSpec {
    pub job_id: u32,
    #[serde(default = "spur_core::step::default_step_id")]
    pub step_id: spur_core::step::StepId,
    /// The supervisor is a separate process and cannot read the agent's config,
    /// so [cgroup] enforcement settings travel with the launch spec.
    #[serde(default)]
    pub cgroup: spur_core::config::CgroupConfig,
    pub script: String,
    pub work_dir: String,
    pub name: String,
    pub user: String,
    pub node: String,
    #[serde(default)]
    pub array_job_id: Option<spur_core::job::JobId>,
    #[serde(default)]
    pub array_task_id: Option<u32>,
    pub environment: std::collections::HashMap<String, String>,
    pub stdout_path: String,
    pub stderr_path: String,
    pub stdin_path: String,
    pub cpus: u32,
    pub memory_mb: u64,
    #[serde(default)]
    pub memory_ceiling_mb: u64,
    pub cpu_ids: Vec<u32>,
    pub open_mode: Option<String>,
    pub uid: u32,
    pub gid: u32,
    pub partition: String,
    pub nodelist: String,
    pub memlock: StepdMemlock,
    #[serde(default)]
    pub io_mode: crate::executor::LaunchIo,
    #[serde(default)]
    pub container: Option<crate::executor::ContainerLaunchConfig>,
    #[serde(default)]
    pub host_device_plan: Option<spur_devices::inject::HostInjectionPlan>,
    #[serde(default)]
    pub container_rootfs_mode: Option<crate::container::RootfsMode>,
    #[serde(default)]
    pub hooks: spur_core::config::HooksConfig,
    #[serde(default)]
    pub plugstack_path: String,
    #[serde(default)]
    pub controller_addr: String,
    #[serde(default)]
    pub reporting_node: String,
    #[serde(default)]
    pub run_attempt: u32,
    #[serde(default)]
    pub capability: String,
    #[serde(default)]
    pub allocation_only: bool,
    // A multi-rank `--mpi=pmix` launch stays out of fresh namespaces (see
    // executor.rs); persisted so a restarted supervisor launches identically.
    #[serde(default)]
    pub pmix_multi_task: bool,
    #[serde(default)]
    pub joins_parent_namespaces: bool,
    #[serde(default)]
    pub allocation_holder: bool,
    /// What the launch unshares. The supervisor cannot derive this — it is the
    /// agent's decision — and an adopted job needs it to place exec and attach.
    #[serde(default)]
    pub has_pid_namespace: bool,
    #[serde(default)]
    pub has_user_namespace: bool,
    #[serde(default)]
    pub has_mount_namespace: bool,
    #[serde(default)]
    pub resources: StepdJobResources,
    /// Absent unless this launch hosts a PMIx server; see [`StepdPmix`].
    #[serde(default)]
    pub pmix: Option<StepdPmix>,
    #[serde(default)]
    pub cred_id: String,
    #[serde(default)]
    pub cred_kid: String,
    #[serde(default)]
    pub cred_digest: String,
    #[serde(default)]
    pub pty_step_id: Option<spur_core::step::StepId>,
    /// Absent in a spec an older agent wrote; 0 means `START_GATE_TIMEOUT`.
    #[serde(default)]
    pub start_gate_timeout_secs: u32,
}

/// Everything the supervisor needs to host its own PMIx server. The agent builds
/// the plan: `peer_hosts` and `universe_size` are facts only it has.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepdPmix {
    pub plan: spur_core::mpi::PmixLaunchPlan,
    /// The supervisor cannot read the agent's config file, so the [mpi] section
    /// it needs to resolve the plugin travels with the launch.
    #[serde(default)]
    pub config: spur_core::config::MpiConfig,
    /// Set when more than one rank runs here: the wrapper that exports each
    /// rank's environment can only be written once the server is up.
    #[serde(default)]
    pub user_script_path: String,
    /// A step's launch script already points at a wrapper file the agent
    /// reserved, so the supervisor fills that file in rather than replacing the
    /// script — replacing it would drop the step's nsenter into its job.
    #[serde(default)]
    pub wrapper_path: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum StepdMemlock {
    Unlimited,
    Inherit,
    Bytes(u64),
}

impl From<spur_core::config::MemlockLimit> for StepdMemlock {
    fn from(limit: spur_core::config::MemlockLimit) -> Self {
        match limit {
            spur_core::config::MemlockLimit::Unlimited => StepdMemlock::Unlimited,
            spur_core::config::MemlockLimit::Inherit => StepdMemlock::Inherit,
            spur_core::config::MemlockLimit::Bytes(value) => StepdMemlock::Bytes(value),
        }
    }
}

impl From<StepdMemlock> for spur_core::config::MemlockLimit {
    fn from(limit: StepdMemlock) -> Self {
        match limit {
            StepdMemlock::Unlimited => spur_core::config::MemlockLimit::Unlimited,
            StepdMemlock::Inherit => spur_core::config::MemlockLimit::Inherit,
            StepdMemlock::Bytes(value) => spur_core::config::MemlockLimit::Bytes(value),
        }
    }
}

/// What a step launched into an already-running job needs from that job. The
/// supervisor cannot derive it, and an agent that restarts has nowhere else to
/// read it back from.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "StepdJobResourcesRepr", into = "StepdJobResourcesRepr")]
pub struct StepdJobResources {
    pub fabric_binding: Option<spur_core::fabric_binding::FabricBinding>,
    pub gpu_binding: Option<spur_core::gpu_binding::GpuBinding>,
    pub cpus: u32,
    pub memory_mb: u64,
    /// The node's schedulable memory, for a typed step's ceiling check when
    /// `memory_mb` is 0; 0 = unknown. Persisted so a restart recovers it.
    pub memory_ceiling_mb: u64,
    /// Every device the job holds, by kind, as stable ids.
    pub devices: spur_devices::DeviceSelection,
    /// RDMA nodes withheld unless allocated, fixed when the job started so its
    /// later steps get the same device access.
    pub gated_rdma: Vec<String>,
    /// The exact cores, so a restart replays the binding the job is pinned to
    /// instead of re-deriving one that overlaps it.
    pub cpu_ids: Vec<u32>,
    pub partition: String,
    pub nodelist: String,
    pub mpi: String,
    /// What a numbered step narrows the job's share to. Its GPUs stay off-limits
    /// to other steps for as long as a descriptor carrying them is live.
    pub step_limits: crate::step_resources::StepLimits,
}

/// The on-disk shape. `gpu_devices` is what agents before `devices` read and
/// wrote; it is still written so a rolled-back agent sees the GPUs jobs hold.
#[derive(Serialize, Deserialize)]
struct StepdJobResourcesRepr {
    #[serde(default)]
    fabric_binding: Option<spur_core::fabric_binding::FabricBinding>,
    #[serde(default)]
    gpu_binding: Option<spur_core::gpu_binding::GpuBinding>,
    #[serde(default)]
    cpus: u32,
    #[serde(default)]
    memory_mb: u64,
    #[serde(default)]
    memory_ceiling_mb: u64,
    #[serde(default)]
    gpu_devices: Vec<u64>,
    #[serde(default)]
    devices: spur_devices::DeviceSelection,
    #[serde(default)]
    gated_rdma: Vec<String>,
    #[serde(default)]
    cpu_ids: Vec<u32>,
    #[serde(default)]
    partition: String,
    #[serde(default)]
    nodelist: String,
    #[serde(default)]
    mpi: String,
    #[serde(default)]
    step_limits: crate::step_resources::StepLimits,
}

impl From<StepdJobResourcesRepr> for StepdJobResources {
    fn from(raw: StepdJobResourcesRepr) -> Self {
        let mut devices = raw.devices;
        if devices.gpus().is_empty() {
            devices.set("gpu", raw.gpu_devices);
        }
        Self {
            fabric_binding: raw.fabric_binding,
            gpu_binding: raw.gpu_binding,
            cpus: raw.cpus,
            memory_mb: raw.memory_mb,
            memory_ceiling_mb: raw.memory_ceiling_mb,
            devices,
            gated_rdma: raw.gated_rdma,
            cpu_ids: raw.cpu_ids,
            partition: raw.partition,
            nodelist: raw.nodelist,
            mpi: raw.mpi,
            step_limits: raw.step_limits,
        }
    }
}

impl From<StepdJobResources> for StepdJobResourcesRepr {
    fn from(r: StepdJobResources) -> Self {
        Self {
            fabric_binding: r.fabric_binding,
            gpu_binding: r.gpu_binding,
            cpus: r.cpus,
            memory_mb: r.memory_mb,
            memory_ceiling_mb: r.memory_ceiling_mb,
            gpu_devices: r.devices.gpus().to_vec(),
            devices: r.devices,
            gated_rdma: r.gated_rdma,
            cpu_ids: r.cpu_ids,
            partition: r.partition,
            nodelist: r.nodelist,
            mpi: r.mpi,
            step_limits: r.step_limits,
        }
    }
}

impl TryFrom<&crate::executor::JobLaunchConfig> for StepdLaunchSpec {
    type Error = String;

    fn try_from(config: &crate::executor::JobLaunchConfig) -> Result<Self, Self::Error> {
        Ok(Self {
            job_id: config.job_id,
            // Overridden by the caller for an allocation-only (extern-step)
            // launch; every other launch path in this build is the batch step.
            step_id: spur_core::step::STEP_BATCH,
            script: config.script.clone(),
            work_dir: config.work_dir.clone(),
            name: config.name.clone(),
            user: config.user.clone(),
            node: config.node.clone(),
            array_job_id: config.array_job_id,
            array_task_id: config.array_task_id,
            environment: config.environment.clone(),
            stdout_path: config.stdout_path.clone(),
            stderr_path: config.stderr_path.clone(),
            stdin_path: config.stdin_path.clone(),
            cpus: config.cpus,
            memory_mb: config.memory_mb,
            memory_ceiling_mb: config.memory_ceiling_mb,
            cpu_ids: config.cpu_ids.clone(),
            open_mode: config.open_mode.clone(),
            uid: config.uid,
            gid: config.gid,
            partition: config.partition.clone(),
            nodelist: config.nodelist.clone(),
            memlock: config.memlock.into(),
            io_mode: config.io_mode,
            container: config.container.clone(),
            host_device_plan: config.host_device_plan.clone(),
            container_rootfs_mode: None,
            hooks: spur_core::config::HooksConfig::default(),
            plugstack_path: String::new(),
            controller_addr: String::new(),
            reporting_node: String::new(),
            run_attempt: config.run_attempt,
            cgroup: config.cgroup.clone(),
            capability: String::new(),
            allocation_only: false,
            pmix_multi_task: config.pmix_multi_task,
            joins_parent_namespaces: config.joins_parent_namespaces,
            allocation_holder: config.allocation_holder,
            has_pid_namespace: false,
            has_user_namespace: false,
            has_mount_namespace: false,
            resources: StepdJobResources {
                fabric_binding: None,
                gpu_binding: None,
                cpus: config.cpus,
                memory_mb: config.memory_mb,
                memory_ceiling_mb: config.memory_ceiling_mb,
                devices: config.devices.clone(),
                gated_rdma: config.gated_rdma.clone(),
                cpu_ids: config.cpu_ids.clone(),
                partition: config.partition.clone(),
                nodelist: config.nodelist.clone(),
                mpi: config.mpi.clone(),
                step_limits: config.step_limits.clone(),
            },
            pmix: None,
            cred_id: String::new(),
            cred_kid: String::new(),
            cred_digest: String::new(),
            pty_step_id: None,
            start_gate_timeout_secs: 0,
        })
    }
}

impl StepdLaunchSpec {
    pub fn into_launch_config(self) -> crate::executor::JobLaunchConfig {
        crate::executor::JobLaunchConfig {
            step_id: self.step_id,
            job_id: self.job_id,
            run_attempt: self.run_attempt,
            cgroup: self.cgroup,
            script: self.script,
            work_dir: self.work_dir,
            name: self.name,
            user: self.user,
            node: self.node,
            array_job_id: self.array_job_id,
            array_task_id: self.array_task_id,
            mpi: self.resources.mpi.clone(),
            environment: self.environment,
            stdout_path: self.stdout_path,
            stderr_path: self.stderr_path,
            stdin_path: self.stdin_path,
            cpus: self.cpus,
            memory_mb: self.memory_mb,
            memory_ceiling_mb: self.memory_ceiling_mb,
            devices: self.resources.devices.clone(),
            cpu_ids: self.cpu_ids,
            open_mode: self.open_mode,
            uid: self.uid,
            gid: self.gid,
            container: self.container,
            prolog_script: None,
            task_prolog_script: self.hooks.task_prolog.clone(),
            task_epilog_script: self.hooks.task_epilog.clone(),
            partition: self.partition,
            nodelist: self.nodelist,
            host_device_plan: self.host_device_plan,
            gated_rdma: self.resources.gated_rdma.clone(),
            memlock: self.memlock.into(),
            io_mode: self.io_mode,
            pmix_multi_task: self.pmix_multi_task,
            joins_parent_namespaces: self.joins_parent_namespaces,
            allocation_holder: self.allocation_holder,
            step_limits: self.resources.step_limits,
        }
    }
}

const DESCRIPTOR_FILE: &str = "descriptor.json";
const RUNTIME_SOCKET_NAME: &str = "runtime.sock";
/// Custody socket for an interactive session's pty master. Separate from the
/// control socket because ancillary data cannot cross a buffered reader.
pub const PTY_CUSTODY_SOCKET_NAME: &str = "ptyfd.sock";

/// Custody wire format: an opcode byte then the session id, little-endian. The
/// identity rides in the message payload, not a preceding line, so no buffered
/// reader can swallow bytes belonging to the descriptor beside it.
const CUSTODY_DEPOSIT: u8 = b'D';
const CUSTODY_RECLAIM: u8 = b'R';
const CUSTODY_FOUND: u8 = b'O';
const CUSTODY_ABSENT: u8 = b'N';
/// Claim any terminal this job has left orphaned. After an agent restart every
/// entry is orphaned by definition, which is exactly the recovery case.
const CUSTODY_RECLAIM_ANY: u8 = b'A';
/// The terminal closed; stop holding it or the master leaks for the job's life.
const CUSTODY_RELEASE: u8 = b'X';

fn custody_payload(opcode: u8, session_id: u32) -> [u8; 5] {
    let mut payload = [0u8; 5];
    payload[0] = opcode;
    payload[1..].copy_from_slice(&session_id.to_le_bytes());
    payload
}

fn parse_custody_payload(buf: &[u8]) -> Option<(u8, u32)> {
    let id: [u8; 4] = buf.get(1..5)?.try_into().ok()?;
    Some((*buf.first()?, u32::from_le_bytes(id)))
}

fn send_custody(
    sock: std::os::fd::RawFd,
    payload: &[u8],
    fds: &[std::os::fd::RawFd],
) -> nix::Result<()> {
    use nix::sys::socket::{sendmsg, ControlMessage, MsgFlags};
    let iov = [std::io::IoSlice::new(payload)];
    match fds.is_empty() {
        true => sendmsg::<()>(sock, &iov, &[], MsgFlags::empty(), None)?,
        false => sendmsg::<()>(
            sock,
            &iov,
            &[ControlMessage::ScmRights(fds)],
            MsgFlags::empty(),
            None,
        )?,
    };
    Ok(())
}

fn recv_custody(sock: std::os::fd::RawFd) -> nix::Result<(Vec<u8>, Vec<std::os::fd::OwnedFd>)> {
    use nix::sys::socket::{recvmsg, ControlMessageOwned, MsgFlags};
    use std::os::fd::FromRawFd;
    let mut buf = [0u8; 8];
    let mut iov = [std::io::IoSliceMut::new(&mut buf)];
    let mut cmsg = nix::cmsg_space!([std::os::fd::RawFd; 1]);
    let (read, fds) = {
        let msg = recvmsg::<()>(sock, &mut iov, Some(&mut cmsg), MsgFlags::empty())?;
        let mut fds = Vec::new();
        for cmsg in msg.cmsgs()? {
            if let ControlMessageOwned::ScmRights(received) = cmsg {
                for fd in received {
                    fds.push(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) });
                }
            }
        }
        (msg.bytes, fds)
    };
    let read = read.min(buf.len());
    Ok((buf[..read].to_vec(), fds))
}

/// A reply's `sendmsg` is as blocking as the request's `recvmsg`, so it gets
/// the same blocking-pool-plus-timeout treatment (the caller drops its
/// custody-map lock first, so this can't stall other terminals either).
async fn bounded_custody_reply(
    raw: std::os::fd::RawFd,
    payload: [u8; 5],
    fds: Vec<std::os::fd::OwnedFd>,
) -> io::Result<()> {
    let send = tokio::task::spawn_blocking(move || {
        use std::os::fd::AsRawFd;
        let raw_fds: Vec<_> = fds.iter().map(std::os::fd::OwnedFd::as_raw_fd).collect();
        send_custody(raw, &payload, &raw_fds)
    });
    let joined = match request_timeout() {
        Some(bound) => tokio::time::timeout(bound, send)
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "custody peer did not read"))?,
        None => send.await,
    };
    joined
        .map_err(|error| io::Error::other(format!("custody reply task failed: {error}")))?
        .map_err(|error| io::Error::other(format!("send custody reply: {error}")))
}

/// Runs one custody request/reply on the blocking pool, bounded like a stepd
/// control request, so an unresponsive peer can't strand a worker thread.
async fn custody_exchange(
    session_dir: &std::path::Path,
    payload: [u8; 5],
    fds: Vec<std::os::fd::RawFd>,
    expect_reply: bool,
) -> io::Result<(Vec<u8>, Vec<std::os::fd::OwnedFd>)> {
    let stream = UnixStream::connect(session_dir.join(PTY_CUSTODY_SOCKET_NAME)).await?;
    let stream = stream.into_std()?;
    stream.set_nonblocking(false)?;
    let exchange = tokio::task::spawn_blocking(move || -> io::Result<_> {
        use std::os::fd::AsRawFd;
        let raw = stream.as_raw_fd();
        send_custody(raw, &payload, &fds)
            .map_err(|error| io::Error::other(format!("send custody request: {error}")))?;
        if !expect_reply {
            return Ok((Vec::new(), Vec::new()));
        }
        recv_custody(raw)
            .map_err(|error| io::Error::other(format!("recv custody response: {error}")))
    });
    let joined = match request_timeout() {
        Some(bound) => tokio::time::timeout(bound, exchange)
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "custody peer did not answer"))?,
        None => exchange.await,
    };
    joined.map_err(|error| io::Error::other(format!("custody exchange task failed: {error}")))?
}

/// Ask the supervisor to hold a dup of one shell's pty master, so that terminal
/// does not hang up when the agent that created it goes away. Keyed per shell:
/// one job can have several terminals open at once.
pub async fn deposit_pty_master(
    session_dir: &std::path::Path,
    session_id: u32,
    master: std::os::fd::BorrowedFd<'_>,
) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    custody_exchange(
        session_dir,
        custody_payload(CUSTODY_DEPOSIT, session_id),
        vec![master.as_raw_fd()],
        false,
    )
    .await?;
    Ok(())
}

/// Claim a terminal the job has left orphaned, returning its shell id with the
/// descriptor so the caller can release it later. Custody is retained, so the
/// terminal still outlives the agent that just picked it up.
pub async fn reclaim_orphaned_pty(
    session_dir: &std::path::Path,
) -> io::Result<Option<(u32, std::os::fd::OwnedFd)>> {
    let (payload, fds) = custody_exchange(
        session_dir,
        custody_payload(CUSTODY_RECLAIM_ANY, 0),
        Vec::new(),
        true,
    )
    .await?;
    Ok(match parse_custody_payload(&payload) {
        Some((CUSTODY_FOUND, session_id)) => fds.into_iter().next().map(|fd| (session_id, fd)),
        _ => None,
    })
}

/// Stop holding a terminal that has closed.
pub async fn release_pty_master(session_dir: &std::path::Path, session_id: u32) -> io::Result<()> {
    custody_exchange(
        session_dir,
        custody_payload(CUSTODY_RELEASE, session_id),
        Vec::new(),
        false,
    )
    .await?;
    Ok(())
}

/// Reclaim one shell's master, so a replacement agent resumes that terminal
/// rather than starting a new one.
pub async fn reclaim_pty_master(
    session_dir: &std::path::Path,
    session_id: u32,
) -> io::Result<Option<std::os::fd::OwnedFd>> {
    let (payload, fds) = custody_exchange(
        session_dir,
        custody_payload(CUSTODY_RECLAIM, session_id),
        Vec::new(),
        true,
    )
    .await?;
    Ok(match parse_custody_payload(&payload) {
        Some((CUSTODY_FOUND, _)) => fds.into_iter().next(),
        _ => None,
    })
}

pub(crate) const OBLIGATION_FILE: &str = "obligations.jsonl";
const FAILURE_FILE: &str = "failure.txt";
const FORMAT_VERSION: u32 = 1;
/// Oldest session format this build still adopts. Raise it only when a change
/// genuinely cannot be read, since anything older is abandoned, not adopted.
const MIN_SUPPORTED_FORMAT_VERSION: u32 = 1;
pub const PROTOCOL_VERSION: u32 = 1;
const CONTROL_LINE_LIMIT: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
pub enum StepdRequest {
    Hello {
        protocol_version: u32,
        capability: String,
        spurd_instance_id: String,
        run_attempt: u32,
        #[serde(default = "spur_core::step::default_step_id")]
        step_id: spur_core::step::StepId,
    },
    QueryState,
    /// Releases the job for execution. spurd sends it once its own launch
    /// bookkeeping is done, so the workload cannot outrun the agent.
    Start,
    SignalAllocation {
        signal: i32,
    },
    /// Starts a graceful stop. `kill_wait_secs` is how long the agent waits
    /// before it SIGKILLs the job; absent from an agent that does not know it,
    /// and ignored as an unknown field by a supervisor that predates it.
    Shutdown {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kill_wait_secs: Option<u64>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum StepdResponse {
    Hello {
        protocol_version: u32,
        job_id: u32,
        run_attempt: u32,
        step_id: spur_core::step::StepId,
    },
    State {
        job_id: u32,
        run_attempt: u32,
        step_id: spur_core::step::StepId,
        active: bool,
        exit_code: Option<i32>,
        signal: Option<i32>,
        /// The workload's own pid, which owns the job's namespaces.
        job_pid: i32,
        /// Empty when the launch degraded to no isolation, or when talking to
        /// a supervisor from before this field existed.
        #[serde(default)]
        cgroup_path: String,
        /// Set once the supervisor has acknowledged a `Start`. Absent from a
        /// supervisor started by an older spurd, which reads as not yet started.
        #[serde(default)]
        start_acknowledged: bool,
    },
    Acknowledged,
    Rejected {
        message: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "notification", rename_all = "snake_case")]
pub enum AgentNotification {
    StepdCompleted {
        job_id: u32,
        run_attempt: u32,
        step_id: spur_core::step::StepId,
        exit_code: i32,
        signal: i32,
        epilog_failed: bool,
        capability: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum AgentNotificationResponse {
    /// spurd forwarded the completion to the controller; safe to prune.
    Acknowledged,
    /// Cleanup or controller acknowledgement is still pending; retain the
    /// durable record so recovery can finish it.
    Deferred,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepdSnapshot {
    pub job_id: u32,
    pub run_attempt: u32,
    pub step_id: spur_core::step::StepId,
    pub active: bool,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    /// The workload's own pid, which owns the job's namespaces.
    pub job_pid: i32,
    /// Empty when the launch degraded to no isolation.
    pub cgroup_path: String,
    /// An allocation-only supervisor has no gate and reports a zero pid whether or not it was
    /// ever started; this is what tells a repeated `Start` from the first.
    pub start_acknowledged: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "obligation", rename_all = "snake_case")]
pub enum StepdObligation {
    ExitObserved {
        exit_code: i32,
        signal: i32,
        /// Recorded by the agent for a supervisor lost before it recorded an
        /// exit of its own.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        synthesized: bool,
    },
    EpilogCompleted {
        failed: bool,
        /// Recorded by the agent because the supervisor was lost before its
        /// teardown finished. `failed` is always set with it.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        supervisor_lost: bool,
    },
    CompletionAcknowledged,
    ResourcesReleased,
}

/// What the ledger says became of a job's teardown after its last exit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EpilogOutcome {
    Succeeded,
    ScriptFailed,
    SupervisorLost,
}

pub struct StepdObligationLog {
    path: PathBuf,
}

impl StepdObligationLog {
    fn new(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn append(&self, obligation: &StepdObligation) -> io::Result<()> {
        let mut entry = serde_json::to_vec(obligation).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("serialize runtime obligation: {error}"),
            )
        })?;
        entry.push(b'\n');
        let mut options = fs::OpenOptions::new();
        options.read(true).create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        // The supervisor and the agent both append. Holding the lock while
        // judging the tail keeps one from cutting an entry the other is
        // writing or has just written.
        let mut file = nix::fcntl::Flock::lock(
            options.open(&self.path)?,
            nix::fcntl::FlockArg::LockExclusive,
        )
        .map_err(|(_, errno)| io::Error::from(errno))?;
        drop_torn_tail(&mut file)?;
        file.write_all(&entry)?;
        file.sync_data()
    }

    /// When the last obligation was appended. The log is append-only, so its
    /// mtime dates the session's final state without storing a timestamp in it.
    pub fn last_written(&self) -> io::Result<Option<SystemTime>> {
        match fs::metadata(&self.path) {
            Ok(metadata) => metadata.modified().map(Some),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub fn read(&self) -> io::Result<Vec<StepdObligation>> {
        let contents = match fs::read_to_string(&self.path) {
            Ok(contents) => contents,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        // A crash mid-append leaves a partial final line; complete entries are
        // newline-terminated. Drop only that tail — other corruption must fail.
        let complete = contents.rfind('\n').map_or("", |end| &contents[..=end]);
        complete
            .lines()
            .enumerate()
            .map(|(line, entry)| {
                serde_json::from_str(entry).map_err(|error| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("invalid runtime obligation at line {}: {error}", line + 1),
                    )
                })
            })
            .collect()
    }
}

/// Cuts a final line a crash left unfinished, which `read` already skips, so
/// the next entry cannot fuse with it into a complete but malformed record.
fn drop_torn_tail(file: &mut fs::File) -> io::Result<()> {
    let mut contents = Vec::new();
    io::Read::read_to_end(file, &mut contents)?;
    let complete = contents
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map_or(0, |end| end + 1);
    if complete < contents.len() {
        file.set_len(complete as u64)?;
    }
    Ok(())
}

/// `read_line` with no cap on line length; a peer that never sends `\n` grows
/// `line` unboundedly. Bound it to a sane control-protocol frame size.
pub(crate) async fn read_line_bounded<R>(reader: &mut R, line: &mut String) -> io::Result<usize>
where
    R: AsyncBufReadExt + Unpin,
{
    let n = reader
        .take(CONTROL_LINE_LIMIT as u64)
        .read_line(line)
        .await?;
    if n >= CONTROL_LINE_LIMIT && !line.ends_with('\n') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "control line exceeded maximum length",
        ));
    }
    Ok(n)
}

/// Lives in the stepd store root but is not a directory, so the `session_dirs`
/// walk never reaches it.
pub const AGENT_NOTIFY_SOCKET_NAME: &str = "agent.sock";
const STEPD_HANDSHAKE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
const CONTROL_REQUEST_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);
/// Default bound on the pre-launch wait, so an agent that dies mid-launch cannot strand the
/// supervisor holding the job's resources; a launch may override it per job.
const START_GATE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);
/// Ceiling on a controller-requested gate hold, so a bad value cannot strand a supervisor and the
/// job's resources indefinitely. Shared with `spurctld`'s config validation, which keeps the
/// controller's provisioning timeout plus slack below it.
const MAX_START_GATE_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(spur_core::config::MAX_START_GATE_TIMEOUT_SECS);

/// How long a supervisor holds a job at its start gate: the requested seconds capped at
/// `MAX_START_GATE_TIMEOUT`, or `START_GATE_TIMEOUT` when none was requested.
fn start_gate_timeout(requested_secs: u32) -> std::time::Duration {
    match requested_secs {
        0 => START_GATE_TIMEOUT,
        secs => std::time::Duration::from_secs(u64::from(secs)).min(MAX_START_GATE_TIMEOUT),
    }
}
/// Once a connection decides the gate, how long to keep accepting siblings
/// before finalizing — so a Start and Shutdown dispatched near-simultaneously
/// both get seen instead of losing on pure delivery order.
const GATE_DECISION_SETTLE: std::time::Duration = std::time::Duration::from_millis(20);

/// How long an exited terminal's supervisor waits for spurd to take the pty
/// master, so an agent that never comes cannot pin the supervisor forever.
const PTY_HANDOFF_GRACE: std::time::Duration = std::time::Duration::from_secs(10);

/// Keeps an exited terminal's supervisor serving until spurd takes the pty master,
/// the step is torn down, or the grace elapses. Its exit is recorded only after that.
pub struct PtyHandoff {
    claimed: AtomicBool,
    grace: std::time::Duration,
}

impl PtyHandoff {
    pub fn new(grace: std::time::Duration) -> Arc<Self> {
        Arc::new(Self {
            claimed: AtomicBool::new(false),
            grace,
        })
    }

    fn mark_claimed(&self) {
        self.claimed.store(true, Ordering::Release);
    }

    fn is_claimed(&self) -> bool {
        self.claimed.load(Ordering::Acquire)
    }
}

struct StopRequest {
    at: tokio::time::Instant,
    kill_wait: Option<std::time::Duration>,
}

const SIBLING_KILL_MARGIN: std::time::Duration =
    std::time::Duration::from_secs(spur_core::config::SIBLING_KILL_MARGIN_SECS as u64);

/// The least a reap gets after a hold that used up an unknown kill wait's budget.
const MIN_REAP_BUDGET_SECS: u32 = 5;

// A Stepd supervises exactly one step's process tree; each PTY or srun step
// runs under its own Stepd, not a slot in this one.

pub struct Stepd {
    job: Mutex<RunningJob>,
    /// Whether `job` is the workload or a launcher in front of it; decides who a
    /// non-KILL signal may reach.
    tracked: crate::executor::TrackedProcess,
    /// Owned by this supervisor: launch hands the cgroup over and nothing else
    /// on the node tracks it, so teardown here is what removes it.
    cgroup_path: Mutex<Option<PathBuf>>,
    snapshot: Arc<Mutex<StepdSnapshot>>,
    /// Set once, by the first stop request; later ones keep its bound.
    stop: std::sync::OnceLock<StopRequest>,
    launch_gate: Mutex<()>,
    pty_handoff: std::sync::OnceLock<Arc<PtyHandoff>>,
    /// Only ever `Found`: a task not found in time is looked for again by the
    /// next signal. Held across the wait for a launcher's fork; `job` is never
    /// held across that wait. Lock order: `task`, `job`, `cgroup_path`.
    task: Mutex<Option<TaskResolution>>,
    launched_at: std::time::Instant,
    task_budget: std::time::Duration,
    /// Whether this step's supervisor tears the whole job down. Its explicit
    /// signals reach every process of the step, not only its task.
    owns_job_lifetime: bool,
    /// The workload's group as it was when the workload exited, for a step with
    /// no cgroup to reap; see [`Self::kill_leftovers`].
    leftovers: std::sync::Mutex<Option<crate::task_target::Leftovers>>,
}

impl Stepd {
    pub fn new(
        job: RunningJob,
        job_id: u32,
        run_attempt: u32,
        step_id: spur_core::step::StepId,
    ) -> Self {
        let job_pid = job.pid().unwrap_or(0) as i32;
        Self {
            job: Mutex::new(job),
            tracked: crate::executor::TrackedProcess::Workload,
            cgroup_path: Mutex::new(None),
            snapshot: Arc::new(Mutex::new(StepdSnapshot {
                job_id,
                run_attempt,
                step_id,
                active: true,
                exit_code: None,
                signal: None,
                job_pid,
                cgroup_path: String::new(),
                start_acknowledged: false,
            })),
            stop: std::sync::OnceLock::new(),
            launch_gate: Mutex::new(()),
            pty_handoff: std::sync::OnceLock::new(),
            task: Mutex::new(None),
            launched_at: std::time::Instant::now(),
            task_budget: TASK_RESOLVE_BUDGET,
            owns_job_lifetime: spur_core::step::owns_job_lifetime(step_id),
            leftovers: std::sync::Mutex::new(None),
        }
    }

    pub fn tracking(mut self, tracked: crate::executor::TrackedProcess) -> Self {
        self.tracked = tracked;
        self
    }

    #[cfg(test)]
    fn with_task_budget(mut self, budget: std::time::Duration) -> Self {
        self.task_budget = budget;
        self
    }

    /// Looks for the step's task now, so that it is normally known before the
    /// first signal arrives.
    pub fn resolve_task_in_background(self: &Arc<Self>) {
        let session = Arc::clone(self);
        tokio::spawn(async move {
            let mut cached = session.task.lock().await;
            session.resolve_into(&mut cached).await;
        });
    }

    fn remaining_task_budget(&self) -> std::time::Duration {
        self.task_budget.saturating_sub(self.launched_at.elapsed())
    }

    /// Caches a found task in `cached`; any other outcome is returned for this
    /// delivery alone. `None` when `cached` is set or there is no process.
    async fn resolve_into(&self, cached: &mut Option<TaskResolution>) -> Option<TaskResolution> {
        if cached.is_some() {
            return None;
        }
        let job = self.job.lock().await;
        let Some(pid) = job.live_pid() else {
            return (!job.is_allocation_only()).then_some(TaskResolution::LauncherGone);
        };
        let resolution = match self.tracked {
            // Resolved under the guard: the unreaped child cannot be reused.
            crate::executor::TrackedProcess::Workload => workload_target(pid),
            // The launcher's start time is read while the guard keeps it unreaped, so
            // a reused pid cannot pass for it afterwards.
            crate::executor::TrackedProcess::Launcher => {
                let ticks = u32::try_from(pid)
                    .ok()
                    .and_then(|p| process_start_ticks(p).ok());
                drop(job);
                match ticks {
                    Some(ticks) => {
                        resolve_launcher_child(pid, ticks, self.remaining_task_budget()).await
                    }
                    None => TaskResolution::LauncherGone,
                }
            }
        };
        match resolution {
            found @ TaskResolution::Found(_) => {
                *cached = Some(found);
                None
            }
            other => Some(other),
        }
    }

    async fn deliver(&self, sig: nix::sys::signal::Signal) -> anyhow::Result<()> {
        if !routes_to_task(sig) {
            return self.deliver_to(None, sig).await;
        }
        let mut cached = self.task.lock().await;
        let unresolved = self.resolve_into(&mut cached).await;
        self.deliver_to(unresolved.as_ref().or(cached.as_ref()), sig)
            .await
    }

    async fn deliver_to(
        &self,
        task: Option<&TaskResolution>,
        sig: nix::sys::signal::Signal,
    ) -> anyhow::Result<()> {
        let job = self.job.lock().await;
        crate::executor::deliver_signal(
            self.cgroup_path.lock().await.as_deref(),
            &job,
            self.tracked,
            task,
            sig,
        )
    }

    pub async fn snapshot(&self) -> StepdSnapshot {
        self.snapshot.lock().await.clone()
    }

    pub fn await_pty_handoff(&self, handoff: Arc<PtyHandoff>) {
        let installed = self.pty_handoff.set(handoff).is_ok();
        debug_assert!(installed, "a supervisor awaits at most one pty handoff");
    }

    fn may_exit(&self, exited_for: std::time::Duration) -> bool {
        let Some(handoff) = self.pty_handoff.get() else {
            return true;
        };
        handoff.is_claimed() || self.teardown_started() || exited_for >= handoff.grace
    }

    pub async fn adopt_cgroup(&self, cgroup_path: Option<PathBuf>) {
        *self.cgroup_path.lock().await = cgroup_path;
    }

    pub async fn cgroup(&self) -> Option<PathBuf> {
        self.cgroup_path.lock().await.clone()
    }

    fn teardown_started(&self) -> bool {
        self.stop.get().is_some()
    }

    fn record_stop(&self, kill_wait: Option<std::time::Duration>) {
        let _ = self.stop.set(StopRequest {
            at: tokio::time::Instant::now(),
            kill_wait,
        });
    }

    /// How much longer a stopping job's owner may hold its teardown for the
    /// job's other steps, or `None` when no stop is in progress. The bound runs
    /// from the stop request: the kill wait plus [`SIBLING_KILL_MARGIN`] for the
    /// agent's SIGKILL to land, or the cleanup timeout when the agent sent none.
    fn stop_bound(&self, cleanup_timeout_secs: u32) -> Option<std::time::Duration> {
        let stop = self.stop.get()?;
        let bound = match stop.kill_wait {
            Some(kill_wait) => kill_wait.saturating_add(SIBLING_KILL_MARGIN),
            None => std::time::Duration::from_secs(cleanup_timeout_secs.into()),
        };
        Some(bound.saturating_sub(stop.at.elapsed()))
    }

    /// The reap's time budget after a hold of `held`. With a known kill wait the
    /// hold is paid for by the controller's floor; with an unknown one the hold
    /// and the reap share one cleanup timeout.
    fn reap_budget_secs(&self, cleanup_timeout_secs: u32, held: std::time::Duration) -> u32 {
        let unknown_kill_wait = self.stop.get().is_some_and(|stop| stop.kill_wait.is_none());
        if !unknown_kill_wait {
            return cleanup_timeout_secs;
        }
        let held_secs = u32::try_from(held.as_secs()).unwrap_or(u32::MAX);
        cleanup_timeout_secs
            .saturating_sub(held_secs)
            .max(MIN_REAP_BUDGET_SECS.min(cleanup_timeout_secs))
    }

    pub async fn poll_completion(&self) -> io::Result<()> {
        let (allocation_only, completed) = {
            let mut job = self.job.lock().await;
            let allocation_only = job.is_allocation_only();
            let completed = self.reap_if_exited(&mut job).await?;
            (allocation_only, completed)
        };
        if let Some((exit_code, signal)) = completed {
            let mut snapshot = self.snapshot.lock().await;
            snapshot.active = false;
            snapshot.exit_code = Some(exit_code);
            snapshot.signal = Some(signal);
            return Ok(());
        }
        // An extern-step (allocation-only) stepd has no process of its own to
        // wait on — a requested teardown is itself the completion signal.
        if allocation_only && self.teardown_started() {
            let mut snapshot = self.snapshot.lock().await;
            snapshot.active = false;
            snapshot.signal = Some(nix::sys::signal::Signal::SIGTERM as i32);
        }
        Ok(())
    }

    /// The only way the tracked process is reaped. Without a cgroup nothing reaps
    /// what the workload started, so its group is recorded while the exited
    /// leader is still a zombie holding the group id, and the leader is reaped
    /// only afterwards. `None`: still running.
    async fn reap_if_exited(&self, job: &mut RunningJob) -> io::Result<Option<(i32, i32)>> {
        if self.cgroup_path.lock().await.is_none() {
            match job.peek_exit() {
                crate::executor::ExitPeek::Running => return Ok(None),
                crate::executor::ExitPeek::Exited(pid) => self.capture_leftovers(pid),
                crate::executor::ExitPeek::Unknown => {}
            }
        }
        job.try_wait().map_err(io::Error::other)
    }

    fn capture_leftovers(&self, leader: i32) {
        let Ok(mut leftovers) = self.leftovers.lock() else {
            return;
        };
        if leftovers.is_none() {
            *leftovers = Some(crate::task_target::Leftovers::capture(leader));
        }
    }

    /// SIGKILLs what a workload left running in its own process group. Only for a
    /// step with no cgroup; a sibling step's workload is a group of its own.
    pub fn kill_leftovers(&self) {
        let Ok(leftovers) = self.leftovers.lock() else {
            return;
        };
        if let Some(leftovers) = leftovers.as_ref() {
            leftovers.kill();
        }
    }

    pub async fn signal(&self, signal: i32) -> io::Result<()> {
        let signal = nix::sys::signal::Signal::try_from(signal).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid signal: {error}"),
            )
        })?;
        let delivered = if self.owns_job_lifetime {
            self.deliver_to(None, signal).await
        } else {
            self.deliver(signal).await
        };
        delivered.map_err(io::Error::other)?;
        if signal == nix::sys::signal::Signal::SIGKILL {
            match self.cgroup_path.lock().await.as_deref() {
                // Atomic kernel-level SIGKILL, reaching anything a
                // cgroup.procs snapshot could have raced past.
                Some(cgroup_path) => {
                    if let Err(error) = crate::executor::cgroup_kill(cgroup_path) {
                        tracing::warn!(%error, path = %cgroup_path.display(), "cgroup.kill failed");
                    }
                }
                // The leader is reaped, so delivery found no pid.
                None => self.kill_leftovers(),
            }
        }
        Ok(())
    }

    pub async fn begin_teardown(&self, kill_wait: Option<std::time::Duration>) {
        let launch_gate = self.launch_gate.lock().await;
        self.record_stop(kill_wait);
        drop(launch_gate);
        if let Err(error) = self.deliver(nix::sys::signal::Signal::SIGTERM).await {
            tracing::warn!(%error, "failed to terminate stepd process during teardown");
        }
    }
}

impl StepdSnapshot {
    /// What a supervisor reports while it still holds its workload at the launch gate.
    fn at_gate(descriptor: &StepdDescriptor) -> Self {
        Self {
            job_id: descriptor.job_id,
            run_attempt: descriptor.run_attempt,
            step_id: descriptor.step_id,
            active: true,
            exit_code: None,
            signal: None,
            job_pid: 0,
            cgroup_path: String::new(),
            start_acknowledged: false,
        }
    }

    /// Whether the supervisor has not yet been released: a released workload has a pid and an
    /// allocation-only one has acknowledged a `Start`. The gate answers with [`Self::at_gate`].
    pub fn awaiting_release(&self) -> bool {
        self.active
            && self.job_pid == 0
            && self.exit_code.is_none()
            && self.signal.is_none()
            && !self.start_acknowledged
    }

    pub fn response(&self) -> StepdResponse {
        StepdResponse::State {
            job_id: self.job_id,
            run_attempt: self.run_attempt,
            step_id: self.step_id,
            active: self.active,
            exit_code: self.exit_code,
            signal: self.signal,
            job_pid: self.job_pid,
            cgroup_path: String::new(),
            start_acknowledged: self.start_acknowledged,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepdDescriptor {
    #[serde(default = "spur_core::config::default_cgroup_cleanup_timeout")]
    pub cleanup_timeout_secs: u32,
    pub format_version: u32,
    pub job_id: u32,
    pub run_attempt: u32,
    #[serde(default = "spur_core::step::default_step_id")]
    pub step_id: spur_core::step::StepId,
    pub pid: u32,
    pub process_start_ticks: u64,
    /// Proves ownership while the launcher is live but the child has not bound
    /// runtime.sock yet; a socket probe cannot protect that pre-bind interval.
    #[serde(default)]
    pub launcher_pid: u32,
    #[serde(default)]
    pub launcher_start_ticks: u64,
    pub socket_path: PathBuf,
    pub cgroup_path: PathBuf,
    #[serde(default)]
    pub capability: String,
    #[serde(default)]
    pub owner: String,
    #[serde(default)]
    pub uid: u32,
    #[serde(default)]
    pub gid: u32,
    #[serde(default)]
    pub work_dir: String,
    /// What the job was launched into, so an agent that restarts can put work
    /// back inside it rather than beside it on the host.
    #[serde(default)]
    pub has_pid_namespace: bool,
    #[serde(default)]
    pub has_user_namespace: bool,
    #[serde(default)]
    pub has_mount_namespace: bool,
    #[serde(default)]
    pub resources: StepdJobResources,
    /// The workload itself, not the supervisor. Without a cgroup to watch
    /// empty, this identity is the only proof that fencing actually killed it.
    #[serde(default)]
    pub workload_pid: u32,
    #[serde(default)]
    pub workload_start_ticks: u64,
    /// Where the workload's output actually landed, resolved at launch: an
    /// agent that restarts has no spec left to re-derive it from.
    #[serde(default)]
    pub stdout_path: String,
    #[serde(default)]
    pub stderr_path: String,
    /// `None` for an uncontainerized job. Cleanup has to unmount an overlay
    /// before removing it, so guessing the mode leaks the mounts.
    #[serde(default)]
    pub container_rootfs_mode: Option<crate::container::RootfsMode>,
    /// The image the job runs in, as requested; empty without a job container
    /// or when the session predates recording it.
    #[serde(default)]
    pub container_image: String,
    #[serde(default)]
    pub cred_id: String,
    #[serde(default)]
    pub cred_kid: String,
    #[serde(default)]
    pub cred_digest: String,
    /// For an interactive session, the numbered step its `srun --pty`
    /// invocation created. Every invocation in a job shares the interactive
    /// slot, so the exit report needs this to say which one ended.
    #[serde(default)]
    pub pty_step_id: Option<spur_core::step::StepId>,
}

impl StepdDescriptor {
    /// Records the container the session's job runs in, so a recovered session
    /// still tells a step naming another image from one naming the job's own.
    pub fn record_job_container(&mut self, launch_spec: &StepdLaunchSpec) {
        self.container_rootfs_mode = launch_spec.container_rootfs_mode.clone();
        self.container_image = launch_spec
            .container
            .as_ref()
            .map(|c| c.config.image.clone())
            .unwrap_or_default();
    }

    pub fn cleanup_cgroup_path(&self) -> PathBuf {
        if self.cgroup_path.as_os_str().is_empty() {
            return crate::executor::reapable_cgroup_path(
                self.job_id,
                self.run_attempt,
                self.step_id,
            );
        }
        crate::cgroup_cleanup::owned_cgroup(&self.cgroup_path, self.step_id).to_path_buf()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new(
        job_id: u32,
        run_attempt: u32,
        step_id: spur_core::step::StepId,
        pid: u32,
        process_start_ticks: u64,
        socket_path: PathBuf,
        cgroup_path: PathBuf,
    ) -> Self {
        Self {
            cleanup_timeout_secs: spur_core::config::default_cgroup_cleanup_timeout(),
            format_version: FORMAT_VERSION,
            job_id,
            run_attempt,
            step_id,
            pid,
            process_start_ticks,
            launcher_pid: 0,
            launcher_start_ticks: 0,
            socket_path,
            cgroup_path,
            capability: uuid::Uuid::new_v4().to_string(),
            owner: String::new(),
            uid: 0,
            gid: 0,
            work_dir: String::new(),
            has_pid_namespace: false,
            has_user_namespace: false,
            has_mount_namespace: false,
            resources: StepdJobResources::default(),
            workload_pid: 0,
            workload_start_ticks: 0,
            stdout_path: String::new(),
            stderr_path: String::new(),
            container_rootfs_mode: None,
            container_image: String::new(),
            cred_id: String::new(),
            cred_kid: String::new(),
            cred_digest: String::new(),
            pty_step_id: None,
        }
    }

    /// Published before the supervisor exists, so it names the launcher rather
    /// than a supervisor: nothing may signal it or adopt it as one.
    pub(crate) fn is_provisional(&self) -> bool {
        self.pid == 0
    }

    /// Stamps this agent's identity on a descriptor published before the spawn,
    /// so its liveness answers for the session until the supervisor takes over.
    pub(crate) fn mark_provisional(&mut self) {
        self.pid = 0;
        self.process_start_ticks = 0;
        self.launcher_pid = std::process::id();
        self.launcher_start_ticks = process_start_ticks(self.launcher_pid).unwrap_or(0);
    }
}

pub(crate) fn record_resources_released(descriptor: &StepdDescriptor) -> io::Result<()> {
    let session_dir = descriptor.socket_path.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "runtime socket path has no session directory",
        )
    })?;
    let obligations = StepdObligationLog::new(session_dir.join(OBLIGATION_FILE));
    if obligations
        .read()?
        .iter()
        .any(|obligation| matches!(obligation, StepdObligation::ResourcesReleased))
    {
        return prune_finalized_session(session_dir, &obligations, descriptor.step_id).map(|_| ());
    }
    match obligations.append(&StepdObligation::ResourcesReleased) {
        Err(error) if error.kind() == io::ErrorKind::NotFound && !session_dir.try_exists()? => {
            return Ok(());
        }
        result => result?,
    }
    prune_finalized_session(session_dir, &obligations, descriptor.step_id).map(|_| ())
}

fn finalized_obligations(obligations: &[StepdObligation]) -> bool {
    let mut exit_observed = false;
    let mut completion_acknowledged = false;
    let mut resources_released = false;

    for obligation in obligations {
        match obligation {
            StepdObligation::ExitObserved { .. } => {
                exit_observed = true;
                completion_acknowledged = false;
            }
            StepdObligation::CompletionAcknowledged if exit_observed => {
                completion_acknowledged = true;
            }
            StepdObligation::ResourcesReleased => resources_released = true,
            StepdObligation::CompletionAcknowledged | StepdObligation::EpilogCompleted { .. } => {}
        }
    }

    completion_acknowledged && resources_released
}

/// A user step's exit is reported to a controller that discards it — the answer
/// only ever reaches the caller parked on `await_step`. Keep the record until
/// that caller has had every chance to ask, across as many agent restarts as
/// the window holds; a caller that never returns cannot pin it past that.
/// Returns when it settled, so a caller bounding the retained set can order it.
fn retained_settled_answer(
    obligations: &StepdObligationLog,
    step_id: spur_core::step::StepId,
) -> io::Result<Option<SystemTime>> {
    if !spur_core::step::is_user_step(step_id) {
        return Ok(None);
    }
    Ok(obligations.last_written()?.filter(|settled_at| {
        SystemTime::now()
            .duration_since(*settled_at)
            .is_ok_and(|age| age < crate::step_completion::SETTLED_RETENTION)
    }))
}

/// Whether nothing has spoken for a session long enough to call it abandoned.
/// Falls back to the directory when no obligation was ever recorded.
fn session_is_abandoned(session_dir: &Path, now: SystemTime) -> bool {
    let obligations = session_dir.join(OBLIGATION_FILE);
    let touched = fs::metadata(&obligations)
        .or_else(|_| fs::metadata(session_dir))
        .and_then(|meta| meta.modified());
    touched.is_ok_and(|touched| {
        now.duration_since(touched)
            .is_ok_and(|age| age > crate::step_completion::ORPHAN_RETENTION)
    })
}

/// What a sweep did with one session, so a caller can bound the answers it
/// chose to keep rather than rediscovering which ones those were.
enum SweptSession {
    Unfinalized,
    Pruned,
    RetainedAnswer { settled_at: SystemTime },
}

fn session_cleanup_pending(session_dir: &Path) -> io::Result<bool> {
    let pending = session_dir
        .parent()
        .zip(session_dir.file_name())
        .map(|(root, name)| {
            root.join("cleanup")
                .join(format!("{}.json", name.to_string_lossy()))
        });
    Ok(pending
        .as_ref()
        .map(|path| path.try_exists())
        .transpose()?
        .unwrap_or(false))
}

fn sweep_finalized_session(
    session_dir: &Path,
    obligations: &StepdObligationLog,
    step_id: spur_core::step::StepId,
) -> io::Result<SweptSession> {
    if session_cleanup_pending(session_dir)? {
        return Ok(SweptSession::Unfinalized);
    }
    if !finalized_obligations(&obligations.read()?) {
        return Ok(SweptSession::Unfinalized);
    }
    if let Some(settled_at) = retained_settled_answer(obligations, step_id)? {
        return Ok(SweptSession::RetainedAnswer { settled_at });
    }
    fs::remove_dir_all(session_dir)?;
    Ok(SweptSession::Pruned)
}

fn prune_finalized_session(
    session_dir: &Path,
    obligations: &StepdObligationLog,
    step_id: spur_core::step::StepId,
) -> io::Result<bool> {
    Ok(matches!(
        sweep_finalized_session(session_dir, obligations, step_id)?,
        SweptSession::Pruned
    ))
}

/// Session records carry the job's environment, so they are owner-only.
pub(crate) fn write_private(path: &Path, contents: &[u8]) -> io::Result<()> {
    let mut options = fs::OpenOptions::new();
    options.create(true).truncate(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    // `mode` only applies on creation, so tighten a record left behind at 0644.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    file.write_all(contents)
}

/// Records why a launch never produced a workload, on the node and to the user.
/// `uid`/`gid` own the `--error` stream: it is the user's own path, so it is
/// opened as the user, never as the root supervisor that could be steered
/// through a symlink into a file the user cannot write.
pub(crate) fn record_launch_failure(
    session_dir: &Path,
    stderr_path: &str,
    uid: u32,
    gid: u32,
    error: &dyn std::fmt::Display,
) {
    let failure_path = session_dir.join(FAILURE_FILE);
    if let Err(write_error) = write_private(&failure_path, error.to_string().as_bytes()) {
        tracing::warn!(%write_error, path = %failure_path.display(),
            "failed to record stepd failure");
    }
    report_to_job_stderr(stderr_path, uid, gid, error);
}

/// The agent reads `failure.txt` as "the script never started", so an error
/// raised once the workload was spawned only goes to the job's own stream.
pub(crate) fn record_executor_failure(
    session_dir: &Path,
    stderr_path: &str,
    uid: u32,
    gid: u32,
    error: &crate::executor::LaunchError,
) {
    if error.workload_spawned() {
        report_to_job_stderr(stderr_path, uid, gid, error);
    } else {
        record_launch_failure(session_dir, stderr_path, uid, gid, error);
    }
}

/// A step's output outlives its failed launch, as it does a step that ran: it holds
/// the reason srun shows, and goes with the job's folder.
fn clear_spool_of_failed_launch(job_id: u32, step_id: spur_core::step::StepId) {
    if spur_core::step::owns_job_lifetime(step_id) {
        crate::executor::cleanup_job_spool(job_id);
    }
}

/// The workload ran, so this stays out of the failure file, which the agent
/// reads as "the script never started".
fn report_error_after_launch(
    job_id: u32,
    stderr_path: &str,
    uid: u32,
    gid: u32,
    error: &dyn std::fmt::Display,
) {
    tracing::warn!(job_id, %error, "supervisor failed after the workload was launched");
    report_to_job_stderr(stderr_path, uid, gid, error);
}

fn report_to_job_stderr(stderr_path: &str, uid: u32, gid: u32, error: &dyn std::fmt::Display) {
    if stderr_path.is_empty() {
        return;
    }
    // As the job user: a stream the launch never opened stays absent, and a
    // stream the user cannot write (a planted symlink) is refused, not followed.
    let line = format!("spurstepd: {error}\n");
    if let Err(write_error) =
        crate::executor::append_as_user(uid, gid, stderr_path, line.as_bytes())
    {
        tracing::warn!(%write_error, stderr_path,
            "failed to report a supervisor error to the job's error stream");
    }
}

pub fn validate_hello(
    descriptor: &StepdDescriptor,
    capability: &str,
    expected_capability: &str,
    protocol_version: u32,
    run_attempt: u32,
    step_id: spur_core::step::StepId,
) -> StepdResponse {
    if protocol_version != PROTOCOL_VERSION {
        return StepdResponse::Rejected {
            message: format!(
                "runtime protocol {protocol_version} is incompatible with {PROTOCOL_VERSION}"
            ),
        };
    }
    if expected_capability.is_empty()
        || capability.len() != expected_capability.len()
        || !bool::from(subtle::ConstantTimeEq::ct_eq(
            capability.as_bytes(),
            expected_capability.as_bytes(),
        ))
    {
        return StepdResponse::Rejected {
            message: "runtime capability rejected".into(),
        };
    }
    if run_attempt != descriptor.run_attempt || step_id != descriptor.step_id {
        return StepdResponse::Rejected {
            message: "runtime attempt is stale".into(),
        };
    }
    StepdResponse::Hello {
        protocol_version,
        job_id: descriptor.job_id,
        run_attempt: descriptor.run_attempt,
        step_id: descriptor.step_id,
    }
}

#[cfg(test)]
pub async fn accept_hello(
    listener: &UnixListener,
    descriptor: &StepdDescriptor,
    expected_capability: &str,
) -> io::Result<(UnixStream, String)> {
    let (stream, _) = listener.accept().await?;
    accept_hello_stream(stream, descriptor, expected_capability).await
}

async fn accept_hello_stream(
    stream: UnixStream,
    descriptor: &StepdDescriptor,
    expected_capability: &str,
) -> io::Result<(UnixStream, String)> {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    read_line_bounded(&mut reader, &mut line).await?;
    let request: StepdRequest = serde_json::from_str(&line).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid runtime request: {error}"),
        )
    })?;
    let StepdRequest::Hello {
        protocol_version,
        capability,
        spurd_instance_id,
        run_attempt,
        step_id,
    } = request
    else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "runtime connection did not begin with hello",
        ));
    };
    let response = validate_hello(
        descriptor,
        &capability,
        expected_capability,
        protocol_version,
        run_attempt,
        step_id,
    );
    let accepted = matches!(response, StepdResponse::Hello { .. });
    let mut stream = reader.into_inner();
    let response = serde_json::to_vec(&response).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("encode runtime response: {error}"),
        )
    })?;
    stream.write_all(&response).await?;
    stream.write_all(b"\n").await?;
    if !accepted {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "runtime hello rejected",
        ));
    }
    Ok((stream, spurd_instance_id))
}

pub async fn query_state(
    descriptor: &StepdDescriptor,
    spurd_instance_id: String,
) -> io::Result<StepdSnapshot> {
    match stepd_request(descriptor, spurd_instance_id, StepdRequest::QueryState).await? {
        StepdResponse::State {
            job_id,
            run_attempt,
            step_id,
            active,
            exit_code,
            signal,
            job_pid,
            cgroup_path,
            start_acknowledged,
        } if job_id == descriptor.job_id
            && run_attempt == descriptor.run_attempt
            && step_id == descriptor.step_id =>
        {
            Ok(StepdSnapshot {
                job_id,
                run_attempt,
                step_id,
                active,
                exit_code,
                signal,
                job_pid,
                cgroup_path,
                start_acknowledged,
            })
        }
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "runtime state identity mismatch",
        )),
    }
}

/// Releases a supervisor's job for execution.
pub async fn start_job(descriptor: &StepdDescriptor, spurd_instance_id: String) -> io::Result<()> {
    match stepd_request(descriptor, spurd_instance_id, StepdRequest::Start).await? {
        StepdResponse::Acknowledged => Ok(()),
        StepdResponse::Rejected { message } => Err(io::Error::other(message)),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unexpected response to start",
        )),
    }
}

pub async fn signal_allocation(
    descriptor: &StepdDescriptor,
    spurd_instance_id: String,
    signal: i32,
) -> io::Result<()> {
    match stepd_request(
        descriptor,
        spurd_instance_id,
        StepdRequest::SignalAllocation { signal },
    )
    .await?
    {
        StepdResponse::Acknowledged => Ok(()),
        StepdResponse::Rejected { message } => {
            Err(io::Error::new(io::ErrorKind::PermissionDenied, message))
        }
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "runtime signal response was invalid",
        )),
    }
}

/// `kill_wait` is the agent's wait before it SIGKILLs the job, when it has one.
pub async fn shutdown_allocation(
    descriptor: &StepdDescriptor,
    spurd_instance_id: String,
    kill_wait: Option<std::time::Duration>,
) -> io::Result<()> {
    let request = StepdRequest::Shutdown {
        kill_wait_secs: kill_wait.map(|wait| wait.as_secs()),
    };
    match stepd_request(descriptor, spurd_instance_id, request).await? {
        StepdResponse::Acknowledged => Ok(()),
        StepdResponse::Rejected { message } => {
            Err(io::Error::new(io::ErrorKind::PermissionDenied, message))
        }
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "runtime shutdown response was invalid",
        )),
    }
}

/// Bounds one whole control exchange: connect, hello, request, reply. Every
/// request here is an ack the supervisor answers at once, so nothing on this
/// path legitimately blocks — a wedged peer that accepts but never answers must
/// not pin a cancel, a signal, or a dispatch forever.
const STEPD_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

// Paused-time tests drive a real socket, and tokio auto-advances the virtual
// clock to the nearest timer whenever the runtime looks idle, firing the bound
// mid-handshake. Per-thread because a `#[tokio::test]` runtime is current-thread.
#[cfg(test)]
thread_local! {
    static REQUEST_TIMEOUT: std::cell::Cell<Option<std::time::Duration>> =
        const { std::cell::Cell::new(Some(STEPD_REQUEST_TIMEOUT)) };
}

#[cfg(test)]
fn request_timeout() -> Option<std::time::Duration> {
    REQUEST_TIMEOUT.with(|timeout| timeout.get())
}

#[cfg(not(test))]
fn request_timeout() -> Option<std::time::Duration> {
    Some(STEPD_REQUEST_TIMEOUT)
}

/// Lifts the control-exchange bound on this thread until dropped.
#[cfg(test)]
pub(crate) struct UnboundedRequests(Option<std::time::Duration>);

#[cfg(test)]
impl UnboundedRequests {
    pub(crate) fn new() -> Self {
        Self(REQUEST_TIMEOUT.with(|timeout| timeout.replace(None)))
    }
}

#[cfg(test)]
impl Drop for UnboundedRequests {
    fn drop(&mut self) {
        REQUEST_TIMEOUT.with(|timeout| timeout.set(self.0));
    }
}

async fn stepd_request(
    descriptor: &StepdDescriptor,
    spurd_instance_id: String,
    request: StepdRequest,
) -> io::Result<StepdResponse> {
    let exchange = async {
        let (mut reader, mut writer) = stepd_connect(descriptor, spurd_instance_id).await?;
        write_request(&mut writer, &request).await?;
        read_response(&mut reader).await
    };
    let Some(bound) = request_timeout() else {
        return exchange.await;
    };
    tokio::time::timeout(bound, exchange)
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "runtime did not answer"))?
}

async fn stepd_connect(
    descriptor: &StepdDescriptor,
    spurd_instance_id: String,
) -> io::Result<(
    BufReader<tokio::net::unix::OwnedReadHalf>,
    tokio::net::unix::OwnedWriteHalf,
)> {
    let stream = UnixStream::connect(&descriptor.socket_path).await?;
    let (reader, mut writer) = stream.into_split();
    let mut reader = BufReader::new(reader);
    stepd_hello(&mut reader, &mut writer, descriptor, spurd_instance_id).await?;
    Ok((reader, writer))
}

async fn stepd_hello(
    reader: &mut BufReader<tokio::net::unix::OwnedReadHalf>,
    writer: &mut tokio::net::unix::OwnedWriteHalf,
    descriptor: &StepdDescriptor,
    spurd_instance_id: String,
) -> io::Result<()> {
    let hello = StepdRequest::Hello {
        protocol_version: PROTOCOL_VERSION,
        capability: descriptor.capability.clone(),
        spurd_instance_id,
        run_attempt: descriptor.run_attempt,
        step_id: descriptor.step_id,
    };
    write_request(writer, &hello).await?;
    match read_response(reader).await? {
        StepdResponse::Hello {
            protocol_version,
            job_id,
            run_attempt,
            step_id,
        } if job_id == descriptor.job_id
            && run_attempt == descriptor.run_attempt
            && step_id == descriptor.step_id
            && protocol_version == PROTOCOL_VERSION =>
        {
            Ok(())
        }
        StepdResponse::Rejected { message } => {
            Err(io::Error::new(io::ErrorKind::PermissionDenied, message))
        }
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "runtime hello identity mismatch",
        )),
    }
}

async fn write_request(
    writer: &mut tokio::net::unix::OwnedWriteHalf,
    request: &StepdRequest,
) -> io::Result<()> {
    let request = serde_json::to_vec(request).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("encode runtime request: {error}"),
        )
    })?;
    writer.write_all(&request).await?;
    writer.write_all(b"\n").await
}

async fn read_response(
    reader: &mut BufReader<tokio::net::unix::OwnedReadHalf>,
) -> io::Result<StepdResponse> {
    let mut line = String::new();
    read_line_bounded(reader, &mut line).await?;
    serde_json::from_str(&line).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid runtime response: {error}"),
        )
    })
}

const AGENT_NOTIFY_ATTEMPTS: u32 = 5;
const AGENT_NOTIFY_RETRY_GAP: std::time::Duration = std::time::Duration::from_secs(1);
const AGENT_NOTIFY_ATTEMPT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Push this session's completion to spurd. `None` means the caller must
/// leave the durable record for spurd's next-startup recovery scan.
pub(crate) async fn notify_agent_completion(
    agent_socket: &Path,
    notification: &AgentNotification,
) -> Option<AgentNotificationResponse> {
    for attempt in 1..=AGENT_NOTIFY_ATTEMPTS {
        let outcome = tokio::time::timeout(
            AGENT_NOTIFY_ATTEMPT_TIMEOUT,
            try_notify_agent(agent_socket, notification),
        )
        .await
        .unwrap_or_else(|_| {
            Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "spurd did not answer",
            ))
        });
        match outcome {
            Ok(response) => return Some(response),
            Err(error) => {
                tracing::warn!(
                    attempt,
                    %error,
                    "failed to notify spurd of stepd completion"
                );
                if attempt < AGENT_NOTIFY_ATTEMPTS {
                    tokio::time::sleep(AGENT_NOTIFY_RETRY_GAP).await;
                }
            }
        }
    }
    None
}

async fn try_notify_agent(
    agent_socket: &Path,
    notification: &AgentNotification,
) -> io::Result<AgentNotificationResponse> {
    let stream = UnixStream::connect(agent_socket).await?;
    let (reader, mut writer) = stream.into_split();
    let payload = serde_json::to_vec(notification).map_err(io::Error::other)?;
    writer.write_all(&payload).await?;
    writer.write_all(b"\n").await?;
    let mut reader = BufReader::new(reader);
    let mut line = String::new();
    read_line_bounded(&mut reader, &mut line).await?;
    serde_json::from_str(&line).map_err(io::Error::other)
}

/// Only a terminal's own supervisor has an agent coming to take its pty master.
fn awaits_pty_handoff(step_id: spur_core::step::StepId, deposited: bool) -> bool {
    deposited && step_id == spur_core::step::STEP_INTERACTIVE
}

/// Replies to a reclaim, and only a master that was actually sent counts as claimed.
async fn hand_back_pty(
    raw: std::os::fd::RawFd,
    reply: u8,
    session_id: u32,
    fds: Vec<std::os::fd::OwnedFd>,
    handoff: &PtyHandoff,
) -> io::Result<()> {
    bounded_custody_reply(raw, custody_payload(reply, session_id), fds).await?;
    if reply == CUSTODY_FOUND {
        handoff.mark_claimed();
    }
    Ok(())
}

/// Holds each open terminal's pty master for this job. Keyed per shell, since a
/// job can have several at once, and retained after a hand-back so the terminal
/// still outlives however many agents come and go.
async fn serve_pty_custody(listener: UnixListener, handoff: Arc<PtyHandoff>) {
    use std::os::fd::AsRawFd;
    let held: std::sync::Arc<Mutex<HashMap<u32, std::os::fd::OwnedFd>>> =
        std::sync::Arc::new(Mutex::new(HashMap::new()));
    while let Ok((stream, _)) = listener.accept().await {
        let held = held.clone();
        let handoff = handoff.clone();
        tokio::spawn(async move {
            let Ok(stream) = stream.into_std() else {
                return;
            };
            if stream.set_nonblocking(false).is_err() {
                return;
            }
            // Raw blocking recvmsg (fd-passing needs it), so a silent client
            // strands a blocking-pool thread, not a worker this process needs.
            let raw = stream.as_raw_fd();
            let received = match request_timeout() {
                Some(bound) => tokio::time::timeout(
                    bound,
                    tokio::task::spawn_blocking(move || recv_custody(raw)),
                )
                .await
                .ok()
                .and_then(|joined| joined.ok()),
                None => tokio::task::spawn_blocking(move || recv_custody(raw))
                    .await
                    .ok(),
            };
            let Some(Ok((payload, fds))) = received else {
                return;
            };
            let Some((opcode, session_id)) = parse_custody_payload(&payload) else {
                tracing::warn!("malformed pty custody request");
                return;
            };
            let mut custody = held.lock().await;
            match opcode {
                CUSTODY_DEPOSIT => match fds.into_iter().next() {
                    Some(master) => {
                        custody.insert(session_id, master);
                        tracing::debug!(session_id, held = custody.len(), "pty custody: deposited");
                    }
                    None => tracing::warn!(session_id, "pty custody deposit carried no descriptor"),
                },
                CUSTODY_RECLAIM_ANY => {
                    tracing::debug!(held = custody.len(), "pty custody: reclaim-any");
                    let claimed = custody.iter().next().map(|(id, fd)| (*id, fd.try_clone()));
                    // A duplicate, not the map's own fd: the deferred reply below
                    // outlives this lock, and the map entry can be removed or
                    // replaced (a concurrent release/deposit) before it runs.
                    let (reply, id, fds) = match claimed {
                        Some((id, Ok(dup))) => (CUSTODY_FOUND, id, vec![dup]),
                        Some((_, Err(error))) => {
                            tracing::warn!(%error, "failed to duplicate an orphaned pty's fd");
                            (CUSTODY_ABSENT, 0, Vec::new())
                        }
                        None => (CUSTODY_ABSENT, 0, Vec::new()),
                    };
                    drop(custody);
                    if let Err(error) = hand_back_pty(raw, reply, id, fds, &handoff).await {
                        tracing::warn!(%error, "failed to hand back an orphaned pty");
                    }
                }
                CUSTODY_RELEASE => {
                    custody.remove(&session_id);
                }
                CUSTODY_RECLAIM => {
                    let (reply, fds) = match custody
                        .get(&session_id)
                        .map(std::os::fd::OwnedFd::try_clone)
                    {
                        Some(Ok(dup)) => (CUSTODY_FOUND, vec![dup]),
                        Some(Err(error)) => {
                            tracing::warn!(session_id, %error, "failed to duplicate a pty master's fd");
                            (CUSTODY_ABSENT, Vec::new())
                        }
                        None => (CUSTODY_ABSENT, Vec::new()),
                    };
                    drop(custody);
                    if let Err(error) = hand_back_pty(raw, reply, session_id, fds, &handoff).await {
                        tracing::warn!(session_id, %error, "failed to hand back a pty master");
                    }
                }
                _ => tracing::warn!(session_id, opcode, "unknown pty custody opcode"),
            }
        });
    }
}

pub async fn serve_control(stream: UnixStream, session: &Stepd) -> io::Result<()> {
    let mut reader = BufReader::new(stream);
    loop {
        let mut line = String::new();
        // A connected client that never sends another request (hung, or
        // deliberately holding the socket open) must not pin this task
        // forever; the handshake already bounds how long accepting a new
        // connection can take, this bounds each subsequent request on it.
        let read = tokio::time::timeout(
            CONTROL_REQUEST_IDLE_TIMEOUT,
            read_line_bounded(&mut reader, &mut line),
        )
        .await
        .map_err(|_| {
            io::Error::new(io::ErrorKind::TimedOut, "control connection idle timeout")
        })??;
        if read == 0 {
            return Ok(());
        }
        let request: StepdRequest = serde_json::from_str(&line).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid runtime request: {error}"),
            )
        })?;
        let response = match request {
            StepdRequest::QueryState => {
                let mut response = session.snapshot().await.response();
                if let StepdResponse::State {
                    ref mut cgroup_path,
                    ..
                } = response
                {
                    *cgroup_path = session
                        .cgroup()
                        .await
                        .map(|path| path.to_string_lossy().into_owned())
                        .unwrap_or_default();
                }
                response
            }
            // The job is already running by the time control is served, so a
            // repeat Start (a retrying agent) is a no-op rather than an error.
            StepdRequest::Start => {
                session.snapshot.lock().await.start_acknowledged = true;
                StepdResponse::Acknowledged
            }
            StepdRequest::Shutdown { kill_wait_secs } => {
                let kill_wait = kill_wait_secs.map(std::time::Duration::from_secs);
                session.begin_teardown(kill_wait).await;
                StepdResponse::Acknowledged
            }
            StepdRequest::SignalAllocation { signal } => match session.signal(signal).await {
                Ok(()) => StepdResponse::Acknowledged,
                Err(error) => StepdResponse::Rejected {
                    message: error.to_string(),
                },
            },
            StepdRequest::Hello { .. } => StepdResponse::Rejected {
                message: "runtime hello is only valid as the first request".into(),
            },
        };
        let response = serde_json::to_vec(&response).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("encode runtime response: {error}"),
            )
        })?;
        reader.get_mut().write_all(&response).await?;
        reader.get_mut().write_all(b"\n").await?;
    }
}

/// How the pre-launch gate ended: released to run, or cancelled before
/// running — the only way out besides the start-gate timeout (`START_GATE_TIMEOUT` unless the
/// launch overrides it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GateOutcome {
    Released,
    Cancelled,
}

/// A supervisor's launch gate on `listener`, for agent tests that need one
/// holding its job back.
#[cfg(test)]
pub(crate) async fn serve_launch_gate(listener: &UnixListener, descriptor: &StepdDescriptor) {
    let _ = await_start(listener, descriptor).await;
}

/// Serves the control socket before the job exists, so spurd's handshake
/// completes without waiting on the launch. Returns once Start arrives, or
/// once a cancel arrives telling this session to give up before starting.
async fn await_start(
    listener: &UnixListener,
    descriptor: &StepdDescriptor,
) -> io::Result<GateOutcome> {
    // Single authority for the gate's outcome, so a racing Start and
    // Shutdown can't both be told they won. `Cancelled` always wins once
    // seen (via `claim_decision`); `Released` only holds if nothing decided.
    let decision: Arc<Mutex<Option<GateOutcome>>> = Arc::new(Mutex::new(None));
    // Connections are served concurrently: the agent's readiness probe and its
    // later Start (or cancel) arrive on separate connections, and the first
    // must not block the second.
    let (decided, mut is_decided) = tokio::sync::mpsc::channel::<()>(1);
    // Set once the first decisive connection notifies. Accepting keeps
    // running until this elapses, so a near-simultaneous sibling still gets
    // served (and can still flip `decision`) instead of going unaccepted.
    let mut settle_deadline: Option<tokio::time::Instant> = None;
    loop {
        let settle = async {
            match settle_deadline {
                Some(deadline) => tokio::time::sleep_until(deadline).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            Some(()) = is_decided.recv() => {
                settle_deadline.get_or_insert_with(|| tokio::time::Instant::now() + GATE_DECISION_SETTLE);
            }
            () = settle => {
                let outcome = decision
                    .lock()
                    .await
                    .expect("decision is Some before this channel is ever signalled");
                return Ok(outcome);
            }
            accepted = listener.accept() => {
                let (stream, _) = accepted?;
                let descriptor = descriptor.clone();
                let decided = decided.clone();
                let decision = decision.clone();
                tokio::spawn(async move {
                    let hello = tokio::time::timeout(
                        STEPD_HANDSHAKE_TIMEOUT,
                        accept_hello_stream(stream, &descriptor, &descriptor.capability),
                    )
                    .await;
                    let stream = match hello {
                        Ok(Ok((stream, _))) => stream,
                        Ok(Err(error)) => {
                            tracing::warn!(%error, "pre-launch handshake failed");
                            return;
                        }
                        Err(_) => {
                            tracing::warn!("pre-launch handshake timed out");
                            return;
                        }
                    };
                    match serve_until_start(stream, &descriptor, &decision).await {
                        Ok(true) => {
                            let _ = decided.send(()).await;
                        }
                        Ok(false) => {}
                        Err(error) => {
                            tracing::warn!(%error, "pre-launch control connection failed")
                        }
                    }
                });
            }
        }
    }
}

/// Resolves one request against the gate's shared decision, returning the
/// outcome to ack — which may not be what this connection asked for.
/// `Cancelled` always overwrites; `Released` only holds from nothing decided.
async fn claim_decision(
    decision: &Mutex<Option<GateOutcome>>,
    requested: GateOutcome,
) -> GateOutcome {
    let mut decided = decision.lock().await;
    match (*decided, requested) {
        (_, GateOutcome::Cancelled) => *decided = Some(GateOutcome::Cancelled),
        (None, GateOutcome::Released) => *decided = Some(GateOutcome::Released),
        _ => {}
    }
    decided.expect("one of the two arms above always sets this on first decision")
}

/// Answers requests on one connection until Start or a cancel decides the
/// gate. Returns `true` once this connection has observed a decision (so
/// `await_start` knows to stop waiting), `false` if the peer hung up first.
async fn serve_until_start(
    stream: UnixStream,
    descriptor: &StepdDescriptor,
    decision: &Mutex<Option<GateOutcome>>,
) -> io::Result<bool> {
    let mut reader = BufReader::new(stream);
    loop {
        let mut line = String::new();
        let read = tokio::time::timeout(
            CONTROL_REQUEST_IDLE_TIMEOUT,
            read_line_bounded(&mut reader, &mut line),
        )
        .await
        .map_err(|_| {
            io::Error::new(io::ErrorKind::TimedOut, "control connection idle timeout")
        })??;
        if read == 0 {
            return Ok(false);
        }
        let request: StepdRequest = serde_json::from_str(&line).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid runtime request: {error}"),
            )
        })?;
        // A cancel arriving before Start has nothing to signal or tear down yet,
        // so it decides the gate directly rather than waiting out the full timeout.
        let requested = match request {
            StepdRequest::Start => Some(GateOutcome::Released),
            // A signal has no live workload to reach yet, so it's rejected like any
            // other pre-launch request; only Shutdown decides the gate here.
            StepdRequest::Shutdown { .. } => Some(GateOutcome::Cancelled),
            _ => None,
        };
        let final_outcome = match requested {
            Some(requested) => Some(claim_decision(decision, requested).await),
            None => None,
        };
        let response = match (request, final_outcome) {
            // This connection's own request is the one that stuck.
            (StepdRequest::Start, Some(GateOutcome::Released)) => StepdResponse::Acknowledged,
            (StepdRequest::Shutdown { .. }, Some(GateOutcome::Cancelled)) => {
                StepdResponse::Acknowledged
            }
            // Start lost to a Shutdown decided on another connection: never claim
            // success, or the caller launches a workload it was just told was cancelled.
            (StepdRequest::Start, Some(GateOutcome::Cancelled)) => StepdResponse::Rejected {
                message: "cancelled before start".into(),
            },
            // Unreachable given `claim_decision`'s rules (Shutdown always sets
            // Cancelled), kept exhaustive rather than panicking.
            (StepdRequest::Shutdown { .. }, Some(GateOutcome::Released)) => {
                StepdResponse::Acknowledged
            }
            // The agent probes readiness with QueryState before releasing the
            // job, so refusing it here would deadlock the launch.
            (StepdRequest::QueryState, _) => StepdSnapshot::at_gate(descriptor).response(),
            _ => StepdResponse::Rejected {
                message: "job has not been started yet".into(),
            },
        };
        let encoded = serde_json::to_vec(&response).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("encode runtime response: {error}"),
            )
        })?;
        reader.get_mut().write_all(&encoded).await?;
        reader.get_mut().write_all(b"\n").await?;
        if final_outcome.is_some() {
            return Ok(true);
        }
    }
}

pub async fn run_supervisor(
    listener: UnixListener,
    descriptor: StepdDescriptor,
    session: Arc<Stepd>,
) -> io::Result<()> {
    supervise_until_exit(&listener, &descriptor, &session).await
}

/// Serves control until the workload has ended and the supervisor may exit.
async fn supervise_until_exit(
    listener: &UnixListener,
    descriptor: &StepdDescriptor,
    session: &Arc<Stepd>,
) -> io::Result<()> {
    let mut poll_interval = tokio::time::interval(std::time::Duration::from_millis(100));
    let mut exited_at: Option<tokio::time::Instant> = None;
    loop {
        tokio::select! {
            // A job can exit before the agent's first connect lands. Serve the
            // accept queue first so the agent still completes its handoff.
            biased;
            accepted = listener.accept() => spawn_connection(accepted, descriptor, session),
            _ = poll_interval.tick() => {
                session.poll_completion().await?;
                if !session.snapshot().await.active {
                    let exited_for = exited_at.get_or_insert_with(tokio::time::Instant::now).elapsed();
                    if session.may_exit(exited_for) {
                        return Ok(());
                    }
                }
            }
        }
    }
}

fn spawn_connection(
    accepted: io::Result<(UnixStream, tokio::net::unix::SocketAddr)>,
    descriptor: &StepdDescriptor,
    session: &Arc<Stepd>,
) {
    match accepted {
        Ok((stream, _)) => {
            tokio::spawn(serve_supervisor_connection(
                stream,
                descriptor.clone(),
                session.clone(),
            ));
        }
        Err(error) => tracing::warn!(%error, "stepd connection handshake failed"),
    }
}

/// Keeps answering control requests until `done` resolves.
async fn serve_until<T>(
    listener: &UnixListener,
    descriptor: &StepdDescriptor,
    session: &Arc<Stepd>,
    done: impl std::future::Future<Output = T>,
) -> T {
    tokio::pin!(done);
    loop {
        tokio::select! {
            biased;
            accepted = listener.accept() => spawn_connection(accepted, descriptor, session),
            output = &mut done => return output,
        }
    }
}

const SIBLING_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(100);

/// Where a lifetime owner looks for the job's other steps still running.
#[derive(Clone)]
enum SiblingProbe {
    /// Step leaves under the job's cgroup, other than the owner's own.
    Cgroup { own_leaf: PathBuf },
    /// Without a cgroup to read, other supervisors of the same attempt whose
    /// workload has not been reported finished.
    Sessions {
        store: StepdStore,
        job_id: u32,
        run_attempt: u32,
        own_step: spur_core::step::StepId,
    },
}

#[derive(Debug, PartialEq, Eq)]
enum SiblingWait {
    Drained,
    /// The bound passed with these still running.
    Expired(Vec<String>),
}

impl SiblingProbe {
    /// Reads the job's cgroup tree when one exists on this node. A job without
    /// one (cgroups off, or no delegation) is tracked by its sessions instead.
    fn for_owner(
        store: &StepdStore,
        cgroup_root: &Path,
        job_id: u32,
        run_attempt: u32,
        step_id: spur_core::step::StepId,
        cgroup: Option<&Path>,
    ) -> Self {
        let own_leaf = match cgroup {
            Some(path) if spur_core::step::step_dir_name(step_id) == file_name_of(path) => {
                path.to_path_buf()
            }
            Some(path) => path.join(spur_core::step::step_dir_name(step_id)),
            None => {
                crate::executor::step_cgroup_path_for(cgroup_root, job_id, run_attempt, step_id)
            }
        };
        if own_leaf.parent().is_some_and(Path::is_dir) {
            return Self::Cgroup { own_leaf };
        }
        Self::Sessions {
            store: store.clone(),
            job_id,
            run_attempt,
            own_step: step_id,
        }
    }

    fn running(&self) -> Vec<String> {
        let found = match self {
            Self::Cgroup { own_leaf } => crate::cgroup_cleanup::populated_sibling_steps(own_leaf)
                .map(|leaves| {
                    leaves
                        .iter()
                        .map(|leaf| leaf.display().to_string())
                        .collect()
                }),
            Self::Sessions {
                store,
                job_id,
                run_attempt,
                own_step,
            } => store
                .running_sibling_sessions(*job_id, *run_attempt, *own_step)
                .map(|sessions| {
                    sessions
                        .iter()
                        .map(|session| format!("step {}", session.step_id))
                        .collect()
                }),
        };
        // An unreadable job is not a drained one: keep waiting, bounded by the stop.
        found.unwrap_or_else(|error| {
            tracing::warn!(%error, "cannot tell whether sibling steps are still running");
            vec!["(sibling steps unreadable)".to_string()]
        })
    }
}

fn file_name_of(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Waits until no sibling step is running. `stop_bound` is how long a stop in
/// progress allows; `None` means no stop is in progress, and nothing is waited for.
async fn wait_for_siblings(
    probe: &SiblingProbe,
    stop_bound: Option<std::time::Duration>,
) -> SiblingWait {
    let Some(bound) = stop_bound else {
        return SiblingWait::Drained;
    };
    let deadline = tokio::time::Instant::now() + bound;
    loop {
        let running = probe.running();
        if running.is_empty() {
            return SiblingWait::Drained;
        }
        if tokio::time::Instant::now() >= deadline {
            return SiblingWait::Expired(running);
        }
        let next = tokio::time::Instant::now() + SIBLING_POLL_INTERVAL;
        tokio::time::sleep_until(next.min(deadline)).await;
    }
}

/// Holds a stopping job's lifetime owner back from its job-level teardown while
/// the job's other steps still run, so each keeps its own kill wait. The lease is
/// granted first: without one the agent would reclaim a waiting supervisor at the
/// kill wait and drain the node.
async fn hold_for_siblings(
    listener: &UnixListener,
    descriptor: &StepdDescriptor,
    session: &Arc<Stepd>,
    session_dir: &Path,
    probe: &SiblingProbe,
) -> SiblingWait {
    if !spur_core::step::owns_job_lifetime(descriptor.step_id) {
        return SiblingWait::Drained;
    }
    let stop_bound = session.stop_bound(descriptor.cleanup_timeout_secs);
    if stop_bound.is_some() {
        grant_teardown_lease(
            session_dir,
            TeardownPhase::Cleanup,
            teardown_lease::cleanup_window(stop_bound),
            None,
        );
    }
    let outcome = serve_until(
        listener,
        descriptor,
        session,
        wait_for_siblings(probe, stop_bound),
    )
    .await;
    if let SiblingWait::Expired(running) = &outcome {
        tracing::warn!(
            job_id = descriptor.job_id,
            ?running,
            "sibling steps outlived the kill wait; tearing the job down over them"
        );
    }
    outcome
}

async fn serve_supervisor_connection(
    stream: UnixStream,
    descriptor: StepdDescriptor,
    session: Arc<Stepd>,
) {
    let capability = descriptor.capability.clone();
    match tokio::time::timeout(
        STEPD_HANDSHAKE_TIMEOUT,
        accept_hello_stream(stream, &descriptor, &capability),
    )
    .await
    {
        Ok(Ok((stream, _))) => {
            if let Err(error) = serve_control(stream, &session).await {
                tracing::warn!(%error, "stepd control connection failed");
            }
        }
        Ok(Err(error)) => {
            tracing::warn!(%error, "stepd connection handshake failed");
        }
        Err(_) => {
            tracing::warn!("stepd connection handshake timed out");
        }
    }
}

/// A step's rootfs is kept out of the job's namespace so it can never resolve to
/// (and later delete) a batch job's live rootfs.
fn rootfs_base(job_id: u32, step_id: spur_core::step::StepId) -> String {
    if spur_core::step::owns_job_lifetime(step_id) {
        crate::container::job_rootfs_base(job_id)
    } else {
        crate::container::step_rootfs_base(job_id, step_id)
    }
}

/// The supervisor's own PMIx server. Its lifetime is the supervisor's, so the
/// rank-to-server socket cannot outlive the process the ranks talk to.
struct SupervisedPmix {
    host: Arc<crate::mpi_plugin::MpiPluginHost>,
    job_id: u32,
    step_id: spur_core::step::StepId,
}

impl SupervisedPmix {
    fn stop(&self) {
        if let Err(error) = self.host.stop_pmix_job(self.job_id) {
            tracing::warn!(
                job_id = self.job_id,
                step_id = self.step_id,
                %error,
                "failed to stop the supervised PMIx server"
            );
        }
    }
}

/// Start this step's PMIx server and fold the ranks' bootstrap environment into
/// the launch. Only the server's host can hand out each rank's environment.
fn start_supervised_pmix(spec: &mut StepdLaunchSpec) -> anyhow::Result<Option<SupervisedPmix>> {
    let Some(pmix) = spec.pmix.take() else {
        // The agent leaves a fan-out launch's script unwrapped for the wrapper
        // below; running it as-is would quietly start one rank instead of all.
        if spec.pmix_multi_task {
            anyhow::bail!("a multi-rank PMIx launch arrived without its PMIx plan");
        }
        return Ok(None);
    };
    if pmix.plan.step_id != spec.step_id {
        anyhow::bail!(
            "PMIx plan is keyed to step {} but this supervisor owns step {}",
            pmix.plan.step_id,
            spec.step_id
        );
    }
    let ranks = pmix.plan.local_procs.len() as u32;
    // Checked before the server starts so a missing input cannot leave one running.
    if ranks > 1 && pmix.user_script_path.is_empty() {
        anyhow::bail!("a multi-rank PMIx launch needs the user script path from the agent");
    }
    // A step's script runs a wrapper file by path. Without that path this would
    // fall through to replacing the script, running one rank instead of all.
    if ranks > 1 && spur_core::step::is_user_step(spec.step_id) && pmix.wrapper_path.is_empty() {
        anyhow::bail!("a multi-rank PMIx step needs the wrapper path from the agent");
    }
    let host = Arc::new(crate::mpi_plugin::MpiPluginHost::new(pmix.config.clone()));
    host.start_pmix_server(&pmix.plan)
        .map_err(|error| anyhow::anyhow!("failed to start the PMIx server: {error}"))?;
    let server = SupervisedPmix {
        host,
        job_id: spec.job_id,
        step_id: spec.step_id,
    };
    let applied = if ranks > 1 {
        apply_multi_rank_pmix(spec, &server, &pmix, ranks)
    } else {
        crate::mpi_plugin::apply_pmix_setup_fork_env(
            &server.host,
            &pmix.plan,
            pmix.plan.task_offset,
            &mut spec.environment,
        )
        .map_err(|error| anyhow::anyhow!("failed to build the PMIx rank environment: {error}"))
    };
    if let Err(error) = applied {
        server.stop();
        return Err(error);
    }
    Ok(Some(server))
}

fn apply_multi_rank_pmix(
    spec: &mut StepdLaunchSpec,
    server: &SupervisedPmix,
    pmix: &StepdPmix,
    ranks: u32,
) -> anyhow::Result<()> {
    let per_rank_env = crate::mpi_plugin::pmix_setup_fork_env_for_node_tasks(
        &server.host,
        &pmix.plan,
        pmix.plan.task_offset,
        ranks,
    )
    .map_err(|error| anyhow::anyhow!("failed to build the PMIx rank environment: {error}"))?;
    let wrapper = spur_core::task_launch::build_multi_task_pmix_wrapper(
        &pmix.user_script_path,
        ranks,
        &per_rank_env,
        Some(&spec.environment),
    )
    .map_err(|error| anyhow::anyhow!("failed to build the PMIx rank wrapper: {error}"))?;
    if pmix.wrapper_path.is_empty() {
        spec.script = wrapper;
        return Ok(());
    }
    let spool_roots = crate::executor::default_job_spool_candidates();
    write_pmix_wrapper(&spool_roots, spec, &pmix.wrapper_path, &wrapper).map_err(|error| {
        anyhow::anyhow!(
            "failed to write the PMIx rank wrapper at {}: {error}",
            pmix.wrapper_path
        )
    })
}

/// The path arrives in launch.json, so it is honoured only inside the job's own
/// spool folder, where a planted name cannot redirect the write.
fn write_pmix_wrapper(
    spool_roots: &[PathBuf],
    spec: &StepdLaunchSpec,
    wrapper_path: &str,
    wrapper: &str,
) -> anyhow::Result<()> {
    let dir =
        crate::executor::create_job_spool_dir_under(spool_roots, spec.job_id, spec.uid, spec.gid)
            .map_err(|error| anyhow::anyhow!("{error}"))?;
    let path = Path::new(wrapper_path);
    let name = path
        .file_name()
        .and_then(std::ffi::OsStr::to_str)
        .filter(|_| path.parent() == Some(dir.path()))
        .ok_or_else(|| anyhow::anyhow!("not in the job spool {}", dir.path().display()))?;
    crate::executor::write_spool_scratch(
        &dir,
        name,
        wrapper,
        crate::executor::job_scratch_owner(spec.uid, spec.gid),
        "write",
    )
    .map_err(|error| anyhow::anyhow!("{error}"))?;
    Ok(())
}

/// Whether a failed probe proves nobody is listening. Any other failure may be
/// a live supervisor this process merely cannot reach.
fn probe_proves_unserved(error: io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound
    )
}

/// Whether anything answers on the session's control socket. Fail-closed: only
/// a refused or absent socket proves no supervisor is bound to it.
pub(crate) fn session_socket_is_served(session_dir: &Path) -> bool {
    match std::os::unix::net::UnixStream::connect(session_dir.join(RUNTIME_SOCKET_NAME)) {
        Ok(_) => true,
        Err(error) => !probe_proves_unserved(error),
    }
}

/// Binds the control socket, unlinking a stale path only once the probe proves
/// nobody is serving it: taking a live peer's path would steal its identity.
pub(crate) fn bind_runtime_socket(socket_path: &Path) -> io::Result<UnixListener> {
    match UnixListener::bind(socket_path) {
        Ok(listener) => return Ok(listener),
        Err(error) if error.kind() == io::ErrorKind::AddrInUse => {}
        Err(error) => return Err(error),
    }
    let unserved = std::os::unix::net::UnixStream::connect(socket_path)
        .err()
        .is_some_and(probe_proves_unserved);
    if !unserved {
        return Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            format!("{} may still be served", socket_path.display()),
        ));
    }
    rebind_unserved_socket(socket_path)
}

/// Replaces a socket the probe proved unserved. One already unlinked by someone
/// else is no failure — the bind is what that leaves us free to retry.
fn rebind_unserved_socket(socket_path: &Path) -> io::Result<UnixListener> {
    match fs::remove_file(socket_path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    UnixListener::bind(socket_path)
}

const STEPD_USAGE: &str = "usage: spurstepd <state-dir> <job-id> <attempt> <launch-spec>\n\n\
     Per-step supervisor. spurd spawns this; it is not meant to be run by hand.";

/// `spurstepd` arguments after the executable, in the order `run_process` parses them.
pub(crate) fn process_args(
    state_dir: &Path,
    job_id: u32,
    run_attempt: u32,
    launch_spec: PathBuf,
) -> Vec<PathBuf> {
    vec![
        state_dir.to_path_buf(),
        PathBuf::from(job_id.to_string()),
        PathBuf::from(run_attempt.to_string()),
        launch_spec,
    ]
}

/// Job id of a running supervisor from its full argv, executable first.
pub(crate) fn job_id_from_argv(argv: &[&[u8]]) -> Option<u32> {
    std::str::from_utf8(argv.get(2)?)
        .ok()?
        .parse()
        .ok()
        .filter(|id| *id > 0)
}

pub async fn run_process(args: &[String]) -> anyhow::Result<i32> {
    supervise_process(args, Path::new(crate::executor::CGROUP_ROOT)).await
}

/// The node epilog's context, with the same NIC addresses the node prolog got.
fn node_epilog_context(
    job_id: u32,
    launch_spec: &StepdLaunchSpec,
) -> spur_core::hooks::HookContext {
    spur_core::hooks::HookContext {
        job_id,
        work_dir: launch_spec.work_dir.clone(),
        uid: launch_spec.uid,
        gid: launch_spec.gid,
        partition: launch_spec.partition.clone(),
        nodelist: launch_spec.nodelist.clone(),
        script_context: "epilog_slurmd".into(),
        gpu_devices: launch_spec.resources.devices.gpus().to_vec(),
        cpus: launch_spec.cpus,
        memory_mb: launch_spec.memory_mb,
        device_env: launch_spec
            .host_device_plan
            .as_ref()
            .map(|plan| spur_core::hooks::device_identity_env(&plan.env))
            .unwrap_or_default(),
    }
}

/// `cgroup_root` is where the job's cgroup tree is looked up when this supervisor
/// holds none of its own.
async fn supervise_process(args: &[String], cgroup_root: &Path) -> anyhow::Result<i32> {
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        println!("{STEPD_USAGE}");
        return Ok(0);
    }
    if args.len() != 4 {
        anyhow::bail!("{STEPD_USAGE}");
    }
    let state_dir = PathBuf::from(&args[0]);
    let job_id: u32 = args[1]
        .parse()
        .map_err(|error| anyhow::anyhow!("invalid job id: {error}"))?;
    let run_attempt: u32 = args[2]
        .parse()
        .map_err(|error| anyhow::anyhow!("invalid run attempt: {error}"))?;
    let mut launch_spec: StepdLaunchSpec = serde_json::from_slice(&std::fs::read(&args[3])?)?;
    if launch_spec.job_id != job_id {
        anyhow::bail!("runtime launch spec job id does not match process arguments");
    }
    let step_id = launch_spec.step_id;
    let store = StepdStore::new(state_dir);
    let agent_socket = store.agent_socket();
    let session_dir = store.prepare_session_dir(job_id, run_attempt, step_id)?;
    let obligations = store.obligations(job_id, run_attempt, step_id);
    // Bound before the descriptor is published: a losing duplicate must fail
    // here, while the running supervisor's identity is still on disk.
    let socket_path = session_dir.join(RUNTIME_SOCKET_NAME);
    let listener = bind_runtime_socket(&socket_path)?;
    let pid = std::process::id();
    let mut descriptor = StepdDescriptor::new(
        job_id,
        run_attempt,
        step_id,
        pid,
        process_start_ticks(pid)?,
        socket_path.clone(),
        PathBuf::new(),
    );
    if !launch_spec.capability.is_empty() {
        descriptor.capability = launch_spec.capability.clone();
    }
    descriptor.cleanup_timeout_secs = launch_spec.cgroup.cleanup_timeout_secs;
    descriptor.owner = launch_spec.user.clone();
    descriptor.uid = launch_spec.uid;
    descriptor.gid = launch_spec.gid;
    descriptor.work_dir = launch_spec.work_dir.clone();
    descriptor.has_pid_namespace = launch_spec.has_pid_namespace;
    descriptor.has_user_namespace = launch_spec.has_user_namespace;
    descriptor.has_mount_namespace = launch_spec.has_mount_namespace;
    descriptor.resources = launch_spec.resources.clone();
    descriptor.record_job_container(&launch_spec);
    descriptor.cred_id = launch_spec.cred_id.clone();
    descriptor.cred_kid = launch_spec.cred_kid.clone();
    descriptor.cred_digest = launch_spec.cred_digest.clone();
    descriptor.pty_step_id = launch_spec.pty_step_id;
    store.publish(&descriptor)?;
    // Custody of an interactive session's pty master outlives the agent that
    // created it, so the terminal survives a restart and can be picked back up.
    let custody_path = session_dir.join(PTY_CUSTODY_SOCKET_NAME);
    let pty_handoff = PtyHandoff::new(PTY_HANDOFF_GRACE);
    let _ = std::fs::remove_file(&custody_path);
    if let Ok(custody) = UnixListener::bind(&custody_path) {
        let _ = std::fs::set_permissions(
            &custody_path,
            <std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o600),
        );
        tokio::spawn(serve_pty_custody(custody, pty_handoff.clone()));
    }
    let container_rootfs_mode = launch_spec.container_rootfs_mode.clone();
    let stderr_path = launch_spec.stderr_path.clone();
    // Captured before `launch_spec` is consumed below: a failure reported after
    // the launch still writes the user's error stream as the user.
    let (fail_uid, fail_gid) = (launch_spec.uid, launch_spec.gid);
    let hooks = launch_spec.hooks.clone();
    let spank = load_runtime_spank(&launch_spec.plugstack_path);
    let hook_context = node_epilog_context(job_id, &launch_spec);
    // TaskEpilog runs as the job user inside the step cgroup on teardown; captured
    // now because `launch_spec` is consumed by the launch below.
    let task_epilog_script = hooks.task_epilog.clone();
    let task_epilog_context = spur_core::hooks::HookContext {
        job_id,
        work_dir: launch_spec.work_dir.clone(),
        uid: launch_spec.uid,
        gid: launch_spec.gid,
        partition: launch_spec.partition.clone(),
        nodelist: launch_spec.nodelist.clone(),
        script_context: "epilog_task".into(),
        gpu_devices: launch_spec.resources.devices.gpus().to_vec(),
        cpus: launch_spec.cpus,
        memory_mb: launch_spec.memory_mb,
        device_env: Default::default(),
    };
    // Hold the workload until spurd has finished its own launch bookkeeping, so
    // an srun on the script's first line cannot outrun the job's start. Only the
    // launch path releases the gate; an allocation has no workload to hold.
    if !launch_spec.allocation_only {
        let gate = tokio::time::timeout(
            start_gate_timeout(launch_spec.start_gate_timeout_secs),
            await_start(&listener, &descriptor),
        )
        .await
        .map_err(|_| anyhow::anyhow!("timed out waiting for spurd to start the job"))
        .and_then(|result| result.map_err(anyhow::Error::from));
        // A cancel arriving before Start (a Shutdown) decides the gate directly,
        // instead of sitting out the full gate timeout.
        let error = match gate {
            Ok(GateOutcome::Released) => None,
            Ok(GateOutcome::Cancelled) => Some(anyhow::anyhow!("cancelled before start")),
            Err(error) => Some(error),
        };
        if let Some(error) = error {
            // Nothing launched, so only the session's own artifacts need clearing
            // — but they must be, or the session is never prunable.
            let _ = std::fs::remove_file(&socket_path);
            record_launch_failure(&session_dir, &stderr_path, fail_uid, fail_gid, &error);
            clear_spool_of_failed_launch(job_id, step_id);
            return Err(error);
        }
    }
    // A failed launch reports no exit, so the agent synthesises a SIGKILL
    // unless the reason was recorded before this cleanup.
    let cleanup_failed_launch = || {
        if let Some(rootfs_mode) = container_rootfs_mode.as_ref() {
            crate::container::cleanup_rootfs(&rootfs_base(job_id, step_id), rootfs_mode);
        }
        clear_spool_of_failed_launch(job_id, step_id);
    };
    // Before the workload execs: the ranks look the server up through the
    // environment this folds into the launch.
    let pmix = match start_supervised_pmix(&mut launch_spec) {
        Ok(pmix) => pmix,
        Err(error) => {
            record_launch_failure(&session_dir, &stderr_path, fail_uid, fail_gid, &error);
            cleanup_failed_launch();
            return Err(error);
        }
    };
    let (job, tracked, launched_cgroup, launched_output, task_environment, pty_master) =
        if launch_spec.allocation_only {
            (
                RunningJob::AllocationOnly,
                crate::executor::TrackedProcess::Workload,
                None,
                None,
                HashMap::new(),
                None,
            )
        } else {
            let config = launch_spec.into_launch_config();
            let tracked = crate::executor::TrackedProcess::of_launch(
                &config,
                nix::unistd::geteuid().is_root(),
            );
            match crate::executor::launch_job(&config, spank.as_ref()).await {
                Ok(result) => (
                    result.job,
                    tracked,
                    result.cgroup_path,
                    Some((result.stdout_path, result.stderr_path)),
                    result.task_environment,
                    result.pty_master,
                ),
                Err(error) => {
                    if let Some(pmix) = pmix.as_ref() {
                        pmix.stop();
                    }
                    record_executor_failure(&session_dir, &stderr_path, fail_uid, fail_gid, &error);
                    cleanup_failed_launch();
                    return Err(anyhow::anyhow!(error.to_string()));
                }
            }
        };
    let workload_pid = job.pid().unwrap_or(0);
    if workload_pid > 0 {
        descriptor.workload_pid = workload_pid;
        descriptor.workload_start_ticks = process_start_ticks(workload_pid).unwrap_or(0);
    }
    // Self-deposit: the agent's interactive-session handler reclaims this by
    // pid over the same custody protocol an agent restart already uses, so a
    // fresh attach and a post-restart reattach both just reclaim a master.
    let mut deposited = false;
    if let Some(master) = pty_master.as_ref() {
        match deposit_pty_master(&session_dir, workload_pid, std::os::fd::AsFd::as_fd(master)).await
        {
            Ok(()) => deposited = true,
            Err(error) => {
                tracing::warn!(job_id, %error, "failed to deposit this step's own pty master");
            }
        }
    }
    if let Some(cgroup_path) = launched_cgroup.as_deref() {
        descriptor.cgroup_path = cgroup_path.to_path_buf();
    }
    let recorded_output = launched_output.is_some();
    if let Some((stdout_path, stderr_path)) = launched_output {
        descriptor.stdout_path = stdout_path;
        descriptor.stderr_path = stderr_path;
    }
    if workload_pid > 0 || launched_cgroup.is_some() || recorded_output {
        if let Err(error) = store.publish(&descriptor) {
            tracing::warn!(job_id, %error, "failed to republish the runtime descriptor");
        }
    }
    let session = Arc::new(Stepd::new(job, job_id, run_attempt, step_id).tracking(tracked));
    session.resolve_task_in_background();
    session.adopt_cgroup(launched_cgroup).await;
    if awaits_pty_handoff(step_id, deposited) {
        session.await_pty_handoff(pty_handoff);
    }
    let capability = descriptor.capability.clone();
    let pty_step_id = descriptor.pty_step_id;
    // An allocation's supervisor never launches, so it holds no cgroup of its
    // own — but the agent made one and recorded it, and it still has to go.
    let recorded_cgroup =
        (!descriptor.cgroup_path.as_os_str().is_empty()).then(|| descriptor.cgroup_path.clone());
    let cleanup_timeout_secs = descriptor.cleanup_timeout_secs;
    let result = supervise_until_exit(&listener, &descriptor, &session).await;
    let cgroup = session.cgroup().await.or(recorded_cgroup);
    let cleanup_store = store.cleanup_store();
    let cleanup_lease_dir = session_dir.clone();
    let teardown_session = Arc::clone(&session);
    let teardown = |cgroup: Option<PathBuf>, reap_budget_secs: u32| async move {
        // TaskEpilog runs as the job user inside the step cgroup before it is
        // reaped; the extern/allocation step runs no task hooks.
        if step_id != spur_core::step::STEP_EXTERN {
            if let Some(ref task_epilog) = task_epilog_script {
                if let Err(error) = crate::task_hook::run_task_epilog(
                    task_epilog,
                    &task_epilog_context,
                    &task_environment,
                    cgroup.as_deref(),
                )
                .await
                {
                    tracing::warn!(job_id, %error, "TaskEpilog failed");
                }
            }
        }
        if let Some(pmix) = pmix.as_ref() {
            pmix.stop();
        }
        if cgroup.is_none() {
            teardown_session.kill_leftovers();
        }
        let mut reap = None;
        if let Some(cgroup) = cgroup.as_ref() {
            let owned = crate::cgroup_cleanup::owned_cgroup(cgroup, step_id);
            let pending = crate::cgroup_cleanup::PendingCleanup::new(
                job_id,
                run_attempt,
                step_id,
                owned.to_path_buf(),
                reap_budget_secs,
            )?;
            // An already-empty cgroup is finished inside `prepare`.
            if !cleanup_store.prepare(&pending)? {
                let remaining = cleanup_store.remaining(&pending)?;
                reap = Some((owned, pending, remaining));
            }
        }
        let still_to_reap = reap.as_ref().map(|(_, _, remaining)| *remaining);
        grant_teardown_lease(
            &cleanup_lease_dir,
            TeardownPhase::Cleanup,
            teardown_lease::cleanup_window(still_to_reap),
            None,
        );
        if let Some((owned, pending, remaining)) = reap {
            match crate::cgroup_cleanup::wait_until_reaped(owned, remaining).await {
                Ok(true) => cleanup_store.finish(&pending)?,
                Ok(false) => tracing::warn!(job_id, "cgroup cleanup outlived its grace period"),
                Err(error) => {
                    tracing::warn!(job_id, %error, "cgroup cleanup could not be confirmed")
                }
            }
        }
        if let Some(rootfs_mode) = container_rootfs_mode.as_ref() {
            crate::container::cleanup_rootfs(&rootfs_base(job_id, step_id), rootfs_mode);
        }
        // A non-owning step's spool outlives teardown, since the agent still
        // has to read its output back after this runs.
        if spur_core::step::owns_job_lifetime(step_id) {
            crate::executor::cleanup_job_spool(job_id);
        }
        Ok::<(), io::Error>(())
    };
    if let Err(error) = result {
        let _ = std::fs::remove_file(&socket_path);
        teardown(cgroup, cleanup_timeout_secs).await?;
        report_error_after_launch(job_id, &stderr_path, fail_uid, fail_gid, &error);
        return Err(error.into());
    }
    let snapshot = session.snapshot().await;
    let exit_code = snapshot
        .exit_code
        .unwrap_or_else(|| 128 + snapshot.signal.unwrap_or(0));
    let mut signal = snapshot.signal.unwrap_or(0);
    // Read memory.events before teardown removes the cgroup, so an OOM kill is
    // reported as one here too and not as a bare SIGKILL.
    if let Some(cgroup) = cgroup.as_ref() {
        if crate::executor::cgroup_oom_killed(cgroup) {
            tracing::warn!(job_id, "job OOM-killed (cgroup oom_kill > 0)");
            signal |= spur_core::job::OOM_SIGNAL_FLAG;
        }
    }
    // Record the exit before teardown: a supervisor lost from here on drains
    // its node unless the epilog outcome was recorded too.
    obligations.append(&StepdObligation::ExitObserved {
        exit_code,
        signal,
        synthesized: false,
    })?;
    let probe = SiblingProbe::for_owner(
        &store,
        cgroup_root,
        job_id,
        run_attempt,
        step_id,
        cgroup.as_deref(),
    );
    let held_since = tokio::time::Instant::now();
    hold_for_siblings(&listener, &descriptor, &session, &session_dir, &probe).await;
    let reap_budget_secs = session.reap_budget_secs(cleanup_timeout_secs, held_since.elapsed());
    let _ = std::fs::remove_file(&socket_path);
    teardown(cgroup, reap_budget_secs).await?;
    // Per-job-per-node hooks: only the step owning the job's lifetime runs them.
    let owns_job_lifetime = spur_core::step::owns_job_lifetime(step_id);
    let epilog = hooks.epilog.as_deref().filter(|_| owns_job_lifetime);
    let epilog_timeout = hooks.epilog_timeout();
    let epilog_window = teardown_lease::epilog_window(epilog.is_some(), epilog_timeout);
    if epilog.is_some() || (owns_job_lifetime && spank.is_some()) {
        grant_teardown_lease(&session_dir, TeardownPhase::Epilog, epilog_window, None);
    }
    let epilog_failed = match epilog {
        Some(epilog) => {
            match spur_core::hooks::run_hook_bounded(
                epilog,
                &hook_context,
                epilog_timeout,
                |pid, group_token| {
                    // Restart the deadline at spawn. The timeout clock starts now,
                    // and the lease granted above has already spent the time it
                    // took to exec.
                    let hook = teardown_lease::HookProcess {
                        pid,
                        group_token: group_token.to_owned(),
                    };
                    grant_teardown_lease(
                        &session_dir,
                        TeardownPhase::Epilog,
                        epilog_window,
                        Some(hook),
                    )
                },
            )
            .await
            {
                Err(error) => {
                    tracing::error!(job_id, %error, "runtime epilog hook failed");
                    true
                }
                Ok(_) => false,
            }
        }
        None => false,
    };
    if let Some(spank) = spank.as_ref().filter(|_| owns_job_lifetime) {
        let context = spur_spank::SpankContext {
            job_id,
            uid: hook_context.uid,
            gid: hook_context.gid,
            ..Default::default()
        };
        let mut handle = spur_spank::SpankHandle::new(context, HashMap::new());
        for hook in [
            spur_spank::SpankHook::TaskExit,
            spur_spank::SpankHook::JobEpilog,
        ] {
            if let Err(error) = spank.invoke_hook(hook, &mut handle) {
                tracing::warn!(job_id, %error, hook = hook.symbol_name(), "runtime SPANK exit hook failed");
            }
        }
    }
    obligations.append(&StepdObligation::EpilogCompleted {
        failed: epilog_failed,
        supervisor_lost: false,
    })?;
    if let Err(error) = teardown_lease::clear(&session_dir) {
        tracing::warn!(job_id, %error, "cannot clear the finished teardown lease");
    }
    let notification = AgentNotification::StepdCompleted {
        job_id,
        run_attempt,
        step_id,
        exit_code,
        signal,
        epilog_failed,
        capability,
    };
    if notify_agent_completion(&agent_socket, &notification).await
        == Some(AgentNotificationResponse::Acknowledged)
    {
        store.acknowledge_completion(&PendingStepdCompletion {
            job_id,
            run_attempt,
            step_id,
            exit_code,
            signal,
            epilog_failed,
            pty_step_id,
        })?;
    }
    Ok(exit_code)
}

/// Best-effort: a supervisor that cannot write its lease still tears down, and
/// the agent's fixed reclaim window applies as it did before leases.
fn grant_teardown_lease(
    session_dir: &Path,
    phase: TeardownPhase,
    window: std::time::Duration,
    hook: Option<teardown_lease::HookProcess>,
) {
    let mut lease = match TeardownLease::new(phase, window) {
        Ok(lease) => lease,
        Err(error) => {
            tracing::warn!(session = %session_dir.display(), %error, "cannot grant a teardown lease");
            return;
        }
    };
    if let Some(hook) = hook {
        lease = lease.with_hook(hook);
    }
    if let Err(error) = teardown_lease::grant(session_dir, &lease) {
        tracing::warn!(session = %session_dir.display(), %error, "cannot grant a teardown lease");
    }
}

fn load_runtime_spank(plugstack_path: &str) -> Option<spur_spank::SpankHost> {
    if plugstack_path.is_empty() || !Path::new(plugstack_path).exists() {
        return None;
    }
    let entries = match spur_spank::parse_plugstack(Path::new(plugstack_path)) {
        Ok(entries) => entries,
        Err(error) => {
            tracing::warn!(path = plugstack_path, %error, "failed to parse runtime plugstack");
            return None;
        }
    };
    let mut host = spur_spank::SpankHost::new();
    for entry in entries {
        if let Err(error) = host.load_plugin(&entry.path, &entry.args) {
            tracing::warn!(plugin = %entry.path.display(), %error, required = entry.required, "runtime SPANK plugin failed to load");
        }
    }
    (host.plugin_count() > 0).then_some(host)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StepdLiveness {
    Live,
    Stale,
}

#[derive(Debug)]
pub struct DiscoveredStepds {
    pub live: Vec<StepdDescriptor>,
    pub stale: Vec<StepdDescriptor>,
    pub rejected: Vec<(PathBuf, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingStepdCompletion {
    pub job_id: u32,
    pub run_attempt: u32,
    pub step_id: spur_core::step::StepId,
    pub exit_code: i32,
    pub signal: i32,
    pub epilog_failed: bool,
    pub pty_step_id: Option<spur_core::step::StepId>,
}

#[derive(Clone)]
pub struct StepdStore {
    root: PathBuf,
}

impl StepdStore {
    pub fn new(state_dir: impl Into<PathBuf>) -> Self {
        Self {
            root: state_dir.into().join("runtime"),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub(crate) fn cleanup_store(&self) -> crate::cgroup_cleanup::CleanupStore {
        crate::cgroup_cleanup::CleanupStore::new(self.root())
    }

    fn cleanup_record(
        &self,
        descriptor: &StepdDescriptor,
    ) -> io::Result<crate::cgroup_cleanup::PendingCleanup> {
        crate::cgroup_cleanup::PendingCleanup::new(
            descriptor.job_id,
            descriptor.run_attempt,
            descriptor.step_id,
            descriptor.cleanup_cgroup_path(),
            descriptor.cleanup_timeout_secs,
        )
    }

    pub fn prepare_cleanup(&self, descriptor: &StepdDescriptor) -> io::Result<bool> {
        self.cleanup_store()
            .prepare(&self.cleanup_record(descriptor)?)
    }

    pub(crate) fn cleanup_expired(&self, descriptor: &StepdDescriptor) -> io::Result<bool> {
        self.cleanup_store()
            .expired(&self.cleanup_record(descriptor)?)
    }

    pub(crate) fn cleanup_quarantined(&self, descriptor: &StepdDescriptor) -> io::Result<bool> {
        self.cleanup_store()
            .quarantine_acknowledged(&self.cleanup_record(descriptor)?)
    }

    pub(crate) fn acknowledge_cleanup_quarantine(
        &self,
        descriptor: &StepdDescriptor,
    ) -> io::Result<()> {
        self.cleanup_store()
            .acknowledge_quarantine(&self.cleanup_record(descriptor)?)
    }

    pub fn prepare_orphan_cleanup(
        &self,
        job_id: u32,
        run_attempt: u32,
        step_id: u32,
        timeout_secs: u32,
    ) -> io::Result<bool> {
        let record = crate::cgroup_cleanup::PendingCleanup::new(
            job_id,
            run_attempt,
            step_id,
            crate::executor::reapable_cgroup_path(job_id, run_attempt, step_id),
            timeout_secs,
        )?;
        self.cleanup_store().prepare(&record)
    }

    pub fn retry_cleanup(&self) -> io::Result<()> {
        self.cleanup_store().retry()
    }

    pub fn ensure_cleanup_ready(&self) -> io::Result<()> {
        if self.cleanup_store().is_pending()? {
            return Err(io::Error::other("node has unfinished job cgroup cleanup"));
        }
        Ok(())
    }

    pub fn ensure_job_cleanup_ready(&self, job_id: u32, run_attempt: u32) -> io::Result<()> {
        if self.cleanup_store().is_pending_for(job_id, run_attempt)? {
            return Err(io::Error::other("job has unfinished cgroup cleanup"));
        }
        Ok(())
    }

    /// Both the agent's bind and the supervisor's connect must derive the
    /// notification socket here, or every push silently degrades to replay.
    pub fn agent_socket(&self) -> PathBuf {
        self.root.join(AGENT_NOTIFY_SOCKET_NAME)
    }

    pub fn session_dir(
        &self,
        job_id: u32,
        run_attempt: u32,
        step_id: spur_core::step::StepId,
    ) -> PathBuf {
        self.root.join(format!("{job_id}.{run_attempt}.{step_id}"))
    }

    /// The reason a supervisor recorded before dying, if it wrote one.
    pub fn recorded_failure(
        &self,
        job_id: u32,
        run_attempt: u32,
        step_id: spur_core::step::StepId,
    ) -> Option<String> {
        let path = self
            .session_dir(job_id, run_attempt, step_id)
            .join(FAILURE_FILE);
        let recorded = fs::read_to_string(path).ok()?;
        let trimmed = recorded.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    }

    /// The recorded reason, only while no workload pid was published, which also
    /// discounts a file an older supervisor wrote for an error after publishing it.
    pub(crate) fn launch_failure(
        &self,
        job_id: u32,
        run_attempt: u32,
        step_id: spur_core::step::StepId,
    ) -> Option<String> {
        let session_dir = self.session_dir(job_id, run_attempt, step_id);
        if self
            .load_descriptor(&session_dir)
            .is_ok_and(|descriptor| descriptor.workload_pid > 0)
        {
            return None;
        }
        self.recorded_failure(job_id, run_attempt, step_id)
    }

    /// Invent the exit a supervisor that died while the agent was down never
    /// recorded, so the ordinary completion replay can report its loss.
    pub fn record_lost_supervisor_exit(&self, descriptor: &StepdDescriptor) -> io::Result<bool> {
        // Re-checked here, not trusted from the caller's classification: a
        // supervisor that survived must never be reported as lost.
        if !matches!(stepd_liveness(descriptor), Ok(StepdLiveness::Stale)) {
            return Ok(false);
        }
        // Only the step owning the job's lifetime speaks for the allocation.
        if !spur_core::step::owns_job_lifetime(descriptor.step_id) {
            return Ok(false);
        }
        if self
            .observed_exit(
                descriptor.job_id,
                descriptor.run_attempt,
                descriptor.step_id,
            )?
            .is_some()
        {
            return Ok(false);
        }
        // A failure file means the workload never started. A synthesized kill
        // would be read later as the real outcome, and the reason dropped.
        let launch_failed = self
            .launch_failure(
                descriptor.job_id,
                descriptor.run_attempt,
                descriptor.step_id,
            )
            .is_some();
        let (exit_code, signal) = if launch_failed {
            (1, 0)
        } else {
            (0, nix::sys::signal::Signal::SIGKILL as i32)
        };
        self.obligations(
            descriptor.job_id,
            descriptor.run_attempt,
            descriptor.step_id,
        )
        .append(&StepdObligation::ExitObserved {
            exit_code,
            signal,
            synthesized: true,
        })?;
        Ok(true)
    }

    pub fn obligations(
        &self,
        job_id: u32,
        run_attempt: u32,
        step_id: spur_core::step::StepId,
    ) -> StepdObligationLog {
        StepdObligationLog::new(
            self.session_dir(job_id, run_attempt, step_id)
                .join(OBLIGATION_FILE),
        )
    }

    pub fn prepare_session_dir(
        &self,
        job_id: u32,
        run_attempt: u32,
        step_id: spur_core::step::StepId,
    ) -> io::Result<PathBuf> {
        self.prepare_session_root()?;
        let session_dir = self.session_dir(job_id, run_attempt, step_id);
        create_private_dir(&session_dir)?;
        Ok(session_dir)
    }

    /// Takes exclusive ownership of a session directory for one launch; sharing
    /// an owned one is refused. Refusals carry no errno (that reads as a node fault).
    pub fn claim_session_dir(
        &self,
        job_id: u32,
        run_attempt: u32,
        step_id: spur_core::step::StepId,
    ) -> io::Result<PathBuf> {
        self.prepare_session_root()?;
        let session_dir = self.session_dir(job_id, run_attempt, step_id);
        match create_session_dir(&session_dir) {
            Ok(()) => return Ok(session_dir),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        self.reclaim_session_dir(&session_dir, job_id, run_attempt, step_id)?;
        create_session_dir(&session_dir).map_err(|error| session_conflict_error(error, step_id))?;
        Ok(session_dir)
    }

    fn reclaim_session_dir(
        &self,
        session_dir: &Path,
        job_id: u32,
        run_attempt: u32,
        step_id: spur_core::step::StepId,
    ) -> io::Result<()> {
        let owned = format!("{job_id}.{run_attempt}.{step_id} is already owned");
        // An unreadable descriptor may belong to a live supervisor from another
        // version, so reclaim requires both descriptor and socket checks.
        match self.load_descriptor(session_dir) {
            Ok(existing) if !matches!(stepd_liveness(&existing), Ok(StepdLiveness::Stale)) => {
                return Err(session_conflict(owned));
            }
            Err(error) if error.kind() != io::ErrorKind::NotFound => {
                return Err(session_conflict(owned));
            }
            Ok(_) | Err(_) => {}
        }
        // A supervisor binds its socket before it publishes itself, so an absent
        // descriptor alone would license unlinking a live peer's socket.
        if session_socket_is_served(session_dir) {
            return Err(session_conflict(owned));
        }
        // Reusing the directory would graft the new run onto the old run's
        // obligation log, so its exit would be replayed as this run's.
        if !matches!(self.observed_exit(job_id, run_attempt, step_id), Ok(None)) {
            return Err(session_conflict(format!(
                "an exit is already recorded for {job_id}.{run_attempt}.{step_id}"
            )));
        }
        match fs::remove_dir_all(session_dir) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => {
                Err(session_conflict_error(error, step_id))
            }
            _ => Ok(()),
        }
    }

    fn prepare_session_root(&self) -> io::Result<()> {
        let state_dir = self.root.parent().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "runtime root has no state directory",
            )
        })?;
        if !state_dir.exists() {
            fs::create_dir_all(state_dir)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(state_dir, fs::Permissions::from_mode(0o700))?;
            }
        }
        create_private_dir(&self.root)
    }

    pub fn publish(&self, descriptor: &StepdDescriptor) -> io::Result<()> {
        let session_dir = self.prepare_session_dir(
            descriptor.job_id,
            descriptor.run_attempt,
            descriptor.step_id,
        )?;
        let temporary_path =
            session_dir.join(format!("{DESCRIPTOR_FILE}.{}.tmp", uuid::Uuid::new_v4()));
        let descriptor_path = session_dir.join(DESCRIPTOR_FILE);
        let contents = serde_json::to_vec(descriptor).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("serialize runtime descriptor: {error}"),
            )
        })?;
        let mut options = fs::OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut temporary = options.open(&temporary_path)?;
        temporary.write_all(&contents)?;
        temporary.sync_all()?;
        drop(temporary);
        fs::rename(&temporary_path, descriptor_path)?;
        fs::File::open(session_dir)?.sync_all()
    }

    /// Every session directory: runtime/<job>.<attempt>.<step>. The notification
    /// socket shares the root, so anything that is not a directory is skipped.
    fn session_dirs(&self) -> io::Result<Vec<PathBuf>> {
        let entries = match fs::read_dir(&self.root) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        Ok(entries
            .flatten()
            .filter(|entry| entry.file_name() != "cleanup")
            .filter(|entry| match entry.file_type() {
                Ok(kind) => kind.is_dir(),
                // Kept so it surfaces as a rejected session and gets fenced,
                // rather than vanishing from recovery entirely.
                Err(_) => true,
            })
            .map(|entry| entry.path())
            .collect())
    }

    pub fn discover_live(&self) -> io::Result<DiscoveredStepds> {
        let mut live = Vec::new();
        let mut stale = Vec::new();
        let mut rejected = Vec::new();
        for path in self.session_dirs()? {
            match self.load_descriptor(&path) {
                Ok(descriptor) => match stepd_liveness(&descriptor) {
                    Ok(StepdLiveness::Live) => live.push(descriptor),
                    Ok(StepdLiveness::Stale) => stale.push(descriptor),
                    Err(error) => rejected.push((path, error.to_string())),
                },
                Err(error) => rejected.push((path, error.to_string())),
            }
        }

        Ok(DiscoveredStepds {
            live,
            stale,
            rejected,
        })
    }

    /// Other supervisors of this job attempt that are alive and whose workload
    /// has not been recorded as finished.
    fn running_sibling_sessions(
        &self,
        job_id: u32,
        run_attempt: u32,
        own_step: spur_core::step::StepId,
    ) -> io::Result<Vec<StepdDescriptor>> {
        let prefix = format!("{job_id}.{run_attempt}.");
        let mut running = Vec::new();
        for path in self.session_dirs()? {
            let named = path
                .file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with(&prefix));
            if !named {
                continue;
            }
            let Ok(descriptor) = self.load_descriptor(&path) else {
                continue;
            };
            let alive = matches!(stepd_liveness(&descriptor), Ok(StepdLiveness::Live));
            if descriptor.step_id == own_step || !alive {
                continue;
            }
            let finished = self
                .observed_exit(job_id, run_attempt, descriptor.step_id)
                .is_ok_and(|exit| exit.is_some());
            if !finished {
                running.push(descriptor);
            }
        }
        Ok(running)
    }

    pub(crate) fn older_sessions(
        &self,
        job_id: u32,
        run_attempt: u32,
    ) -> io::Result<Vec<StepdDescriptor>> {
        let entries = match fs::read_dir(&self.root) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        let mut sessions = Vec::new();
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            let mut fields = name.split('.');
            if fields.next().and_then(|v| v.parse::<u32>().ok()) != Some(job_id)
                || fields
                    .next()
                    .and_then(|v| v.parse::<u32>().ok())
                    .is_none_or(|v| v >= run_attempt)
                || fields.next().and_then(|v| v.parse::<u32>().ok()).is_none()
                || fields.next().is_some()
            {
                continue;
            }
            if !entry.file_type()?.is_dir() {
                return Err(io::Error::other("runtime session is not a directory"));
            }
            // A damaged old descriptor cannot establish which supervisor must stop.
            sessions.push(self.load_descriptor(&entry.path())?);
        }
        Ok(sessions)
    }

    pub fn discover_unacknowledged_completions(&self) -> io::Result<Vec<PendingStepdCompletion>> {
        let mut completions = Vec::new();
        for session_dir in self.session_dirs()? {
            let descriptor = match self.load_descriptor(&session_dir) {
                Ok(descriptor) => descriptor,
                Err(_) => continue,
            };
            if !matches!(stepd_liveness(&descriptor), Ok(StepdLiveness::Stale)) {
                continue;
            }
            let obligations = self.obligations(
                descriptor.job_id,
                descriptor.run_attempt,
                descriptor.step_id,
            );
            let mut observed_exit = None;
            let mut acknowledged = false;
            let mut epilog_failed = false;
            // Skipped like an unreadable descriptor above: this runs at startup, so
            // propagating one damaged session's error would stop the agent booting.
            let recorded = match obligations.read() {
                Ok(recorded) => recorded,
                Err(error) => {
                    tracing::warn!(
                        job_id = descriptor.job_id,
                        run_attempt = descriptor.run_attempt,
                        step_id = descriptor.step_id,
                        %error,
                        "unreadable runtime obligations; skipping this session"
                    );
                    continue;
                }
            };
            for obligation in recorded {
                match obligation {
                    StepdObligation::ExitObserved {
                        exit_code, signal, ..
                    } => {
                        observed_exit = Some((exit_code, signal));
                        acknowledged = false;
                        epilog_failed = false;
                    }
                    StepdObligation::EpilogCompleted { failed, .. } => epilog_failed = failed,
                    StepdObligation::CompletionAcknowledged if observed_exit.is_some() => {
                        acknowledged = true;
                    }
                    StepdObligation::CompletionAcknowledged
                    | StepdObligation::ResourcesReleased => {}
                }
            }
            if let Some((exit_code, signal)) = observed_exit.filter(|_| !acknowledged) {
                completions.push(PendingStepdCompletion {
                    job_id: descriptor.job_id,
                    run_attempt: descriptor.run_attempt,
                    step_id: descriptor.step_id,
                    exit_code,
                    signal,
                    epilog_failed,
                    pty_step_id: descriptor.pty_step_id,
                });
            }
        }
        Ok(completions)
    }

    pub fn prune_finalized(&self) -> io::Result<usize> {
        let mut pruned = 0;
        let now = SystemTime::now();
        let mut retained: Vec<(SystemTime, PathBuf)> = Vec::new();
        for session_dir in self.session_dirs()? {
            match self.sweep_session(&session_dir, now, &mut retained) {
                Ok(true) => pruned += 1,
                Ok(false) => {}
                // This sweep also runs at startup, so one damaged session must
                // not fail the rest of it and stop the agent booting.
                Err(error) => tracing::warn!(
                    session = %session_dir.display(),
                    %error,
                    "failed to sweep a runtime session"
                ),
            }
        }
        // Age alone lets step churn grow the retained set without limit, and
        // every kept session is re-read by each sweep; cap it like the memo.
        let excess = retained
            .len()
            .saturating_sub(crate::step_completion::SETTLED_CAPACITY);
        if excess > 0 {
            retained.sort_by_key(|(settled_at, _)| *settled_at);
            for (_, session_dir) in retained.iter().take(excess) {
                match fs::remove_dir_all(session_dir) {
                    Ok(()) => pruned += 1,
                    Err(error) => tracing::warn!(
                        session = %session_dir.display(),
                        %error,
                        "failed to drop an over-capacity runtime session"
                    ),
                }
            }
        }
        Ok(pruned)
    }

    /// Whether the session was removed. Retained answers are collected rather
    /// than capped here, so the caller can bound them across every session.
    fn sweep_session(
        &self,
        session_dir: &Path,
        now: SystemTime,
        retained: &mut Vec<(SystemTime, PathBuf)>,
    ) -> io::Result<bool> {
        if session_cleanup_pending(session_dir)? {
            return Ok(false);
        }
        let descriptor = match self.load_descriptor(session_dir) {
            Ok(descriptor) => descriptor,
            // Nothing can ever finalize a session whose descriptor will not
            // load, and it still holds the job's environment on disk.
            Err(_) => {
                if !session_is_abandoned(session_dir, now) {
                    return Ok(false);
                }
                fs::remove_dir_all(session_dir)?;
                return Ok(true);
            }
        };
        let obligations = self.obligations(
            descriptor.job_id,
            descriptor.run_attempt,
            descriptor.step_id,
        );
        match sweep_finalized_session(session_dir, &obligations, descriptor.step_id)? {
            SweptSession::Pruned => Ok(true),
            SweptSession::RetainedAnswer { settled_at } => {
                retained.push((settled_at, session_dir.to_path_buf()));
                Ok(false)
            }
            // A supervisor that died before recording an exit leaves a session
            // no one can finalize; only its own death makes it safe to sweep.
            SweptSession::Unfinalized => {
                if !matches!(stepd_liveness(&descriptor), Ok(StepdLiveness::Stale))
                    || !session_is_abandoned(session_dir, now)
                {
                    return Ok(false);
                }
                fs::remove_dir_all(session_dir)?;
                Ok(true)
            }
        }
    }

    pub(crate) fn acknowledge_completion(
        &self,
        completion: &PendingStepdCompletion,
    ) -> io::Result<()> {
        let obligations = self.obligations(
            completion.job_id,
            completion.run_attempt,
            completion.step_id,
        );
        let session_dir = self.session_dir(
            completion.job_id,
            completion.run_attempt,
            completion.step_id,
        );
        // The agent may prune a settled session before the supervisor receives its ack.
        match obligations.append(&StepdObligation::CompletionAcknowledged) {
            Err(error)
                if error.kind() == io::ErrorKind::NotFound && !session_dir.try_exists()? =>
            {
                return Ok(());
            }
            result => result?,
        }
        prune_finalized_session(&session_dir, &obligations, completion.step_id).map(|_| ())
    }

    /// Whether the exit this session recorded has already reached the
    /// controller, so a session kept past that is a retained answer and not a
    /// step still owed a report.
    pub fn completion_reported(
        &self,
        job_id: u32,
        run_attempt: u32,
        step_id: spur_core::step::StepId,
    ) -> io::Result<bool> {
        let mut exit_observed = false;
        let mut acknowledged = false;
        for obligation in self.obligations(job_id, run_attempt, step_id).read()? {
            match obligation {
                StepdObligation::ExitObserved { .. } => {
                    exit_observed = true;
                    acknowledged = false;
                }
                StepdObligation::CompletionAcknowledged if exit_observed => acknowledged = true,
                _ => {}
            }
        }
        Ok(acknowledged)
    }

    /// The newest exit any attempt of this step recorded, whatever became of
    /// its supervisor. The last tier `await_step` has once its memo is gone.
    pub(crate) fn recorded_step_exit(
        &self,
        job_id: u32,
        step_id: spur_core::step::StepId,
    ) -> io::Result<Option<(i32, i32)>> {
        let mut newest: Option<(u32, (i32, i32))> = None;
        for session_dir in self.session_dirs()? {
            let Ok(descriptor) = self.load_descriptor(&session_dir) else {
                continue;
            };
            if descriptor.job_id != job_id || descriptor.step_id != step_id {
                continue;
            }
            let Some(exit) = self.observed_exit(job_id, descriptor.run_attempt, step_id)? else {
                continue;
            };
            if newest
                .as_ref()
                .is_none_or(|(seen, _)| *seen < descriptor.run_attempt)
            {
                newest = Some((descriptor.run_attempt, exit));
            }
        }
        Ok(newest.map(|(_, exit)| exit))
    }

    pub(crate) fn observed_exit(
        &self,
        job_id: u32,
        run_attempt: u32,
        step_id: spur_core::step::StepId,
    ) -> io::Result<Option<(i32, i32)>> {
        let obligations = self.obligations(job_id, run_attempt, step_id).read()?;
        Ok(obligations
            .iter()
            .rev()
            .find_map(|obligation| match obligation {
                StepdObligation::ExitObserved {
                    exit_code, signal, ..
                } => Some((*exit_code, *signal)),
                _ => None,
            }))
    }

    /// Whether the last recorded exit was invented rather than observed.
    /// False when no exit is recorded.
    pub(crate) fn observed_exit_was_synthesized(
        &self,
        job_id: u32,
        run_attempt: u32,
        step_id: spur_core::step::StepId,
    ) -> io::Result<bool> {
        let obligations = self.obligations(job_id, run_attempt, step_id).read()?;
        Ok(obligations
            .iter()
            .rev()
            .find_map(|obligation| match obligation {
                StepdObligation::ExitObserved { synthesized, .. } => Some(*synthesized),
                _ => None,
            })
            .unwrap_or(false))
    }

    /// The epilog outcome recorded after the last exit, or `None` while the
    /// teardown after that exit has not finished, or no exit was recorded.
    pub(crate) fn epilog_outcome(
        &self,
        job_id: u32,
        run_attempt: u32,
        step_id: spur_core::step::StepId,
    ) -> io::Result<Option<EpilogOutcome>> {
        let obligations = self.obligations(job_id, run_attempt, step_id).read()?;
        Ok(
            last_teardown_entry(&obligations).and_then(|entry| match entry {
                StepdObligation::EpilogCompleted {
                    supervisor_lost: true,
                    ..
                } => Some(EpilogOutcome::SupervisorLost),
                StepdObligation::EpilogCompleted { failed: true, .. } => {
                    Some(EpilogOutcome::ScriptFailed)
                }
                StepdObligation::EpilogCompleted { .. } => Some(EpilogOutcome::Succeeded),
                _ => None,
            }),
        )
    }

    /// Whether the epilog outcome recorded after the last exit calls for a
    /// drain. A late-reported completion must still drain the node then.
    pub(crate) fn epilog_failed(
        &self,
        job_id: u32,
        run_attempt: u32,
        step_id: spur_core::step::StepId,
    ) -> io::Result<bool> {
        let outcome = self.epilog_outcome(job_id, run_attempt, step_id)?;
        Ok(outcome.is_some_and(|outcome| outcome != EpilogOutcome::Succeeded))
    }

    /// Whether a live supervisor has not yet recorded the end of its teardown (an
    /// epilog outcome), so it may still own the job node and its report. No exit
    /// need be recorded: a failed run tears down without one.
    pub(crate) fn is_tearing_down(&self, descriptor: &StepdDescriptor) -> bool {
        if !matches!(stepd_liveness(descriptor), Ok(StepdLiveness::Live)) {
            return false;
        }
        let ended = self
            .epilog_outcome(
                descriptor.job_id,
                descriptor.run_attempt,
                descriptor.step_id,
            )
            .map(|outcome| outcome.is_some());
        matches!(ended, Ok(false))
    }

    /// The supervisor's lease until the ledger records an epilog outcome. It
    /// counts with no exit recorded: a failed run tears down without one.
    pub(crate) fn unfinished_teardown_lease(
        &self,
        job_id: u32,
        run_attempt: u32,
        step_id: spur_core::step::StepId,
    ) -> io::Result<Option<TeardownLease>> {
        let obligations = self.obligations(job_id, run_attempt, step_id).read()?;
        if matches!(
            last_teardown_entry(&obligations),
            Some(StepdObligation::EpilogCompleted { .. })
        ) {
            return Ok(None);
        }
        teardown_lease::read(&self.session_dir(job_id, run_attempt, step_id))
    }

    /// Kills the epilog a supervisor lost mid-teardown left running and records
    /// the loss, so every report drains. `Ok(false)`: nothing to settle, or
    /// the supervisor is not provably lost.
    pub fn settle_interrupted_teardown(&self, descriptor: &StepdDescriptor) -> io::Result<bool> {
        let (job_id, run_attempt, step_id) = (
            descriptor.job_id,
            descriptor.run_attempt,
            descriptor.step_id,
        );
        // Only the step that owns the job's lifetime runs the node epilog.
        if !spur_core::step::owns_job_lifetime(step_id)
            || !matches!(stepd_liveness(descriptor), Ok(StepdLiveness::Stale))
        {
            return Ok(false);
        }
        let obligations = self.obligations(job_id, run_attempt, step_id);
        if !matches!(
            last_teardown_entry(&obligations.read()?),
            Some(StepdObligation::ExitObserved {
                synthesized: false,
                ..
            })
        ) {
            return Ok(false);
        }
        let session_dir = self.session_dir(job_id, run_attempt, step_id);
        kill_orphaned_epilog(descriptor, &session_dir);
        obligations.append(&StepdObligation::EpilogCompleted {
            failed: true,
            supervisor_lost: true,
        })?;
        if let Err(error) = teardown_lease::clear(&session_dir) {
            tracing::warn!(job_id, %error, "cannot clear a settled teardown lease");
        }
        Ok(true)
    }

    pub(crate) fn load_descriptor(&self, session_dir: &Path) -> io::Result<StepdDescriptor> {
        let descriptor_path = session_dir.join(DESCRIPTOR_FILE);
        let contents = fs::read(&descriptor_path)?;
        let descriptor: StepdDescriptor = serde_json::from_slice(&contents).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid {}: {e}", descriptor_path.display()),
            )
        })?;
        // A range, not equality: a descriptor this build still understands must
        // survive a version bump, because rejecting one reaps its job's cgroup.
        if !(MIN_SUPPORTED_FORMAT_VERSION..=FORMAT_VERSION).contains(&descriptor.format_version) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "unsupported runtime descriptor version {}",
                    descriptor.format_version
                ),
            ));
        }
        if session_dir
            != self.session_dir(
                descriptor.job_id,
                descriptor.run_attempt,
                descriptor.step_id,
            )
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "runtime descriptor identity does not match its directory",
            ));
        }
        Ok(descriptor)
    }
}

/// What the same supervisor last published for this session. A copy taken at
/// launch predates its workload pid and cgroup, which it republishes once started.
pub(crate) fn republished(descriptor: &StepdDescriptor) -> Option<StepdDescriptor> {
    let session_dir = descriptor.socket_path.parent()?;
    let store = StepdStore {
        root: session_dir.parent()?.to_path_buf(),
    };
    let published = match store.load_descriptor(session_dir) {
        Ok(published) => published,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return None,
        Err(error) => {
            tracing::warn!(
                job_id = descriptor.job_id,
                run_attempt = descriptor.run_attempt,
                %error,
                "cannot read the supervisor's published runtime descriptor"
            );
            return None;
        }
    };
    let same_supervisor = published.job_id == descriptor.job_id
        && published.run_attempt == descriptor.run_attempt
        && published.step_id == descriptor.step_id
        && published.pid == descriptor.pid
        && published.process_start_ticks == descriptor.process_start_ticks;
    same_supervisor.then_some(published)
}

fn session_conflict(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::AlreadyExists, message)
}

/// Strips the errno off a directory race so it cannot be mistaken for the
/// spool fault that condemns the node; a real fs fault keeps its errno.
fn session_conflict_error(error: io::Error, step_id: spur_core::step::StepId) -> io::Error {
    match error.raw_os_error() {
        Some(libc::EEXIST) | Some(libc::ENOTEMPTY) | Some(libc::EBUSY) => {
            session_conflict(format!("step {step_id}'s session directory is contended"))
        }
        _ => error,
    }
}

/// Creates `path` and nothing else — an existing directory is reported as
/// `AlreadyExists` rather than adopted.
#[cfg(unix)]
fn create_session_dir(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    fs::create_dir(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
}

#[cfg(unix)]
fn create_private_dir(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    match fs::create_dir(path) {
        Ok(()) => fs::set_permissions(path, fs::Permissions::from_mode(0o700)),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => verify_private_dir(path),
        Err(error) => Err(error),
    }
}

/// Creates `path` (and any missing parents) as a private directory, or
/// verifies an already-existing one meets that bar — never trusting a
/// pre-existing directory's permissions blindly.
#[cfg(unix)]
pub fn create_private_dir_all(path: &Path) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    create_private_dir(path)
}

#[cfg(unix)]
fn verify_private_dir(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("runtime path {} is not a directory", path.display()),
        ));
    }
    if metadata.uid() != unsafe { libc::geteuid() } || metadata.permissions().mode() & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("runtime directory {} is not private", path.display()),
        ));
    }
    Ok(())
}

/// Write `name` into `dir` so a reader sees either the previous record or the
/// whole new one: a torn record on the recovery path reads as corruption.
pub fn publish_private(dir: &Path, name: &str, contents: &[u8]) -> io::Result<()> {
    let temporary_path = dir.join(format!("{name}.{}.tmp", uuid::Uuid::new_v4()));
    let mut options = fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut temporary = options.open(&temporary_path)?;
    let write_result = temporary
        .write_all(contents)
        .and_then(|()| temporary.sync_all());
    drop(temporary);
    // A failure past this point still owns a temp file nobody else created;
    // a retry loop must not compound it into an unbounded pile of stragglers.
    if let Err(error) = write_result {
        let _ = fs::remove_file(&temporary_path);
        return Err(error);
    }
    if let Err(error) = fs::rename(&temporary_path, dir.join(name)) {
        let _ = fs::remove_file(&temporary_path);
        return Err(error);
    }
    #[cfg(test)]
    if FAIL_PUBLICATION_SYNC.with(|fail| fail.get()) {
        return Err(io::Error::from_raw_os_error(libc::EIO));
    }
    fs::File::open(dir)?.sync_all()
}

#[cfg(test)]
thread_local! {
    static FAIL_PUBLICATION_SYNC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
pub(crate) fn with_failed_publication_sync<T>(body: impl FnOnce() -> T) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            FAIL_PUBLICATION_SYNC.with(|fail| fail.set(self.0));
        }
    }
    let _restore = Restore(FAIL_PUBLICATION_SYNC.with(|fail| fail.replace(true)));
    body()
}

/// The newest exit or epilog outcome: together they say where the latest
/// run's teardown stands.
fn last_teardown_entry(obligations: &[StepdObligation]) -> Option<&StepdObligation> {
    obligations.iter().rev().find(|obligation| {
        matches!(
            obligation,
            StepdObligation::ExitObserved { .. } | StepdObligation::EpilogCompleted { .. }
        )
    })
}

/// An unreadable lease only costs the kill: the teardown is still settled, so
/// the node still drains.
fn kill_orphaned_epilog(descriptor: &StepdDescriptor, session_dir: &Path) {
    let (job_id, run_attempt) = (descriptor.job_id, descriptor.run_attempt);
    let hook = match teardown_lease::read(session_dir) {
        Ok(lease) => lease.and_then(|lease| lease.hook),
        Err(error) => {
            tracing::warn!(job_id, run_attempt, %error,
                "cannot read a lost supervisor's teardown lease; any epilog it left running is not killed");
            return;
        }
    };
    if hook
        .as_ref()
        .is_some_and(teardown_lease::kill_orphaned_hook)
    {
        tracing::warn!(
            job_id,
            run_attempt,
            "killed the epilog a lost supervisor left running"
        );
    }
}

pub(crate) fn process_start_ticks(pid: u32) -> io::Result<u64> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat"))?;
    let (_, fields) = stat
        .rsplit_once(") ")
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid /proc stat format"))?;
    fields
        .split_ascii_whitespace()
        .nth(19)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing process start time"))?
        .parse()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// Whether the recorded process is still the one that was recorded and still
/// holding resources. A pid the kernel has since handed to someone else reads
/// as gone, and so does a zombie: it has already released everything and only
/// waits to be reaped.
pub(crate) fn process_is_live(pid: u32, start_ticks: u64) -> bool {
    let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    let Some((_, fields)) = stat.rsplit_once(") ") else {
        return false;
    };
    let mut fields = fields.split_ascii_whitespace();
    if fields.next() == Some("Z") {
        return false;
    }
    matches!(fields.nth(18).and_then(|t| t.parse::<u64>().ok()), Some(ticks) if ticks == start_ticks)
}

pub(crate) fn stepd_liveness(descriptor: &StepdDescriptor) -> io::Result<StepdLiveness> {
    // No supervisor has published itself yet, so the agent that claimed the
    // session is the one still answering for it.
    if descriptor.is_provisional() {
        let held = descriptor.launcher_pid != 0
            && process_is_live(descriptor.launcher_pid, descriptor.launcher_start_ticks);
        return Ok(if held {
            StepdLiveness::Live
        } else {
            StepdLiveness::Stale
        });
    }
    match process_start_ticks(descriptor.pid) {
        // A zombie's start ticks still match (the kernel keeps them until
        // reaped), but it has already exited and released everything —
        // `process_is_live` is the one check here that knows to exclude it.
        Ok(start_ticks)
            if start_ticks == descriptor.process_start_ticks
                && process_is_live(descriptor.pid, descriptor.process_start_ticks) =>
        {
            Ok(StepdLiveness::Live)
        }
        Ok(_) => Ok(StepdLiveness::Stale),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(StepdLiveness::Stale),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod pty_custody_tests {
    use super::{
        custody_payload, parse_custody_payload, CUSTODY_DEPOSIT, CUSTODY_FOUND, CUSTODY_RECLAIM,
    };

    #[test]
    fn a_custody_message_round_trips_its_shell_identity() {
        for id in [0u32, 1, 4242, u32::MAX] {
            let payload = custody_payload(CUSTODY_DEPOSIT, id);
            assert_eq!(parse_custody_payload(&payload), Some((CUSTODY_DEPOSIT, id)));
        }
    }

    #[test]
    fn opcodes_stay_distinct_so_a_deposit_is_never_read_as_a_reclaim() {
        // The first version inferred the operation from whether a slot was
        // occupied, so a second terminal on one job deadlocked both ends.
        assert_ne!(CUSTODY_DEPOSIT, CUSTODY_RECLAIM);
        assert_ne!(CUSTODY_RECLAIM, CUSTODY_FOUND);
    }

    #[test]
    fn every_custody_opcode_is_distinct() {
        use super::{CUSTODY_ABSENT, CUSTODY_RECLAIM_ANY, CUSTODY_RELEASE};
        let all = [
            CUSTODY_DEPOSIT,
            CUSTODY_RECLAIM,
            CUSTODY_RECLAIM_ANY,
            CUSTODY_RELEASE,
            CUSTODY_FOUND,
            CUSTODY_ABSENT,
        ];
        let mut seen = std::collections::HashSet::new();
        for opcode in all {
            assert!(seen.insert(opcode), "duplicate custody opcode {opcode}");
        }
    }

    #[test]
    fn a_truncated_custody_message_is_rejected() {
        assert_eq!(parse_custody_payload(&[]), None);
        assert_eq!(parse_custody_payload(&[CUSTODY_DEPOSIT]), None);
        assert_eq!(parse_custody_payload(&[CUSTODY_DEPOSIT, 1, 2]), None);
    }
}

#[cfg(test)]
mod launch_spec_compat {
    use super::StepdLaunchSpec;

    /// Captured from a build that predates every optional field below. A
    /// supervisor decodes launch.json once, at start, and may be a different build
    /// than the agent that wrote it, so a field added without a default would
    /// strand the launch rather than fail loudly.
    /// Never regenerate this: its value is that it stays at the old shape.
    const FROZEN_LAUNCH_JSON: &str = r##"{
        "job_id": 42,
        "script": "#!/bin/bash\necho hi\n",
        "work_dir": "/tmp",
        "name": "demo",
        "user": "someone",
        "node": "node-1",
        "environment": {"SPUR_JOB_ID": "42"},
        "stdout_path": "/tmp/out",
        "stderr_path": "/tmp/err",
        "stdin_path": "",
        "cpus": 2,
        "memory_mb": 1024,
        "cpu_ids": [0, 1],
        "open_mode": null,
        "uid": 1000,
        "gid": 1000,
        "partition": "batch",
        "nodelist": "node-1",
        "memlock": "Unlimited"
    }"##;

    #[test]
    fn an_older_launch_spec_reports_no_namespaces_rather_than_failing() {
        let spec: StepdLaunchSpec =
            serde_json::from_str(FROZEN_LAUNCH_JSON).expect("older launch.json");

        assert!(!spec.has_pid_namespace);
        assert!(!spec.has_user_namespace);
        assert!(!spec.has_mount_namespace);
    }

    #[test]
    fn an_older_launch_spec_reports_no_job_resources_rather_than_failing() {
        let spec: StepdLaunchSpec =
            serde_json::from_str(FROZEN_LAUNCH_JSON).expect("older launch.json");

        assert_eq!(spec.resources, super::StepdJobResources::default());
    }

    #[test]
    fn an_older_launch_spec_hosts_no_pmix_server_rather_than_failing() {
        let spec: StepdLaunchSpec =
            serde_json::from_str(FROZEN_LAUNCH_JSON).expect("older launch.json");

        assert!(spec.pmix.is_none());
    }

    #[test]
    fn an_older_launch_spec_carries_no_array_identity_rather_than_failing() {
        let spec: StepdLaunchSpec =
            serde_json::from_str(FROZEN_LAUNCH_JSON).expect("older launch.json");

        assert!(spec.array_job_id.is_none());
        assert!(spec.array_task_id.is_none());
    }

    /// Captured from the build that first shipped `pmix` in launch.json, before
    /// `wrapper_path` existed. A supervisor started by an older agent mid-upgrade
    /// reads exactly this, so it has to keep decoding.
    /// Never regenerate this: its value is that it stays at the old shape.
    const FROZEN_PMIX_LAUNCH_JSON: &str = r##"{
        "job_id": 42,
        "step_id": 4294967294,
        "script": "#!/bin/bash\necho hi\n",
        "work_dir": "/tmp",
        "name": "demo",
        "user": "someone",
        "node": "node-1",
        "environment": {"SPUR_JOB_ID": "42"},
        "stdout_path": "/tmp/out",
        "stderr_path": "/tmp/err",
        "stdin_path": "",
        "cpus": 2,
        "memory_mb": 1024,
        "cpu_ids": [0, 1],
        "open_mode": null,
        "uid": 1000,
        "gid": 1000,
        "partition": "batch",
        "nodelist": "node-1",
        "memlock": "Unlimited",
        "pmix_multi_task": true,
        "pmix": {
            "plan": {
                "job_id": 42,
                "step_id": 4294967294,
                "namespace": "spur.42.4294967294",
                "universe_size": 2,
                "task_offset": 0,
                "local_procs": [
                    {"rank": 0, "local_rank": 0},
                    {"rank": 1, "local_rank": 1}
                ],
                "tmpdir": "/tmp/spur-pmix",
                "job_uid": 1000,
                "job_gid": 1000,
                "num_nodes": 1,
                "node_index": 0,
                "peer_hosts": [],
                "modex_connect_timeout_secs": 5,
                "modex_fence_timeout_secs": 60,
                "modex_verify_timeout_secs": 5
            },
            "config": {
                "plugin_dir": "/opt/spur/lib",
                "pmix_plugin": "",
                "pmix_tmpdir": "/tmp/spur-pmix",
                "pmix_min_version": "4.1.0",
                "modex_connect_timeout_secs": 5,
                "modex_fence_timeout_secs": 60,
                "modex_verify_timeout_secs": 5
            },
            "user_script_path": "/tmp/.spur_user_42.sh"
        }
    }"##;

    #[test]
    fn a_pmix_launch_spec_from_an_older_build_still_loads() {
        let spec: StepdLaunchSpec = serde_json::from_str(FROZEN_PMIX_LAUNCH_JSON)
            .expect("a launch.json carrying a PMIx plan must still load");

        let pmix = spec.pmix.expect("the PMIx plan must survive the decode");
        assert_eq!(pmix.plan.namespace, "spur.42.4294967294");
        assert_eq!(pmix.plan.local_procs.len(), 2);
        assert_eq!(pmix.config.plugin_dir, "/opt/spur/lib");
        assert_eq!(pmix.user_script_path, "/tmp/.spur_user_42.sh");
    }

    #[test]
    fn an_older_pmix_launch_spec_reserves_no_wrapper_rather_than_failing() {
        let spec: StepdLaunchSpec =
            serde_json::from_str(FROZEN_PMIX_LAUNCH_JSON).expect("older launch.json");

        assert!(spec.pmix.expect("a PMIx plan").wrapper_path.is_empty());
    }

    #[test]
    fn a_launch_spec_from_an_older_build_still_loads() {
        let spec: StepdLaunchSpec =
            serde_json::from_str(FROZEN_LAUNCH_JSON).expect("an older launch.json must still load");

        assert_eq!(spec.job_id, 42);
        assert_eq!(spec.step_id, spur_core::step::default_step_id());
        assert!(!spec.joins_parent_namespaces);
        assert!(!spec.allocation_only);
        assert!(!spec.pmix_multi_task);
        assert_eq!(spec.run_attempt, 0);
    }
}

#[cfg(test)]
mod device_state_compat {
    use super::{StepdDescriptor, StepdLaunchSpec};

    /// Captured from the last build before generic device selection. An agent
    /// upgraded under a running job reads a descriptor its old supervisor wrote,
    /// so the GPUs it holds must survive the decode.
    /// Never regenerate this: its value is that it stays at the old shape.
    const FROZEN_GPU_DESCRIPTOR_JSON: &str = r##"{
        "cleanup_timeout_secs": 60,
        "format_version": 1,
        "job_id": 42,
        "run_attempt": 1,
        "step_id": 4294967291,
        "pid": 999999,
        "process_start_ticks": 7,
        "launcher_pid": 0,
        "launcher_start_ticks": 0,
        "socket_path": "/run/spur/runtime.sock",
        "cgroup_path": "/sys/fs/cgroup/spur/test",
        "capability": "frozen-capability",
        "owner": "",
        "uid": 0,
        "gid": 0,
        "work_dir": "",
        "has_pid_namespace": false,
        "has_user_namespace": false,
        "has_mount_namespace": false,
        "resources": {
            "fabric_binding": null,
            "gpu_binding": {
                "node": "node-1",
                "generation": 3,
                "gpus": [
                    {
                        "stable_id": 1114112,
                        "gpu_type": "mi300x",
                        "topology": {
                            "pci_bdf": "0000:11:00.0",
                            "numa_node": 0,
                            "pci_root": null,
                            "vram_bytes": null,
                            "fabric": null
                        }
                    }
                ]
            },
            "cpus": 4,
            "memory_mb": 2048,
            "memory_ceiling_mb": 8192,
            "gpu_devices": [1114112, 1179648],
            "cpu_ids": [0, 1, 2, 3],
            "partition": "gpu",
            "nodelist": "node-1",
            "mpi": "",
            "step_limits": {
                "cpus": 2,
                "memory_mb": 1024,
                "gpus": [1114112],
                "cpu_ids": [0, 1],
                "overlap": true
            }
        },
        "workload_pid": 0,
        "workload_start_ticks": 0,
        "stdout_path": "",
        "stderr_path": "",
        "container_rootfs_mode": null,
        "container_image": "",
        "cred_id": "",
        "cred_kid": "",
        "cred_digest": "",
        "pty_step_id": null
    }"##;

    /// Captured from the same build. A supervisor from another build than the agent
    /// that wrote launch.json must still decode the device plans in it.
    /// Never regenerate this: its value is that it stays at the old shape.
    const FROZEN_GPU_LAUNCH_JSON: &str = r##"{
        "job_id": 42,
        "step_id": 4294967291,
        "cgroup": {
            "cleanup_timeout_secs": 60,
            "enabled": true,
            "required": false,
            "constrain_cores": true,
            "cpu_quota": false,
            "constrain_ram_space": true,
            "allowed_ram_percent": 100,
            "constrain_swap": false,
            "allowed_swap_percent": 0,
            "min_ram_mb": 30,
            "oom_kill_job": true,
            "constrain_devices": true,
            "extra_device_paths": []
        },
        "script": "true",
        "work_dir": "/tmp",
        "name": "runtime-test",
        "user": "spur",
        "node": "node-a",
        "array_job_id": null,
        "array_task_id": null,
        "environment": {},
        "stdout_path": "",
        "stderr_path": "",
        "stdin_path": "",
        "cpus": 1,
        "memory_mb": 0,
        "memory_ceiling_mb": 8192,
        "cpu_ids": [],
        "gpu_devices": [1114112, 1179648],
        "open_mode": null,
        "uid": 1000,
        "gid": 1000,
        "partition": "default",
        "nodelist": "node-a",
        "memlock": "Inherit",
        "io_mode": "File",
        "container": {
            "config": {
                "image": "docker://rocm/dev",
                "mounts": [],
                "workdir": null,
                "name": null,
                "readonly": false,
                "mount_home": true,
                "remap_root": false,
                "gpu_devices": [1114112, 1179648],
                "environment": {},
                "container_env": {},
                "entrypoint": null,
                "uid": 1000,
                "gid": 1000,
                "username": "someone",
                "home_dir": "/home/someone",
                "withheld_socket": null,
                "device_plan": {
                    "device_nodes": [
                        {
                            "host_path": "/dev/dri/renderD128",
                            "container_path": "/dev/dri/renderD128",
                            "dev_type": "c",
                            "major": 226,
                            "minor": 128,
                            "permissions": "rwm",
                            "uid": 1000,
                            "gid": 1000
                        }
                    ],
                    "mounts": [
                        {
                            "source": "/opt/rocm/lib",
                            "target": "/opt/rocm/lib",
                            "readonly": true
                        }
                    ],
                    "env": {},
                    "hooks": [],
                    "additional_gids": [44]
                }
            },
            "rootfs": "/var/spool/spur/rootfs/42"
        },
        "host_device_plan": {
            "env": {
                "ROCR_VISIBLE_DEVICES": "0,1"
            },
            "visible_devices": ["/dev/dri/renderD128"],
            "device_paths": ["/dev/dri/renderD128", "/dev/kfd"]
        },
        "container_rootfs_mode": null,
        "hooks": {
            "prolog": null,
            "epilog": null,
            "epilog_timeout_secs": 120,
            "prolog_slurmctld": null,
            "epilog_slurmctld": null,
            "task_prolog": null,
            "task_epilog": null,
            "srun_prolog": null,
            "srun_epilog": null,
            "job_submit": null,
            "job_submit_lua": null
        },
        "plugstack_path": "",
        "controller_addr": "",
        "reporting_node": "",
        "run_attempt": 1,
        "capability": "test-capability",
        "allocation_only": false,
        "pmix_multi_task": false,
        "joins_parent_namespaces": false,
        "allocation_holder": false,
        "has_pid_namespace": false,
        "has_user_namespace": false,
        "has_mount_namespace": false,
        "resources": {
            "fabric_binding": null,
            "gpu_binding": null,
            "cpus": 4,
            "memory_mb": 2048,
            "memory_ceiling_mb": 8192,
            "gpu_devices": [1114112, 1179648],
            "cpu_ids": [0, 1, 2, 3],
            "partition": "gpu",
            "nodelist": "node-1",
            "mpi": "",
            "step_limits": {
                "cpus": 2,
                "memory_mb": 1024,
                "gpus": [1114112],
                "cpu_ids": [0, 1],
                "overlap": true
            }
        },
        "pmix": null,
        "cred_id": "",
        "cred_kid": "",
        "cred_digest": "",
        "pty_step_id": null
    }"##;

    fn gpu_and_nic_resources() -> super::StepdJobResources {
        super::StepdJobResources {
            devices: spur_devices::DeviceSelection::new()
                .with("gpu", vec![0x110000])
                .with("nic", vec![0x050000]),
            gated_rdma: vec!["/dev/infiniband/uverbs0".into()],
            ..Default::default()
        }
    }

    #[test]
    fn job_resources_round_trip_every_device_kind() {
        let resources = gpu_and_nic_resources();
        let json = serde_json::to_string(&resources).unwrap();
        let back: super::StepdJobResources = serde_json::from_str(&json).unwrap();
        assert_eq!(back, resources);
    }

    #[test]
    fn job_resources_still_write_the_gpus_an_older_agent_reads() {
        let json = serde_json::to_value(gpu_and_nic_resources()).unwrap();
        assert_eq!(json["gpu_devices"], serde_json::json!([0x110000]));
    }

    #[test]
    fn a_descriptor_with_nics_and_gated_rdma_keeps_the_memory_ceiling() {
        let resources = super::StepdJobResources {
            memory_ceiling_mb: 4096,
            ..gpu_and_nic_resources()
        };
        let json = serde_json::to_string(&resources).unwrap();
        let back: super::StepdJobResources = serde_json::from_str(&json).unwrap();
        assert_eq!(back, resources);
    }

    #[test]
    fn a_descriptor_holding_gpus_from_an_older_build_keeps_them() {
        let d: StepdDescriptor =
            serde_json::from_str(FROZEN_GPU_DESCRIPTOR_JSON).expect("older descriptor.json");

        assert_eq!(d.resources.devices.gpus(), &[0x110000, 0x120000]);
        assert!(
            d.resources.gated_rdma.is_empty(),
            "a job started before RDMA gating keeps RDMA open"
        );
        let binding = d
            .resources
            .gpu_binding
            .expect("the GPU binding must survive");
        assert_eq!(binding.generation, 3);
        assert_eq!(binding.gpus[0].stable_id, 0x110000);
        assert_eq!(binding.gpus[0].gpu_type, "mi300x");
        assert_eq!(d.resources.memory_ceiling_mb, 8192);
        assert_eq!(d.resources.step_limits.gpus, Some(vec![0x110000]));
        assert_eq!(d.resources.step_limits.cpu_ids, vec![0, 1]);
        assert!(d.resources.step_limits.overlap);
    }

    #[test]
    fn a_launch_spec_with_device_plans_from_an_older_build_keeps_them() {
        let spec: StepdLaunchSpec =
            serde_json::from_str(FROZEN_GPU_LAUNCH_JSON).expect("older launch.json");

        assert_eq!(
            spec.resources.devices.gpus(),
            &[0x110000, 0x120000],
            "the job's and the hook context's GPUs"
        );
        let host = spec.host_device_plan.expect("the host plan must survive");
        assert_eq!(host.visible_devices, vec!["/dev/dri/renderD128"]);
        assert_eq!(host.device_paths, vec!["/dev/dri/renderD128", "/dev/kfd"]);
        assert_eq!(
            host.env.get("ROCR_VISIBLE_DEVICES").map(String::as_str),
            Some("0,1")
        );
        let container = spec.container.expect("the container block must survive");
        assert_eq!(container.config.gpu_devices, vec![0x110000, 0x120000]);
        let plan = container
            .config
            .device_plan
            .expect("the container plan must survive");
        assert_eq!(plan.device_nodes[0].host_path, "/dev/dri/renderD128");
        assert_eq!(plan.additional_gids, vec![44]);
        assert_eq!(spec.resources.step_limits.gpus, Some(vec![0x110000]));
        assert_eq!(spec.resources.memory_ceiling_mb, 8192);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supervisor_job_id_is_read_back_from_the_spawned_argv() {
        let args = process_args(
            Path::new("/var/spool/spur"),
            42,
            3,
            "/run/launch.json".into(),
        );
        let argv: Vec<Vec<u8>> = std::iter::once(PathBuf::from("/usr/bin/spurstepd"))
            .chain(args)
            .map(|arg| arg.into_os_string().into_encoded_bytes())
            .collect();
        let argv: Vec<&[u8]> = argv.iter().map(Vec::as_slice).collect();
        assert_eq!(job_id_from_argv(&argv), Some(42));
        assert_eq!(job_id_from_argv(&argv[..2]), None);
    }

    // A nonexistent pid has no /proc entry, so stepd_liveness reports Stale
    // regardless of the stored ticks value — 0 is fine for that case.
    fn descriptor(job_id: u32, run_attempt: u32, pid: u32) -> StepdDescriptor {
        StepdDescriptor::new(
            job_id,
            run_attempt,
            spur_core::step::STEP_BATCH,
            pid,
            process_start_ticks(pid).unwrap_or(0),
            PathBuf::from("/run/spur/runtime.sock"),
            PathBuf::from("/sys/fs/cgroup/spur/test"),
        )
    }

    #[test]
    fn republished_takes_only_the_same_supervisors_record() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = StepdStore::new(temp.path());
        let mut at_launch = descriptor(9, 1, std::process::id());
        at_launch.socket_path = store
            .session_dir(9, 1, spur_core::step::STEP_BATCH)
            .join("runtime.sock");
        let mut started = at_launch.clone();
        started.workload_pid = 4242;
        store.publish(&started).expect("publish started descriptor");

        assert_eq!(
            republished(&at_launch).map(|published| published.workload_pid),
            Some(4242),
            "the supervisor's own later record names its workload"
        );

        let mut reused_pid = started.clone();
        reused_pid.process_start_ticks += 1;
        store
            .publish(&reused_pid)
            .expect("publish another supervisor");
        assert!(
            republished(&at_launch).is_none(),
            "a record from another supervisor must not name this run's workload"
        );
    }

    #[test]
    fn claim_session_dir_refuses_a_directory_a_live_supervisor_owns() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = StepdStore::new(temp.path());
        let step_id = spur_core::step::STEP_BATCH;

        let first = store
            .claim_session_dir(9, 1, step_id)
            .expect("the first launch claims the session");
        let mut live = descriptor(9, 1, std::process::id());
        live.socket_path = first.join("runtime.sock");
        store.publish(&live).expect("publish descriptor");

        let error = store
            .claim_session_dir(9, 1, step_id)
            .expect_err("a second launch must not share the live session");
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(
            store
                .load_descriptor(&first)
                .expect("descriptor survives")
                .pid,
            live.pid,
            "the refused launch must leave the live session's identity intact"
        );
    }

    #[test]
    fn claim_session_dir_reclaims_a_directory_whose_supervisor_is_gone() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = StepdStore::new(temp.path());
        let step_id = spur_core::step::STEP_BATCH;

        let first = store.claim_session_dir(9, 1, step_id).expect("first claim");
        let mut dead = descriptor(9, 1, 0);
        dead.pid = u32::MAX;
        dead.socket_path = first.join("runtime.sock");
        store.publish(&dead).expect("publish descriptor");
        fs::write(first.join("launch.json"), b"stale").expect("stale launch spec");

        let reclaimed = store
            .claim_session_dir(9, 1, step_id)
            .expect("a session with no live owner is reclaimable");

        assert_eq!(reclaimed, first);
        assert!(
            !reclaimed.join("launch.json").exists(),
            "reclaiming must not leave the previous launch's records behind"
        );
    }

    #[test]
    fn claim_session_dir_refuses_a_session_whose_socket_is_still_served() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = StepdStore::new(temp.path());
        let step_id = spur_core::step::STEP_BATCH;

        // The window a supervisor spends bound but not yet published: nothing
        // names an owner except the socket itself.
        let first = store.claim_session_dir(9, 1, step_id).expect("first claim");
        let _served = std::os::unix::net::UnixListener::bind(first.join(RUNTIME_SOCKET_NAME))
            .expect("bind the session socket");

        let error = store
            .claim_session_dir(9, 1, step_id)
            .expect_err("a served socket must not be unlinked out from under its peer");

        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert!(first.join(RUNTIME_SOCKET_NAME).exists());
    }

    #[test]
    fn a_provisional_descriptor_reads_live_while_its_launcher_runs() {
        let mut provisional = descriptor(9, 1, 0);
        provisional.mark_provisional();

        assert!(matches!(
            stepd_liveness(&provisional),
            Ok(StepdLiveness::Live)
        ));

        // A launcher that is gone leaves nothing holding the session.
        provisional.launcher_pid = u32::MAX;
        assert!(matches!(
            stepd_liveness(&provisional),
            Ok(StepdLiveness::Stale)
        ));
    }

    #[test]
    fn claim_session_dir_refuses_a_session_a_live_launcher_still_holds() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = StepdStore::new(temp.path());
        let step_id = spur_core::step::STEP_BATCH;

        let first = store.claim_session_dir(9, 1, step_id).expect("first claim");
        let mut provisional = descriptor(9, 1, 0);
        provisional.socket_path = first.join(RUNTIME_SOCKET_NAME);
        provisional.mark_provisional();
        store.publish(&provisional).expect("publish provisional");

        let error = store
            .claim_session_dir(9, 1, step_id)
            .expect_err("a launch still in flight owns the session");

        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
    }

    #[test]
    fn claim_session_dir_refuses_a_session_that_already_recorded_an_exit() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = StepdStore::new(temp.path());
        let step_id = spur_core::step::STEP_BATCH;

        store.claim_session_dir(9, 1, step_id).expect("first claim");
        store
            .obligations(9, 1, step_id)
            .append(&StepdObligation::ExitObserved {
                exit_code: 3,
                signal: 0,
                synthesized: false,
            })
            .expect("append exit observed");

        let error = store
            .claim_session_dir(9, 1, step_id)
            .expect_err("a recorded exit must not be grafted onto a new run");
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(
            store.observed_exit(9, 1, step_id).expect("observed exit"),
            Some((3, 0))
        );
    }

    #[test]
    fn claim_session_dir_refuses_a_session_whose_descriptor_it_cannot_read() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = StepdStore::new(temp.path());
        let step_id = spur_core::step::STEP_BATCH;

        let first = store.claim_session_dir(9, 1, step_id).expect("first claim");
        fs::write(first.join(DESCRIPTOR_FILE), b"not json").expect("unreadable descriptor");

        let error = store
            .claim_session_dir(9, 1, step_id)
            .expect_err("an unreadable descriptor still names an owner");
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
    }

    #[test]
    fn a_refused_claim_never_reads_as_a_node_fault() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = StepdStore::new(temp.path());
        let step_id = spur_core::step::STEP_BATCH;

        let session = store.claim_session_dir(9, 1, step_id).expect("first claim");
        let mut live = descriptor(9, 1, std::process::id());
        live.socket_path = session.join("runtime.sock");
        store.publish(&live).expect("publish descriptor");

        let error = store
            .claim_session_dir(9, 1, step_id)
            .expect_err("the duplicate is refused");

        // An errno here is classified as a spool fault and drains the node.
        assert_eq!(
            error.raw_os_error(),
            None,
            "a contended session must not look like a failing disk"
        );
    }

    #[test]
    fn a_contended_session_directory_never_reads_as_a_node_fault() {
        let busy = io::Error::from_raw_os_error(libc::EEXIST);
        assert_eq!(session_conflict_error(busy, 3).raw_os_error(), None);

        let not_empty = io::Error::from_raw_os_error(libc::ENOTEMPTY);
        assert_eq!(session_conflict_error(not_empty, 3).raw_os_error(), None);

        // A real spool fault must keep its errno so the node is condemned.
        let no_space = io::Error::from_raw_os_error(libc::ENOSPC);
        assert_eq!(
            session_conflict_error(no_space, 3).raw_os_error(),
            Some(libc::ENOSPC)
        );
    }

    #[test]
    fn only_a_refused_or_absent_peer_licenses_unlinking_a_socket() {
        assert!(probe_proves_unserved(io::Error::from_raw_os_error(
            libc::ECONNREFUSED
        )));
        assert!(probe_proves_unserved(io::Error::from_raw_os_error(
            libc::ENOENT
        )));

        // Unreachable for some other reason: a live supervisor may still own it.
        for errno in [libc::EACCES, libc::EPERM, libc::EMFILE, libc::ETIMEDOUT] {
            assert!(
                !probe_proves_unserved(io::Error::from_raw_os_error(errno)),
                "errno {errno} does not prove the socket is unserved"
            );
        }
    }

    #[test]
    fn claim_session_dir_separates_attempts_and_steps() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = StepdStore::new(temp.path());

        let batch = store
            .claim_session_dir(9, 1, spur_core::step::STEP_BATCH)
            .expect("batch step");
        let next_attempt = store
            .claim_session_dir(9, 2, spur_core::step::STEP_BATCH)
            .expect("next attempt");
        let numbered = store.claim_session_dir(9, 1, 0).expect("numbered step");

        assert_ne!(batch, next_attempt);
        assert_ne!(batch, numbered);
    }

    #[tokio::test]
    async fn bind_runtime_socket_refuses_a_path_a_live_peer_is_serving() {
        let temp = tempfile::tempdir().expect("tempdir");
        let socket_path = temp.path().join("runtime.sock");
        let _held = bind_runtime_socket(&socket_path).expect("the first bind wins");

        let error = bind_runtime_socket(&socket_path)
            .expect_err("a second supervisor must not take over a served socket");

        assert_eq!(error.kind(), io::ErrorKind::AddrInUse);
    }

    #[tokio::test]
    async fn bind_runtime_socket_replaces_a_socket_nobody_is_serving() {
        let temp = tempfile::tempdir().expect("tempdir");
        let socket_path = temp.path().join("runtime.sock");
        drop(bind_runtime_socket(&socket_path).expect("the first bind wins"));

        bind_runtime_socket(&socket_path).expect("a stale socket file must not wedge a relaunch");
    }

    #[tokio::test]
    async fn rebinding_tolerates_a_socket_already_unlinked_under_it() {
        let temp = tempfile::tempdir().expect("tempdir");
        let socket_path = temp.path().join("runtime.sock");

        // Stands in for a third party unlinking between the failed bind and the
        // probe; a plain retry would have succeeded, so this must not fail.
        rebind_unserved_socket(&socket_path).expect("an absent path must not fail the rebind");
    }

    fn descriptor_for_step(
        job_id: u32,
        run_attempt: u32,
        pid: u32,
        step_id: spur_core::step::StepId,
    ) -> StepdDescriptor {
        StepdDescriptor::new(
            job_id,
            run_attempt,
            step_id,
            pid,
            process_start_ticks(pid).unwrap_or(0),
            PathBuf::from("/run/spur/runtime.sock"),
            PathBuf::from("/sys/fs/cgroup/spur/test"),
        )
    }

    fn write_descriptor(store: &StepdStore, descriptor: &StepdDescriptor) -> PathBuf {
        let session_dir = store.session_dir(
            descriptor.job_id,
            descriptor.run_attempt,
            descriptor.step_id,
        );
        fs::create_dir_all(&session_dir).expect("create session directory");
        fs::write(
            session_dir.join(DESCRIPTOR_FILE),
            serde_json::to_vec(descriptor).expect("serialize descriptor"),
        )
        .expect("write descriptor");
        session_dir
    }

    #[test]
    fn a_session_records_the_container_its_job_runs_in() {
        let mut spec = launch_spec();
        spec.container_rootfs_mode = Some(crate::container::RootfsMode::Overlay);
        spec.container = Some(crate::executor::ContainerLaunchConfig::new(
            crate::container::ContainerConfig {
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
                withheld_socket: None,
                device_plan: None,
            },
            PathBuf::from("/tmp/rootfs"),
        ));
        let mut descriptor = StepdDescriptor::new(
            42,
            1,
            spur_core::step::STEP_BATCH,
            0,
            0,
            PathBuf::new(),
            PathBuf::new(),
        );

        descriptor.record_job_container(&spec);

        assert_eq!(
            descriptor.container_rootfs_mode,
            Some(crate::container::RootfsMode::Overlay)
        );
        assert_eq!(descriptor.container_image, "docker://job-image");
    }

    fn launch_spec() -> StepdLaunchSpec {
        StepdLaunchSpec {
            joins_parent_namespaces: false,
            allocation_holder: false,
            has_pid_namespace: false,
            has_user_namespace: false,
            has_mount_namespace: false,
            resources: super::StepdJobResources::default(),
            job_id: 42,
            step_id: spur_core::step::STEP_BATCH,
            cgroup: Default::default(),
            script: "true".into(),
            work_dir: "/tmp".into(),
            name: "runtime-test".into(),
            user: "spur".into(),
            node: "node-a".into(),
            array_job_id: None,
            array_task_id: None,
            environment: HashMap::new(),
            stdout_path: String::new(),
            stderr_path: String::new(),
            stdin_path: String::new(),
            cpus: 1,
            memory_mb: 0,
            memory_ceiling_mb: 0,
            cpu_ids: Vec::new(),
            open_mode: None,
            uid: nix::unistd::geteuid().as_raw(),
            gid: nix::unistd::getegid().as_raw(),
            partition: "default".into(),
            nodelist: "node-a".into(),
            memlock: StepdMemlock::Inherit,
            io_mode: crate::executor::LaunchIo::File,
            container: None,
            host_device_plan: None,
            container_rootfs_mode: None,
            hooks: spur_core::config::HooksConfig::default(),
            plugstack_path: String::new(),
            controller_addr: String::new(),
            reporting_node: String::new(),
            run_attempt: 1,
            capability: "test-capability".into(),
            allocation_only: false,
            pmix_multi_task: false,
            pmix: None,
            cred_id: String::new(),
            cred_kid: String::new(),
            cred_digest: String::new(),
            pty_step_id: None,
            start_gate_timeout_secs: 0,
        }
    }

    #[test]
    fn start_gate_timeout_defaults_and_caps() {
        use std::time::Duration;
        assert_eq!(start_gate_timeout(0), START_GATE_TIMEOUT);
        assert_eq!(start_gate_timeout(0), Duration::from_secs(120));
        assert_eq!(start_gate_timeout(900), Duration::from_secs(900));
        assert_eq!(start_gate_timeout(6 * 3600), MAX_START_GATE_TIMEOUT);
        assert_eq!(start_gate_timeout(6 * 3600 + 1), MAX_START_GATE_TIMEOUT);
        assert_eq!(start_gate_timeout(u32::MAX), MAX_START_GATE_TIMEOUT);
        assert_eq!(MAX_START_GATE_TIMEOUT, Duration::from_secs(6 * 3600));
    }

    #[test]
    fn a_launch_spec_without_a_gate_timeout_means_the_default() {
        let mut spec = serde_json::to_value(launch_spec()).expect("serialize");
        let field = spec
            .as_object_mut()
            .expect("an object")
            .remove("start_gate_timeout_secs");
        assert!(field.is_some(), "the field is part of the spec");
        let older: StepdLaunchSpec = serde_json::from_value(spec).expect("older spec");
        assert_eq!(older.start_gate_timeout_secs, 0);
        assert_eq!(
            start_gate_timeout(older.start_gate_timeout_secs),
            START_GATE_TIMEOUT
        );
    }

    #[test]
    fn launch_spec_preserves_pmix_multi_task_execution_mode() {
        let mut spec = launch_spec();
        spec.pmix_multi_task = true;
        assert!(spec.into_launch_config().pmix_multi_task);
    }

    // A stepd relaunched from a persisted spec must honor Pty just as the
    // original launch did, or a restart silently drops back to File.
    #[test]
    fn launch_spec_preserves_pty_io_mode() {
        let mut spec = launch_spec();
        spec.io_mode = crate::executor::LaunchIo::Pty;
        assert_eq!(
            spec.into_launch_config().io_mode,
            crate::executor::LaunchIo::Pty
        );
    }

    #[test]
    fn a_relaunched_supervisor_keeps_withholding_rdma() {
        let mut config = launch_spec().into_launch_config();
        config.gated_rdma = vec!["/dev/infiniband/uverbs0".to_string()];
        let spec = StepdLaunchSpec::try_from(&config).expect("valid config");
        let persisted: StepdLaunchSpec =
            serde_json::from_value(serde_json::to_value(&spec).unwrap()).unwrap();
        assert_eq!(
            persisted.into_launch_config().gated_rdma,
            ["/dev/infiniband/uverbs0"]
        );
    }

    #[test]
    fn job_launch_config_round_trip_preserves_pty_io_mode() {
        let mut config = launch_spec().into_launch_config();
        config.io_mode = crate::executor::LaunchIo::Pty;
        let spec = StepdLaunchSpec::try_from(&config).expect("valid config");
        assert_eq!(spec.io_mode, crate::executor::LaunchIo::Pty);
    }

    #[test]
    fn a_pmix_wrapper_in_the_job_spool_is_written() {
        let spec = launch_spec();
        let root = tempfile::tempdir().unwrap();
        let roots = [root.path().to_path_buf()];
        let spool =
            crate::executor::create_job_spool_dir_under(&roots, spec.job_id, spec.uid, spec.gid)
                .unwrap_or_else(|e| panic!("create spool dir: {e}"));
        let wrapper_path = spool.join("wrapper_0_3.sh");

        write_pmix_wrapper(
            &roots,
            &spec,
            &wrapper_path.to_string_lossy(),
            "#!/bin/bash\nexec true\n",
        )
        .expect("a wrapper in the job spool is written");

        assert_eq!(
            std::fs::read_to_string(&wrapper_path).unwrap(),
            "#!/bin/bash\nexec true\n"
        );
    }

    // The path arrives in launch.json, so it is honoured only where a planted
    // name cannot redirect the write.
    #[test]
    fn a_pmix_wrapper_outside_the_job_spool_is_refused() {
        let spec = launch_spec();
        let root = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let wrapper_path = elsewhere.path().join("wrapper_0_3.sh");

        let written = write_pmix_wrapper(
            &[root.path().to_path_buf()],
            &spec,
            &wrapper_path.to_string_lossy(),
            "x",
        );

        assert!(
            written.is_err(),
            "a path outside the job spool must be refused"
        );
        assert!(!wrapper_path.exists());
    }

    fn pmix_spec(step_id: spur_core::step::StepId, ranks: u32, plugin: &str) -> StepdPmix {
        StepdPmix {
            plan: spur_core::mpi::PmixLaunchPlan::local_tasks(
                42,
                step_id,
                ranks,
                0,
                ranks,
                "/tmp/spur-pmix",
                1000,
                1000,
                1,
                0,
                vec![],
            ),
            config: spur_core::config::MpiConfig {
                pmix_plugin: plugin.into(),
                ..spur_core::config::MpiConfig::default()
            },
            user_script_path: "/tmp/.spur_user_42.sh".into(),
            wrapper_path: "/var/spool/spur/job42/wrapper_0_3.sh".into(),
        }
    }

    #[test]
    fn a_supervisor_resolves_the_pmix_plugin_from_its_own_launch_spec() {
        let mut spec = launch_spec();
        spec.job_id = 42;
        spec.step_id = spur_core::step::STEP_BATCH;
        spec.pmix = Some(pmix_spec(
            spur_core::step::STEP_BATCH,
            1,
            "/nonexistent/spur/from-the-spec/spur_mpi_pmix.so",
        ));

        let error = start_supervised_pmix(&mut spec)
            .err()
            .expect("the plugin does not exist");

        assert!(
            error
                .to_string()
                .contains("/nonexistent/spur/from-the-spec/spur_mpi_pmix.so"),
            "the supervisor must look where the launch spec points: {error}"
        );
    }

    #[test]
    fn a_supervisor_refuses_a_pmix_plan_keyed_to_another_step() {
        let mut spec = launch_spec();
        spec.job_id = 42;
        spec.step_id = spur_core::step::STEP_BATCH;
        spec.pmix = Some(pmix_spec(0, 1, "/nonexistent/spur/spur_mpi_pmix.so"));

        let error = start_supervised_pmix(&mut spec)
            .err()
            .expect("the plan names a different step");

        assert!(
            error.to_string().contains("keyed to step 0"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn a_multi_rank_pmix_launch_is_refused_before_a_server_starts_without_its_user_script() {
        let mut spec = launch_spec();
        spec.job_id = 42;
        spec.step_id = spur_core::step::STEP_BATCH;
        let mut pmix = pmix_spec(
            spur_core::step::STEP_BATCH,
            2,
            "/nonexistent/spur/plugin.so",
        );
        pmix.user_script_path.clear();
        spec.pmix = Some(pmix);

        let error = start_supervised_pmix(&mut spec)
            .err()
            .expect("the wrapper has nothing to wrap");

        assert!(
            error.to_string().contains("user script path"),
            "a missing input must be caught before the server starts: {error}"
        );
    }

    // A step's launch script runs a wrapper file by path, so an empty path would
    // fall through to replacing the script and run one rank instead of all.
    #[test]
    fn a_multi_rank_pmix_step_is_refused_before_a_server_starts_without_its_wrapper_path() {
        let mut spec = launch_spec();
        spec.job_id = 42;
        spec.step_id = 3;
        let mut pmix = pmix_spec(3, 2, "/nonexistent/spur/plugin.so");
        pmix.wrapper_path.clear();
        spec.pmix = Some(pmix);

        let error = start_supervised_pmix(&mut spec)
            .err()
            .expect("the agent reserved no wrapper for the supervisor to fill");

        assert!(
            error.to_string().contains("wrapper path"),
            "a missing input must be caught before the server starts: {error}"
        );
    }

    #[test]
    fn a_fan_out_launch_missing_its_pmix_plan_is_refused_rather_than_run_once() {
        let mut spec = launch_spec();
        spec.pmix_multi_task = true;
        spec.pmix = None;

        let error = start_supervised_pmix(&mut spec)
            .err()
            .expect("a fan-out launch cannot run without its plan");

        assert!(
            error.to_string().contains("without its PMIx plan"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn a_launch_without_pmix_starts_no_server_and_leaves_the_script_alone() {
        let mut spec = launch_spec();
        let script = spec.script.clone();

        let server = start_supervised_pmix(&mut spec).expect("no PMIx work to do");

        assert!(
            server.is_none(),
            "a launch without PMIx must host no server"
        );
        assert_eq!(spec.script, script);
    }

    #[test]
    fn launch_spec_persists_the_pmix_plan_for_the_supervisor() {
        let mut spec = launch_spec();
        spec.pmix = Some(StepdPmix {
            plan: spur_core::mpi::PmixLaunchPlan::local_tasks(
                42,
                spur_core::step::STEP_BATCH,
                2,
                0,
                2,
                "/tmp/spur-pmix",
                1000,
                1000,
                1,
                0,
                vec![],
            ),
            config: spur_core::config::MpiConfig {
                plugin_dir: "/opt/spur/lib".into(),
                ..spur_core::config::MpiConfig::default()
            },
            user_script_path: "/tmp/.spur_user_42.sh".into(),
            wrapper_path: "/var/spool/spur/job42/wrapper_0_3.sh".into(),
        });

        let restored: StepdLaunchSpec =
            serde_json::from_slice(&serde_json::to_vec(&spec).expect("encode launch spec"))
                .expect("decode launch spec");

        let pmix = restored
            .pmix
            .expect("the PMIx plan must survive launch.json");
        assert_eq!(pmix.plan.namespace, "spur.42.4294967291");
        assert_eq!(pmix.plan.local_procs.len(), 2);
        assert_eq!(pmix.config.plugin_dir, "/opt/spur/lib");
        assert_eq!(pmix.user_script_path, "/tmp/.spur_user_42.sh");
        assert_eq!(pmix.wrapper_path, "/var/spool/spur/job42/wrapper_0_3.sh");
    }

    #[test]
    fn the_node_epilog_sees_the_pci_addresses_of_the_jobs_nics() {
        let mut spec = launch_spec();
        spec.host_device_plan = Some(spur_devices::inject::HostInjectionPlan {
            env: HashMap::from([
                ("PCIDEVICE_AMD_COM_VNIC".into(), "0000:05:00.1".into()),
                ("NCCL_IB_HCA".into(), "=ionic_2".into()),
                ("ROCR_VISIBLE_DEVICES".into(), "0".into()),
            ]),
            ..Default::default()
        });
        let ctx = node_epilog_context(7, &spec);
        assert_eq!(ctx.script_context, "epilog_slurmd");
        let env = ctx.environment();
        assert_eq!(env["PCIDEVICE_AMD_COM_VNIC"], "0000:05:00.1");
        assert!(!env.contains_key("NCCL_IB_HCA"));
        assert!(!env.contains_key("ROCR_VISIBLE_DEVICES"));
        assert!(node_epilog_context(7, &launch_spec()).device_env.is_empty());
    }

    #[test]
    fn launch_spec_persists_gpu_injection_plan() {
        let mut spec = launch_spec();
        spec.resources.devices.set("gpu", vec![3, 7]);
        spec.host_device_plan = Some(spur_devices::inject::HostInjectionPlan {
            env: HashMap::from([("ROCR_VISIBLE_DEVICES".into(), "3,7".into())]),
            visible_devices: vec!["/dev/dri/renderD128".into()],
            device_paths: vec!["/dev/dri/renderD128".into()],
            gpu_ids: vec![3, 7],
        });
        let restored: StepdLaunchSpec =
            serde_json::from_slice(&serde_json::to_vec(&spec).expect("encode launch spec"))
                .expect("decode launch spec");
        let config = restored.into_launch_config();
        assert_eq!(config.devices.gpus().to_vec(), vec![3, 7]);
        assert_eq!(
            config
                .host_device_plan
                .as_ref()
                .and_then(|plan| plan.env.get("ROCR_VISIBLE_DEVICES")),
            Some(&"3,7".to_string())
        );
        assert_eq!(
            config.host_device_plan.map(|plan| plan.gpu_ids),
            Some(vec![3, 7])
        );
    }

    /// The supervisor applies a step's own limits and its descriptor keeps the
    /// step's GPUs from other steps, so both must cross launch.json intact while
    /// the job's own share stays what the job holds.
    #[test]
    fn a_steps_own_limits_survive_the_launch_spec_beside_its_jobs_share() {
        let mut config = launch_spec().into_launch_config();
        config.devices.set("gpu", vec![3, 5, 7]);
        config.step_limits = crate::step_resources::StepLimits {
            cpus: Some(2),
            memory_mb: Some(512),
            gpus: Some(vec![5]),
            ..Default::default()
        };

        let spec = StepdLaunchSpec::try_from(&config).expect("spec from launch config");
        assert_eq!(spec.resources.devices.gpus().to_vec(), vec![3, 5, 7]);
        assert_eq!(spec.resources.step_limits, config.step_limits);
        let restored: StepdLaunchSpec =
            serde_json::from_slice(&serde_json::to_vec(&spec).expect("encode launch spec"))
                .expect("decode launch spec");
        let restored = restored.into_launch_config();
        assert_eq!(restored.devices.gpus().to_vec(), vec![3, 5, 7]);
        assert_eq!(restored.step_limits, config.step_limits);
    }

    #[test]
    fn job_resources_from_an_older_build_carry_no_step_limits() {
        let mut resources =
            serde_json::to_value(StepdJobResources::default()).expect("encode resources");
        resources
            .as_object_mut()
            .expect("resources encode as an object")
            .remove("step_limits");
        let restored: StepdJobResources =
            serde_json::from_value(resources).expect("decode older resources");
        assert!(restored.step_limits.is_empty());
    }

    // Drives the whole agent -> launch.json -> supervisor boundary: the array
    // identity has to survive it or every task expands to the same filename.
    #[test]
    fn a_supervised_array_task_keeps_the_identity_its_output_name_expands() {
        let mut config = launch_spec().into_launch_config();
        config.array_job_id = Some(100);
        config.array_task_id = Some(3);
        config.stdout_path = "out-%A_%a.out".into();

        let spec = StepdLaunchSpec::try_from(&config).expect("spec from launch config");
        let encoded = serde_json::to_vec(&spec).expect("encode launch spec");
        let restored: StepdLaunchSpec =
            serde_json::from_slice(&encoded).expect("decode launch spec");
        let restored = restored.into_launch_config();

        assert_eq!(
            crate::executor::resolve_output_path(&restored, "/work", &restored.stdout_path),
            "/work/out-100_3.out"
        );
    }

    #[test]
    fn legacy_launch_spec_deserializes_runtime_defaults() {
        let mut serialized = serde_json::to_value(launch_spec()).expect("encode launch spec");
        let fields = serialized
            .as_object_mut()
            .expect("launch spec must encode as an object");
        for field in [
            "step_id",
            "gpu_devices",
            "container",
            "host_device_plan",
            "container_rootfs_mode",
            "hooks",
            "plugstack_path",
            "controller_addr",
            "reporting_node",
            "run_attempt",
            "capability",
            "allocation_only",
            "pmix_multi_task",
            "array_job_id",
            "array_task_id",
        ] {
            fields.remove(field);
        }

        let restored: StepdLaunchSpec =
            serde_json::from_value(serialized).expect("decode legacy launch spec");
        assert_eq!(restored.step_id, spur_core::step::STEP_BATCH);
        assert!(restored.resources.devices.is_empty());
        assert!(restored.container.is_none());
        assert!(restored.host_device_plan.is_none());
        assert!(restored.container_rootfs_mode.is_none());
        assert_eq!(
            serde_json::to_value(&restored.hooks).expect("encode default hooks"),
            serde_json::to_value(spur_core::config::HooksConfig::default())
                .expect("encode expected hooks")
        );
        assert!(restored.plugstack_path.is_empty());
        assert!(restored.controller_addr.is_empty());
        assert!(restored.reporting_node.is_empty());
        assert_eq!(restored.run_attempt, 0);
        assert!(restored.capability.is_empty());
        assert!(restored.array_job_id.is_none());
        assert!(restored.array_task_id.is_none());
        assert!(!restored.allocation_only);
        assert!(!restored.pmix_multi_task);
    }

    #[test]
    fn cleanup_timeout_defaults_when_loading_a_frozen_old_descriptor() {
        let old = r#"{"format_version":1,"job_id":7,"run_attempt":1,"pid":0,"process_start_ticks":0,"socket_path":"/fixture/runtime/7.1.4294967291/runtime.sock","cgroup_path":"/fixture/job_7_1/step_batch"}"#;
        let restored: StepdDescriptor = serde_json::from_str(old).unwrap();
        assert_eq!(restored.cleanup_timeout_secs, 60);
        let configured = StepdDescriptor {
            cleanup_timeout_secs: 120,
            ..restored
        };
        let saved = serde_json::to_string(&configured).unwrap();
        let recovered: StepdDescriptor = serde_json::from_str(&saved).unwrap();
        assert_eq!(recovered.cleanup_timeout_secs, 120);
    }

    #[test]
    fn legacy_descriptor_deserializes_runtime_defaults() {
        let mut serialized =
            serde_json::to_value(descriptor(42, 1, std::process::id())).expect("encode descriptor");
        let fields = serialized
            .as_object_mut()
            .expect("descriptor must encode as an object");
        for field in [
            "step_id",
            "capability",
            "owner",
            "uid",
            "gid",
            "work_dir",
            "stdout_path",
            "stderr_path",
            "container_rootfs_mode",
            "container_image",
        ] {
            fields.remove(field);
        }
        let restored: StepdDescriptor =
            serde_json::from_value(serialized).expect("decode legacy descriptor");
        assert_eq!(restored.step_id, spur_core::step::STEP_BATCH);
        assert!(restored.capability.is_empty());
        assert!(restored.owner.is_empty());
        assert_eq!(restored.uid, 0);
        assert_eq!(restored.gid, 0);
        assert!(restored.work_dir.is_empty());
        assert!(restored.stdout_path.is_empty());
        assert!(restored.stderr_path.is_empty());
        assert_eq!(restored.container_rootfs_mode, None);
        assert!(restored.container_image.is_empty());
    }

    #[test]
    fn reads_own_process_start_time() {
        assert!(process_start_ticks(std::process::id()).is_ok());
    }

    #[tokio::test]
    async fn sigkill_also_kills_the_job_cgroup() {
        let cgroup = tempfile::tempdir().expect("tempdir");
        std::fs::write(cgroup.path().join("cgroup.kill"), b"").expect("seed cgroup.kill");
        let mut command = tokio::process::Command::new("/bin/sh");
        command.arg("-c").arg("trap '' TERM; while :; do :; done");
        command.process_group(0);
        let child = command.spawn().expect("spawn managed job");
        let job = RunningJob::managed(child);
        let session = Stepd::new(job, 83, 1, spur_core::step::STEP_BATCH);
        session
            .adopt_cgroup(Some(cgroup.path().to_path_buf()))
            .await;

        session
            .signal(nix::sys::signal::Signal::SIGTERM as i32)
            .await
            .expect("send SIGTERM");
        assert_eq!(
            std::fs::read(cgroup.path().join("cgroup.kill")).expect("read cgroup.kill"),
            b"",
            "SIGTERM must not trigger cgroup.kill"
        );

        session
            .signal(nix::sys::signal::Signal::SIGKILL as i32)
            .await
            .expect("send SIGKILL");
        assert_eq!(
            std::fs::read(cgroup.path().join("cgroup.kill")).expect("read cgroup.kill"),
            b"1",
            "SIGKILL must escalate through cgroup.kill"
        );
    }

    #[tokio::test]
    async fn a_non_task_signal_reaches_a_pid_only_visible_via_cgroup_procs() {
        // A process outside the job's own process group is reachable only if
        // cgroup.procs is the primary target set for the signals that go to the
        // whole workload.
        let cgroup = tempfile::tempdir().expect("tempdir");
        let mut side_child = tokio::process::Command::new("sleep")
            .arg("30")
            .kill_on_drop(true)
            .spawn()
            .expect("spawn side child");
        let side_pid = side_child.id().expect("side child pid") as i32;
        std::fs::write(cgroup.path().join("cgroup.procs"), side_pid.to_string())
            .expect("seed cgroup.procs");

        let mut command = tokio::process::Command::new("sleep");
        command.arg("30");
        command.process_group(0);
        let child = command.spawn().expect("spawn managed job");
        let job = RunningJob::managed(child);
        let session = Stepd::new(job, 84, 1, spur_core::step::STEP_BATCH);
        session
            .adopt_cgroup(Some(cgroup.path().to_path_buf()))
            .await;

        session
            .signal(nix::sys::signal::Signal::SIGSTOP as i32)
            .await
            .expect("send SIGSTOP");

        let stat = || {
            std::fs::read_to_string(format!("/proc/{side_pid}/stat"))
                .ok()
                .and_then(|stat| stat.rsplit_once(')')?.1.trim_start().chars().next())
        };
        for _ in 0..400 {
            if stat() == Some('T') {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert_eq!(
            stat(),
            Some('T'),
            "a pid only reachable via cgroup.procs must be signaled directly"
        );
        side_child.kill().await.expect("kill side child");
    }

    #[tokio::test]
    async fn a_task_signal_stays_with_the_tracked_process_when_a_cgroup_lists_others() {
        let cgroup = tempfile::tempdir().expect("tempdir");
        let mut side_child = tokio::process::Command::new("sleep")
            .arg("30")
            .kill_on_drop(true)
            .spawn()
            .expect("spawn side child");
        let side_pid = side_child.id().expect("side child pid");
        std::fs::write(cgroup.path().join("cgroup.procs"), side_pid.to_string())
            .expect("seed cgroup.procs");

        let mut command = tokio::process::Command::new("sleep");
        command.arg("30");
        command.process_group(0);
        let job = RunningJob::managed(command.spawn().expect("spawn managed job"));
        let session = Stepd::new(job, 86, 1, 1);
        session
            .adopt_cgroup(Some(cgroup.path().to_path_buf()))
            .await;

        session
            .signal(nix::sys::signal::Signal::SIGTERM as i32)
            .await
            .expect("send SIGTERM");

        let mut job = session.job.lock().await;
        let mut status = None;
        for _ in 0..400 {
            status = job.try_wait().ok().flatten();
            if status.is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let status = status.expect("the tracked process ends");
        assert_eq!(status.1, libc::SIGTERM, "the tracked process got the TERM");
        assert!(
            side_child.try_wait().expect("poll side child").is_none(),
            "a TERM goes to the task alone"
        );
        side_child.kill().await.expect("kill side child");
    }

    #[tokio::test]
    async fn signal_falls_back_to_process_group_when_cgroup_has_no_tracked_pids() {
        // Regression test: cgroup_signal returning Ok(0) (an empty
        // cgroup.procs) must not be mistaken for a delivered signal.
        let cgroup = tempfile::tempdir().expect("tempdir");
        std::fs::write(cgroup.path().join("cgroup.procs"), b"").expect("seed empty cgroup.procs");

        let mut command = tokio::process::Command::new("sleep");
        command.arg("30");
        command.process_group(0);
        let child = command.spawn().expect("spawn managed job");
        let job = RunningJob::managed(child);
        let session = Stepd::new(job, 85, 1, spur_core::step::STEP_BATCH);
        session
            .adopt_cgroup(Some(cgroup.path().to_path_buf()))
            .await;

        session
            .signal(nix::sys::signal::Signal::SIGTERM as i32)
            .await
            .expect("send SIGTERM");

        let mut job = session.job.lock().await;
        let status = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if let Ok(Some(status)) = job.try_wait() {
                    return status;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("job must die via the process-group fallback");
        assert_eq!(status.1, libc::SIGTERM, "must have died from SIGTERM");
    }

    /// A shell with no handler for any signal, standing in for `unshare` /
    /// `nsenter`: it backgrounds a worker that traps TERM (reporting it) and
    /// USR1 (exiting 7), then relays the worker's exit status.
    const LAUNCHER_SCRIPT: &str = "sh -c 'trap \"echo term\" TERM; trap \"exit 7\" USR1; \
         echo ready $$; while :; do sleep 0.05; done' & wait $!; exit $?";
    /// The same worker with nothing in front of it.
    const WORKLOAD_SCRIPT: &str = "trap \"echo term\" TERM; trap \"exit 7\" USR1; \
         echo ready $$; while :; do sleep 0.05; done";

    struct StandIn {
        session: Stepd,
        output: tokio::io::BufReader<tokio::process::ChildStdout>,
        launcher_pid: u32,
    }

    impl StandIn {
        async fn line(&mut self) -> String {
            use tokio::io::AsyncBufReadExt;
            let mut line = String::new();
            self.output
                .read_line(&mut line)
                .await
                .expect("read stand-in output");
            line.trim().to_string()
        }

        async fn finished(&self) -> StepdSnapshot {
            loop {
                self.session.poll_completion().await.expect("poll");
                let snapshot = self.session.snapshot().await;
                if !snapshot.active {
                    return snapshot;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        }
    }

    /// Returns once the worker has installed its handlers, so no signal can
    /// outrun them. A `cgroup` gets a fake `cgroup.procs` listing both processes.
    async fn spawn_stand_in(
        script: &str,
        tracked: crate::executor::TrackedProcess,
        cgroup: Option<&std::path::Path>,
    ) -> StandIn {
        let mut command = tokio::process::Command::new("/bin/sh");
        command
            .arg("-c")
            .arg(script)
            .stdout(std::process::Stdio::piped())
            .process_group(0);
        let mut child = command.spawn().expect("spawn stand-in");
        let launcher_pid = child.id().expect("stand-in pid");
        let output = tokio::io::BufReader::new(child.stdout.take().expect("stand-in stdout"));
        let session = Stepd::new(
            RunningJob::managed(child),
            90,
            1,
            spur_core::step::STEP_BATCH,
        )
        .tracking(tracked);
        let mut stand_in = StandIn {
            session,
            output,
            launcher_pid,
        };
        let ready = stand_in.line().await;
        let worker_pid: u32 = ready
            .strip_prefix("ready ")
            .and_then(|pid| pid.parse().ok())
            .expect("worker announces its pid");
        if let Some(cgroup) = cgroup {
            // Without a launcher the worker is the tracked process itself.
            let mut pids = vec![launcher_pid];
            if worker_pid != launcher_pid {
                pids.push(worker_pid);
            }
            let procs: Vec<String> = pids.iter().map(u32::to_string).collect();
            std::fs::write(cgroup.join("cgroup.procs"), procs.join("\n"))
                .expect("seed cgroup.procs");
            stand_in
                .session
                .adopt_cgroup(Some(cgroup.to_path_buf()))
                .await;
        }
        stand_in
    }

    async fn assert_worker_signaled_but_step_still_running(stand_in: &mut StandIn) {
        assert_eq!(stand_in.line().await, "term", "the worker must see TERM");
        stand_in.session.poll_completion().await.expect("poll");
        assert!(
            stand_in.session.snapshot().await.active,
            "the launcher must survive, so the step is not reported finished"
        );
        assert!(
            std::path::Path::new(&format!("/proc/{}", stand_in.launcher_pid)).exists(),
            "the launcher process must still exist"
        );
    }

    async fn assert_step_completes_with_the_workers_status(stand_in: &StandIn) {
        stand_in
            .session
            .signal(nix::sys::signal::Signal::SIGUSR1 as i32)
            .await
            .expect("send SIGUSR1");
        let snapshot = stand_in.finished().await;
        assert_eq!(snapshot.exit_code, Some(7));
        assert_eq!(snapshot.signal, Some(0));
    }

    #[tokio::test]
    async fn a_signal_reaches_the_worker_behind_a_launcher_not_the_launcher() {
        let mut stand_in = spawn_stand_in(
            LAUNCHER_SCRIPT,
            crate::executor::TrackedProcess::Launcher,
            None,
        )
        .await;

        stand_in
            .session
            .signal(nix::sys::signal::Signal::SIGTERM as i32)
            .await
            .expect("send SIGTERM");

        assert_worker_signaled_but_step_still_running(&mut stand_in).await;
        assert_step_completes_with_the_workers_status(&stand_in).await;
    }

    #[tokio::test]
    async fn a_cgroup_signal_skips_the_launcher_and_reaches_the_worker() {
        let cgroup = tempfile::tempdir().expect("tempdir");
        let mut stand_in = spawn_stand_in(
            LAUNCHER_SCRIPT,
            crate::executor::TrackedProcess::Launcher,
            Some(cgroup.path()),
        )
        .await;

        stand_in
            .session
            .signal(nix::sys::signal::Signal::SIGTERM as i32)
            .await
            .expect("send SIGTERM");

        assert_worker_signaled_but_step_still_running(&mut stand_in).await;
        assert_step_completes_with_the_workers_status(&stand_in).await;
    }

    #[tokio::test]
    async fn teardown_terminates_the_worker_behind_a_launcher_not_the_launcher() {
        let cgroup = tempfile::tempdir().expect("tempdir");
        let mut stand_in = spawn_stand_in(
            LAUNCHER_SCRIPT,
            crate::executor::TrackedProcess::Launcher,
            Some(cgroup.path()),
        )
        .await;

        stand_in.session.begin_teardown(None).await;

        assert_worker_signaled_but_step_still_running(&mut stand_in).await;
        assert_step_completes_with_the_workers_status(&stand_in).await;
    }

    fn session_over(tree: &crate::task_target::tree::Tree) -> Stepd {
        Stepd::new(
            RunningJob::Forked {
                pid: tree.launcher,
                _pidfd: None,
                reaped: false,
            },
            92,
            1,
            1,
        )
        .tracking(crate::executor::TrackedProcess::Launcher)
    }

    #[tokio::test]
    async fn teardown_terms_only_the_task() {
        use crate::task_target::tree::{Shape, Tree};
        let tree = Tree::spawn(Shape::full());
        let (task, grandchild) = (tree.task(), tree.grandchild());
        let cgroup = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            cgroup.path().join("cgroup.procs"),
            format!("{}\n{task}\n{grandchild}\n", tree.launcher),
        )
        .expect("seed cgroup.procs");
        let session = session_over(&tree);
        session
            .adopt_cgroup(Some(cgroup.path().to_path_buf()))
            .await;

        session.begin_teardown(None).await;

        tree.wait_for(task, libc::SIGTERM, 1);
        tree.settle(grandchild);
        tree.settle(tree.launcher);
        assert_eq!(tree.count(grandchild, libc::SIGTERM), 0);
        assert_eq!(tree.count(tree.launcher, libc::SIGTERM), 0);
        assert_eq!(tree.count(task, libc::SIGTERM), 1);
    }

    fn workload_session_over(
        tree: &crate::task_target::tree::Tree,
        step_id: spur_core::step::StepId,
    ) -> Stepd {
        Stepd::new(
            RunningJob::Forked {
                pid: tree.launcher,
                _pidfd: None,
                reaped: false,
            },
            93,
            1,
            step_id,
        )
    }

    #[tokio::test]
    async fn an_explicit_signal_to_the_batch_step_reaches_its_children() {
        use crate::task_target::tree::{Shape, Tree};
        let tree = Tree::spawn(Shape::full());
        let (task, grandchild) = (tree.task(), tree.grandchild());
        let session = workload_session_over(&tree, spur_core::step::STEP_BATCH);

        session.signal(libc::SIGUSR1).await.expect("signal");

        tree.wait_for(tree.launcher, libc::SIGUSR1, 1);
        tree.wait_for(task, libc::SIGUSR1, 1);
        tree.wait_for(grandchild, libc::SIGUSR1, 1);
    }

    #[tokio::test]
    async fn an_explicit_signal_to_a_numbered_step_reaches_only_its_task() {
        use crate::task_target::tree::{Shape, Tree};
        let tree = Tree::spawn(Shape::full());
        let (task, grandchild) = (tree.task(), tree.grandchild());
        let session = workload_session_over(&tree, 1);

        session.signal(libc::SIGUSR1).await.expect("signal");

        tree.wait_for(tree.launcher, libc::SIGUSR1, 1);
        tree.settle(task);
        tree.settle(grandchild);
        assert_eq!(tree.count(task, libc::SIGUSR1), 0);
        assert_eq!(tree.count(grandchild, libc::SIGUSR1), 0);
    }

    #[tokio::test]
    async fn a_stop_still_terms_only_the_batch_script() {
        use crate::task_target::tree::{Shape, Tree};
        let tree = Tree::spawn(Shape::full());
        let (task, grandchild) = (tree.task(), tree.grandchild());
        let session = workload_session_over(&tree, spur_core::step::STEP_BATCH);

        session.begin_teardown(None).await;

        tree.wait_for(tree.launcher, libc::SIGTERM, 1);
        tree.settle(task);
        tree.settle(grandchild);
        assert_eq!(tree.count(task, libc::SIGTERM), 0);
        assert_eq!(tree.count(grandchild, libc::SIGTERM), 0);
    }

    #[tokio::test]
    async fn a_signal_for_a_task_that_already_exited_is_a_no_op() {
        use crate::task_target::tree::{Shape, Tree};
        let straggler = Tree::spawn(Shape::full().without_grandchild());
        let cgroup = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            cgroup.path().join("cgroup.procs"),
            format!("{}\n", straggler.launcher),
        )
        .expect("seed cgroup.procs");
        let mut command = tokio::process::Command::new("/bin/true");
        command.process_group(0);
        let session = Stepd::new(
            RunningJob::managed(command.spawn().expect("spawn the task")),
            94,
            1,
            1,
        );
        session
            .adopt_cgroup(Some(cgroup.path().to_path_buf()))
            .await;
        wait_until_finished(&session).await;

        session.signal(libc::SIGUSR1).await.expect("signal");

        straggler.settle(straggler.launcher);
        assert_eq!(straggler.count(straggler.launcher, libc::SIGUSR1), 0);
    }

    #[tokio::test]
    async fn a_signal_sent_before_the_launcher_forks_reaches_the_task() {
        use crate::task_target::tree::{Shape, Tree};
        let tree = Tree::spawn(Shape::full().without_grandchild().gated());
        let session = session_over(&tree);

        // The first poll of the signal finds no task and yields, so the launcher
        // forks only after the signal is waiting for it.
        let (sent, ()) = tokio::join!(session.signal(libc::SIGUSR1), async {
            tree.release();
        });

        sent.expect("signal");
        let task = tree.task();
        tree.wait_for(task, libc::SIGUSR1, 1);
        tree.settle(task);
        tree.settle(tree.launcher);
        assert_eq!(tree.count(task, libc::SIGUSR1), 1);
        assert_eq!(tree.count(tree.launcher, libc::SIGUSR1), 0);
    }

    #[tokio::test]
    async fn a_task_that_cannot_be_signalled_is_rejected_not_hung() {
        use crate::task_target::tree::{Shape, Tree};
        let tree = Tree::spawn(Shape::full());
        let session = session_over(&tree);
        *session.task.lock().await = Some(TaskResolution::Found(
            crate::task_target::TaskTarget::unsignalable(tree.task()),
        ));
        let (server_stream, client_stream) = UnixStream::pair().expect("socket pair");
        let server = tokio::spawn(async move { serve_control(server_stream, &session).await });
        let (reader, mut writer) = client_stream.into_split();
        send(
            &mut writer,
            StepdRequest::SignalAllocation {
                signal: libc::SIGUSR1,
            },
        )
        .await;
        drop(writer);

        let mut line = String::new();
        BufReader::new(reader)
            .read_line(&mut line)
            .await
            .expect("read response");
        assert!(
            matches!(
                serde_json::from_str::<StepdResponse>(&line).expect("decode"),
                StepdResponse::Rejected { .. }
            ),
            "{line}"
        );
        server.await.expect("server task").expect("serve control");
    }

    #[tokio::test]
    async fn a_task_not_found_yet_is_resolved_by_the_next_signal() {
        use crate::task_target::tree::{Shape, Tree};
        let tree = Tree::spawn(Shape::full().gated());
        let session = session_over(&tree).with_task_budget(std::time::Duration::ZERO);

        session.signal(libc::SIGUSR1).await.expect("early signal");
        tree.settle(tree.launcher);
        assert_eq!(tree.count(tree.launcher, libc::SIGUSR1), 0);

        tree.release();
        let task = tree.task();
        let grandchild = tree.grandchild();
        session.signal(libc::SIGUSR1).await.expect("later signal");

        tree.wait_for(task, libc::SIGUSR1, 1);
        tree.settle(grandchild);
        tree.settle(tree.launcher);
        assert_eq!(tree.count(grandchild, libc::SIGUSR1), 0);
        assert_eq!(tree.count(tree.launcher, libc::SIGUSR1), 0);
    }

    #[tokio::test]
    async fn teardown_without_a_cgroup_terminates_the_worker_not_the_launcher() {
        let mut stand_in = spawn_stand_in(
            LAUNCHER_SCRIPT,
            crate::executor::TrackedProcess::Launcher,
            None,
        )
        .await;

        stand_in.session.begin_teardown(None).await;

        assert_worker_signaled_but_step_still_running(&mut stand_in).await;
        assert_step_completes_with_the_workers_status(&stand_in).await;
    }

    /// A step with no cgroup whose task starts a long-lived child and prints its
    /// pid on a `child` line.
    struct LeftoverStep {
        session: Stepd,
        group: i32,
        child: i32,
        _output: tokio::io::BufReader<tokio::process::ChildStdout>,
    }

    impl Drop for LeftoverStep {
        fn drop(&mut self) {
            unsafe {
                libc::killpg(self.group, libc::SIGKILL);
                libc::kill(self.child, libc::SIGKILL);
            }
        }
    }

    const CHILD_AND_WAIT: &str = "sleep 300 & echo child $!; wait";
    const CHILD_AND_EXIT: &str = "sleep 300 & echo child $!";
    const LAUNCHED_CHILD_AND_WAIT: &str =
        "sh -c 'sleep 300 & echo child $!; wait' & wait $!; exit $?";

    async fn spawn_leftover_step(
        script: &str,
        tracked: crate::executor::TrackedProcess,
        step_id: spur_core::step::StepId,
    ) -> LeftoverStep {
        use tokio::io::AsyncBufReadExt;
        let mut command = tokio::process::Command::new("/bin/sh");
        command
            .arg("-c")
            .arg(script)
            .stdout(std::process::Stdio::piped())
            .process_group(0);
        let mut child = command.spawn().expect("spawn the step");
        let mut output = tokio::io::BufReader::new(child.stdout.take().expect("stdout"));
        let group = child.id().expect("step pid") as i32;
        let session = Stepd::new(RunningJob::managed(child), 91, 1, step_id).tracking(tracked);
        let mut line = String::new();
        output.read_line(&mut line).await.expect("read child pid");
        let child = line
            .trim()
            .strip_prefix("child ")
            .and_then(|pid| pid.parse().ok())
            .expect("the step announces its child");
        LeftoverStep {
            session,
            group,
            child,
            _output: output,
        }
    }

    fn is_running(pid: i32) -> bool {
        let state = std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|stat| stat.rsplit_once(')')?.1.trim_start().chars().next());
        !matches!(state, None | Some('Z' | 'X'))
    }

    /// Waits for a kill that is already queued to take effect.
    async fn is_gone(pid: i32) -> bool {
        for _ in 0..2000 {
            if !is_running(pid) {
                return true;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        false
    }

    /// Gives a wrongly queued kill time to land before checking.
    async fn is_still_running(pid: i32) -> bool {
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        is_running(pid)
    }

    async fn wait_until_finished(session: &Stepd) {
        loop {
            session.poll_completion().await.expect("poll");
            if !session.snapshot().await.active {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn a_step_without_a_cgroup_leaves_no_process_behind() {
        let step =
            spawn_leftover_step(CHILD_AND_WAIT, crate::executor::TrackedProcess::Workload, 1).await;
        step.session.begin_teardown(None).await;
        wait_until_finished(&step.session).await;

        step.session.kill_leftovers();

        assert!(is_gone(step.child).await, "the task's child outlived it");
    }

    #[tokio::test]
    async fn a_step_without_a_cgroup_whose_task_ends_on_its_own_leaves_no_process_behind() {
        let step =
            spawn_leftover_step(CHILD_AND_EXIT, crate::executor::TrackedProcess::Workload, 1).await;
        wait_until_finished(&step.session).await;

        step.session.kill_leftovers();

        assert!(is_gone(step.child).await, "the task's child outlived it");
    }

    #[tokio::test]
    async fn a_launched_step_without_a_cgroup_leaves_no_process_behind() {
        let step = spawn_leftover_step(
            LAUNCHED_CHILD_AND_WAIT,
            crate::executor::TrackedProcess::Launcher,
            1,
        )
        .await;
        step.session.begin_teardown(None).await;
        wait_until_finished(&step.session).await;

        step.session.kill_leftovers();

        assert!(is_gone(step.child).await, "the task's child outlived it");
    }

    #[tokio::test]
    async fn teardown_without_a_cgroup_spares_a_sibling_steps_processes() {
        let step =
            spawn_leftover_step(CHILD_AND_EXIT, crate::executor::TrackedProcess::Workload, 1).await;
        let sibling =
            spawn_leftover_step(CHILD_AND_WAIT, crate::executor::TrackedProcess::Workload, 2).await;
        let sibling_pid = sibling.group;
        wait_until_finished(&step.session).await;

        step.session.kill_leftovers();

        assert!(is_gone(step.child).await, "the step's own child must go");
        assert!(
            is_still_running(sibling.child).await,
            "a sibling step's child must stay"
        );
        assert!(
            std::path::Path::new(&format!("/proc/{sibling_pid}")).exists(),
            "a sibling step's task must stay"
        );
    }

    #[tokio::test]
    async fn a_task_still_running_leaves_the_rest_of_its_group_alone() {
        let step =
            spawn_leftover_step(CHILD_AND_WAIT, crate::executor::TrackedProcess::Workload, 1).await;

        step.session.kill_leftovers();

        assert!(is_still_running(step.child).await, "nothing ended yet");
    }

    #[tokio::test]
    async fn sigkill_reaches_the_leftovers_of_a_step_whose_task_was_reaped() {
        let step =
            spawn_leftover_step(CHILD_AND_EXIT, crate::executor::TrackedProcess::Workload, 1).await;
        wait_until_finished(&step.session).await;

        step.session.signal(libc::SIGKILL).await.expect("signal");

        assert!(is_gone(step.child).await, "the task's child outlived it");
    }

    #[tokio::test]
    async fn the_reap_waits_for_the_capture_of_an_exited_leader() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        let mut command = tokio::process::Command::new("/bin/sh");
        command
            .arg("-c")
            .arg("sleep 300 & echo child $!; read release")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .process_group(0);
        let mut child = command.spawn().expect("spawn the step");
        let group = child.id().expect("step pid") as i32;
        let mut stdin = child.stdin.take().expect("stdin");
        let mut output = tokio::io::BufReader::new(child.stdout.take().expect("stdout"));
        let session = Stepd::new(RunningJob::managed(child), 95, 1, 1);
        let mut line = String::new();
        output.read_line(&mut line).await.expect("read child pid");
        let grandchild: i32 = line
            .trim()
            .strip_prefix("child ")
            .and_then(|pid| pid.parse().ok())
            .expect("the step announces its child");
        let _cleanup = KillOnDrop(group, grandchild);

        let mut job = session.job.lock().await;
        assert!(
            session
                .reap_if_exited(&mut job)
                .await
                .expect("gate")
                .is_none(),
            "a running leader is not finished"
        );
        assert!(is_running(group), "the gate must not reap a running leader");

        stdin.write_all(b"\n").await.expect("release the leader");
        for _ in 0..2000 {
            if matches!(job.peek_exit(), crate::executor::ExitPeek::Exited(_)) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(
            matches!(job.peek_exit(), crate::executor::ExitPeek::Exited(_)),
            "the leader exits once released"
        );
        assert!(session.leftovers.lock().expect("lock").is_none());

        let status = session.reap_if_exited(&mut job).await.expect("gate");
        drop(job);

        assert!(status.is_some(), "the exited leader is reaped");
        session.kill_leftovers();
        assert!(
            is_gone(grandchild).await,
            "the group was captured before the leader was reaped"
        );
    }

    struct KillOnDrop(i32, i32);

    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            unsafe {
                libc::killpg(self.0, libc::SIGKILL);
                libc::kill(self.1, libc::SIGKILL);
            }
        }
    }

    #[tokio::test]
    async fn a_step_with_a_cgroup_leaves_its_processes_to_the_cgroup_reap() {
        let cgroup = tempfile::tempdir().expect("tempdir");
        let step =
            spawn_leftover_step(CHILD_AND_EXIT, crate::executor::TrackedProcess::Workload, 1).await;
        std::fs::write(cgroup.path().join("cgroup.procs"), "").expect("seed cgroup.procs");
        step.session
            .adopt_cgroup(Some(cgroup.path().to_path_buf()))
            .await;
        wait_until_finished(&step.session).await;

        step.session.kill_leftovers();

        assert!(
            is_still_running(step.child).await,
            "only the cgroup reap ends it"
        );
    }

    #[tokio::test]
    async fn sigkill_still_ends_the_launcher_and_the_worker() {
        use tokio::io::AsyncBufReadExt;
        for with_cgroup in [false, true] {
            let cgroup = tempfile::tempdir().expect("tempdir");
            let mut stand_in = spawn_stand_in(
                LAUNCHER_SCRIPT,
                crate::executor::TrackedProcess::Launcher,
                with_cgroup.then(|| cgroup.path()),
            )
            .await;

            stand_in
                .session
                .signal(nix::sys::signal::Signal::SIGKILL as i32)
                .await
                .expect("send SIGKILL");

            let snapshot = stand_in.finished().await;
            assert_eq!(
                snapshot.signal,
                Some(libc::SIGKILL),
                "cgroup: {with_cgroup}"
            );
            // Every holder of the output pipe has gone once it reads EOF.
            let mut rest = String::new();
            let read = stand_in
                .output
                .read_line(&mut rest)
                .await
                .expect("read to EOF");
            assert_eq!(
                read, 0,
                "the worker outlived SIGKILL (cgroup: {with_cgroup})"
            );
        }
    }

    /// What util-linux `nsenter` does once it has forked: wait for the child
    /// with `WUNTRACED`, stop itself when the child stops, and continue the
    /// child once it has been continued itself. Forked rather than spawned so
    /// it can be written with async-signal-safe calls only; the child runs
    /// `worker` under `sh` with its stdout on the returned pipe.
    struct NsenterStandIn {
        launcher: i32,
        worker: i32,
        output: std::io::BufReader<std::fs::File>,
        settled: bool,
    }

    impl NsenterStandIn {
        fn spawn(worker: &str) -> Self {
            use std::os::fd::FromRawFd;
            let sh = std::ffi::CString::new("/bin/sh").expect("program");
            let dash_c = std::ffi::CString::new("-c").expect("flag");
            let script = std::ffi::CString::new(worker).expect("script");
            let argv = [
                sh.as_ptr(),
                dash_c.as_ptr(),
                script.as_ptr(),
                std::ptr::null(),
            ];
            let mut fds = [0 as libc::c_int; 2];
            // Close-on-exec keeps the write end out of the worker's exec; dup2 onto
            // stdout clears the flag for the one copy the worker needs.
            assert_eq!(
                unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) },
                0,
                "pipe"
            );
            match unsafe { libc::fork() } {
                -1 => {
                    unsafe {
                        libc::close(fds[0]);
                        libc::close(fds[1]);
                    }
                    panic!("fork the stand-in launcher")
                }
                0 => unsafe {
                    // Handlers inherited from other tests would survive a fork
                    // that does not exec.
                    for sig in [libc::SIGTERM, libc::SIGUSR1, libc::SIGCONT, libc::SIGCHLD] {
                        libc::signal(sig, libc::SIG_DFL);
                    }
                    let child = libc::fork();
                    if child == 0 {
                        libc::dup2(fds[1], libc::STDOUT_FILENO);
                        libc::execv(sh.as_ptr(), argv.as_ptr());
                        libc::_exit(127);
                    }
                    loop {
                        let mut status = 0;
                        if libc::waitpid(child, &mut status, libc::WUNTRACED) < 0 {
                            libc::_exit(1);
                        }
                        if libc::WIFSTOPPED(status) {
                            libc::raise(libc::SIGSTOP);
                            libc::kill(child, libc::SIGCONT);
                            continue;
                        }
                        if libc::WIFEXITED(status) {
                            libc::_exit(libc::WEXITSTATUS(status));
                        }
                        libc::_exit(128 + libc::WTERMSIG(status));
                    }
                },
                launcher => {
                    unsafe { libc::close(fds[1]) };
                    let reader = unsafe { std::fs::File::from_raw_fd(fds[0]) };
                    let mut stand_in = Self {
                        launcher,
                        worker: 0,
                        output: std::io::BufReader::new(reader),
                        settled: false,
                    };
                    stand_in.worker = stand_in
                        .line()
                        .strip_prefix("ready ")
                        .and_then(|pid| pid.parse().ok())
                        .expect("worker announces its pid");
                    stand_in
                }
            }
        }

        fn line(&mut self) -> String {
            use std::io::BufRead;
            let mut line = String::new();
            self.output
                .read_line(&mut line)
                .expect("read worker output");
            line.trim().to_string()
        }

        /// The launcher is this process's child, so its stop can be awaited
        /// without consuming it and without a timeout.
        fn await_launcher_stopped(&self) {
            use nix::sys::wait::{waitid, Id, WaitPidFlag, WaitStatus};
            let pid = nix::unistd::Pid::from_raw(self.launcher);
            let status = waitid(Id::Pid(pid), WaitPidFlag::WSTOPPED | WaitPidFlag::WNOWAIT)
                .expect("wait for the launcher to stop");
            assert!(matches!(status, WaitStatus::Stopped(..)), "{status:?}");
        }

        fn launcher_state(&self) -> char {
            let stat = std::fs::read_to_string(format!("/proc/{}/stat", self.launcher))
                .expect("read launcher stat");
            // The state follows the parenthesised command name.
            let after_comm = stat.rsplit(')').next().expect("stat has a command name");
            after_comm.trim_start().chars().next().expect("state field")
        }
    }

    impl Drop for NsenterStandIn {
        fn drop(&mut self) {
            // The worker's pid is still 0 when spawn failed before it announced
            // itself, and a pid of 0 or less would signal a whole process group.
            if self.settled || self.launcher <= 0 {
                return;
            }
            unsafe {
                if self.worker > 0 {
                    libc::kill(self.worker, libc::SIGKILL);
                }
                libc::kill(self.launcher, libc::SIGKILL);
                libc::waitpid(self.launcher, std::ptr::null_mut(), 0);
            }
        }
    }

    #[tokio::test]
    async fn suspend_and_resume_through_a_launcher_that_mirrors_stops_leave_the_step_running() {
        use nix::sys::signal::Signal;
        // With the task already resolved, STOP and CONT must still take the
        // whole-workload path.
        for (with_cgroup, task_cached) in
            [(false, false), (true, false), (false, true), (true, true)]
        {
            let cgroup = tempfile::tempdir().expect("tempdir");
            // No `sleep` in the loop: a stop that lands while the shell is starting
            // one leaves the shell unable to stop, and this test waits for that.
            let mut stand_in =
                NsenterStandIn::spawn("trap \"exit 7\" USR1; echo ready $$; while :; do :; done");
            let session = Stepd::new(
                RunningJob::Forked {
                    pid: stand_in.launcher,
                    _pidfd: None,
                    reaped: false,
                },
                91,
                1,
                spur_core::step::STEP_BATCH,
            )
            .tracking(crate::executor::TrackedProcess::Launcher);
            if task_cached {
                let mut cached = session.task.lock().await;
                assert!(session.resolve_into(&mut cached).await.is_none());
                assert!(cached.is_some(), "the task is resolved");
            }
            if with_cgroup {
                std::fs::write(
                    cgroup.path().join("cgroup.procs"),
                    format!("{}\n{}\n", stand_in.launcher, stand_in.worker),
                )
                .expect("seed cgroup.procs");
                session
                    .adopt_cgroup(Some(cgroup.path().to_path_buf()))
                    .await;
            }

            session
                .signal(Signal::SIGSTOP as i32)
                .await
                .expect("suspend");
            stand_in.await_launcher_stopped();
            session
                .signal(Signal::SIGCONT as i32)
                .await
                .expect("resume");

            // Delivery of the resume is synchronous, so a launcher that was
            // not sent it is still stopped here.
            assert_ne!(
                stand_in.launcher_state(),
                'T',
                "the launcher must be resumed or it never resumes its child (cgroup: {with_cgroup}, task cached: {task_cached})"
            );
            session
                .signal(Signal::SIGUSR1 as i32)
                .await
                .expect("send SIGUSR1");
            // Completes only if the resumed launcher reaps the worker.
            let mut snapshot = session.snapshot().await;
            for _ in 0..1_000 {
                if !snapshot.active {
                    break;
                }
                session.poll_completion().await.expect("poll");
                snapshot = session.snapshot().await;
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            assert!(
                !snapshot.active,
                "the resumed launcher never reaped the worker"
            );
            stand_in.settled = true;
            assert_eq!(snapshot.exit_code, Some(7));
            assert_eq!(snapshot.signal, Some(0));
        }
    }

    #[tokio::test]
    async fn a_signal_reaches_a_tracked_workload_itself() {
        let mut stand_in = spawn_stand_in(
            WORKLOAD_SCRIPT,
            crate::executor::TrackedProcess::Workload,
            None,
        )
        .await;

        stand_in
            .session
            .signal(nix::sys::signal::Signal::SIGTERM as i32)
            .await
            .expect("send SIGTERM");

        assert_eq!(stand_in.line().await, "term");
        stand_in.session.poll_completion().await.expect("poll");
        assert!(stand_in.session.snapshot().await.active);
        assert_step_completes_with_the_workers_status(&stand_in).await;
    }

    #[tokio::test]
    async fn a_tracked_workload_with_a_cgroup_is_signaled_itself() {
        let cgroup = tempfile::tempdir().expect("tempdir");
        let mut stand_in = spawn_stand_in(
            WORKLOAD_SCRIPT,
            crate::executor::TrackedProcess::Workload,
            Some(cgroup.path()),
        )
        .await;

        stand_in.session.begin_teardown(None).await;

        assert_eq!(stand_in.line().await, "term");
        assert_step_completes_with_the_workers_status(&stand_in).await;
    }

    #[tokio::test]
    async fn allocation_only_signals_preserve_session_liveness() {
        let session = Stepd::new(
            RunningJob::AllocationOnly,
            82,
            1,
            spur_core::step::STEP_BATCH,
        );
        for signal in [
            nix::sys::signal::Signal::SIGSTOP,
            nix::sys::signal::Signal::SIGCONT,
            nix::sys::signal::Signal::SIGTERM,
        ] {
            session
                .signal(signal as i32)
                .await
                .expect("signal allocation-only stepd");
            assert!(
                session.snapshot().await.active,
                "{signal:?} must not end session"
            );
        }
    }

    // A supervisor killed while the agent was down records no exit, so without
    // a synthetic one nothing ever reports the job and it holds its allocation.
    #[test]
    fn a_lost_job_supervisor_gets_an_exit_the_completion_replay_reports() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = StepdStore::new(temp.path());
        let lost = descriptor(43, 1, 999_999);
        write_descriptor(&store, &lost);

        let discovered = store.discover_live().expect("discover live sessions");
        assert_eq!(
            discovered.stale,
            vec![lost.clone()],
            "fixture must be stale"
        );
        assert!(
            store
                .record_lost_supervisor_exit(&lost)
                .expect("record the lost supervisor's exit"),
            "a job-level session with no recorded exit must gain one"
        );

        let pending = store
            .discover_unacknowledged_completions()
            .expect("discover unacknowledged completions");
        let reported: Vec<_> = pending
            .iter()
            .map(|c| (c.job_id, c.run_attempt, c.step_id, c.exit_code, c.signal))
            .collect();
        assert_eq!(
            reported,
            vec![(
                43,
                1,
                spur_core::step::STEP_BATCH,
                0,
                nix::sys::signal::Signal::SIGKILL as i32
            )],
            "the ordinary completion replay must pick the loss up"
        );
    }

    #[test]
    fn a_lost_supervisor_that_recorded_a_launch_failure_is_not_a_kill() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = StepdStore::new(temp.path());
        let lost = descriptor(44, 1, 999_999);
        let session_dir = write_descriptor(&store, &lost);
        fs::write(
            session_dir.join(FAILURE_FILE),
            b"open stdout: permission denied",
        )
        .expect("write failure file");

        assert!(store
            .record_lost_supervisor_exit(&lost)
            .expect("record the lost supervisor's exit"));
        assert_eq!(
            store
                .observed_exit(44, 1, spur_core::step::STEP_BATCH)
                .expect("read observed exit"),
            Some((1, 0))
        );
        assert!(store
            .observed_exit_was_synthesized(44, 1, spur_core::step::STEP_BATCH)
            .expect("read synthesized flag"));
    }

    // The headline of supervised execution is that a job survives an agent
    // restart; reporting a live supervisor as lost would turn that into a kill.
    #[test]
    fn a_surviving_supervisor_is_never_recorded_as_lost() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = StepdStore::new(temp.path());
        let survived = descriptor(42, 3, std::process::id());
        write_descriptor(&store, &survived);

        let discovered = store.discover_live().expect("discover live sessions");
        assert_eq!(
            discovered.live,
            vec![survived.clone()],
            "fixture must be live"
        );
        assert!(
            !store
                .record_lost_supervisor_exit(&survived)
                .expect("classify the surviving supervisor"),
            "a supervisor still running must not be given an exit"
        );
        assert!(
            store
                .observed_exit(42, 3, spur_core::step::STEP_BATCH)
                .expect("read observed exit")
                .is_none(),
            "nothing may be recorded against a live session"
        );
        assert!(
            store
                .discover_unacknowledged_completions()
                .expect("discover unacknowledged completions")
                .is_empty(),
            "a live session must never reach the completion replay"
        );
    }

    #[test]
    fn a_lost_numbered_step_is_left_to_its_own_reporting() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = StepdStore::new(temp.path());
        let step = descriptor_for_step(44, 1, 999_999, 0);
        write_descriptor(&store, &step);

        assert!(
            !store
                .record_lost_supervisor_exit(&step)
                .expect("classify the lost step"),
            "a numbered step's loss is that step's failure, not the job's"
        );
        assert!(store
            .discover_unacknowledged_completions()
            .expect("discover unacknowledged completions")
            .is_empty());
    }

    #[test]
    fn a_session_that_recorded_its_own_exit_is_not_given_a_synthetic_one() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = StepdStore::new(temp.path());
        let settled = descriptor(45, 1, 999_999);
        write_descriptor(&store, &settled);
        store
            .obligations(45, 1, spur_core::step::STEP_BATCH)
            .append(&StepdObligation::ExitObserved {
                exit_code: 7,
                signal: 0,
                synthesized: false,
            })
            .expect("record the real exit");

        assert!(
            !store
                .record_lost_supervisor_exit(&settled)
                .expect("classify the settled session"),
            "a recorded exit is the real outcome and must stand"
        );
        assert_eq!(
            store
                .observed_exit(45, 1, spur_core::step::STEP_BATCH)
                .expect("read observed exit"),
            Some((7, 0)),
            "the workload's own exit must not be overwritten"
        );
    }

    #[test]
    fn discovers_only_live_identity_matched_sessions() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = StepdStore::new(temp.path());
        let pid = std::process::id();
        let live = descriptor(42, 3, pid);
        write_descriptor(&store, &live);
        let stale = descriptor(43, 1, 999_999);
        write_descriptor(&store, &stale);

        let discovered = store.discover_live().expect("discover live sessions");
        assert_eq!(discovered.live, vec![live]);
        assert_eq!(discovered.stale, vec![stale]);
        assert!(discovered.rejected.is_empty());
    }

    #[test]
    fn rejects_descriptor_with_mismatched_directory_identity() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = StepdStore::new(temp.path());
        let mismatched = descriptor(42, 3, std::process::id());
        let session_dir = store.session_dir(99, 1, spur_core::step::STEP_BATCH);
        fs::create_dir_all(&session_dir).expect("create session directory");
        fs::write(
            session_dir.join(DESCRIPTOR_FILE),
            serde_json::to_vec(&mismatched).expect("serialize descriptor"),
        )
        .expect("write descriptor");

        let discovered = store.discover_live().expect("discover live sessions");
        assert!(discovered.live.is_empty());
        assert!(discovered.stale.is_empty());
        assert_eq!(discovered.rejected.len(), 1);
    }

    #[test]
    fn publish_writes_a_private_reconnectable_descriptor() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = StepdStore::new(temp.path());
        let descriptor = descriptor(7, 2, std::process::id());
        store.publish(&descriptor).expect("publish descriptor");

        let session_dir = store.session_dir(7, 2, spur_core::step::STEP_BATCH);
        let loaded = store
            .load_descriptor(&session_dir)
            .expect("load published descriptor");
        assert_eq!(loaded, descriptor);
    }

    #[test]
    fn create_private_dir_all_creates_missing_parents() {
        let temp = tempfile::tempdir().expect("tempdir");
        let nested = temp.path().join("a/b/c");

        create_private_dir_all(&nested).expect("create nested private dir");

        assert!(nested.is_dir());
        assert!(
            create_private_dir_all(&nested).is_ok(),
            "must be idempotent"
        );
    }

    #[test]
    fn create_private_dir_all_tolerates_a_shared_loosely_permissioned_parent() {
        // spurd's stepd_state_dir defaults to spurctld's own state_dir when
        // unset, so the parent is legitimately owned/created by a different
        // component — only the leaf directory this call creates is spurd's
        // exclusive turf and needs to be private.
        use std::os::unix::fs::PermissionsExt;

        let shared_parent = tempfile::tempdir().expect("tempdir");
        std::fs::set_permissions(shared_parent.path(), std::fs::Permissions::from_mode(0o755))
            .expect("loosen shared parent permissions");
        let exclusive_leaf = shared_parent.path().join("runtime");

        create_private_dir_all(&exclusive_leaf).expect("create private leaf under shared parent");

        assert!(exclusive_leaf.is_dir());
        let leaf_mode = std::fs::metadata(&exclusive_leaf)
            .expect("leaf metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(leaf_mode, 0o700);
    }

    #[test]
    fn create_private_dir_all_rejects_a_preexisting_dir_with_loose_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().expect("tempdir");
        let loose = temp.path().join("loose");
        std::fs::create_dir(&loose).expect("seed pre-existing dir");
        std::fs::set_permissions(&loose, std::fs::Permissions::from_mode(0o755))
            .expect("loosen permissions");

        let error = create_private_dir_all(&loose)
            .expect_err("a world-readable pre-existing directory must not be silently trusted");
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn prepares_a_missing_configured_state_directory() {
        let temp = tempfile::tempdir().expect("tempdir");
        let state_dir = temp.path().join("does-not-exist-yet");
        let store = StepdStore::new(&state_dir);
        let session_dir = store
            .prepare_session_dir(1, 1, spur_core::step::STEP_BATCH)
            .expect("prepare session dir");
        assert!(session_dir.exists());
    }

    #[test]
    fn obligations_preserve_exit_and_acknowledgement_order() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = StepdStore::new(temp.path());
        store
            .prepare_session_dir(1, 1, spur_core::step::STEP_BATCH)
            .expect("prepare session directory");
        let obligations = store.obligations(1, 1, spur_core::step::STEP_BATCH);
        obligations
            .append(&StepdObligation::ExitObserved {
                exit_code: 0,
                signal: 0,
                synthesized: false,
            })
            .expect("append exit observed");
        obligations
            .append(&StepdObligation::CompletionAcknowledged)
            .expect("append acknowledged");
        let read = obligations.read().expect("read obligations");
        assert_eq!(read.len(), 2);
    }

    #[test]
    fn resource_release_obligation_is_idempotent() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = StepdStore::new(temp.path());
        let mut descriptor = descriptor(9, 1, std::process::id());
        descriptor.socket_path = store
            .session_dir(9, 1, spur_core::step::STEP_BATCH)
            .join("runtime.sock");
        store.publish(&descriptor).expect("publish descriptor");
        record_resources_released(&descriptor).expect("record resources released");
        record_resources_released(&descriptor).expect("record resources released again");
        let obligations = store
            .obligations(9, 1, spur_core::step::STEP_BATCH)
            .read()
            .expect("read obligations");
        assert_eq!(
            obligations
                .iter()
                .filter(|o| matches!(o, StepdObligation::ResourcesReleased))
                .count(),
            1
        );
    }

    #[test]
    fn a_failure_file_beside_a_published_workload_is_not_a_launch_failure() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = StepdStore::new(temp.path());
        let mut launched = descriptor(45, 1, 999_999);
        let session_dir = write_descriptor(&store, &launched);
        fs::write(session_dir.join(FAILURE_FILE), b"supervisor polling failed")
            .expect("write failure file");
        assert_eq!(
            store
                .launch_failure(45, 1, spur_core::step::STEP_BATCH)
                .as_deref(),
            Some("supervisor polling failed")
        );

        launched.workload_pid = 4242;
        write_descriptor(&store, &launched);
        assert_eq!(
            store.launch_failure(45, 1, spur_core::step::STEP_BATCH),
            None
        );
    }

    #[test]
    fn an_error_after_spawn_reaches_the_job_s_stream_but_not_the_failure_file() {
        let temp = tempfile::tempdir().expect("tempdir");
        let session_dir = temp.path().join("session");
        fs::create_dir_all(&session_dir).expect("create session directory");
        let stderr_path = temp.path().join("job.err");
        fs::write(&stderr_path, b"").expect("seed the error stream");

        record_executor_failure(
            &session_dir,
            stderr_path.to_str().expect("utf-8 path"),
            0,
            0,
            &crate::executor::LaunchError::AfterSpawn(anyhow::anyhow!("did not join its cgroup")),
        );

        assert!(!session_dir.join(FAILURE_FILE).exists());
        let reported = fs::read_to_string(&stderr_path).expect("read the error stream");
        assert!(reported.contains("did not join its cgroup"));
    }

    #[test]
    fn a_supervisor_error_after_launch_reaches_the_job_s_stream() {
        let temp = tempfile::tempdir().expect("tempdir");
        let stderr_path = temp.path().join("job.err");
        fs::write(&stderr_path, b"SCRIPT_RAN\n").expect("seed the error stream");

        report_error_after_launch(
            47,
            stderr_path.to_str().expect("utf-8 path"),
            0,
            0,
            &io::Error::other("waitpid failed"),
        );

        let reported = fs::read_to_string(&stderr_path).expect("read the error stream");
        assert_eq!(reported, "SCRIPT_RAN\nspurstepd: waitpid failed\n");
    }

    #[test]
    fn stale_exit_without_acknowledgement_is_recoverable() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = StepdStore::new(temp.path());
        let descriptor = descriptor(11, 1, 999_999);
        store.publish(&descriptor).expect("publish descriptor");
        store
            .obligations(11, 1, spur_core::step::STEP_BATCH)
            .append(&StepdObligation::ExitObserved {
                exit_code: 1,
                signal: 0,
                synthesized: false,
            })
            .expect("append exit observed");

        let pending = store
            .discover_unacknowledged_completions()
            .expect("discover unacknowledged completions");
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].job_id, 11);
    }

    const ORPHANED_EPILOG_TOKEN: &str = "orphaned-epilog";

    fn spawn_orphaned_epilog() -> std::process::Child {
        use std::os::unix::process::CommandExt;
        std::process::Command::new("sleep")
            .arg("300")
            .env(
                spur_core::hooks::HOOK_GROUP_TOKEN_ENV,
                ORPHANED_EPILOG_TOKEN,
            )
            .process_group(0)
            .spawn()
            .expect("spawn the epilog stand-in")
    }

    /// A batch supervisor, gone, that recorded its workload's exit itself and
    /// then held `lease` (if any) when it was lost.
    fn lost_mid_teardown(
        store: &StepdStore,
        job_id: u32,
        lease: Option<TeardownLease>,
    ) -> StepdDescriptor {
        let descriptor = descriptor(job_id, 1, 999_999);
        store.publish(&descriptor).expect("publish descriptor");
        store
            .obligations(job_id, 1, spur_core::step::STEP_BATCH)
            .append(&StepdObligation::ExitObserved {
                exit_code: 0,
                signal: 0,
                synthesized: false,
            })
            .expect("append exit observed");
        if let Some(lease) = lease {
            teardown_lease::grant(
                &store.session_dir(job_id, 1, spur_core::step::STEP_BATCH),
                &lease,
            )
            .expect("grant lease");
        }
        descriptor
    }

    fn test_lease(phase: TeardownPhase, hook: Option<&std::process::Child>) -> TeardownLease {
        let lease = TeardownLease::new(phase, std::time::Duration::from_secs(300))
            .expect("lease for the test");
        match hook {
            Some(hook) => lease.with_hook(teardown_lease::HookProcess {
                pid: hook.id(),
                group_token: ORPHANED_EPILOG_TOKEN.into(),
            }),
            None => lease,
        }
    }

    fn batch_epilog_outcome(store: &StepdStore, job_id: u32) -> Option<EpilogOutcome> {
        store
            .epilog_outcome(job_id, 1, spur_core::step::STEP_BATCH)
            .expect("epilog outcome")
    }

    #[test]
    fn an_epilog_orphaned_by_a_lost_supervisor_is_killed_and_recorded_lost() {
        use std::os::unix::process::ExitStatusExt;
        let temp = tempfile::tempdir().expect("tempdir");
        let store = StepdStore::new(temp.path());
        let mut orphan = spawn_orphaned_epilog();
        let lease = test_lease(TeardownPhase::Epilog, Some(&orphan));
        let lost = lost_mid_teardown(&store, 60, Some(lease));

        assert!(store.settle_interrupted_teardown(&lost).expect("settle"));

        assert_eq!(
            orphan.wait().expect("reap the epilog").signal(),
            Some(libc::SIGKILL)
        );
        assert_eq!(
            batch_epilog_outcome(&store, 60),
            Some(EpilogOutcome::SupervisorLost),
            "every later report of this completion must drain the node"
        );
        assert_eq!(
            teardown_lease::read(&store.session_dir(60, 1, spur_core::step::STEP_BATCH))
                .expect("read lease"),
            None
        );
        assert!(
            !store
                .settle_interrupted_teardown(&lost)
                .expect("settle again"),
            "settling is once-only"
        );
    }

    #[test]
    fn a_settled_teardown_drains_through_the_completion_replay() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = StepdStore::new(temp.path());
        let lost = lost_mid_teardown(&store, 61, Some(test_lease(TeardownPhase::Epilog, None)));
        assert!(store.settle_interrupted_teardown(&lost).expect("settle"));

        let pending = store
            .discover_unacknowledged_completions()
            .expect("discover unacknowledged completions");
        assert_eq!(pending.len(), 1);
        assert!(pending[0].epilog_failed);
    }

    #[test]
    fn a_teardown_torn_mid_append_still_settles_and_replays() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = StepdStore::new(temp.path());
        let lost = lost_mid_teardown(&store, 69, None);
        tear_last_append(
            &store
                .session_dir(69, 1, spur_core::step::STEP_BATCH)
                .join(OBLIGATION_FILE),
        );
        let pending = || {
            store
                .discover_unacknowledged_completions()
                .expect("discover unacknowledged completions")
        };
        assert_eq!(pending().len(), 1);

        assert!(store.settle_interrupted_teardown(&lost).expect("settle"));

        let replayable = pending();
        assert_eq!(
            replayable.len(),
            1,
            "settling must keep the completion replayable"
        );
        assert!(replayable[0].epilog_failed);
        assert_eq!(
            batch_epilog_outcome(&store, 69),
            Some(EpilogOutcome::SupervisorLost)
        );
        assert!(!store
            .settle_interrupted_teardown(&lost)
            .expect("settle again"));
    }

    #[test]
    fn a_teardown_lease_counts_before_any_exit_is_recorded() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = StepdStore::new(temp.path());
        let descriptor = descriptor(65, 1, 999_999);
        store.publish(&descriptor).expect("publish descriptor");
        let session = store.session_dir(65, 1, spur_core::step::STEP_BATCH);
        let lease = TeardownLease::new(TeardownPhase::Cleanup, std::time::Duration::from_secs(60))
            .expect("lease");
        teardown_lease::grant(&session, &lease).expect("grant lease");

        assert_eq!(
            store
                .unfinished_teardown_lease(65, 1, spur_core::step::STEP_BATCH)
                .expect("read lease"),
            Some(lease)
        );
    }

    #[test]
    fn a_supervisor_lost_during_cgroup_cleanup_is_settled_before_its_epilog_ran() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = StepdStore::new(temp.path());
        let lease = test_lease(TeardownPhase::Cleanup, None);
        let lost = lost_mid_teardown(&store, 62, Some(lease));

        assert!(store.settle_interrupted_teardown(&lost).expect("settle"));
        assert_eq!(
            batch_epilog_outcome(&store, 62),
            Some(EpilogOutcome::SupervisorLost)
        );
    }

    #[test]
    fn a_supervisor_lost_after_its_exit_is_settled_without_any_lease() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = StepdStore::new(temp.path());
        let lost = lost_mid_teardown(&store, 66, None);

        assert!(store.settle_interrupted_teardown(&lost).expect("settle"));
        assert_eq!(
            batch_epilog_outcome(&store, 66),
            Some(EpilogOutcome::SupervisorLost)
        );
    }

    #[test]
    fn an_exit_the_agent_recorded_for_a_lost_supervisor_is_not_settled() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = StepdStore::new(temp.path());
        let lost = descriptor(67, 1, 999_999);
        store.publish(&lost).expect("publish descriptor");
        assert!(store
            .record_lost_supervisor_exit(&lost)
            .expect("record lost exit"));

        assert!(!store.settle_interrupted_teardown(&lost).expect("settle"));
        assert_eq!(batch_epilog_outcome(&store, 67), None);
    }

    #[test]
    fn a_step_that_runs_no_node_epilog_is_not_settled() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = StepdStore::new(temp.path());
        let mut step = descriptor(68, 1, 999_999);
        step.step_id = 0;
        store.publish(&step).expect("publish descriptor");
        store
            .obligations(68, 1, 0)
            .append(&StepdObligation::ExitObserved {
                exit_code: 0,
                signal: 0,
                synthesized: false,
            })
            .expect("append exit observed");

        assert!(!store.settle_interrupted_teardown(&step).expect("settle"));
        assert_eq!(
            store.epilog_outcome(68, 1, 0).expect("epilog outcome"),
            None
        );
    }

    #[test]
    fn a_finished_epilog_is_not_settled_when_its_lease_file_survived() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = StepdStore::new(temp.path());
        let lost = lost_mid_teardown(&store, 63, Some(test_lease(TeardownPhase::Epilog, None)));
        store
            .obligations(63, 1, spur_core::step::STEP_BATCH)
            .append(&StepdObligation::EpilogCompleted {
                failed: false,
                supervisor_lost: false,
            })
            .expect("append epilog result");

        assert!(!store.settle_interrupted_teardown(&lost).expect("settle"));
        assert_eq!(
            batch_epilog_outcome(&store, 63),
            Some(EpilogOutcome::Succeeded)
        );
        assert_eq!(
            store
                .unfinished_teardown_lease(63, 1, spur_core::step::STEP_BATCH)
                .expect("read lease"),
            None,
            "the agent must not defer a reclaim for a teardown that finished"
        );
    }

    #[test]
    fn a_live_supervisor_is_never_settled_and_its_epilog_is_left_running() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = StepdStore::new(temp.path());
        let mut epilog = spawn_orphaned_epilog();
        let lease = test_lease(TeardownPhase::Epilog, Some(&epilog));
        let mut running = lost_mid_teardown(&store, 64, Some(lease));
        running.pid = std::process::id();
        running.process_start_ticks = process_start_ticks(running.pid).expect("own start ticks");

        assert!(!store.settle_interrupted_teardown(&running).expect("settle"));
        assert!(epilog.try_wait().expect("poll the epilog").is_none());
        assert!(store
            .unfinished_teardown_lease(64, 1, spur_core::step::STEP_BATCH)
            .expect("read lease")
            .is_some());

        epilog.kill().expect("stop the epilog stand-in");
        epilog.wait().expect("reap the epilog stand-in");
    }

    #[test]
    fn ledger_entries_from_before_the_lost_supervisor_flags_still_parse() {
        let exit: StepdObligation =
            serde_json::from_str(r#"{"obligation":"exit_observed","exit_code":1,"signal":0}"#)
                .expect("parse an old exit");
        assert_eq!(
            exit,
            StepdObligation::ExitObserved {
                exit_code: 1,
                signal: 0,
                synthesized: false,
            }
        );
        let epilog: StepdObligation =
            serde_json::from_str(r#"{"obligation":"epilog_completed","failed":true}"#)
                .expect("parse an old epilog result");
        assert_eq!(
            epilog,
            StepdObligation::EpilogCompleted {
                failed: true,
                supervisor_lost: false,
            }
        );
        assert_eq!(
            serde_json::to_string(&epilog).expect("serialize"),
            r#"{"obligation":"epilog_completed","failed":true}"#,
            "an unset flag stays off the wire, so older readers see the old entry"
        );
    }

    #[test]
    fn observed_exit_remains_available_after_completion_acknowledgement() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = StepdStore::new(temp.path());
        let mut descriptor = descriptor(5, 1, std::process::id());
        descriptor.socket_path = store
            .session_dir(5, 1, spur_core::step::STEP_BATCH)
            .join("runtime.sock");
        store.publish(&descriptor).expect("publish descriptor");
        store
            .obligations(5, 1, spur_core::step::STEP_BATCH)
            .append(&StepdObligation::ExitObserved {
                exit_code: 7,
                signal: 0,
                synthesized: false,
            })
            .expect("append exit observed");
        assert_eq!(
            store
                .observed_exit(5, 1, spur_core::step::STEP_BATCH)
                .expect("observed exit"),
            Some((7, 0))
        );
        store
            .acknowledge_completion(&PendingStepdCompletion {
                job_id: 5,
                run_attempt: 1,
                step_id: spur_core::step::STEP_BATCH,
                exit_code: 7,
                signal: 0,
                epilog_failed: false,
                pty_step_id: None,
            })
            .expect("acknowledge completion");
        assert_eq!(
            store
                .observed_exit(5, 1, spur_core::step::STEP_BATCH)
                .expect("observed exit"),
            Some((7, 0))
        );
    }

    /// One user step of job 21, published with the obligations given.
    fn user_step_session(
        store: &StepdStore,
        step_id: spur_core::step::StepId,
        obligations: &[StepdObligation],
    ) {
        let descriptor = StepdDescriptor::new(
            21,
            1,
            step_id,
            0,
            0,
            store.session_dir(21, 1, step_id).join("runtime.sock"),
            PathBuf::new(),
        );
        store.publish(&descriptor).expect("publish descriptor");
        let log = store.obligations(21, 1, step_id);
        for obligation in obligations {
            log.append(obligation).expect("append obligation");
        }
    }

    const USER_STEP_EXIT: StepdObligation = StepdObligation::ExitObserved {
        exit_code: 7,
        signal: 0,
        synthesized: false,
    };

    #[test]
    fn a_reported_exit_reads_as_reported() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = StepdStore::new(temp.path());
        user_step_session(
            &store,
            4,
            &[USER_STEP_EXIT, StepdObligation::CompletionAcknowledged],
        );

        assert!(store
            .completion_reported(21, 1, 4)
            .expect("read obligations"));
    }

    #[test]
    fn an_exit_observed_after_the_last_acknowledgement_is_still_owed() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = StepdStore::new(temp.path());
        user_step_session(
            &store,
            4,
            &[
                USER_STEP_EXIT,
                StepdObligation::CompletionAcknowledged,
                USER_STEP_EXIT,
            ],
        );

        assert!(!store
            .completion_reported(21, 1, 4)
            .expect("read obligations"));
    }

    #[test]
    fn a_settled_user_step_answers_from_its_ledger() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = StepdStore::new(temp.path());
        user_step_session(
            &store,
            4,
            &[USER_STEP_EXIT, StepdObligation::CompletionAcknowledged],
        );

        assert_eq!(
            store.recorded_step_exit(21, 4).expect("read the ledger"),
            Some((7, 0))
        );
    }

    #[test]
    fn a_sibling_steps_exit_is_never_answered_as_this_ones() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = StepdStore::new(temp.path());
        user_step_session(&store, 4, &[USER_STEP_EXIT]);
        user_step_session(&store, 5, &[]);

        assert_eq!(
            store.recorded_step_exit(21, 5).expect("read the ledger"),
            None
        );
    }

    #[test]
    fn finalized_attempt_is_pruned_only_after_acknowledgement_and_resource_release() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = StepdStore::new(temp.path());
        let descriptor = descriptor(13, 1, std::process::id());
        store.publish(&descriptor).expect("publish descriptor");
        let obligations = store.obligations(13, 1, spur_core::step::STEP_BATCH);
        obligations
            .append(&StepdObligation::ExitObserved {
                exit_code: 0,
                signal: 0,
                synthesized: false,
            })
            .expect("append exit observed");
        assert_eq!(store.prune_finalized().expect("prune"), 0);
        obligations
            .append(&StepdObligation::CompletionAcknowledged)
            .expect("append acknowledged");
        assert_eq!(store.prune_finalized().expect("prune"), 0);
        obligations
            .append(&StepdObligation::ResourcesReleased)
            .expect("append released");
        assert_eq!(store.prune_finalized().expect("prune"), 1);
    }

    #[test]
    fn startup_pruning_keeps_unacknowledged_and_unreleased_attempts() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = StepdStore::new(temp.path());
        let descriptor = descriptor(17, 1, std::process::id());
        store.publish(&descriptor).expect("publish descriptor");
        store
            .obligations(17, 1, spur_core::step::STEP_BATCH)
            .append(&StepdObligation::ExitObserved {
                exit_code: 0,
                signal: 0,
                synthesized: false,
            })
            .expect("append exit observed");
        assert_eq!(store.prune_finalized().expect("prune"), 0);
        assert!(store
            .session_dir(17, 1, spur_core::step::STEP_BATCH)
            .exists());
    }

    #[test]
    fn a_damaged_session_neither_fails_the_sweep_nor_spares_the_rest() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = StepdStore::new(temp.path());

        let damaged = descriptor(31, 1, std::process::id());
        store.publish(&damaged).expect("publish damaged descriptor");
        fs::write(
            store
                .session_dir(31, 1, spur_core::step::STEP_BATCH)
                .join("obligations.jsonl"),
            b"{not valid json}\n",
        )
        .expect("corrupt the obligation log");

        let finalized = descriptor(32, 1, std::process::id());
        store
            .publish(&finalized)
            .expect("publish finalized descriptor");
        let obligations = store.obligations(32, 1, spur_core::step::STEP_BATCH);
        for obligation in [
            StepdObligation::ExitObserved {
                exit_code: 0,
                signal: 0,
                synthesized: false,
            },
            StepdObligation::CompletionAcknowledged,
            StepdObligation::ResourcesReleased,
        ] {
            obligations.append(&obligation).expect("append obligation");
        }

        assert_eq!(
            store
                .prune_finalized()
                .expect("a damaged session fails one session, not the sweep"),
            1
        );
        assert!(!store
            .session_dir(32, 1, spur_core::step::STEP_BATCH)
            .exists());
        assert!(store
            .session_dir(31, 1, spur_core::step::STEP_BATCH)
            .exists());
    }

    /// The append-only log's mtime dates a session, so fixing it fixes the
    /// order a sweep sees without waiting for real time to pass.
    fn date_user_step_session(
        store: &StepdStore,
        step_id: spur_core::step::StepId,
        at: SystemTime,
    ) {
        fs::OpenOptions::new()
            .append(true)
            .open(store.session_dir(21, 1, step_id).join(OBLIGATION_FILE))
            .expect("open the obligation log")
            .set_modified(at)
            .expect("date the session");
    }

    /// What a finished `srun` step leaves on disk once its exit has been
    /// reported, acknowledged and released: finalized, kept for a late caller.
    fn settled_user_step_session(
        store: &StepdStore,
        step_id: spur_core::step::StepId,
        settled_at: SystemTime,
    ) {
        user_step_session(
            store,
            step_id,
            &[
                USER_STEP_EXIT,
                StepdObligation::CompletionAcknowledged,
                StepdObligation::ResourcesReleased,
            ],
        );
        date_user_step_session(store, step_id, settled_at);
    }

    #[test]
    fn retained_answers_past_the_ceiling_drop_the_oldest_first() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = StepdStore::new(temp.path());
        let capacity = crate::step_completion::SETTLED_CAPACITY;
        let excess = 3;
        let now = SystemTime::now();
        for index in 0..capacity + excess {
            let age = (capacity + excess - index) as u64;
            settled_user_step_session(
                &store,
                index as spur_core::step::StepId,
                now - std::time::Duration::from_millis(age),
            );
        }

        assert_eq!(store.prune_finalized().expect("prune"), excess);

        for index in 0..excess {
            assert!(
                !store.session_dir(21, 1, index as u32).exists(),
                "the oldest answers must go first once the retained set is over its ceiling"
            );
        }
        assert!(
            store.session_dir(21, 1, excess as u32).exists(),
            "pruning must stop at the ceiling, not sweep the whole retained set"
        );
        assert!(
            store
                .session_dir(21, 1, (capacity + excess - 1) as u32)
                .exists(),
            "the newest answer must survive"
        );
    }

    fn abandoned_moment() -> SystemTime {
        SystemTime::now()
            - crate::step_completion::ORPHAN_RETENTION
            - std::time::Duration::from_secs(1)
    }

    #[test]
    fn a_session_no_one_can_finalize_is_swept_once_it_is_abandoned() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = StepdStore::new(temp.path());
        // Released but never observed: what a supervisor killed before it could
        // record an exit leaves behind, holding the job's environment.
        user_step_session(&store, 3, &[StepdObligation::ResourcesReleased]);

        assert_eq!(store.prune_finalized().expect("prune"), 0);
        assert!(
            store.session_dir(21, 1, 3).exists(),
            "an orphan must survive while it is still worth triaging"
        );

        date_user_step_session(&store, 3, abandoned_moment());
        assert_eq!(store.prune_finalized().expect("prune"), 1);
        assert!(
            !store.session_dir(21, 1, 3).exists(),
            "an orphan past its window must not hold the job's environment forever"
        );
    }

    #[test]
    fn an_old_session_survives_while_its_supervisor_still_lives() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = StepdStore::new(temp.path());
        let descriptor = descriptor(21, 1, std::process::id());
        store.publish(&descriptor).expect("publish descriptor");
        let log = store.obligations(21, 1, spur_core::step::STEP_BATCH);
        log.append(&StepdObligation::ResourcesReleased)
            .expect("append released");
        fs::OpenOptions::new()
            .append(true)
            .open(
                store
                    .session_dir(21, 1, spur_core::step::STEP_BATCH)
                    .join(OBLIGATION_FILE),
            )
            .expect("open the obligation log")
            .set_modified(abandoned_moment())
            .expect("date the session");

        assert_eq!(store.prune_finalized().expect("prune"), 0);
        assert!(
            store
                .session_dir(21, 1, spur_core::step::STEP_BATCH)
                .exists(),
            "a running job's session must never be swept, however old its log"
        );
    }

    #[test]
    fn a_session_whose_descriptor_will_not_load_is_swept_once_abandoned() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = StepdStore::new(temp.path());
        let session_dir = store.session_dir(21, 1, 9);
        fs::create_dir_all(&session_dir).expect("create session directory");
        fs::write(session_dir.join(DESCRIPTOR_FILE), b"{ not json").expect("write descriptor");
        fs::write(session_dir.join(OBLIGATION_FILE), b"").expect("write obligation log");

        assert_eq!(store.prune_finalized().expect("prune"), 0);
        assert!(session_dir.exists());

        fs::OpenOptions::new()
            .append(true)
            .open(session_dir.join(OBLIGATION_FILE))
            .expect("open the obligation log")
            .set_modified(abandoned_moment())
            .expect("date the session");

        assert_eq!(store.prune_finalized().expect("prune"), 1);
        assert!(
            !session_dir.exists(),
            "a session nothing can read must still be swept, or it is kept forever"
        );
    }

    #[test]
    fn a_launch_failure_reaches_the_ledger_and_the_job_s_error_stream() {
        let temp = tempfile::tempdir().expect("tempdir");
        let session_dir = temp.path().join("session");
        fs::create_dir_all(&session_dir).expect("create session directory");
        let stderr_path = temp.path().join("job.err");
        fs::write(&stderr_path, b"earlier output\n").expect("seed the error stream");

        record_launch_failure(
            &session_dir,
            stderr_path.to_str().expect("utf-8 path"),
            0,
            0,
            &"failed to start the PMIx server: plugin not found",
        );

        let recorded = fs::read_to_string(session_dir.join(FAILURE_FILE)).expect("read failure");
        assert!(recorded.contains("plugin not found"));
        let reported = fs::read_to_string(&stderr_path).expect("read the error stream");
        assert!(
            reported.starts_with("earlier output\n"),
            "reporting a failure must not truncate what the job already wrote"
        );
        assert!(
            reported.contains("plugin not found"),
            "a launch that produced no workload must still say why in the job's own output"
        );
    }

    #[test]
    fn a_launch_failure_never_creates_an_error_stream_the_user_cannot_read() {
        let temp = tempfile::tempdir().expect("tempdir");
        let session_dir = temp.path().join("session");
        fs::create_dir_all(&session_dir).expect("create session directory");
        let stderr_path = temp.path().join("never-opened.err");

        record_launch_failure(
            &session_dir,
            stderr_path.to_str().expect("utf-8 path"),
            0,
            0,
            &"failed before the launch opened its streams",
        );

        assert!(session_dir.join(FAILURE_FILE).exists());
        assert!(
            !stderr_path.exists(),
            "creating the stream here would leave a root-owned file the job's user cannot read"
        );
    }

    #[test]
    fn a_recorded_failure_is_readable_by_the_agent_that_outlives_the_supervisor() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = StepdStore::new(temp.path());
        let session_dir = store.session_dir(21, 1, 4);
        fs::create_dir_all(&session_dir).expect("create session directory");

        assert_eq!(store.recorded_failure(21, 1, 4), None);

        record_launch_failure(&session_dir, "", 0, 0, &"the node cannot host this plugin");
        assert_eq!(
            store.recorded_failure(21, 1, 4).as_deref(),
            Some("the node cannot host this plugin")
        );
    }

    #[test]
    fn the_retained_ceiling_never_evicts_a_step_still_owed_a_report() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = StepdStore::new(temp.path());
        let capacity = crate::step_completion::SETTLED_CAPACITY;
        let now = SystemTime::now();
        user_step_session(&store, 0, &[USER_STEP_EXIT]);
        // Older than every settled answer, so a sweep ranking by age alone
        // would take this one first.
        date_user_step_session(&store, 0, now - std::time::Duration::from_secs(5));
        for index in 1..=capacity {
            let age = (capacity + 1 - index) as u64;
            settled_user_step_session(
                &store,
                index as spur_core::step::StepId,
                now - std::time::Duration::from_millis(age),
            );
        }

        assert_eq!(store.prune_finalized().expect("prune"), 0);

        assert!(
            store.session_dir(21, 1, 0).exists(),
            "a step whose exit has not reached the controller is not a retained answer"
        );
    }

    #[test]
    fn hello_requires_compatible_version_capability_attempt_and_step() {
        let descriptor = descriptor(1, 4, std::process::id());
        let step_id = spur_core::step::STEP_BATCH;
        assert!(matches!(
            validate_hello(&descriptor, "cap", "cap", PROTOCOL_VERSION, 4, step_id),
            StepdResponse::Hello { .. }
        ));
        assert!(matches!(
            validate_hello(&descriptor, "cap", "cap", PROTOCOL_VERSION + 1, 4, step_id),
            StepdResponse::Rejected { .. }
        ));
        assert!(matches!(
            validate_hello(&descriptor, "wrong", "cap", PROTOCOL_VERSION, 4, step_id),
            StepdResponse::Rejected { .. }
        ));
        assert!(matches!(
            validate_hello(&descriptor, "cap", "cap", PROTOCOL_VERSION, 1, step_id),
            StepdResponse::Rejected { .. }
        ));
        assert!(matches!(
            validate_hello(
                &descriptor,
                "cap",
                "cap",
                PROTOCOL_VERSION,
                4,
                spur_core::step::STEP_INTERACTIVE
            ),
            StepdResponse::Rejected { .. }
        ));
    }

    #[tokio::test]
    async fn unix_socket_hello_authenticates_before_returning_connection() {
        let temp = tempfile::tempdir().expect("tempdir");
        let socket_path = temp.path().join("runtime.sock");
        let listener = UnixListener::bind(&socket_path).expect("bind runtime socket");
        let descriptor = StepdDescriptor::new(
            1,
            1,
            spur_core::step::STEP_BATCH,
            std::process::id(),
            process_start_ticks(std::process::id()).expect("start ticks"),
            socket_path.clone(),
            PathBuf::new(),
        );
        let expected_capability = descriptor.capability.clone();
        let accept_descriptor = descriptor.clone();
        let server = tokio::spawn(async move {
            accept_hello(&listener, &accept_descriptor, &expected_capability).await
        });
        let mut client = UnixStream::connect(&socket_path)
            .await
            .expect("connect to runtime socket");
        let hello = StepdRequest::Hello {
            protocol_version: PROTOCOL_VERSION,
            capability: descriptor.capability.clone(),
            spurd_instance_id: "spurd-a".into(),
            run_attempt: descriptor.run_attempt,
            step_id: descriptor.step_id,
        };
        client
            .write_all(format!("{}\n", serde_json::to_string(&hello).unwrap()).as_bytes())
            .await
            .expect("write hello");
        let (_, spurd_instance_id) = server.await.expect("server task").expect("accept hello");
        assert_eq!(spurd_instance_id, "spurd-a");
    }

    #[tokio::test]
    async fn incomplete_hello_does_not_block_a_later_control_connection() {
        let temp = tempfile::tempdir().expect("tempdir");
        let socket_path = temp.path().join("runtime.sock");
        let listener = UnixListener::bind(&socket_path).expect("bind socket");
        let mut descriptor = descriptor(42, 3, std::process::id());
        descriptor.socket_path = socket_path;
        let session = Arc::new(Stepd::new(
            RunningJob::AllocationOnly,
            42,
            3,
            spur_core::step::STEP_BATCH,
        ));
        let supervisor = tokio::spawn(run_supervisor(listener, descriptor.clone(), session));

        let _partial = UnixStream::connect(&descriptor.socket_path)
            .await
            .expect("connect incomplete client");
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }

        let query_descriptor = descriptor.clone();
        let query =
            tokio::spawn(async move { query_state(&query_descriptor, "agent-1".into()).await });
        for _ in 0..64 {
            if query.is_finished() {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(
            query.is_finished(),
            "a partial hello must not prevent later control connections"
        );
        assert!(
            query
                .await
                .expect("query task")
                .expect("query state")
                .active
        );

        supervisor.abort();
        let _ = supervisor.await;
    }

    #[tokio::test]
    async fn control_loop_reports_live_state_and_records_teardown() {
        let (server_stream, client_stream) = UnixStream::pair().expect("socket pair");
        let session = Stepd::new(
            RunningJob::AllocationOnly,
            42,
            3,
            spur_core::step::STEP_BATCH,
        );
        let server = tokio::spawn(async move { serve_control(server_stream, &session).await });
        let (reader, mut writer) = client_stream.into_split();
        for request in [
            StepdRequest::QueryState,
            StepdRequest::Shutdown {
                kill_wait_secs: None,
            },
        ] {
            writer
                .write_all(
                    format!(
                        "{}\n",
                        serde_json::to_string(&request).expect("encode request")
                    )
                    .as_bytes(),
                )
                .await
                .expect("write request");
        }
        drop(writer);
        let mut reader = BufReader::new(reader);
        let mut state = String::new();
        reader.read_line(&mut state).await.expect("read state");
        assert!(matches!(
            serde_json::from_str::<StepdResponse>(&state).expect("decode state"),
            StepdResponse::State { active: true, .. }
        ));
        let mut acknowledged = String::new();
        reader
            .read_line(&mut acknowledged)
            .await
            .expect("read teardown acknowledgement");
        assert_eq!(
            serde_json::from_str::<StepdResponse>(&acknowledged).expect("decode acknowledgement"),
            StepdResponse::Acknowledged
        );
        server.await.expect("server task").expect("serve control");
    }

    #[tokio::test]
    async fn allocation_signals_do_not_end_the_stepd() {
        let (server_stream, client_stream) = UnixStream::pair().expect("socket pair");
        let session = Arc::new(Stepd::new(
            RunningJob::AllocationOnly,
            42,
            3,
            spur_core::step::STEP_BATCH,
        ));
        let server_session = session.clone();
        let server =
            tokio::spawn(async move { serve_control(server_stream, &server_session).await });
        let (reader, mut writer) = client_stream.into_split();
        writer
            .write_all(
                format!(
                    "{}\n",
                    serde_json::to_string(&StepdRequest::SignalAllocation {
                        signal: nix::sys::signal::Signal::SIGSTOP as i32,
                    })
                    .expect("encode signal request")
                )
                .as_bytes(),
            )
            .await
            .expect("write signal request");
        drop(writer);
        let mut reader = BufReader::new(reader);
        let mut response = String::new();
        reader
            .read_line(&mut response)
            .await
            .expect("read response");
        assert_eq!(
            serde_json::from_str::<StepdResponse>(&response).expect("decode response"),
            StepdResponse::Acknowledged
        );
        server.await.expect("server task").expect("serve control");
        assert!(session.snapshot().await.active);
    }

    #[tokio::test]
    async fn shutdown_ends_an_allocation_stepd() {
        let (server_stream, client_stream) = UnixStream::pair().expect("socket pair");
        let session = Arc::new(Stepd::new(
            RunningJob::AllocationOnly,
            42,
            3,
            spur_core::step::STEP_BATCH,
        ));
        let server_session = session.clone();
        let server =
            tokio::spawn(async move { serve_control(server_stream, &server_session).await });
        let (reader, mut writer) = client_stream.into_split();
        writer
            .write_all(
                format!(
                    "{}\n",
                    serde_json::to_string(&StepdRequest::Shutdown {
                        kill_wait_secs: None
                    })
                    .expect("encode shutdown")
                )
                .as_bytes(),
            )
            .await
            .expect("write shutdown request");
        drop(writer);
        let mut reader = BufReader::new(reader);
        let mut response = String::new();
        reader
            .read_line(&mut response)
            .await
            .expect("read response");
        assert_eq!(
            serde_json::from_str::<StepdResponse>(&response).expect("decode response"),
            StepdResponse::Acknowledged
        );
        server.await.expect("server task").expect("serve control");
        session
            .poll_completion()
            .await
            .expect("poll teardown completion");
        assert!(!session.snapshot().await.active);
    }

    #[test]
    fn a_session_is_one_directory_per_job_step_with_private_records() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().expect("tempdir");
        let store = StepdStore::new(temp.path());
        let mut descriptor = descriptor(42, 3, std::process::id());
        descriptor.step_id = 7;
        descriptor.socket_path = store.session_dir(42, 3, 7).join("runtime.sock");
        store.publish(&descriptor).expect("publish");

        let session = temp.path().join("runtime").join("42.3.7");
        assert!(session.is_dir(), "a session is one directory per job.step");
        let mode = fs::metadata(session.join(DESCRIPTOR_FILE))
            .expect("descriptor")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "session records are owner-only");

        // A second step of the same job must sit beside the first, not replace it.
        let mut sibling = descriptor.clone();
        sibling.step_id = 8;
        sibling.socket_path = store.session_dir(42, 3, 8).join("runtime.sock");
        store.publish(&sibling).expect("publish sibling");
        assert!(session.is_dir());
        assert!(temp.path().join("runtime/42.3.8").is_dir());

        // The notification socket shares the root with the sessions.
        fs::write(store.agent_socket(), b"").expect("agent socket");

        let found = store.discover_live().expect("discover");
        assert!(found.rejected.is_empty(), "no stray entries: {found:?}");
        let mut steps: Vec<_> = found
            .live
            .iter()
            .chain(found.stale.iter())
            .map(|d| d.step_id)
            .collect();
        steps.sort_unstable();
        assert_eq!(steps, vec![7, 8], "discovery must reach every step");
    }

    #[test]
    fn read_tolerates_a_torn_final_append_only() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("obligations.jsonl");
        let log = StepdObligationLog::new(path.clone());
        log.append(&StepdObligation::ExitObserved {
            exit_code: 3,
            signal: 0,
            synthesized: false,
        })
        .expect("append exit");
        // Power loss mid-append: a complete entry followed by an unterminated one.
        let torn = format!(
            "{}{{\"obligation\":\"epilog_comp",
            fs::read_to_string(&path).expect("read log")
        );
        fs::write(&path, torn).expect("write torn log");
        assert_eq!(
            log.read().expect("torn tail is tolerated"),
            vec![StepdObligation::ExitObserved {
                exit_code: 3,
                signal: 0,
                synthesized: false,
            }]
        );

        // Corruption anywhere but the tail must still fail loudly.
        fs::write(
            &path,
            "{\"obligation\":\"bogus\"}\n{\"obligation\":\"resources_released\"}\n",
        )
        .expect("write corrupt log");
        assert!(log.read().is_err());
    }

    /// What a crash midway through appending an epilog outcome leaves behind.
    const TORN_ENTRY: &str = "{\"obligation\":\"epilog_comp";

    fn tear_last_append(log_path: &Path) {
        fs::OpenOptions::new()
            .append(true)
            .open(log_path)
            .and_then(|mut log| log.write_all(TORN_ENTRY.as_bytes()))
            .expect("tear the log");
    }

    #[test]
    fn appending_after_a_torn_tail_keeps_every_complete_entry() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join(OBLIGATION_FILE);
        let log = StepdObligationLog::new(path.clone());
        let exit = StepdObligation::ExitObserved {
            exit_code: 3,
            signal: 0,
            synthesized: false,
        };
        log.append(&exit).expect("append exit");
        tear_last_append(&path);

        log.append(&StepdObligation::ResourcesReleased)
            .expect("append after the torn tail");

        assert_eq!(
            log.read().expect("read log"),
            vec![exit, StepdObligation::ResourcesReleased]
        );
    }

    #[test]
    fn appending_leaves_a_malformed_complete_entry_failing() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join(OBLIGATION_FILE);
        fs::write(&path, "{\"obligation\":\"bogus\"}\n").expect("write corrupt log");
        let log = StepdObligationLog::new(path);

        log.append(&StepdObligation::ResourcesReleased)
            .expect("append");

        assert!(log.read().is_err());
    }

    #[test]
    fn epilog_failure_survives_for_a_late_reported_completion() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = StepdStore::new(temp.path());
        store
            .prepare_session_dir(9, 2, spur_core::step::STEP_BATCH)
            .expect("session dir");
        let obligations = store.obligations(9, 2, spur_core::step::STEP_BATCH);
        obligations
            .append(&StepdObligation::ExitObserved {
                exit_code: 0,
                signal: 0,
                synthesized: false,
            })
            .expect("append exit");
        assert!(!store
            .epilog_failed(9, 2, spur_core::step::STEP_BATCH)
            .expect("epilog state"));
        obligations
            .append(&StepdObligation::EpilogCompleted {
                failed: true,
                supervisor_lost: false,
            })
            .expect("append epilog result");
        assert!(store
            .epilog_failed(9, 2, spur_core::step::STEP_BATCH)
            .expect("epilog state"));
    }

    #[tokio::test]
    async fn completion_notice_reaches_the_socket_the_agent_binds() {
        let state_dir = tempfile::tempdir().expect("state dir");
        // Pinned literally, not via agent_socket(): the supervisor gets only the
        // bare state dir, so its derivation must land on spurd's bind path.
        let bound = state_dir.path().join("runtime").join("agent.sock");
        fs::create_dir_all(bound.parent().expect("runtime dir")).expect("create runtime dir");
        let listener = UnixListener::bind(&bound).expect("bind agent socket");
        let agent = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept notification");
            let (reader, mut writer) = stream.into_split();
            let mut reader = BufReader::new(reader);
            let mut line = String::new();
            reader.read_line(&mut line).await.expect("read notice");
            let payload =
                serde_json::to_vec(&AgentNotificationResponse::Acknowledged).expect("encode");
            writer.write_all(&payload).await.expect("write response");
            writer.write_all(b"\n").await.expect("write newline");
            serde_json::from_str::<AgentNotification>(&line).expect("decode notice")
        });

        let store = StepdStore::new(state_dir.path());
        let response = notify_agent_completion(
            &store.agent_socket(),
            &AgentNotification::StepdCompleted {
                job_id: 7,
                run_attempt: 1,
                step_id: spur_core::step::default_step_id(),
                exit_code: 0,
                signal: 0,
                epilog_failed: false,
                capability: "cap".to_string(),
            },
        )
        .await;

        assert_eq!(response, Some(AgentNotificationResponse::Acknowledged));
        let AgentNotification::StepdCompleted { job_id, .. } = agent.await.expect("agent task");
        assert_eq!(job_id, 7);
    }

    /// Supervise `step_id` for real and return the notice spurd receives. The
    /// epilog cannot spawn, so whether it ran shows up as `epilog_failed`.
    async fn supervised_completion_notice(step_id: spur_core::step::StepId) -> AgentNotification {
        supervise_allocation(step_id, None).await.1
    }

    /// [`supervised_completion_notice`], also returning the descriptor the
    /// supervisor published for itself while it ran.
    async fn supervise_allocation(
        step_id: spur_core::step::StepId,
        pty_step_id: Option<spur_core::step::StepId>,
    ) -> (StepdDescriptor, AgentNotification) {
        let allocation = start_supervised_allocation(step_id, pty_step_id, |spec, state_dir| {
            spec.hooks.epilog = Some(
                state_dir
                    .join("epilog-that-cannot-spawn")
                    .display()
                    .to_string(),
            );
        })
        .await;
        allocation.shut_down().await;
        let outcome = allocation.finish().await;
        (outcome.published, outcome.notice)
    }

    /// What is left once a supervised allocation has torn down; dropping it
    /// removes the state directory.
    struct SupervisedOutcome {
        _state_dir: tempfile::TempDir,
        store: StepdStore,
        session_dir: PathBuf,
        published: StepdDescriptor,
        notice: AgentNotification,
    }

    /// A real allocation supervisor that stays up until the test shuts it down.
    struct SupervisedAllocation {
        state_dir: tempfile::TempDir,
        store: StepdStore,
        session_dir: PathBuf,
        published: StepdDescriptor,
        handle: StepdDescriptor,
        agent: tokio::task::JoinHandle<AgentNotification>,
        supervisor: tokio::task::JoinHandle<anyhow::Result<i32>>,
    }

    const SUPERVISED_JOB_ID: u32 = 987_654;
    const SUPERVISED_RUN_ATTEMPT: u32 = 1;

    impl SupervisedAllocation {
        async fn shut_down(&self) {
            shutdown_allocation(&self.handle, "agent-1".into(), None)
                .await
                .expect("shut the allocation down");
        }

        async fn finish(self) -> SupervisedOutcome {
            self.supervisor
                .await
                .expect("supervisor task")
                .expect("supervisor exits cleanly");
            SupervisedOutcome {
                notice: self.agent.await.expect("agent task"),
                _state_dir: self.state_dir,
                store: self.store,
                session_dir: self.session_dir,
                published: self.published,
            }
        }
    }

    async fn start_supervised_allocation(
        step_id: spur_core::step::StepId,
        pty_step_id: Option<spur_core::step::StepId>,
        configure: impl FnOnce(&mut StepdLaunchSpec, &Path),
    ) -> SupervisedAllocation {
        start_supervised(SUPERVISED_JOB_ID, step_id, |spec, state_dir| {
            spec.allocation_only = true;
            spec.pty_step_id = pty_step_id;
            configure(spec, state_dir);
        })
        .await
    }

    async fn start_supervised(
        job_id: u32,
        step_id: spur_core::step::StepId,
        configure: impl FnOnce(&mut StepdLaunchSpec, &Path),
    ) -> SupervisedAllocation {
        let state_dir = tempfile::tempdir().expect("state dir");
        let store = StepdStore::new(state_dir.path());
        create_private_dir_all(store.root()).expect("create runtime dir");
        let listener = UnixListener::bind(store.agent_socket()).expect("bind agent socket");
        let agent = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept notification");
            let (reader, mut writer) = stream.into_split();
            let mut reader = BufReader::new(reader);
            let mut line = String::new();
            reader.read_line(&mut line).await.expect("read notice");
            let payload =
                serde_json::to_vec(&AgentNotificationResponse::Acknowledged).expect("encode");
            writer.write_all(&payload).await.expect("write response");
            writer.write_all(b"\n").await.expect("write newline");
            serde_json::from_str::<AgentNotification>(&line).expect("decode notice")
        });

        let run_attempt = SUPERVISED_RUN_ATTEMPT;
        let mut spec = launch_spec();
        spec.job_id = job_id;
        spec.step_id = step_id;
        spec.run_attempt = run_attempt;
        spec.work_dir = state_dir.path().display().to_string();
        configure(&mut spec, state_dir.path());
        let capability = spec.capability.clone();
        let spec_path = state_dir.path().join("launch.json");
        fs::write(&spec_path, serde_json::to_vec(&spec).expect("encode spec"))
            .expect("write launch spec");

        let args: Vec<_> = process_args(state_dir.path(), job_id, run_attempt, spec_path)
            .iter()
            .map(|arg| arg.display().to_string())
            .collect();
        // A root that only tests populate, so no job has a cgroup here unless one is made.
        let cgroup_root = state_dir.path().join("cgroups");
        let supervisor = tokio::spawn(async move { supervise_process(&args, &cgroup_root).await });

        // The supervisor binds its socket before it publishes, so this covers both.
        let session_dir = store.session_dir(job_id, run_attempt, step_id);
        let mut published = None;
        for _ in 0..10_000 {
            if let Ok(descriptor) = store.load_descriptor(&session_dir) {
                published = Some(descriptor);
                break;
            }
            tokio::task::yield_now().await;
        }
        let published = published.expect("the supervisor publishes its descriptor");
        let mut descriptor = StepdDescriptor::new(
            job_id,
            run_attempt,
            step_id,
            0,
            0,
            session_dir.join("runtime.sock"),
            PathBuf::new(),
        );
        descriptor.capability = capability;
        SupervisedAllocation {
            state_dir,
            store,
            session_dir,
            published,
            handle: descriptor,
            agent,
            supervisor,
        }
    }

    // spurd's provisional descriptor is replaced by the one the supervisor
    // publishes from its launch spec, which must keep the session's step.
    #[tokio::test]
    async fn the_supervisor_publishes_the_pty_step_it_was_launched_for() {
        let (published, _) = supervise_allocation(spur_core::step::STEP_INTERACTIVE, Some(4)).await;
        assert_eq!(published.pty_step_id, Some(4));
    }

    // The node epilog is per-job-per-node: a numbered step re-running it would
    // tear down an allocation its live siblings are still using.
    #[tokio::test]
    async fn a_numbered_step_does_not_run_the_node_epilog() {
        let AgentNotification::StepdCompleted { epilog_failed, .. } =
            supervised_completion_notice(3).await;
        assert!(
            !epilog_failed,
            "a numbered step must leave the node epilog to the step owning the job"
        );
    }

    #[tokio::test]
    async fn the_step_owning_the_job_still_runs_the_node_epilog() {
        let AgentNotification::StepdCompleted { epilog_failed, .. } =
            supervised_completion_notice(spur_core::step::STEP_BATCH).await;
        assert!(
            epilog_failed,
            "the batch step must still run the node epilog"
        );
    }

    // A terminal supervisor is reserved like the batch/extern steps but owns no
    // workload; retiring it must not re-run a job-ending hook.
    #[tokio::test]
    async fn a_terminal_placeholder_does_not_run_the_node_epilog() {
        let AgentNotification::StepdCompleted { epilog_failed, .. } =
            supervised_completion_notice(spur_core::step::STEP_INTERACTIVE).await;
        assert!(
            !epilog_failed,
            "a terminal placeholder must leave the node epilog to the step owning the job"
        );
    }

    #[tokio::test]
    async fn a_step_that_cannot_start_leaves_the_reason_where_srun_reads_it() {
        // Not the shared job id: another test's teardown clears that job's folder.
        let (job_id, step_id) = (987_655, 3);
        let step = start_supervised(job_id, step_id, |spec, state_dir| {
            let output = crate::executor::open_step_output_files_under(
                &crate::executor::default_job_spool_candidates(),
                job_id,
                step_id,
                spec.uid,
                spec.gid,
            )
            .unwrap_or_else(|error| panic!("step output: {error}"));
            spec.open_mode = Some("append".into());
            spec.stdout_path = output.stdout_path.display().to_string();
            spec.stderr_path = output.stderr_path.display().to_string();
            spec.stdin_path = state_dir.join("no-such-input").display().to_string();
        })
        .await;

        start_job(&step.handle, "agent-1".into())
            .await
            .expect("release the step");
        let error = step
            .supervisor
            .await
            .expect("supervisor task")
            .expect_err("its input is missing");

        let shown = crate::executor::existing_step_output_path(job_id, step_id, true)
            .map(|path| fs::read_to_string(path).expect("read the step's error stream"));
        crate::executor::cleanup_job_spool(job_id);
        assert_eq!(shown, Some(format!("spurstepd: {error}\n")));
    }

    fn executable_script(dir: &Path, name: &str, body: &str) -> String {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        fs::write(&path, format!("#!/bin/bash\n{body}\n")).expect("write script");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod script");
        path.display().to_string()
    }

    #[tokio::test]
    async fn a_hung_epilog_is_killed_at_its_timeout_and_reported_failed() {
        let allocation =
            start_supervised_allocation(spur_core::step::STEP_BATCH, None, |spec, dir| {
                spec.hooks.epilog = Some(executable_script(dir, "hung-epilog", "exec sleep 300"));
                spec.hooks.epilog_timeout_secs = 1;
            })
            .await;
        allocation.shut_down().await;
        let outcome = allocation.finish().await;

        let AgentNotification::StepdCompleted { epilog_failed, .. } = outcome.notice;
        assert!(epilog_failed, "a timed-out epilog counts as a failed one");
        assert!(outcome
            .store
            .epilog_failed(
                SUPERVISED_JOB_ID,
                SUPERVISED_RUN_ATTEMPT,
                spur_core::step::STEP_BATCH
            )
            .expect("epilog state"));
        assert_eq!(
            teardown_lease::read(&outcome.session_dir).expect("read lease"),
            None
        );
    }

    #[tokio::test]
    async fn the_supervisor_holds_a_lease_naming_its_epilog_while_it_runs() {
        let allocation =
            start_supervised_allocation(spur_core::step::STEP_BATCH, None, |spec, dir| {
                let body = format!(
                    "touch {}\nwhile [ ! -e {} ]; do sleep 0.05; done",
                    dir.join("epilog-started").display(),
                    dir.join("epilog-release").display()
                );
                spec.hooks.epilog = Some(executable_script(dir, "gated-epilog", &body));
            })
            .await;
        let release = allocation.state_dir.path().join("epilog-release");
        allocation.shut_down().await;

        // The leader's identity lands a moment after the epilog starts running.
        let mut leased = None;
        for _ in 0..2_000 {
            leased = allocation
                .store
                .unfinished_teardown_lease(
                    SUPERVISED_JOB_ID,
                    SUPERVISED_RUN_ATTEMPT,
                    spur_core::step::STEP_BATCH,
                )
                .expect("read lease")
                .filter(|lease| lease.hook.is_some());
            if leased.is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let lease = leased.expect("the supervisor leases its node while the epilog runs");
        assert_eq!(lease.phase, TeardownPhase::Epilog);
        let hook = lease
            .hook
            .clone()
            .expect("the lease names the epilog's leader");
        assert!(teardown_lease::is_the_hooks_group(&hook).expect("scan for the epilog"));
        assert_eq!(
            nix::unistd::getpgid(Some(nix::unistd::Pid::from_raw(hook.pid as i32)))
                .expect("group of the epilog")
                .as_raw(),
            hook.pid as i32,
            "the epilog must lead a group the agent can kill whole"
        );
        assert!(matches!(
            teardown_lease::reclaim_decision(
                Some(&lease),
                teardown_lease::boot_ms().expect("clock")
            ),
            teardown_lease::ReclaimDecision::Defer(_)
        ));

        fs::write(&release, "").expect("release the epilog");
        let outcome = allocation.finish().await;

        let AgentNotification::StepdCompleted { epilog_failed, .. } = outcome.notice;
        assert!(!epilog_failed);
        assert_eq!(
            teardown_lease::read(&outcome.session_dir).expect("read lease"),
            None,
            "a finished teardown must not keep the node leased"
        );
        assert!(!teardown_lease::is_the_hooks_group(&hook).expect("scan for the epilog"));
    }

    struct ExitedTerminal {
        _dir: tempfile::TempDir,
        descriptor: StepdDescriptor,
        handoff: Arc<PtyHandoff>,
        supervisor: tokio::task::JoinHandle<io::Result<()>>,
        pid: u32,
    }

    /// A real supervisor over a terminal whose short-lived command exits on its own.
    async fn supervise_an_exited_terminal(grace: std::time::Duration) -> ExitedTerminal {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket_path = dir.path().join("runtime.sock");
        let listener = UnixListener::bind(&socket_path).expect("bind socket");
        let descriptor = StepdDescriptor::new(
            7,
            1,
            spur_core::step::STEP_INTERACTIVE,
            0,
            0,
            socket_path,
            PathBuf::new(),
        );
        let child = tokio::process::Command::new("true")
            .spawn()
            .expect("spawn short-lived workload");
        let pid = child.id().expect("pid");
        let session = Arc::new(Stepd::new(
            RunningJob::Managed { child },
            7,
            1,
            spur_core::step::STEP_INTERACTIVE,
        ));
        let handoff = PtyHandoff::new(grace);
        session.await_pty_handoff(handoff.clone());
        let supervisor = tokio::spawn(run_supervisor(listener, descriptor.clone(), session));
        ExitedTerminal {
            _dir: dir,
            descriptor,
            handoff,
            supervisor,
            pid,
        }
    }

    async fn wait_until_reported_exited(descriptor: &StepdDescriptor) {
        loop {
            let snapshot = query_state(descriptor, "agent".into())
                .await
                .expect("query while the supervisor is serving");
            if !snapshot.active {
                return;
            }
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test]
    async fn an_exited_terminal_keeps_answering_until_its_pty_is_claimed() {
        let terminal = supervise_an_exited_terminal(std::time::Duration::from_secs(3600)).await;
        wait_until_reported_exited(&terminal.descriptor).await;

        let after = query_state(&terminal.descriptor, "agent".into())
            .await
            .expect("an exited terminal's supervisor must still answer");
        assert!(!after.active);
        assert_eq!(after.job_pid, terminal.pid as i32);
        assert!(!terminal.supervisor.is_finished());

        terminal.handoff.mark_claimed();
        terminal
            .supervisor
            .await
            .expect("supervisor task")
            .expect("supervisor exits once the pty is claimed");
    }

    #[tokio::test]
    async fn an_exited_terminal_does_not_outlive_an_agent_that_never_claims_it() {
        let terminal = supervise_an_exited_terminal(std::time::Duration::ZERO).await;
        terminal
            .supervisor
            .await
            .expect("supervisor task")
            .expect("supervisor exits once the grace elapses");
    }

    #[tokio::test]
    async fn an_exited_terminal_exits_at_once_when_torn_down() {
        let terminal = supervise_an_exited_terminal(std::time::Duration::from_secs(3600)).await;
        wait_until_reported_exited(&terminal.descriptor).await;
        shutdown_allocation(&terminal.descriptor, "agent".into(), None)
            .await
            .expect("teardown request");
        terminal
            .supervisor
            .await
            .expect("supervisor task")
            .expect("supervisor exits on teardown");
    }

    async fn wait_until_claimed(handoff: &PtyHandoff) {
        while !handoff.is_claimed() {
            tokio::task::yield_now().await;
        }
    }

    async fn session_awaiting_handoff(grace: std::time::Duration) -> (Stepd, Arc<PtyHandoff>) {
        let child = tokio::process::Command::new("sleep")
            .arg("3600")
            .kill_on_drop(true)
            .spawn()
            .expect("spawn workload");
        let session = Stepd::new(
            RunningJob::Managed { child },
            7,
            1,
            spur_core::step::STEP_INTERACTIVE,
        );
        let handoff = PtyHandoff::new(grace);
        session.await_pty_handoff(handoff.clone());
        (session, handoff)
    }

    #[tokio::test]
    async fn an_unclaimed_terminal_may_not_exit_inside_the_grace() {
        let (session, _handoff) =
            session_awaiting_handoff(std::time::Duration::from_secs(10)).await;
        assert!(!session.may_exit(std::time::Duration::from_secs(9)));
    }

    #[tokio::test]
    async fn a_claimed_terminal_may_exit_at_once() {
        let (session, handoff) = session_awaiting_handoff(std::time::Duration::from_secs(10)).await;
        handoff.mark_claimed();
        assert!(session.may_exit(std::time::Duration::ZERO));
    }

    #[tokio::test]
    async fn an_unclaimed_terminal_may_exit_once_the_grace_elapses() {
        let (session, _handoff) =
            session_awaiting_handoff(std::time::Duration::from_secs(10)).await;
        assert!(session.may_exit(std::time::Duration::from_secs(10)));
    }

    #[tokio::test]
    async fn a_terminal_being_torn_down_may_exit_without_waiting_for_a_claim() {
        let (session, _handoff) =
            session_awaiting_handoff(std::time::Duration::from_secs(10)).await;
        session.begin_teardown(None).await;
        assert!(session.may_exit(std::time::Duration::ZERO));
    }

    #[tokio::test]
    async fn a_supervisor_with_no_pending_handoff_exits_with_its_workload() {
        let child = tokio::process::Command::new("true")
            .spawn()
            .expect("spawn workload");
        let session = Stepd::new(
            RunningJob::Managed { child },
            7,
            1,
            spur_core::step::STEP_BATCH,
        );
        assert!(session.may_exit(std::time::Duration::ZERO));
    }

    #[tokio::test]
    async fn reclaiming_a_deposited_pty_master_releases_the_supervisor_hold() {
        let dir = tempfile::tempdir().expect("tempdir");
        let listener = UnixListener::bind(dir.path().join(PTY_CUSTODY_SOCKET_NAME)).expect("bind");
        let handoff = PtyHandoff::new(std::time::Duration::from_secs(3600));
        tokio::spawn(serve_pty_custody(listener, handoff.clone()));
        let master = std::fs::File::open("/dev/null").expect("open a stand-in descriptor");

        deposit_pty_master(dir.path(), 55, std::os::fd::AsFd::as_fd(&master))
            .await
            .expect("deposit");

        let claimed = loop {
            if let Some(fd) = reclaim_pty_master(dir.path(), 55).await.expect("reclaim") {
                break fd;
            }
            tokio::task::yield_now().await;
        };
        drop(claimed);
        wait_until_claimed(&handoff).await;
    }

    #[tokio::test]
    async fn reclaiming_any_orphaned_pty_releases_the_supervisor_hold() {
        let dir = tempfile::tempdir().expect("tempdir");
        let listener = UnixListener::bind(dir.path().join(PTY_CUSTODY_SOCKET_NAME)).expect("bind");
        let handoff = PtyHandoff::new(std::time::Duration::from_secs(3600));
        tokio::spawn(serve_pty_custody(listener, handoff.clone()));
        let master = std::fs::File::open("/dev/null").expect("open a stand-in descriptor");

        deposit_pty_master(dir.path(), 55, std::os::fd::AsFd::as_fd(&master))
            .await
            .expect("deposit");
        let (id, claimed) = loop {
            if let Some(found) = reclaim_orphaned_pty(dir.path()).await.expect("reclaim") {
                break found;
            }
            tokio::task::yield_now().await;
        };
        assert_eq!(id, 55);
        drop(claimed);
        wait_until_claimed(&handoff).await;
    }

    fn custody_pair() -> (
        std::os::unix::net::UnixStream,
        std::os::unix::net::UnixStream,
    ) {
        std::os::unix::net::UnixStream::pair().expect("socket pair")
    }

    #[tokio::test]
    async fn handing_back_a_master_marks_it_claimed() {
        use std::os::fd::AsRawFd;
        let (server, client) = custody_pair();
        let handoff = PtyHandoff::new(std::time::Duration::from_secs(10));
        let master = std::os::fd::OwnedFd::from(std::fs::File::open("/dev/null").expect("open"));

        hand_back_pty(
            server.as_raw_fd(),
            CUSTODY_FOUND,
            55,
            vec![master],
            &handoff,
        )
        .await
        .expect("hand back");

        assert!(handoff.is_claimed());
        let (payload, fds) = recv_custody(client.as_raw_fd()).expect("receive");
        assert_eq!(parse_custody_payload(&payload), Some((CUSTODY_FOUND, 55)));
        assert_eq!(fds.len(), 1);
    }

    #[tokio::test]
    async fn an_absent_reply_does_not_mark_the_pty_claimed() {
        use std::os::fd::AsRawFd;
        let (server, _client) = custody_pair();
        let handoff = PtyHandoff::new(std::time::Duration::from_secs(10));

        hand_back_pty(server.as_raw_fd(), CUSTODY_ABSENT, 0, Vec::new(), &handoff)
            .await
            .expect("hand back");

        assert!(!handoff.is_claimed());
    }

    #[tokio::test]
    async fn a_master_that_could_not_be_sent_is_not_marked_claimed() {
        use std::os::fd::AsRawFd;
        let (server, client) = custody_pair();
        drop(client);
        let handoff = PtyHandoff::new(std::time::Duration::from_secs(10));
        let master = std::os::fd::OwnedFd::from(std::fs::File::open("/dev/null").expect("open"));

        let sent = hand_back_pty(
            server.as_raw_fd(),
            CUSTODY_FOUND,
            55,
            vec![master],
            &handoff,
        )
        .await;

        assert!(sent.is_err());
        assert!(!handoff.is_claimed());
    }

    #[test]
    fn only_a_deposited_terminal_awaits_a_handoff() {
        use spur_core::step::{STEP_BATCH, STEP_EXTERN, STEP_INTERACTIVE};
        assert!(awaits_pty_handoff(STEP_INTERACTIVE, true));
        assert!(!awaits_pty_handoff(STEP_INTERACTIVE, false));
        assert!(!awaits_pty_handoff(STEP_BATCH, true));
        assert!(!awaits_pty_handoff(STEP_EXTERN, true));
        assert!(!awaits_pty_handoff(3, true));
    }

    fn gate_descriptor() -> StepdDescriptor {
        StepdDescriptor::new(
            7,
            1,
            spur_core::step::STEP_BATCH,
            0,
            0,
            PathBuf::from("/tmp/gate.sock"),
            PathBuf::new(),
        )
    }

    async fn send(writer: &mut (impl tokio::io::AsyncWriteExt + Unpin), request: StepdRequest) {
        writer
            .write_all(format!("{}\n", serde_json::to_string(&request).expect("encode")).as_bytes())
            .await
            .expect("write request");
    }

    #[tokio::test]
    async fn the_gate_releases_the_job_on_start() {
        let (server_stream, client_stream) = UnixStream::pair().expect("socket pair");
        let descriptor = gate_descriptor();
        let decision = Arc::new(Mutex::new(None));
        let server_decision = decision.clone();
        let server = tokio::spawn(async move {
            serve_until_start(server_stream, &descriptor, &server_decision).await
        });
        let (reader, mut writer) = client_stream.into_split();
        send(&mut writer, StepdRequest::Start).await;
        let mut line = String::new();
        BufReader::new(reader)
            .read_line(&mut line)
            .await
            .expect("read ack");
        assert!(matches!(
            serde_json::from_str::<StepdResponse>(&line).expect("decode"),
            StepdResponse::Acknowledged
        ));
        assert!(server.await.expect("join").expect("serve"));
        assert_eq!(*decision.lock().await, Some(GateOutcome::Released));
    }

    #[tokio::test]
    async fn the_gate_refuses_work_until_the_job_is_released() {
        let (server_stream, client_stream) = UnixStream::pair().expect("socket pair");
        let descriptor = gate_descriptor();
        let decision = Arc::new(Mutex::new(None));
        let server_decision = decision.clone();
        let server = tokio::spawn(async move {
            serve_until_start(server_stream, &descriptor, &server_decision).await
        });
        let (reader, mut writer) = client_stream.into_split();
        send(&mut writer, StepdRequest::SignalAllocation { signal: 15 }).await;
        send(&mut writer, StepdRequest::Start).await;
        let mut reader = BufReader::new(reader);
        let mut refused = String::new();
        reader.read_line(&mut refused).await.expect("read refusal");
        assert!(matches!(
            serde_json::from_str::<StepdResponse>(&refused).expect("decode"),
            StepdResponse::Rejected { .. }
        ));
        let mut ack = String::new();
        reader.read_line(&mut ack).await.expect("read ack");
        assert!(matches!(
            serde_json::from_str::<StepdResponse>(&ack).expect("decode"),
            StepdResponse::Acknowledged
        ));
        assert!(server.await.expect("join").expect("serve"));
        assert_eq!(*decision.lock().await, Some(GateOutcome::Released));
    }

    // Start and the readiness probe arrive on separate connections, so the
    // probe must not hold the gate shut.
    #[tokio::test]
    async fn the_gate_releases_when_start_arrives_on_a_second_connection() {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket_path = dir.path().join("runtime.sock");
        let mut descriptor = gate_descriptor();
        descriptor.socket_path = socket_path.clone();
        let listener = UnixListener::bind(&socket_path).expect("bind");

        let gate_descriptor = descriptor.clone();
        let gate = tokio::spawn(async move { await_start(&listener, &gate_descriptor).await });

        // The probe stays open for the whole test, so a gate that served
        // connections serially would never see the Start below.
        let probe = query_state(&descriptor, "probe".into())
            .await
            .expect("probe answered while the gate is shut");
        assert_eq!(probe.job_pid, 0);

        start_job(&descriptor, "release".into())
            .await
            .expect("start accepted");
        gate.await.expect("join").expect("gate released");
    }

    // Start and Shutdown dispatched back-to-back, as spurd's launch and
    // cancel paths racing each other would. Start's own connection may still
    // ack, but the gate's authoritative outcome must still go to Shutdown.
    #[tokio::test]
    async fn a_shutdown_shortly_after_start_still_cancels_the_gate() {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket_path = dir.path().join("runtime.sock");
        let mut descriptor = gate_descriptor();
        descriptor.socket_path = socket_path.clone();
        let listener = UnixListener::bind(&socket_path).expect("bind");

        let gate_descriptor = descriptor.clone();
        let gate = tokio::spawn(async move { await_start(&listener, &gate_descriptor).await });

        start_job(&descriptor, "launcher".into())
            .await
            .expect("start accepted on its own connection");
        shutdown_allocation(&descriptor, "canceller".into(), None)
            .await
            .expect("shutdown accepted");

        assert_eq!(
            gate.await.expect("join").expect("gate decided"),
            GateOutcome::Cancelled,
            "a Shutdown racing shortly behind Start must still cancel the gate, \
             so the workload this Start acked never actually launches"
        );
    }

    // The mirror ordering: Shutdown first, then Start racing shortly behind it.
    // Cancelled must win regardless of which connection's request the gate
    // happened to see first.
    #[tokio::test]
    async fn a_start_shortly_after_shutdown_does_not_undo_the_cancel() {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket_path = dir.path().join("runtime.sock");
        let mut descriptor = gate_descriptor();
        descriptor.socket_path = socket_path.clone();
        let listener = UnixListener::bind(&socket_path).expect("bind");

        let gate_descriptor = descriptor.clone();
        let gate = tokio::spawn(async move { await_start(&listener, &gate_descriptor).await });

        shutdown_allocation(&descriptor, "canceller".into(), None)
            .await
            .expect("shutdown accepted");
        let start_result = start_job(&descriptor, "launcher".into()).await;

        assert!(
            start_result.is_err(),
            "Start must be rejected once Shutdown has already decided the gate"
        );
        assert_eq!(
            gate.await.expect("join").expect("gate decided"),
            GateOutcome::Cancelled,
        );
    }

    // A cancel arriving before Start must decide the gate itself, not leave
    // the session waiting out the full START_GATE_TIMEOUT.
    #[tokio::test]
    async fn the_gate_is_cancelled_by_a_shutdown_before_start() {
        let (server_stream, client_stream) = UnixStream::pair().expect("socket pair");
        let descriptor = gate_descriptor();
        let decision = Arc::new(Mutex::new(None));
        let server_decision = decision.clone();
        let server = tokio::spawn(async move {
            serve_until_start(server_stream, &descriptor, &server_decision).await
        });
        let (reader, mut writer) = client_stream.into_split();
        send(
            &mut writer,
            StepdRequest::Shutdown {
                kill_wait_secs: None,
            },
        )
        .await;
        let mut line = String::new();
        BufReader::new(reader)
            .read_line(&mut line)
            .await
            .expect("read ack");
        assert!(matches!(
            serde_json::from_str::<StepdResponse>(&line).expect("decode"),
            StepdResponse::Acknowledged
        ));
        assert!(server.await.expect("join").expect("serve"));
        assert_eq!(*decision.lock().await, Some(GateOutcome::Cancelled));
    }

    // Real time deliberately: paused time can race the client/server handshake
    // in ways unrelated to what this test is actually checking.
    #[tokio::test]
    async fn await_start_resolves_promptly_on_shutdown_before_start() {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket_path = dir.path().join("runtime.sock");
        let mut descriptor = gate_descriptor();
        descriptor.socket_path = socket_path.clone();
        let listener = UnixListener::bind(&socket_path).expect("bind");

        let gate_descriptor = descriptor.clone();
        let gate = tokio::spawn(async move { await_start(&listener, &gate_descriptor).await });

        shutdown_allocation(&descriptor, "cancel".into(), None)
            .await
            .expect("shutdown accepted");

        let outcome = tokio::time::timeout(std::time::Duration::from_secs(1), gate)
            .await
            .expect("await_start must resolve well within the 120s gate timeout")
            .expect("join")
            .expect("gate decided");
        assert_eq!(outcome, GateOutcome::Cancelled);
    }

    // An agent that dies mid-launch must not leave the job released.
    #[tokio::test]
    async fn the_gate_reports_a_peer_that_hung_up_without_starting() {
        let (server_stream, client_stream) = UnixStream::pair().expect("socket pair");
        let descriptor = gate_descriptor();
        let decision: Arc<Mutex<Option<GateOutcome>>> = Arc::new(Mutex::new(None));
        let server =
            tokio::spawn(
                async move { serve_until_start(server_stream, &descriptor, &decision).await },
            );
        drop(client_stream);
        assert!(!server.await.expect("join").expect("serve"));
    }

    /// How long a wedged supervisor in the tests below stays silent. It hangs up
    /// eventually rather than never, so losing the bound fails an assertion
    /// instead of hanging the suite. Paused time makes the wait free.
    fn longer_than_the_bound() -> std::time::Duration {
        STEPD_REQUEST_TIMEOUT * 6
    }

    fn wedged_supervisor(dir: &tempfile::TempDir) -> (StepdDescriptor, UnixListener) {
        let socket_path = dir.path().join("runtime.sock");
        let listener = UnixListener::bind(&socket_path).expect("bind");
        let mut descriptor = gate_descriptor();
        descriptor.socket_path = socket_path;
        (descriptor, listener)
    }

    #[tokio::test(start_paused = true)]
    async fn a_supervisor_that_never_answers_the_hello_fails_the_request() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (descriptor, listener) = wedged_supervisor(&dir);

        tokio::spawn(async move {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            tokio::time::sleep(longer_than_the_bound()).await;
            drop(stream);
        });

        let error = shutdown_allocation(&descriptor, "wedged".into(), None)
            .await
            .expect_err("a supervisor that never answers must not hang the cancel");
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    }

    // Dispatch goes through the same request path, so a supervisor that greets
    // the agent and then wedges must not stall the controller's scheduler loop.
    #[tokio::test(start_paused = true)]
    async fn a_supervisor_that_stops_answering_after_hello_fails_the_request() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (descriptor, listener) = wedged_supervisor(&dir);

        let greeting = descriptor.clone();
        let greeted = Arc::new(AtomicBool::new(false));
        let server_greeted = greeted.clone();
        tokio::spawn(async move {
            let Ok((stream, _)) = accept_hello(&listener, &greeting, &greeting.capability).await
            else {
                return;
            };
            server_greeted.store(true, Ordering::Release);
            tokio::time::sleep(longer_than_the_bound()).await;
            drop(stream);
        });

        let error = start_job(&descriptor, "wedged".into())
            .await
            .expect_err("a supervisor that stops answering must not hang dispatch");
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(
            greeted.load(Ordering::Acquire),
            "the bound must cover the request, not just the handshake"
        );
    }

    // On a single-threaded runtime, a custody exchange blocking that one
    // thread directly (instead of on the blocking pool) starves unrelated work.
    #[tokio::test]
    async fn a_wedged_custody_peer_does_not_starve_unrelated_work() {
        REQUEST_TIMEOUT.with(|timeout| timeout.set(Some(std::time::Duration::from_millis(200))));
        let dir = tempfile::tempdir().expect("tempdir");
        let listener = UnixListener::bind(dir.path().join(PTY_CUSTODY_SOCKET_NAME)).expect("bind");

        // Accepts the connection, same as a live stepd, but never answers —
        // the state an orphaned `<defunct>` child can leave its supervisor in.
        tokio::spawn(async move {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            drop(stream);
        });

        let session_dir = dir.path().to_path_buf();
        let reclaim = tokio::spawn(async move { reclaim_orphaned_pty(&session_dir).await });

        let unrelated = tokio::spawn(async {
            tokio::task::yield_now().await;
            42
        });
        let unrelated_result =
            tokio::time::timeout(std::time::Duration::from_millis(500), unrelated)
                .await
                .expect("unrelated work must not be starved by a stuck custody peer")
                .expect("join");
        assert_eq!(unrelated_result, 42);

        let error = reclaim
            .await
            .expect("join")
            .expect_err("a wedged custody peer must time out, not hang forever");
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    }

    // Frozen wire strings. An old supervisor's request enum has a unit
    // `Shutdown`; a new agent must still be understood by it, and a new
    // supervisor must still understand an old agent.
    #[derive(Debug, PartialEq, Eq, Deserialize)]
    #[serde(tag = "operation", rename_all = "snake_case")]
    enum PreKillWaitRequest {
        QueryState,
        Shutdown,
    }

    const OLD_AGENT_SHUTDOWN: &str = r#"{"operation":"shutdown"}"#;
    const NEW_AGENT_SHUTDOWN: &str = r#"{"operation":"shutdown","kill_wait_secs":30}"#;

    #[test]
    fn an_old_supervisor_still_parses_a_shutdown_carrying_a_kill_wait() {
        assert_eq!(
            serde_json::from_str::<PreKillWaitRequest>(NEW_AGENT_SHUTDOWN).expect("old parse"),
            PreKillWaitRequest::Shutdown
        );
    }

    #[test]
    fn a_new_supervisor_parses_a_shutdown_without_a_kill_wait() {
        assert_eq!(
            serde_json::from_str::<StepdRequest>(OLD_AGENT_SHUTDOWN).expect("new parse"),
            StepdRequest::Shutdown {
                kill_wait_secs: None
            }
        );
        assert_eq!(
            serde_json::from_str::<StepdRequest>(NEW_AGENT_SHUTDOWN).expect("new parse"),
            StepdRequest::Shutdown {
                kill_wait_secs: Some(30)
            }
        );
    }

    #[test]
    fn a_shutdown_without_a_kill_wait_keeps_its_old_wire_form() {
        let unknown = StepdRequest::Shutdown {
            kill_wait_secs: None,
        };
        assert_eq!(
            serde_json::to_string(&unknown).expect("encode"),
            OLD_AGENT_SHUTDOWN
        );
        let known = StepdRequest::Shutdown {
            kill_wait_secs: Some(30),
        };
        assert_eq!(
            serde_json::to_string(&known).expect("encode"),
            NEW_AGENT_SHUTDOWN
        );
    }

    const JOB: u32 = 7;
    const ATTEMPT: u32 = 0;

    /// A lifetime owner's supervisor stand-in over a temp cgroup tree laid out
    /// like `job_7_0/{step_<owner>,step_0}`.
    struct HeldOwner {
        dir: tempfile::TempDir,
        descriptor: StepdDescriptor,
        session: Arc<Stepd>,
        listener: Option<UnixListener>,
        probe: SiblingProbe,
        sibling_events: PathBuf,
        job_node: PathBuf,
        own_leaf: PathBuf,
    }

    fn held_owner(step_id: spur_core::step::StepId) -> HeldOwner {
        let dir = tempfile::tempdir().expect("tempdir");
        let job_node = dir.path().join("cgroups").join("job_7_0");
        let own_leaf = job_node.join(spur_core::step::step_dir_name(step_id));
        let sibling = job_node.join("step_0");
        for leaf in [&own_leaf, &sibling] {
            fs::create_dir_all(leaf).expect("create leaf");
            fs::write(leaf.join("cgroup.events"), "populated 1\n").expect("write events");
        }
        let session_dir = dir.path().join("session");
        fs::create_dir_all(&session_dir).expect("session dir");
        let socket_path = session_dir.join("runtime.sock");
        let listener = UnixListener::bind(&socket_path).expect("bind socket");
        let descriptor =
            StepdDescriptor::new(JOB, ATTEMPT, step_id, 0, 0, socket_path, PathBuf::new());
        let session = Arc::new(Stepd::new(
            RunningJob::AllocationOnly,
            JOB,
            ATTEMPT,
            step_id,
        ));
        HeldOwner {
            sibling_events: sibling.join("cgroup.events"),
            job_node,
            own_leaf: own_leaf.clone(),
            probe: SiblingProbe::Cgroup { own_leaf },
            dir,
            descriptor,
            session,
            listener: Some(listener),
        }
    }

    impl HeldOwner {
        fn session_dir(&self) -> PathBuf {
            self.dir.path().join("session")
        }

        fn hold(&mut self) -> tokio::task::JoinHandle<SiblingWait> {
            let listener = self.listener.take().expect("held once");
            let descriptor = self.descriptor.clone();
            let session = self.session.clone();
            let session_dir = self.session_dir();
            let probe = self.probe.clone();
            tokio::spawn(async move {
                hold_for_siblings(&listener, &descriptor, &session, &session_dir, &probe).await
            })
        }

        fn end_sibling(&self) {
            fs::write(&self.sibling_events, "populated 0\n").expect("flip sibling");
        }
    }

    async fn still_pending<T>(task: &tokio::task::JoinHandle<T>) -> bool {
        for _ in 0..30 {
            if task.is_finished() {
                return false;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        !task.is_finished()
    }

    async fn finishes<T>(task: tokio::task::JoinHandle<T>) -> T {
        for _ in 0..2_000 {
            if task.is_finished() {
                return task.await.expect("task");
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("the task never finished");
    }

    #[tokio::test]
    async fn a_stopping_owner_waits_for_a_populated_sibling() {
        let mut owner = held_owner(spur_core::step::STEP_BATCH);
        owner.session.begin_teardown(None).await;
        let hold = owner.hold();
        assert!(
            still_pending(&hold).await,
            "teardown must not begin while a sibling step still runs"
        );
        owner.end_sibling();
        assert_eq!(finishes(hold).await, SiblingWait::Drained);
    }

    #[tokio::test]
    async fn the_extern_owner_waits_too() {
        let mut owner = held_owner(spur_core::step::STEP_EXTERN);
        owner.session.begin_teardown(None).await;
        let hold = owner.hold();
        assert!(still_pending(&hold).await);
        owner.end_sibling();
        assert_eq!(finishes(hold).await, SiblingWait::Drained);
    }

    #[tokio::test]
    async fn an_owner_that_ends_on_its_own_does_not_wait() {
        let mut owner = held_owner(spur_core::step::STEP_BATCH);
        let hold = owner.hold();
        assert_eq!(finishes(hold).await, SiblingWait::Drained);
        assert_eq!(
            teardown_lease::read(&owner.session_dir()).expect("read lease"),
            None
        );
    }

    #[tokio::test]
    async fn a_numbered_step_never_waits() {
        let mut owner = held_owner(3);
        owner.session.begin_teardown(None).await;
        let hold = owner.hold();
        assert_eq!(finishes(hold).await, SiblingWait::Drained);
        assert_eq!(
            teardown_lease::read(&owner.session_dir()).expect("read lease"),
            None
        );
    }

    #[tokio::test]
    async fn the_wait_holds_a_teardown_lease() {
        let mut owner = held_owner(spur_core::step::STEP_BATCH);
        owner
            .session
            .begin_teardown(Some(std::time::Duration::from_secs(30)))
            .await;
        let before = teardown_lease::boot_ms().expect("clock");
        let hold = owner.hold();
        let session_dir = owner.session_dir();
        let mut lease = None;
        for _ in 0..2_000 {
            lease = teardown_lease::read(&session_dir).expect("read lease");
            if lease.is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let lease = lease.expect("a lease is granted before the wait");
        assert_eq!(lease.phase, TeardownPhase::Cleanup);
        // 30s kill wait + the margin + the lease slack, less what elapsed.
        let covered =
            std::time::Duration::from_secs(30) + SIBLING_KILL_MARGIN + teardown_lease::LEASE_SLACK
                - std::time::Duration::from_secs(2);
        assert!(lease.deadline_boot_ms >= before + covered.as_millis() as u64);
        owner.end_sibling();
        finishes(hold).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_second_shutdown_during_the_wait_is_acknowledged() {
        let _unbounded = UnboundedRequests::new();
        let mut owner = held_owner(spur_core::step::STEP_BATCH);
        owner
            .session
            .begin_teardown(Some(std::time::Duration::from_secs(30)))
            .await;
        let started = tokio::time::Instant::now();
        let hold = owner.hold();
        shutdown_allocation(
            &owner.descriptor,
            "agent".into(),
            Some(std::time::Duration::from_secs(1)),
        )
        .await
        .expect("a repeated shutdown is still served during the wait");
        // Past the 6 s a shortened bound would give.
        tokio::time::advance(std::time::Duration::from_secs(20)).await;
        tokio::task::yield_now().await;
        assert!(
            !hold.is_finished(),
            "a later shutdown must not shorten the first one's bound"
        );
        assert!(matches!(hold.await.expect("hold"), SiblingWait::Expired(_)));
        let waited = started.elapsed();
        assert!(waited >= std::time::Duration::from_secs(34), "{waited:?}");
        assert!(waited <= std::time::Duration::from_secs(36), "{waited:?}");
    }

    #[tokio::test]
    async fn a_kill_during_the_wait_is_acknowledged() {
        let mut owner = held_owner(spur_core::step::STEP_BATCH);
        owner
            .session
            .adopt_cgroup(Some(owner.own_leaf.clone()))
            .await;
        owner.session.begin_teardown(None).await;
        let hold = owner.hold();
        assert!(still_pending(&hold).await);
        signal_allocation(
            &owner.descriptor,
            "agent".into(),
            nix::sys::signal::Signal::SIGKILL as i32,
        )
        .await
        .expect("a kill request is still answered during the wait");
        assert!(still_pending(&hold).await);
        assert!(
            owner.own_leaf.join("cgroup.kill").exists(),
            "the kill reaches the owner's own leaf"
        );
        let sibling_leaf = owner.sibling_events.parent().expect("sibling leaf");
        assert!(
            !sibling_leaf.join("cgroup.kill").exists(),
            "the owner's own kill must not touch a sibling's leaf"
        );
        assert!(
            !owner.job_node.join("cgroup.kill").exists(),
            "the owner's own kill must not touch the job's node"
        );
        owner.end_sibling();
        finishes(hold).await;
    }

    #[tokio::test(start_paused = true)]
    async fn the_wait_gives_up_at_its_bound() {
        let owner = held_owner(spur_core::step::STEP_BATCH);
        let probe = owner.probe.clone();
        let sibling = owner.dir.path().join("cgroups/job_7_0/step_0");
        let wait = tokio::spawn(async move {
            wait_for_siblings(&probe, Some(std::time::Duration::from_secs(40))).await
        });
        tokio::time::advance(std::time::Duration::from_secs(39)).await;
        tokio::task::yield_now().await;
        assert!(!wait.is_finished());
        assert_eq!(
            wait.await.expect("wait"),
            SiblingWait::Expired(vec![sibling.display().to_string()])
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_wait_with_no_stop_in_progress_returns_at_once() {
        let owner = held_owner(spur_core::step::STEP_BATCH);
        assert_eq!(
            wait_for_siblings(&owner.probe, None).await,
            SiblingWait::Drained
        );
    }

    #[test]
    fn the_bound_is_the_kill_wait_plus_the_margin_or_the_cleanup_timeout() {
        let session = Stepd::new(RunningJob::AllocationOnly, JOB, ATTEMPT, 0);
        assert_eq!(session.stop_bound(60), None);
        let known = Stepd::new(RunningJob::AllocationOnly, JOB, ATTEMPT, 0);
        known.record_stop(Some(std::time::Duration::from_secs(30)));
        let bound = known.stop_bound(60).expect("stopping");
        assert!(bound <= std::time::Duration::from_secs(30) + SIBLING_KILL_MARGIN);
        assert!(bound > std::time::Duration::from_secs(30));
        let unknown = Stepd::new(RunningJob::AllocationOnly, JOB, ATTEMPT, 0);
        unknown.record_stop(None);
        let bound = unknown.stop_bound(60).expect("stopping");
        assert!(bound <= std::time::Duration::from_secs(60));
        assert!(bound > std::time::Duration::from_secs(50));
    }

    fn publish_sibling_session(
        store: &StepdStore,
        step_id: spur_core::step::StepId,
        pid: u32,
    ) -> StepdDescriptor {
        let session_dir = store.session_dir(SUPERVISED_JOB_ID, SUPERVISED_RUN_ATTEMPT, step_id);
        let mut descriptor = StepdDescriptor::new(
            SUPERVISED_JOB_ID,
            SUPERVISED_RUN_ATTEMPT,
            step_id,
            pid,
            process_start_ticks(pid).unwrap_or(0),
            session_dir.join("runtime.sock"),
            PathBuf::new(),
        );
        descriptor.capability = "sibling".into();
        store.publish(&descriptor).expect("publish sibling");
        descriptor
    }

    fn record_workload_exit(store: &StepdStore, step_id: spur_core::step::StepId) {
        store
            .obligations(SUPERVISED_JOB_ID, SUPERVISED_RUN_ATTEMPT, step_id)
            .append(&StepdObligation::ExitObserved {
                exit_code: 0,
                signal: 0,
                synthesized: false,
            })
            .expect("record exit");
    }

    #[tokio::test]
    async fn a_stopping_owner_waits_for_a_live_sibling_session() {
        let allocation =
            start_supervised_allocation(spur_core::step::STEP_BATCH, None, |_, _| {}).await;
        publish_sibling_session(&allocation.store, 3, std::process::id());
        allocation.shut_down().await;
        assert!(
            still_pending(&allocation.supervisor).await,
            "the owner must hold its teardown while a sibling session is running"
        );
        assert!(
            !allocation.agent.is_finished(),
            "no completion is reported yet"
        );
        record_workload_exit(&allocation.store, 3);
        for _ in 0..2_000 {
            if allocation.supervisor.is_finished() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(allocation.supervisor.is_finished());
        allocation.finish().await;
    }

    #[tokio::test]
    async fn a_stopping_owner_does_not_wait_for_a_finished_or_dead_sibling_session() {
        let allocation =
            start_supervised_allocation(spur_core::step::STEP_BATCH, None, |_, _| {}).await;
        publish_sibling_session(&allocation.store, 3, std::process::id());
        record_workload_exit(&allocation.store, 3);
        publish_sibling_session(&allocation.store, 4, u32::MAX - 1);
        allocation.shut_down().await;
        allocation.finish().await;
    }

    #[test]
    fn an_unknown_kill_wait_shares_one_cleanup_budget_between_the_hold_and_the_reap() {
        let secs = std::time::Duration::from_secs;
        let unknown = Stepd::new(RunningJob::AllocationOnly, JOB, ATTEMPT, 0);
        unknown.record_stop(None);
        assert_eq!(unknown.reap_budget_secs(60, secs(0)), 60);
        assert_eq!(unknown.reap_budget_secs(60, secs(45)), 15);
        assert_eq!(
            unknown.reap_budget_secs(60, secs(60)),
            MIN_REAP_BUDGET_SECS,
            "a spent budget still leaves the reap a small minimum"
        );
        assert_eq!(unknown.reap_budget_secs(3, secs(60)), 3);

        let known = Stepd::new(RunningJob::AllocationOnly, JOB, ATTEMPT, 0);
        known.record_stop(Some(secs(30)));
        assert_eq!(known.reap_budget_secs(60, secs(35)), 60);

        let no_stop = Stepd::new(RunningJob::AllocationOnly, JOB, ATTEMPT, 0);
        assert_eq!(no_stop.reap_budget_secs(60, secs(0)), 60);
    }

    fn fixture_leaf(job_node: &Path, name: &str, events: &str) -> PathBuf {
        let leaf = job_node.join(name);
        fs::create_dir_all(&leaf).expect("create leaf");
        fs::write(leaf.join("cgroup.events"), events).expect("write events");
        leaf
    }

    #[test]
    fn the_cgroup_probe_reads_this_jobs_other_step_leaves_only() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let job = root.join("job_7_0");
        fixture_leaf(&job, "step_batch", "populated 1\n");
        let numbered = fixture_leaf(&job, "step_0", "populated 1\n");
        let typed = fixture_leaf(&job, "step_interactive", "populated 1\n");
        fixture_leaf(&job, "step_1", "populated 0\n");
        fixture_leaf(&root.join("job_7_1"), "step_0", "populated 1\n");
        let store = StepdStore::new(dir.path().join("state"));
        let expected = vec![numbered.display().to_string(), typed.display().to_string()];
        let owner = spur_core::step::STEP_BATCH;

        // A recorded step leaf, a recorded job path, and no recorded path at all
        // name the same own leaf.
        for recorded in [Some(job.join("step_batch")), Some(job.clone()), None] {
            let probe = SiblingProbe::for_owner(&store, root, 7, 0, owner, recorded.as_deref());
            assert!(matches!(probe, SiblingProbe::Cgroup { .. }));
            let mut running = probe.running();
            running.sort();
            assert_eq!(running, expected, "recorded cgroup {recorded:?}");
        }
    }

    #[test]
    fn a_job_without_a_cgroup_on_this_node_is_probed_through_its_sessions() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = StepdStore::new(dir.path());
        let probe = SiblingProbe::for_owner(
            &store,
            &dir.path().join("no-cgroups"),
            7,
            0,
            spur_core::step::STEP_BATCH,
            None,
        );
        assert!(matches!(probe, SiblingProbe::Sessions { .. }));
        assert!(probe.running().is_empty());

        let live = |job: u32, attempt: u32, step: spur_core::step::StepId| {
            let session_dir = store.session_dir(job, attempt, step);
            let pid = std::process::id();
            let mut descriptor = StepdDescriptor::new(
                job,
                attempt,
                step,
                pid,
                process_start_ticks(pid).unwrap_or(0),
                session_dir.join("runtime.sock"),
                PathBuf::new(),
            );
            descriptor.capability = "sibling".into();
            store.publish(&descriptor).expect("publish session");
        };
        live(7, 0, spur_core::step::STEP_BATCH);
        live(7, 0, 3);
        live(7, 1, 4);
        live(8, 0, 5);
        assert_eq!(probe.running(), vec!["step 3".to_string()]);
    }

    #[test]
    fn a_damaged_session_entry_does_not_end_the_sessions_probe() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = StepdStore::new(dir.path());
        let pid = std::process::id();
        let session_dir = store.session_dir(7, 0, 3);
        let descriptor = StepdDescriptor::new(
            7,
            0,
            3,
            pid,
            process_start_ticks(pid).unwrap_or(0),
            session_dir.join("runtime.sock"),
            PathBuf::new(),
        );
        store.publish(&descriptor).expect("publish live sibling");
        let broken = store.session_dir(7, 0, 4);
        fs::create_dir_all(&broken).expect("broken session");
        fs::write(broken.join(DESCRIPTOR_FILE), "{not json").expect("corrupt descriptor");
        let probe = SiblingProbe::Sessions {
            store,
            job_id: 7,
            run_attempt: 0,
            own_step: spur_core::step::STEP_BATCH,
        };
        assert_eq!(probe.running(), vec!["step 3".to_string()]);
    }

    #[test]
    fn a_sibling_probe_that_cannot_list_the_job_is_not_a_drained_one() {
        let dir = tempfile::tempdir().expect("tempdir");
        let job = dir.path().join("job_7_0");
        fs::create_dir_all(&job).expect("job node");
        // A file where the job node should be makes the listing fail without NotFound.
        let blocked = dir.path().join("job_9_0");
        fs::write(&blocked, "").expect("blocker");
        let probe = SiblingProbe::Cgroup {
            own_leaf: blocked.join("step_batch"),
        };
        assert!(!probe.running().is_empty());
        let missing = SiblingProbe::Cgroup {
            own_leaf: dir.path().join("job_8_0").join("step_batch"),
        };
        assert!(missing.running().is_empty());
    }

    #[tokio::test]
    async fn a_cgroup_owner_runs_no_job_level_teardown_until_its_sibling_drains() {
        let allocation =
            start_supervised_allocation(spur_core::step::STEP_BATCH, None, |spec, dir| {
                let marker = dir.join("epilog-ran");
                spec.hooks.epilog = Some(executable_script(
                    dir,
                    "marking-epilog",
                    &format!("touch {}", marker.display()),
                ));
            })
            .await;
        let job_node = allocation
            .state_dir
            .path()
            .join("cgroups")
            .join(format!("job_{SUPERVISED_JOB_ID}_{SUPERVISED_RUN_ATTEMPT}"));
        let sibling = fixture_leaf(&job_node, "step_0", "populated 1\n");
        let marker = allocation.state_dir.path().join("epilog-ran");
        allocation.shut_down().await;

        assert!(
            still_pending(&allocation.supervisor).await,
            "the owner must hold while a sibling leaf is populated"
        );
        assert!(!marker.exists(), "no node epilog before the sibling drains");
        assert!(!allocation.agent.is_finished(), "no completion before then");
        assert_eq!(
            teardown_lease::read(&allocation.session_dir)
                .expect("read lease")
                .map(|lease| lease.phase),
            Some(TeardownPhase::Cleanup)
        );

        fs::write(sibling.join("cgroup.events"), "populated 0\n").expect("drain sibling");
        for _ in 0..2_000 {
            if allocation.supervisor.is_finished() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let outcome = allocation.finish().await;
        assert!(
            marker.exists(),
            "the node epilog runs once the sibling is gone"
        );
        let AgentNotification::StepdCompleted { epilog_failed, .. } = outcome.notice;
        assert!(!epilog_failed);
    }

    #[test]
    fn a_supervisor_lost_during_the_hold_is_settled_as_lost() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = StepdStore::new(dir.path());
        let owner = spur_core::step::STEP_BATCH;
        let session_dir = store.session_dir(7, 0, owner);
        let mut lost = StepdDescriptor::new(
            7,
            0,
            owner,
            u32::MAX - 1,
            0,
            session_dir.join("runtime.sock"),
            PathBuf::new(),
        );
        lost.capability = "lost".into();
        store.publish(&lost).expect("publish");
        store
            .obligations(7, 0, owner)
            .append(&StepdObligation::ExitObserved {
                exit_code: 0,
                signal: 0,
                synthesized: false,
            })
            .expect("record exit");
        grant_teardown_lease(
            &session_dir,
            TeardownPhase::Cleanup,
            teardown_lease::cleanup_window(Some(std::time::Duration::from_secs(35))),
            None,
        );

        assert!(
            !store.is_tearing_down(&lost),
            "a dead supervisor is not holding"
        );
        assert!(store.settle_interrupted_teardown(&lost).expect("settle"));
        assert_eq!(
            store.epilog_outcome(7, 0, owner).expect("outcome"),
            Some(EpilogOutcome::SupervisorLost)
        );
    }

    #[test]
    fn a_live_supervisor_is_tearing_down_from_its_exit_until_its_epilog_outcome() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = StepdStore::new(dir.path());
        let owner = spur_core::step::STEP_BATCH;
        let pid = std::process::id();
        let session_dir = store.session_dir(7, 0, owner);
        let live = StepdDescriptor::new(
            7,
            0,
            owner,
            pid,
            process_start_ticks(pid).unwrap_or(0),
            session_dir.join("runtime.sock"),
            PathBuf::new(),
        );
        store.publish(&live).expect("publish");
        let log = store.obligations(7, 0, owner);
        log.append(&StepdObligation::ExitObserved {
            exit_code: 0,
            signal: 0,
            synthesized: false,
        })
        .expect("record exit");
        assert!(store.is_tearing_down(&live));
        log.append(&StepdObligation::EpilogCompleted {
            failed: false,
            supervisor_lost: false,
        })
        .expect("record epilog");
        assert!(!store.is_tearing_down(&live));
    }
}
