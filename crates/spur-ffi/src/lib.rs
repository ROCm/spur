// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! C FFI compatibility shim — libslurm-compat.so
//!
//! Exports extern "C" functions matching a subset of Slurm's libslurm ABI,
//! allowing existing tools that link against libslurm to use Spur instead.

mod types;

use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int, c_uint};
use std::sync::OnceLock;

use spur_core::job_request::{JobRequest, Sizing, Work};

use types::*;

/// Global controller address (set via SLURM_CONTROLLER_ADDR env var or slurm_init).
static CONTROLLER_ADDR: OnceLock<String> = OnceLock::new();

fn controller_addr() -> &'static str {
    CONTROLLER_ADDR.get_or_init(|| {
        std::env::var("SLURM_CONTROLLER_ADDR").unwrap_or_else(|_| "http://localhost:6817".into())
    })
}

/// Global tokio runtime for async operations.
fn runtime() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| tokio::runtime::Runtime::new().expect("failed to create tokio runtime"))
}

// ============================================================
// Core FFI Functions (MVP: 6 functions)
// ============================================================

/// Initialize a job descriptor to defaults.
///
/// Equivalent to slurm_init_job_desc_msg().
#[no_mangle]
#[allow(clippy::not_unsafe_ptr_arg_deref)]
pub extern "C" fn slurm_init_job_desc_msg(desc: *mut SlurmJobDescMsg) {
    if desc.is_null() {
        return;
    }
    unsafe {
        let d = &mut *desc;
        *d = SlurmJobDescMsg::default();
    }
}

/// Submit a batch job.
///
/// Returns 0 on success, -1 on error, including a request refused before it is sent.
/// On success, *job_id is set to the assigned job ID.
#[no_mangle]
#[allow(clippy::not_unsafe_ptr_arg_deref)]
pub extern "C" fn slurm_submit_batch_job(
    desc: *const SlurmJobDescMsg,
    job_id: *mut c_uint,
) -> c_int {
    if desc.is_null() || job_id.is_null() {
        return -1;
    }

    let Ok(spec) = job_request(unsafe { &*desc }).into_spec() else {
        return -1;
    };
    let result = runtime().block_on(async {
        use spur_proto::proto::SubmitJobRequest;

        let channel = spur_client::connect_channel(controller_addr()).await.ok()?;
        let mut client = spur_proto::controller_client(channel);

        let resp = client
            .submit_job(SubmitJobRequest {
                spec: Some(spec.to_wire()),
            })
            .await
            .ok()?;

        Some(resp.into_inner().job_id)
    });

    match result {
        Some(id) => {
            unsafe { *job_id = id };
            0
        }
        None => -1,
    }
}

/// Load job information for all jobs or specific job IDs.
///
/// Caller must free with slurm_free_job_info_msg().
#[no_mangle]
#[allow(clippy::not_unsafe_ptr_arg_deref)]
pub extern "C" fn slurm_load_jobs(
    _update_time: i64,
    job_info_msg: *mut *mut SlurmJobInfoMsg,
    _show_flags: c_uint,
) -> c_int {
    if job_info_msg.is_null() {
        return -1;
    }

    let result = runtime().block_on(async {
        use spur_proto::proto::GetJobsRequest;

        let channel = spur_client::connect_channel(controller_addr()).await.ok()?;
        let mut client = spur_proto::controller_client(channel);

        let resp = client.get_jobs(GetJobsRequest::default()).await.ok()?;

        Some(resp.into_inner().jobs)
    });

    match result {
        Some(jobs) => {
            let count = jobs.len();
            let mut c_jobs: Vec<SlurmJobInfo> = jobs
                .iter()
                .map(|j| SlurmJobInfo {
                    job_id: j.job_id,
                    name: string_to_c_str(&j.name),
                    user_name: string_to_c_str(&j.user),
                    partition: string_to_c_str(&j.partition),
                    account: string_to_c_str(&j.account),
                    job_state: j.state as u32,
                    num_nodes: j.num_nodes,
                    num_tasks: j.num_tasks,
                    exit_code: j.exit_code,
                    nodelist: string_to_c_str(&j.nodelist),
                })
                .collect();

            let msg = Box::new(SlurmJobInfoMsg {
                record_count: count as u32,
                job_array: c_jobs.as_mut_ptr(),
                _job_storage: c_jobs,
            });

            unsafe {
                *job_info_msg = Box::into_raw(msg);
            }
            0
        }
        None => -1,
    }
}

/// Free a job info message.
#[no_mangle]
#[allow(clippy::not_unsafe_ptr_arg_deref)]
pub extern "C" fn slurm_free_job_info_msg(msg: *mut SlurmJobInfoMsg) {
    if !msg.is_null() {
        unsafe {
            let msg = Box::from_raw(msg);
            // Free C strings in job records
            for job in &msg._job_storage {
                free_c_str(job.name);
                free_c_str(job.user_name);
                free_c_str(job.partition);
                free_c_str(job.account);
                free_c_str(job.nodelist);
            }
        }
    }
}

/// Load node information.
#[no_mangle]
#[allow(clippy::not_unsafe_ptr_arg_deref)]
pub extern "C" fn slurm_load_node(
    _update_time: i64,
    node_info_msg: *mut *mut SlurmNodeInfoMsg,
    _show_flags: c_uint,
) -> c_int {
    if node_info_msg.is_null() {
        return -1;
    }

    let result = runtime().block_on(async {
        use spur_proto::proto::GetNodesRequest;

        let channel = spur_client::connect_channel(controller_addr()).await.ok()?;
        let mut client = spur_proto::controller_client(channel);

        let resp = client.get_nodes(GetNodesRequest::default()).await.ok()?;

        Some(resp.into_inner().nodes)
    });

    match result {
        Some(nodes) => {
            let count = nodes.len();
            let mut c_nodes: Vec<SlurmNodeInfo> = nodes
                .iter()
                .map(|n| SlurmNodeInfo {
                    name: string_to_c_str(&n.name),
                    node_state: n.state as u32,
                    cpus: n.total_resources.as_ref().map(|r| r.cpus).unwrap_or(0),
                    real_memory: n.total_resources.as_ref().map(|r| r.memory_mb).unwrap_or(0),
                    reason: string_to_c_str(&n.state_reason),
                })
                .collect();

            let msg = Box::new(SlurmNodeInfoMsg {
                record_count: count as u32,
                node_array: c_nodes.as_mut_ptr(),
                _node_storage: c_nodes,
            });

            unsafe {
                *node_info_msg = Box::into_raw(msg);
            }
            0
        }
        None => -1,
    }
}

/// Load partition information.
#[no_mangle]
#[allow(clippy::not_unsafe_ptr_arg_deref)]
pub extern "C" fn slurm_load_partitions(
    _update_time: i64,
    part_info_msg: *mut *mut SlurmPartInfoMsg,
    _show_flags: c_uint,
) -> c_int {
    if part_info_msg.is_null() {
        return -1;
    }

    let result = runtime().block_on(async {
        use spur_proto::proto::GetPartitionsRequest;

        let channel = spur_client::connect_channel(controller_addr()).await.ok()?;
        let mut client = spur_proto::controller_client(channel);

        let resp = client
            .get_partitions(GetPartitionsRequest::default())
            .await
            .ok()?;

        Some(resp.into_inner().partitions)
    });

    match result {
        Some(parts) => {
            let count = parts.len();
            let mut c_parts: Vec<SlurmPartInfo> = parts
                .iter()
                .map(|p| SlurmPartInfo {
                    name: string_to_c_str(&p.name),
                    total_nodes: p.total_nodes,
                    total_cpus: p.total_cpus,
                    nodes: string_to_c_str(&p.nodes),
                })
                .collect();

            let msg = Box::new(SlurmPartInfoMsg {
                record_count: count as u32,
                partition_array: c_parts.as_mut_ptr(),
                _part_storage: c_parts,
            });

            unsafe {
                *part_info_msg = Box::into_raw(msg);
            }
            0
        }
        None => -1,
    }
}

/// Kill (cancel) a job.
#[no_mangle]
pub extern "C" fn slurm_kill_job(job_id: c_uint, signal: u16, _flags: u16) -> c_int {
    let result = runtime().block_on(async {
        use spur_proto::proto::CancelJobRequest;

        let channel = spur_client::connect_channel(controller_addr()).await.ok()?;
        let mut client = spur_proto::controller_client(channel);

        client
            .cancel_job(CancelJobRequest {
                job_id,
                signal: signal as i32,
                user: String::new(),
            })
            .await
            .ok()?;

        Some(())
    });

    match result {
        Some(()) => 0,
        None => -1,
    }
}

// ============================================================
// Error Handling
// ============================================================

use std::sync::Mutex;

static LAST_ERRNO: Mutex<c_int> = Mutex::new(0);

static ERROR_STRINGS: &[&str] = &[
    "Success",                           // 0
    "Unspecified error",                 // -1
    "Invalid job id",                    // -2
    "Invalid job id specified",          // -3
    "Invalid node name specified",       // -4
    "Invalid partition name specified",  // -5
    "Job already completed",             // -6
    "Job already completing",            // -7
    "Communication failure",             // -8
    "Out of memory",                     // -9
    "Permission denied",                 // -10
    "Node not available",                // -11
    "Already done",                      // -12
    "Requested node config unavailable", // -13
    "Job pending",                       // -14
];

/// Get a human-readable error string for a Slurm error code.
#[no_mangle]
pub extern "C" fn slurm_strerror(errnum: c_int) -> *const c_char {
    let idx = if errnum == 0 {
        0
    } else if errnum < 0 && (-errnum as usize) < ERROR_STRINGS.len() {
        (-errnum) as usize
    } else {
        1 // "Unspecified error"
    };
    // These are static strings, safe to return as pointers
    ERROR_STRINGS[idx].as_ptr() as *const c_char
}

/// Get the last Slurm error code.
#[no_mangle]
pub extern "C" fn slurm_get_errno() -> c_int {
    *LAST_ERRNO.lock().unwrap_or_else(|e| e.into_inner())
}

/// Set the Slurm error code.
#[no_mangle]
pub extern "C" fn slurm_seterrno(errnum: c_int) {
    *LAST_ERRNO.lock().unwrap_or_else(|e| e.into_inner()) = errnum;
}

/// Print a Slurm error message to stderr.
#[no_mangle]
#[allow(clippy::not_unsafe_ptr_arg_deref)]
pub extern "C" fn slurm_perror(msg: *const c_char) {
    let prefix = c_str_to_string(msg);
    let errno = slurm_get_errno();
    let idx = if errno == 0 {
        0
    } else if errno < 0 && (-errno as usize) < ERROR_STRINGS.len() {
        (-errno) as usize
    } else {
        1
    };
    eprintln!("{}: {}", prefix, ERROR_STRINGS[idx]);
}

// ============================================================
// Helpers
// ============================================================

fn c_str_to_string(ptr: *const c_char) -> String {
    if ptr.is_null() {
        return String::new();
    }
    unsafe { CStr::from_ptr(ptr).to_string_lossy().into_owned() }
}

/// The job a descriptor asks for. `max_nodes` is left out: Spur has no node ranges.
fn job_request(desc: &SlurmJobDescMsg) -> JobRequest {
    let text = |ptr| Some(c_str_to_string(ptr)).filter(|text| !text.is_empty());
    let mut request = JobRequest::new(Work::Batch {
        script: c_str_to_string(desc.script),
        args: Vec::new(),
    });
    request.sizing = Sizing {
        nodes: given(desc.min_nodes),
        ntasks: given(desc.num_tasks),
        ntasks_per_node: None,
        cpus_per_task: given(desc.cpus_per_task)
            .filter(|cpus| !matches!(*cpus, NO_VAL16 | INFINITE16)),
    };
    request.spec.name = c_str_to_string(desc.name);
    request.spec.partition = text(desc.partition);
    request.spec.account = text(desc.account);
    request.spec.work_dir = c_str_to_string(desc.work_dir);
    request.spec.time_limit = given(desc.time_limit).map(|m| chrono::Duration::minutes(m.into()));
    request.spec.priority = given(desc.priority);
    request
}

/// A numeric field's value, unless the caller left it unset. 0 is unset as well, because that is
/// how `slurm_init_job_desc_msg` leaves the time limit and the priority.
fn given(value: c_uint) -> Option<u32> {
    (!matches!(value, 0 | NO_VAL | INFINITE)).then_some(value)
}

fn string_to_c_str(s: &str) -> *mut c_char {
    CString::new(s)
        .unwrap_or_else(|_| CString::new("").unwrap())
        .into_raw()
}

fn free_c_str(ptr: *mut c_char) {
    if !ptr.is_null() {
        unsafe {
            let _ = CString::from_raw(ptr);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use spur_core::job::JobSpec;
    use spur_core::job_request::reference_request;
    use std::task::{Context, Poll};
    use tonic::codegen::{http, Service};
    use tonic::transport::server::TcpIncoming;

    /// `NO_VAL` and `INFINITE` as slurm.h defines them: what a C caller writes.
    const SLURM_NO_VAL: c_uint = 0xffff_fffe;
    const SLURM_INFINITE: c_uint = 0xffff_ffff;

    fn batch_desc() -> SlurmJobDescMsg {
        SlurmJobDescMsg {
            script: c"#!/bin/sh\ntrue\n".as_ptr(),
            ..Default::default()
        }
    }

    /// The spec the controller reads from what a descriptor sends.
    fn submitted(desc: &SlurmJobDescMsg) -> JobSpec {
        JobSpec::from_wire(job_request(desc).into_spec().unwrap().to_wire()).unwrap()
    }

    /// A controller that records the method of every call and implements none.
    #[derive(Clone, Default)]
    struct StubController {
        calls: std::sync::Arc<Mutex<Vec<String>>>,
    }

    impl StubController {
        /// Serve it as the controller every exported function dials.
        fn start() -> Self {
            let stub = Self::default();
            let addr = runtime().block_on(async {
                let incoming = TcpIncoming::bind("127.0.0.1:0".parse().unwrap()).unwrap();
                let addr = incoming.local_addr().unwrap();
                tokio::spawn(
                    tonic::transport::Server::builder()
                        .add_service(stub.clone())
                        .serve_with_incoming(incoming),
                );
                addr
            });
            CONTROLLER_ADDR.set(format!("http://{addr}")).unwrap();
            stub
        }

        fn take_calls(&self) -> Vec<String> {
            std::mem::take(&mut *self.calls.lock().unwrap())
        }
    }

    impl tonic::server::NamedService for StubController {
        const NAME: &'static str = "slurm.SlurmController";
    }

    impl Service<http::Request<tonic::body::Body>> for StubController {
        type Response = http::Response<tonic::body::Body>;
        type Error = std::convert::Infallible;
        type Future = std::future::Ready<Result<Self::Response, Self::Error>>;

        fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, request: http::Request<tonic::body::Body>) -> Self::Future {
            let method = request.uri().path().rsplit('/').next().unwrap();
            self.calls.lock().unwrap().push(method.into());
            std::future::ready(Ok(tonic::Status::unimplemented("stub").into_http()))
        }
    }

    #[test]
    fn a_refused_descriptor_never_reaches_the_controller() {
        let controller = StubController::start();
        let mut job_id = 0;

        let no_script = SlurmJobDescMsg::default();
        assert_eq!(slurm_submit_batch_job(&no_script, &mut job_id), -1);
        assert!(controller.take_calls().is_empty());

        assert_eq!(slurm_submit_batch_job(&batch_desc(), &mut job_id), -1);
        assert_eq!(controller.take_calls(), ["SubmitJob"]);
    }

    #[test]
    fn unset_cpus_per_task_is_left_to_the_controller() {
        // slurm.h's NO_VAL16 and INFINITE16 too: its cpus_per_task is a uint16_t.
        for unset in [0, SLURM_NO_VAL, SLURM_INFINITE, 0xfffe, 0xffff] {
            let spec = submitted(&SlurmJobDescMsg {
                cpus_per_task: unset,
                ..batch_desc()
            });
            assert_eq!(spec.cpus_per_task, 1, "{unset:#x}");
            assert!(spec.cpus_per_task_unset, "{unset:#x}");
        }
    }

    #[test]
    fn unset_node_and_task_counts_run_one_task_on_one_node() {
        for unset in [0, SLURM_NO_VAL, SLURM_INFINITE] {
            let spec = submitted(&SlurmJobDescMsg {
                min_nodes: unset,
                num_tasks: unset,
                ..batch_desc()
            });
            assert_eq!((spec.num_nodes, spec.num_tasks), (1, 1), "{unset:#x}");
        }
    }

    #[test]
    fn unset_time_limit_is_left_to_the_partition() {
        for unset in [0, SLURM_NO_VAL, SLURM_INFINITE] {
            let spec = submitted(&SlurmJobDescMsg {
                time_limit: unset,
                ..batch_desc()
            });
            assert_eq!(spec.time_limit, None, "{unset:#x}");
        }
    }

    #[test]
    fn a_priority_is_sent_when_set() {
        let priority = |priority| {
            submitted(&SlurmJobDescMsg {
                priority,
                ..batch_desc()
            })
            .priority
        };
        assert_eq!(priority(500), Some(500));
        for unset in [0, SLURM_NO_VAL, SLURM_INFINITE] {
            assert_eq!(priority(unset), None, "{unset:#x}");
        }
    }

    #[test]
    fn an_initialized_descriptor_runs_one_task_per_node() {
        let mut desc = std::mem::MaybeUninit::<SlurmJobDescMsg>::uninit();
        slurm_init_job_desc_msg(desc.as_mut_ptr());
        let desc = SlurmJobDescMsg {
            script: batch_desc().script,
            min_nodes: 4,
            ..unsafe { desc.assume_init() }
        };
        let spec = submitted(&desc);
        assert_eq!((spec.num_nodes, spec.num_tasks), (4, 4));
        assert_eq!(spec.cpus_per_task, 1);
        assert!(!spec.cpus_per_task_unset);
    }

    #[test]
    fn a_descriptor_builds_the_reference_request() {
        let script = c"#!/bin/sh\ntrue\n";
        let spec = submitted(&SlurmJobDescMsg {
            name: c"reference".as_ptr(),
            partition: c"batch".as_ptr(),
            account: c"research".as_ptr(),
            script: script.as_ptr(),
            work_dir: c"/tmp".as_ptr(),
            min_nodes: 2,
            num_tasks: 4,
            cpus_per_task: 2,
            time_limit: 90,
            ..Default::default()
        });
        // The descriptor has no memory field.
        let reference = JobRequest {
            memory: None,
            ..reference_request(Work::Batch {
                script: script.to_str().unwrap().into(),
                args: Vec::new(),
            })
        };
        assert_eq!(
            serde_json::to_value(spec).unwrap(),
            serde_json::to_value(reference.into_spec().unwrap()).unwrap()
        );
    }
}
