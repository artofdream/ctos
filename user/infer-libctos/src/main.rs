//! Step 4a EL0 integer digit inference app (FAT `/inferapp`).
//!
//! Runs strictly inside the unchanged ctos 3-page EL0 sandbox (ADR-097 /
//! ADR-114 R4b): 1 RO page, 1 XO text page, 1 4 KiB stack page, no heap, no
//! `.data`/`.bss`, pure integer arithmetic (no softfloat calls).
//!
//! Input: FAT `/inferin` (CTIN v1 binary, 1,954 bytes):
//!   - 16 B header: magic "CTIN", ver=1, n_in=64, n_hid=16, n_out=10, n_samples=10, rsv=0
//!   - W1: 16 * 64 = 1,024 i8
//!   - b1: 16 i32 (64 B)
//!   - W2: 10 * 16 = 160 i8
//!   - b2: 10 i32 (40 B)
//!   - 10 samples: (u8 label + 64 i8 pixels) * 10 = 650 B
//!
//! Output: FAT `/inferout` (written via `/infertmp` + `fs_sync` + `fs_rename`):
//!   - Per sample: `idx,pred,label,top_score\n`
//!   - Trailer: `ok=10 matched=<m>\n`
//!
//! Serial marker: `infer: ok samples=10 matched=10 ticks=<n>\n` (exits 0), or
//! `infer: fail reason=<token>\n` (exits 1).

#![no_std]
#![no_main]

use core::arch::global_asm;
use libctos::{
    exit, fs_close, fs_create, fs_open, fs_read, fs_rename, fs_sync, fs_unlink, fs_write,
    uart_write, yield_now, FS_OPEN_IO, FS_RENAME_OK, FS_SYNC_OK, FS_UNLINK_MISSING, FS_UNLINK_OK,
};

global_asm!(include_str!("../../../libctos/src/crt0.S"));

const IN_PATH: &[u8] = b"/inferin";
const TMP_PATH: &[u8] = b"/infertmp";
const OUT_PATH: &[u8] = b"/inferout";

const IO_MAX: usize = 512;
const UART_MAX: usize = 64;

const N_IN: usize = 64;
const N_HID: usize = 16;
const N_OUT: usize = 10;
const N_SAMPLES: usize = 10;

const HDR_LEN: usize = 16;
const W1_OFF: usize = HDR_LEN;
const W1_LEN: usize = N_HID * N_IN;
const B1_OFF: usize = W1_OFF + W1_LEN;
const B1_LEN: usize = N_HID * 4;
const W2_OFF: usize = B1_OFF + B1_LEN;
const W2_LEN: usize = N_OUT * N_HID;
const B2_OFF: usize = W2_OFF + W2_LEN;
const B2_LEN: usize = N_OUT * 4;
const SAMPLES_OFF: usize = B2_OFF + B2_LEN;
const SAMPLE_STRIDE: usize = 1 + N_IN;
const EXPECTED_LEN: usize = SAMPLES_OFF + N_SAMPLES * SAMPLE_STRIDE; // 1954 bytes

#[derive(Clone, Copy)]
enum Fail {
    InputMissing,
    BadHeader,
    Io,
}

impl Fail {
    fn marker(self) -> &'static [u8] {
        match self {
            Fail::InputMissing => b"infer: fail reason=input_missing\n",
            Fail::BadHeader => b"infer: fail reason=bad_header\n",
            Fail::Io => b"infer: fail reason=io\n",
        }
    }
}

#[inline(always)]
fn read_cntpct() -> u64 {
    let v: u64;
    unsafe {
        core::arch::asm!("mrs {}, cntpct_el0", out(reg) v, options(nomem, nostack));
    }
    v
}

fn rd_u16(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([b[off], b[off + 1]])
}

fn rd_i32(b: &[u8], off: usize) -> i32 {
    i32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

fn push_bytes(out: &mut [u8], pos: &mut usize, src: &[u8]) {
    let mut i = 0;
    while i < src.len() && *pos < out.len() {
        out[*pos] = src[i];
        *pos += 1;
        i += 1;
    }
}

fn push_u64(out: &mut [u8], pos: &mut usize, mut v: u64) {
    let mut tmp = [0u8; 20];
    let mut n = 0usize;
    if v == 0 {
        tmp[0] = b'0';
        n = 1;
    } else {
        while v > 0 {
            tmp[n] = b'0' + (v % 10) as u8;
            v /= 10;
            n += 1;
        }
    }
    while n > 0 {
        n -= 1;
        if *pos < out.len() {
            out[*pos] = tmp[n];
            *pos += 1;
        }
    }
}

fn push_i32(out: &mut [u8], pos: &mut usize, v: i32) {
    if v < 0 {
        push_bytes(out, pos, b"-");
        push_u64(out, pos, v.unsigned_abs() as u64);
    } else {
        push_u64(out, pos, v as u64);
    }
}

fn run() -> Result<(usize, usize), Fail> {
    let fd = fs_open(IN_PATH);
    if fd == u64::MAX || fd == FS_OPEN_IO {
        return Err(Fail::InputMissing);
    }

    let mut data = [0u8; EXPECTED_LEN + 1];
    let mut total = 0usize;
    loop {
        let rem = data.len() - total;
        if rem == 0 {
            break;
        }
        let want = if rem > IO_MAX { IO_MAX } else { rem };
        let n = fs_read(fd, &mut data[total..total + want]);
        if n == u64::MAX || n > want as u64 {
            let _ = fs_close(fd);
            return Err(Fail::Io);
        }
        if n == 0 {
            break;
        }
        total += n as usize;
    }
    let _ = fs_close(fd);

    if total != EXPECTED_LEN {
        return Err(Fail::BadHeader);
    }
    if &data[0..4] != b"CTIN"
        || rd_u16(&data, 4) != 1
        || rd_u16(&data, 6) != N_IN as u16
        || rd_u16(&data, 8) != N_HID as u16
        || rd_u16(&data, 10) != N_OUT as u16
        || rd_u16(&data, 12) != N_SAMPLES as u16
    {
        return Err(Fail::BadHeader);
    }

    let mut out_buf = [0u8; 256];
    let mut out_pos = 0usize;
    let mut matched = 0usize;

    let mut s = 0usize;
    while s < N_SAMPLES {
        let s_off = SAMPLES_OFF + s * SAMPLE_STRIDE;
        let label = data[s_off] as usize;
        let x_off = s_off + 1;

        let mut hid = [0i32; N_HID];
        let mut h = 0usize;
        while h < N_HID {
            let mut acc = rd_i32(&data, B1_OFF + h * 4);
            let w_base = W1_OFF + h * N_IN;
            let mut i = 0usize;
            while i < N_IN {
                let w = data[w_base + i] as i8 as i32;
                let x = data[x_off + i] as i8 as i32;
                acc = acc.wrapping_add(w.wrapping_mul(x));
                i += 1;
            }
            hid[h] = if acc > 0 { acc >> 6 } else { 0 };
            h += 1;
        }

        let mut best_idx = 0usize;
        let mut best_score = i32::MIN;
        let mut o = 0usize;
        while o < N_OUT {
            let mut acc = rd_i32(&data, B2_OFF + o * 4);
            let w_base = W2_OFF + o * N_HID;
            let mut h2 = 0usize;
            while h2 < N_HID {
                let w = data[w_base + h2] as i8 as i32;
                acc = acc.wrapping_add(w.wrapping_mul(hid[h2]));
                h2 += 1;
            }
            if o == 0 || acc > best_score {
                best_score = acc;
                best_idx = o;
            }
            o += 1;
        }

        if best_idx == label {
            matched += 1;
        }
        push_u64(&mut out_buf, &mut out_pos, s as u64);
        push_bytes(&mut out_buf, &mut out_pos, b",");
        push_u64(&mut out_buf, &mut out_pos, best_idx as u64);
        push_bytes(&mut out_buf, &mut out_pos, b",");
        push_u64(&mut out_buf, &mut out_pos, label as u64);
        push_bytes(&mut out_buf, &mut out_pos, b",");
        push_i32(&mut out_buf, &mut out_pos, best_score);
        push_bytes(&mut out_buf, &mut out_pos, b"\n");
        s += 1;
    }

    push_bytes(&mut out_buf, &mut out_pos, b"ok=");
    push_u64(&mut out_buf, &mut out_pos, N_SAMPLES as u64);
    push_bytes(&mut out_buf, &mut out_pos, b" matched=");
    push_u64(&mut out_buf, &mut out_pos, matched as u64);
    push_bytes(&mut out_buf, &mut out_pos, b"\n");

    let u = fs_unlink(TMP_PATH);
    if u != FS_UNLINK_OK && u != FS_UNLINK_MISSING {
        return Err(Fail::Io);
    }
    let wfd = fs_create(TMP_PATH);
    if wfd == u64::MAX {
        return Err(Fail::Io);
    }
    let written = fs_write(wfd, &out_buf[..out_pos]);
    if written != out_pos as u64 {
        let _ = fs_close(wfd);
        let _ = fs_unlink(TMP_PATH);
        return Err(Fail::Io);
    }
    if fs_sync(wfd) != FS_SYNC_OK {
        let _ = fs_close(wfd);
        let _ = fs_unlink(TMP_PATH);
        return Err(Fail::Io);
    }
    let _ = fs_close(wfd);
    if fs_rename(TMP_PATH, OUT_PATH) != FS_RENAME_OK {
        let _ = fs_unlink(TMP_PATH);
        return Err(Fail::Io);
    }

    Ok((N_SAMPLES, matched))
}

#[no_mangle]
pub extern "C" fn main() -> ! {
    let _ = uart_write(b"libctos: infer-hi\n");
    yield_now();
    let t0 = read_cntpct();
    match run() {
        Ok((samples, matched)) => {
            let mut dt = read_cntpct().wrapping_sub(t0);
            if dt == 0 {
                dt = 1;
            }
            let mut line = [0u8; UART_MAX];
            let mut pos = 0usize;
            push_bytes(&mut line, &mut pos, b"infer: ok samples=");
            push_u64(&mut line, &mut pos, samples as u64);
            push_bytes(&mut line, &mut pos, b" matched=");
            push_u64(&mut line, &mut pos, matched as u64);
            push_bytes(&mut line, &mut pos, b" ticks=");
            push_u64(&mut line, &mut pos, dt);
            push_bytes(&mut line, &mut pos, b"\n");
            let _ = uart_write(&line[..pos]);
            exit(0);
        }
        Err(e) => {
            let _ = uart_write(e.marker());
            exit(1);
        }
    }
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    exit(1);
}
