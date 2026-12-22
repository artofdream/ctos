//! ADR-114 R2b: first target workload slot. FAT `/workapp` → `work-libctos`.
//!
//! Loads the published ELF beside the eight catalog samples, maps it with
//! the A3 loader, and `ERET`s. The EL0 app follows the R1 record spec
//! (docs/03-adr/ADR-114-r1-record-spec.md): it deletes a stale `/workout`
//! (`fs_unlink`, R2a), reads FAT `/workin`, and writes FAT `/workout`. The
//! host smoke compares `/workout` byte for byte against
//! `tests/fixtures/adr114/workout`. ADR-114 R2c: the app's success marker
//! is `work: ok records=33 rejected=22 ticks=<n>` (`ticks` is a CNTPCT_EL0
//! count over `run()`, variable digit width). This slot proves the trip
//! ran, the app exited 0, and the last UART length is in the golden-marker
//! range. Coarse QEMU TCG timing, not a benchmark, not a restart path,
//! not a soak. A virtual SError keeps the existing fail-closed path
//! (ADR-053 / ADR-112).

use alloc::vec::Vec;
use core::fmt::Write;
use core::sync::atomic::{AtomicBool, Ordering};

use crate::fat;
use crate::timer;
use crate::loader;
use crate::paging;
use crate::uart;

include!(concat!(env!("OUT_DIR"), "/work_libctos_meta.rs"));

const _: () = assert!(WORKAPP_ELF_LEN > 64);
const _: () = assert!(WORKAPP_LOAD_VA == 0x8000_2000);

const SLOT_PATH: &str = "/workapp";
const IN_PATH: &str = "/workin";
const SLOT_MAX: usize = 64 * 1024;
/// Last `uart_write` from `user/work-libctos` on the golden input is
/// `work: ok records=33 rejected=22 ticks=<n>\n`. `n` is a decimal
/// CNTPCT delta with no leading zeros, so the length varies.
/// `work: ok records=33 rejected=22 ticks=1\n` is 40 bytes;
/// `ticks=` plus a 20-digit u64 is 59 bytes. A `work: fail` marker
/// is shorter and fails this slot closed.
const WORKAPP_UART_MIN: u64 = 40;
const WORKAPP_UART_MAX: u64 = 59;

static FAT_OK: AtomicBool = AtomicBool::new(false);
static LOAD_OK: AtomicBool = AtomicBool::new(false);

pub(crate) fn read_slot() -> Option<Vec<u8>> {
    let out = fat::read_file(SLOT_PATH, SLOT_MAX)?;
    if out.len() != WORKAPP_ELF_LEN || out[0] != 0x7f || &out[1..4] != b"ELF" {
        return None;
    }
    Some(out)
}

/// Serial proof: FAT `/workapp` parsed and `ERET`ed, app exited 0.
#[allow(dead_code)]
pub fn observe_probe() -> bool {
    FAT_OK.store(false, Ordering::SeqCst);
    LOAD_OK.store(false, Ordering::SeqCst);
    if !paging::mmu_enabled() || !paging::user_map_ready() || !fat::mounted() {
        return false;
    }
    if !fat::has_name(SLOT_PATH) || !fat::has_name(IN_PATH) {
        return false;
    }
    let Some(bytes) = read_slot() else {
        return false;
    };
    let Ok(img) = loader::parse_elf64(&bytes) else {
        return false;
    };
    let mut w = uart::raw();
    let _ = writeln!(w, "workapp: fat bytes={}", bytes.len());
    FAT_OK.store(true, Ordering::SeqCst);
    // EL0PCTEN is also set in timer::init; set it here so a test that
    // calls observe_probe without going through boot still works.
    timer::enable_el0_cntpct();
    #[cfg(feature = "workapp-vserror")]
    crate::wvserror::arm();
    #[cfg(feature = "workapp-powercut-cue")]
    crate::syscall::arm_workapp_powercut_after_writes(1);
    let ran = loader::run_image_expecting_uart_range(&bytes, WORKAPP_UART_MIN, WORKAPP_UART_MAX);
    #[cfg(feature = "workapp-powercut-cue")]
    crate::syscall::disarm_workapp_powercut();
    if !ran {
        // ADR-114 R3c: a contained virtual SError killed only this app; the
        // kernel goes on. The killed run is fail closed (exit status 1).
        if crate::syscall::app_killed() {
            if let Some((esr, elr, far)) = crate::el0::last_app_fault() {
                let _ = writeln!(
                    w,
                    "workapp: fail reason=fault esr={:#x} elr={:#x} far={:#x} exit=1",
                    esr, elr, far
                );
            } else if let Some((used, max, elr)) = crate::el0::last_app_cpu_limit() {
                let _ = writeln!(
                    w,
                    "workapp: fail reason=cpu ticks={} max={} elr={:#x} exit=1",
                    used, max, elr
                );
            } else {
                let _ = writeln!(w, "workapp: fail reason=serror exit=1");
                // Test build: check what the killed app left on disk, then run
                // the app once more in the same boot; it must give the golden file.
                #[cfg(feature = "workapp-vserror")]
                {
                    let left_ok = crate::wvserror::report_killed();
                    let again = loader::run_image_expecting_uart_range(&bytes, WORKAPP_UART_MIN, WORKAPP_UART_MAX);
                    if crate::wvserror::report_rerun(again) && left_ok {
                        let _ = writeln!(w, "workapp: mapped segs={} entry={:#x}", img.nseg, img.entry);
                        let _ = writeln!(w, "workapp: ok");
                        LOAD_OK.store(true, Ordering::SeqCst);
                        return true;
                    }
                }
            }
        }
        return false;
    }
    let _ = writeln!(w, "workapp: mapped segs={} entry={:#x}", img.nseg, img.entry);
    let _ = writeln!(w, "workapp: ok");
    LOAD_OK.store(true, Ordering::SeqCst);
    true
}

#[cfg(test)]
use crate::vfs;

#[cfg(test)]
#[test_case]
fn workapp_fat_is_elf() {
    assert!(fat::mounted(), "FAT16 must mount so /workapp can exist");
    assert!(fat::has_name(SLOT_PATH), "ADR-114 R2b slot is FAT /workapp");
    assert!(fat::has_name(IN_PATH), "ADR-114 R1 golden input is FAT /workin");
    let bytes = read_slot().expect("VFS /workapp must be an ELF");
    assert_eq!(&bytes[0..4], b"\x7fELF");
    let img = loader::parse_elf64(&bytes).expect("workapp ELF must parse");
    assert_eq!(img.entry, paging::EL0_PAGE);
    assert!(img.nseg >= 1);
}

#[cfg(test)]
#[test_case]
fn workapp_load_from_fat_erets() {
    assert!(paging::mmu_enabled());
    assert!(
        observe_probe(),
        "workapp slot must load FAT /workapp, ERET, process /workin, and print workapp: ok"
    );
    assert!(FAT_OK.load(Ordering::SeqCst));
    assert!(LOAD_OK.load(Ordering::SeqCst));
    assert!(fat::has_name("/workout"), "work app must leave FAT /workout");
}

#[cfg(test)]
#[test_case]
fn workapp_paths_are_fat() {
    assert_eq!(SLOT_PATH, "/workapp");
    for p in [SLOT_PATH, IN_PATH, "/workout"] {
        assert!(vfs::valid_path(p));
        assert_eq!(vfs::resolve(p), Ok(vfs::Backend::Fat16));
    }
}
