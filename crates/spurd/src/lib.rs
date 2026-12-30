// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Library half of the `spurd` node agent. Split out so `spur-stepd` (the
//! per-job supervisor binary) can reuse `executor`/`container`/`stepd` as a
//! separate process that never runs spurd's controller-RPC/k0s/mesh code —
//! a runtime isolation boundary; this crate isn't split further, so
//! spur-stepd still depends on (without invoking) that surface at link time.

pub mod admission;
pub mod agent_server;
pub mod auth_middleware;
pub mod cdi_owner;
pub(crate) mod cgroup_cleanup;
pub mod cluster;
pub(crate) mod cluster_budget;
pub mod container;
pub mod controller_auth;
pub(crate) mod device_cgroup;
pub mod executor;
pub mod job_entry;
pub(crate) mod job_lifecycle;
pub mod landlock;
pub(crate) mod launch_record;
pub mod mpi_plugin;
pub mod privdrop;
pub mod pty;
pub mod reporter;
pub(crate) mod scratch;
pub mod seccomp;
pub mod spec;
pub(crate) mod spool_fs;
pub(crate) mod startup_spool;
pub mod step_completion;
pub mod step_resources;
pub mod stepd;
pub(crate) mod task_hook;
pub(crate) mod task_target;
pub(crate) mod teardown_lease;
#[cfg(test)]
mod test_support;
