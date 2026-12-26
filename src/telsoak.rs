//! ADR-121 T7: consecutive soak and limits for /telapp under the unchanged
//! ADR-114 R4b/R4c caps (2 handles, 3 mapped pages, 200 CPU timer ticks,
//! 65,536 B output).
//!
//! Opt-in kernel builds only (`--features telsoak-100` for CI,
//! `--features telsoak-1000` for on-prem). Default build unchanged.
//! QEMU `virt` TCG, one core, hostfwd=udp: on loopback only; not real
//! hardware, not "has networking", not "has sockets". A **virtual SError**
//! keeps the existing fail-closed path (ADR-121 T6).

#[cfg(any(feature = "telsoak-100", feature = "telsoak-1000"))]
use alloc::vec::Vec;
#[cfg(any(feature = "telsoak-100", feature = "telsoak-1000"))]
use core::fmt::Write;

#[cfg(any(feature = "telsoak-100", feature = "telsoak-1000"))]
use crate::fat;
#[cfg(any(feature = "telsoak-100", feature = "telsoak-1000"))]
use crate::frame;
#[cfg(any(feature = "telsoak-100", feature = "telsoak-1000"))]
use crate::loader;
#[cfg(any(feature = "telsoak-100", feature = "telsoak-1000"))]
use crate::syscall;
#[cfg(any(feature = "telsoak-100", feature = "telsoak-1000"))]
use crate::telapp;
#[cfg(any(feature = "telsoak-100", feature = "telsoak-1000"))]
use crate::timer;
#[cfg(any(feature = "telsoak-100", feature = "telsoak-1000"))]
use crate::uart;
#[cfg(any(feature = "telsoak-100", feature = "telsoak-1000"))]
use crate::vfs;
#[cfg(any(feature = "telsoak-100", feature = "telsoak-1000"))]
use crate::virtio;

/// Committed ADR-121 T1 golden /telout (248 B).
const GOLDEN: &[u8] = include_bytes!("../tests/fixtures/adr121/telout");
const OK_PREFIX: &[u8] = b"tel: ok ok=9 rejected=16 dup=3 lost=3 ticks=";
#[cfg(any(feature = "telsoak-100", feature = "telsoak-1000"))]
const OUT_PATH: &str = "/telout";
#[cfg(any(feature = "telsoak-100", feature = "telsoak-1000"))]
const PAGE_CAP: usize = 3;
#[cfg(any(feature = "telsoak-100", feature = "telsoak-1000"))]
const CPU_TICK_CAP: u64 = 200;

#[cfg(feature = "telsoak-1000")]
const SOAK_RUNS: usize = 1000;
#[cfg(all(feature = "telsoak-100", not(feature = "telsoak-1000")))]
const SOAK_RUNS: usize = 100;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Snap {
    bump_next: u64,
    allocated_frames: usize,
    handle_masks: (u8, u8),
    open_handles: u32,
    binding_free: bool,
    free_clusters: u32,
    fat_mirror_ok: bool,
    live_dirents: usize,
    telout_dirents: usize,
    teltmp_dirents: usize,
    telstg_dirents: usize,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Drift {
    frame_leak: bool,
    handle_leak: bool,
    binding_leak: bool,
    cluster_leak: bool,
    dirent_leak: bool,
    fat_mirror_err: bool,
    scratch_left: bool,
}

impl Drift {
    fn any(self) -> bool {
        self.frame_leak
            || self.handle_leak
            || self.binding_leak
            || self.cluster_leak
            || self.dirent_leak
            || self.fat_mirror_err
            || self.scratch_left
    }
}

fn check_drift(base: Snap, cur: Snap, frames_before: usize, frames_after: usize) -> Drift {
    Drift {
        frame_leak: cur.bump_next != base.bump_next
            || cur.allocated_frames != base.allocated_frames
            || frames_after != frames_before,
        handle_leak: cur.handle_masks != (0, 0) || cur.open_handles != 0,
        binding_leak: !cur.binding_free,
        cluster_leak: cur.free_clusters != base.free_clusters,
        dirent_leak: cur.live_dirents != base.live_dirents || cur.telout_dirents != 1,
        fat_mirror_err: !cur.fat_mirror_ok,
        scratch_left: cur.teltmp_dirents != 0 || cur.telstg_dirents != 0,
    }
}

/// Parse `tel: ok ok=9 rejected=16 dup=3 lost=3 ticks=<n>\n` with `n > 0`.
fn parse_ok_ticks(m: &[u8]) -> Option<u64> {
    if m.len() <= OK_PREFIX.len() + 1 || !m.starts_with(OK_PREFIX) || m[m.len() - 1] != b'\n' {
        return None;
    }
    let digits = &m[OK_PREFIX.len()..m.len() - 1];
    if digits.is_empty() || digits[0] == b'0' {
        return None;
    }
    let mut val = 0u64;
    for &c in digits {
        if !c.is_ascii_digit() {
            return None;
        }
        val = val.checked_mul(10)?.checked_add((c - b'0') as u64)?;
    }
    if val == 0 {
        None
    } else {
        Some(val)
    }
}

fn telout_is_golden(out: Option<&[u8]>) -> bool {
    matches!(out, Some(b) if b == GOLDEN)
}

/// Exact (min, p50, p95, max) on a non-empty mutable slice (sorts in place).
/// Uses nearest-rank percentiles: p50 = idx (n-1)/2, p95 = idx ceil(0.95*n)-1.
fn percentiles(vals: &mut [u64]) -> Option<(u64, u64, u64, u64)> {
    let n = vals.len();
    if n == 0 {
        return None;
    }
    vals.sort_unstable();
    let min = vals[0];
    let p50 = vals[(n - 1) / 2];
    let p95_idx = ((n * 95 + 99) / 100).saturating_sub(1).min(n - 1);
    let p95 = vals[p95_idx];
    let max = vals[n - 1];
    Some((min, p50, p95, max))
}

#[cfg(any(feature = "telsoak-100", feature = "telsoak-1000"))]
fn take_snapshot() -> Option<Snap> {
    let mut bpb = [0u8; 512];
    if !virtio::read_sector(0, &mut bpb) {
        return None;
    }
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
        if !virtio::read_sector(reserved + i, &mut s1) {
            return None;
        }
        if fats >= 2 {
            if !virtio::read_sector(reserved + fat_sz + i, &mut s2) {
                return None;
            }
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
    let mut telout_dirents = 0usize;
    let mut teltmp_dirents = 0usize;
    let mut telstg_dirents = 0usize;
    let mut sec = [0u8; 512];
    'root: for s in 0..root_secs {
        if !virtio::read_sector(root_sec + s, &mut sec) {
            return None;
        }
        for i in 0..16 {
            let e = &sec[i * 32..i * 32 + 32];
            if e[0] == 0 {
                break 'root;
            }
            if e[0] == 0xE5 {
                continue;
            }
            live_dirents += 1;
            if &e[0..11] == b"TELOUT     " {
                telout_dirents += 1;
            } else if &e[0..11] == b"TELTMP     " {
                teltmp_dirents += 1;
            } else if &e[0..11] == b"TELSTG     " {
                telstg_dirents += 1;
            }
        }
    }

    Some(Snap {
        bump_next: frame::bump_next(),
        allocated_frames: frame::allocated_frames(),
        handle_masks: vfs::handle_masks(),
        open_handles: syscall::app_open_handles(),
        binding_free: telapp::binding_is_free(),
        free_clusters,
        fat_mirror_ok,
        live_dirents,
        telout_dirents,
        teltmp_dirents,
        telstg_dirents,
    })
}

#[cfg(any(feature = "telsoak-100", feature = "telsoak-1000"))]
fn cntfrq() -> u64 {
    let f: u64;
    unsafe {
        core::arch::asm!("mrs {f}, cntfrq_el0", f = out(reg) f);
    }
    f
}

/// Runs 1 warm-up + SOAK_RUNS consecutive runs of /telapp over real hostfwd
/// UDP, checking golden /telout and zero leaks on every iteration.
#[cfg(any(feature = "telsoak-100", feature = "telsoak-1000"))]
pub fn observe_probe() -> bool {
    if !crate::paging::mmu_enabled() || !crate::paging::user_map_ready() || !fat::mounted() {
        return true;
    }
    if !fat::has_name("/telapp") {
        return true;
    }
    let mut w = uart::raw();
    let Some(bytes) = telapp::read_slot() else {
        uart::write_str_raw("telsoak: probe missed (slot)\n");
        return false;
    };
    let pages = telapp::pt_load_pages(&bytes).map(|n| n + 1).unwrap_or(0);
    let _ = writeln!(w, "telsoak: start runs={} bytes={} pages={}", SOAK_RUNS, bytes.len(), pages);
    if pages == 0 || pages > PAGE_CAP {
        let _ = writeln!(w, "telsoak: FAIL pages={} cap={}", pages, PAGE_CAP);
        uart::write_str_raw("telsoak: probe missed\n");
        return false;
    }
    timer::enable_el0_cntpct();

    // Warm-up run so the frame free-stack and golden /telout are settled.
    syscall::clear_last_uart_bytes();
    let warm_ran = loader::run_image_expecting_uart_range(&bytes, 30, 80);
    let mut last = [0u8; syscall::UART_WRITE_MAX as usize];
    let n = syscall::last_uart_bytes(&mut last);
    let warm_ticks = parse_ok_ticks(&last[..n]);
    let warm_killed = syscall::app_killed();
    let warm_out_ok = telout_is_golden(fat::read_file(OUT_PATH, 1024).as_deref());
    let Some(base) = take_snapshot() else {
        uart::write_str_raw("telsoak: FAIL warmup snapshot\n");
        uart::write_str_raw("telsoak: probe missed\n");
        return false;
    };
    if !warm_ran
        || warm_killed
        || warm_ticks.is_none()
        || !warm_out_ok
        || base.handle_masks != (0, 0)
        || base.open_handles != 0
        || !base.binding_free
        || !base.fat_mirror_ok
        || base.telout_dirents != 1
        || base.teltmp_dirents != 0
        || base.telstg_dirents != 0
    {
        let _ = writeln!(
            w,
            "telsoak: FAIL warmup ran={} killed={} ticks={:?} out_ok={} base={:?}",
            warm_ran, warm_killed, warm_ticks, warm_out_ok, base
        );
        uart::write_str_raw("telsoak: probe missed\n");
        return false;
    }

    let mut mismatches = 0usize;
    let mut frame_leaks = 0usize;
    let mut handle_leaks = 0usize;
    let mut binding_leaks = 0usize;
    let mut cluster_leaks = 0usize;
    let mut dirent_leaks = 0usize;
    let mut fat_mirror_err = 0usize;
    let mut scratch_left = 0usize;
    let mut fail_logs = 0usize;

    let mut ticks_samples: Vec<u64> = Vec::with_capacity(SOAK_RUNS);
    let mut cpu_samples: Vec<u64> = Vec::with_capacity(SOAK_RUNS);

    for i in 0..SOAK_RUNS {
        let frames_before = frame::allocated_frames();
        syscall::clear_last_uart_bytes();
        let ran = loader::run_image_expecting_uart_range(&bytes, 30, 80);
        let cpu = crate::el0::app_cpu_ticks_used();
        let frames_after = frame::allocated_frames();
        let killed = syscall::app_killed();
        let n = syscall::last_uart_bytes(&mut last);
        let ticks_opt = parse_ok_ticks(&last[..n]);
        let out_ok = telout_is_golden(fat::read_file(OUT_PATH, 1024).as_deref());
        let Some(cur) = take_snapshot() else {
            mismatches += 1;
            if fail_logs < 5 {
                let _ = writeln!(w, "telsoak: FAIL iter={} snapshot=none", i);
                fail_logs += 1;
            }
            continue;
        };
        let d = check_drift(base, cur, frames_before, frames_after);
        let ok_run = ran && !killed && ticks_opt.is_some() && out_ok && cpu <= CPU_TICK_CAP;

        if !ok_run {
            mismatches += 1;
        }
        if d.frame_leak {
            frame_leaks += 1;
        }
        if d.handle_leak {
            handle_leaks += 1;
        }
        if d.binding_leak {
            binding_leaks += 1;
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
        if d.scratch_left {
            scratch_left += 1;
        }
        if (!ok_run || d.any()) && fail_logs < 5 {
            let _ = writeln!(
                w,
                "telsoak: FAIL iter={} ran={} killed={} cpu={} ticks={:?} out_ok={} drift={:?}",
                i, ran, killed, cpu, ticks_opt, out_ok, d
            );
            fail_logs += 1;
        }
        if let Some(t) = ticks_opt {
            ticks_samples.push(t);
        }
        cpu_samples.push(cpu);
    }

    let _ = writeln!(
        w,
        "telsoak: soak runs={} pages={} mismatches={} frame_leaks={} handle_leaks={} binding_leaks={} cluster_leaks={} dirent_leaks={} fat_mirror_err={} scratch_left={}",
        SOAK_RUNS,
        pages,
        mismatches,
        frame_leaks,
        handle_leaks,
        binding_leaks,
        cluster_leaks,
        dirent_leaks,
        fat_mirror_err,
        scratch_left
    );
    let freq = cntfrq();
    if let Some((tmin, tp50, tp95, tmax)) = percentiles(&mut ticks_samples) {
        let _ = writeln!(
            w,
            "telsoak: ticks runs={} cntfrq={} min={} p50={} p95={} max={}",
            ticks_samples.len(),
            freq,
            tmin,
            tp50,
            tp95,
            tmax
        );
    }
    let mut cpu_max_val = u64::MAX;
    if let Some((cmin, cp50, cp95, cmax)) = percentiles(&mut cpu_samples) {
        cpu_max_val = cmax;
        let _ = writeln!(
            w,
            "telsoak: cpu_ticks runs={} cap={} min={} p50={} p95={} max={}",
            cpu_samples.len(),
            CPU_TICK_CAP,
            cmin,
            cp50,
            cp95,
            cmax
        );
    }

    let ok = mismatches == 0
        && frame_leaks == 0
        && handle_leaks == 0
        && binding_leaks == 0
        && cluster_leaks == 0
        && dirent_leaks == 0
        && fat_mirror_err == 0
        && scratch_left == 0
        && ticks_samples.len() == SOAK_RUNS
        && cpu_samples.len() == SOAK_RUNS
        && cpu_max_val <= CPU_TICK_CAP;

    if ok {
        uart::write_str_raw("telsoak: ok\n");
    } else {
        uart::write_str_raw("telsoak: probe missed\n");
    }
    ok
}

#[cfg(test)]
#[test_case]
fn t7_telsoak_checkers_catch_leaks_and_mismatch() {
    let base = Snap {
        bump_next: 0x4100_0000,
        allocated_frames: 64,
        handle_masks: (0, 0),
        open_handles: 0,
        binding_free: true,
        free_clusters: 4000,
        fat_mirror_ok: true,
        live_dirents: 12,
        telout_dirents: 1,
        teltmp_dirents: 0,
        telstg_dirents: 0,
    };
    assert!(!check_drift(base, base, 64, 64).any(), "identical snapshot must have zero drift");
    assert!(check_drift(base, Snap { bump_next: base.bump_next + 4096, ..base }, 64, 64).frame_leak);
    assert!(check_drift(base, Snap { allocated_frames: 65, ..base }, 64, 64).frame_leak);
    assert!(check_drift(base, base, 64, 65).frame_leak);
    assert!(check_drift(base, Snap { handle_masks: (0, 1), ..base }, 64, 64).handle_leak);
    assert!(check_drift(base, Snap { handle_masks: (1, 0), ..base }, 64, 64).handle_leak);
    assert!(check_drift(base, Snap { open_handles: 1, ..base }, 64, 64).handle_leak);
    assert!(check_drift(base, Snap { binding_free: false, ..base }, 64, 64).binding_leak);
    assert!(check_drift(base, Snap { free_clusters: base.free_clusters - 1, ..base }, 64, 64).cluster_leak);
    assert!(check_drift(base, Snap { live_dirents: base.live_dirents + 1, ..base }, 64, 64).dirent_leak);
    assert!(check_drift(base, Snap { telout_dirents: 2, ..base }, 64, 64).dirent_leak);
    assert!(check_drift(base, Snap { fat_mirror_ok: false, ..base }, 64, 64).fat_mirror_err);
    assert!(check_drift(base, Snap { teltmp_dirents: 1, ..base }, 64, 64).scratch_left);
    assert!(check_drift(base, Snap { telstg_dirents: 1, ..base }, 64, 64).scratch_left);

    assert!(telout_is_golden(Some(GOLDEN)));
    assert!(!telout_is_golden(None));
    let mut bad = GOLDEN.to_vec();
    bad[GOLDEN.len() / 2] ^= 0x01;
    assert!(!telout_is_golden(Some(&bad)));
    assert!(!telout_is_golden(Some(&GOLDEN[..GOLDEN.len() - 1])));

    assert_eq!(parse_ok_ticks(b"tel: ok ok=9 rejected=16 dup=3 lost=3 ticks=12345\n"), Some(12345));
    assert_eq!(parse_ok_ticks(b"tel: ok ok=9 rejected=16 dup=3 lost=3 ticks=0\n"), None);
    assert_eq!(parse_ok_ticks(b"tel: ok ok=9 rejected=16 dup=3 lost=3 ticks=01\n"), None);
    assert_eq!(parse_ok_ticks(b"tel: ok ok=8 rejected=16 dup=3 lost=3 ticks=12\n"), None);
    assert_eq!(parse_ok_ticks(b"tel: idle ok=9 rejected=16 dup=3 lost=3 ticks=12\n"), None);

    let mut v = [50u64, 10, 90, 20, 100, 30, 80, 40, 70, 60];
    assert_eq!(percentiles(&mut v), Some((10, 50, 100, 100)));
    assert_eq!(percentiles(&mut []), None);
}
