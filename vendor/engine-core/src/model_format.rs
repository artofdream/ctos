//! Descriptive GGUF file format and tensor storage summary.
//!
//! File-type identifiers follow the llama.cpp GGUF `general.file_type` convention.

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write;

use crate::gguf::{GgmlType, GgufFile};

/// Bytes and tensor count for one storage type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TensorTypeSummary {
    pub dtype: GgmlType,
    pub count: usize,
    pub bytes: u64,
}

/// Description of the model file, independent of the kernel used for any one tensor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelFormat {
    label: &'static str,
    from_metadata: bool,
    tensors: Vec<TensorTypeSummary>,
}

fn file_type_name(value: u32) -> Option<&'static str> {
    // llama.cpp uses bit 10 internally to mark a guessed file type.
    Some(match value & !1024 {
        0 => "F32",
        1 => "F16",
        2 => "Q4_0",
        3 => "Q4_1",
        7 => "Q8_0",
        8 => "Q5_0",
        9 => "Q5_1",
        10 => "Q2_K",
        11 => "Q3_K_S",
        12 => "Q3_K_M",
        13 => "Q3_K_L",
        14 => "Q4_K_S",
        15 => "Q4_K_M",
        16 => "Q5_K_S",
        17 => "Q5_K_M",
        18 => "Q6_K",
        19 => "IQ2_XXS",
        20 => "IQ2_XS",
        21 => "Q2_K_S",
        22 => "IQ3_XS",
        23 => "IQ3_XXS",
        24 => "IQ1_S",
        25 => "IQ4_NL",
        26 => "IQ3_S",
        27 => "IQ3_M",
        28 => "IQ2_S",
        29 => "IQ2_M",
        30 => "IQ4_XS",
        31 => "IQ1_M",
        32 => "BF16",
        36 => "TQ1_0",
        37 => "TQ2_0",
        38 => "MXFP4_MOE",
        39 => "NVFP4",
        40 => "Q1_0",
        41 => "Q2_0",
        42 => "F8_E4M3",
        143 => "PTQ1_0",
        _ => return None,
    })
}

const TYPES: [GgmlType; 9] = [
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

fn type_name(dtype: GgmlType) -> &'static str {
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

impl ModelFormat {
    pub(crate) fn from_gguf(gguf: &GgufFile<'_>, fallback: GgmlType) -> Self {
        let mut tensors = Vec::new();
        for dtype in TYPES {
            let mut count = 0;
            let mut bytes = 0u64;
            for t in gguf.tensors.iter().filter(|t| t.dtype == dtype) {
                count += 1;
                bytes += t.byte_size as u64;
            }
            if count > 0 {
                tensors.push(TensorTypeSummary {
                    dtype,
                    count,
                    bytes,
                });
            }
        }
        // Stable sort preserves GGML type order for ties.
        tensors.sort_by_key(|t| core::cmp::Reverse(t.bytes));
        let declared = gguf
            .get_metadata("general.file_type")
            .and_then(|v| v.as_u32())
            .and_then(file_type_name);
        Self {
            label: declared.unwrap_or_else(|| type_name(fallback)),
            from_metadata: declared.is_some(),
            tensors,
        }
    }

    /// Single-token label for the existing `format=` field.
    pub fn label(&self) -> &'static str {
        self.label
    }

    /// Whether the label came from recognized `general.file_type` metadata.
    pub fn from_metadata(&self) -> bool {
        self.from_metadata
    }

    /// Tensor types ordered by descending stored bytes.
    pub fn tensors(&self) -> &[TensorTypeSummary] {
        &self.tensors
    }

    /// Additional comma-separated CLI fields. Entries within each list use semicolons.
    /// Percentages are shares of tensor payload bytes, excluding file metadata and padding.
    pub fn cli_details(&self) -> String {
        let total: u64 = self.tensors.iter().map(|t| t.bytes).sum();
        let source = if self.from_metadata {
            "file_type"
        } else {
            "primary_tensor"
        };
        let mut out = String::new();
        let _ = write!(out, "format_source={source}, tensor_bytes_pct=");
        for (i, t) in self.tensors.iter().enumerate() {
            if i > 0 {
                out.push(';');
            }
            let pct = if total == 0 {
                0.0
            } else {
                t.bytes as f64 * 100.0 / total as f64
            };
            let _ = write!(out, "{}:{pct:.1}%", type_name(t.dtype));
        }
        out.push_str(", tensor_counts=");
        for (i, t) in self.tensors.iter().enumerate() {
            if i > 0 {
                out.push(';');
            }
            let _ = write!(out, "{}:{}", type_name(t.dtype), t.count);
        }
        out
    }
}

impl ModelFormat {
    /// Heap bytes owned by this summary.
    pub(crate) fn memory_bytes(&self) -> usize {
        self.tensors.capacity() * core::mem::size_of::<TensorTypeSummary>()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_common_file_types_and_rejects_unknown_values() {
        for (id, name) in [
            (0, "F32"),
            (1, "F16"),
            (2, "Q4_0"),
            (7, "Q8_0"),
            (8, "Q5_0"),
            (14, "Q4_K_S"),
            (15, "Q4_K_M"),
            (17, "Q5_K_M"),
            (18, "Q6_K"),
            (32, "BF16"),
            (1024 + 15, "Q4_K_M"),
        ] {
            assert_eq!(file_type_name(id), Some(name));
        }
        for id in [4, 5, 6, 33, 34, 35, 999, u32::MAX] {
            assert_eq!(file_type_name(id), None);
        }
    }

    #[test]
    fn handles_zero_byte_summary() {
        let summary = ModelFormat {
            label: "F32",
            from_metadata: false,
            tensors: alloc::vec![TensorTypeSummary {
                dtype: GgmlType::F32,
                count: 1,
                bytes: 0,
            }],
        };
        assert_eq!(
            summary.cli_details(),
            "format_source=primary_tensor, tensor_bytes_pct=F32:0.0%, tensor_counts=F32:1"
        );
    }

    #[test]
    fn tensor_summary_includes_q5_1_and_q5_k() {
        fn string(out: &mut Vec<u8>, s: &[u8]) {
            out.extend_from_slice(&(s.len() as u64).to_le_bytes());
            out.extend_from_slice(s);
        }
        let mut data = Vec::new();
        data.extend_from_slice(b"GGUF");
        data.extend_from_slice(&3u32.to_le_bytes());
        data.extend_from_slice(&2u64.to_le_bytes());
        data.extend_from_slice(&0u64.to_le_bytes());
        for (name, dims, dtype, offset) in [
            (b"a".as_slice(), 32u64, 7u32, 0u64),
            (b"b".as_slice(), 256u64, 13u32, 32u64),
        ] {
            string(&mut data, name);
            data.extend_from_slice(&1u32.to_le_bytes());
            data.extend_from_slice(&dims.to_le_bytes());
            data.extend_from_slice(&dtype.to_le_bytes());
            data.extend_from_slice(&offset.to_le_bytes());
        }
        while !data.len().is_multiple_of(32) {
            data.push(0);
        }
        data.resize(data.len() + 32 + 176, 0);
        let gguf = GgufFile::from_bytes(&data).unwrap();
        let summary = ModelFormat::from_gguf(&gguf, GgmlType::Q5_K);
        assert_eq!(
            summary.cli_details(),
            "format_source=primary_tensor, tensor_bytes_pct=Q5_K:88.0%;Q5_1:12.0%, tensor_counts=Q5_K:1;Q5_1:1"
        );
    }
}
