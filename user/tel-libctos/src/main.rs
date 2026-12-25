//! ADR-121 T4: /telapp, the small telemetry collector (FAT16 EL0 app).
//!
//! Binds guest port 9000 with net_udp_bind (SVC 32), prints "tel: ready",
//! and receives the host's datagrams with net_udp_recv (SVC 33). It applies
//! the T1 grammar (docs/03-adr/ADR-121-t1-telemetry-spec.md) and, on the
//! "end" datagram or after IDLE_TIMEOUTS receive timeouts in a row (the idle
//! deadline), writes the stored samples in seq order plus the trailer
//! "ok=<n> rejected=<r> dup=<d> lost=<l>" to /teltmp, fs_sync, then
//! fs_rename to /telout (the /workapp safe write sequence, ADR-114 R2d).
//! After "end" it prints "tel: ok ok=.. rejected=.. dup=.. lost=.. ticks=<t>";
//! when the idle deadline ended the run it prints the same with "tel: idle".
//! A failed write prints "tel: fail reason=io" and exits 1.
//!
//! Stored samples are appended as 16-byte records to the FAT16 scratch file
//! /telstg, because 999 samples do not fit the 3 mapped pages of the R4b
//! cap. The scratch file is removed at the start and at the end of a run.
//! A presence bitmap indexed by seq decides duplicates without rescanning
//! /telstg, and the output reads /telstg once per bucket of 144 seqs
//! (store.rs), so the work grows linearly with the sample count.
//! No heap. Not POSIX. Not "has networking", not "has sockets". A virtual
//! SError keeps the existing kernel fail-closed path.

#![no_std]
#![no_main]

use core::arch::global_asm;
use libctos::{
    exit, fs_close, fs_create, fs_open, fs_read, fs_rename, fs_sync, fs_unlink, fs_write,
    net_udp_bind, net_udp_recv, uart_write, yield_now, FS_RENAME_OK, FS_SYNC_OK, FS_UNLINK_MISSING,
    FS_UNLINK_OK, UDP_RECV_EMPTY, UDP_RECV_TOO_LONG,
};

global_asm!(include_str!("../../../libctos/src/crt0.S"));

mod store;
use store::{encode, mark, place, rec_seq, seen, BITS, BUCKET, REC, SEQ_MAX};

const TMP_PATH: &[u8] = b"/teltmp";
const OUT_PATH: &[u8] = b"/telout";
const STORE_PATH: &[u8] = b"/telstg";

const PAYLOAD_MAX: usize = 214;
/// One receive call waits at most this long.
const RECV_TIMEOUT_MS: u64 = 1000;
/// Idle deadline: this many receive timeouts in a row end the run.
const IDLE_TIMEOUTS: u32 = 3;
const IO_MAX: usize = 512;
const OUT_BUF: usize = 256;

fn cntpct() -> u64 {
    let t: u64;
    unsafe {
        core::arch::asm!("mrs {t}, cntpct_el0", t = out(reg) t);
    }
    t
}

fn all_digits(b: &[u8], max: usize) -> bool {
    !b.is_empty() && b.len() <= max && b.iter().all(|&c| c.is_ascii_digit())
}

/// seq: 1..3 digits, no leading zero, 1..=999.
fn parse_seq(b: &[u8]) -> Option<usize> {
    if !all_digits(b, 3) || b[0] == b'0' {
        return None;
    }
    let mut n = 0usize;
    for &d in b {
        n = n * 10 + (d - b'0') as usize;
    }
    if n < 1 || n > SEQ_MAX {
        None
    } else {
        Some(n)
    }
}

/// value: optional '-', 1..=10 digits, in i32 range.
fn parse_value(b: &[u8]) -> Option<i32> {
    let (neg, d) = match b.first() {
        Some(&b'-') => (true, &b[1..]),
        _ => (false, b),
    };
    if !all_digits(d, 10) {
        return None;
    }
    let mut n: i64 = 0;
    for &c in d {
        n = n * 10 + (c - b'0') as i64;
    }
    if neg {
        n = -n;
    }
    if n < i32::MIN as i64 || n > i32::MAX as i64 {
        None
    } else {
        Some(n as i32)
    }
}

/// Valid sample: "seq=" seq " id=" id " value=" value, exactly two single
/// spaces. Returns (seq, id, value).
fn parse_sample(p: &[u8]) -> Option<(usize, &[u8], i32)> {
    let mut sp = [0usize; 2];
    let mut ns = 0;
    for (i, &c) in p.iter().enumerate() {
        if c == b' ' {
            if ns == 2 {
                return None;
            }
            sp[ns] = i;
            ns += 1;
        }
    }
    if ns != 2 {
        return None;
    }
    let f0 = &p[..sp[0]];
    let f1 = &p[sp[0] + 1..sp[1]];
    let f2 = &p[sp[1] + 1..];
    if !f0.starts_with(b"seq=") || !f1.starts_with(b"id=") || !f2.starts_with(b"value=") {
        return None;
    }
    let seq = parse_seq(&f0[4..])?;
    let id = &f1[3..];
    if !all_digits(id, 8) {
        return None;
    }
    let v = parse_value(&f2[6..])?;
    Some((seq, id, v))
}

fn unlink_ok(p: &[u8]) -> bool {
    let u = fs_unlink(p);
    u == FS_UNLINK_OK || u == FS_UNLINK_MISSING
}

/// Batched append buffer: STAGE records per SYS_FS_WRITE instead of one
/// write per sample.
const STAGE: usize = 8;

fn stage_flush(fd: u64, stage: &[u8; STAGE * REC], sn: &mut usize) -> bool {
    if *sn == 0 {
        return true;
    }
    let ok = fs_write(fd, &stage[..*sn]) == *sn as u64;
    *sn = 0;
    ok
}

/// Buffered writer for /teltmp.
struct Out {
    fd: u64,
    buf: [u8; OUT_BUF],
    len: usize,
    bad: bool,
}

impl Out {
    fn put(&mut self, bytes: &[u8]) {
        let mut i = 0usize;
        while i < bytes.len() {
            if self.len == OUT_BUF {
                self.flush();
            }
            let n = core::cmp::min(OUT_BUF - self.len, bytes.len() - i);
            self.buf[self.len..self.len + n].copy_from_slice(&bytes[i..i + n]);
            self.len += n;
            i += n;
        }
    }
    fn flush(&mut self) {
        if self.len == 0 {
            return;
        }
        if fs_write(self.fd, &self.buf[..self.len]) != self.len as u64 {
            self.bad = true;
        }
        self.len = 0;
    }
    fn d(&mut self, mut v: u64) {
        let mut t = [0u8; 20];
        let mut i = t.len();
        loop {
            i -= 1;
            t[i] = b'0' + (v % 10) as u8;
            v /= 10;
            if v == 0 {
                break;
            }
        }
        self.put(&t[i..]);
    }
}

fn fail(reason: &[u8]) -> u64 {
    let _ = uart_write(b"tel: fail reason=");
    let _ = uart_write(reason);
    let _ = uart_write(b"\n");
    1
}

/// Split complete records out of the pending bytes and place those in the
/// bucket lo..lo+BUCKET into the table.
fn take_records(pend: &mut [u8; REC], pn: &mut usize, chunk: &[u8], table: &mut [u8; BUCKET * REC], lo: usize) {
    for &b in chunk {
        pend[*pn] = b;
        *pn += 1;
        if *pn == REC {
            *pn = 0;
            place(table, lo, pend);
        }
    }
}

/// Write one stored record as a "seq=.. id=.. value=..\n" line.
fn emit_rec(r: &[u8], out: &mut Out) {
    let idl = (r[2] as usize).min(8);
    out.put(b"seq=");
    out.d(rec_seq(r) as u64);
    out.put(b" id=");
    out.put(&r[3..3 + idl]);
    out.put(b" value=");
    let v = i32::from_le_bytes([r[11], r[12], r[13], r[14]]);
    if v < 0 {
        out.put(b"-");
    }
    out.d((v as i64).unsigned_abs());
    out.put(b"\n");
}

#[no_mangle]
pub extern "C" fn main() -> u64 {
    yield_now();
    let t0 = cntpct();

    let h = net_udp_bind(9000);
    if h != 1 {
        return fail(b"bind");
    }
    // Fresh scratch files; leftovers of an earlier run are never trusted.
    if !unlink_ok(STORE_PATH) || !unlink_ok(TMP_PATH) {
        return fail(b"io");
    }
    // The log stays open for the whole receive phase, so each append lands
    // at the end without reopening.
    let st = fs_create(STORE_PATH);
    if st == 0 || st == u64::MAX {
        return fail(b"io");
    }
    let mut bits = [0u8; BITS];
    let mut stage = [0u8; STAGE * REC];
    let mut sn = 0usize;

    let _ = uart_write(b"tel: ready\n");

    let mut rejected = 0u64;
    let mut dup = 0u64;
    let mut idle = false;
    let mut timeouts = 0u32;
    let mut buf = [0u8; 256];
    loop {
        let n = net_udp_recv(h, &mut buf, PAYLOAD_MAX, RECV_TIMEOUT_MS);
        if n == 0 {
            timeouts += 1;
            if timeouts >= IDLE_TIMEOUTS {
                idle = true;
                break;
            }
            continue;
        }
        timeouts = 0;
        if n == UDP_RECV_EMPTY || n == UDP_RECV_TOO_LONG {
            rejected += 1;
            continue;
        }
        if n > PAYLOAD_MAX as u64 {
            return fail(b"recv");
        }
        let p = &buf[..n as usize];
        if p == b"end" {
            break;
        }
        let Some((seq, id, v)) = parse_sample(p) else {
            rejected += 1;
            continue;
        };
        if seen(&bits, seq) {
            dup += 1;
        } else {
            stage[sn..sn + REC].copy_from_slice(&encode(seq, id, v));
            sn += REC;
            if sn == STAGE * REC && !stage_flush(st, &stage, &mut sn) {
                // ADR-121 T6: a refused append (full disk) must not leave the
                // scratch handle open after the app exits.
                let _ = fs_close(st);
                return fail(b"io");
            }
            mark(&mut bits, seq);
        }
    }

    if !stage_flush(st, &stage, &mut sn) {
        let _ = fs_close(st);
        return fail(b"io");
    }
    if fs_close(st) != 0 {
        return fail(b"io");
    }
    if !unlink_ok(TMP_PATH) {
        return fail(b"io");
    }
    let fout = fs_create(TMP_PATH);
    if fout == 0 {
        return fail(b"io");
    }
    let mut out = Out { fd: fout, buf: [0; OUT_BUF], len: 0, bad: false };
    let mut ok_n = 0u64;
    let mut highest = 0usize;
    // One pass over the log per bucket of BUCKET seqs; each pass places the
    // bucket's records in seq order in the table, then emits them.
    let mut table = [0u8; BUCKET * REC];
    let mut lo = 1usize;
    while lo <= SEQ_MAX {
        let fd = fs_open(STORE_PATH);
        if fd == 0 || fd == u64::MAX {
            out.bad = true;
            break;
        }
        table = [0u8; BUCKET * REC];
        let mut buf = [0u8; IO_MAX];
        let mut pend = [0u8; REC];
        let mut pn = 0usize;
        loop {
            let n = fs_read(fd, &mut buf);
            if n == u64::MAX {
                out.bad = true;
                break;
            }
            if n == 0 {
                break;
            }
            take_records(&mut pend, &mut pn, &buf[..n as usize], &mut table, lo);
        }
        let _ = fs_close(fd);
        if pn != 0 {
            out.bad = true;
        }
        if out.bad {
            break;
        }
        for k in 0..BUCKET {
            let seq = lo + k;
            if seq > SEQ_MAX {
                break;
            }
            let r = &table[k * REC..k * REC + REC];
            if rec_seq(r) == seq {
                emit_rec(r, &mut out);
                ok_n += 1;
                highest = seq;
            }
        }
        lo += BUCKET;
    }
    let lost = if ok_n == 0 { 0 } else { highest as u64 - ok_n };
    out.put(b"ok=");
    out.d(ok_n);
    out.put(b" rejected=");
    out.d(rejected);
    out.put(b" dup=");
    out.d(dup);
    out.put(b" lost=");
    out.d(lost);
    out.put(b"\n");
    out.flush();
    let synced = fs_sync(fout) == FS_SYNC_OK;
    let closed = fs_close(fout) == 0;
    if out.bad || !synced || !closed {
        let _ = fs_unlink(TMP_PATH);
        let _ = fs_unlink(STORE_PATH);
        return fail(b"io");
    }
    if fs_rename(TMP_PATH, OUT_PATH) != FS_RENAME_OK {
        let _ = fs_unlink(TMP_PATH);
        let _ = fs_unlink(STORE_PATH);
        return fail(b"io");
    }
    let _ = fs_unlink(STORE_PATH);
    let ticks = cntpct().wrapping_sub(t0);
    let mut m = Out { fd: u64::MAX, buf: [0; OUT_BUF], len: 0, bad: false };
    m.put(if idle { b"tel: idle ok=" } else { b"tel: ok ok=" });
    m.d(ok_n);
    m.put(b" rejected=");
    m.d(rejected);
    m.put(b" dup=");
    m.d(dup);
    m.put(b" lost=");
    m.d(lost);
    m.put(b" ticks=");
    m.d(ticks);
    m.put(b"\n");
    let _ = uart_write(&m.buf[..m.len]);
    0
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    exit(1);
}
