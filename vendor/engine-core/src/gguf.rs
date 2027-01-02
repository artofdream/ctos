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
use core::fmt;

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

/// Supported GGML tensor data types (Steps 2–6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(non_camel_case_types)]
pub enum GgmlType {
    /// 32-bit IEEE-754 floating point (type 0).
    F32,
    /// 16-bit IEEE-754 floating point (type 1).
    F16,
    /// 4-bit block quantization, 32 elements per block: f16 scale + 16 packed nibble bytes (type 2).
    Q4_0,
    /// 5-bit block quantization, 32 elements per block: f16 scale + 4-byte high bits + 16 nibble bytes (type 6).
    Q5_0,
    /// 5-bit block quantization with min, 32 elements per block: f16 scale + f16 min + 4-byte high bits + 16 nibble bytes (type 7).
    Q5_1,
    /// 8-bit block quantization, 32 elements per block: f16 scale + 32 x i8 (type 8).
    Q8_0,
    /// 4-bit K-quant super-block, 256 elements per 144-byte block (type 12).
    Q4_K,
    /// 5-bit K-quant super-block, 256 elements per 176-byte block (type 13).
    Q5_K,
    /// 6-bit K-quant super-block, 256 elements per 210-byte block (type 14).
    Q6_K,
}

impl GgmlType {
    /// Parse GGML type discriminant from u32.
    pub fn from_u32(v: u32) -> Result<Self, EngineError> {
        match v {
            0 => Ok(Self::F32),
            1 => Ok(Self::F16),
            2 => Ok(Self::Q4_0),
            6 => Ok(Self::Q5_0),
            7 => Ok(Self::Q5_1),
            8 => Ok(Self::Q8_0),
            12 => Ok(Self::Q4_K),
            13 => Ok(Self::Q5_K),
            14 => Ok(Self::Q6_K),
            other => Err(EngineError::UnsupportedDataType(other as i32)),
        }
    }

    /// Number of elements per storage block.
    pub fn block_size(self) -> usize {
        match self {
            Self::F32 | Self::F16 => 1,
            Self::Q4_0 | Self::Q5_0 | Self::Q5_1 | Self::Q8_0 => 32,
            Self::Q4_K | Self::Q5_K | Self::Q6_K => 256,
        }
    }

    /// Number of bytes per storage block.
    pub fn type_size(self) -> usize {
        match self {
            Self::F32 => 4,
            Self::F16 => 2,
            Self::Q4_0 => 18, // 2-byte f16 scale + 16 packed nibble bytes (32 x 4-bit)
            Self::Q5_0 => 22, // 2-byte f16 scale + 4-byte high bits + 16 nibble bytes (32 x 5-bit)
            Self::Q5_1 => 24, // 2-byte f16 scale + 2-byte f16 min + 4-byte high bits + 16 nibble bytes (32 x 5-bit)
            Self::Q8_0 => 34, // 2-byte f16 scale + 32 i8 quants
            Self::Q4_K => 144, // 2 f16 d + 2 f16 dmin + 12 packed 6-bit scales/mins + 128 qs
            Self::Q5_K => 176, // 2 f16 d + 2 f16 dmin + 12 packed 6-bit scales/mins + 32 qh + 128 qs
            Self::Q6_K => 210, // 128 ql + 64 qh + 16 i8 scales + 2 f16 d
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

    pub fn as_i32(&self) -> Option<i32> {
        match *self {
            Self::UInt8(v) => Some(i32::from(v)),
            Self::Int8(v) => Some(i32::from(v)),
            Self::UInt16(v) => Some(i32::from(v)),
            Self::Int16(v) => Some(i32::from(v)),
            Self::UInt32(v) => i32::try_from(v).ok(),
            Self::Int32(v) => Some(v),
            Self::UInt64(v) => i32::try_from(v).ok(),
            Self::Int64(v) => i32::try_from(v).ok(),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match *self {
            Self::Bool(v) => Some(v),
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

/// Random-access backing store for GGUF tensors that are read on demand.
///
/// The host implements this trait for file I/O; the core remains no_std
/// and independent of the operating system.
pub trait GgufTensorSource: Send + Sync {
    /// Total length of the GGUF file in bytes.
    fn byte_len(&self) -> usize;

    /// Fill dst exactly with bytes starting at the absolute file offset.
    fn read_at(&self, offset: usize, dst: &mut [u8]) -> Result<(), EngineError>;
}

#[derive(Clone, Copy)]
struct ExternalSource<'a>(&'a dyn GgufTensorSource);

impl fmt::Debug for ExternalSource<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("GgufTensorSource")
    }
}

/// Fixed-size scratch buffer used when converting streamed tensor data.
pub(crate) const STREAM_CHUNK_BYTES: usize = 64 * 1024;

/// Parsed GGUF v3 file borrowing its tensor payload from the caller's byte slice,
/// or reading tensor payloads from a GgufTensorSource.
#[derive(Debug, Clone)]
pub struct GgufFile<'a> {
    pub version: u32,
    pub alignment: usize,
    pub data_offset: usize,
    pub metadata: BTreeMap<String, GgufValue>,
    pub tensors: Vec<GgufTensorInfo>,
    pub(crate) tensor_index: BTreeMap<String, usize>,
    data: &'a [u8],
    external: Option<ExternalSource<'a>>,
}

impl<'a> GgufFile<'a> {
    /// Parse a GGUF v3 file from an in-memory byte slice.
    pub fn from_bytes(bytes: &'a [u8]) -> Result<Self, EngineError> {
        let mut r = Reader::new(bytes);
        Self::parse(&mut r, None)
    }

    /// Parse the header and tensor directory from a prefix of source.
    ///
    /// Returns Ok(None) when the prefix is too short and more of the file must
    /// be read. Tensor ranges are validated against the complete file length.
    pub fn from_prefix(
        prefix: &'a [u8],
        source: &'a dyn GgufTensorSource,
    ) -> Result<Option<Self>, EngineError> {
        let total_len = source.byte_len();
        if prefix.len() > total_len {
            return Err(EngineError::InvalidModel(String::from(
                "GGUF prefix is longer than the file",
            )));
        }
        let mut r = Reader {
            bytes: prefix,
            pos: 0,
            total_len,
            need_more: false,
        };
        match Self::parse(&mut r, Some(ExternalSource(source))) {
            Ok(file) => Ok(Some(file)),
            Err(_) if r.need_more => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn parse(
        r: &mut Reader<'a>,
        external: Option<ExternalSource<'a>>,
    ) -> Result<Self, EngineError> {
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
            normalize_tensor_dims(&name, &mut dims)?;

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

        let file_len = r.total_len;
        if data_offset > file_len {
            return Err(EngineError::InvalidModel(format!(
                "GGUF alignment padding runs past EOF: data_offset={data_offset}, file_len={}",
                file_len
            )));
        }

        let data = if external.is_some() {
            &[]
        } else {
            &r.bytes[data_offset..]
        };
        let data_len = file_len - data_offset;

        // Validate every tensor's byte range against the data section.
        for t in &tensors {
            let end = t
                .offset
                .checked_add(t.byte_size)
                .ok_or(EngineError::Overflow("gguf tensor end offset"))?;
            if end > data_len {
                return Err(EngineError::InvalidModel(format!(
                    "tensor '{}' range [{}..{}] exceeds data section length {}",
                    t.name, t.offset, end, data_len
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
            external,
        })
    }

    /// Whether tensor payloads are read on demand rather than borrowed.
    pub(crate) fn is_streamed(&self) -> bool {
        self.external.is_some()
    }

    /// Read a relative byte range of a streamed tensor into dst.
    pub(crate) fn read_streamed_tensor(
        &self,
        info: &GgufTensorInfo,
        relative: usize,
        dst: &mut [u8],
    ) -> Result<(), EngineError> {
        let ExternalSource(source) = self.external.ok_or_else(|| {
            EngineError::InvalidModel(String::from("GGUF tensor source is not streamed"))
        })?;
        let tensor_end = relative
            .checked_add(dst.len())
            .ok_or(EngineError::Overflow("gguf tensor slice"))?;
        if tensor_end > info.byte_size {
            return Err(EngineError::InvalidModel(format!(
                "read exceeds GGUF tensor '{}'",
                info.name
            )));
        }
        let start = self
            .data_offset
            .checked_add(info.offset)
            .and_then(|v| v.checked_add(relative))
            .ok_or(EngineError::Overflow("gguf tensor slice"))?;
        let end = start
            .checked_add(dst.len())
            .ok_or(EngineError::Overflow("gguf tensor slice"))?;
        if end > source.byte_len() {
            return Err(EngineError::InvalidModel(format!(
                "read exceeds GGUF file for tensor '{}'",
                info.name
            )));
        }
        source.read_at(start, dst)
    }

    /// Read a complete streamed quantized tensor directly into its final buffer.
    pub(crate) fn read_streamed_bytes(
        &self,
        info: &GgufTensorInfo,
    ) -> Result<Vec<u8>, EngineError> {
        let mut out = vec![0u8; info.byte_size];
        self.read_streamed_tensor(info, 0, &mut out)?;
        Ok(out)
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

    pub fn get_bool(&self, key: &str) -> Option<bool> {
        self.metadata.get(key).and_then(GgufValue::as_bool)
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

    pub fn get_i32_array(&self, key: &str) -> Result<Option<Vec<i32>>, EngineError> {
        let Some(val) = self.metadata.get(key) else {
            return Ok(None);
        };
        let items = val.as_array().ok_or_else(|| {
            EngineError::InvalidModel(format!("metadata '{key}' is not an array"))
        })?;
        let mut out = Vec::with_capacity(items.len());
        for item in items {
            let v = item.as_i32().ok_or_else(|| {
                EngineError::InvalidModel(format!("metadata '{key}' contains non-integer element"))
            })?;
            out.push(v);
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
        if self.external.is_some() {
            return Err(EngineError::InvalidModel(format!(
                "GGUF tensor '{name}' is streamed and cannot be borrowed as a byte slice"
            )));
        }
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
        if self.is_streamed() {
            let block = info.dtype.type_size();
            let block_elems = info.dtype.block_size();
            let chunk = (STREAM_CHUNK_BYTES / block) * block;
            let mut scratch = vec![0u8; chunk.min(info.byte_size)];
            let mut out = Vec::with_capacity(info.num_elements);
            let mut offset = 0;
            while offset < info.byte_size {
                let n = scratch.len().min(info.byte_size - offset);
                self.read_streamed_tensor(info, offset, &mut scratch[..n])?;
                let decoded =
                    decode_tensor_f32(&scratch[..n], info.dtype, (n / block) * block_elems)?;
                out.extend_from_slice(&decoded);
                offset += n;
            }
            return Ok((info.dims.clone(), out));
        }
        let raw = self.tensor_bytes(name)?;
        let out = decode_tensor_f32(raw, info.dtype, info.num_elements)?;
        Ok((info.dims.clone(), out))
    }
}

/// Collapse GGUF tensor dimensions that carry trailing unit axes.
///
/// Some writers (for example `llama-quantize`) record every tensor with the
/// maximum rank of 4 and pad the unused axes with `1`, so a 2D weight arrives as
/// `[ne0, ne1, 1, 1]` and a 1D norm as `[ne0, 1, 1, 1]`. Trailing `1`s are
/// dropped only while more than two dimensions remain, which turns
/// `[ne0, ne1, 1, 1]` into `[ne0, ne1]` and keeps a genuine 2D `[ne0, 1]`
/// (a single output row) two-dimensional.
///
/// A tensor stored with three or four dimensions whose second dimension is `1`
/// and whose remaining trailing dimensions are all `1` is a padded 1D tensor,
/// so it collapses to `[ne0]`. Any dimension at index 2 or above that is
/// greater than `1` is a genuinely 3D/4D tensor, which this engine does not
/// support, and is rejected.
fn normalize_tensor_dims(name: &str, dims: &mut Vec<usize>) -> Result<(), EngineError> {
    let stored_rank = dims.len();
    while dims.len() > 2 && dims.last() == Some(&1) {
        dims.pop();
    }
    if dims.len() > 2 {
        return Err(EngineError::InvalidModel(format!(
            "tensor '{name}' has unsupported dimensions {dims:?}: only 1D and 2D tensors are supported (dimensions beyond the second must be 1)"
        )));
    }
    if stored_rank > 2 && dims.get(1) == Some(&1) {
        dims.truncate(1);
    }
    Ok(())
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
        GgmlType::Q5_0 => {
            let mut out = vec![0.0f32; num_elements];
            let blocks = num_elements / 32;
            for b in 0..blocks {
                let block = &raw[b * 22..(b + 1) * 22];
                let scale = f16_to_f32(u16::from_le_bytes([block[0], block[1]]));
                let qh = u32::from_le_bytes([block[2], block[3], block[4], block[5]]);
                let dst = &mut out[b * 32..(b + 1) * 32];
                for j in 0..16 {
                    let byte = block[6 + j];
                    let xh0 = ((qh >> j) & 1) << 4;
                    let xh1 = ((qh >> (j + 16)) & 1) << 4;
                    let x0 = ((u32::from(byte & 0x0F) | xh0) as i32) - 16;
                    let x1 = ((u32::from(byte >> 4) | xh1) as i32) - 16;
                    dst[j] = (x0 as f32) * scale;
                    dst[j + 16] = (x1 as f32) * scale;
                }
            }
            Ok(out)
        }
        GgmlType::Q5_1 => {
            let mut out = vec![0.0f32; num_elements];
            let blocks = num_elements / 32;
            for b in 0..blocks {
                let block = &raw[b * 24..(b + 1) * 24];
                let scale = f16_to_f32(u16::from_le_bytes([block[0], block[1]]));
                let min = f16_to_f32(u16::from_le_bytes([block[2], block[3]]));
                let qh = u32::from_le_bytes([block[4], block[5], block[6], block[7]]);
                let dst = &mut out[b * 32..(b + 1) * 32];
                for j in 0..16 {
                    let byte = block[8 + j];
                    let xh0 = ((qh >> j) & 1) << 4;
                    let xh1 = ((qh >> (j + 16)) & 1) << 4;
                    let x0 = (u32::from(byte & 0x0F) | xh0) as f32;
                    let x1 = (u32::from(byte >> 4) | xh1) as f32;
                    dst[j] = x0 * scale + min;
                    dst[j + 16] = x1 * scale + min;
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
        GgmlType::Q4_K => {
            let mut out = vec![0.0f32; num_elements];
            let blocks = num_elements / 256;
            for b in 0..blocks {
                let block = &raw[b * 144..(b + 1) * 144];
                decode_q4_k_block(block, &mut out[b * 256..(b + 1) * 256]);
            }
            Ok(out)
        }
        GgmlType::Q5_K => {
            let mut out = vec![0.0f32; num_elements];
            let blocks = num_elements / 256;
            for b in 0..blocks {
                let block = &raw[b * 176..(b + 1) * 176];
                decode_q5_k_block(block, &mut out[b * 256..(b + 1) * 256]);
            }
            Ok(out)
        }
        GgmlType::Q6_K => {
            let mut out = vec![0.0f32; num_elements];
            let blocks = num_elements / 256;
            for b in 0..blocks {
                let block = &raw[b * 210..(b + 1) * 210];
                decode_q6_k_block(block, &mut out[b * 256..(b + 1) * 256]);
            }
            Ok(out)
        }
    }
}

/// Unpack 6-bit scale and min pair for sub-block `j` (`0..8`) from the 12-byte
/// `scales` array of a GGML `block_q4_K`.
#[inline]
pub(crate) fn get_scale_min_k4(j: usize, q: &[u8]) -> (u8, u8) {
    if j < 4 {
        (q[j] & 63, q[j + 4] & 63)
    } else {
        (
            (q[j + 4] & 0x0F) | ((q[j - 4] >> 6) << 4),
            (q[j + 4] >> 4) | ((q[j] >> 6) << 4),
        )
    }
}

/// Dequantize a single 144-byte GGML `block_q4_K` into 256 `f32` elements.
pub(crate) fn decode_q4_k_block(block: &[u8], dst: &mut [f32]) {
    debug_assert_eq!(block.len(), 144);
    debug_assert_eq!(dst.len(), 256);
    let d = f16_to_f32(u16::from_le_bytes([block[0], block[1]]));
    let dmin = f16_to_f32(u16::from_le_bytes([block[2], block[3]]));
    let scales = &block[4..16];
    let qs = &block[16..144];

    for chunk in 0..4 {
        let is = chunk * 2;
        let (sc1, m1) = get_scale_min_k4(is, scales);
        let (sc2, m2) = get_scale_min_k4(is + 1, scales);
        let d1 = d * (sc1 as f32);
        let min1 = dmin * (m1 as f32);
        let d2 = d * (sc2 as f32);
        let min2 = dmin * (m2 as f32);

        let q_slice = &qs[chunk * 32..(chunk + 1) * 32];
        let out_base = chunk * 64;
        for l in 0..32 {
            let byte = q_slice[l];
            dst[out_base + l] = d1 * ((byte & 0x0F) as f32) - min1;
            dst[out_base + 32 + l] = d2 * ((byte >> 4) as f32) - min2;
        }
    }
}

/// Dequantize a single 176-byte GGML `block_q5_K` into 256 `f32` elements.
pub(crate) fn decode_q5_k_block(block: &[u8], dst: &mut [f32]) {
    debug_assert_eq!(block.len(), 176);
    debug_assert_eq!(dst.len(), 256);
    let d = f16_to_f32(u16::from_le_bytes([block[0], block[1]]));
    let dmin = f16_to_f32(u16::from_le_bytes([block[2], block[3]]));
    let scales = &block[4..16];
    let qh = &block[16..48];
    let qs = &block[48..176];

    for chunk in 0..4 {
        let is = chunk * 2;
        let (sc1, m1) = get_scale_min_k4(is, scales);
        let (sc2, m2) = get_scale_min_k4(is + 1, scales);
        let d1 = d * (sc1 as f32);
        let min1 = dmin * (m1 as f32);
        let d2 = d * (sc2 as f32);
        let min2 = dmin * (m2 as f32);

        let u1 = 1u8 << (2 * chunk);
        let u2 = 2u8 << (2 * chunk);
        let q_slice = &qs[chunk * 32..(chunk + 1) * 32];
        let out_base = chunk * 64;
        for l in 0..32 {
            let byte = q_slice[l];
            let h = qh[l];
            let q_lo = (byte & 0x0F) + if (h & u1) != 0 { 16 } else { 0 };
            let q_hi = (byte >> 4) + if (h & u2) != 0 { 16 } else { 0 };
            dst[out_base + l] = d1 * (q_lo as f32) - min1;
            dst[out_base + 32 + l] = d2 * (q_hi as f32) - min2;
        }
    }
}

/// Dequantize a single 210-byte GGML `block_q6_K` into 256 `f32` elements.
pub(crate) fn decode_q6_k_block(block: &[u8], dst: &mut [f32]) {
    debug_assert_eq!(block.len(), 210);
    debug_assert_eq!(dst.len(), 256);
    let ql = &block[0..128];
    let qh = &block[128..192];
    let scales = &block[192..208];
    let d = f16_to_f32(u16::from_le_bytes([block[208], block[209]]));

    for half in 0..2 {
        let ql_h = &ql[half * 64..(half + 1) * 64];
        let qh_h = &qh[half * 32..(half + 1) * 32];
        let sc_h = &scales[half * 8..(half + 1) * 8];
        let out_base = half * 128;

        for l in 0..32 {
            let is = l / 16;
            let qh_b = qh_h[l];
            let q1 = (((ql_h[l] & 0x0F) | ((qh_b & 3) << 4)) as i32) - 32;
            let q2 = (((ql_h[l + 32] & 0x0F) | (((qh_b >> 2) & 3) << 4)) as i32) - 32;
            let q3 = (((ql_h[l] >> 4) | (((qh_b >> 4) & 3) << 4)) as i32) - 32;
            let q4 = (((ql_h[l + 32] >> 4) | (((qh_b >> 6) & 3) << 4)) as i32) - 32;

            dst[out_base + l] = d * (sc_h[is] as i8 as f32) * (q1 as f32);
            dst[out_base + l + 32] = d * (sc_h[is + 2] as i8 as f32) * (q2 as f32);
            dst[out_base + l + 64] = d * (sc_h[is + 4] as i8 as f32) * (q3 as f32);
            dst[out_base + l + 96] = d * (sc_h[is + 6] as i8 as f32) * (q4 as f32);
        }
    }
}

struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
    total_len: usize,
    need_more: bool,
}

impl<'a> Reader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self {
            bytes,
            pos: 0,
            total_len: bytes.len(),
            need_more: false,
        }
    }

    fn remaining(&self) -> usize {
        self.total_len.saturating_sub(self.pos)
    }

    fn read_bytes(&mut self, n: usize) -> Result<&'a [u8], EngineError> {
        let end = self
            .pos
            .checked_add(n)
            .ok_or(EngineError::Overflow("gguf reader offset"))?;
        if end > self.total_len {
            return Err(EngineError::InvalidModel(format!(
                "unexpected EOF in GGUF at offset {} (needed {n} bytes, {} remaining)",
                self.pos,
                self.remaining()
            )));
        }
        if end > self.bytes.len() {
            self.need_more = true;
            return Err(EngineError::InvalidModel(String::from(
                "GGUF prefix does not contain the complete header",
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

    #[test]
    fn decodes_q4_k_block_exact_ggml_layout() {
        // Pack 8 distinct 6-bit scales and 8 distinct 6-bit mins into 12 bytes
        let sc: [u8; 8] = [1, 7, 15, 31, 40, 50, 58, 63];
        let mn: [u8; 8] = [0, 3, 12, 25, 33, 45, 55, 62];
        let mut scales = [0u8; 12];
        for j in 0..4 {
            scales[j] = (sc[j] & 63) | ((sc[j + 4] >> 4) << 6);
            scales[j + 4] = (mn[j] & 63) | ((mn[j + 4] >> 4) << 6);
            scales[j + 8] = (sc[j + 4] & 0x0F) | ((mn[j + 4] & 0x0F) << 4);
        }
        // Verify bit unpacking round-trip for all 8 sub-blocks
        for j in 0..8 {
            assert_eq!(get_scale_min_k4(j, &scales), (sc[j], mn[j]));
        }

        let d_f = 0.25f32;
        let dmin_f = 0.125f32;
        let mut raw = Vec::with_capacity(144);
        raw.extend_from_slice(&f32_to_f16(d_f).to_le_bytes());
        raw.extend_from_slice(&f32_to_f16(dmin_f).to_le_bytes());
        raw.extend_from_slice(&scales);
        for i in 0..128u8 {
            let lo = i & 0x0F;
            let hi = (15 - (i & 0x0F)) & 0x0F;
            raw.push((hi << 4) | lo);
        }
        assert_eq!(raw.len(), 144);

        let decoded = decode_tensor_f32(&raw, GgmlType::Q4_K, 256).unwrap();
        assert_eq!(decoded.len(), 256);
        for chunk in 0..4 {
            let is = chunk * 2;
            let d1 = d_f * (sc[is] as f32);
            let m1 = dmin_f * (mn[is] as f32);
            let d2 = d_f * (sc[is + 1] as f32);
            let m2 = dmin_f * (mn[is + 1] as f32);
            for l in 0..32 {
                let idx = chunk * 32 + l;
                let lo = (idx as u8) & 0x0F;
                let hi = (15 - lo) & 0x0F;
                let exp1 = d1 * (lo as f32) - m1;
                let exp2 = d2 * (hi as f32) - m2;
                assert!(
                    (decoded[chunk * 64 + l] - exp1).abs() < 1e-5,
                    "Q4_K lo mismatch at {}: {} vs {exp1}",
                    chunk * 64 + l,
                    decoded[chunk * 64 + l]
                );
                assert!(
                    (decoded[chunk * 64 + 32 + l] - exp2).abs() < 1e-5,
                    "Q4_K hi mismatch at {}: {} vs {exp2}",
                    chunk * 64 + 32 + l,
                    decoded[chunk * 64 + 32 + l]
                );
            }
        }
    }

    #[test]
    fn decodes_q6_k_block_exact_ggml_layout() {
        let mut ql = [0u8; 128];
        let mut qh = [0u8; 64];
        let mut scales = [0i8; 16];
        for (i, s) in scales.iter_mut().enumerate() {
            *s = (i as i8) * 3 - 20; // mix of negative and positive signed scales
        }
        // Choose deterministic 6-bit unsigned quants (0..63) for every element 0..256
        let mut q_expected = [0i32; 256];
        for half in 0..2 {
            for l in 0..32 {
                let base = half * 128;
                let v1 = ((base + l) * 7 + 1) & 63;
                let v2 = ((base + l + 32) * 11 + 3) & 63;
                let v3 = ((base + l + 64) * 13 + 5) & 63;
                let v4 = ((base + l + 96) * 17 + 7) & 63;
                q_expected[base + l] = v1 as i32 - 32;
                q_expected[base + l + 32] = v2 as i32 - 32;
                q_expected[base + l + 64] = v3 as i32 - 32;
                q_expected[base + l + 96] = v4 as i32 - 32;

                ql[half * 64 + l] = ((v1 & 0x0F) | ((v3 & 0x0F) << 4)) as u8;
                ql[half * 64 + l + 32] = ((v2 & 0x0F) | ((v4 & 0x0F) << 4)) as u8;
                qh[half * 32 + l] = (((v1 >> 4) & 3)
                    | (((v2 >> 4) & 3) << 2)
                    | (((v3 >> 4) & 3) << 4)
                    | (((v4 >> 4) & 3) << 6)) as u8;
            }
        }
        let d_f = 0.0625f32;
        let mut raw = Vec::with_capacity(210);
        raw.extend_from_slice(&ql);
        raw.extend_from_slice(&qh);
        for &s in &scales {
            raw.push(s as u8);
        }
        raw.extend_from_slice(&f32_to_f16(d_f).to_le_bytes());
        assert_eq!(raw.len(), 210);

        let decoded = decode_tensor_f32(&raw, GgmlType::Q6_K, 256).unwrap();
        assert_eq!(decoded.len(), 256);
        for i in 0..256 {
            let sc = scales[i / 16] as f32;
            let expected = d_f * sc * (q_expected[i] as f32);
            assert!(
                (decoded[i] - expected).abs() < 1e-5,
                "Q6_K mismatch at {i}: {} vs {expected}",
                decoded[i]
            );
        }
    }

    #[test]
    fn rejects_corrupted_or_truncated_k_quant_tensors() {
        assert_eq!(GgmlType::from_u32(12).unwrap(), GgmlType::Q4_K);
        assert_eq!(GgmlType::from_u32(14).unwrap(), GgmlType::Q6_K);
        assert!(GgmlType::Q4_K.byte_size_for_elements(128).is_err());
        assert!(GgmlType::Q6_K.byte_size_for_elements(128).is_err());
        assert!(decode_tensor_f32(&[0u8; 143], GgmlType::Q4_K, 256).is_err());
        assert!(decode_tensor_f32(&[0u8; 145], GgmlType::Q4_K, 256).is_err());
        assert!(decode_tensor_f32(&[0u8; 209], GgmlType::Q6_K, 256).is_err());
        assert!(decode_tensor_f32(&[0u8; 211], GgmlType::Q6_K, 256).is_err());
    }
    #[test]
    fn decodes_q5_0_block_exact_ggml_layout() {
        let scale = f32_to_f16(0.25);
        let qh: u32 = 0xA55A_5AA5; // alternating high bits across all 32 elements
        let mut raw = Vec::with_capacity(22);
        raw.extend_from_slice(&scale.to_le_bytes());
        raw.extend_from_slice(&qh.to_le_bytes());
        for j in 0..16u8 {
            let lo = j;
            let hi = 15 - j;
            raw.push((hi << 4) | lo);
        }
        let decoded = decode_tensor_f32(&raw, GgmlType::Q5_0, 32).unwrap();
        assert_eq!(decoded.len(), 32);
        for j in 0..16usize {
            let xh0 = ((qh >> j) & 1) << 4;
            let xh1 = ((qh >> (j + 16)) & 1) << 4;
            let exp0 = (((j as u32 | xh0) as i32) - 16) as f32 * 0.25;
            let exp1 = ((((15 - j as u32) | xh1) as i32) - 16) as f32 * 0.25;
            assert!((decoded[j] - exp0).abs() < 1e-6);
            assert!((decoded[j + 16] - exp1).abs() < 1e-6);
        }
        assert!(decode_tensor_f32(&[0u8; 21], GgmlType::Q5_0, 32).is_err());
    }

    #[test]
    fn decode_q5_1_block_matches_ggml_formula() {
        let mut raw = [0u8; 24];
        raw[0..2].copy_from_slice(&0x3800u16.to_le_bytes()); // d = 0.5
        raw[2..4].copy_from_slice(&0xBC00u16.to_le_bytes()); // m = -1.0
        let qh: u32 = 0xA5A5_5A5A;
        raw[4..8].copy_from_slice(&qh.to_le_bytes());
        for j in 0..16 {
            raw[8 + j] = ((j as u8) & 0x0F) | (((15 - j) as u8) << 4);
        }
        let decoded = decode_tensor_f32(&raw, GgmlType::Q5_1, 32).unwrap();
        for j in 0..16 {
            let xh0 = ((qh >> j) & 1) << 4;
            let xh1 = ((qh >> (j + 16)) & 1) << 4;
            let exp0 = ((j as u32 | xh0) as f32) * 0.5 - 1.0;
            let exp1 = (((15 - j) as u32 | xh1) as f32) * 0.5 - 1.0;
            assert!((decoded[j] - exp0).abs() < 1e-6);
            assert!((decoded[j + 16] - exp1).abs() < 1e-6);
        }
        assert_eq!(GgmlType::from_u32(7).unwrap(), GgmlType::Q5_1);
        assert!(decode_tensor_f32(&[0u8; 23], GgmlType::Q5_1, 32).is_err());
    }

    #[test]
    fn decode_q5_k_block_matches_ggml_formula() {
        let mut raw = [0u8; 176];
        raw[0..2].copy_from_slice(&0x3800u16.to_le_bytes()); // d = 0.5
        raw[2..4].copy_from_slice(&0x3400u16.to_le_bytes()); // dmin = 0.25
        for i in 0..12 {
            raw[4 + i] = (i as u8).wrapping_mul(19).wrapping_add(5);
        }
        for i in 0..32 {
            raw[16 + i] = (i as u8).wrapping_mul(37).wrapping_add(11);
        }
        for i in 0..128 {
            raw[48 + i] = (i as u8).wrapping_mul(29).wrapping_add(3);
        }
        let decoded = decode_tensor_f32(&raw, GgmlType::Q5_K, 256).unwrap();
        let scales = &raw[4..16];
        let qh = &raw[16..48];
        let qs = &raw[48..176];
        for chunk in 0..4 {
            let (sc1, m1) = get_scale_min_k4(chunk * 2, scales);
            let (sc2, m2) = get_scale_min_k4(chunk * 2 + 1, scales);
            let u1 = 1u8 << (2 * chunk);
            let u2 = 2u8 << (2 * chunk);
            for l in 0..32 {
                let b = qs[chunk * 32 + l];
                let h = qh[l];
                let q1 = (b & 0x0F) + if (h & u1) != 0 { 16 } else { 0 };
                let q2 = (b >> 4) + if (h & u2) != 0 { 16 } else { 0 };
                let exp1 = 0.5 * (sc1 as f32) * (q1 as f32) - 0.25 * (m1 as f32);
                let exp2 = 0.5 * (sc2 as f32) * (q2 as f32) - 0.25 * (m2 as f32);
                assert!((decoded[chunk * 64 + l] - exp1).abs() < 1e-5);
                assert!((decoded[chunk * 64 + 32 + l] - exp2).abs() < 1e-5);
            }
        }
        assert_eq!(GgmlType::from_u32(13).unwrap(), GgmlType::Q5_K);
        assert!(GgmlType::Q5_K.byte_size_for_elements(128).is_err());
        assert!(decode_tensor_f32(&[0u8; 175], GgmlType::Q5_K, 256).is_err());
    }

    /// Build a GGUF v3 file holding one F32 tensor `w` with the given dimensions.
    fn build_single_f32_tensor_gguf(dims: &[u64]) -> Vec<u8> {
        let mut buf = Vec::new();
        buf.extend_from_slice(&GGUF_MAGIC);
        buf.extend_from_slice(&3u32.to_le_bytes());
        buf.extend_from_slice(&1u64.to_le_bytes()); // 1 tensor
        buf.extend_from_slice(&0u64.to_le_bytes()); // 0 KV pairs

        push_str(&mut buf, "w");
        buf.extend_from_slice(&(dims.len() as u32).to_le_bytes());
        for &d in dims {
            buf.extend_from_slice(&d.to_le_bytes());
        }
        buf.extend_from_slice(&0u32.to_le_bytes()); // F32
        buf.extend_from_slice(&0u64.to_le_bytes()); // offset 0
        while buf.len() % 32 != 0 {
            buf.push(0);
        }
        let elems = dims.iter().product::<u64>().max(1) as usize;
        for i in 0..elems {
            buf.extend_from_slice(&(i as f32).to_le_bytes());
        }
        buf
    }

    fn parsed_dims(dims: &[u64]) -> Result<Vec<usize>, EngineError> {
        let bytes = build_single_f32_tensor_gguf(dims);
        let file = GgufFile::from_bytes(&bytes)?;
        Ok(file.tensor_info("w").unwrap().dims.clone())
    }

    #[test]
    fn strips_trailing_unit_dims_from_padded_4d_tensors() {
        // 2D weight padded to 4D by llama-quantize.
        assert_eq!(parsed_dims(&[64, 172, 1, 1]).unwrap(), vec![64, 172]);
        // 1D norm padded to 4D collapses all the way to 1D.
        assert_eq!(parsed_dims(&[64, 1, 1, 1]).unwrap(), vec![64]);
        // 3D padding behaves the same way.
        assert_eq!(parsed_dims(&[64, 172, 1]).unwrap(), vec![64, 172]);
        assert_eq!(parsed_dims(&[64, 1, 1]).unwrap(), vec![64]);
        // Only the trailing axes are padding: a unit axis before a non-unit one is real.
        assert!(parsed_dims(&[64, 1, 2, 1]).is_err());

        // Element count and payload decoding are unaffected by the dropped axes.
        let bytes = build_single_f32_tensor_gguf(&[4, 3, 1, 1]);
        let file = GgufFile::from_bytes(&bytes).unwrap();
        let info = file.tensor_info("w").unwrap();
        assert_eq!(info.num_elements, 12);
        let (dims, data) = file.load_tensor_f32("w").unwrap();
        assert_eq!(dims, vec![4, 3]);
        assert_eq!(data.len(), 12);
    }

    #[test]
    fn keeps_stored_1d_and_2d_dims_unchanged() {
        assert_eq!(parsed_dims(&[64]).unwrap(), vec![64]);
        assert_eq!(parsed_dims(&[1]).unwrap(), vec![1]);
        assert_eq!(parsed_dims(&[64, 172]).unwrap(), vec![64, 172]);
        // A genuine 2D tensor with a single row stays 2D.
        assert_eq!(parsed_dims(&[64, 1]).unwrap(), vec![64, 1]);
        assert_eq!(parsed_dims(&[1, 1]).unwrap(), vec![1, 1]);
    }

    #[test]
    fn rejects_genuinely_3d_or_4d_tensors() {
        for dims in [
            &[4u64, 4, 2][..],
            &[4, 4, 1, 2],
            &[4, 4, 2, 1],
            &[2, 2, 2, 2],
        ] {
            let err = parsed_dims(dims).unwrap_err();
            let msg = format!("{err:?}");
            assert!(
                msg.contains("unsupported dimensions") && msg.contains("'w'"),
                "dims {dims:?}: {msg}"
            );
        }
    }

    #[test]
    fn rejects_zero_dimensions_even_when_trailing() {
        assert!(parsed_dims(&[0]).is_err());
        assert!(parsed_dims(&[4, 0]).is_err());
        assert!(parsed_dims(&[4, 4, 0, 1]).is_err());
        assert!(parsed_dims(&[4, 4, 1, 0]).is_err());
        // n_dims == 0 is rejected.
        assert!(parsed_dims(&[]).is_err());
    }
}
