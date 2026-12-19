//! ADR-115: 64 KiB FAT16 file-size cap tests and targeted crash/fault stops.
//!
//! Covers:
//! 1. Full 65,536-byte write, streaming readback, and persistence across
//!    `fat::drop_handles()` (remount-equivalent handle drop; no sector cache).
//! 2. 65,537-byte write failing closed with `FsError::TooBig` and zero leaked
//!    FAT16 clusters.
//! 3. Multi-cluster overwrite and shrink via `rename` crossing the old
//!    64-cluster (~33 KiB) hidden cap, verifying all 80 old clusters are freed.
//! 4. EL0 `/workapp` (`work-libctos`) chunked ~63 KiB I/O at `FS_IO_MAX = 512`.
//! 5. Five targeted 64 KiB crash/fault stops via `virtio::fault` (first data
//!    sector, early chain extend, mid-chain cluster >64 FAT link, final data
//!    sector, directory-entry size update) verifying fail-closed recovery and
//!    zero `UNDO_OVERFLOW` or cluster leaks under `UNDO_MAX = 384`.

use alloc::vec::Vec;

use crate::fat;
use crate::println;
use crate::syscall;
use crate::vfs::{self, FsError, FAT_FILE_MAX};
use crate::virtio;
use crate::virtio::fault;
use crate::workapp;

const SECTOR: usize = 512;

fn pat_byte(off: usize, salt: u8) -> u8 {
    ((off as u8).wrapping_mul(31)) ^ ((off >> 8) as u8) ^ salt
}

/// Scan FAT16 tables directly via raw virtio-blk reads: returns
/// `(free_clusters, fat1_equals_fat2)`.
fn fat_free_and_mirror() -> (u32, bool) {
    let mut bpb = [0u8; SECTOR];
    assert!(virtio::read_sector(0, &mut bpb), "read FAT16 BPB");
    let spc = bpb[13] as u64;
    let reserved = u16::from_le_bytes([bpb[14], bpb[15]]) as u64;
    let fats = bpb[16] as u64;
    let root_ents = u16::from_le_bytes([bpb[17], bpb[18]]) as u64;
    let tot16 = u16::from_le_bytes([bpb[19], bpb[20]]) as u64;
    let fat_sz = u16::from_le_bytes([bpb[22], bpb[23]]) as u64;
    let tot32 = u32::from_le_bytes([bpb[32], bpb[33], bpb[34], bpb[35]]) as u64;
    let total_sec = if tot16 != 0 { tot16 } else { tot32 };
    let root_sec = reserved + fats * fat_sz;
    let root_secs = (root_ents * 32 + 511) / 512;
    let first_data = root_sec + root_secs;
    let data_clusters = (total_sec - first_data) / spc;
    let max_cluster = data_clusters + 2;

    let mut free = 0u32;
    let mut mirror_ok = true;
    let mut s1 = [0u8; SECTOR];
    let mut s2 = [0u8; SECTOR];
    for s in 0..fat_sz {
        assert!(virtio::read_sector(reserved + s, &mut s1), "read FAT1");
        if fats >= 2 {
            assert!(virtio::read_sector(reserved + fat_sz + s, &mut s2), "read FAT2");
            if s1 != s2 {
                mirror_ok = false;
            }
        }
        let base_c = s * 256;
        for i in 0..256u64 {
            let c = base_c + i;
            if c < 2 || c >= max_cluster {
                continue;
            }
            let off = (i as usize) * 2;
            let entry = u16::from_le_bytes([s1[off], s1[off + 1]]);
            if entry == 0 {
                free += 1;
            }
        }
    }
    (free, mirror_ok)
}

fn write_pattern(path: &str, total: usize, salt: u8) -> Result<(), FsError> {
    let _ = fat::unlink(path);
    let fd = fat::create(path)?;
    let mut buf = [0u8; SECTOR];
    let mut off = 0usize;
    while off < total {
        let take = core::cmp::min(SECTOR, total - off);
        for i in 0..take {
            buf[i] = pat_byte(off + i, salt);
        }
        match fat::write(fd, &buf[..take]) {
            Ok(n) if n == take => {}
            Ok(_) => {
                let _ = fat::close(fd);
                return Err(FsError::BadHandle);
            }
            Err(e) => {
                let _ = fat::close(fd);
                return Err(e);
            }
        }
        off += take;
    }
    let sync_r = fat::sync(fd);
    let close_r = fat::close(fd);
    sync_r?;
    close_r
}

fn verify_pattern(path: &str, expect_len: usize, salt: u8) {
    let fd = fat::open(path).expect("open for verify");
    let mut buf = [0u8; SECTOR];
    let mut off = 0usize;
    loop {
        let n = fat::read(fd, &mut buf).expect("read chunk");
        if n == 0 {
            break;
        }
        for i in 0..n {
            assert_eq!(
                buf[i],
                pat_byte(off + i, salt),
                "mismatch at byte {} of {}",
                off + i,
                path
            );
        }
        off += n;
    }
    assert_eq!(fat::close(fd), Ok(()));
    assert_eq!(off, expect_len, "length mismatch for {}", path);
}

fn run_work_app(elf: &[u8]) -> (Option<u64>, Vec<u8>) {
    let st = crate::loader::run_image_status(elf);
    let mut b = [0u8; syscall::UART_WRITE_MAX as usize];
    let n = syscall::last_uart_bytes(&mut b);
    (st, b[..n].to_vec())
}

/// 1. Full 65,536-byte write, streaming readback, handle drop (remount), and
///    clean unlink with zero leaked clusters.
#[test_case]
fn fat64k_full_write_readback_and_remount() {
    assert!(fat::mounted());
    const PATH: &str = "/f64k";
    let _ = fat::unlink(PATH);
    let (base_free, base_mirror) = fat_free_and_mirror();
    assert!(base_mirror, "baseline FAT1 == FAT2");

    assert_eq!(write_pattern(PATH, FAT_FILE_MAX, 0xA5), Ok(()));
    let (after_free, after_mirror) = fat_free_and_mirror();
    assert!(after_mirror, "FAT1 == FAT2 after 64 KiB write");
    assert_eq!(after_free, base_free - 128, "65,536 B must consume 128 clusters");

    // Drop all in-memory FAT handles (remount-equivalent; no sector cache).
    fat::drop_handles();
    verify_pattern(PATH, FAT_FILE_MAX, 0xA5);

    // Streaming read_file must still respect caller max without blowing stack.
    assert!(fat::read_file(PATH, 512).is_none());

    assert_eq!(fat::unlink(PATH), Ok(()));
    let (end_free, end_mirror) = fat_free_and_mirror();
    assert!(end_mirror, "FAT1 == FAT2 after unlink");
    assert_eq!(end_free, base_free, "all 128 clusters must be freed");
    assert_eq!(vfs::handle_masks(), (0, 0));
    println!("fat64k: full bytes=65536 remount=ok mirror=ok leaks=0");
}

/// 2. 65,537-byte write fails closed with FsError::TooBig and zero cluster leaks.
#[test_case]
fn fat64k_over_cap_refused_without_leak() {
    assert!(fat::mounted());
    const PATH: &str = "/f64big";
    let _ = fat::unlink(PATH);
    let (base_free, _) = fat_free_and_mirror();

    // Case A: fill to 65,536 B, then 1 extra byte -> TooBig.
    let fd = fat::create(PATH).expect("create f64big");
    let chunk = [0x5Au8; SECTOR];
    for _ in 0..(FAT_FILE_MAX / SECTOR) {
        assert_eq!(fat::write(fd, &chunk), Ok(SECTOR));
    }
    assert_eq!(fat::write(fd, &[0x5Au8; 1]), Err(FsError::TooBig));
    assert_eq!(fat::close(fd), Ok(()));
    assert_eq!(fat::unlink(PATH), Ok(()));
    let (mid_free, mid_mirror) = fat_free_and_mirror();
    assert!(mid_mirror);
    assert_eq!(mid_free, base_free, "case A must leak 0 clusters");

    // Case B: write 65,025 B (127 sectors + 1), then 512 B (end = 65,537) -> TooBig.
    let fd = fat::create(PATH).expect("create f64big b");
    for _ in 0..((FAT_FILE_MAX / SECTOR) - 1) {
        assert_eq!(fat::write(fd, &chunk), Ok(SECTOR));
    }
    assert_eq!(fat::write(fd, &[0x33u8; 1]), Ok(1));
    assert_eq!(fat::write(fd, &chunk), Err(FsError::TooBig));
    assert_eq!(fat::close(fd), Ok(()));
    assert_eq!(fat::unlink(PATH), Ok(()));
    let (end_free, end_mirror) = fat_free_and_mirror();
    assert!(end_mirror);
    assert_eq!(end_free, base_free, "case B must leak 0 clusters");
    println!("fat64k: over-cap max=65536 refused=TooBig leaks=0");
}

/// 3. Multi-cluster overwrite & shrink past the old 64-cluster (~33 KiB) cap.
#[test_case]
fn fat64k_overwrite_and_shrink_past_64_clusters() {
    assert!(fat::mounted());
    const PATH: &str = "/f64shr";
    const NEW_PATH: &str = "/f64new";
    let _ = fat::unlink(PATH);
    let _ = fat::unlink(NEW_PATH);
    let (base_free, _) = fat_free_and_mirror();

    // Write 80 clusters (40,960 B > old 64-cluster cap).
    const OLD_LEN: usize = 80 * SECTOR;
    const NEW_LEN: usize = 3 * SECTOR;
    assert_eq!(write_pattern(PATH, OLD_LEN, 0x11), Ok(()));
    let (f1, m1) = fat_free_and_mirror();
    assert!(m1 && f1 == base_free - 80);

    // Overwrite first 2 clusters (1,024 B) in place and verify tail untouched.
    let fd = fat::open(PATH).expect("open f64shr");
    let mut patch = [0u8; SECTOR];
    for c in 0..2 {
        for i in 0..SECTOR {
            patch[i] = pat_byte(c * SECTOR + i, 0x77);
        }
        assert_eq!(fat::write(fd, &patch), Ok(SECTOR));
    }
    assert_eq!(fat::close(fd), Ok(()));

    let fd = fat::open(PATH).expect("verify patched f64shr");
    let mut buf = [0u8; SECTOR];
    let mut off = 0usize;
    loop {
        let n = fat::read(fd, &mut buf).expect("read patched");
        if n == 0 {
            break;
        }
        for i in 0..n {
            let pos = off + i;
            let salt = if pos < 2 * SECTOR { 0x77 } else { 0x11 };
            assert_eq!(buf[i], pat_byte(pos, salt), "patched mismatch at {}", pos);
        }
        off += n;
    }
    assert_eq!(fat::close(fd), Ok(()));
    assert_eq!(off, OLD_LEN);

    // Replace the 80-cluster file with a 3-cluster file via rename (shrink).
    assert_eq!(write_pattern(NEW_PATH, NEW_LEN, 0x22), Ok(()));
    assert_eq!(fat::rename(NEW_PATH, PATH), Ok(()));
    verify_pattern(PATH, NEW_LEN, 0x22);
    let (f2, m2) = fat_free_and_mirror();
    assert!(m2, "FAT1 == FAT2 after rename-shrink");
    assert_eq!(f2, base_free - 3, "all 80 old clusters must be freed on shrink");

    assert_eq!(fat::unlink(PATH), Ok(()));
    let (end_free, end_mirror) = fat_free_and_mirror();
    assert!(end_mirror && end_free == base_free);
    println!("fat64k: overwrite-shrink old_clusters=80 new_clusters=3 mirror=ok leaks=0");
}

/// 4. EL0 /workapp (work-libctos) chunked ~63 KiB I/O at FS_IO_MAX = 512.
#[test_case]
fn fat64k_el0_workapp_large_io() {
    assert!(fat::mounted());
    const IN: &str = "/workin";
    const OUT: &str = "/workout";
    const TMP: &str = "/worktmp";
    const IN_SAVE: &str = "/w64sav";

    let elf = workapp::read_slot().expect("FAT /workapp must exist");
    // Settle golden /workout first so baseline free clusters reflect golden state.
    let (st0, _) = run_work_app(&elf);
    assert_eq!(st0, Some(0), "warm-up golden /workapp");
    let (base_free, base_mirror) = fat_free_and_mirror();
    assert!(base_mirror);

    // Park /workin and write 7,000 lines of "1,1\n" (28,000 B in -> 63,019 B out).
    let _ = fat::unlink(IN_SAVE);
    assert_eq!(fat::rename(IN, IN_SAVE), Ok(()));
    const RECORDS: usize = 7000;
    const LINE: &[u8] = b"1,1
";
    const IN_LEN: usize = RECORDS * LINE.len(); // 28,000 B
    // Each valid record emits "1,1,XXXX\n" (9 B) + "ok=7000 rejected=0\n" (19 B).
    const EXPECT_OUT_LEN: usize = RECORDS * 9 + 19; // 63,019 B (124 clusters)

    let fd = fat::create(IN).expect("create large /workin");
    let mut chunk = [0u8; SECTOR]; // 128 copies of "1,1\n" = 512 B
    for i in 0..(SECTOR / LINE.len()) {
        chunk[i * 4..i * 4 + 4].copy_from_slice(LINE);
    }
    let mut left = IN_LEN;
    while left > 0 {
        let take = core::cmp::min(SECTOR, left);
        assert_eq!(fat::write(fd, &chunk[..take]), Ok(take));
        left -= take;
    }
    assert_eq!(fat::close(fd), Ok(()));

    let (st, m) = run_work_app(&elf);
    let prefix = b"work: ok records=7000 rejected=0 ticks=";
    assert_eq!(st, Some(0), "EL0 /workapp large run must exit 0");
    assert!(
        m.starts_with(prefix) && m.ends_with(b"
") && m.len() > prefix.len() + 1,
        "unexpected EL0 marker"
    );
    assert!(!fat::has_name(TMP), "/worktmp must be gone");

    // Stream /workout back in 512 B chunks (never allocating 64 KiB on heap).
    let fd = fat::open(OUT).expect("open large /workout");
    let mut buf = [0u8; SECTOR];
    let mut total = 0usize;
    let mut head = [0u8; 4];
    let mut tail = [0u8; 32];
    let mut tail_len = 0usize;
    loop {
        let n = fat::read(fd, &mut buf).expect("read large /workout");
        if n == 0 {
            break;
        }
        if total == 0 && n >= 4 {
            head.copy_from_slice(&buf[..4]);
        }
        for &b in &buf[..n] {
            if tail_len < tail.len() {
                tail[tail_len] = b;
                tail_len += 1;
            } else {
                tail.copy_within(1.., 0);
                tail[tail.len() - 1] = b;
            }
        }
        total += n;
    }
    assert_eq!(fat::close(fd), Ok(()));
    assert_eq!(total, EXPECT_OUT_LEN, "large /workout byte length");
    assert_eq!(&head, b"1,1,");
    assert!(
        tail[..tail_len].ends_with(b"ok=7000 rejected=0
"),
        "large /workout trailer"
    );

    // Restore original /workin and golden /workout, verify 0 cluster leaks.
    assert_eq!(fat::unlink(IN), Ok(()));
    assert_eq!(fat::rename(IN_SAVE, IN), Ok(()));
    let (st_rest, _) = run_work_app(&elf);
    assert_eq!(st_rest, Some(0), "restore golden /workout");
    let (end_free, end_mirror) = fat_free_and_mirror();
    assert!(end_mirror);
    assert_eq!(end_free, base_free, "EL0 64 KiB run must leak 0 clusters");
    assert_eq!(vfs::handle_masks(), (0, 0));
    println!(
        "fat64k: el0-workapp in={} out={} records={} io_max={} leaks=0",
        IN_LEN,
        EXPECT_OUT_LEN,
        RECORDS,
        syscall::FS_IO_MAX
    );
}

/// 5. Five targeted 64 KiB crash/fault stops via virtio::fault.
#[test_case]
fn fat64k_targeted_fault_stops() {
    assert!(fat::mounted());
    const PATH: &str = "/f64flt";
    let _ = fat::unlink(PATH);
    let (base_free, base_mirror) = fat_free_and_mirror();
    assert!(base_mirror);

    // Measure total sector writes of a clean 65,536 B write under undo_begin().
    fault::undo_begin();
    fault::clear();
    fault::reset_counters();
    let clean_r = write_pattern(PATH, FAT_FILE_MAX, 0x3C);
    let total_writes = fault::writes();
    fat::drop_handles();
    let base_undo_ok = fault::undo_restore();
    assert_eq!(clean_r, Ok(()), "clean 64 KiB write must succeed");
    assert!(base_undo_ok, "UNDO_MAX must cover a full 64 KiB write without overflow");
    assert!(total_writes > 200, "full 64 KiB write should issue >200 sector writes");
    assert!(!fat::has_name(PATH), "undo_restore must remove /f64flt");
    let (f0, m0) = fat_free_and_mirror();
    assert!(m0 && f0 == base_free);

    // 5 targeted stop points:
    //  1. first data sector (k = 4)
    //  2. early chain extend (k = 20)
    //  3. mid-chain cluster > 64 FAT link (k = total_writes / 2)
    //  4. final data sector (k = total_writes - 2)
    //  5. final directory-entry size update (k = total_writes - 1)
    let stops = [
        4u64,
        20,
        total_writes / 2,
        total_writes.saturating_sub(2),
        total_writes.saturating_sub(1),
    ];

    for &k in &stops {
        fault::undo_begin();
        fault::clear();
        fault::reset_counters();
        fault::stop_after_writes(k);
        let r = write_pattern(PATH, FAT_FILE_MAX, 0x3C);
        let refused = fault::refused();
        fat::drop_handles();
        let uok = fault::undo_restore();
        assert!(r.is_err(), "64 KiB write at stop k={} must fail closed", k);
        assert!(refused > 0, "stop k={} must refuse at least one write", k);
        assert!(uok, "undo_restore at stop k={} must not overflow", k);
        assert!(!fat::has_name(PATH), "no partial /f64flt after undo at k={}", k);
        let (fk, mk) = fat_free_and_mirror();
        assert!(mk, "FAT1 == FAT2 after undo at k={}", k);
        assert_eq!(fk, base_free, "0 leaked clusters after undo at k={}", k);
    }

    // Prove full recovery with one clean 65,536 B write + readback + unlink.
    assert_eq!(write_pattern(PATH, FAT_FILE_MAX, 0x4D), Ok(()));
    fat::drop_handles();
    verify_pattern(PATH, FAT_FILE_MAX, 0x4D);
    assert_eq!(fat::unlink(PATH), Ok(()));
    let (end_free, end_mirror) = fat_free_and_mirror();
    assert!(end_mirror && end_free == base_free);
    assert_eq!(vfs::handle_masks(), (0, 0));
    println!(
        "fat64k: faults stops={} writes={} recovered=true undo_ok=true leaks=0",
        stops.len(),
        total_writes
    );
}
