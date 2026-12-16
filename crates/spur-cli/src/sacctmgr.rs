// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use std::collections::HashMap;

use crate::boolean::{is_truthy, parse_bool};
use crate::format_engine;
use crate::timearg::{datetime_to_proto, parse_time_arg};
use spur_proto::proto::slurm_accounting_client::SlurmAccountingClient;
use spur_proto::proto::*;

/// Accounting management commands.
#[derive(Parser, Debug)]
#[command(name = "sacctmgr", about = "Spur accounting manager")]
pub struct SacctmgrArgs {
    #[command(subcommand)]
    pub command: SacctmgrCommand,

    /// Controller address (accounting is served on the same port)
    #[arg(
        long,
        env = "SPUR_CONTROLLER_ADDR",
        default_value = "http://localhost:6817",
        global = true
    )]
    pub controller: String,

    /// Immediate mode (no confirmation)
    #[arg(short = 'i', long, global = true)]
    pub immediate: bool,

    /// Omit the header line
    #[arg(short = 'n', long, global = true)]
    pub noheader: bool,

    /// Output '|' delimited with a trailing '|'
    #[arg(short = 'p', long, global = true)]
    pub parsable: bool,

    /// Output '|' delimited without a trailing '|'
    #[arg(short = 'P', long, global = true)]
    pub parsable2: bool,

    /// Long listing — show all columns (equivalent to format=all)
    #[arg(short = 'l', long, global = true)]
    pub long: bool,
}

impl SacctmgrArgs {
    /// Slurm takes whichever delimiter flag came last; clap's derive cannot see flag order,
    /// so `-P` wins when both are given rather than rejecting input Slurm accepts.
    fn output_style(&self) -> format_engine::OutputStyle {
        let layout = if self.parsable2 {
            format_engine::RowLayout::Delimited
        } else if self.parsable {
            format_engine::RowLayout::DelimitedTrailing
        } else {
            format_engine::RowLayout::Aligned
        };

        format_engine::OutputStyle::new(self.noheader, layout)
    }
}

/// Per-request deadline for sacctmgr read RPCs, so a stalled server handler on a
/// healthy connection surfaces as a timeout instead of hanging indefinitely.
const SACCTMGR_RPC_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// `key=value` fields `add` accepts, listed per entity so `--help` names them
/// instead of forcing a trial-and-error probe. The entity is a positional arg,
/// so clap renders one help page for all entities; this block documents every
/// entity's fields in that one page.
const ADD_FIELDS_HELP: &str = "\
Fields (key=value), by entity:
  account   name, description, organization, parent, fairshare, maxrunningjobs, grptres,
            defaultqos, qos
  user      name, account, defaultaccount, adminlevel, defaultqos, qos,
            maxrunningjobs, maxsubmitjobs, grpsubmit, maxtresperjob, grptres, maxwall
  qos       name, description, priority, preemptmode, preempt, preemptexempttime,
            gracetime, idlefillpreemptable, usagefactor, maxjobsperuser, maxwall,
            maxtresperjob, maxsubmitjobsperuser, maxsubmitjobsperaccount, grpsubmit,
            maxtresperuser, grptres, grpwall, flags

qos=a,b sets the allow-list. qos+=a adds a name and qos-=a removes one,
keeping whatever was inherited.";

/// `key=value` fields `modify` accepts. Same as `add` plus the clearing
/// operations that only make sense against an existing record:
/// `clearpreemptexempttime=1` resets the QOS exemption to NULL (inherit from
/// partition/global), distinct from `preemptexempttime=0` (explicitly
/// immediately-preemptable).
const MODIFY_FIELDS_HELP: &str = "\
Fields (key=value), by entity:
  account   name, description, organization, parent, fairshare, maxrunningjobs, grptres,
            defaultqos, qos
  user      name, account, defaultaccount, adminlevel, defaultqos, qos,
            maxrunningjobs, maxsubmitjobs, grpsubmit, maxtresperjob, grptres, maxwall
  qos       name, description, priority, preemptmode, preempt, preemptexempttime,
            clearpreemptexempttime, gracetime, cleargracetime, idlefillpreemptable,
            usagefactor, maxjobsperuser, maxwall, maxtresperjob, maxsubmitjobsperuser,
            maxsubmitjobsperaccount, grpsubmit, maxtresperuser, grptres, grpwall, flags

Note: clearpreemptexempttime=1 clears a QOS preempt-exempt override back to NULL
(inherit from partition/global); a bare clearpreemptexempttime does nothing.
This differs from preemptexempttime=0, which sets an explicit zero exemption.
cleargracetime=1 likewise resets a QOS GraceTime to unset (inherit the
partition's), unlike gracetime=0, which means no grace. It takes a boolean
value (1/yes/true or 0/no/false) and cannot be combined with gracetime=.
qos=a,b replaces the allow-list. qos+=a adds a name and qos-=a removes one,
keeping whatever was inherited. qos= with nothing after it inherits again.";

/// `key=value` selectors `delete` accepts, per entity. Distinct from the write
/// fields: delete only *selects* what to remove, and advertising a write field
/// here (e.g. `defaultaccount`) is dangerous — it is silently ignored, so a
/// `delete user name=alice defaultaccount=physics` removes every association of
/// alice, not just the physics one. `account=` is the real association selector.
const DELETE_FIELDS_HELP: &str = "\
Selectors (key=value), by entity:
  account   name
  user      name, account (omit account to delete the user from every account)
  qos       name";

/// `key=value` filters `show` accepts, per entity. Mirrors what each handler
/// actually honors: account honors only `format`; qos honors `name` and
/// `format`; user honors the `account`/`user` filters; association honors those
/// filters plus `format`.
const SHOW_FIELDS_HELP: &str = "\
Filters (key=value), by entity:
  account       format
  user          account, user
  qos           name, format
  association   account, user, format
  txn           action, actor, format

`assoc` is accepted as `association`.";

#[derive(Subcommand, Debug)]
pub enum SacctmgrCommand {
    /// Add entities
    #[command(after_help = ADD_FIELDS_HELP)]
    Add {
        /// Entity type: account, user, qos
        entity: String,
        /// Optional `key=value` pairs; a global flag may sit anywhere among them.
        params: Vec<String>,
    },
    /// Delete entities
    #[command(after_help = DELETE_FIELDS_HELP)]
    Delete {
        /// Entity type: account, user, qos
        entity: String,
        /// `key=value` selectors (see below); a global flag may sit anywhere among them.
        params: Vec<String>,
    },
    /// Modify entities
    #[command(after_help = MODIFY_FIELDS_HELP)]
    Modify {
        /// Entity type: account, user, qos
        entity: String,
        /// Optional `key=value` pairs; a global flag may sit anywhere among them.
        params: Vec<String>,
    },
    /// List/show entities
    #[command(after_help = SHOW_FIELDS_HELP)]
    Show {
        /// Entity type: account, user, qos, association (assoc)
        entity: String,
        /// Optional `key=value` filters; a global flag may sit anywhere among them.
        params: Vec<String>,
    },
    /// List entities (alias for show)
    #[command(after_help = SHOW_FIELDS_HELP)]
    List { entity: String, params: Vec<String> },
}

pub async fn main() -> Result<()> {
    main_with_args(std::env::args().collect()).await
}

pub async fn main_with_args(args: Vec<String>) -> Result<()> {
    let args = crate::clap_exit::parse_or_exit::<SacctmgrArgs>(&args);
    let addr = args.controller.clone();
    let style = args.output_style();

    match args.command {
        SacctmgrCommand::Add { entity, params } => add(&entity, &params, &addr).await,
        SacctmgrCommand::Delete { entity, params } => delete(&entity, &params, &addr).await,
        SacctmgrCommand::Modify { entity, params } => modify(&entity, &params, &addr).await,
        SacctmgrCommand::Show { entity, params } | SacctmgrCommand::List { entity, params } => {
            show(&entity, &params, &addr, style, args.long).await
        }
    }
}

fn parse_params(params: &[String]) -> std::collections::HashMap<String, String> {
    let mut map = std::collections::HashMap::new();
    // Handle both "key=value" and "key value" forms
    let mut iter = params.iter();
    while let Some(param) = iter.next() {
        if let Some((key, value)) = param.split_once('=') {
            map.insert(key.to_lowercase(), value.to_string());
        } else if param.eq_ignore_ascii_case("withcoord") {
            // A flag, not a key/value pair. Taking the next token would swallow
            // `name=alice` in `show user withcoord name=alice`.
            map.insert("withcoord".to_string(), String::new());
        } else if param.starts_with("where") || param.starts_with("set") {
            // Skip Slurm-style "where" and "set" keywords
            continue;
        } else {
            // Try next param as value
            let key = param.to_lowercase();
            if let Some(value) = iter.next() {
                map.insert(key, value.clone());
            }
        }
    }
    map
}

const QOS_KEYS: &[&str] = &[
    "name",
    "qos",
    "description",
    "priority",
    "preemptmode",
    "preempt",
    "preemptexempttime",
    "clearpreemptexempttime",
    "cleargracetime",
    "gracetime",
    "idlefillpreemptable",
    "usagefactor",
    "maxjobsperuser",
    "maxjobspu",
    "maxwall",
    "maxtresperjob",
    "maxsubmitjobsperuser",
    "maxsubmitjobsperaccount",
    "maxsubmitpa",
    "maxsubmitjobspa",
    "grpsubmit",
    "grpsubmitjobs",
    "maxtresperuser",
    "grptres",
    "grpwall",
    "flags",
];

/// Input keys the `add`/`modify user` handlers read (names + aliases). Gates
/// mistyped fields the same way `QOS_KEYS`/`ACCOUNT_KEYS` do.
const USER_KEYS: &[&str] = &[
    "name",
    "user",
    "account",
    "defaultaccount",
    "adminlevel",
    "defaultqos",
    "qos",
    "qos+",
    "qos-",
    "maxrunningjobs",
    "maxjobs",
    "maxsubmitjobs",
    "grpsubmit",
    "grpsubmitjobs",
    "maxtresperjob",
    "grptres",
    "maxwall",
    "maxwallduration",
    "rawusage",
];

/// Input keys the `add`/`modify account` handlers read (names + aliases). Gates
/// mistyped fields the same way `QOS_KEYS` does, so an unsupported field errors
/// loudly instead of being silently dropped.
const ACCOUNT_KEYS: &[&str] = &[
    "name",
    "account",
    "description",
    "organization",
    "parent",
    "fairshare",
    "maxrunningjobs",
    "maxjobs",
    "grptres",
    "rawusage",
    "defaultqos",
    "qos",
    "qos+",
    "qos-",
];

/// Selectors `delete account` / `delete qos` accept: the entity name only.
const DELETE_NAME_ONLY_KEYS: &[&str] = &["name", "account", "qos"];

/// Selectors `delete user` accepts: the user name and an optional association
/// account. A write field such as `defaultaccount` is NOT here — delete silently
/// ignores it, which widens the removal to every association, so it must be
/// rejected rather than advertised.
const DELETE_USER_KEYS: &[&str] = &["name", "user", "account"];

/// `add`/`delete`/`show coordinator` accept an account and a user list.
/// `names`, `name`, and `user` are the same list.
const COORDINATOR_KEYS: &[&str] = &["account", "names", "name", "user"];

/// Reject keys the command does not understand, so a mistyped or unsupported
/// field errors loudly instead of being silently dropped (a dropped limit
/// reads as "set" but never enforces).
fn coordinator_names(raw: Option<&str>) -> Vec<String> {
    raw.unwrap_or("")
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .collect()
}

fn reject_unknown_keys(
    p: &std::collections::HashMap<String, String>,
    allowed: &[&str],
) -> Result<()> {
    if let Some(key) = p.keys().find(|k| !allowed.contains(&k.as_str())) {
        bail!(
            "sacctmgr: unknown field '{key}'. Supported: {}",
            allowed.join(", ")
        );
    }
    Ok(())
}

async fn connect(addr: &str) -> Result<SlurmAccountingClient<crate::authclient::AuthChannel>> {
    let channel = crate::authclient::connect(addr)
        .await
        .context("failed to connect to controller")?;
    Ok(spur_proto::accounting_client(channel))
}

/// Parse a numeric limit value. `-1` is Slurm's keyword for "no limit" and maps
/// to the INFINITE sentinel (clears the stored limit); `0` is a literal value
/// meaning "block all". Any other negative, or a value at/above INFINITE, is
/// rejected. Fails loudly instead of silently defaulting so a typo never
/// accidentally lifts or sets a limit.
fn parse_limit(key: &str, val: &str) -> Result<u32> {
    let n: i64 = val
        .parse()
        .map_err(|_| anyhow::anyhow!("invalid value for {key}=: '{val}'"))?;
    if n == -1 {
        return Ok(spur_core::accounting::INFINITE);
    }
    if n < 0 || n >= spur_core::accounting::INFINITE as i64 {
        bail!("invalid value for {key}=: '{val}'");
    }
    Ok(n as u32)
}

/// Same as `parse_limit`, but for wall-time fields that also accept Slurm's
/// `d-hh:mm:ss`/`hh:mm:ss` duration syntax (see `parse_wall_time`). `-1` clears
/// the limit (INFINITE sentinel).
fn parse_wall_limit(key: &str, val: &str) -> Result<u32> {
    if val == "-1" {
        return Ok(spur_core::accounting::INFINITE);
    }
    let minutes =
        parse_wall_time(val).ok_or_else(|| anyhow::anyhow!("invalid value for {key}=: '{val}'"))?;
    if minutes == spur_core::accounting::INFINITE {
        bail!("invalid value for {key}=: '{val}'");
    }
    Ok(minutes)
}

/// Parse a floating-point field (e.g. `fairshare=`/`usagefactor=`), failing
/// loudly instead of silently defaulting so a typo never quietly changes a
/// weight on a partial `modify`.
fn parse_f64(key: &str, val: &str) -> Result<f64> {
    val.parse()
        .map_err(|_| anyhow::anyhow!("invalid value for {key}=: '{val}'"))
}

/// Parse a signed integer field (e.g. `priority=`), failing loudly rather than
/// silently defaulting, for the same reason as `parse_f64`.
fn parse_i32(key: &str, val: &str) -> Result<i32> {
    val.parse()
        .map_err(|_| anyhow::anyhow!("invalid value for {key}=: '{val}'"))
}

/// Parse an unsigned integer field, failing loudly rather than silently
/// defaulting so a typo never quietly changes a limit on a partial `modify`.
fn parse_u32(key: &str, val: &str) -> Result<u32> {
    val.parse()
        .map_err(|_| anyhow::anyhow!("invalid value for {key}=: '{val}'"))
}

/// Look up a field by its accepted aliases in priority order, returning the key
/// the caller actually wrote alongside its value. Parsers use the returned key
/// so an invalid-value error names the exact parameter the user passed (e.g.
/// `maxrunningjobs`) rather than a canonical alias (`maxjobs`).
fn find_alias<'a>(
    p: &'a std::collections::HashMap<String, String>,
    keys: &[&'a str],
) -> Option<(&'a str, &'a str)> {
    keys.iter()
        .copied()
        .find_map(|k| p.get(k).map(|v| (k, v.as_str())))
}

/// Fields shared by `add user` and `modify user` (both upsert via the same
/// `AddUserRequest`).
#[derive(Debug, PartialEq)]
struct UserUpsertFields {
    name: String,
    account: String,
    admin: String,
    default_qos: String,
    allowed_qos: String,
    max_running_jobs: u32,
    max_submit_jobs: u32,
    grp_submit_jobs: u32,
    max_tres_per_job: String,
    grp_tres: String,
    max_wall_minutes: u32,
}

/// Resolve the association account for `add`/`modify user`. `account=` picks the
/// association to write and `defaultaccount=` marks the user's default; both map
/// to one `(account, is_default)` pair, so two different accounts are rejected —
/// honoring it would modify one association while silently clearing the default.
fn resolve_user_account(p: &std::collections::HashMap<String, String>) -> Result<String> {
    let account = match (p.get("account"), p.get("defaultaccount")) {
        (Some(a), Some(d)) if a != d => bail!(
            "account={a} and defaultaccount={d} name different accounts; \
             set the default with defaultaccount= alone or a matching account="
        ),
        (Some(a), _) => a,
        (None, Some(d)) => d,
        (None, None) => bail!("account= required"),
    };
    if account.is_empty() {
        bail!("account= must not be empty");
    }
    Ok(account.clone())
}

/// Parse the key=value params for `add user`/`modify user` into the shared
/// upsert shape. Numeric/TRES aliases mirror `add account`'s
/// `maxrunningjobs`/`maxjobs` and `add qos`'s `maxwall` for consistency
/// across entities.
fn build_add_user_request(
    p: &std::collections::HashMap<String, String>,
) -> Result<UserUpsertFields> {
    reject_unknown_keys(p, USER_KEYS)?;
    let name = p
        .get("name")
        .or_else(|| p.get("user"))
        .ok_or_else(|| anyhow::anyhow!("name= required"))?
        .clone();
    let account = resolve_user_account(p)?;
    let admin = p
        .get("adminlevel")
        .cloned()
        .unwrap_or_else(|| "none".into());
    let default_qos = p.get("defaultqos").cloned().unwrap_or_default();
    let allowed_qos = qos_assignment(p)?.unwrap_or_default();
    // An unset numeric limit sends INFINITE (clear/no-limit) on `add`; a literal
    // 0 would mean "block all" under the sentinel semantics.
    let no_limit = spur_core::accounting::INFINITE;
    let max_running_jobs: u32 = find_alias(p, &["maxrunningjobs", "maxjobs"])
        .map(|(k, v)| parse_limit(k, v))
        .transpose()?
        .unwrap_or(no_limit);
    let max_submit_jobs: u32 = p
        .get("maxsubmitjobs")
        .map(|v| parse_limit("maxsubmitjobs", v))
        .transpose()?
        .unwrap_or(no_limit);
    let grp_submit_jobs: u32 = find_alias(p, &["grpsubmit", "grpsubmitjobs"])
        .map(|(k, v)| parse_limit(k, v))
        .transpose()?
        .unwrap_or(no_limit);
    let max_tres_per_job = p.get("maxtresperjob").cloned().unwrap_or_default();
    let grp_tres = p.get("grptres").cloned().unwrap_or_default();
    let max_wall_minutes: u32 = find_alias(p, &["maxwall", "maxwallduration"])
        .map(|(k, v)| parse_wall_limit(k, v))
        .transpose()?
        .unwrap_or(no_limit);

    Ok(UserUpsertFields {
        name,
        account,
        admin,
        default_qos,
        allowed_qos,
        max_running_jobs,
        max_submit_jobs,
        grp_submit_jobs,
        max_tres_per_job,
        grp_tres,
        max_wall_minutes,
    })
}

fn list_user_filters(p: &std::collections::HashMap<String, String>) -> (String, String) {
    (
        p.get("account").cloned().unwrap_or_default(),
        p.get("name")
            .or_else(|| p.get("user"))
            .cloned()
            .unwrap_or_default(),
    )
}

async fn add(entity: &str, params: &[String], addr: &str) -> Result<()> {
    let p = parse_params(params);
    if p.contains_key("rawusage") {
        bail!("rawusage cannot be set during add; use 'sacctmgr modify' instead");
    }

    match entity.to_lowercase().as_str() {
        "account" => {
            let req = build_add_account_request(&p)?;
            let mut client = connect(addr).await?;
            client
                .create_account(req.clone())
                .await
                .context("CreateAccount RPC failed")?;

            println!("{}", added_account_summary(&req));
            Ok(())
        }
        "user" => {
            let fields = build_add_user_request(&p)?;

            let mut client = connect(addr).await?;
            client
                .add_user(AddUserRequest {
                    user: fields.name.clone(),
                    account: fields.account.clone(),
                    admin_level: Some(fields.admin.clone()),
                    // Like `modify`, send None when defaultaccount= is absent so a
                    // plain add can't silently demote a default the user already has.
                    is_default: p.get("defaultaccount").map(|da| da == &fields.account),
                    default_qos: Some(fields.default_qos.clone()),
                    allowed_qos: Some(fields.allowed_qos.clone()),
                    max_running_jobs: Some(fields.max_running_jobs),
                    max_submit_jobs: Some(fields.max_submit_jobs),
                    grp_submit_jobs: Some(fields.grp_submit_jobs),
                    max_tres_per_job: Some(fields.max_tres_per_job.clone()),
                    grp_tres: Some(fields.grp_tres.clone()),
                    max_wall_minutes: Some(fields.max_wall_minutes),
                })
                .await
                .context("AddUser RPC failed")?;

            println!(
                " Adding User(s)\n  Name       = {}\n  Account    = {}\n  Admin      = {}",
                fields.name, fields.account, fields.admin
            );
            if !fields.allowed_qos.is_empty() {
                println!("  QOS        = {}", fields.allowed_qos);
            }
            if !fields.default_qos.is_empty() {
                println!("  DefQOS     = {}", fields.default_qos);
            }
            let unset = spur_core::accounting::INFINITE;
            if fields.max_running_jobs != unset {
                println!("  MaxJobs    = {}", fields.max_running_jobs);
            }
            if fields.max_submit_jobs != unset {
                println!("  MaxSubmit  = {}", fields.max_submit_jobs);
            }
            if fields.grp_submit_jobs != unset {
                println!("  GrpSubmit  = {}", fields.grp_submit_jobs);
            }
            if fields.max_wall_minutes != unset {
                println!("  MaxWall    = {} min", fields.max_wall_minutes);
            }
            if !fields.max_tres_per_job.is_empty() {
                println!("  MaxTRES    = {}", fields.max_tres_per_job);
            }
            if !fields.grp_tres.is_empty() {
                println!("  GrpTRES    = {}", fields.grp_tres);
            }
            println!(" User added.");
            Ok(())
        }
        "qos" => {
            let req = build_add_qos_request(&p)?;
            let name = req.name.clone();
            let priority = req.priority.unwrap_or_default();
            let preempt = req.preempt_mode.clone().unwrap_or_default();
            let max_wall = req
                .max_wall_minutes
                .unwrap_or(spur_core::accounting::INFINITE);
            let max_jobs = req
                .max_jobs_per_user
                .unwrap_or(spur_core::accounting::INFINITE);

            let mut client = connect(addr).await?;
            client
                .create_qos(req)
                .await
                .context("CreateQos RPC failed")?;

            let no_limit = spur_core::accounting::INFINITE;
            println!(
                " Adding QOS(s)\n  Name       = {}\n  Priority   = {}\n  Preempt    = {}",
                name, priority, preempt
            );
            if max_wall != no_limit {
                println!("  MaxWall    = {} min", max_wall);
            }
            if max_jobs != no_limit {
                println!("  MaxJobsPU  = {}", max_jobs);
            }
            println!(" QOS added.");
            Ok(())
        }
        "coordinator" | "coordinators" => {
            reject_unknown_keys(&p, COORDINATOR_KEYS)?;
            let account = p
                .get("account")
                .ok_or_else(|| anyhow::anyhow!("account= required"))?;
            let users = coordinator_names(
                p.get("names")
                    .or_else(|| p.get("name"))
                    .or_else(|| p.get("user"))
                    .map(String::as_str),
            );
            if users.is_empty() {
                bail!("names= required");
            }
            let mut client = connect(addr).await?;
            match client
                .add_coordinator(AddCoordinatorRequest {
                    account: account.clone(),
                    users: users.clone(),
                })
                .await
            {
                Ok(_) => {
                    println!(
                        " Adding coordinator(s) {} to account {}",
                        users.join(","),
                        account
                    );
                    println!(" Done.");
                    Ok(())
                }
                Err(status) if status.code() == tonic::Code::AlreadyExists => {
                    println!(" The assignment is already there.");
                    Ok(())
                }
                Err(status) => Err(anyhow::Error::new(status).context("AddCoordinator RPC failed")),
            }
        }
        other => bail!(
            "sacctmgr: unknown entity type '{}'. Use: account, user, qos, coordinator",
            other
        ),
    }
}

async fn delete(entity: &str, params: &[String], addr: &str) -> Result<()> {
    let p = parse_params(params);

    match entity.to_lowercase().as_str() {
        "account" => {
            reject_unknown_keys(&p, DELETE_NAME_ONLY_KEYS)?;
            let name = p
                .get("name")
                .or_else(|| p.get("account"))
                .ok_or_else(|| anyhow::anyhow!("name= required"))?;

            let mut client = connect(addr).await?;
            client
                .delete_account(DeleteAccountRequest { name: name.clone() })
                .await
                .context("DeleteAccount RPC failed")?;

            println!(" Deleting account: {}", name);
            println!(" Done.");
            Ok(())
        }
        "user" => {
            reject_unknown_keys(&p, DELETE_USER_KEYS)?;
            let name = p
                .get("name")
                .or_else(|| p.get("user"))
                .ok_or_else(|| anyhow::anyhow!("name= required"))?;
            let account = p.get("account").cloned().unwrap_or_default();

            let mut client = connect(addr).await?;
            let acct_display = if account.is_empty() { "all" } else { &account };
            match client
                .remove_user(RemoveUserRequest {
                    user: name.clone(),
                    account: account.clone(),
                })
                .await
            {
                Ok(_) => {
                    println!(" Deleting user {} from account {}", name, acct_display);
                    println!(" Done.");
                    Ok(())
                }
                // Slurm prints "Nothing deleted" and exits 0 when the delete is a no-op.
                Err(status) if status.code() == tonic::Code::NotFound => {
                    println!(" Nothing deleted.");
                    Ok(())
                }
                Err(status) => Err(anyhow::Error::new(status).context("RemoveUser RPC failed")),
            }
        }
        "coordinator" | "coordinators" => {
            reject_unknown_keys(&p, COORDINATOR_KEYS)?;
            let account = p
                .get("account")
                .ok_or_else(|| anyhow::anyhow!("account= required"))?;
            let users = coordinator_names(
                p.get("names")
                    .or_else(|| p.get("name"))
                    .or_else(|| p.get("user"))
                    .map(String::as_str),
            );
            if users.is_empty() {
                bail!("names= required");
            }
            let mut client = connect(addr).await?;
            match client
                .remove_coordinator(RemoveCoordinatorRequest {
                    account: account.clone(),
                    users,
                })
                .await
            {
                Ok(_) => {
                    println!(" Deleting coordinator(s) from account {}", account);
                    println!(" Done.");
                    Ok(())
                }
                Err(status) if status.code() == tonic::Code::NotFound => {
                    println!(" Nothing deleted.");
                    Ok(())
                }
                Err(status) => {
                    Err(anyhow::Error::new(status).context("RemoveCoordinator RPC failed"))
                }
            }
        }
        "qos" => {
            reject_unknown_keys(&p, DELETE_NAME_ONLY_KEYS)?;
            let name = p
                .get("name")
                .or_else(|| p.get("qos"))
                .ok_or_else(|| anyhow::anyhow!("name= required"))?;

            let mut client = connect(addr).await?;
            client
                .delete_qos(DeleteQosRequest { name: name.clone() })
                .await
                .context("DeleteQos RPC failed")?;

            println!(" Deleting QOS: {}", name);
            println!(" Done.");
            Ok(())
        }
        other => bail!("sacctmgr: unknown entity type '{}'", other),
    }
}

/// `qos=a,b` replaces the list. `qos+=a` and `qos-=b` become `+a,-b`, which
/// the controller applies on top of whatever is already inherited. An empty
/// `qos=` clears the local edit so the parent list is used again.
fn qos_assignment(p: &std::collections::HashMap<String, String>) -> Result<Option<String>> {
    let assign = p.get("qos");
    let add = p.get("qos+");
    let remove = p.get("qos-");
    if assign.is_some() && (add.is_some() || remove.is_some()) {
        bail!("qos= replaces the list; qos+= and qos-= change it. Use one or the other");
    }
    if let Some(list) = assign {
        return Ok(Some(list.clone()));
    }
    if add.is_none() && remove.is_none() {
        return Ok(None);
    }
    let mut parts = Vec::new();
    if let Some(list) = add {
        push_qos_ops(&mut parts, list, '+')?;
    }
    if let Some(list) = remove {
        push_qos_ops(&mut parts, list, '-')?;
    }
    Ok(Some(parts.join(",")))
}

fn push_qos_ops(parts: &mut Vec<String>, list: &str, op: char) -> Result<()> {
    let names: Vec<&str> = list
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .collect();
    if names.is_empty() {
        bail!("qos{op}= needs a QOS name");
    }
    for name in names {
        parts.push(format!("{op}{name}"));
    }
    Ok(())
}

/// What `add account` prints. `Parent` is listed only when `parent=` was
/// given: leaving it out keeps an existing account's parent, so naming one
/// could contradict what is stored.
fn added_account_summary(req: &CreateAccountRequest) -> String {
    let mut lines = vec![
        " Adding Account(s)".to_owned(),
        format!("  Name       = {}", req.name),
        format!(
            "  Descr      = {}",
            req.description.as_deref().unwrap_or_default()
        ),
        format!(
            "  Org        = {}",
            req.organization.as_deref().unwrap_or_default()
        ),
    ];
    if let Some(parent) = req.parent_account.as_deref() {
        let parent = if parent.is_empty() { "root" } else { parent };
        lines.push(format!("  Parent     = {parent}"));
    }
    lines.push(format!(
        "  Fairshare  = {}",
        req.fairshare_weight.unwrap_or_default()
    ));
    if let Some(qos) = req.default_qos.as_deref().filter(|q| !q.is_empty()) {
        lines.push(format!("  DefQOS     = {qos}"));
    }
    if let Some(qos) = req.allowed_qos.as_deref().filter(|q| !q.is_empty()) {
        lines.push(format!("  QOS        = {qos}"));
    }
    lines.push(" Account added.".to_owned());
    lines.join("\n")
}

/// Build the `CreateAccountRequest` for `add account`. Every field gets its
/// default, except `parent`, which stays unset when not given: re-adding an
/// existing account must not move it to the top and drop its inherited QOS.
fn build_add_account_request(
    p: &std::collections::HashMap<String, String>,
) -> Result<CreateAccountRequest> {
    reject_unknown_keys(p, ACCOUNT_KEYS)?;
    let name = p
        .get("name")
        .or_else(|| p.get("account"))
        .ok_or_else(|| anyhow::anyhow!("name= required"))?
        .clone();
    let fairshare: f64 = p
        .get("fairshare")
        .and_then(|v| v.parse().ok())
        .unwrap_or(1.0);
    let max_jobs: u32 = find_alias(p, &["maxrunningjobs", "maxjobs"])
        .map(|(k, v)| parse_limit(k, v))
        .transpose()?
        .unwrap_or(spur_core::accounting::INFINITE);
    Ok(CreateAccountRequest {
        name,
        description: Some(p.get("description").cloned().unwrap_or_default()),
        organization: Some(p.get("organization").cloned().unwrap_or_default()),
        parent_account: p.get("parent").cloned(),
        fairshare_weight: Some(fairshare),
        max_running_jobs: Some(max_jobs),
        grp_tres: Some(p.get("grptres").cloned().unwrap_or_default()),
        default_qos: p.get("defaultqos").cloned(),
        allowed_qos: qos_assignment(p)?,
    })
}

/// Build a partial-patch `CreateAccountRequest` for `modify account`: a field
/// is `Some` only when the command restated it (so the server leaves every
/// other column untouched), and an explicitly empty value clears it.
fn build_modify_account_request(
    p: &std::collections::HashMap<String, String>,
) -> Result<CreateAccountRequest> {
    reject_unknown_keys(p, ACCOUNT_KEYS)?;
    let name = p
        .get("name")
        .or_else(|| p.get("account"))
        .ok_or_else(|| anyhow::anyhow!("name= required"))?
        .clone();
    Ok(CreateAccountRequest {
        name,
        description: p.get("description").cloned(),
        organization: p.get("organization").cloned(),
        parent_account: p.get("parent").cloned(),
        fairshare_weight: p
            .get("fairshare")
            .map(|v| parse_f64("fairshare", v))
            .transpose()?,
        max_running_jobs: find_alias(p, &["maxrunningjobs", "maxjobs"])
            .map(|(k, v)| parse_limit(k, v))
            .transpose()?,
        grp_tres: p.get("grptres").cloned(),
        default_qos: p.get("defaultqos").cloned(),
        allowed_qos: qos_assignment(p)?,
    })
}

/// Read `gracetime=` and `cleargracetime=`. A value together with a clear is
/// ambiguous, so it is refused rather than letting one intent silently win.
fn parse_grace_time_params(
    p: &std::collections::HashMap<String, String>,
) -> Result<(Option<u32>, bool)> {
    let grace_time = p
        .get("gracetime")
        .map(|v| parse_u32("gracetime", v))
        .transpose()?;
    let clear = p
        .get("cleargracetime")
        .map(|v| parse_bool("cleargracetime", v))
        .transpose()?
        .unwrap_or(false);
    if clear && grace_time.is_some() {
        bail!("gracetime= cannot be combined with cleargracetime=1");
    }
    Ok((grace_time, clear))
}

/// Build the full `CreateQosRequest` for `add qos`: unset limits default to the
/// `INFINITE` sentinel, while `grace_time` stays absent unless given.
fn build_add_qos_request(
    p: &std::collections::HashMap<String, String>,
) -> Result<CreateQosRequest> {
    reject_unknown_keys(p, QOS_KEYS)?;
    let name = p
        .get("name")
        .or_else(|| p.get("qos"))
        .ok_or_else(|| anyhow::anyhow!("name= required"))?
        .clone();
    let no_limit = spur_core::accounting::INFINITE;
    let (grace_time, clear_grace_time) = parse_grace_time_params(p)?;
    Ok(CreateQosRequest {
        name,
        description: Some(p.get("description").cloned().unwrap_or_default()),
        priority: Some(p.get("priority").and_then(|v| v.parse().ok()).unwrap_or(0)),
        preempt_mode: Some(p.get("preemptmode").cloned().unwrap_or_default()),
        preempt: p.get("preempt").cloned(),
        usage_factor: Some(
            p.get("usagefactor")
                .and_then(|v| v.parse().ok())
                .unwrap_or(1.0),
        ),
        max_jobs_per_user: Some(
            find_alias(p, &["maxjobsperuser", "maxjobspu"])
                .map(|(k, v)| parse_limit(k, v))
                .transpose()?
                .unwrap_or(no_limit),
        ),
        max_wall_minutes: Some(
            p.get("maxwall")
                .map(|v| parse_wall_limit("maxwall", v))
                .transpose()?
                .unwrap_or(no_limit),
        ),
        max_tres_per_job: Some(p.get("maxtresperjob").cloned().unwrap_or_default()),
        max_submit_jobs_per_user: Some(
            p.get("maxsubmitjobsperuser")
                .map(|v| parse_limit("maxsubmitjobsperuser", v))
                .transpose()?
                .unwrap_or(no_limit),
        ),
        max_tres_per_user: Some(p.get("maxtresperuser").cloned().unwrap_or_default()),
        grp_tres: Some(p.get("grptres").cloned().unwrap_or_default()),
        grp_wall_minutes: Some(
            p.get("grpwall")
                .map(|v| parse_wall_limit("grpwall", v))
                .transpose()?
                .unwrap_or(no_limit),
        ),
        preempt_exempt_time: p
            .get("preemptexempttime")
            .map(|v| parse_u32("preemptexempttime", v))
            .transpose()?,
        clear_preempt_exempt_time: false,
        clear_grace_time,
        grace_time,
        idle_fill_preemptable: p
            .get("idlefillpreemptable")
            .map(|v| parse_bool("idlefillpreemptable", v))
            .transpose()?,
        max_submit_jobs_per_account: Some(
            find_alias(
                p,
                &["maxsubmitjobsperaccount", "maxsubmitpa", "maxsubmitjobspa"],
            )
            .map(|(k, v)| parse_limit(k, v))
            .transpose()?
            .unwrap_or(no_limit),
        ),
        grp_submit_jobs: Some(
            find_alias(p, &["grpsubmit", "grpsubmitjobs"])
                .map(|(k, v)| parse_limit(k, v))
                .transpose()?
                .unwrap_or(no_limit),
        ),
        flags: Some(p.get("flags").cloned().unwrap_or_default()),
    })
}

/// Build a partial-patch `CreateQosRequest` for `modify qos` (see
/// `build_modify_account_request` for the presence contract).
fn build_modify_qos_request(
    p: &std::collections::HashMap<String, String>,
) -> Result<CreateQosRequest> {
    reject_unknown_keys(p, QOS_KEYS)?;
    let name = p
        .get("name")
        .or_else(|| p.get("qos"))
        .ok_or_else(|| anyhow::anyhow!("name= required"))?
        .clone();
    let (grace_time, clear_grace_time) = parse_grace_time_params(p)?;
    Ok(CreateQosRequest {
        name,
        description: p.get("description").cloned(),
        priority: p
            .get("priority")
            .map(|v| parse_i32("priority", v))
            .transpose()?,
        preempt_mode: p.get("preemptmode").cloned(),
        preempt: p.get("preempt").cloned(),
        usage_factor: p
            .get("usagefactor")
            .map(|v| parse_f64("usagefactor", v))
            .transpose()?,
        max_jobs_per_user: find_alias(p, &["maxjobsperuser", "maxjobspu"])
            .map(|(k, v)| parse_limit(k, v))
            .transpose()?,
        max_wall_minutes: p
            .get("maxwall")
            .map(|v| parse_wall_limit("maxwall", v))
            .transpose()?,
        max_tres_per_job: p.get("maxtresperjob").cloned(),
        max_submit_jobs_per_user: p
            .get("maxsubmitjobsperuser")
            .map(|v| parse_limit("maxsubmitjobsperuser", v))
            .transpose()?,
        max_tres_per_user: p.get("maxtresperuser").cloned(),
        grp_tres: p.get("grptres").cloned(),
        grp_wall_minutes: p
            .get("grpwall")
            .map(|v| parse_wall_limit("grpwall", v))
            .transpose()?,
        preempt_exempt_time: p
            .get("preemptexempttime")
            .map(|v| parse_u32("preemptexempttime", v))
            .transpose()?,
        clear_preempt_exempt_time: p
            .get("clearpreemptexempttime")
            .map(|v| is_truthy(v))
            .unwrap_or(false),
        clear_grace_time,
        grace_time,
        idle_fill_preemptable: p
            .get("idlefillpreemptable")
            .map(|v| parse_bool("idlefillpreemptable", v))
            .transpose()?,
        max_submit_jobs_per_account: find_alias(
            p,
            &["maxsubmitjobsperaccount", "maxsubmitpa", "maxsubmitjobspa"],
        )
        .map(|(k, v)| parse_limit(k, v))
        .transpose()?,
        grp_submit_jobs: find_alias(p, &["grpsubmit", "grpsubmitjobs"])
            .map(|(k, v)| parse_limit(k, v))
            .transpose()?,
        flags: p.get("flags").cloned(),
    })
}

/// Build a partial-patch `AddUserRequest` for `modify user` (see
/// `build_modify_account_request` for the presence contract). Unlike `add user`,
/// an omitted `qos`/`defaultqos` stays `None` so the server keeps the stored
/// value; the default-in-allow-list check runs only when both are restated.
fn build_modify_user_request(
    p: &std::collections::HashMap<String, String>,
) -> Result<AddUserRequest> {
    reject_unknown_keys(p, USER_KEYS)?;
    let user = p
        .get("name")
        .or_else(|| p.get("user"))
        .ok_or_else(|| anyhow::anyhow!("name= required"))?
        .clone();
    let account = resolve_user_account(p)?;
    let default_qos = p.get("defaultqos").cloned();
    let allowed_qos = qos_assignment(p)?;
    Ok(AddUserRequest {
        user,
        is_default: p.get("defaultaccount").map(|da| da == &account),
        account,
        admin_level: p.get("adminlevel").cloned(),
        default_qos,
        allowed_qos,
        max_running_jobs: find_alias(p, &["maxrunningjobs", "maxjobs"])
            .map(|(k, v)| parse_limit(k, v))
            .transpose()?,
        max_submit_jobs: p
            .get("maxsubmitjobs")
            .map(|v| parse_limit("maxsubmitjobs", v))
            .transpose()?,
        grp_submit_jobs: find_alias(p, &["grpsubmit", "grpsubmitjobs"])
            .map(|(k, v)| parse_limit(k, v))
            .transpose()?,
        max_tres_per_job: p.get("maxtresperjob").cloned(),
        grp_tres: p.get("grptres").cloned(),
        max_wall_minutes: find_alias(p, &["maxwall", "maxwallduration"])
            .map(|(k, v)| parse_wall_limit(k, v))
            .transpose()?,
    })
}

/// Modify shares `add`'s upsert RPCs, but sends only the restated fields
/// (proto3 presence) so the server preserves every unstated column.
async fn modify(entity: &str, params: &[String], addr: &str) -> Result<()> {
    let entity = entity.to_lowercase();
    let p = if entity == "account" {
        parse_modify_account_params(params)?
    } else {
        parse_params(params)
    };

    // rawusage= is a separate RPC, not part of the normal upsert.
    if let Some(raw) = p.get("rawusage") {
        return modify_raw_usage(&entity, &p, raw, addr).await;
    }

    match entity.as_str() {
        "account" => {
            let req = build_modify_account_request(&p)?;
            let name = req.name.clone();
            let mut client = connect(addr).await?;
            client
                .create_account(req)
                .await
                .context("CreateAccount (modify) RPC failed")?;
            println!(" Modified account '{}'.", name);
            Ok(())
        }
        "qos" => {
            let req = build_modify_qos_request(&p)?;
            let name = req.name.clone();
            let mut client = connect(addr).await?;
            client
                .create_qos(req)
                .await
                .context("CreateQos (modify) RPC failed")?;
            println!(" Modified QOS '{}'.", name);
            Ok(())
        }
        "user" => {
            let req = build_modify_user_request(&p)?;
            let name = req.user.clone();
            let mut client = connect(addr).await?;
            client
                .add_user(req)
                .await
                .context("AddUser (modify) RPC failed")?;
            println!(" Modified user '{}'.", name);
            Ok(())
        }
        other => bail!("sacctmgr: unknown entity type '{}'", other),
    }
}

async fn modify_raw_usage(
    entity: &str,
    p: &std::collections::HashMap<String, String>,
    raw_str: &str,
    addr: &str,
) -> Result<()> {
    let raw_usage: i64 = raw_str
        .parse()
        .with_context(|| format!("rawusage must be an integer, got '{raw_str}'"))?;

    let (user, acct_name) = match entity.to_lowercase().as_str() {
        "user" => {
            let name = p
                .get("name")
                .or_else(|| p.get("user"))
                .ok_or_else(|| anyhow::anyhow!("name= required"))?
                .clone();
            let acct = p
                .get("account")
                .ok_or_else(|| {
                    anyhow::anyhow!("account= required for user-level rawusage modification")
                })?
                .clone();
            (name, acct)
        }
        "account" => {
            let acct = p
                .get("name")
                .or_else(|| p.get("account"))
                .ok_or_else(|| anyhow::anyhow!("name= required"))?
                .clone();
            (String::new(), acct)
        }
        other => bail!("rawusage is not supported for entity type '{other}'"),
    };

    let mut client = connect(addr).await?;
    let mut request = tonic::Request::new(spur_proto::proto::ModifyUsageRequest {
        user: user.clone(),
        account: acct_name.clone(),
        raw_usage,
    });
    request.set_timeout(SACCTMGR_RPC_TIMEOUT);
    client
        .modify_usage(request)
        .await
        .context("ModifyUsage RPC failed")?;

    let target = if user.is_empty() {
        format!("account '{acct_name}'")
    } else if acct_name.is_empty() {
        format!("user '{user}'")
    } else {
        format!("user '{user}' in account '{acct_name}'")
    };
    println!(" Modified {target}: RawUsage set to {raw_usage}.");
    Ok(())
}

/// Accept Slurm's positional account selector in `modify account <name> set ...`
/// without changing the generic key/value grammar used by other entities. A
/// leading account key is the space-separated `key value` form, not a name.
fn parse_modify_account_params(
    params: &[String],
) -> Result<std::collections::HashMap<String, String>> {
    let Some(name) = params.first().filter(|param| {
        !param.contains('=')
            && !param.eq_ignore_ascii_case("where")
            && !param.eq_ignore_ascii_case("set")
            && !ACCOUNT_KEYS.contains(&param.to_lowercase().as_str())
    }) else {
        return Ok(parse_params(params));
    };

    let mut parsed = parse_params(&params[1..]);
    if parsed.contains_key("name") || parsed.contains_key("account") {
        bail!("account name specified both positionally and with name=/account=");
    }
    parsed.insert("name".into(), name.clone());
    Ok(parsed)
}

/// Entities `show` prints as hardcoded fixed-width tables, with no field-spec table behind
/// them. A new entity rendered that way belongs here.
const FIXED_WIDTH_ENTITIES: [&str; 3] = ["user", "users", "tres"];

/// Delimiting a fixed-width table hands a script padded text it cannot parse, so refuse it.
/// Unknown entities fall through to `show`, which reports them itself.
fn reject_unsupported_delimiter(entity: &str, style: format_engine::OutputStyle) -> Result<()> {
    if !style.is_delimited() || !FIXED_WIDTH_ENTITIES.contains(&entity) {
        return Ok(());
    }

    bail!(
        "sacctmgr: delimited output (-p/-P) is not supported for '{entity}'. \
         Supported entities: account, qos, association, txn"
    )
}

/// Resolve the format selector for an entity that supports `format=all`.
/// An explicit `format=` always wins; otherwise `-l`/`--long` selects the
/// all-column view.
fn long_aware_format(p: &std::collections::HashMap<String, String>, long: bool) -> Option<&str> {
    p.get("format")
        .map(String::as_str)
        .or(if long { Some("all") } else { None })
}

async fn show(
    entity: &str,
    params: &[String],
    addr: &str,
    style: format_engine::OutputStyle,
    long: bool,
) -> Result<()> {
    let p = parse_params(params);
    let entity = entity.to_lowercase();
    reject_unsupported_delimiter(&entity, style)?;

    match entity.as_str() {
        "account" | "accounts" => {
            let mut fields = account_format_fields(long_aware_format(&p, long))?;
            if p.contains_key("withcoord") {
                append_coords_column(&mut fields);
            }
            let show_coords = fields.iter().any(|token| {
                matches!(token, format_engine::FormatToken::Field(field) if field.spec == 'C')
            });

            let mut client = connect(addr).await?;
            let resp = client
                .list_accounts(ListAccountsRequest { shares: false })
                .await
                .context("ListAccounts RPC failed")?;

            let accounts = resp.into_inner().accounts;
            let coords = if show_coords {
                load_coordinator_columns(&mut client).await?.1
            } else {
                HashMap::new()
            };

            style.print_header(&fields);

            for a in &accounts {
                let cell = coords.get(&a.name).map(String::as_str).unwrap_or("");
                println!(
                    "{}",
                    style.row(&fields, &|spec| resolve_account_field(a, spec, cell))
                );
            }
            Ok(())
        }
        "user" | "users" => {
            let (account_filter, user_filter) = list_user_filters(&p);

            let mut client = connect(addr).await?;
            let resp = client
                .list_users(ListUsersRequest {
                    account: account_filter,
                    user: user_filter,
                    associations: false,
                })
                .await
                .context("ListUsers RPC failed")?;

            let users = resp.into_inner().users;
            let withcoord = p.contains_key("withcoord");
            let coords = if withcoord {
                load_coordinator_columns(&mut client).await?.0
            } else {
                HashMap::new()
            };
            let mut header = user_header_row();
            if withcoord {
                header.push_str(&format!(" {:<20}", "Coords"));
            }

            if style.shows_header() {
                println!("{header}");
                println!("{}", "-".repeat(header.len()));
            }

            for u in &users {
                let mut row = format_user_row(u);
                if withcoord {
                    let cell = coords.get(&u.name).map(String::as_str).unwrap_or("");
                    row.push_str(&format!(" {cell:<20}"));
                }
                println!("{row}");
            }
            Ok(())
        }
        "qos" => {
            let fields = format_engine::resolve_format(
                long_aware_format(&p, long),
                QOS_DEFAULT_FORMAT,
                QOS_ALL_FORMAT,
                &qos_field_spec,
                &qos_header,
                "Name, Description, Priority, Preempt, UsageFactor, \
                 GrpTRES, MaxTRES, MaxTRESPU, MaxJobsPU, MaxSubmitPU, MaxWall, GrpWall",
            )?;

            let mut client = connect(addr).await?;
            let mut qos_list = client
                .list_qos(ListQosRequest {})
                .await
                .context("ListQos RPC failed")?
                .into_inner()
                .qos_list;

            let has_name_filter = p.contains_key("name");
            if let Some(name_filter) = p.get("name") {
                filter_qos_by_name(&mut qos_list, name_filter);
            }

            style.print_header(&fields);

            if qos_list.is_empty() && !has_name_filter {
                let default_qos = QosInfo {
                    name: "normal".into(),
                    preempt_mode: String::new(),
                    usage_factor: 1.0,
                    ..Default::default()
                };
                println!(
                    "{}",
                    style.row(&fields, &|spec| resolve_qos_field(&default_qos, spec))
                );
            } else {
                for q in &qos_list {
                    println!("{}", style.row(&fields, &|spec| resolve_qos_field(q, spec)));
                }
            }
            Ok(())
        }
        "association" | "associations" | "assoc" => {
            let (account_filter, user_filter) = list_user_filters(&p);
            let fields = association_format_fields(p.get("format").map(String::as_str))?;

            let mut client = connect(addr).await?;
            // Bound the call: connect/keepalive timeouts do not cap a stalled
            // handler on a healthy transport (e.g. a server blocked on a DB
            // lock), so set a per-request deadline. The grpc-timeout header also
            // lets the server abort its own work. See AGENTS.md (no unbounded RPCs).
            let mut request = tonic::Request::new(ListUsersRequest {
                account: account_filter.clone(),
                user: user_filter.clone(),
                associations: true,
            });
            request.set_timeout(SACCTMGR_RPC_TIMEOUT);
            let resp = client
                .list_users(request)
                .await
                .context("ListUsers RPC failed")?;
            let users = resp.into_inner().users;

            // A user filter names people, so the account's own row (blank user)
            // does not belong in the result. Otherwise list the account even
            // when it has no members: that row is where account QOS lives.
            let accounts = if user_filter.is_empty() {
                load_association_accounts(&mut client, &account_filter).await?
            } else {
                Vec::new()
            };

            style.print_header(&fields);

            for line in association_lines(&accounts, &users) {
                println!(
                    "{}",
                    style.row(&fields, &|spec| { resolve_association_field(&line, spec) })
                );
            }
            Ok(())
        }
        "tres" => {
            if style.shows_header() {
                println!("{:<5} {:<15} {:<10}", "ID", "Type", "Name");
                println!("{}", "-".repeat(30));
            }
            println!("{:<5} {:<15} {:<10}", "1", "cpu", "");
            println!("{:<5} {:<15} {:<10}", "2", "mem", "");
            println!("{:<5} {:<15} {:<10}", "3", "energy", "");
            println!("{:<5} {:<15} {:<10}", "4", "node", "");
            println!("{:<5} {:<15} {:<10}", "1001", "gres/gpu", "");
            println!("{:<5} {:<15} {:<10}", "1002", "billing", "");
            Ok(())
        }
        "txn" | "transaction" | "transactions" => {
            let fields = txn_format_fields(long_aware_format(&p, long))?;
            let request = build_txn_request(&p);

            let mut client = connect(addr).await?;
            let txns = client
                .get_transactions(request)
                .await
                .context("GetTransactions RPC failed")?
                .into_inner()
                .transactions;

            style.print_header(&fields);
            for t in &txns {
                println!("{}", style.row(&fields, &|spec| resolve_txn_field(t, spec)));
            }
            Ok(())
        }
        "coordinator" | "coordinators" => {
            reject_unknown_keys(&p, COORDINATOR_KEYS)?;
            let account = p.get("account").cloned().unwrap_or_default();
            let wanted = coordinator_names(
                p.get("names")
                    .or_else(|| p.get("name"))
                    .or_else(|| p.get("user"))
                    .map(String::as_str),
            );
            let mut client = connect(addr).await?;
            let mut rows = client
                .list_coordinators(ListCoordinatorsRequest {
                    account,
                    user: String::new(),
                })
                .await
                .context("ListCoordinators RPC failed")?
                .into_inner()
                .coordinators;
            if !wanted.is_empty() {
                rows.retain(|row| wanted.iter().any(|name| name == &row.user));
            }
            if style.shows_header() {
                println!("{:<15} {:<20}", "User", "Account");
                println!("{}", "-".repeat(36));
            }
            for row in &rows {
                println!("{:<15} {:<20}", row.user, row.account);
            }
            Ok(())
        }
        other => bail!(
            "sacctmgr: unknown entity '{}'. Use: account, user, qos, association, coordinator, tres, txn",
            other
        ),
    }
}

fn filter_qos_by_name(qos_list: &mut Vec<QosInfo>, filter: &str) {
    let names: Vec<&str> = filter.split(',').map(str::trim).collect();
    qos_list.retain(|q| names.iter().any(|n| n.eq_ignore_ascii_case(&q.name)));
}

// Slurm's default `sacctmgr show transaction` columns: Time, Action, Actor,
// Where, Info. Where renders entity_type:entity_name; Info renders details JSON.
const TXN_DEFAULT_FORMAT: &str = "%-20t %-8a %-14A %-24w %-40i";
const TXN_ALL_FORMAT: &str = "%-8d %-20t %-8a %-14A %-6v %-8s %-22p %-24w %-10o %-8u %-40i";

fn txn_header(spec: char) -> &'static str {
    match spec {
        't' => "Time",
        'a' => "Action",
        'A' => "Actor",
        'w' => "Where",
        'i' => "Info",
        'o' => "Outcome",
        'v' => "Verified",
        's' => "Source",
        'd' => "ID",
        'u' => "ActorUID",
        'p' => "Peer",
        _ => "?",
    }
}

fn txn_field_spec(name: &str) -> Option<char> {
    match name.to_lowercase().as_str() {
        "time" | "timestamp" | "ts" => Some('t'),
        "action" => Some('a'),
        "actor" => Some('A'),
        "where" | "entity" => Some('w'),
        "info" | "details" => Some('i'),
        "outcome" => Some('o'),
        "verified" => Some('v'),
        "source" => Some('s'),
        "id" => Some('d'),
        "actoruid" | "uid" => Some('u'),
        "peer" | "peeraddr" => Some('p'),
        _ => None,
    }
}

fn txn_format_fields(
    format_param: Option<&str>,
) -> anyhow::Result<Vec<format_engine::FormatToken>> {
    format_engine::resolve_format(
        format_param,
        TXN_DEFAULT_FORMAT,
        TXN_ALL_FORMAT,
        &txn_field_spec,
        &txn_header,
        "Time, Action, Actor, Where, Info, Outcome, Verified, Source, ID, ActorUID, Peer",
    )
}

/// Build a `GetTransactions` request from Slurm-style `key=value` filters.
/// `action`/`outcome` are lowercased to match the stored values.
fn build_txn_request(p: &std::collections::HashMap<String, String>) -> GetTransactionsRequest {
    GetTransactionsRequest {
        actor: p.get("actor").cloned().unwrap_or_default(),
        entity_type: p
            .get("entity")
            .or_else(|| p.get("entitytype"))
            .map(|s| s.to_lowercase())
            .unwrap_or_default(),
        entity_name: p
            .get("name")
            .or_else(|| p.get("entityname"))
            .cloned()
            .unwrap_or_default(),
        action: p
            .get("action")
            .map(|s| s.to_lowercase())
            .unwrap_or_default(),
        outcome: p
            .get("outcome")
            .map(|s| s.to_lowercase())
            .unwrap_or_default(),
        peer_addr: p
            .get("peer")
            .or_else(|| p.get("peeraddr"))
            .cloned()
            .unwrap_or_default(),
        start_after: p
            .get("start")
            .and_then(|s| parse_time_arg(s))
            .map(datetime_to_proto),
        start_before: p
            .get("end")
            .and_then(|s| parse_time_arg(s))
            .map(datetime_to_proto),
        limit: p.get("limit").and_then(|s| s.parse().ok()).unwrap_or(0),
    }
}

fn resolve_txn_field(t: &TransactionRecord, spec: char) -> String {
    match spec {
        't' => t.timestamp.as_ref().map(fmt_txn_ts).unwrap_or_default(),
        'a' => t.action.clone(),
        'A' => t.actor.clone(),
        'w' => format!("{}:{}", t.entity_type, t.entity_name),
        'i' => t.details.clone(),
        'o' => t.outcome.clone(),
        'v' => if t.verified { "yes" } else { "no" }.to_string(),
        's' => t.source.clone(),
        'd' => t.id.to_string(),
        'p' => t.peer_addr.clone(),
        // Absent whenever nothing vouched for the uid, so it cannot read as root.
        'u' => t.actor_uid.map(|u| u.to_string()).unwrap_or_default(),
        _ => "?".to_string(),
    }
}

fn fmt_txn_ts(ts: &prost_types::Timestamp) -> String {
    // Sanitize nanos (never displayed) so a negative/out-of-range value can't wrap
    // via `as u32` and blank an otherwise-valid timestamp.
    let nanos = u32::try_from(ts.nanos)
        .ok()
        .filter(|n| *n < 1_000_000_000)
        .unwrap_or(0);
    chrono::DateTime::from_timestamp(ts.seconds, nanos)
        .map(|dt| dt.format("%Y-%m-%dT%H:%M:%S").to_string())
        .unwrap_or_default()
}

const ACCOUNT_DEFAULT_FORMAT: &str = "%-20N %-30D %-15O %-10P %-10S %-10G";

const ACCOUNT_ALL_FORMAT: &str = "%-20N %-30D %-15O %-10P %-10S %-10G %-10J %-15d %-40Q";

fn account_header(spec: char) -> &'static str {
    match spec {
        'N' => "Account",
        'D' => "Descr",
        'O' => "Org",
        'P' => "Parent",
        'S' => "Share",
        'G' => "GrpTRES",
        'J' => "MaxJobs",
        'C' => "Coords",
        'd' => "DefQOS",
        'Q' => "QOS",
        _ => "?",
    }
}

fn account_field_spec(name: &str) -> Option<char> {
    match name.to_lowercase().as_str() {
        "account" | "name" => Some('N'),
        "description" | "descr" => Some('D'),
        "organization" | "org" => Some('O'),
        "parent" | "parentaccount" => Some('P'),
        "share" | "fairshare" | "fairshareweight" => Some('S'),
        "grptres" => Some('G'),
        "maxjobs" | "maxrunningjobs" => Some('J'),
        "coords" | "coordinators" | "coord" => Some('C'),
        "defaultqos" | "defqos" => Some('d'),
        "qos" => Some('Q'),
        _ => None,
    }
}

/// Resolve `show account` output columns from an optional `format=` param. Shared by the handler
/// and its tests so the default/all formats and the valid-field hint stay in one place.
fn account_format_fields(
    format_param: Option<&str>,
) -> anyhow::Result<Vec<format_engine::FormatToken>> {
    format_engine::resolve_format(
        format_param,
        ACCOUNT_DEFAULT_FORMAT,
        ACCOUNT_ALL_FORMAT,
        &account_field_spec,
        &account_header,
        "Account, Descr, Org, Parent, Share, GrpTRES, MaxJobs, Coords, DefQOS, QOS",
    )
}

/// `withcoord` adds the column when the caller's format did not already ask for it.
fn append_coords_column(fields: &mut Vec<format_engine::FormatToken>) {
    if fields
        .iter()
        .any(|token| matches!(token, format_engine::FormatToken::Field(field) if field.spec == 'C'))
    {
        return;
    }
    fields.push(format_engine::FormatToken::Literal(" ".to_string()));
    fields.push(format_engine::FormatToken::Field(
        format_engine::FormatField {
            spec: 'C',
            width: 20,
            right_align: false,
            truncate: None,
            header: "Coords".to_string(),
        },
    ));
}

async fn load_association_accounts(
    client: &mut SlurmAccountingClient<crate::authclient::AuthChannel>,
    account_filter: &str,
) -> Result<Vec<AccountInfo>> {
    let mut request = tonic::Request::new(ListAccountsRequest { shares: false });
    request.set_timeout(SACCTMGR_RPC_TIMEOUT);
    visible_association_accounts(client.list_accounts(request).await, account_filter)
}

/// Account rows are an addition to the user rows. A caller the controller
/// denies the account list (`private_data = ["accounts"]`, coordinating
/// nothing) still gets their user rows, just without the account definitions.
/// `Unavailable` covers both the controller's cache-loading fence and a lost
/// transport, which the CLI cannot tell apart, so the omission is reported.
fn visible_association_accounts(
    listed: Result<tonic::Response<ListAccountsResponse>, tonic::Status>,
    account_filter: &str,
) -> Result<Vec<AccountInfo>> {
    match listed {
        Ok(resp) => Ok(resp
            .into_inner()
            .accounts
            .into_iter()
            .filter(|a| account_filter.is_empty() || a.name == account_filter)
            .collect()),
        Err(status) if status.code() == tonic::Code::PermissionDenied => Ok(Vec::new()),
        Err(status) if status.code() == tonic::Code::Unavailable => {
            eprintln!("sacctmgr: account rows omitted: {}", status.message());
            Ok(Vec::new())
        }
        Err(status) => Err(status).context("ListAccounts RPC failed"),
    }
}

/// `(accounts by user, users by account)`, names joined and sorted. A caller
/// who is denied the coordinator list gets empty columns rather than a failed
/// `show user`; they coordinate nothing, and other assignments stay hidden.
async fn load_coordinator_columns(
    client: &mut SlurmAccountingClient<crate::authclient::AuthChannel>,
) -> Result<(HashMap<String, String>, HashMap<String, String>)> {
    match client
        .list_coordinators(ListCoordinatorsRequest {
            account: String::new(),
            user: String::new(),
        })
        .await
    {
        Ok(resp) => Ok(coordinator_columns(&resp.into_inner().coordinators)),
        Err(status) if status.code() == tonic::Code::PermissionDenied => {
            Ok((HashMap::new(), HashMap::new()))
        }
        Err(status) => Err(status).context("ListCoordinators RPC failed"),
    }
}

fn coordinator_columns(
    rows: &[CoordinatorInfo],
) -> (HashMap<String, String>, HashMap<String, String>) {
    let mut by_user: HashMap<String, Vec<&str>> = HashMap::new();
    let mut by_account: HashMap<String, Vec<&str>> = HashMap::new();
    for row in rows {
        by_user
            .entry(row.user.clone())
            .or_default()
            .push(row.account.as_str());
        by_account
            .entry(row.account.clone())
            .or_default()
            .push(row.user.as_str());
    }
    (join_names(by_user), join_names(by_account))
}

fn join_names(groups: HashMap<String, Vec<&str>>) -> HashMap<String, String> {
    groups
        .into_iter()
        .map(|(key, mut names)| {
            names.sort_unstable();
            names.dedup();
            (key, names.join(","))
        })
        .collect()
}

/// Render a numeric limit, blank when unset/unlimited (the INFINITE sentinel);
/// Slurm shows "no limit" as an empty cell. A literal 0 renders as "0".
pub(crate) fn blank_if_unset(v: u32) -> String {
    if v == spur_core::accounting::INFINITE {
        String::new()
    } else {
        v.to_string()
    }
}

/// Render a numeric value, blank when zero. Used for `preempt_exempt_time`,
/// whose absence is carried as `None` (not the `INFINITE` sentinel).
fn blank_if_zero(v: u32) -> String {
    if v == 0 {
        String::new()
    } else {
        v.to_string()
    }
}

fn user_header_row() -> String {
    format!(
        "{:<15} {:<20} {:<10} {:<20} {:<20} {:<15} {:<10} {:<10} {:<10} {:<10} {:<16} {:<16}",
        "User",
        "Account",
        "Admin",
        "Default Acct",
        "QOS",
        "Def QOS",
        "MaxJobs",
        "MaxSubmit",
        "GrpSubmit",
        "MaxWall",
        "MaxTRES",
        "GrpTRES",
    )
}

fn format_user_row(u: &UserInfo) -> String {
    format!(
        "{:<15} {:<20} {:<10} {:<20} {:<20} {:<15} {:<10} {:<10} {:<10} {:<10} {:<16} {:<16}",
        u.name,
        u.account,
        u.admin_level,
        u.default_account,
        u.allowed_qos,
        u.default_qos,
        blank_if_unset(u.max_running_jobs),
        blank_if_unset(u.max_submit_jobs),
        blank_if_unset(u.grp_submit_jobs),
        blank_if_unset(u.max_wall_minutes),
        u.max_tres_per_job,
        u.grp_tres,
    )
}

struct AssociationLine {
    user: String,
    account: String,
    partition: String,
    /// `None` when the controller omits the weight; a stored 0 is `Some(0)`.
    share: Option<u32>,
    qos: String,
    default_qos: String,
}

fn user_association_line(user: &UserInfo) -> AssociationLine {
    AssociationLine {
        user: user.name.clone(),
        account: user.account.clone(),
        partition: user.partition.clone(),
        share: user.fairshare,
        qos: user.allowed_qos.clone(),
        default_qos: user.default_qos.clone(),
    }
}

/// Account rows (blank user) followed by that account's users. `accounts` is
/// empty when the listing is filtered to one user; only that user's rows are
/// returned. A user whose account is missing from `accounts` is still appended.
fn association_lines(accounts: &[AccountInfo], users: &[UserInfo]) -> Vec<AssociationLine> {
    if accounts.is_empty() {
        return users.iter().map(user_association_line).collect();
    }
    let mut lines = Vec::new();
    let mut placed = std::collections::HashSet::new();
    for account in accounts {
        lines.push(AssociationLine {
            user: String::new(),
            account: account.name.clone(),
            partition: String::new(),
            // Same truncation `show account` uses for the Share column.
            share: Some(account.fairshare_weight as u32),
            qos: account.allowed_qos.clone(),
            default_qos: account.default_qos.clone(),
        });
        for user in users.iter().filter(|u| u.account == account.name) {
            placed.insert((user.name.clone(), user.account.clone()));
            lines.push(user_association_line(user));
        }
    }
    for user in users {
        if placed.insert((user.name.clone(), user.account.clone())) {
            lines.push(user_association_line(user));
        }
    }
    lines
}

const ASSOCIATION_DEFAULT_FORMAT: &str = "%-15U %-20A %-15P %-10S %-30Q %-10D";

fn association_header(spec: char) -> &'static str {
    match spec {
        'U' => "User",
        'A' => "Account",
        'P' => "Partition",
        'S' => "Share",
        'Q' => "QOS",
        'D' => "Default",
        _ => "?",
    }
}

fn association_field_spec(name: &str) -> Option<char> {
    match name.to_lowercase().as_str() {
        "user" | "name" => Some('U'),
        "account" => Some('A'),
        "partition" => Some('P'),
        "share" | "fairshare" | "fairshareweight" => Some('S'),
        "qos" | "allowedqos" => Some('Q'),
        "default" | "defaultqos" => Some('D'),
        _ => None,
    }
}

fn association_format_fields(
    format_param: Option<&str>,
) -> anyhow::Result<Vec<format_engine::FormatToken>> {
    format_engine::resolve_format(
        format_param,
        ASSOCIATION_DEFAULT_FORMAT,
        ASSOCIATION_DEFAULT_FORMAT,
        &association_field_spec,
        &association_header,
        "User, Account, Partition, Share, QOS, Default",
    )
}

fn resolve_association_field(line: &AssociationLine, spec: char) -> String {
    match spec {
        'U' => line.user.clone(),
        'A' => line.account.clone(),
        'P' => line.partition.clone(),
        'S' => line
            .share
            .map(|share| share.to_string())
            .unwrap_or_default(),
        'Q' => line.qos.clone(),
        'D' => line.default_qos.clone(),
        _ => "?".into(),
    }
}

fn resolve_account_field(a: &AccountInfo, spec: char, coords: &str) -> String {
    match spec {
        'N' => a.name.clone(),
        'D' => a.description.clone(),
        'O' => a.organization.clone(),
        'P' => a.parent_account.clone(),
        'S' => (a.fairshare_weight as u32).to_string(),
        'G' => a.grp_tres.clone(),
        'J' => blank_if_unset(a.max_running_jobs),
        'C' => coords.to_string(),
        'd' => a.default_qos.clone(),
        'Q' => a.allowed_qos.clone(),
        _ => "?".into(),
    }
}

const QOS_DEFAULT_FORMAT: &str =
    "%-15N %-8p %-10P %-20Q %-12U %-10J %-10S %-10W %-10w %-14F %-20T %-20V %-20G";

const QOS_ALL_FORMAT: &str = "%-15N %-30D %-8p %-10P %-20Q %-20E %-10g %-12U %-10J %-10S %-12A %-12B %-10W %-10w %-14F %-22I %-20T %-20V %-20G";

fn qos_header(spec: char) -> &'static str {
    match spec {
        'N' => "Name",
        'D' => "Descr",
        'p' => "Priority",
        'P' => "PreemptMode",
        'Q' => "Preempt",
        'E' => "PreemptExemptTime",
        'g' => "GraceTime",
        'I' => "IdleFillPreemptable",
        'U' => "UsageFactor",
        'G' => "GrpTRES",
        'T' => "MaxTRES",
        'V' => "MaxTRESPU",
        'J' => "MaxJobsPU",
        'S' => "MaxSubmitPU",
        'A' => "MaxSubmitPA",
        'B' => "GrpSubmit",
        'W' => "MaxWall",
        'w' => "GrpWall",
        'F' => "Flags",
        _ => "?",
    }
}

fn qos_field_spec(name: &str) -> Option<char> {
    match name.to_lowercase().as_str() {
        "name" => Some('N'),
        "description" | "descr" => Some('D'),
        "priority" | "prio" => Some('p'),
        "preemptmode" => Some('P'),
        "preempt" => Some('Q'),
        "preemptexempttime" => Some('E'),
        "gracetime" => Some('g'),
        "idlefillpreemptable" => Some('I'),
        "usagefactor" => Some('U'),
        "grptres" => Some('G'),
        "maxtres" | "maxtrespj" | "maxtresperjob" => Some('T'),
        "maxtrespu" | "maxtresperuser" => Some('V'),
        "maxjobspu" | "maxjobsperuser" => Some('J'),
        "maxsubmitpu" | "maxsubmitjobspu" | "maxsubmitjobsperuser" => Some('S'),
        "maxsubmitpa" | "maxsubmitjobspa" | "maxsubmitjobsperaccount" => Some('A'),
        "grpsubmit" | "grpsubmitjobs" => Some('B'),
        "maxwall" | "maxwalldurationperjob" => Some('W'),
        "grpwall" => Some('w'),
        "flags" => Some('F'),
        _ => None,
    }
}

fn resolve_qos_field(q: &QosInfo, spec: char) -> String {
    match spec {
        'N' => q.name.clone(),
        'D' => q.description.clone(),
        'p' => q.priority.to_string(),
        'P' => q.preempt_mode.clone(),
        'Q' => q.preempt.clone(),
        'E' => q.preempt_exempt_time.map(blank_if_zero).unwrap_or_default(),
        'g' => q.grace_time.map(|v| v.to_string()).unwrap_or_default(),
        'I' => if q.idle_fill_preemptable { "yes" } else { "no" }.into(),
        'U' => format!("{}", q.usage_factor),
        'G' => q.grp_tres.clone(),
        'T' => q.max_tres_per_job.clone(),
        'V' => q.max_tres_per_user.clone(),
        'J' => blank_if_unset(q.max_jobs_per_user),
        'S' => blank_if_unset(q.max_submit_jobs_per_user),
        'A' => blank_if_unset(q.max_submit_jobs_per_account),
        'B' => blank_if_unset(q.grp_submit_jobs),
        'W' => blank_if_unset(q.max_wall_minutes),
        'w' => blank_if_unset(q.grp_wall_minutes),
        'F' => q.flags.clone(),
        _ => "?".into(),
    }
}

/// Parse wall time strings like "60" (minutes), "1:00:00" (h:m:s), "1-00:00:00" (d-h:m:s)
/// Returns total minutes.
fn parse_wall_time(s: &str) -> Option<u32> {
    // Try plain integer (minutes)
    if let Ok(mins) = s.parse::<u32>() {
        return Some(mins);
    }

    // Try d-hh:mm:ss
    if let Some((days_str, rest)) = s.split_once('-') {
        let days: u32 = days_str.parse().ok()?;
        let parts: Vec<&str> = rest.split(':').collect();
        let (h, m) = match parts.len() {
            2 => (parts[0].parse::<u32>().ok()?, parts[1].parse::<u32>().ok()?),
            3 => (parts[0].parse::<u32>().ok()?, parts[1].parse::<u32>().ok()?),
            _ => return None,
        };
        return Some(days * 24 * 60 + h * 60 + m);
    }

    // Try hh:mm:ss or hh:mm
    let parts: Vec<&str> = s.split(':').collect();
    match parts.len() {
        2 => {
            let h: u32 = parts[0].parse().ok()?;
            let m: u32 = parts[1].parse().ok()?;
            Some(h * 60 + m)
        }
        3 => {
            let h: u32 = parts[0].parse().ok()?;
            let m: u32 = parts[1].parse().ok()?;
            Some(h * 60 + m)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_add_user_request_parses_defaultqos() {
        let p = parse_params(&[
            "name=testuser".into(),
            "account=testacct".into(),
            "defaultqos=highprio".into(),
        ]);
        let fields = build_add_user_request(&p).unwrap();
        assert_eq!(fields.name, "testuser");
        assert_eq!(fields.account, "testacct");
        assert_eq!(fields.admin, "none");
        assert_eq!(fields.default_qos, "highprio");
    }

    #[test]
    fn build_add_user_request_parses_qos_allow_list() {
        let p = parse_params(&[
            "name=testuser".into(),
            "account=testacct".into(),
            "qos=highprio,lowprio".into(),
            "defaultqos=highprio".into(),
        ]);
        let fields = build_add_user_request(&p).unwrap();
        assert_eq!(fields.allowed_qos, "highprio,lowprio");
        assert_eq!(fields.default_qos, "highprio");
    }

    #[test]
    fn build_add_user_request_allowed_qos_absent_is_empty() {
        let p = parse_params(&["name=testuser".into(), "account=testacct".into()]);
        let fields = build_add_user_request(&p).unwrap();
        assert_eq!(fields.allowed_qos, "");
    }

    #[test]
    fn build_add_user_request_leaves_default_qos_access_to_the_controller() {
        // Only the controller sees the inherited list, so it alone decides
        // whether the default is usable.
        let p = parse_params(&[
            "name=testuser".into(),
            "account=testacct".into(),
            "qos=highprio,lowprio".into(),
            "defaultqos=other-teams-qos".into(),
        ]);
        let fields = build_add_user_request(&p).unwrap();
        assert_eq!(fields.default_qos, "other-teams-qos");
    }

    #[test]
    fn build_add_user_request_allows_defaultqos_alone_without_a_list() {
        let p = parse_params(&[
            "name=testuser".into(),
            "account=testacct".into(),
            "defaultqos=highprio".into(),
        ]);
        assert!(build_add_user_request(&p).is_ok());
    }

    /// Parse a per-entity help block ("  <entity>  f1, f2, ...\n            f3")
    /// into (entity, fields). A non-indented line starts a new entity (its first
    /// word); a deeper-indented line continues the previous one. The field table
    /// runs from the header to the first blank line, so a trailing free-form
    /// paragraph (e.g. a "Note:" after a blank line) is not parsed. Parenthetical
    /// prose is dropped so a note like "(omit account ...)" is not a field.
    fn parse_entity_help(help: &str) -> Vec<(String, Vec<String>)> {
        let mut out: Vec<(String, Vec<String>)> = Vec::new();
        for line in help.lines().skip(1) {
            // The table ends at the first blank line; anything after is prose.
            if line.trim().is_empty() {
                break;
            }
            // Strip any parenthetical prose before tokenizing.
            let cleaned = {
                let mut s = String::new();
                let mut depth = 0;
                for c in line.trim().chars() {
                    match c {
                        '(' => depth += 1,
                        ')' => depth = (depth - 1).max(0),
                        _ if depth == 0 => s.push(c),
                        _ => {}
                    }
                }
                s
            };
            let mut tokens: Vec<String> = cleaned
                .split(|c: char| c.is_whitespace() || c == ',')
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(str::to_string)
                .collect();
            if tokens.is_empty() {
                continue;
            }
            let indented =
                line.starts_with("    ") && line.chars().take_while(|c| *c == ' ').count() >= 6;
            if indented {
                if let Some(last) = out.last_mut() {
                    last.1.extend(tokens);
                }
            } else {
                let entity = tokens.remove(0);
                out.push((entity, tokens));
            }
        }
        out
    }

    fn keys_for(entity: &str) -> &'static [&'static str] {
        match entity {
            "account" => ACCOUNT_KEYS,
            "user" => USER_KEYS,
            "qos" => QOS_KEYS,
            other => panic!("help names an unknown entity '{other}'"),
        }
    }

    /// Every field named under an entity in add/modify `--help` must be a key
    /// THAT entity's handler accepts — checked per entity, so a field advertised
    /// under the wrong entity is caught, not masked by pooling all keys together.
    #[test]
    fn add_and_modify_help_only_name_each_entitys_accepted_keys() {
        for help in [ADD_FIELDS_HELP, MODIFY_FIELDS_HELP] {
            for (entity, fields) in parse_entity_help(help) {
                let accepted = keys_for(&entity);
                for field in fields {
                    assert!(
                        accepted.contains(&field.as_str()),
                        "{entity} help advertises '{field}', which {entity} does not accept",
                    );
                }
            }
        }
    }

    /// `clearpreemptexempttime` is a modify-only clearing operation; it must be
    /// advertised by modify help and absent from add help.
    #[test]
    fn modify_help_advertises_clear_preempt_exempt_but_add_does_not() {
        assert!(MODIFY_FIELDS_HELP.contains("clearpreemptexempttime"));
        assert!(!ADD_FIELDS_HELP.contains("clearpreemptexempttime"));
    }

    /// show help must match what each handler actually filters on: account
    /// honors only `format`; qos honors `name` (filter_qos_by_name) and `format`;
    /// user honors `account`/`user`; association adds `format`. Guards against
    /// advertising a filter the handler ignores (e.g. account `name=`) or hiding
    /// one it honors (qos `name`, the association filters).
    #[test]
    fn show_help_matches_each_handlers_real_filters() {
        let entities = parse_entity_help(SHOW_FIELDS_HELP);
        let fields_of = |name: &str| -> Vec<String> {
            entities
                .iter()
                .find(|(e, _)| e == name)
                .map(|(_, f)| f.clone())
                .unwrap_or_default()
        };

        // account ignores name=, so help must not claim it; format is all it honors.
        assert_eq!(fields_of("account"), vec!["format"]);
        // qos honors both name= and format=.
        assert_eq!(fields_of("qos"), vec!["name", "format"]);
        // association honors account/user filters (list_user_filters) — these
        // must be advertised, and the old "no filters" wording is gone.
        let assoc = fields_of("association");
        assert!(assoc.contains(&"account".to_string()));
        assert!(assoc.contains(&"user".to_string()));
        assert!(assoc.contains(&"format".to_string()));
        assert!(!SHOW_FIELDS_HELP.contains("no filters"));
    }

    fn render_default_association(
        user: &str,
        account: &str,
        partition: &str,
        share: Option<u32>,
        qos: &str,
        default_qos: &str,
    ) -> String {
        let line = AssociationLine {
            user: user.into(),
            account: account.into(),
            partition: partition.into(),
            share,
            qos: qos.into(),
            default_qos: default_qos.into(),
        };
        format_engine::format_row(
            &association_format_fields(None).expect("default association format is valid"),
            &|spec| resolve_association_field(&line, spec),
        )
    }

    #[test]
    fn association_row_renders_user_account_share_and_default() {
        // Partition is blank (all-partitions association) and so collapses out.
        let row = render_default_association("amd", "carbonara", "", Some(1), "", "blocked");
        let cols: Vec<&str> = row.split_whitespace().collect();
        assert_eq!(cols, vec!["amd", "carbonara", "1", "blocked"]);
    }

    #[test]
    fn association_row_share_blank_when_absent_but_zero_when_present() {
        // An older controller omits the weight (None) -> blank, not a misleading 0.
        let absent = render_default_association("amd", "aac", "", None, "", "normal");
        assert_eq!(
            absent.split_whitespace().collect::<Vec<_>>(),
            vec!["amd", "aac", "normal"],
            "absent share must collapse out (blank), leaving no Share column value"
        );
        // A real stored 0 is distinct and renders "0".
        let zero = render_default_association("amd", "aac", "", Some(0), "", "normal");
        assert_eq!(
            zero.split_whitespace().collect::<Vec<_>>(),
            vec!["amd", "aac", "0", "normal"]
        );
    }

    #[test]
    fn association_row_shows_partition_when_scoped() {
        let row = render_default_association("amd", "aac", "gpu", Some(4), "", "normal");
        let cols: Vec<&str> = row.split_whitespace().collect();
        assert_eq!(cols, vec!["amd", "aac", "gpu", "4", "normal"]);
    }

    #[test]
    fn association_row_shows_qos_allow_list() {
        let row = render_default_association(
            "",
            "amd-collectives",
            "",
            Some(1),
            "amd-collectives-qos,amd-burst-qos",
            "",
        );
        let cols: Vec<&str> = row.split_whitespace().collect();
        assert_eq!(
            cols,
            vec!["amd-collectives", "1", "amd-collectives-qos,amd-burst-qos"]
        );
    }

    #[test]
    fn association_format_selects_only_requested_qos_column() {
        let fields = association_format_fields(Some("QOS")).unwrap();
        let line = AssociationLine {
            user: String::new(),
            account: "amd-collectives".into(),
            partition: String::new(),
            share: Some(1),
            qos: "amd-collectives-qos,amd-burst-qos".into(),
            default_qos: String::new(),
        };

        assert_eq!(fields.len(), 1);
        assert_eq!(
            format_engine::format_row(&fields, &|spec| resolve_association_field(&line, spec)),
            "amd-collectives-qos,amd-burst-qos"
        );
    }

    #[test]
    fn association_format_rejects_unknown_column() {
        assert!(association_format_fields(Some("bogus")).is_err());
    }

    #[test]
    fn association_lines_include_account_qos_when_the_account_has_no_users() {
        let accounts = vec![AccountInfo {
            name: "amd-collectives".into(),
            fairshare_weight: 1.0,
            allowed_qos: "amd-collectives-qos,amd-burst-qos".into(),
            ..Default::default()
        }];
        let lines = association_lines(&accounts, &[]);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].user, "");
        assert_eq!(lines[0].account, "amd-collectives");
        assert_eq!(lines[0].qos, "amd-collectives-qos,amd-burst-qos");
        assert_eq!(lines[0].default_qos, "");
    }

    #[test]
    fn association_lines_keep_a_users_own_qos_under_the_account_row() {
        let accounts = vec![AccountInfo {
            name: "amd-collectives".into(),
            fairshare_weight: 1.0,
            allowed_qos: "amd-collectives-qos,amd-burst-qos".into(),
            ..Default::default()
        }];
        let users = vec![UserInfo {
            name: "alice".into(),
            account: "amd-collectives".into(),
            allowed_qos: "amd-burst-qos".into(),
            default_qos: "amd-burst-qos".into(),
            fairshare: Some(4),
            ..Default::default()
        }];
        let lines = association_lines(&accounts, &users);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].user, "");
        assert_eq!(lines[0].qos, "amd-collectives-qos,amd-burst-qos");
        assert_eq!(lines[1].user, "alice");
        assert_eq!(lines[1].qos, "amd-burst-qos");
        assert_eq!(lines[1].share, Some(4));
    }

    #[test]
    fn association_lines_skip_the_account_row_when_no_accounts_are_given() {
        let users = vec![UserInfo {
            name: "alice".into(),
            account: "amd-collectives".into(),
            allowed_qos: "amd-burst-qos".into(),
            ..Default::default()
        }];
        let lines = association_lines(&[], &users);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].user, "alice");
    }

    fn listed_accounts(
        names: &[&str],
    ) -> Result<tonic::Response<ListAccountsResponse>, tonic::Status> {
        Ok(tonic::Response::new(ListAccountsResponse {
            accounts: names
                .iter()
                .map(|name| AccountInfo {
                    name: (*name).into(),
                    ..Default::default()
                })
                .collect(),
            partial: false,
        }))
    }

    #[test]
    fn association_accounts_are_dropped_when_the_caller_may_not_list_accounts() {
        let denied = Err(tonic::Status::permission_denied(
            "account definitions are visible to their coordinators",
        ));
        let accounts = visible_association_accounts(denied, "").expect("denial is not an error");
        assert!(accounts.is_empty());
    }

    #[test]
    fn association_accounts_are_dropped_while_the_controller_is_unavailable() {
        let loading = Err(tonic::Status::unavailable(
            "association cache is still loading",
        ));
        let accounts = visible_association_accounts(loading, "").expect("user rows still print");
        assert!(accounts.is_empty());
    }

    #[test]
    fn association_accounts_surface_other_failures() {
        let failed = Err(tonic::Status::internal("database error"));
        let err = visible_association_accounts(failed, "").unwrap_err();
        assert!(
            format!("{err:#}").contains("ListAccounts RPC failed"),
            "unexpected error: {err:#}"
        );
    }

    #[test]
    fn association_accounts_honor_the_account_filter() {
        let all = visible_association_accounts(listed_accounts(&["physics", "chemistry"]), "")
            .expect("listing succeeds");
        assert_eq!(all.len(), 2);

        let one =
            visible_association_accounts(listed_accounts(&["physics", "chemistry"]), "physics")
                .expect("listing succeeds");
        assert_eq!(one.len(), 1);
        assert_eq!(one[0].name, "physics");
    }

    #[test]
    fn modify_account_accepts_a_positional_name() {
        let p = parse_modify_account_params(&[
            "amd-collectives".into(),
            "set".into(),
            "qos=highprio,normal".into(),
        ])
        .unwrap();
        let req = build_modify_account_request(&p).unwrap();
        assert_eq!(req.name, "amd-collectives");
        assert_eq!(req.allowed_qos.as_deref(), Some("highprio,normal"));
    }

    #[test]
    fn modify_account_rejects_ambiguous_positional_name() {
        let err = parse_modify_account_params(&[
            "amd-collectives".into(),
            "name=other".into(),
            "set".into(),
            "qos=highprio".into(),
        ])
        .unwrap_err();
        assert!(err.to_string().contains("specified both"));
    }

    #[test]
    fn modify_account_keeps_the_space_separated_key_value_form() {
        let p = parse_modify_account_params(&[
            "fairshare".into(),
            "80".into(),
            "where".into(),
            "name=ml".into(),
        ])
        .unwrap();
        assert_eq!(p.get("name").map(String::as_str), Some("ml"));
        assert_eq!(p.get("fairshare").map(String::as_str), Some("80"));

        let p = parse_modify_account_params(&[
            "name".into(),
            "ml".into(),
            "set".into(),
            "qos=normal".into(),
        ])
        .unwrap();
        assert_eq!(p.get("name").map(String::as_str), Some("ml"));
        assert_eq!(p.get("qos").map(String::as_str), Some("normal"));
    }

    #[test]
    fn delete_user_rejects_a_write_field_that_would_widen_the_removal() {
        // `delete user name=alice defaultaccount=physics` silently ignores
        // defaultaccount and removes every association; it must error instead.
        let p = parse_params(&["name=alice".into(), "defaultaccount=physics".into()]);
        let err = reject_unknown_keys(&p, DELETE_USER_KEYS).unwrap_err();
        assert!(err.to_string().contains("unknown field 'defaultaccount'"));
    }

    #[test]
    fn delete_user_accepts_name_and_account_selectors() {
        let p = parse_params(&["name=alice".into(), "account=physics".into()]);
        assert!(reject_unknown_keys(&p, DELETE_USER_KEYS).is_ok());
    }

    #[test]
    fn coordinator_names_split_a_comma_list() {
        assert_eq!(
            coordinator_names(Some("alice, bob")),
            vec!["alice".to_string(), "bob".to_string()]
        );
        assert!(coordinator_names(None).is_empty());
    }

    #[test]
    fn coordinator_rejects_a_field_it_does_not_apply() {
        let p = parse_params(&["account=ml".into(), "fairshare=10".into()]);
        let err = reject_unknown_keys(&p, COORDINATOR_KEYS).unwrap_err();
        assert!(err.to_string().contains("unknown field 'fairshare'"));
    }

    #[test]
    fn withcoord_is_a_flag_and_does_not_swallow_the_next_field() {
        let p = parse_params(&["withcoord".into(), "name=alice".into()]);
        assert!(p.contains_key("withcoord"));
        assert_eq!(p.get("name").map(String::as_str), Some("alice"));

        let p = parse_params(&["WithCoord".into()]);
        assert!(p.contains_key("withcoord"));
        assert_eq!(p.len(), 1);
    }

    #[test]
    fn coordinator_columns_group_users_and_accounts() {
        let rows = vec![
            CoordinatorInfo {
                user: "bob".into(),
                account: "physics".into(),
            },
            CoordinatorInfo {
                user: "alice".into(),
                account: "gpu".into(),
            },
            CoordinatorInfo {
                user: "alice".into(),
                account: "physics".into(),
            },
        ];
        let (by_user, by_account) = coordinator_columns(&rows);
        assert_eq!(
            by_user.get("alice").map(String::as_str),
            Some("gpu,physics")
        );
        assert_eq!(by_user.get("bob").map(String::as_str), Some("physics"));
        assert_eq!(
            by_account.get("physics").map(String::as_str),
            Some("alice,bob")
        );
        assert_eq!(by_account.get("gpu").map(String::as_str), Some("alice"));
    }

    #[test]
    fn delete_help_does_not_advertise_the_dangerous_write_fields() {
        // The whole point of a separate delete reference: it must NOT list write
        // fields that delete ignores (defaultaccount, qos, limits), which would
        // lead a user into an all-association removal.
        for ignored in ["defaultaccount", "adminlevel", "maxrunningjobs", "grptres"] {
            assert!(
                !DELETE_FIELDS_HELP.contains(ignored),
                "delete help must not advertise the ignored write field '{ignored}'",
            );
        }
        // It must still name the real selectors.
        assert!(DELETE_FIELDS_HELP.contains("name"));
        assert!(DELETE_FIELDS_HELP.contains("account"));
    }

    #[test]
    fn reject_unknown_keys_flags_dropped_field() {
        // A field the command doesn't read must error, not be silently dropped
        // (a dropped limit reads as "set" but never enforces).
        let p = parse_params(&["name=normal".into(), "bogusfield=1".into()]);
        let err = reject_unknown_keys(&p, QOS_KEYS).unwrap_err();
        assert!(err.to_string().contains("unknown field 'bogusfield'"));
    }

    #[test]
    fn reject_unknown_keys_accepts_every_parsed_qos_field() {
        // Every input key the add/modify qos handlers read must be in the
        // allowlist, otherwise reject_unknown_keys bounces it before parsing
        // (grpwall regressed this way: parsed and shown, but not allowlisted).
        let parsed_fields = [
            "name",
            "description",
            "priority",
            "preemptmode",
            "usagefactor",
            "maxjobsperuser",
            "maxwall",
            "maxtresperjob",
            "maxsubmitjobsperuser",
            "maxsubmitjobsperaccount",
            "grpsubmit",
            "maxtresperuser",
            "grptres",
            "grpwall",
            "flags",
        ];
        for field in parsed_fields {
            let p = parse_params(&["name=normal".into(), format!("{field}=1")]);
            assert!(
                reject_unknown_keys(&p, QOS_KEYS).is_ok(),
                "QOS field '{field}' is read by the handler but missing from QOS_KEYS"
            );
        }
    }

    #[test]
    fn reject_unknown_keys_accepts_every_parsed_user_field() {
        let parsed_fields = [
            "name",
            "user",
            "account",
            "defaultaccount",
            "adminlevel",
            "defaultqos",
            "qos",
            "maxrunningjobs",
            "maxjobs",
            "maxsubmitjobs",
            "grpsubmit",
            "maxtresperjob",
            "grptres",
            "maxwall",
            "maxwallduration",
        ];
        for field in parsed_fields {
            let p = parse_params(&["name=testuser".into(), format!("{field}=1")]);
            assert!(
                reject_unknown_keys(&p, USER_KEYS).is_ok(),
                "user field '{field}' is read by the handler but missing from USER_KEYS"
            );
        }
    }

    #[test]
    fn build_add_user_request_rejects_unknown_field() {
        let p = parse_params(&[
            "name=testuser".into(),
            "account=testacct".into(),
            "qoz=highprio".into(),
        ]);
        let err = build_add_user_request(&p).unwrap_err();
        assert!(err.to_string().contains("unknown field 'qoz'"));
    }

    #[test]
    fn reject_unknown_keys_accepts_known_and_alias() {
        // maxjobspu is the label `sacctmgr show qos` prints, so it must be a
        // valid input alias for maxjobsperuser.
        let p = parse_params(&["name=normal".into(), "maxjobspu=5".into()]);
        assert!(reject_unknown_keys(&p, QOS_KEYS).is_ok());
        assert_eq!(
            p.get("maxjobsperuser").or_else(|| p.get("maxjobspu")),
            Some(&"5".to_string())
        );
    }

    #[test]
    fn build_add_user_request_defaultqos_absent_is_empty() {
        let p = parse_params(&["name=testuser".into(), "account=testacct".into()]);
        let fields = build_add_user_request(&p).unwrap();
        assert_eq!(fields.default_qos, "");
    }

    #[test]
    fn reject_unknown_keys_accepts_every_parsed_account_field() {
        // Every key the add/modify account handlers read must be allowlisted,
        // otherwise reject_unknown_keys would bounce a valid field.
        let parsed_fields = [
            "name",
            "account",
            "description",
            "organization",
            "parent",
            "fairshare",
            "maxrunningjobs",
            "maxjobs",
            "grptres",
            "defaultqos",
            "qos",
            "qos+",
            "qos-",
        ];
        for field in parsed_fields {
            let p = parse_params(&["name=acct".into(), format!("{field}=1")]);
            assert!(
                reject_unknown_keys(&p, ACCOUNT_KEYS).is_ok(),
                "account field '{field}' is read by the handler but missing from ACCOUNT_KEYS"
            );
        }
    }

    #[test]
    fn reject_unknown_keys_flags_mistyped_account_grptres() {
        // A typo'd limit key must error, not be silently dropped.
        let p = parse_params(&["name=acct".into(), "grptre=cpu=8".into()]);
        let err = reject_unknown_keys(&p, ACCOUNT_KEYS).unwrap_err();
        assert!(err.to_string().contains("unknown field 'grptre'"));
    }

    #[test]
    fn parse_params_keeps_account_grptres_value_intact() {
        // The comma-separated TRES value must survive as a single value (the `add
        // account` handler reads p["grptres"] and forwards it to the RPC verbatim).
        let p = parse_params(&[
            "name=physics".into(),
            "grptres=cpu=16,mem=32768,gres/gpu=8".into(),
        ]);
        assert_eq!(
            p.get("grptres").map(String::as_str),
            Some("cpu=16,mem=32768,gres/gpu=8")
        );
    }

    #[test]
    fn build_add_user_request_parses_account_limits() {
        let p = parse_params(&[
            "name=testuser".into(),
            "account=testacct".into(),
            "maxjobs=2".into(),
            "maxsubmitjobs=4".into(),
            "maxtresperjob=cpu=8".into(),
            "grptres=cpu=32".into(),
            "maxwall=60".into(),
        ]);
        let fields = build_add_user_request(&p).unwrap();
        assert_eq!(fields.max_running_jobs, 2);
        assert_eq!(fields.max_submit_jobs, 4);
        assert_eq!(fields.max_tres_per_job, "cpu=8");
        assert_eq!(fields.grp_tres, "cpu=32");
        assert_eq!(fields.max_wall_minutes, 60);
    }

    #[test]
    fn build_add_user_request_maxrunningjobs_alias() {
        let p = parse_params(&[
            "name=testuser".into(),
            "account=testacct".into(),
            "maxrunningjobs=3".into(),
        ]);
        let fields = build_add_user_request(&p).unwrap();
        assert_eq!(fields.max_running_jobs, 3);
    }

    #[test]
    fn build_add_user_request_maxwallduration_alias() {
        let p = parse_params(&[
            "name=testuser".into(),
            "account=testacct".into(),
            "maxwallduration=1:30".into(),
        ]);
        let fields = build_add_user_request(&p).unwrap();
        assert_eq!(fields.max_wall_minutes, 90);
    }

    #[test]
    fn build_add_user_request_account_limits_absent_are_unset() {
        // Absent numeric limits default to the INFINITE sentinel (leave
        // unchanged / no limit), not a literal 0 which would block all.
        let unset = spur_core::accounting::INFINITE;
        let p = parse_params(&["name=testuser".into(), "account=testacct".into()]);
        let fields = build_add_user_request(&p).unwrap();
        assert_eq!(fields.max_running_jobs, unset);
        assert_eq!(fields.max_submit_jobs, unset);
        assert_eq!(fields.max_tres_per_job, "");
        assert_eq!(fields.grp_tres, "");
        assert_eq!(fields.max_wall_minutes, unset);
    }

    #[test]
    fn build_add_user_request_missing_name_errors() {
        let p = parse_params(&["account=testacct".into()]);
        assert!(build_add_user_request(&p).is_err());
    }

    #[test]
    fn build_add_user_request_missing_account_errors() {
        let p = parse_params(&["name=testuser".into()]);
        assert!(build_add_user_request(&p).is_err());
    }

    #[test]
    fn parse_limit_rejects_non_numeric_value() {
        let err = parse_limit("maxjobs", "abc").unwrap_err();
        assert!(err.to_string().contains("maxjobs"));
        assert!(err.to_string().contains("abc"));
    }

    #[test]
    fn parse_limit_rejects_negative_value() {
        assert!(parse_limit("maxjobs", "-5").is_err());
    }

    #[test]
    fn parse_limit_rejects_overflowing_value() {
        assert!(parse_limit("maxjobs", "99999999999999999999").is_err());
    }

    #[test]
    fn parse_limit_accepts_valid_value() {
        assert_eq!(parse_limit("maxjobs", "5").unwrap(), 5);
    }

    #[test]
    fn parse_wall_limit_rejects_non_numeric_value() {
        assert!(parse_wall_limit("maxwall", "abc").is_err());
    }

    #[test]
    fn parse_wall_limit_accepts_duration_syntax() {
        assert_eq!(parse_wall_limit("maxwall", "1:30").unwrap(), 90);
    }

    #[test]
    fn build_add_user_request_rejects_invalid_maxjobs() {
        let p = parse_params(&[
            "name=testuser".into(),
            "account=testacct".into(),
            "maxjobs=abc".into(),
        ]);
        let err = build_add_user_request(&p).unwrap_err();
        assert!(err.to_string().contains("maxjobs"));
    }

    #[test]
    fn build_add_user_request_maxsubmitjobs_minus_one_clears() {
        // -1 is the clear sentinel (INFINITE), not an error.
        let p = parse_params(&[
            "name=testuser".into(),
            "account=testacct".into(),
            "maxsubmitjobs=-1".into(),
        ]);
        let fields = build_add_user_request(&p).unwrap();
        assert_eq!(fields.max_submit_jobs, spur_core::accounting::INFINITE);
    }

    #[test]
    fn build_add_user_request_rejects_other_negative_maxsubmitjobs() {
        let p = parse_params(&[
            "name=testuser".into(),
            "account=testacct".into(),
            "maxsubmitjobs=-5".into(),
        ]);
        assert!(build_add_user_request(&p).is_err());
    }

    #[test]
    fn build_add_user_request_rejects_invalid_maxwall() {
        let p = parse_params(&[
            "name=testuser".into(),
            "account=testacct".into(),
            "maxwall=notatime".into(),
        ]);
        assert!(build_add_user_request(&p).is_err());
    }

    #[test]
    fn build_modify_account_request_omits_unrestated_fields() {
        // `modify account name=X set fairshare=2` must send only fairshare;
        // every other field is None so the server leaves it untouched.
        let p = parse_params(&["name=physics".into(), "set".into(), "fairshare=2".into()]);
        let req = build_modify_account_request(&p).unwrap();
        assert_eq!(req.name, "physics");
        assert_eq!(req.fairshare_weight, Some(2.0));
        assert_eq!(req.description, None);
        assert_eq!(req.organization, None);
        assert_eq!(req.parent_account, None);
        assert_eq!(req.max_running_jobs, None);
        assert_eq!(req.grp_tres, None);
        assert_eq!(req.default_qos, None);
        assert_eq!(req.allowed_qos, None);
    }

    #[test]
    fn build_modify_account_request_sets_qos_allow_list() {
        let p = parse_params(&[
            "name=amd-collectives".into(),
            "set".into(),
            "qos=amd-collectives-qos,amd-burst-qos".into(),
        ]);
        let req = build_modify_account_request(&p).unwrap();
        assert_eq!(
            req.allowed_qos.as_deref(),
            Some("amd-collectives-qos,amd-burst-qos")
        );
        assert_eq!(req.fairshare_weight, None);
    }

    #[test]
    fn build_modify_account_request_empty_qos_clears() {
        let p = parse_params(&["name=amd-collectives".into(), "qos=".into()]);
        let req = build_modify_account_request(&p).unwrap();
        assert_eq!(req.allowed_qos.as_deref(), Some(""));
    }

    #[test]
    fn build_add_account_request_leaves_an_unstated_parent_alone() {
        let p = parse_params(&["name=physics".into()]);
        let req = build_add_account_request(&p).unwrap();
        assert_eq!(req.parent_account, None);
        assert_eq!(req.fairshare_weight, Some(1.0));
        assert_eq!(req.allowed_qos, None);

        let p = parse_params(&["name=physics".into(), "parent=science".into()]);
        let req = build_add_account_request(&p).unwrap();
        assert_eq!(req.parent_account.as_deref(), Some("science"));
    }

    #[test]
    fn added_account_summary_names_a_parent_only_when_given() {
        let summary = |params: &[&str]| {
            let params: Vec<String> = params.iter().map(|p| (*p).to_owned()).collect();
            added_account_summary(&build_add_account_request(&parse_params(&params)).unwrap())
        };
        assert_eq!(
            summary(&["name=physics", "description=Physics"]),
            " Adding Account(s)\n  Name       = physics\n  Descr      = Physics\n  \
             Org        = \n  Fairshare  = 1\n Account added."
        );
        assert!(summary(&["name=physics", "parent=science"])
            .contains("  Org        = \n  Parent     = science\n  Fairshare  = 1\n"));
        assert!(summary(&["name=physics", "parent="]).contains("\n  Parent     = root\n"));
    }

    #[test]
    fn build_modify_account_request_adds_and_removes_qos_names() {
        let p = parse_params(&[
            "name=physics".into(),
            "set".into(),
            "qos+=expedite".into(),
            "qos-=standby".into(),
        ]);
        let req = build_modify_account_request(&p).unwrap();
        assert_eq!(req.allowed_qos.as_deref(), Some("+expedite,-standby"));
    }

    #[test]
    fn build_modify_account_request_rejects_mixing_qos_forms() {
        let p = parse_params(&[
            "name=physics".into(),
            "qos=burst".into(),
            "qos+=expedite".into(),
        ]);
        let err = build_modify_account_request(&p).unwrap_err();
        assert!(err.to_string().contains("one or the other"), "{err}");
    }

    #[test]
    fn build_modify_account_request_explicit_empty_clears() {
        // An explicit `grptres=` is a request to clear, distinct from omitting
        // it (which preserves).
        let p = parse_params(&["name=physics".into(), "grptres=".into()]);
        let req = build_modify_account_request(&p).unwrap();
        assert_eq!(req.grp_tres, Some(String::new()));
    }

    #[test]
    fn build_modify_account_request_rejects_invalid_fairshare() {
        let p = parse_params(&["name=physics".into(), "fairshare=abc".into()]);
        assert!(build_modify_account_request(&p).is_err());
    }

    #[test]
    fn find_alias_returns_the_key_the_caller_wrote() {
        // The priority alias wins and is reported as written.
        let p = parse_params(&["maxrunningjobs=3".into()]);
        assert_eq!(
            find_alias(&p, &["maxrunningjobs", "maxjobs"]),
            Some(("maxrunningjobs", "3"))
        );
        // The fallback alias is reported under its own name, not the canonical.
        let p = parse_params(&["maxjobs=4".into()]);
        assert_eq!(
            find_alias(&p, &["maxrunningjobs", "maxjobs"]),
            Some(("maxjobs", "4"))
        );
        // No alias present.
        let p = parse_params(&["other=1".into()]);
        assert_eq!(find_alias(&p, &["maxrunningjobs", "maxjobs"]), None);
    }

    #[test]
    fn build_modify_account_request_error_names_the_typed_alias() {
        // An invalid maxrunningjobs must report that key, not the canonical
        // `maxjobs` the user never typed.
        let p = parse_params(&["name=physics".into(), "maxrunningjobs=abc".into()]);
        let msg = build_modify_account_request(&p).unwrap_err().to_string();
        assert!(msg.contains("maxrunningjobs"), "got: {msg}");
        assert!(
            !msg.contains("maxjobs"),
            "reported canonical alias instead: {msg}"
        );

        // The fallback alias is reported under its own name too.
        let p = parse_params(&["name=physics".into(), "maxjobs=abc".into()]);
        let msg = build_modify_account_request(&p).unwrap_err().to_string();
        assert!(msg.contains("maxjobs"), "got: {msg}");
    }

    #[test]
    fn build_modify_qos_request_error_names_the_typed_alias() {
        let p = parse_params(&["name=normal".into(), "maxjobspu=abc".into()]);
        let msg = build_modify_qos_request(&p).unwrap_err().to_string();
        assert!(msg.contains("maxjobspu"), "got: {msg}");
        assert!(
            !msg.contains("maxjobsperuser"),
            "reported canonical alias instead: {msg}"
        );
    }

    #[test]
    fn build_modify_user_request_error_names_the_typed_alias() {
        let p = parse_params(&[
            "name=alice".into(),
            "account=physics".into(),
            "maxwallduration=nope".into(),
        ]);
        let msg = build_modify_user_request(&p).unwrap_err().to_string();
        assert!(msg.contains("maxwallduration"), "got: {msg}");
    }

    #[test]
    fn build_modify_qos_request_omits_unrestated_fields() {
        let p = parse_params(&["name=normal".into(), "set".into(), "priority=10".into()]);
        let req = build_modify_qos_request(&p).unwrap();
        assert_eq!(req.name, "normal");
        assert_eq!(req.priority, Some(10));
        assert_eq!(req.description, None);
        assert_eq!(req.grp_tres, None);
        assert_eq!(req.max_tres_per_job, None);
        assert_eq!(req.preempt_mode, None);
        assert_eq!(req.usage_factor, None);
    }

    #[test]
    fn build_modify_user_request_omits_unrestated_limits_and_qos() {
        // `modify user ... set maxjobs=5` must not touch the QOS allow-list or
        // the other limits.
        let p = parse_params(&[
            "name=alice".into(),
            "account=physics".into(),
            "set".into(),
            "maxjobs=5".into(),
        ]);
        let req = build_modify_user_request(&p).unwrap();
        assert_eq!(req.user, "alice");
        assert_eq!(req.account, "physics");
        assert_eq!(req.max_running_jobs, Some(5));
        assert_eq!(req.default_qos, None);
        assert_eq!(req.allowed_qos, None);
        assert_eq!(req.grp_tres, None);
        assert_eq!(req.max_submit_jobs, None);
        assert_eq!(req.admin_level, None);
        assert_eq!(req.is_default, None);
    }

    #[test]
    fn build_modify_user_request_explicit_empty_qos_clears() {
        let p = parse_params(&["name=alice".into(), "account=physics".into(), "qos=".into()]);
        let req = build_modify_user_request(&p).unwrap();
        assert_eq!(req.allowed_qos, Some(String::new()));
    }

    #[test]
    fn build_modify_user_request_defaultaccount_alone_marks_default() {
        let p = parse_params(&["name=alice".into(), "defaultaccount=physics".into()]);
        let req = build_modify_user_request(&p).unwrap();
        assert_eq!(req.account, "physics");
        assert_eq!(req.is_default, Some(true));
    }

    #[test]
    fn build_modify_user_request_matching_account_and_defaultaccount_marks_default() {
        let p = parse_params(&[
            "name=alice".into(),
            "account=physics".into(),
            "defaultaccount=physics".into(),
        ]);
        let req = build_modify_user_request(&p).unwrap();
        assert_eq!(req.account, "physics");
        assert_eq!(req.is_default, Some(true));
    }

    #[test]
    fn build_modify_user_request_rejects_conflicting_account_and_defaultaccount() {
        // Two different accounts can't collapse into one association without
        // silently clearing the default, so the command must fail loudly.
        let p = parse_params(&[
            "name=alice".into(),
            "account=physics".into(),
            "defaultaccount=chemistry".into(),
        ]);
        assert!(build_modify_user_request(&p).is_err());
    }

    #[test]
    fn build_modify_user_request_rejects_empty_account() {
        let p = parse_params(&["name=alice".into(), "account=".into()]);
        assert!(build_modify_user_request(&p).is_err());
    }

    #[test]
    fn build_add_user_request_rejects_conflicting_account_and_defaultaccount() {
        let p = parse_params(&[
            "name=alice".into(),
            "account=physics".into(),
            "defaultaccount=chemistry".into(),
        ]);
        assert!(build_add_user_request(&p).is_err());
    }

    fn stub_qos() -> QosInfo {
        QosInfo {
            name: "gpuqos".into(),
            description: "GPU workers".into(),
            priority: 100,
            preempt_mode: "cancel".into(),
            usage_factor: 1.5,
            max_jobs_per_user: 8,
            max_submit_jobs_per_user: 20,
            max_wall_minutes: 120,
            max_tres_per_job: "node=2,cpu=64".into(),
            max_tres_per_user: "cpu=128".into(),
            grp_tres: "node=4,cpu=256".into(),
            ..Default::default()
        }
    }

    #[test]
    fn qos_named_format_renders_tres_fields() {
        let fields = format_engine::parse_named_format(
            "Name,GrpTRES,MaxTRES,MaxTRESPU",
            &qos_field_spec,
            &qos_header,
        );
        let q = stub_qos();
        let row = format_engine::format_row(&fields, &|spec| resolve_qos_field(&q, spec));
        assert!(row.contains("node=4,cpu=256"), "GrpTRES missing: {row}");
        assert!(row.contains("node=2,cpu=64"), "MaxTRES missing: {row}");
        assert!(row.contains("cpu=128"), "MaxTRESPU missing: {row}");
    }

    #[test]
    fn every_qos_format_letter_has_a_header_and_a_value() {
        let q = stub_qos();
        for fmt in [QOS_DEFAULT_FORMAT, QOS_ALL_FORMAT] {
            for spec in fmt.chars().filter(|c| c.is_ascii_alphabetic()) {
                assert_ne!(
                    qos_header(spec),
                    "?",
                    "letter {spec} in {fmt} has no header"
                );
                assert_ne!(
                    resolve_qos_field(&q, spec),
                    "?",
                    "letter {spec} in {fmt} has a header but no resolver"
                );
            }
        }
    }

    #[test]
    fn qos_default_format_includes_preempt() {
        assert!(
            QOS_DEFAULT_FORMAT.contains('Q'),
            "default show qos must include the Preempt column (letter Q)"
        );
    }

    #[test]
    fn qos_all_format_includes_every_stored_field() {
        for letter in ['D', 'Q', 'E', 'A', 'B', 'I'] {
            assert!(
                QOS_ALL_FORMAT.contains(letter),
                "format=all must include letter {letter}"
            );
        }
    }

    #[test]
    fn qos_long_flag_resolves_to_all_format() {
        // --long must select the same field set as format=all.
        let from_long = format_engine::resolve_format(
            Some("all"),
            QOS_DEFAULT_FORMAT,
            QOS_ALL_FORMAT,
            &qos_field_spec,
            &qos_header,
            "",
        )
        .expect("all format resolves");
        let from_default = format_engine::resolve_format(
            None,
            QOS_DEFAULT_FORMAT,
            QOS_ALL_FORMAT,
            &qos_field_spec,
            &qos_header,
            "",
        )
        .expect("default format resolves");

        let q = QosInfo {
            preempt: "low_priority".into(),
            preempt_exempt_time: Some(300),
            ..stub_qos()
        };
        let long_row = format_engine::format_row(&from_long, &|spec| resolve_qos_field(&q, spec));
        let default_row =
            format_engine::format_row(&from_default, &|spec| resolve_qos_field(&q, spec));

        // Both views carry Preempt (it is in the default now); only --long adds
        // the remaining stored fields such as preempt_exempt_time.
        assert!(
            long_row.contains("low_priority"),
            "--long must show preempt: {long_row}"
        );
        assert!(
            long_row.contains("300"),
            "--long must show preempt_exempt_time: {long_row}"
        );
        assert!(
            default_row.contains("low_priority"),
            "default must show preempt: {default_row}"
        );
        assert!(
            !default_row.contains("300"),
            "default must not show preempt_exempt_time: {default_row}"
        );
    }

    #[test]
    fn idle_fill_preemptable_renders_as_yes_or_no() {
        let fields = format_engine::parse_named_format(
            "Name,IdleFillPreemptable",
            &qos_field_spec,
            &qos_header,
        );
        let on = QosInfo {
            idle_fill_preemptable: true,
            ..stub_qos()
        };
        let row = format_engine::format_row(&fields, &|spec| resolve_qos_field(&on, spec));
        assert!(row.contains("yes"), "expected yes: {row}");

        let off = QosInfo {
            idle_fill_preemptable: false,
            ..stub_qos()
        };
        let row = format_engine::format_row(&fields, &|spec| resolve_qos_field(&off, spec));
        assert!(row.contains("no"), "expected no: {row}");
    }

    #[test]
    fn add_qos_sets_idle_fill_preemptable() {
        let p = parse_params(&["name=burst".into(), "idlefillpreemptable=yes".into()]);
        assert_eq!(
            p.get("idlefillpreemptable")
                .map(|v| parse_bool("idlefillpreemptable", v))
                .transpose()
                .unwrap(),
            Some(true)
        );
    }

    #[test]
    fn parse_bool_accepts_both_directions() {
        for v in &["1", "yes", "TRUE"] {
            assert!(parse_bool("idlefillpreemptable", v).unwrap(), "{v}");
        }
        for v in &["0", "no", "False"] {
            assert!(!parse_bool("idlefillpreemptable", v).unwrap(), "{v}");
        }
    }

    #[test]
    fn parse_bool_rejects_unrecognised_values() {
        // A typo must not silently read as "off" and disable the burst tier.
        for v in &["maybe", "", "2", "off"] {
            assert!(parse_bool("idlefillpreemptable", v).is_err(), "{v}");
        }
    }

    #[test]
    fn qos_field_spec_aliases_are_case_insensitive() {
        assert_eq!(qos_field_spec("grptres"), qos_field_spec("GrpTRES"));
        assert_eq!(qos_field_spec("maxtres"), qos_field_spec("MaxTRESPJ"));
        assert_eq!(qos_field_spec("maxtresperjob"), qos_field_spec("MaxTRES"));
        assert_eq!(
            qos_field_spec("maxwall"),
            qos_field_spec("MaxWallDurationPerJob")
        );
    }

    #[test]
    fn qos_default_format_includes_tres_columns() {
        let fields = format_engine::parse_format(QOS_DEFAULT_FORMAT, &qos_header);
        let header = format_engine::format_header(&fields);
        assert!(header.contains("GrpTRES"), "default header: {header}");
        assert!(header.contains("MaxTRES"), "default header: {header}");
    }

    #[test]
    fn qos_all_format_includes_description_and_submit() {
        let fields = format_engine::parse_format(QOS_ALL_FORMAT, &qos_header);
        let header = format_engine::format_header(&fields);
        assert!(header.contains("Descr"), "all header: {header}");
        assert!(header.contains("MaxSubmitPU"), "all header: {header}");
    }

    #[test]
    fn qos_resolve_unset_fields_are_blank_and_zero_is_shown() {
        // Post sentinel-flip: the INFINITE sentinel renders blank (no limit);
        // a literal 0 renders as "0" (block all).
        let unset = spur_core::accounting::INFINITE;
        let q = QosInfo {
            name: "normal".into(),
            preempt_mode: "off".into(),
            usage_factor: 1.0,
            max_jobs_per_user: unset,
            max_submit_jobs_per_user: unset,
            max_wall_minutes: unset,
            grp_wall_minutes: unset,
            max_submit_jobs_per_account: unset,
            grp_submit_jobs: unset,
            ..Default::default()
        };
        assert_eq!(resolve_qos_field(&q, 'J'), "");
        assert_eq!(resolve_qos_field(&q, 'S'), "");
        assert_eq!(resolve_qos_field(&q, 'W'), "");
        assert_eq!(resolve_qos_field(&q, 'w'), "");
        assert_eq!(resolve_qos_field(&q, 'A'), "");
        assert_eq!(resolve_qos_field(&q, 'B'), "");

        let blocking = QosInfo {
            max_jobs_per_user: 0,
            ..q
        };
        assert_eq!(resolve_qos_field(&blocking, 'J'), "0");
    }

    #[test]
    fn format_user_row_renders_limits_and_blanks_unset() {
        let unset = spur_core::accounting::INFINITE;
        let header = user_header_row();
        for column in [
            "User",
            "Account",
            "MaxJobs",
            "MaxSubmit",
            "GrpSubmit",
            "MaxWall",
            "MaxTRES",
            "GrpTRES",
        ] {
            assert!(header.contains(column), "header missing {column}: {header}");
        }

        let u = UserInfo {
            name: "carol".into(),
            account: "ml".into(),
            admin_level: "None".into(),
            max_running_jobs: 4,
            max_submit_jobs: 8,
            grp_submit_jobs: unset,
            max_wall_minutes: 1440,
            max_tres_per_job: "cpu=64".into(),
            grp_tres: String::new(),
            ..Default::default()
        };
        let row = format_user_row(&u);
        let cols: Vec<&str> = row.split_whitespace().collect();
        assert!(cols.contains(&"carol"));
        assert!(cols.contains(&"4"));
        assert!(cols.contains(&"8"));
        assert!(cols.contains(&"1440"));
        assert!(cols.contains(&"cpu=64"));
        // grp_submit_jobs is the INFINITE sentinel: it must render as a blank
        // cell. The header and row share the same fixed-width layout, so the
        // GrpSubmit column occupies the same byte range in both; assert that
        // slice of the row is all whitespace.
        let start = header.find("GrpSubmit").expect("header has GrpSubmit");
        let cell = &row[start..start + "GrpSubmit".len()];
        assert!(
            cell.trim().is_empty(),
            "GrpSubmit cell should be blank, got {cell:?}"
        );
    }

    #[test]
    fn parse_limit_minus_one_clears_to_infinite() {
        assert_eq!(
            parse_limit("maxjobs", "-1").unwrap(),
            spur_core::accounting::INFINITE
        );
    }

    #[test]
    fn parse_limit_zero_is_literal_block_all() {
        assert_eq!(parse_limit("maxjobs", "0").unwrap(), 0);
    }

    #[test]
    fn qos_name_filter_retains_matching_and_trims_whitespace() {
        let mut list = vec![
            QosInfo {
                name: "alpha".into(),
                ..Default::default()
            },
            QosInfo {
                name: "beta".into(),
                ..Default::default()
            },
            QosInfo {
                name: "gamma".into(),
                ..Default::default()
            },
        ];
        filter_qos_by_name(&mut list, "alpha, gamma");
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].name, "alpha");
        assert_eq!(list[1].name, "gamma");
    }

    #[test]
    fn qos_field_spec_rejects_unknown_names() {
        assert_eq!(qos_field_spec("bogus"), None);
        assert_eq!(qos_field_spec("nodelist"), None);
        assert_eq!(qos_field_spec(""), None);
    }

    #[test]
    fn qos_empty_format_string_produces_no_fields() {
        let fields = format_engine::parse_named_format("", &qos_field_spec, &qos_header);
        assert!(fields.is_empty());
    }

    #[test]
    fn list_user_filters_include_name() {
        let p = parse_params(&["name=testuser".into(), "account=testacct".into()]);

        let (account, user) = list_user_filters(&p);

        assert_eq!(account, "testacct");
        assert_eq!(user, "testuser");
    }

    #[test]
    fn list_user_filters_include_user_alias() {
        let p = parse_params(&["user=testuser".into()]);

        let (account, user) = list_user_filters(&p);

        assert!(account.is_empty());
        assert_eq!(user, "testuser");
    }

    #[test]
    fn build_txn_request_maps_filters_and_lowercases_action() {
        let p = parse_params(&[
            "actor=alice".into(),
            "action=Delete".into(),
            "entity=reservation".into(),
            "name=maint".into(),
            "outcome=Denied".into(),
            "start=2024-01-01".into(),
            "limit=50".into(),
        ]);

        let req = build_txn_request(&p);

        assert_eq!(req.actor, "alice");
        assert_eq!(req.action, "delete");
        assert_eq!(req.entity_type, "reservation");
        assert_eq!(req.entity_name, "maint");
        assert_eq!(req.outcome, "denied");
        assert_eq!(req.limit, 50);
        assert!(req.start_after.is_some());
        assert!(req.start_before.is_none());
    }

    #[test]
    fn resolve_txn_field_renders_where_and_verified() {
        let t = TransactionRecord {
            id: 7,
            timestamp: None,
            actor: "bob".into(),
            actor_uid: Some(1000),
            verified: true,
            source: "api".into(),
            action: "create".into(),
            entity_type: "reservation".into(),
            entity_name: "daily".into(),
            outcome: "success".into(),
            details: "{}".into(),
            peer_addr: "10.11.99.42:51234".into(),
        };
        assert_eq!(resolve_txn_field(&t, 'w'), "reservation:daily");
        assert_eq!(resolve_txn_field(&t, 'v'), "yes");
        assert_eq!(resolve_txn_field(&t, 'A'), "bob");
        assert_eq!(resolve_txn_field(&t, 'd'), "7");
        assert_eq!(resolve_txn_field(&t, 'u'), "1000");
        assert_eq!(resolve_txn_field(&t, 'p'), "10.11.99.42:51234");
    }

    #[test]
    fn resolve_txn_field_blanks_an_unrecorded_uid() {
        // No uid is stored unless the kernel vouched for it, so an absent one
        // must render blank rather than as uid 0, which would read as root.
        let unverified = TransactionRecord {
            actor: "vm".into(),
            actor_uid: None,
            verified: false,
            ..Default::default()
        };
        assert_eq!(resolve_txn_field(&unverified, 'u'), "");
        assert_eq!(resolve_txn_field(&unverified, 'v'), "no");

        // A JWT caller is verified but its uid was never proven.
        let jwt = TransactionRecord {
            actor: "mallory".into(),
            actor_uid: None,
            verified: true,
            ..Default::default()
        };
        assert_eq!(resolve_txn_field(&jwt, 'u'), "");
        assert_eq!(resolve_txn_field(&jwt, 'A'), "mallory");

        // A real root action is still distinguishable from the blank case.
        let root = TransactionRecord {
            actor_uid: Some(0),
            verified: true,
            ..Default::default()
        };
        assert_eq!(resolve_txn_field(&root, 'u'), "0");
    }

    #[test]
    fn fmt_txn_ts_sanitizes_bad_nanos() {
        let bad = prost_types::Timestamp {
            seconds: 1_700_000_000,
            nanos: -1,
        };
        let good = prost_types::Timestamp {
            seconds: 1_700_000_000,
            nanos: 0,
        };
        // A negative nanos must not wrap via `as u32` and blank the timestamp.
        assert!(!fmt_txn_ts(&bad).is_empty());
        assert_eq!(fmt_txn_ts(&bad), fmt_txn_ts(&good));
    }

    fn stub_account() -> AccountInfo {
        AccountInfo {
            name: "physics".into(),
            description: "Physics dept".into(),
            organization: "sciences".into(),
            parent_account: "root".into(),
            fairshare_weight: 5.0,
            max_running_jobs: 10,
            grp_tres: "node=4,cpu=256".into(),
            default_qos: String::new(),
            allowed_qos: String::new(),
        }
    }

    #[test]
    fn account_named_format_selects_and_orders_fields() {
        let fields = format_engine::parse_named_format(
            "Account,GrpTRES",
            &account_field_spec,
            &account_header,
        );
        let specs: Vec<char> = fields
            .iter()
            .filter_map(|t| match t {
                format_engine::FormatToken::Field(f) => Some(f.spec),
                _ => None,
            })
            .collect();
        assert_eq!(specs, vec!['N', 'G']);

        let a = stub_account();
        let row = format_engine::format_row(&fields, &|spec| resolve_account_field(&a, spec, ""));
        assert!(row.contains("physics"), "Account missing: {row}");
        assert!(row.contains("node=4,cpu=256"), "GrpTRES missing: {row}");
        assert!(
            !row.contains("Physics dept"),
            "Descr should be absent: {row}"
        );
    }

    #[test]
    fn account_format_reorders_columns() {
        let fields = format_engine::parse_named_format(
            "GrpTRES,Account",
            &account_field_spec,
            &account_header,
        );
        let header = format_engine::format_header(&fields);
        let grp = header.find("GrpTRES").expect("GrpTRES header");
        let acct = header.find("Account").expect("Account header");
        assert!(grp < acct, "GrpTRES should precede Account: {header}");
    }

    #[test]
    fn account_default_format_matches_legacy_columns() {
        let fields = format_engine::parse_format(ACCOUNT_DEFAULT_FORMAT, &account_header);
        let header = format_engine::format_header(&fields);
        for col in ["Account", "Descr", "Org", "Parent", "Share", "GrpTRES"] {
            assert!(
                header.contains(col),
                "default header missing {col}: {header}"
            );
        }
    }

    #[test]
    fn account_all_format_includes_maxjobs() {
        let fields = format_engine::parse_format(ACCOUNT_ALL_FORMAT, &account_header);
        let header = format_engine::format_header(&fields);
        assert!(header.contains("MaxJobs"), "all header: {header}");
    }

    #[test]
    fn account_field_spec_aliases_are_case_insensitive() {
        assert_eq!(account_field_spec("account"), account_field_spec("Name"));
        assert_eq!(
            account_field_spec("org"),
            account_field_spec("Organization")
        );
        assert_eq!(
            account_field_spec("parent"),
            account_field_spec("ParentAccount")
        );
        assert_eq!(account_field_spec("share"), account_field_spec("FairShare"));
    }

    #[test]
    fn account_field_spec_rejects_unknown_names() {
        assert_eq!(account_field_spec("bogus"), None);
        assert_eq!(account_field_spec(""), None);
    }

    #[test]
    fn account_resolve_unset_maxjobs_is_blank_and_zero_is_shown() {
        // Post sentinel-flip: INFINITE renders blank (no limit); a literal 0
        // renders "0" (block all).
        let unset = AccountInfo {
            max_running_jobs: spur_core::accounting::INFINITE,
            ..stub_account()
        };
        assert_eq!(resolve_account_field(&unset, 'J', ""), "");

        let blocking = AccountInfo {
            max_running_jobs: 0,
            ..stub_account()
        };
        assert_eq!(resolve_account_field(&blocking, 'J', ""), "0");
    }

    #[test]
    fn account_resolve_nonzero_maxjobs_renders_value() {
        let a = AccountInfo {
            max_running_jobs: 10,
            ..stub_account()
        };
        assert_eq!(resolve_account_field(&a, 'J', ""), "10");
    }

    #[test]
    fn account_resolve_unknown_spec_is_visible_marker() {
        // A header spec missing a resolver renders "?" (not a silently blank column).
        assert_eq!(resolve_account_field(&stub_account(), 'Z', ""), "?");
    }

    #[test]
    fn account_resolve_format_all_expands_to_all_columns() {
        let fields = account_format_fields(Some("all")).unwrap();
        let header = format_engine::format_header(&fields);
        assert!(header.contains("MaxJobs"), "all header: {header}");
        assert!(header.contains("GrpTRES"), "all header: {header}");
        assert!(header.contains("QOS"), "all header: {header}");
    }

    #[test]
    fn account_resolve_format_unknown_field_errors() {
        assert!(account_format_fields(Some("bogus")).is_err());
    }

    #[test]
    fn account_resolve_format_none_uses_default() {
        let fields = account_format_fields(None).unwrap();
        let header = format_engine::format_header(&fields);
        assert!(header.contains("Account"), "default header: {header}");
        assert!(
            !header.contains("MaxJobs"),
            "default should omit MaxJobs: {header}"
        );
    }

    // --- parse_u32 / is_truthy ---

    #[test]
    fn parse_u32_accepts_valid_integer() {
        assert_eq!(parse_u32("preemptexempttime", "120").unwrap(), 120);
        assert_eq!(parse_u32("preemptexempttime", "0").unwrap(), 0);
    }

    #[test]
    fn parse_u32_rejects_non_integer() {
        let err = parse_u32("preemptexempttime", "abc").unwrap_err();
        assert!(
            err.to_string().contains("preemptexempttime"),
            "error names the field: {err}"
        );
        assert!(
            err.to_string().contains("abc"),
            "error names the bad value: {err}"
        );
    }

    #[test]
    fn parse_u32_rejects_negative() {
        assert!(parse_u32("preemptexempttime", "-1").is_err());
    }

    #[test]
    fn is_truthy_accepts_canonical_values() {
        for v in &["1", "yes", "YES", "true", "True", "TRUE"] {
            assert!(is_truthy(v), "{v} should be truthy");
        }
    }

    #[test]
    fn is_truthy_rejects_other_values() {
        for v in &["0", "no", "false", "", "maybe"] {
            assert!(!is_truthy(v), "{v} should not be truthy");
        }
    }

    // --- clearpreemptexempttime must require explicit value ---

    #[test]
    fn clear_preempt_exempt_time_requires_truthy_value() {
        // A bare key (parse_params maps it to "") must NOT trigger the clear.
        let p: std::collections::HashMap<String, String> = [
            ("name".into(), "q".into()),
            ("clearpreemptexempttime".into(), "".into()),
        ]
        .into_iter()
        .collect();
        let req = build_modify_qos_request(&p).unwrap();
        assert!(!req.clear_preempt_exempt_time, "bare key must not clear");
    }

    #[test]
    fn clear_preempt_exempt_time_fires_on_explicit_one() {
        let p: std::collections::HashMap<String, String> = [
            ("name".into(), "q".into()),
            ("clearpreemptexempttime".into(), "1".into()),
        ]
        .into_iter()
        .collect();
        let req = build_modify_qos_request(&p).unwrap();
        assert!(req.clear_preempt_exempt_time);
    }

    #[test]
    fn preempt_exempt_time_bad_value_errors() {
        let p: std::collections::HashMap<String, String> = [
            ("name".into(), "q".into()),
            ("preemptexempttime".into(), "not-a-number".into()),
        ]
        .into_iter()
        .collect();
        assert!(
            build_modify_qos_request(&p).is_err(),
            "malformed preemptexempttime should error"
        );
    }

    #[test]
    fn add_qos_parses_gracetime() {
        let p = parse_params(&["name=q".into(), "GraceTime=600".into()]);
        let req = build_add_qos_request(&p).unwrap();
        assert_eq!(req.grace_time, Some(600));
    }

    #[test]
    fn add_qos_without_gracetime_leaves_it_unset() {
        let p = parse_params(&["name=q".into()]);
        let req = build_add_qos_request(&p).unwrap();
        assert_eq!(req.grace_time, None);
    }

    #[test]
    fn modify_qos_parses_gracetime() {
        let p = parse_params(&["name=q".into(), "set".into(), "GraceTime=90".into()]);
        let req = build_modify_qos_request(&p).unwrap();
        assert_eq!(req.grace_time, Some(90));
    }

    #[test]
    fn modify_qos_can_reset_gracetime_to_zero() {
        let p = parse_params(&["name=q".into(), "set".into(), "gracetime=0".into()]);
        let req = build_modify_qos_request(&p).unwrap();
        assert_eq!(req.grace_time, Some(0));
    }

    #[test]
    fn modify_qos_without_gracetime_leaves_it_unchanged() {
        let p = parse_params(&["name=q".into(), "set".into(), "priority=5".into()]);
        let req = build_modify_qos_request(&p).unwrap();
        assert_eq!(req.grace_time, None);
    }

    #[test]
    fn gracetime_bad_value_errors() {
        for value in ["soon", "-1", ""] {
            let p = parse_params(&["name=q".into(), format!("gracetime={value}")]);
            let add = build_add_qos_request(&p).unwrap_err().to_string();
            assert!(add.contains("gracetime"), "add: {add}");
            let modify = build_modify_qos_request(&p).unwrap_err().to_string();
            assert!(modify.contains("gracetime"), "modify: {modify}");
        }
    }

    #[test]
    fn long_show_includes_gracetime_column() {
        let fields = format_engine::resolve_format(
            Some("all"),
            QOS_DEFAULT_FORMAT,
            QOS_ALL_FORMAT,
            &qos_field_spec,
            &qos_header,
            "",
        )
        .expect("all format resolves");
        let q = QosInfo {
            grace_time: Some(600),
            ..stub_qos()
        };

        let header = format_engine::format_header(&fields);
        let row = format_engine::format_row(&fields, &|spec| resolve_qos_field(&q, spec));
        assert!(header.contains("GraceTime"), "header: {header}");
        assert!(row.contains("600"), "row: {row}");
    }

    #[test]
    fn default_show_omits_gracetime_column() {
        let fields = format_engine::parse_format(QOS_DEFAULT_FORMAT, &qos_header);
        assert!(!format_engine::format_header(&fields).contains("GraceTime"));
    }

    #[test]
    fn format_gracetime_selects_the_column() {
        let fields =
            format_engine::parse_named_format("Name,GraceTime", &qos_field_spec, &qos_header);
        let q = QosInfo {
            grace_time: Some(600),
            ..stub_qos()
        };
        let row = format_engine::format_row(&fields, &|spec| resolve_qos_field(&q, spec));
        assert!(row.contains("gpuqos") && row.contains("600"), "row: {row}");
        assert!(format_engine::format_header(&fields).contains("GraceTime"));
    }

    #[test]
    fn show_qos_blank_when_grace_time_unset() {
        let fields = format_engine::parse_named_format("GraceTime", &qos_field_spec, &qos_header);
        let row = format_engine::format_row(&fields, &|spec| resolve_qos_field(&stub_qos(), spec));
        assert!(row.trim().is_empty(), "row: {row:?}");
    }

    #[test]
    fn show_qos_shows_explicit_zero_as_0() {
        let fields = format_engine::parse_named_format("GraceTime", &qos_field_spec, &qos_header);
        let q = QosInfo {
            grace_time: Some(0),
            ..stub_qos()
        };
        let row = format_engine::format_row(&fields, &|spec| resolve_qos_field(&q, spec));
        assert_eq!(row.trim(), "0");
    }

    fn qos_params(pairs: &[(&str, &str)]) -> std::collections::HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .chain([("name".to_string(), "q".to_string())])
            .collect()
    }

    #[test]
    fn cleargracetime_reads_a_boolean_value() {
        for (value, clears) in [
            ("1", true),
            ("yes", true),
            ("TRUE", true),
            ("0", false),
            ("no", false),
        ] {
            let req = build_modify_qos_request(&qos_params(&[("cleargracetime", value)])).unwrap();
            assert_eq!(req.clear_grace_time, clears, "{value}");
            assert_eq!(req.grace_time, None);
        }
    }

    #[test]
    fn cleargracetime_rejects_an_unrecognised_value() {
        for value in ["", "maybe", "2", "y"] {
            let p = qos_params(&[("cleargracetime", value)]);
            for (verb, err) in [
                ("add", build_add_qos_request(&p).unwrap_err()),
                ("modify", build_modify_qos_request(&p).unwrap_err()),
            ] {
                let msg = err.to_string();
                assert!(msg.contains("cleargracetime"), "{verb} {value:?}: {msg}");
            }
        }
    }

    #[test]
    fn gracetime_with_a_true_cleargracetime_is_rejected() {
        let p = qos_params(&[("gracetime", "600"), ("cleargracetime", "1")]);
        for err in [
            build_add_qos_request(&p).unwrap_err(),
            build_modify_qos_request(&p).unwrap_err(),
        ] {
            assert_eq!(
                err.to_string(),
                "gracetime= cannot be combined with cleargracetime=1"
            );
        }
    }

    #[test]
    fn gracetime_with_a_false_cleargracetime_sets_the_value() {
        let p = qos_params(&[("gracetime", "600"), ("cleargracetime", "0")]);
        for req in [
            build_add_qos_request(&p).unwrap(),
            build_modify_qos_request(&p).unwrap(),
        ] {
            assert_eq!(req.grace_time, Some(600));
            assert!(!req.clear_grace_time);
        }
    }

    #[test]
    fn add_qos_never_clears_grace_time() {
        let p = parse_params(&["name=q".into(), "gracetime=0".into()]);
        let req = build_add_qos_request(&p).unwrap();
        assert!(!req.clear_grace_time);
        assert_eq!(req.grace_time, Some(0));
    }

    #[test]
    fn scripted_query_with_header_and_delimiter_flags_parses() {
        let args = SacctmgrArgs::try_parse_from([
            "sacctmgr",
            "-n",
            "-P",
            "show",
            "qos",
            "format=Name,Priority,MaxWall",
        ])
        .expect("-n -P must parse");

        assert!(args.noheader);
        assert!(args.parsable2);
        assert!(!args.parsable);
    }

    #[test]
    fn long_flag_parses_on_show_qos() {
        let args = SacctmgrArgs::try_parse_from(["sacctmgr", "show", "qos", "--long"])
            .expect("--long must parse");
        assert!(args.long);

        let short =
            SacctmgrArgs::try_parse_from(["sacctmgr", "-l", "show", "qos"]).expect("-l must parse");
        assert!(short.long);
    }

    #[test]
    fn long_aware_format_prefers_explicit_format_over_long() {
        let with_format: std::collections::HashMap<String, String> =
            [("format".to_string(), "Name".to_string())]
                .into_iter()
                .collect();
        assert_eq!(
            long_aware_format(&with_format, true),
            Some("Name"),
            "explicit format must win over -l"
        );

        let empty: std::collections::HashMap<String, String> = std::collections::HashMap::new();
        assert_eq!(
            long_aware_format(&empty, true),
            Some("all"),
            "-l with no format must select all"
        );
        assert_eq!(
            long_aware_format(&empty, false),
            None,
            "no format and no -l falls back to the default view"
        );
    }

    #[test]
    fn long_selects_all_columns_for_account_and_txn() {
        // --long is a global flag advertised as format=all; the account and txn
        // arms honor it, not just qos.
        let empty: std::collections::HashMap<String, String> = std::collections::HashMap::new();

        let account_long = account_format_fields(long_aware_format(&empty, true))
            .expect("account all-format resolves");
        let account_default =
            account_format_fields(long_aware_format(&empty, false)).expect("account default");
        assert!(
            account_long.len() > account_default.len(),
            "--long must widen the account listing"
        );

        let txn_long =
            txn_format_fields(long_aware_format(&empty, true)).expect("txn all-format resolves");
        let txn_default = txn_format_fields(long_aware_format(&empty, false)).expect("txn default");
        assert!(
            txn_long.len() > txn_default.len(),
            "--long must widen the txn listing"
        );
    }

    #[test]
    fn qos_preempt_column_is_wide_enough_for_a_two_name_list() {
        // A Preempt value like "low_priority,batch" (18 chars) must not spill past
        // its column and misalign the rest of the row.
        let fields = format_engine::parse_format(QOS_DEFAULT_FORMAT, &qos_header);
        let preempt = fields
            .iter()
            .find_map(|t| match t {
                format_engine::FormatToken::Field(f) if f.spec == 'Q' => Some(f),
                _ => None,
            })
            .expect("default format has a Preempt column");
        assert!(
            preempt.width >= "low_priority,batch".len(),
            "Preempt column width {} too narrow for a typical two-name list",
            preempt.width
        );
    }

    #[test]
    fn delimiter_flag_long_names_match_slurm() {
        let trailing =
            SacctmgrArgs::try_parse_from(["sacctmgr", "--noheader", "--parsable", "show", "qos"])
                .expect("--parsable must parse");
        assert!(trailing.noheader);
        assert!(trailing.parsable);
        assert!(!trailing.parsable2);

        let no_trailing = SacctmgrArgs::try_parse_from(["sacctmgr", "--parsable2", "show", "qos"])
            .expect("--parsable2 must parse");
        assert!(no_trailing.parsable2);
        assert!(!no_trailing.parsable);
    }

    #[test]
    fn header_and_delimiter_flags_leave_other_arguments_alone() {
        let args = SacctmgrArgs::try_parse_from([
            "sacctmgr",
            "-i",
            "-n",
            "-P",
            "show",
            "qos",
            "format=Name,Priority",
        ])
        .expect("flags must compose with existing globals");

        assert!(args.immediate);
        assert_eq!(args.controller, "http://localhost:6817");

        let SacctmgrCommand::Show { entity, params } = args.command else {
            panic!("expected a show command");
        };
        assert_eq!(entity, "qos");
        assert_eq!(params, vec!["format=Name,Priority".to_string()]);
    }

    #[test]
    fn a_delimiter_flag_after_a_param_is_still_parsed() {
        let args =
            SacctmgrArgs::try_parse_from(["sacctmgr", "show", "qos", "format=Name,Priority", "-P"])
                .expect("a flag after a param must parse");

        assert!(args.parsable2);
        let SacctmgrCommand::Show { params, .. } = args.command else {
            panic!("expected a show command");
        };
        assert_eq!(params, vec!["format=Name,Priority".to_string()]);
    }

    #[test]
    fn a_delimiter_flag_between_params_does_not_swallow_the_next() {
        let args = SacctmgrArgs::try_parse_from([
            "sacctmgr",
            "show",
            "qos",
            "name=gpu",
            "-P",
            "format=Name",
        ])
        .expect("a flag between params must parse");

        assert!(args.parsable2);
        let SacctmgrCommand::Show { params, .. } = args.command else {
            panic!("expected a show command");
        };
        assert_eq!(
            params,
            vec!["name=gpu".to_string(), "format=Name".to_string()],
            "the flag must not consume the following filter as its value"
        );
    }

    #[test]
    fn a_flag_among_modify_params_does_not_swallow_an_update() {
        let args = SacctmgrArgs::try_parse_from([
            "sacctmgr",
            "modify",
            "qos",
            "gpu",
            "set",
            "-i",
            "priority=10",
        ])
        .expect("a flag among modify params must parse");

        assert!(args.immediate);
        let SacctmgrCommand::Modify { params, .. } = args.command else {
            panic!("expected a modify command");
        };
        assert_eq!(
            parse_params(&params).get("priority").map(String::as_str),
            Some("10"),
            "a swallowed flag would consume the update and silently apply nothing"
        );
    }

    fn style_from(flags: &[&str]) -> format_engine::OutputStyle {
        let mut argv = vec!["sacctmgr"];
        argv.extend_from_slice(flags);
        argv.extend_from_slice(&["show", "qos"]);

        SacctmgrArgs::try_parse_from(argv)
            .expect("flags must parse")
            .output_style()
    }

    /// A `show qos` row for the given flags, rendered through the real QOS resolver.
    fn qos_row(flags: &[&str], format: &str) -> String {
        let fields = format_engine::parse_named_format(format, &qos_field_spec, &qos_header);
        style_from(flags).row(&fields, &|spec| resolve_qos_field(&stub_qos(), spec))
    }

    #[test]
    fn parsable2_row_has_no_trailing_delimiter() {
        assert_eq!(qos_row(&["-P"], "Name,Priority"), "gpuqos|100");
    }

    #[test]
    fn parsable_row_has_a_trailing_delimiter() {
        assert_eq!(qos_row(&["-p"], "Name,Priority"), "gpuqos|100|");
    }

    #[test]
    fn delimited_values_containing_commas_stay_unambiguous() {
        // TRES values are comma-separated internally, which is why Slurm's parsable output
        // uses '|' rather than ','.
        assert_eq!(qos_row(&["-P"], "Name,GrpTRES"), "gpuqos|node=4,cpu=256");
    }

    #[test]
    fn format_ordering_is_preserved_in_delimited_output() {
        assert_eq!(qos_row(&["-P"], "Priority,Name"), "100|gpuqos");
    }

    #[test]
    fn both_delimiter_flags_resolve_to_parsable2() {
        assert_eq!(qos_row(&["-p", "-P"], "Name,Priority"), "gpuqos|100");
    }

    #[test]
    fn without_a_delimiter_flag_rows_are_byte_identical_to_today() {
        let fields =
            format_engine::parse_named_format(QOS_DEFAULT_FORMAT, &qos_field_spec, &qos_header);
        let q = stub_qos();
        let expected = format_engine::format_row(&fields, &|spec| resolve_qos_field(&q, spec));

        assert_eq!(
            style_from(&[]).row(&fields, &|spec| resolve_qos_field(&q, spec)),
            expected
        );
        assert_eq!(
            style_from(&["-n"]).row(&fields, &|spec| resolve_qos_field(&q, spec)),
            expected
        );
    }

    #[test]
    fn noheader_flag_resolves_into_the_style() {
        assert!(style_from(&[]).shows_header());
        assert!(!style_from(&["-n"]).shows_header());
    }

    fn stub_txn() -> TransactionRecord {
        TransactionRecord {
            id: 7,
            timestamp: None,
            actor: "bob".into(),
            actor_uid: Some(1000),
            verified: true,
            source: "api".into(),
            action: "create".into(),
            entity_type: "qos".into(),
            entity_name: "gpu".into(),
            outcome: "success".into(),
            details: "{}".into(),
            peer_addr: "10.11.99.42:51234".into(),
        }
    }

    /// A `show txn` header block and row for the given flags, mirroring the arm's rendering.
    fn txn_render(flags: &[&str], format: &str) -> (Vec<String>, String) {
        let fields = txn_format_fields(Some(format)).expect("txn format must parse");
        let style = SacctmgrArgs::try_parse_from(
            ["sacctmgr"]
                .iter()
                .chain(flags)
                .chain(&["show", "txn"])
                .copied()
                .collect::<Vec<_>>(),
        )
        .expect("flags must parse")
        .output_style();
        let row = style.row(&fields, &|spec| resolve_txn_field(&stub_txn(), spec));
        (style.header_lines(&fields), row)
    }

    /// An unauthenticated `UpdateNode` records an empty actor, and dropping the
    /// column would silently shift every field after it for a parser.
    #[test]
    fn delimited_txn_output_keeps_an_empty_actor_column() {
        let t = TransactionRecord {
            actor: String::new(),
            action: "update".into(),
            entity_type: "node".into(),
            entity_name: "node07".into(),
            outcome: "success".into(),
            peer_addr: "10.11.99.42:51234".into(),
            ..Default::default()
        };
        let fields = txn_format_fields(Some("Action,Actor,Where,Outcome,Peer"))
            .expect("txn format must parse");
        let style = SacctmgrArgs::try_parse_from(["sacctmgr", "-n", "-P", "show", "txn"])
            .expect("flags must parse")
            .output_style();

        let row = style.row(&fields, &|spec| resolve_txn_field(&t, spec));
        assert_eq!(row, "update||node:node07|success|10.11.99.42:51234");
        assert_eq!(row.split('|').count(), 5);
    }

    #[test]
    fn txn_honours_noheader_and_delimited_output() {
        let (header, row) = txn_render(&["-n", "-P"], "Action,Actor");
        assert!(header.is_empty(), "-n must suppress the txn header");
        assert_eq!(row, "create|bob");

        let (header, _) = txn_render(&[], "Action,Actor");
        assert!(!header.is_empty(), "the txn header must print by default");
    }

    #[test]
    fn delimited_output_is_refused_only_where_columns_are_not_modelled() {
        let delimited = style_from(&["-P"]);
        for entity in [
            "account",
            "accounts",
            "qos",
            "txn",
            "transaction",
            "transactions",
        ] {
            assert!(
                reject_unsupported_delimiter(entity, delimited).is_ok(),
                "{entity} should support delimited output"
            );
        }
        for entity in FIXED_WIDTH_ENTITIES {
            assert!(
                reject_unsupported_delimiter(entity, delimited).is_err(),
                "{entity} should refuse delimited output"
            );
        }

        // Padded output stays available for every entity.
        let padded = style_from(&[]);
        for entity in FIXED_WIDTH_ENTITIES {
            assert!(reject_unsupported_delimiter(entity, padded).is_ok());
        }
    }

    #[tokio::test]
    async fn unsupported_delimiter_fails_before_contacting_the_controller() {
        // Port 1 is unroutable: reaching the network at all would surface a connect error
        // instead, so this also pins that the check runs first.
        let err = show(
            "user",
            &[],
            "http://127.0.0.1:1",
            style_from(&["-P"]),
            false,
        )
        .await
        .expect_err("delimited show user must fail");

        assert!(
            err.to_string().contains("not supported for 'user'"),
            "unexpected error: {err}"
        );
    }

    #[tokio::test]
    async fn modify_account_rawusage_accepts_a_positional_name() {
        // Port 1 is closed: a resolved name fails while connecting, a missing
        // one fails earlier with "name= required".
        let err = modify(
            "account",
            &["physics".into(), "set".into(), "rawusage=0".into()],
            "http://127.0.0.1:1",
        )
        .await
        .expect_err("port 1 is closed");

        assert!(
            err.to_string().contains("failed to connect"),
            "positional name must reach rawusage, got: {err}"
        );
    }

    #[tokio::test]
    async fn assoc_is_accepted_as_association() {
        // Port 1 is closed, so a recognized entity fails while connecting. An
        // unrecognized name fails first with "unknown entity".
        let err = show("assoc", &[], "http://127.0.0.1:1", style_from(&[]), false)
            .await
            .expect_err("assoc must reach the controller");

        assert!(
            err.to_string().contains("failed to connect"),
            "assoc must be accepted as association, got: {err}"
        );
    }

    #[tokio::test]
    async fn an_unknown_entity_reports_itself_rather_than_the_delimiter() {
        let err = show(
            "wombat",
            &[],
            "http://127.0.0.1:1",
            style_from(&["-P"]),
            false,
        )
        .await
        .expect_err("unknown entity must fail");

        assert!(
            err.to_string().contains("unknown entity 'wombat'"),
            "unexpected error: {err}"
        );
    }
}
