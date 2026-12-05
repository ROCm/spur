// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The resources a cluster job's Kubernetes may use on one node, and how they are written into
//! the systemd slice and the kubelet arguments that confine it. Pure: the numbers come from what
//! the agent recorded for the job at launch, run through the same functions that configure the
//! job's own cgroup, and from host facts passed in.

use anyhow::Context;
use spur_core::config::{CgroupConfig, CgroupLimits};

use crate::cluster::{ClusterRole, SPURD_UNIT_MARKER};

const SLICE_PREFIX: &str = "spurk8s_";
const SLICE_SUFFIX: &str = ".slice";

/// Memory of the slice that lives outside the pods' cgroup: k0s, the kubelet and containerd.
/// Measured about 0.3 GiB on a worker. Holding it back keeps the pods' cap below the slice's
/// limit, so eviction and the pods' own OOM kill act before the slice thrashes.
pub const WORKER_OVERHEAD_RESERVE_BYTES: i128 = 512 * 1024 * 1024;

/// A single-node cluster also runs the whole control plane beside the pods (measured 0.7 to
/// 1.5 GiB with pods running).
pub const SINGLE_NODE_OVERHEAD_RESERVE_BYTES: i128 = 1536 * 1024 * 1024;

/// The pods need at least this much above the overhead reserve to be worth starting.
const MIN_POD_HEADROOM_BYTES: i128 = 256 * 1024 * 1024;

/// The allocation is too small to hold the overhead of a Kubernetes node and any pod.
#[derive(Debug, PartialEq, Eq)]
pub struct AllocationTooSmall {
    pub allocated_bytes: u64,
    pub minimum_bytes: u64,
}

impl std::fmt::Display for AllocationTooSmall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the memory allocation of {} MiB is too small for a Kubernetes node; it needs more than {} MiB",
            self.allocated_bytes / (1024 * 1024),
            self.minimum_bytes / (1024 * 1024)
        )
    }
}

impl std::error::Error for AllocationTooSmall {}

fn overhead_reserve(role: ClusterRole) -> i128 {
    if role == ClusterRole::Single {
        SINGLE_NODE_OVERHEAD_RESERVE_BYTES
    } else {
        WORKER_OVERHEAD_RESERVE_BYTES
    }
}

/// What the agent recorded for a job on this node when it launched it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct JobAllocation {
    pub cpus: u32,
    pub memory_mb: u64,
    pub memory_ceiling_mb: u64,
    /// The exact cores; empty when cores are not pinned.
    pub cpu_ids: Vec<u32>,
}

/// What the job's cgroup would allow on this node.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClusterBudget {
    /// CPU ids as the cgroup prints them (`0-3,8`), written to `AllowedCPUs=` unchanged. None
    /// when no CPU bound is known, which leaves the slice unbounded in CPUs.
    pub cpus: Option<String>,
    pub cpu_count: Option<u32>,
    pub memory_max_bytes: Option<u64>,
}

/// What the host has, for sizing the kubelet's reservation and the CPU set.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostFacts {
    pub cpus: u32,
    pub mem_total_bytes: u64,
    /// `cpuset.cpus.effective` of Spur's cgroup root; None when that cgroup does not exist.
    pub spur_root_cpus: Option<String>,
}

impl ClusterBudget {
    /// The limits the job's cgroup gets for `job`, by the functions that configure it
    /// (`CgroupConfig::limits_for`, the root-cpuset trim, `cgroup_limit_files`), so the slice and
    /// the cgroup cannot drift. A node with cgroups off still bounds the cluster's memory, but
    /// has no CPU set to mirror.
    pub fn from_allocation(
        cgroup: &CgroupConfig,
        job: &JobAllocation,
        spur_root_cpus: Option<&str>,
    ) -> Self {
        let mut enabled = cgroup.clone();
        enabled.enabled = true;
        let Some(limits) =
            enabled.limits_for(job.cpus, job.memory_mb, job.memory_ceiling_mb, &job.cpu_ids)
        else {
            return Self::unbounded();
        };
        let cpus = cgroup
            .enabled
            .then(|| allowed_cpus(&limits, spur_root_cpus))
            .flatten();
        Self {
            cpu_count: cpus.as_ref().map(|(_, count)| *count),
            cpus: cpus.map(|(list, _)| list),
            memory_max_bytes: limits.memory_max_bytes,
        }
    }

    fn unbounded() -> Self {
        Self {
            cpus: None,
            cpu_count: None,
            memory_max_bytes: None,
        }
    }
}

/// The CPU list the job's cgroup would hold: the recorded ids the `spur/` root permits, as
/// `setup_cgroup` trims and `cgroup_limit_files` prints them. With no ids pinned (or none the root
/// permits) the job inherits the root's effective set; with neither known there is no CPU bound.
fn allowed_cpus(limits: &CgroupLimits, spur_root_cpus: Option<&str>) -> Option<(String, u32)> {
    let ids = limits.cpuset_cpus.as_slice();
    let root = spur_root_cpus
        .map(str::trim)
        .filter(|list| !list.is_empty());
    let permitted = match root {
        Some(effective) if !ids.is_empty() => crate::executor::permitted_cores(ids, effective),
        _ => ids.to_vec(),
    };
    if permitted.is_empty() {
        let root = root?;
        return Some((root.to_string(), count_cpus(root).ok()?));
    }
    let count = permitted.len() as u32;
    let rendered = crate::executor::cgroup_limit_files(&CgroupLimits {
        cpuset_cpus: permitted,
        ..limits.clone()
    });
    let list = rendered
        .into_iter()
        .find_map(|(name, value)| (name == "cpuset.cpus").then_some(value))?;
    Some((list, count))
}

pub fn slice_name(job: u32) -> String {
    format!("{SLICE_PREFIX}{job}{SLICE_SUFFIX}")
}

/// The job a `spurk8s_<id>.slice` file name belongs to; only the exact name `slice_name` makes.
pub fn slice_job(file_name: &str) -> Option<u32> {
    let job: u32 = file_name
        .strip_prefix(SLICE_PREFIX)?
        .strip_suffix(SLICE_SUFFIX)?
        .parse()
        .ok()?;
    (slice_name(job) == file_name).then_some(job)
}

/// Never `MemoryHigh`: throttling below the hard limit starves the control plane without
/// ever invoking the OOM killer.
pub fn render_slice(job: u32, budget: &ClusterBudget) -> String {
    let mut text = format!(
        "[Unit]\n\
         Description=k0s cluster job {job} resource limits {SPURD_UNIT_MARKER}\n\
         \n\
         [Slice]\n"
    );
    if let Some(cpus) = &budget.cpus {
        text.push_str(&format!("AllowedCPUs={cpus}\n"));
    }
    if let Some(memory) = budget.memory_max_bytes {
        text.push_str(&format!("MemoryMax={memory}\n"));
    }
    // Kubernetes assumes no swap, and a pod that grows slowly past `MemoryMax` would swap instead
    // of being OOM-killed, leaving the node NotReady for minutes; so whatever the job allows.
    text.push_str("MemorySwapMax=0\n");
    // A Kubernetes node needs far more tasks than a job's `pids.max`, and the unit it hosts is
    // `TasksMax=infinity` for the same reason; say so rather than rely on a default.
    text.push_str("TasksMax=infinity\n");
    text
}

/// Arguments for the kubelet inside the slice; none for a role without a kubelet. The empty
/// runtime and kubelet cgroups keep the kubelet in the k0s unit instead of the host's
/// containerd; the reservation puts the pods' cgroup below the slice's memory limit.
pub fn kubelet_extra_args(
    role: ClusterRole,
    job: u32,
    budget: &ClusterBudget,
    host: &HostFacts,
) -> Result<Vec<String>, AllocationTooSmall> {
    if role == ClusterRole::Controller {
        return Ok(Vec::new());
    }
    let mut args = vec![
        format!("--cgroup-root=/{}", slice_name(job)),
        "--runtime-cgroups=".to_string(),
        "--kubelet-cgroups=".to_string(),
    ];
    let reserved = system_reserved(role, budget, host)?;
    args.push(format!("--system-reserved={}", reserved.join(",")));
    Ok(args)
}

/// The kubelet sets the pods' cgroup limit to `capacity - system-reserved - kube-reserved` and
/// `Allocatable` to that minus the hard-eviction margin (100 MiB). Reserving
/// `capacity - allocated + overhead` therefore caps the pods at `allocated - overhead`: with a
/// 4096 MiB worker allocation the pods get 3584 MiB and `Allocatable` is 3484 MiB.
fn system_reserved(
    role: ClusterRole,
    budget: &ClusterBudget,
    host: &HostFacts,
) -> Result<Vec<String>, AllocationTooSmall> {
    let mut reserved = Vec::new();
    if let Some(count) = budget.cpu_count {
        let cpus = i64::from(host.cpus) - i64::from(count);
        if cpus > 0 {
            reserved.push(format!("cpu={cpus}"));
        }
    }
    let host_mem = i128::from(host.mem_total_bytes);
    let allocated = budget
        .memory_max_bytes
        .map_or(host_mem, |max| i128::from(max).min(host_mem));
    let overhead = overhead_reserve(role);
    let minimum = overhead + MIN_POD_HEADROOM_BYTES;
    if allocated <= minimum {
        return Err(AllocationTooSmall {
            allocated_bytes: u64::try_from(allocated).unwrap_or(0),
            minimum_bytes: u64::try_from(minimum).unwrap_or(u64::MAX),
        });
    }
    let memory = host_mem - allocated + overhead;
    // Rounded up: the pods' cap must never exceed `allocated - overhead`.
    reserved.push(format!("memory={}Ki", (memory + 1023) / 1024));
    Ok(reserved)
}

/// `MemTotal` of `/proc/meminfo`, in bytes.
pub fn parse_mem_total_bytes(meminfo: &str) -> Option<u64> {
    let line = meminfo
        .lines()
        .find_map(|line| line.strip_prefix("MemTotal:"))?;
    let kib: u64 = line.trim().strip_suffix("kB")?.trim().parse().ok()?;
    kib.checked_mul(1024)
}

/// How many CPU ids a cgroup list such as `0-3,8` names.
pub fn count_cpus(list: &str) -> anyhow::Result<u32> {
    let mut count = 0u32;
    for part in list.trim().split(',') {
        let (lo, hi) = match part.split_once('-') {
            Some((lo, hi)) => (lo.trim().parse::<u32>(), hi.trim().parse::<u32>()),
            None => (part.trim().parse::<u32>(), part.trim().parse::<u32>()),
        };
        let (Ok(lo), Ok(hi)) = (lo, hi) else {
            anyhow::bail!("unreadable CPU list {list:?}");
        };
        anyhow::ensure!(lo <= hi, "descending range in CPU list {list:?}");
        count += hi - lo + 1;
    }
    Ok(count)
}

impl HostFacts {
    /// The kubelet counts the host's online CPUs and `MemTotal`, whatever spurd's own affinity.
    #[cfg_attr(test, allow(dead_code))]
    pub fn read() -> anyhow::Result<Self> {
        let online = std::fs::read_to_string("/sys/devices/system/cpu/online")
            .context("read the online CPU list")?;
        let meminfo = std::fs::read_to_string("/proc/meminfo").context("read /proc/meminfo")?;
        let root = std::path::Path::new(crate::executor::CGROUP_ROOT).join("cpuset.cpus.effective");
        let spur_root_cpus = std::fs::read_to_string(root)
            .ok()
            .map(|list| list.trim().to_string())
            .filter(|list| !list.is_empty());
        Ok(Self {
            cpus: count_cpus(&online)?,
            mem_total_bytes: parse_mem_total_bytes(&meminfo)
                .context("MemTotal missing from /proc/meminfo")?,
            spur_root_cpus,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn budget(cpus: Option<&str>, count: Option<u32>, mem: Option<u64>) -> ClusterBudget {
        ClusterBudget {
            cpus: cpus.map(String::from),
            cpu_count: count,
            memory_max_bytes: mem,
        }
    }

    fn host(cpus: u32) -> HostFacts {
        HostFacts {
            cpus,
            mem_total_bytes: 8 * GIB,
            spur_root_cpus: Some("0-3".to_string()),
        }
    }

    const GIB: u64 = 1024 * 1024 * 1024;

    fn job(ids: &[u32], memory_mb: u64, ceiling_mb: u64) -> JobAllocation {
        JobAllocation {
            cpus: ids.len() as u32,
            memory_mb,
            memory_ceiling_mb: ceiling_mb,
            cpu_ids: ids.to_vec(),
        }
    }

    #[test]
    fn a_cpu_list_with_ranges_is_counted() {
        assert_eq!(count_cpus("0-3,8").unwrap(), 5);
        assert_eq!(count_cpus("7").unwrap(), 1);
        assert_eq!(count_cpus("0-1\n").unwrap(), 2);
        assert!(count_cpus("3-1").is_err());
        assert!(count_cpus("a").is_err());
    }

    #[test]
    fn the_budget_is_the_cgroups_own_limits_for_the_recorded_job() {
        let b = ClusterBudget::from_allocation(
            &CgroupConfig::default(),
            &job(&[0, 1], 3072, 0),
            Some("0-3"),
        );
        assert_eq!(
            b,
            ClusterBudget {
                cpus: Some("0,1".into()),
                cpu_count: Some(2),
                memory_max_bytes: Some(3 * GIB),
            }
        );
    }

    #[test]
    fn a_job_with_no_memory_budget_gets_the_nodes_ceiling() {
        let b = ClusterBudget::from_allocation(
            &CgroupConfig::default(),
            &job(&[0, 1, 2, 3], 0, 7941),
            Some("0-3"),
        );
        assert_eq!(b.memory_max_bytes, Some(7941 * 1024 * 1024));
        let unbounded =
            ClusterBudget::from_allocation(&CgroupConfig::default(), &job(&[0], 0, 0), Some("0-3"));
        assert_eq!(unbounded.memory_max_bytes, None);
    }

    #[test]
    fn the_cluster_slice_never_allows_swap() {
        let swappy = CgroupConfig {
            constrain_swap: true,
            allowed_swap_percent: 50,
            ..CgroupConfig::default()
        };
        for cgroup in [CgroupConfig::default(), swappy] {
            for allocation in [job(&[0, 1], 3072, 0), job(&[0], 0, 0), job(&[0], 0, 7941)] {
                let budget = ClusterBudget::from_allocation(&cgroup, &allocation, Some("0-3"));
                let text = render_slice(7, &budget);
                let swap: Vec<&str> = text
                    .lines()
                    .filter(|l| l.starts_with("MemorySwap"))
                    .collect();
                assert_eq!(swap, ["MemorySwapMax=0"], "{text}");
            }
        }
    }

    #[test]
    fn ids_the_spur_root_does_not_hold_are_dropped() {
        let b = ClusterBudget::from_allocation(
            &CgroupConfig::default(),
            &job(&[0, 1, 9], 1024, 0),
            Some("0-3"),
        );
        assert_eq!(b.cpus.as_deref(), Some("0,1"));
        assert_eq!(b.cpu_count, Some(2));
        let all_outside = ClusterBudget::from_allocation(
            &CgroupConfig::default(),
            &job(&[9], 1024, 0),
            Some("0-3\n"),
        );
        assert_eq!(all_outside.cpus.as_deref(), Some("0-3"));
        assert_eq!(all_outside.cpu_count, Some(4));
    }

    #[test]
    fn unpinned_cores_use_the_spur_roots_effective_set() {
        let cgroup = CgroupConfig {
            constrain_cores: false,
            ..CgroupConfig::default()
        };
        let b = ClusterBudget::from_allocation(&cgroup, &job(&[0, 1], 1024, 0), Some("2-3"));
        assert_eq!(b.cpus.as_deref(), Some("2-3"));
        assert_eq!(b.cpu_count, Some(2));
        let none = ClusterBudget::from_allocation(&cgroup, &job(&[], 1024, 0), None);
        assert_eq!(none.cpus, None);
        assert_eq!(none.cpu_count, None);
        assert_eq!(none.memory_max_bytes, Some(GIB));
    }

    #[test]
    fn pinned_ids_are_used_when_the_spur_root_does_not_exist_yet() {
        let b =
            ClusterBudget::from_allocation(&CgroupConfig::default(), &job(&[4, 5], 1024, 0), None);
        assert_eq!(b.cpus.as_deref(), Some("4,5"));
        let no_ids =
            ClusterBudget::from_allocation(&CgroupConfig::default(), &job(&[], 1024, 0), None);
        assert_eq!(no_ids.cpus, None);
    }

    #[test]
    fn disabled_cgroups_omit_the_cpu_set_but_keep_the_memory_bound() {
        let cgroup = CgroupConfig {
            enabled: false,
            ..CgroupConfig::default()
        };
        let b = ClusterBudget::from_allocation(&cgroup, &job(&[0, 1], 3072, 0), Some("0-3"));
        assert_eq!(b.cpus, None);
        assert_eq!(b.cpu_count, None);
        assert_eq!(b.memory_max_bytes, Some(3 * GIB));
    }

    #[test]
    fn the_slice_name_has_no_dash_and_round_trips() {
        assert_eq!(slice_name(7), "spurk8s_7.slice");
        assert_eq!(slice_job("spurk8s_7.slice"), Some(7));
        assert_eq!(slice_job("spurk8s_x.slice"), None);
        assert_eq!(slice_job("spurk8s_7.service"), None);
        assert_eq!(slice_job("other_7.slice"), None);
        assert_eq!(slice_job("spurk8s_007.slice"), None);
        assert_eq!(slice_job("spurk8s_+7.slice"), None);
    }

    #[test]
    fn the_slice_text_mirrors_the_budget_and_never_sets_memory_high() {
        let b = budget(Some("0-1"), Some(2), Some(3 * GIB));
        let text = render_slice(7, &b);
        assert_eq!(
            text,
            "[Unit]\n\
             Description=k0s cluster job 7 resource limits (managed by spurd)\n\
             \n\
             [Slice]\n\
             AllowedCPUs=0-1\n\
             MemoryMax=3221225472\n\
             MemorySwapMax=0\n\
             TasksMax=infinity\n"
        );
        assert!(!text.contains("MemoryHigh"));
        let open = render_slice(7, &budget(None, None, None));
        assert!(!open.contains("MemoryMax") && !open.contains("MemoryHigh"));
        assert!(!open.contains("AllowedCPUs"));
    }

    #[test]
    fn the_cluster_slice_has_no_task_limit() {
        // A 64-core job's `pids.max` is 16384 and a 1-core job's 1024; neither may reach the slice.
        for cores in [vec![0], (0..64).collect::<Vec<u32>>()] {
            let allocation = job(&cores, 3072, 0);
            let budget =
                ClusterBudget::from_allocation(&CgroupConfig::default(), &allocation, None);
            let text = render_slice(7, &budget);
            let task_lines: Vec<&str> =
                text.lines().filter(|l| l.starts_with("TasksMax")).collect();
            assert_eq!(task_lines, ["TasksMax=infinity"], "{text}");
        }
    }

    #[test]
    fn a_worker_reserves_what_the_allocation_leaves_of_the_host() {
        let args = kubelet_extra_args(
            ClusterRole::Worker,
            7,
            &budget(Some("0-1"), Some(2), Some(3 * GIB)),
            &host(4),
        )
        .unwrap();
        assert_eq!(
            args,
            vec![
                "--cgroup-root=/spurk8s_7.slice",
                "--runtime-cgroups=",
                "--kubelet-cgroups=",
                "--system-reserved=cpu=2,memory=5767168Ki",
            ]
        );
    }

    #[test]
    fn a_single_node_cluster_holds_back_the_control_plane_too() {
        let args = kubelet_extra_args(
            ClusterRole::Single,
            7,
            &budget(Some("0-1"), Some(2), Some(3 * GIB)),
            &host(4),
        )
        .unwrap();
        assert_eq!(
            args.last().map(String::as_str),
            Some("--system-reserved=cpu=2,memory=6815744Ki")
        );
    }

    #[test]
    fn an_unbounded_allocation_still_reserves_the_overhead() {
        let worker = kubelet_extra_args(
            ClusterRole::Worker,
            7,
            &budget(Some("0-1"), Some(2), None),
            &host(2),
        )
        .unwrap();
        assert_eq!(
            worker.last().map(String::as_str),
            Some("--system-reserved=memory=524288Ki")
        );
        let single = kubelet_extra_args(
            ClusterRole::Single,
            7,
            &budget(Some("0-1"), Some(2), None),
            &host(2),
        )
        .unwrap();
        assert_eq!(
            single.last().map(String::as_str),
            Some("--system-reserved=memory=1572864Ki")
        );
        let no_cpu_bound = kubelet_extra_args(
            ClusterRole::Worker,
            7,
            &budget(None, None, Some(3 * GIB)),
            &host(4),
        )
        .unwrap();
        assert_eq!(
            no_cpu_bound.last().map(String::as_str),
            Some("--system-reserved=memory=5767168Ki")
        );
    }

    #[test]
    fn the_pods_cap_sits_the_overhead_below_the_slice_limit() {
        // The kubelet's pods cgroup limit is capacity - system-reserved.
        let measured = HostFacts {
            cpus: 4,
            mem_total_bytes: 8131960 * 1024,
            spur_root_cpus: None,
        };
        let args = kubelet_extra_args(
            ClusterRole::Worker,
            7,
            &budget(None, None, Some(4096 * 1024 * 1024)),
            &measured,
        )
        .unwrap();
        assert_eq!(
            args.last().map(String::as_str),
            Some("--system-reserved=memory=4461944Ki")
        );
        let pods_cap_kib = 8131960 - 4461944;
        assert_eq!(pods_cap_kib, 3584 * 1024);
        assert_eq!(pods_cap_kib - 100 * 1024, 3484 * 1024, "Allocatable");
    }

    #[test]
    fn the_reserve_rounds_so_the_pods_cap_never_exceeds_the_intent() {
        let allocated = 4096 * 1024 * 1024 + 1;
        let args = kubelet_extra_args(
            ClusterRole::Worker,
            7,
            &budget(None, None, Some(allocated)),
            &host(4),
        )
        .unwrap();
        let reserved_kib: u64 = args
            .last()
            .and_then(|a| a.strip_prefix("--system-reserved=memory="))
            .and_then(|a| a.strip_suffix("Ki"))
            .and_then(|a| a.parse().ok())
            .unwrap();
        let cap = 8 * GIB - reserved_kib * 1024;
        assert!(cap <= allocated - WORKER_OVERHEAD_RESERVE_BYTES as u64);
    }

    #[test]
    fn an_allocation_too_small_for_the_overhead_is_refused() {
        let err = kubelet_extra_args(
            ClusterRole::Single,
            7,
            &budget(None, None, Some(1792 * 1024 * 1024)),
            &host(4),
        )
        .unwrap_err();
        assert_eq!(
            err,
            AllocationTooSmall {
                allocated_bytes: 1792 * 1024 * 1024,
                minimum_bytes: 1792 * 1024 * 1024,
            }
        );
        assert!(err.to_string().contains("1792 MiB"), "{err}");
        let worker = kubelet_extra_args(
            ClusterRole::Worker,
            7,
            &budget(None, None, Some(1792 * 1024 * 1024)),
            &host(4),
        );
        assert!(worker.is_ok());
    }

    #[test]
    fn a_controller_gets_no_kubelet_arguments() {
        assert!(kubelet_extra_args(
            ClusterRole::Controller,
            7,
            &budget(Some("0"), Some(1), None),
            &host(4)
        )
        .unwrap()
        .is_empty());
    }

    #[test]
    fn mem_total_is_read_in_bytes() {
        let meminfo = "MemFree:  1 kB\nMemTotal:       8131960 kB\nBuffers: 2 kB\n";
        assert_eq!(parse_mem_total_bytes(meminfo), Some(8131960 * 1024));
        assert_eq!(parse_mem_total_bytes("MemFree: 1 kB\n"), None);
    }
}
