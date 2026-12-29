// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::response::Json;
use axum::Extension;
use spur_core::job_request::{JobRequest, Memory, Sizing, Work};
use spur_core::time_limit::{parse_requested, whole_minutes};

use super::convert::{job_to_json, node_to_json, parse_states_query, partition_to_json};
use super::types::*;
use super::RestState;
use crate::server::job_read_scope;

pub async fn ping(
    State(state): State<Arc<RestState>>,
) -> Result<Json<ApiResponse<PingData>>, RestError> {
    let hostname = hostname::get()
        .map(|h| h.to_string_lossy().to_string())
        .unwrap_or_else(|_| "unknown".into());

    Ok(ApiResponse::ok(PingData {
        ping: vec![PingInfo {
            hostname,
            pinged: "UP".into(),
            latency: 0,
            mode: if state.raft.is_leader() {
                "primary"
            } else {
                "replica"
            }
            .into(),
        }],
    }))
}

pub async fn get_jobs(
    State(state): State<Arc<RestState>>,
    Query(query): Query<JobsQuery>,
    identity: Option<Extension<spur_core::auth::Identity>>,
) -> Result<Json<ApiResponse<JobsData>>, RestError> {
    let identity = identity.map(|Extension(id)| id);
    let states = match query.state.as_deref() {
        Some(s) => parse_states_query(s).map_err(|e| bad_request_response(&e))?,
        None => Vec::new(),
    };

    let scope = job_read_scope(&state.cluster, identity.as_ref());
    let requested_user = query.user.as_deref().filter(|u| !u.is_empty());
    let Some(scoped_user) = scope.job_user_filter(requested_user) else {
        return Ok(ApiResponse::ok(JobsData { jobs: Vec::new() }));
    };
    let partition = query.partition.as_deref();
    let account = query.account.as_deref();
    let name = query.name.as_deref();
    let qos = empty_to_none(&query.qos);
    let reservation = empty_to_none(&query.reservation);

    let jobs = state.cluster.get_jobs(&crate::cluster::JobFilter {
        states: &states,
        user: scoped_user.as_deref(),
        partition,
        account,
        name,
        qos: qos.as_deref(),
        reservation: reservation.as_deref(),
        ..Default::default()
    });
    let json_jobs: Vec<serde_json::Value> = jobs
        .iter()
        .filter_map(|job| rest_job_json(job, identity.as_ref(), &state.cluster))
        .collect();

    Ok(ApiResponse::ok(JobsData { jobs: json_jobs }))
}

pub async fn get_job(
    State(state): State<Arc<RestState>>,
    Path(job_id): Path<u32>,
    identity: Option<Extension<spur_core::auth::Identity>>,
) -> Result<Json<ApiResponse<JobsData>>, RestError> {
    let identity = identity.map(|Extension(id)| id);
    let job = state
        .cluster
        .get_job_for_display(job_id)
        .ok_or_else(|| not_found_response(&format!("job {job_id} not found")))?;
    let json = rest_job_json(&job, identity.as_ref(), &state.cluster)
        .ok_or_else(|| not_found_response(&format!("job {job_id} not found")))?;

    Ok(ApiResponse::ok(JobsData { jobs: vec![json] }))
}

/// Treat an empty query value the same as an absent one, so `?qos=` does not
/// filter on the empty QOS. Mirrors the gRPC handler's empty-string normalization.
fn empty_to_none(value: &Option<String>) -> Option<String> {
    value
        .as_deref()
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
}

/// What a REST submission asks for. REST has no field for argv, so its work is always a script.
#[allow(clippy::result_large_err)]
fn job_request(job: SubmitJobFields) -> Result<JobRequest, RestError> {
    let mut request = JobRequest::new(Work::Batch {
        script: job.script.unwrap_or_default(),
        args: Vec::new(),
    });
    request.sizing = Sizing {
        nodes: job.nodes,
        ntasks: job.ntasks,
        ntasks_per_node: None,
        cpus_per_task: job.cpus_per_task,
    };
    request.memory = job.memory_per_gpu.map(Memory::PerGpu);

    let spec = &mut request.spec;
    spec.name = job.name.unwrap_or_default();
    spec.user = job.user.unwrap_or_default();
    spec.partition = job.partition;
    spec.account = job.account;
    spec.cpus_per_gpu = job.cpus_per_gpu;
    spec.time_limit = parse_rest_time_limit(job.time_limit.as_deref())?;
    spec.environment = job.environment;
    spec.gres = job.gres;
    spec.gpus = parse_rest_gpu(job.gpus.as_deref())?;
    spec.gpus_per_node = parse_rest_gpu(job.gpus_per_node.as_deref())?;
    spec.gpus_per_task = parse_rest_gpu(job.gpus_per_task.as_deref())?;
    Ok(request)
}

pub async fn submit_job(
    State(state): State<Arc<RestState>>,
    axum::extract::ConnectInfo(peer): axum::extract::ConnectInfo<std::net::SocketAddr>,
    identity: Option<Extension<spur_core::auth::Identity>>,
    Json(body): Json<SubmitRequest>,
) -> Result<Json<ApiResponse<SubmitResponse>>, RestError> {
    // REST carries no uid, so an unauthenticated submission could only run as
    // uid 0. Refused here rather than attributed to root.
    let Some(Extension(identity)) = identity else {
        return Err(bad_request_response(
            "REST job submission requires an authenticated caller (Authorization: Bearer). \
             Submit via `sbatch`/`srun`, or pass a credential so the job can be attributed \
             to that user rather than uid 0.",
        ));
    };

    // Not validated here: the handler does, so a refused submit still leaves its audit row.
    let spec = job_request(body.job)?.build().to_wire();

    let response = dispatch(
        &state,
        "SubmitJob",
        peer,
        identity,
        spur_proto::proto::SubmitJobRequest { spec: Some(spec) },
        |svc, req| async move {
            spur_proto::proto::slurm_controller_server::SlurmController::submit_job(&svc, req).await
        },
    )
    .await?
    .into_inner();

    Ok(ApiResponse::ok(SubmitResponse {
        job_id: response.job_id,
        warnings: response.warnings,
    }))
}

/// Hand a request to the controller handler that owns this RPC, so REST shares
/// its authorization, validation, leader forwarding and audit row.
async fn dispatch<Req, Resp, F, Fut>(
    state: &Arc<RestState>,
    method: &str,
    peer: std::net::SocketAddr,
    identity: spur_core::auth::Identity,
    message: Req,
    call: F,
) -> Result<tonic::Response<Resp>, RestError>
where
    F: FnOnce(crate::server::ControllerService, tonic::Request<Req>) -> Fut,
    Fut: std::future::Future<Output = Result<tonic::Response<Resp>, tonic::Status>>,
{
    let mut request = tonic::Request::new(message);
    // `rest_auth` inserts an identity only after verifying the credential, so
    // anything reaching here is verified.
    request.extensions_mut().insert(identity);
    request
        .extensions_mut()
        .insert(crate::auth_middleware::Verified);

    let service = state.controller.clone();
    let context = crate::audit::ControllerAudit::new(state.cluster.clone());
    crate::audit::recorded(&context, method, Some(peer.to_string()), request, |req| {
        call(service, req)
    })
    .await
    .map_err(status_to_rest)
}

/// Parse a REST GPU field ("4" or "mi300x:4") into a core GPU request.
#[allow(clippy::result_large_err)]
fn parse_rest_gpu(
    value: Option<&str>,
) -> Result<Option<spur_core::gpu_request::GpuRequest>, RestError> {
    match value {
        Some(v) if !v.is_empty() => spur_core::gpu_request::GpuRequest::parse_flag(v)
            .map_err(|e| bad_request_response(&e.to_string())),
        _ => Ok(None),
    }
}

/// Parse a REST time limit in whole minutes. Blank is not given, as in the other text fields.
#[allow(clippy::result_large_err)]
fn parse_rest_time_limit(value: Option<&str>) -> Result<Option<chrono::Duration>, RestError> {
    let Some(value) = value.filter(|value| !value.trim().is_empty()) else {
        return Ok(None);
    };
    let limit =
        parse_requested("time_limit", value).map_err(|e| bad_request_response(&e.to_string()))?;
    Ok(limit.map(whole_minutes))
}

/// Mutations run through the controller handlers, which speak gRPC codes.
fn status_to_rest(status: tonic::Status) -> RestError {
    let msg = status.message();
    match status.code() {
        tonic::Code::InvalidArgument => bad_request_response(msg),
        tonic::Code::NotFound => not_found_response(msg),
        tonic::Code::PermissionDenied => forbidden_response(msg),
        tonic::Code::Unauthenticated => unauthorized_response(msg),
        tonic::Code::Unavailable => unavailable_response(msg),
        // A job already in a terminal state, and the like: the caller's view is
        // stale rather than the request being malformed.
        tonic::Code::FailedPrecondition | tonic::Code::Aborted => {
            api_error_response(axum::http::StatusCode::CONFLICT, msg)
        }
        _ => error_response(msg),
    }
}

fn rest_job_json(
    job: &spur_core::job::Job,
    identity: Option<&spur_core::auth::Identity>,
    cluster: &crate::cluster::ClusterManager,
) -> Option<serde_json::Value> {
    job_read_scope(cluster, identity)
        .permits(&job.spec.user)
        .then(|| job_to_json(job))
}

pub async fn cancel_job(
    State(state): State<Arc<RestState>>,
    Path(job_id): Path<u32>,
    axum::extract::ConnectInfo(peer): axum::extract::ConnectInfo<std::net::SocketAddr>,
    request: axum::extract::Request,
) -> Result<Json<ApiResponse<serde_json::Value>>, RestError> {
    let Some(identity) = request
        .extensions()
        .get::<spur_core::auth::Identity>()
        .cloned()
    else {
        return Err(unauthorized_response(
            "REST job cancel requires an authenticated caller (Authorization: Bearer).",
        ));
    };

    // Ownership, agent fan-out and the audit row all live in the handler.
    dispatch(
        &state,
        "CancelJob",
        peer,
        identity,
        spur_proto::proto::CancelJobRequest {
            job_id,
            ..Default::default()
        },
        |svc, req| async move {
            spur_proto::proto::slurm_controller_server::SlurmController::cancel_job(&svc, req).await
        },
    )
    .await?;

    Ok(ApiResponse::ok(serde_json::json!({})))
}

pub async fn get_nodes(
    State(state): State<Arc<RestState>>,
) -> Result<Json<ApiResponse<NodesData>>, RestError> {
    let nodes = state.cluster.get_nodes();
    let json_nodes: Vec<serde_json::Value> = nodes
        .iter()
        .map(|n| node_to_json(n, planned_reservation_if_idle(&state.cluster, n)))
        .collect();

    Ok(ApiResponse::ok(NodesData { nodes: json_nodes }))
}

pub async fn get_node(
    State(state): State<Arc<RestState>>,
    Path(name): Path<String>,
) -> Result<Json<ApiResponse<NodesData>>, RestError> {
    let node = state
        .cluster
        .get_node(&name)
        .ok_or_else(|| not_found_response(&format!("node {name} not found")))?;

    let planned = planned_reservation_if_idle(&state.cluster, &node);
    Ok(ApiResponse::ok(NodesData {
        nodes: vec![node_to_json(&node, planned)],
    }))
}

/// Only meaningful while idle — a node that has since gone
/// Allocated/Down must not report a stale planned reservation.
fn planned_reservation_if_idle(
    cluster: &crate::cluster::ClusterManager,
    node: &spur_core::node::Node,
) -> Option<(spur_core::job::JobId, chrono::DateTime<chrono::Utc>)> {
    if node.state != spur_core::node::NodeState::Idle {
        return None;
    }
    cluster.planned_reservation(&node.name)
}

pub async fn get_partitions(
    State(state): State<Arc<RestState>>,
) -> Result<Json<ApiResponse<PartitionsData>>, RestError> {
    let partitions = state.cluster.get_partitions();
    let json_parts: Vec<serde_json::Value> = partitions.iter().map(partition_to_json).collect();

    Ok(ApiResponse::ok(PartitionsData {
        partitions: json_parts,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn requested(job: serde_json::Value) -> spur_core::job::JobSpec {
        let body: SubmitRequest =
            serde_json::from_value(serde_json::json!({ "job": job })).expect("a valid body");
        job_request(body.job).ok().expect("a valid request").build()
    }

    #[test]
    fn rest_builds_the_reference_request() {
        let script = "#!/bin/bash\ntrue\n";
        let spec = requested(serde_json::json!({
            "name": "reference",
            "partition": "batch",
            "account": "research",
            "nodes": 2,
            "ntasks": 4,
            "cpus_per_task": 2,
            "time_limit": "90",
            "script": script,
        }));

        let mut reference = spur_core::job_request::reference_request(Work::Batch {
            script: script.into(),
            args: Vec::new(),
        });
        // REST has no field for either.
        reference.memory = None;
        reference.spec.work_dir = String::new();
        assert_eq!(
            serde_json::to_value(spec).unwrap(),
            serde_json::to_value(reference.build()).unwrap()
        );
    }

    #[test]
    fn a_rest_size_left_out_or_zero_is_not_given() {
        for job in [
            serde_json::json!({ "nodes": 4 }),
            serde_json::json!({ "nodes": 4, "ntasks": 0, "cpus_per_task": 0, "memory_per_gpu": 0 }),
        ] {
            let spec = requested(job);
            assert_eq!(spec.num_tasks, 4, "one task per node");
            assert!(spec.cpus_per_task_unset);
            assert_eq!(spec.memory_per_gpu_mb, None);
        }
        let one_task = requested(serde_json::json!({ "nodes": 4, "ntasks": 1 }));
        assert_eq!((one_task.num_nodes, one_task.num_tasks), (4, 1));
    }

    /// The handler refuses a bad job, so the refusal is audited. This one would be a 400 if REST
    /// judged it; the leaderless handler answers first.
    #[tokio::test]
    async fn rest_leaves_refusing_a_job_to_the_controller() {
        let dir = tempfile::TempDir::new().unwrap();
        let cluster = Arc::new(
            crate::cluster::ClusterManager::new(test_slurm_config(), dir.path())
                .expect("cluster manager"),
        );
        let state = no_leader_rest_state(cluster, dir.path()).await;
        let nothing_to_run: SubmitRequest = serde_json::from_str(r#"{"job":{}}"#).unwrap();

        let Err((status, _)) = submit_job(
            State(state),
            axum::extract::ConnectInfo("127.0.0.1:1".parse().unwrap()),
            Some(Extension(viewer("alice", false))),
            Json(nothing_to_run),
        )
        .await
        else {
            panic!("a job with nothing to run must not be admitted");
        };
        assert_eq!(status, axum::http::StatusCode::SERVICE_UNAVAILABLE);
    }

    #[test]
    fn parse_rest_gpu_valid() {
        let req = parse_rest_gpu(Some("mi300x:4"));
        assert!(req.is_ok());
        let req = req.ok().flatten().unwrap();
        assert_eq!(req.count, 4);
        assert_eq!(req.gpu_type, Some("mi300x".into()));
    }

    #[test]
    fn parse_rest_gpu_zero_is_none() {
        let res = parse_rest_gpu(Some("0"));
        assert!(res.is_ok());
        assert!(res.ok().flatten().is_none());
    }

    #[test]
    fn parse_rest_gpu_invalid_returns_error() {
        let err = parse_rest_gpu(Some("::bad"));
        assert!(err.is_err());
    }

    #[test]
    fn empty_to_none_treats_blank_query_as_absent() {
        assert_eq!(empty_to_none(&None), None);
        // `?qos=` must not filter on the empty QOS.
        assert_eq!(empty_to_none(&Some(String::new())), None);
        // A comma-separated list is passed through verbatim for the matcher to split.
        assert_eq!(
            empty_to_none(&Some("high,low".to_string())),
            Some("high,low".to_string())
        );
    }

    #[test]
    fn jobs_query_deserializes_qos_and_reservation() {
        let q: JobsQuery =
            serde_urlencoded::from_str("qos=high,low&reservation=maint").expect("valid query");
        assert_eq!(q.qos.as_deref(), Some("high,low"));
        assert_eq!(q.reservation.as_deref(), Some("maint"));
    }

    #[test]
    fn conflict_error_text_is_neutral() {
        let msg = spur_core::gpu_request::GpuRequestError::Conflict.to_string();
        assert!(
            !msg.contains("--"),
            "error message should not contain CLI flags"
        );
        assert!(msg.contains("gres"));
    }

    /// Mutations now come back as gRPC codes, so the HTTP status a client sees
    /// is decided here. A denial must not surface as a server fault.
    #[test]
    fn status_to_rest_maps_handler_codes() {
        use axum::http::StatusCode;
        use tonic::{Code, Status};

        for (code, want) in [
            (Code::PermissionDenied, StatusCode::FORBIDDEN),
            (Code::Unauthenticated, StatusCode::UNAUTHORIZED),
            (Code::NotFound, StatusCode::NOT_FOUND),
            (Code::InvalidArgument, StatusCode::BAD_REQUEST),
            (Code::Unavailable, StatusCode::SERVICE_UNAVAILABLE),
            // Cancelling an already-finished job: a stale client view.
            (Code::FailedPrecondition, StatusCode::CONFLICT),
            (Code::Internal, StatusCode::INTERNAL_SERVER_ERROR),
        ] {
            let (status, _) = status_to_rest(Status::new(code, "x"));
            assert_eq!(status, want, "{code:?}");
        }
    }

    use crate::server::test_support::{
        no_leader_rest_state, test_slurm_config, test_slurm_config_private, viewer,
    };

    /// A leaderless REST backend holding a single job owned by alice.
    async fn rest_state_with_alice_job(
        cfg: spur_core::config::SlurmConfig,
        dir: &std::path::Path,
    ) -> Arc<RestState> {
        use crate::raft::StateMachineApply;
        use spur_core::job::JobSpec;
        use spur_core::wal::WalOperation;

        let cluster =
            Arc::new(crate::cluster::ClusterManager::new(cfg, dir).expect("cluster manager"));
        <crate::cluster::ClusterManager as StateMachineApply>::apply_operation(
            cluster.as_ref(),
            &WalOperation::JobSubmit {
                job_id: 1,
                spec: Box::new(JobSpec {
                    name: "alice-job".into(),
                    user: "alice".into(),
                    num_nodes: 1,
                    num_tasks: 1,
                    cpus_per_task: 1,
                    work_dir: "/tmp".into(),
                    ..Default::default()
                }),
            },
        );
        no_leader_rest_state(cluster, dir).await
    }

    #[tokio::test]
    async fn a_time_limit_that_cannot_be_read_is_a_bad_request() {
        use axum::http::StatusCode;

        let dir = tempfile::tempdir().unwrap();
        let state = rest_state_with_alice_job(test_slurm_config(), dir.path()).await;
        let submit = async |time_limit: &str| {
            let body = serde_json::json!({
                "job": { "script": "#!/bin/sh\ntrue\n", "time_limit": time_limit }
            });
            let peer = axum::extract::ConnectInfo(([127, 0, 0, 1], 4000).into());
            let alice = Some(Extension(viewer("alice", false)));
            let body = Json(serde_json::from_value(body).unwrap());
            let (status, _) = submit_job(State(state.clone()), peer, alice, body)
                .await
                .err()
                .expect("this controller has no leader to submit to");
            status
        };
        for unreadable in ["1 hour", "5000000000"] {
            let status = submit(unreadable).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{unreadable}");
        }
        for readable in ["1:00:00", "UNLIMITED", ""] {
            let status = submit(readable).await;
            assert_ne!(status, StatusCode::BAD_REQUEST, "{readable:?}");
        }
    }

    #[test]
    fn a_time_limit_is_sent_in_whole_minutes() {
        let seconds = |value: Option<&str>| {
            let spec = requested(serde_json::json!({ "time_limit": value }));
            spec.to_wire().time_limit.map(|limit| limit.seconds)
        };
        assert_eq!(seconds(Some("0:30")), Some(60));
        assert_eq!(seconds(Some("90")), Some(5400));
        for unlimited in [None, Some(" "), Some("UNLIMITED"), Some("-1")] {
            assert_eq!(seconds(unlimited), None, "{unlimited:?}");
        }
    }

    fn jobs_query(user: Option<&str>) -> JobsQuery {
        JobsQuery {
            user: user.map(str::to_string),
            partition: None,
            state: None,
            account: None,
            name: None,
            qos: None,
            reservation: None,
        }
    }

    async fn list_jobs(
        state: &Arc<RestState>,
        user: Option<&str>,
        identity: Option<spur_core::auth::Identity>,
    ) -> Vec<serde_json::Value> {
        get_jobs(
            State(state.clone()),
            Query(jobs_query(user)),
            identity.map(Extension),
        )
        .await
        .ok()
        .expect("get_jobs returned an error")
        .0
        .data
        .jobs
    }

    async fn job_is_visible(
        state: &Arc<RestState>,
        identity: Option<spur_core::auth::Identity>,
    ) -> bool {
        get_job(State(state.clone()), Path(1), identity.map(Extension))
            .await
            .is_ok()
    }

    #[tokio::test]
    async fn rest_default_lets_any_caller_see_every_job() {
        let dir = tempfile::TempDir::new().unwrap();
        let state = rest_state_with_alice_job(test_slurm_config(), dir.path()).await;

        assert_eq!(
            list_jobs(&state, None, Some(viewer("bob", false)))
                .await
                .len(),
            1
        );
        assert_eq!(
            list_jobs(&state, Some("alice"), Some(viewer("bob", false)))
                .await
                .len(),
            1
        );
        assert!(job_is_visible(&state, Some(viewer("bob", false))).await);
    }

    #[tokio::test]
    async fn rest_private_jobs_hides_other_tenants() {
        let dir = tempfile::TempDir::new().unwrap();
        let state =
            rest_state_with_alice_job(test_slurm_config_private(&["jobs"]), dir.path()).await;

        assert!(
            list_jobs(&state, None, Some(viewer("bob", false)))
                .await
                .is_empty(),
            "bob must not list alice's job"
        );
        assert!(
            list_jobs(&state, Some("alice"), Some(viewer("bob", false)))
                .await
                .is_empty(),
            "an explicit ?user=alice must not leak alice's job to bob"
        );
        assert!(
            !job_is_visible(&state, Some(viewer("bob", false))).await,
            "GET /job/1 must be 404 for a non-owner"
        );
    }

    #[tokio::test]
    async fn rest_private_jobs_still_shows_owner_admin_and_anonymous() {
        let dir = tempfile::TempDir::new().unwrap();
        let state =
            rest_state_with_alice_job(test_slurm_config_private(&["jobs"]), dir.path()).await;

        assert_eq!(
            list_jobs(&state, None, Some(viewer("alice", false)))
                .await
                .len(),
            1,
            "alice sees her own job"
        );
        assert!(job_is_visible(&state, Some(viewer("alice", false))).await);

        for user in [None, Some("alice")] {
            assert_eq!(
                list_jobs(&state, user, Some(viewer("carol", true)))
                    .await
                    .len(),
                1,
                "an administrator is exempt (user filter = {user:?})"
            );
        }
        assert!(job_is_visible(&state, Some(viewer("carol", true))).await);

        assert_eq!(
            list_jobs(&state, None, None).await.len(),
            1,
            "an unauthenticated caller is unrestricted on the permissive path"
        );
        assert!(job_is_visible(&state, None).await);
    }
}
