# ADR-122 — Step 4a bare-metal inference integration (`engine-core` + EL0 `/inferapp`)

- **Status:** **Accepted** (2026-12-27 CET). Merged via [#233](https://github.com/artofdream/ctos/pull/233) on 2026-12-26 01:17 CET (`43cca885`, reviewed head `368fa64c`); green `main` CI on `43cca885`: [smoke 51869681699](https://github.com/artofdream/ctos/actions/runs/51869681699), [archify-honesty 51869681708](https://github.com/artofdream/ctos/actions/runs/51869681708), [pages 51869681635](https://github.com/artofdream/ctos/actions/runs/51869681635). Also green `main` CI on `32e3f628` (2026-12-27): [smoke 51973377489](https://github.com/artofdream/ctos/actions/runs/51973377489) (5/5 jobs, rerun of the NMI pin job included), [archify-honesty 51973377555](https://github.com/artofdream/ctos/actions/runs/51973377555), [pages 51973377560](https://github.com/artofdream/ctos/actions/runs/51973377560), whose `ubuntu-24.04`, `ubuntu-24.04-arm` and NMI pin smoke jobs log `qemu-smoke: Step 4a bare-metal engine-core (Q8_0) + EL0 /inferapp (/inferout exact) ok`. QEMU `virt` TCG only (`softfloat`, `-neon`, scalar backend); Raspberry Pi 5 bare-metal boot not probed. Changes **no claim**; does not widen ADR-091 rev 4 or ADR-106. Do not self-merge ([ADR-002](ADR-002-pr-identity-split.md)).
- **Date:** 2026-12-25 (CET)
- **Base:** `main` `f4e1e944` (after PR #231)
- **Upstream engine:** `artofdream/rust-inference-engine` commit `7f0a71e` (`crates/engine-core`, MIT, `#![no_std]` + `alloc`, zero external dependencies)
- **Related:** [ADR-092](ADR-092-el0-reachability.md), [ADR-097](ADR-097-el0-text-xo.md), [ADR-114 R4b](ADR-114-r4b-resource-limits.md), [ADR-115](ADR-115-file-cap-64kib.md)

## Capability checklist (verified from `ctos` source)

| Capability | Verified `ctos` state | Source |
|---|---|---|
| Build target | `aarch64-ctos.json` (`aarch64-unknown-none`, `softfloat`, `+v8a,+pan,+strict-align,-neon`, static, `panic=abort`) | `aarch64-ctos.json`, `.cargo/config.toml` |
| Program format | Static ELF64 LE AArch64 `ET_EXEC` on FAT16 (`<= 64 KiB`) | `src/loader.rs`, `build.rs` |
| EL0 memory | Strictly 3 pages: 1 RO page (`0x8000_0000`, ELF headers + `.rodata`), 1 XO text page (`0x8000_2000`), 1 stack page (4 KiB at `0x8000_7000`); `Perm::Rw` disallowed; no EL0 heap | `src/loader.rs` (ADR-097, ADR-114 R4b) |
| EL1 kernel memory | 64 KiB fixed TTBR1 heap (`HEAP_FRAMES = 16`), 64 KiB EL1 stack, ~1.5 MiB `.text+.rodata` window before `0x4020_1000` | `src/heap.rs`, `linker.ld` |
| Files | FAT16 `<= 64 KiB` per file, `FS_IO_MAX = 512 B` per syscall; memfs `<= 1 KiB` | `src/vfs.rs` (ADR-115) |
| Arguments | None (fixed VFS paths) | `libctos/src/lib.rs` |
| FP / SIMD | Kernel and user built `softfloat`, `-neon`; hardware FP/NEON in EL0 is **Unknown / untested** | `aarch64-ctos.json` |
| Time | `CNTPCT_EL0` readable from EL0; `DEFAULT_APP_MAX_CPU_TICKS = 200` | `src/timer.rs`, `src/loader.rs` |
| Cores / threads | Single core in default boot; no EL0 threads | `src/main.rs` |
| Output | PL011 UART (`<= 64 B`/call) + FAT16 `fs_write` | `libctos/src/lib.rs` |
| Hardware | QEMU `virt` TCG (`-cpu cortex-a76`); Raspberry Pi 5 bare-metal boot **not probed** | `scripts/qemu-aarch64.sh` |

## Decision

Keep every existing `ctos` security invariant, EL0 page allowlist (ADR-097), resource cap (ADR-114 R4b/R4c), and offline-reproducible build policy completely intact, and verify Step 4a across **both** bare-metal layers:

1. **Vendored `engine-core` (`vendor/engine-core`, pinned to `7f0a71e`):**
   - Vendored verbatim as a zero-dependency path crate so GitHub Actions CI and Docker stay 100% offline-reproducible without private git credentials.
   - Exercised in `src/infer.rs` on `aarch64-ctos` (`softfloat`, `-neon`) inside the unchanged 64 KiB TTBR1 kernel heap using deterministic GGUF v3 `Q8_0` (12,192 B, total budget 15,904 B) and `Q4_0` (8,352 B, total budget 12,064 B) tiny Llama fixtures (`vocab=16, dim=32, hidden=32, layers=1, heads=2, ctx=16`).
   - Asserts exact 6/6 greedy token parity and logit parity against the host `engine-core` scalar reference, plus zero leaked physical frames.

2. **EL0 integer digit inference app (`user/infer-libctos`, FAT `/inferapp`):**
   - Implements the Chapter 13 "without OS changes" route: runs strictly inside the unchanged 3-page EL0 sandbox (1 RO + 1 XO + 1 stack page, 0 RW pages, 0 heap, pure `i8`/`i32` arithmetic).
   - Reads FAT `/inferin` (CTIN v1: `64 -> 16 -> 10` `i8`/`i32` MLP + 10 8x8 digit templates, 1,954 B) in 512 B `fs_read` chunks, computes the two-layer ReLU forward pass on the 4 KiB stack, publishes `/inferout` via `/infertmp` + `fs_sync` + `fs_rename`, and prints `infer: ok samples=10 matched=10 ticks=<n>`.
   - Verified byte-for-byte against the independent Python integer reference both in-guest (`src/infer.rs`) and host-side (`scripts/mkfat16.py --check-inferout`).

## Caveats & what remains for Step 4b / real hardware

- **QEMU `virt` TCG only:** all timing (`CNTPCT_EL0` ticks) is coarse emulator timing, not a performance benchmark and not a Raspberry Pi 5 bare-metal claim.
- **Synthetic tiny fixtures:** the GGUF fixtures are synthetic deterministic models sized to fit inside the 64 KiB kernel heap; real language models (tens to hundreds of MiB) require Step 4b OS changes (larger read-only model mapping, larger file cap, longer EL0 CPU budget, and hardware FP/NEON enable + save/restore).
- **Softfloat / `-neon`:** `engine-core` uses its scalar fallback on `aarch64-ctos.json`; AArch64 NEON on `ctos` awaits explicit FP/SIMD context-switch support.
