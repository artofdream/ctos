# ADR-114 R3b — Read I/O errors during the record app run

- Status: **Accepted.** No claim changes. The sponsor reviews; do not self-merge ([ADR-002](ADR-002-pr-identity-split.md)).
- Date: 2026-12-16 (CET)
- Base: main `c26b918e` (after [#189](https://github.com/artofdream/ctos/pull/189); R3a Accepted and Verified).
- Asked by: the user, 2026-12-16 11:27 CET ("go for the next R3 slices (read I/O errors first, then a virtual SError during an app run)"). This page is the read-error slice only; the **virtual SError** slice is a separate later PR.
- Machine: on-prem amd64 throwaway clone, QEMU TCG. No cloud, no CloudAgent.
- Related: [ADR-114](ADR-114-first-target-workload-record-processing.md) R3, [R2d](ADR-114-r2d-rename-sync.md), [R3a](ADR-114-r3a-fault-tests.md).
- Accepted: **2026-12-16 13:05 CET**, by the user, who answered the four spec choices below (choice 1 **No**, choices 2–4 **yes**). [#190](https://github.com/artofdream/ctos/pull/190) was merged by the user on 2026-12-16 at 15:45 CET as `c3a87468`. The parent [ADR-114](ADR-114-first-target-workload-record-processing.md) page stays **Proposed**; this page records the user's acceptance of R3b only.

## Accepted spec choices (user, 2026-12-16 13:05 CET)

1. **A read error while opening `/workin` reports `work: fail reason=io`, not `input_missing`.** A truly missing `/workin` stays `input_missing`.
2. **A leftover `/worktmp` after such a failure is acceptable.**
3. **Both fault models stay, once and sticky.**
4. **A read error after the rename made the new `/workout` visible reports `work: fail reason=io` and exit 1,** as in the accepted R3a choice 1.

Acceptance does not change the caveats on this page: QEMU only, not real hardware; the FAT16 rename is **not crash-atomic**; the `fs_sync` flush is **not power-loss proof**; a **virtual SError** during a run is not injected here and keeps the existing fail-closed path. ctos is a research / teaching kernel, not a "secure OS". The deferred slices below stay open.

## Question

R3a stopped the disk after *k* writes. What happens when the disk instead fails a **read** while the record app runs, at every read the run makes, and does the system fail closed: no `work: ok` / exit 0, no corrupt or half-written `/workout`, previous complete `/workout` kept?

## What was added

- `virtio::fault` (test builds only) can refuse virtio-blk reads of the primary disk in two ways: **once** (only read *k* fails) and **sticky** (read *k* and every later read fail, a disk that stays bad). Reads are counted from arming. The undo log's own reads bypass the fault.
- `src/workfault.rs`: `r3b_read_error_once_sweep_fails_closed`, `r3b_read_error_sticky_sweep_fails_closed`, the negative control `r3b_read_injector_really_refuses`, and `r3b_open_tells_read_error_from_missing` (kernel open: read error = `BadHandle`, missing = `Missing`, present = fd). Start state as in R3a: a previous complete `/workout` (synthetic) and a stale two-cluster `/worktmp`. A clean run makes **250** reads.
- `scripts/qemu-smoke.sh` requires the exact lines `workfault: read-once-sweep reads=<R> faults=<R> io_old=<a> io_new=<b> missing_old=0 ok=0 dup=0 tmp_left=<t> recovered=<R>` and the same for `read-sticky-sweep`, plus the injector line; any `workfault: read-sweep FAIL` fails the smoke; a planted `ok=1` line must not match.

For every *k*, the sweep requires: the read was really refused; exit 1 with exactly `work: fail reason=io`, including a read error while opening `/workin` (user's choice 1 answer), and never `input_missing` for a read fault; never `work: ok`; after dropping all handles `/workout` is byte for byte the old or the golden new file, and exactly one live `WORKOUT` dirent exists; a clean re-run gives the golden `/workout` with no `/worktmp`.

## Bug found and fixed

On main `c26b918e` the once sweep was **not** fail closed. The FAT16 directory lookups (`lookup`, `lookup_dir`, `find_file_dirent`, `mark_dirent_deleted`) returned "not found" when a root-directory sector read failed. Consequences seen:

- **k = 18–21 and 242–243:** the app printed `work: ok` and exited 0 after a refused read.
- **k = 244–245:** `work: ok`, exit 0, and the root then held **two live dirents named `WORKOUT`** (the old one, 25 bytes, and the new one, 447 bytes). `fs_rename` could not read the target's dirent, took it for "target absent", and renamed `/worktmp` to `/workout` in place next to the old `/workout`.

Fix (boot kernel, `src/fat.rs`): checked variants of those lookups report a read error separately. `open`, `create`, `unlink` and `rename` (SYS 30) then return an I/O error instead of treating the name as missing or free. After the fix both sweeps pass, and the new sweeps fail on the unfixed kernel (`read-sweep FAIL once k=18 … marker=ok`). The sweeps stay as the permanent regression tests (antifragile rule).

Result after the fix and the choice 1 change, both sweeps: `reads=250 faults=250 io_old=247 io_new=3 missing_old=0 ok=0 dup=0`, `tmp_left=2` (once) and `tmp_left=47` (sticky), `recovered=250`. Before the choice 1 change, `missing_old=2` (k = 8 and 17, root directory reads while opening `/workin`); those two now report `io`. The 3 `io_new` are reads after the rename made the new `/workout` visible (R3a accepted choice 1: `work: fail reason=io`, exit 1). With the syscall mapping put back to `0`, the once sweep fails at k = 8 with `marker=input_missing`. The R3a missing-input test still requires `input_missing` for a truly missing `/workin`.

## Spec choices (as proposed; answered by the user, 2026-12-16 13:05 CET)

Answered by the user on **2026-12-16 13:05 CET**:

1. **Rejected (No).** A read error while opening `/workin` must report `work: fail reason=io`, not `input_missing`. A truly missing `/workin` stays `input_missing`. The first draft proposed accepting `input_missing` here.
2. **Approved (yes).** A leftover `/worktmp` after such a failure is acceptable; it is never trusted, and the next run removes it first.
3. **Approved (yes).** Keep both fault models, once and sticky.
4. **Approved (yes).** A read error after the rename made the new `/workout` visible reports `work: fail reason=io` and exit 1, as in the accepted R3a choice 1.

After the merge of #190 as `c3a87468` and green main CI, this page is **Accepted**.

### ABI change for choice 1

- `SYS_FS_OPEN` (20) now returns **`u64::MAX`** when a disk read failed while looking the name up (FAT16 `FsError::BadHandle` from the R3b checked lookup). Before, it returned `0` for every failure. Success is still fd `>= 1`; not found, bad path, a bad user pointer and a full handle table stay `0`. This follows the existing convention that `u64::MAX` means "other error" (`fs_read`, `fs_close`, `fs_unlink`, `fs_rename`, `fs_sync`). `fs_create` (19) is unchanged.
- `libctos` adds `FS_OPEN_IO = u64::MAX`; `fs_open` itself is unchanged and passes the value through.
- The work app treats `FS_OPEN_IO` as `work: fail reason=io` (exit 1) at both `/workin` opens; `0` is still `input_missing`. Other EL0 samples only test `== 0`; none of them opens a file while a read fails.
- No new syscall, no new pointer, so the ADR-094 sweep is unchanged (`syscalls=9 denied=9`).
- `docs/framework/syscall.md` row 20 notes the new value.

## Caveats

QEMU `virt` TCG only, not real hardware. The fault model refuses whole 512-byte reads; it does not model wrong data returned without an error, torn sectors or reordering. The FAT16 rename is **not crash-atomic**, and `fs_sync` is **not power-loss proof**. A **virtual SError** during a run is not injected here; it keeps the existing fail-closed path ([ADR-053](ADR-053-taken-serror-hard-stop.md) / [ADR-111](ADR-111-n2-el2-shim-virtual-serror.md) / [ADR-112](ADR-112-b3-graviton-real-hardware-serror-plan.md)) and is the next slice. ctos is a research / teaching kernel, not a "secure OS", not production, not POSIX.

## Deferred R3 slices

The **virtual SError** during an app run (next, separate PR); input over `FILE_MAX`; host-side QEMU kill mid-run plus `fsck.fat -n`; torn-sector and reordered-write models; memory exhaustion; app crash / fault survival.

## Consequences

- Boot-kernel change in `src/fat.rs` (read errors in directory lookups are I/O errors). Test-only changes in `src/virtio.rs`; new tests in `src/workfault.rs`; smoke checks.
- New ledger row **Unknown** until the user merges and main CI is green; then it can move by evidence.
- CI note: the first CI run of this PR failed because `cargo test` hit the smoke's 30 s wall (exit 124) during the sticky sweep; the once sweep had passed. The wall is now `CTOS_TEST_TIMEOUT` (default 180 s), still only a belt against a hang.
