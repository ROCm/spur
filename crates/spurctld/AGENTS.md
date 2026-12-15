# AGENTS.md -- spurctld

Raft, snapshot, forwarding (`PassthroughCodec`), and WAL recovery details live in
`docs/knowledge/consensus/raft.md`. Auth tiers are in `docs/knowledge/security/auth-model.md`.
Accounting migrations, bring-up, and outage semantics are in `docs/knowledge/accounting/accounting.md`.
Kind-dependent decisions follow the launch-kind rule in `docs/knowledge/execution/job-execution.md`
("Launch kind").

## Invariants

- **`cluster.rs` apply is the durable write path.** Durable replicated state changes only via `ClusterManager::propose()` then `apply_operation()`. Leader-local or transient fields (heartbeat stats, pending reasons, scheduler marks, WG pubkeys, BB staging state, GPU `stable_id` mappings, job output paths) are written directly and must tolerate loss on failover. Direct-write functions: `advance_bb_staging_for()`, `complete_bb_stage_in()`, `reconcile_node_gpu_allocations()` (the WAL keeps the legacy GPU ids), `set_job_output_paths()`, plus `update_job` and `register_agent_node` (`Node.source`) below. Do not add new direct mutations of `jobs`, `nodes`, `partitions`, `reservations`, `steps`, `tokens`, or `k0s`; they diverge from the WAL.
- `ClusterManager::update_job` writes durable spec fields (`time_limit`, `partition`, `comment`, `account`, `qos`) directly, not through Raft. They persist only in the leader's own snapshots, so a failover loses them.
- `PartitionDelete` records the name in snapshot-persisted `deleted_partition_names` (cleared by `PartitionCreate`). `restore_from_snapshot` filters the `spur.conf` baseline with it only for legacy snapshots whose `partitions` is `None`.
- `NodeInventoryUpdate` removes unlisted nodes all-or-nothing: `inventory_removals` refuses before any removal if an unlisted node holds a non-finalized job, is named by a reservation, or has a k0s role or membership. Only `ClusterManager::reconfigure` proposes it.
- **Evicted jobs' steps close inside the apply.** The `NodeStateChange(Down)` and `NodeRemove` arms call `complete_job_steps()` for every job `evict_jobs_on_node()` finalized, so every replica closes them identically instead of relying on a leader-only sweep.
- **Core layout is replay-deterministic.** `derive_core_layout()` feeds the snapshot-persisted `Node.reserved_picks` into `CoreLayout::compute` and stores the result back, so every replica computes the same sticky picks. An unsatisfiable layout keeps the last good one (dropping it would free reserved cores under running jobs) and records `layout_error`. `Node.layout_blocked_cpus` is leader-local, stored by `record_layout_heartbeat()` only when the agent holds the expected fingerprint.
- **WAL entry size.** A `JobSubmit` is one Raft entry retained in every snapshot, so `check_submission_size()` caps it at `MAX_JOB_SPEC_SIZE`, measured with a `ByteCounter` sink to avoid a second allocation.
- **k0s phase is replicated, its clock is not.** Legacy phase transitions go through `ClusterManager::set_k0s_phase()` and a job cluster's through `set_k8s_job_cluster()`, so a mid-provision leadership change is safe. The provisioning clock, `StartTracker`, `DriftTracker`, and `Correction` state are leader-local, held per cluster in `ClusterRuntime` keyed by `ClusterKey`, and reset on leadership change.
- **Job clusters are separate replicated state.** `K8sJobClusterSet`/`K8sJobClusterRemove` upsert and drop `ClusterManager.k8s_job_clusters` (keyed by job id, written only in `apply_operation`, snapshot key `k8s_job_clusters`, also written by snapshot restore); the legacy cluster stays in `k0s`. A node belongs to a cluster by `Node.k0s_cluster_job` (`None` = legacy), so `k8s_cluster_nodes(key)` and legacy-only readers (`k8s up`/`down` role checks, drift candidates) must filter on it. Scheduler exclusion, inventory-removal protection and role metrics deliberately count every k0s role, legacy or job.
- **Each k0s cluster is reconciled on its own nodes, and a `Down` job cluster is final.** The legacy admin paths (`cluster_up`, `cluster_add_nodes`, `remove_worker`) refuse a node a job cluster holds. A job cluster's node is freed only on a confirmed stop (`StopTracker.confirmed`). Details: `docs/knowledge/execution/containers-k0s.md`.
- **A cluster job's cluster is driven by `k8s_job_lifecycle`, not by job-end hooks.** The loop reads only replicated job and record state plus live probes (its `LifecycleOps` seam), so a new leader resumes anywhere, but only after `ensure_leader` (applied state caught up; `is_leader()` alone is not enough after a restart); keep any new step idempotent and never add a job-end side effect for it. Details: `docs/knowledge/execution/containers-k0s.md`.
- **A job cluster's kubeconfig fetch and `JobInfo.k8s` are bounded.** The whole kubeconfig fetch is bounded by `KUBECONFIG_FETCH_TIMEOUT` because `fetch_admin_kubeconfig` bounds only the dial; `JobInfo.k8s` is filled by `annotate_jobs_with_clusters` outside `job_to_proto`, so it holds no lock and does no RPC. For a job key the whole join-token mint is bounded too (`bound_job_cluster_call`), so one silent control-plane agent cannot stall every cluster's reconcile, and `job_cluster_status` probes its nodes at once (`live_job_node_statuses`); the legacy calls keep their own bounds.
- **`DispatchInFlight` is an RAII guard** so a panic or early return cannot permanently exempt a node from `abort_orphaned_placements`.
- Dispatch cooldowns (`node_dispatch_cooldowns`) are leader-local and never persisted.
- `node_registration_locks` serializes (re-)registrations per node so a stale label diff cannot overwrite a fresh one.

## Leader forwarding

- Strict `GetJobs` reads (`require_authoritative`) fail closed: forwarding, quorum
  confirmation, and applied-state catch-up must succeed before `authoritative` is set.
  Ordinary reads keep their local fallback; missing-job visibility is independent
  of freshness and requires `unrestricted_visibility` plus `next_job_id`.

- Read RPCs are forwarded too, unless the request is already forwarded (prevents bounce loops).
- `Ping` is answered locally, but its `capabilities` are the leader's list intersected with this controller's, failing closed to none if no leader answers. This stops a client passing a capability check on a follower during a leader-last upgrade while the leader drops fields it does not know.
- `GetJobHistory` is answered by whichever controller the client reaches and never forwarded, so its window rule is reported on the response (`selected_by_overlap`), not as a `Ping` capability: the narrowed list would withhold it from an upgraded follower, and from every controller while no leader answers.
- The capability probe is bounded by `LEADER_CAPABILITY_PROBE_TIMEOUT_SECS` including channel acquisition: `get_leader_channel()` holds the `cached_channel` mutex across `Endpoint::connect()`, so an unbounded dial would jam every forwarded RPC. The leader `Endpoint` `connect_timeout` reuses that constant and must not exceed it.

## Config reload vs restart

- `scontrol reconfigure` swaps `ClusterManager.config`, but these are captured once and restart-only: gRPC listen address, Raft peer list, scheduler tick interval, `max_jobs_per_cycle`, JWT signing key, database pool.
- `[topology]` is rebuilt from `cluster.config()` in every `PassView::read`, so `scontrol reconfigure` updates it on the leader, unlike `interval_secs` / `max_jobs_per_cycle`.
- `[topology] file` is parsed by `load_topology_file` at startup and before `reconfigure` swaps the config, so a bad file keeps the running topology. Only the controller loads it; agents read the same `spur.conf` and must never need the file.
- A `[[nodes]]` change to spec cores or `restricted_cores_per_gpu` is rejected by `reconfigure` (`core_layout::restart_only_node_changes`) so leader and followers cannot recompute isolation unevenly before a failover.
- `admission.node_names` semantics are in `docs/knowledge/deployment/operations.md`. `reconfigure()` waits for earlier Raft writes before proposing `NodeInventoryUpdate`. Tests: `cluster/tests/node_inventory.rs`.

## Scheduler

- `schedule_with()` runs inside `catch_unwind`: a panic skips one cycle, not the loop.
- **Leadership grace periods:** the orphaned-placement sweep waits 2x `dispatch_timeout_secs`; the node health checker waits max(`heartbeat_timeout_secs`, `health_tick_secs`). `leader_since` is a watch channel so a lose-then-regain flip within one tick is detected.
- Topology has no `fabric` plugin value. A `FabricView` with block data or an `external.block_file` upgrades `tree` or `block` to `TopologyTree::from_fabric`.
- **Idle-fill quota is evaluated per team (legitimate + borrowed), not per run.** With 2+ borrowed runs in a QOS, a per-run check has each run measure against the same headroom, all read "became legitimate", and reclaim finds nothing while the team sits over its cap.
- Idle-fill candidates must have a `time_limit`: an unbounded borrowed job makes its node look busy forever through `busy_until`.
- Het, burst-buffer, and license jobs cannot idle-fill: re-running the BB gate mutates staging state, and the license contention map would let a candidate take a license an in-quota job just claimed.
- Script placement and per-node run semantics are in `docs/knowledge/execution/job-execution.md`. The dispatch back-off for a run landing on a node without `CAP_SCRIPT_PLACEMENT` uses spared retries (`take_spared_dispatch`), capped at `MAX_SPARED_DISPATCHES`.
- A `ReservedCpusHeld` launch refusal cools the node down like `ResourcesUnavailable`; when every failed node reported it, `backoff_pending_job_after_dispatch_failure(.., spare_requeue_budget: true)` holds the job without charging `max_batch_requeue`.
- **Victim search** (`VictimSearch`, `victim_order.rs`): the job-to-node credit is a ranking estimate, not a placement proof; `satisfiable_victim_set` must verify the final set by real placement. Rank invalidation must include nodes sharing a remaining job with a partly emptied node, and wide picks whose credited gain is capped when the shortfall shrinks. The tie-break hash uses fixed FNV-1a constants so it is stable across processes and toolchains. Eligibility and ranking: `docs/knowledge/scheduler/scheduling.md#victim-selection`.
- **A cluster job is never re-pended after it has started, and never forwarded.** The requeue paths (`maybe_requeue`, `hold_job_at_max_requeue`, `requeue_after_launch_failure`, admin `requeue_one_job`, `preempt_job_inner` and `signal_preemption` via `preemption_mode_for`) consult `JobSpec::may_run_again_after_start()` on the leader and end the job instead (the stepd fence rides on `preempt_job`). `federation_candidates` drops cluster jobs. Retries of a job that never ran are unchanged. The guards are proposer-side only (the `apply_operation` arms do not read the spec), so any new proposer of an operation that re-pends a started job must consult `may_run_again_after_start()`.

## Auth and trust boundaries

- **Two different `require_admin` bars.** `server.rs` requires `administers_cluster()` (Administrator only; an Operator is denied). `accounting/grpc.rs` requires `operates_jobs()` (Operator or Administrator). `record_job_start` and `record_job_end` have no role check.
- `rest_auth` inserts only `Identity`; REST `dispatch()` re-wraps the request and inserts `Identity` + `Verified`. `Verified` drives the audit `verified` column, so only code that just verified a credential may insert it.
- REST mutations call the `SlurmController` trait method via `dispatch()` so validation, forwarding, authorization, and audit are shared with gRPC. Do not reimplement them in REST handlers.
- REST submit requires a valid `Authorization: Bearer` header: REST carries no uid, so an unauthenticated submit would run as uid 0.
- REST on a non-loopback address with `plugin = "spur"` and `mode = "required"` requires `rest_api.allow_non_loopback = true`.
- Lua hooks load with `ChunkMode::Text` only: bytecode is a sandbox escape vector. Changes to non-whitelisted job fields are dropped with a warning.
- `agent_client::connect()` mints a credential per connection (not cached), assuming one RPC per connect.
- Native signing keys are `None` unless `plugin = "spur"`, and then `sign_dispatch_credential()` / `sign_step_credential()` return empty strings.
- A handler that writes its own audit row in the same transaction must call `mark_recorded_in_band()` to suppress the audit layer's duplicate.
- `ClusterKubeconfig`/`ClusterStatus` branch once on `job_id`/`cluster_name` (neither set runs the legacy code untouched); the job branch's rules are in `docs/knowledge/security/auth-model.md`.
- **Kubernetes cluster jobs (`JobSpec.k8s`) are gated in `k8s_submit.rs`.** The owner gets root on the job's nodes, so the `submit_job` handler runs `k8s_submit_grant` on the write-handling node, after the forward decision and `bind_spec_to_identity`: it applies once, and neither a forwarded request nor REST (`dispatch()`) skips it. Submit's verdict comes from `k8s_submit_permitted`; the start re-check is `evaluate_grant`, which submit also runs over the same owner evidence and the same `[auth] mode` to set `submit_grant_unverifiable`. When auth is disabled `evaluate_grant` permits any owner, so a non-root owner admitted under disabled mode is not cancelled at start; `submit_and_start_agree_for_the_same_evidence` pins the agreement. A caller must be a verified Operator/Administrator submitting as themselves; with no verified identity (`[auth] mode` permissive) the owner name is client-asserted, so the submit is refused and only `mode = "disabled"` admits it. `ClusterManager::submit_job` refuses a node count that `effective_num_nodes` would shrink, then applies `k8s_submit_ruling`. `k8s_cluster_name_lock` (leader-local, taken just before the propose) keeps one leader from starting two claims on a name; it is a `try_lock`, so a concurrent cluster-job submit is refused as `Unavailable` (retryable), not queued, because a waiter would park a runtime worker the holder's propose needs. Name uniqueness is enforced for real at apply: the `JobSubmit` handler drops a later job whose live name is taken and reports it in `ClientResponse.k8s_name_taken_by`, which `submit_job` maps to `AlreadyExists`; the leader checks are only early errors. At start `cluster_job_start_refusal` re-runs `evaluate_grant` over only the sources it can rebuild from the owner (accounting level, root/uid-0, `cluster_admins`, `operator_groups`/`admin_groups` via an NSS lookup run on `spawn_blocking`); a grant that came from the caller's credential cannot be re-read, so the handler records it at submit as `K8sJobSpec.submit_grant_unverifiable`, which only the controller sets, and treats such a grant as standing. An unreadable source defers the job, never cancels it; it cancels only when every readable source says no and the flag is unset. The feature gate keys on whether the cluster loops were started at boot (`ClusterManager::cluster_loops_started`, fixed from the startup config), not on the live config: `scontrol reconfigure` cannot start or stop a loop, so submit refuses and start cancels a cluster job on a controller that booted without them, and neither refuses one on a controller that booted with them; a running cluster job is neither released nor torn down on one that booted without. The provisioning timeout is fixed the same way (`ClusterManager::k8s_provisioning_timeout_secs`): the lifecycle loop and the start gate sent to agents must read the same value, so neither reads the live config. Every controller must boot with the same value. The `spur k8s up|down|add-nodes` handlers read the same fact.

## Pitfalls

- `accounting_block()` fails closed: before the first successful cache load, jobs naming a QOS or account are held in `Pending` (`AccountingUnavailable`).
- REST `ntasks` absent or zero defaults to one task per requested node (`rest_effective_ntasks`), not 1, so multi-node REST requests are not collapsed.
- `rest/convert.rs:node_to_json` must use `Node::socket_core_thread()` / `Node::gpu_cpus()` (shared with `node_to_proto`) so gRPC and REST cannot disagree.
- `validate_per_gpu_options()` backstops spur-cli's own per-GPU flag checks for REST/gRPC clients that bypass the CLI.
- `CompleteJobStep` from a client is cancel-or-PTY only: `cancelled: false` for a non-PTY step is `InvalidArgument`, so a client never overwrites a running step's result.
- Stepd recovery: `claim_stepd_recovery_fence()` serializes concurrent reporters so two past-grace reports cannot both fence (requeue) the same run.
- Multi-node PMIx `ReleasePmix` rollback is best-effort with its own short timeout (`RELEASE_RPC_TIMEOUT`), independent of the prepare/launch deadlines.
- Lock order: Raft apply (`apply_job_operation`) takes `jobs`, then `nodes`, then `partitions`. Code that reads `partitions` and then takes `jobs` must copy what it needs and drop the guard first (`ClusterManager::unknown_partition_topologies`), or it deadlocks against apply.
- `reconfigure_lock` is held for a whole reload, across one Raft propose per partition, on the blocking pool. Async RPC handlers must not wait on it (a waiter parks a runtime worker the reload's proposes need); `create_partition`/`update_partition` check topology names without it and rely on unknown names failing closed.

## Testing

- `server.rs` and `rest/handlers.rs` tests build a `ClusterManager` with `new()` plus direct `apply_operation()` calls (no Raft, no election timing), then drive `ControllerService` or Axum `oneshot()`. Helpers: `test_support::no_leader_service()`, `test_slurm_config()`.
- Victim search tests compare heap selection with a full re-rank after every pick and count operations on large layouts. Do not use elapsed-time limits.
