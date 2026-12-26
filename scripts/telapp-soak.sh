#!/bin/sh
# ADR-121 T7: opt-in on-prem 1,000-run consecutive soak of /telapp under
# unchanged R4b/R4c caps (2 handles, 3 mapped pages, 200 CPU ticks, 65,536 B
# output). Builds with `--features telsoak-1000` (not in default features)
# and runs all 1,000 runs over real hostfwd=udp: in one QEMU boot.
# Default CI runs the 100-run soak (`--features telsoak-100`) in qemu-smoke.sh.
set -eu
ROOT=$(cd "$(dirname "$0")/.." && pwd)
cd "$ROOT"
export PYTHONDONTWRITEBYTECODE=1

RUNS="${CTOS_TEL_SOAK_RUNS:-1000}"
case "$RUNS" in
    100) FEAT="telsoak-100"; TIMEOUT="${CTOS_TEL_SOAK_TIMEOUT:-120}" ;;
    1000) FEAT="telsoak-1000"; TIMEOUT="${CTOS_TEL_SOAK_TIMEOUT:-600}" ;;
    *) echo "telapp-soak: CTOS_TEL_SOAK_RUNS must be 100 or 1000 (got $RUNS)" >&2; exit 2 ;;
esac

PACE="${CTOS_TEL_SOAK_PACE_S:-0}"
SETTLE="${CTOS_TEL_SOAK_SETTLE_S:-0.005}"
OUT_DIR="${CTOS_TEL_SOAK_OUT:-}"
if [ -n "$OUT_DIR" ]; then
    mkdir -p "$OUT_DIR"
    WORK="$OUT_DIR"
    CLEAN=0
else
    WORK=$(mktemp -d)
    CLEAN=1
    trap 'rm -rf "$WORK"' EXIT
fi

t_start=$(date +%s)
echo "telapp-soak: building /telapp and kernel (--features $FEAT)"
cargo build --features "$FEAT"
ELF="$ROOT/target/aarch64-ctos/debug/ctos"
TEL_ELF=$(find -L "$ROOT/target" -name tel-libctos -type f 2>/dev/null | head -n 1)
if [ -z "$TEL_ELF" ] || [ ! -f "$TEL_ELF" ]; then
    echo "telapp-soak: could not locate built tel-libctos ELF under target/" >&2
    exit 1
fi

SCRIPT="$WORK/soak.script"
awk '{ print; if ($0 == "end") exit }' "$ROOT/tests/fixtures/adr121/telscript" >"$SCRIPT"
IMG="$WORK/soak-${RUNS}.img"
python3 "$ROOT/scripts/mkfat16.py" --telapp "$TEL_ELF" "$IMG" >/dev/null

LOG="$WORK/soak-${RUNS}.log"
SER="$WORK/soak-${RUNS}.ser"
echo "telapp-soak: running $RUNS consecutive /telapp runs (pace=${PACE}s settle=${SETTLE}s timeout=${TIMEOUT}s)"
set +e
CTOS_BLK_KEEP=1 CTOS_BLK_IMAGE="$IMG" \
    CTOS_TEL_SCRIPT="$SCRIPT" \
    CTOS_TEL_REPEAT=1 CTOS_TEL_PACE_S="$PACE" CTOS_TEL_SETTLE_S="$SETTLE" \
    CTOS_QEMU_STOP_AT="t2t: ok asid-a=1 asid-b=2 va=0x80007000 read,write,same-va" \
    CTOS_QEMU_TIMEOUT="$TIMEOUT" \
    python3 "$ROOT/scripts/qemu-serial-inject.py" "$ELF" >"$LOG" 2>&1
set -e
tr -d '\r' <"$LOG" >"$SER"

CHK_OUT=$(python3 "$ROOT/scripts/adr121-t7-check.py" "$RUNS" "$SER" "$IMG" "$ROOT/tests/fixtures/adr121/telout")
t_end=$(date +%s)
echo "$CHK_OUT"
echo "telapp-soak: ok ($RUNS runs in $((t_end - t_start)) s)"
