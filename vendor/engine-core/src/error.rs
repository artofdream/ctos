use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;

/// Structured errors returned by the inference engine core.
///
/// All parsing, graph validation, and operator checks return `Err(EngineError)`
/// rather than panicking on untrusted or mismatched input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineError {
    /// Model structural error (ONNX protobuf or GGUF binary) while reading a byte slice.
    InvalidModel(String),
    /// Unsupported tensor element type.
    UnsupportedDataType(i32),
    /// Unsupported ONNX operator type.
    UnsupportedOperator(String),
    /// Graph validation error (missing input, duplicate output, or cycle).
    InvalidGraph(String),
    /// Tensor shape, stride, or dimension mismatch.
    ShapeMismatch {
        context: &'static str,
        expected: Vec<usize>,
        actual: Vec<usize>,
    },
    /// Invalid operator or runtime parameter (such as an out-of-range axis or token ID).
    InvalidArgument(String),
    /// Checked arithmetic overflow while computing sizes or offsets.
    Overflow(&'static str),
}

impl fmt::Display for EngineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidModel(msg) => write!(f, "invalid model: {msg}"),
            Self::UnsupportedDataType(dt) => write!(f, "unsupported tensor data type: {dt}"),
            Self::UnsupportedOperator(op) => write!(f, "unsupported operator: {op}"),
            Self::InvalidGraph(msg) => write!(f, "invalid graph: {msg}"),
            Self::ShapeMismatch {
                context,
                expected,
                actual,
            } => write!(
                f,
                "shape mismatch in {context}: expected {expected:?}, got {actual:?}"
            ),
            Self::InvalidArgument(msg) => write!(f, "invalid argument: {msg}"),
            Self::Overflow(ctx) => write!(f, "arithmetic overflow in {ctx}"),
        }
    }
}

impl core::error::Error for EngineError {}
