# ADR-121 T2 — Kernel inbound UDP on guest port 9000 over QEMU hostfwd

- Status: **Accepted** (2026-12-26 CET). Merged via [#224](https://github.com/artofdream/ctos/pull/224) (`9826e0f5`, reviewed head `00520a19`). The `main` smoke on `9826e0f5` ([smoke 51606212910](https://github.com/artofdream/ctos/actions/runs/51606212910)) failed in the ADR-120 orphan-image check (`free clusters 7923 != base 7927 after reclaim`), not in the T2 checks, which printed their expected lines; the next `main` merge [#226](https://github.com/artofdream/ctos/pull/226) (`d92e9711`) is green: [smoke 51643882256](https://github.com/artofdream/ctos/actions/runs/51643882256), [archify-honesty 51643882142](https://github.com/artofdream/ctos/actions/runs/51643882142), [pages 51643882264](https://github.com/artofdream/ctos/actions/runs/51643882264). Also green `main` CI on `86330233`: [smoke 51903549653](https://github.com/artofdream/ctos/actions/runs/51903549653), [archify-honesty 51903549589](https://github.com/artofdream/ctos/actions/runs/51903549589), [pages 51903549623](https://github.com/artofdream/ctos/actions/runs/51903549623). Second slice of [ADR-121](ADR-121-telemetry-collector-scope.md), after the [T1 spec](ADR-121-t1-telemetry-spec.md). Kernel path only: no EL0 receive call (T3) and no `/telapp` (T4). When this slice landed, ADR-121 stayed **Proposed** and the ADR-121 and T1 ledger rows stayed as they were. Do not self-merge ([ADR-002](ADR-002-pr-identity-split.md)).
- Date: 2026-12-24 (CET)
- Base: main `c969b82a` (after [#223](https://github.com/artofdream/ctos/pull/223), T1 merged).
- Machine: on-prem amd64 host, throwaway clone, QEMU `virt` TCG. No cloud, no CloudAgent, no `kvm-recheck` dispatch.
- Asked by: the sponsor merged T1 (#223) at 14:19 CET on 2026-12-24; T2 follows as its own PR for sponsor review.

## What T2 adds

| Part | Change |
| --- | --- |
| `src/udpin.rs` (new) | Parser and counters for inbound UDP, plus the boot probe `observe_probe`. |
| `src/main.rs` | Calls the probe once, right after the ADR-109 inbound TCP probe, in the default boot. ADR-121 does not ask for an opt-in feature. The probe is left out of the opt-in `psci-exit` build (ADR-118), whose runner has no UDP `hostfwd` and where the ADR-109 probe already waits out its 15 s; with the extra 10 s wait that boot passed its 20 s timeout. |
| `scripts/qemu-serial-inject.py` | Adds `hostfwd=udp:127.0.0.1:<p>-:9000` and `hostfwd=udp:127.0.0.1:<q>-:9001` to the existing user netdev, with two host UDP ports picked by binding port 0 on loopback. After the guest cue `net: udp-in-listen`, a host thread sends a paced script and prints `udp-in-client: sent-open=<a> sent-closed=<b>`. |
| `scripts/qemu-smoke.sh` | Requires the exact guest and host lines below (CR stripped, whole-line match). |

## Kernel checks, in order (every failure is a counted drop, never a panic)

1. Frame length is within the 256 B `NET_FRAME` buffer and at least 14 B. ARP is answered when it asks for 10.0.2.15 and is not counted.
2. Ethernet type IPv4; otherwise `drop-other`.
3. IPv4 version 4, IHL at least 20 B and inside the frame; IPv4 total length at least IHL + 8 and inside the received frame; otherwise `drop-len`.
4. IPv4 header checksum; wrong is `drop-csum`.
5. Fragment (MF or non-zero offset): `drop-frag`.
6. Protocol UDP and destination 10.0.2.15; otherwise `drop-other`.
7. UDP length at least 8 and equal to IPv4 total length minus IHL; otherwise `drop-len`. The payload is then at most 214 B by construction.
8. UDP checksum, when non-zero, over the IPv4 pseudo-header and datagram; wrong is `drop-csum`. A zero UDP checksum is accepted, as IPv4 allows.
9. Destination port 9000: accepted and counted in `accepted` (payload bytes in `bytes`). Any other port, including the second forwarded port 9001: dropped and counted in `drop-port`.

The kernel does not look at the payload grammar; that is the app's job (T1 rules, T4 app). The only payload it reads is the probe terminator.

## Probe

- Prints `net: udp-in-listen port=9000 closed=9001`, then receives frames until an accepted datagram whose payload is exactly `end`, or a 10 s deadline.
- Prints `net: udp-in-counts accepted=<n> bytes=<b> drop-port=<p> drop-len=<l> drop-csum=<c> drop-frag=<f> drop-other=<o> end=<yes|no>`.
- On `end`: `net: udp-in-ok port=9000 accepted=<n> drop-port=<p>`. On deadline: `net: udp-in-fail reason=timeout`, and the smoke fails.

## Host script

Paced at 0.15 s per datagram, because the guest posts one RX buffer:

| # | Sent to | Payload |
| --- | --- | --- |
| 1 | 9000 | `seq=1 id=1 value=1` |
| 2 | 9001 | `seq=2 id=2 value=2` |
| 3 | 9000 | `seq=3 id=3 value=3` |
| 4 | 9000 | `seq=4 id=4 value=4` |
| 5 | 9001 | `seq=5 id=5 value=5` |
| 6 | 9000 | `end` |

Expected: `accepted=4` (including `end`), `bytes=57`, `drop-port=2`, all other drop counts 0.

## Closing probe and negative

- Closes on serial `net: udp-in-ok` plus the exact counts, and the host line `udp-in-client: sent-open=4 sent-closed=2`.
- Negative: the two datagrams to the second forwarded port 9001 are dropped and counted (`drop-port=2`). If the port filter accepted them, `accepted` would be 6 and `drop-port` 0, and the exact-line check would fail. `cargo test` also checks the port filter and the counters by reason on crafted frames.

## Not claimed

- Not "has networking", not "has sockets", not a UDP product, no send path.
- QEMU `virt` user-net (SLIRP) with `hostfwd=udp:` on host loopback only; not real hardware, not a real network.
- Frames that SLIRP does not forward (bad checksums, fragments, oversized datagrams) are exercised by `cargo test` on crafted frames, not over the wire.
- No change to ADR-091 rev 4, ADR-106, ADR-114 or the Track N non-goals. A **virtual SError** keeps the existing fail-closed path.

- **T4 note (2026-12-24, CET):** since ADR-121 T4, the `NET_FRAME` RX buffer is 260 B, not 256 B, so the 216 B oversized datagram of the golden script reaches the classifier and is rejected. Check 1 still uses `NET_FRAME`, and the largest accepted UDP payload is unchanged at 214 B.
