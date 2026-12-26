# ADR-121 T7 — Soak and limits for `/telapp` under R4b/R4c caps

- Status: **Accepted** (2026-12-26 CET). Merged via [#232](https://github.com/artofdream/ctos/pull/232) (`86330233`, reviewed head `77cc5df3`); green `main` CI on `86330233`: [smoke 51903549653](https://github.com/artofdream/ctos/actions/runs/51903549653), [archify-honesty 51903549589](https://github.com/artofdream/ctos/actions/runs/51903549589), [pages 51903549623](https://github.com/artofdream/ctos/actions/runs/51903549623). Seventh and final slice of [ADR-121](ADR-121-telemetry-collector-scope.md), after [T6](ADR-121-t6-storage-crash.md).
- Date: 2026-12-25 (CET)
- Base: `f4e1e944` (`main`, merge of #231, T6).
- Machine: cts-i9, on-prem amd64 host, throwaway clone, QEMU `virt` TCG, one core, `hostfwd=udp:` on host loopback. No cloud, no CloudAgent.

T7 scope row: soak and limits for `/telapp` under the unchanged [ADR-114 R4b](ADR-114-r4b-resource-limits.md) / [R4c](ADR-114-r4c-output-bytes-and-powercut.md) caps (2 open handles, 3 mapped pages, 200 CPU timer ticks, 65,536 B output), plus a measured `ticks=` baseline. Pass = zero mismatches and zero leaks over the chosen run count (100 consecutive runs in CI, 1,000 opt-in on-prem). Fail = any non-zero leak or mismatch count.

## What T7 changes

| Part | Change |
| --- | --- |
| `Cargo.toml` | Opt-in test features `telsoak-100` (CI) and `telsoak-1000` (on-prem). Neither is in `default`; default build unchanged. |
| `src/telsoak.rs` (new), `src/telapp.rs`, `src/syscall.rs`, `src/main.rs` | In-guest soak driver under `telsoak-100` / `telsoak-1000`: runs 1 warm-up + N consecutive `/telapp` runs in one QEMU boot through the unchanged `loader::run_image_expecting_uart_range` R4b/R4c path, checking `/telout` byte-for-byte against the committed 248 B T1 golden and checking every leak class on every iteration. Includes a `#[cfg(test)]` unit test (`t7_telsoak_checkers_catch_leaks_and_mismatch`) verifying the drift, golden, marker-parser, and percentile helpers catch every leak class and mismatch. |
| `scripts/qemu-serial-inject.py` | Opt-in `CTOS_TEL_REPEAT=1` (with `CTOS_TEL_SETTLE_S`, default 5 ms when repeating) sends the datagram script once per `tel: ready` cue sequentially from a single worker thread and reports `tel-client: runs=<n> sent=<m> pace_ms=<p>`. Single-shot T4/T5/T6 behavior is unchanged. |
| `scripts/adr121-t7-check.py` (new) | Fail-closed host checker: verifies `telsoak: start`, `telsoak: soak` (exact run count, `pages <= 3`, zero mismatches and zero leaks across all 8 counters), monotonic `telsoak: ticks` and `telsoak: cpu_ticks` (`max <= 200`), `telsoak: ok`, guest continuation (`asid: ok` and `t2t: ok` after `telsoak: ok`), `tel-client` counts, and host-side `mkfat16.py --check-telout` and `--check-fat`. |
| `scripts/qemu-smoke.sh` | T7 block at the end of the default smoke: confirms `telsoak-100` / `telsoak-1000` are opt-in, builds `--features telsoak-100` incrementally in `target/`, runs the 100-run soak over real `hostfwd=udp:`, checks it with `adr121-t7-check.py`, and runs five fail-closed negative controls (non-zero leaks/mismatches, short run count, `cpu_ticks > 200`, corrupted golden, serial cut after `telsoak: ok`). |
| `scripts/telapp-soak.sh` (new) | Opt-in on-prem runner for the 1,000-run soak (`CTOS_TEL_SOAK_RUNS=1000`, `--features telsoak-1000`; also supports `100`). |

## Invariants checked on every iteration

After one warm-up run settles the physical frame free-stack and writes the golden `/telout`, each of the N consecutive runs checks:

- **Golden output:** `/telapp` exits cleanly (`ran=true`, `killed=false`), prints `tel: ok ok=9 rejected=16 dup=3 lost=3 ticks=<n>` with `n > 0`, and `/telout` read back from FAT16 equals `tests/fixtures/adr121/telout` (248 B) byte for byte.
- **R4b/R4c caps unchanged:** `pages=3` (cap 3), `cpu_ticks <= 200` (cap 200), open handles `<= 2` during run and `0` after exit, output bytes `<= 65,536` (golden run writes `/telstg` + `/teltmp` well under cap).
- **Zero leaks:** physical frame allocator (`frame::bump_next()` unchanged, `frames_before == frames_after`, `allocated_frames` unchanged), VFS/FAT handles (`vfs::handle_masks() == (0, 0)`, `app_open_handles() == 0`), UDP port-9000 binding (`binding_free == true`), FAT16 free-cluster count unchanged, FAT1 == FAT2 mirror intact, root directory live-entry count unchanged with exactly 1 `TELOUT`, 0 `TELTMP`, and 0 `TELSTG` entries.
- **Guest alive after soak:** `main.rs` continues past `telapp::observe_probe()` to `asid: ok` and `t2t: ok asid-a=1 asid-b=2 va=0x80007000 read,write,same-va`.

## Measured results on cts-i9 (2026-12-25, CET)

QEMU `virt` TCG, one core (`-cpu cortex-a76`), host sender `pace_ms=0`, `settle=5 ms`, sending the committed T1 golden script through `end` (29 datagrams per run; 1 warm-up + N soak runs).

| Run count | Wall time | Pages (cap 3) | Mismatches | Leaks (all 7 classes) | `ticks` (`cntfrq=62,500,000` Hz) min / p50 / p95 / max | `cpu_ticks` (cap 200) min / p50 / p95 / max |
| --- | --- | --- | --- | --- | --- | --- |
| 100 (CI, `--features telsoak-100`) | 8 s (boot + 101 runs) | 3 | 0 | 0 | 1,789,103 / 2,021,238 / 2,363,669 / 2,504,638 (28.6 / 32.3 / 37.8 / 40.1 ms) | 2 / 2 / 3 / 3 |
| 1,000 (on-prem, `--features telsoak-1000`) | 53 s run (164 s incl. fresh build) | 3 | 0 | 0 | 1,819,302 / 2,190,603 / 2,533,354 / 3,606,196 (29.1 / 35.0 / 40.5 / 57.7 ms) | 2 / 2 / 3 / 4 |

Both runs passed `scripts/adr121-t7-check.py`, `mkfat16.py --check-telout` (248 B golden), and `mkfat16.py --check-fat` (`fat_mirror=ok`, `crosslinks=0`, `cycles=0`, `orphans=0`).

## Limits and non-claims

- **Script boundary:** the soak sends the committed T1 golden script up through `end` (29 datagrams per run). The two post-`end` datagrams in `tests/fixtures/adr121/telscript` are already tested in single-shot T4; omitting them in the back-to-back soak avoids trailing datagrams bleeding into the next iteration's armed RX buffer.
- **No performance target:** `ticks=` and `cpu_ticks=` are measured and logged as a baseline only, on QEMU `virt` TCG (one core), not real hardware.
- **Scope:** QEMU `virt` user-net (`hostfwd=udp:` on host loopback) only. Not real hardware, not "has networking", not "has sockets", not a UDP product. A **virtual SError** keeps the existing fail-closed path ([T6](ADR-121-t6-storage-crash.md)).
- **Status:** T7 merged in [#232](https://github.com/artofdream/ctos/pull/232) (`86330233`) and `main` CI on `86330233` is green, so ADR-121 is **Accepted** and the T7 honesty-ledger row is **Verified** (recorded 2026-12-26 CET). The 1,000-run soak is opt-in on-prem and is not run by CI.
