//! EL0 first mile + user-TTBR0 read + standing context (P-SEC-3 / ADR-013).
//!
//! Deliberate `ERET` to EL0 on a one-page trampoline (UXN-clear, PXN).
//! `eret_to_el0` switches to a user TTBR0 that omits kernel `.data`/heap.
//! Four first-mile probes, then back to EL1:
//! - `SVC #0` returns via the lower-EL sync slot (`el0: svc`)
//! - `BR x0` to kernel `.data` must take a lower-EL IABORT (`el0: nx kernel`)
//! - `LDR` from kernel `.data` must take a lower-EL DABORT (`el0: no kernel read`)
//! - Standing dual-SVC on the user TTBR0 (`el0: standing` / `el0: restored`)
//!
//! Track A / A4 (ADR-024) promotes standing EL0 to the **supported path**
//! for a loaded freestanding image: `is_active()` is a real-task flag,
//! the A3 loader is how the payload appears, and the task runs until
//! `SYS_EXIT`. Unexpected lower-EL sync while a task is standing
//! restores fail-closed (`el0: restore-fail`) instead of parking.
//!
//! `is_active()` is true only while that standing context exists.
//! Lower-EL IRQ while standing is taken and returns to EL0 (ADR-040/041).
//! Lower-EL FIQ while standing is taken when GICC FIQEn is armed (ADR-043).
//! ADR-045 wires `eret_to_el0_serror` (A clear) + EXPECT for a standing
//! SError probe; QEMU 10 virt+`-cpu cortex-a57` has no working host inject
//! (`inject-nmi` → machine does not provide NMIs on virt TCG; ADR-081),
//! so hello keeps `el0: serror-park` when the taken path does not fire.
//! Default `ERET` to EL0 clears IRQ mask (ADR-041) and still masks A;
//! short non-standing trampoline probes stay masked.
//! PAN is typically unimplemented on `-cpu cortex-a57`. After
//! ADR-037/038 identity `.data`/heap tears, the standing/EL0 trampoline
//! path is `MSR TTBR0` + `ISB` only — no `TLBI VMALLE1` (ADR-039). ASID
//! isolation lives in `src/asid.rs`. TTBR1 private page + high-VA EL1
//! fetch live in `src/ttbr1.rs` (ADR-016 / ADR-017).
//! See el0.md. Not “EL0 isolated.”

use core::fmt::Write;
use core::hint::black_box;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};

use crate::exception;
use crate::gic;
use crate::frame;
use crate::loader;
use crate::paging;
use crate::timer;
use crate::uart;

/// AArch64 `SVC #0`.
const SVC0_A64: u32 = 0xD4000001;
/// AArch64 `SVC #1` (standing announce).
const SVC1_A64: u32 = 0xD4000021;
/// AArch64 `SVC #2` (standing restore).
const SVC2_A64: u32 = 0xD4000041;
/// AArch64 `MOVZ X1, #0x51A4` — user ran at EL0 after the first SVC.
const MOVZ_X1_MAGIC: u32 = 0xD28A3481;
/// AArch64 `BR X0`.
const BR_X0_A64: u32 = 0xD61F0000;
/// AArch64 `LDR X1, [X0]`.
const LDR_X1_X0_A64: u32 = 0xF9400001;
/// AArch64 `STR X1, [X0]` (ADR-092 G2 store probe).
const STR_X1_X0_A64: u32 = 0xF9000001;
/// AArch64 `BRK #0` — reached only if the probed store completed.
const BRK0_A64: u32 = 0xD4200000;
/// Kernel `.data` word the EL0 store targets through its TTBR1 alias.
static KERNEL_WRITE_BAIT: AtomicU64 = AtomicU64::new(WRITE_BAIT_MAGIC);
const WRITE_BAIT_MAGIC: u64 = 0xC705_BA17_C705_BA17;
/// Map-window slot for the EL0 read-only target page (ADR-092 G2).
pub const WRITE_URO_VA: u64 = paging::EL0_STORE_RO_VA;
/// AArch64 `RET` — payload if the UXN probe failed and EL0 ran kernel data.
const RET_A64: u32 = 0xD65F03C0;

/// Kernel-image data the EL0 fetch must *not* execute (UXN on identity RAM).
#[used]
pub(crate) static mut KERNEL_DATA_BAIT: [u32; 2] = [RET_A64, RET_A64];

static ENTERED: crate::percpu::Banked<AtomicBool> = crate::banked!(AtomicBool::new(false));
static NX_OK: crate::percpu::Banked<AtomicBool> = crate::banked!(AtomicBool::new(false));
static READ_OK: crate::percpu::Banked<AtomicBool> = crate::banked!(AtomicBool::new(false));
static ACTIVE: crate::percpu::Banked<AtomicBool> = crate::banked!(AtomicBool::new(false));
static USER_PC: crate::percpu::Banked<AtomicU64> = crate::banked!(AtomicU64::new(0));
static USER_SP: crate::percpu::Banked<AtomicU64> = crate::banked!(AtomicU64::new(0));
static USER_TTBR: crate::percpu::Banked<AtomicU64> = crate::banked!(AtomicU64::new(0));
/// 0 = none, 1 = ADR-013 probe, 2 = A4 standing task (ADR-024),
/// 3 = loader-launched EL0 app (ADR-114 R3e / R3.3).
static KIND: crate::percpu::Banked<AtomicU8> = crate::banked!(AtomicU8::new(0));
static TASK_ACTIVE_SEEN: crate::percpu::Banked<AtomicBool> = crate::banked!(AtomicBool::new(false));
static TASK_EXIT_SEEN: crate::percpu::Banked<AtomicBool> = crate::banked!(AtomicBool::new(false));
static RESTORE_FAIL_SEEN: crate::percpu::Banked<AtomicBool> = crate::banked!(AtomicBool::new(false));
static APP_FAULT_SEEN: crate::percpu::Banked<AtomicBool> = crate::banked!(AtomicBool::new(false));
static APP_FAULT_ESR: crate::percpu::Banked<AtomicU64> = crate::banked!(AtomicU64::new(0));
static APP_FAULT_ELR: crate::percpu::Banked<AtomicU64> = crate::banked!(AtomicU64::new(0));
static APP_FAULT_FAR: crate::percpu::Banked<AtomicU64> = crate::banked!(AtomicU64::new(0));
static APP_CPU_LIMIT: crate::percpu::Banked<AtomicU64> = crate::banked!(AtomicU64::new(0));
static APP_CPU_TICKS: crate::percpu::Banked<AtomicU64> = crate::banked!(AtomicU64::new(0));
static APP_CPU_EXCEEDED: crate::percpu::Banked<AtomicBool> = crate::banked!(AtomicBool::new(false));
static APP_CPU_ELR: crate::percpu::Banked<AtomicU64> = crate::banked!(AtomicU64::new(0));

const KIND_NONE: u8 = 0;
const KIND_PROBE: u8 = 1;
const KIND_TASK: u8 = 2;
const KIND_APP: u8 = 3;

/// Unused map-window page. The A4 fault probe `BR`s here (unmapped).
const TASK_FAULT_VA: u64 = paging::MAP_WINDOW + 8 * 4096;

/// True only while a standing user context is installed (ADR-013 / ADR-024).
#[allow(dead_code)] // hello build has no caller; `#[test_case]` + handler do.
pub fn is_active() -> bool {
    ACTIVE.load(Ordering::SeqCst)
}

/// True while a loaded **task** (not the dual-SVC probe) is standing.
#[allow(dead_code)]
pub fn is_task() -> bool {
    is_active() && KIND.load(Ordering::SeqCst) == KIND_TASK
}

/// True while a loader-launched EL0 **app** is standing (ADR-114 R3e / R3.3).
#[allow(dead_code)]
pub fn is_app() -> bool {
    is_active() && KIND.load(Ordering::SeqCst) == KIND_APP
}

/// Active per-CPU user TTBR0 (0 when no standing user context is installed).
#[allow(dead_code)]
pub(crate) fn active_ttbr0() -> u64 {
    USER_TTBR.load(Ordering::SeqCst)
}

/// Drop the standing flag and saved user PC/SP/TTBR0. Handler + teardown.
pub(crate) fn clear_active() {
    ACTIVE.store(false, Ordering::SeqCst);
    KIND.store(KIND_NONE, Ordering::SeqCst);
    USER_PC.store(0, Ordering::SeqCst);
    USER_SP.store(0, Ordering::SeqCst);
    USER_TTBR.store(0, Ordering::SeqCst);
}

/// Install a bounded standing **probe** context (ADR-013 / A1–A3 trips).
pub(crate) fn install_standing(pc: u64, sp: u64, ttbr: u64) {
    USER_PC.store(pc, Ordering::SeqCst);
    USER_SP.store(sp, Ordering::SeqCst);
    USER_TTBR.store(ttbr, Ordering::SeqCst);
    KIND.store(KIND_PROBE, Ordering::SeqCst);
    ACTIVE.store(true, Ordering::SeqCst);
}

/// Install a standing **task** (ADR-024). Payload comes from the A3 loader.
pub(crate) fn install_task(pc: u64, sp: u64, ttbr: u64) {
    USER_PC.store(pc, Ordering::SeqCst);
    USER_SP.store(sp, Ordering::SeqCst);
    USER_TTBR.store(ttbr, Ordering::SeqCst);
    KIND.store(KIND_TASK, Ordering::SeqCst);
    ACTIVE.store(true, Ordering::SeqCst);
    task_line("el0: task-enter\n");
}

/// Install a loader-launched EL0 **app** context (ADR-114 R3e / R3.3).
/// Unexpected lower-EL synchronous faults record (esr, elr, far), clear
/// active state, and unwind to EL1 instead of parking the kernel.
pub(crate) fn install_app(pc: u64, sp: u64, ttbr: u64) {
    APP_FAULT_SEEN.store(false, Ordering::SeqCst);
    APP_FAULT_ESR.store(0, Ordering::SeqCst);
    APP_FAULT_ELR.store(0, Ordering::SeqCst);
    APP_FAULT_FAR.store(0, Ordering::SeqCst);
    APP_CPU_LIMIT.store(0, Ordering::SeqCst);
    APP_CPU_TICKS.store(0, Ordering::SeqCst);
    APP_CPU_EXCEEDED.store(false, Ordering::SeqCst);
    APP_CPU_ELR.store(0, Ordering::SeqCst);
    USER_PC.store(pc, Ordering::SeqCst);
    USER_SP.store(sp, Ordering::SeqCst);
    USER_TTBR.store(ttbr, Ordering::SeqCst);
    KIND.store(KIND_APP, Ordering::SeqCst);
    ACTIVE.store(true, Ordering::SeqCst);
}

/// ADR-114 R4b: arm the per-app lower-EL timer tick budget (0 = disabled).
pub(crate) fn arm_app_cpu_budget(max_ticks: u64) {
    APP_CPU_TICKS.store(0, Ordering::SeqCst);
    APP_CPU_EXCEEDED.store(false, Ordering::SeqCst);
    APP_CPU_ELR.store(0, Ordering::SeqCst);
    APP_CPU_LIMIT.store(max_ticks, Ordering::SeqCst);
}

/// ADR-114 R4b: disarm the per-app CPU tick budget after ERET returns.
/// Keeps exceeded snapshot intact so callers can inspect last_app_cpu_limit().
pub(crate) fn disarm_app_cpu_budget() {
    if !APP_CPU_EXCEEDED.load(Ordering::SeqCst) {
        APP_CPU_LIMIT.store(0, Ordering::SeqCst);
    }
}

/// ADR-121 T4: lower-EL CPU ticks charged to the last KIND_APP run.
#[allow(dead_code)]
pub(crate) fn app_cpu_ticks_used() -> u64 {
    APP_CPU_TICKS.load(Ordering::SeqCst)
}

/// ADR-114 R4b: charge one CNTP timer tick to a standing KIND_APP.
/// Returns true when the app reaches its tick budget and has been cleared.
pub(crate) fn app_cpu_tick(elr: u64) -> bool {
    if !is_app() {
        return false;
    }
    let limit = APP_CPU_LIMIT.load(Ordering::SeqCst);
    if limit == 0 {
        return false;
    }
    let used = APP_CPU_TICKS.fetch_add(1, Ordering::SeqCst).saturating_add(1);
    if used >= limit {
        APP_CPU_ELR.store(elr, Ordering::SeqCst);
        APP_CPU_EXCEEDED.store(true, Ordering::SeqCst);
        clear_active();
        return true;
    }
    false
}

/// ADR-114 R4b: (ticks_used, max_ticks, elr) if the last KIND_APP was
/// preempted for exceeding its CPU tick budget.
#[allow(dead_code)]
pub fn last_app_cpu_limit() -> Option<(u64, u64, u64)> {
    if APP_CPU_EXCEEDED.load(Ordering::SeqCst) {
        Some((
            APP_CPU_TICKS.load(Ordering::SeqCst),
            APP_CPU_LIMIT.load(Ordering::SeqCst),
            APP_CPU_ELR.load(Ordering::SeqCst),
        ))
    } else {
        None
    }
}

/// ADR-105: in the SMP build both cores enter tasks at once, so task lines
/// go through the `UART` lock (whole lines). Default build: raw as before.
pub(crate) fn task_line(s: &str) {
    #[cfg(feature = "smp2-probe")]
    {
        use core::fmt::Write;
        let mut g = uart::UART.lock();
        let _ = g.write_str(s);
    }
    #[cfg(not(feature = "smp2-probe"))]
    uart::write_str_raw(s);
}

pub(crate) fn reset_task_flags() {
    TASK_ACTIVE_SEEN.store(false, Ordering::SeqCst);
    TASK_EXIT_SEEN.store(false, Ordering::SeqCst);
    RESTORE_FAIL_SEEN.store(false, Ordering::SeqCst);
}

/// `SYS_YIELD` / `SYS_UART_WRITE` saw `is_active()` on a standing task.
pub(crate) fn note_active_while_standing() {
    if !is_task() {
        return;
    }
    if !TASK_ACTIVE_SEEN.swap(true, Ordering::SeqCst) {
        task_line("el0: task-active\n");
    }
}

/// `SYS_EXIT` restore. Probe trips just clear; a task prints and records.
pub(crate) fn restore_exit() {
    if is_task() {
        TASK_EXIT_SEEN.store(true, Ordering::SeqCst);
        task_line("el0: task-exit\n");
        task_line("el0: task-restored\n");
    }
    clear_active();
}

/// Unexpected lower-EL sync while a task is standing: restore, do not park.
pub(crate) fn restore_fault() -> bool {
    if !is_task() {
        return false;
    }
    RESTORE_FAIL_SEEN.store(true, Ordering::SeqCst);
    clear_active();
    true
}

/// ADR-114 R3e (R3.3): unexpected lower-EL synchronous fault while a
/// loader-launched EL0 app is standing. Record (esr, elr, far) and clear
/// active state so the kernel can tear down the app and keep running.
pub(crate) fn fault_app(esr: u64, elr: u64, far: u64) -> bool {
    if !is_app() {
        return false;
    }
    APP_FAULT_ESR.store(esr, Ordering::SeqCst);
    APP_FAULT_ELR.store(elr, Ordering::SeqCst);
    APP_FAULT_FAR.store(far, Ordering::SeqCst);
    APP_FAULT_SEEN.store(true, Ordering::SeqCst);
    clear_active();
    true
}

/// ADR-114 R3e (R3.3): (esr, elr, far) recorded if the last loader-launched
/// EL0 app terminated with a synchronous fault.
#[allow(dead_code)]
pub fn last_app_fault() -> Option<(u64, u64, u64)> {
    if !APP_FAULT_SEEN.load(Ordering::SeqCst) {
        return None;
    }
    Some((
        APP_FAULT_ESR.load(Ordering::SeqCst),
        APP_FAULT_ELR.load(Ordering::SeqCst),
        APP_FAULT_FAR.load(Ordering::SeqCst),
    ))
}

#[allow(dead_code)]
pub(crate) fn task_active_seen() -> bool {
    TASK_ACTIVE_SEEN.load(Ordering::SeqCst)
}

#[allow(dead_code)]
pub(crate) fn task_exit_seen() -> bool {
    TASK_EXIT_SEEN.load(Ordering::SeqCst)
}

#[allow(dead_code)]
pub(crate) fn restore_fail_seen() -> bool {
    RESTORE_FAIL_SEEN.load(Ordering::SeqCst)
}

/// True after a successful SVC round-trip on this boot (first mile only).
#[allow(dead_code)]
pub fn entered_and_returned() -> bool {
    ENTERED.load(Ordering::SeqCst)
}

/// True after the lower-EL UXN / translation IABORT on kernel data was caught.
#[allow(dead_code)]
pub fn kernel_data_fetch_faulted() -> bool {
    NX_OK.load(Ordering::SeqCst)
}

/// True after the lower-EL DABORT on a kernel `.data` load was caught.
#[allow(dead_code)]
pub fn kernel_data_read_faulted() -> bool {
    READ_OK.load(Ordering::SeqCst)
}

fn sync_icache(ptr: *const u32) {
    let x = ptr as u64;
    unsafe {
        core::arch::asm!(
            "dc cvau, {x}",
            "dsb ish",
            "ic ivau, {x}",
            "dsb ish",
            "isb",
            x = in(reg) x,
            options(nostack, preserves_flags),
        );
    }
}

fn with_el0_page<F: FnOnce(*mut u32, u64) -> bool>(f: F) -> bool {
    let Some(pa) = frame::alloc() else {
        return false;
    };
    let va = paging::EL0_PAGE;
    if !paging::map_el0_exec(va, pa) {
        frame::free(pa);
        return false;
    }
    let ptr = va as *mut u32;
    let ok = f(ptr, va);
    let _ = paging::unmap_page(va);
    frame::free(pa);
    ok
}

fn write_instr(ptr: *mut u32, insn: u32) {
    unsafe {
        core::ptr::write_volatile(ptr, insn);
        core::ptr::write_volatile(ptr.add(1), insn);
    }
    sync_icache(ptr);
}

fn write_standing(ptr: *mut u32) {
    unsafe {
        core::ptr::write_volatile(ptr, SVC1_A64);
        core::ptr::write_volatile(ptr.add(1), MOVZ_X1_MAGIC);
        core::ptr::write_volatile(ptr.add(2), SVC2_A64);
    }
    sync_icache(ptr);
    sync_icache(unsafe { ptr.add(1) });
    sync_icache(unsafe { ptr.add(2) });
}

/// AArch64 `WFI` — wait for the lower-EL IRQ probe (ADR-040).
const WFI_A64: u32 = 0xD503207F;

/// Standing dual-SVC with a `WFI` between announce and restore so a
/// timer IRQ can be taken from EL0 and return (ADR-040).
fn write_irq_standing(ptr: *mut u32) {
    unsafe {
        core::ptr::write_volatile(ptr, SVC1_A64);
        core::ptr::write_volatile(ptr.add(1), WFI_A64);
        core::ptr::write_volatile(ptr.add(2), MOVZ_X1_MAGIC);
        core::ptr::write_volatile(ptr.add(3), SVC2_A64);
    }
    sync_icache(ptr);
    sync_icache(unsafe { ptr.add(1) });
    sync_icache(unsafe { ptr.add(2) });
    sync_icache(unsafe { ptr.add(3) });
}

/// Timer IRQ taken from standing EL0 via **default** `eret_to_el0`
/// (IRQ-unmasked SPSR), then dual-SVC restore (ADR-041; path from ADR-040).
fn irq_while_standing() -> bool {
    if is_active() || !paging::user_map_ready() {
        return false;
    }
    with_el0_page(|ptr, va| {
        write_irq_standing(ptr);
        let user_sp = va + 4096;
        exception::arm_el0_standing();
        exception::arm_el0_irq();
        install_standing(va, user_sp, paging::user_ttbr0());
        if !is_active() {
            clear_active();
            return false;
        }
        timer::arm_soon();
        // ADR-041: prove the tick without eret_to_el0_irq_enabled.
        unsafe {
            exception::eret_to_el0(black_box(va), 0, user_sp);
        }
        if is_active() {
            clear_active();
            return false;
        }
        exception::el0_irq_caught()
            && exception::el0_standing_caught()
            && exception::el0_restored_caught()
    })
}

/// Timer as **FIQ** from standing EL0 (ADR-043): temporarily set GICC FIQEn,
/// enter with F clear / I set, `WFI`, then restore Group-0 → IRQ.
fn fiq_while_standing() -> bool {
    if is_active() || !paging::user_map_ready() {
        return false;
    }
    with_el0_page(|ptr, va| {
        write_irq_standing(ptr);
        let user_sp = va + 4096;
        exception::arm_el0_standing();
        exception::arm_el0_fiq();
        install_standing(va, user_sp, paging::user_ttbr0());
        if !is_active() {
            clear_active();
            return false;
        }
        gic::route_group0_as_fiq();
        timer::arm_soon();
        unsafe {
            exception::eret_to_el0_fiq(black_box(va), 0, user_sp);
        }
        gic::route_group0_as_irq();
        if is_active() {
            clear_active();
            return false;
        }
        exception::el0_fiq_caught()
            && exception::el0_standing_caught()
            && exception::el0_restored_caught()
    })
}

/// AArch64 `MOVZ X2, #0xffff` — A-clear spin window for host inject (TCG).
/// Was `#0x4000` (ADR-045); lengthened under ADR-083 so QMP inject can land.
const MOVZ_X2_FFFF: u32 = 0xD28FFFE2;
#[cfg(not(feature = "b2-serror"))]
const MOVZ_X3_0010: u32 = 0xD2800203; /* MOVZ X3, #0x10 — enough with QMP stop */
/// ADR-085 B2-P: `MOVZ X3, #0xffff` — outer spin long enough for a host
/// QMP stop/inject/cont to land while EL0 runs at native KVM speed
/// (≈0xffff*0xffff iterations, a few seconds on Graviton). Opt-in only.
#[cfg(feature = "b2-serror")]
const MOVZ_X3_B2: u32 = 0xD29FFFE3;
const SUBS_X3_1: u32 = 0xF1000463; /* SUBS X3, X3, #1 */
const B_NE_BACK4: u32 = 0x54FFFF81; /* B.NE -4 → inner MOVZ X2 */
/// AArch64 `SUBS X2, X2, #1`.
const SUBS_X2_1: u32 = 0xF1000442;
/// AArch64 `B.NE` to previous insn (spin back to SUBS).
const B_NE_BACK1: u32 = 0x54FFFFE1;

/// Standing dual-SVC with a bounded spin (not WFI) so a host SError inject
/// can land while A is clear. WFI would hang forever if inject fails because
/// SPSR masks I/F (ADR-045). Keep the spin short on TCG.
fn write_serror_standing(ptr: *mut u32) {
    // Nested spin ≈ 0x10 * 0xffff iters so QMP stop/inject/cont can land (ADR-083).
    unsafe {
        core::ptr::write_volatile(ptr, SVC1_A64);
        #[cfg(not(feature = "b2-serror"))]
        core::ptr::write_volatile(ptr.add(1), MOVZ_X3_0010);
        #[cfg(feature = "b2-serror")]
        core::ptr::write_volatile(ptr.add(1), MOVZ_X3_B2);
        core::ptr::write_volatile(ptr.add(2), MOVZ_X2_FFFF);
        core::ptr::write_volatile(ptr.add(3), SUBS_X2_1);
        core::ptr::write_volatile(ptr.add(4), B_NE_BACK1);
        core::ptr::write_volatile(ptr.add(5), SUBS_X3_1);
        core::ptr::write_volatile(ptr.add(6), B_NE_BACK4);
        core::ptr::write_volatile(ptr.add(7), MOVZ_X1_MAGIC);
        core::ptr::write_volatile(ptr.add(8), SVC2_A64);
    }
    for i in 0..9 {
        sync_icache(unsafe { ptr.add(i) });
    }
}

/// Standing EL0 with A clear (ADR-045). Returns true only if lower-EL SError
/// was taken and the dual-SVC restored. Without a working host inject this
/// returns false and the hello path prints `el0: serror-park`.
fn serror_while_standing() -> bool {
    if is_active() || !paging::user_map_ready() {
        return false;
    }
    with_el0_page(|ptr, va| {
        write_serror_standing(ptr);
        let user_sp = va + 4096;
        let mut w = uart::raw();
        // UART cue for host QMP before ERET (ADR-045 / ADR-044 H1).
        let _ = writeln!(w, "el0: serror-arm");
        exception::arm_el0_standing();
        exception::arm_el0_serror();
        install_standing(va, user_sp, paging::user_ttbr0());
        if !is_active() {
            clear_active();
            return false;
        }
        // ADR-111 (N2): ask the EL2 shim for a virtual SError (HCR_EL2.VSE)
        // just before the A-clear ERET. Opt-in build only.
        #[cfg(feature = "el2-vserror")]
        {
            let shim = crate::el2::shim_present();
            let set = shim && crate::el2::set_vse();
            let _ = writeln!(
                uart::raw(),
                "el0: virtual serror ask el2-shim={} vse={} masked={}",
                if shim { "yes" } else { "no" },
                if set { "set" } else { "no" },
                if cfg!(feature = "el2-vserror-masked") { "yes" } else { "no" }
            );
        }
        unsafe {
            #[cfg(feature = "el2-vserror-masked")]
            exception::eret_to_el0_masked(black_box(va), 0, user_sp);
            #[cfg(not(feature = "el2-vserror-masked"))]
            exception::eret_to_el0_serror(black_box(va), 0, user_sp);
        }
        #[cfg(feature = "el2-vserror")]
        if crate::el2::shim_present() {
            crate::el2::clear_vse();
        }
        if is_active() {
            clear_active();
            return false;
        }
        exception::el0_serror_caught()
            && exception::el0_standing_caught()
            && exception::el0_restored_caught()
    })
}

/// ADR-110 (N1): cpu1 standing-EL0 SError probe. Same standing code page and
/// EXPECT flags (banked per core) as the single-core probe, but its own arm
/// cue `smp: cpu1 serror-arm` so the host injects with HMP `nmi` and
/// `cpu-index` of its choice. Fail-closed: `taken=yes` only if core 1's
/// lower-EL SError handler ran and the standing trip restored.
/// `smp2-serror-masked` ERETs with PSTATE.A set (negative).
#[cfg(feature = "smp2-serror-probe")]
pub fn cpu1_serror_probe() -> bool {
    let masked = cfg!(feature = "smp2-serror-masked");
    let line = crate::smp::line;
    if crate::percpu::id() != 1 || is_active() || !paging::user_map_ready() {
        line(format_args!("smp: cpu1 serror missed (not cpu1 / no user map)"));
        return false;
    }
    let taken = with_el0_page(|ptr, va| {
        write_serror_standing(ptr);
        let user_sp = va + 4096;
        line(format_args!(
            "smp: cpu1 serror-arm masked={} cpu=1",
            if masked { "yes" } else { "no" }
        ));
        exception::arm_el0_standing();
        exception::arm_el0_serror();
        install_standing(va, user_sp, paging::user_ttbr0());
        if !is_active() {
            clear_active();
            return false;
        }
        unsafe {
            if masked {
                exception::eret_to_el0_masked(black_box(va), 0, user_sp);
            } else {
                exception::eret_to_el0_serror(black_box(va), 0, user_sp);
            }
        }
        if is_active() {
            clear_active();
            return false;
        }
        exception::el0_serror_caught()
            && exception::el0_standing_caught()
            && exception::el0_restored_caught()
    });
    line(format_args!(
        "smp: cpu1 serror {} masked={} cpu=1",
        if taken { "taken=yes" } else { "park taken=no" },
        if masked { "yes" } else { "no" }
    ));
    taken
}

/// ADR-085 B2-P: standalone standing-EL0 SError probe (KVM host inject).
/// Prints `el0: serror-arm`; the lower-EL SError handler prints bare
/// `el0: serror` only if the SError is actually taken. Otherwise prints
/// `el0: serror-park`. No GIC/timer dependency.
/// ADR-112 (B3): after `b2: taken` it prints `b2: esr=0x%08x`, the
/// `ESR_EL1` the handler saw, so the host can check its chosen syndrome.
#[cfg(feature = "b2-serror")]
pub fn observe_b2_serror() -> bool {
    if !paging::mmu_enabled() || !paging::user_map_ready() {
        uart::write_str_raw("b2: probe missed (mmu/user map)\n");
        return false;
    }
    let taken = serror_while_standing();
    if taken {
        uart::write_str_raw("b2: taken\n");
        let _ = writeln!(uart::raw(), "b2: esr={:#010x}", exception::b2_serror_esr());
    } else {
        uart::write_str_raw("el0: serror-park\n");
        uart::write_str_raw("b2: not taken\n");
    }
    taken
}

fn svc_roundtrip() -> bool {
    with_el0_page(|ptr, va| {
        write_instr(ptr, SVC0_A64);
        let user_sp = va + 4096;
        exception::arm_el0_svc();
        // Non-standing: mask IRQ so a mid-probe tick does not park.
        unsafe {
            exception::eret_to_el0_masked(black_box(va), 0, user_sp);
        }
        exception::el0_svc_caught()
    })
}

fn kernel_data_iabort() -> bool {
    with_el0_page(|ptr, va| {
        write_instr(ptr, BR_X0_A64);
        // EL0 uses TTBR0 only — pass the identity VA of kernel .data.
        let bait = paging::identity_pa(core::ptr::addr_of!(KERNEL_DATA_BAIT) as u64);
        let user_sp = va + 4096;
        exception::arm_el0_iabort();
        unsafe {
            exception::eret_to_el0_masked(black_box(va), bait, user_sp);
        }
        exception::el0_iabort_caught()
    })
}

/// Dual-SVC standing user on the user TTBR0. Not a trampoline-only flag:
/// the first SVC stays at EL0; the user `MOVZ` must run before restore.
fn stand_and_restore() -> bool {
    if is_active() || !paging::user_map_ready() {
        return false;
    }
    with_el0_page(|ptr, va| {
        write_standing(ptr);
        let user_sp = va + 4096;
        exception::arm_el0_standing();
        install_standing(va, user_sp, paging::user_ttbr0());
        if !is_active()
            || USER_PC.load(Ordering::SeqCst) != va
            || USER_SP.load(Ordering::SeqCst) != user_sp
            || USER_TTBR.load(Ordering::SeqCst) != paging::user_ttbr0()
        {
            clear_active();
            return false;
        }
        unsafe {
            exception::eret_to_el0(black_box(va), 0, user_sp);
        }
        if is_active() {
            clear_active();
            return false;
        }
        exception::el0_standing_caught() && exception::el0_restored_caught()
    })
}

fn kernel_data_read_fault() -> bool {
    if !paging::user_map_ready() {
        return false;
    }
    let bait = paging::identity_pa(core::ptr::addr_of!(KERNEL_DATA_BAIT) as u64);
    if paging::user_mapped(bait) {
        return false;
    }
    with_el0_page(|ptr, va| {
        write_instr(ptr, LDR_X1_X0_A64);
        let user_sp = va + 4096;
        exception::arm_el0_dabort();
        unsafe {
            exception::eret_to_el0_masked(black_box(va), bait, user_sp);
        }
        exception::el0_dabort_caught()
    })
}

/// ADR-092 (G2): run `MOVZ X1, #magic; STR X1, [X0]; BRK #0` at EL0 with
/// `X0 = target`. Returns `(kind, esr, far, elr, code_va)`.
fn el0_store_at(target: u64) -> Option<(u64, u64, u64, u64, u64)> {
    let mut res = None;
    let ran = with_el0_page(|ptr, va| {
        unsafe {
            core::ptr::write_volatile(ptr, MOVZ_X1_MAGIC);
            core::ptr::write_volatile(ptr.add(1), STR_X1_X0_A64);
            core::ptr::write_volatile(ptr.add(2), BRK0_A64);
        }
        sync_icache(ptr);
        sync_icache(unsafe { ptr.add(1) });
        sync_icache(unsafe { ptr.add(2) });
        exception::arm_el0_write();
        // Non-standing short probe: IRQ masked (ADR-041).
        unsafe {
            exception::eret_to_el0_masked(black_box(va), target, va + 4096);
        }
        let (kind, esr, far, elr) = exception::el0_write_result();
        res = Some((kind, esr, far, elr, va));
        true
    });
    if ran {
        res
    } else {
        None
    }
}

/// Check one store probe result and print `el0: write-fault …` or a fail line.
fn report_store(name: &str, target: u64, r: Option<(u64, u64, u64, u64, u64)>, intact: bool) -> bool {
    let mut w = uart::raw();
    let Some((kind, esr, far, elr, code_va)) = r else {
        let _ = writeln!(w, "el0: write-bad {} va={:#x} setup", name, target);
        return false;
    };
    let level = exception::el0_store_perm_level(esr);
    if kind == 2 {
        let _ = writeln!(w, "el0: write-succeeded {} va={:#x} esr={:#x}", name, target, esr);
        return false;
    }
    if kind != 1 || level == 0 || far != target || elr != code_va + 4 || !intact {
        let _ = writeln!(
            w,
            "el0: write-bad {} va={:#x} kind={} esr={:#x} far={:#x} elr={:#x} intact={}",
            name, target, kind, esr, far, elr, intact
        );
        return false;
    }
    let _ = writeln!(
        w,
        "el0: write-fault {} va={:#x} esr={:#x} far={:#x} ec=0x24 wnr=1 dfsc=perm-l{}",
        name, target, esr, far, level
    );
    true
}

/// ADR-092 (G2): EL0 stores to (a) kernel `.data` through its TTBR1 alias
/// (mapped EL1-RW, EL0-none) and (b) an EL0 read-only user page must each
/// take a lower-EL permission-fault data abort with WnR = 1, FAR = target,
/// ELR = the `STR`, and leave the target unchanged.
fn el0_write_faults() -> bool {
    if !paging::user_map_ready() {
        return false;
    }
    // (a) Kernel data via TTBR1 (TTBR1 walks stay live while EL0 runs).
    let bait = paging::to_high_va(paging::identity_pa(core::ptr::addr_of!(KERNEL_WRITE_BAIT) as u64));
    KERNEL_WRITE_BAIT.store(WRITE_BAIT_MAGIC, Ordering::SeqCst);
    let rk = el0_store_at(bait);
    let k_intact = KERNEL_WRITE_BAIT.load(Ordering::SeqCst) == WRITE_BAIT_MAGIC;
    if !report_store("kernel", bait, rk, k_intact) {
        return false;
    }
    // (b) EL0 read-only user page. Fill via the TTBR1 RAM alias: PAN blocks
    // EL1 access through the EL0-accessible mapping.
    let Some(pa) = frame::alloc() else {
        return false;
    };
    let alias = paging::to_high_va(pa) as *mut u64;
    unsafe { core::ptr::write_volatile(alias, WRITE_BAIT_MAGIC) };
    #[cfg(not(feature = "write-leak-probe"))]
    let mapped = paging::map_el0_ro(WRITE_URO_VA, pa);
    // Negative build: the "read-only" page is really EL0-RW, so the store
    // must complete and the probe must report `el0: write-succeeded`.
    #[cfg(feature = "write-leak-probe")]
    let mapped = paging::map_el0_rw(WRITE_URO_VA, pa);
    if !mapped {
        frame::free(pa);
        let mut w = uart::raw();
        let _ = writeln!(w, "el0: write-bad user-ro va={:#x} map", WRITE_URO_VA);
        return false;
    }
    let ru = el0_store_at(WRITE_URO_VA);
    let _ = paging::unmap_page(WRITE_URO_VA);
    let u_intact = unsafe { core::ptr::read_volatile(alias) } == WRITE_BAIT_MAGIC;
    frame::free(pa);
    if !report_store("user-ro", WRITE_URO_VA, ru, u_intact) {
        return false;
    }
    let mut w = uart::raw();
    let _ = writeln!(w, "el0: write-ok kernel,user-ro");
    true
}

/// Serial proof: SVC, cannot execute kernel data, cannot read kernel data.
#[allow(dead_code)] // hello kernel only; cargo test uses the cases below.
pub fn observe_probe() -> bool {
    if !paging::mmu_enabled() || !paging::user_map_ready() {
        return false;
    }
    if !svc_roundtrip() {
        return false;
    }
    ENTERED.store(true, Ordering::SeqCst);
    if !kernel_data_iabort() {
        return false;
    }
    NX_OK.store(true, Ordering::SeqCst);
    if !kernel_data_read_fault() {
        return false;
    }
    READ_OK.store(true, Ordering::SeqCst);
    // ADR-092 (G2): EL0 cannot write kernel data or its own read-only page.
    if !el0_write_faults() {
        return false;
    }
    if !stand_and_restore() {
        return false;
    }
    // ADR-041: taken lower-EL IRQ while standing via default ERET.
    if !irq_while_standing() {
        return false;
    }
    // ADR-043: taken lower-EL FIQ while standing (GICC FIQEn + F-clear).
    if !fiq_while_standing() {
        return false;
    }
    // ADR-045: A-clear standing window for host QMP/`inject-nmi`.
    // On QEMU 10 virt+cortex-a57 the inject fails (no TYPE_NMI) — keep park.
    let serror_taken = serror_while_standing();
    // ADR-039: entry/return/stay used MSR TTBR0 + ISB only. Require the
    // identity tears that made dropping VMALLE1 honest.
    if !paging::identity_data_ready() || !paging::identity_heap_ready() {
        return false;
    }
    let mut w = uart::raw();
    let _ = writeln!(w, "el0: irq-default");
    if serror_taken {
        // Handler already printed `el0: serror`. Do not also print park.
    } else {
        // Honesty: taken path Planned until a working host inject exists.
        let _ = writeln!(w, "el0: serror-park");
    }
    let _ = writeln!(w, "el0: no-vmalle1");
    let _ = writeln!(w, "el0: ok");
    true
}

/// A4 / ADR-024: loaded app as a standing task until exit, plus fail-closed
/// restore on an unexpected EL0 fault. Not isolation. Not app hosting.
fn fault_task_restores() -> bool {
    if is_active() || !paging::user_map_ready() {
        return false;
    }
    reset_task_flags();
    with_el0_page(|ptr, va| {
        write_instr(ptr, BR_X0_A64);
        let user_sp = va + 4096;
        install_task(va, user_sp, paging::user_ttbr0());
        unsafe {
            exception::eret_to_el0(black_box(va), TASK_FAULT_VA, user_sp);
        }
        !is_active() && restore_fail_seen()
    })
}

/// Serial proof: standing task via the A3 loader + fail-closed fault restore.
#[allow(dead_code)] // hello kernel only; cargo test uses the cases below.
pub fn observe_standing_task() -> bool {
    if !paging::mmu_enabled() || !paging::user_map_ready() {
        return false;
    }
    if !loader::run_hello_as_task() {
        return false;
    }
    if !fault_task_restores() {
        return false;
    }
    let mut w = uart::raw();
    let _ = writeln!(w, "el0: task-ok");
    true
}

#[cfg(test)]
#[test_case]
fn el0_is_not_active_at_rest() {
    assert!(
        !is_active(),
        "no standing EL0 context outside stand_and_restore"
    );
}

#[cfg(test)]
#[test_case]
fn standing_el0_enter_leave() {
    assert!(!is_active(), "must start inactive");
    assert!(
        stand_and_restore(),
        "standing user must SVC #1, run at EL0, SVC #2, then restore"
    );
    assert!(!is_active(), "teardown must clear is_active()");
}

#[cfg(test)]
#[test_case]
fn standing_task_runs_until_exit() {
    assert!(!is_active(), "must start inactive");
    assert!(
        loader::run_hello_as_task(),
        "loaded A3 hello must stand as a task until SYS_EXIT"
    );
    assert!(!is_active(), "exit must clear is_active()");
    assert!(!is_task());
    assert!(task_active_seen(), "yield/uart must see is_active() true");
    assert!(task_exit_seen(), "SYS_EXIT must restore the standing task");
}

#[cfg(test)]
#[test_case]
fn standing_task_fault_restores() {
    assert!(!is_active(), "must start inactive");
    assert!(
        fault_task_restores(),
        "unexpected EL0 fault must restore fail-closed"
    );
    assert!(!is_active(), "fault restore must clear is_active()");
    assert!(restore_fail_seen());
}

#[cfg(test)]
#[test_case]
fn el0_svc_roundtrip() {
    assert!(paging::mmu_enabled());
    assert!(svc_roundtrip(), "ERET to EL0 must return via the SVC stub");
}

#[cfg(test)]
#[test_case]
fn el0_cannot_execute_kernel_data() {
    assert!(paging::mmu_enabled());
    assert!(
        kernel_data_iabort(),
        "EL0 fetch of kernel .data must take a lower-EL IABORT"
    );
}

#[cfg(test)]
#[test_case]
fn el0_cannot_read_kernel_data() {
    assert!(paging::mmu_enabled());
    assert!(paging::user_map_ready());
    assert!(
        kernel_data_read_fault(),
        "EL0 load of kernel .data must take a lower-EL DABORT"
    );
}

#[cfg(test)]
#[test_case]
fn pan_feature_id_readable() {
    // Isolation stays Planned. Historical a57 lacked PAN; default is cortex-a76 (ADR-079).
    // Do not treat a missing PAN feature as a Failed probe.
    let _ = paging::pan_implemented();
}

#[cfg(test)]
#[test_case]
fn lower_el_irq_while_standing() {
    assert!(!is_active(), "must start inactive");
    assert!(
        irq_while_standing(),
        "timer IRQ from standing EL0 via default eret_to_el0 must return"
    );
    assert!(!is_active(), "teardown must clear is_active()");
}

#[cfg(test)]
#[test_case]
fn lower_el_irq_default_eret() {
    // Same probe as lower_el_irq_while_standing: enters via default
    // eret_to_el0 (SPSR I-clear), not a dedicated irq_enabled helper.
    assert!(!is_active(), "must start inactive");
    assert!(
        irq_while_standing(),
        "ADR-041: default standing ERET must take a timer IRQ"
    );
    assert!(!is_active(), "teardown must clear is_active()");
}

#[cfg(test)]
#[test_case]
fn lower_el_fiq_while_standing() {
    assert!(!is_active(), "must start inactive");
    assert!(
        fiq_while_standing(),
        "ADR-043: timer as FIQ from standing EL0 must return"
    );
    assert!(!is_active(), "teardown must clear is_active()");
}

// ADR-045: no `#[test_case]` for taken SError — needs host QMP inject, and
// QEMU 10 virt+`-cpu cortex-a57` reports "machine does not provide NMIs".
// Smoke may attempt QMP; park marker stays the Verified honesty line.


#[cfg(test)]
#[test_case]
fn el0_entry_without_vmalle1() {
    assert!(
        paging::identity_data_ready() && paging::identity_heap_ready(),
        "ADR-039 requires identity .data + heap tears before dropping VMALLE1"
    );
    assert!(
        kernel_data_read_fault(),
        "EL0 must still DABORT on identity kernel .data without TLBI VMALLE1"
    );
    assert!(
        stand_and_restore(),
        "standing dual-SVC must work without TLBI VMALLE1 on the trampoline"
    );
}


/// ADR-092 (G2): EL0 stores to kernel data (TTBR1) and to an EL0-RO page
/// take a lower-EL permission fault (WnR = 1, FAR = target) and change nothing.
#[cfg(test)]
#[test_case]
fn el0_store_to_kernel_and_ro_page_faults() {
    assert!(!is_active(), "must start inactive");
    assert!(el0_write_faults(), "EL0 store must permission-fault on kernel data and an EL0-RO page");
    assert!(!is_active());
}

#[cfg(test)]
core::arch::global_asm!(
    r#"
    .section .rodata
    .balign 4
    .global __el0_neon_probe_start
    __el0_neon_probe_start:
        // Verify EL0 sees zeroed FP/SIMD state on entry (no kernel or prior-EL0 leak).
        mov x2, xzr
        umov x3, v0.d[0]
        orr x2, x2, x3
        umov x3, v0.d[1]
        orr x2, x2, x3
        umov x3, v1.d[0]
        orr x2, x2, x3
        umov x3, v8.d[0]
        orr x2, x2, x3
        umov x3, v8.d[1]
        orr x2, x2, x3
        umov x3, v15.d[0]
        orr x2, x2, x3
        umov x3, v31.d[0]
        orr x2, x2, x3
        umov x3, v31.d[1]
        orr x2, x2, x3
        mrs x3, fpcr
        orr x2, x2, x3
        mrs x3, fpsr
        orr x2, x2, x3
        cbnz x2, 1f

        // Execute NEON in EL0: v2 = v0 + v1 = 0x4466, plus v8 = 0x5566, v31 = 0x7788.
        movz x4, #0x1122
        dup v0.2d, x4
        movz x5, #0x3344
        dup v1.2d, x5
        movz x6, #0x5566
        dup v8.2d, x6
        movz x7, #0x7788
        dup v31.2d, x7
        add v2.2d, v0.2d, v1.2d

        // Standing syscall (SYS_YIELD = 18, immediate ABI): kernel saves/restores q0..q31, fpcr, fpsr.
        svc #18

        // Verify EL0 NEON state survived the syscall intact.
        umov x9, v2.d[0]
        movz x10, #0x4466
        cmp x9, x10
        b.ne 2f
        umov x9, v8.d[1]
        movz x10, #0x5566
        cmp x9, x10
        b.ne 3f
        umov x9, v31.d[0]
        movz x10, #0x7788
        cmp x9, x10
        b.ne 4f

        // Leave non-zero poison in v0/v8/v31 and exit with status 0 (SYS_EXIT = 16).
        mov x0, #0
        svc #16
    1:
        mov x0, #10
        svc #16
    2:
        mov x0, #20
        svc #16
    3:
        mov x0, #30
        svc #16
    4:
        mov x0, #40
        svc #16
    .global __el0_neon_probe_end
    __el0_neon_probe_end:
    "#
);

#[cfg(test)]
#[test_case]
fn fp_neon_el0_preserved_across_svc_and_isolated() {
    unsafe extern "C" {
        static __el0_neon_probe_start: u32;
        static __el0_neon_probe_end: u32;
    }
    assert!(paging::user_map_ready());
    let frames_before = frame::allocated_frames();
    let ok = with_el0_page(|ptr, va| {
        let start = core::ptr::addr_of!(__el0_neon_probe_start);
        let end = core::ptr::addr_of!(__el0_neon_probe_end);
        let nwords = unsafe { end.offset_from(start) as usize };
        assert!(nwords > 0 && nwords * 4 <= 2048);
        crate::pan::with_user_access(|| {
            for i in 0..nwords {
                unsafe {
                    let w = core::ptr::read(start.add(i));
                    core::ptr::write_volatile(ptr.add(i), w);
                }
            }
        });
        for i in (0..nwords).step_by(16) {
            sync_icache(unsafe { ptr.add(i) });
        }
        sync_icache(unsafe { ptr.add(nwords - 1) });

        let user_sp = va + 4096;

        // Run 1: poison EL1 v0/v8/v15/v31 before ERET; EL0 must see all zeros,
        // execute NEON across SYS_YIELD, and exit 0 while EL1's callee-saved v8 survives.
        crate::syscall::reset_probe_flags();
        install_app(va, user_sp, paging::user_ttbr0());
        let el1_v8_after: u64;
        unsafe {
            core::arch::asm!(
                "movz x9, #0xbeef",
                "dup v0.2d, x9",
                "movz x10, #0xcafe",
                "dup v8.2d, x10",
                "movz x11, #0xdead",
                "dup v15.2d, x11",
                "movz x12, #0xf00d",
                "dup v31.2d, x12",
                out("x9") _,
                out("x10") _,
                out("x11") _,
                out("x12") _,
                out("v0") _,
                out("v8") _,
                out("v15") _,
                out("v31") _,
            );
            exception::eret_to_el0_masked(black_box(va), 0, user_sp);
            core::arch::asm!(
                "umov {v}, v8.d[0]",
                v = out(reg) el1_v8_after,
            );
        }
        if is_active() {
            clear_active();
            return false;
        }
        assert!(crate::syscall::exit_seen(), "Run 1 must SYS_EXIT");
        assert_eq!(
            crate::syscall::last_exit_status(),
            0,
            "Run 1 NEON check failed (10=entry leak, 20/30/40=svc clobber)"
        );
        assert_eq!(
            el1_v8_after, 0xcafe,
            "EL1 callee-saved v8 must survive EL0 NEON run"
        );

        // Run 2: immediately after Run 1 left poison in v0/v8/v31, Run 2 must
        // see all zeros on entry (proving zero cross-app EL0->EL0 FP/SIMD leak).
        crate::syscall::reset_probe_flags();
        install_app(va, user_sp, paging::user_ttbr0());
        unsafe {
            exception::eret_to_el0_masked(black_box(va), 0, user_sp);
        }
        if is_active() {
            clear_active();
            return false;
        }
        assert!(crate::syscall::exit_seen(), "Run 2 must SYS_EXIT");
        assert_eq!(
            crate::syscall::last_exit_status(),
            0,
            "Run 2 saw non-zero FP/SIMD state from Run 1 (cross-app leak!)"
        );
        true
    });
    assert!(ok);
    assert_eq!(frames_before, frame::allocated_frames());
}


#[cfg(test)]
core::arch::global_asm!(
    r#"
    .section .rodata
    .balign 4
    .global __el0_neon_irq_probe_start
    __el0_neon_irq_probe_start:
        // 1. Verify zeroed FP/SIMD state on entry (q0, q7, q8, q15, q16, q31, fpcr, fpsr).
        mov x2, xzr
        umov x3, v0.d[0]
        orr x2, x2, x3
        umov x3, v7.d[1]
        orr x2, x2, x3
        umov x3, v8.d[0]
        orr x2, x2, x3
        umov x3, v15.d[1]
        orr x2, x2, x3
        umov x3, v16.d[0]
        orr x2, x2, x3
        umov x3, v31.d[1]
        orr x2, x2, x3
        mrs x3, fpcr
        orr x2, x2, x3
        mrs x3, fpsr
        orr x2, x2, x3
        cbnz x2, 1f

        // 2. Load distinct 128-bit sentinel patterns across q0..q31 plus non-zero FPCR & FPSR.
        movz x4, #0x1001
        dup v0.2d, x4
        movz x4, #0x1002
        dup v1.2d, x4
        movz x4, #0x1007
        dup v7.2d, x4
        movz x4, #0x1008
        dup v8.2d, x4
        movz x4, #0x100f
        dup v15.2d, x4
        movz x4, #0x1010
        dup v16.2d, x4
        movz x4, #0x1017
        dup v23.2d, x4
        movz x4, #0x101f
        dup v31.2d, x4
        // FPCR: RMode = 0b01 (RP, bit 22 = 0x0040_0000).
        movz x4, #0x0040, lsl #16
        msr fpcr, x4
        // FPSR: IOC | IXC = 0x11.
        movz x4, #0x0011
        msr fpsr, x4

        // 3. Trap via SYS_YIELD (EL1 actively clobbers v0..v7, v16..v31, fpcr, fpsr).
        svc #18

        // 4. Spin long enough for >= 2 CNTP timer IRQs (~25 ms) while IRQs are enabled;
        //    EL1 IRQ handler also actively clobbers v0..v7, v16..v31, fpcr, fpsr.
        mrs x5, cntfrq_el0
        lsr x5, x5, #5          // ~31 ms (cntfrq / 32)
        mrs x6, cntpct_el0
        add x6, x6, x5
    5:
        mrs x7, cntpct_el0
        cmp x7, x6
        b.lo 5b

        // 5. Verify EVERY sentinel survived both SYS_YIELD and timer IRQs intact.
        umov x9, v0.d[0]
        movz x10, #0x1001
        cmp x9, x10
        b.ne 2f
        umov x9, v1.d[1]
        movz x10, #0x1002
        cmp x9, x10
        b.ne 2f
        umov x9, v7.d[0]
        movz x10, #0x1007
        cmp x9, x10
        b.ne 2f
        umov x9, v8.d[1]
        movz x10, #0x1008
        cmp x9, x10
        b.ne 2f
        umov x9, v15.d[0]
        movz x10, #0x100f
        cmp x9, x10
        b.ne 2f
        umov x9, v16.d[1]
        movz x10, #0x1010
        cmp x9, x10
        b.ne 2f
        umov x9, v23.d[0]
        movz x10, #0x1017
        cmp x9, x10
        b.ne 2f
        umov x9, v31.d[1]
        movz x10, #0x101f
        cmp x9, x10
        b.ne 2f
        mrs x9, fpcr
        movz x10, #0x0040, lsl #16
        cmp x9, x10
        b.ne 3f
        mrs x9, fpsr
        movz x10, #0x0011
        cmp x9, x10
        b.ne 4f

        mov x0, #0
        svc #16
    1:
        mov x0, #10
        svc #16
    2:
        mov x0, #20
        svc #16
    3:
        mov x0, #30
        svc #16
    4:
        mov x0, #40
        svc #16
    .global __el0_neon_irq_probe_end
    __el0_neon_irq_probe_end:
    "#
);

#[cfg(test)]
#[test_case]
fn fp_neon_el0_preserved_across_timer_irq_and_svc() {
    unsafe extern "C" {
        static __el0_neon_irq_probe_start: u32;
        static __el0_neon_irq_probe_end: u32;
    }
    assert!(paging::user_map_ready());
    crate::timer::enable_el0_cntpct();
    let frames_before = frame::allocated_frames();
    let ok = with_el0_page(|ptr, va| {
        let start = core::ptr::addr_of!(__el0_neon_irq_probe_start);
        let end = core::ptr::addr_of!(__el0_neon_irq_probe_end);
        let nwords = unsafe { end.offset_from(start) as usize };
        assert!(nwords > 0 && nwords * 4 <= 2048);
        crate::pan::with_user_access(|| {
            for i in 0..nwords {
                unsafe {
                    let w = core::ptr::read(start.add(i));
                    core::ptr::write_volatile(ptr.add(i), w);
                }
            }
        });
        for i in (0..nwords).step_by(16) {
            sync_icache(unsafe { ptr.add(i) });
        }
        sync_icache(unsafe { ptr.add(nwords - 1) });

        let user_sp = va + 4096;
        crate::syscall::reset_probe_flags();
        install_app(va, user_sp, paging::user_ttbr0());
        arm_app_cpu_budget(200);
        exception::set_test_clobber_el1_fp(true);
        crate::timer::arm_app_tick();
        unsafe {
            exception::eret_to_el0(black_box(va), 0, user_sp);
        }
        crate::timer::stop();
        exception::set_test_clobber_el1_fp(false);
        disarm_app_cpu_budget();
        if is_active() {
            clear_active();
            return false;
        }
        let ticks = app_cpu_ticks_used();
        let clobbers = exception::test_clobber_el1_fp_count();
        assert!(crate::syscall::exit_seen(), "must SYS_EXIT cleanly");
        assert_eq!(
            crate::syscall::last_exit_status(),
            0,
            "EL0 FP/NEON/FPCR/FPSR corrupted across SVC/timer IRQ (10=entry, 20=vec, 30=fpcr, 40=fpsr)"
        );
        assert!(ticks >= 2, "expected >= 2 timer IRQs during EL0 spin, got {}", ticks);
        assert!(clobbers >= 3, "expected >= 3 EL1 FP clobbers (1 SVC + >=2 IRQs), got {}", clobbers);
        true
    });
    assert!(ok);
    assert_eq!(frames_before, frame::allocated_frames());
}
