# AGENTS.md -- spurd (Spur Node Agent Daemon)

Job execution, stepd supervision, containers, and k0s are described cross-crate in
`docs/knowledge/execution/job-execution.md` and `docs/knowledge/execution/containers-k0s.md`;
agent auth in `docs/knowledge/security/auth-model.md`. This file covers spurd-local constraints.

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
- `JobLifecycle` serializes setup/teardown per job ID. Without it a re-dispatch races the
  previous run's cgroup/spool cleanup, since those paths are reused.
- Jobs are forked as their own process-group leaders, but signals follow the
  **launcher rule** and the task-only rule below, and none is sent to the group
  of a launcher-tracked step. The tracked process is sometimes a *launcher*, not the
  workload: `unshare` (rootful batch script or standalone `srun`), `nsenter` (an
  `srun` step joining its job), or a container's waiting parent, which is a
  launcher whether or not `spurd` is root (`TrackedProcess::of_launch`, derived
  from the launch config). A launcher dies on signals it has no handler for, so
  the supervisor would report the step finished while the workload still runs.
  `executor::deliver_signal` and `RunningJob::signal_workload` therefore never
  signal the group. KILL, STOP and CONT go to the cgroup's members minus the
  launcher's pid, or without a cgroup to the launcher's descendants (children of
  every thread, not only the main one) plus, when it leads a process group (a
  container's waiting parent does not), the rest of that group. Every other
  signal goes to the step's task alone (`task_target::routes_to_task`): the
  tracked process, or the launcher's single child, resolved by
  `resolve_task_target` and held by `Stepd` once found (`TaskTarget`: a pidfd, or a
  start-time-checked `kill` where pidfds are unavailable). The task is the user's program or a generated
  wrapper that forwards to its ranks (`crates/spur-core/AGENTS.md`, Task
  wrappers). If a launcher has not forked within `TASK_RESOLVE_BUDGET` (2 s,
  counted from the supervisor's launch) the signal takes the whole-workload path,
  and the next one looks again; a launcher that exited makes it a no-op. Callers without
  a supervisor (the agent's direct fallbacks, test-only legacy launch) pass no
  task and deliver to the whole tree: a launcher's descendants, or the negative
  PID of a workload the tracked process leads.
  Whether the launcher gets the signal too is per signal
  (`TrackedProcess::spares_launcher`):
  - SIGKILL reaches it first, so it cannot relay the dying workload's status as
    its own exit.
  - SIGCONT reaches it after the workload, because an `nsenter` that has
    mirrored its child's stop stays stopped until it is continued. The workload
    goes first, so an `nsenter` that has not yet read the child's stop report
    never reads it.
  - SIGSTOP skips it: `nsenter` mirrors its child's stop itself, and a second,
    external stop can leave it stopped for good. Only while nothing is behind it
    yet (a stop right after launch, before it forks) does it get the stop too, or
    it would fork a running workload into a suspended job. A per-pid stop only
    queues, and a process inside `fork()` publishes its child after any scan, so
    `stop_to_fixpoint` waits until everything it stopped is really stopped (every
    thread in `T`/`t`, a zombie, or gone) and rescans until a rescan finds
    nothing new. The wait is bounded by `STOP_SETTLE_BUDGET` (1 s); on expiry it
    stops what a last scan finds and warns. The cgroup path of `deliver_signal`
    delivers per pid without this wait.
  - Every other signal skips it (and, through a supervisor, reaches only the task).

  The launcher exits on its own once the workload does, relaying its status. On
  a rootful node the batch shell is PID 1 of its namespace, so it reacts only to
  a signal it traps. The same holds for the command of a freshly created
  container (a job's, or an `srun` step's own `StepContainerPlan::Fresh`), on
  rootless agents too: an unhandled SIGTERM leaves the command running until the
  SIGKILL, so it ends with signal 9 rather than 15. A step joins its job's
  container (`StepContainerPlan::JoinParent`) wherever the job runs a process in
  it (`JobEntry::is_enterable`): every node of a batch job, since each runs the
  script (`all-nodes`) or the `allocation_holder` script
  (`batch_companion_hold_script`, `batch-host`) in the job's container; a step
  naming another image is refused. It enters the PID namespace through `nsenter`,
  is not PID 1, and ends on an unhandled SIGTERM. A step gets `Fresh`, and its
  command is PID 1, only where the job has no container process: the
  `AllocationOnly` nodes of a standalone `srun` or `salloc`, or a job without an
  image. The joined namespace belongs to the job's first process there, so a
  step in a job with an image ends when that process exits: on a `batch-host`
  job's other nodes, the holder script exits on its first TERM and the kernel
  ends the namespace's steps with it, whatever the kill wait.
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
  holds for sibling steps before cleanup (`hold_for_siblings`;
  `docs/knowledge/execution/job-execution.md`, "Completion and teardown"). The agent does not
  settle a live supervisor whose exit is recorded but whose epilog has no outcome yet
  (`StepdStore::is_tearing_down`; `owners_last` and the recovered-monitor guard in
  `agent_server.rs`).
- `AllocationOnly` (a companion node's slice with no user code) must NOT be PID-namespaced:
  as PID 1 its unhandled signals are dropped by the kernel.
- `heartbeat_loop` is spawned before stepd completion replay so a slow replay never looks like
  a dead node.
- On SIGTERM with held stepds, spurd does not deregister, so the controller does not fence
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
- `pick_step_cpus` returns an empty pick when too few job CPUs are free; the step then holds
  CPUs by count and shares the job's cpuset. Silent degrade, not an error.
- **PendingStepShares** covers only the window between reserving a share and handing it to a
  supervisor. It is in-memory and per process; once a supervisor exists its stepd descriptor
  records the share, so running steps survive an agent restart with limits intact.

## Testing

- Live k0s/systemd tests are `#[ignore]` and need root plus `SPUR_CLUSTER_DERISK=1`.
