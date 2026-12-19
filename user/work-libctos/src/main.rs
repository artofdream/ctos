//! ADR-114 R2b: the first target workload app (record processing).
//!
//! Follows docs/03-adr/ADR-114-r1-record-spec.md exactly: reads FAT
//! `/workin`, keeps every valid `id,value` record (id 1-8 digits, copied
//! verbatim; value an `i32` with an optional `-`), rejects every other line,
//! and writes `id,canonical-value,crc16-ccitt-false-hex` lines plus the
//! `ok=<n> rejected=<n>` trailer. ADR-114 R2d: the result is written to the
//! temp file `/worktmp` (a stale one from an earlier run is removed first
//! with `fs_unlink`, R2a), made durable with `fs_sync`, and only then
//! renamed over `/workout` with `fs_rename`. So `/workout` is never opened
//! for writing: it is either the previous complete result or the new complete
//! one, never half written (the FAT rename is one sector write when
//! `/workout` is new and a short ordered sequence when it is replaced; not
//! crash-atomic, see ADR-114 R2d). A failed run leaves the previous
//! `/workout` untouched and removes its temp file. Whole-run failures print
//! `work: fail reason=<token>` and exit 1; success prints
//! `work: ok records=<ok> rejected=<rejected> ticks=<t>` and exits 0
//! (ADR-114 R2c). `ticks=<t>` is the CNTPCT_EL0 count over `run()`
//! (unlink + both passes + sync + rename + closes). Coarse QEMU TCG timing,
//! not a benchmark; no pass/fail threshold here.
//!
//! No heap, no statics: one 512-byte read buffer, one 512-byte write buffer,
//! one 20-byte line buffer and two counters, all on the EL0 stack (~1.5 KiB
//! peak inside the 4 KiB EL0 stack page).
//! Not POSIX.
//! A virtual SError taken during a run is not handled here: it keeps the
//! existing kernel fail-closed path (ADR-053 / ADR-112).
//! CRT `_start` lives in `libctos/src/crt0.S`.

#![no_std]
#![no_main]

use core::arch::global_asm;
use libctos::{
    exit, fs_close, fs_create, fs_open, fs_read, fs_rename, fs_sync, fs_unlink, fs_write, FS_OPEN_IO,
    uart_write, yield_now, FS_RENAME_OK, FS_SYNC_OK, FS_UNLINK_MISSING, FS_UNLINK_OK,
};

global_asm!(include_str!("../../../libctos/src/crt0.S"));

const IN_PATH: &[u8] = b"/workin";
const OUT_PATH: &[u8] = b"/workout";
/// ADR-114 R2d temp name. The thin-VFS grammar is flat 8.3 with no dot, so
/// `/workout.tmp` is not a legal path; this is the 7-char stand-in.
const TMP_PATH: &[u8] = b"/worktmp";
/// `vfs::FAT_FILE_MAX` (ADR-115): input and output must both fit (64 KiB).
const FILE_MAX: usize = 65_536;
/// `FS_IO_MAX` (ADR-115): one `fs_read` / `fs_write` moves at most 512 bytes.
const IO_MAX: usize = 512;
/// `UART_WRITE_MAX`: one `uart_write` moves at most 64 bytes.
const UART_MAX: usize = 64;
/// Longest valid line: 8 id digits + `,` + `-` + 10 value digits.
const LINE_MAX: usize = 20;
const ID_MAX: usize = 8;
const VALUE_DIGITS_MAX: usize = 10;

/// R1 whole-run failure tokens.
#[derive(Clone, Copy)]
enum Fail {
    InputMissing,
    InputEmpty,
    InputTooBig,
    OutputTooBig,
    Io,
}

impl Fail {
    fn marker(self) -> &'static [u8] {
        match self {
            Fail::InputMissing => b"work: fail reason=input_missing\n",
            Fail::InputEmpty => b"work: fail reason=input_empty\n",
            Fail::InputTooBig => b"work: fail reason=input_too_big\n",
            Fail::OutputTooBig => b"work: fail reason=output_too_big\n",
            Fail::Io => b"work: fail reason=io\n",
        }
    }
}

fn read_chunk(fd: u64, buf: &mut [u8]) -> Result<usize, Fail> {
    let n = fs_read(fd, buf);
    if n == u64::MAX || n > buf.len() as u64 {
        return Err(Fail::Io);
    }
    Ok(n as usize)
}

/// Pass 1: size of `/workin`, so `input_empty` / `input_too_big` are decided
/// before any output exists (same order as the R1 oracle).
fn input_len() -> Result<usize, Fail> {
    let fd = fs_open(IN_PATH);
    // ADR-114 R3b (user, 2026-12-16 13:05 CET): a read error while opening
    // /workin is `io`; only a truly missing /workin is `input_missing`.
    if fd == FS_OPEN_IO {
        return Err(Fail::Io);
    }
    if fd == 0 {
        return Err(Fail::InputMissing);
    }
    let mut buf = [0u8; IO_MAX];
    let mut total = 0usize;
    loop {
        let n = match read_chunk(fd, &mut buf) {
            Ok(n) => n,
            Err(e) => {
                let _ = fs_close(fd);
                return Err(e);
            }
        };
        if n == 0 {
            break;
        }
        total += n;
        if total > FILE_MAX {
            let _ = fs_close(fd);
            return Err(Fail::InputTooBig);
        }
    }
    if fs_close(fd) != 0 {
        return Err(Fail::Io);
    }
    if total == 0 {
        return Err(Fail::InputEmpty);
    }
    Ok(total)
}

/// Buffered `/workout` writer. Fails `output_too_big` before the total would
/// pass `FILE_MAX`, so a too-big run never gets its trailer (incomplete).
struct Out {
    fd: u64,
    buf: [u8; IO_MAX],
    len: usize,
    total: usize,
}

impl Out {
    fn put(&mut self, bytes: &[u8]) -> Result<(), Fail> {
        if self.total + bytes.len() > FILE_MAX {
            return Err(Fail::OutputTooBig);
        }
        self.total += bytes.len();
        for &b in bytes {
            if self.len == IO_MAX {
                self.flush()?;
            }
            self.buf[self.len] = b;
            self.len += 1;
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), Fail> {
        if self.len == 0 {
            return Ok(());
        }
        if fs_write(self.fd, &self.buf[..self.len]) != self.len as u64 {
            return Err(Fail::Io);
        }
        self.len = 0;
        Ok(())
    }
}

fn is_digit(c: u8) -> bool {
    c.is_ascii_digit()
}

/// Physical generic-timer count. Same register the kernel uses for
/// ADR-046 / `timer::cntpct`. Needs `CNTKCTL_EL1.EL0PCTEN` (set at
/// `timer::init`). Not CNTVCT. Not a syscall.
fn cntpct() -> u64 {
    let t: u64;
    unsafe {
        core::arch::asm!("mrs {t}, cntpct_el0", t = out(reg) t);
    }
    t
}

/// R1 record grammar. Returns the id bytes and the parsed value, or `None`
/// for a rejected line. `line` is at most `LINE_MAX` bytes.
fn parse(line: &[u8]) -> Option<(&[u8], i64)> {
    let mut comma = None;
    for (i, &c) in line.iter().enumerate() {
        if c == b',' {
            if comma.is_some() {
                return None;
            }
            comma = Some(i);
        }
    }
    let c = comma?;
    let id = &line[..c];
    let val = &line[c + 1..];
    if id.is_empty() || id.len() > ID_MAX || !id.iter().all(|&d| is_digit(d)) {
        return None;
    }
    let (neg, digits) = match val.first() {
        Some(&b'-') => (true, &val[1..]),
        _ => (false, val),
    };
    if digits.is_empty() || digits.len() > VALUE_DIGITS_MAX || !digits.iter().all(|&d| is_digit(d)) {
        return None;
    }
    let mut n: i64 = 0;
    for &d in digits {
        n = n * 10 + (d - b'0') as i64;
    }
    if neg {
        n = -n;
    }
    if n < i32::MIN as i64 || n > i32::MAX as i64 {
        return None;
    }
    Some((id, n))
}

/// Decimal, no leading zeros. Returns the used tail of `buf`.
fn dec(mut v: u64, buf: &mut [u8; 20]) -> &[u8] {
    let mut i = buf.len();
    loop {
        i -= 1;
        buf[i] = b'0' + (v % 10) as u8;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    &buf[i..]
}

/// CRC-16/CCITT-FALSE: poly 0x1021, init 0xFFFF, no reflection, xorout 0.
fn crc16(data: &[u8]) -> u16 {
    let mut crc: u16 = 0xFFFF;
    for &b in data {
        crc ^= (b as u16) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 { (crc << 1) ^ 0x1021 } else { crc << 1 };
        }
    }
    crc
}

fn hex4(v: u16) -> [u8; 4] {
    let h = |n: u16| -> u8 {
        let n = (n & 0xF) as u8;
        if n < 10 {
            b'0' + n
        } else {
            b'a' + n - 10
        }
    };
    [h(v >> 12), h(v >> 8), h(v >> 4), h(v)]
}

/// One valid record: `id,canonical-value,crc\n`.
fn emit(out: &mut Out, id: &[u8], n: i64) -> Result<(), Fail> {
    let mut body = [0u8; LINE_MAX];
    let mut len = 0usize;
    for &b in id {
        body[len] = b;
        len += 1;
    }
    body[len] = b',';
    len += 1;
    if n < 0 {
        body[len] = b'-';
        len += 1;
    }
    let mut tmp = [0u8; 20];
    for &b in dec(n.unsigned_abs(), &mut tmp) {
        body[len] = b;
        len += 1;
    }
    let body = &body[..len];
    out.put(body)?;
    out.put(b",")?;
    out.put(&hex4(crc16(body)))?;
    out.put(b"\n")
}

/// Pass 2: stream `/workin` → `/workout`. Returns `(ok, rejected)`.
fn process(fin: u64, out: &mut Out, want_len: usize) -> Result<(u64, u64), Fail> {
    let mut chunk = [0u8; IO_MAX];
    let mut line = [0u8; LINE_MAX];
    let mut line_len = 0usize; // every byte counts; only the first LINE_MAX are kept
    let mut ok = 0u64;
    let mut rejected = 0u64;
    let mut total = 0usize;
    loop {
        let n = read_chunk(fin, &mut chunk)?;
        if n == 0 {
            break;
        }
        total += n;
        if total > FILE_MAX {
            return Err(Fail::InputTooBig);
        }
        for &b in &chunk[..n] {
            if b == b'\n' {
                let rec = if line_len <= LINE_MAX { parse(&line[..line_len]) } else { None };
                match rec {
                    Some((id, v)) => {
                        emit(out, id, v)?;
                        ok += 1;
                    }
                    None => rejected += 1,
                }
                line_len = 0;
            } else {
                if line_len < LINE_MAX {
                    line[line_len] = b;
                }
                line_len = line_len.saturating_add(1);
            }
        }
    }
    // Pass 1 and pass 2 must agree, or the run is not trustworthy.
    if total != want_len {
        return Err(Fail::Io);
    }
    if line_len > 0 {
        rejected += 1; // truncated final line: always rejected
    }
    let mut tmp = [0u8; 20];
    out.put(b"ok=")?;
    out.put(dec(ok, &mut tmp))?;
    out.put(b" rejected=")?;
    out.put(dec(rejected, &mut tmp))?;
    out.put(b"\n")?;
    out.flush()?;
    Ok((ok, rejected))
}

/// Remove a stale or abandoned `/worktmp`. Missing is fine.
fn clear_tmp() -> Result<(), Fail> {
    let u = fs_unlink(TMP_PATH);
    if u != FS_UNLINK_OK && u != FS_UNLINK_MISSING {
        return Err(Fail::Io);
    }
    Ok(())
}

fn run() -> Result<(u64, u64, u64), Fail> {
    let t0 = cntpct();
    // ADR-114 R2d: a /worktmp left by an earlier (crashed or failed) run is
    // never reused or trusted; it is removed before anything is written.
    clear_tmp()?;
    let want_len = input_len()?;
    let fin = fs_open(IN_PATH);
    if fin == FS_OPEN_IO {
        return Err(Fail::Io);
    }
    if fin == 0 {
        return Err(Fail::InputMissing);
    }
    let fout = fs_create(TMP_PATH);
    if fout == 0 {
        let _ = fs_close(fin);
        return Err(Fail::Io);
    }
    let mut out = Out { fd: fout, buf: [0u8; IO_MAX], len: 0, total: 0 };
    let r = process(fin, &mut out, want_len);
    // Durability point (R2d): flush the finished temp file before it can
    // become /workout. Skipped when the run already failed.
    let synced = if r.is_ok() { fs_sync(fout) == FS_SYNC_OK } else { false };
    let c_in = fs_close(fin);
    let c_out = fs_close(fout);
    let counts = match r {
        Ok(c) if synced && c_in == 0 && c_out == 0 => c,
        other => {
            // The previous /workout (if any) is untouched; drop the partial.
            let _ = fs_unlink(TMP_PATH);
            return Err(match other {
                Err(f) => f,
                Ok(_) => Fail::Io,
            });
        }
    };
    // The visible switch: /worktmp becomes /workout (replacing an old one).
    if fs_rename(TMP_PATH, OUT_PATH) != FS_RENAME_OK {
        let _ = fs_unlink(TMP_PATH);
        return Err(Fail::Io);
    }
    let ticks = cntpct().wrapping_sub(t0);
    Ok((counts.0, counts.1, ticks))
}

#[no_mangle]
pub extern "C" fn main() -> u64 {
    let _ = uart_write(b"libctos: work-hi\n");
    yield_now();

    match run() {
        Ok((ok, rejected, ticks)) => {
            let mut m = [0u8; UART_MAX];
            let mut len = 0usize;
            let mut push = |bytes: &[u8]| {
                for &b in bytes {
                    m[len] = b;
                    len += 1;
                }
            };
            let mut tmp = [0u8; 20];
            push(b"work: ok records=");
            push(dec(ok, &mut tmp));
            push(b" rejected=");
            push(dec(rejected, &mut tmp));
            push(b" ticks=");
            push(dec(ticks, &mut tmp));
            push(b"\n");
            let _ = uart_write(&m[..len]);
            0
        }
        Err(f) => {
            let _ = uart_write(f.marker());
            1
        }
    }
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    exit(1);
}
