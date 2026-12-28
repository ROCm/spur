# AGENTS.md -- spur-ffi

C FFI shim (`libspur_compat.so`) exporting Slurm-named `extern "C"` functions
that forward to `spurctld` over gRPC. The FFI contract and the controller
address are in `docs/knowledge/common/slurm-compatibility.md`.

## Pitfalls

- Not ABI-compatible with libslurm, despite the `types.rs` module doc
  ("matching Slurm's ABI layout"). Function names match; struct layouts are simplified and
  Spur-specific.
- The `*Msg` containers (`SlurmJobInfoMsg`, `SlurmNodeInfoMsg`,
  `SlurmPartInfoMsg`) lack `#[repr(C)]`; only the leaf record structs have it.
- Exported functions omit `unsafe` to match Slurm's C calling convention, not
  because they are safe (hence `#[allow(clippy::not_unsafe_ptr_arg_deref)]`).
  They null-check pointers but cannot detect dangling, misaligned, or
  undersized ones. Not a security boundary.
- `job_request` is the only place a descriptor becomes a job spec, and `given` decides what
  "not set" means for every numeric field in it. Read a new field through `given`, or a caller's
  `NO_VAL` goes out as a request for four billion of something.

## Memory ownership

- Strings handed to C come from `string_to_c_str` (`CString::into_raw`) and
  must be reclaimed by `free_c_str` (`CString::from_raw`).
- The `_job_storage` / `_node_storage` / `_part_storage` Vecs own the records
  that the C-visible `*_array` pointer aliases; they must stay alive while
  that pointer is in use.
- `slurm_free_job_info_msg` is the only free function.

## Conventions

- Return 0 on success, and on error `fail(code)`: -1 (Slurm convention), with the reason kept for
  `slurm_get_errno`. `errnum` picks the code of a call that failed. It must not make a refusal of
  one that the controller may have carried out, or a program submits the same job twice. Add a new
  function to `every_function_that_fails_says_why`.
- All RPC-issuing calls run on one lazily initialized tokio runtime (`runtime()`, `OnceLock`)
  shared across FFI calls. The C thread waits for them outside it (`within`), since a blocking mint
  can stall the runtime's own timers.
- Reach the controller through `call()`, which finds it, attaches the caller's credential and
  enforces `CALL_DEADLINE`, never through `spur_client` directly. Add the new call to
  `every_call_carries_the_callers_credential`.
- Name the user in every request that acts for one, such as submit and cancel (`Caller`). The
  controller takes a cancel with neither a credential nor a name for one of the cluster's daemons,
  which may cancel any job. The user in a query such as `GetJobs` is a filter, so leave it empty.
