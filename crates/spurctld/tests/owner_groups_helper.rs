// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The controller's group lookup child, run as the real binary.

use std::process::Command;

const MARKER: &str = "--owner-groups";

fn spurctld() -> Command {
    Command::new(env!("CARGO_BIN_EXE_spurctld"))
}

#[test]
fn the_helper_prints_a_json_array_of_groups_for_root() {
    let output = spurctld().args([MARKER, "root"]).output().expect("run");

    assert!(output.status.success(), "{:?}", output.status);
    serde_json::from_slice::<Vec<String>>(&output.stdout)
        .expect("stdout is a JSON array of strings");
}

#[test]
fn the_helper_without_a_user_fails_with_a_message() {
    let output = spurctld().arg(MARKER).output().expect("run");

    assert!(!output.status.success());
    assert!(!output.stderr.is_empty());
}

#[test]
fn the_helper_is_not_advertised_in_help() {
    let output = spurctld().arg("--help").output().expect("run");

    let help = String::from_utf8_lossy(&output.stdout);
    assert!(help.contains("Usage"), "{help}");
    assert!(!help.contains(MARKER), "{help}");
}
