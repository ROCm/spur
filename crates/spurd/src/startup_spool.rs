// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use crate::agent_server::AgentService;
use crate::spool_fs::{
    budget_exhausted, directory_names, kept_reason, open_child, open_directory, read_mounts, Bound,
    JobSpool, Mount, SpoolKind, SpoolRoot,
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
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};

const QUERY_BATCH_SIZE: usize = 128;
pub(crate) const STARTUP_CLEANUP_BUDGET: Duration = Duration::from_secs(60);

#[derive(Clone)]
pub(crate) struct ActivityPaths {
    pub(crate) proc_root: PathBuf,
    pub(crate) cgroup_root: PathBuf,
    pub(crate) runtime_root: PathBuf,
    pub(crate) cgroups_enabled: bool,
    pub(crate) supervisor_uid: u32,
    pub(crate) budget: Duration,
    pub(crate) container_root: Option<PathBuf>,
    #[cfg(test)]
    pub(crate) worker_gate: Option<Arc<(tokio::sync::Notify, std::sync::Barrier)>>,
}

#[derive(Debug, Default)]
pub(crate) struct CleanupSummary {
    pub(crate) deleted: usize,
    pub(crate) retained: usize,
    pub(crate) errors: usize,
    pub(crate) pending_rootfs: Vec<PendingRootfs>,
}

impl CleanupSummary {
    fn log(&self) {
        info!(
            deleted = self.deleted,
            retained = self.retained,
            errors = self.errors,
            queued_rootfs = self.pending_rootfs.len(),
            "startup job spool cleanup finished"
        );
    }

    fn absorb(&mut self, batch: CleanupSummary) {
        self.deleted += batch.deleted;
        self.retained += batch.retained;
        self.errors += batch.errors;
        self.pending_rootfs.extend(batch.pending_rootfs);
    }
}

struct Candidate {
    root: Arc<SpoolRoot>,
    spool: JobSpool,
    path: PathBuf,
}

/// A container rootfs in the trash, left for background deletion; its job's path is already free.
pub(crate) struct PendingRootfs(Candidate, Arc<ActivityPaths>);

impl PendingRootfs {
    #[cfg(test)]
    pub(crate) fn path(&self) -> &Path {
        &self.0.path
    }
}

impl std::fmt::Debug for PendingRootfs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let candidate = &self.0;
        f.debug_struct("PendingRootfs")
            .field("job_id", &candidate.spool.job_id)
            .field("path", &candidate.path)
            .finish()
    }
}

pub(crate) async fn run(
    service: &AgentService,
    spool_roots: Vec<PathBuf>,
    paths: ActivityPaths,
) -> CleanupSummary {
    let roots = spool_roots
        .into_iter()
        .map(|root| (root, SpoolKind::Spool))
        .chain(
            paths
                .container_root
                .clone()
                .map(|root| (root, SpoolKind::Rootfs)),
        )
        .collect();
    let paths = Arc::new(paths);
    let mut summary = CleanupSummary::default();
    let deadline = Instant::now() + paths.budget;
    if !paths.cgroups_enabled {
        warn!("skipped startup job spool cleanup: cgroups are disabled");
        summary.log();
        return summary;
    }
    let discovery = tokio::task::spawn_blocking(move || discover(roots));
    let candidates = match tokio::time::timeout_at(deadline.into(), discovery).await {
        Ok(Ok((candidates, leftovers))) => {
            summary.pending_rootfs.extend(
                leftovers
                    .into_iter()
                    .map(|candidate| PendingRootfs(candidate, paths.clone())),
            );
            candidates
        }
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
    let owners = service.spool_ownership();
    let mut reported_hidden_jobs = false;
    for batch in ids.chunks(QUERY_BATCH_SIZE) {
        if Instant::now() >= deadline {
            retain_remaining(&candidates, "cleanup time budget exhausted", &mut summary);
            warn!("stopped startup spool cleanup at its time budget; startup will continue");
            break;
        }
        let query = service.reporter.query_spool_jobs(batch.to_vec());
        let response = match tokio::time::timeout_at(deadline.into(), query).await {
            Ok(Ok(response)) => response,
            Ok(Err(error)) => {
                retain_remaining(&candidates, "controller query unavailable", &mut summary);
                warn!(%error, "stopped startup spool queries; startup will continue");
                break;
            }
            Err(_) => {
                retain_remaining(&candidates, "cleanup time budget exhausted", &mut summary);
                warn!("stopped startup spool cleanup at its time budget; startup will continue");
                break;
            }
        };
        let confirmed = controller_confirmed(&response, batch);
        if response.authoritative && !response.unrestricted_visibility && !reported_hidden_jobs {
            let reported: HashSet<_> = response.jobs.iter().map(|job| job.job_id).collect();
            if batch.iter().any(|id| !reported.contains(id)) {
                reported_hidden_jobs = true;
                info!("retaining directories the controller does not show: private job data hides other users' jobs from this node");
            }
        }
        let mut eligible = Vec::new();
        let mut unconfirmed = 0;
        for &job_id in batch {
            let job_candidates = candidates.remove(&job_id).unwrap_or_default();
            if !confirmed.contains(&job_id) {
                for candidate in &job_candidates {
                    debug!(job_id, path = %candidate.path.display(), "retained {}: controller has not confirmed terminality or absence", candidate.spool.kind.label());
                }
                unconfirmed += job_candidates.len();
                continue;
            }
            eligible.extend(job_candidates);
        }
        if unconfirmed > 0 {
            info!(
                count = unconfirmed,
                "retained directories: controller has not confirmed terminality or absence"
            );
            summary.retained += unconfirmed;
        }
        if eligible.is_empty() {
            continue;
        }
        let count = eligible.len();
        let (eligible, inventory) =
            match fresh_inventory(eligible, paths.clone(), deadline, false).await {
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
            let Some(guard) = owners.try_guard(*job_id) else {
                summary.retained += job_candidates.len();
                info!(job_id, "retained directories: local lifecycle is busy");
                continue;
            };
            if let Some(reason) = owners.local_owner(*job_id).await {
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
        let paths = paths.clone();
        // Keep guards in the worker so cancellation cannot release launch exclusion
        // while blocking filesystem operations still run.
        let worker = tokio::task::spawn_blocking(move || {
            let _guards = guards;
            #[cfg(test)]
            if let Some(gate) = &paths.worker_gate {
                gate.0.notify_one();
                gate.1.wait();
            }
            clean_inactive(eligible, &paths, &inventory, deadline)
        });
        // A worker stuck in the kernel keeps its guards; its own deadline checks stop late deletions.
        let Ok(worker) = tokio::time::timeout_at(deadline.into(), worker).await else {
            summary.retained += in_flight;
            retain_remaining(&candidates, "cleanup time budget exhausted", &mut summary);
            warn!("startup spool cleanup worker exceeded its time budget; startup will continue");
            break;
        };
        match worker {
            Ok(batch_summary) => summary.absorb(batch_summary),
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
    filesystem_only: bool,
) -> io::Result<(Vec<Candidate>, Arc<Inventory>)> {
    let worker = tokio::task::spawn_blocking(move || {
        let inventory = if filesystem_only {
            filesystem_inventory(&candidates, &paths, deadline)
        } else {
            activity_inventory(&candidates, &paths, deadline)
        };
        (candidates, inventory)
    });
    let (candidates, inventory) = tokio::time::timeout_at(deadline.into(), worker)
        .await
        .map_err(|_| budget_exhausted())?
        .map_err(io::Error::other)?;
    Ok((candidates, Arc::new(inventory?)))
}

fn retain_remaining(
    candidates: &HashMap<u32, Vec<Candidate>>,
    reason: &str,
    summary: &mut CleanupSummary,
) {
    let count = candidates.values().map(Vec::len).sum::<usize>();
    for candidate in candidates.values().flatten() {
        debug!(job_id = candidate.spool.job_id, path = %candidate.path.display(), reason, "retained {}", candidate.spool.kind.label());
    }
    if count > 0 {
        warn!(count, reason, "retained remaining directories");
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

fn discover(paths: Vec<(PathBuf, SpoolKind)>) -> (Vec<Candidate>, Vec<Candidate>) {
    let mut candidates = Vec::new();
    let mut leftovers = Vec::new();
    let mut roots = HashSet::new();
    for (path, kind) in paths {
        let root = match SpoolRoot::open(path.clone()) {
            Ok(root) => Arc::new(root),
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => {
                warn!(root = %path.display(), %error, "skipped unsafe or unreadable spool root");
                continue;
            }
        };
        let spools = match root.identity() {
            Ok(identity) if !roots.insert((identity, kind)) => continue,
            Ok(_) => root.candidates(kind),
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
            path: root.entry_path(&spool),
            root: root.clone(),
            spool,
        }));
        if kind == SpoolKind::Rootfs {
            leftovers.extend(trash_leftovers(&root));
        }
    }
    (candidates, leftovers)
}

pub(crate) fn resumed_rootfs(paths: Arc<ActivityPaths>) -> Vec<PendingRootfs> {
    let Some(path) = &paths.container_root else {
        return Vec::new();
    };
    let root = match SpoolRoot::open(path.clone()) {
        Ok(root) => root,
        Err(error) => {
            debug!(%error, "container trash is unavailable");
            return Vec::new();
        }
    };
    trash_leftovers(&root)
        .into_iter()
        .map(|candidate| PendingRootfs(candidate, paths.clone()))
        .collect()
}

fn trash_leftovers(root: &SpoolRoot) -> Vec<Candidate> {
    let (trash, spools) = match root.trash_leftovers() {
        Ok(Some(found)) => found,
        Ok(None) => return Vec::new(),
        Err(error) => {
            warn!(root = %root.path.display(), %error, "skipped unsafe or unreadable container trash");
            return Vec::new();
        }
    };
    let trash = Arc::new(trash);
    spools
        .into_iter()
        .map(|spool| Candidate {
            path: trash.entry_path(&spool),
            root: trash.clone(),
            spool,
        })
        .collect()
}

fn clean_inactive(
    candidates: Vec<Candidate>,
    paths: &ActivityPaths,
    inventory: &Inventory,
    deadline: Instant,
) -> CleanupSummary {
    let mut summary = CleanupSummary::default();
    let bound = Bound::until(deadline);
    for candidate in candidates {
        let job_id = candidate.spool.job_id;
        let path = &candidate.path;
        let kind = candidate.spool.kind.label();
        let held = if inventory.protected.contains(&job_id) {
            Ok(true)
        } else {
            match candidate.spool.kind {
                SpoolKind::Spool => {
                    candidate
                        .root
                        .holds_any(&candidate.spool, &inventory.held, &bound)
                }
                // A rootfs is held through its root inode; walking a full image tree is too slow.
                SpoolKind::Rootfs => Ok(candidate
                    .spool
                    .identities()
                    .any(|identity| inventory.held.contains(&identity))),
            }
        };
        let result = match held {
            Ok(true) => {
                info!(job_id, path = %path.display(), "retained {kind}: runtime session, cgroup or process still holds it");
                summary.retained += 1;
                continue;
            }
            Ok(false) if Instant::now() >= deadline => Err(budget_exhausted()),
            Ok(false) if candidate.spool.kind == SpoolKind::Rootfs => {
                // Checked before unmounting, so an unusable trash leaves the rootfs as it was.
                let trash = match candidate.root.trash() {
                    Ok(trash) => Arc::new(trash),
                    Err(error) => {
                        warn!(job_id, path = %path.display(), %error, "kept container rootfs: the trash is unusable");
                        summary.errors += 1;
                        continue;
                    }
                };
                let mountinfo = paths.proc_root.join("self/mountinfo");
                match unmount_rootfs(&candidate, &inventory.held, &mountinfo) {
                    Ok((detached, Some(spool))) => {
                        match move_to_trash(&candidate.root, &spool, trash) {
                            Ok(trashed) => {
                                info!(job_id, path = %path.display(), detached, trash = %trashed.path.display(), "queued orphan container rootfs for background deletion");
                                summary
                                    .pending_rootfs
                                    .push(PendingRootfs(trashed, Arc::new(paths.clone())));
                            }
                            Err(error) => {
                                warn!(job_id, path = %path.display(), detached, %error, "kept container rootfs: could not move it to the trash");
                                match kept_reason(&error) {
                                    Some(_) => summary.retained += 1,
                                    None => summary.errors += 1,
                                }
                            }
                        }
                        continue;
                    }
                    Ok((detached, None)) => {
                        info!(job_id, path = %path.display(), detached, "retained {kind}: a process holds the directory under its mount");
                        summary.retained += 1;
                        continue;
                    }
                    Err(error) => Err(error),
                }
            }
            Ok(false) => candidate.root.delete(&candidate.spool, &bound),
            Err(error) => Err(error),
        };
        match result {
            Ok(()) => {
                summary.deleted += 1;
                info!(job_id, path = %path.display(), "deleted orphan {kind}");
            }
            Err(error) => match kept_reason(&error) {
                Some(reason) => {
                    summary.retained += 1;
                    warn!(job_id, path = %path.display(), "kept {kind}: {reason}");
                }
                None => {
                    summary.errors += 1;
                    warn!(job_id, path = %path.display(), %error, "failed to delete orphan {kind}; will reconsider on next startup");
                }
            },
        }
    }
    summary
}

// Freeing the job's path here, under its lock, keeps a relaunch from reusing the old tree.
fn move_to_trash(
    root: &SpoolRoot,
    spool: &JobSpool,
    trash: Arc<SpoolRoot>,
) -> io::Result<Candidate> {
    let moved = root.move_to(spool, &trash)?;
    if let Err(error) = root.forget_rootfs_owner(spool) {
        warn!(job_id = spool.job_id, %error, "could not remove trashed rootfs ownership record");
    }
    Ok(Candidate {
        path: trash.entry_path(&moved),
        root: trash,
        spool: moved,
    })
}

/// Unmounts a confirmed orphan rootfs and reopens it; `None` when a process holds the uncovered directory.
fn unmount_rootfs(
    candidate: &Candidate,
    held: &HashSet<(u64, u64)>,
    mountinfo: &Path,
) -> io::Result<(usize, Option<JobSpool>)> {
    let unmounted = candidate
        .root
        .unmount_beneath(&candidate.spool, mountinfo)?;
    let spool = candidate.root.reopen(&candidate.spool, &unmounted)?;
    // The directory a mount hid is not among the identities discovered for the entry.
    if spool.identities().any(|id| held.contains(&id)) {
        return Ok((unmounted.count, None));
    }
    Ok((unmounted.count, Some(spool)))
}

/// Deletes the container rootfs trees in the trash after the agent serves; no job lock is needed.
pub(crate) async fn delete_pending_rootfs(pending: Vec<PendingRootfs>, stop: Arc<AtomicBool>) {
    let (mut deleted, mut kept, mut failed) = (0, 0, 0);
    for PendingRootfs(candidate, paths) in pending {
        if stop.load(Ordering::Relaxed) {
            kept += 1;
            continue;
        }
        let path = candidate.path.clone();
        let deadline = Instant::now() + paths.budget;
        let (mut candidates, inventory) = match fresh_inventory(
            vec![candidate],
            paths,
            deadline,
            true,
        )
        .await
        {
            Ok(found) => found,
            Err(error) => {
                kept += 1;
                warn!(path = %path.display(), %error, "kept container rootfs: activity inventory uncertain");
                continue;
            }
        };
        let Some(candidate) = candidates.pop() else {
            continue;
        };
        if inventory.protected.contains(&candidate.spool.job_id)
            || candidate
                .spool
                .identities()
                .any(|identity| inventory.held.contains(&identity))
        {
            kept += 1;
            info!(path = %path.display(), "kept container rootfs: a process or bind still holds the retired tree");
            continue;
        }
        let job_id = candidate.spool.job_id;
        let path = candidate.path.clone();
        info!(job_id, path = %path.display(), "deleting orphan container rootfs");
        let bound = Bound::until_stopped(stop.clone());
        let result =
            tokio::task::spawn_blocking(move || candidate.root.delete(&candidate.spool, &bound))
                .await;
        match result {
            Ok(Ok(())) => {
                deleted += 1;
                info!(job_id, path = %path.display(), "deleted orphan container rootfs");
            }
            Ok(Err(error)) => match kept_reason(&error) {
                Some(reason) => {
                    kept += 1;
                    warn!(job_id, path = %path.display(), "kept container rootfs: {reason}");
                }
                None => {
                    failed += 1;
                    warn!(job_id, path = %path.display(), %error, "failed to delete orphan container rootfs; will reconsider on next startup");
                }
            },
            Err(error) => {
                failed += 1;
                warn!(job_id, %error, "container rootfs deletion task failed");
            }
        }
    }
    if stop.load(Ordering::Relaxed) {
        info!("stopped container rootfs deletion; the next start finishes the trash");
    }
    info!(
        deleted,
        kept, failed, "background container rootfs cleanup finished"
    );
}

struct Inventory {
    protected: HashSet<u32>,
    held: HashSet<(u64, u64)>,
    namespaces: HashSet<PathBuf>,
    unlisted_mounts: HashSet<(u64, u64)>,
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
        unlisted_mounts: HashSet::new(),
    };
    inventory
        .protected
        .extend(populated_jobs(&paths.cgroup_root)?);
    inspect_processes(paths, candidates, deadline, true, false, &mut inventory)?;
    Ok(inventory)
}

pub(crate) fn private_rootfs_domain(
    root: &SpoolRoot,
    spool: &JobSpool,
    proc_root: &Path,
) -> io::Result<bool> {
    if !spool.private_lifetime || !root.private_owner_root()? {
        return Ok(false);
    }
    let uid = nix::unistd::geteuid().as_raw();
    let map = fs::read_to_string(proc_root.join("self/uid_map")).unwrap_or_default();
    let ranges: Vec<_> = map.lines().collect();
    if ranges.len() == 1 {
        let fields: Vec<_> = ranges[0].split_whitespace().collect();
        if fields.len() == 3 && fields[0].parse::<u32>().ok() == Some(uid) && fields[2] == "1" {
            return Ok(true);
        }
    }
    if uid == 0 {
        return Ok(false);
    }
    let status = match fs::read_to_string(proc_root.join("self/status")) {
        Ok(status) => status,
        Err(_) => return Ok(false),
    };
    let capabilities = status
        .lines()
        .find_map(|line| line.strip_prefix("CapEff:"))
        .and_then(|value| u64::from_str_radix(value.trim(), 16).ok());
    Ok(capabilities.is_some_and(|caps| caps & ((1 << 7) | (1 << 19) | (1 << 21)) == 0))
}

#[cfg(test)]
pub(crate) fn rootfs_is_held(
    root: &SpoolRoot,
    spool: &JobSpool,
    proc_root: &Path,
) -> io::Result<bool> {
    let candidate = Candidate {
        path: root.entry_path(spool),
        root: Arc::new(root.try_clone()?),
        spool: spool.clone(),
    };
    let paths = ActivityPaths {
        proc_root: proc_root.to_owned(),
        cgroup_root: PathBuf::new(),
        runtime_root: PathBuf::new(),
        cgroups_enabled: false,
        supervisor_uid: nix::unistd::geteuid().as_raw(),
        budget: STARTUP_CLEANUP_BUDGET,
        container_root: None,
        #[cfg(test)]
        worker_gate: None,
    };
    let inventory = filesystem_inventory(
        std::slice::from_ref(&candidate),
        &paths,
        Instant::now() + paths.budget,
    )?;
    Ok(inventory.protected.contains(&spool.job_id)
        || spool
            .identities()
            .any(|identity| inventory.held.contains(&identity)))
}

fn filesystem_inventory(
    candidates: &[Candidate],
    paths: &ActivityPaths,
    deadline: Instant,
) -> io::Result<Inventory> {
    let mut private_user = !candidates.is_empty();
    for candidate in candidates {
        private_user &= private_rootfs_domain(&candidate.root, &candidate.spool, &paths.proc_root)?;
    }
    let mut inventory = Inventory {
        protected: HashSet::new(),
        held: HashSet::new(),
        namespaces: HashSet::new(),
        unlisted_mounts: HashSet::new(),
    };
    inspect_processes(
        paths,
        candidates,
        deadline,
        false,
        private_user,
        &mut inventory,
    )?;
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
    job_markers: bool,
    private_user: bool,
    inventory: &mut Inventory,
) -> io::Result<()> {
    let own_namespace = mount_namespace(&paths.proc_root.join("self"))?;
    let own_root = TaskRoot::open_path(Path::new("/"))?;
    let own_pid = fs::read_link(paths.proc_root.join("self"))
        .ok()
        .and_then(|target| target.file_name()?.to_str()?.parse::<u32>().ok());
    // Keeping the actual handles alive prevents descriptor-number reuse during the scan.
    let proof_pins = crate::spool_fs::rootfs_ownership_pins();
    let proof_fds: HashSet<_> = proof_pins.iter().map(|pin| pin.as_raw_fd()).collect();
    let mut seen_namespaces = HashSet::new();
    seen_namespaces.extend(own_namespace.clone());
    inspect_namespace_pins(&paths.proc_root.join("self"), inventory, private_user)?;
    let mut devices: HashSet<u64> = candidates
        .iter()
        .flat_map(|candidate| candidate.spool.identities().map(|(device, _)| device))
        .collect();
    let mut rootfs_devices = Vec::new();
    for candidate in candidates {
        let device = candidate.root.device()?;
        devices.insert(device);
        if candidate.spool.kind == SpoolKind::Rootfs {
            rootfs_devices.push((candidate.spool.job_id, device));
        }
    }
    let host = MountTable::read(&paths.proc_root.join("self/mountinfo"))?;
    let mut namespaces = HashMap::<(PathBuf, RootIdentity), MountView>::new();
    let mut complete_namespaces = HashSet::new();
    let mut required_namespaces = HashSet::new();
    for entry in fs::read_dir(&paths.proc_root)? {
        if Instant::now() >= deadline {
            return Err(budget_exhausted());
        }
        let entry = entry?;
        let Some(pid) = entry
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
        if private_user {
            let (real, effective) = process_uids(&process)?;
            let own = nix::unistd::geteuid().as_raw();
            if real != own && effective != own {
                continue;
            }
        }
        let result = (|| {
            let mut found = false;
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
                    let mounts = match (namespace.as_ref(), root.as_ref()) {
                        (Some(namespace), Some(root))
                            if Some(namespace) != own_namespace.as_ref()
                                || root.identity != own_root.identity =>
                        {
                            let view = match namespaces.entry((namespace.clone(), root.identity)) {
                                Entry::Occupied(entry) => &*entry.into_mut(),
                                Entry::Vacant(entry) => {
                                    let table = MountTable::read(&task.join("mountinfo"))?;
                                    inspect_namespace_pins(&task, inventory, private_user)?;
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
                            &view.table
                        }
                        _ => &host,
                    };
                    let holders = HolderFilter {
                        devices: &devices,
                        mounts,
                        job_markers,
                        proof_fds: (own_pid == Some(pid)).then_some(&proof_fds),
                    };
                    inspect_process(
                        &task,
                        paths.supervisor_uid,
                        kernel_thread,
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
    protect_unlisted_mounts(&rootfs_devices, &host, &namespaces, inventory);
    Ok(())
}

fn protect_unlisted_mounts(
    rootfs_devices: &[(u32, u64)],
    host: &MountTable,
    namespaces: &HashMap<(PathBuf, RootIdentity), MountView>,
    inventory: &mut Inventory,
) {
    if rootfs_devices.is_empty() || inventory.unlisted_mounts.is_empty() {
        return;
    }
    let listed: HashSet<_> = host
        .mounts
        .iter()
        .chain(namespaces.values().flat_map(|view| &view.table.mounts))
        .map(|mount| mount.id)
        .collect();
    let devices: HashSet<_> = inventory
        .unlisted_mounts
        .iter()
        .filter(|(mount, _)| !listed.contains(mount))
        .map(|(_, device)| *device)
        .collect();
    // A detached mount can hide an exported descendant on the filesystem deletion modifies.
    inventory.protected.extend(
        rootfs_devices
            .iter()
            .filter(|(_, device)| devices.contains(device))
            .map(|(job_id, _)| *job_id),
    );
}

// An exported subtree can stay mounted without any process holding a path or inode in it.
fn protect_bound_candidates(
    candidates: &[Candidate],
    host: &MountTable,
    namespaces: &HashMap<(PathBuf, RootIdentity), MountView>,
    protected: &mut HashSet<u32>,
) {
    for candidate in candidates {
        // The parent identifies the underlying filesystem even when the rootfs itself is mounted.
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

fn inspect_namespace_pins(
    process: &Path,
    inventory: &mut Inventory,
    private_user: bool,
) -> io::Result<()> {
    let table = match fs::read_to_string(process.join("mountinfo")) {
        Ok(table) => table,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    for line in table.lines() {
        let Some((left, right)) = line.split_once(" - ") else {
            continue;
        };
        if right.split_whitespace().next() != Some("nsfs") {
            continue;
        }
        let fields: Vec<_> = left.split_whitespace().collect();
        let id = fields
            .first()
            .and_then(|field| field.parse::<u64>().ok())
            .ok_or_else(|| io::Error::other("invalid namespace mount id"))?;
        let point = fields
            .get(4)
            .ok_or_else(|| io::Error::other("invalid namespace mount point"))?;
        let point = point
            .replace("\\040", " ")
            .replace("\\011", "\t")
            .replace("\\012", "\n")
            .replace("\\134", "\\");
        let point = Path::new(&point)
            .strip_prefix("/")
            .map_err(|_| io::Error::other("relative namespace mount point"))?;
        let file = match fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(process.join("root").join(point))
        {
            Ok(file) => file,
            Err(error) if private_user && error.kind() == io::ErrorKind::PermissionDenied => {
                continue
            }
            Err(error) => return Err(error),
        };
        let info = fs::read_to_string(format!("/proc/self/fdinfo/{}", file.as_raw_fd()))?;
        let opened_id = info
            .lines()
            .find_map(|line| line.strip_prefix("mnt_id:"))
            .and_then(|id| id.trim().parse::<u64>().ok());
        if opened_id != Some(id) {
            return Err(io::Error::other(
                "namespace mount changed during inspection",
            ));
        }
        // NS_GET_NSTYPE distinguishes mount namespaces from ordinary network namespace pins.
        let kind = unsafe { libc::ioctl(file.as_raw_fd(), 0xb703) };
        if kind < 0 {
            return Err(io::Error::last_os_error());
        }
        if kind == libc::CLONE_NEWNS {
            inventory
                .namespaces
                .insert(PathBuf::from(format!("mnt:[{}]", file.metadata()?.ino())));
        }
    }
    Ok(())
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
    mounts: &'a MountTable,
    job_markers: bool,
    proof_fds: Option<&'a HashSet<i32>>,
}

/// A mount namespace's mounts: which files are on network or FUSE mounts (never stat-ed), and binds.
struct MountTable {
    mounts: Vec<Mount>,
}

impl MountTable {
    fn read(path: &Path) -> io::Result<Self> {
        Ok(Self {
            mounts: read_mounts(path)?,
        })
    }

    fn containing(&self, path: &Path) -> Option<&Mount> {
        self.mounts
            .iter()
            .filter(|mount| path.starts_with(&mount.point))
            .max_by_key(|mount| mount.point.as_os_str().len())
    }

    fn contains_mount(&self, id: u64) -> bool {
        self.mounts.iter().any(|mount| mount.id == id)
    }

    /// The filesystem holding `path` and the path within that filesystem.
    fn locate(&self, path: &Path) -> Option<(String, PathBuf)> {
        let mount = self.containing(path)?;
        let rest = path.strip_prefix(&mount.point).ok()?;
        Some((mount.device.clone(), mount.root.join(rest)))
    }
}

fn mount_namespace(process: &Path) -> io::Result<Option<PathBuf>> {
    match fs::read_link(process.join("ns/mnt")) {
        Ok(namespace) => Ok(Some(namespace)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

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
    candidates: &[Candidate],
    holders: &HolderFilter,
    inventory: &mut Inventory,
) -> io::Result<()> {
    let cmdline = if holders.job_markers {
        fs::read(path.join("cmdline"))?
    } else {
        Vec::new()
    };
    let comm = if holders.job_markers {
        fs::read(path.join("comm"))?
    } else {
        Vec::new()
    };
    let args: Vec<_> = cmdline
        .split(|b| *b == 0)
        .filter(|s| !s.is_empty())
        .collect();
    if holders.job_markers && is_supervisor(path, supervisor_uid, &comm, &args)? {
        let Some(id) = crate::stepd::job_id_from_argv(&args) else {
            return Err(io::Error::other("unidentified live supervisor"));
        };
        inventory.protected.insert(id);
    }
    // Kernel threads have no userspace environment; newer kernels return ESRCH for it.
    let environment = if kernel_thread || !holders.job_markers {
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
            Err(error)
                if error.kind() == io::ErrorKind::NotFound
                    && (kernel_thread || (holders.job_markers && args.is_empty())) => {}
            Err(error) => return Err(error),
        }
    }
    for fd in fs::read_dir(path.join("fd"))? {
        let fd = fd?;
        // This pass's private proof handles are not workload ownership.
        if fd
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<i32>().ok())
            .is_some_and(|number| holders.proof_fds.is_some_and(|fds| fds.contains(&number)))
        {
            continue;
        }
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
    // The pin ties path, mount and cached identity to the same object during FD replacement.
    let mount = crate::spool_fs::mount_id(&file)?;
    let identity = cached_inode_identity(&file);
    match identity {
        Ok(identity) if holders.devices.contains(&identity.0) => {
            inventory.held.insert(identity);
            if !holders.mounts.contains_mount(mount) {
                inventory.unlisted_mounts.insert((mount, identity.0));
            }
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
        let table_path = directory.path().join("mountinfo");
        let mount = crate::spool_fs::mount_id(&File::open(&sentinel).unwrap()).unwrap();
        fs::write(
            &table_path,
            format!("{} 0 0:50 / / rw - fuse.fixture none rw\n", mount + 1),
        )
        .unwrap();
        let table = MountTable::read(&table_path).unwrap();
        let devices = HashSet::from([identity.0]);
        let holders = HolderFilter {
            devices: &devices,
            mounts: &table,
            job_markers: false,
            proof_fds: None,
        };
        let mut inventory = Inventory {
            protected: HashSet::new(),
            held: HashSet::new(),
            namespaces: HashSet::new(),
            unlisted_mounts: HashSet::new(),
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
        let table = MountTable { mounts: Vec::new() };
        let holders = HolderFilter {
            devices: &devices,
            mounts: &table,
            job_markers: false,
            proof_fds: None,
        };
        let mut inventory = Inventory {
            protected: HashSet::new(),
            held: HashSet::new(),
            namespaces: HashSet::new(),
            unlisted_mounts: HashSet::new(),
        };
        protect_holder(&path, &[], &holders, &mut inventory).unwrap();
        assert_eq!(inventory.namespaces, HashSet::from([expected]));
    }

    #[tokio::test]
    #[ignore = "requires unshare with user and mount namespaces"]
    async fn orphan_rootfs_mounts_are_unmounted_before_deletion_and_kept_if_one_stays() {
        const CHILD: &str = "SPUR_ROOTFS_MOUNT_TEST_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let (_, module) = module_path!().split_once("::").unwrap();
            let name = format!(
                "{module}::orphan_rootfs_mounts_are_unmounted_before_deletion_and_kept_if_one_stays"
            );
            let output = std::process::Command::new("unshare")
                .args([
                    "--user",
                    "--map-root-user",
                    "--mount",
                    "--propagation",
                    "private",
                ])
                .arg(std::env::current_exe().unwrap())
                .args(["--exact", &name, "--ignored", "--test-threads=1"])
                .env(CHILD, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout).contains("running 1 test"),
                "{output:?}"
            );
            return;
        }
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().unwrap();
        let containers = directory.path().join("containers");
        let empty_proc = directory.path().join("proc");
        for path in [&containers, &empty_proc] {
            fs::create_dir(path).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let paths = ActivityPaths {
            proc_root: "/proc".into(),
            cgroup_root: PathBuf::new(),
            runtime_root: PathBuf::new(),
            cgroups_enabled: true,
            supervisor_uid: nix::unistd::geteuid().as_raw(),
            budget: STARTUP_CLEANUP_BUDGET,
            container_root: Some(containers.clone()),
            worker_gate: None,
        };
        // Mount teardown needs the kernel table, but unrelated host namespace pins are not fixtures.
        let inventory = Inventory {
            protected: HashSet::new(),
            held: HashSet::new(),
            namespaces: HashSet::new(),
            unlisted_mounts: HashSet::new(),
        };
        let mut layers = Vec::new();
        for name in ["job_1", "job_2"] {
            let base = containers.join(name);
            for layer in ["lower", "upper", "merged"] {
                fs::create_dir_all(base.join(layer)).unwrap();
                nix::mount::mount(
                    Some("tmpfs"),
                    &base.join(layer),
                    Some("tmpfs"),
                    nix::mount::MsFlags::empty(),
                    None::<&str>,
                )
                .unwrap();
                fs::write(base.join(layer).join("data"), layer).unwrap();
            }
            crate::rootfs_owner::record(
                &fs::File::open(&containers).unwrap(),
                std::ffi::OsStr::new(name),
                crate::rootfs_owner::Kind::Automatic,
                &fs::metadata(&base).unwrap(),
            )
            .unwrap();
            layers.push(base);
        }
        let mounted_base = containers.join("job_3");
        fs::create_dir_all(mounted_base.join("underneath")).unwrap();
        crate::rootfs_owner::record(
            &fs::File::open(&containers).unwrap(),
            std::ffi::OsStr::new("job_3"),
            crate::rootfs_owner::Kind::Automatic,
            &fs::metadata(&mounted_base).unwrap(),
        )
        .unwrap();
        nix::mount::mount(
            Some("tmpfs"),
            &mounted_base,
            Some("tmpfs"),
            nix::mount::MsFlags::empty(),
            None::<&str>,
        )
        .unwrap();
        fs::write(mounted_base.join("on-the-mount"), "layer").unwrap();
        let _busy = fs::File::open(layers[1].join("upper/data")).unwrap();
        let (candidates, leftovers) = discover(vec![(containers, SpoolKind::Rootfs)]);
        assert!(leftovers.is_empty());
        let mut summary = clean_inactive(
            candidates,
            &paths,
            &inventory,
            Instant::now() + STARTUP_CLEANUP_BUDGET,
        );
        assert_eq!(summary.pending_rootfs.len(), 2, "{summary:?}");
        assert_eq!(summary.retained, 1);
        let mounts = fs::read_to_string("/proc/self/mountinfo").unwrap();
        assert!(!mounts.contains(layers[0].to_str().unwrap()));
        assert!(mounts.contains(layers[1].join("upper").to_str().unwrap()));
        let retired: Vec<_> = summary
            .pending_rootfs
            .iter()
            .map(|entry| entry.path().to_owned())
            .collect();
        for pending in &mut summary.pending_rootfs {
            pending.1 = Arc::new(ActivityPaths {
                proc_root: empty_proc.clone(),
                ..paths.clone()
            });
        }
        delete_pending_rootfs(summary.pending_rootfs, Arc::new(AtomicBool::new(false))).await;
        assert!(retired.iter().all(|path| !path.exists()));
        assert!(!layers[0].exists());
        assert!(
            !mounted_base.exists(),
            "a base that was itself a mount point is removed too"
        );
        assert!(layers[1].join("upper/data").is_file());
    }
}
