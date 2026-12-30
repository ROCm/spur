# Container Runtime and k0s Cluster Management

Spur ships a native container runtime (no Docker or containerd on the node) and
a controller-driven k0s layer whose k0s process is owned by systemd, not by
`spurd`. User-facing usage is in `docs/user-guide/running-containers.rst` and
`docs/deployment/managed-kubernetes.rst`. The `container_init` step order is
`container_init` in `crates/spurd/src/container.rs`; the image search path is
`compose_image_dirs`. Container device plans are in
`docs/knowledge/devices/gpu-discovery.md`.

## Container runtime

### Rootfs

- `setup_rootfs` loop-mounts the squashfs read-only under a tmpfs overlay (no
  disk copy) only for a root agent and an unnamed container. A non-root agent,
  a named container, or an overlay failure falls back to `unsquashfs`
  extraction.
- `sbatch` sends an imported image by its path on the submitting host, and `srun` only
  one from `$SPUR_IMAGE_DIR` (`image::resolve_srun_image` says why). A node without that
  path looks for the file name in its own directories (`find_image`), and `same_image`
  accepts a step's name if the job's path ends in that image's file name, so all of them
  have to name the file with `image_file_stem`. Not the other way round: a step's path is
  compared by the file it resolves to, since the node can have another one of that name.
- Named containers reuse an existing rootfs directory across jobs. Unnamed
  ones are torn down after the job (`cleanup_rootfs`).
- `mksquashfs` (import) and `unsquashfs` (extraction) both come from
  `squashfs-tools`; a missing tool fails with an install hint.

### Isolation

- Root agent: `unshare(CLONE_NEWNS | CLONE_NEWPID)`, no user namespace, and
  privileges are dropped after `pivot_root`. Rootless agent: adds
  `CLONE_NEWUSER`, mapping the calling user to uid 0 for mount and
  `pivot_root` capability. Mixing up the two paths breaks privilege drop.
- Rootless keeps supplementary groups by writing `deny` to
  `/proc/self/setgroups` (the crun/podman keep-groups approach); the kernel
  still honours them for device-node permission checks.
- Device-plan `additional_gids` (e.g. `video`, `render`) are merged into the
  supplementary groups before the privilege drop so device nodes stay usable.
- `pivot_into_rootfs` detaches the old root (`MNT_DETACH`) instead of
  chrooting, so no host path stays reachable. Inherited fds are closed
  separately (next bullet).
- `close_inherited_fds` closes everything above stderr except the sync pipe,
  so gRPC sockets and other jobs' output files never leak into the container.

### The image is untrusted

The rootfs is the user's image, set up by root before `pivot_root`, so every
path into it goes through open directory handles (`scratch.rs`):

- `/dev`, `/proc`, `/sys` and `/run` must be real directories; a link at any
  of them refuses the container.
- A bind-mount destination (`--container-mounts`, the home mount, device plans,
  `mounts.d`) follows the image's own links as the container will see them: an
  absolute link restarts at the rootfs and `..` stops there
  (`open_mount_point`), so `/lib -> usr/lib` keeps working and nothing leads
  onto the host.
- Every mount targets the handle it was checked through, as
  `/proc/self/fd/<n>`, so renaming or linking along the path afterwards cannot
  redirect it. The fresh `/dev` tmpfs is reopened, checked to be a different
  filesystem from the rootfs, and filled through that handle.
- `setup_shadow` rewrites and renames `/etc/passwd` and `/etc/group` rather
  than appending, and refuses a user name or home directory containing `:` or
  a control character, since either would let the job write account lines of
  its choosing.
- `mount_dns` avoids loopback nameservers, since host stub resolvers are
  unreachable after `pivot_root`. If the host `resolv.conf` names one, it uses
  `/run/systemd/resolve/resolv.conf` when that has none; otherwise it strips
  loopback lines, falling back to public DNS only if nothing remains or the
  host file is unreadable or empty. A user-mounted `/etc/resolv.conf` is left
  alone.

### Image import (`spur-net` `oci.rs`)

- Layers download in parallel but extract sequentially in manifest order,
  because whiteout processing depends on order.
- The layer cache (`.layers/` beside the image store, or `$SPUR_IMAGE_CACHE`)
  is best-effort: a cache failure re-downloads and never fails a pull.
- The image config blob is recorded at `IMAGE_CONFIG_PATH`
  (`etc/spur/image-config.json`) inside the rootfs before it is packed with
  `mksquashfs -comp zstd`.

### Container environment (`container_base_env`)

- The image's `config.Env` is the base and job values replace it, except
  `PATH` and `LD_LIBRARY_PATH` (`UNIONED_VARS`), which are unioned image-first
  with duplicates dropped. This keeps image executables reachable when the job
  exports a host `PATH` (the default under `--export ALL`).
- Images imported before config recording have no file, so the job
  environment passes through unchanged.
- The config is user-supplied content read as root: it is capped at
  `MAX_IMAGE_CONFIG_BYTES`, a symlinked path component is refused (on the
  import write and the launch read), and only a regular file is opened, since
  opening a FIFO blocks until a writer appears and would stall the launch.

### Admin hooks (`run_hooks`)

- `/etc/spur/container.d/` holds `hooks.d/*.sh`, `environ.d/*.env` and
  `mounts.d/*.fstab`, each processed in lexicographic order.
- Hooks get `ENROOT_ROOTFS` and `SPUR_HOOK_ENVIRON` (also `ENROOT_ENVIRON`)
  and inject variables by appending `KEY=VALUE` lines to it. That file is a
  fresh root-owned file in the node's temp directory, not the rootfs (where
  the job's user could swap it for a link), and is removed once read.

## k0s controller side (`spurctld` `cluster_k8s`)

The reconcile loop runs on the Raft leader only. Phase transitions are
replicated; the provisioning clock is leader-local (see
`crates/spurctld/AGENTS.md`).

- Provisioning and Ready both run `provision_assignments` and
  `converge_provisioning`, so a node removed and re-added, or added while
  Ready, is re-assigned and re-joined on the next tick. Assigned nodes are
  skipped: the persisted `k0s_role` / `k0s_mesh_ip` / `k0s_pod_cidr` is the
  allocation record.
- Mesh IPs come from `network.wg_cidr`, with `.1` reserved for the bootstrap
  controller. A meshed node's real `spur0` address is adopted rather than
  re-derived; re-deriving corrupts the mesh when the control-plane set does
  not match alphabetical join order. Each node also gets a pod /24 carved from
  `cluster.pod_cidr`.
- A node with no active component gets `StartClusterComponent` with its role,
  k0s config, mesh IP and join token. Join tokens are cached per node until it
  joins.
- Ready is reached once a quorum of the control-plane set is active; workers
  keep converging afterwards. At `cluster.k8s_provisioning_timeout_secs` a
  cluster with that quorum still goes Ready; without it the cluster goes
  Degraded and half-started units are stopped without reset.
- With WireGuard enabled and at least two meshed nodes, the full
  `MeshMembership` is pushed via `ApplyMesh` to every meshed node on every
  tick. This is level-triggered on purpose: the agent's `reconcile_mesh` is
  idempotent and prunes, so reboots, failed pushes and controller failover
  self-heal. Mesh topology and the mesh-native routing rule are in
  `docs/knowledge/networking/wireguard-mesh.md`.
- Under mesh-native routing, a joining node's kubelet `--node-ip` is pinned to
  its mesh IP in the unit's `ExecStart`, so a native-routing CNI (Calico bird
  mode) peers over the mesh rather than the underlay.
- On Down of the legacy cluster, cached join tokens are dropped, since they
  were minted against the CA a rebuild regenerates. Nodes whose component
  still runs get `StopClusterComponent` (with `k0s reset` when
  `reset_requested` is set). A job cluster's Down is described below.
- Worker removal drains, then stops and resets, then deletes the k8s Node
  object. Deleting the Node while the kubelet still runs lets it re-register.

### Job clusters beside the legacy cluster

The loop reconciles the legacy cluster and every `K8sJobCluster` record once
per tick through the same `reconcile_phase` path, keyed by `ClusterKey`.

- **Per cluster:** phase and record, member and control-plane lists, roles,
  `StartTracker` (join tokens are minted from that cluster's control plane and
  cached in its own tracker), provisioning clock, teardown. **Global:** the
  WireGuard mesh push (one membership built from every meshed node of every
  cluster, before the per-cluster loop), the mesh IP pool and pod /24 ordinals
  (`provision_assignments` seeds them from the cluster's members plus every
  other cluster's roled nodes, so they stay unique across clusters; a
  bootstrap takes `.1` only if no other cluster's node holds it), the
  `[cluster]` config, and the metric label set.
- **Teardown is scoped.** `stop_all_components` touches only
  `k8s_cluster_nodes(key)`, and the routed writes (`write_clear_node`,
  `write_node_error`) refuse a roled node another cluster owns.
- **A job cluster's node is freed only after its stop is confirmed.** Legacy
  teardown clears a role even when the stop could not be delivered. A job
  cluster spawns one tracked stop task per roled node (resetting when the
  record's `reset_requested` is set; bounded by
  `JOB_STOP_TIMEOUT` because a reset must not be cut short; the tick never
  awaits it) and clears a role only on an agent-confirmed success
  (`settle_stops`); an unreachable, timed out or failing agent keeps the role
  (the node stays `is_k0s_reserved`), records the reason and is retried. At
  most one stop per node is in flight. After a confirmed stop only the role
  clear is retried, never a second stop (`StopTracker.confirmed`), so a failed
  clear cannot reset a node that may already be schedulable. A stop task
  started by a previous leader runs to its bound and its result is ignored;
  the new leader re-sends. Losing leadership aborts every in-flight start
  (`abort_all_starts`), since dropping an `AbortHandle` does not cancel its task.
- **Only an admin force frees an unconfirmed node.** A node whose agent is gone
  never confirms its stop, so it keeps the role and the record stays.
  `remove_node` with `force` removes it anyway, warns, and drops the record
  when it is `Down` and no node holds it; the operator must run
  `k0s reset` on the host before it rejoins (`spur k8s down` is legacy-only).
- **A `Down` job cluster is final and its starts are cancelled first.** The
  `K8sJobClusterSet` apply (`next_job_cluster`) keeps `Down` and its lists
  against any other set and creates a record only from `Provisioning`, and only
  for a job that exists, is `Running` or `Suspended` and has a cluster request
  (`job_can_hold_cluster_record`). A `NodeK0sAssign` naming a job is ignored
  unless that job's record exists and is not `Down`, so a late assign cannot
  reserve a node nothing reconciles. `K8sJobClusterRemove` is a no-op while a
  node holds the id. Both rules read replicated state only. A record's name and
  node lists never change after creation, a `Down` record only OR-gains a reset
  request, and `script_released` never returns to false and never changes once
  `Down`, so the loop's read-modify-write of the phase cannot undo them. A
  `Down` tick aborts in-flight starts, since one landing after the stop would
  leave k0s on a freed node, and does not remove the record that tick. The
  record is removed once no node holds a role and no stop or start is in
  flight. `remove_node` refuses a node a job cluster holds, because the
  systemd-owned k0s outlives the node record.
- **Job clusters act only from caught-up state, and only while their job lives.** After a
  restart the state machine holds the last snapshot until the log tail applies, and a stale
  view would end a live job or recreate the record of one that ended. The lifecycle loop
  (`tick_when_caught_up`) ticks only when `RaftHandle::ensure_leader` succeeds, which waits for
  the apply and is bounded. The reconcile loop asks the same once per tick, lazily, on the first
  view of any cluster (`CatchUpGate`), legacy included, and `view_for_turn` then re-reads the
  record. Only the mesh push keeps the plain `is_leader()` gate. A non-`Down` job cluster
  is skipped unless its job is `Running` or `Suspended` (`owner_job_is_alive`): between the job's
  end and the record going `Down` its nodes can already belong to another job.
- **A job cluster counts a member's component only when its agent reports that job.** The agent's
  component status carries the recorded owner (`ComponentStatus.cluster_job_id`, 0 = none);
  `active_members` and `state_for_cluster` (used by `converge_provisioning`, the provisioning
  timeout, the joined rule and `job_cluster_status`) read a component active for another owner or
  none as `inactive`, so the member is sent a start and the agent's refusal becomes its start error.
  `ClusterKey::Legacy` ignores the reported job. Join-token and kubeconfig requests carry
  `ClusterKey::agent_job_id` (0 for legacy), which an agent refuses on a mismatch.
- **Neither cluster claims the other's nodes.** Legacy role assignment skips
  every node a job cluster lists or already roles (`split_inventory`), and a
  job cluster with an empty member list assigns nothing (empty means whole
  inventory only for legacy). Drift detection and stray stopping run for the
  legacy key only and never consider a node a job cluster lists
  (`scope_for_drift`); job clusters get no drift pass.
- A job record persists no singular bootstrap: its `control_plane_nodes` (first
  entry is the bootstrap) is fixed when the record is created, a job record
  with none assigns nothing, and the loop writes only `Ready` or `Degraded`
  to it. `connect_control_plane` dials only roled controllers of its own
  cluster (`control_plane_candidates`), legacy included, so a legacy dial never
  reaches a job's k0s.
- **The legacy admin paths refuse a job cluster's node.** A node is listed by a
  job cluster when it is in its `member_nodes` or `control_plane_nodes`
  (`K8sJobCluster::lists`, shared by `job_cluster_holding` and
  `job_member_nodes`). `cluster_up` and `cluster_add_nodes` reject such a node
  (or one whose `k0s_cluster_job` is set) named in the request's node scope; a
  whole-inventory `cluster_up` also rejects one named as a control plane and
  drops held nodes from the control-plane candidates, so a bare up never elects
  one. `cluster_remove_nodes` and `remove_worker` check ownership before they
  drain or stop anything, since a stop with reset would wipe the job's k0s.
  `inventory_removals` names the holding job instead of pointing at `spur k8s`
  commands that do nothing for it.
- **`k8s_job_lifecycle` ties a job cluster to its job, level-triggered.** `next_step` decides
  from replicated job and record state only, so a new leader resumes anywhere.
  - A `Suspended` job keeps its cluster. A requeue-mode preemption of a cluster job becomes a
    cancel (`preemption_mode_for`). The scheduler never selects a suspend-mode victim (the same
    skip as any job), so a cluster job under suspend-mode preemption keeps running; the
    `Suspend` arm of `preemption_mode_for` is a backstop for direct callers.
  - A record whose job is not alive is set `Down` once; the reconcile loop finishes the teardown.
    A running job whose record is `Down` is failed.
  - The script is released only after every member has joined (`launch_gate`, timeout counted from
    the job's `start_time`) and the kubeconfig is installed on every member; `StartJob` is skipped
    if the job or cluster changed during the install. A controller-role member has joined when its
    component is active; a worker or single-node member also needs its Kubernetes node Ready in
    the cluster's API (`ListK8sNodes`, matched by the name the member's agent reports in its
    component status, `kubernetes_node_name`, falling back to the lowercased Spur name; drain and
    delete still send the Spur name); with the list unavailable no such member has joined
    (`joined_members`). The gate's failure reason names each member that did not join with the
    first line of its last start error, cut to `START_ERROR_REASON_MAX_CHARS` (an agent's refusal
    is one), the Spur and Kubernetes node of each worker that is up but not Ready, and the first
    line of the last list error, which `LiveOps` also logs once per change of `list_error_key` (code and first line, leading timestamp
    dropped) and forgets once the cluster no longer awaits its join. The release is re-sent after
    a failover or a partly failed attempt; the agent makes that harmless (agent side below).
  - Failing a job (`ClusterManager::fail_cluster_job`) proposes one `JobFailIfRunning` entry. It
    applies, with the reason, only if the job is still `Running` at apply time, so a cancel or
    time limit committed first keeps its own outcome; the proposer reads "not applied" from an
    empty `jobs_finalized` and leaves the launch alone. Only after an applied failure are the held
    launches cancelled on the agents, so an agent's report cannot end the job without the reason.
    An older controller cannot decode the variant and stalls (the raft.md rule on new behavior).
  - A `K8sJobClusterSet` never moves a `Ready` or `Degraded` record back to `Provisioning`
    (`next_job_cluster`).
  - Both `SPUR_K8S_API` and the kubeconfig `server:` use `node_api_host`.
  - Every controller must be started with the same `[cluster] enabled` value; the
    feature-gate invariant in `crates/spurctld/AGENTS.md` covers what a controller started
    with it off does.
  The script's hold itself: `docs/knowledge/execution/job-execution.md` section 3.
- **Upgrade every controller before the first cluster job runs.** A controller
  from before job clusters cannot deserialize `K8sJobClusterSet` or
  `K8sJobClusterRemove` and fails replaying them.
- `register_agent_node` proposes `NodeRegister` (whose apply replaces the node
  entry) only for an unknown node, so a re-registering agent never drops a
  role. Keep it that way, or add a carry-over of the k0s fields to the apply.

## k0s agent side (`spurd` `cluster.rs`)

### Why systemd owns k0s

- k0s runs as its own systemd unit, not a `spurd` child, so it survives a
  `spurd` restart (its delegated containerd/kubelet/pod cgroup is not
  orphaned) and stays out of the executor, monitor and time-limit job path,
  which would otherwise reap or kill it.
- `render_unit` mirrors k0s's own installer: `Type=simple` (k0s does not
  `sd_notify`, so `Type=notify` would hang in `activating`), `KillMode=process`
  (stop leaves the delegated cgroup alive; `mixed` would SIGKILL it),
  `Delegate=yes` and `Restart=always`. A finite `StartLimitBurst` bounds a
  crash loop; the reconcile loop restarts the unit on its next tick, so the
  limit adds backoff without a permanent lockout.
- `StartLimitIntervalSec` and `StartLimitBurst` go in `[Unit]`. In
  `[Service]` systemd ignores the interval and keeps its 10 s default, which
  `RestartSec` never reaches, so a crash loop never stops. Until the interval
  ends, systemd also refuses the reconcile loop's `systemctl start`. The
  operator view of this cooldown is in `docs/deployment/managed-kubernetes.rst`.
- Controller and Single share `k0scontroller.service`; `--single=true` in
  `ExecStart` tells them apart.

### Supervision

- `ClusterSupervisor::reconcile_once` (each `K0sAgent::supervise` tick)
  rewrites the unit file (temp + rename, then `daemon-reload`) when its content
  differs, then enables and starts the unit. This covers what `Restart=always`
  does not: an out-of-band `systemctl disable` or `stop`, a deleted unit file,
  or config drift.
- `adopt_running_unit` runs on `spurd` start: it parses an active spurd-owned
  unit's `ExecStart` back into a `ClusterConfig`, so supervision resumes
  instead of reporting a false `inactive`.

### Cluster job identity and the stop fence

- The job a component belongs to is a sidecar (`ClusterJobStore`) in spurd's own
  state directory (the supervisor's `stepd_state_dir`), never the unit file:
  `reconcile_once` rewrites that from `render_unit`, and neither `k0s reset` nor
  `stop_untracked` touches the state directory. The same directory holds the
  newest `STOPPED_JOBS_KEPT` job ids stopped on the node.
- The controller builds every start and stop request with `start_request` /
  `stop_request`, which set `cluster_job_id` from `ClusterKey::agent_job_id()`
  (the job id for a job cluster, 0 for the legacy cluster). An agent's
  `FailedPrecondition` on a stop is an ordinary failed stop: the node keeps
  its role and the reason is recorded.
- `cluster_job_id = 0` on a start is the legacy path and records nothing, but is refused
  (`JobRefused`) while a job is recorded: it would overwrite that job's token and config. On
  nothing recorded it is byte for byte as before. A stop with 0 stops whatever runs, fences a
  recorded job N first (`fence_recorded_job`) so an in-flight `bring_up` finishes before the stop
  proceeds and a late start is kept out, then stops and releases N; with no recorded job nothing
  is taken before the stop.
- A stop for job N records N as stopped first. A start for N checks that record
  on arrival (`admit_start`, which also records N) and again right before the
  unit starts (`commit_start`); that second check plus the unit start, and the
  stop's record write, share `K0sAgent.fence`. A late start (slow download, a
  previous leader's request) therefore either sees the record and never starts
  the unit, or has started it and the stop that follows stops it. Keep any new
  start step that runs after `admit_start` out of the fence unless it is bounded like the slice
  creation (inside `UNIT_START_TIMEOUT`), and keep the fence out of the download and `k0s reset`.
- One teardown runs per node. `stop_for_job` runs `stop_job_with` as its own task
  (`stop_detached`), which holds `K0sAgent.teardown` across the unit stop, `k0s reset` (bounded by
  `K0S_RESET_TIMEOUT`), the slice's `cgroup.kill` and any second reset (`settle_job_slice`),
  cleanup, the owner release and the slice's removal. A caller that goes away (a dropped RPC, a
  controller failover) does not cancel it or free the lock; the guard is released only when the
  task ends, however it ends. A stop records its job under the fence first, then waits for the
  lock and reads the owner only after it, so a second stop for the same job never runs a second
  reset and never reports success before the first finished. The startup reset of an ownerless
  marker (`reset_ownerless_markers`) holds the same lock. A job start (`admit_start`,
  `commit_start`) and a legacy start's admission (`refuse_legacy_start_over_job`) while it is held
  fail with the retryable `TeardownInProgress` (`StartOutcome::TeardownRunning`, `Unavailable`),
  and `commit_start` removes the files its start wrote. A legacy start past admission
  (`commit_start(0)`) takes neither lock.
- A job cluster's start runs detached from `admit_start` on (`run_detached`): the controller's
  connection going away must not cut it between the unit start and recording the tracked
  component. At most one detached start is in flight: a repeated start for the same job waits on
  its outcome, a start for another job is refused like another owner, and the marker clears when
  the task ends however it ends. The unit start (reconcile and probes) is bounded by
  `UNIT_START_TIMEOUT`, so a hung `systemctl` cannot pin the fence; a unit that came up anyway is
  adopted. The legacy start (job id 0) is neither detached nor bounded.
- An untracked live spurd unit of the recorded job that is not stopped here is adopted by the
  heal tick, and by `ListK8sNodes`, `GetClusterComponentStatus` and `InstallK8sKubeconfig`
  (`adoption_wanted`); a missing or unparseable unit never drops the record there (only startup
  adoption does). `ListK8sNodes` and status skip it while the fence is held.
- "A component is present" means a tracked supervisor or a live spurd unit (`unit_is_live`):
  enabled, or in any active state other than `inactive`/`failed`. A disabled, stopped unit
  file (what `disable --now` leaves) is not live, a `systemctl` failure counts as live (fail
  closed), a host without `systemctl` or not booted with systemd (`/run/systemd/system`) has
  none. A failed probe is `UnitPresence::Undetermined`: a start or ownerless stop for a job then
  fails retryably (`UnitStateUndetermined`, `Unavailable` on start) instead of claiming the
  component is another job's. Adoption, stop and both start checks use it.
- A stop for N is decided by `plan_stop` from the recorded job and whether a component is
  present, and the request's `reset`. Another job recorded: refused. N recorded: stopped if
  present or if `reset` is set and data is left in the k0s data directory (a reset that failed
  leaves the record, so the retry runs it again; with no data there is nothing to reset, which
  covers a node where k0s never installed), and its record and kubeconfig are released once that
  succeeded. Nothing recorded: a present component is the
  `spur k8s up` cluster's, so the stop is refused (`JobRefused`, `FailedPrecondition`) and
  stops nothing; with none it succeeds, so a retry converges. N is fenced in every case.
  Release failures (kubeconfig directory first, record last) make the stop report failure.
- A start for N is refused (`JobRefused`) when a component is present and the recorded job is
  not N, in `admit_start` and again in `commit_start`; a live untracked unit of the recorded
  job (spurd restarted before adopting it) is allowed. `commit_start` writes the owner again
  under the fence, and a start refused there because its job was stopped removes the token,
  config and CDI spec it wrote (only paths this start wrote).
- The heal tick (`supervise`) takes the fence and skips a recorded job that is in the stopped
  list; with no recorded job it heals as before. Once it holds the fence the tick is bounded by
  `HEAL_STEP_TIMEOUT` (`heal_under_fence`), and every `systemctl` runs through `systemctl_output`
  (probes `SYSTEMCTL_PROBE_TIMEOUT`, unit-changing calls `SYSTEMCTL_CONTROL_TIMEOUT`, child killed
  on timeout), so a stalled systemd costs a tick, not the fence. A timed-out probe is `None`
  (`unit_status`), never "no": reconcile skips, a timed-out `disable --now` or any `is-active` other than `inactive`/`failed`
  (`unit_is_stopped`, so `deactivating` too) reports `StillActive`, and an
  owned unit whose probe timed out is `UnitOwner::Unknown` (`UnitPresence::Undetermined`). Keep any
  new subprocess under the fence on `systemctl_output` or an equivalent bound. The slice's
  `systemctl` calls (`SliceHost`, `SLICE_SYSTEMCTL_TIMEOUT`) use it too, and the tick's
  `restore_slice` runs inside `heal_once`, only for a unit whose probe answered "not active".
- The stopped-job and owner files fail closed: an unparseable or non-UTF-8 file makes a start
  or stop for a non-zero job fail with an error naming the file (no repair, no
  `FailedPrecondition`). A zero-id start, like a kubeconfig or join-token request
  (`require_cluster_job`), is refused when the owner file is unreadable, so a legacy start cannot
  stamp over a cluster job whose record is damaged. Only the zero-id stop stays permissive and
  ignores an unreadable owner file, since a stop must always be possible; with a recorded owner it
  still fails before stopping when the stopped-job file is unreadable (it must fence that job
  first). The kubeconfig root's existing directory and its parent must be owned by the agent's user
  and not group- or world-writable.
- A recorded job is stale at startup only when no live spurd unit exists (`adoption_plan`) and
  the k0s data directory is empty (`cluster_data_left`): a unit that is restarting, enabled but not
  started yet or unparseable keeps its record, and so does left data, which a reset may still owe. A zero-id stop drops
  the record and kubeconfig of whatever it stopped, so a stale record cannot block the next job.
  A kept record of a job the controller no longer knows is released by clearing the data and
  restarting spurd.
- The agent's kubelet name is the lowercased OS hostname (`kubernetes_node_name`): k0s passes no
  `--hostname-override`, and spurd's own node name may be set with `--hostname`.
- A job's start with no recorded owner is refused (`JobRefused`) when `K0S_DATA_DIR` exists and
  is not empty (`refuse_leftover_cluster_data`): it holds an earlier cluster's etcd and CA. A
  recorded owner's own data does not block its repeated start.
  If the owner record is removed by hand while the job's own data is still on disk, a repeated
  start for that job is refused like any leftover data and the job ends at the provisioning
  timeout; the node then needs its cluster data removed. The refusal text names the agent's
  configured `k0s_binary`, since `k0s` may not be on root's `PATH`.
- `GetClusterComponentStatus` reports the recorded job (`cluster_job_id`, 0 for none or an
  unreadable record). `GetKubeconfig` and `CreateK0sJoinToken` are refused (`FailedPrecondition`)
  unless this node's component belongs to the requested `cluster_job_id` (`require_cluster_job`):
  job 0 is the legacy cluster and matches only a node with no recorded job, so a legacy kubeconfig
  or join-token request on a node a cluster job owns is refused. A controller counts a member's
  component as a job cluster's only when the reported id equals the job.
- `ListK8sNodes` runs `k0s kubectl get nodes -o json` (`LIST_NODES_TIMEOUT`, with a shorter
  `--request-timeout`, under the controller's `LIST_NODES_WAIT`; kubectl is killed on drop) and is refused (`FailedPrecondition`) unless
  this node's tracked component is a controller or single-node one that belongs to the requested
  job (job 0: the legacy cluster, no recorded job). A kubectl failure is `Unavailable`.
- `StartJob` decides from the supervisor's `QueryState` (`release_state`). Past its gate
  (`StepdSnapshot::awaiting_release` false: it has a workload pid, finished, or an
  allocation-only supervisor that acknowledged a `Start`, `start_acknowledged`) is a no-op: no
  binding check, no stop. Connected but unanswered (a supervisor busy launching) is `Unavailable`
  and stops nothing. Unreachable or unintelligible keeps the existing failure paths.
  `StepdSnapshot::at_gate` is the one definition of the gate's `QueryState` answer, shared by the
  gate and `awaiting_release`. `StepdLaunchSpec.start_gate_timeout_secs` is `#[serde(default)]`: a
  supervisor already running, or a spec an older spurd wrote, holds the job for `START_GATE_TIMEOUT`.
- `InstallK8sKubeconfig` writes `spur_core::k8s_job::kubeconfig_path(job)` under
  `/run`, owned by the job's user. It needs root (a chown to another user), refuses
  symlinked targets, and is refused unless the recorded job matches. The
  kubeconfig is an admin credential: never log it or put it in an error.

### Cluster job slice (`cluster_budget.rs`)

- A job cluster's k0s runs in `spurk8s_<job>.slice`, limited to what the job's own cgroup will
  allow on that node. The legacy cluster (job id 0) has no slice, no extra kubelet arguments and the
  same unit text as before; `the_legacy_unit_text_is_unchanged` pins it, and any change to
  `render_unit` for it makes the next reconcile rewrite and restart every running legacy cluster.
- The job's cgroup directory does not exist when k0s starts: the supervisor creates it only after
  the start gate opens, and a cluster job's script is held at that gate until the cluster is up. So
  the numbers are not read from it. `ClusterBudget::from_allocation` derives them from what the
  agent recorded at `LaunchJob` (`job_allocation_record`: the newest attempt's job-owning stepd
  descriptor `resources`, which is what the supervisor builds the cgroup from and so what a restart
  also sees; a numbered step's descriptor never counts. Without a supervisor, the tracked job's CPU
  count, memory budget and `memory_ceiling_mb` with its cores from the allocation ledger), by the
  functions that configure the job cgroup:
  `CgroupConfig::limits_for` for memory, `permitted_cores` for the `spur/` root trim
  and `cgroup_limit_files` for the CPU list. Change one of them and the slice follows; do not copy
  their logic. Memory maps to `MemoryMax=` and cores to `AllowedCPUs=`; they already include spec
  cores, `reserved_memory_mb` and the `[[nodes]]` caps.
  Memory is always bounded for a cluster job: `CgroupConfig::for_cluster_job` forces
  `constrain_ram_space` (and `enabled`) on, whatever the site set for ordinary jobs, so a slice
  always has a `MemoryMax=`. The slice sits outside the `/spur` cgroup tree, so no ancestor limit
  covers it: `MemoryMax=` is `min(limit from limits_for, HostFacts::usable_memory_bytes)`, where
  usable memory is the job's recorded `memory_ceiling_mb` when non-zero (the controller's
  `total_resources.memory_mb` for the node, which is detected memory less `reserved_memory_mb`
  and under the `[[nodes]]` cap), else the `spur/` root's `memory.max` when it holds a number, else
  `MemTotal`, never above `MemTotal`. `--system-reserved` is computed from the same capped value.
  This applies only to cluster jobs; the job's own script cgroup keeps the plain `limits_for`.
  Without pinned cores (`constrain_cores = false`) the CPU set is the `spur/` root's
  `cpuset.cpus.effective`. That root exists only once a job has passed its gate, so for the first
  cluster job after a boot the recorded ids are used unchecked, as `setup_cgroup` does when it
  cannot read the root; with no ids either, or with cgroups disabled, there is no `AllowedCPUs=`
  but the memory bound stays. The slice always has `MemorySwapMax=0`, whatever swap the job
  is allowed: Kubernetes assumes no swap, and a pod that grows slowly past `MemoryMax` then swaps
  instead of being OOM-killed and leaves the node NotReady for minutes. It deliberately has
  `TasksMax=infinity`, not the job's `pids.max`: a Kubernetes node (kubelet, containerd, a shim and
  threads per pod) needs far more tasks than a small job's limit, and k0s's own unit is
  `TasksMax=infinity` too. The slice never sets `MemoryHigh`: throttling below the hard limit
  starved the control plane for minutes without an OOM kill.
- `K0sAgent` gets the record through a `JobAllocationLookup`. A start for a job this agent has no
  record of fails with `JobNotRecorded` (`Unavailable`) and is retried by the controller; it is
  never started unconfined. The check runs before any download or write.
- The slice name has no dash: a dash is hierarchy in systemd and leaves implicit parent slices
  behind. The unit lives under `/run/systemd/system`, so a reboot leaves nothing.
- The start order is: slice unit written, `daemon-reload`, slice started, `+hugetlb` written
  into the cgroup root's and the slice's `cgroup.subtree_control`, then the k0s unit
  (`with_slice`); an unchanged slice unit is not rewritten on a retry, and is reloaded only while
  the slice is not active (`SliceHost::create`): a file with the right text proves nothing about
  what systemd loaded, since a reload cut short by the heal bound, or a reboot that left a file-less
  default unit, would start the slice with no limits. systemd never
  enables `hugetlb` for a slice and the kubelet refuses a cgroup root without it.
- The job's k0s unit carries `ConditionPathExists=` on the slice file: that file is under `/run`
  and gone after a reboot, and without the condition systemd would start the enabled unit in an
  implicit slice with no limits.
- For roles worker and single the unit gets `Slice=` and one quoted `--kubelet-extra-args`
  (a repeated flag keeps only the last, so `--node-ip` joins it). `--cgroup-root` makes the
  kubelet build `kubepods` under the slice. The empty `--runtime-cgroups` and `--kubelet-cgroups`
  keep the kubelet in the unit; without them k0s moves it into the host's containerd cgroup.
  `--system-reserved` memory is `MemTotal - allocation + overhead`, so the `kubepods` limit
  (`Capacity - system-reserved`) is the allocation minus the overhead
  (`WORKER_OVERHEAD_RESERVE_BYTES`, or `SINGLE_NODE_OVERHEAD_RESERVE_BYTES` for role single, whose
  control plane shares the slice) and `Allocatable` is that minus the 100Mi eviction margin. The
  pods' cap must sit below the slice's `MemoryMax`: otherwise the kubelet's eviction never fires and
  the kernel thrashes inside the slice before the pods' own OOM kill acts. An allocation not above
  the overhead plus 256Mi is refused (`AllocationRefused`, answered `FailedPrecondition` with the
  `spur_proto::REFUSAL_ALLOCATION_TOO_SMALL` trailer; a refused start of another kind has none).
  The controller records it on the node with `ALLOCATION_REFUSED_PREFIX` (`absorb_outcomes`) and
  stops starting that node while provisioning (`refused_for_allocation`). The prefix is read back
  from the replicated `Node.k0s_last_error`, so its text is part of the persisted format: every
  controller must agree on it, and no other error writer may start with it. The job lifecycle then
  fails the job (`allocation_refusal`, in `await_join`, so only while the script is still held),
  through `end_job` like any other provisioning failure: the failure, then the held launch's
  cancel. In `ready` the refusal is recorded and retried with the usual backoff and never fails a
  running job. Every other failed start is retried until the provisioning timeout, and an older
  controller or agent, with no trailer, does the same. The overhead constants,
  `memory_floor_bytes` and `control_plane_memory_floor_bytes` live in `spur_core::k8s_job`, shared
  with submit: a control-plane-only node (role controller, no kubelet, no `--system-reserved`) has
  the floor `CONTROL_PLANE_OVERHEAD_RESERVE_BYTES` plus the same 256Mi margin, checked by the
  agent (`check_floor`) like the others. `K8sJobSpec::validate_memory` (run from
  `k8s_submit_ruling`) refuses a `--mem` whose cluster limit is not above the floor: the
  single-node floor for one node, else the control-plane floor, the stricter of the two since every
  multi-node job has a control-plane node. `--mem-per-cpu`/`--mem-per-gpu` and exclusive jobs
  with no request are admitted at submit and left to the agent's check, which stays the backstop.
  `--reserved-cpus` is refused by the kubelet next to k0s's reserved-cgroup settings. A controller
  gets only `Slice=`.
- The unit records the slice's limits in a `# spurd-slice-limits:` comment in `[Unit]`
  (`render_limits_record`, `Confinement::limits`), because its kubelet arguments were sized for
  them. Adoption reads it back with `Slice=` and the quoted arguments (`parse_unit`), so a
  re-render is identical. A start for a role already tracked, or whose spurd unit is running but
  not yet adopted, keeps that component's slice and arguments (`confinement_for`); so does a
  stopped, untracked unit of the same job that carries its limits record
  (`kept_from_stopped_unit`), so an upgraded agent does not size a cluster that was already
  started afresh. A record at or below the worker floor is a damaged one and counts as none. A
  job's budget is fixed, and if it changed, k0s is not restarted and the slice is not rewritten. If the tracked
  unit's slice file is gone (a reboot, or removed by hand while the slice stays active), the next
  start writes the file, reloads, starts the slice and re-applies `+hugetlb` before the unit starts.
  The heal tick does the same for a confined unit that is not running (`restore_slice`), which also
  restores a slice stopped out of band with its file intact. `restore_slice` and the next start
  (`confinement_for`) write the recorded limits, not a recomputation, so the slice always matches
  the `--system-reserved` frozen in the unit. A job unit written before the record has none: it
  falls back to rebuilding the budget from the job's launch record and the current host facts
  (`slice_budget`), logged once. The legacy unit text carries no record. The heal tick is
  skipped when the unit probe times out (`heal_after_probe`), since the reconcile re-probes and
  could start the unit without its slice restored. A confined unit that is not running
  after its start fails the start with a reason (`not_running_reason`), since `systemctl start` of
  a condition-skipped unit succeeds. A unit of a recorded job with no `Slice=` was started before
  slices existed; it is adopted as it is, logged once, and runs without limits.
- A reset stop (`stop_job_with`, still holding the teardown lock) removes the slice of the job it
  tore down (`tear_down_job`) last: after `k0s reset`, stop the slice, delete its unit file,
  `daemon-reload`. A zero-id stop of a recorded
  job's cluster counts, as it already clears and fences that job. `KillMode=process` leaves shims
  and pods behind until the reset kills them, and the slice stop then removes their cgroups, so
  the order matters. The slice is stopped by name whether or not its file exists, since a slice
  stays active when its file is removed under it. A failed reset keeps the slice and the owner for the retry. A
  slice that will not stop is logged and its file kept, and the stop still succeeds, so the node
  returns to the pool.
- The slice's cgroup is the truth for "the cluster is gone from this node"
  (`settle_job_slice`, also for a zero-id stop of a recorded job): `systemctl stop` of a slice
  leaves processes in sub-cgroups of a `KillMode=process` unit running. After the reset step,
  whatever it did, `SliceHost::empty` writes `1` to the job's `cgroup.kill` (path from the job id
  alone; needs Linux 5.14) and waits, bounded, for `cgroup.events` `populated 0` (it covers the
  subtree). A stop reports success and releases the owner only when the slice is empty or has no
  cgroup; otherwise it fails and the next stop retries.
- One rule: a node that started a job's k0s owes a reset until one has succeeded. Killing is not
  a cleanup (mounts under `/run/k0s`, network namespaces and veths stay), and a failed reset can
  leave an empty slice and no data, so only a succeeded `k0s reset` clears the debt.
  `SliceHost::owe_reset` writes `spurk8s_<job>.slice.reset-owed` beside the slice unit when the
  start is committed (`with_slice`, right after the slice is in place) and when startup or a
  later RPC adopts a running job unit; only `settle_job_slice` removes it, after a reset
  succeeded, and `reset_ownerless_markers` (at startup, and retried from the heal loop). The file is under `/run`, so a reboot,
  which also clears those mounts and namespaces, clears it; persistent data is covered by the
  leftover-data rule.
- A marker counts like leftover cluster data: `stop_job_with` runs the reset (again) for it, and
  the stop succeeds only when the slice is empty and, if a marker exists, a reset succeeded in
  that stop. A slice that held processes gets one more reset after the kill. A stop without
  reset keeps the owner while the marker exists (the controller sends one when a job cluster
  degrades at provisioning; its teardown later resets). Startup adoption keeps the recorded owner
  while its marker exists, and `admit_start` and a legacy start refuse while another job's marker
  exists (`refuse_while_reset_owed`); a marker is the starting job's own only when that job is the
  recorded owner, so with no owner every start is refused as retryable (`JobNotRecorded`). A
  marker whose job has no owner record and no k0s unit is reset in the background at spurd start,
  and again every `OWNERLESS_RETRY_EVERY_TICKS` heal ticks (`retry_ownerless_markers`, spawned from
  `supervise` outside the tick's fence and `HEAL_STEP_TIMEOUT`, since a reset runs for minutes;
  skipped while a teardown runs, and only while no job is recorded). It holds the teardown lock
  from its decision (taken under the fence) to its last host effect, so a start during it fails
  with `TeardownInProgress` and no stop overlaps it; the reset itself runs without the fence. Its
  bound `OWED_RESET_TIMEOUT` is derived from `K0S_RESET_TIMEOUT` plus the `systemctl` calls around
  the reset, so the reset is never cut by it; keep any bound that wraps a reset above
  `K0S_RESET_TIMEOUT`. A node whose start was never committed has no
  marker, so it is freed without a reset. The legacy cluster never has a marker.
- `sweep_orphan_slices` runs at spurd start, after adoption: every `spurk8s_*.slice` of a job other
  than the recorded owner is emptied with the same kill, then stopped and its file removed, also
  while a k0s unit is present; it never deletes a marker. It considers the unit files and the slice units systemd has loaded,
  so an active slice whose file is gone is found too. A slice that cannot be emptied is left for
  the next sweep (each such slice delays startup by the 15 s wait). A slice named by the tracked
  unit is never swept.
- Never write devices here: the device allow-list is not part of the slice.

### Pitfalls

- `SPURD_UNIT_MARKER` (`"(managed by spurd)"` in the unit `Description`) is
  the only way to tell a spurd unit from one written by `k0s install`, which
  uses the same unit names. Changing it disowns every existing unit: they are
  treated as foreign and never healed.
- `parse_unit` (`parse_execstart` plus `Slice=`) must round-trip `render_unit` byte for byte,
  including the quoted `--kubelet-extra-args`. Change both together, or reconcile rewrites the
  unit every tick.
- `k0s reset` wipes etcd, certificates and containerd state host-wide. It runs
  only after the unit is confirmed stopped. The unit file and join token are
  purged even if the reset fails, since a token minted against the torn-down
  CA fails the node's next join.

## GPU CDI spec and storage for k0s pods

- Before a worker or single node starts, the agent writes `/etc/cdi/amd.json`
  from `spur_devices::discovery::discover_gpu_cdi` so k0s's containerd can inject `amd.com/gpu` devices.
  The spec is removed on component teardown.
- `cdi_owner` only overwrites specs carrying Spur's `auto-detected`
  annotation; foreign specs are left alone. A spec is stale (`is_stale`) when
  a live scan differs in GPU stable ids or, if `/sys/class/drm` is readable, in
  the device nodes each GPU grants (so an older build's guessed card node gets
  rewritten). With DRM unreadable only ids are compared, and a rewrite keeps
  unchanged GPUs' on-disk card nodes (`keep_card_nodes`). An empty live scan
  never makes a spec stale (guards against transient KFD loader failures).
- k0s bundles no storage. With `storage_provisioner = "local-path"`,
  control-plane nodes write the provisioner manifest into k0s's
  manifest-deployer directory (`manifests_dir`, under the agent's `k0s_data_dir`), which k0s
  applies and reconciles, giving PVC support. `launch_committed` writes it inside the
  `commit_start` launch, so a start refused at commit leaves nothing under the data directory.
