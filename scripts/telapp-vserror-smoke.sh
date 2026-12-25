#!/usr/bin/env bash
# ADR-121 T6: a virtual SError while the EL0 telemetry collector /telapp runs.
# Stock QEMU `-M virt,virtualization=on` (cortex-a76, FEAT_RAS) + the ADR-111
# EL2 shim. The opt-in `telapp-vserror` build reads FAT /wvseat
# `<k> <syndrome>` and asks the shim for VSESR_EL2 = syndrome and then
# HCR_EL2.VSE at point k of the /telapp run (k = 0 just before the ERET into
# the app, k >= 1 right after the body of the app's k-th public SVC), the
# ADR-114 R3c mechanism. /workapp is not armed in this build.
#
# Every image starts with the previous /telout: the T4 golden /telout (248 B),
# written by a first boot of the same build. The negative runs send the T5
# `duplicate` script (8 datagrams), whose /telout (89 B) differs from it.
#  - contain rows, AET UER (0xc11): k=15 (right after the fs_write that
#    appends the stored samples to /telstg) and k=47 (right after the
#    fs_write of /teltmp, before fs_sync and the rename). Exactly one
#    `exception: serror contained ...; app killed`, the slot records
#    killed=true, previous /telout byte for byte, guest goes on.
#  - park row, AET UC (0x11) at k=47: `exception: serror pending ...; hard
#    stop`, previous /telout byte for byte, kernel parked (fail closed).
#  - clean row: no /wvseat, the run writes the duplicate-script /telout.
# CTOS_TVSE_REPEAT=N repeats each row N times (default 5).
# Opt-in: not part of qemu-smoke.sh.
set -euo pipefail
ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
cd "$ROOT"
export PYTHONDONTWRITEBYTECODE=1
REPS="${CTOS_TVSE_REPEAT:-5}"
T="${CTOS_TVSE_TIMEOUT:-60}"
SHIM="$ROOT/tools/el2-shim/target/aarch64-unknown-none/release/el2-shim"
if [ "${CTOS_TVSE_NO_BUILD:-0}" != 1 ]; then
    (cd tools/el2-shim && cargo build --release)
    cargo build
    cargo build --features telapp-vserror --target-dir target/telapp-vserror
fi
ELF="$ROOT/target/telapp-vserror/aarch64-ctos/debug/ctos"
CHK="$ROOT/scripts/adr121-t6-check.py"
DUP="$ROOT/tests/fixtures/adr121/t5/duplicate"
WORK=$(mktemp -d /tmp/ctos-tvse-XXXXXX)
trap 'rm -rf "$WORK"' EXIT
boot() { # boot IMG LOG SCRIPT
    CTOS_BLK_KEEP=1 CTOS_BLK_IMAGE="$1" CTOS_TEL_SCRIPT="$3" CTOS_TEL_PACE_S=0 \
    CTOS_QEMU_MACHINE=virt,virtualization=on CTOS_QEMU_EXTRA="-device loader,file=$SHIM,cpu-num=0" \
    CTOS_QEMU_STOP_AT="read,write,same-va||; hard stop" CTOS_QEMU_TIMEOUT="$T" \
        python3 scripts/qemu-serial-inject.py "$ELF" >"$2" 2>&1 || true
    tr -d '\r' <"$2" >"${2%.log}.ser"
}
python3 scripts/mkfat16.py --app target/hello-libctos.elf --app2 target/fs-libctos.elf \
    --app3 target/fat-libctos.elf --app4 target/yield-libctos.elf --app5 target/net-libctos.elf \
    --app6 target/udp-libctos.elf --app7 target/mkdir-libctos.elf --app8 target/tcp-libctos.elf \
    --app9 target/work-libctos.elf --workin tests/fixtures/adr114/workin --stale-work \
    --telapp target/tel-libctos.elf "$WORK/prev.img" >/dev/null
boot "$WORK/prev.img" "$WORK/prev.log" tests/fixtures/adr121/telscript
python3 scripts/mkfat16.py --check-telout tests/fixtures/adr121/telout "$WORK/prev.img" >/dev/null \
    || { echo "telapp-vserror: FAIL could not write the previous /telout" >&2; exit 1; }
fail=0
# Clean row: no /wvseat.
cp "$WORK/prev.img" "$WORK/clean.img"
boot "$WORK/clean.img" "$WORK/clean.log" "$DUP"
if grep -aq '^tel: ok ok=3 rejected=0 dup=4 lost=0 ' "$WORK/clean.ser" && grep -aq '^telapp: ok$' "$WORK/clean.ser" \
    && ! grep -aq 'virtual serror ask\|exception: serror' "$WORK/clean.ser" && grep -aq '^t2t: ok ' "$WORK/clean.ser"; then
    echo "telapp-vserror: clean row ok (no /wvseat: tel: ok ok=3 rejected=0 dup=4 lost=0, no virtual SError)"
else
    echo "telapp-vserror: FAIL clean row" >&2; fail=1
fi
row() { # row MODE K SYN
    local mode=$1 k=$2 syn=$3 i=1 ok=0 out
    while [ "$i" -le "$REPS" ]; do
        local n="$WORK/$mode-$k-$i"
        cp "$WORK/prev.img" "$n.img"
        python3 "$CHK" put-seat "$n.img" "$k $syn"
        cp "$n.img" "$n.prev"
        boot "$n.img" "$n.log" "$DUP"
        if out=$(python3 "$CHK" "$mode" "$n.ser" "$n.img" "$n.prev" 2>&1); then
            ok=$((ok + 1))
            echo "telapp-vserror: ${out#adr121-t6-check: } (repeat $i/$REPS)"
        else
            echo "telapp-vserror: FAIL $mode k=$k syn=$syn repeat $i: $out" >&2
            grep -a 'serror\|^tel\|^telapp' "$n.ser" >&2 || true
            fail=1
        fi
        i=$((i + 1))
    done
    echo "telapp-vserror: $mode k=$k syn=$syn passed $ok/$REPS"
}
row vserror 15 0xc11
row vserror 47 0xc11
row vserror-park 47 0x11
# Negative controls on the last k=47 contain run and the park run:
# 1. previous /telout changed by one byte must fail.
n="$WORK/vserror-47-$REPS"
cp "$n.img" "$WORK/nc1.img"
python3 - "$WORK/nc1.img" <<'PY' || { echo "telapp-vserror: negative control 1 could not change /telout" >&2; exit 1; }
import sys
p = sys.argv[1]
d = open(p, "rb").read()
old = b"seq=2 id=2 value=42\n"
if d.count(old) != 1:
    sys.exit(1)
open(p, "wb").write(d.replace(old, b"seq=2 id=2 value=43\n"))
PY
if python3 "$CHK" vserror "$n.ser" "$WORK/nc1.img" "$n.prev" >/dev/null 2>&1; then
    echo "telapp-vserror: FAIL negative control 1: a changed previous /telout passed" >&2; fail=1
fi
# 2. the contained line removed must fail.
grep -a -v '^exception: serror contained' "$n.ser" >"$WORK/nc2.ser"
if python3 "$CHK" vserror "$WORK/nc2.ser" "$n.img" "$n.prev" >/dev/null 2>&1; then
    echo "telapp-vserror: FAIL negative control 2: a run without the contained line passed" >&2; fail=1
fi
# 3. serial cut right after the /telapp lines, host lines kept, must fail.
python3 - "$n.ser" "$WORK/nc3.ser" <<'PY'
import sys
lines = open(sys.argv[1], "rb").read().split(b"\n")
idx = max(i for i, l in enumerate(lines) if l.startswith(b"telapp: ok") or l.startswith(b"telapp: probe missed"))
host = [l for l in lines[idx + 1:] if l.startswith((b"hostfwd-client:", b"udp-in-client:", b"udp-in3-client:", b"tel-client:"))]
open(sys.argv[2], "wb").write(b"\n".join(lines[:idx + 1] + host) + b"\n")
PY
if python3 "$CHK" vserror "$WORK/nc3.ser" "$n.img" "$n.prev" >/dev/null 2>&1; then
    echo "telapp-vserror: FAIL negative control 3: a serial log cut after the /telapp lines passed" >&2; fail=1
fi
# 4. the park run checked as a contain row must fail.
p="$WORK/vserror-park-47-$REPS"
if python3 "$CHK" vserror "$p.ser" "$p.img" "$p.prev" >/dev/null 2>&1; then
    echo "telapp-vserror: FAIL negative control 4: the park run passed the contain checker" >&2; fail=1
fi
[ "$fail" = 0 ] || { echo "telapp-vserror: FAILED" >&2; exit 1; }
echo "telapp-vserror: negative controls ok (changed previous /telout, missing contained line, serial cut after the /telapp lines, park run as contain row: all rejected)"
echo "telapp-vserror: ok"
