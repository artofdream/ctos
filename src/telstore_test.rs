//! ADR-121 sample store: host tests for the /telapp store logic
//! (user/tel-libctos/src/store.rs), included as-is. A host model appends
//! 16-byte records in arrival order, decides duplicates with the presence
//! bitmap, and rebuilds the output bucket by bucket, as /telapp does. The
//! model's output is compared with the T1 oracle rules.

use alloc::vec::Vec;

type Rows = [(usize, [u8; 8], usize, i32); SEQ_MAX];
static mut ROWS: Rows = [(0, [0; 8], 0, 0); SEQ_MAX];

fn rows_ref() -> &'static mut Rows {
    unsafe { &mut *core::ptr::addr_of_mut!(ROWS) }
}


#[path = "../user/tel-libctos/src/store.rs"]
mod store;

use store::{encode, mark, place, rec_seq, seen, BITS, BUCKET, REC, SEQ_MAX};

struct Model {
    bits: [u8; BITS],
    log: [u8; SEQ_MAX * REC],
    len: usize,
    dup: u64,
}

impl Model {
    fn new() -> Self {
        Model { bits: [0; BITS], log: [0; SEQ_MAX * REC], len: 0, dup: 0 }
    }
    fn add(&mut self, seq: usize, id: &[u8], v: i32) {
        if seen(&self.bits, seq) {
            self.dup += 1;
            return;
        }
        self.log[self.len..self.len + REC].copy_from_slice(&encode(seq, id, v));
        self.len += REC;
        mark(&mut self.bits, seq);
    }
    /// Bucket-by-bucket output, reading the log in 512-byte chunks that may
    /// split records, like fs_read.
    fn output(&self, chunk: usize, rows: &mut [(usize, [u8; 8], usize, i32); SEQ_MAX]) -> (usize, u64, u64) {
        let mut nrows = 0usize;
        let mut lo = 1usize;
        while lo <= SEQ_MAX {
            let mut table = [0u8; BUCKET * REC];
            let mut pend = [0u8; REC];
            let mut pn = 0usize;
            let mut off = 0usize;
            while off < self.len {
                let end = (off + chunk).min(self.len);
                for &b in &self.log[off..end] {
                    pend[pn] = b;
                    pn += 1;
                    if pn == REC {
                        pn = 0;
                        place(&mut table, lo, &pend);
                    }
                }
                off = end;
            }
            assert_eq!(pn, 0);
            for k in 0..BUCKET {
                let seq = lo + k;
                if seq > SEQ_MAX {
                    break;
                }
                let r = &table[k * REC..k * REC + REC];
                if rec_seq(r) == seq {
                    let idl = (r[2] as usize).min(8);
                    let v = i32::from_le_bytes([r[11], r[12], r[13], r[14]]);
                    let mut id = [0u8; 8];
                    id[..idl].copy_from_slice(&r[3..3 + idl]);
                    rows[nrows] = (seq, id, idl, v);
                    nrows += 1;
                }
            }
            lo += BUCKET;
        }
        let ok = nrows as u64;
        let highest = if nrows == 0 { 0 } else { rows[nrows - 1].0 as u64 };
        let lost = if ok == 0 { 0 } else { highest - ok };
        (nrows, ok, lost)
    }
}

fn id8(s: usize) -> [u8; 8] {
    let mut id = [b'0'; 8];
    let mut v = s;
    let mut i = 8;
    while v > 0 {
        i -= 1;
        id[i] = b'0' + (v % 10) as u8;
        v /= 10;
    }
    id
}

fn seqs(rows: &[(usize, [u8; 8], usize, i32)], n: usize) -> Vec<usize> {
    rows[..n].iter().map(|r| r.0).collect()
}

#[test_case]
fn tel_store_in_order_and_out_of_order() {
    let mut m = alloc::boxed::Box::new(Model::new());
    for s in [5usize, 1, 3, 2, 4] {
        let id = [b'0' + s as u8];
        m.add(s, &id, s as i32);
    }
    let (nrows, ok, lost) = m.output(512, rows_ref());
    assert_eq!(seqs(rows_ref(), nrows), Vec::from([1, 2, 3, 4, 5]));
    assert_eq!((ok, lost, m.dup), (5, 0, 0));
}

#[test_case]
fn tel_store_duplicate_keeps_first() {
    let mut m = alloc::boxed::Box::new(Model::new());
    m.add(2, b"00000004", 7);
    m.add(2, b"44", 8);
    m.add(1, b"1", -0);
    m.add(2, b"9", 9);
    let (nrows, ok, _) = m.output(512, rows_ref());
    assert_eq!(ok, 2);
    assert_eq!(m.dup, 2);
    assert_eq!(rows_ref()[1], (2, *b"00000004", 8, 7));
}

#[test_case]
fn tel_store_gaps_and_missing_tail() {
    let mut m = alloc::boxed::Box::new(Model::new());
    for s in [3usize, 5, 6] {
        m.add(s, b"1", 1);
    }
    let (nrows, ok, lost) = m.output(512, rows_ref());
    assert_eq!(seqs(rows_ref(), nrows), Vec::from([3, 5, 6]));
    // lost = highest stored seq - ok; a missing tail is not counted.
    assert_eq!((ok, lost), (3, 3));
    let empty = alloc::boxed::Box::new(Model::new());
    assert_eq!(empty.output(512, rows_ref()).1, 0);
}

#[test_case]
fn tel_store_bucket_edges() {
    let mut m = alloc::boxed::Box::new(Model::new());
    let mut edges = Vec::from([1usize, SEQ_MAX]);
    let mut b = BUCKET;
    while b < SEQ_MAX {
        edges.push(b);
        edges.push(b + 1);
        b += BUCKET;
    }
    for &s in edges.iter().rev() {
        m.add(s, b"7", 7);
    }
    let (nrows, ok, _) = m.output(512, rows_ref());
    let mut want = edges.clone();
    want.sort();
    want.dedup();
    assert_eq!(seqs(rows_ref(), nrows), want);
    assert_eq!(ok as usize, want.len());
}

#[test_case]
fn tel_store_999_samples_all_orders() {
    // Reverse arrival order, odd chunk sizes that split records.
    let mut m = alloc::boxed::Box::new(Model::new());
    for s in (1..=SEQ_MAX).rev() {
        let id = id8(s);
        m.add(s, &id, -(s as i32));
        m.add(s, b"2", 2); // duplicate
    }
    for chunk in [512usize, 500, 16, 7, 1] {
        let (nrows, ok, lost) = m.output(chunk, rows_ref());
        assert_eq!(ok, 999);
        assert_eq!(lost, 0);
        assert_eq!(seqs(rows_ref(), nrows), (1..=SEQ_MAX).collect::<Vec<_>>());
        assert_eq!(&rows_ref()[998].1[..rows_ref()[998].2], b"00000999");
        assert_eq!(rows_ref()[0].3, -1);
    }
    assert_eq!(m.dup, 999);
    assert_eq!(m.len, 999 * REC);
}
