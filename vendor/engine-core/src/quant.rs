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
use crate::gguf::{GgmlType, GgufFile};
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
        }
    }

    pub fn dtype(&self) -> GgmlType {
        match self {
            Self::F32 { .. } => GgmlType::F32,
            Self::F16 { .. } => GgmlType::F16,
            Self::Q8_0 { .. } => GgmlType::Q8_0,
            Self::Q4_0 { .. } => GgmlType::Q4_0,
        }
    }

    pub fn rows(&self) -> usize {
        match *self {
            Self::F32 { rows, .. }
            | Self::F16 { rows, .. }
            | Self::Q8_0 { rows, .. }
            | Self::Q4_0 { rows, .. } => rows,
        }
    }

    pub fn cols(&self) -> usize {
        match *self {
            Self::F32 { cols, .. }
            | Self::F16 { cols, .. }
            | Self::Q8_0 { cols, .. }
            | Self::Q4_0 { cols, .. } => cols,
        }
    }

    /// Exact in-memory byte size of the stored weight buffer.
    pub fn byte_len(&self) -> usize {
        match self {
            Self::F32 { data, .. } => data.len() * core::mem::size_of::<f32>(),
            Self::F16 { data, .. } => data.len() * core::mem::size_of::<u16>(),
            Self::Q8_0 { data, .. } => data.len(),
            Self::Q4_0 { data, .. } => data.len(),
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
                let row_bytes = (cols / 32) * 34;
                for (i, slot) in out_slice.iter_mut().enumerate() {
                    let r = row_start + i;
                    let row = &data[r * row_bytes..(r + 1) * row_bytes];
                    *slot = dot_q8_0(row, x, use_simd);
                }
            }
            Self::Q4_0 { data, .. } => {
                let row_bytes = (cols / 32) * 18;
                for (i, slot) in out_slice.iter_mut().enumerate() {
                    let r = row_start + i;
                    let row = &data[r * row_bytes..(r + 1) * row_bytes];
                    *slot = dot_q4_0(row, x, use_simd);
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

// ============================================================================
// x86_64 AVX2 + FMA kernels (runtime-detected in no_std via CPUID + XGETBV)
// ============================================================================

#[cfg(target_arch = "x86_64")]
fn x86_avx2_fma_supported() -> bool {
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
        for r in 0..rows {
            let ref_dot = dot_f32_scalar(&deq_q8[r * cols..(r + 1) * cols], &x);
            assert!(
                (out_q8_s[r] - ref_dot).abs() <= 1e-5,
                "Q8_0 scalar vs deq ref at row {r}: {} vs {ref_dot}",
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
        for r in 0..rows {
            let ref_dot = dot_f32_scalar(&deq_q4[r * cols..(r + 1) * cols], &x);
            assert!(
                (out_q4_s[r] - ref_dot).abs() <= 1e-5,
                "Q4_0 scalar vs deq ref at row {r}: {} vs {ref_dot}",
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
    }
}
