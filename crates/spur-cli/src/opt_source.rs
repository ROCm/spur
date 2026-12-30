// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Where each option of a submit command got its value.

use std::collections::HashMap;

use anyhow::{bail, Result};
use clap::error::ErrorKind;
use clap::parser::ValueSource;
use clap::{ArgMatches, CommandFactory, FromArgMatches};

/// In Slurm's order of precedence: a later one overrides an earlier one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Source {
    Default,
    /// A `#SBATCH` line of the script.
    Directive,
    Env,
    Cli,
}

impl Source {
    /// Whether the job itself asks for the value, rather than its surroundings.
    pub(crate) fn is_explicit(self) -> bool {
        matches!(self, Self::Cli | Self::Directive)
    }
}

/// The source of each option, by clap id.
#[derive(Debug)]
pub(crate) struct Sources(HashMap<String, Source>);

impl Sources {
    /// What the command line set, or clap itself read from the environment (`--controller`).
    pub(crate) fn of<A: CommandFactory>(matches: &ArgMatches) -> Self {
        let source = |id: &str| match matches.value_source(id) {
            Some(ValueSource::CommandLine) => Source::Cli,
            Some(ValueSource::EnvVariable) => Source::Env,
            _ => Source::Default,
        };
        let command = A::command();
        let ids = command.get_arguments().map(|arg| arg.get_id().as_str());
        Self(ids.map(|id| (id.to_owned(), source(id))).collect())
    }

    pub(crate) fn get(&self, id: &str) -> Source {
        let source = self.0.get(id).copied();
        debug_assert!(source.is_some(), "no option has the id {id:?}");
        source.unwrap_or(Source::Default)
    }

    pub(crate) fn is_cli(&self, id: &str) -> bool {
        self.get(id) == Source::Cli
    }

    /// Records `source` for the option and returns true, unless its value is from the same or a
    /// stronger one.
    pub(crate) fn offer(&mut self, id: &str, source: Source) -> bool {
        self.offer_either(&[id], source)
    }

    /// [`Self::offer`] for options that spell one choice, such as `--requeue` and
    /// `--no-requeue`: a stronger source of either one keeps it from applying to both.
    pub(crate) fn offer_either(&mut self, ids: &[&str], source: Source) -> bool {
        let wins = ids.iter().all(|id| self.get(id) < source);
        if wins {
            self.0.extend(ids.iter().map(|id| (id.to_string(), source)));
        }
        wins
    }
}

/// Which of the options that exclude each other survive, by Slurm's rule: an explicit one drops the
/// environment's, and two explicit ones, or two from the environment, are an error. Each case has
/// its own message, to name what the user set.
pub(crate) fn surviving(
    sources: &[Source],
    explicit_conflict: &str,
    env_conflict: &str,
) -> Result<Vec<bool>> {
    let explicit = sources.iter().filter(|source| source.is_explicit()).count();
    let env = sources
        .iter()
        .filter(|source| **source == Source::Env)
        .count();
    if explicit > 1 {
        bail!("{explicit_conflict}");
    }
    if explicit == 0 && env > 1 {
        bail!("{env_conflict}");
    }
    Ok(sources
        .iter()
        .map(|source| match source {
            Source::Default => false,
            Source::Cli | Source::Directive => true,
            Source::Env => explicit == 0,
        })
        .collect())
}

/// Parses `argv` into the arguments of a command and the source of each.
pub(crate) fn parse<A>(argv: &[impl AsRef<str>]) -> clap::error::Result<(A, Sources)>
where
    A: CommandFactory + FromArgMatches,
{
    let mut argv: Vec<String> = argv.iter().map(|arg| arg.as_ref().to_owned()).collect();
    loop {
        let error = match A::command().try_get_matches_from(&argv) {
            Ok(matches) => return Ok((A::from_arg_matches(&matches)?, Sources::of::<A>(&matches))),
            Err(error) => error,
        };
        // clap stops at the first option it does not know, so never at a word of the command.
        let attached = argv.iter_mut().find(|arg| is_attached_immediate(arg));
        match attached {
            Some(arg) if error.kind() == ErrorKind::UnknownArgument => arg.insert(2, '='),
            _ => return Err(error),
        }
    }
}

/// Slurm's `-I60`, which clap reads as three options and only takes as `-I=60`.
fn is_attached_immediate(arg: &str) -> bool {
    let seconds = arg.strip_prefix("-I").unwrap_or_default();
    !seconds.is_empty() && seconds.bytes().all(|byte| byte.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sbatch::SbatchArgs;
    use crate::srun::SrunArgs;

    /// Slurm spells the short form `-I60`. What follows the command is the command's own.
    #[test]
    fn immediate_takes_only_seconds_that_are_attached() {
        for (line, seconds, command) in [
            ("srun true", None, "true"),
            ("srun -I true", Some(1), "true"),
            ("srun -I 60", Some(1), "60"),
            ("srun --immediate true", Some(1), "true"),
            ("srun --immediate=60 true", Some(60), "true"),
            ("srun -I60 true", Some(60), "true"),
            ("srun -I5 -I60 true", Some(60), "true"),
            ("srun grep -I5 x", None, "grep -I5 x"),
            ("srun -I60 grep -I5 x", Some(60), "grep -I5 x"),
        ] {
            let argv: Vec<&str> = line.split(' ').collect();
            let (args, _) = parse::<SrunArgs>(&argv).expect(line);
            let parsed = (args.wait.immediate, args.command.join(" "));
            assert_eq!(parsed, (seconds, command.to_owned()), "{line}");
        }
        for line in ["srun -Isoon true", "srun -I60 --bogus true -I5"] {
            let argv: Vec<&str> = line.split(' ').collect();
            parse::<SrunArgs>(&argv).expect_err(line);
        }
    }

    fn sources(argv: &[&str]) -> Sources {
        parse::<SbatchArgs>(argv).expect("valid arguments").1
    }

    #[test]
    fn only_what_was_typed_comes_from_the_command_line() {
        let sources = sources(&["sbatch", "-N2", "job.sh"]);
        assert_eq!(sources.get("nodes"), Source::Cli);
        assert_eq!(sources.get("mpi"), Source::Default, "it has a default");
        assert_eq!(sources.get("partition"), Source::Default);
    }

    #[test]
    fn a_stronger_source_keeps_the_option() {
        let mut sources = sources(&["sbatch", "-N2", "job.sh"]);
        assert!(!sources.offer("nodes", Source::Env));
        assert!(sources.offer("mem", Source::Directive));
        assert!(sources.offer("mem", Source::Env));
        assert!(!sources.offer("mem", Source::Directive));
        assert_eq!(sources.get("mem"), Source::Env);
    }

    #[test]
    fn either_spelling_of_a_choice_settles_it() {
        let mut sources = sources(&["sbatch", "--no-requeue", "job.sh"]);
        assert!(!sources.offer_either(&["requeue", "no_requeue"], Source::Directive));
        assert_eq!(sources.get("requeue"), Source::Default);
        assert!(sources.offer_either(&["nodelist", "nodefile"], Source::Directive));
        assert_eq!(sources.get("nodefile"), Source::Directive);
    }

    #[test]
    fn an_explicit_option_drops_the_environments() {
        use Source::{Cli, Default, Directive, Env};
        let survivors = |sources: &[Source]| surviving(sources, "typed twice", "set twice");
        assert_eq!(survivors(&[Env, Directive]).unwrap(), [false, true]);
        assert_eq!(
            survivors(&[Cli, Default, Env]).unwrap(),
            [true, false, false]
        );
        assert_eq!(survivors(&[Env, Default]).unwrap(), [true, false]);
        let error = |sources| survivors(sources).unwrap_err().to_string();
        assert_eq!(error(&[Cli, Directive]), "typed twice");
        assert_eq!(error(&[Default, Env, Env]), "set twice");
    }
}
