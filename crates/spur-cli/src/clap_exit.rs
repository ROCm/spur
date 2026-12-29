// Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Terminate argument parsing through clap instead of `anyhow`.
//!
//! Clap reports `--help` as an `Err(clap::Error)`. Propagating that error with
//! `?` turns it into an `anyhow::Error`, which `main` prints as
//! `Error: <help text>` on stderr and exits with code 1. Routing it through
//! `clap::Error::exit` instead prints help to stdout with code 0, and genuine
//! parse errors to stderr with code 2 — matching every standard CLI.
//!
//! `--version` is not registered on the subcommand parsers, so it is not
//! handled here; the top-level `spur --version` path lives in `main`.

use clap::error::ErrorKind;
use clap::Parser;

/// Parse a clap `Parser`, exiting cleanly on `--help` or parse errors.
pub fn parse_or_exit<T: Parser>(args: &[String]) -> T {
    T::try_parse_from(args).unwrap_or_else(|e| e.exit())
}

/// An error found after parsing, for a caller that exits with it like with one of clap's own.
pub fn usage_error(kind: ErrorKind, error: anyhow::Error) -> clap::Error {
    clap::Error::raw(kind, format!("{error}\n"))
}
