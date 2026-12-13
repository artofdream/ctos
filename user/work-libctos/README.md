# `work-libctos` — ADR-114 first target workload (record processing)

Ninth freestanding `no_std` payload linked against [`libctos`](../../libctos), and the first one that is a workload rather than a catalog sample ([ADR-114](../../docs/03-adr/ADR-114-first-target-workload-record-processing.md), [R2b](../../docs/03-adr/ADR-114-r2b-work-app.md)). It follows the [R1 record spec](../../docs/03-adr/ADR-114-r1-record-spec.md) exactly.

This is **not** a hosted app, not glibc, not POSIX, not a restart path and not a soak. `ticks=<n>` is a coarse CNTPCT_EL0 count (QEMU TCG), not a benchmark.

## What it does

1. Prints `libctos: work-hi` and yields once.
2. Deletes a stale FAT `/worktmp` with `fs_unlink` (R2a); Ok or Missing goes on. `/workout` is **not** deleted.
3. Reads FAT `/workin` once to learn its size (`input_missing` / `input_empty` / `input_too_big` are decided before any output exists).
4. Reads it again in ≤ 64-byte chunks, keeps each valid `id,value` record as `id,canonical-value,crc16-ccitt-false-hex`, counts every other line (and a truncated final line) as rejected, and writes the result with the `ok=<n> rejected=<m>` trailer to `/worktmp`.
5. `fs_sync` on the finished temp file (ADR-114 R2d), then `fs_rename("/worktmp", "/workout")`, replacing any previous `/workout`. On failure the previous `/workout` is left as it was and `/worktmp` is removed.
6. Prints `work: ok records=<ok> rejected=<rejected> ticks=<t>` and exits 0, or `work: fail reason=<token>` and exits 1. `ticks` is the CNTPCT_EL0 count over steps 2–5 (ADR-114 R2c / R2d). The FAT rename is **not crash-atomic**; see [R2d](../../docs/03-adr/ADR-114-r2d-rename-sync.md).

No heap and no statics; everything is on the one EL0 stack page.

## Rebuild

The kernel `build.rs` builds this crate and publishes `target/work-libctos.elf`. `scripts/mkfat16.py` stores it as FAT `/workapp` and the golden input `tests/fixtures/adr114/workin` as FAT `/workin`. Usual guest rebuild:

```bash
cargo build                 # from the repo root
./scripts/qemu-smoke.sh     # includes the byte-for-byte /workout compare
```

Standalone (same target the kernel uses):

```bash
cargo build --release \
  --manifest-path user/work-libctos/Cargo.toml \
  --target user/work-libctos/aarch64-ctos-user.json
```

After a guest run, check the image by hand:

```bash
python3 scripts/mkfat16.py --check-workout tests/fixtures/adr114/workout target/fat16.img
```

A **virtual SError** taken during a run is not handled by the app: it keeps the existing kernel fail-closed path (ADR-053 / ADR-112).

Catalog: [user/README.md](../README.md).
