// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Tower middleware that records controller RPC handler durations on the leader.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Instant;

use http::{Request, Response};
use tower::{Layer, Service};

use crate::raft::RaftHandle;
use crate::rpc_stats::RpcStatsCollector;

#[derive(Clone)]
pub struct RpcStatsLayer {
    stats: Arc<RpcStatsCollector>,
    raft: Arc<RaftHandle>,
}

impl RpcStatsLayer {
    pub fn new(stats: Arc<RpcStatsCollector>, raft: Arc<RaftHandle>) -> Self {
        Self { stats, raft }
    }
}

impl<S> Layer<S> for RpcStatsLayer {
    type Service = RpcStatsMiddleware<S>;

    fn layer(&self, inner: S) -> Self::Service {
        RpcStatsMiddleware {
            inner,
            stats: self.stats.clone(),
            raft: self.raft.clone(),
        }
    }
}

#[derive(Clone)]
pub struct RpcStatsMiddleware<S> {
    inner: S,
    stats: Arc<RpcStatsCollector>,
    raft: Arc<RaftHandle>,
}

impl<S, B> Service<Request<B>> for RpcStatsMiddleware<S>
where
    S: Service<Request<B>, Response = Response<tonic::body::Body>> + Clone + Send + 'static,
    S::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    S::Future: Send + 'static,
    B: Send + 'static,
{
    type Response = Response<tonic::body::Body>;
    type Error = Box<dyn std::error::Error + Send + Sync>;
    type Future =
        Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send + 'static>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx).map_err(Into::into)
    }

    fn call(&mut self, req: Request<B>) -> Self::Future {
        let operation = grpc_operation_name(req.uri().path());
        let record = self.raft.is_leader() && should_record_operation(&operation);
        // Captured before the request is consumed, to annotate a decode failure:
        // which RPC, which peer, and whether a follower forwarded it — the one
        // thing the codec's own log cannot see.
        let peer = peer_addr(req.extensions());
        let forwarded = req
            .headers()
            .get(spur_core::native_peer::FORWARDED_HEADER)
            .is_some();
        let stats = self.stats.clone();
        let start = Instant::now();
        let mut inner = self.inner.clone();

        Box::pin(async move {
            let result = inner.call(req).await;
            if record {
                stats.record(&operation, start.elapsed());
            }
            if let Ok(ref response) = result {
                if response_is_decode_failure(response.headers()) {
                    tracing::warn!(
                        method = %operation,
                        peer = peer.as_deref().unwrap_or("unknown"),
                        forwarded,
                        "a request failed to decode, on this controller or on the leader it was \
                         forwarded to; see the codec log line for the candidate offset"
                    );
                }
            }
            result.map_err(Into::into)
        })
    }
}

/// Whether a response is the trailers-only error tonic emits when the request
/// body fails to decode: an `Internal` status whose message came from the
/// diagnostic codec. Request-decode failures have no response message, so the
/// status rides in the headers here rather than in trailers.
fn response_is_decode_failure(headers: &http::HeaderMap) -> bool {
    let internal = headers
        .get("grpc-status")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|code| code == "13");
    // Match only the diagnostic codec's request-decode failure: it carries this
    // marker and writes the codec log line this warning points at. A follower's
    // "decode forwarded response: …" (a response-decode error on the forwarding
    // path) does not, so it must not trigger the warning. The header is
    // percent-encoded on the wire, so the marker's spaces arrive as `%20`.
    let from_codec = headers
        .get("grpc-message")
        .map(|v| percent_encoding::percent_decode(v.as_bytes()).decode_utf8_lossy())
        .is_some_and(|message| message.contains(spur_proto::codec::DECODE_FAILURE_MARKER));
    internal && from_codec
}

/// Diagnostic RPCs excluded so reads and `sdiag` polling do not skew accumulators.
fn should_record_operation(operation: &str) -> bool {
    !matches!(
        operation,
        "GetRpcStats"
            | "GetSchedStats"
            | "ResetDiagStats"
            | "GetJobMetrics"
            | "GetNodeMetrics"
            | "Ping"
    )
}

/// Extract the gRPC method name from an HTTP/2 `:path` value.
pub(crate) fn grpc_operation_name(path: &str) -> String {
    path.rsplit('/')
        .next()
        .filter(|segment| !segment.is_empty())
        .unwrap_or("unknown")
        .to_string()
}

/// Caller address for a request, `None` when the transport did not record one.
pub(crate) fn peer_addr(extensions: &http::Extensions) -> Option<String> {
    extensions
        .get::<tonic::transport::server::TcpConnectInfo>()
        .and_then(|info| info.remote_addr())
        .map(spur_core::peer::canonical_peer)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Guards this copy of `peer_addr`: a dual-stack listener hands us the
    /// IPv4-mapped form, and every daemon must log the plain IPv4 form.
    #[test]
    fn peer_addr_unwraps_an_ipv4_mapped_client() {
        let mut ext = http::Extensions::new();
        ext.insert(tonic::transport::server::TcpConnectInfo {
            local_addr: None,
            remote_addr: Some("[::ffff:10.0.0.4]:51234".parse().unwrap()),
        });
        assert_eq!(peer_addr(&ext).as_deref(), Some("10.0.0.4:51234"));

        // No connection info at all (a non-TCP or test transport) is not an error.
        assert_eq!(peer_addr(&http::Extensions::new()), None);
    }

    #[test]
    fn a_decode_failure_response_is_recognised() {
        // Built the way tonic answers a request that fails to decode, so the
        // message is percent-encoded exactly as it is on the wire.
        let decode_fault = tonic::Status::internal(
            "SubmitJobRequest failed to decode (120 bytes): ...; candidate non-UTF-8 byte at offset 40",
        )
        .into_http::<()>();
        assert!(response_is_decode_failure(decode_fault.headers()));

        let mut ok = http::HeaderMap::new();
        ok.insert("grpc-status", "0".parse().unwrap());
        assert!(!response_is_decode_failure(&ok));

        // Internal, but not from the codec.
        let mut other_internal = http::HeaderMap::new();
        other_internal.insert("grpc-status", "13".parse().unwrap());
        other_internal.insert("grpc-message", "raft propose failed".parse().unwrap());
        assert!(!response_is_decode_failure(&other_internal));

        // A forwarded response that will not decode is a different Internal error
        // on the forwarding path; its message embeds prost's "failed to decode" but
        // not the codec marker, so it must not read as a request-decode failure.
        let mut forwarded_response = http::HeaderMap::new();
        forwarded_response.insert("grpc-status", "13".parse().unwrap());
        forwarded_response.insert(
            "grpc-message",
            "decode forwarded response: failed to decode Protobuf message"
                .parse()
                .unwrap(),
        );
        assert!(!response_is_decode_failure(&forwarded_response));

        // A normal response carries grpc-status in trailers, not headers.
        assert!(!response_is_decode_failure(&http::HeaderMap::new()));
    }

    #[test]
    fn grpc_operation_name_parses_method_from_path() {
        assert_eq!(
            grpc_operation_name("/slurm.SlurmController/SubmitJob"),
            "SubmitJob"
        );
        assert_eq!(grpc_operation_name("/unknown"), "unknown");
    }

    #[test]
    fn should_record_operation_skips_diagnostic_rpcs() {
        assert!(should_record_operation("SubmitJob"));
        assert!(should_record_operation("GetJobs"));
        assert!(!should_record_operation("GetRpcStats"));
        assert!(!should_record_operation("GetSchedStats"));
        assert!(!should_record_operation("ResetDiagStats"));
        assert!(!should_record_operation("GetJobMetrics"));
        assert!(!should_record_operation("GetNodeMetrics"));
        assert!(!should_record_operation("Ping"));
    }

    #[tokio::test]
    async fn middleware_records_leader_rpc_and_skips_diagnostic_names() {
        use std::collections::HashMap;
        use std::convert::Infallible;

        use http::Request;
        use tempfile::TempDir;
        use tower::ServiceExt;

        use crate::cluster::ClusterManager;
        use crate::raft::start_raft;
        use spur_core::config::SlurmConfig;

        #[derive(Clone, Default)]
        struct OkService;

        impl<B> Service<Request<B>> for OkService
        where
            B: Send + 'static,
        {
            type Response = Response<tonic::body::Body>;
            type Error = Infallible;
            type Future = std::future::Ready<Result<Self::Response, Self::Error>>;

            fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
                Poll::Ready(Ok(()))
            }

            fn call(&mut self, _req: Request<B>) -> Self::Future {
                std::future::ready(Ok(Response::new(tonic::body::Body::empty())))
            }
        }

        fn test_config() -> SlurmConfig {
            SlurmConfig {
                cluster_name: "test".into(),
                controller: spur_core::config::ControllerConfig {
                    first_job_id: 1,
                    ..Default::default()
                },
                accounting: Default::default(),
                scheduler: Default::default(),
                auth: Default::default(),
                partitions: vec![spur_core::config::PartitionConfig {
                    name: "default".into(),
                    default: true,
                    state: "UP".into(),
                    nodes: "ALL".into(),
                    selector: Default::default(),
                    max_time: None,
                    default_time: None,
                    max_nodes: None,
                    min_nodes: 1,
                    allow_accounts: Vec::new(),
                    allow_groups: Vec::new(),
                    deny_accounts: Vec::new(),
                    deny_qos: Vec::new(),
                    qos: None,
                    allow_qos: Vec::new(),
                    priority_tier: 1,
                    preempt_mode: String::new(),
                    preempt_exempt_time: None,
                    grace_time: None,
                    max_tres_per_node: Default::default(),
                    max_cpus_per_node: None,
                    max_mem_per_node: None,
                    max_mem_per_cpu: None,
                    def_mem_per_node: None,
                    def_mem_per_cpu: None,
                    def_mem_per_gpu: None,
                    def_cpu_per_gpu: None,
                    topology: None,
                    def_segment_size: None,
                    exclusive_topo: Default::default(),
                }],
                nodes: Vec::new(),
                network: Default::default(),
                logging: Default::default(),
                kubernetes: Default::default(),
                cluster: Default::default(),
                notifications: Default::default(),
                power: Default::default(),
                federation: Default::default(),
                topology: None,
                isolation: Default::default(),
                licenses: HashMap::new(),
                update: Default::default(),
                metrics: Default::default(),
                rest_api: Default::default(),
                hooks: Default::default(),
                devices: Default::default(),
                admission: Default::default(),
                burst_buffer: Default::default(),
                rlimits: Default::default(),
                cgroup: Default::default(),
                mpi: Default::default(),
                health: Default::default(),
                spurd: Default::default(),
                salloc: Default::default(),
            }
        }

        let dir = TempDir::new().unwrap();
        let cm = Arc::new(ClusterManager::new(test_config(), dir.path()).unwrap());
        let handle = start_raft(1, &["[::1]:0".into()], dir.path(), cm)
            .await
            .unwrap();
        handle
            .raft
            .wait(Some(std::time::Duration::from_secs(5)))
            .metrics(|m| m.current_leader == Some(1), "leader elected")
            .await
            .expect("single-node raft did not self-elect within 5s");

        let stats = Arc::new(RpcStatsCollector::new());
        let raft = Arc::new(handle);

        let submit = Request::builder()
            .uri("/slurm.SlurmController/SubmitJob")
            .body(())
            .unwrap();
        RpcStatsMiddleware {
            inner: OkService,
            stats: stats.clone(),
            raft: raft.clone(),
        }
        .oneshot(submit)
        .await
        .unwrap();

        let snap = stats.snapshot();
        assert_eq!(snap.by_operation.len(), 1);
        assert_eq!(snap.by_operation[0].operation, "SubmitJob");
        assert_eq!(snap.by_operation[0].count, 1);

        let ping = Request::builder()
            .uri("/slurm.SlurmController/Ping")
            .body(())
            .unwrap();
        RpcStatsMiddleware {
            inner: OkService,
            stats: stats.clone(),
            raft,
        }
        .oneshot(ping)
        .await
        .unwrap();
        assert_eq!(stats.snapshot().by_operation.len(), 1);
    }
}
