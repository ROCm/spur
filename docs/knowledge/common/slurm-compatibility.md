# Slurm Compatibility Surface

Maintainer notes on the Slurm-compatible CLI, REST, and FFI surfaces: compat
hazards and deliberate deviations not obvious from the code. User-facing
differences and limitations live in `docs/migration-from-slurm.rst`; the
command map lives in `docs/user-guide/slurm-compatibility.rst`. Keep them there,
not here.

## CLI

- `--version` is split by invocation name: the Slurm symlinks matched in
  `main()` (`sbatch`, `srun`, `squeue`, ...) print `slurm_version_string()`;
  other symlinks and native `spur` print `version_string()`. Tools parsing
  `--version` see different strings depending on argv[0].
- `-h` is `--noheader` on `squeue`/`sinfo` (Slurm convention), so clap's auto
  help flag is disabled and `--help` is re-added long-only.
- `--noconvert` is accepted on `squeue`, `sinfo`, `sacct`, `sstat`, `sshare`,
  and `sreport` but is a no-op. `sacct -X`/`--allocations` is also a no-op
  (history has one row per job, no step rows).
- `sacct -a`/`--allusers` is accepted. The default already shows every job the
  caller may read, so `-a` only matters against `-u`; the last of `-a`/`-u`
  wins, as in Slurm.
- `sacct -S`/`-E` select jobs active at any point in the window
  (`push_active_in_window`), as in Slurm. `-S` later than `-E` is an error, as
  in Slurm, because the overlap rule would return the jobs spanning the gap:
  `ensure_window_in_order` words it for `sacct`, and the controller's
  `history_window` refuses it for every other client. A client that clips rows
  to the window must check `selected_by_overlap` on the response, which a
  controller that still selects by start time leaves unset.
- `sacct --format` fails on a name Slurm does not know either
  (`parse_named_format_strict`), but a Slurm field Spur lacks
  (`SLURM_ONLY_FORMAT_FIELDS`) prints `N/A`, so Slurm scripts keep their column
  positions. `sacctmgr` still uses the lenient parser, which drops unknown names.
- The last of a repeated option wins in sbatch, salloc and srun, as in Slurm
  (`args_override_self`). `--licenses`, `--container-mounts` and `--container-env` add
  up instead. `--gres` is not cumulative: commas within one value expand, and a second
  `--gres` replaces the first (`overrides_with`).
- Only one GPU request form may be set: `--gpus`, `--gpus-per-node`,
  `--gpus-per-task`, or a `gpu:` entry in `--gres` (`gpu_request::check_single_form`, which
  a client runs before it submits and the controller again). A form that was typed or is in
  the script first drops the environment's (`ResourceOpts::settle_gpus`), as for the
  memory and CPU forms. Slurm accepts several at once.
- Exit codes match Slurm: completed propagates the job's code, failed is
  `max(code, 1)`, cancelled/timeout/node-fail/deadline are 1
  (`terminal_exit_code` in `sbatch`).

## Environment

- Precedence. `sbatch`: CLI > env (`SPUR_*` then `SBATCH_*`) > `#SBATCH`
  directives > defaults. `srun`: CLI > env (`SPUR_*` then `SLURM_*`) >
  defaults. `opt_source::Source` holds that order. The variables each command reads are
  in `spur-cli/src/input_env.rs`; what they must not read is in `crates/spur-cli/AGENTS.md`.
- Job environment twins: `SpurEnv::set_with_slurm_twin` adds a `SLURM_*` copy,
  but variables set with plain `SpurEnv::set` have none (e.g.
  `SPUR_TASK_OFFSET`, `SPUR_JOB_GPUS`, `SPUR_NODE_RANK`, `SPUR_PEER_NODES`,
  `SPUR_TARGET_NODE`, `SPUR_BURST_BUFFER`). Not every `SPUR_*` variable has a
  `SLURM_*` twin.
- `WRITTEN_BY_SPUR` (`spur_env.rs`) lists the variables Spur writes into jobs and hooks;
  `crates/spur-cli/AGENTS.md` says why. `SpurEnv` asserts it in debug builds. Code that
  writes without `SpurEnv` has to add its names by hand: `srun_dispatch_environment`,
  `apply_k8s_job_env`, `apply_nic_env`, and the hooks and containers of `spurd`.
- Credential variables are stripped from the job environment
  (`SpurEnv::into_map`).

## Output semantics

- `scontrol show job` `ReqTRES` omits Slurm's `billing=` component
  (`requested_tres`), even though `[scheduler] tres_billing_weights` exists for
  fair-share.
- Fair-share factor is capped at 10 (1.0 = exactly fair), not Slurm's 0-1
  (0.5 = exactly fair); user ranking is the same. The cap is duplicated across
  crates; see `docs/knowledge/scheduler/scheduling.md` ("Pass structure and
  ordering").

## REST API

Served in-process by `spurctld` (no `slurmrestd`) and exposes only a subset of
`slurmrestd` (jobs, nodes, partitions). `rest_auth` applies the same
`BearerAuth` policy as gRPC: Permissive mode lets anonymous callers through.
REST-specific invariants are in `crates/spurctld/AGENTS.md`.

## FFI (`spur-ffi`)

- `libspur_compat.so` exports `extern "C"` functions named after a subset of
  libslurm's API, forwarding each call over gRPC to `spurctld`. Only that subset
  is implemented; the rest of libslurm is absent.
- Not ABI-compatible with libslurm: function names match, struct layouts are
  Spur-specific. Pitfalls and memory ownership are in `crates/spur-ffi/AGENTS.md`.
- `slurm_init_job_desc_msg` does not zero the descriptor; it applies
  `SlurmJobDescMsg::default()` (`min_nodes`/`max_nodes` 1, `cpus_per_task` 1,
  `num_tasks = NO_VAL` for one task per node).
- `slurm_submit_batch_job` sends every descriptor field except `max_nodes`, since Spur has
  no node ranges. In a numeric field, 0, `NO_VAL` and `INFINITE` (slurm.h's values) all mean
  not set, and in `cpus_per_task`, 16 bits wide there, so do `NO_VAL16` and `INFINITE16`. So
  `priority = 0` does not hold the job as it does in Slurm, and an `INFINITE` time limit
  takes the partition's default, as `--time=UNLIMITED` does.
- It builds the job through `JobRequest` (`../execution/job-execution.md`, "Launch kind"). A
  request the shared rules refuse returns -1 without a call to the controller.
- The controller address is `SLURM_CONTROLLER_ADDR`, else the CLI's (`SPUR_CONTROLLER_ADDR`,
  then `[controller] hosts`), else `http://localhost:6817`. Only a controller that one of these
  names gets the user's credential: on an assumed localhost, any local user may be listening. A
  config that sets no `hosts` names none, although it loads as localhost.
- Calls authenticate as the user running the process, through the same client as the CLI
  (`spur_client::auth::connect`): a credential minted on the host under `plugin = "spur"`,
  else the user's JWT. Requests also name that user, which is what a controller goes by when a
  call has no credential.
- A function that fails returns -1 and sets `slurm_get_errno` for its thread, to a code of
  `ERROR_STRINGS` rather than of Slurm. -8 means no definite answer, so the job of a failed
  submission may exist. That covers `Internal` too, which `SubmitJob` answers when a Raft write
  outlives `PROPOSE_TIMEOUT` and may yet apply.
- To use it in place of libslurm, symlink `libslurm.so` to `libspur_compat.so`
  or relink the consumer; `LD_LIBRARY_PATH` alone does not make `-lslurm`
  resolve to the compat library.
