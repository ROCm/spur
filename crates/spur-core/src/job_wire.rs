// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The only conversion between a core [`JobSpec`] and its wire form, for submits, federation
//! forwards and agent launches alike.

use chrono::{DateTime, Utc};
use spur_proto::proto;

use crate::gpu_request::{resolve_gpu_demand, GpuRequest};
use crate::job::{JobOrigin, JobSpec, SwitchRequest};
use crate::k8s_job::{K8sDistro, K8sJobSpec};
use crate::script_placement::ScriptPlacement;

/// Marks a license in `JobSpec::gres`. A client may name licenses in a field of their own instead.
pub const LICENSE_GRES_PREFIX: &str = "license:";

/// Client-asserted, replicated in every Raft entry, and printed to a terminal,
/// so it is bounded in bytes and stripped of terminal-controlling characters.
const MAX_SUBMIT_LINE_BYTES: usize = 1024;

/// Why a submitted spec cannot be decoded.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WireError {
    #[error("--container-mounts: {0}")]
    ContainerMounts(String),
    #[error("{0}")]
    ScriptPlacement(String),
    #[error("unsupported Kubernetes distribution {0:?}; the only accepted value is k0s")]
    K8sDistro(String),
    #[error("{0} is out of range")]
    TimeOutOfRange(&'static str),
}

/// What only the dispatching controller knows about one node's copy of a spec.
#[derive(Debug, Clone, Copy)]
pub struct AgentCopy<'a> {
    /// The run's allocated nodes, in place of the requested `nodelist`.
    pub allocated_nodelist: &'a str,
    /// GPUs placed on this node. A `--gpus` total may be uneven across nodes.
    pub node_gpu_count: u32,
}

impl JobSpec {
    /// Decode a submitted spec. GPU demand is not checked: the controller does that once the node
    /// count is final, so `-N4 -n1 --gpus=2` is not judged against four nodes.
    pub fn from_wire(spec: proto::JobSpec) -> Result<Self, WireError> {
        let container_mounts = normalize_mounts(&spec.container_mounts)?;
        let script_placement = ScriptPlacement::from_wire(&spec.script_placement)
            .map_err(WireError::ScriptPlacement)?;
        let k8s = spec.k8s.map(k8s_from_wire).transpose()?;

        let mut gres = spec.gres;
        gres.extend(
            spec.licenses
                .iter()
                .map(|license| format!("{LICENSE_GRES_PREFIX}{license}")),
        );

        Ok(Self {
            submitted_at: None,
            name: spec.name,
            partition: given(spec.partition),
            account: given(spec.account),
            user: spec.user,
            uid: spec.uid,
            gid: spec.gid,
            num_nodes: spec.num_nodes.max(1),
            // Unset means one task per node (Slurm's default), so it scales with the node count.
            num_tasks: given(spec.num_tasks).unwrap_or(spec.num_nodes.max(1)),
            tasks_per_node: given(spec.tasks_per_node),
            cpus_per_task: spec.cpus_per_task.max(1),
            cpus_per_task_unset: spec.cpus_per_task == 0,
            memory_per_node_mb: given(spec.memory_per_node_mb),
            memory_per_cpu_mb: given(spec.memory_per_cpu_mb),
            memory_per_gpu_mb: given(spec.memory_per_gpu_mb),
            cpus_per_gpu: spec.cpus_per_gpu,
            gres,
            gpus: GpuRequest::from_proto(spec.gpus),
            gpus_per_node: GpuRequest::from_proto(spec.gpus_per_node),
            gpus_per_task: GpuRequest::from_proto(spec.gpus_per_task),
            script: given(spec.script),
            argv: spec.argv,
            script_args: spec.script_args,
            // Left empty rather than defaulted to a shared "/tmp", where relative output paths
            // would collide: the agent gives such a job a scratch directory of its own.
            work_dir: spec.work_dir,
            stdout_path: given(spec.stdout_path),
            stderr_path: given(spec.stderr_path),
            stdin_path: given(spec.stdin_path),
            environment: spec.environment,
            time_limit: spec.time_limit.map(duration_from_wire),
            time_min: spec.time_min.map(duration_from_wire),
            qos: given(spec.qos),
            priority: given(spec.priority),
            reservation: given(spec.reservation),
            dependency: spec.dependency,
            nodelist: given(spec.nodelist),
            exclude: given(spec.exclude),
            constraint: given(spec.constraint),
            mpi: given(spec.mpi),
            distribution: given(spec.distribution),
            het_group: given(spec.het_group),
            array_spec: given(spec.array_spec),
            array_job_id: None,
            array_task_id: None,
            array_max_concurrent: None,
            requeue: spec.requeue,
            exclusive: spec.exclusive,
            hold: spec.hold,
            interactive: spec.interactive,
            srun_job: spec.srun_job,
            mail_type: spec.mail_type,
            mail_user: given(spec.mail_user),
            comment: given(spec.comment),
            wckey: given(spec.wckey),
            container_image: given(spec.container_image),
            container_mounts,
            container_workdir: given(spec.container_workdir),
            container_name: given(spec.container_name),
            container_readonly: spec.container_readonly,
            container_mount_home: spec.container_mount_home,
            container_env: spec.container_env,
            container_entrypoint: given(spec.container_entrypoint),
            container_remap_root: spec.container_remap_root,
            container_auth_socket: spec.container_auth_socket,
            burst_buffer: given(spec.burst_buffer),
            begin_time: time_from_wire(spec.begin_time, "the begin time")?,
            deadline: time_from_wire(spec.deadline, "the deadline")?,
            spread_job: spec.spread_job,
            topology: given(spec.topology),
            switches: given(spec.req_switch).map(|count| SwitchRequest {
                count,
                max_wait_secs: spec.wait4switch,
            }),
            host_network: spec.host_network,
            privileged: spec.privileged,
            host_ipc: spec.host_ipc,
            shm_size: given(spec.shm_size),
            extra_resources: spec.extra_resources,
            open_mode: given(spec.open_mode),
            pty: spec.pty,
            submit_line: sanitize_submit_line(&spec.submit_line),
            client_keepalive: spec.client_keepalive,
            script_placement,
            k8s,
            origin: origin_from_wire(spec.origin),
        })
    }

    /// Encode the spec for a submit, by a client or to a federation peer.
    pub fn to_wire(&self) -> proto::JobSpec {
        proto::JobSpec {
            name: self.name.clone(),
            partition: self.partition.clone().unwrap_or_default(),
            account: self.account.clone().unwrap_or_default(),
            user: self.user.clone(),
            uid: self.uid,
            gid: self.gid,
            num_nodes: self.num_nodes,
            num_tasks: self.num_tasks,
            tasks_per_node: self.tasks_per_node.unwrap_or_default(),
            cpus_per_task: if self.cpus_per_task_unset {
                0
            } else {
                self.cpus_per_task
            },
            memory_per_node_mb: self.memory_per_node_mb.unwrap_or_default(),
            memory_per_cpu_mb: self.memory_per_cpu_mb.unwrap_or_default(),
            memory_per_gpu_mb: self.memory_per_gpu_mb.unwrap_or_default(),
            cpus_per_gpu: self.cpus_per_gpu,
            // Licenses included: moving them to their own field would change the order.
            gres: self.gres.clone(),
            gpus: self.gpus.as_ref().map(Into::into),
            gpus_per_node: self.gpus_per_node.as_ref().map(Into::into),
            gpus_per_task: self.gpus_per_task.as_ref().map(Into::into),
            licenses: Vec::new(),
            script: self.script.clone().unwrap_or_default(),
            argv: self.argv.clone(),
            script_args: self.script_args.clone(),
            work_dir: self.work_dir.clone(),
            stdout_path: self.stdout_path.clone().unwrap_or_default(),
            stderr_path: self.stderr_path.clone().unwrap_or_default(),
            stdin_path: self.stdin_path.clone().unwrap_or_default(),
            environment: self.environment.clone(),
            time_limit: self.time_limit.map(duration_to_wire),
            time_min: self.time_min.map(duration_to_wire),
            qos: self.qos.clone().unwrap_or_default(),
            // 0 encodes "unset", which `Job::new` resolves to the default, not a base of zero.
            priority: self.priority.unwrap_or_default(),
            reservation: self.reservation.clone().unwrap_or_default(),
            dependency: self.dependency.clone(),
            nodelist: self.nodelist.clone().unwrap_or_default(),
            exclude: self.exclude.clone().unwrap_or_default(),
            constraint: self.constraint.clone().unwrap_or_default(),
            mpi: self.mpi.clone().unwrap_or_default(),
            distribution: self.distribution.clone().unwrap_or_default(),
            het_group: self.het_group.unwrap_or_default(),
            array_spec: self.array_spec.clone().unwrap_or_default(),
            requeue: self.requeue,
            exclusive: self.exclusive,
            hold: self.hold,
            interactive: self.interactive,
            srun_job: self.srun_job,
            mail_type: self.mail_type.clone(),
            mail_user: self.mail_user.clone().unwrap_or_default(),
            comment: self.comment.clone().unwrap_or_default(),
            wckey: self.wckey.clone().unwrap_or_default(),
            container_image: self.container_image.clone().unwrap_or_default(),
            container_mounts: self.container_mounts.clone(),
            container_workdir: self.container_workdir.clone().unwrap_or_default(),
            container_name: self.container_name.clone().unwrap_or_default(),
            container_readonly: self.container_readonly,
            container_mount_home: self.container_mount_home,
            container_env: self.container_env.clone(),
            container_entrypoint: self.container_entrypoint.clone().unwrap_or_default(),
            container_remap_root: self.container_remap_root,
            container_auth_socket: self.container_auth_socket,
            burst_buffer: self.burst_buffer.clone().unwrap_or_default(),
            begin_time: self.begin_time.map(time_to_wire),
            deadline: self.deadline.map(time_to_wire),
            spread_job: self.spread_job,
            topology: self.topology.clone().unwrap_or_default(),
            req_switch: self.switches.map_or(0, |switches| switches.count),
            wait4switch: self.switches.and_then(|switches| switches.max_wait_secs),
            host_network: self.host_network,
            privileged: self.privileged,
            host_ipc: self.host_ipc,
            shm_size: self.shm_size.clone().unwrap_or_default(),
            extra_resources: self.extra_resources.clone(),
            open_mode: self.open_mode.clone().unwrap_or_default(),
            pty: self.pty,
            // Terminal state of the submitting client, which no stored spec keeps.
            initial_winsize: None,
            submit_line: self.submit_line.clone().unwrap_or_default(),
            client_keepalive: self.client_keepalive,
            script_placement: ScriptPlacement::to_wire(self.script_placement),
            k8s: self.k8s.as_ref().map(k8s_to_wire),
            origin: origin_to_wire(self.origin).into(),
        }
    }

    /// Encode the copy another cluster's controller receives. It applies its own rules to it, as to
    /// any submission, and refuses `-c` beside CPUs per GPU.
    pub fn to_peer_wire(&self) -> proto::JobSpec {
        let mut wire = self.to_wire();
        // A stored job has both only because this controller filled in what `-c` defaults to.
        if self.cpus_per_gpu.is_some() {
            wire.cpus_per_task = 0;
        }
        // A default limit can be below the minimum, which the peer would refuse.
        if let (Some(minimum), Some(limit)) = (self.time_min, self.time_limit) {
            wire.time_min = Some(duration_to_wire(minimum.min(limit)));
        }
        // The peer's operator has no SpurJob for it, so it could never launch it.
        wire.origin = proto::JobOrigin::Client.into();
        wire
    }

    /// Encode the copy one node's agent launches.
    pub fn to_agent_wire(&self, copy: &AgentCopy<'_>) -> proto::JobSpec {
        let wire = self.to_wire();
        let mut gres = wire.gres;
        gres.retain(|entry| entry != "gpu" && !entry.starts_with("gpu:"));
        if copy.node_gpu_count > 0 {
            let demand = resolve_gpu_demand(self).ok();
            gres.push(match demand.as_ref().and_then(|d| d.gpu_type()) {
                Some(gpu_type) => format!("gpu:{gpu_type}:{}", copy.node_gpu_count),
                None => format!("gpu:{}", copy.node_gpu_count),
            });
        }

        proto::JobSpec {
            // The agent exports the count the job runs with, never "not given".
            cpus_per_task: self.cpus_per_task,
            nodelist: copy.allocated_nodelist.to_owned(),
            // `gres` carries this node's share; the request itself is a scheduling input.
            gres,
            gpus: None,
            gpus_per_node: None,
            gpus_per_task: None,
            // The agent runs the job's script; the controller alone drives the cluster.
            k8s: None,
            ..wire
        }
    }
}

/// Checked whether or not there is an image: the Kubernetes agent runs an image-less job in a
/// default image and applies its mounts.
pub fn normalize_mounts(mounts: &[String]) -> Result<Vec<String>, WireError> {
    crate::container_mount::normalize(mounts).map_err(|e| WireError::ContainerMounts(e.to_string()))
}

/// The wire cannot leave a plain scalar out, so its default stands for "not given".
fn given<T: Default + PartialEq>(value: T) -> Option<T> {
    (value != T::default()).then_some(value)
}

/// Saturates where `Duration::seconds` panics, so `check_time_limit` refuses such a limit like any
/// other that is out of range.
pub fn duration_from_wire(duration: prost_types::Duration) -> chrono::Duration {
    let out_of_range = if duration.seconds < 0 {
        chrono::Duration::MIN
    } else {
        chrono::Duration::MAX
    };
    chrono::Duration::try_seconds(duration.seconds).unwrap_or(out_of_range)
}

fn duration_to_wire(duration: chrono::Duration) -> prost_types::Duration {
    prost_types::Duration {
        seconds: duration.num_seconds(),
        nanos: 0,
    }
}

fn time_from_wire(
    time: Option<prost_types::Timestamp>,
    what: &'static str,
) -> Result<Option<DateTime<Utc>>, WireError> {
    time.map(|t| {
        DateTime::from_timestamp(t.seconds, t.nanos as u32).ok_or(WireError::TimeOutOfRange(what))
    })
    .transpose()
}

fn time_to_wire(time: DateTime<Utc>) -> prost_types::Timestamp {
    prost_types::Timestamp {
        seconds: time.timestamp(),
        nanos: time.timestamp_subsec_nanos() as i32,
    }
}

fn k8s_from_wire(spec: proto::K8sClusterSpec) -> Result<K8sJobSpec, WireError> {
    let distro = match spec.distro.as_str() {
        "" | "k0s" => K8sDistro::K0s,
        _ => return Err(WireError::K8sDistro(spec.distro)),
    };
    Ok(K8sJobSpec {
        name: spec.name,
        distro,
        control_plane: spec.control_plane.max(1),
        // Only the controller may set it, so it has no wire field and no client can claim it.
        submit_grant_unverifiable: false,
    })
}

fn k8s_to_wire(spec: &K8sJobSpec) -> proto::K8sClusterSpec {
    proto::K8sClusterSpec {
        name: spec.name.clone(),
        distro: spec.distro.as_str().to_owned(),
        control_plane: spec.control_plane,
    }
}

/// An origin that only a newer version knows counts as not given.
fn origin_from_wire(origin: i32) -> Option<JobOrigin> {
    match proto::JobOrigin::try_from(origin) {
        Ok(proto::JobOrigin::Client) => Some(JobOrigin::Client),
        Ok(proto::JobOrigin::K8sOperator) => Some(JobOrigin::K8sOperator),
        Ok(proto::JobOrigin::Unspecified) | Err(_) => None,
    }
}

fn origin_to_wire(origin: Option<JobOrigin>) -> proto::JobOrigin {
    match origin {
        Some(JobOrigin::Client) => proto::JobOrigin::Client,
        Some(JobOrigin::K8sOperator) => proto::JobOrigin::K8sOperator,
        None => proto::JobOrigin::Unspecified,
    }
}

/// Neutralize characters that would rewrite an operator's terminal or reorder
/// the rendered text, and bound the length. Controls become spaces rather than
/// vanishing, so `--wrap $'a\nb'` cannot silently render as one token.
fn sanitize_submit_line(raw: &str) -> Option<String> {
    let mut cleaned = String::new();
    for c in raw.chars() {
        let c = if c.is_control() || is_format_char(c) {
            ' '
        } else {
            c
        };
        if cleaned.len() + c.len_utf8() > MAX_SUBMIT_LINE_BYTES {
            cleaned.push('…');
            break;
        }
        cleaned.push(c);
    }
    let trimmed = cleaned.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// Unicode `Cf`: bidi overrides and zero-width joiners render deceptively but
/// are not `char::is_control`.
fn is_format_char(c: char) -> bool {
    matches!(c, '\u{00ad}' | '\u{061c}' | '\u{180e}' | '\u{200b}'..='\u{200f}'
        | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2064}' | '\u{2066}'..='\u{206f}'
        | '\u{feff}' | '\u{fff9}'..='\u{fffb}' | '\u{110bd}' | '\u{110cd}'
        | '\u{13430}'..='\u{1343f}' | '\u{1bca0}'..='\u{1bca3}'
        | '\u{1d173}'..='\u{1d17a}' | '\u{e0000}'..='\u{e007f}')
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashMap};

    use super::*;
    use crate::launch_contract::Column;
    use crate::launch_kind::LaunchKind;
    use crate::time_limit::{check_time_limit, TimeLimitError};

    fn json(spec: &JobSpec) -> serde_json::Value {
        serde_json::to_value(spec).expect("JobSpec serializes")
    }

    fn decoded(spec: proto::JobSpec) -> JobSpec {
        JobSpec::from_wire(spec).expect("a valid spec")
    }

    fn map(key: &str) -> HashMap<String, String> {
        [(key.to_string(), "value".to_string())].into()
    }

    /// Every field the wire carries, set to something other than its default. A literal with no
    /// `..Default::default()`: a new field does not compile until it is placed here.
    fn every_wire_field_set() -> JobSpec {
        let time = |seconds| DateTime::from_timestamp(seconds, 250_000_000);
        JobSpec {
            submitted_at: None,
            name: "train".into(),
            partition: Some("gpu".into()),
            account: Some("research".into()),
            user: "alice".into(),
            uid: 1001,
            gid: 1002,
            num_nodes: 2,
            num_tasks: 8,
            tasks_per_node: Some(4),
            cpus_per_task: 3,
            memory_per_node_mb: Some(1024),
            memory_per_cpu_mb: Some(512),
            memory_per_gpu_mb: Some(2048),
            cpus_per_gpu: Some(6),
            cpus_per_task_unset: false,
            gres: vec!["nic:1".into(), "license:matlab:1".into()],
            gpus: Some(GpuRequest::new(4, Some("mi300x".into()))),
            gpus_per_node: Some(GpuRequest::new(2, None)),
            gpus_per_task: Some(GpuRequest::new(1, None)),
            script: Some("#!/bin/bash\ntrue\n".into()),
            argv: vec!["true".into()],
            script_args: vec!["one".into()],
            work_dir: "/scratch".into(),
            stdout_path: Some("out".into()),
            stderr_path: Some("err".into()),
            stdin_path: Some("in".into()),
            environment: map("PATH"),
            time_limit: Some(chrono::Duration::seconds(90)),
            time_min: Some(chrono::Duration::seconds(30)),
            qos: Some("high".into()),
            priority: Some(7),
            reservation: Some("maint".into()),
            dependency: vec!["afterok:1".into()],
            nodelist: Some("n[1-2]".into()),
            exclude: Some("n3".into()),
            constraint: Some("mi300x".into()),
            mpi: Some("pmix".into()),
            distribution: Some("cyclic".into()),
            het_group: Some(1),
            array_spec: Some("0-9".into()),
            array_job_id: None,
            array_task_id: None,
            array_max_concurrent: None,
            requeue: true,
            exclusive: true,
            hold: true,
            interactive: true,
            srun_job: true,
            mail_type: vec!["END".into()],
            mail_user: Some("alice@example.com".into()),
            comment: Some("a comment".into()),
            wckey: Some("key".into()),
            container_image: Some("img.sqsh".into()),
            container_mounts: vec!["/data:/data:ro".into()],
            container_workdir: Some("/work".into()),
            container_name: Some("named".into()),
            container_readonly: true,
            container_mount_home: true,
            container_env: map("INSIDE"),
            container_entrypoint: Some("setup".into()),
            container_remap_root: true,
            container_auth_socket: true,
            burst_buffer: Some("stage_in:cp".into()),
            begin_time: time(1_700_000_000),
            deadline: time(1_700_009_000),
            spread_job: true,
            topology: Some("tree".into()),
            switches: Some(SwitchRequest {
                count: 2,
                max_wait_secs: Some(90),
            }),
            host_network: true,
            privileged: true,
            host_ipc: true,
            shm_size: Some("64Gi".into()),
            extra_resources: map("rdma/devices"),
            open_mode: Some("append".into()),
            pty: true,
            submit_line: Some("sbatch job.sh".into()),
            client_keepalive: true,
            script_placement: Some(ScriptPlacement::BatchHost),
            k8s: Some(K8sJobSpec {
                name: "dev".into(),
                distro: K8sDistro::K0s,
                control_plane: 3,
                submit_grant_unverifiable: false,
            }),
            origin: Some(JobOrigin::K8sOperator),
        }
    }

    #[test]
    fn a_spec_survives_the_wire() {
        let spec = every_wire_field_set();
        assert_eq!(json(&decoded(spec.to_wire())), json(&spec));
    }

    /// Each field's `Debug` text. JSON has no key for an unset field marked `skip_serializing_if`,
    /// so a fixture that forgot one would go unnoticed.
    fn fields(spec: &JobSpec) -> BTreeMap<String, String> {
        let is_name = |text: &str| text.chars().all(|c| c.is_alphanumeric() || c == '_');
        let mut fields: BTreeMap<String, String> = BTreeMap::new();
        let mut field = None;
        for line in format!("{spec:#?}").lines() {
            let name = line
                .strip_prefix("    ")
                .and_then(|line| line.split_once(": "))
                .map(|(name, _)| name)
                .filter(|name| is_name(name));
            field = name.map(str::to_owned).or(field);
            if let Some(field) = &field {
                fields.entry(field.clone()).or_default().push_str(line);
            }
        }
        fields
    }

    #[test]
    fn the_round_trip_fixture_sets_every_field_the_wire_carries() {
        let default = fields(&JobSpec::default());
        let unset: Vec<String> = fields(&every_wire_field_set())
            .into_iter()
            .filter(|(field, text)| default.get(field) == Some(text))
            .map(|(field, _)| field)
            .collect();
        // Not on the wire: the controller sets them, or for `cpus_per_task_unset`, a 0 stands for it.
        assert_eq!(
            unset,
            [
                "array_job_id",
                "array_max_concurrent",
                "array_task_id",
                "cpus_per_task_unset",
                "submitted_at"
            ]
        );
    }

    /// The fixture as it is sent, written out: a round trip does not notice two fields swapped in
    /// both directions.
    #[test]
    fn every_field_is_sent_under_its_own_name() {
        let duration = |seconds| Some(prost_types::Duration { seconds, nanos: 0 });
        let time = |seconds| {
            Some(prost_types::Timestamp {
                seconds,
                nanos: 250_000_000,
            })
        };
        let gpus = |count, gpu_type: &str| {
            Some(proto::GpuRequest {
                count,
                gpu_type: gpu_type.into(),
            })
        };
        let expected = proto::JobSpec {
            name: "train".into(),
            partition: "gpu".into(),
            account: "research".into(),
            user: "alice".into(),
            uid: 1001,
            gid: 1002,
            num_nodes: 2,
            num_tasks: 8,
            tasks_per_node: 4,
            cpus_per_task: 3,
            memory_per_node_mb: 1024,
            memory_per_cpu_mb: 512,
            memory_per_gpu_mb: 2048,
            cpus_per_gpu: Some(6),
            gres: vec!["nic:1".into(), "license:matlab:1".into()],
            licenses: Vec::new(),
            gpus: gpus(4, "mi300x"),
            gpus_per_node: gpus(2, ""),
            gpus_per_task: gpus(1, ""),
            script: "#!/bin/bash\ntrue\n".into(),
            argv: vec!["true".into()],
            script_args: vec!["one".into()],
            work_dir: "/scratch".into(),
            stdout_path: "out".into(),
            stderr_path: "err".into(),
            stdin_path: "in".into(),
            environment: map("PATH"),
            time_limit: duration(90),
            time_min: duration(30),
            qos: "high".into(),
            priority: 7,
            reservation: "maint".into(),
            dependency: vec!["afterok:1".into()],
            nodelist: "n[1-2]".into(),
            exclude: "n3".into(),
            constraint: "mi300x".into(),
            mpi: "pmix".into(),
            distribution: "cyclic".into(),
            het_group: 1,
            array_spec: "0-9".into(),
            requeue: true,
            exclusive: true,
            hold: true,
            interactive: true,
            srun_job: true,
            mail_type: vec!["END".into()],
            mail_user: "alice@example.com".into(),
            comment: "a comment".into(),
            wckey: "key".into(),
            container_image: "img.sqsh".into(),
            container_mounts: vec!["/data:/data:ro".into()],
            container_workdir: "/work".into(),
            container_name: "named".into(),
            container_readonly: true,
            container_mount_home: true,
            container_env: map("INSIDE"),
            container_entrypoint: "setup".into(),
            container_remap_root: true,
            container_auth_socket: true,
            burst_buffer: "stage_in:cp".into(),
            begin_time: time(1_700_000_000),
            deadline: time(1_700_009_000),
            spread_job: true,
            topology: "tree".into(),
            req_switch: 2,
            wait4switch: Some(90),
            host_network: true,
            privileged: true,
            host_ipc: true,
            shm_size: "64Gi".into(),
            extra_resources: map("rdma/devices"),
            open_mode: "append".into(),
            pty: true,
            initial_winsize: None,
            submit_line: "sbatch job.sh".into(),
            client_keepalive: true,
            script_placement: "batch-host".into(),
            k8s: Some(proto::K8sClusterSpec {
                name: "dev".into(),
                distro: "k0s".into(),
                control_plane: 3,
            }),
            origin: proto::JobOrigin::K8sOperator.into(),
        };
        assert_eq!(every_wire_field_set().to_wire(), expected);
    }

    /// The fixture sets every flag, so it cannot tell one from another.
    #[test]
    fn each_flag_is_sent_and_read_as_itself() {
        type Flag = (fn(&mut JobSpec) -> &mut bool, fn(&proto::JobSpec) -> bool);
        let flags: [Flag; 15] = [
            (|spec| &mut spec.requeue, |wire| wire.requeue),
            (|spec| &mut spec.exclusive, |wire| wire.exclusive),
            (|spec| &mut spec.hold, |wire| wire.hold),
            (|spec| &mut spec.interactive, |wire| wire.interactive),
            (|spec| &mut spec.srun_job, |wire| wire.srun_job),
            (|spec| &mut spec.pty, |wire| wire.pty),
            (
                |spec| &mut spec.client_keepalive,
                |wire| wire.client_keepalive,
            ),
            (|spec| &mut spec.spread_job, |wire| wire.spread_job),
            (|spec| &mut spec.host_network, |wire| wire.host_network),
            (|spec| &mut spec.host_ipc, |wire| wire.host_ipc),
            (|spec| &mut spec.privileged, |wire| wire.privileged),
            (
                |spec| &mut spec.container_readonly,
                |wire| wire.container_readonly,
            ),
            (
                |spec| &mut spec.container_mount_home,
                |wire| wire.container_mount_home,
            ),
            (
                |spec| &mut spec.container_remap_root,
                |wire| wire.container_remap_root,
            ),
            (
                |spec| &mut spec.container_auth_socket,
                |wire| wire.container_auth_socket,
            ),
        ];
        for (set, (field, _)) in flags.iter().enumerate() {
            let mut spec = JobSpec::default();
            for (field, _) in &flags {
                *field(&mut spec) = false;
            }
            *field(&mut spec) = true;

            let wire = spec.to_wire();
            for (other, (_, sent)) in flags.iter().enumerate() {
                assert_eq!(
                    sent(&wire),
                    other == set,
                    "flag {other} with flag {set} set"
                );
            }
            assert_eq!(json(&decoded(wire)), json(&spec), "flag {set}");
        }
    }

    #[test]
    fn a_default_spec_survives_the_wire() {
        let spec = JobSpec::default();
        assert_eq!(json(&decoded(spec.to_wire())), json(&spec));
    }

    #[test]
    fn the_cluster_grant_flag_never_crosses_the_wire() {
        let mut spec = Column {
            kind: LaunchKind::Batch,
            cluster: true,
        }
        .reference_spec();
        spec.k8s
            .as_mut()
            .expect("a cluster column")
            .submit_grant_unverifiable = true;
        let back = decoded(spec.to_wire());
        assert!(
            !back
                .k8s
                .expect("still a cluster job")
                .submit_grant_unverifiable
        );
    }

    #[test]
    fn a_clients_licenses_join_its_gres_entries() {
        let core = decoded(proto::JobSpec {
            gres: vec!["gpu:2".into()],
            licenses: vec!["matlab:1".into()],
            ..Default::default()
        });
        assert_eq!(core.gres, ["gpu:2", "license:matlab:1"]);
    }

    #[test]
    fn an_origin_is_read_as_sent_or_not_at_all() {
        use proto::JobOrigin as Wire;
        let known = [
            (Wire::Unspecified, None),
            (Wire::Client, Some(JobOrigin::Client)),
            (Wire::K8sOperator, Some(JobOrigin::K8sOperator)),
        ];
        let known = known.map(|(wire, origin)| (i32::from(wire), origin));
        for (origin, read) in known.into_iter().chain([(99, None)]) {
            let spec = proto::JobSpec {
                origin,
                ..Default::default()
            };
            assert_eq!(decoded(spec).origin, read, "{origin}");
        }
    }

    #[test]
    fn a_peer_gets_every_job_as_a_clients() {
        for origin in [None, Some(JobOrigin::Client), Some(JobOrigin::K8sOperator)] {
            let job = JobSpec {
                origin,
                ..Default::default()
            };
            let client = i32::from(proto::JobOrigin::Client);
            assert_eq!(job.to_peer_wire().origin, client, "{origin:?}");
        }
    }

    #[test]
    fn a_peer_gets_a_cpu_count_only_if_the_user_gave_one() {
        let job = |cpus_per_task, cpus_per_gpu| JobSpec {
            cpus_per_task,
            cpus_per_gpu,
            ..Default::default()
        };
        assert_eq!(job(1, Some(8)).to_peer_wire().cpus_per_task, 0);
        assert_eq!(job(4, None).to_peer_wire().cpus_per_task, 4);
    }

    #[test]
    fn a_peer_gets_no_minimum_above_the_limit() {
        let sent = |minimum: i64, limit: Option<i64>| {
            let job = JobSpec {
                time_min: Some(chrono::Duration::minutes(minimum)),
                time_limit: limit.map(chrono::Duration::minutes),
                ..Default::default()
            };
            let wire = job.to_peer_wire();
            wire.time_min.map(|minimum| minimum.seconds / 60)
        };
        assert_eq!(
            sent(120, Some(60)),
            Some(60),
            "the partition's default limit"
        );
        assert_eq!(sent(30, Some(60)), Some(30));
        assert_eq!(sent(120, None), Some(120));
    }

    /// REST encodes a request before the controller decodes it, and a `job_submit` hook sees the
    /// order the user wrote.
    #[test]
    fn gres_entries_keep_their_order_on_the_wire() {
        let gres = ["license:matlab:1", "gpu:2", "license:fluent:3", "nic:1"].map(String::from);
        let spec = JobSpec {
            gres: gres.to_vec(),
            ..Default::default()
        };
        assert_eq!(decoded(spec.to_wire()).gres, gres);
    }

    #[test]
    fn an_unset_cpus_per_task_encodes_as_zero() {
        let spec = JobSpec {
            cpus_per_task_unset: true,
            ..Default::default()
        };
        let wire = spec.to_wire();
        assert_eq!(wire.cpus_per_task, 0);
        assert!(decoded(wire).cpus_per_task_unset);
    }

    #[test]
    fn a_zero_cpus_per_task_reads_as_not_given() {
        let spec = |cpus_per_task| proto::JobSpec {
            cpus_per_task,
            ..Default::default()
        };
        let unset = decoded(spec(0));
        assert_eq!(unset.cpus_per_task, 1);
        assert!(unset.cpus_per_task_unset);
        let explicit = decoded(spec(1));
        assert_eq!(explicit.cpus_per_task, 1);
        assert!(
            !explicit.cpus_per_task_unset,
            "an old client's 1 is explicit"
        );
    }

    #[test]
    fn an_absent_task_count_means_one_task_per_node() {
        let core = decoded(proto::JobSpec {
            num_nodes: 4,
            num_tasks: 0,
            ..Default::default()
        });
        assert_eq!(core.num_tasks, 4);
        assert_eq!(core.effective_num_nodes(), 4);
    }

    #[test]
    fn an_explicit_single_task_is_kept() {
        let core = decoded(proto::JobSpec {
            num_nodes: 4,
            num_tasks: 1,
            ..Default::default()
        });
        assert_eq!(core.num_tasks, 1);
        assert_eq!(core.effective_num_nodes(), 1);
    }

    #[test]
    fn gpu_demand_is_not_judged_before_the_node_count_is_final() {
        let spec = proto::JobSpec {
            num_nodes: 4,
            num_tasks: 1,
            gpus: Some(proto::GpuRequest {
                count: 2,
                gpu_type: String::new(),
            }),
            ..Default::default()
        };
        assert!(JobSpec::from_wire(spec).is_ok());
    }

    #[test]
    fn a_limit_no_duration_can_hold_is_decoded_for_the_check_to_refuse() {
        for (seconds, refusal) in [
            (i64::MAX, TimeLimitError::TooLong),
            (i64::MIN, TimeLimitError::Negative),
        ] {
            let sent = Some(prost_types::Duration { seconds, nanos: 0 });
            let core = decoded(proto::JobSpec {
                time_limit: sent,
                time_min: sent,
                ..Default::default()
            });
            for limit in [core.time_limit, core.time_min] {
                assert_eq!(limit.map(check_time_limit), Some(Err(refusal)));
            }
        }
    }

    /// Read as now, the one would start the job at once and the other end it at once.
    #[test]
    fn an_out_of_range_date_is_refused_instead_of_read_as_now() {
        let date = |seconds, nanos| Some(prost_types::Timestamp { seconds, nanos });
        for date in [date(i64::MAX, 0), date(i64::MIN, 0), date(0, -1)] {
            let begin = JobSpec::from_wire(proto::JobSpec {
                begin_time: date,
                ..Default::default()
            });
            assert_eq!(
                begin.unwrap_err(),
                WireError::TimeOutOfRange("the begin time")
            );
            let deadline = JobSpec::from_wire(proto::JobSpec {
                deadline: date,
                ..Default::default()
            });
            assert_eq!(
                deadline.unwrap_err(),
                WireError::TimeOutOfRange("the deadline")
            );
        }
    }

    #[test]
    fn a_comma_mount_list_becomes_separate_mounts() {
        let core = decoded(proto::JobSpec {
            container_image: "img.sqsh".into(),
            container_mounts: vec!["/data:/data,/models:/models:ro".into(), "tmpfs:/c".into()],
            ..Default::default()
        });
        assert_eq!(
            core.container_mounts,
            ["/data:/data", "/models:/models:ro", "tmpfs:/c"]
        );
    }

    #[test]
    fn a_malformed_mount_is_named_with_or_without_an_image() {
        for image in ["img.sqsh", ""] {
            let message = JobSpec::from_wire(proto::JobSpec {
                container_image: image.into(),
                container_mounts: vec!["/data:/data,/scratch".into()],
                ..Default::default()
            })
            .unwrap_err()
            .to_string();
            assert!(
                message.starts_with("--container-mounts: ") && message.contains("'/scratch'"),
                "{message}"
            );
        }
        let imageless = decoded(proto::JobSpec {
            container_mounts: vec!["tmpfs :/c:size=1M".into()],
            ..Default::default()
        });
        assert_eq!(imageless.container_mounts, ["tmpfs:/c:size=1M"]);
    }

    #[test]
    fn the_requested_script_placement_is_decoded() {
        let spec = |script_placement: &str| proto::JobSpec {
            script_placement: script_placement.into(),
            ..Default::default()
        };
        assert_eq!(
            decoded(spec("")).script_placement,
            None,
            "unset leaves it to the cluster default"
        );
        for placement in ScriptPlacement::ALL {
            assert_eq!(
                decoded(spec(placement.as_str())).script_placement,
                Some(placement)
            );
        }
        let err = JobSpec::from_wire(spec("bogus")).unwrap_err();
        assert!(matches!(err, WireError::ScriptPlacement(_)), "{err:?}");
        assert!(err.to_string().contains("batch-host"), "{err}");
    }

    fn cluster_spec(distro: &str, control_plane: u32) -> proto::JobSpec {
        proto::JobSpec {
            k8s: Some(proto::K8sClusterSpec {
                name: "dev".into(),
                distro: distro.into(),
                control_plane,
            }),
            ..Default::default()
        }
    }

    #[test]
    fn a_cluster_request_fills_in_what_the_client_left_out() {
        let k8s = |distro, control_plane| decoded(cluster_spec(distro, control_plane)).k8s;
        assert_eq!(k8s("", 3), k8s("k0s", 3));
        assert_eq!(k8s("k0s", 0).map(|k| k.control_plane), Some(1));
        assert_eq!(decoded(proto::JobSpec::default()).k8s, None);
    }

    #[test]
    fn an_unknown_distribution_is_refused_in_the_clis_words() {
        assert_eq!(
            JobSpec::from_wire(cluster_spec("k3s", 1))
                .unwrap_err()
                .to_string(),
            "unsupported Kubernetes distribution \"k3s\"; the only accepted value is k0s"
        );
    }

    fn agent_copy(spec: &JobSpec, node_gpu_count: u32) -> proto::JobSpec {
        spec.to_agent_wire(&AgentCopy {
            allocated_nodelist: "n7,n8",
            node_gpu_count,
        })
    }

    #[test]
    fn an_agent_copy_carries_no_cluster_request() {
        let spec = every_wire_field_set();
        assert!(spec.to_wire().k8s.is_some());
        assert!(agent_copy(&spec, 0).k8s.is_none());
    }

    #[test]
    fn an_agent_copy_names_the_allocation_and_this_nodes_gpus() {
        let spec = JobSpec {
            nodelist: Some("n[1-9]".into()),
            gres: vec!["nic:1".into(), "license:matlab:1".into()],
            gpus_per_node: Some(GpuRequest::new(4, Some("mi300x".into()))),
            ..Default::default()
        };
        let wire = agent_copy(&spec, 2);
        assert_eq!(wire.nodelist, "n7,n8");
        assert_eq!(wire.gres, ["nic:1", "license:matlab:1", "gpu:mi300x:2"]);
        assert_eq!(
            (wire.gpus, wire.gpus_per_node, wire.gpus_per_task),
            (None, None, None)
        );
    }

    #[test]
    fn an_agent_copy_replaces_a_requested_gpu_gres_entry() {
        let spec = |gres: &str| JobSpec {
            gres: vec![gres.into()],
            ..Default::default()
        };
        assert_eq!(agent_copy(&spec("gpu:mi300x:8"), 3).gres, ["gpu:mi300x:3"]);
        assert_eq!(agent_copy(&spec("gpu"), 1).gres, ["gpu:1"]);
        assert!(agent_copy(&spec("gpu:2"), 0).gres.is_empty());
    }

    #[test]
    fn an_agent_copy_carries_the_cpus_per_task_the_job_runs_with() {
        let spec = JobSpec {
            cpus_per_task_unset: true,
            ..Default::default()
        };
        assert_eq!(agent_copy(&spec, 0).cpus_per_task, 1);
    }

    #[test]
    fn a_submit_line_is_sanitized_as_it_is_decoded() {
        let stored = |line: &str| {
            decoded(proto::JobSpec {
                submit_line: line.into(),
                ..Default::default()
            })
            .submit_line
        };
        assert_eq!(stored(""), None);
        assert_eq!(stored("sbatch job.sh").as_deref(), Some("sbatch job.sh"));
        // The escape must be neutralized on the way in, not just by the printer.
        assert_eq!(
            stored("sbatch \u{1b}[2Kjob.sh").as_deref(),
            Some("sbatch  [2Kjob.sh")
        );
    }

    #[test]
    fn sanitize_submit_line_neutralizes_terminal_control_characters() {
        // A client-asserted field printed straight to an operator's terminal.
        assert_eq!(
            sanitize_submit_line("sbatch \u{1b}[2Kjob.sh"),
            Some("sbatch  [2Kjob.sh".to_string())
        );
        // Bidi override renders deceptively but is not char::is_control.
        assert_eq!(
            sanitize_submit_line("sbatch \u{202e}job.sh"),
            Some("sbatch  job.sh".to_string())
        );
        assert_eq!(sanitize_submit_line("\u{1b}\u{7}"), None);
    }

    #[test]
    fn sanitize_submit_line_replaces_controls_rather_than_joining_tokens() {
        // Deleting the newline would render `a b` as the single token `ab`.
        assert_eq!(
            sanitize_submit_line("sbatch --wrap 'a\nb'"),
            Some("sbatch --wrap 'a b'".to_string())
        );
    }

    #[test]
    fn sanitize_submit_line_bounds_bytes_not_chars() {
        let ascii = "x".repeat(MAX_SUBMIT_LINE_BYTES * 2);
        let out = sanitize_submit_line(&ascii).unwrap();
        assert!(out.len() <= MAX_SUBMIT_LINE_BYTES + '\u{2026}'.len_utf8());
        assert!(out.ends_with('\u{2026}'), "truncation must be visible");

        // Multibyte input is where a char-based bound silently stores ~4x the
        // budget into every Raft entry.
        let wide = "\u{4e16}".repeat(MAX_SUBMIT_LINE_BYTES);
        let out = sanitize_submit_line(&wide).unwrap();
        assert!(
            out.len() <= MAX_SUBMIT_LINE_BYTES + '\u{2026}'.len_utf8(),
            "bounded in bytes, got {}",
            out.len()
        );
    }
}
