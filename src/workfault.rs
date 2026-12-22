//! ADR-114 R3 (first slice): fail-closed fault tests for the record app
//! path (`/workapp`, `/workin`, `/worktmp`, `/workout`, `fs_rename` SYS 30,
//! `fs_sync` SYS 31). `cargo test` builds only; QEMU `virt` only, not real
//! hardware. Faults come from `virtio::fault` (a stop after N sector writes,
//! a device without flush), from refusing virtio-blk reads (R3b: one
//! read only, or that read and every later one) and from replacing `/workin`.
//!
//! Fail closed here means, for every injected fault:
//! - the app never prints `work: ok` and never exits 0;
//! - its final marker is exactly the expected `work: fail reason=<token>`;
//! - after a "reboot" (all handles dropped; the image read fresh) `/workout`
//!   is byte for byte the previous complete result or the complete new one,
//!   never anything else;
//! - a clean re-run from that state prints `work: ok` and writes the golden
//!   `/workout` with no `/worktmp` left.
//!
//! Not proven: torn 512-byte sector writes, power loss on a real device,
//! reordering by a device cache. The FAT rename is **not crash-atomic** and
//! `fs_sync` is **not power-loss proof**; this only shows that each stop
//! point the kernel can produce leaves old-or-new. A **virtual SError**
//! during a run is not injected here; it keeps the existing fail-closed path
//! (ADR-053 / ADR-111 / ADR-112). ctos is a research / teaching kernel, not
//! a secure OS.

use alloc::vec::Vec;

use crate::fat;
use crate::println;
use crate::syscall;
use crate::virtio::fault;
use crate::workapp;

const OUT: &str = "/workout";
const TMP: &str = "/worktmp";
const IN: &str = "/workin";
const IN_SAVE: &str = "/worksav";
/// The committed R1 golden output (test-only compare data, not an app image).
const NEW: &[u8] = include_bytes!("../tests/fixtures/adr114/workout");
/// A synthetic previous complete result, different from `NEW`.
const OLD: &[u8] = b"7,7,0000\nok=1 rejected=0\n";
const OK_PREFIX: &[u8] = b"work: ok records=33 rejected=22 ticks=";
const FAIL_IO: &[u8] = b"work: fail reason=io\n";
const FAIL_MISSING: &[u8] = b"work: fail reason=input_missing\n";
const FAIL_EMPTY: &[u8] = b"work: fail reason=input_empty\n";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Seen {
    Old,
    New,
    Bad,
}

/// `/workout` must be exactly the old or the new complete file.
fn classify(out: Option<&[u8]>) -> Seen {
    match out {
        Some(b) if b == OLD => Seen::Old,
        Some(b) if b == NEW => Seen::New,
        _ => Seen::Bad,
    }
}

/// Success needs exit 0 **and** the exact golden marker shape.
fn is_ok_run(status: Option<u64>, m: &[u8]) -> bool {
    status == Some(0)
        && m.len() > OK_PREFIX.len() + 1
        && m.starts_with(OK_PREFIX)
        && m[m.len() - 1] == b'\n'
        && m[OK_PREFIX.len()] != b'0'
        && m[OK_PREFIX.len()..m.len() - 1].iter().all(|c| c.is_ascii_digit())
}

/// Failure needs exit 1 **and** this exact marker.
fn is_fail(status: Option<u64>, m: &[u8], want: &[u8]) -> bool {
    status == Some(1) && m == want
}

fn run_app(elf: &[u8]) -> (Option<u64>, Vec<u8>) {
    let st = crate::loader::run_image_status(elf);
    let mut b = [0u8; syscall::UART_WRITE_MAX as usize];
    let n = syscall::last_uart_bytes(&mut b);
    (st, b[..n].to_vec())
}

fn get(path: &str) -> Option<Vec<u8>> {
    fat::read_file(path, 1024)
}

fn put(path: &str, bytes: &[u8]) -> bool {
    let _ = fat::unlink(path);
    let Ok(fd) = fat::create(path) else {
        return false;
    };
    let mut ok = true;
    for c in bytes.chunks(64) {
        ok &= fat::write(fd, c) == Ok(c.len());
    }
    fat::close(fd).is_ok() && ok
}

fn reboot() {
    fat::drop_handles();
}

fn elf() -> Vec<u8> {
    workapp::read_slot().expect("FAT /workapp must be the published work-libctos ELF")
}

/// Clean run: golden `/workout`, no `/worktmp`.
fn clean_run_is_golden(elf: &[u8]) -> bool {
    let (st, m) = run_app(elf);
    reboot();
    is_ok_run(st, &m) && classify(get(OUT).as_deref()) == Seen::New && !fat::has_name(TMP)
}

/// Previous complete `/workout` plus a stale two-cluster `/worktmp`.
fn seed_old() {
    assert!(put(OUT, OLD), "seed old /workout");
    assert!(put(TMP, &[b'x'; 600]), "seed stale /worktmp");
    reboot();
    assert_eq!(classify(get(OUT).as_deref()), Seen::Old);
}

#[test_case]
fn r3_checkers_catch_bad_states() {
    // Negative controls: the checks below must reject these, or every
    // R3 test would pass on a broken build.
    assert_eq!(classify(None), Seen::Bad);
    assert_eq!(classify(Some(&NEW[..NEW.len() / 2])), Seen::Bad, "half-written /workout");
    let no_trailer = &NEW[..NEW.len() - 1];
    assert_eq!(classify(Some(no_trailer)), Seen::Bad, "trailer cut");
    let mut flipped = NEW.to_vec();
    flipped[0] ^= 1;
    assert_eq!(classify(Some(&flipped)), Seen::Bad, "one flipped byte");
    assert!(!is_ok_run(Some(1), b"work: ok records=33 rejected=22 ticks=5\n"));
    assert!(!is_ok_run(Some(0), b"work: fail reason=io\n"));
    assert!(!is_ok_run(Some(0), b"work: ok records=33 rejected=22 ticks=0\n"));
    assert!(!is_fail(Some(0), FAIL_IO, FAIL_IO), "exit 0 with a fail marker");
    assert!(!is_fail(Some(1), b"work: ok records=33 rejected=22 ticks=5\n", FAIL_IO));
    assert!(!is_fail(None, FAIL_IO, FAIL_IO), "no clean exit");
    println!("workfault: checkers reject half-written, cut, flipped, exit-0-fail, ok-exit-1");
}

#[test_case]
fn r3_injector_really_stops_writes() {
    // Negative control for the injector itself: with a zero write budget a
    // FAT create must fail and must not reach the image.
    fault::undo_begin();
    fault::reset_counters();
    fault::stop_after_writes(0);
    let made = put("/r3probe", b"must-not-land");
    let refused = fault::refused();
    fault::clear();
    reboot();
    let landed = fat::has_name("/r3probe");
    assert!(fault::undo_restore());
    reboot();
    assert!(!made, "a write past the stop point must fail");
    assert!(refused > 0, "the injector must have refused writes");
    assert!(!landed, "a refused write must not reach the image");
    println!("workfault: injector stop refused={} landed=0", refused);
}

/// ADR-114 R3 criterion 4 (interrupted write), in-guest form: stop the disk
/// after k sector writes for every k a clean run makes.
#[test_case]
fn r3_crash_sweep_keeps_old_or_new_workout() {
    let elf = elf();
    seed_old();
    // Count the writes of one clean run (then undo it).
    fault::undo_begin();
    fault::reset_counters();
    let (st, m) = run_app(&elf);
    let w = fault::writes();
    reboot();
    let got = classify(get(OUT).as_deref());
    assert!(fault::undo_restore(), "undo log must restore the image");
    reboot();
    assert!(is_ok_run(st, &m), "control run must succeed");
    assert_eq!(got, Seen::New, "control run must write the golden /workout");
    assert!(w > 0, "a run must write");
    assert_eq!(classify(get(OUT).as_deref()), Seen::Old, "undo must bring back the old /workout");

    let (mut old_n, mut new_n) = (0u64, 0u64);
    for k in 0..w {
        fault::undo_begin();
        fault::reset_counters();
        fault::stop_after_writes(k);
        let (st, m) = run_app(&elf);
        let refused = fault::refused();
        fault::clear();
        reboot();
        let seen = classify(get(OUT).as_deref());
        let recovered = clean_run_is_golden(&elf);
        let restored = fault::undo_restore();
        reboot();
        if !is_fail(st, &m, FAIL_IO) || refused == 0 || seen == Seen::Bad || !recovered || !restored {
            println!(
                "workfault: crash-sweep FAIL k={} of {} status={:?} marker={:?} refused={} seen={:?} recovered={} restored={}",
                k,
                w,
                st,
                core::str::from_utf8(&m).unwrap_or("?"),
                refused,
                seen,
                recovered,
                restored
            );
            panic!("ADR-114 R3 crash sweep not fail-closed");
        }
        match seen {
            Seen::Old => old_n += 1,
            _ => new_n += 1,
        }
    }
    assert_eq!(classify(get(OUT).as_deref()), Seen::Old);
    assert!(old_n > 0, "early stops must keep the old /workout");
    assert!(clean_run_is_golden(&elf), "final clean run");
    println!("workfault: crash-sweep writes={} stops={} old={} new={} torn=0 recovered={}", w, w, old_n, new_n, w);
}

/// A device without `VIRTIO_BLK_F_FLUSH`: `fs_sync` must fail, so the run
/// must fail and never rename an unsynced temp over `/workout`.
#[test_case]
fn r3_no_flush_device_fails_closed() {
    let elf = elf();
    seed_old();
    fault::reset_counters();
    fault::no_flush(true);
    let (st, m) = run_app(&elf);
    let refused = fault::refused();
    fault::clear();
    reboot();
    let seen = classify(get(OUT).as_deref());
    let tmp_left = fat::has_name(TMP);
    let recovered = clean_run_is_golden(&elf);
    assert!(is_fail(st, &m, FAIL_IO), "no-flush run must print work: fail reason=io and exit 1");
    assert!(refused > 0, "the flush must have been refused");
    assert_eq!(seen, Seen::Old, "no-flush run must keep the previous /workout");
    assert!(!tmp_left, "a failed run removes its /worktmp");
    assert!(recovered);
    println!("workfault: no-flush status=1 marker=io workout=old worktmp=gone");
}

/// R3 criterion 1 (whole-run input failures that fit `FILE_MAX`).
#[test_case]
fn r3_missing_and_empty_input_fail_closed() {
    let elf = elf();
    seed_old();
    assert!(fat::rename(IN, IN_SAVE).is_ok(), "park /workin");
    reboot();
    let (st1, m1) = run_app(&elf);
    reboot();
    let seen1 = classify(get(OUT).as_deref());
    let tmp1 = fat::has_name(TMP);
    let empty_ok = match fat::create(IN) {
        Ok(fd) => fat::close(fd).is_ok(),
        Err(_) => false,
    };
    let (st2, m2) = run_app(&elf);
    reboot();
    let seen2 = classify(get(OUT).as_deref());
    let tmp2 = fat::has_name(TMP);
    let _ = fat::unlink(IN);
    assert!(fat::rename(IN_SAVE, IN).is_ok(), "restore /workin");
    reboot();
    let recovered = clean_run_is_golden(&elf);
    assert!(is_fail(st1, &m1, FAIL_MISSING), "missing /workin");
    assert!(empty_ok, "create empty /workin");
    assert!(is_fail(st2, &m2, FAIL_EMPTY), "empty /workin");
    assert_eq!((seen1, seen2), (Seen::Old, Seen::Old), "input failures keep the previous /workout");
    assert!(!tmp1, "missing-input run leaves no /worktmp");
    assert!(!tmp2, "empty-input run leaves no /worktmp");
    assert!(recovered);
    println!("workfault: input missing=input_missing empty=input_empty workout=old worktmp=gone");
}

// ---------------------------------------------------------------------------
// ADR-114 R3b: read I/O errors during the work app run.
// ---------------------------------------------------------------------------

fn class_char(c: u64) -> char {
    match c {
        1 => 'f', // FAT (metadata)
        2 => 'd', // root directory (dirents)
        3 => 'c', // data clusters
        _ => 'o', // boot sector / other
    }
}

fn tok(m: &[u8]) -> &'static str {
    match m {
        FAIL_IO => "io",
        FAIL_MISSING => "input_missing",
        FAIL_EMPTY => "input_empty",
        _ if m.starts_with(b"work: ok ") => "ok",
        _ if m.starts_with(b"work: fail ") => "other-fail",
        _ => "other",
    }
}

/// Count the primary-disk reads one clean run makes (then undo it).
fn count_reads(elf: &[u8]) -> u64 {
    fault::undo_begin();
    fault::clear();
    fault::fail_read_once(u64::MAX - 1); // arm counting, never hit
    fault::reset_read_counters();
    let (st, m) = run_app(elf);
    let r = fault::reads();
    fault::clear();
    reboot();
    let got = classify(get(OUT).as_deref());
    assert!(fault::undo_restore());
    reboot();
    assert!(is_ok_run(st, &m), "control run must succeed");
    assert_eq!(got, Seen::New);
    r
}

struct ReadOutcome {
    status: Option<u64>,
    marker: Vec<u8>,
    refused: u64,
    class: u64,
    seen: Seen,
    tmp_left: bool,
    recovered: bool,
    restored: bool,
}

fn read_fault_run(elf: &[u8], k: u64, sticky: bool) -> ReadOutcome {
    fault::undo_begin();
    fault::clear();
    if sticky {
        fault::fail_reads_from(k);
    } else {
        fault::fail_read_once(k);
    }
    fault::reset_read_counters();
    let (status, marker) = run_app(elf);
    let refused = fault::read_refused();
    let class = fault::read_fail_class();
    fault::clear();
    reboot();
    let seen = classify(get(OUT).as_deref());
    let tmp_left = fat::has_name(TMP);
    let recovered = clean_run_is_golden(elf);
    let restored = fault::undo_restore();
    reboot();
    ReadOutcome { status, marker, refused, class, seen, tmp_left, recovered, restored }
}

/// Count live root dirents named `WORKOUT` (duplicates are damage).
fn workout_dirents() -> usize {
    let mut b = [0u8; 512];
    let g = |o: u64, b: &mut [u8; 512]| crate::virtio::read_sector(o, b);
    if !g(0, &mut b) {
        return usize::MAX;
    }
    let reserved = u16::from_le_bytes([b[14], b[15]]) as u64;
    let fats = b[16] as u64;
    let root_ents = u16::from_le_bytes([b[17], b[18]]) as u64;
    let fat_sz = u16::from_le_bytes([b[22], b[23]]) as u64;
    let root = reserved + fats * fat_sz;
    let mut n = 0;
    for s in 0..(root_ents * 32 + 511) / 512 {
        if !g(root + s, &mut b) {
            return usize::MAX;
        }
        for i in 0..16 {
            let e = &b[i * 32..i * 32 + 32];
            if e[0] == 0 {
                return n;
            }
            if e[0] != 0xE5 && &e[0..11] == b"WORKOUT    " {
                n += 1;
            }
        }
    }
    n
}

struct SweepTally {
    io_old: u64,
    io_new: u64,
    missing: u64,
    tmp_left: u64,
}

/// One read-error sweep. `sticky`: refuse read `k` and every later read;
/// otherwise refuse only read `k`. Checks, for every `k` in `0..r`:
/// - the injected read was really refused;
/// - exit 1 and exactly `work: fail reason=io`, including a read error while
///   opening `/workin` (user decision, 2026-12-16 13:05 CET: `fs_open`
///   returns `u64::MAX` for a read error, so the app reports `io`; a truly
///   missing `/workin` stays `input_missing`);
/// - never `work: ok` / exit 0;
/// - `/workout` byte for byte the old or the golden new file, and exactly one
///   live `WORKOUT` dirent;
/// - a clean re-run gives the golden `/workout` and no `/worktmp`.
fn read_sweep(elf: &[u8], r: u64, sticky: bool) -> SweepTally {
    let mut t = SweepTally { io_old: 0, io_new: 0, missing: 0, tmp_left: 0 };
    for k in 0..r {
        let o = read_fault_run(elf, k, sticky);
        let names = workout_dirents();
        let io = is_fail(o.status, &o.marker, FAIL_IO);
        // A read fault must never be reported as a missing input: any
        // `input_missing` marker fails the sweep.
        let missing = false;
        let good = o.refused > 0
            && (io || missing)
            && (o.seen == Seen::Old || o.seen == Seen::New)
            && names == 1
            && o.recovered
            && o.restored;
        if !good {
            println!(
                "workfault: read-sweep FAIL {} k={} of {} status={:?} marker={} refused={} class={} seen={:?} workout_dirents={} recovered={} restored={}",
                if sticky { "sticky" } else { "once" },
                k, r, o.status, tok(&o.marker), o.refused, class_char(o.class), o.seen, names, o.recovered, o.restored
            );
            panic!("ADR-114 R3b read sweep not fail-closed");
        }
        if missing {
            t.missing += 1;
        } else if o.seen == Seen::Old {
            t.io_old += 1;
        } else {
            t.io_new += 1;
        }
        if o.tmp_left {
            t.tmp_left += 1;
        }
    }
    t
}

/// Negative control for the read injector: with read 0 refused, opening
/// `/workin` must fail to find it.
#[test_case]
fn r3b_read_injector_really_refuses() {
    fault::clear();
    fault::fail_read_once(0);
    fault::reset_read_counters();
    let opened = fat::open(IN).is_ok();
    let refused = fault::read_refused();
    fault::clear();
    let opened_after = fat::open(IN).map(|fd| fat::close(fd).is_ok()).unwrap_or(false);
    assert!(!opened, "a refused read must make the lookup fail");
    assert!(refused > 0, "the injector must have refused a read");
    assert!(opened_after, "after clearing, /workin opens again");
    println!("workfault: read injector refused={} opened=0 reopened=1", refused);
}

/// ADR-114 R3b: fail one virtio-blk read of the run, for every read the run
/// makes (250 today).
#[test_case]
fn r3b_read_error_once_sweep_fails_closed() {
    let elf = elf();
    seed_old();
    let r = count_reads(&elf);
    assert!(r > 0);
    let t = read_sweep(&elf, r, false);
    assert_eq!(t.io_old + t.io_new + t.missing, r);
    assert!(clean_run_is_golden(&elf));
    println!(
        "workfault: read-once-sweep reads={} faults={} io_old={} io_new={} missing_old={} ok=0 dup=0 tmp_left={} recovered={}",
        r, r, t.io_old, t.io_new, t.missing, t.tmp_left, r
    );
}

/// ADR-114 R3b: fail read `k` and every later read (a disk that stays bad),
/// for every `k`.
#[test_case]
fn r3b_read_error_sticky_sweep_fails_closed() {
    let elf = elf();
    seed_old();
    let r = count_reads(&elf);
    assert!(r > 0);
    let t = read_sweep(&elf, r, true);
    assert_eq!(t.io_old + t.io_new + t.missing, r);
    assert!(clean_run_is_golden(&elf));
    println!(
        "workfault: read-sticky-sweep reads={} faults={} io_old={} io_new={} missing_old={} ok=0 dup=0 tmp_left={} recovered={}",
        r, r, t.io_old, t.io_new, t.missing, t.tmp_left, r
    );
}

/// ADR-114 R3b (user, 2026-12-16 13:05 CET): the kernel `fs_open` lookup
/// reports a read error as `BadHandle` (EL0 sees `u64::MAX`), a missing name
/// as `Missing` (EL0 sees 0), and a present name opens.
#[test_case]
fn r3b_open_tells_read_error_from_missing() {
    fault::clear();
    assert_eq!(fat::open("/nosuch"), Err(crate::vfs::FsError::Missing));
    let present = fat::open(IN);
    assert!(present.is_ok());
    if let Ok(fd) = present {
        let _ = fat::close(fd);
    }
    fault::fail_read_once(0);
    fault::reset_read_counters();
    let r = fat::open(IN);
    let refused = fault::read_refused();
    fault::clear();
    assert_eq!(r, Err(crate::vfs::FsError::BadHandle), "read error must not look like missing");
    assert!(refused > 0);
    println!("workfault: open read-error=io missing=missing present=fd");
}

/// ADR-114 R3c: the pending-SError hard stop must never fire without an
/// SError. In a plain QEMU boot `ISR_EL1.A` is clear, and a full work app
/// run passes every public-SVC check and the el0-return check (a false
/// positive would park here). The positive side (a **virtual SError** from
/// the ADR-111 EL2 shim at every SVC of the run) is the opt-in
/// `scripts/workapp-vserror-smoke.sh`; this test cannot raise one.
#[test_case]
fn r3c_no_false_serror_stop() {
    use crate::exception::classify_serror as c;
    fault::clear();
    assert!(!crate::exception::serror_pending(), "no SError may be pending in a plain boot");
    let bytes = elf();
    assert!(clean_run_is_golden(&bytes), "clean run through every SVC check must stay golden");
    assert!(!crate::exception::serror_pending());
    assert!(!crate::syscall::app_killed(), "a clean run must not be killed");
    // Choice 1 = B classification (DFSC 0x11, IDS 0): CE/UEO/UER contain; the rest park.
    assert_eq!((c(0x1811), c(0x0811), c(0x0c11)), (Some("ce"), Some("ueo"), Some("uer")));
    for iss in [0x0011u64, 0x0411, 0x1000c11, 0x0c10, 0x1c11, 0x1411] {
        assert_eq!(c(iss), None, "syndrome {:#x} must park", iss);
    }
    println!("workfault: serror-pending idle=0 clean-run=golden killed=0 classify=contain:ce,ueo,uer park:uc,ueu,ids,dfsc");
}

const FAIL_OUT_BIG: &[u8] = b"work: fail reason=output_too_big\n";

/// Scan FAT16 tables directly via raw virtio-blk reads: returns
/// (free_clusters, fat1_equals_fat2). Used by R3d leak checks.
fn fat_free_and_mirror() -> (u32, bool) {
    const SECTOR: usize = 512;
    let mut bpb = [0u8; SECTOR];
    assert!(crate::virtio::read_sector(0, &mut bpb), "read FAT16 BPB");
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
        assert!(crate::virtio::read_sector(reserved + s, &mut s1), "read FAT1");
        if fats >= 2 {
            assert!(
                crate::virtio::read_sector(reserved + fat_sz + s, &mut s2),
                "read FAT2"
            );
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

fn write_repeated_records(path: &str, count: usize) -> bool {
    const LINE: &[u8] = b"1,0\n";
    let _ = fat::unlink(path);
    let Ok(fd) = fat::create(path) else {
        return false;
    };
    let mut chunk = [0u8; 512];
    for i in 0..(512 / LINE.len()) {
        chunk[i * 4..i * 4 + 4].copy_from_slice(LINE);
    }
    let mut left = count * LINE.len();
    let mut ok = true;
    while left > 0 {
        let take = core::cmp::min(512, left);
        ok &= fat::write(fd, &chunk[..take]) == Ok(take);
        left -= take;
    }
    fat::close(fd).is_ok() && ok
}

/// ADR-114 R3d (memory exhaustion, part 1): oversized ELF images (> 8 load
/// segments or > 8 load pages) are refused with ParseError::TooManyLoads,
/// allocate zero physical frames, never ERET, and leave the loader healthy
/// for a subsequent golden /workapp run.
#[test_case]
fn r3d_oversized_elf_rejected_too_many_loads() {
    use crate::loader::{
        build_oversized_elf_pages, build_oversized_elf_segs, plan_pages_count, run_image_status,
        ParseError,
    };
    fault::clear();
    let bytes = elf();
    assert!(clean_run_is_golden(&bytes), "warm-up golden run");
    let before_bump = crate::frame::bump_next();

    let segs9 = build_oversized_elf_segs(9);
    assert_eq!(plan_pages_count(&segs9), Err(ParseError::TooManyLoads));
    assert_eq!(run_image_status(&segs9), None);
    drop(segs9);

    let pages9 = build_oversized_elf_pages(1, 9, false);
    assert_eq!(plan_pages_count(&pages9), Err(ParseError::TooManyLoads));
    assert_eq!(run_image_status(&pages9), None);
    drop(pages9);

    let multi3x3 = build_oversized_elf_pages(3, 3, false);
    assert_eq!(plan_pages_count(&multi3x3), Err(ParseError::TooManyLoads));
    assert_eq!(run_image_status(&multi3x3), None);
    drop(multi3x3);

    drop(bytes);
    let filesz9 = build_oversized_elf_pages(1, 9, true);
    assert_eq!(plan_pages_count(&filesz9), Err(ParseError::TooManyLoads));
    assert_eq!(run_image_status(&filesz9), None);
    drop(filesz9);

    assert_eq!(
        crate::frame::bump_next(),
        before_bump,
        "TooManyLoads rejections must allocate 0 frames"
    );
    assert!(!crate::el0::is_active());
    assert_eq!(crate::vfs::handle_masks(), (0, 0));
    let bytes = elf();
    assert!(
        clean_run_is_golden(&bytes),
        "golden /workapp must still run after TooManyLoads rejections"
    );
    println!(
        "workfault: mem-exhaust too-many-loads segs9=TooManyLoads pages9=TooManyLoads multi3x3=TooManyLoads filesz9=TooManyLoads frames_leaked=0 recovered=1"
    );
}

/// ADR-114 R3d (memory exhaustion, part 2): valid /workin (<= 64 KiB)
/// whose expanded output would exceed FILE_MAX (65,536 B) -- both mid-stream
/// (7,282 records -> 65,538 B) and at the exact trailer boundary (7,281
/// records -> 65,529 B + 19 B trailer = 65,548 B) -- fails closed with
/// work: fail reason=output_too_big, exit 1, previous /workout untouched,
/// /worktmp removed, zero leaks, and clean golden recovery.
#[test_case]
fn r3d_output_too_big_fails_closed() {
    fault::clear();
    let bytes = elf();
    assert!(clean_run_is_golden(&bytes), "warm-up golden run");
    let before_bump = crate::frame::bump_next();
    let (base_free, base_mirror) = fat_free_and_mirror();
    assert!(base_mirror, "FAT1/FAT2 mirror must start intact");

    let _ = fat::unlink(IN_SAVE);
    assert_eq!(fat::rename(IN, IN_SAVE), Ok(()));
    assert!(put(OUT, OLD), "seed previous /workout");

    assert!(write_repeated_records(IN, 7282), "write 7282-record /workin");
    let (st_a, m_a) = run_app(&bytes);
    reboot();
    assert!(
        is_fail(st_a, &m_a, FAIL_OUT_BIG),
        "mid-stream overflow must report output_too_big"
    );
    assert_eq!(get(OUT).as_deref(), Some(OLD), "previous /workout must stay intact");
    assert!(!fat::has_name(TMP), "/worktmp must be removed after output_too_big");

    assert!(write_repeated_records(IN, 7281), "write 7281-record /workin");
    let (st_b, m_b) = run_app(&bytes);
    reboot();
    assert!(
        is_fail(st_b, &m_b, FAIL_OUT_BIG),
        "trailer-boundary overflow must report output_too_big"
    );
    assert_eq!(get(OUT).as_deref(), Some(OLD), "previous /workout must stay intact");
    assert!(!fat::has_name(TMP), "/worktmp must be removed after trailer overflow");

    assert_eq!(fat::unlink(IN), Ok(()));
    assert_eq!(fat::rename(IN_SAVE, IN), Ok(()));
    assert!(clean_run_is_golden(&bytes), "clean recovery after output_too_big");
    let (end_free, end_mirror) = fat_free_and_mirror();
    assert!(end_mirror, "FAT1/FAT2 mirror must remain intact");
    assert_eq!(end_free, base_free, "0 FAT16 clusters leaked");
    assert_eq!(crate::frame::bump_next(), before_bump, "0 frames leaked");
    assert_eq!(crate::vfs::handle_masks(), (0, 0), "0 VFS handles leaked");
    println!(
        "workfault: mem-exhaust output-too-big stream=output_too_big trailer=output_too_big workout=old worktmp=gone leaks=0 recovered=1"
    );
}

/// ADR-114 R3d (memory exhaustion, part 3): lines far longer than the app
/// fixed LINE_MAX = 20 buffer (21 B, 1,200 B spanning 3 x 512 B IO_MAX
/// chunks, and a 700 B truncated final line with no newline) never overflow
/// the app fixed buffers or stack: each is cleanly rejected while valid
/// records around them produce the exact expected output.
#[test_case]
fn r3d_overlong_lines_bounded_and_rejected() {
    fault::clear();
    let bytes = elf();
    assert!(clean_run_is_golden(&bytes), "warm-up golden run");
    let before_bump = crate::frame::bump_next();
    let (base_free, base_mirror) = fat_free_and_mirror();
    assert!(base_mirror);

    let _ = fat::unlink(IN_SAVE);
    assert_eq!(fat::rename(IN, IN_SAVE), Ok(()));
    assert!(put(OUT, OLD));

    let mut payload = Vec::new();
    payload.extend_from_slice(b"1,42\n");
    payload.extend_from_slice(b"12345678,-21474836480\n");
    payload.resize(payload.len() + 1200, b'9');
    payload.push(b'\n');
    payload.extend_from_slice(b"2,-7\n");
    payload.resize(payload.len() + 700, b'7');

    let _ = fat::unlink(IN);
    let fd = fat::create(IN).expect("create overlong /workin");
    for c in payload.chunks(512) {
        assert_eq!(fat::write(fd, c), Ok(c.len()));
    }
    assert_eq!(fat::close(fd), Ok(()));

    let (st, m) = run_app(&bytes);
    reboot();
    let want_prefix = b"work: ok records=2 rejected=3 ticks=";
    assert_eq!(st, Some(0), "overlong-line run must exit 0");
    assert!(
        m.starts_with(want_prefix)
            && m.ends_with(b"\n")
            && m.len() > want_prefix.len() + 1
            && m[want_prefix.len()] != b'0'
            && m[want_prefix.len()..m.len() - 1]
                .iter()
                .all(|c| c.is_ascii_digit()),
        "unexpected marker for overlong-line run"
    );
    let want_out = b"1,42,f27a\n2,-7,80e8\nok=2 rejected=3\n";
    assert_eq!(get(OUT).as_deref(), Some(want_out.as_slice()));
    assert!(!fat::has_name(TMP), "/worktmp must be gone");

    assert_eq!(fat::unlink(IN), Ok(()));
    assert_eq!(fat::rename(IN_SAVE, IN), Ok(()));
    assert!(clean_run_is_golden(&bytes), "clean recovery after overlong lines");
    let (end_free, end_mirror) = fat_free_and_mirror();
    assert!(end_mirror);
    assert_eq!(end_free, base_free, "0 FAT16 clusters leaked");
    assert_eq!(crate::frame::bump_next(), before_bump, "0 frames leaked");
    assert_eq!(crate::vfs::handle_masks(), (0, 0), "0 VFS handles leaked");
    println!(
        "workfault: mem-exhaust overlong-lines valid=2 rejected=3 max_line=1200 worktmp=gone leaks=0 recovered=1"
    );
}

/// ADR-114 R3e (R3.3, part 1): deliberate bad-pointer data aborts (load and
/// store) in a loader-launched EL0 app record exact (esr, elr, far), tear
/// the app down with zero leaked frames or VFS handles, keep /workout
/// intact, and leave the kernel healthy so both /hello and /workapp
/// complete cleanly afterwards.
#[test_case]
fn r3e_app_crash_data_abort_survives() {
    fault::clear();
    let bytes = elf();
    assert!(clean_run_is_golden(&bytes), "warm-up golden run");
    drop(bytes);
    let before_bump = crate::frame::bump_next();
    assert!(put(OUT, OLD), "seed previous /workout");

    let load_elf = crate::loader::build_dabort_elf(0x1234, false);
    assert_eq!(
        crate::loader::run_image_status(&load_elf),
        None,
        "bad-pointer load app must not exit cleanly"
    );
    assert!(syscall::app_killed(), "bad-pointer load must mark app killed");
    assert!(!crate::el0::is_active(), "active EL0 state must be cleared");
    let (esr_l, elr_l, far_l) =
        crate::el0::last_app_fault().expect("kernel must record (esr, elr, far) on load fault");
    assert_eq!((esr_l >> 26) & 0x3f, 0x24, "expected lower-EL DABORT EC=0x24");
    assert_eq!((esr_l >> 6) & 1, 0, "expected load WnR=0");
    assert_eq!(elr_l, crate::paging::EL0_PAGE + 4, "expected exact faulting ELR");
    assert_eq!(far_l, 0x1234, "expected exact faulting FAR");
    drop(load_elf);

    let store_elf = crate::loader::build_dabort_elf(0x2345, true);
    assert_eq!(
        crate::loader::run_image_status(&store_elf),
        None,
        "bad-pointer store app must not exit cleanly"
    );
    assert!(syscall::app_killed(), "bad-pointer store must mark app killed");
    assert!(!crate::el0::is_active(), "active EL0 state must be cleared");
    let (esr_s, elr_s, far_s) =
        crate::el0::last_app_fault().expect("kernel must record (esr, elr, far) on store fault");
    assert_eq!((esr_s >> 26) & 0x3f, 0x24, "expected lower-EL DABORT EC=0x24");
    assert_eq!((esr_s >> 6) & 1, 1, "expected store WnR=1");
    assert_eq!(elr_s, crate::paging::EL0_PAGE + 4, "expected exact faulting ELR");
    assert_eq!(far_s, 0x2345, "expected exact faulting FAR");
    drop(store_elf);

    assert_eq!(crate::frame::bump_next(), before_bump, "0 physical frames leaked");
    assert_eq!(crate::vfs::handle_masks(), (0, 0), "0 VFS handles leaked");
    assert_eq!(get(OUT).as_deref(), Some(OLD), "previous /workout must stay intact");

    let hello = crate::loader::hello_elf().expect("FAT /hello must exist");
    assert!(
        crate::loader::run_image(&hello),
        "independent /hello app must survive after data-abort crashes"
    );
    assert!(
        crate::el0::last_app_fault().is_none(),
        "clean /hello run must have no app fault recorded"
    );
    drop(hello);

    let bytes = elf();
    assert!(
        clean_run_is_golden(&bytes),
        "golden /workapp must survive after data-abort crashes"
    );
    drop(bytes);
    assert_eq!(crate::frame::bump_next(), before_bump, "0 physical frames leaked after recovery");
    assert_eq!(crate::vfs::handle_masks(), (0, 0), "0 VFS handles leaked after recovery");
    println!(
        "workfault: app-crash dabort load_ec={:#x} load_far={:#x} store_ec={:#x} store_far={:#x} leaks=0 hello_ok=1 workapp_ok=1",
        (esr_l >> 26) & 0x3f,
        far_l,
        (esr_s >> 26) & 0x3f,
        far_s
    );
}

/// ADR-114 R3e (R3.3, part 2): deliberate BRK #0x42 in a loader-launched EL0
/// app records exact esr (EC=0x3c, imm16=0x42) and elr, tears the app down
/// without parking the kernel, leaks zero frames/handles, and lets both
/// /hello and /workapp complete cleanly afterwards.
#[test_case]
fn r3e_app_crash_brk_survives() {
    fault::clear();
    let bytes = elf();
    assert!(clean_run_is_golden(&bytes), "warm-up golden run");
    drop(bytes);
    let before_bump = crate::frame::bump_next();
    assert!(put(OUT, OLD), "seed previous /workout");

    let brk_elf = crate::loader::build_brk_elf(0x42);
    assert_eq!(
        crate::loader::run_image_status(&brk_elf),
        None,
        "BRK app must not exit cleanly"
    );
    assert!(syscall::app_killed(), "BRK must mark app killed");
    assert!(!crate::el0::is_active(), "active EL0 state must be cleared");
    let (esr, elr, _far) =
        crate::el0::last_app_fault().expect("kernel must record (esr, elr, far) on BRK");
    assert_eq!((esr >> 26) & 0x3f, 0x3c, "expected lower-EL BRK EC=0x3c");
    assert_eq!(esr & 0xffff, 0x42, "expected BRK imm16=0x42");
    assert_eq!(elr, crate::paging::EL0_PAGE + 4, "expected exact BRK ELR");
    drop(brk_elf);

    assert_eq!(crate::frame::bump_next(), before_bump, "0 physical frames leaked");
    assert_eq!(crate::vfs::handle_masks(), (0, 0), "0 VFS handles leaked");
    assert_eq!(get(OUT).as_deref(), Some(OLD), "previous /workout must stay intact");

    let hello = crate::loader::hello_elf().expect("FAT /hello must exist");
    assert!(
        crate::loader::run_image(&hello),
        "independent /hello app must survive after BRK crash"
    );
    assert!(crate::el0::last_app_fault().is_none());
    drop(hello);

    let bytes = elf();
    assert!(
        clean_run_is_golden(&bytes),
        "golden /workapp must survive after BRK crash"
    );
    drop(bytes);
    assert_eq!(crate::frame::bump_next(), before_bump, "0 physical frames leaked after recovery");
    assert_eq!(crate::vfs::handle_masks(), (0, 0), "0 VFS handles leaked after recovery");
    println!(
        "workfault: app-crash brk ec={:#x} imm={:#x} elr={:#x} leaks=0 hello_ok=1 workapp_ok=1",
        (esr >> 26) & 0x3f,
        esr & 0xffff,
        elr
    );
}

/// ADR-114 R3e (R3.3, part 3): an EL0 app that opens /worktmp, writes
/// partial bytes, leaves the FAT16 handle open, and crashes with a data abort
/// has its open VFS handle released and its pages torn down; /workout stays
/// intact, /hello succeeds, and /workapp cleans up /worktmp and writes
/// the golden /workout with zero leaked clusters, handles, or frames.
#[test_case]
fn r3e_app_crash_mid_run_releases_handles_and_recovers() {
    fault::clear();
    let bytes = elf();
    assert!(clean_run_is_golden(&bytes), "warm-up golden run");
    drop(bytes);
    let before_bump = crate::frame::bump_next();
    let (base_free, base_mirror) = fat_free_and_mirror();
    assert!(base_mirror, "FAT1/FAT2 mirror must start intact");
    assert!(put(OUT, OLD), "seed previous /workout");

    let mid_elf = crate::loader::build_open_write_then_dabort_elf(0x5678);
    assert_eq!(
        crate::loader::run_image_status(&mid_elf),
        None,
        "mid-run crashing app must not exit cleanly"
    );
    assert!(syscall::app_killed(), "mid-run crash must mark app killed");
    assert!(!crate::el0::is_active());
    let (esr, elr, far) =
        crate::el0::last_app_fault().expect("kernel must record (esr, elr, far) on mid-run crash");
    assert_eq!((esr >> 26) & 0x3f, 0x24, "expected lower-EL DABORT EC=0x24");
    assert_eq!((esr >> 6) & 1, 1, "expected store WnR=1");
    assert_eq!(elr, crate::paging::EL0_PAGE + 8 * 4, "expected exact faulting ELR (+0x20)");
    assert_eq!(far, 0x5678, "expected exact faulting FAR");
    drop(mid_elf);

    assert_eq!(crate::vfs::handle_masks(), (0, 0), "open /worktmp handle must be released");
    assert_eq!(crate::frame::bump_next(), before_bump, "0 physical frames leaked");
    assert_eq!(get(OUT).as_deref(), Some(OLD), "previous /workout must stay intact");
    assert!(fat::has_name(TMP), "crashing app must have created /worktmp before faulting");

    let hello = crate::loader::hello_elf().expect("FAT /hello must exist");
    assert!(
        crate::loader::run_image(&hello),
        "independent /hello app must survive after mid-run crash"
    );
    drop(hello);

    let bytes = elf();
    assert!(
        clean_run_is_golden(&bytes),
        "golden /workapp must recover from stale /worktmp after mid-run crash"
    );
    drop(bytes);
    assert!(!fat::has_name(TMP), "/worktmp must be gone after golden recovery");
    let (end_free, end_mirror) = fat_free_and_mirror();
    assert!(end_mirror, "FAT1/FAT2 mirror must remain intact");
    assert_eq!(end_free, base_free, "0 FAT16 clusters leaked");
    assert_eq!(crate::frame::bump_next(), before_bump, "0 physical frames leaked after recovery");
    assert_eq!(crate::vfs::handle_masks(), (0, 0), "0 VFS handles leaked after recovery");
    println!(
        "workfault: app-crash mid-run ec={:#x} far={:#x} handles_leaked=0 frames_leaked=0 workout=old hello_ok=1 workapp_ok=1",
        (esr >> 26) & 0x3f,
        far
    );
}

/// ADR-114 R4b (part 1): per-app concurrent handle quota (default max = 2,
/// spanning both FAT16 and memfs) refuses a 3rd concurrent open cleanly
/// without crashing or leaking handles, allows opening again after closing
/// one handle, and lets /hello and /workapp complete cleanly afterwards.
#[test_case]
fn r4b_handle_quota_enforced_and_survives() {
    fault::clear();
    let bytes = elf();
    assert!(clean_run_is_golden(&bytes), "warm-up golden run");
    drop(bytes);
    let before_bump = crate::frame::bump_next();
    assert!(put(OUT, OLD), "seed previous /workout");

    let app = crate::loader::build_handle_quota_elf();
    assert_eq!(
        crate::loader::run_image_status(&app),
        Some(0),
        "handle-quota app must observe 2 ok, 3rd refused, close ok, reopen ok, exit 0"
    );
    assert_eq!(
        syscall::app_handle_limit_hits(),
        1,
        "kernel must record exactly 1 handle-quota refusal"
    );
    assert!(!syscall::app_killed(), "handle refusal must not kill the app");
    assert!(!crate::el0::is_active());
    drop(app);

    assert_eq!(crate::vfs::handle_masks(), (0, 0), "0 VFS handles leaked");
    assert_eq!(crate::frame::bump_next(), before_bump, "0 physical frames leaked");
    assert_eq!(get(OUT).as_deref(), Some(OLD), "previous /workout must stay intact");

    let hello = crate::loader::hello_elf().expect("FAT /hello must exist");
    assert!(
        crate::loader::run_image(&hello),
        "independent /hello app must survive after handle-quota test"
    );
    drop(hello);

    let bytes = elf();
    assert!(
        clean_run_is_golden(&bytes),
        "golden /workapp must survive after handle-quota test"
    );
    drop(bytes);
    assert_eq!(crate::vfs::handle_masks(), (0, 0), "0 VFS handles leaked after recovery");
    assert_eq!(crate::frame::bump_next(), before_bump, "0 physical frames leaked after recovery");
    println!(
        "workfault: r4b-limit handles max={} refused={} reopen_ok=1 leaks=0 hello_ok=1 workapp_ok=1",
        crate::loader::DEFAULT_APP_MAX_HANDLES,
        1
    );
}

/// ADR-114 R4b (part 2): explicit per-app total page/frame budget
/// (complementary to R3d TooManyLoads) accepts images within budget, rejects
/// over-budget images before allocating any frame (0 leaked frames), and lets
/// /hello and /workapp complete cleanly afterwards.
#[test_case]
fn r4b_page_quota_enforced_and_survives() {
    fault::clear();
    let bytes = elf();
    assert!(clean_run_is_golden(&bytes), "warm-up golden run");
    drop(bytes);
    let before_bump = crate::frame::bump_next();
    assert!(put(OUT, OLD), "seed previous /workout");

    let app2 = crate::loader::build_exit_zero_elf(false); // 1 XO + 1 stack = 2 frames
    let app3 = crate::loader::build_exit_zero_elf(true); // 1 RO + 1 XO + 1 stack = 3 frames

    let lim2 = crate::loader::AppLimits {
        max_pages: 2,
        ..crate::loader::AppLimits::default_limits()
    };
    assert_eq!(
        crate::loader::run_image_status_with_limits(&app2, lim2),
        Some(0),
        "2-frame app must fit under max_pages=2"
    );
    assert!(crate::loader::last_page_limit().is_none());
    assert_eq!(crate::frame::bump_next(), before_bump, "0 frames leaked after 2-frame run");

    assert_eq!(
        crate::loader::run_image_status_with_limits(&app3, lim2),
        None,
        "3-frame app must be rejected under max_pages=2"
    );
    assert_eq!(
        crate::loader::last_page_limit(),
        Some((3, 2)),
        "loader must record need=3 max=2 page-quota refusal"
    );
    assert_eq!(crate::frame::bump_next(), before_bump, "0 frames leaked on page-quota refusal");

    assert_eq!(
        crate::loader::run_image_status(&app3),
        Some(0),
        "3-frame app must fit under default max_pages=3"
    );
    assert!(crate::loader::last_page_limit().is_none());

    let lim1 = crate::loader::AppLimits {
        max_pages: 1,
        ..crate::loader::AppLimits::default_limits()
    };
    assert_eq!(
        crate::loader::run_image_status_with_limits(&app2, lim1),
        None,
        "2-frame app must be rejected under max_pages=1"
    );
    assert_eq!(
        crate::loader::last_page_limit(),
        Some((2, 1)),
        "loader must record need=2 max=1 page-quota refusal"
    );
    drop(app2);
    drop(app3);

    assert_eq!(crate::frame::bump_next(), before_bump, "0 physical frames leaked");
    assert_eq!(crate::vfs::handle_masks(), (0, 0), "0 VFS handles leaked");
    assert_eq!(get(OUT).as_deref(), Some(OLD), "previous /workout must stay intact");

    let hello = crate::loader::hello_elf().expect("FAT /hello must exist");
    assert!(
        crate::loader::run_image(&hello),
        "independent /hello app must survive after page-quota refusals"
    );
    drop(hello);

    let bytes = elf();
    assert!(
        clean_run_is_golden(&bytes),
        "golden /workapp must survive after page-quota refusals"
    );
    drop(bytes);
    assert_eq!(crate::frame::bump_next(), before_bump, "0 physical frames leaked after recovery");
    assert_eq!(crate::vfs::handle_masks(), (0, 0), "0 VFS handles leaked after recovery");
    println!(
        "workfault: r4b-limit pages fit2=1 reject3_at2=1 fit3_at3=1 reject2_at1=1 frames_leaked=0 hello_ok=1 workapp_ok=1"
    );
}

/// ADR-114 R4b (part 3): per-app lower-EL CNTP timer CPU budget preempts both
/// a pure infinite-loop app and a mid-run runaway app holding an open /worktmp
/// FAT16 handle, tears down frames and handles with 0 leaks, keeps previous
/// /workout intact, and lets /hello and golden /workapp complete cleanly.
#[test_case]
fn r4b_cpu_budget_preempts_runaway_and_survives() {
    fault::clear();
    let bytes = elf();
    assert!(clean_run_is_golden(&bytes), "warm-up golden run");
    drop(bytes);
    let before_bump = crate::frame::bump_next();
    let (base_free, base_mirror) = fat_free_and_mirror();
    assert!(base_mirror, "FAT1/FAT2 mirror must start intact");
    assert!(put(OUT, OLD), "seed previous /workout");

    let cpu_lim = crate::loader::AppLimits {
        max_cpu_ticks: 4,
        ..crate::loader::AppLimits::default_limits()
    };

    let spin_elf = crate::loader::build_spin_loop_elf();
    assert_eq!(
        crate::loader::run_image_status_with_limits(&spin_elf, cpu_lim),
        None,
        "infinite-loop app must be preempted by CPU budget"
    );
    assert!(syscall::app_killed(), "CPU preemption must mark app killed");
    assert!(!crate::el0::is_active(), "active EL0 state must be cleared");
    let (spin_used, spin_max, spin_elr) = crate::el0::last_app_cpu_limit()
        .expect("kernel must record (ticks, max, elr) on CPU preemption");
    assert_eq!(spin_used, 4);
    assert_eq!(spin_max, 4);
    assert_eq!(spin_elr, crate::paging::EL0_PAGE + 4, "expected exact spin ELR");
    drop(spin_elf);

    assert_eq!(crate::frame::bump_next(), before_bump, "0 physical frames leaked after spin");
    assert_eq!(crate::vfs::handle_masks(), (0, 0), "0 VFS handles leaked after spin");

    let mid_spin_elf = crate::loader::build_open_write_then_spin_elf();
    assert_eq!(
        crate::loader::run_image_status_with_limits(&mid_spin_elf, cpu_lim),
        None,
        "mid-run runaway app must be preempted by CPU budget"
    );
    assert!(syscall::app_killed(), "mid-run CPU preemption must mark app killed");
    assert!(!crate::el0::is_active());
    let (mid_used, mid_max, mid_elr) = crate::el0::last_app_cpu_limit()
        .expect("kernel must record (ticks, max, elr) on mid-run CPU preemption");
    assert_eq!(mid_used, 4);
    assert_eq!(mid_max, 4);
    assert_eq!(mid_elr, crate::paging::EL0_PAGE + 7 * 4, "expected exact mid-run spin ELR");
    drop(mid_spin_elf);

    assert_eq!(crate::vfs::handle_masks(), (0, 0), "open /worktmp handle must be released");
    assert_eq!(crate::frame::bump_next(), before_bump, "0 physical frames leaked after mid-run spin");
    assert_eq!(get(OUT).as_deref(), Some(OLD), "previous /workout must stay intact");
    assert!(fat::has_name(TMP), "mid-run runaway app must have created /worktmp before spinning");

    let hello = crate::loader::hello_elf().expect("FAT /hello must exist");
    assert!(
        crate::loader::run_image(&hello),
        "independent /hello app must survive after CPU budget preemption"
    );
    assert!(crate::el0::last_app_cpu_limit().is_none());
    drop(hello);

    let bytes = elf();
    assert!(
        clean_run_is_golden(&bytes),
        "golden /workapp must recover from stale /worktmp after CPU budget preemption"
    );
    drop(bytes);
    assert!(!fat::has_name(TMP), "/worktmp must be gone after golden recovery");
    let (end_free, end_mirror) = fat_free_and_mirror();
    assert!(end_mirror, "FAT1/FAT2 mirror must remain intact");
    assert_eq!(end_free, base_free, "0 FAT16 clusters leaked");
    assert_eq!(crate::frame::bump_next(), before_bump, "0 physical frames leaked after recovery");
    assert_eq!(crate::vfs::handle_masks(), (0, 0), "0 VFS handles leaked after recovery");
    println!(
        "workfault: r4b-limit cpu spin_ticks={} max={} spin_elr={:#x} mid_elr={:#x} handles_leaked=0 frames_leaked=0 workout=old hello_ok=1 workapp_ok=1",
        spin_used, spin_max, spin_elr, mid_elr
    );
}


/// ADR-114 R4c: per-app cumulative output-bytes quota across FAT16 + memfs
/// (AppLimits::max_output_bytes). Verifies:
/// 1. Cross-VFS probe writes 16 B to FAT16 /worktmp + 16 B to memfs
///    /memout (= 32 B), sees subsequent writes to both FAT16 and memfs
///    refused cleanly (0, 2 kernel refusals), leaves /worktmp intact at
///    exact 16 bytes, and leaks 0 handles/frames.
/// 2. Real /workapp ELF under max_output_bytes = 256 (< 447 B golden
///    output) fails closed (work: fail reason=io, exit 1), preserves the
///    previous /workout byte-for-byte, and leaks 0 handles/frames.
/// 3. Independent /hello and golden /workapp under default 64 KiB quota
///    complete cleanly afterwards with 0 leaks.
#[test_case]
fn r4c_output_bytes_quota_enforced_and_survives() {
    fault::clear();
    let bytes = elf();
    assert!(clean_run_is_golden(&bytes), "warm-up golden run");
    drop(bytes);
    let (base_free, base_mirror) = fat_free_and_mirror();
    assert!(base_mirror, "FAT1/FAT2 mirror must start intact");
    let before_bump = crate::frame::bump_next();
    assert!(put(OUT, OLD), "seed previous /workout");

    // Part 1: cross-VFS (FAT16 + memfs) exact cumulative byte quota = 32 B.
    let app = crate::loader::build_output_quota_elf();
    let lim32 = crate::loader::AppLimits {
        max_output_bytes: 32,
        ..crate::loader::AppLimits::default_limits()
    };
    assert_eq!(
        crate::loader::run_image_status_with_limits(&app, lim32),
        Some(0),
        "output-quota app must observe 16+16 ok, 2 refusals, clean exit 0"
    );
    assert_eq!(
        syscall::app_output_written(),
        32,
        "cumulative output written must be exactly 32 bytes"
    );
    assert_eq!(
        syscall::app_output_limit_hits(),
        2,
        "kernel must record exactly 2 output-byte refusals (FAT16 + memfs)"
    );
    assert!(!syscall::app_killed(), "output refusal must not kill the app");
    assert!(!crate::el0::is_active());
    drop(app);

    assert_eq!(crate::vfs::handle_masks(), (0, 0), "0 VFS handles leaked");
    assert_eq!(crate::frame::bump_next(), before_bump, "0 physical frames leaked");
    assert_eq!(
        get(TMP).as_deref(),
        Some(&b"0123456789abcdef"[..]),
        "refused FAT16 write must not modify /worktmp"
    );
    assert_eq!(get(OUT).as_deref(), Some(OLD), "previous /workout must stay intact");
    assert!(fat::unlink(TMP).is_ok(), "clean up /worktmp after cross-VFS probe");

    // Part 2: real /workapp under max_output_bytes = 256 (< 447 B golden output).
    let work_elf = elf();
    let lim256 = crate::loader::AppLimits {
        max_output_bytes: 256,
        ..crate::loader::AppLimits::default_limits()
    };
    assert_eq!(
        crate::loader::run_image_status_with_limits(&work_elf, lim256),
        Some(1),
        "/workapp under 256 B output cap must fail closed with exit 1"
    );
    let mut ubuf = [0u8; 64];
    let ulen = syscall::last_uart_bytes(&mut ubuf);
    assert_eq!(
        &ubuf[..ulen],
        b"work: fail reason=io
",
        "/workapp under 256 B output cap must emit work: fail reason=io"
    );
    assert!(
        syscall::app_output_limit_hits() >= 1,
        "kernel must record at least 1 output-byte refusal for /workapp"
    );
    assert!(
        syscall::app_output_written() <= 256,
        "/workapp must not write more than max_output_bytes=256"
    );
    assert_eq!(crate::vfs::handle_masks(), (0, 0), "0 VFS handles leaked after /workapp refusal");
    assert_eq!(crate::frame::bump_next(), before_bump, "0 physical frames leaked after /workapp refusal");
    assert_eq!(get(OUT).as_deref(), Some(OLD), "previous /workout must stay intact after /workapp refusal");
    drop(work_elf);

    // Part 3: /hello and golden /workapp survive under default 64 KiB quota.
    let hello = crate::loader::hello_elf().expect("FAT /hello must exist");
    assert!(
        crate::loader::run_image(&hello),
        "independent /hello app must survive after output-quota test"
    );
    drop(hello);

    let bytes = elf();
    assert!(
        clean_run_is_golden(&bytes),
        "golden /workapp must survive under default 64 KiB output quota"
    );
    assert_eq!(
        syscall::app_output_limit_hits(),
        0,
        "golden /workapp must hit 0 output-byte refusals under default 64 KiB quota"
    );
    assert_eq!(
        syscall::app_output_written(),
        NEW.len() as u64,
        "golden /workapp must write exact golden output length"
    );
    drop(bytes);

    assert!(!fat::has_name(TMP), "/worktmp must be gone after golden recovery");
    let (end_free, end_mirror) = fat_free_and_mirror();
    assert!(end_mirror, "FAT1/FAT2 mirror must remain intact");
    assert_eq!(end_free, base_free, "0 FAT16 clusters leaked");
    assert_eq!(crate::vfs::handle_masks(), (0, 0), "0 VFS handles leaked after recovery");
    assert_eq!(crate::frame::bump_next(), before_bump, "0 physical frames leaked after recovery");
    println!(
        "workfault: r4c-limit output max=32 written=32 refused=2 workapp_refused=1 workout=old leaks=0 hello_ok=1 workapp_ok=1"
    );
}
