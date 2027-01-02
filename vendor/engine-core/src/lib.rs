#![no_std]

extern crate alloc;

pub mod chat;
pub mod error;
pub mod gguf;
pub mod graph;
pub mod lm;
pub mod math;
pub mod model_format;
pub mod onnx;
pub mod ops;
pub mod quant;
pub mod tensor;
pub mod tokenizer;

pub use chat::{
    AssistantTurnEnd, ChatMessage, ChatTemplate, END_OF_TURN_PIECES, SpecialTokens, StopReason,
    ThinkFilter, ThinkMode, apply_default_system_prompt, assistant_turn_closing_tokens,
    default_system_prompt_from_template, encode_chat_prompt, encode_chat_user_turn,
    find_stop_sequence, partial_stop_suffix_len, render_chat_prompt, strip_think_blocks,
};
pub use error::EngineError;
pub use gguf::{
    GGUF_MAGIC, GGUF_VERSION, GgmlType, GgufFile, GgufTensorInfo, GgufTensorSource, GgufValue,
};
pub use graph::{CompiledModel, CompiledNode, MemoryBudget, OpKind, Session};
pub use lm::{
    GenerateOutput, KvCache, KvCacheDtype, LlamaConfig, LlamaMemoryBudget, LlamaModel,
    LlamaSession, LmSession, PREFILL_BATCH_SIZE, RopeType, SamplingParams, SplitMix64,
    argmax_logit, sample_token, sample_top_k,
};
pub use model_format::{ModelFormat, TensorTypeSummary};
pub use onnx::{OnnxGraph, OnnxModel, OnnxNode, OnnxValueInfo, parse_onnx_model};
pub use quant::{KernelBackend, MatvecRunner, PreparedBatch, SingleThreadRunner, WeightMatrix};
pub use tensor::{DType, Tensor, TensorView};
pub use tokenizer::Tokenizer;

pub use lm::memory as memory_accounting;
