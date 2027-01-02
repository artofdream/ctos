# ADR-124 — EL0 tiny LM execution (Step 4b follow-up)

- **Status:** **Accepted** (2026-12-27 CET). Merged via [#237](https://github.com/artofdream/ctos/pull/237) on 2026-12-26 17:11 CET (`32e3f628`, reviewed head `36e16aa9`); green `main` CI on `32e3f628` (2026-12-27): [smoke 51973377489](https://github.com/artofdream/ctos/actions/runs/51973377489) (5/5 jobs, rerun of the NMI pin job included), [archify-honesty 51973377555](https://github.com/artofdream/ctos/actions/runs/51973377555), [pages 51973377560](https://github.com/artofdream/ctos/actions/runs/51973377560), whose `ubuntu-24.04`, `ubuntu-24.04-arm` and NMI pin smoke jobs log `qemu-smoke: ADR-124 EL0 tiny LM (/lmapp + /modelq4, 111520 B) simd-neon parity ok`. QEMU `virt` TCG only; synthetic fixtures, not trained models; not a real-board benchmark and not a claim of full process isolation. Changes **no claim**; does not widen ADR-091 rev 4 or ADR-106. Do not self-merge ([ADR-002](ADR-002-pr-identity-split.md)).
- **Date:** 2026-12-26 (CET)
- **Base:** `main` `beebb59` (after Step 4b / PR #234)
- **Upstream engine:** `artofdream/rust-inference-engine` commit `7f0a71e` (vendored in `vendor/engine-core`, zero external dependencies)
- **Related:** [ADR-092](ADR-092-el0-reachability.md), [ADR-097](ADR-097-el0-text-xo.md), [ADR-098](ADR-098-pan-keep-after-el0.md), [ADR-114 R4b](ADR-114-r4b-resource-limits.md), [ADR-115](ADR-115-file-cap-64kib.md), [ADR-122](ADR-122-step4a-bare-metal-inference.md), [ADR-123](ADR-123-step4b-neon-and-model-caps.md)

## Context

[ADR-123](ADR-123-step4b-neon-and-model-caps.md) enabled hardware FP/NEON (`CPACR_EL1.FPEN = 0b11`), eager `q0..q31`/`fpcr`/`fpsr` save/restore with EL0 scrubbing, a 1 MiB kernel heap, and bounded 512 KiB read-only FAT16 model loading (`FAT_RO_MODEL_MAX`), and verified `engine-core` (`simd-neon`) on full Step 4b quantized GGUF fixtures (`/modelq4` 111,520 B, `/modelq8` 164,256 B) in kernel space (EL1).

The remaining Chapter 01 Step 4b gate is moving the tiny LM execution itself from EL1 into an EL0 user program while keeping every existing `ctos` default cap and security property intact.

## Decision

Keep every existing default 3-page app limit (`AppLimits::default_limits()`: `3` pages, `2` handles, `200` CPU ticks, `65,536 B` output; `FAT_FILE_MAX = 65,536 B`), ADR-097 execute-only text, ADR-098 PAN across EL0 return, and ADR-092 EL0-reachability rules intact while adding an explicit, opt-in EL0 LM execution path:

1. **Freestanding EL0 tiny LM binary (`user/lm-libctos`, FAT `/lmapp`):**
   - Built as a freestanding AArch64 EL0 Rust ELF (`+v8a,+strict-align,+neon`, hardfloat) linked against `libctos` and vendored `engine-core`, linked with `-zmax-page-size=4096` (~62 KiB ELF on FAT16, capped at 192 KiB at the time; 224 KiB with `+dotprod` since [ADR-127](ADR-127-el0-lm-dotprod.md)).
   - Uses a single-threaded coalescing free-list allocator inside its own 512 KiB `.bss` heap; zero kernel heap is exposed to EL0.
   - Receives `model_len` in `x0` on `ERET`, reads the kernel-mapped read-only GGUF model directly at `LM_MODEL_VA` (`0x800f_0000`), runs `engine-core` `KernelBackend::Simd` (`simd-neon`), emits `lm: ok t=<6 tokens> l=0x<logit_bits> b=<budget>`, and exits `0`.
   - Existing EL0 user apps (`hello-libctos`, `infer-libctos`, `work-libctos`, `tel-libctos`, etc.) remain `softfloat` / `-neon` in the unchanged 3-page ADR-097 layout.

2. **Bounded opt-in ADR-124 VA slots (`src/paging.rs`, `src/loader.rs`):**
   - Four explicit slots inside `MAP_WINDOW` (`0x8000_0000..0x8020_0000`), strictly disjoint from the five standard ADR-092 slots (`0x8000_0000..0x8000_a000`) and strictly below `REACH_PLANT_VA_SLOT` (`0x8019_0000`):
     - `lm-ro` `[0x8001_0000, 0x8002_0000)` (64 KiB, EL0-RO + NX: ELF headers + `.rodata`)
     - `lm-text` `[0x8002_0000, 0x8005_0000)` (192 KiB, EL0 execute-only XO + PXN: `.text`)
     - `lm-rw` `[0x8005_0000, 0x800f_0000)` (640 KiB, EL0-RW + NX: `.data`/`.bss`/heap + 16 KiB stack at top)
     - `lm-model` `[0x800f_0000, 0x8017_0000)` (512 KiB, EL0-RO + NX: kernel-mapped read-only GGUF model matching `FAT_RO_MODEL_MAX`)
   - Added to `EL0_ALLOW` so live `paging::el0_reach(true)` walks taken while `/lmapp` is executing pass with `leaks=0`, while off-allowlist leaves (`0x8019_0000`), kernel-PA leaves, TTBR1 EL0 leaves, and W+X leaves continue to fail closed.
   - Gated behind `AppLimits::lm_limits()` (`allow_lm_slots: true`, `max_pages: 352`, `max_handles: 2`, `max_cpu_ticks: 2_000`, `max_output_bytes: 65_536`). Both `AppLimits::default_limits()` and `AppLimits::inference_limits()` keep `allow_lm_slots: false` and `max_pages: 3` and reject `/lmapp`.
   - `src/frame.rs`: increase `FREE_STACK` from `16` to `512` (4 KiB `.bss`, matching `MAP_WINDOW` 512 pages) so `teardown_vec` recycles every frame mapped for an EL0 LM run with zero leaked frames.
   - Any **virtual SError** or CPU-budget kill during an EL0 LM run follows the existing fail-closed teardown path.

3. **User-space FP/NEON save/restore verification across syscalls and timer IRQs:**
   - `src/el0.rs` adds `fp_neon_el0_preserved_across_timer_irq_and_svc`: runs EL0 with IRQs enabled (`eret_to_el0`) and timer ticks armed, populates distinct 128-bit sentinels across `v0..v31` plus non-zero `FPCR` (`RMode=RP`) and `FPSR` (`IOC|IXC`), triggers `SYS_YIELD` and >= 2 real `CNTP` timer IRQs while EL1 actively clobbers `v0..v7, v16..v31, FPCR, FPSR`, and verifies every EL0 register survives bit-for-bit intact.

## Verification Scope & Honest Limits

- Verified on QEMU `virt` TCG (`-cpu cortex-a76`, `-m 128M`) via `cargo test` and `./scripts/qemu-smoke.sh`.
- Host parity checked for both `/modelq4` (111,520 B: tokens `224,224,221,221,221,221`, budget `143,264`, first logit within `<= 1e-5` of host `0x403a2154`) and `/modelq8` (164,256 B: tokens `224,224,244,237,204,231`, budget `196,000`, first logit bit-exact `0x40513364`).
- Not a real-board benchmark and not a claim of full process isolation; a live walk of this kernel's own page tables on QEMU TCG only.
- Merged in [#237](https://github.com/artofdream/ctos/pull/237) (`32e3f628`) and `main` CI on `32e3f628` is green, so ADR-124 is **Accepted** and its honesty-ledger row is **Verified** (recorded 2026-12-27 CET).

## Later Layout Change (ADR-127, 2027-01-02 CET)

The layout recorded above is the original ADR-124 layout. [ADR-127](ADR-127-el0-lm-dotprod.md) (Accepted 2027-01-02; no claim change) builds EL0 `/lmapp` with `+dotprod` and sets the current layout to:

- `lm-ro` `[0x8001_0000, 0x8002_0000)` (64 KiB)
- `lm-text` `[0x8002_0000, 0x8005_8000)` (224 KiB)
- `lm-rw` `[0x8005_8000, 0x800f_8000)` (640 KiB, including the 32 KiB stack at top)
- `lm-model` `[0x800f_8000, 0x8017_8000)` (512 KiB)

Permissions, `AppLimits::lm_limits()` (352 pages / 2,000 ticks), and the historical ADR-124 status are unchanged.
