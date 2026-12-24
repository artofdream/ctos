//! Freestanding EL0 sample for the ADR-121 T3 receive-only UDP calls.
//!
//! Binds guest port 9000 with net_udp_bind, runs the negatives, then
//! receives datagrams the host sends through QEMU hostfwd=udp: on loopback
//! with net_udp_recv, checks the payload bytes, and prints
//! "libctos: udp-in-ok ...". Built twice: the normal sample, and with
//! --cfg udpin_crash a variant that binds and then crashes (BRK), to show
//! the binding is released when an app crashes.
//! Not BSD sockets. No send call. Not "has networking".

#![no_std]
#![no_main]

use core::arch::global_asm;
use libctos::{
    exit, net_udp_bind, net_udp_recv, uart_write, yield_now, UDP_RECV_BAD_HANDLE,
    UDP_RECV_BAD_LEN, UDP_RECV_BAD_PTR, UDP_RECV_BAD_TIMEOUT, UDP_RECV_EMPTY, UDP_RECV_TOO_LONG,
};

global_asm!(include_str!("../../../libctos/src/crt0.S"));

const P1: &[u8] = b"seq=1 id=1 value=11";
const P2: &[u8] = b"seq=2 id=00000002 value=-7";

struct Out {
    buf: [u8; 200],
    n: usize,
}

impl Out {
    fn s(&mut self, b: &[u8]) {
        for &c in b {
            if self.n < self.buf.len() {
                self.buf[self.n] = c;
                self.n += 1;
            }
        }
    }
    fn d(&mut self, v: u64) {
        let mut tmp = [0u8; 20];
        let mut i = 0;
        let mut x = v;
        loop {
            tmp[i] = b'0' + (x % 10) as u8;
            x /= 10;
            i += 1;
            if x == 0 {
                break;
            }
        }
        while i > 0 {
            i -= 1;
            let c = tmp[i];
            self.s(&[c]);
        }
    }
    fn err(&mut self, v: u64) {
        // Named errors are small negative-looking codes near u64::MAX.
        if v > u64::MAX - 16 {
            self.s(b"-");
            self.d(u64::MAX - v + 1);
        } else {
            self.d(v);
        }
    }
    fn flush(&self) {
        let _ = uart_write(&self.buf[..self.n]);
    }
}

fn fail(why: &[u8]) -> u64 {
    let _ = uart_write(b"libctos: udp-in-fail ");
    let _ = uart_write(why);
    let _ = uart_write(b"\n");
    1
}

#[no_mangle]
pub extern "C" fn main() -> u64 {
    yield_now();

    {
        // Other port refused, named error.
        let other = net_udp_bind(9001);
        // Bind the one allowed port.
        let h = net_udp_bind(9000);
        // Second bind in the same run refused.
        let again = net_udp_bind(9000);
        let mut o = Out { buf: [0; 200], n: 0 };
        o.s(b"libctos: udp-in-bind other=");
        o.err(other);
        o.s(b" h=");
        o.err(h);
        o.s(b" again=");
        o.err(again);
        o.s(b"\n");
        o.flush();
        if h == 0 || h > 0x7fff_ffff || h >= u64::MAX - 16 {
            return fail(b"bind");
        }

        let mut buf = [0u8; 256];
        let bad_handle = net_udp_recv(h + 1, &mut buf, 214, 100);
        let zero_handle = net_udp_recv(0, &mut buf, 214, 100);
        let bad_ptr = unsafe { libctos::net_udp_recv_raw(h, 0x4008_0000, 16, 100) };
        let bad_ptr2 = unsafe { libctos::net_udp_recv_raw(h, buf.as_mut_ptr() as u64, 0, 100) };
        let long_len = net_udp_recv(h, &mut buf, 215, 100);
        let long_timeout = net_udp_recv(h, &mut buf, 214, 1001);
        let mut o = Out { buf: [0; 200], n: 0 };
        o.s(b"libctos: udp-in-neg handle=");
        o.err(bad_handle);
        o.s(b" handle0=");
        o.err(zero_handle);
        o.s(b"\n");
        o.flush();
        let mut o = Out { buf: [0; 200], n: 0 };
        o.s(b"libctos: udp-in-neg2 ptr=");
        o.err(bad_ptr);
        o.s(b" len0=");
        o.err(bad_ptr2);
        o.s(b" len215=");
        o.err(long_len);
        o.s(b" timeout1001=");
        o.err(long_timeout);
        o.s(b"\n");
        o.flush();
        if bad_handle != UDP_RECV_BAD_HANDLE
            || zero_handle != UDP_RECV_BAD_HANDLE
            || bad_ptr != UDP_RECV_BAD_PTR
            || bad_ptr2 != UDP_RECV_BAD_LEN
            || long_len != UDP_RECV_BAD_LEN
            || long_timeout != UDP_RECV_BAD_TIMEOUT
        {
            return fail(b"negatives");
        }

        // Timeout with no datagram: 0.
        let t0 = net_udp_recv(h, &mut buf, 214, 300);
        let mut o = Out { buf: [0; 200], n: 0 };
        o.s(b"libctos: udp-in-timeout ret=");
        o.d(t0);
        o.s(b"\n");
        o.flush();
        if t0 != 0 {
            return fail(b"timeout");
        }

        // Tell the host it may send now.
        let _ = uart_write(b"libctos: udp-in-ready\n");

        // Datagram 1.
        let n1 = recv_wait(h, &mut buf);
        let ok1 = n1 == P1.len() as u64 && &buf[..P1.len()] == P1;
        // Datagram 2 into a buffer of exactly its length.
        let n2 = recv_wait(h, &mut buf);
        let ok2 = n2 == P2.len() as u64 && &buf[..P2.len()] == P2;
        // Datagram 3 is longer than len=4: too-long error, not truncated.
        let n3 = recv_long(h, &mut buf);
        // Empty datagram: named error, not the 0 of a timeout.
        let n4 = recv_wait(h, &mut buf);
        // Datagram 4: 214 B payload, the maximum.
        let n5 = recv_wait(h, &mut buf);
        let mut ok5 = n5 == 214;
        if ok5 {
            let mut i = 0;
            while i < 214 {
                if buf[i] != b'A' + (i % 26) as u8 {
                    ok5 = false;
                }
                i += 1;
            }
        }
        // Then nothing more: timeout 0.
        let n6 = net_udp_recv(h, &mut buf, 214, 300);

        let mut o = Out { buf: [0; 200], n: 0 };
        o.s(b"libctos: udp-in-rx n1=");
        o.d(n1);
        o.s(b" n2=");
        o.d(n2);
        o.s(b" long=");
        o.err(n3);
        o.s(b" empty=");
        o.err(n4);
        o.s(b" max=");
        o.d(n5);
        o.s(b" tail=");
        o.d(n6);
        o.s(b"\n");
        o.flush();
        if !(ok1 && ok2 && n3 == UDP_RECV_TOO_LONG && n4 == UDP_RECV_EMPTY && ok5 && n6 == 0) {
            return fail(b"rx");
        }
        let mut o = Out { buf: [0; 200], n: 0 };
        o.s(b"libctos: udp-in-p1 ");
        o.s(P1);
        o.s(b"\n");
        o.flush();
        let mut o = Out { buf: [0; 200], n: 0 };
        o.s(b"libctos: udp-in-p2 ");
        o.s(P2);
        o.s(b"\n");
        o.flush();
        let mut o = Out { buf: [0; 200], n: 0 };
        o.s(b"libctos: udp-in-ok h=");
        o.d(h);
        o.s(b" bytes=");
        o.d(n1 + n2 + n5);
        o.s(b"\n");
        o.flush();
        0
    }
}

fn recv_wait(h: u64, buf: &mut [u8; 256]) -> u64 {
    // Up to ~10 s in 1 s steps: the host paces its datagrams.
    let mut tries = 0;
    loop {
        let n = net_udp_recv(h, buf, 214, 1000);
        if n != 0 || tries >= 10 {
            return n;
        }
        tries += 1;
    }
}

fn recv_long(h: u64, buf: &mut [u8; 256]) -> u64 {
    let mut tries = 0;
    loop {
        let n = net_udp_recv(h, buf, 4, 1000);
        if n != 0 || tries >= 10 {
            return n;
        }
        tries += 1;
    }
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    exit(1);
}
