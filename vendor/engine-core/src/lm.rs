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
use crate::math::{exp_f32, f16_to_f32, f32_to_f16, pow_f64, silu_f32, sqrt_f32};
use crate::quant::{KernelBackend, MatvecRunner, SingleThreadRunner, WeightMatrix};
use crate::tokenizer::Tokenizer;

#[path = "memory.rs"]
pub mod memory;

/// Default micro-batch tile size used by batched prompt prefill.
///
/// Amortizes weight DRAM bandwidth and thread-pool synchronization across up to
/// 256 prompt tokens per pass; inner GEMM kernels tile weights in 64-row L2
/// strips and 4-token L1D groups so large batches stay cache-resident.
pub const PREFILL_BATCH_SIZE: usize = 256;

/// Temporary activation scratch allocated only for multi-token batched prefill
/// so single-token decode sessions and bare-metal `LlamaSession` memory budgets
/// remain unchanged.
struct BatchScratch {
    x: Vec<f32>,
    xb: Vec<f32>,
    q: Vec<f32>,
    att_out: Vec<f32>,
    k: Vec<f32>,
    v: Vec<f32>,
    hb: Vec<f32>,
    hb2: Vec<f32>,
}

impl BatchScratch {
    fn new(dim: usize, q_dim: usize, kv_dim: usize, hidden: usize, max_batch: usize) -> Self {
        Self {
            x: vec![0.0; max_batch * dim],
            xb: vec![0.0; max_batch * dim],
            q: vec![0.0; max_batch * q_dim],
            att_out: vec![0.0; max_batch * q_dim],
            k: vec![0.0; max_batch * kv_dim],
            v: vec![0.0; max_batch * kv_dim],
            hb: vec![0.0; max_batch * hidden],
            hb2: vec![0.0; max_batch * hidden],
        }
    }
}

/// Rotary Position Embedding pair layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RopeType {
    /// GGML norm-style adjacent pairs `(2i, 2i + 1)` (Llama, SmolLM2).
    Norm,
    /// GPT-NeoX split-half pairs `(i, i + rope_dim / 2)` (Qwen2, Qwen2.5, Qwen3).
    Neox,
}

/// Model hyperparameters parsed from GGUF `<arch>.*` metadata
/// (`llama`, `qwen2`, or `qwen3`).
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
    pub attention_head_dim: usize,
    pub rms_norm_eps: f32,
    pub rope_freq_base: f32,
    pub rope_dimension_count: usize,
    pub rope_type: RopeType,
}

impl LlamaConfig {
    pub fn head_dim(&self) -> usize {
        self.attention_head_dim
    }

    pub fn q_dim(&self) -> usize {
        self.attention_head_count * self.attention_head_dim
    }

    pub fn kv_dim(&self) -> usize {
        self.attention_head_count_kv * self.attention_head_dim
    }
}

/// Storage precision for the Transformer K/V cache.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum KvCacheDtype {
    /// 32-bit IEEE-754 float (4 bytes/element; default, bit-exact with reference F32 KV).
    #[default]
    F32,
    /// 16-bit IEEE-754 half-precision float (2 bytes/element; halves KV-cache RAM vs F32).
    F16,
    /// 8-bit GGML Q8_0 blocks of 32 values along `head_dim` (1 f16 scale + 32 i8 = 34 bytes
    /// per 32 elements; nearly halves KV-cache RAM vs F16). Opt-in; requires `head_dim % 32 == 0`.
    Q8_0,
    /// Mixed-precision packed KV cache: keys in GGML Q8_0 (34 bytes per 32 elements) and values
    /// in asymmetric 4-bit Q4_1-style blocks (1 f16 scale + 1 f16 min + 16 packed nibble bytes =
    /// 20 bytes per 32 elements; 54 bytes per 32 K+V pairs, ~20.6% smaller than Q8_0). Opt-in;
    /// requires `head_dim % 32 == 0`.
    Q8kQ4v,
}

impl KvCacheDtype {
    /// Whether this KV dtype uses 32-element blocks along `head_dim`.
    pub const fn requires_head_dim_multiple_of_32(self) -> bool {
        matches!(self, Self::Q8_0 | Self::Q8kQ4v)
    }

    /// Size in bytes of one cached K or V scalar element.
    ///
    /// Exact for `F32` (4) and `F16` (2). For block-quantized formats (`Q8_0`, `Q8kQ4v`),
    /// use [`Self::kv_bytes_for_side_elements`] or [`Self::bytes_for_elements`] for exact byte sizing.
    pub const fn bytes_per_element(self) -> usize {
        match self {
            Self::F32 => core::mem::size_of::<f32>(),
            Self::F16 => core::mem::size_of::<u16>(),
            Self::Q8_0 | Self::Q8kQ4v => 1,
        }
    }

    /// Exact storage size in bytes for `elems` cached key elements.
    pub const fn k_bytes_for_elements(self, elems: usize) -> Option<usize> {
        match self {
            Self::F32 => elems.checked_mul(core::mem::size_of::<f32>()),
            Self::F16 => elems.checked_mul(core::mem::size_of::<u16>()),
            Self::Q8_0 | Self::Q8kQ4v => {
                if elems % 32 != 0 {
                    None
                } else {
                    (elems / 32).checked_mul(34)
                }
            }
        }
    }

    /// Exact storage size in bytes for `elems` cached value elements.
    pub const fn v_bytes_for_elements(self, elems: usize) -> Option<usize> {
        match self {
            Self::F32 => elems.checked_mul(core::mem::size_of::<f32>()),
            Self::F16 => elems.checked_mul(core::mem::size_of::<u16>()),
            Self::Q8_0 => {
                if elems % 32 != 0 {
                    None
                } else {
                    (elems / 32).checked_mul(34)
                }
            }
            Self::Q8kQ4v => {
                if elems % 32 != 0 {
                    None
                } else {
                    (elems / 32).checked_mul(20)
                }
            }
        }
    }

    /// Exact combined K + V storage size in bytes when each side holds `elems_per_side` elements.
    pub const fn kv_bytes_for_side_elements(self, elems_per_side: usize) -> Option<usize> {
        let Some(k) = self.k_bytes_for_elements(elems_per_side) else {
            return None;
        };
        let Some(v) = self.v_bytes_for_elements(elems_per_side) else {
            return None;
        };
        k.checked_add(v)
    }

    /// Exact storage size in bytes for `elems` cached elements.
    ///
    /// For symmetric dtypes (`F32`, `F16`, `Q8_0`), `elems` may be either single-side or
    /// combined K+V elements. For asymmetric `Q8kQ4v`, `elems` is interpreted as combined
    /// K+V elements (must be a multiple of 64: 32 K + 32 V = 54 bytes); prefer
    /// [`Self::kv_bytes_for_side_elements`] for clarity.
    pub const fn bytes_for_elements(self, elems: usize) -> Option<usize> {
        match self {
            Self::F32 => elems.checked_mul(core::mem::size_of::<f32>()),
            Self::F16 => elems.checked_mul(core::mem::size_of::<u16>()),
            Self::Q8_0 => {
                if elems % 32 != 0 {
                    None
                } else {
                    (elems / 32).checked_mul(34)
                }
            }
            Self::Q8kQ4v => {
                if elems % 64 != 0 {
                    None
                } else {
                    (elems / 64).checked_mul(54)
                }
            }
        }
    }

    /// Lowercase CLI / display label (`"f32"`, `"f16"`, `"q8_0"`, or `"q8k-q4v"`).
    pub const fn name(self) -> &'static str {
        match self {
            Self::F32 => "f32",
            Self::F16 => "f16",
            Self::Q8_0 => "q8_0",
            Self::Q8kQ4v => "q8k-q4v",
        }
    }

    /// Parse a KV-cache dtype name (`"f32"`, `"f16"`, `"q8_0"`, or `"q8k-q4v"`, case-insensitive).
    pub fn parse(s: &str) -> Result<Self, EngineError> {
        if s.eq_ignore_ascii_case("f32") {
            Ok(Self::F32)
        } else if s.eq_ignore_ascii_case("f16") {
            Ok(Self::F16)
        } else if s.eq_ignore_ascii_case("q8_0") {
            Ok(Self::Q8_0)
        } else if s.eq_ignore_ascii_case("q8k-q4v") {
            Ok(Self::Q8kQ4v)
        } else {
            Err(EngineError::InvalidArgument(format!(
                "unknown KV-cache dtype '{s}' (expected 'f32', 'f16', 'q8_0', or 'q8k-q4v')"
            )))
        }
    }
}

impl core::fmt::Display for KvCacheDtype {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(self.name())
    }
}

/// Backing storage for `KvCache` (blocked layout per side).
#[derive(Debug, Clone)]
enum KvStorage {
    F32 { key: Vec<f32>, val: Vec<f32> },
    F16 { key: Vec<u16>, val: Vec<u16> },
    Q8_0 { key: Vec<u8>, val: Vec<u8> },
    Q8kQ4v { key: Vec<u8>, val: Vec<u8> },
}

/// Pre-allocated Transformer K/V cache supporting `F32` (default) and `F16` storage.
#[derive(Debug, Clone)]
pub struct KvCache {
    storage: KvStorage,
    /// Positions reserved per layer and KV head; head-major stride between KV heads.
    max_seq_len: usize,
}

impl KvCache {
    /// Allocate a zero-initialized `F32` KV cache for `block_count * max_seq_len * kv_dim`
    /// elements per side (K and V).
    pub fn new(block_count: usize, max_seq_len: usize, kv_dim: usize) -> Self {
        Self::new_with_dtype(block_count, max_seq_len, kv_dim, KvCacheDtype::F32)
    }

    /// Allocate a zero-initialized KV cache with an explicit storage dtype (`F32` or `F16`).
    pub fn new_with_dtype(
        block_count: usize,
        max_seq_len: usize,
        kv_dim: usize,
        dtype: KvCacheDtype,
    ) -> Self {
        let kv_per_side = block_count * max_seq_len * kv_dim;
        let storage = match dtype {
            KvCacheDtype::F32 => KvStorage::F32 {
                key: vec![0.0; kv_per_side],
                val: vec![0.0; kv_per_side],
            },
            KvCacheDtype::F16 => KvStorage::F16 {
                key: vec![0u16; kv_per_side],
                val: vec![0u16; kv_per_side],
            },
            KvCacheDtype::Q8_0 => {
                assert!(
                    kv_dim.is_multiple_of(32),
                    "q8_0 KV cache requires kv_dim ({kv_dim}) to be a multiple of 32"
                );
                let kv_bytes_per_side = (kv_per_side / 32) * 34;
                KvStorage::Q8_0 {
                    key: vec![0u8; kv_bytes_per_side],
                    val: vec![0u8; kv_bytes_per_side],
                }
            }
            KvCacheDtype::Q8kQ4v => {
                assert!(
                    kv_dim.is_multiple_of(32),
                    "q8k-q4v KV cache requires kv_dim ({kv_dim}) to be a multiple of 32"
                );
                let k_bytes = (kv_per_side / 32) * 34;
                let v_bytes = (kv_per_side / 32) * 20;
                KvStorage::Q8kQ4v {
                    key: vec![0u8; k_bytes],
                    val: vec![0u8; v_bytes],
                }
            }
        };
        Self {
            storage,
            max_seq_len,
        }
    }

    /// Active storage precision (`F32`, `F16`, `Q8_0`, or `Q8kQ4v`).
    pub fn dtype(&self) -> KvCacheDtype {
        match self.storage {
            KvStorage::F32 { .. } => KvCacheDtype::F32,
            KvStorage::F16 { .. } => KvCacheDtype::F16,
            KvStorage::Q8_0 { .. } => KvCacheDtype::Q8_0,
            KvStorage::Q8kQ4v { .. } => KvCacheDtype::Q8kQ4v,
        }
    }

    /// Exact allocated byte size of the K and V cache arrays.
    pub fn bytes(&self) -> usize {
        match &self.storage {
            KvStorage::F32 { key, val } => (key.len() + val.len()) * core::mem::size_of::<f32>(),
            KvStorage::F16 { key, val } => (key.len() + val.len()) * core::mem::size_of::<u16>(),
            KvStorage::Q8_0 { key, val } | KvStorage::Q8kQ4v { key, val } => key.len() + val.len(),
        }
    }

    #[inline]
    fn store_kv(
        &mut self,
        layer_base: usize,
        pos: usize,
        kv_dim: usize,
        head_dim: usize,
        k: &[f32],
        v: &[f32],
    ) {
        let max_seq_len = self.max_seq_len;
        match &mut self.storage {
            KvStorage::F32 { key, val } => {
                for kv_h in 0..kv_dim / head_dim {
                    let src = kv_h * head_dim;
                    let dst = kv_off(
                        layer_base,
                        pos,
                        kv_dim,
                        kv_h,
                        head_dim,
                        max_seq_len,
                        kv_dim / head_dim,
                        0,
                    );
                    key[dst..dst + head_dim].copy_from_slice(&k[src..src + head_dim]);
                    val[dst..dst + head_dim].copy_from_slice(&v[src..src + head_dim]);
                }
            }
            KvStorage::F16 { key, val } => {
                for kv_h in 0..kv_dim / head_dim {
                    let src = kv_h * head_dim;
                    let dst = kv_off(
                        layer_base,
                        pos,
                        kv_dim,
                        kv_h,
                        head_dim,
                        max_seq_len,
                        kv_dim / head_dim,
                        0,
                    );
                    f32_slice_to_f16(&mut key[dst..dst + head_dim], &k[src..src + head_dim]);
                    f32_slice_to_f16(&mut val[dst..dst + head_dim], &v[src..src + head_dim]);
                }
            }
            KvStorage::Q8_0 { key, val } => {
                let n_kv = kv_dim / head_dim;
                let row_bytes = (head_dim / 32) * 34;
                let stride_bytes = n_kv * row_bytes;
                let layer_base_bytes = (layer_base / 32) * 34;
                for kv_h in 0..n_kv {
                    let src = kv_h * head_dim;
                    let dst = kv_off(
                        layer_base_bytes,
                        pos,
                        stride_bytes,
                        kv_h,
                        row_bytes,
                        max_seq_len,
                        n_kv,
                        0,
                    );
                    crate::quant::quantize_row_q8_0(
                        &k[src..src + head_dim],
                        &mut key[dst..dst + row_bytes],
                        KernelBackend::auto(),
                    );
                    crate::quant::quantize_row_q8_0(
                        &v[src..src + head_dim],
                        &mut val[dst..dst + row_bytes],
                        KernelBackend::auto(),
                    );
                }
            }
            KvStorage::Q8kQ4v { key, val } => {
                let n_kv = kv_dim / head_dim;
                let k_row_bytes = (head_dim / 32) * 34;
                let k_stride_bytes = n_kv * k_row_bytes;
                let k_layer_base_bytes = (layer_base / 32) * 34;
                let v_row_bytes = (head_dim / 32) * 20;
                let v_stride_bytes = n_kv * v_row_bytes;
                let v_layer_base_bytes = (layer_base / 32) * 20;
                for kv_h in 0..n_kv {
                    let src = kv_h * head_dim;
                    let dst_k = kv_off(
                        k_layer_base_bytes,
                        pos,
                        k_stride_bytes,
                        kv_h,
                        k_row_bytes,
                        max_seq_len,
                        n_kv,
                        0,
                    );
                    let dst_v = kv_off(
                        v_layer_base_bytes,
                        pos,
                        v_stride_bytes,
                        kv_h,
                        v_row_bytes,
                        max_seq_len,
                        n_kv,
                        0,
                    );
                    crate::quant::quantize_row_q8_0(
                        &k[src..src + head_dim],
                        &mut key[dst_k..dst_k + k_row_bytes],
                        KernelBackend::auto(),
                    );
                    quantize_row_q4_1(
                        &v[src..src + head_dim],
                        &mut val[dst_v..dst_v + v_row_bytes],
                    );
                }
            }
        }
        self.finish_blocks(layer_base, pos, pos + 1, kv_dim, head_dim);
    }

    /// Converts blocks completed by writes in (filled_before, filled_after] to the blocked layout.
    fn finish_blocks(
        &mut self,
        layer_base: usize,
        filled_before: usize,
        filled_after: usize,
        kv_dim: usize,
        head_dim: usize,
    ) {
        let max_seq_len = self.max_seq_len;
        let n_kv = kv_dim / head_dim;
        match &mut self.storage {
            KvStorage::F32 { key, val } => {
                kv_finish_blocks(
                    key,
                    layer_base,
                    filled_before,
                    filled_after,
                    max_seq_len,
                    n_kv,
                    head_dim,
                );
                kv_finish_blocks(
                    val,
                    layer_base,
                    filled_before,
                    filled_after,
                    max_seq_len,
                    n_kv,
                    head_dim,
                );
            }
            KvStorage::F16 { key, val } => {
                kv_finish_blocks(
                    key,
                    layer_base,
                    filled_before,
                    filled_after,
                    max_seq_len,
                    n_kv,
                    head_dim,
                );
                kv_finish_blocks(
                    val,
                    layer_base,
                    filled_before,
                    filled_after,
                    max_seq_len,
                    n_kv,
                    head_dim,
                );
            }
            KvStorage::Q8_0 { key, val } => {
                let row_bytes = (head_dim / 32) * 34;
                let layer_base_bytes = (layer_base / 32) * 34;
                kv_finish_blocks(
                    key,
                    layer_base_bytes,
                    filled_before,
                    filled_after,
                    max_seq_len,
                    n_kv,
                    row_bytes,
                );
                kv_finish_blocks(
                    val,
                    layer_base_bytes,
                    filled_before,
                    filled_after,
                    max_seq_len,
                    n_kv,
                    row_bytes,
                );
            }
            KvStorage::Q8kQ4v { key, val } => {
                let k_row_bytes = (head_dim / 32) * 34;
                let k_layer_base_bytes = (layer_base / 32) * 34;
                let v_row_bytes = (head_dim / 32) * 20;
                let v_layer_base_bytes = (layer_base / 32) * 20;
                kv_finish_blocks(
                    key,
                    k_layer_base_bytes,
                    filled_before,
                    filled_after,
                    max_seq_len,
                    n_kv,
                    k_row_bytes,
                );
                kv_finish_blocks(
                    val,
                    v_layer_base_bytes,
                    filled_before,
                    filled_after,
                    max_seq_len,
                    n_kv,
                    v_row_bytes,
                );
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    #[inline]
    fn attention_head(
        &self,
        out_head: &mut [f32],
        att_head: &mut [f32],
        q_head: &[f32],
        layer_base: usize,
        _kv_dim: usize,
        kv_h: usize,
        head_dim: usize,
        inv_sqrt_hd: f32,
    ) {
        match &self.storage {
            KvStorage::F32 { key, val } => {
                let k_filled = att_head.len();
                for (t, att_slot) in att_head.iter_mut().enumerate() {
                    let k_off = kv_off(
                        layer_base,
                        t,
                        _kv_dim,
                        kv_h,
                        head_dim,
                        self.max_seq_len,
                        _kv_dim / head_dim,
                        k_filled,
                    );
                    let k_head = &key[k_off..k_off + head_dim];
                    let score = ggml_vec_dot_f32(q_head, k_head);
                    *att_slot = score * inv_sqrt_hd;
                }
                softmax_in_place(att_head);
                ggml_kqv_weighted_sum(
                    out_head,
                    att_head,
                    val,
                    layer_base,
                    head_dim,
                    kv_h,
                    head_dim,
                    self.max_seq_len,
                    _kv_dim / head_dim,
                    att_head.len(),
                );
            }
            KvStorage::F16 { key, val } => {
                let k_filled = att_head.len();
                for (t, att_slot) in att_head.iter_mut().enumerate() {
                    let k_off = kv_off(
                        layer_base,
                        t,
                        _kv_dim,
                        kv_h,
                        head_dim,
                        self.max_seq_len,
                        _kv_dim / head_dim,
                        k_filled,
                    );
                    let k_head = &key[k_off..k_off + head_dim];
                    let score = ggml_vec_dot_f32_f16(q_head, k_head);
                    *att_slot = score * inv_sqrt_hd;
                }
                softmax_in_place(att_head);
                ggml_kqv_weighted_sum_f16(
                    out_head,
                    att_head,
                    val,
                    layer_base,
                    head_dim,
                    kv_h,
                    head_dim,
                    self.max_seq_len,
                    _kv_dim / head_dim,
                    att_head.len(),
                );
            }
            KvStorage::Q8_0 { key, val } => {
                let k_filled = att_head.len();
                let n_kv = _kv_dim / head_dim;
                let row_bytes = (head_dim / 32) * 34;
                let stride_bytes = n_kv * row_bytes;
                let layer_base_bytes = (layer_base / 32) * 34;
                for (t, att_slot) in att_head.iter_mut().enumerate() {
                    let k_off = kv_off(
                        layer_base_bytes,
                        t,
                        stride_bytes,
                        kv_h,
                        row_bytes,
                        self.max_seq_len,
                        n_kv,
                        k_filled,
                    );
                    let k_head = &key[k_off..k_off + row_bytes];
                    let score = ggml_vec_dot_f32_q8_0(q_head, k_head);
                    *att_slot = score * inv_sqrt_hd;
                }
                softmax_in_place(att_head);
                ggml_kqv_weighted_sum_q8_0(
                    out_head,
                    att_head,
                    val,
                    layer_base_bytes,
                    stride_bytes,
                    kv_h,
                    head_dim,
                    row_bytes,
                    self.max_seq_len,
                    n_kv,
                    att_head.len(),
                );
            }
            KvStorage::Q8kQ4v { key, val } => {
                let k_filled = att_head.len();
                let n_kv = _kv_dim / head_dim;
                let k_row_bytes = (head_dim / 32) * 34;
                let k_stride_bytes = n_kv * k_row_bytes;
                let k_layer_base_bytes = (layer_base / 32) * 34;
                for (t, att_slot) in att_head.iter_mut().enumerate() {
                    let k_off = kv_off(
                        k_layer_base_bytes,
                        t,
                        k_stride_bytes,
                        kv_h,
                        k_row_bytes,
                        self.max_seq_len,
                        n_kv,
                        k_filled,
                    );
                    let k_head = &key[k_off..k_off + k_row_bytes];
                    let score = ggml_vec_dot_f32_q8_0(q_head, k_head);
                    *att_slot = score * inv_sqrt_hd;
                }
                softmax_in_place(att_head);
                let v_row_bytes = (head_dim / 32) * 20;
                let v_stride_bytes = n_kv * v_row_bytes;
                let v_layer_base_bytes = (layer_base / 32) * 20;
                ggml_kqv_weighted_sum_q4_1(
                    out_head,
                    att_head,
                    val,
                    v_layer_base_bytes,
                    v_stride_bytes,
                    kv_h,
                    head_dim,
                    v_row_bytes,
                    self.max_seq_len,
                    n_kv,
                    att_head.len(),
                );
            }
        }
    }

    /// 4-query tiled causal self-attention for a single attention head across `batch`
    /// query tokens starting at `base_pos`. Each K and V vector in the shared causal prefix
    /// is loaded once and reused across 4 query tokens, keeping bit-exact parity with
    /// sequential single-token `attention_head`.
    #[allow(clippy::too_many_arguments)]
    fn attention_head_batch(
        &self,
        out_ptr: *mut f32,
        att_scratch: &mut [f32],
        q_ref: &[f32],
        base_pos: usize,
        batch: usize,
        q_dim: usize,
        head_off: usize,
        layer_base: usize,
        kv_dim: usize,
        kv_h: usize,
        head_dim: usize,
        inv_sqrt_hd: f32,
    ) {
        let max_len = base_pos + batch;
        debug_assert!(att_scratch.len() >= 4 * max_len);
        match &self.storage {
            KvStorage::F32 { key, val } => {
                // 4-query tiling that keeps the per-token f32 accumulation order
                // (ggml_vec_dot_f32 / ggml_kqv_weighted_sum), so output stays bit-exact.
                let _ = kv_h;
                let mut t = 0usize;
                while t + 4 <= batch {
                    let pos0 = base_pos + t;
                    let len0 = pos0 + 1;
                    let len1 = pos0 + 2;
                    let len2 = pos0 + 3;
                    let len3 = pos0 + 4;

                    let q0 = &q_ref[t * q_dim + head_off..t * q_dim + head_off + head_dim];
                    let q1 =
                        &q_ref[(t + 1) * q_dim + head_off..(t + 1) * q_dim + head_off + head_dim];
                    let q2 =
                        &q_ref[(t + 2) * q_dim + head_off..(t + 2) * q_dim + head_off + head_dim];
                    let q3 =
                        &q_ref[(t + 3) * q_dim + head_off..(t + 3) * q_dim + head_off + head_dim];

                    let (s0, rest) = att_scratch.split_at_mut(max_len);
                    let (s1, rest) = rest.split_at_mut(max_len);
                    let (s2, s3) = rest.split_at_mut(max_len);
                    let w0 = &mut s0[..len0];
                    let w1 = &mut s1[..len1];
                    let w2 = &mut s2[..len2];
                    let w3 = &mut s3[..len3];

                    // Shared causal prefix: 0..=pos0 (length len0).
                    for p in 0..len0 {
                        let k_off = kv_off(
                            layer_base,
                            p,
                            kv_dim,
                            kv_h,
                            head_dim,
                            self.max_seq_len,
                            kv_dim / head_dim,
                            base_pos + batch,
                        );
                        let k_head = &key[k_off..k_off + head_dim];
                        let d = ggml_vec_dot_f32_4q(q0, q1, q2, q3, k_head);
                        w0[p] = d[0] * inv_sqrt_hd;
                        w1[p] = d[1] * inv_sqrt_hd;
                        w2[p] = d[2] * inv_sqrt_hd;
                        w3[p] = d[3] * inv_sqrt_hd;
                    }
                    // Causal triangle: pos0 + 1, pos0 + 2, pos0 + 3.
                    {
                        let k1_off = kv_off(
                            layer_base,
                            pos0 + 1,
                            kv_dim,
                            kv_h,
                            head_dim,
                            self.max_seq_len,
                            kv_dim / head_dim,
                            base_pos + batch,
                        );
                        let k1 = &key[k1_off..k1_off + head_dim];
                        w1[pos0 + 1] = ggml_vec_dot_f32(q1, k1) * inv_sqrt_hd;
                        w2[pos0 + 1] = ggml_vec_dot_f32(q2, k1) * inv_sqrt_hd;
                        w3[pos0 + 1] = ggml_vec_dot_f32(q3, k1) * inv_sqrt_hd;

                        let k2_off = kv_off(
                            layer_base,
                            pos0 + 2,
                            kv_dim,
                            kv_h,
                            head_dim,
                            self.max_seq_len,
                            kv_dim / head_dim,
                            base_pos + batch,
                        );
                        let k2 = &key[k2_off..k2_off + head_dim];
                        w2[pos0 + 2] = ggml_vec_dot_f32(q2, k2) * inv_sqrt_hd;
                        w3[pos0 + 2] = ggml_vec_dot_f32(q3, k2) * inv_sqrt_hd;

                        let k3_off = kv_off(
                            layer_base,
                            pos0 + 3,
                            kv_dim,
                            kv_h,
                            head_dim,
                            self.max_seq_len,
                            kv_dim / head_dim,
                            base_pos + batch,
                        );
                        let k3 = &key[k3_off..k3_off + head_dim];
                        w3[pos0 + 3] = ggml_vec_dot_f32(q3, k3) * inv_sqrt_hd;
                    }

                    softmax_in_place(w0);
                    softmax_in_place(w1);
                    softmax_in_place(w2);
                    softmax_in_place(w3);

                    // SAFETY: each worker owns disjoint head_off across all t in 0..batch.
                    let out0 = unsafe {
                        core::slice::from_raw_parts_mut(out_ptr.add(t * q_dim + head_off), head_dim)
                    };
                    let out1 = unsafe {
                        core::slice::from_raw_parts_mut(
                            out_ptr.add((t + 1) * q_dim + head_off),
                            head_dim,
                        )
                    };
                    let out2 = unsafe {
                        core::slice::from_raw_parts_mut(
                            out_ptr.add((t + 2) * q_dim + head_off),
                            head_dim,
                        )
                    };
                    let out3 = unsafe {
                        core::slice::from_raw_parts_mut(
                            out_ptr.add((t + 3) * q_dim + head_off),
                            head_dim,
                        )
                    };
                    ggml_kqv_weighted_sum_4q(
                        out0,
                        out1,
                        out2,
                        out3,
                        w0,
                        w1,
                        w2,
                        w3,
                        val,
                        layer_base,
                        head_dim,
                        kv_h,
                        head_dim,
                        self.max_seq_len,
                        kv_dim / head_dim,
                        base_pos + batch,
                    );
                    t += 4;
                }
                while t < batch {
                    let pos = base_pos + t;
                    let q_head = &q_ref[t * q_dim + head_off..t * q_dim + head_off + head_dim];
                    let att_head = &mut att_scratch[..pos + 1];
                    let out_head = unsafe {
                        core::slice::from_raw_parts_mut(out_ptr.add(t * q_dim + head_off), head_dim)
                    };
                    self.attention_head(
                        out_head,
                        att_head,
                        q_head,
                        layer_base,
                        kv_dim,
                        kv_h,
                        head_dim,
                        inv_sqrt_hd,
                    );
                    t += 1;
                }
            }
            KvStorage::F16 { key, val } => {
                let _ = kv_h;
                let mut t = 0usize;
                while t + 4 <= batch {
                    let pos0 = base_pos + t;
                    let len0 = pos0 + 1;
                    let len1 = pos0 + 2;
                    let len2 = pos0 + 3;
                    let len3 = pos0 + 4;

                    let q0 = &q_ref[t * q_dim + head_off..t * q_dim + head_off + head_dim];
                    let q1 =
                        &q_ref[(t + 1) * q_dim + head_off..(t + 1) * q_dim + head_off + head_dim];
                    let q2 =
                        &q_ref[(t + 2) * q_dim + head_off..(t + 2) * q_dim + head_off + head_dim];
                    let q3 =
                        &q_ref[(t + 3) * q_dim + head_off..(t + 3) * q_dim + head_off + head_dim];

                    let (s0, rest) = att_scratch.split_at_mut(max_len);
                    let (s1, rest) = rest.split_at_mut(max_len);
                    let (s2, s3) = rest.split_at_mut(max_len);
                    let w0 = &mut s0[..len0];
                    let w1 = &mut s1[..len1];
                    let w2 = &mut s2[..len2];
                    let w3 = &mut s3[..len3];

                    // Shared causal prefix: 0..=pos0 (length len0).
                    for p in 0..len0 {
                        let k_off = kv_off(
                            layer_base,
                            p,
                            kv_dim,
                            kv_h,
                            head_dim,
                            self.max_seq_len,
                            kv_dim / head_dim,
                            base_pos + batch,
                        );
                        let k_head = &key[k_off..k_off + head_dim];
                        let d = ggml_vec_dot_f32_f16_4q(q0, q1, q2, q3, k_head);
                        w0[p] = d[0] * inv_sqrt_hd;
                        w1[p] = d[1] * inv_sqrt_hd;
                        w2[p] = d[2] * inv_sqrt_hd;
                        w3[p] = d[3] * inv_sqrt_hd;
                    }
                    // Causal triangle: pos0 + 1, pos0 + 2, pos0 + 3.
                    {
                        let k1_off = kv_off(
                            layer_base,
                            pos0 + 1,
                            kv_dim,
                            kv_h,
                            head_dim,
                            self.max_seq_len,
                            kv_dim / head_dim,
                            base_pos + batch,
                        );
                        let k1 = &key[k1_off..k1_off + head_dim];
                        w1[pos0 + 1] = ggml_vec_dot_f32_f16(q1, k1) * inv_sqrt_hd;
                        w2[pos0 + 1] = ggml_vec_dot_f32_f16(q2, k1) * inv_sqrt_hd;
                        w3[pos0 + 1] = ggml_vec_dot_f32_f16(q3, k1) * inv_sqrt_hd;

                        let k2_off = kv_off(
                            layer_base,
                            pos0 + 2,
                            kv_dim,
                            kv_h,
                            head_dim,
                            self.max_seq_len,
                            kv_dim / head_dim,
                            base_pos + batch,
                        );
                        let k2 = &key[k2_off..k2_off + head_dim];
                        w2[pos0 + 2] = ggml_vec_dot_f32_f16(q2, k2) * inv_sqrt_hd;
                        w3[pos0 + 2] = ggml_vec_dot_f32_f16(q3, k2) * inv_sqrt_hd;

                        let k3_off = kv_off(
                            layer_base,
                            pos0 + 3,
                            kv_dim,
                            kv_h,
                            head_dim,
                            self.max_seq_len,
                            kv_dim / head_dim,
                            base_pos + batch,
                        );
                        let k3 = &key[k3_off..k3_off + head_dim];
                        w3[pos0 + 3] = ggml_vec_dot_f32_f16(q3, k3) * inv_sqrt_hd;
                    }

                    softmax_in_place(w0);
                    softmax_in_place(w1);
                    softmax_in_place(w2);
                    softmax_in_place(w3);

                    // SAFETY: each worker owns disjoint head_off across all t in 0..batch.
                    let out0 = unsafe {
                        core::slice::from_raw_parts_mut(out_ptr.add(t * q_dim + head_off), head_dim)
                    };
                    let out1 = unsafe {
                        core::slice::from_raw_parts_mut(
                            out_ptr.add((t + 1) * q_dim + head_off),
                            head_dim,
                        )
                    };
                    let out2 = unsafe {
                        core::slice::from_raw_parts_mut(
                            out_ptr.add((t + 2) * q_dim + head_off),
                            head_dim,
                        )
                    };
                    let out3 = unsafe {
                        core::slice::from_raw_parts_mut(
                            out_ptr.add((t + 3) * q_dim + head_off),
                            head_dim,
                        )
                    };
                    ggml_kqv_weighted_sum_f16_4q(
                        out0,
                        out1,
                        out2,
                        out3,
                        w0,
                        w1,
                        w2,
                        w3,
                        val,
                        layer_base,
                        head_dim,
                        kv_h,
                        head_dim,
                        self.max_seq_len,
                        kv_dim / head_dim,
                        base_pos + batch,
                    );
                    t += 4;
                }
                while t < batch {
                    let pos = base_pos + t;
                    let q_head = &q_ref[t * q_dim + head_off..t * q_dim + head_off + head_dim];
                    let att_head = &mut att_scratch[..pos + 1];
                    let out_head = unsafe {
                        core::slice::from_raw_parts_mut(out_ptr.add(t * q_dim + head_off), head_dim)
                    };
                    self.attention_head(
                        out_head,
                        att_head,
                        q_head,
                        layer_base,
                        kv_dim,
                        kv_h,
                        head_dim,
                        inv_sqrt_hd,
                    );
                    t += 1;
                }
            }
            KvStorage::Q8_0 { key, val } => {
                let n_kv = kv_dim / head_dim;
                let row_bytes = (head_dim / 32) * 34;
                let stride_bytes = n_kv * row_bytes;
                let layer_base_bytes = (layer_base / 32) * 34;
                let filled = base_pos + batch;
                let mut t = 0usize;
                while t + 4 <= batch {
                    let pos0 = base_pos + t;
                    let len0 = pos0 + 1;
                    let len1 = pos0 + 2;
                    let len2 = pos0 + 3;
                    let len3 = pos0 + 4;

                    let q0 = &q_ref[t * q_dim + head_off..t * q_dim + head_off + head_dim];
                    let q1 =
                        &q_ref[(t + 1) * q_dim + head_off..(t + 1) * q_dim + head_off + head_dim];
                    let q2 =
                        &q_ref[(t + 2) * q_dim + head_off..(t + 2) * q_dim + head_off + head_dim];
                    let q3 =
                        &q_ref[(t + 3) * q_dim + head_off..(t + 3) * q_dim + head_off + head_dim];

                    let (s0, rest) = att_scratch.split_at_mut(max_len);
                    let (s1, rest) = rest.split_at_mut(max_len);
                    let (s2, s3) = rest.split_at_mut(max_len);
                    let w0 = &mut s0[..len0];
                    let w1 = &mut s1[..len1];
                    let w2 = &mut s2[..len2];
                    let w3 = &mut s3[..len3];

                    for p in 0..len0 {
                        let k_off = kv_off(
                            layer_base_bytes,
                            p,
                            stride_bytes,
                            kv_h,
                            row_bytes,
                            self.max_seq_len,
                            n_kv,
                            filled,
                        );
                        let k_head = &key[k_off..k_off + row_bytes];
                        let d = ggml_vec_dot_f32_q8_0_4q(q0, q1, q2, q3, k_head);
                        w0[p] = d[0] * inv_sqrt_hd;
                        w1[p] = d[1] * inv_sqrt_hd;
                        w2[p] = d[2] * inv_sqrt_hd;
                        w3[p] = d[3] * inv_sqrt_hd;
                    }
                    {
                        let k1_off = kv_off(
                            layer_base_bytes,
                            pos0 + 1,
                            stride_bytes,
                            kv_h,
                            row_bytes,
                            self.max_seq_len,
                            n_kv,
                            filled,
                        );
                        let k1 = &key[k1_off..k1_off + row_bytes];
                        w1[pos0 + 1] = ggml_vec_dot_f32_q8_0(q1, k1) * inv_sqrt_hd;
                        w2[pos0 + 1] = ggml_vec_dot_f32_q8_0(q2, k1) * inv_sqrt_hd;
                        w3[pos0 + 1] = ggml_vec_dot_f32_q8_0(q3, k1) * inv_sqrt_hd;

                        let k2_off = kv_off(
                            layer_base_bytes,
                            pos0 + 2,
                            stride_bytes,
                            kv_h,
                            row_bytes,
                            self.max_seq_len,
                            n_kv,
                            filled,
                        );
                        let k2 = &key[k2_off..k2_off + row_bytes];
                        w2[pos0 + 2] = ggml_vec_dot_f32_q8_0(q2, k2) * inv_sqrt_hd;
                        w3[pos0 + 2] = ggml_vec_dot_f32_q8_0(q3, k2) * inv_sqrt_hd;

                        let k3_off = kv_off(
                            layer_base_bytes,
                            pos0 + 3,
                            stride_bytes,
                            kv_h,
                            row_bytes,
                            self.max_seq_len,
                            n_kv,
                            filled,
                        );
                        let k3 = &key[k3_off..k3_off + row_bytes];
                        w3[pos0 + 3] = ggml_vec_dot_f32_q8_0(q3, k3) * inv_sqrt_hd;
                    }

                    softmax_in_place(w0);
                    softmax_in_place(w1);
                    softmax_in_place(w2);
                    softmax_in_place(w3);

                    let out0 = unsafe {
                        core::slice::from_raw_parts_mut(out_ptr.add(t * q_dim + head_off), head_dim)
                    };
                    let out1 = unsafe {
                        core::slice::from_raw_parts_mut(
                            out_ptr.add((t + 1) * q_dim + head_off),
                            head_dim,
                        )
                    };
                    let out2 = unsafe {
                        core::slice::from_raw_parts_mut(
                            out_ptr.add((t + 2) * q_dim + head_off),
                            head_dim,
                        )
                    };
                    let out3 = unsafe {
                        core::slice::from_raw_parts_mut(
                            out_ptr.add((t + 3) * q_dim + head_off),
                            head_dim,
                        )
                    };
                    ggml_kqv_weighted_sum_q8_0(
                        out0,
                        w0,
                        val,
                        layer_base_bytes,
                        stride_bytes,
                        kv_h,
                        head_dim,
                        row_bytes,
                        self.max_seq_len,
                        n_kv,
                        filled,
                    );
                    ggml_kqv_weighted_sum_q8_0(
                        out1,
                        w1,
                        val,
                        layer_base_bytes,
                        stride_bytes,
                        kv_h,
                        head_dim,
                        row_bytes,
                        self.max_seq_len,
                        n_kv,
                        filled,
                    );
                    ggml_kqv_weighted_sum_q8_0(
                        out2,
                        w2,
                        val,
                        layer_base_bytes,
                        stride_bytes,
                        kv_h,
                        head_dim,
                        row_bytes,
                        self.max_seq_len,
                        n_kv,
                        filled,
                    );
                    ggml_kqv_weighted_sum_q8_0(
                        out3,
                        w3,
                        val,
                        layer_base_bytes,
                        stride_bytes,
                        kv_h,
                        head_dim,
                        row_bytes,
                        self.max_seq_len,
                        n_kv,
                        filled,
                    );
                    t += 4;
                }
                while t < batch {
                    let pos = base_pos + t;
                    let q_head = &q_ref[t * q_dim + head_off..t * q_dim + head_off + head_dim];
                    let att_head = &mut att_scratch[..pos + 1];
                    let out_head = unsafe {
                        core::slice::from_raw_parts_mut(out_ptr.add(t * q_dim + head_off), head_dim)
                    };
                    self.attention_head(
                        out_head,
                        att_head,
                        q_head,
                        layer_base,
                        kv_dim,
                        kv_h,
                        head_dim,
                        inv_sqrt_hd,
                    );
                    t += 1;
                }
            }
            KvStorage::Q8kQ4v { key, val } => {
                let n_kv = kv_dim / head_dim;
                let k_row_bytes = (head_dim / 32) * 34;
                let k_stride_bytes = n_kv * k_row_bytes;
                let k_layer_base_bytes = (layer_base / 32) * 34;
                let v_row_bytes = (head_dim / 32) * 20;
                let v_stride_bytes = n_kv * v_row_bytes;
                let v_layer_base_bytes = (layer_base / 32) * 20;
                let filled = base_pos + batch;
                let mut t = 0usize;
                while t + 4 <= batch {
                    let pos0 = base_pos + t;
                    let len0 = pos0 + 1;
                    let len1 = pos0 + 2;
                    let len2 = pos0 + 3;
                    let len3 = pos0 + 4;

                    let q0 = &q_ref[t * q_dim + head_off..t * q_dim + head_off + head_dim];
                    let q1 =
                        &q_ref[(t + 1) * q_dim + head_off..(t + 1) * q_dim + head_off + head_dim];
                    let q2 =
                        &q_ref[(t + 2) * q_dim + head_off..(t + 2) * q_dim + head_off + head_dim];
                    let q3 =
                        &q_ref[(t + 3) * q_dim + head_off..(t + 3) * q_dim + head_off + head_dim];

                    let (s0, rest) = att_scratch.split_at_mut(max_len);
                    let (s1, rest) = rest.split_at_mut(max_len);
                    let (s2, s3) = rest.split_at_mut(max_len);
                    let w0 = &mut s0[..len0];
                    let w1 = &mut s1[..len1];
                    let w2 = &mut s2[..len2];
                    let w3 = &mut s3[..len3];

                    for p in 0..len0 {
                        let k_off = kv_off(
                            k_layer_base_bytes,
                            p,
                            k_stride_bytes,
                            kv_h,
                            k_row_bytes,
                            self.max_seq_len,
                            n_kv,
                            filled,
                        );
                        let k_head = &key[k_off..k_off + k_row_bytes];
                        let d = ggml_vec_dot_f32_q8_0_4q(q0, q1, q2, q3, k_head);
                        w0[p] = d[0] * inv_sqrt_hd;
                        w1[p] = d[1] * inv_sqrt_hd;
                        w2[p] = d[2] * inv_sqrt_hd;
                        w3[p] = d[3] * inv_sqrt_hd;
                    }
                    {
                        let k1_off = kv_off(
                            k_layer_base_bytes,
                            pos0 + 1,
                            k_stride_bytes,
                            kv_h,
                            k_row_bytes,
                            self.max_seq_len,
                            n_kv,
                            filled,
                        );
                        let k1 = &key[k1_off..k1_off + k_row_bytes];
                        w1[pos0 + 1] = ggml_vec_dot_f32_q8_0(q1, k1) * inv_sqrt_hd;
                        w2[pos0 + 1] = ggml_vec_dot_f32_q8_0(q2, k1) * inv_sqrt_hd;
                        w3[pos0 + 1] = ggml_vec_dot_f32_q8_0(q3, k1) * inv_sqrt_hd;

                        let k2_off = kv_off(
                            k_layer_base_bytes,
                            pos0 + 2,
                            k_stride_bytes,
                            kv_h,
                            k_row_bytes,
                            self.max_seq_len,
                            n_kv,
                            filled,
                        );
                        let k2 = &key[k2_off..k2_off + k_row_bytes];
                        w2[pos0 + 2] = ggml_vec_dot_f32_q8_0(q2, k2) * inv_sqrt_hd;
                        w3[pos0 + 2] = ggml_vec_dot_f32_q8_0(q3, k2) * inv_sqrt_hd;

                        let k3_off = kv_off(
                            k_layer_base_bytes,
                            pos0 + 3,
                            k_stride_bytes,
                            kv_h,
                            k_row_bytes,
                            self.max_seq_len,
                            n_kv,
                            filled,
                        );
                        let k3 = &key[k3_off..k3_off + k_row_bytes];
                        w3[pos0 + 3] = ggml_vec_dot_f32_q8_0(q3, k3) * inv_sqrt_hd;
                    }

                    softmax_in_place(w0);
                    softmax_in_place(w1);
                    softmax_in_place(w2);
                    softmax_in_place(w3);

                    let out0 = unsafe {
                        core::slice::from_raw_parts_mut(out_ptr.add(t * q_dim + head_off), head_dim)
                    };
                    let out1 = unsafe {
                        core::slice::from_raw_parts_mut(
                            out_ptr.add((t + 1) * q_dim + head_off),
                            head_dim,
                        )
                    };
                    let out2 = unsafe {
                        core::slice::from_raw_parts_mut(
                            out_ptr.add((t + 2) * q_dim + head_off),
                            head_dim,
                        )
                    };
                    let out3 = unsafe {
                        core::slice::from_raw_parts_mut(
                            out_ptr.add((t + 3) * q_dim + head_off),
                            head_dim,
                        )
                    };
                    ggml_kqv_weighted_sum_q4_1(
                        out0,
                        w0,
                        val,
                        v_layer_base_bytes,
                        v_stride_bytes,
                        kv_h,
                        head_dim,
                        v_row_bytes,
                        self.max_seq_len,
                        n_kv,
                        filled,
                    );
                    ggml_kqv_weighted_sum_q4_1(
                        out1,
                        w1,
                        val,
                        v_layer_base_bytes,
                        v_stride_bytes,
                        kv_h,
                        head_dim,
                        v_row_bytes,
                        self.max_seq_len,
                        n_kv,
                        filled,
                    );
                    ggml_kqv_weighted_sum_q4_1(
                        out2,
                        w2,
                        val,
                        v_layer_base_bytes,
                        v_stride_bytes,
                        kv_h,
                        head_dim,
                        v_row_bytes,
                        self.max_seq_len,
                        n_kv,
                        filled,
                    );
                    ggml_kqv_weighted_sum_q4_1(
                        out3,
                        w3,
                        val,
                        v_layer_base_bytes,
                        v_stride_bytes,
                        kv_h,
                        head_dim,
                        v_row_bytes,
                        self.max_seq_len,
                        n_kv,
                        filled,
                    );
                    t += 4;
                }
                while t < batch {
                    let pos = base_pos + t;
                    let q_head = &q_ref[t * q_dim + head_off..t * q_dim + head_off + head_dim];
                    let att_head = &mut att_scratch[..pos + 1];
                    let out_head = unsafe {
                        core::slice::from_raw_parts_mut(out_ptr.add(t * q_dim + head_off), head_dim)
                    };
                    self.attention_head(
                        out_head,
                        att_head,
                        q_head,
                        layer_base,
                        kv_dim,
                        kv_h,
                        head_dim,
                        inv_sqrt_hd,
                    );
                    t += 1;
                }
            }
        }
    }
}

/// Explicit memory budget for a loaded `LlamaModel` and its `LlamaSession`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LlamaMemoryBudget {
    pub weights_bytes: usize,
    pub weight_tensor_count: usize,
    pub kv_cache_bytes: usize,
    pub kv_cache_dtype: KvCacheDtype,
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
    attn_norm: Vec<f32>,           // [dim]
    wq: WeightMatrix,              // [q_dim, dim]
    bq: Option<Vec<f32>>,          // [q_dim] (Qwen2)
    wk: WeightMatrix,              // [kv_dim, dim]
    bk: Option<Vec<f32>>,          // [kv_dim] (Qwen2)
    wv: WeightMatrix,              // [kv_dim, dim]
    bv: Option<Vec<f32>>,          // [kv_dim] (Qwen2)
    attn_q_norm: Option<Vec<f32>>, // [head_dim] (Qwen3)
    attn_k_norm: Option<Vec<f32>>, // [head_dim] (Qwen3)
    wo: WeightMatrix,              // [dim, q_dim]
    ffn_norm: Vec<f32>,            // [dim]
    w_gate: WeightMatrix,          // [hidden_dim, dim]
    w_up: WeightMatrix,            // [hidden_dim, dim]
    w_down: WeightMatrix,          // [dim, hidden_dim]
}

/// Loaded Llama / Qwen2 / Qwen3 causal language model.
#[derive(Debug, Clone)]
pub struct LlamaModel {
    pub config: LlamaConfig,
    pub tokenizer: Tokenizer,
    token_embd: WeightMatrix,     // [vocab_size, dim]
    rope_freqs: Option<Vec<f32>>, // [rope_dim / 2] (Llama 3.2 frequency scaling)
    layers: Vec<TransformerLayer>,
    output_norm: Vec<f32>,               // [dim]
    output_weight: Option<WeightMatrix>, // [vocab_size, dim]; None => tied to token_embd
    weights_bytes: usize,
    weight_tensor_count: usize,
    model_format: crate::model_format::ModelFormat,
}

/// Pre-allocated generation state (KV cache + scratch buffers) for `LlamaModel`.
#[derive(Debug, Clone)]
pub struct LlamaSession {
    max_seq_len: usize,
    block_count: usize,
    kv_dim: usize,
    pos: usize,
    // Layout: [layer][kv_head][t][head_dim]
    kv_cache: KvCache,
    // Reusable scratch buffers (zero allocations per token)
    x: Vec<f32>,
    xb: Vec<f32>,
    xb2: Vec<f32>,
    q: Vec<f32>,
    att_out: Vec<f32>,
    k: Vec<f32>,
    v: Vec<f32>,
    att: Vec<f32>,
    hb: Vec<f32>,
    hb2: Vec<f32>,
    logits: Vec<f32>,
}

/// Minimum number of attended positions (including the new token) at which
/// single-token decode distributes attention heads through runner.parallel_for.
///
/// Measured on 2026-12-30 with SmolLM2 Q4_K_M (8 threads, x86-64): always-parallel
/// decode was slower than the serial loop for short prompts, e.g. 1.7B with f16 KV
/// after 5 tokens (0.85x) and 135M with f16 KV after 5/16/32 tokens (0.87-0.93x).
/// Every 1.7B configuration from 64 prompt tokens upward was faster on both x86-64
/// and Raspberry Pi 5. 32 is a compromise; both paths are bit-identical.
const DECODE_PARALLEL_HEADS_MIN_CTX: usize = 32;

impl LlamaSession {
    /// Single-token multi-head / grouped-query causal self-attention.
    #[allow(clippy::too_many_arguments)]
    #[inline]
    fn decode_attention(
        &mut self,
        pos: usize,
        layer_base: usize,
        n_heads: usize,
        head_dim: usize,
        kv_mul: usize,
        inv_sqrt_hd: f32,
        runner: &dyn MatvecRunner,
        parallel: bool,
    ) {
        let session = self;
        let kv_dim = session.kv_dim;
        if parallel {
            let kv_cache = &session.kv_cache;
            let q_ref: &[f32] = &session.q;
            let att_addr = session.att.as_mut_ptr() as usize;
            let out_addr = session.att_out.as_mut_ptr() as usize;
            let max_seq_len = session.max_seq_len;
            debug_assert!(session.att.len() >= n_heads * max_seq_len);
            debug_assert!(session.att_out.len() >= n_heads * head_dim);
            runner.parallel_for(n_heads, &|h_start, h_end| {
                let att_ptr = att_addr as *mut f32;
                let out_ptr = out_addr as *mut f32;
                for h in h_start..h_end {
                    // SAFETY: ranges [h_start, h_end) partition 0..n_heads, so each head's
                    // slices are disjoint and accessed by exactly one worker; the pointers
                    // stay valid until `parallel_for` returns.
                    let (q_head, att_head, out_head) = unsafe {
                        (
                            &q_ref[h * head_dim..(h + 1) * head_dim],
                            core::slice::from_raw_parts_mut(att_ptr.add(h * max_seq_len), pos + 1),
                            core::slice::from_raw_parts_mut(out_ptr.add(h * head_dim), head_dim),
                        )
                    };
                    let kv_h = h / kv_mul;
                    kv_cache.attention_head(
                        out_head,
                        att_head,
                        q_head,
                        layer_base,
                        kv_dim,
                        kv_h,
                        head_dim,
                        inv_sqrt_hd,
                    );
                }
            });
        } else {
            for h in 0..n_heads {
                let q_head = &session.q[h * head_dim..(h + 1) * head_dim];
                let att_head =
                    &mut session.att[h * session.max_seq_len..h * session.max_seq_len + pos + 1];
                let kv_h = h / kv_mul;
                let out_head = &mut session.att_out[h * head_dim..(h + 1) * head_dim];
                session.kv_cache.attention_head(
                    out_head,
                    att_head,
                    q_head,
                    layer_base,
                    kv_dim,
                    kv_h,
                    head_dim,
                    inv_sqrt_hd,
                );
            }
        }
    }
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

    /// Storage precision of the pre-allocated K and V cache arrays.
    pub fn kv_cache_dtype(&self) -> KvCacheDtype {
        self.kv_cache.dtype()
    }

    /// Exact byte size of the pre-allocated K and V cache arrays.
    pub fn kv_cache_bytes(&self) -> usize {
        self.kv_cache.bytes()
    }

    /// Exact byte size of reusable scratch buffers.
    pub fn scratch_bytes(&self) -> usize {
        let floats = self.x.len()
            + self.xb.len()
            + self.xb2.len()
            + self.q.len()
            + self.att_out.len()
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

    /// Storage precision of the underlying KV cache (`F32` or `F16`).
    pub fn kv_cache_dtype(&self) -> KvCacheDtype {
        self.inner.kv_cache_dtype()
    }

    /// Exact byte size of the underlying K and V cache arrays.
    pub fn kv_cache_bytes(&self) -> usize {
        self.inner.kv_cache_bytes()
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

    /// Load a Llama, Qwen2/Qwen2.5, or Qwen3 causal LM from a parsed `GgufFile`.
    pub fn from_gguf(gguf: &GgufFile<'_>) -> Result<Self, EngineError> {
        let arch = gguf.get_str("general.architecture").unwrap_or("llama");
        let rope_type = match arch {
            "llama" => RopeType::Norm,
            "qwen2" | "qwen3" => RopeType::Neox,
            _ => {
                return Err(EngineError::InvalidModel(format!(
                    "unsupported GGUF architecture '{arch}' (supported: 'llama', 'qwen2', 'qwen3')"
                )));
            }
        };

        let tokenizer = Tokenizer::from_gguf(gguf)?;
        let vocab_size = tokenizer.vocab_size();

        let req_usize = |suffix: &str| -> Result<usize, EngineError> {
            let key = format!("{arch}.{suffix}");
            gguf.get_usize(&key).ok_or_else(|| {
                EngineError::InvalidModel(format!("missing required metadata '{key}'"))
            })
        };
        let opt_usize =
            |suffix: &str| -> Option<usize> { gguf.get_usize(&format!("{arch}.{suffix}")) };
        let opt_f32 = |suffix: &str| -> Option<f32> { gguf.get_f32(&format!("{arch}.{suffix}")) };

        let context_length = req_usize("context_length")?;
        let embedding_length = req_usize("embedding_length")?;
        let block_count = req_usize("block_count")?;
        let feed_forward_length = req_usize("feed_forward_length")?;
        let attention_head_count = req_usize("attention.head_count")?;
        let attention_head_count_kv =
            opt_usize("attention.head_count_kv").unwrap_or(attention_head_count);
        let rms_norm_eps = opt_f32("attention.layer_norm_rms_epsilon").unwrap_or(1e-5);
        let rope_freq_base = opt_f32("rope.freq_base").unwrap_or(10_000.0);

        if context_length == 0
            || embedding_length == 0
            || block_count == 0
            || feed_forward_length == 0
            || attention_head_count == 0
            || attention_head_count_kv == 0
        {
            return Err(EngineError::InvalidModel(String::from(
                "model hyperparameters must all be non-zero",
            )));
        }
        if !attention_head_count.is_multiple_of(attention_head_count_kv) {
            return Err(EngineError::InvalidModel(format!(
                "head_count ({attention_head_count}) not divisible by head_count_kv ({attention_head_count_kv})"
            )));
        }
        let head_dim = match opt_usize("attention.key_length") {
            Some(kd) if kd > 0 => kd,
            Some(_) => {
                return Err(EngineError::InvalidModel(String::from(
                    "attention.key_length must be non-zero",
                )));
            }
            None => {
                if !embedding_length.is_multiple_of(attention_head_count) {
                    return Err(EngineError::InvalidModel(format!(
                        "embedding_length ({embedding_length}) not divisible by head_count ({attention_head_count})"
                    )));
                }
                embedding_length / attention_head_count
            }
        };
        if let Some(vd) = opt_usize("attention.value_length")
            && vd != head_dim
        {
            return Err(EngineError::InvalidModel(format!(
                "attention.value_length ({vd}) != attention.key_length ({head_dim}) is not supported"
            )));
        }
        let rope_dimension_count = opt_usize("rope.dimension_count").unwrap_or(head_dim);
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
            attention_head_dim: head_dim,
            rms_norm_eps,
            rope_freq_base,
            rope_dimension_count,
            rope_type,
        };

        let dim = config.embedding_length;
        let q_dim = config.q_dim();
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

        let load_opt_1d = |name: &str,
                           expected_len: usize,
                           bytes: &mut usize,
                           count: &mut usize|
         -> Result<Option<Vec<f32>>, EngineError> {
            if gguf.tensor_info(name).is_none() {
                return Ok(None);
            }
            load_norm_1d(name, expected_len, bytes, count).map(Some)
        };

        // GGML 2D order: [ne0 = cols (in_dim), ne1 = rows (out_dim)]
        let token_embd = load_matrix(
            "token_embd.weight",
            vocab_size,
            dim,
            &mut weights_bytes,
            &mut weight_tensor_count,
        )?;
        let rope_freqs = load_opt_1d(
            "rope_freqs.weight",
            rope_dimension_count / 2,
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
                q_dim,
                dim,
                &mut weights_bytes,
                &mut weight_tensor_count,
            )?;
            let bq = load_opt_1d(
                &format!("blk.{i}.attn_q.bias"),
                q_dim,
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
            let bk = load_opt_1d(
                &format!("blk.{i}.attn_k.bias"),
                kv_dim,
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
            let bv = load_opt_1d(
                &format!("blk.{i}.attn_v.bias"),
                kv_dim,
                &mut weights_bytes,
                &mut weight_tensor_count,
            )?;
            let attn_q_norm = load_opt_1d(
                &format!("blk.{i}.attn_q_norm.weight"),
                head_dim,
                &mut weights_bytes,
                &mut weight_tensor_count,
            )?;
            let attn_k_norm = load_opt_1d(
                &format!("blk.{i}.attn_k_norm.weight"),
                head_dim,
                &mut weights_bytes,
                &mut weight_tensor_count,
            )?;
            let wo = load_matrix(
                &format!("blk.{i}.attn_output.weight"),
                dim,
                q_dim,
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
                bq,
                wk,
                bk,
                wv,
                bv,
                attn_q_norm,
                attn_k_norm,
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

        let fallback = layers
            .first()
            .map(|l| l.wq.dtype())
            .unwrap_or_else(|| token_embd.dtype());
        let model_format = crate::model_format::ModelFormat::from_gguf(gguf, fallback);
        Ok(Self {
            config,
            tokenizer,
            token_embd,
            rope_freqs,
            layers,
            output_norm,
            output_weight,
            weights_bytes,
            weight_tensor_count,
            model_format,
        })
    }

    /// File-level format label and summary of all stored GGUF tensors.
    pub fn model_format(&self) -> &crate::model_format::ModelFormat {
        &self.model_format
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

    /// Compute explicit memory budget for weights, `F32` KV cache, and scratch buffers.
    pub fn memory_budget(
        &self,
        max_seq_len: Option<usize>,
    ) -> Result<LlamaMemoryBudget, EngineError> {
        self.memory_budget_with_kv_dtype(max_seq_len, KvCacheDtype::F32)
    }

    /// Compute explicit memory budget for weights, KV cache of `kv_dtype`, and scratch buffers.
    pub fn memory_budget_with_kv_dtype(
        &self,
        max_seq_len: Option<usize>,
        kv_dtype: KvCacheDtype,
    ) -> Result<LlamaMemoryBudget, EngineError> {
        let seq = max_seq_len.unwrap_or(self.config.context_length);
        if seq == 0 || seq > self.config.context_length {
            return Err(EngineError::InvalidArgument(format!(
                "max_seq_len ({seq}) must be in 1..={}",
                self.config.context_length
            )));
        }
        if kv_dtype.requires_head_dim_multiple_of_32() && !self.config.head_dim().is_multiple_of(32)
        {
            return Err(EngineError::InvalidArgument(format!(
                "{kv_dtype} KV cache requires head_dim ({}) to be a multiple of 32",
                self.config.head_dim()
            )));
        }
        let kv_side_elems = self
            .config
            .block_count
            .checked_mul(seq)
            .and_then(|v| v.checked_mul(self.config.kv_dim()))
            .ok_or(EngineError::Overflow("kv_cache_bytes"))?;
        let kv_cache_bytes = kv_dtype
            .kv_bytes_for_side_elements(kv_side_elems)
            .ok_or(EngineError::Overflow("kv_cache_bytes"))?;

        let dim = self.config.embedding_length;
        let q_dim = self.config.q_dim();
        let kv_dim = self.config.kv_dim();
        let hidden = self.config.feed_forward_length;
        let att_elems = self
            .config
            .attention_head_count
            .checked_mul(seq)
            .ok_or(EngineError::Overflow("att scratch"))?;
        let scratch_elems =
            3 * dim + 2 * q_dim + 2 * kv_dim + att_elems + 2 * hidden + self.config.vocab_size;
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
            kv_cache_dtype: kv_dtype,
            scratch_bytes,
            total_bytes,
            max_seq_len: seq,
        })
    }

    /// Allocate a fixed-size `LlamaSession` (`F32` KV cache + scratch buffers).
    pub fn new_session(&self, max_seq_len: Option<usize>) -> Result<LlamaSession, EngineError> {
        self.new_session_with_kv_dtype(max_seq_len, KvCacheDtype::F32)
    }

    /// Allocate a fixed-size `LlamaSession` with an explicit KV-cache storage dtype.
    pub fn new_session_with_kv_dtype(
        &self,
        max_seq_len: Option<usize>,
        kv_dtype: KvCacheDtype,
    ) -> Result<LlamaSession, EngineError> {
        let budget = self.memory_budget_with_kv_dtype(max_seq_len, kv_dtype)?;
        let seq = budget.max_seq_len;
        let dim = self.config.embedding_length;
        let q_dim = self.config.q_dim();
        let kv_dim = self.config.kv_dim();
        let hidden = self.config.feed_forward_length;

        Ok(LlamaSession {
            max_seq_len: seq,
            block_count: self.config.block_count,
            kv_dim,
            pos: 0,
            kv_cache: KvCache::new_with_dtype(self.config.block_count, seq, kv_dim, kv_dtype),
            x: vec![0.0; dim],
            xb: vec![0.0; dim],
            xb2: vec![0.0; dim],
            q: vec![0.0; q_dim],
            att_out: vec![0.0; q_dim],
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

            // Q, K, V projections + optional QKV biases (Qwen2)
            runner.matvec(&mut session.q, &layer.wq, &session.xb);
            if let Some(ref bq) = layer.bq {
                add_bias_in_place(&mut session.q, bq);
            }
            runner.matvec(&mut session.k, &layer.wk, &session.xb);
            if let Some(ref bk) = layer.bk {
                add_bias_in_place(&mut session.k, bk);
            }
            runner.matvec(&mut session.v, &layer.wv, &session.xb);
            if let Some(ref bv) = layer.bv {
                add_bias_in_place(&mut session.v, bv);
            }

            // Optional per-head QK-norm (Qwen3) before RoPE
            if let Some(ref q_norm) = layer.attn_q_norm {
                rmsnorm_heads_in_place(&mut session.q, n_heads, head_dim, q_norm, eps);
            }
            if let Some(ref k_norm) = layer.attn_k_norm {
                rmsnorm_heads_in_place(&mut session.k, n_kv_heads, head_dim, k_norm, eps);
            }

            // RoPE on Q and K
            let rope_type = self.config.rope_type;
            let rope_freqs = self.rope_freqs.as_deref();
            apply_rope_ext(
                &mut session.q,
                n_heads,
                head_dim,
                rope_dim,
                pos,
                freq_base,
                rope_type,
                rope_freqs,
            );
            apply_rope_ext(
                &mut session.k,
                n_kv_heads,
                head_dim,
                rope_dim,
                pos,
                freq_base,
                rope_type,
                rope_freqs,
            );

            // Store K and V into KV cache at [layer_idx][pos]
            let layer_base = layer_idx * session.max_seq_len * kv_dim;
            session
                .kv_cache
                .store_kv(layer_base, pos, kv_dim, head_dim, &session.k, &session.v);

            // Multi-head / Grouped-query causal self-attention.
            // Above the threshold, attention heads run in parallel as in batched prefill:
            // each head owns disjoint slices of session.att and session.att_out and runs
            // exactly the same attention_head math in the same order, so results are
            // bit-identical to the serial loop used for shorter contexts. No extra scratch
            // is allocated; the no_std default runner executes the ranges sequentially.
            session.decode_attention(
                pos,
                layer_base,
                n_heads,
                head_dim,
                kv_mul,
                inv_sqrt_hd,
                runner,
                pos + 1 >= DECODE_PARALLEL_HEADS_MIN_CTX,
            );
            // Output projection + residual
            runner.matvec(&mut session.xb2, &layer.wo, &session.att_out);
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

    /// Process a micro-batch of `B >= 2` tokens starting at `session.pos`,
    /// reusing every layer weight matrix across all `B` tokens and computing
    /// the final LM head only for the last token when `compute_final_logits` is true.
    fn forward_batch_inner(
        &self,
        session: &mut LlamaSession,
        tokens: &[u32],
        runner: &dyn MatvecRunner,
        scratch: &mut BatchScratch,
        compute_final_logits: bool,
    ) -> Result<(), EngineError> {
        let batch = tokens.len();
        debug_assert!(batch >= 2);

        let base_pos = session.pos;
        let dim = self.config.embedding_length;
        let q_dim = self.config.q_dim();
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

        let x = &mut scratch.x[..batch * dim];
        let xb = &mut scratch.xb[..batch * dim];
        let q = &mut scratch.q[..batch * q_dim];
        let att_out = &mut scratch.att_out[..batch * q_dim];
        let k = &mut scratch.k[..batch * kv_dim];
        let v = &mut scratch.v[..batch * kv_dim];
        let hb = &mut scratch.hb[..batch * hidden];
        let hb2 = &mut scratch.hb2[..batch * hidden];

        // 1. Token embedding lookup for all B tokens
        for (t, &tok) in tokens.iter().enumerate() {
            self.token_embd
                .copy_row_f32(tok as usize, &mut x[t * dim..(t + 1) * dim]);
        }

        // 2. Transformer layers (each weight matrix streamed once per micro-batch)
        for (layer_idx, layer) in self.layers.iter().enumerate() {
            // Attention RMSNorm (parallelized over tokens for larger batches)
            if batch >= 16 {
                let x_ref: &[f32] = x;
                let norm_ref: &[f32] = &layer.attn_norm;
                let xb_addr = xb.as_mut_ptr() as usize;
                runner.parallel_for(batch, &|t_start, t_end| {
                    let xb_ptr = xb_addr as *mut f32;
                    for t in t_start..t_end {
                        // SAFETY: disjoint token slices [t*dim..(t+1)*dim] per worker.
                        let dst =
                            unsafe { core::slice::from_raw_parts_mut(xb_ptr.add(t * dim), dim) };
                        rmsnorm(dst, &x_ref[t * dim..(t + 1) * dim], norm_ref, eps);
                    }
                });
            } else {
                for t in 0..batch {
                    rmsnorm(
                        &mut xb[t * dim..(t + 1) * dim],
                        &x[t * dim..(t + 1) * dim],
                        &layer.attn_norm,
                        eps,
                    );
                }
            }

            // Batched Q, K, V projections (share one quantized activation batch)
            runner.matmul_many(
                &mut [(q, &layer.wq), (k, &layer.wk), (v, &layer.wv)],
                xb,
                batch,
            );

            // Optional biases + QK-norm + RoPE + KV cache store at positions [base_pos .. base_pos + batch)
            // Parallelized over tokens: each token owns disjoint Q/K/V slices and disjoint KV cache rows.
            let rope_type = self.config.rope_type;
            let rope_freqs = self.rope_freqs.as_deref();
            let layer_base = layer_idx * session.max_seq_len * kv_dim;
            let bq = layer.bq.as_deref();
            let bk = layer.bk.as_deref();
            let bv = layer.bv.as_deref();
            let q_norm = layer.attn_q_norm.as_deref();
            let k_norm = layer.attn_k_norm.as_deref();
            if batch >= 16 {
                let q_addr = q.as_mut_ptr() as usize;
                let k_addr = k.as_mut_ptr() as usize;
                let v_addr = v.as_mut_ptr() as usize;
                match &mut session.kv_cache.storage {
                    KvStorage::F32 { key, val } => {
                        let key_addr = key.as_mut_ptr() as usize;
                        let val_addr = val.as_mut_ptr() as usize;
                        let kv_max_seq_len = session.max_seq_len;
                        runner.parallel_for(batch, &|t_start, t_end| {
                            let q_ptr = q_addr as *mut f32;
                            let k_ptr = k_addr as *mut f32;
                            let v_ptr = v_addr as *mut f32;
                            let key_ptr = key_addr as *mut f32;
                            let val_ptr = val_addr as *mut f32;
                            for t in t_start..t_end {
                                let pos = base_pos + t;
                                // SAFETY: disjoint token slices per worker.
                                let q_tok = unsafe {
                                    core::slice::from_raw_parts_mut(q_ptr.add(t * q_dim), q_dim)
                                };
                                let k_tok = unsafe {
                                    core::slice::from_raw_parts_mut(k_ptr.add(t * kv_dim), kv_dim)
                                };
                                let v_tok = unsafe {
                                    core::slice::from_raw_parts_mut(v_ptr.add(t * kv_dim), kv_dim)
                                };
                                if let Some(b) = bq {
                                    add_bias_in_place(q_tok, b);
                                }
                                if let Some(b) = bk {
                                    add_bias_in_place(k_tok, b);
                                }
                                if let Some(b) = bv {
                                    add_bias_in_place(v_tok, b);
                                }
                                if let Some(w) = q_norm {
                                    rmsnorm_heads_in_place(q_tok, n_heads, head_dim, w, eps);
                                }
                                if let Some(w) = k_norm {
                                    rmsnorm_heads_in_place(k_tok, n_kv_heads, head_dim, w, eps);
                                }
                                apply_rope_qk_ext(
                                    q_tok, n_heads, k_tok, n_kv_heads, head_dim, rope_dim, pos,
                                    freq_base, rope_type, rope_freqs,
                                );
                                // Blocked KV layout: completed blocks [kv_head][block_len][head_dim], open block position-major.
                                for kv_h in 0..kv_dim / head_dim {
                                    let src = kv_h * head_dim;
                                    let dst = kv_off(
                                        layer_base,
                                        pos,
                                        kv_dim,
                                        kv_h,
                                        head_dim,
                                        kv_max_seq_len,
                                        kv_dim / head_dim,
                                        0,
                                    );
                                    unsafe {
                                        core::ptr::copy_nonoverlapping(
                                            k_tok.as_ptr().add(src),
                                            key_ptr.add(dst),
                                            head_dim,
                                        );
                                        core::ptr::copy_nonoverlapping(
                                            v_tok.as_ptr().add(src),
                                            val_ptr.add(dst),
                                            head_dim,
                                        );
                                    }
                                }
                            }
                        });
                    }
                    KvStorage::F16 { key, val } => {
                        let key_addr = key.as_mut_ptr() as usize;
                        let val_addr = val.as_mut_ptr() as usize;
                        let kv_max_seq_len = session.max_seq_len;
                        runner.parallel_for(batch, &|t_start, t_end| {
                            let q_ptr = q_addr as *mut f32;
                            let k_ptr = k_addr as *mut f32;
                            let v_ptr = v_addr as *mut f32;
                            let key_ptr = key_addr as *mut u16;
                            let val_ptr = val_addr as *mut u16;
                            for t in t_start..t_end {
                                let pos = base_pos + t;
                                // SAFETY: disjoint token slices per worker.
                                let q_tok = unsafe {
                                    core::slice::from_raw_parts_mut(q_ptr.add(t * q_dim), q_dim)
                                };
                                let k_tok = unsafe {
                                    core::slice::from_raw_parts_mut(k_ptr.add(t * kv_dim), kv_dim)
                                };
                                let v_tok = unsafe {
                                    core::slice::from_raw_parts_mut(v_ptr.add(t * kv_dim), kv_dim)
                                };
                                if let Some(b) = bq {
                                    add_bias_in_place(q_tok, b);
                                }
                                if let Some(b) = bk {
                                    add_bias_in_place(k_tok, b);
                                }
                                if let Some(b) = bv {
                                    add_bias_in_place(v_tok, b);
                                }
                                if let Some(w) = q_norm {
                                    rmsnorm_heads_in_place(q_tok, n_heads, head_dim, w, eps);
                                }
                                if let Some(w) = k_norm {
                                    rmsnorm_heads_in_place(k_tok, n_kv_heads, head_dim, w, eps);
                                }
                                apply_rope_qk_ext(
                                    q_tok, n_heads, k_tok, n_kv_heads, head_dim, rope_dim, pos,
                                    freq_base, rope_type, rope_freqs,
                                );
                                // Blocked KV layout: completed blocks [kv_head][block_len][head_dim], open block position-major.
                                for kv_h in 0..kv_dim / head_dim {
                                    let src = kv_h * head_dim;
                                    let dst = kv_off(
                                        layer_base,
                                        pos,
                                        kv_dim,
                                        kv_h,
                                        head_dim,
                                        kv_max_seq_len,
                                        kv_dim / head_dim,
                                        0,
                                    );
                                    let dst_k = unsafe {
                                        core::slice::from_raw_parts_mut(key_ptr.add(dst), head_dim)
                                    };
                                    let dst_v = unsafe {
                                        core::slice::from_raw_parts_mut(val_ptr.add(dst), head_dim)
                                    };
                                    f32_slice_to_f16(dst_k, &k_tok[src..src + head_dim]);
                                    f32_slice_to_f16(dst_v, &v_tok[src..src + head_dim]);
                                }
                            }
                        });
                    }
                    KvStorage::Q8_0 { key, val } => {
                        let key_addr = key.as_mut_ptr() as usize;
                        let val_addr = val.as_mut_ptr() as usize;
                        let kv_max_seq_len = session.max_seq_len;
                        let n_kv = kv_dim / head_dim;
                        let row_bytes = (head_dim / 32) * 34;
                        let stride_bytes = n_kv * row_bytes;
                        let layer_base_bytes = (layer_base / 32) * 34;
                        runner.parallel_for(batch, &|t_start, t_end| {
                            let q_ptr = q_addr as *mut f32;
                            let k_ptr = k_addr as *mut f32;
                            let v_ptr = v_addr as *mut f32;
                            let key_ptr = key_addr as *mut u8;
                            let val_ptr = val_addr as *mut u8;
                            for t in t_start..t_end {
                                let pos = base_pos + t;
                                // SAFETY: disjoint token slices per worker.
                                let q_tok = unsafe {
                                    core::slice::from_raw_parts_mut(q_ptr.add(t * q_dim), q_dim)
                                };
                                let k_tok = unsafe {
                                    core::slice::from_raw_parts_mut(k_ptr.add(t * kv_dim), kv_dim)
                                };
                                let v_tok = unsafe {
                                    core::slice::from_raw_parts_mut(v_ptr.add(t * kv_dim), kv_dim)
                                };
                                if let Some(b) = bq {
                                    add_bias_in_place(q_tok, b);
                                }
                                if let Some(b) = bk {
                                    add_bias_in_place(k_tok, b);
                                }
                                if let Some(b) = bv {
                                    add_bias_in_place(v_tok, b);
                                }
                                if let Some(w) = q_norm {
                                    rmsnorm_heads_in_place(q_tok, n_heads, head_dim, w, eps);
                                }
                                if let Some(w) = k_norm {
                                    rmsnorm_heads_in_place(k_tok, n_kv_heads, head_dim, w, eps);
                                }
                                apply_rope_qk_ext(
                                    q_tok, n_heads, k_tok, n_kv_heads, head_dim, rope_dim, pos,
                                    freq_base, rope_type, rope_freqs,
                                );
                                for kv_h in 0..n_kv {
                                    let src = kv_h * head_dim;
                                    let dst = kv_off(
                                        layer_base_bytes,
                                        pos,
                                        stride_bytes,
                                        kv_h,
                                        row_bytes,
                                        kv_max_seq_len,
                                        n_kv,
                                        0,
                                    );
                                    let dst_k = unsafe {
                                        core::slice::from_raw_parts_mut(key_ptr.add(dst), row_bytes)
                                    };
                                    let dst_v = unsafe {
                                        core::slice::from_raw_parts_mut(val_ptr.add(dst), row_bytes)
                                    };
                                    crate::quant::quantize_row_q8_0(
                                        &k_tok[src..src + head_dim],
                                        dst_k,
                                        KernelBackend::auto(),
                                    );
                                    crate::quant::quantize_row_q8_0(
                                        &v_tok[src..src + head_dim],
                                        dst_v,
                                        KernelBackend::auto(),
                                    );
                                }
                            }
                        });
                    }
                    KvStorage::Q8kQ4v { key, val } => {
                        let key_addr = key.as_mut_ptr() as usize;
                        let val_addr = val.as_mut_ptr() as usize;
                        let kv_max_seq_len = session.max_seq_len;
                        let n_kv = kv_dim / head_dim;
                        let k_row_bytes = (head_dim / 32) * 34;
                        let k_stride_bytes = n_kv * k_row_bytes;
                        let k_layer_base_bytes = (layer_base / 32) * 34;
                        let v_row_bytes = (head_dim / 32) * 20;
                        let v_stride_bytes = n_kv * v_row_bytes;
                        let v_layer_base_bytes = (layer_base / 32) * 20;
                        runner.parallel_for(batch, &|t_start, t_end| {
                            let q_ptr = q_addr as *mut f32;
                            let k_ptr = k_addr as *mut f32;
                            let v_ptr = v_addr as *mut f32;
                            let key_ptr = key_addr as *mut u8;
                            let val_ptr = val_addr as *mut u8;
                            for t in t_start..t_end {
                                let pos = base_pos + t;
                                // SAFETY: disjoint token slices per worker.
                                let q_tok = unsafe {
                                    core::slice::from_raw_parts_mut(q_ptr.add(t * q_dim), q_dim)
                                };
                                let k_tok = unsafe {
                                    core::slice::from_raw_parts_mut(k_ptr.add(t * kv_dim), kv_dim)
                                };
                                let v_tok = unsafe {
                                    core::slice::from_raw_parts_mut(v_ptr.add(t * kv_dim), kv_dim)
                                };
                                if let Some(b) = bq {
                                    add_bias_in_place(q_tok, b);
                                }
                                if let Some(b) = bk {
                                    add_bias_in_place(k_tok, b);
                                }
                                if let Some(b) = bv {
                                    add_bias_in_place(v_tok, b);
                                }
                                if let Some(w) = q_norm {
                                    rmsnorm_heads_in_place(q_tok, n_heads, head_dim, w, eps);
                                }
                                if let Some(w) = k_norm {
                                    rmsnorm_heads_in_place(k_tok, n_kv_heads, head_dim, w, eps);
                                }
                                apply_rope_qk_ext(
                                    q_tok, n_heads, k_tok, n_kv_heads, head_dim, rope_dim, pos,
                                    freq_base, rope_type, rope_freqs,
                                );
                                for kv_h in 0..n_kv {
                                    let src = kv_h * head_dim;
                                    let dk = kv_off(
                                        k_layer_base_bytes,
                                        pos,
                                        k_stride_bytes,
                                        kv_h,
                                        k_row_bytes,
                                        kv_max_seq_len,
                                        n_kv,
                                        0,
                                    );
                                    let dv = kv_off(
                                        v_layer_base_bytes,
                                        pos,
                                        v_stride_bytes,
                                        kv_h,
                                        v_row_bytes,
                                        kv_max_seq_len,
                                        n_kv,
                                        0,
                                    );
                                    let dst_k = unsafe {
                                        core::slice::from_raw_parts_mut(
                                            key_ptr.add(dk),
                                            k_row_bytes,
                                        )
                                    };
                                    let dst_v = unsafe {
                                        core::slice::from_raw_parts_mut(
                                            val_ptr.add(dv),
                                            v_row_bytes,
                                        )
                                    };
                                    crate::quant::quantize_row_q8_0(
                                        &k_tok[src..src + head_dim],
                                        dst_k,
                                        KernelBackend::auto(),
                                    );
                                    quantize_row_q4_1(&v_tok[src..src + head_dim], dst_v);
                                }
                            }
                        });
                    }
                }
                session.kv_cache.finish_blocks(
                    layer_base,
                    base_pos,
                    base_pos + batch,
                    kv_dim,
                    head_dim,
                );
            } else {
                for t in 0..batch {
                    let pos = base_pos + t;
                    let q_tok = &mut q[t * q_dim..(t + 1) * q_dim];
                    let k_tok = &mut k[t * kv_dim..(t + 1) * kv_dim];
                    let v_tok = &mut v[t * kv_dim..(t + 1) * kv_dim];
                    if let Some(b) = bq {
                        add_bias_in_place(q_tok, b);
                    }
                    if let Some(b) = bk {
                        add_bias_in_place(k_tok, b);
                    }
                    if let Some(b) = bv {
                        add_bias_in_place(v_tok, b);
                    }
                    if let Some(w) = q_norm {
                        rmsnorm_heads_in_place(q_tok, n_heads, head_dim, w, eps);
                    }
                    if let Some(w) = k_norm {
                        rmsnorm_heads_in_place(k_tok, n_kv_heads, head_dim, w, eps);
                    }
                    apply_rope_qk_ext(
                        q_tok, n_heads, k_tok, n_kv_heads, head_dim, rope_dim, pos, freq_base,
                        rope_type, rope_freqs,
                    );

                    session
                        .kv_cache
                        .store_kv(layer_base, pos, kv_dim, head_dim, k_tok, v_tok);
                }
            }

            // Causal Multi-Head / Grouped-Query self-attention (token t attends to 0..=base_pos+t).
            // Parallelized over attention heads: each head `h` owns disjoint slices of
            // `session.att[h * max_seq_len ..]` and `att_out[t * q_dim + h * head_dim ..]`, and
            // looping `t` inside `h` keeps each head's K/V cache hot in L1/L2 across all `batch` tokens.
            {
                let kv_cache = &session.kv_cache;
                let q_ref: &[f32] = q;
                let out_addr = att_out.as_mut_ptr() as usize;
                let max_len = base_pos + batch;
                runner.parallel_for(n_heads, &|h_start, h_end| {
                    let out_ptr = out_addr as *mut f32;
                    let mut att_scratch = vec![0.0f32; 4 * max_len];
                    for h in h_start..h_end {
                        let kv_h = h / kv_mul;
                        let head_off = h * head_dim;
                        kv_cache.attention_head_batch(
                            out_ptr,
                            &mut att_scratch,
                            q_ref,
                            base_pos,
                            batch,
                            q_dim,
                            head_off,
                            layer_base,
                            kv_dim,
                            kv_h,
                            head_dim,
                            inv_sqrt_hd,
                        );
                    }
                });
            }

            // Batched output projection (into `xb`, length `batch * dim`) + fused residual & FFN RMSNorm
            runner.matmul(xb, &layer.wo, att_out, batch);
            if batch >= 16 {
                let norm_ref: &[f32] = &layer.ffn_norm;
                let x_addr = x.as_mut_ptr() as usize;
                let xb_addr = xb.as_mut_ptr() as usize;
                runner.parallel_for(batch, &|t_start, t_end| {
                    let x_ptr = x_addr as *mut f32;
                    let xb_ptr = xb_addr as *mut f32;
                    for t in t_start..t_end {
                        let off = t * dim;
                        // SAFETY: disjoint token slices [off..off+dim] per worker; each worker
                        // reads its own `xb` slice (output projection result) before overwriting it.
                        let x_tok = unsafe { core::slice::from_raw_parts_mut(x_ptr.add(off), dim) };
                        let xb_tok =
                            unsafe { core::slice::from_raw_parts_mut(xb_ptr.add(off), dim) };
                        for i in 0..dim {
                            x_tok[i] += xb_tok[i];
                        }
                        rmsnorm(xb_tok, x_tok, norm_ref, eps);
                    }
                });
            } else {
                for i in 0..(batch * dim) {
                    x[i] += xb[i];
                }
                for t in 0..batch {
                    rmsnorm(
                        &mut xb[t * dim..(t + 1) * dim],
                        &x[t * dim..(t + 1) * dim],
                        &layer.ffn_norm,
                        eps,
                    );
                }
            }

            // Batched SwiGLU: silu(gate(xb)) * up(xb) -> down (gate & up share one quantized batch)
            runner.matmul_many(&mut [(hb, &layer.w_gate), (hb2, &layer.w_up)], xb, batch);
            if batch >= 8 {
                let hb_addr = hb.as_mut_ptr() as usize;
                let hb2_ref: &[f32] = hb2;
                runner.parallel_for(batch, &|t_start, t_end| {
                    let hb_ptr = hb_addr as *mut f32;
                    for t in t_start..t_end {
                        let off = t * hidden;
                        // SAFETY: disjoint token slices [off..off+hidden] per worker.
                        let gate_tok =
                            unsafe { core::slice::from_raw_parts_mut(hb_ptr.add(off), hidden) };
                        crate::math::silu_mul_in_place(gate_tok, &hb2_ref[off..off + hidden]);
                    }
                });
            } else {
                for t in 0..batch {
                    crate::math::silu_mul_in_place(
                        &mut hb[t * hidden..(t + 1) * hidden],
                        &hb2[t * hidden..(t + 1) * hidden],
                    );
                }
            }
            runner.matmul(xb, &layer.w_down, hb, batch);

            // Residual
            for i in 0..(batch * dim) {
                x[i] += xb[i];
            }
        }

        // 3. Final RMSNorm + LM head only for the final prompt token
        if compute_final_logits {
            let last_x = &x[(batch - 1) * dim..batch * dim];
            rmsnorm(&mut session.xb, last_x, &self.output_norm, eps);
            let head_w = self.output_weight.as_ref().unwrap_or(&self.token_embd);
            runner.matvec(&mut session.logits, head_w, &session.xb);
        }

        session.pos = base_pos + batch;
        Ok(())
    }

    /// Prefill a non-empty prompt slice into `session` using `runner`, returning the last token's logits.
    ///
    /// Prompts with `tokens.len() > 1` are processed in micro-batches of up to
    /// [`PREFILL_BATCH_SIZE`] tokens so each layer weight matrix is streamed once per
    /// micro-batch instead of once per token, while preserving bit-exact parity with
    /// sequential single-token `forward_token_with`.
    pub fn prefill_with<'s>(
        &self,
        session: &'s mut LlamaSession,
        tokens: &[u32],
        runner: &dyn MatvecRunner,
    ) -> Result<&'s [f32], EngineError> {
        self.prefill_with_batch_size(session, tokens, runner, PREFILL_BATCH_SIZE)
    }

    /// Prefill a non-empty prompt slice into `session` using `runner` with an explicit
    /// micro-batch tile size `max_batch` (`1` forces sequential single-token prefill).
    pub fn prefill_with_batch_size<'s>(
        &self,
        session: &'s mut LlamaSession,
        tokens: &[u32],
        runner: &dyn MatvecRunner,
        max_batch: usize,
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
        if session.block_count != self.config.block_count || session.kv_dim != self.config.kv_dim()
        {
            return Err(EngineError::InvalidArgument(String::from(
                "session does not match model dimensions",
            )));
        }
        for &tok in tokens {
            if (tok as usize) >= self.config.vocab_size {
                return Err(EngineError::InvalidArgument(format!(
                    "token_id {tok} out of range for vocab_size {}",
                    self.config.vocab_size
                )));
            }
        }

        let batch_cap = max_batch.max(1);
        if batch_cap == 1 || tokens.len() == 1 {
            let last = tokens.len() - 1;
            for (idx, &tok) in tokens.iter().enumerate() {
                self.forward_token_inner(session, tok, runner, idx == last)?;
            }
            return Ok(&session.logits);
        }

        let max_chunk = tokens.len().min(batch_cap);
        let mut scratch = BatchScratch::new(
            self.config.embedding_length,
            self.config.q_dim(),
            self.config.kv_dim(),
            self.config.feed_forward_length,
            max_chunk,
        );

        let total_chunks = tokens.len().div_ceil(batch_cap);
        for (chunk_idx, chunk) in tokens.chunks(batch_cap).enumerate() {
            let is_last = chunk_idx + 1 == total_chunks;
            if chunk.len() == 1 {
                self.forward_token_inner(session, chunk[0], runner, is_last)?;
            } else {
                self.forward_batch_inner(session, chunk, runner, &mut scratch, is_last)?;
            }
        }
        Ok(&session.logits)
    }

    /// Prefill `tokens` into `session` with the same micro-batching as
    /// [`LlamaModel::prefill_with`], and hand the final-layer residual stream
    /// (before the output RMSNorm) of every position to `on_hidden`.
    ///
    /// `on_hidden(start, hidden)` is called once per micro-batch, where `hidden`
    /// holds `hidden.len() / embedding_length` consecutive positions beginning at
    /// absolute position `start` (the session position before the call plus the
    /// offset inside `tokens`). The transformer math is identical to
    /// `prefill_with`; only the LM head differs, so callers can project any
    /// position to logits without materializing `seq_len * vocab_size` logits.
    /// The LM head is not evaluated, so `session.logits()` is not updated.
    pub fn prefill_hidden_with(
        &self,
        session: &mut LlamaSession,
        tokens: &[u32],
        runner: &dyn MatvecRunner,
        on_hidden: &mut dyn FnMut(usize, &[f32]),
    ) -> Result<(), EngineError> {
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
        if session.block_count != self.config.block_count || session.kv_dim != self.config.kv_dim()
        {
            return Err(EngineError::InvalidArgument(String::from(
                "session does not match model dimensions",
            )));
        }
        for &tok in tokens {
            if (tok as usize) >= self.config.vocab_size {
                return Err(EngineError::InvalidArgument(format!(
                    "token_id {tok} out of range for vocab_size {}",
                    self.config.vocab_size
                )));
            }
        }

        let batch_cap = PREFILL_BATCH_SIZE;
        let mut scratch = BatchScratch::new(
            self.config.embedding_length,
            self.config.q_dim(),
            self.config.kv_dim(),
            self.config.feed_forward_length,
            tokens.len().min(batch_cap),
        );
        let dim = self.config.embedding_length;
        let mut single = vec![0.0f32; dim];

        for chunk in tokens.chunks(batch_cap) {
            let start = session.pos;
            if chunk.len() == 1 {
                self.forward_token_inner(session, chunk[0], runner, false)?;
                single.copy_from_slice(&session.x[..dim]);
                on_hidden(start, &single);
            } else {
                self.forward_batch_inner(session, chunk, runner, &mut scratch, false)?;
                on_hidden(start, &scratch.x[..chunk.len() * dim]);
            }
        }
        Ok(())
    }

    /// Apply the output RMSNorm and LM head to one residual-stream row `hidden`
    /// (as delivered by [`LlamaModel::prefill_hidden_with`]), writing
    /// `vocab_size` logits to `out`. Uses the same kernels as the decode path.
    pub fn project_hidden_to_logits(
        &self,
        hidden: &[f32],
        out: &mut [f32],
        runner: &dyn MatvecRunner,
    ) -> Result<(), EngineError> {
        let dim = self.config.embedding_length;
        let vocab = self.config.vocab_size;
        if hidden.len() != dim || out.len() != vocab {
            return Err(EngineError::InvalidArgument(format!(
                "project_hidden_to_logits expects hidden of length {dim} and out of length {vocab}"
            )));
        }
        let mut normed = vec![0.0f32; dim];
        rmsnorm(
            &mut normed,
            hidden,
            &self.output_norm,
            self.config.rms_norm_eps,
        );
        let head_w = self.output_weight.as_ref().unwrap_or(&self.token_embd);
        runner.matvec(out, head_w, &normed);
        Ok(())
    }

    /// Embedding width (`embedding_length`).
    pub fn embedding_length(&self) -> usize {
        self.config.embedding_length
    }

    /// Vocabulary size.
    pub fn vocab_size(&self) -> usize {
        self.config.vocab_size
    }

    /// Allocate an incremental [`LmSession`] (`F32` KV cache + scratch + recorded tokens).
    pub fn new_lm_session(&self, max_seq_len: Option<usize>) -> Result<LmSession, EngineError> {
        self.new_lm_session_with_kv_dtype(max_seq_len, KvCacheDtype::F32)
    }

    /// Allocate an incremental [`LmSession`] with an explicit KV-cache storage dtype.
    pub fn new_lm_session_with_kv_dtype(
        &self,
        max_seq_len: Option<usize>,
        kv_dtype: KvCacheDtype,
    ) -> Result<LmSession, EngineError> {
        Ok(LmSession {
            inner: self.new_session_with_kv_dtype(max_seq_len, kv_dtype)?,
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
                    ggml_kqv_weighted_sum(
                        out_h,
                        causal_scores,
                        &v_all,
                        0,
                        kv_dim,
                        kv_h,
                        head_dim,
                        0,
                        0,
                        0,
                    );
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
/// Largest head dimension handled by the position-outer single-query V kernels
/// (lane accumulators live on the stack); larger heads use the chunk-outer loop.
const PV_POS_OUTER_MAX_HEAD_DIM: usize = 256;

#[inline]
fn reduce16_lanes(lanes: &[f32; 16]) -> f32 {
    let mut y8 = [0.0f32; 8];
    for l in 0..8 {
        y8[l] = lanes[l] + lanes[l + 8];
    }
    let mut x4 = [0.0f32; 4];
    for l in 0..4 {
        x4[l] = y8[l] + y8[l + 4];
    }
    (x4[0] + x4[2]) + (x4[1] + x4[3])
}

/// Positions per block of the blocked KV-cache layout.
const KV_BLOCK: usize = 64;

/// Element offset of position t of KV head kv_h inside a layer.
///
/// lay selects the layout:
/// - lay == 0: linear layout, layer_base + kv_h * head_dim + t * stride
///   (uncached reference forward and kernel unit tests);
/// - lay == max_seq_len: blocked layout. Positions are grouped in blocks of
///   KV_BLOCK. A block whose positions are all written (filled >= end of the
///   block) is stored [kv_head][block_len][head_dim]; the single open block
///   (and any block after it) is stored position-major
///   [block_len][kv_head][head_dim]. Completed blocks and the open block are
///   both dense, so resident pages match the position-major layout. filled is
///   the number of positions written in this layer.
///
/// A trailing block is shorter when max_seq_len % KV_BLOCK != 0; its per-head
/// stride is that remainder.
#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn kv_off(
    layer_base: usize,
    t: usize,
    stride: usize,
    kv_h: usize,
    head_dim: usize,
    lay: usize,
    n_kv: usize,
    filled: usize,
) -> usize {
    if lay == 0 {
        return layer_base + kv_h * head_dim + t * stride;
    }
    let max_seq_len = lay;
    let blk = t / KV_BLOCK;
    let start = blk * KV_BLOCK;
    let off = t - start;
    let block_base = layer_base + start * n_kv * head_dim;
    let end = if start + KV_BLOCK < max_seq_len {
        start + KV_BLOCK
    } else {
        max_seq_len
    };
    if filled >= end {
        block_base + (kv_h * (end - start) + off) * head_dim
    } else {
        block_base + (off * n_kv + kv_h) * head_dim
    }
}

/// Rewrites one just-completed block from position-major
/// [block_len][kv_head][head_dim] to [kv_head][block_len][head_dim], in place.
fn kv_transpose_block<T: Copy>(
    buf: &mut [T],
    block_base: usize,
    blen: usize,
    n_kv: usize,
    head_dim: usize,
) {
    let n = blen * n_kv;
    if n_kv <= 1 || blen <= 1 || n > 512 * 64 {
        return;
    }
    // new[kv_h * blen + off] = old[off * n_kv + kv_h].
    // For destination j, the source is inverse: off = j % blen, kv_h = j / blen.
    let mut visited = [0u64; 512];
    let mut saved = alloc::vec::Vec::new();
    for j0 in 0..n {
        if visited[j0 / 64] & (1u64 << (j0 % 64)) != 0 {
            continue;
        }
        let a0 = block_base + j0 * head_dim;
        saved.clear();
        saved.extend_from_slice(&buf[a0..a0 + head_dim]);
        let mut hole = j0;
        loop {
            visited[hole / 64] |= 1u64 << (hole % 64);
            let kv_h = hole / blen;
            let off = hole - kv_h * blen;
            let src = off * n_kv + kv_h;
            if src == j0 {
                let dst = block_base + hole * head_dim;
                buf[dst..dst + head_dim].copy_from_slice(&saved);
                break;
            }
            let dst = block_base + hole * head_dim;
            let from = block_base + src * head_dim;
            buf.copy_within(from..from + head_dim, dst);
            hole = src;
        }
    }
}

/// Transposes every block that became complete when the filled length grew
/// from filled_before to filled_after.
fn kv_finish_blocks<T: Copy>(
    buf: &mut [T],
    layer_base: usize,
    filled_before: usize,
    filled_after: usize,
    max_seq_len: usize,
    n_kv: usize,
    head_dim: usize,
) {
    let mut start = (filled_before / KV_BLOCK) * KV_BLOCK;
    while start < filled_after && start < max_seq_len {
        let end = if start + KV_BLOCK < max_seq_len {
            start + KV_BLOCK
        } else {
            max_seq_len
        };
        if filled_before < end && filled_after >= end {
            kv_transpose_block(
                buf,
                layer_base + start * n_kv * head_dim,
                end - start,
                n_kv,
                head_dim,
            );
        }
        start += KV_BLOCK;
    }
}

#[allow(clippy::too_many_arguments)]
fn ggml_kqv_weighted_sum(
    out_head: &mut [f32],
    weights: &[f32],
    values: &[f32],
    layer_base: usize,
    kv_dim: usize,
    kv_h: usize,
    head_dim: usize,
    lay: usize,
    n_kv: usize,
    filled: usize,
) {
    if head_dim > PV_POS_OUTER_MAX_HEAD_DIM {
        ggml_kqv_weighted_sum_chunk_outer(
            out_head, weights, values, layer_base, kv_dim, kv_h, head_dim, lay, n_kv, filled,
        );
        return;
    }
    #[cfg(target_arch = "x86_64")]
    if crate::quant::x86_avx2_fma_supported() {
        // SAFETY: x86_avx2_fma_supported() verified CPUID AVX2 + FMA + OSXSAVE/XCR0.
        unsafe {
            ggml_kqv_weighted_sum_avx2(
                out_head, weights, values, layer_base, kv_dim, kv_h, head_dim, lay, n_kv, filled,
            );
        }
        return;
    }
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    {
        // SAFETY: NEON is statically enabled by target_feature = "neon".
        unsafe {
            ggml_kqv_weighted_sum_neon(
                out_head, weights, values, layer_base, kv_dim, kv_h, head_dim, lay, n_kv, filled,
            );
        }
        return;
    }
    // Position-outer scalar loop: each V row is read once; element i still
    // accumulates position t into lane t % 16, so the result is bit-identical
    // to the chunk-outer loop.
    #[allow(unreachable_code)]
    {
        let mut lanes = [[0.0f32; 16]; PV_POS_OUTER_MAX_HEAD_DIM];
        for (t, &w) in weights.iter().enumerate() {
            let row = kv_off(layer_base, t, kv_dim, kv_h, head_dim, lay, n_kv, filled);
            let idx = t % 16;
            for i in 0..head_dim {
                lanes[i][idx] = crate::quant::fma_f32(values[row + i], w, lanes[i][idx]);
            }
        }
        for i in 0..head_dim {
            out_head[i] = reduce16_lanes(&lanes[i]);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn ggml_kqv_weighted_sum_chunk_outer(
    out_head: &mut [f32],
    weights: &[f32],
    values: &[f32],
    layer_base: usize,
    kv_dim: usize,
    kv_h: usize,
    head_dim: usize,
    lay: usize,
    n_kv: usize,
    filled: usize,
) {
    #[cfg(target_arch = "x86_64")]
    if crate::quant::x86_avx2_fma_supported() {
        // SAFETY: x86_avx2_fma_supported() verified CPUID AVX2 + FMA + OSXSAVE/XCR0.
        unsafe {
            ggml_kqv_weighted_sum_avx2_chunk_outer(
                out_head, weights, values, layer_base, kv_dim, kv_h, head_dim, lay, n_kv, filled,
            );
        }
        return;
    }
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    {
        // SAFETY: NEON is statically enabled by target_feature = "neon".
        unsafe {
            ggml_kqv_weighted_sum_neon_chunk_outer(
                out_head, weights, values, layer_base, kv_dim, kv_h, head_dim, lay, n_kv, filled,
            );
        }
        return;
    }
    #[allow(unreachable_code)]
    for i in 0..head_dim {
        let mut lanes = [0.0f32; 16];
        for (t, &w) in weights.iter().enumerate() {
            let v = values[kv_off(layer_base, t, kv_dim, kv_h, head_dim, lay, n_kv, filled) + i];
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
#[allow(clippy::too_many_arguments)]
unsafe fn ggml_kqv_weighted_sum_avx2(
    out_head: &mut [f32],
    weights: &[f32],
    values: &[f32],
    layer_base: usize,
    kv_dim: usize,
    kv_h: usize,
    head_dim: usize,
    lay: usize,
    n_kv: usize,
    filled: usize,
) {
    use core::arch::x86_64::*;
    let chunks = head_dim / 8;
    // lanes[c][t % 16]: same 16-lane accumulators per 8-wide chunk as the
    // chunk-outer loop, but every V row is loaded once for all chunks.
    let mut lanes = [[_mm256_setzero_ps(); 16]; PV_POS_OUTER_MAX_HEAD_DIM / 8];
    for (t, &w) in weights.iter().enumerate() {
        let row = kv_off(layer_base, t, kv_dim, kv_h, head_dim, lay, n_kv, filled);
        let wv = _mm256_set1_ps(w);
        let idx = t & 15;
        for (c, lane_c) in lanes.iter_mut().enumerate().take(chunks) {
            let v = unsafe { _mm256_loadu_ps(values.as_ptr().add(row + c * 8)) };
            lane_c[idx] = _mm256_fmadd_ps(v, wv, lane_c[idx]);
        }
    }
    for (c, lane_c) in lanes.iter().enumerate().take(chunks) {
        let l = lane_c;
        let y0 = _mm256_add_ps(l[0], l[8]);
        let y1 = _mm256_add_ps(l[1], l[9]);
        let y2 = _mm256_add_ps(l[2], l[10]);
        let y3 = _mm256_add_ps(l[3], l[11]);
        let y4 = _mm256_add_ps(l[4], l[12]);
        let y5 = _mm256_add_ps(l[5], l[13]);
        let y6 = _mm256_add_ps(l[6], l[14]);
        let y7 = _mm256_add_ps(l[7], l[15]);
        let x0 = _mm256_add_ps(y0, y4);
        let x1 = _mm256_add_ps(y1, y5);
        let x2 = _mm256_add_ps(y2, y6);
        let x3 = _mm256_add_ps(y3, y7);
        let p0 = _mm256_add_ps(x0, x2);
        let p1 = _mm256_add_ps(x1, x3);
        let res = _mm256_add_ps(p0, p1);
        unsafe { _mm256_storeu_ps(out_head.as_mut_ptr().add(c * 8), res) };
    }
    for i in (chunks * 8)..head_dim {
        let mut lanes = [0.0f32; 16];
        for (t, &w) in weights.iter().enumerate() {
            let v = values[kv_off(layer_base, t, kv_dim, kv_h, head_dim, lay, n_kv, filled) + i];
            lanes[t & 15] = unsafe { crate::math::fma_ss_x86(v, w, lanes[t & 15]) };
        }
        out_head[i] = reduce16_lanes(&lanes);
    }
}

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[target_feature(enable = "neon")]
#[allow(clippy::too_many_arguments)]
unsafe fn ggml_kqv_weighted_sum_neon(
    out_head: &mut [f32],
    weights: &[f32],
    values: &[f32],
    layer_base: usize,
    kv_dim: usize,
    kv_h: usize,
    head_dim: usize,
    lay: usize,
    n_kv: usize,
    filled: usize,
) {
    use core::arch::aarch64::*;
    let chunks = head_dim / 4;
    // lanes[c][t % 16]: same 16-lane accumulators per 4-wide chunk as the
    // chunk-outer loop, but every V row is loaded once for all chunks.
    let mut lanes = [[vdupq_n_f32(0.0); 16]; PV_POS_OUTER_MAX_HEAD_DIM / 4];
    for (t, &w) in weights.iter().enumerate() {
        let row = kv_off(layer_base, t, kv_dim, kv_h, head_dim, lay, n_kv, filled);
        let wv = vdupq_n_f32(w);
        let idx = t & 15;
        for (c, lane_c) in lanes.iter_mut().enumerate().take(chunks) {
            let v = unsafe { vld1q_f32(values.as_ptr().add(row + c * 4)) };
            lane_c[idx] = vfmaq_f32(lane_c[idx], v, wv);
        }
    }
    for (c, lane_c) in lanes.iter().enumerate().take(chunks) {
        let l = lane_c;
        let y0 = vaddq_f32(l[0], l[8]);
        let y1 = vaddq_f32(l[1], l[9]);
        let y2 = vaddq_f32(l[2], l[10]);
        let y3 = vaddq_f32(l[3], l[11]);
        let y4 = vaddq_f32(l[4], l[12]);
        let y5 = vaddq_f32(l[5], l[13]);
        let y6 = vaddq_f32(l[6], l[14]);
        let y7 = vaddq_f32(l[7], l[15]);
        let x0 = vaddq_f32(y0, y4);
        let x1 = vaddq_f32(y1, y5);
        let x2 = vaddq_f32(y2, y6);
        let x3 = vaddq_f32(y3, y7);
        let p0 = vaddq_f32(x0, x2);
        let p1 = vaddq_f32(x1, x3);
        let res = vaddq_f32(p0, p1);
        unsafe { vst1q_f32(out_head.as_mut_ptr().add(c * 4), res) };
    }
    for i in (chunks * 4)..head_dim {
        let mut lanes = [0.0f32; 16];
        for (t, &w) in weights.iter().enumerate() {
            let v = values[kv_off(layer_base, t, kv_dim, kv_h, head_dim, lay, n_kv, filled) + i];
            lanes[t & 15] = crate::quant::fma_f32(v, w, lanes[t & 15]);
        }
        out_head[i] = reduce16_lanes(&lanes);
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
#[allow(clippy::too_many_arguments)]
unsafe fn ggml_kqv_weighted_sum_avx2_chunk_outer(
    out_head: &mut [f32],
    weights: &[f32],
    values: &[f32],
    layer_base: usize,
    kv_dim: usize,
    kv_h: usize,
    head_dim: usize,
    lay: usize,
    n_kv: usize,
    filled: usize,
) {
    use core::arch::x86_64::*;
    let mut i = 0usize;
    while i + 8 <= head_dim {
        let mut lanes = [_mm256_setzero_ps(); 16];
        for (t, &w) in weights.iter().enumerate() {
            let v = unsafe {
                _mm256_loadu_ps(
                    values
                        .as_ptr()
                        .add(kv_off(layer_base, t, kv_dim, kv_h, head_dim, lay, n_kv, filled) + i),
                )
            };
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
            let v = values[kv_off(layer_base, t, kv_dim, kv_h, head_dim, lay, n_kv, filled) + i];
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
#[allow(clippy::too_many_arguments)]
unsafe fn ggml_kqv_weighted_sum_neon_chunk_outer(
    out_head: &mut [f32],
    weights: &[f32],
    values: &[f32],
    layer_base: usize,
    kv_dim: usize,
    kv_h: usize,
    head_dim: usize,
    lay: usize,
    n_kv: usize,
    filled: usize,
) {
    use core::arch::aarch64::*;
    let mut i = 0usize;
    while i + 4 <= head_dim {
        let mut lanes = [vdupq_n_f32(0.0); 16];
        for (t, &w) in weights.iter().enumerate() {
            let v = unsafe {
                vld1q_f32(
                    values
                        .as_ptr()
                        .add(kv_off(layer_base, t, kv_dim, kv_h, head_dim, lay, n_kv, filled) + i),
                )
            };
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
            let v = values[kv_off(layer_base, t, kv_dim, kv_h, head_dim, lay, n_kv, filled) + i];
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

/// Convert an `f32` slice to IEEE-754 binary16 (`u16`) using round-to-nearest-even.
fn f32_slice_to_f16(dst: &mut [u16], src: &[f32]) {
    debug_assert_eq!(dst.len(), src.len());
    #[cfg(target_arch = "x86_64")]
    if crate::quant::x86_avx2_fma_f16c_supported() {
        // SAFETY: x86_avx2_fma_f16c_supported() verified CPUID AVX2 + FMA + F16C + OSXSAVE/XCR0.
        unsafe { f32_slice_to_f16_f16c(dst, src) };
        return;
    }
    for (d, &s) in dst.iter_mut().zip(src.iter()) {
        *d = f32_to_f16(s);
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,f16c")]
unsafe fn f32_slice_to_f16_f16c(dst: &mut [u16], src: &[f32]) {
    use core::arch::x86_64::*;
    let n = src.len();
    let sp = src.as_ptr();
    let dp = dst.as_mut_ptr();
    let mut i = 0usize;
    while i + 8 <= n {
        let vf = unsafe { _mm256_loadu_ps(sp.add(i)) };
        let vh = _mm256_cvtps_ph::<_MM_FROUND_TO_NEAREST_INT>(vf);
        unsafe { _mm_storeu_si128(dp.add(i).cast::<__m128i>(), vh) };
        i += 8;
    }
    while i < n {
        dst[i] = f32_to_f16(src[i]);
        i += 1;
    }
}

/// Dot product of an `f32` query vector with an `f16`-cached key vector, matching
/// the accumulation tree of `ggml_vec_dot_f32`.
fn ggml_vec_dot_f32_f16(x: &[f32], y_f16: &[u16]) -> f32 {
    let n = x.len();
    debug_assert_eq!(n, y_f16.len());
    #[cfg(target_arch = "x86_64")]
    if crate::quant::x86_avx2_fma_f16c_supported() {
        // SAFETY: x86_avx2_fma_f16c_supported() verified CPUID AVX2 + FMA + F16C + OSXSAVE/XCR0.
        return unsafe { ggml_vec_dot_f32_f16_avx2_f16c(x, y_f16) };
    }
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    {
        // SAFETY: NEON is statically enabled by target_feature = "neon".
        return unsafe { ggml_vec_dot_f32_f16_neon(x, y_f16) };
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
                    *a = crate::quant::fma_f32(x[idx], f16_to_f32(y_f16[idx]), *a);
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
            p[l] = x[i + l] * f16_to_f32(y_f16[i + l]);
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
        sum = crate::quant::fma_f32(x[i], f16_to_f32(y_f16[i]), sum);
        i += 1;
    }
    sum
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma,f16c")]
unsafe fn ggml_vec_dot_f32_f16_avx2_f16c(x: &[f32], y_f16: &[u16]) -> f32 {
    use core::arch::x86_64::*;
    let n = x.len();
    let np = n & !63;
    let mut sum = 0.0f32;
    if np > 0 {
        let mut lo = [_mm256_setzero_ps(); 4];
        let mut hi = [_mm256_setzero_ps(); 4];
        let xp = x.as_ptr();
        let yp = y_f16.as_ptr();
        let mut i = 0usize;
        while i < np {
            for j in 0..4 {
                let off = i + j * 16;
                let vx0 = unsafe { _mm256_loadu_ps(xp.add(off)) };
                let vh0 = unsafe { _mm_loadu_si128(yp.add(off).cast::<__m128i>()) };
                let vy0 = _mm256_cvtph_ps(vh0);
                lo[j] = _mm256_fmadd_ps(vx0, vy0, lo[j]);
                let vx1 = unsafe { _mm256_loadu_ps(xp.add(off + 8)) };
                let vh1 = unsafe { _mm_loadu_si128(yp.add(off + 8).cast::<__m128i>()) };
                let vy1 = _mm256_cvtph_ps(vh1);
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
        let mut s = sum + (x[i] * f16_to_f32(y_f16[i]));
        s += x[i + 1] * f16_to_f32(y_f16[i + 1]);
        s += x[i + 2] * f16_to_f32(y_f16[i + 2]);
        s += x[i + 3] * f16_to_f32(y_f16[i + 3]);
        s += x[i + 4] * f16_to_f32(y_f16[i + 4]);
        s += x[i + 5] * f16_to_f32(y_f16[i + 5]);
        s += x[i + 6] * f16_to_f32(y_f16[i + 6]);
        s += x[i + 7] * f16_to_f32(y_f16[i + 7]);
        sum = s;
        i += 8;
    }
    while i < n {
        sum = unsafe { crate::math::fma_ss_x86(x[i], f16_to_f32(y_f16[i]), sum) };
        i += 1;
    }
    sum
}

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[target_feature(enable = "neon")]
unsafe fn ggml_vec_dot_f32_f16_neon(x: &[f32], y_f16: &[u16]) -> f32 {
    use core::arch::aarch64::*;
    let n = x.len();
    let np = n & !63;
    let mut sum = 0.0f32;
    if np > 0 {
        let mut acc = [[vdupq_n_f32(0.0); 4]; 4];
        let xp = x.as_ptr();
        let yp = y_f16.as_ptr();
        let mut i = 0usize;
        while i < np {
            for (j, acc_j) in acc.iter_mut().enumerate() {
                let base = i + j * 16;
                for (k, acc_jk) in acc_j.iter_mut().enumerate() {
                    let off = base + k * 4;
                    let vx = unsafe { vld1q_f32(xp.add(off)) };
                    // Vector f16 -> f32 conversion (fcvtl), exact for every binary16 value.
                    let vy = unsafe { load_f16x4_as_f32x4_neon(yp.add(off)) };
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
        let mut s = sum + (x[i] * f16_to_f32(y_f16[i]));
        s += x[i + 1] * f16_to_f32(y_f16[i + 1]);
        s += x[i + 2] * f16_to_f32(y_f16[i + 2]);
        s += x[i + 3] * f16_to_f32(y_f16[i + 3]);
        s += x[i + 4] * f16_to_f32(y_f16[i + 4]);
        s += x[i + 5] * f16_to_f32(y_f16[i + 5]);
        s += x[i + 6] * f16_to_f32(y_f16[i + 6]);
        s += x[i + 7] * f16_to_f32(y_f16[i + 7]);
        sum = s;
        i += 8;
    }
    while i < n {
        sum = crate::quant::fma_f32(x[i], f16_to_f32(y_f16[i]), sum);
        i += 1;
    }
    sum
}

/// Weighted value sum over an `f16`-cached V tensor, matching the 16-lane reduction
/// tree of `ggml_kqv_weighted_sum`.
#[allow(clippy::too_many_arguments)]
fn ggml_kqv_weighted_sum_f16(
    out_head: &mut [f32],
    weights: &[f32],
    values_f16: &[u16],
    layer_base: usize,
    kv_dim: usize,
    kv_h: usize,
    head_dim: usize,
    lay: usize,
    n_kv: usize,
    filled: usize,
) {
    if head_dim > PV_POS_OUTER_MAX_HEAD_DIM {
        ggml_kqv_weighted_sum_f16_chunk_outer(
            out_head, weights, values_f16, layer_base, kv_dim, kv_h, head_dim, lay, n_kv, filled,
        );
        return;
    }
    #[cfg(target_arch = "x86_64")]
    if crate::quant::x86_avx2_fma_f16c_supported() {
        // SAFETY: x86_avx2_fma_f16c_supported() verified CPUID AVX2 + FMA + F16C + OSXSAVE/XCR0.
        unsafe {
            ggml_kqv_weighted_sum_f16_avx2_f16c(
                out_head, weights, values_f16, layer_base, kv_dim, kv_h, head_dim, lay, n_kv,
                filled,
            );
        }
        return;
    }
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    {
        // SAFETY: NEON is statically enabled by target_feature = "neon".
        unsafe {
            ggml_kqv_weighted_sum_f16_neon(
                out_head, weights, values_f16, layer_base, kv_dim, kv_h, head_dim, lay, n_kv,
                filled,
            );
        }
        return;
    }
    // Position-outer scalar loop, bit-identical to the chunk-outer loop.
    #[allow(unreachable_code)]
    {
        let mut lanes = [[0.0f32; 16]; PV_POS_OUTER_MAX_HEAD_DIM];
        for (t, &w) in weights.iter().enumerate() {
            let row = kv_off(layer_base, t, kv_dim, kv_h, head_dim, lay, n_kv, filled);
            let idx = t % 16;
            for i in 0..head_dim {
                lanes[i][idx] =
                    crate::quant::fma_f32(f16_to_f32(values_f16[row + i]), w, lanes[i][idx]);
            }
        }
        for (i, out_slot) in out_head.iter_mut().enumerate().take(head_dim) {
            *out_slot = reduce16_lanes(&lanes[i]);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn ggml_kqv_weighted_sum_f16_chunk_outer(
    out_head: &mut [f32],
    weights: &[f32],
    values_f16: &[u16],
    layer_base: usize,
    kv_dim: usize,
    kv_h: usize,
    head_dim: usize,
    lay: usize,
    n_kv: usize,
    filled: usize,
) {
    #[cfg(target_arch = "x86_64")]
    if crate::quant::x86_avx2_fma_f16c_supported() {
        // SAFETY: x86_avx2_fma_f16c_supported() verified CPUID AVX2 + FMA + F16C + OSXSAVE/XCR0.
        unsafe {
            ggml_kqv_weighted_sum_f16_avx2_f16c_chunk_outer(
                out_head, weights, values_f16, layer_base, kv_dim, kv_h, head_dim, lay, n_kv,
                filled,
            );
        }
        return;
    }
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    {
        // SAFETY: NEON is statically enabled by target_feature = "neon".
        unsafe {
            ggml_kqv_weighted_sum_f16_neon_chunk_outer(
                out_head, weights, values_f16, layer_base, kv_dim, kv_h, head_dim, lay, n_kv,
                filled,
            );
        }
        return;
    }
    #[allow(unreachable_code)]
    for (i, out_slot) in out_head.iter_mut().enumerate().take(head_dim) {
        let mut lanes = [0.0f32; 16];
        for (t, &w) in weights.iter().enumerate() {
            let v = f16_to_f32(
                values_f16[kv_off(layer_base, t, kv_dim, kv_h, head_dim, lay, n_kv, filled) + i],
            );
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
        *out_slot = p0 + p1;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma,f16c")]
#[allow(clippy::too_many_arguments)]
unsafe fn ggml_kqv_weighted_sum_f16_avx2_f16c(
    out_head: &mut [f32],
    weights: &[f32],
    values_f16: &[u16],
    layer_base: usize,
    kv_dim: usize,
    kv_h: usize,
    head_dim: usize,
    lay: usize,
    n_kv: usize,
    filled: usize,
) {
    use core::arch::x86_64::*;
    let chunks = head_dim / 8;
    let mut lanes = [[_mm256_setzero_ps(); 16]; PV_POS_OUTER_MAX_HEAD_DIM / 8];
    for (t, &w) in weights.iter().enumerate() {
        let row = kv_off(layer_base, t, kv_dim, kv_h, head_dim, lay, n_kv, filled);
        let wv = _mm256_set1_ps(w);
        let idx = t & 15;
        for (c, lane_c) in lanes.iter_mut().enumerate().take(chunks) {
            let vh =
                unsafe { _mm_loadu_si128(values_f16.as_ptr().add(row + c * 8).cast::<__m128i>()) };
            let v = _mm256_cvtph_ps(vh);
            lane_c[idx] = _mm256_fmadd_ps(v, wv, lane_c[idx]);
        }
    }
    for (c, lane_c) in lanes.iter().enumerate().take(chunks) {
        let l = lane_c;
        let y0 = _mm256_add_ps(l[0], l[8]);
        let y1 = _mm256_add_ps(l[1], l[9]);
        let y2 = _mm256_add_ps(l[2], l[10]);
        let y3 = _mm256_add_ps(l[3], l[11]);
        let y4 = _mm256_add_ps(l[4], l[12]);
        let y5 = _mm256_add_ps(l[5], l[13]);
        let y6 = _mm256_add_ps(l[6], l[14]);
        let y7 = _mm256_add_ps(l[7], l[15]);
        let x0 = _mm256_add_ps(y0, y4);
        let x1 = _mm256_add_ps(y1, y5);
        let x2 = _mm256_add_ps(y2, y6);
        let x3 = _mm256_add_ps(y3, y7);
        let p0 = _mm256_add_ps(x0, x2);
        let p1 = _mm256_add_ps(x1, x3);
        let res = _mm256_add_ps(p0, p1);
        unsafe { _mm256_storeu_ps(out_head.as_mut_ptr().add(c * 8), res) };
    }
    for i in (chunks * 8)..head_dim {
        let mut lanes = [0.0f32; 16];
        for (t, &w) in weights.iter().enumerate() {
            let v = f16_to_f32(
                values_f16[kv_off(layer_base, t, kv_dim, kv_h, head_dim, lay, n_kv, filled) + i],
            );
            lanes[t & 15] = unsafe { crate::math::fma_ss_x86(v, w, lanes[t & 15]) };
        }
        out_head[i] = reduce16_lanes(&lanes);
    }
}

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[target_feature(enable = "neon")]
#[allow(clippy::too_many_arguments)]
unsafe fn ggml_kqv_weighted_sum_f16_neon(
    out_head: &mut [f32],
    weights: &[f32],
    values_f16: &[u16],
    layer_base: usize,
    kv_dim: usize,
    kv_h: usize,
    head_dim: usize,
    lay: usize,
    n_kv: usize,
    filled: usize,
) {
    use core::arch::aarch64::*;
    let vp = values_f16.as_ptr();
    let chunks = head_dim / 4;
    let mut lanes = [[vdupq_n_f32(0.0); 16]; PV_POS_OUTER_MAX_HEAD_DIM / 4];
    for (t, &w) in weights.iter().enumerate() {
        let row = kv_off(layer_base, t, kv_dim, kv_h, head_dim, lay, n_kv, filled);
        let wv = vdupq_n_f32(w);
        let idx = t & 15;
        for (c, lane_c) in lanes.iter_mut().enumerate().take(chunks) {
            // Vector f16 -> f32 conversion (fcvtl), exact for every binary16 value.
            let v = unsafe { load_f16x4_as_f32x4_neon(vp.add(row + c * 4)) };
            lane_c[idx] = vfmaq_f32(lane_c[idx], v, wv);
        }
    }
    for (c, lane_c) in lanes.iter().enumerate().take(chunks) {
        let l = lane_c;
        let y0 = vaddq_f32(l[0], l[8]);
        let y1 = vaddq_f32(l[1], l[9]);
        let y2 = vaddq_f32(l[2], l[10]);
        let y3 = vaddq_f32(l[3], l[11]);
        let y4 = vaddq_f32(l[4], l[12]);
        let y5 = vaddq_f32(l[5], l[13]);
        let y6 = vaddq_f32(l[6], l[14]);
        let y7 = vaddq_f32(l[7], l[15]);
        let x0 = vaddq_f32(y0, y4);
        let x1 = vaddq_f32(y1, y5);
        let x2 = vaddq_f32(y2, y6);
        let x3 = vaddq_f32(y3, y7);
        let p0 = vaddq_f32(x0, x2);
        let p1 = vaddq_f32(x1, x3);
        let res = vaddq_f32(p0, p1);
        unsafe { vst1q_f32(out_head.as_mut_ptr().add(c * 4), res) };
    }
    for i in (chunks * 4)..head_dim {
        let mut lanes = [0.0f32; 16];
        for (t, &w) in weights.iter().enumerate() {
            let v = f16_to_f32(
                values_f16[kv_off(layer_base, t, kv_dim, kv_h, head_dim, lay, n_kv, filled) + i],
            );
            lanes[t & 15] = crate::quant::fma_f32(v, w, lanes[t & 15]);
        }
        out_head[i] = reduce16_lanes(&lanes);
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma,f16c")]
#[allow(clippy::too_many_arguments)]
unsafe fn ggml_kqv_weighted_sum_f16_avx2_f16c_chunk_outer(
    out_head: &mut [f32],
    weights: &[f32],
    values_f16: &[u16],
    layer_base: usize,
    kv_dim: usize,
    kv_h: usize,
    head_dim: usize,
    lay: usize,
    n_kv: usize,
    filled: usize,
) {
    use core::arch::x86_64::*;
    let mut i = 0usize;
    while i + 8 <= head_dim {
        let mut lanes = [_mm256_setzero_ps(); 16];
        for (t, &w) in weights.iter().enumerate() {
            let vh = unsafe {
                _mm_loadu_si128(
                    values_f16
                        .as_ptr()
                        .add(kv_off(layer_base, t, kv_dim, kv_h, head_dim, lay, n_kv, filled) + i)
                        .cast::<__m128i>(),
                )
            };
            let v = _mm256_cvtph_ps(vh);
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
            let v = f16_to_f32(
                values_f16[kv_off(layer_base, t, kv_dim, kv_h, head_dim, lay, n_kv, filled) + i],
            );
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
#[allow(clippy::too_many_arguments)]
unsafe fn ggml_kqv_weighted_sum_f16_neon_chunk_outer(
    out_head: &mut [f32],
    weights: &[f32],
    values_f16: &[u16],
    layer_base: usize,
    kv_dim: usize,
    kv_h: usize,
    head_dim: usize,
    lay: usize,
    n_kv: usize,
    filled: usize,
) {
    use core::arch::aarch64::*;
    let vp = values_f16.as_ptr();
    let mut i = 0usize;
    while i + 4 <= head_dim {
        let mut lanes = [vdupq_n_f32(0.0); 16];
        for (t, &w) in weights.iter().enumerate() {
            let base = kv_off(layer_base, t, kv_dim, kv_h, head_dim, lay, n_kv, filled) + i;
            // Vector f16 -> f32 conversion (fcvtl), exact for every binary16 value.
            let v = unsafe { load_f16x4_as_f32x4_neon(vp.add(base)) };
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
            let v = f16_to_f32(
                values_f16[kv_off(layer_base, t, kv_dim, kv_h, head_dim, lay, n_kv, filled) + i],
            );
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

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[inline(always)]
unsafe fn load_f16x4_as_f32x4_neon(ptr: *const u16) -> core::arch::aarch64::float32x4_t {
    use core::arch::aarch64::*;
    let h = unsafe { vld1_u16(ptr) };
    let out: float32x4_t;
    // SAFETY: fcvtl (4x binary16 -> 4x binary32) is part of baseline ARMv8.0-A AdvSIMD (NEON).
    unsafe {
        core::arch::asm!(
            "fcvtl {out:v}.4s, {h:v}.4h",
            h = in(vreg) h,
            out = lateout(vreg) out,
            options(pure, nomem, nostack),
        );
    }
    out
}

/// 4-query tiled dot product of `f32` query vectors with one `f16`-cached key vector.
/// Loads and converts each key block once and reuses it across 4 queries, preserving the
/// exact accumulation tree of `ggml_vec_dot_f32_f16` (bit-identical output).
fn ggml_vec_dot_f32_f16_4q(
    q0: &[f32],
    q1: &[f32],
    q2: &[f32],
    q3: &[f32],
    y_f16: &[u16],
) -> [f32; 4] {
    let n = y_f16.len();
    debug_assert_eq!(q0.len(), n);
    debug_assert_eq!(q1.len(), n);
    debug_assert_eq!(q2.len(), n);
    debug_assert_eq!(q3.len(), n);
    #[cfg(target_arch = "x86_64")]
    if crate::quant::x86_avx2_fma_f16c_supported() {
        // SAFETY: x86_avx2_fma_f16c_supported() verified CPUID AVX2 + FMA + F16C + OSXSAVE/XCR0.
        return unsafe { ggml_vec_dot_f32_f16_4q_avx2_f16c(q0, q1, q2, q3, y_f16) };
    }
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    {
        // SAFETY: NEON is statically enabled by target_feature = "neon".
        return unsafe { ggml_vec_dot_f32_f16_4q_neon(q0, q1, q2, q3, y_f16) };
    }
    #[allow(unreachable_code)]
    ggml_vec_dot_f32_f16_4q_scalar(q0, q1, q2, q3, y_f16)
}

#[allow(dead_code)]
fn ggml_vec_dot_f32_f16_4q_scalar(
    q0: &[f32],
    q1: &[f32],
    q2: &[f32],
    q3: &[f32],
    y_f16: &[u16],
) -> [f32; 4] {
    let n = y_f16.len();
    let np = n & !63;
    let mut sums = [0.0f32; 4];
    if np > 0 {
        let mut acc = [[[0.0f32; 16]; 4]; 4];
        let mut i = 0;
        while i < np {
            for j in 0..4 {
                for l in 0..16 {
                    let idx = i + j * 16 + l;
                    let y = f16_to_f32(y_f16[idx]);
                    acc[0][j][l] = crate::quant::fma_f32(q0[idx], y, acc[0][j][l]);
                    acc[1][j][l] = crate::quant::fma_f32(q1[idx], y, acc[1][j][l]);
                    acc[2][j][l] = crate::quant::fma_f32(q2[idx], y, acc[2][j][l]);
                    acc[3][j][l] = crate::quant::fma_f32(q3[idx], y, acc[3][j][l]);
                }
            }
            i += 64;
        }
        for r in 0..4 {
            let mut z = [0.0f32; 16];
            for l in 0..16 {
                let z0 = acc[r][0][l] + acc[r][2][l];
                let z1 = acc[r][3][l] + acc[r][1][l];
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
            sums[r] = p0 + p1;
        }
    }
    let mut i = np;
    while i + 8 <= n {
        let mut y = [0.0f32; 8];
        for l in 0..8 {
            y[l] = f16_to_f32(y_f16[i + l]);
        }
        let qs = [q0, q1, q2, q3];
        for r in 0..4 {
            let q = qs[r];
            let mut s = sums[r] + q[i] * y[0];
            s += q[i + 1] * y[1];
            s += q[i + 2] * y[2];
            s += q[i + 3] * y[3];
            s += q[i + 4] * y[4];
            s += q[i + 5] * y[5];
            s += q[i + 6] * y[6];
            s += q[i + 7] * y[7];
            sums[r] = s;
        }
        i += 8;
    }
    while i < n {
        let y = f16_to_f32(y_f16[i]);
        sums[0] = crate::quant::fma_f32(q0[i], y, sums[0]);
        sums[1] = crate::quant::fma_f32(q1[i], y, sums[1]);
        sums[2] = crate::quant::fma_f32(q2[i], y, sums[2]);
        sums[3] = crate::quant::fma_f32(q3[i], y, sums[3]);
        i += 1;
    }
    sums
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma,f16c")]
unsafe fn ggml_vec_dot_f32_f16_4q_avx2_f16c(
    q0: &[f32],
    q1: &[f32],
    q2: &[f32],
    q3: &[f32],
    y_f16: &[u16],
) -> [f32; 4] {
    use core::arch::x86_64::*;
    let n = y_f16.len();
    let np = n & !63;
    let mut sums = [0.0f32; 4];
    if np > 0 {
        let p0 = q0.as_ptr();
        let p1 = q1.as_ptr();
        let p2 = q2.as_ptr();
        let p3 = q3.as_ptr();
        let yp = y_f16.as_ptr();

        // Accumulate each j in 0..4 independently so only 8 YMM accumulators are live at once
        // (zero register spills), while preserving the exact tree order:
        //   z_lo = (lo[0] + lo[2]) + (lo[3] + lo[1])
        //   z_hi = (hi[0] + hi[2]) + (hi[3] + hi[1])
        let mut lo_j = [[_mm256_setzero_ps(); 4]; 4];
        let mut hi_j = [[_mm256_setzero_ps(); 4]; 4];
        for j in 0..4usize {
            let mut a0 = _mm256_setzero_ps();
            let mut a1 = _mm256_setzero_ps();
            let mut a2 = _mm256_setzero_ps();
            let mut a3 = _mm256_setzero_ps();
            let mut b0 = _mm256_setzero_ps();
            let mut b1 = _mm256_setzero_ps();
            let mut b2 = _mm256_setzero_ps();
            let mut b3 = _mm256_setzero_ps();
            let mut i = j * 16;
            while i < np {
                let vh0 = unsafe { _mm_loadu_si128(yp.add(i).cast::<__m128i>()) };
                let vy0 = _mm256_cvtph_ps(vh0);
                a0 = _mm256_fmadd_ps(unsafe { _mm256_loadu_ps(p0.add(i)) }, vy0, a0);
                a1 = _mm256_fmadd_ps(unsafe { _mm256_loadu_ps(p1.add(i)) }, vy0, a1);
                a2 = _mm256_fmadd_ps(unsafe { _mm256_loadu_ps(p2.add(i)) }, vy0, a2);
                a3 = _mm256_fmadd_ps(unsafe { _mm256_loadu_ps(p3.add(i)) }, vy0, a3);

                let vh1 = unsafe { _mm_loadu_si128(yp.add(i + 8).cast::<__m128i>()) };
                let vy1 = _mm256_cvtph_ps(vh1);
                b0 = _mm256_fmadd_ps(unsafe { _mm256_loadu_ps(p0.add(i + 8)) }, vy1, b0);
                b1 = _mm256_fmadd_ps(unsafe { _mm256_loadu_ps(p1.add(i + 8)) }, vy1, b1);
                b2 = _mm256_fmadd_ps(unsafe { _mm256_loadu_ps(p2.add(i + 8)) }, vy1, b2);
                b3 = _mm256_fmadd_ps(unsafe { _mm256_loadu_ps(p3.add(i + 8)) }, vy1, b3);
                i += 64;
            }
            lo_j[j] = [a0, a1, a2, a3];
            hi_j[j] = [b0, b1, b2, b3];
        }
        for r in 0..4 {
            let z_lo = _mm256_add_ps(
                _mm256_add_ps(lo_j[0][r], lo_j[2][r]),
                _mm256_add_ps(lo_j[3][r], lo_j[1][r]),
            );
            let z_hi = _mm256_add_ps(
                _mm256_add_ps(hi_j[0][r], hi_j[2][r]),
                _mm256_add_ps(hi_j[3][r], hi_j[1][r]),
            );
            let y8 = _mm256_add_ps(z_lo, z_hi);
            let x4 = _mm_add_ps(_mm256_castps256_ps128(y8), _mm256_extractf128_ps(y8, 1));
            let mut tmp = [0.0f32; 4];
            unsafe { _mm_storeu_ps(tmp.as_mut_ptr(), x4) };
            sums[r] = (tmp[0] + tmp[2]) + (tmp[1] + tmp[3]);
        }
    }
    let mut i = np;
    while i + 8 <= n {
        let mut y = [0.0f32; 8];
        for l in 0..8 {
            y[l] = f16_to_f32(y_f16[i + l]);
        }
        let qs = [q0, q1, q2, q3];
        for r in 0..4 {
            let q = qs[r];
            let mut s = sums[r] + (q[i] * y[0]);
            s += q[i + 1] * y[1];
            s += q[i + 2] * y[2];
            s += q[i + 3] * y[3];
            s += q[i + 4] * y[4];
            s += q[i + 5] * y[5];
            s += q[i + 6] * y[6];
            s += q[i + 7] * y[7];
            sums[r] = s;
        }
        i += 8;
    }
    while i < n {
        let y = f16_to_f32(y_f16[i]);
        sums[0] = unsafe { crate::math::fma_ss_x86(q0[i], y, sums[0]) };
        sums[1] = unsafe { crate::math::fma_ss_x86(q1[i], y, sums[1]) };
        sums[2] = unsafe { crate::math::fma_ss_x86(q2[i], y, sums[2]) };
        sums[3] = unsafe { crate::math::fma_ss_x86(q3[i], y, sums[3]) };
        i += 1;
    }
    sums
}

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[target_feature(enable = "neon")]
unsafe fn ggml_vec_dot_f32_f16_4q_neon(
    q0: &[f32],
    q1: &[f32],
    q2: &[f32],
    q3: &[f32],
    y_f16: &[u16],
) -> [f32; 4] {
    use core::arch::aarch64::*;
    let n = y_f16.len();
    let np = n & !63;
    let mut sums = [0.0f32; 4];
    if np > 0 {
        let p0 = q0.as_ptr();
        let p1 = q1.as_ptr();
        let p2 = q2.as_ptr();
        let p3 = q3.as_ptr();
        let yp = y_f16.as_ptr();
        let mut acc = [[[vdupq_n_f32(0.0); 4]; 4]; 4];
        for j in 0..4usize {
            let mut c0 = [vdupq_n_f32(0.0); 4];
            let mut c1 = [vdupq_n_f32(0.0); 4];
            let mut c2 = [vdupq_n_f32(0.0); 4];
            let mut c3 = [vdupq_n_f32(0.0); 4];
            let mut i = j * 16;
            while i < np {
                for k in 0..4usize {
                    let off = i + k * 4;
                    let vy = unsafe { load_f16x4_as_f32x4_neon(yp.add(off)) };
                    c0[k] = vfmaq_f32(c0[k], unsafe { vld1q_f32(p0.add(off)) }, vy);
                    c1[k] = vfmaq_f32(c1[k], unsafe { vld1q_f32(p1.add(off)) }, vy);
                    c2[k] = vfmaq_f32(c2[k], unsafe { vld1q_f32(p2.add(off)) }, vy);
                    c3[k] = vfmaq_f32(c3[k], unsafe { vld1q_f32(p3.add(off)) }, vy);
                }
                i += 64;
            }
            acc[0][j] = c0;
            acc[1][j] = c1;
            acc[2][j] = c2;
            acc[3][j] = c3;
        }
        for r in 0..4 {
            let mut z = [vdupq_n_f32(0.0); 4];
            for k in 0..4 {
                let z0 = vaddq_f32(acc[r][0][k], acc[r][2][k]);
                let z1 = vaddq_f32(acc[r][3][k], acc[r][1][k]);
                z[k] = vaddq_f32(z0, z1);
            }
            let y0 = vaddq_f32(z[0], z[2]);
            let y1 = vaddq_f32(z[1], z[3]);
            let x4 = vaddq_f32(y0, y1);
            let mut tmp = [0.0f32; 4];
            unsafe { vst1q_f32(tmp.as_mut_ptr(), x4) };
            sums[r] = (tmp[0] + tmp[2]) + (tmp[1] + tmp[3]);
        }
    }
    let mut i = np;
    while i + 8 <= n {
        let mut y = [0.0f32; 8];
        for l in 0..8 {
            y[l] = f16_to_f32(y_f16[i + l]);
        }
        let qs = [q0, q1, q2, q3];
        for r in 0..4 {
            let q = qs[r];
            let mut s = sums[r] + (q[i] * y[0]);
            s += q[i + 1] * y[1];
            s += q[i + 2] * y[2];
            s += q[i + 3] * y[3];
            s += q[i + 4] * y[4];
            s += q[i + 5] * y[5];
            s += q[i + 6] * y[6];
            s += q[i + 7] * y[7];
            sums[r] = s;
        }
        i += 8;
    }
    while i < n {
        let y = f16_to_f32(y_f16[i]);
        sums[0] = crate::quant::fma_f32(q0[i], y, sums[0]);
        sums[1] = crate::quant::fma_f32(q1[i], y, sums[1]);
        sums[2] = crate::quant::fma_f32(q2[i], y, sums[2]);
        sums[3] = crate::quant::fma_f32(q3[i], y, sums[3]);
        i += 1;
    }
    sums
}

/// 4-query tiled weighted value sum over an `f16`-cached V tensor.
/// Loads and converts each V block once and reuses it across 4 queries, preserving the
/// exact 16-lane reduction tree of `ggml_kqv_weighted_sum_f16` (bit-identical output).
#[allow(clippy::too_many_arguments)]
fn ggml_kqv_weighted_sum_f16_4q(
    out0: &mut [f32],
    out1: &mut [f32],
    out2: &mut [f32],
    out3: &mut [f32],
    w0: &[f32],
    w1: &[f32],
    w2: &[f32],
    w3: &[f32],
    values_f16: &[u16],
    layer_base: usize,
    kv_dim: usize,
    kv_h: usize,
    head_dim: usize,
    lay: usize,
    n_kv: usize,
    filled: usize,
) {
    debug_assert_eq!(w1.len(), w0.len() + 1);
    debug_assert_eq!(w2.len(), w0.len() + 2);
    debug_assert_eq!(w3.len(), w0.len() + 3);
    #[cfg(target_arch = "x86_64")]
    if crate::quant::x86_avx2_fma_f16c_supported() {
        // SAFETY: x86_avx2_fma_f16c_supported() verified CPUID AVX2 + FMA + F16C + OSXSAVE/XCR0.
        unsafe {
            ggml_kqv_weighted_sum_f16_4q_avx2_f16c(
                out0, out1, out2, out3, w0, w1, w2, w3, values_f16, layer_base, kv_dim, kv_h,
                head_dim, lay, n_kv, filled,
            );
        }
        return;
    }
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    {
        // SAFETY: NEON is statically enabled by target_feature = "neon".
        unsafe {
            ggml_kqv_weighted_sum_f16_4q_neon(
                out0, out1, out2, out3, w0, w1, w2, w3, values_f16, layer_base, kv_dim, kv_h,
                head_dim, lay, n_kv, filled,
            );
        }
        return;
    }
    #[allow(unreachable_code)]
    ggml_kqv_weighted_sum_f16_4q_scalar(
        out0, out1, out2, out3, w0, w1, w2, w3, values_f16, layer_base, kv_dim, kv_h, head_dim,
        lay, n_kv, filled,
    );
}

#[allow(dead_code, clippy::too_many_arguments)]
fn ggml_kqv_weighted_sum_f16_4q_scalar(
    out0: &mut [f32],
    out1: &mut [f32],
    out2: &mut [f32],
    out3: &mut [f32],
    w0: &[f32],
    w1: &[f32],
    w2: &[f32],
    w3: &[f32],
    values_f16: &[u16],
    layer_base: usize,
    kv_dim: usize,
    kv_h: usize,
    head_dim: usize,
    lay: usize,
    n_kv: usize,
    filled: usize,
) {
    let shared_len = w0.len();
    for i in 0..head_dim {
        let mut l0 = [0.0f32; 16];
        let mut l1 = [0.0f32; 16];
        let mut l2 = [0.0f32; 16];
        let mut l3 = [0.0f32; 16];
        for t in 0..shared_len {
            let v = f16_to_f32(
                values_f16[kv_off(layer_base, t, kv_dim, kv_h, head_dim, lay, n_kv, filled) + i],
            );
            let idx = t & 15;
            l0[idx] = crate::quant::fma_f32(v, w0[t], l0[idx]);
            l1[idx] = crate::quant::fma_f32(v, w1[t], l1[idx]);
            l2[idx] = crate::quant::fma_f32(v, w2[t], l2[idx]);
            l3[idx] = crate::quant::fma_f32(v, w3[t], l3[idx]);
        }
        {
            let t = shared_len;
            let v = f16_to_f32(
                values_f16[kv_off(layer_base, t, kv_dim, kv_h, head_dim, lay, n_kv, filled) + i],
            );
            let idx = t & 15;
            l1[idx] = crate::quant::fma_f32(v, w1[t], l1[idx]);
            l2[idx] = crate::quant::fma_f32(v, w2[t], l2[idx]);
            l3[idx] = crate::quant::fma_f32(v, w3[t], l3[idx]);
        }
        {
            let t = shared_len + 1;
            let v = f16_to_f32(
                values_f16[kv_off(layer_base, t, kv_dim, kv_h, head_dim, lay, n_kv, filled) + i],
            );
            let idx = t & 15;
            l2[idx] = crate::quant::fma_f32(v, w2[t], l2[idx]);
            l3[idx] = crate::quant::fma_f32(v, w3[t], l3[idx]);
        }
        {
            let t = shared_len + 2;
            let v = f16_to_f32(
                values_f16[kv_off(layer_base, t, kv_dim, kv_h, head_dim, lay, n_kv, filled) + i],
            );
            let idx = t & 15;
            l3[idx] = crate::quant::fma_f32(v, w3[t], l3[idx]);
        }
        let reduce = |lanes: &[f32; 16]| -> f32 {
            let mut y8 = [0.0f32; 8];
            for l in 0..8 {
                y8[l] = lanes[l] + lanes[l + 8];
            }
            let mut x4 = [0.0f32; 4];
            for l in 0..4 {
                x4[l] = y8[l] + y8[l + 4];
            }
            (x4[0] + x4[2]) + (x4[1] + x4[3])
        };
        out0[i] = reduce(&l0);
        out1[i] = reduce(&l1);
        out2[i] = reduce(&l2);
        out3[i] = reduce(&l3);
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma,f16c")]
#[allow(clippy::too_many_arguments)]
unsafe fn ggml_kqv_weighted_sum_f16_4q_avx2_f16c(
    out0: &mut [f32],
    out1: &mut [f32],
    out2: &mut [f32],
    out3: &mut [f32],
    w0: &[f32],
    w1: &[f32],
    w2: &[f32],
    w3: &[f32],
    values_f16: &[u16],
    layer_base: usize,
    kv_dim: usize,
    kv_h: usize,
    head_dim: usize,
    lay: usize,
    n_kv: usize,
    filled: usize,
) {
    use core::arch::x86_64::*;
    let vp = values_f16.as_ptr();
    let shared_len = w0.len();

    #[target_feature(enable = "avx2")]
    #[inline]
    unsafe fn reduce16_avx2(lanes: &[__m256; 16]) -> __m256 {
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
        _mm256_add_ps(p0, p1)
    }

    let mut i = 0usize;
    while i + 8 <= head_dim {
        let mut l0 = [_mm256_setzero_ps(); 16];
        let mut l1 = [_mm256_setzero_ps(); 16];
        let mut l2 = [_mm256_setzero_ps(); 16];
        let mut l3 = [_mm256_setzero_ps(); 16];
        for t in 0..shared_len {
            let vh = unsafe {
                _mm_loadu_si128(
                    vp.add(kv_off(layer_base, t, kv_dim, kv_h, head_dim, lay, n_kv, filled) + i)
                        .cast::<__m128i>(),
                )
            };
            let v = _mm256_cvtph_ps(vh);
            let idx = t & 15;
            l0[idx] = _mm256_fmadd_ps(v, _mm256_set1_ps(unsafe { *w0.get_unchecked(t) }), l0[idx]);
            l1[idx] = _mm256_fmadd_ps(v, _mm256_set1_ps(unsafe { *w1.get_unchecked(t) }), l1[idx]);
            l2[idx] = _mm256_fmadd_ps(v, _mm256_set1_ps(unsafe { *w2.get_unchecked(t) }), l2[idx]);
            l3[idx] = _mm256_fmadd_ps(v, _mm256_set1_ps(unsafe { *w3.get_unchecked(t) }), l3[idx]);
        }
        {
            let t = shared_len;
            let vh = unsafe {
                _mm_loadu_si128(
                    vp.add(kv_off(layer_base, t, kv_dim, kv_h, head_dim, lay, n_kv, filled) + i)
                        .cast::<__m128i>(),
                )
            };
            let v = _mm256_cvtph_ps(vh);
            let idx = t & 15;
            l1[idx] = _mm256_fmadd_ps(v, _mm256_set1_ps(w1[t]), l1[idx]);
            l2[idx] = _mm256_fmadd_ps(v, _mm256_set1_ps(w2[t]), l2[idx]);
            l3[idx] = _mm256_fmadd_ps(v, _mm256_set1_ps(w3[t]), l3[idx]);
        }
        {
            let t = shared_len + 1;
            let vh = unsafe {
                _mm_loadu_si128(
                    vp.add(kv_off(layer_base, t, kv_dim, kv_h, head_dim, lay, n_kv, filled) + i)
                        .cast::<__m128i>(),
                )
            };
            let v = _mm256_cvtph_ps(vh);
            let idx = t & 15;
            l2[idx] = _mm256_fmadd_ps(v, _mm256_set1_ps(w2[t]), l2[idx]);
            l3[idx] = _mm256_fmadd_ps(v, _mm256_set1_ps(w3[t]), l3[idx]);
        }
        {
            let t = shared_len + 2;
            let vh = unsafe {
                _mm_loadu_si128(
                    vp.add(kv_off(layer_base, t, kv_dim, kv_h, head_dim, lay, n_kv, filled) + i)
                        .cast::<__m128i>(),
                )
            };
            let v = _mm256_cvtph_ps(vh);
            let idx = t & 15;
            l3[idx] = _mm256_fmadd_ps(v, _mm256_set1_ps(w3[t]), l3[idx]);
        }
        unsafe {
            _mm256_storeu_ps(out0.as_mut_ptr().add(i), reduce16_avx2(&l0));
            _mm256_storeu_ps(out1.as_mut_ptr().add(i), reduce16_avx2(&l1));
            _mm256_storeu_ps(out2.as_mut_ptr().add(i), reduce16_avx2(&l2));
            _mm256_storeu_ps(out3.as_mut_ptr().add(i), reduce16_avx2(&l3));
        }
        i += 8;
    }
    while i < head_dim {
        let mut l0 = [0.0f32; 16];
        let mut l1 = [0.0f32; 16];
        let mut l2 = [0.0f32; 16];
        let mut l3 = [0.0f32; 16];
        for t in 0..shared_len {
            let v = f16_to_f32(
                values_f16[kv_off(layer_base, t, kv_dim, kv_h, head_dim, lay, n_kv, filled) + i],
            );
            let idx = t & 15;
            l0[idx] = unsafe { crate::math::fma_ss_x86(v, w0[t], l0[idx]) };
            l1[idx] = unsafe { crate::math::fma_ss_x86(v, w1[t], l1[idx]) };
            l2[idx] = unsafe { crate::math::fma_ss_x86(v, w2[t], l2[idx]) };
            l3[idx] = unsafe { crate::math::fma_ss_x86(v, w3[t], l3[idx]) };
        }
        {
            let t = shared_len;
            let v = f16_to_f32(
                values_f16[kv_off(layer_base, t, kv_dim, kv_h, head_dim, lay, n_kv, filled) + i],
            );
            let idx = t & 15;
            l1[idx] = unsafe { crate::math::fma_ss_x86(v, w1[t], l1[idx]) };
            l2[idx] = unsafe { crate::math::fma_ss_x86(v, w2[t], l2[idx]) };
            l3[idx] = unsafe { crate::math::fma_ss_x86(v, w3[t], l3[idx]) };
        }
        {
            let t = shared_len + 1;
            let v = f16_to_f32(
                values_f16[kv_off(layer_base, t, kv_dim, kv_h, head_dim, lay, n_kv, filled) + i],
            );
            let idx = t & 15;
            l2[idx] = unsafe { crate::math::fma_ss_x86(v, w2[t], l2[idx]) };
            l3[idx] = unsafe { crate::math::fma_ss_x86(v, w3[t], l3[idx]) };
        }
        {
            let t = shared_len + 2;
            let v = f16_to_f32(
                values_f16[kv_off(layer_base, t, kv_dim, kv_h, head_dim, lay, n_kv, filled) + i],
            );
            let idx = t & 15;
            l3[idx] = unsafe { crate::math::fma_ss_x86(v, w3[t], l3[idx]) };
        }
        let reduce = |lanes: &[f32; 16]| -> f32 {
            let mut y8 = [0.0f32; 8];
            for l in 0..8 {
                y8[l] = lanes[l] + lanes[l + 8];
            }
            let mut x4 = [0.0f32; 4];
            for l in 0..4 {
                x4[l] = y8[l] + y8[l + 4];
            }
            (x4[0] + x4[2]) + (x4[1] + x4[3])
        };
        out0[i] = reduce(&l0);
        out1[i] = reduce(&l1);
        out2[i] = reduce(&l2);
        out3[i] = reduce(&l3);
        i += 1;
    }
}

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[target_feature(enable = "neon")]
#[allow(clippy::too_many_arguments)]
unsafe fn ggml_kqv_weighted_sum_f16_4q_neon(
    out0: &mut [f32],
    out1: &mut [f32],
    out2: &mut [f32],
    out3: &mut [f32],
    w0: &[f32],
    w1: &[f32],
    w2: &[f32],
    w3: &[f32],
    values_f16: &[u16],
    layer_base: usize,
    kv_dim: usize,
    kv_h: usize,
    head_dim: usize,
    lay: usize,
    n_kv: usize,
    filled: usize,
) {
    use core::arch::aarch64::*;
    let vp = values_f16.as_ptr();
    let shared_len = w0.len();

    #[target_feature(enable = "neon")]
    #[inline]
    unsafe fn reduce16_neon(lanes: &[float32x4_t; 16]) -> float32x4_t {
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
        vaddq_f32(p0, p1)
    }

    let mut i = 0usize;
    while i + 4 <= head_dim {
        let mut l0 = [vdupq_n_f32(0.0); 16];
        let mut l1 = [vdupq_n_f32(0.0); 16];
        let mut l2 = [vdupq_n_f32(0.0); 16];
        let mut l3 = [vdupq_n_f32(0.0); 16];
        for t in 0..shared_len {
            let v = unsafe {
                load_f16x4_as_f32x4_neon(
                    vp.add(kv_off(layer_base, t, kv_dim, kv_h, head_dim, lay, n_kv, filled) + i),
                )
            };
            let idx = t & 15;
            l0[idx] = vfmaq_f32(l0[idx], v, vdupq_n_f32(unsafe { *w0.get_unchecked(t) }));
            l1[idx] = vfmaq_f32(l1[idx], v, vdupq_n_f32(unsafe { *w1.get_unchecked(t) }));
            l2[idx] = vfmaq_f32(l2[idx], v, vdupq_n_f32(unsafe { *w2.get_unchecked(t) }));
            l3[idx] = vfmaq_f32(l3[idx], v, vdupq_n_f32(unsafe { *w3.get_unchecked(t) }));
        }
        {
            let t = shared_len;
            let v = unsafe {
                load_f16x4_as_f32x4_neon(
                    vp.add(kv_off(layer_base, t, kv_dim, kv_h, head_dim, lay, n_kv, filled) + i),
                )
            };
            let idx = t & 15;
            l1[idx] = vfmaq_f32(l1[idx], v, vdupq_n_f32(w1[t]));
            l2[idx] = vfmaq_f32(l2[idx], v, vdupq_n_f32(w2[t]));
            l3[idx] = vfmaq_f32(l3[idx], v, vdupq_n_f32(w3[t]));
        }
        {
            let t = shared_len + 1;
            let v = unsafe {
                load_f16x4_as_f32x4_neon(
                    vp.add(kv_off(layer_base, t, kv_dim, kv_h, head_dim, lay, n_kv, filled) + i),
                )
            };
            let idx = t & 15;
            l2[idx] = vfmaq_f32(l2[idx], v, vdupq_n_f32(w2[t]));
            l3[idx] = vfmaq_f32(l3[idx], v, vdupq_n_f32(w3[t]));
        }
        {
            let t = shared_len + 2;
            let v = unsafe {
                load_f16x4_as_f32x4_neon(
                    vp.add(kv_off(layer_base, t, kv_dim, kv_h, head_dim, lay, n_kv, filled) + i),
                )
            };
            let idx = t & 15;
            l3[idx] = vfmaq_f32(l3[idx], v, vdupq_n_f32(w3[t]));
        }
        unsafe {
            vst1q_f32(out0.as_mut_ptr().add(i), reduce16_neon(&l0));
            vst1q_f32(out1.as_mut_ptr().add(i), reduce16_neon(&l1));
            vst1q_f32(out2.as_mut_ptr().add(i), reduce16_neon(&l2));
            vst1q_f32(out3.as_mut_ptr().add(i), reduce16_neon(&l3));
        }
        i += 4;
    }
    while i < head_dim {
        let mut l0 = [0.0f32; 16];
        let mut l1 = [0.0f32; 16];
        let mut l2 = [0.0f32; 16];
        let mut l3 = [0.0f32; 16];
        for t in 0..shared_len {
            let v = f16_to_f32(
                values_f16[kv_off(layer_base, t, kv_dim, kv_h, head_dim, lay, n_kv, filled) + i],
            );
            let idx = t & 15;
            l0[idx] = crate::quant::fma_f32(v, w0[t], l0[idx]);
            l1[idx] = crate::quant::fma_f32(v, w1[t], l1[idx]);
            l2[idx] = crate::quant::fma_f32(v, w2[t], l2[idx]);
            l3[idx] = crate::quant::fma_f32(v, w3[t], l3[idx]);
        }
        {
            let t = shared_len;
            let v = f16_to_f32(
                values_f16[kv_off(layer_base, t, kv_dim, kv_h, head_dim, lay, n_kv, filled) + i],
            );
            let idx = t & 15;
            l1[idx] = crate::quant::fma_f32(v, w1[t], l1[idx]);
            l2[idx] = crate::quant::fma_f32(v, w2[t], l2[idx]);
            l3[idx] = crate::quant::fma_f32(v, w3[t], l3[idx]);
        }
        {
            let t = shared_len + 1;
            let v = f16_to_f32(
                values_f16[kv_off(layer_base, t, kv_dim, kv_h, head_dim, lay, n_kv, filled) + i],
            );
            let idx = t & 15;
            l2[idx] = crate::quant::fma_f32(v, w2[t], l2[idx]);
            l3[idx] = crate::quant::fma_f32(v, w3[t], l3[idx]);
        }
        {
            let t = shared_len + 2;
            let v = f16_to_f32(
                values_f16[kv_off(layer_base, t, kv_dim, kv_h, head_dim, lay, n_kv, filled) + i],
            );
            let idx = t & 15;
            l3[idx] = crate::quant::fma_f32(v, w3[t], l3[idx]);
        }
        let reduce = |lanes: &[f32; 16]| -> f32 {
            let mut y8 = [0.0f32; 8];
            for l in 0..8 {
                y8[l] = lanes[l] + lanes[l + 8];
            }
            let mut x4 = [0.0f32; 4];
            for l in 0..4 {
                x4[l] = y8[l] + y8[l + 4];
            }
            (x4[0] + x4[2]) + (x4[1] + x4[3])
        };
        out0[i] = reduce(&l0);
        out1[i] = reduce(&l1);
        out2[i] = reduce(&l2);
        out3[i] = reduce(&l3);
        i += 1;
    }
}

/// 4-query tiled dot product of `f32` query vectors with one `f32`-cached key vector.
/// Loads each key block once and reuses it across 4 queries, preserving the exact
/// accumulation tree (and tail handling) of `ggml_vec_dot_f32` (bit-identical output).
fn ggml_vec_dot_f32_4q(q0: &[f32], q1: &[f32], q2: &[f32], q3: &[f32], y: &[f32]) -> [f32; 4] {
    let n = y.len();
    debug_assert_eq!(q0.len(), n);
    debug_assert_eq!(q1.len(), n);
    debug_assert_eq!(q2.len(), n);
    debug_assert_eq!(q3.len(), n);
    #[cfg(target_arch = "x86_64")]
    if crate::quant::x86_avx2_fma_supported() {
        // SAFETY: x86_avx2_fma_supported() verified CPUID AVX2 + FMA + OSXSAVE/XCR0.
        return unsafe { ggml_vec_dot_f32_4q_avx2(q0, q1, q2, q3, y) };
    }
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    {
        // SAFETY: NEON is statically enabled by target_feature = "neon".
        return unsafe { ggml_vec_dot_f32_4q_neon(q0, q1, q2, q3, y) };
    }
    #[allow(unreachable_code)]
    ggml_vec_dot_f32_4q_scalar(q0, q1, q2, q3, y)
}

#[allow(dead_code)]
fn ggml_vec_dot_f32_4q_scalar(
    q0: &[f32],
    q1: &[f32],
    q2: &[f32],
    q3: &[f32],
    y: &[f32],
) -> [f32; 4] {
    let n = y.len();
    let np = n & !63;
    let mut sums = [0.0f32; 4];
    if np > 0 {
        let mut acc = [[[0.0f32; 16]; 4]; 4];
        let mut i = 0;
        while i < np {
            for j in 0..4 {
                for l in 0..16 {
                    let idx = i + j * 16 + l;
                    let yv = y[idx];
                    acc[0][j][l] = crate::quant::fma_f32(q0[idx], yv, acc[0][j][l]);
                    acc[1][j][l] = crate::quant::fma_f32(q1[idx], yv, acc[1][j][l]);
                    acc[2][j][l] = crate::quant::fma_f32(q2[idx], yv, acc[2][j][l]);
                    acc[3][j][l] = crate::quant::fma_f32(q3[idx], yv, acc[3][j][l]);
                }
            }
            i += 64;
        }
        for r in 0..4 {
            let mut z = [0.0f32; 16];
            for l in 0..16 {
                let z0 = acc[r][0][l] + acc[r][2][l];
                let z1 = acc[r][3][l] + acc[r][1][l];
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
            sums[r] = p0 + p1;
        }
    }
    let mut i = np;
    while i + 8 <= n {
        let qs = [q0, q1, q2, q3];
        for r in 0..4 {
            let q = qs[r];
            let mut p = [0.0f32; 8];
            for l in 0..8 {
                p[l] = q[i + l] * y[i + l];
            }
            let mut s = sums[r] + p[0];
            s += p[1];
            s += p[2];
            s += p[3];
            s += p[4];
            s += p[5];
            s += p[6];
            s += p[7];
            sums[r] = s;
        }
        i += 8;
    }
    while i < n {
        sums[0] = crate::quant::fma_f32(q0[i], y[i], sums[0]);
        sums[1] = crate::quant::fma_f32(q1[i], y[i], sums[1]);
        sums[2] = crate::quant::fma_f32(q2[i], y[i], sums[2]);
        sums[3] = crate::quant::fma_f32(q3[i], y[i], sums[3]);
        i += 1;
    }
    sums
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn ggml_vec_dot_f32_4q_avx2(
    q0: &[f32],
    q1: &[f32],
    q2: &[f32],
    q3: &[f32],
    y: &[f32],
) -> [f32; 4] {
    use core::arch::x86_64::*;
    let n = y.len();
    let np = n & !63;
    let mut sums = [0.0f32; 4];
    if np > 0 {
        let p0 = q0.as_ptr();
        let p1 = q1.as_ptr();
        let p2 = q2.as_ptr();
        let p3 = q3.as_ptr();
        let yp = y.as_ptr();

        // Accumulate each j in 0..4 independently so only 8 YMM accumulators are live at once,
        // while preserving the exact tree order:
        //   z_lo = (lo[0] + lo[2]) + (lo[3] + lo[1])
        //   z_hi = (hi[0] + hi[2]) + (hi[3] + hi[1])
        let mut lo_j = [[_mm256_setzero_ps(); 4]; 4];
        let mut hi_j = [[_mm256_setzero_ps(); 4]; 4];
        for j in 0..4usize {
            let mut a0 = _mm256_setzero_ps();
            let mut a1 = _mm256_setzero_ps();
            let mut a2 = _mm256_setzero_ps();
            let mut a3 = _mm256_setzero_ps();
            let mut b0 = _mm256_setzero_ps();
            let mut b1 = _mm256_setzero_ps();
            let mut b2 = _mm256_setzero_ps();
            let mut b3 = _mm256_setzero_ps();
            let mut i = j * 16;
            while i < np {
                let vy0 = unsafe { _mm256_loadu_ps(yp.add(i)) };
                a0 = _mm256_fmadd_ps(unsafe { _mm256_loadu_ps(p0.add(i)) }, vy0, a0);
                a1 = _mm256_fmadd_ps(unsafe { _mm256_loadu_ps(p1.add(i)) }, vy0, a1);
                a2 = _mm256_fmadd_ps(unsafe { _mm256_loadu_ps(p2.add(i)) }, vy0, a2);
                a3 = _mm256_fmadd_ps(unsafe { _mm256_loadu_ps(p3.add(i)) }, vy0, a3);

                let vy1 = unsafe { _mm256_loadu_ps(yp.add(i + 8)) };
                b0 = _mm256_fmadd_ps(unsafe { _mm256_loadu_ps(p0.add(i + 8)) }, vy1, b0);
                b1 = _mm256_fmadd_ps(unsafe { _mm256_loadu_ps(p1.add(i + 8)) }, vy1, b1);
                b2 = _mm256_fmadd_ps(unsafe { _mm256_loadu_ps(p2.add(i + 8)) }, vy1, b2);
                b3 = _mm256_fmadd_ps(unsafe { _mm256_loadu_ps(p3.add(i + 8)) }, vy1, b3);
                i += 64;
            }
            lo_j[j] = [a0, a1, a2, a3];
            hi_j[j] = [b0, b1, b2, b3];
        }
        for r in 0..4 {
            let z_lo = _mm256_add_ps(
                _mm256_add_ps(lo_j[0][r], lo_j[2][r]),
                _mm256_add_ps(lo_j[3][r], lo_j[1][r]),
            );
            let z_hi = _mm256_add_ps(
                _mm256_add_ps(hi_j[0][r], hi_j[2][r]),
                _mm256_add_ps(hi_j[3][r], hi_j[1][r]),
            );
            let y8 = _mm256_add_ps(z_lo, z_hi);
            let x4 = _mm_add_ps(_mm256_castps256_ps128(y8), _mm256_extractf128_ps(y8, 1));
            let mut tmp = [0.0f32; 4];
            unsafe { _mm_storeu_ps(tmp.as_mut_ptr(), x4) };
            sums[r] = (tmp[0] + tmp[2]) + (tmp[1] + tmp[3]);
        }
    }
    let mut i = np;
    while i + 8 <= n {
        let qs = [q0, q1, q2, q3];
        for r in 0..4 {
            let q = qs[r];
            let mut s = sums[r] + (q[i] * y[i]);
            s += q[i + 1] * y[i + 1];
            s += q[i + 2] * y[i + 2];
            s += q[i + 3] * y[i + 3];
            s += q[i + 4] * y[i + 4];
            s += q[i + 5] * y[i + 5];
            s += q[i + 6] * y[i + 6];
            s += q[i + 7] * y[i + 7];
            sums[r] = s;
        }
        i += 8;
    }
    while i < n {
        sums[0] = unsafe { crate::math::fma_ss_x86(q0[i], y[i], sums[0]) };
        sums[1] = unsafe { crate::math::fma_ss_x86(q1[i], y[i], sums[1]) };
        sums[2] = unsafe { crate::math::fma_ss_x86(q2[i], y[i], sums[2]) };
        sums[3] = unsafe { crate::math::fma_ss_x86(q3[i], y[i], sums[3]) };
        i += 1;
    }
    sums
}

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[target_feature(enable = "neon")]
unsafe fn ggml_vec_dot_f32_4q_neon(
    q0: &[f32],
    q1: &[f32],
    q2: &[f32],
    q3: &[f32],
    y: &[f32],
) -> [f32; 4] {
    use core::arch::aarch64::*;
    let n = y.len();
    let np = n & !63;
    let mut sums = [0.0f32; 4];
    if np > 0 {
        let p0 = q0.as_ptr();
        let p1 = q1.as_ptr();
        let p2 = q2.as_ptr();
        let p3 = q3.as_ptr();
        let yp = y.as_ptr();
        let mut acc = [[[vdupq_n_f32(0.0); 4]; 4]; 4];
        for j in 0..4usize {
            let mut c0 = [vdupq_n_f32(0.0); 4];
            let mut c1 = [vdupq_n_f32(0.0); 4];
            let mut c2 = [vdupq_n_f32(0.0); 4];
            let mut c3 = [vdupq_n_f32(0.0); 4];
            let mut i = j * 16;
            while i < np {
                for k in 0..4usize {
                    let off = i + k * 4;
                    let vy = unsafe { vld1q_f32(yp.add(off)) };
                    c0[k] = vfmaq_f32(c0[k], unsafe { vld1q_f32(p0.add(off)) }, vy);
                    c1[k] = vfmaq_f32(c1[k], unsafe { vld1q_f32(p1.add(off)) }, vy);
                    c2[k] = vfmaq_f32(c2[k], unsafe { vld1q_f32(p2.add(off)) }, vy);
                    c3[k] = vfmaq_f32(c3[k], unsafe { vld1q_f32(p3.add(off)) }, vy);
                }
                i += 64;
            }
            acc[0][j] = c0;
            acc[1][j] = c1;
            acc[2][j] = c2;
            acc[3][j] = c3;
        }
        for r in 0..4 {
            let mut z = [vdupq_n_f32(0.0); 4];
            for k in 0..4 {
                let z0 = vaddq_f32(acc[r][0][k], acc[r][2][k]);
                let z1 = vaddq_f32(acc[r][3][k], acc[r][1][k]);
                z[k] = vaddq_f32(z0, z1);
            }
            let y0 = vaddq_f32(z[0], z[2]);
            let y1 = vaddq_f32(z[1], z[3]);
            let x4 = vaddq_f32(y0, y1);
            let mut tmp = [0.0f32; 4];
            unsafe { vst1q_f32(tmp.as_mut_ptr(), x4) };
            sums[r] = (tmp[0] + tmp[2]) + (tmp[1] + tmp[3]);
        }
    }
    let mut i = np;
    while i + 8 <= n {
        let qs = [q0, q1, q2, q3];
        for r in 0..4 {
            let q = qs[r];
            let mut s = sums[r] + (q[i] * y[i]);
            s += q[i + 1] * y[i + 1];
            s += q[i + 2] * y[i + 2];
            s += q[i + 3] * y[i + 3];
            s += q[i + 4] * y[i + 4];
            s += q[i + 5] * y[i + 5];
            s += q[i + 6] * y[i + 6];
            s += q[i + 7] * y[i + 7];
            sums[r] = s;
        }
        i += 8;
    }
    while i < n {
        sums[0] = crate::quant::fma_f32(q0[i], y[i], sums[0]);
        sums[1] = crate::quant::fma_f32(q1[i], y[i], sums[1]);
        sums[2] = crate::quant::fma_f32(q2[i], y[i], sums[2]);
        sums[3] = crate::quant::fma_f32(q3[i], y[i], sums[3]);
        i += 1;
    }
    sums
}

/// 4-query tiled weighted value sum over an `f32`-cached V tensor.
/// Loads each V block once and reuses it across 4 queries, preserving the exact
/// 16-lane reduction tree of `ggml_kqv_weighted_sum` (bit-identical output).
#[allow(clippy::too_many_arguments)]
fn ggml_kqv_weighted_sum_4q(
    out0: &mut [f32],
    out1: &mut [f32],
    out2: &mut [f32],
    out3: &mut [f32],
    w0: &[f32],
    w1: &[f32],
    w2: &[f32],
    w3: &[f32],
    values: &[f32],
    layer_base: usize,
    kv_dim: usize,
    kv_h: usize,
    head_dim: usize,
    lay: usize,
    n_kv: usize,
    filled: usize,
) {
    debug_assert_eq!(w1.len(), w0.len() + 1);
    debug_assert_eq!(w2.len(), w0.len() + 2);
    debug_assert_eq!(w3.len(), w0.len() + 3);
    #[cfg(target_arch = "x86_64")]
    if crate::quant::x86_avx2_fma_supported() {
        // SAFETY: x86_avx2_fma_supported() verified CPUID AVX2 + FMA + OSXSAVE/XCR0.
        unsafe {
            ggml_kqv_weighted_sum_4q_avx2(
                out0, out1, out2, out3, w0, w1, w2, w3, values, layer_base, kv_dim, kv_h, head_dim,
                lay, n_kv, filled,
            );
        }
        return;
    }
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    {
        // SAFETY: NEON is statically enabled by target_feature = "neon".
        unsafe {
            ggml_kqv_weighted_sum_4q_neon(
                out0, out1, out2, out3, w0, w1, w2, w3, values, layer_base, kv_dim, kv_h, head_dim,
                lay, n_kv, filled,
            );
        }
        return;
    }
    #[allow(unreachable_code)]
    ggml_kqv_weighted_sum_4q_scalar(
        out0, out1, out2, out3, w0, w1, w2, w3, values, layer_base, kv_dim, kv_h, head_dim, lay,
        n_kv, filled,
    );
}

#[allow(dead_code, clippy::too_many_arguments)]
fn ggml_kqv_weighted_sum_4q_scalar(
    out0: &mut [f32],
    out1: &mut [f32],
    out2: &mut [f32],
    out3: &mut [f32],
    w0: &[f32],
    w1: &[f32],
    w2: &[f32],
    w3: &[f32],
    values: &[f32],
    layer_base: usize,
    kv_dim: usize,
    kv_h: usize,
    head_dim: usize,
    lay: usize,
    n_kv: usize,
    filled: usize,
) {
    let shared_len = w0.len();
    for i in 0..head_dim {
        let mut l0 = [0.0f32; 16];
        let mut l1 = [0.0f32; 16];
        let mut l2 = [0.0f32; 16];
        let mut l3 = [0.0f32; 16];
        for t in 0..shared_len {
            let v = values[kv_off(layer_base, t, kv_dim, kv_h, head_dim, lay, n_kv, filled) + i];
            let idx = t % 16;
            l0[idx] = crate::quant::fma_f32(v, w0[t], l0[idx]);
            l1[idx] = crate::quant::fma_f32(v, w1[t], l1[idx]);
            l2[idx] = crate::quant::fma_f32(v, w2[t], l2[idx]);
            l3[idx] = crate::quant::fma_f32(v, w3[t], l3[idx]);
        }
        {
            let t = shared_len;
            let v = values[kv_off(layer_base, t, kv_dim, kv_h, head_dim, lay, n_kv, filled) + i];
            let idx = t % 16;
            l1[idx] = crate::quant::fma_f32(v, w1[t], l1[idx]);
            l2[idx] = crate::quant::fma_f32(v, w2[t], l2[idx]);
            l3[idx] = crate::quant::fma_f32(v, w3[t], l3[idx]);
        }
        {
            let t = shared_len + 1;
            let v = values[kv_off(layer_base, t, kv_dim, kv_h, head_dim, lay, n_kv, filled) + i];
            let idx = t % 16;
            l2[idx] = crate::quant::fma_f32(v, w2[t], l2[idx]);
            l3[idx] = crate::quant::fma_f32(v, w3[t], l3[idx]);
        }
        {
            let t = shared_len + 2;
            let v = values[kv_off(layer_base, t, kv_dim, kv_h, head_dim, lay, n_kv, filled) + i];
            let idx = t % 16;
            l3[idx] = crate::quant::fma_f32(v, w3[t], l3[idx]);
        }
        let reduce = |lanes: &[f32; 16]| -> f32 {
            let mut y8 = [0.0f32; 8];
            for l in 0..8 {
                y8[l] = lanes[l] + lanes[l + 8];
            }
            let mut x4 = [0.0f32; 4];
            for l in 0..4 {
                x4[l] = y8[l] + y8[l + 4];
            }
            (x4[0] + x4[2]) + (x4[1] + x4[3])
        };
        out0[i] = reduce(&l0);
        out1[i] = reduce(&l1);
        out2[i] = reduce(&l2);
        out3[i] = reduce(&l3);
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
#[allow(clippy::too_many_arguments)]
unsafe fn ggml_kqv_weighted_sum_4q_avx2(
    out0: &mut [f32],
    out1: &mut [f32],
    out2: &mut [f32],
    out3: &mut [f32],
    w0: &[f32],
    w1: &[f32],
    w2: &[f32],
    w3: &[f32],
    values: &[f32],
    layer_base: usize,
    kv_dim: usize,
    kv_h: usize,
    head_dim: usize,
    lay: usize,
    n_kv: usize,
    filled: usize,
) {
    use core::arch::x86_64::*;
    let vp = values.as_ptr();
    let shared_len = w0.len();

    #[target_feature(enable = "avx2")]
    #[inline]
    unsafe fn reduce16_avx2(lanes: &[__m256; 16]) -> __m256 {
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
        _mm256_add_ps(p0, p1)
    }

    let mut i = 0usize;
    while i + 8 <= head_dim {
        let mut l0 = [_mm256_setzero_ps(); 16];
        let mut l1 = [_mm256_setzero_ps(); 16];
        let mut l2 = [_mm256_setzero_ps(); 16];
        let mut l3 = [_mm256_setzero_ps(); 16];
        for t in 0..shared_len {
            let v = unsafe {
                _mm256_loadu_ps(
                    vp.add(kv_off(layer_base, t, kv_dim, kv_h, head_dim, lay, n_kv, filled) + i),
                )
            };
            let idx = t & 15;
            l0[idx] = _mm256_fmadd_ps(v, _mm256_set1_ps(unsafe { *w0.get_unchecked(t) }), l0[idx]);
            l1[idx] = _mm256_fmadd_ps(v, _mm256_set1_ps(unsafe { *w1.get_unchecked(t) }), l1[idx]);
            l2[idx] = _mm256_fmadd_ps(v, _mm256_set1_ps(unsafe { *w2.get_unchecked(t) }), l2[idx]);
            l3[idx] = _mm256_fmadd_ps(v, _mm256_set1_ps(unsafe { *w3.get_unchecked(t) }), l3[idx]);
        }
        {
            let t = shared_len;
            let v = unsafe {
                _mm256_loadu_ps(
                    vp.add(kv_off(layer_base, t, kv_dim, kv_h, head_dim, lay, n_kv, filled) + i),
                )
            };
            let idx = t & 15;
            l1[idx] = _mm256_fmadd_ps(v, _mm256_set1_ps(w1[t]), l1[idx]);
            l2[idx] = _mm256_fmadd_ps(v, _mm256_set1_ps(w2[t]), l2[idx]);
            l3[idx] = _mm256_fmadd_ps(v, _mm256_set1_ps(w3[t]), l3[idx]);
        }
        {
            let t = shared_len + 1;
            let v = unsafe {
                _mm256_loadu_ps(
                    vp.add(kv_off(layer_base, t, kv_dim, kv_h, head_dim, lay, n_kv, filled) + i),
                )
            };
            let idx = t & 15;
            l2[idx] = _mm256_fmadd_ps(v, _mm256_set1_ps(w2[t]), l2[idx]);
            l3[idx] = _mm256_fmadd_ps(v, _mm256_set1_ps(w3[t]), l3[idx]);
        }
        {
            let t = shared_len + 2;
            let v = unsafe {
                _mm256_loadu_ps(
                    vp.add(kv_off(layer_base, t, kv_dim, kv_h, head_dim, lay, n_kv, filled) + i),
                )
            };
            let idx = t & 15;
            l3[idx] = _mm256_fmadd_ps(v, _mm256_set1_ps(w3[t]), l3[idx]);
        }
        unsafe {
            _mm256_storeu_ps(out0.as_mut_ptr().add(i), reduce16_avx2(&l0));
            _mm256_storeu_ps(out1.as_mut_ptr().add(i), reduce16_avx2(&l1));
            _mm256_storeu_ps(out2.as_mut_ptr().add(i), reduce16_avx2(&l2));
            _mm256_storeu_ps(out3.as_mut_ptr().add(i), reduce16_avx2(&l3));
        }
        i += 8;
    }
    while i < head_dim {
        let mut l0 = [0.0f32; 16];
        let mut l1 = [0.0f32; 16];
        let mut l2 = [0.0f32; 16];
        let mut l3 = [0.0f32; 16];
        for t in 0..shared_len {
            let v = values[kv_off(layer_base, t, kv_dim, kv_h, head_dim, lay, n_kv, filled) + i];
            let idx = t & 15;
            l0[idx] = unsafe { crate::math::fma_ss_x86(v, w0[t], l0[idx]) };
            l1[idx] = unsafe { crate::math::fma_ss_x86(v, w1[t], l1[idx]) };
            l2[idx] = unsafe { crate::math::fma_ss_x86(v, w2[t], l2[idx]) };
            l3[idx] = unsafe { crate::math::fma_ss_x86(v, w3[t], l3[idx]) };
        }
        {
            let t = shared_len;
            let v = values[kv_off(layer_base, t, kv_dim, kv_h, head_dim, lay, n_kv, filled) + i];
            let idx = t & 15;
            l1[idx] = unsafe { crate::math::fma_ss_x86(v, w1[t], l1[idx]) };
            l2[idx] = unsafe { crate::math::fma_ss_x86(v, w2[t], l2[idx]) };
            l3[idx] = unsafe { crate::math::fma_ss_x86(v, w3[t], l3[idx]) };
        }
        {
            let t = shared_len + 1;
            let v = values[kv_off(layer_base, t, kv_dim, kv_h, head_dim, lay, n_kv, filled) + i];
            let idx = t & 15;
            l2[idx] = unsafe { crate::math::fma_ss_x86(v, w2[t], l2[idx]) };
            l3[idx] = unsafe { crate::math::fma_ss_x86(v, w3[t], l3[idx]) };
        }
        {
            let t = shared_len + 2;
            let v = values[kv_off(layer_base, t, kv_dim, kv_h, head_dim, lay, n_kv, filled) + i];
            let idx = t & 15;
            l3[idx] = unsafe { crate::math::fma_ss_x86(v, w3[t], l3[idx]) };
        }
        let reduce = |lanes: &[f32; 16]| -> f32 {
            let mut y8 = [0.0f32; 8];
            for l in 0..8 {
                y8[l] = lanes[l] + lanes[l + 8];
            }
            let mut x4 = [0.0f32; 4];
            for l in 0..4 {
                x4[l] = y8[l] + y8[l + 4];
            }
            (x4[0] + x4[2]) + (x4[1] + x4[3])
        };
        out0[i] = reduce(&l0);
        out1[i] = reduce(&l1);
        out2[i] = reduce(&l2);
        out3[i] = reduce(&l3);
        i += 1;
    }
}

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[target_feature(enable = "neon")]
#[allow(clippy::too_many_arguments)]
unsafe fn ggml_kqv_weighted_sum_4q_neon(
    out0: &mut [f32],
    out1: &mut [f32],
    out2: &mut [f32],
    out3: &mut [f32],
    w0: &[f32],
    w1: &[f32],
    w2: &[f32],
    w3: &[f32],
    values: &[f32],
    layer_base: usize,
    kv_dim: usize,
    kv_h: usize,
    head_dim: usize,
    lay: usize,
    n_kv: usize,
    filled: usize,
) {
    use core::arch::aarch64::*;
    let vp = values.as_ptr();
    let shared_len = w0.len();

    #[target_feature(enable = "neon")]
    #[inline]
    unsafe fn reduce16_neon(lanes: &[float32x4_t; 16]) -> float32x4_t {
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
        vaddq_f32(p0, p1)
    }

    let mut i = 0usize;
    while i + 4 <= head_dim {
        let mut l0 = [vdupq_n_f32(0.0); 16];
        let mut l1 = [vdupq_n_f32(0.0); 16];
        let mut l2 = [vdupq_n_f32(0.0); 16];
        let mut l3 = [vdupq_n_f32(0.0); 16];
        for t in 0..shared_len {
            let v = unsafe {
                vld1q_f32(
                    vp.add(kv_off(layer_base, t, kv_dim, kv_h, head_dim, lay, n_kv, filled) + i),
                )
            };
            let idx = t & 15;
            l0[idx] = vfmaq_f32(l0[idx], v, vdupq_n_f32(unsafe { *w0.get_unchecked(t) }));
            l1[idx] = vfmaq_f32(l1[idx], v, vdupq_n_f32(unsafe { *w1.get_unchecked(t) }));
            l2[idx] = vfmaq_f32(l2[idx], v, vdupq_n_f32(unsafe { *w2.get_unchecked(t) }));
            l3[idx] = vfmaq_f32(l3[idx], v, vdupq_n_f32(unsafe { *w3.get_unchecked(t) }));
        }
        {
            let t = shared_len;
            let v = unsafe {
                vld1q_f32(
                    vp.add(kv_off(layer_base, t, kv_dim, kv_h, head_dim, lay, n_kv, filled) + i),
                )
            };
            let idx = t & 15;
            l1[idx] = vfmaq_f32(l1[idx], v, vdupq_n_f32(w1[t]));
            l2[idx] = vfmaq_f32(l2[idx], v, vdupq_n_f32(w2[t]));
            l3[idx] = vfmaq_f32(l3[idx], v, vdupq_n_f32(w3[t]));
        }
        {
            let t = shared_len + 1;
            let v = unsafe {
                vld1q_f32(
                    vp.add(kv_off(layer_base, t, kv_dim, kv_h, head_dim, lay, n_kv, filled) + i),
                )
            };
            let idx = t & 15;
            l2[idx] = vfmaq_f32(l2[idx], v, vdupq_n_f32(w2[t]));
            l3[idx] = vfmaq_f32(l3[idx], v, vdupq_n_f32(w3[t]));
        }
        {
            let t = shared_len + 2;
            let v = unsafe {
                vld1q_f32(
                    vp.add(kv_off(layer_base, t, kv_dim, kv_h, head_dim, lay, n_kv, filled) + i),
                )
            };
            let idx = t & 15;
            l3[idx] = vfmaq_f32(l3[idx], v, vdupq_n_f32(w3[t]));
        }
        unsafe {
            vst1q_f32(out0.as_mut_ptr().add(i), reduce16_neon(&l0));
            vst1q_f32(out1.as_mut_ptr().add(i), reduce16_neon(&l1));
            vst1q_f32(out2.as_mut_ptr().add(i), reduce16_neon(&l2));
            vst1q_f32(out3.as_mut_ptr().add(i), reduce16_neon(&l3));
        }
        i += 4;
    }
    while i < head_dim {
        let mut l0 = [0.0f32; 16];
        let mut l1 = [0.0f32; 16];
        let mut l2 = [0.0f32; 16];
        let mut l3 = [0.0f32; 16];
        for t in 0..shared_len {
            let v = values[kv_off(layer_base, t, kv_dim, kv_h, head_dim, lay, n_kv, filled) + i];
            let idx = t & 15;
            l0[idx] = crate::quant::fma_f32(v, w0[t], l0[idx]);
            l1[idx] = crate::quant::fma_f32(v, w1[t], l1[idx]);
            l2[idx] = crate::quant::fma_f32(v, w2[t], l2[idx]);
            l3[idx] = crate::quant::fma_f32(v, w3[t], l3[idx]);
        }
        {
            let t = shared_len;
            let v = values[kv_off(layer_base, t, kv_dim, kv_h, head_dim, lay, n_kv, filled) + i];
            let idx = t & 15;
            l1[idx] = crate::quant::fma_f32(v, w1[t], l1[idx]);
            l2[idx] = crate::quant::fma_f32(v, w2[t], l2[idx]);
            l3[idx] = crate::quant::fma_f32(v, w3[t], l3[idx]);
        }
        {
            let t = shared_len + 1;
            let v = values[kv_off(layer_base, t, kv_dim, kv_h, head_dim, lay, n_kv, filled) + i];
            let idx = t & 15;
            l2[idx] = crate::quant::fma_f32(v, w2[t], l2[idx]);
            l3[idx] = crate::quant::fma_f32(v, w3[t], l3[idx]);
        }
        {
            let t = shared_len + 2;
            let v = values[kv_off(layer_base, t, kv_dim, kv_h, head_dim, lay, n_kv, filled) + i];
            let idx = t & 15;
            l3[idx] = crate::quant::fma_f32(v, w3[t], l3[idx]);
        }
        let reduce = |lanes: &[f32; 16]| -> f32 {
            let mut y8 = [0.0f32; 8];
            for l in 0..8 {
                y8[l] = lanes[l] + lanes[l + 8];
            }
            let mut x4 = [0.0f32; 4];
            for l in 0..4 {
                x4[l] = y8[l] + y8[l + 4];
            }
            (x4[0] + x4[2]) + (x4[1] + x4[3])
        };
        out0[i] = reduce(&l0);
        out1[i] = reduce(&l1);
        out2[i] = reduce(&l2);
        out3[i] = reduce(&l3);
        i += 1;
    }
}

#[inline]
fn add_bias_in_place(dst: &mut [f32], bias: &[f32]) {
    debug_assert_eq!(dst.len(), bias.len());
    for (d, &b) in dst.iter_mut().zip(bias.iter()) {
        *d += b;
    }
}

#[inline]
fn rmsnorm_heads_in_place(
    vec: &mut [f32],
    n_heads: usize,
    head_dim: usize,
    weight: &[f32],
    eps: f32,
) {
    debug_assert_eq!(vec.len(), n_heads * head_dim);
    debug_assert_eq!(weight.len(), head_dim);
    for h in 0..n_heads {
        let head = &mut vec[h * head_dim..(h + 1) * head_dim];
        let mut ss = 0.0f64;
        for &v in head.iter() {
            ss += f64::from(v * v);
        }
        let mean = (ss / (head_dim as f64)) as f32;
        let inv_rms = 1.0 / sqrt_f32(mean + eps);
        for i in 0..head_dim {
            head[i] = head[i] * inv_rms * weight[i];
        }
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
    apply_rope_ext(
        vec,
        n_heads,
        head_dim,
        rope_dim,
        pos,
        freq_base,
        RopeType::Norm,
        None,
    );
}

/// Apply Rotary Position Embeddings in place with configurable pair layout
/// (`Norm` for Llama or `Neox` for Qwen2/Qwen3) and optional per-frequency
/// divisors (`rope_freqs.weight` for Llama 3.2 scaling).
#[allow(clippy::too_many_arguments)]
pub fn apply_rope_ext(
    vec: &mut [f32],
    n_heads: usize,
    head_dim: usize,
    rope_dim: usize,
    pos: usize,
    freq_base: f32,
    rope_type: RopeType,
    freq_factors: Option<&[f32]>,
) {
    // Match ggml RoPE cache: theta starts at the position and is multiplied by
    // theta_scale = powf(freq_base, -2/n_dims) in f32 for each pair. Optional
    // freq_factors divide theta before sincosf (matching ggml_rope_cache_init).
    let theta_scale = pow_f64(f64::from(freq_base), f64::from(-2.0f32 / rope_dim as f32)) as f32;
    let mut theta = pos as f32;

    match rope_type {
        RopeType::Norm => {
            for i in (0..rope_dim).step_by(2) {
                let ff = freq_factors.map_or(1.0f32, |f| f[i / 2]);
                let (s, c) = crate::math::glibc_sincosf(theta / ff);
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
        RopeType::Neox => {
            let half = rope_dim / 2;
            for i in 0..half {
                let ff = freq_factors.map_or(1.0f32, |f| f[i]);
                let (s, c) = crate::math::glibc_sincosf(theta / ff);
                theta *= theta_scale;
                for h in 0..n_heads {
                    let base = h * head_dim + i;
                    let x0 = vec[base];
                    let x1 = vec[base + half];
                    vec[base] = crate::quant::fma_f32(x0, c, -(x1 * s));
                    vec[base + half] = crate::quant::fma_f32(x0, s, x1 * c);
                }
            }
        }
    }
}

/// Apply RoPE to both Q and K for the same token position, computing
/// `glibc_sincosf(theta / ff)` once per rotary pair instead of twice.
/// Supports the `Norm` (Llama, SmolLM2) and `Neox` (Qwen2/Qwen3) pair layouts and
/// optional `rope_freqs` divisors (Llama 3.2). Bit-identical to calling
/// `apply_rope_ext` separately on `q` and `k`.
#[allow(clippy::too_many_arguments)]
fn apply_rope_qk_ext(
    q: &mut [f32],
    n_heads: usize,
    k: &mut [f32],
    n_kv_heads: usize,
    head_dim: usize,
    rope_dim: usize,
    pos: usize,
    freq_base: f32,
    rope_type: RopeType,
    freq_factors: Option<&[f32]>,
) {
    let theta_scale = pow_f64(f64::from(freq_base), f64::from(-2.0f32 / rope_dim as f32)) as f32;
    let mut theta = pos as f32;

    #[inline(always)]
    fn rotate_heads(
        vec: &mut [f32],
        n_heads: usize,
        head_dim: usize,
        off0: usize,
        off1: usize,
        s: f32,
        c: f32,
    ) {
        for h in 0..n_heads {
            let base = h * head_dim;
            let x0 = vec[base + off0];
            let x1 = vec[base + off1];
            vec[base + off0] = crate::quant::fma_f32(x0, c, -(x1 * s));
            vec[base + off1] = crate::quant::fma_f32(x0, s, x1 * c);
        }
    }

    match rope_type {
        RopeType::Norm => {
            for i in (0..rope_dim).step_by(2) {
                let ff = freq_factors.map_or(1.0f32, |f| f[i / 2]);
                let (s, c) = crate::math::glibc_sincosf(theta / ff);
                theta *= theta_scale;
                rotate_heads(q, n_heads, head_dim, i, i + 1, s, c);
                rotate_heads(k, n_kv_heads, head_dim, i, i + 1, s, c);
            }
        }
        RopeType::Neox => {
            let half = rope_dim / 2;
            for i in 0..half {
                let ff = freq_factors.map_or(1.0f32, |f| f[i]);
                let (s, c) = crate::math::glibc_sincosf(theta / ff);
                theta *= theta_scale;
                rotate_heads(q, n_heads, head_dim, i, i + half, s, c);
                rotate_heads(k, n_kv_heads, head_dim, i, i + half, s, c);
            }
        }
    }
}

/// Numerically stable in-place softmax.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn softmax_exp_avx2_fma(x: &mut [f32], max_val: f32) {
    use core::arch::x86_64::*;
    let n = x.len();
    let vmax = _mm256_set1_ps(max_val);
    let mut i = 0usize;
    while i + 8 <= n {
        let v = unsafe { _mm256_loadu_ps(x.as_ptr().add(i)) };
        let e = unsafe { crate::math::ggml_expf_avx2_8(_mm256_sub_ps(v, vmax)) };
        unsafe { _mm256_storeu_ps(x.as_mut_ptr().add(i), e) };
        i += 8;
    }
    while i < n {
        x[i] = unsafe { crate::math::ggml_expf_x86_fma(x[i] - max_val) };
        i += 1;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "fma")]
unsafe fn softmax_exp_x86_fma(x: &mut [f32], max_val: f32) {
    for v in x.iter_mut() {
        *v = unsafe { crate::math::ggml_expf_x86_fma(*v - max_val) };
    }
}

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[target_feature(enable = "neon")]
unsafe fn softmax_exp_neon(x: &mut [f32], max_val: f32) {
    use core::arch::aarch64::*;
    let n = x.len();
    let vmax = vdupq_n_f32(max_val);
    let mut i = 0usize;
    while i + 4 <= n {
        let v = unsafe { vld1q_f32(x.as_ptr().add(i)) };
        let e = unsafe { crate::math::ggml_expf_neon_4(vsubq_f32(v, vmax)) };
        unsafe { vst1q_f32(x.as_mut_ptr().add(i), e) };
        i += 4;
    }
    while i < n {
        x[i] = crate::math::ggml_expf(x[i] - max_val);
        i += 1;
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
    {
        if crate::quant::x86_avx2_fma_supported() {
            // SAFETY: x86_avx2_fma_supported() verified CPUID AVX2 + FMA + OSXSAVE/XCR0.
            unsafe { softmax_exp_avx2_fma(x, max_val) };
        } else if crate::quant::x86_fma_supported() {
            // SAFETY: x86_fma_supported() verified CPUID FMA support.
            unsafe { softmax_exp_x86_fma(x, max_val) };
        } else {
            for v in x.iter_mut() {
                *v = crate::math::ggml_expf(*v - max_val);
            }
        }
    }
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    {
        // SAFETY: NEON is statically enabled by target_feature = "neon".
        unsafe { softmax_exp_neon(x, max_val) };
    }
    #[cfg(not(any(
        target_arch = "x86_64",
        all(target_arch = "aarch64", target_feature = "neon")
    )))]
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

/// Dot product between an `f32` query vector and a GGML `Q8_0` key row (34 bytes per 32
/// elements: 2-byte little-endian `f16` scale followed by 32 `i8` values).
///
/// Each 32-element block accumulates 4 groups of 8 elements into 8 lanes using fused
/// multiply-add, reduces the 8 lanes in a fixed binary tree, and FMAs `block_sum * d` into
/// the running total. Scalar, AVX2+FMA, and NEON follow this exact operation order and are
/// bit-identical.
fn ggml_vec_dot_f32_q8_0(x: &[f32], y_q8: &[u8]) -> f32 {
    debug_assert!(x.len().is_multiple_of(32));
    debug_assert_eq!(y_q8.len(), (x.len() / 32) * 34);
    #[cfg(target_arch = "x86_64")]
    if crate::quant::x86_avx2_fma_supported() {
        // SAFETY: x86_avx2_fma_supported() verified CPUID AVX2 + FMA + OSXSAVE/XCR0.
        return unsafe { ggml_vec_dot_f32_q8_0_avx2(x, y_q8) };
    }
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    {
        // SAFETY: NEON is statically enabled by target_feature = "neon".
        return unsafe { ggml_vec_dot_f32_q8_0_neon(x, y_q8) };
    }
    #[allow(unreachable_code)]
    ggml_vec_dot_f32_q8_0_scalar(x, y_q8)
}

fn ggml_vec_dot_f32_q8_0_scalar(x: &[f32], y_q8: &[u8]) -> f32 {
    let blocks = x.len() / 32;
    let mut total = 0.0f32;
    for b in 0..blocks {
        let blk = &y_q8[b * 34..(b + 1) * 34];
        let d = f16_to_f32(u16::from_le_bytes([blk[0], blk[1]]));
        let qs = &blk[2..34];
        let xb = &x[b * 32..(b + 1) * 32];
        let mut acc = [0.0f32; 8];
        for g in 0..4 {
            let off = g * 8;
            for l in 0..8 {
                acc[l] = crate::quant::fma_f32(xb[off + l], (qs[off + l] as i8) as f32, acc[l]);
            }
        }
        let x4 = [
            acc[0] + acc[4],
            acc[1] + acc[5],
            acc[2] + acc[6],
            acc[3] + acc[7],
        ];
        let block_sum = (x4[0] + x4[2]) + (x4[1] + x4[3]);
        total = crate::quant::fma_f32(block_sum, d, total);
    }
    total
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn ggml_vec_dot_f32_q8_0_avx2(x: &[f32], y_q8: &[u8]) -> f32 {
    use core::arch::x86_64::*;
    let blocks = x.len() / 32;
    let xp = x.as_ptr();
    let yp = y_q8.as_ptr();
    let mut total = 0.0f32;
    for b in 0..blocks {
        let blk = unsafe { yp.add(b * 34) };
        let d = f16_to_f32(u16::from_le_bytes(unsafe { [*blk, *blk.add(1)] }));
        let qs = unsafe { blk.add(2) };
        let xb = unsafe { xp.add(b * 32) };
        let mut acc = _mm256_setzero_ps();
        for g in 0..4 {
            let off = g * 8;
            let vx = unsafe { _mm256_loadu_ps(xb.add(off)) };
            let vq8 = unsafe { _mm_loadl_epi64(qs.add(off).cast::<__m128i>()) };
            let vq32 = _mm256_cvtepi8_epi32(vq8);
            let vy = _mm256_cvtepi32_ps(vq32);
            acc = _mm256_fmadd_ps(vx, vy, acc);
        }
        let x4 = _mm_add_ps(_mm256_castps256_ps128(acc), _mm256_extractf128_ps(acc, 1));
        let mut tmp = [0.0f32; 4];
        unsafe { _mm_storeu_ps(tmp.as_mut_ptr(), x4) };
        let block_sum = (tmp[0] + tmp[2]) + (tmp[1] + tmp[3]);
        total = unsafe { crate::math::fma_ss_x86(block_sum, d, total) };
    }
    total
}

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[target_feature(enable = "neon")]
unsafe fn ggml_vec_dot_f32_q8_0_neon(x: &[f32], y_q8: &[u8]) -> f32 {
    use core::arch::aarch64::*;
    let blocks = x.len() / 32;
    let xp = x.as_ptr();
    let yp = y_q8.as_ptr();
    let mut total = 0.0f32;
    for b in 0..blocks {
        let blk = unsafe { yp.add(b * 34) };
        let d = f16_to_f32(u16::from_le_bytes(unsafe { [*blk, *blk.add(1)] }));
        let qs = unsafe { blk.add(2).cast::<i8>() };
        let xb = unsafe { xp.add(b * 32) };
        let mut acc_lo = vdupq_n_f32(0.0);
        let mut acc_hi = vdupq_n_f32(0.0);
        for half in 0..2 {
            let v16 = unsafe { vld1q_s8(qs.add(half * 16)) };
            let i16_0 = vmovl_s8(vget_low_s8(v16));
            let i16_1 = vmovl_high_s8(v16);
            let f0 = vcvtq_f32_s32(vmovl_s16(vget_low_s16(i16_0)));
            let f1 = vcvtq_f32_s32(vmovl_high_s16(i16_0));
            let f2 = vcvtq_f32_s32(vmovl_s16(vget_low_s16(i16_1)));
            let f3 = vcvtq_f32_s32(vmovl_high_s16(i16_1));
            let off = half * 16;
            let x0 = unsafe { vld1q_f32(xb.add(off)) };
            let x1 = unsafe { vld1q_f32(xb.add(off + 4)) };
            let x2 = unsafe { vld1q_f32(xb.add(off + 8)) };
            let x3 = unsafe { vld1q_f32(xb.add(off + 12)) };
            acc_lo = vfmaq_f32(acc_lo, x0, f0);
            acc_hi = vfmaq_f32(acc_hi, x1, f1);
            acc_lo = vfmaq_f32(acc_lo, x2, f2);
            acc_hi = vfmaq_f32(acc_hi, x3, f3);
        }
        let x4 = vaddq_f32(acc_lo, acc_hi);
        let mut tmp = [0.0f32; 4];
        unsafe { vst1q_f32(tmp.as_mut_ptr(), x4) };
        let block_sum = (tmp[0] + tmp[2]) + (tmp[1] + tmp[3]);
        total = crate::quant::fma_f32(block_sum, d, total);
    }
    total
}

/// 4-query dot product against one `Q8_0` key row, bit-identical to four calls to
/// `ggml_vec_dot_f32_q8_0`.
fn ggml_vec_dot_f32_q8_0_4q(
    q0: &[f32],
    q1: &[f32],
    q2: &[f32],
    q3: &[f32],
    y_q8: &[u8],
) -> [f32; 4] {
    #[cfg(target_arch = "x86_64")]
    if crate::quant::x86_avx2_fma_supported() {
        // SAFETY: x86_avx2_fma_supported() verified CPUID AVX2 + FMA + OSXSAVE/XCR0.
        return unsafe { ggml_vec_dot_f32_q8_0_4q_avx2(q0, q1, q2, q3, y_q8) };
    }
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    {
        // SAFETY: NEON is statically enabled by target_feature = "neon".
        return unsafe { ggml_vec_dot_f32_q8_0_4q_neon(q0, q1, q2, q3, y_q8) };
    }
    #[allow(unreachable_code)]
    [
        ggml_vec_dot_f32_q8_0_scalar(q0, y_q8),
        ggml_vec_dot_f32_q8_0_scalar(q1, y_q8),
        ggml_vec_dot_f32_q8_0_scalar(q2, y_q8),
        ggml_vec_dot_f32_q8_0_scalar(q3, y_q8),
    ]
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn ggml_vec_dot_f32_q8_0_4q_avx2(
    q0: &[f32],
    q1: &[f32],
    q2: &[f32],
    q3: &[f32],
    y_q8: &[u8],
) -> [f32; 4] {
    use core::arch::x86_64::*;
    let blocks = q0.len() / 32;
    let p0 = q0.as_ptr();
    let p1 = q1.as_ptr();
    let p2 = q2.as_ptr();
    let p3 = q3.as_ptr();
    let yp = y_q8.as_ptr();
    let mut totals = [0.0f32; 4];
    for b in 0..blocks {
        let blk = unsafe { yp.add(b * 34) };
        let d = f16_to_f32(u16::from_le_bytes(unsafe { [*blk, *blk.add(1)] }));
        let qs = unsafe { blk.add(2) };
        let base = b * 32;
        let mut a0 = _mm256_setzero_ps();
        let mut a1 = _mm256_setzero_ps();
        let mut a2 = _mm256_setzero_ps();
        let mut a3 = _mm256_setzero_ps();
        for g in 0..4 {
            let off = base + g * 8;
            let vq8 = unsafe { _mm_loadl_epi64(qs.add(g * 8).cast::<__m128i>()) };
            let vy = _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(vq8));
            a0 = _mm256_fmadd_ps(unsafe { _mm256_loadu_ps(p0.add(off)) }, vy, a0);
            a1 = _mm256_fmadd_ps(unsafe { _mm256_loadu_ps(p1.add(off)) }, vy, a1);
            a2 = _mm256_fmadd_ps(unsafe { _mm256_loadu_ps(p2.add(off)) }, vy, a2);
            a3 = _mm256_fmadd_ps(unsafe { _mm256_loadu_ps(p3.add(off)) }, vy, a3);
        }
        for (slot, a) in totals.iter_mut().zip([a0, a1, a2, a3]) {
            let x4 = _mm_add_ps(_mm256_castps256_ps128(a), _mm256_extractf128_ps(a, 1));
            let mut tmp = [0.0f32; 4];
            unsafe { _mm_storeu_ps(tmp.as_mut_ptr(), x4) };
            let block_sum = (tmp[0] + tmp[2]) + (tmp[1] + tmp[3]);
            *slot = unsafe { crate::math::fma_ss_x86(block_sum, d, *slot) };
        }
    }
    totals
}

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[target_feature(enable = "neon")]
unsafe fn ggml_vec_dot_f32_q8_0_4q_neon(
    q0: &[f32],
    q1: &[f32],
    q2: &[f32],
    q3: &[f32],
    y_q8: &[u8],
) -> [f32; 4] {
    use core::arch::aarch64::*;
    let blocks = q0.len() / 32;
    let p0 = q0.as_ptr();
    let p1 = q1.as_ptr();
    let p2 = q2.as_ptr();
    let p3 = q3.as_ptr();
    let yp = y_q8.as_ptr();
    let mut totals = [0.0f32; 4];
    for b in 0..blocks {
        let blk = unsafe { yp.add(b * 34) };
        let d = f16_to_f32(u16::from_le_bytes(unsafe { [*blk, *blk.add(1)] }));
        let qs = unsafe { blk.add(2).cast::<i8>() };
        let base = b * 32;
        let mut lo = [vdupq_n_f32(0.0); 4];
        let mut hi = [vdupq_n_f32(0.0); 4];
        for half in 0..2 {
            let v16 = unsafe { vld1q_s8(qs.add(half * 16)) };
            let i16_0 = vmovl_s8(vget_low_s8(v16));
            let i16_1 = vmovl_high_s8(v16);
            let f0 = vcvtq_f32_s32(vmovl_s16(vget_low_s16(i16_0)));
            let f1 = vcvtq_f32_s32(vmovl_high_s16(i16_0));
            let f2 = vcvtq_f32_s32(vmovl_s16(vget_low_s16(i16_1)));
            let f3 = vcvtq_f32_s32(vmovl_high_s16(i16_1));
            let off = base + half * 16;
            for (k, ptr) in [p0, p1, p2, p3].iter().enumerate() {
                lo[k] = vfmaq_f32(lo[k], unsafe { vld1q_f32(ptr.add(off)) }, f0);
                hi[k] = vfmaq_f32(hi[k], unsafe { vld1q_f32(ptr.add(off + 4)) }, f1);
                lo[k] = vfmaq_f32(lo[k], unsafe { vld1q_f32(ptr.add(off + 8)) }, f2);
                hi[k] = vfmaq_f32(hi[k], unsafe { vld1q_f32(ptr.add(off + 12)) }, f3);
            }
        }
        for k in 0..4 {
            let x4 = vaddq_f32(lo[k], hi[k]);
            let mut tmp = [0.0f32; 4];
            unsafe { vst1q_f32(tmp.as_mut_ptr(), x4) };
            let block_sum = (tmp[0] + tmp[2]) + (tmp[1] + tmp[3]);
            totals[k] = crate::quant::fma_f32(block_sum, d, totals[k]);
        }
    }
    totals
}

/// Position-outer weighted sum over `Q8_0` cached value rows.
///
/// For each position `t` and 32-element block `b`, pre-multiplies `wd = weights[t] * d`
/// and accumulates `fma((q_j as i8) as f32, wd, lanes[i][t & 15])` across 16 lanes, then
/// reduces with `reduce16_lanes`. Scalar, AVX2+FMA, and NEON are bit-identical.
#[allow(clippy::too_many_arguments)]
fn ggml_kqv_weighted_sum_q8_0(
    out_head: &mut [f32],
    weights: &[f32],
    values_q8: &[u8],
    layer_base_bytes: usize,
    stride_bytes: usize,
    kv_h: usize,
    head_dim: usize,
    row_bytes: usize,
    lay: usize,
    n_kv: usize,
    filled: usize,
) {
    if head_dim > PV_POS_OUTER_MAX_HEAD_DIM {
        ggml_kqv_weighted_sum_q8_0_scalar_large(
            out_head,
            weights,
            values_q8,
            layer_base_bytes,
            stride_bytes,
            kv_h,
            head_dim,
            row_bytes,
            lay,
            n_kv,
            filled,
        );
        return;
    }
    #[cfg(target_arch = "x86_64")]
    if crate::quant::x86_avx2_fma_supported() {
        // SAFETY: x86_avx2_fma_supported() verified CPUID AVX2 + FMA + OSXSAVE/XCR0.
        unsafe {
            ggml_kqv_weighted_sum_q8_0_avx2(
                out_head,
                weights,
                values_q8,
                layer_base_bytes,
                stride_bytes,
                kv_h,
                head_dim,
                row_bytes,
                lay,
                n_kv,
                filled,
            );
        }
        return;
    }
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    {
        // SAFETY: NEON is statically enabled by target_feature = "neon".
        unsafe {
            ggml_kqv_weighted_sum_q8_0_neon(
                out_head,
                weights,
                values_q8,
                layer_base_bytes,
                stride_bytes,
                kv_h,
                head_dim,
                row_bytes,
                lay,
                n_kv,
                filled,
            );
        }
        return;
    }
    #[allow(unreachable_code)]
    ggml_kqv_weighted_sum_q8_0_scalar(
        out_head,
        weights,
        values_q8,
        layer_base_bytes,
        stride_bytes,
        kv_h,
        head_dim,
        row_bytes,
        lay,
        n_kv,
        filled,
    );
}

#[allow(clippy::too_many_arguments)]
fn ggml_kqv_weighted_sum_q8_0_scalar(
    out_head: &mut [f32],
    weights: &[f32],
    values_q8: &[u8],
    layer_base_bytes: usize,
    stride_bytes: usize,
    kv_h: usize,
    head_dim: usize,
    row_bytes: usize,
    lay: usize,
    n_kv: usize,
    filled: usize,
) {
    let n_blocks = head_dim / 32;
    let mut lanes = [[0.0f32; 16]; PV_POS_OUTER_MAX_HEAD_DIM];
    for (t, &w) in weights.iter().enumerate() {
        let row = kv_off(
            layer_base_bytes,
            t,
            stride_bytes,
            kv_h,
            row_bytes,
            lay,
            n_kv,
            filled,
        );
        let idx = t & 15;
        for b in 0..n_blocks {
            let blk = &values_q8[row + b * 34..row + (b + 1) * 34];
            let d = f16_to_f32(u16::from_le_bytes([blk[0], blk[1]]));
            let wd = w * d;
            let qs = &blk[2..34];
            let base = b * 32;
            for j in 0..32 {
                lanes[base + j][idx] =
                    crate::quant::fma_f32((qs[j] as i8) as f32, wd, lanes[base + j][idx]);
            }
        }
    }
    for (i, out_slot) in out_head.iter_mut().enumerate().take(head_dim) {
        *out_slot = reduce16_lanes(&lanes[i]);
    }
}

#[allow(clippy::too_many_arguments)]
fn ggml_kqv_weighted_sum_q8_0_scalar_large(
    out_head: &mut [f32],
    weights: &[f32],
    values_q8: &[u8],
    layer_base_bytes: usize,
    stride_bytes: usize,
    kv_h: usize,
    head_dim: usize,
    row_bytes: usize,
    lay: usize,
    n_kv: usize,
    filled: usize,
) {
    let n_blocks = head_dim / 32;
    for b in 0..n_blocks {
        let mut lanes = [[0.0f32; 16]; 32];
        for (t, &w) in weights.iter().enumerate() {
            let row = kv_off(
                layer_base_bytes,
                t,
                stride_bytes,
                kv_h,
                row_bytes,
                lay,
                n_kv,
                filled,
            );
            let blk = &values_q8[row + b * 34..row + (b + 1) * 34];
            let d = f16_to_f32(u16::from_le_bytes([blk[0], blk[1]]));
            let wd = w * d;
            let qs = &blk[2..34];
            let idx = t & 15;
            for j in 0..32 {
                lanes[j][idx] = crate::quant::fma_f32((qs[j] as i8) as f32, wd, lanes[j][idx]);
            }
        }
        let base = b * 32;
        for j in 0..32 {
            out_head[base + j] = reduce16_lanes(&lanes[j]);
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
#[allow(clippy::too_many_arguments)]
unsafe fn ggml_kqv_weighted_sum_q8_0_avx2(
    out_head: &mut [f32],
    weights: &[f32],
    values_q8: &[u8],
    layer_base_bytes: usize,
    stride_bytes: usize,
    kv_h: usize,
    head_dim: usize,
    row_bytes: usize,
    lay: usize,
    n_kv: usize,
    filled: usize,
) {
    use core::arch::x86_64::*;
    let n_blocks = head_dim / 32;
    let chunks = head_dim / 8;
    let vp = values_q8.as_ptr();
    let mut lanes = [[_mm256_setzero_ps(); 16]; PV_POS_OUTER_MAX_HEAD_DIM / 8];
    for (t, &w) in weights.iter().enumerate() {
        let row = kv_off(
            layer_base_bytes,
            t,
            stride_bytes,
            kv_h,
            row_bytes,
            lay,
            n_kv,
            filled,
        );
        let idx = t & 15;
        let row_ptr = unsafe { vp.add(row) };
        for b in 0..n_blocks {
            let blk = unsafe { row_ptr.add(b * 34) };
            let d = f16_to_f32(u16::from_le_bytes(unsafe { [*blk, *blk.add(1)] }));
            let wdv = _mm256_set1_ps(w * d);
            let qs = unsafe { blk.add(2) };
            let c_base = b * 4;
            for g in 0..4 {
                let vq8 = unsafe { _mm_loadl_epi64(qs.add(g * 8).cast::<__m128i>()) };
                let v = _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(vq8));
                lanes[c_base + g][idx] = _mm256_fmadd_ps(v, wdv, lanes[c_base + g][idx]);
            }
        }
    }
    for (c, lane_c) in lanes.iter().enumerate().take(chunks) {
        let l = lane_c;
        let y0 = _mm256_add_ps(l[0], l[8]);
        let y1 = _mm256_add_ps(l[1], l[9]);
        let y2 = _mm256_add_ps(l[2], l[10]);
        let y3 = _mm256_add_ps(l[3], l[11]);
        let y4 = _mm256_add_ps(l[4], l[12]);
        let y5 = _mm256_add_ps(l[5], l[13]);
        let y6 = _mm256_add_ps(l[6], l[14]);
        let y7 = _mm256_add_ps(l[7], l[15]);
        let x0 = _mm256_add_ps(y0, y4);
        let x1 = _mm256_add_ps(y1, y5);
        let x2 = _mm256_add_ps(y2, y6);
        let x3 = _mm256_add_ps(y3, y7);
        let p0 = _mm256_add_ps(x0, x2);
        let p1 = _mm256_add_ps(x1, x3);
        let res = _mm256_add_ps(p0, p1);
        unsafe { _mm256_storeu_ps(out_head.as_mut_ptr().add(c * 8), res) };
    }
}

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[target_feature(enable = "neon")]
#[allow(clippy::too_many_arguments)]
unsafe fn ggml_kqv_weighted_sum_q8_0_neon(
    out_head: &mut [f32],
    weights: &[f32],
    values_q8: &[u8],
    layer_base_bytes: usize,
    stride_bytes: usize,
    kv_h: usize,
    head_dim: usize,
    row_bytes: usize,
    lay: usize,
    n_kv: usize,
    filled: usize,
) {
    use core::arch::aarch64::*;
    let n_blocks = head_dim / 32;
    let chunks = head_dim / 4;
    let vp = values_q8.as_ptr();
    let mut lanes = [[vdupq_n_f32(0.0); 16]; PV_POS_OUTER_MAX_HEAD_DIM / 4];
    for (t, &w) in weights.iter().enumerate() {
        let row = kv_off(
            layer_base_bytes,
            t,
            stride_bytes,
            kv_h,
            row_bytes,
            lay,
            n_kv,
            filled,
        );
        let idx = t & 15;
        let row_ptr = unsafe { vp.add(row) };
        for b in 0..n_blocks {
            let blk = unsafe { row_ptr.add(b * 34) };
            let d = f16_to_f32(u16::from_le_bytes(unsafe { [*blk, *blk.add(1)] }));
            let wdv = vdupq_n_f32(w * d);
            let qs = unsafe { blk.add(2).cast::<i8>() };
            let c_base = b * 8;
            for half in 0..2 {
                let v16 = unsafe { vld1q_s8(qs.add(half * 16)) };
                let i16_0 = vmovl_s8(vget_low_s8(v16));
                let i16_1 = vmovl_high_s8(v16);
                let f0 = vcvtq_f32_s32(vmovl_s16(vget_low_s16(i16_0)));
                let f1 = vcvtq_f32_s32(vmovl_high_s16(i16_0));
                let f2 = vcvtq_f32_s32(vmovl_s16(vget_low_s16(i16_1)));
                let f3 = vcvtq_f32_s32(vmovl_high_s16(i16_1));
                let c0 = c_base + half * 4;
                lanes[c0][idx] = vfmaq_f32(lanes[c0][idx], f0, wdv);
                lanes[c0 + 1][idx] = vfmaq_f32(lanes[c0 + 1][idx], f1, wdv);
                lanes[c0 + 2][idx] = vfmaq_f32(lanes[c0 + 2][idx], f2, wdv);
                lanes[c0 + 3][idx] = vfmaq_f32(lanes[c0 + 3][idx], f3, wdv);
            }
        }
    }
    for (c, lane_c) in lanes.iter().enumerate().take(chunks) {
        let l = lane_c;
        let y0 = vaddq_f32(l[0], l[8]);
        let y1 = vaddq_f32(l[1], l[9]);
        let y2 = vaddq_f32(l[2], l[10]);
        let y3 = vaddq_f32(l[3], l[11]);
        let y4 = vaddq_f32(l[4], l[12]);
        let y5 = vaddq_f32(l[5], l[13]);
        let y6 = vaddq_f32(l[6], l[14]);
        let y7 = vaddq_f32(l[7], l[15]);
        let x0 = vaddq_f32(y0, y4);
        let x1 = vaddq_f32(y1, y5);
        let x2 = vaddq_f32(y2, y6);
        let x3 = vaddq_f32(y3, y7);
        let p0 = vaddq_f32(x0, x2);
        let p1 = vaddq_f32(x1, x3);
        let res = vaddq_f32(p0, p1);
        unsafe { vst1q_f32(out_head.as_mut_ptr().add(c * 4), res) };
    }
}

/// Quantize an `f32` row (length a multiple of 32) into asymmetric 4-bit `Q4_1`-style blocks
/// (20 bytes per 32 values: 2-byte f16 scale `d`, 2-byte f16 minimum `m`, and 16 packed bytes
/// where byte `j` holds `q[j]` in the low nibble and `q[j + 16]` in the high nibble).
fn quantize_row_q4_1(x: &[f32], out: &mut [u8]) {
    debug_assert!(x.len().is_multiple_of(32));
    let n_blocks = x.len() / 32;
    debug_assert!(out.len() >= n_blocks * 20);
    for b in 0..n_blocks {
        let xb = &x[b * 32..(b + 1) * 32];
        let mut min = xb[0];
        let mut max = xb[0];
        for &v in &xb[1..] {
            if v < min {
                min = v;
            }
            if v > max {
                max = v;
            }
        }
        let d = (max - min) / 15.0;
        let d_f16 = crate::math::f32_to_f16(d);
        let m_f16 = crate::math::f32_to_f16(min);
        let d_rt = f16_to_f32(d_f16);
        let m_rt = f16_to_f32(m_f16);
        let inv_d = if d_rt != 0.0 { 1.0 / d_rt } else { 0.0 };

        let ob = &mut out[b * 20..(b + 1) * 20];
        ob[0..2].copy_from_slice(&d_f16.to_le_bytes());
        ob[2..4].copy_from_slice(&m_f16.to_le_bytes());
        let qs = &mut ob[4..20];
        for j in 0..16 {
            let s0 = (xb[j] - m_rt) * inv_d;
            let q0 = ((if s0 > 0.0 { s0.min(15.0) } else { 0.0 }) + 0.5) as u8;
            let s1 = (xb[j + 16] - m_rt) * inv_d;
            let q1 = ((if s1 > 0.0 { s1.min(15.0) } else { 0.0 }) + 0.5) as u8;
            qs[j] = (q0 & 0x0F) | ((q1 & 0x0F) << 4);
        }
    }
}

/// Dequantize a `Q4_1`-style row (20 bytes per 32 values) back into `f32`.
#[cfg(test)]
fn dequantize_row_q4_1(src: &[u8], out: &mut [f32]) {
    debug_assert!(out.len().is_multiple_of(32));
    let n_blocks = out.len() / 32;
    debug_assert!(src.len() >= n_blocks * 20);
    for b in 0..n_blocks {
        let blk = &src[b * 20..(b + 1) * 20];
        let d = f16_to_f32(u16::from_le_bytes([blk[0], blk[1]]));
        let m = f16_to_f32(u16::from_le_bytes([blk[2], blk[3]]));
        let qs = &blk[4..20];
        let base = b * 32;
        for j in 0..16 {
            let byte = qs[j];
            out[base + j] = (byte & 0x0F) as f32 * d + m;
            out[base + j + 16] = (byte >> 4) as f32 * d + m;
        }
    }
}

/// Position-outer weighted sum over `Q4_1`-style cached value rows.
///
/// Accumulates `sum_t (w_t * d_{t,b}) * q_{t,b,j}` per element across 16 lanes and
/// `sum_t w_t * m_{t,b}` once per 32-element block, then reduces and adds the block offset.
/// Reads directly from packed 4-bit blocks with no heap allocation or whole-cache dequantization.
/// Scalar, AVX2+FMA, and NEON are bit-identical.
#[allow(clippy::too_many_arguments)]
fn ggml_kqv_weighted_sum_q4_1(
    out_head: &mut [f32],
    weights: &[f32],
    values_q4: &[u8],
    layer_base_bytes: usize,
    stride_bytes: usize,
    kv_h: usize,
    head_dim: usize,
    row_bytes: usize,
    lay: usize,
    n_kv: usize,
    filled: usize,
) {
    if head_dim > PV_POS_OUTER_MAX_HEAD_DIM {
        ggml_kqv_weighted_sum_q4_1_scalar_large(
            out_head,
            weights,
            values_q4,
            layer_base_bytes,
            stride_bytes,
            kv_h,
            head_dim,
            row_bytes,
            lay,
            n_kv,
            filled,
        );
        return;
    }
    #[cfg(target_arch = "x86_64")]
    if crate::quant::x86_avx2_fma_supported() {
        // SAFETY: x86_avx2_fma_supported() verified CPUID AVX2 + FMA + OSXSAVE/XCR0.
        unsafe {
            ggml_kqv_weighted_sum_q4_1_avx2(
                out_head,
                weights,
                values_q4,
                layer_base_bytes,
                stride_bytes,
                kv_h,
                head_dim,
                row_bytes,
                lay,
                n_kv,
                filled,
            );
        }
        return;
    }
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    {
        // SAFETY: NEON is statically enabled by target_feature = "neon".
        unsafe {
            ggml_kqv_weighted_sum_q4_1_neon(
                out_head,
                weights,
                values_q4,
                layer_base_bytes,
                stride_bytes,
                kv_h,
                head_dim,
                row_bytes,
                lay,
                n_kv,
                filled,
            );
        }
        return;
    }
    #[allow(unreachable_code)]
    ggml_kqv_weighted_sum_q4_1_scalar(
        out_head,
        weights,
        values_q4,
        layer_base_bytes,
        stride_bytes,
        kv_h,
        head_dim,
        row_bytes,
        lay,
        n_kv,
        filled,
    );
}

#[allow(clippy::too_many_arguments)]
fn ggml_kqv_weighted_sum_q4_1_scalar(
    out_head: &mut [f32],
    weights: &[f32],
    values_q4: &[u8],
    layer_base_bytes: usize,
    stride_bytes: usize,
    kv_h: usize,
    head_dim: usize,
    row_bytes: usize,
    lay: usize,
    n_kv: usize,
    filled: usize,
) {
    let n_blocks = head_dim / 32;
    let mut lanes = [[0.0f32; 16]; PV_POS_OUTER_MAX_HEAD_DIM];
    let mut m_lanes = [[0.0f32; 16]; PV_POS_OUTER_MAX_HEAD_DIM / 32];
    for (t, &w) in weights.iter().enumerate() {
        let row = kv_off(
            layer_base_bytes,
            t,
            stride_bytes,
            kv_h,
            row_bytes,
            lay,
            n_kv,
            filled,
        );
        let idx = t & 15;
        for (b, m_lane) in m_lanes.iter_mut().enumerate().take(n_blocks) {
            let blk = &values_q4[row + b * 20..row + (b + 1) * 20];
            let d = f16_to_f32(u16::from_le_bytes([blk[0], blk[1]]));
            let m = f16_to_f32(u16::from_le_bytes([blk[2], blk[3]]));
            let wd = w * d;
            m_lane[idx] = crate::quant::fma_f32(w, m, m_lane[idx]);
            let qs = &blk[4..20];
            let base = b * 32;
            for j in 0..16 {
                let byte = qs[j];
                lanes[base + j][idx] =
                    crate::quant::fma_f32((byte & 0x0F) as f32, wd, lanes[base + j][idx]);
                lanes[base + j + 16][idx] =
                    crate::quant::fma_f32((byte >> 4) as f32, wd, lanes[base + j + 16][idx]);
            }
        }
    }
    for (b, m_lane) in m_lanes.iter().enumerate().take(n_blocks) {
        let m_sum = reduce16_lanes(m_lane);
        let base = b * 32;
        for j in 0..32 {
            out_head[base + j] = reduce16_lanes(&lanes[base + j]) + m_sum;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn ggml_kqv_weighted_sum_q4_1_scalar_large(
    out_head: &mut [f32],
    weights: &[f32],
    values_q4: &[u8],
    layer_base_bytes: usize,
    stride_bytes: usize,
    kv_h: usize,
    head_dim: usize,
    row_bytes: usize,
    lay: usize,
    n_kv: usize,
    filled: usize,
) {
    let n_blocks = head_dim / 32;
    for b in 0..n_blocks {
        let mut lanes = [[0.0f32; 16]; 32];
        let mut m_lanes = [0.0f32; 16];
        for (t, &w) in weights.iter().enumerate() {
            let row = kv_off(
                layer_base_bytes,
                t,
                stride_bytes,
                kv_h,
                row_bytes,
                lay,
                n_kv,
                filled,
            );
            let blk = &values_q4[row + b * 20..row + (b + 1) * 20];
            let d = f16_to_f32(u16::from_le_bytes([blk[0], blk[1]]));
            let m = f16_to_f32(u16::from_le_bytes([blk[2], blk[3]]));
            let wd = w * d;
            let idx = t & 15;
            m_lanes[idx] = crate::quant::fma_f32(w, m, m_lanes[idx]);
            let qs = &blk[4..20];
            for j in 0..16 {
                let byte = qs[j];
                lanes[j][idx] = crate::quant::fma_f32((byte & 0x0F) as f32, wd, lanes[j][idx]);
                lanes[j + 16][idx] =
                    crate::quant::fma_f32((byte >> 4) as f32, wd, lanes[j + 16][idx]);
            }
        }
        let m_sum = reduce16_lanes(&m_lanes);
        let base = b * 32;
        for j in 0..32 {
            out_head[base + j] = reduce16_lanes(&lanes[j]) + m_sum;
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
#[allow(clippy::too_many_arguments)]
unsafe fn ggml_kqv_weighted_sum_q4_1_avx2(
    out_head: &mut [f32],
    weights: &[f32],
    values_q4: &[u8],
    layer_base_bytes: usize,
    stride_bytes: usize,
    kv_h: usize,
    head_dim: usize,
    row_bytes: usize,
    lay: usize,
    n_kv: usize,
    filled: usize,
) {
    use core::arch::x86_64::*;
    let n_blocks = head_dim / 32;
    let vp = values_q4.as_ptr();
    let mask = _mm_set1_epi8(0x0F);
    let mut lanes = [[_mm256_setzero_ps(); 16]; PV_POS_OUTER_MAX_HEAD_DIM / 8];
    let mut m_lanes = [[0.0f32; 16]; PV_POS_OUTER_MAX_HEAD_DIM / 32];
    for (t, &w) in weights.iter().enumerate() {
        let row = kv_off(
            layer_base_bytes,
            t,
            stride_bytes,
            kv_h,
            row_bytes,
            lay,
            n_kv,
            filled,
        );
        let idx = t & 15;
        let row_ptr = unsafe { vp.add(row) };
        for (b, m_lane) in m_lanes.iter_mut().enumerate().take(n_blocks) {
            let blk = unsafe { row_ptr.add(b * 20) };
            let d = f16_to_f32(u16::from_le_bytes(unsafe { [*blk, *blk.add(1)] }));
            let m = f16_to_f32(u16::from_le_bytes(unsafe { [*blk.add(2), *blk.add(3)] }));
            let wdv = _mm256_set1_ps(w * d);
            m_lane[idx] = crate::quant::fma_f32(w, m, m_lane[idx]);
            let raw = unsafe { _mm_loadu_si128(blk.add(4).cast::<__m128i>()) };
            let lo16 = _mm_and_si128(raw, mask);
            let hi16 = _mm_and_si128(_mm_srli_epi16(raw, 4), mask);
            let c_base = b * 4;
            let v0 = _mm256_cvtepi32_ps(_mm256_cvtepu8_epi32(lo16));
            let v1 = _mm256_cvtepi32_ps(_mm256_cvtepu8_epi32(_mm_srli_si128::<8>(lo16)));
            let v2 = _mm256_cvtepi32_ps(_mm256_cvtepu8_epi32(hi16));
            let v3 = _mm256_cvtepi32_ps(_mm256_cvtepu8_epi32(_mm_srli_si128::<8>(hi16)));
            lanes[c_base][idx] = _mm256_fmadd_ps(v0, wdv, lanes[c_base][idx]);
            lanes[c_base + 1][idx] = _mm256_fmadd_ps(v1, wdv, lanes[c_base + 1][idx]);
            lanes[c_base + 2][idx] = _mm256_fmadd_ps(v2, wdv, lanes[c_base + 2][idx]);
            lanes[c_base + 3][idx] = _mm256_fmadd_ps(v3, wdv, lanes[c_base + 3][idx]);
        }
    }
    for (b, m_lane) in m_lanes.iter().enumerate().take(n_blocks) {
        let m_vec = _mm256_set1_ps(reduce16_lanes(m_lane));
        let c_base = b * 4;
        for g in 0..4 {
            let l = &lanes[c_base + g];
            let y0 = _mm256_add_ps(l[0], l[8]);
            let y1 = _mm256_add_ps(l[1], l[9]);
            let y2 = _mm256_add_ps(l[2], l[10]);
            let y3 = _mm256_add_ps(l[3], l[11]);
            let y4 = _mm256_add_ps(l[4], l[12]);
            let y5 = _mm256_add_ps(l[5], l[13]);
            let y6 = _mm256_add_ps(l[6], l[14]);
            let y7 = _mm256_add_ps(l[7], l[15]);
            let x0 = _mm256_add_ps(y0, y4);
            let x1 = _mm256_add_ps(y1, y5);
            let x2 = _mm256_add_ps(y2, y6);
            let x3 = _mm256_add_ps(y3, y7);
            let p0 = _mm256_add_ps(x0, x2);
            let p1 = _mm256_add_ps(x1, x3);
            let res = _mm256_add_ps(_mm256_add_ps(p0, p1), m_vec);
            unsafe { _mm256_storeu_ps(out_head.as_mut_ptr().add((c_base + g) * 8), res) };
        }
    }
}

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[target_feature(enable = "neon")]
#[allow(clippy::too_many_arguments)]
unsafe fn ggml_kqv_weighted_sum_q4_1_neon(
    out_head: &mut [f32],
    weights: &[f32],
    values_q4: &[u8],
    layer_base_bytes: usize,
    stride_bytes: usize,
    kv_h: usize,
    head_dim: usize,
    row_bytes: usize,
    lay: usize,
    n_kv: usize,
    filled: usize,
) {
    use core::arch::aarch64::*;
    let n_blocks = head_dim / 32;
    let vp = values_q4.as_ptr();
    let mask = vdupq_n_u8(0x0F);
    let mut lanes = [[vdupq_n_f32(0.0); 16]; PV_POS_OUTER_MAX_HEAD_DIM / 4];
    let mut m_lanes = [[0.0f32; 16]; PV_POS_OUTER_MAX_HEAD_DIM / 32];
    for (t, &w) in weights.iter().enumerate() {
        let row = kv_off(
            layer_base_bytes,
            t,
            stride_bytes,
            kv_h,
            row_bytes,
            lay,
            n_kv,
            filled,
        );
        let idx = t & 15;
        let row_ptr = unsafe { vp.add(row) };
        for (b, m_lane) in m_lanes.iter_mut().enumerate().take(n_blocks) {
            let blk = unsafe { row_ptr.add(b * 20) };
            let d = f16_to_f32(u16::from_le_bytes(unsafe { [*blk, *blk.add(1)] }));
            let m = f16_to_f32(u16::from_le_bytes(unsafe { [*blk.add(2), *blk.add(3)] }));
            let wdv = vdupq_n_f32(w * d);
            m_lane[idx] = crate::quant::fma_f32(w, m, m_lane[idx]);
            let raw = unsafe { vld1q_u8(blk.add(4)) };
            let lo16 = vandq_u8(raw, mask);
            let hi16 = vshrq_n_u8(raw, 4);
            let c_base = b * 8;
            for (half, v16) in [lo16, hi16].into_iter().enumerate() {
                let u16_0 = vmovl_u8(vget_low_u8(v16));
                let u16_1 = vmovl_high_u8(v16);
                let f0 = vcvtq_f32_u32(vmovl_u16(vget_low_u16(u16_0)));
                let f1 = vcvtq_f32_u32(vmovl_high_u16(u16_0));
                let f2 = vcvtq_f32_u32(vmovl_u16(vget_low_u16(u16_1)));
                let f3 = vcvtq_f32_u32(vmovl_high_u16(u16_1));
                let c0 = c_base + half * 4;
                lanes[c0][idx] = vfmaq_f32(lanes[c0][idx], f0, wdv);
                lanes[c0 + 1][idx] = vfmaq_f32(lanes[c0 + 1][idx], f1, wdv);
                lanes[c0 + 2][idx] = vfmaq_f32(lanes[c0 + 2][idx], f2, wdv);
                lanes[c0 + 3][idx] = vfmaq_f32(lanes[c0 + 3][idx], f3, wdv);
            }
        }
    }
    for (b, m_lane) in m_lanes.iter().enumerate().take(n_blocks) {
        let m_vec = vdupq_n_f32(reduce16_lanes(m_lane));
        let c_base = b * 8;
        for g in 0..8 {
            let l = &lanes[c_base + g];
            let y0 = vaddq_f32(l[0], l[8]);
            let y1 = vaddq_f32(l[1], l[9]);
            let y2 = vaddq_f32(l[2], l[10]);
            let y3 = vaddq_f32(l[3], l[11]);
            let y4 = vaddq_f32(l[4], l[12]);
            let y5 = vaddq_f32(l[5], l[13]);
            let y6 = vaddq_f32(l[6], l[14]);
            let y7 = vaddq_f32(l[7], l[15]);
            let x0 = vaddq_f32(y0, y4);
            let x1 = vaddq_f32(y1, y5);
            let x2 = vaddq_f32(y2, y6);
            let x3 = vaddq_f32(y3, y7);
            let p0 = vaddq_f32(x0, x2);
            let p1 = vaddq_f32(x1, x3);
            let res = vaddq_f32(vaddq_f32(p0, p1), m_vec);
            unsafe { vst1q_f32(out_head.as_mut_ptr().add((c_base + g) * 4), res) };
        }
    }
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

    #[test]
    fn apply_rope_ext_neox_and_freq_factors_match_formula() {
        // 1 head, head_dim = 8, rope_dim = 8, pos = 3, freq_base = 10000.0
        let mut v_neox = vec![1.0f32, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0];
        let orig = v_neox.clone();
        let factors = [1.0f32, 2.0, 4.0, 8.0];
        apply_rope_ext(
            &mut v_neox,
            1,
            8,
            8,
            3,
            10_000.0,
            RopeType::Neox,
            Some(&factors),
        );
        let theta_scale = pow_f64(10_000.0, f64::from(-2.0f32 / 8.0f32)) as f32;
        let mut theta = 3.0f32;
        for i in 0..4 {
            let (s, c) = crate::math::glibc_sincosf(theta / factors[i]);
            theta *= theta_scale;
            let exp0 = orig[i] * c - orig[i + 4] * s;
            let exp1 = orig[i] * s + orig[i + 4] * c;
            assert!((v_neox[i] - exp0).abs() < 1e-5, "neox lo[{i}]");
            assert!((v_neox[i + 4] - exp1).abs() < 1e-5, "neox hi[{i}]");
        }

        // Norm-style with freq_factors = [1, 1, 1, 1] must be bit-identical to apply_rope.
        let mut a = orig.clone();
        let mut b = orig;
        let ones = [1.0f32; 4];
        apply_rope(&mut a, 1, 8, 8, 5, 500_000.0);
        apply_rope_ext(&mut b, 1, 8, 8, 5, 500_000.0, RopeType::Norm, Some(&ones));
        assert_eq!(a, b);
    }

    #[test]
    fn rmsnorm_heads_in_place_matches_per_head_rmsnorm() {
        let mut v = vec![1.0f32, -2.0, 3.0, 0.5, -1.5, 2.5, -0.25, 4.0];
        let w = [0.5f32, 1.5, -1.0, 2.0];
        let mut ref0 = [0.0f32; 4];
        let mut ref1 = [0.0f32; 4];
        rmsnorm(&mut ref0, &v[0..4], &w, 1e-6);
        rmsnorm(&mut ref1, &v[4..8], &w, 1e-6);
        rmsnorm_heads_in_place(&mut v, 2, 4, &w, 1e-6);
        assert_eq!(&v[0..4], &ref0);
        assert_eq!(&v[4..8], &ref1);
    }

    #[test]
    fn tiled_f16_qk_dot_4q_bit_exact_with_1q() {
        for &head_dim in &[8usize, 16, 32, 64, 72, 80, 96, 128, 133] {
            let mut q0 = vec![0.0f32; head_dim];
            let mut q1 = vec![0.0f32; head_dim];
            let mut q2 = vec![0.0f32; head_dim];
            let mut q3 = vec![0.0f32; head_dim];
            let mut k_f16 = vec![0u16; head_dim];
            for i in 0..head_dim {
                q0[i] = ((i as f32) * 0.13 - 2.3).sin();
                q1[i] = ((i as f32) * 0.27 + 0.7).cos();
                q2[i] = ((i as f32) * 0.41 - 1.1).sin() * 0.5;
                q3[i] = ((i as f32) * 0.59 + 3.2).cos() * 1.3;
                k_f16[i] = f32_to_f16(((i as f32) * 0.19 - 0.9).sin() * 1.7);
            }
            let got = ggml_vec_dot_f32_f16_4q(&q0, &q1, &q2, &q3, &k_f16);
            let exp = [
                ggml_vec_dot_f32_f16(&q0, &k_f16),
                ggml_vec_dot_f32_f16(&q1, &k_f16),
                ggml_vec_dot_f32_f16(&q2, &k_f16),
                ggml_vec_dot_f32_f16(&q3, &k_f16),
            ];
            for r in 0..4 {
                assert_eq!(
                    got[r].to_bits(),
                    exp[r].to_bits(),
                    "qk 4q mismatch for head_dim={head_dim} r={r}: got={} exp={}",
                    got[r],
                    exp[r]
                );
            }
        }
    }

    #[test]
    fn tiled_f16_pv_sum_4q_bit_exact_with_1q() {
        for &head_dim in &[8usize, 13, 32, 64, 72, 128] {
            let n_kv_heads = 2;
            let kv_dim = n_kv_heads * head_dim;
            let kv_h = 1;
            let layer_base = kv_dim;
            for &shared_len in &[1usize, 4, 15, 16, 17, 33, 64] {
                let total_t = shared_len + 3;
                let mut vals = vec![0u16; layer_base + total_t * kv_dim];
                for (idx, slot) in vals.iter_mut().enumerate() {
                    *slot = f32_to_f16(((idx as f32) * 0.07 - 0.5).sin() * 1.2);
                }
                let make_w = |len: usize, seed: f32| -> Vec<f32> {
                    let mut w: Vec<f32> = (0..len)
                        .map(|t| (((t as f32) * 0.31 + seed).cos() + 1.2) * 0.1)
                        .collect();
                    softmax_in_place(&mut w);
                    w
                };
                let w0 = make_w(shared_len, 0.1);
                let w1 = make_w(shared_len + 1, 0.7);
                let w2 = make_w(shared_len + 2, 1.3);
                let w3 = make_w(shared_len + 3, 2.1);

                let mut g0 = vec![0.0f32; head_dim];
                let mut g1 = vec![0.0f32; head_dim];
                let mut g2 = vec![0.0f32; head_dim];
                let mut g3 = vec![0.0f32; head_dim];
                ggml_kqv_weighted_sum_f16_4q(
                    &mut g0, &mut g1, &mut g2, &mut g3, &w0, &w1, &w2, &w3, &vals, layer_base,
                    kv_dim, kv_h, head_dim, 0, 0, 0,
                );

                let mut e0 = vec![0.0f32; head_dim];
                let mut e1 = vec![0.0f32; head_dim];
                let mut e2 = vec![0.0f32; head_dim];
                let mut e3 = vec![0.0f32; head_dim];
                ggml_kqv_weighted_sum_f16(
                    &mut e0, &w0, &vals, layer_base, kv_dim, kv_h, head_dim, 0, 0, 0,
                );
                ggml_kqv_weighted_sum_f16(
                    &mut e1, &w1, &vals, layer_base, kv_dim, kv_h, head_dim, 0, 0, 0,
                );
                ggml_kqv_weighted_sum_f16(
                    &mut e2, &w2, &vals, layer_base, kv_dim, kv_h, head_dim, 0, 0, 0,
                );
                ggml_kqv_weighted_sum_f16(
                    &mut e3, &w3, &vals, layer_base, kv_dim, kv_h, head_dim, 0, 0, 0,
                );

                for (r, (g, e)) in [(&g0, &e0), (&g1, &e1), (&g2, &e2), (&g3, &e3)]
                    .into_iter()
                    .enumerate()
                {
                    for d in 0..head_dim {
                        assert_eq!(
                            g[d].to_bits(),
                            e[d].to_bits(),
                            "pv 4q mismatch head_dim={head_dim} shared_len={shared_len} r={r} d={d}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn tiled_f32_qk_dot_4q_bit_exact_with_1q() {
        for &head_dim in &[1usize, 7, 8, 15, 16, 63, 64, 65, 72, 128, 133, 300, 1023] {
            let mut q0 = vec![0.0f32; head_dim];
            let mut q1 = vec![0.0f32; head_dim];
            let mut q2 = vec![0.0f32; head_dim];
            let mut q3 = vec![0.0f32; head_dim];
            let mut k = vec![0.0f32; head_dim];
            for i in 0..head_dim {
                q0[i] = ((i as f32) * 0.13 - 2.3).sin();
                q1[i] = ((i as f32) * 0.27 + 0.7).cos();
                q2[i] = ((i as f32) * 0.41 - 1.1).sin() * 0.5;
                q3[i] = ((i as f32) * 0.59 + 3.2).cos() * 1.3;
                k[i] = ((i as f32) * 0.19 - 0.9).sin() * 1.7;
            }
            let exp = [
                ggml_vec_dot_f32(&q0, &k),
                ggml_vec_dot_f32(&q1, &k),
                ggml_vec_dot_f32(&q2, &k),
                ggml_vec_dot_f32(&q3, &k),
            ];
            let got = ggml_vec_dot_f32_4q(&q0, &q1, &q2, &q3, &k);
            let got_scalar = ggml_vec_dot_f32_4q_scalar(&q0, &q1, &q2, &q3, &k);
            for r in 0..4 {
                assert_eq!(
                    got[r].to_bits(),
                    exp[r].to_bits(),
                    "qk f32 4q mismatch for head_dim={head_dim} r={r}: got={} exp={}",
                    got[r],
                    exp[r]
                );
                assert_eq!(
                    got_scalar[r].to_bits(),
                    exp[r].to_bits(),
                    "qk f32 4q scalar mismatch for head_dim={head_dim} r={r}"
                );
            }
        }
    }

    #[test]
    fn position_outer_pv_sum_bit_exact_with_chunk_outer_loop() {
        // Single-query V weighted sums: the position-outer kernels (each V row
        // loaded once) must be bit-identical to the previous chunk-outer loops,
        // for f32 and f16 storage, several head dims (including non-multiples of
        // the SIMD width and one above the stack limit), position counts around
        // multiples of 16, and both position-major and head-major strides.
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 40) as f32 / 16_777_216.0 * 2.0 - 1.0
        };
        for &head_dim in &[1usize, 4, 6, 8, 12, 32, 64, 80, 128, 256, 264] {
            for &n_kv_heads in &[1usize, 3] {
                let kv_dim = n_kv_heads * head_dim;
                for &n in &[0usize, 1, 5, 15, 16, 17, 31, 33, 64, 100, 513] {
                    for &stride in &[kv_dim, head_dim] {
                        let kv_h = n_kv_heads - 1;
                        let layer_base = 3usize;
                        let len = layer_base + (n + 1) * stride + kv_dim + head_dim;
                        let vals: Vec<f32> = (0..len).map(|_| next()).collect();
                        let vals16: Vec<u16> = vals.iter().map(|&v| f32_to_f16(v)).collect();
                        let w: Vec<f32> = (0..n).map(|_| next()).collect();
                        let mut a = vec![0.0f32; head_dim];
                        let mut b = vec![0.0f32; head_dim];
                        ggml_kqv_weighted_sum(
                            &mut a, &w, &vals, layer_base, stride, kv_h, head_dim, 0, 0, 0,
                        );
                        ggml_kqv_weighted_sum_chunk_outer(
                            &mut b, &w, &vals, layer_base, stride, kv_h, head_dim, 0, 0, 0,
                        );
                        for d in 0..head_dim {
                            assert_eq!(
                                a[d].to_bits(),
                                b[d].to_bits(),
                                "f32 pv mismatch head_dim={head_dim} n={n} stride={stride} d={d}"
                            );
                        }
                        ggml_kqv_weighted_sum_f16(
                            &mut a, &w, &vals16, layer_base, stride, kv_h, head_dim, 0, 0, 0,
                        );
                        ggml_kqv_weighted_sum_f16_chunk_outer(
                            &mut b, &w, &vals16, layer_base, stride, kv_h, head_dim, 0, 0, 0,
                        );
                        for d in 0..head_dim {
                            assert_eq!(
                                a[d].to_bits(),
                                b[d].to_bits(),
                                "f16 pv mismatch head_dim={head_dim} n={n} stride={stride} d={d}"
                            );
                        }
                    }
                }
            }
        }
    }
    #[test]

    fn tiled_f32_pv_sum_4q_bit_exact_with_1q() {
        for &head_dim in &[4usize, 8, 13, 32, 64, 68, 72, 128] {
            let n_kv_heads = 2;
            let kv_dim = n_kv_heads * head_dim;
            let kv_h = 1;
            let layer_base = kv_dim;
            for &shared_len in &[1usize, 7, 8, 15, 16, 17, 63, 64, 65, 300, 1023] {
                let total_t = shared_len + 3;
                let mut vals = vec![0.0f32; layer_base + total_t * kv_dim];
                for (idx, slot) in vals.iter_mut().enumerate() {
                    *slot = ((idx as f32) * 0.07 - 0.5).sin() * 1.2;
                }
                let make_w = |len: usize, seed: f32| -> Vec<f32> {
                    let mut w: Vec<f32> = (0..len)
                        .map(|t| (((t as f32) * 0.31 + seed).cos() + 1.2) * 0.1)
                        .collect();
                    softmax_in_place(&mut w);
                    w
                };
                let w0 = make_w(shared_len, 0.1);
                let w1 = make_w(shared_len + 1, 0.7);
                let w2 = make_w(shared_len + 2, 1.3);
                let w3 = make_w(shared_len + 3, 2.1);

                let mut g0 = vec![0.0f32; head_dim];
                let mut g1 = vec![0.0f32; head_dim];
                let mut g2 = vec![0.0f32; head_dim];
                let mut g3 = vec![0.0f32; head_dim];
                ggml_kqv_weighted_sum_4q(
                    &mut g0, &mut g1, &mut g2, &mut g3, &w0, &w1, &w2, &w3, &vals, layer_base,
                    kv_dim, kv_h, head_dim, 0, 0, 0,
                );

                let mut e0 = vec![0.0f32; head_dim];
                let mut e1 = vec![0.0f32; head_dim];
                let mut e2 = vec![0.0f32; head_dim];
                let mut e3 = vec![0.0f32; head_dim];
                ggml_kqv_weighted_sum(
                    &mut e0, &w0, &vals, layer_base, kv_dim, kv_h, head_dim, 0, 0, 0,
                );
                ggml_kqv_weighted_sum(
                    &mut e1, &w1, &vals, layer_base, kv_dim, kv_h, head_dim, 0, 0, 0,
                );
                ggml_kqv_weighted_sum(
                    &mut e2, &w2, &vals, layer_base, kv_dim, kv_h, head_dim, 0, 0, 0,
                );
                ggml_kqv_weighted_sum(
                    &mut e3, &w3, &vals, layer_base, kv_dim, kv_h, head_dim, 0, 0, 0,
                );

                for (r, (g, e)) in [(&g0, &e0), (&g1, &e1), (&g2, &e2), (&g3, &e3)]
                    .into_iter()
                    .enumerate()
                {
                    for d in 0..head_dim {
                        assert_eq!(
                            g[d].to_bits(),
                            e[d].to_bits(),
                            "pv f32 4q mismatch head_dim={head_dim} shared_len={shared_len} r={r} d={d}"
                        );
                    }
                }

                let mut s0 = vec![0.0f32; head_dim];
                let mut s1 = vec![0.0f32; head_dim];
                let mut s2 = vec![0.0f32; head_dim];
                let mut s3 = vec![0.0f32; head_dim];
                ggml_kqv_weighted_sum_4q_scalar(
                    &mut s0, &mut s1, &mut s2, &mut s3, &w0, &w1, &w2, &w3, &vals, layer_base,
                    kv_dim, kv_h, head_dim, 0, 0, 0,
                );
                for (g, s) in [(&g0, &s0), (&g1, &s1), (&g2, &s2), (&g3, &s3)] {
                    for d in 0..head_dim {
                        assert_eq!(
                            g[d].to_bits(),
                            s[d].to_bits(),
                            "pv f32 4q scalar mismatch head_dim={head_dim} shared_len={shared_len} d={d}"
                        );
                    }
                }
            }
        }
    }

    /// Exhaustive check that the NEON `fcvtl` binary16 -> binary32 conversion used by the
    /// single-query and 4-query f16 attention kernels returns exactly the same bits as the
    /// software converter `math::f16_to_f32` for all 65536 binary16 patterns, including
    /// subnormals, signed zeros, infinities and every NaN payload (quiet and signalling).
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    #[test]
    fn neon_fcvtl_matches_software_f16_to_f32_for_all_65536_patterns() {
        let mut mismatches = 0usize;
        let mut first = None;
        for bits in 0u32..=0xFFFF {
            let h = bits as u16;
            let input = [h; 4];
            let mut out = [0.0f32; 4];
            // SAFETY: NEON is statically enabled; input has 4 u16 lanes and out 4 f32 lanes.
            unsafe {
                let v = load_f16x4_as_f32x4_neon(input.as_ptr());
                core::arch::aarch64::vst1q_f32(out.as_mut_ptr(), v);
            }
            let want = f16_to_f32(h).to_bits();
            for (lane, got) in out.iter().enumerate() {
                if got.to_bits() != want {
                    mismatches += 1;
                    if first.is_none() {
                        first = Some((h, lane, got.to_bits(), want));
                    }
                }
            }
        }
        assert_eq!(
            mismatches, 0,
            "fcvtl differs from f16_to_f32 (first: {first:x?})"
        );
    }
    #[test]
    fn decode_attention_serial_and_parallel_are_bit_identical_below_and_above_threshold() {
        struct ReverseRunner(core::sync::atomic::AtomicUsize);
        impl MatvecRunner for ReverseRunner {
            fn matvec(&self, _out: &mut [f32], _w: &WeightMatrix, _x: &[f32]) {
                unreachable!("decode attention does not call matvec");
            }
            fn parallel_for(&self, count: usize, f: &(dyn Fn(usize, usize) + Sync)) {
                self.0.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                for h in (0..count).rev() {
                    f(h, h + 1);
                }
            }
        }

        let bytes = include_bytes!("../../../models/tiny_lm.gguf");
        let model = LlamaModel::from_gguf_bytes(bytes).unwrap();
        let max_seq_len = 64;
        let n_heads = model.config.attention_head_count;
        let head_dim = model.config.head_dim();
        let kv_dim = model.config.kv_dim();
        let kv_mul = n_heads / model.config.attention_head_count_kv;
        let inv_sqrt_hd = 1.0 / sqrt_f32(head_dim as f32);
        let layer_base = max_seq_len * kv_dim; // second layer

        for dtype in [KvCacheDtype::F32, KvCacheDtype::F16] {
            let mut serial = model
                .new_session_with_kv_dtype(Some(max_seq_len), dtype)
                .unwrap();
            let mut parallel = model
                .new_session_with_kv_dtype(Some(max_seq_len), dtype)
                .unwrap();
            let runner = ReverseRunner(core::sync::atomic::AtomicUsize::new(0));
            for pos in 0..max_seq_len {
                let k: Vec<f32> = (0..kv_dim)
                    .map(|i| (((pos * 7 + i * 3) % 23) as f32 - 11.0) / 9.0)
                    .collect();
                let v: Vec<f32> = (0..kv_dim)
                    .map(|i| (((pos * 5 + i * 11) % 29) as f32 - 14.0) / 7.0)
                    .collect();
                for session in [&mut serial, &mut parallel] {
                    session
                        .kv_cache
                        .store_kv(layer_base, pos, kv_dim, head_dim, &k, &v);
                    for (i, q) in session.q.iter_mut().enumerate() {
                        *q = (((pos + i * 13) % 17) as f32 - 8.0) / 8.0;
                    }
                }
                serial.decode_attention(
                    pos,
                    layer_base,
                    n_heads,
                    head_dim,
                    kv_mul,
                    inv_sqrt_hd,
                    &runner,
                    false,
                );
                let before = runner.0.load(core::sync::atomic::Ordering::Relaxed);
                parallel.decode_attention(
                    pos,
                    layer_base,
                    n_heads,
                    head_dim,
                    kv_mul,
                    inv_sqrt_hd,
                    &runner,
                    true,
                );
                assert_eq!(
                    runner.0.load(core::sync::atomic::Ordering::Relaxed),
                    before + 1
                );
                for (a, b) in serial
                    .att
                    .iter()
                    .chain(serial.att_out.iter())
                    .zip(parallel.att.iter().chain(parallel.att_out.iter()))
                {
                    assert_eq!(a.to_bits(), b.to_bits(), "{dtype:?} context {}", pos + 1);
                }
                assert!(parallel.att_out.iter().any(|&x| x != 0.0));
            }
        }
    }

    #[test]
    fn q8_0_vec_dot_and_4q_match_scalar_bit_exact() {
        for &head_dim in &[32usize, 64, 128] {
            let row_bytes = (head_dim / 32) * 34;
            let k_f32: Vec<f32> = (0..head_dim)
                .map(|i| (((i as f32) * 0.19 - 0.9).sin()) * 2.3)
                .collect();
            let mut k_q8 = vec![0u8; row_bytes];
            crate::quant::quantize_row_q8_0(&k_f32, &mut k_q8, KernelBackend::auto());

            let qs: [Vec<f32>; 4] = core::array::from_fn(|q| {
                (0..head_dim)
                    .map(|i| (((i + q * 17) as f32 * 0.13 - 0.4).cos()) * 1.5)
                    .collect()
            });
            let d4 = ggml_vec_dot_f32_q8_0_4q(&qs[0], &qs[1], &qs[2], &qs[3], &k_q8);
            for (idx, q) in qs.iter().enumerate() {
                let s = ggml_vec_dot_f32_q8_0_scalar(q, &k_q8);
                let fast = ggml_vec_dot_f32_q8_0(q, &k_q8);
                assert_eq!(
                    fast.to_bits(),
                    s.to_bits(),
                    "head_dim={head_dim} q={idx}: fast ({fast}) != scalar ({s})"
                );
                assert_eq!(
                    d4[idx].to_bits(),
                    s.to_bits(),
                    "head_dim={head_dim} q={idx}: 4q ({}) != scalar ({s})",
                    d4[idx]
                );
            }
        }
    }

    #[test]
    fn q8_0_weighted_sum_matches_scalar_and_large_bit_exact_across_blocks() {
        let n_kv = 2usize;
        let max_seq_len = 140usize;
        for &head_dim in &[32usize, 64, 128] {
            let kv_dim = n_kv * head_dim;
            let row_bytes = (head_dim / 32) * 34;
            let stride_bytes = n_kv * row_bytes;
            let mut cache = KvCache::new_with_dtype(1, max_seq_len, kv_dim, KvCacheDtype::Q8_0);
            for pos in 0..130 {
                let k: Vec<f32> = (0..kv_dim)
                    .map(|i| (((pos * 7 + i * 3) as f32) * 0.11).sin() * 1.8)
                    .collect();
                let v: Vec<f32> = (0..kv_dim)
                    .map(|i| (((pos * 5 + i * 11) as f32) * 0.07).cos() * 1.4)
                    .collect();
                cache.store_kv(0, pos, kv_dim, head_dim, &k, &v);
                if matches!(pos + 1, 1 | 17 | 64 | 77 | 128 | 130) {
                    let filled = pos + 1;
                    let weights: Vec<f32> = (0..filled).map(|t| 1.0 / ((t + 1) as f32)).collect();
                    let KvStorage::Q8_0 { val, .. } = &cache.storage else {
                        unreachable!()
                    };
                    for kv_h in 0..n_kv {
                        let mut out_fast = vec![0.0f32; head_dim];
                        let mut out_scalar = vec![0.0f32; head_dim];
                        let mut out_large = vec![0.0f32; head_dim];
                        ggml_kqv_weighted_sum_q8_0(
                            &mut out_fast,
                            &weights,
                            val,
                            0,
                            stride_bytes,
                            kv_h,
                            head_dim,
                            row_bytes,
                            max_seq_len,
                            n_kv,
                            filled,
                        );
                        ggml_kqv_weighted_sum_q8_0_scalar(
                            &mut out_scalar,
                            &weights,
                            val,
                            0,
                            stride_bytes,
                            kv_h,
                            head_dim,
                            row_bytes,
                            max_seq_len,
                            n_kv,
                            filled,
                        );
                        ggml_kqv_weighted_sum_q8_0_scalar_large(
                            &mut out_large,
                            &weights,
                            val,
                            0,
                            stride_bytes,
                            kv_h,
                            head_dim,
                            row_bytes,
                            max_seq_len,
                            n_kv,
                            filled,
                        );
                        for i in 0..head_dim {
                            assert_eq!(
                                out_fast[i].to_bits(),
                                out_scalar[i].to_bits(),
                                "hd={head_dim} filled={filled} kv_h={kv_h} i={i}: fast != scalar"
                            );
                            assert_eq!(
                                out_large[i].to_bits(),
                                out_scalar[i].to_bits(),
                                "hd={head_dim} filled={filled} kv_h={kv_h} i={i}: large != scalar"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn q4_1_quantize_dequantize_roundtrip() {
        for &head_dim in &[32usize, 64, 128] {
            // Mix of asymmetric positive, negative, zero-span constant, and wide-range blocks
            let mut src = vec![0.0f32; head_dim];
            for (i, slot) in src.iter_mut().enumerate() {
                *slot = if i < 32 {
                    ((i as f32) * 0.23).sin() * 2.5 - 1.2
                } else if i < 64 {
                    3.25 // constant block -> d == 0
                } else {
                    ((i as f32) * 0.17).cos() * 6.0 + 0.8
                };
            }
            let row_bytes = (head_dim / 32) * 20;
            let mut packed = vec![0u8; row_bytes];
            let mut recon = vec![0.0f32; head_dim];
            quantize_row_q4_1(&src, &mut packed);
            dequantize_row_q4_1(&packed, &mut recon);

            for b in 0..(head_dim / 32) {
                let xb = &src[b * 32..(b + 1) * 32];
                let rb = &recon[b * 32..(b + 1) * 32];
                let min = xb.iter().copied().fold(f32::INFINITY, f32::min);
                let max = xb.iter().copied().fold(f32::NEG_INFINITY, f32::max);
                let step = (max - min) / 15.0;
                // Bound: half a quantization step plus f16 rounding on d and m.
                let tol = step * 0.55 + 1e-2;
                for j in 0..32 {
                    let err = (xb[j] - rb[j]).abs();
                    assert!(
                        err <= tol,
                        "hd={head_dim} blk={b} j={j}: src={} recon={} err={err} > tol={tol}",
                        xb[j],
                        rb[j]
                    );
                }
            }
        }
    }

    #[test]
    fn q4_1_weighted_sum_matches_scalar_large_and_dequant_ref_across_blocks() {
        let n_kv = 2usize;
        let max_seq_len = 140usize;
        for &head_dim in &[32usize, 64, 128] {
            let kv_dim = n_kv * head_dim;
            let v_row_bytes = (head_dim / 32) * 20;
            let v_stride_bytes = n_kv * v_row_bytes;
            let mut cache = KvCache::new_with_dtype(1, max_seq_len, kv_dim, KvCacheDtype::Q8kQ4v);
            let mut dequant_v: Vec<Vec<Vec<f32>>> = vec![Vec::new(); n_kv];
            for pos in 0..130 {
                let k: Vec<f32> = (0..kv_dim)
                    .map(|i| (((pos * 7 + i * 3) as f32) * 0.11).sin() * 1.8)
                    .collect();
                let v: Vec<f32> = (0..kv_dim)
                    .map(|i| (((pos * 5 + i * 11) as f32) * 0.07).cos() * 1.4 - 0.3)
                    .collect();
                cache.store_kv(0, pos, kv_dim, head_dim, &k, &v);
                for (kv_h, dequant_head) in dequant_v.iter_mut().enumerate().take(n_kv) {
                    let mut packed = vec![0u8; v_row_bytes];
                    let mut recon = vec![0.0f32; head_dim];
                    quantize_row_q4_1(&v[kv_h * head_dim..(kv_h + 1) * head_dim], &mut packed);
                    dequantize_row_q4_1(&packed, &mut recon);
                    dequant_head.push(recon);
                }
                if matches!(pos + 1, 1 | 17 | 64 | 77 | 128 | 130) {
                    let filled = pos + 1;
                    // Normalized softmax-like weights summing to 1.
                    let raw: Vec<f32> = (0..filled).map(|t| 1.0 / ((t + 1) as f32)).collect();
                    let sum: f32 = raw.iter().sum();
                    let weights: Vec<f32> = raw.iter().map(|&x| x / sum).collect();
                    let KvStorage::Q8kQ4v { val, .. } = &cache.storage else {
                        unreachable!()
                    };
                    for (kv_h, dequant_head) in dequant_v.iter().enumerate().take(n_kv) {
                        let mut out_fast = vec![0.0f32; head_dim];
                        let mut out_scalar = vec![0.0f32; head_dim];
                        let mut out_large = vec![0.0f32; head_dim];
                        ggml_kqv_weighted_sum_q4_1(
                            &mut out_fast,
                            &weights,
                            val,
                            0,
                            v_stride_bytes,
                            kv_h,
                            head_dim,
                            v_row_bytes,
                            max_seq_len,
                            n_kv,
                            filled,
                        );
                        ggml_kqv_weighted_sum_q4_1_scalar(
                            &mut out_scalar,
                            &weights,
                            val,
                            0,
                            v_stride_bytes,
                            kv_h,
                            head_dim,
                            v_row_bytes,
                            max_seq_len,
                            n_kv,
                            filled,
                        );
                        ggml_kqv_weighted_sum_q4_1_scalar_large(
                            &mut out_large,
                            &weights,
                            val,
                            0,
                            v_stride_bytes,
                            kv_h,
                            head_dim,
                            v_row_bytes,
                            max_seq_len,
                            n_kv,
                            filled,
                        );
                        // Explicit dequantized reference weighted sum
                        let mut out_ref = vec![0.0f32; head_dim];
                        for t in 0..filled {
                            let w = weights[t];
                            for i in 0..head_dim {
                                out_ref[i] += w * dequant_head[t][i];
                            }
                        }
                        for i in 0..head_dim {
                            assert_eq!(
                                out_fast[i].to_bits(),
                                out_scalar[i].to_bits(),
                                "hd={head_dim} filled={filled} kv_h={kv_h} i={i}: fast != scalar"
                            );
                            assert_eq!(
                                out_large[i].to_bits(),
                                out_scalar[i].to_bits(),
                                "hd={head_dim} filled={filled} kv_h={kv_h} i={i}: large != scalar"
                            );
                            let diff = (out_fast[i] - out_ref[i]).abs();
                            assert!(
                                diff < 1e-5,
                                "hd={head_dim} filled={filled} kv_h={kv_h} i={i}: fast={} ref={} diff={diff}",
                                out_fast[i],
                                out_ref[i]
                            );
                        }
                    }
                }
            }
        }
    }
}
