# ADR-114 R3d — Memory exhaustion (`TooManyLoads` and fixed-buffer overflow)

- Status: **Accepted** (2026-12-21 CET). Merged via [#205](https://github.com/artofdream/ctos/pull/205) (`c8fd82c5`); green `main` CI: [smoke run 50812696944](https://github.com/artofdream/ctos/actions/runs/50812696944). Nothing in this document changes a claim beyond the R3d ledger row; parent ADR-114 stays **Planned**. Do not self-merge ([ADR-002](ADR-002-pr-identity-split.md)).
- Date: 2026-12-21 (CET)
- Base: main `8e06c53` (after [#204](https://github.com/artofdream/ctos/pull/204)).
- Machine: on-prem amd64 throwaway clone (QEMU `virt` TCG). No cloud, no CloudAgent, no AWS call.
- Related: [ADR-114](ADR-114-first-target-workload-record-processing.md) (parent, R3 criterion 2), [ADR-114 R3a](ADR-114-r3a-fault-tests.md), [ADR-114 R3b](ADR-114-r3b-read-errors.md), [ADR-114 R3c](ADR-114-r3c-virtual-serror.md), [ADR-114 R4](ADR-114-r4-soak-restart.md), [ADR-115](ADR-115-file-cap-64kib.md) (64 KiB FAT16 file cap / 512 B `FS_IO_MAX`).
- Not touched: boot kernel logic, `user/work-libctos`, `libctos/`, `Cargo.toml`, workflows, the ADR-091 rev 4 and ADR-106 sentences.

## Question

ADR-114 R3 criterion 2 requires proving memory-exhaustion handling for the first target workload:

> **Memory exhaustion**: input that would overflow the app's fixed buffers, and a deliberately over-sized image (more than 8 load pages). Expected: the app refuses with a named reason, or the loader refuses (`TooManyLoads`); never a write outside the app's pages.

Do both paths fail closed in QEMU `virt` with zero leaked physical frames, VFS handles, or FAT16 clusters, and leave the kernel and loader healthy for a subsequent golden `/workapp` run?

## What was added (test-only + smoke checks)

1. **Oversized ELF images (`src/loader.rs`, `src/workfault.rs`)**:
   - `loader_rejects_too_many_load_segs`: 9 `PT_LOAD` segments (`> MAX_SEGS = 8`) rejected by `parse_elf64` with `ParseError::TooManyLoads`; `run_image_status` returns `None`; 0 frames allocated (`frame::bump_next()` unchanged); `!el0::is_active()`.
   - `loader_rejects_too_many_load_pages_single_seg`: 1 `PT_LOAD` segment spanning 9 pages (`memsz = 9 * 4096 > MAX_PAGES = 8`) rejected by `plan_pages` with `ParseError::TooManyLoads` before any `frame::alloc()` or PTE write.
   - `loader_rejects_too_many_load_pages_multi_seg`: 3 `PT_LOAD` segments x 3 pages = 9 pages (`nseg <= MAX_SEGS`, total pages `> MAX_PAGES`) rejected with `ParseError::TooManyLoads`.
   - `r3d_oversized_elf_rejected_too_many_loads`: exercises all three shapes plus a 9-page segment carrying a full 4 KiB `0xAA` file payload (`filesz = 4096`), confirms `TooManyLoads`, `run_image_status == None`, zero frame/handle leaks, and a subsequent golden `/workapp` run.
2. **Output buffer / `FILE_MAX` overflow (`r3d_output_too_big_fails_closed` in `src/workfault.rs`)**:
   - Valid `/workin` (<= 64 KiB) of 7,282 `1,0
` records (29,128 B in -> 65,538 B expanded records > 65,536 B `FILE_MAX`, mid-stream overflow) and 7,281 `1,0
` records (29,124 B in -> 65,529 B records + 19 B trailer = 65,548 B > 65,536 B, exact trailer-boundary overflow).
   - Both exit 1 with exact marker `work: fail reason=output_too_big`, keep the previous `/workout` byte-for-byte intact, remove `/worktmp`, leak 0 frames / 0 handles / 0 FAT16 clusters (FAT1 == FAT2 mirror intact), and recover cleanly on the next golden run.
3. **Line buffer overflow (`r3d_overlong_lines_bounded_and_rejected` in `src/workfault.rs`)**:
   - Input mixing valid records (`1,42`, `2,-7`) with lines far longer than the app's fixed `LINE_MAX = 20` buffer: 21 B (`LINE_MAX + 1`), 1,200 B (60 x `LINE_MAX`, spanning 3 x 512 B `IO_MAX` chunks), and a 700 B truncated final line with no `
`.
   - Confirms exit 0, exact marker `work: ok records=2 rejected=3 ticks=<n>`, exact `/workout` (`1,42,f27a
2,-7,80e8
ok=2 rejected=3
`), no `/worktmp`, 0 leaks, and clean golden recovery.
4. **Smoke wiring (`scripts/qemu-smoke.sh`)**:
   - Requires all three exact `workfault: mem-exhaust ...` lines in `cargo test` serial output, plus a negative control ensuring `frames_leaked=1` is rejected by the grep.

## Caveats

QEMU `virt` TCG only, not real hardware. This tests the loader's 8-segment / 8-page cap and the record app's fixed buffers (`LINE_MAX`, `IO_MAX`, `FILE_MAX`); per-app CPU/memory/handle quotas (ADR-114 R4 resource limits) and app-crash survival (ADR-114 R3.3) remain separate future slices. A **virtual SError** during a run is not injected here and keeps the existing fail-closed path ([ADR-053](ADR-053-taken-serror-hard-stop.md) / [ADR-111](ADR-111-n2-el2-shim-virtual-serror.md) / [ADR-112](ADR-112-b3-graviton-real-hardware-serror-plan.md) / [ADR-114 R3c](ADR-114-r3c-virtual-serror.md)). ctos is a research / teaching kernel, not a "secure OS", not production, not POSIX.

## Consequences

- Test-only code in `src/loader.rs` and `src/workfault.rs`, plus smoke checks in `scripts/qemu-smoke.sh`; boot kernel and `/workapp` binary are unchanged.
- Ledger row **Verified** (2026-12-21 CET) after merge of #205 (`c8fd82c5`) and green `main` CI. Parent ADR-114 stays **Planned** (R3.3 app-crash survival and R4 per-app resource limits remain open).
