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
    if unbiased < -24 {
        return sign; // Underflow -> signed zero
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

/// SiLU (Swish-1) activation: `x / (1 + exp(-x))`.
pub fn silu_f32(x: f32) -> f32 {
    let xd = f64::from(x);
    (xd / (1.0 + exp_f64(-xd))) as f32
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
}
