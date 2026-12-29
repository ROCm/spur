// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! `--switches=count[@time]` for sbatch, salloc and srun.

use anyhow::{Context, Result};
use spur_core::job::SwitchRequest;

/// One source's `--switches` fields. Slurm keeps the count and the wait as
/// separate options, so a source may set either and fills only what a higher
/// source left unset.
#[derive(Default)]
struct Fields {
    count: Option<String>,
    wait: Option<String>,
}

impl Fields {
    fn of(value: Option<&str>) -> Self {
        let Some(value) = value else {
            return Self::default();
        };
        let (count, wait) = match value.split_once('@') {
            Some((count, wait)) => (count, Some(wait)),
            None => (value, None),
        };
        Self {
            count: Some(count.to_string()),
            wait: wait.map(str::to_string),
        }
    }

    fn or(self, lower: Self) -> Self {
        Self {
            count: self.count.or(lower.count),
            wait: self.wait.or(lower.wait),
        }
    }

    /// A wait without a count requests nothing.
    fn render(self) -> Option<String> {
        let count = self.count?;
        Some(match self.wait {
            Some(wait) => format!("{count}@{wait}"),
            None => count,
        })
    }
}

/// Resolve `--switches` field by field: the command line, then the `*_REQ_SWITCH` and
/// `*_WAIT4SWITCH` variables, then a script's directive. All at once, because a wait that one
/// source sets can go with the count of another.
pub fn resolve(
    cli: Option<&str>,
    count_vars: &[&str],
    wait_vars: &[&str],
    directive: Option<&str>,
) -> Option<String> {
    let env = Fields {
        count: crate::env_defaults::env_first(count_vars),
        wait: crate::env_defaults::env_first(wait_vars),
    };
    Fields::of(cli).or(env).or(Fields::of(directive)).render()
}

pub fn parse(value: Option<&str>) -> Result<Option<SwitchRequest>> {
    let request = value.map(SwitchRequest::parse).transpose();
    request
        .map_err(anyhow::Error::msg)
        .context("--switches expects count[@time]")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_count_and_optional_wait() {
        let read = |value| {
            let request = parse(Some(value)).unwrap().unwrap();
            (request.count, request.max_wait_secs)
        };
        assert!(parse(None).unwrap().is_none());
        assert_eq!(read("2"), (2, None));
        assert_eq!(read("1@10:00"), (1, Some(600)));
        assert_eq!(read("3@1-00:00:00"), (3, Some(86_400)));
        for bad in ["0", "x", "2@soon", "@5"] {
            assert!(parse(Some(bad)).is_err(), "{bad}");
        }
    }
}
