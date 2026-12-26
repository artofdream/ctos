use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use crate::error::EngineError;
use crate::tensor::Tensor;

/// Safety limits for parsing untrusted ONNX protobuf files.
pub const MAX_NODES: usize = 10_000;
pub const MAX_INITIALIZERS: usize = 10_000;
pub const MAX_VALUE_INFOS: usize = 10_000;
pub const MAX_ATTRIBUTES: usize = 256;
pub const MAX_DIMS: usize = 16;
pub const MAX_TENSOR_ELEMENTS: usize = 64_000_000;
pub const MAX_STRING_LEN: usize = 4_096;
pub const MAX_NESTING_DEPTH: usize = 16;

/// ONNX `TensorProto.DataType.FLOAT`.
const ONNX_DATA_TYPE_FLOAT: i32 = 1;

/// Parsed subset of an ONNX `ModelProto`.
#[derive(Debug, Clone)]
pub struct OnnxModel {
    pub ir_version: i64,
    pub producer_name: String,
    pub graph: OnnxGraph,
}

/// Parsed subset of an ONNX `GraphProto`.
#[derive(Debug, Clone)]
pub struct OnnxGraph {
    pub name: String,
    pub nodes: Vec<OnnxNode>,
    pub initializers: Vec<(String, Tensor)>,
    pub inputs: Vec<OnnxValueInfo>,
    pub outputs: Vec<OnnxValueInfo>,
}

/// Parsed subset of an ONNX `ValueInfoProto`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OnnxValueInfo {
    pub name: String,
    /// Dimensions where `Some(d)` is a fixed dimension and `None` is symbolic/dynamic.
    pub dims: Vec<Option<usize>>,
}

/// Parsed subset of an ONNX `NodeProto`.
#[derive(Debug, Clone)]
pub struct OnnxNode {
    pub name: String,
    pub op_type: String,
    pub inputs: Vec<String>,
    pub outputs: Vec<String>,
    pub attributes: Vec<OnnxAttribute>,
}

/// Parsed subset of an ONNX `AttributeProto`.
#[derive(Debug, Clone)]
pub struct OnnxAttribute {
    pub name: String,
    pub f: Option<f32>,
    pub i: Option<i64>,
    pub s: Option<String>,
}

/// Parse an ONNX model from a raw protobuf byte slice with full bounds checking.
pub fn parse_onnx_model(bytes: &[u8]) -> Result<OnnxModel, EngineError> {
    if bytes.is_empty() {
        return Err(EngineError::InvalidModel(String::from(
            "empty ONNX byte slice",
        )));
    }
    let mut cur = Cursor::new(bytes, 0);
    let mut ir_version: i64 = 0;
    let mut producer_name = String::new();
    let mut graph: Option<OnnxGraph> = None;

    while !cur.is_eof() {
        let (field, wire) = cur.read_tag()?;
        match (field, wire) {
            (1, 0) => ir_version = cur.read_varint()? as i64,
            (2, 2) => producer_name = cur.read_string()?,
            (7, 2) => {
                let sub = cur.read_bytes()?;
                graph = Some(parse_graph(sub, cur.depth + 1)?);
            }
            _ => cur.skip_field(wire)?,
        }
    }

    if ir_version <= 0 || ir_version > 100 {
        return Err(EngineError::InvalidModel(format!(
            "missing or out-of-range ONNX ir_version: {ir_version}"
        )));
    }
    let graph = graph.ok_or_else(|| {
        EngineError::InvalidModel(String::from("ONNX model is missing GraphProto"))
    })?;
    if graph.nodes.is_empty() {
        return Err(EngineError::InvalidModel(String::from(
            "ONNX graph contains no nodes",
        )));
    }
    if graph.outputs.is_empty() {
        return Err(EngineError::InvalidModel(String::from(
            "ONNX graph declares no outputs",
        )));
    }

    Ok(OnnxModel {
        ir_version,
        producer_name,
        graph,
    })
}

fn parse_graph(bytes: &[u8], depth: usize) -> Result<OnnxGraph, EngineError> {
    check_depth(depth)?;
    let mut cur = Cursor::new(bytes, depth);
    let mut name = String::new();
    let mut nodes = Vec::new();
    let mut initializers = Vec::new();
    let mut inputs = Vec::new();
    let mut outputs = Vec::new();

    while !cur.is_eof() {
        let (field, wire) = cur.read_tag()?;
        match (field, wire) {
            (1, 2) => {
                if nodes.len() >= MAX_NODES {
                    return Err(EngineError::InvalidModel(format!(
                        "node count exceeds limit {MAX_NODES}"
                    )));
                }
                let sub = cur.read_bytes()?;
                nodes.push(parse_node(sub, depth + 1)?);
            }
            (2, 2) => name = cur.read_string()?,
            (5, 2) => {
                if initializers.len() >= MAX_INITIALIZERS {
                    return Err(EngineError::InvalidModel(format!(
                        "initializer count exceeds limit {MAX_INITIALIZERS}"
                    )));
                }
                let sub = cur.read_bytes()?;
                initializers.push(parse_tensor(sub, depth + 1)?);
            }
            (11, 2) => {
                if inputs.len() >= MAX_VALUE_INFOS {
                    return Err(EngineError::InvalidModel(format!(
                        "graph input count exceeds limit {MAX_VALUE_INFOS}"
                    )));
                }
                let sub = cur.read_bytes()?;
                inputs.push(parse_value_info(sub, depth + 1)?);
            }
            (12, 2) => {
                if outputs.len() >= MAX_VALUE_INFOS {
                    return Err(EngineError::InvalidModel(format!(
                        "graph output count exceeds limit {MAX_VALUE_INFOS}"
                    )));
                }
                let sub = cur.read_bytes()?;
                outputs.push(parse_value_info(sub, depth + 1)?);
            }
            _ => cur.skip_field(wire)?,
        }
    }

    Ok(OnnxGraph {
        name,
        nodes,
        initializers,
        inputs,
        outputs,
    })
}

fn parse_node(bytes: &[u8], depth: usize) -> Result<OnnxNode, EngineError> {
    check_depth(depth)?;
    let mut cur = Cursor::new(bytes, depth);
    let mut name = String::new();
    let mut op_type = String::new();
    let mut inputs = Vec::new();
    let mut outputs = Vec::new();
    let mut attributes = Vec::new();

    while !cur.is_eof() {
        let (field, wire) = cur.read_tag()?;
        match (field, wire) {
            (1, 2) => inputs.push(cur.read_string()?),
            (2, 2) => outputs.push(cur.read_string()?),
            (3, 2) => name = cur.read_string()?,
            (4, 2) => op_type = cur.read_string()?,
            (5, 2) => {
                if attributes.len() >= MAX_ATTRIBUTES {
                    return Err(EngineError::InvalidModel(format!(
                        "attribute count exceeds limit {MAX_ATTRIBUTES}"
                    )));
                }
                let sub = cur.read_bytes()?;
                attributes.push(parse_attribute(sub, depth + 1)?);
            }
            _ => cur.skip_field(wire)?,
        }
    }

    if op_type.is_empty() {
        return Err(EngineError::InvalidModel(String::from(
            "NodeProto missing op_type",
        )));
    }

    Ok(OnnxNode {
        name,
        op_type,
        inputs,
        outputs,
        attributes,
    })
}

fn parse_attribute(bytes: &[u8], depth: usize) -> Result<OnnxAttribute, EngineError> {
    check_depth(depth)?;
    let mut cur = Cursor::new(bytes, depth);
    let mut name = String::new();
    let mut f_val = None;
    let mut i_val = None;
    let mut s_val = None;

    while !cur.is_eof() {
        let (field, wire) = cur.read_tag()?;
        match (field, wire) {
            (1, 2) => name = cur.read_string()?,
            (2, 5) => f_val = Some(cur.read_f32()?),
            (3, 0) => i_val = Some(cur.read_varint()? as i64),
            (4, 2) => s_val = Some(cur.read_string()?),
            _ => cur.skip_field(wire)?,
        }
    }

    Ok(OnnxAttribute {
        name,
        f: f_val,
        i: i_val,
        s: s_val,
    })
}

fn parse_tensor(bytes: &[u8], depth: usize) -> Result<(String, Tensor), EngineError> {
    check_depth(depth)?;
    let mut cur = Cursor::new(bytes, depth);
    let mut dims: Vec<usize> = Vec::new();
    let mut data_type: i32 = 0;
    let mut float_data: Vec<f32> = Vec::new();
    let mut raw_data: Option<&[u8]> = None;
    let mut name = String::new();

    while !cur.is_eof() {
        let (field, wire) = cur.read_tag()?;
        match (field, wire) {
            (1, 0) => {
                push_dim(&mut dims, cur.read_varint()? as i64)?;
            }
            (1, 2) => {
                let packed = cur.read_bytes()?;
                let mut pcur = Cursor::new(packed, depth + 1);
                while !pcur.is_eof() {
                    push_dim(&mut dims, pcur.read_varint()? as i64)?;
                }
            }
            (2, 0) => data_type = cur.read_varint()? as i32,
            (4, 5) => {
                if float_data.len() >= MAX_TENSOR_ELEMENTS {
                    return Err(EngineError::InvalidModel(String::from(
                        "tensor float_data exceeds MAX_TENSOR_ELEMENTS",
                    )));
                }
                float_data.push(cur.read_f32()?);
            }
            (4, 2) => {
                let packed = cur.read_bytes()?;
                if packed.len() % 4 != 0 {
                    return Err(EngineError::InvalidModel(String::from(
                        "packed float_data byte length is not a multiple of 4",
                    )));
                }
                let count = packed.len() / 4;
                if float_data
                    .len()
                    .checked_add(count)
                    .is_none_or(|n| n > MAX_TENSOR_ELEMENTS)
                {
                    return Err(EngineError::InvalidModel(String::from(
                        "tensor float_data exceeds MAX_TENSOR_ELEMENTS",
                    )));
                }
                float_data.reserve(count);
                for &chunk in packed.as_chunks::<4>().0 {
                    float_data.push(f32::from_le_bytes(chunk));
                }
            }
            (8, 2) => name = cur.read_string()?,
            (9, 2) => raw_data = Some(cur.read_bytes()?),
            _ => cur.skip_field(wire)?,
        }
    }

    if name.is_empty() {
        return Err(EngineError::InvalidModel(String::from(
            "TensorProto initializer is missing name",
        )));
    }
    if data_type != ONNX_DATA_TYPE_FLOAT {
        return Err(EngineError::UnsupportedDataType(data_type));
    }

    let (_, expected_elems) = Tensor::compute_row_major_strides(&dims)?;
    if expected_elems > MAX_TENSOR_ELEMENTS {
        return Err(EngineError::InvalidModel(format!(
            "tensor '{name}' element count {expected_elems} exceeds limit {MAX_TENSOR_ELEMENTS}"
        )));
    }

    let data = if let Some(raw) = raw_data {
        if raw.len() % 4 != 0 {
            return Err(EngineError::InvalidModel(format!(
                "tensor '{name}' raw_data length {} is not a multiple of 4",
                raw.len()
            )));
        }
        let count = raw.len() / 4;
        if count != expected_elems {
            return Err(EngineError::InvalidModel(format!(
                "tensor '{name}' raw_data has {count} floats, expected {expected_elems}"
            )));
        }
        let mut out = Vec::with_capacity(count);
        for &chunk in raw.as_chunks::<4>().0 {
            out.push(f32::from_le_bytes(chunk));
        }
        out
    } else {
        if float_data.len() != expected_elems {
            return Err(EngineError::InvalidModel(format!(
                "tensor '{name}' float_data has {} floats, expected {expected_elems}",
                float_data.len()
            )));
        }
        float_data
    };

    let tensor = Tensor::from_vec(dims, data)?;
    Ok((name, tensor))
}

fn push_dim(dims: &mut Vec<usize>, val: i64) -> Result<(), EngineError> {
    if dims.len() >= MAX_DIMS {
        return Err(EngineError::InvalidModel(format!(
            "tensor rank exceeds limit {MAX_DIMS}"
        )));
    }
    if val < 0 {
        return Err(EngineError::InvalidModel(format!(
            "negative tensor dimension: {val}"
        )));
    }
    let u = usize::try_from(val).map_err(|_| EngineError::Overflow("tensor dimension"))?;
    dims.push(u);
    Ok(())
}

fn parse_value_info(bytes: &[u8], depth: usize) -> Result<OnnxValueInfo, EngineError> {
    check_depth(depth)?;
    let mut cur = Cursor::new(bytes, depth);
    let mut name = String::new();
    let mut dims = Vec::new();

    while !cur.is_eof() {
        let (field, wire) = cur.read_tag()?;
        match (field, wire) {
            (1, 2) => name = cur.read_string()?,
            (2, 2) => {
                let sub = cur.read_bytes()?;
                dims = parse_type_proto_dims(sub, depth + 1)?;
            }
            _ => cur.skip_field(wire)?,
        }
    }

    Ok(OnnxValueInfo { name, dims })
}

fn parse_type_proto_dims(bytes: &[u8], depth: usize) -> Result<Vec<Option<usize>>, EngineError> {
    check_depth(depth)?;
    let mut cur = Cursor::new(bytes, depth);
    while !cur.is_eof() {
        let (field, wire) = cur.read_tag()?;
        if field == 1 && wire == 2 {
            let sub = cur.read_bytes()?;
            return parse_tensor_type_dims(sub, depth + 1);
        }
        cur.skip_field(wire)?;
    }
    Ok(Vec::new())
}

fn parse_tensor_type_dims(bytes: &[u8], depth: usize) -> Result<Vec<Option<usize>>, EngineError> {
    check_depth(depth)?;
    let mut cur = Cursor::new(bytes, depth);
    while !cur.is_eof() {
        let (field, wire) = cur.read_tag()?;
        if field == 2 && wire == 2 {
            let sub = cur.read_bytes()?;
            return parse_tensor_shape(sub, depth + 1);
        }
        cur.skip_field(wire)?;
    }
    Ok(Vec::new())
}

fn parse_tensor_shape(bytes: &[u8], depth: usize) -> Result<Vec<Option<usize>>, EngineError> {
    check_depth(depth)?;
    let mut cur = Cursor::new(bytes, depth);
    let mut dims = Vec::new();
    while !cur.is_eof() {
        let (field, wire) = cur.read_tag()?;
        if field == 1 && wire == 2 {
            if dims.len() >= MAX_DIMS {
                return Err(EngineError::InvalidModel(format!(
                    "ValueInfo shape rank exceeds limit {MAX_DIMS}"
                )));
            }
            let sub = cur.read_bytes()?;
            dims.push(parse_dimension(sub, depth + 1)?);
        } else {
            cur.skip_field(wire)?;
        }
    }
    Ok(dims)
}

fn parse_dimension(bytes: &[u8], depth: usize) -> Result<Option<usize>, EngineError> {
    check_depth(depth)?;
    let mut cur = Cursor::new(bytes, depth);
    let mut val = None;
    while !cur.is_eof() {
        let (field, wire) = cur.read_tag()?;
        if field == 1 && wire == 0 {
            let raw = cur.read_varint()? as i64;
            if raw < 0 {
                return Err(EngineError::InvalidModel(format!(
                    "negative ValueInfo dimension: {raw}"
                )));
            }
            let u = usize::try_from(raw).map_err(|_| EngineError::Overflow("ValueInfo dim"))?;
            val = Some(u);
        } else {
            cur.skip_field(wire)?;
        }
    }
    Ok(val)
}

fn check_depth(depth: usize) -> Result<(), EngineError> {
    if depth > MAX_NESTING_DEPTH {
        return Err(EngineError::InvalidModel(String::from(
            "protobuf nesting depth exceeded",
        )));
    }
    Ok(())
}

/// Minimal bounds-checked protobuf wire cursor.
struct Cursor<'a> {
    buf: &'a [u8],
    pos: usize,
    depth: usize,
}

impl<'a> Cursor<'a> {
    const fn new(buf: &'a [u8], depth: usize) -> Self {
        Self { buf, pos: 0, depth }
    }

    const fn is_eof(&self) -> bool {
        self.pos >= self.buf.len()
    }

    fn read_varint(&mut self) -> Result<u64, EngineError> {
        let mut result: u64 = 0;
        let mut shift: u32 = 0;
        for _ in 0..10 {
            if self.pos >= self.buf.len() {
                return Err(EngineError::InvalidModel(String::from(
                    "unexpected EOF while reading varint",
                )));
            }
            let byte = self.buf[self.pos];
            self.pos += 1;
            result |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Ok(result);
            }
            shift += 7;
        }
        Err(EngineError::InvalidModel(String::from(
            "varint exceeds 10 bytes",
        )))
    }

    fn read_tag(&mut self) -> Result<(u32, u8), EngineError> {
        let tag = self.read_varint()?;
        let field = u32::try_from(tag >> 3).map_err(|_| {
            EngineError::InvalidModel(String::from("protobuf field number overflow"))
        })?;
        if field == 0 {
            return Err(EngineError::InvalidModel(String::from(
                "invalid protobuf field number 0",
            )));
        }
        let wire = (tag & 0x07) as u8;
        Ok((field, wire))
    }

    fn read_bytes(&mut self) -> Result<&'a [u8], EngineError> {
        let len_u64 = self.read_varint()?;
        let len = usize::try_from(len_u64).map_err(|_| {
            EngineError::InvalidModel(String::from("protobuf length-delimited field overflow"))
        })?;
        let end = self.pos.checked_add(len).ok_or_else(|| {
            EngineError::InvalidModel(String::from("protobuf slice offset overflow"))
        })?;
        if end > self.buf.len() {
            return Err(EngineError::InvalidModel(format!(
                "truncated protobuf length-delimited field: need {len} bytes at offset {}, buf len {}",
                self.pos,
                self.buf.len()
            )));
        }
        let slice = &self.buf[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn read_string(&mut self) -> Result<String, EngineError> {
        let raw = self.read_bytes()?;
        if raw.len() > MAX_STRING_LEN {
            return Err(EngineError::InvalidModel(format!(
                "string length {} exceeds limit {MAX_STRING_LEN}",
                raw.len()
            )));
        }
        let s = core::str::from_utf8(raw).map_err(|_| {
            EngineError::InvalidModel(String::from("invalid UTF-8 in protobuf string"))
        })?;
        Ok(String::from(s))
    }

    fn read_f32(&mut self) -> Result<f32, EngineError> {
        let end = self.pos.checked_add(4).ok_or_else(|| {
            EngineError::InvalidModel(String::from("offset overflow reading f32"))
        })?;
        if end > self.buf.len() {
            return Err(EngineError::InvalidModel(String::from(
                "unexpected EOF reading fixed32",
            )));
        }
        let b = &self.buf[self.pos..end];
        self.pos = end;
        Ok(f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn skip_field(&mut self, wire: u8) -> Result<(), EngineError> {
        match wire {
            0 => {
                let _ = self.read_varint()?;
                Ok(())
            }
            1 => {
                let end = self.pos.checked_add(8).ok_or_else(|| {
                    EngineError::InvalidModel(String::from("offset overflow skipping fixed64"))
                })?;
                if end > self.buf.len() {
                    return Err(EngineError::InvalidModel(String::from(
                        "unexpected EOF skipping fixed64",
                    )));
                }
                self.pos = end;
                Ok(())
            }
            2 => {
                let _ = self.read_bytes()?;
                Ok(())
            }
            5 => {
                let _ = self.read_f32()?;
                Ok(())
            }
            _ => Err(EngineError::InvalidModel(format!(
                "unsupported protobuf wire type: {wire}"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    #[test]
    fn rejects_empty_and_corrupted_inputs() {
        assert!(parse_onnx_model(&[]).is_err());
        // Random garbage / invalid wire type 6
        assert!(parse_onnx_model(&[0x0e, 0xff, 0x01]).is_err());
        // Field 0 is illegal
        assert!(parse_onnx_model(&[0x00]).is_err());
        // Unterminated varint
        assert!(parse_onnx_model(&[0x08, 0x80, 0x80, 0x80]).is_err());
        // Overlong varint (>10 bytes)
        assert!(
            parse_onnx_model(&[
                0x08, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x01
            ])
            .is_err()
        );
        // Truncated length-delimited field (ir_version=8, then graph field 7 len=9999)
        assert!(parse_onnx_model(&[0x08, 0x08, 0x3a, 0x8f, 0x4e, 0x01, 0x02]).is_err());
        // Huge length claiming 2^62 bytes
        assert!(
            parse_onnx_model(&[
                0x08, 0x08, 0x3a, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x3f
            ])
            .is_err()
        );
        // Valid ir_version=8 but missing graph
        assert!(parse_onnx_model(&[0x08, 0x08]).is_err());
    }

    #[test]
    fn rejects_unsupported_tensor_dtype() {
        // Minimal TensorProto with name="w", dims=[2], data_type=7 (INT64)
        let tensor_bytes = vec![
            0x08, 0x02, // field 1 (dims) = 2
            0x10, 0x07, // field 2 (data_type) = 7 (INT64)
            0x42, 0x01, b'w', // field 8 (name) = "w"
        ];
        let err = parse_tensor(&tensor_bytes, 0).unwrap_err();
        assert_eq!(err, EngineError::UnsupportedDataType(7));
    }

    #[test]
    fn parses_raw_data_tensor_and_rejects_bad_length() {
        let mut raw = Vec::new();
        raw.extend_from_slice(&1.5f32.to_le_bytes());
        raw.extend_from_slice(&(-2.0f32).to_le_bytes());
        let mut tensor_bytes = vec![
            0x08,
            0x02, // dims = [2]
            0x10,
            0x01, // data_type = FLOAT (1)
            0x42,
            0x01,
            b'b', // name = "b"
            0x4a,
            raw.len() as u8, // field 9 (raw_data)
        ];
        tensor_bytes.extend_from_slice(&raw);

        let (name, t) = parse_tensor(&tensor_bytes, 0).unwrap();
        assert_eq!(name, "b");
        assert_eq!(t.shape(), &[2]);
        assert_eq!(t.data(), &[1.5, -2.0]);

        // Corrupt dims to [3] -> mismatch with 2 floats in raw_data
        tensor_bytes[1] = 0x03;
        assert!(parse_tensor(&tensor_bytes, 0).is_err());
    }
}
