use alloc::vec;
use alloc::vec::Vec;

use crate::error::EngineError;

/// Element type stored in a tensor buffer.
///
/// Step 1 executes in `F32`; additional types (such as `F16`, `I8`, `Q8_0`, `Q4_0`)
/// can be added in later steps without changing the tensor container boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DType {
    F32,
}

impl DType {
    /// Size of a single element in bytes.
    #[must_use]
    pub const fn size_bytes(self) -> usize {
        match self {
            Self::F32 => 4,
        }
    }
}

/// Row-major dense tensor backed by a flat contiguous buffer.
#[derive(Debug, Clone, PartialEq)]
pub struct Tensor {
    dtype: DType,
    shape: Vec<usize>,
    strides: Vec<usize>,
    data: Vec<f32>,
}

impl Tensor {
    /// Compute standard row-major contiguous strides and total element count for `shape`.
    pub fn compute_row_major_strides(shape: &[usize]) -> Result<(Vec<usize>, usize), EngineError> {
        let mut strides = vec![0usize; shape.len()];
        let mut stride: usize = 1;
        for i in (0..shape.len()).rev() {
            strides[i] = stride;
            stride = stride
                .checked_mul(shape[i])
                .ok_or(EngineError::Overflow("tensor element count"))?;
        }
        Ok((strides, stride))
    }

    /// Construct a new row-major `F32` tensor from owned data and shape.
    pub fn from_vec(shape: Vec<usize>, data: Vec<f32>) -> Result<Self, EngineError> {
        let (strides, expected_len) = Self::compute_row_major_strides(&shape)?;
        if data.len() != expected_len {
            return Err(EngineError::ShapeMismatch {
                context: "Tensor::from_vec",
                expected: vec![expected_len],
                actual: vec![data.len()],
            });
        }
        Ok(Self {
            dtype: DType::F32,
            shape,
            strides,
            data,
        })
    }

    /// Construct a zero-initialized row-major `F32` tensor with the given shape.
    pub fn zeros(shape: Vec<usize>) -> Result<Self, EngineError> {
        let (strides, len) = Self::compute_row_major_strides(&shape)?;
        Ok(Self {
            dtype: DType::F32,
            shape,
            strides,
            data: vec![0.0; len],
        })
    }

    /// Construct a borrowed view of this tensor.
    #[must_use]
    pub fn view(&self) -> TensorView<'_> {
        TensorView {
            dtype: self.dtype,
            shape: &self.shape,
            strides: &self.strides,
            data: &self.data,
        }
    }

    #[must_use]
    pub const fn dtype(&self) -> DType {
        self.dtype
    }

    #[must_use]
    pub fn shape(&self) -> &[usize] {
        &self.shape
    }

    #[must_use]
    pub fn strides(&self) -> &[usize] {
        &self.strides
    }

    #[must_use]
    pub fn data(&self) -> &[f32] {
        &self.data
    }

    #[must_use]
    pub fn data_mut(&mut self) -> &mut [f32] {
        &mut self.data
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.data.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    /// Memory consumed by the backing buffer in bytes.
    #[must_use]
    pub fn byte_len(&self) -> usize {
        self.data.len().saturating_mul(self.dtype.size_bytes())
    }

    /// Return the index of the maximum finite value (first occurrence on ties).
    pub fn argmax(&self) -> Result<usize, EngineError> {
        if self.data.is_empty() {
            return Err(EngineError::InvalidArgument(String::from(
                "argmax on empty tensor",
            )));
        }
        let mut best_idx = 0usize;
        let mut best_val = self.data[0];
        for (idx, &val) in self.data.iter().enumerate().skip(1) {
            if val > best_val {
                best_val = val;
                best_idx = idx;
            }
        }
        Ok(best_idx)
    }

    /// Reshape metadata in place without reallocating when element counts match.
    pub fn reshape(&self, new_shape: Vec<usize>) -> Result<Self, EngineError> {
        let (strides, expected_len) = Self::compute_row_major_strides(&new_shape)?;
        if expected_len != self.data.len() {
            return Err(EngineError::ShapeMismatch {
                context: "Tensor::reshape",
                expected: vec![self.data.len()],
                actual: vec![expected_len],
            });
        }
        Ok(Self {
            dtype: self.dtype,
            shape: new_shape,
            strides,
            data: self.data.clone(),
        })
    }
}

use alloc::string::String;

/// Non-owning read-only view of a row-major tensor, used to pass inputs into
/// operators without copying backing buffers.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TensorView<'a> {
    pub dtype: DType,
    pub shape: &'a [usize],
    pub strides: &'a [usize],
    pub data: &'a [f32],
}

impl<'a> TensorView<'a> {
    /// Construct a validated view over a slice.
    pub fn from_slice(
        shape: &'a [usize],
        strides: &'a [usize],
        data: &'a [f32],
    ) -> Result<Self, EngineError> {
        if shape.len() != strides.len() {
            return Err(EngineError::ShapeMismatch {
                context: "TensorView::from_slice (rank vs strides)",
                expected: vec![shape.len()],
                actual: vec![strides.len()],
            });
        }
        let (expected_strides, expected_len) = Tensor::compute_row_major_strides(shape)?;
        if strides != expected_strides.as_slice() {
            return Err(EngineError::InvalidArgument(String::from(
                "non-contiguous strides are not supported in Step 1",
            )));
        }
        if data.len() != expected_len {
            return Err(EngineError::ShapeMismatch {
                context: "TensorView::from_slice (data len)",
                expected: vec![expected_len],
                actual: vec![data.len()],
            });
        }
        Ok(Self {
            dtype: DType::F32,
            shape,
            strides,
            data,
        })
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.data.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    #[test]
    fn row_major_strides_and_len() {
        let t = Tensor::from_vec(vec![2, 3, 4], vec![0.0; 24]).unwrap();
        assert_eq!(t.strides(), &[12, 4, 1]);
        assert_eq!(t.len(), 24);
        assert_eq!(t.byte_len(), 96);
    }

    #[test]
    fn rejects_mismatched_data_len() {
        let err = Tensor::from_vec(vec![2, 3], vec![1.0; 5]).unwrap_err();
        assert!(matches!(err, EngineError::ShapeMismatch { .. }));
    }

    #[test]
    fn argmax_returns_first_max() {
        let t = Tensor::from_vec(vec![4], vec![-1.0, 2.5, 2.5, 0.0]).unwrap();
        assert_eq!(t.argmax().unwrap(), 1);
    }

    #[test]
    fn empty_tensor_argmax_errors() {
        let t = Tensor::from_vec(vec![0, 4], vec![]).unwrap();
        assert!(t.argmax().is_err());
    }
}
