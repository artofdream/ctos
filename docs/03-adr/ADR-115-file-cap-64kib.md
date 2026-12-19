# ADR-115 — Raise the FAT16 file size cap to 64 KiB (65,536 B)

- Status: **Accepted.** Nothing in this document changes a claim. The sponsor reviews; do not self-merge ([ADR-002](ADR-002-pr-identity-split.md)).
- Date: 2026-12-19 (CET)
- Accepted: **2026-12-19 20:53 CET**, when the user merged [#199](https://github.com/artofdream/ctos/pull/199) (head `0eb19ca3`) as `3e500414`. Main CI on `3e5004149aafddd34aeb2a9e0f8357f229cc0330` is green: smoke [50532364790](https://github.com/artofdream/ctos/actions/runs/50532364790) (all five jobs), archify-honesty [50532364740](https://github.com/artofdream/ctos/actions/runs/50532364740), pages [50532364868](https://github.com/artofdream/ctos/actions/runs/50532364868). Acceptance does not change the caveats below: QEMU `virt` TCG only, not real hardware; memfs remains 1 KiB; FAT16 is not journaled or crash-atomic; ctos is a research / teaching kernel, not a "secure OS".
- Base: `main` `e1e136c8` (after [#198](https://github.com/artofdream/ctos/pull/198)).
- Machine: on-prem amd64 throwaway clone (QEMU `virt` TCG). No cloud, no CloudAgent, no AWS call.
- Related: [ADR-064](ADR-064-fat16-multi-cluster-grow.md) (FAT16 multi-cluster grow, 1 KiB `FILE_MAX`), [ADR-114](ADR-114-first-target-workload-record-processing.md) (first target workload, Proposed), [ADR-114 R4](ADR-114-r4-soak-restart.md) (soak and restart tests).

## Question

Can `ctos` raise its FAT16 per-file cap from 1 KiB (`1,024 B`) to **64 KiB (`65,536 B`)** and raise `FS_IO_MAX` from `64 B` to `512 B` (one sector) without overflowing the 64 KiB EL1 stack, 64 KiB kernel heap, 4 KiB EL0 user stack, or 64 KiB ELF loader ceiling — while keeping memfs bounded at 1 KiB and keeping R1–R4 golden tests byte-for-byte intact?

## Decision

1. **Split VFS caps (`src/vfs.rs`):**
   - Keep memfs capped at `MEMFS_FILE_MAX = 1_024` (legacy alias `FILE_MAX = MEMFS_FILE_MAX`) because memfs stores files as heap-backed `Vec<u8>` inside the 64 KiB kernel heap.
   - Introduce `FAT_FILE_MAX = 65_536` (64 KiB) for FAT16, which streams 512-byte sectors directly to/from virtio-blk.

2. **Stream FAT16 I/O and remove the hidden 64-cluster cap (`src/fat.rs`):**
   - Replace the stack-allocated `[0u8; FILE_MAX]` buffer in `fat::read_file` with a 512-byte `[0u8; SECTOR]` chunk loop (respecting caller `max` without touching the 64 KiB EL1 stack or kernel heap).
   - Derive `MAX_CLUSTERS = (FAT_FILE_MAX / SECTOR) as u32` (`128` clusters at 512 B/cluster) and replace the hardcoded `64` caps in `extend_chain` and `chain_len`.
   - Enforce `end <= FAT_FILE_MAX` in `write_at` (returning `FsError::TooBig` at 65,537 B with zero leaked clusters) and cap `Fat16::read` at `FAT_FILE_MAX`.

3. **Raise `FS_IO_MAX` to 512 B (`src/syscall.rs`):**
   - Raise `FS_IO_MAX` from `64` to `512` (one 512-byte sector; backward-compatible with callers passing `<= 64` B; safe on the 16 KiB EL1 exception stack).

4. **Raise `user/work-libctos` to 64 KiB / 512 B (`user/work-libctos/src/main.rs`, `scripts/mkfat16.py`, `scripts/adr114-golden.py`):**
   - Raise `FILE_MAX` to `65_536` and `IO_MAX` to `512` in `work-libctos` (keeping `UART_MAX = 64` for `uart_write`).
   - `work-libctos` uses zero heap and zero statics — only stack-resident 512-byte read/write buffers and a 20-byte line buffer (~1.5 KiB peak inside the 4 KiB `LOADER_STACK_VA` page; ELF binary stays ~12 KiB, well under `APP_MAX = 64 KiB`).
   - Raise `WORKIN_MAX` in `scripts/mkfat16.py` and `FILE_MAX` in `scripts/adr114-golden.py` to `65_536`; leave the committed R1–R4 golden fixtures (`workin` 505 B, `workout` 447 B) unchanged.
   - Adjust the 5 `write_stop` budgets in `src/worksoak.rs` from `[0, 2, 5, 10, 15]` to `[0, 2, 4, 7, 10]` because `IO_MAX = 512` reduces a golden 447 B `/workapp` run from ~23 to ~13 sector writes.

5. **Raise `UNDO_MAX` and add targeted 64 KiB tests + fault stops (`src/virtio.rs`, `src/fat64k.rs`, `scripts/qemu-smoke.sh`):**
   - Raise `UNDO_MAX` in `src/virtio.rs` from `160` to `384` and deduplicate `UNDO` entries by LBA in `before_write` (recording only the pre-test contents of each unique sector). A full 65,536 B write touches ~133 unique LBAs across ~895 total sector writes, leaving ~3× headroom without `UNDO_OVERFLOW`.
   - Keep existing R3/R4 crash and soak sweeps on `/workout` (447 B) unchanged and fast.
   - Add `src/fat64k.rs` (`#[cfg(test)]`) with five tests enforced by `scripts/qemu-smoke.sh`:
     1. `fat64k_full_write_readback_and_remount`: 65,536 B write, `drop_handles()` remount, streaming readback, unlink with 0 leaked clusters and `FAT1 == FAT2`.
     2. `fat64k_over_cap_refused_without_leak`: 65,537 B write rejected with `FsError::TooBig` and 0 leaked clusters.
     3. `fat64k_overwrite_and_shrink_past_64_clusters`: 80-cluster (40,960 B) write, in-place overwrite, and `rename` shrink to 3 clusters freeing all 80 old clusters.
     4. `fat64k_el0_workapp_large_io`: EL0 `/workapp` processing 7,000 records (28,000 B in → 63,019 B out, 124 clusters) at `FS_IO_MAX = 512` with 0 cluster or handle leaks.
     5. `fat64k_targeted_fault_stops`: 5 targeted write-stop points (first data sector `k = 4`, early chain extend `k = 20`, mid-chain cluster > 64 FAT link `k = W/2`, final data sector `k = W - 2`, final directory-entry size update `k = W - 1`) verifying fail-closed recovery, zero `UNDO_OVERFLOW`, and 0 cluster leaks.

## Scope and explicit non-claims

- **QEMU `virt` TCG only; not real hardware.**
- **FAT16 `spc = 1` only; not POSIX, not journaled, not crash-atomic.** Memfs remains capped at `1,024 B` to protect the 64 KiB kernel heap.
- **`APP_MAX` remains 64 KiB** for ELF binaries on the FAT16 image; this ADR raises data file I/O, not ELF loader limits.
- A **virtual SError** keeps the existing fail-closed path ([ADR-053](ADR-053-taken-serror-hard-stop.md) / [ADR-111](ADR-111-n2-el2-shim-virtual-serror.md) / [ADR-114 R3c](ADR-114-r3c-virtual-serror.md)).
- `ctos` is a research / teaching kernel, not production and not a "secure OS". No claim that EL0 is isolated beyond the accepted ADR-091 sentence.
