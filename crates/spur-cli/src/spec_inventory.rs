// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Pins the job that sbatch, salloc and srun send for a range of command lines.

use std::collections::{BTreeMap, HashMap};

use anyhow::Result;
use serial_test::serial;
use spur_core::job_request::{reference_request, Work};
use spur_proto::proto::JobSpec;

use crate::env_defaults::EnvGuard;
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
    "--gpus=mi300x:8",
    "-N2 --gpus-per-node=4 --cpus-per-gpu=8 --mem-per-gpu=16G",
    "-n2 --gpus-per-task=1",
    "--gres=gpu:2,nic:1 --exclusive",
    "-N2 -w n[1-3] -x n3 -C mi300x --switches=2@10:00",
];

const SBATCH_AND_SRUN: &[&str] = &[
    "-N2 --ntasks-per-node=4 --mem-per-cpu=512M",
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
    file: &'static str,
    name: &'static str,
    /// What to run, after the options.
    job: &'static [&'static str],
    options: Vec<&'static str>,
    spec_of: SpecOf,
}

fn commands() -> [Command; 3] {
    [
        Command {
            file: "sbatch.specs",
            name: "sbatch",
            job: &["--wrap", "hostname"],
            options: [SHARED, SBATCH_AND_SRUN, K8S, SBATCH].concat(),
            spec_of: crate::sbatch::spec_of,
        },
        Command {
            file: "salloc.specs",
            name: "salloc",
            job: &[],
            options: [SHARED, K8S, SALLOC].concat(),
            spec_of: crate::salloc::spec_of,
        },
        Command {
            file: "srun.specs",
            name: "srun",
            job: &["hostname"],
            options: [SHARED, SBATCH_AND_SRUN, SRUN].concat(),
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
    let _env = EnvGuard::new();
    for command in commands() {
        snapshot::check(command.file, &inventory(&command));
    }
}

#[test]
#[serial(env_injection)]
#[ignore = "rewrites testdata/*.specs"]
fn bless_specs() {
    let _env = EnvGuard::new();
    for command in commands() {
        snapshot::bless(command.file, &inventory(&command));
    }
}
