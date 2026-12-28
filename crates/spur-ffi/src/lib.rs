// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! C FFI compatibility shim — libslurm-compat.so
//!
//! Exports extern "C" functions matching a subset of Slurm's libslurm ABI,
//! allowing existing tools that link against libslurm to use Spur instead.

mod types;

use std::cell::Cell;
use std::ffi::{CStr, CString};
use std::future::Future;
use std::os::raw::{c_char, c_int, c_uint};
use std::sync::{mpsc, OnceLock};
use std::time::Duration;

use spur_client::auth::{self, AuthChannel};
use spur_client::spur_config::ControllerEndpoints;
use spur_core::job_request::{JobRequest, Sizing, Work};
use spur_proto::proto::slurm_controller_client::SlurmControllerClient;
use tonic::{Code, Status};

use types::*;

/// How long a call may take, from dialing to the reply. Longer than the 30 seconds a `job_submit`
/// hook may run, so that a submission the controller is still working on is not reported as failed.
const CALL_DEADLINE: Duration = Duration::from_secs(60);

/// The controller every call goes to, found on the first one.
static CONTROLLER: OnceLock<Controller> = OnceLock::new();

struct Controller {
    endpoints: String,
    /// Whether the user or the config names it, rather than the library assuming it.
    named: bool,
}

impl Controller {
    /// `SLURM_CONTROLLER_ADDR`, else the controller the CLI would use, else localhost.
    fn find(
        env: impl Fn(&str) -> Option<String>,
        configured: impl FnOnce() -> Option<ControllerEndpoints>,
    ) -> Self {
        let set = |name| env(name).filter(|addr| !addr.trim().is_empty());
        let named = |endpoints| Self {
            endpoints,
            named: true,
        };
        set("SLURM_CONTROLLER_ADDR")
            .or_else(|| set("SPUR_CONTROLLER_ADDR"))
            .map(named)
            .or_else(|| {
                configured().map(|config| Self {
                    endpoints: config.list,
                    named: config.named,
                })
            })
            .unwrap_or_else(|| Self {
                endpoints: "http://localhost:6817".into(),
                named: false,
            })
    }

    /// The user's credential goes only to a named controller: on an assumed localhost, any local
    /// user may be the one listening.
    async fn client(&self) -> Result<SlurmControllerClient<AuthChannel>, Status> {
        let channel = if self.named {
            auth::connect(&self.endpoints).await
        } else {
            auth::connect_anonymous(&self.endpoints).await
        };
        let channel = channel.map_err(|error| {
            if error.is::<tonic::transport::Error>() {
                Status::unavailable(error.to_string())
            } else {
                // The handshake that comes before minting a credential.
                Status::unauthenticated(error.to_string())
            }
        })?;
        Ok(spur_proto::controller_client(channel))
    }
}

/// Make one call to the controller, or return the error code it failed with. Every exported
/// function that needs one goes through here, so that none is without the user's credential or a
/// deadline.
fn call<T, Reply>(
    rpc: impl FnOnce(SlurmControllerClient<AuthChannel>) -> Reply + Send + 'static,
) -> Result<T, c_int>
where
    T: Send + 'static,
    Reply: Future<Output = Result<T, Status>> + Send,
{
    let reply = within(CALL_DEADLINE, async {
        let controller = CONTROLLER.get_or_init(|| {
            let env = |name: &str| std::env::var(name).ok();
            Controller::find(env, spur_client::spur_config::controller_endpoints)
        });
        rpc(controller.client().await?).await
    });
    match reply {
        Some(reply) => reply.map_err(|status| errnum(&status)),
        None => Err(COMMUNICATION_FAILURE),
    }
}

/// Wait for `call` until `deadline`, because a C caller has no way to give up on it. One of the
/// runtime's timers would not do: minting a credential blocks a thread that may be driving them.
fn within<T: Send + 'static>(
    deadline: Duration,
    call: impl Future<Output = T> + Send + 'static,
) -> Option<T> {
    let (done, outcome) = mpsc::sync_channel(1);
    let task = runtime().spawn(async move {
        let _ = done.send(call.await);
    });
    let outcome = outcome.recv_timeout(deadline);
    task.abort();
    outcome.ok()
}

/// The user running this program, named in requests as the CLI does. A controller that verifies a
/// credential goes by that instead.
struct Caller {
    user: String,
    uid: u32,
    gid: u32,
}

impl Caller {
    /// A uid without an account goes by its number, as in a container that runs as any uid. Asking
    /// for the name may block, on LDAP for one, so do it within the call's deadline.
    #[allow(clippy::result_large_err)]
    fn current() -> Result<Self, Status> {
        let uid = nix::unistd::getuid();
        let account = nix::unistd::User::from_uid(uid)
            .map_err(|error| Status::failed_precondition(format!("name of uid {uid}: {error}")))?;
        Ok(Self {
            user: account.map_or_else(|| uid.to_string(), |account| account.name),
            uid: uid.as_raw(),
            gid: nix::unistd::getgid().as_raw(),
        })
    }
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
/// Returns 0 on success, -1 on error, including a request refused before it is sent. After an
/// error, `slurm_get_errno` tells whether the job may have been accepted all the same.
/// On success, *job_id is set to the assigned job ID.
#[no_mangle]
#[allow(clippy::not_unsafe_ptr_arg_deref)]
pub extern "C" fn slurm_submit_batch_job(
    desc: *const SlurmJobDescMsg,
    job_id: *mut c_uint,
) -> c_int {
    if desc.is_null() || job_id.is_null() {
        return fail(UNSPECIFIED);
    }

    let Ok(mut spec) = job_request(unsafe { &*desc }).into_spec() else {
        return fail(UNSPECIFIED);
    };
    let result = call(move |mut client| async move {
        use spur_proto::proto::SubmitJobRequest;

        let caller = Caller::current()?;
        (spec.user, spec.uid, spec.gid) = (caller.user, caller.uid, caller.gid);
        let resp = client
            .submit_job(SubmitJobRequest {
                spec: Some(spec.to_wire()),
            })
            .await?;

        Ok(resp.into_inner().job_id)
    });

    match result {
        Ok(id) => {
            unsafe { *job_id = id };
            0
        }
        Err(errnum) => fail(errnum),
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
        return fail(UNSPECIFIED);
    }

    let result = call(|mut client| async move {
        use spur_proto::proto::GetJobsRequest;

        let resp = client.get_jobs(GetJobsRequest::default()).await?;

        Ok(resp.into_inner().jobs)
    });

    match result {
        Ok(jobs) => {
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
        Err(errnum) => fail(errnum),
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
        return fail(UNSPECIFIED);
    }

    let result = call(|mut client| async move {
        use spur_proto::proto::GetNodesRequest;

        let resp = client.get_nodes(GetNodesRequest::default()).await?;

        Ok(resp.into_inner().nodes)
    });

    match result {
        Ok(nodes) => {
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
        Err(errnum) => fail(errnum),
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
        return fail(UNSPECIFIED);
    }

    let result = call(|mut client| async move {
        use spur_proto::proto::GetPartitionsRequest;

        let resp = client
            .get_partitions(GetPartitionsRequest::default())
            .await?;

        Ok(resp.into_inner().partitions)
    });

    match result {
        Ok(parts) => {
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
        Err(errnum) => fail(errnum),
    }
}

/// Kill (cancel) a job.
#[no_mangle]
pub extern "C" fn slurm_kill_job(job_id: c_uint, signal: u16, _flags: u16) -> c_int {
    let result = call(move |mut client| async move {
        use spur_proto::proto::CancelJobRequest;

        client
            .cancel_job(CancelJobRequest {
                job_id,
                signal: signal as i32,
                user: Caller::current()?.user,
            })
            .await?;

        Ok(())
    });

    match result {
        Ok(()) => 0,
        Err(errnum) => fail(errnum),
    }
}

// ============================================================
// Error Handling
// ============================================================

thread_local! {
    /// Per thread, as `errno` is: a call on another thread must not change why this one's failed.
    static LAST_ERRNO: Cell<c_int> = const { Cell::new(0) };
}

/// Refused, or given up before anything was sent.
const UNSPECIFIED: c_int = -1;
/// No definite answer, so the controller may still have done what it was asked.
const COMMUNICATION_FAILURE: c_int = -8;
const PERMISSION_DENIED: c_int = -10;

/// What an exported function returns when it fails. `slurm_get_errno` gives the reason.
fn fail(errnum: c_int) -> c_int {
    slurm_seterrno(errnum);
    -1
}

fn errnum(status: &Status) -> c_int {
    match status.code() {
        Code::Unauthenticated | Code::PermissionDenied => PERMISSION_DENIED,
        // Some of these the controller sends itself, when it gave up on a write that may yet apply.
        _ if spur_proto::controller_rpc_retryable(status) => COMMUNICATION_FAILURE,
        _ => UNSPECIFIED,
    }
}

static ERROR_STRINGS: &[&CStr] = &[
    c"Success",                           // 0
    c"Unspecified error",                 // -1
    c"Invalid job id",                    // -2
    c"Invalid job id specified",          // -3
    c"Invalid node name specified",       // -4
    c"Invalid partition name specified",  // -5
    c"Job already completed",             // -6
    c"Job already completing",            // -7
    c"Communication failure",             // -8
    c"Out of memory",                     // -9
    c"Permission denied",                 // -10
    c"Node not available",                // -11
    c"Already done",                      // -12
    c"Requested node config unavailable", // -13
    c"Job pending",                       // -14
];

fn error_text(errnum: c_int) -> &'static CStr {
    usize::try_from(-i64::from(errnum))
        .ok()
        .and_then(|index| ERROR_STRINGS.get(index).copied())
        .unwrap_or(c"Unspecified error")
}

/// Get a human-readable error string for a Slurm error code.
#[no_mangle]
pub extern "C" fn slurm_strerror(errnum: c_int) -> *const c_char {
    error_text(errnum).as_ptr()
}

/// Get why the last call that failed on this thread did. A call that succeeds leaves it as it was.
#[no_mangle]
pub extern "C" fn slurm_get_errno() -> c_int {
    LAST_ERRNO.get()
}

/// Set the Slurm error code of this thread.
#[no_mangle]
pub extern "C" fn slurm_seterrno(errnum: c_int) {
    LAST_ERRNO.set(errnum);
}

/// Print a Slurm error message to stderr.
#[no_mangle]
#[allow(clippy::not_unsafe_ptr_arg_deref)]
pub extern "C" fn slurm_perror(msg: *const c_char) {
    let prefix = c_str_to_string(msg);
    let text = error_text(slurm_get_errno()).to_string_lossy();
    eprintln!("{prefix}: {text}");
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
    use prost::Message;
    use spur_core::job::JobSpec;
    use spur_core::job_request::reference_request;
    use spur_proto::proto::{CancelJobRequest, SubmitJobRequest};
    use std::pin::Pin;
    use std::sync::Mutex;
    use std::task::{Context, Poll};
    use tonic::codegen::{http, Body, Service};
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

    const TOKEN: &str = "ffi-test-token";

    struct Call {
        method: String,
        authorization: Option<String>,
        body: Vec<u8>,
    }

    impl Call {
        fn request<T: Message + Default>(&self) -> T {
            // gRPC puts a flag and a length before the message.
            T::decode(&self.body[5..]).unwrap()
        }
    }

    /// A controller that records every call and fails it, as one that implements none unless told
    /// otherwise.
    #[derive(Clone, Default)]
    struct StubController {
        calls: std::sync::Arc<Mutex<Vec<Call>>>,
        answer: std::sync::Arc<Mutex<Option<tonic::Code>>>,
    }

    impl StubController {
        /// The controller every exported function dials. The library reads its address once per
        /// process, so tests share one and take turns by holding the guard.
        fn exclusive() -> std::sync::MutexGuard<'static, Self> {
            static STUB: OnceLock<Mutex<StubController>> = OnceLock::new();
            let stub = STUB.get_or_init(|| Mutex::new(Self::start())).lock();
            let stub = stub.unwrap_or_else(|failed_test| failed_test.into_inner());
            stub.take_calls();
            *stub.answer.lock().unwrap() = None;
            stub
        }

        fn answer_with(&self, code: tonic::Code) {
            *self.answer.lock().unwrap() = Some(code);
        }

        fn start() -> Self {
            // A credential of the test's own, whatever this host's config and token file say.
            // SAFETY: only the calls these tests make, which come later, read these variables.
            unsafe {
                std::env::set_var("SPUR_CONF", "/nonexistent/spur.conf");
                std::env::set_var("SPUR_AUTH_PLUGIN", "jwt");
                std::env::set_var(spur_client::auth::TOKEN_ENV, TOKEN);
            }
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
            let controller = Controller {
                endpoints: format!("http://{addr}"),
                named: true,
            };
            assert!(CONTROLLER.set(controller).is_ok(), "found once per process");
            stub
        }

        fn take_calls(&self) -> Vec<Call> {
            std::mem::take(&mut *self.calls.lock().unwrap())
        }
    }

    impl tonic::server::NamedService for StubController {
        const NAME: &'static str = "slurm.SlurmController";
    }

    impl Service<http::Request<tonic::body::Body>> for StubController {
        type Response = http::Response<tonic::body::Body>;
        type Error = std::convert::Infallible;
        type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

        fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, request: http::Request<tonic::body::Body>) -> Self::Future {
            let calls = self.calls.clone();
            let answer = self.answer.lock().unwrap();
            let answer = answer.unwrap_or(tonic::Code::Unimplemented);
            Box::pin(async move {
                let header = request.headers().get("authorization");
                let mut call = Call {
                    method: request.uri().path().rsplit('/').next().unwrap().into(),
                    authorization: header.map(|value| value.to_str().unwrap().into()),
                    body: Vec::new(),
                };
                let mut body = request.into_body();
                while let Some(Ok(frame)) =
                    std::future::poll_fn(|cx| Pin::new(&mut body).poll_frame(cx)).await
                {
                    call.body.extend(frame.into_data().unwrap_or_default());
                }
                calls.lock().unwrap().push(call);
                Ok(tonic::Status::new(answer, "stub").into_http())
            })
        }
    }

    /// A program has to know whether a job it could not submit may exist all the same.
    #[test]
    fn a_failed_submission_tells_a_refusal_from_no_answer() {
        let controller = StubController::exclusive();
        for (answer, errnum) in [
            (tonic::Code::InvalidArgument, -1),
            (tonic::Code::FailedPrecondition, -1),
            (tonic::Code::Unauthenticated, -10),
            (tonic::Code::PermissionDenied, -10),
            (tonic::Code::Unavailable, -8),
            // The controller answers this when it gave up on a write that may still be applied.
            (tonic::Code::Internal, -8),
        ] {
            controller.answer_with(answer);
            assert_eq!(slurm_submit_batch_job(&batch_desc(), &mut 0), -1);
            assert_eq!(slurm_get_errno(), errnum, "{answer:?}");
        }
    }

    #[test]
    fn every_function_that_fails_says_why() {
        use std::ptr::{null, null_mut};

        let controller = StubController::exclusive();
        controller.answer_with(tonic::Code::PermissionDenied);
        let no_script = SlurmJobDescMsg::default();
        let denied = -10;
        let refused = -1;
        let failures: [(c_int, &dyn Fn() -> c_int); 11] = [
            (denied, &|| slurm_submit_batch_job(&batch_desc(), &mut 0)),
            (denied, &|| slurm_load_jobs(0, &mut null_mut(), 0)),
            (denied, &|| slurm_load_node(0, &mut null_mut(), 0)),
            (denied, &|| slurm_load_partitions(0, &mut null_mut(), 0)),
            (denied, &|| slurm_kill_job(1, 0, 0)),
            (refused, &|| slurm_submit_batch_job(&no_script, &mut 0)),
            (refused, &|| slurm_submit_batch_job(null(), &mut 0)),
            (refused, &|| {
                slurm_submit_batch_job(&batch_desc(), null_mut())
            }),
            (refused, &|| slurm_load_jobs(0, null_mut(), 0)),
            (refused, &|| slurm_load_node(0, null_mut(), 0)),
            (refused, &|| slurm_load_partitions(0, null_mut(), 0)),
        ];
        for (index, (errnum, fails)) in failures.iter().enumerate() {
            slurm_seterrno(0);
            assert_eq!(fails(), -1, "failure {index}");
            assert_eq!(slurm_get_errno(), *errnum, "failure {index}");
        }
    }

    #[test]
    fn a_failure_on_another_thread_does_not_change_the_reason() {
        slurm_seterrno(-8);
        std::thread::spawn(|| slurm_seterrno(-1)).join().unwrap();
        assert_eq!(slurm_get_errno(), -8);
    }

    #[test]
    fn an_unreachable_controller_is_a_communication_failure() {
        let unreachable = Controller {
            endpoints: "http://127.0.0.1:1".into(),
            named: false,
        };
        let failure = runtime().block_on(unreachable.client()).err().unwrap();
        assert_eq!(errnum(&failure), -8);
    }

    #[test]
    fn a_refused_descriptor_never_reaches_the_controller() {
        let controller = StubController::exclusive();
        let mut job_id = 0;

        let no_script = SlurmJobDescMsg::default();
        assert_eq!(slurm_submit_batch_job(&no_script, &mut job_id), -1);
        assert!(controller.take_calls().is_empty());

        assert_eq!(slurm_submit_batch_job(&batch_desc(), &mut job_id), -1);
        assert_eq!(controller.take_calls().len(), 1);
    }

    #[test]
    fn localhost_is_assumed_only_when_no_controller_is_named() {
        let find = |env: &[(&str, &str)], configured: Option<(&str, bool)>| {
            let found = Controller::find(
                |name| {
                    let set = env.iter().find(|(key, _)| *key == name);
                    set.map(|(_, addr)| addr.to_string())
                },
                || {
                    configured.map(|(list, named)| ControllerEndpoints {
                        list: list.into(),
                        named,
                    })
                },
            );
            (found.endpoints, found.named)
        };
        let named = |endpoints: &str| (endpoints.to_string(), true);
        let slurm = ("SLURM_CONTROLLER_ADDR", "http://slurm:6817");
        let spur = ("SPUR_CONTROLLER_ADDR", "http://spur:6817");
        let hosts = "http://ctl-1:6817,http://ctl-2:6817";
        let configured = (hosts, true);

        assert_eq!(find(&[slurm, spur], Some(configured)), named(slurm.1));
        assert_eq!(find(&[spur], Some(configured)), named(spur.1));
        assert_eq!(find(&[], Some(configured)), named(hosts));
        let blank = [("SLURM_CONTROLLER_ADDR", ""), ("SPUR_CONTROLLER_ADDR", " ")];
        assert_eq!(find(&blank, Some(configured)), named(hosts));
        // A config that sets no hosts, on a port of its own.
        let unset = "http://localhost:7000";
        assert_eq!(find(&[], Some((unset, false))), (unset.to_string(), false));
        assert_eq!(
            find(&[], None),
            ("http://localhost:6817".to_string(), false)
        );
    }

    #[test]
    fn an_assumed_controller_gets_no_credential() {
        let controller = StubController::exclusive();
        let assumed = Controller {
            endpoints: CONTROLLER.get().unwrap().endpoints.clone(),
            named: false,
        };
        runtime().block_on(async {
            let mut client = assumed.client().await.unwrap();
            let request = spur_proto::proto::GetNodesRequest::default();
            client.get_nodes(request).await.unwrap_err();
        });
        let calls = controller.take_calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].authorization, None);
    }

    #[test]
    fn a_call_that_gets_no_answer_fails() {
        let soon = Duration::from_millis(10);
        assert_eq!(within(soon, std::future::pending::<()>()), None);
        assert_eq!(within(CALL_DEADLINE, async { 7 }), Some(7));
    }

    /// As minting a credential does when the mint hangs. Every thread of the runtime is blocked.
    #[test]
    fn a_call_that_blocks_its_thread_fails_at_the_deadline() {
        let (release, blocked) = mpsc::channel::<()>();
        let blocked = std::sync::Arc::new(Mutex::new(blocked));
        for _ in 0..=runtime().metrics().num_workers() {
            let blocked = blocked.clone();
            let call = async move { blocked.lock().unwrap().recv().ok() };
            assert_eq!(within(Duration::from_millis(10), call), None);
        }
        drop(release);
    }

    #[test]
    fn a_program_may_call_from_a_runtime_of_its_own() {
        let controller = StubController::exclusive();
        let own = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        own.block_on(async { slurm_kill_job(1, 0, 0) });
        assert_eq!(controller.take_calls().len(), 1);
    }

    /// Like one that runs into the deadline, it may have reached the controller.
    #[test]
    fn a_call_that_panics_fails_without_an_answer() {
        let _controller = StubController::exclusive();
        let outcome = call::<(), _>(|_| async { panic!("not across the C boundary") });
        assert_eq!(outcome, Err(-8));
    }

    #[test]
    fn every_call_carries_the_callers_credential() {
        let controller = StubController::exclusive();

        slurm_submit_batch_job(&batch_desc(), &mut 0);
        slurm_load_jobs(0, &mut std::ptr::null_mut(), 0);
        slurm_load_node(0, &mut std::ptr::null_mut(), 0);
        slurm_load_partitions(0, &mut std::ptr::null_mut(), 0);
        slurm_kill_job(1, 0, 0);

        let calls = controller.take_calls();
        let methods: Vec<&str> = calls.iter().map(|call| call.method.as_str()).collect();
        assert_eq!(
            methods,
            [
                "SubmitJob",
                "GetJobs",
                "GetNodes",
                "GetPartitions",
                "CancelJob"
            ]
        );
        for call in &calls {
            let bearer = format!("Bearer {TOKEN}");
            assert_eq!(call.authorization, Some(bearer), "{}", call.method);
        }
    }

    /// Without a credential the controller goes by the name in the request, and takes a call that
    /// has none for one of the cluster's own daemons, which may cancel any job.
    #[test]
    fn a_request_names_the_user_running_the_program() {
        let controller = StubController::exclusive();
        let uid = nix::unistd::getuid();
        let account = nix::unistd::User::from_uid(uid).unwrap();
        let user = account.map_or_else(|| uid.to_string(), |account| account.name);

        slurm_submit_batch_job(&batch_desc(), &mut 0);
        slurm_kill_job(7, 9, 0);

        let calls = controller.take_calls();
        let submitted = calls[0].request::<SubmitJobRequest>().spec.unwrap();
        assert_eq!(
            (submitted.user, submitted.uid, submitted.gid),
            (user.clone(), uid.as_raw(), nix::unistd::getgid().as_raw())
        );
        let cancel = calls[1].request::<CancelJobRequest>();
        assert_eq!((cancel.job_id, cancel.signal), (7, 9));
        assert_eq!(cancel.user, user);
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

    #[test]
    fn an_error_text_ends_where_c_expects_it_to() {
        let text = |errnum| unsafe { CStr::from_ptr(slurm_strerror(errnum)) };
        assert_eq!(text(0), c"Success");
        assert_eq!(text(-8), c"Communication failure");
        assert_eq!(text(-14), c"Job pending");
        for unknown in [1, -15, c_int::MIN] {
            assert_eq!(text(unknown), c"Unspecified error", "{unknown}");
        }
    }
}
