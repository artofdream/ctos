//! Pure-Rust `no_std` scalar floating-point math helpers.
//!
//! `core` in `#![no_std]` does not provide libm transcendentals (`sqrt`, `exp`,
//! `ln`, `sin`, `cos`, `powf`). These helpers compute in `f64` internally so
//! `f32` outputs match IEEE-754 libm results to within ~1e-6 without any
//! external crate dependencies.

use core::f64::consts::{FRAC_PI_2, LN_2};

/// IEEE-754 binary16 (`f16`) to binary32 (`f32`) conversion.
pub fn f16_to_f32(bits: u16) -> f32 {
    let sign = u32::from(bits >> 15) << 31;
    let exp = u32::from((bits >> 10) & 0x1F);
    let frac = u32::from(bits & 0x03FF);

    let out_bits = if exp == 0 {
        if frac == 0 {
            sign
        } else {
            // Subnormal f16 -> normal f32
            let mut m = frac;
            let mut e: i32 = -14;
            while (m & 0x0400) == 0 {
                m <<= 1;
                e -= 1;
            }
            m &= 0x03FF;
            let f32_exp = ((e + 127) as u32) << 23;
            sign | f32_exp | (m << 13)
        }
    } else if exp == 0x1F {
        // Infinity or NaN
        if frac == 0 {
            sign | (0xFF << 23)
        } else {
            sign | (0xFF << 23) | (1 << 22) | (frac << 13)
        }
    } else {
        let f32_exp = (exp + 112) << 23;
        sign | f32_exp | (frac << 13)
    };

    f32::from_bits(out_bits)
}

/// IEEE-754 binary32 (`f32`) to binary16 (`f16`) round-to-nearest-even conversion.
pub fn f32_to_f16(val: f32) -> u16 {
    let bits = val.to_bits();
    let sign = ((bits >> 16) & 0x8000) as u16;
    let exp = ((bits >> 23) & 0xFF) as i32;
    let frac = bits & 0x007F_FFFF;

    if exp == 0xFF {
        if frac == 0 {
            return sign | 0x7C00; // Inf
        }
        let payload = ((frac >> 13) as u16).max(1);
        return sign | 0x7E00 | (payload & 0x01FF); // qNaN
    }

    let unbiased = exp - 127;
    if unbiased > 15 {
        return sign | 0x7C00; // Overflow -> Inf
    }
    if unbiased < -25 {
        return sign; // Underflow -> signed zero
    }
    if unbiased == -25 {
        // Exact halfway to smallest subnormal 2^-24 is 2^-25 (frac == 0), which ties to even (0).
        // Any strictly larger magnitude (frac > 0) rounds up to 0x0001.
        return if frac > 0 { sign | 1 } else { sign };
    }
    if unbiased < -14 {
        // Subnormal f16
        let mant = frac | 0x0080_0000;
        let shift = (-14 - unbiased + 13) as u32;
        let half = 1u32 << (shift - 1);
        let rem_mask = (1u32 << shift) - 1;
        let rem = mant & rem_mask;
        let mut q = mant >> shift;
        if rem > half || (rem == half && (q & 1) == 1) {
            q += 1;
        }
        return sign | (q as u16);
    }

    // Normal f16 with round-to-nearest-even
    let mut f16_exp = (unbiased + 15) as u32;
    let mut f16_frac = frac >> 13;
    let rem = frac & 0x1FFF;
    if rem > 0x1000 || (rem == 0x1000 && (f16_frac & 1) == 1) {
        f16_frac += 1;
        if f16_frac == 0x0400 {
            f16_frac = 0;
            f16_exp += 1;
            if f16_exp >= 0x1F {
                return sign | 0x7C00;
            }
        }
    }
    sign | ((f16_exp as u16) << 10) | (f16_frac as u16)
}

/// Square root in `f64` using bit-level initial estimate + Newton-Raphson.
pub fn sqrt_f64(x: f64) -> f64 {
    if x < 0.0 || x.is_nan() {
        return f64::NAN;
    }
    if x == 0.0 || x.is_infinite() {
        return x;
    }
    // Halve the unbiased exponent for a close initial estimate.
    let bits = x.to_bits();
    let exp = ((bits >> 52) & 0x7FF) as i64 - 1023;
    let half_exp = ((exp >> 1) + 1023) as u64;
    let mut y = f64::from_bits((half_exp << 52) | (bits & 0x000F_FFFF_FFFF_FFFF));
    for _ in 0..8 {
        y = 0.5 * (y + x / y);
    }
    y
}

/// Square root in `f32`.
pub fn sqrt_f32(x: f32) -> f32 {
    sqrt_f64(f64::from(x)) as f32
}

/// Floor of `f64` without `std`.
fn floor_f64(x: f64) -> f64 {
    if !x.is_finite() {
        return x;
    }
    let truncated = (x as i64) as f64;
    if x < truncated {
        truncated - 1.0
    } else {
        truncated
    }
}

/// Round to nearest integer in `f64` without `std`.
fn round_f64(x: f64) -> f64 {
    if !x.is_finite() {
        return x;
    }
    if x >= 0.0 {
        floor_f64(x + 0.5)
    } else {
        -floor_f64(-x + 0.5)
    }
}

/// Exponential `e^x` in `f64` via range reduction `x = k * ln(2) + r`.
pub fn exp_f64(x: f64) -> f64 {
    if x.is_nan() {
        return f64::NAN;
    }
    if x > 709.78 {
        return f64::INFINITY;
    }
    if x < -745.13 {
        return 0.0;
    }

    let k = round_f64(x / LN_2) as i64;
    let r = x - (k as f64) * LN_2;

    // 13-term Horner polynomial for exp(r) on |r| <= ln(2)/2 (~0.3466)
    let mut p = 1.0 / 6_227_020_800.0; // 1/13!
    p = p * r + 1.0 / 479_001_600.0; // 1/12!
    p = p * r + 1.0 / 39_916_800.0; // 1/11!
    p = p * r + 1.0 / 3_628_800.0; // 1/10!
    p = p * r + 1.0 / 362_880.0; // 1/9!
    p = p * r + 1.0 / 40_320.0; // 1/8!
    p = p * r + 1.0 / 5_040.0; // 1/7!
    p = p * r + 1.0 / 720.0; // 1/6!
    p = p * r + 1.0 / 120.0; // 1/5!
    p = p * r + 1.0 / 24.0; // 1/4!
    p = p * r + 1.0 / 6.0; // 1/3!
    p = p * r + 0.5; // 1/2!
    p = p * r + 1.0; // 1/1!
    p = p * r + 1.0; // 1/0!

    // Multiply by 2^k safely (split if near subnormal range)
    if k < -1022 {
        let scale1 = f64::from_bits(((k + 512 + 1023) as u64) << 52);
        let scale2 = f64::from_bits(((-512 + 1023) as u64) << 52);
        (p * scale1) * scale2
    } else {
        let scale = f64::from_bits(((k + 1023) as u64) << 52);
        p * scale
    }
}

/// Exponential `e^x` in `f32`.
pub fn exp_f32(x: f32) -> f32 {
    exp_f64(f64::from(x)) as f32
}

/// Natural logarithm `ln(x)` in `f64` for `x > 0`.
pub fn ln_f64(x: f64) -> f64 {
    if x.is_nan() || x < 0.0 {
        return f64::NAN;
    }
    if x == 0.0 {
        return f64::NEG_INFINITY;
    }
    if x.is_infinite() {
        return f64::INFINITY;
    }

    let bits = x.to_bits();
    let mut e = ((bits >> 52) & 0x7FF) as i64 - 1023;
    let mut m = f64::from_bits((1023u64 << 52) | (bits & 0x000F_FFFF_FFFF_FFFF));

    // Reduce m into [sqrt(0.5), sqrt(2)] so |(m-1)/(m+1)| <= 0.1716
    if m > core::f64::consts::SQRT_2 {
        m *= 0.5;
        e += 1;
    }

    let u = (m - 1.0) / (m + 1.0);
    let u2 = u * u;
    let mut term = u;
    let mut sum = u;
    for k in 1..=9 {
        term *= u2;
        sum += term / ((2 * k + 1) as f64);
    }
    2.0 * sum + (e as f64) * LN_2
}

/// Real power `base^exp` in `f64` for `base > 0`.
pub fn pow_f64(base: f64, exp: f64) -> f64 {
    if exp == 0.0 {
        return 1.0;
    }
    if base <= 0.0 {
        return f64::NAN;
    }
    exp_f64(exp * ln_f64(base))
}

/// Simultaneous `(sin(x), cos(x))` in `f64` via range reduction modulo `pi/2`.
pub fn sin_cos_f64(x: f64) -> (f64, f64) {
    if !x.is_finite() {
        return (f64::NAN, f64::NAN);
    }
    let q = round_f64(x / FRAC_PI_2) as i64;
    let r = x - (q as f64) * FRAC_PI_2;
    let r2 = r * r;

    // sin(r) Taylor series up to r^15 / 15!
    let s = r
        * (1.0
            + r2 * (-1.0 / 6.0
                + r2 * (1.0 / 120.0
                    + r2 * (-1.0 / 5_040.0
                        + r2 * (1.0 / 362_880.0
                            + r2 * (-1.0 / 39_916_800.0
                                + r2 * (1.0 / 6_227_020_800.0
                                    + r2 * (-1.0 / 1_307_674_368_000.0))))))));

    // cos(r) Taylor series up to r^14 / 14!
    let c = 1.0
        + r2 * (-0.5
            + r2 * (1.0 / 24.0
                + r2 * (-1.0 / 720.0
                    + r2 * (1.0 / 40_320.0
                        + r2 * (-1.0 / 3_628_800.0
                            + r2 * (1.0 / 479_001_600.0 + r2 * (-1.0 / 87_178_291_200.0)))))));

    match q.rem_euclid(4) {
        0 => (s, c),
        1 => (c, -s),
        2 => (-s, -c),
        _ => (-c, s),
    }
}

/// Simultaneous `(sin(x), cos(x))` in `f32`.
pub fn sin_cos_f32(x: f32) -> (f32, f32) {
    let (s, c) = sin_cos_f64(f64::from(x));
    (s as f32, c as f32)
}

/// Simultaneous `(sin(x), cos(x))` for an `f32` angle, reproducing the glibc
/// `sincosf` results that the llama.cpp CPU backend gets from libm on Linux.
///
/// This is an independent pure-Rust implementation of the same range reduction
/// and polynomials (worst-case error about 0.56 ulp), so it needs no libm and
/// stays usable on bare-metal `no_std` targets. RoPE angles are non-negative,
/// but negative inputs are handled as well.
#[inline]
pub fn glibc_sincosf(y: f32) -> (f32, f32) {
    // Polynomial coefficients, laid out as [sin entry, cos-swapped entry].
    const SIGN: [f64; 4] = [1.0, -1.0, -1.0, 1.0];
    const HPI_INV: f64 = f64::from_bits(0x4164_5F30_6DC9_C883); // (2/pi) * 2^24
    const HPI: f64 = f64::from_bits(0x3FF9_21FB_5444_2D18); // pi/2
    const C: [[f64; 5]; 2] = [
        [
            f64::from_bits(0x3FF0_0000_0000_0000),
            f64::from_bits(0xBFDF_FFFF_FD0C_621C),
            f64::from_bits(0x3FA5_5553_E106_8F19),
            f64::from_bits(0xBF56_C087_E89A_359D),
            f64::from_bits(0x3EF9_9343_027B_F8C3),
        ],
        [
            f64::from_bits(0xBFF0_0000_0000_0000),
            f64::from_bits(0x3FDF_FFFF_FD0C_621C),
            f64::from_bits(0xBFA5_5553_E106_8F19),
            f64::from_bits(0x3F56_C087_E89A_359D),
            f64::from_bits(0xBEF9_9343_027B_F8C3),
        ],
    ];
    const S: [f64; 3] = [
        f64::from_bits(0xBFC5_5554_5995_A603),
        f64::from_bits(0x3F81_1076_0523_0BC4),
        f64::from_bits(0xBF29_94EB_3774_CF24),
    ];
    const PIO4: f32 = f32::from_bits(0x3F49_0FDB);

    let ax = y.abs();
    let x0 = f64::from(y);
    let (x, n, sel) = if ax < PIO4 {
        if ax < f32::from_bits(0x3980_0000) {
            // |y| < 2^-12: sin(y) rounds to y, cos(y) rounds to 1.
            return (y, 1.0);
        }
        (x0, 0i32, 0usize)
    } else if ax < 120.0 {
        let r = x0 * HPI_INV;
        let n = ((r as i32).wrapping_add(0x0080_0000)) >> 24;
        let x = x0 - f64::from(n) * HPI;
        (x * SIGN[(n & 3) as usize], n, ((n & 2) >> 1) as usize)
    } else if y.is_finite() {
        let (x, n) = reduce_large_pio2(y.to_bits());
        let sign = (y.to_bits() >> 31) as i32;
        let ns = n.wrapping_add(sign);
        (x * SIGN[(ns & 3) as usize], n, ((ns & 2) >> 1) as usize)
    } else {
        return (f32::NAN, f32::NAN);
    };

    let c = &C[sel];
    let x2 = x * x;
    let x3 = x2 * x;
    let x4 = x2 * x2;
    let c2 = c[3] + x2 * c[4];
    let s1 = S[1] + x2 * S[2];
    let c1 = c[0] + x2 * c[1];
    let x5 = x3 * x2;
    let x6 = x4 * x2;
    let sv = (x + x3 * S[0]) + x5 * s1;
    let cv = (c1 + x4 * c[2]) + x6 * c2;
    // Odd quadrants swap the sine and cosine polynomials.
    if n & 1 != 0 {
        (cv as f32, sv as f32)
    } else {
        (sv as f32, cv as f32)
    }
}

/// Large-argument reduction of an `f32` bit pattern modulo pi/2, returning the
/// reduced angle in `[-pi/4, pi/4]` and the quadrant. Uses 4/pi to 192 bits.
fn reduce_large_pio2(bits: u32) -> (f64, i32) {
    const INV_PIO4: [u32; 24] = [
        0xa2, 0xa2f9, 0xa2f983, 0xa2f9836e, 0xf9836e4e, 0x836e4e44, 0x6e4e4415, 0x4e441529,
        0x441529fc, 0x1529fc27, 0x29fc2757, 0xfc2757d1, 0x2757d1f5, 0x57d1f534, 0xd1f534dd,
        0xf534ddc0, 0x34ddc0db, 0xddc0db62, 0xc0db6295, 0xdb629599, 0x6295993c, 0x95993c43,
        0x993c4390, 0x3c439041,
    ];
    const PI63: f64 = f64::from_bits(0x3C19_21FB_5444_2D18); // 2*pi * 2^-64
    let idx = ((bits >> 26) & 15) as usize;
    let shift = (bits >> 23) & 7;
    let mut xi = (bits & 0x00ff_ffff) | 0x0080_0000;
    xi <<= shift;
    let xi = u64::from(xi);
    let res0 = xi * u64::from(INV_PIO4[idx]);
    let res1 = xi * u64::from(INV_PIO4[idx + 4]);
    let res2 = xi * u64::from(INV_PIO4[idx + 8]);
    let mut res0 = (res2 >> 32) | (res0 << 32);
    res0 = res0.wrapping_add(res1);
    let n = res0.wrapping_add(1u64 << 61) >> 62;
    res0 = res0.wrapping_sub(n << 62);
    ((res0 as i64 as f64) * PI63, n as i32)
}

/// Single-precision exp(x) approximation used by the ggml CPU backend of
/// llama.cpp for vectorized SiLU (Arm optimized-routines polynomial).
/// The AVX-512 path reconstructs the result with scalef; this scalar version
/// uses the same polynomial and exact scaling by a power of two.
#[inline]
pub fn ggml_expf(x: f32) -> f32 {
    let r = f32::from_bits(0x4b40_0000); // 0x1.8p23
    let z = crate::quant::fma_f32(x, f32::from_bits(0x3fb8_aa3b), r); // log2(e)
    let n = z - r;
    let b = crate::quant::fma_f32(
        -n,
        f32::from_bits(0x35bf_be8e), // low part of ln 2
        crate::quant::fma_f32(-n, f32::from_bits(0x3f31_7200), x), // high part of ln 2
    );
    let u = b * b;
    let p1 = crate::quant::fma_f32(f32::from_bits(0x3c07_2010), b, f32::from_bits(0x3d2b_9f17));
    let p2 = crate::quant::fma_f32(f32::from_bits(0x3e2a_af33), b, f32::from_bits(0x3eff_fedb));
    let p3 = crate::quant::fma_f32(f32::from_bits(0x3f7f_fff6), b, 1.0);
    let j = crate::quant::fma_f32(crate::quant::fma_f32(p1, u, p2), u, p3);
    let res = scale_pow2_f32(j, n);
    if n.abs() > 192.0 {
        if n <= 0.0 { 0.0 } else { f32::INFINITY }
    } else {
        res
    }
}

/// j * 2^n for integral n held in an f32, matching _mm512_scalef_ps.
#[inline]
fn scale_pow2_f32(j: f32, n: f32) -> f32 {
    let ni = n as i32;
    if ni > 127 {
        (j * exp2i_f32(127)) * exp2i_f32(ni - 127)
    } else if ni < -126 {
        (j * exp2i_f32(-126)) * exp2i_f32(ni + 126)
    } else {
        j * exp2i_f32(ni)
    }
}

#[inline]
fn exp2i_f32(k: i32) -> f32 {
    if k > 127 {
        f32::INFINITY
    } else if k < -149 {
        0.0
    } else if k >= -126 {
        f32::from_bits(((k + 127) as u32) << 23)
    } else {
        f32::from_bits(1u32 << (k + 149))
    }
}

/// SiLU (Swish-1) activation: x / (1 + exp(-x)), evaluated with the same
/// single-precision polynomial exp that llama.cpp uses in its vectorized
/// SwiGLU kernel.
pub fn silu_f32(x: f32) -> f32 {
    x / (1.0 + ggml_expf(-x))
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "fma")]
#[inline]
pub(crate) unsafe fn fma_ss_x86(a: f32, b: f32, c: f32) -> f32 {
    let r = core::arch::x86_64::_mm_fmadd_ss(
        core::arch::x86_64::_mm_set_ss(a),
        core::arch::x86_64::_mm_set_ss(b),
        core::arch::x86_64::_mm_set_ss(c),
    );
    core::arch::x86_64::_mm_cvtss_f32(r)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "fma")]
#[inline]
pub(crate) unsafe fn ggml_expf_x86_fma(x: f32) -> f32 {
    let r = f32::from_bits(0x4b40_0000); // 0x1.8p23
    let z = unsafe { fma_ss_x86(x, f32::from_bits(0x3fb8_aa3b), r) };
    let n = z - r;
    let b = unsafe {
        fma_ss_x86(
            -n,
            f32::from_bits(0x35bf_be8e),
            fma_ss_x86(-n, f32::from_bits(0x3f31_7200), x),
        )
    };
    let u = b * b;
    let p1 = unsafe { fma_ss_x86(f32::from_bits(0x3c07_2010), b, f32::from_bits(0x3d2b_9f17)) };
    let p2 = unsafe { fma_ss_x86(f32::from_bits(0x3e2a_af33), b, f32::from_bits(0x3eff_fedb)) };
    let p3 = unsafe { fma_ss_x86(f32::from_bits(0x3f7f_fff6), b, 1.0) };
    let j = unsafe { fma_ss_x86(fma_ss_x86(p1, u, p2), u, p3) };
    let res = scale_pow2_f32(j, n);
    if n.abs() > 192.0 {
        if n <= 0.0 { 0.0 } else { f32::INFINITY }
    } else {
        res
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
#[inline]
pub(crate) unsafe fn ggml_expf_avx2_8(x: core::arch::x86_64::__m256) -> core::arch::x86_64::__m256 {
    use core::arch::x86_64::*;
    let r = _mm256_set1_ps(f32::from_bits(0x4b40_0000)); // 0x1.8p23
    let log2e = _mm256_set1_ps(f32::from_bits(0x3fb8_aa3b));
    let ln2_hi = _mm256_set1_ps(f32::from_bits(0x3f31_7200));
    let ln2_lo = _mm256_set1_ps(f32::from_bits(0x35bf_be8e));
    let c1 = _mm256_set1_ps(f32::from_bits(0x3c07_2010));
    let c2 = _mm256_set1_ps(f32::from_bits(0x3d2b_9f17));
    let c3 = _mm256_set1_ps(f32::from_bits(0x3e2a_af33));
    let c4 = _mm256_set1_ps(f32::from_bits(0x3eff_fedb));
    let c5 = _mm256_set1_ps(f32::from_bits(0x3f7f_fff6));
    let one = _mm256_set1_ps(1.0);

    let z = _mm256_fmadd_ps(x, log2e, r);
    let n = _mm256_sub_ps(z, r);
    let neg_n = _mm256_sub_ps(_mm256_setzero_ps(), n);
    let b = _mm256_fmadd_ps(neg_n, ln2_lo, _mm256_fmadd_ps(neg_n, ln2_hi, x));
    let u = _mm256_mul_ps(b, b);
    let p1 = _mm256_fmadd_ps(c1, b, c2);
    let p2 = _mm256_fmadd_ps(c3, b, c4);
    let p3 = _mm256_fmadd_ps(c5, b, one);
    let j = _mm256_fmadd_ps(_mm256_fmadd_ps(p1, u, p2), u, p3);

    let abs_mask = _mm256_castsi256_ps(_mm256_set1_epi32(0x7FFF_FFFF));
    let abs_n = _mm256_and_ps(n, abs_mask);
    let in_range = _mm256_cmp_ps::<_CMP_LE_OQ>(abs_n, _mm256_set1_ps(126.0));
    if _mm256_movemask_ps(in_range) == 0xFF {
        let ni = _mm256_cvttps_epi32(n);
        let scale_bits = _mm256_slli_epi32::<23>(_mm256_add_epi32(ni, _mm256_set1_epi32(127)));
        _mm256_mul_ps(j, _mm256_castsi256_ps(scale_bits))
    } else {
        let mut j_arr = [0.0f32; 8];
        let mut n_arr = [0.0f32; 8];
        let mut out = [0.0f32; 8];
        unsafe {
            _mm256_storeu_ps(j_arr.as_mut_ptr(), j);
            _mm256_storeu_ps(n_arr.as_mut_ptr(), n);
        }
        for k in 0..8 {
            let nk = n_arr[k];
            out[k] = if nk.abs() > 192.0 {
                if nk <= 0.0 { 0.0 } else { f32::INFINITY }
            } else {
                scale_pow2_f32(j_arr[k], nk)
            };
        }
        unsafe { _mm256_loadu_ps(out.as_ptr()) }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn silu_mul_in_place_avx2_fma(gate: &mut [f32], up: &[f32]) {
    use core::arch::x86_64::*;
    let n = gate.len();
    let one = _mm256_set1_ps(1.0);
    let zero = _mm256_setzero_ps();
    let mut i = 0usize;
    while i + 8 <= n {
        let gx = unsafe { _mm256_loadu_ps(gate.as_ptr().add(i)) };
        let ux = unsafe { _mm256_loadu_ps(up.as_ptr().add(i)) };
        let neg_gx = _mm256_sub_ps(zero, gx);
        let e = unsafe { ggml_expf_avx2_8(neg_gx) };
        let silu = _mm256_div_ps(gx, _mm256_add_ps(one, e));
        let res = _mm256_mul_ps(silu, ux);
        unsafe { _mm256_storeu_ps(gate.as_mut_ptr().add(i), res) };
        i += 8;
    }
    while i < n {
        let x = gate[i];
        gate[i] = (x / (1.0 + unsafe { ggml_expf_x86_fma(-x) })) * up[i];
        i += 1;
    }
}

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[target_feature(enable = "neon")]
#[inline]
pub(crate) unsafe fn ggml_expf_neon_4(
    x: core::arch::aarch64::float32x4_t,
) -> core::arch::aarch64::float32x4_t {
    use core::arch::aarch64::*;
    let r = vdupq_n_f32(f32::from_bits(0x4b40_0000)); // 0x1.8p23
    let log2e = vdupq_n_f32(f32::from_bits(0x3fb8_aa3b));
    let ln2_hi = vdupq_n_f32(f32::from_bits(0x3f31_7200));
    let ln2_lo = vdupq_n_f32(f32::from_bits(0x35bf_be8e));
    let c1 = vdupq_n_f32(f32::from_bits(0x3c07_2010));
    let c2 = vdupq_n_f32(f32::from_bits(0x3d2b_9f17));
    let c3 = vdupq_n_f32(f32::from_bits(0x3e2a_af33));
    let c4 = vdupq_n_f32(f32::from_bits(0x3eff_fedb));
    let c5 = vdupq_n_f32(f32::from_bits(0x3f7f_fff6));
    let one = vdupq_n_f32(1.0);

    let z = vfmaq_f32(r, x, log2e);
    let n = vsubq_f32(z, r);
    let neg_n = vnegq_f32(n);
    let b = vfmaq_f32(vfmaq_f32(x, neg_n, ln2_hi), neg_n, ln2_lo);
    let u = vmulq_f32(b, b);
    let p1 = vfmaq_f32(c2, c1, b);
    let p2 = vfmaq_f32(c4, c3, b);
    let p3 = vfmaq_f32(one, c5, b);
    let j = vfmaq_f32(p3, vfmaq_f32(p2, p1, u), u);

    let in_range = vcleq_f32(vabsq_f32(n), vdupq_n_f32(126.0));
    if vminvq_u32(in_range) != 0 {
        let ni = vcvtq_s32_f32(n);
        let scale_bits = vshlq_n_s32::<23>(vaddq_s32(ni, vdupq_n_s32(127)));
        vmulq_f32(j, vreinterpretq_f32_s32(scale_bits))
    } else {
        let mut j_arr = [0.0f32; 4];
        let mut n_arr = [0.0f32; 4];
        let mut out = [0.0f32; 4];
        unsafe {
            vst1q_f32(j_arr.as_mut_ptr(), j);
            vst1q_f32(n_arr.as_mut_ptr(), n);
        }
        for k in 0..4 {
            let nk = n_arr[k];
            out[k] = if nk.abs() > 192.0 {
                if nk <= 0.0 { 0.0 } else { f32::INFINITY }
            } else {
                scale_pow2_f32(j_arr[k], nk)
            };
        }
        unsafe { vld1q_f32(out.as_ptr()) }
    }
}

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[target_feature(enable = "neon")]
unsafe fn silu_mul_in_place_neon(gate: &mut [f32], up: &[f32]) {
    use core::arch::aarch64::*;
    let n = gate.len();
    let one = vdupq_n_f32(1.0);
    let mut i = 0usize;
    while i + 4 <= n {
        let gx = unsafe { vld1q_f32(gate.as_ptr().add(i)) };
        let ux = unsafe { vld1q_f32(up.as_ptr().add(i)) };
        let e = unsafe { ggml_expf_neon_4(vnegq_f32(gx)) };
        let silu = vdivq_f32(gx, vaddq_f32(one, e));
        let res = vmulq_f32(silu, ux);
        unsafe { vst1q_f32(gate.as_mut_ptr().add(i), res) };
        i += 4;
    }
    while i < n {
        gate[i] = silu_f32(gate[i]) * up[i];
        i += 1;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "fma")]
unsafe fn silu_mul_in_place_x86_fma(gate: &mut [f32], up: &[f32]) {
    for (g, &u) in gate.iter_mut().zip(up.iter()) {
        let x = *g;
        *g = (x / (1.0 + unsafe { ggml_expf_x86_fma(-x) })) * u;
    }
}

/// Element-wise SwiGLU activation `gate[i] = silu_f32(gate[i]) * up[i]`.
///
/// Dispatches once to an FMA-enabled loop on x86_64 so `ggml_expf` inlines
/// hardware FMA instructions without per-element feature checks while remaining
/// bit-identical to scalar `silu_f32`.
pub(crate) fn silu_mul_in_place(gate: &mut [f32], up: &[f32]) {
    debug_assert_eq!(gate.len(), up.len());
    #[cfg(target_arch = "x86_64")]
    {
        if crate::quant::x86_avx2_fma_supported() {
            // SAFETY: x86_avx2_fma_supported() verified CPUID AVX2 + FMA + OSXSAVE/XCR0.
            unsafe { silu_mul_in_place_avx2_fma(gate, up) };
            return;
        }
        if crate::quant::x86_fma_supported() {
            // SAFETY: x86_fma_supported() verified CPUID FMA support.
            unsafe { silu_mul_in_place_x86_fma(gate, up) };
            return;
        }
    }
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    {
        // SAFETY: NEON is statically enabled by target_feature = "neon".
        unsafe { silu_mul_in_place_neon(gate, up) };
        return;
    }
    #[allow(unreachable_code)]
    for (g, &u) in gate.iter_mut().zip(up.iter()) {
        *g = silu_f32(*g) * u;
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;

    #[test]
    fn f16_round_trip_normals_subnormals_and_specials() {
        for &v in &[0.0f32, -0.0, 1.0, -1.0, 0.5, -3.25, 65504.0, 6.103_515_6e-5] {
            let h = f32_to_f16(v);
            let back = f16_to_f32(h);
            assert!(
                (back - v).abs() <= 1e-3,
                "f16 round-trip failed for {v}: got {back}"
            );
        }
        assert!(f16_to_f32(0x7C00).is_infinite());
        assert!(f16_to_f32(0xFC00).is_infinite());
        assert!(f16_to_f32(0x7E00).is_nan());
        // Smallest positive subnormal f16 = 2^-24
        assert!((f16_to_f32(0x0001) - 5.960_464_5e-8).abs() < 1e-12);
    }

    #[test]
    fn f32_to_f16_exhaustive_roundtrip_all_65536() {
        for bits in 0u16..=u16::MAX {
            let f = f16_to_f32(bits);
            let rt = f32_to_f16(f);
            let is_nan = (bits & 0x7FFF) > 0x7C00;
            if is_nan {
                assert!(f.is_nan(), "expected NaN for f16 0x{bits:04X}");
                assert!(
                    (rt & 0x7FFF) > 0x7C00,
                    "round-trip lost NaN for 0x{bits:04X}: got 0x{rt:04X}"
                );
                assert_eq!(
                    rt & 0x8000,
                    bits & 0x8000,
                    "NaN sign changed for 0x{bits:04X}"
                );
            } else {
                assert_eq!(
                    rt, bits,
                    "f16->f32->f16 round-trip mismatch for 0x{bits:04X} (f32={f:?}): got 0x{rt:04X}"
                );
            }
        }
    }

    #[test]
    fn f32_to_f16_ties_subnormals_overflow_and_specials() {
        // Signed zeros
        assert_eq!(f32_to_f16(0.0), 0x0000);
        assert_eq!(f32_to_f16(-0.0), 0x8000);
        // Infinities
        assert_eq!(f32_to_f16(f32::INFINITY), 0x7C00);
        assert_eq!(f32_to_f16(f32::NEG_INFINITY), 0xFC00);
        // NaNs (quiet & signaling, both signs)
        assert!((f32_to_f16(f32::NAN) & 0x7FFF) > 0x7C00);
        assert!((f32_to_f16(-f32::NAN) & 0x7FFF) > 0x7C00);
        assert_eq!(f32_to_f16(-f32::NAN) & 0x8000, 0x8000);
        let snan = f32::from_bits(0x7F80_0001);
        assert!((f32_to_f16(snan) & 0x7FFF) > 0x7C00);

        // Normal round-to-nearest-even ties:
        // 1.0 is 0x3C00 (even); ulp at 1.0 is 2^-10, half-ulp is 2^-11.
        let half_ulp_1 = 2.0f32.powi(-11);
        assert_eq!(f32_to_f16(1.0 + half_ulp_1), 0x3C00); // tie -> even (0x3C00)
        assert_eq!(f32_to_f16(1.0 + 2.0f32.powi(-10) + half_ulp_1), 0x3C02); // tie -> even (0x3C02)
        assert_eq!(f32_to_f16(-(1.0 + half_ulp_1)), 0xBC00);
        assert_eq!(f32_to_f16(-(1.0 + 2.0f32.powi(-10) + half_ulp_1)), 0xBC02);
        // Just above half-ulp rounds up
        let just_above = f32::from_bits((1.0 + half_ulp_1).to_bits() + 1);
        assert_eq!(f32_to_f16(just_above), 0x3C01);

        // Subnormal underflow & round-to-nearest-even ties:
        // Smallest positive subnormal is 2^-24 (0x0001); halfway is 2^-25.
        let half_min_sub = 2.0f32.powi(-25);
        assert_eq!(f32_to_f16(half_min_sub), 0x0000); // exact tie to even 0
        assert_eq!(f32_to_f16(-half_min_sub), 0x8000);
        let above_half_min_sub = f32::from_bits(half_min_sub.to_bits() + 1);
        assert_eq!(f32_to_f16(above_half_min_sub), 0x0001); // strictly > 2^-25 -> 0x0001
        assert_eq!(f32_to_f16(-above_half_min_sub), 0x8001);
        assert_eq!(f32_to_f16(2.0f32.powi(-26)), 0x0000);
        assert_eq!(f32_to_f16(f32::from_bits(1)), 0x0000); // f32 subnormal -> +0
        assert_eq!(f32_to_f16(f32::from_bits(0x8000_0001)), 0x8000); // -f32 subnormal -> -0
        // 1.5 * 2^-24 = 3 * 2^-25 ties to even (0x0002)
        assert_eq!(f32_to_f16(3.0 * half_min_sub), 0x0002);
        // 2.5 * 2^-24 = 5 * 2^-25 ties to even (0x0002)
        assert_eq!(f32_to_f16(5.0 * half_min_sub), 0x0002);
        // 3.5 * 2^-24 = 7 * 2^-25 ties to even (0x0004)
        assert_eq!(f32_to_f16(7.0 * half_min_sub), 0x0004);

        // Subnormal-to-normal rollover: 0x03FF = 1023 * 2^-24, + 0.5 * 2^-24 -> 0x0400 (2^-14)
        assert_eq!(f32_to_f16(1023.5 * 2.0f32.powi(-24)), 0x0400);

        // Max normal (65504.0 = 0x7BFF) and overflow boundary (65520.0 = 65504 + 16 -> Inf)
        assert_eq!(f32_to_f16(65504.0), 0x7BFF);
        assert_eq!(f32_to_f16(-65504.0), 0xFBFF);
        let below_ovf = f32::from_bits(65520.0f32.to_bits() - 1);
        assert_eq!(f32_to_f16(below_ovf), 0x7BFF);
        assert_eq!(f32_to_f16(65520.0), 0x7C00); // exact tie to even (0x7C00 = Inf)
        assert_eq!(f32_to_f16(-65520.0), 0xFC00);
        assert_eq!(f32_to_f16(1e20), 0x7C00);
        assert_eq!(f32_to_f16(-1e20), 0xFC00);
    }

    #[test]
    fn transcendentals_match_std_within_1e6() {
        for i in 1..200 {
            let x = (i as f32) * 0.13;
            assert!((sqrt_f32(x) - x.sqrt()).abs() < 1e-6);
            assert!(
                (pow_f64(10000.0, -(i as f64) / 64.0) - 10000.0f64.powf(-(i as f64) / 64.0)).abs()
                    < 1e-12
            );
        }
        for i in -100..=100 {
            let x = (i as f32) * 0.15;
            let e_got = exp_f32(x);
            let e_ref = x.exp();
            let rel = (e_got - e_ref).abs() / e_ref.abs().max(1.0);
            assert!(rel < 1e-6, "exp mismatch at {x}: {e_got} vs {e_ref}");

            let (s_got, c_got) = sin_cos_f32(x);
            assert!((s_got - x.sin()).abs() < 1e-6, "sin mismatch at {x}");
            assert!((c_got - x.cos()).abs() < 1e-6, "cos mismatch at {x}");
        }
    }

    #[test]
    fn silu_mul_in_place_matches_scalar_bit_exact() {
        let vals: [f32; 21] = [
            -100.0, -88.0, -20.0, -5.5, -1.25, -0.5, -0.0, 0.0, 0.25, 0.75, 1.5, 4.0, 12.0, 50.0,
            88.0, 100.0, -150.0, -195.0, 195.0, 0.001, -0.001,
        ];
        let up: [f32; 21] = [
            1.5, -2.0, 0.5, 3.0, -1.0, 2.25, 1.0, -1.0, 0.75, 1.25, -0.5, 2.0, -3.0, 0.125, 1.0,
            1.0, 2.0, 1.0, 1.0, -4.0, 4.0,
        ];
        let mut got = vals;
        silu_mul_in_place(&mut got, &up);
        for i in 0..vals.len() {
            #[cfg(target_arch = "x86_64")]
            let expected = if crate::quant::x86_fma_supported() {
                (vals[i] / (1.0 + unsafe { ggml_expf_x86_fma(-vals[i]) })) * up[i]
            } else {
                silu_f32(vals[i]) * up[i]
            };
            #[cfg(not(target_arch = "x86_64"))]
            let expected = silu_f32(vals[i]) * up[i];
            assert_eq!(
                got[i].to_bits(),
                expected.to_bits(),
                "silu_mul_in_place mismatch at idx {i} (x={}): got={} expected={}",
                vals[i],
                got[i],
                expected
            );
        }
    }
}
