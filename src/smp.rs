//! ADR-100 S1 + ADR-102 S2: opt-in secondary-CPU probe (`--features smp2-probe`).
//!
//! S1 (kept): the primary asks QEMU `virt` PSCI (HVC conduit, no EL2/EL3
//! firmware) to power on MPIDR Aff0=1 at `_secondary_entry` (a separate
//! symbol in the `_start` stub page; `_start` itself is untouched). MMU off,
//! the secondary writes one raw serial line with its MPIDR and stores MPIDR
//! to the first word of a parameter block whose PA the primary passed in
//! `context_id`.
//!
//! S2 (ADR-102): instead of parking MMU off, the secondary loads MAIR / TCR /
//! TTBR0 / TTBR1 / SCTLR from that block (the values core 0 is running with,
//! except SCTLR.SPAN forced back to its reset value 1), turns the MMU on
//! (shared kernel tables), switches to its own stack, and branches to
//! [`cpu1_main`] at the TTBR1 high alias. There it installs **its own**
//! vector table, clears SCTLR.SPAN and sets PSTATE.PAN itself, reads all of
//! it back, then takes one deliberate `brk` that its own vectors handle. All
//! post-MMU output goes through the `UART` spin lock, one line per lock hold.
//!
//! S3 (ADR-103): cross-core unmap probe. S4 (ADR-104): core 1 then enters
//! the kernel's normal mode (PerCpu in `TPIDR_EL1`, kernel vectors, own
//! stacks, own GIC CPU interface + timer) and runs the EL0 isolation probes
//! while core 0 waits; then both cores run the ASID-generation probes.
//!
//! S5 (ADR-105): after S4, both cores pick tasks from a locked run queue and
//! run EL0 concurrently (private TaskSpace + allocator ASID each); a mid-run
//! ASID rollover keeps core 1's running ASID reserved.
//!
//! Not a general-purpose SMP OS. No preemption, no drivers on core 1. The
//! default build has none of this code and QEMU runs one core (ADR-091 rev 4
//! scope is unchanged).

use core::arch::{asm, global_asm};
use core::fmt::Write;
use core::sync::atomic::{AtomicU64, Ordering};

/// PSCI 0.2+ CPU_ON, SMC64/HVC64 calling convention.
const PSCI_CPU_ON_64: u64 = 0xC400_0003;
/// Target core: MPIDR affinity Aff0=1 on QEMU `virt` `-smp 2`.
const TARGET_MPIDR: u64 = 1;
/// Secondary never wrote: sentinel kept distinct from any real MPIDR.
const NOT_SEEN: u64 = 0;
/// `brk` immediate the secondary takes on purpose (ADR-102).
const BRK_IMM: u64 = 0x5102;
/// ESR_EL1 for `brk #BRK_IMM` from AArch64: EC=0x3C, IL=1, ISS=imm16.
const BRK_ESR: u64 = (0x3c << 26) | (1 << 25) | BRK_IMM;
const SCTLR_M: u64 = 1 << 0;
const SCTLR_SPAN: u64 = 1 << 23;
/// Console-lock lines each core prints while the other is live.
const TICKS: u64 = 4;

/// Verdict codes the secondary publishes in `Block::verdict`.
const V_NONE: u64 = 0;
const V_OK: u64 = 1;
const V_MMU: u64 = 2;
const V_PAN: u64 = 3;
const V_SPAN: u64 = 4;
const V_VBAR: u64 = 5;
const V_EXC: u64 = 6;
const V_PAN_HANDLER: u64 = 7;

/// Parameter block. Offsets are used by `_secondary_entry` (MMU off).
#[repr(C, align(64))]
struct Block {
    mpidr: AtomicU64, // 0: written MMU off by the secondary
    mair: u64,        // 8
    tcr: u64,         // 16
    ttbr0: u64,       // 24
    ttbr1: u64,       // 32
    sctlr: u64,       // 40
    sp: u64,          // 48: high VA, top of SECONDARY_STACK
    entry: u64,       // 56: high VA of cpu1_main
    arg: u64,         // 64: high VA of this block
    verdict: AtomicU64,
    ticks: AtomicU64,
    go: AtomicU64,
    xtlb_va: AtomicU64,
    xtlb_phase: AtomicU64,
    xtlb_result: AtomicU64,
    // ADR-104 (S4). Written with the MMU on only.
    s4_go: AtomicU64,
    s4_phase: AtomicU64,
    s4_kttbr0: AtomicU64,
    s4_span: AtomicU64,
    s4_va: AtomicU64,
    s4_asid: AtomicU64,
    s4_gen: AtomicU64,
    s4_result: AtomicU64,
    s4_probes: AtomicU64,
    s4_failed: AtomicU64,
    s5_go: AtomicU64,
    s6_go: AtomicU64,
    s7_go: AtomicU64,
    #[cfg(feature = "workapp-smp2")]
    workapp_go: AtomicU64,
}

static mut BLOCK: Block = Block {
    mpidr: AtomicU64::new(NOT_SEEN),
    mair: 0,
    tcr: 0,
    ttbr0: 0,
    ttbr1: 0,
    sctlr: 0,
    sp: 0,
    entry: 0,
    arg: 0,
    verdict: AtomicU64::new(V_NONE),
    ticks: AtomicU64::new(0),
    go: AtomicU64::new(0),
    xtlb_va: AtomicU64::new(0),
    xtlb_phase: AtomicU64::new(0),
    xtlb_result: AtomicU64::new(0),
    s4_go: AtomicU64::new(0),
    s4_phase: AtomicU64::new(0),
    s4_kttbr0: AtomicU64::new(0),
    s4_span: AtomicU64::new(0),
    s4_va: AtomicU64::new(0),
    s4_asid: AtomicU64::new(0),
    s4_gen: AtomicU64::new(0),
    s4_result: AtomicU64::new(0),
    s4_probes: AtomicU64::new(0),
    s4_failed: AtomicU64::new(0),
    s5_go: AtomicU64::new(0),
    s6_go: AtomicU64::new(0),
    s7_go: AtomicU64::new(0),
    #[cfg(feature = "workapp-smp2")]
    workapp_go: AtomicU64::new(0),
};

/// Secondary's own stack (no guard page; ADR-102 limits).
#[repr(C, align(4096))]
struct Stack([u8; 16 * 1024]);
static mut SECONDARY_STACK: Stack = Stack([0; 16 * 1024]);

/// Written by the secondary's own sync handler: ESR, ELR, PSTATE.PAN at
/// entry, entry count, and a marker for any vector slot other than sync.
#[no_mangle]
static CTOS_CPU1_EXC: [AtomicU64; 6] = [
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(u64::MAX),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
];

global_asm!(
    r#"
    .section .text.boot, "ax"
    .global _secondary_entry
    // x0 = PSCI context_id = PA of BLOCK. MMU off, EL1, SPSel=1, no stack.
    _secondary_entry:
        // Step 4b (ADR-123): enable EL1/EL0 FP/SIMD (CPACR_EL1.FPEN = 0b11)
        // on secondary cores before any Rust code executes.
        mrs x9, cpacr_el1
        orr x9, x9, #(3 << 20)
        msr cpacr_el1, x9
        isb
        mrs x9, mpidr_el1
        movz x10, #0x0900, lsl #16      // PL011 DR (PA; MMU off)
        adr x11, 9f
    1:
        ldrb w12, [x11], #1
        cbz w12, 2f
        str w12, [x10]
        b 1b
    2:
        mov x13, #60
    3:
        lsr x12, x9, x13
        and x12, x12, #0xf
        cmp x12, #10
        b.lt 4f
        add x12, x12, #('a' - 10)
        b 5f
    4:
        add x12, x12, #'0'
    5:
        str w12, [x10]
        subs x13, x13, #4
        b.ge 3b
        mov w12, #'\r'
        str w12, [x10]
        mov w12, #'\n'
        str w12, [x10]
        str x9, [x0]
        dsb sy
        sev
        // ADR-102 S2: core 0's translation regime, then MMU on.
        ldr x1, [x0, #8]
        msr mair_el1, x1
        ldr x1, [x0, #16]
        msr tcr_el1, x1
        ldr x1, [x0, #24]
        msr ttbr0_el1, x1
        ldr x1, [x0, #32]
        msr ttbr1_el1, x1
        isb
        tlbi vmalle1
        dsb nsh
        isb
        ldr x2, [x0, #48]
        ldr x3, [x0, #56]
        ldr x4, [x0, #64]
        ldr x1, [x0, #40]
        msr sctlr_el1, x1
        isb
        mov sp, x2
        mov x0, x4
        br x3
    9:
        .asciz "smp: secondary up mpidr=0x"
        .balign 4
    .text

    // ADR-102: the secondary's own vector table (not core 0's). Only the
    // current-EL SPx sync slot is expected; every other slot records which
    // slot fired and parks the core (core 0 then reports a miss).
    .balign 2048
    .global ctos_cpu1_vectors
    ctos_cpu1_vectors:
    .irp slot, 0,1,2,3
        .balign 128
        mov x0, #\slot
        b ctos_cpu1_bad
    .endr
        .balign 128
        b ctos_cpu1_sync
    .irp slot, 5,6,7,8,9,10,11,12,13,14,15
        .balign 128
        mov x0, #\slot
        b ctos_cpu1_bad
    .endr
    ctos_cpu1_sync:
        stp x0, x1, [sp, #-16]!
        stp x2, x3, [sp, #-16]!
        adrp x0, CTOS_CPU1_EXC
        add x0, x0, :lo12:CTOS_CPU1_EXC
        mrs x1, esr_el1
        str x1, [x0]
        mrs x2, elr_el1
        str x2, [x0, #8]
        mrs x1, far_el1
        str x1, [x0, #40]
        mrs x1, pan
        lsr x1, x1, #22
        str x1, [x0, #16]
        ldr x1, [x0, #24]
        add x1, x1, #1
        str x1, [x0, #24]
        add x2, x2, #4
        msr elr_el1, x2
        dmb ish
        ldp x2, x3, [sp], #16
        ldp x0, x1, [sp], #16
        eret
    ctos_cpu1_bad:
        adrp x1, CTOS_CPU1_EXC
        add x1, x1, :lo12:CTOS_CPU1_EXC
        add x0, x0, #0x100
        str x0, [x1, #32]
        dmb ish
    10:
        wfe
        b 10b
    "#
);

extern "C" {
    fn _secondary_entry();
    static ctos_cpu1_vectors: u8;
}

fn mpidr() -> u64 {
    let v: u64;
    unsafe { asm!("mrs {v}, mpidr_el1", v = out(reg) v, options(nomem, nostack)) };
    v
}

fn psci_cpu_on(target: u64, entry_pa: u64, ctx: u64) -> i64 {
    let mut x0 = PSCI_CPU_ON_64;
    unsafe {
        asm!("hvc #0", inout("x0") x0, inout("x1") target => _,
             inout("x2") entry_pa => _, inout("x3") ctx => _,
             options(nostack));
    }
    x0 as i64
}

fn cntfrq() -> u64 {
    let f: u64;
    unsafe { asm!("mrs {f}, cntfrq_el0", f = out(reg) f, options(nomem, nostack)) };
    f
}

fn clean_inval(va: usize) {
    unsafe { asm!("dc civac, {x}", "dsb sy", x = in(reg) va, options(nostack)) };
}

macro_rules! sysreg {
    ($name:literal) => {{
        let v: u64;
        unsafe { asm!(concat!("mrs {v}, ", $name), v = out(reg) v, options(nomem, nostack)) };
        v
    }};
}

/// High VA of the secondary's own vector table.
fn cpu1_vbar() -> u64 {
    crate::paging::to_high_va(core::ptr::addr_of!(ctos_cpu1_vectors) as u64)
}

/// One console line under the `UART` lock (ADR-102 console lock).
pub(crate) fn line(args: core::fmt::Arguments) {
    let mut g = crate::uart::UART.lock();
    let _ = g.write_fmt(args);
    let _ = g.write_str("\n");
}

fn pstate_pan() -> u64 {
    (sysreg!("pan") >> 22) & 1
}

/// Secondary, MMU on, own stack, TTBR1 high alias. Never returns.
extern "C" fn cpu1_main(block: &'static Block) -> ! {
    let verdict = cpu1_checks();
    // Wait for core 0 so both cores print ticks at the same time.
    while block.go.load(Ordering::SeqCst) == 0 {
        core::hint::spin_loop();
    }
    for i in 0..TICKS {
        line(format_args!("smp: tick cpu1 {i}"));
        block.ticks.fetch_add(1, Ordering::SeqCst);
    }
    block.verdict.store(verdict, Ordering::SeqCst);
    unsafe { asm!("dsb ish", "sev", options(nostack)) };
    if verdict == V_OK {
        cpu1_xtlb(block);
        // ADR-104 (S4): wait for core 0, then enter the kernel's normal mode.
        while block.s4_go.load(Ordering::SeqCst) == 0 {
            core::hint::spin_loop();
        }
        cpu1_enter_kernel_mode(block);
    }
    loop {
        unsafe { asm!("wfe", options(nomem, nostack)) };
    }
}

fn cpu1_checks() -> u64 {
    let own_vbar = cpu1_vbar();
    #[cfg(not(feature = "smp2-neg-vbar"))]
    let want = own_vbar;
    // Negative: install core 0's table instead of our own.
    #[cfg(feature = "smp2-neg-vbar")]
    let want = crate::paging::to_high_va(crate::exception::vector_table_addr());
    unsafe { asm!("msr vbar_el1, {v}", "isb", v = in(reg) want, options(nostack)) };
    #[cfg(not(feature = "smp2-neg-span"))]
    {
        let v = sysreg!("sctlr_el1") & !SCTLR_SPAN;
        unsafe { asm!("msr sctlr_el1, {v}", "isb", v = in(reg) v, options(nostack)) };
    }
    #[cfg(not(feature = "smp2-neg-pan"))]
    unsafe {
        asm!("msr pan, #1", "isb", options(nostack));
    }
    let sctlr = sysreg!("sctlr_el1");
    let vbar = sysreg!("vbar_el1");
    let pan = pstate_pan();
    let span = (sctlr & SCTLR_SPAN) >> 23;
    let mmu = sctlr & SCTLR_M;
    let sp: u64;
    unsafe { asm!("mov {s}, sp", s = out(reg) sp, options(nomem, nostack)) };
    let stack_lo = core::ptr::addr_of!(SECONDARY_STACK) as u64;
    let own_sp = sp > stack_lo && sp <= stack_lo + 16 * 1024 && crate::paging::is_high_va(sp);
    let pc_high = crate::paging::pc_is_high();
    line(format_args!(
        "smp: cpu1 regs mmu={mmu} pan={pan} span={span} vbar={} sp={} pc={} mpidr={:#018x}",
        if vbar == own_vbar { "own" } else { "other" },
        if own_sp { "own" } else { "other" },
        if pc_high { "high" } else { "low" },
        mpidr()
    ));
    if mmu != 1 || !pc_high || !own_sp {
        line(format_args!("smp: cpu1 mmu missed"));
        return V_MMU;
    }
    if vbar != own_vbar {
        // Do not take an exception into core 0's vectors / stacks.
        line(format_args!("smp: cpu1 vbar mismatch"));
        return V_VBAR;
    }
    if pan != 1 {
        line(format_args!("smp: cpu1 pan lost (pstate pan=0)"));
        return V_PAN;
    }
    // Deliberate exception. Clear PAN first: with SPAN=0 the handler must
    // see PAN=1 (set on entry); ERET restores PAN=0, then we set it again.
    let brk_pc: u64;
    unsafe {
        asm!(
            "msr pan, #0",
            "adr {pc}, 1f",
            "1: brk #0x5102",
            "msr pan, #1",
            "isb",
            pc = out(reg) brk_pc,
            options(nostack),
        );
    }
    let esr = CTOS_CPU1_EXC[0].load(Ordering::SeqCst);
    let elr = CTOS_CPU1_EXC[1].load(Ordering::SeqCst);
    let hpan = CTOS_CPU1_EXC[2].load(Ordering::SeqCst);
    let n = CTOS_CPU1_EXC[3].load(Ordering::SeqCst);
    let pan_after = pstate_pan();
    if n != 1 || esr != BRK_ESR || elr != brk_pc {
        line(format_args!("smp: cpu1 exc missed n={n} esr={esr:#x}"));
        return V_EXC;
    }
    if hpan != 1 {
        line(format_args!("smp: cpu1 pan lost (handler pan={hpan} span={span})"));
        return if span != 0 { V_SPAN } else { V_PAN_HANDLER };
    }
    if span != 0 || pan_after != 1 {
        line(format_args!("smp: cpu1 pan lost (span={span} after={pan_after})"));
        return V_SPAN;
    }
    line(format_args!("smp: cpu1 exc brk handled esr={esr:#x} elr=brk handler-pan=1 vbar=own"));
    V_OK
}

// ---- ADR-103 (S3): cross-core TLB probe --------------------------------
//
// Core 0 maps a page in the shared kernel TTBR0 map window; core 1 reads it
// (its TLB now caches the translation); core 0 unmaps it with the
// Inner-Shareable TLBI (`paging::unmap_page`); core 1 reads again and must
// take a translation fault on its own vectors. The `local-tlbi-leak-probe`
// build keeps local-only TLBI, so core 1 may still read the old value.

const XTLB_MAGIC: u64 = 0x5854_4c42_5f53_3301; // "XTLB_S3" + 1
/// Phases (core 0 writes 1 and 3; core 1 writes 2 and 4).
const X_MAPPED: u64 = 1;
const X_READ1: u64 = 2;
const X_UNMAPPED: u64 = 3;
const X_DONE: u64 = 4;
/// Results core 1 publishes.
const XR_FAULT: u64 = 1;
const XR_LEAK: u64 = 2;
const XR_FIRST_READ_BAD: u64 = 3;
const XR_OTHER: u64 = 4;
/// Load value before the second read; a skipped faulting load leaves it.
const XTLB_SENTINEL: u64 = 0xdead_0000_0000_0003;

#[repr(C, align(4096))]
struct Page([u64; 512]);
static mut XTLB_PAGE: Page = Page([0; 512]);

fn wait_phase(block: &Block, want: u64, ticks: u64) -> bool {
    let t0 = crate::timer::cntpct();
    while crate::timer::cntpct().wrapping_sub(t0) < ticks {
        if block.xtlb_phase.load(Ordering::SeqCst) == want {
            return true;
        }
        core::hint::spin_loop();
    }
    false
}

fn cpu1_xtlb(block: &'static Block) {
    let freq = cntfrq().max(1);
    if !wait_phase(block, X_MAPPED, freq * 2) {
        return;
    }
    let va = block.xtlb_va.load(Ordering::SeqCst);
    let first = unsafe { core::ptr::read_volatile(va as *const u64) };
    let n0 = CTOS_CPU1_EXC[3].load(Ordering::SeqCst);
    block.xtlb_phase.store(X_READ1, Ordering::SeqCst);
    if !wait_phase(block, X_UNMAPPED, freq * 2) {
        return;
    }
    // Second read: one plain `ldr`; on a fault the handler skips it.
    let mut got: u64 = XTLB_SENTINEL;
    unsafe {
        asm!("ldr {v}, [{a}]", v = inout(reg) got, a = in(reg) va, options(nostack));
    }
    let n1 = CTOS_CPU1_EXC[3].load(Ordering::SeqCst);
    let esr = CTOS_CPU1_EXC[0].load(Ordering::SeqCst);
    let far = CTOS_CPU1_EXC[5].load(Ordering::SeqCst);
    let ec = esr >> 26;
    let dfsc = esr & 0x3f;
    let res = if first != XTLB_MAGIC {
        line(format_args!("smp: xtlb cpu1 first read bad"));
        XR_FIRST_READ_BAD
    } else if n1 == n0 + 1 && ec == 0x25 && (0x04..=0x07).contains(&dfsc) && far == va && got == XTLB_SENTINEL {
        line(format_args!("smp: xtlb cpu1 fault ec=0x25 dfsc=trans-l{} far=window own-vectors", dfsc - 4));
        XR_FAULT
    } else if n1 == n0 && got == XTLB_MAGIC {
        line(format_args!("smp: xtlb cpu1 read after unmap returned the old value"));
        XR_LEAK
    } else {
        line(format_args!("smp: xtlb cpu1 other n={} esr={esr:#x}", n1 - n0));
        XR_OTHER
    };
    block.xtlb_result.store(res, Ordering::SeqCst);
    block.xtlb_phase.store(X_DONE, Ordering::SeqCst);
}

/// Core 0 side. Prints `smp: xtlb unmap cpu0 → cpu1 fault` only when core 1
/// faulted; `smp: xtlb leak` when core 1 still read the unmapped page.
fn cpu0_xtlb(b: &Block) -> bool {
    let freq = cntfrq().max(1);
    let page_va = core::ptr::addr_of_mut!(XTLB_PAGE) as u64;
    unsafe { core::ptr::write_volatile(page_va as *mut u64, XTLB_MAGIC) };
    let pa = crate::paging::identity_pa(page_va);
    let mut va = 0;
    for i in (0..512u64).rev() {
        let cand = crate::paging::MAP_WINDOW + i * 4096;
        if crate::paging::map_page(cand, pa) {
            va = cand;
            break;
        }
    }
    if va == 0 {
        line(format_args!("smp: xtlb missed (no free window slot)"));
        return false;
    }
    b.xtlb_va.store(va, Ordering::SeqCst);
    b.xtlb_phase.store(X_MAPPED, Ordering::SeqCst);
    if !wait_phase(b, X_READ1, freq * 2) {
        line(format_args!("smp: xtlb missed (cpu1 did not read)"));
        return false;
    }
    let unmapped = crate::paging::unmap_page(va);
    b.xtlb_phase.store(X_UNMAPPED, Ordering::SeqCst);
    if !unmapped || !wait_phase(b, X_DONE, freq * 2) {
        line(format_args!("smp: xtlb missed (unmap={unmapped} or cpu1 timeout)"));
        return false;
    }
    match b.xtlb_result.load(Ordering::SeqCst) {
        XR_FAULT => {
            line(format_args!("smp: xtlb unmap cpu0 → cpu1 fault"));
            true
        }
        XR_LEAK => {
            line(format_args!("smp: xtlb leak"));
            false
        }
        r => {
            line(format_args!("smp: xtlb missed result={r}"));
            false
        }
    }
}

/// S1 + S2 probe on core 0. Prints the S1 lines, then waits for the
/// secondary's S2 verdict and prints `smp: ok cpu1 s2 …` or a miss line.
pub fn observe_probe() -> bool {
    let mut w = crate::uart::raw();
    let _ = writeln!(w, "smp: cpu0 mpidr={:#018x}", mpidr());
    let b = unsafe { &mut *core::ptr::addr_of_mut!(BLOCK) };
    b.mpidr.store(NOT_SEEN, Ordering::SeqCst);
    b.verdict.store(V_NONE, Ordering::SeqCst);
    b.ticks.store(0, Ordering::SeqCst);
    b.go.store(0, Ordering::SeqCst);
    b.mair = sysreg!("mair_el1");
    b.tcr = sysreg!("tcr_el1");
    b.ttbr0 = sysreg!("ttbr0_el1");
    b.ttbr1 = sysreg!("ttbr1_el1");
    // Core 0's SCTLR with SPAN back at its reset value: cpu1 clears it itself.
    b.sctlr = sysreg!("sctlr_el1") | SCTLR_SPAN;
    let stack_lo = core::ptr::addr_of!(SECONDARY_STACK) as u64;
    b.sp = crate::paging::to_high_va(stack_lo + 16 * 1024);
    b.entry = crate::paging::to_high_va(cpu1_main as *const () as usize as u64);
    let block_va = b as *const Block as u64;
    b.arg = crate::paging::to_high_va(block_va);
    unsafe { asm!("dsb sy", options(nostack)) };
    // The secondary reads the block MMU off (non-cacheable): push to PoC.
    let mut a = block_va as usize & !63;
    while a < block_va as usize + core::mem::size_of::<Block>() {
        clean_inval(a);
        a += 64;
    }
    let flag_va = block_va as usize;
    let entry_pa = crate::paging::identity_pa(_secondary_entry as *const () as usize as u64);
    let block_pa = crate::paging::identity_pa(block_va);
    let rc = psci_cpu_on(TARGET_MPIDR, entry_pa, block_pa);
    // Do not print while the secondary may be writing its raw MMU-off line.
    let freq = cntfrq().max(1);
    let t0 = crate::timer::cntpct();
    let mut seen = NOT_SEEN;
    while crate::timer::cntpct().wrapping_sub(t0) < freq / 2 {
        clean_inval(flag_va);
        seen = unsafe { core::ptr::read_volatile(flag_va as *const u64) };
        if seen != NOT_SEEN {
            break;
        }
        core::hint::spin_loop();
    }
    let t1 = crate::timer::cntpct();
    while crate::timer::cntpct().wrapping_sub(t1) < freq / 20 {
        core::hint::spin_loop();
    }
    // From here both cores may print: console lock only.
    line(format_args!("smp: cpu_on target={TARGET_MPIDR:#x} rc={rc}"));
    if rc != 0 || seen & 0xff_00ff_ffff != TARGET_MPIDR {
        line(format_args!("smp: cpu1 missed seen={seen:#x}"));
        return false;
    }
    line(format_args!("smp: ok cpu1 mpidr={seen:#018x} up"));
    b.go.store(1, Ordering::SeqCst);
    for i in 0..TICKS {
        line(format_args!("smp: tick cpu0 {i}"));
    }
    let t2 = crate::timer::cntpct();
    let mut v = V_NONE;
    while crate::timer::cntpct().wrapping_sub(t2) < freq * 2 {
        v = b.verdict.load(Ordering::SeqCst);
        if v != V_NONE {
            break;
        }
        core::hint::spin_loop();
    }
    let bad = CTOS_CPU1_EXC[4].load(Ordering::SeqCst);
    let ticks = b.ticks.load(Ordering::SeqCst);
    // Core 0 re-checks what the secondary's handler recorded.
    let esr = CTOS_CPU1_EXC[0].load(Ordering::SeqCst);
    let n = CTOS_CPU1_EXC[3].load(Ordering::SeqCst);
    if v == V_OK && bad == 0 && ticks == TICKS && esr == BRK_ESR && n == 1 {
        line(format_args!("smp: ok cpu1 s2 mmu-on pan=1 span=0 vbar=own exc=handled console=locked"));
        cpu0_xtlb(b)
    } else {
        line(format_args!("smp: cpu1 s2 missed verdict={v} bad={bad:#x} ticks={ticks}"));
        false
    }
}

// ---- ADR-104 (S4): core 1 in the kernel's normal mode -------------------
//
// After S3, core 1 installs PerCpu[1] in TPIDR_EL1, takes core 0's
// SCTLR.SPAN, the **kernel** vector table, its own SP_EL1 exception stack
// and its own SP_EL0 thread stack (SPSel = 0, EL1t like core 0's kernel
// threads), and runs the EL0 isolation probes there, one at a time, while
// core 0 waits. Then the ASID-generation probes run on both cores.

/// Core 1's thread stack (SP_EL0), exception stack (SP_EL1) and fatal
/// stack (ADR-105), each with a 4 KiB guard page below it. The guard pages
/// are unmapped at boot with the linker-stack guards (identity), before the
/// TTBR1 RAM clone, so the high alias has the same holes.
#[repr(C, align(4096))]
struct Guarded<const N: usize> {
    guard: [u8; 4096],
    stack: [u8; N],
}
const THREAD_SZ: usize = 64 * 1024;
const EXC_SZ: usize = 16 * 1024;
const FATAL_SZ: usize = 8 * 1024;
static mut CPU1_THREAD_STACK: Guarded<THREAD_SZ> = Guarded { guard: [0; 4096], stack: [0; THREAD_SZ] };
static mut CPU1_EXC_STACK: Guarded<EXC_SZ> = Guarded { guard: [0; 4096], stack: [0; EXC_SZ] };
static mut CPU1_FATAL_STACK: Guarded<FATAL_SZ> = Guarded { guard: [0; 4096], stack: [0; FATAL_SZ] };

fn high(p: u64) -> u64 {
    crate::paging::to_high_va(crate::paging::identity_pa(p))
}

fn guard_va<const N: usize>(g: *const Guarded<N>) -> u64 {
    g as u64
}

/// Identity VAs of core 1's three guard pages (boot-time unmap).
pub fn cpu1_stack_guards() -> [u64; 3] {
    [
        crate::paging::identity_pa(guard_va(core::ptr::addr_of!(CPU1_THREAD_STACK))),
        crate::paging::identity_pa(guard_va(core::ptr::addr_of!(CPU1_EXC_STACK))),
        crate::paging::identity_pa(guard_va(core::ptr::addr_of!(CPU1_FATAL_STACK))),
    ]
}

fn cpu1_thread_range() -> (u64, u64) {
    let lo = high(core::ptr::addr_of!(CPU1_THREAD_STACK) as u64) + 4096;
    (lo, lo + THREAD_SZ as u64)
}

fn cpu1_exc_top() -> u64 {
    high(core::ptr::addr_of!(CPU1_EXC_STACK) as u64) + 4096 + EXC_SZ as u64
}

fn cpu1_fatal_range() -> (u64, u64) {
    let lo = high(core::ptr::addr_of!(CPU1_FATAL_STACK) as u64) + 4096;
    (lo, lo + FATAL_SZ as u64)
}

/// `sp` lies in core 1's own fatal stack (ADR-105).
pub fn on_cpu1_fatal_stack(sp: u64) -> bool {
    let (lo, hi) = cpu1_fatal_range();
    sp > lo && sp <= hi
}

static CPU1_FATAL_SEEN: AtomicU64 = AtomicU64::new(0);

/// Core 1's fatal handler ran (1 = on its own stack, 2 = another stack).
pub fn note_cpu1_fatal(own: bool) {
    CPU1_FATAL_SEEN.store(if own { 1 } else { 2 }, Ordering::SeqCst);
}

fn kernel_vbar() -> u64 {
    crate::paging::to_high_va(crate::exception::vector_table_addr())
}

fn cpu1_enter_kernel_mode(block: &'static Block) -> ! {
    let kttbr0 = block.s4_kttbr0.load(Ordering::SeqCst);
    // ADR-105: core 1's own fatal stack, used by `fatal_enter` via PerCpu.
    crate::percpu::set_fatal_top(1, cpu1_fatal_range().1);
    let _ = crate::percpu::install(1, kttbr0);
    let span = block.s4_span.load(Ordering::SeqCst) & SCTLR_SPAN;
    let sctlr = (sysreg!("sctlr_el1") & !SCTLR_SPAN) | span;
    let (_, thr_top) = cpu1_thread_range();
    let exc_top = cpu1_exc_top();
    let vbar = kernel_vbar();
    let entry = cpu1_kernel_main as *const () as usize as u64;
    let arg = block as *const Block as u64;
    unsafe {
        asm!(
            "msr sctlr_el1, {sctlr}",
            "isb",
            "msr vbar_el1, {v}",
            "isb",
            // SPSel is 1 here: `sp` is SP_EL1. Own exception stack, then the
            // thread stack in SP_EL0, then run on SP_EL0 (EL1t).
            "msr sp_el0, {t}",
            "mov sp, {e}",
            "msr spsel, #0",
            "isb",
            "br {f}",
            sctlr = in(reg) sctlr,
            v = in(reg) vbar,
            t = in(reg) thr_top,
            e = in(reg) exc_top,
            f = in(reg) entry,
            in("x0") arg,
            options(noreturn),
        );
    }
}

const S4_PROBES: u64 = 13;

/// Core 1 kernel-mode main (EL1t, own stacks, kernel vectors).
extern "C" fn cpu1_kernel_main(block: &'static Block) -> ! {
    let tp = crate::percpu::this().map(|b| b as *const _ as u64).unwrap_or(0);
    let id = crate::percpu::id();
    let vbar_ok = sysreg!("vbar_el1") == kernel_vbar();
    let spsel = sysreg!("spsel") & 1;
    let sp: u64;
    unsafe { asm!("mov {s}, sp", s = out(reg) sp, options(nomem, nostack)) };
    let (lo, hi) = cpu1_thread_range();
    let own_sp = sp > lo && sp <= hi;
    let span = (sysreg!("sctlr_el1") & SCTLR_SPAN) >> 23;
    let pan = pstate_pan();
    let mode_ok = tp != 0 && id == 1 && vbar_ok && spsel == 0 && own_sp && pan == 1;
    line(format_args!(
        "smp: cpu1 kernel-mode tpidr={} vbar={} spsel={spsel} sp={} pan={pan} span={span} cpu={id}",
        if tp != 0 && id == 1 { "percpu1" } else { "missing" },
        if vbar_ok { "kernel" } else { "other" },
        if own_sp { "own-thread" } else { "other" },
    ));
    let mut failed = 0u64;
    if mode_ok {
        // Core 1's own (banked) GIC CPU interface, timer PPI and CNTP, as
        // the single-core boot has before its probes. DAIF stays masked at
        // EL1; the EL0 probes that enter with IRQ/FIQ clear take core 1's
        // timer through the lower-EL trampolines.
        crate::gic::init_this_cpu();
        crate::timer::init();
        failed = cpu1_run_probes(block);
        // ADR-110 (N1): cpu1 standing-EL0 SError arm point (opt-in build).
        #[cfg(feature = "smp2-serror-probe")]
        let _ = crate::el0::cpu1_serror_probe();
        crate::timer::stop();
    }
    block.s4_failed.store(if mode_ok { failed } else { u64::MAX }, Ordering::SeqCst);
    block.s4_phase.store(P_PROBES_DONE, Ordering::SeqCst);
    if mode_ok {
        cpu1_asidgen(block);
        // ADR-105 (S5): wait for core 0, then run concurrent EL0.
        while block.s5_go.load(Ordering::SeqCst) == 0 {
            core::hint::spin_loop();
        }
        cpu1_s5_entry();
        // ADR-116 (S6): wait for core 0 to either run S6 (1) or skip straight
        // to the S5 fatal-stack check (2).
        let mode = loop {
            let v = block.s6_go.load(Ordering::SeqCst);
            if v != 0 {
                break v;
            }
            core::hint::spin_loop();
        };
        if mode == 1 {
            cpu1_s6();
        }
        // ADR-117 (S7): wait for core 0 to either run S7 (1) or skip straight
        // to the S5 fatal-stack check (2).
        let mode7 = loop {
            let v = block.s7_go.load(Ordering::SeqCst);
            if v != 0 {
                break v;
            }
            core::hint::spin_loop();
        };
        if mode7 == 1 {
            cpu1_s7();
        }
        #[cfg(feature = "workapp-smp2")]
        {
            let mode_wa = loop {
                let v = block.workapp_go.load(Ordering::SeqCst);
                if v != 0 { break v; }
                core::hint::spin_loop();
            };
            if mode_wa == 1 { cpu1_workapp_smp2(); }
        }
        // ADR-105: prove the nested BRK lands on this core's own fatal stack.
        // Noreturn on core 1; core 0 waits on CPU1_FATAL_SEEN.
        crate::exception::trigger_fatal_nested();
    }
    loop {
        unsafe { asm!("wfe", options(nomem, nostack)) };
    }
}

fn tag(block: &Block, name: &str, ok: bool) -> u64 {
    block.s4_probes.fetch_add(1, Ordering::SeqCst);
    line(format_args!(
        "smp: cpu1 probe {name} {} cpu={}",
        if ok { "ok" } else { "missed" },
        crate::percpu::id()
    ));
    if ok { 0 } else { 1 }
}

/// The single-core boot's EL0 isolation probes, in the same order, on core 1.
/// Returns the number that missed. The standing task (needs the GIC timer)
/// and the non-isolation samples are not part of S4.
fn cpu1_run_probes(b: &Block) -> u64 {
    let mut f = 0;
    f += tag(b, "el0", crate::el0::observe_probe());
    f += tag(b, "svc", crate::syscall::observe_probe());
    f += tag(b, "sys-ptr", crate::syscall::observe_sys_ptr_probe());
    f += tag(b, "libctos", crate::libctos::observe_probe());
    f += tag(b, "loader", crate::loader::observe_probe());
    let pan_after = crate::pan::observe_after_el0();
    f += tag(b, "pan-held", crate::pan::observe_held(pan_after));
    f += tag(b, "asid", crate::asid::observe_probe());
    f += tag(b, "t2t", crate::t2t::observe_probe());
    f += tag(b, "xo", crate::xo::observe_probe());
    f += tag(b, "ttbr1", crate::ttbr1::observe_probe());
    f += tag(b, "ident", crate::teardown::observe_probe());
    f += tag(b, "el0-reach", crate::reach::observe_probe());
    f += tag(b, "pan", crate::pan::pan_probe_ready());
    f
}

// ASID-generation probes. Phases: core 1 writes even, core 0 writes odd.
const P_PROBES_DONE: u64 = 2;
const P_ALLOC_GO: u64 = 3;
const P_ALLOC_DONE: u64 = 4;
const P_MAPPED: u64 = 5;
const P_READ1: u64 = 6;
const P_REISSUED: u64 = 7;
const P_DONE: u64 = 8;

/// Each core allocates this many; 2 × 150 > 253 forces at least one rollover.
const ALLOC_N: usize = 150;
static CPU1_ALLOCS: [AtomicU64; ALLOC_N] = [const { AtomicU64::new(0) }; ALLOC_N];

const ASIDGEN_MAGIC: u64 = 0x4153_4944_4745_4e04; // "ASIDGEN" + 4
const ASIDGEN_SENTINEL: u64 = 0xdead_0000_0000_0004;
const AR_FAULT: u64 = 1;
const AR_LEAK: u64 = 2;
const AR_FIRST_READ_BAD: u64 = 3;
const AR_OTHER: u64 = 4;

fn wait_s4(b: &Block, want: u64, ticks: u64) -> bool {
    let t0 = crate::timer::cntpct();
    while crate::timer::cntpct().wrapping_sub(t0) < ticks {
        if b.s4_phase.load(Ordering::SeqCst) == want {
            return true;
        }
        core::hint::spin_loop();
    }
    false
}

fn enc(s: crate::asidgen::Slot) -> u64 {
    (s.gen << 8) | s.asid
}

fn cpu1_asidgen(b: &'static Block) {
    let freq = cntfrq().max(1);
    // (1) Concurrent allocation from both cores.
    if !wait_s4(b, P_ALLOC_GO, freq * 4) {
        return;
    }
    for slot in CPU1_ALLOCS.iter() {
        slot.store(enc(crate::asidgen::alloc()), Ordering::SeqCst);
    }
    b.s4_phase.store(P_ALLOC_DONE, Ordering::SeqCst);
    // (2) Reissue after rollover. Task T1 on core 1 reads the nG page.
    if !wait_s4(b, P_MAPPED, freq * 4) {
        return;
    }
    let va = b.s4_va.load(Ordering::SeqCst);
    let kttbr0 = crate::paging::kernel_ttbr0();
    let mut t1 = crate::asidgen::Slot::NONE;
    let asid = crate::asidgen::switch_to(&mut t1);
    crate::paging::switch_ttbr0_no_tlbi(kttbr0 | (asid << 48));
    let first = unsafe { core::ptr::read_volatile(va as *const u64) };
    // T1 exits. Core 1 stays on that TTBR0 value (lazy; TCG flushes its
    // TLB on any ASID change, which would hide the stale entry).
    crate::asidgen::release_cpu();
    b.s4_asid.store(asid, Ordering::SeqCst);
    b.s4_gen.store(t1.gen, Ordering::SeqCst);
    b.s4_phase.store(P_READ1, Ordering::SeqCst);
    if !wait_s4(b, P_REISSUED, freq * 4) {
        crate::paging::switch_ttbr0_no_tlbi(kttbr0);
        return;
    }
    // Task T2 got the same ASID in a later generation (allocated by core 0).
    let g2 = b.s4_gen.load(Ordering::SeqCst);
    let mut t2 = crate::asidgen::Slot { gen: g2, asid };
    let a2 = crate::asidgen::switch_to(&mut t2);
    crate::paging::switch_ttbr0_no_tlbi(kttbr0 | (a2 << 48));
    crate::exception::arm_dabort_va(va);
    let mut got = ASIDGEN_SENTINEL;
    unsafe {
        asm!("ldr {v}, [{a}]", v = inout(reg) got, a = in(reg) va, options(nostack));
    }
    let caught = crate::exception::dabort_va_caught();
    crate::asidgen::release_cpu();
    crate::paging::switch_ttbr0_no_tlbi(kttbr0);
    let seen = crate::percpu::this().map(|p| p.asid_gen_seen.load(Ordering::SeqCst)).unwrap_or(0);
    let ec = (caught >> 26) & 0x3f;
    let dfsc = caught & 0x3f;
    let res = if first != ASIDGEN_MAGIC {
        line(format_args!("smp: asidgen cpu1 first read bad"));
        AR_FIRST_READ_BAD
    } else if a2 != asid || t2.gen != g2 {
        line(format_args!("smp: asidgen cpu1 slot changed"));
        AR_OTHER
    } else if caught != 0 && ec == 0x25 && (0x04..=0x07).contains(&dfsc) && got == ASIDGEN_SENTINEL {
        line(format_args!(
            "smp: asidgen cpu1 fault ec=0x25 dfsc=trans-l{} gen-seen={seen} cpu=1",
            dfsc - 4
        ));
        AR_FAULT
    } else if caught == 0 && got == ASIDGEN_MAGIC {
        line(format_args!("smp: asidgen cpu1 read the retired page under the reissued asid cpu=1"));
        AR_LEAK
    } else {
        line(format_args!("smp: asidgen cpu1 other caught={caught:#x}"));
        AR_OTHER
    };
    b.s4_result.store(res, Ordering::SeqCst);
    b.s4_phase.store(P_DONE, Ordering::SeqCst);
}

fn cpu0_alloc_test(b: &Block) -> bool {
    let freq = cntfrq().max(1);
    let r0 = crate::asidgen::rollovers();
    let mut mine = [0u64; ALLOC_N];
    b.s4_phase.store(P_ALLOC_GO, Ordering::SeqCst);
    for m in mine.iter_mut() {
        *m = enc(crate::asidgen::alloc());
    }
    if !wait_s4(b, P_ALLOC_DONE, freq * 4) {
        line(format_args!("smp: asidgen alloc missed (cpu1 timeout)"));
        return false;
    }
    let mut all = [0u64; 2 * ALLOC_N];
    all[..ALLOC_N].copy_from_slice(&mine);
    for (i, s) in CPU1_ALLOCS.iter().enumerate() {
        all[ALLOC_N + i] = s.load(Ordering::SeqCst);
    }
    let range_ok = all
        .iter()
        .all(|&e| (crate::asidgen::FIRST..=crate::asidgen::LAST).contains(&(e & 0xff)) && e >> 8 != 0);
    all.sort_unstable();
    let unique = all.windows(2).all(|w| w[0] != w[1]);
    let gens = 1 + all.windows(2).filter(|w| w[0] >> 8 != w[1] >> 8).count();
    let rolled = crate::asidgen::rollovers() - r0;
    let ok = range_ok && unique && rolled >= 1 && gens >= 2;
    line(format_args!(
        "smp: asidgen alloc cpu0+cpu1 n={} {} range={} gens={gens} rollovers={rolled}",
        2 * ALLOC_N,
        if unique { "unique" } else { "duplicate" },
        if range_ok { "3..=255" } else { "bad" },
    ));
    ok
}

fn cpu0_reissue(b: &Block) -> bool {
    let freq = cntfrq().max(1);
    let Some(pa) = crate::frame::alloc() else {
        line(format_args!("smp: asidgen missed (no frame)"));
        return false;
    };
    let cpu = crate::paging::frame_cpu_va(pa);
    unsafe { core::ptr::write_volatile(cpu as *mut u64, ASIDGEN_MAGIC) };
    unsafe { asm!("dc civac, {x}", "dsb ish", x = in(reg) cpu, options(nostack)) };
    let mut va = 0;
    for i in (0..512u64).rev() {
        let cand = crate::paging::MAP_WINDOW + i * 4096;
        if crate::paging::map_page_ng(cand, pa) {
            va = cand;
            break;
        }
    }
    if va == 0 {
        crate::frame::free(pa);
        line(format_args!("smp: asidgen missed (no free window slot)"));
        return false;
    }
    b.s4_va.store(va, Ordering::SeqCst);
    b.s4_phase.store(P_MAPPED, Ordering::SeqCst);
    if !wait_s4(b, P_READ1, freq * 4) {
        line(format_args!("smp: asidgen missed (cpu1 did not read)"));
        return false;
    }
    let asid = b.s4_asid.load(Ordering::SeqCst);
    let g1 = b.s4_gen.load(Ordering::SeqCst);
    // T1 is retired: tear its mapping down with no TLBI (the generation rule
    // defers that to the rollover flush), then allocate until the same ASID
    // is issued again in a later generation.
    let cleared = crate::paging::clear_window_no_tlbi(va);
    let mut t2 = crate::asidgen::Slot::NONE;
    let mut tries = 0u64;
    while tries < 4 * crate::asidgen::PER_GEN {
        let s = crate::asidgen::alloc();
        tries += 1;
        if s.gen > g1 && s.asid == asid {
            t2 = s;
            break;
        }
    }
    if !cleared || t2.gen == 0 {
        line(format_args!("smp: asidgen missed (cleared={cleared} reissued={})", t2.gen != 0));
        return false;
    }
    line(format_args!(
        "smp: asidgen rollover gen {g1}->{} asid {asid} reissued (flush={})",
        t2.gen,
        if cfg!(feature = "asid-rollover-local-probe") { "local" } else { "vmalle1is" }
    ));
    b.s4_gen.store(t2.gen, Ordering::SeqCst);
    b.s4_phase.store(P_REISSUED, Ordering::SeqCst);
    let done = wait_s4(b, P_DONE, freq * 4);
    crate::paging::invalidate_va(va);
    crate::frame::free(pa);
    if !done {
        line(format_args!("smp: asidgen missed (cpu1 timeout)"));
        return false;
    }
    match b.s4_result.load(Ordering::SeqCst) {
        AR_FAULT => {
            line(format_args!("smp: asidgen reissue cpu0 rollover → cpu1 fault"));
            true
        }
        AR_LEAK => {
            line(format_args!("smp: asidgen leak"));
            false
        }
        r => {
            line(format_args!("smp: asidgen missed result={r}"));
            false
        }
    }
}

/// ADR-104 (S4) on core 0, after S1–S3 passed and core 0 ran the driver /
/// FAT / scheduler / GIC distributor init (no timer on core 0). Prints `smp: ok cpu1 s4 …` only
/// when core 1 entered kernel mode, every probe passed on core 1, the
/// concurrent allocation was unique and the reissue probe faulted on core 1.
pub fn observe_s4() -> bool {
    let b = unsafe { &*core::ptr::addr_of!(BLOCK) };
    let freq = cntfrq().max(1);
    b.s4_kttbr0.store(crate::paging::kernel_ttbr0(), Ordering::SeqCst);
    b.s4_span.store(sysreg!("sctlr_el1") & SCTLR_SPAN, Ordering::SeqCst);
    b.s4_phase.store(0, Ordering::SeqCst);
    line(format_args!("smp: s4 go cpu1"));
    b.s4_go.store(1, Ordering::SeqCst);
    unsafe { asm!("dsb ish", "sev", options(nostack)) };
    // Core 1 runs the probes; core 0 only waits (no output, no EL0).
    if !wait_s4(b, P_PROBES_DONE, freq * 60) {
        line(format_args!("smp: s4 missed (cpu1 probes timeout)"));
        return false;
    }
    let failed = b.s4_failed.load(Ordering::SeqCst);
    let n = b.s4_probes.load(Ordering::SeqCst);
    let probes_ok = failed == 0 && n == S4_PROBES;
    if probes_ok {
        line(format_args!("smp: cpu1 probes ok n={n} cpu=1"));
    } else {
        line(format_args!("smp: cpu1 probes missed failed={failed} n={n}"));
        if failed == u64::MAX {
            return false;
        }
    }
    let alloc_ok = cpu0_alloc_test(b);
    let reissue_ok = cpu0_reissue(b);
    let ok = probes_ok && alloc_ok && reissue_ok;
    if ok {
        line(format_args!(
            "smp: ok cpu1 s4 percpu=tpidr el0=cpu1 probes={n} asidgen=unique,rollover-is"
        ));
    } else {
        line(format_args!(
            "smp: s4 missed probes={probes_ok} alloc={alloc_ok} reissue={reissue_ok}"
        ));
    }
    ok
}


// ---- ADR-105 (S5): concurrent EL0 on both cores -----------------------
//
// Two tasks, each with its own TaskSpace (allocator ASID + private tables)
// and its own EL0 text / data / stack. Both cores pick tasks from the
// shared run queue and drive EL0 concurrently. Mid-run core 0 forces an
// ASID rollover while core 1 is still running; the reserved-running-ASID
// rule keeps core 1's ASID. A reach / t2t / xo check runs against both
// spaces. Negative build `asid-reserve-drop-probe` drops the reserved
// rule and must report that core 1's ASID was reissued while it ran.

const S5_MAGIC_A: u64 = 0x4153_5f53_3500_0001;
const S5_MAGIC_B: u64 = 0x4153_5f53_3500_0002;
const SVC_EXIT_A64: u32 = 0xD4000001 | (16 << 5);
#[allow(dead_code)] const MOVZ_X0: u32 = 0xD2800000;
#[allow(dead_code)] const MOVK_X0_16: u32 = 0xF2A00000;
#[allow(dead_code)] const LDR_X1_PC16: u32 = 0x58000081; // LDR X1, [PC, #16]
const STR_X1_X0: u32 = 0xF9000001;
const LDR_X2_X0: u32 = 0xF9400002;
#[allow(dead_code)] const BRK0: u32 = 0xD4200000;
const LDR_X0_X1: u32 = 0xF9400020; // LDR X0, [X1]
#[allow(dead_code)] const MOVZ_X1: u32 = 0xD2800001;
#[allow(dead_code)] const MOVK_X1_16: u32 = 0xF2A00001;

#[repr(C, align(4096))]
struct TaskPage([u8; 4096]);

#[allow(dead_code)]
struct S5Task {
    id: usize,
    space: crate::paging::TaskSpace,
    slot: crate::asidgen::Slot,
    text: u64,
    data: u64,
    stack: u64,
    magic: u64,
}

static mut S5_TEXT: [TaskPage; 2] = [TaskPage([0; 4096]), TaskPage([0; 4096])];
static mut S5_DATA: [TaskPage; 2] = [TaskPage([0; 4096]), TaskPage([0; 4096])];
static mut S5_STACK: [TaskPage; 2] = [TaskPage([0; 4096]), TaskPage([0; 4096])];
static mut S5_TASKS: [Option<S5Task>; 2] = [None, None];

static S5_READY: AtomicU64 = AtomicU64::new(0);
static S5_CPU0_RUNS: AtomicU64 = AtomicU64::new(0);
static S5_CPU1_RUNS: AtomicU64 = AtomicU64::new(0);
static S5_CPU1_ASID: AtomicU64 = AtomicU64::new(0);
static S5_CPU1_GEN: AtomicU64 = AtomicU64::new(0);
static S5_CPU1_HOLD: AtomicU64 = AtomicU64::new(0);
static S5_ROLLOVER_DONE: AtomicU64 = AtomicU64::new(0);
static S5_REISSUED: AtomicU64 = AtomicU64::new(0);
static S5_RESULT: AtomicU64 = AtomicU64::new(0);

fn write_u32(pa: u64, i: usize, v: u32) {
    let va = crate::paging::frame_cpu_va(pa) + (i * 4) as u64;
    unsafe { core::ptr::write_volatile(va as *mut u32, v) };
}

fn sync_icache_pa(pa: u64) {
    let va = crate::paging::frame_cpu_va(pa);
    unsafe {
        asm!(
            "dc cvau, {x}", "dsb ish", "ic ivau, {x}", "dsb ish", "isb",
            x = in(reg) va, options(nostack),
        );
    }
}

/// EL0 program: materialise `magic` in X1 via MOVZ/MOVK (no literal pool —
/// the text page is execute-only), store it at DATA, reload, then `SVC #16`.
fn fill_text(pa: u64, magic: u64) {
    let dva = crate::paging::TASK_DATA_VA;
    let movz = |rd: u32, imm: u32, hw: u32| 0xD2800000 | (hw << 21) | (imm << 5) | rd;
    let movk = |rd: u32, imm: u32, hw: u32| 0xF2800000 | (hw << 21) | (imm << 5) | rd;
    write_u32(pa, 0, movz(0, (dva as u32) & 0xffff, 0));
    write_u32(pa, 1, movk(0, ((dva >> 16) as u32) & 0xffff, 1));
    write_u32(pa, 2, movz(1, (magic as u32) & 0xffff, 0));
    write_u32(pa, 3, movk(1, ((magic >> 16) as u32) & 0xffff, 1));
    write_u32(pa, 4, movk(1, ((magic >> 32) as u32) & 0xffff, 2));
    write_u32(pa, 5, movk(1, ((magic >> 48) as u32) & 0xffff, 3));
    write_u32(pa, 6, STR_X1_X0);
    write_u32(pa, 7, LDR_X2_X0);
    write_u32(pa, 8, SVC_EXIT_A64);
    sync_icache_pa(pa);
}

fn make_task(i: usize, magic: u64) -> Option<S5Task> {
    let space = crate::paging::task_space_new()?;
    let text = crate::paging::identity_pa(unsafe { core::ptr::addr_of!(S5_TEXT[i]) as u64 });
    let data = crate::paging::identity_pa(unsafe { core::ptr::addr_of!(S5_DATA[i]) as u64 });
    let stack = crate::paging::identity_pa(unsafe { core::ptr::addr_of!(S5_STACK[i]) as u64 });
    fill_text(text, magic);
    unsafe {
        core::ptr::write_bytes(crate::paging::frame_cpu_va(data) as *mut u8, 0, 4096);
        core::ptr::write_bytes(crate::paging::frame_cpu_va(stack) as *mut u8, 0, 4096);
    }
    let leaf = if cfg!(feature = "xo-leak-probe") {
        crate::paging::TaskLeaf::Rx
    } else {
        crate::paging::TaskLeaf::Xo
    };
    if !crate::paging::task_space_map(&space, 0, text, leaf)
        || !crate::paging::task_space_map(&space, 1, data, crate::paging::TaskLeaf::Rw)
        || !crate::paging::task_space_map(&space, 2, stack, crate::paging::TaskLeaf::Rw)
    {
        crate::paging::task_space_free(&space);
        return None;
    }
    let id = match crate::runq::spawn() {
        Some(id) => id,
        None => {
            crate::paging::task_space_free(&space);
            return None;
        }
    };
    let slot = crate::asidgen::alloc();
    Some(S5Task { id, space, slot, text, data, stack, magic })
}

fn s5_run_once(t: &mut S5Task) -> bool {
    let asid = crate::asidgen::switch_to(&mut t.slot);
    let ttbr = crate::paging::task_ttbr0(&t.space, asid);
    crate::el0::install_task(
        crate::paging::TASK_TEXT_VA,
        crate::paging::TASK_STACK_VA + 4096,
        ttbr,
    );
    if !crate::el0::is_active() {
        crate::asidgen::release_cpu();
        return false;
    }
    unsafe {
        crate::exception::eret_to_el0_masked_ttbr(
            crate::paging::TASK_TEXT_VA,
            0,
            crate::paging::TASK_STACK_VA + 4096,
            ttbr,
        );
    }
    let exited = !crate::el0::is_active();
    let got = unsafe { core::ptr::read_volatile(crate::paging::frame_cpu_va(t.data) as *const u64) };
    crate::asidgen::release_cpu();
    crate::paging::switch_ttbr0_no_tlbi(crate::paging::kernel_ttbr0());
    exited && got == t.magic
}

fn s5_check_spaces(a: &S5Task, b: &S5Task) -> bool {
    let mut ra = [crate::paging::TaskReach::default(); 8];
    let mut rb = [crate::paging::TaskReach::default(); 8];
    let na = crate::paging::task_space_walk(&a.space, &mut ra);
    let nb = crate::paging::task_space_walk(&b.space, &mut rb);
    let want_xo = !cfg!(feature = "xo-leak-probe");
    let mut ok = true;
    for (n, r, name) in [(na, &ra[..], "a"), (nb, &rb[..], "b")] {
        if n != 3 {
            line(format_args!("smp: s5 reach {name} pages={n} (want 3)"));
            ok = false;
            continue;
        }
        let text = r.iter().find(|p| p.va == crate::paging::TASK_TEXT_VA);
        let data = r.iter().find(|p| p.va == crate::paging::TASK_DATA_VA);
        let stack = r.iter().find(|p| p.va == crate::paging::TASK_STACK_VA);
        match (text, data, stack) {
            (Some(t), Some(d), Some(s)) => {
                let xo_ok = if want_xo { t.x && !t.r && !t.w } else { t.x && t.r };
                if !(xo_ok && d.r && d.w && !d.x && s.r && s.w && !s.x) {
                    line(format_args!(
                        "smp: s5 reach {name} bad text=r{}w{}x{} data=r{}w{}x{}",
                        t.r as u8, t.w as u8, t.x as u8, d.r as u8, d.w as u8, d.x as u8
                    ));
                    ok = false;
                }
            }
            _ => {
                line(format_args!("smp: s5 reach {name} missing leaf"));
                ok = false;
            }
        }
    }
    if rb[..nb.min(8)].iter().any(|p| p.pa == a.data) || ra[..na.min(8)].iter().any(|p| p.pa == b.data)
    {
        line(format_args!("smp: s5 t2t shared frame"));
        ok = false;
    }
    ok
}

/// Core 1's three guard pages are unmapped (identity) and their high
/// aliases are unmapped too (the TTBR1 RAM clone ran after the punch).
fn s5_check_guards() -> bool {
    let mut ok = true;
    for (i, g) in cpu1_stack_guards().into_iter().enumerate() {
        let name = ["thread", "exc", "fatal"][i];
        let id_mapped = crate::paging::is_mapped(g);
        let hi = crate::paging::to_high_va(g);
        let hi_mapped = crate::paging::high_mapped(hi);
        if id_mapped || hi_mapped {
            line(format_args!("smp: s5 guard {name} still mapped id={id_mapped} high={hi_mapped}"));
            ok = false;
        }
    }
    if ok {
        line(format_args!("smp: s5 guards unmapped thread,exc,fatal cpu=1"));
    }
    ok
}

/// Live xo: EL0 load of this task's own text must fault (unless leak).
fn s5_xo_live(t: &mut S5Task) -> bool {
    let Some(pa) = crate::frame::alloc() else {
        return false;
    };
    let text_va = crate::paging::TASK_TEXT_VA;
    write_u32(pa, 0, MOVZ_X1 | ((text_va as u32 & 0xffff) << 5));
    write_u32(pa, 1, MOVK_X1_16 | (((text_va >> 16) as u32 & 0xffff) << 5));
    write_u32(pa, 2, LDR_X0_X1);
    write_u32(pa, 3, SVC_EXIT_A64);
    sync_icache_pa(pa);
    if !crate::paging::task_space_map(&t.space, 3, pa, crate::paging::TaskLeaf::Xo) {
        crate::frame::free(pa);
        return false;
    }
    let tramp = crate::paging::MAP_WINDOW + 3 * 4096;
    let asid = crate::asidgen::switch_to(&mut t.slot);
    let ttbr = crate::paging::task_ttbr0(&t.space, asid);
    crate::exception::arm_el0_capture();
    crate::el0::install_task(tramp, crate::paging::TASK_STACK_VA + 4096, ttbr);
    unsafe {
        crate::exception::eret_to_el0_masked_ttbr(
            tramp, 0, crate::paging::TASK_STACK_VA + 4096, ttbr,
        );
    }
    let (taken, esr, far, _, _) = crate::exception::el0_capture_result();
    // Capture returns to EL1 without clearing ACTIVE; do it here.
    crate::el0::clear_active();
    crate::asidgen::release_cpu();
    crate::paging::switch_ttbr0_no_tlbi(crate::paging::kernel_ttbr0());
    crate::frame::free(pa);
    let ec = (esr >> 26) & 0x3f;
    let dfsc = esr & 0x3f;
    let fault = taken && ec == 0x24 && (0x0c..=0x0f).contains(&dfsc) && (far & !0xfff) == text_va;
    let leak = !taken;
    if cfg!(feature = "xo-leak-probe") {
        if leak {
            line(format_args!("smp: s5 xo leak el0-read-text va={text_va:#x} cpu={}", crate::percpu::id()));
        }
        leak
    } else if fault {
        true
    } else {
        line(format_args!("smp: s5 xo missed taken={taken} esr={esr:#x} far={far:#x}"));
        false
    }
}

fn s5_force_rollover_while(cpu1_asid: u64) -> bool {
    // Keep allocating until we pass at least one rollover past the current
    // generation and, under the drop-reserve negative, until cpu1_asid is
    // seen again.
    let start = crate::asidgen::rollovers();
    let mut reissued = false;
    let mut n = 0u64;
    while n < 4 * crate::asidgen::PER_GEN {
        let s = crate::asidgen::alloc();
        n += 1;
        if s.asid == cpu1_asid {
            reissued = true;
            break;
        }
        if crate::asidgen::rollovers() > start + 1 && !cfg!(feature = "asid-reserve-drop-probe") {
            // Positive path: one full generation past is enough; the reserved
            // rule must have kept cpu1_asid out of the allocator.
            break;
        }
    }
    S5_REISSUED.store(if reissued { 1 } else { 0 }, Ordering::SeqCst);
    S5_ROLLOVER_DONE.store(1, Ordering::SeqCst);
    crate::asidgen::rollovers() > start
}

/// Core 1's S5 work: hold one task's ASID across the rollover, then keep
/// draining the queue.
fn cpu1_s5() {
    let freq = cntfrq().max(1);
    while S5_READY.load(Ordering::SeqCst) == 0 {
        core::hint::spin_loop();
    }
    // First pick: hold across the rollover.
    let Some(id) = crate::runq::pick() else {
        line(format_args!("smp: s5 cpu1 missed (empty queue)"));
        S5_RESULT.store(0xff, Ordering::SeqCst);
        return;
    };
    let tasks = unsafe { &mut *core::ptr::addr_of_mut!(S5_TASKS) };
    let Some(t) = tasks.iter_mut().find(|t| t.as_ref().map(|x| x.id) == Some(id)).and_then(|t| t.as_mut()) else {
        crate::runq::put(id, true);
        return;
    };
    let asid = crate::asidgen::switch_to(&mut t.slot);
    S5_CPU1_ASID.store(asid, Ordering::SeqCst);
    S5_CPU1_GEN.store(t.slot.gen, Ordering::SeqCst);
    S5_CPU1_HOLD.store(1, Ordering::SeqCst);
    // Wait for core 0's rollover while still holding the ASID.
    let t0 = crate::timer::cntpct();
    while crate::timer::cntpct().wrapping_sub(t0) < freq * 4 {
        if S5_ROLLOVER_DONE.load(Ordering::SeqCst) != 0 {
            break;
        }
        core::hint::spin_loop();
    }
    // Still the same ASID under the reserved rule.
    let still = crate::asidgen::active_on(1) == asid;
    crate::asidgen::release_cpu();
    let ok = s5_run_once(t);
    crate::runq::put(id, true);
    if ok {
        S5_CPU1_RUNS.fetch_add(1, Ordering::SeqCst);
    }
    line(format_args!(
        "smp: s5 cpu1 hold asid={asid} still-active={} run={} cpu=1",
        if still { "yes" } else { "no" },
        if ok { "ok" } else { "missed" }
    ));
    // Drain remaining tasks.
    while let Some(id) = crate::runq::pick() {
        if let Some(t) = tasks.iter_mut().find(|t| t.as_ref().map(|x| x.id) == Some(id)).and_then(|t| t.as_mut()) {
            if s5_run_once(t) {
                S5_CPU1_RUNS.fetch_add(1, Ordering::SeqCst);
            }
        }
        crate::runq::put(id, true);
    }
    let _ = still;
}

/// ADR-105 (S5) on core 0, after S4. Spawns two tasks, signals core 1,
/// runs concurrently, forces a rollover mid-hold, then checks reach/t2t/xo.
pub fn observe_s5() -> bool {
    let freq = cntfrq().max(1);
    crate::runq::reset();
    S5_READY.store(0, Ordering::SeqCst);
    S5_CPU0_RUNS.store(0, Ordering::SeqCst);
    S5_CPU1_RUNS.store(0, Ordering::SeqCst);
    S5_CPU1_ASID.store(0, Ordering::SeqCst);
    S5_CPU1_GEN.store(0, Ordering::SeqCst);
    S5_CPU1_HOLD.store(0, Ordering::SeqCst);
    S5_ROLLOVER_DONE.store(0, Ordering::SeqCst);
    S5_REISSUED.store(0, Ordering::SeqCst);
    S5_RESULT.store(0, Ordering::SeqCst);
    let a = match make_task(0, S5_MAGIC_A) {
        Some(t) => t,
        None => {
            line(format_args!("smp: s5 missed (task a)"));
            return false;
        }
    };
    let b = match make_task(1, S5_MAGIC_B) {
        Some(t) => t,
        None => {
            crate::paging::task_space_free(&a.space);
            line(format_args!("smp: s5 missed (task b)"));
            return false;
        }
    };
    let spaces_ok = s5_check_spaces(&a, &b);
    let guards_ok = s5_check_guards();
    unsafe {
        S5_TASKS[0] = Some(a);
        S5_TASKS[1] = Some(b);
    }
    let b = unsafe { &*core::ptr::addr_of!(BLOCK) };
    b.s5_go.store(1, Ordering::SeqCst);
    line(format_args!("smp: s5 go cpu0+cpu1"));
    S5_READY.store(1, Ordering::SeqCst);
    unsafe { asm!("dsb ish", "sev", options(nostack)) };

    // Wait until core 1 is holding its ASID.
    let t0 = crate::timer::cntpct();
    while crate::timer::cntpct().wrapping_sub(t0) < freq * 4 {
        if S5_CPU1_HOLD.load(Ordering::SeqCst) != 0 {
            break;
        }
        core::hint::spin_loop();
    }
    let cpu1_asid = S5_CPU1_ASID.load(Ordering::SeqCst);
    if cpu1_asid == 0 {
        line(format_args!("smp: s5 missed (cpu1 never held)"));
        return false;
    }
    let rolled = s5_force_rollover_while(cpu1_asid);
    let reissued = S5_REISSUED.load(Ordering::SeqCst) != 0;

    // Drain remaining tasks on core 0.
    let tasks = unsafe { &mut *core::ptr::addr_of_mut!(S5_TASKS) };
    while let Some(id) = crate::runq::pick() {
        if let Some(t) = tasks.iter_mut().find(|t| t.as_ref().map(|x| x.id) == Some(id)).and_then(|t| t.as_mut()) {
            if s5_run_once(t) {
                S5_CPU0_RUNS.fetch_add(1, Ordering::SeqCst);
            }
        }
        crate::runq::put(id, true);
    }
    // Wait for core 1 to finish.
    let t1 = crate::timer::cntpct();
    while crate::timer::cntpct().wrapping_sub(t1) < freq * 4 {
        if S5_CPU1_RUNS.load(Ordering::SeqCst) + S5_CPU0_RUNS.load(Ordering::SeqCst) >= 2 {
            break;
        }
        core::hint::spin_loop();
    }

    let r0 = S5_CPU0_RUNS.load(Ordering::SeqCst);
    let r1 = S5_CPU1_RUNS.load(Ordering::SeqCst);
    let viol = crate::runq::violations();
    let mut xo_ok = true;
    for t in tasks.iter_mut() {
        if let Some(t) = t.as_mut() {
            if !s5_xo_live(t) {
                xo_ok = false;
            }
        }
    }
    let concurrent = r0 >= 1 && r1 >= 1;
    let reserve_ok = if cfg!(feature = "asid-reserve-drop-probe") {
        if reissued {
            line(format_args!(
                "smp: s5 asid reissued while running cpu=1 asid={cpu1_asid}"
            ));
        }
        reissued
    } else {
        !reissued && rolled
    };
    let ok = spaces_ok && guards_ok && concurrent && reserve_ok && xo_ok && viol == 0 && r0 + r1 >= 2;
    line(format_args!(
        "smp: s5 runs cpu0={r0} cpu1={r1} rollover={} reissued={} reach={} xo={} viol={viol}",
        if rolled { "yes" } else { "no" },
        if reissued { "yes" } else { "no" },
        if spaces_ok { "ok" } else { "missed" },
        if xo_ok { "ok" } else { "missed" },
    ));
    if ok && !cfg!(feature = "asid-reserve-drop-probe") {
        line(format_args!(
            "smp: ok cpu0+cpu1 s5 runq=locked asid=reserved concurrent=el0 reach,t2t,xo"
        ));
    } else if cfg!(feature = "asid-reserve-drop-probe") && reissued {
        // Negative path: the miss line above is the catch; do not print ok.
    } else {
        line(format_args!("smp: s5 missed"));
    }
    // Free task frames.
    for t in tasks.iter_mut() {
        if let Some(t) = t.take() {
            crate::paging::task_space_free(&t.space);
        }
    }
    ok && !cfg!(feature = "asid-reserve-drop-probe")
}

/// Core 1 entry into S5 (called from `cpu1_kernel_main` after S4 probes).
fn cpu1_s5_entry() {
    cpu1_s5();
}

// =========================================================================
// ADR-116 (S6, smp2-probe): IRQ-driven preemption across cores and
// per-core CNTP timer tick counting.
// =========================================================================

const S6_NTASKS: usize = 3;
const S6_MAGICS: [u64; S6_NTASKS] = [
    0x5601_a11a_0001_c0de,
    0x5602_b22b_0002_c0de,
    0x5603_c33c_0003_c0de,
];
const S6_X19_XOR: u64 = 0xa5a5_5a5a_1234_5678;

#[allow(dead_code)]
struct S6Task {
    id: usize,
    space: crate::paging::TaskSpace,
    slot: crate::asidgen::Slot,
    frame: crate::exception::El0Frame,
    text: u64,
    data: u64,
    stack: u64,
    magic: u64,
    last_cpu: u8, // 0 = never run, 1 = cpu0, 2 = cpu1
    preempts: u64,
    migrations: u64,
    ok: bool,
}

static mut S6_TEXT: [TaskPage; S6_NTASKS] = [
    TaskPage([0; 4096]),
    TaskPage([0; 4096]),
    TaskPage([0; 4096]),
];
static mut S6_DATA: [TaskPage; S6_NTASKS] = [
    TaskPage([0; 4096]),
    TaskPage([0; 4096]),
    TaskPage([0; 4096]),
];
static mut S6_STACK: [TaskPage; S6_NTASKS] = [
    TaskPage([0; 4096]),
    TaskPage([0; 4096]),
    TaskPage([0; 4096]),
];
static mut S6_TASKS: [Option<S6Task>; S6_NTASKS] = [None, None, None];

static S6_PREEMPT_ARMED: crate::percpu::Banked<AtomicU64> = crate::banked!(AtomicU64::new(0));
static S6_PREEMPTED: crate::percpu::Banked<AtomicU64> = crate::banked!(AtomicU64::new(0));
static mut S6_SAVED_FRAME: [crate::exception::El0Frame; crate::percpu::NCPU] = [
    crate::exception::El0Frame::ZERO,
    crate::exception::El0Frame::ZERO,
];

static S6_CPU1_READY: AtomicU64 = AtomicU64::new(0);
static S6_GO: AtomicU64 = AtomicU64::new(0);
static S6_DONE_COUNT: AtomicU64 = AtomicU64::new(0);
static S6_CPU1_DONE: AtomicU64 = AtomicU64::new(0);
static S6_CPU_PREEMPTS: [AtomicU64; crate::percpu::NCPU] = [AtomicU64::new(0), AtomicU64::new(0)];

/// Called from handle_irq_lower_el on a CNTP timer tick for this core.
/// If this core is running an S6 preemptible EL0 slice, saves the full EL0
/// register context (GPRs, ELR, SPSR, SP_EL0) and returns true so the
/// exception handler unwinds to EL1.
pub fn try_preempt_el0(ctx: &crate::exception::ExceptionContext) -> bool {
    if S6_PREEMPT_ARMED.swap(0, Ordering::SeqCst) == 0 {
        return false;
    }
    let cpu = crate::percpu::id();
    let sp_el0: u64;
    unsafe {
        asm!("mrs {s}, sp_el0", s = out(reg) sp_el0, options(nomem, nostack, preserves_flags));
        S6_SAVED_FRAME[cpu] = crate::exception::El0Frame {
            x: ctx.x,
            lr: ctx.lr,
            elr: ctx.elr,
            spsr: ctx.spsr,
            sp_el0,
        };
    }
    S6_PREEMPTED.store(1, Ordering::SeqCst);
    true
}

/// Write the S6 EL0 loop into execute-only text page pa (no literal pool).
/// Entry registers:
///   x0  = TASK_DATA_VA
///   x1  = magic
///   x2  = duration_ticks (CNTPCT_EL0 delta)
///   x19 = magic ^ S6_X19_XOR (callee-saved + stack canary)
///   x28 = magic.rotate_left(17) (high-GPR canary)
fn fill_s6_text(pa: u64) {
    let mrs_cntpct = |rt: u32| 0xD53B_E020u32 | rt;
    let movz0 = |rd: u32| 0xD280_0000u32 | rd;
    let str_sp0 = |rt: u32| 0xF900_03E0u32 | rt;
    let ldr_sp0 = |rt: u32| 0xF940_03E0u32 | rt;
    let add_imm = |rd: u32, rn: u32, imm: u32| 0x9100_0000u32 | (imm << 10) | (rn << 5) | rd;
    let eor_reg = |rd: u32, rn: u32, rm: u32| 0xCA00_0000u32 | (rm << 16) | (rn << 5) | rd;
    let sub_reg = |rd: u32, rn: u32, rm: u32| 0xCB00_0000u32 | (rm << 16) | (rn << 5) | rd;
    let cmp_reg = |rn: u32, rm: u32| 0xEB00_001Fu32 | (rm << 16) | (rn << 5);
    let str_u64 = |rt: u32, rn: u32, off_qwords: u32| {
        0xF900_0000u32 | (off_qwords << 10) | (rn << 5) | rt
    };
    let b_lo = |rel_insns: i32| 0x5400_0003u32 | (((rel_insns as u32) & 0x7_ffff) << 5);

    write_u32(pa, 0, mrs_cntpct(3));        // x3 = t0
    write_u32(pa, 1, movz0(4));             // x4 = iters = 0
    write_u32(pa, 2, str_sp0(19));          // [sp, #0] = x19 canary
    // loop (insn 3):
    write_u32(pa, 3, add_imm(4, 4, 1));     // x4 += 1
    write_u32(pa, 4, ldr_sp0(5));           // x5 = [sp, #0]
    write_u32(pa, 5, eor_reg(6, 5, 19));    // x6 = x5 ^ x19 (0 if intact)
    write_u32(pa, 6, str_u64(6, 0, 3));     // DATA[3] = x6
    write_u32(pa, 7, mrs_cntpct(7));        // x7 = now
    write_u32(pa, 8, sub_reg(8, 7, 3));     // x8 = now - t0
    write_u32(pa, 9, cmp_reg(8, 2));        // cmp elapsed, duration
    write_u32(pa, 10, b_lo(-7));            // b.lo insn 3
    // exit (insn 11):
    write_u32(pa, 11, ldr_sp0(5));          // x5 = [sp, #0]
    write_u32(pa, 12, eor_reg(6, 5, 19));   // x6 = x5 ^ x19
    write_u32(pa, 13, eor_reg(7, 1, 6));    // x7 = magic ^ x6
    write_u32(pa, 14, str_u64(7, 0, 0));    // DATA[0] = magic
    write_u32(pa, 15, str_u64(4, 0, 1));    // DATA[1] = iters
    write_u32(pa, 16, str_u64(28, 0, 2));   // DATA[2] = x28 canary
    write_u32(pa, 17, SVC_EXIT_A64);        // svc #16
    sync_icache_pa(pa);
}

fn make_s6_task(i: usize, magic: u64, duration_ticks: u64) -> Option<S6Task> {
    let space = crate::paging::task_space_new()?;
    let text = crate::paging::identity_pa(unsafe { core::ptr::addr_of!(S6_TEXT[i]) as u64 });
    let data = crate::paging::identity_pa(unsafe { core::ptr::addr_of!(S6_DATA[i]) as u64 });
    let stack = crate::paging::identity_pa(unsafe { core::ptr::addr_of!(S6_STACK[i]) as u64 });
    fill_s6_text(text);
    unsafe {
        core::ptr::write_bytes(crate::paging::frame_cpu_va(data) as *mut u8, 0, 4096);
        core::ptr::write_bytes(crate::paging::frame_cpu_va(stack) as *mut u8, 0, 4096);
    }
    let leaf = if cfg!(feature = "xo-leak-probe") {
        crate::paging::TaskLeaf::Rx
    } else {
        crate::paging::TaskLeaf::Xo
    };
    if !crate::paging::task_space_map(&space, 0, text, leaf)
        || !crate::paging::task_space_map(&space, 1, data, crate::paging::TaskLeaf::Rw)
        || !crate::paging::task_space_map(&space, 2, stack, crate::paging::TaskLeaf::Rw)
    {
        crate::paging::task_space_free(&space);
        return None;
    }
    let id = match crate::runq::spawn() {
        Some(id) => id,
        None => {
            crate::paging::task_space_free(&space);
            return None;
        }
    };
    let slot = crate::asidgen::alloc();
    let irq_enabled = !cfg!(feature = "preempt-no-irq-probe");
    let mut frame = crate::exception::El0Frame::new(
        crate::paging::TASK_TEXT_VA,
        crate::paging::TASK_STACK_VA + 4096 - 16,
        irq_enabled,
    );
    frame.x[0] = crate::paging::TASK_DATA_VA;
    frame.x[1] = magic;
    frame.x[2] = duration_ticks;
    frame.x[19] = magic ^ S6_X19_XOR;
    frame.x[28] = magic.rotate_left(17);
    Some(S6Task {
        id,
        space,
        slot,
        frame,
        text,
        data,
        stack,
        magic,
        last_cpu: 0,
        preempts: 0,
        migrations: 0,
        ok: false,
    })
}

enum S6Slice {
    Preempted,
    Exited,
}

fn s6_run_slice(t: &mut S6Task) -> S6Slice {
    let cpu = crate::percpu::id();
    let cpu_tag = (cpu as u8) + 1;
    if t.last_cpu != 0 && t.last_cpu != cpu_tag {
        t.migrations += 1;
    }
    t.last_cpu = cpu_tag;

    let asid = crate::asidgen::switch_to(&mut t.slot);
    let ttbr = crate::paging::task_ttbr0(&t.space, asid);
    crate::el0::install_task(t.frame.elr, t.frame.sp_el0, ttbr);
    if !crate::el0::is_active() {
        crate::asidgen::release_cpu();
        return S6Slice::Exited;
    }
    S6_PREEMPTED.store(0, Ordering::SeqCst);
    S6_PREEMPT_ARMED.store(1, Ordering::SeqCst);
    unsafe {
        crate::exception::eret_to_el0_frame_ttbr(&t.frame, ttbr);
    }
    S6_PREEMPT_ARMED.store(0, Ordering::SeqCst);
    let was_preempted = S6_PREEMPTED.swap(0, Ordering::SeqCst) != 0;
    crate::asidgen::release_cpu();
    crate::paging::switch_ttbr0_no_tlbi(crate::paging::kernel_ttbr0());

    if was_preempted {
        t.frame = unsafe { S6_SAVED_FRAME[cpu] };
        t.preempts += 1;
        S6_CPU_PREEMPTS[cpu].fetch_add(1, Ordering::SeqCst);
        S6Slice::Preempted
    } else {
        let exited = !crate::el0::is_active();
        let base = crate::paging::frame_cpu_va(t.data) as *const u64;
        let (got_magic, iters, got_x28, corrupt) = unsafe {
            (
                core::ptr::read_volatile(base.add(0)),
                core::ptr::read_volatile(base.add(1)),
                core::ptr::read_volatile(base.add(2)),
                core::ptr::read_volatile(base.add(3)),
            )
        };
        let ok = exited
            && got_magic == t.magic
            && iters >= 1
            && got_x28 == t.magic.rotate_left(17)
            && corrupt == 0;
        t.ok = ok;
        S6Slice::Exited
    }
}

fn s6_worker_loop(freq: u64) {
    let tasks = unsafe { &mut *core::ptr::addr_of_mut!(S6_TASKS) };
    let t0 = crate::timer::cntpct();
    let timeout = freq.saturating_mul(6);
    while S6_DONE_COUNT.load(Ordering::SeqCst) < S6_NTASKS as u64 {
        if crate::timer::cntpct().wrapping_sub(t0) > timeout {
            break;
        }
        if let Some(id) = crate::runq::pick() {
            let outcome = if let Some(t) = tasks
                .iter_mut()
                .find(|x| x.as_ref().map(|y| y.id) == Some(id))
                .and_then(|x| x.as_mut())
            {
                s6_run_slice(t)
            } else {
                S6Slice::Exited
            };
            match outcome {
                S6Slice::Preempted => {
                    crate::runq::put(id, false);
                }
                S6Slice::Exited => {
                    crate::runq::put(id, true);
                    S6_DONE_COUNT.fetch_add(1, Ordering::SeqCst);
                }
            }
        } else {
            core::hint::spin_loop();
        }
    }
}

fn cpu1_s6() {
    let freq = cntfrq().max(1);
    crate::timer::init();
    S6_CPU1_READY.store(1, Ordering::SeqCst);
    let t0 = crate::timer::cntpct();
    while S6_GO.load(Ordering::SeqCst) == 0 {
        if crate::timer::cntpct().wrapping_sub(t0) > freq * 4 {
            crate::timer::stop();
            S6_CPU1_DONE.store(1, Ordering::SeqCst);
            return;
        }
        core::hint::spin_loop();
    }
    s6_worker_loop(freq);
    crate::timer::stop();
    S6_CPU1_DONE.store(1, Ordering::SeqCst);
}

/// ADR-116 (S6) on core 0, after S5. Spawns 3 preemptible EL0 tasks, arms
/// per-core CNTP timers on core 0 and core 1, and proves IRQ-driven preemption,
/// cross-core task migration with intact register/stack state, and separate
/// per-core timer tick counts.
pub fn observe_s6() -> bool {
    let freq = cntfrq().max(1);
    crate::runq::reset();
    S6_CPU1_READY.store(0, Ordering::SeqCst);
    S6_GO.store(0, Ordering::SeqCst);
    S6_DONE_COUNT.store(0, Ordering::SeqCst);
    S6_CPU1_DONE.store(0, Ordering::SeqCst);
    S6_CPU_PREEMPTS[0].store(0, Ordering::SeqCst);
    S6_CPU_PREEMPTS[1].store(0, Ordering::SeqCst);

    // Core 0 arms its own CNTP PPI 30 (and sets INTERVAL + EL0PCTEN).
    crate::timer::init();
    let iv = crate::timer::interval_ticks().max(1000);
    // ~3.5 timer intervals (~35 ms of CNTPCT) per task -> ~3 CNTP IRQs per task.
    let dur = iv.saturating_mul(3).saturating_add(iv / 2);

    let tasks = unsafe { &mut *core::ptr::addr_of_mut!(S6_TASKS) };
    for i in 0..S6_NTASKS {
        match make_s6_task(i, S6_MAGICS[i], dur) {
            Some(t) => tasks[i] = Some(t),
            None => {
                crate::timer::stop();
                for slot in tasks.iter_mut() {
                    if let Some(t) = slot.take() {
                        crate::paging::task_space_free(&t.space);
                    }
                }
                line(format_args!("smp: s6 missed (alloc task {i})"));
                return false;
            }
        }
    }

    line(format_args!("smp: s6 go cpu0+cpu1 tasks={S6_NTASKS}"));
    let b = unsafe { &*core::ptr::addr_of!(BLOCK) };
    b.s6_go.store(1, Ordering::SeqCst);
    unsafe { asm!("dsb ish", "sev", options(nostack)) };

    // Barrier: wait for core 1 to arm its CNTP timer before starting.
    let t0 = crate::timer::cntpct();
    while S6_CPU1_READY.load(Ordering::SeqCst) == 0 {
        if crate::timer::cntpct().wrapping_sub(t0) > freq * 4 {
            crate::timer::stop();
            line(format_args!("smp: s6 missed (cpu1 not ready)"));
            return false;
        }
        core::hint::spin_loop();
    }

    let ticks0_before = crate::timer::cpu_tick_count(0);
    let ticks1_before = crate::timer::cpu_tick_count(1);
    S6_GO.store(1, Ordering::SeqCst);
    unsafe { asm!("dsb ish", "sev", options(nostack)) };

    s6_worker_loop(freq);
    crate::timer::stop();

    // Wait for core 1 to stop its timer and finish.
    let t1 = crate::timer::cntpct();
    while S6_CPU1_DONE.load(Ordering::SeqCst) == 0 {
        if crate::timer::cntpct().wrapping_sub(t1) > freq * 4 {
            break;
        }
        core::hint::spin_loop();
    }

    let dt0 = crate::timer::cpu_tick_count(0).saturating_sub(ticks0_before);
    let dt1 = crate::timer::cpu_tick_count(1).saturating_sub(ticks1_before);
    let p0 = S6_CPU_PREEMPTS[0].load(Ordering::SeqCst);
    let p1 = S6_CPU_PREEMPTS[1].load(Ordering::SeqCst);
    let viol = crate::runq::violations();

    let mut done_ok = 0u64;
    let mut migrations = 0u64;
    for slot in tasks.iter_mut() {
        if let Some(t) = slot.take() {
            if t.ok {
                done_ok += 1;
            }
            migrations += t.migrations;
            crate::paging::task_space_free(&t.space);
        }
    }

    line(format_args!("smp: s6 ticks cpu0={dt0} cpu1={dt1}"));
    line(format_args!(
        "smp: s6 preempt cpu0={p0} cpu1={p1} migrations={migrations} done={done_ok}/{S6_NTASKS} viol={viol}"
    ));

    let ok = dt0 >= 1
        && dt1 >= 1
        && p0 >= 1
        && p1 >= 1
        && migrations >= 1
        && done_ok == S6_NTASKS as u64
        && viol == 0;

    if ok && !cfg!(feature = "preempt-no-irq-probe") {
        line(format_args!(
            "smp: ok cpu0+cpu1 s6 preempt=irq ticks=percpu migrated=yes"
        ));
        true
    } else if p0 == 0 && p1 == 0 {
        line(format_args!(
            "smp: s6 missed no-preempt cpu0={p0} cpu1={p1} ticks0={dt0} ticks1={dt1}"
        ));
        false
    } else {
        line(format_args!("smp: s6 missed"));
        false
    }
}


// =========================================================================
// ADR-117 (S7, smp2-probe): cross-core GICv2 SGI / IPI reschedule wakeups.
// =========================================================================

const S7_NTASKS: usize = 2;
const S7_MAGICS: [u64; S7_NTASKS] = [
    0x5701_cafe_0001_beef,
    0x5702_cafe_0002_beef,
];

#[allow(dead_code)]
struct S7Task {
    id: usize,
    space: crate::paging::TaskSpace,
    slot: crate::asidgen::Slot,
    frame: crate::exception::El0Frame,
    text: u64,
    data: u64,
    stack: u64,
    magic: u64,
    ok: bool,
}

static mut S7_TEXT: [TaskPage; S7_NTASKS] = [
    TaskPage([0; 4096]),
    TaskPage([0; 4096]),
];
static mut S7_DATA: [TaskPage; S7_NTASKS] = [
    TaskPage([0; 4096]),
    TaskPage([0; 4096]),
];
static mut S7_STACK: [TaskPage; S7_NTASKS] = [
    TaskPage([0; 4096]),
    TaskPage([0; 4096]),
];
static mut S7_TASKS: [Option<S7Task>; S7_NTASKS] = [None, None];

static S7_CPU1_PARKED: AtomicU64 = AtomicU64::new(0);
static S7_P1_WOKE: AtomicU64 = AtomicU64::new(0);
static S7_P1_TICKS: AtomicU64 = AtomicU64::new(0);
static S7_P1_TASK_OK: AtomicU64 = AtomicU64::new(0);
static S7_P1_DONE: AtomicU64 = AtomicU64::new(0);

static S7_CPU0_PARKED: AtomicU64 = AtomicU64::new(0);
static S7_P2_SKIP: AtomicU64 = AtomicU64::new(0);
static S7_CPU1_DONE: AtomicU64 = AtomicU64::new(0);

/// Minimal execute-only EL0 payload for S7:
///   x0 = TASK_DATA_VA, x1 = magic, x2 = magic.rotate_left(13)
/// Stores x1 at [x0, #0], x2 at [x0, #8], then exits via SVC_EXIT.
fn fill_s7_text(pa: u64) {
    // str x1, [x0, #0]  -> 0xF900_0001
    // str x2, [x0, #8]  -> 0xF900_0402
    write_u32(pa, 0, 0xF900_0001);
    write_u32(pa, 1, 0xF900_0402);
    write_u32(pa, 2, SVC_EXIT_A64);
    sync_icache_pa(pa);
}

fn make_s7_task(i: usize, magic: u64) -> Option<S7Task> {
    let space = crate::paging::task_space_new()?;
    let text = crate::paging::identity_pa(unsafe { core::ptr::addr_of!(S7_TEXT[i]) as u64 });
    let data = crate::paging::identity_pa(unsafe { core::ptr::addr_of!(S7_DATA[i]) as u64 });
    let stack = crate::paging::identity_pa(unsafe { core::ptr::addr_of!(S7_STACK[i]) as u64 });
    fill_s7_text(text);
    unsafe {
        core::ptr::write_bytes(crate::paging::frame_cpu_va(data) as *mut u8, 0, 4096);
        core::ptr::write_bytes(crate::paging::frame_cpu_va(stack) as *mut u8, 0, 4096);
    }
    let leaf = if cfg!(feature = "xo-leak-probe") {
        crate::paging::TaskLeaf::Rx
    } else {
        crate::paging::TaskLeaf::Xo
    };
    if !crate::paging::task_space_map(&space, 0, text, leaf)
        || !crate::paging::task_space_map(&space, 1, data, crate::paging::TaskLeaf::Rw)
        || !crate::paging::task_space_map(&space, 2, stack, crate::paging::TaskLeaf::Rw)
    {
        crate::paging::task_space_free(&space);
        return None;
    }
    let slot = crate::asidgen::alloc();
    let mut frame = crate::exception::El0Frame::new(
        crate::paging::TASK_TEXT_VA,
        crate::paging::TASK_STACK_VA + 4096 - 16,
        false,
    );
    frame.x[0] = crate::paging::TASK_DATA_VA;
    frame.x[1] = magic;
    frame.x[2] = magic.rotate_left(13);
    Some(S7Task {
        id: i,
        space,
        slot,
        frame,
        text,
        data,
        stack,
        magic,
        ok: false,
    })
}

fn s7_run_el0_task(t: &mut S7Task) -> bool {
    let asid = crate::asidgen::switch_to(&mut t.slot);
    let ttbr = crate::paging::task_ttbr0(&t.space, asid);
    crate::el0::install_task(t.frame.elr, t.frame.sp_el0, ttbr);
    if !crate::el0::is_active() {
        crate::asidgen::release_cpu();
        return false;
    }
    unsafe {
        crate::exception::eret_to_el0_frame_ttbr(&t.frame, ttbr);
    }
    crate::asidgen::release_cpu();
    crate::paging::switch_ttbr0_no_tlbi(crate::paging::kernel_ttbr0());

    let exited = !crate::el0::is_active();
    let base = crate::paging::frame_cpu_va(t.data) as *const u64;
    let (got0, got1) = unsafe {
        (
            core::ptr::read_volatile(base.add(0)),
            core::ptr::read_volatile(base.add(1)),
        )
    };
    let ok = exited && got0 == t.magic && got1 == t.magic.rotate_left(13);
    t.ok = ok;
    ok
}

/// Race-free ARM64 WFI wait for RESCHED_SGI_ID, bounded by a long-period
/// one-shot CNTP safety watchdog.
///
/// With PSTATE.I masked, any pending GIC interrupt (SGI or watchdog PPI)
/// wakes WFI without lost wakeups; briefly unmasking IRQs lets the EL1 IRQ
/// vector acknowledge (GICC_IAR), count, and EOI it. In the positive path
/// the SGI arrives long before the watchdog, so timer_ticks_during_wait == 0.
fn s7_wait_for_sgi(parked_flag: &AtomicU64, watchdog_ticks: u64) -> (bool, u64) {
    let cpu = crate::percpu::id();
    crate::gic::mask_irqs();
    crate::timer::stop();
    let ticks_before = crate::timer::cpu_tick_count(cpu);
    let sgi_before = crate::gic::sgi_received_count(cpu);
    crate::timer::arm_oneshot(watchdog_ticks);

    parked_flag.store(1, Ordering::SeqCst);
    unsafe { asm!("dsb ish", "sev", options(nostack)) };

    loop {
        let got_sgi = crate::gic::sgi_received_count(cpu) > sgi_before;
        let got_tick = crate::timer::cpu_tick_count(cpu) > ticks_before;
        if got_sgi || got_tick {
            break;
        }
        unsafe {
            asm!("dsb sy", "wfi", options(nomem, nostack));
        }
        crate::gic::unmask_irqs();
        unsafe {
            asm!("isb", options(nomem, nostack));
        }
        crate::gic::mask_irqs();
    }
    crate::timer::stop();

    let sgi_delta = crate::gic::sgi_received_count(cpu).saturating_sub(sgi_before);
    let tick_delta = crate::timer::cpu_tick_count(cpu).saturating_sub(ticks_before);
    (sgi_delta >= 1, tick_delta)
}

fn cpu1_s7() {
    let freq = cntfrq().max(1);
    let watchdog = (freq / 2).max(100_000);
    crate::gic::enable_sgi(crate::gic::RESCHED_SGI_ID);

    // Phase 1: sleep in WFI until CPU0 sends RESCHED_SGI_ID (or watchdog).
    let (woke1, ticks1) = s7_wait_for_sgi(&S7_CPU1_PARKED, watchdog);
    S7_P1_WOKE.store(woke1 as u64, Ordering::SeqCst);
    S7_P1_TICKS.store(ticks1, Ordering::SeqCst);

    let mut task_ok = false;
    if woke1 {
        if let Some(id) = crate::runq::pick() {
            let tasks = unsafe { &mut *core::ptr::addr_of_mut!(S7_TASKS) };
            if let Some(t) = tasks.get_mut(id).and_then(|x| x.as_mut()) {
                task_ok = s7_run_el0_task(t);
            }
            crate::runq::put(id, true);
        }
    }
    S7_P1_TASK_OK.store(task_ok as u64, Ordering::SeqCst);
    S7_P1_DONE.store(1, Ordering::SeqCst);
    unsafe { asm!("dsb ish", "sev", options(nostack)) };

    // Phase 2: wait for CPU0 to park in WFI (or skip if Phase 1 failed).
    let t0 = crate::timer::cntpct();
    loop {
        if S7_P2_SKIP.load(Ordering::SeqCst) != 0 {
            break;
        }
        if S7_CPU0_PARKED.load(Ordering::SeqCst) != 0 {
            let _ = crate::runq::spawn();
            if !cfg!(feature = "sgi-no-ipi-probe") {
                crate::gic::send_sgi(0, crate::gic::RESCHED_SGI_ID);
            }
            break;
        }
        if crate::timer::cntpct().wrapping_sub(t0) > freq * 4 {
            break;
        }
        core::hint::spin_loop();
    }

    S7_CPU1_DONE.store(1, Ordering::SeqCst);
    unsafe { asm!("dsb ish", "sev", options(nostack)) };
}

/// ADR-117 (S7) on core 0, after S6. Proves bidirectional cross-core GICv2
/// SGI #1 reschedule wakeups out of WFI (CPU0 -> CPU1 and CPU1 -> CPU0)
/// with timer_ticks_during_wait == 0 and immediate EL0 task execution on
/// each woken core, plus a fail-closed negative build (sgi-no-ipi-probe).
pub fn observe_s7() -> bool {
    let freq = cntfrq().max(1);
    let watchdog = (freq / 2).max(100_000);
    crate::runq::reset();
    S7_CPU1_PARKED.store(0, Ordering::SeqCst);
    S7_P1_WOKE.store(0, Ordering::SeqCst);
    S7_P1_TICKS.store(0, Ordering::SeqCst);
    S7_P1_TASK_OK.store(0, Ordering::SeqCst);
    S7_P1_DONE.store(0, Ordering::SeqCst);
    S7_CPU0_PARKED.store(0, Ordering::SeqCst);
    S7_P2_SKIP.store(0, Ordering::SeqCst);
    S7_CPU1_DONE.store(0, Ordering::SeqCst);

    crate::gic::enable_sgi(crate::gic::RESCHED_SGI_ID);

    let sent0_before = crate::gic::sgi_sent_count(0);
    let recv0_before = crate::gic::sgi_received_count(0);
    let sent1_before = crate::gic::sgi_sent_count(1);
    let recv1_before = crate::gic::sgi_received_count(1);

    let tasks = unsafe { &mut *core::ptr::addr_of_mut!(S7_TASKS) };
    for i in 0..S7_NTASKS {
        match make_s7_task(i, S7_MAGICS[i]) {
            Some(t) => tasks[i] = Some(t),
            None => {
                for slot in tasks.iter_mut() {
                    if let Some(t) = slot.take() {
                        crate::paging::task_space_free(&t.space);
                    }
                }
                line(format_args!("smp: s7 missed (alloc task {i})"));
                return false;
            }
        }
    }

    line(format_args!("smp: s7 go cpu0+cpu1 sgi={}", crate::gic::RESCHED_SGI_ID));
    let b = unsafe { &*core::ptr::addr_of!(BLOCK) };
    b.s7_go.store(1, Ordering::SeqCst);
    unsafe { asm!("dsb ish", "sev", options(nostack)) };

    // Phase 1: wait for CPU1 to park in WFI, then enqueue task 0 and send SGI #1.
    let t0 = crate::timer::cntpct();
    while S7_CPU1_PARKED.load(Ordering::SeqCst) == 0 {
        if crate::timer::cntpct().wrapping_sub(t0) > freq * 4 {
            S7_P2_SKIP.store(1, Ordering::SeqCst);
            line(format_args!("smp: s7 missed (cpu1 not parked)"));
            for slot in tasks.iter_mut() {
                if let Some(t) = slot.take() {
                    crate::paging::task_space_free(&t.space);
                }
            }
            return false;
        }
        core::hint::spin_loop();
    }

    let id0 = crate::runq::spawn();
    if id0 != Some(0) {
        S7_P2_SKIP.store(1, Ordering::SeqCst);
        line(format_args!("smp: s7 missed (spawn task 0)"));
        for slot in tasks.iter_mut() {
            if let Some(t) = slot.take() {
                crate::paging::task_space_free(&t.space);
            }
        }
        return false;
    }

    if !cfg!(feature = "sgi-no-ipi-probe") {
        crate::gic::send_sgi(1, crate::gic::RESCHED_SGI_ID);
    }

    // Wait for CPU1 to finish Phase 1 (either SGI wakeup + EL0 task or watchdog).
    let t1 = crate::timer::cntpct();
    while S7_P1_DONE.load(Ordering::SeqCst) == 0 {
        if crate::timer::cntpct().wrapping_sub(t1) > freq * 4 {
            break;
        }
        core::hint::spin_loop();
    }

    let woke1 = S7_P1_WOKE.load(Ordering::SeqCst) != 0;
    let ticks1 = S7_P1_TICKS.load(Ordering::SeqCst);
    let task0_ok = S7_P1_TASK_OK.load(Ordering::SeqCst) != 0;
    let sent0 = crate::gic::sgi_sent_count(0).saturating_sub(sent0_before);
    let recv1 = crate::gic::sgi_received_count(1).saturating_sub(recv1_before);
    let src1 = crate::gic::last_sgi_src(1);

    if recv1 >= 1 {
        line(format_args!(
            "smp: s7 wake cpu0->cpu1 sgi={} sent={sent0} recv={recv1} src={src1} ticks={ticks1} task={}",
            crate::gic::RESCHED_SGI_ID,
            if task0_ok { "ok" } else { "missed" }
        ));
    } else {
        line(format_args!(
            "smp: s7 wake cpu0->cpu1 sgi={} sent={sent0} recv={recv1} src=none ticks={ticks1} task={}",
            crate::gic::RESCHED_SGI_ID,
            if task0_ok { "ok" } else { "missed" }
        ));
    }

    // Phase 2: bidirectional wakeup (CPU1 -> CPU0) if Phase 1 succeeded.
    let mut woke0 = false;
    let mut ticks0 = 0u64;
    let mut task1_ok = false;

    if woke1 && task0_ok {
        let (w0, tk0) = s7_wait_for_sgi(&S7_CPU0_PARKED, watchdog);
        woke0 = w0;
        ticks0 = tk0;
        if woke0 {
            if let Some(id) = crate::runq::pick() {
                if let Some(t) = tasks.get_mut(id).and_then(|x| x.as_mut()) {
                    task1_ok = s7_run_el0_task(t);
                }
                crate::runq::put(id, true);
            }
        }
    } else {
        S7_P2_SKIP.store(1, Ordering::SeqCst);
        unsafe { asm!("dsb ish", "sev", options(nostack)) };
    }

    // Wait for CPU1 to exit cpu1_s7().
    let t2 = crate::timer::cntpct();
    while S7_CPU1_DONE.load(Ordering::SeqCst) == 0 {
        if crate::timer::cntpct().wrapping_sub(t2) > freq * 4 {
            break;
        }
        core::hint::spin_loop();
    }

    let sent1 = crate::gic::sgi_sent_count(1).saturating_sub(sent1_before);
    let recv0 = crate::gic::sgi_received_count(0).saturating_sub(recv0_before);
    let src0 = crate::gic::last_sgi_src(0);
    let viol = crate::runq::violations();

    if woke1 && task0_ok {
        if recv0 >= 1 {
            line(format_args!(
                "smp: s7 wake cpu1->cpu0 sgi={} sent={sent1} recv={recv0} src={src0} ticks={ticks0} task={}",
                crate::gic::RESCHED_SGI_ID,
                if task1_ok { "ok" } else { "missed" }
            ));
        } else {
            line(format_args!(
                "smp: s7 wake cpu1->cpu0 sgi={} sent={sent1} recv={recv0} src=none ticks={ticks0} task={}",
                crate::gic::RESCHED_SGI_ID,
                if task1_ok { "ok" } else { "missed" }
            ));
        }
    }

    for slot in tasks.iter_mut() {
        if let Some(t) = slot.take() {
            crate::paging::task_space_free(&t.space);
        }
    }

    let ok = woke1
        && sent0 == 1
        && recv1 == 1
        && src1 == 0
        && ticks1 == 0
        && task0_ok
        && woke0
        && sent1 == 1
        && recv0 == 1
        && src0 == 1
        && ticks0 == 0
        && task1_ok
        && viol == 0;

    if ok && !cfg!(feature = "sgi-no-ipi-probe") {
        line(format_args!(
            "smp: ok cpu0+cpu1 s7 ipi=sgi{} wfi=yes bidir=yes timer_ticks=0 done=2/2 viol={viol}",
            crate::gic::RESCHED_SGI_ID
        ));
        true
    } else if sent0 == 0 && recv1 == 0 {
        line(format_args!(
            "smp: s7 missed no-ipi sent0={sent0} recv1={recv1} ticks1={ticks1}"
        ));
        false
    } else {
        line(format_args!("smp: s7 missed"));
        false
    }
}

/// Finish core 1's ADR-105 fatal-stack check after S5/S6 complete.
pub fn finish_cpu1_fatal() -> bool {
    let freq = cntfrq().max(1);
    let b = unsafe { &*core::ptr::addr_of!(BLOCK) };
    let _ = b
        .s6_go
        .compare_exchange(0, 2, Ordering::SeqCst, Ordering::SeqCst);
    let _ = b
        .s7_go
        .compare_exchange(0, 2, Ordering::SeqCst, Ordering::SeqCst);
    #[cfg(feature = "workapp-smp2")]
    let _ = b
        .workapp_go
        .compare_exchange(0, 2, Ordering::SeqCst, Ordering::SeqCst);
    unsafe { asm!("dsb ish", "sev", options(nostack)) };
    let t2 = crate::timer::cntpct();
    while crate::timer::cntpct().wrapping_sub(t2) < freq * 2 {
        if CPU1_FATAL_SEEN.load(Ordering::SeqCst) != 0 {
            break;
        }
        core::hint::spin_loop();
    }
    let fatal_ok = CPU1_FATAL_SEEN.load(Ordering::SeqCst) == 1;
    if fatal_ok {
        line(format_args!("smp: s5 cpu1 fatal nested stack=own cpu=1"));
    } else {
        line(format_args!(
            "smp: s5 cpu1 fatal missed seen={}",
            CPU1_FATAL_SEEN.load(Ordering::SeqCst)
        ));
    }
    fatal_ok
}

// =========================================================================
// ADR-119 (workapp-smp2): real /workapp ELF from FAT on shared SMP runq.
// =========================================================================

#[cfg(feature = "workapp-smp2")]
const WA_NTASKS: usize = 3;
#[cfg(feature = "workapp-smp2")]
const WA_PEER_MAGICS: [u64; 2] = [0x1191_cafe_0001_beef, 0x1192_cafe_0002_beef];
#[cfg(feature = "workapp-smp2")]
const WA_WORKOUT_GOLDEN_LEN: usize = 447;

#[cfg(feature = "workapp-smp2")]
enum WaKind {
    WorkApp {
        elf: crate::loader::TaskElf,
        exit_status: u64,
    },
    Peer {
        space: crate::paging::TaskSpace,
        data: u64,
        magic: u64,
        ok: bool,
    },
}

#[cfg(feature = "workapp-smp2")]
struct WaTask {
    id: usize,
    slot: crate::asidgen::Slot,
    frame: crate::exception::El0Frame,
    kind: WaKind,
    last_cpu: u8,
    cpu_slices: [u64; 2],
    preempts: u64,
    migrations: u64,
}

#[cfg(feature = "workapp-smp2")]
static mut WA_TASKS: [Option<WaTask>; WA_NTASKS] = [None, None, None];
#[cfg(feature = "workapp-smp2")]
static WA_CPU1_READY: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "workapp-smp2")]
static WA_GO: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "workapp-smp2")]
static WA_DONE_COUNT: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "workapp-smp2")]
static WA_CPU1_DONE: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "workapp-smp2")]
static WA_CPU_PREEMPTS: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];

// ADR-119 staged placement of /workapp, so the app itself runs on both cores
// by construction rather than by timing:
//   0: only cpu0 may pick /workapp (its first slice runs on cpu0);
//   1: /workapp was preempted on cpu0; only cpu1 may pick it (so the next
//      slice runs on cpu1 and the app migrates);
//   2: /workapp has run on cpu1; either core may pick it.
// Without preemption (workapp-smp2-no-preempt) stage 0 never advances and the
// app stays on cpu0, so the both-cores check fails closed.
#[cfg(feature = "workapp-smp2")]
static WA_APP_STAGE: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "workapp-smp2")]
static WA_APP_ID: AtomicU64 = AtomicU64::new(u64::MAX);

#[cfg(feature = "workapp-smp2")]
fn make_wa_workapp_task(bytes: &[u8]) -> Option<WaTask> {
    let elf = crate::loader::load_elf_into_task_space(bytes)?;
    let id = match crate::runq::spawn() {
        Some(id) => id,
        None => {
            crate::loader::free_task_elf(elf);
            return None;
        }
    };
    let slot = crate::asidgen::alloc();
    let irq_enabled = !cfg!(feature = "workapp-smp2-no-preempt");
    let frame = crate::exception::El0Frame::new(elf.entry, elf.stack_top, irq_enabled);
    Some(WaTask {
        id,
        slot,
        frame,
        kind: WaKind::WorkApp { elf, exit_status: u64::MAX },
        last_cpu: 0,
        cpu_slices: [0; 2],
        preempts: 0,
        migrations: 0,
    })
}

#[cfg(feature = "workapp-smp2")]
fn make_wa_peer_task(peer_idx: usize, magic: u64, duration_ticks: u64) -> Option<WaTask> {
    let space = crate::paging::task_space_new()?;
    let text = crate::paging::identity_pa(unsafe { core::ptr::addr_of!(S6_TEXT[peer_idx]) as u64 });
    let data = crate::paging::identity_pa(unsafe { core::ptr::addr_of!(S6_DATA[peer_idx]) as u64 });
    let stack = crate::paging::identity_pa(unsafe { core::ptr::addr_of!(S6_STACK[peer_idx]) as u64 });
    fill_s6_text(text);
    unsafe {
        core::ptr::write_bytes(crate::paging::frame_cpu_va(data) as *mut u8, 0, 4096);
        core::ptr::write_bytes(crate::paging::frame_cpu_va(stack) as *mut u8, 0, 4096);
    }
    let leaf = if cfg!(feature = "xo-leak-probe") { crate::paging::TaskLeaf::Rx } else { crate::paging::TaskLeaf::Xo };
    if !crate::paging::task_space_map(&space, 0, text, leaf)
        || !crate::paging::task_space_map(&space, 1, data, crate::paging::TaskLeaf::Rw)
        || !crate::paging::task_space_map(&space, 2, stack, crate::paging::TaskLeaf::Rw)
    {
        crate::paging::task_space_free(&space);
        return None;
    }
    let id = match crate::runq::spawn() {
        Some(id) => id,
        None => {
            crate::paging::task_space_free(&space);
            return None;
        }
    };
    let slot = crate::asidgen::alloc();
    let irq_enabled = !cfg!(feature = "workapp-smp2-no-preempt");
    let mut frame = crate::exception::El0Frame::new(
        crate::paging::TASK_TEXT_VA,
        crate::paging::TASK_STACK_VA + 4096 - 16,
        irq_enabled,
    );
    frame.x[0] = crate::paging::TASK_DATA_VA;
    frame.x[1] = magic;
    frame.x[2] = duration_ticks;
    frame.x[19] = magic ^ S6_X19_XOR;
    frame.x[28] = magic.rotate_left(17);
    Some(WaTask {
        id,
        slot,
        frame,
        kind: WaKind::Peer { space, data, magic, ok: false },
        last_cpu: 0,
        cpu_slices: [0; 2],
        preempts: 0,
        migrations: 0,
    })
}

#[cfg(feature = "workapp-smp2")]
fn wa_free_task(t: WaTask) {
    match t.kind {
        WaKind::WorkApp { elf, .. } => crate::loader::free_task_elf(elf),
        WaKind::Peer { space, .. } => crate::paging::task_space_free(&space),
    }
}

#[cfg(feature = "workapp-smp2")]
fn wa_run_slice(t: &mut WaTask) -> S6Slice {
    let cpu = crate::percpu::id();
    let cpu_tag = (cpu as u8) + 1;
    if t.last_cpu != 0 && t.last_cpu != cpu_tag {
        t.migrations += 1;
    }
    t.last_cpu = cpu_tag;
    t.cpu_slices[cpu.min(1)] += 1;

    let asid = crate::asidgen::switch_to(&mut t.slot);
    let space = match &t.kind {
        WaKind::WorkApp { elf, .. } => &elf.space,
        WaKind::Peer { space, .. } => space,
    };
    let ttbr = crate::paging::task_ttbr0(space, asid);
    crate::el0::install_task(t.frame.elr, t.frame.sp_el0, ttbr);
    if !crate::el0::is_active() {
        crate::asidgen::release_cpu();
        return S6Slice::Exited;
    }
    S6_PREEMPTED.store(0, Ordering::SeqCst);
    S6_PREEMPT_ARMED.store(1, Ordering::SeqCst);
    unsafe {
        crate::exception::eret_to_el0_frame_ttbr(&t.frame, ttbr);
    }
    S6_PREEMPT_ARMED.store(0, Ordering::SeqCst);
    let was_preempted = S6_PREEMPTED.swap(0, Ordering::SeqCst) != 0;
    crate::asidgen::release_cpu();
    crate::paging::switch_ttbr0_no_tlbi(crate::paging::kernel_ttbr0());

    if was_preempted {
        t.frame = unsafe { S6_SAVED_FRAME[cpu] };
        t.preempts += 1;
        WA_CPU_PREEMPTS[cpu.min(1)].fetch_add(1, Ordering::SeqCst);
        S6Slice::Preempted
    } else {
        let exited = !crate::el0::is_active();
        match &mut t.kind {
            WaKind::WorkApp { exit_status, .. } => {
                *exit_status = if exited { crate::syscall::last_exit_status() } else { u64::MAX };
            }
            WaKind::Peer { data, magic, ok, .. } => {
                let base = crate::paging::frame_cpu_va(*data) as *const u64;
                let (got_magic, iters, got_x28, corrupt) = unsafe {(
                    core::ptr::read_volatile(base.add(0)),
                    core::ptr::read_volatile(base.add(1)),
                    core::ptr::read_volatile(base.add(2)),
                    core::ptr::read_volatile(base.add(3)),
                )};
                *ok = exited && got_magic == *magic && iters >= 1 && got_x28 == magic.rotate_left(17) && corrupt == 0;
            }
        }
        S6Slice::Exited
    }
}

#[cfg(feature = "workapp-smp2")]
fn wa_worker_loop(freq: u64) {
    let cpu = crate::percpu::id().min(1);
    let tasks = unsafe { &mut *core::ptr::addr_of_mut!(WA_TASKS) };
    let t0 = crate::timer::cntpct();
    let timeout = freq.saturating_mul(15);
    while WA_DONE_COUNT.load(Ordering::SeqCst) < WA_NTASKS as u64 {
        if crate::timer::cntpct().wrapping_sub(t0) > timeout {
            break;
        }
        // Staged placement: hide /workapp from the core that must not run it yet.
        let stage = WA_APP_STAGE.load(Ordering::SeqCst);
        let app_id = WA_APP_ID.load(Ordering::SeqCst);
        let skip = if app_id != u64::MAX && ((stage == 0 && cpu == 1) || (stage == 1 && cpu == 0)) {
            Some(app_id as usize)
        } else {
            None
        };
        if let Some(id) = crate::runq::pick_skipping(skip) {
            let is_app = app_id == id as u64;
            let outcome = if let Some(t) = tasks
                .iter_mut()
                .find(|x| x.as_ref().map(|y| y.id) == Some(id))
                .and_then(|x| x.as_mut())
            {
                wa_run_slice(t)
            } else {
                S6Slice::Exited
            };
            // Advance the placement stage before the app becomes pickable again.
            if is_app && matches!(outcome, S6Slice::Preempted) {
                if stage == 0 && cpu == 0 {
                    WA_APP_STAGE.store(1, Ordering::SeqCst);
                } else if stage == 1 && cpu == 1 {
                    WA_APP_STAGE.store(2, Ordering::SeqCst);
                }
            }
            match outcome {
                S6Slice::Preempted => {
                    crate::runq::put(id, false);
                }
                S6Slice::Exited => {
                    crate::runq::put(id, true);
                    WA_DONE_COUNT.fetch_add(1, Ordering::SeqCst);
                }
            }
        } else {
            core::hint::spin_loop();
        }
    }
}

#[cfg(feature = "workapp-smp2")]
fn cpu1_workapp_smp2() {
    let freq = cntfrq().max(1);
    crate::timer::init_with_div(500);
    WA_CPU1_READY.store(1, Ordering::SeqCst);
    let t0 = crate::timer::cntpct();
    while WA_GO.load(Ordering::SeqCst) == 0 {
        if crate::timer::cntpct().wrapping_sub(t0) > freq * 4 {
            crate::timer::stop();
            WA_CPU1_DONE.store(1, Ordering::SeqCst);
            return;
        }
        core::hint::spin_loop();
    }
    wa_worker_loop(freq);
    crate::timer::stop();
    WA_CPU1_DONE.store(1, Ordering::SeqCst);
}

#[cfg(feature = "workapp-smp2")]
pub fn observe_workapp_smp2() -> bool {
    let freq = cntfrq().max(1);
    crate::runq::reset();
    WA_CPU1_READY.store(0, Ordering::SeqCst);
    WA_GO.store(0, Ordering::SeqCst);
    WA_DONE_COUNT.store(0, Ordering::SeqCst);
    WA_CPU1_DONE.store(0, Ordering::SeqCst);
    WA_CPU_PREEMPTS[0].store(0, Ordering::SeqCst);
    WA_CPU_PREEMPTS[1].store(0, Ordering::SeqCst);
    WA_APP_STAGE.store(0, Ordering::SeqCst);
    WA_APP_ID.store(u64::MAX, Ordering::SeqCst);

    if !crate::fat::mounted() {
        line(format_args!("smp: workapp missed (fat not mounted)"));
        return false;
    }
    let Some(bytes) = crate::workapp::read_slot() else {
        line(format_args!("smp: workapp missed (read_slot)"));
        return false;
    };
    let elf_len = bytes.len();

    // Snapshot physical frame usage before allocating task spaces and ELF frames.
    let frames_before = crate::frame::allocated_frames();

    // ~2 ms CNTP ticks on both cores (also enables EL0PCTEN for /workapp).
    crate::timer::init_with_div(500);
    let iv = crate::timer::interval_ticks().max(1000);
    let peer_dur = iv.saturating_mul(4).saturating_add(iv / 2);

    let tasks = unsafe { &mut *core::ptr::addr_of_mut!(WA_TASKS) };
    tasks[0] = make_wa_workapp_task(&bytes);
    if let Some(t) = tasks[0].as_ref() {
        WA_APP_ID.store(t.id as u64, Ordering::SeqCst);
    }
    drop(bytes);
    if tasks[0].is_none() {
        crate::timer::stop();
        line(format_args!("smp: workapp missed (load elf)"));
        return false;
    }
    for p in 0..2usize {
        tasks[1 + p] = make_wa_peer_task(p, WA_PEER_MAGICS[p], peer_dur);
        if tasks[1 + p].is_none() {
            crate::timer::stop();
            for slot in tasks.iter_mut() {
                if let Some(t) = slot.take() { wa_free_task(t); }
            }
            line(format_args!("smp: workapp missed (alloc peer {p})"));
            return false;
        }
    }

    line(format_args!("smp: workapp go cpu0+cpu1 elf={elf_len} tasks={WA_NTASKS}"));
    let b = unsafe { &*core::ptr::addr_of!(BLOCK) };
    b.workapp_go.store(1, Ordering::SeqCst);
    unsafe { asm!("dsb ish", "sev", options(nostack)) };

    let t0 = crate::timer::cntpct();
    while WA_CPU1_READY.load(Ordering::SeqCst) == 0 {
        if crate::timer::cntpct().wrapping_sub(t0) > freq * 4 {
            crate::timer::stop();
            for slot in tasks.iter_mut() {
                if let Some(t) = slot.take() { wa_free_task(t); }
            }
            line(format_args!("smp: workapp missed (cpu1 not ready)"));
            return false;
        }
        core::hint::spin_loop();
    }

    let ticks0_before = crate::timer::cpu_tick_count(0);
    let ticks1_before = crate::timer::cpu_tick_count(1);
    WA_GO.store(1, Ordering::SeqCst);
    unsafe { asm!("dsb ish", "sev", options(nostack)) };

    wa_worker_loop(freq);
    crate::timer::stop();

    let t1 = crate::timer::cntpct();
    while WA_CPU1_DONE.load(Ordering::SeqCst) == 0 {
        if crate::timer::cntpct().wrapping_sub(t1) > freq * 4 {
            break;
        }
        core::hint::spin_loop();
    }

    let dt0 = crate::timer::cpu_tick_count(0).saturating_sub(ticks0_before);
    let dt1 = crate::timer::cpu_tick_count(1).saturating_sub(ticks1_before);
    let p0 = WA_CPU_PREEMPTS[0].load(Ordering::SeqCst);
    let p1 = WA_CPU_PREEMPTS[1].load(Ordering::SeqCst);
    let viol = crate::runq::violations();

    let mut wa_c0 = 0u64;
    let mut wa_c1 = 0u64;
    let mut wa_preempts = 0u64;
    let mut wa_migrations = 0u64;
    let mut wa_exit = u64::MAX;
    let mut peer_c0 = 0u64;
    let mut peer_c1 = 0u64;
    let mut peer_done = 0u64;
    let mut peer_migrations = 0u64;

    for slot in tasks.iter_mut() {
        if let Some(t) = slot.take() {
            match &t.kind {
                WaKind::WorkApp { exit_status, .. } => {
                    wa_c0 = t.cpu_slices[0];
                    wa_c1 = t.cpu_slices[1];
                    wa_preempts = t.preempts;
                    wa_migrations = t.migrations;
                    wa_exit = *exit_status;
                }
                WaKind::Peer { ok, .. } => {
                    peer_c0 += t.cpu_slices[0];
                    peer_c1 += t.cpu_slices[1];
                    peer_migrations += t.migrations;
                    if *ok { peer_done += 1; }
                }
            }
            wa_free_task(t);
        }
    }

    let frames_after = crate::frame::allocated_frames();
    let frame_leaks = frames_after.saturating_sub(frames_before);
    let (hm0, hm1) = crate::vfs::handle_masks();
    let handle_leaks = (hm0.count_ones() + hm1.count_ones()) as u64;
    let workout_bytes = crate::fat::read_file("/workout", 1024).map(|v| v.len()).unwrap_or(0);
    let tmp_gone = !crate::fat::has_name("/worktmp");
    let tot_migrations = wa_migrations + peer_migrations;

    line(format_args!(
        "smp: workapp run cpu0={wa_c0} cpu1={wa_c1} preempts={wa_preempts} migrations={wa_migrations} exit={wa_exit} peer_cpu0={peer_c0} peer_cpu1={peer_c1} peer_done={peer_done}/2"
    ));
    line(format_args!(
        "smp: workapp check preempt0={p0} preempt1={p1} migrations={tot_migrations} workout={workout_bytes} tmp={} frame_leaks={frame_leaks} handle_leaks={handle_leaks} viol={viol}",
        if tmp_gone { "gone" } else { "left" }
    ));

    let ok = wa_exit == 0
        && (wa_c0 + wa_c1) >= 1
        && peer_done == 2
        && (wa_c0 + peer_c0) >= 1
        && (wa_c1 + peer_c1) >= 1
        && p0 >= 1
        && p1 >= 1
        && tot_migrations >= 1
        // ADR-119: /workapp itself must have run on both cores and migrated.
        && wa_c0 >= 1
        && wa_c1 >= 1
        && wa_migrations >= 1
        && workout_bytes == WA_WORKOUT_GOLDEN_LEN
        && tmp_gone
        && frame_leaks == 0
        && handle_leaks == 0
        && viol == 0;

    if ok && !cfg!(feature = "workapp-smp2-no-preempt") {
        line(format_args!(
            "smp: ok cpu0+cpu1 workapp runq=shared io_lock=spin preempt=irq workout=447 leaks=0 viol=0"
        ));
        true
    } else if p0 == 0 && p1 == 0 {
        line(format_args!(
            "smp: workapp missed no-preempt preempt0={p0} preempt1={p1} ticks0={dt0} ticks1={dt1}"
        ));
        false
    } else {
        line(format_args!(
            "smp: workapp missed app_cpu0={wa_c0} app_cpu1={wa_c1} app_migrations={wa_migrations} stage={}",
            WA_APP_STAGE.load(Ordering::SeqCst)
        ));
        false
    }
}
