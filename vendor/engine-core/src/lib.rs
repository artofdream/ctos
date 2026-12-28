#![no_std]

extern crate alloc;

pub mod chat;
pub mod error;
pub mod gguf;
pub mod graph;
pub mod lm;
pub mod math;
pub mod onnx;
pub mod ops;
pub mod quant;
pub mod tensor;
pub mod tokenizer;

pub use chat::{
    AssistantTurnEnd,
    ChatMessage, ChatTemplate, assistant_turn_closing_tokens, encode_chat_user_turn, END_OF_TURN_PIECES, SpecialTokens, StopReason,
    apply_default_system_prompt, default_system_prompt_from_template, encode_chat_prompt,
    find_stop_sequence, partial_stop_suffix_len, render_chat_prompt,
};
pub use error::EngineError;
pub use gguf::{GGUF_MAGIC, GGUF_VERSION, GgmlType, GgufFile, GgufTensorInfo, GgufValue};
pub use graph::{CompiledModel, CompiledNode, MemoryBudget, OpKind, Session};
pub use lm::{
    GenerateOutput, LlamaConfig, LlamaMemoryBudget, LlamaModel, LlamaSession, LmSession, SamplingParams,
    SplitMix64, argmax_logit, sample_token, sample_top_k,
};
pub use onnx::{OnnxGraph, OnnxModel, OnnxNode, OnnxValueInfo, parse_onnx_model};
pub use quant::{KernelBackend, MatvecRunner, SingleThreadRunner, WeightMatrix};
pub use tensor::{DType, Tensor, TensorView};
pub use tokenizer::Tokenizer;
