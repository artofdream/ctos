//! AArch64 EL1 exception vectors (FR-06 / M3), fatal stack (FR-07 / M4),
//! and current-EL IRQ (FR-08 / M5).
//!
//! Installs `VBAR_EL1` with a 2 KiB-aligned table. After init the kernel
//! runs on `SP_EL0` (`SPSel = 0`); first-level current-EL exceptions use
//! `SP_EL1` (dedicated exception stack). A nested current-EL exception
//! (SP_ELx bank) switches to a third fatal stack before any stores, then
//! prints on the UART without the mutex and parks.
//!
//! AArch64 `BRK` from the thread stack is resumable. The hello kernel then
//! drops `SP_EL0` near the thread-stack floor and fires another `BRK` so
//! the first-level handler can nest — serial proof for FR-07.
//!
//! M7/ADR-012 identity-maps virt RAM with heap/frames PXN. [ADR-014]
//! unmaps a 4 KiB hole under each linker stack. [ADR-015] maps
//! `.text`/`.rodata` RO+X and `.data`/`.bss`/live linker stacks RW+NX.
//! Dedicated stacks + the nested `BRK` probe remain (ADR-005).
//! Execute-from-heap / execute-from-`.data` / write-to-RO-text are
//! caught here. Lower-EL AArch64 sync is live for the EL0 first mile,
//! the user-TTBR0 read mile, the standing dual-SVC (ADR-013), the
//! public SVC ABI (ADR-021), the libctos CRT payload (ADR-022), the
//! guest ELF PT_LOAD loader (ADR-023), standing EL0 as a task
//! until `SYS_EXIT` (ADR-024), thin VFS + memfs SVCs 19–23
//! (ADR-027), the
//! TTBR1 private-page DABORT (ADR-016), EL1 fetch from the TTBR1
//! RAM alias (ADR-017), and the ADR-018 identity-tear IABORT / EL0
//! DABORT: SVC, IABORT, DABORT.
//! Lower-EL IRQ is live while standing (ADR-040/041); lower-EL FIQ while
//! standing is live when GICC FIQEn is armed (ADR-043); SError lower-EL
//! handler is standing-aware (ADR-045) but taken inject stays Planned.
//! After paging::init, `VBAR_EL1` is
//! the high alias of this table. Identity `_start` stays at `0x4008_0000`.
//! A dedicated identity text range plus live identity `.text` after the
//! boot stub are unmapped (ADR-019 / ADR-020). Identity `.rodata` is
//! unmapped after a pointer rewrite (ADR-025). Identity `.data` /
//! `.bss` / linker stacks are unmapped after SP relocate (ADR-037);
//! heap stays. PAN enable stays Planned on `-cpu cortex-a57` (ADR-026).
//! Not “the kernel moved.”

use core::arch::global_asm;
use core::fmt::Write;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::println;
use crate::uart;

/// ESR_EL1.EC: BRK instruction in AArch64 state (ARM ARM).
const ESR_EC_BRK_A64: u64 = 0x3C;
/// Instruction Abort, same exception level (PXN / translation).
const ESR_EC_IABORT_CURRENT: u64 = 0x21;
/// Instruction Abort from lower EL (EL0 UXN / translation).
const ESR_EC_IABORT_LOWER: u64 = 0x20;
/// Data Abort, same exception level (guard-page translation / RO store).
const ESR_EC_DABORT_CURRENT: u64 = 0x25;
/// Data Abort from lower EL (EL0 read of kernel data).
const ESR_EC_DABORT_LOWER: u64 = 0x24;
/// SVC instruction from AArch64 (EL0 first mile).
const ESR_EC_SVC_A64: u64 = 0x15;
const ESR_IFSC_PERM_L1: u64 = 0x0D;
const ESR_IFSC_PERM_L2: u64 = 0x0E;
const ESR_IFSC_PERM_L3: u64 = 0x0F;
const ESR_DFSC_TRANS_L1: u64 = 0x05;
const ESR_DFSC_TRANS_L2: u64 = 0x06;
const ESR_DFSC_TRANS_L3: u64 = 0x07;
const ESR_DFSC_PERM_L1: u64 = 0x0D;
const ESR_DFSC_PERM_L2: u64 = 0x0E;
const ESR_DFSC_PERM_L3: u64 = 0x0F;
const ESR_IFSC_TRANS_L1: u64 = 0x05;
const ESR_IFSC_TRANS_L2: u64 = 0x06;
const ESR_IFSC_TRANS_L3: u64 = 0x07;
/// SPSR: DAIF masked, AArch64 EL1t (return from EL0 to SPSel=0).
const SPSR_EL1T_MASKED: u64 = 0x3C4;
/// SPSR.PAN (bit 22).
const SPSR_PAN: u64 = 1 << 22;
/// SPSR: EL0t with IRQ unmasked (D/A/F set, I clear) — default ERET (ADR-041).
const SPSR_EL0_IRQ_ENABLED: u64 = 0x340;
/// SPSR: EL0t with FIQ unmasked (D/A/I set, F clear) — ADR-043 FIQ probe.
const SPSR_EL0_FIQ_ENABLED: u64 = 0x380;
/// SPSR: EL0t with SError unmasked (D/I/F set, A clear) — ADR-045 probe only.
const SPSR_EL0_SERROR_ENABLED: u64 = 0x2c0;
/// SPSR: EL0t with DAIF all masked (short non-standing trampoline probes).
const SPSR_EL0_MASKED: u64 = 0x3c0;

static BRK_COUNT: crate::percpu::Banked<AtomicU64> = crate::banked!(AtomicU64::new(0));
static NEST_FATAL: crate::percpu::Banked<AtomicBool> = crate::banked!(AtomicBool::new(false));
#[cfg(all(not(any(test, feature = "force-fail")), feature = "psci-exit"))]
static NEST_FATAL_ARMED: crate::percpu::Banked<AtomicBool> = crate::banked!(AtomicBool::new(false));
static EXPECT_NX: crate::percpu::Banked<AtomicBool> = crate::banked!(AtomicBool::new(false));
static NX_CAUGHT: crate::percpu::Banked<AtomicBool> = crate::banked!(AtomicBool::new(false));
static EXPECT_GUARD: crate::percpu::Banked<AtomicBool> = crate::banked!(AtomicBool::new(false));
static EXPECT_EL0_SVC: crate::percpu::Banked<AtomicBool> = crate::banked!(AtomicBool::new(false));
static EL0_SVC_CAUGHT: crate::percpu::Banked<AtomicBool> = crate::banked!(AtomicBool::new(false));
static EXPECT_EL0_IABORT: crate::percpu::Banked<AtomicBool> = crate::banked!(AtomicBool::new(false));
static EL0_IABORT_CAUGHT: crate::percpu::Banked<AtomicBool> = crate::banked!(AtomicBool::new(false));
static EXPECT_RO_NX: crate::percpu::Banked<AtomicBool> = crate::banked!(AtomicBool::new(false));
static RO_NX_CAUGHT: crate::percpu::Banked<AtomicBool> = crate::banked!(AtomicBool::new(false));
static EXPECT_RO_WRITE: crate::percpu::Banked<AtomicBool> = crate::banked!(AtomicBool::new(false));
static RO_WRITE_CAUGHT: crate::percpu::Banked<AtomicBool> = crate::banked!(AtomicBool::new(false));
static EXPECT_EL0_DABORT: crate::percpu::Banked<AtomicBool> = crate::banked!(AtomicBool::new(false));
/// ADR-092 (G2): EL0 store probe armed. The handler records what EL0 hit.
static EXPECT_EL0_WRITE: crate::percpu::Banked<AtomicBool> = crate::banked!(AtomicBool::new(false));
/// 0 = nothing taken, 1 = lower-EL data abort, 2 = BRK after the store
/// (the store completed: fail), 3 = any other lower-EL sync exception.
static EL0_WRITE_KIND: crate::percpu::Banked<AtomicU64> = crate::banked!(AtomicU64::new(0));
static EL0_WRITE_ESR: crate::percpu::Banked<AtomicU64> = crate::banked!(AtomicU64::new(0));
static EL0_WRITE_FAR: crate::percpu::Banked<AtomicU64> = crate::banked!(AtomicU64::new(0));
static EL0_WRITE_ELR: crate::percpu::Banked<AtomicU64> = crate::banked!(AtomicU64::new(0));
/// ADR-096: generic one-shot capture of the next lower-EL sync exception
/// (task-to-task probe). Records ESR / FAR / ELR / x1 and returns to EL1.
static EXPECT_EL0_CAPTURE: crate::percpu::Banked<AtomicBool> = crate::banked!(AtomicBool::new(false));
static EL0_CAP_TAKEN: crate::percpu::Banked<AtomicBool> = crate::banked!(AtomicBool::new(false));
static EL0_CAP_ESR: crate::percpu::Banked<AtomicU64> = crate::banked!(AtomicU64::new(0));
static EL0_CAP_FAR: crate::percpu::Banked<AtomicU64> = crate::banked!(AtomicU64::new(0));
static EL0_CAP_ELR: crate::percpu::Banked<AtomicU64> = crate::banked!(AtomicU64::new(0));
static EL0_CAP_X1: crate::percpu::Banked<AtomicU64> = crate::banked!(AtomicU64::new(0));
static EL0_DABORT_CAUGHT: crate::percpu::Banked<AtomicBool> = crate::banked!(AtomicBool::new(false));
static EXPECT_ASID_CONFLICT: crate::percpu::Banked<AtomicBool> = crate::banked!(AtomicBool::new(false));
static ASID_CONFLICT_CAUGHT: crate::percpu::Banked<AtomicBool> = crate::banked!(AtomicBool::new(false));
static EXPECT_EL0_STANDING: crate::percpu::Banked<AtomicBool> = crate::banked!(AtomicBool::new(false));
static EL0_STANDING_CAUGHT: crate::percpu::Banked<AtomicBool> = crate::banked!(AtomicBool::new(false));
static EL0_RESTORED_CAUGHT: crate::percpu::Banked<AtomicBool> = crate::banked!(AtomicBool::new(false));
static EXPECT_EL0_IRQ: crate::percpu::Banked<AtomicBool> = crate::banked!(AtomicBool::new(false));
static EL0_IRQ_CAUGHT: crate::percpu::Banked<AtomicBool> = crate::banked!(AtomicBool::new(false));
static EXPECT_EL0_FIQ: crate::percpu::Banked<AtomicBool> = crate::banked!(AtomicBool::new(false));
static EL0_FIQ_CAUGHT: crate::percpu::Banked<AtomicBool> = crate::banked!(AtomicBool::new(false));
static EXPECT_EL0_SERROR: crate::percpu::Banked<AtomicBool> = crate::banked!(AtomicBool::new(false));
static EL0_SERROR_CAUGHT: crate::percpu::Banked<AtomicBool> = crate::banked!(AtomicBool::new(false));
static EXPECT_TTBR1_DABORT: crate::percpu::Banked<AtomicBool> = crate::banked!(AtomicBool::new(false));
static TTBR1_DABORT_CAUGHT: crate::percpu::Banked<AtomicBool> = crate::banked!(AtomicBool::new(false));
static EXPECT_IDENT_TEAR: crate::percpu::Banked<AtomicBool> = crate::banked!(AtomicBool::new(false));
static IDENT_TEAR_CAUGHT: crate::percpu::Banked<AtomicBool> = crate::banked!(AtomicBool::new(false));
static EXPECT_IDENT_RODATA: crate::percpu::Banked<AtomicBool> = crate::banked!(AtomicBool::new(false));
static IDENT_RODATA_CAUGHT: crate::percpu::Banked<AtomicBool> = crate::banked!(AtomicBool::new(false));
static EXPECT_IDENT_DATA: crate::percpu::Banked<AtomicBool> = crate::banked!(AtomicBool::new(false));
static IDENT_DATA_CAUGHT: crate::percpu::Banked<AtomicBool> = crate::banked!(AtomicBool::new(false));
static EXPECT_IDENT_HEAP: crate::percpu::Banked<AtomicBool> = crate::banked!(AtomicBool::new(false));
static IDENT_HEAP_CAUGHT: crate::percpu::Banked<AtomicBool> = crate::banked!(AtomicBool::new(false));
static EXPECT_IDENT_RAM: crate::percpu::Banked<AtomicBool> = crate::banked!(AtomicBool::new(false));
static IDENT_RAM_CAUGHT: crate::percpu::Banked<AtomicBool> = crate::banked!(AtomicBool::new(false));
static EXPECT_IDENT_LEFT: crate::percpu::Banked<AtomicBool> = crate::banked!(AtomicBool::new(false));
static IDENT_LEFT_CAUGHT: crate::percpu::Banked<AtomicBool> = crate::banked!(AtomicBool::new(false));
static EXPECT_IDENT_EL0: crate::percpu::Banked<AtomicBool> = crate::banked!(AtomicBool::new(false));
static IDENT_EL0_CAUGHT: crate::percpu::Banked<AtomicBool> = crate::banked!(AtomicBool::new(false));
static EXPECT_PAN_EL1: crate::percpu::Banked<AtomicBool> = crate::banked!(AtomicBool::new(false));
static PAN_EL1_CAUGHT: crate::percpu::Banked<AtomicBool> = crate::banked!(AtomicBool::new(false));
static PAN_EL1_SPSR_PAN: crate::percpu::Banked<AtomicBool> = crate::banked!(AtomicBool::new(false));
/// ADR-098: reuse the ADR-080 EL1 permission-fault catcher without printing
/// `pan: el1-fault` (so that marker stays the ADR-080 boot probe's alone).
static PAN_EL1_QUIET: crate::percpu::Banked<AtomicBool> = crate::banked!(AtomicBool::new(false));
/// ADR-098: number of returns from an EL0 trip back to the kernel
/// continuation (`return_from_el0`).
static EL0_RETURNS: crate::percpu::Banked<AtomicU64> = crate::banked!(AtomicU64::new(0));
static EL0_CONT: crate::percpu::Banked<AtomicU64> = crate::banked!(AtomicU64::new(0));
static EL0_KSP: crate::percpu::Banked<AtomicU64> = crate::banked!(AtomicU64::new(0));
/// ADR-104/105 (`smp2-probe` only): expected EL1 translation DABORT at one
/// page (ASID reissue probe, core 1 guard pages). Per core.
#[cfg(feature = "smp2-probe")]
static EXPECT_DABORT_VA: crate::percpu::Banked<AtomicU64> = crate::banked!(AtomicU64::new(0));
#[cfg(feature = "smp2-probe")]
static DABORT_VA_CAUGHT: crate::percpu::Banked<AtomicU64> = crate::banked!(AtomicU64::new(0));

/// Standing user payload writes this into X1 between SVC #1 and SVC #2.
pub const STANDING_MAGIC: u64 = 0x51A4;
/// AArch64 `SVC #1` (standing announce).
const SVC1_IMM: u64 = 1;
/// AArch64 `SVC #2` (standing restore).
const SVC2_IMM: u64 = 2;

/// GPR + exception-register frame for the first-level current-EL sync path.
/// Layout must match `sync_current_el` in the vector asm.
#[repr(C)]
#[allow(dead_code)]
pub struct ExceptionContext {
    pub x: [u64; 30],
    pub lr: u64,
    pub elr: u64,
    pub spsr: u64,
    pub esr: u64,
    /// Step 4b (ADR-123): eager FP/SIMD save area (offsets 272..800).
    pub q: [[u64; 2]; 32],
    pub fpcr: u64,
    pub fpsr: u64,
}

const _: () = assert!(core::mem::size_of::<ExceptionContext>() == 800);

unsafe extern "C" {
    static __stack_guard: u8;
    static __stack_bottom: u8;
    static __stack_top: u8;
    static __exc_stack_guard: u8;
    static __exc_stack_bottom: u8;
    static __exc_stack_top: u8;
    static __fatal_stack_guard: u8;
    static __fatal_stack_bottom: u8;
    static __fatal_stack_top: u8;
    fn exception_vectors();
    fn ensure_el1();
    #[allow(dead_code)] // hello kernel only; tests must not nest.
    fn trigger_fatal_nested_asm();
}

global_asm!(
    r#"
    .section .text.vectors, "ax"
    .align 11
    .global exception_vectors
exception_vectors:
    // Current EL, SP_EL0 — first-level (kernel runs with SPSel = 0)
    .align 7
    b sync_current_el
    .align 7
    b irq_current_el
    .align 7
    mov x0, #0x100
    b handle_unhandled_exception
    .align 7
    mov x0, #0x180
    b handle_unhandled_exception

    // Current EL, SP_ELx — already in a handler; do not store on SP_EL1
    .align 7
    mov x0, #0x200
    b fatal_enter
    .align 7
    mov x0, #0x280
    b fatal_enter
    .align 7
    mov x0, #0x300
    b fatal_enter
    .align 7
    mov x0, #0x380
    b fatal_enter

    // Lower EL, AArch64 — sync + IRQ + FIQ live; SError parks (ADR-043)
    .align 7
    b sync_lower_el
    .align 7
    b irq_lower_el
    .align 7
    b fiq_lower_el
    .align 7
    b serror_lower_el

    // Lower EL, AArch32 — park
    .align 7
    mov x0, #0x600
    b handle_unhandled_exception
    .align 7
    mov x0, #0x680
    b handle_unhandled_exception
    .align 7
    mov x0, #0x700
    b handle_unhandled_exception
    .align 7
    mov x0, #0x780
    b handle_unhandled_exception
    .align 11

    .section .text
    .align 2

    // Step 4b (ADR-123): eager FP/SIMD save/restore in all exception frames.
    // Clobbers x0 (already saved at [sp, #0] before save_fp, and reloaded
    // after restore_fp).
    .macro save_fp
        stp q0, q1, [sp, #272]
        stp q2, q3, [sp, #304]
        stp q4, q5, [sp, #336]
        stp q6, q7, [sp, #368]
        stp q8, q9, [sp, #400]
        stp q10, q11, [sp, #432]
        stp q12, q13, [sp, #464]
        stp q14, q15, [sp, #496]
        stp q16, q17, [sp, #528]
        stp q18, q19, [sp, #560]
        stp q20, q21, [sp, #592]
        stp q22, q23, [sp, #624]
        stp q24, q25, [sp, #656]
        stp q26, q27, [sp, #688]
        stp q28, q29, [sp, #720]
        stp q30, q31, [sp, #752]
        mrs x0, fpcr
        str x0, [sp, #784]
        mrs x0, fpsr
        str x0, [sp, #792]
    .endm

    .macro restore_fp
        ldr x0, [sp, #784]
        msr fpcr, x0
        ldr x0, [sp, #792]
        msr fpsr, x0
        ldp q0, q1, [sp, #272]
        ldp q2, q3, [sp, #304]
        ldp q4, q5, [sp, #336]
        ldp q6, q7, [sp, #368]
        ldp q8, q9, [sp, #400]
        ldp q10, q11, [sp, #432]
        ldp q12, q13, [sp, #464]
        ldp q14, q15, [sp, #496]
        ldp q16, q17, [sp, #528]
        ldp q18, q19, [sp, #560]
        ldp q20, q21, [sp, #592]
        ldp q22, q23, [sp, #624]
        ldp q24, q25, [sp, #656]
        ldp q26, q27, [sp, #688]
        ldp q28, q29, [sp, #720]
        ldp q30, q31, [sp, #752]
    .endm

sync_current_el:
    sub sp, sp, #800
    stp x0, x1, [sp, #0]
    stp x2, x3, [sp, #16]
    stp x4, x5, [sp, #32]
    stp x6, x7, [sp, #48]
    stp x8, x9, [sp, #64]
    stp x10, x11, [sp, #80]
    stp x12, x13, [sp, #96]
    stp x14, x15, [sp, #112]
    stp x16, x17, [sp, #128]
    stp x18, x19, [sp, #144]
    stp x20, x21, [sp, #160]
    stp x22, x23, [sp, #176]
    stp x24, x25, [sp, #192]
    stp x26, x27, [sp, #208]
    stp x28, x29, [sp, #224]
    str x30, [sp, #240]
    mrs x0, elr_el1
    str x0, [sp, #248]
    mrs x0, spsr_el1
    str x0, [sp, #256]
    mrs x0, esr_el1
    str x0, [sp, #264]
    save_fp
    mov x0, sp
    bl handle_sync_exception
    restore_fp
    ldr x0, [sp, #248]
    msr elr_el1, x0
    ldr x0, [sp, #256]
    msr spsr_el1, x0
    ldr x30, [sp, #240]
    ldp x28, x29, [sp, #224]
    ldp x26, x27, [sp, #208]
    ldp x24, x25, [sp, #192]
    ldp x22, x23, [sp, #176]
    ldp x20, x21, [sp, #160]
    ldp x18, x19, [sp, #144]
    ldp x16, x17, [sp, #128]
    ldp x14, x15, [sp, #112]
    ldp x12, x13, [sp, #96]
    ldp x10, x11, [sp, #80]
    ldp x8, x9, [sp, #64]
    ldp x6, x7, [sp, #48]
    ldp x4, x5, [sp, #32]
    ldp x2, x3, [sp, #16]
    ldp x0, x1, [sp, #0]
    add sp, sp, #800
    eret

    irq_current_el:
    sub sp, sp, #800
    stp x0, x1, [sp, #0]
    stp x2, x3, [sp, #16]
    stp x4, x5, [sp, #32]
    stp x6, x7, [sp, #48]
    stp x8, x9, [sp, #64]
    stp x10, x11, [sp, #80]
    stp x12, x13, [sp, #96]
    stp x14, x15, [sp, #112]
    stp x16, x17, [sp, #128]
    stp x18, x19, [sp, #144]
    stp x20, x21, [sp, #160]
    stp x22, x23, [sp, #176]
    stp x24, x25, [sp, #192]
    stp x26, x27, [sp, #208]
    stp x28, x29, [sp, #224]
    str x30, [sp, #240]
    mrs x0, elr_el1
    str x0, [sp, #248]
    mrs x0, spsr_el1
    str x0, [sp, #256]
    mrs x0, esr_el1
    str x0, [sp, #264]
    save_fp
    mov x0, sp
    bl handle_irq
    restore_fp
    ldr x0, [sp, #248]
    msr elr_el1, x0
    ldr x0, [sp, #256]
    msr spsr_el1, x0
    ldr x30, [sp, #240]
    ldp x28, x29, [sp, #224]
    ldp x26, x27, [sp, #208]
    ldp x24, x25, [sp, #192]
    ldp x22, x23, [sp, #176]
    ldp x20, x21, [sp, #160]
    ldp x18, x19, [sp, #144]
    ldp x16, x17, [sp, #128]
    ldp x14, x15, [sp, #112]
    ldp x12, x13, [sp, #96]
    ldp x10, x11, [sp, #80]
    ldp x8, x9, [sp, #64]
    ldp x6, x7, [sp, #48]
    ldp x4, x5, [sp, #32]
    ldp x2, x3, [sp, #16]
    ldp x0, x1, [sp, #0]
    add sp, sp, #800
    eret

    // Lower EL AArch64 sync: same frame as current-EL; taken on SP_EL1.
    // Restore kernel TTBR0 before any .data/.bss access (user map omits them).
    sync_lower_el:
    sub sp, sp, #800
    stp x0, x1, [sp, #0]
    stp x2, x3, [sp, #16]
    // ADR-039: after identity .data/heap tear, no TLBI VMALLE1 on
    // the standing/EL0 trampoline path (MSR TTBR0 + ISB only).
    // ADR-104: TPIDR_EL1 -> this core's PerCpu block (TTBR1 alias);
    // offset 0 is the saved kernel TTBR0.
    mrs x2, tpidr_el1
    cbz x2, 1f
    ldr x2, [x2]
    cbz x2, 1f
    msr ttbr0_el1, x2
    isb
1:
    stp x4, x5, [sp, #32]
    stp x6, x7, [sp, #48]
    stp x8, x9, [sp, #64]
    stp x10, x11, [sp, #80]
    stp x12, x13, [sp, #96]
    stp x14, x15, [sp, #112]
    stp x16, x17, [sp, #128]
    stp x18, x19, [sp, #144]
    stp x20, x21, [sp, #160]
    stp x22, x23, [sp, #176]
    stp x24, x25, [sp, #192]
    stp x26, x27, [sp, #208]
    stp x28, x29, [sp, #224]
    str x30, [sp, #240]
    mrs x0, elr_el1
    str x0, [sp, #248]
    mrs x0, spsr_el1
    str x0, [sp, #256]
    mrs x0, esr_el1
    str x0, [sp, #264]
    save_fp
    mov x0, sp
    bl handle_sync_lower_el
    restore_fp
    ldr x0, [sp, #248]
    msr elr_el1, x0
    ldr x0, [sp, #256]
    msr spsr_el1, x0
    ldr x30, [sp, #240]
    ldp x28, x29, [sp, #224]
    ldp x26, x27, [sp, #208]
    ldp x24, x25, [sp, #192]
    ldp x22, x23, [sp, #176]
    ldp x20, x21, [sp, #160]
    ldp x18, x19, [sp, #144]
    ldp x16, x17, [sp, #128]
    ldp x14, x15, [sp, #112]
    ldp x12, x13, [sp, #96]
    ldp x10, x11, [sp, #80]
    ldp x8, x9, [sp, #64]
    ldp x6, x7, [sp, #48]
    ldp x4, x5, [sp, #32]
    ldp x2, x3, [sp, #16]
    ldp x0, x1, [sp, #0]
    add sp, sp, #800
    eret

    // Lower EL AArch64 IRQ: restore kernel TTBR0 before GIC/.data (ADR-040).
    irq_lower_el:
    sub sp, sp, #800
    stp x0, x1, [sp, #0]
    stp x2, x3, [sp, #16]
    // ADR-039/040: MSR TTBR0 + ISB only (no TLBI VMALLE1).
    // ADR-104: TPIDR_EL1 -> this core's PerCpu block (TTBR1 alias);
    // offset 0 is the saved kernel TTBR0.
    mrs x2, tpidr_el1
    cbz x2, 1f
    ldr x2, [x2]
    cbz x2, 1f
    msr ttbr0_el1, x2
    isb
1:
    stp x4, x5, [sp, #32]
    stp x6, x7, [sp, #48]
    stp x8, x9, [sp, #64]
    stp x10, x11, [sp, #80]
    stp x12, x13, [sp, #96]
    stp x14, x15, [sp, #112]
    stp x16, x17, [sp, #128]
    stp x18, x19, [sp, #144]
    stp x20, x21, [sp, #160]
    stp x22, x23, [sp, #176]
    stp x24, x25, [sp, #192]
    stp x26, x27, [sp, #208]
    stp x28, x29, [sp, #224]
    str x30, [sp, #240]
    mrs x0, elr_el1
    str x0, [sp, #248]
    mrs x0, spsr_el1
    str x0, [sp, #256]
    mrs x0, esr_el1
    str x0, [sp, #264]
    save_fp
    mov x0, sp
    bl handle_irq_lower_el
    restore_fp
    ldr x0, [sp, #248]
    msr elr_el1, x0
    ldr x0, [sp, #256]
    msr spsr_el1, x0
    ldr x30, [sp, #240]
    ldp x28, x29, [sp, #224]
    ldp x26, x27, [sp, #208]
    ldp x24, x25, [sp, #192]
    ldp x22, x23, [sp, #176]
    ldp x20, x21, [sp, #160]
    ldp x18, x19, [sp, #144]
    ldp x16, x17, [sp, #128]
    ldp x14, x15, [sp, #112]
    ldp x12, x13, [sp, #96]
    ldp x10, x11, [sp, #80]
    ldp x8, x9, [sp, #64]
    ldp x6, x7, [sp, #48]
    ldp x4, x5, [sp, #32]
    ldp x2, x3, [sp, #16]
    ldp x0, x1, [sp, #0]
    add sp, sp, #800
    eret

    // Lower EL AArch64 FIQ: same TTBR0 restore as IRQ (ADR-043).
    fiq_lower_el:
    sub sp, sp, #800
    stp x0, x1, [sp, #0]
    stp x2, x3, [sp, #16]
    // ADR-104: TPIDR_EL1 -> this core's PerCpu block (TTBR1 alias);
    // offset 0 is the saved kernel TTBR0.
    mrs x2, tpidr_el1
    cbz x2, 1f
    ldr x2, [x2]
    cbz x2, 1f
    msr ttbr0_el1, x2
    isb
1:
    stp x4, x5, [sp, #32]
    stp x6, x7, [sp, #48]
    stp x8, x9, [sp, #64]
    stp x10, x11, [sp, #80]
    stp x12, x13, [sp, #96]
    stp x14, x15, [sp, #112]
    stp x16, x17, [sp, #128]
    stp x18, x19, [sp, #144]
    stp x20, x21, [sp, #160]
    stp x22, x23, [sp, #176]
    stp x24, x25, [sp, #192]
    stp x26, x27, [sp, #208]
    stp x28, x29, [sp, #224]
    str x30, [sp, #240]
    mrs x0, elr_el1
    str x0, [sp, #248]
    mrs x0, spsr_el1
    str x0, [sp, #256]
    mrs x0, esr_el1
    str x0, [sp, #264]
    save_fp
    mov x0, sp
    bl handle_fiq_lower_el
    restore_fp
    ldr x0, [sp, #248]
    msr elr_el1, x0
    ldr x0, [sp, #256]
    msr spsr_el1, x0
    ldr x30, [sp, #240]
    ldp x28, x29, [sp, #224]
    ldp x26, x27, [sp, #208]
    ldp x24, x25, [sp, #192]
    ldp x22, x23, [sp, #176]
    ldp x20, x21, [sp, #160]
    ldp x18, x19, [sp, #144]
    ldp x16, x17, [sp, #128]
    ldp x14, x15, [sp, #112]
    ldp x12, x13, [sp, #96]
    ldp x10, x11, [sp, #80]
    ldp x8, x9, [sp, #64]
    ldp x6, x7, [sp, #48]
    ldp x4, x5, [sp, #32]
    ldp x2, x3, [sp, #16]
    ldp x0, x1, [sp, #0]
    add sp, sp, #800
    eret

    // Lower EL AArch64 SError: restore TTBR0; standing returns if taken.
    // No safe trigger on virt/cortex-a57 in this cut — park honesty in el0.
    serror_lower_el:
    sub sp, sp, #800
    stp x0, x1, [sp, #0]
    stp x2, x3, [sp, #16]
    // ADR-104: TPIDR_EL1 -> this core's PerCpu block (TTBR1 alias);
    // offset 0 is the saved kernel TTBR0.
    mrs x2, tpidr_el1
    cbz x2, 1f
    ldr x2, [x2]
    cbz x2, 1f
    msr ttbr0_el1, x2
    isb
1:
    stp x4, x5, [sp, #32]
    stp x6, x7, [sp, #48]
    stp x8, x9, [sp, #64]
    stp x10, x11, [sp, #80]
    stp x12, x13, [sp, #96]
    stp x14, x15, [sp, #112]
    stp x16, x17, [sp, #128]
    stp x18, x19, [sp, #144]
    stp x20, x21, [sp, #160]
    stp x22, x23, [sp, #176]
    stp x24, x25, [sp, #192]
    stp x26, x27, [sp, #208]
    stp x28, x29, [sp, #224]
    str x30, [sp, #240]
    mrs x0, elr_el1
    str x0, [sp, #248]
    mrs x0, spsr_el1
    str x0, [sp, #256]
    mrs x0, esr_el1
    str x0, [sp, #264]
    save_fp
    mov x0, sp
    bl handle_serror_lower_el
    restore_fp
    ldr x0, [sp, #248]
    msr elr_el1, x0
    ldr x0, [sp, #256]
    msr spsr_el1, x0
    ldr x30, [sp, #240]
    ldp x28, x29, [sp, #224]
    ldp x26, x27, [sp, #208]
    ldp x24, x25, [sp, #192]
    ldp x22, x23, [sp, #176]
    ldp x20, x21, [sp, #160]
    ldp x18, x19, [sp, #144]
    ldp x16, x17, [sp, #128]
    ldp x14, x15, [sp, #112]
    ldp x12, x13, [sp, #96]
    ldp x10, x11, [sp, #80]
    ldp x8, x9, [sp, #64]
    ldp x6, x7, [sp, #48]
    ldp x4, x5, [sp, #32]
    ldp x2, x3, [sp, #16]
    ldp x0, x1, [sp, #0]
    add sp, sp, #800
    eret

    // x0 = vector kind. Switch SP before any further stores.
    .global fatal_enter
fatal_enter:
    // ADR-105: this core's fatal stack from its PerCpu block (offset 24);
    // 0 / no block = the linker fatal stack (core 0, default build).
    mrs x3, tpidr_el1
    cbz x3, 7f
    ldr x3, [x3, #24]
    cbnz x3, 8f
7:
    adrp x3, __fatal_stack_top
    add x3, x3, :lo12:__fatal_stack_top
8:
    mov sp, x3
    mov x3, x0
    mrs x0, esr_el1
    mrs x1, elr_el1
    mov x2, x3
    bl handle_fatal_exception
1:
    wfe
    b 1b

    .global ensure_el1
ensure_el1:
    mrs x0, CurrentEL
    lsr x0, x0, #2
    cmp x0, #1
    b.eq 2f
    cmp x0, #2
    b.ne 2f
    mrs x0, hcr_el2
    orr x0, x0, #(1 << 31)
    msr hcr_el2, x0
    mrs x0, cnthctl_el2
    orr x0, x0, #3
    msr cnthctl_el2, x0
    msr cntvoff_el2, xzr
    mov x0, sp
    msr sp_el1, x0
    mov x0, #0x3c5
    msr spsr_el2, x0
    adr x0, 1f
    msr elr_el2, x0
    isb
    eret
1:
2:
    ret

    // Hello-kernel FR-07 probe: abandon the thread stack, then BRK.
    // First exception uses SP_EL1. Handler nests a second BRK → fatal_enter.
    .global trigger_fatal_nested_asm
trigger_fatal_nested_asm:
    adrp x0, __stack_bottom
    add x0, x0, :lo12:__stack_bottom
    add x0, x0, #64
    mov sp, x0
    brk #0
    adrp x0, __stack_top
    add x0, x0, :lo12:__stack_top
    mov sp, x0
    b fatal_probe_missed
    "#
);

/// Link / identity address of a linker symbol.
///
/// `addr_of!` is ADRP from the current PC. After ADR-017 the handler
/// may run at the TTBR1 alias; mask back to the 39-bit identity VA so
/// guard / stack compares match `FAR_EL1` (the store used the low VA).
fn linker_sym(sym: *const u8) -> u64 {
    (sym as usize as u64) & ((1u64 << 39) - 1)
}

/// Live stack VAs are high after ADR-037. Guard holes stay identity
/// (FAR_EL1 on an identity store).
fn stack_va(ident: u64) -> u64 {
    if crate::paging::identity_data_ready() {
        crate::paging::to_high_va(ident)
    } else {
        ident
    }
}

pub fn thread_stack_guard() -> u64 {
    linker_sym(core::ptr::addr_of!(__stack_guard))
}

pub fn thread_stack_bottom() -> u64 {
    stack_va(linker_sym(core::ptr::addr_of!(__stack_bottom)))
}

pub fn thread_stack_top() -> u64 {
    stack_va(linker_sym(core::ptr::addr_of!(__stack_top)))
}

pub fn exc_stack_guard() -> u64 {
    linker_sym(core::ptr::addr_of!(__exc_stack_guard))
}

pub fn exc_stack_bottom() -> u64 {
    stack_va(linker_sym(core::ptr::addr_of!(__exc_stack_bottom)))
}

pub fn exc_stack_top() -> u64 {
    stack_va(linker_sym(core::ptr::addr_of!(__exc_stack_top)))
}

pub fn fatal_stack_guard() -> u64 {
    linker_sym(core::ptr::addr_of!(__fatal_stack_guard))
}

pub fn fatal_stack_bottom() -> u64 {
    stack_va(linker_sym(core::ptr::addr_of!(__fatal_stack_bottom)))
}

/// 4 KiB holes punched under each linker stack (ADR-014).
pub fn stack_guards() -> [u64; 3] {
    [
        thread_stack_guard(),
        exc_stack_guard(),
        fatal_stack_guard(),
    ]
}

/// ADR-105 (`smp2-probe`): core 1's three guard pages (identity VAs),
/// punched at boot with the linker-stack guards.
#[cfg(feature = "smp2-probe")]
pub fn extra_stack_guards() -> [u64; 3] {
    crate::smp::cpu1_stack_guards()
}

#[cfg(not(feature = "smp2-probe"))]
pub fn extra_stack_guards() -> [u64; 0] {
    []
}

fn far_el1() -> u64 {
    let v: u64;
    unsafe {
        core::arch::asm!("mrs {v}, far_el1", v = out(reg) v);
    }
    v
}

fn va_in_guard(va: u64) -> bool {
    let page = va & !0xfff;
    stack_guards().iter().any(|g| *g == page)
}

pub fn fatal_stack_top() -> u64 {
    stack_va(linker_sym(core::ptr::addr_of!(__fatal_stack_top)))
}

pub fn vector_table_addr() -> u64 {
    (exception_vectors as *const () as usize as u64) & ((1u64 << 39) - 1)
}

pub fn current_el() -> u64 {
    let raw: u64;
    unsafe {
        core::arch::asm!("mrs {el}, CurrentEL", el = out(reg) raw);
    }
    (raw >> 2) & 0b11
}

#[cfg(test)]
fn spsel() -> u64 {
    let raw: u64;
    unsafe {
        core::arch::asm!("mrs {s}, SPSel", s = out(reg) raw);
    }
    raw & 1
}

#[cfg(test)]
fn current_sp() -> u64 {
    let sp: u64;
    unsafe {
        core::arch::asm!("mov {s}, sp", s = out(reg) sp);
    }
    sp
}

#[allow(dead_code)] // read back in `#[test_case]`; hello kernel only writes VBAR.
pub fn vbar_el1() -> u64 {
    let vbar: u64;
    unsafe {
        core::arch::asm!("mrs {v}, vbar_el1", v = out(reg) vbar);
    }
    vbar
}

/// Program `VBAR_EL1`. Used at boot (identity) and after MMU (TTBR1 alias).
pub fn install_vbar(vbar: u64) -> bool {
    if vbar & 0x7ff != 0 {
        return false;
    }
    unsafe {
        core::arch::asm!(
            "msr vbar_el1, {v}",
            "isb",
            v = in(reg) vbar,
            options(nostack, preserves_flags),
        );
    }
    vbar_el1() == vbar
}

#[allow(dead_code)] // asserted in `#[test_case]`.
pub fn brk_count() -> u64 {
    BRK_COUNT.load(Ordering::SeqCst)
}

/// Arm the W^X probe: the next current-EL permission IABORT resumes at LR.
pub fn arm_nx_probe() {
    NX_CAUGHT.store(false, Ordering::SeqCst);
    EXPECT_NX.store(true, Ordering::SeqCst);
}

/// True if a permission IABORT was taken while the W^X probe was armed.
pub fn nx_probe_caught() -> bool {
    EXPECT_NX.store(false, Ordering::SeqCst);
    NX_CAUGHT.load(Ordering::SeqCst)
}

/// Arm the ADR-014 probe: the next translation DABORT on a guard resumes at LR.
pub fn arm_guard_probe() {
    EXPECT_GUARD.store(true, Ordering::SeqCst);
}

pub fn disarm_guard_probe() {
    EXPECT_GUARD.store(false, Ordering::SeqCst);
}

/// Arm the EL0 SVC round-trip. Continuation / SP_EL0 are stored in `eret_to_el0`.
pub fn arm_el0_svc() {
    EL0_SVC_CAUGHT.store(false, Ordering::SeqCst);
    EXPECT_EL0_SVC.store(true, Ordering::SeqCst);
}

pub fn el0_svc_caught() -> bool {
    EXPECT_EL0_SVC.store(false, Ordering::SeqCst);
    EL0_SVC_CAUGHT.load(Ordering::SeqCst)
}

/// Arm the EL0 UXN / kernel-data fetch probe.
pub fn arm_el0_iabort() {
    EL0_IABORT_CAUGHT.store(false, Ordering::SeqCst);
    EXPECT_EL0_IABORT.store(true, Ordering::SeqCst);
}

pub fn el0_iabort_caught() -> bool {
    EXPECT_EL0_IABORT.store(false, Ordering::SeqCst);
    EL0_IABORT_CAUGHT.load(Ordering::SeqCst)
}

/// Arm execute-from-`.data` (ADR-015): current-EL permission IABORT resumes at LR.
pub fn arm_ro_nx_probe() {
    RO_NX_CAUGHT.store(false, Ordering::SeqCst);
    EXPECT_RO_NX.store(true, Ordering::SeqCst);
}

pub fn ro_nx_probe_caught() -> bool {
    EXPECT_RO_NX.store(false, Ordering::SeqCst);
    RO_NX_CAUGHT.load(Ordering::SeqCst)
}

/// Arm write-to-RO-text (ADR-015): skip the faulting store.
pub fn arm_ro_write_probe() {
    RO_WRITE_CAUGHT.store(false, Ordering::SeqCst);
    EXPECT_RO_WRITE.store(true, Ordering::SeqCst);
}

pub fn ro_write_probe_caught() -> bool {
    EXPECT_RO_WRITE.store(false, Ordering::SeqCst);
    RO_WRITE_CAUGHT.load(Ordering::SeqCst)
}

/// ADR-092 (G2): arm the EL0 store probe. Exactly one lower-EL sync
/// exception is captured (ESR / FAR / ELR) and EL1 resumes after the ERET.
pub fn arm_el0_write() {
    EL0_WRITE_KIND.store(0, Ordering::SeqCst);
    EL0_WRITE_ESR.store(0, Ordering::SeqCst);
    EL0_WRITE_FAR.store(0, Ordering::SeqCst);
    EL0_WRITE_ELR.store(0, Ordering::SeqCst);
    EXPECT_EL0_WRITE.store(true, Ordering::SeqCst);
}

/// `(kind, esr, far, elr)` of the captured exception; disarms.
pub fn el0_write_result() -> (u64, u64, u64, u64) {
    EXPECT_EL0_WRITE.store(false, Ordering::SeqCst);
    (
        EL0_WRITE_KIND.load(Ordering::SeqCst),
        EL0_WRITE_ESR.load(Ordering::SeqCst),
        EL0_WRITE_FAR.load(Ordering::SeqCst),
        EL0_WRITE_ELR.load(Ordering::SeqCst),
    )
}

/// ADR-096: arm a one-shot capture of the next lower-EL sync exception.
pub fn arm_el0_capture() {
    EL0_CAP_TAKEN.store(false, Ordering::SeqCst);
    EL0_CAP_ESR.store(0, Ordering::SeqCst);
    EL0_CAP_FAR.store(0, Ordering::SeqCst);
    EL0_CAP_ELR.store(0, Ordering::SeqCst);
    EL0_CAP_X1.store(0, Ordering::SeqCst);
    EXPECT_EL0_CAPTURE.store(true, Ordering::SeqCst);
}

/// `(taken, esr, far, elr, x1)` of the captured exception; disarms.
pub fn el0_capture_result() -> (bool, u64, u64, u64, u64) {
    EXPECT_EL0_CAPTURE.store(false, Ordering::SeqCst);
    (
        EL0_CAP_TAKEN.load(Ordering::SeqCst),
        EL0_CAP_ESR.load(Ordering::SeqCst),
        EL0_CAP_FAR.load(Ordering::SeqCst),
        EL0_CAP_ELR.load(Ordering::SeqCst),
        EL0_CAP_X1.load(Ordering::SeqCst),
    )
}

/// ESR fields for a lower-EL permission-fault *store*: EC = 0x24, WnR = 1,
/// DFSC = permission fault at level 1/2/3. Returns the level or 0.
pub fn el0_store_perm_level(esr: u64) -> u64 {
    let ec = (esr >> 26) & 0x3f;
    let wnr = (esr >> 6) & 1;
    let dfsc = esr & 0x3f;
    if ec != ESR_EC_DABORT_LOWER || wnr != 1 {
        return 0;
    }
    match dfsc {
        ESR_DFSC_PERM_L1 => 1,
        ESR_DFSC_PERM_L2 => 2,
        ESR_DFSC_PERM_L3 => 3,
        _ => 0,
    }
}

/// Arm the EL0 read-of-kernel-data probe (user TTBR0 / AP).
pub fn arm_el0_dabort() {
    EL0_DABORT_CAUGHT.store(false, Ordering::SeqCst);
    EXPECT_EL0_DABORT.store(true, Ordering::SeqCst);
}

pub fn el0_dabort_caught() -> bool {
    EXPECT_EL0_DABORT.store(false, Ordering::SeqCst);
    EL0_DABORT_CAUGHT.load(Ordering::SeqCst)
}

/// Arm the ASID conflict probe: translation DABORT at `ASID_CONFLICT_VA`.
pub fn arm_asid_conflict() {
    ASID_CONFLICT_CAUGHT.store(false, Ordering::SeqCst);
    EXPECT_ASID_CONFLICT.store(true, Ordering::SeqCst);
}

/// ADR-104: arm one expected translation DABORT at page `va` on this core.
#[cfg(feature = "smp2-probe")]
pub fn arm_dabort_va(va: u64) {
    DABORT_VA_CAUGHT.store(0, Ordering::SeqCst);
    EXPECT_DABORT_VA.store(va & !0xfff, Ordering::SeqCst);
}

/// ADR-104: ESR of the caught fault (0 = none); disarms.
#[cfg(feature = "smp2-probe")]
pub fn dabort_va_caught() -> u64 {
    EXPECT_DABORT_VA.store(0, Ordering::SeqCst);
    DABORT_VA_CAUGHT.load(Ordering::SeqCst)
}

pub fn asid_conflict_caught() -> bool {
    EXPECT_ASID_CONFLICT.store(false, Ordering::SeqCst);
    ASID_CONFLICT_CAUGHT.load(Ordering::SeqCst)
}

/// Arm the standing EL0 dual-SVC (SVC #1 stay / SVC #2 restore).
pub fn arm_el0_standing() {
    EL0_STANDING_CAUGHT.store(false, Ordering::SeqCst);
    EL0_RESTORED_CAUGHT.store(false, Ordering::SeqCst);
    EXPECT_EL0_STANDING.store(true, Ordering::SeqCst);
}

pub fn el0_standing_caught() -> bool {
    EL0_STANDING_CAUGHT.load(Ordering::SeqCst)
}

pub fn el0_restored_caught() -> bool {
    EXPECT_EL0_STANDING.store(false, Ordering::SeqCst);
    EL0_RESTORED_CAUGHT.load(Ordering::SeqCst)
}

/// Arm taken lower-EL IRQ while standing (ADR-040).
pub fn arm_el0_irq() {
    EL0_IRQ_CAUGHT.store(false, Ordering::SeqCst);
    EXPECT_EL0_IRQ.store(true, Ordering::SeqCst);
}

pub fn el0_irq_caught() -> bool {
    EXPECT_EL0_IRQ.store(false, Ordering::SeqCst);
    EL0_IRQ_CAUGHT.load(Ordering::SeqCst)
}

/// Arm taken lower-EL FIQ while standing (ADR-043).
pub fn arm_el0_fiq() {
    EL0_FIQ_CAUGHT.store(false, Ordering::SeqCst);
    EXPECT_EL0_FIQ.store(true, Ordering::SeqCst);
}

pub fn el0_fiq_caught() -> bool {
    EXPECT_EL0_FIQ.store(false, Ordering::SeqCst);
    EL0_FIQ_CAUGHT.load(Ordering::SeqCst)
}

/// `ERET` to EL0 with FIQ unmasked and IRQ masked (ADR-043 FIQ probe).
#[allow(dead_code)]
pub unsafe fn eret_to_el0_fiq(user_pc: u64, user_arg: u64, user_sp: u64) {
    eret_to_el0_spsr(user_pc, user_arg, user_sp, SPSR_EL0_FIQ_ENABLED);
}

/// ADR-112 (B3, `b2-serror` only): `ESR_EL1` of the taken lower-EL SError,
/// so the probe can print the host-chosen syndrome. 0 = none taken yet.
#[cfg(feature = "b2-serror")]
static B2_SERROR_ESR: AtomicU64 = AtomicU64::new(0);

/// ADR-112 (B3): `ESR_EL1` saved by the lower-EL SError handler (0 if none).
#[cfg(feature = "b2-serror")]
pub fn b2_serror_esr() -> u64 {
    B2_SERROR_ESR.load(Ordering::SeqCst)
}

/// Arm taken lower-EL SError while standing (ADR-045). Host must inject.
pub fn arm_el0_serror() {
    #[cfg(feature = "b2-serror")]
    B2_SERROR_ESR.store(0, Ordering::SeqCst);
    EL0_SERROR_CAUGHT.store(false, Ordering::SeqCst);
    EXPECT_EL0_SERROR.store(true, Ordering::SeqCst);
}

pub fn el0_serror_caught() -> bool {
    EXPECT_EL0_SERROR.store(false, Ordering::SeqCst);
    EL0_SERROR_CAUGHT.load(Ordering::SeqCst)
}

/// `ERET` to EL0 with SError unmasked (A clear); I/F stay masked (ADR-045).
/// Default standing/task `ERET` keeps A set — probe only.
#[allow(dead_code)]
pub unsafe fn eret_to_el0_serror(user_pc: u64, user_arg: u64, user_sp: u64) {
    eret_to_el0_spsr(user_pc, user_arg, user_sp, SPSR_EL0_SERROR_ENABLED);
}

/// Arm the TTBR1 private-page EL0 load (ADR-016).
pub fn arm_ttbr1_dabort() {
    TTBR1_DABORT_CAUGHT.store(false, Ordering::SeqCst);
    EXPECT_TTBR1_DABORT.store(true, Ordering::SeqCst);
}

pub fn ttbr1_dabort_caught() -> bool {
    EXPECT_TTBR1_DABORT.store(false, Ordering::SeqCst);
    TTBR1_DABORT_CAUGHT.load(Ordering::SeqCst)
}

/// Arm EL1 fetch of a torn identity text VA (ADR-018 / ADR-019).
pub fn arm_ident_tear() {
    IDENT_TEAR_CAUGHT.store(false, Ordering::SeqCst);
    EXPECT_IDENT_TEAR.store(true, Ordering::SeqCst);
}

pub fn ident_tear_caught() -> bool {
    EXPECT_IDENT_TEAR.store(false, Ordering::SeqCst);
    IDENT_TEAR_CAUGHT.load(Ordering::SeqCst)
}

/// Arm EL1 load of a torn identity `.rodata` VA (ADR-025).
pub fn arm_ident_rodata() {
    IDENT_RODATA_CAUGHT.store(false, Ordering::SeqCst);
    EXPECT_IDENT_RODATA.store(true, Ordering::SeqCst);
}

pub fn ident_rodata_caught() -> bool {
    EXPECT_IDENT_RODATA.store(false, Ordering::SeqCst);
    IDENT_RODATA_CAUGHT.load(Ordering::SeqCst)
}

/// Arm EL1 load of a torn identity `.data` VA (ADR-037).
pub fn arm_ident_data() {
    IDENT_DATA_CAUGHT.store(false, Ordering::SeqCst);
    EXPECT_IDENT_DATA.store(true, Ordering::SeqCst);
}

pub fn ident_data_caught() -> bool {
    EXPECT_IDENT_DATA.store(false, Ordering::SeqCst);
    IDENT_DATA_CAUGHT.load(Ordering::SeqCst)
}

/// Arm EL1 load of a torn identity heap VA (ADR-038).
pub fn arm_ident_heap() {
    IDENT_HEAP_CAUGHT.store(false, Ordering::SeqCst);
    EXPECT_IDENT_HEAP.store(true, Ordering::SeqCst);
}

pub fn ident_heap_caught() -> bool {
    EXPECT_IDENT_HEAP.store(false, Ordering::SeqCst);
    IDENT_HEAP_CAUGHT.load(Ordering::SeqCst)
}

/// Arm ADR-080: EL1 permission DABORT on an EL0-accessible page (PSTATE.PAN).
pub fn arm_pan_el1_fault() {
    PAN_EL1_CAUGHT.store(false, Ordering::SeqCst);
    PAN_EL1_SPSR_PAN.store(false, Ordering::SeqCst);
    EXPECT_PAN_EL1.store(true, Ordering::SeqCst);
}

pub fn pan_el1_fault_caught() -> bool {
    EXPECT_PAN_EL1.store(false, Ordering::SeqCst);
    PAN_EL1_QUIET.store(false, Ordering::SeqCst);
    PAN_EL1_CAUGHT.load(Ordering::SeqCst)
}

/// ADR-098: arm the same catcher for one EL1 load, silently.
pub fn arm_el1_perm_fault_quiet() {
    PAN_EL1_QUIET.store(true, Ordering::SeqCst);
    arm_pan_el1_fault();
}

/// ADR-098: how many EL0 trips have returned to the kernel so far.
pub fn el0_returns() -> u64 {
    EL0_RETURNS.load(Ordering::SeqCst)
}

/// Step 4b (ADR-123): true when CPACR_EL1.FPEN (bits 21:20) == 0b11,
/// enabling hardware FP/NEON in both EL1 and EL0 without trapping.
#[cfg(test)]
static TEST_CLOBBER_EL1_FP: AtomicBool = AtomicBool::new(false);
#[cfg(test)]
static TEST_CLOBBER_EL1_FP_COUNT: AtomicU64 = AtomicU64::new(0);

#[cfg(test)]
pub fn set_test_clobber_el1_fp(enable: bool) {
    TEST_CLOBBER_EL1_FP.store(enable, Ordering::SeqCst);
    if enable {
        TEST_CLOBBER_EL1_FP_COUNT.store(0, Ordering::SeqCst);
    }
}

#[cfg(test)]
pub fn test_clobber_el1_fp_count() -> u64 {
    TEST_CLOBBER_EL1_FP_COUNT.load(Ordering::SeqCst)
}

#[cfg(test)]
pub fn maybe_clobber_el1_fp() {
    if !TEST_CLOBBER_EL1_FP.load(Ordering::Relaxed) {
        return;
    }
    TEST_CLOBBER_EL1_FP_COUNT.fetch_add(1, Ordering::Relaxed);
    unsafe {
        core::arch::asm!(
            "movz x9, #0xbad1",
            "dup v0.2d, x9", "dup v1.2d, x9", "dup v2.2d, x9", "dup v3.2d, x9",
            "dup v4.2d, x9", "dup v5.2d, x9", "dup v6.2d, x9", "dup v7.2d, x9",
            "dup v16.2d, x9", "dup v17.2d, x9", "dup v18.2d, x9", "dup v19.2d, x9",
            "dup v20.2d, x9", "dup v21.2d, x9", "dup v22.2d, x9", "dup v23.2d, x9",
            "dup v24.2d, x9", "dup v25.2d, x9", "dup v26.2d, x9", "dup v27.2d, x9",
            "dup v28.2d, x9", "dup v29.2d, x9", "dup v30.2d, x9", "dup v31.2d, x9",
            "msr fpcr, xzr", "msr fpsr, xzr",
            out("x9") _,
            out("v0") _, out("v1") _, out("v2") _, out("v3") _,
            out("v4") _, out("v5") _, out("v6") _, out("v7") _,
            out("v16") _, out("v17") _, out("v18") _, out("v19") _,
            out("v20") _, out("v21") _, out("v22") _, out("v23") _,
            out("v24") _, out("v25") _, out("v26") _, out("v27") _,
            out("v28") _, out("v29") _, out("v30") _, out("v31") _,
        );
    }
}

pub fn fpen_enabled() -> bool {
    let v: u64;
    unsafe {
        core::arch::asm!(
            "mrs {v}, cpacr_el1",
            v = out(reg) v,
            options(nomem, nostack, preserves_flags),
        );
    }
    ((v >> 20) & 0b11) == 0b11
}

/// True when the caught ADR-080 fault saved SPSR.PAN (bit 22).
pub fn pan_el1_fault_spsr_pan() -> bool {
    PAN_EL1_SPSR_PAN.load(Ordering::SeqCst)
}

/// Arm EL1 load of a torn leftover identity RAM VA (ADR-049).
pub fn arm_ident_ram() {
    IDENT_RAM_CAUGHT.store(false, Ordering::SeqCst);
    EXPECT_IDENT_RAM.store(true, Ordering::SeqCst);
}

pub fn ident_ram_caught() -> bool {
    EXPECT_IDENT_RAM.store(false, Ordering::SeqCst);
    IDENT_RAM_CAUGHT.load(Ordering::SeqCst)
}

/// Arm EL1 load of a torn ADR-087 leftover identity VA (low / tail / kend).
/// The caller prints the per-range marker after a catch.
pub fn arm_ident_left() {
    IDENT_LEFT_CAUGHT.store(false, Ordering::SeqCst);
    EXPECT_IDENT_LEFT.store(true, Ordering::SeqCst);
}

pub fn ident_left_caught() -> bool {
    EXPECT_IDENT_LEFT.store(false, Ordering::SeqCst);
    IDENT_LEFT_CAUGHT.load(Ordering::SeqCst)
}

/// Arm EL0 load of a torn identity text VA (ADR-018 / ADR-019).
pub fn arm_ident_el0() {
    IDENT_EL0_CAUGHT.store(false, Ordering::SeqCst);
    EXPECT_IDENT_EL0.store(true, Ordering::SeqCst);
}

pub fn ident_el0_caught() -> bool {
    EXPECT_IDENT_EL0.store(false, Ordering::SeqCst);
    IDENT_EL0_CAUGHT.load(Ordering::SeqCst)
}

/// `ERET` to EL0 at `user_pc` with `x0 = user_arg` and `SP_EL0 = user_sp`.
/// Returns after the lower-EL handler sends us back to EL1t.
///
/// Default SPSR clears IRQ mask (ADR-041) so standing/task entry can take
/// a lower-EL timer IRQ. Short non-standing trampoline probes that cannot
/// survive mid-probe IRQ must call `eret_to_el0_masked` instead.
///
/// Caller must arm `arm_el0_svc` / `arm_el0_iabort` first. Callee-saved
/// GPRs are saved on the kernel thread stack across the trip.
#[allow(dead_code)] // hello + `#[test_case]` via `src/el0.rs`.
pub unsafe fn eret_to_el0(user_pc: u64, user_arg: u64, user_sp: u64) {
    eret_to_el0_spsr(user_pc, user_arg, user_sp, SPSR_EL0_IRQ_ENABLED);
}

/// `ERET` to EL0 with IRQ masked in SPSR (short non-standing probes).
#[allow(dead_code)]
pub unsafe fn eret_to_el0_masked(user_pc: u64, user_arg: u64, user_sp: u64) {
    eret_to_el0_spsr(user_pc, user_arg, user_sp, SPSR_EL0_MASKED);
}

/// ADR-096: masked `ERET` to EL0 on an explicit TTBR0 (value includes the
/// ASID). The task-to-task probe runs task B on the ASID-B tables.
#[allow(dead_code)]
pub unsafe fn eret_to_el0_masked_ttbr(user_pc: u64, user_arg: u64, user_sp: u64, ttbr: u64) {
    eret_to_el0_spsr_ttbr(user_pc, user_arg, user_sp, SPSR_EL0_MASKED, ttbr);
}

/// ADR-116 (S6, smp2-probe): full EL0 register frame saved on lower-EL timer
/// preemption and restored on resume (potentially on a different core).
#[cfg(feature = "smp2-probe")]
#[repr(C)]
#[derive(Clone, Copy)]
pub struct El0Frame {
    pub x: [u64; 30],
    pub lr: u64,
    pub elr: u64,
    pub spsr: u64,
    pub sp_el0: u64,
}

#[cfg(feature = "smp2-probe")]
impl El0Frame {
    pub const ZERO: Self = Self {
        x: [0; 30],
        lr: 0,
        elr: 0,
        spsr: 0,
        sp_el0: 0,
    };

    pub fn new(elr: u64, sp_el0: u64, irq_enabled: bool) -> Self {
        Self {
            x: [0; 30],
            lr: 0,
            elr,
            spsr: if irq_enabled {
                SPSR_EL0_IRQ_ENABLED
            } else {
                SPSR_EL0_MASKED
            },
            sp_el0,
        }
    }
}

/// ADR-116 (S6, smp2-probe): enter or resume EL0 from a saved El0Frame
/// on an explicit TTBR0 (value includes the ASID). Restores all 31 GPRs,
/// ELR_EL1, SPSR_EL1, and SP_EL0.
#[cfg(feature = "smp2-probe")]
pub unsafe fn eret_to_el0_frame_ttbr(frame: &El0Frame, uttbr: u64) {
    let kslot = crate::paging::to_high_va(crate::paging::identity_pa(EL0_KSP.as_ptr() as u64));
    let cslot = crate::paging::to_high_va(crate::paging::identity_pa(EL0_CONT.as_ptr() as u64));
    let fptr = crate::paging::to_high_va(crate::paging::identity_pa(frame as *const El0Frame as u64));
    core::arch::asm!(
        "stp x19, x20, [sp, #-16]!",
        "stp x21, x22, [sp, #-16]!",
        "stp x23, x24, [sp, #-16]!",
        "stp x25, x26, [sp, #-16]!",
        "stp x27, x28, [sp, #-16]!",
        "stp x29, x30, [sp, #-16]!",
        "mov x9, sp",
        "adr x10, 2f",
        "str x9, [x11]",
        "str x10, [x12]",
        "dsb sy",
        "msr spsel, #1",
        "ldr x9, [x13, #248]",
        "msr elr_el1, x9",
        "ldr x9, [x13, #256]",
        "msr spsr_el1, x9",
        "ldr x9, [x13, #264]",
        "msr sp_el0, x9",
        "msr ttbr0_el1, x14",
        "isb",
        "mov x30, x13",
        "ldp x0, x1, [x30, #0]",
        "ldp x2, x3, [x30, #16]",
        "ldp x4, x5, [x30, #32]",
        "ldp x6, x7, [x30, #48]",
        "ldp x8, x9, [x30, #64]",
        "ldp x10, x11, [x30, #80]",
        "ldp x12, x13, [x30, #96]",
        "ldp x14, x15, [x30, #112]",
        "ldp x16, x17, [x30, #128]",
        "ldp x18, x19, [x30, #144]",
        "ldp x20, x21, [x30, #160]",
        "ldp x22, x23, [x30, #176]",
        "ldp x24, x25, [x30, #192]",
        "ldp x26, x27, [x30, #208]",
        "ldp x28, x29, [x30, #224]",
        "ldr x30, [x30, #240]",
        "eret",
        "2:",
        "ldp x29, x30, [sp], #16",
        "ldp x27, x28, [sp], #16",
        "ldp x25, x26, [sp], #16",
        "ldp x23, x24, [sp], #16",
        "ldp x21, x22, [sp], #16",
        "ldp x19, x20, [sp], #16",
        inout("x11") kslot => _,
        inout("x12") cslot => _,
        inout("x13") fptr => _,
        inout("x14") uttbr => _,
        lateout("x0") _,
        lateout("x1") _,
        lateout("x2") _,
        lateout("x3") _,
        lateout("x4") _,
        lateout("x5") _,
        lateout("x6") _,
        lateout("x7") _,
        lateout("x8") _,
        lateout("x9") _,
        lateout("x10") _,
        lateout("x15") _,
        lateout("x16") _,
        lateout("x17") _,
        lateout("x18") _,
    );
}

unsafe fn eret_to_el0_spsr(user_pc: u64, user_arg: u64, user_sp: u64, spsr: u64) {
    eret_to_el0_spsr_ttbr(user_pc, user_arg, user_sp, spsr, crate::paging::user_ttbr0());
}

unsafe fn eret_to_el0_spsr_ttbr(user_pc: u64, user_arg: u64, user_sp: u64, spsr: u64, uttbr: u64) {
    // After ADR-037 identity `.bss` is unmapped — store via the high twin.
    let kslot = crate::paging::to_high_va(crate::paging::identity_pa(EL0_KSP.as_ptr() as u64));
    let cslot = crate::paging::to_high_va(crate::paging::identity_pa(EL0_CONT.as_ptr() as u64));
    core::arch::asm!(
        "stp x19, x20, [sp, #-16]!",
        "stp x21, x22, [sp, #-16]!",
        "stp x23, x24, [sp, #-16]!",
        "stp x25, x26, [sp, #-16]!",
        "stp x27, x28, [sp, #-16]!",
        "stp x29, x30, [sp, #-16]!",
        // Step 4b (ADR-123): save EL1 callee-saved FP/SIMD (q8..q15) + FPCR/FPSR
        // on the kernel stack before scrubbing all SIMD regs for EL0 entry.
        "sub sp, sp, #144",
        "stp q8, q9, [sp, #0]",
        "stp q10, q11, [sp, #32]",
        "stp q12, q13, [sp, #64]",
        "stp q14, q15, [sp, #96]",
        "mrs {ksp}, fpcr",
        "str {ksp}, [sp, #128]",
        "mrs {ksp}, fpsr",
        "str {ksp}, [sp, #136]",
        "mov {ksp}, sp",
        "adr {cont}, 2f",
        "str {ksp}, [{kslot}]",
        "str {cont}, [{cslot}]",
        "dsb sy",
        // SPSel=0 makes `msr SP_EL0` UNDEF (current SP *is* SP_EL0).
        // Switch to SP_EL1 so the user SP_EL0 write is legal, then ERET.
        "msr spsel, #1",
        "msr elr_el1, {upc}",
        "msr spsr_el1, {spsr}",
        "msr sp_el0, {usp}",
        "mov x0, {uarg}",
        // ADR-123: scrub all EL0-visible FP/SIMD state so zero kernel bits leak.
        "msr fpcr, xzr",
        "msr fpsr, xzr",
        "movi v0.2d, #0",
        "movi v1.2d, #0",
        "movi v2.2d, #0",
        "movi v3.2d, #0",
        "movi v4.2d, #0",
        "movi v5.2d, #0",
        "movi v6.2d, #0",
        "movi v7.2d, #0",
        "movi v8.2d, #0",
        "movi v9.2d, #0",
        "movi v10.2d, #0",
        "movi v11.2d, #0",
        "movi v12.2d, #0",
        "movi v13.2d, #0",
        "movi v14.2d, #0",
        "movi v15.2d, #0",
        "movi v16.2d, #0",
        "movi v17.2d, #0",
        "movi v18.2d, #0",
        "movi v19.2d, #0",
        "movi v20.2d, #0",
        "movi v21.2d, #0",
        "movi v22.2d, #0",
        "movi v23.2d, #0",
        "movi v24.2d, #0",
        "movi v25.2d, #0",
        "movi v26.2d, #0",
        "movi v27.2d, #0",
        "movi v28.2d, #0",
        "movi v29.2d, #0",
        "movi v30.2d, #0",
        "movi v31.2d, #0",
        // ADR-039: no TLBI VMALLE1 on EL0 entry (identity .data/heap torn).
        "msr ttbr0_el1, {uttbr}",
        "isb",
        "eret",
        "2:",
        "ldr x9, [sp, #128]",
        "msr fpcr, x9",
        "ldr x9, [sp, #136]",
        "msr fpsr, x9",
        "ldp q8, q9, [sp, #0]",
        "ldp q10, q11, [sp, #32]",
        "ldp q12, q13, [sp, #64]",
        "ldp q14, q15, [sp, #96]",
        "add sp, sp, #144",
        "ldp x29, x30, [sp], #16",
        "ldp x27, x28, [sp], #16",
        "ldp x25, x26, [sp], #16",
        "ldp x23, x24, [sp], #16",
        "ldp x21, x22, [sp], #16",
        "ldp x19, x20, [sp], #16",
        ksp = out(reg) _,
        cont = out(reg) _,
        kslot = in(reg) kslot,
        cslot = in(reg) cslot,
        upc = in(reg) user_pc,
        spsr = in(reg) spsr,
        usp = in(reg) user_sp,
        uarg = in(reg) user_arg,
        uttbr = in(reg) uttbr,
        lateout("x0") _,
        lateout("x1") _,
        lateout("x2") _,
        lateout("x3") _,
        lateout("x4") _,
        lateout("x5") _,
        lateout("x6") _,
        lateout("x7") _,
        lateout("x8") _,
        lateout("x9") _,
        lateout("x10") _,
        lateout("x11") _,
        lateout("x12") _,
        lateout("x13") _,
        lateout("x14") _,
        lateout("x15") _,
        lateout("x16") _,
        lateout("x17") _,
        lateout("x18") _,
        lateout("v0") _,
        lateout("v1") _,
        lateout("v2") _,
        lateout("v3") _,
        lateout("v4") _,
        lateout("v5") _,
        lateout("v6") _,
        lateout("v7") _,
        lateout("v16") _,
        lateout("v17") _,
        lateout("v18") _,
        lateout("v19") _,
        lateout("v20") _,
        lateout("v21") _,
        lateout("v22") _,
        lateout("v23") _,
        lateout("v24") _,
        lateout("v25") _,
        lateout("v26") _,
        lateout("v27") _,
        lateout("v28") _,
        lateout("v29") _,
        lateout("v30") _,
        lateout("v31") _,
        options(preserves_flags),
    );
}

fn return_from_el0(ctx: &mut ExceptionContext) {
    // ADR-121 T3: every way an EL0 run ends (SYS_EXIT, fault, CPU-budget
    // kill, contained SError) comes back here, so the UDP binding is
    // released on exit, kill and crash alike.
    crate::udpin::release_binding();
    let ksp = EL0_KSP.load(Ordering::SeqCst);
    unsafe {
        core::arch::asm!(
            "msr sp_el0, {sp}",
            "isb",
            sp = in(reg) ksp,
            options(nostack, preserves_flags),
        );
    }
    // Step 4b (ADR-123): scrub EL0 FP/SIMD registers on every exit path
    // (SYS_EXIT, fault, CPU-budget kill, SError) so zero EL0 state leaks.
    ctx.q = [[0; 2]; 32];
    ctx.fpcr = 0;
    ctx.fpsr = 0;
    ctx.elr = EL0_CONT.load(Ordering::SeqCst);
    // ADR-098 fix: resume the kernel with PSTATE.PAN set once ADR-080 enabled
    // it. `SPSR_EL1T_MASKED` alone has PAN (bit 22) clear, so every return
    // from an EL0 trip used to leave the kernel running without PAN until
    // the next `pan::with_user_access` restored it.
    ctx.spsr = SPSR_EL1T_MASKED | if keep_pan() { SPSR_PAN } else { 0 };
    EL0_RETURNS.fetch_add(1, Ordering::SeqCst);
}

#[cfg(not(feature = "pan-keep-leak-probe"))]
fn keep_pan() -> bool {
    crate::pan::pan_is_enabled()
}

/// Negative build (ADR-098): the pre-fix behaviour (kernel resumes with PAN
/// clear after every EL0 trip). The smoke must catch it.
#[cfg(feature = "pan-keep-leak-probe")]
fn keep_pan() -> bool {
    false
}

fn svc_imm(esr: u64) -> u64 {
    esr & 0xffff
}

/// Stay at EL0 after a standing SVC: put user TTBR0 back.
/// AArch64 SVC preferred return is the *next* insn — do not add 4.
/// Last `.data` access must finish before the `msr` (user map omits it).
fn stay_at_el0(_ctx: &mut ExceptionContext) {
    #[cfg(feature = "smp2-probe")]
    let uttbr = {
        let t = crate::el0::active_ttbr0();
        if t != 0 { t } else { crate::paging::user_ttbr0() }
    };
    #[cfg(not(feature = "smp2-probe"))]
    let uttbr = crate::paging::user_ttbr0();
    unsafe {
        core::arch::asm!(
            // ADR-039: no TLBI VMALLE1 on stay-at-EL0 (standing SVC return).
            "msr ttbr0_el1, {t}",
            "isb",
            t = in(reg) uttbr,
            options(nostack, preserves_flags),
        );
    }
}

fn is_trans_iabort(esr: u64) -> bool {
    let ec = (esr >> 26) & 0x3f;
    let ifsc = esr & 0x3f;
    ec == ESR_EC_IABORT_CURRENT
        && (ifsc == ESR_IFSC_TRANS_L1 || ifsc == ESR_IFSC_TRANS_L2 || ifsc == ESR_IFSC_TRANS_L3)
}

fn is_perm_iabort(esr: u64) -> bool {
    let ec = (esr >> 26) & 0x3f;
    let ifsc = esr & 0x3f;
    ec == ESR_EC_IABORT_CURRENT
        && (ifsc == ESR_IFSC_PERM_L1 || ifsc == ESR_IFSC_PERM_L2 || ifsc == ESR_IFSC_PERM_L3)
}

fn is_perm_iabort_lower(esr: u64) -> bool {
    let ec = (esr >> 26) & 0x3f;
    let ifsc = esr & 0x3f;
    ec == ESR_EC_IABORT_LOWER
        && (ifsc == ESR_IFSC_PERM_L1 || ifsc == ESR_IFSC_PERM_L2 || ifsc == ESR_IFSC_PERM_L3)
}

fn is_trans_iabort_lower(esr: u64) -> bool {
    let ec = (esr >> 26) & 0x3f;
    let ifsc = esr & 0x3f;
    ec == ESR_EC_IABORT_LOWER
        && (ifsc == ESR_IFSC_TRANS_L1 || ifsc == ESR_IFSC_TRANS_L2 || ifsc == ESR_IFSC_TRANS_L3)
}

fn is_el0_kernel_fetch(esr: u64) -> bool {
    is_perm_iabort_lower(esr) || is_trans_iabort_lower(esr)
}

fn is_trans_dabort(esr: u64) -> bool {
    let ec = (esr >> 26) & 0x3f;
    let dfsc = esr & 0x3f;
    ec == ESR_EC_DABORT_CURRENT
        && (dfsc == ESR_DFSC_TRANS_L1 || dfsc == ESR_DFSC_TRANS_L2 || dfsc == ESR_DFSC_TRANS_L3)
}

fn is_perm_dabort(esr: u64) -> bool {
    let ec = (esr >> 26) & 0x3f;
    let dfsc = esr & 0x3f;
    ec == ESR_EC_DABORT_CURRENT
        && (dfsc == ESR_DFSC_PERM_L1 || dfsc == ESR_DFSC_PERM_L2 || dfsc == ESR_DFSC_PERM_L3)
}

fn is_el0_kernel_read(esr: u64) -> bool {
    let ec = (esr >> 26) & 0x3f;
    let dfsc = esr & 0x3f;
    if ec != ESR_EC_DABORT_LOWER {
        return false;
    }
    dfsc == ESR_DFSC_TRANS_L1
        || dfsc == ESR_DFSC_TRANS_L2
        || dfsc == ESR_DFSC_TRANS_L3
        || dfsc == ESR_DFSC_PERM_L1
        || dfsc == ESR_DFSC_PERM_L2
        || dfsc == ESR_DFSC_PERM_L3
}

/// Execute `BRK #0`. The first-level current-EL sync handler skips the instruction.
pub fn breakpoint() {
    unsafe {
        core::arch::asm!("brk #0");
    }
}

/// Hello-kernel FR-07 probe: nest a `BRK` from a near-empty thread stack.
#[allow(dead_code)] // hello kernel only; tests must not nest.
pub fn trigger_fatal_nested() -> ! {
    NEST_FATAL.store(true, Ordering::SeqCst);
    unsafe {
        trigger_fatal_nested_asm();
    }
    fatal_probe_missed();
}

#[allow(dead_code)] // used by cpu1 fatal park under smp2-probe
fn park_forever() -> ! {
    loop {
        unsafe {
            core::arch::asm!("wfe", options(nomem, nostack));
        }
    }
}

fn park() -> ! {
    #[cfg(any(test, feature = "force-fail", feature = "psci-exit"))]
    crate::qemu::exit_failure();
    #[cfg(not(any(test, feature = "force-fail", feature = "psci-exit")))]
    park_forever();
}

/// Drop to EL1 if needed, point `VBAR_EL1` at the table, then split stacks.
pub fn init() {
    unsafe {
        ensure_el1();
    }
    let el = current_el();
    if el != 1 {
        let _ = core::fmt::Write::write_fmt(
            &mut uart::raw(),
            format_args!("exception: need EL1, CurrentEL={}\n", el),
        );
        park();
    }
    let vbar = vector_table_addr();
    if vbar & 0x7ff != 0 {
        let _ = core::fmt::Write::write_fmt(
            &mut uart::raw(),
            format_args!("exception: VBAR misaligned {:#x}\n", vbar),
        );
        park();
    }
    let exc_top = exc_stack_top();
    if exc_top & 0xf != 0
        || fatal_stack_top() & 0xf != 0
        || thread_stack_top() & 0xf != 0
        || exc_stack_bottom() >= exc_top
        || fatal_stack_bottom() >= fatal_stack_top()
        || thread_stack_bottom() >= thread_stack_top()
    {
        uart::write_str_raw("exception: stack range invalid\n");
        park();
    }
    // SP_EL1 is not an MRS/MSR-accessible register at EL1 (UNDEF).
    // While SPSel is still 1, SP is SP_EL1: save the thread pointer to
    // SP_EL0 (that register is legal at EL1), then `mov sp` to the
    // exception stack, then SPSel = 0.
    unsafe {
        core::arch::asm!(
            "msr vbar_el1, {v}",
            "isb",
            "mov {tmp}, sp",
            "msr sp_el0, {tmp}",
            "mov sp, {exc}",
            "msr spsel, #0",
            "isb",
            v = in(reg) vbar,
            exc = in(reg) exc_top,
            tmp = out(reg) _,
        );
    }
}

#[no_mangle]
pub extern "C" fn handle_sync_exception(ctx: &mut ExceptionContext) {
    if is_perm_iabort(ctx.esr) && EXPECT_NX.swap(false, Ordering::SeqCst) {
        NX_CAUGHT.store(true, Ordering::SeqCst);
        uart::write_str_raw("wx: nx heap\n");
        // Resume as if the `blr` to the NX payload returned.
        ctx.elr = ctx.lr;
        return;
    }
    if is_perm_iabort(ctx.esr) && EXPECT_RO_NX.swap(false, Ordering::SeqCst) {
        RO_NX_CAUGHT.store(true, Ordering::SeqCst);
        uart::write_str_raw("ro: nx data\n");
        ctx.elr = ctx.lr;
        return;
    }
    if is_perm_dabort(ctx.esr) && EXPECT_RO_WRITE.swap(false, Ordering::SeqCst) {
        RO_WRITE_CAUGHT.store(true, Ordering::SeqCst);
        uart::write_str_raw("ro: write fault\n");
        ctx.elr = ctx.elr.wrapping_add(4);
        return;
    }
    if is_perm_dabort(ctx.esr) && EXPECT_PAN_EL1.swap(false, Ordering::SeqCst) {
        // SPSR.PAN is bit 22 — proves PSTATE.PAN was set at the fault
        // (MRS PAN may read 0 under some QEMU TCG builds; SPSR is the probe).
        PAN_EL1_SPSR_PAN.store(ctx.spsr & (1 << 22) != 0, Ordering::SeqCst);
        PAN_EL1_CAUGHT.store(true, Ordering::SeqCst);
        if !PAN_EL1_QUIET.swap(false, Ordering::SeqCst) {
            uart::write_str_raw("pan: el1-fault\n");
        }
        ctx.elr = ctx.elr.wrapping_add(4);
        return;
    }
    if is_trans_dabort(ctx.esr) && EXPECT_GUARD.load(Ordering::SeqCst) && va_in_guard(far_el1()) {
        crate::guard::note_fault();
        // Skip the faulting store. Unlike the heap NX `blr`, LR is the
        // caller — jumping there would abandon the callee stack frame.
        ctx.elr = ctx.elr.wrapping_add(4);
        return;
    }
    #[cfg(feature = "smp2-probe")]
    if is_trans_dabort(ctx.esr) {
        let want = EXPECT_DABORT_VA.load(Ordering::SeqCst);
        if want != 0 && (far_el1() & !0xfff) == want {
            EXPECT_DABORT_VA.store(0, Ordering::SeqCst);
            DABORT_VA_CAUGHT.store(ctx.esr | 1 << 63, Ordering::SeqCst);
            ctx.elr = ctx.elr.wrapping_add(4);
            return;
        }
    }
    if is_trans_dabort(ctx.esr)
        && EXPECT_ASID_CONFLICT.swap(false, Ordering::SeqCst)
        && (far_el1() & !0xfff) == crate::paging::ASID_CONFLICT_VA
    {
        ASID_CONFLICT_CAUGHT.store(true, Ordering::SeqCst);
        uart::write_str_raw("asid: conflict\n");
        ctx.elr = ctx.elr.wrapping_add(4);
        return;
    }
    if is_trans_iabort(ctx.esr)
        && EXPECT_IDENT_TEAR.swap(false, Ordering::SeqCst)
        && crate::paging::is_torn_identity_va(ctx.elr)
    {
        IDENT_TEAR_CAUGHT.store(true, Ordering::SeqCst);
        uart::write_str_raw("ident: fault\n");
        ctx.elr = ctx.lr;
        return;
    }
    if is_trans_dabort(ctx.esr)
        && EXPECT_IDENT_RODATA.swap(false, Ordering::SeqCst)
        && crate::paging::is_torn_identity_va(far_el1())
    {
        IDENT_RODATA_CAUGHT.store(true, Ordering::SeqCst);
        uart::write_str_raw("ident: rodata-fault\n");
        ctx.elr = ctx.elr.wrapping_add(4);
        return;
    }
    if is_trans_dabort(ctx.esr)
        && EXPECT_IDENT_DATA.swap(false, Ordering::SeqCst)
        && crate::paging::is_torn_identity_va(far_el1())
    {
        IDENT_DATA_CAUGHT.store(true, Ordering::SeqCst);
        uart::write_str_raw("ident: data-fault\n");
        ctx.elr = ctx.elr.wrapping_add(4);
        return;
    }
    if is_trans_dabort(ctx.esr)
        && EXPECT_IDENT_HEAP.swap(false, Ordering::SeqCst)
        && crate::paging::is_torn_identity_va(far_el1())
    {
        IDENT_HEAP_CAUGHT.store(true, Ordering::SeqCst);
        uart::write_str_raw("ident: heap-fault\n");
        ctx.elr = ctx.elr.wrapping_add(4);
        return;
    }
    if is_trans_dabort(ctx.esr)
        && EXPECT_IDENT_RAM.swap(false, Ordering::SeqCst)
        && crate::paging::is_torn_identity_va(far_el1())
    {
        IDENT_RAM_CAUGHT.store(true, Ordering::SeqCst);
        uart::write_str_raw("ident: ram-fault\n");
        ctx.elr = ctx.elr.wrapping_add(4);
        return;
    }
    if is_trans_dabort(ctx.esr)
        && EXPECT_IDENT_LEFT.swap(false, Ordering::SeqCst)
        && crate::paging::is_torn_identity_va(far_el1())
    {
        IDENT_LEFT_CAUGHT.store(true, Ordering::SeqCst);
        ctx.elr = ctx.elr.wrapping_add(4);
        return;
    }
    let ec = (ctx.esr >> 26) & 0x3f;
    if ec == ESR_EC_BRK_A64 {
        BRK_COUNT.fetch_add(1, Ordering::SeqCst);
        println!(
            "exception: sync BRK esr={:#x} elr={:#x}",
            ctx.esr, ctx.elr
        );
        ctx.elr = ctx.elr.wrapping_add(4);
        if NEST_FATAL.swap(false, Ordering::SeqCst) {
            #[cfg(all(not(any(test, feature = "force-fail")), feature = "psci-exit"))]
            NEST_FATAL_ARMED.store(true, Ordering::SeqCst);
            // Still on SP_EL1 / SPSel=1. Nested BRK takes the SP_ELx bank.
            unsafe {
                core::arch::asm!("brk #0");
            }
        }
        return;
    }
    uart::write_str_raw("exception: unhandled sync\n");
    let mut u = uart::raw();
    let _ = writeln!(u, "exception: unhandled sync esr={:#x} elr={:#x}", ctx.esr, ctx.elr);
    park();
}

#[no_mangle]
pub extern "C" fn handle_sync_lower_el(ctx: &mut ExceptionContext) {
    let ec = (ctx.esr >> 26) & 0x3f;
    // ADR-092 (G2): the store probe captures whatever EL0 raised first.
    if EXPECT_EL0_WRITE.swap(false, Ordering::SeqCst) {
        let kind = if ec == ESR_EC_DABORT_LOWER {
            1
        } else if ec == ESR_EC_BRK_A64 {
            2
        } else {
            3
        };
        EL0_WRITE_ESR.store(ctx.esr, Ordering::SeqCst);
        EL0_WRITE_FAR.store(far_el1(), Ordering::SeqCst);
        EL0_WRITE_ELR.store(ctx.elr, Ordering::SeqCst);
        EL0_WRITE_KIND.store(kind, Ordering::SeqCst);
        return_from_el0(ctx);
        return;
    }
    // ADR-096: task-to-task probe captures whatever EL0 raised first.
    if EXPECT_EL0_CAPTURE.swap(false, Ordering::SeqCst) {
        EL0_CAP_ESR.store(ctx.esr, Ordering::SeqCst);
        EL0_CAP_FAR.store(far_el1(), Ordering::SeqCst);
        EL0_CAP_ELR.store(ctx.elr, Ordering::SeqCst);
        EL0_CAP_X1.store(ctx.x[1], Ordering::SeqCst);
        EL0_CAP_TAKEN.store(true, Ordering::SeqCst);
        return_from_el0(ctx);
        return;
    }
    if ec == ESR_EC_SVC_A64
        && svc_imm(ctx.esr) == crate::syscall::SVC_PROBE_RETURN
        && EXPECT_EL0_SVC.swap(false, Ordering::SeqCst)
    {
        EL0_SVC_CAUGHT.store(true, Ordering::SeqCst);
        uart::write_str_raw("el0: svc\n");
        return_from_el0(ctx);
        return;
    }
    if ec == ESR_EC_SVC_A64
        && svc_imm(ctx.esr) == SVC1_IMM
        && EXPECT_EL0_STANDING.load(Ordering::SeqCst)
        && crate::el0::is_active()
    {
        EL0_STANDING_CAUGHT.store(true, Ordering::SeqCst);
        uart::write_str_raw("el0: standing\n");
        stay_at_el0(ctx);
        return;
    }
    if ec == ESR_EC_SVC_A64
        && svc_imm(ctx.esr) == SVC2_IMM
        && EXPECT_EL0_STANDING.swap(false, Ordering::SeqCst)
        && EL0_STANDING_CAUGHT.load(Ordering::SeqCst)
        && ctx.x[1] == STANDING_MAGIC
    {
        crate::el0::clear_active();
        EL0_RESTORED_CAUGHT.store(true, Ordering::SeqCst);
        uart::write_str_raw("el0: restored\n");
        return_from_el0(ctx);
        return;
    }
    if ec == ESR_EC_SVC_A64 {
        if let Some(action) = crate::syscall::dispatch(ctx) {
            match action {
                crate::syscall::SvcAction::StayEl0 => stay_at_el0(ctx),
                crate::syscall::SvcAction::ReturnEl1 => {
                    crate::el0::restore_exit();
                    return_from_el0(ctx);
                }
            }
            return;
        }
    }
    if is_el0_kernel_fetch(ctx.esr) && EXPECT_EL0_IABORT.swap(false, Ordering::SeqCst) {
        EL0_IABORT_CAUGHT.store(true, Ordering::SeqCst);
        uart::write_str_raw("el0: nx kernel\n");
        return_from_el0(ctx);
        return;
    }
    if is_el0_kernel_read(ctx.esr) && EXPECT_EL0_DABORT.swap(false, Ordering::SeqCst) {
        EL0_DABORT_CAUGHT.store(true, Ordering::SeqCst);
        uart::write_str_raw("el0: no kernel read\n");
        return_from_el0(ctx);
        return;
    }
    if is_el0_kernel_read(ctx.esr)
        && EXPECT_TTBR1_DABORT.swap(false, Ordering::SeqCst)
        && (far_el1() & !0xfff) == crate::paging::TTBR1_PRIV
    {
        TTBR1_DABORT_CAUGHT.store(true, Ordering::SeqCst);
        uart::write_str_raw("ttbr1: no el0\n");
        return_from_el0(ctx);
        return;
    }
    if is_el0_kernel_read(ctx.esr)
        && EXPECT_IDENT_EL0.swap(false, Ordering::SeqCst)
        && crate::paging::is_torn_identity_va(far_el1())
    {
        IDENT_EL0_CAUGHT.store(true, Ordering::SeqCst);
        uart::write_str_raw("ident: no el0\n");
        return_from_el0(ctx);
        return;
    }
    if crate::el0::restore_fault() {
        uart::write_str_raw("el0: restore-fail\n");
        return_from_el0(ctx);
        return;
    }
    let far = far_el1();
    if crate::el0::fault_app(ctx.esr, ctx.elr, far) {
        crate::syscall::kill_app();
        let mut u = uart::raw();
        let _ = writeln!(
            u,
            "el0: app-fault esr={:#x} elr={:#x} far={:#x}",
            ctx.esr, ctx.elr, far
        );
        return_from_el0(ctx);
        return;
    }
    uart::write_str_raw("exception: unhandled lower sync\n");
    let mut u = uart::raw();
    let _ = writeln!(
        u,
        "exception: unhandled lower sync esr={:#x} elr={:#x}",
        ctx.esr, ctx.elr
    );
    park();
}

#[no_mangle]
pub extern "C" fn handle_irq(_ctx: &mut ExceptionContext) {
    crate::gic::handle_irq();
}

/// Lower-EL IRQ while standing: handle GIC, then return to EL0 (ADR-040).
#[no_mangle]
pub extern "C" fn handle_irq_lower_el(ctx: &mut ExceptionContext) {
    let ticks_before = crate::timer::tick_count_this_cpu();
    crate::gic::handle_irq();
    let timer_ticked = crate::timer::tick_count_this_cpu() != ticks_before;
    if crate::el0::is_active() {
        if EXPECT_EL0_IRQ.swap(false, Ordering::SeqCst) {
            EL0_IRQ_CAUGHT.store(true, Ordering::SeqCst);
            uart::write_str_raw("el0: irq\n");
        }
        #[cfg(feature = "smp2-probe")]
        if timer_ticked && crate::smp::try_preempt_el0(ctx) {
            crate::el0::clear_active();
            return_from_el0(ctx);
            return;
        }
        if timer_ticked && crate::el0::app_cpu_tick(ctx.elr) {
            crate::timer::stop();
            crate::syscall::kill_app();
            if let Some((used, max, elr)) = crate::el0::last_app_cpu_limit() {
                let mut u = uart::raw();
                let _ = writeln!(
                    u,
                    "el0: app-limit kind=cpu ticks={} max={} elr={:#x}",
                    used, max, elr
                );
            }
            return_from_el0(ctx);
            return;
        }
        #[cfg(test)]
        maybe_clobber_el1_fp();
        stay_at_el0(ctx);
        return;
    }
    uart::write_str_raw("exception: unhandled lower irq\n");
    park();
}

/// Lower-EL FIQ while standing: handle GIC Group 0 as FIQ, return to EL0 (ADR-043).
#[no_mangle]
pub extern "C" fn handle_fiq_lower_el(_ctx: &mut ExceptionContext) {
    crate::gic::handle_fiq();
    if crate::el0::is_active() {
        if EXPECT_EL0_FIQ.swap(false, Ordering::SeqCst) {
            EL0_FIQ_CAUGHT.store(true, Ordering::SeqCst);
            uart::write_str_raw("el0: fiq\n");
        }
        stay_at_el0(_ctx);
        return;
    }
    uart::write_str_raw("exception: unhandled lower fiq\n");
    park();
}

/// Lower-EL SError while standing: stay at EL0 when EXPECT is armed (ADR-045).
/// Taken inject on QEMU 10 virt + `-cpu cortex-a57` is still Planned — hello
/// prints `el0: serror-park` when the host inject does not fire.
#[no_mangle]
pub extern "C" fn handle_serror_lower_el(_ctx: &mut ExceptionContext) {
    if crate::el0::is_active() {
        if EXPECT_EL0_SERROR.swap(false, Ordering::SeqCst) {
            // ADR-111 (N2): in the shim build, only an SError with ESR EC 0x2f
            // counts, and it is reported as *virtual* (EL2 HCR_EL2.VSE).
            #[cfg(feature = "el2-vserror")]
            {
                let ec = _ctx.esr >> 26;
                if ec == 0x2f {
                    EL0_SERROR_CAUGHT.store(true, Ordering::SeqCst);
                    let _ = writeln!(
                        uart::raw(),
                        "el0: virtual serror taken (el2 vse) ec={:#x} esr={:#x}",
                        ec, _ctx.esr
                    );
                } else {
                    let _ = writeln!(uart::raw(), "el0: virtual serror wrong ec={:#x}", ec);
                }
                stay_at_el0(_ctx);
                return;
            }
            #[cfg(not(feature = "el2-vserror"))]
            {
                // ADR-112 (B3): keep ESR_EL1 before reporting the take.
                #[cfg(feature = "b2-serror")]
                B2_SERROR_ESR.store(_ctx.esr, Ordering::SeqCst);
                EL0_SERROR_CAUGHT.store(true, Ordering::SeqCst);
                // ADR-110 (N1): a taken SError on core 1 gets its own locked line,
                // so the single-core `el0: serror` cue can't be faked by cpu1.
                #[cfg(feature = "smp2-serror-probe")]
                if crate::percpu::id() == 1 {
                    crate::smp::line(format_args!("smp: cpu1 el0 serror taken cpu=1"));
                    stay_at_el0(_ctx);
                    return;
                }
                uart::write_str_raw("el0: serror\n");
            }
        }
        stay_at_el0(_ctx);
        return;
    }
    uart::write_str_raw("exception: unhandled lower serror\n");
    park();
}

/// ADR-114 R3c: `ISR_EL1.A`, an SError is pending (a physical one, or a
/// **virtual SError** when EL2 set `HCR_EL2.VSE` with `AMO`). ctos runs EL1
/// and the EL0 apps with PSTATE.A masked (SPSR 0x340), so such an SError is
/// never taken during an app run; this is where it shows.
pub fn serror_pending() -> bool {
    let isr: u64;
    unsafe { core::arch::asm!("mrs {}, isr_el1", out(reg) isr, options(nomem, nostack)) };
    isr & (1 << 8) != 0
}

/// FEAT_RAS (`ID_AA64PFR0_EL1.RAS != 0`): ESB defers a pending SError into
/// `DISR_EL1` (for a virtual SError: `VDISR_EL2` with the `VSESR_EL2` syndrome).
fn ras_present() -> bool {
    let pfr0: u64;
    unsafe { core::arch::asm!("mrs {}, id_aa64pfr0_el1", out(reg) pfr0, options(nomem, nostack)) };
    (pfr0 >> 28) & 0xf != 0
}

/// ADR-114 R3c: take the pending SError in a controlled way at EL1 with the
/// RAS Error Synchronization Barrier (as Linux does at EL0 entry): `ESB`
/// with PSTATE.A masked defers it, clears it, and records its syndrome in
/// `DISR_EL1`. Returns the ISS (`DISR_EL1[24:0]`: IDS, AET, EA, DFSC), or
/// `None` without FEAT_RAS or with no deferred record (unknown syndrome).
fn defer_serror() -> Option<u64> {
    if !ras_present() {
        return None;
    }
    let disr: u64;
    unsafe {
        core::arch::asm!(
            "hint #16",                 // ESB
            "mrs {d}, S3_0_C12_C1_1",   // DISR_EL1
            "msr S3_0_C12_C1_1, xzr",
            "isb",
            d = out(reg) disr,
            options(nostack),
        );
    }
    if disr & (1 << 31) == 0 {
        return None;
    }
    Some(disr & 0x1ff_ffff)
}

/// ADR-114 R3c classification of an SError syndrome (ESR/DISR ISS).
/// Containable (kill only the EL0 app): IDS = 0, DFSC = 0x11 (asynchronous
/// SError) and AET = UEO (0b010), UER (0b011) or CE (0b110). Everything else
/// parks: AET = UC (0b000) or UEU (0b001; conservative: the PE state may be
/// wrong, so the kernel is not trusted to go on), IDS = 1 (implementation
/// defined), another DFSC, or no syndrome at all.
pub fn classify_serror(iss: u64) -> Option<&'static str> {
    if iss & (1 << 24) != 0 || iss & 0x3f != 0x11 {
        return None;
    }
    match (iss >> 10) & 0x7 {
        0b010 => Some("ueo"),
        0b011 => Some("uer"),
        0b110 => Some("ce"),
        _ => None,
    }
}

/// ADR-114 R3c: at an EL0 boundary (`nr` = Some(public SVC) at entry, None
/// after the run returned), check for a pending SError. None pending: false.
/// Containable: print `exception: serror contained at=… aet=…; app killed`
/// and return true (the caller kills only that app). Otherwise park with the
/// hard-stop marker (fail closed, ADR-053).
fn serror_at_boundary(nr: Option<u64>) -> bool {
    if !serror_pending() {
        return false;
    }
    #[cfg(any(feature = "workapp-vserror", feature = "telapp-vserror"))]
    let policy = crate::wvserror::policy();
    #[cfg(not(any(feature = "workapp-vserror", feature = "telapp-vserror")))]
    let policy = 0u8;
    // Test-build controls only (workapp-vserror): 1 = ignore it (nostop),
    // 2 = park even if containable, 3 = contain even if not containable.
    if policy == 1 {
        return false;
    }
    let mut contain = defer_serror().and_then(classify_serror);
    if policy == 2 {
        contain = None;
    } else if policy == 3 && contain.is_none() {
        contain = Some("unc");
    }
    let mut w = uart::raw();
    match (contain, nr) {
        (Some(aet), Some(nr)) => {
            let _ = writeln!(w, "exception: serror contained at=svc nr={} aet={}; app killed", nr, aet);
            true
        }
        (Some(aet), None) => {
            let _ = writeln!(w, "exception: serror contained at=el0-return aet={}; app killed", aet);
            true
        }
        (None, Some(nr)) => {
            let _ = writeln!(w, "exception: serror pending at=svc nr={}; hard stop", nr);
            park();
        }
        (None, None) => {
            uart::write_str_raw("exception: serror pending at=el0-return; hard stop\n");
            park();
        }
    }
}

/// ADR-114 R3c: before a public EL0 call runs. True = contained, kill the app.
pub fn serror_at_svc(nr: u64) -> bool {
    serror_at_boundary(Some(nr))
}

/// ADR-114 R3c: after an EL0 run returned (after `SYS_EXIT`). True = contained,
/// the run's result must not be trusted.
pub fn serror_at_el0_return() -> bool {
    serror_at_boundary(None)
}

#[no_mangle]
pub extern "C" fn handle_unhandled_exception(kind: u64) -> ! {
    uart::write_str_raw("exception: unhandled vector\n");
    let mut u = uart::raw();
    let _ = writeln!(u, "exception: unhandled vector {:#x}", kind);
    park();
}

#[no_mangle]
pub extern "C" fn handle_fatal_exception(esr: u64, elr: u64, kind: u64) -> ! {
    // ADR-105: on a secondary the S5 probe only needs the stack check;
    // core 0 prints the clean line. Skip raw UART so it cannot tear core 0's
    // locked lines. Core 0 (and the default build) still print the FR-07 marker.
    #[cfg(feature = "smp2-probe")]
    {
        if crate::percpu::id() != 0 {
            let sp: u64;
            unsafe { core::arch::asm!("mov {s}, sp", s = out(reg) sp, options(nomem, nostack)) };
            crate::smp::note_cpu1_fatal(crate::smp::on_cpu1_fatal_stack(sp));
            park_forever();
        }
    }
    // Marker first, before any formatting, and without the UART mutex.
    uart::write_str_raw("exception: fatal nested\n");
    let mut u = uart::raw();
    let _ = writeln!(
        u,
        "exception: fatal esr={:#x} elr={:#x} kind={:#x}",
        esr, elr, kind
    );
    #[cfg(all(not(any(test, feature = "force-fail")), feature = "psci-exit"))]
    if NEST_FATAL_ARMED.swap(false, Ordering::SeqCst) {
        crate::qemu::exit_success();
    }
    park();
}

#[no_mangle]
pub extern "C" fn fatal_probe_missed() -> ! {
    uart::write_str_raw("exception: fatal probe missed\n");
    park();
}

#[cfg(test)]
#[test_case]
fn vbar_el1_points_at_table() {
    assert_eq!(current_el(), 1);
    // After paging::init the table is fetched via the TTBR1 RAM alias.
    // The link address stays identity (`0x4008_0000` + offset).
    let ident = vector_table_addr();
    let high = crate::paging::to_high_va(ident);
    assert_eq!(vbar_el1(), high);
    assert!(crate::paging::is_high_va(vbar_el1()));
    assert_eq!(high.wrapping_sub(ident), crate::paging::TTBR1_BASE);
}

#[cfg(test)]
#[test_case]
fn breakpoint_from_current_el() {
    let before = brk_count();
    breakpoint();
    assert_eq!(brk_count(), before + 1);
}

#[cfg(test)]
#[test_case]
fn spsel_uses_thread_stack() {
    assert_eq!(spsel(), 0);
    let sp = current_sp();
    assert!(sp > thread_stack_bottom());
    assert!(sp <= thread_stack_top());
}

#[cfg(test)]
#[test_case]
fn stacks_are_distinct_and_aligned() {
    let ranges = [
        (thread_stack_bottom(), thread_stack_top()),
        (exc_stack_bottom(), exc_stack_top()),
        (fatal_stack_bottom(), fatal_stack_top()),
    ];
    for (i, (lo, hi)) in ranges.iter().enumerate() {
        assert_eq!(lo & 0xf, 0, "stack {i} bottom misaligned");
        assert_eq!(hi & 0xf, 0, "stack {i} top misaligned");
        assert!(hi > lo, "stack {i} empty");
        for (j, (lo2, hi2)) in ranges.iter().enumerate() {
            if i == j {
                continue;
            }
            assert!(*hi <= *lo2 || *hi2 <= *lo, "stack {i} overlaps {j}");
        }
    }
}
