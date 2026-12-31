# AGENTS.md -- spur-cli

Single `spur` multi-call binary dispatching on argv[0], so Slurm-named
symlinks (`sbatch`, `squeue`, ...) and native `spur <command>` share one parser
and one gRPC path. The `--version` split and Slurm behavioral differences
(`-h` is `--noheader`, `--noconvert` no-op, `--gres` last-wins, exit codes)
live in `docs/knowledge/common/slurm-compatibility.md`; the symlink mapping is
in `docs/user-guide/slurm-compatibility.rst`.
Auth plugin mechanics live in `docs/knowledge/security/auth-model.md`; the client that attaches the
credential, and the client config it reads, are in `crates/spur-client`.
Kind-dependent decisions follow the launch-kind rule in
`docs/knowledge/execution/job-execution.md` ("Launch kind").

## Invariants

- Native dispatch rewrites argv so each subcommand sees its own name as
  `args[0]` (each calls `try_parse_from(args)`), and sets `SPUR_ARGV0_OVERRIDE`.
  `spur show ...` injects the implicit `show` so it maps to `scontrol show`.
- `load_controller_addr_from_config()` runs once in `main()` and exports
  `SPUR_CONTROLLER_ADDR`, so subcommands only see the config-file address
  through clap's `env` attribute. Priority: `--controller` > env >
  `[controller] hosts` > localhost default.
- An option that sbatch, salloc and srun share is defined once, in a group of `job_opts.rs`,
  and so is what it says about the job (the group's `apply`); only `--controller` is apart.
  A command that needs another default or help text changes it with `mut_arg`.
- `testdata/*.flags` pins every option of the three and what a repeat does,
  `testdata/*.specs` the job they send for a range of command lines, and `testdata/*.env`
  what each of their variables changes about it. A change to any needs the `bless` command that
  the failing test prints; a new option also needs a command line in `spec_inventory.rs`, and
  its variables a value in `sample` there. Those command lines also check `merge_directives`,
  which lists sbatch's options by hand.
- `testdata/runs.txt` pins how whole runs of sbatch --wait, salloc and srun wait and end: what
  they print, what they ask of the controller, and their exit status (`run_inventory.rs`).
  Each is a process of its own, since these commands end in `process::exit`.
- A command that waits for a job or holds an allocation looks at it, keeps it alive and ends it
  through `job_runtime::ask`. A connection does not outlive its controller: after a restart,
  native auth refuses the credentials that were minted for the old one, so a plain client would
  never recover. Waits go through `job_runtime`, which also believes that a job ended other than
  COMPLETED, or that the controller does not know it, only when it sees it twice. Which errors
  are worth asking again is `spur_proto::controller_rpc_retryable`'s choice, and
  `Unauthenticated` besides, for a credential service that restarts.
- A command that has a job or a step to give back must not die on the way there: import
  `interrupt::eprintln` (the standard one panics when the terminal is gone), and record an open
  step in `OpenStep`, inside `or_give_up_step`.
- `-c` is sent as 0 when unset so a partition's or `[scheduler]`'s
  `def_cpu_per_gpu` can size the job.
- `ResourceOpts::settle_conflicts` applies Slurm's option-source rule
  (`opt_source::surviving`) to `--cpus-per-gpu` vs `-c` and to the `--mem*` forms: two
  explicit sources (or two env sources) is an error, explicit beats env silently. Per-GPU options
  without a GPU request are rejected client-side.
- `opt_source::Sources` records where each option of sbatch, salloc and srun came from. Set
  one from the environment only through the `env_defaults.rs` `apply_*` helpers, or from a
  directive after `Sources::offer`, so that a stronger source keeps it and the conflict
  rule above sees the right one. `--switches` is resolved apart (`switches::resolve`),
  because its count and its wait can come from different sources.
- The `--k8s*` flags (`k8s_job_opts.rs`, shared by sbatch and salloc) are validated once by
  `K8sJobArgs::resolve` before any RPC, and `K8sJobArgs::spec` fails rather than submit
  unresolved flags as an ordinary job. A controller that predates cluster jobs would run
  `--k8s` as an ordinary job, so `require_k8s_job_capability` must run before the submit RPC
  and before `spur k8s status|kubeconfig` addresses a job's cluster (an old controller ignores
  the job fields and answers for the `spur k8s up` cluster).
  A bare `status`/`kubeconfig` skips the check and makes no extra RPC.
- `sbatch --k8s` picks its body in `choose_body_source` order: `--wrap`, then a script file,
  then piped stdin, then, with no script on a terminal, the built-in `WAIT_SCRIPT`; empty
  stdin also becomes the wait script. `#SBATCH --k8s*` directives are read only from a script
  file, never from stdin. `--k8s` takes its value only as `--k8s=k0s` (`require_equals`) so that
  `--k8s job.sh` does not swallow the script; the consequence is that `--k8s k0s` reads `k0s`
  as the script.

- `squeue` appends the cluster columns to its default and `--long` layouts only when a listed
  job is a cluster job and `-h` is not set (scripts parse the last field); explicit `-o`/`-O` and
  `--start` are never extended. The layout is
  chosen after the fetch (`QueryPlan::fields_for`) from formats parsed before it, so format
  errors still surface before any network I/O. The cluster specs are non-letter chars (every
  letter is a Slurm specifier), so `-S` rejects them. `--k8s` calls
  `capability::require_k8s_job_capability` before `get_jobs`: an old controller drops
  `k8s_only` and would list every job, so `prepare_jobs` also filters client-side. A plain
  `squeue` makes no extra RPC.

## Environment variable precedence

General CLI > env > defaults ordering is in
`docs/knowledge/common/slurm-compatibility.md`. Crate-specific rules:

- `input_env.rs` has one table per command: the variables it reads for each option, strongest
  first. A row for a new option has to be filled in for all three.
- sbatch and salloc never read a variable that Spur writes into jobs
  (`spur_env::is_written_by_spur`), such as `SPUR_JOB_NAME`, `SPUR_NODELIST` or
  `SPUR_CPUS_PER_GPU`: a job submitted from inside another would inherit that job's
  placement or size. `sbatch_and_salloc_never_read_what_a_job_carries` checks it.
- srun does read them, and their `SLURM_*` twins, because a step takes the shape of its
  allocation. `--export`: `SPUR_EXPORT_ENV` > `SRUN_EXPORT_ENV` > `SLURM_EXPORT_ENV`.

## Pitfalls

- srun step mode: a `ResourceExhausted` from the agent (step share does not fit
  beside other typed steps) is retried via `BusyStepWait` with Slurm's "step
  creation temporarily disabled" message, not surfaced as failure, unless
  `--immediate` runs out. Ctrl-C during the wait ends the step `CANCELLED`
  instead of launching it.
- `--container-readonly` is rejected at submission because the runtime does
  not enforce it; accepting it would give a false sense of isolation. The
  controller refuses it too (`job_validate::SpecError::ReadOnlyContainer`).
- Older-controller compat: `scontrol show node` omits
  `Sockets=/CoresPerSocket=/ThreadsPerCore=` (`node_cpu_line`), GPU
  `ReservedCPUs=/AffinityCPUs=`, and `Capabilities=` when the controller sent
  nothing, never printing `0` or empty. `sinfo %z` renders `N/A` for missing
  topology and for grouped rows that disagree.
- Each format-driven command keeps a `header_map` and a `resolve_field`; a
  letter/name registered in one needs the other (tests assert every header
  has a render arm).

- Once a command has caught a signal, the signal's default action never comes back, so a
  dropped `interrupt::Signals` leaves a process that ignores SIGTERM. Keep a `CancelsJob` for
  as long as the command lives, and do what follows a step, such as the srun epilog, inside
  `or_give_up_step`.

## Security

- `privilege.rs` (root or `sudo`/`wheel` for reservations) is a UX check only;
  enforcement is server-side.
- Without a credential (auth disabled or permissive), the server trusts the
  client-supplied user, so `user="root"` passes reservation checks.
  Reservation authz is a security boundary only under `required` mode.

## Testing

- Tests mutating `SPUR_*`/`SBATCH_*`/`SLURM_*` env must use
  `#[serial(env_injection)]` plus `EnvGuard`. A test that only reads them
  through `env_defaults` cannot see another test's values: in test builds each
  read takes `ENV_LOCK`, which an `EnvGuard` holds for its whole test.
- Run `spur-cli`'s suite on its own, not combined with other crates in one
  `cargo test`: several srun PTY tests hang alongside other crates' binaries.
