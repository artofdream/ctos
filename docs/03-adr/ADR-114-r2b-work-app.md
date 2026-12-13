# ADR-114 R2b — Record-processing app `work-libctos` on FAT `/workapp`

- Status: **Proposed.** Second R2 slice of [ADR-114](ADR-114-first-target-workload-record-processing.md). It adds the first target workload app and its smoke checks. It changes no claim: the ADR-114 row and the R1 row stay **Planned**. Do not self-merge ([ADR-002](ADR-002-pr-identity-split.md)).
- Date: 2026-12-05 (CET)
- Base: main `0a89ea87` (after [#180](https://github.com/artofdream/ctos/pull/180), R2a `fs_unlink`).
- Machine: on-prem amd64 host, throwaway clone. Local `./scripts/qemu-smoke.sh` (TCG). No cloud, no CloudAgent, no `kvm-recheck` dispatch.
- Asked by: the user, 2026-12-05 ("proceed with R2b").

ctos stays a research / teaching kernel: not production, not a "secure OS", not POSIX. Passing on QEMU says nothing about real hardware.

## Question

R1 fixed the record format, transform, reject rules and golden files ([R1 spec](ADR-114-r1-record-spec.md)); R2a gave EL0 a way to delete a stale `/workout`. Can one `no_std` EL0 app, using only today's `libctos` calls, turn the golden `/workin` into the golden `/workout` byte for byte?

## Decision (proposed)

Add `user/work-libctos`, the ninth freestanding payload, stored as FAT **`/workapp`** (8.3 `WORKAPP`). `scripts/mkfat16.py` also stores the R1 golden input as FAT **`/workin`** (8.3 `WORKIN`, byte for byte from `tests/fixtures/adr114/workin`). The kernel runs the slot once at boot (`src/workapp.rs`), after `/tcpdemo`.

The app, in order:

1. Prints `libctos: work-hi` and yields once (the loader's standing-trip check needs one yield).
2. `fs_unlink("/workout")`: `0` Ok or `1` Missing goes on; anything else is `work: fail reason=io`.
3. **Pass 1:** opens `/workin` and reads it to the end in ≤ 64-byte chunks to learn its size, so `input_missing` / `input_empty` / `input_too_big` are decided before any output exists (the same order as the R1 oracle `scripts/adr114-golden.py`).
4. **Pass 2:** re-opens `/workin`, `fs_create("/workout")`, and streams records through a 20-byte line buffer. Valid records become `id,canonical-value,crc16\n`; every other line, and a truncated final line, counts as rejected. Output goes through a 64-byte write buffer; the trailer is `ok=<n> rejected=<m>\n`. If pass 2 reads a different size than pass 1, the run fails `io`.
5. Closes both files, prints `work: ok records=<ok> rejected=<rejected>` and exits 0, or prints `work: fail reason=<token>` and exits 1.

No heap and no statics: one 64-byte read buffer, one 64-byte write buffer, the line buffer and two counters, all on the one EL0 stack page. `.text` is 2.5 KiB on the execute-only page and `.rodata` sits on the app-hdr page (ADR-097). **No `libctos` change was needed**: the app uses `fs_open` / `fs_read` / `fs_create` / `fs_write` / `fs_close` and R2a's `fs_unlink`.

### Choices made against the R1 text (for sponsor review)

| Point | R1 says | R2b does | Why |
| --- | --- | --- | --- |
| Success marker | planned `work: ok records=<ok> rejected=<rejected> ticks=<t>` | `work: ok records=<ok> rejected=<rejected>` (no `ticks=` yet) | Timing is its own R2 slice; EL0 cannot read CNTPCT today. The timing slice appends `ticks=`. No number is printed that was not measured. |
| `fs_unlink` failure | not listed (R1 predates `fs_unlink`) | `work: fail reason=io` | It is an I/O error on the output path; no new token invented. Not reachable on a fresh image. |
| `output_too_big` | "no complete output" | stops before the write that would pass 1024 bytes, so `/workout` has no trailer and is **incomplete** under the R1 rule | Matches the R1 completeness rule; no truncate exists to remove it, and the next run unlinks it. *(Later, 2026-12-13, [R2d](ADR-114-r2d-rename-sync.md): the app now writes `/worktmp` and renames it over `/workout`, so an over-sized run leaves the previous `/workout` untouched.)* |
| Exit status on failure | "nonzero exit" | `1` | Smallest nonzero value; the loader records it. |

## Probes

| Check | Where | Proves |
| --- | --- | --- |
| `python3 scripts/adr114-golden.py --check` | `qemu-smoke`, before the build checks | the golden `workout` still follows from `workin` under the spec oracle |
| `mkfat16: check ok … file=/workapp … file=/workin bytes=505` (`--require-app9`) | `qemu-smoke` | the image carries the app ELF and the 505-byte golden input |
| `workapp: fat`, `libctos: work-hi`, `workapp: mapped`, `workapp: ok` | serial | FAT `/workapp` loaded, ran, and exited 0 with the 32-byte golden-run marker as its last UART write (`run_image_expecting`) |
| exact line `work: ok records=33 rejected=22` | serial | the marker, derived by the smoke from the golden trailer `ok=33 rejected=22` |
| no `work: fail reason=` and no `workapp: probe missed` | serial | no whole-run failure |
| `mkfat16: check-workout ok file=/workout bytes=447` | host, on the raw image after the guest run | FAT `/workout` (followed through its FAT chain) is complete under the R1 trailer rule and equals `tests/fixtures/adr114/workout` byte for byte |
| corrupted golden is caught | host negative | one flipped byte in a copy of the golden file makes `--check-workout` fail; if it passes, the smoke fails |
| no-trailer output is not complete | host negative | the golden file minus its trailer line fails the R1 completeness check |
| `#[test_case]` `workapp_fat_is_elf`, `workapp_load_from_fat_erets`, `workapp_paths_are_fat` | `cargo test` | the slot and `/workin` are on FAT, the trip passes, `/workout` exists afterwards |
| `build.rs` `assert_work_payload` | build | the ELF encodes SVC 16–23 and 29, no reserved SVC 0–2, and keeps its strings in `.rodata` |

Local extra runs (not in the smoke, evidence only): booting the same image a second time, with the old `/workout` still on it, gave the same `work: ok records=33 rejected=22` and `check-workout ok` (the R2a unlink path); a `/workin` of 200 × `1,0\n` printed `work: fail reason=output_too_big`, the slot printed `workapp: probe missed`, and `check-workout` refused the incomplete `/workout`.

## Remaining R2 items (one finding, one PR each; not here)

1. **Run timing for `ticks=`**: kernel-side CNTPCT bracket around the trip (ADR-046 style) or a `SYS_*` time call. Measure first; threshold *TBD-by-sponsor*.
2. **Replace / durability point**: EL0 `rename` (or a documented new-file convention) and an `fsync`-like call or write-through statement, needed by R3 interrupted write and R4 restart.
3. **`FILE_MAX` above 1 KiB**: only for a larger data size the sponsor sets; the R1 golden files fit today.
4. **Fixed EL0 buffer arena** instead of a heap, only if the app outgrows its stack page (it does not today).

R3 negatives (malformed file, memory exhaustion, app fault, interrupted write, and a **virtual SError** during a run, which keeps the [ADR-053](ADR-053-taken-serror-hard-stop.md) / [ADR-112](ADR-112-b3-graviton-real-hardware-serror-plan.md) fail-closed path) and R4 soak / limits / restart come after R2.

## Consequences

- A ninth FAT slot (`/workapp`) and a data file (`/workin`) on the smoke image; the root listing at the readdir probe grows from 10 to 12 entries (cap 16). Prior catalog slots are unchanged.
- `mkfat16.py` gains `--app9`, `--workin`, `--require-app9` and `--check-workout GOLDEN`; `qemu-aarch64.sh` passes the app and golden input to the `cargo test` image.
- The slot's 32-byte marker length is tied to the golden counts; a different input changes it and the slot fails closed. That is on purpose for this slice.
- No ledger row flips. A new R2b row records the probe status by evidence.
