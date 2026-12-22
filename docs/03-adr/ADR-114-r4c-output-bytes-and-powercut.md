# ADR-114 R4c — Per-app output-bytes quota and host-side mid-write power-cut recovery

- Status: **Accepted** (2026-12-22 CET). Merged via [#213](https://github.com/artofdream/ctos/pull/213) (`dc221189`); green `main` CI on `dc221189`: [smoke 51154292516](https://github.com/artofdream/ctos/actions/runs/51154292516), [archify-honesty 51154292397](https://github.com/artofdream/ctos/actions/runs/51154292397), [pages 51154292555](https://github.com/artofdream/ctos/actions/runs/51154292555). Nothing in this document changes a claim by itself; the parent [ADR-114](ADR-114-first-target-workload-record-processing.md) claim is recorded there.
- Date: 2026-12-22 (CET)
- Base: main `0997e2c3` (after [#212](https://github.com/artofdream/ctos/pull/212)).
- Machine: on-prem amd64 throwaway clone (QEMU `virt` TCG). No cloud, no CloudAgent, no AWS call.
- Related: [ADR-114](ADR-114-first-target-workload-record-processing.md) (parent, R3 criterion 4 and R4 resource limits), [ADR-114 R3a](ADR-114-r3a-fault-tests.md) (in-kernel virtio-blk stop-after-*k* sweep), [ADR-114 R4](ADR-114-r4-soak-restart.md) (soak and restart), [ADR-114 R4b](ADR-114-r4b-resource-limits.md) (handles, pages, CPU timer budget).
- Not touched: `user/`, `libctos/`, workflows, required checks, the ADR-091 rev 4 and ADR-106 sentences, `KIND_PROBE`, and `KIND_TASK`.

## Question

Two specific ADR-114 R4 / R3 criteria remained unverified after R4b (`4272b3cb`):

1. **Per-app output-bytes quota (R4 resource limits):** R4b enforced per-app limits on concurrent open handles, mapped physical frames, and lower-EL CNTP timer ticks, relying only on per-file `FAT_FILE_MAX` ([ADR-115](ADR-115-file-cap-64kib.md)) rather than a cumulative per-app `fs_write` byte quota across files (FAT16 + memfs) with a named refusal.
2. **Host-side interrupted write / mid-write power-cut recovery (R3 criterion 4):** R3a verified an in-kernel virtio-blk fault injector within a single QEMU boot, but did not stop QEMU from the host side between `fs_write` calls, check host-side FAT16 structural consistency, and reboot on the same disk image.

## Decision (proposed)

1. **Per-app cumulative output-bytes quota (`src/syscall.rs`, `src/loader.rs`, `src/workfault.rs`):**
   - Extend `AppLimits` with `max_output_bytes` (`DEFAULT_APP_MAX_OUTPUT_BYTES = 65_536`, reset in `syscall::app_run_begin()` and wired in `loader::run_image_expecting_uart_range` and `loader::run_image_status_with_limits`).
   - In `SYS_FS_WRITE` (after user-pointer validation), if `el0::is_app()` and `written + want > max_output_bytes`, the kernel refuses the write cleanly (returns `0` without writing to VFS), increments `app_output_limit_hits()`, and emits `el0: app-limit kind=output written=<w> want=<n> max=<m>`.
   - `r4c_output_bytes_quota_enforced_and_survives` verifies:
     - Cross-VFS probe (`build_output_quota_elf`) with `max_output_bytes = 32` writes 16 B to FAT16 `/worktmp` + 16 B to memfs `/memout` (= 32 B), sees subsequent writes to both FAT16 and memfs refused (`0`, 2 refusals), leaves `/worktmp` exact 16 B, and leaks 0 handles/frames.
     - Real `/workapp` ELF under `max_output_bytes = 256` (< 447 B golden output) fails closed (`work: fail reason=io`, exit 1), preserves previous `/workout`, and leaks 0 handles/frames.
     - Independent `/hello` and golden `/workapp` under default 64 KiB quota succeed with 0 refusals and 0 leaks.
2. **Host-side mid-write power-cut recovery (`Cargo.toml`, `src/syscall.rs`, `src/workapp.rs`, `scripts/mkfat16.py`, `scripts/qemu-serial-inject.py`, `scripts/qemu-smoke.sh`):**
   - Add opt-in feature `workapp-powercut-cue` (default build unchanged): when armed by `workapp::observe_probe`, after `/workapp`'s first `fs_write` completes on the `cache=writethrough` disk, the kernel emits `workcut: mid-write writes=1 bytes=<n>` and spins so the host kills QEMU (`SIGKILL`, exit 124) deterministically between `fs_write` #1 and `fs_write` #2.
   - Add opt-in `CTOS_BLK_KEEP=1` to `scripts/qemu-serial-inject.py` so the reboot run reuses the exact same host disk image without rebuilding it.
   - Add `--check-fat` (FAT16 boot sector, BPB, FAT1 == FAT2 mirror, recursive directory/file cluster chains, no cycles/cross-links/bad clusters/orphans) and `--check-worktmp-partial SIZE` to `scripts/mkfat16.py`.
   - In `scripts/qemu-smoke.sh`: build a 2x doubled `workin` (> 512 B output -> 2 `fs_write` calls), kill QEMU after `fs_write` #1 (512 B partial `/worktmp`, no R1 trailer), verify `mkfat16.py --check-fat` (and `fsck.fat -n` when installed), verify `workout=old live=1 tmp=1` and `--check-worktmp-partial 512`, reboot the default kernel on the same disk image, verify `work: ok` + `--check-fat` + `--check-workout` byte-for-byte golden match with `/worktmp` removed, and verify fail-closed negative controls (FAT2 mirror corruption and cluster cycle corruption).

## Caveats

QEMU `virt` TCG only, not real hardware. The host power-cut test stops between `fs_write` calls on a `cache=writethrough` virtio-blk image; FAT16 is still not journaled, rename is not crash-atomic, and torn sectors / reordered disk writes are not modelled. A **virtual SError** keeps the existing fail-closed / R3c path ([ADR-053](ADR-053-taken-serror-hard-stop.md) / [ADR-112](ADR-112-b3-graviton-real-hardware-serror-plan.md) / [R3c](ADR-114-r3c-virtual-serror.md)). Not production, not POSIX, not a "secure OS".
