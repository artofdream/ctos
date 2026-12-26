# ADR-121 T3 — EL0 `net_udp_bind` (SVC 32) and `net_udp_recv` (SVC 33) on guest port 9000

- Status: **Accepted** (2026-12-26 CET). Merged via [#227](https://github.com/artofdream/ctos/pull/227) (`e353a676`, reviewed head `c043b1a7`); green `main` CI on `e353a676`: [smoke 51666680209](https://github.com/artofdream/ctos/actions/runs/51666680209), [archify-honesty 51666680334](https://github.com/artofdream/ctos/actions/runs/51666680334), [pages 51666680529](https://github.com/artofdream/ctos/actions/runs/51666680529). Also green `main` CI on `86330233`: [smoke 51903549653](https://github.com/artofdream/ctos/actions/runs/51903549653), [archify-honesty 51903549589](https://github.com/artofdream/ctos/actions/runs/51903549589), [pages 51903549623](https://github.com/artofdream/ctos/actions/runs/51903549623). Third slice of [ADR-121](ADR-121-telemetry-collector-scope.md), after the [T1 spec](ADR-121-t1-telemetry-spec.md) and [T2](ADR-121-t2-udp-in.md). EL0 receive calls and a small sample only: no `/telapp` (T4). When this slice landed, ADR-121 stayed **Proposed** and the ADR-121, T1 and T2 ledger rows stayed as they were. Do not self-merge ([ADR-002](ADR-002-pr-identity-split.md)).
- Date: 2026-12-24 (CET)
- Base: main `9826e0f5` (after [#224](https://github.com/artofdream/ctos/pull/224), T2 merged).
- Machine: on-prem amd64 host, throwaway clone, QEMU `virt` TCG. No cloud, no CloudAgent, no `kvm-recheck` dispatch.

## What T3 adds

| Part | Change |
| --- | --- |
| `libctos/src/lib.rs`, `libctos/src/sys.S` | `SYS_NET_UDP_BIND = 32`, `SYS_NET_UDP_RECV = 33`, wrappers `net_udp_bind`, `net_udp_recv`, `net_udp_recv_raw` (negative tests), and the named error constants. |
| `src/syscall.rs` | Dispatch for SVC 32 and 33. `net_udp_recv` checks, in order: handle is this run's binding, `len` is 1..=214, `timeout_ms` <= 1,000, then `buf`/`len` is writable EL0 memory (`user_range_ok_max`, ADR-094 rules). The binding is also released in `app_run_begin` and `kill_app`. |
| `src/exception.rs` | `return_from_el0` releases the UDP binding, so exit, kill and crash all free it. |
| `src/udpin.rs` | EL0 path: one binding per app run, handle 1, port 9000 only. Receive waits in slices of at most 50 ms until `timeout_ms`, answers ARP, and reuses the T2 `classify()` and `tally()`. Copies only the payload. |
| `src/virtio.rs` | `net_raw_rx` remembers the `used.idx` of the last RX completion it took (`NET_RX_TAKEN`). If `used.idx` moved past it, a frame landed in the posted buffer while no call was waiting, and it is taken instead of wiped by a re-post. After a wait expires, `used.idx` is checked once more before returning "none". New `net_raw_rx_arm()` re-posts the single RX buffer right after a frame is taken, so a frame that arrives before the next call is kept. These are shared driver lines, so the T2 kernel probe uses them too. |
| `src/udpinapp.rs` (new), `src/main.rs` | Boot probe: runs the embedded sample once and the crash variant twice, and checks the binding is free after exit and after crash. Left out of the opt-in `psci-exit` build, like the T2 probe. |
| `user/udpin-libctos`, `user/udpin-crash-libctos` (new), `build.rs` | Freestanding libctos sample and its crash variant (binds, then `BRK`), embedded in the kernel. |
| `scripts/qemu-serial-inject.py` | After the guest cue `libctos: udp-in-ready`, a host thread sends the sample's datagrams 0.3 s apart and prints `udp-in3-client: sent-open=<a> sent-closed=<b>`. |
| `scripts/qemu-smoke.sh` | Requires the exact guest and host lines below (CR stripped, whole-line match). |

## Calls

| Call | Result |
| --- | --- |
| `net_udp_bind(port)` | `1` for port 9000; `-1` other port; `-2` this run already has a binding. |
| `net_udp_recv(h, buf, len, timeout_ms)` | Payload bytes copied (`>= 1`); `0` on timeout; `-3` bad handle; `-4` bad pointer; `-5` `len` 0 or above 214; `-6` `timeout_ms` above 1,000; `-7` payload longer than `len` (dropped, not truncated); `-8` empty datagram. |

Receive-only: no send call, no source address returned to EL0, no sockets.

## Host script for the sample (0.2 s after the cue, then every 0.3 s)

| # | Sent to | Payload |
| --- | --- | --- |
| 1 | 9000 | `seq=1 id=1 value=11` (19 B) |
| 2 | 9001 | `seq=9 id=9 value=9` |
| 3 | 9000 | `seq=2 id=00000002 value=-7` (26 B) |
| 4 | 9000 | `t3-third-datagram` (17 B), received with `len` 4: `-7` |
| 5 | 9000 | empty datagram: `-8` |
| 6 | 9000 | 214 B `A`.. pattern |

## Closing probe and negatives

- `libctos: udp-in-bind other=-1 h=1 again=-2`
- `libctos: udp-in-neg handle=-3 handle0=-3`
- `libctos: udp-in-neg2 ptr=-4 len0=-5 len215=-5 timeout1001=-6`
- `libctos: udp-in-timeout ret=0`
- `libctos: udp-in-rx n1=19 n2=26 long=-7 empty=-8 max=214 tail=0`
- `libctos: udp-in-p1 seq=1 id=1 value=11`, `libctos: udp-in-p2 seq=2 id=00000002 value=-7`
- `libctos: udp-in-ok h=1 bytes=259`
- `udpin-el0: run1 ok=true ... binding-free-after-exit=true`, `udpin-el0: crash-run returned-ok=false fault=true ... binding-free-after-crash=true`, `udpin-el0: crash-run2 fault=true ...`, `udpin-el0: ok`
- Host: `udp-in3-client: sent-open=5 sent-closed=1`; `libctos: udp-in-crash bind=1` exactly twice.

## RX driver fix

Without the fix, a frame that landed in the posted RX buffer just as a 50 ms `net_raw_rx` wait expired, or between two calls, could be wiped when the next call re-posted the buffer, because `avail.idx == used.idx` was read as "nothing posted". With the fix the driver tells a filled buffer from an unposted one.

## Not claimed

- Not "has networking", not "has sockets", not a UDP product, no send path.
- Not "EL0 is isolated".
- QEMU `virt` user-net (SLIRP) with `hostfwd=udp:` on host loopback only; not real hardware, not a real network.
- No change to ADR-091 rev 4, ADR-106, ADR-114 or the Track N non-goals. A **virtual SError** keeps the existing fail-closed path.
