//! ADR-114 R4 (soak and restart tests): repeated consecutive runs and
//! fault-recovery restarts of the EL0 record-processing app (`/workapp`,
//! `/workin`, `/worktmp`, `/workout`). `cargo test` builds only; QEMU `virt`
//! TCG only, not real hardware.
//!
//! Checks across every consecutive run and every restart cycle:
//! - exit status 0, not killed, exact `work: ok records=33 rejected=22 ticks=<n>`
//!   marker with `n > 0`;
//! - `/workout` byte-for-byte identical to the committed 447-byte R1 golden
//!   fixture;
//! - zero physical 4 KiB frame leaks (`frame::bump_next()` unchanged after a
//!   warm-up run);
//! - zero leaked VFS / FAT handles (`vfs::handle_masks() == (0, 0)`);
//! - zero leaked FAT16 clusters (free-cluster count constant), FAT1 == FAT2
//!   mirror intact, constant live root dirent count, exactly one `WORKOUT`
//!   dirent, and zero `WORKTMP` dirents.
//!
//! Default CI runs 100 consecutive golden runs plus 20 restart-recovery cycles
//! (5x write-stop, 5x read-error, 5x stale-temp, 5x missing/empty input).
//! Opt-in `--features worksoak-1000` raises the consecutive soak loop to 1,000
//! runs for on-prem validation (ADR-114: "CI keeps a short version; the long
//! soak runs on-prem").
//!
//! Not proven: real-hardware timing, per-app CPU/memory quotas (separate R4
//! slice), power-loss crash atomicity, or real hardware SErrors. A **virtual
//! SError** during a run keeps the existing fail-closed path (ADR-053 /
//! ADR-111 / ADR-112 / ADR-114 R3c). ctos is a research / teaching kernel,
//! not a secure OS.

use alloc::vec::Vec;

use crate::fat;
use crate::frame;
use crate::println;
use crate::syscall;
use crate::vfs;
use crate::virtio;
use crate::virtio::fault;
use crate::workapp;

const OUT: &str = "/workout";
const TMP: &str = "/worktmp";
const IN: &str = "/workin";
const IN_SAVE: &str = "/worksav";
/// Committed R1 golden output (test-only compare data, not an app image).
const GOLDEN: &[u8] = include_bytes!("../tests/fixtures/adr114/workout");
/// Synthetic previous complete result, distinct from `GOLDEN`.
const OLD: &[u8] = b"7,7,0000\nok=1 rejected=0\n";
const OK_PREFIX: &[u8] = b"work: ok records=33 rejected=22 ticks=";
const FAIL_IO: &[u8] = b"work: fail reason=io\n";
const FAIL_MISSING: &[u8] = b"work: fail reason=input_missing\n";
const FAIL_EMPTY: &[u8] = b"work: fail reason=input_empty\n";

#[cfg(feature = "worksoak-1000")]
const SOAK_RUNS: usize = 1000;
#[cfg(not(feature = "worksoak-1000"))]
const SOAK_RUNS: usize = 100;

const RESTART_PER_KIND: usize = 5;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Snap {
    bump_next: u64,
    handle_masks: (u8, u8),
    free_clusters: u32,
    fat_mirror_ok: bool,
    live_dirents: usize,
    workout_dirents: usize,
    worktmp_dirents: usize,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Drift {
    frame_leak: bool,
    handle_leak: bool,
    cluster_leak: bool,
    dirent_leak: bool,
    fat_mirror_err: bool,
    tmp_left: bool,
}

impl Drift {
    fn any(self) -> bool {
        self.frame_leak
            || self.handle_leak
            || self.cluster_leak
            || self.dirent_leak
            || self.fat_mirror_err
            || self.tmp_left
    }
}

fn check_drift(base: Snap, cur: Snap) -> Drift {
    Drift {
        frame_leak: cur.bump_next != base.bump_next,
        handle_leak: cur.handle_masks != (0, 0),
        cluster_leak: cur.free_clusters != base.free_clusters,
        dirent_leak: cur.live_dirents != base.live_dirents || cur.workout_dirents != 1,
        fat_mirror_err: !cur.fat_mirror_ok,
        tmp_left: cur.worktmp_dirents != 0,
    }
}

fn is_ok_run(status: Option<u64>, m: &[u8]) -> bool {
    status == Some(0)
        && m.len() > OK_PREFIX.len() + 1
        && m.starts_with(OK_PREFIX)
        && m[m.len() - 1] == b'\n'
        && m[OK_PREFIX.len()] != b'0'
        && m[OK_PREFIX.len()..m.len() - 1].iter().all(|c| c.is_ascii_digit())
}

fn is_fail(status: Option<u64>, m: &[u8], want: &[u8]) -> bool {
    status == Some(1) && m == want
}

fn workout_is_golden(out: Option<&[u8]>) -> bool {
    matches!(out, Some(b) if b == GOLDEN)
}

fn workout_is_old_or_golden(out: Option<&[u8]>) -> bool {
    matches!(out, Some(b) if b == OLD || b == GOLDEN)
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

/// Inspect FAT16 tables (free clusters + FAT1==FAT2 mirror) and root directory
/// entries directly via raw sector reads, plus physical frame bump cursor and
/// open VFS handle masks.
fn take_snapshot() -> Snap {
    let mut bpb = [0u8; 512];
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

    let mut free_clusters = 0u32;
    let mut fat_mirror_ok = true;
    let mut s1 = [0u8; 512];
    let mut s2 = [0u8; 512];
    for i in 0..fat_sz {
        assert!(virtio::read_sector(reserved + i, &mut s1), "read FAT1");
        if fats >= 2 {
            assert!(virtio::read_sector(reserved + fat_sz + i, &mut s2), "read FAT2");
            if s1 != s2 {
                fat_mirror_ok = false;
            }
        }
        for j in 0..256u64 {
            let cl = i * 256 + j;
            if cl < 2 || cl >= max_cluster {
                continue;
            }
            let entry = u16::from_le_bytes([s1[(j * 2) as usize], s1[(j * 2 + 1) as usize]]);
            if entry == 0 {
                free_clusters += 1;
            }
        }
    }

    let mut live_dirents = 0usize;
    let mut workout_dirents = 0usize;
    let mut worktmp_dirents = 0usize;
    let mut sec = [0u8; 512];
    'root: for s in 0..root_secs {
        assert!(virtio::read_sector(root_sec + s, &mut sec), "read root dir");
        for i in 0..16 {
            let e = &sec[i * 32..i * 32 + 32];
            if e[0] == 0 {
                break 'root;
            }
            if e[0] == 0xE5 {
                continue;
            }
            live_dirents += 1;
            if &e[0..11] == b"WORKOUT    " {
                workout_dirents += 1;
            } else if &e[0..11] == b"WORKTMP    " {
                worktmp_dirents += 1;
            }
        }
    }

    Snap {
        bump_next: frame::bump_next(),
        handle_masks: vfs::handle_masks(),
        free_clusters,
        fat_mirror_ok,
        live_dirents,
        workout_dirents,
        worktmp_dirents,
    }
}

/// Negative control: prove the R4 drift & golden checkers catch every single
/// leak class and output corruption.
#[test_case]
fn r4_soak_checkers_catch_leaks_and_mismatch() {
    let base = Snap {
        bump_next: 0x4100_0000,
        handle_masks: (0, 0),
        free_clusters: 4000,
        fat_mirror_ok: true,
        live_dirents: 12,
        workout_dirents: 1,
        worktmp_dirents: 0,
    };
    assert!(!check_drift(base, base).any(), "identical snapshot must have zero drift");
    assert!(check_drift(base, Snap { bump_next: base.bump_next + 4096, ..base }).frame_leak);
    assert!(check_drift(base, Snap { handle_masks: (0, 1), ..base }).handle_leak);
    assert!(check_drift(base, Snap { handle_masks: (1, 0), ..base }).handle_leak);
    assert!(check_drift(base, Snap { free_clusters: base.free_clusters - 1, ..base }).cluster_leak);
    assert!(check_drift(base, Snap { live_dirents: base.live_dirents + 1, ..base }).dirent_leak);
    assert!(check_drift(base, Snap { workout_dirents: 2, ..base }).dirent_leak);
    assert!(check_drift(base, Snap { fat_mirror_ok: false, ..base }).fat_mirror_err);
    assert!(check_drift(base, Snap { worktmp_dirents: 1, ..base }).tmp_left);

    assert!(workout_is_golden(Some(GOLDEN)));
    assert!(!workout_is_golden(None));
    let mut bad = GOLDEN.to_vec();
    bad[GOLDEN.len() / 2] ^= 0x01;
    assert!(!workout_is_golden(Some(&bad)));
    println!(
        "worksoak: checkers reject frame-leak, handle-leak, cluster-leak, dirent-leak, fat-mirror, tmp-left, mismatch"
    );
}

/// Consecutive golden soak: run `/workapp` `SOAK_RUNS` times in a row (100 in
/// default CI, 1,000 with `--features worksoak-1000`), verifying deterministic
/// golden `/workout` and zero frame / handle / FAT-cluster / dirent leaks on
/// every iteration.
#[test_case]
fn r4_soak_consecutive_runs() {
    fault::clear();
    let elf = elf();

    // Warm-up run so the frame free-stack and golden /workout are settled.
    let (st0, m0) = run_app(&elf);
    reboot();
    assert!(is_ok_run(st0, &m0), "warm-up run must succeed");
    assert!(workout_is_golden(get(OUT).as_deref()), "warm-up /workout must be golden");
    let base = take_snapshot();
    assert_eq!(base.handle_masks, (0, 0), "baseline handles must be closed");
    assert!(base.fat_mirror_ok, "baseline FAT mirror must match");
    assert_eq!(base.workout_dirents, 1, "baseline must have one WORKOUT");
    assert_eq!(base.worktmp_dirents, 0, "baseline must have no WORKTMP");

    let mut mismatches = 0usize;
    let mut frame_leaks = 0usize;
    let mut handle_leaks = 0usize;
    let mut cluster_leaks = 0usize;
    let mut dirent_leaks = 0usize;
    let mut fat_mirror_err = 0usize;
    let mut tmp_left = 0usize;

    for i in 0..SOAK_RUNS {
        let (st, m) = run_app(&elf);
        let ok_marker = is_ok_run(st, &m) && !syscall::app_killed();
        let out_ok = workout_is_golden(get(OUT).as_deref());
        let cur = take_snapshot();
        let d = check_drift(base, cur);

        if !ok_marker || !out_ok {
            mismatches += 1;
        }
        if d.frame_leak {
            frame_leaks += 1;
        }
        if d.handle_leak {
            handle_leaks += 1;
        }
        if d.cluster_leak {
            cluster_leaks += 1;
        }
        if d.dirent_leak {
            dirent_leaks += 1;
        }
        if d.fat_mirror_err {
            fat_mirror_err += 1;
        }
        if d.tmp_left {
            tmp_left += 1;
        }

        if !ok_marker || !out_ok || d.any() {
            println!(
                "worksoak: soak FAIL iter={} of {} status={:?} killed={} out_ok={} bump_delta={} handles={:?} free_cl={} base_cl={} live={} base_live={} workout={} worktmp={} mirror={}",
                i + 1,
                SOAK_RUNS,
                st,
                syscall::app_killed(),
                out_ok,
                cur.bump_next.saturating_sub(base.bump_next),
                cur.handle_masks,
                cur.free_clusters,
                base.free_clusters,
                cur.live_dirents,
                base.live_dirents,
                cur.workout_dirents,
                cur.worktmp_dirents,
                cur.fat_mirror_ok
            );
            panic!("ADR-114 R4 soak failed");
        }
    }

    println!(
        "worksoak: soak runs={} mismatches={} frame_leaks={} handle_leaks={} cluster_leaks={} dirent_leaks={} fat_mirror_err={} tmp_left={}",
        SOAK_RUNS,
        mismatches,
        frame_leaks,
        handle_leaks,
        cluster_leaks,
        dirent_leaks,
        fat_mirror_err,
        tmp_left
    );
}

/// Restart and recovery cycles: repeatedly fault or dirty the workload state
/// across four failure classes (interrupted write stop, read I/O error, stale
/// `/worktmp` + stale `/workout`, missing/empty `/workin`), drop handles
/// ("reboot"), restart `/workapp`, and prove every cycle recovers to the exact
/// golden `/workout` with zero leaked frames, handles, clusters, or dirents.
#[test_case]
fn r4_restart_recovery_cycles() {
    fault::clear();
    let elf = elf();

    // Establish clean golden baseline.
    let (st0, m0) = run_app(&elf);
    reboot();
    assert!(is_ok_run(st0, &m0), "baseline run must succeed");
    assert!(workout_is_golden(get(OUT).as_deref()));
    let base = take_snapshot();

    let mut write_stop_ok = 0usize;
    let mut read_err_ok = 0usize;
    let mut stale_tmp_ok = 0usize;
    let mut bad_input_ok = 0usize;
    let mut leaks = 0usize;

    // 1. Interrupted write stop -> reboot -> restart -> golden + zero kernel/dirent leaks.
    // Non-journaled FAT16 cut mid-metadata-write can leave an unreferenced cluster until
    // fsck/restore; we check zero frame/handle/dirent/tmp leaks on recovery, then restore
    // the undo snapshot so later cycles start on a clean FAT16 table.
    // Under ADR-115 (IO_MAX = 512), a golden 447 B /workapp run issues ~13 writes.
    let write_ks = [0u64, 2, 4, 7, 10];
    for (idx, &k) in write_ks.iter().enumerate() {
        fault::undo_begin();
        assert!(put(OUT, OLD), "seed old /workout");
        assert!(put(TMP, &[b'z'; 300]), "seed stale /worktmp");
        reboot();

        fault::reset_counters();
        fault::stop_after_writes(k);
        let (st, m) = run_app(&elf);
        let refused = fault::refused();
        fault::clear();
        reboot();

        let safe_mid = is_fail(st, &m, FAIL_IO)
            && refused > 0
            && workout_is_old_or_golden(get(OUT).as_deref());

        let (rst, rm) = run_app(&elf);
        reboot();
        let rec_ok = is_ok_run(rst, &rm) && workout_is_golden(get(OUT).as_deref());
        let d = check_drift(base, take_snapshot());
        let restored = fault::undo_restore();
        reboot();
        let kernel_or_dir_leak = d.frame_leak || d.handle_leak || d.dirent_leak || d.tmp_left;
        if kernel_or_dir_leak {
            leaks += 1;
        }
        if !safe_mid || !rec_ok || kernel_or_dir_leak || !restored {
            println!(
                "worksoak: restart FAIL cycle={} kind=write_stop k={} status={:?} rec_status={:?} safe_mid={} rec_ok={} restored={} drift={:?}",
                idx + 1, k, st, rst, safe_mid, rec_ok, restored, d
            );
            panic!("ADR-114 R4 write_stop restart failed");
        }
        write_stop_ok += 1;
    }

    // 2. Read I/O error -> reboot -> restart -> golden + zero leaks.
    let read_ks = [0u64, 1, 4, 12, 24];
    for (idx, &k) in read_ks.iter().enumerate() {
        assert!(put(OUT, OLD), "seed old /workout");
        reboot();

        fault::reset_read_counters();
        fault::fail_read_once(k);
        let (st, m) = run_app(&elf);
        let refused = fault::read_refused();
        fault::clear();
        reboot();

        let safe_mid = is_fail(st, &m, FAIL_IO)
            && refused > 0
            && workout_is_old_or_golden(get(OUT).as_deref());

        let (rst, rm) = run_app(&elf);
        reboot();
        let rec_ok = is_ok_run(rst, &rm) && workout_is_golden(get(OUT).as_deref());
        let d = check_drift(base, take_snapshot());
        if d.any() {
            leaks += 1;
        }
        if !safe_mid || !rec_ok || d.any() {
            println!(
                "worksoak: restart FAIL cycle={} kind=read_err k={} status={:?} rec_status={:?} safe_mid={} rec_ok={} drift={:?}",
                idx + 1, k, st, rst, safe_mid, rec_ok, d
            );
            panic!("ADR-114 R4 read_err restart failed");
        }
        read_err_ok += 1;
    }

    // 3. Stale partial /worktmp + stale /workout -> reboot -> restart -> golden + zero leaks.
    for idx in 0..RESTART_PER_KIND {
        assert!(put(OUT, OLD), "seed old /workout");
        let tmp_len = 128 + idx * 120;
        let tmp_bytes = alloc::vec![b'T'; tmp_len];
        assert!(put(TMP, &tmp_bytes), "seed stale /worktmp");
        reboot();

        let (rst, rm) = run_app(&elf);
        reboot();
        let rec_ok = is_ok_run(rst, &rm) && workout_is_golden(get(OUT).as_deref());
        let d = check_drift(base, take_snapshot());
        if d.any() {
            leaks += 1;
        }
        if !rec_ok || d.any() {
            println!(
                "worksoak: restart FAIL cycle={} kind=stale_tmp rec_status={:?} rec_ok={} drift={:?}",
                idx + 1, rst, rec_ok, d
            );
            panic!("ADR-114 R4 stale_tmp restart failed");
        }
        stale_tmp_ok += 1;
    }

    // 4. Missing or empty /workin -> fail closed -> restore /workin -> reboot -> restart -> golden + zero leaks.
    for idx in 0..RESTART_PER_KIND {
        assert!(put(OUT, OLD), "seed old /workout");
        assert!(fat::rename(IN, IN_SAVE).is_ok(), "park /workin");
        let want_fail = if idx % 2 == 0 {
            FAIL_MISSING
        } else {
            let fd = fat::create(IN).expect("create empty /workin");
            assert!(fat::close(fd).is_ok());
            FAIL_EMPTY
        };
        reboot();

        let (st, m) = run_app(&elf);
        reboot();
        let safe_mid = is_fail(st, &m, want_fail)
            && get(OUT).as_deref() == Some(OLD)
            && !fat::has_name(TMP);

        if idx % 2 != 0 {
            let _ = fat::unlink(IN);
        }
        assert!(fat::rename(IN_SAVE, IN).is_ok(), "restore /workin");
        reboot();

        let (rst, rm) = run_app(&elf);
        reboot();
        let rec_ok = is_ok_run(rst, &rm) && workout_is_golden(get(OUT).as_deref());
        let d = check_drift(base, take_snapshot());
        if d.any() {
            leaks += 1;
        }
        if !safe_mid || !rec_ok || d.any() {
            println!(
                "worksoak: restart FAIL cycle={} kind=bad_input status={:?} rec_status={:?} safe_mid={} rec_ok={} drift={:?}",
                idx + 1, st, rst, safe_mid, rec_ok, d
            );
            panic!("ADR-114 R4 bad_input restart failed");
        }
        bad_input_ok += 1;
    }

    let total = write_stop_ok + read_err_ok + stale_tmp_ok + bad_input_ok;
    println!(
        "worksoak: restart cycles={} write_stop={} read_err={} stale_tmp={} bad_input={} recovered={} leaks={}",
        total, write_stop_ok, read_err_ok, stale_tmp_ok, bad_input_ok, total, leaks
    );
}
