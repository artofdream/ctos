//! ADR-114 R3c (opt-in `workapp-vserror`, needs the ADR-111 EL2 shim on a
//! FEAT_RAS CPU): ask the shim for a **virtual SError** (`VSESR_EL2` syndrome,
//! then `HCR_EL2.VSE`) while the EL0 record app `/workapp` runs.
//!
//! FAT `/wvseat` holds `<k> <syndrome> [policy]`:
//! - `k = 0`: just before the ERET into the app; `k >= 1`: right after the
//!   body of the app's k-th public SVC (the kernel's disk work for that call
//!   is done, as for an SError that arrives while the call runs).
//! - `syndrome`: ESR ISS bits [24:0] as hex (e.g. `0xc11` = DFSC 0x11, AET UER).
//! - `policy` (test controls only): `normal` (default), `nostop` (ignore the
//!   SError), `parkall` (park even if containable), `containall` (contain even
//!   if not containable). The checker must reject all three.
//! No file = no ask; the run then prints its SVC count. Test-only; the
//! default build has no shim calls.
#![cfg(any(feature = "workapp-vserror", feature = "telapp-vserror"))]

use core::fmt::Write;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};

use crate::uart;

const NO_POINT: u64 = u64::MAX;
const GOLDEN: &[u8] = include_bytes!("../tests/fixtures/adr114/workout");
/// `mkfat16.py --stale-work` old `/workout` (STALE_WORKOUT).
const OLD: &[u8] = b"1,5,0000\nok=1 rejected=0\n";

static ARMED: AtomicBool = AtomicBool::new(false);
static ASKED: AtomicBool = AtomicBool::new(false);
static AT_K: AtomicU64 = AtomicU64::new(NO_POINT);
static SYN: AtomicU64 = AtomicU64::new(0);
static POLICY: AtomicU8 = AtomicU8::new(0);
static SVCS: AtomicU64 = AtomicU64::new(0);

fn parse_num(t: &[u8]) -> Option<u64> {
    let (digits, radix) = match t {
        [b'0', b'x', rest @ ..] => (rest, 16),
        _ => (t, 10),
    };
    if digits.is_empty() {
        return None;
    }
    let mut v: u64 = 0;
    for &c in digits {
        let d = (c as char).to_digit(radix)? as u64;
        v = v.checked_mul(radix as u64)?.checked_add(d)?;
    }
    Some(v)
}

fn read_point() -> (u64, u64, u8) {
    let Some(b) = crate::fat::read_file("/wvseat", 64) else {
        return (NO_POINT, 0, 0);
    };
    let mut it = b.split(|&c| c == b' ' || c == b'\n' || c == b'\r').filter(|t| !t.is_empty());
    let k = it.next().and_then(parse_num);
    let syn = it.next().and_then(parse_num);
    let pol = match it.next() {
        None | Some(b"normal") => Some(0),
        Some(b"nostop") => Some(1),
        Some(b"parkall") => Some(2),
        Some(b"containall") => Some(3),
        _ => None,
    };
    match (k, syn, pol) {
        (Some(k), Some(s), Some(p)) => (k, s & 0x1ff_ffff, p),
        _ => (NO_POINT, 0, 0),
    }
}

/// Control policy for the armed run (0 = normal); read by the exception code.
pub fn policy() -> u8 {
    if ARMED.load(Ordering::SeqCst) { POLICY.load(Ordering::SeqCst) } else { 0 }
}

fn ask(k: u64, nr: Option<u64>) {
    if ASKED.swap(true, Ordering::SeqCst) {
        return;
    }
    let syn = SYN.load(Ordering::SeqCst);
    let shim = crate::el2::shim_present();
    let esr = shim && crate::el2::set_vsesr(syn);
    let set = esr && crate::el2::set_vse();
    let mut w = uart::raw();
    let _ = match nr {
        Some(nr) => write!(w, "workapp: virtual serror ask k={} svc={}", k, nr),
        None => write!(w, "workapp: virtual serror ask k={} svc=entry", k),
    };
    let _ = writeln!(
        w,
        " syn={:#x} el2-shim={} vsesr={} vse={}",
        syn,
        if shim { "yes" } else { "no" },
        if esr { "set" } else { "no" },
        if set { "set" } else { "no" }
    );
}

/// Workapp slot: read `/wvseat` and arm the next loader run.
pub fn arm() {
    let (k, syn, pol) = read_point();
    AT_K.store(k, Ordering::SeqCst);
    SYN.store(syn, Ordering::SeqCst);
    POLICY.store(pol, Ordering::SeqCst);
    SVCS.store(0, Ordering::SeqCst);
    ASKED.store(false, Ordering::SeqCst);
    ARMED.store(true, Ordering::SeqCst);
}

pub fn armed() -> bool {
    ARMED.load(Ordering::SeqCst)
}

/// Loader, just before the ERET into the armed run.
pub fn before_eret() {
    if armed() && AT_K.load(Ordering::SeqCst) == 0 {
        ask(0, None);
    }
}

/// Public SVC dispatcher, after the call's body ran (EL1, PSTATE.A masked).
pub fn after_svc(nr: u64) {
    if !armed() {
        return;
    }
    let k = SVCS.fetch_add(1, Ordering::SeqCst) + 1;
    if k == AT_K.load(Ordering::SeqCst) {
        ask(k, Some(nr));
    }
}

/// Loader, after the armed run returned (only reached if nothing parked).
pub fn after_run() {
    if !ARMED.swap(false, Ordering::SeqCst) {
        return;
    }
    let _ = writeln!(
        uart::raw(),
        "workapp: virtual serror run svcs={} asked={} killed={}",
        SVCS.load(Ordering::SeqCst),
        ASKED.load(Ordering::SeqCst) as u8,
        crate::syscall::app_killed() as u8
    );
}

/// Live root dirents named `name` (8.3, padded), read from the disk.
fn live_dirents(name: &[u8; 11]) -> usize {
    let mut b = [0u8; 512];
    if !crate::virtio::read_sector(0, &mut b) {
        return usize::MAX;
    }
    let reserved = u16::from_le_bytes([b[14], b[15]]) as u64;
    let fats = b[16] as u64;
    let root_ents = u16::from_le_bytes([b[17], b[18]]) as u64;
    let fat_sz = u16::from_le_bytes([b[22], b[23]]) as u64;
    let root = reserved + fats * fat_sz;
    let mut n = 0;
    for s in 0..(root_ents * 32 + 511) / 512 {
        if !crate::virtio::read_sector(root + s, &mut b) {
            return usize::MAX;
        }
        for i in 0..16 {
            let e = &b[i * 32..i * 32 + 32];
            if e[0] == 0 {
                return n;
            }
            if e[0] != 0xE5 && e[11] & 0x08 == 0 && &e[0..11] == name {
                n += 1;
            }
        }
    }
    n
}

/// After a killed run: what did the app leave on disk? Exactly one live
/// `/workout`, byte for byte the old file or the golden new one; else torn.
pub fn report_killed() -> bool {
    let live = live_dirents(b"WORKOUT    ");
    let tmp = live_dirents(b"WORKTMP    ");
    let data = crate::fat::read_file("/workout", 1024);
    let state = match data.as_deref() {
        Some(d) if live == 1 && d == OLD => "old",
        Some(d) if live == 1 && d == GOLDEN => "new",
        _ => "torn",
    };
    let _ = writeln!(
        uart::raw(),
        "workapp: virtual serror killed k={} workout={} live={} tmp={}",
        AT_K.load(Ordering::SeqCst),
        state,
        live,
        tmp
    );
    state != "torn"
}

/// After the second (clean) run in the same boot: golden `/workout`, no temp.
pub fn report_rerun(ok: bool) -> bool {
    let golden = crate::fat::read_file("/workout", 1024).as_deref() == Some(GOLDEN)
        && live_dirents(b"WORKOUT    ") == 1
        && live_dirents(b"WORKTMP    ") == 0;
    let _ = writeln!(
        uart::raw(),
        "workapp: virtual serror rerun exit={} workout={} bytes={}",
        if ok { 0 } else { 1 },
        if golden { "golden" } else { "other" },
        crate::fat::read_file("/workout", 1024).map(|d| d.len()).unwrap_or(0)
    );
    ok && golden
}
