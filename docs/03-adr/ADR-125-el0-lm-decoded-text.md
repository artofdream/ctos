# ADR-125 — EL0 tiny LM decoded-text output

- **Status:** **Accepted** (2026-12-27 CET). Merged via [#239](https://github.com/artofdream/ctos/pull/239) (`feat/el0-lm-decoded-text`) on 2026-12-27 11:43 CET (`e2274db6`, reviewed head `537ca806`); green `main` CI on `e2274db6` (2026-12-27 12:34 CET): [smoke 52096639388](https://github.com/artofdream/ctos/actions/runs/52096639388) (5/5 jobs), [archify-honesty 52096639346](https://github.com/artofdream/ctos/actions/runs/52096639346), [pages 52096639447](https://github.com/artofdream/ctos/actions/runs/52096639447), whose `ubuntu-24.04`, `ubuntu-24.04-arm` and NMI pin smoke jobs log `qemu-smoke: ADR-125 EL0 tiny LM decoded text (/lmapp + /modelq4, text_bytes=18) host parity ok`. QEMU `virt` TCG only; synthetic untrained fixtures, so the decoded text is six U+FFFD replacement characters, not language; not a real-board result and not a claim of full process isolation. Changes **no claim**; does not widen ADR-091 rev 4 or ADR-106. Do not self-merge ([ADR-002](ADR-002-pr-identity-split.md)).
- **Date:** 2026-12-27 (CET)
- **Base:** `main` `3b4cf6ac` (after [ADR-124](ADR-124-el0-tiny-lm.md) acceptance in #238)
- **Upstream engine:** `artofdream/rust-inference-engine` commit `7f0a71e` (vendored in `vendor/engine-core`, `#![no_std]` + `alloc`, zero external dependencies). The vendored `tokenizer.rs` already provides `Tokenizer::from_gguf` and `Tokenizer::decode` for `tokenizer.ggml.model = "llama"` vocabularies with `<0xXX>` byte-fallback tokens, so no re-vendor was needed. Upstream `main` has since added GPT-2 byte-level BPE support; that is not required by the Step 4b fixtures and was not pulled in.
- **Related:** [ADR-122](ADR-122-step4a-bare-metal-inference.md), [ADR-123](ADR-123-step4b-neon-and-model-caps.md), [ADR-124](ADR-124-el0-tiny-lm.md)

## Context

[ADR-124](ADR-124-el0-tiny-lm.md) moved tiny LM execution into the freestanding EL0 program `user/lm-libctos` (FAT `/lmapp`), which reports generated token IDs, first-logit bits, and the memory budget. The remaining Chapter 13 user-program gate is for that EL0 program to turn its generated tokens back into text.

## Decision

1. **EL0 decode path (`user/lm-libctos/src/main.rs`):**
   - After `generate_greedy_with` and the existing argmax check, `/lmapp` builds `engine_core::Tokenizer::from_gguf(&gguf)` from the same kernel-mapped read-only model at `lm-model` (`0x800f_0000` at the time; `0x800f_8000` since [ADR-127](ADR-127-el0-lm-dotprod.md)) and calls `tokenizer.decode(&out.generated_tokens, true)`, which skips `<bos>`/`<eos>` and expands `<0xXX>` byte-fallback pieces to raw bytes, then applies lossy UTF-8 conversion exactly as engine-core defines it.
   - It emits a new line `lm: text=<decoded UTF-8>\n` **before** the unchanged final line `lm: ok t=... l=0x... b=...\n`, so the kernel's "last EL0 `uart_write`" capture still sees the ADR-124 parity line.
   - Fail-closed tokens: `lm: fail reason=tokenizer` (12), `lm: fail reason=decode` (13), `lm: fail reason=text_len` (14) if `lm: text=` + text + newline would exceed the 64-byte `uart_write` limit.
   - No new VA slots, pages, or limits: the tokenizer lives in the existing 512 KiB EL0 `.bss` heap and the existing ADR-124 slots (`lm-ro`, `lm-text`, `lm-rw`, `lm-model`).

2. **Fixtures:** `tests/fixtures/step4b/tiny_lm_q4_0.gguf` (111,520 B) and `tiny_lm_q8_0.gguf` (164,256 B) already carry `tokenizer.ggml.model = "llama"`, a 280-entry `tokenizer.ggml.tokens` table (`<unk>`, `<bos>`, `<eos>`, `<0x00>`..`<0xFF>`, then word pieces), and bos/eos/unk IDs. Fixtures, weights, generated tokens, and logit bits are unchanged.

3. **Decoded-text contract:**
   - Q4_0 generated tokens `224,224,221,221,221,221` are pieces `<0xDD> <0xDD> <0xDA> <0xDA> <0xDA> <0xDA>`.
   - Q8_0 generated tokens `224,224,244,237,204,231` are pieces `<0xDD> <0xDD> <0xF1> <0xEA> <0xC9> <0xE4>`.
   - Both byte sequences are invalid UTF-8, so the decoded text is six U+FFFD replacement characters (18 bytes, `EF BF BD` x 6) for both models. The fixtures are synthetic and untrained, so the output is not meaningful language; the gate is exact byte parity with the engine-core decoder, not text quality.
   - The prompt `[1, 3, 4, 5]` is not included in the decoded line.

4. **UART capture bounds (`src/syscall.rs`):** one `uart_write` is still capped at `UART_WRITE_MAX = 64` bytes (public ABI unchanged). The decoded-text line is 28 bytes. Because it is not the last write, the kernel adds a bounded append-only log (`UART_LOG_MAX = 256` bytes) of every successful EL0 `uart_write` since the last clear, reset together with the last-write capture. An overflow marks the log invalid for the parity check.

5. **Parity checks (`src/infer.rs`):** the kernel re-decodes the parsed EL0 tokens from the same model bytes with the same vendored `Tokenizer` and requires the EL0 `lm: text=` bytes to be byte-identical to that decode and to the pinned 18-byte value. `cargo test` checks this for Q4_0 and Q8_0; the hello-kernel serial probe does it for Q4_0 and appends `text_bytes=18 text_parity=exact` to its `lmapp: ok` line. `scripts/qemu-smoke.sh` requires the exact `lm: text=` line and `text_bytes=18 text_parity=exact`, and fails on the new failure tokens.

## Verification Scope & Honest Limits

- QEMU `virt` TCG only, via `cargo test` and `./scripts/qemu-smoke.sh`.
- Synthetic fixtures, not trained models; decoded output is replacement characters, not language.
- Not a real-board result, not a benchmark, and not a claim of full process isolation.
- Merged in [#239](https://github.com/artofdream/ctos/pull/239) (`e2274db6`) and `main` CI on `e2274db6` is green, so ADR-125 is **Accepted** and its honesty-ledger row is **Verified** (recorded 2026-12-27 CET).
