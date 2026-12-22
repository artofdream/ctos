//! GICv2 on QEMU `virt` (FR-08 / M5).
//!
//! `-machine virt` (QEMU 8.2) defaults to GICv2. Distributor `0x0800_0000`,
//! CPU interface `0x0801_0000`. This is not a GICv3 redistributor driver
//! and not a Raspberry Pi interrupt controller. See ADR-006.

#[cfg(feature = "smp2-probe")]
use core::sync::atomic::{AtomicU64, Ordering};

use crate::timer;
use crate::uart;

/// QEMU virt GICv2 distributor (see QEMU `hw/arm/virt.c` / `virt.h`).
const GICD_BASE: usize = 0x0800_0000;
/// QEMU virt GICv2 CPU interface.
const GICC_BASE: usize = 0x0801_0000;

const GICD_CTLR: usize = 0x000;
const GICD_TYPER: usize = 0x004;
const GICD_ISENABLER: usize = 0x100;
const GICD_IPRIORITYR: usize = 0x400;
#[cfg(feature = "smp2-probe")]
const GICD_SGIR: usize = 0xf00;

const GICC_CTLR: usize = 0x000;
const GICC_PMR: usize = 0x004;
const GICC_IAR: usize = 0x00c;
const GICC_EOIR: usize = 0x010;

const GICD_CTLR_ENABLE: u32 = 1;
const GICC_CTLR_ENABLE: u32 = 1;
const GICC_PMR_ALLOW_ALL: u32 = 0xff;
const PPI_PRIORITY: u8 = 0xa0;
#[cfg(feature = "smp2-probe")]
const SGI_PRIORITY: u8 = 0x90;
const SPURIOUS_ID: u32 = 1023;

/// ADR-117 (S7, `smp2-probe`): dedicated GICv2 SGI ID for cross-core
/// reschedule wakeups (SGIs are 0..=15; #1 avoids #0).
#[cfg(feature = "smp2-probe")]
pub const RESCHED_SGI_ID: u32 = 1;

#[cfg(feature = "smp2-probe")]
static PER_CPU_SGI_SENT: [AtomicU64; crate::percpu::NCPU] =
    [const { AtomicU64::new(0) }; crate::percpu::NCPU];
#[cfg(feature = "smp2-probe")]
static PER_CPU_SGI_RECEIVED: [AtomicU64; crate::percpu::NCPU] =
    [const { AtomicU64::new(0) }; crate::percpu::NCPU];
#[cfg(feature = "smp2-probe")]
static PER_CPU_LAST_SGI_SRC: [AtomicU64; crate::percpu::NCPU] =
    [const { AtomicU64::new(u64::MAX) }; crate::percpu::NCPU];

unsafe fn write32(base: usize, offset: usize, value: u32) {
    core::ptr::write_volatile((crate::paging::mmio_va(base) + offset) as *mut u32, value);
}

unsafe fn read32(base: usize, offset: usize) -> u32 {
    core::ptr::read_volatile((crate::paging::mmio_va(base) + offset) as *const u32)
}

unsafe fn write8(base: usize, offset: usize, value: u8) {
    core::ptr::write_volatile((crate::paging::mmio_va(base) + offset) as *mut u8, value);
}

fn dsb_ish() {
    unsafe {
        core::arch::asm!("dsb ish", options(nostack, preserves_flags));
    }
}

/// Enable Group-0 forwarding on the distributor and CPU interface.
///
/// Default: Group 0 signals as **IRQ** (`GICC_CTLR.FIQEn` clear). ADR-043
/// temporarily sets FIQEn for the standing lower-EL FIQ probe only.
pub fn init() {
    unsafe {
        write32(GICD_BASE, GICD_CTLR, 0);
        write32(GICC_BASE, GICC_CTLR, 0);
        write32(GICC_BASE, GICC_PMR, GICC_PMR_ALLOW_ALL);
        write32(GICD_BASE, GICD_CTLR, GICD_CTLR_ENABLE);
        write32(GICC_BASE, GICC_CTLR, GICC_CTLR_ENABLE);
    }
    dsb_ish();
}

/// ADR-104 (S4, `smp2-probe`): enable *this* core's banked CPU interface
/// only (core 0 already ran [`init`], which also enables the distributor).
#[cfg(feature = "smp2-probe")]
pub fn init_this_cpu() {
    unsafe {
        write32(GICC_BASE, GICC_CTLR, 0);
        write32(GICC_BASE, GICC_PMR, GICC_PMR_ALLOW_ALL);
        write32(GICC_BASE, GICC_CTLR, GICC_CTLR_ENABLE);
    }
    dsb_ish();
}

/// `GICC_CTLR.FIQEn` — when set, Group 0 interrupts signal as FIQ (GICv2).
const GICC_CTLR_FIQEN: u32 = 1 << 3;

/// Route Group-0 interrupts as FIQ for the ADR-043 standing probe.
/// Caller must restore via [`route_group0_as_irq`] so the IRQ path stays live.
pub fn route_group0_as_fiq() {
    unsafe {
        let ctlr = read32(GICC_BASE, GICC_CTLR);
        write32(GICC_BASE, GICC_CTLR, ctlr | GICC_CTLR_FIQEN);
    }
    dsb_ish();
}

/// Restore Group-0 → IRQ (clear FIQEn). Default after [`init`].
pub fn route_group0_as_irq() {
    unsafe {
        let ctlr = read32(GICC_BASE, GICC_CTLR);
        write32(GICC_BASE, GICC_CTLR, ctlr & !GICC_CTLR_FIQEN);
    }
    dsb_ish();
}

/// Same ack/EOI path as IRQ: Group 0 uses `GICC_IAR` / `GICC_EOIR`.
pub fn handle_fiq() {
    handle_irq();
}

/// Enable one PPI (16..=31) at a mid priority. PPIs are CPU-private.
pub fn enable_ppi(id: u32) {
    assert!((16..32).contains(&id), "not a PPI");
    unsafe {
        write8(GICD_BASE, GICD_IPRIORITYR + id as usize, PPI_PRIORITY);
        write32(GICD_BASE, GICD_ISENABLER, 1 << id);
    }
    dsb_ish();
}

/// ADR-117 (S7, `smp2-probe`): enable one SGI (0..=15) on this CPU interface.
#[cfg(feature = "smp2-probe")]
pub fn enable_sgi(id: u32) {
    assert!(id < 16, "not an SGI");
    unsafe {
        write8(GICD_BASE, GICD_IPRIORITYR + id as usize, SGI_PRIORITY);
        write32(GICD_BASE, GICD_ISENABLER, 1 << id);
    }
    dsb_ish();
}

/// ADR-117 (S7, `smp2-probe`): send a Group-0 SGI (`id` in 0..=15) to one
/// target CPU via GICv2 `GICD_SGIR` (TargetListFilter=0b00).
#[cfg(feature = "smp2-probe")]
pub fn send_sgi(target_cpu: usize, id: u32) {
    assert!(id < 16, "not an SGI");
    assert!(target_cpu < 8, "GICv2 CPUTargetList is 8 bits");
    let val = ((1u32 << target_cpu) << 16) | (id & 0x0f);
    unsafe {
        // Order prior stores (e.g. runq enqueue) before SGI delivery.
        core::arch::asm!("dsb ishst", options(nostack, preserves_flags));
        write32(GICD_BASE, GICD_SGIR, val);
    }
    dsb_ish();
    if id == RESCHED_SGI_ID {
        let cpu = crate::percpu::id();
        PER_CPU_SGI_SENT[cpu].fetch_add(1, Ordering::SeqCst);
    }
}

#[cfg(feature = "smp2-probe")]
pub fn sgi_sent_count(cpu: usize) -> u64 {
    PER_CPU_SGI_SENT[cpu.min(crate::percpu::NCPU - 1)].load(Ordering::SeqCst)
}

#[cfg(feature = "smp2-probe")]
pub fn sgi_received_count(cpu: usize) -> u64 {
    PER_CPU_SGI_RECEIVED[cpu.min(crate::percpu::NCPU - 1)].load(Ordering::SeqCst)
}

#[cfg(feature = "smp2-probe")]
pub fn last_sgi_src(cpu: usize) -> u64 {
    PER_CPU_LAST_SGI_SRC[cpu.min(crate::percpu::NCPU - 1)].load(Ordering::SeqCst)
}

pub fn ack() -> u32 {
    unsafe { read32(GICC_BASE, GICC_IAR) }
}

pub fn eoi(iar: u32) {
    unsafe {
        write32(GICC_BASE, GICC_EOIR, iar);
    }
    dsb_ish();
}

pub fn mask_irqs() {
    unsafe {
        core::arch::asm!("msr daifset, #2", "isb", options(nostack, preserves_flags));
    }
}

pub fn unmask_irqs() {
    unsafe {
        core::arch::asm!("msr daifclr, #2", "isb", options(nostack, preserves_flags));
    }
}

/// Acknowledge, dispatch the timer PPI (and S7 reschedule SGI under
/// `smp2-probe`), then EOI. Uses raw UART only.
pub fn handle_irq() {
    let iar = ack();
    let id = iar & 0x3ff;
    if id == timer::PPI {
        timer::on_interrupt();
    } else {
        #[cfg(feature = "smp2-probe")]
        if id == RESCHED_SGI_ID {
            let cpu = crate::percpu::id();
            let src = ((iar >> 10) & 0x7) as u64;
            PER_CPU_LAST_SGI_SRC[cpu].store(src, Ordering::SeqCst);
            PER_CPU_SGI_RECEIVED[cpu].fetch_add(1, Ordering::SeqCst);
        } else if id <= SPURIOUS_ID {
            uart::write_str_raw("irq: unexpected\n");
        }
        #[cfg(not(feature = "smp2-probe"))]
        if id <= SPURIOUS_ID {
            uart::write_str_raw("irq: unexpected\n");
        }
    }
    if id < 1020 {
        eoi(iar);
    }
}

#[allow(dead_code)] // `#[test_case]` read-back.
pub fn typer() -> u32 {
    unsafe { read32(GICD_BASE, GICD_TYPER) }
}

#[allow(dead_code)] // `#[test_case]` read-back.
pub fn cpu_enabled() -> bool {
    unsafe { read32(GICC_BASE, GICC_CTLR) & GICC_CTLR_ENABLE != 0 }
}

#[cfg(test)]
#[test_case]
fn gicd_typer_readable() {
    // GICv2 TYPER is non-zero on virt (CPU-number field at least).
    assert_ne!(typer(), 0);
    assert!(cpu_enabled());
}
