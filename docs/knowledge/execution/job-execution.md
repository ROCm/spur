# Job Execution Pipeline

How a job travels from the controller's dispatch to a running process on a
compute node, how its exit propagates back, and how a restarted `spurd`
recovers. Crate-local constraints live in `crates/spurd/AGENTS.md` and
`crates/spur-stepd/AGENTS.md`. Container internals are in `containers-k0s.md`;
GPU resolution and environment variables are in `../devices/gpu-discovery.md`.

## Launch kind

- How a job launches is its `LaunchKind`, derived from the spec (`JobSpec::launch_kind`,
  `LaunchFlags::kind`) and never stored, so the Raft log and the wire carry only the flags.
  Each decision that depends on it is one method with an exhaustive match: on `LaunchKind`
  when the kind alone decides, and on `Job` when it also depends on how the run was dispatched
  (`Job.srun_step_dispatch`, read as "dispatched as an allocation"). Callers ask those methods
  instead of reading `srun_job`, `interactive`, `pty` or `srun_step_dispatch`
  (`scripts/check-launch-kind.sh` rejects such reads), so a change to one decision reaches
  every launch path at once. Only srun's fallback dispatch to virtual nodes, in
  `process_assignment_inner`, tests the kind inline: no other path shares it.
- A decision that a cluster request changes reads `JobSpec.k8s` where it is made. Neither a
  method nor the flag check covers those; the contract's cluster columns keep them consistent.
- What each kind does is stated once, in `launch_contract.rs`. A new kind-dependent behavior
  adds a `BehaviorId` row there with one owning layer, whose conformance test drives the code
  that makes the decision for every column; the other layers' tests disclaim it by name. A
  decision read from the table would pass its own check, so it compiles only for tests: a layer
  enables spur-core's `launch-contract` feature from `[dev-dependencies]`, never `[dependencies]`.
- REST, the FFI and the Kubernetes operator build a spec only through `JobRequest`
  (`spur-core/src/job_request.rs`), which sets the launch flags from the job's `Work` and
  applies the shared defaults. sbatch, salloc and srun set the flags on the wire spec they
  build themselves. A test in each `JobRequest` submitter builds `reference_request` from its
  own input format, which catches a field of that request mapped differently. The request has no
  identity, GPUs or priority, so those need tests of their own.
- An agent decides a launch's placeholder step from the dispatched flags, not the kind
  (`crates/spurd/AGENTS.md`).

## 1. Dispatch and admission

- The controller sends `LaunchJob` to each target `spurd` with the spec, its
  binding decision (`allocated`), a `run_attempt` epoch, and (under
  `[auth] plugin = "spur"`) a signed execution credential. `run_attempt` is
  what lets the agent fence a stale launch whose ack was lost.
- Before touching any resource, the agent verifies the credential (what it
  binds is in `../security/auth-model.md`), refuses a launch whose
  `target_node` is not this agent, refuses uid 0 unless
  `[auth] allow_root_jobs` is set (`check_root_execution_allowed`), and
  validates `launch_placement` and the script. Only then does it record the
  credential in `LaunchAcceptance` or fence anything, so a refused request
  leaves the previous run and the credential untouched (and a retry of it is
  never answered as already launched).
- Default-deny root applies only when `spurd` itself runs as root. It must run
  before anything spawns: the uid comes from the wire, and the privilege drop
  treats uid 0 as "nothing to drop". `RunCommand` steps pass the same gate.
- A Kubernetes cluster job (`JobSpec.k8s`) is re-checked in `process_assignment_inner`
  before its placement is charged (`cluster_job_start_refusal`): `k8s_start_grant`
  decides from the sources the controller can re-read for the owner. An owner none of
  them permits has the job held with the reason and cancelled by the system; a source
  that cannot be read yet (accounting cache cold, group lookup failed) backs the job
  off and never cancels it. A node without `CAP_K8S_JOB_CLUSTER` (too old, or `spurd` not
  running as root) defers the job the same way (`defer_job_without_spending_requeues`): the
  job stays pending with the reason naming the nodes and never spends `max_batch_requeue`,
  so it starts by itself once the agents are fixed.

## 2. Agent-side launch

Order inside `launch_job`, and why:

1. Credential and root checks (section 1).
2. Acquire the per-job lifecycle lock (`JobLifecycle`). It is held until the
   run is tracked or its half-built state is cleaned up, so a re-dispatch never
   builds on top of the previous attempt's teardown.
3. Idempotent retry: if a supervisor for this exact `(job_id, step, run_attempt)`
   is already tracked, return success. This must precede fencing, which accepts
   an equal attempt and would otherwise stop the live run.
4. Fence older runs (`fence_displaced_run`) before reserving resources: the
   reservation drops the old run's ledger entry, which a failed fence would
   leave its still-running workload without. Each displaced `spurstepd` is
   SIGTERMed (liveness confirmed by pid + start ticks), lifetime owners first,
   and counts as gone only once its cgroup is reaped; with no recorded cgroup,
   the recorded workload tree is SIGKILLed. A tracked entry is removed only if
   it still points at the fenced session, since a newer attempt may have
   replaced it meanwhile. A newer attempt already tracked refuses the launch.
5. Reserve resources, then run the node prolog (`[hooks] prolog`, as root). A
   prolog failure returns `LaunchFailureProlog` in a successful response, with
   no self-drain: the controller owns drain and hold, because only it can pair
   them.
6. Spawn the supervisor (section 3).

## 3. Supervisor spawn and start gate

Every production launch runs under `spurstepd`. The agent writes the
`StepdLaunchSpec` to `<session_dir>/launch.json` and spawns the supervisor:

- Double fork (`spawn_stepd_process`, Slurm's `slurmstepd` pattern). The
  intermediate child exits so the grandchild reparents to init, and the parent
  `waitpid`s it immediately so it never lingers as a zombie. The grandchild
  calls `setsid()` (with the required `KillMode=process` on the `spurd` unit,
  an agent restart does not kill it), writes its real pid
  over a pipe, marks the write end `FD_CLOEXEC`, and `execv`s. A successful
  exec closes the pipe with no byte; a failed one writes an error byte before
  `_exit(127)`.
- Readiness: the agent polls `runtime.sock` with a `Hello` handshake plus
  `QueryState` until it answers or a deadline passes. `Hello` validates the
  protocol version and the session identity, so the agent knows it reached the
  right supervisor instance.
- Start gate: the supervisor holds the workload in `await_start` until the
  agent sends `Start`, which it does on the controller's `StartJob` RPC. The
  controller sends `StartJob` only after committing the job Running, so an
  `srun` on the script's first line cannot race the job's bookkeeping.
- A Kubernetes cluster job's script is not released at dispatch: `process_assignment_inner`
  skips `start_job_on_nodes` for `JobSpec.k8s`, so the job is `Running` while the supervisor
  holds the script, and the lifecycle loop (`k8s_job_lifecycle`) sends `StartJob` once the
  cluster is up. The launch carries `start_gate_timeout_secs` (provisioning timeout plus
  `START_GATE_SLACK_SECS`, so the controller's timeout fires first) and `apply_k8s_job_env`
  sets `KUBECONFIG`, `SPUR_K8S_NAME`, `SPUR_K8S_API` on the dispatched copy of the spec only.
  Every job that dispatches a script holds it, `salloc --k8s` included (its script is
  `sleep infinity`, dispatched like a batch script). Only a standalone `srun` allocation on
  native nodes (`srun_job` with `srun_step_dispatch`) has no dispatched script and holds nothing.
  The time the cluster takes to come up counts against the job's time limit, which runs from
  `start_time`.

## 4. Workload launch

`executor::launch_job` runs inside the supervisor once the gate opens.

- SPANK `Init`/`TaskInit` run in the supervisor (root). `TaskProlog` then runs
  as the job user inside the step cgroup, and its `export`/`unset` edits fold
  into the workload's environment.
- Non-container: when `spurd` is root (and the launch is not a multi-rank PMIx
  wrapper, joined step, or allocation holder), the job runs as
  `/usr/bin/unshare --pid --mount --fork /bin/bash <wrapper>`, otherwise as
  `/bin/bash <script>`. The cgroup join happens in `pre_exec`, not parent-side
  after spawn, because under `unshare --fork` a parent-side move races the fork
  and misses the workload. The namespace wrapper drops privilege itself via
  `setpriv --init-groups` after its mounts; dropping before `unshare` makes the
  syscall fail with EPERM.
- Container: a raw `fork()` whose child joins the cgroup and raises
  `RLIMIT_MEMLOCK` while still root, runs `container_init()`, and reports `OK`
  or `E:<msg>` over a sync pipe before exec. Namespace and mount details are in
  `containers-k0s.md`.
- The pid a launch tracks is sometimes a launcher, not the workload: `unshare`
  for a namespaced job, the waiting parent for a container, `nsenter` for a step
  joining its job. Which processes a signal reaches is in `crates/spurd/AGENTS.md`
  (Signal routing); the wrapper a multi-rank step runs as its task is in
  `crates/spur-core/AGENTS.md` (Task wrappers).
- The job script and namespace wrapper are written under node-local
  `/var/spool/spur/`, not the user's `work_dir`, because root writes to an NFS
  root_squash mount fail.

## 5. Cgroups

- The job cgroup `/sys/fs/cgroup/spur/job_<id>_<attempt>` carries the limits
  and device filter; processes run in `step_<id>` leaves beneath it, because
  cgroup v2 refuses processes in a node whose children have controllers. Only
  the step owning the job's lifetime configures the job cgroup; other steps
  join it. A job with no `--mem` is capped at the node's schedulable memory
  rather than left unlimited.
- Failure policy: when `spurd` runs as root, failing to create the cgroup root
  or the job directory is always fatal. `[cgroup] required` gates only the
  softer failures (controller delegation, limit writes, device filter install,
  post-spawn join verification). A non-root (development) `spurd` consults
  `required` for every failure; the default `false` degrades with a warning.
- A leftover job cgroup from an earlier run is reaped (SIGKILL + rmdir) by
  `claim_cgroup_dir` and never adopted; as root, one that cannot be cleared
  fails the launch. A step's cgroup is a leaf, so reaping it cannot kill
  siblings.

## 6. Device isolation

- cgroup v2 has no `devices` controller, so `device_cgroup` builds a
  `BPF_PROG_TYPE_CGROUP_DEVICE` program in-process (no eBPF toolchain) and
  attaches it to the job cgroup. It default-denies, then allows base
  pseudo-devices (`/dev/null`, ptys, ...), host infra devices granted to every
  job (`/dev/fuse`, `/dev/infiniband`, `/dev/nvidia-caps`), and the job's
  allocated device nodes.
- It is installed only with `[cgroup] constrain_devices` (default on). If
  installation fails and `required` is false, the job runs unfiltered with a
  warning.
- The filter is per job, not per step: a step inherits it by living under the
  job cgroup. That is why a step whose job cgroup is missing is refused under
  `required` instead of creating one, which would carry no filter.
- For non-container jobs, the namespace wrapper (`build_namespace_wrapper`)
  replaces `/dev/dri` with a tmpfs holding only the allocated render nodes.
- GPU environment variables are userspace cooperation only, not enforcement;
  see "GPU environment variables" in `../devices/gpu-discovery.md`.

## 7. Completion and teardown

The supervisor's teardown order after the workload exits:

1. Read `memory.events` before the cgroup is removed; an OOM kill sets
   `OOM_SIGNAL_FLAG` on the reported signal.
2. Append `ExitObserved` to `obligations.jsonl` before any cleanup, so a crash
   in teardown or the epilog cannot erase the exit status.
3. A job-lifetime owner (`STEP_BATCH`/`STEP_EXTERN`) whose stop is in progress holds here
   (`hold_for_siblings`) until no other step of the job attempt runs on the node, so each
   keeps its own kill wait. A numbered step, or an owner whose workload ended on its own,
   never holds.
   - It grants a `TeardownPhase::Cleanup` lease first, keeps serving control, and answers
     `QueryState` as after any exit. Nothing job-level runs and the agent is not notified
     until the hold ends. The agent does not settle a live supervisor with no epilog outcome
     (`StepdStore::is_tearing_down`), exit recorded or not; `owners_last` only orders
     `Shutdown`s (numbered steps first, owners last). An owner holds only once it has received
     `Shutdown`, so if a step's end makes the batch script exit before the agent reaches the owner,
     the owner skips `hold_for_siblings` and tears down at once, and a sibling step still
     reacting to SIGTERM loses the rest of its kill wait.
   - The bound runs from the first `Shutdown`: its `kill_wait_secs` +
     `SIBLING_KILL_MARGIN_SECS` (5 s, `spur_core::config`), else `cleanup_timeout_secs`. On
     expiry it logs the leaves and tears down over them.
   - Siblings are the populated `step_*` leaves of the job cgroup other than its own
     (`cgroup_cleanup::populated_sibling_steps`), or, with no job cgroup on the node, live
     sessions of the attempt with no recorded exit (`StepdStore::running_sibling_sessions`).
   - A node's worst case from SIGTERM to its report is `kill_wait +
     SIBLING_KILL_MARGIN_SECS + cleanup_timeout_secs + epilog ceiling`
     (`SlurmConfig::complete_wait_floor_secs`, which `scheduler.complete_wait_secs` should
     exceed). With an unknown kill wait the hold runs up to `cleanup_timeout_secs` from the stop
     and the cleanup gets what the hold left of that timeout, at least `MIN_REAP_BUDGET_SECS`
     (5 s, capped at `cleanup_timeout_secs`; `Stepd::reap_budget_secs`), so the worst case is
     `cleanup_timeout_secs + MIN_REAP_BUDGET_SECS + epilog ceiling` from the stop.
4. Run `TaskEpilog` as the job user inside the still-live step cgroup.
5. Stop the PMIx server. A step with no cgroup SIGKILLs what its workload left in its own
   process group (`Stepd::kill_leftovers`; the members are pinned while the exited leader is still a
   zombie: `Stepd::reap_if_exited`, the only reap of the tracked process, peeks with
   `waitid(WNOWAIT)` and captures before it reaps, and a running leader is never reaped).
   `Leftovers::kill` signals each member only through its own pin, never by group number, and
   pins members forked since the capture (up to `KILL_PASSES` enumerations) only while a
   previously pinned member is still alive and still in the group. Processes that left the
   group, ones forked into it after every pinned member had ended, and ones forked after the
   last enumeration, stay. A SIGKILL through `Stepd::signal` on a step with no
   cgroup also calls `kill_leftovers`, since delivery finds no pid once the leader is
   reaped. A step with a cgroup reaps it instead. A step with a container rootfs then
   removes it.
   The lifetime-owning step also removes the job spool; a step's spool
   outlives it so the agent can still read its output.
6. For the step owning the job's lifetime only: node epilog (`[hooks] epilog`,
   root) and SPANK `TaskExit`/`JobEpilog`. Then append `EpilogCompleted`.
7. Push `StepdCompleted` to `spurd` on `<state_dir>/runtime/agent.sock`. On
   `Acknowledged`, append `CompletionAcknowledged`.

On `StepdCompleted`, `spurd` checks the session capability, reports to the
controller with `ReportJobStatus` (an epilog failure carries a drain), and
answers `Acknowledged` only if that report landed, otherwise `Deferred`. It
releases the allocation and records `ResourcesReleased` only once cleanup is
confirmed or the completion is reported, and only for the job's last
supervisor of that attempt, because the allocation outlives individual steps.
`spurd` (not the supervisor) prunes finalized session directories.

If `spurd` is unreachable or the report fails, the obligation stays
unacknowledged on disk. `spurd` replays completion reports from the log at
startup and on a periodic retry loop; it does not re-run cleanup or hooks.

## 8. Multi-node jobs and steps

- PMIx: the supervisor, not the agent, hosts the PMIx server
  (`start_supervised_pmix`), so an agent restart does not take the rendezvous
  down. A supervisor crash does, and its ranks lose their server. The per-rank
  wrapper is built in the supervisor because only the server's host can hand
  out each rank's bootstrap environment. The two-phase `PreparePmix` dispatch
  is in `../common/architecture.md`.
- `--mpi=mpirun` batch: rank 0 runs `mpirun`; companion nodes run a hold
  script, because a batch job's per-node lifetime is tied to its script and
  exiting would release the node before `mpirun` finishes.
- `srun` inside a batch script sends `RunStep` to the controller, which sends
  `RunCommand` to each participating agent. Each spawns a separate `spurstepd`
  for the step, in a leaf of the batch job's cgroup, hosting its own PMIx
  server for the step's ranks.

### Script placement

A batch script runs on the batch host only (`ResolvedPlacement::BatchHost`, the
first allocated node) or on every allocated node (`AllNodes`). The controller
decides once per run at dispatch (`script_placement::resolve_run_placement`) and
records it in `WalOperation::JobStart.resolved_placement`; `LaunchJobRequest`
carries it as `script_placement` (empty from older controllers).

1. A batch job (`JobSpec::needs_native_nodes`) never runs on K8s virtual nodes:
   their agents launch only SpurJobs, which carry no script. It is not eligible
   for them (`NodePlacement::eligible`), waits as `BadConstraints` with
   `BATCH_SCRIPT_K8S_UNSUPPORTED` while too few other nodes exist, submit
   rejects a `--nodelist` that leaves too few (`validate_batch_nodelist`), and
   dispatch holds a run that still includes one.
2. Otherwise `JobSpec.script_placement`, else `[controller] script_placement`
   (default `auto`). `auto` is a text scan: `BatchHost` when the script itself
   calls `srun`, `mpirun`, or `mpiexec`. srun and salloc jobs always use the
   scan, as do SpurJobs, whose missing script scans as `AllNodes`. A cluster job
   (`JobSpec.k8s`) with no requested placement and a configured default of `auto`
   resolves to `BatchHost` (`requested_placement`), so its script runs once.

On `BatchHost`, every node but the one at `task_offset` 0 runs
`batch_companion_hold_script` with stdio on `/dev/null`, holding its slice for
the steps the script launches. The controller stops those nodes when the batch
host reports (`ended_run_stragglers`), and the batch host's exit is the job's.
A `BatchHost` script is a driver, not an MPI rank, so batch-level PMIx fan-out
and prepare are skipped.

Agents advertise `CAP_SCRIPT_PLACEMENT`. One without it ignores the field and
applies the scan (`Node::reads_placement_off_script`), which changes the launch
only on a multi-node or PMIx run (`ResolvedPlacement::launches_differently_from`).
For a job where it does (`JobSpec::needs_placement_aware_agents`, given
`ClusterState.script_placement_default`), backfill and the victim search drop
such nodes (`NodePlacement::without_misplacing_agents`), a job whose additive
`--nodelist` names one waits, and dispatch backs off a run that still lands on
one.

### Per-node runs (`AllNodes`)

Each copy's exit stands on its own when the run executes the job's own script
(`Job::runs_own_script`): salloc's `sleep infinity` holder and a native srun allocation
are left out. The controller-side apply is `ClusterManager::apply_node_exit`.

- While such a job spans more than one node and is Running outside a preemption
  grace, a node's exit is proposed as `WalOperation::JobCopyExited`.
  `JobNodeComplete` keeps its older meaning (the first report ends the run), so
  every controller replays an older leader's log the same way.
- A clean exit leaves the job Running but keeps the node's slice charged
  (`Job.retained_nodes`): `spurd` keeps a job's allocation until its last
  supervisor on the node exits, steps included, so a node given back at its
  copy's exit could be dispatched to while the agent still holds it.
- The first failed copy (`Job.first_failed_node`) ends the run and decides its
  state, exit, and signal; a repeat `JobCopyExited` cannot overwrite it. Steps
  can no longer target a node that finished.
- When the run ends, the controller stops every node it still holds, and a kept
  node goes back only once no live user step of the job runs there. A step end
  counts only when the nodes confirm it: a client's own end of a step is
  recorded only once every node of the step answers `AwaitStep` (after the
  step's cleanup); `CancelStep` only signals, so a cancel escalates to SIGKILL
  after the kill wait; and a step whose client died is confirmed by the
  completing-timeout loop. A node that never confirms leaves the step live.
- A kept node that goes Down or is removed is freed at any point, ending a run
  that only waited on it; its steps' records stay open, since a step spanning
  another kept node may still run there. Every other ending (`JobComplete`,
  requeue, preemption, eviction) frees the nodes at once.
- While a run holds this state, snapshots are fenced from older controllers (see
  [Raft](../consensus/raft.md#breaking-change-sensitivity)).

## 9. Interactive sessions

- `salloc` holds its nodes with a `sleep infinity` script, dispatched like a batch script
  (`STEP_BATCH`) to every node. The user's shell runs client-side.
- `srun --pty`: the supervisor opens the pty and the slave becomes the
  workload's controlling terminal. The supervisor holds a dup of the master in
  custody on `<session_dir>/ptyfd.sock` (`SCM_RIGHTS`), so the terminal
  survives an agent restart: a restarted agent reclaims orphaned masters with
  `CUSTODY_RECLAIM_ANY`, and sends `CUSTODY_RELEASE` once the terminal closes.
- `TaskProlog` `print` output to a PTY uses non-blocking writes
  (`write_fd_nonblocking`) so a launch with no reader attached yet never
  stalls; output beyond the terminal buffer is dropped with a warning.

## 10. Recovery after agent restart

Supervisors run in their own session and the `spurd` unit must set
`KillMode=process`, so a `spurd` restart leaves them running;
the new `spurd` reconnects over their sockets. On startup:

1. `StepdStore::discover_live` sorts session directories into Live and Stale by
   pid + start ticks; an unreadable descriptor is rejected.
2. Stale: `record_lost_supervisor_exit` records a synthetic SIGKILL exit when
   no `ExitObserved` exists, so the normal completion replay reports the job.
   A stale session whose cleanup is unconfirmed keeps its allocation, since a
   dead supervisor can leave live descendants. A corrupted session's cgroup is
   reaped using the identity in its directory name.
3. Live: re-adopted into the `running` and `stepds` maps, and their
   allocations replayed into the ledger. Descriptors predating stable GPU ids
   have their positional ids translated (`translate_legacy_gpu_ids`).
4. Unacknowledged completions are replayed from `obligations.jsonl`
   (`replay_unacknowledged_stepd_completions`), after the heartbeat loop starts.
5. Each recovered session is reported to the controller
   (`report_stepd_recovery`), which may fence it; a fenced session is torn
   down.

### Orphan job spools

After initial completion replay, runtime pruning, supervisor adoption and
stale-session settlement, `spurd` makes one pass over direct `job<id>`
directories under `/var/spool/spur` and, for a non-root agent, the
temporary-directory `spur` fallback. This pass finishes before the agent starts
its RPC server and background runtime pruning, and is bounded by a 60-second budget; anything not decided by then is
retained and logged. Heartbeats continue throughout startup. The roots are fixed
and not configurable; the configured controller state directory does not add a
spool root, and no periodic spool scan is installed (restarting `spurd` is the
only trigger).

Symlinks in a root's path are followed, as for normal completion cleanup; nothing
beneath the root is followed. A `job<id>` entry that is itself a symlink, or a
spool containing a mount point, is kept and logged so an admin can clean it by
hand. Startup only scans roots whose resolved directory is owned by the daemon
and not group- or world-writable. Normal completion cleanup uses the same safe-parent requirement; unsafe
shared or foreign roots are retained.

The agent queries the controller in sorted batches of 128 job IDs without other
filters and with `GetJobsRequest.require_authoritative` enabled. These strict
reads forward to the leader and require a bounded quorum confirmation and apply
catch-up; ordinary job queries retain their existing local fallback. Terminal
jobs are eligible for cleanup only when `GetJobsResponse.authoritative` confirms
fresh controller state. Missing jobs also require
`GetJobsResponse.unrestricted_visibility` and an id below
`GetJobsResponse.next_job_id`, the controller's issue high-water mark. A
freshly bootstrapped or wiped controller cannot confirm ids it has not reached
yet; ids below a raised `first_job_id` count as issued and purged. Upgrade
controllers before agents to enable automatic spool cleanup. Older controllers
default the authority flag to false, so every candidate remains protected.

With `[auth] plugin = "spur"` and `private_data` including `jobs`, spurd's root
identity sees only root's jobs unless it is an Operator or Administrator, so
other users' spools are retained and a log line says why.

Local ownership takes precedence: tracked jobs, reserved allocations, active
steps, supervisors and every retained runtime session protect the entire job
spool across attempts and sibling steps. Completed sessions still waiting for
completion or output replay are retained. Asynchronous supervisor recovery
reports keep their existing retry behavior; startup cleanup does not wait for
them. Read-only cgroup population checks and a process inventory also protect
surviving workloads:

- a `spurstepd` supervisor, recognised by comm, argv[0] or exe name only when
  its real and effective uid are the daemon's, protects the job in its
  arguments, even if its runtime record disappeared; such a process without a
  job id retains every candidate;
- a valid `SPUR_JOB_ID`, `SPUR_JOBID`, `SLURM_JOB_ID` or `SLURM_JOBID` in a
  process environment protects that job id; unparsable values are ignored;
- kernel threads are recognized only by `PF_KTHREAD` in `stat` and skip
  userspace-environment reads, which can return `ESRCH` on newer kernels.
  Their directories and descriptors are still inspected; a classification
  change during the scan invalidates the inventory;
- a working directory or open file inside a spool protects it, matched by path
  and by inode (for holders on the spool's filesystem), so hardlinks and bind
  mounts are recognised. Bind exports of spool subtrees and aliases of their
  parent directories in the agent's or a live task's mount namespace protect
  the source even without cwd/fd holders. All
  cwd, roots and descriptors use stable `O_PATH` pins for their path and cached
  inode identity, including network/FUSE holders. No forced
  filesystem refresh is requested. Mount tables resolve references absent from
  a task's chroot view; displayed paths cannot classify a holder's filesystem.
  A process that is exiting mid-scan is skipped. Only `stat` reads treat `ESRCH`
  as disappearance; errors inspecting a task whose final `stat` is live retain
  the inventory. Reading other processes needs
  `CAP_SYS_PTRACE`. The inventory is refreshed after controller replies, before any job's
  lifecycle lock is taken, so a read blocked on a hung process strands no lock.

Unsafe or unreadable roots, uncertain activity information, unknown job states,
non-authoritative responses and restricted missing-job responses cause folders
to be retained with a log message. A transport failure, `Unavailable` or
`DeadlineExceeded` is retried with backoff for up to 20 seconds per query; any other
failed controller query stops further batches and startup continues.

Automatic deletion is skipped when cgroups are disabled or cgroup v2 is absent. Traversal streams
directory entries and stops at 256 levels (the inode check holds two
descriptors per level, deletion one); deletion is depth-first, so a deeper tree
may be partly removed before it is kept. A directory that keeps refilling is
kept. Completion cleanup has its own 60-second budget. Traversal uses `openat2`
where available and otherwise combines `openat` with no-follow opens and
descriptor mount IDs. Deletion follows neither symlinks nor mount points and
shares the per-job launch/teardown lock, except for container rootfs trees
already moved into the trash.
One spool that cannot be walked or deleted does not hold back the others.

Logs record deletions, retention reasons, errors and the final count. A failed
or partial deletion is reconsidered on the next startup; the container trash is
the only persistent queue, deleted without asking the controller again.

Unnamed container rootfs dirs (`job_<id>`, `step_<id>_<step>`, step ids from
0; `--container-name` refuses these forms) under `container::container_dir()`
are candidates too, but only with a marker file in the daemon-private
`spur:automatic` dir holding the dir's inode. `setup_rootfs` writes it right
after it creates the dir exclusively, before populating it, and again for the
dir extraction gets after a failed overlay attempt removed the first; a dir
that already existed is extracted into unmarked, with no overlay attempt, since
overlay rollback removes the dir (legacy, named and replaced dirs have no
matching marker). Markers go with the rootfs on teardown and
startup prunes markers whose dir is gone. Candidates are keyed by the same job
id and gated the same way; `/proc/<pid>/root` joins the inventory, and a rootfs
counts as held when its base or overlay `merged` root inode is held (no full
walk). Holders are classified with the same pinned per-namespace inventory as
spools, so a pivoted container's root counts. A mount in the host
or any scanned namespace whose source is the rootfs or a subtree of it (same
device, `root` field under the rootfs path) keeps it. The entry is opened and
must still be the discovered inode with no mount on it; otherwise it is kept
and nothing is unmounted. Mounts beneath the base are unmounted deepest-first
through that descriptor (`/proc/self/fd/<fd>/<layer>`) without `MNT_DETACH`,
for up to four rounds; any that remain keep it. The entry is then reopened
under the same identity rule, and the dirs its layers hid are checked against
held inodes. Still in the startup worker, under the job's
lifecycle lock, the entry is renamed (`RENAME_NOREPLACE`, a wall-clock and inode suffix)
into `spur:trash` in the container dir (opened beneath the root, owner-only:
spool-root checks plus no group/other access), so a relaunch never finds the
old tree at its path; a rename that fails, or whose moved entry no longer
matches, keeps it in place for the next start (unless moving it back fails too,
which is logged and leaves it in the trash). The trash scan skips any entry
whose name is not exactly `<rootfs>.<nanos>.<seq>.<inode>` or whose inode
differs from the one in its name. It does not look for holders again.
The trash is emptied after the
agent serves, one entry at a time, without the lock, with no time budget and a
stop flag set when the agent exits by any path. Entries left by an
interrupted run are found by the background worker's own trash scan and
deleted without asking the controller.
Binds are matched only on the container dir's filesystem, so a bind of an
overlay layer's subtree is not detected.

This pass does not roll back failed launches or run epilogs. Deleting a spool
does not establish epilog completion or change node-drain policy.

### Cleanup retirement safeguards

Activity is refreshed after controller queries and inspects all task directories,
not only process leaders. Incomplete task scans retain candidates; a mount
namespace no live task is in (held by a descriptor or nsfs mount) is not a holder. Proc scans hold no job
lifecycle lock; lock contention retains candidates instead of aging the snapshot.
Deletion takes directories top-down into daemon ownership with mode `0700` and
checks captured attachments. This fences different-UID users; daemon-UID and
host-root mutations are outside that permission boundary. Unsafe completion
parents are retained too. A stopped walk may leave partially removed or fenced
internal directories for the next safe attempt.

Mount inventories are scoped by both namespace and task root: `mountinfo` is
filtered through the task's chroot. The cached `RootIdentity` includes the mount
ID; stable views are combined and a foreign namespace needs a complete root
view before deletion. A namespace visible only through partial chroots cannot
prove the absence of exported sources. Unreadable same-UID
processes remain possible holders even when automatic rootfs storage is private.

`claim_job_spool_dir` creates a missing spool root through its pinned parent
with explicit safe permissions. The new root stays attached and daemon-owned
through the permission change. Existing roots, including symlinks, keep their
permissions; completion cleanup still refuses unsafe parents.
