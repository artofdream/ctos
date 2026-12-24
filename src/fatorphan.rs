//! ADR-120: FAT16 orphan-cluster reclaim at mount.
//!
//! An interrupted FAT16 metadata update can leave clusters allocated in the
//! FAT that no directory entry reaches (for example `unlink` marks the
//! dirent deleted and then frees the chain; a stop in between leaks the
//! chain). This pass runs once, right after `fat::init` mounts the volume:
//!
//! 1. Walk the directory tree (fixed root + subdirectory chains) and every
//!    file chain, following **FAT1**, and mark every reached cluster in a
//!    fixed bitmap (one bit per cluster, 8 KiB for the largest FAT16).
//!    Memory is bounded: the bitmap, a fixed queue of pending subdirectory
//!    start clusters, one sector buffer and one FAT sector pair cache.
//! 2. Every cluster >= 2 that is allocated in FAT1 **or** FAT2 but not
//!    marked is an orphan.
//! 3. Fail closed: on a read error, a loop, a cross-link, an out-of-range
//!    or free link inside a chain, a bad-cluster mark, a file chain whose
//!    length does not match its dirent size, a directory nested deeper than
//!    the bound, more subdirectories than the queue holds, or more than two
//!    FATs, nothing is written and `fat: orphan-reclaim refused
//!    reason=<r> freed=0` is printed. Mount behaviour is otherwise unchanged.
//! 4. FAT copies: ctos writes FAT1 first and FAT2 second
//!    (`Fat16::set_fat_entry`), so after a stop between the two copies FAT1
//!    holds the newer value. Chains are followed in FAT1. After the scan,
//!    every FAT2 entry that differs from FAT1 is rewritten to the FAT1
//!    value (orphans become 0 in both copies, a link that reached FAT1 only
//!    is completed in FAT2). A clean volume (no orphan, FAT1 == FAT2) is
//!    not written at all.
//! 5. Interruption safety: the pass only turns orphan entries into 0 and
//!    copies FAT1 entries into FAT2. It never changes a FAT1 entry of a
//!    reached cluster, so a stop during the repair leaves the same reached
//!    set; the next mount finishes the remaining entries. Running it again
//!    on a finished volume writes nothing.
//!
//! Not a journal, not power-loss proof, no recovery of lost data (an orphan
//! may hold the bytes of a lost new result; freeing it does not bring them
//! back). QEMU virtio-blk only.

use core::fmt::Write;
use core::sync::atomic::{AtomicBool, Ordering};
use spin::Mutex;

use crate::timer;
use crate::uart;
use crate::virtio;

const SECTOR: usize = 512;
/// Largest FAT16 cluster number + 1 (clusters are < 65525).
const MAX_IDS: usize = 65536;
const BITMAP_BYTES: usize = MAX_IDS / 8;
/// Pending subdirectory start clusters.
const QUEUE_MAX: usize = 256;
/// Directory nesting bound (the host checker uses 8).
const DEPTH_MAX: u8 = 8;
/// Bound on one directory's own chain length.
const DIR_CHAIN_MAX: u32 = 4096;

static SEEN: Mutex<[u8; BITMAP_BYTES]> = Mutex::new([0; BITMAP_BYTES]);

#[derive(Clone, Copy)]
pub struct Geo {
    pub reserved: u32,
    pub fats: u32,
    pub fat_sz: u32,
    pub spc: u32,
    pub root_sec: u32,
    pub root_secs: u32,
    pub first_data: u32,
    pub total_sec: u32,
}

/// Reason the pass refused (nothing written).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Refuse {
    Io,
    Loop,
    Crosslink,
    Range,
    BadCluster,
    Length,
    Depth,
    Bounds,
    Geometry,
}

impl Refuse {
    fn name(self) -> &'static str {
        match self {
            Refuse::Io => "io",
            Refuse::Loop => "loop",
            Refuse::Crosslink => "crosslink",
            Refuse::Range => "range",
            Refuse::BadCluster => "bad-cluster",
            Refuse::Length => "length",
            Refuse::Depth => "depth",
            Refuse::Bounds => "bounds",
            Refuse::Geometry => "geometry",
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Report {
    /// Orphan clusters found (allocated in FAT1 or FAT2, reached by nothing).
    pub orphans: u32,
    /// Orphan clusters that are free (0) in both copies after the pass.
    pub freed: u32,
    /// FAT2 entries rewritten to the FAT1 value (includes orphan entries).
    pub mirror_fixed: u32,
    pub refused: Option<Refuse>,
    pub ticks: u64,
}

struct Scan<'a> {
    g: Geo,
    maxc: u32,
    seen: &'a mut [u8; BITMAP_BYTES],
    cache_sec: u32,
    cache1: [u8; SECTOR],
    cache2: [u8; SECTOR],
}

fn rd(lba: u32, buf: &mut [u8; SECTOR]) -> Result<(), Refuse> {
    if virtio::read_sector(lba as u64, buf) {
        Ok(())
    } else {
        Err(Refuse::Io)
    }
}

impl<'a> Scan<'a> {
    fn load(&mut self, c: u32) -> Result<(), Refuse> {
        let off = c * 2;
        let sec = off / SECTOR as u32;
        if self.cache_sec == sec {
            return Ok(());
        }
        rd(self.g.reserved + sec, &mut self.cache1)?;
        if self.g.fats >= 2 {
            rd(self.g.reserved + self.g.fat_sz + sec, &mut self.cache2)?;
        } else {
            self.cache2 = self.cache1;
        }
        self.cache_sec = sec;
        Ok(())
    }

    fn fat1(&mut self, c: u32) -> Result<u16, Refuse> {
        self.load(c)?;
        let e = ((c * 2) % SECTOR as u32) as usize;
        Ok(u16::from_le_bytes([self.cache1[e], self.cache1[e + 1]]))
    }

    fn is_seen(&self, c: u32) -> bool {
        self.seen[(c / 8) as usize] & (1 << (c % 8)) != 0
    }

    fn mark(&mut self, c: u32) {
        self.seen[(c / 8) as usize] |= 1 << (c % 8);
    }

    /// Walk the chain starting at `start`, marking clusters. `chain` (when
    /// given) receives the clusters, up to its length. Returns the length.
    fn walk(&mut self, start: u16, path: &mut [u16], path_len_out: &mut usize, collect_dirs: bool) -> Result<u32, Refuse> {
        let mut c = start;
        let mut len = 0u32;
        *path_len_out = 0;
        loop {
            if c < 2 || c as u32 > self.maxc {
                return Err(Refuse::Range);
            }
            if self.is_seen(c as u32) {
                // Re-entering the chain being walked is a loop; meeting a
                // cluster of another chain is a cross-link. Telling them
                // apart needs the current chain: check the path collected
                // so far when it is kept, otherwise report crosslink.
                let mut lp = false;
                for i in 0..*path_len_out {
                    if path[i] == c {
                        lp = true;
                    }
                }
                return Err(if lp { Refuse::Loop } else { Refuse::Crosslink });
            }
            self.mark(c as u32);
            if *path_len_out < path.len() {
                path[*path_len_out] = c;
                *path_len_out += 1;
            } else if collect_dirs {
                return Err(Refuse::Bounds);
            }
            len += 1;
            let n = self.fat1(c as u32)?;
            if n >= 0xFFF8 {
                return Ok(len);
            }
            if n == 0xFFF7 {
                return Err(Refuse::BadCluster);
            }
            if n >= 0xFFF0 || n == 1 {
                return Err(Refuse::Range);
            }
            if n == 0 {
                return Err(Refuse::Range);
            }
            if len > self.maxc {
                return Err(Refuse::Loop);
            }
            c = n;
        }
    }
}

/// Read one directory: for the root, sectors root_sec..; for a subdirectory,
/// its cluster chain (already marked by the caller? no: marked here).
fn scan_all(g: Geo, seen: &mut [u8; BITMAP_BYTES]) -> Result<u32, Refuse> {
    if g.spc == 0 || g.fat_sz == 0 || g.fats == 0 {
        return Err(Refuse::Geometry);
    }
    if g.fats > 2 {
        return Err(Refuse::Geometry);
    }
    if g.first_data >= g.total_sec {
        return Err(Refuse::Geometry);
    }
    let nclus = (g.total_sec - g.first_data) / g.spc;
    if nclus < 1 || nclus + 1 >= MAX_IDS as u32 {
        return Err(Refuse::Geometry);
    }
    let maxc = nclus + 1;
    for b in seen.iter_mut() {
        *b = 0;
    }
    let mut s = Scan {
        g,
        maxc,
        seen,
        cache_sec: u32::MAX,
        cache1: [0; SECTOR],
        cache2: [0; SECTOR],
    };
    // queue of (start cluster, depth); root is handled first separately
    let mut queue: [(u16, u8); QUEUE_MAX] = [(0, 0); QUEUE_MAX];
    let mut qn = 0usize;
    let mut qi = 0usize;
    let mut files = 0u32;
    let mut root_done = false;
    let mut dir_chain: [u16; DIR_CHAIN_MAX as usize] = [0; DIR_CHAIN_MAX as usize];
    loop {
        let (is_root, start, depth) = if !root_done {
            root_done = true;
            (true, 0u16, 0u8)
        } else if qi < qn {
            let (c, d) = queue[qi];
            qi += 1;
            (false, c, d)
        } else {
            break;
        };
        if depth > DEPTH_MAX {
            return Err(Refuse::Depth);
        }
        let mut dn = 0usize;
        if !is_root {
            s.walk(start, &mut dir_chain, &mut dn, true)?;
        }
        let parts = if is_root { 1 } else { dn };
        let mut end = false;
        for di in 0..parts {
            let (base, nsec) = if is_root {
                (g.root_sec, g.root_secs)
            } else {
                (g.first_data + (dir_chain[di] as u32 - 2) * g.spc, g.spc)
            };
            for so in 0..nsec {
                let mut buf = [0u8; SECTOR];
                rd(base + so, &mut buf)?;
                for i in 0..(SECTOR / 32) {
                    let e = &buf[i * 32..i * 32 + 32];
                    if e[0] == 0 {
                        end = true;
                        break;
                    }
                    if e[0] == 0xE5 {
                        continue;
                    }
                    let attr = e[11];
                    if attr == 0x0F || attr & 0x08 != 0 {
                        continue;
                    }
                    if &e[0..11] == b".          " || &e[0..11] == b"..         " {
                        continue;
                    }
                    let cl = u16::from_le_bytes([e[26], e[27]]);
                    let size = u32::from_le_bytes([e[28], e[29], e[30], e[31]]);
                    if attr & 0x10 != 0 {
                        if cl < 2 {
                            return Err(Refuse::Range);
                        }
                        if qn >= QUEUE_MAX {
                            return Err(Refuse::Bounds);
                        }
                        queue[qn] = (cl, depth + 1);
                        qn += 1;
                        continue;
                    }
                    files += 1;
                    if size == 0 && cl == 0 {
                        continue;
                    }
                    if cl < 2 {
                        return Err(Refuse::Range);
                    }
                    let mut path = [0u16; 256];
                    let mut plen = 0usize;
                    let len = s.walk(cl, &mut path, &mut plen, false)?;
                    let cb = 512 * g.spc;
                    let want = if size == 0 { 1 } else { (size + cb - 1) / cb };
                    if len != want {
                        // A chain longer than the path buffer cannot be
                        // checked for loops by path; the seen bitmap still
                        // catches a loop or cross-link.
                        return Err(Refuse::Length);
                    }
                    let _ = plen;
                }
                if end {
                    break;
                }
            }
            if end {
                break;
            }
        }
    }
    Ok(files)
}

/// Negative control (`orphan-reclaim-neg-free-reachable`): also free the
/// first reached cluster, which a file or directory owns. The host check
/// must catch it.
const NEG_FREE_REACHABLE: bool = cfg!(feature = "orphan-reclaim-neg-free-reachable");

fn set_entry(g: Geo, copy: u32, c: u32, v: u16) -> Result<(), Refuse> {
    let off = c * 2;
    let lba = g.reserved + copy * g.fat_sz + off / SECTOR as u32;
    let e = (off % SECTOR as u32) as usize;
    let mut buf = [0u8; SECTOR];
    rd(lba, &mut buf)?;
    let b = v.to_le_bytes();
    buf[e] = b[0];
    buf[e + 1] = b[1];
    if !virtio::write_sector(lba as u64, &buf) {
        return Err(Refuse::Io);
    }
    Ok(())
}

#[cfg(test)]
fn get_entry(g: Geo, copy: u32, c: u32) -> Result<u16, Refuse> {
    let off = c * 2;
    let lba = g.reserved + copy * g.fat_sz + off / SECTOR as u32;
    let e = (off % SECTOR as u32) as usize;
    let mut buf = [0u8; SECTOR];
    rd(lba, &mut buf)?;
    Ok(u16::from_le_bytes([buf[e], buf[e + 1]]))
}

/// Run the pass. Never writes when it refuses.
pub fn reclaim(g: Geo) -> Report {
    let t0 = timer::cntpct();
    let mut rep = Report::default();
    let mut seen = SEEN.lock();
    if let Err(r) = scan_all(g, &mut seen) {
        rep.refused = Some(r);
        rep.ticks = timer::cntpct().wrapping_sub(t0);
        return rep;
    }
    let nclus = (g.total_sec - g.first_data) / g.spc;
    let maxc = nclus + 1;
    // Plan + apply, one FAT sector pair at a time (bounded: two sector
    // buffers). Pass 1 counts orphans and FAT2 differences and catches read
    // errors before any write. Pass 2 writes only if pass 1 found work.
    let mut orphans = 0u32;
    let mut diffs = 0u32;
    let two = g.fats >= 2;
    let nsec = (maxc * 2) / SECTOR as u32 + 1;
    let mut pass = 0;
    let mut freed = 0u32;
    let mut fixed = 0u32;
    while pass < 2 {
        let mut sec = 0u32;
        while sec < nsec {
            let mut s1 = [0u8; SECTOR];
            let mut s2 = [0u8; SECTOR];
            let mut o1;
            let mut o2;
            let r = (|| -> Result<(), Refuse> {
                rd(g.reserved + sec, &mut s1)?;
                if two {
                    rd(g.reserved + g.fat_sz + sec, &mut s2)?;
                } else {
                    s2 = s1;
                }
                Ok(())
            })();
            if let Err(r) = r {
                rep.refused = Some(r);
                rep.freed = if pass == 1 { freed } else { 0 };
                rep.mirror_fixed = fixed;
                rep.ticks = timer::cntpct().wrapping_sub(t0);
                return rep;
            }
            o1 = s1;
            o2 = s2;
            for k in 0..(SECTOR / 2) {
                let c = sec * (SECTOR as u32 / 2) + k as u32;
                if c < 2 || c > maxc {
                    continue;
                }
                let a = u16::from_le_bytes([s1[k * 2], s1[k * 2 + 1]]);
                let b = u16::from_le_bytes([s2[k * 2], s2[k * 2 + 1]]);
                let reached = seen[(c / 8) as usize] & (1 << (c % 8)) != 0;
                let orphan = !reached && (a != 0 || b != 0);
                if pass == 0 {
                    if orphan {
                        orphans += 1;
                    }
                    if a != b {
                        diffs += 1;
                    }
                    continue;
                }
                if orphan {
                    o1[k * 2] = 0;
                    o1[k * 2 + 1] = 0;
                    o2[k * 2] = 0;
                    o2[k * 2 + 1] = 0;
                    freed += 1;
                } else if a != b {
                    // FAT2 lags FAT1: complete it with the FAT1 value.
                    o2[k * 2] = s1[k * 2];
                    o2[k * 2 + 1] = s1[k * 2 + 1];
                    fixed += 1;
                }
            }
            if pass == 1 {
                // FAT1 first (orphan -> 0), then FAT2.
                if o1 != s1 && !virtio::write_sector((g.reserved + sec) as u64, &o1) {
                    rep.refused = Some(Refuse::Io);
                }
                if rep.refused.is_none() && two && o2 != s2 && !virtio::write_sector((g.reserved + g.fat_sz + sec) as u64, &o2) {
                    rep.refused = Some(Refuse::Io);
                }
                if rep.refused.is_some() {
                    rep.freed = freed;
                    rep.mirror_fixed = fixed;
                    rep.ticks = timer::cntpct().wrapping_sub(t0);
                    return rep;
                }
                // ADR-120 test cue: stop after the first FAT sector pair the
                // repair wrote, print a marker and spin until the host kills
                // QEMU. Default build unchanged.
                #[cfg(feature = "orphan-reclaim-cut-cue")]
                if (o1 != s1 || o2 != s2) && !REPAIR_CUT_DONE.swap(true, Ordering::SeqCst) {
                    crate::uart::write_str_raw("fatcut: reclaim-first-sector-written\n");
                    loop {
                        core::hint::spin_loop();
                    }
                }
            }
            sec += 1;
        }
        if pass == 0 {
            rep.orphans = orphans;
            if orphans == 0 && diffs == 0 && !NEG_FREE_REACHABLE {
                rep.ticks = timer::cntpct().wrapping_sub(t0);
                return rep;
            }
        }
        pass += 1;
    }
    if NEG_FREE_REACHABLE {
        // Negative control: free the first reached cluster in both copies.
        let mut c = 2u32;
        while c <= maxc {
            if seen[(c / 8) as usize] & (1 << (c % 8)) != 0 {
                let _ = set_entry(g, 0, c, 0);
                if two {
                    let _ = set_entry(g, 1, c, 0);
                }
                break;
            }
            c += 1;
        }
    }
    rep.freed = freed;
    rep.mirror_fixed = fixed;
    rep.ticks = timer::cntpct().wrapping_sub(t0);
    rep
}

static DONE: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "orphan-reclaim-cut-cue")]
static REPAIR_CUT_DONE: AtomicBool = AtomicBool::new(false);

/// Called from `fat::init` after a successful mount.
pub fn reclaim_at_mount(g: Geo) {
    DONE.store(true, Ordering::SeqCst);
    let rep = reclaim(g);
    let mut w = uart::raw();
    match rep.refused {
        Some(r) => {
            let _ = writeln!(w, "fat: orphan-reclaim refused reason={} freed=0", r.name());
        }
        None => {
            let _ = writeln!(
                w,
                "fat: orphan-reclaim ok orphans={} freed={} mirror_fixed={} ticks={}",
                rep.orphans, rep.freed, rep.mirror_fixed, rep.ticks
            );
        }
    }
}

#[allow(dead_code)]
pub fn ran() -> bool {
    DONE.load(Ordering::SeqCst)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fat;
    use crate::virtio;
    use crate::virtio::fault;

    fn geo() -> Geo {
        fat::test_geo().expect("FAT16 mounted")
    }

    fn raw_entry(g: Geo, copy: u32, c: u32) -> u16 {
        get_entry(g, copy, c).unwrap()
    }

    fn put_entry(g: Geo, c: u32, v: u16, copies: &[u32]) {
        for &cp in copies {
            set_entry(g, cp, c, v).unwrap();
        }
    }

    fn free_count(g: Geo) -> u32 {
        let maxc = (g.total_sec - g.first_data) / g.spc + 1;
        (2..=maxc).filter(|&c| raw_entry(g, 0, c) == 0).count() as u32
    }

    fn mirror_diffs(g: Geo) -> u32 {
        let maxc = (g.total_sec - g.first_data) / g.spc + 1;
        (0..=maxc).filter(|&c| raw_entry(g, 0, c) != raw_entry(g, 1, c)).count() as u32
    }

    /// FNV-style checksum of both FATs, the root directory and all data
    /// clusters (whole volume after the boot sector), bounded memory.
    fn volume_sum(g: Geo) -> u64 {
        let mut h = 0xcbf2_9ce4_8422_2325u64;
        let mut buf = [0u8; SECTOR];
        for lba in 0..g.total_sec {
            assert!(virtio::read_sector(lba as u64, &mut buf));
            for &b in buf.iter() {
                h ^= b as u64;
                h = h.wrapping_mul(0x0000_0100_0000_01b3);
            }
        }
        h
    }

    /// Find `n` free clusters.
    fn free_clusters(g: Geo, n: usize) -> alloc::vec::Vec<u32> {
        let maxc = (g.total_sec - g.first_data) / g.spc + 1;
        let mut out = alloc::vec::Vec::new();
        for c in (2..=maxc).rev() {
            if raw_entry(g, 0, c) == 0 && raw_entry(g, 1, c) == 0 {
                out.push(c);
                if out.len() == n {
                    break;
                }
            }
        }
        assert_eq!(out.len(), n);
        out
    }

    fn dirent_slot(g: Geo, name8: &[u8; 8]) -> (u32, usize) {
        let mut buf = [0u8; SECTOR];
        for s in 0..g.root_secs {
            assert!(virtio::read_sector((g.root_sec + s) as u64, &mut buf));
            for i in 0..16 {
                if &buf[i * 32..i * 32 + 8] == name8 {
                    return (g.root_sec + s, i * 32);
                }
            }
        }
        panic!("dirent not found");
    }

    fn dirent_cluster(g: Geo, name8: &[u8; 8]) -> u16 {
        let (lba, off) = dirent_slot(g, name8);
        let mut buf = [0u8; SECTOR];
        assert!(virtio::read_sector(lba as u64, &mut buf));
        u16::from_le_bytes([buf[off + 26], buf[off + 27]])
    }

    fn set_dirent_cluster(g: Geo, name8: &[u8; 8], c: u16) {
        let (lba, off) = dirent_slot(g, name8);
        let mut buf = [0u8; SECTOR];
        assert!(virtio::read_sector(lba as u64, &mut buf));
        let b = c.to_le_bytes();
        buf[off + 26] = b[0];
        buf[off + 27] = b[1];
        assert!(virtio::write_sector(lba as u64, &buf));
    }

    #[test_case]
    fn adr120_clean_volume_frees_nothing_and_writes_nothing() {
        let g = geo();
        let before = volume_sum(g);
        let free0 = free_count(g);
        let rep = reclaim(g);
        let after = volume_sum(g);
        assert!(rep.refused.is_none(), "clean volume must not refuse: {:?}", rep.refused);
        assert_eq!(rep.orphans, 0);
        assert_eq!(rep.freed, 0);
        assert_eq!(rep.mirror_fixed, 0);
        assert!(before == after, "clean volume must not be written");
        assert_eq!(free_count(g), free0);
        crate::println!("fatorphan: clean orphans=0 freed=0 mirror_fixed=0 unchanged=1 ticks={}", rep.ticks);
    }

    #[test_case]
    fn adr120_orphan_chain_is_freed() {
        let g = geo();
        fault::undo_begin();
        let free0 = free_count(g);
        let f = free_clusters(g, 3);
        // chain f0 -> f1 -> EOC, plus single f2
        put_entry(g, f[0], f[1] as u16, &[0, 1]);
        put_entry(g, f[1], 0xFFFF, &[0, 1]);
        put_entry(g, f[2], 0xFFFF, &[0, 1]);
        assert_eq!(free_count(g), free0 - 3);
        let rep = reclaim(g);
        let free1 = free_count(g);
        let left = f.iter().filter(|&&c| raw_entry(g, 0, c) != 0 || raw_entry(g, 1, c) != 0).count();
        let md = mirror_diffs(g);
        // second run: nothing to do
        let rep2 = reclaim(g);
        assert!(fault::undo_restore());
        assert!(rep.refused.is_none());
        assert_eq!(rep.orphans, 3);
        assert_eq!(rep.freed, 3);
        assert_eq!(left, 0);
        assert_eq!(free1, free0);
        assert_eq!(md, 0);
        assert_eq!(rep2.freed, 0);
        crate::println!("fatorphan: orphan-chain orphans={} freed={} left=0 free_before={} free_after={} rerun_freed={} mirror_diffs={}", rep.orphans, rep.freed, free0, free1, rep2.freed, md);
    }

    #[test_case]
    fn adr120_orphan_in_one_fat_copy_only_is_freed_in_both() {
        let g = geo();
        fault::undo_begin();
        let free0 = free_count(g);
        let f = free_clusters(g, 2);
        // interrupted allocation: FAT1 has EOC, FAT2 still free
        put_entry(g, f[0], 0xFFFF, &[0]);
        // interrupted free: FAT1 already 0, FAT2 still EOC
        put_entry(g, f[1], 0xFFFF, &[1]);
        let rep = reclaim(g);
        let cleared = f.iter().all(|&c| raw_entry(g, 0, c) == 0 && raw_entry(g, 1, c) == 0);
        let md = mirror_diffs(g);
        let free1 = free_count(g);
        assert!(fault::undo_restore());
        assert!(rep.refused.is_none(), "{:?}", rep.refused);
        assert_eq!(rep.orphans, 2);
        assert_eq!(rep.freed, 2);
        assert!(cleared);
        assert_eq!(md, 0);
        assert_eq!(free1, free0);
        crate::println!("fatorphan: one-copy orphans={} freed={} both_clear=1 mirror_diffs={} free_restored={}", rep.orphans, rep.freed, md, (free1 == free0) as u8);
    }

    fn unchanged_refusal(g: Geo, want: Refuse, label: &str) {
        let before = volume_sum(g);
        let rep = reclaim(g);
        let after = volume_sum(g);
        let same = before == after;
        assert!(fault::undo_restore());
        assert_eq!(rep.refused, Some(want), "{}: refused {:?}", label, rep.refused);
        assert_eq!(rep.freed, 0);
        assert!(same, "{}: refusal must write nothing", label);
    }

    #[test_case]
    fn adr120_crosslink_refuses_and_frees_nothing() {
        let g = geo();
        fault::undo_begin();
        let f = free_clusters(g, 1);
        // orphan present too: it must stay, because the volume is inconsistent
        put_entry(g, f[0], 0xFFFF, &[0, 1]);
        // cross-link: HELLO's dirent (starts at cluster 3) now starts at
        // cluster 2, which PROBE (an earlier dirent) already owns.
        let hello = dirent_cluster(g, b"HELLO   ");
        assert_eq!(hello, 3);
        set_dirent_cluster(g, b"HELLO   ", 2);
        unchanged_refusal(g, Refuse::Crosslink, "crosslink");
        crate::println!("fatorphan: crosslink refused freed=0 unchanged=1");
    }

    #[test_case]
    fn adr120_loop_refuses_and_frees_nothing() {
        let g = geo();
        fault::undo_begin();
        let f = free_clusters(g, 1);
        put_entry(g, f[0], 0xFFFF, &[0, 1]);
        let p = 2u32;
        put_entry(g, p, p as u16, &[0, 1]);
        unchanged_refusal(g, Refuse::Loop, "loop");
        crate::println!("fatorphan: loop refused freed=0 unchanged=1");
    }

    #[test_case]
    fn adr120_read_error_refuses_and_frees_nothing() {
        let g = geo();
        fault::undo_begin();
        let f = free_clusters(g, 2);
        put_entry(g, f[0], 0xFFFF, &[0, 1]);
        put_entry(g, f[1], 0xFFFF, &[0, 1]);
        let before = volume_sum(g);
        fault::reset_read_counters();
        fault::fail_reads_from(0);
        let rep = reclaim(g);
        fault::clear();
        let after = volume_sum(g);
        let same = before == after;
        let still = raw_entry(g, 0, f[0]) == 0xFFFF && raw_entry(g, 0, f[1]) == 0xFFFF;
        assert!(fault::undo_restore());
        assert_eq!(rep.refused, Some(Refuse::Io));
        assert_eq!(rep.freed, 0);
        assert!(same);
        assert!(still);
        crate::println!("fatorphan: read-error refused freed=0 unchanged=1 orphans_kept=1");
    }
}
