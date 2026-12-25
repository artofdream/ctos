# 2026-12-25 — Step 4a bare-metal inference integration (ADR-122)

- **Branch:** `feat/step4a-inference-engine` (from `main` `f4e1e944`)
- **What changed:**
  - Vendored `engine-core` (`artofdream/rust-inference-engine@7f0a71e`, `#![no_std]` + `alloc`, zero external deps) into `vendor/engine-core/`.
  - Added `src/infer.rs` running `engine-core` GGUF v3 `Q8_0` and `Q4_0` deterministic tiny Llama fixtures inside the unchanged 64 KiB TTBR1 kernel heap under `aarch64-ctos.json` (`softfloat`, `-neon`), asserting exact host token + logit parity and zero frame leaks.
  - Added `user/infer-libctos/` (FAT `/inferapp`), a strict 3-page EL0 integer digit inference app (ADR-097 / ADR-114 R4b unchanged) reading `/inferin` and publishing `/inferout` via `/infertmp` + `fs_sync` + `fs_rename`.
  - Added `scripts/step4a-infer-fixture.py`, committed deterministic fixtures under `tests/fixtures/step4a/`, wired `build.rs`, `scripts/mkfat16.py`, `scripts/qemu-aarch64.sh`, `scripts/qemu-smoke.sh`, and documented the capability checklist and caveats in `docs/03-adr/ADR-122-step4a-bare-metal-inference.md`.
- **Next (Step 4b / hardware):** hardware FP/NEON enable & context save/restore, larger RO model mappings and file caps for real multi-MiB models, and real Raspberry Pi 5 boot probing.
