use alloc::format;
use alloc::vec;
use alloc::vec::Vec;

use crate::error::EngineError;
use crate::tensor::{Tensor, TensorView};

/// Compute the output shape of ONNX `Flatten` for `input_shape` and `axis`.
pub fn flatten_output_shape(input_shape: &[usize], axis: i64) -> Result<Vec<usize>, EngineError> {
    let rank = input_shape.len() as i64;
    if axis < -rank || axis > rank {
        return Err(EngineError::InvalidArgument(format!(
            "Flatten axis {axis} out of range for rank {rank}"
        )));
    }
    let norm_axis = if axis < 0 {
        (axis + rank) as usize
    } else {
        axis as usize
    };

    let mut outer: usize = 1;
    for &d in &input_shape[..norm_axis] {
        outer = outer
            .checked_mul(d)
            .ok_or(EngineError::Overflow("Flatten outer dim"))?;
    }
    let mut inner: usize = 1;
    for &d in &input_shape[norm_axis..] {
        inner = inner
            .checked_mul(d)
            .ok_or(EngineError::Overflow("Flatten inner dim"))?;
    }
    Ok(vec![outer, inner])
}

/// ONNX `Flatten`: reshapes `input` into a 2D tensor `[outer, inner]` around `axis`.
pub fn flatten_into(input: TensorView<'_>, axis: i64, out: &mut Tensor) -> Result<(), EngineError> {
    let out_shape = flatten_output_shape(input.shape, axis)?;
    ensure_output_shape(out, &out_shape)?;
    out.data_mut().copy_from_slice(input.data);
    Ok(())
}

/// Convenience allocating wrapper for `Flatten`.
pub fn flatten(input: TensorView<'_>, axis: i64) -> Result<Tensor, EngineError> {
    let out_shape = flatten_output_shape(input.shape, axis)?;
    let mut out = Tensor::zeros(out_shape)?;
    flatten_into(input, axis, &mut out)?;
    Ok(out)
}

/// Compute the output shape of ONNX `Gemm` and validate `A`, `B`, and optional `C`.
pub fn gemm_output_shape(
    a_shape: &[usize],
    b_shape: &[usize],
    c_shape: Option<&[usize]>,
    trans_a: bool,
    trans_b: bool,
) -> Result<(usize, usize, usize), EngineError> {
    if a_shape.len() != 2 {
        return Err(EngineError::ShapeMismatch {
            context: "Gemm input A must be 2D",
            expected: vec![0, 0],
            actual: a_shape.to_vec(),
        });
    }
    if b_shape.len() != 2 {
        return Err(EngineError::ShapeMismatch {
            context: "Gemm input B must be 2D",
            expected: vec![0, 0],
            actual: b_shape.to_vec(),
        });
    }

    let (m, k_a) = if trans_a {
        (a_shape[1], a_shape[0])
    } else {
        (a_shape[0], a_shape[1])
    };
    let (k_b, n) = if trans_b {
        (b_shape[1], b_shape[0])
    } else {
        (b_shape[0], b_shape[1])
    };

    if k_a != k_b {
        return Err(EngineError::ShapeMismatch {
            context: "Gemm inner dimension K",
            expected: vec![m, k_a],
            actual: vec![k_b, n],
        });
    }

    if let Some(cs) = c_shape {
        let valid = match cs {
            [] | [1] => true,
            [cn] => *cn == n,
            [cm, cn] => (*cm == m || *cm == 1) && (*cn == n || *cn == 1),
            _ => false,
        };
        if !valid {
            return Err(EngineError::ShapeMismatch {
                context: "Gemm bias C unidirectional broadcast",
                expected: vec![m, n],
                actual: cs.to_vec(),
            });
        }
    }

    Ok((m, k_a, n))
}

/// ONNX `Gemm`: `Y = alpha * op(A) * op(B) + beta * C`.
#[allow(clippy::too_many_arguments)]
pub fn gemm_into(
    a: TensorView<'_>,
    b: TensorView<'_>,
    c: Option<TensorView<'_>>,
    alpha: f32,
    beta: f32,
    trans_a: bool,
    trans_b: bool,
    out: &mut Tensor,
) -> Result<(), EngineError> {
    let (m, k, n) = gemm_output_shape(a.shape, b.shape, c.map(|t| t.shape), trans_a, trans_b)?;
    ensure_output_shape(out, &[m, n])?;

    let a_cols = a.shape[1];
    let b_cols = b.shape[1];
    let a_data = a.data;
    let b_data = b.data;
    let out_data = out.data_mut();

    for i in 0..m {
        for j in 0..n {
            let mut acc = 0.0f32;
            if !trans_a && trans_b {
                // Common linear layer layout: A is [M, K], B is [N, K].
                let a_row = &a_data[i * a_cols..i * a_cols + k];
                let b_row = &b_data[j * b_cols..j * b_cols + k];
                for p in 0..k {
                    acc += a_row[p] * b_row[p];
                }
            } else {
                for p in 0..k {
                    let av = if trans_a {
                        a_data[p * a_cols + i]
                    } else {
                        a_data[i * a_cols + p]
                    };
                    let bv = if trans_b {
                        b_data[j * b_cols + p]
                    } else {
                        b_data[p * b_cols + j]
                    };
                    acc += av * bv;
                }
            }

            let mut val = alpha * acc;
            if let Some(bias) = c {
                let cv = read_gemm_bias(bias, i, j);
                val += beta * cv;
            }
            out_data[i * n + j] = val;
        }
    }

    Ok(())
}

#[inline]
fn read_gemm_bias(bias: TensorView<'_>, i: usize, j: usize) -> f32 {
    match bias.shape {
        [] | [1] => bias.data[0],
        [_] => bias.data[j],
        [cm, cn] => {
            let bi = if *cm == 1 { 0 } else { i };
            let bj = if *cn == 1 { 0 } else { j };
            bias.data[bi * (*cn) + bj]
        }
        _ => unreachable!("bias shape validated in gemm_output_shape"),
    }
}

/// Convenience allocating wrapper for `Gemm`.
pub fn gemm(
    a: TensorView<'_>,
    b: TensorView<'_>,
    c: Option<TensorView<'_>>,
    alpha: f32,
    beta: f32,
    trans_a: bool,
    trans_b: bool,
) -> Result<Tensor, EngineError> {
    let (m, _k, n) = gemm_output_shape(a.shape, b.shape, c.map(|t| t.shape), trans_a, trans_b)?;
    let mut out = Tensor::zeros(vec![m, n])?;
    gemm_into(a, b, c, alpha, beta, trans_a, trans_b, &mut out)?;
    Ok(out)
}

/// ONNX `Relu`: elementwise `max(0.0, x)`.
pub fn relu_into(input: TensorView<'_>, out: &mut Tensor) -> Result<(), EngineError> {
    ensure_output_shape(out, input.shape)?;
    for (dst, &src) in out.data_mut().iter_mut().zip(input.data.iter()) {
        *dst = if src > 0.0 { src } else { 0.0 };
    }
    Ok(())
}

/// Convenience allocating wrapper for `Relu`.
pub fn relu(input: TensorView<'_>) -> Result<Tensor, EngineError> {
    let mut out = Tensor::zeros(input.shape.to_vec())?;
    relu_into(input, &mut out)?;
    Ok(out)
}

/// Compute NumPy/ONNX multidirectional broadcast shape for two operands.
pub fn broadcast_shape(a: &[usize], b: &[usize]) -> Result<Vec<usize>, EngineError> {
    let rank = a.len().max(b.len());
    let mut out = vec![0usize; rank];
    for r in 0..rank {
        let da = if r < rank - a.len() {
            1
        } else {
            a[r - (rank - a.len())]
        };
        let db = if r < rank - b.len() {
            1
        } else {
            b[r - (rank - b.len())]
        };
        if da == db {
            out[r] = da;
        } else if da == 1 {
            out[r] = db;
        } else if db == 1 {
            out[r] = da;
        } else {
            return Err(EngineError::ShapeMismatch {
                context: "Add broadcast",
                expected: a.to_vec(),
                actual: b.to_vec(),
            });
        }
    }
    Ok(out)
}

/// ONNX `Add`: elementwise addition with multidirectional broadcasting.
pub fn add_into(a: TensorView<'_>, b: TensorView<'_>, out: &mut Tensor) -> Result<(), EngineError> {
    if a.shape == b.shape {
        ensure_output_shape(out, a.shape)?;
        for ((dst, &av), &bv) in out
            .data_mut()
            .iter_mut()
            .zip(a.data.iter())
            .zip(b.data.iter())
        {
            *dst = av + bv;
        }
        return Ok(());
    }

    let out_shape = broadcast_shape(a.shape, b.shape)?;
    ensure_output_shape(out, &out_shape)?;

    let out_rank = out_shape.len();
    let total = out.len();
    let out_strides = out.strides().to_vec();
    let out_data = out.data_mut();

    let a_pad = out_rank - a.shape.len();
    let b_pad = out_rank - b.shape.len();

    for (flat_idx, dst) in out_data.iter_mut().enumerate().take(total) {
        let mut rem = flat_idx;
        let mut a_idx = 0usize;
        let mut b_idx = 0usize;
        for (d, &stride) in out_strides.iter().enumerate().take(out_rank) {
            let coord = rem / stride;
            rem %= stride;
            if d >= a_pad {
                let ad = d - a_pad;
                let ac = if a.shape[ad] == 1 { 0 } else { coord };
                a_idx += ac * a.strides[ad];
            }
            if d >= b_pad {
                let bd = d - b_pad;
                let bc = if b.shape[bd] == 1 { 0 } else { coord };
                b_idx += bc * b.strides[bd];
            }
        }
        *dst = a.data[a_idx] + b.data[b_idx];
    }

    Ok(())
}

/// Convenience allocating wrapper for `Add`.
pub fn add(a: TensorView<'_>, b: TensorView<'_>) -> Result<Tensor, EngineError> {
    let out_shape = if a.shape == b.shape {
        a.shape.to_vec()
    } else {
        broadcast_shape(a.shape, b.shape)?
    };
    let mut out = Tensor::zeros(out_shape)?;
    add_into(a, b, &mut out)?;
    Ok(out)
}

fn ensure_output_shape(out: &mut Tensor, shape: &[usize]) -> Result<(), EngineError> {
    if out.shape() != shape {
        *out = Tensor::zeros(shape.to_vec())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    fn assert_close(actual: &[f32], expected: &[f32], tol: f32) {
        assert_eq!(actual.len(), expected.len());
        for (i, (&a, &e)) in actual.iter().zip(expected.iter()).enumerate() {
            assert!(
                (a - e).abs() <= tol,
                "index {i}: actual={a}, expected={e}, diff={}",
                (a - e).abs()
            );
        }
    }

    #[test]
    fn flatten_axes_and_batch() {
        let t = Tensor::from_vec(vec![2, 1, 2, 3], (0..12).map(|x| x as f32).collect()).unwrap();
        let f1 = flatten(t.view(), 1).unwrap();
        assert_eq!(f1.shape(), &[2, 6]);
        assert_eq!(f1.data(), t.data());

        let f0 = flatten(t.view(), 0).unwrap();
        assert_eq!(f0.shape(), &[1, 12]);

        let f_neg = flatten(t.view(), -1).unwrap();
        assert_eq!(f_neg.shape(), &[4, 3]);

        let f_end = flatten(t.view(), 4).unwrap();
        assert_eq!(f_end.shape(), &[12, 1]);

        assert!(flatten(t.view(), 5).is_err());
        assert!(flatten(t.view(), -5).is_err());
    }

    #[test]
    fn flatten_empty_dimension() {
        let t = Tensor::from_vec(vec![0, 1, 8, 8], vec![]).unwrap();
        let f = flatten(t.view(), 1).unwrap();
        assert_eq!(f.shape(), &[0, 64]);
        assert!(f.is_empty());
    }

    #[test]
    fn gemm_non_square_with_trans_b_and_bias() {
        // A: [2, 3] = [[1, 2, 3], [4, 5, 6]]
        // B: [2, 3] (transB=true -> B^T is [3, 2]) = [[7, 8, 9], [1, 0, -1]]
        // C: [2] = [0.5, -1.0]
        // A * B^T = [[1*7+2*8+3*9, 1*1+2*0+3*-1], [4*7+5*8+6*9, 4*1+5*0+6*-1]]
        //         = [[50, -2], [122, -2]]
        // With alpha=1, beta=1: [[50.5, -3.0], [122.5, -3.0]]
        let a = Tensor::from_vec(vec![2, 3], vec![1.0, 2.0, 3.0, 4.0, 5.0, 6.0]).unwrap();
        let b = Tensor::from_vec(vec![2, 3], vec![7.0, 8.0, 9.0, 1.0, 0.0, -1.0]).unwrap();
        let c = Tensor::from_vec(vec![2], vec![0.5, -1.0]).unwrap();
        let y = gemm(a.view(), b.view(), Some(c.view()), 1.0, 1.0, false, true).unwrap();
        assert_eq!(y.shape(), &[2, 2]);
        assert_close(y.data(), &[50.5, -3.0, 122.5, -3.0], 1e-6);
    }

    #[test]
    fn gemm_alpha_beta_trans_a_and_no_bias() {
        // A: [3, 2], transA=true -> A^T is [2, 3]
        // A = [[1, 4], [2, 5], [3, 6]] -> A^T = [[1, 2, 3], [4, 5, 6]]
        // B: [3, 1] = [[2], [-1], [0.5]]
        // A^T * B = [[1.5], [6.0]]
        // alpha=2.0 -> [[3.0], [12.0]]
        let a = Tensor::from_vec(vec![3, 2], vec![1.0, 4.0, 2.0, 5.0, 3.0, 6.0]).unwrap();
        let b = Tensor::from_vec(vec![3, 1], vec![2.0, -1.0, 0.5]).unwrap();
        let y = gemm(a.view(), b.view(), None, 2.0, 0.0, true, false).unwrap();
        assert_eq!(y.shape(), &[2, 1]);
        assert_close(y.data(), &[3.0, 12.0], 1e-6);
    }

    #[test]
    fn gemm_rejects_mismatched_shapes() {
        let a = Tensor::from_vec(vec![2, 3], vec![0.0; 6]).unwrap();
        let b = Tensor::from_vec(vec![4, 2], vec![0.0; 8]).unwrap();
        assert!(gemm(a.view(), b.view(), None, 1.0, 1.0, false, false).is_err());

        let b_ok = Tensor::from_vec(vec![3, 2], vec![0.0; 6]).unwrap();
        let bad_c = Tensor::from_vec(vec![5], vec![0.0; 5]).unwrap();
        assert!(
            gemm(
                a.view(),
                b_ok.view(),
                Some(bad_c.view()),
                1.0,
                1.0,
                false,
                false
            )
            .is_err()
        );
    }

    #[test]
    fn relu_negative_zero_positive() {
        let x = Tensor::from_vec(vec![2, 3], vec![-3.5, -0.0, 0.0, 0.25, -1e-6, 42.0]).unwrap();
        let y = relu(x.view()).unwrap();
        assert_eq!(y.shape(), &[2, 3]);
        assert_close(y.data(), &[0.0, 0.0, 0.0, 0.25, 0.0, 42.0], 0.0);
        // Ensure -0.0 became +0.0
        assert!(y.data()[1].is_sign_positive());
    }

    #[test]
    fn add_same_shape_and_broadcast() {
        let a = Tensor::from_vec(vec![2, 3], vec![1.0, 2.0, 3.0, 4.0, 5.0, 6.0]).unwrap();
        let b = Tensor::from_vec(vec![2, 3], vec![10.0, 20.0, 30.0, -4.0, -5.0, -6.0]).unwrap();
        let y = add(a.view(), b.view()).unwrap();
        assert_close(y.data(), &[11.0, 22.0, 33.0, 0.0, 0.0, 0.0], 1e-6);

        // Broadcast [2, 3] + [3]
        let row = Tensor::from_vec(vec![3], vec![0.5, -1.0, 2.0]).unwrap();
        let yb = add(a.view(), row.view()).unwrap();
        assert_eq!(yb.shape(), &[2, 3]);
        assert_close(yb.data(), &[1.5, 1.0, 5.0, 4.5, 4.0, 8.0], 1e-6);

        // Incompatible shapes rejected
        let bad = Tensor::from_vec(vec![2], vec![1.0, 2.0]).unwrap();
        assert!(add(a.view(), bad.view()).is_err());
    }
}
