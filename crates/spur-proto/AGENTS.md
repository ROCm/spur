# AGENTS.md -- spur-proto

Generated bindings for `proto/slurm.proto` and `proto/raft_internal.proto`. The
protos live at the repo root, outside this crate, which is why `build.rs` tracks
them with explicit `cargo:rerun-if-changed`.

## Wire compatibility

- Spur is not wire-compatible with Slurm. The schema mirrors Slurm's concepts,
  but the wire is protobuf/gRPC, not Slurm's RPC protocol; Slurm compatibility
  lives only in the reimplemented CLI, REST, and FFI.
- Retire fields with `reserved` (append-only rules are in root AGENTS.md).
- Proto compat covers mixed-version CLI, agent, and controller during rolling
  upgrades. WAL/snapshot replay is a separate serde concern on spur-core types;
  a proto-safe change can still break it.
- `JobSpec.k8s` (`K8sClusterSpec`), `JobInfo.k8s` (`K8sClusterInfo`) and `GetJobsRequest.k8s_only` carry the
  Kubernetes-cluster job request. An empty `distro` means `k0s` and `control_plane` 0 means 1; `spur-core`'s
  `JobSpec::from_wire` applies both and rejects other distros.
- `cluster_job_id` on `StartClusterComponentRequest`/`StopClusterComponentRequest` is 0 for the
  legacy cluster (`spur k8s up`). `InstallK8sKubeconfig` and `LaunchJobRequest.start_gate_timeout_secs`
  (0 = agent default) belong to agents advertising `CAP_K8S_JOB_CLUSTER`; an older agent ignores
  the fields, so a controller must check the capability before relying on them.
- `ClusterKubeconfigRequest` and `ClusterStatusRequest` address a job's cluster by `job_id` or `cluster_name`
  (`job_id` wins); both unset is the legacy cluster. `JobInfo.k8s` phase, nodes and endpoint are filled by
  `spurctld` from the replicated record, empty while the cluster has none.
- An agent advertising `CAP_K8S_JOB_CLUSTER` also serves `ListK8sNodes` (on a control-plane
  node); an agent without it answers `Unimplemented`, which a controller must treat as "no node
  Ready". `GetClusterComponentStatusResponse.kubernetes_node_name` is the name the node's kubelet
  registers under; empty from an older agent, and the controller then falls back to the Spur name.
- `GetClusterComponentStatusResponse.cluster_job_id` is the job the agent's component belongs to (0 =
  none); `GetKubeconfigRequest.cluster_job_id` and `CreateK0sJoinTokenRequest.cluster_job_id` name the job
  the caller expects (0 = no check). An agent that predates them reports 0 and ignores them, but it does not
  advertise `CAP_K8S_JOB_CLUSTER`, so no cluster job is started on it.
- A cluster-job refusal (stopped job, another job's component) is `FailedPrecondition`, which
  `controller_rpc_retryable()` must keep non-retryable.

## Capability negotiation

- `GetJobsRequest.require_authoritative` requests a quorum-confirmed leader read.
  `GetJobsResponse.authoritative`, `unrestricted_visibility`, and `next_job_id`
  default to false/0, so older peers never establish authority for orphan cleanup.

- `PingResponse.capabilities` lists optional controller behaviours by name
  (e.g. `"step-resources"`) so a client can refuse a request an older
  controller would silently weaken, instead of running with less isolation
  than asked for.
- Append new capability strings; never repurpose one already shipped.
- A behaviour of an RPC that is never forwarded is reported on its response
  instead, as `GetJobHistoryResponse.selected_by_overlap` is; the reason is in
  the "Leader forwarding" section of `crates/spurctld/AGENTS.md`.

## gRPC size limits

- Limits are asymmetric: inbound requests capped at `MAX_GRPC_REQUEST_SIZE`
  (sized to the 4 MiB `JobSpec` cap plus framing), outbound responses up to
  `MAX_GRPC_MESSAGE_SIZE` (`GetJobs`/`GetNodes` on large clusters exceed
  tonic's 4 MiB default).
- Build clients and servers through the helpers in `lib.rs`
  (`controller_client`, `controller_server`, `agent_server`,
  `accounting_client`, `accounting_server`), which wire both limits. There is
  no agent-client helper: every `SlurmAgentClient` caller (spurctld
  `agent_client.rs`, spur-cli `interactive.rs`) must set both limits explicitly.

## Retry policy

- `controller_rpc_retryable()` retries only transient/transport codes (Raft
  leader bounces, client timeouts). Spec rejections (`InvalidArgument`,
  `PermissionDenied`, `NotFound`, `FailedPrecondition`) must stay
  non-retryable or they repeat forever.

## Launch refusal trailer

- A `ResourceExhausted` launch refusal over GPU reserved CPUs held under an
  older layout is marked with metadata `LAUNCH_REFUSAL_HEADER` =
  `REFUSAL_RESERVED_CPUS_HELD`; test it with `is_reserved_cpus_held_refusal()`.
- It is a trailer, not a `LaunchFailureKind` variant, so an older controller
  keeps its plain `ResourceExhausted` path (node cooldown).
- A cluster-job start refused because the allocation cannot hold the role is a `FailedPrecondition`
  marked `REFUSAL_ALLOCATION_TOO_SMALL` (`allocation_too_small`, `is_allocation_too_small`); the
  controller records it on the node and the job lifecycle fails a job whose script is still held on
  it. Without the marker the start is retried like any failure.

## Build quirks

- `cargo-shear` cannot see generated code in `OUT_DIR`, so `prost-types` and
  `tonic-prost` are in `[package.metadata.cargo-shear] ignored`. Do not remove
  them as "unused".
