//! Step 4a & Step 4b bare-metal inference integration (ADR-122, ADR-123):
//! 1. Step 4a (ADR-122): vendored `engine-core` (`artofdream/rust-inference-engine@7f0a71e`)
//!    running deterministic GGUF v3 Q8_0 / Q4_0 tiny Llama fixtures + EL0 `/inferapp`
//!    integer digit inference inside the unchanged 3-page ADR-097 sandbox.
//! 2. Step 4b (ADR-123): hardware FP/NEON enabled (`CPACR_EL1.FPEN = 0b11`,
//!    `aarch64-ctos.json` `+neon`), eager FP/SIMD save/restore + EL0 scrubbing,
//!    1 MiB TTBR1 kernel heap (`HEAP_FRAMES = 256`), bounded 512 KiB read-only
//!    FAT16 model loader (`FAT_RO_MODEL_MAX`, leaving `FAT_FILE_MAX = 65_536`
//!    unchanged), and bounded EL0 inference CPU budget (`INFER_APP_MAX_CPU_TICKS = 2_000`).
//!    Loads full-size quantized GGUF fixtures > 64 KiB (`/modelq4` 111,520 B,
//!    `/modelq8` 164,256 B) from FAT16 and verifies `simd-neon` vs `scalar`
//!    and host parity with zero frame leaks.
//!
//! Coarse QEMU `virt` TCG timing only — not a benchmark and not a real-board claim.

use alloc::vec::Vec;
use core::fmt::Write;

use engine_core::{argmax_logit, GgufFile, KernelBackend, LlamaModel, SingleThreadRunner, Tokenizer};

use crate::exception;
use crate::fat;
use crate::loader;
use crate::paging;
use crate::timer;
use crate::uart;
use crate::vfs;

include!(concat!(env!("OUT_DIR"), "/infer_libctos_meta.rs"));
include!(concat!(env!("OUT_DIR"), "/lm_libctos_meta.rs"));

const _: () = assert!(INFERAPP_ELF_LEN > 64);
const _: () = assert!(INFERAPP_LOAD_VA == 0x8000_2000);
const _: () = assert!(LMAPP_ELF_LEN > 64);
const _: () = assert!(LMAPP_LOAD_VA == 0x8002_0000);

const SLOT_PATH: &str = "/inferapp";
const IN_PATH: &str = "/inferin";
const OUT_PATH: &str = "/inferout";
const SLOT_MAX: usize = 64 * 1024;

// Step 4b FAT16 read-only model paths (> 64 KiB each, loaded via fat::read_ro_model).
const MODEL_Q4_PATH: &str = "/modelq4";
#[cfg(test)]
const MODEL_Q8_PATH: &str = "/modelq8";
const MODEL_STORIES_PATH: &str = "/stories";

/// Deterministic GGUF v3 Q8_0 and Q4_0 tiny Llama fixtures (Step 4a).
const TINY_LM_Q8_0: &[u8] = include_bytes!("../tests/fixtures/step4a/tiny_lm_q8_0.gguf");
#[cfg(test)]
const TINY_LM_Q4_0: &[u8] = include_bytes!("../tests/fixtures/step4a/tiny_lm_q4_0.gguf");
const GOLDEN_INFEROUT: &[u8] = include_bytes!("../tests/fixtures/step4a/inferout");

/// Prompt: `[<bos>, "ctos", " rust", " infer"]`.
const PROMPT: [u32; 4] = [1, 3, 4, 5];
const GEN_STEPS: usize = 6;

/// Step 4a host reference outputs from `vendor/engine-core/tests/step4a_fixtures.rs`.
const HOST_TOKENS: [u32; 6] = [0, 9, 15, 10, 9, 15];
const HOST_Q8_LOGIT_BITS: u32 = 0x3fdb_a5f8; // 1.716002 (engine-core@80c2c0e; was 0x3fda_54d7 at 7f0a71e)
const HOST_Q8_BUDGET: usize = 16_032; // engine-core@b6038b2; was 15_904 at dac8273
#[cfg(test)]
const HOST_Q4_LOGIT_BITS: u32 = 0x3fb9_d512; // 1.451815 (engine-core@0e91c56; was 0x3fbc_1680 at 80c2c0e)
#[cfg(test)]
const HOST_Q4_BUDGET: usize = 12_192; // engine-core@b6038b2; was 12_064 at dac8273
const MAX_STEP4A_INFER_BUDGET: usize = 32 * 1024;

/// Step 4b host reference outputs from `vendor/engine-core/tests/step4b_fixtures.rs`
/// (full Step 3 quantized models: 111,520 B Q4_0 and 164,256 B Q8_0).
const HOST_4B_Q4_BYTES: usize = 111_520;
const HOST_4B_Q4_TOKENS: [u32; 6] = [224, 224, 221, 221, 221, 221];
const HOST_4B_Q4_LOGIT_BITS: u32 = 0x4039_375f; // 2.894005 (engine-core@0e91c56; was 0x403a_2154 at 80c2c0e)
const HOST_4B_Q4_BUDGET: usize = 143_520; // engine-core@b6038b2; was 143_264 at dac8273
#[cfg(test)]
const HOST_4B_Q8_BYTES: usize = 164_256;
#[cfg(test)]
const HOST_4B_Q8_TOKENS: [u32; 6] = [224, 224, 244, 237, 204, 231];
#[cfg(test)]
const HOST_4B_Q8_LOGIT_BITS: u32 = 0x4050_db45; // 3.263383 (engine-core@80c2c0e; was 0x4051_3364 at 7f0a71e)
#[cfg(test)]
const HOST_4B_Q8_BUDGET: usize = 196_256; // engine-core@b6038b2; was 196_000 at dac8273
const MAX_STEP4B_INFER_BUDGET: usize = 512 * 1024;

/// ADR-126 host reference outputs for trained stories260K Q4_0 (2D-normalized,
/// 277,024 B) at bounded ctx 32 on prompt "Once upon a time" ([1, 403, 407, 261, 378]).
const HOST_STORIES_BYTES: usize = 277_024;
const HOST_STORIES_TOKENS: [u32; 6] = [432, 383, 286, 261, 376, 298];
const HOST_STORIES_LOGIT_BITS: u32 = 0x418c_8ff6; // 17.570293 (host engine-core scalar & SIMD, engine-core@0e91c56; was 0x418b_ea36 at 80c2c0e)
const HOST_STORIES_BUDGET: usize = 309_568; // engine-core@b6038b2; was 309_312 at dac8273
const HOST_STORIES_TEXT: &[u8] = b", there was a little g";

/// Last UART line from `user/infer-libctos` on the golden input is
/// `infer: ok samples=10 matched=10 ticks=<n>\n` (40..=59 bytes).
const INFERAPP_UART_MIN: u64 = 38;
const INFERAPP_UART_MAX: u64 = 60;

#[derive(Clone, Copy, Debug)]
struct EngineRun {
    tokens: [u32; GEN_STEPS],
    first_logit_bits: u32,
    budget_bytes: usize,
    ticks: u64,
}

fn run_engine_core_with_backend(
    gguf_bytes: &[u8],
    backend: KernelBackend,
    max_budget: usize,
) -> Option<EngineRun> {
    let t0 = timer::cntpct();
    let gguf = GgufFile::from_bytes(gguf_bytes).ok()?;
    let model = LlamaModel::from_gguf(&gguf).ok()?;
    let budget = model.memory_budget(None).ok()?;
    if budget.total_bytes > max_budget {
        return None;
    }
    let mut session = model.new_session(None).ok()?;
    let runner = SingleThreadRunner::new(backend);
    let out = model
        .generate_greedy_with(&mut session, &PROMPT, GEN_STEPS, false, true, &runner)
        .ok()?;
    if out.generated_tokens.len() != GEN_STEPS || out.step_logits.is_empty() {
        return None;
    }
    let top_tok = argmax_logit(&out.step_logits[0]).ok()?;
    if top_tok != out.generated_tokens[0] {
        return None;
    }
    let first_logit_bits = out.step_logits[0][top_tok as usize].to_bits();
    let mut tokens = [0u32; GEN_STEPS];
    tokens.copy_from_slice(&out.generated_tokens);
    let dt = timer::cntpct().wrapping_sub(t0);
    Some(EngineRun {
        tokens,
        first_logit_bits,
        budget_bytes: budget.total_bytes,
        ticks: dt,
    })
}

fn run_engine_core_fixture(gguf_bytes: &[u8]) -> Option<EngineRun> {
    run_engine_core_with_backend(gguf_bytes, KernelBackend::Scalar, MAX_STEP4A_INFER_BUDGET)
}

fn logit_close(actual_bits: u32, expected_bits: u32) -> bool {
    let a = f32::from_bits(actual_bits);
    let b = f32::from_bits(expected_bits);
    (a - b).abs() <= 1e-5
}

fn inferapp_elf() -> Option<Vec<u8>> {
    fat::read_file(SLOT_PATH, SLOT_MAX)
}

/// Hello-kernel serial proof for Step 4a (ADR-122) and Step 4b (ADR-123).
#[allow(dead_code)]
pub fn observe_probe() -> bool {
    let ok_ec = observe_engine_core_probe();
    let ok_app = observe_app_probe();
    let ok_4b = observe_step4b_probe();
    let ok_lm = observe_el0_lm_probe();
    let ok_stories = observe_el0_lm_stories_probe();
    ok_ec && ok_app && ok_4b && ok_lm && ok_stories
}

#[allow(dead_code)]
fn observe_engine_core_probe() -> bool {
    let mut w = uart::raw();
    let Some(res) = run_engine_core_fixture(TINY_LM_Q8_0) else {
        let _ = writeln!(w, "infer: engine-core fail");
        return false;
    };
    if res.tokens != HOST_TOKENS
        || res.budget_bytes != HOST_Q8_BUDGET
        || !logit_close(res.first_logit_bits, HOST_Q8_LOGIT_BITS)
    {
        let _ = writeln!(
            w,
            "infer: engine-core mismatch tokens={:?} logit={:#010x} budget={}",
            res.tokens, res.first_logit_bits, res.budget_bytes
        );
        return false;
    }
    let _ = writeln!(
        w,
        "infer: engine-core ok quant=q8_0 backend=scalar tokens={},{},{},{},{},{} logit_bits={:#010x} budget={} ticks={}",
        res.tokens[0],
        res.tokens[1],
        res.tokens[2],
        res.tokens[3],
        res.tokens[4],
        res.tokens[5],
        res.first_logit_bits,
        res.budget_bytes,
        res.ticks,
    );
    true
}

#[allow(dead_code)]
fn observe_step4b_probe() -> bool {
    let mut w = uart::raw();
    if !exception::fpen_enabled() || !KernelBackend::simd_available() {
        let _ = writeln!(
            w,
            "infer4b: fail fpen={} simd={}",
            exception::fpen_enabled(),
            KernelBackend::Simd.effective_name()
        );
        return false;
    }
    let _ = writeln!(
        w,
        "infer4b: fp fpen=1 simd={}",
        KernelBackend::Simd.effective_name()
    );
    if !fat::mounted() || !fat::has_name(MODEL_Q4_PATH) {
        let _ = writeln!(w, "infer4b: fail missing {}", MODEL_Q4_PATH);
        return false;
    }
    let frames_before = crate::frame::allocated_frames();
    let Ok(model_bytes) = fat::read_ro_model(MODEL_Q4_PATH, vfs::FAT_RO_MODEL_MAX) else {
        let _ = writeln!(w, "infer4b: fail read_ro_model {}", MODEL_Q4_PATH);
        return false;
    };
    if model_bytes.len() != HOST_4B_Q4_BYTES {
        let _ = writeln!(
            w,
            "infer4b: fail size got={} want={}",
            model_bytes.len(),
            HOST_4B_Q4_BYTES
        );
        return false;
    }
    let Some(neon) =
        run_engine_core_with_backend(&model_bytes, KernelBackend::Simd, MAX_STEP4B_INFER_BUDGET)
    else {
        let _ = writeln!(w, "infer4b: fail neon run");
        return false;
    };
    let Some(scalar) =
        run_engine_core_with_backend(&model_bytes, KernelBackend::Scalar, MAX_STEP4B_INFER_BUDGET)
    else {
        let _ = writeln!(w, "infer4b: fail scalar run");
        return false;
    };
    drop(model_bytes);
    let frames_after = crate::frame::allocated_frames();
    if frames_before != frames_after
        || neon.tokens != HOST_4B_Q4_TOKENS
        || scalar.tokens != HOST_4B_Q4_TOKENS
        || neon.budget_bytes != HOST_4B_Q4_BUDGET
        || !logit_close(neon.first_logit_bits, HOST_4B_Q4_LOGIT_BITS)
        || !logit_close(neon.first_logit_bits, scalar.first_logit_bits)
    {
        let _ = writeln!(
            w,
            "infer4b: fail parity neon={:?}/{:#010x} scalar={:?}/{:#010x} frames={}->{}",
            neon.tokens,
            neon.first_logit_bits,
            scalar.tokens,
            scalar.first_logit_bits,
            frames_before,
            frames_after
        );
        return false;
    }
    let _ = writeln!(
        w,
        "infer4b: ok model={} bytes={} backend={} tokens={},{},{},{},{},{} logit_bits={:#010x} budget={} neon_ticks={} scalar_ticks={}",
        MODEL_Q4_PATH,
        HOST_4B_Q4_BYTES,
        KernelBackend::Simd.effective_name(),
        neon.tokens[0],
        neon.tokens[1],
        neon.tokens[2],
        neon.tokens[3],
        neon.tokens[4],
        neon.tokens[5],
        neon.first_logit_bits,
        neon.budget_bytes,
        neon.ticks,
        scalar.ticks,
    );
    true
}

pub fn observe_app_probe() -> bool {
    if !paging::user_map_ready() || !fat::mounted() {
        return false;
    }
    if !fat::has_name(SLOT_PATH) || !fat::has_name(IN_PATH) {
        return false;
    }
    let Some(elf) = inferapp_elf() else {
        return false;
    };
    if elf.len() != INFERAPP_ELF_LEN {
        return false;
    }
    let mut w = uart::raw();
    let _ = writeln!(w, "inferapp: fat");
    drop(w);
    timer::enable_el0_cntpct();
    let ok = loader::run_image_expecting_uart_range_with_limits(
        &elf,
        INFERAPP_UART_MIN,
        INFERAPP_UART_MAX,
        loader::AppLimits::inference_limits(),
    );
    let cpu = crate::el0::app_cpu_ticks_used();
    let mut w = uart::raw();
    if !ok {
        let _ = writeln!(w, "inferapp: fail run cpu_ticks={}", cpu);
        return false;
    }
    let Some(out_bytes) = fat::read_file(OUT_PATH, SLOT_MAX) else {
        let _ = writeln!(w, "inferapp: fail missing {}", OUT_PATH);
        return false;
    };
    if out_bytes.as_slice() != GOLDEN_INFEROUT {
        let _ = writeln!(
            w,
            "inferapp: fail parity mismatch got={} want={}",
            out_bytes.len(),
            GOLDEN_INFEROUT.len()
        );
        return false;
    }
    let _ = writeln!(
        w,
        "inferapp: ok pages=3 cpu_ticks={} out_bytes={} parity=exact",
        cpu,
        out_bytes.len()
    );
    true
}

#[cfg(test)]
#[test_case]
fn infer_engine_core_q8_0_matches_host() {
    let frames_before = crate::frame::allocated_frames();
    let res = run_engine_core_fixture(TINY_LM_Q8_0).expect("engine-core q8_0 run");
    let frames_after = crate::frame::allocated_frames();
    assert_eq!(res.tokens, HOST_TOKENS);
    assert_eq!(res.budget_bytes, HOST_Q8_BUDGET);
    assert!(
        logit_close(res.first_logit_bits, HOST_Q8_LOGIT_BITS),
        "q8_0 logit mismatch: got {:#010x} want {:#010x}",
        res.first_logit_bits,
        HOST_Q8_LOGIT_BITS
    );
    assert_eq!(frames_before, frames_after);
}

#[cfg(test)]
#[test_case]
fn infer_engine_core_q4_0_matches_host() {
    let frames_before = crate::frame::allocated_frames();
    let res = run_engine_core_fixture(TINY_LM_Q4_0).expect("engine-core q4_0 run");
    let frames_after = crate::frame::allocated_frames();
    assert_eq!(res.tokens, HOST_TOKENS);
    assert_eq!(res.budget_bytes, HOST_Q4_BUDGET);
    assert!(
        logit_close(res.first_logit_bits, HOST_Q4_LOGIT_BITS),
        "q4_0 logit mismatch: got {:#010x} want {:#010x}",
        res.first_logit_bits,
        HOST_Q4_LOGIT_BITS
    );
    assert_eq!(frames_before, frames_after);
}

#[cfg(test)]
#[test_case]
fn infer_el0_app_matches_golden_output() {
    assert!(fat::mounted(), "FAT16 must be mounted");
    assert!(fat::has_name(SLOT_PATH), "FAT /inferapp must be present");
    assert!(fat::has_name(IN_PATH), "FAT /inferin must be present");
    assert!(
        observe_app_probe(),
        "EL0 /inferapp probe must pass with exact golden parity"
    );
}

#[cfg(test)]
#[test_case]
fn fp_cpacr_el1_fpen_enabled_and_neon_executes_in_el1() {
    assert!(
        exception::fpen_enabled(),
        "CPACR_EL1.FPEN must be 0b11 (ADR-123)"
    );
    assert!(
        KernelBackend::simd_available(),
        "engine-core must compile with aarch64 NEON enabled"
    );
    assert_eq!(KernelBackend::Simd.effective_name(), "simd-neon");
    // Execute a real AArch64 NEON fmla.4s in EL1 without trapping.
    let a = [1.5f32, 2.0, -3.0, 4.25];
    let b = [2.0f32, -1.5, 4.0, 2.0];
    let mut out = [0.0f32; 4];
    unsafe {
        use core::arch::aarch64::{vaddq_f32, vld1q_f32, vmlaq_f32, vst1q_f32};
        let va = vld1q_f32(a.as_ptr());
        let vb = vld1q_f32(b.as_ptr());
        let acc = vaddq_f32(va, vb);
        let res = vmlaq_f32(acc, va, vb);
        vst1q_f32(out.as_mut_ptr(), res);
    }
    assert_eq!(out, [6.5, -2.5, -11.0, 14.75]);
}

#[cfg(test)]
#[test_case]
fn fp_simd_preserved_across_el1_sync_and_irq() {
    // Load known 128-bit patterns into q0, q8, q15, q31, take a resumable
    // current-EL sync exception (BRK #0) and a current-EL timer IRQ, and
    // verify all registers return bit-for-bit intact.
    let before = timer::tick_count();
    timer::arm_app_tick();
    let (got_q0, got_q8, got_q15, got_q31): (u64, u64, u64, u64);
    unsafe {
        core::arch::asm!(
            "movz x9, #0x1357",
            "dup v0.2d, x9",
            "movz x10, #0x2468",
            "dup v8.2d, x10",
            "movz x11, #0x3579",
            "dup v15.2d, x11",
            "movz x12, #0x468a",
            "dup v31.2d, x12",
            // Resumable current-EL sync exception (sync_current_el)
            "brk #0",
            // Unmask IRQ briefly so irq_current_el fires on the armed timer
            "msr daifclr, #2",
            "wfi",
            "msr daifset, #2",
            "umov {g0}, v0.d[0]",
            "umov {g8}, v8.d[1]",
            "umov {g15}, v15.d[0]",
            "umov {g31}, v31.d[1]",
            g0 = out(reg) got_q0,
            g8 = out(reg) got_q8,
            g15 = out(reg) got_q15,
            g31 = out(reg) got_q31,
            out("x9") _,
            out("x10") _,
            out("x11") _,
            out("x12") _,
            out("v0") _,
            out("v8") _,
            out("v15") _,
            out("v31") _,
        );
    }
    timer::stop();
    assert!(
        timer::tick_count() > before,
        "timer IRQ must have fired during EL1 SIMD preservation test"
    );
    assert_eq!(got_q0, 0x1357);
    assert_eq!(got_q8, 0x2468);
    assert_eq!(got_q15, 0x3579);
    assert_eq!(got_q31, 0x468a);
}

#[cfg(test)]
#[test_case]
fn infer4b_fat_ro_model_q4_0_neon_matches_scalar_and_host() {
    assert!(fat::mounted(), "FAT16 must be mounted");
    assert!(fat::has_name(MODEL_Q4_PATH), "FAT /modelq4 must be present");
    // Negative check: cap <= 64 KiB must refuse the 111,520 B model with TooBig.
    assert_eq!(
        fat::read_ro_model(MODEL_Q4_PATH, vfs::FAT_FILE_MAX),
        Err(vfs::FsError::TooBig),
        "read_ro_model must refuse > cap with TooBig"
    );
    let frames_before = crate::frame::allocated_frames();
    let bytes = fat::read_ro_model(MODEL_Q4_PATH, vfs::FAT_RO_MODEL_MAX)
        .expect("read /modelq4 via FAT_RO_MODEL_MAX");
    assert_eq!(bytes.len(), HOST_4B_Q4_BYTES);
    let neon = run_engine_core_with_backend(&bytes, KernelBackend::Simd, MAX_STEP4B_INFER_BUDGET)
        .expect("step4b q4_0 neon run");
    let scalar =
        run_engine_core_with_backend(&bytes, KernelBackend::Scalar, MAX_STEP4B_INFER_BUDGET)
            .expect("step4b q4_0 scalar run");
    drop(bytes);
    let frames_after = crate::frame::allocated_frames();
    assert_eq!(neon.tokens, HOST_4B_Q4_TOKENS);
    assert_eq!(scalar.tokens, HOST_4B_Q4_TOKENS);
    assert_eq!(neon.budget_bytes, HOST_4B_Q4_BUDGET);
    assert!(logit_close(neon.first_logit_bits, HOST_4B_Q4_LOGIT_BITS));
    assert!(logit_close(neon.first_logit_bits, scalar.first_logit_bits));
    assert_eq!(frames_before, frames_after, "zero leaked frames");
}

#[cfg(test)]
#[test_case]
fn infer4b_fat_ro_model_q8_0_neon_matches_scalar_and_host() {
    assert!(fat::mounted(), "FAT16 must be mounted");
    assert!(fat::has_name(MODEL_Q8_PATH), "FAT /modelq8 must be present");
    let frames_before = crate::frame::allocated_frames();
    let bytes = fat::read_ro_model(MODEL_Q8_PATH, vfs::FAT_RO_MODEL_MAX)
        .expect("read /modelq8 via FAT_RO_MODEL_MAX");
    assert_eq!(bytes.len(), HOST_4B_Q8_BYTES);
    let neon = run_engine_core_with_backend(&bytes, KernelBackend::Simd, MAX_STEP4B_INFER_BUDGET)
        .expect("step4b q8_0 neon run");
    let scalar =
        run_engine_core_with_backend(&bytes, KernelBackend::Scalar, MAX_STEP4B_INFER_BUDGET)
            .expect("step4b q8_0 scalar run");
    drop(bytes);
    let frames_after = crate::frame::allocated_frames();
    assert_eq!(neon.tokens, HOST_4B_Q8_TOKENS);
    assert_eq!(scalar.tokens, HOST_4B_Q8_TOKENS);
    assert_eq!(neon.budget_bytes, HOST_4B_Q8_BUDGET);
    assert!(logit_close(neon.first_logit_bits, HOST_4B_Q8_LOGIT_BITS));
    assert!(logit_close(neon.first_logit_bits, scalar.first_logit_bits));
    assert_eq!(frames_before, frames_after, "zero leaked frames");
}

#[cfg(test)]
#[test_case]
fn infer4b_app_limits_preserve_defaults_and_extend_inference_budget() {
    let def = loader::AppLimits::default_limits();
    let inf = loader::AppLimits::inference_limits();
    assert_eq!(def.max_pages, 3);
    assert_eq!(def.max_cpu_ticks, 200);
    assert_eq!(inf.max_pages, 3);
    assert_eq!(inf.max_cpu_ticks, 2_000);
    assert_eq!(vfs::FAT_FILE_MAX, 65_536);
    assert_eq!(vfs::FAT_RO_MODEL_MAX, 512 * 1024);
}


const LM_SLOT_PATH: &str = "/lmapp";
const LM_SLOT_MAX: usize = 224 * 1024;

fn parse_lm_uart_line(line: &[u8]) -> Option<([u32; GEN_STEPS], u32, usize)> {
    let s = core::str::from_utf8(line).ok()?;
    let rest = s.strip_prefix("lm: ok t=")?.strip_suffix('\n')?;
    let mut parts = rest.split(' ');
    let toks_str = parts.next()?;
    let logit_str = parts.next()?.strip_prefix("l=0x")?;
    let budget_str = parts.next()?.strip_prefix("b=")?;
    if parts.next().is_some() {
        return None;
    }
    let mut tokens = [0u32; GEN_STEPS];
    let mut idx = 0usize;
    for tok in toks_str.split(',') {
        if idx >= GEN_STEPS {
            return None;
        }
        tokens[idx] = tok.parse::<u32>().ok()?;
        idx += 1;
    }
    if idx != GEN_STEPS {
        return None;
    }
    let logit_bits = u32::from_str_radix(logit_str, 16).ok()?;
    let budget = budget_str.parse::<usize>().ok()?;
    Some((tokens, logit_bits, budget))
}

/// ADR-125: host-reference decoded text of the generated tokens, computed in
/// the kernel from the same model bytes with the same vendored engine-core
/// `Tokenizer::from_gguf` + `decode(.., skip_special = true)` that EL0 `/lmapp`
/// runs. Returns the decoded UTF-8 bytes.
fn host_decode_generated(model_bytes: &[u8], tokens: &[u32]) -> Option<Vec<u8>> {
    let gguf = GgufFile::from_bytes(model_bytes).ok()?;
    let tok = Tokenizer::from_gguf(&gguf).ok()?;
    let text = tok.decode(tokens, true).ok()?;
    Some(text.into_bytes())
}

/// ADR-125: find the single EL0 line `lm: text=<bytes>\n` in the accumulated
/// UART log and return `<bytes>`.
fn parse_lm_text_line(log: &[u8]) -> Option<&[u8]> {
    let mut found: Option<&[u8]> = None;
    for line in log.split_inclusive(|&b| b == b'\n') {
        if let Some(rest) = line.strip_prefix(b"lm: text=") {
            let body = rest.strip_suffix(b"\n")?;
            if found.is_some() {
                return None;
            }
            found = Some(body);
        }
    }
    found
}

/// ADR-125: the accumulated UART log must hold the decoded-text line, and its
/// bytes must equal the kernel-side engine-core decode of `tokens`.
fn lm_text_parity_expected(model_bytes: &[u8], tokens: &[u32], expected: &[u8]) -> Option<Vec<u8>> {
    let mut log = [0u8; crate::syscall::UART_LOG_MAX];
    let (n, overflow) = crate::syscall::uart_log_bytes(&mut log);
    if overflow {
        return None;
    }
    let el0_text = parse_lm_text_line(&log[..n])?;
    let host_text = host_decode_generated(model_bytes, tokens)?;
    if el0_text != host_text.as_slice() || el0_text != expected {
        return None;
    }
    Some(host_text)
}

fn lm_text_parity(model_bytes: &[u8], tokens: &[u32]) -> Option<Vec<u8>> {
    lm_text_parity_expected(model_bytes, tokens, LM_TEXT_FFFD6)
}

/// ADR-125 pinned decoded bytes for both Step 4b fixtures: the six generated
/// tokens are byte-fallback tokens for invalid UTF-8 bytes, so engine-core's
/// lossy decode yields six U+FFFD (EF BF BD) characters.
const LM_TEXT_FFFD6: &[u8] = b"\xef\xbf\xbd\xef\xbf\xbd\xef\xbf\xbd\xef\xbf\xbd\xef\xbf\xbd\xef\xbf\xbd";

#[allow(dead_code)]
fn observe_el0_lm_probe() -> bool {
    let mut w = uart::raw();
    if !paging::user_map_ready() || !fat::mounted() {
        let _ = writeln!(w, "lmapp: fail not ready");
        return false;
    }
    if !fat::has_name(LM_SLOT_PATH) || !fat::has_name(MODEL_Q4_PATH) {
        let _ = writeln!(w, "lmapp: fail missing {} or {}", LM_SLOT_PATH, MODEL_Q4_PATH);
        return false;
    }
    let frames_before = crate::frame::allocated_frames();
    let Ok(elf) = fat::read_ro_model(LM_SLOT_PATH, LM_SLOT_MAX) else {
        let _ = writeln!(w, "lmapp: fail read {}", LM_SLOT_PATH);
        return false;
    };
    if elf.len() != LMAPP_ELF_LEN {
        let _ = writeln!(w, "lmapp: fail elf len got={} want={}", elf.len(), LMAPP_ELF_LEN);
        return false;
    }
    let Ok(model_bytes) = fat::read_ro_model(MODEL_Q4_PATH, vfs::FAT_RO_MODEL_MAX) else {
        let _ = writeln!(w, "lmapp: fail read {}", MODEL_Q4_PATH);
        return false;
    };
    if model_bytes.len() != HOST_4B_Q4_BYTES {
        let _ = writeln!(w, "lmapp: fail model size got={} want={}", model_bytes.len(), HOST_4B_Q4_BYTES);
        return false;
    }
    drop(w);

    let status = loader::run_lm_image_status(&elf, &model_bytes, loader::AppLimits::lm_limits());
    let cpu = crate::el0::app_cpu_ticks_used();
    let mut last = [0u8; crate::syscall::UART_WRITE_MAX as usize];
    let n = crate::syscall::last_uart_bytes(&mut last);

    let mut w = uart::raw();
    let parsed = parse_lm_uart_line(&last[..n]);
    let Some((tokens, logit_bits, budget)) = parsed else {
        let _ = writeln!(w, "lmapp: fail parse status={:?} cpu_ticks={}", status, cpu);
        return false;
    };
    let text_ok = match parsed {
        Some((tokens, _, _)) => lm_text_parity(&model_bytes, &tokens),
        None => None,
    };
    drop(model_bytes);
    drop(elf);
    let frames_after = crate::frame::allocated_frames();
    if status != Some(0)
        || tokens != HOST_4B_Q4_TOKENS
        || budget != HOST_4B_Q4_BUDGET
        || !logit_close(logit_bits, HOST_4B_Q4_LOGIT_BITS)
        || text_ok.is_none()
        || frames_before != frames_after
    {
        let _ = writeln!(
            w,
            "lmapp: fail status={:?} tokens={:?} logit={:#010x} budget={} cpu_ticks={} frames={}->{}",
            status, tokens, logit_bits, budget, cpu, frames_before, frames_after
        );
        return false;
    }
    let _ = writeln!(
        w,
        "lmapp: ok model={} bytes={} backend=simd-neon tokens={},{},{},{},{},{} logit_bits={:#010x} budget={} cpu_ticks={} parity=exact text_bytes={} text_parity=exact",
        MODEL_Q4_PATH, HOST_4B_Q4_BYTES, tokens[0], tokens[1], tokens[2], tokens[3], tokens[4], tokens[5], logit_bits, budget, cpu,
        text_ok.as_ref().map_or(0, Vec::len)
    );
    true
}

#[allow(dead_code)]
fn observe_el0_lm_stories_probe() -> bool {
    let mut w = uart::raw();
    if !paging::user_map_ready() || !fat::mounted() {
        let _ = writeln!(w, "lmapp: fail not ready");
        return false;
    }
    if !fat::has_name(LM_SLOT_PATH) || !fat::has_name(MODEL_STORIES_PATH) {
        let _ = writeln!(w, "lmapp: fail missing {} or {}", LM_SLOT_PATH, MODEL_STORIES_PATH);
        return false;
    }
    let frames_before = crate::frame::allocated_frames();
    let Ok(elf) = fat::read_ro_model(LM_SLOT_PATH, LM_SLOT_MAX) else {
        let _ = writeln!(w, "lmapp: fail read {}", LM_SLOT_PATH);
        return false;
    };
    if elf.len() != LMAPP_ELF_LEN {
        let _ = writeln!(w, "lmapp: fail elf len got={} want={}", elf.len(), LMAPP_ELF_LEN);
        return false;
    }
    let Ok(model_bytes) = fat::read_ro_model(MODEL_STORIES_PATH, vfs::FAT_RO_MODEL_MAX) else {
        let _ = writeln!(w, "lmapp: fail read {}", MODEL_STORIES_PATH);
        return false;
    };
    if model_bytes.len() != HOST_STORIES_BYTES {
        let _ = writeln!(w, "lmapp: fail model size got={} want={}", model_bytes.len(), HOST_STORIES_BYTES);
        return false;
    }
    drop(w);

    let status = loader::run_lm_image_status(&elf, &model_bytes, loader::AppLimits::lm_limits());
    let cpu = crate::el0::app_cpu_ticks_used();
    let mut last = [0u8; crate::syscall::UART_WRITE_MAX as usize];
    let n = crate::syscall::last_uart_bytes(&mut last);

    let mut w = uart::raw();
    let parsed = parse_lm_uart_line(&last[..n]);
    let Some((tokens, logit_bits, budget)) = parsed else {
        let _ = writeln!(w, "lmapp: fail parse stories status={:?} cpu_ticks={}", status, cpu);
        return false;
    };
    let text_ok = lm_text_parity_expected(&model_bytes, &tokens, HOST_STORIES_TEXT);
    drop(model_bytes);
    drop(elf);
    let frames_after = crate::frame::allocated_frames();
    if status != Some(0)
        || tokens != HOST_STORIES_TOKENS
        || budget != HOST_STORIES_BUDGET
        || !logit_close(logit_bits, HOST_STORIES_LOGIT_BITS)
        || text_ok.is_none()
        || frames_before != frames_after
    {
        let _ = writeln!(
            w,
            "lmapp: fail stories status={:?} tokens={:?} logit={:#010x} budget={} cpu_ticks={} frames={}->{}",
            status, tokens, logit_bits, budget, cpu, frames_before, frames_after
        );
        return false;
    }
    let _ = writeln!(
        w,
        "lmapp: ok model={} bytes={} backend=simd-neon tokens={},{},{},{},{},{} logit_bits={:#010x} budget={} cpu_ticks={} parity=exact text_bytes={} text_parity=exact",
        MODEL_STORIES_PATH, HOST_STORIES_BYTES, tokens[0], tokens[1], tokens[2], tokens[3], tokens[4], tokens[5], logit_bits, budget, cpu,
        text_ok.as_ref().map_or(0, Vec::len)
    );
    true
}

#[cfg(test)]
#[test_case]
fn lm4b_el0_q4_0_neon_matches_host_and_zero_leaks() {
    assert!(fat::mounted() && fat::has_name(LM_SLOT_PATH) && fat::has_name(MODEL_Q4_PATH));
    let frames_before = crate::frame::allocated_frames();
    let elf = fat::read_ro_model(LM_SLOT_PATH, LM_SLOT_MAX).expect("read /lmapp");
    assert_eq!(elf.len(), LMAPP_ELF_LEN);
    let model = fat::read_ro_model(MODEL_Q4_PATH, vfs::FAT_RO_MODEL_MAX).expect("read /modelq4");
    assert_eq!(model.len(), HOST_4B_Q4_BYTES);

    let status = loader::run_lm_image_status(&elf, &model, loader::AppLimits::lm_limits());
    let cpu = crate::el0::app_cpu_ticks_used();
    let mut last = [0u8; crate::syscall::UART_WRITE_MAX as usize];
    let n = crate::syscall::last_uart_bytes(&mut last);
    let parsed = parse_lm_uart_line(&last[..n]);
    let text = match parsed {
        Some((tokens, _, _)) => lm_text_parity(&model, &tokens),
        None => None,
    };
    drop(model);
    drop(elf);
    let frames_after = crate::frame::allocated_frames();

    assert_eq!(status, Some(0), "EL0 /lmapp Q4_0 must exit 0");
    let (tokens, logit_bits, budget) = parsed.expect("parse EL0 Q4_0 line");
    assert_eq!(tokens, HOST_4B_Q4_TOKENS, "EL0 /lmapp Q4_0 exact tokens");
    assert_eq!(budget, HOST_4B_Q4_BUDGET, "EL0 /lmapp Q4_0 exact budget");
    assert!(logit_close(logit_bits, HOST_4B_Q4_LOGIT_BITS), "EL0 /lmapp Q4_0 logit parity");
    let text = text.expect("EL0 /lmapp Q4_0 decoded text equals host engine-core decode");
    assert_eq!(text.as_slice(), LM_TEXT_FFFD6, "EL0 /lmapp Q4_0 decoded text pinned bytes");
    assert!(cpu <= loader::LM_APP_MAX_CPU_TICKS, "cpu ticks within budget");
    assert_eq!(frames_before, frames_after, "zero leaked frames after EL0 Q4_0 run");
    assert_eq!(paging::el0_reach(false).leaks, 0, "el0_reach clean at rest");
}

#[cfg(test)]
#[test_case]
fn lm4b_el0_q8_0_neon_matches_host_and_zero_leaks() {
    assert!(fat::mounted() && fat::has_name(LM_SLOT_PATH) && fat::has_name(MODEL_Q8_PATH));
    let frames_before = crate::frame::allocated_frames();
    let elf = fat::read_ro_model(LM_SLOT_PATH, LM_SLOT_MAX).expect("read /lmapp");
    let model = fat::read_ro_model(MODEL_Q8_PATH, vfs::FAT_RO_MODEL_MAX).expect("read /modelq8");
    assert_eq!(model.len(), HOST_4B_Q8_BYTES);

    let status = loader::run_lm_image_status(&elf, &model, loader::AppLimits::lm_limits());
    let cpu = crate::el0::app_cpu_ticks_used();
    let mut last = [0u8; crate::syscall::UART_WRITE_MAX as usize];
    let n = crate::syscall::last_uart_bytes(&mut last);
    let parsed = parse_lm_uart_line(&last[..n]);
    let text = match parsed {
        Some((tokens, _, _)) => lm_text_parity(&model, &tokens),
        None => None,
    };
    drop(model);
    drop(elf);
    let frames_after = crate::frame::allocated_frames();

    assert_eq!(status, Some(0), "EL0 /lmapp Q8_0 must exit 0");
    let (tokens, logit_bits, budget) = parsed.expect("parse EL0 Q8_0 line");
    assert_eq!(tokens, HOST_4B_Q8_TOKENS, "EL0 /lmapp Q8_0 exact tokens");
    assert_eq!(budget, HOST_4B_Q8_BUDGET, "EL0 /lmapp Q8_0 exact budget");
    assert!(logit_close(logit_bits, HOST_4B_Q8_LOGIT_BITS), "EL0 /lmapp Q8_0 logit parity");
    let text = text.expect("EL0 /lmapp Q8_0 decoded text equals host engine-core decode");
    assert_eq!(text.as_slice(), LM_TEXT_FFFD6, "EL0 /lmapp Q8_0 decoded text pinned bytes");
    assert!(cpu <= loader::LM_APP_MAX_CPU_TICKS, "cpu ticks within budget");
    assert_eq!(frames_before, frames_after, "zero leaked frames after EL0 Q8_0 run");
}

#[cfg(test)]
#[test_case]
fn lm4b_el0_live_reach_clean() {
    assert!(fat::mounted() && fat::has_name(LM_SLOT_PATH) && fat::has_name(MODEL_Q4_PATH));
    let elf = fat::read_ro_model(LM_SLOT_PATH, LM_SLOT_MAX).expect("read /lmapp");
    let model = fat::read_ro_model(MODEL_Q4_PATH, vfs::FAT_RO_MODEL_MAX).expect("read /modelq4");
    crate::reach::arm_live();
    let status = loader::run_lm_image_status(&elf, &model, loader::AppLimits::lm_limits());
    assert_eq!(status, Some(0));
    let (taken, leaks) = crate::reach::live_result();
    assert!(taken, "live el0_reach walk must run during /lmapp SYS_YIELD");
    assert_eq!(leaks, 0, "live el0_reach walk during /lmapp must have 0 leaks");
}

#[cfg(test)]
#[test_case]
fn lm4b_default_limits_reject_lm_elf() {
    let elf = fat::read_ro_model(LM_SLOT_PATH, LM_SLOT_MAX).expect("read /lmapp");
    let model = fat::read_ro_model(MODEL_Q4_PATH, vfs::FAT_RO_MODEL_MAX).expect("read /modelq4");
    assert_eq!(
        loader::run_image_status(&elf),
        None,
        "default 3-page loader must reject /lmapp"
    );
    assert_eq!(
        loader::run_lm_image_status(&elf, &model, loader::AppLimits::default_limits()),
        None,
        "AppLimits::default_limits() must be rejected by run_lm_image_status"
    );
    assert_eq!(
        loader::run_lm_image_status(&elf, &model, loader::AppLimits::inference_limits()),
        None,
        "AppLimits::inference_limits() must be rejected by run_lm_image_status"
    );
}

#[cfg(test)]
#[test_case]
fn lm4b_el0_stories260k_q4_0_neon_matches_host_and_zero_leaks() {
    assert!(fat::mounted() && fat::has_name(LM_SLOT_PATH) && fat::has_name(MODEL_STORIES_PATH));
    let frames_before = crate::frame::allocated_frames();
    let elf = fat::read_ro_model(LM_SLOT_PATH, LM_SLOT_MAX).expect("read /lmapp");
    assert_eq!(elf.len(), LMAPP_ELF_LEN);
    let model = fat::read_ro_model(MODEL_STORIES_PATH, vfs::FAT_RO_MODEL_MAX).expect("read /stories");
    assert_eq!(model.len(), HOST_STORIES_BYTES);
    let status = loader::run_lm_image_status(&elf, &model, loader::AppLimits::lm_limits());
    let cpu = crate::el0::app_cpu_ticks_used();
    let mut last = [0u8; crate::syscall::UART_WRITE_MAX as usize];
    let n = crate::syscall::last_uart_bytes(&mut last);
    let parsed = parse_lm_uart_line(&last[..n]);
    let text = match parsed {
        Some((tokens, _, _)) => lm_text_parity_expected(&model, &tokens, HOST_STORIES_TEXT),
        None => None,
    };
    drop(model);
    drop(elf);
    let frames_after = crate::frame::allocated_frames();

    assert_eq!(status, Some(0), "EL0 /lmapp stories260K Q4_0 must exit 0");
    let (tokens, logit_bits, budget) = parsed.expect("parse EL0 /lmapp stories260K UART line");
    assert_eq!(tokens, HOST_STORIES_TOKENS, "EL0 /lmapp stories260K Q4_0 exact tokens");
    assert_eq!(budget, HOST_STORIES_BUDGET, "EL0 /lmapp stories260K Q4_0 exact budget");
    assert!(logit_close(logit_bits, HOST_STORIES_LOGIT_BITS), "EL0 /lmapp stories260K Q4_0 logit parity");
    let text = text.expect("EL0 /lmapp stories260K Q4_0 decoded text equals host engine-core decode");
    assert_eq!(text.as_slice(), HOST_STORIES_TEXT, "EL0 /lmapp stories260K Q4_0 decoded text pinned bytes");
    assert!(cpu <= loader::LM_APP_MAX_CPU_TICKS, "cpu ticks within budget");
    assert_eq!(frames_before, frames_after, "zero leaked frames after EL0 stories260K Q4_0 run");
}

#[cfg(test)]
#[test_case]
fn lm4b_el0_stories260k_live_reach_clean() {
    assert!(fat::mounted() && fat::has_name(LM_SLOT_PATH) && fat::has_name(MODEL_STORIES_PATH));
    let elf = fat::read_ro_model(LM_SLOT_PATH, LM_SLOT_MAX).expect("read /lmapp");
    let model = fat::read_ro_model(MODEL_STORIES_PATH, vfs::FAT_RO_MODEL_MAX).expect("read /stories");
    crate::reach::arm_live();
    let status = loader::run_lm_image_status(&elf, &model, loader::AppLimits::lm_limits());
    assert_eq!(status, Some(0));
    let (taken, leaks) = crate::reach::live_result();
    assert!(taken, "live el0_reach walk must run during /lmapp stories260K SYS_YIELD");
    assert_eq!(leaks, 0, "live el0_reach walk during /lmapp stories260K must have 0 leaks");
}
