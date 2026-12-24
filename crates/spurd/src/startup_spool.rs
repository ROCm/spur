// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use crate::agent_server::AgentService;
use crate::spool_fs::{
    budget_exhausted, directory_names, kept_reason, open_child, open_directory,
    unescape_mount_path, Bound, JobSpool, SpoolKind, SpoolRoot,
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
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};

const QUERY_BATCH_SIZE: usize = 128;
const QUERY_RETRY_INITIAL: Duration = Duration::from_millis(if cfg!(test) { 10 } else { 500 });
const QUERY_RETRY_MAX: Duration = Duration::from_secs(5);
// Startup waits this long at most for a leader; the agent is registered but not yet serving.
const QUERY_RETRY_WINDOW: Duration = Duration::from_millis(if cfg!(test) { 100 } else { 20_000 });
pub(crate) const STARTUP_CLEANUP_BUDGET: Duration = Duration::from_secs(60);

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
pub(crate) struct PendingRootfs(Candidate);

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
    let mut summary = CleanupSummary::default();
    let deadline = Instant::now() + paths.budget;
    if !paths.cgroups_enabled {
        warn!("skipped startup job spool cleanup: cgroups are disabled");
        summary.log();
        return summary;
    }
    if !cgroup_v2(&paths.cgroup_root) {
        info!("skipped startup job spool cleanup: cgroup v2 is unavailable");
        summary.log();
        return summary;
    }
    let discovery = tokio::task::spawn_blocking(move || discover(roots, deadline));
    let candidates = match tokio::time::timeout_at(deadline.into(), discovery).await {
        Ok(Ok((candidates, leftovers))) => {
            summary
                .pending_rootfs
                .extend(leftovers.into_iter().map(PendingRootfs));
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
        // An older controller drops the request flag; no later batch can be authoritative either.
        if !response.authoritative {
            retain_remaining(
                &candidates,
                "controller is too old to confirm job state",
                &mut summary,
            );
            warn!("stopped startup spool queries: the controller does not support authoritative job queries");
            break;
        }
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
        let worker_paths = paths.clone();
        // Keep guards in the worker so cancellation cannot release launch exclusion
        // while blocking filesystem operations still run.
        let worker = tokio::task::spawn_blocking(move || {
            let _guards = guards;
            #[cfg(test)]
            if let Some(gate) = &worker_paths.worker_gate {
                gate.0.notify_one();
                gate.1.wait();
            }
            clean_inactive(eligible, &worker_paths, &inventory, deadline)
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
    let give_up = deadline.min(Instant::now() + QUERY_RETRY_WINDOW);
    loop {
        let query = service.reporter.query_spool_jobs(batch.to_vec());
        match tokio::time::timeout_at(deadline.into(), query).await {
            Ok(Ok(response)) => return Some(response),
            Ok(Err(error))
                if crate::reporter::spool_query_retryable(&error)
                    && Instant::now() + backoff < give_up =>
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

fn discover(
    paths: Vec<(PathBuf, SpoolKind)>,
    deadline: Instant,
) -> (Vec<Candidate>, Vec<Candidate>) {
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
        let spools = match spools.map(|spools| automatic_only(&root, kind, spools, deadline)) {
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

fn automatic_only(
    root: &SpoolRoot,
    kind: SpoolKind,
    spools: Vec<JobSpool>,
    deadline: Instant,
) -> Vec<JobSpool> {
    if kind != SpoolKind::Rootfs {
        return spools;
    }
    // Past the deadline the agent may be serving, and a relaunch could be recording the same name.
    let prune = if Instant::now() < deadline {
        root.prune_automatic_markers()
    } else {
        Ok(0)
    };
    match prune {
        Ok(0) => {}
        Ok(pruned) => {
            debug!(root = %root.path.display(), pruned, "removed markers of vanished container rootfs")
        }
        Err(error) => {
            warn!(root = %root.path.display(), %error, "could not prune automatic rootfs markers")
        }
    }
    spools
        .into_iter()
        .filter(|spool| match root.is_automatic_rootfs(spool) {
            Ok(true) => true,
            Ok(false) => {
                info!(path = %root.entry_path(spool).display(), "retained container rootfs: no spur:automatic record");
                false
            }
            Err(error) => {
                warn!(path = %root.entry_path(spool).display(), %error, "retained container rootfs: its spur:automatic record is unreadable");
                false
            }
        })
        .collect()
}

/// Everything waiting in the container trash, for background deletion.
pub(crate) fn trash_contents(container_root: &Path) -> Vec<PendingRootfs> {
    let root = match SpoolRoot::open(container_root.to_owned()) {
        Ok(root) => root,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Vec::new(),
        Err(error) => {
            warn!(root = %container_root.display(), %error, "skipped unsafe or unreadable container root");
            return Vec::new();
        }
    };
    trash_leftovers(&root)
        .into_iter()
        .map(PendingRootfs)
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
                trash_rootfs(&candidate, paths, &inventory.held, &mut summary);
                continue;
            }
            Ok(false) => candidate.root.delete(&candidate.spool, &bound),
            Err(error) => Err(error),
        };
        match result {
            Ok(()) => {
                summary.deleted += 1;
                info!(job_id, path = %path.display(), "deleted orphan {kind}");
            }
            Err(error) => record_failure(&candidate, &error, &mut summary),
        }
    }
    summary
}

fn record_failure(candidate: &Candidate, error: &io::Error, summary: &mut CleanupSummary) {
    let (job_id, path) = (candidate.spool.job_id, &candidate.path);
    let kind = candidate.spool.kind.label();
    match kept_reason(error) {
        Some(reason) => {
            summary.retained += 1;
            warn!(job_id, path = %path.display(), "kept {kind}: {reason}");
        }
        None => {
            summary.errors += 1;
            warn!(job_id, path = %path.display(), %error, "failed to delete orphan {kind}; will reconsider on next startup");
        }
    }
}

/// Unmounts an idle orphan rootfs and moves it to the trash for background deletion.
fn trash_rootfs(
    candidate: &Candidate,
    paths: &ActivityPaths,
    held: &HashSet<(u64, u64)>,
    summary: &mut CleanupSummary,
) {
    let (job_id, path) = (candidate.spool.job_id, &candidate.path);
    // Checked before unmounting, so an unusable trash leaves the rootfs as it was.
    let trash = match candidate.root.trash() {
        Ok(trash) => Arc::new(trash),
        Err(error) => {
            warn!(job_id, path = %path.display(), %error, "kept container rootfs: the trash is unusable");
            summary.errors += 1;
            return;
        }
    };
    let mountinfo = paths.proc_root.join("self/mountinfo");
    let (detached, spool) = match unmount_rootfs(candidate, held, &mountinfo) {
        Ok(unmounted) => unmounted,
        Err(error) => return record_failure(candidate, &error, summary),
    };
    let Some(spool) = spool else {
        info!(job_id, path = %path.display(), detached, "retained container rootfs: a process holds the directory under its mount");
        summary.retained += 1;
        return;
    };
    match move_to_trash(&candidate.root, &spool, trash) {
        Ok(trashed) => {
            crate::container::unmark_automatic(&candidate.root.path, candidate.spool.name());
            info!(job_id, path = %path.display(), detached, trash = %trashed.path.display(), "queued orphan container rootfs for background deletion");
            summary.pending_rootfs.push(PendingRootfs(trashed));
        }
        Err(error) => {
            warn!(job_id, path = %path.display(), detached, %error, "kept container rootfs: could not move it to the trash");
            match kept_reason(&error) {
                Some(_) => summary.retained += 1,
                None => summary.errors += 1,
            }
        }
    }
}

// Freeing the job's path here, under its lock, keeps a relaunch from reusing the old tree.
fn move_to_trash(
    root: &SpoolRoot,
    spool: &JobSpool,
    trash: Arc<SpoolRoot>,
) -> io::Result<Candidate> {
    let spool = root.move_to(spool, &trash)?;
    Ok(Candidate {
        path: trash.entry_path(&spool),
        root: trash,
        spool,
    })
}

/// Unmounts a confirmed orphan rootfs and reopens it; `None` when a process holds a directory a layer hid.
fn unmount_rootfs(
    candidate: &Candidate,
    held: &HashSet<(u64, u64)>,
    mountinfo: &Path,
) -> io::Result<(usize, Option<JobSpool>)> {
    let detached = candidate
        .root
        .unmount_beneath(&candidate.spool, mountinfo)?;
    let spool = candidate.root.reopen(&candidate.spool)?;
    // A directory a layer hid is not among the identities discovered for the entry.
    if spool.identities().any(|id| held.contains(&id)) {
        return Ok((detached, None));
    }
    Ok((detached, Some(spool)))
}

/// Deletes the container rootfs trees in the trash after the agent serves; no job lock is needed.
pub(crate) async fn delete_pending_rootfs(pending: Vec<PendingRootfs>, stop: Arc<AtomicBool>) {
    let (mut deleted, mut kept, mut failed) = (0, 0, 0);
    for PendingRootfs(candidate) in pending {
        if stop.load(Ordering::Relaxed) {
            kept += 1;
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
}

fn activity_inventory(
    candidates: &[Candidate],
    paths: &ActivityPaths,
    deadline: Instant,
) -> io::Result<Inventory> {
    let mut inventory = Inventory {
        protected: retained_sessions(&paths.runtime_root)?,
        held: HashSet::new(),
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
            return Err(io::Error::other(format!(
                "unidentified retained runtime session {name:?}"
            )));
        };
        protected.insert(id);
    }
    Ok(protected)
}

// Population is read from cgroup v2 `cgroup.events`; without v2 nothing proves a job idle.
fn cgroup_v2(root: &Path) -> bool {
    root.parent()
        .is_some_and(|parent| parent.join("cgroup.controllers").is_file())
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
            return Err(io::Error::other(format!("unidentified cgroup {name:?}")));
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
    let devices: HashSet<u64> = candidates
        .iter()
        .flat_map(|candidate| candidate.spool.identities().map(|(device, _)| device))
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
                                    // A chroot in our own namespace lists no mounts; the host table covers it.
                                    if table.mounts.is_empty()
                                        && Some(namespace) != own_namespace.as_ref()
                                    {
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
    // A namespace no process lives in holds nothing in use; only those of live tasks must be complete.
    if required_namespaces.iter().any(|namespace| {
        Some(namespace) != own_namespace.as_ref() && !complete_namespaces.contains(namespace)
    }) {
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

impl Mount {
    fn parse(line: &str) -> Option<Self> {
        let (left, _) = line.split_once(" - ")?;
        let fields: Vec<_> = left.split(' ').collect();
        Some(Self {
            id: fields.first()?.parse().ok()?,
            device: (*fields.get(2)?).to_owned(),
            root: PathBuf::from(unescape_mount_path(fields.get(3)?)),
            point: PathBuf::from(unescape_mount_path(fields.get(4)?)),
        })
    }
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
        // A skipped line could hide a bind of a candidate, so one bad line fails the read.
        let mounts = info
            .lines()
            .map(|line| {
                Mount::parse(line).ok_or_else(|| {
                    io::Error::other(format!("unparsable mountinfo line in {}", path.display()))
                })
            })
            .collect::<io::Result<_>>()?;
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
    // mmap-only holders are not scanned: unlinking a mapped file leaves the mapping intact.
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
        };
        protect_holder(&sentinel, &[], &holders, &mut inventory).unwrap();
        assert!(inventory.held.contains(&identity));
        let missing = directory.path().join("missing");
        protect_holder(&missing, &[], &holders, &mut inventory).unwrap();
    }

    #[test]
    fn an_unparsable_mountinfo_line_fails_the_table() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("mountinfo");
        let good = "22 1 0:21 / /proc rw,nosuid - proc proc rw";
        fs::write(&path, format!("{good}\n")).unwrap();
        assert_eq!(MountTable::read(&path).unwrap().mounts.len(), 1);
        fs::write(&path, format!("{good}\n36 35 98:0 /mnt1\n")).unwrap();
        assert!(MountTable::read(&path).is_err());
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
        fs::create_dir(&containers).unwrap();
        fs::set_permissions(&containers, fs::Permissions::from_mode(0o755)).unwrap();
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
            crate::spool_fs::mark_automatic_rootfs(&containers, std::ffi::OsStr::new(name))
                .unwrap();
            layers.push(base);
        }
        let mounted_base = containers.join("job_3");
        fs::create_dir_all(mounted_base.join("underneath")).unwrap();
        crate::spool_fs::mark_automatic_rootfs(&containers, std::ffi::OsStr::new("job_3")).unwrap();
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
        let (candidates, leftovers) = discover(
            vec![(containers.clone(), SpoolKind::Rootfs)],
            Instant::now() + STARTUP_CLEANUP_BUDGET,
        );
        // A mount on the base itself is not a layout Spur makes, so that entry is never a candidate.
        assert_eq!((candidates.len(), leftovers.len()), (2, 0));
        // Mount teardown needs the kernel table; unrelated host processes are not fixtures.
        let inventory = Inventory {
            protected: HashSet::new(),
            held: HashSet::new(),
        };
        let deadline = Instant::now() + STARTUP_CLEANUP_BUDGET;
        let summary = clean_inactive(candidates, &paths, &inventory, deadline);
        assert_eq!(summary.pending_rootfs.len(), 1);
        assert_eq!(summary.retained, 1);
        let mounts = fs::read_to_string("/proc/self/mountinfo").unwrap();
        assert!(!mounts.contains(layers[0].to_str().unwrap()));
        assert!(mounts.contains(layers[1].join("upper").to_str().unwrap()));
        delete_pending_rootfs(summary.pending_rootfs, Arc::new(AtomicBool::new(false))).await;
        assert!(!layers[0].exists());
        assert!(mounted_base.join("on-the-mount").is_file());
        assert!(layers[1].join("upper/data").is_file());
    }
}
