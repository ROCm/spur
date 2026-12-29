// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Pins every option sbatch, salloc and srun accept, and how each one behaves when it is given
//! twice or with another.

use clap::builder::ValueRange;
use clap::parser::ValueSource;
use clap::{Arg, ArgAction, ArgMatches, Command, CommandFactory};

use crate::snapshot;

fn commands() -> [(&'static str, Command); 3] {
    [
        ("sbatch.flags", crate::sbatch::SbatchArgs::command()),
        ("salloc.flags", crate::salloc::SallocArgs::command()),
        ("srun.flags", crate::srun::SrunArgs::command()),
    ]
}

/// One line for each argument, sorted by its id.
fn inventory(mut command: Command) -> String {
    command.build();
    let args: Vec<Arg> = command
        .get_arguments()
        .filter(|arg| !matches!(arg.get_id().as_str(), "help" | "version"))
        .cloned()
        .collect();
    let mut lines: Vec<String> = args.iter().map(|arg| line(&command, arg, &args)).collect();
    lines.sort();
    lines.concat()
}

fn line(command: &Command, arg: &Arg, all: &[Arg]) -> String {
    let mut facts = vec![format!("{}:", arg.get_id())];
    facts.extend(arg.get_short().map(|short| format!("-{short}")));
    facts.extend(arg.get_long().map(|long| format!("--{long}")));
    if takes_value(arg) {
        let values = arg.get_num_args().unwrap_or(ValueRange::SINGLE);
        facts.push(format!("values={values}"));
        if !arg.get_default_values().is_empty() {
            facts.push(format!("default={:?}", arg.get_default_values()));
        }
    }
    if let Some(delimiter) = arg.get_value_delimiter() {
        facts.push(format!("split={delimiter}"));
    }
    facts.extend(arg.get_env().map(|name| format!("env={name:?}")));
    if let Some(occurrence) = occurrence(arg) {
        facts.push(repeated(command, arg, &occurrence).into());
        let replaced_by = all
            .iter()
            .filter(|other| other.get_id() != arg.get_id())
            .filter(|other| replaces(command, other, arg, &occurrence))
            .map(|other| other.get_id().as_str());
        facts.extend(replaced_by.map(|other| format!("replaced-by={other}")));
    }
    let conflicts = command.get_arg_conflicts_with(arg);
    facts.extend(
        conflicts
            .iter()
            .map(|other| format!("conflicts={}", other.get_id())),
    );
    let settings = [
        ("hidden", arg.is_hide_set()),
        ("needs-equals", arg.is_require_equals_set()),
        ("takes-hyphens", arg.is_allow_hyphen_values_set()),
        ("trailing", arg.is_trailing_var_arg_set()),
    ];
    facts.extend(
        settings
            .iter()
            .filter(|(_, set)| *set)
            .map(|(name, _)| (*name).into()),
    );
    let help = arg.get_help().map(ToString::to_string).unwrap_or_default();
    format!("{} | {}\n", facts.join(" "), help.replace('\n', " "))
}

fn takes_value(arg: &Arg) -> bool {
    arg.get_action().takes_values()
}

/// The option as typed once, or `None` for a positional argument.
fn occurrence(arg: &Arg) -> Option<String> {
    let long = arg.get_long()?;
    if !takes_value(arg) {
        return Some(format!("--{long}"));
    }
    let value = match arg.get_id().as_str() {
        "script_placement" => "auto",
        _ => "1",
    };
    Some(format!("--{long}={value}"))
}

fn parse(command: &Command, argv: [&str; 2]) -> clap::error::Result<ArgMatches> {
    let argv = [command.get_name()].into_iter().chain(argv);
    command.clone().try_get_matches_from(argv)
}

fn repeated(command: &Command, arg: &Arg, occurrence: &str) -> &'static str {
    match parse(command, [occurrence, occurrence]) {
        Ok(_) if matches!(arg.get_action(), ArgAction::Append) && !resets(command, arg) => {
            "repeat=adds"
        }
        Ok(_) => "repeat=last-wins",
        Err(_) => "repeat=refused",
    }
}

/// Whether a repeated list option starts over instead of adding to what it has.
fn resets(command: &Command, arg: &Arg) -> bool {
    let long = arg.get_long().expect("an option");
    let [first, last] = ["first", "last"].map(|value| format!("--{long}={value}"));
    let matches = parse(command, [first.as_str(), last.as_str()]).expect("a list takes any text");
    let values = matches.get_many::<String>(arg.get_id().as_str());
    values.is_some_and(|values| values.eq(["last"]))
}

/// Whether `later` on the command line takes back an earlier `arg`.
fn replaces(command: &Command, later: &Arg, arg: &Arg, occurrence: &str) -> bool {
    let Some(later) = self::occurrence(later) else {
        return false;
    };
    let source = |matches: ArgMatches| matches.value_source(arg.get_id().as_str());
    parse(command, [occurrence, later.as_str()])
        .is_ok_and(|matches| source(matches) != Some(ValueSource::CommandLine))
}

#[test]
fn flags_are_pinned() {
    for (file, command) in commands() {
        snapshot::check(file, &inventory(command));
    }
}

#[test]
#[ignore = "rewrites testdata/*.flags"]
fn bless_flags() {
    for (file, command) in commands() {
        snapshot::bless(file, &inventory(command));
    }
}
