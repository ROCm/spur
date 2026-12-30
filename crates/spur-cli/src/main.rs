// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

mod auth_keys;
mod boolean;
mod capability;
mod clap_exit;
mod env_defaults;
mod exec;
mod exit_fmt;
mod export_env;
mod fabric_cli;
#[cfg(test)]
mod flag_inventory;
mod format_engine;
mod gres_fmt;
mod image;
mod input_env;
mod interactive;
mod interrupt;
mod job_id_arg;
mod job_opts;
mod job_runtime;
mod jobtime;
mod k8s;
mod k8s_job_opts;
#[cfg(test)]
mod mock_agent;
#[cfg(test)]
mod mock_controller;
mod net;
mod node;
mod nodelist;
mod opt_source;
mod privilege;
mod reason;
#[cfg(test)]
mod run_inventory;
mod sacct;
mod sacctmgr;
mod salloc;
mod sattach;
mod sbatch;
mod scancel;
mod scontrol;
mod scrontab;
mod sdiag;
mod self_update;
mod sinfo;
mod smd;
#[cfg(test)]
mod snapshot;
mod socket_mounts;
#[cfg(test)]
mod spec_inventory;
mod sprio;
mod squeue;
mod sreport;
mod srun;
mod sshare;
mod sstat;
mod strigger;
mod submitline;
mod submitter;
mod switches;
mod timearg;
mod timefmt;
mod token;
mod topology_show;
mod usage_scope;

use std::path::Path;

/// If SPUR_CONTROLLER_ADDR is not already set, try to read the controller
/// address from the config file so that all subcommands pick it up
/// automatically via their `env = "SPUR_CONTROLLER_ADDR"` clap annotation.
///
/// Priority: --controller CLI arg > SPUR_CONTROLLER_ADDR env > config file > default
fn load_controller_addr_from_config() {
    if std::env::var("SPUR_CONTROLLER_ADDR").is_ok() {
        return; // User already set it explicitly
    }
    if let Some(endpoints) = spur_client::spur_config::controller_endpoints() {
        std::env::set_var("SPUR_CONTROLLER_ADDR", endpoints.list);
    }
}

/// Route `tracing` output from the shared crates to stderr.
///
/// Without a subscriber, warnings emitted by libraries such as `spur-net` are
/// dropped, so failures the CLI recovers from would be invisible. Warnings and
/// above are shown by default; `RUST_LOG` opts into more.
fn init_logging() {
    let filter = log_filter(std::env::var("RUST_LOG").ok());

    // Timestamps and targets are noise next to the CLI's own stderr messages.
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .without_time()
        .with_target(false)
        .try_init();
}

/// What `RUST_LOG` asks for, else warnings. Naming other crates in it does not silence
/// `spur_client::auth`, whose warning is the only sign that a command runs without the user's
/// credential.
fn log_filter(rust_log: Option<String>) -> tracing_subscriber::EnvFilter {
    use tracing_subscriber::EnvFilter;
    rust_log
        .and_then(|directives| {
            EnvFilter::try_new(format!("spur_client::auth=warn,{directives}")).ok()
        })
        .unwrap_or_else(|| EnvFilter::new("warn"))
}

fn main() -> anyhow::Result<()> {
    // Rust sets SIGPIPE=SIG_IGN; restore default so pipe consumers exit cleanly.
    // SAFETY: called before the tokio runtime and any threads are started.
    #[cfg(unix)]
    unsafe {
        use nix::sys::signal::{signal, SigHandler, Signal};
        let _ = signal(Signal::SIGPIPE, SigHandler::SigDfl);
    }

    // Applies to every entry point (native `spur` and all Slurm-compatible
    // symlinks alike), ahead of per-subcommand clap parsing that doesn't
    // otherwise register -V/--version. Only the first argument is checked so
    // that trailing args forwarded to a user program (srun, exec, scontrol
    // update, sacctmgr, ...) can't be mistaken for this flag. Requiring no
    // further arguments lets `spur -V --check`/`spur --version --check` fall
    // through to the native dispatch below, where `--check` is handled.
    if std::env::args_os().len() <= 2
        && matches!(std::env::args_os().nth(1).as_deref(), Some(a) if a == "-V" || a == "--version")
    {
        let argv0 = std::env::args().next().unwrap_or_default();
        let bin = std::path::Path::new(&argv0)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("spur");
        let version = match bin {
            "srun" | "sbatch" | "sinfo" | "squeue" | "scancel" | "salloc" | "scontrol"
            | "sacct" | "sacctmgr" | "sshare" => spur_core::version::slurm_version_string(),
            _ => spur_core::version::version_string(),
        };
        println!("{version}");
        std::process::exit(0);
    }

    init_logging();
    load_controller_addr_from_config();

    // Multi-call binary: dispatch based on argv[0] (symlink name).
    let argv0 = std::env::args().next().unwrap_or_else(|| "spur".into());
    let bin_name = Path::new(&argv0)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("spur");

    let runtime = tokio::runtime::Runtime::new()?;

    // Slurm-compatible symlink dispatch (backward compat)
    match bin_name {
        "salloc" => return runtime.block_on(salloc::main()),
        "sbatch" => return runtime.block_on(sbatch::main()),
        "srun" => return runtime.block_on(srun::main()),
        "squeue" => return runtime.block_on(squeue::main()),
        "scancel" => return runtime.block_on(scancel::main()),
        "sinfo" => return runtime.block_on(sinfo::main()),
        "sacct" => return runtime.block_on(sacct::main()),
        "sacctmgr" => return runtime.block_on(sacctmgr::main()),
        "scontrol" => return runtime.block_on(scontrol::main()),
        "sprio" => return runtime.block_on(sprio::main()),
        "sshare" => return runtime.block_on(sshare::main()),
        "sstat" => return runtime.block_on(sstat::main()),
        "sdiag" => return runtime.block_on(sdiag::main()),
        "sreport" => return runtime.block_on(sreport::main()),
        "strigger" => return runtime.block_on(strigger::main()),
        "sattach" => return runtime.block_on(sattach::main()),
        "scrontab" => return runtime.block_on(scrontab::main()),
        "smd" => return runtime.block_on(smd::main()),
        "net" => return runtime.block_on(net::main()),
        "node" => return runtime.block_on(node::main()),
        "k8s" => return runtime.block_on(k8s::main()),
        "image" => return runtime.block_on(image::main()),
        "exec" => return runtime.block_on(exec::main()),
        "token" => return runtime.block_on(token::main()),
        "auth-keys" => return auth_keys::main(),
        _ => {}
    }

    // Native spur CLI: `spur <command> [args...]`
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 2 {
        print_usage();
        std::process::exit(1);
    }

    // Map command name to the canonical binary name used by the subcommand parser.
    // This is needed because each subcommand calls try_parse_from(std::env::args())
    // and expects argv[0] to be its own name (e.g., "squeue"), not "spur".
    // We rewrite argv so the subcommand sees ["squeue", ...remaining args...].
    let canonical = match args[1].as_str() {
        "submit" => Some("sbatch"),
        "run" => Some("srun"),
        "salloc" | "alloc" => Some("salloc"),
        "queue" | "jobs" => Some("squeue"),
        "cancel" | "kill" => Some("scancel"),
        "nodes" | "info" => Some("sinfo"),
        "history" | "acct" => Some("sacct"),
        "accounts" | "acctmgr" => Some("sacctmgr"),
        "show" | "control" | "ctl" => Some("scontrol"),
        "priority" | "prio" => Some("sprio"),
        "share" | "fairshare" => Some("sshare"),
        "stat" | "jobstat" => Some("sstat"),
        "diag" | "diagnostics" => Some("sdiag"),
        "report" | "usage" => Some("sreport"),
        "trigger" | "triggers" => Some("strigger"),
        "attach" => Some("sattach"),
        "crontab" | "cron" => Some("scrontab"),
        "health" | "monitor" => Some("smd"),
        "sbatch" | "srun" | "squeue" | "scancel" | "sinfo" | "sacct" | "sacctmgr" | "scontrol"
        | "sprio" | "sshare" | "sstat" | "sdiag" | "sreport" | "strigger" | "sattach"
        | "scrontab" | "smd" => Some(args[1].as_str()),
        "net" | "node" | "k8s" | "image" | "exec" | "token" | "auth-keys" => Some(args[1].as_str()),
        _ => None,
    };

    if let Some(cmd) = canonical {
        // Rewrite argv: replace ["spur", "cmd", ...rest] with ["cmd", ...rest]
        //
        // Special case: `spur show node X` should dispatch as
        // `scontrol show node X`, not `scontrol node X`. When the user's
        // command is "show", insert the implicit "show" subcommand for scontrol.
        let implicit_show = args[1].as_str() == "show" && cmd == "scontrol";
        let rewritten: Vec<String> = std::iter::once(cmd.to_string())
            .chain(if implicit_show {
                vec!["show".to_string()]
            } else {
                vec![]
            })
            .chain(args[2..].iter().cloned())
            .collect();
        // Temporarily override process args for the subcommand parser
        std::env::set_var("SPUR_ARGV0_OVERRIDE", "1");
        let result = match cmd {
            "sbatch" | "submit" => runtime.block_on(sbatch::main_with_args(rewritten)),
            "srun" | "run" => runtime.block_on(srun::main_with_args(rewritten)),
            "salloc" | "alloc" => runtime.block_on(salloc::main_with_args(rewritten)),
            "squeue" | "queue" | "jobs" => runtime.block_on(squeue::main_with_args(rewritten)),
            "scancel" | "cancel" | "kill" => runtime.block_on(scancel::main_with_args(rewritten)),
            "sinfo" | "nodes" | "info" => runtime.block_on(sinfo::main_with_args(rewritten)),
            "sacct" | "history" | "acct" => runtime.block_on(sacct::main_with_args(rewritten)),
            "sacctmgr" | "accounts" | "acctmgr" => {
                runtime.block_on(sacctmgr::main_with_args(rewritten))
            }
            "scontrol" | "show" | "control" | "ctl" => {
                runtime.block_on(scontrol::main_with_args(rewritten))
            }
            "sprio" | "priority" | "prio" => runtime.block_on(sprio::main_with_args(rewritten)),
            "sshare" | "share" | "fairshare" => runtime.block_on(sshare::main_with_args(rewritten)),
            "sstat" | "stat" | "jobstat" => runtime.block_on(sstat::main_with_args(rewritten)),
            "sdiag" | "diag" | "diagnostics" => runtime.block_on(sdiag::main_with_args(rewritten)),
            "sreport" | "report" | "usage" => runtime.block_on(sreport::main_with_args(rewritten)),
            "strigger" | "trigger" | "triggers" => {
                runtime.block_on(strigger::main_with_args(rewritten))
            }
            "sattach" | "attach" => runtime.block_on(sattach::main_with_args(rewritten)),
            "scrontab" | "crontab" | "cron" => {
                runtime.block_on(scrontab::main_with_args(rewritten))
            }
            "smd" | "health" | "monitor" => runtime.block_on(smd::main_with_args(rewritten)),
            "net" => runtime.block_on(net::main_with_args(rewritten)),
            "node" => runtime.block_on(node::main_with_args(rewritten)),
            "k8s" => runtime.block_on(k8s::main_with_args(rewritten)),
            "image" => runtime.block_on(image::main_with_args(rewritten)),
            "exec" => runtime.block_on(exec::main_with_args(rewritten)),
            "token" => runtime.block_on(token::main_with_args(rewritten)),
            "auth-keys" => auth_keys::main_with_args(rewritten),
            _ => unreachable!(),
        };
        return result;
    }

    match args[1].as_str() {
        "version" | "--version" | "-V" => {
            println!("{}", spur_core::version::version_string());
            if args.len() > 2 && args[2] == "--check" {
                runtime.block_on(async {
                    print!("Checking for updates... ");
                    match spur_update::check::check_for_update(
                        "ROCm/spur",
                        env!("CARGO_PKG_VERSION"),
                        &spur_update::check::Channel::Stable,
                    )
                    .await
                    {
                        Ok(result) if result.update_available => {
                            println!(
                                "update available: {} → {}",
                                result.current_version, result.latest.tag
                            );
                            println!("Run `spur self-update` to install.");
                        }
                        Ok(_) => println!("up to date."),
                        Err(e) => println!("could not check: {e}"),
                    }
                    Ok(())
                })
            } else {
                Ok(())
            }
        }
        "self-update" | "update" => {
            runtime.block_on(self_update::main_with_args(args[1..].to_vec()))
        }
        "help" | "--help" | "-h" => {
            let _ = write_usage(&mut std::io::stdout().lock());
            Ok(())
        }
        other => {
            eprintln!("spur: unknown command '{}'", other);
            eprintln!();
            print_usage();
            std::process::exit(1);
        }
    }
}

/// Print top-level usage to stderr — used on error paths (no command given, or
/// an unknown command). Explicit `help`/`--help` writes [`write_usage`] to
/// stdout instead.
fn print_usage() {
    let _ = write_usage(&mut std::io::stderr().lock());
}

fn write_usage<W: std::io::Write>(w: &mut W) -> std::io::Result<()> {
    writeln!(w, "spur — AI-native job scheduler")?;
    writeln!(w)?;
    writeln!(w, "Usage: spur <command> [args...]")?;
    writeln!(w)?;
    writeln!(w, "Commands:")?;
    writeln!(
        w,
        "  net         Manage WireGuard mesh network (init/join/status)"
    )?;
    writeln!(
        w,
        "  k8s         Manage k0s clusters (up/down/status/kubeconfig; job: sbatch --k8s)"
    )?;
    writeln!(
        w,
        "  image       Manage container images (import/list/remove)"
    )?;
    writeln!(
        w,
        "  exec        Execute a command inside a running container job"
    )?;
    writeln!(w, "  submit      Submit a batch job script")?;
    writeln!(w, "  run         Run a parallel job (interactive)")?;
    writeln!(
        w,
        "  alloc       Allocate resources for an interactive session"
    )?;
    writeln!(w, "  queue       View the job queue")?;
    writeln!(w, "  cancel      Cancel pending or running jobs")?;
    writeln!(w, "  nodes       View cluster node information")?;
    writeln!(w, "  history     View job accounting history")?;
    writeln!(w, "  accounts    Manage accounts, users, and QOS")?;
    writeln!(w, "  show        Show detailed job/node/partition info")?;
    writeln!(w, "  priority    View job priority breakdown")?;
    writeln!(w, "  share       Show fair-share information")?;
    writeln!(w, "  stat        Display running job statistics")?;
    writeln!(w, "  diag        Show scheduler diagnostics")?;
    writeln!(w, "  report      Generate usage reports")?;
    writeln!(w, "  trigger     Manage event triggers")?;
    writeln!(w, "  attach      Attach to a running job's I/O")?;
    writeln!(w, "  crontab     Manage recurring cron-style jobs")?;
    writeln!(w, "  health      Node health monitoring")?;
    writeln!(
        w,
        "  auth-keys   Generate JWKS files for native authentication"
    )?;
    writeln!(
        w,
        "  version     Show version (--check to check for updates)"
    )?;
    writeln!(
        w,
        "  self-update Download and install the latest version (--nightly; alias: update)"
    )?;
    writeln!(w)?;
    writeln!(w, "Slurm-compatible aliases (also work as symlinks):")?;
    writeln!(
        w,
        "  salloc sbatch srun squeue scancel sinfo sacct sacctmgr scontrol"
    )?;
    writeln!(
        w,
        "  sprio sshare sstat sdiag sreport strigger sattach scrontab smd"
    )
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    #[derive(Clone, Default)]
    struct Log(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for Log {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().write(bytes)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// What the CLI writes of the events in `emit` under this `RUST_LOG`.
    fn logged(rust_log: Option<&str>, emit: impl FnOnce()) -> String {
        let log = Log::default();
        let writer = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_env_filter(super::log_filter(rust_log.map(Into::into)))
            .with_writer(move || writer.clone())
            .finish();
        tracing::subscriber::with_default(subscriber, emit);
        let written = log.0.lock().unwrap().clone();
        String::from_utf8(written).unwrap()
    }

    /// The client warns when it ignores the user's token, and the command then runs as nobody.
    #[test]
    fn rust_log_cannot_hide_a_warning_about_the_credential() {
        for rust_log in [None, Some(""), Some("some_crate=debug"), Some("off")] {
            let written = logged(rust_log, || {
                tracing::warn!(target: "spur_client::auth", "ignoring the token");
            });
            assert!(written.contains("ignoring the token"), "{rust_log:?}");
        }
    }

    #[test]
    fn rust_log_can_ask_for_the_clients_debug_messages() {
        for rust_log in ["debug", "trace", "spur_client=debug"] {
            let written = logged(Some(rust_log), || {
                tracing::debug!(target: "spur_client", "trying the next controller");
            });
            assert!(written.contains("trying the next"), "{rust_log}");
        }
    }

    // Every command owns its own parser, so nothing builds them all until a user runs
    // one. A malformed definition (a short option claimed twice, say) is caught only
    // when its parser is constructed, so each one is listed here by hand and a new
    // command must be added alongside it.
    #[test]
    fn every_command_parser_is_well_formed() {
        crate::exec::ExecArgs::command().debug_assert();
        crate::image::ImageArgs::command().debug_assert();
        crate::k8s::K8sArgs::command().debug_assert();
        crate::net::NetArgs::command().debug_assert();
        crate::node::NodeArgs::command().debug_assert();
        crate::sacct::SacctArgs::command().debug_assert();
        crate::sacctmgr::SacctmgrArgs::command().debug_assert();
        crate::salloc::SallocArgs::command().debug_assert();
        crate::sattach::SattachArgs::command().debug_assert();
        crate::sbatch::SbatchArgs::command().debug_assert();
        crate::scancel::ScancelArgs::command().debug_assert();
        crate::scontrol::ScontrolArgs::command().debug_assert();
        crate::scrontab::ScrontabArgs::command().debug_assert();
        crate::sdiag::SdiagArgs::command().debug_assert();
        crate::self_update::SelfUpdateArgs::command().debug_assert();
        crate::sinfo::SinfoArgs::command().debug_assert();
        crate::smd::SmdArgs::command().debug_assert();
        crate::sprio::SprioArgs::command().debug_assert();
        crate::squeue::SqueueArgs::command().debug_assert();
        crate::sreport::SreportArgs::command().debug_assert();
        crate::srun::SrunArgs::command().debug_assert();
        crate::sshare::SshareArgs::command().debug_assert();
        crate::sstat::SstatArgs::command().debug_assert();
        crate::strigger::StriggerArgs::command().debug_assert();
        crate::token::TokenArgs::command().debug_assert();
        crate::auth_keys::AuthKeysArgs::command().debug_assert();
    }

    #[test]
    fn usage_lists_every_top_level_command() {
        let mut buf = Vec::new();
        super::write_usage(&mut buf).expect("write_usage should not fail on a Vec");
        let text = String::from_utf8(buf).expect("usage is utf-8");

        assert!(text.starts_with("spur — AI-native job scheduler"));
        assert!(text.contains("Usage: spur <command> [args...]"));
        for cmd in [
            "net",
            "k8s",
            "image",
            "exec",
            "submit",
            "run",
            "alloc",
            "queue",
            "cancel",
            "nodes",
            "history",
            "accounts",
            "show",
            "priority",
            "share",
            "stat",
            "diag",
            "report",
            "trigger",
            "attach",
            "crontab",
            "health",
            "auth-keys",
            "version",
            "self-update",
        ] {
            assert!(text.contains(cmd), "usage is missing command `{cmd}`");
        }
    }
}
