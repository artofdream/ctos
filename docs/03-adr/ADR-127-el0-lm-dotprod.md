# ADR-127 — EL0 `/lmapp` build with ARM DotProd (`+dotprod`)

- **Status:** **Accepted** (2027-01-02 CET). Merged via [#248](https://github.com/artofdream/ctos/pull/248) (`feat/el0-lm-dotprod`) on 2027-01-02 13:29 CET (`ded1bd27`, reviewed head `148ba220`); green `main` CI on `ded1bd2700460b50cf6b81cd767da3a70f475c03` (smoke finished 2027-01-02 14:20 CET): [smoke 53297499874](https://github.com/artofdream/ctos/actions/runs/53297499874) (5/5 jobs), [archify-honesty 53297499910](https://github.com/artofdream/ctos/actions/runs/53297499910), [pages 53297499957](https://github.com/artofdream/ctos/actions/runs/53297499957), whose `ubuntu-24.04`, `ubuntu-24.04-arm` and NMI pin smoke jobs log `qemu-smoke: ADR-127 EL0 /lmapp +dotprod bit-exact host logits ok`. QEMU TCG timing did not show a performance improvement; no Pi 5 run was made and no hardware performance claim is made. QEMU `virt` TCG only; not a real-board result and not a claim of full process isolation. Changes **no claim**; does not widen [ADR-091](ADR-091-el0-isolated-accept-draft.md) rev 4 or [ADR-106](ADR-106-smp-claim-sentence-proposal.md). Do not self-merge ([ADR-002](ADR-002-pr-identity-split.md)).
- **Date:** 2027-01-02 (CET)
- **Base:** `main` `045f83fa` (vendored `engine-core` sync to `b6038b2`, [#247](https://github.com/artofdream/ctos/pull/247))
- **Upstream engine:** `artofdream/rust-inference-engine` commit `b6038b2` (vendored in `vendor/engine-core`, `#![no_std]` + `alloc`, zero external dependencies; `vendor/engine-core/src` untouched). ARM DotProd kernels: upstream [PR #32](https://github.com/artofdream/rust-inference-engine/pull/32).
- **Related:** [ADR-124](ADR-124-el0-tiny-lm.md), [ADR-125](ADR-125-el0-lm-decoded-text.md), [ADR-126](ADR-126-el0-lm-stories260k.md), [ADR-118](ADR-118-psci-system-off-exit-and-pi5-kvm-evidence.md)

## Context

Vendored `engine-core@b6038b2` contains ARM `FEAT_DotProd` `SDOT` kernels for quantized GEMM/prefill and decode. On a `no_std` bare-metal target, `neon_dotprod_available()` is true only when the crate is compiled with `target_feature = "dotprod"`. The existing `user/lm-libctos` target spec (`+v8a,+strict-align,+neon`) does not enable it, so `/lmapp` used the baseline NEON kernels.

The previous `/lmapp` ELF was 192,864 B, only 3,744 B below its 192 KiB (196,608 B) cap.

## Decision

1. **Enable `+dotprod` only for EL0 `/lmapp`:**
   - Root `build.rs` adds `-C target-feature=+dotprod` to the existing extra compiler flags of the nested `user/lm-libctos` build. This compiles `lm-libctos`, `engine-core`, `libctos`, and the built-from-source `core`/`alloc` for that application with DotProd enabled.
   - The kernel, in-kernel inference, and every other EL0 application keep their existing build flags. The `aarch64-ctos-user.json` target spec is unchanged.
   - `i8mm` is not enabled: Cortex-A76 does not implement it. No runtime ID-register detection or emulation is added.
   - The new `/lmapp` requires a CPU with `FEAT_DotProd`. On a CPU without it (for example historical `cortex-a57`, ARMv8.0-A), `SDOT` is an undefined instruction.

2. **Increase `lm-text` and the ELF cap by 32 KiB (192 -> 224 KiB):**
   - With `+dotprod`, `.text` grows from 178,876 B to 207,876 B and the ELF from 192,864 B to **221,536 B**. The previous linker layout rejected it (overlap between `.text` and `.bss`).
   - The ELF includes the headers and `.rodata`, so the whole-file cap, which is shared by `build.rs`, `LM_SLOT_MAX` (`src/infer.rs`), and `LMAPP_MAX` (`scripts/mkfat16.py`), is the deciding limit. 224 KiB (229,376 B) leaves 7,840 B of ELF headroom.
   - Move the boundaries after `lm-text` upward by 8 pages (32 KiB), preserving the sizes of `lm-rw` and `lm-model`:

   | Slot | Before | ADR-127 |
   | --- | --- | --- |
   | `lm-ro` | `[0x8001_0000, 0x8002_0000)` | unchanged |
   | `lm-text` | `[0x8002_0000, 0x8005_0000)` (192 KiB) | `[0x8002_0000, 0x8005_8000)` (224 KiB) |
   | `lm-rw` | `[0x8005_0000, 0x800f_0000)` (640 KiB) | `[0x8005_8000, 0x800f_8000)` (640 KiB) |
   | `lm-model` | `[0x800f_0000, 0x8017_0000)` (512 KiB) | `[0x800f_8000, 0x8017_8000)` (512 KiB) |

   - Permissions are unchanged. The new `lm-model` end remains well below `REACH_PLANT_VA_SLOT` (`0x8019_0000`). `EL0_ALLOW` derives from the same constants.
   - The stack stays **32 KiB** (`LM_STACK_PAGES = 8`) at the top of `lm-rw`, until upstream reduces the prefill frame. `HEAP_SIZE` stays 576 KiB. `AppLimits::lm_limits()` stays 352 pages / 2,000 ticks.
   - `/lmapp` and the kernel must be built together: the application reads the model at the new `LM_MODEL_VA`.

## CPU Compatibility

On `cts-i9`, QEMU 10.2.1 TCG ran a separate throwaway bare-metal probe that read the feature registers and executed `SDOT`. That probe is not part of `ctos`.

| CPU | `ID_AA64ISAR0_EL1.DP` [47:44] | `ID_AA64ISAR1_EL1.I8MM` [55:52] | Probe `SDOT` |
| --- | --- | --- | --- |
| `cortex-a76` | 1 | 0 | executed |
| `max` | 1 | 1 | executed |
| `cortex-a57` | 0 | 0 | did not complete (no `FEAT_DotProd`) |

- Both CI smoke runners (`ubuntu-24.04` and `ubuntu-24.04-arm`), the NMI pin job (pinned QEMU v10.0.0), `qemu-smp2`, and the EL2 virtual SError jobs use `cortex-a76` through `scripts/qemu-aarch64.sh`, `scripts/qemu-serial-inject.py`, or the direct SMP launch in `scripts/qemu-smoke.sh`. QEMU v8.2.2 (Ubuntu 24.04) and v10.0.0 source define the same `cortex-a76` `ID_AA64ISAR0_EL1` value as the local probe. No CI job needs a separate non-DotProd build.
- `scripts/qemu-nmi-probe.py` lists `cortex-a57` and `max`, but it is a research helper that starts QEMU paused with no kernel and never boots `ctos`.
- `scripts/b2-kvm-smoke.py` uses `max` only for its TCG self-test (otherwise KVM `host`). It boots the dedicated `b2-serror` profile, which returns before FAT and inference initialization, and attaches no disk, so it does not run `/lmapp`. `max` also supports `SDOT`.
- Optional `CTOS_KVM=1` uses `-cpu host`; a KVM host must expose `FEAT_DotProd` to run this `/lmapp`. This change makes no Pi 5 bare-metal claim; under [ADR-118](ADR-118-psci-system-off-exit-and-pi5-kvm-evidence.md), Pi 5 evidence is limited to KVM guests. No Pi 5 run was made for this ADR.

## Observed Local Results (QEMU `virt` TCG, `cts-i9`)

- Disassembly of `/lmapp`: `SDOT` 0 -> 316 instructions; `SMMLA` 0 before and after.
- Live EL0 reach: `/modelq4` `k=235 u=235`, `/stories` `k=275 u=275` (previously 228 and 268), `leaks=0`, below the 352-page limit (+7 text pages each).

All five goldens are unchanged. The upstream DotProd kernels document bit-exact results, and the guest first-logit bits match the recorded x86_64 host values exactly.

| Model | Tokens | First logit bits | Budget |
| --- | --- | --- | ---: |
| Step 4a Q8_0 (in-kernel, unchanged build) | 0,9,15,10,9,15 | `0x3fdba5f8` | 16032 |
| Step 4a Q4_0 (in-kernel, unchanged build) | 0,9,15,10,9,15 | `0x3fb9d512` | 12192 |
| EL0 `/modelq4` | 224,224,221,221,221,221 | `0x4039375f` | 143520 |
| EL0 `/modelq8` | 224,224,244,237,204,231 | `0x4050db45` | 196256 |
| EL0 `/stories` | 432,383,286,261,376,298 | `0x418c8ff6` | 309568 |

`/stories` still prints `lm: text=, there was a little g`, with `parity=exact text_parity=exact`.

### Timing (QEMU TCG only, not hardware performance)

Three sequential boots per build on `cts-i9`. The high-resolution `CNTPCT` column came from temporary instrumentation around the EL0 run, which is not committed. `cpu_ticks` is the kernel's coarse per-application timer count. In-kernel `neon_ticks` is a control: the kernel build does not enable DotProd.

| Metric | Before | After (`+dotprod`) |
| --- | --- | --- |
| EL0 `/modelq4` `cpu_ticks` | 3, 2, 2 | 2, 2, 2 |
| EL0 `/stories` `cpu_ticks` | 5, 5, 5 | 5, 5, 5 |
| EL0 `/modelq4` `CNTPCT` | 2,684,278; 2,154,577; 2,341,834 | 2,311,026; 2,343,409; 2,411,132 |
| EL0 `/stories` `CNTPCT` | 4,171,924; 4,142,815; 4,272,134 | 4,049,851; 4,213,046; 4,475,879 |
| In-kernel `/modelq4` `neon_ticks` (control) | 924,131; 1,025,354; 995,631 | 1,098,794; 1,077,298; 1,029,260 |

These QEMU TCG measurements overlap and do not show a performance improvement. No hardware performance claim is made.

- `cargo test`: 238/238 passed (exit 0).

## Non-goals and Limitations

- Does not enable DotProd for in-kernel inference or other user applications; that can be a separate follow-up.
- Does not add `i8mm`, runtime feature detection, or ID-register emulation.
- Says nothing new about virtual SError handling. Not a claim of full process isolation and not a real-board benchmark.
