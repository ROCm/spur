#!/bin/bash
# Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
# SPDX-License-Identifier: Apache-2.0

# Reference node-prolog step that clears the RDMA queue pairs of the job's AMD AI NICs
# with nicctl. Not run by prolog.sh: provision it on purpose and adapt it to the platform.

# shellcheck source=/dev/null
source "${SPUR_HOOKS:-/opt/spur/hooks}/common-env.sh"

# Defaults again here: a site may keep a common-env.sh from before these existed.
: "${SPUR_NIC_QP_CLEAR_REQUIRED:=1}" "${SPUR_HOOK_NIC_TIMEOUT:=20}" "${SPUR_NIC_LOCK:=/run/lock/spur-nic-qp.lock}"
LOGFILE="${SPUR_PROLOG_LOG:-/var/log/spur/prolog.log}"
NICCTL="${SPUR_NICCTL:-nicctl}"

# Logging is best-effort: a full or read-only log must not decide the job's fate.
log() {
    { printf '[%s] nic-prolog JobID=%s: %s\n' "$(date '+%Y-%m-%d %H:%M:%S')" "${SPUR_JOB_ID:-?}" "$*" >>"$LOGFILE"; } 2>/dev/null || true
}

fail() {
    log "ERROR: $*"
    [[ "$SPUR_NIC_QP_CLEAR_REQUIRED" == 0 ]] && exit 0
    echo "nic-prolog: $*" >&2
    exit 1
}

mkdir -p "$(dirname "$LOGFILE")" 2>/dev/null || true

bdfs=()
for list in "${PCIDEVICE_AMD_COM_NIC:-}" "${PCIDEVICE_AMD_COM_VNIC:-}"; do
    IFS=, read -ra items <<<"$list"
    for bdf in "${items[@]}"; do
        bdf=${bdf,,}
        [[ -n "$bdf" ]] && bdfs+=("$bdf")
    done
done
((${#bdfs[@]})) || exit 0

# nicctl manages the card through its physical function, which a VM does not
# have; the device plugin skips hosts with the hypervisor flag for the same reason.
if grep -qw hypervisor "${SPUR_PROC_ROOT}/cpuinfo" 2>/dev/null; then
    log "skipped on a virtual machine: ${bdfs[*]}"
    exit 0
fi
for tool in "$NICCTL" python3 flock; do
    command -v "$tool" >/dev/null 2>&1 || fail "$tool not found; cannot clear queue pairs of ${bdfs[*]}"
done
for bdf in "${bdfs[@]}"; do
    [[ "$bdf" =~ ^[0-9a-f]{4}:[0-9a-f]{2}:[0-9a-f]{2}\.[0-7]$ ]] || fail "malformed NIC PCI address '$bdf'"
done

# One node-wide lock, so overlapping prologs never run nicctl at the same time.
{ exec 9>>"$SPUR_NIC_LOCK"; } 2>/dev/null || fail "cannot open lock $SPUR_NIC_LOCK"
flock -w "$SPUR_HOOK_NIC_TIMEOUT" 9 || fail "timed out after ${SPUR_HOOK_NIC_TIMEOUT}s waiting for $SPUR_NIC_LOCK"

# Only stdout is JSON; stderr is kept for the error message.
errfile=$(mktemp)
trap 'rm -f "$errfile"' EXIT
cards=$(run_to "$SPUR_HOOK_NIC_TIMEOUT" "$NICCTL" show card device -j 2>"$errfile") ||
    fail "nicctl show card device failed: $(head -c 300 "$errfile")"

# One "<bdf> <lif>" line per requested address; the LIF is "-" when nicctl has
# none for it and "!" when it has several.
mapping=$(python3 -c '
import json, re, sys
def norm(bdf):
    bdf = bdf.strip().lower()
    return "0000:" + bdf if re.fullmatch(r"[0-9a-f]{2}:[0-9a-f]{2}\.[0-7]", bdf) else bdf
lifs = {}
for nic in json.load(sys.stdin).get("nic") or []:
    for lif in nic.get("lif") or []:
        bdf = norm(lif.get("ethernet_controller_bdf") or "")
        if bdf:
            lifs.setdefault(bdf, []).append(lif.get("id") or "")
for bdf in sys.argv[1:]:
    ids = lifs.get(bdf, [])
    print(bdf, ids[0] if len(ids) == 1 and ids[0] else ("!" if len(ids) > 1 else "-"))
' "${bdfs[@]}" <<<"$cards") || fail "cannot parse nicctl show card device output"

# Every NIC is checked before any is cleared, so a refusal leaves all of them as found.
targets=()
while read -r bdf lif; do
    [[ "$lif" == - ]] && fail "nicctl reports no LIF for NIC $bdf"
    [[ "$lif" == ! ]] && fail "nicctl reports more than one LIF for NIC $bdf"
    # The id goes to nicctl as one argument; a leading dash would read as an option.
    [[ "$lif" =~ ^[0-9A-Za-z][0-9A-Za-z_.:-]*$ ]] || fail "unexpected LIF id '$lif' for $bdf"
    targets+=("$bdf $lif")
done <<<"$mapping"

clear_lif() {
    local bdf=$1 lif=$2 out rc=0
    out=$(run_to "$SPUR_HOOK_NIC_TIMEOUT" "$NICCTL" clear rdma internal queue-pair --lif "$lif" 2>&1) || rc=$?
    if [[ $rc -ne 0 || "$out" != *": Successful"* ]]; then
        log "ERROR: queue-pair clear failed for $bdf (lif $lif): ${out:0:300}"
        return 1
    fi
    log "cleared queue pairs of $bdf (lif $lif)"
}

failed=0
for target in "${targets[@]}"; do
    read -r bdf lif <<<"$target"
    clear_lif "$bdf" "$lif" || failed=1
done
((failed)) && fail "queue-pair clear failed for at least one NIC (see $LOGFILE)"
exit 0
