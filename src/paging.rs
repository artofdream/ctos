//! Identity map + EL1 MMU + 4 KiB map/unmap window (FR-09 / M7),
//! heap NX (ADR-012), linker-stack guards (ADR-014), and the RO+NX
//! text/data split (ADR-015).
//!
//! After `exception::init` the CPU is at EL1. This module installs a
//! 39-bit / 4 KiB / three-level TTBR0 table: a 1 GiB L1 Device-nGnRnE + XN
//! block for MMIO, an L2 (and **one L3 per straddling 2 MiB**) identity of
//! virt RAM so `.text`/`.rodata` are RO+X, `.data`/`.bss`/live linker
//! stacks are RW+NX, and `__kernel_end`…RAM-end is PXN, plus one L2/L3
//! window at `MAP_WINDOW`. See ADR-008, ADR-012, ADR-014, ADR-015.
//!
//! A single shared L3 cannot describe two 2 MiB blocks. When
//! `__data_start` leaves the first RAM 2 MiB, KERNEL_TEXT and `.data`
//! need distinct L3 tables. The user TTBR0 (`L1_USER`) maps every 2 MiB
//! that holds kernel text or the exception stack — not only the first
//! RAM block. ASID isolation (`src/asid.rs`) uses a second L1 with `nG`
//! probe pages and does **not** `TLBI VMALLE1` on the switch.
//!
//! TTBR1 (ADR-016 first cut + ADR-017 exec mile + ADR-018 split) is
//! enabled with the same 39-bit T1SZ. One kernel-private page lives at
//! `TTBR1_PRIV` (EL1 RW, EL0 none). `L1_HIGH[1]` points at a **clone**
//! of the identity RAM tables (`L2_HIGH_RAM`) so EL1 can fetch `.text`
//! at `identity + TTBR1_BASE` after an identity page is unmapped.
//! `VBAR_EL1` is moved to that high alias after the MMU is on. One
//! dedicated identity text page (`__ident_tear_*`) is then unmapped
//! from TTBR0 (kernel + user). After a high-VA jump of the post-MMU
//! continuation, the rest of that dedicated identity text *range*
//! (16 KiB) is unmapped too ([ADR-019](../docs/03-adr/ADR-019-identity-text-range-tear.md)).
//! [ADR-020](../docs/03-adr/ADR-020-identity-fnptr-reloc.md) then
//! rewrites rustc vtable / fn-pointer words in `.rodata` to TTBR1
//! aliases and unmaps live identity `.text` after the `_start` page.
//! [ADR-025](../docs/03-adr/ADR-025-identity-rodata-tear.md) rewrites
//! identity pointers *to* `.rodata` and unmaps identity `.rodata`.
//! [ADR-037](../docs/03-adr/ADR-037-identity-data-tear.md) rewrites
//! identity pointers *into* `.data`/`.bss`/linker stacks, relocates SP
//! to the high twin, then unmaps those identity pages. [ADR-038](../docs/03-adr/ADR-038-identity-heap-tear.md)
//! installs `GlobalAlloc` at the TTBR1 alias and unmaps the identity
//! heap pool. `_start` and the QEMU `-kernel` load stay at
//! `0x4008_0000`. PAN enable stays Planned
//! ([ADR-026](../docs/03-adr/ADR-026-pan-capability.md) on `-cpu
//! cortex-a57`). Not a DTB walker. Not Raspberry Pi. Not
//! “EL0 isolated.” Not “the kernel moved.”

use core::fmt::Write;
use core::ptr::{addr_of, addr_of_mut};
use spin::Mutex;

use crate::frame;
use crate::uart;

/// Dedicated VA window for 4 KiB map/unmap. Third GiB — not identity RAM.
pub const MAP_WINDOW: u64 = 0x8000_0000;
/// Map-window size (one L2 / 512 × 4 KiB). Guest loader PT_LOAD must fit.
pub const MAP_WINDOW_SIZE: u64 = 512 * 4096;
/// EL0 trampoline page in the map window (UXN-clear, PXN).
pub const EL0_PAGE: u64 = MAP_WINDOW + 2 * 4096;
/// Spare EL0-RW NX stack page for the A3 guest loader (after ASID probe VAs).
pub const LOADER_STACK_VA: u64 = MAP_WINDOW + 7 * 4096;
/// Linker / `-kernel` TEXT_OFFSET on virt (`0x4008_0000`).
pub const KERNEL_TEXT: u64 = 0x4008_0000;
/// ASID programmed into user TTBR0. Not a claim that ASID isolation works.
pub const USER_ASID: u64 = 1;
/// Second ASID for the dual-table isolation probe (ADR-013). Not PAN.
pub const ASID_ISO_B: u64 = 2;
/// Map-window VA mapped to different PAs under ASID 1 vs ASID 2 (`nG`).
pub const ASID_DUAL_VA: u64 = MAP_WINDOW + 5 * 4096;
/// Map-window VA mapped only under ASID 1. ASID 2 must fault (stale = fail).
pub const ASID_CONFLICT_VA: u64 = MAP_WINDOW + 6 * 4096;
/// First VA of the TTBR1 / high-half window (T1SZ=25, 39-bit).
pub const TTBR1_BASE: u64 = 0xFFFF_FF80_0000_0000;
/// Add this to a TTBR0 identity VA to get the TTBR1 RAM alias (ADR-017).
pub const TTBR1_OFFSET: u64 = TTBR1_BASE;
/// Kernel-private page in TTBR1 (EL1 RW, EL0 none). Not a relocated kernel.
pub const TTBR1_PRIV: u64 = TTBR1_BASE;
/// 39-bit input address mask (T0SZ = T1SZ = 25).
const VA_IA_MASK: u64 = (1u64 << 39) - 1;
/// nG (not global): TLB entry is ASID-tagged. Global entries ignore ASID.
const DESC_NG: u64 = 1 << 11;
const WINDOW_PAGES: u64 = 512;
const PAGE: u64 = 4096;
const L2_BLOCK: u64 = 1 << 21;
/// Enough L3s for image straddles + guard splits on a multi-block layout.
const L3_KERNEL_CAP: usize = 16;
/// User TTBR0 L3s: text and exception-stack blocks that are not uniform L2.
const L3_USER_CAP: usize = 8;

const DESC_VALID: u64 = 1 << 0;
const DESC_TABLE: u64 = 1 << 1;
const DESC_AF: u64 = 1 << 10;
const DESC_SH_INNER: u64 = 0b11 << 8;
const DESC_SH_OUTER: u64 = 0b10 << 8;
const DESC_UXN: u64 = 1 << 54;
const DESC_PXN: u64 = 1 << 53;
/// AP[2:1] = 0b10: EL1 read-only, EL0 no data access.
const DESC_AP_RO: u64 = 1 << 7;
/// AP[1]: EL0 may access the page (with AP[2] clear → EL0 RW).
const DESC_AP_EL0: u64 = 1 << 6;

const ATTR_DEVICE: u64 = 0;
const ATTR_NORMAL: u64 = 1;

const MAIR: u64 = 0x00 | (0xFF << 8);

const TCR_T0SZ: u64 = 25;
const TCR_IRGN0_WBWA: u64 = 0b01 << 8;
const TCR_ORGN0_WBWA: u64 = 0b01 << 10;
const TCR_SH0_INNER: u64 = 0b11 << 12;
const TCR_T1SZ: u64 = 25 << 16;
const TCR_IRGN1_WBWA: u64 = 0b01 << 24;
const TCR_ORGN1_WBWA: u64 = 0b01 << 26;
const TCR_SH1_INNER: u64 = 0b11 << 28;
/// TG1 = 4 KiB (`0b10`). TG1 `0b00` is a *reserved* encoding (TG1 differs
/// from TG0: 01=16K, 10=4K, 11=64K). QEMU TCG sanitises reserved TG1 to 4K,
/// so the TTBR1 alias worked there; real Graviton3 under KVM picked another
/// granule and every high-VA fetch faulted (ADR-085 run 3, 2026-09-26:
/// recursive abort at high VBAR+0x200). Explicit 4K is identical on TCG.
const TCR_TG1_4K: u64 = 0b10 << 30;
/// Set = TTBR1 walks disabled. We leave this clear (ADR-016).
const TCR_EPD1: u64 = 1 << 23;
const TCR_IPS_40: u64 = 0b010 << 32;

const SCTLR_M: u64 = 1 << 0;
const SCTLR_C: u64 = 1 << 2;
const SCTLR_SA: u64 = 1 << 3;
const SCTLR_I: u64 = 1 << 12;
/// Writable pages are treated as XN. Safe only after text is RO (ADR-015).
const SCTLR_WXN: u64 = 1 << 19;

const PROBE_MAGIC: u64 = 0x4354_4F53; // "CTOS"

/// `spin::Mutex` prefixes an atomic, so tables cannot live inside it
/// (TTBR0 / table descriptors must be 4 KiB-aligned). ADR-103: the
/// storage lives in the private `tables` module; writers need a
/// `TablesGuard` from `lock_tables()`.
#[derive(Clone, Copy)]
#[repr(C, align(4096))]
struct Table {
    entries: [u64; 512],
}

const fn empty_table() -> Table {
    Table { entries: [0; 512] }
}

/// ADR-103 (S3): page-table storage is private to this module. Every
/// function that hands out a writable slot or allocates / clears a table
/// takes `&mut TablesGuard`, and the only way to get one is
/// [`lock_tables`] (spin lock + IRQs masked while held). Taking a table's
/// physical address needs no guard (it writes nothing).
mod tables {
    use super::*;

static mut L1: Table = empty_table();
static mut L2: Table = empty_table();
static mut L3: Table = empty_table();
/// L2 for the RAM GiB (`0x4000_0000`). Replaces the M7 executable L1 block.
static mut L2_RAM: Table = empty_table();
/// One L3 per kernel 2 MiB that is not a uniform L2 block (straddle or guard).
static mut L3_KERNEL: [Table; L3_KERNEL_CAP] = [empty_table(); L3_KERNEL_CAP];
static mut L3_KERNEL_USED: usize = 0;
/// User TTBR0 L1 (ADR-013 mile). Omits kernel `.data` / `.bss` / heap.
static mut L1_USER: Table = empty_table();
static mut L2_USER: Table = empty_table();
static mut L3_USER: [Table; L3_USER_CAP] = [empty_table(); L3_USER_CAP];
static mut L3_USER_USED: usize = 0;
/// ASID-B tables: same MMIO + RAM L2 as the kernel, own map-window L2/L3.
static mut L1_ASID_B: Table = empty_table();
static mut L2_ASID_B: Table = empty_table();
static mut L3_ASID_B: Table = empty_table();
/// TTBR1 L1/L2/L3 for the kernel-private high page (ADR-016 first cut).
/// L1_HIGH[1] points at `L2_HIGH_RAM` (clone of identity RAM, ADR-018).
static mut L1_HIGH: Table = empty_table();
static mut L2_HIGH: Table = empty_table();
static mut L3_HIGH: Table = empty_table();
/// Independent RAM L2/L3 for TTBR1 so unmap-identity does not drop high.
static mut L2_HIGH_RAM: Table = empty_table();
static mut L3_HIGH_RAM: [Table; L3_KERNEL_CAP] = [empty_table(); L3_KERNEL_CAP];
static mut L3_HIGH_RAM_USED: usize = 0;

    /// Token held inside the `TABLES` mutex. Private field: only this
    /// module can build one, so a `TablesGuard` exists only via the lock.
    pub(super) struct Token(());
    static TABLES: Mutex<Token> = Mutex::new(Token(()));

    /// Proof that page-table mutation is serialized, with DAIF.I masked for
    /// its lifetime. `_g` is `None` only during single-core pre-MMU
    /// `paging::init()`, before `SCTLR_EL1.M` enables Normal cacheable memory.
    pub(super) struct TablesGuard {
        _g: Option<spin::MutexGuard<'static, Token>>,
        daif: u64,
    }

    impl Drop for TablesGuard {
        fn drop(&mut self) {
            unsafe { core::arch::asm!("msr daif, {d}", d = in(reg) self.daif, options(nomem, nostack)) };
        }
    }

    /// Mask IRQs, then take the page-table lock.
    pub(super) fn lock_tables() -> TablesGuard {
        let daif: u64;
        unsafe {
            core::arch::asm!("mrs {d}, daif", "msr daifset, #2", d = out(reg) daif, options(nomem, nostack));
        }
        TablesGuard { _g: Some(TABLES.lock()), daif }
    }

    /// Mask IRQs without touching `TABLES` (`spin::Mutex`) for single-core
    /// pre-MMU boot (`SCTLR_EL1.M == 0`), where Device-nGnRnE exclusive
    /// stores (`stlxrb`) fail forever on real arm64 hardware under KVM.
    ///
    /// # Safety
    /// Caller must run exclusively on core 0 before any secondary core is
    /// started and before `SCTLR_EL1.M` is enabled.
    pub(super) unsafe fn lock_tables_pre_mmu() -> TablesGuard {
        let daif: u64;
        core::arch::asm!("mrs {d}, daif", "msr daifset, #2", d = out(reg) daif, options(nomem, nostack));
        TablesGuard { _g: None, daif }
    }

    pub(super) unsafe fn clear_kernel_roots(_g: &mut TablesGuard) {
        addr_of_mut!(L1.entries).write([0; 512]);
        addr_of_mut!(L2.entries).write([0; 512]);
        addr_of_mut!(L3.entries).write([0; 512]);
        addr_of_mut!(L2_RAM.entries).write([0; 512]);
        L3_KERNEL_USED = 0;
        L3_USER_USED = 0;
        L3_HIGH_RAM_USED = 0;
    }

    pub(super) unsafe fn clear_high_roots(_g: &mut TablesGuard) {
        addr_of_mut!(L1_HIGH.entries).write([0; 512]);
        addr_of_mut!(L2_HIGH.entries).write([0; 512]);
        addr_of_mut!(L3_HIGH.entries).write([0; 512]);
    }

    pub(super) unsafe fn clear_high_ram(_g: &mut TablesGuard) {
        addr_of_mut!(L2_HIGH_RAM.entries).write([0; 512]);
        L3_HIGH_RAM_USED = 0;
    }

    pub(super) unsafe fn clear_user_roots(_g: &mut TablesGuard) {
        addr_of_mut!(L1_USER.entries).write([0; 512]);
        addr_of_mut!(L2_USER.entries).write([0; 512]);
        L3_USER_USED = 0;
    }

    pub(super) unsafe fn clear_asid_b_roots(_g: &mut TablesGuard) {
        addr_of_mut!(L1_ASID_B.entries).write([0; 512]);
        addr_of_mut!(L2_ASID_B.entries).write([0; 512]);
        addr_of_mut!(L3_ASID_B.entries).write([0; 512]);
    }

pub(super) fn l1_pa() -> u64 {
    identity_pa(addr_of!(L1) as usize as u64)
}

pub(super) fn l2_pa() -> u64 {
    identity_pa(addr_of!(L2) as usize as u64)
}

pub(super) fn l3_pa() -> u64 {
    identity_pa(addr_of!(L3) as usize as u64)
}

pub(super) fn l2_ram_pa() -> u64 {
    identity_pa(addr_of!(L2_RAM) as usize as u64)
}

pub(super) fn l3_kernel_pa(i: usize) -> u64 {
    unsafe { identity_pa(addr_of!(L3_KERNEL[i]) as usize as u64) }
}

pub(super) fn l1_user_pa() -> u64 {
    identity_pa(addr_of!(L1_USER) as usize as u64)
}

pub(super) fn l2_user_pa() -> u64 {
    identity_pa(addr_of!(L2_USER) as usize as u64)
}

pub(super) fn l3_user_pa(i: usize) -> u64 {
    unsafe { identity_pa(addr_of!(L3_USER[i]) as usize as u64) }
}

pub(super) fn l1_asid_b_pa() -> u64 {
    identity_pa(addr_of!(L1_ASID_B) as usize as u64)
}

pub(super) fn l2_asid_b_pa() -> u64 {
    identity_pa(addr_of!(L2_ASID_B) as usize as u64)
}

pub(super) fn l3_asid_b_pa() -> u64 {
    identity_pa(addr_of!(L3_ASID_B) as usize as u64)
}

pub(super) fn l1_high_pa() -> u64 {
    identity_pa(addr_of!(L1_HIGH) as usize as u64)
}

pub(super) fn l2_high_pa() -> u64 {
    identity_pa(addr_of!(L2_HIGH) as usize as u64)
}

pub(super) fn l3_high_pa() -> u64 {
    identity_pa(addr_of!(L3_HIGH) as usize as u64)
}

pub(super) fn l2_high_ram_pa() -> u64 {
    identity_pa(addr_of!(L2_HIGH_RAM) as usize as u64)
}

pub(super) fn l3_high_ram_pa(i: usize) -> u64 {
    unsafe { identity_pa(addr_of!(L3_HIGH_RAM[i]) as usize as u64) }
}

pub(super) unsafe fn l1_slot(_g: &mut TablesGuard, i: usize) -> *mut u64 {
    addr_of_mut!(L1.entries).cast::<u64>().add(i)
}

pub(super) unsafe fn l2_slot(_g: &mut TablesGuard, i: usize) -> *mut u64 {
    addr_of_mut!(L2.entries).cast::<u64>().add(i)
}

pub(super) unsafe fn l3_slot(_g: &mut TablesGuard, i: usize) -> *mut u64 {
    addr_of_mut!(L3.entries).cast::<u64>().add(i)
}

pub(super) unsafe fn l2_ram_slot(_g: &mut TablesGuard, i: usize) -> *mut u64 {
    addr_of_mut!(L2_RAM.entries).cast::<u64>().add(i)
}

pub(super) unsafe fn l1_user_slot(_g: &mut TablesGuard, i: usize) -> *mut u64 {
    addr_of_mut!(L1_USER.entries).cast::<u64>().add(i)
}

pub(super) unsafe fn l2_user_slot(_g: &mut TablesGuard, i: usize) -> *mut u64 {
    addr_of_mut!(L2_USER.entries).cast::<u64>().add(i)
}

pub(super) unsafe fn l1_asid_b_slot(_g: &mut TablesGuard, i: usize) -> *mut u64 {
    addr_of_mut!(L1_ASID_B.entries).cast::<u64>().add(i)
}

pub(super) unsafe fn l2_asid_b_slot(_g: &mut TablesGuard, i: usize) -> *mut u64 {
    addr_of_mut!(L2_ASID_B.entries).cast::<u64>().add(i)
}

pub(super) unsafe fn l3_asid_b_slot(_g: &mut TablesGuard, i: usize) -> *mut u64 {
    addr_of_mut!(L3_ASID_B.entries).cast::<u64>().add(i)
}

pub(super) unsafe fn l1_high_slot(_g: &mut TablesGuard, i: usize) -> *mut u64 {
    addr_of_mut!(L1_HIGH.entries).cast::<u64>().add(i)
}

pub(super) unsafe fn l2_high_slot(_g: &mut TablesGuard, i: usize) -> *mut u64 {
    addr_of_mut!(L2_HIGH.entries).cast::<u64>().add(i)
}

pub(super) unsafe fn l3_high_slot(_g: &mut TablesGuard, i: usize) -> *mut u64 {
    addr_of_mut!(L3_HIGH.entries).cast::<u64>().add(i)
}

pub(super) unsafe fn l2_high_ram_slot(_g: &mut TablesGuard, i: usize) -> *mut u64 {
    addr_of_mut!(L2_HIGH_RAM.entries).cast::<u64>().add(i)
}

pub(super) unsafe fn alloc_kernel_l3(_g: &mut TablesGuard) -> Option<u64> {
    let n = L3_KERNEL_USED;
    if n >= L3_KERNEL_CAP {
        return None;
    }
    L3_KERNEL_USED = n + 1;
    addr_of_mut!(L3_KERNEL[n].entries).write([0; 512]);
    Some(l3_kernel_pa(n))
}

pub(super) unsafe fn alloc_high_ram_l3(_g: &mut TablesGuard) -> Option<u64> {
    let n = L3_HIGH_RAM_USED;
    if n >= L3_KERNEL_CAP {
        return None;
    }
    L3_HIGH_RAM_USED = n + 1;
    addr_of_mut!(L3_HIGH_RAM[n].entries).write([0; 512]);
    Some(l3_high_ram_pa(n))
}

pub(super) unsafe fn alloc_user_l3(_g: &mut TablesGuard) -> Option<u64> {
    let n = L3_USER_USED;
    if n >= L3_USER_CAP {
        return None;
    }
    L3_USER_USED = n + 1;
    addr_of_mut!(L3_USER[n].entries).write([0; 512]);
    Some(l3_user_pa(n))
}
}
use tables::{lock_tables, lock_tables_pre_mmu, TablesGuard};
#[allow(unused_imports)]
use tables::*;

static USER_MAP_OK: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);
static TTBR1_OK: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);
static HIGH_ALIAS_OK: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);
static HIGH_SPLIT_OK: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);
static IDENTITY_TEAR_OK: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);
static IDENTITY_RANGE_OK: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);
static IDENTITY_RELOC_OK: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);
static IDENTITY_LIVE_OK: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);
static IDENTITY_RODATA_OK: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);
static IDENTITY_DATA_OK: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);
static IDENTITY_HEAP_OK: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);
static IDENTITY_RAM_OK: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);
/// ADR-088: device MMIO reached through TTBR1 Device blocks (not identity).
/// Read directly (not `load_flag`): the UART reads it on every access,
/// including while `TABLES` is held, and it only flips after MMU-on.
static MMIO_HIGH_OK: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);
/// ADR-088: identity MMIO L1 block (I1) cleared from kernel / ASID-B TTBR0.
static IDENTITY_MMIO_OK: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);
/// ADR-087: low RAM / image padding tail / pre-heap frames unmapped.
static IDENTITY_LEFT_OK: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);
static TORN_LOW_PAGES: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);
static TORN_TAIL_PAGES: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);
static TORN_KEND_PAGES: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);
static TORN_TEXT_PAGES: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);
static TORN_LIVE_PAGES: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);
static TORN_RODATA_PAGES: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);
static RELOC_COUNT: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);
static RODATA_RELOC_COUNT: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);
static DATA_RELOC_COUNT: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);
static TORN_DATA_PAGES: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);
static HEAP_RELOC_COUNT: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);
static TORN_HEAP_PAGES: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);
static TORN_RAM_PAGES: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);

unsafe extern "C" {
    static __text_end: u8;
    static __rodata_start: u8;
    static __rodata_end: u8;
    static __data_start: u8;
    static __data_end: u8;
    static __ident_tear_start: u8;
    static __ident_tear_end: u8;
}

/// First byte past `.text` (page-aligned). Live identity tear stops here.
pub fn text_end() -> u64 {
    identity_pa(core::ptr::addr_of!(__text_end) as usize as u64)
}

/// First byte of `.rodata` (page-aligned; equals `text_end` after ADR-020).
pub fn rodata_start() -> u64 {
    identity_pa(core::ptr::addr_of!(__rodata_start) as usize as u64)
}

/// First byte past the explicit `.rodata` section (not page-aligned).
#[allow(dead_code)]
pub fn rodata_end() -> u64 {
    identity_pa(core::ptr::addr_of!(__rodata_end) as usize as u64)
}

/// First byte of `.data` (page-aligned). `.text`/`.rodata` end here.
pub fn data_start() -> u64 {
    identity_pa(core::ptr::addr_of!(__data_start) as usize as u64)
}

/// First byte past `.data`.
pub fn data_end() -> u64 {
    identity_pa(core::ptr::addr_of!(__data_end) as usize as u64)
}

/// Dedicated identity text page unmapped after high VBAR (ADR-018).
/// `_start` at `KERNEL_TEXT` stays mapped.
pub fn ident_tear_page() -> u64 {
    identity_pa(core::ptr::addr_of!(__ident_tear_start) as usize as u64)
}

/// Byte past the dedicated tear range (16 KiB / 4 pages on this cut).
pub fn ident_tear_end() -> u64 {
    identity_pa(core::ptr::addr_of!(__ident_tear_end) as usize as u64)
}

/// First byte past the documented boot stub page (`_start` + vectors).
pub fn boot_stub_end() -> u64 {
    KERNEL_TEXT + PAGE
}

/// Current PC via `ADR`. After the ADR-019 jump this is a TTBR1 VA.
#[allow(dead_code)]
pub fn current_pc() -> u64 {
    let pc: u64;
    unsafe {
        core::arch::asm!(
            "adr {p}, 1f",
            "1:",
            p = out(reg) pc,
            options(nomem, nostack, preserves_flags),
        );
    }
    pc
}

/// True when this function's `ADR` lands in the TTBR1 window.
#[allow(dead_code)]
pub fn pc_is_high() -> bool {
    is_high_va(current_pc())
}

/// Identity VA is in the torn live `.text` range or the dedicated tear pages.
#[allow(dead_code)]
pub fn is_torn_identity_va(va: u64) -> bool {
    let ia = identity_pa(va);
    let page = ia & !0xfff;
    if page == KERNEL_TEXT {
        return false;
    }
    let lo = ident_tear_page();
    let hi = ident_tear_end();
    if page >= lo && page < hi {
        return true;
    }
    if load_flag(&IDENTITY_LIVE_OK) {
        if page >= boot_stub_end() && page < text_end() {
            return true;
        }
    }
    if load_flag(&IDENTITY_RODATA_OK) {
        if page >= rodata_start() && page < ident_tear_page() {
            return true;
        }
    }
    if load_flag(&IDENTITY_DATA_OK) {
        let kend = frame::kernel_end();
        let kend_page = (kend + PAGE - 1) & !(PAGE - 1);
        if page >= data_start() && page < kend_page {
            return true;
        }
    }
    if load_flag(&IDENTITY_HEAP_OK) {
        let hlo = crate::heap::heap_pa();
        let hhi = crate::heap::heap_pa_end();
        if hlo != 0 && page >= hlo && page < hhi {
            return true;
        }
    }
    if load_flag(&IDENTITY_RAM_OK) {
        let rlo = crate::heap::heap_pa_end();
        let rhi = frame::pool_end();
        if rlo != 0 && rhi > rlo && page >= rlo && page < rhi {
            return true;
        }
    }
    if load_flag(&IDENTITY_MMIO_OK) && page < frame::VIRT_RAM_BASE {
        return true;
    }
    if load_flag(&IDENTITY_LEFT_OK) {
        for (lo, hi) in leftover_ranges() {
            if page >= lo && page < hi {
                return true;
            }
        }
    }
    false
}

/// How many identity `.text` pages after the boot stub were unmapped.
#[allow(dead_code)]
pub fn torn_text_pages() -> u64 {
    load_u64_flag(&TORN_TEXT_PAGES)
}

/// Branch to the TTBR1 alias of `ident` and do not return (ADR-019).
/// Call only after MMU + high VBAR. Stack / LR are unchanged (`BR`).
pub fn jump_high(ident: u64) -> ! {
    let high = if is_high_va(ident) {
        ident
    } else {
        to_high_va(ident)
    };
    unsafe {
        core::arch::asm!(
            "isb",
            "br {t}",
            t = in(reg) high,
            options(noreturn, nostack),
        );
    }
}

/// Call a rustc `fn()` through its high alias. Identity fn pointers
/// fault after the ADR-019 text-range tear.
#[allow(dead_code)]
pub fn invoke_high(f: fn()) {
    let high = to_high_va(f as usize as u64);
    let g: fn() = unsafe { core::mem::transmute(high) };
    g();
}


/// CPU VA for a page-table PA. After the high split, prefer the TTBR1
/// twin so identity `.bss` (where the tables live) can be torn (ADR-037).
fn table_cpu_va(pa: u64) -> u64 {
    let pa = identity_pa(pa);
    if high_split_ready() {
        to_high_va(pa)
    } else {
        pa
    }
}

/// CPU VA for a frame PA. After the high split (and after ADR-049 tears
/// leftover identity RAM), prefer the TTBR1 twin so callers do not touch
/// a torn identity VA.
#[allow(dead_code)]
pub fn frame_cpu_va(pa: u64) -> u64 {
    let pa = identity_pa(pa);
    if high_split_ready() {
        to_high_va(pa)
    } else {
        pa
    }
}

unsafe fn l3_write(_g: &mut TablesGuard, l3_pa: u64, index: usize, desc: u64) {
    core::ptr::write((table_cpu_va(l3_pa) as *mut u64).add(index), desc);
}

fn l1_block(pa: u64, attr: u64, exec: bool) -> u64 {
    let mut d = (pa & !((1u64 << 30) - 1)) | DESC_VALID | (attr << 2) | DESC_AF;
    if attr == ATTR_DEVICE {
        d |= DESC_SH_OUTER | DESC_UXN | DESC_PXN;
    } else {
        d |= DESC_SH_INNER;
        if !exec {
            d |= DESC_UXN | DESC_PXN;
        }
    }
    d
}

fn table_desc(pa: u64) -> u64 {
    (pa & !0xfff) | DESC_VALID | DESC_TABLE
}

/// 2 MiB L2 Normal block. `exec` clears PXN so EL1 can fetch (kernel text).
/// `writable` clears AP[2] so EL1 can store (data / stacks / heap).
fn l2_block(pa: u64, exec: bool, writable: bool) -> u64 {
    let mut d = (pa & !(L2_BLOCK - 1))
        | DESC_VALID
        | (ATTR_NORMAL << 2)
        | DESC_AF
        | DESC_SH_INNER
        | DESC_UXN;
    if !exec {
        d |= DESC_PXN;
    }
    if !writable {
        d |= DESC_AP_RO;
    }
    d
}

fn l3_page_flags(pa: u64, exec: bool, writable: bool) -> u64 {
    let mut d = (pa & !0xfff)
        | DESC_VALID
        | DESC_TABLE
        | (ATTR_NORMAL << 2)
        | DESC_SH_INNER
        | DESC_AF
        | DESC_UXN;
    if !exec {
        d |= DESC_PXN;
    }
    if !writable {
        d |= DESC_AP_RO;
    }
    d
}

/// Map-window pages are data-only (PXN). Not the heap — see `l3_page_flags`.
fn l3_page(pa: u64) -> u64 {
    l3_page_flags(pa, false, true)
}

#[allow(dead_code)]
fn align_up(addr: u64, align: u64) -> u64 {
    (addr + align - 1) & !(align - 1)
}

unsafe fn desc_at(table_pa: u64, index: usize) -> u64 {
    core::ptr::read((table_cpu_va(table_pa) as *const u64).add(index))
}

/// Drop the TTBR1 tag. Page-table and linker VAs are physical at identity.
#[allow(dead_code)]
pub fn identity_pa(va: u64) -> u64 {
    va & VA_IA_MASK
}

/// Identity VA → TTBR1 RAM alias. QEMU `-kernel` / `_start` stay low.
#[allow(dead_code)]
pub fn to_high_va(va: u64) -> u64 {
    identity_pa(va).wrapping_add(TTBR1_OFFSET)
}

/// True when `va` is in the TTBR1 window (T1SZ=25).
#[allow(dead_code)]
pub fn is_high_va(va: u64) -> bool {
    va >= TTBR1_BASE
}

/// Walk a 39-bit / 4 KiB table. Masks to the T0SZ/T1SZ input address so
/// a canonical high VA and its identity twin hit the same L1/L2/L3 slots.
fn walk_leaf(l1_table: u64, va: u64) -> Option<u64> {
    let ia = va & VA_IA_MASK;
    let l1i = ((ia >> 30) & 0x1ff) as usize;
    let l1e = unsafe { desc_at(l1_table, l1i) };
    if l1e & DESC_VALID == 0 {
        return None;
    }
    if l1e & DESC_TABLE == 0 {
        return Some(l1e);
    }
    let l2e = unsafe { desc_at(l1e & !0xfff, ((ia >> 21) & 0x1ff) as usize) };
    if l2e & DESC_VALID == 0 {
        return None;
    }
    if l2e & DESC_TABLE == 0 {
        return Some(l2e);
    }
    let l3e = unsafe { desc_at(l2e & !0xfff, ((ia >> 12) & 0x1ff) as usize) };
    if l3e & DESC_VALID == 0 {
        return None;
    }
    Some(l3e)
}

/// Walk kernel TTBR0. `Some(true)` = PXN set (EL1 must not execute).
#[allow(dead_code)] // hello W^X probe + `#[test_case]`.
pub fn pxn_for(va: u64) -> Option<bool> {
    let _g = lock_tables();
    walk_leaf(l1_pa(), va).map(|d| d & DESC_PXN != 0)
}

/// Walk kernel TTBR0. `Some(true)` = AP[2] set (EL1 read-only).
#[allow(dead_code)]
pub fn readonly_for(va: u64) -> Option<bool> {
    let _g = lock_tables();
    walk_leaf(l1_pa(), va).map(|d| d & DESC_AP_RO != 0)
}

#[allow(dead_code)]
pub fn is_executable(va: u64) -> bool {
    matches!(pxn_for(va), Some(false))
}

#[allow(dead_code)]
pub fn is_readonly(va: u64) -> bool {
    matches!(readonly_for(va), Some(true))
}

/// `false` if the walk hits an invalid descriptor (guard holes, unused RAM).
#[allow(dead_code)]
pub fn is_mapped(va: u64) -> bool {
    pxn_for(va).is_some()
}

/// Walk the user TTBR0 tables. Kernel `.data` must be absent.
#[allow(dead_code)]
pub fn user_mapped(va: u64) -> bool {
    let _g = lock_tables();
    walk_leaf(l1_user_pa(), va).is_some()
}

/// ADR-094 (G4): EL0 load/store permission for `va` in the **user** TTBR0.
/// `Some((readable, writable))` from the leaf AP bits (AP[1] = EL0 access,
/// AP[2] = read-only); `None` if `va` is unmapped in the user TTBR0. An
/// execute-only leaf (AP[1]=0) is neither EL0-readable nor EL0-writable.
#[allow(dead_code)]
pub fn user_el0_access(va: u64) -> Option<(bool, bool)> {
    let _g = lock_tables();
    walk_leaf(l1_user_pa(), va).map(|d| {
        let el0 = d & DESC_AP_EL0 != 0;
        let ro = d & DESC_AP_RO != 0;
        (el0, el0 && !ro)
    })
}

/// Walk TTBR1. The private page is present only after `map_ttbr1_priv`.
/// After ADR-017, RAM identity VAs are also present at `to_high_va(va)`.
#[allow(dead_code)]
pub fn high_mapped(va: u64) -> bool {
    let _g = lock_tables();
    walk_leaf(l1_high_pa(), va).is_some()
}

/// Walk TTBR1. `Some(true)` = PXN set on the high alias.
#[allow(dead_code)]
pub fn high_pxn_for(va: u64) -> Option<bool> {
    if !is_high_va(va) {
        return None;
    }
    let _g = lock_tables();
    walk_leaf(l1_high_pa(), va).map(|d| d & DESC_PXN != 0)
}

/// Walk TTBR1. `Some(true)` = AP[2] set on the high alias.
#[allow(dead_code)]
pub fn high_readonly_for(va: u64) -> Option<bool> {
    if !is_high_va(va) {
        return None;
    }
    let _g = lock_tables();
    walk_leaf(l1_high_pa(), va).map(|d| d & DESC_AP_RO != 0)
}

/// Attributes for a kernel image VA. After ADR-037, `.data`/stacks are
/// high-only — walk TTBR1 for those pages.
#[allow(dead_code)]
pub fn image_pxn_for(va: u64) -> Option<bool> {
    let ia = identity_pa(va);
    if identity_data_ready() && ia >= data_start() && ia < frame::kernel_end() {
        return high_pxn_for(to_high_va(ia));
    }
    if identity_heap_ready() {
        let hlo = crate::heap::heap_pa();
        let hhi = crate::heap::heap_pa_end();
        if hlo != 0 && ia >= hlo && ia < hhi {
            return high_pxn_for(to_high_va(ia));
        }
    }
    if identity_ram_ready() {
        let rlo = crate::heap::heap_pa_end();
        let rhi = frame::pool_end();
        if rlo != 0 && rhi > rlo && ia >= rlo && ia < rhi {
            return high_pxn_for(to_high_va(ia));
        }
    }
    if is_high_va(va) {
        high_pxn_for(va)
    } else {
        pxn_for(ia)
    }
}

#[allow(dead_code)]
pub fn image_readonly_for(va: u64) -> Option<bool> {
    let ia = identity_pa(va);
    if identity_data_ready() && ia >= data_start() && ia < frame::kernel_end() {
        return high_readonly_for(to_high_va(ia));
    }
    if identity_heap_ready() {
        let hlo = crate::heap::heap_pa();
        let hhi = crate::heap::heap_pa_end();
        if hlo != 0 && ia >= hlo && ia < hhi {
            return high_readonly_for(to_high_va(ia));
        }
    }
    if identity_ram_ready() {
        let rlo = crate::heap::heap_pa_end();
        let rhi = frame::pool_end();
        if rlo != 0 && rhi > rlo && ia >= rlo && ia < rhi {
            return high_readonly_for(to_high_va(ia));
        }
    }
    if is_high_va(va) {
        high_readonly_for(va)
    } else {
        readonly_for(ia)
    }
}

#[allow(dead_code)]
pub fn high_is_executable(va: u64) -> bool {
    matches!(high_pxn_for(va), Some(false))
}

/// TTBR1 tables programmed and walks enabled (ADR-016 first cut).
#[allow(dead_code)]
pub fn ttbr1_ready() -> bool {
    TTBR1_OK.load(core::sync::atomic::Ordering::SeqCst)
}

/// Identity RAM is aliased at `va + TTBR1_BASE` (ADR-017).
#[allow(dead_code)]
pub fn high_alias_ready() -> bool {
    HIGH_ALIAS_OK.load(core::sync::atomic::Ordering::SeqCst)
}

/// TTBR1 RAM tables are a clone of identity (ADR-018). Shared `L2_RAM` is gone.
#[allow(dead_code)]
pub fn high_split_ready() -> bool {
    HIGH_SPLIT_OK.load(core::sync::atomic::Ordering::SeqCst)
}

/// Dedicated identity text page unmapped; high twin still mapped (ADR-018).
#[allow(dead_code)]
pub fn identity_tear_ready() -> bool {
    load_flag(&IDENTITY_TEAR_OK)
}

/// Dedicated 16 KiB identity text range unmapped (ADR-019).
#[allow(dead_code)]
pub fn identity_range_ready() -> bool {
    load_flag(&IDENTITY_RANGE_OK)
}

/// rustc vtable / fn-pointer words rewritten to high aliases (ADR-020).
#[allow(dead_code)]
pub fn identity_reloc_ready() -> bool {
    load_flag(&IDENTITY_RELOC_OK)
}

/// Live identity `.text` after the boot stub unmapped (ADR-020).
#[allow(dead_code)]
pub fn identity_live_ready() -> bool {
    load_flag(&IDENTITY_LIVE_OK)
}

/// Identity `.rodata` unmapped; high twin stays (ADR-025).
#[allow(dead_code)]
pub fn identity_rodata_ready() -> bool {
    load_flag(&IDENTITY_RODATA_OK)
}

/// Identity `.data`/`.bss`/linker stacks unmapped; high twin stays (ADR-037).
#[allow(dead_code)]
pub fn identity_data_ready() -> bool {
    load_flag(&IDENTITY_DATA_OK)
}

/// Identity heap pool unmapped; high twin stays (ADR-038).
#[allow(dead_code)]
pub fn identity_heap_ready() -> bool {
    load_flag(&IDENTITY_HEAP_OK)
}

/// How many identity pointers *into* the heap were rewritten (ADR-038).
#[allow(dead_code)]
pub fn heap_reloc_count() -> u64 {
    load_u64_flag(&HEAP_RELOC_COUNT)
}

/// How many identity heap pages were unmapped (ADR-038).
#[allow(dead_code)]
pub fn torn_heap_pages() -> u64 {
    load_u64_flag(&TORN_HEAP_PAGES)
}

/// Identity leftover frame RAM after the heap unmapped; high twin stays (ADR-049).
#[allow(dead_code)]
pub fn identity_ram_ready() -> bool {
    load_flag(&IDENTITY_RAM_OK)
}

/// How many leftover identity RAM pages were unmapped (ADR-049).
#[allow(dead_code)]
pub fn torn_ram_pages() -> u64 {
    load_u64_flag(&TORN_RAM_PAGES)
}

/// ADR-087 leftovers (low RAM, image padding tail, pre-heap frames) unmapped.
#[allow(dead_code)]
pub fn identity_left_ready() -> bool {
    load_flag(&IDENTITY_LEFT_OK)
}

/// Pages unmapped by ADR-087: (low, tail, kend). Counts *previously mapped* pages.
#[allow(dead_code)]
pub fn torn_left_pages() -> (u64, u64, u64) {
    (
        load_u64_flag(&TORN_LOW_PAGES),
        load_u64_flag(&TORN_TAIL_PAGES),
        load_u64_flag(&TORN_KEND_PAGES),
    )
}

/// ADR-087 identity leftovers, as `[lo, hi)` PA = identity VA ranges:
/// I2 low RAM below the image (QEMU DTB hole; ctos never reads it),
/// I4 image padding after the boot stub up to `.data` (live text / rodata /
/// `.ident_tear` already torn, so only linker padding is still mapped), and
/// I5 frames allocated before the heap (`[data_tear_end, heap_pa)`).
/// Never contains `KERNEL_TEXT` (`_start` stays, ADR-042 / ADR-047).
pub fn leftover_ranges() -> [(u64, u64); 3] {
    let heap = crate::heap::heap_pa();
    let klo = data_tear_end();
    let khi = if heap > klo { heap } else { klo };
    [
        (frame::VIRT_RAM_BASE, KERNEL_TEXT),
        (boot_stub_end(), data_start()),
        (klo, khi),
    ]
}

/// First page of the I5 pre-heap frame range (ADR-087 fault probe).
#[allow(dead_code)]
pub fn kend_tear_lo() -> u64 {
    data_tear_end()
}

/// How many `.rodata`/`.data` words were rewritten to a high alias.
#[allow(dead_code)]
pub fn reloc_count() -> u64 {
    load_u64_flag(&RELOC_COUNT)
}

/// How many identity pointers *to* `.rodata` were rewritten (ADR-025).
#[allow(dead_code)]
pub fn rodata_reloc_count() -> u64 {
    load_u64_flag(&RODATA_RELOC_COUNT)
}

/// How many live identity `.text` pages after the boot stub were unmapped.
#[allow(dead_code)]
pub fn torn_live_pages() -> u64 {
    load_u64_flag(&TORN_LIVE_PAGES)
}

/// How many identity `.rodata` pages were unmapped (ADR-025).
#[allow(dead_code)]
pub fn torn_rodata_pages() -> u64 {
    load_u64_flag(&TORN_RODATA_PAGES)
}

/// How many identity pointers *into* `.data`/stacks were rewritten (ADR-037).
#[allow(dead_code)]
pub fn data_reloc_count() -> u64 {
    load_u64_flag(&DATA_RELOC_COUNT)
}

/// How many identity `.data`/`.bss`/stack pages were unmapped (ADR-037).
#[allow(dead_code)]
pub fn torn_data_pages() -> u64 {
    load_u64_flag(&TORN_DATA_PAGES)
}

#[allow(dead_code)]
pub fn user_map_ready() -> bool {
    USER_MAP_OK.load(core::sync::atomic::Ordering::SeqCst)
}

/// TTBR0 value installed for EL0 (L1_USER PA + ASID). Identity VA==PA.
#[allow(dead_code)]
pub fn user_ttbr0() -> u64 {
    l1_user_pa() | (USER_ASID << 48)
}

/// Kernel L1 with ASID 0 (boot TTBR0). Restore here after the ASID probe.
#[allow(dead_code)]
pub fn kernel_ttbr0() -> u64 {
    l1_pa()
}

/// Kernel L1 tagged with the user ASID. Used as ASID-A in the isolation probe.
#[allow(dead_code)]
pub fn asid_a_ttbr0() -> u64 {
    l1_pa() | (USER_ASID << 48)
}

/// Alternate L1 + ASID 2. Shares RAM/MMIO; own map-window leaves.
#[allow(dead_code)]
pub fn asid_b_ttbr0() -> u64 {
    l1_asid_b_pa() | (ASID_ISO_B << 48)
}

/// TTBR1 L1 PA (ASID comes from TTBR0; TCR.A1 stays 0).
#[allow(dead_code)]
pub fn kernel_ttbr1() -> u64 {
    l1_high_pa()
}

/// Switch TTBR0 without `TLBI VMALLE1`. Isolation mile: programming + no full flush.
#[allow(dead_code)]
pub fn switch_ttbr0_no_tlbi(ttbr: u64) {
    dsb_ish();
    unsafe {
        core::arch::asm!(
            "msr ttbr0_el1, {t}",
            "isb",
            t = in(reg) ttbr,
            options(nostack, preserves_flags),
        );
    }
}

/// Invalidate one VA in every ASID (`TLBI VAAE1`). Setup / unmap only.
#[allow(dead_code)]
pub fn invalidate_va(va: u64) {
    tlbi_va(va);
}

#[allow(dead_code)]
pub fn wxn_enabled() -> bool {
    sctlr_el1() & SCTLR_WXN != 0
}

/// ID_AA64MMFR1_EL1.PAN != 0. cortex-a57 is typically 0 (ARMv8.0).
#[allow(dead_code)]
pub fn pan_implemented() -> bool {
    let id: u64;
    unsafe {
        core::arch::asm!("mrs {v}, ID_AA64MMFR1_EL1", v = out(reg) id);
    }
    (id >> 20) & 0xf != 0
}

/// First byte past the first RAM 2 MiB (`0x4020_0000`). Layout ratchet.
#[allow(dead_code)]
pub fn first_ram_l2_end() -> u64 {
    frame::VIRT_RAM_BASE + L2_BLOCK
}

/// EL0-executable, EL1-NX page (UXN clear, PXN set). Used for the first mile.
/// AP[2:1] = 00: EL0 may *fetch* (UXN clear) but not load/store. A1 trampolines
/// never touch SP. A2 puts the Rust CRT stack on a separate EL0-RW page.
fn l3_page_el0_exec(pa: u64) -> u64 {
    (pa & !0xfff)
        | DESC_VALID
        | DESC_TABLE
        | (ATTR_NORMAL << 2)
        | DESC_SH_INNER
        | DESC_AF
        | DESC_PXN
}

/// EL0-writable stack page (UXN + PXN). AP[2:1] = 01. WXN keeps it NX.
fn l3_page_el0_rw(pa: u64) -> u64 {
    (pa & !0xfff)
        | DESC_VALID
        | DESC_TABLE
        | (ATTR_NORMAL << 2)
        | DESC_SH_INNER
        | DESC_AF
        | DESC_PXN
        | DESC_UXN
        | DESC_AP_EL0
}

/// EL0-readable, no-write, NX page (AP[2:1] = 11). For R-only PT_LOAD.
fn l3_page_el0_ro(pa: u64) -> u64 {
    (pa & !0xfff)
        | DESC_VALID
        | DESC_TABLE
        | (ATTR_NORMAL << 2)
        | DESC_SH_INNER
        | DESC_AF
        | DESC_PXN
        | DESC_UXN
        | DESC_AP_RO
        | DESC_AP_EL0
}

/// ADR-094 (G4): EL0 read-only **and** EL0-executable page (AP[2:1] = 11,
/// UXN clear, PXN set). App text pages also carry `.rodata`, so EL0 must be
/// able to read the page (its own strings) as well as fetch it, never write.
/// WXN leaves it executable because it is not writable. EL1 access is RO, so
/// callers must write the bytes through the frame's TTBR1 alias, not this VA.
#[allow(dead_code)] // ADR-097: `xo-leak-probe` build only.
fn l3_page_el0_text(pa: u64) -> u64 {
    (pa & !0xfff)
        | DESC_VALID
        | DESC_TABLE
        | (ATTR_NORMAL << 2)
        | DESC_SH_INNER
        | DESC_AF
        | DESC_PXN
        | DESC_AP_RO
        | DESC_AP_EL0
}

/// ADR-097: EL0 **execute-only** app text (AP[2:1] = 10, UXN clear, PXN set).
/// EL0 may fetch but not load or store (AP[1]=0); EL1 may read but not write
/// (AP[2]=1), so bytes go in through the frame's TTBR1 alias. Not
/// EL0-data-accessible, so PSTATE.PAN does **not** cover it: without
/// FEAT_EPAN (ID_AA64MMFR1_EL1.PAN >= 3) an EL1 load of this VA succeeds with
/// PAN set. The ADR-092 walk still counts it as EL0-reachable (UXN clear).
fn l3_page_el0_xo(pa: u64) -> u64 {
    (pa & !0xfff)
        | DESC_VALID
        | DESC_TABLE
        | (ATTR_NORMAL << 2)
        | DESC_SH_INNER
        | DESC_AF
        | DESC_PXN
        | DESC_AP_RO
}

/// ADR-097: what EL0 may do with a leaf, decoded from its bits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LeafView {
    /// AP[2:1] as a number 0..=3.
    pub ap: u64,
    pub uxn: bool,
    pub pxn: bool,
    pub el0_read: bool,
    pub el0_write: bool,
    pub el0_exec: bool,
    /// The ADR-092 walk rule (`AP[1]` set or `UXN` clear).
    pub reachable: bool,
}

#[allow(dead_code)]
pub fn leaf_view(d: u64) -> LeafView {
    let el0 = d & DESC_AP_EL0 != 0;
    let ro = d & DESC_AP_RO != 0;
    LeafView {
        ap: (d >> 6) & 3,
        uxn: d & DESC_UXN != 0,
        pxn: d & DESC_PXN != 0,
        el0_read: el0,
        el0_write: el0 && !ro,
        el0_exec: d & DESC_UXN == 0,
        reachable: el0_reachable(d),
    }
}

/// Split an L2 block into L3 so a single 4 KiB slot can be invalidated.
/// Returns the L3 table PA, or `None` if the slot is empty or we are out of tables.
unsafe fn l3_pa_for_ram_block(g: &mut TablesGuard, l2_index: usize) -> Option<u64> {
    let l2e = l2_ram_slot(g, l2_index).read();
    if l2e & DESC_VALID == 0 {
        return None;
    }
    if l2e & DESC_TABLE != 0 {
        return Some(l2e & !0xfff);
    }
    let exec = l2e & DESC_PXN == 0;
    let writable = l2e & DESC_AP_RO == 0;
    let block_va = frame::VIRT_RAM_BASE + (l2_index as u64) * L2_BLOCK;
    let l3_pa = alloc_kernel_l3(g)?;
    for p in 0..512 {
        let page_va = block_va + p as u64 * PAGE;
        l3_write(g, l3_pa, p, l3_page_flags(page_va, exec, writable));
    }
    l2_ram_slot(g, l2_index).write(table_desc(l3_pa));
    Some(l3_pa)
}

/// Clear the identity L3 slot for `va` (4 KiB aligned). Used for stack guards.
unsafe fn unmap_identity_page(g: &mut TablesGuard, va: u64) -> bool {
    if va & (PAGE - 1) != 0 {
        return false;
    }
    let l2i = ((va >> 21) & 0x1ff) as usize;
    let Some(l3_pa) = l3_pa_for_ram_block(g, l2i) else {
        return false;
    };
    let l3i = ((va >> 12) & 0x1ff) as usize;
    l3_write(g, l3_pa, l3i, 0);
    true
}

/// Split a user L2 block into L3 so one 4 KiB slot can be cleared.
unsafe fn l3_pa_for_user_block(g: &mut TablesGuard, l2_index: usize) -> Option<u64> {
    let l2e = l2_user_slot(g, l2_index).read();
    if l2e & DESC_VALID == 0 {
        return None;
    }
    if l2e & DESC_TABLE != 0 {
        return Some(l2e & !0xfff);
    }
    let exec = l2e & DESC_PXN == 0;
    let writable = l2e & DESC_AP_RO == 0;
    let block_va = frame::VIRT_RAM_BASE + (l2_index as u64) * L2_BLOCK;
    let l3_pa = alloc_user_l3(g)?;
    for p in 0..512 {
        let page_va = block_va + p as u64 * PAGE;
        l3_write(g, l3_pa, p, l3_page_flags(page_va, exec, writable));
    }
    l2_user_slot(g, l2_index).write(table_desc(l3_pa));
    Some(l3_pa)
}

/// Clear the user-TTBR0 L3 slot for `va`. Independent of identity `L2_RAM`.
unsafe fn unmap_user_ram_page(g: &mut TablesGuard, va: u64) -> bool {
    if va & (PAGE - 1) != 0 {
        return false;
    }
    let l2i = ((va >> 21) & 0x1ff) as usize;
    let Some(l3_pa) = l3_pa_for_user_block(g, l2i) else {
        return false;
    };
    let l3i = ((va >> 12) & 0x1ff) as usize;
    l3_write(g, l3_pa, l3i, 0);
    true
}

/// Clone identity RAM L2/L3 into `L2_HIGH_RAM` so TTBR1 can keep a page
/// after identity unmaps it (ADR-018). L2 block descriptors are copied;
/// L3 tables are duplicated.
unsafe fn clone_ram_tables_for_high(g: &mut TablesGuard) -> bool {
    clear_high_ram(g);
    for i in 0..512 {
        let e = l2_ram_slot(g, i).read();
        if e & DESC_VALID == 0 {
            l2_high_ram_slot(g, i).write(0);
            continue;
        }
        if e & DESC_TABLE == 0 {
            l2_high_ram_slot(g, i).write(e);
            continue;
        }
        let src = e & !0xfff;
        let Some(dst) = alloc_high_ram_l3(g) else {
            return false;
        };
        for p in 0..512 {
            let d = core::ptr::read((table_cpu_va(src) as *const u64).add(p));
            core::ptr::write((table_cpu_va(dst) as *mut u64).add(p), d);
        }
        l2_high_ram_slot(g, i).write(table_desc(dst));
    }
    true
}

/// Punch the three linker-stack guard holes (ADR-014). Call before MMU on.
unsafe fn install_stack_guards(g: &mut TablesGuard) -> bool {
    let mut ok = true;
    for va in crate::exception::stack_guards() {
        if !unmap_identity_page(g, va) {
            ok = false;
        }
    }
    // ADR-105: core 1's guard pages (smp2-probe only; empty otherwise).
    for va in crate::exception::extra_stack_guards() {
        if !unmap_identity_page(g, va) {
            ok = false;
        }
    }
    ok
}

fn page_exec(va: u64, data: u64) -> bool {
    va >= KERNEL_TEXT && va < data
}

fn page_writable(va: u64, data: u64) -> bool {
    va < KERNEL_TEXT || va >= data
}

/// Fill L2 (and one fresh L3 per mixed 2 MiB) so `.text`/`.rodata` are
/// RO+X and everything else in the 128 MiB guest is RW+NX.
unsafe fn fill_ram_wx(g: &mut TablesGuard) {
    let data = data_start();
    let ram_lo = frame::VIRT_RAM_BASE;
    let ram_hi = ram_lo + frame::VIRT_RAM_SIZE;
    let mut va = ram_lo;
    while va < ram_hi {
        let next = va + L2_BLOCK;
        let i = ((va >> 21) & 0x1ff) as usize;
        if next <= KERNEL_TEXT || va >= data {
            // Entire block is data-side (DTB hole, .data/.bss/stacks, or heap).
            l2_ram_slot(g, i).write(l2_block(va, false, true));
        } else if va >= KERNEL_TEXT && next <= data {
            l2_ram_slot(g, i).write(l2_block(va, true, false));
        } else if let Some(l3) = alloc_kernel_l3(g) {
            for p in 0..512 {
                let page_va = va + p as u64 * PAGE;
                l3_write(g, 
                    l3,
                    p,
                    l3_page_flags(
                        page_va,
                        page_exec(page_va, data),
                        page_writable(page_va, data),
                    ),
                );
            }
            l2_ram_slot(g, i).write(table_desc(l3));
        }
        va = next;
    }
}

fn ranges_overlap(a0: u64, a1: u64, b0: u64, b1: u64) -> bool {
    a0 < b1 && b0 < a1
}

/// User TTBR0: every 2 MiB that holds text/rodata or the exception stack.
/// Shared map-window L2 so `EL0_PAGE` is visible. Omits `.data`/heap.
unsafe fn fill_user_map(g: &mut TablesGuard) -> bool {
    clear_user_roots(g);
    let data = data_start();
    let exc_lo = crate::exception::exc_stack_bottom();
    let exc_hi = crate::exception::exc_stack_top();
    if data <= KERNEL_TEXT || exc_lo >= exc_hi {
        return false;
    }
    let ram_lo = frame::VIRT_RAM_BASE;
    let ram_hi = ram_lo + frame::VIRT_RAM_SIZE;
    if exc_lo < ram_lo || exc_hi > ram_hi {
        return false;
    }
    let mut va = ram_lo;
    while va < ram_hi {
        let next = va + L2_BLOCK;
        let i = ((va >> 21) & 0x1ff) as usize;
        let overlaps_text = ranges_overlap(va, next, KERNEL_TEXT, data);
        let overlaps_exc = ranges_overlap(va, next, exc_lo, exc_hi);
        if !overlaps_text && !overlaps_exc {
            va = next;
            continue;
        }
        let all_text = va >= KERNEL_TEXT && next <= data && !overlaps_exc;
        let all_exc = va >= exc_lo && next <= exc_hi && !overlaps_text;
        if all_text {
            l2_user_slot(g, i).write(l2_block(va, true, false));
        } else if all_exc {
            l2_user_slot(g, i).write(l2_block(va, false, true));
        } else {
            let Some(l3) = alloc_user_l3(g) else {
                return false;
            };
            for p in 0..512 {
                let page_va = va + p as u64 * PAGE;
                if page_va >= KERNEL_TEXT && page_va < data {
                    l3_write(g, l3, p, l3_page_flags(page_va, true, false));
                } else if page_va >= exc_lo && page_va < exc_hi {
                    l3_write(g, l3, p, l3_page_flags(page_va, false, true));
                } else {
                    l3_write(g, l3, p, 0);
                }
            }
            l2_user_slot(g, i).write(table_desc(l3));
        }
        va = next;
    }
    l1_user_slot(g, 1).write(table_desc(l2_user_pa()));
    // Same map-window L2/L3 as the kernel (EL0 trampoline lives there).
    l1_user_slot(g, 2).write(table_desc(l2_pa()));
    true
}

fn dsb_ish() {
    unsafe {
        core::arch::asm!("dsb ish", options(nostack, preserves_flags));
    }
}

fn isb() {
    unsafe {
        core::arch::asm!("isb", options(nostack, preserves_flags));
    }
}

/// Clean+invalidate one VA to the PoC so an aliased identity read sees it.
fn dcache_civac(va: u64) {
    unsafe {
        core::arch::asm!(
            "dc civac, {x}",
            x = in(reg) va,
            options(nostack, preserves_flags),
        );
    }
}

/// Publish a `.bss` atomic so an identity load sees a high-VA store
/// (and the reverse). Same class as the PR #20 / Docker `.bss` miss.
fn flag_cpu_va(flag_addr: u64) -> u64 {
    let ident = identity_pa(flag_addr);
    if high_split_ready() {
        to_high_va(ident)
    } else {
        ident
    }
}

fn publish_flag(flag: &core::sync::atomic::AtomicBool, val: bool) {
    let ident = identity_pa(flag as *const _ as u64);
    let cpu = flag_cpu_va(ident);
    unsafe {
        (*(cpu as *const core::sync::atomic::AtomicBool))
            .store(val, core::sync::atomic::Ordering::SeqCst);
    }
    dcache_civac(cpu);
    if cpu != ident && is_mapped(ident) {
        dcache_civac(ident);
    }
    dsb_ish();
}

fn load_flag(flag: &core::sync::atomic::AtomicBool) -> bool {
    let ident = identity_pa(flag as *const _ as u64);
    let cpu = flag_cpu_va(ident);
    unsafe {
        (*(cpu as *const core::sync::atomic::AtomicBool))
            .load(core::sync::atomic::Ordering::SeqCst)
    }
}

fn publish_u64(flag: &core::sync::atomic::AtomicU64, val: u64) {
    let ident = identity_pa(flag as *const _ as u64);
    let cpu = flag_cpu_va(ident);
    unsafe {
        (*(cpu as *const core::sync::atomic::AtomicU64))
            .store(val, core::sync::atomic::Ordering::SeqCst);
    }
    dcache_civac(cpu);
    if cpu != ident && is_mapped(ident) {
        dcache_civac(ident);
    }
    dsb_ish();
}

fn load_u64_flag(flag: &core::sync::atomic::AtomicU64) -> u64 {
    let ident = identity_pa(flag as *const _ as u64);
    let cpu = flag_cpu_va(ident);
    unsafe {
        (*(cpu as *const core::sync::atomic::AtomicU64))
            .load(core::sync::atomic::Ordering::SeqCst)
    }
}

/// ADR-103 (S3): every unmap / downgrade / tear invalidates with the
/// Inner-Shareable (broadcast) forms, so another core's TLB drops the entry
/// too: `dsb ishst` (descriptor write visible to all walkers), `tlbi …is`,
/// `dsb ish`, `isb`. The `local-tlbi-leak-probe` negative build keeps the
/// old local-only forms (`vmalle1` / `vaae1`) so the cross-core probe can
/// show what is lost.
fn tlbi_all() {
    unsafe {
        #[cfg(not(feature = "local-tlbi-leak-probe"))]
        core::arch::asm!("dsb ishst", "tlbi vmalle1is", options(nostack, preserves_flags));
        #[cfg(feature = "local-tlbi-leak-probe")]
        core::arch::asm!("dsb ishst", "tlbi vmalle1", options(nostack, preserves_flags));
    }
    dsb_ish();
    isb();
}

fn tlbi_va(va: u64) {
    let page = (va >> 12) & ((1u64 << 44) - 1);
    unsafe {
        #[cfg(not(feature = "local-tlbi-leak-probe"))]
        core::arch::asm!(
            "dsb ishst",
            "tlbi vaae1is, {x}",
            x = in(reg) page,
            options(nostack, preserves_flags),
        );
        #[cfg(feature = "local-tlbi-leak-probe")]
        core::arch::asm!(
            "dsb ishst",
            "tlbi vaae1, {x}",
            x = in(reg) page,
            options(nostack, preserves_flags),
        );
    }
    dsb_ish();
    isb();
}

fn window_index(va: u64) -> Option<usize> {
    if va < MAP_WINDOW {
        return None;
    }
    let off = va - MAP_WINDOW;
    if off % PAGE != 0 || off / PAGE >= WINDOW_PAGES {
        return None;
    }
    Some((off / PAGE) as usize)
}

/// Fill identity L1 blocks + the map window, then turn the MMU on.
pub fn init() {
    let user_ok;
    let split_ok;
    #[cfg(feature = "b2-serror")]
    crate::uart::write_str_raw("b2: p0 tables (pre-MMU)\n");
    {
        // SAFETY: core 0 single-core boot before MMU enable and before any
        // secondary core exists; `TABLES.lock()` would spin on `stlxrb`.
        let g = &mut unsafe { lock_tables_pre_mmu() };
        unsafe {
            clear_kernel_roots(g);
            // 0x0000_0000–0x3FFF_FFFF: virt MMIO (UART, GIC, flash).
            l1_slot(g, 0).write(l1_block(0x0000_0000, ATTR_DEVICE, false));
            // 0x4000_0000–0x7FFF_FFFF: L2 RAM (text RO+X, data/stacks/heap RW+NX).
            l1_slot(g, 1).write(table_desc(l2_ram_pa()));
            fill_ram_wx(g);
            if !install_stack_guards(g) {
                // Leave tables as-is; the hello / test probe will fail closed.
            }
            // 0x8000_0000–0xBFFF_FFFF: L2/L3 window for 4 KiB maps.
            l1_slot(g, 2).write(table_desc(l2_pa()));
            l2_slot(g, 0).write(table_desc(l3_pa()));
            user_ok = fill_user_map(g);
            // TTBR1: empty L3 behind a live table walk (ADR-016). Probe maps
            // TTBR1_PRIV later. L1[1] uses a **clone** of identity RAM so
            // unmap-identity does not drop the high twin (ADR-018).
            clear_high_roots(g);
            l1_high_slot(g, 0).write(table_desc(l2_high_pa()));
            l2_high_slot(g, 0).write(table_desc(l3_high_pa()));
            // ADR-088: three 2 MiB Device blocks (EL1 RW, PXN+UXN, EL0 none)
            // at `TTBR1_BASE + pa` for GIC / PL011 / virtio-mmio. Only these
            // 6 MiB of the 1 GiB MMIO hole get a high alias.
            for pa in mmio_high_blocks() {
                l2_high_slot(g, ((pa >> 21) & 0x1ff) as usize).write(l2_device_block(pa));
            }
            split_ok = clone_ram_tables_for_high(g);
            if split_ok {
                l1_high_slot(g, 1).write(table_desc(l2_high_ram_pa()));
            } else {
                // Fail closed on the tear mile; keep ADR-017 fetch alive.
                l1_high_slot(g, 1).write(table_desc(l2_ram_pa()));
            }
        }
        dsb_ish();

        let tcr = TCR_T0SZ
            | TCR_IRGN0_WBWA
            | TCR_ORGN0_WBWA
            | TCR_SH0_INNER
            | TCR_T1SZ
            | TCR_IRGN1_WBWA
            | TCR_ORGN1_WBWA
            | TCR_SH1_INNER
            | TCR_TG1_4K
            | TCR_IPS_40;
        let ttbr = l1_pa();
        let ttbr1 = l1_high_pa();
        unsafe {
            core::arch::asm!(
                "msr mair_el1, {mair}",
                "msr tcr_el1, {tcr}",
                "msr ttbr0_el1, {ttbr}",
                "msr ttbr1_el1, {ttbr1}",
                // ADR-104: TPIDR_EL1 = 0 until `kernel_main_high` installs
                // core 0's PerCpu block after the identity tears (the ADR-037
                // `.data`/`.bss` pointer rewrite would otherwise rewrite the
                // saved TTBR0, a `.bss` PA). Trampolines skip the restore on 0.
                "msr tpidr_el1, xzr",
                "isb",
                mair = in(reg) MAIR,
                tcr = in(reg) tcr,
                ttbr = in(reg) ttbr,
                ttbr1 = in(reg) ttbr1,
            );
        }
        tlbi_all();

        let mut sctlr: u64;
        unsafe {
            core::arch::asm!("mrs {v}, sctlr_el1", v = out(reg) sctlr);
            // WXN: writable → XN. Text is RO so it stays executable (ADR-015).
            sctlr |= SCTLR_M | SCTLR_C | SCTLR_SA | SCTLR_I | SCTLR_WXN;
            core::arch::asm!(
                "msr sctlr_el1, {v}",
                "isb",
                v = in(reg) sctlr,
            );
        }
        #[cfg(feature = "b2-serror")]
        crate::uart::write_str_raw("b2: p1 mmu-on\n");
        // Same class as the boot-delta mark: a pre-MMU `.bss` store can be
        // invisible to a later cached read (PR #20 test image; arm64 workstation Docker
        // hello). Publish USER_MAP_OK only after MMU + SCTLR.C.
        USER_MAP_OK.store(user_ok, core::sync::atomic::Ordering::SeqCst);
        TTBR1_OK.store(true, core::sync::atomic::Ordering::SeqCst);
        HIGH_ALIAS_OK.store(true, core::sync::atomic::Ordering::SeqCst);
        HIGH_SPLIT_OK.store(split_ok, core::sync::atomic::Ordering::SeqCst);
    }
    // Exception fetch from the high alias. Identity VBAR was installed
    // before the MMU; `_start` stays at 0x4008_0000 (ADR-017).
    let _ = crate::exception::install_vbar(to_high_va(crate::exception::vector_table_addr()));
    // After MMU + high VBAR: unmap the dedicated identity text page.
    // Skip if the high tables still share `L2_RAM` (clone failed).
    let torn = split_ok && tear_identity_probe_page();
    publish_flag(&IDENTITY_TEAR_OK, torn);
}

/// Unmap the dedicated identity text page from kernel + user TTBR0.
/// High twin stays. `_start` / remaining identity `.text` stay mapped.
#[allow(dead_code)]
pub fn tear_identity_probe_page() -> bool {
    let va = ident_tear_page();
    if va & (PAGE - 1) != 0 {
        return false;
    }
    // ADR-019 grew the section to 16 KiB. Init still tears page 0 only.
    if ident_tear_end() < va + PAGE || ((ident_tear_end() - va) & (PAGE - 1)) != 0 {
        return false;
    }
    if va < KERNEL_TEXT || va >= data_start() {
        return false;
    }
    // Do not tear the QEMU `-kernel` / `_start` page.
    if va == KERNEL_TEXT {
        return false;
    }
    if !is_mapped(va) || !user_mapped(va) {
        return false;
    }
    let high = to_high_va(va);
    if !high_mapped(high) || !high_is_executable(high) {
        return false;
    }
    {
        let g = &mut lock_tables();
        unsafe {
            if !unmap_identity_page(g, va) {
                return false;
            }
            if !unmap_user_ram_page(g, va) {
                return false;
            }
        }
        dsb_ish();
        tlbi_va(va);
    }
    if is_mapped(va) || user_mapped(va) {
        return false;
    }
    high_mapped(high) && high_is_executable(high)
}

/// Unmap the dedicated identity text *range* (ADR-019).
///
/// This only tears `__ident_tear_*` (16 KiB). Live `.text` is a
/// separate ADR-020 cut (`tear_live_identity_text`) after the
/// fn-pointer rewrite. Must run after the high-VA jump. Boot stub stays.
#[allow(dead_code)]
pub fn tear_identity_text_range() -> bool {
    if !high_split_ready() || !pc_is_high() {
        return false;
    }
    let lo = ident_tear_page();
    let hi = ident_tear_end();
    if lo & (PAGE - 1) != 0 || hi & (PAGE - 1) != 0 {
        return false;
    }
    if lo <= KERNEL_TEXT || hi <= lo || hi > data_start() {
        return false;
    }
    let pages = (hi - lo) / PAGE;
    if pages < 4 {
        return false;
    }
    {
        let g = &mut lock_tables();
        let mut va = lo;
        unsafe {
            while va < hi {
                if !unmap_identity_page(g, va) {
                    return false;
                }
                if !unmap_user_ram_page(g, va) {
                    return false;
                }
                va += PAGE;
            }
        }
        dsb_ish();
    }
    let mut va = lo;
    while va < hi {
        tlbi_va(va);
        va += PAGE;
    }
    if is_mapped(lo) || user_mapped(lo) || is_mapped(hi - PAGE) {
        return false;
    }
    if !is_mapped(KERNEL_TEXT) || !is_executable(KERNEL_TEXT) {
        return false;
    }
    if !is_mapped(boot_stub_end()) || !is_executable(boot_stub_end()) {
        return false;
    }
    if !high_mapped(to_high_va(lo)) || !high_is_executable(to_high_va(lo)) {
        return false;
    }
    publish_u64(&TORN_TEXT_PAGES, pages);
    publish_flag(&IDENTITY_RANGE_OK, true);
    let mut w = uart::raw();
    let _ = writeln!(
        w,
        "ident: range lo={:#x} hi={:#x} pages={}",
        lo, hi, pages
    );
    true
}

/// True when `w` is an identity address in live `.text` or `__ident_tear_*`.
fn is_identity_exec_ptr(w: u64) -> bool {
    if is_high_va(w) || w & 3 != 0 {
        return false;
    }
    let p = identity_pa(w);
    if p >= KERNEL_TEXT && p < text_end() {
        return true;
    }
    p >= ident_tear_page() && p < ident_tear_end()
}

/// True when `w` is an identity address inside `.rodata` (ADR-025).
fn is_identity_rodata_ptr(w: u64) -> bool {
    if is_high_va(w) {
        return false;
    }
    let p = identity_pa(w);
    p >= rodata_start() && p < ident_tear_page()
}

/// Temporarily clear/set AP[2] on one identity RAM page. High twin stays RO.
fn set_identity_page_writable(va: u64, writable: bool) -> bool {
    if va & (PAGE - 1) != 0 {
        return false;
    }
    let g = &mut lock_tables();
    let ok = unsafe { set_identity_l3_writable(g, va, writable) };
    if ok {
        dsb_ish();
        tlbi_va(va);
    }
    ok
}

unsafe fn set_identity_l3_writable(g: &mut TablesGuard, va: u64, writable: bool) -> bool {
    let l2i = ((va >> 21) & 0x1ff) as usize;
    let Some(l3_pa) = l3_pa_for_ram_block(g, l2i) else {
        return false;
    };
    let l3i = ((va >> 12) & 0x1ff) as usize;
    let d = desc_at(l3_pa, l3i);
    if d & DESC_VALID == 0 {
        return false;
    }
    let new = if writable {
        d & !DESC_AP_RO
    } else {
        d | DESC_AP_RO
    };
    l3_write(g, l3_pa, l3i, new);
    true
}

/// Rewrite 8-byte identity pointers in `[lo, hi)` to high aliases.
///
/// `make_writable` is for RO `.rodata`. `.data` is already RW.
fn rewrite_ptr_range(
    lo: u64,
    hi: u64,
    make_writable: bool,
    pred: fn(u64) -> bool,
) -> u64 {
    if hi <= lo {
        return 0;
    }
    let mut n = 0u64;
    let mut page = lo & !(PAGE - 1);
    while page < hi {
        if !is_mapped(page) {
            page += PAGE;
            continue;
        }
        if make_writable && !set_identity_page_writable(page, true) {
            page += PAGE;
            continue;
        }
        let start = core::cmp::max(lo, page);
        let stop = core::cmp::min(hi, page + PAGE);
        let mut p = (start + 7) & !7;
        while p + 8 <= stop {
            let word = unsafe { core::ptr::read_volatile(p as *const u64) };
            if pred(word) {
                unsafe {
                    core::ptr::write_volatile(p as *mut u64, to_high_va(word));
                }
                n += 1;
            }
            p += 8;
        }
        dcache_civac(page);
        dcache_civac(to_high_va(page));
        if make_writable {
            let _ = set_identity_page_writable(page, false);
        }
        page += PAGE;
    }
    dsb_ish();
    isb();
    n
}

/// Rewrite 8-byte identity pointers in `[lo, hi)` via the TTBR1 twin.
///
/// Used after ADR-037 so identity `.data`/stacks are already unmapped.
/// `lo`/`hi` are identity PAs. Access and store go through `to_high_va`.
fn rewrite_ptr_range_high(lo: u64, hi: u64, pred: fn(u64) -> bool) -> u64 {
    if hi <= lo {
        return 0;
    }
    let mut n = 0u64;
    let mut page = lo & !(PAGE - 1);
    while page < hi {
        let high_page = to_high_va(page);
        if !high_mapped(high_page) {
            page += PAGE;
            continue;
        }
        let start = core::cmp::max(lo, page);
        let stop = core::cmp::min(hi, page + PAGE);
        let mut p = (start + 7) & !7;
        while p + 8 <= stop {
            let cpu = to_high_va(p);
            let word = unsafe { core::ptr::read_volatile(cpu as *const u64) };
            if pred(word) {
                unsafe {
                    core::ptr::write_volatile(cpu as *mut u64, to_high_va(word));
                }
                n += 1;
            }
            p += 8;
        }
        dcache_civac(high_page);
        page += PAGE;
    }
    dsb_ish();
    isb();
    n
}

/// rustc `dyn Write` vtable is drop / size / align / write_str / …
const WRITE_VTABLE_WRITE_STR: usize = 3;

/// Read `Pl011 as dyn Write` write_str from the fat pointer (no method call).
fn write_vtable_write_str() -> u64 {
    let mut w = uart::raw();
    let dyn_w: &mut dyn Write = &mut w;
    let fat: [*const usize; 2] =
        unsafe { core::mem::transmute_copy(&(dyn_w as *mut dyn Write)) };
    unsafe { *fat[1].add(WRITE_VTABLE_WRITE_STR) as u64 }
}

/// After the high-VA jump: rewrite rustc vtable / fn-pointer tables so
/// `dyn` / fmt `BLR`s the TTBR1 alias (ADR-020). Must run before the
/// first `println!` that would otherwise `BLR` identity `.text`.
#[allow(dead_code)]
pub fn rewrite_identity_fn_ptrs() -> bool {
    if !high_split_ready() || !pc_is_high() {
        return false;
    }
    let ro_lo = rodata_start();
    let ro_hi = ident_tear_page();
    if ro_lo < KERNEL_TEXT || ro_hi <= ro_lo || ro_hi > data_start() {
        return false;
    }
    let mut n = rewrite_ptr_range(ro_lo, ro_hi, true, is_identity_exec_ptr);
    let dlo = data_start();
    let dhi = data_end();
    if dhi > dlo {
        n += rewrite_ptr_range(dlo, dhi, false, is_identity_exec_ptr);
    }
    if n == 0 {
        return false;
    }
    let write_str = write_vtable_write_str();
    if !is_high_va(write_str) || !high_is_executable(write_str) {
        return false;
    }
    publish_u64(&RELOC_COUNT, n);
    publish_flag(&IDENTITY_RELOC_OK, true);
    let mut w = uart::raw();
    let _ = writeln!(w, "ident: reloc n={}", n);
    true
}

/// Unmap live identity `.text` after the `_start` / vectors page (ADR-020).
///
/// Requires the fn-pointer rewrite so `println!` / `dyn Write` stay
/// high-only. `.data` / heap / the boot stub stay mapped. Identity
/// `.rodata` is a later ADR-025 cut. Must run after the high-VA jump.
#[allow(dead_code)]
pub fn tear_live_identity_text() -> bool {
    if !high_split_ready() || !pc_is_high() || !identity_reloc_ready() {
        return false;
    }
    let lo = boot_stub_end();
    let hi = text_end();
    if lo & (PAGE - 1) != 0 || hi & (PAGE - 1) != 0 {
        return false;
    }
    if lo <= KERNEL_TEXT || hi <= lo || hi > rodata_start() {
        return false;
    }
    if hi != rodata_start() {
        return false;
    }
    let pages = (hi - lo) / PAGE;
    if pages < 8 {
        return false;
    }
    {
        let g = &mut lock_tables();
        let mut va = lo;
        unsafe {
            while va < hi {
                if !unmap_identity_page(g, va) {
                    return false;
                }
                if !unmap_user_ram_page(g, va) {
                    return false;
                }
                va += PAGE;
            }
        }
        dsb_ish();
    }
    let mut va = lo;
    while va < hi {
        tlbi_va(va);
        va += PAGE;
    }
    if is_mapped(lo) || user_mapped(lo) || is_mapped(hi - PAGE) {
        return false;
    }
    if !is_mapped(KERNEL_TEXT) || !is_executable(KERNEL_TEXT) {
        return false;
    }
    if is_mapped(boot_stub_end()) {
        return false;
    }
    if !is_mapped(rodata_start()) || !is_readonly(rodata_start()) {
        return false;
    }
    if !high_mapped(to_high_va(lo)) || !high_is_executable(to_high_va(lo)) {
        return false;
    }
    publish_u64(&TORN_LIVE_PAGES, pages);
    publish_flag(&IDENTITY_LIVE_OK, true);
    let mut w = uart::raw();
    let _ = writeln!(
        w,
        "ident: live lo={:#x} hi={:#x} pages={}",
        lo, hi, pages
    );
    true
}

/// Rewrite 8-byte identity pointers *to* `.rodata` (ADR-025).
///
/// rustc `R_AARCH64_ABS64` `&str` / table words stay identity until
/// patched. ADRP from a high PC is already high. `n == 0` is allowed
/// (no ABS64 hits); the tear still has to prove high-only access.
#[allow(dead_code)]
pub fn rewrite_identity_rodata_ptrs() -> bool {
    if !high_split_ready() || !pc_is_high() || !identity_live_ready() {
        return false;
    }
    let ro_lo = rodata_start();
    let ro_hi = ident_tear_page();
    if ro_lo < text_end() || ro_hi <= ro_lo || ro_hi > data_start() {
        return false;
    }
    if !is_mapped(ro_lo) || !is_readonly(ro_lo) {
        return false;
    }
    let mut n = rewrite_ptr_range(ro_lo, ro_hi, true, is_identity_rodata_ptr);
    let dlo = data_start();
    let dhi = data_end();
    if dhi > dlo {
        n += rewrite_ptr_range(dlo, dhi, false, is_identity_rodata_ptr);
    }
    publish_u64(&RODATA_RELOC_COUNT, n);
    let mut w = uart::raw();
    let _ = writeln!(w, "ident: ro-reloc n={}", n);
    true
}

/// Unmap identity `.rodata` (ADR-025). High twin stays RO+X.
///
/// `.data` / `.bss` / linker stacks / heap stay mapped: SP and
/// `GlobalAlloc` still use identity VAs. Must run after the live
/// `.text` tear and the `.rodata` pointer rewrite.
#[allow(dead_code)]
pub fn tear_identity_rodata() -> bool {
    if !high_split_ready() || !pc_is_high() || !identity_live_ready() {
        return false;
    }
    let lo = rodata_start();
    let hi = ident_tear_page();
    if lo & (PAGE - 1) != 0 || hi & (PAGE - 1) != 0 {
        return false;
    }
    if lo < text_end() || hi <= lo || hi > data_start() {
        return false;
    }
    if lo != text_end() {
        return false;
    }
    let pages = (hi - lo) / PAGE;
    if pages < 1 {
        return false;
    }
    if !is_mapped(lo) || !is_readonly(lo) {
        return false;
    }
    if !high_mapped(to_high_va(lo)) {
        return false;
    }
    {
        let g = &mut lock_tables();
        let mut va = lo;
        unsafe {
            while va < hi {
                if !unmap_identity_page(g, va) {
                    return false;
                }
                if !unmap_user_ram_page(g, va) {
                    return false;
                }
                va += PAGE;
            }
        }
        dsb_ish();
    }
    let mut va = lo;
    while va < hi {
        tlbi_va(va);
        va += PAGE;
    }
    if is_mapped(lo) || user_mapped(lo) || is_mapped(hi - PAGE) {
        return false;
    }
    if !is_mapped(KERNEL_TEXT) || !is_executable(KERNEL_TEXT) {
        return false;
    }
    if !is_mapped(data_start()) {
        return false;
    }
    if !high_mapped(to_high_va(lo)) {
        return false;
    }
    publish_u64(&TORN_RODATA_PAGES, pages);
    publish_flag(&IDENTITY_RODATA_OK, true);
    let mut w = uart::raw();
    let _ = writeln!(
        w,
        "ident: rodata lo={:#x} hi={:#x} pages={}",
        lo, hi, pages
    );
    true
}

/// True when `w` is an 8-byte-aligned identity address in `.data` /
/// `.bss` / linker stacks (`[__data_start, __kernel_end)`). Excludes
/// valid page-table descriptors (those have low bits set).
fn is_identity_data_ptr(w: u64) -> bool {
    if is_high_va(w) || w & 7 != 0 {
        return false;
    }
    let p = identity_pa(w);
    let kend = frame::kernel_end();
    p >= data_start() && p < kend
}

/// First page past `__kernel_end` (exclusive end of the data/stack tear).
fn data_tear_end() -> u64 {
    let kend = frame::kernel_end();
    (kend + PAGE - 1) & !(PAGE - 1)
}

/// Rewrite identity pointers *into* `.data`/`.bss`/stacks (ADR-037).
///
/// Runs **before** the `.rodata` tear so identity `.rodata` is still
/// walkable. `n == 0` is allowed. Does not unmap. Heap is not in range.
#[allow(dead_code)]
pub fn rewrite_identity_data_ptrs() -> bool {
    if !high_split_ready() || !pc_is_high() || !identity_live_ready() {
        return false;
    }
    if identity_rodata_ready() || identity_data_ready() {
        return false;
    }
    let ro_lo = rodata_start();
    let ro_hi = ident_tear_page();
    if ro_lo < text_end() || ro_hi <= ro_lo || ro_hi > data_start() {
        return false;
    }
    if !is_mapped(ro_lo) {
        return false;
    }
    let dlo = data_start();
    let dhi = data_tear_end();
    if dhi <= dlo || (dlo & (PAGE - 1)) != 0 {
        return false;
    }
    let mut n = rewrite_ptr_range(ro_lo, ro_hi, true, is_identity_data_ptr);
    n += rewrite_ptr_range(dlo, dhi, false, is_identity_data_ptr);
    publish_u64(&DATA_RELOC_COUNT, n);
    let mut w = uart::raw();
    let _ = writeln!(w, "ident: data-reloc n={}", n);
    true
}

/// Move SP (SP_EL0) and SP_EL1 to the TTBR1 twins of the same pages.
///
/// Call only while identity stack pages are still mapped. Physical
/// contents are unchanged; only the VA tag moves.
#[allow(dead_code)]
pub fn relocate_stacks_high() -> bool {
    if !high_split_ready() || !pc_is_high() {
        return false;
    }
    let mut sp: u64;
    unsafe {
        core::arch::asm!("mov {s}, sp", s = out(reg) sp, options(nomem, nostack, preserves_flags));
    }
    let sp_ia = identity_pa(sp);
    let thr_lo = crate::exception::thread_stack_bottom();
    let thr_hi = crate::exception::thread_stack_top();
    if sp_ia < thr_lo || sp_ia > thr_hi {
        return false;
    }
    let sp_high = to_high_va(sp_ia);
    let exc_high = to_high_va(crate::exception::exc_stack_top());
    if !high_mapped(sp_high) || !high_mapped(exc_high - 1) {
        return false;
    }
    unsafe {
        core::arch::asm!(
            "msr spsel, #1",
            "mov sp, {exc}",
            "msr spsel, #0",
            "mov sp, {thr}",
            "isb",
            exc = in(reg) exc_high,
            thr = in(reg) sp_high,
            options(preserves_flags),
        );
    }
    let mut sp2: u64;
    unsafe {
        core::arch::asm!("mov {s}, sp", s = out(reg) sp2, options(nomem, nostack, preserves_flags));
    }
    is_high_va(sp2)
}

/// Unmap identity `.data`/`.bss`/linker stacks (ADR-037). High twins stay.
///
/// Requires the data pointer rewrite and a high SP. Heap at/after
/// `__kernel_end` stays identity-mapped. Must run after the `.rodata` tear.
#[allow(dead_code)]
pub fn tear_identity_data() -> bool {
    if !high_split_ready() || !pc_is_high() || !identity_rodata_ready() {
        return false;
    }
    if identity_data_ready() {
        return false;
    }
    let mut sp: u64;
    unsafe {
        core::arch::asm!("mov {s}, sp", s = out(reg) sp, options(nomem, nostack, preserves_flags));
    }
    if !is_high_va(sp) {
        return false;
    }
    let lo = data_start();
    let hi = data_tear_end();
    if lo & (PAGE - 1) != 0 || hi & (PAGE - 1) != 0 || hi <= lo {
        return false;
    }
    if !is_mapped(lo) {
        return false;
    }
    if !high_mapped(to_high_va(lo)) {
        return false;
    }
    let pages = (hi - lo) / PAGE;
    if pages < 1 {
        return false;
    }
    {
        let g = &mut lock_tables();
        let mut va = lo;
        unsafe {
            while va < hi {
                // Guard holes are already clear; clearing again is fine.
                if !unmap_identity_page(g, va) {
                    return false;
                }
                let _ = unmap_user_ram_page(g, va);
                va += PAGE;
            }
        }
        dsb_ish();
    }
    let mut va = lo;
    while va < hi {
        tlbi_va(va);
        va += PAGE;
    }
    if is_mapped(lo) || is_mapped(hi - PAGE) {
        return false;
    }
    if !is_mapped(KERNEL_TEXT) || !is_executable(KERNEL_TEXT) {
        return false;
    }
    // Heap / frames start at __kernel_end — stay identity-mapped until ADR-038.
    if !is_mapped(frame::kernel_end()) {
        return false;
    }
    if !high_mapped(to_high_va(lo)) {
        return false;
    }
    publish_u64(&TORN_DATA_PAGES, pages);
    publish_flag(&IDENTITY_DATA_OK, true);
    let mut w = uart::raw();
    let _ = writeln!(
        w,
        "ident: data lo={:#x} hi={:#x} pages={}",
        lo, hi, pages
    );
    true
}

/// True when `w` is an 8-byte-aligned identity address inside the heap pool.
fn is_identity_heap_ptr(w: u64) -> bool {
    if is_high_va(w) || w & 7 != 0 {
        return false;
    }
    let p = identity_pa(w);
    let lo = crate::heap::heap_pa();
    let hi = crate::heap::heap_pa_end();
    lo != 0 && p >= lo && p < hi
}

/// Rewrite leftover identity pointers *into* the heap (ADR-038).
///
/// Walks high `.data`/stacks (identity already torn) and the heap pool
/// via the TTBR1 twin. `n == 0` is allowed when `heap::init` already
/// installed high VAs. Does not unmap.
#[allow(dead_code)]
pub fn rewrite_identity_heap_ptrs() -> bool {
    if !high_split_ready() || !pc_is_high() || !identity_data_ready() {
        return false;
    }
    if identity_heap_ready() {
        return false;
    }
    let hlo = crate::heap::heap_pa();
    let hhi = crate::heap::heap_pa_end();
    if hlo == 0 || hhi <= hlo || (hlo & (PAGE - 1)) != 0 {
        return false;
    }
    if !is_mapped(hlo) {
        return false;
    }
    if !high_mapped(to_high_va(hlo)) {
        return false;
    }
    // Do not walk live stacks / page-table .bss (ADR-037 already tore
    // identity `.data`). heap::init installed high VAs, so leftover
    // identity heap words live only in the pool itself (free-list).
    let n = rewrite_ptr_range_high(hlo, hhi, is_identity_heap_ptr);
    publish_u64(&HEAP_RELOC_COUNT, n);
    let mut w = uart::raw();
    let _ = writeln!(w, "ident: heap-reloc n={}", n);
    true
}

/// Unmap identity heap pages (ADR-038). High twins stay.
///
/// Requires high `GlobalAlloc` VAs and the pointer rewrite. Frames
/// after the heap pool stay identity-mapped until [ADR-049].
#[allow(dead_code)]
pub fn tear_identity_heap() -> bool {
    if !high_split_ready() || !pc_is_high() || !identity_data_ready() {
        return false;
    }
    if identity_heap_ready() {
        return false;
    }
    let lo = crate::heap::heap_pa();
    let hi = crate::heap::heap_pa_end();
    if lo & (PAGE - 1) != 0 || hi & (PAGE - 1) != 0 || hi <= lo {
        return false;
    }
    if !crate::heap::is_ready() || !is_high_va(crate::heap::heap_base()) {
        return false;
    }
    if !is_mapped(lo) {
        return false;
    }
    if !high_mapped(to_high_va(lo)) {
        return false;
    }
    let pages = (hi - lo) / PAGE;
    if pages < 1 {
        return false;
    }
    {
        let g = &mut lock_tables();
        let mut va = lo;
        unsafe {
            while va < hi {
                if !unmap_identity_page(g, va) {
                    return false;
                }
                let _ = unmap_user_ram_page(g, va);
                va += PAGE;
            }
        }
        dsb_ish();
    }
    let mut va = lo;
    while va < hi {
        tlbi_va(va);
        va += PAGE;
    }
    if is_mapped(lo) || is_mapped(hi - PAGE) {
        return false;
    }
    if !is_mapped(KERNEL_TEXT) || !is_executable(KERNEL_TEXT) {
        return false;
    }
    // Remaining frame pool after the heap stays identity-mapped until ADR-049.
    if !is_mapped(hi) {
        return false;
    }
    if !high_mapped(to_high_va(lo)) {
        return false;
    }
    publish_u64(&TORN_HEAP_PAGES, pages);
    publish_flag(&IDENTITY_HEAP_OK, true);
    let mut w = uart::raw();
    let _ = writeln!(
        w,
        "ident: heap lo={:#x} hi={:#x} pages={}",
        lo, hi, pages
    );
    true
}

/// Unmap leftover identity frame RAM after the torn heap (ADR-049).
///
/// Range is `[heap_pa_end, pool_end)`. High twins stay (`L2_HIGH_RAM`).
/// Full 2 MiB L2 blocks are cleared as one slot; partial edge blocks are
/// punched page-by-page. `_start` / boot stub stay. One `TLBI VMALLE1`
/// after the bulk unmap (boot-time only).
#[allow(dead_code)]
pub fn tear_identity_ram() -> bool {
    if !high_split_ready() || !pc_is_high() || !identity_heap_ready() {
        return false;
    }
    if identity_ram_ready() {
        return false;
    }
    let lo = crate::heap::heap_pa_end();
    let hi = frame::pool_end();
    if lo == 0 || hi <= lo || (lo & (PAGE - 1)) != 0 || (hi & (PAGE - 1)) != 0 {
        return false;
    }
    // Never touch the boot stub or live image below the heap.
    if lo <= boot_stub_end() || lo <= KERNEL_TEXT {
        return false;
    }
    if !is_mapped(lo) {
        return false;
    }
    if !high_mapped(to_high_va(lo)) {
        return false;
    }
    // Plant magic on the *last* leftover page via the high twin.
    // The first leftover page is the next `frame::alloc` bump target and
    // would be overwritten before the serial probe runs.
    const RAM_MAGIC: u64 = 0x4354_4F53_5241_4D21; // "CTOSRAM!"
    let magic_pa = hi - PAGE;
    unsafe {
        core::ptr::write_volatile(to_high_va(magic_pa) as *mut u64, RAM_MAGIC);
        dcache_civac(to_high_va(magic_pa));
        dsb_ish();
    }
    let mut pages: u64 = 0;
    {
        let g = &mut lock_tables();
        let mut va = lo;
        unsafe {
            while va < hi {
                let block = va & !(L2_BLOCK - 1);
                let block_end = block + L2_BLOCK;
                let tear_hi = if hi < block_end { hi } else { block_end };
                if va == block && tear_hi == block_end {
                    // Whole 2 MiB: clear the L2 slot (block or table).
                    let l2i = ((va >> 21) & 0x1ff) as usize;
                    l2_ram_slot(g, l2i).write(0);
                    pages += L2_BLOCK / PAGE;
                    va = block_end;
                } else {
                    while va < tear_hi {
                        if !unmap_identity_page(g, va) {
                            return false;
                        }
                        let _ = unmap_user_ram_page(g, va);
                        pages += 1;
                        va += PAGE;
                    }
                }
            }
        }
        dsb_ish();
    }
    // Bulk invalidate once — range is tens of thousands of pages.
    tlbi_all();
    if pages < 1 {
        return false;
    }
    if is_mapped(lo) || (hi > lo && is_mapped(hi - PAGE)) {
        return false;
    }
    if !is_mapped(KERNEL_TEXT) || !is_executable(KERNEL_TEXT) {
        return false;
    }
    if !high_mapped(to_high_va(lo)) {
        return false;
    }
    let word = unsafe { core::ptr::read_volatile(to_high_va(magic_pa) as *const u64) };
    if word != 0x4354_4F53_5241_4D21 {
        return false;
    }
    publish_u64(&TORN_RAM_PAGES, pages);
    publish_flag(&IDENTITY_RAM_OK, true);
    let mut w = uart::raw();
    let _ = writeln!(
        w,
        "ident: ram lo={:#x} hi={:#x} pages={}",
        lo, hi, pages
    );
    true
}

/// Unmap the ADR-086 identity leftovers I2 / I4 / I5 (ADR-087).
///
/// Kernel **and** user TTBR0 (ASID-B shares the kernel RAM L2). High twins
/// stay. `_start` / boot-stub page stays (never yanked, never moved).
/// `pages` counts only pages that were still mapped, so the serial line
/// cannot overstate the tear. One boot-time `TLBI VMALLE1` afterwards.
#[allow(dead_code)]
pub fn tear_identity_leftovers() -> bool {
    if !high_split_ready() || !pc_is_high() || !identity_ram_ready() {
        return false;
    }
    if identity_left_ready() {
        return false;
    }
    let ranges = leftover_ranges();
    for (lo, hi) in ranges {
        if lo & (PAGE - 1) != 0 || hi & (PAGE - 1) != 0 || hi < lo {
            return false;
        }
        // Never touch `_start` / the boot stub page.
        if lo < boot_stub_end() && hi > KERNEL_TEXT {
            return false;
        }
    }
    let mut counts = [0u64; 3];
    let mut ucounts = [0u64; 3];
    let mut first = [0u64; 3];
    {
        let g = &mut lock_tables();
        for (r, (lo, hi)) in ranges.iter().enumerate() {
            let mut va = *lo;
            while va < *hi {
                let kmapped = walk_leaf(l1_pa(), va).is_some();
                let umapped = walk_leaf(l1_user_pa(), va).is_some();
                if kmapped {
                    if counts[r] == 0 {
                        first[r] = va;
                    }
                    counts[r] += 1;
                    unsafe {
                        if !unmap_identity_page(g, va) {
                            return false;
                        }
                    }
                }
                if umapped {
                    ucounts[r] += 1;
                    unsafe {
                        if !unmap_user_ram_page(g, va) {
                            return false;
                        }
                    }
                }
                va += PAGE;
            }
        }
        dsb_ish();
    }
    tlbi_all();
    for (lo, hi) in ranges {
        let mut va = lo;
        while va < hi {
            if is_mapped(va) || user_mapped(va) {
                return false;
            }
            va += PAGE;
        }
    }
    if !is_mapped(KERNEL_TEXT) || !is_executable(KERNEL_TEXT) {
        return false;
    }
    if counts[0] < 1 || counts[1] < 1 {
        return false;
    }
    publish_u64(&TORN_LOW_PAGES, counts[0]);
    publish_u64(&TORN_TAIL_PAGES, counts[1]);
    publish_u64(&TORN_KEND_PAGES, counts[2]);
    publish_flag(&IDENTITY_LEFT_OK, true);
    let mut w = uart::raw();
    let names = ["low", "tail", "kend"];
    for r in 0..3 {
        let lo = if counts[r] > 0 { first[r] } else { ranges[r].0 };
        let _ = writeln!(
            w,
            "ident: {} lo={:#x} hi={:#x} pages={} user={}",
            names[r], lo, ranges[r].1, counts[r], ucounts[r]
        );
    }
    true
}

/// ADR-088: 2 MiB MMIO blocks that get a TTBR1 Device alias: GICv2
/// (`0x0800_0000`: GICD + GICC), PL011 (`0x0900_0000`), virtio-mmio
/// (`0x0a00_0000`: 32 x 0x200 transports). Built from immediates, not a
/// `.rodata` table (the ADR-020/025 pointer rewrite relocates tables).
fn mmio_high_blocks() -> [u64; 3] {
    [0x0800_0000, 0x0900_0000, 0x0a00_0000]
}

fn l2_device_block(pa: u64) -> u64 {
    (pa & !(L2_BLOCK - 1))
        | DESC_VALID
        | (ATTR_DEVICE << 2)
        | DESC_AF
        | DESC_SH_OUTER
        | DESC_UXN
        | DESC_PXN
}

/// CPU VA for a device register PA (ADR-088). Identity until
/// `enable_mmio_high`, then the TTBR1 Device alias. Safe pre-MMU (plain load).
#[inline(always)]
pub fn mmio_va(pa: usize) -> usize {
    if MMIO_HIGH_OK.load(core::sync::atomic::Ordering::Relaxed) {
        pa.wrapping_add(TTBR1_OFFSET as usize)
    } else {
        pa
    }
}

#[allow(dead_code)]
pub fn mmio_high_ready() -> bool {
    MMIO_HIGH_OK.load(core::sync::atomic::Ordering::SeqCst)
}

#[allow(dead_code)]
pub fn identity_mmio_ready() -> bool {
    load_flag(&IDENTITY_MMIO_OK)
}

/// Device MMIO stays XN on whichever alias is live (W^X probe, ADR-088).
#[allow(dead_code)]
pub fn mmio_xn(pa: u64) -> bool {
    let high = high_pxn_for(to_high_va(pa)) == Some(true);
    if identity_mmio_ready() {
        high && pxn_for(pa).is_none()
    } else {
        high && pxn_for(pa) == Some(true)
    }
}

/// Switch every driver to the TTBR1 Device alias (ADR-088). Call after the
/// high split, before any identity MMIO is torn. Prints `ident: mmio-high`.
#[allow(dead_code)]
pub fn enable_mmio_high() -> bool {
    if !mmu_enabled() || !high_split_ready() {
        return false;
    }
    for pa in mmio_high_blocks() {
        let va = to_high_va(pa);
        if high_pxn_for(va) != Some(true) {
            return false;
        }
    }
    dsb_ish();
    MMIO_HIGH_OK.store(true, core::sync::atomic::Ordering::SeqCst);
    dsb_ish();
    isb();
    let mut w = uart::raw();
    let _ = writeln!(
        w,
        "ident: mmio-high gic={:#x} uart={:#x} virtio={:#x}",
        mmio_va(0x0800_0000),
        mmio_va(0x0900_0000),
        mmio_va(0x0a00_0000)
    );
    true
}

/// Clear the identity MMIO L1 block (I1) from kernel TTBR0 and the ASID-B
/// clone (ADR-088). User TTBR0 never had it. One boot-time `TLBI VMALLE1`.
#[allow(dead_code)]
pub fn tear_identity_mmio() -> bool {
    if !mmio_high_ready() || !identity_left_ready() || identity_mmio_ready() {
        return false;
    }
    {
        let g = &mut lock_tables();
        unsafe {
            if l1_slot(g, 0).read() & DESC_VALID == 0 {
                return false;
            }
            l1_slot(g, 0).write(0);
            if l1_asid_b_slot(g, 0).read() & DESC_VALID != 0 {
                l1_asid_b_slot(g, 0).write(0);
            }
        }
        dsb_ish();
    }
    tlbi_all();
    if is_mapped(0x0900_0000) || is_mapped(0x0800_0000) || is_mapped(0x0a00_0000) {
        return false;
    }
    if !is_mapped(KERNEL_TEXT) {
        return false;
    }
    publish_flag(&IDENTITY_MMIO_OK, true);
    let mut w = uart::raw();
    let _ = writeln!(w, "ident: mmio lo=0x0 hi=0x40000000 l1=1");
    true
}

/// ADR-087 allowlist of identity (VA == PA) TTBR0 leaves after M1:
/// I1 MMIO 1 GiB Device block (M2 / D3) and I3 boot-stub page (M3 / D2).
/// Anything else identity-mapped in kernel, user or ASID-B TTBR0 is a leak.
/// ADR-088 (M2): I1 is torn, so only the I3 boot-stub page remains
/// (sponsor D2: the one documented identity exception).
pub const INV_ALLOW: [(u64, u64); 1] = [(KERNEL_TEXT, KERNEL_TEXT + PAGE)];

/// Result of one TTBR0 identity walk (ADR-087).
#[derive(Clone, Copy, Default)]
pub struct IdentInventory {
    /// Coalesced identity ranges per root: kernel, user, ASID-B.
    pub ranges: [u32; 3],
    /// Ranges not inside one `INV_ALLOW` entry (or EL0-accessible).
    pub leaks: u32,
    /// Per root: a leak covered `query` (negative probe).
    pub query_hit: [bool; 3],
}

const INV_ROOT_TAGS: [&str; 3] = ["k", "u", "a"];

fn inv_allowed(lo: u64, hi: u64, attrs: u64) -> bool {
    if attrs & DESC_AP_EL0 != 0 {
        return false;
    }
    // `INV_ALLOW` may be promoted to `.rodata`, where the ADR-020/025
    // identity-pointer rewrite turns `0x4008_0000`-like words into TTBR1
    // aliases. Compare physical bounds, never raw loaded words.
    INV_ALLOW
        .iter()
        .any(|&(alo, ahi)| lo >= identity_pa(alo) && hi <= identity_pa(ahi - 1) + 1)
}

/// Walk one TTBR0 root; call `f(lo, hi, attrs)` per coalesced identity run.
/// Non-identity leaves (map window, user pages) end a run and are skipped.
unsafe fn walk_identity_runs(root: u64, f: &mut dyn FnMut(u64, u64, u64)) {
    const OA: u64 = 0x0000_ffff_ffff_f000;
    let keep = DESC_AP_EL0 | DESC_AP_RO | DESC_PXN | DESC_UXN | (7 << 2);
    let mut run: Option<(u64, u64, u64)> = None;
    let mut leaf = |va: u64, size: u64, d: u64, run: &mut Option<(u64, u64, u64)>| {
        let pa = d & OA & !(size - 1);
        let attrs = d & keep;
        if pa != va {
            if let Some(r) = run.take() {
                f(r.0, r.1, r.2);
            }
            return;
        }
        if let Some(r) = run {
            if r.1 == va && r.2 == attrs {
                r.1 = va + size;
                return;
            }
            f(r.0, r.1, r.2);
        }
        *run = Some((va, va + size, attrs));
    };
    for l1i in 0..512usize {
        let l1e = desc_at(root, l1i);
        let va1 = (l1i as u64) << 30;
        if l1e & DESC_VALID == 0 {
            continue;
        }
        if l1e & DESC_TABLE == 0 {
            leaf(va1, 1 << 30, l1e, &mut run);
            continue;
        }
        for l2i in 0..512usize {
            let l2e = desc_at(l1e & OA, l2i);
            let va2 = va1 + ((l2i as u64) << 21);
            if l2e & DESC_VALID == 0 {
                continue;
            }
            if l2e & DESC_TABLE == 0 {
                leaf(va2, 1 << 21, l2e, &mut run);
                continue;
            }
            for l3i in 0..512usize {
                let l3e = desc_at(l2e & OA, l3i);
                if l3e & DESC_VALID == 0 {
                    continue;
                }
                leaf(va2 + ((l3i as u64) << 12), PAGE, l3e, &mut run);
            }
        }
    }
    if let Some(r) = run {
        f(r.0, r.1, r.2);
    }
}

/// Caller holds `TABLES`. `print` emits `ident: inv-range` / `ident: inv-leak`.
unsafe fn inventory_locked(print: bool, query: Option<u64>) -> IdentInventory {
    let roots = [l1_pa(), l1_user_pa(), l1_asid_b_pa()];
    let mut inv = IdentInventory::default();
    for (r, root) in roots.iter().enumerate() {
        if desc_at(*root, 1) & DESC_VALID == 0 && desc_at(*root, 0) & DESC_VALID == 0 {
            // ASID-B is empty until `prepare_asid_b_tables`.
            continue;
        }
        let tag = INV_ROOT_TAGS[r];
        walk_identity_runs(*root, &mut |lo, hi, attrs| {
            inv.ranges[r] += 1;
            let ok = inv_allowed(lo, hi, attrs);
            if !ok {
                inv.leaks += 1;
                if let Some(q) = query {
                    if q >= lo && q < hi {
                        inv.query_hit[r] = true;
                    }
                }
            }
            if print {
                let mut w = uart::raw();
                let kind = if (attrs >> 2) & 7 == ATTR_DEVICE { "dev" } else { "mem" };
                let el1 = if attrs & DESC_AP_RO != 0 { "ro" } else { "rw" };
                let x = if attrs & DESC_PXN == 0 { "x" } else { "nx" };
                let _ = writeln!(
                    w,
                    "ident: {} {} lo={:#x} hi={:#x} {} {} {}{}",
                    if ok { "inv-range" } else { "inv-leak" },
                    tag,
                    lo,
                    hi,
                    kind,
                    el1,
                    x,
                    if attrs & DESC_AP_EL0 != 0 { " el0" } else { "" }
                );
            }
        });
    }
    inv
}

/// ADR-087 negative probe (opt-in feature): persistently plant one identity
/// page at `VIRT_RAM_BASE` in kernel TTBR0. Never accessed.
#[cfg(feature = "inv-leak-probe")]
pub fn plant_persistent_leak() -> bool {
    let plant = frame::VIRT_RAM_BASE;
    let g = &mut lock_tables();
    unsafe {
        let Some(l3) = l3_pa_for_ram_block(g, ((plant >> 21) & 0x1ff) as usize) else {
            return false;
        };
        l3_write(g, l3, ((plant >> 12) & 0x1ff) as usize, l3_page_flags(plant, false, true));
    }
    dsb_ish();
    true
}

/// Walk kernel / user / ASID-B TTBR0 and report identity leaves (ADR-087).
#[allow(dead_code)]
pub fn identity_inventory(print: bool) -> IdentInventory {
    let _g = lock_tables();
    unsafe { inventory_locked(print, None) }
}

/// Negative probe (ADR-087): plant one identity page at `VIRT_RAM_BASE`
/// (an I2 page torn by `tear_identity_leftovers`) in kernel TTBR0, then in
/// user TTBR0, and require the walk to flag each as a leak; remove the plant
/// and require a clean walk. Returns `(kernel_caught, user_caught, clean)`.
/// The plant is never accessed; one `TLBI VAAE1` after removal.
#[allow(dead_code)]
pub fn inventory_negative_probe() -> (bool, bool, bool) {
    let plant = frame::VIRT_RAM_BASE;
    if !identity_left_ready() || plant == KERNEL_TEXT {
        return (false, false, false);
    }
    let l2i = ((plant >> 21) & 0x1ff) as usize;
    let l3i = ((plant >> 12) & 0x1ff) as usize;
    let (mut k, mut u) = (false, false);
    {
        let g = &mut lock_tables();
        unsafe {
            if let Some(l3) = l3_pa_for_ram_block(g, l2i) {
                if desc_at(l3, l3i) & DESC_VALID == 0 {
                    l3_write(g, l3, l3i, l3_page_flags(plant, false, true));
                    dsb_ish();
                    k = inventory_locked(false, Some(plant)).query_hit[0];
                    l3_write(g, l3, l3i, 0);
                    dsb_ish();
                }
            }
            if let Some(l3) = l3_pa_for_user_block(g, l2i) {
                if desc_at(l3, l3i) & DESC_VALID == 0 {
                    l3_write(g, l3, l3i, l3_page_flags(plant, false, true));
                    dsb_ish();
                    u = inventory_locked(false, Some(plant)).query_hit[1];
                    l3_write(g, l3, l3i, 0);
                    dsb_ish();
                }
            }
        }
    }
    tlbi_va(plant);
    let clean = identity_inventory(false).leaks == 0 && !is_mapped(plant) && !user_mapped(plant);
    (k, u, clean)
}

// ---------------------------------------------------------------------------
// ADR-092 (G1): fail-closed EL0-reachability walk.
//
// A leaf is *EL0-reachable* when EL0 may load/store it (AP[1] set) or fetch
// it (UXN clear). Table-level APTable/UXNTable bits are ignored, which can
// only over-count (this kernel never sets them). Every EL0-reachable run in
// kernel / user / ASID-B TTBR0 must sit inside one `EL0_ALLOW` VA range, be
// Normal memory, be backed by frame-pool frames outside the heap (never the
// image / stacks / static page tables below `pool_start`, never MMIO, never
// outside RAM), and must not be EL0-writable and EL0-executable at once.
// TTBR1 (`h`) must have no EL0-reachable leaf at all.
// ---------------------------------------------------------------------------

/// ADR-092 (G2) EL0 read-only store-target page.
pub const EL0_STORE_RO_VA: u64 = MAP_WINDOW + 9 * PAGE;

/// ADR-124 opt-in EL0 tiny LM slots inside `MAP_WINDOW` (strictly below
/// `REACH_PLANT_VA_SLOT` at `0x8019_0000`). Standard 3-page apps cannot map
/// into these slots (`AppLimits::default_limits()` refuses them).
pub const LM_RO_VA: u64 = MAP_WINDOW + 16 * PAGE;       // 0x8001_0000 (64 KiB, RO+NX)
pub const LM_RO_END: u64 = MAP_WINDOW + 32 * PAGE;      // 0x8002_0000
pub const LM_TEXT_VA: u64 = MAP_WINDOW + 32 * PAGE;     // 0x8002_0000 (224 KiB since ADR-127, XO+PXN)
pub const LM_TEXT_END: u64 = MAP_WINDOW + 88 * PAGE;    // 0x8005_8000 (ADR-127: 224 KiB for +dotprod)
pub const LM_RW_VA: u64 = MAP_WINDOW + 88 * PAGE;       // 0x8005_8000 (640 KiB, RW+NX)
pub const LM_RW_END: u64 = MAP_WINDOW + 248 * PAGE;     // 0x800f_8000
pub const LM_STACK_PAGES: usize = 8;                    // 32 KiB stack at top of lm-rw (was 4 pages / 16 KiB before engine-core@b6038b2)
pub const LM_STACK_TOP: u64 = LM_RW_END;                // 0x800f_8000
pub const LM_MODEL_VA: u64 = MAP_WINDOW + 248 * PAGE;   // 0x800f_8000 (512 KiB, RO+NX)
pub const LM_MODEL_END: u64 = MAP_WINDOW + 376 * PAGE;  // 0x8017_8000

/// ADR-092 / ADR-124 allowlist of EL0-reachable VA ranges: the five standard
/// 3-page map-window slots plus the four bounded opt-in ADR-124 EL0 LM slots.
/// Any EL0 leaf elsewhere (including `REACH_PLANT_VA_SLOT` at `0x8019_0000`)
/// fails the walk.
pub const EL0_ALLOW: [(u64, u64, &str); 9] = [
    // Loader: rust-lld ELF-header PT_LOAD page (EL0-RO).
    (MAP_WINDOW, MAP_WINDOW + PAGE, "app-hdr"),
    // `EL0_PAGE`: loaded app text / rodata and the EL0 probe trampolines.
    (EL0_PAGE, EL0_PAGE + PAGE, "app-text"),
    // libctos CRT stack (`EL0_PAGE + 4 KiB`) and the PAN probe page.
    (EL0_PAGE + PAGE, EL0_PAGE + 2 * PAGE, "crt-stack-pan"),
    // Loader user stack.
    (LOADER_STACK_VA, LOADER_STACK_VA + PAGE, "user-stack"),
    // ADR-092 G2 read-only store target.
    (EL0_STORE_RO_VA, EL0_STORE_RO_VA + PAGE, "store-ro"),
    // ADR-124 opt-in EL0 tiny LM slots (RO, XO text, RW heap+stack, RO model).
    (LM_RO_VA, LM_RO_END, "lm-ro"),
    (LM_TEXT_VA, LM_TEXT_END, "lm-text"),
    (LM_RW_VA, LM_RW_END, "lm-rw"),
    (LM_MODEL_VA, LM_MODEL_END, "lm-model"),
];

/// Result of one EL0-reachability walk (ADR-092).
#[derive(Clone, Copy, Default)]
pub struct El0Reach {
    /// EL0-reachable 4 KiB pages per root: kernel, user, ASID-B, TTBR1.
    pub pages: [u32; 4],
    /// Coalesced EL0-reachable runs per root.
    pub runs: [u32; 4],
    /// Runs that break a rule.
    pub leaks: u32,
    /// Per root: a leak covered `query` (negative probe).
    pub query_hit: [bool; 4],
    /// Rule the query-hit run broke (negative probe).
    pub query_why: &'static str,
}

pub const REACH_ROOT_TAGS: [&str; 4] = ["k", "u", "a", "h"];

/// Physical bounds that count as kernel memory for the ADR-092 PA rule.
#[derive(Clone, Copy)]
struct KernelPa {
    pool_lo: u64,
    pool_hi: u64,
    heap_lo: u64,
    heap_hi: u64,
}

fn kernel_pa_bounds() -> KernelPa {
    KernelPa {
        pool_lo: frame::pool_start(),
        pool_hi: frame::pool_end(),
        heap_lo: crate::heap::heap_pa(),
        heap_hi: crate::heap::heap_pa_end(),
    }
}

fn el0_reachable(d: u64) -> bool {
    d & DESC_AP_EL0 != 0 || d & DESC_UXN == 0
}

/// Why a run is not allowed (`None` = allowed).
fn reach_violation(root: usize, lo: u64, hi: u64, pa: u64, attrs: u64, k: &KernelPa) -> Option<&'static str> {
    if root == 3 {
        return Some("ttbr1");
    }
    if (attrs >> 2) & 7 == ATTR_DEVICE {
        return Some("device");
    }
    let pa_hi = pa + (hi - lo);
    if k.pool_lo == 0 || pa < k.pool_lo || pa_hi > k.pool_hi {
        return Some("kernel-pa");
    }
    if k.heap_lo != 0 && pa < k.heap_hi && pa_hi > k.heap_lo {
        return Some("heap-pa");
    }
    let el0_w = attrs & DESC_AP_EL0 != 0 && attrs & DESC_AP_RO == 0;
    if el0_w && attrs & DESC_UXN == 0 {
        return Some("el0-wx");
    }
    if !EL0_ALLOW.iter().any(|&(alo, ahi, _)| lo >= alo && hi <= ahi) {
        return Some("va");
    }
    None
}

/// Walk every valid leaf of one root; `f(va, size, desc)`.
unsafe fn walk_leaves(root: u64, base: u64, f: &mut dyn FnMut(u64, u64, u64)) {
    const OA: u64 = 0x0000_ffff_ffff_f000;
    for l1i in 0..512usize {
        let l1e = desc_at(root, l1i);
        let va1 = base + ((l1i as u64) << 30);
        if l1e & DESC_VALID == 0 {
            continue;
        }
        if l1e & DESC_TABLE == 0 {
            f(va1, 1 << 30, l1e);
            continue;
        }
        for l2i in 0..512usize {
            let l2e = desc_at(l1e & OA, l2i);
            let va2 = va1 + ((l2i as u64) << 21);
            if l2e & DESC_VALID == 0 {
                continue;
            }
            if l2e & DESC_TABLE == 0 {
                f(va2, 1 << 21, l2e);
                continue;
            }
            for l3i in 0..512usize {
                let l3e = desc_at(l2e & OA, l3i);
                if l3e & DESC_VALID == 0 {
                    continue;
                }
                f(va2 + ((l3i as u64) << 12), PAGE, l3e);
            }
        }
    }
}

/// Caller holds `TABLES`. `print` emits `el0-reach: range` / `el0-reach: leak`.
unsafe fn el0_reach_locked(print: bool, query: Option<u64>, k: &KernelPa) -> El0Reach {
    const OA: u64 = 0x0000_ffff_ffff_f000;
    let keep = DESC_AP_EL0 | DESC_AP_RO | DESC_PXN | DESC_UXN | (7 << 2);
    let roots = [
        (l1_pa(), 0u64),
        (l1_user_pa(), 0),
        (l1_asid_b_pa(), 0),
        (l1_high_pa(), TTBR1_BASE),
    ];
    let mut out = El0Reach::default();
    for (r, &(root, base)) in roots.iter().enumerate() {
        // (lo, hi, pa, attrs)
        let mut run: Option<(u64, u64, u64, u64)> = None;
        let emit = |run: (u64, u64, u64, u64), out: &mut El0Reach| {
            let (lo, hi, pa, attrs) = run;
            out.runs[r] += 1;
            let bad = reach_violation(r, lo, hi, pa, attrs, k);
            if let Some(why) = bad {
                out.leaks += 1;
                if let Some(q) = query {
                    if q >= lo && q < hi {
                        out.query_hit[r] = true;
                        out.query_why = why;
                    }
                }
            }
            if print {
                let mut w = uart::raw();
                let _ = writeln!(
                    w,
                    "el0-reach: {} {} lo={:#x} hi={:#x} pa={:#x} {} {} {}{}",
                    if bad.is_some() { "leak" } else { "range" },
                    REACH_ROOT_TAGS[r],
                    lo,
                    hi,
                    pa,
                    if (attrs >> 2) & 7 == ATTR_DEVICE { "dev" } else { "mem" },
                    if attrs & DESC_AP_EL0 == 0 {
                        "el0-none"
                    } else if attrs & DESC_AP_RO != 0 {
                        "el0-ro"
                    } else {
                        "el0-rw"
                    },
                    if attrs & DESC_UXN == 0 { "el0-x" } else { "el0-nx" },
                    bad.map(why_suffix).unwrap_or("")
                );
            }
        };
        walk_leaves(root, base, &mut |va, size, d| {
            if !el0_reachable(d) {
                if let Some(x) = run.take() {
                    emit(x, &mut out);
                }
                return;
            }
            out.pages[r] += (size / PAGE) as u32;
            let pa = d & OA & !(size - 1);
            let attrs = d & keep;
            if let Some(x) = run.as_mut() {
                if x.1 == va && x.2 + (x.1 - x.0) == pa && x.3 == attrs {
                    x.1 = va + size;
                    return;
                }
            }
            if let Some(x) = run.take() {
                emit(x, &mut out);
            }
            run = Some((va, va + size, pa, attrs));
        });
        if let Some(x) = run.take() {
            emit(x, &mut out);
        }
    }
    out
}

fn why_suffix(why: &'static str) -> &'static str {
    match why {
        "ttbr1" => " why=ttbr1",
        "device" => " why=device",
        "kernel-pa" => " why=kernel-pa",
        "heap-pa" => " why=heap-pa",
        "el0-wx" => " why=el0-wx",
        _ => " why=va",
    }
}

/// Walk kernel / user / ASID-B TTBR0 and TTBR1 for EL0-reachable leaves (ADR-092).
#[allow(dead_code)]
pub fn el0_reach(print: bool) -> El0Reach {
    let k = kernel_pa_bounds();
    let _g = lock_tables();
    unsafe { el0_reach_locked(print, None, &k) }
}

/// ADR-092 negative-probe plant kinds.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ReachPlant {
    /// EL0-RO window page (allowlisted VA) backed by a kernel `.data` page.
    KernelPa,
    /// EL0-RO page backed by a pool frame at a VA outside `EL0_ALLOW`.
    Va,
    /// EL0-RO page backed by a pool frame in TTBR1.
    Ttbr1,
    /// EL0-RW **and** EL0-X page (pool frame) at an allowlisted VA.
    El0Wx,
}

/// Window slot for the `Va` plant: inside the map window, outside `EL0_ALLOW`.
pub const REACH_PLANT_VA_SLOT: usize = 400;
/// Empty `L3_HIGH` slot for the `Ttbr1` plant (`TTBR1_BASE + 256 * 4 KiB`).
pub const REACH_PLANT_H_SLOT: usize = 256;

/// `(va, slot pointer, descriptor)` for a plant; `None` if the slot is busy.
unsafe fn reach_plant_slot(g: &mut TablesGuard, kind: ReachPlant, kernel_pa: u64, pool_pa: u64) -> Option<(u64, *mut u64, u64)> {
    let (va, slot, desc) = match kind {
        ReachPlant::KernelPa => (LOADER_STACK_VA, l3_slot(g, 7), l3_page_el0_ro(kernel_pa)),
        ReachPlant::Va => (
            MAP_WINDOW + (REACH_PLANT_VA_SLOT as u64) * PAGE,
            l3_slot(g, REACH_PLANT_VA_SLOT),
            l3_page_el0_ro(pool_pa),
        ),
        ReachPlant::Ttbr1 => (
            TTBR1_BASE + (REACH_PLANT_H_SLOT as u64) * PAGE,
            l3_high_slot(g, REACH_PLANT_H_SLOT),
            l3_page_el0_ro(pool_pa),
        ),
        ReachPlant::El0Wx => (EL0_PAGE, l3_slot(g, 2), l3_page_el0_rw(pool_pa) & !DESC_UXN),
    };
    if slot.read() & DESC_VALID != 0 {
        return None;
    }
    Some((va, slot, desc))
}

/// ADR-092 negative probe: plant one EL0-reachable leaf of `kind`, walk,
/// remove it, invalidate. The plant is never accessed. Returns
/// `(planted va, walk)`; `None` if the slot was busy.
#[allow(dead_code)]
pub fn el0_reach_plant_probe(kind: ReachPlant, kernel_pa: u64, pool_pa: u64) -> Option<(u64, El0Reach)> {
    let k = kernel_pa_bounds();
    let res;
    let va;
    {
        let g = &mut lock_tables();
        unsafe {
            let (v, slot, desc) = reach_plant_slot(g, kind, kernel_pa, pool_pa)?;
            va = v;
            slot.write(desc);
            dsb_ish();
            res = el0_reach_locked(false, Some(va), &k);
            slot.write(0);
            dsb_ish();
        }
    }
    tlbi_va(va);
    Some((va, res))
}

/// ADR-097: plant an EL0 **execute-only** leaf (AP[1]=0, UXN clear; the app
/// text mapping) at the off-allowlist `Va` plant slot and walk. The walk
/// must still catch it (`why=va`, kernel + user roots): EL0-reachable means
/// `AP[1]` set **or** `UXN` clear, so an execute-only page cannot slip past a
/// read-permission-only rule. Returns `(va, walk, planted leaf)`.
pub fn el0_reach_xo_plant_probe(pool_pa: u64) -> Option<(u64, El0Reach, u64)> {
    let k = kernel_pa_bounds();
    let va = MAP_WINDOW + (REACH_PLANT_VA_SLOT as u64) * PAGE;
    let desc = l3_page_el0_xo(pool_pa);
    let res;
    {
        let g = &mut lock_tables();
        unsafe {
            let slot = l3_slot(g, REACH_PLANT_VA_SLOT);
            if slot.read() & DESC_VALID != 0 {
                return None;
            }
            slot.write(desc);
            dsb_ish();
            res = el0_reach_locked(false, Some(va), &k);
            slot.write(0);
            dsb_ish();
        }
    }
    tlbi_va(va);
    Some((va, res, desc))
}

/// ADR-092 leak-probe build: persistently leave an EL0-readable mapping of
/// kernel `.data` at `LOADER_STACK_VA`. Never accessed.
#[cfg(feature = "reach-leak-probe")]
pub fn plant_persistent_reach_leak(kernel_pa: u64) -> bool {
    let g = &mut lock_tables();
    unsafe {
        let Some((_, slot, desc)) = reach_plant_slot(g, ReachPlant::KernelPa, kernel_pa, 0) else {
            return false;
        };
        slot.write(desc);
    }
    dsb_ish();
    true
}

pub fn mmu_enabled() -> bool {
    sctlr_el1() & SCTLR_M != 0
}

#[allow(dead_code)] // `#[test_case]` + hello probe.
pub fn sctlr_el1() -> u64 {
    let v: u64;
    unsafe {
        core::arch::asm!("mrs {v}, sctlr_el1", v = out(reg) v);
    }
    v
}

#[allow(dead_code)]
pub fn ttbr0_el1() -> u64 {
    let v: u64;
    unsafe {
        core::arch::asm!("mrs {v}, ttbr0_el1", v = out(reg) v);
    }
    v
}

#[allow(dead_code)]
pub fn ttbr1_el1() -> u64 {
    let v: u64;
    unsafe {
        core::arch::asm!("mrs {v}, ttbr1_el1", v = out(reg) v);
    }
    v
}

#[allow(dead_code)]
pub fn tcr_el1() -> u64 {
    let v: u64;
    unsafe {
        core::arch::asm!("mrs {v}, tcr_el1", v = out(reg) v);
    }
    v
}

/// `true` when TCR.EPD1 is clear (TTBR1 walks are live).
#[allow(dead_code)]
pub fn ttbr1_walks_enabled() -> bool {
    tcr_el1() & TCR_EPD1 == 0
}

#[allow(dead_code)]
pub fn l1_table_addr() -> u64 {
    l1_pa()
}

/// True when `[va, va+len)` sits inside the map window (page-aligned start not required).
pub fn window_range_ok(va: u64, len: u64) -> bool {
    if len == 0 {
        return false;
    }
    let Some(end) = va.checked_add(len) else {
        return false;
    };
    va >= MAP_WINDOW && end <= MAP_WINDOW + MAP_WINDOW_SIZE
}

/// Map a 4 KiB frame at `va` in the dedicated window as EL0-readable NX (RO data).
pub fn map_el0_ro(va: u64, pa: u64) -> bool {
    let Some(i) = window_index(va) else {
        return false;
    };
    if pa & (PAGE - 1) != 0 {
        return false;
    }
    let g = &mut lock_tables();
    unsafe {
        if l3_slot(g, i).read() & DESC_VALID != 0 {
            return false;
        }
        l3_slot(g, i).write(l3_page_el0_ro(pa));
    }
    dsb_ish();
    tlbi_va(va);
    true
}

/// Map a 4 KiB frame at `va` in the dedicated window as EL0-writable NX (stack).
pub fn map_el0_rw(va: u64, pa: u64) -> bool {
    let Some(i) = window_index(va) else {
        return false;
    };
    if pa & (PAGE - 1) != 0 {
        return false;
    }
    let g = &mut lock_tables();
    unsafe {
        if l3_slot(g, i).read() & DESC_VALID != 0 {
            return false;
        }
        l3_slot(g, i).write(l3_page_el0_rw(pa));
    }
    dsb_ish();
    tlbi_va(va);
    true
}

/// Map a 4 KiB frame at `va` in the dedicated window as EL0-executable (PXN, UXN clear).
pub fn map_el0_exec(va: u64, pa: u64) -> bool {
    let Some(i) = window_index(va) else {
        return false;
    };
    if pa & (PAGE - 1) != 0 {
        return false;
    }
    let g = &mut lock_tables();
    unsafe {
        if l3_slot(g, i).read() & DESC_VALID != 0 {
            return false;
        }
        l3_slot(g, i).write(l3_page_el0_exec(pa));
    }
    dsb_ish();
    tlbi_va(va);
    true
}

/// Map a 4 KiB frame at `va` in the dedicated window as EL0 read-only +
/// executable (ADR-094 G4). Was the app text/rodata mapping; since ADR-097
/// the loader maps text execute-only (`map_el0_xo`) and only the
/// `xo-leak-probe` build uses this for app text. Bytes go in via the alias.
#[allow(dead_code)] // ADR-097: `xo-leak-probe` build only.
pub fn map_el0_text(va: u64, pa: u64) -> bool {
    let Some(i) = window_index(va) else {
        return false;
    };
    if pa & (PAGE - 1) != 0 {
        return false;
    }
    let g = &mut lock_tables();
    unsafe {
        if l3_slot(g, i).read() & DESC_VALID != 0 {
            return false;
        }
        l3_slot(g, i).write(l3_page_el0_text(pa));
    }
    dsb_ish();
    tlbi_va(va);
    true
}

/// ADR-097: map app text EL0 execute-only (`l3_page_el0_xo`). EL0 cannot
/// read its own code bytes; `.rodata` lives on the app-hdr page instead.
#[cfg_attr(feature = "xo-leak-probe", allow(dead_code))]
pub fn map_el0_xo(va: u64, pa: u64) -> bool {
    let Some(i) = window_index(va) else {
        return false;
    };
    if pa & (PAGE - 1) != 0 {
        return false;
    }
    let g = &mut lock_tables();
    unsafe {
        if l3_slot(g, i).read() & DESC_VALID != 0 {
            return false;
        }
        l3_slot(g, i).write(l3_page_el0_xo(pa));
    }
    dsb_ish();
    tlbi_va(va);
    true
}

/// Map a 4 KiB frame at `va` in the dedicated window.
pub fn map_page(va: u64, pa: u64) -> bool {
    if pa & (PAGE - 1) != 0 {
        return false;
    }
    map_window_desc(va, l3_page(pa))
}

/// Map-window page with nG set (ASID-tagged). Used by the isolation probe.
#[allow(dead_code)]
pub fn map_page_ng(va: u64, pa: u64) -> bool {
    if pa & (PAGE - 1) != 0 {
        return false;
    }
    map_window_desc(va, l3_page(pa) | DESC_NG)
}

fn map_window_desc(va: u64, desc: u64) -> bool {
    let Some(i) = window_index(va) else {
        return false;
    };
    let g = &mut lock_tables();
    unsafe {
        if l3_slot(g, i).read() & DESC_VALID != 0 {
            return false;
        }
        l3_slot(g, i).write(desc);
    }
    dsb_ish();
    tlbi_va(va);
    true
}

/// Clone kernel MMIO + RAM L1 slots; give ASID B its own empty map-window L3.
#[allow(dead_code)]
pub fn prepare_asid_b_tables() -> bool {
    let g = &mut lock_tables();
    unsafe {
        clear_asid_b_roots(g);
        let mmio = l1_slot(g, 0).read();
        let ram = l1_slot(g, 1).read();
        // ADR-088: identity MMIO may already be torn (slot 0 empty).
        if ram & DESC_VALID == 0 {
            return false;
        }
        l1_asid_b_slot(g, 0).write(mmio);
        l1_asid_b_slot(g, 1).write(ram);
        l2_asid_b_slot(g, 0).write(table_desc(l3_asid_b_pa()));
        l1_asid_b_slot(g, 2).write(table_desc(l2_asid_b_pa()));
    }
    dsb_ish();
    true
}

/// Map `va` → `pa` in ASID B's window L3 with nG. No TLBI (caller invalidates).
#[allow(dead_code)]
pub fn map_asid_b_ng(va: u64, pa: u64) -> bool {
    let Some(i) = window_index(va) else {
        return false;
    };
    if pa & (PAGE - 1) != 0 {
        return false;
    }
    let g = &mut lock_tables();
    unsafe {
        if l3_asid_b_slot(g, i).read() & DESC_VALID != 0 {
            return false;
        }
        l3_asid_b_slot(g, i).write(l3_page(pa) | DESC_NG);
    }
    dsb_ish();
    true
}

/// ADR-096: EL0 leaf with nG in ASID B's window L3 (task B of the
/// task-to-task probe). `exec`: EL0 execute-only code page (UXN clear,
/// PXN); else EL0-RW NX data page. No TLBI (caller invalidates).
#[allow(dead_code)]
pub fn map_asid_b_el0(va: u64, pa: u64, exec: bool) -> bool {
    let Some(i) = window_index(va) else {
        return false;
    };
    if pa & (PAGE - 1) != 0 {
        return false;
    }
    let desc = if exec { l3_page_el0_exec(pa) } else { l3_page_el0_rw(pa) } | DESC_NG;
    let g = &mut lock_tables();
    unsafe {
        if l3_asid_b_slot(g, i).read() & DESC_VALID != 0 {
            return false;
        }
        l3_asid_b_slot(g, i).write(desc);
    }
    dsb_ish();
    true
}

/// ADR-096: EL0-RW NX leaf with nG in the shared window (task A's private
/// page in the user TTBR0). Invalidates `va` in every ASID.
#[allow(dead_code)]
pub fn map_el0_rw_ng(va: u64, pa: u64) -> bool {
    if pa & (PAGE - 1) != 0 {
        return false;
    }
    map_window_desc(va, l3_page_el0_rw(pa) | DESC_NG)
}

/// ADR-096: raw ASID-B window leaf for `va` (0 = empty).
#[allow(dead_code)]
pub fn asid_b_leaf(va: u64) -> Option<u64> {
    let i = window_index(va)?;
    let g = &mut lock_tables();
    Some(unsafe { l3_asid_b_slot(g, i).read() })
}

/// ADR-096: which TTBR0 root `pa_refs` walks.
#[allow(dead_code)]
#[derive(Clone, Copy)]
pub enum T2tRoot {
    /// User TTBR0 (task A: `L1_USER`, ASID 1).
    User,
    /// ASID-B TTBR0 (task B: `L1_ASID_B`, ASID 2).
    AsidB,
}

/// ADR-096: walk every valid leaf of one TTBR0 root and count leaves whose
/// output range covers `pa`: `(any, el0_reachable)`.
#[allow(dead_code)]
pub fn pa_refs(root: T2tRoot, pa: u64) -> (u32, u32) {
    const OA: u64 = 0x0000_ffff_ffff_f000;
    let l1 = match root {
        T2tRoot::User => l1_user_pa(),
        T2tRoot::AsidB => l1_asid_b_pa(),
    };
    let pa = pa & !(PAGE - 1);
    let mut any = 0u32;
    let mut el0 = 0u32;
    let _g = lock_tables();
    unsafe {
        walk_leaves(l1, 0, &mut |_va, size, d| {
            let lo = d & OA & !(size - 1);
            if pa >= lo && pa < lo + size {
                any += 1;
                if el0_reachable(d) {
                    el0 += 1;
                }
            }
        });
    }
    (any, el0)
}

#[allow(dead_code)]
pub fn unmap_asid_b_page(va: u64) -> bool {
    let Some(i) = window_index(va) else {
        return false;
    };
    let g = &mut lock_tables();
    unsafe {
        if l3_asid_b_slot(g, i).read() & DESC_VALID == 0 {
            return false;
        }
        l3_asid_b_slot(g, i).write(0);
    }
    dsb_ish();
    true
}

/// Walk ASID-B tables. Used by the isolation `#[test_case]`.
#[allow(dead_code)]
pub fn asid_b_mapped(va: u64) -> bool {
    let _g = lock_tables();
    walk_leaf(l1_asid_b_pa(), va).is_some()
}

/// True when the kernel window leaf has nG (ASID-tagged).
#[allow(dead_code)]
pub fn desc_is_ng(d: u64) -> bool {
    d & DESC_VALID != 0 && d & DESC_NG != 0
}

#[allow(dead_code)]
pub fn window_is_ng(va: u64) -> bool {
    match l3_entry(va) {
        Some(d) if d & DESC_VALID != 0 => d & DESC_NG != 0,
        _ => false,
    }
}

/// Map a 4 KiB frame at `TTBR1_PRIV` (EL1 RW, EL0 none, NX). ADR-016 first cut.
#[allow(dead_code)]
pub fn map_ttbr1_priv(pa: u64) -> bool {
    if pa & (PAGE - 1) != 0 {
        return false;
    }
    let g = &mut lock_tables();
    unsafe {
        if l3_high_slot(g, 0).read() & DESC_VALID != 0 {
            return false;
        }
        l3_high_slot(g, 0).write(l3_page(pa));
    }
    dsb_ish();
    tlbi_va(TTBR1_PRIV);
    true
}

/// Clear the TTBR1 private page. Identity of `pa` is unchanged.
#[allow(dead_code)]
pub fn unmap_ttbr1_priv() -> bool {
    let g = &mut lock_tables();
    unsafe {
        if l3_high_slot(g, 0).read() & DESC_VALID == 0 {
            return false;
        }
        l3_high_slot(g, 0).write(0);
    }
    dsb_ish();
    tlbi_va(TTBR1_PRIV);
    true
}

/// High-page leaf. `Some(d)` after a map; `Some(0)` after unmap.
#[allow(dead_code)]
pub fn ttbr1_priv_entry() -> u64 {
    let g = &mut lock_tables();
    unsafe { l3_high_slot(g, 0).read() }
}

/// Clear the L3 slot for `va` and invalidate that translation.
pub fn unmap_page(va: u64) -> bool {
    let Some(i) = window_index(va) else {
        return false;
    };
    let g = &mut lock_tables();
    unsafe {
        if l3_slot(g, i).read() & DESC_VALID == 0 {
            return false;
        }
        l3_slot(g, i).write(0);
    }
    dsb_ish();
    tlbi_va(va);
    true
}

// ---- ADR-105 (S5, `smp2-probe`): per-task address spaces ---------------
//
// Each S5 task gets its own TTBR0 root built from three fresh frames
// (L1 → L2 → L3) that maps **only** its own pages in the window region:
// text (EL0 execute-only), private data (EL0 RW) and stack (EL0 RW), all
// nG. No kernel mapping is needed in TTBR0: vectors, exception stacks and
// `TPIDR_EL1` → PerCpu are all TTBR1 high VAs. Writes take `TABLES` so the
// ADR-103 lock discipline still holds.

/// One S5 task's root (all PAs).
#[cfg(feature = "smp2-probe")]
#[derive(Clone, Copy, Debug)]
pub struct TaskSpace {
    pub l1: u64,
    pub l2: u64,
    pub l3: u64,
}

#[cfg(feature = "smp2-probe")]
pub const TASK_TEXT_VA: u64 = MAP_WINDOW;
#[cfg(feature = "smp2-probe")]
pub const TASK_DATA_VA: u64 = MAP_WINDOW + PAGE;
#[cfg(feature = "smp2-probe")]
pub const TASK_STACK_VA: u64 = MAP_WINDOW + 2 * PAGE;

/// Leaf kinds an S5 task space may hold.
#[cfg(feature = "smp2-probe")]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[allow(dead_code)]
pub enum TaskLeaf {
    /// EL0 execute-only (ADR-097 form).
    Xo,
    /// EL0 read/write, never executable.
    Rw,
    /// EL0 read-only, never executable.
    Ro,
    /// EL0 read + execute (the pre-ADR-097 text form; leak builds only).
    Rx,
}

#[cfg(feature = "smp2-probe")]
fn zero_frame(pa: u64) {
    let va = frame_cpu_va(pa);
    for i in 0..512u64 {
        unsafe { core::ptr::write_volatile((va + i * 8) as *mut u64, 0) };
    }
    dsb_ish();
}

/// Fresh, empty task root (window L1/L2 links only).
#[cfg(feature = "smp2-probe")]
pub fn task_space_new() -> Option<TaskSpace> {
    let l1 = frame::alloc()?;
    let Some(l2) = frame::alloc() else {
        frame::free(l1);
        return None;
    };
    let Some(l3) = frame::alloc() else {
        frame::free(l1);
        frame::free(l2);
        return None;
    };
    for f in [l1, l2, l3] {
        zero_frame(f);
    }
    let l1i = ((MAP_WINDOW >> 30) & 0x1ff) as usize;
    let l2i = ((MAP_WINDOW >> 21) & 0x1ff) as usize;
    {
        let _g = &mut lock_tables();
        unsafe {
            core::ptr::write_volatile((frame_cpu_va(l1) + l1i as u64 * 8) as *mut u64, table_desc(l2));
            core::ptr::write_volatile((frame_cpu_va(l2) + l2i as u64 * 8) as *mut u64, table_desc(l3));
        }
        dsb_ish();
    }
    Some(TaskSpace { l1, l2, l3 })
}

/// Map window `slot` of a task space to `pa` (nG). Refuses a used slot.
#[cfg(feature = "smp2-probe")]
pub fn task_space_map(s: &TaskSpace, slot: usize, pa: u64, leaf: TaskLeaf) -> bool {
    if slot >= 512 || pa & (PAGE - 1) != 0 {
        return false;
    }
    let desc = match leaf {
        TaskLeaf::Xo => l3_page_el0_xo(pa),
        TaskLeaf::Rw => l3_page_el0_rw(pa),
        TaskLeaf::Ro => l3_page_el0_ro(pa),
        TaskLeaf::Rx => l3_page_el0_text(pa),
    } | DESC_NG;
    let _g = &mut lock_tables();
    let p = (frame_cpu_va(s.l3) + slot as u64 * 8) as *mut u64;
    unsafe {
        if core::ptr::read_volatile(p) & DESC_VALID != 0 {
            return false;
        }
        core::ptr::write_volatile(p, desc);
    }
    dsb_ish();
    true
}

/// Free a task space's table frames (caller has retired its ASID).
#[cfg(feature = "smp2-probe")]
pub fn task_space_free(s: &TaskSpace) {
    frame::free(s.l3);
    frame::free(s.l2);
    frame::free(s.l1);
}

/// TTBR0 value for a task space under `asid`.
#[cfg(feature = "smp2-probe")]
pub fn task_ttbr0(s: &TaskSpace, asid: u64) -> u64 {
    s.l1 | (asid << 48)
}

/// ADR-119 (smp2-probe): walk an explicit task TTBR0 root for va.
/// Returns Some((pa_page, el0_readable, el0_writable)) if mapped as a valid leaf.
#[cfg(feature = "smp2-probe")]
pub fn ttbr_el0_translate(ttbr: u64, va: u64) -> Option<(u64, bool, bool)> {
    let l1 = ttbr & 0x0000_ffff_ffff_f000;
    if l1 == 0 { return None; }
    let _g = lock_tables();
    walk_leaf(l1, va).map(|d| {
        let pa = d & 0x0000_ffff_ffff_f000;
        let el0 = d & DESC_AP_EL0 != 0;
        let ro = d & DESC_AP_RO != 0;
        (pa, el0, el0 && !ro)
    })
}

/// One EL0-reachable leaf found by [`task_space_walk`].
#[cfg(feature = "smp2-probe")]
#[derive(Clone, Copy, Default, Debug)]
pub struct TaskReach {
    pub va: u64,
    pub pa: u64,
    pub r: bool,
    pub w: bool,
    pub x: bool,
}

/// Walk a whole task root (every L1/L2/L3 entry, blocks included) and
/// collect every leaf EL0 can read, write or execute. Returns the count
/// (may exceed `out.len()`; extra leaves are counted, not stored).
#[cfg(feature = "smp2-probe")]
pub fn task_space_walk(s: &TaskSpace, out: &mut [TaskReach]) -> usize {
    let mut n = 0usize;
    let mut note = |va: u64, d: u64, out: &mut [TaskReach]| {
        let el0 = d & DESC_AP_EL0 != 0;
        let x = d & DESC_UXN == 0;
        if !el0 && !x {
            return;
        }
        if n < out.len() {
            out[n] = TaskReach {
                va,
                pa: d & 0x0000_ffff_ffff_f000,
                r: el0,
                w: el0 && d & DESC_AP_RO == 0,
                x,
            };
        }
        n += 1;
    };
    let rd = |pa: u64, i: u64| unsafe { core::ptr::read_volatile((frame_cpu_va(pa) + i * 8) as *const u64) };
    for i1 in 0..512u64 {
        let d1 = rd(s.l1, i1);
        if d1 & DESC_VALID == 0 {
            continue;
        }
        let va1 = i1 << 30;
        if d1 & DESC_TABLE == 0 {
            note(va1, d1, out);
            continue;
        }
        let l2 = d1 & 0x0000_ffff_ffff_f000;
        for i2 in 0..512u64 {
            let d2 = rd(l2, i2);
            if d2 & DESC_VALID == 0 {
                continue;
            }
            let va2 = va1 | (i2 << 21);
            if d2 & DESC_TABLE == 0 {
                note(va2, d2, out);
                continue;
            }
            let l3 = d2 & 0x0000_ffff_ffff_f000;
            for i3 in 0..512u64 {
                let d3 = rd(l3, i3);
                if d3 & DESC_VALID != 0 {
                    note(va2 | (i3 << 12), d3, out);
                }
            }
        }
    }
    n
}

/// ADR-104 (S4 probe only): clear a map-window descriptor **without** any
/// TLBI. Models tearing down a retired task's tables under the ASID
/// generation rule (its ASID is not reissued until a rollover flush).
#[cfg(feature = "smp2-probe")]
pub fn clear_window_no_tlbi(va: u64) -> bool {
    let Some(i) = window_index(va) else {
        return false;
    };
    let g = &mut lock_tables();
    unsafe {
        if l3_slot(g, i).read() & DESC_VALID == 0 {
            return false;
        }
        l3_slot(g, i).write(0);
    }
    dsb_ish();
    true
}

#[allow(dead_code)]
pub fn l3_entry(va: u64) -> Option<u64> {
    let i = window_index(va)?;
    let g = &mut lock_tables();
    Some(unsafe { l3_slot(g, i).read() })
}

/// Serial addresses for the next host that hits a layout miss.
#[allow(dead_code)] // hello kernel; tests walk the same symbols.
pub fn print_layout() {
    let mut w = uart::raw();
    let _ = writeln!(
        w,
        "paging: layout data={:#x} end={:#x} pool={:#x} user={}",
        data_start(),
        frame::kernel_end(),
        frame::pool_start(),
        if user_map_ready() { 1 } else { 0 }
    );
}

/// Serial proof: MMU on, alloc, map, write/read, unmap.
///
/// Does not touch an unmapped VA (that would take an unhandled abort).
#[allow(dead_code)] // hello kernel only; cargo test uses the cases below.
pub fn observe_probe() -> bool {
    print_layout();
    if !mmu_enabled() {
        return false;
    }
    let Some(pa) = frame::alloc() else {
        return false;
    };
    let va = MAP_WINDOW;
    if !map_page(va, pa) {
        frame::free(pa);
        return false;
    }
    let via_window = va as *mut u64;
    let via_high = frame_cpu_va(pa) as *mut u64;
    unsafe {
        core::ptr::write_volatile(via_window, PROBE_MAGIC);
        // Window VA and high twin alias one PA. Clean both so a host
        // with a real/emulated D-cache cannot lose the store.
        // After ADR-049 leftover identity RAM is torn — do not use PA as VA.
        dcache_civac(va);
        dcache_civac(frame_cpu_va(pa));
        dsb_ish();
        isb();
        if core::ptr::read_volatile(via_window) != PROBE_MAGIC {
            let _ = unmap_page(va);
            frame::free(pa);
            return false;
        }
        if core::ptr::read_volatile(via_high) != PROBE_MAGIC {
            let _ = unmap_page(va);
            frame::free(pa);
            return false;
        }
    }
    if !unmap_page(va) {
        frame::free(pa);
        return false;
    }
    if l3_entry(va) != Some(0) {
        frame::free(pa);
        return false;
    }
    frame::free(pa);
    let mut w = uart::raw();
    let _ = writeln!(w, "paging: ok");
    true
}

#[cfg(test)]
#[test_case]
fn mmu_is_enabled() {
    assert!(mmu_enabled());
    assert_eq!(ttbr0_el1() & !0xfff, l1_table_addr());
}

#[cfg(test)]
#[test_case]
fn map_unmap_roundtrip() {
    let pa = frame::alloc().expect("frame");
    let va = MAP_WINDOW + PAGE;
    assert!(map_page(va, pa));
    unsafe {
        core::ptr::write_volatile(va as *mut u64, PROBE_MAGIC);
        dcache_civac(va);
        dcache_civac(frame_cpu_va(pa));
        dsb_ish();
        isb();
        assert_eq!(core::ptr::read_volatile(va as *const u64), PROBE_MAGIC);
        assert_eq!(
            core::ptr::read_volatile(frame_cpu_va(pa) as *const u64),
            PROBE_MAGIC
        );
    }
    assert!(l3_entry(va).unwrap() & DESC_VALID != 0);
    assert!(l3_entry(va).unwrap() & DESC_PXN != 0, "map window must be PXN");
    assert!(unmap_page(va));
    assert_eq!(l3_entry(va), Some(0));
    frame::free(pa);
}

#[cfg(test)]
#[test_case]
fn kernel_text_is_executable() {
    assert!(is_executable(KERNEL_TEXT), "kernel TEXT_OFFSET must be PXN-clear");
    assert!(is_executable(crate::exception::vector_table_addr()));
    assert!(is_readonly(KERNEL_TEXT), "kernel text must be AP RO (ADR-015)");
    assert!(wxn_enabled(), "SCTLR.WXN must be on once text is RO");
}

#[cfg(test)]
#[test_case]
fn heap_and_mmio_are_pxn() {
    assert_eq!(image_pxn_for(crate::heap::heap_base()), Some(true));
    assert_eq!(image_pxn_for(crate::heap::heap_end() - 1), Some(true));
    if identity_ram_ready() {
        assert_eq!(
            image_pxn_for(crate::heap::heap_pa_end()),
            Some(true),
            "frames after the torn heap stay high PXN after ADR-049"
        );
        assert!(
            !is_mapped(crate::heap::heap_pa_end()),
            "leftover identity RAM must be torn"
        );
    } else if identity_heap_ready() {
        assert_eq!(
            pxn_for(crate::heap::heap_pa_end()),
            Some(true),
            "frames after the torn heap stay identity PXN until ADR-049"
        );
    } else {
        assert_eq!(pxn_for(frame::kernel_end()), Some(true));
    }
    // PL011: Device + XN on the live alias (identity L1 before ADR-088,
    // TTBR1 Device block after; identity then unmapped).
    assert!(mmio_xn(0x0900_0000));
}

#[cfg(test)]
#[test_case]
fn data_and_linker_stacks_are_nx_writable() {
    let data = data_start();
    assert!(data > KERNEL_TEXT);
    assert_eq!(data & 0xfff, 0, "__data_start must be 4 KiB aligned");
    assert_eq!(image_pxn_for(data), Some(true), ".data must be PXN");
    assert_eq!(image_readonly_for(data), Some(false), ".data must stay writable");
    let stack = crate::exception::thread_stack_bottom();
    assert_eq!(image_pxn_for(stack), Some(true), "live linker stack must be PXN");
    assert_eq!(image_readonly_for(stack), Some(false));
}

#[cfg(test)]
#[test_case]
fn user_ttbr0_omits_kernel_data() {
    assert!(user_map_ready(), "user TTBR0 window failed to build");
    assert_eq!(user_ttbr0() >> 48, USER_ASID);
    assert!(user_mapped(KERNEL_TEXT), "user map must include kernel text");
    let exc_ia = identity_pa(crate::exception::exc_stack_bottom());
    if identity_data_ready() {
        // ADR-037 unmaps identity stacks from user TTBR0 too; EL1 restores
        // kernel TTBR0 before the handler touches SP_EL1.
        assert!(!user_mapped(exc_ia), "torn identity stacks leave user TTBR0");
    } else {
        assert!(
            user_mapped(exc_ia),
            "user map must include the exception stack (handler SP_EL1)"
        );
    }
    assert!(
        !user_mapped(data_start()),
        "user TTBR0 must omit kernel .data"
    );
    assert!(!user_mapped(crate::heap::heap_base()));
}

#[cfg(test)]
#[test_case]
fn layout_stress_crosses_first_ram_l2() {
    // Linker ratchet: `__data_start` lives in the second RAM 2 MiB so a
    // single shared L3 cannot cover both the KERNEL_TEXT straddle and
    // the data_start straddle (arm64 workstation Docker / nightly growth).
    assert!(
        data_start() >= first_ram_l2_end(),
        "__data_start must leave the first RAM 2 MiB"
    );
    assert!(is_executable(KERNEL_TEXT));
    assert!(is_readonly(KERNEL_TEXT));
    assert_eq!(image_pxn_for(data_start()), Some(true));
    if identity_ram_ready() {
        assert!(!is_mapped(crate::heap::heap_pa()), "identity heap torn");
        assert!(high_mapped(to_high_va(crate::heap::heap_pa())));
        assert!(
            !is_mapped(crate::heap::heap_pa_end()),
            "leftover identity RAM torn (ADR-049)"
        );
        assert!(high_mapped(to_high_va(crate::heap::heap_pa_end())));
    } else if identity_heap_ready() {
        assert!(!is_mapped(crate::heap::heap_pa()), "identity heap torn");
        assert!(high_mapped(to_high_va(crate::heap::heap_pa())));
        assert!(is_mapped(crate::heap::heap_pa_end()), "frames after heap stay until ADR-049");
    } else {
        assert!(is_mapped(frame::kernel_end()));
    }
    assert!(
        identity_pa(crate::exception::exc_stack_top()) > first_ram_l2_end(),
        "exception stack must also leave the first RAM 2 MiB"
    );
    assert!(user_map_ready());
    assert!(user_mapped(KERNEL_TEXT));
    let exc_ia = identity_pa(crate::exception::exc_stack_bottom());
    if identity_data_ready() {
        assert!(!user_mapped(exc_ia));
    } else {
        assert!(user_mapped(exc_ia));
    }
    assert!(!user_mapped(data_start()));
}

#[cfg(test)]
#[test_case]
fn frame_allocator_ready_after_mmu() {
    // Pre-MMU `frame::init` stores can vanish after SCTLR.C (same class
    // as the PR #20 boot-delta miss on the larger test image).
    assert!(mmu_enabled());
    assert_ne!(frame::pool_start(), 0, "ALLOC must be visible after MMU");
    assert!(frame::pool_start() >= frame::kernel_end());
    let a = frame::alloc().expect("post-MMU frame");
    assert!(a >= frame::pool_start());
    frame::free(a);
}

#[cfg(test)]
#[test_case]
fn ttbr1_tables_programmed() {
    assert!(mmu_enabled());
    assert!(ttbr1_ready(), "TTBR1 tables must publish after MMU");
    assert!(ttbr1_walks_enabled(), "TCR.EPD1 must be clear (ADR-016)");
    assert_eq!(ttbr1_el1() & !0xfff, kernel_ttbr1());
    assert_eq!(tcr_el1() & 0x3f, TCR_T0SZ);
    assert_eq!((tcr_el1() >> 16) & 0x3f, 25);
}

#[cfg(test)]
#[test_case]
fn high_alias_maps_kernel_text() {
    assert!(high_alias_ready(), "TTBR1 RAM alias must publish after MMU");
    let high_text = to_high_va(KERNEL_TEXT);
    assert!(is_high_va(high_text));
    assert_eq!(high_text, KERNEL_TEXT.wrapping_add(TTBR1_BASE));
    assert!(high_mapped(high_text), "kernel text must be aliased in TTBR1");
    assert!(
        high_is_executable(high_text),
        "high kernel text must stay PXN-clear"
    );
    let high_data = to_high_va(data_start());
    assert!(high_mapped(high_data), "RAM alias includes .data");
    assert_eq!(
        high_pxn_for(high_data),
        Some(true),
        "high .data must stay PXN"
    );
    assert!(
        high_mapped(to_high_va(crate::exception::vector_table_addr())),
        "vector table must be aliased in TTBR1"
    );
}

#[cfg(test)]
#[test_case]
fn high_ram_tables_are_independent() {
    assert!(high_split_ready(), "TTBR1 RAM tables must be a clone");
    assert_ne!(
        l2_ram_pa(),
        l2_high_ram_pa(),
        "identity L2_RAM and L2_HIGH_RAM must be distinct tables"
    );
    let g = &mut lock_tables();
    let slot = unsafe { l1_high_slot(g, 1).read() };
    assert_eq!(
        slot & !0xfff,
        l2_high_ram_pa(),
        "L1_HIGH[1] must point at the cloned RAM L2"
    );
}

#[cfg(test)]
#[test_case]
fn identity_tear_page_unmapped_high_stays() {
    assert!(identity_tear_ready(), "identity tear page must unmap after high VBAR");
    let va = ident_tear_page();
    assert_eq!(va & 0xfff, 0);
    assert_ne!(va, KERNEL_TEXT, "must not tear the -kernel / _start page");
    assert!(va > KERNEL_TEXT && va < data_start());
    assert!(!is_mapped(va), "torn identity page must be absent from TTBR0");
    assert!(!user_mapped(va), "user TTBR0 must also omit the torn page");
    let high = to_high_va(va);
    assert!(high_mapped(high), "high twin must stay after identity unmap");
    assert!(high_is_executable(high), "high twin must stay PXN-clear");
    assert!(is_mapped(KERNEL_TEXT), "boot stub page stays identity-mapped");
    assert!(is_executable(KERNEL_TEXT));
}

#[cfg(test)]
#[test_case]
fn identity_text_range_unmapped_boot_stub_stays() {
    assert!(pc_is_high(), "post-MMU continuation must run at a high PC");
    assert!(identity_range_ready(), "dedicated identity text range must unmap");
    let lo = ident_tear_page();
    let hi = ident_tear_end();
    assert_eq!(lo & 0xfff, 0);
    assert_eq!(hi & 0xfff, 0);
    assert!(hi >= lo + 4 * PAGE, "range must be at least 16 KiB");
    assert!(hi <= data_start());
    assert!(torn_text_pages() >= 4, "more identity torn than ADR-018's one page");
    assert!(!is_mapped(lo), "first torn page must be absent from TTBR0");
    assert!(!user_mapped(lo), "user TTBR0 must omit the torn range");
    assert!(!is_mapped(hi - PAGE), "last torn page must be absent");
    assert!(is_mapped(KERNEL_TEXT), "boot stub stays identity-mapped");
    assert!(is_executable(KERNEL_TEXT));
    assert!(
        identity_rodata_ready(),
        "identity .rodata must unmap after the pointer rewrite (ADR-025)"
    );
    assert!(
        !is_mapped(rodata_start()),
        "identity .rodata must be absent from TTBR0"
    );
    assert!(
        high_mapped(to_high_va(rodata_start())),
        "high twin of .rodata must stay"
    );
    assert!(
        is_executable(crate::exception::vector_table_addr()),
        "identity vectors page stays (VBAR is the high alias)"
    );
    let high = to_high_va(lo);
    assert!(high_mapped(high), "high twin of torn range must stay");
    assert!(high_is_executable(high));
    assert!(
        !is_torn_identity_va(KERNEL_TEXT),
        "boot stub is not in the torn set"
    );
    assert!(is_torn_identity_va(lo));
}

#[cfg(test)]
#[test_case]
fn identity_fn_ptrs_rewritten_high() {
    assert!(pc_is_high(), "reloc runs after the high-VA jump");
    assert!(identity_reloc_ready(), "vtable / fn-pointer rewrite must publish");
    assert!(reloc_count() >= 1, "at least the dyn Write vtable methods");
    let write_str = write_vtable_write_str();
    assert!(is_high_va(write_str), "Write::write_str must be a high alias");
    assert!(high_is_executable(write_str));
    assert!(!is_mapped(identity_pa(write_str)) || identity_pa(write_str) < boot_stub_end());
}

#[cfg(test)]
#[test_case]
fn live_identity_text_unmapped_boot_stub_stays() {
    assert!(pc_is_high());
    assert!(identity_live_ready(), "live identity .text after the stub must unmap");
    let lo = boot_stub_end();
    let hi = text_end();
    assert_eq!(lo & 0xfff, 0);
    assert_eq!(hi & 0xfff, 0);
    assert_eq!(hi, rodata_start(), ".text and .rodata must not share a page");
    assert!(torn_live_pages() >= 8, "more live .text torn than a stub page");
    assert!(!is_mapped(lo), "first live .text page must be absent from TTBR0");
    assert!(!user_mapped(lo), "user TTBR0 must omit live .text");
    assert!(!is_mapped(hi - PAGE), "last live .text page must be absent");
    assert!(is_mapped(KERNEL_TEXT), "boot stub stays identity-mapped");
    assert!(is_executable(KERNEL_TEXT));
    assert!(
        identity_rodata_ready(),
        "identity .rodata tear is a later ADR-025 cut on the same hello path"
    );
    assert!(!is_mapped(rodata_start()), "identity .rodata must be gone by test time");
    assert!(high_mapped(to_high_va(rodata_start())), "high .rodata twin stays");
    let high = to_high_va(lo);
    assert!(high_mapped(high), "high twin of live .text must stay");
    assert!(high_is_executable(high));
    assert!(!is_torn_identity_va(KERNEL_TEXT));
    assert!(is_torn_identity_va(lo));
}

#[cfg(test)]
#[test_case]
fn identity_rodata_unmapped_high_stays() {
    assert!(pc_is_high());
    assert!(identity_rodata_ready(), "identity .rodata must unmap (ADR-025)");
    let lo = rodata_start();
    let hi = ident_tear_page();
    assert_eq!(lo & 0xfff, 0);
    assert_eq!(hi & 0xfff, 0);
    assert_eq!(lo, text_end(), ".text and .rodata must not share a page");
    assert!(hi > lo, ".rodata range must be non-empty");
    assert!(torn_rodata_pages() >= 1, "at least one identity .rodata page");
    assert!(!is_mapped(lo), "first .rodata page must be absent from TTBR0");
    assert!(!user_mapped(lo), "user TTBR0 must omit identity .rodata");
    assert!(!is_mapped(hi - PAGE), "last .rodata page must be absent");
    assert!(is_mapped(KERNEL_TEXT), "boot stub stays identity-mapped");
    let high = to_high_va(lo);
    assert!(high_mapped(high), "high twin of .rodata must stay");
    assert!(is_torn_identity_va(lo));
    if identity_data_ready() {
        assert!(!is_mapped(data_start()), "identity .data torn (ADR-037)");
        assert!(high_mapped(to_high_va(data_start())), "high .data twin stays");
        assert!(is_torn_identity_va(data_start()));
        if identity_heap_ready() {
            assert!(!is_mapped(crate::heap::heap_pa()), "identity heap torn");
            assert!(high_mapped(to_high_va(crate::heap::heap_pa())));
        } else {
            assert!(is_mapped(frame::kernel_end()), "heap/frames stay identity until ADR-038");
        }
    } else {
        assert!(is_mapped(data_start()), ".data stays until ADR-037");
        assert!(!is_torn_identity_va(data_start()));
    }
}

#[cfg(test)]
#[test_case]
fn identity_data_unmapped_high_stays() {
    assert!(pc_is_high());
    assert!(identity_data_ready(), "identity .data must unmap (ADR-037)");
    let lo = data_start();
    let hi = data_tear_end();
    assert!(torn_data_pages() >= 1, "at least one identity .data page");
    assert!(!is_mapped(lo), "first .data page must be absent from TTBR0");
    assert!(!is_mapped(hi - PAGE), "last data/stack page must be absent");
    assert!(high_mapped(to_high_va(lo)), "high .data twin stays");
    assert!(is_mapped(KERNEL_TEXT), "boot stub stays");
    assert!(is_torn_identity_va(lo));
}

#[cfg(test)]
#[test_case]
fn identity_heap_unmapped_high_stays() {
    assert!(pc_is_high());
    assert!(identity_heap_ready(), "identity heap must unmap (ADR-038)");
    let lo = crate::heap::heap_pa();
    let hi = crate::heap::heap_pa_end();
    assert!(lo != 0 && hi > lo);
    assert!(torn_heap_pages() >= 1, "at least one identity heap page");
    assert!(is_high_va(crate::heap::heap_base()), "GlobalAlloc returns high VAs");
    assert!(!is_mapped(lo), "first heap page must be absent from TTBR0");
    assert!(!is_mapped(hi - PAGE), "last heap page must be absent");
    assert!(high_mapped(to_high_va(lo)), "high heap twin stays");
    if identity_ram_ready() {
        assert!(!is_mapped(hi), "leftover identity RAM torn (ADR-049)");
        assert!(high_mapped(to_high_va(hi)), "high twin of first leftover frame stays");
    } else {
        assert!(is_mapped(hi), "frame pool after the heap stays identity until ADR-049");
    }
    assert!(is_torn_identity_va(lo));
}

#[cfg(test)]
#[test_case]
fn identity_ram_unmapped_high_stays() {
    assert!(pc_is_high());
    assert!(identity_heap_ready(), "heap tear precedes RAM tear");
    assert!(identity_ram_ready(), "leftover identity RAM must unmap (ADR-049)");
    let lo = crate::heap::heap_pa_end();
    let hi = frame::pool_end();
    assert!(lo != 0 && hi > lo);
    assert!(torn_ram_pages() >= 1, "at least one leftover identity RAM page");
    assert!(!is_mapped(lo), "first leftover RAM page must be absent from TTBR0");
    assert!(!is_mapped(hi - PAGE), "last leftover RAM page must be absent");
    assert!(high_mapped(to_high_va(lo)), "high leftover RAM twin stays");
    assert!(is_mapped(KERNEL_TEXT), "boot stub stays");
    assert!(is_executable(KERNEL_TEXT));
    assert!(is_torn_identity_va(lo));
}
