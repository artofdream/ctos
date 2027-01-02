//! Read-only accounting of memory owned by a model and its session.
//!
//! Computed on demand from existing buffers. Nothing is added to inference paths,
//! and the accounting itself does not allocate.

use super::*;
use core::mem::size_of;

pub(crate) fn cap<T>(v: &Vec<T>) -> usize {
    v.capacity() * size_of::<T>()
}

/// Estimated heap bytes of B-tree nodes. Rust does not expose its BTreeMap node
/// count; this assumes a node layout similar to the standard library's and about 7.5
/// of eleven entries used per node.
pub(crate) fn btree_nodes<K, V>(len: usize) -> usize {
    if len == 0 {
        return 0;
    }
    #[repr(C)]
    #[allow(dead_code)]
    struct Leaf<K, V> {
        parent: usize,
        parent_idx: u16,
        len: u16,
        keys: [core::mem::MaybeUninit<K>; 11],
        vals: [core::mem::MaybeUninit<V>; 11],
    }
    let leaf = size_of::<Leaf<K, V>>();
    if len <= 11 {
        return leaf;
    }
    let nodes = (len * 2).div_ceil(15);
    nodes * leaf + (nodes / 8) * 12 * size_of::<usize>()
}

/// Weight storage categories. Tied output embeddings are counted once.
pub const WEIGHT_GROUPS: [&str; 4] = ["embeddings_output", "attention", "ffn", "norms"];

/// Storage types reported for weights.
pub const WEIGHT_DTYPES: [GgmlType; 9] = [
    GgmlType::F32,
    GgmlType::F16,
    GgmlType::Q4_0,
    GgmlType::Q5_0,
    GgmlType::Q5_1,
    GgmlType::Q8_0,
    GgmlType::Q4_K,
    GgmlType::Q5_K,
    GgmlType::Q6_K,
];

/// Name of a storage type.
pub fn dtype_name(dtype: GgmlType) -> &'static str {
    match dtype {
        GgmlType::F32 => "F32",
        GgmlType::F16 => "F16",
        GgmlType::Q4_0 => "Q4_0",
        GgmlType::Q5_0 => "Q5_0",
        GgmlType::Q5_1 => "Q5_1",
        GgmlType::Q8_0 => "Q8_0",
        GgmlType::Q4_K => "Q4_K",
        GgmlType::Q5_K => "Q5_K",
        GgmlType::Q6_K => "Q6_K",
    }
}

/// Memory of a set of tensors.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WeightMemory {
    /// Bytes held by vector capacities.
    pub capacity_bytes: usize,
    /// Bytes holding tensor data.
    pub data_bytes: usize,
    pub tensors: usize,
}

impl WeightMemory {
    fn add(&mut self, data: usize, capacity: usize) {
        self.data_bytes += data;
        self.capacity_bytes += capacity;
        self.tensors += 1;
    }
}

/// Tokenizer heap memory.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TokenizerMemory {
    /// Vector and string capacities: exact.
    pub exact_bytes: usize,
    /// Estimated B-tree nodes of the vocabulary and merge lookup tables.
    pub estimated_tree_bytes: usize,
}

impl TokenizerMemory {
    pub fn total_bytes(&self) -> usize {
        self.exact_bytes + self.estimated_tree_bytes
    }
}

/// KV-cache accounting for the dense blocked layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KvMemory {
    pub dtype: KvCacheDtype,
    pub positions: usize,
    pub max_seq_len: usize,
    /// K and V bytes for one position across all layers and KV heads.
    pub bytes_per_position: usize,
    /// Capacity of the K and V vectors for the whole context.
    pub reserved_bytes: usize,
    /// Positions written times bytes per position.
    pub used_bytes: usize,
    pub block_positions: usize,
    /// Completed blocks per layer (including a full trailing shorter block).
    pub completed_blocks: usize,
    pub completed_block_bytes: usize,
    /// Positions stored in the still-open final block.
    pub open_block_positions: usize,
    pub open_block_bytes: usize,
}

/// Batched-prefill scratch. These buffers exist only while prefill runs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PrefillMemory {
    pub prompt_tokens: usize,
    /// Tokens in the largest micro-batch.
    pub batch_tokens: usize,
    pub max_batch_tokens: usize,
    /// Bytes of activation scratch per token in a micro-batch.
    pub bytes_per_batch_token: usize,
    /// Batch buffers retained now. Always zero between calls, because prefill frees them.
    pub current_capacity_bytes: usize,
    /// Batch activation buffers allocated during the given prefill.
    pub transient_batch_bytes: usize,
    /// Upper bound for temporary quantized activations during prefill.
    pub transient_quantized_bytes: usize,
    /// Temporary attention scores allocated by each worker during the last prefill chunk.
    pub transient_attention_bytes_per_worker: usize,
}

/// Memory breakdown of a model and, optionally, one session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemoryBreakdown {
    pub weights: WeightMemory,
    /// Order: see WEIGHT_GROUPS. Attention includes projections, biases and RoPE frequencies.
    pub weights_by_group: [WeightMemory; 4],
    /// Order: see WEIGHT_DTYPES. Norms and biases are stored as F32.
    pub weights_by_dtype: [WeightMemory; 9],
    pub tied_embeddings: bool,
    /// The layer table, configuration strings and model-format summary.
    pub model_metadata_bytes: usize,
    pub tokenizer: TokenizerMemory,
    pub kv: Option<KvMemory>,
    /// Total capacity of reusable session scratch vectors (shared by decode and prefill).
    pub decode_scratch_bytes: usize,
    /// Part of the decode scratch holding attention scores, sized for the whole context.
    pub decode_attention_scratch_bytes: usize,
    pub prefill: PrefillMemory,
    /// Additional session bookkeeping, such as the token list of an incremental session.
    pub session_tokens_bytes: usize,
}

impl MemoryBreakdown {
    /// Live engine memory: weights, model metadata, tokenizer, written KV data,
    /// decode scratch and retained prefill buffers. KV space reserved for future
    /// positions is excluded.
    pub fn accounted_bytes(&self) -> usize {
        self.weights.capacity_bytes
            + self.model_metadata_bytes
            + self.tokenizer.total_bytes()
            + self.kv.map_or(0, |kv| kv.used_bytes)
            + self.decode_scratch_bytes
            + self.prefill.current_capacity_bytes
            + self.session_tokens_bytes
    }
}

fn matrix_memory(w: &WeightMatrix) -> (usize, usize) {
    let capacity = match w {
        WeightMatrix::F32 { data, .. } => cap(data),
        WeightMatrix::F16 { data, .. } => cap(data),
        WeightMatrix::Q8_0 { data, .. }
        | WeightMatrix::Q4_0 { data, .. }
        | WeightMatrix::Q5_0 { data, .. }
        | WeightMatrix::Q5_1 { data, .. }
        | WeightMatrix::Q4_K { data, .. }
        | WeightMatrix::Q5_K { data, .. }
        | WeightMatrix::Q6_K { data, .. } => cap(data),
    };
    (w.byte_len(), capacity)
}

fn activation_bytes(w: &WeightMatrix) -> usize {
    match w {
        WeightMatrix::F32 { .. } | WeightMatrix::F16 { .. } => 0,
        WeightMatrix::Q4_K { cols, .. }
        | WeightMatrix::Q5_K { cols, .. }
        | WeightMatrix::Q6_K { cols, .. } => (cols / 256) * size_of::<crate::quant::BlockQ8K>(),
        WeightMatrix::Q8_0 { cols, .. }
        | WeightMatrix::Q4_0 { cols, .. }
        | WeightMatrix::Q5_0 { cols, .. }
        | WeightMatrix::Q5_1 { cols, .. } => (cols / 32) * (34 + size_of::<f32>()),
    }
}

/// Memory owned by a LlamaSession.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionMemory {
    pub kv: KvMemory,
    pub decode_scratch_bytes: usize,
    pub decode_attention_scratch_bytes: usize,
    pub session_tokens_bytes: usize,
}

impl LlamaSession {
    /// Memory owned by this session alone.
    pub fn memory_breakdown(&self) -> SessionMemory {
        let dtype = self.kv_cache.dtype();
        let reserved_bytes = match &self.kv_cache.storage {
            KvStorage::F32 { key, val } => cap(key) + cap(val),
            KvStorage::F16 { key, val } => cap(key) + cap(val),
            KvStorage::Q8_0 { key, val } | KvStorage::Q8kQ4v { key, val } => cap(key) + cap(val),
        };
        let bytes_per_position = dtype
            .kv_bytes_for_side_elements(self.block_count * self.kv_dim)
            .expect("kv_dim must be a multiple of 32 for block-quantized KV caches");
        let positions = self.pos;
        let full = self.max_seq_len > 0 && positions == self.max_seq_len;
        let (completed_blocks, open_block_positions) = if full {
            (positions.div_ceil(KV_BLOCK), 0)
        } else {
            (positions / KV_BLOCK, positions % KV_BLOCK)
        };
        let open_block_bytes = open_block_positions * bytes_per_position;
        let used_bytes = positions * bytes_per_position;
        let Self {
            max_seq_len: _,
            block_count: _,
            kv_dim: _,
            pos: _,
            kv_cache: _,
            x,
            xb,
            xb2,
            q,
            att_out,
            k,
            v,
            att,
            hb,
            hb2,
            logits,
        } = self;
        let decode_scratch_bytes = [x, xb, xb2, q, att_out, k, v, att, hb, hb2, logits]
            .iter()
            .map(|v| cap(v))
            .sum();
        SessionMemory {
            kv: KvMemory {
                dtype,
                positions,
                max_seq_len: self.max_seq_len,
                bytes_per_position,
                reserved_bytes,
                used_bytes,
                block_positions: KV_BLOCK,
                completed_blocks,
                completed_block_bytes: used_bytes - open_block_bytes,
                open_block_positions,
                open_block_bytes,
            },
            decode_scratch_bytes,
            decode_attention_scratch_bytes: cap(att),
            session_tokens_bytes: 0,
        }
    }
}

impl LmSession {
    /// KV cache, scratch and token-list memory of this incremental session.
    pub fn memory_breakdown(&self) -> SessionMemory {
        let mut m = self.inner.memory_breakdown();
        m.session_tokens_bytes = cap(&self.tokens);
        m
    }
}

impl LlamaModel {
    /// Memory owned by the loaded model, without a session.
    pub fn memory_breakdown(&self) -> MemoryBreakdown {
        self.memory_breakdown_with_session(None, 0)
    }

    /// Memory of batched-prefill buffers for a prompt of prompt_tokens, using
    /// the default micro-batch size. end_position is the context length after prefill.
    pub fn prefill_memory(&self, prompt_tokens: usize, end_position: usize) -> PrefillMemory {
        let c = &self.config;
        let bytes_per_batch_token = size_of::<f32>()
            * (2 * c.embedding_length + 2 * c.q_dim() + 2 * c.kv_dim() + 2 * c.feed_forward_length);
        let batch_tokens = if prompt_tokens > 1 {
            prompt_tokens.min(PREFILL_BATCH_SIZE)
        } else {
            0
        };
        let mut quantized = 0;
        let mut attention = 0;
        if batch_tokens > 0 {
            for l in &self.layers {
                quantized = quantized
                    .max(activation_bytes(&l.wq))
                    .max(activation_bytes(&l.wk))
                    .max(activation_bytes(&l.wv))
                    .max(activation_bytes(&l.wo))
                    .max(activation_bytes(&l.w_gate))
                    .max(activation_bytes(&l.w_up))
                    .max(activation_bytes(&l.w_down));
                // A Q/K/V group replaces its cached activation batch when the next
                // projection needs another format; the new batch exists before the old is freed.
                let qkv = [
                    activation_bytes(&l.wq),
                    activation_bytes(&l.wk),
                    activation_bytes(&l.wv),
                ];
                for i in 0..3 {
                    for j in 0..3 {
                        if qkv[i] != qkv[j] {
                            quantized = quantized.max(qkv[i] + qkv[j]);
                        }
                    }
                }
            }
            // The final chunk attends to the longest context. A one-token tail uses decode.
            let last_chunk_batched =
                prompt_tokens <= PREFILL_BATCH_SIZE || prompt_tokens % PREFILL_BATCH_SIZE != 1;
            attention = size_of::<f32>()
                * 4
                * if last_chunk_batched {
                    end_position
                } else {
                    end_position.saturating_sub(1)
                };
        }
        PrefillMemory {
            prompt_tokens,
            batch_tokens,
            max_batch_tokens: PREFILL_BATCH_SIZE,
            bytes_per_batch_token,
            current_capacity_bytes: 0,
            transient_batch_bytes: batch_tokens * bytes_per_batch_token,
            transient_quantized_bytes: batch_tokens * quantized,
            transient_attention_bytes_per_worker: attention,
        }
    }

    /// Memory owned by the model and an optional session. prompt_tokens selects
    /// the prefill size for which the transient prefill buffers are described.
    pub fn memory_breakdown_with_session(
        &self,
        session: Option<&LlamaSession>,
        prompt_tokens: usize,
    ) -> MemoryBreakdown {
        let mut weights = WeightMemory::default();
        let mut groups = [WeightMemory::default(); 4];
        let mut dtypes = [WeightMemory::default(); 9];
        let mut add = |group: usize, dtype: GgmlType, data: usize, capacity: usize| {
            weights.add(data, capacity);
            groups[group].add(data, capacity);
            if let Some(i) = WEIGHT_DTYPES.iter().position(|d| *d == dtype) {
                dtypes[i].add(data, capacity);
            }
        };
        let mut matrix = |group: usize, w: &WeightMatrix| {
            let (data, capacity) = matrix_memory(w);
            add(group, w.dtype(), data, capacity);
        };
        matrix(0, &self.token_embd);
        if let Some(w) = &self.output_weight {
            matrix(0, w);
        }
        for l in &self.layers {
            for w in [&l.wq, &l.wk, &l.wv, &l.wo] {
                matrix(1, w);
            }
            for w in [&l.w_gate, &l.w_up, &l.w_down] {
                matrix(2, w);
            }
        }
        let mut vector = |group: usize, v: &Vec<f32>| {
            add(group, GgmlType::F32, v.len() * size_of::<f32>(), cap(v));
        };
        vector(3, &self.output_norm);
        if let Some(v) = &self.rope_freqs {
            vector(1, v);
        }
        for l in &self.layers {
            vector(3, &l.attn_norm);
            vector(3, &l.ffn_norm);
            for v in [&l.attn_q_norm, &l.attn_k_norm].into_iter().flatten() {
                vector(3, v);
            }
            for v in [&l.bq, &l.bk, &l.bv].into_iter().flatten() {
                vector(1, v);
            }
        }

        let sm = session.map(LlamaSession::memory_breakdown);
        MemoryBreakdown {
            weights,
            weights_by_group: groups,
            weights_by_dtype: dtypes,
            tied_embeddings: self.output_weight.is_none(),
            model_metadata_bytes: cap(&self.layers)
                + self.config.architecture.capacity()
                + self.model_format.memory_bytes(),
            tokenizer: self.tokenizer.memory_breakdown(),
            kv: sm.map(|s| s.kv),
            decode_scratch_bytes: sm.map_or(0, |s| s.decode_scratch_bytes),
            decode_attention_scratch_bytes: sm.map_or(0, |s| s.decode_attention_scratch_bytes),
            prefill: self.prefill_memory(prompt_tokens, session.map_or(prompt_tokens, |s| s.pos)),
            session_tokens_bytes: 0,
        }
    }
}

fn gguf_value_heap(v: &crate::gguf::GgufValue) -> usize {
    use crate::gguf::GgufValue as G;
    match v {
        G::String(s) => s.capacity(),
        G::Array(a) => {
            cap(a)
                + a.iter()
                    .map(|e| match e {
                        G::Array(_) | G::String(_) => gguf_value_heap(e),
                        _ => 0,
                    })
                    .sum::<usize>()
        }
        _ => 0,
    }
}

impl GgufFile<'_> {
    /// Heap memory of the parsed metadata and tensor directory, excluding the
    /// borrowed byte prefix itself. Includes estimated B-tree nodes.
    pub fn parsed_memory_bytes(&self) -> usize {
        let mut n = 0;
        for (k, v) in &self.metadata {
            n += k.capacity() + gguf_value_heap(v);
        }
        n += btree_nodes::<String, crate::gguf::GgufValue>(self.metadata.len());
        n += cap(&self.tensors);
        for t in &self.tensors {
            n += t.name.capacity() + cap(&t.dims);
        }
        n += self
            .tensor_index
            .keys()
            .map(String::capacity)
            .sum::<usize>();
        n += btree_nodes::<String, usize>(self.tensor_index.len());
        n
    }
}
