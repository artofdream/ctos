# ADR-121 T4 — `/telapp` golden run

- Status: **Accepted** (2026-12-26 CET). Merged via [#228](https://github.com/artofdream/ctos/pull/228) (`cc8f8c7d`, reviewed head `705f60f6`); green `main` CI on `cc8f8c7d`: [smoke 51683182086](https://github.com/artofdream/ctos/actions/runs/51683182086), [archify-honesty 51683182130](https://github.com/artofdream/ctos/actions/runs/51683182130), [pages 51683182341](https://github.com/artofdream/ctos/actions/runs/51683182341). Also green `main` CI on `86330233`: [smoke 51903549653](https://github.com/artofdream/ctos/actions/runs/51903549653), [archify-honesty 51903549589](https://github.com/artofdream/ctos/actions/runs/51903549589), [pages 51903549623](https://github.com/artofdream/ctos/actions/runs/51903549623). Fourth slice of [ADR-121](ADR-121-telemetry-collector-scope.md), after the [T1 spec](ADR-121-t1-telemetry-spec.md), [T2](ADR-121-t2-udp-in.md) and [T3](ADR-121-t3-el0-udp-recv.md). The EL0 app `/telapp` and its golden run only: no T5 to T7 negatives, soak or limits. When this slice landed, ADR-121 stayed **Proposed** and the ADR-121, T1, T2 and T3 ledger rows stayed as they were. Do not self-merge ([ADR-002](ADR-002-pr-identity-split.md)).
- Date: 2026-12-24 (CET)
- Base: main `e353a676` (after [#227](https://github.com/artofdream/ctos/pull/227), T3 merged).
- Machine: on-prem amd64 host, throwaway clone, QEMU `virt` TCG. No cloud, no CloudAgent.

## What T4 adds

| Part | Change |
| --- | --- |
| `user/tel-libctos` (new), `build.rs` | Freestanding libctos app, published as `target/tel-libctos.elf`. |
| `scripts/mkfat16.py` | Opt-in `--telapp ELF` writes 8.3 `TELAPP` (VFS `/telapp`); images built without it are unchanged. `--check-telout GOLDEN` requires `/telout` complete under the T1 trailer rule and byte-equal to the golden, and no `/teltmp` or `/telstg` left. |
| `src/telapp.rs` (new), `src/main.rs` | After `workapp: ok`, loads FAT `/telapp` if the slot exists and runs it as a KIND_APP under the unchanged R4b/R4c caps. Prints the pages, the lower-EL CPU ticks, and frame, handle and binding state after the run. |
| `src/el0.rs` | `app_cpu_ticks_used()` reads the app CPU tick counter after the run. |
| `src/virtio.rs`, `src/udpin.rs` | RX buffer and oversized-datagram delivery, see below. |
| `scripts/qemu-serial-inject.py` | After the guest cue `tel: ready`, if `CTOS_TEL_SCRIPT` is set, a host thread sends each LF-terminated line of the script as one UDP datagram to guest port 9000, 0.2 s after the cue and then `CTOS_TEL_PACE_S` apart (default 0.15 s), and prints `tel-client: sent=<n> pace_ms=<ms>`. At a `CTOS_QEMU_STOP_AT` cue QEMU is still killed and reaped before any sender thread is joined (#226), including this one. |
| `scripts/qemu-smoke.sh` | T4 block at the end of the default smoke, on its own image with `/telapp`: golden run, two negative controls, and the idle-deadline negative. |

## The app

- Binds guest port 9000 with `net_udp_bind` (SVC 32), prints `tel: ready`, and receives with `net_udp_recv` (SVC 33), each call waiting at most 1,000 ms.
- Applies the T1 grammar and counting rules: valid `seq=<n> id=<id> value=<v>`, payload over 214 B rejected (`-7`), empty datagram rejected (`-8`), duplicate `seq` counted in `dup` with the first stored sample kept, `lost` = highest stored `seq` − `ok`. Datagrams after `end` are not read.
- Ends on `end` (prints `tel: ok …`) or after 3 receive timeouts in a row, the idle deadline (prints `tel: idle …`).
- Writes `/telout` with the `/workapp` safe write sequence (ADR-114 R2d): remove stale `/teltmp`, write `/teltmp`, `fs_sync`, `fs_rename` to `/telout`.
- Stored samples go to the FAT16 scratch file `/telstg` as 16-byte records, because 999 samples do not fit the 3 mapped pages. `/telstg` is not in the T1 path list; it is removed at the start and at the end of a run, and `--check-telout` fails if it is left.
- **Known limit:** the app rescans `/telstg` for every new sample and for every `seq` from 1 to 999 when it writes the output, so CPU ticks grow with the number of stored samples. Single boots with valid samples only, at 50 ms pacing (TCG, on-prem amd64 host): 30 samples finished with `cpu_ticks=82`; 100 and 250 samples were stopped by the kernel at the 200-tick R4b cap (`el0: app-limit kind=cpu`), with no `/telout`, no frame, handle or binding left, and scratch files still on the disk: `/telstg` in both, plus a partial `/teltmp` with 100 samples (the app removes both at the start of its next run; that rerun is not tested here). The T1 maximum of 999 samples is therefore **not** met by T4. It needs a cheaper store in a later slice, not a higher cap. (See the sample-store note below.)

## Sample-store note (2026-12-25, CET)

A later slice replaces the rescanning store above. `/telstg` still holds 16-byte records appended in arrival order, but a presence bitmap indexed by `seq` decides duplicates without rescanning, appends are written 8 records (128 B) per `fs_write`, and the output reads `/telstg` once per bucket of 144 consecutive `seq` values (7 passes for `seq` 1 to 999; 152 before the stack change below), placing each bucket's records in `seq` order in a table on the stack. The T1 grammar, counting rules, idle deadline and publication (`/teltmp`, `fs_sync`, `fs_rename`) are unchanged. No kernel change; the R4b/R4c caps are unchanged.

Measured on cts-i9, QEMU `virt` TCG, one core, single boots unless a repeat count is given. "pace" is the host sender spacing (`CTOS_TEL_PACE_S`). Every finished run had `/telout` byte-equal to the T1 oracle `scripts/adr121-golden.py`, and no `/telstg` or `/teltmp` left.

| Samples | pace 0 | pace 1 ms | pace 50 ms |
| --- | --- | --- | --- |
| 30 | `cpu_ticks=3` | not run | `cpu_ticks=33` |
| 100 | `cpu_ticks=8` | not run | `cpu_ticks=107` and `108` |
| 150 | not run | not run | `cpu_ticks=161` |
| 250 | `cpu_ticks=21` | not run | stopped at the 200-tick cap during receive |
| 999 | 10 repeats, `cpu_ticks` 100 to 113 | 5 repeats, `cpu_ticks` 155 to 165 | stopped at the 200-tick cap during receive |

At pace 0, 999 samples also finished out of order (a permutation, `cpu_ticks=109`; reverse order, `cpu_ticks=99`), with duplicates and gaps (1,218 datagrams, 900 stored, `rejected=18 dup=300 lost=99`, `cpu_ticks=105`), and with the longest lines (`id=00000001`, `value=-2147483648`, `/telout` 37,885 B, `cpu_ticks=131`). At pace 1 ms the same out-of-order, reverse and duplicate-and-gap runs finished with `cpu_ticks` 166, 158 and 180.

999 samples did not finish at pace 2 ms or slower: at 2 ms all 999 were stored and the app was stopped while writing `/teltmp`; at 5 ms and slower it was stopped during receive. The stop is at the return from `net_udp_recv` when the sender paces slower than about one timer tick, so the charged ticks grow with the number of received datagrams and with the sender spacing, not only with the app's own work. At pace 50 ms, 200 and 250 samples were stopped during receive, around stored sample 192. So the T1 maximum of 999 samples is met within the unchanged caps only when the sender paces at about 1 ms or faster, as measured here. It is **not** met at the 50 ms and 150 ms pacing used by the earlier T4 measurement and by the smoke default. No sender or UDP drop was seen in the runs that finished: each stored every sample sent.

The code page uses 3,824 B of 4,096 B (272 B spare); the header + `.rodata` page uses 428 B; the third page is the stack. `pages=3` in every run above.

Stack (2026-12-25, CET): in the release `/telapp` ELF, `main` takes `0xef0` + `0x60` B, and its deepest callee chain (`Out::d` `0x30`, `Out::put` `0x50`, `Out::flush` `0x20`) took the stack to 4,080 B of the 4,096 B stack page with bucket 152, leaving 16 B (SP starts at the top of the page, `src/loader.rs` `user_sp = stack_va + PAGE`); a throwaway painted build measured the same low-water mark, `0x80007010`, on a 999-sample run with maximum-size values. The bucket table was then cut from 152 to 144 records (still 7 passes), which leaves 144 B. The page directly below the stack, `0x80006000`, is not mapped while `/telapp` runs, and a throwaway build that stored 8 B below the stack page took `el0: app-fault esr=0x92000047 far=0x80006ff8` and was killed, so an overflow faults instead of writing mapped memory. With bucket 144, 999 samples finished with `/telout` equal to the T1 oracle at pace 0 (3 boots, `cpu_ticks` 102, 103 and 105) and at pace 1 ms (2 boots, `cpu_ticks` 164 and 164), and the maximum-size 999-sample input finished at pace 0 (`/telout` 37,885 B, `cpu_ticks=132`); `pages=3` in each.

## Oversized datagram over the wire

The golden script's line 25 is a 216 B payload, a 258 B Ethernet frame. With the 256 B `NET_FRAME` buffer the posted RX descriptor holds 266 B (10 B virtio-net header + 256 B), so that frame never reached the guest and `/telout` ended `rejected=15` instead of `rejected=16`. T4 makes two small kernel changes so the T1 rule "payload over 214 B is rejected and counted" holds over the wire:

- `NET_FRAME` grows from 256 B to 260 B, so the descriptor (270 B) holds a 258 B frame. The largest accepted UDP payload stays 214 B: `udpin::PAYLOAD_MAX` is now the constant 214 instead of `NET_FRAME_MAX − 42`.
- In the EL0 receive path, a well-formed, unfragmented UDP datagram to port 9000 with a payload over 214 B returns `-7` (`UDP_RECV_TOO_LONG`) to the app at once, instead of being dropped silently. Other `drop-len` frames are still skipped. The T2 kernel probe is unchanged.

This changes a shared driver constant, also used by the TCP path, that ADR-121 and the T1/T2 pages describe as 256 B. Those pages keep their original text, and each has a dated T4 note at the end saying that `NET_FRAME` is now 260 B and the largest accepted payload stays 214 B.

## Smoke checks

- Golden run: `/telout` read from the FAT image equals `tests/fixtures/adr121/telout` byte for byte (248 B, trailer `ok=9 rejected=16 dup=3 lost=3`), and these exact lines (CR stripped): `telapp: fat bytes=<n>`, `tel: ready`, `tel: ok ok=9 rejected=16 dup=3 lost=3 ticks=<t>`, `telapp: run ok=true pages=3 cpu_ticks=<c> frames_before=<f> frames_after=<f> open_handles=0 binding_free=true killed=false`, `telapp: ok`, `tel-client: sent=31 pace_ms=<ms>`; `cpu_ticks` at most 200; image passes `--check-fat`.
- Negative control 1: the golden with `rejected=16` changed to `rejected=15` must fail `--check-telout`.
- Negative control 2: the image before the run (no `/telout`) must fail `--check-telout`.
- Idle deadline: the golden script without `end` and the two datagrams after it (28 datagrams) must print `tel: idle ok=9 rejected=16 dup=3 lost=3 ticks=<t>`, not `tel: ok`, and write the same `/telout`.

## Not claimed

- Not "has networking", not "has sockets", not a UDP product, no send path.
- Not "EL0 is isolated".
- QEMU `virt` user-net (SLIRP) with `hostfwd=udp:` on host loopback only; not real hardware, not a real network.
- No performance target; `ticks=` is logged only.
- No change to ADR-091 rev 4, ADR-106, ADR-114 or the Track N non-goals. A **virtual SError** keeps the existing fail-closed path.
