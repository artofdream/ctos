//! Step 4b follow-up (ADR-124, ADR-125, ADR-126): freestanding AArch64 EL0 tiny LM app (FAT /lmapp).
//!
//! Runs vendored engine-core (simd-neon) in EL0 user space against a
//! kernel-mapped read-only GGUF model at LM_MODEL_VA (0x800f_8000, up to
//! 512 KiB, EL0-RO + NX), with model_len passed in x0 on ERET.
//!
//! Serial output:
//!   - libctos: lm-hi
//!   - lm: text=<decoded generated tokens> (ADR-125: engine-core Tokenizer
//!     built from the model's own GGUF tokenizer.ggml.tokens, skip_special)
//!   - lm: ok t=<t0>,<t1>,<t2>,<t3>,<t4>,<t5> l=0x<8hex> b=<budget> (<= 64 B)
//! or lm: fail reason=<token> on any error.

#![no_std]
#![no_main]

extern crate alloc;

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use core::alloc::{GlobalAlloc, Layout};
use core::arch::global_asm;
use core::cell::UnsafeCell;
use core::panic::PanicInfo;
use core::ptr;

use engine_core::{argmax_logit, GgufFile, KernelBackend, LlamaModel, SingleThreadRunner, Tokenizer};
use libctos::{exit, uart_write, yield_now};

global_asm!(include_str!("../../../libctos/src/crt0.S"));

/// Read-only GGUF model VA mapped by the kernel (ADR-124 lm-model slot).
const LM_MODEL_VA: usize = 0x800f_8000; // ADR-127: was 0x800f_0000
/// Bounded read-only model cap matching kernel vfs::FAT_RO_MODEL_MAX (512 KiB).
const LM_MODEL_MAX: usize = 512 * 1024;
/// Synthetic fixture prompt: [<bos>, "ctos", " rust", " infer"].
const PROMPT: [u32; 4] = [1, 3, 4, 5];
/// Trained-model text prompt (ADR-126), encoded via the model's GGUF tokenizer
/// when the model's declared context exceeds FIXTURE_CTX_LIMIT.
const TEXT_PROMPT: &str = "Once upon a time";
/// Existing synthetic fixtures use context_length == 64; models with a larger
/// declared context (e.g. stories260K at 2048) are capped to BOUNDED_CTX so
/// existing fixture budgets stay unchanged.
const FIXTURE_CTX_LIMIT: usize = 64;
const BOUNDED_CTX: usize = 32;
const GEN_STEPS: usize = 6;
/// Max model memory budget accepted by this EL0 app (matches kernel Step 4b cap).
const MAX_LM_BUDGET: usize = 512 * 1024;
/// Length of the ADR-125 decoded-text line prefix `lm: text=`.
const TEXT_PREFIX_LEN: usize = 9;

// Minimal single-threaded coalescing free-list allocator in EL0 .bss (576 KiB,
// ADR-126: fits inside the 608 KiB lm-rw region below the 32 KiB EL0 stack).
const HEAP_SIZE: usize = 576 * 1024;

#[repr(align(16))]
struct HeapStorage {
    buf: UnsafeCell<[u8; HEAP_SIZE]>,
}

unsafe impl Sync for HeapStorage {}

static HEAP_STORAGE: HeapStorage = HeapStorage {
    buf: UnsafeCell::new([0u8; HEAP_SIZE]),
};

#[repr(C)]
struct FreeNode {
    size: usize,
    next: *mut FreeNode,
}

struct El0Alloc {
    head: UnsafeCell<*mut FreeNode>,
    initialized: UnsafeCell<bool>,
}

unsafe impl Sync for El0Alloc {}

impl El0Alloc {
    const fn new() -> Self {
        Self {
            head: UnsafeCell::new(ptr::null_mut()),
            initialized: UnsafeCell::new(false),
        }
    }

    unsafe fn init_if_needed(&self) {
        if !*self.initialized.get() {
            let base = (*HEAP_STORAGE.buf.get()).as_mut_ptr() as *mut FreeNode;
            (*base).size = HEAP_SIZE;
            (*base).next = ptr::null_mut();
            *self.head.get() = base;
            *self.initialized.get() = true;
        }
    }
}

const MIN_BLOCK: usize = core::mem::size_of::<FreeNode>();

#[inline]
fn align_up(addr: usize, align: usize) -> usize {
    (addr + align - 1) & !(align - 1)
}

unsafe impl GlobalAlloc for El0Alloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        self.init_if_needed();
        let align = layout.align().max(core::mem::align_of::<FreeNode>());
        let req_size = align_up(layout.size().max(1), MIN_BLOCK);

        let mut prev: *mut FreeNode = ptr::null_mut();
        let mut cur = *self.head.get();
        while !cur.is_null() {
            let blk_start = cur as usize;
            let blk_size = (*cur).size;
            let blk_end = blk_start + blk_size;

            let mut aligned = align_up(blk_start, align);
            if aligned != blk_start && aligned - blk_start < MIN_BLOCK {
                aligned = align_up(blk_start + MIN_BLOCK, align);
            }
            let alloc_end = match aligned.checked_add(req_size) {
                Some(e) => e,
                None => return ptr::null_mut(),
            };
            if alloc_end <= blk_end {
                let next = (*cur).next;
                let suffix_size = blk_end - alloc_end;
                let suffix_node = if suffix_size >= MIN_BLOCK {
                    let s = alloc_end as *mut FreeNode;
                    (*s).size = suffix_size;
                    (*s).next = next;
                    s
                } else {
                    next
                };

                if aligned > blk_start {
                    (*cur).size = aligned - blk_start;
                    (*cur).next = suffix_node;
                } else if prev.is_null() {
                    *self.head.get() = suffix_node;
                } else {
                    (*prev).next = suffix_node;
                }
                return aligned as *mut u8;
            }
            prev = cur;
            cur = (*cur).next;
        }
        ptr::null_mut()
    }

    unsafe fn dealloc(&self, ptr_in: *mut u8, layout: Layout) {
        if ptr_in.is_null() {
            return;
        }
        let size = align_up(layout.size().max(1), MIN_BLOCK);
        let addr = ptr_in as usize;
        let node = addr as *mut FreeNode;
        (*node).size = size;

        let mut prev: *mut FreeNode = ptr::null_mut();
        let mut cur = *self.head.get();
        while !cur.is_null() && (cur as usize) < addr {
            prev = cur;
            cur = (*cur).next;
        }

        if !cur.is_null() && addr + size == cur as usize {
            (*node).size += (*cur).size;
            (*node).next = (*cur).next;
        } else {
            (*node).next = cur;
        }

        if !prev.is_null() {
            if (prev as usize) + (*prev).size == addr {
                (*prev).size += (*node).size;
                (*prev).next = (*node).next;
            } else {
                (*prev).next = node;
            }
        } else {
            *self.head.get() = node;
        }
    }
}

#[global_allocator]
static ALLOCATOR: El0Alloc = El0Alloc::new();

struct LineBuf {
    buf: [u8; 64],
    len: usize,
}

impl LineBuf {
    const fn new() -> Self {
        Self { buf: [0; 64], len: 0 }
    }

    fn push_bytes(&mut self, s: &[u8]) {
        for &b in s {
            if self.len < self.buf.len() {
                self.buf[self.len] = b;
                self.len += 1;
            }
        }
    }

    fn push_u32(&mut self, mut v: u32) {
        let mut tmp = [0u8; 10];
        let mut i = 0;
        if v == 0 {
            self.push_bytes(b"0");
            return;
        }
        while v > 0 {
            tmp[i] = b'0' + (v % 10) as u8;
            v /= 10;
            i += 1;
        }
        while i > 0 {
            i -= 1;
            self.push_bytes(&[tmp[i]]);
        }
    }

    fn push_hex32(&mut self, v: u32) {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        self.push_bytes(b"0x");
        for shift in (0..8).rev() {
            let nib = ((v >> (shift * 4)) & 0xf) as usize;
            self.push_bytes(&[HEX[nib]]);
        }
    }

    fn as_slice(&self) -> &[u8] {
        &self.buf[..self.len]
    }
}

fn fail(msg: &[u8], code: u64) -> u64 {
    let _ = uart_write(msg);
    code
}

/// ADR-126: encode TEXT_PROMPT with a short-lived Tokenizer built from the
/// mapped GGUF so the temporary tokenizer is dropped before new_session() and
/// main()'s stack frame stays small.
#[inline(never)]
fn load_model(gguf: &GgufFile<'_>) -> Option<Box<LlamaModel>> {
    LlamaModel::from_gguf(gguf).ok().map(Box::new)
}

#[inline(never)]
fn encode_text_prompt(gguf: &GgufFile<'_>) -> Option<Vec<u32>> {
    let tokenizer = Tokenizer::from_gguf(gguf).ok()?;
    let ids = tokenizer.encode(TEXT_PROMPT, true).ok()?;
    if ids.is_empty() || ids.len() + GEN_STEPS > BOUNDED_CTX {
        return None;
    }
    Some(ids)
}

#[inline(never)]
fn decode_generated(gguf: &GgufFile<'_>, tokens: &[u32]) -> Result<String, u64> {
    let Ok(tokenizer) = Tokenizer::from_gguf(gguf) else {
        return Err(12);
    };
    let Ok(text) = tokenizer.decode(tokens, true) else {
        return Err(13);
    };
    Ok(text)
}

#[no_mangle]
pub extern "C" fn main(model_len: u64) -> u64 {
    let _ = uart_write(b"libctos: lm-hi
");
    yield_now();

    let len = model_len as usize;
    if len == 0 || len > LM_MODEL_MAX {
        return fail(b"lm: fail reason=bad_len
", 1);
    }
    if !KernelBackend::simd_available() {
        return fail(b"lm: fail reason=no_simd
", 2);
    }

    let model_bytes = unsafe { core::slice::from_raw_parts(LM_MODEL_VA as *const u8, len) };
    let Ok(gguf) = GgufFile::from_bytes(model_bytes) else {
        return fail(b"lm: fail reason=gguf
", 3);
    };
    let Some(model) = load_model(&gguf) else {
        return fail(b"lm: fail reason=model
", 4);
    };
    let bounded = model.config.context_length > FIXTURE_CTX_LIMIT;
    let max_seq_len = if bounded { Some(BOUNDED_CTX) } else { None };
    let Ok(budget) = model.memory_budget(max_seq_len) else {
        return fail(b"lm: fail reason=budget
", 5);
    };
    if budget.total_bytes > MAX_LM_BUDGET {
        return fail(b"lm: fail reason=over_budget
", 6);
    }
    let encoded_prompt = if bounded {
        let Some(ids) = encode_text_prompt(&gguf) else {
            return fail(b"lm: fail reason=prompt
", 15);
        };
        Some(ids)
    } else {
        None
    };
    let prompt: &[u32] = match encoded_prompt.as_deref() {
        Some(ids) => ids,
        None => &PROMPT,
    };
    let Ok(mut session) = model.new_session(max_seq_len) else {
        return fail(b"lm: fail reason=session
", 7);
    };
    let runner = SingleThreadRunner::new(KernelBackend::Simd);
    let Ok(out) = model.generate_greedy_with(&mut session, prompt, GEN_STEPS, false, true, &runner)
    else {
        return fail(b"lm: fail reason=generate
", 8);
    };
    if out.generated_tokens.len() != GEN_STEPS || out.step_logits.is_empty() {
        return fail(b"lm: fail reason=steps
", 9);
    }
    let Ok(top_tok) = argmax_logit(&out.step_logits[0]) else {
        return fail(b"lm: fail reason=argmax
", 10);
    };
    if top_tok != out.generated_tokens[0] {
        return fail(b"lm: fail reason=top_tok
", 11);
    }
    let first_logit_bits = out.step_logits[0][top_tok as usize].to_bits();

    // ADR-125: decode the generated tokens to text in EL0 with the model's own
    // GGUF vocabulary (tokenizer.ggml.tokens), skipping <bos>/<eos>.
    let text = match decode_generated(&gguf, &out.generated_tokens) {
        Ok(t) => t,
        Err(12) => return fail(b"lm: fail reason=tokenizer
", 12),
        Err(_) => return fail(b"lm: fail reason=decode
", 13),
    };
    let mut tline = LineBuf::new();
    tline.push_bytes(b"lm: text=");
    if TEXT_PREFIX_LEN + text.len() + 1 > tline.buf.len() {
        return fail(b"lm: fail reason=text_len
", 14);
    }
    tline.push_bytes(text.as_bytes());
    tline.push_bytes(b"
");
    let _ = uart_write(tline.as_slice());

    let mut line = LineBuf::new();
    line.push_bytes(b"lm: ok t=");
    for i in 0..GEN_STEPS {
        if i > 0 {
            line.push_bytes(b",");
        }
        line.push_u32(out.generated_tokens[i]);
    }
    line.push_bytes(b" l=");
    line.push_hex32(first_logit_bits);
    line.push_bytes(b" b=");
    line.push_u32(budget.total_bytes as u32);
    line.push_bytes(b"
");
    let _ = uart_write(line.as_slice());
    0
}

#[panic_handler]
fn panic(_: &PanicInfo) -> ! {
    let _ = uart_write(b"lm: fail reason=panic
");
    exit(99)
}
