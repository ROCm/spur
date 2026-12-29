# AGENTS.md -- spurd (Spur Node Agent Daemon)

Job execution, stepd supervision, containers, and k0s are described cross-crate in
`docs/knowledge/execution/job-execution.md` and `docs/knowledge/execution/containers-k0s.md`;
agent auth in `docs/knowledge/security/auth-model.md`. Kind-dependent decisions follow the
launch-kind rule in `docs/knowledge/execution/job-execution.md` ("Launch kind"). This file covers
spurd-local constraints.

## Coupling

- The `[lib]` target is linked by `spur-stepd`, so changing a public interface in any
  `lib.rs` module affects both binaries.
- Production launches always go through `spurstepd`. Direct `executor::launch_job` from
  `AgentService` is a test-only path (`force_legacy_launch`). In production a supervised job
  is tracked as `RunningJob::AllocationOnly` (its `try_wait` is always `None`), so the monitor
  loop's `try_wait`/epilog branch only runs in tests; completions arrive as `StepdCompleted`
  on `agent.sock`, and the monitor's real job is `reconcile_orphaned_allocations`.
- Time limits are enforced by the controller (`enforce_time_limits` in spurctld sends
  `CancelJob`), not by the agent's monitor loop.
- Control messages (signal, query, shutdown) use the per-session `runtime.sock`; completion
  notifications use the separate `agent.sock`. Both are line-delimited JSON, not protobuf.
- A restarted supervisor answers `Hello` with a new instance ID; the agent must re-validate it.
- Typed-step refusal uses the `spur-launch-refusal: step-share-busy` trailer
  (`spur_proto::REFUSAL_STEP_SHARE_BUSY`); `spur-cli`'s srun retries on it (`BusyStepWait`).

## Invariants

- `LaunchJob` validates the whole request before recording the credential or fencing anything;
  see `docs/knowledge/execution/job-execution.md` ("Dispatch and admission").
- `launch_job` decides whether a launch only holds its node for an interactive session (the
  `STEP_EXTERN` placeholder, pty I/O, no task hooks) once, in `launch_holds_for_session`, from
  `LaunchFlags::holds_for_interactive_session()` and never from the launch kind: the spec an
  agent is dispatched can classify differently from the stored one
  ([spur-core](../spur-core/AGENTS.md#launch-kind)).
- `JobLifecycle` serializes setup/teardown per job ID. Without it a re-dispatch races the
  previous run's cgroup/spool cleanup, since those paths are reused.
- Cancel teardown and its controller report run together in a detached task, so
  dropping the CancelJob RPC cannot interrupt cleanup or lose the report.
- Signal routing. The tracked process is sometimes a *launcher*, not the workload:
  `unshare` (rootful batch script, standalone `srun`), `nsenter` (a step joining its
  job), or a container's waiting parent (any agent); `TrackedProcess::of_launch`
  derives it from the launch config. A launcher dies on a signal it has no handler
  for and the supervisor would report the step finished while the workload runs, so
  `executor::deliver_signal` / `RunningJob::signal_workload` never signal the group
  of a launcher-tracked step.
  - Every signal except KILL/STOP/CONT (`task_target::routes_to_task`) goes to the
    step's task alone: the tracked process, or the launcher's single child
    (`workload_target` / `resolve_launcher_child`, run by `Stepd::resolve_into` and held as
    `TaskTarget`: a pidfd, or a
    start-time-checked `kill` where pidfds are unavailable). The task is the user's
    program or a generated wrapper that forwards to its ranks
    (`crates/spur-core/AGENTS.md`, Task wrappers). A task not found within
    `TASK_RESOLVE_BUDGET` (2 s from the supervisor's launch) sends the signal down
    the whole-workload path and is looked for again by the next one; a task whose process
    is already reaped makes it a no-op.
  - `Stepd::signal` (`StepdRequest::SignalAllocation`) on a lifetime owner
    (`owns_job_lifetime`: the batch and extern steps) takes the whole-workload path whatever
    the signal: on a root agent the batch script is PID 1 and drops a TERM it does not
    trap, but its children still get a whole-workload one (a task-only TERM reaches nothing).
    Task-only delivery applies to numbered steps for every routed signal, and to the batch
    step's stop SIGTERM (`begin_teardown`).
    Senders of `SignalAllocation` today: the SIGKILL timers (`sigkill_stepd_after`), the
    agent's `CancelJob` with a signal above 0 (`send_explicit_signal`; spurctld sends only
    SIGKILL this way), suspend/resume (STOP/CONT), `SignalJob` (`deliver_signal`; spurctld
    sends `SignalTarget::Steps`, the preemption warning, which skips the batch supervisor,
    and no spurctld code sends `Full`), and a numbered step's cancel
    (`signal_step_through_supervisor`). `scancel -s` is not one: `spurctld`'s `cancel_job`
    cancels gracefully whatever the signal (`send_cancel_to_nodes(..., 0)`).
  - KILL/STOP/CONT, the fallback path, and callers without a supervisor (the agent's
    direct fallbacks, test-only legacy launch, which pass no task) reach the cgroup's
    members per pid minus the launcher. Without a cgroup: a launcher's descendants
    (children of every thread) plus its process group if it leads one (a container's
    waiting parent does not); a workload-tracked step gets the negative PID
    (`kill_signal`).
  - Per signal, the launcher itself (`TrackedProcess::spares_launcher`): SIGKILL
    reaches it first, so it cannot relay the workload's death as its own exit;
    SIGCONT reaches it after the workload, because an `nsenter` that mirrored its
    child's stop stays stopped until continued; SIGSTOP skips it (`nsenter` mirrors
    the stop, and a second one can leave it stopped for good) except while nothing is
    behind it yet; every other signal skips it.
  - SIGSTOP on the launcher tree runs `stop_to_fixpoint`: a per-pid stop only queues
    and a process inside `fork()` publishes its child after any scan, so it waits
    (`STOP_SETTLE_BUDGET`, 1 s, then warns) until everything stopped is in `T`/`t`,
    a zombie or gone, rescanning until nothing new turns up. The cgroup path delivers
    per pid without this wait.
  - PID 1: on a rootful node the batch shell is PID 1 of its namespace and reacts only
    to a signal it traps. The first process of a freshly created container (a job's, or
    an `srun` step's `StepContainerPlan::Fresh`; any agent) is PID 1 too: the command,
    or the generated wrapper of a multi-task, labelled or `--mpi` step, which forwards
    to its ranks. An unhandled SIGTERM leaves a command running until the SIGKILL
    (signal 9, not 15). A plain single-task step (no label, no `--mpi`) is not
    wrapped, so on a rootful node outside the job's namespace its program is PID 1
    likewise.
  - A step joins its job's container (`StepContainerPlan::JoinParent`) wherever the
    job runs a process in it (`JobEntry::is_enterable`): every node of a batch job
    with an image, since each runs the script (`all-nodes`) or the `allocation_holder`
    script (`batch_companion_hold_script`, `batch-host`) there; a step naming another
    image is refused. It enters through `nsenter` and is not PID 1. The namespace
    belongs to the job's first process there, so those steps end when it exits: on a
    `batch-host` job's other nodes the holder exits on its first TERM, whatever the
    kill wait. A step gets `Fresh` only where the job has no container process:
    `AllocationOnly` nodes of a standalone `srun` or `salloc`, or a job without an image.
- The agent signals processes itself in two places and applies the same rule
  there. `CancelStep`, and the replay of a cancel that arrived while the step
  was launching, run as one detached task (`run_step_cancel`), so the
  controller dropping the RPC cancels none of it. The step's own process gets a
  SIGKILL after `STEP_CANCEL_ESCALATION` (`MIN_KILL_WAIT`, 5 s) whatever its
  supervisor does: the command of a freshly created container is PID 1 and
  ignores unhandled signals, and a step cancel keeps the allocation, so nothing
  else reclaims it.
  The signal itself goes through the supervisor (`SignalAllocation`), which is
  also asked for a delayed SIGKILL, and directly with `signal_step_tree` and the
  `TrackedProcess` recorded on the `ActiveStep` (a supervised step's tracked pid
  is the supervisor's workload pid, so it can be a launcher) if the supervisor
  is unreachable, has not answered within `StepCancelTimings::supervisor_wait`
  (shorter than the escalation, so the step still gets its SIGTERM before the
  SIGKILL), or the step has none. Every direct signal first re-checks, under the
  `active_steps` lock, that the step still has the same epoch, pid and process
  start time (`StepTarget::is_current`): the entry outlives its process, so a
  pid the kernel has reused must not be hit. For a supervised step the start
  time is the one the supervisor published for the workload it forked; for a
  step spurd launches as its own child, spurd reads it from `/proc` itself
  (`record_step_pid`). A step without one has no direct signal and no direct
  SIGKILL.
  Unsupervised jobs (test-only legacy launch) use `RunningJob::signal_workload`
  with `TrackedJob::tracked_process`, which reads `has_pid_namespace`.
- `StepdRequest::Shutdown { kill_wait_secs }` carries the agent's kill wait (`graceful_cancel`
  sends it, other senders omit it; optional on the wire, an older supervisor ignores it). Before
  Start it cancels; after Start it triggers `begin_teardown`, which sends SIGTERM to the step's
  task, falling back to the whole workload only while the task is not found. A lifetime owner
  holds for sibling steps before cleanup, and the agent's settle rule is
  `StepdStore::is_tearing_down` (`hold_for_siblings`;
  `docs/knowledge/execution/job-execution.md`, "Completion and teardown"). A step with no
  cgroup SIGKILLs its workload's leftover process group members at teardown, each through its
  pin and never by group number (same page).
- `AllocationOnly` (a companion node's slice with no user code) must NOT be PID-namespaced:
  as PID 1 its unhandled signals are dropped by the kernel.
- `heartbeat_loop` is spawned before stepd completion replay so a slow replay never looks like
  a dead node.
- spurd listens for SIGTERM from before `reporter.register()` but acts on it only after startup
  has adopted its stepds (`adopt_stepds`), so a SIGTERM during startup still deregisters, once
  startup finishes. With held stepds it does not deregister, so the controller does not fence
  running jobs.
- `RLIMIT_MEMLOCK` is raised at startup (BPF on kernels < 5.11) before anything inherits it.
- A missing config at the default path is fine; a missing explicit `--config` is an error.
- `LaunchError::NodeFault` (I/O failure in spurd's own spool tree) self-drains the node.
  A prolog failure also drains, but the controller drives that.
- `is_suspect_gpu_dropout` refuses to converge an inventory refresh that goes from >0 GPUs
  to 0 (likely a KFD/CDI loader error, not hardware loss).
- seccomp (`SPUR_SECCOMP=1`) and landlock (`SPUR_LANDLOCK=1`) are opt-in; failures only warn.
- Privilege drop has two paths: in `pre_exec` for non-namespaced jobs, and via `setpriv` inside
  the namespace wrapper for namespaced ones. Change both together.

## Core layout (`spec.rs`, `reporter.rs`)

- Layouts arrive on registration replies and launches (`Delivery`). A launch older than the
  watermark is ignored, and only a registration reply may clear the held layout to `None`
  (`RegistrationTicket` drops stale replies). A layout change reaches a running agent through
  a controller-requested re-register (`record_layout_heartbeat`); already-running jobs are
  never repinned.
- A layout change wakes `heartbeat_loop` via `Notify` so `layout_blocked_cpus` reaches the
  controller at once.
- `layout_report()` must take the ledger with a blocking `lock()`, never `try_lock`: a miss
  would read as nothing blocked.
- The root `cpuset.cpus` is narrowed whenever spec cores or cap-trimmed CPUs exist (a `cpus =`
  cap alone still narrows it). Root memory limits come only from spec-core layouts:
  `mem_spec_mb` on a cap-only layout is scheduling-only. `daemon_cpuset()` lets daemons use
  cap-trimmed CPUs.
- **Root ownership**: `release_root()` normally resets only what its marker (in `state_dir`)
  proves it wrote. A node holding any layout is spur-managed, so a root left narrowed by an
  earlier run is released even without the marker. With no layout held, an unmarked root is
  left as found (it may be an operator's own limits).
- **No narrowing**: `reconcile_root_cpuset()` keeps every CPU any `job_*` dir names, populated
  or not, so an orphan only widens the root. A content-changing `adopt()` and a fresh spurd's
  first enforce take a memory floor (the root's `memory.high` and the populated runs); while
  one of those runs, `memory.high` stays at least the floor and `memory.max` is not lowered.
  `read_live_jobs()` treats an unreadable `cgroup.events` as populated; `live_jobs()` also
  marks a run populated if the ledger holds it (a starting job's cgroup is `populated 0`
  until a process joins a `step_*` child), and reports a ledger run with no cgroup yet using
  `owner_cpu_ids()`. Only a true orphan (unpopulated and unknown to the ledger) leaves the
  floor's job set, so it cannot pin memory limits forever.
- `replay_adopted_allocations()` runs `apply_spec_exclusions()` first so a recovered job never
  lands on spec or another GPU's reserved cores. Contested recorded CPUs are dropped rather
  than failing the whole replay (that would leave live GPUs reading free). A cpuset read back
  from the job's cgroup is capped at `resources.cpus`, since the cgroup may still show the
  root's full cpuset.

## Typed srun steps (`step_resources.rs`)

- A typed step is refused rather than silently sharing the job's limits when the agent cannot
  enforce it (`unenforceable`).
- For a job with no `--mem`, `StepdJobResources.memory_ceiling_mb` (controller's
  `node_memory_ceiling_mb`, or detected memory from an older controller) is the job total, so
  the job cgroup and its typed steps' `check_room` share one ceiling. Native-host only.
- Two-phase claim: `ClaimStep` reserves on every node before any runs. `run_command` takes the
  claim right after admission, before replay/duplicate checks, so a re-sent `RunCommand`
  never holds a second claim. The TTL is clamped to `[STEP_CLAIM_TTL, MAX_STEP_CLAIM_TTL]`.
  A `claimed` request whose claim expired returns `FailedPrecondition` (non-busy, so the
  controller cancels the other nodes) instead of reserving single-phase.
- A cancel tombstone (`LaunchAcceptance::is_cancelled`) refuses later `RunCommand`/`ClaimStep`.
  A busy-retry release (`ClaimStepRequest{release: true}`) never tombstones, since srun retries
  the same step id.
- An `--overlap` step is limited like a typed step but holds nothing against the job's share.
- Devices follow Slurm's step gres rule (`step_shape::names_devices`): a step naming any
  device kind gets only those kinds, so `resolve` turns an unnamed GPU form into `Some(0)` and
  unnamed NIC kinds into none. `StepLimits.nics`: `None` shares every job NIC (also how
  descriptors from older agents load), `Some(map)` holds exactly the map, and a NIC kind the
  job holds but the map lacks is withheld by `step_launch_devices`. NICs are picked after the
  step's GPUs through `spur_core::resource::pick_nearest`, the same rule as job-level
  `pair_nics`; change one and the other changes with it. `StepLimits::narrows_devices`
  decides whether the step's leaf gets its own device filter, so a NIC-only hold is fenced too.
- A step inherits its job's env (`RunCommandRequest.environment`), and its injection plan
  overwrites only the kinds it holds. So when `StepLimits.nics` is set, `step_inherited_env`
  drops every key `spur_devices::inject::is_nic_env_key` matches; otherwise a withheld kind
  keeps the job's `NCCL_IB_HCA`/`PCIDEVICE_*`/`SPUR_JOB_NICS` and points RCCL at NICs it
  cannot open. A new key in `apply_nic_env` must match `is_nic_env_key` (a test pins this).
- `--container-env` is layered over the launch env when the container starts, after Spur's
  device env. Every place that builds a `container_env` runs `maybe_deny_gpu_env` and
  `keep_allocated_nic_env` on it (the batch launch, `stage_fresh_container_step`, and the
  `run_command` step path); a new container launch path must do both, or a user can re-enable
  GPUs or replace the NIC env of the allocation. `keep_allocated_nic_env` takes `narrows_nics`
  (`StepLimits.nics.is_some()`, carried on `FreshContainerContext`): a narrowed step drops every
  `is_nic_env_key` key, the same rule as `step_inherited_env`; other launches drop only the keys
  their plan sets.
- Exception to "refused rather than silently sharing": with `constrain_rdma_devices = false`
  (or a job started before its gated RDMA list was recorded) a NIC step is still held apart and
  its env narrowed, but its device filter leaves every `uverbs` node open, as for the job.
- A step naming NICs needs `CAP_STEP_NICS` on the agent and controller: an older peer drops
  `StepResources.gres` (prost keeps no unknown fields) and would hand out every NIC.
- `pick_step_cpus` returns an empty pick when too few job CPUs are free; the step then holds
  CPUs by count and shares the job's cpuset. Silent degrade, not an error.
- **PendingStepShares** covers only the window between reserving a share and handing it to a
  supervisor. It is in-memory and per process; once a supervisor exists its stepd descriptor
  records the share, so running steps survive an agent restart with limits intact.

## Cluster job state (`cluster.rs`)

- Which job a k0s component belongs to, and the jobs stopped on this node, live in
  `ClusterJobStore` under the supervisor state directory. `AgentService::with_runtime_state_dir`
  points the `K0sAgent` at it. Fence and sidecar rules:
  `docs/knowledge/execution/containers-k0s.md`.
- A job cluster's k0s unit runs in a slice. The legacy cluster's unit text gets nothing from the
  slice work (`the_legacy_unit_text_is_unchanged` pins it); a change to `render_unit` rewrites
  every running legacy unit. The slice's numbers come from the launch record, never the job cgroup (it does not exist
  yet). A cluster's memory is always bounded and capped at the node's usable memory, whatever
  `[cgroup]` says for ordinary jobs. Details: `docs/knowledge/execution/containers-k0s.md`.
- Only a root agent advertises `CAP_K8S_JOB_CLUSTER` (`advertises_k8s_job_cluster` in `reporter.rs`):
  k0s needs root, so a non-root node gets the same controller back-off as an agent that predates it.

## Testing

- Cluster job tests drive `stop_job_with`, `commit_start`, `run_detached` and
  `adopt_untracked_job_unit` with closures and a temp state dir and kubeconfig root, and build the
  agent with `with_host_double`. The double makes `start` and `stop` fail at `host_guard`, answers
  the live-unit probe, and makes `observe_units` (so `find_running_unit`) and `status` report no
  unit (`host_probes_blocked`). Without it they reach systemctl, including a zero-id stop with
  nothing running. The `k0s` binary calls (token, kubeconfig, drain, delete) are not covered.
- `list_k8s_nodes_with` and `status_with` take the unit lookup as a closure (and the kubectl run
  for the first); list and status skip adoption while the fence is held, so a test of that holds
  `K0sAgent.fence`.
- A cluster job's slice effects go through `SliceHost` (unit directory, cgroup root and a
  `systemctl` runner), the job's record through `K0sAgent::set_job_allocation_lookup`, and host
  CPUs, memory and the `spur/` root cpuset through `host_facts`. A test agent defaults to ones that
  refuse to touch the host; tests inject temp directories and a recorder. `unit_start` replaces
  the unit start in `bring_up` and lets `start` run its real path under the host double.
- Tests point the k0s data directory at a temp dir (`with_k0s_data_dir`); `K0S_DATA_DIR` is
  never read in a test.
- A test that can reach `release_stepd_tracking` places the socket at
  `<tmp>/runtime/<session>/runtime.sock` (the state directory is derived from it), sets the
  descriptor's `cgroup_path` under `<tmp>`, calls `with_runtime_state_dir`, and keeps a numbered
  step of the job tracked: with the job's last session gone it reaps the job's cgroup under the
  real cgroup root, which no descriptor field redirects.
- Startup spool cleanup requires an authoritative controller response; absence
  is confirmed only below `next_job_id`. See the orphan cleanup section in
  `docs/knowledge/execution/job-execution.md` for startup ordering and safeguards.
- Spool, container and cgroup roots are host-wide paths: independent clusters on one
  host can remove each other's leftovers. Only rootfs dirs marked in
  `spur:automatic` are candidates; orphans move into `spur:trash` under the job
  lock and are deleted after the agent serves. Native-host E2E runs need disposable nodes.
- Reading other processes during startup cleanup needs `CAP_SYS_PTRACE`;
  uncertain process inventories retain the batch.

- Live k0s/systemd tests are `#[ignore]` and need root plus `SPUR_CLUSTER_DERISK=1`.

## Cleanup safety boundaries

- Scan all `/proc/<pid>/task/<tid>` state after authoritative queries, outside
  lifecycle locks. Contention keeps candidates; never wait using stale activity.
- Fence deletion top-down through pinned directory FDs with daemon ownership and
  `0700`, under an already protected parent. Keep attachment checks. Different-UID
  job users cannot detach descendants; daemon-UID and host-root actors are trusted.
- Missing task inventories keep candidates. A mount namespace no live task is in
  (an nsfs bind or descriptor) is not a holder; live tasks' namespaces need complete views.
- Classify cwd, roots and descriptors through stable O_PATH pins by path and
  cached inode identity; pathname remoteness must not hide local holders behind a
  remote chroot.
