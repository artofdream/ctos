//! ADR-121 sample store logic shared by /telapp and its host tests.
//!
//! Samples are appended to the scratch file /telstg as 16-byte records in
//! arrival order. A presence bitmap indexed by seq decides duplicates, so a
//! new sample never rescans the file. The output is produced in seq order by
//! reading the log once per bucket of BUCKET consecutive seqs and placing
//! the records into a small table on the stack.
//! Pure logic only: no syscalls here.

pub(crate) const SEQ_MAX: usize = 999;
/// Store record: seq u16 LE, id_len, id[8], value i32 LE, one pad byte.
pub(crate) const REC: usize = 16;
/// Presence bitmap: one bit per seq, index seq (bit 0 unused).
pub(crate) const BITS: usize = (SEQ_MAX + 1 + 7) / 8;
/// Consecutive seqs collected per output pass.
pub(crate) const BUCKET: usize = 144;

pub(crate) fn seen(bits: &[u8; BITS], seq: usize) -> bool {
    bits[seq >> 3] & (1 << (seq & 7)) != 0
}

pub(crate) fn mark(bits: &mut [u8; BITS], seq: usize) {
    bits[seq >> 3] |= 1 << (seq & 7);
}

pub(crate) fn rec_seq(r: &[u8]) -> usize {
    u16::from_le_bytes([r[0], r[1]]) as usize
}

pub(crate) fn encode(seq: usize, id: &[u8], v: i32) -> [u8; REC] {
    let mut rec = [0u8; REC];
    rec[0..2].copy_from_slice(&(seq as u16).to_le_bytes());
    rec[2] = id.len() as u8;
    rec[3..3 + id.len()].copy_from_slice(id);
    rec[11..15].copy_from_slice(&v.to_le_bytes());
    rec
}

/// Place one log record into the bucket table if its seq is in
/// lo..lo+BUCKET. Slot seq 0 marks an empty slot (valid seqs start at 1).
pub(crate) fn place(table: &mut [u8; BUCKET * REC], lo: usize, r: &[u8]) {
    let seq = rec_seq(r);
    if seq >= lo && seq < lo + BUCKET && seq <= SEQ_MAX {
        let o = (seq - lo) * REC;
        table[o..o + REC].copy_from_slice(&r[..REC]);
    }
}
