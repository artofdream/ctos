# ADR-126 — EL0 tiny LM trained model (`stories260K`)

- **Status:** **Accepted** (2026-12-28 CET). Merged via [#242](https://github.com/artofdream/ctos/pull/242) (`feat/el0-lm-stories260k`) on 2026-12-28 15:31 CET (`bdf698f6`, reviewed head `085f46a6`); green `main` CI on `bdf698f6` (smoke finished 2026-12-28 16:32 CET): [smoke 52315854153](https://github.com/artofdream/ctos/actions/runs/52315854153) (5/5 jobs), [archify-honesty 52315854159](https://github.com/artofdream/ctos/actions/runs/52315854159), [pages 52315854024](https://github.com/artofdream/ctos/actions/runs/52315854024). Vendored `engine-core` then synced to `0e91c56` via [#243](https://github.com/artofdream/ctos/pull/243) (`chore/sync-engine-core-0e91c56`), merged on 2026-12-28 18:12 CET (`b03218bd`, reviewed head `1797c95c`); green `main` CI on `b03218bd` (smoke finished 2026-12-28 19:01 CET): [smoke 52344909851](https://github.com/artofdream/ctos/actions/runs/52344909851) (5/5 jobs), [archify-honesty 52344909876](https://github.com/artofdream/ctos/actions/runs/52344909876), [pages 52344909774](https://github.com/artofdream/ctos/actions/runs/52344909774). On both commits, the `ubuntu-24.04`, `ubuntu-24.04-arm` and NMI pin smoke jobs log `qemu-smoke: ADR-126 EL0 stories260K (/lmapp + /stories, 277024 B, text_bytes=22) host parity ok` (`/stories` logit `0x418bea36` on `bdf698f6`, `0x418c8ff6` on `b03218bd`). QEMU `virt` TCG only; trained MIT-licensed `stories260K` Q4_0 model; not a real-board result and not a claim of full process isolation. Changes **no claim**; does not widen [ADR-091](ADR-091-el0-isolated-accept-draft.md) rev 4 or [ADR-106](ADR-106-smp-claim-sentence-proposal.md). Do not self-merge ([ADR-002](ADR-002-pr-identity-split.md)).
- **Date:** 2026-12-28 (CET)
- **Base:** `main` `7392fcc7` (after [ADR-125](ADR-125-el0-lm-decoded-text.md) acceptance and vendored `engine-core` sync to `80c2c0e`)
- **Upstream engine:** `artofdream/rust-inference-engine` commit `80c2c0e` (vendored in `vendor/engine-core`, `#![no_std]` + `alloc`, zero external dependencies; `vendor/engine-core/src` untouched).
- **Related:** [ADR-122](ADR-122-step4a-bare-metal-inference.md), [ADR-123](ADR-123-step4b-neon-and-model-caps.md), [ADR-124](ADR-124-el0-tiny-lm.md), [ADR-125](ADR-125-el0-lm-decoded-text.md)

## Context

[ADR-124](ADR-124-el0-tiny-lm.md) and [ADR-125](ADR-125-el0-lm-decoded-text.md) proved that the freestanding AArch64 EL0 program `/lmapp` (`user/lm-libctos`) can load a kernel-mapped read-only GGUF model, run `simd-neon` greedy decoding, and emit decoded UTF-8 text. Those runs used untrained synthetic fixtures (`/modelq4`, `/modelq8`), whose generated tokens are invalid-UTF-8 byte-fallback IDs that decode to six `U+FFFD` replacement characters.

To exercise real trained weights and coherent English decoding in EL0 without altering the existing synthetic fixtures or widening VA/page/tick budgets, this ADR adds `stories260K` (Q4_0, 2D-normalized) as an additional FAT16 read-only model (`/stories`).

## Model Provenance and License

- **Trained weights:** `stories260K` from [`karpathy/tinyllamas`](https://huggingface.co/karpathy/tinyllamas) (Llama 2 architecture, 5 layers, dim 64, FFN 172, 8 heads / 4 KV heads, vocab 512, declared context 2048, RoPE dim 8; trained on TinyStories for [`karpathy/llama2.c`](https://github.com/karpathy/llama2.c)).
- **License:** MIT License (`karpathy/tinyllamas` `README.md` `license: mit`; `karpathy/llama2.c` `LICENSE`, Copyright (c) 2023 Andrej). Full license text and provenance are recorded in `tests/fixtures/adr126/README.md`.
- **Source F32 GGUF:** [`ggml-org/test-model-stories260K`](https://huggingface.co/ggml-org/test-model-stories260K) `stories260K-f32.gguf` (1,185,376 B, sha256 `270cba1bd5109f42d03350f60406024560464db173c0e387d91f0426d3bd256d`).
- **Quantization:** `llama-quantize` (`llama.cpp` `b13721`, MIT) to `Q4_0` -> `stories260K-q4_0.gguf` (277,888 B, sha256 `8730d51dda4bae8f4215e7f7b6ad44f9c4a9b107a583b899df2ea0c876b196f2`; 31 Q4_0, 1 Q8_0 `output.weight`, 11 F32 norms, 5 F16 `ffn_down` since row length 172 is not a multiple of 32).
- **Dimension normalization:** `llama-quantize b13721` writes 4D tensor shapes (`[a, b, 1, 1]`, `[a, 1, 1, 1]`), which vendored `engine-core` rejects because it expects exact 2D `[cols, rows]` for matrices and 1D `[len]` for norms. Dropping trailing unit dimensions from the GGUF tensor-info table while keeping the aligned tensor data section and offsets byte-identical produces `tests/fixtures/adr126/stories260K-q4_0-2d.gguf` (277,024 B, sha256 `fd93abd9957992763c863e7e3f30934baf1e7a2e31b6c911a720cd109daed40d`).

## Decision

1. **Additional FAT16 model (`/stories`):**
   - Commit `tests/fixtures/adr126/stories260K-q4_0-2d.gguf` (277,024 B) and `tests/fixtures/adr126/README.md`.
   - Wire `--stories` (8.3 `STORIES`, VFS `/stories`) through `scripts/mkfat16.py`, `scripts/qemu-aarch64.sh`, `scripts/qemu-serial-inject.py`, and `scripts/qemu-smoke.sh`, leaving `/modelq4` and `/modelq8` and their goldens untouched.
   - `lm-model` stays 512 KiB (`vfs::FAT_RO_MODEL_MAX`), `AppLimits::lm_limits()` stays 352 pages / 2,000 ticks, and default / inference limits still reject `/lmapp`.

2. **Bounded session context and real prompt in `/lmapp` (`user/lm-libctos/src/main.rs`):**
   - Models whose declared `model.config.context_length > 64` (the synthetic fixtures use 64; `stories260K` declares 2048) cap both `memory_budget(Some(32))` and `new_session(Some(32))` to 32 tokens, keeping existing fixture budgets unchanged (`/modelq4` `b=143264`, `/modelq8` `b=196000`).
   - For those bounded-context models, `/lmapp` encodes the prompt `"Once upon a time"` with a short-lived `Tokenizer::from_gguf(&gguf)` (5 tokens `[1, 403, 407, 261, 378]`, fail-closed `lm: fail reason=prompt` if empty or `prompt.len() + GEN_STEPS > 32`) and drops that temporary tokenizer before `new_session(Some(32))`. Existing synthetic fixtures keep `PROMPT = [1, 3, 4, 5]` unchanged.

3. **EL0 heap and stack headroom:**
   - Raise `HEAP_SIZE` in `user/lm-libctos` from 512 KiB to **576 KiB** (589,824 B), staying inside the 624 KiB `lm-rw` slot below the 16 KiB EL0 stack. At ctx 32, `stories260K` Q4_0 needs ~515,608 B on the EL0 free-list allocator, so 576 KiB provides ~74 KiB (~12.6%) headroom.
   - Keep `Tokenizer::from_gguf(&gguf)` for decoding (do not borrow `&model.tokenizer`), and outline `load_model` (boxed `LlamaModel`), `encode_text_prompt`, and `decode_generated` as `#[inline(never)]` helpers so `main()`'s stack frame drops from 8,640 B to 1,168 B and peak stack depth stays well below the 16 KiB EL0 stack.

4. **Verification and goldens (`src/infer.rs`, `scripts/qemu-smoke.sh`):**
   - Host `engine-core` (x86_64 scalar and SIMD, bit-exact) on `"Once upon a time"`, 6 greedy steps, ctx 32:
     - Tokens: `[432, 383, 286, 261, 376, 298]`
     - First-step top logit: `0x418c8ff6` (`17.570293`)
     - Budget: `309568` bytes
     - Decoded text: `", there was a little g"` (22 bytes; `lm: text=` line is 32 bytes <= 64 B `UART_WRITE_MAX`; total run UART log is 102 bytes <= 256 B `UART_LOG_MAX`)
   - Add boot probe `observe_el0_lm_stories_probe`, unit tests `lm4b_el0_stories260k_q4_0_neon_matches_host_and_zero_leaks` and `lm4b_el0_stories260k_live_reach_clean`, and `qemu-smoke.sh` assertions.

## Observed Local Results (QEMU `virt` TCG, `cts-i9`)

- `/lmapp` ELF size: 98,656 B (<= 192 KiB cap).
- Mapped EL0 pages during `/stories`: 241 pages (`el0-reach: live k=241 u=241 a=0 h=0 pages=482 leaks=0`, <= 352-page limit, 0 leaks).
- Serial output:
  - `lm: text=, there was a little g`
  - `lm: ok t=432,383,286,261,376,298 l=0x418c8ff6 b=309568`
  - `lmapp: ok model=/stories bytes=277024 backend=simd-neon tokens=432,383,286,261,376,298 logit_bits=0x418c8ff6 budget=309568 cpu_ticks=5 parity=exact text_bytes=22 text_parity=exact`
- Host vs EL0 parity: exact tokens, bit-exact logit (`0x418c8ff6`, 0 ULP), exact 22-byte decoded text, 0 leaked frames, 5 CPU ticks (<= 2,000 budget).
- `cargo test`: 238/238 passed (exit 0), including `/modelq4` (`b=143520`, guest logit `0x4039375f`, matching host `0x4039375f`) and unchanged `/modelq8` (`b=196256`, `0x4050db45`) tests.

- **Engine sync note (2026-12-28 CET):** vendored `engine-core` moved from `80c2c0e` to `0e91c56` (upstream PR #23 SIMD attention/SiLU FMA and PR #22 `Q4_0` weights with `Q8_0` activations). The `Q4_0` first-step logits moved: `/stories` `0x418bea36` -> `0x418c8ff6`, `/modelq4` host `0x403a2154` -> `0x4039375f`. Tokens, budgets, and decoded text are unchanged, and the `Q8_0` logits are unchanged. Merged in [#243](https://github.com/artofdream/ctos/pull/243) (`b03218bd`) with green `main` CI, so ADR-126 is **Accepted** and its honesty-ledger row is **Verified** (recorded 2026-12-28 CET).

- **Engine sync note (2027-01-02 CET):** vendored `engine-core` moved from `dac8273` to `b6038b2` (upstream PRs #27-#55). Tokens, first-step logits, and decoded text are unchanged for all five goldens. The reported engine budgets grew by `q_dim * 4` bytes (Step 4a `+128`, Step 4b and `/stories` `+256`) because upstream PR #36 (`e9464f4`, Qwen2.5/Qwen3 support) sizes the Q scratch buffers as `2 * q_dim` instead of `dim`: Step 4a `Q8_0` `15904` -> `16032`, Step 4a `Q4_0` `12064` -> `12192`, `/modelq4` `143264` -> `143520`, `/modelq8` `196000` -> `196256`, `/stories` `309312` -> `309568`. Two `ctos` layout adapters were needed outside `vendor/`: `linker.ld` moves `__data_start` from `0x4020_1000` to `0x4024_0000` because the larger kernel `.text`/`.rodata` (including the embedded `/lmapp` ELF, now 192,864 B, was 106,848 B) no longer fit before `0x4020_1000`, and the EL0 `/lmapp` stack grows from 4 to 8 pages (16 -> 32 KiB) because an upstream batched-prefill attention frame alone reserves about 16.4 KiB and faulted on the 16 KiB stack. Live EL0 reach: `/modelq4` `k=228`, `/stories` `k=268` (were `203` and `243`), 0 leaks, under the 352-page limit. ADR-126 status and its ledger status are not changed by this note.

## Non-goals and Limitations

- QEMU `virt` TCG only; not a real-board (Pi 5) measurement and not a throughput benchmark.
- Does not claim full EL0 process isolation; ADR-091 rev 4 and ADR-106 are unchanged.
- Does not modify `vendor/engine-core/src`. If a future `engine-core` sync changes Q4_0 activation quantization (e.g. upstream draft PR #22), the Q4_0 golden constants will need to be re-measured.
