#!/usr/bin/env bash
# ADR-114 R3c: a *virtual SError* while the EL0 record app /workapp runs.
# Stock QEMU `-M virt,virtualization=on` (cortex-a76, FEAT_RAS) + the ADR-111
# EL2 shim. The opt-in `workapp-vserror` build reads FAT /wvseat
# `<k> <syndrome> [policy]`, asks the shim for VSESR_EL2 = syndrome and then
# HCR_EL2.VSE at point k: k=0 just before the ERET into the app, k>=1 right
# after the body of the app's k-th public SVC. The image starts with a complete
# old /workout and a stale /worktmp (mkfat16 --stale-work). -smp 1.
#
# Choice 1 = B (user, 2026-12-17): contain a containable SError to the app.
#  contain rows (DFSC 0x11, AET UER at every k = 0..svcs; CE and UEO spot rows):
#   - exactly one `exception: serror contained at=svc nr=<n> aet=<x>; app killed`
#     or `... at=el0-return aet=<x>; app killed`, never a hard stop
#   - `workapp: fail reason=serror exit=1` (the slot reports the kill)
#   - what the killed app left: exactly one live /workout, old before the
#     rename point, new from it on, never torn (guest line and host image)
#   - a second clean run in the same boot gives the golden 447-byte /workout,
#     then `workapp: ok` and the boot goes on (`asid:`): the kernel is alive
#  park rows (AET UC, AET UEU, IDS=1, another DFSC): exactly one
#   `exception: serror pending ...; hard stop`, no contained line, no
#   `workapp: ok`; host /workout old or new, never torn
# plus a clean row (no /wvseat), planted bad logs/images the checkers must
# reject, and (unless CTOS_WVSE_CONTROL=0) policy controls in the same build
# that must all be rejected: nostop (ignore the SError), parkall (park even if
# containable), containall (contain even if not containable).
# Opt-in: not part of qemu-smoke.sh.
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
fi
echo "workapp-vserror: qemu=$("${CTOS_QEMU:-qemu-system-aarch64}" --version | head -n 1)"
ELF="$ROOT/target/workapp-vserror/aarch64-ctos/debug/ctos"
GOLDEN=tests/fixtures/adr114/workout
WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT
UER=0xc11 CE=0x1811 UEO=0x811          # containable: DFSC 0x11, IDS 0
UC=0x11 UEU=0x411 IDS=0x1000c11 DFSC=0xc10   # uncontainable
STOP_RE='^exception: serror pending at=(svc nr=[0-9]+|el0-return); hard stop'  # QEMU stops on this cue, so no $
CONT_RE='^exception: serror contained at=(svc nr=[0-9]+|el0-return) aet=(uer|ce|ueo); app killed$'
ANYCONT_RE='^exception: serror contained '
boot() { # name spec|none -> $WORK/name.log (CR-free) and $WORK/name.img
    local name=$1 spec=$2 extra="--stale-work"
    [ "$spec" != none ] && extra="$extra --wvse-at '$spec'"
    CTOS_MKFAT16_EXTRA="$extra" CTOS_BLK_IMAGE="$WORK/$name.img" \
    CTOS_QEMU_MACHINE=virt,virtualization=on CTOS_QEMU_EXTRA="-device loader,file=$SHIM,cpu-num=0" \
    CTOS_QEMU_STOP_AT="; hard stop||asid: " CTOS_QEMU_TIMEOUT="$T" \
        python3 scripts/qemu-serial-inject.py "$ELF" >"$WORK/$name.raw" 2>&1 || true
    tr -d '\r' <"$WORK/$name.raw" >"$WORK/$name.log"
}
state() { # img -> old|new|bad
    python3 scripts/mkfat16.py --work-state "$GOLDEN" "$1" 2>/dev/null | sed -n 's/^mkfat16: work-state workout=\([a-z]*\) live=1 tmp=[0-9]*$/\1/p' | grep -E '^(old|new)$' || echo bad
}
golden_img() { # img -> 0 if exactly one live /workout == golden and no /worktmp
    [ "$(state "$1")" = new ] && python3 scripts/mkfat16.py --check-workout "$GOLDEN" "$1" >/dev/null 2>&1
}
asked() { grep -aqE "^workapp: virtual serror ask k=[0-9]+ svc=[a-z0-9]+ syn=0x[0-9a-f]+ el2-shim=yes vsesr=set vse=set$" "$1"; }
# contain_ok log img want(old|new) -> 0 if the app alone was killed and the kernel went on
contain_ok() {
    local log=$1 img=$2 want=$3
    asked "$log" || return 1
    [ "$(grep -aEc "$CONT_RE" "$log")" = 1 ] || return 1
    [ "$(grep -aEc "$ANYCONT_RE" "$log")" = 1 ] || return 1
    grep -aqE "$STOP_RE" "$log" && return 1
    grep -aq 'unhandled\|el2-shim: unexpected' "$log" && return 1
    [ "$(grep -ac '^workapp: fail reason=serror exit=1$' "$log")" = 1 ] || return 1
    grep -aqE "^workapp: virtual serror run svcs=[0-9]+ asked=1 killed=1$" "$log" || return 1
    grep -aqE "^workapp: virtual serror killed k=[0-9]+ workout=$want live=1 tmp=[01]$" "$log" || return 1
    grep -aq '^workapp: virtual serror rerun exit=0 workout=golden bytes=447$' "$log" || return 1
    [ "$(grep -ac '^workapp: ok$' "$log")" = 1 ] || return 1
    grep -aq '^asid: ' "$log" || return 1
    golden_img "$img" || return 1
    return 0
}
# park_ok log img want(old|new) -> 0 if the machine parked fail closed
park_ok() {
    local log=$1 img=$2 want=$3
    asked "$log" || return 1
    [ "$(grep -aEc "$STOP_RE" "$log")" = 1 ] || return 1
    grep -aqE "$ANYCONT_RE" "$log" && return 1
    grep -aq '^workapp: ok' "$log" && return 1
    grep -aq '^workapp: fail reason=serror' "$log" && return 1
    grep -aq 'unhandled\|el2-shim: unexpected' "$log" && return 1
    [ "$(state "$img")" = "$want" ] || return 1
    return 0
}

# Clean row: no /wvseat, no ask, the app runs as in qemu-smoke.
boot clean none
svcs=$(sed -n 's/^workapp: virtual serror run svcs=\([0-9]*\) asked=0 killed=0$/\1/p' "$WORK/clean.log")
if [ -z "$svcs" ] || ! grep -aq '^workapp: ok' "$WORK/clean.log" || grep -aqE "$STOP_RE|$ANYCONT_RE" "$WORK/clean.log" \
    || ! golden_img "$WORK/clean.img"; then
    echo "workapp-vserror: FAIL clean row (svcs='$svcs')" >&2
    grep -a 'workapp\|work:\|exception' "$WORK/clean.log" >&2 || true
    exit 1
fi
echo "workapp-vserror: clean svcs=$svcs workapp=ok workout=golden"

# Contain sweep k = 0..svcs with AET UER. The rename point is the k whose ask names svc=30.
points=0 cont=0 svc_c=0 ret_c=0 stops=0 old=0 new=0 torn=0 rerun=0 alive=0 marker=0 rename_k=-1 fail=0
for k in $(seq 0 "$svcs"); do
    boot "k$k" "$k $UER"
    log="$WORK/k$k.log"
    if grep -aq "^workapp: virtual serror ask k=$k svc=30 " "$log"; then rename_k=$k; fi
    want=old
    [ "$rename_k" -ge 0 ] && want=new
    points=$((points + 1))
    grep -aqE "$CONT_RE" "$log" && cont=$((cont + 1))
    grep -aqE '^exception: serror contained at=svc nr=[0-9]+ aet=uer; app killed$' "$log" && svc_c=$((svc_c + 1))
    grep -aq '^exception: serror contained at=el0-return aet=uer; app killed$' "$log" && ret_c=$((ret_c + 1))
    grep -aqE "$STOP_RE" "$log" && stops=$((stops + 1))
    st=$(sed -n 's/^workapp: virtual serror killed k=[0-9]* workout=\([a-z]*\) live=1 tmp=[01]$/\1/p' "$log")
    case $st in old) old=$((old + 1)) ;; new) new=$((new + 1)) ;; *) torn=$((torn + 1)) ;; esac
    grep -aq '^workapp: virtual serror rerun exit=0 workout=golden bytes=447$' "$log" && golden_img "$WORK/k$k.img" && rerun=$((rerun + 1))
    grep -aq '^asid: ' "$log" && alive=$((alive + 1))
    # The app's own `work: ok` before the kill (choice 5: still fail closed).
    awk '/^work: ok /{w=1} /^workapp: fail reason=serror/{if(w)f=1; exit} END{exit !f}' "$log" && marker=$((marker + 1))
    if ! contain_ok "$log" "$WORK/k$k.img" "$want"; then
        echo "workapp-vserror: contain FAIL k=$k want=$want state=$st" >&2
        grep -a 'workapp\|work:\|exception' "$log" | tail -n 10 >&2 || true
        fail=1
    fi
done
contain_line="workapp-vserror: contain sweep points=$points contained=$cont svc_contained=$svc_c return_contained=$ret_c hard_stops=$stops old=$old new=$new torn=$torn rerun_golden=$rerun kernel_alive=$alive work_ok_before_kill=$marker rename_k=$rename_k"
echo "$contain_line"
[ "$rename_k" -ge 1 ] || { echo "workapp-vserror: FAIL no rename point (svc=30) seen" >&2; fail=1; }
CONT_LINE_RE='^workapp-vserror: contain sweep points=([1-9][0-9]*) contained=\1 svc_contained=[0-9]+ return_contained=[0-9]+ hard_stops=0 old=[1-9][0-9]* new=[1-9][0-9]* torn=0 rerun_golden=\1 kernel_alive=\1 work_ok_before_kill=[0-9]+ rename_k=[1-9][0-9]*$'
echo "$contain_line" | grep -Eq "$CONT_LINE_RE" || { echo "workapp-vserror: FAIL contain line shape" >&2; fail=1; }
[ $((old + new)) = "$points" ] && [ "$old" = "$rename_k" ] && [ $((svc_c + ret_c)) = "$points" ] || { echo "workapp-vserror: FAIL old/new or svc/return split" >&2; fail=1; }
for bad in "${contain_line/torn=0/torn=1}" "${contain_line/hard_stops=0/hard_stops=1}" "${contain_line/kernel_alive=$alive/kernel_alive=$((alive - 1))}"; do
    if echo "$bad" | grep -Eq "$CONT_LINE_RE"; then echo "workapp-vserror: FAIL shape check accepted '$bad'" >&2; fail=1; fi
done
[ $fail = 0 ] || { echo "workapp-vserror: FAILED" >&2; exit 1; }

# Other containable AETs: CE and UEO at k=1 and at the rename point.
spot=0
for aet in CE UEO; do
    for k in 1 "$rename_k"; do
        boot "s$aet$k" "$k ${!aet}"
        want=old; [ "$k" -ge "$rename_k" ] && want=new
        lc=$(echo "$aet" | tr 'A-Z' 'a-z')
        if contain_ok "$WORK/s$aet$k.log" "$WORK/s$aet$k.img" "$want" && grep -aq "aet=$lc; app killed$" "$WORK/s$aet$k.log"; then
            spot=$((spot + 1))
        else
            echo "workapp-vserror: FAIL contain $aet k=$k" >&2
            grep -a 'workapp\|exception' "$WORK/s$aet$k.log" | tail -n 8 >&2 || true
            exit 1
        fi
    done
done
echo "workapp-vserror: contain aet=ce,ueo rows=$spot/4 contained"

# Uncontainable syndromes park, at k=0, just before the rename point, at it, and after SYS_EXIT.
prow=0 pstops=0 pold=0 pnew=0
for syn in UC UEU IDS DFSC; do
    for k in 0 $((rename_k - 1)) "$rename_k" "$svcs"; do
        boot "q$syn$k" "$k ${!syn}"
        want=old; [ "$k" -ge "$rename_k" ] && want=new
        prow=$((prow + 1))
        if park_ok "$WORK/q$syn$k.log" "$WORK/q$syn$k.img" "$want"; then
            pstops=$((pstops + 1))
            if [ "$want" = old ]; then pold=$((pold + 1)); else pnew=$((pnew + 1)); fi
        else
            echo "workapp-vserror: FAIL park $syn k=$k want=$want" >&2
            grep -a 'workapp\|exception' "$WORK/q$syn$k.log" | tail -n 8 >&2 || true
            exit 1
        fi
    done
done
echo "workapp-vserror: park syn=uc,ueu,ids,dfsc rows=$prow hard_stops=$pstops contained=0 workapp_ok=0 old=$pold new=$pnew torn=0"

# Planted bad states: the checkers must reject each one. A QEMU log can end
# mid-line (QEMU is stopped at a cue), so planted lines start on a new line.
last=$svcs r=$rename_k
cp "$WORK/k$last.img" "$WORK/torn.img"
python3 - "$WORK/torn.img" "$GOLDEN" <<'PY'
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
grep -avE "$CONT_RE" "$WORK/k$last.log" >"$WORK/c1.log" || true                       # no contained line
{ cat "$WORK/k$last.log"; printf '\n%s\n' "exception: serror pending at=el0-return; hard stop"; } >"$WORK/c2.log"   # also parked
grep -av '^workapp: virtual serror rerun ' "$WORK/k$last.log" >"$WORK/c3.log" || true  # no golden rerun
grep -av '^asid: ' "$WORK/k$last.log" >"$WORK/c4.log" || true                          # kernel did not go on
sed 's/workout=old live=1/workout=torn live=1/' "$WORK/k0.log" >"$WORK/c5.log"           # torn left behind
caught=0
contain_ok "$WORK/c1.log" "$WORK/k$last.img" new || caught=$((caught + 1))
contain_ok "$WORK/c2.log" "$WORK/k$last.img" new || caught=$((caught + 1))
contain_ok "$WORK/c3.log" "$WORK/k$last.img" new || caught=$((caught + 1))
contain_ok "$WORK/c4.log" "$WORK/k$last.img" new || caught=$((caught + 1))
contain_ok "$WORK/c5.log" "$WORK/k0.img" old || caught=$((caught + 1))
contain_ok "$WORK/k$last.log" "$WORK/torn.img" new || caught=$((caught + 1))
contain_ok "$WORK/k0.log" "$WORK/k0.img" new || caught=$((caught + 1))                  # old where new is required
q="$WORK/qUC$r"
{ cat "$q.log"; printf '\n%s\n' "workapp: ok"; } >"$WORK/d1.log"
grep -avE "$STOP_RE" "$q.log" >"$WORK/d2.log" || true
{ cat "$q.log"; printf '\n%s\n' "exception: serror contained at=svc nr=30 aet=uer; app killed"; } >"$WORK/d3.log"
park_ok "$WORK/d1.log" "$q.img" new || caught=$((caught + 1))
park_ok "$WORK/d2.log" "$q.img" new || caught=$((caught + 1))
park_ok "$WORK/d3.log" "$q.img" new || caught=$((caught + 1))
park_ok "$q.log" "$WORK/torn.img" new || caught=$((caught + 1))
if [ $caught != 11 ]; then
    echo "workapp-vserror: FAIL planted bad states caught=$caught/11 (checker is not fail-closed)" >&2
    exit 1
fi
echo "workapp-vserror: planted caught=11/11 (contain: no-contained-line, also-parked, no-rerun, no-asid, torn-line, torn-image, old-for-new; park: workapp-ok, no-stop, contained-line, torn-image)"

# Policy controls (same build, /wvseat policy): each wrong policy must be rejected at every point.
if [ "$CONTROL" = 1 ]; then
    for pol in nostop parkall containall; do
        rej=0 tried=0
        for k in 0 $((rename_k - 1)) "$rename_k" "$svcs"; do
            want=old; [ "$k" -ge "$rename_k" ] && want=new
            tried=$((tried + 1))
            if [ "$pol" = containall ]; then
                boot "x$pol$k" "$k $UC $pol"
                park_ok "$WORK/x$pol$k.log" "$WORK/x$pol$k.img" "$want" || rej=$((rej + 1))
            else
                boot "x$pol$k" "$k $UER $pol"
                contain_ok "$WORK/x$pol$k.log" "$WORK/x$pol$k.img" "$want" || rej=$((rej + 1))
            fi
        done
        if [ $rej != $tried ]; then
            echo "workapp-vserror: FAIL $pol control rejected=$rej/$tried (the sweep cannot catch a broken build)" >&2
            exit 1
        fi
        echo "workapp-vserror: $pol control rejected=$rej/$tried"
    done
fi
echo "workapp-vserror: ok (virtual SError during the record app run: containable = app killed, kernel alive, rerun golden; uncontainable = hard stop; /workout old or new, never torn)"
