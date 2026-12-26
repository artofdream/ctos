# 2026-12-26 — Step 4b hardware FP/NEON context switch & bounded model caps (ADR-123)

- **Branch:** `feat/step4b-inference-engine` (from `main` `43cca88`)
- **What changed:**
  - Enabled `CPACR_EL1.FPEN = 0b11` in early boot (`_start` in `src/main.rs` and `_secondary_entry` in `src/smp.rs`) and switched `aarch64-ctos.json` to hardfloat `+neon` so vendored `engine-core` runs `simd-neon` natively.
  - Extended `ExceptionContext` to 800 B with eager `q0..q31`, `fpcr`, `fpsr` save/restore across all 6 exception vectors, plus strict FP/SIMD zeroing on EL0 entry (`eret_to_el0_spsr_ttbr`) and EL0 exit (`return_from_el0`) while preserving EL1 callee-saved `q8..q15`.
  - Expanded `HEAP_FRAMES` from 16 (64 KiB) to 256 (1 MiB), added `FAT_RO_MODEL_MAX = 512 KiB` and `fat::read_ro_model` (leaving `FAT_FILE_MAX = 65_536` and all ADR-115 tests intact), raised `READDIR_MAX` to 32, and added `AppLimits::inference_limits()` (`INFER_APP_MAX_CPU_TICKS = 2_000`).
  - Added full Step 3 quantized GGUF fixtures > 64 KiB (`/modelq4` 111,520 B, `/modelq8` 164,256 B) to FAT16 and verified `simd-neon` vs `scalar` and host parity with zero frame leaks in both `cargo test` (230/230) and `./scripts/qemu-smoke.sh`.
- **Next (real hardware):** Raspberry Pi 5 bare-metal boot bring-up and multi-MiB read-only model mapping for trained language models.
- **Verified (2026-12-26 CET):** `./scripts/qemu-smoke.sh` exit `0` (`qemu-smoke: ok`); `cargo test` inside it 230/230 `[ok]`; `infer4b: fp fpen=1 simd=simd-neon`; `infer4b: ok model=/modelq4 bytes=111520 backend=simd-neon tokens=224,224,221,221,221,221 logit_bits=0x403a2152 budget=143264 neon_ticks=1547922 scalar_ticks=1415404` (TCG ticks, not a benchmark); `[profile.dev.package.engine-core] opt-level = 2` and smoke `TEST_TIMEOUT_SECS` default raised from 180 to 360 because the standalone `cargo test` took 4 min 48 s; `./scripts/check-public-ids.sh` `hits=0`.
