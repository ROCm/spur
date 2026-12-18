// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Helpers shared by the unit tests of several modules.

use std::path::Path;

/// Written by a child process onto a fresh inode: a write handle held here
/// could be inherited by a process another test is forking, and executing
/// the script would then fail with ETXTBSY.
pub(crate) fn executable_script(body: &str) -> tempfile::TempPath {
    let path = tempfile::NamedTempFile::new().unwrap().into_temp_path();
    std::fs::remove_file(&path).unwrap();
    let status = std::process::Command::new("sh")
        .args([
            "-c",
            "printf '%s\\n' \"$1\" > \"$2\" && chmod 755 \"$2\"",
            "sh",
        ])
        .arg(format!("#!/bin/bash\n{body}"))
        .arg(&path)
        .status()
        .unwrap();
    assert!(status.success(), "writing the script failed: {status}");
    path
}

pub(crate) fn shell_path(path: &Path) -> String {
    shlex::try_quote(path.to_str().unwrap())
        .unwrap()
        .into_owned()
}
