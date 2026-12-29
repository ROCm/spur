// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Text a test pins in `testdata/`, so that a change to it shows up in review.

use std::collections::BTreeSet;
use std::path::PathBuf;

fn path(file: &str) -> PathBuf {
    [env!("CARGO_MANIFEST_DIR"), "testdata", file]
        .iter()
        .collect()
}

/// Fails with the lines that differ from `testdata/<file>`.
pub(crate) fn check(file: &str, actual: &str) {
    let expected = std::fs::read_to_string(path(file)).unwrap_or_default();
    if actual == expected {
        return;
    }
    let (old, new): (BTreeSet<&str>, BTreeSet<&str>) =
        (expected.lines().collect(), actual.lines().collect());
    let gone = old.difference(&new).map(|line| format!("- {line}\n"));
    let added = new.difference(&old).map(|line| format!("+ {line}\n"));
    panic!(
        "{file} changed. If you meant to change it, run\n  \
         cargo test -p spur-cli --bin spur bless -- --ignored\n{}",
        gone.chain(added).collect::<String>()
    );
}

pub(crate) fn bless(file: &str, actual: &str) {
    std::fs::write(path(file), actual).expect("testdata is writable");
}
