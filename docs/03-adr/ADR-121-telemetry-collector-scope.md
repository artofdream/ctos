# ADR-121 — Second target app scope: one small telemetry collector

- Status: **Accepted** (2026-12-26 CET). Scope merged via [#220](https://github.com/artofdream/ctos/pull/220) (`b22b1554`, reviewed head `682e9ecb`); green `main` CI on `b22b1554`: [smoke 51580888325](https://github.com/artofdream/ctos/actions/runs/51580888325), [archify-honesty 51580888134](https://github.com/artofdream/ctos/actions/runs/51580888134), [pages 51580888084](https://github.com/artofdream/ctos/actions/runs/51580888084). Slices T1 to T7 all merged, last [#232](https://github.com/artofdream/ctos/pull/232) (`86330233`, reviewed head `77cc5df3`); green `main` CI on `86330233`: [smoke 51903549653](https://github.com/artofdream/ctos/actions/runs/51903549653), [archify-honesty 51903549589](https://github.com/artofdream/ctos/actions/runs/51903549589), [pages 51903549623](https://github.com/artofdream/ctos/actions/runs/51903549623) (all 5 jobs, including the opt-in EL2 shim virtual SError job that runs the T6 `telapp-vserror` checks). The sponsor approved recording this acceptance on 2026-12-26 (CET). Changes **no claim**; does not widen ADR-091 rev 4, ADR-106, ADR-114, or the Track N non-goals. Drafting this ADR was approved by the sponsor on 2026-12-24, 08:59 CET (Europe/Berlin); that approval was for the scope text only.
- Date: 2026-12-24 (CET)
- Base: main `339e2ad9` (after [#218](https://github.com/artofdream/ctos/pull/218)). ADR-118 is the last ADR on main; ADR-119 and ADR-120 are reserved by parallel work, so this is ADR-121.
- Machine: on-prem amd64 workstation (docs only; throwaway clone). No cloud, no CloudAgent, no AWS call.
- Related: [ADR-114](ADR-114-first-target-workload-record-processing.md) (first target workload; names this follow-up), [ADR-114 R4b](ADR-114-r4b-resource-limits.md) / [R4c](ADR-114-r4c-output-bytes-and-powercut.md) (per-app limits), [ADR-063](ADR-063-network-foundation-scope.md) and [Track N](../04-roadmap/track-n.md) (locked non-goals), [ADR-066](ADR-066-virtio-net-first-frame.md) / [ADR-067](ADR-067-virtio-net-icmp-ping.md) / [ADR-068](ADR-068-el0-net-svc-sample.md) / [ADR-070](ADR-070-n3-udp-transport.md) / [ADR-071](ADR-071-n3x-el0-udp-svc.md) / [ADR-074](ADR-074-n5-thin-tcp.md) / [ADR-076](ADR-076-el0-tcp-svc.md) (existing network probes), [ADR-109](ADR-109-n6-inbound-tcp-hostfwd.md) (kernel-path inbound TCP over `hostfwd`), [limits](../overview/limits.md).
- Not touched: `src/`, `user/`, `libctos/`, `Cargo.*`, workflows, the required checks, the ADR-091 rev 4 and ADR-106 sentences.

## Question

ADR-114 left this open: "a **telemetry collector** (UDP/TCP ingest) is a plausible later follow-up, but it needs real network hardening (arbitrary ports, timeouts, malformed packets) well beyond the four fixed network probes. It gets its own ADR if wanted." What is the smallest honest scope for that second app?

## What the app does (proposed)

One purpose-built `no_std` EL0 app (`/telapp`, built against `libctos` like `/workapp`) receives telemetry samples sent by a host test as UDP datagrams to **one fixed guest port**, reached only through QEMU user-net `hostfwd=udp:` on host loopback. Each datagram carries one ASCII line `seq=<n> id=<id> value=<v>` (same field grammar as [R1](ADR-114-r1-record-spec.md), plus a decimal sequence number), or the line `end`. The app keeps the valid samples in sequence order in a fixed buffer, counts rejected, duplicate and missing samples, and on `end` (or its idle deadline) writes the samples in `seq` order plus a trailer `ok=<n> rejected=<r> dup=<d> lost=<l>` through `/teltmp` → `fs_sync` → `fs_rename` to `/telout`, prints `tel: ok ok=<n> rejected=<r> dup=<d> lost=<l> ticks=<t>`, and exits. The host test sends a committed golden datagram script (valid, malformed, duplicate, out-of-order and missing samples, then `end`), pulls `/telout` from the disk image, and compares it byte for byte with a committed golden file; a host-side oracle recomputes the golden output from the script, as `scripts/adr114-golden.py` does for ADR-114.

## What is true today (gaps, read from `main` `339e2ad9`)

| Gap | Today on `main` | Where |
| --- | --- | --- |
| Fixed probe endpoints | EL0 can call only `net_mac`, `net_ping`, `net_udp_dns`, `net_tcp_echo` (SYS 24, 25, 26, 28). Each runs one fixed exchange (DNS to `10.0.2.3:53`, guestfwd echo at `10.0.2.4:7`) and returns 0 or an error; no payload reaches EL0. | `libctos/src/lib.rs`; `src/syscall.rs` `SYS_NET_*`; [ADR-068](ADR-068-el0-net-svc-sample.md), [ADR-071](ADR-071-n3x-el0-udp-svc.md), [ADR-076](ADR-076-el0-tcp-svc.md) |
| No EL0 receive | No `udp_recv`, no bind, no listen/accept at EL0. Track N: "general `udp_send`/`udp_recv` / listen-accept / sockets ABI need another ADR." | [track-n.md](../04-roadmap/track-n.md) |
| Inbound is kernel-only and TCP | The only inbound path is the ADR-109 kernel probe: one passive open on port 8080, one connection, one line of at most 64 B, then close. No EL0 SVC. | `src/tcpin.rs`; [ADR-109](ADR-109-n6-inbound-tcp-hostfwd.md) |
| Buffers | RX posts **one** buffer of `NET_FRAME` = 256 B (about 214 B UDP payload); the virtqueue has 8 slots but no second RX buffer is posted. A burst can be dropped before the guest reads it. | `src/virtio.rs` `NET_FRAME`, `QSZ`, `net_post_rx` |
| Timeouts / polling | Receives poll the used ring against CNTPCT deadlines (`net_wait_used`); ADR-109 polls for up to 15 s. There is no EL0 way to wait with a timeout, and no idle or run deadline for an app other than the R4b CPU tick budget. | `src/virtio.rs`; `src/tcpin.rs` |
| Parsing | The N3 UDP reply check matches addresses, ports and DNS TXID, and does not verify the UDP or IPv4 header checksum. `tcpin.rs` does check the TCP checksum and drops fragments; inbound UDP parsing does not exist. | `src/virtio.rs` `is_udp_dns_reply`; `src/tcpin.rs` `parse` |
| Host plumbing | The hello-boot runner forwards only TCP (`hostfwd=tcp:…-:8080` and `-:8081`). | `scripts/qemu-serial-inject.py` |
| Storage | FAT16 file cap 65,536 B, `FS_IO_MAX` 512 B per call, `PATH_MAX` 16, R4b/R4c caps of 2 handles, 3 pages, 200 CPU ticks, 65,536 output bytes; 3 pages leave little room for sample buffers. | `src/vfs.rs`; `src/syscall.rs`; [R4b](ADR-114-r4b-resource-limits.md), [R4c](ADR-114-r4c-output-bytes-and-powercut.md) |

These are read from source and the ADRs; none is a new probe.

## UDP or TCP ingest

| | UDP | TCP (ADR-109 state machine) |
| --- | --- | --- |
| Kernel work | Parse one datagram per frame; no connection state | Connection state, sequence tracking, FIN/RST handling |
| Loss / duplicates | Possible; the app must count them (sequence numbers) | Hidden by retransmission; less to test, less honest about the wire |
| Malformed input | One bad datagram is dropped alone | A bad stream affects the connection |
| Track N | "general `udp_send`/`udp_recv` … need another ADR" (this ADR can be that ADR) | `listen`/`accept` is a locked non-goal |
| Host path | `hostfwd=udp:` on loopback (to be shown in T2) | `hostfwd=tcp:` already used by ADR-109 |

**Recommendation: UDP**, with one sample per datagram. It needs no connection state, keeps the EL0 surface to one receive call, makes loss and duplicates visible and testable, and stays clear of the `listen`/`accept` non-goal. TCP ingest stays out unless the sponsor chooses it.

## Smallest new EL0 network calls (proposed)

1. `net_udp_bind(port)` → handle `>= 1`, or a named error. Only **one** port is allowed (proposed 9000); any other port is refused. One binding per app run; closed when the app exits or is killed.
2. `net_udp_recv(h, buf, len, timeout_ms)` → payload bytes copied, `0` on timeout, or a named error. `len` is capped at the largest payload that fits `NET_FRAME` (214 B); the kernel copies only the payload, never headers. The kernel answers ARP, checks IPv4 header and UDP checksums (a zero UDP checksum is accepted, as IPv4 allows), drops fragments, other protocols, other destination ports and datagrams whose length fields disagree, and counts each drop by reason. `timeout_ms` is capped (proposed 1,000 ms); each call returns within that cap.
3. No send call, no source address returned to EL0, no `udp_send`, no sockets, no socket table.

Both calls validate pointers, lengths and handles with the existing EL0 checks (`user_range_ok_max`, ADR-094 rules).

**Track N:** this stays inside the locked non-goals (no BSD sockets, no TCP product, no `listen`/`accept`, no socket table, no TLS/HTTP, no DHCP/DNS product, no "has networking"). It uses the opening Track N already leaves: general `udp_recv` "need[s] another ADR". This ADR asks to be that ADR **only** for one fixed-port, receive-only, payload-only call. If the sponsor reads that line as forbidding any EL0 receive, the sponsor decision is to allow this one narrow call; nothing wider is asked.

## Failure behaviour (proposed)

- **Malformed datagram** (bad grammar, bad field, bad checksum, length mismatch): dropped, `rejected` rises, never stored, never a crash.
- **Oversized**: a payload longer than the app buffer or the frame limit is dropped and counted as rejected; never truncated and stored as valid.
- **Duplicate** `seq`: counted in `dup`, stored once.
- **Lost / out of order**: out-of-order samples are placed by `seq`; missing numbers are counted in `lost` at the end.
- **Flood**: the kernel keeps one binding and bounded buffers; excess datagrams are dropped and counted; the app and kernel keep running; the R4b CPU tick budget still ends a runaway app.
- **Full disk or output quota**: the write is refused with a named reason (`tel: fail reason=io` or `reason=output`), the previous `/telout` stays intact.
- **App crash**: recorded (`esr`/`elr`/`far`), kills only the app, as in [R3e](ADR-114-r3e-app-crash-survival.md). A **virtual SError** keeps the existing fail-closed path ([R3c](ADR-114-r3c-virtual-serror.md)).
- **R4b/R4c reuse**: the collector runs as a `KIND_APP` under the same caps (2 handles, 3 pages, 200 CPU ticks, 65,536 output bytes). Whether 200 ticks and 3 pages fit a receive loop is **measured first**, not assumed.

## Slices (one PR each; none starts without a sponsor go)

| Slice | Work | Probe that closes it | Negative |
| --- | --- | --- | --- |
| T1 | Collector spec: datagram grammar, golden script, golden `/telout`, host oracle | Host oracle `--check` and `--self-test` pass | Oracle rejects a changed golden file |
| T2 | Kernel inbound UDP on one port, `hostfwd=udp:` in the runner | Serial `net: udp-in-ok` plus host line with exact counts | Datagram to a second forwarded port is dropped and counted |
| T3 | EL0 `net_udp_bind` / `net_udp_recv` + small sample | `libctos: udp-in-ok` / sample marker with exact payload bytes | Other port, bad handle, bad pointer, over-long `len` refused |
| T4 | `/telapp` golden run | `tel: ok …` and `/telout` byte-exact golden | Script without `end` ends by idle deadline with a named result, not a hang |
| T5 | Negatives: malformed, oversized, duplicate, lost, flood | Each prints its named count and `/telout` matches its golden | Any kernel park or stored invalid sample fails the smoke |
| T6 | Storage and crash negatives: full disk / output quota, app crash, **virtual SError** | Named `tel: fail reason=…`; previous `/telout` intact; kernel alive | Torn or partial `/telout` presented as complete fails |
| T7 | Soak and limits under R4b/R4c; measured `ticks=` baseline | Zero mismatches and zero leaks over the chosen run count | Non-zero leak count fails |

## Acceptance criteria

All slices merged, each probe green on CI, `/telout` byte-exact for the golden script and every negative, and a claim sentence the sponsor accepts as written. Until then the ledger row stays as it starts.

## Not claimed

- Not "has networking", not "has sockets", not a sockets ABI, not a TCP or UDP product.
- Not production, not a "secure OS", not POSIX or Linux-compatible.
- QEMU `virt` user-net (SLIRP) with `hostfwd` on host loopback only, until shown otherwise; not real hardware, not a real network.
- No performance target: `ticks=` is measured first and logged only.
- No change to ADR-091 rev 4, ADR-106, ADR-114 or the Track N non-goals.

## Decisions for the sponsor (recommended default)

1. **Implement at all?** Default: no, until the sponsor says go; this PR is scope only.
2. **UDP or TCP ingest?** Default: UDP.
3. **Port:** default one fixed guest port 9000, not arbitrary ports.
4. **Allow the narrow EL0 receive under Track N?** Default: yes, only the two calls above.
5. **Record format:** default `seq=<n> id=<id> value=<v>`, one per datagram, plus `end`.
6. **Limits:** default reuse R4b/R4c unchanged; change only after measurement.
7. **Soak count:** default as ADR-114 (100 in CI, 1,000 opt-in on-prem).
8. **Ledger flag for the new row:** default **Unknown** (see below).

## Consequences

- Docs only: this ADR, a SUMMARY line, one ledger row. No code, workflow or check change.
- The new row starts **Unknown**: the ledger says "Unprobed = **Unknown**", the standing rule starts new rows at **Unknown**, and the ledger does not require **Planned** for unbuilt work.
- If the sponsor picks another second app, this ADR is superseded, not edited into a claim.

- **T4 note (2026-12-24, CET):** since ADR-121 T4, RX posts one buffer of `NET_FRAME` = 260 B, not 256 B, so the 216 B oversized datagram of the golden script reaches the guest. The largest accepted UDP payload is unchanged at 214 B (the gap table above describes `main` before T4).

- **Sample-store note (2026-12-25, CET):** a later slice replaces the rescanning `/telstg` store of T4 with a presence bitmap, batched appends and bucketed output reads (see the T4 page). On cts-i9, QEMU `virt` TCG, one core, 999 samples finished with `/telout` equal to the T1 oracle within the unchanged R4b/R4c caps when the host sender paced at 0 or 1 ms (worst `cpu_ticks` 113 of 10 repeats at pace 0, 165 of 5 at 1 ms). At 2 ms and slower, 999 samples were stopped at the 200-tick cap; at 50 ms, 200 and 250 samples were stopped during receive. So 999 samples are met only with fast sender pacing, as measured, and not at 50 ms or 150 ms pacing. ADR-121 stays Proposed.

- **T5 note (2026-12-25, CET):** T5 adds smoke checks for malformed, oversized, duplicate and lost input, each with its own script, exact named counts and `/telout` equal to the T1 oracle, and burst checks for a flood of valid and of invalid datagrams. In the burst checks about half of the datagrams are dropped, so the exact counts vary between boots and `/telout` is checked by invariants instead of against a fixed golden; see [T5](ADR-121-t5-negatives.md). Oversized datagrams are counted as rejected only up to a 218 B payload; larger ones are dropped before the guest classifies them and are not counted, never stored. ADR-121 stays Proposed.
- **T6 note (2026-12-25, CET):** T6 adds smoke checks for a full disk (0, 20 and 60 free clusters) and for app crashes of patched copies of the `/telapp` ELF (BRK after the first `/telstg` append, BRK and a data abort after the first `/teltmp` write), and an opt-in script for a virtual SError during the `/telapp` run. Full-disk runs print `tel: fail reason=io`; crashed or killed runs print no `tel: fail` line, and their named record is the kernel fault or virtual SError line. The output-byte quota (65,536 B) cannot be reached by `/telapp`, whose largest run writes about 40,666 B. See the [T6 page](ADR-121-t6-storage-crash.md).
- **T7 note (2026-12-25, CET):** T7 adds an opt-in consecutive soak of `/telapp` under the unchanged R4b/R4c caps (`--features telsoak-100` in CI via `scripts/qemu-smoke.sh`, `--features telsoak-1000` opt-in on-prem via `scripts/telapp-soak.sh`). On cts-i9, QEMU `virt` TCG, one core, 100 and 1,000 consecutive runs over real `hostfwd=udp:` finished with zero mismatches and zero frame, handle, binding, FAT-cluster, dirent, FAT-mirror or scratch leaks (pages=3, worst `cpu_ticks`=4 of 200; measured `ticks=` baseline logged). See the [T7 page](ADR-121-t7-soak-limits.md). ADR-121 stays Proposed.
