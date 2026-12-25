use alloc::collections::{BTreeMap, VecDeque};
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use crate::error::EngineError;
use crate::onnx::{OnnxAttribute, OnnxModel, OnnxValueInfo, parse_onnx_model};
use crate::ops;
use crate::tensor::Tensor;

/// Load-time memory budget summary reported by the engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemoryBudget {
    pub weights_bytes: usize,
    pub intermediates_bytes: usize,
    pub total_bytes: usize,
    pub weight_tensor_count: usize,
    pub node_count: usize,
}

/// Resolved operator parameters for a compiled graph node.
#[derive(Debug, Clone, PartialEq)]
pub enum OpKind {
    Flatten {
        axis: i64,
    },
    Gemm {
        alpha: f32,
        beta: f32,
        trans_a: bool,
        trans_b: bool,
    },
    Relu,
    Add,
}

/// A compiled node referencing dense slot IDs instead of string names.
#[derive(Debug, Clone)]
pub struct CompiledNode {
    pub name: String,
    pub op: OpKind,
    pub input_slots: Vec<usize>,
    pub output_slot: usize,
}

/// A validated, topologically ordered computation graph ready for execution.
#[derive(Debug, Clone)]
pub struct CompiledModel {
    pub ir_version: i64,
    pub producer_name: String,
    pub graph_name: String,
    pub input_infos: Vec<OnnxValueInfo>,
    pub output_infos: Vec<OnnxValueInfo>,
    input_slots: Vec<usize>,
    output_slots: Vec<usize>,
    slot_names: Vec<String>,
    weights: Vec<Option<Tensor>>,
    nodes: Vec<CompiledNode>,
    weights_bytes: usize,
    weight_tensor_count: usize,
}

impl CompiledModel {
    /// Parse an ONNX byte slice and compile it into a topologically ordered model.
    pub fn from_onnx_bytes(bytes: &[u8]) -> Result<Self, EngineError> {
        let parsed = parse_onnx_model(bytes)?;
        Self::from_onnx_model(parsed)
    }

    /// Compile an already-parsed `OnnxModel`, validating inputs/outputs and computing
    /// topological execution order once at load time.
    pub fn from_onnx_model(model: OnnxModel) -> Result<Self, EngineError> {
        let mut name_to_slot: BTreeMap<String, usize> = BTreeMap::new();
        let mut slot_names: Vec<String> = Vec::new();
        let mut weights: Vec<Option<Tensor>> = Vec::new();

        let alloc_slot = |name: String,
                          map: &mut BTreeMap<String, usize>,
                          names: &mut Vec<String>,
                          weights: &mut Vec<Option<Tensor>>|
         -> usize {
            if let Some(&id) = map.get(&name) {
                return id;
            }
            let id = names.len();
            map.insert(name.clone(), id);
            names.push(name);
            weights.push(None);
            id
        };

        // 1. Register initializers (weights).
        let mut weights_bytes: usize = 0;
        let mut weight_tensor_count: usize = 0;
        let mut initializer_names: BTreeMap<String, ()> = BTreeMap::new();
        for (name, tensor) in model.graph.initializers {
            if initializer_names.contains_key(&name) {
                return Err(EngineError::InvalidGraph(format!(
                    "duplicate initializer name: '{name}'"
                )));
            }
            initializer_names.insert(name.clone(), ());
            weights_bytes = weights_bytes
                .checked_add(tensor.byte_len())
                .ok_or(EngineError::Overflow("weights_bytes"))?;
            weight_tensor_count += 1;
            let slot = alloc_slot(name, &mut name_to_slot, &mut slot_names, &mut weights);
            weights[slot] = Some(tensor);
        }

        // 2. Register true graph inputs (excluding initializers, which older ONNX opsets also list in graph.input).
        let mut input_infos = Vec::new();
        let mut input_slots = Vec::new();
        for vi in model.graph.inputs {
            if initializer_names.contains_key(&vi.name) {
                continue;
            }
            let slot = alloc_slot(
                vi.name.clone(),
                &mut name_to_slot,
                &mut slot_names,
                &mut weights,
            );
            input_slots.push(slot);
            input_infos.push(vi);
        }
        if input_slots.is_empty() {
            return Err(EngineError::InvalidGraph(String::from(
                "graph has no non-initializer runtime inputs",
            )));
        }

        // 3. Validate node operators and register outputs; detect duplicate producers.
        let num_nodes = model.graph.nodes.len();
        let mut producer_of: BTreeMap<String, usize> = BTreeMap::new();
        let mut raw_ops: Vec<OpKind> = Vec::with_capacity(num_nodes);

        for (idx, node) in model.graph.nodes.iter().enumerate() {
            let op = parse_op_kind(&node.op_type, &node.attributes, node.inputs.len())?;
            if node.outputs.len() != 1 || node.outputs[0].is_empty() {
                return Err(EngineError::InvalidGraph(format!(
                    "node '{}' ({}) must have exactly one non-empty output",
                    node.name, node.op_type
                )));
            }
            let out_name = &node.outputs[0];
            if producer_of.contains_key(out_name) || initializer_names.contains_key(out_name) {
                return Err(EngineError::InvalidGraph(format!(
                    "duplicate producer for tensor '{out_name}'"
                )));
            }
            producer_of.insert(out_name.clone(), idx);
            alloc_slot(
                out_name.clone(),
                &mut name_to_slot,
                &mut slot_names,
                &mut weights,
            );
            raw_ops.push(op);
        }

        // 4. Build dependency edges and run Kahn's topological sort; reject missing inputs and cycles.
        let mut adj: Vec<Vec<usize>> = vec![Vec::new(); num_nodes];
        let mut indegree: Vec<usize> = vec![0usize; num_nodes];

        for (idx, node) in model.graph.nodes.iter().enumerate() {
            for inp in &node.inputs {
                if inp.is_empty() {
                    continue;
                }
                if let Some(&prod_idx) = producer_of.get(inp) {
                    adj[prod_idx].push(idx);
                    indegree[idx] += 1;
                } else if !name_to_slot.contains_key(inp) {
                    return Err(EngineError::InvalidGraph(format!(
                        "node '{}' ({}) references undefined input '{inp}'",
                        node.name, node.op_type
                    )));
                }
            }
        }

        let mut ready: VecDeque<usize> = VecDeque::new();
        for (idx, &deg) in indegree.iter().enumerate() {
            if deg == 0 {
                ready.push_back(idx);
            }
        }

        let mut topo_order: Vec<usize> = Vec::with_capacity(num_nodes);
        while let Some(u) = ready.pop_front() {
            topo_order.push(u);
            for &v in &adj[u] {
                indegree[v] -= 1;
                if indegree[v] == 0 {
                    ready.push_back(v);
                }
            }
        }

        if topo_order.len() != num_nodes {
            return Err(EngineError::InvalidGraph(String::from(
                "cycle detected in computation graph",
            )));
        }

        // 5. Materialize compiled nodes in topological order with dense slot indices.
        let mut compiled_nodes = Vec::with_capacity(num_nodes);
        for idx in topo_order {
            let node = &model.graph.nodes[idx];
            let mut in_slots = Vec::with_capacity(node.inputs.len());
            for inp in &node.inputs {
                if inp.is_empty() {
                    continue;
                }
                let &slot = name_to_slot.get(inp).ok_or_else(|| {
                    EngineError::InvalidGraph(format!("unresolved input '{inp}'"))
                })?;
                in_slots.push(slot);
            }
            let &out_slot = name_to_slot.get(&node.outputs[0]).ok_or_else(|| {
                EngineError::InvalidGraph(format!("unresolved output '{}'", node.outputs[0]))
            })?;
            compiled_nodes.push(CompiledNode {
                name: node.name.clone(),
                op: raw_ops[idx].clone(),
                input_slots: in_slots,
                output_slot: out_slot,
            });
        }

        // 6. Resolve declared graph outputs.
        let mut output_slots = Vec::with_capacity(model.graph.outputs.len());
        for vo in &model.graph.outputs {
            let &slot = name_to_slot.get(&vo.name).ok_or_else(|| {
                EngineError::InvalidGraph(format!(
                    "graph output '{}' is not produced by any node or input",
                    vo.name
                ))
            })?;
            output_slots.push(slot);
        }

        Ok(Self {
            ir_version: model.ir_version,
            producer_name: model.producer_name,
            graph_name: model.graph.name,
            input_infos,
            output_infos: model.graph.outputs,
            input_slots,
            output_slots,
            slot_names,
            weights,
            nodes: compiled_nodes,
            weights_bytes,
            weight_tensor_count,
        })
    }

    /// Return the compiled nodes in their precomputed topological execution order.
    #[must_use]
    pub fn execution_order(&self) -> &[CompiledNode] {
        &self.nodes
    }

    /// Return initializer names and shapes for inspection / reference checks.
    #[must_use]
    pub fn initializers(&self) -> Vec<(&str, &[usize])> {
        let mut out = Vec::with_capacity(self.weight_tensor_count);
        for (slot, maybe_t) in self.weights.iter().enumerate() {
            if let Some(t) = maybe_t {
                out.push((self.slot_names[slot].as_str(), t.shape()));
            }
        }
        out
    }

    /// Estimate the load-time memory budget for a given primary input shape.
    ///
    /// If `input_shape` is `None`, resolves the model's declared first input shape
    /// with any dynamic dimension set to 1.
    pub fn memory_budget(
        &self,
        input_shape: Option<&[usize]>,
    ) -> Result<MemoryBudget, EngineError> {
        let shape: Vec<usize> = match input_shape {
            Some(s) => s.to_vec(),
            None => self
                .input_infos
                .first()
                .map(|vi| vi.dims.iter().map(|d| d.unwrap_or(1)).collect())
                .unwrap_or_default(),
        };

        let mut shapes: Vec<Option<Vec<usize>>> = self
            .weights
            .iter()
            .map(|w| w.as_ref().map(|t| t.shape().to_vec()))
            .collect();
        if let Some(&in_slot) = self.input_slots.first() {
            shapes[in_slot] = Some(shape);
        }

        let mut intermediates_bytes: usize = 0;
        for node in &self.nodes {
            let out_shape = infer_node_shape(node, &shapes)?;
            let (_, elems) = Tensor::compute_row_major_strides(&out_shape)?;
            let bytes = elems
                .checked_mul(4)
                .ok_or(EngineError::Overflow("intermediate tensor bytes"))?;
            intermediates_bytes = intermediates_bytes
                .checked_add(bytes)
                .ok_or(EngineError::Overflow("intermediates_bytes"))?;
            shapes[node.output_slot] = Some(out_shape);
        }

        let total_bytes = self
            .weights_bytes
            .checked_add(intermediates_bytes)
            .ok_or(EngineError::Overflow("total_bytes"))?;

        Ok(MemoryBudget {
            weights_bytes: self.weights_bytes,
            intermediates_bytes,
            total_bytes,
            weight_tensor_count: self.weight_tensor_count,
            node_count: self.nodes.len(),
        })
    }

    /// Create a reusable execution session whose intermediate buffers are retained
    /// across calls to avoid per-inference heap allocations.
    #[must_use]
    pub fn new_session(&self) -> Session {
        let slot_count = self.slot_names.len();
        Session {
            slots: vec![None; slot_count],
        }
    }

    /// Execute the model for a single primary input tensor using a reusable `Session`.
    pub fn run_with_session<'s>(
        &self,
        session: &'s mut Session,
        input: Tensor,
    ) -> Result<&'s Tensor, EngineError> {
        if self.input_slots.len() != 1 {
            return Err(EngineError::InvalidGraph(format!(
                "expected 1 runtime input, model declares {}",
                self.input_slots.len()
            )));
        }
        if session.slots.len() != self.slot_names.len() {
            return Err(EngineError::InvalidArgument(String::from(
                "Session does not match this CompiledModel",
            )));
        }

        let in_slot = self.input_slots[0];
        session.slots[in_slot] = Some(input);

        for node in &self.nodes {
            let out_slot = node.output_slot;
            // Take or create the reusable output buffer for this slot.
            let mut out_buf = session.slots[out_slot]
                .take()
                .unwrap_or_else(|| Tensor::zeros(vec![0]).expect("empty zeros cannot fail"));

            let res = match &node.op {
                OpKind::Flatten { axis } => {
                    let x = self.slot_ref(session, node.input_slots[0])?;
                    ops::flatten_into(x.view(), *axis, &mut out_buf)
                }
                OpKind::Gemm {
                    alpha,
                    beta,
                    trans_a,
                    trans_b,
                } => {
                    let a = self.slot_ref(session, node.input_slots[0])?;
                    let b = self.slot_ref(session, node.input_slots[1])?;
                    let c = if node.input_slots.len() == 3 {
                        Some(self.slot_ref(session, node.input_slots[2])?.view())
                    } else {
                        None
                    };
                    ops::gemm_into(
                        a.view(),
                        b.view(),
                        c,
                        *alpha,
                        *beta,
                        *trans_a,
                        *trans_b,
                        &mut out_buf,
                    )
                }
                OpKind::Relu => {
                    let x = self.slot_ref(session, node.input_slots[0])?;
                    ops::relu_into(x.view(), &mut out_buf)
                }
                OpKind::Add => {
                    let a = self.slot_ref(session, node.input_slots[0])?;
                    let b = self.slot_ref(session, node.input_slots[1])?;
                    ops::add_into(a.view(), b.view(), &mut out_buf)
                }
            };

            res?;
            session.slots[out_slot] = Some(out_buf);
        }

        let primary_out = self.output_slots[0];
        session.slots[primary_out].as_ref().ok_or_else(|| {
            EngineError::InvalidGraph(String::from("primary output tensor was not produced"))
        })
    }

    /// Convenience one-shot inference helper.
    pub fn run(&self, input: Tensor) -> Result<Tensor, EngineError> {
        let mut session = self.new_session();
        let out = self.run_with_session(&mut session, input)?;
        Ok(out.clone())
    }

    fn slot_ref<'a>(
        &'a self,
        session: &'a Session,
        slot: usize,
    ) -> Result<&'a Tensor, EngineError> {
        if let Some(w) = &self.weights[slot] {
            return Ok(w);
        }
        session.slots[slot].as_ref().ok_or_else(|| {
            EngineError::InvalidGraph(format!(
                "tensor slot '{}' not populated before use",
                self.slot_names[slot]
            ))
        })
    }
}

/// Reusable intermediate-tensor storage for repeated inferences on a `CompiledModel`.
#[derive(Debug, Clone)]
pub struct Session {
    slots: Vec<Option<Tensor>>,
}

impl Session {
    /// Total bytes currently held across intermediate/output buffers (excluding the input slot).
    #[must_use]
    pub fn allocated_bytes(&self) -> usize {
        self.slots
            .iter()
            .filter_map(|s| s.as_ref())
            .map(Tensor::byte_len)
            .sum()
    }
}

fn parse_op_kind(
    op_type: &str,
    attrs: &[OnnxAttribute],
    input_count: usize,
) -> Result<OpKind, EngineError> {
    match op_type {
        "Flatten" => {
            if input_count != 1 {
                return Err(EngineError::InvalidGraph(format!(
                    "Flatten expects 1 input, got {input_count}"
                )));
            }
            let axis = find_attr_i(attrs, "axis").unwrap_or(1);
            Ok(OpKind::Flatten { axis })
        }
        "Gemm" => {
            if input_count != 2 && input_count != 3 {
                return Err(EngineError::InvalidGraph(format!(
                    "Gemm expects 2 or 3 inputs, got {input_count}"
                )));
            }
            let alpha = find_attr_f(attrs, "alpha").unwrap_or(1.0);
            let beta = find_attr_f(attrs, "beta").unwrap_or(1.0);
            let trans_a = find_attr_i(attrs, "transA").unwrap_or(0) != 0;
            let trans_b = find_attr_i(attrs, "transB").unwrap_or(0) != 0;
            Ok(OpKind::Gemm {
                alpha,
                beta,
                trans_a,
                trans_b,
            })
        }
        "Relu" => {
            if input_count != 1 {
                return Err(EngineError::InvalidGraph(format!(
                    "Relu expects 1 input, got {input_count}"
                )));
            }
            Ok(OpKind::Relu)
        }
        "Add" => {
            if input_count != 2 {
                return Err(EngineError::InvalidGraph(format!(
                    "Add expects 2 inputs, got {input_count}"
                )));
            }
            Ok(OpKind::Add)
        }
        other => Err(EngineError::UnsupportedOperator(String::from(other))),
    }
}

fn find_attr_i(attrs: &[OnnxAttribute], name: &str) -> Option<i64> {
    attrs.iter().find(|a| a.name == name).and_then(|a| a.i)
}

fn find_attr_f(attrs: &[OnnxAttribute], name: &str) -> Option<f32> {
    attrs.iter().find(|a| a.name == name).and_then(|a| a.f)
}

fn infer_node_shape(
    node: &CompiledNode,
    shapes: &[Option<Vec<usize>>],
) -> Result<Vec<usize>, EngineError> {
    let get = |slot: usize| -> Result<&[usize], EngineError> {
        shapes[slot]
            .as_deref()
            .ok_or_else(|| EngineError::InvalidGraph(String::from("missing shape during planning")))
    };
    match &node.op {
        OpKind::Flatten { axis } => ops::flatten_output_shape(get(node.input_slots[0])?, *axis),
        OpKind::Gemm {
            trans_a, trans_b, ..
        } => {
            let a = get(node.input_slots[0])?;
            let b = get(node.input_slots[1])?;
            let c = if node.input_slots.len() == 3 {
                Some(get(node.input_slots[2])?)
            } else {
                None
            };
            let (m, _k, n) = ops::gemm_output_shape(a, b, c, *trans_a, *trans_b)?;
            Ok(vec![m, n])
        }
        OpKind::Relu => Ok(get(node.input_slots[0])?.to_vec()),
        OpKind::Add => {
            let a = get(node.input_slots[0])?;
            let b = get(node.input_slots[1])?;
            ops::broadcast_shape(a, b)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::onnx::{OnnxGraph, OnnxNode};
    use alloc::vec;

    fn make_branched_model(reversed_nodes: bool) -> OnnxModel {
        // Two parallel branches from Flatten -> Gemm+Relu (branch A and branch B) -> Add
        let w_a =
            Tensor::from_vec(vec![2, 4], vec![1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0]).unwrap();
        let b_a = Tensor::from_vec(vec![2], vec![0.5, -0.5]).unwrap();
        let w_b =
            Tensor::from_vec(vec![2, 4], vec![0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0]).unwrap();
        let b_b = Tensor::from_vec(vec![2], vec![1.0, 2.0]).unwrap();

        let mut nodes = vec![
            OnnxNode {
                name: String::from("flat"),
                op_type: String::from("Flatten"),
                inputs: vec![String::from("x")],
                outputs: vec![String::from("xf")],
                attributes: vec![],
            },
            OnnxNode {
                name: String::from("gemm_a"),
                op_type: String::from("Gemm"),
                inputs: vec![String::from("xf"), String::from("w_a"), String::from("b_a")],
                outputs: vec![String::from("ga")],
                attributes: vec![OnnxAttribute {
                    name: String::from("transB"),
                    f: None,
                    i: Some(1),
                    s: None,
                }],
            },
            OnnxNode {
                name: String::from("relu_a"),
                op_type: String::from("Relu"),
                inputs: vec![String::from("ga")],
                outputs: vec![String::from("ra")],
                attributes: vec![],
            },
            OnnxNode {
                name: String::from("gemm_b"),
                op_type: String::from("Gemm"),
                inputs: vec![String::from("xf"), String::from("w_b"), String::from("b_b")],
                outputs: vec![String::from("gb")],
                attributes: vec![OnnxAttribute {
                    name: String::from("transB"),
                    f: None,
                    i: Some(1),
                    s: None,
                }],
            },
            OnnxNode {
                name: String::from("relu_b"),
                op_type: String::from("Relu"),
                inputs: vec![String::from("gb")],
                outputs: vec![String::from("rb")],
                attributes: vec![],
            },
            OnnxNode {
                name: String::from("join"),
                op_type: String::from("Add"),
                inputs: vec![String::from("ra"), String::from("rb")],
                outputs: vec![String::from("y")],
                attributes: vec![],
            },
        ];

        if reversed_nodes {
            nodes.reverse();
        }

        OnnxModel {
            ir_version: 8,
            producer_name: String::from("unit-test"),
            graph: OnnxGraph {
                name: String::from("branched"),
                nodes,
                initializers: vec![
                    (String::from("w_a"), w_a),
                    (String::from("b_a"), b_a),
                    (String::from("w_b"), w_b),
                    (String::from("b_b"), b_b),
                ],
                inputs: vec![OnnxValueInfo {
                    name: String::from("x"),
                    dims: vec![None, Some(1), Some(2), Some(2)],
                }],
                outputs: vec![OnnxValueInfo {
                    name: String::from("y"),
                    dims: vec![None, Some(2)],
                }],
            },
        }
    }

    #[test]
    fn topological_sort_handles_reversed_branched_graph_and_budget() {
        let compiled = CompiledModel::from_onnx_model(make_branched_model(true)).unwrap();
        let names: Vec<&str> = compiled
            .execution_order()
            .iter()
            .map(|n| n.name.as_str())
            .collect();
        // Flatten must come first; join must come last.
        assert_eq!(names[0], "flat");
        assert_eq!(names[names.len() - 1], "join");

        let budget = compiled.memory_budget(Some(&[1, 1, 2, 2])).unwrap();
        // Weights: 2*(2*4 + 2) = 20 f32 = 80 B
        assert_eq!(budget.weights_bytes, 80);
        // Intermediates: xf(4) + ga(2) + ra(2) + gb(2) + rb(2) + y(2) = 14 f32 = 56 B
        assert_eq!(budget.intermediates_bytes, 56);
        assert_eq!(budget.total_bytes, 136);

        let x = Tensor::from_vec(vec![1, 1, 2, 2], vec![2.0, -3.0, -5.0, 4.0]).unwrap();
        // Branch A: [2.0+0.5, -3.0-0.5] = [2.5, -3.5] -> Relu -> [2.5, 0.0]
        // Branch B: [-5.0+1.0, 4.0+2.0] = [-4.0, 6.0] -> Relu -> [0.0, 6.0]
        // Join: [2.5, 6.0]
        let mut session = compiled.new_session();
        let y1 = compiled
            .run_with_session(&mut session, x.clone())
            .unwrap()
            .clone();
        assert_eq!(y1.shape(), &[1, 2]);
        assert_eq!(y1.data(), &[2.5, 6.0]);

        // Second run reuses buffers and matches exact budget + input buffer (16 B).
        let y2 = compiled.run_with_session(&mut session, x).unwrap();
        assert_eq!(y2.data(), &[2.5, 6.0]);
        assert_eq!(session.allocated_bytes(), budget.intermediates_bytes + 16);
    }

    #[test]
    fn rejects_cycle_in_graph() {
        let model = OnnxModel {
            ir_version: 8,
            producer_name: String::from("test"),
            graph: OnnxGraph {
                name: String::from("cyclic"),
                nodes: vec![
                    OnnxNode {
                        name: String::from("n1"),
                        op_type: String::from("Add"),
                        inputs: vec![String::from("x"), String::from("b")],
                        outputs: vec![String::from("a")],
                        attributes: vec![],
                    },
                    OnnxNode {
                        name: String::from("n2"),
                        op_type: String::from("Relu"),
                        inputs: vec![String::from("a")],
                        outputs: vec![String::from("b")],
                        attributes: vec![],
                    },
                ],
                initializers: vec![],
                inputs: vec![OnnxValueInfo {
                    name: String::from("x"),
                    dims: vec![Some(1), Some(2)],
                }],
                outputs: vec![OnnxValueInfo {
                    name: String::from("b"),
                    dims: vec![Some(1), Some(2)],
                }],
            },
        };
        let err = CompiledModel::from_onnx_model(model).unwrap_err();
        assert!(matches!(err, EngineError::InvalidGraph(_)));
    }

    #[test]
    fn rejects_missing_input_in_graph() {
        let model = OnnxModel {
            ir_version: 8,
            producer_name: String::from("test"),
            graph: OnnxGraph {
                name: String::from("missing"),
                nodes: vec![OnnxNode {
                    name: String::from("n1"),
                    op_type: String::from("Relu"),
                    inputs: vec![String::from("does_not_exist")],
                    outputs: vec![String::from("y")],
                    attributes: vec![],
                }],
                initializers: vec![],
                inputs: vec![OnnxValueInfo {
                    name: String::from("x"),
                    dims: vec![Some(1), Some(2)],
                }],
                outputs: vec![OnnxValueInfo {
                    name: String::from("y"),
                    dims: vec![Some(1), Some(2)],
                }],
            },
        };
        let err = CompiledModel::from_onnx_model(model).unwrap_err();
        assert!(matches!(err, EngineError::InvalidGraph(_)));
    }
}
