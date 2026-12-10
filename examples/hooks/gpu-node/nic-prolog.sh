#!/bin/bash
# Copyright (c) 2026 Advanced Micro Devices, Inc. All rights reserved.
# SPDX-License-Identifier: Apache-2.0

# Clear the RDMA queue pairs of each AMD AI NIC the job holds on this node, so
# queue pairs a previous job left behind are not associated with this one.
# Same steps as the AMD network device plugin: map each NIC's PCI address to
# its LIF with `nicctl show card device -j`, then run
# `nicctl clear rdma internal queue-pair --lif <uuid>` per LIF.
#
# Spur passes the job's NIC PCI addresses as PCIDEVICE_AMD_COM_NIC and
# PCIDEVICE_AMD_COM_VNIC. Tunables (SPUR_NIC_QP_CLEAR, SPUR_NIC_QP_CLEAR_REQUIRED,
# SPUR_HOOK_NIC_TIMEOUT) are in common-env.sh.

# shellcheck source=/dev/null
source "${SPUR_HOOKS:-/opt/spur/hooks}/common-env.sh"

# Defaults again here: a site may keep a common-env.sh from before these existed.
: "${SPUR_NIC_QP_CLEAR:=1}" "${SPUR_NIC_QP_CLEAR_REQUIRED:=1}" "${SPUR_HOOK_NIC_TIMEOUT:=20}"
LOGFILE="${SPUR_PROLOG_LOG:-/var/log/spur/prolog.log}"
NICCTL="${SPUR_NICCTL:-nicctl}"

log() {
    printf '[%s] nic-prolog JobID=%s: %s\n' "$(date '+%Y-%m-%d %H:%M:%S')" "${SPUR_JOB_ID:-?}" "$*" >>"$LOGFILE"
}

fail() {
    log "ERROR: $*"
    [[ "$SPUR_NIC_QP_CLEAR_REQUIRED" == 0 ]] && exit 0
    echo "nic-prolog: $*" >&2
    exit 1
}

mkdir -p "$(dirname "$LOGFILE")"
[[ "$SPUR_NIC_QP_CLEAR" == 0 ]] && exit 0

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
command -v "$NICCTL" >/dev/null 2>&1 || {
    log "skipped, $NICCTL not installed: ${bdfs[*]}"
    exit 0
}
command -v python3 >/dev/null 2>&1 || fail "python3 is needed to read nicctl output"
for bdf in "${bdfs[@]}"; do
    [[ "$bdf" =~ ^[0-9a-f]{4}:[0-9a-f]{2}:[0-9a-f]{2}\.[0-7]$ ]] || fail "malformed NIC PCI address '$bdf'"
done

# Only stdout is JSON; stderr is kept for the error message.
errfile=$(mktemp)
trap 'rm -f "$errfile"' EXIT
cards=$(run_to "$SPUR_HOOK_NIC_TIMEOUT" "$NICCTL" show card device -j 2>"$errfile") ||
    fail "nicctl show card device failed: $(head -c 300 "$errfile")"

# One "<bdf> <lif-uuid>" line per requested address, "<bdf> -" when nicctl has no LIF for it.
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
            lifs[bdf] = lif.get("id") or ""
for bdf in sys.argv[1:]:
    print(bdf, lifs.get(bdf) or "-")
' "${bdfs[@]}" <<<"$cards") || fail "cannot parse nicctl show card device output"

# Every NIC is checked before any is cleared, so a refusal leaves all of them as found.
targets=()
while read -r bdf lif; do
    [[ "$lif" == - ]] && fail "nicctl reports no LIF for NIC $bdf"
    # The LIF id comes from nicctl output and is passed to nicctl as one argument;
    # accept only a UUID so nothing else can reach the command line.
    [[ "$lif" =~ ^[0-9a-fA-F]{8}(-[0-9a-fA-F]{4}){3}-[0-9a-fA-F]{12}$ ]] || fail "unexpected LIF id '$lif' for $bdf"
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

pids=()
for target in "${targets[@]}"; do
    read -r bdf lif <<<"$target"
    clear_lif "$bdf" "$lif" &
    pids+=($!)
done

failed=0
for pid in "${pids[@]}"; do
    wait "$pid" || failed=1
done
((failed)) && fail "queue-pair clear failed for at least one NIC (see $LOGFILE)"
exit 0
