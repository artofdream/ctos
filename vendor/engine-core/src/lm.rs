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
use crate::math::{exp_f32, pow_f64, silu_f32, sqrt_f32};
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

/// Incremental generation state: a [`LlamaSession`] (KV cache + scratch) plus the
/// exact token IDs currently stored in that KV cache.
///
/// Unlike [`LlamaModel::generate_greedy`], which resets the session before every
/// prompt, the methods on this type never reset implicitly. Tokens are appended at
/// [`LmSession::pos`], so a multi-turn conversation can keep its cache across turns.
/// The recorded token list lets callers compare an incremental run with a fresh
/// prefill of the same sequence (see [`LmSession::tokens`]).
#[derive(Debug, Clone)]
pub struct LmSession {
    inner: LlamaSession,
    tokens: Vec<u32>,
}

impl LmSession {
    /// Number of tokens currently stored in the KV cache (the next position to write).
    pub fn pos(&self) -> usize {
        self.inner.len()
    }

    /// `true` when no token has been written since the last [`LmSession::reset`].
    pub fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    /// KV-cache capacity in tokens.
    pub fn max_seq_len(&self) -> usize {
        self.inner.max_seq_len()
    }

    /// Free KV-cache positions (`max_seq_len - pos`).
    pub fn remaining(&self) -> usize {
        self.inner.max_seq_len() - self.inner.len()
    }

    /// Token IDs currently stored in the KV cache, in position order.
    pub fn tokens(&self) -> &[u32] {
        &self.tokens
    }

    /// Logits produced by the most recent token written (zeros before any token).
    pub fn logits(&self) -> &[f32] {
        &self.inner.logits
    }

    /// Clear the KV-cache position and the recorded tokens without deallocating buffers.
    pub fn reset(&mut self) {
        self.inner.reset();
        self.tokens.clear();
    }

    /// Roll the cache back to its first `new_len` tokens (later positions are overwritten
    /// by subsequent writes).
    pub fn truncate(&mut self, new_len: usize) -> Result<(), EngineError> {
        self.inner.truncate(new_len)?;
        self.tokens.truncate(new_len);
        Ok(())
    }

    /// Borrow the underlying [`LlamaSession`].
    pub fn llama_session(&self) -> &LlamaSession {
        &self.inner
    }

    /// Mutably borrow the underlying [`LlamaSession`].
    ///
    /// Writes made directly through it are not reflected in [`LmSession::tokens`];
    /// prefer [`LlamaModel::prefill_tokens`] and [`LlamaModel::step_token`].
    pub fn llama_session_mut(&mut self) -> &mut LlamaSession {
        &mut self.inner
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
        self.forward_token_inner(session, token_id, runner, true)?;
        Ok(&session.logits)
    }

    fn forward_token_inner(
        &self,
        session: &mut LlamaSession,
        token_id: u32,
        runner: &dyn MatvecRunner,
        compute_logits: bool,
    ) -> Result<(), EngineError> {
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
                    let score = ggml_vec_dot_f32(q_head, k_head);
                    *att_slot = score * inv_sqrt_hd;
                }

                softmax_in_place(att_head);

                let out_head = &mut session.xb[h * head_dim..(h + 1) * head_dim];
                ggml_kqv_weighted_sum(
                    out_head,
                    att_head,
                    &session.val_cache,
                    layer_base,
                    kv_dim,
                    kv_h,
                    head_dim,
                );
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
            crate::math::silu_mul_in_place(&mut session.hb, &session.hb2);
            runner.matvec(&mut session.xb, &layer.w_down, &session.hb);

            // Residual
            for i in 0..dim {
                session.x[i] += session.xb[i];
            }
        }

        // 3. Final RMSNorm + LM head (skipped for non-final prompt tokens during prefill)
        if compute_logits {
            rmsnorm(&mut session.xb, &session.x, &self.output_norm, eps);
            let head_w = self.output_weight.as_ref().unwrap_or(&self.token_embd);
            runner.matvec(&mut session.logits, head_w, &session.xb);
        }

        session.pos = pos + 1;
        Ok(())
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
        let last = tokens.len() - 1;
        for (idx, &tok) in tokens.iter().enumerate() {
            self.forward_token_inner(session, tok, runner, idx == last)?;
        }
        Ok(&session.logits)
    }

    /// Allocate an incremental [`LmSession`] (KV cache + scratch + recorded tokens).
    pub fn new_lm_session(&self, max_seq_len: Option<usize>) -> Result<LmSession, EngineError> {
        Ok(LmSession {
            inner: self.new_session(max_seq_len)?,
            tokens: Vec::new(),
        })
    }

    /// Append `tokens` to the KV cache starting at `session.pos()` without resetting it.
    ///
    /// The LM head is evaluated only for the final token, exactly as in single-turn
    /// [`LlamaModel::prefill_with`]; returns that final token's logits. Each position is
    /// computed from the same cached keys and values regardless of how the sequence was
    /// split into calls, so appending `a` and then `b` yields bit-identical logits to
    /// prefilling `a + b` into a fresh session.
    ///
    /// Returns an error if `tokens` is empty or if the tokens do not fit in the remaining
    /// context. The length check runs before any token is written, so the session is
    /// unchanged on that error.
    pub fn prefill_tokens<'s>(
        &self,
        session: &'s mut LmSession,
        tokens: &[u32],
        runner: &dyn MatvecRunner,
    ) -> Result<&'s [f32], EngineError> {
        self.prefill_with(&mut session.inner, tokens, runner)?;
        session.tokens.extend_from_slice(tokens);
        Ok(&session.inner.logits)
    }

    /// Feed one token at `session.pos()` (decode step), append it to the KV cache, and
    /// return the resulting logits.
    pub fn step_token<'s>(
        &self,
        session: &'s mut LmSession,
        token_id: u32,
        runner: &dyn MatvecRunner,
    ) -> Result<&'s [f32], EngineError> {
        self.forward_token_with(&mut session.inner, token_id, runner)?;
        session.tokens.push(token_id);
        Ok(&session.inner.logits)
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
                        let dot = ggml_vec_dot_f32(q_h, k_h);
                        *slot = dot * inv_sqrt_hd;
                    }
                    softmax_in_place(causal_scores);

                    let out_h = &mut attn_out[t * dim + h * head_dim..t * dim + (h + 1) * head_dim];
                    ggml_kqv_weighted_sum(out_h, causal_scores, &v_all, 0, kv_dim, kv_h, head_dim);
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

    /// Autoregressive generation with configurable temperature / top-k / top-p sampling
    /// and an explicit `MatvecRunner`.
    #[allow(clippy::too_many_arguments)]
    pub fn generate_with_sampling_and_runner(
        &self,
        session: &mut LlamaSession,
        prompt_tokens: &[u32],
        max_new_tokens: usize,
        stop_on_eos: bool,
        record_logits: bool,
        sampling: &SamplingParams,
        rng: &mut SplitMix64,
        runner: &dyn MatvecRunner,
    ) -> Result<GenerateOutput, EngineError> {
        sampling.validate()?;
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

        let mut next = sample_token(session.logits(), sampling, rng)?;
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
            next = sample_token(session.logits(), sampling, rng)?;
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
    // ggml (llama.cpp) accumulates the RMS sum of squares in `ggml_float`,
    // which is `double`, then converts the mean back to `f32`.
    let mut ss = 0.0f64;
    for &v in x {
        ss += f64::from(v * v);
    }
    let mean = (ss / (n as f64)) as f32;
    let inv_rms = 1.0 / sqrt_f32(mean + eps);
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

/// Weighted sum of value heads matching llama.cpp tinyBLAS f32 GEMM on AVX-512:
/// the reduction runs over cached positions in 16 lanes (`lane = t % 16`), each
/// lane uses fused multiply-add, and `_mm512_reduce_add_ps` folds the lanes.
fn ggml_kqv_weighted_sum(
    out_head: &mut [f32],
    weights: &[f32],
    values: &[f32],
    layer_base: usize,
    kv_dim: usize,
    kv_h: usize,
    head_dim: usize,
) {
    #[cfg(target_arch = "x86_64")]
    if crate::quant::x86_avx2_fma_supported() {
        // SAFETY: x86_avx2_fma_supported() verified CPUID AVX2 + FMA + OSXSAVE/XCR0.
        unsafe {
            ggml_kqv_weighted_sum_avx2(
                out_head, weights, values, layer_base, kv_dim, kv_h, head_dim,
            );
        }
        return;
    }
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    {
        // SAFETY: NEON is statically enabled by target_feature = "neon".
        unsafe {
            ggml_kqv_weighted_sum_neon(
                out_head, weights, values, layer_base, kv_dim, kv_h, head_dim,
            );
        }
        return;
    }
    #[allow(unreachable_code)]
    for i in 0..head_dim {
        let mut lanes = [0.0f32; 16];
        for (t, &w) in weights.iter().enumerate() {
            let v = values[layer_base + t * kv_dim + kv_h * head_dim + i];
            lanes[t % 16] = crate::quant::fma_f32(v, w, lanes[t % 16]);
        }
        let mut y8 = [0.0f32; 8];
        for l in 0..8 {
            y8[l] = lanes[l] + lanes[l + 8];
        }
        let mut x4 = [0.0f32; 4];
        for l in 0..4 {
            x4[l] = y8[l] + y8[l + 4];
        }
        let p0 = x4[0] + x4[2];
        let p1 = x4[1] + x4[3];
        out_head[i] = p0 + p1;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn ggml_kqv_weighted_sum_avx2(
    out_head: &mut [f32],
    weights: &[f32],
    values: &[f32],
    layer_base: usize,
    kv_dim: usize,
    kv_h: usize,
    head_dim: usize,
) {
    use core::arch::x86_64::*;
    let head_off = layer_base + kv_h * head_dim;
    let mut i = 0usize;
    while i + 8 <= head_dim {
        let mut lanes = [_mm256_setzero_ps(); 16];
        for (t, &w) in weights.iter().enumerate() {
            let v = unsafe { _mm256_loadu_ps(values.as_ptr().add(head_off + t * kv_dim + i)) };
            let wv = _mm256_set1_ps(w);
            let idx = t & 15;
            lanes[idx] = _mm256_fmadd_ps(v, wv, lanes[idx]);
        }
        let y0 = _mm256_add_ps(lanes[0], lanes[8]);
        let y1 = _mm256_add_ps(lanes[1], lanes[9]);
        let y2 = _mm256_add_ps(lanes[2], lanes[10]);
        let y3 = _mm256_add_ps(lanes[3], lanes[11]);
        let y4 = _mm256_add_ps(lanes[4], lanes[12]);
        let y5 = _mm256_add_ps(lanes[5], lanes[13]);
        let y6 = _mm256_add_ps(lanes[6], lanes[14]);
        let y7 = _mm256_add_ps(lanes[7], lanes[15]);
        let x0 = _mm256_add_ps(y0, y4);
        let x1 = _mm256_add_ps(y1, y5);
        let x2 = _mm256_add_ps(y2, y6);
        let x3 = _mm256_add_ps(y3, y7);
        let p0 = _mm256_add_ps(x0, x2);
        let p1 = _mm256_add_ps(x1, x3);
        let res = _mm256_add_ps(p0, p1);
        unsafe { _mm256_storeu_ps(out_head.as_mut_ptr().add(i), res) };
        i += 8;
    }
    while i < head_dim {
        let mut lanes = [0.0f32; 16];
        for (t, &w) in weights.iter().enumerate() {
            let v = values[head_off + t * kv_dim + i];
            lanes[t & 15] = unsafe { crate::math::fma_ss_x86(v, w, lanes[t & 15]) };
        }
        let mut y8 = [0.0f32; 8];
        for l in 0..8 {
            y8[l] = lanes[l] + lanes[l + 8];
        }
        let mut x4 = [0.0f32; 4];
        for l in 0..4 {
            x4[l] = y8[l] + y8[l + 4];
        }
        out_head[i] = (x4[0] + x4[2]) + (x4[1] + x4[3]);
        i += 1;
    }
}

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[target_feature(enable = "neon")]
unsafe fn ggml_kqv_weighted_sum_neon(
    out_head: &mut [f32],
    weights: &[f32],
    values: &[f32],
    layer_base: usize,
    kv_dim: usize,
    kv_h: usize,
    head_dim: usize,
) {
    use core::arch::aarch64::*;
    let head_off = layer_base + kv_h * head_dim;
    let mut i = 0usize;
    while i + 4 <= head_dim {
        let mut lanes = [vdupq_n_f32(0.0); 16];
        for (t, &w) in weights.iter().enumerate() {
            let v = unsafe { vld1q_f32(values.as_ptr().add(head_off + t * kv_dim + i)) };
            let wv = vdupq_n_f32(w);
            let idx = t & 15;
            lanes[idx] = vfmaq_f32(lanes[idx], v, wv);
        }
        let y0 = vaddq_f32(lanes[0], lanes[8]);
        let y1 = vaddq_f32(lanes[1], lanes[9]);
        let y2 = vaddq_f32(lanes[2], lanes[10]);
        let y3 = vaddq_f32(lanes[3], lanes[11]);
        let y4 = vaddq_f32(lanes[4], lanes[12]);
        let y5 = vaddq_f32(lanes[5], lanes[13]);
        let y6 = vaddq_f32(lanes[6], lanes[14]);
        let y7 = vaddq_f32(lanes[7], lanes[15]);
        let x0 = vaddq_f32(y0, y4);
        let x1 = vaddq_f32(y1, y5);
        let x2 = vaddq_f32(y2, y6);
        let x3 = vaddq_f32(y3, y7);
        let p0 = vaddq_f32(x0, x2);
        let p1 = vaddq_f32(x1, x3);
        let res = vaddq_f32(p0, p1);
        unsafe { vst1q_f32(out_head.as_mut_ptr().add(i), res) };
        i += 4;
    }
    while i < head_dim {
        let mut lanes = [0.0f32; 16];
        for (t, &w) in weights.iter().enumerate() {
            let v = values[head_off + t * kv_dim + i];
            lanes[t & 15] = crate::quant::fma_f32(v, w, lanes[t & 15]);
        }
        let mut y8 = [0.0f32; 8];
        for l in 0..8 {
            y8[l] = lanes[l] + lanes[l + 8];
        }
        let mut x4 = [0.0f32; 4];
        for l in 0..4 {
            x4[l] = y8[l] + y8[l + 4];
        }
        out_head[i] = (x4[0] + x4[2]) + (x4[1] + x4[3]);
        i += 1;
    }
}

/// Dot product matching ggml `ggml_vec_dot_f32` on the AVX-512 CPU backend.
fn ggml_vec_dot_f32(x: &[f32], y: &[f32]) -> f32 {
    let n = x.len();
    debug_assert_eq!(n, y.len());
    #[cfg(target_arch = "x86_64")]
    if crate::quant::x86_avx2_fma_supported() {
        // SAFETY: x86_avx2_fma_supported() verified CPUID AVX2 + FMA + OSXSAVE/XCR0.
        return unsafe { ggml_vec_dot_f32_avx2(x, y) };
    }
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    {
        // SAFETY: NEON is statically enabled by target_feature = "neon".
        return unsafe { ggml_vec_dot_f32_neon(x, y) };
    }
    #[allow(unreachable_code)]
    let np = n & !63;
    let mut sum = 0.0f32;
    if np > 0 {
        let mut acc = [[0.0f32; 16]; 4];
        let mut i = 0;
        while i < np {
            for (j, acc_j) in acc.iter_mut().enumerate() {
                for (l, a) in acc_j.iter_mut().enumerate() {
                    let idx = i + j * 16 + l;
                    *a = crate::quant::fma_f32(x[idx], y[idx], *a);
                }
            }
            i += 64;
        }
        let mut z = [0.0f32; 16];
        for l in 0..16 {
            let z0 = acc[0][l] + acc[2][l];
            let z1 = acc[3][l] + acc[1][l];
            z[l] = z0 + z1;
        }
        let mut y8 = [0.0f32; 8];
        for l in 0..8 {
            y8[l] = z[l] + z[l + 8];
        }
        let mut x4 = [0.0f32; 4];
        for l in 0..4 {
            x4[l] = y8[l] + y8[l + 4];
        }
        let p0 = x4[0] + x4[2];
        let p1 = x4[1] + x4[3];
        sum = p0 + p1;
    }
    let mut i = np;
    while i + 8 <= n {
        let mut p = [0.0f32; 8];
        for l in 0..8 {
            p[l] = x[i + l] * y[i + l];
        }
        let mut s = sum + p[0];
        s += p[1];
        s += p[2];
        s += p[3];
        s += p[4];
        s += p[5];
        s += p[6];
        s += p[7];
        sum = s;
        i += 8;
    }
    while i < n {
        sum = crate::quant::fma_f32(x[i], y[i], sum);
        i += 1;
    }
    sum
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn ggml_vec_dot_f32_avx2(x: &[f32], y: &[f32]) -> f32 {
    use core::arch::x86_64::*;
    let n = x.len();
    let np = n & !63;
    let mut sum = 0.0f32;
    if np > 0 {
        let mut lo = [_mm256_setzero_ps(); 4];
        let mut hi = [_mm256_setzero_ps(); 4];
        let xp = x.as_ptr();
        let yp = y.as_ptr();
        let mut i = 0usize;
        while i < np {
            for j in 0..4 {
                let off = i + j * 16;
                let vx0 = unsafe { _mm256_loadu_ps(xp.add(off)) };
                let vy0 = unsafe { _mm256_loadu_ps(yp.add(off)) };
                lo[j] = _mm256_fmadd_ps(vx0, vy0, lo[j]);
                let vx1 = unsafe { _mm256_loadu_ps(xp.add(off + 8)) };
                let vy1 = unsafe { _mm256_loadu_ps(yp.add(off + 8)) };
                hi[j] = _mm256_fmadd_ps(vx1, vy1, hi[j]);
            }
            i += 64;
        }
        let z_lo = _mm256_add_ps(_mm256_add_ps(lo[0], lo[2]), _mm256_add_ps(lo[3], lo[1]));
        let z_hi = _mm256_add_ps(_mm256_add_ps(hi[0], hi[2]), _mm256_add_ps(hi[3], hi[1]));
        let y8 = _mm256_add_ps(z_lo, z_hi);
        let x4 = _mm_add_ps(_mm256_castps256_ps128(y8), _mm256_extractf128_ps(y8, 1));
        let mut tmp = [0.0f32; 4];
        unsafe { _mm_storeu_ps(tmp.as_mut_ptr(), x4) };
        sum = (tmp[0] + tmp[2]) + (tmp[1] + tmp[3]);
    }
    let mut i = np;
    while i + 8 <= n {
        let mut s = sum + (x[i] * y[i]);
        s += x[i + 1] * y[i + 1];
        s += x[i + 2] * y[i + 2];
        s += x[i + 3] * y[i + 3];
        s += x[i + 4] * y[i + 4];
        s += x[i + 5] * y[i + 5];
        s += x[i + 6] * y[i + 6];
        s += x[i + 7] * y[i + 7];
        sum = s;
        i += 8;
    }
    while i < n {
        sum = unsafe { crate::math::fma_ss_x86(x[i], y[i], sum) };
        i += 1;
    }
    sum
}

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[target_feature(enable = "neon")]
unsafe fn ggml_vec_dot_f32_neon(x: &[f32], y: &[f32]) -> f32 {
    use core::arch::aarch64::*;
    let n = x.len();
    let np = n & !63;
    let mut sum = 0.0f32;
    if np > 0 {
        let mut acc = [[vdupq_n_f32(0.0); 4]; 4];
        let xp = x.as_ptr();
        let yp = y.as_ptr();
        let mut i = 0usize;
        while i < np {
            // Iterate the accumulators directly (instead of indexing `acc[j][k]`
            // with the loop counters) so the lanes stay in registers.
            for (j, acc_j) in acc.iter_mut().enumerate() {
                let base = i + j * 16;
                for (k, acc_jk) in acc_j.iter_mut().enumerate() {
                    let vx = unsafe { vld1q_f32(xp.add(base + k * 4)) };
                    let vy = unsafe { vld1q_f32(yp.add(base + k * 4)) };
                    *acc_jk = vfmaq_f32(*acc_jk, vx, vy);
                }
            }
            i += 64;
        }
        let mut z = [vdupq_n_f32(0.0); 4];
        for k in 0..4 {
            let z0 = vaddq_f32(acc[0][k], acc[2][k]);
            let z1 = vaddq_f32(acc[3][k], acc[1][k]);
            z[k] = vaddq_f32(z0, z1);
        }
        let y0 = vaddq_f32(z[0], z[2]);
        let y1 = vaddq_f32(z[1], z[3]);
        let x4 = vaddq_f32(y0, y1);
        let mut tmp = [0.0f32; 4];
        unsafe { vst1q_f32(tmp.as_mut_ptr(), x4) };
        sum = (tmp[0] + tmp[2]) + (tmp[1] + tmp[3]);
    }
    let mut i = np;
    while i + 8 <= n {
        let mut s = sum + (x[i] * y[i]);
        s += x[i + 1] * y[i + 1];
        s += x[i + 2] * y[i + 2];
        s += x[i + 3] * y[i + 3];
        s += x[i + 4] * y[i + 4];
        s += x[i + 5] * y[i + 5];
        s += x[i + 6] * y[i + 6];
        s += x[i + 7] * y[i + 7];
        sum = s;
        i += 8;
    }
    while i < n {
        sum = crate::quant::fma_f32(x[i], y[i], sum);
        i += 1;
    }
    sum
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
    // Match ggml RoPE cache: theta starts at the position and is multiplied by
    // theta_scale = powf(freq_base, -2/n_dims) in f32 for each pair. The rotation
    // itself is contracted to fused multiply-add, as in the ggml CPU kernel:
    //   x0' = x0*cos - x1*sin, x1' = x0*sin + x1*cos.
    let theta_scale = pow_f64(f64::from(freq_base), f64::from(-2.0f32 / rope_dim as f32)) as f32;
    let mut theta = pos as f32;

    for i in (0..rope_dim).step_by(2) {
        let (s, c) = crate::math::glibc_sincosf(theta);
        theta *= theta_scale;
        for h in 0..n_heads {
            let base = h * head_dim + i;
            let x0 = vec[base];
            let x1 = vec[base + 1];
            vec[base] = crate::quant::fma_f32(x0, c, -(x1 * s));
            vec[base + 1] = crate::quant::fma_f32(x0, s, x1 * c);
        }
    }
}

/// Numerically stable in-place softmax.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "fma")]
unsafe fn softmax_exp_x86_fma(x: &mut [f32], max_val: f32) {
    for v in x.iter_mut() {
        *v = unsafe { crate::math::ggml_expf_x86_fma(*v - max_val) };
    }
}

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
    #[cfg(target_arch = "x86_64")]
    if crate::quant::x86_fma_supported() {
        // SAFETY: x86_fma_supported() verified CPUID FMA support.
        unsafe { softmax_exp_x86_fma(x, max_val) };
    } else {
        for v in x.iter_mut() {
            *v = crate::math::ggml_expf(*v - max_val);
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    for v in x.iter_mut() {
        *v = crate::math::ggml_expf(*v - max_val);
    }
    // ggml accumulates the softmax denominator in double, but the llama.cpp
    // x86 CPU kernel adds the exponentials in 8-lane groups first: each group
    // is folded as ((a0+a4)+(a2+a6)) + ((a1+a5)+(a3+a7)), and the group sums
    // are added to the double total in order. Attention rows are padded with
    // masked positions whose exponential is zero, so a trailing partial group
    // is completed with zeros.
    let mut sum = 0.0f64;
    let n = x.len();
    let mut i = 0;
    while i < n {
        let mut g = [0.0f32; 8];
        let take = (n - i).min(8);
        g[..take].copy_from_slice(&x[i..i + take]);
        let l0 = g[0] + g[4];
        let l1 = g[1] + g[5];
        let l2 = g[2] + g[6];
        let l3 = g[3] + g[7];
        let h = (l0 + l2) + (l1 + l3);
        sum += f64::from(h);
        i += 8;
    }
    let inv = 1.0 / (sum as f32);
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

/// Small deterministic SplitMix64 PRNG (`no_std`, zero dependencies).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    /// Create a new generator from a 64-bit seed.
    pub const fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    /// Return the next pseudo-random `u64`.
    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Return a uniform floating-point sample in `[0.0, 1.0)`.
    pub fn next_f64_unit(&mut self) -> f64 {
        ((self.next_u64() >> 11) as f64) * (1.0 / ((1u64 << 53) as f64))
    }
}

/// Sampling parameters for autoregressive token selection.
///
/// Defaults to greedy decoding (`temperature = 0.0`, `top_k = 0`, `top_p = 1.0`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SamplingParams {
    /// Softmax temperature. `0.0` selects greedy argmax. Must be finite and `>= 0.0`.
    pub temperature: f32,
    /// Top-k cutoff (`0` disables top-k filtering; `1` is equivalent to greedy argmax).
    pub top_k: usize,
    /// Nucleus (top-p) cumulative probability threshold in `(0.0, 1.0]` (`1.0` disables top-p).
    pub top_p: f32,
}

impl Default for SamplingParams {
    fn default() -> Self {
        Self {
            temperature: 0.0,
            top_k: 0,
            top_p: 1.0,
        }
    }
}

impl SamplingParams {
    /// Validate parameter ranges.
    pub fn validate(&self) -> Result<(), EngineError> {
        if !self.temperature.is_finite() || self.temperature < 0.0 {
            return Err(EngineError::InvalidArgument(format!(
                "temperature must be finite and >= 0.0, got {}",
                self.temperature
            )));
        }
        if !self.top_p.is_finite() || self.top_p <= 0.0 || self.top_p > 1.0 {
            return Err(EngineError::InvalidArgument(format!(
                "top_p must be in (0.0, 1.0], got {}",
                self.top_p
            )));
        }
        Ok(())
    }

    /// Returns `true` when these parameters always pick the greedy argmax token.
    pub fn is_greedy(&self) -> bool {
        self.temperature == 0.0 || self.top_k == 1
    }
}

/// Select the next token ID from `logits` using temperature, top-k, and top-p (nucleus)
/// filtering with a deterministic `SplitMix64` PRNG.
///
/// When `params.temperature == 0.0` or `params.top_k == 1`, returns exact `argmax_logit(logits)`
/// without advancing `rng`.
pub fn sample_token(
    logits: &[f32],
    params: &SamplingParams,
    rng: &mut SplitMix64,
) -> Result<u32, EngineError> {
    params.validate()?;
    if logits.is_empty() {
        return Err(EngineError::InvalidArgument(String::from(
            "sample_token called on empty slice",
        )));
    }
    if params.is_greedy() {
        return argmax_logit(logits);
    }

    // Reject NaNs up front so sorting and softmax are well-defined.
    for &v in logits {
        if v.is_nan() {
            return Err(EngineError::InvalidArgument(String::from(
                "NaN encountered in logits",
            )));
        }
    }

    // Sort candidates descending by logit with deterministic tie-breaking by token ID ascending.
    let mut pairs: Vec<(usize, f32)> = logits.iter().copied().enumerate().collect();
    pairs.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    if params.top_k > 0 && params.top_k < pairs.len() {
        pairs.truncate(params.top_k);
    }

    let max_l = pairs[0].1;
    let inv_temp = 1.0 / params.temperature;
    let mut probs: Vec<f32> = Vec::with_capacity(pairs.len());
    let mut sum = 0.0f64;
    if max_l == f32::NEG_INFINITY {
        // Every logit is -inf (the slice is sorted descending): the softmax limit is
        // uniform over all candidates.
        probs.resize(pairs.len(), 1.0);
        sum = pairs.len() as f64;
    } else {
        for &(_, l) in &pairs {
            // `inv_temp` overflows to +inf for temperatures below ~2.9e-39; then
            // `0.0 * inf` would be NaN for the maximum logit(s). The limit as
            // temperature -> 0+ is exp(0) = 1 for logits tied at the maximum and 0
            // for every smaller logit.
            // Likewise `+inf - +inf` is NaN when several logits are +inf; every logit
            // tied at a +inf maximum gets scaled 0, and finite / -inf logits get -inf.
            let scaled = if l == max_l {
                0.0
            } else if max_l == f32::INFINITY {
                f32::NEG_INFINITY
            } else if inv_temp.is_finite() {
                (l - max_l) * inv_temp
            } else {
                f32::NEG_INFINITY
            };
            let p = exp_f32(scaled);
            probs.push(p);
            sum += f64::from(p);
        }
    }
    if sum <= 0.0 || !sum.is_finite() {
        return u32::try_from(pairs[0].0).map_err(|_| EngineError::Overflow("sample_token"));
    }

    // Apply nucleus (top-p) truncation while always retaining at least 1 token.
    let mut keep = probs.len();
    let mut kept_sum = sum;
    if params.top_p < 1.0 {
        let threshold = f64::from(params.top_p) * sum;
        let mut cum = 0.0f64;
        keep = 0;
        for &p in &probs {
            cum += f64::from(p);
            keep += 1;
            if cum >= threshold {
                break;
            }
        }
        kept_sum = cum;
    }

    let target = rng.next_f64_unit() * kept_sum;
    let mut cdf = 0.0f64;
    for (idx, &p) in probs[..keep].iter().enumerate() {
        cdf += f64::from(p);
        if cdf >= target {
            return u32::try_from(pairs[idx].0).map_err(|_| EngineError::Overflow("sample_token"));
        }
    }
    u32::try_from(pairs[keep - 1].0).map_err(|_| EngineError::Overflow("sample_token"))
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

    #[test]
    fn sampling_params_greedy_top_k_top_p_and_seed_reproducibility() {
        let logits = [0.2f32, 3.0, 2.5, 1.0, -4.0, 2.0];

        // Greedy default (temp = 0.0) matches argmax and does not advance RNG
        let mut rng_g = SplitMix64::new(12345);
        let tok_g = sample_token(&logits, &SamplingParams::default(), &mut rng_g).unwrap();
        assert_eq!(tok_g, 1);
        assert_eq!(rng_g, SplitMix64::new(12345));

        // top_k = 1 also forces greedy even with high temperature
        let mut rng_k1 = SplitMix64::new(99);
        let params_k1 = SamplingParams {
            temperature: 2.0,
            top_k: 1,
            top_p: 1.0,
        };
        assert_eq!(sample_token(&logits, &params_k1, &mut rng_k1).unwrap(), 1);
        assert_eq!(rng_k1, SplitMix64::new(99));

        // Same seed produces identical draw sequence across runs
        let params = SamplingParams {
            temperature: 0.9,
            top_k: 4,
            top_p: 0.9,
        };
        let mut rng1 = SplitMix64::new(2026);
        let mut rng2 = SplitMix64::new(2026);
        let mut seq1 = Vec::new();
        let mut seq2 = Vec::new();
        for _ in 0..32 {
            seq1.push(sample_token(&logits, &params, &mut rng1).unwrap());
            seq2.push(sample_token(&logits, &params, &mut rng2).unwrap());
        }
        assert_eq!(seq1, seq2);

        // top_k = 2 restricts all samples to the top-2 token IDs {1, 2}
        let params_k2 = SamplingParams {
            temperature: 1.5,
            top_k: 2,
            top_p: 1.0,
        };
        let mut rng_k2 = SplitMix64::new(777);
        let mut saw_1 = false;
        let mut saw_2 = false;
        for _ in 0..64 {
            let t = sample_token(&logits, &params_k2, &mut rng_k2).unwrap();
            assert!(t == 1 || t == 2, "top_k=2 returned out-of-set token {t}");
            if t == 1 {
                saw_1 = true;
            }
            if t == 2 {
                saw_2 = true;
            }
        }
        assert!(saw_1 && saw_2, "expected both top-2 tokens to be sampled");

        // Tight top_p (0.01) keeps only the top-1 token
        let params_p_tight = SamplingParams {
            temperature: 1.0,
            top_k: 0,
            top_p: 0.01,
        };
        let mut rng_pt = SplitMix64::new(555);
        for _ in 0..16 {
            assert_eq!(
                sample_token(&logits, &params_p_tight, &mut rng_pt).unwrap(),
                1
            );
        }

        // Validation and NaN error checks
        let mut rng_err = SplitMix64::new(0);
        assert!(
            sample_token(
                &logits,
                &SamplingParams {
                    temperature: -0.1,
                    ..Default::default()
                },
                &mut rng_err
            )
            .is_err()
        );
        assert!(
            sample_token(
                &logits,
                &SamplingParams {
                    temperature: 1.0,
                    top_k: 0,
                    top_p: 0.0,
                },
                &mut rng_err
            )
            .is_err()
        );
        assert!(
            sample_token(
                &logits,
                &SamplingParams {
                    temperature: 1.0,
                    top_k: 0,
                    top_p: 1.5,
                },
                &mut rng_err
            )
            .is_err()
        );
        assert!(
            sample_token(
                &[1.0, f32::NAN, 0.5],
                &SamplingParams {
                    temperature: 0.8,
                    top_k: 0,
                    top_p: 1.0,
                },
                &mut rng_err
            )
            .is_err()
        );
        assert!(sample_token(&[], &SamplingParams::default(), &mut rng_err).is_err());
    }
}
