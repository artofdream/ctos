#![no_std]

extern crate alloc;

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

pub use error::EngineError;
pub use gguf::{GGUF_MAGIC, GGUF_VERSION, GgmlType, GgufFile, GgufTensorInfo, GgufValue};
pub use graph::{CompiledModel, CompiledNode, MemoryBudget, OpKind, Session};
pub use lm::{
    GenerateOutput, LlamaConfig, LlamaMemoryBudget, LlamaModel, LlamaSession, argmax_logit,
    sample_top_k,
};
pub use onnx::{OnnxGraph, OnnxModel, OnnxNode, OnnxValueInfo, parse_onnx_model};
pub use quant::{KernelBackend, MatvecRunner, SingleThreadRunner, WeightMatrix};
pub use tensor::{DType, Tensor, TensorView};
pub use tokenizer::Tokenizer;
