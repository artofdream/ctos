# ADR-114 R4 — Soak and restart tests for the record app

- Status: **Accepted.** Nothing in this document changes a claim. The sponsor reviews; do not self-merge ([ADR-002](ADR-002-pr-identity-split.md)).
- Date: 2026-12-19 (CET)
- Base: main `aeef12f4` (after [#193](https://github.com/artofdream/ctos/pull/193)).
- Machine: on-prem amd64 throwaway clone (QEMU `virt` TCG). No cloud, no CloudAgent, no AWS call.
- Related: [ADR-114](ADR-114-first-target-workload-record-processing.md) (first target workload, Proposed), [R1 spec](ADR-114-r1-record-spec.md), [R2d](ADR-114-r2d-rename-sync.md) (`fs_rename` + `fs_sync`), [R3a](ADR-114-r3a-fault-tests.md) (write-stop / no-flush / input faults), [R3b](ADR-114-r3b-read-errors.md) (read I/O error sweeps), [R3c](ADR-114-r3c-virtual-serror.md) (virtual SError during the record app run).
- Not touched: `user/`, `libctos/`, non-test kernel paths, `src/workfault.rs`, required checks, R3c docs/ledger, or the ADR-091 / ADR-052 sentences.
- Accepted: **2026-12-19 18:53 CET**, when the user merged [#195](https://github.com/artofdream/ctos/pull/195) (head `254b6b10`) as `e3ba1153`. Main CI on `e3ba1153e145395e32715ad37bbd2c88d676a173` is green: smoke [50520018038](https://github.com/artofdream/ctos/actions/runs/50520018038) (all five jobs), archify-honesty [50520018094](https://github.com/artofdream/ctos/actions/runs/50520018094), pages [50520018071](https://github.com/artofdream/ctos/actions/runs/50520018071). The parent [ADR-114](ADR-114-first-target-workload-record-processing.md) page stays **Proposed**; this page records the acceptance of R4 (soak and restart) only. Acceptance does not change the caveats below: QEMU `virt` TCG only, not real hardware; per-app resource quotas stay a separate slice; ctos is a research / teaching kernel, not a "secure OS".

## Question

Does the EL0 record-processing app (`/workapp`) run repeatedly without leaking physical frames, VFS/FAT handles, FAT16 clusters, or root directory entries, and does it recover cleanly to the exact 447-byte golden `/workout` after repeated faults and restarts?

## Decision (proposed)

Add a dedicated test-only module (`src/worksoak.rs`, wired under `#[cfg(test)]` in `src/main.rs`) plus smoke checks in `scripts/qemu-smoke.sh` and an opt-in 1,000-run on-prem runner (`scripts/workapp-soak.sh` with opt-in feature `worksoak-1000`):

1. **Consecutive golden soak (`r4_soak_consecutive_runs`):**
   - Runs one warm-up pass to settle the frame free-stack and golden `/workout`, then snapshots:
     - `frame::bump_next()` (physical 4 KiB frame bump cursor),
     - `vfs::handle_masks()` (must be `(0, 0)`),
     - FAT16 free-cluster count and FAT1 == FAT2 mirror equality (read directly from raw virtio-blk sectors),
     - live root directory entry count, `WORKOUT` dirent count (must be 1), and `WORKTMP` dirent count (must be 0).
   - Runs `/workapp` consecutively **100 times** in default CI (`1,000 times` with opt-in `--features worksoak-1000`, matching ADR-114: "CI keeps a short version; the long soak runs on-prem").
   - Every iteration must exit 0, not be killed, print the exact `work: ok records=33 rejected=22 ticks=<n>` marker (`n > 0`), leave `/workout` byte-for-byte equal to the committed 447-byte golden fixture, and show zero drift on every tracked resource counter.
   - Emits one machine-parsable line:
     `worksoak: soak runs=<N> mismatches=0 frame_leaks=0 handle_leaks=0 cluster_leaks=0 dirent_leaks=0 fat_mirror_err=0 tmp_left=0`.
   - Any failure prints a single machine-parsable diagnostic line (`worksoak: soak FAIL iter=...`) and panics.

2. **Restart and recovery cycles (`r4_restart_recovery_cycles`):**
   - Exercises 20 repeated fault-and-restart cycles across four failure classes (5 cycles each):
     1. **Interrupted write stop** (`write_stop` at stop budgets `k = 0, 2, 5, 10, 15`): fails closed (`exit 1`, `work: fail reason=io`, `/workout` old or golden, never torn), drops handles ("reboot"), restarts `/workapp`, and verifies recovery to golden `/workout` with zero frame, handle, dirent, or temp leaks.
        - **Honest FAT16 observation:** cutting a non-journaled FAT16 write mid-metadata-update (e.g. `k = 5`) can leave an unreferenced (orphan) cluster in the FAT table until fsck or image restore. Each `write_stop` cycle therefore uses `fault::undo_begin()` / `fault::undo_restore()` after verifying recovery and kernel/dirent leak freedom so later cycles start on a clean FAT table.
     2. **Read I/O error** (`read_err` at `k = 0, 1, 4, 12, 24`): fails closed (`work: fail reason=io`), drops handles, restarts `/workapp`, and verifies golden `/workout` plus zero drift across all six invariants (including FAT free clusters and FAT1/FAT2 mirror).
     3. **Stale partial `/worktmp` + stale `/workout`** (`stale_tmp`, varying temp sizes): drops handles, restarts `/workapp`, and verifies `/worktmp` is removed, `/workout` is golden, and zero drift across all six invariants.
     4. **Missing or empty `/workin`** (`bad_input`): fails closed (`input_missing` / `input_empty`, previous `/workout` untouched, no `/worktmp`), restores `/workin`, drops handles, restarts `/workapp`, and verifies golden `/workout` plus zero drift across all six invariants.
   - Emits one machine-parsable line:
     `worksoak: restart cycles=20 write_stop=5 read_err=5 stale_tmp=5 bad_input=5 recovered=20 leaks=0`.

3. **Fail-closed negative controls:**
   - `r4_soak_checkers_catch_leaks_and_mismatch` plants synthetic drift for each tracked class (frame leak, memfs/FAT handle leak, cluster leak, extra live dirent, duplicate `WORKOUT`, FAT mirror mismatch, leftover `WORKTMP`, and 1-byte `/workout` flip) and proves the checkers reject every one:
     `worksoak: checkers reject frame-leak, handle-leak, cluster-leak, dirent-leak, fat-mirror, tmp-left, mismatch`.
   - `scripts/qemu-smoke.sh` requires all three exact `worksoak:` lines, fails on any `worksoak: soak FAIL` or `worksoak: restart FAIL`, verifies `worksoak-1000` stays opt-in, and includes shell-level negative controls proving planted `frame_leaks=1` and short recovery (`recovered=19` for `cycles=20`) are rejected.

## Local evidence (before merge)

On an on-prem amd64 throwaway clone (QEMU 10.2.1 TCG):

- Default `cargo test` (100 consecutive runs + 20 restart cycles): passed in ~29 s with `worksoak: soak runs=100 mismatches=0 frame_leaks=0 handle_leaks=0 cluster_leaks=0 dirent_leaks=0 fat_mirror_err=0 tmp_left=0` and `worksoak: restart cycles=20 write_stop=5 read_err=5 stale_tmp=5 bad_input=5 recovered=20 leaks=0`.
- Opt-in `scripts/workapp-soak.sh` (`cargo test --features worksoak-1000`, 1,000 consecutive runs + 20 restart cycles): passed in ~137 s with `worksoak: soak runs=1000 mismatches=0 frame_leaks=0 handle_leaks=0 cluster_leaks=0 dirent_leaks=0 fat_mirror_err=0 tmp_left=0`.

## Scope and explicit non-claims

- **QEMU `virt` TCG only; not real hardware.** Real-hardware soak results stay **Unknown** until probed on real ARM64 silicon.
- **Per-app CPU, memory, handle, and output-byte quotas** (the resource-limits bullet of ADR-114 R4) are out of scope here and stay a separate future slice.
- **FAT16 is not journaled and rename is not crash-atomic;** `fs_sync` is not power-loss proof. Cutting a write mid-metadata-update can leave an orphan FAT cluster, as observed at `k = 5`.
- A **virtual SError** during a run is not injected here and keeps the existing fail-closed path ([ADR-053](ADR-053-taken-serror-hard-stop.md) / [ADR-111](ADR-111-n2-el2-shim-virtual-serror.md) / [ADR-112](ADR-112-b3-graviton-real-hardware-serror-plan.md) / [ADR-114 R3c](ADR-114-r3c-virtual-serror.md)).
- ctos is a research / teaching kernel, not production, not POSIX, and not a "secure OS". No claim that EL0 is isolated beyond the accepted ADR-091 sentence.
