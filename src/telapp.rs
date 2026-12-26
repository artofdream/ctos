//! ADR-121 T4: telemetry collector slot. FAT /telapp -> tel-libctos.
//!
//! Loads the ELF from the FAT16 image like /workapp, runs it as a KIND_APP
//! under the unchanged R4b/R4c caps, and prints the pages it mapped, the
//! lower-EL CPU ticks it used, and frame / handle / binding state after the
//! run. The host smoke compares /telout byte for byte with
//! tests/fixtures/adr121/telout. A virtual SError keeps the existing
//! fail-closed path. Not "has networking", not "has sockets".

use alloc::vec::Vec;
#[cfg(not(any(feature = "telsoak-100", feature = "telsoak-1000")))]
use core::fmt::Write;

use crate::fat;
#[cfg(not(any(feature = "telsoak-100", feature = "telsoak-1000")))]
use crate::loader;
#[cfg(not(any(feature = "telsoak-100", feature = "telsoak-1000")))]
use crate::timer;
#[cfg(not(any(feature = "telsoak-100", feature = "telsoak-1000")))]
use crate::uart;

include!(concat!(env!("OUT_DIR"), "/tel_libctos_meta.rs"));

const _: () = assert!(TELAPP_ELF_LEN > 64);
const _: () = assert!(TELAPP_LOAD_VA == 0x8000_2000);

const SLOT_PATH: &str = "/telapp";
const SLOT_MAX: usize = 64 * 1024;

pub(crate) fn read_slot() -> Option<Vec<u8>> {
    let out = fat::read_file(SLOT_PATH, SLOT_MAX)?;
    if out.len() != TELAPP_ELF_LEN || out[0] != 0x7f || &out[1..4] != b"ELF" {
        return None;
    }
    Some(out)
}

pub(crate) fn binding_is_free() -> bool {
    let r = crate::udpin::el0_bind(9000);
    crate::udpin::release_binding();
    r == crate::udpin::BIND_HANDLE
}

/// Number of PT_LOAD pages in the ELF (the loader maps one frame per page),
/// or None if it cannot be read.
pub(crate) fn pt_load_pages(elf: &[u8]) -> Option<usize> {
    let rd16 = |o: usize| -> Option<u64> { Some(u16::from_le_bytes(elf.get(o..o + 2)?.try_into().ok()?) as u64) };
    let rd32 = |o: usize| -> Option<u64> { Some(u32::from_le_bytes(elf.get(o..o + 4)?.try_into().ok()?) as u64) };
    let rd64 = |o: usize| -> Option<u64> { Some(u64::from_le_bytes(elf.get(o..o + 8)?.try_into().ok()?)) };
    let phoff = rd64(32)? as usize;
    let phentsize = rd16(54)? as usize;
    let phnum = rd16(56)? as usize;
    let mut pages: Vec<u64> = Vec::new();
    for i in 0..phnum {
        let o = phoff + i * phentsize;
        if rd32(o)? != 1 {
            continue;
        }
        let vaddr = rd64(o + 16)?;
        let memsz = rd64(o + 40)?;
        if memsz == 0 {
            continue;
        }
        let first = vaddr & !0xfff;
        let last = (vaddr + memsz - 1) & !0xfff;
        let mut p = first;
        while p <= last {
            if !pages.contains(&p) {
                pages.push(p);
            }
            p += 0x1000;
        }
    }
    Some(pages.len())
}

/// Runs /telapp if the slot exists. Absent slot: nothing to do (true).
pub fn observe_probe() -> bool {
    #[cfg(any(feature = "telsoak-100", feature = "telsoak-1000"))]
    {
        crate::telsoak::observe_probe()
    }
    #[cfg(not(any(feature = "telsoak-100", feature = "telsoak-1000")))]
    {
    if !crate::paging::mmu_enabled() || !crate::paging::user_map_ready() || !fat::mounted() {
        return true;
    }
    if !fat::has_name(SLOT_PATH) {
        return true;
    }
    let mut w = uart::raw();
    let Some(bytes) = read_slot() else {
        uart::write_str_raw("telapp: probe missed (slot)\n");
        return false;
    };
    let frames_before = crate::frame::allocated_frames();
    let pages = pt_load_pages(&bytes).map(|n| n + 1).unwrap_or(0);
    let _ = writeln!(w, "telapp: fat bytes={}", bytes.len());
    timer::enable_el0_cntpct();
    // Last line is "tel: ok ..." or "tel: idle ..." with ticks=<n>.
    #[cfg(feature = "telapp-vserror")]
    crate::wvserror::arm();
    let ran = loader::run_image_expecting_uart_range(&bytes, 30, 80);
    let cpu = crate::el0::app_cpu_ticks_used();
    let frames_after = crate::frame::allocated_frames();
    let handles = crate::syscall::app_open_handles();
    let binding_free = binding_is_free();
    let killed = crate::syscall::app_killed();
    let _ = writeln!(
        w,
        "telapp: run ok={} pages={} cpu_ticks={} frames_before={} frames_after={} open_handles={} binding_free={} killed={}",
        ran, pages, cpu, frames_before, frames_after, handles, binding_free, killed
    );
    let ok = ran && frames_after <= frames_before && handles == 0 && binding_free && !killed;
    if ok {
        uart::write_str_raw("telapp: ok\n");
    } else {
        uart::write_str_raw("telapp: probe missed\n");
    }
    ok
    }
}
