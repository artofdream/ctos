# ADR-121 T6 — Storage and crash negatives: full disk, app crash, virtual SError

- Status: **Accepted** (2026-12-26 CET). Merged via [#231](https://github.com/artofdream/ctos/pull/231) (`f4e1e944`, reviewed head `a4cd2bdc`); green `main` CI on `f4e1e944`: [smoke 51854784784](https://github.com/artofdream/ctos/actions/runs/51854784784), [archify-honesty 51854784760](https://github.com/artofdream/ctos/actions/runs/51854784760), [pages 51854784757](https://github.com/artofdream/ctos/actions/runs/51854784757). Also green `main` CI on `86330233`: [smoke 51903549653](https://github.com/artofdream/ctos/actions/runs/51903549653), [archify-honesty 51903549589](https://github.com/artofdream/ctos/actions/runs/51903549589), [pages 51903549623](https://github.com/artofdream/ctos/actions/runs/51903549623). Sixth slice of [ADR-121](ADR-121-telemetry-collector-scope.md), after [T5](ADR-121-t5-negatives.md).
- Date: 2026-12-25 (CET)
- Base: `bfac4be0` (`main`, merge of #230, T5).
- Machine: cts-i9, on-prem amd64 host, throwaway clone, QEMU `virt` TCG, one core. No cloud, no CloudAgent.

T6 scope row: pass = a named `tel: fail reason=...`, the previous `/telout` intact, and the kernel alive. Fail = a torn or partial `/telout` presented as complete.

## What T6 changes

| Part | Change |
| --- | --- |
| `user/tel-libctos/src/main.rs` | Bug fix found by the full-disk runs: when an append to `/telstg` is refused (full disk), `/telapp` returned `tel: fail reason=io` with the `/telstg` handle still open, and the run line showed `open_handles=1`. The two refused-append paths now close the handle first. No other app change. |
| `scripts/adr121-t6-check.py` (new) | Host checker and image helpers: `full`, `crash`, `vserror`, `vserror-park` checks; `fill` (add `/FILL`, leaving N free clusters), `put-telapp` (replace the `/telapp` data), `put-seat` (add `/wvseat`), `patch` (crash-patched copies of the published `/telapp` ELF). |
| `scripts/qemu-smoke.sh` | T6 block after the T5 block in the default smoke: three full-disk runs and three crash runs, four negative controls. `CTOS_TEL_T6_REPEAT=N` repeats the six runs. T6 boots have a 60 s QEMU timeout because the 60-free-cluster run takes about 30 s of wall time. |
| `scripts/telapp-vserror-smoke.sh` (new), `.github/workflows/smoke.yml` | Opt-in virtual SError runs, added to the existing opt-in `qemu-el2-vserror` job. |
| `Cargo.toml`, `src/` | Opt-in feature `telapp-vserror`: the ADR-114 R3c virtual SError injection, armed for the `/telapp` run instead of `/workapp`. The default build is unchanged. |

Every negative starts from the T4 golden image after its golden run, so the previous `/telout` is the 248 B golden file. The negative runs send 999 valid samples (`seq` 1 to 999, then `end`), whose `/telout` would be 24,682 B, or the T5 `duplicate` script (virtual SError), whose `/telout` is 89 B. Both differ from the previous `/telout`.

## Checks

For every negative the checker requires:

- the previous `/telout` byte for byte on the image after the run, and complete under the T1 trailer rule (a torn or partial `/telout` fails);
- no `tel: ok` / `tel: idle` result and no `telapp: ok`;
- except for the park row, the guest kernel went on: the guest lines `asid: ok` and `t2t: ok asid-a=1 asid-b=2 va=0x80007000 read,write,same-va`, printed by `src/main.rs` after `telapp::observe_probe()`, appear after the `telapp: run` line. The runner's host lines are printed after QEMU stopped and prove nothing about the guest.

The app writes `tel: fail reason=` and the reason in two `uart_write` calls, and the kernel prints its `svc: uart n=...` trace between them, so the serial log shows `tel: fail reason=svc: uart n=17` followed by `io` glued to the next trace line. The checker reads the reason across that split. Not changed.

## Full disk

`fill` adds a root file `/FILL` that leaves exactly 0, 20 or 60 free clusters on the 4 MiB FAT16 image.

| Free clusters | Where the run fails | Result |
| --- | --- | --- |
| 0 | `fs_create` of `/telstg`, before `tel: ready` | `tel: fail reason=io`, no scratch left |
| 20 | an append to `/telstg` during receive | `tel: fail reason=io`, `/telstg` left (10,240 B) |
| 60 | writing `/teltmp` after receive (store fits, output does not) | `tel: fail reason=io`, scratch removed by the app |

Measured on cts-i9, 5 repeats of the T6 smoke block: all 15 full-disk runs printed `tel: fail reason=io`, kept the previous `/telout` (248 B) byte for byte, released handles (`open_handles=0`) and the binding, and the guest printed `asid: ok` and `t2t: ok ...` afterwards. `cpu_ticks` 1 (0 free), 21 to 23 (20 free), 96 to 100 (60 free). Boundary measured separately: with 80 free clusters the 999-sample run still failed with `tel: fail reason=io`; with 82 it succeeded and replaced `/telout` with the complete 24,682 B output.

Before the handle fix, the 20-free-cluster case (and 2 and 5 free clusters) ended with `open_handles=1`.

## Output quota

Not produced. The R4c per-app output-byte quota is 65,536 B, counted over all `fs_write` calls of the app. The largest `/telapp` run writes 999 records of 16 B to `/telstg` (15,984 B) plus the 24,682 B `/telout` through `/teltmp`, about 40,666 B, below the quota. Reaching it would need a change to the quota or to the app, which is outside this slice. The scope wording names `tel: fail reason=output`; `/telapp` has no `output` reason and prints `io` for any refused write.

## App crash

The slot loads `/telapp` only if its length equals the published ELF length, so a separate crash app cannot be placed in the slot. Instead `patch` replaces the instruction right after a write in a copy of the published `/telapp` ELF, keeping its length. It finds that instruction by pattern (the `bl` to the `fs_write` stub followed by the compare of that call site):

| Case | Patch | Fault recorded |
| --- | --- | --- |
| `store` | BRK #0 right after the `fs_write` in `stage_flush` (first append to `/telstg`, 8 records) | `el0: app-fault esr=0xf2000000 elr=0x8000214c far=0x80008000` |
| `output` | BRK #0 right after the `fs_write` in `Out::flush` (first 256 B written to `/teltmp`) | `el0: app-fault esr=0xf2000000 elr=0x80002348 far=0x80008000` |
| `output-abort` | `mov x8, #0x5678; str xzr, [x8]` at the same point (data abort on a store) | `el0: app-fault esr=0x92000045 elr=0x8000234c far=0x5678` |

The `elr` values are from the committed tree built on cts-i9. The layout of the published `/telapp` ELF differed between the development clone and this tree (the `store` BRK was at `0x80002154` in the development clone), so `patch` finds the crash points by instruction pattern, not by fixed address, and the checker accepts any recorded `elr`.

These are deliberate crashes of a patched copy of `/telapp`, not spontaneous crashes. A crashed app prints no `tel: fail` line; the named record is the kernel `el0: app-fault esr=... elr=... far=...` line, and the run line shows `killed=true`. 5 repeats each: all 15 crash runs recorded the fault above, kept the previous `/telout` byte for byte, released handles and the binding, and the guest went on. Left on the image: `store` leaves `/telstg` (128 B); `output` and `output-abort` leave `/telstg` (15,984 B) and a partial `/teltmp` (256 B, no trailer). `/telout` is never the partial file, because the partial output stays in `/teltmp` until the rename.

## Virtual SError

Opt-in build `telapp-vserror`, QEMU `virt,virtualization=on` and the ADR-111 EL2 shim, as in ADR-114 R3c. FAT `/wvseat` holds `<k> <syndrome>`. The injection is armed only for the `/telapp` run. The virtual SError becomes pending after the body of the app's k-th public SVC and is taken at the next EL0 boundary. It is not raised inside the disk write itself.

`scripts/telapp-vserror-smoke.sh`, 5 repeats each, previous `/telout` 248 B, T5 `duplicate` script:

| Row | Point | Result |
| --- | --- | --- |
| contain, AET UER (0xc11) | k=15, right after the `fs_write` that appends the stored samples to `/telstg` | `exception: serror contained at=svc nr=23 aet=uer; app killed`, `telapp: run ok=false ... killed=true`, previous `/telout` intact, guest went on: 5/5 |
| contain, AET UER (0xc11) | k=47, right after the `fs_write` of `/teltmp` (89 B, before `fs_sync` and the rename) | `exception: serror contained at=svc nr=31 aet=uer; app killed`, previous `/telout` intact, `/teltmp` 89 B left, guest went on: 5/5 |
| park, AET UC (0x11) | k=47 | `exception: serror pending at=svc nr=31; hard stop`, previous `/telout` intact: 5/5. The kernel parks, which is the existing fail-closed path, so "kernel alive" does not hold for this row by design. |
| clean | no `/wvseat` | `tel: ok ok=3 rejected=0 dup=4 lost=0`, no virtual SError |

A killed app prints no `tel: fail` line; the named record is the `exception: serror contained ...; app killed` line (contain rows) or the hard-stop line (park row). A sweep of k = 0 to 80 with the duplicate script and with the T4 golden script found no torn `/telout`: before the rename the previous `/telout` stayed, from the rename on the new complete `/telout` was in place. After the rename and after the app printed `tel: ok`, a contained virtual SError still marks the run `killed=true`, and the slot prints `telapp: probe missed`; the `/telout` is then the new complete file.

## Negative controls

Smoke (T6 block): the `tel: fail` line removed from a full-disk log; one byte of the previous `/telout` changed in the image after a full-disk run; the app-fault line removed from a crash log; serial logs cut right after the `/telapp` lines with the host lines kept (full disk and crash). All rejected.

Virtual SError script: one byte of the previous `/telout` changed; the contained line removed; serial cut after the `/telapp` lines with host lines kept; the park run checked as a contain row. All rejected.

## Limits

- Output quota: not produced (see above).
- No `tel: fail reason=...` for crash and virtual SError: the app is killed before it can print; the named record is the kernel fault or SError line.
- Crash cases use patched copies of the `/telapp` ELF.
- The virtual SError is taken at the EL0 boundary after the SVC that did the write, not inside the write.
- Scratch files (`/telstg`, `/teltmp`) can stay after a crash or a store-phase full disk. They are removed at the start of the next run and are never `/telout`.
- Not "has networking", not "has sockets". No EL0 isolation claim. When T6 landed, ADR-121 stayed Proposed.
