//! Llama-style causal Transformer forward pass with pre-allocated KV cache
//! (`no_std` + `alloc`, zero external dependencies).
//!
//! Architecture blocks:
//! - Token embedding lookup
//! - RMSNorm (Zhang and Sennrich 2019)
//! - Rotary Position Embeddings / RoPE (Su et al. 2021) using GGML norm-style adjacent pairs
//! - Grouped-Query / Multi-Head Causal Self-Attention (Ainslie et al. 2023)
//! - SwiGLU Feed-Forward Network (Shazeer 2020)
//! - Final RMSNorm + output projection (untied `output.weight` or tied `token_embd.weight`)
//!
//! Generation state (`LlamaSession`) keeps all KV cache and scratch buffers
//! behind one interface: append token (`forward_token`), `truncate`, and `reset`.

use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use crate::error::EngineError;
use crate::gguf::{GgmlType, GgufFile};
use crate::math::{exp_f32, pow_f64, silu_f32, sin_cos_f64, sqrt_f32};
use crate::quant::{KernelBackend, MatvecRunner, SingleThreadRunner, WeightMatrix};
use crate::tokenizer::Tokenizer;

/// Model hyperparameters parsed from GGUF `llama.*` metadata.
#[derive(Debug, Clone, PartialEq)]
pub struct LlamaConfig {
    pub architecture: String,
    pub vocab_size: usize,
    pub context_length: usize,
    pub embedding_length: usize,
    pub block_count: usize,
    pub feed_forward_length: usize,
    pub attention_head_count: usize,
    pub attention_head_count_kv: usize,
    pub rms_norm_eps: f32,
    pub rope_freq_base: f32,
    pub rope_dimension_count: usize,
}

impl LlamaConfig {
    pub fn head_dim(&self) -> usize {
        self.embedding_length / self.attention_head_count
    }

    pub fn kv_dim(&self) -> usize {
        self.attention_head_count_kv * self.head_dim()
    }
}

/// Explicit memory budget for a loaded `LlamaModel` and its `LlamaSession`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LlamaMemoryBudget {
    pub weights_bytes: usize,
    pub weight_tensor_count: usize,
    pub kv_cache_bytes: usize,
    pub scratch_bytes: usize,
    pub total_bytes: usize,
    pub max_seq_len: usize,
}

/// Packed weights for one Transformer block.
///
/// Norm vectors remain `f32` (per GGML convention); linear projections stay in
/// their native GGUF format (`F32`, `F16`, `Q8_0`, or `Q4_0`).
#[derive(Debug, Clone)]
struct TransformerLayer {
    attn_norm: Vec<f32>,  // [dim]
    wq: WeightMatrix,     // [dim, dim]
    wk: WeightMatrix,     // [kv_dim, dim]
    wv: WeightMatrix,     // [kv_dim, dim]
    wo: WeightMatrix,     // [dim, dim]
    ffn_norm: Vec<f32>,   // [dim]
    w_gate: WeightMatrix, // [hidden_dim, dim]
    w_up: WeightMatrix,   // [hidden_dim, dim]
    w_down: WeightMatrix, // [dim, hidden_dim]
}

/// Loaded Llama-style causal language model.
#[derive(Debug, Clone)]
pub struct LlamaModel {
    pub config: LlamaConfig,
    pub tokenizer: Tokenizer,
    token_embd: WeightMatrix, // [vocab_size, dim]
    layers: Vec<TransformerLayer>,
    output_norm: Vec<f32>,               // [dim]
    output_weight: Option<WeightMatrix>, // [vocab_size, dim]; None => tied to token_embd
    weights_bytes: usize,
    weight_tensor_count: usize,
}

/// Pre-allocated generation state (KV cache + scratch buffers) for `LlamaModel`.
#[derive(Debug, Clone)]
pub struct LlamaSession {
    max_seq_len: usize,
    block_count: usize,
    kv_dim: usize,
    pos: usize,
    // Layout: [layer][t][kv_dim]
    key_cache: Vec<f32>,
    val_cache: Vec<f32>,
    // Reusable scratch buffers (zero allocations per token)
    x: Vec<f32>,
    xb: Vec<f32>,
    xb2: Vec<f32>,
    q: Vec<f32>,
    k: Vec<f32>,
    v: Vec<f32>,
    att: Vec<f32>,
    hb: Vec<f32>,
    hb2: Vec<f32>,
    logits: Vec<f32>,
}

impl LlamaSession {
    /// Current number of tokens stored in the KV cache.
    pub fn len(&self) -> usize {
        self.pos
    }

    pub fn is_empty(&self) -> bool {
        self.pos == 0
    }

    pub fn max_seq_len(&self) -> usize {
        self.max_seq_len
    }

    /// Reset sequence position to 0 without deallocating buffers.
    pub fn reset(&mut self) {
        self.pos = 0;
    }

    /// Truncate cached state back to `new_len` (for rollback / speculative verification).
    pub fn truncate(&mut self, new_len: usize) -> Result<(), EngineError> {
        if new_len > self.pos {
            return Err(EngineError::InvalidArgument(format!(
                "cannot truncate session from {} to larger length {new_len}",
                self.pos
            )));
        }
        self.pos = new_len;
        Ok(())
    }

    /// Last computed logits slice (length = `vocab_size`).
    pub fn logits(&self) -> &[f32] {
        &self.logits
    }

    /// Exact byte size of the pre-allocated K and V cache arrays.
    pub fn kv_cache_bytes(&self) -> usize {
        (self.key_cache.len() + self.val_cache.len()) * core::mem::size_of::<f32>()
    }

    /// Exact byte size of reusable scratch buffers.
    pub fn scratch_bytes(&self) -> usize {
        let floats = self.x.len()
            + self.xb.len()
            + self.xb2.len()
            + self.q.len()
            + self.k.len()
            + self.v.len()
            + self.att.len()
            + self.hb.len()
            + self.hb2.len()
            + self.logits.len();
        floats * core::mem::size_of::<f32>()
    }

    pub fn total_bytes(&self) -> usize {
        self.kv_cache_bytes() + self.scratch_bytes()
    }
}

/// Output returned by greedy generation.
#[derive(Debug, Clone)]
pub struct GenerateOutput {
    pub prompt_tokens: Vec<u32>,
    pub generated_tokens: Vec<u32>,
    /// Optional per-step logits (prefill last-token logits + each decode step's logits).
    pub step_logits: Vec<Vec<f32>>,
}

impl LlamaModel {
    /// Parse a GGUF v3 byte slice and load a Llama-architecture model.
    pub fn from_gguf_bytes(bytes: &[u8]) -> Result<Self, EngineError> {
        let gguf = GgufFile::from_bytes(bytes)?;
        Self::from_gguf(&gguf)
    }

    /// Load a Llama-architecture model from a parsed `GgufFile`.
    pub fn from_gguf(gguf: &GgufFile<'_>) -> Result<Self, EngineError> {
        let arch = gguf.get_str("general.architecture").unwrap_or("llama");
        if arch != "llama" {
            return Err(EngineError::InvalidModel(format!(
                "unsupported GGUF architecture '{arch}' (Step 2 supports 'llama')"
            )));
        }

        let tokenizer = Tokenizer::from_gguf(gguf)?;
        let vocab_size = tokenizer.vocab_size();

        let req_usize = |key: &str| -> Result<usize, EngineError> {
            gguf.get_usize(key).ok_or_else(|| {
                EngineError::InvalidModel(format!("missing required metadata '{key}'"))
            })
        };

        let context_length = req_usize("llama.context_length")?;
        let embedding_length = req_usize("llama.embedding_length")?;
        let block_count = req_usize("llama.block_count")?;
        let feed_forward_length = req_usize("llama.feed_forward_length")?;
        let attention_head_count = req_usize("llama.attention.head_count")?;
        let attention_head_count_kv = gguf
            .get_usize("llama.attention.head_count_kv")
            .unwrap_or(attention_head_count);
        let rms_norm_eps = gguf
            .get_f32("llama.attention.layer_norm_rms_epsilon")
            .unwrap_or(1e-5);
        let rope_freq_base = gguf.get_f32("llama.rope.freq_base").unwrap_or(10_000.0);

        if context_length == 0
            || embedding_length == 0
            || block_count == 0
            || feed_forward_length == 0
            || attention_head_count == 0
            || attention_head_count_kv == 0
        {
            return Err(EngineError::InvalidModel(String::from(
                "Llama hyperparameters must all be non-zero",
            )));
        }
        if !embedding_length.is_multiple_of(attention_head_count) {
            return Err(EngineError::InvalidModel(format!(
                "embedding_length ({embedding_length}) not divisible by head_count ({attention_head_count})"
            )));
        }
        if !attention_head_count.is_multiple_of(attention_head_count_kv) {
            return Err(EngineError::InvalidModel(format!(
                "head_count ({attention_head_count}) not divisible by head_count_kv ({attention_head_count_kv})"
            )));
        }
        let head_dim = embedding_length / attention_head_count;
        let rope_dimension_count = gguf
            .get_usize("llama.rope.dimension_count")
            .unwrap_or(head_dim);
        if rope_dimension_count == 0
            || rope_dimension_count > head_dim
            || !rope_dimension_count.is_multiple_of(2)
        {
            return Err(EngineError::InvalidModel(format!(
                "invalid rope_dimension_count={rope_dimension_count} for head_dim={head_dim}"
            )));
        }

        let config = LlamaConfig {
            architecture: String::from(arch),
            vocab_size,
            context_length,
            embedding_length,
            block_count,
            feed_forward_length,
            attention_head_count,
            attention_head_count_kv,
            rms_norm_eps,
            rope_freq_base,
            rope_dimension_count,
        };

        let dim = config.embedding_length;
        let kv_dim = config.kv_dim();
        let hidden = config.feed_forward_length;

        let mut weights_bytes: usize = 0;
        let mut weight_tensor_count: usize = 0;

        let load_norm_1d = |name: &str,
                            expected_len: usize,
                            bytes: &mut usize,
                            count: &mut usize|
         -> Result<Vec<f32>, EngineError> {
            let (dims, data) = gguf.load_tensor_f32(name)?;
            if dims.as_slice() != [expected_len] {
                return Err(EngineError::ShapeMismatch {
                    context: "gguf norm tensor",
                    expected: vec![expected_len],
                    actual: dims,
                });
            }
            *bytes = bytes
                .checked_add(data.len() * core::mem::size_of::<f32>())
                .ok_or(EngineError::Overflow("llama weights_bytes"))?;
            *count += 1;
            Ok(data)
        };

        let load_matrix = |name: &str,
                           rows: usize,
                           cols: usize,
                           bytes: &mut usize,
                           count: &mut usize|
         -> Result<WeightMatrix, EngineError> {
            let mat = WeightMatrix::from_gguf(gguf, name, rows, cols)?;
            *bytes = bytes
                .checked_add(mat.byte_len())
                .ok_or(EngineError::Overflow("llama weights_bytes"))?;
            *count += 1;
            Ok(mat)
        };

        // GGML 2D order: [ne0 = cols (in_dim), ne1 = rows (out_dim)]
        let token_embd = load_matrix(
            "token_embd.weight",
            vocab_size,
            dim,
            &mut weights_bytes,
            &mut weight_tensor_count,
        )?;

        let mut layers = Vec::with_capacity(block_count);
        for i in 0..block_count {
            let attn_norm = load_norm_1d(
                &format!("blk.{i}.attn_norm.weight"),
                dim,
                &mut weights_bytes,
                &mut weight_tensor_count,
            )?;
            let wq = load_matrix(
                &format!("blk.{i}.attn_q.weight"),
                dim,
                dim,
                &mut weights_bytes,
                &mut weight_tensor_count,
            )?;
            let wk = load_matrix(
                &format!("blk.{i}.attn_k.weight"),
                kv_dim,
                dim,
                &mut weights_bytes,
                &mut weight_tensor_count,
            )?;
            let wv = load_matrix(
                &format!("blk.{i}.attn_v.weight"),
                kv_dim,
                dim,
                &mut weights_bytes,
                &mut weight_tensor_count,
            )?;
            let wo = load_matrix(
                &format!("blk.{i}.attn_output.weight"),
                dim,
                dim,
                &mut weights_bytes,
                &mut weight_tensor_count,
            )?;
            let ffn_norm = load_norm_1d(
                &format!("blk.{i}.ffn_norm.weight"),
                dim,
                &mut weights_bytes,
                &mut weight_tensor_count,
            )?;
            let w_gate = load_matrix(
                &format!("blk.{i}.ffn_gate.weight"),
                hidden,
                dim,
                &mut weights_bytes,
                &mut weight_tensor_count,
            )?;
            let w_up = load_matrix(
                &format!("blk.{i}.ffn_up.weight"),
                hidden,
                dim,
                &mut weights_bytes,
                &mut weight_tensor_count,
            )?;
            let w_down = load_matrix(
                &format!("blk.{i}.ffn_down.weight"),
                dim,
                hidden,
                &mut weights_bytes,
                &mut weight_tensor_count,
            )?;
            layers.push(TransformerLayer {
                attn_norm,
                wq,
                wk,
                wv,
                wo,
                ffn_norm,
                w_gate,
                w_up,
                w_down,
            });
        }

        let output_norm = load_norm_1d(
            "output_norm.weight",
            dim,
            &mut weights_bytes,
            &mut weight_tensor_count,
        )?;
        let output_weight = if gguf.tensor_info("output.weight").is_some() {
            Some(load_matrix(
                "output.weight",
                vocab_size,
                dim,
                &mut weights_bytes,
                &mut weight_tensor_count,
            )?)
        } else {
            None
        };

        Ok(Self {
            config,
            tokenizer,
            token_embd,
            layers,
            output_norm,
            output_weight,
            weights_bytes,
            weight_tensor_count,
        })
    }

    pub fn has_tied_embeddings(&self) -> bool {
        self.output_weight.is_none()
    }

    /// Primary GGML weight format (from layer 0 `attn_q.weight`, or `token_embd.weight`).
    pub fn primary_weight_dtype(&self) -> GgmlType {
        self.layers
            .first()
            .map(|l| l.wq.dtype())
            .unwrap_or_else(|| self.token_embd.dtype())
    }

    /// Compute explicit memory budget for weights, KV cache, and scratch buffers.
    pub fn memory_budget(
        &self,
        max_seq_len: Option<usize>,
    ) -> Result<LlamaMemoryBudget, EngineError> {
        let seq = max_seq_len.unwrap_or(self.config.context_length);
        if seq == 0 || seq > self.config.context_length {
            return Err(EngineError::InvalidArgument(format!(
                "max_seq_len ({seq}) must be in 1..={}",
                self.config.context_length
            )));
        }
        let kv_elems = self
            .config
            .block_count
            .checked_mul(seq)
            .and_then(|v| v.checked_mul(self.config.kv_dim()))
            .and_then(|v| v.checked_mul(2))
            .ok_or(EngineError::Overflow("kv_cache_bytes"))?;
        let kv_cache_bytes = kv_elems
            .checked_mul(core::mem::size_of::<f32>())
            .ok_or(EngineError::Overflow("kv_cache_bytes"))?;

        let dim = self.config.embedding_length;
        let kv_dim = self.config.kv_dim();
        let hidden = self.config.feed_forward_length;
        let att_elems = self
            .config
            .attention_head_count
            .checked_mul(seq)
            .ok_or(EngineError::Overflow("att scratch"))?;
        let scratch_elems =
            3 * dim + dim + 2 * kv_dim + att_elems + 2 * hidden + self.config.vocab_size;
        let scratch_bytes = scratch_elems
            .checked_mul(core::mem::size_of::<f32>())
            .ok_or(EngineError::Overflow("scratch_bytes"))?;

        let total_bytes = self
            .weights_bytes
            .checked_add(kv_cache_bytes)
            .and_then(|v| v.checked_add(scratch_bytes))
            .ok_or(EngineError::Overflow("total_bytes"))?;

        Ok(LlamaMemoryBudget {
            weights_bytes: self.weights_bytes,
            weight_tensor_count: self.weight_tensor_count,
            kv_cache_bytes,
            scratch_bytes,
            total_bytes,
            max_seq_len: seq,
        })
    }

    /// Allocate a fixed-size `LlamaSession` (KV cache + scratch buffers).
    pub fn new_session(&self, max_seq_len: Option<usize>) -> Result<LlamaSession, EngineError> {
        let budget = self.memory_budget(max_seq_len)?;
        let seq = budget.max_seq_len;
        let dim = self.config.embedding_length;
        let kv_dim = self.config.kv_dim();
        let hidden = self.config.feed_forward_length;
        let kv_per_side = self.config.block_count * seq * kv_dim;

        Ok(LlamaSession {
            max_seq_len: seq,
            block_count: self.config.block_count,
            kv_dim,
            pos: 0,
            key_cache: vec![0.0; kv_per_side],
            val_cache: vec![0.0; kv_per_side],
            x: vec![0.0; dim],
            xb: vec![0.0; dim],
            xb2: vec![0.0; dim],
            q: vec![0.0; dim],
            k: vec![0.0; kv_dim],
            v: vec![0.0; kv_dim],
            att: vec![0.0; self.config.attention_head_count * seq],
            hb: vec![0.0; hidden],
            hb2: vec![0.0; hidden],
            logits: vec![0.0; self.config.vocab_size],
        })
    }

    /// Run a single token at `session.pos` using the default single-threaded scalar runner.
    pub fn forward_token<'s>(
        &self,
        session: &'s mut LlamaSession,
        token_id: u32,
    ) -> Result<&'s [f32], EngineError> {
        let runner = SingleThreadRunner::new(KernelBackend::Scalar);
        self.forward_token_with(session, token_id, &runner)
    }

    /// Run a single token at `session.pos` using an explicit `MatvecRunner` (SIMD / threaded),
    /// append to KV cache, advance `session.pos`, and return the resulting logits slice.
    pub fn forward_token_with<'s>(
        &self,
        session: &'s mut LlamaSession,
        token_id: u32,
        runner: &dyn MatvecRunner,
    ) -> Result<&'s [f32], EngineError> {
        let tid = token_id as usize;
        if tid >= self.config.vocab_size {
            return Err(EngineError::InvalidArgument(format!(
                "token_id {token_id} out of range for vocab_size {}",
                self.config.vocab_size
            )));
        }
        if session.pos >= session.max_seq_len {
            return Err(EngineError::InvalidArgument(format!(
                "sequence position {} reached max_seq_len {}",
                session.pos, session.max_seq_len
            )));
        }
        if session.block_count != self.config.block_count || session.kv_dim != self.config.kv_dim()
        {
            return Err(EngineError::InvalidArgument(String::from(
                "session does not match model dimensions",
            )));
        }

        let pos = session.pos;
        let dim = self.config.embedding_length;
        let kv_dim = self.config.kv_dim();
        let hidden = self.config.feed_forward_length;
        let n_heads = self.config.attention_head_count;
        let n_kv_heads = self.config.attention_head_count_kv;
        let head_dim = self.config.head_dim();
        let kv_mul = n_heads / n_kv_heads;
        let eps = self.config.rms_norm_eps;
        let rope_dim = self.config.rope_dimension_count;
        let freq_base = self.config.rope_freq_base;
        let inv_sqrt_hd = 1.0 / sqrt_f32(head_dim as f32);

        // 1. Token embedding lookup (decodes only the requested row if quantized)
        self.token_embd.copy_row_f32(tid, &mut session.x);

        // 2. Transformer layers
        for (layer_idx, layer) in self.layers.iter().enumerate() {
            // Attention RMSNorm
            rmsnorm(&mut session.xb, &session.x, &layer.attn_norm, eps);

            // Q, K, V projections
            runner.matvec(&mut session.q, &layer.wq, &session.xb);
            runner.matvec(&mut session.k, &layer.wk, &session.xb);
            runner.matvec(&mut session.v, &layer.wv, &session.xb);

            // RoPE on Q and K
            apply_rope(&mut session.q, n_heads, head_dim, rope_dim, pos, freq_base);
            apply_rope(
                &mut session.k,
                n_kv_heads,
                head_dim,
                rope_dim,
                pos,
                freq_base,
            );

            // Store K and V into KV cache at [layer_idx][pos]
            let layer_base = layer_idx * session.max_seq_len * kv_dim;
            let cache_off = layer_base + pos * kv_dim;
            session.key_cache[cache_off..cache_off + kv_dim].copy_from_slice(&session.k);
            session.val_cache[cache_off..cache_off + kv_dim].copy_from_slice(&session.v);

            // Multi-head / Grouped-query causal self-attention
            for h in 0..n_heads {
                let q_head = &session.q[h * head_dim..(h + 1) * head_dim];
                let att_head =
                    &mut session.att[h * session.max_seq_len..h * session.max_seq_len + pos + 1];
                let kv_h = h / kv_mul;

                for (t, att_slot) in att_head.iter_mut().enumerate() {
                    let k_off = layer_base + t * kv_dim + kv_h * head_dim;
                    let k_head = &session.key_cache[k_off..k_off + head_dim];
                    let mut score = 0.0f32;
                    for i in 0..head_dim {
                        score += q_head[i] * k_head[i];
                    }
                    *att_slot = score * inv_sqrt_hd;
                }

                softmax_in_place(att_head);

                let out_head = &mut session.xb[h * head_dim..(h + 1) * head_dim];
                out_head.fill(0.0);
                for (t, &w) in att_head.iter().enumerate() {
                    let v_off = layer_base + t * kv_dim + kv_h * head_dim;
                    let v_head = &session.val_cache[v_off..v_off + head_dim];
                    for i in 0..head_dim {
                        out_head[i] += w * v_head[i];
                    }
                }
            }

            // Output projection + residual
            runner.matvec(&mut session.xb2, &layer.wo, &session.xb);
            for i in 0..dim {
                session.x[i] += session.xb2[i];
            }

            // FFN RMSNorm
            rmsnorm(&mut session.xb, &session.x, &layer.ffn_norm, eps);

            // SwiGLU: silu(gate(xb)) * up(xb) -> down
            runner.matvec(&mut session.hb, &layer.w_gate, &session.xb);
            runner.matvec(&mut session.hb2, &layer.w_up, &session.xb);
            for i in 0..hidden {
                session.hb[i] = silu_f32(session.hb[i]) * session.hb2[i];
            }
            runner.matvec(&mut session.xb, &layer.w_down, &session.hb);

            // Residual
            for i in 0..dim {
                session.x[i] += session.xb[i];
            }
        }

        // 3. Final RMSNorm + LM head
        rmsnorm(&mut session.xb, &session.x, &self.output_norm, eps);
        let head_w = self.output_weight.as_ref().unwrap_or(&self.token_embd);
        runner.matvec(&mut session.logits, head_w, &session.xb);

        session.pos = pos + 1;
        Ok(&session.logits)
    }

    /// Prefill a non-empty prompt slice using the default single-threaded scalar runner.
    pub fn prefill<'s>(
        &self,
        session: &'s mut LlamaSession,
        tokens: &[u32],
    ) -> Result<&'s [f32], EngineError> {
        let runner = SingleThreadRunner::new(KernelBackend::Scalar);
        self.prefill_with(session, tokens, &runner)
    }

    /// Prefill a non-empty prompt slice into `session` using `runner`, returning the last token's logits.
    pub fn prefill_with<'s>(
        &self,
        session: &'s mut LlamaSession,
        tokens: &[u32],
        runner: &dyn MatvecRunner,
    ) -> Result<&'s [f32], EngineError> {
        if tokens.is_empty() {
            return Err(EngineError::InvalidArgument(String::from(
                "prefill requires at least one token",
            )));
        }
        if session.pos + tokens.len() > session.max_seq_len {
            return Err(EngineError::InvalidArgument(format!(
                "prefill length {} from pos {} exceeds max_seq_len {}",
                tokens.len(),
                session.pos,
                session.max_seq_len
            )));
        }
        for &tok in tokens {
            self.forward_token_with(session, tok, runner)?;
        }
        Ok(&session.logits)
    }

    /// Full-sequence uncached causal forward pass (independent reference for KV-cache equivalence).
    ///
    /// Returns logits for the final token in `tokens`.
    pub fn forward_uncached(&self, tokens: &[u32]) -> Result<Vec<f32>, EngineError> {
        let all = self.forward_uncached_all(tokens)?;
        let vocab = self.config.vocab_size;
        let last_start = (tokens.len() - 1) * vocab;
        Ok(all[last_start..last_start + vocab].to_vec())
    }

    /// Full-sequence uncached causal forward pass returning all `[seq_len, vocab_size]` logits
    /// using the default scalar runner.
    pub fn forward_uncached_all(&self, tokens: &[u32]) -> Result<Vec<f32>, EngineError> {
        let runner = SingleThreadRunner::new(KernelBackend::Scalar);
        self.forward_uncached_all_with(tokens, &runner)
    }

    /// Full-sequence uncached causal forward pass returning all `[seq_len, vocab_size]` logits
    /// using an explicit `MatvecRunner`.
    pub fn forward_uncached_all_with(
        &self,
        tokens: &[u32],
        runner: &dyn MatvecRunner,
    ) -> Result<Vec<f32>, EngineError> {
        if tokens.is_empty() {
            return Err(EngineError::InvalidArgument(String::from(
                "forward_uncached requires at least one token",
            )));
        }
        let seq_len = tokens.len();
        if seq_len > self.config.context_length {
            return Err(EngineError::InvalidArgument(format!(
                "sequence length {seq_len} exceeds context_length {}",
                self.config.context_length
            )));
        }

        let dim = self.config.embedding_length;
        let kv_dim = self.config.kv_dim();
        let hidden = self.config.feed_forward_length;
        let n_heads = self.config.attention_head_count;
        let n_kv_heads = self.config.attention_head_count_kv;
        let head_dim = self.config.head_dim();
        let kv_mul = n_heads / n_kv_heads;
        let eps = self.config.rms_norm_eps;
        let rope_dim = self.config.rope_dimension_count;
        let freq_base = self.config.rope_freq_base;
        let inv_sqrt_hd = 1.0 / sqrt_f32(head_dim as f32);

        let mut x = vec![0.0f32; seq_len * dim];
        for (t, &tok) in tokens.iter().enumerate() {
            let tid = tok as usize;
            if tid >= self.config.vocab_size {
                return Err(EngineError::InvalidArgument(format!(
                    "token_id {tok} out of range for vocab_size {}",
                    self.config.vocab_size
                )));
            }
            self.token_embd
                .copy_row_f32(tid, &mut x[t * dim..(t + 1) * dim]);
        }

        let mut xb = vec![0.0f32; seq_len * dim];
        let mut q_all = vec![0.0f32; seq_len * dim];
        let mut k_all = vec![0.0f32; seq_len * kv_dim];
        let mut v_all = vec![0.0f32; seq_len * kv_dim];
        let mut attn_out = vec![0.0f32; seq_len * dim];
        let mut scores = vec![0.0f32; seq_len];
        let mut tmp_dim = vec![0.0f32; dim];
        let mut hb = vec![0.0f32; hidden];
        let mut hb2 = vec![0.0f32; hidden];

        for layer in &self.layers {
            for t in 0..seq_len {
                rmsnorm(
                    &mut xb[t * dim..(t + 1) * dim],
                    &x[t * dim..(t + 1) * dim],
                    &layer.attn_norm,
                    eps,
                );
                let xb_t = &xb[t * dim..(t + 1) * dim];
                let q_t = &mut q_all[t * dim..(t + 1) * dim];
                let k_t = &mut k_all[t * kv_dim..(t + 1) * kv_dim];
                let v_t = &mut v_all[t * kv_dim..(t + 1) * kv_dim];
                runner.matvec(q_t, &layer.wq, xb_t);
                runner.matvec(k_t, &layer.wk, xb_t);
                runner.matvec(v_t, &layer.wv, xb_t);
                apply_rope(q_t, n_heads, head_dim, rope_dim, t, freq_base);
                apply_rope(k_t, n_kv_heads, head_dim, rope_dim, t, freq_base);
            }

            attn_out.fill(0.0);
            for t in 0..seq_len {
                for h in 0..n_heads {
                    let q_h = &q_all[t * dim + h * head_dim..t * dim + (h + 1) * head_dim];
                    let kv_h = h / kv_mul;
                    let causal_scores = &mut scores[..=t];
                    for (s, slot) in causal_scores.iter_mut().enumerate() {
                        let k_h = &k_all
                            [s * kv_dim + kv_h * head_dim..s * kv_dim + (kv_h + 1) * head_dim];
                        let mut dot = 0.0f32;
                        for i in 0..head_dim {
                            dot += q_h[i] * k_h[i];
                        }
                        *slot = dot * inv_sqrt_hd;
                    }
                    softmax_in_place(causal_scores);

                    let out_h = &mut attn_out[t * dim + h * head_dim..t * dim + (h + 1) * head_dim];
                    for (s, &w) in causal_scores.iter().enumerate() {
                        let v_h = &v_all
                            [s * kv_dim + kv_h * head_dim..s * kv_dim + (kv_h + 1) * head_dim];
                        for i in 0..head_dim {
                            out_h[i] += w * v_h[i];
                        }
                    }
                }
            }

            for t in 0..seq_len {
                runner.matvec(&mut tmp_dim, &layer.wo, &attn_out[t * dim..(t + 1) * dim]);
                for i in 0..dim {
                    x[t * dim + i] += tmp_dim[i];
                }
                rmsnorm(
                    &mut xb[t * dim..(t + 1) * dim],
                    &x[t * dim..(t + 1) * dim],
                    &layer.ffn_norm,
                    eps,
                );
                let xb_t = &xb[t * dim..(t + 1) * dim];
                runner.matvec(&mut hb, &layer.w_gate, xb_t);
                runner.matvec(&mut hb2, &layer.w_up, xb_t);
                for i in 0..hidden {
                    hb[i] = silu_f32(hb[i]) * hb2[i];
                }
                runner.matvec(&mut tmp_dim, &layer.w_down, &hb);
                for i in 0..dim {
                    x[t * dim + i] += tmp_dim[i];
                }
            }
        }

        let vocab = self.config.vocab_size;
        let head_w = self.output_weight.as_ref().unwrap_or(&self.token_embd);
        let mut all_logits = vec![0.0f32; seq_len * vocab];
        for t in 0..seq_len {
            rmsnorm(
                &mut tmp_dim,
                &x[t * dim..(t + 1) * dim],
                &self.output_norm,
                eps,
            );
            runner.matvec(
                &mut all_logits[t * vocab..(t + 1) * vocab],
                head_w,
                &tmp_dim,
            );
        }
        Ok(all_logits)
    }

    /// Greedy autoregressive generation using the default single-threaded scalar runner.
    pub fn generate_greedy(
        &self,
        session: &mut LlamaSession,
        prompt_tokens: &[u32],
        max_new_tokens: usize,
        stop_on_eos: bool,
        record_logits: bool,
    ) -> Result<GenerateOutput, EngineError> {
        let runner = SingleThreadRunner::new(KernelBackend::Scalar);
        self.generate_greedy_with(
            session,
            prompt_tokens,
            max_new_tokens,
            stop_on_eos,
            record_logits,
            &runner,
        )
    }

    /// Greedy autoregressive generation using an explicit `MatvecRunner`.
    pub fn generate_greedy_with(
        &self,
        session: &mut LlamaSession,
        prompt_tokens: &[u32],
        max_new_tokens: usize,
        stop_on_eos: bool,
        record_logits: bool,
        runner: &dyn MatvecRunner,
    ) -> Result<GenerateOutput, EngineError> {
        session.reset();
        let mut step_logits = Vec::new();
        let logits = self.prefill_with(session, prompt_tokens, runner)?;
        if record_logits {
            step_logits.push(logits.to_vec());
        }

        let mut generated = Vec::with_capacity(max_new_tokens);
        if max_new_tokens == 0 {
            return Ok(GenerateOutput {
                prompt_tokens: prompt_tokens.to_vec(),
                generated_tokens: generated,
                step_logits,
            });
        }

        let mut next = argmax_logit(session.logits())?;
        for step in 0..max_new_tokens {
            if stop_on_eos && Some(next) == self.tokenizer.eos_token_id {
                break;
            }
            generated.push(next);
            if step + 1 == max_new_tokens || session.pos >= session.max_seq_len {
                break;
            }
            let logits = self.forward_token_with(session, next, runner)?;
            if record_logits {
                step_logits.push(logits.to_vec());
            }
            next = argmax_logit(session.logits())?;
        }

        Ok(GenerateOutput {
            prompt_tokens: prompt_tokens.to_vec(),
            generated_tokens: generated,
            step_logits,
        })
    }
}

/// RMSNorm: `out[i] = x[i] / sqrt(mean(x^2) + eps) * weight[i]`.
pub fn rmsnorm(out: &mut [f32], x: &[f32], weight: &[f32], eps: f32) {
    let n = x.len();
    let mut ss = 0.0f32;
    for &v in x {
        ss += v * v;
    }
    let inv_rms = 1.0 / sqrt_f32(ss / (n as f32) + eps);
    for i in 0..n {
        out[i] = x[i] * inv_rms * weight[i];
    }
}

/// Matrix-vector product `out = W * x` where `W` is row-major `[rows, cols]`.
pub fn matmul_vec(out: &mut [f32], w: &[f32], x: &[f32], rows: usize, cols: usize) {
    for (r, out_slot) in out.iter_mut().enumerate().take(rows) {
        let row = &w[r * cols..(r + 1) * cols];
        let mut sum = 0.0f32;
        for c in 0..cols {
            sum += row[c] * x[c];
        }
        *out_slot = sum;
    }
}

/// Apply GGML norm-style (adjacent pair) Rotary Position Embeddings in place.
pub fn apply_rope(
    vec: &mut [f32],
    n_heads: usize,
    head_dim: usize,
    rope_dim: usize,
    pos: usize,
    freq_base: f32,
) {
    let pos_f = pos as f64;
    let base_f = f64::from(freq_base);
    let rdim_f = rope_dim as f64;

    for i in (0..rope_dim).step_by(2) {
        let freq = pow_f64(base_f, -(i as f64) / rdim_f);
        let angle = pos_f * freq;
        let (sin_a, cos_a) = sin_cos_f64(angle);
        let s = sin_a as f32;
        let c = cos_a as f32;
        for h in 0..n_heads {
            let base = h * head_dim + i;
            let x0 = vec[base];
            let x1 = vec[base + 1];
            vec[base] = x0 * c - x1 * s;
            vec[base + 1] = x0 * s + x1 * c;
        }
    }
}

/// Numerically stable in-place softmax.
pub fn softmax_in_place(x: &mut [f32]) {
    if x.is_empty() {
        return;
    }
    let mut max_val = x[0];
    for &v in &x[1..] {
        if v > max_val {
            max_val = v;
        }
    }
    let mut sum = 0.0f32;
    for v in x.iter_mut() {
        *v = exp_f32(*v - max_val);
        sum += *v;
    }
    let inv = 1.0 / sum;
    for v in x.iter_mut() {
        *v *= inv;
    }
}

/// Greedy argmax over a non-empty logit slice (rejects NaN).
pub fn argmax_logit(logits: &[f32]) -> Result<u32, EngineError> {
    if logits.is_empty() {
        return Err(EngineError::InvalidArgument(String::from(
            "argmax_logit called on empty slice",
        )));
    }
    let mut best_idx = 0usize;
    let mut best_val = logits[0];
    if best_val.is_nan() {
        return Err(EngineError::InvalidArgument(String::from(
            "NaN encountered in logits",
        )));
    }
    for (i, &v) in logits.iter().enumerate().skip(1) {
        if v.is_nan() {
            return Err(EngineError::InvalidArgument(String::from(
                "NaN encountered in logits",
            )));
        }
        if v > best_val {
            best_val = v;
            best_idx = i;
        }
    }
    u32::try_from(best_idx).map_err(|_| EngineError::Overflow("argmax_logit index"))
}

/// Deterministic top-k temperature sampler using xorshift64* PRNG.
pub fn sample_top_k(
    logits: &[f32],
    temperature: f32,
    top_k: usize,
    rng_state: &mut u64,
) -> Result<u32, EngineError> {
    if logits.is_empty() {
        return Err(EngineError::InvalidArgument(String::from(
            "sample_top_k called on empty slice",
        )));
    }
    if temperature <= 0.0 || top_k <= 1 {
        return argmax_logit(logits);
    }

    let k = top_k.min(logits.len());
    let mut pairs: Vec<(usize, f32)> = logits.iter().copied().enumerate().collect();
    pairs.sort_by(|a, b| b.1.total_cmp(&a.1));
    pairs.truncate(k);

    let max_l = pairs[0].1;
    let mut probs: Vec<f32> = Vec::with_capacity(k);
    let mut sum = 0.0f32;
    for &(_, l) in &pairs {
        let p = exp_f32((l - max_l) / temperature);
        probs.push(p);
        sum += p;
    }

    // xorshift64*
    let mut s = if *rng_state == 0 {
        0x9E37_79B9_7F4A_7C15
    } else {
        *rng_state
    };
    s ^= s >> 12;
    s ^= s << 25;
    s ^= s >> 27;
    *rng_state = s;
    let r_u64 = s.wrapping_mul(0x2545_F491_4F6C_DD1D);
    let u = ((r_u64 >> 40) as f32) / ((1u32 << 24) as f32);
    let target = u * sum;

    let mut cdf = 0.0f32;
    for (idx, &p) in probs.iter().enumerate() {
        cdf += p;
        if cdf >= target {
            return u32::try_from(pairs[idx].0).map_err(|_| EngineError::Overflow("sample_top_k"));
        }
    }
    u32::try_from(pairs[k - 1].0).map_err(|_| EngineError::Overflow("sample_top_k"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rmsnorm_matches_analytic_formula() {
        let x = [3.0f32, 4.0];
        let w = [2.0f32, 0.5];
        let mut out = [0.0f32; 2];
        // mean(x^2) = (9 + 16)/2 = 12.5, sqrt(12.5) = 3.5355339
        rmsnorm(&mut out, &x, &w, 0.0);
        let rms = sqrt_f32(12.5);
        assert!((out[0] - (3.0 / rms) * 2.0).abs() < 1e-6);
        assert!((out[1] - (4.0 / rms) * 0.5).abs() < 1e-6);
    }

    #[test]
    fn rope_preserves_vector_norm_and_is_identity_at_pos_zero() {
        let orig = [1.0f32, 2.0, -3.0, 4.0];
        let mut v0 = orig;
        apply_rope(&mut v0, 1, 4, 4, 0, 10_000.0);
        for (a, b) in v0.iter().zip(orig.iter()) {
            assert!((a - b).abs() < 1e-6);
        }

        let mut v5 = orig;
        apply_rope(&mut v5, 1, 4, 4, 5, 10_000.0);
        let norm_orig: f32 = orig.iter().map(|x| x * x).sum();
        let norm_rot: f32 = v5.iter().map(|x| x * x).sum();
        assert!((norm_orig - norm_rot).abs() < 1e-5);
    }

    #[test]
    fn softmax_sums_to_one_and_is_shift_invariant() {
        let mut a = [1.0f32, 2.0, 3.0];
        let mut b = [1001.0f32, 1002.0, 1003.0];
        softmax_in_place(&mut a);
        softmax_in_place(&mut b);
        let sum: f32 = a.iter().sum();
        assert!((sum - 1.0).abs() < 1e-6);
        for (x, y) in a.iter().zip(b.iter()) {
            assert!((x - y).abs() < 1e-6);
        }
    }

    #[test]
    fn silu_and_top_k_behave_deterministically() {
        assert!((silu_f32(0.0) - 0.0).abs() < 1e-6);
        assert!(silu_f32(2.0) > 1.7 && silu_f32(2.0) < 1.8);

        let logits = [0.1f32, 2.5, 1.9, -0.5];
        assert_eq!(argmax_logit(&logits).unwrap(), 1);
        let mut s1 = 42u64;
        let mut s2 = 42u64;
        assert_eq!(
            sample_top_k(&logits, 0.8, 3, &mut s1).unwrap(),
            sample_top_k(&logits, 0.8, 3, &mut s2).unwrap()
        );
    }
}
