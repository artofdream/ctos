use std::fs;
use std::path::PathBuf;

use engine_core::{GgufFile, KernelBackend, LlamaModel, SingleThreadRunner, argmax_logit};

fn fixture_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("tests")
        .join("fixtures")
        .join("step4b")
        .join(name)
}

fn run_fixture(name: &str, backend: KernelBackend) -> (Vec<u32>, u32, usize, usize, usize, usize) {
    let bytes = fs::read(fixture_path(name)).expect("read fixture");
    let gguf = GgufFile::from_bytes(&bytes).expect("parse gguf");
    let model = LlamaModel::from_gguf(&gguf).expect("load model");
    let budget = model.memory_budget(None).expect("budget");
    let mut session = model.new_session(None).expect("session");
    let prompt = [1u32, 3u32, 4u32, 5u32];
    let runner = SingleThreadRunner::new(backend);
    let out = model
        .generate_greedy_with(&mut session, &prompt, 6, false, true, &runner)
        .expect("generate");
    let top_tok = argmax_logit(&out.step_logits[0]).expect("argmax");
    let top_logit_bits = out.step_logits[0][top_tok as usize].to_bits();
    assert_eq!(top_tok, out.generated_tokens[0]);
    (
        out.generated_tokens,
        top_logit_bits,
        budget.weights_bytes,
        budget.kv_cache_bytes,
        budget.scratch_bytes,
        budget.total_bytes,
    )
}

#[test]
fn step4b_full_quantized_fixtures_fit_in_1mib_heap_and_match_scalar_simd() {
    for name in ["tiny_lm_q4_0.gguf", "tiny_lm_q8_0.gguf"] {
        let (toks_s, bits_s, w, kv, sc, tot) = run_fixture(name, KernelBackend::Scalar);
        let (toks_v, bits_v, _, _, _, _) = run_fixture(name, KernelBackend::Simd);
        println!(
            "{name}: tokens={toks_s:?} first_logit_bits=0x{bits_s:08x} first_logit={:.6} simd_bits=0x{bits_v:08x} weights={w} kv={kv} scratch={sc} total={tot}",
            f32::from_bits(bits_s)
        );
        assert_eq!(toks_s.len(), 6);
        assert_eq!(toks_s, toks_v, "{name} scalar vs simd tokens");
        let diff = (f32::from_bits(bits_s) - f32::from_bits(bits_v)).abs();
        assert!(diff <= 1e-5, "{name} scalar vs simd logit diff {diff}");
        assert!(tot <= 512 * 1024, "{name} total budget {tot} > 512 KiB");
    }
}
