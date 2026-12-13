# ADR-114 R3a — First fail-closed fault tests for the record app path

- Status: **Accepted.** No claim changes. The sponsor reviews; do not self-merge ([ADR-002](ADR-002-pr-identity-split.md)).
- Date: 2026-12-13 (CET)
- Machine: on-prem amd64 throwaway clone, QEMU TCG. No cloud, no CloudAgent.
- Base: main `6d926a77` (after [#187](https://github.com/artofdream/ctos/pull/187); R2a–R2d Verified).
- Related: [ADR-114](ADR-114-first-target-workload-record-processing.md) R3 criteria 1 and 4, [R1](ADR-114-r1-record-spec.md), [R2d](ADR-114-r2d-rename-sync.md).
- Asked by: the user, 2026-12-13 16:19 CET ("R3 go").
- Accepted: **2026-12-13 17:38 CET**, by the user, who explicitly approved all three spec choices below ("1: yes, 2: yes, 3: yes"). [#188](https://github.com/artofdream/ctos/pull/188) was merged by the user on 2026-12-13 at 17:37 CET as `3ea5b296`. The parent [ADR-114](ADR-114-first-target-workload-record-processing.md) page stays **Proposed**; this page records the user's acceptance of R3a only.

## Accepted spec choices (user, 2026-12-13 17:38 CET)

1. **A stop after the rename has made the new `/workout` visible (while old clusters are freed) still counts as fail closed:** it reports `work: fail reason=io` and exit 1, with `/workout` the complete new result.
2. **A missing `/workin` keeps the previous `/workout`.**
3. **The fault model is a stop after whole 512-byte writes only;** torn sectors and reordered writes are not modelled.

Acceptance does not change the caveats on this page: QEMU only, not real hardware; the FAT16 rename is **not crash-atomic**; the `fs_sync` flush is **not power-loss proof**; a **virtual SError** during a run is not injected here and keeps the existing fail-closed path. ctos is a research / teaching kernel, not a "secure OS". The deferred slices below stay open.

## Question

ADR-114 R3 asks for deliberate faults where the system must **fail closed**: never `work: ok` / exit 0 on a fault, never a half-written `/workout` accepted, the previous complete `/workout` kept. What is the smallest honest first slice now that `/worktmp` + `fs_sync` + `fs_rename` exist (R2d)?

## Decision (this slice)

A fault injector in the virtio-blk driver, compiled into `cargo test` builds only (`virtio::fault`, never in the boot kernel), plus four `#[test_case]`s in `src/workfault.rs` that run the real FAT `/workapp` ELF at EL0:

| Test | Injects | Fail-closed outcome checked |
| --- | --- | --- |
| `r3_crash_sweep_keeps_old_or_new_workout` | A **stop** after *k* sector writes, for every *k* from 0 to W−1 (W = writes of one clean run, 26 today). Every later write and flush is refused and never reaches the image; reads keep working, as after a reboot. Start state: a previous complete `/workout` (synthetic, different from the golden one) and a stale two-cluster `/worktmp`. | For each *k*: the app exits 1 with exactly `work: fail reason=io`, the injector refused at least one request, after dropping all FAT handles `/workout` is byte for byte the old or the golden new file, and a clean re-run prints `work: ok records=33 rejected=22 ticks=<n>`, writes the golden `/workout` and leaves no `/worktmp`. An undo log restores the image byte for byte before the next *k*. |
| `r3_no_flush_device_fails_closed` | A device without `VIRTIO_BLK_F_FLUSH` (every flush refused). | Exit 1, exactly `work: fail reason=io`, `/workout` still the old file, `/worktmp` removed. |
| `r3_missing_and_empty_input_fail_closed` | `/workin` missing, then empty. | Exactly `work: fail reason=input_missing` / `input_empty`, exit 1, `/workout` still the old file, no `/worktmp`. |
| `r3_checkers_catch_bad_states`, `r3_injector_really_stops_writes` | Negative controls. | The checks reject a half-written, trailer-cut or one-byte-flipped `/workout`, exit 0 with a fail marker, `work: ok` with exit 1, a missing exit and `ticks=0`; a zero write budget really makes a FAT create fail and nothing lands on the image. |

`scripts/qemu-smoke.sh` keeps the `cargo test` log and requires one exact line per test (`workfault: crash-sweep writes=<W> stops=<W> old=<a> new=<b> torn=0 recovered=<W>` with `a`>0, `workfault: no-flush status=1 marker=io workout=old worktmp=gone`, `workfault: input missing=input_missing empty=input_empty workout=old worktmp=gone`, the checker and injector lines). Any `workfault: crash-sweep FAIL` line fails the smoke, and a planted `torn=1` line is checked to be rejected by the same pattern.

Broken-build control (local, not in CI): with the flush fault hook removed, `cargo test` fails at `r3_no_flush_device_fails_closed`.

## Result

On the first local run every stop point was fail closed: 26 of 26 stops, 24 kept the old `/workout`, 2 left the complete new one (stops after the dirent switch inside the rename, while the old chain was being freed: the app still reported `work: fail reason=io` and exit 1, which is fail closed). **No bug was found** in this slice, so no fix and no new regression beyond these tests. The tests themselves stay as the permanent regression ratchet.

## Spec choices (as proposed; accepted by the user, 2026-12-13 17:38 CET)

1. A stop **after** the new `/workout` is visible (old chain not yet freed) still reports `work: fail reason=io` and exit 1 while `/workout` is the complete new result. This slice accepts that as fail closed (no `work: ok` on a fault, no half-written file). Alternative: treat it as success. Not done.
2. A missing `/workin` keeps the previous `/workout` (R2d rule) rather than clearing it.
3. The fault model is "stop after *k* whole 512-byte writes". Torn sectors and device write reordering are not modelled.

## Caveats

QEMU `virt` TCG only, not real hardware. The FAT16 rename is **not crash-atomic** in general and `fs_sync` is **not power-loss proof**; this shows only that every stop point the kernel produces leaves old-or-new. The undo log and fault hooks exist only in test builds. A **virtual SError** during a run is not injected here; it keeps the existing fail-closed path ([ADR-053](ADR-053-taken-serror-hard-stop.md) / [ADR-111](ADR-111-n2-el2-shim-virtual-serror.md) / [ADR-112](ADR-112-b3-graviton-real-hardware-serror-plan.md)). ctos is a research / teaching kernel, not a "secure OS", not production, not POSIX.

## Deferred R3 slices (one finding, one PR each)

1. Read I/O error injection (single and persistent) during the run.
2. Input over `FILE_MAX` (needs a host-built oversized `/workin`; the guest FAT write refuses it).
3. Host-side interrupted write: kill QEMU mid-run and reboot on the same image, plus `fsck.fat -n`.
4. Torn-sector and reordered-write models.
5. Memory exhaustion (buffers, an image with more than 8 load pages).
6. App crash / fault (data abort, `brk`): today it parks the kernel; needs a kernel mile.
7. A **virtual SError** injected during the app run (ADR-111 EL2 shim), checked to stay on the fail-closed path.

## Consequences

- Test-only code in `src/virtio.rs` (`fault`), `src/syscall.rs` (last `uart_write` bytes), `src/loader.rs` (`run_image_status`), `src/fat.rs` (`drop_handles`) and the new `src/workfault.rs`; the boot kernel is unchanged.
- New ledger row **In progress** until CI is green and the sponsor accepts.
