# AGENTS.md -- spur-core

Shared types for every other crate. General WAL schema rules are in root
`AGENTS.md` (Breaking Changes) and
[raft.md](../../docs/knowledge/consensus/raft.md#breaking-change-sensitivity).

## Persisted state

- Every new field on a type reachable from `WalOperation` or the Raft snapshot (`Job`, `Node`, `JobSpec`, `ResourceSet`, `ResourceAllocations`, `Device`, `Partition`, `Reservation`, and everything they embed) must deserialize when absent: `#[serde(default)]` or a plain `Option<T>`. An `Option` with `deserialize_with` still needs `default`. This is the most common review finding.
- `ResourceSet` serde still writes the deprecated GPU-only `gpus` list next to `devices` (and reads it from older entries) for one release, so older controllers keep replaying. The legacy shapes live in `device.rs` (`legacy_gpu_serde`); do not drop them before that release window closes.
- Frozen-payload tests guard this (`job_submit_v0_5_1_payload_still_deserializes` in `wal.rs`, `a_node_snapshot_without_k0s_last_error_still_deserializes` in `node.rs`). A failure means the field needs a default, not a regenerated fixture.
- Never rename or remove a variant of `WalOperation`, `JobState`, `PendingReason`, `NodeState`, or any type nested in them: the variant name is the JSON discriminant. `grp_wall_reason_has_a_frozen_wire_name` pins a `PendingReason` wire name; add one for any new variant with a non-obvious name. Removing a `JobState` variant also breaks `job_state_proto_discriminants_match_core`.
- `PendingReason` display strings are byte-exact Slurm output (scraped by monitoring tools). Add a new variant together with its enforcement logic, never ahead of it, so dead variants do not accrete in the snapshot contract.
- Ops that date something a user reads back carry `at`, stamped by the proposing leader in `stamp_occurred_at()`. Followers and replays use it, never their own clock. Its exhaustive match makes a new dateable variant that omits `at` a compile error.
- `#[serde(skip)]` fields are leader-local or per-pass and must stay unpersisted: `Job::preferred_nodes`, `Job::last_sched_eval` (replicating it would be a Raft write storm), `Job::switch_wait_since` (stamped every pass for the same reason), `Node::layout_blocked_cpus` (from heartbeats).
- `Node::reserved_picks` is snapshot-persisted because `core_layout` is not, so every replica and replay recomputes sticky per-GPU picks from the same history.
- `truncate_step_name()` must be applied before proposing, never in apply/restore.
- `JobSpec.time_limit` is between zero and `MAX_TIME_LIMIT` (`time_limit.rs`), so code may add it to a date; one far outside that range overflows `chrono`, which panics. `check_time_limit` refuses it in a submitted spec (through `job_validate`) and in `update_job`, `take_time_limit_minutes` refuses it from a `job_submit` hook, `apply_default_time_limit` and `submit_health_job` shorten a configured one, and deserializing brings one an older controller stored into range. Any new way to set a limit needs the same bound.
- Read a limit that a user wrote with `time_limit::parse_requested`, or with `config::parse_time_limit` if it has a format of its own. `parse_time_minutes` and `parse_time_seconds` return `None` both for "no limit" and for text they cannot read, so on their own a typo runs the job without its limit.

## Job state pitfalls

- `Preempted` is not terminal. It finalizes a run and returns to Pending (requeue) or goes through Completing (cancel). Code checking `is_terminal()` misses it; `is_finalized()` covers terminal plus `Preempted` and `Requeued`.
- `JobSpec::may_run_again_after_start()` is false for a Kubernetes cluster job: agents refuse a second k0s start for an id they stopped and a `Down` cluster record is final, so every path that would re-pend a started job consults it.
- `Running -> Requeued` is not a `transition()` edge. Admin requeue goes through `requeue_to_pending()`, kept off the general state machine so nothing else can resurrect a finished run.
- WAL apply uses `apply_transition()` (same-state move is `NoOp` for replay); live paths use `transition()`.
- Use `occupies_resources()` for quota/occupancy checks, not `state == Running`. A Pending job with a reserved placement also occupies capacity.
- `begin_time` holds serve three purposes: user `--begin`, preemption requeue cool-off, and launch-failure backoff. Know which one you are clearing.
- `run_attempt` is a per-dispatch epoch that stops stale completion reports from discharging a requeued job's new run. WAL ops that interact with a run should carry and gate on it. Not all do: `JobComplete`, `JobStepComplete`, `JobLaunchFailureDetail`, `JobCancelSignaled`, `JobSuspend`, `JobResume`, `JobUserRequeue`, and `JobEvict` do not. `JobTimeLimitSignaled` is legacy (no live proposer); the live path `JobTimeLimitExpired` carries it.
- "Reported" and "charged" differ on a per-node run. `allocated_nodes` is the whole allocation until the run resets; a node that reported may already be handed back. To ask whether the job occupies a node now, use `is_held_on` / `held_node_names` (charged, includes `retained_nodes`), not `allocated_nodes`. `still_runs_on` / `running_nodes` (not yet reported) and `released_nodes` (slice returned) exclude retained nodes. `clear_node_reports` clears `retained_nodes` with `node_completions`, so free their slices first.
- `reported_outcome()` is the single source of a run's state, exit code, and signal: `first_failed_node` if set, else the first allocated node. Both the last report and the completing timeout's force-finish use it. Once `first_failed_node` is recorded only its OOM counts; without one any node's OOM counts, as older controllers apply it, so replayed logs agree.
- `Job::script_placement()` falls back to the `auto` text scan when `resolved_placement` is unset (a run dispatched before placements were recorded), matching what agents without the `script-placement` capability do. `Job::clear_placement` clears it with the rest of the placement.
- `K8sJobClusterSet` / `K8sJobClusterRemove` / `JobFailIfRunning` are appended `WalOperation` variants and `NodeK0sAssign.cluster_job` is `#[serde(default)]`: entries and snapshots written before them replay with no job clusters and `Node.k0s_cluster_job == None`. `k0s_ops_without_a_cluster_job_field_apply` and `snapshot_without_job_clusters_restores_empty` (`spurctld`) pin the old JSON.
- `JobSpec.k8s` (`K8sJobSpec`) marks a job as a Kubernetes cluster. `K8sJobSpec::validate(num_nodes)` is the one rule set (DNS-label name, control planes 1/3/5, not above the node count); callers must invoke it at submit, the type does not enforce it on deserialize. `K8sJobSpec.submit_grant_unverifiable` is `#[serde(default)]`, has no wire field, and is set only by the controller's submit handler.
- `JobSpec.origin` is `None` when the submitter did not say, or when the controller that stored the job predates the field. Never read that as a client's job: an operator that is not upgraded yet sends no origin, and its SpurJobs would lose the nodes they run on.

## Wire form (`job_wire.rs`)

- `JobSpec::from_wire` and `to_wire` are the only conversions between the core and the proto spec. A new field needs both: the round-trip fixture is a full literal, so it does not compile without the field, and `the_round_trip_fixture_sets_every_field_the_wire_carries` fails if it is left at its default. Write a new flag into `each_flag_is_sent_and_read_as_itself` too: the fixture sets every flag, so it cannot tell two apart.
- An agent launches `to_agent_wire`, not `to_wire`. When a field means something else on a node (the allocated nodelist, this node's GPUs, the resolved `cpus_per_task`) or must not reach it (`k8s`), override it there. A federation peer gets `to_peer_wire`: it treats the job as a new submission, refuses `cpus_per_task` beside `cpus_per_gpu`, which every job sized per GPU is stored with, and has no SpurJob for it, so the job goes out as a client's. Other values this controller filled in, such as the partition and the time limit, still reach a peer as if the user had set them.
- `to_wire` keeps `license:` entries in `gres`, in the order given, and leaves `licenses` empty. Only clients fill `licenses`, and `from_wire` appends those to `gres`.
- The wire has no "not given" for a plain scalar, so its default stands for one. `cpus_per_task` 0 decodes as 1 with `cpus_per_task_unset`; `submit_job` clears that flag once `def_cpu_per_gpu` has been applied, so no stored spec has it.

## Launch kind

- `LaunchFlags` reads a `LaunchKind` from both the core and the proto `JobSpec`, because the controller holds the stored spec while an agent sees only the spec it was dispatched. Both `From` impls must read every flag that changes how a job launches, so equivalent specs get the same kind; `a_proto_spec_classifies_like_the_spec_it_is_stored_as` checks this for every combination of the flags they read. A dispatched spec is not always equivalent to the stored one: srun's fallback dispatch clears `srun_job`, so the spec it sends classifies as `Batch`.
- A new decision by kind or cluster request (a `LaunchKind` method, or one on `Job` or `JobSpec`) gets a row in `launch_contract.rs`; `decisions_made_in_spur_core_agree_with_the_contract` checks the ones spur-core makes itself. The cross-crate rule is in `docs/knowledge/execution/job-execution.md` ("Launch kind").
- `node_eligibility.rs` is the scheduler's one rule for which nodes cannot run a job. Who relies on it is in [scheduling.md](../../docs/knowledge/scheduler/scheduling.md#node-matching).
- `SubmitJob` rejects a spec with contradictory launch flags (`LaunchFlags::contradiction()`). It applies to submitted specs only, since srun's fallback dispatch sends `pty` without `srun_job`. A controller without the check (an older release, including an older leader mid-upgrade) can still store such specs, so `kind()` must keep classifying every combination; it lets srun win over salloc for a spec with both, as dispatch and completion have always treated one. Every decision then follows that kind, with no special case for such a spec; spurctld tests pin its answers.

## Node state pitfalls

- `Draining -> Drain` is driven by `update_state_from_alloc()` when the last allocation is released, not by `NodeState::transition()`. `update_state_from_alloc()` leaves admin hold states untouched except `Draining -> Drain`.
- `admin_locked` blocks `HeartbeatRecovered` auto-recovery on a node an operator explicitly drained.

## Resources and core layout

- Device allocation keys on `stable_id`, never the positional `Device.index` (see [gpu-discovery.md](../../docs/knowledge/devices/gpu-discovery.md)). Comparing positions across allocation boundaries double-books devices after a mid-set removal.
- A gres a node reports devices for is allocated by id (`allocates_by_id`); any other gres draws on the countable `generic` pool. In `ResourceSet::holds`, a count-only `{device_id: 0}` hold from builds before NICs were reported by id counts as anonymous; the GPU unknown-id rule is in [gpu-discovery.md](../../docs/knowledge/devices/gpu-discovery.md#5-repartition-and-renumbering-safety).
- Which devices can be fabric block members is decided only by `fabric::takes_part` (GPUs). `FabricView::from_nodes`, `has_native_fabric`, the block file, and spurd's fabric-loss markers read devices through `fabric_devices`; widening it changes all of them at once. Fabric bindings and the backfill same-fabric filter stay GPU-scoped and skip non-GPU members; `rename_gpus` and spurd's `refresh_bound_fabric` match binding members by `stable_id` alone. Widening `takes_part` must also revisit `block_file::declared_endpoint` (keyed by node and `stable_id`), the `StableId=`-only `topology show` lines, and the `node_has_no_gpus` issue code. Agents built before `gres_name` existed read every key as a GPU, so binding a non-GPU member needs an agent capability first.
- `FabricDeviceKey` omits `gres_name` when it is `gpu` (JSON, and an empty proto field 3), so GPU keys keep the bytes older controllers wrote to Raft entries and manifests. Never serialize it unconditionally.
- At most one GPU request form (total, per-node, per-task) may be set; a `gpu:` entry in `gres` counts as implicit per-node (`resolve_gpu_demand()`).
- `CoreLayout::compute()` keeps a GPU's previous `reserved_picks` while still valid; if that sticky fill cannot fit every GPU, all GPUs are re-picked fresh.
- `CoreLayout::fingerprint()` is a wire value the agent compares against its held layout, so its encoding must stay stable across builds. `0` means "no layout held" and must never be produced by a layout.
- `restart_only_node_changes()` makes live `reconfigure` reject `[[nodes]]` changes that alter a layout (spec cores, `restricted_cores_per_gpu`): applied live, leader and followers would differ until each recomputed, so isolation could change on failover. Such changes need a full controller restart.

## Task wrappers (`task_launch.rs`)

- A step's task is a generated bash wrapper when it has several ranks on a node, labelled
  output, or PMIx (`build_multi_task_wrapper`, `build_multi_task_pmix_wrapper`,
  `build_single_task_wrapper`). The supervisor signals only the wrapper (routing in
  `crates/spurd/AGENTS.md`), so the wrapper forwards TERM, INT, HUP, QUIT, USR1 and USR2 to
  every rank itself.
- Forwarding: received signals go into a log and each rank keeps a cursor into it, so a rank
  gets each receipt once, including a rank started after it. The signal path forks nothing: a
  job at its process limit must still be able to signal. A pass skips a rank that is no
  longer a child of the wrapper (read from `/proc`) and counts it as fully signalled; bash
  reaps at any moment, so this narrows the recycled-pid window without closing it, and
  without a usable `/proc` every recorded rank is signalled. A signal arriving as a rank
  starts can end that rank or be lost. A rank program without an INT or QUIT handler ends on
  the forwarded signal; a rank that is a shell script waiting on a foreground command is
  not ended by either while that command runs.
- Each label filter is `sed -u`, so labelled lines reach the output as they are produced and
  survive a SIGKILL of the step.
- The wrapper waits for every rank, drains the label filters, and exits with the highest
  rank status (`128+N` for a rank killed by signal N).
- An unlabelled single rank and the `mpirun` driver `exec` their program, unless the wrapper
  is PID 1 of its namespace (`exec_or_forward`): an exec'd PID 1 drops unhandled signals, so
  the wrapper stays and forwards. A plain single-task step with no label or MPI has no wrapper.

## Config

- `NamedTopology::enforced` is true only for topologies from `[topology] file` (`TopologyFile`). The legacy `[topology]` keys build an unenforced `default` whose locality stays a hint, so clusters that never set `file` keep their placement.

- `preempt_victim_order` is reloaded live by `scontrol reconfigure`, including when cleared. Ranking semantics: [victim selection](../../docs/knowledge/scheduler/scheduling.md#victim-selection).
- `AuthConfig::resolved_jwt_key()` is resolved once at controller startup and is not re-read by `reconfigure`.
- `is_valid_cidr` / `cidrs_overlap` are IPv4-only because the k0s provisioning paths are all `Ipv4Addr`; an IPv6 CIDR would pass validation and fail at runtime.

## Security

- `bind_job_spec()` overwrites spec `user`/`uid`/`gid` and `origin` from the verified identity; never trust client-sent values.
- Exceeding a QOS submit-count limit in `check_qos_submit_limits()` denies at submit regardless of `DenyOnLimit`, because admitting the job would itself increment the counted quantity.
- Hook scripts (`run_hook()`) must be absolute paths and are ownership/permission-checked via fstat on the open handle, closing the check-then-exec race.
- The job_submit hook may only modify whitelisted fields (`SUBMIT_HOOK_WHITELIST`). Identity and resource-count fields are absent by construction so a hook cannot forge them.
