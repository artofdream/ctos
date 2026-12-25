//! Bounds-checked GGUF v3 binary file parser (`no_std` + `alloc`).
//!
//! Follows the GGUF v3 specification (ggml authors 2026): little-endian header,
//! typed metadata key-value table, tensor info table, alignment padding, and
//! aligned tensor data block. All counts, string lengths, offsets, and tensor
//! byte sizes are checked against the input byte slice with checked arithmetic.

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use crate::error::EngineError;
use crate::math::f16_to_f32;

/// GGUF magic bytes (`"GGUF"` in little-endian).
pub const GGUF_MAGIC: [u8; 4] = *b"GGUF";
/// Supported GGUF format version.
pub const GGUF_VERSION: u32 = 3;
/// Default tensor data alignment in bytes per GGUF specification.
pub const DEFAULT_ALIGNMENT: usize = 32;

const MAX_KV_COUNT: u64 = 1_000_000;
const MAX_TENSOR_COUNT: u64 = 1_000_000;
const MAX_STRING_LEN: u64 = 16 * 1024 * 1024;
const MAX_ARRAY_LEN: u64 = 16 * 1024 * 1024;
const MAX_ARRAY_DEPTH: usize = 4;
const MAX_DIMS: u32 = 4;

/// Supported GGML tensor data types (Steps 2–3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GgmlType {
    /// 32-bit IEEE-754 floating point (type 0).
    F32,
    /// 16-bit IEEE-754 floating point (type 1).
    F16,
    /// 4-bit block quantization, 32 elements per block: f16 scale + 16 packed nibble bytes (type 2).
    Q4_0,
    /// 8-bit block quantization, 32 elements per block: f16 scale + 32 x i8 (type 8).
    Q8_0,
}

impl GgmlType {
    /// Parse GGML type discriminant from u32.
    pub fn from_u32(v: u32) -> Result<Self, EngineError> {
        match v {
            0 => Ok(Self::F32),
            1 => Ok(Self::F16),
            2 => Ok(Self::Q4_0),
            8 => Ok(Self::Q8_0),
            other => Err(EngineError::UnsupportedDataType(other as i32)),
        }
    }

    /// Number of elements per storage block.
    pub fn block_size(self) -> usize {
        match self {
            Self::F32 | Self::F16 => 1,
            Self::Q4_0 | Self::Q8_0 => 32,
        }
    }

    /// Number of bytes per storage block.
    pub fn type_size(self) -> usize {
        match self {
            Self::F32 => 4,
            Self::F16 => 2,
            Self::Q4_0 => 18, // 2-byte f16 scale + 16 packed nibble bytes (32 x 4-bit)
            Self::Q8_0 => 34, // 2-byte f16 scale + 32 i8 quants
        }
    }

    /// Compute total byte size for `num_elements` using checked arithmetic.
    pub fn byte_size_for_elements(self, num_elements: usize) -> Result<usize, EngineError> {
        let bs = self.block_size();
        if !num_elements.is_multiple_of(bs) {
            return Err(EngineError::InvalidModel(format!(
                "tensor element count {num_elements} is not a multiple of block size {bs} for {self:?}"
            )));
        }
        let blocks = num_elements / bs;
        blocks
            .checked_mul(self.type_size())
            .ok_or(EngineError::Overflow("gguf tensor byte size"))
    }
}

/// Typed GGUF metadata value covering all 13 GGUF v3 value types.
#[derive(Debug, Clone, PartialEq)]
pub enum GgufValue {
    UInt8(u8),
    Int8(i8),
    UInt16(u16),
    Int16(i16),
    UInt32(u32),
    Int32(i32),
    Float32(f32),
    Bool(bool),
    String(String),
    Array(Vec<GgufValue>),
    UInt64(u64),
    Int64(i64),
    Float64(f64),
}

impl GgufValue {
    pub fn as_u32(&self) -> Option<u32> {
        match *self {
            Self::UInt8(v) => Some(u32::from(v)),
            Self::UInt16(v) => Some(u32::from(v)),
            Self::UInt32(v) => Some(v),
            Self::Int32(v) => u32::try_from(v).ok(),
            Self::UInt64(v) => u32::try_from(v).ok(),
            Self::Int64(v) => u32::try_from(v).ok(),
            _ => None,
        }
    }

    pub fn as_usize(&self) -> Option<usize> {
        match *self {
            Self::UInt8(v) => Some(usize::from(v)),
            Self::UInt16(v) => Some(usize::from(v)),
            Self::UInt32(v) => usize::try_from(v).ok(),
            Self::Int32(v) => usize::try_from(v).ok(),
            Self::UInt64(v) => usize::try_from(v).ok(),
            Self::Int64(v) => usize::try_from(v).ok(),
            _ => None,
        }
    }

    pub fn as_f32(&self) -> Option<f32> {
        match *self {
            Self::Float32(v) => Some(v),
            Self::Float64(v) => Some(v as f32),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(s) => Some(s.as_str()),
            _ => None,
        }
    }

    pub fn as_array(&self) -> Option<&[GgufValue]> {
        match self {
            Self::Array(items) => Some(items.as_slice()),
            _ => None,
        }
    }
}

/// Metadata entry for a single tensor in a GGUF file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GgufTensorInfo {
    pub name: String,
    /// Dimensions in GGML order: `dims[0]` is the innermost (contiguous) dimension.
    pub dims: Vec<usize>,
    pub dtype: GgmlType,
    /// Byte offset relative to the start of the aligned tensor data section.
    pub offset: usize,
    /// Total byte length of this tensor's raw payload.
    pub byte_size: usize,
    /// Total number of scalar elements.
    pub num_elements: usize,
}

/// Parsed GGUF v3 file borrowing its tensor payload from the caller's byte slice.
#[derive(Debug, Clone)]
pub struct GgufFile<'a> {
    pub version: u32,
    pub alignment: usize,
    pub data_offset: usize,
    pub metadata: BTreeMap<String, GgufValue>,
    pub tensors: Vec<GgufTensorInfo>,
    tensor_index: BTreeMap<String, usize>,
    data: &'a [u8],
}

impl<'a> GgufFile<'a> {
    /// Parse a GGUF v3 file from an in-memory byte slice.
    pub fn from_bytes(bytes: &'a [u8]) -> Result<Self, EngineError> {
        let mut r = Reader::new(bytes);

        let magic = r.read_bytes(4)?;
        if magic != GGUF_MAGIC {
            return Err(EngineError::InvalidModel(format!(
                "invalid GGUF magic: {magic:?}"
            )));
        }

        let version = r.read_u32()?;
        if version != GGUF_VERSION {
            return Err(EngineError::InvalidModel(format!(
                "unsupported GGUF version {version} (expected {GGUF_VERSION})"
            )));
        }

        let tensor_count = r.read_u64()?;
        let kv_count = r.read_u64()?;

        if tensor_count > MAX_TENSOR_COUNT {
            return Err(EngineError::InvalidModel(format!(
                "GGUF tensor count {tensor_count} exceeds limit {MAX_TENSOR_COUNT}"
            )));
        }
        if kv_count > MAX_KV_COUNT {
            return Err(EngineError::InvalidModel(format!(
                "GGUF metadata KV count {kv_count} exceeds limit {MAX_KV_COUNT}"
            )));
        }

        let kv_count_usize =
            usize::try_from(kv_count).map_err(|_| EngineError::Overflow("gguf kv_count"))?;
        let tensor_count_usize = usize::try_from(tensor_count)
            .map_err(|_| EngineError::Overflow("gguf tensor_count"))?;

        // Each KV entry requires at least 12 bytes (u64 key_len + u32 value_type).
        if kv_count_usize.saturating_mul(12) > r.remaining() {
            return Err(EngineError::InvalidModel(format!(
                "GGUF metadata KV count {kv_count} exceeds remaining file bytes ({})",
                r.remaining()
            )));
        }

        let mut metadata = BTreeMap::new();
        for _ in 0..kv_count_usize {
            let key = r.read_string()?;
            let value_type = r.read_u32()?;
            let value = r.read_value(value_type, 0)?;
            metadata.insert(key, value);
        }

        // Determine alignment from general.alignment or default 32.
        let alignment = match metadata.get("general.alignment") {
            Some(v) => {
                let a = v.as_usize().ok_or_else(|| {
                    EngineError::InvalidModel(String::from(
                        "general.alignment must be a positive integer",
                    ))
                })?;
                if a == 0 || !a.is_power_of_two() || a > 65536 {
                    return Err(EngineError::InvalidModel(format!(
                        "invalid general.alignment: {a} (must be a power of two in 1..=65536)"
                    )));
                }
                a
            }
            None => DEFAULT_ALIGNMENT,
        };

        // Each tensor info entry requires at least 24 bytes (u64 name_len + u32 n_dims + u32 type + u64 offset).
        if tensor_count_usize.saturating_mul(24) > r.remaining() {
            return Err(EngineError::InvalidModel(format!(
                "GGUF tensor count {tensor_count} exceeds remaining file bytes ({})",
                r.remaining()
            )));
        }

        let mut tensors = Vec::with_capacity(tensor_count_usize);
        let mut tensor_index = BTreeMap::new();

        for idx in 0..tensor_count_usize {
            let name = r.read_string()?;
            let n_dims = r.read_u32()?;
            if n_dims == 0 || n_dims > MAX_DIMS {
                return Err(EngineError::InvalidModel(format!(
                    "tensor '{name}' has invalid n_dims={n_dims} (expected 1..={MAX_DIMS})"
                )));
            }
            let mut dims = Vec::with_capacity(n_dims as usize);
            let mut num_elements: usize = 1;
            for _ in 0..n_dims {
                let d_u64 = r.read_u64()?;
                if d_u64 == 0 {
                    return Err(EngineError::InvalidModel(format!(
                        "tensor '{name}' has zero dimension"
                    )));
                }
                let d =
                    usize::try_from(d_u64).map_err(|_| EngineError::Overflow("gguf tensor dim"))?;
                num_elements = num_elements
                    .checked_mul(d)
                    .ok_or(EngineError::Overflow("gguf tensor num_elements"))?;
                dims.push(d);
            }

            let raw_type = r.read_u32()?;
            let dtype = GgmlType::from_u32(raw_type)?;
            let offset_u64 = r.read_u64()?;
            let offset = usize::try_from(offset_u64)
                .map_err(|_| EngineError::Overflow("gguf tensor offset"))?;
            let byte_size = dtype.byte_size_for_elements(num_elements)?;

            if tensor_index.insert(name.clone(), idx).is_some() {
                return Err(EngineError::InvalidModel(format!(
                    "duplicate GGUF tensor name: '{name}'"
                )));
            }

            tensors.push(GgufTensorInfo {
                name,
                dims,
                dtype,
                offset,
                byte_size,
                num_elements,
            });
        }

        // Compute aligned start of tensor data section.
        let header_end = r.pos;
        let rem = header_end % alignment;
        let pad = if rem == 0 { 0 } else { alignment - rem };
        let data_offset = header_end
            .checked_add(pad)
            .ok_or(EngineError::Overflow("gguf data_offset"))?;

        if data_offset > bytes.len() {
            return Err(EngineError::InvalidModel(format!(
                "GGUF alignment padding runs past EOF: data_offset={data_offset}, file_len={}",
                bytes.len()
            )));
        }

        let data = &bytes[data_offset..];

        // Validate every tensor's byte range against the data section.
        for t in &tensors {
            let end = t
                .offset
                .checked_add(t.byte_size)
                .ok_or(EngineError::Overflow("gguf tensor end offset"))?;
            if end > data.len() {
                return Err(EngineError::InvalidModel(format!(
                    "tensor '{}' range [{}..{}] exceeds data section length {}",
                    t.name,
                    t.offset,
                    end,
                    data.len()
                )));
            }
        }

        Ok(Self {
            version,
            alignment,
            data_offset,
            metadata,
            tensors,
            tensor_index,
            data,
        })
    }

    pub fn get_metadata(&self, key: &str) -> Option<&GgufValue> {
        self.metadata.get(key)
    }

    pub fn get_u32(&self, key: &str) -> Option<u32> {
        self.metadata.get(key).and_then(GgufValue::as_u32)
    }

    pub fn get_usize(&self, key: &str) -> Option<usize> {
        self.metadata.get(key).and_then(GgufValue::as_usize)
    }

    pub fn get_f32(&self, key: &str) -> Option<f32> {
        self.metadata.get(key).and_then(GgufValue::as_f32)
    }

    pub fn get_str(&self, key: &str) -> Option<&str> {
        self.metadata.get(key).and_then(GgufValue::as_str)
    }

    pub fn get_string_array(&self, key: &str) -> Result<Option<Vec<String>>, EngineError> {
        let Some(val) = self.metadata.get(key) else {
            return Ok(None);
        };
        let items = val.as_array().ok_or_else(|| {
            EngineError::InvalidModel(format!("metadata '{key}' is not an array"))
        })?;
        let mut out = Vec::with_capacity(items.len());
        for item in items {
            let s = item.as_str().ok_or_else(|| {
                EngineError::InvalidModel(format!("metadata '{key}' contains non-string element"))
            })?;
            out.push(String::from(s));
        }
        Ok(Some(out))
    }

    pub fn get_f32_array(&self, key: &str) -> Result<Option<Vec<f32>>, EngineError> {
        let Some(val) = self.metadata.get(key) else {
            return Ok(None);
        };
        let items = val.as_array().ok_or_else(|| {
            EngineError::InvalidModel(format!("metadata '{key}' is not an array"))
        })?;
        let mut out = Vec::with_capacity(items.len());
        for item in items {
            let f = item.as_f32().ok_or_else(|| {
                EngineError::InvalidModel(format!("metadata '{key}' contains non-float element"))
            })?;
            out.push(f);
        }
        Ok(Some(out))
    }

    pub fn tensor_info(&self, name: &str) -> Option<&GgufTensorInfo> {
        self.tensor_index.get(name).map(|&idx| &self.tensors[idx])
    }

    /// Raw byte slice for a named tensor.
    pub fn tensor_bytes(&self, name: &str) -> Result<&'a [u8], EngineError> {
        let info = self.tensor_info(name).ok_or_else(|| {
            EngineError::InvalidModel(format!("missing required GGUF tensor: '{name}'"))
        })?;
        let end = info
            .offset
            .checked_add(info.byte_size)
            .ok_or(EngineError::Overflow("gguf tensor slice"))?;
        Ok(&self.data[info.offset..end])
    }

    /// Decode a named tensor (`F32`, `F16`, `Q4_0`, or `Q8_0`) into a contiguous `Vec<f32>`.
    pub fn load_tensor_f32(&self, name: &str) -> Result<(Vec<usize>, Vec<f32>), EngineError> {
        let info = self.tensor_info(name).ok_or_else(|| {
            EngineError::InvalidModel(format!("missing required GGUF tensor: '{name}'"))
        })?;
        let raw = self.tensor_bytes(name)?;
        let out = decode_tensor_f32(raw, info.dtype, info.num_elements)?;
        Ok((info.dims.clone(), out))
    }
}

/// Decode raw tensor bytes of `dtype` into `num_elements` `f32` values.
pub fn decode_tensor_f32(
    raw: &[u8],
    dtype: GgmlType,
    num_elements: usize,
) -> Result<Vec<f32>, EngineError> {
    let expected_bytes = dtype.byte_size_for_elements(num_elements)?;
    if raw.len() != expected_bytes {
        return Err(EngineError::InvalidModel(format!(
            "tensor byte length mismatch: expected {expected_bytes}, got {}",
            raw.len()
        )));
    }

    match dtype {
        GgmlType::F32 => {
            let mut out = Vec::with_capacity(num_elements);
            for &chunk in raw.as_chunks::<4>().0 {
                out.push(f32::from_le_bytes(chunk));
            }
            Ok(out)
        }
        GgmlType::F16 => {
            let mut out = Vec::with_capacity(num_elements);
            for &chunk in raw.as_chunks::<2>().0 {
                out.push(f16_to_f32(u16::from_le_bytes(chunk)));
            }
            Ok(out)
        }
        GgmlType::Q4_0 => {
            let mut out = vec![0.0f32; num_elements];
            let blocks = num_elements / 32;
            for b in 0..blocks {
                let block = &raw[b * 18..(b + 1) * 18];
                let scale = f16_to_f32(u16::from_le_bytes([block[0], block[1]]));
                let dst = &mut out[b * 32..(b + 1) * 32];
                for j in 0..16 {
                    let byte = block[2 + j];
                    let x0 = ((byte & 0x0F) as i32) - 8;
                    let x1 = ((byte >> 4) as i32) - 8;
                    dst[j] = (x0 as f32) * scale;
                    dst[j + 16] = (x1 as f32) * scale;
                }
            }
            Ok(out)
        }
        GgmlType::Q8_0 => {
            let mut out = vec![0.0f32; num_elements];
            let blocks = num_elements / 32;
            for b in 0..blocks {
                let block = &raw[b * 34..(b + 1) * 34];
                let scale = f16_to_f32(u16::from_le_bytes([block[0], block[1]]));
                let dst = &mut out[b * 32..(b + 1) * 32];
                for i in 0..32 {
                    dst[i] = (block[2 + i] as i8 as f32) * scale;
                }
            }
            Ok(out)
        }
    }
}

struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.bytes.len().saturating_sub(self.pos)
    }

    fn read_bytes(&mut self, n: usize) -> Result<&'a [u8], EngineError> {
        let end = self
            .pos
            .checked_add(n)
            .ok_or(EngineError::Overflow("gguf reader offset"))?;
        if end > self.bytes.len() {
            return Err(EngineError::InvalidModel(format!(
                "unexpected EOF in GGUF at offset {} (needed {n} bytes, {} remaining)",
                self.pos,
                self.remaining()
            )));
        }
        let slice = &self.bytes[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn read_u8(&mut self) -> Result<u8, EngineError> {
        Ok(self.read_bytes(1)?[0])
    }

    fn read_i8(&mut self) -> Result<i8, EngineError> {
        Ok(self.read_u8()? as i8)
    }

    fn read_u16(&mut self) -> Result<u16, EngineError> {
        let b = self.read_bytes(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }

    fn read_i16(&mut self) -> Result<i16, EngineError> {
        let b = self.read_bytes(2)?;
        Ok(i16::from_le_bytes([b[0], b[1]]))
    }

    fn read_u32(&mut self) -> Result<u32, EngineError> {
        let b = self.read_bytes(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn read_i32(&mut self) -> Result<i32, EngineError> {
        let b = self.read_bytes(4)?;
        Ok(i32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn read_u64(&mut self) -> Result<u64, EngineError> {
        let b = self.read_bytes(8)?;
        Ok(u64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    fn read_i64(&mut self) -> Result<i64, EngineError> {
        let b = self.read_bytes(8)?;
        Ok(i64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    fn read_f32(&mut self) -> Result<f32, EngineError> {
        let b = self.read_bytes(4)?;
        Ok(f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn read_f64(&mut self) -> Result<f64, EngineError> {
        let b = self.read_bytes(8)?;
        Ok(f64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    fn read_string(&mut self) -> Result<String, EngineError> {
        let len_u64 = self.read_u64()?;
        if len_u64 > MAX_STRING_LEN {
            return Err(EngineError::InvalidModel(format!(
                "GGUF string length {len_u64} exceeds limit {MAX_STRING_LEN}"
            )));
        }
        let len =
            usize::try_from(len_u64).map_err(|_| EngineError::Overflow("gguf string length"))?;
        let raw = self.read_bytes(len)?;
        let s = core::str::from_utf8(raw)
            .map_err(|e| EngineError::InvalidModel(format!("invalid UTF-8 in GGUF string: {e}")))?;
        Ok(String::from(s))
    }

    fn read_value(&mut self, value_type: u32, depth: usize) -> Result<GgufValue, EngineError> {
        match value_type {
            0 => Ok(GgufValue::UInt8(self.read_u8()?)),
            1 => Ok(GgufValue::Int8(self.read_i8()?)),
            2 => Ok(GgufValue::UInt16(self.read_u16()?)),
            3 => Ok(GgufValue::Int16(self.read_i16()?)),
            4 => Ok(GgufValue::UInt32(self.read_u32()?)),
            5 => Ok(GgufValue::Int32(self.read_i32()?)),
            6 => Ok(GgufValue::Float32(self.read_f32()?)),
            7 => match self.read_u8()? {
                0 => Ok(GgufValue::Bool(false)),
                1 => Ok(GgufValue::Bool(true)),
                other => Err(EngineError::InvalidModel(format!(
                    "invalid GGUF bool byte: {other}"
                ))),
            },
            8 => Ok(GgufValue::String(self.read_string()?)),
            9 => {
                if depth >= MAX_ARRAY_DEPTH {
                    return Err(EngineError::InvalidModel(String::from(
                        "GGUF array nesting depth exceeded",
                    )));
                }
                let elem_type = self.read_u32()?;
                let len_u64 = self.read_u64()?;
                if len_u64 > MAX_ARRAY_LEN {
                    return Err(EngineError::InvalidModel(format!(
                        "GGUF array length {len_u64} exceeds limit {MAX_ARRAY_LEN}"
                    )));
                }
                let len = usize::try_from(len_u64)
                    .map_err(|_| EngineError::Overflow("gguf array length"))?;
                let min_elem_bytes: usize = match elem_type {
                    0 | 1 | 7 => 1,
                    2 | 3 => 2,
                    4..=6 => 4,
                    8 | 10..=12 => 8,
                    9 => 12,
                    other => {
                        return Err(EngineError::InvalidModel(format!(
                            "unknown GGUF array element type: {other}"
                        )));
                    }
                };
                if len.saturating_mul(min_elem_bytes) > self.remaining() {
                    return Err(EngineError::InvalidModel(format!(
                        "GGUF array length {len} exceeds remaining file bytes ({})",
                        self.remaining()
                    )));
                }
                let mut items = Vec::with_capacity(len);
                for _ in 0..len {
                    items.push(self.read_value(elem_type, depth + 1)?);
                }
                Ok(GgufValue::Array(items))
            }
            10 => Ok(GgufValue::UInt64(self.read_u64()?)),
            11 => Ok(GgufValue::Int64(self.read_i64()?)),
            12 => Ok(GgufValue::Float64(self.read_f64()?)),
            other => Err(EngineError::InvalidModel(format!(
                "unknown GGUF metadata value type: {other}"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::math::f32_to_f16;

    fn push_str(buf: &mut Vec<u8>, s: &str) {
        buf.extend_from_slice(&(s.len() as u64).to_le_bytes());
        buf.extend_from_slice(s.as_bytes());
    }

    fn build_minimal_gguf() -> Vec<u8> {
        let mut buf = Vec::new();
        buf.extend_from_slice(&GGUF_MAGIC);
        buf.extend_from_slice(&3u32.to_le_bytes()); // version 3
        buf.extend_from_slice(&2u64.to_le_bytes()); // 2 tensors
        buf.extend_from_slice(&4u64.to_le_bytes()); // 4 KV pairs

        // KV 1: string
        push_str(&mut buf, "general.architecture");
        buf.extend_from_slice(&8u32.to_le_bytes());
        push_str(&mut buf, "llama");

        // KV 2: u32
        push_str(&mut buf, "llama.block_count");
        buf.extend_from_slice(&4u32.to_le_bytes());
        buf.extend_from_slice(&2u32.to_le_bytes());

        // KV 3: f32
        push_str(&mut buf, "llama.rope.freq_base");
        buf.extend_from_slice(&6u32.to_le_bytes());
        buf.extend_from_slice(&10000.0f32.to_le_bytes());

        // KV 4: string array
        push_str(&mut buf, "tokenizer.ggml.tokens");
        buf.extend_from_slice(&9u32.to_le_bytes());
        buf.extend_from_slice(&8u32.to_le_bytes()); // elem type string
        buf.extend_from_slice(&2u64.to_le_bytes()); // len 2
        push_str(&mut buf, "<bos>");
        push_str(&mut buf, "hi");

        // Tensor 0: F32 [4] at offset 0 (16 bytes)
        push_str(&mut buf, "w_f32");
        buf.extend_from_slice(&1u32.to_le_bytes());
        buf.extend_from_slice(&4u64.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes()); // F32
        buf.extend_from_slice(&0u64.to_le_bytes()); // offset 0

        // Tensor 1: F16 [4] at offset 32 (8 bytes)
        push_str(&mut buf, "w_f16");
        buf.extend_from_slice(&1u32.to_le_bytes());
        buf.extend_from_slice(&4u64.to_le_bytes());
        buf.extend_from_slice(&1u32.to_le_bytes()); // F16
        buf.extend_from_slice(&32u64.to_le_bytes()); // offset 32

        // Pad header to 32-byte alignment
        while buf.len() % 32 != 0 {
            buf.push(0);
        }

        // Data section: tensor 0 (16 bytes) + 16 pad + tensor 1 (8 bytes)
        for v in [1.0f32, -2.5, 3.25, 0.0] {
            buf.extend_from_slice(&v.to_le_bytes());
        }
        buf.resize(buf.len() + 16, 0);
        for v in [0.5f32, -1.0, 2.0, 4.0] {
            buf.extend_from_slice(&f32_to_f16(v).to_le_bytes());
        }
        buf
    }

    #[test]
    fn parses_valid_gguf_v3_with_f32_and_f16_tensors() {
        let bytes = build_minimal_gguf();
        let file = GgufFile::from_bytes(&bytes).unwrap();
        assert_eq!(file.version, 3);
        assert_eq!(file.get_str("general.architecture"), Some("llama"));
        assert_eq!(file.get_u32("llama.block_count"), Some(2));
        assert_eq!(file.get_f32("llama.rope.freq_base"), Some(10000.0));
        assert_eq!(
            file.get_string_array("tokenizer.ggml.tokens").unwrap(),
            Some(vec![String::from("<bos>"), String::from("hi")])
        );

        let (dims0, data0) = file.load_tensor_f32("w_f32").unwrap();
        assert_eq!(dims0, vec![4]);
        assert_eq!(data0, vec![1.0, -2.5, 3.25, 0.0]);

        let (dims1, data1) = file.load_tensor_f32("w_f16").unwrap();
        assert_eq!(dims1, vec![4]);
        assert_eq!(data1, vec![0.5, -1.0, 2.0, 4.0]);
    }

    #[test]
    fn rejects_corrupted_and_truncated_gguf_files() {
        let valid = build_minimal_gguf();

        // Bad magic
        let mut bad_magic = valid.clone();
        bad_magic[0] = b'X';
        assert!(GgufFile::from_bytes(&bad_magic).is_err());

        // Unsupported version (2)
        let mut bad_ver = valid.clone();
        bad_ver[4..8].copy_from_slice(&2u32.to_le_bytes());
        assert!(GgufFile::from_bytes(&bad_ver).is_err());

        // Huge tensor count
        let mut huge_tensors = valid.clone();
        huge_tensors[8..16].copy_from_slice(&u64::MAX.to_le_bytes());
        assert!(GgufFile::from_bytes(&huge_tensors).is_err());

        // Huge KV count
        let mut huge_kv = valid.clone();
        huge_kv[16..24].copy_from_slice(&999_999u64.to_le_bytes());
        assert!(GgufFile::from_bytes(&huge_kv).is_err());

        // Truncated at every prefix up to len - 1
        for cut in [
            0usize,
            1,
            4,
            8,
            16,
            24,
            48,
            valid.len() / 2,
            valid.len() - 1,
        ] {
            assert!(
                GgufFile::from_bytes(&valid[..cut]).is_err(),
                "expected cut={cut} to fail"
            );
        }

        // Missing tensor returns error
        let file = GgufFile::from_bytes(&valid).unwrap();
        assert!(file.load_tensor_f32("nonexistent").is_err());
    }

    #[test]
    fn decodes_q8_0_block() {
        let scale = f32_to_f16(0.25);
        let mut raw = Vec::with_capacity(34);
        raw.extend_from_slice(&scale.to_le_bytes());
        for i in 0..32i8 {
            raw.push((i - 16) as u8);
        }
        let decoded = decode_tensor_f32(&raw, GgmlType::Q8_0, 32).unwrap();
        assert_eq!(decoded.len(), 32);
        assert!((decoded[0] - (-4.0)).abs() < 1e-4);
        assert!((decoded[16] - 0.0).abs() < 1e-4);
        assert!((decoded[31] - 3.75).abs() < 1e-4);
    }

    #[test]
    fn decodes_q4_0_block_exact_ggml_layout() {
        let scale = f32_to_f16(0.5);
        let mut raw = Vec::with_capacity(18);
        raw.extend_from_slice(&scale.to_le_bytes());
        // Byte j packs low nibble -> element j (0..16), high nibble -> element j+16 (16..32),
        // each biased by -8 (so 0 -> -8, 8 -> 0, 15 -> +7).
        for j in 0..16u8 {
            let lo = j; // 0..15 -> -8..+7
            let hi = 15 - j; // 15..0 -> +7..-8
            raw.push((hi << 4) | lo);
        }
        let decoded = decode_tensor_f32(&raw, GgmlType::Q4_0, 32).unwrap();
        assert_eq!(decoded.len(), 32);
        for j in 0..16usize {
            let expected_lo = ((j as i32) - 8) as f32 * 0.5;
            let expected_hi = ((15 - j as i32) - 8) as f32 * 0.5;
            assert!(
                (decoded[j] - expected_lo).abs() < 1e-6,
                "mismatch at {j}: {} vs {expected_lo}",
                decoded[j]
            );
            assert!(
                (decoded[j + 16] - expected_hi).abs() < 1e-6,
                "mismatch at {}: {} vs {expected_hi}",
                j + 16,
                decoded[j + 16]
            );
        }
    }

    #[test]
    fn rejects_corrupted_or_truncated_q4_0_and_q8_0_tensors() {
        // Non-multiple of 32 elements rejected
        assert!(GgmlType::Q4_0.byte_size_for_elements(30).is_err());
        assert!(GgmlType::Q8_0.byte_size_for_elements(30).is_err());
        // Truncated raw buffers rejected
        assert!(decode_tensor_f32(&[0u8; 17], GgmlType::Q4_0, 32).is_err());
        assert!(decode_tensor_f32(&[0u8; 19], GgmlType::Q4_0, 32).is_err());
        assert!(decode_tensor_f32(&[0u8; 33], GgmlType::Q8_0, 32).is_err());
        assert!(decode_tensor_f32(&[0u8; 35], GgmlType::Q8_0, 32).is_err());

        // Full GGUF file with a Q4_0 tensor truncated by 1 byte must fail cleanly
        let mut buf = Vec::new();
        buf.extend_from_slice(&GGUF_MAGIC);
        buf.extend_from_slice(&3u32.to_le_bytes());
        buf.extend_from_slice(&1u64.to_le_bytes()); // 1 tensor
        buf.extend_from_slice(&0u64.to_le_bytes()); // 0 KVs
        buf.extend_from_slice(&4u64.to_le_bytes());
        buf.extend_from_slice(b"w_q4");
        buf.extend_from_slice(&1u32.to_le_bytes()); // 1D
        buf.extend_from_slice(&32u64.to_le_bytes()); // 32 elements
        buf.extend_from_slice(&2u32.to_le_bytes()); // Q4_0
        buf.extend_from_slice(&0u64.to_le_bytes()); // offset 0
        while !buf.len().is_multiple_of(32) {
            buf.push(0);
        }
        buf.extend_from_slice(&[0u8; 18]);
        assert!(GgufFile::from_bytes(&buf).is_ok());
        assert!(GgufFile::from_bytes(&buf[..buf.len() - 1]).is_err());
    }
}
