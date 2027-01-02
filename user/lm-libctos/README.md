# lm-libctos (ADR-124 EL0 tiny LM app)

Freestanding AArch64 EL0 application linked against `libctos` and vendored
`engine-core` (`+neon` and, since ADR-127, `+dotprod`; hardfloat). Runs inside the opt-in ADR-124 bounded EL0
LM layout (`AppLimits::lm_limits()`, leaving default 3-page ADR-097/114 apps
unchanged):

- `lm-ro` `[0x8001_0000, 0x8002_0000)`: ELF headers + `.rodata` (EL0-RO + NX)
- `lm-text` `[0x8002_0000, 0x8005_8000)`: `.text` (EL0 execute-only XO + PXN)
- `lm-rw` `[0x8005_8000, 0x800f_8000)`: `.data`, `.bss` (576 KiB single-threaded
  free-list heap), and 32 KiB user stack at top (EL0-RW + NX)
- `lm-model` `[0x800f_8000, 0x8017_8000)`: kernel-mapped read-only GGUF model
  up to `FAT_RO_MODEL_MAX` (512 KiB, EL0-RO + NX); `model_len` passed in `x0`

The root `build.rs` builds only this application with `-C target-feature=+dotprod`
(ADR-127); it requires a CPU with `FEAT_DotProd`, such as Cortex-A76.

Runs `engine-core` `KernelBackend::Simd` (`simd-neon`) greedy generation on
the mapped GGUF fixture (`/modelq4` or `/modelq8`) and emits:

`lm: ok t=<t0>,<t1>,<t2>,<t3>,<t4>,<t5> l=0x<first_logit_bits> b=<budget_bytes>`
