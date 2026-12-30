// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Pins the job that sbatch, salloc and srun send for a range of command lines.

use std::collections::{BTreeMap, HashMap};

use anyhow::Result;
use clap::parser::ValueSource;
use clap::CommandFactory;
use serial_test::serial;
use spur_core::job_request::{reference_request, Work};
use spur_proto::proto::JobSpec;

use crate::env_defaults::EnvGuard;
use crate::input_env::{self, InputNames};
use crate::snapshot;
use crate::submitter::Submitter;

/// Options all three commands share, one group at a time.
const SHARED: &[&str] = &[
    "-J train -p gpu -A research -q high --reservation=maint -t 1:30:00",
    "-t 0:30",
    "-t UNLIMITED",
    "-t 20 --time-min=0:30",
    "-N2 -n8 -c4 --mem=8G",
    "-n3",
    "-N2 --ntasks-per-node=4 --mem-per-cpu=512M",
    "--gpus=mi300x:8",
    "-N2 --gpus-per-node=4 --cpus-per-gpu=8 --mem-per-gpu=16G",
    "-n2 --gpus-per-task=1",
    "--gres=gpu:2,nic:1 --exclusive",
    "-N2 -w n[1-3] -x n3 -C mi300x --switches=2@10:00",
];

const SBATCH_AND_SRUN: &[&str] = &[
    "-L matlab:1 -L fluent:2 --gres=nic:1 --mpi=pmix",
    "-D /scratch -o out.%j -e err.%j",
    "--export=NONE",
    "--export=NONE,FOO=bar",
    "--container-image=/images/img.sqsh --container-mounts=/a:/b,/c:/d:ro --container-mounts=/e:/f \
     --container-workdir=/work --container-name=dev --container-mount-home --container-env=A=1 \
     --container-entrypoint=setup --container-remap-root --container-auth-socket",
];

const K8S: &[&str] = &["-N3 --exclusive --k8s --k8s-name=dev --k8s-control-plane=3"];

const SBATCH: &[&str] = &[
    "-a 0-9%2 -d afterok:1,afterany:2 --het-group=1 -H --requeue --comment=hello",
    "--begin=2030-01-01T00:00:00Z --deadline=2030-01-02T00:00:00Z",
    "--mail-type=end,fail --mail-user=alice@example.com",
    "--spread-job --topology=tree -m cyclic --bb=capacity=10",
    "--open-mode=append --script-placement=all-nodes",
];

const SALLOC: &[&str] = &["--container-auth-socket"];

const SRUN: &[&str] = &[
    "-i in.%j --cpu-bind=cores --gpu-bind=closest -l",
    "--pty",
    "--pty -N2 --container-image=/images/img.sqsh --container-mounts=/a:/b",
];

type SpecOf = fn(&[&str], Submitter) -> Result<JobSpec>;

struct Command {
    name: &'static str,
    /// What to run, after the options.
    job: &'static [&'static str],
    options: Vec<&'static str>,
    /// Options on no line of `options`: not about the job, refused, or in need of a file.
    unpinned: &'static [&'static str],
    variables: InputNames,
    clap: fn() -> clap::Command,
    spec_of: SpecOf,
}

fn commands() -> [Command; 3] {
    [
        Command {
            name: "sbatch",
            job: &["--wrap", "hostname"],
            options: [SHARED, SBATCH_AND_SRUN, K8S, SBATCH].concat(),
            unpinned: &[
                "nodefile",
                "container_readonly",
                "no_requeue",
                "controller",
                "parsable",
                "wait",
                "script",
                "script_args",
            ],
            variables: input_env::SBATCH,
            clap: crate::sbatch::SbatchArgs::command,
            spec_of: crate::sbatch::spec_of,
        },
        Command {
            name: "salloc",
            job: &[],
            options: [SHARED, K8S, SALLOC].concat(),
            unpinned: &[
                "nodefile",
                "immediate",
                "interactive_step",
                "no_interactive_step",
                "controller",
            ],
            variables: input_env::SALLOC,
            clap: crate::salloc::SallocArgs::command,
            spec_of: crate::salloc::spec_of,
        },
        Command {
            name: "srun",
            job: &["hostname"],
            options: [SHARED, SBATCH_AND_SRUN, SRUN].concat(),
            unpinned: &[
                "nodefile",
                "immediate",
                "container_readonly",
                "prolog",
                "epilog",
                "kill_on_bad_exit",
                "external_launcher",
                "no_kill",
                "distribution",
                "jobid",
                "overlap",
                "controller",
            ],
            variables: input_env::SRUN,
            clap: crate::srun::SrunArgs::command,
            spec_of: crate::srun::spec_of,
        },
    ]
}

/// The job of the bare command, then for each set of options what they change about it.
fn inventory(command: &Command) -> String {
    let fields = |options: &str| {
        let options = options.split_whitespace();
        let argv: Vec<&str> = [command.name].into_iter().chain(options).collect();
        let argv = [&argv, command.job].concat();
        fields((command.spec_of)(&argv, Submitter::alice()).expect("a valid command line"))
    };
    let bare = fields("");
    let mut text = entry(command.name, &bare, &self::fields(JobSpec::default()));
    for options in &command.options {
        let options = options.split_whitespace().collect::<Vec<_>>().join(" ");
        text += &entry(&options, &fields(&options), &bare);
    }
    text
}

fn entry(
    title: &str,
    fields: &BTreeMap<String, String>,
    base: &BTreeMap<String, String>,
) -> String {
    let changed = fields
        .iter()
        .filter(|(name, value)| base.get(*name) != Some(value));
    let lines = changed.map(|(name, value)| format!("    {name}: {value}\n"));
    format!("{title}\n{}", lines.collect::<String>())
}

/// Each field's `Debug` text, on one line and with maps in a stable order.
fn fields(mut spec: JobSpec) -> BTreeMap<String, String> {
    let sorted = |map: &mut HashMap<String, String>| {
        format!(
            "{:?}",
            std::mem::take(map).into_iter().collect::<BTreeMap<_, _>>()
        )
    };
    let maps = [
        ("environment", sorted(&mut spec.environment)),
        ("container_env", sorted(&mut spec.container_env)),
    ];
    let mut fields: BTreeMap<String, String> = BTreeMap::new();
    let mut current = String::new();
    for line in format!("{spec:#?}").lines() {
        let Some(line) = line.strip_prefix("    ") else {
            continue;
        };
        match line.split_once(": ") {
            Some((name, value)) if !line.starts_with([' ', '}', ']', ')']) => {
                current = name.to_owned();
                fields.insert(current.clone(), value.to_owned());
            }
            _ => {
                let value = fields.entry(current.clone()).or_default();
                *value = format!("{value} {}", line.trim());
            }
        }
    }
    for value in fields.values_mut() {
        *value = value.trim_end_matches(',').to_owned();
    }
    fields.extend(maps.map(|(name, value)| (name.to_owned(), value)));
    fields
}

/// What each input variable of the command changes about its job, one variable at a time.
fn variables(command: &Command) -> String {
    let mut text = String::new();
    for (option, names) in command.variables.rows() {
        let (value, needs) = sample(option);
        let argv = [&[command.name], needs, command.job].concat();
        let read = |variable: Option<&str>| {
            let env = EnvGuard::new();
            variable.inspect(|name| env.set(name, value));
            fields((command.spec_of)(&argv, Submitter::alice()).expect("a valid value"))
        };
        let without = read(None);
        for name in names {
            let with = read(Some(name));
            let changed = with
                .iter()
                .filter(|(name, value)| without.get(*name) != Some(value));
            let changed: Vec<_> = changed
                .map(|(name, value)| format!("{name}: {value}"))
                .collect();
            let effect = match &changed[..] {
                [] => "no change to the job".into(),
                changed => changed.join("; "),
            };
            text += &format!("{name}={value} | {effect}\n");
        }
    }
    text
}

/// A value for the option, and what else has to be on the command line for it to count.
fn sample(option: &str) -> (&'static str, &'static [&'static str]) {
    match option {
        "nodes" | "ntasks" | "ntasks_per_node" | "cpus_per_task" | "req_switch" => ("3", &[]),
        "wait4switch" => ("1:00", &["--switches=2"]),
        "mem" | "mem_per_cpu" => ("1G", &[]),
        "cpus_per_gpu" => ("3", &["--gres=gpu:1"]),
        "mem_per_gpu" => ("1G", &["--gres=gpu:1"]),
        "gres" => ("gpu:3", &[]),
        "gpus" | "gpus_per_node" | "gpus_per_task" => ("3", &[]),
        "exclusive" | "label" | "overlap" | "spread_job" | "wait" => ("1", &[]),
        "no_requeue" | "requeue" => ("1", &[]),
        "time" | "immediate" => ("5", &[]),
        "export" => ("NONE", &[]),
        "chdir" => ("/scratch", &[]),
        "container_image" => ("/images/img.sqsh", &[]),
        "array" => ("0-3", &[]),
        "open_mode" => ("append", &[]),
        "script_placement" => ("all-nodes", &[]),
        "mpi" => ("pmix", &[]),
        _ => ("some", &[]),
    }
}

#[test]
#[serial(env_injection)]
fn a_typed_option_beats_its_variables() {
    for command in commands() {
        let rows = command.variables.rows().into_iter();
        for (option, names) in rows.filter(|(_, names)| !names.is_empty()) {
            let typed = typed(&command, option);
            let typed = typed.iter().map(String::as_str);
            let argv: Vec<&str> = [command.name].into_iter().chain(typed).collect();
            let argv = [&argv, command.job].concat();
            let read = |value: Option<&str>| {
                let env = EnvGuard::new();
                names
                    .iter()
                    .zip(value.into_iter().cycle())
                    .for_each(|(name, value)| env.set(name, value));
                fields((command.spec_of)(&argv, Submitter::alice()).expect("a valid command line"))
            };
            let without = read(None);
            for value in ["none-such", "0"] {
                assert_eq!(
                    read(Some(value)),
                    without,
                    "{argv:?} with {names:?} set to {value:?}"
                );
            }
        }
    }
}

/// The option on the command line, with its [`sample`] value and what it needs.
fn typed(command: &Command, option: &str) -> Vec<String> {
    let (value, needs) = sample(option);
    let typed = match option {
        "req_switch" | "wait4switch" => "--switches=2@1:00".into(),
        _ => {
            let clap = (command.clap)();
            let mut args = clap.get_arguments();
            let arg = args.find(|arg| arg.get_id() == option).expect("an option");
            let long = arg.get_long().expect("a long name");
            if arg.get_action().takes_values() {
                format!("--{long}={value}")
            } else {
                format!("--{long}")
            }
        }
    };
    let needs = needs.iter().map(ToString::to_string);
    needs.chain([typed]).collect()
}

/// sbatch merges the options of a script from a list kept by hand.
#[test]
#[serial(env_injection)]
fn a_script_asks_for_the_same_job_as_the_command_line() {
    let _env = EnvGuard::new();
    let job = ["--wrap", "hostname"];
    for options in [SHARED, SBATCH_AND_SRUN, K8S, SBATCH].concat() {
        let options: Vec<&str> = options.split_whitespace().collect();
        let typed = [&["sbatch"], &options[..], &job].concat();
        let typed = crate::sbatch::spec_of(&typed, Submitter::alice());
        let bare = [&["sbatch"], &job[..]].concat();
        let script = crate::sbatch::spec_with_directives(&options, &bare, Submitter::alice());
        let [typed, script] = [typed, script].map(|spec| fields(spec.expect("a valid job")));
        assert_eq!(script, typed, "#SBATCH {}", options.join(" "));
    }
}

/// So that an option which is parsed and then dropped shows up in the pins.
#[test]
fn every_option_is_on_a_pinned_command_line() {
    for command in commands() {
        let clap = (command.clap)();
        let ids = clap.get_arguments().map(|arg| arg.get_id().as_str());
        let mut missing: Vec<&str> = ids.collect();
        for options in &command.options {
            let argv = [command.name].into_iter().chain(options.split_whitespace());
            let argv = argv.chain(command.job.iter().copied());
            let matches = clap.clone().try_get_matches_from(argv).expect("valid");
            missing.retain(|id| matches.value_source(id) != Some(ValueSource::CommandLine));
        }
        assert_eq!(missing, command.unpinned, "{}", command.name);
    }
}

/// As every other submitter's test does from its own form of input.
#[test]
#[serial(env_injection)]
fn each_command_builds_the_reference_request() {
    let _env = EnvGuard::new();
    let options = "-J reference -p batch -A research -N2 -n4 -c2 --mem=8G -t 90";
    let script = |text: &str| text.to_owned();
    let work = |name| match name {
        "sbatch" => Work::Batch {
            script: script("#!/bin/sh\n# This script was created by sbatch --wrap.\n\nhostname\n"),
            args: Vec::new(),
        },
        "salloc" => Work::Salloc,
        _ => Work::Srun {
            script: script("#!/bin/bash\nhostname\n"),
            pty: false,
        },
    };
    for command in commands() {
        let nobody = Submitter {
            user: String::new(),
            uid: 0,
            gid: 0,
            work_dir: "/tmp".into(),
            environment: HashMap::new(),
        };
        let options = options.split_whitespace();
        let argv: Vec<&str> = [command.name].into_iter().chain(options).collect();
        let spec = (command.spec_of)(&[&argv, command.job].concat(), nobody).expect("valid");

        let mut reference = reference_request(work(command.name));
        // Two things only a command line has.
        reference.spec.submit_line = Some(format!("{} --test", command.name));
        reference.spec.mpi = (command.name != "salloc").then(|| "none".into());
        let json = |spec: spur_core::job::JobSpec| serde_json::to_value(spec).unwrap();
        assert_eq!(
            json(spur_core::job::JobSpec::from_wire(spec).unwrap()),
            json(reference.into_spec().unwrap()),
            "{}",
            command.name
        );
    }
}

#[test]
#[serial(env_injection)]
fn specs_are_pinned() {
    for command in commands() {
        let specs = {
            let _env = EnvGuard::new();
            inventory(&command)
        };
        snapshot::check(&format!("{}.specs", command.name), &specs);
        snapshot::check(&format!("{}.env", command.name), &variables(&command));
    }
}

#[test]
#[serial(env_injection)]
#[ignore = "rewrites testdata/*.specs and *.env"]
fn bless_specs() {
    for command in commands() {
        let specs = {
            let _env = EnvGuard::new();
            inventory(&command)
        };
        snapshot::bless(&format!("{}.specs", command.name), &specs);
        snapshot::bless(&format!("{}.env", command.name), &variables(&command));
    }
}
