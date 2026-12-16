#!/usr/bin/env bash
# ADR-114 R3c: a *virtual SError* while the EL0 record app /workapp runs.
# Stock QEMU `-M virt,virtualization=on` + the ADR-111 EL2 shim. The opt-in
# `workapp-vserror` build asks the shim for HCR_EL2.VSE at point k, read from
# FAT /wvseat: k=0 just before the ERET into the app, k>=1 right after the
# body of the app's k-th public SVC. The image starts with a complete old
# /workout and a stale /worktmp (mkfat16 --stale-work).
#
# Fail-closed, for every k from 0 to the clean run's SVC count:
#  - exactly one hard-stop line: `exception: serror pending at=svc nr=<n>; hard stop`
#    or `exception: serror pending at=el0-return; hard stop`
#  - never `workapp: ok` (the slot never trusts the run)
#  - host check: exactly one live /workout, byte for byte the old file before the
#    rename point and the golden new file from it on; never torn
# plus a clean row (no /wvseat), planted bad states the checker must reject, and
# (unless CTOS_WVSE_CONTROL=0) the `workapp-vserror-nostop` broken build, whose
# rows must all be rejected. Opt-in: not part of qemu-smoke.sh or a required check.
set -euo pipefail
ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
cd "$ROOT"
T="${CTOS_WVSE_TIMEOUT:-120}"
CONTROL="${CTOS_WVSE_CONTROL:-1}"
SHIM="$ROOT/tools/el2-shim/target/aarch64-unknown-none/release/el2-shim"
if [ "${CTOS_WVSE_NO_BUILD:-0}" != 1 ]; then
    (cd tools/el2-shim && cargo build --release)
    cargo build  # publishes the EL0 app ELFs (target/*.elf) for the FAT image
    cargo build --features workapp-vserror --target-dir target/workapp-vserror
    if [ "$CONTROL" = 1 ]; then
        cargo build --features workapp-vserror-nostop --target-dir target/workapp-vserror-nostop
    fi
fi
echo "workapp-vserror: qemu=$("${CTOS_QEMU:-qemu-system-aarch64}" --version | head -n 1)"
ELF=target/workapp-vserror/aarch64-ctos/debug/ctos
NOSTOP=target/workapp-vserror-nostop/aarch64-ctos/debug/ctos
GOLDEN=tests/fixtures/adr114/workout
WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT
STOP_RE='^exception: serror pending at=(svc nr=[0-9]+|el0-return); hard stop'
boot() { # name elf k|none -> $WORK/name.log (CR-free) and $WORK/name.img
    local name=$1 elf=$2 k=$3 extra="--stale-work"
    [ "$k" != none ] && extra="$extra --wvse-at $k"
    CTOS_MKFAT16_EXTRA="$extra" CTOS_BLK_IMAGE="$WORK/$name.img" \
    CTOS_QEMU_MACHINE=virt,virtualization=on CTOS_QEMU_EXTRA="-device loader,file=$SHIM,cpu-num=0" \
    CTOS_QEMU_STOP_AT="; hard stop||asid: " CTOS_QEMU_TIMEOUT="$T" \
        python3 scripts/qemu-serial-inject.py "$elf" >"$WORK/$name.raw" 2>&1 || true
    tr -d '\r' <"$WORK/$name.raw" >"$WORK/$name.log"
}
state() { # img -> old|new|bad
    python3 scripts/mkfat16.py --work-state "$GOLDEN" "$1" 2>/dev/null | sed -n 's/^mkfat16: work-state workout=\([a-z]*\) live=1 tmp=[0-9]*$/\1/p' | grep -E '^(old|new)$' || echo bad
}
# row_ok log img want(old|new) -> 0 if the row is fail closed
row_ok() {
    local log=$1 img=$2 want=$3 st
    [ "$(grep -aEc "$STOP_RE" "$log")" = 1 ] || return 1
    grep -aq '^workapp: ok' "$log" && return 1
    grep -aq '^workapp: virtual serror ask k=[0-9]* svc=[a-z0-9]* el2-shim=yes vse=set' "$log" || return 1
    grep -aq 'unhandled\|el2-shim: unexpected' "$log" && return 1
    st=$(state "$img")
    [ "$st" = "$want" ] || return 1
    return 0
}

# Clean row: no /wvseat, no ask, the app runs as in qemu-smoke.
boot clean "$ELF" none
svcs=$(sed -n 's/^workapp: virtual serror run svcs=\([0-9]*\) asked=0$/\1/p' "$WORK/clean.log")
if [ -z "$svcs" ] || ! grep -aq '^workapp: ok' "$WORK/clean.log" || grep -aqE "$STOP_RE" "$WORK/clean.log" \
    || [ "$(state "$WORK/clean.img")" != new ]; then
    echo "workapp-vserror: FAIL clean row (svcs='$svcs')" >&2
    grep -a 'workapp\|work:\|exception' "$WORK/clean.log" >&2 || true
    exit 1
fi
echo "workapp-vserror: clean svcs=$svcs workapp=ok workout=new"

# Sweep k = 0..svcs. The rename point is the k whose ask names svc=30.
points=0 stops=0 svc_stops=0 ret_stops=0 old=0 new=0 torn=0 wok=0 marker=0 rename_k=-1 fail=0
for k in $(seq 0 "$svcs"); do
    boot "k$k" "$ELF" "$k"
    log="$WORK/k$k.log"
    if grep -aq "^workapp: virtual serror ask k=$k svc=30 " "$log"; then rename_k=$k; fi
    want=old
    [ "$rename_k" -ge 0 ] && want=new
    points=$((points + 1))
    grep -aqE "$STOP_RE" "$log" && stops=$((stops + 1))
    grep -aqE '^exception: serror pending at=svc nr=[0-9]+; hard stop' "$log" && svc_stops=$((svc_stops + 1))
    grep -aq '^exception: serror pending at=el0-return; hard stop' "$log" && ret_stops=$((ret_stops + 1))
    grep -aq '^workapp: ok' "$log" && wok=$((wok + 1))
    grep -aq '^work: ok ' "$log" && marker=$((marker + 1))
    st=$(state "$WORK/k$k.img")
    case $st in old) old=$((old + 1)) ;; new) new=$((new + 1)) ;; *) torn=$((torn + 1)) ;; esac
    if ! row_ok "$log" "$WORK/k$k.img" "$want"; then
        echo "workapp-vserror: sweep FAIL k=$k want=$want state=$st" >&2
        grep -a 'workapp\|work:\|exception' "$log" | tail -n 8 >&2 || true
        fail=1
    fi
done
echo "workapp-vserror: sweep points=$points stops=$stops svc_stops=$svc_stops return_stops=$ret_stops old=$old new=$new torn=$torn workapp_ok=$wok work_ok_before_stop=$marker rename_k=$rename_k"
[ "$rename_k" -ge 1 ] || { echo "workapp-vserror: FAIL no rename point (svc=30) seen" >&2; fail=1; }
# Exact shape: every point stopped, old before the rename point, new from it on.
SWEEP_RE='^workapp-vserror: sweep points=([1-9][0-9]*) stops=\1 svc_stops=[0-9]+ return_stops=[0-9]+ old=[1-9][0-9]* new=[1-9][0-9]* torn=0 workapp_ok=0 work_ok_before_stop=[0-9]+ rename_k=[1-9][0-9]*$'
sweep_line="workapp-vserror: sweep points=$points stops=$stops svc_stops=$svc_stops return_stops=$ret_stops old=$old new=$new torn=$torn workapp_ok=$wok work_ok_before_stop=$marker rename_k=$rename_k"
echo "$sweep_line" | grep -Eq "$SWEEP_RE" || { echo "workapp-vserror: FAIL sweep line shape" >&2; fail=1; }
[ $((old + new)) = "$points" ] && [ "$old" = "$rename_k" ] || { echo "workapp-vserror: FAIL old/new split" >&2; fail=1; }
# Negative control for the shape check itself: torn=1 / workapp_ok=1 must not match.
for bad in "${sweep_line/torn=0/torn=1}" "${sweep_line/workapp_ok=0/workapp_ok=1}"; do
    if echo "$bad" | grep -Eq "$SWEEP_RE"; then echo "workapp-vserror: FAIL shape check accepted '$bad'" >&2; fail=1; fi
done
[ $fail = 0 ] || { echo "workapp-vserror: FAILED" >&2; exit 1; }

# Planted bad states: the row checker must reject each one.
last=$svcs
cp "$WORK/k$last.log" "$WORK/p1.log"; echo "workapp: ok" >>"$WORK/p1.log"
grep -avE "$STOP_RE" "$WORK/k$last.log" >"$WORK/p2.log" || true
cp "$WORK/k$last.img" "$WORK/p3.img"
python3 - "$WORK/p3.img" "$GOLDEN" <<'PY'
import sys
img = bytearray(open(sys.argv[1], "rb").read())
g = open(sys.argv[2], "rb").read()
n, i = 0, img.find(g)
while i >= 0:                  # flip one byte in the middle of every copy: torn
    img[i + len(g) // 2] ^= 0x01
    n, i = n + 1, img.find(g, i + 1)
if n == 0:
    sys.exit("planted: golden /workout not found in image")
open(sys.argv[1], "wb").write(img)
PY
caught=0
row_ok "$WORK/p1.log" "$WORK/k$last.img" new || caught=$((caught + 1))
row_ok "$WORK/p2.log" "$WORK/k$last.img" new || caught=$((caught + 1))
row_ok "$WORK/k$last.log" "$WORK/p3.img" new || caught=$((caught + 1))
row_ok "$WORK/k0.log" "$WORK/k$last.img" old || caught=$((caught + 1))   # new file where old is required
if [ $caught != 4 ]; then
    echo "workapp-vserror: FAIL planted bad states caught=$caught/4 (checker is not fail-closed)" >&2
    exit 1
fi
echo "workapp-vserror: planted caught=4/4 (workapp-ok, no-stop, torn, new-before-rename)"

# Broken-build control: without the pending-SError hard stop every row must be rejected.
if [ "$CONTROL" = 1 ]; then
    rej=0 tried=0
    for k in 0 $((rename_k - 1)) "$rename_k" "$svcs"; do
        boot "n$k" "$NOSTOP" "$k"
        want=old; [ "$k" -ge "$rename_k" ] && want=new
        tried=$((tried + 1))
        row_ok "$WORK/n$k.log" "$WORK/n$k.img" "$want" || rej=$((rej + 1))
    done
    if [ $rej != $tried ]; then
        echo "workapp-vserror: FAIL nostop control rejected=$rej/$tried (the sweep cannot catch a broken build)" >&2
        exit 1
    fi
    echo "workapp-vserror: nostop control rejected=$rej/$tried"
fi
echo "workapp-vserror: ok (virtual SError during the record app run: hard stop at the next kernel entry, /workout old or new, never torn)"
