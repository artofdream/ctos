//! Freestanding EL0 sample that exercises FAT via thin VFS (ADR-061 + ADR-064).
//!
//! 1. Opens/reads the existing FAT16 `/probe` payload (`fat-hi`) through
//!    libctos `fs_open`/`fs_read`/`fs_close` (SVC 20/21/23).
//! 2. Creates `/egrow`, writes past one cluster via chunked `fs_write`
//!    (SVC 22, `FS_IO_MAX` = 64), then read-back proves the cluster-boundary
//!    bytes (ADR-064 multi-cluster grow).
//! 3. Deletes `/egrow` with libctos `fs_unlink` (SVC 29, ADR-114 R2a): the
//!    delete succeeds, a re-open fails, a second delete says Missing, and a
//!    bad path says BadPath.
//! 4. ADR-114 R2d: `fs_rename` (SVC 30) and `fs_sync` (SVC 31). A file written,
//!    synced and renamed shows its bytes under the new name only; a rename
//!    onto an existing file replaces it; missing source, bad paths, a rename
//!    onto itself and a sync of a bad / closed fd are all refused.
//!
//! Thin VFS routes `/` → FAT16 (ADR-058). Deeper than `fs-libctos` (`/memdemo`
//! memfs only).
//!
//! Important: EL0 exec pages are fetch-only (AP no EL0 data; see
//! `paging::l3_page_el0_exec`). String literals may be passed to SVCs (EL1
//! copies them) but must not be loaded from EL0. Compare with immediates.
//! Not POSIX. Not getdents. CRT `_start` lives in `libctos/src/crt0.S`.

#![no_std]
#![no_main]

use core::arch::global_asm;
use libctos::{
    exit, fs_close, fs_create, fs_open, fs_read, fs_rename, fs_sync, fs_unlink, fs_write,
    uart_write, yield_now, FS_RENAME_BAD_PATH, FS_RENAME_MISSING, FS_RENAME_OK, FS_SYNC_ERR,
    FS_SYNC_OK, FS_UNLINK_BAD_PATH, FS_UNLINK_MISSING, FS_UNLINK_OK,
};

global_asm!(include_str!("../../../libctos/src/crt0.S"));

/// Existing FAT16 probe file (A7 / ADR-028). Payload bytes `fat-hi`.
/// Passed to SVCs only (EL1 copy_from_user); never LDR'd at EL0.
const PATH: &[u8] = b"/probe";

/// EL0 multi-cluster grow target (ADR-064). Separate from kernel `/fgrow`.
const GROW_PATH: &[u8] = b"/egrow";

/// Not thin-VFS grammar (no leading `/`). Passed to the SVC only.
const BAD_PATH: &[u8] = b"egrow";

/// ADR-114 R2d rename source / target (flat 8.3 names, no dot).
const REN_OLD: &[u8] = b"/renold";
const REN_NEW: &[u8] = b"/rennew";

/// Must exceed one FAT cluster (512 bytes with mkfat16 spc=1).
const GROW_TOTAL: usize = 600;
const CHUNK: usize = 64;

#[inline(always)]
fn payload_matches(buf: &[u8]) -> bool {
    buf.len() >= 6
        && buf[0] == b'f'
        && buf[1] == b'a'
        && buf[2] == b't'
        && buf[3] == b'-'
        && buf[4] == b'h'
        && buf[5] == b'i'
}

#[inline(always)]
fn grow_byte(i: usize) -> u8 {
    b'A'.wrapping_add((i % 26) as u8)
}

/// Create-or-open `/egrow`, write `GROW_TOTAL` bytes in `CHUNK` SVC writes,
/// then read back boundary bytes across the cluster edge.
#[inline(never)]
fn prove_multi_cluster_grow() -> bool {
    let mut fd = fs_create(GROW_PATH);
    if fd == 0 {
        fd = fs_open(GROW_PATH);
    }
    if fd == 0 {
        return false;
    }

    let mut off = 0usize;
    while off < GROW_TOTAL {
        let n = core::cmp::min(CHUNK, GROW_TOTAL - off);
        let mut chunk = [0u8; CHUNK];
        for i in 0..n {
            chunk[i] = grow_byte(off + i);
        }
        let w = fs_write(fd, &chunk[..n]);
        if w == 0 || w as usize != n {
            let _ = fs_close(fd);
            return false;
        }
        off += n;
    }
    if fs_close(fd) == u64::MAX {
        return false;
    }

    let fd = fs_open(GROW_PATH);
    if fd == 0 {
        return false;
    }

    // Walk the file in CHUNK reads; check first byte, last-of-cluster, first-of-next.
    let mut got = 0usize;
    let mut edge_lo = 0u8;
    let mut edge_hi = 0u8;
    let mut first = 0u8;
    while got < GROW_TOTAL {
        let mut buf = [0u8; CHUNK];
        let want = core::cmp::min(CHUNK, GROW_TOTAL - got);
        let n = fs_read(fd, &mut buf[..want]);
        if n == u64::MAX || n as usize != want {
            let _ = fs_close(fd);
            return false;
        }
        for i in 0..want {
            let idx = got + i;
            if buf[i] != grow_byte(idx) {
                let _ = fs_close(fd);
                return false;
            }
            if idx == 0 {
                first = buf[i];
            }
            if idx == 511 {
                edge_lo = buf[i];
            }
            if idx == 512 {
                edge_hi = buf[i];
            }
        }
        got += want;
    }
    let _ = fs_close(fd);

    // Immediates: pattern A..Z → off0='A', 511 and 512 differ.
    first == b'A' && edge_lo != edge_hi && edge_lo == grow_byte(511) && edge_hi == grow_byte(512)
}

/// ADR-114 R2a: `fs_unlink` removes `/egrow` (multi-cluster, closed), then
/// the name is gone (`fs_open` = 0), a second unlink is Missing, and a
/// non-grammar path (no leading `/`) is BadPath. Nothing else is deleted.
#[inline(never)]
fn prove_unlink() -> bool {
    if fs_unlink(GROW_PATH) != FS_UNLINK_OK {
        return false;
    }
    let fd = fs_open(GROW_PATH);
    if fd != 0 {
        let _ = fs_close(fd);
        return false;
    }
    if fs_unlink(GROW_PATH) != FS_UNLINK_MISSING {
        return false;
    }
    fs_unlink(BAD_PATH) == FS_UNLINK_BAD_PATH
}

/// Four payload bytes, compared as immediates (EL0 never loads rodata).
#[inline(always)]
fn is4(buf: &[u8], a: u8, b: u8, c: u8, d: u8) -> bool {
    buf.len() >= 4 && buf[0] == a && buf[1] == b && buf[2] == c && buf[3] == d
}

/// Create `path`, write `bytes` (4), `fs_sync` it, close it. All must succeed.
#[inline(never)]
fn make_synced(path: &[u8], bytes: &[u8]) -> bool {
    let fd = fs_create(path);
    if fd == 0 {
        return false;
    }
    let w = fs_write(fd, bytes);
    let s = fs_sync(fd);
    let c = fs_close(fd);
    w == bytes.len() as u64 && s == FS_SYNC_OK && c == 0
}

/// Open `path` and require exactly the four bytes `a b c d`.
#[inline(never)]
fn has4(path: &[u8], a: u8, b: u8, c: u8, d: u8) -> bool {
    let fd = fs_open(path);
    if fd == 0 {
        return false;
    }
    let mut buf = [0u8; 8];
    let n = fs_read(fd, &mut buf);
    let _ = fs_close(fd);
    n == 4 && is4(&buf, a, b, c, d)
}

/// ADR-114 R2d: write + sync + rename, replace, and the negatives.
#[inline(never)]
fn prove_rename() -> bool {
    // Plain rename: "ren1" moves from /renold to /rennew; /renold is gone.
    if !make_synced(REN_OLD, b"ren1") {
        return false;
    }
    if fs_rename(REN_OLD, REN_NEW) != FS_RENAME_OK {
        return false;
    }
    let gone = fs_open(REN_OLD);
    if gone != 0 {
        let _ = fs_close(gone);
        return false;
    }
    if !has4(REN_NEW, b'r', b'e', b'n', b'1') {
        return false;
    }
    // Replace: a new /renold ("ren2") renamed onto the existing /rennew.
    if !make_synced(REN_OLD, b"ren2") {
        return false;
    }
    if fs_rename(REN_OLD, REN_NEW) != FS_RENAME_OK {
        return false;
    }
    if !has4(REN_NEW, b'r', b'e', b'n', b'2') {
        return false;
    }
    // Negatives. Source is gone now: Missing. Grammar-less paths: BadPath.
    if fs_rename(REN_OLD, REN_NEW) != FS_RENAME_MISSING {
        return false;
    }
    if fs_rename(BAD_PATH, REN_NEW) != FS_RENAME_BAD_PATH {
        return false;
    }
    if fs_rename(REN_NEW, BAD_PATH) != FS_RENAME_BAD_PATH {
        return false;
    }
    if fs_rename(REN_NEW, REN_NEW) != FS_RENAME_BAD_PATH {
        return false;
    }
    // Refused renames changed nothing.
    if !has4(REN_NEW, b'r', b'e', b'n', b'2') {
        return false;
    }
    // fs_sync of fd 0 and of a closed fd fail closed.
    if fs_sync(0) != FS_SYNC_ERR {
        return false;
    }
    let fd = fs_open(REN_NEW);
    if fd == 0 || fs_close(fd) != 0 || fs_sync(fd) != FS_SYNC_ERR {
        return false;
    }
    fs_unlink(REN_NEW) == FS_UNLINK_OK
}

#[no_mangle]
pub extern "C" fn main() -> u64 {
    let _ = uart_write(b"libctos: fat-hi\n");
    yield_now();

    let fd = fs_open(PATH);
    if fd == 0 {
        let _ = uart_write(b"libctos: fat-fail\n");
        return 1;
    }
    let mut buf = [0u8; 8];
    let n = fs_read(fd, &mut buf);
    let _ = fs_close(fd);
    // `/probe` is exactly `fat-hi` (6 bytes).
    if n == u64::MAX || n as usize != 6 || !payload_matches(&buf) {
        let _ = uart_write(b"libctos: fat-fail\n");
        return 1;
    }

    if !prove_multi_cluster_grow() {
        let _ = uart_write(b"libctos: fat-fail\n");
        return 1;
    }
    let _ = uart_write(b"libctos: fat-grow\n");

    if !prove_unlink() {
        let _ = uart_write(b"libctos: fat-fail\n");
        return 1;
    }
    let _ = uart_write(b"libctos: fat-unlink\n");

    if !prove_rename() {
        let _ = uart_write(b"libctos: fat-fail\n");
        return 1;
    }
    let _ = uart_write(b"libctos: fat-rename\n");

    let _ = uart_write(b"libctos: fat-ok\n");
    0
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    exit(1);
}
