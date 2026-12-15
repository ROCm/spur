#!/bin/bash

# Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
# SPDX-License-Identifier: Apache-2.0

# Rejects direct reads of the flags a job's launch kind is derived from, so a
# kind-dependent decision goes through LaunchKind and the launch contract
# (crates/spur-core/src/launch_kind.rs, launch_contract.rs) instead of testing
# a flag in one layer.
#
# Flags a read of srun_job, interactive or pty on a spec (a receiver whose name
# ends in "spec"), and of srun_step_dispatch on anything but `self`: a Job's own
# methods decide with it. Skipped: assignments, asserts, test code (#[cfg(test)]
# items, tests/ directories, tests.rs files, the spur-tests crate), the ALLOWED
# sites below, and a line marked `// launch-kind-ok: <reason>`.
#
# Usage:
#   scripts/check-launch-kind.sh

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$REPO_ROOT"

# The kind's derivation, the contract's reference specs, and the places a spec is
# converted between its core and wire forms. `path` allows a file, `path:fn` one function.
ALLOWED=(
    crates/spur-core/src/launch_kind.rs
    crates/spur-core/src/launch_contract.rs
    crates/spurctld/src/server.rs:proto_to_job_spec
    crates/spurctld/src/server.rs:job_to_proto
    crates/spurctld/src/scheduler_loop.rs:dispatch_to_agent
    crates/spur-k8s/src/job_controller.rs:core_job_spec_to_proto
)

mapfile -t files < <(
    git ls-files -- 'crates/*.rs' |
        grep -Ev '^crates/spur-tests/|/tests/|/tests\.rs$|/benches/|/examples/'
)

violations="$(
    awk -v allowed="$(printf '%s\n' "${ALLOWED[@]}")" '
        BEGIN {
            n = split(allowed, entries, "\n")
            for (i = 1; i <= n; i++) if (entries[i] != "") ok[entries[i]] = 1
        }
        FNR == 1 { in_test = 0; pending = 0; fname = "" }
        in_test {
            if ($0 == test_end) in_test = 0
            next
        }
        # An item under #[cfg(test)] (after any more attributes or doc comments) ends at the
        # closing brace at its own indent, as rustfmt lays it out.
        pending {
            if (index($0, pend_indent "#[") == 1 || index($0, pend_indent "///") == 1) next
            pending = 0
            if (index($0, pend_indent) == 1 && substr($0, length(pend_indent) + 1, 1) ~ /[^ \t]/ \
                && $0 ~ /\{[ \t]*$/) {
                in_test = 1
                test_end = pend_indent "}"
                next
            }
        }
        /^[ \t]*#\[cfg\(test\)\]/ {
            match($0, /^[ \t]*/)
            pend_indent = substr($0, 1, RLENGTH)
            pending = 1
            next
        }
        {
            if (match($0, /(^|[^A-Za-z0-9_])fn [A-Za-z_][A-Za-z0-9_]*[ \t]*[(<]/)) {
                decl = substr($0, RSTART, RLENGTH)
                sub(/^.*fn /, "", decl)
                sub(/[ \t]*[(<]$/, "", decl)
                fname = decl
            }
            if ((FILENAME in ok) || ((FILENAME ":" fname) in ok)) next
            if ($0 ~ /\/\/ launch-kind-ok: [^ ]/) next
            if ($0 ~ /assert/) next
            if ($0 ~ /\.(srun_job|interactive|pty|srun_step_dispatch)[ \t]*=([^=]|$)/) next
            if ($0 ~ /spec\.(srun_job|interactive|pty)([^A-Za-z0-9_]|$)/ \
                || ($0 ~ /\.srun_step_dispatch([^A-Za-z0-9_]|$)/ \
                    && $0 !~ /self\.srun_step_dispatch/)) {
                sub(/^[ \t]+/, "")
                print FILENAME ":" FNR ": " $0
            }
        }
    ' "${files[@]}"
)"

echo "Checking for direct reads of job-kind flags..."
echo ""

if [ -n "$violations" ]; then
    echo "FAILED: direct reads of job-kind flags:"
    echo ""
    while IFS= read -r line; do
        echo "  $line"
    done <<< "$violations"
    echo ""
    echo "Decide through LaunchKind (spur-core launch_kind.rs) and add a launch contract row"
    echo "with conformance tests (launch_contract.rs). Where a raw read is right, end the line"
    echo "with '// launch-kind-ok: <reason>'."
    exit 1
fi

echo "No direct reads of job-kind flags."
