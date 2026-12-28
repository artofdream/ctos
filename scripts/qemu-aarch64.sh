#!/bin/sh
# cargo runner for aarch64-ctos. virt only — not a board claim.
# -semihosting lets tests/panics stop QEMU with a host exit code
# (ARM SYS_EXIT). The hello kernel does not call it.
# -m 128M matches the M7 frame pool (ADR-008). virt default is 128M;
# pin it so a host `-m` habit cannot shrink RAM under the allocator.
# A7: attach a host-visible FAT16 image on virtio-mmio blk (ADR-028).
# Host `-drive` without guest virtio code is not a probe.
# N1 / ADR-066 + N2 / ADR-067 + N3 / ADR-070: QEMU user netdev + virtio-net-device.
# N5 / ADR-074: guestfwd TCP echo at 10.0.2.4:7 → scripts/tcp-echo-stdio.sh.
# Host `-netdev` without guest virtio-net code is not a probe.
# ADR-045 taken-SError QMP lives in qemu-serial-inject.py (hello smoke),
# not this cargo-test runner — no #[test_case] without a host inject.
psci_check_log() {
    # Strict fail-closed check for PSCI SYSTEM_OFF exit (ADR-118).
    # SYSTEM_OFF carries no exit status (QEMU exits 0 either way), so pass/fail
    # is decided strictly from explicit serial markers:
    #   - any `ctos: psci-exit status=fail` line -> FAIL (exit 1)
    #   - missing `ctos: psci-exit status=ok` line -> FAIL (exit 1)
    #   - otherwise -> PASS (exit 0)
    log_file="$1"
    if tr -d '\r' <"$log_file" | grep -a -E -q '^ctos: psci-exit status=fail[[:space:]]*$'; then
        echo "qemu-aarch64: psci-exit fail-closed: saw 'ctos: psci-exit status=fail'" >&2
        return 1
    fi
    if ! tr -d '\r' <"$log_file" | grep -a -E -q '^ctos: psci-exit status=ok[[:space:]]*$'; then
        echo "qemu-aarch64: psci-exit fail-closed: missing 'ctos: psci-exit status=ok'" >&2
        return 1
    fi
    return 0
}

if [ "${1:-}" = "--check-psci-log" ]; then
    shift
    if [ "$#" -ne 1 ] || [ ! -f "$1" ]; then
        echo "qemu-aarch64: usage: $0 --check-psci-log <logfile>" >&2
        exit 1
    fi
    psci_check_log "$1"
    exit $?
fi

ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
IMG="${CTOS_BLK_IMAGE:-$ROOT/target/fat16.img}"
if ! command -v python3 >/dev/null 2>&1; then
    echo "qemu-aarch64: python3 needed to build the FAT16 image" >&2
    exit 1
fi
APP="${CTOS_APP_ELF:-$ROOT/target/hello-libctos.elf}"
APP2="${CTOS_APP2_ELF:-$ROOT/target/fs-libctos.elf}"
APP3="${CTOS_APP3_ELF:-$ROOT/target/fat-libctos.elf}"
APP4="${CTOS_APP4_ELF:-$ROOT/target/yield-libctos.elf}"
APP5="${CTOS_APP5_ELF:-$ROOT/target/net-libctos.elf}"
APP6="${CTOS_APP6_ELF:-$ROOT/target/udp-libctos.elf}"
APP7="${CTOS_APP7_ELF:-$ROOT/target/mkdir-libctos.elf}"
APP8="${CTOS_APP8_ELF:-$ROOT/target/tcp-libctos.elf}"
# ADR-114 R2b: record app ELF (FAT /workapp) + R1 golden input (FAT /workin).
APP9="${CTOS_APP9_ELF:-$ROOT/target/work-libctos.elf}"
WORKIN="${CTOS_WORKIN:-$ROOT/tests/fixtures/adr114/workin}"
INFERAPP="${CTOS_INFERAPP_ELF:-$ROOT/target/infer-libctos.elf}"
LMAPP="${CTOS_LMAPP_ELF:-$ROOT/target/lm-libctos.elf}"
INFERIN="${CTOS_INFERIN:-$ROOT/tests/fixtures/step4a/inferin}"
MODELQ4="${CTOS_MODELQ4:-$ROOT/tests/fixtures/step4b/tiny_lm_q4_0.gguf}"
MODELQ8="${CTOS_MODELQ8:-$ROOT/tests/fixtures/step4b/tiny_lm_q8_0.gguf}"
STORIES="${CTOS_STORIES:-$ROOT/tests/fixtures/adr126/stories260K-q4_0-2d.gguf}"
if [ ! -f "$APP" ]; then
    echo "qemu-aarch64: missing app ELF $APP (A9 / ADR-030; cargo build publishes it)" >&2
    exit 1
fi
if [ ! -f "$APP2" ]; then
    echo "qemu-aarch64: missing app2 ELF $APP2 (ADR-059; cargo build publishes it)" >&2
    exit 1
fi
if [ ! -f "$APP3" ]; then
    echo "qemu-aarch64: missing app3 ELF $APP3 (ADR-061; cargo build publishes it)" >&2
    exit 1
fi
if [ ! -f "$APP4" ]; then
    echo "qemu-aarch64: missing app4 ELF $APP4 (ADR-062; cargo build publishes it)" >&2
    exit 1
fi
if [ ! -f "$APP5" ]; then
    echo "qemu-aarch64: missing app5 ELF $APP5 (ADR-068; cargo build publishes it)" >&2
    exit 1
fi
if [ ! -f "$APP6" ]; then
    echo "qemu-aarch64: missing app6 ELF $APP6 (ADR-071; cargo build publishes it)" >&2
    exit 1
fi
if [ ! -f "$APP7" ]; then
    echo "qemu-aarch64: missing app7 ELF $APP7 (ADR-075; cargo build publishes it)" >&2
    exit 1
fi
if [ ! -f "$APP8" ]; then
    echo "qemu-aarch64: missing app8 ELF $APP8 (ADR-076; cargo build publishes it)" >&2
    exit 1
fi
if [ ! -f "$APP9" ]; then
    echo "qemu-aarch64: missing app9 ELF $APP9 (ADR-114 R2b; cargo build publishes it)" >&2
    exit 1
fi
if [ ! -f "$WORKIN" ]; then
    echo "qemu-aarch64: missing golden input $WORKIN (ADR-114 R1)" >&2
    exit 1
fi
INFER_ARGS=""
if [ -f "$INFERAPP" ] && [ -f "$INFERIN" ]; then
    INFER_ARGS="--inferapp $INFERAPP --inferin $INFERIN"
fi
if [ -f "$MODELQ4" ]; then
    INFER_ARGS="$INFER_ARGS --modelq4 $MODELQ4"
fi
if [ -f "$MODELQ8" ]; then
    INFER_ARGS="$INFER_ARGS --modelq8 $MODELQ8"
fi
if [ -f "$STORIES" ]; then
    INFER_ARGS="$INFER_ARGS --stories $STORIES"
fi
if [ -f "$LMAPP" ]; then
    INFER_ARGS="$INFER_ARGS --lmapp $LMAPP"
fi
# shellcheck disable=SC2086
if ! python3 "$ROOT/scripts/mkfat16.py" --app "$APP" --app2 "$APP2" --app3 "$APP3" --app4 "$APP4" --app5 "$APP5" --app6 "$APP6" --app7 "$APP7" --app8 "$APP8" --app9 "$APP9" --workin "$WORKIN" $INFER_ARGS "$IMG" >/dev/null; then
    echo "qemu-aarch64: failed to write FAT16 image $IMG" >&2
    exit 1
fi
# ADR-107: FAT32 test image (mkfs.fat -F 32) on a second, read-only
# virtio-blk. Listed BEFORE hd0 so QEMU puts it on the higher virtio-mmio
# slot and the guest's first-found blk stays the FAT16 disk.
F32="${CTOS_FAT32_IMAGE:-$ROOT/target/fat32.img}"
if [ -z "${CTOS_FAT32_IMAGE:-}" ] && ! "$ROOT/scripts/mkfat32.sh" "$F32"; then
    echo "qemu-aarch64: failed to write FAT32 image $F32 (ADR-107)" >&2
    exit 1
fi
# ADR-079: default probe CPU is cortex-a76 (FEAT_PAN; pan: present).
# Historical cortex-a57 stays pan: absent (ADR-026/054). Do not silent -cpu.
KERNEL_ELF="$1"
QEMU_BIN="${CTOS_QEMU:-qemu-system-aarch64}"
PSCI_EXIT="${CTOS_PSCI_EXIT:-0}"
KVM_MODE="${CTOS_KVM:-0}"
if [ "$KVM_MODE" = 1 ]; then
    PSCI_EXIT=1
fi

set --
if [ "$KVM_MODE" = 1 ]; then
    set -- "$@" -accel kvm -machine virt,gic-version=2 -cpu host
else
    set -- "$@" -machine virt -cpu cortex-a76
fi
if [ -n "${CTOS_QEMU_SMP:-}" ]; then
    set -- "$@" -smp "$CTOS_QEMU_SMP"
fi
set -- "$@" -m 128M -display none -serial stdio
if [ "$PSCI_EXIT" != 1 ]; then
    set -- "$@" -semihosting
fi
set -- "$@" \
    -drive if=none,file="$F32",format=raw,readonly=on,id=hd32 \
    -device virtio-blk-device,drive=hd32 \
    -drive if=none,file="$IMG",format=raw,cache=writethrough,id=hd0 \
    -device virtio-blk-device,drive=hd0 \
    -netdev user,id=net0,guestfwd=tcp:10.0.2.4:7-cmd:"$ROOT/scripts/tcp-echo-stdio.sh" \
    -device virtio-net-device,netdev=net0 \
    -kernel "$KERNEL_ELF"

if [ "$PSCI_EXIT" != 1 ]; then
    exec "$QEMU_BIN" "$@"
fi

psci_log=$(mktemp)
trap 'rm -f "$psci_log"' EXIT
set +e
"$QEMU_BIN" "$@" >"$psci_log" 2>&1
qemu_rc=$?
set -e
cat "$psci_log"
if [ "$qemu_rc" -ne 0 ]; then
    echo "qemu-aarch64: QEMU exited $qemu_rc" >&2
    exit "$qemu_rc"
fi
psci_check_log "$psci_log"
