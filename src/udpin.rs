//! Inbound UDP on one fixed guest port (ADR-121 T2).
//!
//! Kernel path only: the guest receives UDP datagrams that the host sends
//! through QEMU user-net hostfwd=udp:127.0.0.1:<p>-:9000 on host loopback.
//! A second forward maps to guest port 9001, where nothing listens; those
//! datagrams are dropped and counted (the T2 negative).
//!
//! Every untrusted field is bounds-checked against the received length and
//! the NET_FRAME limit (260 B since ADR-121 T4) before it is read: Ethernet type, IPv4 version
//! and IHL, IPv4 total length, IPv4 header checksum, fragments, protocol,
//! destination address, UDP length and UDP checksum (a zero UDP checksum is
//! accepted, as IPv4 allows). Each drop is counted by reason. Nothing here
//! panics on a malformed frame.
//!
//! No EL0 receive call (T3), no /telapp (T4), no send path, no sockets.
//! Not "has networking", not a UDP product. QEMU virt user-net only.

use core::fmt::Write;

use crate::uart;
use crate::virtio::{self, NET_FRAME_MAX};

/// The one guest port that accepts inbound UDP (ADR-121 default).
pub const LISTEN_PORT: u16 = 9000;
/// hostfwd also maps a second port to this guest port; it is refused.
pub const CLOSED_PORT: u16 = 9001;
const GUEST_IP: [u8; 4] = [10, 0, 2, 15];
/// Largest accepted UDP payload: 214 B (14 + 20 + 8 + 214 = 256 B frame).
/// Pinned to 214 B (ADR-121 T4); NET_FRAME is 260 B so the 216 B oversized datagram reaches the classifier.
pub const PAYLOAD_MAX: usize = 256 - 14 - 20 - 8;
const DEADLINE_MS: u64 = 10_000;
const END: &[u8] = b"end";

fn be16(b: &[u8], o: usize) -> u16 {
    u16::from_be_bytes([b[o], b[o + 1]])
}

/// Why a frame was not accepted. Every variant is a counted drop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Drop {
    /// Not IPv4/UDP addressed to the guest, or not UDP at all.
    Other,
    /// Ethernet/IP/UDP length fields are short, disagree, or exceed the frame.
    Len,
    /// IPv4 header checksum wrong.
    IpCsum,
    /// Fragment (MF set or non-zero offset).
    Frag,
    /// UDP checksum present and wrong.
    UdpCsum,
    /// Valid UDP datagram to a guest port other than 9000.
    Port,
}

/// A checked UDP datagram to the guest on LISTEN_PORT.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Datagram {
    pub src_mac: [u8; 6],
    pub sport: u16,
    pub off: usize,
    pub len: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Accept(Datagram),
    Drop(Drop),
    /// ARP request or reply; handled by the caller, not counted.
    Arp,
}

/// UDP checksum over the IPv4 pseudo-header + datagram. Returns the raw
/// one's-complement result (0 means valid).
pub fn udp_csum(src: [u8; 4], dst: [u8; 4], udp: &[u8]) -> u16 {
    let mut buf = [0u8; 12 + NET_FRAME_MAX];
    if udp.len() > NET_FRAME_MAX {
        return 0xffff;
    }
    buf[0..4].copy_from_slice(&src);
    buf[4..8].copy_from_slice(&dst);
    buf[9] = 17;
    buf[10..12].copy_from_slice(&(udp.len() as u16).to_be_bytes());
    buf[12..12 + udp.len()].copy_from_slice(udp);
    virtio::inet_checksum(&buf[..12 + udp.len()])
}

/// Classify one received Ethernet frame of len bytes.
/// len is clamped by the caller to frame.len().
pub fn classify(frame: &[u8], len: usize) -> Verdict {
    if len > frame.len() || len > NET_FRAME_MAX {
        return Verdict::Drop(Drop::Len);
    }
    let f = &frame[..len];
    if len < 14 {
        return Verdict::Drop(Drop::Len);
    }
    if f[12] == 0x08 && f[13] == 0x06 {
        return Verdict::Arp;
    }
    if f[12] != 0x08 || f[13] != 0x00 {
        return Verdict::Drop(Drop::Other);
    }
    if len < 14 + 20 {
        return Verdict::Drop(Drop::Len);
    }
    if f[14] >> 4 != 4 {
        return Verdict::Drop(Drop::Other);
    }
    let ihl = (f[14] & 0x0f) as usize * 4;
    if ihl < 20 || 14 + ihl > len {
        return Verdict::Drop(Drop::Len);
    }
    let ip_total = be16(f, 16) as usize;
    if ip_total < ihl + 8 || 14 + ip_total > len {
        return Verdict::Drop(Drop::Len);
    }
    if virtio::inet_checksum(&f[14..14 + ihl]) != 0 {
        return Verdict::Drop(Drop::IpCsum);
    }
    if be16(f, 20) & 0x3fff != 0 {
        return Verdict::Drop(Drop::Frag);
    }
    if f[23] != 17 {
        return Verdict::Drop(Drop::Other);
    }
    if f[30..34] != GUEST_IP {
        return Verdict::Drop(Drop::Other);
    }
    let u = 14 + ihl;
    let udp_len = be16(f, u + 4) as usize;
    if udp_len < 8 || udp_len != ip_total - ihl {
        return Verdict::Drop(Drop::Len);
    }
    // u + udp_len == 14 + ip_total <= len, so the datagram is inside the frame.
    let mut src_ip = [0u8; 4];
    src_ip.copy_from_slice(&f[26..30]);
    let csum = be16(f, u + 6);
    if csum != 0 && udp_csum(src_ip, GUEST_IP, &f[u..u + udp_len]) != 0 {
        return Verdict::Drop(Drop::UdpCsum);
    }
    let dport = be16(f, u + 2);
    if dport != LISTEN_PORT {
        return Verdict::Drop(Drop::Port);
    }
    let plen = udp_len - 8;
    if plen > PAYLOAD_MAX {
        return Verdict::Drop(Drop::Len);
    }
    let mut src_mac = [0u8; 6];
    src_mac.copy_from_slice(&f[6..12]);
    Verdict::Accept(Datagram {
        src_mac,
        sport: be16(f, u),
        off: u + 8,
        len: plen,
    })
}

/// Answer who-has 10.0.2.15 so SLIRP can deliver to us. Returns frame length.
fn arp_reply(frame: &[u8], len: usize, mac: &[u8; 6], out: &mut [u8; NET_FRAME_MAX]) -> usize {
    if len < 42 || len > frame.len() || frame[12] != 0x08 || frame[13] != 0x06 {
        return 0;
    }
    if be16(frame, 20) != 1 || frame[38..42] != GUEST_IP {
        return 0;
    }
    out.fill(0);
    out[0..6].copy_from_slice(&frame[22..28]);
    out[6..12].copy_from_slice(mac);
    out[12] = 0x08;
    out[13] = 0x06;
    out[14..20].copy_from_slice(&frame[14..20]);
    out[21] = 2;
    out[22..28].copy_from_slice(mac);
    out[28..32].copy_from_slice(&GUEST_IP);
    out[32..38].copy_from_slice(&frame[22..28]);
    out[38..42].copy_from_slice(&frame[28..32]);
    42
}

/// Drop counters by reason.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Counts {
    pub accepted: u32,
    pub port: u32,
    pub len: u32,
    pub csum: u32,
    pub frag: u32,
    pub other: u32,
    pub bytes: u32,
}

/// Count one verdict. Returns the accepted datagram, if any.
pub fn tally(v: Verdict, c: &mut Counts) -> Option<Datagram> {
    match v {
        Verdict::Accept(d) => {
            c.accepted += 1;
            c.bytes += d.len as u32;
            Some(d)
        }
        Verdict::Arp => None,
        Verdict::Drop(Drop::Port) => {
            c.port += 1;
            None
        }
        Verdict::Drop(Drop::Len) => {
            c.len += 1;
            None
        }
        Verdict::Drop(Drop::IpCsum) | Verdict::Drop(Drop::UdpCsum) => {
            c.csum += 1;
            None
        }
        Verdict::Drop(Drop::Frag) => {
            c.frag += 1;
            None
        }
        Verdict::Drop(Drop::Other) => {
            c.other += 1;
            None
        }
    }
}

/// Serial proof (ADR-121 T2). Prints net: udp-in-listen port=9000 closed=9001
/// as the cue the host waits for, accepts datagrams on 9000 until a payload
/// that is exactly end, then prints the counts and net: udp-in-ok.
#[cfg_attr(test, allow(dead_code))]
pub fn observe_probe() -> bool {
    let Some(mac) = virtio::guest_mac() else {
        uart::write_str_raw("net: udp-in-fail reason=no-nic\n");
        return false;
    };
    {
        let mut w = uart::raw();
        let _ = writeln!(w, "net: udp-in-listen port={} closed={}", LISTEN_PORT, CLOSED_PORT);
    }
    let mut freq: u64;
    unsafe {
        core::arch::asm!("mrs {f}, cntfrq_el0", f = out(reg) freq);
    }
    if freq == 0 {
        freq = 62_500_000;
    }
    let deadline = crate::timer::cntpct().saturating_add(freq.saturating_mul(DEADLINE_MS) / 1000);
    let mut c = Counts::default();
    let mut frame = [0u8; NET_FRAME_MAX];
    let mut out = [0u8; NET_FRAME_MAX];
    let mut ended = false;
    while !ended && crate::timer::cntpct() < deadline {
        let Some(n) = virtio::net_raw_rx(&mut frame, 200) else {
            continue;
        };
        let n = n.min(NET_FRAME_MAX);
        let a = arp_reply(&frame, n, &mac, &mut out);
        if a != 0 {
            let _ = virtio::net_raw_tx(&out[..a]);
            continue;
        }
        if let Some(d) = tally(classify(&frame, n), &mut c) {
            if d.len == END.len() && &frame[d.off..d.off + d.len] == END {
                ended = true;
            }
        }
    }
    let mut w = uart::raw();
    let _ = writeln!(
        w,
        "net: udp-in-counts accepted={} bytes={} drop-port={} drop-len={} drop-csum={} drop-frag={} drop-other={} end={}",
        c.accepted, c.bytes, c.port, c.len, c.csum, c.frag, c.other,
        if ended { "yes" } else { "no" }
    );
    if !ended {
        let _ = writeln!(w, "net: udp-in-fail reason=timeout");
        return false;
    }
    let _ = writeln!(
        w,
        "net: udp-in-ok port={} accepted={} drop-port={}",
        LISTEN_PORT, c.accepted, c.port
    );
    true
}


// ---------------------------------------------------------------------------
// ADR-121 T3: receive-only EL0 path. Reuses classify() and tally() above.

/// Drop counters shared by the EL0 receive path (T3).
static EL0_COUNTS: spin::Mutex<Counts> = spin::Mutex::new(Counts {
    accepted: 0,
    port: 0,
    len: 0,
    csum: 0,
    frag: 0,
    other: 0,
    bytes: 0,
});

/// Binding of the current app run: 0 = none, otherwise the handle.
static BOUND: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// Handle returned by a successful bind (one binding, so always 1).
pub const BIND_HANDLE: u64 = 1;

pub const UDP_BIND_BAD_PORT: u64 = u64::MAX;
pub const UDP_BIND_ALREADY: u64 = u64::MAX - 1;
pub const UDP_RECV_BAD_HANDLE: u64 = u64::MAX - 2;
pub const UDP_RECV_BAD_PTR: u64 = u64::MAX - 3;
pub const UDP_RECV_BAD_LEN: u64 = u64::MAX - 4;
pub const UDP_RECV_BAD_TIMEOUT: u64 = u64::MAX - 5;
pub const UDP_RECV_TOO_LONG: u64 = u64::MAX - 6;
pub const UDP_RECV_EMPTY: u64 = u64::MAX - 7;
pub const RECV_TIMEOUT_MAX_MS: u64 = 1000;

/// Close the binding. Called at the start of every app run and from
/// kill_app, so exit, kill and crash all release it.
pub fn release_binding() {
    BOUND.store(0, core::sync::atomic::Ordering::SeqCst);
}

/// net_udp_bind(port).
pub fn el0_bind(port: u64) -> u64 {
    use core::sync::atomic::Ordering::SeqCst;
    if port != LISTEN_PORT as u64 {
        return UDP_BIND_BAD_PORT;
    }
    if BOUND.load(SeqCst) != 0 {
        return UDP_BIND_ALREADY;
    }
    BOUND.store(BIND_HANDLE, SeqCst);
    // Post the RX buffer now, so datagrams that arrive before the first
    // recv are kept.
    virtio::net_raw_rx_arm();
    BIND_HANDLE
}

fn cntfrq() -> u64 {
    let f: u64;
    unsafe {
        core::arch::asm!("mrs {f}, cntfrq_el0", f = out(reg) f);
    }
    if f == 0 {
        62_500_000
    } else {
        f
    }
}

/// Result of one receive attempt.
pub enum Rx {
    /// Payload length copied to the caller.
    Data(usize),
    Timeout,
    TooLong,
    Empty,
}

/// Wait up to timeout_ms for one accepted datagram on port 9000 and copy
/// its payload into out[..len]. Uses the T2 classifier.
pub fn el0_recv(len: usize, timeout_ms: u64, out: &mut [u8; PAYLOAD_MAX]) -> Rx {
    let mac = virtio::guest_mac();
    let freq = cntfrq();
    let start = crate::timer::cntpct();
    let span = freq.saturating_mul(timeout_ms) / 1000;
    let deadline = start.saturating_add(span);
    let mut frame = [0u8; NET_FRAME_MAX];
    let mut reply = [0u8; NET_FRAME_MAX];
    loop {
        let now = crate::timer::cntpct();
        if now >= deadline {
            return Rx::Timeout;
        }
        let left_ms = ((deadline - now).saturating_mul(1000) / freq).max(1);
        let Some(n) = virtio::net_raw_rx(&mut frame, left_ms.min(50)) else {
            continue;
        };
        let n = n.min(NET_FRAME_MAX);
        virtio::net_raw_rx_arm();
        if let Some(m) = mac {
            let a = arp_reply(&frame, n, &m, &mut reply);
            if a != 0 {
                let _ = virtio::net_raw_tx(&reply[..a]);
                continue;
            }
        }
        let mut c = EL0_COUNTS.lock();
        let v = classify(&frame, n);
        let oversized = v == Verdict::Drop(Drop::Len) && oversized_udp_to_listener(&frame, n);
        let d = tally(v, &mut c);
        drop(c);
        if oversized && len == PAYLOAD_MAX {
            // ADR-121 T1: a payload over 214 B is rejected and counted. The
            // frame reached the guest, so tell the EL0 app (-7) instead of
            // dropping it silently.
            return Rx::TooLong;
        }
        let Some(d) = d else {
            continue;
        };
        if d.len == 0 {
            return Rx::Empty;
        }
        if d.len > len {
            return Rx::TooLong;
        }
        out[..d.len].copy_from_slice(&frame[d.off..d.off + d.len]);
        return Rx::Data(d.len);
    }
}

/// EL0 receive counters snapshot (accepted, drop-port).
pub fn el0_counts() -> Counts {
    *EL0_COUNTS.lock()
}

/// True if the frame is a well-formed, unfragmented IPv4 UDP datagram to the
/// listener port whose UDP payload exceeds PAYLOAD_MAX (214 B). Header checks
/// mirror classify() up to the length test.
fn oversized_udp_to_listener(frame: &[u8], len: usize) -> bool {
    if len > frame.len() || len < 14 + 20 + 8 {
        return false;
    }
    let f = &frame[..len];
    if f[12] != 0x08 || f[13] != 0x00 || f[14] >> 4 != 4 {
        return false;
    }
    let ihl = (f[14] & 0x0f) as usize * 4;
    if ihl < 20 || 14 + ihl + 8 > len {
        return false;
    }
    let ip_total = be16(f, 16) as usize;
    if ip_total < ihl + 8 || 14 + ip_total > len {
        return false;
    }
    if virtio::inet_checksum(&f[14..14 + ihl]) != 0 {
        return false;
    }
    if be16(f, 20) & 0x3fff != 0 || f[23] != 17 || f[30..34] != GUEST_IP {
        return false;
    }
    let u = 14 + ihl;
    let udp_len = be16(f, u + 4) as usize;
    if udp_len < 8 || udp_len != ip_total - ihl {
        return false;
    }
    be16(f, u + 2) == LISTEN_PORT && udp_len - 8 > PAYLOAD_MAX
}

/// Check the handle for recv.
pub fn el0_handle_ok(h: u64) -> bool {
    let b = BOUND.load(core::sync::atomic::Ordering::SeqCst);
    b != 0 && h == b
}

#[cfg(test)]
pub fn sample_udp(dport: u16, payload: &[u8]) -> ([u8; NET_FRAME_MAX], usize) {
    let mut f = [0u8; NET_FRAME_MAX];
    let udp_len = 8 + payload.len();
    let ip_total = 20 + udp_len;
    let n = 14 + ip_total;
    assert!(n <= NET_FRAME_MAX);
    f[0..6].copy_from_slice(&[0x52, 0x54, 0, 0x12, 0x34, 0x56]);
    f[6..12].copy_from_slice(&[0x52, 0x55, 10, 0, 2, 2]);
    f[12] = 0x08;
    f[14] = 0x45;
    f[16..18].copy_from_slice(&(ip_total as u16).to_be_bytes());
    f[22] = 64;
    f[23] = 17;
    f[26..30].copy_from_slice(&[10, 0, 2, 2]);
    f[30..34].copy_from_slice(&GUEST_IP);
    let c = virtio::inet_checksum(&f[14..34]);
    f[24..26].copy_from_slice(&c.to_be_bytes());
    let u = 34;
    f[u..u + 2].copy_from_slice(&40000u16.to_be_bytes());
    f[u + 2..u + 4].copy_from_slice(&dport.to_be_bytes());
    f[u + 4..u + 6].copy_from_slice(&(udp_len as u16).to_be_bytes());
    f[u + 8..u + 8 + payload.len()].copy_from_slice(payload);
    let c = udp_csum([10, 0, 2, 2], GUEST_IP, &f[u..u + udp_len]);
    let c = if c == 0 { 0xffff } else { c };
    f[u + 6..u + 8].copy_from_slice(&c.to_be_bytes());
    (f, n)
}

#[cfg(test)]
fn fix_ip_csum(f: &mut [u8; NET_FRAME_MAX]) {
    f[24] = 0;
    f[25] = 0;
    let c = virtio::inet_checksum(&f[14..34]);
    f[24..26].copy_from_slice(&c.to_be_bytes());
}

#[cfg(test)]
#[test_case]
fn udpin_accepts_port_9000_and_drops_other_ports() {
    let (f, n) = sample_udp(LISTEN_PORT, b"seq=1 id=1 value=1");
    match classify(&f, n) {
        Verdict::Accept(d) => {
            assert_eq!(d.sport, 40000);
            assert_eq!(d.len, 18);
            assert_eq!(&f[d.off..d.off + d.len], b"seq=1 id=1 value=1");
        }
        other => panic!("port 9000 must be accepted, got {:?}", other),
    }
    for p in [CLOSED_PORT, 0, 9002, 8080, 53] {
        let (g, m) = sample_udp(p, b"x");
        assert_eq!(classify(&g, m), Verdict::Drop(Drop::Port), "port {}", p);
    }
}

#[cfg(test)]
#[test_case]
fn udpin_max_payload_and_empty_payload() {
    let big = [0x5au8; PAYLOAD_MAX];
    let (f, n) = sample_udp(LISTEN_PORT, &big);
    // A 214 B payload is a 256 B frame (14 + 20 + 8 + 214), whatever the RX buffer size.
    assert_eq!(n, 14 + 20 + 8 + PAYLOAD_MAX);
    match classify(&f, n) {
        Verdict::Accept(d) => assert_eq!(d.len, PAYLOAD_MAX),
        other => panic!("214 B payload must be accepted, got {:?}", other),
    }
    let (g, m) = sample_udp(LISTEN_PORT, b"");
    match classify(&g, m) {
        Verdict::Accept(d) => assert_eq!(d.len, 0),
        other => panic!("empty payload is a valid datagram here, got {:?}", other),
    }
}

#[cfg(test)]
#[test_case]
fn udpin_drops_bad_lengths_without_panic() {
    let (f, n) = sample_udp(LISTEN_PORT, b"abc");
    // Every truncated length is a drop, never a panic.
    for cut in 0..n {
        assert!(matches!(classify(&f, cut), Verdict::Drop(_)), "cut {}", cut);
    }
    // len larger than the buffer is refused.
    assert_eq!(classify(&f, NET_FRAME_MAX + 1), Verdict::Drop(Drop::Len));
    // IPv4 total length larger than the received frame.
    let mut g = f;
    g[16..18].copy_from_slice(&((n - 14 + 1) as u16).to_be_bytes());
    fix_ip_csum(&mut g);
    assert_eq!(classify(&g, n), Verdict::Drop(Drop::Len));
    // UDP length disagrees with the IPv4 length.
    let mut h = f;
    h[38..40].copy_from_slice(&7u16.to_be_bytes());
    assert_eq!(classify(&h, n), Verdict::Drop(Drop::Len));
    let mut k = f;
    k[38..40].copy_from_slice(&12u16.to_be_bytes());
    assert_eq!(classify(&k, n), Verdict::Drop(Drop::Len));
    // IHL below 5, and IHL beyond the frame.
    let mut i = f;
    i[14] = 0x44;
    assert_eq!(classify(&i, n), Verdict::Drop(Drop::Len));
    let mut j = f;
    j[14] = 0x4f;
    assert_eq!(classify(&j, n), Verdict::Drop(Drop::Len));
}

#[cfg(test)]
#[test_case]
fn udpin_drops_bad_checksums_fragments_and_accepts_zero_udp_checksum() {
    let (f, n) = sample_udp(LISTEN_PORT, b"abc");
    let mut g = f;
    g[24] ^= 0xff; // IPv4 header checksum
    assert_eq!(classify(&g, n), Verdict::Drop(Drop::IpCsum));
    let mut h = f;
    h[42] ^= 0xff; // payload byte: UDP checksum now wrong
    assert_eq!(classify(&h, n), Verdict::Drop(Drop::UdpCsum));
    let mut z = h;
    z[40] = 0;
    z[41] = 0; // zero UDP checksum: not computed, accepted
    assert!(matches!(classify(&z, n), Verdict::Accept(_)));
    let mut m = f;
    m[20] = 0x20; // MF
    fix_ip_csum(&mut m);
    assert_eq!(classify(&m, n), Verdict::Drop(Drop::Frag));
    let mut o = f;
    o[21] = 1; // fragment offset
    fix_ip_csum(&mut o);
    assert_eq!(classify(&o, n), Verdict::Drop(Drop::Frag));
}

#[cfg(test)]
#[test_case]
fn udpin_other_traffic_and_counts_by_reason() {
    let (f, n) = sample_udp(LISTEN_PORT, b"abc");
    let mut t = f;
    t[23] = 6; // TCP
    fix_ip_csum(&mut t);
    assert_eq!(classify(&t, n), Verdict::Drop(Drop::Other));
    let mut d = f;
    d[33] = 99; // not the guest address
    fix_ip_csum(&mut d);
    assert_eq!(classify(&d, n), Verdict::Drop(Drop::Other));
    let mut a = f;
    a[13] = 0x06; // ARP
    assert_eq!(classify(&a, n), Verdict::Arp);

    let mut c = Counts::default();
    let (p, pn) = sample_udp(CLOSED_PORT, b"zz");
    for (fr, ln) in [(&f, n), (&f, n), (&p, pn), (&t, n), (&a, n), (&f, 10)] {
        tally(classify(fr, ln), &mut c);
    }
    assert_eq!(
        c,
        Counts { accepted: 2, port: 1, len: 1, csum: 0, frag: 0, other: 1, bytes: 6 }
    );
}
