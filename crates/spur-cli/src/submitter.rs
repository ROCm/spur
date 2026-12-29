// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Who submits a job, from where and in what environment.

use std::collections::HashMap;
use std::path::PathBuf;

use anyhow::{Context, Result};
use spur_core::job_request::{JobRequest, Work};

#[derive(Debug, Clone)]
pub(crate) struct Submitter {
    pub(crate) user: String,
    pub(crate) uid: u32,
    pub(crate) gid: u32,
    /// Where the job starts.
    pub(crate) work_dir: String,
    pub(crate) environment: HashMap<String, String>,
}

impl Submitter {
    /// The user running `tool`, with this process's environment.
    pub(crate) fn current(tool: &str, work_dir: String) -> Result<Self> {
        Ok(Self {
            user: crate::interactive::current_user()?,
            uid: nix::unistd::getuid().as_raw(),
            gid: nix::unistd::getgid().as_raw(),
            work_dir,
            environment: crate::export_env::submission_env(tool),
        })
    }

    pub(crate) fn request(self, work: Work) -> JobRequest {
        let mut request = JobRequest::new(work);
        request.spec.user = self.user;
        request.spec.uid = self.uid;
        request.spec.gid = self.gid;
        request.spec.work_dir = self.work_dir;
        request.spec.environment = self.environment;
        request
    }

    /// Someone other than the user running the test.
    #[cfg(test)]
    pub(crate) fn alice() -> Self {
        Self {
            user: "alice".into(),
            uid: 1001,
            gid: 1002,
            work_dir: "/home/alice".into(),
            environment: [("PATH".into(), "/usr/bin".into())].into(),
        }
    }
}

/// Where the job starts: `--chdir`, else the directory the command runs in (`current`).
pub(crate) fn work_dir(
    chdir: Option<&str>,
    current: impl FnOnce() -> std::io::Result<PathBuf>,
) -> Result<String> {
    if let Some(dir) = chdir {
        return Ok(dir.to_owned());
    }
    let dir = current().context("cannot tell the current directory; name one with --chdir")?;
    Ok(dir.to_string_lossy().into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// As in a directory that was deleted under the shell.
    #[test]
    fn a_missing_current_directory_matters_only_without_chdir() {
        let gone = || Err(std::io::ErrorKind::NotFound.into());
        assert_eq!(work_dir(Some("/scratch"), gone).unwrap(), "/scratch");
        let err = work_dir(None, gone).unwrap_err().to_string();
        assert!(err.contains("--chdir"), "{err}");
    }
}
