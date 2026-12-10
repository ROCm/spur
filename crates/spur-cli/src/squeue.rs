// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use anyhow::{Context, Result};
use clap::Parser;
use spur_proto::proto::GetJobsRequest;

use crate::format_engine::{
    self, SPEC_K8S_API, SPEC_K8S_CLUSTER, SPEC_K8S_CONTROL_PLANE, SPEC_K8S_PHASE,
};
use crate::timefmt::format_timestamp;

/// View information about jobs in the scheduling queue.
#[derive(Parser, Debug)]
// -h is squeue's --noheader (Slurm convention), so disable clap's auto -h and
// re-add --help below as long-only.
#[command(
    name = "squeue",
    about = "View the job queue",
    disable_help_flag = true
)]
pub struct SqueueArgs {
    /// Show only jobs for this user
    #[arg(short = 'u', long)]
    pub user: Option<String>,

    /// Show only your own jobs (same as -u with your username)
    #[arg(long, overrides_with = "user")]
    pub me: bool,

    /// Show only jobs in this partition
    #[arg(short = 'p', long)]
    pub partition: Option<String>,

    /// Show only jobs in these states (comma-separated)
    #[arg(short = 't', long)]
    pub states: Option<String>,

    /// Accepted for Slurm compatibility (hidden no-op)
    #[arg(long, hide = true)]
    pub only_job_state: bool,

    /// Show only these job IDs (comma-separated)
    #[arg(short = 'j', long)]
    pub jobs: Option<String>,

    /// Show only this account
    #[arg(short = 'A', long)]
    pub account: Option<String>,

    /// Show only jobs with this name
    #[arg(short = 'n', long)]
    pub name: Option<String>,

    /// Show only jobs allocated on these nodes (hostlist expression)
    #[arg(short = 'w', long = "nodelist")]
    pub nodelist: Option<String>,

    /// Show only jobs with this QOS (comma-separated list)
    #[arg(short = 'q', long)]
    pub qos: Option<String>,

    /// Show only jobs in these reservations (comma-separated list)
    #[arg(short = 'R', long)]
    pub reservation: Option<String>,

    /// Output format string
    #[arg(short = 'o', long)]
    pub format: Option<String>,

    /// Output format using field names, comma-separated: type[:[.][size][suffix]].
    /// Mutually exclusive with -o/--format (Slurm rejects combining the two).
    #[arg(short = 'O', long = "Format", conflicts_with = "format")]
    pub format2: Option<String>,

    /// Long format (more columns)
    #[arg(short = 'l', long)]
    pub long: bool,

    /// Don't print header
    #[arg(short = 'h', long)]
    pub noheader: bool,

    /// Accepted for Slurm compatibility; has no effect
    #[arg(long)]
    pub noconvert: bool,

    /// Print help
    #[arg(long, action = clap::ArgAction::Help)]
    pub help: Option<bool>,

    /// Sort by field(s), comma-separated, each optionally prefixed with + (asc) or - (desc)
    #[arg(short = 'S', long, allow_hyphen_values = true)]
    pub sort: Option<String>,

    /// Report pending jobs' projected start times, soonest first
    #[arg(long)]
    pub start: bool,

    /// Show only Kubernetes cluster jobs, with the cluster's name, phase and control-plane nodes
    #[arg(long)]
    pub k8s: bool,

    /// Controller address
    #[arg(
        long,
        env = "SPUR_CONTROLLER_ADDR",
        default_value = "http://localhost:6817"
    )]
    pub controller: String,
}

/// Slurm's `--start` layout, trading the runtime column for the projected
/// start and the nodes the scheduler is holding.
const START_FORMAT: &str = "%.18i %.9P %.8j %.8u %.2t %.19S %.6D %20Y %R";

/// The default layout plus the cluster columns; NODELIST(REASON) gets a
/// minimum width so the trailing columns line up.
const DEFAULT_CLUSTER_FORMAT: &str = "%.18i %.9P %.8j %.8u %.2t %10M %6D %-20R %-20@ %^";
const LONG_FORMAT: &str = "%.18i %.9P %.8j %.8u %.8T %.10M %.9l %.6D %R";
const LONG_CLUSTER_FORMAT: &str = "%.18i %.9P %.8j %.8u %.8T %.10M %.9l %.6D %-20R %-20@ %^";
const K8S_FORMAT: &str = "%.18i %.9P %.8j %.8u %.2t %10M %6D %-20@ %-12^ %-20& %R";
const LONG_K8S_FORMAT: &str = "%.18i %.9P %.8j %.8u %.8T %.10M %.9l %.6D %-20@ %-12^ %-20& %R";

/// The layout for a run without `-o`/`-O`: the columns to print, and the
/// extended columns to print instead when a listed job is a cluster job. Only
/// the default and `--long` layouts extend; `--start` is a different question
/// and wins over `--k8s`.
fn layout_formats(args: &SqueueArgs) -> (&'static str, Option<&'static str>) {
    match (args.start, args.k8s, args.long) {
        (true, ..) => (START_FORMAT, None),
        (_, true, true) => (LONG_K8S_FORMAT, None),
        (_, true, false) => (K8S_FORMAT, None),
        (_, _, true) => (LONG_FORMAT, Some(LONG_CLUSTER_FORMAT)),
        (_, _, false) => (
            format_engine::SQUEUE_DEFAULT_FORMAT,
            Some(DEFAULT_CLUSTER_FORMAT),
        ),
    }
}

pub async fn main() -> Result<()> {
    main_with_args(std::env::args().collect()).await
}

/// The resolved output columns, state filter, sort order, and user filter a
/// run reduces to, all computed before any network I/O so a bad spec surfaces
/// its own error rather than a connect failure. `-O`/`--Format` is resolved
/// here too, so the choice between the `%`-form and the field-name form lives
/// in one place.
#[derive(Debug)]
struct QueryPlan {
    fields: Vec<format_engine::FormatToken>,
    /// The layout to use instead of `fields` when a listed job is a cluster
    /// job; `None` when the layout never changes.
    cluster_fields: Option<Vec<format_engine::FormatToken>>,
    k8s_only: bool,
    noheader: bool,
    states: Vec<spur_proto::proto::JobState>,
    /// `-t` named only `CONFIGURING`, which no Spur job enters.
    matches_nothing: bool,
    sort_keys: Vec<SortKey>,
    user: String,
}

impl QueryPlan {
    /// Scripts pass `-h` and parse the last field, so the plain layout is kept
    /// there rather than gaining trailing columns.
    fn fields_for(&self, jobs: &[spur_proto::proto::JobInfo]) -> &[format_engine::FormatToken] {
        match &self.cluster_fields {
            Some(extended) if !self.noheader && jobs.iter().any(is_cluster_job) => extended,
            _ => &self.fields,
        }
    }
}

fn is_cluster_job(job: &spur_proto::proto::JobInfo) -> bool {
    job.k8s.is_some()
}

/// `--start` supplies a default format, state filter, and sort order; each is
/// still overridable by passing the corresponding flag explicitly.
///
/// `current_user` runs only for `--me`, so a host that cannot resolve the
/// caller's name still serves every other query.
fn plan_query(
    args: &SqueueArgs,
    current_user: impl FnOnce() -> Result<String>,
) -> Result<QueryPlan> {
    // -O/--Format selects columns by field name; it cannot be combined with the
    // %-form (clap enforces the conflict), and it overrides the --long/--start
    // and --k8s layouts and turns off the cluster-column extension.
    let (plain, extended) = layout_formats(args);
    let fields = if let Some(f2) = args.format2.as_deref() {
        format_engine::parse_format2(f2, &squeue_field_spec, &format_engine::squeue_header)
            .map_err(|e| {
                anyhow::anyhow!(
                    "{e}\nSupported -O/--Format fields: {}",
                    SUPPORTED_O_FIELDS.join(", ")
                )
            })?
    } else {
        let fmt = args.format.as_deref().unwrap_or(plain);
        format_engine::parse_format(fmt, &format_engine::squeue_header)
    };
    let explicit_columns = args.format.is_some() || args.format2.is_some();
    let cluster_fields = extended
        .filter(|_| !explicit_columns)
        .map(|fmt| format_engine::parse_format(fmt, &format_engine::squeue_header));

    // Slurm's CONFIGURING (nodes still booting) is accepted for compatibility; no
    // Spur job enters it, so it is dropped and, alone, matches no job.
    let requested = args.states.as_deref().map(|s| {
        let kept: Vec<_> = s
            .split(',')
            .filter(|t| !matches!(t.trim().to_uppercase().as_str(), "CF" | "CONFIGURING"))
            .collect();
        (kept.len() < s.split(',').count(), kept.join(","))
    });
    let matches_nothing = matches!(&requested, Some((true, kept)) if kept.trim().is_empty());
    let states = match requested {
        _ if matches_nothing => Vec::new(),
        Some((_, s)) => parse_states_arg(&s)?,
        None if args.start => vec![spur_proto::proto::JobState::JobPending],
        None => default_squeue_states(),
    };

    let sort_keys = match args.sort.as_deref() {
        Some(s) => parse_sort_arg(s)?,
        None if args.start => vec![SortKey {
            spec: 'S',
            descending: false,
        }],
        None => default_sort_keys(),
    };

    let user = if args.me {
        current_user()?
    } else {
        args.user.clone().unwrap_or_default()
    };

    Ok(QueryPlan {
        fields,
        cluster_fields,
        k8s_only: args.k8s,
        noheader: args.noheader,
        states,
        matches_nothing,
        sort_keys,
        user,
    })
}

pub async fn main_with_args(args: Vec<String>) -> Result<()> {
    let args = crate::clap_exit::parse_or_exit::<SqueueArgs>(&args);

    let plan = plan_query(&args, crate::interactive::current_user)?;

    let job_ids = args
        .jobs
        .as_deref()
        .map(crate::job_id_arg::parse_job_ids)
        .transpose()?
        .unwrap_or_default();

    // Expand the -w node filter before any network I/O so a bad hostlist
    // surfaces its own error rather than a downstream connect failure.
    let nodes = match args.nodelist.as_deref() {
        Some(s) => expand_node_filter(s)?,
        None => Vec::new(),
    };

    // Connect and fetch
    let channel = crate::authclient::connect(&args.controller)
        .await
        .context("failed to connect to spurctld")?;
    let mut client = spur_proto::controller_client(channel);
    crate::resource_opts::require_k8s_job_capability(&mut client, plan.k8s_only).await?;

    if plan.matches_nothing {
        render_lines(&plan, &[])
            .iter()
            .for_each(|line| println!("{line}"));
        return Ok(());
    }

    let response = client
        .get_jobs(GetJobsRequest {
            states: plan.states.iter().map(|s| *s as i32).collect(),
            user: plan.user.clone(),
            partition: args.partition.unwrap_or_default(),
            account: args.account.unwrap_or_default(),
            job_ids,
            name: args.name.unwrap_or_default(),
            nodes,
            qos: args.qos.unwrap_or_default(),
            reservation: args.reservation.unwrap_or_default(),
            k8s_only: plan.k8s_only,
            ..Default::default()
        })
        .await
        .context("failed to get jobs")?;

    let jobs = prepare_jobs(&plan, response.into_inner().jobs);
    for line in render_lines(&plan, &jobs) {
        println!("{line}");
    }

    Ok(())
}

/// Applies the client-side filter and sort. `--k8s` is re-checked here so the
/// output is right even when an older controller ignored `k8s_only`.
fn prepare_jobs(
    plan: &QueryPlan,
    mut jobs: Vec<spur_proto::proto::JobInfo>,
) -> Vec<spur_proto::proto::JobInfo> {
    if plan.k8s_only {
        jobs.retain(is_cluster_job);
    }
    sort_jobs(&mut jobs, &plan.sort_keys);
    jobs
}

fn render_lines(plan: &QueryPlan, jobs: &[spur_proto::proto::JobInfo]) -> Vec<String> {
    let fields = plan.fields_for(jobs);
    let header = (!plan.noheader).then(|| format_engine::format_header(fields));
    let rows = jobs
        .iter()
        .map(|job| format_engine::format_row(fields, &|spec| resolve_job_field(job, spec)));
    header.into_iter().chain(rows).collect()
}

fn resolve_job_field(job: &spur_proto::proto::JobInfo, spec: char) -> String {
    match spec {
        'i' => job.job_id.to_string(),
        'j' | 'n' => job.name.clone(),
        'u' => job.user.clone(),
        'P' => job.partition.clone(),
        't' => state_code(job.state),
        'T' => state_name(job.state),
        'M' => format_runtime(job),
        'l' => format_time_limit(job),
        'L' => {
            let secs = time_left_secs(job);
            if secs == i64::MAX {
                "UNLIMITED".into()
            } else {
                format_duration_hms(secs.max(0))
            }
        }
        'D' => job.num_nodes.to_string(),
        'R' => {
            if job.state == spur_proto::proto::JobState::JobPending as i32 {
                format!("({})", job.state_reason)
            } else {
                job.nodelist.clone()
            }
        }
        'C' => job.cpus_per_task.to_string(),
        'N' => job.nodelist.clone(),
        'a' => job.account.clone(),
        'p' => job.priority.to_string(),
        'Q' => job.priority.to_string(),
        'q' => job.qos.clone(),
        'r' => crate::exit_fmt::render_reason(&job.state_reason, job.exit_signal),
        'Z' => job.work_dir.clone(),
        'o' => job.command.clone(),
        'S' => format_timestamp(crate::jobtime::effective_start(job)),
        'V' => format_timestamp(job.submit_time.as_ref()),
        'v' => job.reservation.clone(),
        'e' => format_timestamp(crate::jobtime::effective_end(job).as_ref()),
        'Y' => {
            if job.sched_nodelist.is_empty() {
                "(null)".into()
            } else {
                job.sched_nodelist.clone()
            }
        }
        'k' => job.comment.clone(),
        // Parent array job id for array tasks; the job's own id otherwise
        // (array_job_id is 0 for non-array jobs).
        'A' => {
            let id = if job.array_job_id != 0 {
                job.array_job_id
            } else {
                job.job_id
            };
            id.to_string()
        }
        // Generic resources (GRES) requested, e.g. "gpu:8" or "gpu:mi300x:4/node".
        'b' => {
            if job.req_gpus_detail.is_empty() {
                "N/A".into()
            } else {
                job.req_gpus_detail.clone()
            }
        }
        // Whether this run took borrowed capacity, and so may be reclaimed for a
        // job that holds a quota claim on it.
        'W' => if job.idle_fill { "yes" } else { "no" }.into(),
        SPEC_K8S_CLUSTER | SPEC_K8S_PHASE | SPEC_K8S_CONTROL_PLANE | SPEC_K8S_API => {
            resolve_cluster_field(job, spec)
        }
        _ => "?".into(),
    }
}

/// Empty for an ordinary job; `-` for a cluster value the controller has not
/// filled in yet.
fn resolve_cluster_field(job: &spur_proto::proto::JobInfo, spec: char) -> String {
    let Some(cluster) = job.k8s.as_ref() else {
        return String::new();
    };
    let value = match spec {
        SPEC_K8S_CLUSTER => cluster.name.clone(),
        SPEC_K8S_PHASE => cluster.phase.clone(),
        SPEC_K8S_CONTROL_PLANE => spur_core::hostlist::compress(&cluster.control_plane_nodes),
        SPEC_K8S_API => cluster.api_endpoint.clone(),
        _ => return "?".into(),
    };
    if value.is_empty() {
        "-".into()
    } else {
        value
    }
}

/// One field in a sort spec, with direction.
#[derive(Debug, Clone, Copy, PartialEq)]
struct SortKey {
    spec: char,
    descending: bool,
}

/// Slurm's documented default job sort: partition asc, state asc, priority desc.
/// A trailing jobid asc keeps equal-priority jobs deterministically ordered.
fn default_sort_keys() -> Vec<SortKey> {
    vec![
        SortKey {
            spec: 'P',
            descending: false,
        },
        SortKey {
            spec: 't',
            descending: false,
        },
        SortKey {
            spec: 'p',
            descending: true,
        },
        SortKey {
            spec: 'i',
            descending: false,
        },
    ]
}

/// Parse `-S` / `--sort`: comma-separated fields, each optionally prefixed with
/// `+` (asc, default) or `-` (desc). Reuses the format-spec letters.
fn parse_sort_arg(s: &str) -> Result<Vec<SortKey>> {
    let mut keys = Vec::new();
    for token in s.split(',').map(str::trim).filter(|t| !t.is_empty()) {
        let (descending, rest) = match token.strip_prefix('-') {
            Some(r) => (true, r),
            None => (false, token.strip_prefix('+').unwrap_or(token)),
        };
        let mut chars = rest.chars();
        let spec = match (chars.next(), chars.next()) {
            (Some(c), None) => c,
            _ => anyhow::bail!("Invalid sort specification: {token}"),
        };
        // The cluster columns use punctuation specs that exist only for `-o`/`-O`.
        if !spec.is_ascii_alphabetic() || format_engine::squeue_header(spec) == "?" {
            anyhow::bail!("Invalid sort specification: {token}");
        }
        keys.push(SortKey { spec, descending });
    }
    if keys.is_empty() {
        anyhow::bail!("Invalid sort specification: (empty)");
    }
    Ok(keys)
}

fn sort_jobs(jobs: &mut [spur_proto::proto::JobInfo], keys: &[SortKey]) {
    jobs.sort_by(|a, b| {
        for key in keys {
            let ord = compare_field(a, b, key.spec);
            let ord = if key.descending { ord.reverse() } else { ord };
            if ord != std::cmp::Ordering::Equal {
                return ord;
            }
        }
        std::cmp::Ordering::Equal
    });
}

/// Compare two jobs on a single field. Numeric fields compare numerically;
/// timestamps by epoch seconds; everything else lexically on the rendered value.
fn compare_field(
    a: &spur_proto::proto::JobInfo,
    b: &spur_proto::proto::JobInfo,
    spec: char,
) -> std::cmp::Ordering {
    match spec {
        'i' | 'A' => a.job_id.cmp(&b.job_id),
        'p' | 'Q' => a.priority.cmp(&b.priority),
        'D' => a.num_nodes.cmp(&b.num_nodes),
        'C' => a.cpus_per_task.cmp(&b.cpus_per_task),
        't' | 'T' => state_sort_rank(a.state).cmp(&state_sort_rank(b.state)),
        'M' => run_time_secs(a).cmp(&run_time_secs(b)),
        'l' => time_limit_secs(a).cmp(&time_limit_secs(b)),
        'L' => time_left_secs(a).cmp(&time_left_secs(b)),
        // An unprojected job sorts last rather than at the epoch, so `--start`
        // leads with the jobs the scheduler can actually place.
        'S' => start_sort_secs(a).cmp(&start_sort_secs(b)),
        'V' => ts_secs(a.submit_time.as_ref()).cmp(&ts_secs(b.submit_time.as_ref())),
        'e' => end_sort_secs(a).cmp(&end_sort_secs(b)),
        'P' => a.partition.cmp(&b.partition),
        'u' => a.user.cmp(&b.user),
        'j' | 'n' => a.name.cmp(&b.name),
        'a' => a.account.cmp(&b.account),
        'q' => a.qos.cmp(&b.qos),
        _ => resolve_job_field(a, spec).cmp(&resolve_job_field(b, spec)),
    }
}

fn state_sort_rank(state: i32) -> u8 {
    spur_core::job::JobState::from_proto_i32(state)
        .map(|s| s.sort_rank())
        .unwrap_or(u8::MAX)
}

fn run_time_secs(job: &spur_proto::proto::JobInfo) -> i64 {
    job.run_time.as_ref().map(|d| d.seconds).unwrap_or(0)
}

fn time_limit_secs(job: &spur_proto::proto::JobInfo) -> i64 {
    job.time_limit
        .as_ref()
        .map(|d| d.seconds)
        .unwrap_or(i64::MAX)
}

fn ts_secs(ts: Option<&prost_types::Timestamp>) -> i64 {
    ts.map(|t| t.seconds).unwrap_or(0)
}

fn start_sort_secs(job: &spur_proto::proto::JobInfo) -> i64 {
    crate::jobtime::effective_start(job)
        .map(|t| t.seconds)
        .unwrap_or(i64::MAX)
}

fn end_sort_secs(job: &spur_proto::proto::JobInfo) -> i64 {
    crate::jobtime::effective_end(job)
        .map(|t| t.seconds)
        .unwrap_or(i64::MAX)
}

/// Unlimited time limit sorts last, matching `-S L`.
fn time_left_secs(job: &spur_proto::proto::JobInfo) -> i64 {
    let limit = time_limit_secs(job);
    if limit == i64::MAX {
        return i64::MAX;
    }
    limit.saturating_sub(run_time_secs(job))
}

fn state_code(state: i32) -> String {
    spur_core::job::JobState::from_proto_i32(state)
        .map(|s| s.code().to_string())
        .unwrap_or_else(|| "?".into())
}

fn state_name(state: i32) -> String {
    spur_core::job::JobState::from_proto_i32(state)
        .map(|s| s.display().to_string())
        .unwrap_or_else(|| "UNKNOWN".into())
}

/// Default `squeue` states when `-t` is omitted: PD, R, S, CG (Slurm parity —
/// suspended jobs remain visible in the default view).
fn default_squeue_states() -> Vec<spur_proto::proto::JobState> {
    vec![
        spur_proto::proto::JobState::JobPending,
        spur_proto::proto::JobState::JobRunning,
        spur_proto::proto::JobState::JobSuspended,
        spur_proto::proto::JobState::JobCompleting,
    ]
}

/// Parse a comma-separated job state filter. Whole-string `all` means no state filter.
/// Unknown tokens are rejected (Slurm exits with an error rather than showing all jobs).
pub(crate) fn parse_states_arg(s: &str) -> Result<Vec<spur_proto::proto::JobState>> {
    use spur_core::job::JobState;

    let trimmed = s.trim();
    if trimmed.eq_ignore_ascii_case("all") {
        return Ok(Vec::new());
    }

    let tokens: Vec<&str> = trimmed
        .split(',')
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .collect();

    if tokens.is_empty() {
        anyhow::bail!("Invalid job state specified: (empty)");
    }

    let mut states = Vec::with_capacity(tokens.len());
    for token in tokens {
        let core = JobState::from_code_or_name(token)
            .ok_or_else(|| anyhow::anyhow!("Invalid job state specified: {token}"))?;
        states.push(core.to_proto());
    }
    Ok(states)
}

/// Expand `-w` / `--nodelist` into concrete node names. Accepts every Slurm
/// hostlist form (`node1,node2`, `node[001-003]`, `node[1,3,5-7]`,
/// `gpu[01-04],cpu[01-02]`). An empty or whitespace-only value is rejected
/// rather than sent as a filter that would silently match nothing.
fn expand_node_filter(s: &str) -> Result<Vec<String>> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        anyhow::bail!("Invalid node name specified: (empty)");
    }
    let nodes = spur_core::hostlist::expand(trimmed)
        .map_err(|e| anyhow::anyhow!("Invalid node name specified: {e}"))?;
    if nodes.is_empty() {
        anyhow::bail!("Invalid node name specified: {trimmed}");
    }
    Ok(nodes)
}

fn format_runtime(job: &spur_proto::proto::JobInfo) -> String {
    if let Some(ref rt) = job.run_time {
        format_duration_hms(rt.seconds)
    } else {
        "0:00".into()
    }
}

fn format_time_limit(job: &spur_proto::proto::JobInfo) -> String {
    if let Some(ref tl) = job.time_limit {
        format_duration_hms(tl.seconds)
    } else {
        "UNLIMITED".into()
    }
}

fn format_duration_hms(total_seconds: i64) -> String {
    let total_seconds = total_seconds.unsigned_abs();
    let days = total_seconds / 86400;
    let hours = (total_seconds % 86400) / 3600;
    let minutes = (total_seconds % 3600) / 60;
    let seconds = total_seconds % 60;

    if days > 0 {
        format!("{}-{:02}:{:02}:{:02}", days, hours, minutes, seconds)
    } else if hours > 0 {
        format!("{}:{:02}:{:02}", hours, minutes, seconds)
    } else {
        format!("{}:{:02}", minutes, seconds)
    }
}

/// Canonical `-O`/`--Format` field names Spur supports, for help and error text.
/// Kept in sync with [`squeue_field_spec`] by a unit test. Hidden Slurm aliases
/// (e.g. `tres-per-node`) are accepted but omitted here, matching Slurm.
const SUPPORTED_O_FIELDS: &[&str] = &[
    "Account",
    "ArrayJobID",
    "Command",
    "Comment",
    "EndTime",
    "GRES",
    "JobID",
    "K8sApi",
    "K8sCluster",
    "K8sControlPlane",
    "K8sPhase",
    "Name",
    "NodeList",
    "NumCPUs",
    "NumNodes",
    "Partition",
    "Priority",
    "PriorityLong",
    "QOS",
    "Reason",
    "ReasonList",
    "Reservation",
    "SchedNodes",
    "StartTime",
    "State",
    "StateCompact",
    "SubmitTime",
    "TimeLeft",
    "TimeLimit",
    "TimeUsed",
    "UserName",
    "WorkDir",
];

/// Map a Slurm `-O`/`--Format` field name to the specifier used by
/// [`resolve_job_field`]. Case-insensitive. Only names Spur can render map to a
/// spec; anything else is rejected by the caller. Names resolve to the same
/// fields as their `%`-form equivalents.
fn squeue_field_spec(name: &str) -> Option<char> {
    let spec = match name.to_lowercase().as_str() {
        "account" => 'a',
        "arrayjobid" | "jobarrayid" => 'A',
        "command" => 'o',
        "comment" => 'k',
        "endtime" => 'e',
        // Slurm's `tres-per-node` is a hidden alias sharing the GRES printer.
        "gres" | "tres-per-node" => 'b',
        "jobid" => 'i',
        "k8sapi" => SPEC_K8S_API,
        "k8scluster" => SPEC_K8S_CLUSTER,
        "k8scontrolplane" => SPEC_K8S_CONTROL_PLANE,
        "k8sphase" => SPEC_K8S_PHASE,
        "name" => 'j',
        "nodelist" => 'N',
        "numcpus" => 'C',
        "numnodes" => 'D',
        "partition" => 'P',
        // Spur exposes only the integer priority, so both map to it (see %Q/%p).
        "priority" | "prioritylong" => 'p',
        "qos" => 'q',
        "reason" => 'r',
        "reasonlist" => 'R',
        "reservation" => 'v',
        "schednodes" => 'Y',
        "starttime" => 'S',
        "state" => 'T',
        "statecompact" => 't',
        "submittime" => 'V',
        "timeleft" => 'L',
        "timelimit" => 'l',
        "timeused" => 'M',
        "username" => 'u',
        "workdir" => 'Z',
        _ => return None,
    };
    Some(spec)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serial_test::serial;
    use spur_proto::proto::JobState as P;

    /// Fails the lookup so every plan built without `--me` proves it never asks.
    fn plan_from(argv: &[&str]) -> QueryPlan {
        let args = SqueueArgs::try_parse_from(argv).unwrap();
        plan_query(&args, || Err(anyhow::anyhow!("user lookup outside --me"))).unwrap()
    }

    fn plan_as(argv: &[&str], current_user: &str) -> QueryPlan {
        let args = SqueueArgs::try_parse_from(argv).unwrap();
        plan_query(&args, || Ok(current_user.to_string())).unwrap()
    }

    fn plan_header(plan: &QueryPlan) -> String {
        format_engine::format_header(&plan.fields)
    }

    fn header_for_fmt(fmt: &str) -> String {
        format_engine::format_header(&format_engine::parse_format(
            fmt,
            &format_engine::squeue_header,
        ))
    }

    fn plan_specs(plan: &QueryPlan) -> Vec<char> {
        plan.fields
            .iter()
            .filter_map(|t| match t {
                format_engine::FormatToken::Field(f) => Some(f.spec),
                _ => None,
            })
            .collect()
    }

    fn ts(seconds: i64) -> prost_types::Timestamp {
        prost_types::Timestamp { seconds, nanos: 0 }
    }

    fn pending(job_id: u32) -> spur_proto::proto::JobInfo {
        spur_proto::proto::JobInfo {
            job_id,
            state: P::JobPending as i32,
            ..Default::default()
        }
    }

    fn cluster_job(job_id: u32, phase: &str) -> spur_proto::proto::JobInfo {
        spur_proto::proto::JobInfo {
            job_id,
            name: "dev-cluster".into(),
            user: "alice".into(),
            partition: "gpu".into(),
            state: P::JobRunning as i32,
            num_nodes: 2,
            nodelist: "gpu[01-02]".into(),
            k8s: Some(spur_proto::proto::K8sClusterInfo {
                name: "dev".into(),
                distro: "k0s".into(),
                phase: phase.into(),
                control_plane_nodes: vec!["gpu01".into()],
                api_endpoint: "https://192.0.2.11:6443".into(),
            }),
            ..Default::default()
        }
    }

    fn ordinary_job(job_id: u32) -> spur_proto::proto::JobInfo {
        spur_proto::proto::JobInfo {
            job_id,
            name: "train".into(),
            user: "alice".into(),
            partition: "gpu".into(),
            state: P::JobRunning as i32,
            num_nodes: 1,
            nodelist: "gpu03".into(),
            ..Default::default()
        }
    }

    // Literal copies of the layouts before cluster jobs existed, so a change to
    // the constants the code uses cannot pass unnoticed.
    const PRE_CLUSTER_DEFAULT: &str = "%.18i %.9P %.8j %.8u %.2t %10M %6D %R";
    const PRE_CLUSTER_LONG: &str = "%.18i %.9P %.8j %.8u %.8T %.10M %.9l %.6D %R";

    fn pre_cluster_row(fmt: &str, job: &spur_proto::proto::JobInfo) -> String {
        let tokens = format_engine::parse_format(fmt, &format_engine::squeue_header);
        format_engine::format_row(&tokens, &|spec| resolve_job_field(job, spec))
    }

    #[test]
    fn a_queue_without_cluster_jobs_keeps_the_default_layout() {
        let job = ordinary_job(7);
        for (argv, literal) in [
            (vec!["squeue"], PRE_CLUSTER_DEFAULT),
            (vec!["squeue", "--long"], PRE_CLUSTER_LONG),
        ] {
            let lines = render_lines(&plan_from(&argv), std::slice::from_ref(&job));
            assert_eq!(lines[0], header_for_fmt(literal), "{argv:?}");
            assert!(!lines[0].contains("K8S"), "{argv:?}");
            assert_eq!(lines[1], pre_cluster_row(literal, &job), "{argv:?}");
            let empty = render_lines(&plan_from(&argv), &[]);
            assert_eq!(empty, vec![header_for_fmt(literal)], "{argv:?}");
        }
    }

    #[test]
    fn a_listed_cluster_job_adds_the_two_trailing_columns() {
        let jobs = [ordinary_job(7), cluster_job(8, "ready")];
        let lines = render_lines(&plan_from(&["squeue"]), &jobs);
        assert_eq!(
            lines,
            vec![
                "             JOBID PARTITION     NAME     USER ST       TIME  NODES NODELIST(REASON)     K8S_CLUSTER          K8S_PHASE",
                "                 7       gpu    train    alice  R       0:00      1 gpu03",
                "                 8       gpu dev-clus    alice  R       0:00      2 gpu[01-02]           dev                  ready",
            ]
        );

        let long = render_lines(&plan_from(&["squeue", "--long"]), &jobs);
        assert!(
            long[0].ends_with("K8S_CLUSTER          K8S_PHASE"),
            "{}",
            long[0]
        );
        let long_plain = render_lines(&plan_from(&["squeue", "--long"]), &[ordinary_job(7)]);
        assert!(!long_plain[0].contains("K8S"));
    }

    #[test]
    fn noheader_keeps_the_plain_layout_for_a_mixed_queue() {
        let jobs = [ordinary_job(7), cluster_job(8, "ready")];
        for argv in [vec!["squeue", "-h"], vec!["squeue", "--noheader"]] {
            let lines = render_lines(&plan_from(&argv), &jobs);
            assert_eq!(
                lines,
                vec![
                    "                 7       gpu    train    alice  R       0:00      1 gpu03",
                    "                 8       gpu dev-clus    alice  R       0:00      2 gpu[01-02]",
                ],
                "{argv:?}"
            );
        }
        let long = render_lines(&plan_from(&["squeue", "-h", "--long"]), &jobs);
        let expected: Vec<String> = jobs
            .iter()
            .map(|job| pre_cluster_row(PRE_CLUSTER_LONG, job))
            .collect();
        assert_eq!(long, expected);
    }

    #[test]
    fn a_mixed_queue_extends_the_layout_with_a_header() {
        let jobs = [ordinary_job(7), cluster_job(8, "ready")];
        let lines = render_lines(&plan_from(&["squeue"]), &jobs);
        assert_eq!(lines.len(), 3);
        assert!(lines[0].ends_with("K8S_CLUSTER          K8S_PHASE"));
        assert!(lines[2].ends_with("dev                  ready"));
    }

    #[test]
    fn noheader_does_not_change_the_k8s_or_explicit_layouts() {
        let jobs = [cluster_job(8, "ready")];
        let k8s = render_lines(&plan_from(&["squeue", "-h", "--k8s"]), &jobs);
        assert_eq!(k8s.len(), 1);
        assert!(
            k8s[0].ends_with("dev                  ready        gpu01                gpu[01-02]"),
            "{}",
            k8s[0]
        );
        let o = render_lines(&plan_from(&["squeue", "-h", "-o", "%i %@"]), &jobs);
        assert_eq!(o, vec!["8 dev"]);
    }

    #[test]
    fn k8s_only_drops_ordinary_jobs_the_controller_returned() {
        let jobs = vec![ordinary_job(7), cluster_job(8, "ready")];
        let kept = prepare_jobs(&plan_from(&["squeue", "--k8s"]), jobs.clone());
        assert_eq!(kept.iter().map(|j| j.job_id).collect::<Vec<_>>(), vec![8]);
        let all = prepare_jobs(&plan_from(&["squeue"]), jobs);
        assert_eq!(all.len(), 2);
    }

    #[test]
    fn cluster_formats_extend_the_plain_ones_exactly() {
        let extend = |plain: &str| {
            let base = plain.strip_suffix(" %R").expect("plain layout ends in %R");
            format!("{base} %-20R %-20@ %^")
        };
        assert_eq!(LONG_CLUSTER_FORMAT, extend(LONG_FORMAT));
        assert_eq!(
            DEFAULT_CLUSTER_FORMAT,
            extend(format_engine::SQUEUE_DEFAULT_FORMAT)
        );
    }

    #[test]
    fn over_wide_cluster_values_pad_without_truncating() {
        let mut job = cluster_job(8, "provisioning");
        let name = "n".repeat(63);
        {
            let k8s = job.k8s.as_mut().unwrap();
            k8s.name = name.clone();
            k8s.control_plane_nodes = (1..=3).map(|i| format!("gpu-node-long-{i:02}")).collect();
        }
        let hostlist = resolve_job_field(&job, SPEC_K8S_CONTROL_PLANE);
        let lines = render_lines(&plan_from(&["squeue", "--k8s"]), &[job]);
        let fields: Vec<&str> = lines[1].split_whitespace().collect();
        assert!(fields.contains(&name.as_str()), "{}", lines[1]);
        assert!(fields.contains(&"provisioning"), "{}", lines[1]);
        assert!(fields.contains(&hostlist.as_str()), "{}", lines[1]);
    }

    #[test]
    fn an_explicit_format_is_never_extended() {
        let jobs = [cluster_job(8, "ready")];
        let o = render_lines(&plan_from(&["squeue", "-o", "%i %N"]), &jobs);
        assert_eq!(o[0], "JOBID NODELIST");
        let big_o = render_lines(&plan_from(&["squeue", "-O", "JobID,NodeList"]), &jobs);
        assert!(!big_o[0].contains("K8S"), "{}", big_o[0]);
        assert!(plan_from(&["squeue", "-o", "%i"]).cluster_fields.is_none());
        assert!(plan_from(&["squeue", "-O", "JobID"])
            .cluster_fields
            .is_none());
    }

    #[test]
    fn start_layout_is_never_extended() {
        let plan = plan_from(&["squeue", "--start"]);
        assert!(plan.cluster_fields.is_none());
        let lines = render_lines(&plan, &[cluster_job(8, "ready")]);
        assert_eq!(lines[0], header_for_fmt(START_FORMAT));
    }

    #[test]
    fn the_k8s_flag_combines_with_long() {
        let plan = plan_from(&["squeue", "--k8s", "--long"]);
        assert!(plan.k8s_only);
        assert!(plan.cluster_fields.is_none());
        let lines = render_lines(&plan, &[cluster_job(8, "ready")]);
        assert_eq!(
            lines[0],
            "             JOBID PARTITION     NAME     USER    STATE       TIME TIME_LIMI  NODES K8S_CLUSTER          K8S_PHASE    K8S_CONTROL_PLANE    NODELIST(REASON)"
        );
        assert!(
            lines[1].ends_with("dev                  ready        gpu01                gpu[01-02]"),
            "{}",
            lines[1]
        );
    }

    #[test]
    fn start_wins_over_the_k8s_layouts_but_still_filters() {
        for argv in [
            vec!["squeue", "--start", "--k8s"],
            vec!["squeue", "--start", "--k8s", "--long"],
        ] {
            let plan = plan_from(&argv);
            assert!(plan.k8s_only, "{argv:?}");
            assert_eq!(plan_header(&plan), header_for_fmt(START_FORMAT), "{argv:?}");
        }
    }

    #[test]
    fn sort_rejects_the_cluster_column_specs() {
        for spec in ["@", "^", "&", "~", "-@"] {
            let err = parse_sort_arg(spec).expect_err(spec);
            assert!(
                err.to_string().contains("Invalid sort specification"),
                "{err}"
            );
        }
        assert!(parse_sort_arg("P,-i").is_ok());
    }

    #[test]
    fn unsupported_o_field_error_lists_names_not_spec_characters() {
        let args = SqueueArgs::try_parse_from(["squeue", "-O", "Bogus"]).unwrap();
        let err = plan_query(&args, || Ok(String::new()))
            .unwrap_err()
            .to_string();
        assert!(err.contains("K8sCluster"), "{err}");
        assert!(!err.contains(['@', '^', '&', '~']), "{err}");
    }

    fn argv_to(addr: std::net::SocketAddr, rest: &[&str]) -> Vec<String> {
        ["squeue", "--controller"]
            .into_iter()
            .map(String::from)
            .chain([format!("http://{addr}")])
            .chain(rest.iter().map(|s| s.to_string()))
            .collect()
    }

    #[tokio::test]
    #[serial(env_injection)]
    async fn the_k8s_flag_is_refused_by_a_controller_without_cluster_jobs() {
        let (addr, capture) = crate::mock_controller::spawn().await;
        capture.set_ping_capabilities(vec![]);
        let err = main_with_args(argv_to(addr, &["--k8s"]))
            .await
            .expect_err("an old controller would list every job");
        assert!(
            err.to_string()
                .contains("does not support Kubernetes cluster jobs yet"),
            "{err}"
        );
        assert!(capture.get_jobs_k8s_only().is_empty());

        capture.set_ping_capabilities(vec![spur_core::node::CAP_K8S_JOB_CLUSTER.to_string()]);
        main_with_args(argv_to(addr, &["--k8s"]))
            .await
            .expect("a controller with the capability is asked");
        assert_eq!(capture.get_jobs_k8s_only(), vec![true]);
    }

    #[tokio::test]
    #[serial(env_injection)]
    async fn the_k8s_flag_fails_when_the_capability_ping_fails() {
        let (addr, capture) = crate::mock_controller::spawn().await;
        capture.set_ping_error(tonic::Code::Unavailable);
        let err = main_with_args(argv_to(addr, &["--k8s"]))
            .await
            .expect_err("an unanswered ping cannot confirm support");
        assert!(
            format!("{err:#}").contains("ping to controller failed"),
            "{err:#}"
        );
        assert!(capture.get_jobs_k8s_only().is_empty());
    }

    #[tokio::test]
    #[serial(env_injection)]
    async fn the_k8s_flag_is_still_sent_and_explicit_columns_are_used() {
        let (addr, capture) = crate::mock_controller::spawn().await;
        capture.set_ping_capabilities(vec![spur_core::node::CAP_K8S_JOB_CLUSTER.to_string()]);
        main_with_args(argv_to(addr, &["--k8s", "-o", "%i"]))
            .await
            .expect("-o with --k8s");
        main_with_args(argv_to(addr, &["--k8s", "-O", "JobID"]))
            .await
            .expect("-O with --k8s");
        assert_eq!(capture.get_jobs_k8s_only(), vec![true, true]);
        for argv in [
            ["squeue", "--k8s", "-o", "%i %N"],
            ["squeue", "--k8s", "-O", "JobID,NodeList"],
        ] {
            let plan = plan_from(&argv);
            assert!(plan.k8s_only);
            assert!(plan.cluster_fields.is_none());
            let header = render_lines(&plan, &[])[0].clone();
            assert!(!header.contains("K8S"), "{header}");
            assert_eq!(
                header.split_whitespace().collect::<Vec<_>>(),
                ["JOBID", "NODELIST"]
            );
        }
    }

    #[tokio::test]
    #[serial(env_injection)]
    async fn a_plain_squeue_asks_for_no_capabilities() {
        let (addr, capture) = crate::mock_controller::spawn().await;
        capture.set_ping_error(tonic::Code::Unavailable);
        main_with_args(argv_to(addr, &[]))
            .await
            .expect("a plain squeue never pings");
        assert_eq!(capture.get_jobs_k8s_only(), vec![false]);
    }

    #[test]
    fn the_k8s_flag_requests_only_cluster_jobs_and_uses_its_layout() {
        let plan = plan_from(&["squeue", "--k8s", "-u", "bob", "-t", "R"]);
        assert!(plan.k8s_only);
        assert_eq!(plan.user, "bob");
        assert_eq!(plan.states, vec![P::JobRunning]);
        assert!(plan.cluster_fields.is_none());
        let lines = render_lines(&plan, &[]);
        assert_eq!(
            lines,
            vec![
                "             JOBID PARTITION     NAME     USER ST       TIME  NODES K8S_CLUSTER          K8S_PHASE    K8S_CONTROL_PLANE    NODELIST(REASON)"
            ]
        );
        let row = render_lines(&plan, &[cluster_job(8, "ready")]);
        assert!(
            row[1].ends_with("dev                  ready        gpu01                gpu[01-02]"),
            "{}",
            row[1]
        );
        assert!(!plan_from(&["squeue"]).k8s_only);
        assert_eq!(
            render_lines(
                &plan_from(&["squeue", "--k8s", "-O", "JobID,K8sPhase"]),
                &[]
            )[0],
            "JOBID               K8S_PHASE"
        );
    }

    #[test]
    fn cluster_fields_resolve_from_job_info() {
        let ready = cluster_job(8, "ready");
        assert_eq!(resolve_job_field(&ready, SPEC_K8S_CLUSTER), "dev");
        assert_eq!(resolve_job_field(&ready, SPEC_K8S_PHASE), "ready");
        assert_eq!(resolve_job_field(&ready, SPEC_K8S_CONTROL_PLANE), "gpu01");
        assert_eq!(
            resolve_job_field(&ready, SPEC_K8S_API),
            "https://192.0.2.11:6443"
        );

        let mut forming = cluster_job(9, "");
        forming.k8s.as_mut().unwrap().api_endpoint.clear();
        forming.k8s.as_mut().unwrap().control_plane_nodes.clear();
        assert_eq!(resolve_job_field(&forming, SPEC_K8S_PHASE), "-");
        assert_eq!(resolve_job_field(&forming, SPEC_K8S_API), "-");
        assert_eq!(resolve_job_field(&forming, SPEC_K8S_CONTROL_PLANE), "-");

        let plain = ordinary_job(7);
        for spec in [
            SPEC_K8S_CLUSTER,
            SPEC_K8S_PHASE,
            SPEC_K8S_CONTROL_PLANE,
            SPEC_K8S_API,
        ] {
            assert_eq!(resolve_job_field(&plain, spec), "");
        }

        let mut multi = cluster_job(10, "ready");
        multi.k8s.as_mut().unwrap().control_plane_nodes =
            vec!["gpu01".into(), "gpu02".into(), "gpu03".into()];
        assert_eq!(
            resolve_job_field(&multi, SPEC_K8S_CONTROL_PLANE),
            "gpu[01-03]"
        );
    }

    #[test]
    fn the_cluster_fields_are_selectable_with_capital_o() {
        let plan = plan_from(&[
            "squeue",
            "-O",
            "jobid:6,K8sCluster:12,k8sPHASE:10,K8sControlPlane:18,K8sApi",
        ]);
        assert_eq!(
            plan_header(&plan),
            "JOBID K8S_CLUSTER K8S_PHASE K8S_CONTROL_PLANE K8S_API"
        );
        let job = cluster_job(8, "ready");
        let row = format_engine::format_row(&plan.fields, &|spec| resolve_job_field(&job, spec));
        assert_eq!(
            row,
            "8     dev         ready     gpu01             https://192.0.2.11:6443"
        );
        for name in ["K8sCluster", "K8sPhase", "K8sControlPlane", "K8sApi"] {
            assert!(SUPPORTED_O_FIELDS.contains(&name));
        }
    }

    #[test]
    fn start_flag_selects_pending_jobs_sorted_by_projected_start() {
        let plan = plan_from(&["squeue", "--start"]);
        assert_eq!(plan.states, vec![P::JobPending]);
        assert_eq!(
            plan.sort_keys,
            vec![SortKey {
                spec: 'S',
                descending: false
            }]
        );
        assert_eq!(plan_header(&plan), header_for_fmt(START_FORMAT));
    }

    #[test]
    fn start_flag_renders_a_schednodes_column() {
        let plan = plan_from(&["squeue", "--start"]);
        assert!(format_engine::format_header(&plan.fields).contains("SCHEDNODES"));
    }

    #[test]
    fn explicit_flags_override_what_start_implies() {
        let plan = plan_from(&["squeue", "--start", "-t", "R", "-S", "i", "-o", "%i"]);
        assert_eq!(plan.states, vec![P::JobRunning]);
        assert_eq!(
            plan.sort_keys,
            vec![SortKey {
                spec: 'i',
                descending: false
            }]
        );
        assert_eq!(plan_header(&plan), header_for_fmt("%i"));
    }

    #[test]
    fn without_start_the_defaults_are_unchanged() {
        let plan = plan_from(&["squeue"]);
        assert_eq!(plan.states, default_squeue_states());
        assert_eq!(plan.sort_keys, default_sort_keys());
        assert_eq!(
            plan_header(&plan),
            header_for_fmt(format_engine::SQUEUE_DEFAULT_FORMAT)
        );
    }

    #[test]
    fn me_filters_to_the_current_user() {
        assert_eq!(plan_as(&["squeue", "--me"], "alice").user, "alice");
    }

    #[test]
    fn the_later_of_user_and_me_wins() {
        assert_eq!(
            plan_as(&["squeue", "-u", "bob", "--me"], "alice").user,
            "alice"
        );
        assert_eq!(
            plan_as(&["squeue", "--me", "-u", "bob"], "alice").user,
            "bob"
        );
        assert_eq!(
            plan_as(&["squeue", "-u", "bob", "--me", "-u", "carol"], "alice").user,
            "carol"
        );
    }

    #[test]
    fn without_me_the_user_filter_passes_through() {
        assert_eq!(plan_from(&["squeue", "-u", "bob"]).user, "bob");
        assert_eq!(plan_from(&["squeue"]).user, "");
    }

    #[test]
    fn me_surfaces_a_failed_user_lookup() {
        let args = SqueueArgs::try_parse_from(["squeue", "--me"]).unwrap();
        let err = plan_query(&args, || Err(anyhow::anyhow!("no passwd entry"))).unwrap_err();
        assert!(err.to_string().contains("no passwd entry"));
    }

    #[test]
    fn single_dash_me_is_rejected() {
        // `-me` is the short flags -m and -e, neither of which exists (as in Slurm).
        assert!(SqueueArgs::try_parse_from(["squeue", "-me"]).is_err());
    }

    #[test]
    fn start_time_field_falls_back_to_the_projection_while_pending() {
        let job = spur_proto::proto::JobInfo {
            planned_start_time: Some(ts(1_756_281_787)),
            ..pending(1)
        };
        assert_eq!(resolve_job_field(&job, 'S'), "2025-08-27T08:03:07");
        assert_eq!(resolve_job_field(&pending(2), 'S'), "N/A");
    }

    #[test]
    fn end_time_field_projects_from_the_time_limit() {
        let job = spur_proto::proto::JobInfo {
            planned_start_time: Some(ts(1_756_281_787)),
            time_limit: Some(prost_types::Duration {
                seconds: 3600,
                nanos: 0,
            }),
            ..pending(1)
        };
        assert_eq!(resolve_job_field(&job, 'e'), "2025-08-27T09:03:07");
    }

    #[test]
    fn schednodes_field_reports_null_when_no_slot_is_held() {
        assert_eq!(resolve_job_field(&pending(1), 'Y'), "(null)");
        let job = spur_proto::proto::JobInfo {
            sched_nodelist: "node[01-02]".into(),
            ..pending(1)
        };
        assert_eq!(resolve_job_field(&job, 'Y'), "node[01-02]");
    }

    #[test]
    fn unprojected_jobs_sort_after_projected_ones() {
        let mut jobs = vec![
            pending(1),
            spur_proto::proto::JobInfo {
                planned_start_time: Some(ts(3_000)),
                ..pending(2)
            },
            spur_proto::proto::JobInfo {
                planned_start_time: Some(ts(2_000)),
                ..pending(3)
            },
        ];
        sort_jobs(
            &mut jobs,
            &[SortKey {
                spec: 'S',
                descending: false,
            }],
        );
        assert_eq!(
            jobs.iter().map(|j| j.job_id).collect::<Vec<_>>(),
            vec![3, 2, 1]
        );
    }

    #[test]
    fn sort_flag_accepts_hyphen_prefixed_value() {
        // -S -i must parse as a descending sort spec, not a flag (allow_hyphen_values).
        let args = SqueueArgs::try_parse_from(["squeue", "-S", "-i"]).unwrap();
        assert_eq!(args.sort.as_deref(), Some("-i"));
    }

    #[test]
    fn long_help_flag_is_preserved() {
        // -h is reclaimed for --noheader, but --help must still print help.
        let err = SqueueArgs::try_parse_from(["squeue", "--help"]).unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::DisplayHelp);
    }

    #[test]
    fn noconvert_is_accepted() {
        // Slurm scripts pass --noconvert to keep output machine-parseable.
        let args = SqueueArgs::try_parse_from(["squeue", "--noconvert"]).unwrap();
        assert!(args.noconvert);
    }

    #[test]
    fn short_h_is_noheader_not_help() {
        let args = SqueueArgs::try_parse_from(["squeue", "-h"]).unwrap();
        assert!(args.noheader);
    }

    #[test]
    fn default_squeue_states_includes_completing() {
        let states = default_squeue_states();
        assert_eq!(states.len(), 4);
        assert!(states.contains(&P::JobPending));
        assert!(states.contains(&P::JobRunning));
        assert!(states.contains(&P::JobSuspended));
        assert!(states.contains(&P::JobCompleting));
    }

    #[test]
    fn expand_node_filter_plain_comma_list() {
        assert_eq!(
            expand_node_filter("node1,node2").unwrap(),
            ["node1", "node2"]
        );
    }

    #[test]
    fn expand_node_filter_compacted_range_preserves_padding() {
        assert_eq!(
            expand_node_filter("node[001-003]").unwrap(),
            ["node001", "node002", "node003"]
        );
    }

    #[test]
    fn expand_node_filter_mixed_and_multi_term() {
        assert_eq!(
            expand_node_filter("node[1,3,5-7]").unwrap(),
            ["node1", "node3", "node5", "node6", "node7"]
        );
        assert_eq!(
            expand_node_filter("gpu[01-04],cpu[01-02]").unwrap(),
            ["gpu01", "gpu02", "gpu03", "gpu04", "cpu01", "cpu02"]
        );
    }

    #[test]
    fn expand_node_filter_rejects_empty_and_invalid() {
        assert!(expand_node_filter("").is_err());
        assert!(expand_node_filter("   ").is_err());
        assert!(expand_node_filter("node[1-").is_err());
    }

    #[test]
    fn configuring_state_and_only_job_state_are_accepted() {
        let plan_for = |argv: &[&str]| {
            plan_query(
                &SqueueArgs::try_parse_from(argv).unwrap(),
                || Ok("u".into()),
            )
            .unwrap()
        };
        let mixed = plan_for(&[
            "squeue",
            "--only-job-state",
            "-t",
            "pending,configuring,running",
        ]);
        assert_eq!(mixed.states, vec![P::JobPending, P::JobRunning]);
        assert!(!mixed.matches_nothing);
        assert!(plan_for(&["squeue", "-t", "CF"]).matches_nothing);
        assert!(!plan_for(&["squeue", "-t", "all"]).matches_nothing);
    }

    #[test]
    fn parse_states_arg_accepts_codes_and_names() {
        let states = parse_states_arg("R,PD").unwrap();
        assert_eq!(states.len(), 2);
        assert_eq!(states[0], P::JobRunning);
        assert_eq!(states[1], P::JobPending);
    }

    #[test]
    fn parse_states_arg_accepts_accounting_states() {
        for state in spur_core::job::JobState::ALL {
            for value in [state.code(), state.display()] {
                assert_eq!(parse_states_arg(value).unwrap(), vec![state.to_proto()]);
            }
        }
        assert_eq!(
            parse_states_arg("deadline,rq,oom").unwrap(),
            vec![P::JobDeadline, P::JobRequeued, P::JobOutOfMemory]
        );
    }

    #[test]
    fn parse_states_arg_all_means_no_filter() {
        assert!(parse_states_arg("all").unwrap().is_empty());
        assert!(parse_states_arg("ALL").unwrap().is_empty());
    }

    #[test]
    fn parse_states_arg_rejects_unknown() {
        let err = parse_states_arg("BOGUS").unwrap_err();
        assert!(err.to_string().contains("BOGUS"));

        let err = parse_states_arg("R,BOGUS").unwrap_err();
        assert!(err.to_string().contains("BOGUS"));
    }

    #[test]
    fn parse_states_arg_rejects_empty_list() {
        assert!(parse_states_arg("").is_err());
        assert!(parse_states_arg("  ,  ").is_err());
    }

    fn job(id: u32, partition: &str, state: P, priority: u32) -> spur_proto::proto::JobInfo {
        spur_proto::proto::JobInfo {
            job_id: id,
            partition: partition.into(),
            state: state as i32,
            priority,
            ..Default::default()
        }
    }

    fn ids(jobs: &[spur_proto::proto::JobInfo]) -> Vec<u32> {
        jobs.iter().map(|j| j.job_id).collect()
    }

    #[test]
    fn parse_sort_arg_directions() {
        let keys = parse_sort_arg("P,-p,+i").unwrap();
        assert_eq!(keys.len(), 3);
        assert_eq!(
            keys[0],
            SortKey {
                spec: 'P',
                descending: false
            }
        );
        assert_eq!(
            keys[1],
            SortKey {
                spec: 'p',
                descending: true
            }
        );
        assert_eq!(
            keys[2],
            SortKey {
                spec: 'i',
                descending: false
            }
        );
    }

    #[test]
    fn parse_sort_arg_rejects_bad_tokens() {
        assert!(parse_sort_arg("").is_err());
        assert!(parse_sort_arg("ii").is_err());
        assert!(parse_sort_arg("-").is_err());
    }

    #[test]
    fn sort_ascending_and_descending_jobid() {
        let mut jobs = vec![
            job(70, "default", P::JobRunning, 100),
            job(72, "default", P::JobRunning, 100),
            job(71, "default", P::JobRunning, 100),
        ];
        sort_jobs(&mut jobs, &parse_sort_arg("i").unwrap());
        assert_eq!(ids(&jobs), vec![70, 71, 72]);
        sort_jobs(&mut jobs, &parse_sort_arg("-i").unwrap());
        assert_eq!(ids(&jobs), vec![72, 71, 70]);
    }

    #[test]
    fn default_sort_matches_slurm_p_t_negp() {
        // partition asc, then state asc (PD<R), then priority desc, then jobid asc
        let mut jobs = vec![
            job(10, "b", P::JobRunning, 100),
            job(11, "a", P::JobRunning, 50),
            job(12, "a", P::JobPending, 200),
            job(13, "a", P::JobRunning, 50),
        ];
        sort_jobs(&mut jobs, &default_sort_keys());
        assert_eq!(ids(&jobs), vec![12, 11, 13, 10]);
    }

    #[test]
    fn sort_by_priority_desc_then_jobid_tiebreak() {
        let mut jobs = vec![
            job(70, "default", P::JobPending, 100),
            job(71, "default", P::JobPending, 300),
            job(72, "default", P::JobPending, 300),
        ];
        sort_jobs(&mut jobs, &parse_sort_arg("-p,i").unwrap());
        assert_eq!(ids(&jobs), vec![71, 72, 70]);
    }

    #[test]
    fn q_specifier_renders_integer_priority() {
        let j = job(1, "default", P::JobPending, 4200);
        assert_eq!(resolve_job_field(&j, 'Q'), "4200");
    }

    #[test]
    fn sort_by_q_orders_by_priority() {
        let mut jobs = vec![
            job(70, "default", P::JobPending, 100),
            job(71, "default", P::JobPending, 300),
            job(72, "default", P::JobPending, 200),
        ];
        sort_jobs(&mut jobs, &parse_sort_arg("-Q").unwrap());
        assert_eq!(ids(&jobs), vec![71, 72, 70]);
    }

    #[test]
    fn parse_sort_arg_rejects_unknown_spec() {
        let err = parse_sort_arg("x").unwrap_err();
        assert!(err.to_string().contains("Invalid sort specification"));
        assert!(parse_sort_arg("-z").is_err());
        assert!(parse_sort_arg("i,x").is_err());
    }

    #[test]
    fn state_sort_places_suspended_after_running() {
        let mut jobs = vec![
            job(1, "default", P::JobFailed, 0),
            job(2, "default", P::JobSuspended, 0),
            job(3, "default", P::JobRunning, 0),
            job(4, "default", P::JobPending, 0),
        ];
        sort_jobs(&mut jobs, &parse_sort_arg("t").unwrap());
        assert_eq!(ids(&jobs), vec![4, 3, 2, 1]);
    }

    #[test]
    fn sort_by_timelimit_puts_unlimited_last() {
        let mut a = job(1, "default", P::JobRunning, 0);
        a.time_limit = Some(prost_types::Duration {
            seconds: 600,
            nanos: 0,
        });
        let b = job(2, "default", P::JobRunning, 0);
        let mut c = job(3, "default", P::JobRunning, 0);
        c.time_limit = Some(prost_types::Duration {
            seconds: 60,
            nanos: 0,
        });
        let mut jobs = vec![a, b, c];
        sort_jobs(&mut jobs, &parse_sort_arg("l").unwrap());
        assert_eq!(ids(&jobs), vec![3, 1, 2]);
    }

    #[test]
    fn sort_by_submit_time_ascending() {
        let mut a = job(1, "default", P::JobPending, 0);
        a.submit_time = Some(prost_types::Timestamp {
            seconds: 300,
            nanos: 0,
        });
        let mut b = job(2, "default", P::JobPending, 0);
        b.submit_time = Some(prost_types::Timestamp {
            seconds: 100,
            nanos: 0,
        });
        let mut jobs = vec![a, b];
        sort_jobs(&mut jobs, &parse_sort_arg("V").unwrap());
        assert_eq!(ids(&jobs), vec![2, 1]);
    }

    #[test]
    fn sort_by_partition_orders_lexically() {
        let mut jobs = vec![
            job(1, "gamma", P::JobRunning, 0),
            job(2, "alpha", P::JobRunning, 0),
            job(3, "beta", P::JobRunning, 0),
        ];
        sort_jobs(&mut jobs, &parse_sort_arg("P").unwrap());
        assert_eq!(ids(&jobs), vec![2, 3, 1]);
    }

    #[test]
    fn sort_by_time_left_puts_unlimited_last() {
        let mut a = job(1, "default", P::JobRunning, 0);
        a.time_limit = Some(prost_types::Duration {
            seconds: 600,
            nanos: 0,
        });
        a.run_time = Some(prost_types::Duration {
            seconds: 60,
            nanos: 0,
        });
        let b = job(2, "default", P::JobRunning, 0);
        let mut c = job(3, "default", P::JobRunning, 0);
        c.time_limit = Some(prost_types::Duration {
            seconds: 600,
            nanos: 0,
        });
        c.run_time = Some(prost_types::Duration {
            seconds: 500,
            nanos: 0,
        });
        let mut jobs = vec![a, b, c];
        sort_jobs(&mut jobs, &parse_sort_arg("L").unwrap());
        assert_eq!(ids(&jobs), vec![3, 1, 2]);
    }

    #[test]
    fn time_left_renders_remaining_duration() {
        let mut j = job(1, "default", P::JobRunning, 0);
        j.time_limit = Some(prost_types::Duration {
            seconds: 3600,
            nanos: 0,
        });
        j.run_time = Some(prost_types::Duration {
            seconds: 600,
            nanos: 0,
        });
        assert_eq!(resolve_job_field(&j, 'L'), "50:00");
    }

    #[test]
    fn time_left_unlimited_when_no_limit() {
        let j = job(1, "default", P::JobRunning, 0);
        assert_eq!(resolve_job_field(&j, 'L'), "UNLIMITED");
    }

    #[test]
    fn time_left_clamps_overrun_to_zero() {
        let mut j = job(1, "default", P::JobRunning, 0);
        j.time_limit = Some(prost_types::Duration {
            seconds: 600,
            nanos: 0,
        });
        j.run_time = Some(prost_types::Duration {
            seconds: 900,
            nanos: 0,
        });
        assert_eq!(resolve_job_field(&j, 'L'), "0:00");
    }

    /// Every documented squeue format letter must resolve to a real value, not
    /// the `?` fallback. Guards against a header/sort entry without a matching
    /// render arm (for example, a %L time-left regression).
    #[test]
    fn every_header_letter_resolves() {
        let mut j = job(1, "default", P::JobRunning, 100);
        j.time_limit = Some(prost_types::Duration {
            seconds: 3600,
            nanos: 0,
        });
        j.run_time = Some(prost_types::Duration {
            seconds: 600,
            nanos: 0,
        });
        for c in b'!'..=b'~' {
            let spec = c as char;
            if format_engine::squeue_header(spec) == "?" {
                continue;
            }
            assert_ne!(
                resolve_job_field(&j, spec),
                "?",
                "spec %{spec} has a header but no render arm"
            );
        }
    }

    #[test]
    fn qos_and_reservation_filters_parse() {
        let args = SqueueArgs::try_parse_from(["squeue", "-q", "high,low", "-R", "maint"]).unwrap();
        assert_eq!(args.qos.as_deref(), Some("high,low"));
        assert_eq!(args.reservation.as_deref(), Some("maint"));

        let long =
            SqueueArgs::try_parse_from(["squeue", "--qos", "batch", "--reservation", "resv1"])
                .unwrap();
        assert_eq!(long.qos.as_deref(), Some("batch"));
        assert_eq!(long.reservation.as_deref(), Some("resv1"));
    }

    #[test]
    fn squeue_field_spec_maps_names_case_insensitively() {
        assert_eq!(squeue_field_spec("JobID"), Some('i'));
        assert_eq!(squeue_field_spec("jobid"), Some('i'));
        assert_eq!(squeue_field_spec("Partition"), Some('P'));
        assert_eq!(squeue_field_spec("StateCompact"), Some('t'));
        assert_eq!(squeue_field_spec("state"), Some('T'));
        assert_eq!(squeue_field_spec("QOS"), Some('q'));
        assert_eq!(squeue_field_spec("reservation"), Some('v'));
        // Spur has no normalized-float priority, so both map to the integer spec.
        assert_eq!(squeue_field_spec("Priority"), Some('p'));
        assert_eq!(squeue_field_spec("PriorityLong"), Some('p'));
    }

    #[test]
    fn squeue_field_spec_rejects_unsupported_names() {
        assert_eq!(squeue_field_spec("Licenses"), None);
        assert_eq!(squeue_field_spec("Dependency"), None);
        // `TRESPerNode` is not a Slurm field name; only the hidden
        // `tres-per-node` alias exists, and it shares the GRES printer.
        assert_eq!(squeue_field_spec("TRESPerNode"), None);
        assert_eq!(squeue_field_spec("tres-per-node"), Some('b'));
    }

    #[test]
    fn supported_o_fields_all_resolve_to_a_spec() {
        for name in SUPPORTED_O_FIELDS {
            assert!(
                squeue_field_spec(name).is_some(),
                "listed field {name} has no spec"
            );
        }
    }

    #[test]
    fn array_job_id_renders_parent_for_array_tasks_and_own_id_otherwise() {
        let spec = squeue_field_spec("ArrayJobID").unwrap();
        let task = spur_proto::proto::JobInfo {
            job_id: 57,
            array_job_id: 42,
            ..Default::default()
        };
        assert_eq!(resolve_job_field(&task, spec), "42");
        let plain = spur_proto::proto::JobInfo {
            job_id: 57,
            array_job_id: 0,
            ..Default::default()
        };
        assert_eq!(resolve_job_field(&plain, spec), "57");
    }

    #[test]
    fn every_squeue_field_spec_has_a_render_arm() {
        let j = spur_proto::proto::JobInfo::default();
        for name in [
            "account",
            "command",
            "comment",
            "endtime",
            "gres",
            "jobid",
            "arrayjobid",
            "name",
            "nodelist",
            "numcpus",
            "numnodes",
            "partition",
            "priority",
            "qos",
            "reason",
            "reasonlist",
            "reservation",
            "schednodes",
            "starttime",
            "state",
            "statecompact",
            "submittime",
            "timeleft",
            "timelimit",
            "timeused",
            "username",
            "workdir",
        ] {
            let spec = squeue_field_spec(name)
                .unwrap_or_else(|| panic!("name {name} should map to a spec"));
            assert_ne!(
                format_engine::squeue_header(spec),
                "?",
                "name {name} (spec {spec}) has no header"
            );
            assert_ne!(
                resolve_job_field(&j, spec),
                "?",
                "name {name} (spec {spec}) has no render arm"
            );
        }
    }

    #[test]
    fn format2_resolves_field_names_to_specs() {
        let plan = plan_from(&["squeue", "-O", "JobID:10,Partition,QOS"]);
        assert_eq!(plan_specs(&plan), vec!['i', 'P', 'q']);
    }

    #[test]
    fn format_and_format2_are_mutually_exclusive() {
        let err = SqueueArgs::try_parse_from(["squeue", "-o", "%i", "-O", "JobID"]).unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    #[test]
    fn format2_error_lists_supported_fields() {
        let err = plan_query(
            &SqueueArgs::try_parse_from(["squeue", "-O", "Bogus"]).unwrap(),
            || Err(anyhow::anyhow!("user lookup outside --me")),
        )
        .expect_err("unknown field should be rejected")
        .to_string();
        assert!(err.contains("Supported -O/--Format fields:"));
        assert!(err.contains("JobID"));
    }
}
