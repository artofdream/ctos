# ADR-114 R3b — Read I/O errors during the record app run

- Status: **Proposed.** No claim changes. The sponsor reviews; do not self-merge ([ADR-002](ADR-002-pr-identity-split.md)).
- Date: 2026-12-16 (CET)
- Base: main `c26b918e` (after [#189](https://github.com/artofdream/ctos/pull/189); R3a Accepted and Verified).
- Asked by: the user, 2026-12-16 11:27 CET ("go for the next R3 slices (read I/O errors first, then a virtual SError during an app run)"). This page is the read-error slice only; the **virtual SError** slice is a separate later PR.
- Machine: on-prem amd64 throwaway clone, QEMU TCG. No cloud, no CloudAgent.
- Related: [ADR-114](ADR-114-first-target-workload-record-processing.md) R3, [R2d](ADR-114-r2d-rename-sync.md), [R3a](ADR-114-r3a-fault-tests.md).

## Question

R3a stopped the disk after *k* writes. What happens when the disk instead fails a **read** while the record app runs, at every read the run makes, and does the system fail closed: no `work: ok` / exit 0, no corrupt or half-written `/workout`, previous complete `/workout` kept?

## What was added

- `virtio::fault` (test builds only) can refuse virtio-blk reads of the primary disk in two ways: **once** (only read *k* fails) and **sticky** (read *k* and every later read fail, a disk that stays bad). Reads are counted from arming. The undo log's own reads bypass the fault.
- `src/workfault.rs`: `r3b_read_error_once_sweep_fails_closed`, `r3b_read_error_sticky_sweep_fails_closed` and the negative control `r3b_read_injector_really_refuses`. Start state as in R3a: a previous complete `/workout` (synthetic) and a stale two-cluster `/worktmp`. A clean run makes **250** reads.
- `scripts/qemu-smoke.sh` requires the exact lines `workfault: read-once-sweep reads=<R> faults=<R> io_old=<a> io_new=<b> missing_old=<c> ok=0 dup=0 tmp_left=<t> recovered=<R>` and the same for `read-sticky-sweep`, plus the injector line; any `workfault: read-sweep FAIL` fails the smoke; a planted `ok=1` line must not match.

For every *k*, the sweep requires: the read was really refused; exit 1 with exactly `work: fail reason=io`, or `work: fail reason=input_missing` only when the failed read was in the root directory while opening `/workin` (proposed choice 1); never `work: ok`; after dropping all handles `/workout` is byte for byte the old or the golden new file, and exactly one live `WORKOUT` dirent exists; a clean re-run gives the golden `/workout` with no `/worktmp`.

## Bug found and fixed

On main `c26b918e` the once sweep was **not** fail closed. The FAT16 directory lookups (`lookup`, `lookup_dir`, `find_file_dirent`, `mark_dirent_deleted`) returned "not found" when a root-directory sector read failed. Consequences seen:

- **k = 18–21 and 242–243:** the app printed `work: ok` and exited 0 after a refused read.
- **k = 244–245:** `work: ok`, exit 0, and the root then held **two live dirents named `WORKOUT`** (the old one, 25 bytes, and the new one, 447 bytes). `fs_rename` could not read the target's dirent, took it for "target absent", and renamed `/worktmp` to `/workout` in place next to the old `/workout`.

Fix (boot kernel, `src/fat.rs`): checked variants of those lookups report a read error separately. `open`, `create`, `unlink` and `rename` (SYS 30) then return an I/O error instead of treating the name as missing or free. After the fix both sweeps pass, and the new sweeps fail on the unfixed kernel (`read-sweep FAIL once k=18 … marker=ok`). The sweeps stay as the permanent regression tests (antifragile rule).

Result after the fix, both sweeps: `reads=250 faults=250 io_old=245 io_new=3 missing_old=2 ok=0 dup=0`, `tmp_left=2` (once) and `tmp_left=47` (sticky), `recovered=250`. The 3 `io_new` are reads after the rename made the new `/workout` visible (R3a accepted choice 1: `work: fail reason=io`, exit 1).

## Spec choices for the user (Proposed)

1. **Read error while opening `/workin`** (k = 8 and 17, root directory read): the run fails closed, but with `work: fail reason=input_missing`, not `io`. EL0 `fs_open` returns 0 for every failure, so the app cannot tell a read error from a missing file. Proposed default: accept `input_missing` here (still exit 1, previous `/workout` kept). Alternative: give `fs_open` a distinct I/O error, an ABI change.
2. **Leftover `/worktmp` after a failed run:** when reads keep failing, the app's cleanup `fs_unlink /worktmp` can fail too, so `/worktmp` stays (2 once-cases, 47 sticky cases). It is never trusted: the next run removes it first (R2d). Proposed default: accept a leftover `/worktmp` after such a failure.
3. **Two fault models:** one failed read (once) and a read that fails and keeps failing (sticky). Proposed default: keep both.
4. **Read error after the rename made the new `/workout` visible:** reported as `work: fail reason=io`, exit 1, `/workout` the complete new file. Proposed default: same as the accepted R3a choice 1.

## Caveats

QEMU `virt` TCG only, not real hardware. The fault model refuses whole 512-byte reads; it does not model wrong data returned without an error, torn sectors or reordering. The FAT16 rename is **not crash-atomic**, and `fs_sync` is **not power-loss proof**. A **virtual SError** during a run is not injected here; it keeps the existing fail-closed path ([ADR-053](ADR-053-taken-serror-hard-stop.md) / [ADR-111](ADR-111-n2-el2-shim-virtual-serror.md) / [ADR-112](ADR-112-b3-graviton-real-hardware-serror-plan.md)) and is the next slice. ctos is a research / teaching kernel, not a "secure OS", not production, not POSIX.

## Deferred R3 slices

The **virtual SError** during an app run (next, separate PR); input over `FILE_MAX`; host-side QEMU kill mid-run plus `fsck.fat -n`; torn-sector and reordered-write models; memory exhaustion; app crash / fault survival.

## Consequences

- Boot-kernel change in `src/fat.rs` (read errors in directory lookups are I/O errors). Test-only changes in `src/virtio.rs`; new tests in `src/workfault.rs`; smoke checks.
- New ledger row **Unknown** until the user merges and main CI is green; then it can move by evidence.
- CI note: the first CI run of this PR failed because `cargo test` hit the smoke's 30 s wall (exit 124) during the sticky sweep; the once sweep had passed. The wall is now `CTOS_TEST_TIMEOUT` (default 180 s), still only a belt against a hang.
