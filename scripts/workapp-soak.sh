#!/usr/bin/env bash
# ADR-114 R4 (opt-in on-prem soak): runs the 1,000-iteration consecutive soak
# and 20 restart-recovery cycles (cargo test --features worksoak-1000) on QEMU virt.
#
# Not run in default CI (CI runs the 100-iteration soak + 20 restart cycles
# inside scripts/qemu-smoke.sh). QEMU virt TCG only, not real hardware.

set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

SOAK_TIMEOUT_SECS="${CTOS_SOAK_TIMEOUT:-600}"
echo "workapp-soak: running 1,000-run soak + 20 restart cycles (timeout ${SOAK_TIMEOUT_SECS}s)"
log=$(mktemp)
trap 'rm -f "$log"' EXIT

set +e
timeout "$SOAK_TIMEOUT_SECS" cargo test --features worksoak-1000 -- --nocapture > "$log" 2>&1
ec=$?
set -e

if [ "$ec" -ne 0 ]; then
    tail -n 60 "$log" >&2
    echo "workapp-soak: cargo test --features worksoak-1000 failed (exit $ec)" >&2
    exit "$ec"
fi

if grep -q -E 'worksoak: (soak|restart) FAIL' "$log"; then
    grep -E 'worksoak: (soak|restart) FAIL' "$log" >&2
    echo "workapp-soak: reported a soak or restart failure" >&2
    exit 1
fi

for re in \
    'worksoak: checkers reject frame-leak, handle-leak, cluster-leak, dirent-leak, fat-mirror, tmp-left, mismatch' \
    'worksoak: soak runs=1000 mismatches=0 frame_leaks=0 handle_leaks=0 cluster_leaks=0 dirent_leaks=0 fat_mirror_err=0 tmp_left=0' \
    'worksoak: restart cycles=([1-9][0-9]*) write_stop=[1-9][0-9]* read_err=[1-9][0-9]* stale_tmp=[1-9][0-9]* bad_input=[1-9][0-9]* recovered=\2 leaks=0'; do
    if ! grep -E -q "(^|[[:space:]])${re}[[:space:]]*\$" "$log"; then
        echo "workapp-soak: missing exact R4 line matching '$re'" >&2
        exit 1
    fi
done

echo "workapp-soak: ok ($(grep -E -o 'worksoak: soak runs=1000 [^[:cntrl:]]*' "$log" | head -n 1); $(grep -E -o 'worksoak: restart cycles=[0-9]+ [^[:cntrl:]]*' "$log" | head -n 1))"
