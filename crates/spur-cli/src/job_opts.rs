// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The options sbatch, salloc and srun share, and what they say about the job. A command that
//! needs another default or help text for one changes it with `mut_arg`.

use std::collections::HashMap;
use std::fmt;
use std::time::{Duration, Instant};

use anyhow::{ensure, Context, Result};
use clap::Args;
use spur_core::gpu_request::GpuRequest;
use spur_core::job_request::{effective_ntasks, parse_memory_mb, JobRequest, Memory, Sizing};
use spur_core::resource::parse_gres;
use spur_core::time_limit::parse_requested;

use crate::input_env::InputNames;
use crate::k8s_job_opts::Layout;
use crate::opt_source::{surviving, Source, Sources};

pub(crate) const CPU_CONFLICT: &str = "--cpus-per-gpu cannot be combined with --cpus-per-task (-c)";
pub(crate) const MEM_CONFLICT: &str =
    "--mem, --mem-per-cpu, and --mem-per-gpu are mutually exclusive";

/// What the job is called, whom it is charged to and how long it may run.
#[derive(Args, Debug, Clone)]
pub struct JobOpts {
    /// Job name
    #[arg(short = 'J', long)]
    pub job_name: Option<String>,

    /// Partition
    #[arg(short = 'p', long)]
    pub partition: Option<String>,

    /// Account
    #[arg(short = 'A', long)]
    pub account: Option<String>,

    /// QoS
    #[arg(short = 'q', long)]
    pub qos: Option<String>,

    /// Target a named reservation
    #[arg(long)]
    pub reservation: Option<String>,

    /// Time limit (e.g., "4:00:00", "1-00:00:00")
    #[arg(short = 't', long)]
    pub time: Option<String>,

    /// Shortest time limit the job could do with (recorded, but --time is never lowered to it)
    #[arg(long)]
    pub time_min: Option<String>,
}

impl JobOpts {
    /// `name` is what the command calls a job without `--job-name`.
    pub(crate) fn apply(&self, request: &mut JobRequest, name: String) -> Result<()> {
        let spec = &mut request.spec;
        spec.name = self.job_name.clone().unwrap_or(name);
        spec.partition.clone_from(&self.partition);
        spec.account.clone_from(&self.account);
        spec.qos.clone_from(&self.qos);
        spec.reservation.clone_from(&self.reservation);
        spec.time_limit = time_limit("--time", self.time.as_deref())?;
        spec.time_min = time_limit("--time-min", self.time_min.as_deref())?;
        Ok(())
    }

    /// Raises a `--time` that is only a default to the `--time-min` it must leave room for.
    /// [`Self::apply`] reports a value that cannot be read.
    pub(crate) fn raise_default_time(&mut self) {
        let read = |value: &Option<String>| time_limit("--time", value.as_deref()).ok().flatten();
        let limits = read(&self.time).zip(read(&self.time_min));
        if limits.is_some_and(|(limit, minimum)| minimum > limit) {
            self.time.clone_from(&self.time_min);
        }
    }
}

fn time_limit(option: &str, value: Option<&str>) -> Result<Option<chrono::Duration>> {
    let limit = value.map(|value| parse_requested(option, value));
    Ok(limit.transpose()?.flatten())
}

/// Which nodes the job may use.
#[derive(Args, Debug, Clone)]
pub struct PlacementOpts {
    /// Node list
    #[arg(short = 'w', long, overrides_with = "nodefile")]
    pub nodelist: Option<String>,

    /// Read the node list from a file
    #[arg(short = 'F', long, overrides_with = "nodelist")]
    pub nodefile: Option<String>,

    /// Exclude nodes
    #[arg(short = 'x', long)]
    pub exclude: Option<String>,

    /// Required node features and GPU predicates: gpu.<field><op><value>, same(gpu.<field>)
    #[arg(short = 'C', long)]
    pub constraint: Option<String>,

    /// Most leaf switches for the allocation, and the longest to wait for them (count[@time])
    #[arg(long)]
    pub switches: Option<String>,
}

impl PlacementOpts {
    /// Replaces `--nodefile`, or a `--nodelist` that names a file, with the nodes in it.
    pub(crate) fn read_nodefile(&mut self) -> Result<()> {
        self.nodelist = crate::nodelist::resolve(self.nodelist.take(), self.nodefile.take())?;
        Ok(())
    }

    pub(crate) fn apply(&self, request: &mut JobRequest) -> Result<()> {
        let spec = &mut request.spec;
        spec.nodelist.clone_from(&self.nodelist);
        spec.exclude.clone_from(&self.exclude);
        spec.constraint.clone_from(&self.constraint);
        spec.switches = crate::switches::parse(self.switches.as_deref())?;
        Ok(())
    }
}

/// How much of the nodes the job needs.
#[derive(Args, Debug, Clone)]
pub struct ResourceOpts {
    /// Number of nodes
    #[arg(short = 'N', long, default_value = "1")]
    pub nodes: u32,

    /// Number of tasks (default: one per node)
    #[arg(short = 'n', long)]
    pub ntasks: Option<u32>,

    /// Tasks per node
    #[arg(long)]
    pub ntasks_per_node: Option<u32>,

    /// CPUs per task
    #[arg(short = 'c', long, value_parser = clap::value_parser!(u32).range(1..))]
    pub cpus_per_task: Option<u32>,

    /// Memory per node (e.g., "4G", "4096M", "4096")
    #[arg(long)]
    pub mem: Option<String>,

    /// Memory per CPU
    #[arg(long)]
    pub mem_per_cpu: Option<String>,

    /// CPUs per allocated GPU
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
    pub cpus_per_gpu: Option<u32>,

    /// Memory per allocated GPU (e.g., "8G")
    #[arg(long)]
    pub mem_per_gpu: Option<String>,

    /// Generic resources (e.g., "gpu:4", "gpu:mi300x:8")
    // Matches Slurm: `value_delimiter` keeps a single comma-list cumulative,
    // while `overrides_with` makes a repeated --gres replace instead of append.
    #[arg(long, value_delimiter = ',', overrides_with = "gres")]
    pub gres: Vec<String>,

    /// GPUs total across the job (e.g., "4" or "mi300x:4")
    #[arg(short = 'G', long)]
    pub gpus: Option<String>,

    /// GPUs per node
    #[arg(long)]
    pub gpus_per_node: Option<String>,

    /// GPUs per task
    #[arg(long)]
    pub gpus_per_task: Option<String>,

    /// Exclusive node access
    #[arg(long)]
    pub exclusive: bool,
}

impl ResourceOpts {
    /// Resolves the options that exclude each other with Slurm's option-source rule: of `-c` and
    /// `--cpus-per-gpu`, and of the `--mem*` forms, one at most is left.
    pub(crate) fn settle_conflicts(&mut self, sources: &Sources, names: &InputNames) -> Result<()> {
        let of = |id| sources.get(id);

        let cpus = [of("cpus_per_task"), of("cpus_per_gpu")];
        let keep = surviving(&cpus, CPU_CONFLICT, names.cpu_conflict)?;
        self.cpus_per_task = self.cpus_per_task.filter(|_| keep[0]);
        self.cpus_per_gpu = self.cpus_per_gpu.filter(|_| keep[1]);

        let memory = [of("mem"), of("mem_per_cpu"), of("mem_per_gpu")];
        let keep = surviving(&memory, MEM_CONFLICT, names.mem_conflict)?;
        let forms = [&mut self.mem, &mut self.mem_per_cpu, &mut self.mem_per_gpu];
        for (form, keep) in forms.into_iter().zip(keep) {
            if !keep {
                *form = None;
            }
        }
        // Both together reserve the per-node count on every node. Slurm only caps the tasks there.
        if of("ntasks").is_explicit() && of("ntasks_per_node") == Source::Env {
            self.ntasks_per_node = None;
        }
        self.settle_gpus(sources, names.gpu_conflict)
    }

    /// The validator takes one GPU request, so one that was asked for drops the environment's.
    /// Whether two that were asked for conflict is left to the validator.
    fn settle_gpus(&mut self, sources: &Sources, env_conflict: &str) -> Result<()> {
        let explicit = |id| sources.get(id).is_explicit();
        let in_gres = self.gres.iter().any(|entry| gres_gpus(entry).is_some());
        let counts = ["gpus", "gpus_per_node", "gpus_per_task"];
        let asked_for = in_gres && explicit("gres") || counts.into_iter().any(explicit);
        if !asked_for {
            ensure!(self.gpu_requests() <= 1, "{env_conflict}");
            return Ok(());
        }

        let from_env = |id| sources.get(id) == Source::Env;
        self.gpus.take_if(|_| from_env("gpus"));
        self.gpus_per_node.take_if(|_| from_env("gpus_per_node"));
        self.gpus_per_task.take_if(|_| from_env("gpus_per_task"));
        if from_env("gres") {
            self.gres.retain(|entry| gres_gpus(entry).is_none());
        }
        Ok(())
    }

    /// How many of the options ask for GPUs. Zero GPUs is not a request.
    fn gpu_requests(&self) -> usize {
        let counts = [&self.gpus, &self.gpus_per_node, &self.gpus_per_task];
        let asks = |count: &&Option<String>| matches!(gpu_request(count.as_deref()), Ok(Some(_)));
        let gres = self.gres.iter().filter_map(|entry| gres_gpus(entry));
        counts.into_iter().filter(asks).count() + usize::from(gres.max() > Some(0))
    }

    /// What a cluster job's flags are validated against.
    pub(crate) fn layout(&self) -> Layout {
        let tasks = effective_ntasks(self.ntasks, self.ntasks_per_node, self.nodes);
        Layout::new(self.nodes, tasks, self.ntasks_per_node)
    }

    pub(crate) fn apply(&self, request: &mut JobRequest) -> Result<()> {
        request.sizing = Sizing {
            nodes: Some(self.nodes),
            ntasks: self.ntasks,
            ntasks_per_node: self.ntasks_per_node,
            cpus_per_task: self.cpus_per_task,
        };
        request.memory = self.memory()?;
        let spec = &mut request.spec;
        spec.cpus_per_gpu = self.cpus_per_gpu;
        spec.exclusive = self.exclusive;
        // A total, a per-node and a per-task count stay apart, so that the controller can tell them
        // from each other. A `gpu` entry of `--gres` counts per node.
        spec.gres.clone_from(&self.gres);
        spec.gpus = gpu_request(self.gpus.as_deref())?;
        spec.gpus_per_node = gpu_request(self.gpus_per_node.as_deref())?;
        spec.gpus_per_task = gpu_request(self.gpus_per_task.as_deref())?;
        Ok(())
    }

    /// The one memory form that `settle_conflicts` leaves.
    fn memory(&self) -> Result<Option<Memory>> {
        let mb = |value: &Option<String>| value.as_deref().map(parse_memory_mb).transpose();
        if let Some(mb) = mb(&self.mem)? {
            return Ok(Some(Memory::PerNode(mb)));
        }
        if let Some(mb) = mb(&self.mem_per_cpu)? {
            return Ok(Some(Memory::PerCpu(mb)));
        }
        Ok(mb(&self.mem_per_gpu)?.map(Memory::PerGpu))
    }
}

/// The GPUs per node that a `--gres` entry asks for, or `None` if it is about something else.
fn gres_gpus(entry: &str) -> Option<u32> {
    let (name, _, count) = parse_gres(entry)?;
    (name == "gpu").then_some(count)
}

/// `"4"`, `"mi300x:4"`, or `"mi300x"` for one of them. Zero asks for no GPU.
fn gpu_request(value: Option<&str>) -> Result<Option<GpuRequest>> {
    let Some(value) = value else {
        return Ok(None);
    };
    GpuRequest::parse_flag(value).with_context(|| format!("invalid GPU specification '{value}'"))
}

/// `--licenses` as the `gres` entries a job spec keeps them in.
pub(crate) fn license_gres(licenses: &[String]) -> impl Iterator<Item = String> + '_ {
    let prefix = spur_core::job_wire::LICENSE_GRES_PREFIX;
    licenses
        .iter()
        .map(move |license| format!("{prefix}{license}"))
}

/// How long salloc and srun wait for resources.
#[derive(Args, Debug, Clone)]
pub struct AllocWaitOpts {
    /// Give up if the resources are not available within SECONDS, or one second if none are given.
    /// 0 waits as long as it takes, as without this option
    #[arg(
        short = 'I',
        long,
        value_name = "SECONDS",
        num_args = 0..=1,
        default_missing_value = "1",
        // So that `srun -I hostname` runs hostname. `opt_source::parse` adds it to `-I60`.
        require_equals = true
    )]
    pub immediate: Option<u64>,
}

impl AllocWaitOpts {
    /// Starts the clock.
    pub(crate) fn start(&self) -> StartLimit {
        StartLimit {
            since: Instant::now(),
            limit: self.immediate.filter(|s| *s > 0).map(Duration::from_secs),
        }
    }
}

/// The time that `--immediate` leaves a job or a step to start, if any.
pub(crate) struct StartLimit {
    since: Instant,
    limit: Option<Duration>,
}

impl StartLimit {
    #[cfg(test)]
    pub(crate) fn over() -> Self {
        Self {
            since: Instant::now(),
            limit: Some(Duration::ZERO),
        }
    }

    pub(crate) fn is_over(&self) -> bool {
        self.left() == Some(Duration::ZERO)
    }

    /// `delay`, or what is left if that is shorter.
    pub(crate) fn cap(&self, delay: Duration) -> Duration {
        self.left().map_or(delay, |left| left.min(delay))
    }

    fn left(&self) -> Option<Duration> {
        let elapsed = self.since.elapsed();
        self.limit.map(|limit| limit.saturating_sub(elapsed))
    }
}

/// Follows the name of what did not start: "job 42 did not start within 5s (--immediate)".
impl fmt::Display for StartLimit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let seconds = self.limit.unwrap_or_default().as_secs();
        write!(f, "did not start within {seconds}s (--immediate)")
    }
}

/// How sbatch and srun start the job's processes.
#[derive(Args, Debug, Clone)]
pub struct ProcessOpts {
    /// Working directory
    #[arg(short = 'D', long)]
    pub chdir: Option<String>,

    /// Stdout file path (supports %j for job ID)
    #[arg(short = 'o', long)]
    pub output: Option<String>,

    /// Stderr file path (supports %j for job ID)
    #[arg(short = 'e', long)]
    pub error: Option<String>,

    /// Export environment variables
    #[arg(long, default_value = "ALL")]
    pub export: String,
}

/// The container sbatch and srun run the job's processes in.
#[derive(Args, Debug, Clone)]
pub struct ContainerOpts {
    /// Container image (OCI ref or squashfs path)
    #[arg(long)]
    pub container_image: Option<String>,

    /// Container mounts, repeatable or comma-separated ("/src:/dst:ro", "tmpfs:/dst:size=1G")
    #[arg(long)]
    pub container_mounts: Vec<String>,

    /// Working directory inside the container
    #[arg(long)]
    pub container_workdir: Option<String>,

    /// Named container (persists across jobs)
    #[arg(long)]
    pub container_name: Option<String>,

    /// Read-only container rootfs (not yet implemented; rejected at submission)
    #[arg(long)]
    pub container_readonly: bool,

    /// Mount user home directory in container
    #[arg(long)]
    pub container_mount_home: bool,

    /// Set environment variable inside container (KEY=VAL)
    #[arg(long)]
    pub container_env: Vec<String>,

    /// Shell command run inside the container before the job script
    #[arg(long)]
    pub container_entrypoint: Option<String>,

    /// Remap user to root inside container
    #[arg(long)]
    pub container_remap_root: bool,

    /// Mount the node's credential mint socket into the container, so a nested
    /// srun there can authenticate (anything in the container can then act on
    /// the cluster as you)
    #[arg(long)]
    pub container_auth_socket: bool,
}

impl ContainerOpts {
    /// `resolve` is how the command names an image to a node.
    pub(crate) fn image(&self, resolve: fn(&str) -> String) -> Option<String> {
        let image = self.container_image.as_deref();
        image.filter(|image| !image.is_empty()).map(resolve)
    }

    pub(crate) fn apply(&self, request: &mut JobRequest, resolve: fn(&str) -> String) {
        let spec = &mut request.spec;
        spec.container_image = self.image(resolve);
        spec.container_mounts.clone_from(&self.container_mounts);
        spec.container_workdir.clone_from(&self.container_workdir);
        spec.container_name.clone_from(&self.container_name);
        spec.container_readonly = self.container_readonly;
        spec.container_mount_home = self.container_mount_home;
        spec.container_env = self.env();
        spec.container_entrypoint
            .clone_from(&self.container_entrypoint);
        spec.container_remap_root = self.container_remap_root;
        spec.container_auth_socket = self.container_auth_socket;
    }

    /// The `KEY=VAL` pairs of `--container-env`; one without a value is ignored.
    pub(crate) fn env(&self) -> HashMap<String, String> {
        let pairs = self
            .container_env
            .iter()
            .filter_map(|pair| pair.split_once('='));
        pairs
            .map(|(key, value)| (key.to_owned(), value.to_owned()))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::env_defaults::EnvGuard;
    use crate::input_env::SALLOC;
    use serial_test::serial;

    #[test]
    fn only_a_number_of_seconds_limits_the_wait() {
        let hour = Duration::from_secs(3600);
        for immediate in [None, Some(0)] {
            let limit = AllocWaitOpts { immediate }.start();
            assert!(!limit.is_over());
            assert_eq!(limit.cap(hour), hour);
        }
        let limit = AllocWaitOpts {
            immediate: Some(60),
        }
        .start();
        assert!(!limit.is_over());
        assert!(limit.cap(hour) <= Duration::from_secs(60));
        assert_eq!(limit.cap(Duration::ZERO), Duration::ZERO);
    }

    /// Or a variable exported for some jobs would have the others refused, for two GPU forms.
    #[test]
    #[serial(env_injection)]
    fn a_typed_gpu_request_drops_the_environments() {
        let left = |variables: &[(&str, &str)], typed: &[&str]| {
            let env = EnvGuard::new();
            variables
                .iter()
                .for_each(|(name, value)| env.set(name, value));
            let argv: Vec<String> = [&["salloc"], typed]
                .concat()
                .iter()
                .map(ToString::to_string)
                .collect();
            let res = crate::salloc::resolve_salloc_args(&argv)
                .expect("valid")
                .resources;
            let forms = [
                ("gpus", res.gpus),
                ("per node", res.gpus_per_node),
                ("per task", res.gpus_per_task),
            ];
            let forms = forms
                .into_iter()
                .filter_map(|(form, value)| Some(format!("{form} {}", value?)));
            forms.chain(res.gres).collect::<Vec<_>>()
        };
        let gpus = ("SALLOC_GPUS", "2");
        let per_node = ("SALLOC_GPUS_PER_NODE", "2");
        let per_task = ("SALLOC_GPUS_PER_TASK", "2");
        let gres = ("SALLOC_GRES", "gpu:2,nic:1");
        let forms = left(&[per_node, per_task, gres], &["--gpus=4"]);
        assert_eq!(forms, ["gpus 4", "nic:1"]);
        assert_eq!(left(&[gpus], &["--gpus-per-node=4"]), ["per node 4"]);
        assert_eq!(left(&[gpus], &["--gpus-per-task=4"]), ["per task 4"]);
        assert_eq!(left(&[gpus, per_node], &["--gres=gpu:4"]), ["gpu:4"]);
        assert_eq!(
            left(&[per_node], &["--gpus=0"]),
            ["gpus 0"],
            "none is a request too"
        );
        assert_eq!(left(&[gpus], &["--gres=nic:1"]), ["gpus 2", "nic:1"]);
        assert_eq!(left(&[gpus], &[]), ["gpus 2"]);
    }

    /// Nobody typed an option, so the message has to name the variables.
    #[test]
    #[serial(env_injection)]
    fn two_gpu_variables_are_refused_by_name() {
        let env = EnvGuard::new();
        let argv = ["salloc".to_string()];
        env.set("SALLOC_GPUS", "2");
        env.set("SALLOC_GRES", "gpu:0,nic:1");
        crate::salloc::resolve_salloc_args(&argv).expect("none is not a second request");
        for (name, value) in [("SALLOC_GRES", "gpu:1"), ("SALLOC_GPUS_PER_NODE", "1")] {
            env.set("SALLOC_GRES", "");
            env.set(name, value);
            let err = crate::salloc::resolve_salloc_args(&argv).unwrap_err();
            assert!(
                err.to_string().contains(SALLOC.gpu_conflict),
                "{name}: {err}"
            );
        }
    }

    #[test]
    fn a_gpu_flag_is_a_count_with_an_optional_type() {
        let read = |value| {
            let request = gpu_request(Some(value)).unwrap()?;
            Some((request.count, request.gpu_type))
        };
        assert_eq!(read("4"), Some((4, None)));
        assert_eq!(read("mi300x:8"), Some((8, Some("mi300x".into()))));
        assert_eq!(read("mi300x"), Some((1, Some("mi300x".into()))));
        assert_eq!(read(""), None);
        assert_eq!(read("0"), None);
        let err = gpu_request(Some("mi300x:some")).unwrap_err().to_string();
        assert_eq!(err, "invalid GPU specification 'mi300x:some'");
    }
}
