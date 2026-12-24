# Track N — network foundation (virtio-net ARP + ICMP + UDP + thin TCP + inbound TCP + EL0 net/UDP/TCP samples)

Scope ADR: [ADR-063](../03-adr/ADR-063-network-foundation-scope.md). Separate from [Track A](track-a.md) (freestanding apps) and [Track B](track-b.md) (Linux-compat research — **never** implementation).

## Driving force (non-negotiable)

This track is **subordinate** to ctos core principles ([principles.md](../framework/principles.md)). Networking must **not** abandon honesty, fail-closed sensors, the three pillars, or virt learning scope. Do not override principles for a “has networking” headline.

- Honesty ledger — Verified only with a probe; N0 is **Planned** for runtime claims
- Antifragility — fail-closed smoke + ratchets; do not break blk/FAT markers
- Security — threat model names the I/O surface; no “secure OS”
- Performance — measure first; no invented benches
- Document-first / one milestone → one branch → one PR

## Goal

Bring up a **minimal** guest network path on QEMU `virt`: virtio-mmio **virtio-net**, discover the device, TX/RX **one raw Ethernet frame** (N1), an **ICMP echo** to the SLIRP gateway (N2), a **UDP datagram** to SLIRP DNS (N3), then a **thin TCP** active-open + one payload vs QEMU `guestfwd` echo (N5), with serial markers and fail-closed smoke. Reuse virtio-mmio patterns from blk ([ADR-028](../03-adr/ADR-028-virtio-blk-fat16.md)). N1: [ADR-066](../03-adr/ADR-066-virtio-net-first-frame.md). N2: [ADR-067](../03-adr/ADR-067-virtio-net-icmp-ping.md). N3: [ADR-070](../03-adr/ADR-070-n3-udp-transport.md). N3.x EL0 UDP SVC: [ADR-071](../03-adr/ADR-071-n3x-el0-udp-svc.md). N5 thin TCP: [ADR-074](../03-adr/ADR-074-n5-thin-tcp.md). EL0 TCP SVC: [ADR-076](../03-adr/ADR-076-el0-tcp-svc.md). N6 inbound TCP (one passive open over QEMU `hostfwd`): [ADR-109](../03-adr/ADR-109-n6-inbound-tcp-hostfwd.md).

## Keep

Honesty ledger, fail-closed `qemu-smoke`, existing virtio-blk + FAT16 + sample catalog markers, QEMU `virt` + AArch64 until an ADR widens it, Track A freestanding path.

## Mile ladder

| ID | Work | Probe that closes it | Status |
| --- | --- | --- | --- |
| N0 | Scope ADR + docs wiring | Docs-build; ledger Planned row; no Verified invent | **Accepted (docs)** — [ADR-063](../03-adr/ADR-063-network-foundation-scope.md) |
| N1 | Link bring-up / first frame | Discover + TX/RX one raw Ethernet frame; QEMU `-netdev` / `-device virtio-net-device`; smoke greps; keep blk/FAT green | **Verified** when this tip’s `qemu-smoke` prints `net: ok` ([ADR-066](../03-adr/ADR-066-virtio-net-first-frame.md)) |
| N2 | ARP + ICMP ping (kernel-path) | After ARP: ICMP echo request/reply vs `10.0.2.2`; `net: icmp-tx` / `net: icmp-rx` / `net: ping-ok`; keep N1 + blk/FAT green | **Verified** when this tip’s `qemu-smoke` prints `net: ping-ok` ([ADR-067](../03-adr/ADR-067-virtio-net-icmp-ping.md)) |
| N3 | Transport — minimal UDP (IPv4) | UDP TX/RX vs SLIRP DNS `10.0.2.3:53`; `net: udp-tx` / `net: udp-rx` / `net: udp-ok`; keep N1/N2 + blk/FAT green | **Verified** when this tip’s `qemu-smoke` prints `net: udp-ok` ([ADR-070](../03-adr/ADR-070-n3-udp-transport.md)) |
| N4 | Freestanding sample using net SVCs | After N1+ Verified; EL0 `net_mac`/`net_ping` + FAT `/netdemo`; smoke greps | **Verified** when this tip’s `qemu-smoke` prints `libctos: net-ok` / `netdemo: ok` ([ADR-068](../03-adr/ADR-068-el0-net-svc-sample.md)) |
| N3.x | EL0 UDP DNS SVC + freestanding sample | After N3 Verified; EL0 `net_udp_dns` + FAT `/udpdemo`; smoke greps | **Verified** when this tip’s `qemu-smoke` prints `libctos: udp-ok` / `udpdemo: ok` ([ADR-071](../03-adr/ADR-071-n3x-el0-udp-svc.md)) |
| N5 | Thin TCP (active open + one payload) | After N3; TCP SYN/est + one payload echo vs `guestfwd` `10.0.2.4:7`; `net: tcp-syn` / `net: tcp-est` / `net: tcp-tx` / `net: tcp-rx` / `net: tcp-ok`; keep N1–N3 + blk/FAT green | **Verified** when this tip’s `qemu-smoke` prints `net: tcp-ok` ([ADR-074](../03-adr/ADR-074-n5-thin-tcp.md)) |
| N5.x | EL0 thin TCP SVC + sample | After N5; `SYS_NET_TCP_ECHO` (28) quiet guestfwd echo; FAT `/tcpdemo`; `libctos: tcp-ok` / `tcpdemo: ok`; keep `net: tcp-ok` | **Verified** when this tip’s `qemu-smoke` prints `libctos: tcp-ok` / `tcpdemo: ok` ([ADR-076](../03-adr/ADR-076-el0-tcp-svc.md)) |
| N6 | Inbound TCP (one passive open over QEMU `hostfwd`) | Guest listens on port 8080: line → reply → close; RST on closed port 8081; `net: tcp-in-listen port=8080 closed=8081` / `net: tcp-in-ok`; host `hostfwd-client: neg=reset pos=ok rx=19 eof=yes`; keep N1–N5 | **Verified** in the ledger (QEMU `virt` TCG, SLIRP on host loopback) ([ADR-109](../03-adr/ADR-109-n6-inbound-tcp-hostfwd.md)). Kernel path only; no sockets API or EL0 SVC |

## Explicit non-goals (locked until new ADR + sponsor)

BSD sockets as product; TCP **stack as product** / sockets `listen`/`accept` API / multi-connection socket table (N5 is one active-open + one payload only — [ADR-074](../03-adr/ADR-074-n5-thin-tcp.md); N6 adds one kernel-path passive open on one port, with no sockets API — [ADR-109](../03-adr/ADR-109-n6-inbound-tcp-hostfwd.md)); TLS; HTTP stack; DHCP/DNS as product features (N3/N3.x may *use* SLIRP DNS as probe bait only); Wi‑Fi; virtio-pci-only foundation stories; Linux net stack; “has networking / sockets OS” marketing. N3.x adds EL0 `net_udp_dns` only ([ADR-071](../03-adr/ADR-071-n3x-el0-udp-svc.md)); N5.x adds EL0 `net_tcp_echo` only ([ADR-076](../03-adr/ADR-076-el0-tcp-svc.md)); general `udp_send`/`udp_recv` / listen-accept / sockets ABI need another ADR. N4 EL0 net ABI remains the tiny `net_mac`/`net_ping` surface ([ADR-068](../03-adr/ADR-068-el0-net-svc-sample.md)).

## Honesty

Do **not** say the guest “has networking” or “has sockets.” N0 is scope ([ADR-063](../03-adr/ADR-063-network-foundation-scope.md)). N1 first-frame is [ADR-066](../03-adr/ADR-066-virtio-net-first-frame.md) (`net: ok`). N2 ICMP ping is [ADR-067](../03-adr/ADR-067-virtio-net-icmp-ping.md) — Verified only with `net: ping-ok` on a named tip. N3 UDP is [ADR-070](../03-adr/ADR-070-n3-udp-transport.md) — Verified only with `net: udp-ok` on a named tip. N3.x EL0 UDP SVC sample is [ADR-071](../03-adr/ADR-071-n3x-el0-udp-svc.md) — Verified only with `libctos: udp-ok` / `udpdemo: ok` on a named tip. N4 EL0 net sample is [ADR-068](../03-adr/ADR-068-el0-net-svc-sample.md) — Verified only with `libctos: net-ok` / `netdemo: ok` on a named tip. N5 thin TCP is [ADR-074](../03-adr/ADR-074-n5-thin-tcp.md) — Verified only with `net: tcp-ok` on a named tip. N5.x EL0 TCP SVC sample is [ADR-076](../03-adr/ADR-076-el0-tcp-svc.md) — Verified only with `libctos: tcp-ok` / `tcpdemo: ok` on a named tip. Still not BSD sockets / TCP product / DHCP/DNS product. CloudAgent HELD; evidence tags agent-box / amd64 workstation. No self-merge ([ADR-002](../03-adr/ADR-002-pr-identity-split.md)).
