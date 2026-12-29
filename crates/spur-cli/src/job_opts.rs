// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The options sbatch, salloc and srun share. A command that needs another default or help text
//! for one changes it with `mut_arg`.

use clap::Args;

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

/// How much of the nodes the job needs.
#[derive(Args, Debug, Clone)]
pub struct ResourceOpts {
    /// Number of nodes
    #[arg(short = 'N', long, default_value = "1")]
    pub nodes: u32,

    /// Number of tasks (default: one per node)
    #[arg(short = 'n', long)]
    pub ntasks: Option<u32>,

    /// CPUs per task
    #[arg(short = 'c', long, value_parser = clap::value_parser!(u32).range(1..))]
    pub cpus_per_task: Option<u32>,

    /// Memory per node (e.g., "4G", "4096M", "4096")
    #[arg(long)]
    pub mem: Option<String>,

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
