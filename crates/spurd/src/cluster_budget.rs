// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The resources a cluster job's Kubernetes may use on one node, and how they are written into
//! the systemd slice and the kubelet arguments that confine it. Pure: the numbers come from the
//! job's own cgroup files and from host facts passed in.

use std::path::Path;

use anyhow::Context;

use crate::cluster::{ClusterRole, SPURD_UNIT_MARKER};

const SLICE_PREFIX: &str = "spurk8s_";
const SLICE_SUFFIX: &str = ".slice";

/// The kubelet's default hard-eviction memory margin; the allocatable figure excludes it, so the
/// reserve does too.
const KUBELET_EVICTION_MARGIN_BYTES: i128 = 100 * 1024 * 1024;

/// A single-node cluster shares one parent between the control plane and its pods; this much of
/// the allocation stays with the control plane (measured 0.7 to 1.5 GiB with pods running).
pub const SINGLE_NODE_CONTROL_PLANE_RESERVE_BYTES: i128 = 1024 * 1024 * 1024;

/// What the job's cgroup on this node allows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClusterBudget {
    /// CPU ids as the cgroup prints them (`0-3,8`), written to `AllowedCPUs=` unchanged.
    pub cpus: String,
    pub cpu_count: u32,
    pub memory_max_bytes: Option<u64>,
    pub swap_max_bytes: Option<u64>,
    pub pids_max: Option<u64>,
}

/// What the host has, for sizing the kubelet's reservation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HostFacts {
    pub cpus: u32,
    pub mem_total_bytes: u64,
}

impl ClusterBudget {
    pub fn parse(
        cpuset_cpus: &str,
        memory_max: Option<&str>,
        swap_max: Option<&str>,
        pids_max: Option<&str>,
    ) -> anyhow::Result<Self> {
        let cpus = cpuset_cpus.trim();
        anyhow::ensure!(
            !cpus.is_empty(),
            "the job cgroup's cpuset.cpus is empty, so its CPU allocation is unknown"
        );
        Ok(Self {
            cpus: cpus.to_string(),
            cpu_count: count_cpus(cpus)?,
            memory_max_bytes: parse_limit(memory_max)?,
            swap_max_bytes: parse_limit(swap_max)?,
            pids_max: parse_limit(pids_max)?,
        })
    }

    /// Reads the job cgroup directory `dir`. A missing limit file is no limit; a missing or empty
    /// `cpuset.cpus` is an error, since an unpinned job cannot be mirrored.
    pub fn read(dir: &Path) -> anyhow::Result<Self> {
        let cpus = std::fs::read_to_string(dir.join("cpuset.cpus"))
            .with_context(|| format!("read cpuset.cpus of {}", dir.display()))?;
        let limit = |name: &str| std::fs::read_to_string(dir.join(name)).ok();
        Self::parse(
            &cpus,
            limit("memory.max").as_deref(),
            limit("memory.swap.max").as_deref(),
            limit("pids.max").as_deref(),
        )
    }
}

/// An absent file and `max` are no limit; anything else must be a number.
fn parse_limit(raw: Option<&str>) -> anyhow::Result<Option<u64>> {
    let Some(raw) = raw.map(str::trim).filter(|raw| *raw != "max") else {
        return Ok(None);
    };
    raw.parse::<u64>()
        .map(Some)
        .with_context(|| format!("unreadable cgroup limit {raw:?}"))
}

pub fn slice_name(job: u32) -> String {
    format!("{SLICE_PREFIX}{job}{SLICE_SUFFIX}")
}

/// The job a `spurk8s_<id>.slice` file name belongs to.
pub fn slice_job(file_name: &str) -> Option<u32> {
    file_name
        .strip_prefix(SLICE_PREFIX)?
        .strip_suffix(SLICE_SUFFIX)?
        .parse()
        .ok()
}

/// Never `MemoryHigh`: throttling below the hard limit starves the control plane without
/// ever invoking the OOM killer.
pub fn render_slice(job: u32, budget: &ClusterBudget) -> String {
    let mut text = format!(
        "[Unit]\n\
         Description=k0s cluster job {job} resource limits {SPURD_UNIT_MARKER}\n\
         \n\
         [Slice]\n\
         AllowedCPUs={}\n",
        budget.cpus
    );
    let limits = [
        ("MemoryMax", budget.memory_max_bytes),
        ("MemorySwapMax", budget.swap_max_bytes),
        ("TasksMax", budget.pids_max),
    ];
    for (key, value) in limits {
        if let Some(value) = value {
            text.push_str(&format!("{key}={value}\n"));
        }
    }
    text
}

/// Arguments for the kubelet inside the slice; none for a role without a kubelet. The empty
/// runtime and kubelet cgroups keep the kubelet in the k0s unit instead of the host's
/// containerd; the reservation makes `Allocatable` the allocation.
pub fn kubelet_extra_args(
    role: ClusterRole,
    job: u32,
    budget: &ClusterBudget,
    host: HostFacts,
) -> Vec<String> {
    if role == ClusterRole::Controller {
        return Vec::new();
    }
    let mut args = vec![
        format!("--cgroup-root=/{}", slice_name(job)),
        "--runtime-cgroups=".to_string(),
        "--kubelet-cgroups=".to_string(),
    ];
    let reserved = system_reserved(role, budget, host);
    if !reserved.is_empty() {
        args.push(format!("--system-reserved={}", reserved.join(",")));
    }
    args
}

fn system_reserved(role: ClusterRole, budget: &ClusterBudget, host: HostFacts) -> Vec<String> {
    let mut reserved = Vec::new();
    let cpus = i64::from(host.cpus) - i64::from(budget.cpu_count);
    if cpus > 0 {
        reserved.push(format!("cpu={cpus}"));
    }
    let host_mem = i128::from(host.mem_total_bytes);
    let allocated = budget
        .memory_max_bytes
        .map_or(host_mem, |max| i128::from(max).min(host_mem));
    let control_plane = if role == ClusterRole::Single {
        SINGLE_NODE_CONTROL_PLANE_RESERVE_BYTES
    } else {
        0
    };
    let memory = host_mem - allocated - KUBELET_EVICTION_MARGIN_BYTES + control_plane;
    if memory > 0 {
        reserved.push(format!("memory={}Ki", memory / 1024));
    }
    reserved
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
        Ok(Self {
            cpus: count_cpus(&online)?,
            mem_total_bytes: parse_mem_total_bytes(&meminfo)
                .context("MemTotal missing from /proc/meminfo")?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn budget(cpus: &str, count: u32, mem: Option<u64>) -> ClusterBudget {
        ClusterBudget {
            cpus: cpus.to_string(),
            cpu_count: count,
            memory_max_bytes: mem,
            swap_max_bytes: None,
            pids_max: None,
        }
    }

    const GIB: u64 = 1024 * 1024 * 1024;

    #[test]
    fn a_cpu_list_with_ranges_is_counted() {
        assert_eq!(count_cpus("0-3,8").unwrap(), 5);
        assert_eq!(count_cpus("7").unwrap(), 1);
        assert_eq!(count_cpus("0-1\n").unwrap(), 2);
        assert!(count_cpus("3-1").is_err());
        assert!(count_cpus("a").is_err());
    }

    #[test]
    fn the_budget_reads_ranges_max_and_limits() {
        let b =
            ClusterBudget::parse("0-3,8\n", Some("8326742016\n"), Some("0"), Some("4096")).unwrap();
        assert_eq!(
            b,
            ClusterBudget {
                cpus: "0-3,8".into(),
                cpu_count: 5,
                memory_max_bytes: Some(8326742016),
                swap_max_bytes: Some(0),
                pids_max: Some(4096),
            }
        );
        let open = ClusterBudget::parse("0", Some("max"), Some("max"), Some("max")).unwrap();
        assert_eq!(open.memory_max_bytes, None);
        assert_eq!(open.swap_max_bytes, None);
        assert_eq!(open.pids_max, None);
        let absent = ClusterBudget::parse("0", None, None, None).unwrap();
        assert_eq!(absent.memory_max_bytes, None);
    }

    #[test]
    fn an_empty_cpuset_is_an_error() {
        assert!(ClusterBudget::parse("", Some("max"), None, None).is_err());
        assert!(ClusterBudget::parse("\n", Some("max"), None, None).is_err());
    }

    #[test]
    fn the_budget_is_read_from_a_job_cgroup_directory() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("cpuset.cpus"), "0-1\n").unwrap();
        std::fs::write(dir.path().join("memory.max"), "3221225472\n").unwrap();
        std::fs::write(dir.path().join("pids.max"), "max\n").unwrap();
        let b = ClusterBudget::read(dir.path()).unwrap();
        assert_eq!(b.cpus, "0-1");
        assert_eq!(b.memory_max_bytes, Some(3 * GIB));
        assert_eq!(b.swap_max_bytes, None);
        assert_eq!(b.pids_max, None);

        std::fs::write(dir.path().join("cpuset.cpus"), "\n").unwrap();
        assert!(ClusterBudget::read(dir.path()).is_err());
        std::fs::remove_file(dir.path().join("cpuset.cpus")).unwrap();
        assert!(ClusterBudget::read(dir.path()).is_err());
    }

    #[test]
    fn the_slice_name_has_no_dash_and_round_trips() {
        assert_eq!(slice_name(7), "spurk8s_7.slice");
        assert_eq!(slice_job("spurk8s_7.slice"), Some(7));
        assert_eq!(slice_job("spurk8s_x.slice"), None);
        assert_eq!(slice_job("spurk8s_7.service"), None);
        assert_eq!(slice_job("other_7.slice"), None);
    }

    #[test]
    fn the_slice_text_mirrors_the_budget_and_never_sets_memory_high() {
        let mut b = budget("0-1", 2, Some(3 * GIB));
        b.swap_max_bytes = Some(0);
        b.pids_max = Some(4096);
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
             TasksMax=4096\n"
        );
        assert!(!text.contains("MemoryHigh"));
        let open = render_slice(7, &budget("2,4", 2, None));
        assert!(!open.contains("MemoryMax") && !open.contains("MemoryHigh"));
        assert!(open.contains("AllowedCPUs=2,4\n"));
    }

    #[test]
    fn a_worker_reserves_what_the_allocation_leaves_of_the_host() {
        let host = HostFacts {
            cpus: 4,
            mem_total_bytes: 8 * GIB,
        };
        let args = kubelet_extra_args(
            ClusterRole::Worker,
            7,
            &budget("0-1", 2, Some(3 * GIB)),
            host,
        );
        assert_eq!(
            args,
            vec![
                "--cgroup-root=/spurk8s_7.slice",
                "--runtime-cgroups=",
                "--kubelet-cgroups=",
                "--system-reserved=cpu=2,memory=5140480Ki",
            ]
        );
    }

    #[test]
    fn a_single_node_cluster_adds_the_control_plane_reserve() {
        let host = HostFacts {
            cpus: 4,
            mem_total_bytes: 8 * GIB,
        };
        let args = kubelet_extra_args(
            ClusterRole::Single,
            7,
            &budget("0-1", 2, Some(3 * GIB)),
            host,
        );
        assert_eq!(
            args.last().map(String::as_str),
            Some("--system-reserved=cpu=2,memory=6189056Ki")
        );
    }

    #[test]
    fn a_zero_reserve_component_is_omitted() {
        let host = HostFacts {
            cpus: 2,
            mem_total_bytes: 8 * GIB,
        };
        let worker = kubelet_extra_args(ClusterRole::Worker, 7, &budget("0-1", 2, None), host);
        assert_eq!(worker.len(), 3, "no --system-reserved: {worker:?}");
        let single = kubelet_extra_args(ClusterRole::Single, 7, &budget("0-1", 2, None), host);
        assert_eq!(
            single.last().map(String::as_str),
            Some("--system-reserved=memory=946176Ki")
        );
    }

    #[test]
    fn a_controller_gets_no_kubelet_arguments() {
        let host = HostFacts {
            cpus: 4,
            mem_total_bytes: 8 * GIB,
        };
        assert!(
            kubelet_extra_args(ClusterRole::Controller, 7, &budget("0", 1, None), host).is_empty()
        );
    }

    #[test]
    fn mem_total_is_read_in_bytes() {
        let meminfo = "MemFree:  1 kB\nMemTotal:       8131960 kB\nBuffers: 2 kB\n";
        assert_eq!(parse_mem_total_bytes(meminfo), Some(8131960 * 1024));
        assert_eq!(parse_mem_total_bytes("MemFree: 1 kB\n"), None);
    }
}
