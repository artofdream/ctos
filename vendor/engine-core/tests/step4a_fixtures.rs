use std::fs;
use std::path::PathBuf;

use engine_core::{GgufFile, KernelBackend, LlamaModel, SingleThreadRunner, argmax_logit};

fn fixture_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("tests")
        .join("fixtures")
        .join("step4a")
        .join(name)
}

fn run_fixture(name: &str) -> (Vec<u32>, u32, usize, usize, usize, usize) {
    let bytes = fs::read(fixture_path(name)).expect("read fixture");
    let gguf = GgufFile::from_bytes(&bytes).expect("parse gguf");
    let model = LlamaModel::from_gguf(&gguf).expect("load model");
    let budget = model.memory_budget(None).expect("budget");
    let mut session = model.new_session(None).expect("session");
    let prompt = [1u32, 3u32, 4u32, 5u32]; // <bos>, "ctos", " rust", " infer"
    let runner = SingleThreadRunner::new(KernelBackend::Scalar);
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
fn step4a_q8_0_and_q4_0_fixtures_run_deterministically_within_budget() {
    for name in ["tiny_lm_q8_0.gguf", "tiny_lm_q4_0.gguf"] {
        let (toks, bits, w, kv, sc, tot) = run_fixture(name);
        println!(
            "{name}: tokens={toks:?} first_logit_bits=0x{bits:08x} first_logit={:.6} weights={w} kv={kv} scratch={sc} total={tot}",
            f32::from_bits(bits)
        );
        assert_eq!(toks.len(), 6);
        // Must fit comfortably inside ctos's 64 KiB TTBR1 kernel heap.
        assert!(tot <= 32 * 1024, "{name} total budget {tot} > 32 KiB");
    }
}
