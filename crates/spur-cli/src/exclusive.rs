// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! `--exclusive[=topo]` for sbatch, salloc and srun.

use clap::ArgMatches;

/// What `--exclusive` keeps to the job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exclusive {
    /// Whole nodes (bare `--exclusive`).
    Node,
    /// Whole nodes and the rest of their topology base blocks.
    Topo,
}

/// Parse an `--exclusive` value. Slurm's `user` and `mcs` modes are not
/// supported, so they fail instead of silently meaning something else.
pub fn parse(value: &str) -> Result<Exclusive, String> {
    match value.trim().to_ascii_lowercase().as_str() {
        "" => Ok(Exclusive::Node),
        "topo" => Ok(Exclusive::Topo),
        "user" | "mcs" => Err(format!(
            "--exclusive={value} is not supported; use --exclusive or --exclusive=topo"
        )),
        _ => Err(format!(
            "invalid --exclusive value '{value}'; use --exclusive or --exclusive=topo"
        )),
    }
}

/// Fill `--exclusive` from the environment when it is not on the command line:
/// `topo` selects topology exclusivity, any other true value whole nodes.
pub fn apply_env(matches: &ArgMatches, names: &[&str], target: &mut Option<Exclusive>) {
    if crate::env_defaults::was_cli_set(matches, "exclusive") {
        return;
    }
    if let Some(value) = crate::env_defaults::env_first(names) {
        if value.trim().eq_ignore_ascii_case("topo") {
            *target = Some(Exclusive::Topo);
            return;
        }
    }
    let mut node = target.is_some();
    crate::env_defaults::apply_flag(matches, "exclusive", names, &mut node);
    *target = node.then_some(target.unwrap_or(Exclusive::Node));
}

/// The proto `exclusive` and `exclusive_topo` fields.
pub fn to_proto(value: Option<Exclusive>) -> (bool, bool) {
    (value.is_some(), value == Some(Exclusive::Topo))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_bare_topo_and_refuses_other_modes() {
        assert_eq!(parse(""), Ok(Exclusive::Node));
        assert_eq!(parse("TOPO"), Ok(Exclusive::Topo));
        for unsupported in ["user", "mcs"] {
            assert!(parse(unsupported).unwrap_err().contains("not supported"));
        }
        assert!(parse("everything").is_err());
        assert_eq!(to_proto(None), (false, false));
        assert_eq!(to_proto(Some(Exclusive::Node)), (true, false));
        assert_eq!(to_proto(Some(Exclusive::Topo)), (true, true));
    }
}
