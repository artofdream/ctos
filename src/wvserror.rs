//! ADR-114 R3c (opt-in `workapp-vserror`, needs the ADR-111 EL2 shim): ask
//! the shim for a **virtual SError** (HCR_EL2.VSE) while the EL0 record app
//! `/workapp` runs. The point is read at run time from FAT `/wvseat`:
//! `0` = just before the ERET into the app, `k >= 1` = right after the body
//! of the app's k-th public SVC (so the kernel's disk work for that call is
//! done, as for an SError that arrives while the call runs). No file = no ask;
//! the run then prints its SVC count. Test-only; the default build has no
//! shim calls.
#![cfg(feature = "workapp-vserror")]

use core::fmt::Write;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::uart;

const NO_POINT: u64 = u64::MAX;

static ARMED: AtomicBool = AtomicBool::new(false);
static ASKED: AtomicBool = AtomicBool::new(false);
static AT_K: AtomicU64 = AtomicU64::new(NO_POINT);
static SVCS: AtomicU64 = AtomicU64::new(0);

fn read_point() -> u64 {
    let Some(b) = crate::fat::read_file("/wvseat", 16) else {
        return NO_POINT;
    };
    let mut k: u64 = 0;
    let mut any = false;
    for &c in b.iter() {
        match c {
            b'0'..=b'9' => {
                k = k.saturating_mul(10).saturating_add((c - b'0') as u64);
                any = true;
            }
            b'\n' | b'\r' | b' ' => break,
            _ => return NO_POINT,
        }
    }
    if any { k } else { NO_POINT }
}

fn ask(k: u64, nr: Option<u64>) {
    if ASKED.swap(true, Ordering::SeqCst) {
        return;
    }
    let shim = crate::el2::shim_present();
    let set = shim && crate::el2::set_vse();
    let mut w = uart::raw();
    let _ = match nr {
        Some(nr) => write!(w, "workapp: virtual serror ask k={} svc={}", k, nr),
        None => write!(w, "workapp: virtual serror ask k={} svc=entry", k),
    };
    let _ = writeln!(
        w,
        " el2-shim={} vse={}",
        if shim { "yes" } else { "no" },
        if set { "set" } else { "no" }
    );
}

/// Workapp slot: read `/wvseat` and arm the next loader run.
pub fn arm() {
    AT_K.store(read_point(), Ordering::SeqCst);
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

/// Loader, after the armed run returned (only reached if nothing stopped).
pub fn after_run() {
    if !ARMED.swap(false, Ordering::SeqCst) {
        return;
    }
    let _ = writeln!(
        uart::raw(),
        "workapp: virtual serror run svcs={} asked={}",
        SVCS.load(Ordering::SeqCst),
        ASKED.load(Ordering::SeqCst) as u8
    );
}
