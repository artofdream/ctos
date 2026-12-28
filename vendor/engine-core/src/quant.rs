//! Packed quantized weight storage (`F32`, `F16`, `Q8_0`, `Q4_0`),
//! direct quantized dot-product / matrix-vector kernels, and CPU SIMD dispatch
//! (`no_std` + `alloc`, zero external dependencies).
//!
//! Block formats follow the GGML specification (ggml authors 2026):
//! - `Q8_0`: 32 elements per 34-byte block (2-byte LE `f16` scale + 32 signed `i8`).
//! - `Q4_0`: 32 elements per 18-byte block (2-byte LE `f16` scale + 16 packed nibble
//!   bytes where low nibbles hold elements `0..16` and high nibbles hold elements
//!   `16..32`, each unbiased by `-8`).
//!
//! SIMD kernels:
//! - `x86_64`: AVX2 + FMA via `core::arch::x86_64`, gated by runtime CPUID + OSXSAVE/XGETBV
//!   detection so safe Rust callers never invoke unsupported instructions.
//! - `aarch64`: NEON via `core::arch::aarch64` when `target_feature = "neon"` is enabled,
//!   compiling cleanly on bare-metal `aarch64-unknown-none` as well as hosted AArch64.
//! - Scalar fallback is always compiled and serves as the reference implementation.

use alloc::format;
use alloc::vec::Vec;

use crate::error::EngineError;
#[cfg(test)]
use crate::gguf::get_scale_min_k4;
use crate::gguf::{GgmlType, GgufFile, decode_q4_k_block, decode_q6_k_block};
use crate::math::f16_to_f32;

/// Selectable CPU kernel backend for matrix-vector operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KernelBackend {
    /// Portable scalar fallback (reference implementation).
    Scalar,
    /// Architecture-specific SIMD kernels when supported by the current CPU
    /// (AVX2+FMA on `x86_64`, NEON on `aarch64`); falls back to `Scalar`
    /// if the hardware does not support the compiled SIMD instruction set.
    Simd,
}

impl KernelBackend {
    /// Returns `true` if a hardware SIMD kernel is available on the current CPU.
    pub fn simd_available() -> bool {
        #[cfg(target_arch = "x86_64")]
        {
            x86_avx2_fma_supported()
        }
        #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
        {
            true
        }
        #[cfg(not(any(
            target_arch = "x86_64",
            all(target_arch = "aarch64", target_feature = "neon")
        )))]
        {
            false
        }
    }

    /// Short human-readable label for the active SIMD ISA (or `"scalar"`).
    pub fn effective_name(self) -> &'static str {
        match self {
            Self::Scalar => "scalar",
            Self::Simd => {
                #[cfg(target_arch = "x86_64")]
                {
                    if x86_avx2_fma_supported() {
                        "simd-avx2-fma"
                    } else {
                        "scalar-fallback"
                    }
                }
                #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
                {
                    "simd-neon"
                }
                #[cfg(not(any(
                    target_arch = "x86_64",
                    all(target_arch = "aarch64", target_feature = "neon")
                )))]
                {
                    "scalar-fallback"
                }
            }
        }
    }

    /// Default backend: `Simd` when supported by the current CPU, otherwise `Scalar`.
    pub fn auto() -> Self {
        if Self::simd_available() {
            Self::Simd
        } else {
            Self::Scalar
        }
    }
}

/// Execution strategy for matrix-vector products `out = w * x`.
///
/// `engine-core` stays `no_std` and provides `SingleThreadRunner`. Host front ends
/// can implement this trait with `std::thread::scope` to split output rows across
/// CPU threads without introducing threading dependencies into `engine-core`.
pub trait MatvecRunner {
    fn matvec(&self, out: &mut [f32], w: &WeightMatrix, x: &[f32]);
}

/// Single-threaded `no_std` matrix-vector runner.
#[derive(Debug, Clone, Copy)]
pub struct SingleThreadRunner {
    pub backend: KernelBackend,
}

impl SingleThreadRunner {
    pub const fn new(backend: KernelBackend) -> Self {
        Self { backend }
    }
}

impl MatvecRunner for SingleThreadRunner {
    fn matvec(&self, out: &mut [f32], w: &WeightMatrix, x: &[f32]) {
        w.matvec(out, x, self.backend);
    }
}

/// Packed 2D weight matrix `[rows, cols]` stored in its native GGML format
/// without expanding quantized blocks to full `f32` arrays in memory.
#[derive(Debug, Clone)]
#[allow(non_camel_case_types)]
pub enum WeightMatrix {
    F32 {
        rows: usize,
        cols: usize,
        data: Vec<f32>,
    },
    F16 {
        rows: usize,
        cols: usize,
        data: Vec<u16>,
    },
    Q8_0 {
        rows: usize,
        cols: usize,
        /// `rows * (cols / 32) * 34` bytes.
        data: Vec<u8>,
    },
    Q4_0 {
        rows: usize,
        cols: usize,
        /// `rows * (cols / 32) * 18` bytes.
        data: Vec<u8>,
    },
    Q5_0 {
        rows: usize,
        cols: usize,
        /// `rows * (cols / 32) * 22` bytes.
        data: Vec<u8>,
    },
    Q4_K {
        rows: usize,
        cols: usize,
        /// `rows * (cols / 256) * 144` bytes.
        data: Vec<u8>,
    },
    Q6_K {
        rows: usize,
        cols: usize,
        /// `rows * (cols / 256) * 210` bytes.
        data: Vec<u8>,
    },
}

impl WeightMatrix {
    /// Load a 2D weight matrix from a GGUF tensor without dequantizing quantized blocks.
    ///
    /// GGML stores 2D tensors with dimensions `[ne0 = cols (in_dim), ne1 = rows (out_dim)]`.
    pub fn from_gguf(
        gguf: &GgufFile<'_>,
        name: &str,
        expected_rows: usize,
        expected_cols: usize,
    ) -> Result<Self, EngineError> {
        let info = gguf.tensor_info(name).ok_or_else(|| {
            EngineError::InvalidModel(format!("missing required GGUF tensor: '{name}'"))
        })?;
        let expected_ggml = [expected_cols, expected_rows];
        if info.dims.as_slice() != expected_ggml {
            return Err(EngineError::ShapeMismatch {
                context: "gguf weight matrix",
                expected: expected_ggml.to_vec(),
                actual: info.dims.clone(),
            });
        }
        let raw = gguf.tensor_bytes(name)?;
        Self::from_raw(raw, info.dtype, expected_rows, expected_cols)
    }

    /// Construct a packed `WeightMatrix` from validated raw GGML bytes.
    pub fn from_raw(
        raw: &[u8],
        dtype: GgmlType,
        rows: usize,
        cols: usize,
    ) -> Result<Self, EngineError> {
        let num_elements = rows
            .checked_mul(cols)
            .ok_or(EngineError::Overflow("weight matrix elements"))?;
        let expected_bytes = dtype.byte_size_for_elements(num_elements)?;
        if raw.len() != expected_bytes {
            return Err(EngineError::InvalidModel(format!(
                "weight matrix byte length mismatch: expected {expected_bytes}, got {}",
                raw.len()
            )));
        }

        match dtype {
            GgmlType::F32 => {
                let mut data = Vec::with_capacity(num_elements);
                for &chunk in raw.as_chunks::<4>().0 {
                    data.push(f32::from_le_bytes(chunk));
                }
                Ok(Self::F32 { rows, cols, data })
            }
            GgmlType::F16 => {
                let mut data = Vec::with_capacity(num_elements);
                for &chunk in raw.as_chunks::<2>().0 {
                    data.push(u16::from_le_bytes(chunk));
                }
                Ok(Self::F16 { rows, cols, data })
            }
            GgmlType::Q8_0 => {
                if !cols.is_multiple_of(32) {
                    return Err(EngineError::InvalidModel(format!(
                        "Q8_0 weight matrix row length (cols={cols}) must be a multiple of 32"
                    )));
                }
                Ok(Self::Q8_0 {
                    rows,
                    cols,
                    data: raw.to_vec(),
                })
            }
            GgmlType::Q4_0 => {
                if !cols.is_multiple_of(32) {
                    return Err(EngineError::InvalidModel(format!(
                        "Q4_0 weight matrix row length (cols={cols}) must be a multiple of 32"
                    )));
                }
                Ok(Self::Q4_0 {
                    rows,
                    cols,
                    data: raw.to_vec(),
                })
            }
            GgmlType::Q5_0 => {
                if !cols.is_multiple_of(32) {
                    return Err(EngineError::InvalidModel(format!(
                        "Q5_0 weight matrix row length (cols={cols}) must be a multiple of 32"
                    )));
                }
                Ok(Self::Q5_0 {
                    rows,
                    cols,
                    data: raw.to_vec(),
                })
            }
            GgmlType::Q4_K => {
                if !cols.is_multiple_of(256) {
                    return Err(EngineError::InvalidModel(format!(
                        "Q4_K weight matrix row length (cols={cols}) must be a multiple of 256"
                    )));
                }
                Ok(Self::Q4_K {
                    rows,
                    cols,
                    data: raw.to_vec(),
                })
            }
            GgmlType::Q6_K => {
                if !cols.is_multiple_of(256) {
                    return Err(EngineError::InvalidModel(format!(
                        "Q6_K weight matrix row length (cols={cols}) must be a multiple of 256"
                    )));
                }
                Ok(Self::Q6_K {
                    rows,
                    cols,
                    data: raw.to_vec(),
                })
            }
        }
    }

    pub fn dtype(&self) -> GgmlType {
        match self {
            Self::F32 { .. } => GgmlType::F32,
            Self::F16 { .. } => GgmlType::F16,
            Self::Q8_0 { .. } => GgmlType::Q8_0,
            Self::Q4_0 { .. } => GgmlType::Q4_0,
            Self::Q5_0 { .. } => GgmlType::Q5_0,
            Self::Q4_K { .. } => GgmlType::Q4_K,
            Self::Q6_K { .. } => GgmlType::Q6_K,
        }
    }

    pub fn rows(&self) -> usize {
        match *self {
            Self::F32 { rows, .. }
            | Self::F16 { rows, .. }
            | Self::Q8_0 { rows, .. }
            | Self::Q4_0 { rows, .. }
            | Self::Q5_0 { rows, .. }
            | Self::Q4_K { rows, .. }
            | Self::Q6_K { rows, .. } => rows,
        }
    }

    pub fn cols(&self) -> usize {
        match *self {
            Self::F32 { cols, .. }
            | Self::F16 { cols, .. }
            | Self::Q8_0 { cols, .. }
            | Self::Q4_0 { cols, .. }
            | Self::Q5_0 { cols, .. }
            | Self::Q4_K { cols, .. }
            | Self::Q6_K { cols, .. } => cols,
        }
    }

    /// Exact in-memory byte size of the stored weight buffer.
    pub fn byte_len(&self) -> usize {
        match self {
            Self::F32 { data, .. } => data.len() * core::mem::size_of::<f32>(),
            Self::F16 { data, .. } => data.len() * core::mem::size_of::<u16>(),
            Self::Q8_0 { data, .. }
            | Self::Q4_0 { data, .. }
            | Self::Q5_0 { data, .. }
            | Self::Q4_K { data, .. }
            | Self::Q6_K { data, .. } => data.len(),
        }
    }

    /// Decode a single row into `dst` (length must equal `self.cols()`).
    /// Used for token embedding lookup without expanding the full embedding table.
    pub fn copy_row_f32(&self, row: usize, dst: &mut [f32]) {
        let cols = self.cols();
        debug_assert!(row < self.rows());
        debug_assert_eq!(dst.len(), cols);

        match self {
            Self::F32 { data, .. } => {
                let start = row * cols;
                dst.copy_from_slice(&data[start..start + cols]);
            }
            Self::F16 { data, .. } => {
                let start = row * cols;
                for (d, &h) in dst.iter_mut().zip(&data[start..start + cols]) {
                    *d = f16_to_f32(h);
                }
            }
            Self::Q8_0 { data, .. } => {
                let blocks_per_row = cols / 32;
                let row_bytes = blocks_per_row * 34;
                let r = &data[row * row_bytes..(row + 1) * row_bytes];
                for b in 0..blocks_per_row {
                    let blk = &r[b * 34..(b + 1) * 34];
                    let scale = f16_to_f32(u16::from_le_bytes([blk[0], blk[1]]));
                    let out = &mut dst[b * 32..(b + 1) * 32];
                    for i in 0..32 {
                        out[i] = (blk[2 + i] as i8 as f32) * scale;
                    }
                }
            }
            Self::Q4_0 { data, .. } => {
                let blocks_per_row = cols / 32;
                let row_bytes = blocks_per_row * 18;
                let r = &data[row * row_bytes..(row + 1) * row_bytes];
                for b in 0..blocks_per_row {
                    let blk = &r[b * 18..(b + 1) * 18];
                    let scale = f16_to_f32(u16::from_le_bytes([blk[0], blk[1]]));
                    let out = &mut dst[b * 32..(b + 1) * 32];
                    for j in 0..16 {
                        let byte = blk[2 + j];
                        out[j] = (((byte & 0x0F) as i32) - 8) as f32 * scale;
                        out[j + 16] = (((byte >> 4) as i32) - 8) as f32 * scale;
                    }
                }
            }
            Self::Q5_0 { data, .. } => {
                let blocks_per_row = cols / 32;
                let row_bytes = blocks_per_row * 22;
                let r = &data[row * row_bytes..(row + 1) * row_bytes];
                for b in 0..blocks_per_row {
                    let blk = &r[b * 22..(b + 1) * 22];
                    let scale = f16_to_f32(u16::from_le_bytes([blk[0], blk[1]]));
                    let qh = u32::from_le_bytes([blk[2], blk[3], blk[4], blk[5]]);
                    let out = &mut dst[b * 32..(b + 1) * 32];
                    for j in 0..16 {
                        let byte = blk[6 + j];
                        let xh0 = ((qh >> j) & 1) << 4;
                        let xh1 = ((qh >> (j + 16)) & 1) << 4;
                        out[j] = (((u32::from(byte & 0x0F) | xh0) as i32) - 16) as f32 * scale;
                        out[j + 16] = (((u32::from(byte >> 4) | xh1) as i32) - 16) as f32 * scale;
                    }
                }
            }
            Self::Q4_K { data, .. } => {
                let blocks_per_row = cols / 256;
                let row_bytes = blocks_per_row * 144;
                let r = &data[row * row_bytes..(row + 1) * row_bytes];
                for b in 0..blocks_per_row {
                    decode_q4_k_block(&r[b * 144..(b + 1) * 144], &mut dst[b * 256..(b + 1) * 256]);
                }
            }
            Self::Q6_K { data, .. } => {
                let blocks_per_row = cols / 256;
                let row_bytes = blocks_per_row * 210;
                let r = &data[row * row_bytes..(row + 1) * row_bytes];
                for b in 0..blocks_per_row {
                    decode_q6_k_block(&r[b * 210..(b + 1) * 210], &mut dst[b * 256..(b + 1) * 256]);
                }
            }
        }
    }

    /// Compute `out_slice[i] = dot(row[row_start + i], x)` for `i in 0..out_slice.len()`.
    pub fn matvec_row_range(
        &self,
        out_slice: &mut [f32],
        row_start: usize,
        x: &[f32],
        backend: KernelBackend,
    ) {
        let cols = self.cols();
        debug_assert!(row_start + out_slice.len() <= self.rows());
        debug_assert_eq!(x.len(), cols);

        let use_simd = matches!(backend, KernelBackend::Simd) && KernelBackend::simd_available();

        match self {
            Self::F32 { data, .. } => {
                for (i, slot) in out_slice.iter_mut().enumerate() {
                    let r = row_start + i;
                    let row = &data[r * cols..(r + 1) * cols];
                    *slot = dot_f32(row, x, use_simd);
                }
            }
            Self::F16 { data, .. } => {
                for (i, slot) in out_slice.iter_mut().enumerate() {
                    let r = row_start + i;
                    let row = &data[r * cols..(r + 1) * cols];
                    *slot = dot_f16_scalar(row, x);
                }
            }
            Self::Q8_0 { data, .. } => {
                // llama.cpp evaluates Q8_0 weights against Q8_0-quantized activations
                // (vec_dot_type = Q8_0). Quantize the activation row once into a small
                // stack buffer, then use the integer Q8_0 x Q8_0 dot for every row.
                let row_bytes = (cols / 32) * 34;
                let blocks = cols / 32;
                if blocks <= Q8_0_STACK_BLOCKS {
                    let mut q8_x = [0u8; Q8_0_STACK_BLOCKS * 34];
                    let q8_x = &mut q8_x[..row_bytes];
                    quantize_row_q8_0_with(x, q8_x, use_simd);
                    dot_q8_0_rows(data, row_bytes, row_start, out_slice, q8_x, use_simd);
                } else {
                    let mut q8_x = alloc::vec![0u8; row_bytes];
                    quantize_row_q8_0_with(x, &mut q8_x, use_simd);
                    dot_q8_0_rows(data, row_bytes, row_start, out_slice, &q8_x, use_simd);
                }
            }
            Self::Q4_0 { data, .. } => {
                // llama.cpp evaluates Q4_0 weights against Q8_0-quantized activations
                // (vec_dot_type = Q8_0, ggml_vec_dot_q4_0_q8_0). Quantize the activation
                // row once into a small stack buffer, then run the integer Q4_0 x Q8_0 dot.
                let blocks = cols / 32;
                let row_bytes = blocks * 18;
                let q8_bytes = blocks * 34;
                if blocks <= Q8_0_STACK_BLOCKS {
                    let mut q8_x = [0u8; Q8_0_STACK_BLOCKS * 34];
                    let q8_x = &mut q8_x[..q8_bytes];
                    quantize_row_q8_0_with(x, q8_x, use_simd);
                    dot_q4_0_rows(data, row_bytes, row_start, out_slice, q8_x, use_simd);
                } else {
                    let mut q8_x = alloc::vec![0u8; q8_bytes];
                    quantize_row_q8_0_with(x, &mut q8_x, use_simd);
                    dot_q4_0_rows(data, row_bytes, row_start, out_slice, &q8_x, use_simd);
                }
            }
            Self::Q5_0 { data, .. } => {
                // llama.cpp evaluates Q5_0 weights against Q8_0-quantized activations
                // (vec_dot_type = Q8_0, ggml_vec_dot_q5_0_q8_0). Quantize the activation
                // row once into a small stack buffer, then run the integer Q5_0 x Q8_0 dot.
                let blocks = cols / 32;
                let row_bytes = blocks * 22;
                let q8_bytes = blocks * 34;
                if blocks <= Q8_0_STACK_BLOCKS {
                    let mut q8_x = [0u8; Q8_0_STACK_BLOCKS * 34];
                    let q8_x = &mut q8_x[..q8_bytes];
                    quantize_row_q8_0_with(x, q8_x, use_simd);
                    dot_q5_0_rows(data, row_bytes, row_start, out_slice, q8_x, use_simd);
                } else {
                    let mut q8_x = alloc::vec![0u8; q8_bytes];
                    quantize_row_q8_0_with(x, &mut q8_x, use_simd);
                    dot_q5_0_rows(data, row_bytes, row_start, out_slice, &q8_x, use_simd);
                }
            }
            Self::Q4_K { data, .. } => {
                // llama.cpp evaluates Q4_K weights against Q8_K-quantized activations
                // (vec_dot_type = Q8_K, ggml_vec_dot_q4_K_q8_K). Quantize the activation
                // row once into a small stack buffer, then run the integer Q4_K x Q8_K dot.
                let blocks = cols / 256;
                let row_bytes = blocks * 144;
                if blocks <= Q8_K_STACK_BLOCKS {
                    let mut q8_x = [BlockQ8K::ZERO; Q8_K_STACK_BLOCKS];
                    let q8_x = &mut q8_x[..blocks];
                    quantize_row_q8_k_with(x, q8_x, use_simd);
                    dot_q4_k_rows(data, row_bytes, row_start, out_slice, q8_x, use_simd);
                } else {
                    let mut q8_x = alloc::vec![BlockQ8K::ZERO; blocks];
                    quantize_row_q8_k_with(x, &mut q8_x, use_simd);
                    dot_q4_k_rows(data, row_bytes, row_start, out_slice, &q8_x, use_simd);
                }
            }
            Self::Q6_K { data, .. } => {
                // llama.cpp evaluates Q6_K weights against Q8_K-quantized activations
                // (vec_dot_type = Q8_K, ggml_vec_dot_q6_K_q8_K). Quantize the activation
                // row once into a small stack buffer, then run the integer Q6_K x Q8_K dot.
                let blocks = cols / 256;
                let row_bytes = blocks * 210;
                if blocks <= Q8_K_STACK_BLOCKS {
                    let mut q8_x = [BlockQ8K::ZERO; Q8_K_STACK_BLOCKS];
                    let q8_x = &mut q8_x[..blocks];
                    quantize_row_q8_k_with(x, q8_x, use_simd);
                    dot_q6_k_rows(data, row_bytes, row_start, out_slice, q8_x, use_simd);
                } else {
                    let mut q8_x = alloc::vec![BlockQ8K::ZERO; blocks];
                    quantize_row_q8_k_with(x, &mut q8_x, use_simd);
                    dot_q6_k_rows(data, row_bytes, row_start, out_slice, &q8_x, use_simd);
                }
            }
        }
    }

    /// Compute full matrix-vector product `out = self * x`.
    pub fn matvec(&self, out: &mut [f32], x: &[f32], backend: KernelBackend) {
        debug_assert_eq!(out.len(), self.rows());
        self.matvec_row_range(out, 0, x, backend);
    }
}

/// Public F32 dot product using the selected backend (also used for attention scores).
pub fn dot_f32_with_backend(a: &[f32], b: &[f32], backend: KernelBackend) -> f32 {
    debug_assert_eq!(a.len(), b.len());
    let use_simd = matches!(backend, KernelBackend::Simd) && KernelBackend::simd_available();
    dot_f32(a, b, use_simd)
}

#[inline]
fn dot_f32(a: &[f32], b: &[f32], use_simd: bool) -> f32 {
    #[cfg(target_arch = "x86_64")]
    if use_simd {
        // SAFETY: `use_simd` is only true after `x86_avx2_fma_supported()` verified
        // CPUID AVX2 + FMA + OSXSAVE and XCR0 XMM/YMM state.
        return unsafe { dot_f32_avx2(a, b) };
    }
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    if use_simd {
        // SAFETY: NEON is statically enabled by `target_feature = "neon"`.
        return unsafe { dot_f32_neon(a, b) };
    }
    let _ = use_simd;
    dot_f32_scalar(a, b)
}

#[cfg(test)]
#[allow(dead_code)]
#[inline]
fn dot_q8_0(row: &[u8], x: &[f32], use_simd: bool) -> f32 {
    #[cfg(target_arch = "x86_64")]
    if use_simd {
        // SAFETY: `use_simd` is only true after `x86_avx2_fma_supported()`.
        return unsafe { dot_q8_0_avx2(row, x) };
    }
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    if use_simd {
        // SAFETY: NEON is statically enabled by `target_feature = "neon"`.
        return unsafe { dot_q8_0_neon(row, x) };
    }
    let _ = use_simd;
    dot_q8_0_scalar(row, x)
}

#[cfg(test)]
#[allow(dead_code)]
#[inline]
fn dot_q4_0(row: &[u8], x: &[f32], use_simd: bool) -> f32 {
    #[cfg(target_arch = "x86_64")]
    if use_simd {
        // SAFETY: `use_simd` is only true after `x86_avx2_fma_supported()`.
        return unsafe { dot_q4_0_avx2(row, x) };
    }
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    if use_simd {
        // SAFETY: NEON is statically enabled by `target_feature = "neon"`.
        return unsafe { dot_q4_0_neon(row, x) };
    }
    let _ = use_simd;
    dot_q4_0_scalar(row, x)
}

// ============================================================================
// Q8_0 activation quantization and integer Q8_0 x Q8_0 dot products
// ============================================================================

/// Number of 32-element `Q8_0` blocks whose quantized activations fit in the
/// stack buffer used by `Q8_0` matvecs (128 blocks = 4,096 elements = 4,352 B).
/// Wider rows fall back to one heap allocation per matvec call.
pub const Q8_0_STACK_BLOCKS: usize = 128;

/// Bytes needed to hold `len` activations quantized to `Q8_0` (`len` must be a multiple of 32).
pub const fn q8_0_quantized_len(len: usize) -> usize {
    (len / 32) * 34
}

/// Quantize one `f32` activation row to `Q8_0` blocks (34 bytes each: LE `f16`
/// scale `d` followed by 32 signed `i8` values), matching the `ggml` CPU
/// `quantize_row_q8_0` used by `llama.cpp`:
///
/// - `d = amax / 127`, stored as round-to-nearest-even `f16`;
/// - on `x86_64` (the `llama.cpp` x86 path) and on `aarch64`: `id = 127 / amax`
///   and round-to-nearest-even (the `aarch64` scalar fallback without NEON
///   keeps `roundf`, ties away from zero). `aarch64` deliberately uses the x86
///   reciprocal rather than the ggml ARM `id = 1 / d`, because `1 / d` and
///   `127 / amax` differ by 1 ULP for about a fifth of blocks and occasionally
///   change a quantized value, which made ARM and x86 greedy streams diverge;
/// - otherwise (the `ggml` scalar reference): `id = 1 / d` with `roundf`
///   (half away from zero).
///
/// `x.len()` must be a multiple of 32 and `out` must hold at least
/// [`q8_0_quantized_len`]`(x.len())` bytes.
pub fn quantize_row_q8_0(x: &[f32], out: &mut [u8], backend: KernelBackend) {
    let use_simd = matches!(backend, KernelBackend::Simd) && KernelBackend::simd_available();
    quantize_row_q8_0_with(x, out, use_simd);
}

#[inline]
fn quantize_row_q8_0_with(x: &[f32], out: &mut [u8], use_simd: bool) {
    debug_assert!(x.len().is_multiple_of(32));
    debug_assert!(out.len() >= q8_0_quantized_len(x.len()));
    #[cfg(target_arch = "x86_64")]
    if use_simd {
        // SAFETY: `use_simd` is only true after `x86_avx2_fma_supported()`.
        unsafe { quantize_row_q8_0_avx2(x, out) };
        return;
    }
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    if use_simd {
        // SAFETY: NEON is statically enabled by `target_feature = "neon"`.
        unsafe { quantize_row_q8_0_neon(x, out) };
        return;
    }
    let _ = use_simd;
    quantize_row_q8_0_scalar(x, out);
}

/// Compute `out_slice[i] = dot(weight row[row_start + i], q8_x)` for a `Q8_0` weight matrix.
#[inline]
fn dot_q8_0_rows(
    data: &[u8],
    row_bytes: usize,
    row_start: usize,
    out_slice: &mut [f32],
    q8_x: &[u8],
    use_simd: bool,
) {
    #[cfg(target_arch = "x86_64")]
    if use_simd {
        let nrows = out_slice.len();
        let mut i = 0usize;
        while i < nrows {
            let r = row_start + i;
            let left = nrows - i;
            // SAFETY: `use_simd` is only true after `x86_avx2_fma_supported()`.
            unsafe {
                if left >= 4 {
                    let rows = &data[r * row_bytes..(r + 4) * row_bytes];
                    let o = dot_q8_0_q8_0_avx2_rows4(rows, row_bytes, q8_x);
                    out_slice[i..i + 4].copy_from_slice(&o);
                    i += 4;
                } else if left >= 2 {
                    let rows = &data[r * row_bytes..(r + 2) * row_bytes];
                    let o = dot_q8_0_q8_0_avx2_rows2(rows, row_bytes, q8_x);
                    out_slice[i..i + 2].copy_from_slice(&o);
                    i += 2;
                } else {
                    let row = &data[r * row_bytes..(r + 1) * row_bytes];
                    out_slice[i] = dot_q8_0_q8_0_avx2(row, q8_x);
                    i += 1;
                }
            }
        }
        return;
    }
    for (i, slot) in out_slice.iter_mut().enumerate() {
        let r = row_start + i;
        let row = &data[r * row_bytes..(r + 1) * row_bytes];
        *slot = dot_q8_0_q8_0(row, q8_x, use_simd);
    }
}

/// Dot product of one `Q8_0` weight row with one `Q8_0`-quantized activation row,
/// both stored as packed 34-byte blocks. Each block contributes
/// `sum_i(qw_i * qa_i) * (dw * da)` with an `i32` integer sum, matching
/// `ggml_vec_dot_q8_0_q8_0`.
pub fn vec_dot_q8_0_q8_0(w_row: &[u8], a_row: &[u8], backend: KernelBackend) -> f32 {
    debug_assert_eq!(w_row.len(), a_row.len());
    debug_assert!(w_row.len().is_multiple_of(34));
    let use_simd = matches!(backend, KernelBackend::Simd) && KernelBackend::simd_available();
    dot_q8_0_q8_0(w_row, a_row, use_simd)
}

#[inline]
fn dot_q8_0_q8_0(w_row: &[u8], a_row: &[u8], use_simd: bool) -> f32 {
    #[cfg(target_arch = "x86_64")]
    if use_simd {
        // SAFETY: `use_simd` is only true after `x86_avx2_fma_supported()`.
        return unsafe { dot_q8_0_q8_0_avx2(w_row, a_row) };
    }
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    if use_simd {
        // SAFETY: NEON is statically enabled by `target_feature = "neon"`.
        if neon_dotprod_available() {
            // SAFETY: the CPU reported the DotProd extension (or it is enabled
            // at compile time).
            return unsafe { dot_q8_0_q8_0_neon_dotprod(w_row, a_row) };
        }
        return unsafe { dot_q8_0_q8_0_neon(w_row, a_row) };
    }
    let _ = use_simd;
    dot_q8_0_q8_0_scalar(w_row, a_row)
}

/// Compute `out_slice[i] = dot(weight row[row_start + i], q8_x)` for a `Q4_0` weight matrix.
#[inline]
fn dot_q4_0_rows(
    data: &[u8],
    row_bytes: usize,
    row_start: usize,
    out_slice: &mut [f32],
    q8_x: &[u8],
    use_simd: bool,
) {
    #[cfg(target_arch = "x86_64")]
    if use_simd {
        let nrows = out_slice.len();
        let mut i = 0usize;
        while i < nrows {
            let r = row_start + i;
            let left = nrows - i;
            // SAFETY: `use_simd` is only true after `x86_avx2_fma_supported()`.
            unsafe {
                if left >= 4 {
                    let rows = &data[r * row_bytes..(r + 4) * row_bytes];
                    let o = dot_q4_0_q8_0_avx2_rows4(rows, row_bytes, q8_x);
                    out_slice[i..i + 4].copy_from_slice(&o);
                    i += 4;
                } else if left >= 2 {
                    let rows = &data[r * row_bytes..(r + 2) * row_bytes];
                    let o = dot_q4_0_q8_0_avx2_rows2(rows, row_bytes, q8_x);
                    out_slice[i..i + 2].copy_from_slice(&o);
                    i += 2;
                } else {
                    let row = &data[r * row_bytes..(r + 1) * row_bytes];
                    out_slice[i] = dot_q4_0_q8_0_avx2(row, q8_x);
                    i += 1;
                }
            }
        }
        return;
    }
    for (i, slot) in out_slice.iter_mut().enumerate() {
        let r = row_start + i;
        let row = &data[r * row_bytes..(r + 1) * row_bytes];
        *slot = dot_q4_0_q8_0(row, q8_x, use_simd);
    }
}

/// Dot product of one `Q4_0` weight row (18-byte blocks) with one `Q8_0`-quantized
/// activation row (34-byte blocks). Each block contributes
/// `sum_i(qw_i * qa_i) * (dw * da)` with an `i32` integer sum, matching
/// `ggml_vec_dot_q4_0_q8_0`.
pub fn vec_dot_q4_0_q8_0(w_row: &[u8], a_row: &[u8], backend: KernelBackend) -> f32 {
    debug_assert!(w_row.len().is_multiple_of(18));
    debug_assert!(a_row.len().is_multiple_of(34));
    debug_assert_eq!(w_row.len() / 18, a_row.len() / 34);
    let use_simd = matches!(backend, KernelBackend::Simd) && KernelBackend::simd_available();
    dot_q4_0_q8_0(w_row, a_row, use_simd)
}

#[inline]
fn dot_q4_0_q8_0(w_row: &[u8], a_row: &[u8], use_simd: bool) -> f32 {
    #[cfg(target_arch = "x86_64")]
    if use_simd {
        // SAFETY: `use_simd` is only true after `x86_avx2_fma_supported()`.
        return unsafe { dot_q4_0_q8_0_avx2(w_row, a_row) };
    }
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    if use_simd {
        // SAFETY: NEON is statically enabled by `target_feature = "neon"`.
        if neon_dotprod_available() {
            // SAFETY: the CPU reported the DotProd extension (or it is enabled
            // at compile time).
            return unsafe { dot_q4_0_q8_0_neon_dotprod(w_row, a_row) };
        }
        return unsafe { dot_q4_0_q8_0_neon(w_row, a_row) };
    }
    let _ = use_simd;
    dot_q4_0_q8_0_scalar(w_row, a_row)
}

/// Compute `out_slice[i] = dot(weight row[row_start + i], q8_x)` for a `Q5_0` weight matrix.
#[inline]
fn dot_q5_0_rows(
    data: &[u8],
    row_bytes: usize,
    row_start: usize,
    out_slice: &mut [f32],
    q8_x: &[u8],
    use_simd: bool,
) {
    #[cfg(target_arch = "x86_64")]
    if use_simd {
        let nrows = out_slice.len();
        let mut i = 0usize;
        while i < nrows {
            let r = row_start + i;
            let left = nrows - i;
            // SAFETY: `use_simd` is only true after `x86_avx2_fma_supported()`.
            unsafe {
                if left >= 4 {
                    let rows = &data[r * row_bytes..(r + 4) * row_bytes];
                    let o = dot_q5_0_q8_0_avx2_rows4(rows, row_bytes, q8_x);
                    out_slice[i..i + 4].copy_from_slice(&o);
                    i += 4;
                } else if left >= 2 {
                    let rows = &data[r * row_bytes..(r + 2) * row_bytes];
                    let o = dot_q5_0_q8_0_avx2_rows2(rows, row_bytes, q8_x);
                    out_slice[i..i + 2].copy_from_slice(&o);
                    i += 2;
                } else {
                    let row = &data[r * row_bytes..(r + 1) * row_bytes];
                    out_slice[i] = dot_q5_0_q8_0_avx2(row, q8_x);
                    i += 1;
                }
            }
        }
        return;
    }
    for (i, slot) in out_slice.iter_mut().enumerate() {
        let r = row_start + i;
        let row = &data[r * row_bytes..(r + 1) * row_bytes];
        *slot = dot_q5_0_q8_0(row, q8_x, use_simd);
    }
}

/// Dot product of one `Q5_0` weight row (22-byte blocks) with one `Q8_0`-quantized
/// activation row (34-byte blocks). Each block contributes
/// `sum_i(qw_i * qa_i) * (dw * da)` with an `i32` integer sum, matching
/// `ggml_vec_dot_q5_0_q8_0`.
pub fn vec_dot_q5_0_q8_0(w_row: &[u8], a_row: &[u8], backend: KernelBackend) -> f32 {
    debug_assert!(w_row.len().is_multiple_of(22));
    debug_assert!(a_row.len().is_multiple_of(34));
    debug_assert_eq!(w_row.len() / 22, a_row.len() / 34);
    let use_simd = matches!(backend, KernelBackend::Simd) && KernelBackend::simd_available();
    dot_q5_0_q8_0(w_row, a_row, use_simd)
}

#[inline]
fn dot_q5_0_q8_0(w_row: &[u8], a_row: &[u8], use_simd: bool) -> f32 {
    #[cfg(target_arch = "x86_64")]
    if use_simd {
        // SAFETY: `use_simd` is only true after `x86_avx2_fma_supported()`.
        return unsafe { dot_q5_0_q8_0_avx2(w_row, a_row) };
    }
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    if use_simd {
        // SAFETY: NEON is statically enabled by `target_feature = "neon"`.
        if neon_dotprod_available() {
            // SAFETY: the CPU reported the DotProd extension (or it is enabled
            // at compile time).
            return unsafe { dot_q5_0_q8_0_neon_dotprod(w_row, a_row) };
        }
        return unsafe { dot_q5_0_q8_0_neon(w_row, a_row) };
    }
    let _ = use_simd;
    dot_q5_0_q8_0_scalar(w_row, a_row)
}

/// Whether the NEON `SDOT` (DotProd) instruction can be used for `Q8_0` dots.
///
/// True when `dotprod` is enabled at compile time. Otherwise, on Linux, the
/// `AT_HWCAP` auxiliary vector entry is checked once through `getauxval`.
/// Other `aarch64` targets (including bare-metal `aarch64-unknown-none`)
/// use the widening NEON kernel unless built with `+dotprod`.
#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[inline]
fn neon_dotprod_available() -> bool {
    #[cfg(target_feature = "dotprod")]
    {
        true
    }
    #[cfg(all(not(target_feature = "dotprod"), target_os = "linux"))]
    {
        use core::sync::atomic::{AtomicU8, Ordering};
        const AT_HWCAP: core::ffi::c_ulong = 16;
        const HWCAP_ASIMDDP: core::ffi::c_ulong = 1 << 20;
        static CACHED: AtomicU8 = AtomicU8::new(0);
        match CACHED.load(Ordering::Relaxed) {
            1 => false,
            2 => true,
            _ => {
                unsafe extern "C" {
                    fn getauxval(kind: core::ffi::c_ulong) -> core::ffi::c_ulong;
                }
                // SAFETY: `getauxval` reads the auxiliary vector and has no
                // preconditions; it returns 0 for unknown keys.
                let ok = unsafe { getauxval(AT_HWCAP) } & HWCAP_ASIMDDP != 0;
                CACHED.store(if ok { 2 } else { 1 }, Ordering::Relaxed);
                ok
            }
        }
    }
    #[cfg(all(not(target_feature = "dotprod"), not(target_os = "linux")))]
    {
        false
    }
}

/// `Q8_0` x `Q8_0` dot using NEON `SDOT`, which accumulates four `i8` products
/// per `i32` lane, so the integer block sum cannot overflow. The block
/// accumulation order and fused multiply-add match the other kernels.
#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[inline]
#[target_feature(enable = "neon")]
unsafe fn dot_q8_0_q8_0_neon_dotprod(w_row: &[u8], a_row: &[u8]) -> f32 {
    use core::arch::aarch64::*;
    let blocks = w_row.len() / 34;
    let pw = w_row.as_ptr();
    let pa = a_row.as_ptr();
    let mut total = 0.0f32;
    for b in 0..blocks {
        let wb = unsafe { pw.add(b * 34) };
        let ab = unsafe { pa.add(b * 34) };
        let dw = f16_to_f32(u16::from_le_bytes(unsafe { [*wb, *wb.add(1)] }));
        let da = f16_to_f32(u16::from_le_bytes(unsafe { [*ab, *ab.add(1)] }));
        let w0 = unsafe { vld1q_s8(wb.add(2) as *const i8) };
        let w1 = unsafe { vld1q_s8(wb.add(18) as *const i8) };
        let a0 = unsafe { vld1q_s8(ab.add(2) as *const i8) };
        let a1 = unsafe { vld1q_s8(ab.add(18) as *const i8) };
        let mut acc = vdupq_n_s32(0);
        // SAFETY: callers only reach this kernel after `neon_dotprod_available`
        // confirmed DotProd support. `.arch_extension dotprod` lets the
        // assembler encode `SDOT` without enabling the feature crate-wide.
        unsafe {
            core::arch::asm!(
                ".arch_extension dotprod",
                "sdot {acc:v}.4s, {w0:v}.16b, {a0:v}.16b",
                "sdot {acc:v}.4s, {w1:v}.16b, {a1:v}.16b",
                acc = inout(vreg) acc,
                w0 = in(vreg) w0,
                a0 = in(vreg) a0,
                w1 = in(vreg) w1,
                a1 = in(vreg) a1,
                options(pure, nomem, nostack),
            );
        }
        let sumi = vaddvq_s32(acc);
        total = fma_f32(sumi as f32, dw * da, total);
    }
    total
}

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[target_feature(enable = "neon")]
unsafe fn dot_q4_0_q8_0_neon_dotprod(w_row: &[u8], a_row: &[u8]) -> f32 {
    use core::arch::aarch64::*;
    let blocks = w_row.len() / 18;
    let pw = w_row.as_ptr();
    let pa = a_row.as_ptr();
    let mask_lo = vdupq_n_u8(0x0F);
    let bias = vdupq_n_s8(8);
    let mut total = 0.0f32;
    for b in 0..blocks {
        let wb = unsafe { pw.add(b * 18) };
        let ab = unsafe { pa.add(b * 34) };
        let dw = f16_to_f32(u16::from_le_bytes(unsafe { [*wb, *wb.add(1)] }));
        let da = f16_to_f32(u16::from_le_bytes(unsafe { [*ab, *ab.add(1)] }));
        let raw = unsafe { vld1q_u8(wb.add(2)) };
        let w0 = vsubq_s8(vreinterpretq_s8_u8(vandq_u8(raw, mask_lo)), bias);
        let w1 = vsubq_s8(vreinterpretq_s8_u8(vshrq_n_u8(raw, 4)), bias);
        let a0 = unsafe { vld1q_s8(ab.add(2) as *const i8) };
        let a1 = unsafe { vld1q_s8(ab.add(18) as *const i8) };
        let mut acc = vdupq_n_s32(0);
        // SAFETY: callers only reach this kernel after `neon_dotprod_available`
        // confirmed DotProd support.
        unsafe {
            core::arch::asm!(
                ".arch_extension dotprod",
                "sdot {acc:v}.4s, {w0:v}.16b, {a0:v}.16b",
                "sdot {acc:v}.4s, {w1:v}.16b, {a1:v}.16b",
                acc = inout(vreg) acc,
                w0 = in(vreg) w0,
                a0 = in(vreg) a0,
                w1 = in(vreg) w1,
                a1 = in(vreg) a1,
                options(pure, nomem, nostack),
            );
        }
        let sumi = vaddvq_s32(acc);
        total = fma_f32(sumi as f32, dw * da, total);
    }
    total
}

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[target_feature(enable = "neon")]
unsafe fn dot_q5_0_q8_0_neon_dotprod(w_row: &[u8], a_row: &[u8]) -> f32 {
    use core::arch::aarch64::*;
    let blocks = w_row.len() / 22;
    let pw = w_row.as_ptr();
    let pa = a_row.as_ptr();
    let mask_lo = vdupq_n_u8(0x0F);
    let mask_f0 = vdupq_n_u8(0xF0);
    let bit_sel = unsafe {
        vld1q_u8(
            [
                0x01u8, 0x02, 0x04, 0x08, 0x10, 0x20, 0x40, 0x80, 0x01, 0x02, 0x04, 0x08, 0x10,
                0x20, 0x40, 0x80,
            ]
            .as_ptr(),
        )
    };
    let idx_lo = unsafe { vld1q_u8([0u8, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 1, 1, 1, 1].as_ptr()) };
    let idx_hi = unsafe { vld1q_u8([2u8, 2, 2, 2, 2, 2, 2, 2, 3, 3, 3, 3, 3, 3, 3, 3].as_ptr()) };
    let mut total = 0.0f32;
    for b in 0..blocks {
        let wb = unsafe { pw.add(b * 22) };
        let ab = unsafe { pa.add(b * 34) };
        let dw = f16_to_f32(u16::from_le_bytes(unsafe { [*wb, *wb.add(1)] }));
        let da = f16_to_f32(u16::from_le_bytes(unsafe { [*ab, *ab.add(1)] }));
        let qh_bytes = unsafe { vld1q_u8(wb.add(2)) };
        let raw = unsafe { vld1q_u8(wb.add(6)) };
        let t_lo = vtstq_u8(vqtbl1q_u8(qh_bytes, idx_lo), bit_sel);
        let t_hi = vtstq_u8(vqtbl1q_u8(qh_bytes, idx_hi), bit_sel);
        // High bit 1 -> [0, 15] (OR 0x00); high bit 0 -> [-16, -1] (OR 0xF0).
        let w0 = vreinterpretq_s8_u8(vorrq_u8(vandq_u8(raw, mask_lo), vbicq_u8(mask_f0, t_lo)));
        let w1 = vreinterpretq_s8_u8(vorrq_u8(vshrq_n_u8(raw, 4), vbicq_u8(mask_f0, t_hi)));
        let a0 = unsafe { vld1q_s8(ab.add(2) as *const i8) };
        let a1 = unsafe { vld1q_s8(ab.add(18) as *const i8) };
        let mut acc = vdupq_n_s32(0);
        // SAFETY: callers only reach this kernel after `neon_dotprod_available`
        // confirmed DotProd support.
        unsafe {
            core::arch::asm!(
                ".arch_extension dotprod",
                "sdot {acc:v}.4s, {w0:v}.16b, {a0:v}.16b",
                "sdot {acc:v}.4s, {w1:v}.16b, {a1:v}.16b",
                acc = inout(vreg) acc,
                w0 = in(vreg) w0,
                a0 = in(vreg) a0,
                w1 = in(vreg) w1,
                a1 = in(vreg) a1,
                options(pure, nomem, nostack),
            );
        }
        let sumi = vaddvq_s32(acc);
        total = fma_f32(sumi as f32, dw * da, total);
    }
    total
}

#[inline]
fn q8_0_block_scale(blk: &[u8]) -> f32 {
    f16_to_f32(u16::from_le_bytes([blk[0], blk[1]]))
}

/// Round to nearest integer, ties to even, for values with small magnitude
/// (quantized activations are within about [-127, 127]). Implemented by hand
/// because no_std core does not provide f32 rounding without libm.
#[inline]
fn round_ties_even_small(v: f32) -> i32 {
    let t = v as i32; // truncates toward zero
    let frac = v - t as f32;
    let a = frac.abs();
    let step = if v < 0.0 { -1 } else { 1 };
    if a > 0.5 || (a == 0.5 && t % 2 != 0) {
        t + step
    } else {
        t
    }
}

/// Round to nearest integer, ties away from zero (roundf), for small magnitudes.
#[inline]
#[cfg_attr(
    any(
        target_arch = "x86_64",
        all(target_arch = "aarch64", target_feature = "neon")
    ),
    allow(dead_code)
)]
fn round_half_away_small(v: f32) -> i32 {
    let t = v as i32; // truncates toward zero
    let frac = v - t as f32;
    if frac.abs() >= 0.5 {
        t + if v < 0.0 { -1 } else { 1 }
    } else {
        t
    }
}

/// Scalar `Q8_0` activation quantization. On `x86_64` it matches the AVX
/// `llama.cpp` path (`id = 127 / amax`, round-to-nearest-even). On `aarch64`
/// it uses the same `id = 127 / amax` as `x86_64` (round-to-nearest-even when
/// NEON is enabled, `roundf` otherwise), so scalar and SIMD backends produce
/// identical blocks and `aarch64` matches `x86_64` bit for bit. Elsewhere it
/// matches the ggml scalar reference (`id = 1 / d`, `roundf`, ties away from
/// zero).
fn quantize_row_q8_0_scalar(x: &[f32], out: &mut [u8]) {
    let blocks = x.len() / 32;
    for b in 0..blocks {
        let xb = &x[b * 32..(b + 1) * 32];
        let mut amax = 0.0f32;
        for &v in xb {
            let a = v.abs();
            if a > amax {
                amax = a;
            }
        }
        let d = amax / 127.0;
        let d_f16 = crate::math::f32_to_f16(d);
        let ob = &mut out[b * 34..(b + 1) * 34];
        ob[..2].copy_from_slice(&d_f16.to_le_bytes());
        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        let id = if amax != 0.0 { 127.0 / amax } else { 0.0 };
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
        let id = if d != 0.0 { 1.0 / d } else { 0.0 };
        for (j, &v) in xb.iter().enumerate() {
            let scaled = v * id;
            // Match the SIMD path that llama.cpp actually runs on this target:
            // AVX/AVX2 and ARM NEON both round to nearest, ties to even.
            #[cfg(any(
                target_arch = "x86_64",
                all(target_arch = "aarch64", target_feature = "neon")
            ))]
            let q = round_ties_even_small(scaled);
            #[cfg(not(any(
                target_arch = "x86_64",
                all(target_arch = "aarch64", target_feature = "neon")
            )))]
            let q = round_half_away_small(scaled);
            ob[2 + j] = q.clamp(-127, 127) as i8 as u8;
        }
    }
}

/// Fused multiply-add `a * b + c`, correctly rounded.
///
/// `f32::mul_add` lives in `std`, which this `#![no_std]` crate cannot use, and
/// calling the compiler-builtins `fmaf` symbol goes through an indirect
/// ifunc-style dispatch on every call, which dominated the `Q8_0` dot loop.
/// Use the hardware instruction directly where it is available.
#[inline]
pub(crate) fn fma_f32(a: f32, b: f32, c: f32) -> f32 {
    #[cfg(target_arch = "x86_64")]
    {
        if x86_fma_supported() {
            // SAFETY: CPUID (and OSXSAVE/XCR0) confirmed FMA is usable.
            return unsafe { fma_f32_x86(a, b, c) };
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        let r: f32;
        // SAFETY: FMA is part of the baseline AArch64 floating-point ISA.
        unsafe {
            core::arch::asm!(
                "fmadd {r:s}, {a:s}, {b:s}, {c:s}",
                r = out(vreg) r,
                a = in(vreg) a,
                b = in(vreg) b,
                c = in(vreg) c,
                options(pure, nomem, nostack),
            );
        }
        return r;
    }
    #[allow(unreachable_code)]
    fma_f32_software(a, b, c)
}

#[cfg(target_arch = "x86_64")]
#[inline]
pub(crate) fn x86_fma_supported() -> bool {
    use core::sync::atomic::{AtomicU8, Ordering};
    static CACHED: AtomicU8 = AtomicU8::new(0);
    match CACHED.load(Ordering::Relaxed) {
        1 => false,
        2 => true,
        _ => {
            let leaf1 = core::arch::x86_64::__cpuid(1);
            let ok = (leaf1.ecx & (1 << 12)) != 0;
            CACHED.store(if ok { 2 } else { 1 }, Ordering::Relaxed);
            ok
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "fma")]
#[inline]
unsafe fn fma_f32_x86(a: f32, b: f32, c: f32) -> f32 {
    let r = core::arch::x86_64::_mm_fmadd_ss(
        core::arch::x86_64::_mm_set_ss(a),
        core::arch::x86_64::_mm_set_ss(b),
        core::arch::x86_64::_mm_set_ss(c),
    );
    core::arch::x86_64::_mm_cvtss_f32(r)
}

/// Portable correctly rounded fallback (compiler-builtins `fmaf`).
#[inline]
#[allow(dead_code)]
fn fma_f32_software(a: f32, b: f32, c: f32) -> f32 {
    unsafe extern "C" {
        fn fmaf(a: f32, b: f32, c: f32) -> f32;
    }
    unsafe { fmaf(a, b, c) }
}

fn dot_q8_0_q8_0_scalar(w_row: &[u8], a_row: &[u8]) -> f32 {
    let blocks = w_row.len() / 34;
    let mut total = 0.0f32;
    for b in 0..blocks {
        let wb = &w_row[b * 34..(b + 1) * 34];
        let ab = &a_row[b * 34..(b + 1) * 34];
        let mut sumi = 0i32;
        for i in 0..32 {
            sumi += (wb[2 + i] as i8 as i32) * (ab[2 + i] as i8 as i32);
        }
        total = fma_f32(
            sumi as f32,
            q8_0_block_scale(wb) * q8_0_block_scale(ab),
            total,
        );
    }
    total
}

fn dot_q4_0_q8_0_scalar(w_row: &[u8], a_row: &[u8]) -> f32 {
    let blocks = w_row.len() / 18;
    let mut total = 0.0f32;
    for b in 0..blocks {
        let wb = &w_row[b * 18..(b + 1) * 18];
        let ab = &a_row[b * 34..(b + 1) * 34];
        let mut sumi = 0i32;
        for j in 0..16 {
            let byte = wb[2 + j];
            let v0 = ((byte & 0x0F) as i32) - 8;
            let v1 = ((byte >> 4) as i32) - 8;
            sumi += v0 * (ab[2 + j] as i8 as i32) + v1 * (ab[18 + j] as i8 as i32);
        }
        total = fma_f32(sumi as f32, q8_0_block_scale(wb) * q8_0_block_scale(ab), total);
    }
    total
}

fn dot_q5_0_q8_0_scalar(w_row: &[u8], a_row: &[u8]) -> f32 {
    let blocks = w_row.len() / 22;
    let mut total = 0.0f32;
    for b in 0..blocks {
        let wb = &w_row[b * 22..(b + 1) * 22];
        let ab = &a_row[b * 34..(b + 1) * 34];
        let qh = u32::from_le_bytes([wb[2], wb[3], wb[4], wb[5]]);
        let mut sumi = 0i32;
        for j in 0..16 {
            let byte = wb[6 + j];
            let xh0 = ((qh >> j) & 1) << 4;
            let xh1 = ((qh >> (j + 16)) & 1) << 4;
            let v0 = ((u32::from(byte & 0x0F) | xh0) as i32) - 16;
            let v1 = ((u32::from(byte >> 4) | xh1) as i32) - 16;
            sumi += v0 * (ab[2 + j] as i8 as i32) + v1 * (ab[18 + j] as i8 as i32);
        }
        total = fma_f32(sumi as f32, q8_0_block_scale(wb) * q8_0_block_scale(ab), total);
    }
    total
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn quantize_row_q8_0_avx2(x: &[f32], out: &mut [u8]) {
    use core::arch::x86_64::*;
    let blocks = x.len() / 32;
    let px = x.as_ptr();
    let sign_mask = _mm256_set1_ps(-0.0f32);
    for b in 0..blocks {
        let xb = unsafe { px.add(b * 32) };
        let v0 = unsafe { _mm256_loadu_ps(xb) };
        let v1 = unsafe { _mm256_loadu_ps(xb.add(8)) };
        let v2 = unsafe { _mm256_loadu_ps(xb.add(16)) };
        let v3 = unsafe { _mm256_loadu_ps(xb.add(24)) };

        let mut m = _mm256_andnot_ps(sign_mask, v0);
        m = _mm256_max_ps(m, _mm256_andnot_ps(sign_mask, v1));
        m = _mm256_max_ps(m, _mm256_andnot_ps(sign_mask, v2));
        m = _mm256_max_ps(m, _mm256_andnot_ps(sign_mask, v3));
        let m4 = _mm_max_ps(_mm256_extractf128_ps::<1>(m), _mm256_castps256_ps128(m));
        let m4 = _mm_max_ps(m4, _mm_movehl_ps(m4, m4));
        let m4 = _mm_max_ss(m4, _mm_movehdup_ps(m4));
        let amax = _mm_cvtss_f32(m4);

        let d = amax / 127.0f32;
        let db = crate::math::f32_to_f16(d).to_le_bytes();
        let ob = unsafe { out.as_mut_ptr().add(b * 34) };
        unsafe {
            *ob = db[0];
            *ob.add(1) = db[1];
        }
        let id = if amax != 0.0 { 127.0f32 / amax } else { 0.0f32 };
        let mul = _mm256_set1_ps(id);
        const NEAREST: i32 = _MM_FROUND_TO_NEAREST_INT | _MM_FROUND_NO_EXC;
        let r0 = _mm256_cvtps_epi32(_mm256_round_ps::<NEAREST>(_mm256_mul_ps(v0, mul)));
        let r1 = _mm256_cvtps_epi32(_mm256_round_ps::<NEAREST>(_mm256_mul_ps(v1, mul)));
        let r2 = _mm256_cvtps_epi32(_mm256_round_ps::<NEAREST>(_mm256_mul_ps(v2, mul)));
        let r3 = _mm256_cvtps_epi32(_mm256_round_ps::<NEAREST>(_mm256_mul_ps(v3, mul)));

        // Pack i32 -> i16 -> i8 (saturating; values are within [-127, 127]) and
        // undo the per-128-bit-lane interleaving of the pack instructions.
        let p01 = _mm256_packs_epi32(r0, r1);
        let p23 = _mm256_packs_epi32(r2, r3);
        let p = _mm256_packs_epi16(p01, p23);
        let p = _mm256_permutevar8x32_epi32(p, _mm256_setr_epi32(0, 4, 1, 5, 2, 6, 3, 7));
        unsafe { _mm256_storeu_si256(ob.add(2) as *mut __m256i, p) };
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn dot_q8_0_q8_0_avx2(w_row: &[u8], a_row: &[u8]) -> f32 {
    use core::arch::x86_64::*;
    let blocks = w_row.len() / 34;
    let pw = w_row.as_ptr();
    let pa = a_row.as_ptr();
    let ones = _mm256_set1_epi16(1);
    let mut total = 0.0f32;
    for b in 0..blocks {
        let wb = unsafe { pw.add(b * 34) };
        let ab = unsafe { pa.add(b * 34) };
        let dw = f16_to_f32(u16::from_le_bytes(unsafe { [*wb, *wb.add(1)] }));
        let da = f16_to_f32(u16::from_le_bytes(unsafe { [*ab, *ab.add(1)] }));
        let qw = unsafe { _mm256_loadu_si256(wb.add(2) as *const __m256i) };
        let qa = unsafe { _mm256_loadu_si256(ab.add(2) as *const __m256i) };

        // Signed i8 x i8 = |w| * sign(a, sign(w)), via pairwise u8 x i8 -> i16.
        let aw = _mm256_sign_epi8(qw, qw);
        let sa = _mm256_sign_epi8(qa, qw);
        let p16 = _mm256_maddubs_epi16(aw, sa);
        let p32 = _mm256_madd_epi16(p16, ones);
        let lo = _mm256_castsi256_si128(p32);
        let hi = _mm256_extracti128_si256::<1>(p32);
        let s4 = _mm_add_epi32(lo, hi);
        let s4 = _mm_add_epi32(s4, _mm_shuffle_epi32::<0x4E>(s4));
        let s4 = _mm_add_epi32(s4, _mm_shuffle_epi32::<0xB1>(s4));
        let sumi = _mm_cvtsi128_si32(s4);

        // Sequential block accumulation with fused multiply-add, identical to the
        // scalar kernel and to the AMX/VNNI Q8_0 kernel used by default llama.cpp.
        total = unsafe { fma_block_avx2(sumi, dw, da, total) };
    }
    total
}

/// Integer block sum of 32 `i8 x i8` products, reduced to one `i32`, as in
/// [`dot_q8_0_q8_0_avx2`].
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
#[inline]
unsafe fn block_sumi_avx2(wb: *const u8, ab: *const u8, ones: core::arch::x86_64::__m256i) -> i32 {
    use core::arch::x86_64::*;
    let qw = unsafe { _mm256_loadu_si256(wb.add(2) as *const __m256i) };
    let qa = unsafe { _mm256_loadu_si256(ab.add(2) as *const __m256i) };
    let aw = _mm256_sign_epi8(qw, qw);
    let sa = _mm256_sign_epi8(qa, qw);
    let p16 = _mm256_maddubs_epi16(aw, sa);
    let p32 = _mm256_madd_epi16(p16, ones);
    let lo = _mm256_castsi256_si128(p32);
    let hi = _mm256_extracti128_si256::<1>(p32);
    let s4 = _mm_add_epi32(lo, hi);
    let s4 = _mm_add_epi32(s4, _mm_shuffle_epi32::<0x4E>(s4));
    let s4 = _mm_add_epi32(s4, _mm_shuffle_epi32::<0xB1>(s4));
    _mm_cvtsi128_si32(s4)
}

#[cfg(target_arch = "x86_64")]
#[inline]
unsafe fn block_scale_at(b: *const u8) -> f32 {
    f16_to_f32(u16::from_le_bytes(unsafe { [*b, *b.add(1)] }))
}

/// One block contribution `sumi * (dw * da)` fused into `total`, using the
/// hardware FMA directly. The caller is an AVX2+FMA target-feature function, so
/// unlike [`fma_f32`] no CPUID cache check is needed on every block.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
#[inline]
unsafe fn fma_block_avx2(sumi: i32, dw: f32, da: f32, total: f32) -> f32 {
    use core::arch::x86_64::*;
    _mm_cvtss_f32(_mm_fmadd_ss(
        _mm_set_ss(sumi as f32),
        _mm_set_ss(dw * da),
        _mm_set_ss(total),
    ))
}

/// Two weight rows against one quantized activation row. Each row accumulates
/// its blocks in the same order with the same fused multiply-add as
/// [`dot_q8_0_q8_0_avx2`], so results are bit-identical; interleaving two
/// independent rows only overlaps the per-block reduction latency.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn dot_q8_0_q8_0_avx2_rows2(rows: &[u8], row_bytes: usize, a_row: &[u8]) -> [f32; 2] {
    let blocks = row_bytes / 34;
    let ones = core::arch::x86_64::_mm256_set1_epi16(1);
    let pr = rows.as_ptr();
    let pa = a_row.as_ptr();
    let p0 = pr;
    let p1 = unsafe { pr.add(row_bytes) };
    let mut t0 = 0.0f32;
    let mut t1 = 0.0f32;
    for b in 0..blocks {
        let ab = unsafe { pa.add(b * 34) };
        let da = unsafe { block_scale_at(ab) };
        let wb = unsafe { p0.add(b * 34) };
        let s0 = unsafe { block_sumi_avx2(wb, ab, ones) };
        t0 = unsafe { fma_block_avx2(s0, block_scale_at(wb), da, t0) };
        let wb = unsafe { p1.add(b * 34) };
        let s1 = unsafe { block_sumi_avx2(wb, ab, ones) };
        t1 = unsafe { fma_block_avx2(s1, block_scale_at(wb), da, t1) };
    }
    [t0, t1]
}

/// Four weight rows against one quantized activation row; see
/// [`dot_q8_0_q8_0_avx2_rows2`].
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn dot_q8_0_q8_0_avx2_rows4(rows: &[u8], row_bytes: usize, a_row: &[u8]) -> [f32; 4] {
    let blocks = row_bytes / 34;
    let ones = core::arch::x86_64::_mm256_set1_epi16(1);
    let pr = rows.as_ptr();
    let pa = a_row.as_ptr();
    let p0 = pr;
    let p1 = unsafe { pr.add(row_bytes) };
    let p2 = unsafe { pr.add(2 * row_bytes) };
    let p3 = unsafe { pr.add(3 * row_bytes) };
    let mut t0 = 0.0f32;
    let mut t1 = 0.0f32;
    let mut t2 = 0.0f32;
    let mut t3 = 0.0f32;
    for b in 0..blocks {
        let ab = unsafe { pa.add(b * 34) };
        let da = unsafe { block_scale_at(ab) };
        let wb = unsafe { p0.add(b * 34) };
        let s0 = unsafe { block_sumi_avx2(wb, ab, ones) };
        t0 = unsafe { fma_block_avx2(s0, block_scale_at(wb), da, t0) };
        let wb = unsafe { p1.add(b * 34) };
        let s1 = unsafe { block_sumi_avx2(wb, ab, ones) };
        t1 = unsafe { fma_block_avx2(s1, block_scale_at(wb), da, t1) };
        let wb = unsafe { p2.add(b * 34) };
        let s2 = unsafe { block_sumi_avx2(wb, ab, ones) };
        t2 = unsafe { fma_block_avx2(s2, block_scale_at(wb), da, t2) };
        let wb = unsafe { p3.add(b * 34) };
        let s3 = unsafe { block_sumi_avx2(wb, ab, ones) };
        t3 = unsafe { fma_block_avx2(s3, block_scale_at(wb), da, t3) };
    }
    [t0, t1, t2, t3]
}

/// Integer block sum of 32 `Q4_0` nibbles (unbiased by -8) against 32 `i8`
/// activations, reduced to one `i32`.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
#[inline]
unsafe fn block_sumi_q4_0_avx2(
    wb: *const u8,
    ab: *const u8,
    mask_lo: core::arch::x86_64::__m128i,
    bias: core::arch::x86_64::__m256i,
    ones: core::arch::x86_64::__m256i,
) -> i32 {
    use core::arch::x86_64::*;
    let raw = unsafe { _mm_loadu_si128(wb.add(2) as *const __m128i) };
    let lo = _mm_and_si128(raw, mask_lo);
    let hi = _mm_and_si128(_mm_srli_epi16(raw, 4), mask_lo);
    let qw = _mm256_sub_epi8(_mm256_set_m128i(hi, lo), bias);
    let qa = unsafe { _mm256_loadu_si256(ab.add(2) as *const __m256i) };
    // |qw| <= 8, qa in [-127, 127], so sign + maddubs never overflows.
    let aw = _mm256_sign_epi8(qw, qw);
    let sa = _mm256_sign_epi8(qa, qw);
    let p16 = _mm256_maddubs_epi16(aw, sa);
    let p32 = _mm256_madd_epi16(p16, ones);
    let lo32 = _mm256_castsi256_si128(p32);
    let hi32 = _mm256_extracti128_si256::<1>(p32);
    let s4 = _mm_add_epi32(lo32, hi32);
    let s4 = _mm_add_epi32(s4, _mm_shuffle_epi32::<0x4E>(s4));
    let s4 = _mm_add_epi32(s4, _mm_shuffle_epi32::<0xB1>(s4));
    _mm_cvtsi128_si32(s4)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn dot_q4_0_q8_0_avx2(w_row: &[u8], a_row: &[u8]) -> f32 {
    use core::arch::x86_64::*;
    let blocks = w_row.len() / 18;
    let pw = w_row.as_ptr();
    let pa = a_row.as_ptr();
    let mask_lo = _mm_set1_epi8(0x0F);
    let bias = _mm256_set1_epi8(8);
    let ones = _mm256_set1_epi16(1);
    let mut total = 0.0f32;
    for b in 0..blocks {
        let wb = unsafe { pw.add(b * 18) };
        let ab = unsafe { pa.add(b * 34) };
        let sumi = unsafe { block_sumi_q4_0_avx2(wb, ab, mask_lo, bias, ones) };
        total = unsafe { fma_block_avx2(sumi, block_scale_at(wb), block_scale_at(ab), total) };
    }
    total
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn dot_q4_0_q8_0_avx2_rows2(rows: &[u8], row_bytes: usize, a_row: &[u8]) -> [f32; 2] {
    use core::arch::x86_64::*;
    let blocks = row_bytes / 18;
    let mask_lo = _mm_set1_epi8(0x0F);
    let bias = _mm256_set1_epi8(8);
    let ones = _mm256_set1_epi16(1);
    let pr = rows.as_ptr();
    let pa = a_row.as_ptr();
    let p0 = pr;
    let p1 = unsafe { pr.add(row_bytes) };
    let mut t0 = 0.0f32;
    let mut t1 = 0.0f32;
    for b in 0..blocks {
        let ab = unsafe { pa.add(b * 34) };
        let da = unsafe { block_scale_at(ab) };
        let wb = unsafe { p0.add(b * 18) };
        let s0 = unsafe { block_sumi_q4_0_avx2(wb, ab, mask_lo, bias, ones) };
        t0 = unsafe { fma_block_avx2(s0, block_scale_at(wb), da, t0) };
        let wb = unsafe { p1.add(b * 18) };
        let s1 = unsafe { block_sumi_q4_0_avx2(wb, ab, mask_lo, bias, ones) };
        t1 = unsafe { fma_block_avx2(s1, block_scale_at(wb), da, t1) };
    }
    [t0, t1]
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn dot_q4_0_q8_0_avx2_rows4(rows: &[u8], row_bytes: usize, a_row: &[u8]) -> [f32; 4] {
    use core::arch::x86_64::*;
    let blocks = row_bytes / 18;
    let mask_lo = _mm_set1_epi8(0x0F);
    let bias = _mm256_set1_epi8(8);
    let ones = _mm256_set1_epi16(1);
    let pr = rows.as_ptr();
    let pa = a_row.as_ptr();
    let p0 = pr;
    let p1 = unsafe { pr.add(row_bytes) };
    let p2 = unsafe { pr.add(2 * row_bytes) };
    let p3 = unsafe { pr.add(3 * row_bytes) };
    let mut t0 = 0.0f32;
    let mut t1 = 0.0f32;
    let mut t2 = 0.0f32;
    let mut t3 = 0.0f32;
    for b in 0..blocks {
        let ab = unsafe { pa.add(b * 34) };
        let da = unsafe { block_scale_at(ab) };
        let wb = unsafe { p0.add(b * 18) };
        let s0 = unsafe { block_sumi_q4_0_avx2(wb, ab, mask_lo, bias, ones) };
        t0 = unsafe { fma_block_avx2(s0, block_scale_at(wb), da, t0) };
        let wb = unsafe { p1.add(b * 18) };
        let s1 = unsafe { block_sumi_q4_0_avx2(wb, ab, mask_lo, bias, ones) };
        t1 = unsafe { fma_block_avx2(s1, block_scale_at(wb), da, t1) };
        let wb = unsafe { p2.add(b * 18) };
        let s2 = unsafe { block_sumi_q4_0_avx2(wb, ab, mask_lo, bias, ones) };
        t2 = unsafe { fma_block_avx2(s2, block_scale_at(wb), da, t2) };
        let wb = unsafe { p3.add(b * 18) };
        let s3 = unsafe { block_sumi_q4_0_avx2(wb, ab, mask_lo, bias, ones) };
        t3 = unsafe { fma_block_avx2(s3, block_scale_at(wb), da, t3) };
    }
    [t0, t1, t2, t3]
}

/// Integer block sum of 32 `Q5_0` 5-bit weights (unbiased by -16) against 32
/// `i8` activations, reduced to one `i32`.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
#[inline]
unsafe fn block_sumi_q5_0_avx2(
    wb: *const u8,
    qa: core::arch::x86_64::__m256i,
    mask_lo: core::arch::x86_64::__m128i,
    mask_f0: core::arch::x86_64::__m256i,
    ones: core::arch::x86_64::__m256i,
) -> i32 {
    use core::arch::x86_64::*;
    let qh = u32::from_le_bytes(unsafe { [*wb.add(2), *wb.add(3), *wb.add(4), *wb.add(5)] });
    let raw = unsafe { _mm_loadu_si128(wb.add(6) as *const __m128i) };
    let lo = _mm_and_si128(raw, mask_lo);
    let hi = _mm_and_si128(_mm_srli_epi16(raw, 4), mask_lo);
    let hb = unsafe { q5_0_high_bits_avx2(qh) };
    // High bit 1 -> [0, 15] (OR 0x00); high bit 0 -> [-16, -1] (OR 0xF0).
    let bxhi = _mm256_andnot_si256(hb, mask_f0);
    let qw = _mm256_or_si256(_mm256_set_m128i(hi, lo), bxhi);
    // |qw| <= 16, qa in [-127, 127], so sign + maddubs (pair sum <= 4064) never overflows.
    let aw = _mm256_sign_epi8(qw, qw);
    let sa = _mm256_sign_epi8(qa, qw);
    let p16 = _mm256_maddubs_epi16(aw, sa);
    let p32 = _mm256_madd_epi16(p16, ones);
    let lo32 = _mm256_castsi256_si128(p32);
    let hi32 = _mm256_extracti128_si256::<1>(p32);
    let s4 = _mm_add_epi32(lo32, hi32);
    let s4 = _mm_add_epi32(s4, _mm_shuffle_epi32::<0x4E>(s4));
    let s4 = _mm_add_epi32(s4, _mm_shuffle_epi32::<0xB1>(s4));
    _mm_cvtsi128_si32(s4)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn dot_q5_0_q8_0_avx2(w_row: &[u8], a_row: &[u8]) -> f32 {
    use core::arch::x86_64::*;
    let blocks = w_row.len() / 22;
    let pw = w_row.as_ptr();
    let pa = a_row.as_ptr();
    let mask_lo = _mm_set1_epi8(0x0F);
    let mask_f0 = _mm256_set1_epi8(0xF0u8 as i8);
    let ones = _mm256_set1_epi16(1);
    let mut total = 0.0f32;
    for b in 0..blocks {
        let wb = unsafe { pw.add(b * 22) };
        let ab = unsafe { pa.add(b * 34) };
        let qa = unsafe { _mm256_loadu_si256(ab.add(2) as *const __m256i) };
        let sumi = unsafe { block_sumi_q5_0_avx2(wb, qa, mask_lo, mask_f0, ones) };
        total = unsafe { fma_block_avx2(sumi, block_scale_at(wb), block_scale_at(ab), total) };
    }
    total
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn dot_q5_0_q8_0_avx2_rows2(rows: &[u8], row_bytes: usize, a_row: &[u8]) -> [f32; 2] {
    use core::arch::x86_64::*;
    let blocks = row_bytes / 22;
    let mask_lo = _mm_set1_epi8(0x0F);
    let mask_f0 = _mm256_set1_epi8(0xF0u8 as i8);
    let ones = _mm256_set1_epi16(1);
    let pr = rows.as_ptr();
    let pa = a_row.as_ptr();
    let p0 = pr;
    let p1 = unsafe { pr.add(row_bytes) };
    let mut t0 = 0.0f32;
    let mut t1 = 0.0f32;
    for b in 0..blocks {
        let ab = unsafe { pa.add(b * 34) };
        let da = unsafe { block_scale_at(ab) };
        let qa = unsafe { _mm256_loadu_si256(ab.add(2) as *const __m256i) };
        let wb = unsafe { p0.add(b * 22) };
        let s0 = unsafe { block_sumi_q5_0_avx2(wb, qa, mask_lo, mask_f0, ones) };
        t0 = unsafe { fma_block_avx2(s0, block_scale_at(wb), da, t0) };
        let wb = unsafe { p1.add(b * 22) };
        let s1 = unsafe { block_sumi_q5_0_avx2(wb, qa, mask_lo, mask_f0, ones) };
        t1 = unsafe { fma_block_avx2(s1, block_scale_at(wb), da, t1) };
    }
    [t0, t1]
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn dot_q5_0_q8_0_avx2_rows4(rows: &[u8], row_bytes: usize, a_row: &[u8]) -> [f32; 4] {
    use core::arch::x86_64::*;
    let blocks = row_bytes / 22;
    let mask_lo = _mm_set1_epi8(0x0F);
    let mask_f0 = _mm256_set1_epi8(0xF0u8 as i8);
    let ones = _mm256_set1_epi16(1);
    let pr = rows.as_ptr();
    let pa = a_row.as_ptr();
    let p0 = pr;
    let p1 = unsafe { pr.add(row_bytes) };
    let p2 = unsafe { pr.add(2 * row_bytes) };
    let p3 = unsafe { pr.add(3 * row_bytes) };
    let mut t0 = 0.0f32;
    let mut t1 = 0.0f32;
    let mut t2 = 0.0f32;
    let mut t3 = 0.0f32;
    for b in 0..blocks {
        let ab = unsafe { pa.add(b * 34) };
        let da = unsafe { block_scale_at(ab) };
        let qa = unsafe { _mm256_loadu_si256(ab.add(2) as *const __m256i) };
        let wb = unsafe { p0.add(b * 22) };
        let s0 = unsafe { block_sumi_q5_0_avx2(wb, qa, mask_lo, mask_f0, ones) };
        t0 = unsafe { fma_block_avx2(s0, block_scale_at(wb), da, t0) };
        let wb = unsafe { p1.add(b * 22) };
        let s1 = unsafe { block_sumi_q5_0_avx2(wb, qa, mask_lo, mask_f0, ones) };
        t1 = unsafe { fma_block_avx2(s1, block_scale_at(wb), da, t1) };
        let wb = unsafe { p2.add(b * 22) };
        let s2 = unsafe { block_sumi_q5_0_avx2(wb, qa, mask_lo, mask_f0, ones) };
        t2 = unsafe { fma_block_avx2(s2, block_scale_at(wb), da, t2) };
        let wb = unsafe { p3.add(b * 22) };
        let s3 = unsafe { block_sumi_q5_0_avx2(wb, qa, mask_lo, mask_f0, ones) };
        t3 = unsafe { fma_block_avx2(s3, block_scale_at(wb), da, t3) };
    }
    [t0, t1, t2, t3]
}

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[target_feature(enable = "neon")]
unsafe fn quantize_row_q8_0_neon(x: &[f32], out: &mut [u8]) {
    use core::arch::aarch64::*;
    let blocks = x.len() / 32;
    let px = x.as_ptr();
    for b in 0..blocks {
        let xb = unsafe { px.add(b * 32) };
        let mut v = [vdupq_n_f32(0.0); 8];
        for (j, vj) in v.iter_mut().enumerate() {
            *vj = unsafe { vld1q_f32(xb.add(4 * j)) };
        }
        let mut m = vabsq_f32(v[0]);
        for vj in &v[1..] {
            m = vmaxq_f32(m, vabsq_f32(*vj));
        }
        let amax = vmaxvq_f32(m);
        let d = amax / 127.0f32;
        // Same reciprocal as the x86 path and the aarch64 scalar path, so
        // quantized activations are bit-identical across these targets.
        let id = if amax != 0.0 { 127.0f32 / amax } else { 0.0f32 };
        let db = crate::math::f32_to_f16(d).to_le_bytes();
        let ob = unsafe { out.as_mut_ptr().add(b * 34) };
        unsafe {
            *ob = db[0];
            *ob.add(1) = db[1];
        }
        for j in 0..4 {
            // vcvtnq: round to nearest, ties to even (same as the ggml ARM path).
            let lo = vcvtnq_s32_f32(vmulq_n_f32(v[2 * j], id));
            let hi = vcvtnq_s32_f32(vmulq_n_f32(v[2 * j + 1], id));
            let i16s = vcombine_s16(vqmovn_s32(lo), vqmovn_s32(hi));
            let i8s = vqmovn_s16(i16s);
            unsafe { vst1_s8(ob.add(2 + 8 * j) as *mut i8, i8s) };
        }
    }
}

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[target_feature(enable = "neon")]
unsafe fn dot_q8_0_q8_0_neon(w_row: &[u8], a_row: &[u8]) -> f32 {
    use core::arch::aarch64::*;
    let blocks = w_row.len() / 34;
    let pw = w_row.as_ptr();
    let pa = a_row.as_ptr();
    let mut total = 0.0f32;
    for b in 0..blocks {
        let wb = unsafe { pw.add(b * 34) };
        let ab = unsafe { pa.add(b * 34) };
        let dw = f16_to_f32(u16::from_le_bytes(unsafe { [*wb, *wb.add(1)] }));
        let da = f16_to_f32(u16::from_le_bytes(unsafe { [*ab, *ab.add(1)] }));
        let w0 = unsafe { vld1q_s8(wb.add(2) as *const i8) };
        let w1 = unsafe { vld1q_s8(wb.add(18) as *const i8) };
        let a0 = unsafe { vld1q_s8(ab.add(2) as *const i8) };
        let a1 = unsafe { vld1q_s8(ab.add(18) as *const i8) };
        // Each i8 x i8 product fits in i16, but accumulating several products in
        // i16 lanes can overflow (4 * 127 * 127 = 64,516 > 32,767). Widen each
        // product pair to i32 before summing, as the ggml NEON kernel does.
        let p0 = vmull_s8(vget_low_s8(w0), vget_low_s8(a0));
        let p1 = vmull_s8(vget_high_s8(w0), vget_high_s8(a0));
        let p2 = vmull_s8(vget_low_s8(w1), vget_low_s8(a1));
        let p3 = vmull_s8(vget_high_s8(w1), vget_high_s8(a1));
        let mut acc = vpaddlq_s16(p0);
        acc = vpadalq_s16(acc, p1);
        acc = vpadalq_s16(acc, p2);
        acc = vpadalq_s16(acc, p3);
        let sumi = vaddvq_s32(acc);
        total = fma_f32(sumi as f32, dw * da, total);
    }
    total
}

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[target_feature(enable = "neon")]
unsafe fn dot_q4_0_q8_0_neon(w_row: &[u8], a_row: &[u8]) -> f32 {
    use core::arch::aarch64::*;
    let blocks = w_row.len() / 18;
    let pw = w_row.as_ptr();
    let pa = a_row.as_ptr();
    let mask_lo = vdupq_n_u8(0x0F);
    let bias = vdupq_n_s8(8);
    let mut total = 0.0f32;
    for b in 0..blocks {
        let wb = unsafe { pw.add(b * 18) };
        let ab = unsafe { pa.add(b * 34) };
        let dw = f16_to_f32(u16::from_le_bytes(unsafe { [*wb, *wb.add(1)] }));
        let da = f16_to_f32(u16::from_le_bytes(unsafe { [*ab, *ab.add(1)] }));
        let raw = unsafe { vld1q_u8(wb.add(2)) };
        let w0 = vsubq_s8(vreinterpretq_s8_u8(vandq_u8(raw, mask_lo)), bias);
        let w1 = vsubq_s8(vreinterpretq_s8_u8(vshrq_n_u8(raw, 4)), bias);
        let a0 = unsafe { vld1q_s8(ab.add(2) as *const i8) };
        let a1 = unsafe { vld1q_s8(ab.add(18) as *const i8) };
        let p0 = vmull_s8(vget_low_s8(w0), vget_low_s8(a0));
        let p1 = vmull_s8(vget_high_s8(w0), vget_high_s8(a0));
        let p2 = vmull_s8(vget_low_s8(w1), vget_low_s8(a1));
        let p3 = vmull_s8(vget_high_s8(w1), vget_high_s8(a1));
        let mut acc = vpaddlq_s16(p0);
        acc = vpadalq_s16(acc, p1);
        acc = vpadalq_s16(acc, p2);
        acc = vpadalq_s16(acc, p3);
        let sumi = vaddvq_s32(acc);
        total = fma_f32(sumi as f32, dw * da, total);
    }
    total
}

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[target_feature(enable = "neon")]
unsafe fn dot_q5_0_q8_0_neon(w_row: &[u8], a_row: &[u8]) -> f32 {
    use core::arch::aarch64::*;
    let blocks = w_row.len() / 22;
    let pw = w_row.as_ptr();
    let pa = a_row.as_ptr();
    let mask_lo = vdupq_n_u8(0x0F);
    let mask_f0 = vdupq_n_u8(0xF0);
    let bit_sel = unsafe {
        vld1q_u8(
            [
                0x01u8, 0x02, 0x04, 0x08, 0x10, 0x20, 0x40, 0x80, 0x01, 0x02, 0x04, 0x08, 0x10,
                0x20, 0x40, 0x80,
            ]
            .as_ptr(),
        )
    };
    let idx_lo = unsafe { vld1q_u8([0u8, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 1, 1, 1, 1].as_ptr()) };
    let idx_hi = unsafe { vld1q_u8([2u8, 2, 2, 2, 2, 2, 2, 2, 3, 3, 3, 3, 3, 3, 3, 3].as_ptr()) };
    let mut total = 0.0f32;
    for b in 0..blocks {
        let wb = unsafe { pw.add(b * 22) };
        let ab = unsafe { pa.add(b * 34) };
        let dw = f16_to_f32(u16::from_le_bytes(unsafe { [*wb, *wb.add(1)] }));
        let da = f16_to_f32(u16::from_le_bytes(unsafe { [*ab, *ab.add(1)] }));
        let qh_bytes = unsafe { vld1q_u8(wb.add(2)) };
        let raw = unsafe { vld1q_u8(wb.add(6)) };
        let t_lo = vtstq_u8(vqtbl1q_u8(qh_bytes, idx_lo), bit_sel);
        let t_hi = vtstq_u8(vqtbl1q_u8(qh_bytes, idx_hi), bit_sel);
        // High bit 1 -> [0, 15] (OR 0x00); high bit 0 -> [-16, -1] (OR 0xF0).
        let w0 = vreinterpretq_s8_u8(vorrq_u8(vandq_u8(raw, mask_lo), vbicq_u8(mask_f0, t_lo)));
        let w1 = vreinterpretq_s8_u8(vorrq_u8(vshrq_n_u8(raw, 4), vbicq_u8(mask_f0, t_hi)));
        let a0 = unsafe { vld1q_s8(ab.add(2) as *const i8) };
        let a1 = unsafe { vld1q_s8(ab.add(18) as *const i8) };
        let p0 = vmull_s8(vget_low_s8(w0), vget_low_s8(a0));
        let p1 = vmull_s8(vget_high_s8(w0), vget_high_s8(a0));
        let p2 = vmull_s8(vget_low_s8(w1), vget_low_s8(a1));
        let p3 = vmull_s8(vget_high_s8(w1), vget_high_s8(a1));
        let mut acc = vpaddlq_s16(p0);
        acc = vpadalq_s16(acc, p1);
        acc = vpadalq_s16(acc, p2);
        acc = vpadalq_s16(acc, p3);
        let sumi = vaddvq_s32(acc);
        total = fma_f32(sumi as f32, dw * da, total);
    }
    total
}

// ============================================================================
// Q8_K activation quantization and integer Q4_K/Q6_K x Q8_K dot products
// ============================================================================

/// Packed `Q8_K` activation super-block (256 elements, 292 bytes), matching
/// `block_q8_K` in `llama.cpp`:
/// - `d`: `f32` scale (`1.0 / (-127.0 / max)`, or `0.0` for an all-zero block)
/// - `qs`: 256 signed `i8` quantized activations in `[-127, 127]`
/// - `bsums`: 16 `i16` sums of consecutive 16-element groups of `qs`
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BlockQ8K {
    pub d: f32,
    pub qs: [i8; 256],
    pub bsums: [i16; 16],
}

impl BlockQ8K {
    /// All-zero `Q8_K` super-block.
    pub const ZERO: Self = Self {
        d: 0.0,
        qs: [0; 256],
        bsums: [0; 16],
    };
}

/// Number of 256-element `Q8_K` super-blocks whose quantized activations fit in
/// the stack buffer used by `Q4_K` and `Q6_K` matvecs (16 blocks = 4,096
/// elements = 4,672 B). Wider rows fall back to one heap allocation per call.
pub const Q8_K_STACK_BLOCKS: usize = 16;

/// Quantize one `f32` activation row to `Q8_K` super-blocks (256 elements each),
/// matching `quantize_row_q8_K_ref` in `llama.cpp`:
/// - Scan for `max` = first element with largest `|x[j]|` (`amax = |max|`).
/// - If `amax == 0`, write `BlockQ8K::ZERO`.
/// - Otherwise `iscale = -127.0 / max`, `d = 1.0 / iscale`,
///   `qs[j] = nearest_int(iscale * x[j]).clamp(-127, 127)` (ties to even),
///   and `bsums[g] = sum(qs[g*16..(g+1)*16])`.
///
/// `x.len()` must be a multiple of 256 and `out.len()` must equal `x.len() / 256`.
pub fn quantize_row_q8_k(x: &[f32], out: &mut [BlockQ8K], backend: KernelBackend) {
    debug_assert!(x.len().is_multiple_of(256));
    debug_assert_eq!(out.len(), x.len() / 256);
    let use_simd = matches!(backend, KernelBackend::Simd) && KernelBackend::simd_available();
    quantize_row_q8_k_with(x, out, use_simd);
}

#[inline]
fn quantize_row_q8_k_with(x: &[f32], out: &mut [BlockQ8K], use_simd: bool) {
    #[cfg(target_arch = "x86_64")]
    if use_simd {
        // SAFETY: `use_simd` is only true after `x86_avx2_fma_supported()`.
        unsafe { quantize_row_q8_k_avx2(x, out) };
        return;
    }
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    if use_simd {
        // SAFETY: NEON is statically enabled by `target_feature = "neon"`.
        unsafe { quantize_row_q8_k_neon(x, out) };
        return;
    }
    let _ = use_simd;
    quantize_row_q8_k_scalar(x, out);
}

fn quantize_row_q8_k_scalar(x: &[f32], out: &mut [BlockQ8K]) {
    let blocks = x.len() / 256;
    for (b, dst) in out.iter_mut().enumerate().take(blocks) {
        let xb = &x[b * 256..(b + 1) * 256];
        let mut amax = 0.0f32;
        let mut max = 0.0f32;
        for &v in xb {
            let a = v.abs();
            if a > amax {
                amax = a;
                max = v;
            }
        }
        if amax == 0.0 {
            *dst = BlockQ8K::ZERO;
            continue;
        }
        let iscale = -127.0f32 / max;
        dst.d = 1.0f32 / iscale;
        for (g, bsum) in dst.bsums.iter_mut().enumerate() {
            let mut sum = 0i32;
            for l in 0..16 {
                let idx = g * 16 + l;
                let q = round_ties_even_small(iscale * xb[idx]).clamp(-127, 127) as i8;
                dst.qs[idx] = q;
                sum += q as i32;
            }
            *bsum = sum as i16;
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn quantize_row_q8_k_avx2(x: &[f32], out: &mut [BlockQ8K]) {
    use core::arch::x86_64::*;
    let blocks = x.len() / 256;
    let ones16 = _mm_set1_epi16(1);
    let vmin = _mm256_set1_epi32(-127);
    let vmax = _mm256_set1_epi32(127);
    for (b, dst) in out.iter_mut().enumerate().take(blocks) {
        let xb = &x[b * 256..(b + 1) * 256];
        let mut amax = 0.0f32;
        let mut max = 0.0f32;
        for &v in xb {
            let a = v.abs();
            if a > amax {
                amax = a;
                max = v;
            }
        }
        if amax == 0.0 {
            *dst = BlockQ8K::ZERO;
            continue;
        }
        let iscale = -127.0f32 / max;
        let vscale = _mm256_set1_ps(iscale);
        dst.d = 1.0f32 / iscale;
        let px = xb.as_ptr();
        let pqs = dst.qs.as_mut_ptr();
        for (g, bsum) in dst.bsums.iter_mut().enumerate() {
            let v0 = unsafe { _mm256_loadu_ps(px.add(g * 16)) };
            let v1 = unsafe { _mm256_loadu_ps(px.add(g * 16 + 8)) };
            let q0 = _mm256_min_epi32(
                _mm256_max_epi32(_mm256_cvtps_epi32(_mm256_mul_ps(v0, vscale)), vmin),
                vmax,
            );
            let q1 = _mm256_min_epi32(
                _mm256_max_epi32(_mm256_cvtps_epi32(_mm256_mul_ps(v1, vscale)), vmin),
                vmax,
            );
            let p16_0 = _mm_packs_epi32(
                _mm256_castsi256_si128(q0),
                _mm256_extracti128_si256::<1>(q0),
            );
            let p16_1 = _mm_packs_epi32(
                _mm256_castsi256_si128(q1),
                _mm256_extracti128_si256::<1>(q1),
            );
            let p8 = _mm_packs_epi16(p16_0, p16_1);
            unsafe { _mm_storeu_si128(pqs.add(g * 16) as *mut __m128i, p8) };
            let s16 = _mm_add_epi16(p16_0, p16_1);
            let s32 = _mm_madd_epi16(s16, ones16);
            let s2 = _mm_add_epi32(s32, _mm_shuffle_epi32::<0x4E>(s32));
            let s1 = _mm_add_epi32(s2, _mm_shuffle_epi32::<0xB1>(s2));
            *bsum = _mm_cvtsi128_si32(s1) as i16;
        }
    }
}

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[target_feature(enable = "neon")]
unsafe fn quantize_row_q8_k_neon(x: &[f32], out: &mut [BlockQ8K]) {
    use core::arch::aarch64::*;
    let blocks = x.len() / 256;
    let vmin = vdupq_n_s8(-127);
    let vmax = vdupq_n_s8(127);
    for (b, dst) in out.iter_mut().enumerate().take(blocks) {
        let xb = &x[b * 256..(b + 1) * 256];
        let mut amax = 0.0f32;
        let mut max = 0.0f32;
        for &v in xb {
            let a = v.abs();
            if a > amax {
                amax = a;
                max = v;
            }
        }
        if amax == 0.0 {
            *dst = BlockQ8K::ZERO;
            continue;
        }
        let iscale = -127.0f32 / max;
        let vscale = vdupq_n_f32(iscale);
        dst.d = 1.0f32 / iscale;
        let px = xb.as_ptr();
        let pqs = dst.qs.as_mut_ptr();
        for (g, bsum) in dst.bsums.iter_mut().enumerate() {
            let v0 = unsafe { vld1q_f32(px.add(g * 16)) };
            let v1 = unsafe { vld1q_f32(px.add(g * 16 + 4)) };
            let v2 = unsafe { vld1q_f32(px.add(g * 16 + 8)) };
            let v3 = unsafe { vld1q_f32(px.add(g * 16 + 12)) };
            let q0 = vcvtnq_s32_f32(vmulq_f32(v0, vscale));
            let q1 = vcvtnq_s32_f32(vmulq_f32(v1, vscale));
            let q2 = vcvtnq_s32_f32(vmulq_f32(v2, vscale));
            let q3 = vcvtnq_s32_f32(vmulq_f32(v3, vscale));
            let p16_0 = vcombine_s16(vqmovn_s32(q0), vqmovn_s32(q1));
            let p16_1 = vcombine_s16(vqmovn_s32(q2), vqmovn_s32(q3));
            let q8 = vminq_s8(vmaxq_s8(vcombine_s8(vqmovn_s16(p16_0), vqmovn_s16(p16_1)), vmin), vmax);
            unsafe { vst1q_s8(pqs.add(g * 16), q8) };
            *bsum = vaddlvq_s8(q8);
        }
    }
}

/// Unpack the 12-byte `Q4_K` scale/min header into `(scales[8], mins[8])`.
#[inline]
fn unpack_q4_k_scales_mins(raw: &[u8]) -> ([u8; 8], [u8; 8]) {
    const KMASK1: u32 = 0x3f3f_3f3f;
    const KMASK2: u32 = 0x0f0f_0f0f;
    const KMASK3: u32 = 0x0303_0303;
    let u0 = u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]);
    let u1 = u32::from_le_bytes([raw[4], raw[5], raw[6], raw[7]]);
    let u2 = u32::from_le_bytes([raw[8], raw[9], raw[10], raw[11]]);
    let m_hi = ((u2 >> 4) & KMASK2) | (((u1 >> 6) & KMASK3) << 4);
    let m_lo = u1 & KMASK1;
    let s_hi = (u2 & KMASK2) | (((u0 >> 6) & KMASK3) << 4);
    let s_lo = u0 & KMASK1;
    let sl = s_lo.to_le_bytes();
    let sh = s_hi.to_le_bytes();
    let ml = m_lo.to_le_bytes();
    let mh = m_hi.to_le_bytes();
    (
        [sl[0], sl[1], sl[2], sl[3], sh[0], sh[1], sh[2], sh[3]],
        [ml[0], ml[1], ml[2], ml[3], mh[0], mh[1], mh[2], mh[3]],
    )
}

/// Dot product of one `Q4_K` weight row (144-byte super-blocks) with one
/// `Q8_K`-quantized activation row, matching `ggml_vec_dot_q4_K_q8_K`.
pub fn vec_dot_q4_k_q8_k(w_row: &[u8], a_row: &[BlockQ8K], backend: KernelBackend) -> f32 {
    debug_assert!(w_row.len().is_multiple_of(144));
    debug_assert_eq!(w_row.len() / 144, a_row.len());
    let use_simd = matches!(backend, KernelBackend::Simd) && KernelBackend::simd_available();
    dot_q4_k_q8_k(w_row, a_row, use_simd)
}

#[inline]
fn dot_q4_k_q8_k(w_row: &[u8], a_row: &[BlockQ8K], use_simd: bool) -> f32 {
    #[cfg(target_arch = "x86_64")]
    if use_simd {
        // SAFETY: `use_simd` is only true after `x86_avx2_fma_supported()`.
        return unsafe { dot_q4_k_q8_k_avx2(w_row, a_row) };
    }
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    if use_simd {
        // SAFETY: NEON is statically enabled by `target_feature = "neon"`.
        if neon_dotprod_available() {
            // SAFETY: the CPU reported the DotProd extension (or it is enabled
            // at compile time).
            return unsafe { dot_q4_k_q8_k_neon_dotprod(w_row, a_row) };
        }
        return unsafe { dot_q4_k_q8_k_neon(w_row, a_row) };
    }
    let _ = use_simd;
    dot_q4_k_q8_k_scalar(w_row, a_row)
}

#[inline]
fn dot_q4_k_rows(
    data: &[u8],
    row_bytes: usize,
    row_start: usize,
    out_slice: &mut [f32],
    q8_x: &[BlockQ8K],
    use_simd: bool,
) {
    #[cfg(target_arch = "x86_64")]
    if use_simd {
        let nrows = out_slice.len();
        let mut i = 0usize;
        while i < nrows {
            let r = row_start + i;
            let left = nrows - i;
            // SAFETY: `use_simd` is only true after `x86_avx2_fma_supported()`.
            unsafe {
                if left >= 4 {
                    let rows = &data[r * row_bytes..(r + 4) * row_bytes];
                    let o = dot_q4_k_q8_k_avx2_rows4(rows, row_bytes, q8_x);
                    out_slice[i..i + 4].copy_from_slice(&o);
                    i += 4;
                } else if left >= 2 {
                    let rows = &data[r * row_bytes..(r + 2) * row_bytes];
                    let o = dot_q4_k_q8_k_avx2_rows2(rows, row_bytes, q8_x);
                    out_slice[i..i + 2].copy_from_slice(&o);
                    i += 2;
                } else {
                    let row = &data[r * row_bytes..(r + 1) * row_bytes];
                    out_slice[i] = dot_q4_k_q8_k_avx2(row, q8_x);
                    i += 1;
                }
            }
        }
        return;
    }
    for (i, slot) in out_slice.iter_mut().enumerate() {
        let r = row_start + i;
        let row = &data[r * row_bytes..(r + 1) * row_bytes];
        *slot = dot_q4_k_q8_k(row, q8_x, use_simd);
    }
}

fn dot_q4_k_q8_k_scalar(w_row: &[u8], a_row: &[BlockQ8K]) -> f32 {
    let mut total = 0.0f32;
    for (b, ab) in a_row.iter().enumerate() {
        let blk = &w_row[b * 144..(b + 1) * 144];
        let dw = f16_to_f32(u16::from_le_bytes([blk[0], blk[1]]));
        let dmin = f16_to_f32(u16::from_le_bytes([blk[2], blk[3]]));
        let (scales, mins) = unpack_q4_k_scales_mins(&blk[4..16]);
        let qs = &blk[16..144];

        let mut sum_m = 0i32;
        for g in 0..16 {
            sum_m += (ab.bsums[g] as i32) * (mins[g / 2] as i32);
        }

        let mut sum_q = 0i32;
        for chunk in 0..4 {
            let q4 = &qs[chunk * 32..(chunk + 1) * 32];
            let q8_lo = &ab.qs[chunk * 64..chunk * 64 + 32];
            let q8_hi = &ab.qs[chunk * 64 + 32..chunk * 64 + 64];
            let mut s_lo = 0i32;
            let mut s_hi = 0i32;
            for l in 0..32 {
                let byte = q4[l];
                s_lo += ((byte & 0x0F) as i32) * (q8_lo[l] as i32);
                s_hi += ((byte >> 4) as i32) * (q8_hi[l] as i32);
            }
            sum_q += (scales[2 * chunk] as i32) * s_lo + (scales[2 * chunk + 1] as i32) * s_hi;
        }

        let da = ab.d;
        total = fma_f32(sum_q as f32, dw * da, total);
        total = fma_f32(-(sum_m as f32), dmin * da, total);
    }
    total
}

/// Dot product of one `Q6_K` weight row (210-byte super-blocks) with one
/// `Q8_K`-quantized activation row, matching `ggml_vec_dot_q6_K_q8_K`.
pub fn vec_dot_q6_k_q8_k(w_row: &[u8], a_row: &[BlockQ8K], backend: KernelBackend) -> f32 {
    debug_assert!(w_row.len().is_multiple_of(210));
    debug_assert_eq!(w_row.len() / 210, a_row.len());
    let use_simd = matches!(backend, KernelBackend::Simd) && KernelBackend::simd_available();
    dot_q6_k_q8_k(w_row, a_row, use_simd)
}

#[inline]
fn dot_q6_k_q8_k(w_row: &[u8], a_row: &[BlockQ8K], use_simd: bool) -> f32 {
    #[cfg(target_arch = "x86_64")]
    if use_simd {
        // SAFETY: `use_simd` is only true after `x86_avx2_fma_supported()`.
        return unsafe { dot_q6_k_q8_k_avx2(w_row, a_row) };
    }
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    if use_simd {
        // SAFETY: NEON is statically enabled by `target_feature = "neon"`.
        if neon_dotprod_available() {
            // SAFETY: the CPU reported the DotProd extension (or it is enabled
            // at compile time).
            return unsafe { dot_q6_k_q8_k_neon_dotprod(w_row, a_row) };
        }
        return unsafe { dot_q6_k_q8_k_neon(w_row, a_row) };
    }
    let _ = use_simd;
    dot_q6_k_q8_k_scalar(w_row, a_row)
}

#[inline]
fn dot_q6_k_rows(
    data: &[u8],
    row_bytes: usize,
    row_start: usize,
    out_slice: &mut [f32],
    q8_x: &[BlockQ8K],
    use_simd: bool,
) {
    #[cfg(target_arch = "x86_64")]
    if use_simd {
        let nrows = out_slice.len();
        let mut i = 0usize;
        while i < nrows {
            let r = row_start + i;
            let left = nrows - i;
            // SAFETY: `use_simd` is only true after `x86_avx2_fma_supported()`.
            unsafe {
                if left >= 4 {
                    let rows = &data[r * row_bytes..(r + 4) * row_bytes];
                    let o = dot_q6_k_q8_k_avx2_rows4(rows, row_bytes, q8_x);
                    out_slice[i..i + 4].copy_from_slice(&o);
                    i += 4;
                } else if left >= 2 {
                    let rows = &data[r * row_bytes..(r + 2) * row_bytes];
                    let o = dot_q6_k_q8_k_avx2_rows2(rows, row_bytes, q8_x);
                    out_slice[i..i + 2].copy_from_slice(&o);
                    i += 2;
                } else {
                    let row = &data[r * row_bytes..(r + 1) * row_bytes];
                    out_slice[i] = dot_q6_k_q8_k_avx2(row, q8_x);
                    i += 1;
                }
            }
        }
        return;
    }
    for (i, slot) in out_slice.iter_mut().enumerate() {
        let r = row_start + i;
        let row = &data[r * row_bytes..(r + 1) * row_bytes];
        *slot = dot_q6_k_q8_k(row, q8_x, use_simd);
    }
}

fn dot_q6_k_q8_k_scalar(w_row: &[u8], a_row: &[BlockQ8K]) -> f32 {
    let mut total = 0.0f32;
    for (b, ab) in a_row.iter().enumerate() {
        let blk = &w_row[b * 210..(b + 1) * 210];
        let ql = &blk[0..128];
        let qh = &blk[128..192];
        let scales = &blk[192..208];
        let dw = f16_to_f32(u16::from_le_bytes([blk[208], blk[209]]));

        let mut sum_bias = 0i32;
        for g in 0..16 {
            sum_bias += (scales[g] as i8 as i32) * (ab.bsums[g] as i32);
        }

        let mut sumi = 0i32;
        for half in 0..2 {
            let ql_h = &ql[half * 64..(half + 1) * 64];
            let qh_h = &qh[half * 32..(half + 1) * 32];
            let sc_h = &scales[half * 8..(half + 1) * 8];
            let q8_h = &ab.qs[half * 128..(half + 1) * 128];
            for is in 0..2 {
                let off = is * 16;
                let mut s1 = 0i32;
                let mut s2 = 0i32;
                let mut s3 = 0i32;
                let mut s4 = 0i32;
                for l in off..(off + 16) {
                    let qh_b = qh_h[l];
                    let q1 = ((ql_h[l] & 0x0F) | ((qh_b & 3) << 4)) as i32;
                    let q2 = ((ql_h[l + 32] & 0x0F) | (((qh_b >> 2) & 3) << 4)) as i32;
                    let q3 = ((ql_h[l] >> 4) | (((qh_b >> 4) & 3) << 4)) as i32;
                    let q4 = ((ql_h[l + 32] >> 4) | (((qh_b >> 6) & 3) << 4)) as i32;
                    s1 += q1 * (q8_h[l] as i32);
                    s2 += q2 * (q8_h[l + 32] as i32);
                    s3 += q3 * (q8_h[l + 64] as i32);
                    s4 += q4 * (q8_h[l + 96] as i32);
                }
                sumi += (sc_h[is] as i8 as i32) * s1
                    + (sc_h[is + 2] as i8 as i32) * s2
                    + (sc_h[is + 4] as i8 as i32) * s3
                    + (sc_h[is + 6] as i8 as i32) * s4;
            }
        }
        sumi -= sum_bias << 5;
        total = fma_f32(sumi as f32, dw * ab.d, total);
    }
    total
}

#[cfg(target_arch = "x86_64")]
static K4_SCALE_SHUFFLE: [[u8; 32]; 8] = [
    [0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1],
    [2, 3, 2, 3, 2, 3, 2, 3, 2, 3, 2, 3, 2, 3, 2, 3, 2, 3, 2, 3, 2, 3, 2, 3, 2, 3, 2, 3, 2, 3, 2, 3],
    [4, 5, 4, 5, 4, 5, 4, 5, 4, 5, 4, 5, 4, 5, 4, 5, 4, 5, 4, 5, 4, 5, 4, 5, 4, 5, 4, 5, 4, 5, 4, 5],
    [6, 7, 6, 7, 6, 7, 6, 7, 6, 7, 6, 7, 6, 7, 6, 7, 6, 7, 6, 7, 6, 7, 6, 7, 6, 7, 6, 7, 6, 7, 6, 7],
    [8, 9, 8, 9, 8, 9, 8, 9, 8, 9, 8, 9, 8, 9, 8, 9, 8, 9, 8, 9, 8, 9, 8, 9, 8, 9, 8, 9, 8, 9, 8, 9],
    [10, 11, 10, 11, 10, 11, 10, 11, 10, 11, 10, 11, 10, 11, 10, 11, 10, 11, 10, 11, 10, 11, 10, 11, 10, 11, 10, 11, 10, 11, 10, 11],
    [12, 13, 12, 13, 12, 13, 12, 13, 12, 13, 12, 13, 12, 13, 12, 13, 12, 13, 12, 13, 12, 13, 12, 13, 12, 13, 12, 13, 12, 13, 12, 13],
    [14, 15, 14, 15, 14, 15, 14, 15, 14, 15, 14, 15, 14, 15, 14, 15, 14, 15, 14, 15, 14, 15, 14, 15, 14, 15, 14, 15, 14, 15, 14, 15],
];

#[cfg(target_arch = "x86_64")]
static K6_SCALE_SHUFFLE: [[u8; 16]; 8] = [
    [0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 1, 1, 1, 1],
    [2, 2, 2, 2, 2, 2, 2, 2, 3, 3, 3, 3, 3, 3, 3, 3],
    [4, 4, 4, 4, 4, 4, 4, 4, 5, 5, 5, 5, 5, 5, 5, 5],
    [6, 6, 6, 6, 6, 6, 6, 6, 7, 7, 7, 7, 7, 7, 7, 7],
    [8, 8, 8, 8, 8, 8, 8, 8, 9, 9, 9, 9, 9, 9, 9, 9],
    [10, 10, 10, 10, 10, 10, 10, 10, 11, 11, 11, 11, 11, 11, 11, 11],
    [12, 12, 12, 12, 12, 12, 12, 12, 13, 13, 13, 13, 13, 13, 13, 13],
    [14, 14, 14, 14, 14, 14, 14, 14, 15, 15, 15, 15, 15, 15, 15, 15],
];

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline]
unsafe fn hsum256_epi32(v: core::arch::x86_64::__m256i) -> i32 {
    use core::arch::x86_64::*;
    let lo = _mm256_castsi256_si128(v);
    let hi = _mm256_extracti128_si256::<1>(v);
    let s4 = _mm_add_epi32(lo, hi);
    let s2 = _mm_add_epi32(s4, _mm_shuffle_epi32::<0x4E>(s4));
    let s1 = _mm_add_epi32(s2, _mm_shuffle_epi32::<0xB1>(s2));
    _mm_cvtsi128_si32(s1)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
#[inline]
unsafe fn block_sumi_q4_k_avx2(wb: *const u8, ab: &BlockQ8K) -> (i32, i32) {
    use core::arch::x86_64::*;
    const KMASK1: u32 = 0x3f3f_3f3f;
    const KMASK2: u32 = 0x0f0f_0f0f;
    const KMASK3: u32 = 0x0303_0303;
    let sp = unsafe { wb.add(4) };
    let u0 = u32::from_le_bytes(unsafe { [*sp, *sp.add(1), *sp.add(2), *sp.add(3)] });
    let u1 = u32::from_le_bytes(unsafe { [*sp.add(4), *sp.add(5), *sp.add(6), *sp.add(7)] });
    let u2 = u32::from_le_bytes(unsafe { [*sp.add(8), *sp.add(9), *sp.add(10), *sp.add(11)] });
    let utmp3 = ((u2 >> 4) & KMASK2) | (((u1 >> 6) & KMASK3) << 4);
    let utmp2 = u1 & KMASK1;
    let utmp1 = (u2 & KMASK2) | (((u0 >> 6) & KMASK3) << 4);
    let utmp0 = u0 & KMASK1;

    let mins_and_scales = _mm256_cvtepu8_epi16(_mm_set_epi32(
        utmp3 as i32,
        utmp2 as i32,
        utmp1 as i32,
        utmp0 as i32,
    ));
    let q8sums = unsafe { _mm256_loadu_si256(ab.bsums.as_ptr() as *const __m256i) };
    let q8s = _mm_hadd_epi16(
        _mm256_castsi256_si128(q8sums),
        _mm256_extracti128_si256::<1>(q8sums),
    );
    let prod = _mm_madd_epi16(_mm256_extracti128_si256::<1>(mins_and_scales), q8s);
    let p2 = _mm_add_epi32(prod, _mm_shuffle_epi32::<0x4E>(prod));
    let p1 = _mm_add_epi32(p2, _mm_shuffle_epi32::<0xB1>(p2));
    let sum_m = _mm_cvtsi128_si32(p1);

    let sc128 = _mm256_castsi256_si128(mins_and_scales);
    let scales = _mm256_set_m128i(sc128, sc128);
    let m4 = _mm256_set1_epi8(0x0F);
    let mut sumi = _mm256_setzero_si256();
    let q4_base = unsafe { wb.add(16) };
    let q8_base = ab.qs.as_ptr();
    for j in 0..4 {
        let scale_l = _mm256_shuffle_epi8(
            scales,
            unsafe { _mm256_loadu_si256(K4_SCALE_SHUFFLE[2 * j].as_ptr() as *const __m256i) },
        );
        let scale_h = _mm256_shuffle_epi8(
            scales,
            unsafe { _mm256_loadu_si256(K4_SCALE_SHUFFLE[2 * j + 1].as_ptr() as *const __m256i) },
        );
        let q4bits = unsafe { _mm256_loadu_si256(q4_base.add(j * 32) as *const __m256i) };
        let q4l = _mm256_and_si256(q4bits, m4);
        let q4h = _mm256_and_si256(_mm256_srli_epi16::<4>(q4bits), m4);
        let q8l = unsafe { _mm256_loadu_si256(q8_base.add(j * 64) as *const __m256i) };
        let q8h = unsafe { _mm256_loadu_si256(q8_base.add(j * 64 + 32) as *const __m256i) };
        let p16l = _mm256_madd_epi16(scale_l, _mm256_maddubs_epi16(q4l, q8l));
        let p16h = _mm256_madd_epi16(scale_h, _mm256_maddubs_epi16(q4h, q8h));
        sumi = _mm256_add_epi32(sumi, _mm256_add_epi32(p16l, p16h));
    }
    let sum_q = unsafe { hsum256_epi32(sumi) };
    (sum_q, sum_m)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn dot_q4_k_q8_k_avx2(w_row: &[u8], a_row: &[BlockQ8K]) -> f32 {
    let pw = w_row.as_ptr();
    let mut total = 0.0f32;
    for (b, ab) in a_row.iter().enumerate() {
        let wb = unsafe { pw.add(b * 144) };
        let dw = unsafe { block_scale_at(wb) };
        let dmin = unsafe { block_scale_at(wb.add(2)) };
        let da = ab.d;
        let (sum_q, sum_m) = unsafe { block_sumi_q4_k_avx2(wb, ab) };
        total = unsafe { fma_block_avx2(sum_q, dw, da, total) };
        total = unsafe { fma_block_avx2(-sum_m, dmin, da, total) };
    }
    total
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn dot_q4_k_q8_k_avx2_rows2(rows: &[u8], row_bytes: usize, a_row: &[BlockQ8K]) -> [f32; 2] {
    let pr = rows.as_ptr();
    let p0 = pr;
    let p1 = unsafe { pr.add(row_bytes) };
    let mut t0 = 0.0f32;
    let mut t1 = 0.0f32;
    for (b, ab) in a_row.iter().enumerate() {
        let da = ab.d;
        let wb0 = unsafe { p0.add(b * 144) };
        let (sq0, sm0) = unsafe { block_sumi_q4_k_avx2(wb0, ab) };
        t0 = unsafe { fma_block_avx2(sq0, block_scale_at(wb0), da, t0) };
        t0 = unsafe { fma_block_avx2(-sm0, block_scale_at(wb0.add(2)), da, t0) };
        let wb1 = unsafe { p1.add(b * 144) };
        let (sq1, sm1) = unsafe { block_sumi_q4_k_avx2(wb1, ab) };
        t1 = unsafe { fma_block_avx2(sq1, block_scale_at(wb1), da, t1) };
        t1 = unsafe { fma_block_avx2(-sm1, block_scale_at(wb1.add(2)), da, t1) };
    }
    [t0, t1]
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn dot_q4_k_q8_k_avx2_rows4(rows: &[u8], row_bytes: usize, a_row: &[BlockQ8K]) -> [f32; 4] {
    let pr = rows.as_ptr();
    let p0 = pr;
    let p1 = unsafe { pr.add(row_bytes) };
    let p2 = unsafe { pr.add(row_bytes * 2) };
    let p3 = unsafe { pr.add(row_bytes * 3) };
    let mut t0 = 0.0f32;
    let mut t1 = 0.0f32;
    let mut t2 = 0.0f32;
    let mut t3 = 0.0f32;
    for (b, ab) in a_row.iter().enumerate() {
        let da = ab.d;
        let wb0 = unsafe { p0.add(b * 144) };
        let (sq0, sm0) = unsafe { block_sumi_q4_k_avx2(wb0, ab) };
        t0 = unsafe { fma_block_avx2(sq0, block_scale_at(wb0), da, t0) };
        t0 = unsafe { fma_block_avx2(-sm0, block_scale_at(wb0.add(2)), da, t0) };
        let wb1 = unsafe { p1.add(b * 144) };
        let (sq1, sm1) = unsafe { block_sumi_q4_k_avx2(wb1, ab) };
        t1 = unsafe { fma_block_avx2(sq1, block_scale_at(wb1), da, t1) };
        t1 = unsafe { fma_block_avx2(-sm1, block_scale_at(wb1.add(2)), da, t1) };
        let wb2 = unsafe { p2.add(b * 144) };
        let (sq2, sm2) = unsafe { block_sumi_q4_k_avx2(wb2, ab) };
        t2 = unsafe { fma_block_avx2(sq2, block_scale_at(wb2), da, t2) };
        t2 = unsafe { fma_block_avx2(-sm2, block_scale_at(wb2.add(2)), da, t2) };
        let wb3 = unsafe { p3.add(b * 144) };
        let (sq3, sm3) = unsafe { block_sumi_q4_k_avx2(wb3, ab) };
        t3 = unsafe { fma_block_avx2(sq3, block_scale_at(wb3), da, t3) };
        t3 = unsafe { fma_block_avx2(-sm3, block_scale_at(wb3.add(2)), da, t3) };
    }
    [t0, t1, t2, t3]
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
#[inline]
unsafe fn block_sumi_q6_k_avx2(wb: *const u8, ab: &BlockQ8K) -> i32 {
    use core::arch::x86_64::*;
    let m3 = _mm256_set1_epi8(3);
    let m12 = _mm256_set1_epi8(12);
    let m15 = _mm256_set1_epi8(15);
    let m48 = _mm256_set1_epi8(48);
    let m192 = _mm256_set1_epi8(-64);

    let q8sums = unsafe { _mm256_loadu_si256(ab.bsums.as_ptr() as *const __m256i) };
    let scales = unsafe { _mm_loadu_si128(wb.add(192) as *const __m128i) };
    let scales_16 = _mm256_cvtepi8_epi16(scales);
    let q8sclsub = _mm256_slli_epi32::<5>(_mm256_madd_epi16(q8sums, scales_16));

    let mut sumi = _mm256_setzero_si256();
    let ql_base = wb;
    let qh_base = unsafe { wb.add(128) };
    let q8_base = ab.qs.as_ptr();
    for j in 0..2 {
        let q4bits1 = unsafe { _mm256_loadu_si256(ql_base.add(j * 64) as *const __m256i) };
        let q4bits2 = unsafe { _mm256_loadu_si256(ql_base.add(j * 64 + 32) as *const __m256i) };
        let q4bitsh = unsafe { _mm256_loadu_si256(qh_base.add(j * 32) as *const __m256i) };

        let q4h_0 = _mm256_slli_epi16::<4>(_mm256_and_si256(q4bitsh, m3));
        let q4h_1 = _mm256_slli_epi16::<2>(_mm256_and_si256(q4bitsh, m12));
        let q4h_2 = _mm256_and_si256(q4bitsh, m48);
        let q4h_3 = _mm256_srli_epi16::<2>(_mm256_and_si256(q4bitsh, m192));

        let q4_0 = _mm256_or_si256(_mm256_and_si256(q4bits1, m15), q4h_0);
        let q4_1 = _mm256_or_si256(_mm256_and_si256(q4bits2, m15), q4h_1);
        let q4_2 = _mm256_or_si256(_mm256_and_si256(_mm256_srli_epi16::<4>(q4bits1), m15), q4h_2);
        let q4_3 = _mm256_or_si256(_mm256_and_si256(_mm256_srli_epi16::<4>(q4bits2), m15), q4h_3);

        let q8_0 = unsafe { _mm256_loadu_si256(q8_base.add(j * 128) as *const __m256i) };
        let q8_1 = unsafe { _mm256_loadu_si256(q8_base.add(j * 128 + 32) as *const __m256i) };
        let q8_2 = unsafe { _mm256_loadu_si256(q8_base.add(j * 128 + 64) as *const __m256i) };
        let q8_3 = unsafe { _mm256_loadu_si256(q8_base.add(j * 128 + 96) as *const __m256i) };

        let p16_0 = _mm256_maddubs_epi16(q4_0, q8_0);
        let p16_1 = _mm256_maddubs_epi16(q4_1, q8_1);
        let p16_2 = _mm256_maddubs_epi16(q4_2, q8_2);
        let p16_3 = _mm256_maddubs_epi16(q4_3, q8_3);

        let is = j * 4;
        let sc0 = _mm_shuffle_epi8(
            scales,
            unsafe { _mm_loadu_si128(K6_SCALE_SHUFFLE[is].as_ptr() as *const __m128i) },
        );
        let sc1 = _mm_shuffle_epi8(
            scales,
            unsafe { _mm_loadu_si128(K6_SCALE_SHUFFLE[is + 1].as_ptr() as *const __m128i) },
        );
        let sc2 = _mm_shuffle_epi8(
            scales,
            unsafe { _mm_loadu_si128(K6_SCALE_SHUFFLE[is + 2].as_ptr() as *const __m128i) },
        );
        let sc3 = _mm_shuffle_epi8(
            scales,
            unsafe { _mm_loadu_si128(K6_SCALE_SHUFFLE[is + 3].as_ptr() as *const __m128i) },
        );

        let p32_0 = _mm256_madd_epi16(_mm256_cvtepi8_epi16(sc0), p16_0);
        let p32_1 = _mm256_madd_epi16(_mm256_cvtepi8_epi16(sc1), p16_1);
        let p32_2 = _mm256_madd_epi16(_mm256_cvtepi8_epi16(sc2), p16_2);
        let p32_3 = _mm256_madd_epi16(_mm256_cvtepi8_epi16(sc3), p16_3);

        sumi = _mm256_add_epi32(sumi, _mm256_add_epi32(p32_0, p32_1));
        sumi = _mm256_add_epi32(sumi, _mm256_add_epi32(p32_2, p32_3));
    }
    sumi = _mm256_sub_epi32(sumi, q8sclsub);
    unsafe { hsum256_epi32(sumi) }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn dot_q6_k_q8_k_avx2(w_row: &[u8], a_row: &[BlockQ8K]) -> f32 {
    let pw = w_row.as_ptr();
    let mut total = 0.0f32;
    for (b, ab) in a_row.iter().enumerate() {
        let wb = unsafe { pw.add(b * 210) };
        let sumi = unsafe { block_sumi_q6_k_avx2(wb, ab) };
        total = unsafe { fma_block_avx2(sumi, block_scale_at(wb.add(208)), ab.d, total) };
    }
    total
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn dot_q6_k_q8_k_avx2_rows2(rows: &[u8], row_bytes: usize, a_row: &[BlockQ8K]) -> [f32; 2] {
    let pr = rows.as_ptr();
    let p0 = pr;
    let p1 = unsafe { pr.add(row_bytes) };
    let mut t0 = 0.0f32;
    let mut t1 = 0.0f32;
    for (b, ab) in a_row.iter().enumerate() {
        let da = ab.d;
        let wb0 = unsafe { p0.add(b * 210) };
        let s0 = unsafe { block_sumi_q6_k_avx2(wb0, ab) };
        t0 = unsafe { fma_block_avx2(s0, block_scale_at(wb0.add(208)), da, t0) };
        let wb1 = unsafe { p1.add(b * 210) };
        let s1 = unsafe { block_sumi_q6_k_avx2(wb1, ab) };
        t1 = unsafe { fma_block_avx2(s1, block_scale_at(wb1.add(208)), da, t1) };
    }
    [t0, t1]
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn dot_q6_k_q8_k_avx2_rows4(rows: &[u8], row_bytes: usize, a_row: &[BlockQ8K]) -> [f32; 4] {
    let pr = rows.as_ptr();
    let p0 = pr;
    let p1 = unsafe { pr.add(row_bytes) };
    let p2 = unsafe { pr.add(row_bytes * 2) };
    let p3 = unsafe { pr.add(row_bytes * 3) };
    let mut t0 = 0.0f32;
    let mut t1 = 0.0f32;
    let mut t2 = 0.0f32;
    let mut t3 = 0.0f32;
    for (b, ab) in a_row.iter().enumerate() {
        let da = ab.d;
        let wb0 = unsafe { p0.add(b * 210) };
        let s0 = unsafe { block_sumi_q6_k_avx2(wb0, ab) };
        t0 = unsafe { fma_block_avx2(s0, block_scale_at(wb0.add(208)), da, t0) };
        let wb1 = unsafe { p1.add(b * 210) };
        let s1 = unsafe { block_sumi_q6_k_avx2(wb1, ab) };
        t1 = unsafe { fma_block_avx2(s1, block_scale_at(wb1.add(208)), da, t1) };
        let wb2 = unsafe { p2.add(b * 210) };
        let s2 = unsafe { block_sumi_q6_k_avx2(wb2, ab) };
        t2 = unsafe { fma_block_avx2(s2, block_scale_at(wb2.add(208)), da, t2) };
        let wb3 = unsafe { p3.add(b * 210) };
        let s3 = unsafe { block_sumi_q6_k_avx2(wb3, ab) };
        t3 = unsafe { fma_block_avx2(s3, block_scale_at(wb3.add(208)), da, t3) };
    }
    [t0, t1, t2, t3]
}

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[target_feature(enable = "neon")]
#[inline]
unsafe fn neon_dot16_s8(w: core::arch::aarch64::int8x16_t, a: core::arch::aarch64::int8x16_t) -> i32 {
    use core::arch::aarch64::*;
    let p0 = vmull_s8(vget_low_s8(w), vget_low_s8(a));
    let p1 = vmull_s8(vget_high_s8(w), vget_high_s8(a));
    let acc = vpadalq_s16(vpaddlq_s16(p0), p1);
    vaddvq_s32(acc)
}

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[target_feature(enable = "neon")]
#[inline]
unsafe fn neon_sdot16_s8(w: core::arch::aarch64::int8x16_t, a: core::arch::aarch64::int8x16_t) -> i32 {
    use core::arch::aarch64::*;
    let mut acc = vdupq_n_s32(0);
    // SAFETY: callers only reach this helper after `neon_dotprod_available`
    // confirmed DotProd support.
    unsafe {
        core::arch::asm!(
            ".arch_extension dotprod",
            "sdot {acc:v}.4s, {w:v}.16b, {a:v}.16b",
            acc = inout(vreg) acc,
            w = in(vreg) w,
            a = in(vreg) a,
            options(pure, nomem, nostack),
        );
    }
    vaddvq_s32(acc)
}

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[target_feature(enable = "neon")]
unsafe fn dot_q4_k_q8_k_neon(w_row: &[u8], a_row: &[BlockQ8K]) -> f32 {
    use core::arch::aarch64::*;
    let pw = w_row.as_ptr();
    let m4 = vdupq_n_u8(0x0F);
    let mut total = 0.0f32;
    for (b, ab) in a_row.iter().enumerate() {
        let blk = &w_row[b * 144..(b + 1) * 144];
        let dw = f16_to_f32(u16::from_le_bytes([blk[0], blk[1]]));
        let dmin = f16_to_f32(u16::from_le_bytes([blk[2], blk[3]]));
        let (scales, mins) = unpack_q4_k_scales_mins(&blk[4..16]);
        let mut sum_m = 0i32;
        for g in 0..16 {
            sum_m += (ab.bsums[g] as i32) * (mins[g / 2] as i32);
        }
        let q4_base = unsafe { pw.add(b * 144 + 16) };
        let q8_base = ab.qs.as_ptr();
        let mut sum_q = 0i32;
        for chunk in 0..4 {
            let raw0 = unsafe { vld1q_u8(q4_base.add(chunk * 32)) };
            let raw1 = unsafe { vld1q_u8(q4_base.add(chunk * 32 + 16)) };
            let w_lo0 = vreinterpretq_s8_u8(vandq_u8(raw0, m4));
            let w_lo1 = vreinterpretq_s8_u8(vandq_u8(raw1, m4));
            let w_hi0 = vreinterpretq_s8_u8(vshrq_n_u8(raw0, 4));
            let w_hi1 = vreinterpretq_s8_u8(vshrq_n_u8(raw1, 4));
            let a_lo0 = unsafe { vld1q_s8(q8_base.add(chunk * 64)) };
            let a_lo1 = unsafe { vld1q_s8(q8_base.add(chunk * 64 + 16)) };
            let a_hi0 = unsafe { vld1q_s8(q8_base.add(chunk * 64 + 32)) };
            let a_hi1 = unsafe { vld1q_s8(q8_base.add(chunk * 64 + 48)) };
            let s_lo = unsafe { neon_dot16_s8(w_lo0, a_lo0) + neon_dot16_s8(w_lo1, a_lo1) };
            let s_hi = unsafe { neon_dot16_s8(w_hi0, a_hi0) + neon_dot16_s8(w_hi1, a_hi1) };
            sum_q += (scales[2 * chunk] as i32) * s_lo + (scales[2 * chunk + 1] as i32) * s_hi;
        }
        let da = ab.d;
        total = fma_f32(sum_q as f32, dw * da, total);
        total = fma_f32(-(sum_m as f32), dmin * da, total);
    }
    total
}

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[target_feature(enable = "neon")]
unsafe fn dot_q4_k_q8_k_neon_dotprod(w_row: &[u8], a_row: &[BlockQ8K]) -> f32 {
    use core::arch::aarch64::*;
    let pw = w_row.as_ptr();
    let m4 = vdupq_n_u8(0x0F);
    let mut total = 0.0f32;
    for (b, ab) in a_row.iter().enumerate() {
        let blk = &w_row[b * 144..(b + 1) * 144];
        let dw = f16_to_f32(u16::from_le_bytes([blk[0], blk[1]]));
        let dmin = f16_to_f32(u16::from_le_bytes([blk[2], blk[3]]));
        let (scales, mins) = unpack_q4_k_scales_mins(&blk[4..16]);
        let mut sum_m = 0i32;
        for g in 0..16 {
            sum_m += (ab.bsums[g] as i32) * (mins[g / 2] as i32);
        }
        let q4_base = unsafe { pw.add(b * 144 + 16) };
        let q8_base = ab.qs.as_ptr();
        let mut sum_q = 0i32;
        for chunk in 0..4 {
            let raw0 = unsafe { vld1q_u8(q4_base.add(chunk * 32)) };
            let raw1 = unsafe { vld1q_u8(q4_base.add(chunk * 32 + 16)) };
            let w_lo0 = vreinterpretq_s8_u8(vandq_u8(raw0, m4));
            let w_lo1 = vreinterpretq_s8_u8(vandq_u8(raw1, m4));
            let w_hi0 = vreinterpretq_s8_u8(vshrq_n_u8(raw0, 4));
            let w_hi1 = vreinterpretq_s8_u8(vshrq_n_u8(raw1, 4));
            let a_lo0 = unsafe { vld1q_s8(q8_base.add(chunk * 64)) };
            let a_lo1 = unsafe { vld1q_s8(q8_base.add(chunk * 64 + 16)) };
            let a_hi0 = unsafe { vld1q_s8(q8_base.add(chunk * 64 + 32)) };
            let a_hi1 = unsafe { vld1q_s8(q8_base.add(chunk * 64 + 48)) };
            let mut acc_lo = vdupq_n_s32(0);
            let mut acc_hi = vdupq_n_s32(0);
            unsafe {
                core::arch::asm!(
                    ".arch_extension dotprod",
                    "sdot {acc_lo:v}.4s, {w_lo0:v}.16b, {a_lo0:v}.16b",
                    "sdot {acc_lo:v}.4s, {w_lo1:v}.16b, {a_lo1:v}.16b",
                    "sdot {acc_hi:v}.4s, {w_hi0:v}.16b, {a_hi0:v}.16b",
                    "sdot {acc_hi:v}.4s, {w_hi1:v}.16b, {a_hi1:v}.16b",
                    acc_lo = inout(vreg) acc_lo,
                    acc_hi = inout(vreg) acc_hi,
                    w_lo0 = in(vreg) w_lo0,
                    a_lo0 = in(vreg) a_lo0,
                    w_lo1 = in(vreg) w_lo1,
                    a_lo1 = in(vreg) a_lo1,
                    w_hi0 = in(vreg) w_hi0,
                    a_hi0 = in(vreg) a_hi0,
                    w_hi1 = in(vreg) w_hi1,
                    a_hi1 = in(vreg) a_hi1,
                    options(pure, nomem, nostack),
                );
            }
            sum_q += (scales[2 * chunk] as i32) * vaddvq_s32(acc_lo)
                + (scales[2 * chunk + 1] as i32) * vaddvq_s32(acc_hi);
        }
        let da = ab.d;
        total = fma_f32(sum_q as f32, dw * da, total);
        total = fma_f32(-(sum_m as f32), dmin * da, total);
    }
    total
}

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[target_feature(enable = "neon")]
unsafe fn dot_q6_k_q8_k_neon(w_row: &[u8], a_row: &[BlockQ8K]) -> f32 {
    use core::arch::aarch64::*;
    let pw = w_row.as_ptr();
    let m15 = vdupq_n_u8(0x0F);
    let m3 = vdupq_n_u8(0x03);
    let mut total = 0.0f32;
    for (b, ab) in a_row.iter().enumerate() {
        let blk = &w_row[b * 210..(b + 1) * 210];
        let scales = &blk[192..208];
        let dw = f16_to_f32(u16::from_le_bytes([blk[208], blk[209]]));
        let mut sum_bias = 0i32;
        for g in 0..16 {
            sum_bias += (scales[g] as i8 as i32) * (ab.bsums[g] as i32);
        }
        let ql_base = unsafe { pw.add(b * 210) };
        let qh_base = unsafe { ql_base.add(128) };
        let q8_base = ab.qs.as_ptr();
        let mut sumi = 0i32;
        for half in 0..2 {
            let sc_h = &scales[half * 8..(half + 1) * 8];
            for is in 0..2 {
                let off = is * 16;
                let ql0 = unsafe { vld1q_u8(ql_base.add(half * 64 + off)) };
                let ql1 = unsafe { vld1q_u8(ql_base.add(half * 64 + off + 32)) };
                let qh0 = unsafe { vld1q_u8(qh_base.add(half * 32 + off)) };
                let q1 = vreinterpretq_s8_u8(vorrq_u8(vandq_u8(ql0, m15), vshlq_n_u8(vandq_u8(qh0, m3), 4)));
                let q2 = vreinterpretq_s8_u8(vorrq_u8(vandq_u8(ql1, m15), vshlq_n_u8(vandq_u8(vshrq_n_u8(qh0, 2), m3), 4)));
                let q3 = vreinterpretq_s8_u8(vorrq_u8(vshrq_n_u8(ql0, 4), vshlq_n_u8(vandq_u8(vshrq_n_u8(qh0, 4), m3), 4)));
                let q4 = vreinterpretq_s8_u8(vorrq_u8(vshrq_n_u8(ql1, 4), vshlq_n_u8(vshrq_n_u8(qh0, 6), 4)));
                let a1 = unsafe { vld1q_s8(q8_base.add(half * 128 + off)) };
                let a2 = unsafe { vld1q_s8(q8_base.add(half * 128 + off + 32)) };
                let a3 = unsafe { vld1q_s8(q8_base.add(half * 128 + off + 64)) };
                let a4 = unsafe { vld1q_s8(q8_base.add(half * 128 + off + 96)) };
                sumi += (sc_h[is] as i8 as i32) * unsafe { neon_dot16_s8(q1, a1) }
                    + (sc_h[is + 2] as i8 as i32) * unsafe { neon_dot16_s8(q2, a2) }
                    + (sc_h[is + 4] as i8 as i32) * unsafe { neon_dot16_s8(q3, a3) }
                    + (sc_h[is + 6] as i8 as i32) * unsafe { neon_dot16_s8(q4, a4) };
            }
        }
        sumi -= sum_bias << 5;
        total = fma_f32(sumi as f32, dw * ab.d, total);
    }
    total
}

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[target_feature(enable = "neon")]
unsafe fn dot_q6_k_q8_k_neon_dotprod(w_row: &[u8], a_row: &[BlockQ8K]) -> f32 {
    use core::arch::aarch64::*;
    let pw = w_row.as_ptr();
    let m15 = vdupq_n_u8(0x0F);
    let m3 = vdupq_n_u8(0x03);
    let mut total = 0.0f32;
    for (b, ab) in a_row.iter().enumerate() {
        let blk = &w_row[b * 210..(b + 1) * 210];
        let scales = &blk[192..208];
        let dw = f16_to_f32(u16::from_le_bytes([blk[208], blk[209]]));
        let mut sum_bias = 0i32;
        for g in 0..16 {
            sum_bias += (scales[g] as i8 as i32) * (ab.bsums[g] as i32);
        }
        let ql_base = unsafe { pw.add(b * 210) };
        let qh_base = unsafe { ql_base.add(128) };
        let q8_base = ab.qs.as_ptr();
        let mut sumi = 0i32;
        for half in 0..2 {
            let sc_h = &scales[half * 8..(half + 1) * 8];
            for is in 0..2 {
                let off = is * 16;
                let ql0 = unsafe { vld1q_u8(ql_base.add(half * 64 + off)) };
                let ql1 = unsafe { vld1q_u8(ql_base.add(half * 64 + off + 32)) };
                let qh0 = unsafe { vld1q_u8(qh_base.add(half * 32 + off)) };
                let q1 = vreinterpretq_s8_u8(vorrq_u8(vandq_u8(ql0, m15), vshlq_n_u8(vandq_u8(qh0, m3), 4)));
                let q2 = vreinterpretq_s8_u8(vorrq_u8(vandq_u8(ql1, m15), vshlq_n_u8(vandq_u8(vshrq_n_u8(qh0, 2), m3), 4)));
                let q3 = vreinterpretq_s8_u8(vorrq_u8(vshrq_n_u8(ql0, 4), vshlq_n_u8(vandq_u8(vshrq_n_u8(qh0, 4), m3), 4)));
                let q4 = vreinterpretq_s8_u8(vorrq_u8(vshrq_n_u8(ql1, 4), vshlq_n_u8(vshrq_n_u8(qh0, 6), 4)));
                let a1 = unsafe { vld1q_s8(q8_base.add(half * 128 + off)) };
                let a2 = unsafe { vld1q_s8(q8_base.add(half * 128 + off + 32)) };
                let a3 = unsafe { vld1q_s8(q8_base.add(half * 128 + off + 64)) };
                let a4 = unsafe { vld1q_s8(q8_base.add(half * 128 + off + 96)) };
                sumi += (sc_h[is] as i8 as i32) * unsafe { neon_sdot16_s8(q1, a1) }
                    + (sc_h[is + 2] as i8 as i32) * unsafe { neon_sdot16_s8(q2, a2) }
                    + (sc_h[is + 4] as i8 as i32) * unsafe { neon_sdot16_s8(q3, a3) }
                    + (sc_h[is + 6] as i8 as i32) * unsafe { neon_sdot16_s8(q4, a4) };
            }
        }
        sumi -= sum_bias << 5;
        total = fma_f32(sumi as f32, dw * ab.d, total);
    }
    total
}

// ============================================================================
// Portable scalar reference kernels
// ============================================================================

#[inline]
fn dot_f32_scalar(a: &[f32], b: &[f32]) -> f32 {
    let mut acc = 0.0f32;
    for i in 0..a.len() {
        acc += a[i] * b[i];
    }
    acc
}

#[inline]
fn dot_f16_scalar(row: &[u16], x: &[f32]) -> f32 {
    let mut acc = 0.0f32;
    for i in 0..row.len() {
        acc += f16_to_f32(row[i]) * x[i];
    }
    acc
}

#[cfg(test)]
#[allow(dead_code)]
#[inline]
fn dot_q8_0_scalar(row: &[u8], x: &[f32]) -> f32 {
    let blocks = x.len() / 32;
    let mut total = 0.0f32;
    for b in 0..blocks {
        let blk = &row[b * 34..(b + 1) * 34];
        let scale = f16_to_f32(u16::from_le_bytes([blk[0], blk[1]]));
        let xb = &x[b * 32..(b + 1) * 32];
        let mut bsum = 0.0f32;
        for i in 0..32 {
            bsum += (blk[2 + i] as i8 as f32) * xb[i];
        }
        total += bsum * scale;
    }
    total
}

#[cfg(test)]
#[allow(dead_code)]
#[inline]
fn dot_q4_0_scalar(row: &[u8], x: &[f32]) -> f32 {
    let blocks = x.len() / 32;
    let mut total = 0.0f32;
    for b in 0..blocks {
        let blk = &row[b * 18..(b + 1) * 18];
        let scale = f16_to_f32(u16::from_le_bytes([blk[0], blk[1]]));
        let xb = &x[b * 32..(b + 1) * 32];
        let mut bsum = 0.0f32;
        for j in 0..16 {
            let byte = blk[2 + j];
            let q0 = (((byte & 0x0F) as i32) - 8) as f32;
            let q1 = (((byte >> 4) as i32) - 8) as f32;
            bsum += q0 * xb[j] + q1 * xb[j + 16];
        }
        total += bsum * scale;
    }
    total
}

#[cfg(test)]
#[allow(dead_code)]
#[inline]
fn dot_q5_0_scalar(row: &[u8], x: &[f32]) -> f32 {
    let blocks = x.len() / 32;
    let mut total = 0.0f32;
    for b in 0..blocks {
        let blk = &row[b * 22..(b + 1) * 22];
        let scale = f16_to_f32(u16::from_le_bytes([blk[0], blk[1]]));
        let qh = u32::from_le_bytes([blk[2], blk[3], blk[4], blk[5]]);
        let xb = &x[b * 32..(b + 1) * 32];
        let mut bsum = 0.0f32;
        for j in 0..16 {
            let byte = blk[6 + j];
            let xh0 = ((qh >> j) & 1) << 4;
            let xh1 = ((qh >> (j + 16)) & 1) << 4;
            let q0 = (((u32::from(byte & 0x0F) | xh0) as i32) - 16) as f32;
            let q1 = (((u32::from(byte >> 4) | xh1) as i32) - 16) as f32;
            bsum += q0 * xb[j] + q1 * xb[j + 16];
        }
        total += bsum * scale;
    }
    total
}

#[cfg(test)]
#[allow(dead_code)]
#[inline]
fn dot_q5_0(row: &[u8], x: &[f32], use_simd: bool) -> f32 {
    #[cfg(target_arch = "x86_64")]
    if use_simd {
        // SAFETY: `use_simd` is only true after `x86_avx2_fma_supported()`.
        return unsafe { dot_q5_0_avx2(row, x) };
    }
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    if use_simd {
        // SAFETY: NEON is statically enabled by `target_feature = "neon"`.
        return unsafe { dot_q5_0_neon(row, x) };
    }
    let _ = use_simd;
    dot_q5_0_scalar(row, x)
}

#[cfg(test)]
#[allow(dead_code)]
#[inline]
fn dot_q4_k(row: &[u8], x: &[f32], use_simd: bool) -> f32 {
    #[cfg(target_arch = "x86_64")]
    if use_simd {
        // SAFETY: `use_simd` is only true after `x86_avx2_fma_supported()`.
        return unsafe { dot_q4_k_avx2(row, x) };
    }
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    if use_simd {
        // SAFETY: NEON is statically enabled by `target_feature = "neon"`.
        return unsafe { dot_q4_k_neon(row, x) };
    }
    let _ = use_simd;
    dot_q4_k_scalar(row, x)
}

#[cfg(test)]
#[allow(dead_code)]
#[inline]
fn dot_q6_k(row: &[u8], x: &[f32], use_simd: bool) -> f32 {
    #[cfg(target_arch = "x86_64")]
    if use_simd {
        // SAFETY: `use_simd` is only true after `x86_avx2_fma_supported()`.
        return unsafe { dot_q6_k_avx2(row, x) };
    }
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    if use_simd {
        // SAFETY: NEON is statically enabled by `target_feature = "neon"`.
        return unsafe { dot_q6_k_neon(row, x) };
    }
    let _ = use_simd;
    dot_q6_k_scalar(row, x)
}

#[cfg(test)]
#[allow(dead_code)]
#[inline]
fn dot_q4_k_scalar(row: &[u8], x: &[f32]) -> f32 {
    let blocks = x.len() / 256;
    let mut total = 0.0f32;
    for b in 0..blocks {
        let blk = &row[b * 144..(b + 1) * 144];
        let d = f16_to_f32(u16::from_le_bytes([blk[0], blk[1]]));
        let dmin = f16_to_f32(u16::from_le_bytes([blk[2], blk[3]]));
        let scales = &blk[4..16];
        let qs = &blk[16..144];
        let xb = &x[b * 256..(b + 1) * 256];

        for chunk in 0..4 {
            let is = chunk * 2;
            let (sc1, m1) = get_scale_min_k4(is, scales);
            let (sc2, m2) = get_scale_min_k4(is + 1, scales);
            let d1 = d * (sc1 as f32);
            let min1 = dmin * (m1 as f32);
            let d2 = d * (sc2 as f32);
            let min2 = dmin * (m2 as f32);

            let q_slice = &qs[chunk * 32..(chunk + 1) * 32];
            let x_lo = &xb[chunk * 64..chunk * 64 + 32];
            let x_hi = &xb[chunk * 64 + 32..chunk * 64 + 64];

            let mut sum_q_lo = 0.0f32;
            let mut sum_x_lo = 0.0f32;
            let mut sum_q_hi = 0.0f32;
            let mut sum_x_hi = 0.0f32;
            for l in 0..32 {
                let byte = q_slice[l];
                sum_q_lo += ((byte & 0x0F) as f32) * x_lo[l];
                sum_x_lo += x_lo[l];
                sum_q_hi += ((byte >> 4) as f32) * x_hi[l];
                sum_x_hi += x_hi[l];
            }
            total += (d1 * sum_q_lo - min1 * sum_x_lo) + (d2 * sum_q_hi - min2 * sum_x_hi);
        }
    }
    total
}

#[cfg(test)]
#[allow(dead_code)]
#[inline]
fn dot_q6_k_scalar(row: &[u8], x: &[f32]) -> f32 {
    let blocks = x.len() / 256;
    let mut total = 0.0f32;
    for b in 0..blocks {
        let blk = &row[b * 210..(b + 1) * 210];
        let ql = &blk[0..128];
        let qh = &blk[128..192];
        let scales = &blk[192..208];
        let d = f16_to_f32(u16::from_le_bytes([blk[208], blk[209]]));
        let xb = &x[b * 256..(b + 1) * 256];

        let mut bsum = 0.0f32;
        for half in 0..2 {
            let ql_h = &ql[half * 64..(half + 1) * 64];
            let qh_h = &qh[half * 32..(half + 1) * 32];
            let sc_h = &scales[half * 8..(half + 1) * 8];
            let x_h = &xb[half * 128..(half + 1) * 128];

            for is in 0..2 {
                let off = is * 16;
                let mut s1 = 0.0f32;
                let mut s2 = 0.0f32;
                let mut s3 = 0.0f32;
                let mut s4 = 0.0f32;
                for l in off..(off + 16) {
                    let qh_b = qh_h[l];
                    let q1 = (((ql_h[l] & 0x0F) | ((qh_b & 3) << 4)) as i32) - 32;
                    let q2 = (((ql_h[l + 32] & 0x0F) | (((qh_b >> 2) & 3) << 4)) as i32) - 32;
                    let q3 = (((ql_h[l] >> 4) | (((qh_b >> 4) & 3) << 4)) as i32) - 32;
                    let q4 = (((ql_h[l + 32] >> 4) | (((qh_b >> 6) & 3) << 4)) as i32) - 32;
                    s1 += (q1 as f32) * x_h[l];
                    s2 += (q2 as f32) * x_h[l + 32];
                    s3 += (q3 as f32) * x_h[l + 64];
                    s4 += (q4 as f32) * x_h[l + 96];
                }
                bsum += (sc_h[is] as i8 as f32) * s1
                    + (sc_h[is + 2] as i8 as f32) * s2
                    + (sc_h[is + 4] as i8 as f32) * s3
                    + (sc_h[is + 6] as i8 as f32) * s4;
            }
        }
        total += d * bsum;
    }
    total
}

// ============================================================================
// x86_64 AVX2 + FMA kernels (runtime-detected in no_std via CPUID + XGETBV)
// ============================================================================

#[cfg(target_arch = "x86_64")]
pub(crate) fn x86_avx2_fma_supported() -> bool {
    use core::arch::x86_64::{__cpuid, __cpuid_count};
    use core::sync::atomic::{AtomicU8, Ordering};

    // 0 = uninitialized, 1 = unsupported, 2 = supported
    static CACHED: AtomicU8 = AtomicU8::new(0);
    let state = CACHED.load(Ordering::Relaxed);
    if state != 0 {
        return state == 2;
    }

    let max_leaf = __cpuid(0).eax;
    let supported = if max_leaf >= 7 {
        let leaf1 = __cpuid(1);
        let has_fma = (leaf1.ecx & (1 << 12)) != 0;
        let has_osxsave = (leaf1.ecx & (1 << 27)) != 0;
        let has_avx = (leaf1.ecx & (1 << 28)) != 0;
        let leaf7 = __cpuid_count(7, 0);
        let has_avx2 = (leaf7.ebx & (1 << 5)) != 0;
        if has_fma && has_osxsave && has_avx && has_avx2 {
            // SAFETY: CPUID leaf 1 ECX bit 27 (OSXSAVE) is set.
            let xcr0 = unsafe { read_xcr0() };
            // XMM (bit 1) and YMM (bit 2) state must be enabled by the OS.
            (xcr0 & 0x6) == 0x6
        } else {
            false
        }
    } else {
        false
    };

    CACHED.store(if supported { 2 } else { 1 }, Ordering::Relaxed);
    supported
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "xsave")]
unsafe fn read_xcr0() -> u64 {
    // SAFETY: Caller verified CPUID OSXSAVE bit is set.
    unsafe { core::arch::x86_64::_xgetbv(0) }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn hsum256_ps(v: core::arch::x86_64::__m256) -> f32 {
    use core::arch::x86_64::*;
    let lo = _mm256_castps256_ps128(v);
    let hi = _mm256_extractf128_ps::<1>(v);
    let sum128 = _mm_add_ps(lo, hi);
    let shuf = _mm_movehl_ps(sum128, sum128);
    let sums = _mm_add_ps(sum128, shuf);
    let shuf2 = _mm_shuffle_ps::<0x55>(sums, sums);
    _mm_cvtss_f32(_mm_add_ss(sums, shuf2))
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn dot_f32_avx2(a: &[f32], b: &[f32]) -> f32 {
    use core::arch::x86_64::*;
    let n = a.len();
    let pa = a.as_ptr();
    let pb = b.as_ptr();
    let mut acc0 = _mm256_setzero_ps();
    let mut acc1 = _mm256_setzero_ps();
    let mut i = 0usize;

    while i + 16 <= n {
        let va0 = unsafe { _mm256_loadu_ps(pa.add(i)) };
        let vb0 = unsafe { _mm256_loadu_ps(pb.add(i)) };
        let va1 = unsafe { _mm256_loadu_ps(pa.add(i + 8)) };
        let vb1 = unsafe { _mm256_loadu_ps(pb.add(i + 8)) };
        acc0 = _mm256_fmadd_ps(va0, vb0, acc0);
        acc1 = _mm256_fmadd_ps(va1, vb1, acc1);
        i += 16;
    }
    acc0 = _mm256_add_ps(acc0, acc1);
    while i + 8 <= n {
        let va = unsafe { _mm256_loadu_ps(pa.add(i)) };
        let vb = unsafe { _mm256_loadu_ps(pb.add(i)) };
        acc0 = _mm256_fmadd_ps(va, vb, acc0);
        i += 8;
    }

    let mut total = unsafe { hsum256_ps(acc0) };
    while i < n {
        total += a[i] * b[i];
        i += 1;
    }
    total
}

#[cfg(test)]
#[allow(dead_code)]
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn dot_q8_0_avx2(row: &[u8], x: &[f32]) -> f32 {
    use core::arch::x86_64::*;
    let blocks = x.len() / 32;
    let prow = row.as_ptr();
    let px = x.as_ptr();
    let mut acc = _mm256_setzero_ps();

    for b in 0..blocks {
        let blk = unsafe { prow.add(b * 34) };
        let scale_bits = u16::from_le_bytes(unsafe { [*blk, *blk.add(1)] });
        let vscale = _mm256_set1_ps(f16_to_f32(scale_bits));
        let qs = unsafe { blk.add(2) };
        let xb = unsafe { px.add(b * 32) };

        let q0 = _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(unsafe {
            _mm_loadl_epi64(qs as *const __m128i)
        }));
        let q1 = _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(unsafe {
            _mm_loadl_epi64(qs.add(8) as *const __m128i)
        }));
        let q2 = _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(unsafe {
            _mm_loadl_epi64(qs.add(16) as *const __m128i)
        }));
        let q3 = _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(unsafe {
            _mm_loadl_epi64(qs.add(24) as *const __m128i)
        }));

        let mut bacc = _mm256_mul_ps(q0, unsafe { _mm256_loadu_ps(xb) });
        bacc = _mm256_fmadd_ps(q1, unsafe { _mm256_loadu_ps(xb.add(8)) }, bacc);
        bacc = _mm256_fmadd_ps(q2, unsafe { _mm256_loadu_ps(xb.add(16)) }, bacc);
        bacc = _mm256_fmadd_ps(q3, unsafe { _mm256_loadu_ps(xb.add(24)) }, bacc);

        acc = _mm256_fmadd_ps(bacc, vscale, acc);
    }

    unsafe { hsum256_ps(acc) }
}

#[cfg(test)]
#[allow(dead_code)]
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn dot_q4_0_avx2(row: &[u8], x: &[f32]) -> f32 {
    use core::arch::x86_64::*;
    let blocks = x.len() / 32;
    let prow = row.as_ptr();
    let px = x.as_ptr();
    let mask_lo = _mm_set1_epi8(0x0F);
    let bias = _mm_set1_epi8(8);
    let mut acc = _mm256_setzero_ps();

    for b in 0..blocks {
        let blk = unsafe { prow.add(b * 18) };
        let scale_bits = u16::from_le_bytes(unsafe { [*blk, *blk.add(1)] });
        let vscale = _mm256_set1_ps(f16_to_f32(scale_bits));
        let raw = unsafe { _mm_loadu_si128(blk.add(2) as *const __m128i) };
        let xb = unsafe { px.add(b * 32) };

        let lo = _mm_sub_epi8(_mm_and_si128(raw, mask_lo), bias);
        let hi = _mm_sub_epi8(_mm_and_si128(_mm_srli_epi16(raw, 4), mask_lo), bias);

        let q0 = _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(lo));
        let q1 = _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(_mm_srli_si128::<8>(lo)));
        let q2 = _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(hi));
        let q3 = _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(_mm_srli_si128::<8>(hi)));

        let mut bacc = _mm256_mul_ps(q0, unsafe { _mm256_loadu_ps(xb) });
        bacc = _mm256_fmadd_ps(q1, unsafe { _mm256_loadu_ps(xb.add(8)) }, bacc);
        bacc = _mm256_fmadd_ps(q2, unsafe { _mm256_loadu_ps(xb.add(16)) }, bacc);
        bacc = _mm256_fmadd_ps(q3, unsafe { _mm256_loadu_ps(xb.add(24)) }, bacc);

        acc = _mm256_fmadd_ps(bacc, vscale, acc);
    }

    unsafe { hsum256_ps(acc) }
}

#[cfg(test)]
#[allow(dead_code)]
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn dot_q4_k_avx2(row: &[u8], x: &[f32]) -> f32 {
    use core::arch::x86_64::*;
    let blocks = x.len() / 256;
    let prow = row.as_ptr();
    let px = x.as_ptr();
    let mask_lo = _mm_set1_epi8(0x0F);
    let mut acc = _mm256_setzero_ps();

    for b in 0..blocks {
        let blk = &row[b * 144..(b + 1) * 144];
        let d = f16_to_f32(u16::from_le_bytes([blk[0], blk[1]]));
        let dmin = f16_to_f32(u16::from_le_bytes([blk[2], blk[3]]));
        let scales = &blk[4..16];
        let qs_ptr = unsafe { prow.add(b * 144 + 16) };
        let xb = unsafe { px.add(b * 256) };

        for chunk in 0..4 {
            let is = chunk * 2;
            let (sc1, m1) = get_scale_min_k4(is, scales);
            let (sc2, m2) = get_scale_min_k4(is + 1, scales);
            let vd1 = _mm256_set1_ps(d * (sc1 as f32));
            let vm1 = _mm256_set1_ps(dmin * (m1 as f32));
            let vd2 = _mm256_set1_ps(d * (sc2 as f32));
            let vm2 = _mm256_set1_ps(dmin * (m2 as f32));

            let raw0 = unsafe { _mm_loadu_si128(qs_ptr.add(chunk * 32) as *const __m128i) };
            let raw1 = unsafe { _mm_loadu_si128(qs_ptr.add(chunk * 32 + 16) as *const __m128i) };

            let lo0 = _mm_and_si128(raw0, mask_lo);
            let lo1 = _mm_and_si128(raw1, mask_lo);
            let hi0 = _mm_and_si128(_mm_srli_epi16(raw0, 4), mask_lo);
            let hi1 = _mm_and_si128(_mm_srli_epi16(raw1, 4), mask_lo);

            let x_lo = unsafe { xb.add(chunk * 64) };
            let vx0 = unsafe { _mm256_loadu_ps(x_lo) };
            let vx1 = unsafe { _mm256_loadu_ps(x_lo.add(8)) };
            let vx2 = unsafe { _mm256_loadu_ps(x_lo.add(16)) };
            let vx3 = unsafe { _mm256_loadu_ps(x_lo.add(24)) };

            let q0 = _mm256_cvtepi32_ps(_mm256_cvtepu8_epi32(lo0));
            let q1 = _mm256_cvtepi32_ps(_mm256_cvtepu8_epi32(_mm_srli_si128::<8>(lo0)));
            let q2 = _mm256_cvtepi32_ps(_mm256_cvtepu8_epi32(lo1));
            let q3 = _mm256_cvtepi32_ps(_mm256_cvtepu8_epi32(_mm_srli_si128::<8>(lo1)));

            let mut sum_q_lo = _mm256_mul_ps(q0, vx0);
            sum_q_lo = _mm256_fmadd_ps(q1, vx1, sum_q_lo);
            sum_q_lo = _mm256_fmadd_ps(q2, vx2, sum_q_lo);
            sum_q_lo = _mm256_fmadd_ps(q3, vx3, sum_q_lo);
            let sum_x_lo = _mm256_add_ps(_mm256_add_ps(vx0, vx1), _mm256_add_ps(vx2, vx3));

            acc = _mm256_fmadd_ps(sum_q_lo, vd1, acc);
            acc = _mm256_fnmadd_ps(sum_x_lo, vm1, acc);

            let x_hi = unsafe { x_lo.add(32) };
            let wx0 = unsafe { _mm256_loadu_ps(x_hi) };
            let wx1 = unsafe { _mm256_loadu_ps(x_hi.add(8)) };
            let wx2 = unsafe { _mm256_loadu_ps(x_hi.add(16)) };
            let wx3 = unsafe { _mm256_loadu_ps(x_hi.add(24)) };

            let p0 = _mm256_cvtepi32_ps(_mm256_cvtepu8_epi32(hi0));
            let p1 = _mm256_cvtepi32_ps(_mm256_cvtepu8_epi32(_mm_srli_si128::<8>(hi0)));
            let p2 = _mm256_cvtepi32_ps(_mm256_cvtepu8_epi32(hi1));
            let p3 = _mm256_cvtepi32_ps(_mm256_cvtepu8_epi32(_mm_srli_si128::<8>(hi1)));

            let mut sum_q_hi = _mm256_mul_ps(p0, wx0);
            sum_q_hi = _mm256_fmadd_ps(p1, wx1, sum_q_hi);
            sum_q_hi = _mm256_fmadd_ps(p2, wx2, sum_q_hi);
            sum_q_hi = _mm256_fmadd_ps(p3, wx3, sum_q_hi);
            let sum_x_hi = _mm256_add_ps(_mm256_add_ps(wx0, wx1), _mm256_add_ps(wx2, wx3));

            acc = _mm256_fmadd_ps(sum_q_hi, vd2, acc);
            acc = _mm256_fnmadd_ps(sum_x_hi, vm2, acc);
        }
    }

    unsafe { hsum256_ps(acc) }
}

#[cfg(test)]
#[allow(dead_code)]
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
#[inline]
unsafe fn fma_s8x16_scaled_avx2(
    acc: core::arch::x86_64::__m256,
    q: core::arch::x86_64::__m128i,
    x_ptr: *const f32,
    vscale: core::arch::x86_64::__m256,
) -> core::arch::x86_64::__m256 {
    use core::arch::x86_64::*;
    let q0 = _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(q));
    let q1 = _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(_mm_srli_si128::<8>(q)));
    let mut bacc = _mm256_mul_ps(q0, unsafe { _mm256_loadu_ps(x_ptr) });
    bacc = _mm256_fmadd_ps(q1, unsafe { _mm256_loadu_ps(x_ptr.add(8)) }, bacc);
    _mm256_fmadd_ps(bacc, vscale, acc)
}

#[cfg(test)]
#[allow(dead_code)]
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn dot_q6_k_avx2(row: &[u8], x: &[f32]) -> f32 {
    use core::arch::x86_64::*;
    let blocks = x.len() / 256;
    let prow = row.as_ptr();
    let px = x.as_ptr();
    let mask4 = _mm_set1_epi8(0x0F);
    let mask2 = _mm_set1_epi8(0x03);
    let bias32 = _mm_set1_epi8(32);
    let mut acc = _mm256_setzero_ps();

    for b in 0..blocks {
        let blk = &row[b * 210..(b + 1) * 210];
        let scales = &blk[192..208];
        let d = f16_to_f32(u16::from_le_bytes([blk[208], blk[209]]));
        let ql_base = unsafe { prow.add(b * 210) };
        let qh_base = unsafe { prow.add(b * 210 + 128) };
        let xb = unsafe { px.add(b * 256) };

        for half in 0..2 {
            let ql_h = unsafe { ql_base.add(half * 64) };
            let qh_h = unsafe { qh_base.add(half * 32) };
            let sc_h = &scales[half * 8..(half + 1) * 8];
            let x_h = unsafe { xb.add(half * 128) };

            for is in 0..2 {
                let off = is * 16;
                let ql0 = unsafe { _mm_loadu_si128(ql_h.add(off) as *const __m128i) };
                let ql1 = unsafe { _mm_loadu_si128(ql_h.add(off + 32) as *const __m128i) };
                let qhv = unsafe { _mm_loadu_si128(qh_h.add(off) as *const __m128i) };

                let q1 = _mm_sub_epi8(
                    _mm_or_si128(
                        _mm_and_si128(ql0, mask4),
                        _mm_slli_epi16(_mm_and_si128(qhv, mask2), 4),
                    ),
                    bias32,
                );
                let q2 = _mm_sub_epi8(
                    _mm_or_si128(
                        _mm_and_si128(ql1, mask4),
                        _mm_slli_epi16(_mm_and_si128(_mm_srli_epi16(qhv, 2), mask2), 4),
                    ),
                    bias32,
                );
                let q3 = _mm_sub_epi8(
                    _mm_or_si128(
                        _mm_and_si128(_mm_srli_epi16(ql0, 4), mask4),
                        _mm_slli_epi16(_mm_and_si128(_mm_srli_epi16(qhv, 4), mask2), 4),
                    ),
                    bias32,
                );
                let q4 = _mm_sub_epi8(
                    _mm_or_si128(
                        _mm_and_si128(_mm_srli_epi16(ql1, 4), mask4),
                        _mm_slli_epi16(_mm_and_si128(_mm_srli_epi16(qhv, 6), mask2), 4),
                    ),
                    bias32,
                );

                let s1 = _mm256_set1_ps(d * (sc_h[is] as i8 as f32));
                let s2 = _mm256_set1_ps(d * (sc_h[is + 2] as i8 as f32));
                let s3 = _mm256_set1_ps(d * (sc_h[is + 4] as i8 as f32));
                let s4 = _mm256_set1_ps(d * (sc_h[is + 6] as i8 as f32));

                acc = unsafe { fma_s8x16_scaled_avx2(acc, q1, x_h.add(off), s1) };
                acc = unsafe { fma_s8x16_scaled_avx2(acc, q2, x_h.add(off + 32), s2) };
                acc = unsafe { fma_s8x16_scaled_avx2(acc, q3, x_h.add(off + 64), s3) };
                acc = unsafe { fma_s8x16_scaled_avx2(acc, q4, x_h.add(off + 96), s4) };
            }
        }
    }

    unsafe { hsum256_ps(acc) }
}

/// Expand the 32 bits of a `Q5_0` high-bit word into 32 bytes: byte `i` is
/// `0xFF` when bit `i` of `qh` is set and `0x00` otherwise (bytes 0..16 hold
/// bits 0..16 for elements 0..16, bytes 16..32 hold bits 16..32 for elements 16..32).
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
#[inline]
unsafe fn q5_0_high_bits_avx2(qh: u32) -> core::arch::x86_64::__m256i {
    use core::arch::x86_64::*;
    // Replicate byte 0 into lanes 0..8, byte 1 into lanes 8..16, etc.
    let shuf = _mm256_set_epi64x(
        0x0303_0303_0303_0303,
        0x0202_0202_0202_0202,
        0x0101_0101_0101_0101,
        0x0000_0000_0000_0000,
    );
    let bytes = _mm256_shuffle_epi8(_mm256_set1_epi32(qh as i32), shuf);
    // Each lane has a 0 bit at the position it tests; OR-ing it in yields 0xFF
    // exactly when the tested bit of `qh` is set.
    let bit_sel = _mm256_set1_epi64x(0x7fbf_dfef_f7fb_fdfe_u64 as i64);
    _mm256_cmpeq_epi8(_mm256_or_si256(bytes, bit_sel), _mm256_set1_epi8(-1))
}

#[cfg(test)]
#[allow(dead_code)]
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn dot_q5_0_avx2(row: &[u8], x: &[f32]) -> f32 {
    use core::arch::x86_64::*;
    let blocks = x.len() / 32;
    let prow = row.as_ptr();
    let px = x.as_ptr();
    let mask_lo = _mm_set1_epi8(0x0F);
    let fifth = _mm_set1_epi8(0x10);
    let bias = _mm_set1_epi8(16);
    let mut acc = _mm256_setzero_ps();

    for b in 0..blocks {
        let blk = unsafe { prow.add(b * 22) };
        let scale_bits = u16::from_le_bytes(unsafe { [*blk, *blk.add(1)] });
        let vscale = _mm256_set1_ps(f16_to_f32(scale_bits));
        let qh =
            u32::from_le_bytes(unsafe { [*blk.add(2), *blk.add(3), *blk.add(4), *blk.add(5)] });
        let raw = unsafe { _mm_loadu_si128(blk.add(6) as *const __m128i) };
        let xb = unsafe { px.add(b * 32) };

        let hb = unsafe { q5_0_high_bits_avx2(qh) };
        let hb_lo = _mm_and_si128(_mm256_castsi256_si128(hb), fifth);
        let hb_hi = _mm_and_si128(_mm256_extracti128_si256::<1>(hb), fifth);

        // Element j: low nibble | (qh bit j) << 4, minus 16.
        // Element j + 16: high nibble | (qh bit j + 16) << 4, minus 16.
        let lo = _mm_sub_epi8(_mm_or_si128(_mm_and_si128(raw, mask_lo), hb_lo), bias);
        let hi = _mm_sub_epi8(
            _mm_or_si128(_mm_and_si128(_mm_srli_epi16(raw, 4), mask_lo), hb_hi),
            bias,
        );

        let q0 = _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(lo));
        let q1 = _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(_mm_srli_si128::<8>(lo)));
        let q2 = _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(hi));
        let q3 = _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(_mm_srli_si128::<8>(hi)));

        let mut bacc = _mm256_mul_ps(q0, unsafe { _mm256_loadu_ps(xb) });
        bacc = _mm256_fmadd_ps(q1, unsafe { _mm256_loadu_ps(xb.add(8)) }, bacc);
        bacc = _mm256_fmadd_ps(q2, unsafe { _mm256_loadu_ps(xb.add(16)) }, bacc);
        bacc = _mm256_fmadd_ps(q3, unsafe { _mm256_loadu_ps(xb.add(24)) }, bacc);

        acc = _mm256_fmadd_ps(bacc, vscale, acc);
    }

    unsafe { hsum256_ps(acc) }
}

// ============================================================================
// aarch64 NEON kernels (compiled cleanly for hosted aarch64 and aarch64-unknown-none)
// ============================================================================

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[target_feature(enable = "neon")]
unsafe fn dot_f32_neon(a: &[f32], b: &[f32]) -> f32 {
    use core::arch::aarch64::*;
    let n = a.len();
    let pa = a.as_ptr();
    let pb = b.as_ptr();
    let mut acc0 = vdupq_n_f32(0.0);
    let mut acc1 = vdupq_n_f32(0.0);
    let mut i = 0usize;

    while i + 8 <= n {
        let va0 = unsafe { vld1q_f32(pa.add(i)) };
        let vb0 = unsafe { vld1q_f32(pb.add(i)) };
        let va1 = unsafe { vld1q_f32(pa.add(i + 4)) };
        let vb1 = unsafe { vld1q_f32(pb.add(i + 4)) };
        acc0 = vfmaq_f32(acc0, va0, vb0);
        acc1 = vfmaq_f32(acc1, va1, vb1);
        i += 8;
    }
    acc0 = vaddq_f32(acc0, acc1);
    while i + 4 <= n {
        let va = unsafe { vld1q_f32(pa.add(i)) };
        let vb = unsafe { vld1q_f32(pb.add(i)) };
        acc0 = vfmaq_f32(acc0, va, vb);
        i += 4;
    }

    let mut total = vaddvq_f32(acc0);
    while i < n {
        total += a[i] * b[i];
        i += 1;
    }
    total
}

#[cfg(test)]
#[allow(dead_code)]
#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[target_feature(enable = "neon")]
#[inline]
unsafe fn fma_s8x16_neon(
    mut bacc: core::arch::aarch64::float32x4_t,
    q: core::arch::aarch64::int8x16_t,
    x_ptr: *const f32,
) -> core::arch::aarch64::float32x4_t {
    use core::arch::aarch64::*;
    let lo16 = vmovl_s8(vget_low_s8(q));
    let hi16 = vmovl_high_s8(q);
    let q0 = vcvtq_f32_s32(vmovl_s16(vget_low_s16(lo16)));
    let q1 = vcvtq_f32_s32(vmovl_high_s16(lo16));
    let q2 = vcvtq_f32_s32(vmovl_s16(vget_low_s16(hi16)));
    let q3 = vcvtq_f32_s32(vmovl_high_s16(hi16));

    bacc = vfmaq_f32(bacc, q0, unsafe { vld1q_f32(x_ptr) });
    bacc = vfmaq_f32(bacc, q1, unsafe { vld1q_f32(x_ptr.add(4)) });
    bacc = vfmaq_f32(bacc, q2, unsafe { vld1q_f32(x_ptr.add(8)) });
    bacc = vfmaq_f32(bacc, q3, unsafe { vld1q_f32(x_ptr.add(12)) });
    bacc
}

#[cfg(test)]
#[allow(dead_code)]
#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[target_feature(enable = "neon")]
unsafe fn dot_q8_0_neon(row: &[u8], x: &[f32]) -> f32 {
    use core::arch::aarch64::*;
    let blocks = x.len() / 32;
    let prow = row.as_ptr();
    let px = x.as_ptr();
    let mut acc = vdupq_n_f32(0.0);

    for b in 0..blocks {
        let blk = unsafe { prow.add(b * 34) };
        let scale_bits = u16::from_le_bytes(unsafe { [*blk, *blk.add(1)] });
        let vscale = vdupq_n_f32(f16_to_f32(scale_bits));
        let qs = unsafe { blk.add(2) as *const i8 };
        let xb = unsafe { px.add(b * 32) };

        let q_lo = unsafe { vld1q_s8(qs) };
        let q_hi = unsafe { vld1q_s8(qs.add(16)) };
        let mut bacc = vdupq_n_f32(0.0);
        bacc = unsafe { fma_s8x16_neon(bacc, q_lo, xb) };
        bacc = unsafe { fma_s8x16_neon(bacc, q_hi, xb.add(16)) };
        acc = vfmaq_f32(acc, bacc, vscale);
    }

    vaddvq_f32(acc)
}

#[cfg(test)]
#[allow(dead_code)]
#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[target_feature(enable = "neon")]
unsafe fn dot_q4_0_neon(row: &[u8], x: &[f32]) -> f32 {
    use core::arch::aarch64::*;
    let blocks = x.len() / 32;
    let prow = row.as_ptr();
    let px = x.as_ptr();
    let mask_lo = vdupq_n_u8(0x0F);
    let bias = vdupq_n_s8(8);
    let mut acc = vdupq_n_f32(0.0);

    for b in 0..blocks {
        let blk = unsafe { prow.add(b * 18) };
        let scale_bits = u16::from_le_bytes(unsafe { [*blk, *blk.add(1)] });
        let vscale = vdupq_n_f32(f16_to_f32(scale_bits));
        let raw = unsafe { vld1q_u8(blk.add(2)) };
        let xb = unsafe { px.add(b * 32) };

        let lo = vsubq_s8(vreinterpretq_s8_u8(vandq_u8(raw, mask_lo)), bias);
        let hi = vsubq_s8(vreinterpretq_s8_u8(vshrq_n_u8::<4>(raw)), bias);
        let mut bacc = vdupq_n_f32(0.0);
        bacc = unsafe { fma_s8x16_neon(bacc, lo, xb) };
        bacc = unsafe { fma_s8x16_neon(bacc, hi, xb.add(16)) };
        acc = vfmaq_f32(acc, bacc, vscale);
    }

    vaddvq_f32(acc)
}

#[cfg(test)]
#[allow(dead_code)]
#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[target_feature(enable = "neon")]
#[inline]
unsafe fn fma_u8x16_and_sumx_neon(
    mut sum_q: core::arch::aarch64::float32x4_t,
    mut sum_x: core::arch::aarch64::float32x4_t,
    q: core::arch::aarch64::uint8x16_t,
    x_ptr: *const f32,
) -> (
    core::arch::aarch64::float32x4_t,
    core::arch::aarch64::float32x4_t,
) {
    use core::arch::aarch64::*;
    let lo16 = vmovl_u8(vget_low_u8(q));
    let hi16 = vmovl_high_u8(q);
    let q0 = vcvtq_f32_u32(vmovl_u16(vget_low_u16(lo16)));
    let q1 = vcvtq_f32_u32(vmovl_high_u16(lo16));
    let q2 = vcvtq_f32_u32(vmovl_u16(vget_low_u16(hi16)));
    let q3 = vcvtq_f32_u32(vmovl_high_u16(hi16));

    let x0 = unsafe { vld1q_f32(x_ptr) };
    let x1 = unsafe { vld1q_f32(x_ptr.add(4)) };
    let x2 = unsafe { vld1q_f32(x_ptr.add(8)) };
    let x3 = unsafe { vld1q_f32(x_ptr.add(12)) };

    sum_q = vfmaq_f32(sum_q, q0, x0);
    sum_q = vfmaq_f32(sum_q, q1, x1);
    sum_q = vfmaq_f32(sum_q, q2, x2);
    sum_q = vfmaq_f32(sum_q, q3, x3);

    sum_x = vaddq_f32(sum_x, vaddq_f32(vaddq_f32(x0, x1), vaddq_f32(x2, x3)));
    (sum_q, sum_x)
}

#[cfg(test)]
#[allow(dead_code)]
#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[target_feature(enable = "neon")]
unsafe fn dot_q4_k_neon(row: &[u8], x: &[f32]) -> f32 {
    use core::arch::aarch64::*;
    let blocks = x.len() / 256;
    let prow = row.as_ptr();
    let px = x.as_ptr();
    let mask_lo = vdupq_n_u8(0x0F);
    let mut acc = vdupq_n_f32(0.0);

    for b in 0..blocks {
        let blk = &row[b * 144..(b + 1) * 144];
        let d = f16_to_f32(u16::from_le_bytes([blk[0], blk[1]]));
        let dmin = f16_to_f32(u16::from_le_bytes([blk[2], blk[3]]));
        let scales = &blk[4..16];
        let qs_ptr = unsafe { prow.add(b * 144 + 16) };
        let xb = unsafe { px.add(b * 256) };

        for chunk in 0..4 {
            let is = chunk * 2;
            let (sc1, m1) = get_scale_min_k4(is, scales);
            let (sc2, m2) = get_scale_min_k4(is + 1, scales);
            let vd1 = vdupq_n_f32(d * (sc1 as f32));
            let vm1 = vdupq_n_f32(dmin * (m1 as f32));
            let vd2 = vdupq_n_f32(d * (sc2 as f32));
            let vm2 = vdupq_n_f32(dmin * (m2 as f32));

            let raw0 = unsafe { vld1q_u8(qs_ptr.add(chunk * 32)) };
            let raw1 = unsafe { vld1q_u8(qs_ptr.add(chunk * 32 + 16)) };

            let lo0 = vandq_u8(raw0, mask_lo);
            let lo1 = vandq_u8(raw1, mask_lo);
            let hi0 = vshrq_n_u8::<4>(raw0);
            let hi1 = vshrq_n_u8::<4>(raw1);

            let x_lo = unsafe { xb.add(chunk * 64) };
            let (sq_lo, sx_lo) =
                unsafe { fma_u8x16_and_sumx_neon(vdupq_n_f32(0.0), vdupq_n_f32(0.0), lo0, x_lo) };
            let (sq_lo, sx_lo) =
                unsafe { fma_u8x16_and_sumx_neon(sq_lo, sx_lo, lo1, x_lo.add(16)) };
            acc = vfmaq_f32(acc, sq_lo, vd1);
            acc = vfmsq_f32(acc, sx_lo, vm1);

            let x_hi = unsafe { x_lo.add(32) };
            let (sq_hi, sx_hi) =
                unsafe { fma_u8x16_and_sumx_neon(vdupq_n_f32(0.0), vdupq_n_f32(0.0), hi0, x_hi) };
            let (sq_hi, sx_hi) =
                unsafe { fma_u8x16_and_sumx_neon(sq_hi, sx_hi, hi1, x_hi.add(16)) };
            acc = vfmaq_f32(acc, sq_hi, vd2);
            acc = vfmsq_f32(acc, sx_hi, vm2);
        }
    }

    vaddvq_f32(acc)
}

#[cfg(test)]
#[allow(dead_code)]
#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[target_feature(enable = "neon")]
unsafe fn dot_q6_k_neon(row: &[u8], x: &[f32]) -> f32 {
    use core::arch::aarch64::*;
    let blocks = x.len() / 256;
    let prow = row.as_ptr();
    let px = x.as_ptr();
    let mask4 = vdupq_n_u8(0x0F);
    let mask2 = vdupq_n_u8(0x03);
    let bias32 = vdupq_n_s8(32);
    let mut acc = vdupq_n_f32(0.0);

    for b in 0..blocks {
        let blk = &row[b * 210..(b + 1) * 210];
        let scales = &blk[192..208];
        let d = f16_to_f32(u16::from_le_bytes([blk[208], blk[209]]));
        let ql_base = unsafe { prow.add(b * 210) };
        let qh_base = unsafe { prow.add(b * 210 + 128) };
        let xb = unsafe { px.add(b * 256) };

        for half in 0..2 {
            let ql_h = unsafe { ql_base.add(half * 64) };
            let qh_h = unsafe { qh_base.add(half * 32) };
            let sc_h = &scales[half * 8..(half + 1) * 8];
            let x_h = unsafe { xb.add(half * 128) };

            for is in 0..2 {
                let off = is * 16;
                let ql0 = unsafe { vld1q_u8(ql_h.add(off)) };
                let ql1 = unsafe { vld1q_u8(ql_h.add(off + 32)) };
                let qhv = unsafe { vld1q_u8(qh_h.add(off)) };

                let q1 = vsubq_s8(
                    vreinterpretq_s8_u8(vorrq_u8(
                        vandq_u8(ql0, mask4),
                        vshlq_n_u8::<4>(vandq_u8(qhv, mask2)),
                    )),
                    bias32,
                );
                let q2 = vsubq_s8(
                    vreinterpretq_s8_u8(vorrq_u8(
                        vandq_u8(ql1, mask4),
                        vshlq_n_u8::<4>(vandq_u8(vshrq_n_u8::<2>(qhv), mask2)),
                    )),
                    bias32,
                );
                let q3 = vsubq_s8(
                    vreinterpretq_s8_u8(vorrq_u8(
                        vshrq_n_u8::<4>(ql0),
                        vshlq_n_u8::<4>(vandq_u8(vshrq_n_u8::<4>(qhv), mask2)),
                    )),
                    bias32,
                );
                let q4 = vsubq_s8(
                    vreinterpretq_s8_u8(vorrq_u8(
                        vshrq_n_u8::<4>(ql1),
                        vshlq_n_u8::<4>(vshrq_n_u8::<6>(qhv)),
                    )),
                    bias32,
                );

                let s1 = vdupq_n_f32(d * (sc_h[is] as i8 as f32));
                let s2 = vdupq_n_f32(d * (sc_h[is + 2] as i8 as f32));
                let s3 = vdupq_n_f32(d * (sc_h[is + 4] as i8 as f32));
                let s4 = vdupq_n_f32(d * (sc_h[is + 6] as i8 as f32));

                let b1 = unsafe { fma_s8x16_neon(vdupq_n_f32(0.0), q1, x_h.add(off)) };
                let b2 = unsafe { fma_s8x16_neon(vdupq_n_f32(0.0), q2, x_h.add(off + 32)) };
                let b3 = unsafe { fma_s8x16_neon(vdupq_n_f32(0.0), q3, x_h.add(off + 64)) };
                let b4 = unsafe { fma_s8x16_neon(vdupq_n_f32(0.0), q4, x_h.add(off + 96)) };

                acc = vfmaq_f32(acc, b1, s1);
                acc = vfmaq_f32(acc, b2, s2);
                acc = vfmaq_f32(acc, b3, s3);
                acc = vfmaq_f32(acc, b4, s4);
            }
        }
    }

    vaddvq_f32(acc)
}

#[cfg(test)]
#[allow(dead_code)]
#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[target_feature(enable = "neon")]
unsafe fn dot_q5_0_neon(row: &[u8], x: &[f32]) -> f32 {
    use core::arch::aarch64::*;
    let blocks = x.len() / 32;
    let prow = row.as_ptr();
    let px = x.as_ptr();
    let mask_lo = vdupq_n_u8(0x0F);
    let fifth = vdupq_n_u8(0x10);
    let bias = vdupq_n_s8(16);
    // Lane j tests bit j % 8 of the qh byte that holds it.
    let bit_sel = unsafe {
        vld1q_u8(
            [
                0x01u8, 0x02, 0x04, 0x08, 0x10, 0x20, 0x40, 0x80, 0x01, 0x02, 0x04, 0x08, 0x10,
                0x20, 0x40, 0x80,
            ]
            .as_ptr(),
        )
    };
    // Low half: elements 0..8 from qh byte 0, elements 8..16 from qh byte 1.
    let idx_lo = unsafe { vld1q_u8([0u8, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 1, 1, 1, 1].as_ptr()) };
    // High half: elements 16..24 from qh byte 2, elements 24..32 from qh byte 3.
    let idx_hi = unsafe { vld1q_u8([2u8, 2, 2, 2, 2, 2, 2, 2, 3, 3, 3, 3, 3, 3, 3, 3].as_ptr()) };
    let mut acc = vdupq_n_f32(0.0);

    for b in 0..blocks {
        let blk = unsafe { prow.add(b * 22) };
        let scale_bits = u16::from_le_bytes(unsafe { [*blk, *blk.add(1)] });
        let vscale = vdupq_n_f32(f16_to_f32(scale_bits));
        let qh_bytes = unsafe { vld1q_u8(blk.add(2)) };
        let raw = unsafe { vld1q_u8(blk.add(6)) };
        let xb = unsafe { px.add(b * 32) };

        // vtst yields 0xFF where (byte & selector) != 0, i.e. where the qh bit is set.
        let hb_lo = vandq_u8(vtstq_u8(vqtbl1q_u8(qh_bytes, idx_lo), bit_sel), fifth);
        let hb_hi = vandq_u8(vtstq_u8(vqtbl1q_u8(qh_bytes, idx_hi), bit_sel), fifth);

        let lo = vsubq_s8(
            vreinterpretq_s8_u8(vorrq_u8(vandq_u8(raw, mask_lo), hb_lo)),
            bias,
        );
        let hi = vsubq_s8(
            vreinterpretq_s8_u8(vorrq_u8(vshrq_n_u8::<4>(raw), hb_hi)),
            bias,
        );
        let mut bacc = vdupq_n_f32(0.0);
        bacc = unsafe { fma_s8x16_neon(bacc, lo, xb) };
        bacc = unsafe { fma_s8x16_neon(bacc, hi, xb.add(16)) };
        acc = vfmaq_f32(acc, bacc, vscale);
    }

    vaddvq_f32(acc)
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use crate::gguf::decode_tensor_f32;
    use crate::math::f32_to_f16;
    use alloc::vec;

    fn quantize_q8_0_rows(weights: &[f32], rows: usize, cols: usize) -> Vec<u8> {
        assert_eq!(weights.len(), rows * cols);
        assert!(cols.is_multiple_of(32));
        let blocks = (rows * cols) / 32;
        let mut out = Vec::with_capacity(blocks * 34);
        for b in 0..blocks {
            let slice = &weights[b * 32..(b + 1) * 32];
            let amax = slice.iter().fold(0.0f32, |m, &v| m.max(v.abs()));
            let d = amax / 127.0;
            let d_f16 = f32_to_f16(d);
            let d_actual = f16_to_f32(d_f16);
            out.extend_from_slice(&d_f16.to_le_bytes());
            let inv = if d_actual == 0.0 { 0.0 } else { 1.0 / d_actual };
            for &v in slice {
                let q = (v * inv).round().clamp(-127.0, 127.0) as i8;
                out.push(q as u8);
            }
        }
        out
    }

    fn quantize_q4_0_rows(weights: &[f32], rows: usize, cols: usize) -> Vec<u8> {
        assert_eq!(weights.len(), rows * cols);
        assert!(cols.is_multiple_of(32));
        let blocks = (rows * cols) / 32;
        let mut out = Vec::with_capacity(blocks * 18);
        for b in 0..blocks {
            let slice = &weights[b * 32..(b + 1) * 32];
            let mut max_abs = 0.0f32;
            let mut signed_max = 0.0f32;
            for &v in slice {
                if v.abs() > max_abs {
                    max_abs = v.abs();
                    signed_max = v;
                }
            }
            let d = signed_max / -8.0;
            let d_f16 = f32_to_f16(d);
            let d_actual = f16_to_f32(d_f16);
            out.extend_from_slice(&d_f16.to_le_bytes());
            let inv = if d_actual == 0.0 { 0.0 } else { 1.0 / d_actual };
            for j in 0..16 {
                let q0 = ((slice[j] * inv + 8.5) as i32).clamp(0, 15) as u8;
                let q1 = ((slice[j + 16] * inv + 8.5) as i32).clamp(0, 15) as u8;
                out.push((q1 << 4) | q0);
            }
        }
        out
    }

    #[test]
    fn packed_q8_0_and_q4_0_matvec_match_dequantized_f32_and_simd_matches_scalar() {
        let rows = 13;
        let cols = 96; // 3 blocks of 32
        let mut w_f32 = Vec::with_capacity(rows * cols);
        for i in 0..(rows * cols) {
            let v = (((i * 37 + 11) % 201) as f32 - 100.0) * 0.013;
            w_f32.push(v);
        }
        let mut x = Vec::with_capacity(cols);
        for i in 0..cols {
            x.push((((i * 19 + 5) % 97) as f32 - 48.0) * 0.021);
        }

        // F32 scalar vs SIMD
        let mut raw_f32 = Vec::with_capacity(w_f32.len() * 4);
        for &v in &w_f32 {
            raw_f32.extend_from_slice(&v.to_le_bytes());
        }
        let mat_f32 = WeightMatrix::from_raw(&raw_f32, GgmlType::F32, rows, cols).unwrap();
        let mut out_f32_s = vec![0.0; rows];
        let mut out_f32_v = vec![0.0; rows];
        mat_f32.matvec(&mut out_f32_s, &x, KernelBackend::Scalar);
        mat_f32.matvec(&mut out_f32_v, &x, KernelBackend::Simd);
        for r in 0..rows {
            assert!(
                (out_f32_s[r] - out_f32_v[r]).abs() <= 1e-5,
                "F32 scalar vs SIMD diff at row {r}: {} vs {}",
                out_f32_s[r],
                out_f32_v[r]
            );
        }

        // Q8_0: packed scalar & SIMD vs dequantized F32 reference
        let raw_q8 = quantize_q8_0_rows(&w_f32, rows, cols);
        let deq_q8 = decode_tensor_f32(&raw_q8, GgmlType::Q8_0, rows * cols).unwrap();
        let mat_q8 = WeightMatrix::from_raw(&raw_q8, GgmlType::Q8_0, rows, cols).unwrap();
        assert_eq!(mat_q8.byte_len(), rows * (cols / 32) * 34);
        let mut out_q8_s = vec![0.0; rows];
        let mut out_q8_v = vec![0.0; rows];
        mat_q8.matvec(&mut out_q8_s, &x, KernelBackend::Scalar);
        mat_q8.matvec(&mut out_q8_v, &x, KernelBackend::Simd);
        // Reference: dequantized Q8_0 weights dotted with dequantized Q8_0 activations
        // (llama.cpp Q8_0 x Q8_0 semantics).
        let mut q8_x = vec![0u8; q8_0_quantized_len(cols)];
        quantize_row_q8_0(&x, &mut q8_x, KernelBackend::Scalar);
        let deq_x = decode_tensor_f32(&q8_x, GgmlType::Q8_0, cols).unwrap();
        for r in 0..rows {
            let ref_dot = dot_f32_scalar(&deq_q8[r * cols..(r + 1) * cols], &deq_x);
            let old_f32_act = dot_f32_scalar(&deq_q8[r * cols..(r + 1) * cols], &x);
            let _ = old_f32_act;
            assert!(
                (out_q8_s[r] - ref_dot).abs() <= 1e-4,
                "Q8_0 scalar vs deq(Q8_0 weights) x deq(Q8_0 activations) ref at row {r}: {} vs {ref_dot}",
                out_q8_s[r]
            );
            assert!(
                (out_q8_v[r] - out_q8_s[r]).abs() <= 1e-5,
                "Q8_0 SIMD vs scalar at row {r}: {} vs {}",
                out_q8_v[r],
                out_q8_s[r]
            );
        }

        // Q4_0: packed scalar & SIMD vs dequantized F32 reference
        let raw_q4 = quantize_q4_0_rows(&w_f32, rows, cols);
        let deq_q4 = decode_tensor_f32(&raw_q4, GgmlType::Q4_0, rows * cols).unwrap();
        let mat_q4 = WeightMatrix::from_raw(&raw_q4, GgmlType::Q4_0, rows, cols).unwrap();
        assert_eq!(mat_q4.byte_len(), rows * (cols / 32) * 18);
        let mut out_q4_s = vec![0.0; rows];
        let mut out_q4_v = vec![0.0; rows];
        mat_q4.matvec(&mut out_q4_s, &x, KernelBackend::Scalar);
        mat_q4.matvec(&mut out_q4_v, &x, KernelBackend::Simd);
        // Reference: dequantized Q4_0 weights dotted with dequantized Q8_0 activations
        // (llama.cpp Q4_0 x Q8_0 semantics).
        for r in 0..rows {
            let ref_dot = dot_f32_scalar(&deq_q4[r * cols..(r + 1) * cols], &deq_x);
            assert!(
                (out_q4_s[r] - ref_dot).abs() <= 1e-4,
                "Q4_0 scalar vs deq(Q4_0 weights) x deq(Q8_0 activations) ref at row {r}: {} vs {ref_dot}",
                out_q4_s[r]
            );
            assert!(
                (out_q4_v[r] - out_q4_s[r]).abs() <= 1e-5,
                "Q4_0 SIMD vs scalar at row {r}: {} vs {}",
                out_q4_v[r],
                out_q4_s[r]
            );
        }

        // Row copy check for Q8_0 and Q4_0
        let mut row_buf = vec![0.0; cols];
        mat_q4.copy_row_f32(5, &mut row_buf);
        for c in 0..cols {
            assert!((row_buf[c] - deq_q4[5 * cols + c]).abs() <= 1e-6);
        }
    }

    #[test]
    fn rejects_non_multiple_of_32_cols_for_quantized_weight_matrix() {
        let raw = vec![0u8; 34 * 2]; // 64 elements total, e.g. 4 rows x 16 cols
        assert!(WeightMatrix::from_raw(&raw, GgmlType::Q8_0, 4, 16).is_err());
        let raw4 = vec![0u8; 18 * 2];
        assert!(WeightMatrix::from_raw(&raw4, GgmlType::Q4_0, 4, 16).is_err());
        let raw4k = vec![0u8; 144]; // 256 elements total, e.g. 2 rows x 128 cols
        assert!(WeightMatrix::from_raw(&raw4k, GgmlType::Q4_K, 2, 128).is_err());
        let raw6k = vec![0u8; 210];
        assert!(WeightMatrix::from_raw(&raw6k, GgmlType::Q6_K, 2, 128).is_err());
    }

    fn make_synthetic_q4_k_rows(rows: usize, cols: usize) -> Vec<u8> {
        assert!(cols.is_multiple_of(256));
        let blocks = (rows * cols) / 256;
        let mut out = Vec::with_capacity(blocks * 144);
        for b in 0..blocks {
            let d = f32_to_f16(0.03 + (b % 5) as f32 * 0.01);
            let dmin = f32_to_f16(0.02 + (b % 3) as f32 * 0.01);
            out.extend_from_slice(&d.to_le_bytes());
            out.extend_from_slice(&dmin.to_le_bytes());
            let mut sc = [0u8; 8];
            let mut mn = [0u8; 8];
            for j in 0..8 {
                sc[j] = ((b * 7 + j * 9 + 3) % 64) as u8;
                mn[j] = ((b * 5 + j * 11 + 1) % 64) as u8;
            }
            let mut scales = [0u8; 12];
            for j in 0..4 {
                scales[j] = (sc[j] & 63) | ((sc[j + 4] >> 4) << 6);
                scales[j + 4] = (mn[j] & 63) | ((mn[j + 4] >> 4) << 6);
                scales[j + 8] = (sc[j + 4] & 0x0F) | ((mn[j + 4] & 0x0F) << 4);
            }
            out.extend_from_slice(&scales);
            for i in 0..128 {
                let lo = ((b * 13 + i * 3 + 1) & 0x0F) as u8;
                let hi = ((b * 17 + i * 5 + 7) & 0x0F) as u8;
                out.push((hi << 4) | lo);
            }
        }
        out
    }

    fn make_synthetic_q6_k_rows(rows: usize, cols: usize) -> Vec<u8> {
        assert!(cols.is_multiple_of(256));
        let blocks = (rows * cols) / 256;
        let mut out = Vec::with_capacity(blocks * 210);
        for b in 0..blocks {
            for i in 0..128 {
                out.push(((b * 23 + i * 19 + 5) & 0xFF) as u8);
            }
            for i in 0..64 {
                out.push(((b * 31 + i * 13 + 11) & 0xFF) as u8);
            }
            for i in 0..16 {
                let s = (((b * 7 + i * 11) % 41) as i8) - 20;
                out.push(s as u8);
            }
            let d = f32_to_f16(0.015 + (b % 4) as f32 * 0.005);
            out.extend_from_slice(&d.to_le_bytes());
        }
        out
    }

    #[test]
    fn packed_q4_k_and_q6_k_matvec_match_dequantized_f32_and_simd_matches_scalar() {
        let rows = 9;
        let cols = 512; // 2 super-blocks of 256
        let mut x = Vec::with_capacity(cols);
        for i in 0..cols {
            x.push((((i * 29 + 7) % 101) as f32 - 50.0) * 0.017);
        }

        // Q4_K
        let raw_q4k = make_synthetic_q4_k_rows(rows, cols);
        let deq_q4k = decode_tensor_f32(&raw_q4k, GgmlType::Q4_K, rows * cols).unwrap();
        let mat_q4k = WeightMatrix::from_raw(&raw_q4k, GgmlType::Q4_K, rows, cols).unwrap();
        assert_eq!(mat_q4k.dtype(), GgmlType::Q4_K);
        assert_eq!(mat_q4k.byte_len(), rows * (cols / 256) * 144);
        let mut out_q4k_s = vec![0.0; rows];
        let mut out_q4k_v = vec![0.0; rows];
        mat_q4k.matvec(&mut out_q4k_s, &x, KernelBackend::Scalar);
        mat_q4k.matvec(&mut out_q4k_v, &x, KernelBackend::Simd);
        let mut q8k_x = vec![BlockQ8K::ZERO; cols / 256];
        quantize_row_q8_k(&x, &mut q8k_x, KernelBackend::Scalar);
        let deq_x: Vec<f32> = q8k_x
            .iter()
            .flat_map(|blk| blk.qs.iter().map(move |&q| blk.d * (q as f32)))
            .collect();
        for r in 0..rows {
            let ref_dot = dot_f32_scalar(&deq_q4k[r * cols..(r + 1) * cols], &deq_x);
            assert!(
                (out_q4k_s[r] - ref_dot).abs() <= 1e-3,
                "Q4_K scalar vs deq(Q4_K) x deq(Q8_K) ref at row {r}: {} vs {ref_dot}",
                out_q4k_s[r]
            );
            assert_eq!(
                out_q4k_v[r].to_bits(),
                out_q4k_s[r].to_bits(),
                "Q4_K SIMD vs scalar not bit-exact at row {r}: {} vs {}",
                out_q4k_v[r],
                out_q4k_s[r]
            );
        }
        let mut row_buf = vec![0.0; cols];
        mat_q4k.copy_row_f32(3, &mut row_buf);
        for c in 0..cols {
            assert!((row_buf[c] - deq_q4k[3 * cols + c]).abs() <= 1e-6);
        }

        // Q6_K
        let raw_q6k = make_synthetic_q6_k_rows(rows, cols);
        let deq_q6k = decode_tensor_f32(&raw_q6k, GgmlType::Q6_K, rows * cols).unwrap();
        let mat_q6k = WeightMatrix::from_raw(&raw_q6k, GgmlType::Q6_K, rows, cols).unwrap();
        assert_eq!(mat_q6k.dtype(), GgmlType::Q6_K);
        assert_eq!(mat_q6k.byte_len(), rows * (cols / 256) * 210);
        let mut out_q6k_s = vec![0.0; rows];
        let mut out_q6k_v = vec![0.0; rows];
        mat_q6k.matvec(&mut out_q6k_s, &x, KernelBackend::Scalar);
        mat_q6k.matvec(&mut out_q6k_v, &x, KernelBackend::Simd);
        for r in 0..rows {
            let ref_dot = dot_f32_scalar(&deq_q6k[r * cols..(r + 1) * cols], &deq_x);
            assert!(
                (out_q6k_s[r] - ref_dot).abs() <= 1e-3,
                "Q6_K scalar vs deq(Q6_K) x deq(Q8_K) ref at row {r}: {} vs {ref_dot}",
                out_q6k_s[r]
            );
            assert_eq!(
                out_q6k_v[r].to_bits(),
                out_q6k_s[r].to_bits(),
                "Q6_K SIMD vs scalar not bit-exact at row {r}: {} vs {}",
                out_q6k_v[r],
                out_q6k_s[r]
            );
        }
        mat_q6k.copy_row_f32(4, &mut row_buf);
        for c in 0..cols {
            assert!((row_buf[c] - deq_q6k[4 * cols + c]).abs() <= 1e-6);
        }
    }
    fn make_synthetic_q5_0_rows(rows: usize, cols: usize) -> Vec<u8> {
        assert!(cols.is_multiple_of(32));
        let blocks = (rows * cols) / 32;
        let mut out = Vec::with_capacity(blocks * 22);
        let mut state = 0x9E37_79B9_u32;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state
        };
        for b in 0..blocks {
            let d = f32_to_f16(0.011 + (b % 7) as f32 * 0.004);
            out.extend_from_slice(&d.to_le_bytes());
            // Include all-zero and all-one high-bit patterns plus pseudo-random ones.
            let qh = match b % 5 {
                0 => 0x0000_0000,
                1 => 0xFFFF_FFFF,
                2 => 0x0000_FFFF,
                3 => 0xFFFF_0000,
                _ => next(),
            };
            out.extend_from_slice(&qh.to_le_bytes());
            for _ in 0..16 {
                out.push((next() >> 11) as u8);
            }
        }
        out
    }

    #[test]
    fn packed_q5_0_matvec_matches_dequantized_f32_and_simd_matches_scalar() {
        // cols = 576 mirrors SmolLM2-135M `dim`, where Q4_K_M falls back to Q5_0.
        for cols in [32usize, 96, 576] {
            let rows = 11;
            let mut x = Vec::with_capacity(cols);
            for i in 0..cols {
                x.push((((i * 23 + 7) % 89) as f32 - 44.0) * 0.017);
            }
            let raw = make_synthetic_q5_0_rows(rows, cols);
            let deq = decode_tensor_f32(&raw, GgmlType::Q5_0, rows * cols).unwrap();
            let mat = WeightMatrix::from_raw(&raw, GgmlType::Q5_0, rows, cols).unwrap();
            assert_eq!(mat.dtype(), GgmlType::Q5_0);
            assert_eq!(mat.byte_len(), rows * (cols / 32) * 22);
            let mut out_s = vec![0.0; rows];
            let mut out_v = vec![0.0; rows];
            mat.matvec(&mut out_s, &x, KernelBackend::Scalar);
            mat.matvec(&mut out_v, &x, KernelBackend::Simd);
            let mut q8_x = vec![0u8; q8_0_quantized_len(cols)];
            quantize_row_q8_0(&x, &mut q8_x, KernelBackend::Scalar);
            let deq_x = decode_tensor_f32(&q8_x, GgmlType::Q8_0, cols).unwrap();
            for r in 0..rows {
                let ref_dot = dot_f32_scalar(&deq[r * cols..(r + 1) * cols], &deq_x);
                assert!(
                    (out_s[r] - ref_dot).abs() <= 1e-3,
                    "Q5_0 scalar vs deq(Q5_0) x deq(Q8_0) ref at row {r} (cols {cols}): {} vs {ref_dot}",
                    out_s[r]
                );
                assert_eq!(
                    out_v[r].to_bits(),
                    out_s[r].to_bits(),
                    "Q5_0 SIMD vs scalar not bit-exact at row {r} (cols {cols}): {} vs {}",
                    out_v[r],
                    out_s[r]
                );
            }
            let mut row_buf = vec![0.0; cols];
            mat.copy_row_f32(2, &mut row_buf);
            for c in 0..cols {
                assert!((row_buf[c] - deq[2 * cols + c]).abs() <= 1e-6);
            }
        }
    }

    fn make_edge_case_q4_k_rows(rows: usize, cols: usize) -> Vec<u8> {
        assert!(cols.is_multiple_of(256));
        let blocks = (rows * cols) / 256;
        let mut out = Vec::with_capacity(blocks * 144);
        // Exercise negative, zero, and positive d/dmin plus boundary 6-bit scales/mins (0, 63)
        // and extreme nibble patterns (all-zero, all-0xF, alternating).
        const D_VALS: [f32; 6] = [-0.045, 0.035, -0.0125, 0.0, 0.0625, -0.02];
        const DMIN_VALS: [f32; 6] = [0.025, -0.03, 0.0, -0.015, 0.04, -0.05];
        for b in 0..blocks {
            let d = f32_to_f16(D_VALS[b % D_VALS.len()]);
            let dmin = f32_to_f16(DMIN_VALS[b % DMIN_VALS.len()]);
            out.extend_from_slice(&d.to_le_bytes());
            out.extend_from_slice(&dmin.to_le_bytes());
            let mut sc = [0u8; 8];
            let mut mn = [0u8; 8];
            for j in 0..8 {
                sc[j] = match (b + j) % 5 {
                    0 => 0,
                    1 => 63,
                    2 => 1,
                    3 => 32,
                    _ => ((b * 13 + j * 17 + 5) % 64) as u8,
                };
                mn[j] = match (b * 2 + j) % 5 {
                    0 => 63,
                    1 => 0,
                    2 => 31,
                    3 => 1,
                    _ => ((b * 11 + j * 7 + 9) % 64) as u8,
                };
            }
            let mut scales = [0u8; 12];
            for j in 0..4 {
                scales[j] = (sc[j] & 63) | ((sc[j + 4] >> 4) << 6);
                scales[j + 4] = (mn[j] & 63) | ((mn[j + 4] >> 4) << 6);
                scales[j + 8] = (sc[j + 4] & 0x0F) | ((mn[j + 4] & 0x0F) << 4);
            }
            out.extend_from_slice(&scales);
            for i in 0..128 {
                let byte = match b % 4 {
                    0 => 0x00,
                    1 => 0xFF,
                    2 => 0xF0,
                    _ => ((((b * 7 + i * 5) & 0x0F) << 4) | ((b * 11 + i * 3 + 1) & 0x0F)) as u8,
                };
                out.push(byte);
            }
        }
        out
    }

    fn make_edge_case_q6_k_rows(rows: usize, cols: usize) -> Vec<u8> {
        assert!(cols.is_multiple_of(256));
        let blocks = (rows * cols) / 256;
        let mut out = Vec::with_capacity(blocks * 210);
        // Exercise negative, zero, and positive d, full i8 scale extremes (-128, -1, 0, 1, 127),
        // and extreme ql/qh patterns covering 6-bit values 0..=63 (biased -32..=31).
        const D_VALS: [f32; 5] = [-0.02, 0.015, 0.0, 0.03, -0.008];
        const SCALE_EDGE: [i8; 8] = [-128, 127, 0, -1, 1, -64, 63, -17];
        for b in 0..blocks {
            for i in 0..128 {
                let byte = match b % 4 {
                    0 => 0x00,
                    1 => 0xFF,
                    2 => 0x5A,
                    _ => ((b * 29 + i * 17 + 3) & 0xFF) as u8,
                };
                out.push(byte);
            }
            for i in 0..64 {
                let byte = match b % 4 {
                    0 => 0x00,
                    1 => 0xFF,
                    2 => 0xAA,
                    _ => ((b * 19 + i * 23 + 7) & 0xFF) as u8,
                };
                out.push(byte);
            }
            for i in 0..16 {
                let s = SCALE_EDGE[(b + i) % SCALE_EDGE.len()];
                out.push(s as u8);
            }
            let d = f32_to_f16(D_VALS[b % D_VALS.len()]);
            out.extend_from_slice(&d.to_le_bytes());
        }
        out
    }

    #[test]
    fn packed_q4_k_and_q6_k_edge_cases_negative_mixed_scales_and_multi_block_simd_matches_scalar() {
        // 256 (1 super-block), 768 (3 super-blocks), 1536 (6 super-blocks, SmolLM2 FFN width)
        for cols in [256usize, 768, 1536] {
            let rows = 7;
            let mut x = Vec::with_capacity(cols);
            for i in 0..cols {
                let sign = if i % 3 == 0 { -1.0 } else { 1.0 };
                x.push(sign * (((i * 31 + 13) % 97) as f32 - 48.0) * 0.013);
            }

            let raw4 = make_edge_case_q4_k_rows(rows, cols);
            let deq4 = decode_tensor_f32(&raw4, GgmlType::Q4_K, rows * cols).unwrap();
            let mat4 = WeightMatrix::from_raw(&raw4, GgmlType::Q4_K, rows, cols).unwrap();
            let mut q8k_x = vec![BlockQ8K::ZERO; cols / 256];
            quantize_row_q8_k(&x, &mut q8k_x, KernelBackend::Scalar);
            let deq_x: Vec<f32> = q8k_x
                .iter()
                .flat_map(|blk| blk.qs.iter().map(move |&q| blk.d * (q as f32)))
                .collect();

            let mut out4_s = vec![0.0; rows];
            let mut out4_v = vec![0.0; rows];
            mat4.matvec(&mut out4_s, &x, KernelBackend::Scalar);
            mat4.matvec(&mut out4_v, &x, KernelBackend::Simd);
            for r in 0..rows {
                let ref_dot = dot_f32_scalar(&deq4[r * cols..(r + 1) * cols], &deq_x);
                let tol = 2e-3 + ref_dot.abs() * 1e-4;
                assert!(
                    (out4_s[r] - ref_dot).abs() <= tol,
                    "Q4_K edge scalar vs deq(Q4_K) x deq(Q8_K) ref row {r} (cols {cols}): {} vs {ref_dot}",
                    out4_s[r]
                );
                assert_eq!(
                    out4_v[r].to_bits(),
                    out4_s[r].to_bits(),
                    "Q4_K edge SIMD vs scalar not bit-exact row {r} (cols {cols}): {} vs {}",
                    out4_v[r],
                    out4_s[r]
                );
            }

            let raw6 = make_edge_case_q6_k_rows(rows, cols);
            let deq6 = decode_tensor_f32(&raw6, GgmlType::Q6_K, rows * cols).unwrap();
            let mat6 = WeightMatrix::from_raw(&raw6, GgmlType::Q6_K, rows, cols).unwrap();
            let mut out6_s = vec![0.0; rows];
            let mut out6_v = vec![0.0; rows];
            mat6.matvec(&mut out6_s, &x, KernelBackend::Scalar);
            mat6.matvec(&mut out6_v, &x, KernelBackend::Simd);
            for r in 0..rows {
                let ref_dot = dot_f32_scalar(&deq6[r * cols..(r + 1) * cols], &deq_x);
                let tol = 2e-3 + ref_dot.abs() * 1e-4;
                assert!(
                    (out6_s[r] - ref_dot).abs() <= tol,
                    "Q6_K edge scalar vs deq(Q6_K) x deq(Q8_K) ref row {r} (cols {cols}): {} vs {ref_dot}",
                    out6_s[r]
                );
                assert_eq!(
                    out6_v[r].to_bits(),
                    out6_s[r].to_bits(),
                    "Q6_K edge SIMD vs scalar not bit-exact row {r} (cols {cols}): {} vs {}",
                    out6_v[r],
                    out6_s[r]
                );
            }
        }
    }

    fn q8_bytes_equal(a: &[u8], b: &[u8]) -> bool {
        a == b
    }

    #[test]
    fn vec_dot_q4_0_q8_0_simd_matches_scalar_bit_exact_and_multi_row_tails() {
        // Cover 1, 2, 3, 4, 5, 6, 7 rows (exercising rows4, rows2, and single-row tails)
        // and extreme Q4_0 nibbles (-8 and +7) against [-127, 127] activations.
        let cols = 128; // 4 blocks of 32
        let mut x = vec![0.0f32; cols];
        for (i, v) in x.iter_mut().enumerate() {
            *v = if i < 32 {
                if i % 2 == 0 { 1.0 } else { -1.0 }
            } else {
                (((i * 29 + 7) % 199) as f32 - 99.0) * 0.017
            };
        }
        for rows in 1..=7 {
            let mut w_f32 = Vec::with_capacity(rows * cols);
            for r in 0..rows {
                for c in 0..cols {
                    let v = if c < 32 {
                        if (r + c) % 2 == 0 { -8.0 } else { 7.0 }
                    } else {
                        ((((r * cols + c) * 41 + 13) % 193) as f32 - 96.0) * 0.019
                    };
                    w_f32.push(v);
                }
            }
            let raw_q4 = quantize_q4_0_rows(&w_f32, rows, cols);
            let mat = WeightMatrix::from_raw(&raw_q4, GgmlType::Q4_0, rows, cols).unwrap();
            let mut out_s = vec![0.0f32; rows];
            let mut out_v = vec![0.0f32; rows];
            mat.matvec(&mut out_s, &x, KernelBackend::Scalar);
            mat.matvec(&mut out_v, &x, KernelBackend::Simd);
            for r in 0..rows {
                assert_eq!(
                    out_s[r].to_bits(),
                    out_v[r].to_bits(),
                    "Q4_0 x Q8_0 SIMD vs scalar not bit-exact for rows={rows}, r={r}: {} vs {}",
                    out_s[r],
                    out_v[r]
                );
            }
            let mut q8_x = vec![0u8; q8_0_quantized_len(cols)];
            quantize_row_q8_0(&x, &mut q8_x, KernelBackend::Scalar);
            let row_bytes = (cols / 32) * 18;
            let direct_s = vec_dot_q4_0_q8_0(&raw_q4[..row_bytes], &q8_x, KernelBackend::Scalar);
            let direct_v = vec_dot_q4_0_q8_0(&raw_q4[..row_bytes], &q8_x, KernelBackend::Simd);
            assert_eq!(direct_s.to_bits(), direct_v.to_bits());
            assert_eq!(direct_s.to_bits(), out_s[0].to_bits());
        }
    }

    #[test]
    fn vec_dot_q5_0_q8_0_simd_matches_scalar_bit_exact_and_multi_row_tails() {
        // Cover 1..=7 rows (exercising rows4, rows2, and single-row tails),
        // multiple block counts (including cols = 576 = 18 blocks for SmolLM2),
        // and edge Q5_0 patterns (qh high bits 0 and 1, -16/+15 extremes, all-zero inputs).
        for cols in [32usize, 96, 128, 576] {
            let mut x = vec![0.0f32; cols];
            for (i, v) in x.iter_mut().enumerate() {
                *v = if i < 32 {
                    if i % 2 == 0 { 1.0 } else { -1.0 }
                } else {
                    (((i * 31 + 11) % 199) as f32 - 99.0) * 0.017
                };
            }
            let mut q8_x = vec![0u8; q8_0_quantized_len(cols)];
            quantize_row_q8_0(&x, &mut q8_x, KernelBackend::Scalar);
            let row_bytes = (cols / 32) * 22;

            for rows in 1..=7 {
                let mut raw = make_synthetic_q5_0_rows(rows, cols);
                // Overwrite block 0 of each row with extreme Q5_0 values:
                // -16 (nibble 0x0, qh bit 0) and +15 (nibble 0xF, qh bit 1)
                // alternating across both low and high halves.
                for r in 0..rows {
                    let blk = &mut raw[r * row_bytes..r * row_bytes + 22];
                    let d = f32_to_f16(0.025 + r as f32 * 0.005);
                    blk[0..2].copy_from_slice(&d.to_le_bytes());
                    let qh: u32 = match r % 4 {
                        0 => 0xAAAA_AAAA,
                        1 => 0x5555_5555,
                        2 => 0x0000_0000,
                        _ => 0xFFFF_FFFF,
                    };
                    blk[2..6].copy_from_slice(&qh.to_le_bytes());
                    for j in 0..16 {
                        let lo = if (qh >> j) & 1 == 1 { 0x0F } else { 0x00 };
                        let hi = if (qh >> (j + 16)) & 1 == 1 { 0xF0 } else { 0x00 };
                        blk[6 + j] = lo | hi;
                    }
                }
                let mat = WeightMatrix::from_raw(&raw, GgmlType::Q5_0, rows, cols).unwrap();
                let mut out_s = vec![0.0f32; rows];
                let mut out_v = vec![0.0f32; rows];
                mat.matvec(&mut out_s, &x, KernelBackend::Scalar);
                mat.matvec(&mut out_v, &x, KernelBackend::Simd);
                for r in 0..rows {
                    assert_eq!(
                        out_s[r].to_bits(),
                        out_v[r].to_bits(),
                        "Q5_0 x Q8_0 SIMD vs scalar not bit-exact for cols={cols}, rows={rows}, r={r}: {} vs {}",
                        out_s[r],
                        out_v[r]
                    );
                    let direct_s = vec_dot_q5_0_q8_0(
                        &raw[r * row_bytes..(r + 1) * row_bytes],
                        &q8_x,
                        KernelBackend::Scalar,
                    );
                    let direct_v = vec_dot_q5_0_q8_0(
                        &raw[r * row_bytes..(r + 1) * row_bytes],
                        &q8_x,
                        KernelBackend::Simd,
                    );
                    assert_eq!(direct_s.to_bits(), direct_v.to_bits());
                    assert_eq!(direct_s.to_bits(), out_s[r].to_bits());
                }
            }
        }

        // All-zero activations and all-zero weights must both yield exact 0.0.
        let z_x = [0.0f32; 64];
        let mut z_q8 = vec![0u8; q8_0_quantized_len(64)];
        quantize_row_q8_0(&z_x, &mut z_q8, KernelBackend::Scalar);
        let nz_w = make_synthetic_q5_0_rows(1, 64);
        let z_w = [0u8; 44];
        let nz_x: Vec<f32> = (0..64).map(|i| (i as f32 - 32.0) * 0.1).collect();
        let mut nz_q8 = vec![0u8; q8_0_quantized_len(64)];
        quantize_row_q8_0(&nz_x, &mut nz_q8, KernelBackend::Scalar);

        for (w, a) in [(&nz_w[..], &z_q8[..]), (&z_w[..], &nz_q8[..]), (&z_w[..], &z_q8[..])] {
            let s = vec_dot_q5_0_q8_0(w, a, KernelBackend::Scalar);
            let v = vec_dot_q5_0_q8_0(w, a, KernelBackend::Simd);
            assert_eq!(s, 0.0);
            assert_eq!(v, 0.0);
            assert_eq!(s.to_bits(), v.to_bits());
        }
    }

    #[test]
    fn quantize_row_q8_0_zero_block_is_zero() {
        let x = [0.0f32; 32];
        let mut scalar = [0xAAu8; 34];
        let mut simd = [0x55u8; 34];
        quantize_row_q8_0(&x, &mut scalar, KernelBackend::Scalar);
        quantize_row_q8_0(&x, &mut simd, KernelBackend::Simd);
        assert_eq!(&scalar[..2], &[0, 0], "zero block scale must be +0");
        assert!(scalar[2..].iter().all(|&b| b == 0));
        assert!(q8_bytes_equal(&scalar, &simd));
    }

    #[test]
    fn quantize_row_q8_0_extremes_and_ties_match_simd() {
        // amax = 127 so d = 1 and the stored values are the inputs themselves,
        // including the clamp limits and exact half-way ties.
        let mut x = [0.0f32; 64];
        let pattern = [
            127.0, -127.0, 126.5, -126.5, 0.5, -0.5, 1.5, -1.5, 2.5, -2.5, 63.5, -63.5, 0.499,
            -0.499, 1.0, -1.0, 3.0, -3.0, 64.0, -64.0, 100.25, -100.25, 12.75, -12.75, 0.0, -0.0,
            8.5, -8.5, 9.5, -9.5, 10.5, -10.5,
        ];
        x[..32].copy_from_slice(&pattern);
        // Second block: values beyond the representable range are clamped by amax,
        // and a large magnitude sets the scale.
        for (i, slot) in x[32..].iter_mut().enumerate() {
            *slot = if i % 2 == 0 { 1000.0 } else { -1000.0 };
        }
        x[32] = 2500.0;
        let mut scalar = [0u8; 68];
        let mut simd = [0u8; 68];
        quantize_row_q8_0(&x, &mut scalar, KernelBackend::Scalar);
        quantize_row_q8_0(&x, &mut simd, KernelBackend::Simd);
        assert!(
            q8_bytes_equal(&scalar, &simd),
            "scalar {:?} simd {:?}",
            scalar,
            simd
        );
        let q: Vec<i8> = scalar[2..34].iter().map(|&b| b as i8).collect();
        assert_eq!(q[0], 127);
        assert_eq!(q[1], -127);
        assert!(q.iter().all(|&v| (-127..=127).contains(&v)));
        let q2: Vec<i8> = scalar[36..68].iter().map(|&b| b as i8).collect();
        assert_eq!(q2[0], 127);
        assert!(q2[1..].iter().all(|&v| v == -51 || v == 51));
    }

    #[test]
    fn q8_0_q8_0_dot_matches_integer_reference_and_simd() {
        let cols = 160;
        let mut w = vec![0.0f32; cols];
        let mut x = vec![0.0f32; cols];
        for i in 0..cols {
            w[i] = ((i * 17 % 29) as f32 - 14.0) * 0.37;
            x[i] = ((i * 11 % 31) as f32 - 15.0) * 0.21;
        }
        // Force edge blocks: zeros, extremes.
        for v in &mut x[..32] {
            *v = 0.0;
        }
        w[32] = 50.0;
        w[33] = -50.0;
        x[64] = 9.0;
        x[65] = -9.0;

        let mut qw = vec![0u8; q8_0_quantized_len(cols)];
        let mut qx_s = vec![0u8; q8_0_quantized_len(cols)];
        let mut qx_v = vec![0u8; q8_0_quantized_len(cols)];
        quantize_row_q8_0(&w, &mut qw, KernelBackend::Scalar);
        quantize_row_q8_0(&x, &mut qx_s, KernelBackend::Scalar);
        quantize_row_q8_0(&x, &mut qx_v, KernelBackend::Simd);
        assert_eq!(qx_s, qx_v);

        let mut reference = 0.0f32;
        for b in 0..cols / 32 {
            let wb = &qw[b * 34..(b + 1) * 34];
            let ab = &qx_s[b * 34..(b + 1) * 34];
            let mut sumi = 0i32;
            for i in 0..32 {
                sumi += (wb[2 + i] as i8 as i32) * (ab[2 + i] as i8 as i32);
            }
            let dw = f16_to_f32(u16::from_le_bytes([wb[0], wb[1]]));
            let da = f16_to_f32(u16::from_le_bytes([ab[0], ab[1]]));
            reference += (sumi as f32) * (dw * da);
        }
        let ds = vec_dot_q8_0_q8_0(&qw, &qx_s, KernelBackend::Scalar);
        let dv = vec_dot_q8_0_q8_0(&qw, &qx_v, KernelBackend::Simd);
        assert_eq!(
            ds.to_bits(),
            reference.to_bits(),
            "scalar {ds} ref {reference}"
        );
        assert!(
            (dv - ds).abs() <= 1e-4 + ds.abs() * 1e-5,
            "simd {dv} scalar {ds}"
        );

        // All-zero activation block contributes nothing and stays finite.
        let zero = [0.0f32; 32];
        let mut qz = [0u8; 34];
        quantize_row_q8_0(&zero, &mut qz, KernelBackend::Scalar);
        let dz = vec_dot_q8_0_q8_0(&qw[..34], &qz, KernelBackend::Simd);
        assert_eq!(dz, 0.0);
    }

    #[test]
    fn q8_0_matvec_reuses_activation_quantization_across_rows() {
        let rows = 5;
        let cols = 96;
        let mut raw = vec![0u8; rows * (cols / 32) * 34];
        for (i, b) in raw.iter_mut().enumerate() {
            *b = (i * 13 % 251) as u8;
        }
        // Keep scales finite: overwrite each block scale with 0x2C00 (0.0625).
        for blk in raw.chunks_mut(34) {
            blk[0] = 0x00;
            blk[1] = 0x2C;
        }
        let mat = WeightMatrix::from_raw(&raw, GgmlType::Q8_0, rows, cols).unwrap();
        let x: Vec<f32> = (0..cols)
            .map(|i| ((i * 7 % 19) as f32 - 9.0) * 0.15)
            .collect();
        let mut qx = vec![0u8; q8_0_quantized_len(cols)];
        quantize_row_q8_0(&x, &mut qx, KernelBackend::Scalar);
        let mut out_s = vec![0.0f32; rows];
        let mut out_v = vec![0.0f32; rows];
        mat.matvec(&mut out_s, &x, KernelBackend::Scalar);
        mat.matvec(&mut out_v, &x, KernelBackend::Simd);
        let row_bytes = (cols / 32) * 34;
        for r in 0..rows {
            let expect = vec_dot_q8_0_q8_0(
                &raw[r * row_bytes..(r + 1) * row_bytes],
                &qx,
                KernelBackend::Scalar,
            );
            assert_eq!(out_s[r].to_bits(), expect.to_bits(), "row {r}");
            assert!(
                (out_v[r] - out_s[r]).abs() <= 1e-4 + out_s[r].abs() * 1e-5,
                "simd row {r}: {} vs {}",
                out_v[r],
                out_s[r]
            );
        }
    }

    #[test]
    fn block_q8_k_layout_and_zero_quantization() {
        assert_eq!(core::mem::size_of::<BlockQ8K>(), 292);
        let x = [0.0f32; 256];
        let mut s = [BlockQ8K { d: 1.0, qs: [7; 256], bsums: [9; 16] }];
        let mut v = [BlockQ8K { d: -2.0, qs: [-3; 256], bsums: [-5; 16] }];
        quantize_row_q8_k(&x, &mut s, KernelBackend::Scalar);
        quantize_row_q8_k(&x, &mut v, KernelBackend::Simd);
        assert_eq!(s[0], BlockQ8K::ZERO);
        assert_eq!(v[0], BlockQ8K::ZERO);
    }

    #[test]
    fn quantize_row_q8_k_scales_bsums_ties_and_simd_bit_exact() {
        let mut x = [0.0f32; 512];
        // Block 0: negative max (-127.0) so iscale = +1.0, d = +1.0, ties-to-even tested directly.
        let pat = [
            -127.0, 127.0, 0.5, -0.5, 1.5, -1.5, 2.5, -2.5, 3.5, -3.5, 126.5, -126.5, 0.499,
            -0.499, 10.0, -10.0,
        ];
        for g in 0..16 {
            for l in 0..16 {
                x[g * 16 + l] = pat[(l + g) % 16];
            }
        }
        // Force first max to be -127.0 at index 0.
        x[0] = -127.0;
        // Block 1: positive max (+254.0) so iscale = -0.5, d = -2.0.
        for (i, slot) in x[256..].iter_mut().enumerate() {
            *slot = ((i as i32 % 33) - 16) as f32 * 7.5;
        }
        x[256 + 17] = 254.0;

        let mut s = [BlockQ8K::ZERO; 2];
        let mut v = [BlockQ8K::ZERO; 2];
        quantize_row_q8_k(&x, &mut s, KernelBackend::Scalar);
        quantize_row_q8_k(&x, &mut v, KernelBackend::Simd);
        assert_eq!(s[0].d.to_bits(), v[0].d.to_bits());
        assert_eq!(s[1].d.to_bits(), v[1].d.to_bits());
        assert_eq!(s, v);

        assert_eq!(s[0].d, 1.0);
        assert_eq!(s[0].qs[0], -127);
        assert_eq!(s[0].qs[1], 127);
        assert_eq!(s[0].qs[2], 0); // 0.5 -> 0 (ties to even)
        assert_eq!(s[0].qs[3], 0); // -0.5 -> 0
        assert_eq!(s[0].qs[4], 2); // 1.5 -> 2
        assert_eq!(s[0].qs[5], -2); // -1.5 -> -2
        assert_eq!(s[0].qs[6], 2); // 2.5 -> 2
        assert_eq!(s[0].qs[7], -2); // -2.5 -> -2
        assert_eq!(s[1].d, -2.0);
        assert_eq!(s[1].qs[17], -127);

        for blk in &s {
            for g in 0..16 {
                let expect: i16 = blk.qs[g * 16..(g + 1) * 16].iter().map(|&q| q as i16).sum();
                assert_eq!(blk.bsums[g], expect);
            }
        }
    }

    #[test]
    fn vec_dot_q4_k_and_q6_k_q8_k_simd_matches_scalar_bit_exact_and_multi_row_tails() {
        // Cover 1..=7 rows (rows4, rows2, and single-row tails) and > Q8_K_STACK_BLOCKS width.
        for cols in [512usize, (Q8_K_STACK_BLOCKS + 2) * 256] {
            let x: Vec<f32> = (0..cols)
                .map(|i| ((i * 23 + 5) % 89) as f32 * 0.019 - 0.85)
                .collect();
            let mut q8_s = vec![BlockQ8K::ZERO; cols / 256];
            let mut q8_v = vec![BlockQ8K::ZERO; cols / 256];
            quantize_row_q8_k(&x, &mut q8_s, KernelBackend::Scalar);
            quantize_row_q8_k(&x, &mut q8_v, KernelBackend::Simd);
            assert_eq!(q8_s, q8_v);

            let row_counts: &[usize] = if cols == 512 { &[1, 2, 3, 4, 5, 6, 7] } else { &[3] };
            for &rows in row_counts {
                let raw4 = make_edge_case_q4_k_rows(rows, cols);
                let mat4 = WeightMatrix::from_raw(&raw4, GgmlType::Q4_K, rows, cols).unwrap();
                let mut out4_s = vec![0.0f32; rows];
                let mut out4_v = vec![0.0f32; rows];
                mat4.matvec(&mut out4_s, &x, KernelBackend::Scalar);
                mat4.matvec(&mut out4_v, &x, KernelBackend::Simd);
                let rb4 = (cols / 256) * 144;
                for r in 0..rows {
                    assert_eq!(
                        out4_s[r].to_bits(),
                        out4_v[r].to_bits(),
                        "Q4_K x Q8_K SIMD vs scalar mismatch cols={cols} rows={rows} r={r}"
                    );
                    let direct_s = vec_dot_q4_k_q8_k(&raw4[r * rb4..(r + 1) * rb4], &q8_s, KernelBackend::Scalar);
                    let direct_v = vec_dot_q4_k_q8_k(&raw4[r * rb4..(r + 1) * rb4], &q8_v, KernelBackend::Simd);
                    assert_eq!(direct_s.to_bits(), out4_s[r].to_bits());
                    assert_eq!(direct_v.to_bits(), out4_s[r].to_bits());
                }

                let raw6 = make_edge_case_q6_k_rows(rows, cols);
                let mat6 = WeightMatrix::from_raw(&raw6, GgmlType::Q6_K, rows, cols).unwrap();
                let mut out6_s = vec![0.0f32; rows];
                let mut out6_v = vec![0.0f32; rows];
                mat6.matvec(&mut out6_s, &x, KernelBackend::Scalar);
                mat6.matvec(&mut out6_v, &x, KernelBackend::Simd);
                let rb6 = (cols / 256) * 210;
                for r in 0..rows {
                    assert_eq!(
                        out6_s[r].to_bits(),
                        out6_v[r].to_bits(),
                        "Q6_K x Q8_K SIMD vs scalar mismatch cols={cols} rows={rows} r={r}"
                    );
                    let direct_s = vec_dot_q6_k_q8_k(&raw6[r * rb6..(r + 1) * rb6], &q8_s, KernelBackend::Scalar);
                    let direct_v = vec_dot_q6_k_q8_k(&raw6[r * rb6..(r + 1) * rb6], &q8_v, KernelBackend::Simd);
                    assert_eq!(direct_s.to_bits(), out6_s[r].to_bits());
                    assert_eq!(direct_v.to_bits(), out6_s[r].to_bits());
                }
            }
        }
    }
}
