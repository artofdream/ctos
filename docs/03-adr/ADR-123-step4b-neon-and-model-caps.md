# ADR-123 — Step 4b hardware FP/NEON context switch and bounded model caps

- **Status:** **Accepted** (2026-12-27 CET). Merged via [#234](https://github.com/artofdream/ctos/pull/234) on 2026-12-26 11:57 CET (`fb41428c`, reviewed head `39c40848`); green `main` CI on `fb41428c`: [smoke 51937828410](https://github.com/artofdream/ctos/actions/runs/51937828410), [archify-honesty 51937828306](https://github.com/artofdream/ctos/actions/runs/51937828306), [pages 51937828394](https://github.com/artofdream/ctos/actions/runs/51937828394). Also green `main` CI on `32e3f628` (2026-12-27): [smoke 51973377489](https://github.com/artofdream/ctos/actions/runs/51973377489) (5/5 jobs, rerun of the NMI pin job included), [archify-honesty 51973377555](https://github.com/artofdream/ctos/actions/runs/51973377555), [pages 51973377560](https://github.com/artofdream/ctos/actions/runs/51973377560), whose `ubuntu-24.04`, `ubuntu-24.04-arm` and NMI pin smoke jobs log `qemu-smoke: Step 4b FP/NEON + FAT16 RO model (/modelq4, 111520 B) simd-neon parity ok`. QEMU `virt` TCG only; TCG tick counts are emulator counts, not a NEON speedup; Raspberry Pi 5 bare-metal boot not probed. Changes **no claim**; does not widen ADR-091 rev 4 or ADR-106. Do not self-merge ([ADR-002](ADR-002-pr-identity-split.md)).
- **Date:** 2026-12-26 (CET)
- **Base:** `main` `43cca88` (after Step 4a / PR #233)
- **Upstream engine:** `artofdream/rust-inference-engine` commit `7f0a71e` (vendored in `vendor/engine-core`, zero external dependencies)
- **Related:** [ADR-038](ADR-038-identity-heap-unmap.md), [ADR-092](ADR-092-el0-reachability.md), [ADR-097](ADR-097-el0-text-xo.md), [ADR-098](ADR-098-pan-keep-after-el0.md), [ADR-114 R4b](ADR-114-r4b-resource-limits.md), [ADR-115](ADR-115-file-cap-64kib.md), [ADR-122](ADR-122-step4a-bare-metal-inference.md)

## Context

[ADR-122](ADR-122-step4a-bare-metal-inference.md) landed Step 4a with `engine-core` running under `aarch64-ctos.json` (`softfloat`, `-neon`) inside the 64 KiB TTBR1 kernel heap and left four explicit OS capabilities for Step 4b:

1. Hardware FP/NEON enable (`CPACR_EL1.FPEN = 0b11`) with deterministic, leak-free context save/restore across EL1 and EL0 transitions.
2. Larger kernel heap and bounded read-only model file loading beyond the 64 KiB `FAT_FILE_MAX` cap (ADR-115) without relaxing writable/general FAT16 limits.
3. Longer bounded EL0 CPU tick budget for inference apps without relaxing default app limits (ADR-114 R4b).
4. End-to-end verification of `engine-core` `KernelBackend::Simd` (`simd-neon`) vs `KernelBackend::Scalar` and host parity on full quantized GGUF fixtures > 64 KiB.

## Decision

Keep every existing `ctos` security invariant (ADR-092 EL0 reachability, ADR-097 3-page XO EL0 sandbox, ADR-098 PAN across EL0 return, ADR-114 R3/R4 fault & resource limits, ADR-115 64 KiB writable FAT16 cap, ADR-118 PSCI exit, ADR-120 orphan-cluster reclaim, ADR-122 Step 4a probes) intact while adding bounded Step 4b capabilities:

1. **Hardware FP/NEON enable + eager save/restore + EL0 isolation:**
   - `src/main.rs` (`_start`) and `src/smp.rs` (`_secondary_entry`): set `CPACR_EL1.FPEN = 0b11` (bits `21:20`) in early assembly before any Rust code runs. (`tools/el2-shim` already clears `CPTR_EL2.TFP`.)
   - `aarch64-ctos.json`: switch from `softfloat` / `-neon` to hardfloat `+v8a,+pan,+strict-align,+neon`, enabling `engine-core`'s `simd-neon` kernels (`dot_f32_neon`, `dot_q8_0_neon`, `dot_q4_0_neon`) with zero changes to `vendor/engine-core`. Existing EL0 app target JSONs remain untouched so 1-page XO code sizes stay unchanged.
   - `src/exception.rs`: extend `ExceptionContext` from 272 B to 800 B (compile-time asserted) by appending `q: [[u64; 2]; 32]`, `fpcr: u64`, and `fpsr: u64` after `esr`. All six exception vectors (`sync_current_el`, `irq_current_el`, `sync_lower_el`, `irq_lower_el`, `fiq_lower_el`, `serror_lower_el`) eagerly save and restore full FP/SIMD state on the 16 KiB `SP_EL1` exception stack via shared `save_fp` / `restore_fp` macros.
   - `eret_to_el0_spsr_ttbr`: saves EL1 callee-saved `q8..q15`, `fpcr`, `fpsr` on the kernel stack, zeroes all `q0..q31`, `fpcr`, `fpsr` immediately before `eret` (zero kernel-to-EL0 leak), declares `v0..v7, v16..v31` as `lateout` clobbers, and restores EL1's saved state on return.
   - `return_from_el0`: zeroes `ctx.q`, `ctx.fpcr`, `ctx.fpsr` on every EL0 exit path (`SYS_EXIT`, fault, CPU-budget kill, SError) so zero EL0 FP/SIMD state leaks back to EL1 or into subsequent EL0 runs.

2. **Bounded memory, read-only model cap, and EL0 inference CPU budget:**
   - `src/heap.rs`: expand `HEAP_FRAMES` from `16` (64 KiB) to `256` (1 MiB) inside the 128 MiB QEMU `virt` frame pool; ADR-038 identity-heap unmapping (`tear_identity_heap`) continues to unmap the full heap range.
   - `src/vfs.rs` & `src/fat.rs`: keep `FAT_FILE_MAX = 65_536` (64 KiB, ADR-115) unchanged for all writable/general VFS paths and `fat64k` tests. Add `FAT_RO_MODEL_MAX = 512 * 1024` (512 KiB) and `fat::read_ro_model(path, max_bytes)` (read-only cluster-chain reader enforcing `min(max_bytes, FAT_RO_MODEL_MAX)` with `FsError::TooBig`), and raise `READDIR_MAX` from `16` to `32` to accommodate the additional root model files.
   - `src/loader.rs`: keep `DEFAULT_APP_MAX_PAGES = 3` and `DEFAULT_APP_MAX_CPU_TICKS = 200` unchanged; add `INFER_APP_MAX_CPU_TICKS = 2_000` and `AppLimits::inference_limits()` used by `/inferapp`.

3. **Full quantized GGUF fixtures > 64 KiB on FAT16:**
   - Committed `tests/fixtures/step4b/tiny_lm_q4_0.gguf` (111,520 B, budget 143,264 B) and `tests/fixtures/step4b/tiny_lm_q8_0.gguf` (164,256 B, budget 196,000 B) from `artofdream/rust-inference-engine@7f0a71e`, mounted on FAT16 as `/modelq4` and `/modelq8`.
   - Verified in both `cargo test` (230/230) and `./scripts/qemu-smoke.sh`: `simd-neon` matches `scalar` and host reference tokens and logits (`<= 1e-5`) with zero leaked physical frames.

## Caveats & what remains for real hardware

- **QEMU `virt` TCG only:** `CNTPCT_EL0` tick counts under unoptimized `dev` builds in QEMU TCG are emulator artifacts (in debug TCG, uninlined NEON intrinsics and TCG vector helpers can take more ticks than scalar). Hardware NEON speedups (2.52x–2.95x on Cortex-A76) are measured separately in `artofdream/rust-inference-engine` on Linux ARM64; bare-metal Raspberry Pi 5 boot remains unprobed.
- **Synthetic weights & bounded 1 MiB heap:** fixtures are deterministic synthetic models (111–164 KiB); multi-hundred-MiB trained language models will require multi-MiB read-only model mappings and real-board DRAM bring-up.

## Verification (local, x86_64 host, QEMU `virt` TCG `-cpu cortex-a76`, 2026-12-26 CET)

- `./scripts/qemu-smoke.sh`: exit `0`, final line `qemu-smoke: ok`. Step 4a markers still present (`qemu-smoke: Step 4a bare-metal engine-core (Q8_0) + EL0 /inferapp (/inferout exact) ok`).
  - `infer4b: fp fpen=1 simd=simd-neon`
  - `infer4b: ok model=/modelq4 bytes=111520 backend=simd-neon tokens=224,224,221,221,221,221 logit_bits=0x403a2152 budget=143264 neon_ticks=1547922 scalar_ticks=1415404`
  - `qemu-smoke: Step 4b FP/NEON + FAT16 RO model (/modelq4, 111520 B) simd-neon parity ok`
  - The guest logit bits `0x403a2152` (2.908284) differ from the host reference `0x403a2154` by about 4.8e-7, inside the `<= 1e-5` tolerance.
  - Under TCG, `neon_ticks` (1,547,922) is slightly above `scalar_ticks` (1,415,404); these are emulator counts, not a speed claim.
- `cargo test` inside that smoke run: 230 tests `[ok]`, 0 failed, including `fp_neon_el0_preserved_across_svc_and_isolated`, `fp_cpacr_el1_fpen_enabled_and_neon_executes_in_el1`, `fp_simd_preserved_across_el1_sync_and_irq`, `infer4b_app_limits_preserve_defaults_and_extend_inference_budget`, `infer4b_fat_ro_model_q4_0_neon_matches_scalar_and_host`, `infer4b_fat_ro_model_q8_0_neon_matches_scalar_and_host` (the `/modelq8` 164,256 B parity check runs here).
- `[profile.dev.package.engine-core] opt-level = 2` keeps the vendored NEON kernels optimized in dev/test builds. A standalone `cargo +nightly-2026-09-12 test` passed 230/230 in 4 min 48 s, which is over the old 180 s smoke test timeout, so `scripts/qemu-smoke.sh` now defaults `TEST_TIMEOUT_SECS` to `360` (override with `CTOS_TEST_TIMEOUT`).
- `./scripts/check-public-ids.sh`: `public-ids: ok files=660 hits=0`.
