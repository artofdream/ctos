//! Guest ELF64 PT_LOAD loader into user TTBR0 (Track A / A3 / ADR-023).
//!
//! The kernel parses an ELF (the A2 `libctos` hello) and maps
//! each `PT_LOAD` into the user map-window, then `ERET`s to `e_entry`.
//! That is **not** the A2 host extract + memcpy onto `EL0_PAGE`.
//! A4 / ADR-024 reuses this loader as the way a standing **task**
//! appears (`run_hello_as_task`). A9 / ADR-030 reuses `run_image` on
//! the same FAT `/hello` bytes. Leftover mile (ADR-032): A2–A4 read
//! that FAT file instead of `include_bytes!`. Not a Linux ELF ABI.
//! Not `PT_INTERP`. Not glibc. Not app hosting.

use alloc::vec::Vec;
use core::fmt::Write;
use core::hint::black_box;
use core::sync::atomic::{AtomicUsize, Ordering};

use crate::el0;
use crate::exception;
use crate::fat;
use crate::frame;
use crate::paging;
use crate::syscall;
use crate::timer;
use crate::uart;

include!(concat!(env!("OUT_DIR"), "/hello_libctos_meta.rs"));

const _: () = assert!(HELLO_ELF_LEN > 64);
const _: () = assert!(HELLO_LOAD_VA == 0x8000_2000);
const _: () = assert!(HELLO_LEN > 0);
const _: () = assert!(HELLO_ELF_LEN > HELLO_LEN);

const HELLO_SLOT: &str = "/hello";
const HELLO_SLOT_MAX: usize = 64 * 1024;

const EI_CLASS: usize = 4;
const EI_DATA: usize = 5;
const EI_VERSION: usize = 6;
const ELFCLASS64: u8 = 2;
const ELFDATA2LSB: u8 = 1;
const EV_CURRENT: u8 = 1;
const ET_EXEC: u16 = 2;
const EM_AARCH64: u16 = 183;
const PT_LOAD: u32 = 1;
const PT_INTERP: u32 = 3;
const PF_X: u32 = 1;
const PF_W: u32 = 2;
#[cfg(test)]
const PF_R: u32 = 4;
const EHSIZE: usize = 64;
const PHDR_SIZE: usize = 56;
const PAGE: u64 = 4096;
const MAX_SEGS: usize = 8;
const MAX_PAGES: usize = 8;

/// ADR-114 R4b: default per-app resource limits for loader-launched KIND_APP runs.
/// Every valid EL0 app maps at most 2 PT_LOAD pages (RO + XO text) plus 1 user
/// stack page = 3 total 4 KiB physical frames.
pub(crate) const DEFAULT_APP_MAX_PAGES: usize = 3;
pub(crate) const DEFAULT_APP_MAX_HANDLES: u32 = syscall::DEFAULT_APP_MAX_HANDLES;
pub(crate) const DEFAULT_APP_MAX_CPU_TICKS: u64 = 200;
/// Step 4b (ADR-123): bounded EL0 CPU tick budget for inference apps (10x default).
pub(crate) const INFER_APP_MAX_CPU_TICKS: u64 = 2_000;
/// Step 4b follow-up (ADR-124): bounded EL0 LM page & CPU caps.
pub(crate) const LM_APP_MAX_PAGES: usize = 352;
pub(crate) const LM_APP_MAX_CPU_TICKS: u64 = INFER_APP_MAX_CPU_TICKS;
pub(crate) const DEFAULT_APP_MAX_OUTPUT_BYTES: u64 = syscall::DEFAULT_APP_MAX_OUTPUT_BYTES;

/// ADR-114 R4b / R4c: explicit per-app resource limits enforced by the loader
/// and lower-EL handlers for KIND_APP runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct AppLimits {
    /// Max total 4 KiB physical frames (PT_LOAD pages + 1 stack page).
    pub max_pages: usize,
    /// Max concurrent open VFS handles (FAT16 + memfs) held by the app.
    pub max_handles: u32,
    /// Max lower-EL CNTP timer ticks before the kernel preempts the app.
    pub max_cpu_ticks: u64,
    /// Max cumulative bytes written across all SYS_FS_WRITE calls (FAT16 + memfs).
    pub max_output_bytes: u64,
    /// ADR-124 opt-in: allow mapping into the bounded EL0 LM slots (lm-ro/text/rw/model).
    pub allow_lm_slots: bool,
}

impl AppLimits {
    pub(crate) const fn default_limits() -> Self {
        Self {
            max_pages: DEFAULT_APP_MAX_PAGES,
            max_handles: DEFAULT_APP_MAX_HANDLES,
            max_cpu_ticks: DEFAULT_APP_MAX_CPU_TICKS,
            max_output_bytes: DEFAULT_APP_MAX_OUTPUT_BYTES,
            allow_lm_slots: false,
        }
    }

    /// Step 4b (ADR-123): bounded limits for EL0 inference apps (longer CPU
    /// budget while keeping ADR-097 3-page layout and handle/output caps).
    pub(crate) const fn inference_limits() -> Self {
        Self {
            max_pages: DEFAULT_APP_MAX_PAGES,
            max_handles: DEFAULT_APP_MAX_HANDLES,
            max_cpu_ticks: INFER_APP_MAX_CPU_TICKS,
            max_output_bytes: DEFAULT_APP_MAX_OUTPUT_BYTES,
            allow_lm_slots: false,
        }
    }

    /// Step 4b follow-up (ADR-124): bounded opt-in limits for the EL0 tiny LM
    /// (/lmapp + read-only GGUF model mapped at LM_MODEL_VA).
    pub(crate) const fn lm_limits() -> Self {
        Self {
            max_pages: LM_APP_MAX_PAGES,
            max_handles: DEFAULT_APP_MAX_HANDLES,
            max_cpu_ticks: LM_APP_MAX_CPU_TICKS,
            max_output_bytes: DEFAULT_APP_MAX_OUTPUT_BYTES,
            allow_lm_slots: true,
        }
    }
}

static APP_PAGE_LIMIT_NEED: AtomicUsize = AtomicUsize::new(0);
static APP_PAGE_LIMIT_MAX: AtomicUsize = AtomicUsize::new(0);

/// ADR-114 R4b: (needed_frames, max_frames) if the last load_image_with_limit
/// call was rejected by the per-app page/frame quota.
#[allow(dead_code)]
pub(crate) fn last_page_limit() -> Option<(usize, usize)> {
    let need = APP_PAGE_LIMIT_NEED.load(Ordering::SeqCst);
    if need > 0 {
        Some((need, APP_PAGE_LIMIT_MAX.load(Ordering::SeqCst)))
    } else {
        None
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ParseError {
    Truncated,
    NotElf,
    NotElf64Le,
    NotExec,
    NotAarch64,
    BadPhdrs,
    Interp,
    WxSegment,
    BadLoad,
    TooManyLoads,
    Empty,
    /// ADR-097: read-only data on the execute-only text page.
    RoOnText,
    /// ADR-097: a page outside the app-hdr (R) / app-text (RX) slots.
    OffSlot,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Perm {
    Exec,
    Rw,
    Ro,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LoadSeg {
    pub offset: u64,
    pub vaddr: u64,
    pub filesz: u64,
    pub memsz: u64,
    pub flags: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Image {
    pub entry: u64,
    pub segs: [LoadSeg; MAX_SEGS],
    pub nseg: usize,
}

#[derive(Clone, Copy)]
struct MappedPage {
    va: u64,
    pa: u64,
    perm: Perm,
}

fn read_u16(buf: &[u8], off: usize) -> Result<u16, ParseError> {
    let b = buf.get(off..off + 2).ok_or(ParseError::Truncated)?;
    Ok(u16::from_le_bytes([b[0], b[1]]))
}

fn read_u32(buf: &[u8], off: usize) -> Result<u32, ParseError> {
    let b = buf.get(off..off + 4).ok_or(ParseError::Truncated)?;
    Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

fn read_u64(buf: &[u8], off: usize) -> Result<u64, ParseError> {
    let b = buf.get(off..off + 8).ok_or(ParseError::Truncated)?;
    Ok(u64::from_le_bytes([
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
    ]))
}

fn perm_of(flags: u32) -> Result<Perm, ParseError> {
    let x = flags & PF_X != 0;
    let w = flags & PF_W != 0;
    if x && w {
        return Err(ParseError::WxSegment);
    }
    if x {
        Ok(Perm::Exec)
    } else if w {
        Ok(Perm::Rw)
    } else {
        Ok(Perm::Ro)
    }
}

/// Page-granular union. `Exec`+`Rw` is W+X. ADR-097: `Exec`+`Ro` is refused
/// too: text pages are EL0 execute-only, so read-only data sharing a text
/// page would be unreadable by EL0 (apps link `.rodata` onto the ELF-header
/// page instead). Before ADR-097 that union was the usual small-image case.
fn combine_perm(a: Perm, b: Perm) -> Result<Perm, ParseError> {
    match (a, b) {
        (Perm::Ro, Perm::Ro) => Ok(Perm::Ro),
        (Perm::Rw, Perm::Rw) | (Perm::Rw, Perm::Ro) | (Perm::Ro, Perm::Rw) => Ok(Perm::Rw),
        (Perm::Exec, Perm::Exec) => Ok(Perm::Exec),
        (Perm::Exec, Perm::Ro) | (Perm::Ro, Perm::Exec) => Err(ParseError::RoOnText),
        (Perm::Exec, Perm::Rw) | (Perm::Rw, Perm::Exec) => Err(ParseError::WxSegment),
    }
}

/// ADR-097: the only pages an app image may occupy are two of the five
/// ADR-092 allowlisted slots: the read-only ELF-header + `.rodata` page
/// (`app-hdr`, `MAP_WINDOW`) and the execute-only text page (`app-text`,
/// `EL0_PAGE`). The loader adds the user stack (`user-stack`) itself.
fn page_slot_ok(va: u64, perm: Perm) -> bool {
    match perm {
        Perm::Ro => va == paging::MAP_WINDOW,
        Perm::Exec => va == paging::EL0_PAGE,
        Perm::Rw => false,
    }
}

/// Parse a freestanding ELF64 LE AArch64 `ET_EXEC`. `PT_LOAD` only.
/// Rejects `PT_INTERP` and W+X segments. Not a Linux ABI.
pub(crate) fn parse_elf64(elf: &[u8]) -> Result<Image, ParseError> {
    if elf.len() < EHSIZE {
        return Err(ParseError::Truncated);
    }
    if &elf[0..4] != b"\x7fELF" {
        return Err(ParseError::NotElf);
    }
    if elf[EI_CLASS] != ELFCLASS64 || elf[EI_DATA] != ELFDATA2LSB || elf[EI_VERSION] != EV_CURRENT {
        return Err(ParseError::NotElf64Le);
    }
    if read_u16(elf, 16)? != ET_EXEC {
        return Err(ParseError::NotExec);
    }
    if read_u16(elf, 18)? != EM_AARCH64 {
        return Err(ParseError::NotAarch64);
    }
    if read_u32(elf, 20)? != 1 {
        return Err(ParseError::NotElf64Le);
    }
    let entry = read_u64(elf, 24)?;
    let phoff = read_u64(elf, 32)? as usize;
    let ehsize = read_u16(elf, 52)? as usize;
    let phentsize = read_u16(elf, 54)? as usize;
    let phnum = read_u16(elf, 56)? as usize;
    if ehsize != EHSIZE || phentsize < PHDR_SIZE || phoff == 0 || phnum == 0 || phnum > 16 {
        return Err(ParseError::BadPhdrs);
    }

    let mut segs = [LoadSeg {
        offset: 0,
        vaddr: 0,
        filesz: 0,
        memsz: 0,
        flags: 0,
    }; MAX_SEGS];
    let mut nseg = 0usize;

    for i in 0..phnum {
        let off = phoff
            .checked_add(i.checked_mul(phentsize).ok_or(ParseError::BadPhdrs)?)
            .ok_or(ParseError::BadPhdrs)?;
        if off.checked_add(PHDR_SIZE).ok_or(ParseError::Truncated)? > elf.len() {
            return Err(ParseError::Truncated);
        }
        let p_type = read_u32(elf, off)?;
        if p_type == PT_INTERP {
            return Err(ParseError::Interp);
        }
        if p_type != PT_LOAD {
            continue;
        }
        let p_flags = read_u32(elf, off + 4)?;
        let p_offset = read_u64(elf, off + 8)?;
        let p_vaddr = read_u64(elf, off + 16)?;
        let p_filesz = read_u64(elf, off + 32)?;
        let p_memsz = read_u64(elf, off + 40)?;
        if p_memsz == 0 {
            continue;
        }
        if p_filesz > p_memsz {
            return Err(ParseError::BadLoad);
        }
        if p_vaddr.checked_add(p_memsz).is_none() {
            return Err(ParseError::BadLoad);
        }
        if (p_vaddr & 0xfff) != (p_offset & 0xfff) {
            return Err(ParseError::BadLoad);
        }
        let file_end = p_offset.checked_add(p_filesz).ok_or(ParseError::BadLoad)?;
        if file_end > elf.len() as u64 {
            return Err(ParseError::BadLoad);
        }
        if !paging::window_range_ok(p_vaddr, p_memsz) {
            return Err(ParseError::BadLoad);
        }
        let _ = perm_of(p_flags)?;
        if nseg >= MAX_SEGS {
            return Err(ParseError::TooManyLoads);
        }
        segs[nseg] = LoadSeg {
            offset: p_offset,
            vaddr: p_vaddr,
            filesz: p_filesz,
            memsz: p_memsz,
            flags: p_flags,
        };
        nseg += 1;
    }
    if nseg == 0 {
        return Err(ParseError::Empty);
    }
    if !paging::window_range_ok(entry, 4) {
        return Err(ParseError::BadLoad);
    }
    Ok(Image { entry, segs, nseg })
}

fn sync_range(ptr: *const u8, len: usize) {
    let mut x = ptr as u64;
    let end = x + len as u64;
    while x < end {
        unsafe {
            core::arch::asm!(
                "dc cvau, {x}",
                "ic ivau, {x}",
                x = in(reg) x,
                options(nostack, preserves_flags),
            );
        }
        x += 64;
    }
    unsafe {
        core::arch::asm!("dsb ish", "isb", options(nostack, preserves_flags));
    }
}

fn find_page(pages: &[Option<MappedPage>; MAX_PAGES], va: u64) -> Option<usize> {
    let page_va = va & !0xfff;
    pages
        .iter()
        .position(|p| p.is_some_and(|m| m.va == page_va))
}

fn map_perm(va: u64, pa: u64, perm: Perm) -> bool {
    match perm {
        // ADR-097: `.rodata` moved to the app-hdr page, so app text is EL0
        // execute-only again (AP[2:1]=10, UXN clear): EL0 cannot read its own
        // code bytes, and a syscall given a text pointer is refused (ADR-094
        // check: AP[1]=0 is not EL0-readable). ADR-094 had mapped it EL0
        // read-only + executable because `.rodata` shared the page.
        Perm::Exec => map_text(va, pa),
        Perm::Rw => paging::map_el0_rw(va, pa),
        Perm::Ro => paging::map_el0_ro(va, pa),
    }
}

#[cfg(not(feature = "xo-leak-probe"))]
fn map_text(va: u64, pa: u64) -> bool {
    paging::map_el0_xo(va, pa)
}

/// Negative build (ADR-097): app text EL0-readable again (the ADR-094
/// mapping). The smoke must catch it.
#[cfg(feature = "xo-leak-probe")]
fn map_text(va: u64, pa: u64) -> bool {
    paging::map_el0_text(va, pa)
}

fn write_pa(pa: u64, off: u64, byte: u8) {
    let cpu = paging::frame_cpu_va(pa);
    unsafe {
        core::ptr::write_volatile((cpu as *mut u8).add(off as usize), byte);
    }
}

fn teardown(pages: &[Option<MappedPage>; MAX_PAGES], stack: Option<(u64, u64)>) {
    for slot in pages {
        if let Some(m) = slot {
            let _ = paging::unmap_page(m.va);
            frame::free(m.pa);
        }
    }
    if let Some((va, pa)) = stack {
        let _ = paging::unmap_page(va);
        frame::free(pa);
    }
}

fn plan_pages(img: &Image) -> Result<([Option<(u64, Perm)>; MAX_PAGES], usize), ParseError> {
    let mut plan: [Option<(u64, Perm)>; MAX_PAGES] = [None; MAX_PAGES];
    let mut n = 0usize;
    for i in 0..img.nseg {
        let seg = img.segs[i];
        let perm = perm_of(seg.flags)?;
        let start = seg.vaddr & !0xfff;
        let end = (seg.vaddr + seg.memsz + PAGE - 1) & !0xfff;
        let mut va = start;
        while va < end {
            if let Some(slot) = plan
                .iter_mut()
                .find(|p| p.as_ref().is_some_and(|(pva, _)| *pva == va))
            {
                let (pva, old) = slot.unwrap();
                *slot = Some((pva, combine_perm(old, perm)?));
            } else {
                if n >= MAX_PAGES {
                    return Err(ParseError::TooManyLoads);
                }
                plan[n] = Some((va, perm));
                n += 1;
            }
            va += PAGE;
        }
    }
    for p in plan[..n].iter().flatten() {
        if !page_slot_ok(p.0, p.1) {
            return Err(ParseError::OffSlot);
        }
    }
    Ok((plan, n))
}

fn load_image(
    elf: &[u8],
    img: &Image,
) -> Result<(u64, [Option<MappedPage>; MAX_PAGES], Option<(u64, u64)>), ()> {
    load_image_with_limit(elf, img, DEFAULT_APP_MAX_PAGES)
}

fn load_image_with_limit(
    elf: &[u8],
    img: &Image,
    max_pages: usize,
) -> Result<(u64, [Option<MappedPage>; MAX_PAGES], Option<(u64, u64)>), ()> {
    APP_PAGE_LIMIT_NEED.store(0, Ordering::SeqCst);
    APP_PAGE_LIMIT_MAX.store(0, Ordering::SeqCst);
    let mut pages: [Option<MappedPage>; MAX_PAGES] = [None; MAX_PAGES];
    let Ok((plan, nplan)) = plan_pages(img) else {
        return Err(());
    };
    let total_frames = nplan + 1;
    if max_pages > 0 && total_frames > max_pages {
        APP_PAGE_LIMIT_NEED.store(total_frames, Ordering::SeqCst);
        APP_PAGE_LIMIT_MAX.store(max_pages, Ordering::SeqCst);
        let mut u = uart::raw();
        let _ = writeln!(u, "el0: app-limit kind=pages need={} max={}", total_frames, max_pages);
        return Err(());
    }
    for i in 0..nplan {
        let (page_va, perm) = plan[i].unwrap();
        let Some(pa) = frame::alloc() else {
            teardown(&pages, None);
            return Err(());
        };
        unsafe {
            core::ptr::write_bytes(paging::frame_cpu_va(pa) as *mut u8, 0, PAGE as usize);
        }
        if !map_perm(page_va, pa, perm) {
            frame::free(pa);
            teardown(&pages, None);
            return Err(());
        }
        pages[i] = Some(MappedPage {
            va: page_va,
            pa,
            perm,
        });
    }

    for i in 0..img.nseg {
        let seg = img.segs[i];
        for j in 0..seg.filesz {
            let dest = seg.vaddr + j;
            let Some(idx) = find_page(&pages, dest) else {
                teardown(&pages, None);
                return Err(());
            };
            let m = pages[idx].unwrap();
            let src = (seg.offset + j) as usize;
            write_pa(m.pa, dest & 0xfff, elf[src]);
        }
        for j in seg.filesz..seg.memsz {
            let dest = seg.vaddr + j;
            let Some(idx) = find_page(&pages, dest) else {
                teardown(&pages, None);
                return Err(());
            };
            let m = pages[idx].unwrap();
            write_pa(m.pa, dest & 0xfff, 0);
        }
    }

    let entry_page = img.entry & !0xfff;
    let Some(idx) = find_page(&pages, entry_page) else {
        teardown(&pages, None);
        return Err(());
    };
    if pages[idx].unwrap().perm != Perm::Exec {
        teardown(&pages, None);
        return Err(());
    }

    for slot in &pages {
        if let Some(m) = slot {
            if m.perm == Perm::Exec {
                sync_range(paging::frame_cpu_va(m.pa) as *const u8, PAGE as usize);
                // ADR-097: the XO text VA is EL1-readable and not
                // EL0-data-accessible, so PAN does not apply; the uaccess
                // window (ADR-080) is kept for the `xo-leak-probe` build,
                // where text is EL0-readable again.
                crate::pan::with_user_access(|| sync_range(m.va as *const u8, PAGE as usize));
            }
        }
    }

    let stack_va = paging::LOADER_STACK_VA;
    if find_page(&pages, stack_va).is_some() {
        teardown(&pages, None);
        return Err(());
    }
    let Some(stack_pa) = frame::alloc() else {
        teardown(&pages, None);
        return Err(());
    };
    unsafe {
        core::ptr::write_bytes(paging::frame_cpu_va(stack_pa) as *mut u8, 0, PAGE as usize);
    }
    if !paging::map_el0_rw(stack_va, stack_pa) {
        frame::free(stack_pa);
        teardown(&pages, None);
        return Err(());
    }

    Ok((img.entry, pages, Some((stack_va, stack_pa))))
}

/// Flatten `PT_LOAD` at/after `EL0_PAGE` the same way host `build.rs`
/// does for A2. rust-lld's ELF-header load at `0x80000000` is dropped.
/// Used by the A2 memcpy path so it can consume FAT `/hello`.
pub(crate) fn flatten_pt_load(elf: &[u8]) -> Option<Vec<u8>> {
    let img = parse_elf64(elf).ok()?;
    let mut min_va = u64::MAX;
    let mut max_end = 0u64;
    let mut any = false;
    for i in 0..img.nseg {
        let s = img.segs[i];
        if s.vaddr < paging::EL0_PAGE {
            continue;
        }
        any = true;
        if s.vaddr < min_va {
            min_va = s.vaddr;
        }
        let end = s.vaddr.checked_add(s.memsz)?;
        if end > max_end {
            max_end = end;
        }
    }
    if !any || min_va != paging::EL0_PAGE {
        return None;
    }
    let len = (max_end - min_va) as usize;
    if len == 0 || len > 3584 {
        return None;
    }
    let mut image = alloc::vec![0u8; len];
    for i in 0..img.nseg {
        let s = img.segs[i];
        if s.vaddr < paging::EL0_PAGE {
            continue;
        }
        let dest = (s.vaddr - min_va) as usize;
        let src = s.offset as usize;
        let n = s.filesz as usize;
        if src > elf.len() || n > elf.len() - src || dest > image.len() || n > image.len() - dest {
            return None;
        }
        image[dest..dest + n].copy_from_slice(&elf[src..src + n]);
    }
    Some(image)
}

/// ADR-097: the app-hdr page (ELF headers + `.rodata`) as the loader maps it:
/// one 4 KiB image of every read-only `PT_LOAD` below `EL0_PAGE`. The A2
/// memcpy path maps this EL0 read-only next to the text page.
pub(crate) fn ro_page_image(elf: &[u8]) -> Option<Vec<u8>> {
    let img = parse_elf64(elf).ok()?;
    let mut page = alloc::vec![0u8; PAGE as usize];
    let mut any = false;
    for i in 0..img.nseg {
        let s = img.segs[i];
        if s.vaddr >= paging::EL0_PAGE {
            continue;
        }
        if perm_of(s.flags).ok()? != Perm::Ro {
            return None;
        }
        let end = s.vaddr.checked_add(s.memsz)?;
        if s.vaddr < paging::MAP_WINDOW || end > paging::MAP_WINDOW + PAGE {
            return None;
        }
        let dest = (s.vaddr - paging::MAP_WINDOW) as usize;
        let src = s.offset as usize;
        let n = s.filesz as usize;
        if src > elf.len() || n > elf.len() - src {
            return None;
        }
        page[dest..dest + n].copy_from_slice(&elf[src..src + n]);
        any = true;
    }
    if any {
        Some(page)
    } else {
        None
    }
}

/// ADR-097 probe hook: an image mapped by the real loader path, not run.
pub(crate) struct Loaded {
    pub entry: u64,
    pub stack_va: u64,
    pages: [Option<MappedPage>; MAX_PAGES],
    stack: Option<(u64, u64)>,
}

impl Loaded {
    /// Frame backing the loaded page at `va`, if any.
    pub fn pa_of(&self, va: u64) -> Option<u64> {
        find_page(&self.pages, va).and_then(|i| self.pages[i].map(|m| m.pa))
    }
}

/// Map `elf` exactly as `run_image` does (same `load_image`), without ERET.
pub(crate) fn load_only(elf: &[u8]) -> Option<Loaded> {
    if el0::is_active() || !paging::user_map_ready() {
        return None;
    }
    let img = parse_elf64(elf).ok()?;
    let (entry, pages, stack) = load_image(elf, &img).ok()?;
    let stack_va = stack.map(|s| s.0)?;
    Some(Loaded { entry, stack_va, pages, stack })
}

pub(crate) fn unload(l: Loaded) {
    teardown(&l.pages, l.stack);
}

#[cfg(feature = "workapp-smp2")]
pub(crate) struct TaskElf {
    pub space: paging::TaskSpace,
    pub entry: u64,
    pub stack_top: u64,
    frames: [u64; MAX_PAGES + 1],
    nframes: usize,
}

#[cfg(feature = "workapp-smp2")]
pub(crate) fn load_elf_into_task_space(elf: &[u8]) -> Option<TaskElf> {
    let img = parse_elf64(elf).ok()?;
    let (plan, nplan) = plan_pages(&img).ok()?;
    let space = paging::task_space_new()?;
    let mut frames = [0u64; MAX_PAGES + 1];
    let mut nframes = 0usize;
    let mut pages: [Option<MappedPage>; MAX_PAGES] = [None; MAX_PAGES];
    let free_all = |space: &paging::TaskSpace, frames: &[u64], nframes: usize| {
        for &pa in &frames[..nframes] { frame::free(pa); }
        paging::task_space_free(space);
    };
    for i in 0..nplan {
        let (page_va, perm) = plan[i].unwrap();
        let Some(pa) = frame::alloc() else { free_all(&space, &frames, nframes); return None; };
        frames[nframes] = pa;
        nframes += 1;
        unsafe { core::ptr::write_bytes(paging::frame_cpu_va(pa) as *mut u8, 0, PAGE as usize); }
        let slot = ((page_va.checked_sub(paging::MAP_WINDOW)?) / PAGE) as usize;
        let leaf = match perm {
            Perm::Ro => paging::TaskLeaf::Ro,
            Perm::Rw => paging::TaskLeaf::Rw,
            Perm::Exec => if cfg!(feature = "xo-leak-probe") { paging::TaskLeaf::Rx } else { paging::TaskLeaf::Xo },
        };
        if !paging::task_space_map(&space, slot, pa, leaf) { free_all(&space, &frames, nframes); return None; }
        pages[i] = Some(MappedPage { va: page_va, pa, perm });
    }
    for i in 0..img.nseg {
        let seg = img.segs[i];
        for j in 0..seg.filesz {
            let dest = seg.vaddr + j;
            let Some(idx) = find_page(&pages, dest) else { free_all(&space, &frames, nframes); return None; };
            write_pa(pages[idx].unwrap().pa, dest & 0xfff, elf[(seg.offset + j) as usize]);
        }
        for j in seg.filesz..seg.memsz {
            let dest = seg.vaddr + j;
            let Some(idx) = find_page(&pages, dest) else { free_all(&space, &frames, nframes); return None; };
            write_pa(pages[idx].unwrap().pa, dest & 0xfff, 0);
        }
    }
    let entry_page = img.entry & !0xfff;
    let Some(idx) = find_page(&pages, entry_page) else { free_all(&space, &frames, nframes); return None; };
    if pages[idx].unwrap().perm != Perm::Exec { free_all(&space, &frames, nframes); return None; }
    for slot in &pages {
        if let Some(m) = slot {
            if m.perm == Perm::Exec { sync_range(paging::frame_cpu_va(m.pa) as *const u8, PAGE as usize); }
        }
    }
    let stack_va = paging::LOADER_STACK_VA;
    if find_page(&pages, stack_va).is_some() { free_all(&space, &frames, nframes); return None; }
    let Some(stack_pa) = frame::alloc() else { free_all(&space, &frames, nframes); return None; };
    frames[nframes] = stack_pa;
    nframes += 1;
    unsafe { core::ptr::write_bytes(paging::frame_cpu_va(stack_pa) as *mut u8, 0, PAGE as usize); }
    let stack_slot = ((stack_va.checked_sub(paging::MAP_WINDOW)?) / PAGE) as usize;
    if !paging::task_space_map(&space, stack_slot, stack_pa, paging::TaskLeaf::Rw) { free_all(&space, &frames, nframes); return None; }
    Some(TaskElf { space, entry: img.entry, stack_top: stack_va + PAGE - 16, frames, nframes })
}

#[cfg(feature = "workapp-smp2")]
pub(crate) fn free_task_elf(t: TaskElf) {
    for &pa in &t.frames[..t.nframes] { frame::free(pa); }
    paging::task_space_free(&t.space);
}

/// FAT `/hello` bytes that this kernel `build.rs` published. Size must
/// match `HELLO_ELF_LEN` so a swapped slot cannot silently satisfy A2–A4.
pub(crate) fn hello_elf() -> Option<Vec<u8>> {
    let elf = fat::read_file(HELLO_SLOT, HELLO_SLOT_MAX)?;
    if elf.len() != HELLO_ELF_LEN || elf[0] != 0x7f || &elf[1..4] != b"ELF" {
        return None;
    }
    Some(elf)
}

/// Map `elf` with the A3 `PT_LOAD` walker and `ERET`. Used by the
/// A3/A4 FAT probes and by the A9 FAT slot (no embed fallback).
pub(crate) fn run_image(elf: &[u8]) -> bool {
    // hello-libctos last uart_write is `libctos: ok\n` (12 bytes).
    run_image_expecting(elf, 12)
}

/// Same as [`run_image`], but accept a specific last `uart_write` length.
/// ADR-059 `fs-libctos` ends with `libctos: fs-ok\n` (15 bytes).
pub(crate) fn run_image_expecting(elf: &[u8], last_uart_len: u64) -> bool {
    run_image_expecting_uart_range(elf, last_uart_len, last_uart_len)
}

/// Like `run_image_expecting`, but the last `uart_write` length may fall
/// in `min_uart_len..=max_uart_len` (ADR-114 R2c: `ticks=<n>` has a
/// variable digit count).
pub(crate) fn run_image_expecting_uart_range(
    elf: &[u8],
    min_uart_len: u64,
    max_uart_len: u64,
) -> bool {
    run_image_expecting_uart_range_with_limits(
        elf,
        min_uart_len,
        max_uart_len,
        AppLimits::default_limits(),
    )
}

/// Step 4b (ADR-123): like `run_image_expecting_uart_range`, with explicit
/// per-app resource limits (e.g. `AppLimits::inference_limits()`).
pub(crate) fn run_image_expecting_uart_range_with_limits(
    elf: &[u8],
    min_uart_len: u64,
    max_uart_len: u64,
    limits: AppLimits,
) -> bool {
    if el0::is_active() || !paging::user_map_ready() {
        return false;
    }
    let Ok(img) = parse_elf64(elf) else {
        return false;
    };
    syscall::reset_probe_flags();
    let Ok((entry, pages, stack)) = load_image_with_limit(elf, &img, limits.max_pages) else {
        return false;
    };
    let Some((stack_va, stack_pa)) = stack else {
        teardown(&pages, None);
        return false;
    };
    let user_sp = stack_va + PAGE;
    el0::install_app(entry, user_sp, paging::user_ttbr0());
    el0::arm_app_cpu_budget(limits.max_cpu_ticks);
    #[cfg(any(feature = "workapp-vserror", feature = "telapp-vserror"))]
    crate::wvserror::before_eret();
    syscall::app_run_begin();
    syscall::set_app_handle_limit(limits.max_handles);
    syscall::set_app_output_limit(limits.max_output_bytes);
    timer::arm_app_tick();
    unsafe {
        exception::eret_to_el0(black_box(entry), 0, user_sp);
    }
    timer::stop();
    el0::disarm_app_cpu_budget();
    // ADR-114 R3c: an SError that became pending during the last call
    // (SYS_EXIT) is not taken either; check it before trusting the run.
    if exception::serror_at_el0_return() {
        syscall::kill_app();
    }
    #[cfg(any(feature = "workapp-vserror", feature = "telapp-vserror"))]
    crate::wvserror::after_run();
    teardown(&pages, Some((stack_va, stack_pa)));
    if el0::is_active() {
        el0::clear_active();
        return false;
    }
    let n = syscall::last_uart_write();
    syscall::yield_seen()
        && syscall::uart_seen()
        && syscall::exit_seen()
        && !syscall::app_killed()
        && n >= min_uart_len
        && n <= max_uart_len
        && syscall::last_exit_status() == 0
        && syscall::yield_count() >= 1
}

/// ADR-114 R3 (test builds): map `elf`, `ERET`, and return the app's
/// `SYS_EXIT` status, or `None` if it did not exit cleanly.
#[cfg(test)]
pub(crate) fn run_image_status(elf: &[u8]) -> Option<u64> {
    run_image_status_with_limits(elf, AppLimits::default_limits())
}

/// ADR-114 R4b (test builds): like run_image_status, with explicit per-app
/// resource limits (pages, concurrent handles, lower-EL CNTP timer ticks).
#[cfg(test)]
pub(crate) fn run_image_status_with_limits(elf: &[u8], limits: AppLimits) -> Option<u64> {
    if el0::is_active() || !paging::user_map_ready() {
        return None;
    }
    let img = parse_elf64(elf).ok()?;
    syscall::reset_probe_flags();
    syscall::clear_last_uart_bytes();
    let (entry, pages, stack) = load_image_with_limit(elf, &img, limits.max_pages).ok()?;
    let Some((stack_va, stack_pa)) = stack else {
        teardown(&pages, None);
        return None;
    };
    let user_sp = stack_va + PAGE;
    el0::install_app(entry, user_sp, paging::user_ttbr0());
    el0::arm_app_cpu_budget(limits.max_cpu_ticks);
    syscall::app_run_begin();
    syscall::set_app_handle_limit(limits.max_handles);
    syscall::set_app_output_limit(limits.max_output_bytes);
    timer::arm_app_tick();
    unsafe {
        exception::eret_to_el0(black_box(entry), 0, user_sp);
    }
    timer::stop();
    el0::disarm_app_cpu_budget();
    if exception::serror_at_el0_return() {
        syscall::kill_app();
    }
    teardown(&pages, Some((stack_va, stack_pa)));
    if el0::is_active() {
        el0::clear_active();
        return None;
    }
    if !syscall::exit_seen() || syscall::app_killed() {
        return None;
    }
    Some(syscall::last_exit_status())
}


/// Step 4b follow-up (ADR-124): bounded EL0 LM page-slot validator.
/// Permits RO only in lm-ro, XO text only in lm-text, and RW only in lm-rw
/// below the 32 KiB user stack. Never permits W+X or standard 3-page slots.
fn lm_page_slot_ok(va: u64, perm: Perm) -> bool {
    let stack_lo = paging::LM_STACK_TOP - (paging::LM_STACK_PAGES as u64) * PAGE;
    match perm {
        Perm::Ro => va >= paging::LM_RO_VA && va < paging::LM_RO_END,
        Perm::Exec => va >= paging::LM_TEXT_VA && va < paging::LM_TEXT_END,
        Perm::Rw => va >= paging::LM_RW_VA && va < stack_lo,
    }
}

fn teardown_vec(pages: &[MappedPage]) {
    for m in pages {
        let _ = paging::unmap_page(m.va);
        frame::free(m.pa);
    }
}

fn plan_lm_pages(img: &Image) -> Result<Vec<(u64, Perm)>, ParseError> {
    let mut plan: Vec<(u64, Perm)> = Vec::new();
    for i in 0..img.nseg {
        let seg = img.segs[i];
        let perm = perm_of(seg.flags)?;
        let start = seg.vaddr & !0xfff;
        let end = (seg.vaddr + seg.memsz + PAGE - 1) & !0xfff;
        let mut va = start;
        while va < end {
            if let Some(slot) = plan.iter_mut().find(|(pva, _)| *pva == va) {
                slot.1 = combine_perm(slot.1, perm)?;
            } else {
                plan.push((va, perm));
            }
            va += PAGE;
        }
    }
    for &(va, perm) in &plan {
        if !lm_page_slot_ok(va, perm) {
            return Err(ParseError::OffSlot);
        }
    }
    Ok(plan)
}

fn load_lm_image(
    elf: &[u8],
    img: &Image,
    model_bytes: &[u8],
    limits: AppLimits,
) -> Result<(u64, Vec<MappedPage>), ()> {
    APP_PAGE_LIMIT_NEED.store(0, Ordering::SeqCst);
    APP_PAGE_LIMIT_MAX.store(0, Ordering::SeqCst);
    if !limits.allow_lm_slots {
        return Err(());
    }
    if model_bytes.is_empty() || model_bytes.len() > crate::vfs::FAT_RO_MODEL_MAX {
        return Err(());
    }
    let Ok(plan) = plan_lm_pages(img) else {
        return Err(());
    };
    let model_pages = (model_bytes.len() + PAGE as usize - 1) / PAGE as usize;
    let total_frames = plan.len() + paging::LM_STACK_PAGES + model_pages;
    if limits.max_pages > 0 && total_frames > limits.max_pages {
        APP_PAGE_LIMIT_NEED.store(total_frames, Ordering::SeqCst);
        APP_PAGE_LIMIT_MAX.store(limits.max_pages, Ordering::SeqCst);
        let mut u = uart::raw();
        let _ = writeln!(
            u,
            "el0: app-limit kind=pages need={} max={}",
            total_frames, limits.max_pages
        );
        return Err(());
    }

    let mut pages: Vec<MappedPage> = Vec::with_capacity(total_frames);

    // 1. Allocate & map ELF PT_LOAD pages (lm-ro, lm-text XO, lm-rw).
    for (page_va, perm) in plan {
        let Some(pa) = frame::alloc() else {
            teardown_vec(&pages);
            return Err(());
        };
        unsafe {
            core::ptr::write_bytes(paging::frame_cpu_va(pa) as *mut u8, 0, PAGE as usize);
        }
        if !map_perm(page_va, pa, perm) {
            frame::free(pa);
            teardown_vec(&pages);
            return Err(());
        }
        pages.push(MappedPage {
            va: page_va,
            pa,
            perm,
        });
    }

    // Copy segment bytes into mapped frames (page-by-page for speed).
    for i in 0..img.nseg {
        let seg = img.segs[i];
        let mut off = 0u64;
        while off < seg.filesz {
            let dest = seg.vaddr + off;
            let page_va = dest & !0xfff;
            let in_page = (dest & 0xfff) as usize;
            let take = core::cmp::min((seg.filesz - off) as usize, PAGE as usize - in_page);
            let Some(m) = pages.iter().find(|p| p.va == page_va) else {
                teardown_vec(&pages);
                return Err(());
            };
            let src_start = (seg.offset + off) as usize;
            let dst = paging::frame_cpu_va(m.pa) as *mut u8;
            unsafe {
                core::ptr::copy_nonoverlapping(
                    elf.as_ptr().add(src_start),
                    dst.add(in_page),
                    take,
                );
            }
            off += take as u64;
        }
    }

    let entry_page = img.entry & !0xfff;
    let Some(entry_m) = pages.iter().find(|p| p.va == entry_page) else {
        teardown_vec(&pages);
        return Err(());
    };
    if entry_m.perm != Perm::Exec {
        teardown_vec(&pages);
        return Err(());
    }
    for m in &pages {
        if m.perm == Perm::Exec {
            sync_range(paging::frame_cpu_va(m.pa) as *const u8, PAGE as usize);
            crate::pan::with_user_access(|| sync_range(m.va as *const u8, PAGE as usize));
        }
    }

    // 2. Allocate & map 32 KiB EL0 user stack at top of lm-rw (EL0-RW + NX).
    let stack_lo = paging::LM_STACK_TOP - (paging::LM_STACK_PAGES as u64) * PAGE;
    for s in 0..paging::LM_STACK_PAGES {
        let va = stack_lo + (s as u64) * PAGE;
        let Some(pa) = frame::alloc() else {
            teardown_vec(&pages);
            return Err(());
        };
        unsafe {
            core::ptr::write_bytes(paging::frame_cpu_va(pa) as *mut u8, 0, PAGE as usize);
        }
        if !paging::map_el0_rw(va, pa) {
            frame::free(pa);
            teardown_vec(&pages);
            return Err(());
        }
        pages.push(MappedPage {
            va,
            pa,
            perm: Perm::Rw,
        });
    }

    // 3. Allocate & map read-only GGUF model pages at lm-model (EL0-RO + NX).
    for p in 0..model_pages {
        let va = paging::LM_MODEL_VA + (p as u64) * PAGE;
        if va >= paging::LM_MODEL_END {
            teardown_vec(&pages);
            return Err(());
        }
        let Some(pa) = frame::alloc() else {
            teardown_vec(&pages);
            return Err(());
        };
        let dst = paging::frame_cpu_va(pa) as *mut u8;
        unsafe {
            core::ptr::write_bytes(dst, 0, PAGE as usize);
        }
        let start = p * PAGE as usize;
        let take = core::cmp::min(PAGE as usize, model_bytes.len() - start);
        unsafe {
            core::ptr::copy_nonoverlapping(model_bytes.as_ptr().add(start), dst, take);
        }
        if !paging::map_el0_ro(va, pa) {
            frame::free(pa);
            teardown_vec(&pages);
            return Err(());
        }
        pages.push(MappedPage {
            va,
            pa,
            perm: Perm::Ro,
        });
    }

    Ok((img.entry, pages))
}

/// Step 4b follow-up (ADR-124): run the opt-in EL0 tiny LM binary with a
/// kernel-mapped read-only GGUF model at LM_MODEL_VA (model_len in x0).
/// Returns Some(exit_status) on clean SYS_EXIT, or None on load/fault/kill.
pub(crate) fn run_lm_image_status(
    elf: &[u8],
    model_bytes: &[u8],
    limits: AppLimits,
) -> Option<u64> {
    if el0::is_active() || !paging::user_map_ready() {
        return None;
    }
    let img = parse_elf64(elf).ok()?;
    syscall::reset_probe_flags();
    syscall::clear_last_uart_bytes();
    let (entry, pages) = load_lm_image(elf, &img, model_bytes, limits).ok()?;
    let user_sp = paging::LM_STACK_TOP;
    el0::install_app(entry, user_sp, paging::user_ttbr0());
    el0::arm_app_cpu_budget(limits.max_cpu_ticks);
    syscall::app_run_begin();
    syscall::set_app_handle_limit(limits.max_handles);
    syscall::set_app_output_limit(limits.max_output_bytes);
    timer::arm_app_tick();
    unsafe {
        exception::eret_to_el0(black_box(entry), model_bytes.len() as u64, user_sp);
    }
    timer::stop();
    el0::disarm_app_cpu_budget();
    if exception::serror_at_el0_return() {
        syscall::kill_app();
    }
    teardown_vec(&pages);
    if el0::is_active() {
        el0::clear_active();
        return None;
    }
    if !syscall::exit_seen() || syscall::app_killed() {
        return None;
    }
    Some(syscall::last_exit_status())
}

fn run_loaded() -> bool {
    let Some(elf) = hello_elf() else {
        return false;
    };
    run_image(&elf)
}

/// A4 / ADR-024: same A3 map, but standing **task** until `SYS_EXIT`.
/// `is_active()` is true for the lifetime; leftover active is Failed.
pub(crate) fn run_hello_as_task() -> bool {
    if el0::is_active() || !paging::user_map_ready() {
        return false;
    }
    let Some(elf) = hello_elf() else {
        return false;
    };
    let Ok(img) = parse_elf64(&elf) else {
        return false;
    };
    syscall::reset_probe_flags();
    el0::reset_task_flags();
    let Ok((entry, pages, stack)) = load_image(&elf, &img) else {
        return false;
    };
    let Some((stack_va, stack_pa)) = stack else {
        teardown(&pages, None);
        return false;
    };
    let user_sp = stack_va + PAGE;
    el0::install_task(entry, user_sp, paging::user_ttbr0());
    if !el0::is_active() || !el0::is_task() {
        teardown(&pages, Some((stack_va, stack_pa)));
        el0::clear_active();
        return false;
    }
    syscall::app_run_begin();
    unsafe {
        exception::eret_to_el0(black_box(entry), 0, user_sp);
    }
    if exception::serror_at_el0_return() {
        syscall::kill_app();
    }
    teardown(&pages, Some((stack_va, stack_pa)));
    if el0::is_active() {
        el0::clear_active();
        return false;
    }
    el0::task_active_seen()
        && el0::task_exit_seen()
        && syscall::yield_seen()
        && syscall::uart_seen()
        && syscall::exit_seen()
        && !syscall::app_killed()
        && syscall::last_uart_write() == 12
        && syscall::last_exit_status() == 0
        && syscall::yield_count() >= 1
}

/// Serial proof: guest parsed ELF, mapped PT_LOAD, ERET to e_entry.
#[allow(dead_code)] // hello kernel only; cargo test uses the cases below.
pub fn observe_probe() -> bool {
    if !paging::mmu_enabled() || !paging::user_map_ready() {
        return false;
    }
    let Some(elf) = hello_elf() else {
        return false;
    };
    let Ok(img) = parse_elf64(&elf) else {
        return false;
    };
    // ADR-092 (G1): live EL0-reachability walk on the app's first yield.
    crate::reach::arm_live();
    if !run_loaded() {
        return false;
    }
    let mut w = uart::raw();
    let _ = writeln!(w, "loader: mapped segs={} entry={:#x}", img.nseg, img.entry);
    let _ = writeln!(w, "loader: ok");
    true
}

#[cfg(test)]
fn put_u16(buf: &mut [u8], off: usize, v: u16) {
    buf[off..off + 2].copy_from_slice(&v.to_le_bytes());
}

#[cfg(test)]
fn put_u32(buf: &mut [u8], off: usize, v: u32) {
    buf[off..off + 4].copy_from_slice(&v.to_le_bytes());
}

#[cfg(test)]
fn put_u64(buf: &mut [u8], off: usize, v: u64) {
    buf[off..off + 8].copy_from_slice(&v.to_le_bytes());
}

#[cfg(test)]
fn write_ehdr(buf: &mut [u8], entry: u64, phoff: u64, phnum: u16) {
    buf[0..4].copy_from_slice(b"\x7fELF");
    buf[EI_CLASS] = ELFCLASS64;
    buf[EI_DATA] = ELFDATA2LSB;
    buf[EI_VERSION] = EV_CURRENT;
    put_u16(buf, 16, ET_EXEC);
    put_u16(buf, 18, EM_AARCH64);
    put_u32(buf, 20, 1);
    put_u64(buf, 24, entry);
    put_u64(buf, 32, phoff);
    put_u16(buf, 52, EHSIZE as u16);
    put_u16(buf, 54, PHDR_SIZE as u16);
    put_u16(buf, 56, phnum);
}

#[cfg(test)]
fn write_phdr(
    buf: &mut [u8],
    off: usize,
    p_type: u32,
    flags: u32,
    offset: u64,
    vaddr: u64,
    filesz: u64,
    memsz: u64,
) {
    put_u32(buf, off, p_type);
    put_u32(buf, off + 4, flags);
    put_u64(buf, off + 8, offset);
    put_u64(buf, off + 16, vaddr);
    put_u64(buf, off + 32, filesz);
    put_u64(buf, off + 40, memsz);
}

#[cfg(test)]
#[test_case]
fn loader_elf_is_not_the_a2_flat_image() {
    let elf = hello_elf().expect("FAT /hello must be this build's ELF");
    assert_eq!(&elf[0..4], b"\x7fELF");
    assert_ne!(&elf[0..4], &[0; 4], "A3 slot must be the ELF, not zeros");
    assert_eq!(elf.len(), HELLO_ELF_LEN);
    let img = parse_elf64(&elf).expect("hello ELF must parse");
    assert_eq!(img.entry, paging::EL0_PAGE);
    assert!(img.nseg >= 1);
    assert!(img.segs[..img.nseg]
        .iter()
        .any(|s| s.vaddr == paging::EL0_PAGE));
    let flat = flatten_pt_load(&elf).expect("A2 flatten of the same ELF");
    assert_eq!(flat.len(), HELLO_LEN);
    assert_ne!(&flat[0..4], b"\x7fELF", "A2 flatten is not the ELF header");
}

#[cfg(test)]
#[test_case]
fn loader_rejects_pt_interp() {
    let mut elf = [0u8; 128];
    write_ehdr(&mut elf, paging::EL0_PAGE, 64, 1);
    write_phdr(&mut elf, 64, PT_INTERP, 4, 0, 0, 0, 0);
    assert_eq!(parse_elf64(&elf), Err(ParseError::Interp));
}

#[cfg(test)]
#[test_case]
fn loader_plans_hello_as_ro_hdr_and_xo_text() {
    let elf = hello_elf().expect("FAT /hello must be this build's ELF");
    let img = parse_elf64(&elf).expect("hello ELF must parse");
    let (plan, n) = plan_pages(&img).expect("ADR-097 layout must plan");
    assert_eq!(n, 2, "app-hdr (headers + .rodata) + app-text");
    assert!(plan[..n]
        .iter()
        .any(|p| p.is_some_and(|(va, perm)| va == paging::EL0_PAGE && perm == Perm::Exec)));
    assert!(plan[..n]
        .iter()
        .any(|p| p.is_some_and(|(va, perm)| va == paging::MAP_WINDOW && perm == Perm::Ro)));
    let ro = ro_page_image(&elf).expect("app-hdr page image");
    let text = flatten_pt_load(&elf).expect("text image");
    let s = b"libctos: hi\n";
    assert!(ro.windows(s.len()).any(|w| w == s), ".rodata must be on the app-hdr page");
    assert!(!text.windows(s.len()).any(|w| w == s), "no .rodata on the XO text page");
}

#[cfg(test)]
#[test_case]
fn loader_rejects_ro_on_text_page() {
    // The pre-ADR-097 layout: RX text + R rodata on one page.
    let mut elf = [0u8; 192];
    write_ehdr(&mut elf, paging::EL0_PAGE, 64, 2);
    write_phdr(&mut elf, 64, PT_LOAD, PF_X | 4, 0, paging::EL0_PAGE, 4, 4);
    write_phdr(&mut elf, 64 + PHDR_SIZE, PT_LOAD, 4, 0x80, paging::EL0_PAGE + 0x80, 4, 4);
    let img = parse_elf64(&elf).expect("each segment alone is fine");
    assert_eq!(plan_pages(&img).err(), Some(ParseError::RoOnText));
}

#[cfg(test)]
#[test_case]
fn loader_rejects_pages_outside_app_slots() {
    // Read-only data on the next page after the header page.
    let mut elf = [0u8; 192];
    write_ehdr(&mut elf, paging::EL0_PAGE, 64, 2);
    write_phdr(&mut elf, 64, PT_LOAD, PF_X | 4, 0, paging::EL0_PAGE, 4, 4);
    write_phdr(&mut elf, 64 + PHDR_SIZE, PT_LOAD, 4, 0x80, paging::MAP_WINDOW + 0x1080, 4, 4);
    let img = parse_elf64(&elf).expect("parses");
    assert_eq!(plan_pages(&img).err(), Some(ParseError::OffSlot));
}

#[cfg(test)]
#[test_case]
fn loader_rejects_wx_via_overlapping_pages() {
    let mut elf = [0u8; 192];
    write_ehdr(&mut elf, paging::EL0_PAGE, 64, 2);
    write_phdr(&mut elf, 64, PT_LOAD, PF_X, 0, paging::EL0_PAGE, 4, 4);
    write_phdr(
        &mut elf,
        64 + PHDR_SIZE,
        PT_LOAD,
        PF_W,
        0x80,
        paging::EL0_PAGE + 0x80,
        4,
        4,
    );
    let img = parse_elf64(&elf).expect("each segment is not W+X alone");
    assert_eq!(plan_pages(&img).err(), Some(ParseError::WxSegment));
}

#[cfg(test)]
#[test_case]
fn loader_rejects_wx_pt_load() {
    let mut elf = [0u8; 128];
    write_ehdr(&mut elf, paging::EL0_PAGE, 64, 1);
    write_phdr(
        &mut elf,
        64,
        PT_LOAD,
        PF_X | PF_W,
        0,
        paging::EL0_PAGE,
        4,
        4,
    );
    elf[0..4].copy_from_slice(b"\x7fELF");
    assert_eq!(parse_elf64(&elf), Err(ParseError::WxSegment));
}

#[cfg(test)]
#[test_case]
fn loader_rejects_truncated() {
    assert_eq!(parse_elf64(b"\x7fELF"), Err(ParseError::Truncated));
    assert_eq!(
        parse_elf64(b"notelf............notelf............notelf............notelf...."),
        Err(ParseError::NotElf)
    );
}

#[cfg(test)]
#[test_case]
fn loader_maps_hello_and_erets() {
    assert!(paging::mmu_enabled());
    assert!(
        run_loaded(),
        "guest ELF loader must map PT_LOAD, ERET, and see libctos hello"
    );
    assert!(!el0::is_active());
    assert_eq!(syscall::last_uart_write(), 12);
    assert_eq!(syscall::last_exit_status(), 0);
}

#[cfg(test)]
pub(crate) fn plan_pages_count(elf: &[u8]) -> Result<usize, ParseError> {
    let img = parse_elf64(elf)?;
    plan_pages(&img).map(|(_, n)| n)
}

#[cfg(test)]
pub(crate) fn build_oversized_elf_segs(n_segs: usize) -> Vec<u8> {
    let ph_end = EHSIZE + n_segs * PHDR_SIZE;
    let payload_off = (ph_end + 0xfff) & !0xfff;
    let mut elf = alloc::vec![0u8; payload_off + 4];
    write_ehdr(&mut elf, paging::EL0_PAGE, EHSIZE as u64, n_segs as u16);
    for i in 0..n_segs {
        let va = paging::MAP_WINDOW + (i as u64) * PAGE;
        let flags = if va == paging::EL0_PAGE { PF_X } else { 4 };
        write_phdr(
            &mut elf,
            EHSIZE + i * PHDR_SIZE,
            PT_LOAD,
            flags,
            payload_off as u64,
            va,
            4,
            4,
        );
    }
    elf
}

#[cfg(test)]
pub(crate) fn build_oversized_elf_pages(
    n_segs: usize,
    pages_per_seg: usize,
    with_filesz: bool,
) -> Vec<u8> {
    let ph_end = EHSIZE + n_segs * PHDR_SIZE;
    let payload_off = (ph_end + 0xfff) & !0xfff;
    let seg_bytes = (pages_per_seg as u64) * PAGE;
    let filesz = if with_filesz { PAGE } else { 4 };
    let total_len = payload_off + (filesz as usize);
    let mut elf = alloc::vec![0u8; total_len];
    if with_filesz {
        for b in &mut elf[payload_off..] {
            *b = 0xAA;
        }
    }
    write_ehdr(&mut elf, paging::EL0_PAGE, EHSIZE as u64, n_segs as u16);
    for i in 0..n_segs {
        let va = paging::MAP_WINDOW + ((i * pages_per_seg) as u64) * PAGE;
        write_phdr(
            &mut elf,
            EHSIZE + i * PHDR_SIZE,
            PT_LOAD,
            4,
            payload_off as u64,
            va,
            filesz,
            seg_bytes,
        );
    }
    elf
}

#[cfg(test)]
#[test_case]
fn loader_rejects_too_many_load_segs() {
    let elf = build_oversized_elf_segs(MAX_SEGS + 1);
    let before = frame::bump_next();
    assert_eq!(parse_elf64(&elf), Err(ParseError::TooManyLoads));
    assert_eq!(run_image_status(&elf), None);
    assert_eq!(frame::bump_next(), before);
    assert!(!el0::is_active());
}

#[cfg(test)]
#[test_case]
fn loader_rejects_too_many_load_pages_single_seg() {
    let elf = build_oversized_elf_pages(1, MAX_PAGES + 1, false);
    let before = frame::bump_next();
    let img = parse_elf64(&elf).expect("1 PT_LOAD segment parses");
    assert_eq!(plan_pages(&img).err(), Some(ParseError::TooManyLoads));
    assert_eq!(run_image_status(&elf), None);
    assert_eq!(frame::bump_next(), before);
    assert!(!el0::is_active());
}

#[cfg(test)]
#[test_case]
fn loader_rejects_too_many_load_pages_multi_seg() {
    let elf = build_oversized_elf_pages(3, 3, false);
    let before = frame::bump_next();
    let img = parse_elf64(&elf).expect("3 PT_LOAD segments parse");
    assert_eq!(plan_pages(&img).err(), Some(ParseError::TooManyLoads));
    assert_eq!(run_image_status(&elf), None);
    assert_eq!(frame::bump_next(), before);
    assert!(!el0::is_active());
}

/// ADR-114 R3e (R3.3): build a minimal valid AArch64 ELF64 LE image with an
/// optional RO data page at MAP_WINDOW and an XO text page at EL0_PAGE.
#[cfg(test)]
pub(crate) fn build_app_elf(ro_data: Option<&[u8]>, text_insns: &[u32]) -> Vec<u8> {
    let nseg: usize = if ro_data.is_some() { 2 } else { 1 };
    let phoff = EHSIZE as u64;
    let data_off = PAGE as usize;
    let text_off = if ro_data.is_some() {
        (2 * PAGE) as usize
    } else {
        PAGE as usize
    };
    let text_len = text_insns.len() * 4;
    let total = text_off + text_len;
    let mut buf = alloc::vec![0u8; total];
    write_ehdr(&mut buf, paging::EL0_PAGE, phoff, nseg as u16);
    let mut ph_idx = 0usize;
    if let Some(ro) = ro_data {
        write_phdr(
            &mut buf,
            EHSIZE + ph_idx * PHDR_SIZE,
            PT_LOAD,
            PF_R,
            data_off as u64,
            paging::MAP_WINDOW,
            ro.len() as u64,
            ro.len() as u64,
        );
        buf[data_off..data_off + ro.len()].copy_from_slice(ro);
        ph_idx += 1;
    }
    write_phdr(
        &mut buf,
        EHSIZE + ph_idx * PHDR_SIZE,
        PT_LOAD,
        PF_R | PF_X,
        text_off as u64,
        paging::EL0_PAGE,
        text_len as u64,
        text_len as u64,
    );
    for (i, &insn) in text_insns.iter().enumerate() {
        put_u32(&mut buf, text_off + i * 4, insn);
    }
    buf
}

/// ADR-114 R3e (R3.3): EL0 ELF that performs a deliberate bad-pointer load or
/// store at EL0_PAGE + 4 targeting bad_addr_lo16.
#[cfg(test)]
pub(crate) fn build_dabort_elf(bad_addr_lo16: u16, is_store: bool) -> Vec<u8> {
    let movz_x0 = 0xD280_0000u32 | ((bad_addr_lo16 as u32) << 5);
    let access = if is_store {
        0xF900_001Fu32 // STR XZR, [X0]
    } else {
        0xF940_0001u32 // LDR X1, [X0]
    };
    let insns = [
        movz_x0,
        access,
        0xD280_0000u32,
        0xD400_0001u32 | ((syscall::SYS_EXIT as u32) << 5),
    ];
    build_app_elf(None, &insns)
}

/// ADR-114 R3e (R3.3): EL0 ELF that executes BRK #imm16 at EL0_PAGE + 4.
#[cfg(test)]
pub(crate) fn build_brk_elf(imm16: u16) -> Vec<u8> {
    let insns = [
        0xD503_201Fu32,
        0xD420_0000u32 | ((imm16 as u32) << 5),
        0xD280_0000u32,
        0xD400_0001u32 | ((syscall::SYS_EXIT as u32) << 5),
    ];
    build_app_elf(None, &insns)
}

/// ADR-114 R3e (R3.3): EL0 ELF that creates /worktmp, writes 8 partial bytes
/// via SYS_FS_WRITE, leaves the FAT16 handle open, and immediately crashes
/// with a bad-pointer store to bad_addr_lo16 at EL0_PAGE + 8 * 4 (+0x20).
#[cfg(test)]
pub(crate) fn build_open_write_then_dabort_elf(bad_addr_lo16: u16) -> Vec<u8> {
    let mut ro = [0u8; 24];
    ro[0..8].copy_from_slice(b"/worktmp");
    ro[16..24].copy_from_slice(b"PARTIAL\n");
    let map_hi16 = ((paging::MAP_WINDOW >> 16) & 0xffff) as u32;
    let movz_x0_map = 0xD2A0_0000u32 | (map_hi16 << 5) | 0;
    let movz_x1_map = 0xD2A0_0000u32 | (map_hi16 << 5) | 1;
    let movz_x9_bad = 0xD280_0000u32 | ((bad_addr_lo16 as u32) << 5) | 9;
    let insns = [
        movz_x0_map,
        0xD280_0101u32,
        0xD400_0001u32 | ((syscall::SYS_FS_CREATE as u32) << 5),
        movz_x1_map,
        0x9100_4021u32,
        0xD280_0102u32,
        0xD400_0001u32 | ((syscall::SYS_FS_WRITE as u32) << 5),
        movz_x9_bad,
        0xF900_013Fu32,
        0xD280_0000u32,
        0xD400_0001u32 | ((syscall::SYS_EXIT as u32) << 5),
    ];
    build_app_elf(Some(&ro), &insns)
}

/// ADR-114 R4b: minimal valid EL0 app that immediately calls SYS_EXIT(0).
/// with_ro = false -> 2 total frames (1 XO text + 1 stack);
/// with_ro = true  -> 3 total frames (1 RO data + 1 XO text + 1 stack).
#[cfg(test)]
pub(crate) fn build_exit_zero_elf(with_ro: bool) -> Vec<u8> {
    let insns = [
        0xD280_0000u32, // MOVZ X0, #0
        0xD400_0001u32 | ((syscall::SYS_EXIT as u32) << 5),
    ];
    if with_ro {
        build_app_elf(Some(b"r4b-page-quota"), &insns)
    } else {
        build_app_elf(None, &insns)
    }
}

/// ADR-114 R4b: EL0 app that opens /workin (FAT16, handle 1), creates /memlim
/// (memfs, handle 2), attempts a 3rd concurrent open (/probe, must return 0),
/// closes /memlim, re-opens /probe (must succeed), closes both handles, and
/// exits 0. Non-zero exit codes 1..=7 identify any unexpected step failure.
#[cfg(test)]
pub(crate) fn build_handle_quota_elf() -> Vec<u8> {
    let mut ro = [0u8; 48];
    ro[0..7].copy_from_slice(b"/workin");
    ro[16..23].copy_from_slice(b"/memlim");
    ro[32..38].copy_from_slice(b"/probe");

    let map_hi16 = ((paging::MAP_WINDOW >> 16) & 0xffff) as u32;
    let movz = |rd: u32, imm16: u32| 0xD280_0000u32 | (imm16 << 5) | rd;
    let movz16 = |rd: u32, hi16: u32| 0xD2A0_0000u32 | (hi16 << 5) | rd;
    let add_imm = |rd: u32, rn: u32, imm12: u32| 0x9100_0000u32 | (imm12 << 10) | (rn << 5) | rd;
    let mov_r = |rd: u32, rm: u32| 0xAA00_03E0u32 | (rm << 16) | rd;
    let svc = |nr: u64| 0xD400_0001u32 | ((nr as u32) << 5);
    let cbz_x0_skip2 = 0xB400_0060u32; // CBZ X0, +3 insns
    let cbnz_x0_skip2 = 0xB500_0060u32; // CBNZ X0, +3 insns

    let insns = [
        // 1. fd1 = fs_open("/workin", 7) -> must be != 0
        movz16(0, map_hi16),
        movz(1, 7),
        svc(syscall::SYS_FS_OPEN),
        cbnz_x0_skip2,
        movz(0, 1),
        svc(syscall::SYS_EXIT),
        mov_r(19, 0),
        // 2. fd2 = fs_create("/memlim", 7) -> must be != 0
        movz16(0, map_hi16),
        add_imm(0, 0, 16),
        movz(1, 7),
        svc(syscall::SYS_FS_CREATE),
        cbnz_x0_skip2,
        movz(0, 2),
        svc(syscall::SYS_EXIT),
        mov_r(20, 0),
        // 3. 3rd concurrent open fs_open("/probe", 6) -> must be refused (0)
        movz16(0, map_hi16),
        add_imm(0, 0, 32),
        movz(1, 6),
        svc(syscall::SYS_FS_OPEN),
        cbz_x0_skip2,
        movz(0, 3),
        svc(syscall::SYS_EXIT),
        // 4. fs_close(fd2) -> must return 0
        mov_r(0, 20),
        svc(syscall::SYS_FS_CLOSE),
        cbz_x0_skip2,
        movz(0, 4),
        svc(syscall::SYS_EXIT),
        // 5. fd3 = fs_open("/probe", 6) -> must now succeed (!= 0)
        movz16(0, map_hi16),
        add_imm(0, 0, 32),
        movz(1, 6),
        svc(syscall::SYS_FS_OPEN),
        cbnz_x0_skip2,
        movz(0, 5),
        svc(syscall::SYS_EXIT),
        mov_r(21, 0),
        // 6. fs_close(fd3) -> must return 0
        mov_r(0, 21),
        svc(syscall::SYS_FS_CLOSE),
        cbz_x0_skip2,
        movz(0, 6),
        svc(syscall::SYS_EXIT),
        // 7. fs_close(fd1) -> must return 0
        mov_r(0, 19),
        svc(syscall::SYS_FS_CLOSE),
        cbz_x0_skip2,
        movz(0, 7),
        svc(syscall::SYS_EXIT),
        // 8. exit(0)
        movz(0, 0),
        svc(syscall::SYS_EXIT),
    ];
    build_app_elf(Some(&ro), &insns)
}

/// ADR-114 R4c: EL0 app that exercises the per-app cumulative output-bytes
/// quota across FAT16 + memfs (max_output_bytes = 32):
/// 1. fs_create("/worktmp") + fs_write(16 B) -> must return 16
/// 2. fs_create("/memout")  + fs_write(16 B) -> must return 16 (total = 32 B)
/// 3. fs_write(fd_fat, 16 B)                 -> must be refused (0)
/// 4. fs_write(fd_mem,  1 B)                 -> must be refused (0)
/// 5. fs_close(fd_mem), fs_unlink("/memout"), fs_close(fd_fat), exit(0)
/// Leaves /worktmp intact at 16 bytes for the caller to verify and unlink.
#[cfg(test)]
pub(crate) fn build_output_quota_elf() -> Vec<u8> {
    let mut ro = [0u8; 64];
    ro[0..8].copy_from_slice(b"/worktmp");
    ro[16..23].copy_from_slice(b"/memout");
    ro[32..48].copy_from_slice(b"0123456789abcdef");

    let map_hi16 = ((paging::MAP_WINDOW >> 16) & 0xffff) as u32;
    let movz = |rd: u32, imm16: u32| 0xD280_0000u32 | (imm16 << 5) | rd;
    let movz16 = |rd: u32, hi16: u32| 0xD2A0_0000u32 | (hi16 << 5) | rd;
    let add_imm = |rd: u32, rn: u32, imm12: u32| 0x9100_0000u32 | (imm12 << 10) | (rn << 5) | rd;
    let sub_imm = |rd: u32, rn: u32, imm12: u32| 0xD100_0000u32 | (imm12 << 10) | (rn << 5) | rd;
    let mov_r = |rd: u32, rm: u32| 0xAA00_03E0u32 | (rm << 16) | rd;
    let svc = |nr: u64| 0xD400_0001u32 | ((nr as u32) << 5);
    let cbz_x0_skip2 = 0xB400_0060u32; // CBZ X0, +3 insns
    let cbnz_x0_skip2 = 0xB500_0060u32; // CBNZ X0, +3 insns

    let insns = [
        // 1. fd1 = fs_create("/worktmp", 8) -> != 0
        movz16(0, map_hi16),
        movz(1, 8),
        svc(syscall::SYS_FS_CREATE),
        cbnz_x0_skip2,
        movz(0, 1),
        svc(syscall::SYS_EXIT),
        mov_r(19, 0),
        // 2. fs_write(fd1, ro+32, 16) -> must return 16
        mov_r(0, 19),
        movz16(1, map_hi16),
        add_imm(1, 1, 32),
        movz(2, 16),
        svc(syscall::SYS_FS_WRITE),
        sub_imm(0, 0, 16),
        cbz_x0_skip2,
        movz(0, 2),
        svc(syscall::SYS_EXIT),
        // 3. fd2 = fs_create("/memout", 7) -> != 0
        movz16(0, map_hi16),
        add_imm(0, 0, 16),
        movz(1, 7),
        svc(syscall::SYS_FS_CREATE),
        cbnz_x0_skip2,
        movz(0, 3),
        svc(syscall::SYS_EXIT),
        mov_r(20, 0),
        // 4. fs_write(fd2, ro+32, 16) -> must return 16 (total = 32)
        mov_r(0, 20),
        movz16(1, map_hi16),
        add_imm(1, 1, 32),
        movz(2, 16),
        svc(syscall::SYS_FS_WRITE),
        sub_imm(0, 0, 16),
        cbz_x0_skip2,
        movz(0, 4),
        svc(syscall::SYS_EXIT),
        // 5. 3rd write: fs_write(fd1, ro+32, 16) -> must be refused (0)
        mov_r(0, 19),
        movz16(1, map_hi16),
        add_imm(1, 1, 32),
        movz(2, 16),
        svc(syscall::SYS_FS_WRITE),
        cbz_x0_skip2,
        movz(0, 5),
        svc(syscall::SYS_EXIT),
        // 6. 4th write: fs_write(fd2, ro+32, 1) -> must be refused (0)
        mov_r(0, 20),
        movz16(1, map_hi16),
        add_imm(1, 1, 32),
        movz(2, 1),
        svc(syscall::SYS_FS_WRITE),
        cbz_x0_skip2,
        movz(0, 6),
        svc(syscall::SYS_EXIT),
        // 7. fs_close(fd2) -> 0
        mov_r(0, 20),
        svc(syscall::SYS_FS_CLOSE),
        cbz_x0_skip2,
        movz(0, 7),
        svc(syscall::SYS_EXIT),
        // 8. fs_unlink("/memout", 7) -> 0
        movz16(0, map_hi16),
        add_imm(0, 0, 16),
        movz(1, 7),
        svc(syscall::SYS_FS_UNLINK),
        cbz_x0_skip2,
        movz(0, 8),
        svc(syscall::SYS_EXIT),
        // 9. fs_close(fd1) -> 0
        mov_r(0, 19),
        svc(syscall::SYS_FS_CLOSE),
        cbz_x0_skip2,
        movz(0, 9),
        svc(syscall::SYS_EXIT),
        // 10. exit(0)
        movz(0, 0),
        svc(syscall::SYS_EXIT),
    ];
    build_app_elf(Some(&ro), &insns)
}

/// ADR-114 R4b: runaway EL0 app that spins forever (B .) at EL0_PAGE + 4.
#[cfg(test)]
pub(crate) fn build_spin_loop_elf() -> Vec<u8> {
    let insns = [
        0xD503_201Fu32, // NOP
        0x1400_0000u32, // B . (infinite loop at EL0_PAGE + 4)
        0xD280_0000u32,
        0xD400_0001u32 | ((syscall::SYS_EXIT as u32) << 5),
    ];
    build_app_elf(None, &insns)
}

/// ADR-114 R4b: runaway EL0 app that creates /worktmp, writes 8 partial bytes,
/// leaves the FAT16 handle open, and spins forever (B .) at EL0_PAGE + 7 * 4.
#[cfg(test)]
pub(crate) fn build_open_write_then_spin_elf() -> Vec<u8> {
    let mut ro = [0u8; 24];
    ro[0..8].copy_from_slice(b"/worktmp");
    ro[16..24].copy_from_slice(b"PARTIAL\n");
    let map_hi16 = ((paging::MAP_WINDOW >> 16) & 0xffff) as u32;
    let movz_x0_map = 0xD2A0_0000u32 | (map_hi16 << 5) | 0;
    let movz_x1_map = 0xD2A0_0000u32 | (map_hi16 << 5) | 1;
    let insns = [
        movz_x0_map,
        0xD280_0101u32,
        0xD400_0001u32 | ((syscall::SYS_FS_CREATE as u32) << 5),
        movz_x1_map,
        0x9100_4021u32,
        0xD280_0102u32,
        0xD400_0001u32 | ((syscall::SYS_FS_WRITE as u32) << 5),
        0x1400_0000u32, // B . (infinite loop at EL0_PAGE + 7 * 4 = 0x8000201c)
        0xD280_0000u32,
        0xD400_0001u32 | ((syscall::SYS_EXIT as u32) << 5),
    ];
    build_app_elf(Some(&ro), &insns)
}
