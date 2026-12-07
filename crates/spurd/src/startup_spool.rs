// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use crate::agent_server::AgentService;
use crate::spool_fs::{
    budget_exhausted, directory_names, kept_reason, open_child, open_directory, JobSpool, SpoolRoot,
};
use nix::fcntl::{openat, OFlag};
use nix::sys::stat::Mode;
use spur_core::job::JobState;
use spur_proto::proto::GetJobsResponse;
use std::collections::hash_map::Entry;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};

const QUERY_BATCH_SIZE: usize = 128;
const QUERY_RETRY_INITIAL: Duration = Duration::from_millis(if cfg!(test) { 10 } else { 500 });
const QUERY_RETRY_MAX: Duration = Duration::from_secs(5);
pub(crate) const STARTUP_CLEANUP_BUDGET: Duration = Duration::from_secs(60);

pub(crate) struct ActivityPaths {
    pub(crate) proc_root: PathBuf,
    pub(crate) cgroup_root: PathBuf,
    pub(crate) runtime_root: PathBuf,
    pub(crate) cgroups_enabled: bool,
    pub(crate) supervisor_uid: u32,
    pub(crate) budget: Duration,
    #[cfg(test)]
    pub(crate) worker_gate: Option<Arc<(tokio::sync::Notify, std::sync::Barrier)>>,
}

#[derive(Debug, Default)]
pub(crate) struct CleanupSummary {
    pub(crate) deleted: usize,
    pub(crate) retained: usize,
    pub(crate) errors: usize,
}

impl CleanupSummary {
    fn log(&self) {
        info!(
            deleted = self.deleted,
            retained = self.retained,
            errors = self.errors,
            "startup job spool cleanup finished"
        );
    }
}

struct Candidate {
    root: Arc<SpoolRoot>,
    spool: JobSpool,
    path: PathBuf,
}

pub(crate) async fn run(
    service: &AgentService,
    roots: Vec<PathBuf>,
    paths: ActivityPaths,
) -> CleanupSummary {
    let mut summary = CleanupSummary::default();
    let deadline = Instant::now() + paths.budget;
    if !paths.cgroups_enabled {
        warn!("skipped startup job spool cleanup: cgroups are disabled");
        summary.log();
        return summary;
    }
    let discovery = tokio::task::spawn_blocking(move || discover(roots));
    let candidates = match tokio::time::timeout_at(deadline.into(), discovery).await {
        Ok(Ok(candidates)) => candidates,
        Ok(Err(error)) => {
            warn!(%error, "startup spool discovery failed");
            summary.errors += 1;
            summary.log();
            return summary;
        }
        Err(_) => {
            warn!("startup spool discovery exceeded its time budget; startup will continue");
            summary.log();
            return summary;
        }
    };
    let paths = Arc::new(paths);
    let ids: Vec<_> = candidates
        .iter()
        .map(|c| c.spool.job_id)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let mut candidates: HashMap<u32, Vec<Candidate>> =
        candidates
            .into_iter()
            .fold(HashMap::new(), |mut map, candidate| {
                map.entry(candidate.spool.job_id)
                    .or_default()
                    .push(candidate);
                map
            });
    let mut reported_hidden_jobs = false;
    for batch in ids.chunks(QUERY_BATCH_SIZE) {
        if Instant::now() >= deadline {
            retain_remaining(&candidates, "cleanup time budget exhausted", &mut summary);
            warn!("stopped startup spool cleanup at its time budget; startup will continue");
            break;
        }
        let Some(response) = query_with_retry(service, batch, deadline).await else {
            retain_remaining(&candidates, "controller query unavailable", &mut summary);
            break;
        };
        let confirmed = controller_confirmed(&response, batch);
        if response.authoritative && !response.unrestricted_visibility && !reported_hidden_jobs {
            let reported: HashSet<_> = response.jobs.iter().map(|job| job.job_id).collect();
            if batch.iter().any(|id| !reported.contains(id)) {
                reported_hidden_jobs = true;
                info!("retaining job spools the controller does not show: private job data hides other users' jobs from this node");
            }
        }
        let mut eligible = Vec::new();
        let mut unconfirmed = 0;
        for &job_id in batch {
            let job_candidates = candidates.remove(&job_id).unwrap_or_default();
            if !confirmed.contains(&job_id) {
                for candidate in &job_candidates {
                    debug!(job_id, path = %candidate.path.display(), "retained job spool: controller has not confirmed terminality or absence");
                }
                unconfirmed += job_candidates.len();
                continue;
            }
            eligible.extend(job_candidates);
        }
        if unconfirmed > 0 {
            info!(
                count = unconfirmed,
                "retained job spools: controller has not confirmed terminality or absence"
            );
            summary.retained += unconfirmed;
        }
        if eligible.is_empty() {
            continue;
        }
        let count = eligible.len();
        let (eligible, inventory) = match fresh_inventory(eligible, paths.clone(), deadline).await {
            Ok(found) => found,
            Err(error) => {
                summary.retained += count;
                warn!(count, %error, "retained directories: activity inventory uncertain");
                retain_remaining(&candidates, "activity inventory uncertain", &mut summary);
                break;
            }
        };
        let mut by_job: HashMap<u32, Vec<Candidate>> = HashMap::new();
        for candidate in eligible {
            by_job
                .entry(candidate.spool.job_id)
                .or_default()
                .push(candidate);
        }
        let mut eligible = Vec::new();
        let mut guards = Vec::new();
        for job_id in batch {
            let Some(job_candidates) = by_job.remove(job_id) else {
                continue;
            };
            let Some(guard) = service.spool_try_lifecycle_guard(*job_id) else {
                summary.retained += job_candidates.len();
                info!(job_id, "retained directories: local lifecycle is busy");
                continue;
            };
            if let Some(reason) = service.spool_local_owner(*job_id).await {
                summary.retained += job_candidates.len();
                info!(job_id, reason, "retained locally owned directories");
                continue;
            }
            guards.push(guard);
            eligible.extend(job_candidates);
        }
        if eligible.is_empty() {
            continue;
        }
        let in_flight = eligible.len();
        #[cfg(test)]
        let gate = paths.worker_gate.clone();
        // Keep guards in the worker so cancellation cannot release launch exclusion
        // while blocking filesystem operations still run.
        let worker = tokio::task::spawn_blocking(move || {
            let _guards = guards;
            #[cfg(test)]
            if let Some(gate) = &gate {
                gate.0.notify_one();
                gate.1.wait();
            }
            clean_inactive(eligible, &inventory, deadline)
        });
        // A worker stuck in the kernel keeps its guards; its own deadline checks stop late deletions.
        let Ok(worker) = tokio::time::timeout_at(deadline.into(), worker).await else {
            summary.retained += in_flight;
            retain_remaining(&candidates, "cleanup time budget exhausted", &mut summary);
            warn!(
                undecided = in_flight,
                "startup spool cleanup worker exceeded its time budget; startup will continue"
            );
            break;
        };
        match worker {
            Ok(batch_summary) => {
                summary.deleted += batch_summary.deleted;
                summary.retained += batch_summary.retained;
                summary.errors += batch_summary.errors;
            }
            Err(error) => {
                summary.retained += in_flight;
                summary.errors += 1;
                warn!(%error, "startup spool cleanup worker failed");
            }
        }
    }
    summary.log();
    summary
}

async fn fresh_inventory(
    candidates: Vec<Candidate>,
    paths: Arc<ActivityPaths>,
    deadline: Instant,
) -> io::Result<(Vec<Candidate>, Arc<Inventory>)> {
    let worker = tokio::task::spawn_blocking(move || {
        let inventory = activity_inventory(&candidates, &paths, deadline);
        (candidates, inventory)
    });
    let (candidates, inventory) = tokio::time::timeout_at(deadline.into(), worker)
        .await
        .map_err(|_| budget_exhausted())?
        .map_err(io::Error::other)?;
    Ok((candidates, Arc::new(inventory?)))
}

async fn query_with_retry(
    service: &AgentService,
    batch: &[u32],
    deadline: Instant,
) -> Option<GetJobsResponse> {
    let mut backoff = QUERY_RETRY_INITIAL;
    loop {
        let query = service.reporter.query_spool_jobs(batch.to_vec());
        match tokio::time::timeout_at(deadline.into(), query).await {
            Ok(Ok(response)) => return Some(response),
            Ok(Err(error))
                if crate::reporter::spool_query_retryable(&error)
                    && Instant::now() + backoff < deadline =>
            {
                debug!(%error, "retrying startup spool query");
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(QUERY_RETRY_MAX);
            }
            Ok(Err(error)) => {
                warn!(%error, "stopped startup spool queries; startup will continue");
                return None;
            }
            Err(_) => {
                warn!("stopped startup spool cleanup at its time budget; startup will continue");
                return None;
            }
        }
    }
}

fn retain_remaining(
    candidates: &HashMap<u32, Vec<Candidate>>,
    reason: &str,
    summary: &mut CleanupSummary,
) {
    let count = candidates.values().map(Vec::len).sum::<usize>();
    for candidate in candidates.values().flatten() {
        debug!(job_id = candidate.spool.job_id, path = %candidate.path.display(), reason, "retained job spool");
    }
    if count > 0 {
        warn!(count, reason, "retained remaining job spools");
    }
    summary.retained += count;
}

/// Ids in `batch` the controller reports terminal, or with full visibility no longer keeps below its next id.
pub(crate) fn controller_confirmed(response: &GetJobsResponse, batch: &[u32]) -> HashSet<u32> {
    if !response.authoritative {
        return HashSet::new();
    }
    let mut terminal = HashMap::<u32, bool>::new();
    for job in &response.jobs {
        let done = JobState::from_proto_i32(job.state).is_some_and(|state| state.is_terminal());
        // Conflicting duplicate records cannot establish terminality.
        terminal
            .entry(job.job_id)
            .and_modify(|known| *known &= done)
            .or_insert(done);
    }
    batch
        .iter()
        .copied()
        .filter(|id| {
            terminal
                .get(id)
                .copied()
                .unwrap_or(response.unrestricted_visibility && *id < response.next_job_id)
        })
        .collect()
}

fn discover(paths: Vec<PathBuf>) -> Vec<Candidate> {
    let mut candidates = Vec::new();
    let mut roots = HashSet::new();
    for path in paths {
        let root = match SpoolRoot::open(path.clone()) {
            Ok(root) => Arc::new(root),
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => {
                warn!(root = %path.display(), %error, "skipped unsafe or unreadable spool root");
                continue;
            }
        };
        let spools = match root.identity() {
            Ok(identity) if !roots.insert(identity) => continue,
            Ok(_) => root.candidates(),
            Err(error) => Err(error),
        };
        let spools = match spools {
            Ok(spools) => spools,
            Err(error) => {
                warn!(root = %path.display(), %error, "skipped unreadable spool inventory");
                continue;
            }
        };
        candidates.extend(spools.into_iter().map(|spool| Candidate {
            path: root.job_path(spool.job_id),
            root: root.clone(),
            spool,
        }));
    }
    candidates
}

fn clean_inactive(
    candidates: Vec<Candidate>,
    inventory: &Inventory,
    deadline: Instant,
) -> CleanupSummary {
    let mut summary = CleanupSummary::default();
    for candidate in candidates {
        let job_id = candidate.spool.job_id;
        let path = &candidate.path;
        let held = if inventory.protected.contains(&job_id) {
            Ok(true)
        } else {
            candidate
                .root
                .holds_any(&candidate.spool, &inventory.held, Some(deadline))
        };
        let result = match held {
            Ok(true) => {
                info!(job_id, path = %path.display(), "retained job spool: runtime session, cgroup or process still holds it");
                summary.retained += 1;
                continue;
            }
            Ok(false) if Instant::now() >= deadline => Err(budget_exhausted()),
            Ok(false) => candidate.root.delete(&candidate.spool, Some(deadline)),
            Err(error) => Err(error),
        };
        match result {
            Ok(()) => {
                summary.deleted += 1;
                info!(job_id, path = %path.display(), "deleted orphan job spool");
            }
            Err(error) => match kept_reason(&error) {
                Some(reason) => {
                    summary.retained += 1;
                    warn!(job_id, path = %path.display(), "kept job spool: {reason}");
                }
                None => {
                    summary.errors += 1;
                    warn!(job_id, path = %path.display(), %error, "failed to delete orphan job spool; will reconsider on next startup");
                }
            },
        }
    }
    summary
}

struct Inventory {
    protected: HashSet<u32>,
    held: HashSet<(u64, u64)>,
    namespaces: HashSet<PathBuf>,
}

fn activity_inventory(
    candidates: &[Candidate],
    paths: &ActivityPaths,
    deadline: Instant,
) -> io::Result<Inventory> {
    let mut inventory = Inventory {
        protected: retained_sessions(&paths.runtime_root)?,
        held: HashSet::new(),
        namespaces: HashSet::new(),
    };
    inventory
        .protected
        .extend(populated_jobs(&paths.cgroup_root)?);
    inspect_processes(paths, candidates, deadline, &mut inventory)?;
    Ok(inventory)
}

fn optional_directory(path: &Path) -> io::Result<Option<File>> {
    match open_directory(path) {
        Ok(directory) => Ok(Some(directory)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn retained_sessions(root: &Path) -> io::Result<HashSet<u32>> {
    let mut protected = HashSet::new();
    let Some(directory) = optional_directory(root)? else {
        return Ok(protected);
    };
    for name in directory_names(&directory)? {
        if name == "cleanup" {
            continue;
        }
        let entry = match open_child(&directory, &name, OFlag::O_PATH) {
            Ok(entry) => entry,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let metadata = entry.metadata()?;
        if !metadata.is_dir() && !metadata.is_symlink() {
            continue;
        }
        let id = name
            .to_str()
            .and_then(|s| s.split('.').next())
            .and_then(|s| s.parse::<u32>().ok())
            .filter(|id| *id > 0);
        let Some(id) = id else {
            return Err(io::Error::other("unidentified retained runtime session"));
        };
        protected.insert(id);
    }
    Ok(protected)
}

fn populated_jobs(root: &Path) -> io::Result<HashSet<u32>> {
    let parent = root
        .parent()
        .ok_or_else(|| io::Error::other("cgroup root has no parent"))?;
    let parent = open_directory(parent)?;
    // Population is read from cgroup v2 `cgroup.events`; without v2 nothing proves a job idle.
    open_child(&parent, OsStr::new("cgroup.controllers"), OFlag::O_RDONLY)?;
    let mut protected = HashSet::new();
    let Some(directory) = optional_directory(root)? else {
        return Ok(protected);
    };
    for name in directory_names(&directory)? {
        let Some(name_str) = name.to_str() else {
            return Err(io::Error::other("unidentified cgroup"));
        };
        let Some(rest) = name_str.strip_prefix("job_") else {
            continue;
        };
        let Some(id) = rest
            .split('_')
            .next()
            .and_then(|s| s.parse::<u32>().ok())
            .filter(|id| *id > 0)
        else {
            return Err(io::Error::other("unidentified job cgroup"));
        };
        let populated = open_child(&directory, &name, OFlag::O_RDONLY | OFlag::O_DIRECTORY)
            .and_then(|job| cgroup_populated(&job));
        match populated {
            Ok(true) => {
                protected.insert(id);
            }
            Ok(false) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(protected)
}

fn cgroup_populated(directory: &File) -> io::Result<bool> {
    let mut events = String::new();
    open_child(directory, OsStr::new("cgroup.events"), OFlag::O_RDONLY)?
        .read_to_string(&mut events)?;
    let values: Vec<_> = events
        .lines()
        .filter_map(|line| line.strip_prefix("populated "))
        .collect();
    match values.as_slice() {
        ["1"] => Ok(true),
        ["0"] => Ok(false),
        _ => Err(io::Error::other("invalid cgroup population metadata")),
    }
}

fn inspect_processes(
    paths: &ActivityPaths,
    candidates: &[Candidate],
    deadline: Instant,
    inventory: &mut Inventory,
) -> io::Result<()> {
    let own_namespace = mount_namespace(&paths.proc_root.join("self"))?;
    let own_root = TaskRoot::open_path(Path::new("/"))?;
    let mut seen_namespaces = HashSet::new();
    seen_namespaces.extend(own_namespace.clone());
    inspect_namespace_pins(&paths.proc_root.join("self"), inventory)?;
    let devices: HashSet<u64> = candidates
        .iter()
        .map(|candidate| candidate.spool.device())
        .collect();
    let host = MountTable::read(&paths.proc_root.join("self/mountinfo"))?;
    let mut namespaces = HashMap::<(PathBuf, RootIdentity), MountView>::new();
    let mut complete_namespaces = HashSet::new();
    let mut required_namespaces = HashSet::new();
    for entry in fs::read_dir(&paths.proc_root)? {
        if Instant::now() >= deadline {
            return Err(budget_exhausted());
        }
        let entry = entry?;
        let Some(_pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        let process = entry.path();
        let Some(before) = read_process_stat(&process)? else {
            continue;
        };
        let result = (|| {
            let mut found = false;
            // Threads share one address space, so its argv and environment are read once.
            let mut memory_read = false;
            for task in fs::read_dir(process.join("task"))? {
                if Instant::now() >= deadline {
                    return Err(budget_exhausted());
                }
                let task = task?;
                if task
                    .file_name()
                    .to_str()
                    .and_then(|name| name.parse::<u32>().ok())
                    .is_none()
                {
                    continue;
                }
                found = true;
                let task = task.path();
                let Some(before) = read_process_stat(&task)? else {
                    continue;
                };
                let kernel_thread = is_kernel_thread(&before)?;
                let namespace = mount_namespace(&task);
                let root = TaskRoot::open_task(&task, kernel_thread);
                let result = (|| {
                    let namespace = namespace
                        .as_ref()
                        .map_err(|error| io::Error::new(error.kind(), error.to_string()))?;
                    seen_namespaces.extend(namespace.clone());
                    let root = root
                        .as_ref()
                        .map_err(|error| io::Error::new(error.kind(), error.to_string()))?;
                    match (namespace.as_ref(), root.as_ref()) {
                        (Some(namespace), Some(root))
                            if Some(namespace) != own_namespace.as_ref()
                                || root.identity != own_root.identity =>
                        {
                            let view = match namespaces.entry((namespace.clone(), root.identity)) {
                                Entry::Occupied(entry) => &*entry.into_mut(),
                                Entry::Vacant(entry) => {
                                    let table = MountTable::read(&task.join("mountinfo"))?;
                                    inspect_namespace_pins(&task, inventory)?;
                                    if table.mounts.is_empty() {
                                        return Err(io::Error::other("empty mount table"));
                                    }
                                    &*entry.insert(MountView {
                                        _root: root.directory.try_clone()?,
                                        table,
                                    })
                                }
                            };
                            if root.is_namespace_root(&view.table) {
                                complete_namespaces.insert(namespace.clone());
                            }
                        }
                        _ => {}
                    }
                    let holders = HolderFilter { devices: &devices };
                    inspect_process(
                        &task,
                        paths.supervisor_uid,
                        kernel_thread,
                        !memory_read,
                        candidates,
                        &holders,
                        inventory,
                    )
                })();
                let Some(after) = read_process_stat(&task)? else {
                    continue;
                };
                if process_identity(&before)? != process_identity(&after)?
                    || kernel_thread != is_kernel_thread(&after)?
                {
                    return Err(io::Error::other(
                        "task identity changed during spool inventory",
                    ));
                }
                if result.is_err() && matches!(process_state(&after)?, b"Z" | b"X") {
                    continue;
                }
                let namespace = namespace?;
                if namespace != mount_namespace(&task)? {
                    return Err(io::Error::other(
                        "task namespace changed during spool inventory",
                    ));
                }
                if root?.as_ref().map(TaskRoot::view_identity)
                    != TaskRoot::open_task(&task, kernel_thread)?
                        .as_ref()
                        .map(TaskRoot::view_identity)
                {
                    return Err(io::Error::other("task root changed during spool inventory"));
                }
                result?;
                memory_read |= !matches!(process_state(&after)?, b"Z" | b"X");
                required_namespaces.extend(namespace);
            }
            if !found {
                return Err(io::Error::other("empty task inventory for a live process"));
            }
            Ok(())
        })();
        let Some(after) = read_process_stat(&process)? else {
            continue;
        };
        if process_identity(&before)? != process_identity(&after)? {
            return Err(io::Error::other(
                "process identity changed during spool inventory",
            ));
        }
        result?;
    }
    if !inventory.namespaces.is_subset(&seen_namespaces) {
        return Err(io::Error::other(
            "an uninspected mount namespace is held open",
        ));
    }
    if required_namespaces
        .iter()
        .chain(&inventory.namespaces)
        .any(|namespace| {
            Some(namespace) != own_namespace.as_ref() && !complete_namespaces.contains(namespace)
        })
    {
        return Err(io::Error::other(
            "a mount namespace has no complete root view",
        ));
    }
    protect_bound_candidates(candidates, &host, &namespaces, &mut inventory.protected);
    Ok(())
}

// An exported subtree can stay mounted without any process holding a path or inode in it.
fn protect_bound_candidates(
    candidates: &[Candidate],
    host: &MountTable,
    namespaces: &HashMap<(PathBuf, RootIdentity), MountView>,
    protected: &mut HashSet<u32>,
) {
    for candidate in candidates {
        let (Some(parent), Some(name)) = (candidate.path.parent(), candidate.path.file_name())
        else {
            continue;
        };
        let Some((device, inside)) = host.locate(parent) else {
            continue;
        };
        let inside = inside.join(name);
        // Foreign namespaces can reuse this path spelling without sharing our mount point.
        let bound = host
            .mounts
            .iter()
            .filter(|mount| !mount.point.starts_with(&candidate.path))
            .chain(namespaces.values().flat_map(|view| &view.table.mounts))
            .any(|mount| {
                if mount.device != device {
                    return false;
                }
                if mount.root.starts_with(&inside) {
                    return true;
                }
                if !inside.starts_with(&mount.root) {
                    return false;
                }
                // An inherited ancestor at its original address exports no additional alias.
                !candidate.path.starts_with(&mount.point)
                    || !host.mounts.iter().any(|original| {
                        original.device == mount.device
                            && original.root == mount.root
                            && original.point == mount.point
                    })
            });
        if bound {
            protected.insert(candidate.spool.job_id);
        }
    }
}

fn mount_namespace(process: &Path) -> io::Result<Option<PathBuf>> {
    match fs::read_link(process.join("ns/mnt")) {
        Ok(namespace) => Ok(Some(namespace)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn inspect_namespace_pins(process: &Path, inventory: &mut Inventory) -> io::Result<()> {
    let info = match fs::read_to_string(process.join("mountinfo")) {
        Ok(info) => info,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let mut mounts = Vec::new();
    for line in info.lines() {
        let Some((left, right)) = line.split_once(" - ") else {
            continue;
        };
        let fields: Vec<_> = left.split_whitespace().collect();
        let (Some(id), Some(point), Some(fstype)) = (
            fields.first().and_then(|field| field.parse::<u64>().ok()),
            fields.get(4),
            right.split_whitespace().next(),
        ) else {
            return Err(io::Error::other("invalid mount table entry"));
        };
        mounts.push((id, PathBuf::from(unescape_mount_path(point)), fstype));
    }
    let pins: Vec<_> = mounts
        .iter()
        .filter(|(_, _, fstype)| *fstype == "nsfs")
        .collect();
    if pins.is_empty() {
        return Ok(());
    }
    // A FUSE or network mount above a pin could stall the lookup; a remote `/` stalls the agent anyway.
    if pins.iter().any(|(_, point, _)| {
        mounts.iter().any(|(_, above, fstype)| {
            above != point
                && point.starts_with(above)
                && (fstype.starts_with("fuse")
                    || (above != Path::new("/") && is_remote_or_fuse(fstype)))
        })
    }) {
        return Err(io::Error::other(
            "a namespace pin lies below a FUSE or network mount",
        ));
    }
    let root = open_task_root(process)?;
    for (id, point, _) in pins {
        let relative = point
            .strip_prefix("/")
            .map_err(|_| io::Error::other("relative namespace mount point"))?;
        if let Some(namespace) = pinned_mount_namespace(&root, relative, *id)? {
            inventory.namespaces.insert(namespace);
        }
    }
    Ok(())
}

fn open_task_root(process: &Path) -> io::Result<File> {
    fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC)
        .open(process.join("root"))
}

fn pinned_mount_namespace(root: &File, point: &Path, id: u64) -> io::Result<Option<PathBuf>> {
    let pin = open_beneath(root, point)?;
    if crate::spool_fs::mount_id(&pin)? != id {
        return Err(io::Error::other(
            "namespace mount changed during inspection",
        ));
    }
    let target = fs::read_link(format!("/proc/self/fd/{}", pin.as_raw_fd()))?;
    Ok(target
        .as_os_str()
        .as_bytes()
        .starts_with(b"mnt:[")
        .then_some(target))
}

/// The task controls every component below its root, so no component may be a link or `..`.
fn open_beneath(root: &File, path: &Path) -> io::Result<File> {
    let mut current = root.try_clone()?;
    for component in path.components() {
        let std::path::Component::Normal(name) = component else {
            return Err(io::Error::other("namespace pin path is not canonical"));
        };
        let next: File = openat(
            &current,
            name,
            OFlag::O_PATH | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::empty(),
        )?
        .into();
        if next.metadata()?.file_type().is_symlink() {
            return Err(io::Error::from_raw_os_error(libc::ELOOP));
        }
        current = next;
    }
    Ok(current)
}

fn is_remote_or_fuse(fstype: &str) -> bool {
    fstype.starts_with("fuse")
        || matches!(
            fstype,
            "nfs"
                | "nfs4"
                | "cifs"
                | "smb3"
                | "smbfs"
                | "ceph"
                | "9p"
                | "afs"
                | "glusterfs"
                | "lustre"
                | "gpfs"
                | "beegfs"
                | "virtiofs"
        )
}

fn read_process_stat(process: &Path) -> io::Result<Option<Vec<u8>>> {
    match fs::read(process.join("stat")) {
        Ok(stat) => Ok(Some(stat)),
        // procfs reports ESRCH when a task exits after its stat file was opened.
        Err(error)
            if error.kind() == io::ErrorKind::NotFound
                || error.raw_os_error() == Some(libc::ESRCH) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

fn stat_field(stat: &[u8], index: usize) -> io::Result<&[u8]> {
    let end = stat
        .iter()
        .rposition(|b| *b == b')')
        .ok_or_else(|| io::Error::other("invalid process stat"))?;
    stat[end + 1..]
        .split(|b| b.is_ascii_whitespace())
        .filter(|s| !s.is_empty())
        .nth(index)
        .ok_or_else(|| io::Error::other("truncated process stat"))
}

fn is_kernel_thread(stat: &[u8]) -> io::Result<bool> {
    const PF_KTHREAD: u32 = 1 << 21;
    let flags = std::str::from_utf8(stat_field(stat, 6)?)
        .map_err(|_| io::Error::other("invalid process flags"))?
        .parse::<u32>()
        .map_err(|_| io::Error::other("invalid process flags"))?;
    Ok(flags & PF_KTHREAD != 0)
}

fn process_identity(stat: &[u8]) -> io::Result<&[u8]> {
    stat_field(stat, 19)
}

fn process_state(stat: &[u8]) -> io::Result<&[u8]> {
    stat_field(stat, 0)
}

fn cached_inode_identity(directory: &File) -> io::Result<(u64, u64)> {
    let mut metadata = unsafe { std::mem::zeroed::<libc::statx>() };
    // Pinned identity must not force remote filesystem metadata to refresh.
    let result = unsafe {
        libc::statx(
            directory.as_raw_fd(),
            c"".as_ptr(),
            libc::AT_EMPTY_PATH | libc::AT_STATX_DONT_SYNC,
            libc::STATX_INO,
            &mut metadata,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    if metadata.stx_mask & libc::STATX_INO == 0 {
        return Err(io::Error::other("cannot establish cached inode identity"));
    }
    Ok((
        libc::makedev(metadata.stx_dev_major, metadata.stx_dev_minor),
        metadata.stx_ino,
    ))
}

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
struct RootIdentity {
    device: u64,
    inode: u64,
    mount_id: u64,
}

impl RootIdentity {
    fn read(directory: &File) -> io::Result<Self> {
        let (device, inode) = cached_inode_identity(directory)?;
        let mount_id = crate::spool_fs::mount_id(directory)?;
        Ok(Self {
            device,
            inode,
            mount_id,
        })
    }
}

struct TaskRoot {
    directory: File,
    identity: RootIdentity,
    parent: RootIdentity,
}

impl TaskRoot {
    fn open_path(path: &Path) -> io::Result<Self> {
        let directory = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC)
            .open(path)?;
        // The agent's lookup boundary lets a foreign task's chroot reveal its actual parent.
        let parent: File = openat(
            &directory,
            "..",
            OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
            Mode::empty(),
        )?
        .into();
        Ok(Self {
            identity: RootIdentity::read(&directory)?,
            parent: RootIdentity::read(&parent)?,
            directory,
        })
    }

    fn open_task(task: &Path, kernel_thread: bool) -> io::Result<Option<Self>> {
        match Self::open_path(&task.join("root")) {
            Ok(root) => Ok(Some(root)),
            Err(error) if kernel_thread && error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn view_identity(&self) -> (RootIdentity, RootIdentity) {
        (self.identity, self.parent)
    }

    fn is_namespace_root(&self, table: &MountTable) -> bool {
        self.identity == self.parent
            && table
                .mounts
                .iter()
                .any(|mount| mount.id == self.identity.mount_id && mount.point == Path::new("/"))
    }
}

struct MountView {
    _root: File,
    table: MountTable,
}

struct HolderFilter<'a> {
    devices: &'a HashSet<u64>,
}

struct Mount {
    id: u64,
    device: String,
    root: PathBuf,
    point: PathBuf,
}

struct MountTable {
    mounts: Vec<Mount>,
}

impl MountTable {
    fn read(path: &Path) -> io::Result<Self> {
        let info = match fs::read_to_string(path) {
            Ok(info) => info,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(Self { mounts: Vec::new() })
            }
            Err(error) => return Err(error),
        };
        let mounts = info
            .lines()
            .filter_map(|line| {
                let (left, _) = line.split_once(" - ")?;
                let fields: Vec<_> = left.split(' ').collect();
                Some(Mount {
                    id: fields.first()?.parse().ok()?,
                    device: (*fields.get(2)?).to_owned(),
                    root: PathBuf::from(unescape_mount_path(fields.get(3)?)),
                    point: PathBuf::from(unescape_mount_path(fields.get(4)?)),
                })
            })
            .collect();
        Ok(Self { mounts })
    }

    fn containing(&self, path: &Path) -> Option<&Mount> {
        self.mounts
            .iter()
            .filter(|mount| path.starts_with(&mount.point))
            .max_by_key(|mount| mount.point.as_os_str().len())
    }

    /// The filesystem holding `path` and the path within that filesystem.
    fn locate(&self, path: &Path) -> Option<(String, PathBuf)> {
        let mount = self.containing(path)?;
        let rest = path.strip_prefix(&mount.point).ok()?;
        Some((mount.device.clone(), mount.root.join(rest)))
    }
}

fn unescape_mount_path(point: &str) -> String {
    point
        .replace("\\040", " ")
        .replace("\\011", "\t")
        .replace("\\012", "\n")
        .replace("\\134", "\\")
}

/// Real and effective uid from `/proc/<pid>/status`; unlike the directory owner, a process cannot fake these.
fn process_uids(path: &Path) -> io::Result<(u32, u32)> {
    let status = fs::read_to_string(path.join("status"))?;
    let uids = status
        .lines()
        .find_map(|line| line.strip_prefix("Uid:"))
        .map(|line| {
            line.split_whitespace()
                .map(str::parse::<u32>)
                .collect::<Result<Vec<_>, _>>()
        })
        .ok_or_else(|| io::Error::other("missing process uid"))?
        .map_err(|_| io::Error::other("invalid process uid"))?;
    match uids.as_slice() {
        [real, effective, ..] => Ok((*real, *effective)),
        _ => Err(io::Error::other("invalid process uid")),
    }
}

fn is_supervisor(
    path: &Path,
    supervisor_uid: u32,
    comm: &[u8],
    args: &[&[u8]],
) -> io::Result<bool> {
    if process_uids(path)? != (supervisor_uid, supervisor_uid) {
        return Ok(false);
    }
    if comm.strip_suffix(b"\n").unwrap_or(comm) == b"spurstepd"
        || args.first().is_some_and(|arg| {
            Path::new(OsStr::from_bytes(arg)).file_name() == Some(OsStr::new("spurstepd"))
        })
    {
        return Ok(true);
    }
    match fs::read_link(path.join("exe")) {
        Ok(exe) => {
            let bytes = exe.as_os_str().as_bytes();
            let exe = Path::new(OsStr::from_bytes(
                bytes.strip_suffix(b" (deleted)").unwrap_or(bytes),
            ));
            Ok(exe.file_name() == Some(OsStr::new("spurstepd")))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn inspect_process(
    path: &Path,
    supervisor_uid: u32,
    kernel_thread: bool,
    read_memory: bool,
    candidates: &[Candidate],
    holders: &HolderFilter,
    inventory: &mut Inventory,
) -> io::Result<()> {
    let cmdline = fs::read(path.join("cmdline"))?;
    let args: Vec<_> = cmdline
        .split(|b| *b == 0)
        .filter(|s| !s.is_empty())
        .collect();
    if read_memory && is_supervisor(path, supervisor_uid, &fs::read(path.join("comm"))?, &args)? {
        let Some(id) = crate::stepd::job_id_from_argv(&args) else {
            return Err(io::Error::other(format!(
                "unidentified live supervisor {}",
                path.display()
            )));
        };
        inventory.protected.insert(id);
    }
    // Kernel threads have no userspace environment; newer kernels return ESRCH for it.
    let environment = if kernel_thread || !read_memory {
        Vec::new()
    } else {
        fs::read(path.join("environ"))?
    };
    for variable in environment.split(|b| *b == 0) {
        let Some(separator) = variable.iter().position(|b| *b == b'=') else {
            continue;
        };
        let (key, value) = (&variable[..separator], &variable[separator + 1..]);
        if !matches!(
            key,
            b"SPUR_JOB_ID" | b"SPUR_JOBID" | b"SLURM_JOB_ID" | b"SLURM_JOBID"
        ) {
            continue;
        }
        match std::str::from_utf8(value)
            .ok()
            .and_then(|s| s.parse::<u32>().ok())
            .filter(|id| *id > 0)
        {
            Some(id) => {
                inventory.protected.insert(id);
            }
            None => debug!(process = %path.display(), "ignored unparsable job marker"),
        }
    }
    for link in ["cwd", "root"] {
        let link = path.join(link);
        match fs::read_link(&link) {
            Ok(_) => protect_holder(&link, candidates, holders, inventory)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound && args.is_empty() => {}
            Err(error) => return Err(error),
        }
    }
    for fd in fs::read_dir(path.join("fd"))? {
        let fd = fd?;
        protect_holder(&fd.path(), candidates, holders, inventory)?;
    }
    Ok(())
}

// Inode identity catches holders that reach a spool through another path, e.g. a bind mount.
fn protect_holder(
    holder: &Path,
    candidates: &[Candidate],
    holders: &HolderFilter,
    inventory: &mut Inventory,
) -> io::Result<()> {
    let file = match fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_CLOEXEC)
        .open(holder)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let target = fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))?;
    protect_target(&target, candidates, &mut inventory.protected);
    if target.as_os_str().as_bytes().starts_with(b"mnt:[") {
        inventory.namespaces.insert(target);
    }
    // The pin ties path and cached identity to the same object during FD replacement.
    let identity = cached_inode_identity(&file);
    match identity {
        Ok(identity) if holders.devices.contains(&identity.0) => {
            inventory.held.insert(identity);
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    Ok(())
}

fn protect_target(target: &Path, candidates: &[Candidate], protected: &mut HashSet<u32>) {
    let bytes = target.as_os_str().as_bytes();
    let target = Path::new(OsStr::from_bytes(
        bytes.strip_suffix(b" (deleted)").unwrap_or(bytes),
    ));
    for candidate in candidates {
        if target.starts_with(&candidate.path) {
            protected.insert(candidate.spool.job_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn task_root_identity_distinguishes_chroots_and_replacements() {
        let directory = tempfile::tempdir().unwrap();
        let task = directory.path().join("task");
        let first = directory.path().join("first");
        let second = directory.path().join("second");
        for path in [&task, &first, &second] {
            fs::create_dir(path).unwrap();
        }
        symlink(&first, task.join("root")).unwrap();
        let before = TaskRoot::open_task(&task, false).unwrap().unwrap();
        let table_path = directory.path().join("mountinfo");
        fs::write(
            &table_path,
            format!("{} 0 0:1 / / rw - ext4 none rw\n", before.identity.mount_id),
        )
        .unwrap();
        let table = MountTable::read(&table_path).unwrap();
        assert!(!before.is_namespace_root(&table));
        fs::remove_file(task.join("root")).unwrap();
        symlink(&second, task.join("root")).unwrap();
        let after = TaskRoot::open_task(&task, false).unwrap().unwrap();
        assert!(before.view_identity() != after.view_identity());
        assert!(before.identity.mount_id == after.identity.mount_id);
        assert!(before.identity.inode != after.identity.inode);
    }

    #[test]
    fn an_unlisted_descriptor_is_not_classified_by_a_remote_root_path() {
        let directory = tempfile::tempdir().unwrap();
        let sentinel = directory.path().join("sentinel");
        fs::write(&sentinel, "held").unwrap();
        let identity = crate::spool_fs::inode_identity(&fs::metadata(&sentinel).unwrap());
        let devices = HashSet::from([identity.0]);
        let holders = HolderFilter { devices: &devices };
        let mut inventory = Inventory {
            protected: HashSet::new(),
            held: HashSet::new(),
            namespaces: HashSet::new(),
        };
        protect_holder(&sentinel, &[], &holders, &mut inventory).unwrap();
        assert!(inventory.held.contains(&identity));
        let missing = directory.path().join("missing");
        protect_holder(&missing, &[], &holders, &mut inventory).unwrap();
    }

    #[test]
    fn namespace_references_are_classified_from_the_pinned_holder() {
        let namespace = File::open("/proc/self/ns/mnt").unwrap();
        let path = PathBuf::from(format!("/proc/self/fd/{}", namespace.as_raw_fd()));
        let expected = fs::read_link(&path).unwrap();
        let devices = HashSet::new();

        let holders = HolderFilter { devices: &devices };
        let mut inventory = Inventory {
            protected: HashSet::new(),
            held: HashSet::new(),
            namespaces: HashSet::new(),
        };
        protect_holder(&path, &[], &holders, &mut inventory).unwrap();
        assert_eq!(inventory.namespaces, HashSet::from([expected]));
    }

    fn empty_inventory() -> Inventory {
        Inventory {
            protected: HashSet::new(),
            held: HashSet::new(),
            namespaces: HashSet::new(),
        }
    }

    #[test]
    fn a_namespace_pin_is_never_resolved_through_a_task_symlink() {
        let directory = tempfile::tempdir().unwrap();
        let task = directory.path().join("task");
        let root = directory.path().join("rootfs");
        fs::create_dir_all(&task).unwrap();
        fs::create_dir_all(root.join("outside")).unwrap();
        fs::write(root.join("outside/pin"), "").unwrap();
        symlink("outside", root.join("link")).unwrap();
        symlink(&root, task.join("root")).unwrap();
        fs::write(
            task.join("mountinfo"),
            "1 0 8:1 / / rw - ext4 /dev/sda1 rw\n30 1 0:4 mnt:[1] /link/pin rw - nsfs nsfs rw\n",
        )
        .unwrap();

        let error = inspect_namespace_pins(&task, &mut empty_inventory()).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::ELOOP));
    }

    #[test]
    fn a_namespace_pin_below_a_fuse_mount_is_refused_before_any_lookup() {
        let directory = tempfile::tempdir().unwrap();
        fs::write(
            directory.path().join("mountinfo"),
            "1 0 8:1 / / rw - ext4 /dev/sda1 rw\n\
             20 1 0:50 / /home/u rw - fuse.sshfs remote rw\n\
             30 20 0:4 mnt:[1] /home/u/pin rw - nsfs nsfs rw\n",
        )
        .unwrap();

        let error = inspect_namespace_pins(directory.path(), &mut empty_inventory()).unwrap_err();
        assert!(
            error.to_string().contains("FUSE or network mount"),
            "{error}"
        );
    }

    #[test]
    fn a_namespace_pin_on_a_network_root_is_still_inspected() {
        let directory = tempfile::tempdir().unwrap();
        let task = directory.path().join("task");
        let root = directory.path().join("rootfs");
        fs::create_dir_all(&task).unwrap();
        fs::create_dir_all(root.join("run")).unwrap();
        fs::write(root.join("run/pin"), "").unwrap();
        symlink(&root, task.join("root")).unwrap();
        fs::write(
            task.join("mountinfo"),
            "1 0 0:40 / / rw - nfs4 server:/export rw\n4000000000 1 0:4 mnt:[1] /run/pin rw - nsfs nsfs rw\n",
        )
        .unwrap();

        let error = inspect_namespace_pins(&task, &mut empty_inventory()).unwrap_err();
        assert!(
            error.to_string().contains("namespace mount changed"),
            "{error}"
        );
    }
}
