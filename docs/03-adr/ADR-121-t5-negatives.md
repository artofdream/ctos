# ADR-121 T5 — Negatives: malformed, oversized, duplicate, lost, flood

- Status: **Accepted** (2026-12-26 CET). Merged via [#230](https://github.com/artofdream/ctos/pull/230) (`bfac4be0`, reviewed head `f1694071`); green `main` CI on `bfac4be0`: [smoke 51742898066](https://github.com/artofdream/ctos/actions/runs/51742898066), [archify-honesty 51742898035](https://github.com/artofdream/ctos/actions/runs/51742898035), [pages 51742897947](https://github.com/artofdream/ctos/actions/runs/51742897947). Also green `main` CI on `86330233`: [smoke 51903549653](https://github.com/artofdream/ctos/actions/runs/51903549653), [archify-honesty 51903549589](https://github.com/artofdream/ctos/actions/runs/51903549589), [pages 51903549623](https://github.com/artofdream/ctos/actions/runs/51903549623). Fifth slice of [ADR-121](ADR-121-telemetry-collector-scope.md), after the [T1 spec](ADR-121-t1-telemetry-spec.md), [T2](ADR-121-t2-udp-in.md), [T3](ADR-121-t3-el0-udp-recv.md), [T4](ADR-121-t4-telapp.md) and the sample-store slice ([#229](https://github.com/artofdream/ctos/pull/229)). Test-focused: no change to `/telapp`, the kernel, the T1 spec, or the R4b/R4c caps (200 CPU ticks, 3 pages, 2 handles) and tick accounting. When this slice landed, ADR-121 stayed **Proposed** and the ADR-121 and T1 to T4 ledger rows stayed as they were. Do not self-merge ([ADR-002](ADR-002-pr-identity-split.md)).
- Date: 2026-12-25 (CET)
- Base: `ed38a305` (head of #229, the sample-store slice with the 144-record output bucket).
- Machine: cts-i9, on-prem amd64 host, throwaway clone, QEMU `virt` TCG, one core. No cloud, no CloudAgent.

## What T5 adds

| Part | Change |
| --- | --- |
| `tests/fixtures/adr121/t5/` (new) | Four datagram scripts: `malformed`, `oversized`, `duplicate`, `lost`. Byte-exact (`.gitattributes`). The two 20,000-datagram burst scripts are generated at test time, not committed. |
| `scripts/adr121-t5-check.py` (new) | Host checker. `class` mode: exact named counts on serial equal to the T1 oracle `scripts/adr121-golden.py`, `/telout` byte-equal to the oracle output (`mkfat16.py --check-telout`, which also fails if `/telstg` or `/teltmp` is left), no stored line invalid, clean run line (frames unchanged, `open_handles=0`, `binding_free=true`, `killed=false`, `cpu_ticks` at most 200), and the guest kernel went on after `/telapp`: the guest lines `asid: ok` and `t2t: ok asid-a=1 asid-b=2 va=0x80007000 read,write,same-va`, printed by `src/main.rs` after `telapp::observe_probe()`, appear after the `telapp: run` line, in that order. `flood` mode: invariants, see below. `gen-flood valid` or `gen-flood invalid` OUT: writes a burst script. |
| `scripts/qemu-serial-inject.py` | `CTOS_TEL_BURST=1`: the host sender sends the script with no sleep at all between datagrams and prints `tel-client: sent=<n> pace_ms=burst`. Without it the sender is unchanged; `CTOS_TEL_PACE_S=0` still calls `time.sleep(0)` after each datagram. |
| `scripts/qemu-smoke.sh` | T5 block after the sample-store block in the default smoke: four class runs, three class negative controls, two burst runs, burst negative controls, and a negative control for the guest-continues check. The T5 boots stop QEMU at `read,write,same-va`, the end of the `t2t: ok` line, so the guest lines after `/telapp` are in the log. `CTOS_TEL_T5_REPEAT=N` repeats the two burst runs N times (default 1). |

## Class scripts (pace 0)

The T4 golden script already mixes malformed, oversized, duplicate and missing samples (`ok=9 rejected=16 dup=3 lost=3`). T5 adds one script per class so that each class has its own named count, and does not rerun the golden.

| Script | Datagrams | Content | Oracle result |
| --- | --- | --- | --- |
| `malformed` | 27 | `seq` 1 to 5, 20 malformed datagrams (empty, `hello`, CR, double space, `+`, leading-zero and zero `seq`, `seq` 1000, 9-digit `id`, `i32` overflow and underflow, trailing space, commas, NUL, non-ASCII, `END`, `end `, wrong field order, tab, leading space), then `seq` 6, `end` | `ok=6 rejected=20 dup=0 lost=0` |
| `oversized` | 9 | `seq` 1 to 3, payloads of 215, 216 and 218 B that start like a valid sample, a 214 B payload of padding (within the length limit, rejected by grammar), `seq` 7, `end` | `ok=4 rejected=4 dup=0 lost=3` |
| `duplicate` | 8 | `seq` 1, 2, 1 (other value), 1 (other `id`), 2, 3, 3, `end` | `ok=3 rejected=0 dup=4 lost=0` |
| `lost` | 6 | `seq` 4, 6, 2, 9, 6 (duplicate), `end`: missing head 1 and gaps 3, 5, 7, 8 | `ok=4 rejected=0 dup=1 lost=5` |

Measured on cts-i9, single boots at pace 0: each run printed `tel: ok` with exactly the oracle counts, `/telout` was byte-equal to the oracle output (malformed 144 B, oversized 105 B, duplicate 89 B, lost 105 B), `cpu_ticks` 2 to 3 (2 in all 5 later repeats with the guest-continues check), `pages=3`, frames unchanged, `open_handles=0`, `binding_free=true`, `killed=false`, and no `/telstg` or `/teltmp` left. The same held in all 5 repeats of the T5 smoke block with the guest-continues check.

## Oversized datagrams above 218 B

The RX descriptor holds a frame of at most 260 B (`NET_FRAME` 260 B since T4). A UDP payload of 218 B is a 260 B Ethernet frame; 219 B is 261 B. Measured with one oversized datagram between two valid samples, paced 10 ms: payloads of 215, 216, 217 and 218 B were counted (`rejected=1`, `/telout` equal to the oracle); payloads of 219, 220, 221, 222, 224, 230, 256 and 300 B were not counted (`rejected=0`), and the run still ended `tel: ok` with both valid samples stored and nothing invalid stored. So the ADR-121 failure rule "oversized ... dropped and counted as rejected" holds over the wire only up to 218 B; a larger datagram is dropped before the guest classifies it and is not counted. It is never stored. This is a limit of the receive path, not fixed in this test slice; the oversized script therefore uses 215, 216 and 218 B.

## Flood

**Sender speed matters.** With `CTOS_TEL_PACE_S=0` the sender still sleeps 0 s after each datagram. At that pace no datagram was dropped: 12,000 valid datagrams were all counted (`ok=999 dup=11001`), but the run was at the edge of the 200-tick cap (finished with `cpu_ticks=195` and `198` in two boots, killed at the cap in two others). With no sleep at all (burst mode), 20,000 datagrams leave the host in about 0.06 s, and about half are dropped.

**Burst runs (smoke).** Each burst script has no `end`, so a run that is not killed ends by the idle deadline with `tel: idle`.

Measured on cts-i9, 5 repeats of the T5 smoke block with the guest-continues check and the generated burst scripts, 20,000 datagrams per burst:

| Burst | sent | received | dropped | Result | `cpu_ticks` |
| --- | --- | --- | --- | --- | --- |
| valid | 20,000 | 10,041 to 10,169 | 9,831 to 9,959 | `tel: idle ok=999 rejected=0 dup=9042..9170 lost=0`, `/telout` invariants held | 182 to 195 |
| invalid | 20,000 | 10,191 to 10,616 | 9,384 to 9,809 | `tel: idle ok=0 rejected=10191..10616 dup=0 lost=0`, nothing stored | 88 to 95 |

All 5 repeats of both bursts passed the invariant checker, ended `tel: idle`, printed `asid: ok` and `t2t: ok ...` after the `telapp: run` line, and none was killed at the cap. An earlier version of the checker, which stopped QEMU at the `/telapp` lines and did not check the guest lines after them, passed 10 repeats with similar ranges (valid: received 10,041 to 10,169, `cpu_ticks` 169 to 193; invalid: received 10,172 to 10,567, `cpu_ticks` 82 to 93); those repeats do not show that the guest went on. Received = `ok` + `rejected` + `dup` as counted by the app. Smaller bursts: 5,000, 8,000, 9,000 and 10,000 valid datagrams sent as a burst were all counted (no drop); 11,000 and 12,000 already lost some.

**Why invariants.** Because drops vary from boot to boot, the exact `dup` and `rejected` counts are not deterministic, so a fixed golden `/telout` is not possible for the burst runs. This differs from the T5 scope wording "`/telout` matches its golden". The burst checker instead requires:

- a named ending: `tel: idle ok=.. rejected=.. dup=.. lost=..` and a clean run line (frames unchanged, `open_handles=0`, `binding_free=true`, `killed=false`, `cpu_ticks` at most 200), or a kill at the unchanged 200-tick cap (`el0: app-limit kind=cpu ticks=200`, `killed=true`, frames, handles and binding released, no `/telout`);
- `/telout` complete under the T1 trailer rule, its trailer equal to the serial counts, and `ok` equal to the number of stored lines;
- every stored line a valid, canonical sample that appears byte for byte in the sent script; stored `seq` strictly ascending (so no duplicate stored);
- `lost` = highest stored `seq` − `ok` (0 if nothing stored);
- received = `ok` + `rejected` + `dup` at most the number sent;
- valid burst: `rejected=0`; invalid burst: `ok=0`, `dup=0`, `lost=0` and no stored line;
- no `tel: fail`, no kernel panic, and the guest lines `asid: ok` then `t2t: ok ...` printed after the `telapp: run` line, so the guest kernel went on (the runner prints its host lines only after QEMU has stopped, so they prove nothing about the guest);
- no `/telstg` or `/teltmp` left after a finished run.

The checker does not require that drops happened; the drop counts are logged.

**Endless flood.** A host sender that kept sending as fast as possible for 10 s (about 2.0 million datagrams: valid, invalid, and alternating) ended every time with the app killed at the 200-tick cap: `el0: app-limit kind=cpu ticks=200`, `telapp: run ok=false ... open_handles=0 binding_free=true killed=true`, no `/telout`, and `/telstg` left on the disk (15,872 B for the valid and mixed floods, 0 B for the invalid flood), as for earlier capped runs. Rerun with the boot allowed to run past `/telapp` (QEMU stopped at the end of the `t2t: ok` line), once each for valid, invalid and alternating input: after `telapp: run ok=false ... killed=true` and `telapp: probe missed` (printed twice, by `telapp::observe_probe()` and by `main`), the guest printed `asid: dual`, `asid: conflict`, `asid: ok` and the `t2t:` lines ending with `t2t: ok asid-a=1 asid-b=2 va=0x80007000 read,write,same-va`, so the guest kernel went on in all three cases. The earlier endless-flood logs stopped QEMU at `telapp: probe missed`, so they could not show this. The pass condition for an endless flood is this clean kill: resources released, no `/telout` presented, kernel alive. It is not in the smoke; it was measured with a throwaway sender on cts-i9.

## Negative controls

- Class checker: on the malformed run, the serial counts changed (`rejected=20` to `19`), one stored `/telout` line changed, and the run line changed to `open_handles=1` must each fail the checker.
- Guest-continues check: the malformed serial log and the valid-burst serial log, each cut right after the `/telapp` lines with the runner's host lines kept, must fail their checker.
- Burst checker: on the valid burst, a stored line that was never sent, a stored invalid line, and serial counts that differ from the trailer must each fail; on the invalid burst, `ok=1` on serial must fail. The burst controls run only when the burst finished by the idle deadline.

## Sample-store reruns with the 144-record bucket

#229 measured these with the 152-record bucket only. Rerun on `ed38a305` (144-record bucket), cts-i9, single boots:

| Input | pace | Result |
| --- | --- | --- |
| 100 samples | 50 ms | finished, `/telout` equal to the oracle, `cpu_ticks=108` |
| 150 samples | 50 ms | finished, `/telout` equal to the oracle, `cpu_ticks=158` |
| 200 samples | 50 ms | stopped at the 200-tick cap during receive, no `/telout` |
| 999 shuffled | 0 | finished, `/telout` equal to the oracle, `cpu_ticks=106` |
| 999 reversed | 0 | finished, `/telout` equal to the oracle, `cpu_ticks=109` |
| 999 with duplicates and gaps (1,218 datagrams) | 0 | finished, `ok=900 rejected=18 dup=300 lost=99`, `/telout` equal to the oracle, `cpu_ticks=107` |

These match the 152-record results (50 ms: 100 samples `cpu_ticks` 107 and 108, 150 samples 161, 200 samples stopped; pace 0: shuffled 109, reversed 99, duplicates and gaps 105).

## Burst script hashes

`python3 scripts/adr121-t5-check.py gen-flood valid OUT` and `gen-flood invalid OUT` write the burst scripts. Their sha256 matches the scripts used for the measurements above, which were generated the same way before they were committed and then dropped from the branch history:

| Script | Bytes | sha256 |
| --- | --- | --- |
| valid burst | 524,512 | `5812da0ae2539e19750d77536d90fbe76d43c5dd6b8f2932ff1db0174ebba0af` |
| invalid burst | 208,890 | `1047d7246a20d6dd3a8759de5f7d01aabf5eff93f869a7ff66441d53c8af749b` |

## Added smoke time

With the boots running on to the end of the `t2t: ok` line, the T5 block printed `ADR-121 T5 negatives done in 34 s` in all 5 repeats (four class boots, two burst boots, host-side negative controls). The tail of the smoke from the T4 block to the end took 58.0 to 58.5 s with T5. The same tail without the T5 block (the T4 and sample-store blocks, same tree) took 24.0 to 24.1 s three times, so T5 adds about 34 s to the default smoke. The earlier version, which stopped at the `/telapp` lines, also took 33 to 34 s. The two-core smoke (`CTOS_SMP2_ONLY=1`) does not run the T4 or T5 blocks.

## Not claimed

- Not "has networking", not "has sockets", not a UDP product, no send path.
- Not "EL0 is isolated".
- QEMU `virt` user-net (SLIRP) with `hostfwd=udp:` on host loopback only; not real hardware, not a real network.
- Burst drop counts are measured on cts-i9 and may differ on another host.
- No T6 (storage, crash, virtual SError) or T7 (soak, limits).
- No change to ADR-091 rev 4, ADR-106, ADR-114 or the Track N non-goals. A virtual SError keeps the existing fail-closed path.
