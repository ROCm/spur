// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! `--switches=count[@time]` for sbatch, salloc and srun.

use anyhow::{Context, Result};
use clap::ArgMatches;
use spur_core::job::SwitchRequest;

/// Fill `--switches` from the `*_REQ_SWITCH` / `*_WAIT4SWITCH` variables Slurm
/// reads when the option is not on the command line.
pub fn apply_env(
    matches: &ArgMatches,
    target: &mut Option<String>,
    count_vars: &[&str],
    wait_vars: &[&str],
) {
    if crate::env_defaults::was_cli_set(matches, "switches") {
        return;
    }
    let Some(count) = crate::env_defaults::env_first(count_vars) else {
        return;
    };
    *target = Some(match crate::env_defaults::env_first(wait_vars) {
        Some(wait) => format!("{count}@{wait}"),
        None => count,
    });
}

/// The proto `req_switch` and `wait4switch` fields for a `--switches` value.
pub fn to_proto(value: Option<&str>) -> Result<(u32, Option<u32>)> {
    let Some(value) = value else {
        return Ok((0, None));
    };
    let request = SwitchRequest::parse(value)
        .map_err(anyhow::Error::msg)
        .context("--switches expects count[@time]")?;
    Ok((request.count, request.max_wait_secs))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_count_and_optional_wait() {
        assert_eq!(to_proto(None).unwrap(), (0, None));
        assert_eq!(to_proto(Some("2")).unwrap(), (2, None));
        assert_eq!(to_proto(Some("1@10:00")).unwrap(), (1, Some(600)));
        assert_eq!(to_proto(Some("3@1-00:00:00")).unwrap(), (3, Some(86_400)));
        for bad in ["0", "x", "2@soon", "@5"] {
            assert!(to_proto(Some(bad)).is_err(), "{bad}");
        }
    }
}
