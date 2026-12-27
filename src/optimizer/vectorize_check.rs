use std::collections::{BTreeMap, BTreeSet};

use num_bigint::BigInt;

use crate::{
    BlockId, CandidateBudgetCharge, FunctionId, InstructionId, KirAlignmentClass, KirCostEstimate,
    KirCostKey, KirCostSemantics, KirInstruction, KirInstructionKind, KirLaneType,
    KirProfileOperation, KirTargetIdentity, KirTerminator, KirValueType, LoopId, MemoryRegionId,
    MirBinaryOp, MirPrimitiveTypeName, MirType, TransactionCheckError, ValueId, VectorEpilogue,
    VectorMemoryAccessKind, VectorizationPlan, compute_kir_dominators, kir_function_units,
    validate_kir_module, validate_vectorization_plan,
};

use super::KirVerifiedProgramState;

#[derive(Debug, Clone)]
struct CheckedVectorOperation {
    scalar: InstructionId,
    operation: KirProfileOperation,
    lane_type: KirLaneType,
    semantics: KirCostSemantics,
}

#[derive(Debug, Clone)]
struct CheckedVectorAccess {
    instruction: InstructionId,
    kind: CheckedMemoryAccessKind,
    region: MemoryRegionId,
    base: ValueId,
    element_bytes: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CheckedMemoryAccessKind {
    Read,
    Write,
}

#[derive(Debug, Clone)]
struct CheckedVersionPredicate {
    address_bits: u8,
    conjuncts: Vec<CheckedVersionConjunct>,
}

#[derive(Debug, Clone)]
enum CheckedVersionConjunct {
    AddressIntervalsDisjoint {
        left: ValueId,
        left_element_bytes: u32,
        right: ValueId,
        right_element_bytes: u32,
    },
}

#[derive(Debug, Clone)]
struct CheckedVectorReduction {
    header_value: ValueId,
    body_value: ValueId,
    instruction: InstructionId,
    binary_op: MirBinaryOp,
}

#[derive(Debug, Clone)]
struct CheckedVectorDiamond {
    then_block: BlockId,
    else_block: BlockId,
    merge_block: BlockId,
    condition_instruction: InstructionId,
    selected_param_index: usize,
}

#[derive(Debug, Clone)]
struct CheckedVectorSource {
    function: FunctionId,
    preheader: BlockId,
    header: BlockId,
    body: BlockId,
    exit: BlockId,
    scalar_blocks: Vec<BlockId>,
    diamond: Option<CheckedVectorDiamond>,
    reduction: Option<CheckedVectorReduction>,
    induction: ValueId,
    bound: ValueId,
    vf: u16,
    uf: u8,
    minimum_trip: u32,
    operations: Vec<CheckedVectorOperation>,
    accesses: Vec<CheckedVectorAccess>,
    version_predicate: Option<CheckedVersionPredicate>,
    predicted_cost: KirCostEstimate,
    affine: Option<CheckedWasmAffine>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CheckedWasmAddress {
    Contiguous(Option<ValueId>),
    Broadcast(ValueId),
}

#[derive(Debug, Clone)]
struct CheckedWasmAffine {
    addresses: BTreeMap<InstructionId, CheckedWasmAddress>,
    setup: BTreeSet<InstructionId>,
    ranges: BTreeSet<crate::WasmSliceRangeRequirement>,
    no_wrap_accesses: BTreeSet<InstructionId>,
    shared_broadcasts: BTreeSet<InstructionId>,
    dead_pure_instructions: BTreeSet<InstructionId>,
}

/// Source and emitted values used to independently bind every vector operand
/// back to the scalar loop it replaces.
struct VectorOperandBindings<'a> {
    original: &'a crate::KirFunction,
    candidate: &'a CheckedVectorSource,
    original_header: &'a crate::KirBlock,
    original_body: &'a crate::KirBlock,
    vector_header: &'a crate::KirBlock,
    vector_body: &'a crate::KirBlock,
    chunk_starts: &'a [ValueId],
    body_induction_index: usize,
    vector_region: crate::VectorRegionId,
    source_instructions: BTreeMap<InstructionId, &'a KirInstruction>,
    source_instruction_blocks: BTreeMap<InstructionId, BlockId>,
    source_definitions: BTreeMap<ValueId, &'a KirInstruction>,
    source_parameters: BTreeMap<ValueId, (BlockId, usize)>,
    emitted_instructions: BTreeMap<InstructionId, &'a KirInstruction>,
    emitted_definitions: BTreeMap<ValueId, &'a KirInstruction>,
    vector_results: BTreeMap<(ValueId, u8), ValueId>,
}

impl VectorOperandBindings<'_> {
    // The scalar body may contain copies and a single diamond. Branch
    // parameters forward their incoming value. A non-selected merge parameter
    // must agree with the actual operand on both incoming edges.
    fn forwarded_sources(&self, source: ValueId) -> Option<(ValueId, Option<ValueId>)> {
        if let Some(instruction) = self.source_definitions.get(&source)
            && let KirInstructionKind::Copy { value } = instruction.kind
            && self
                .source_instruction_blocks
                .get(&instruction.id)
                .is_some_and(|id| self.candidate.scalar_blocks.contains(id))
        {
            return Some((value, None));
        }
        let diamond = self.candidate.diamond.as_ref()?;
        let &(block, index) = self.source_parameters.get(&source)?;
        if block == diamond.then_block || block == diamond.else_block {
            let KirTerminator::Branch {
                then_edge,
                else_edge,
                ..
            } = &self.original_body.terminator
            else {
                return None;
            };
            let edge = [then_edge, else_edge]
                .into_iter()
                .find(|edge| edge.target == block)?;
            return Some((*edge.args.get(index)?, None));
        }
        if block != diamond.merge_block || index == diamond.selected_param_index {
            return None;
        }
        let incoming = |block| {
            let KirTerminator::Jump { edge } = &source_block(self.original, block)?.terminator
            else {
                return None;
            };
            edge.args.get(index).copied()
        };
        Some((
            incoming(diamond.then_block)?,
            Some(incoming(diamond.else_block)?),
        ))
    }

    fn expected_scalar_parameter(&self, source: ValueId, unroll_index: u8) -> Option<ValueId> {
        let chunk_start = *self.chunk_starts.get(usize::from(unroll_index))?;
        if let Some(index) = self
            .original_header
            .params
            .iter()
            .position(|param| param.value == source)
        {
            return Some(if source == self.candidate.induction {
                chunk_start
            } else {
                self.vector_header.params.get(index)?.value
            });
        }
        let index = self
            .original_body
            .params
            .iter()
            .position(|param| param.value == source)?;
        if index == self.body_induction_index {
            return Some(chunk_start);
        }
        if let Some(param) = self.vector_body.params.get(index) {
            return Some(param.value);
        }
        // Interleaved bodies omit their redundant body parameters. The
        // independently verified header-to-body edge supplies their source.
        let KirTerminator::Branch { then_edge, .. } = &self.original_header.terminator else {
            return None;
        };
        let source_header_value = *then_edge.args.get(index)?;
        let header_index = self
            .original_header
            .params
            .iter()
            .position(|param| param.value == source_header_value)?;
        Some(self.vector_header.params.get(header_index)?.value)
    }

    fn scalar_source_matches(&self, source: ValueId, actual: ValueId, chunk: u8) -> bool {
        if let Some(expected) = self.expected_scalar_parameter(source, chunk) {
            return actual == expected;
        }
        // Unchanged values from outside the loop keep their original SSA id.
        // Cloned constants instead have to agree in both type and literal.
        if source == actual {
            return true;
        }
        let (Some(before), Some(after)) = (
            self.source_definitions.get(&source),
            self.emitted_definitions.get(&actual),
        ) else {
            return false;
        };
        matches!(
            before.kind,
            KirInstructionKind::ConstInt { .. }
                | KirInstructionKind::ConstFloat { .. }
                | KirInstructionKind::ConstBool { .. }
        ) && before.kind == after.kind
            && matches!((before.results.as_slice(), after.results.as_slice()),
                ([left], [right]) if left.type_node == right.type_node)
    }

    fn operand_matches(
        &self,
        source: ValueId,
        actual: ValueId,
        chunk: u8,
        lane: KirLaneType,
    ) -> bool {
        // Follow only scalar forwarding. Mapped operations already identify
        // their exact vector result per chunk, regardless of instruction order.
        // At most two incoming paths can reach this operand in a single diamond.
        let mut pending = None;
        let mut source = source;
        let max_steps = self
            .source_definitions
            .len()
            .saturating_add(self.source_parameters.len())
            .saturating_add(1)
            .saturating_mul(2);
        for _ in 0..max_steps {
            if let Some(&expected) = self.vector_results.get(&(source, chunk)) {
                if expected != actual {
                    return false;
                }
            } else if let Some((first, second)) = self.forwarded_sources(source) {
                if let Some(second) = second
                    && pending.replace(second).is_some()
                {
                    return false;
                }
                source = first;
                continue;
            } else {
                let Some(splat) = self.emitted_definitions.get(&actual) else {
                    return false;
                };
                let KirInstructionKind::VectorSplat { scalar, region } = splat.kind else {
                    return false;
                };
                if region != self.vector_region
                    || !matches!(splat.results.as_slice(), [result] if result.value == actual
                        && result.type_node == (KirValueType::FixedVector { lane, lanes: self.candidate.vf }))
                    || !self.scalar_source_matches(source, scalar, chunk)
                {
                    return false;
                }
            }
            let Some(next) = pending.take() else {
                return true;
            };
            source = next;
        }
        false
    }
}

#[allow(clippy::too_many_arguments)]
fn check_vector_operand_bindings(
    original: &crate::KirFunction,
    transformed: &crate::KirFunction,
    candidate: &CheckedVectorSource,
    original_header: &crate::KirBlock,
    original_body: &crate::KirBlock,
    vector_header: &crate::KirBlock,
    vector_body: &crate::KirBlock,
    chunk_starts: &[ValueId],
    body_induction_index: usize,
    limit_bound: ValueId,
    vector_region: crate::VectorRegionId,
    persistent_add: bool,
    plan: &VectorizationPlan,
) -> Result<(), TransactionCheckError> {
    let malformed = |message: &str| TransactionCheckError::compiler(message);
    if !plan.broadcast_groups.is_empty() {
        return Err(malformed(
            "non-affine vectorization has broadcast memory groups",
        ));
    }
    let mut source_instructions = BTreeMap::new();
    let mut source_instruction_blocks = BTreeMap::new();
    let mut source_definitions = BTreeMap::new();
    let mut source_parameters = BTreeMap::new();
    for block in &original.blocks {
        for (index, param) in block.params.iter().enumerate() {
            if source_parameters
                .insert(param.value, (block.id, index))
                .is_some()
            {
                return Err(malformed("vector source has duplicate block parameters"));
            }
        }
        for instruction in &block.instructions {
            if source_instructions
                .insert(instruction.id, instruction)
                .is_some()
            {
                return Err(malformed(
                    "vector source has duplicate instruction identities",
                ));
            }
            source_instruction_blocks.insert(instruction.id, block.id);
            for result in &instruction.results {
                if source_definitions
                    .insert(result.value, instruction)
                    .is_some()
                {
                    return Err(malformed("vector source has duplicate SSA definitions"));
                }
            }
        }
    }
    let mut emitted_instructions = BTreeMap::new();
    let mut emitted_definitions = BTreeMap::new();
    for block in &transformed.blocks {
        for instruction in &block.instructions {
            if emitted_instructions
                .insert(instruction.id, instruction)
                .is_some()
            {
                return Err(malformed(
                    "vector trial has duplicate instruction identities",
                ));
            }
            for result in &instruction.results {
                if emitted_definitions
                    .insert(result.value, instruction)
                    .is_some()
                {
                    return Err(malformed("vector trial has duplicate SSA definitions"));
                }
            }
        }
    }

    // Bind the scalar result of every ordinary mapped operation and load to
    // exactly one vector value in the same unrolled chunk. Reduction state
    // and the diamond's synthetic select have separate source relations.
    let mut vector_results = BTreeMap::new();
    for mapping in &plan.operations {
        if matches!(
            mapping.operation,
            KirProfileOperation::Select
                | KirProfileOperation::ReduceAdd
                | KirProfileOperation::ReduceMultiply
        ) {
            continue;
        }
        let scalar = source_instructions
            .get(&mapping.scalar)
            .ok_or_else(|| malformed("vector source operation disappeared"))?;
        let emitted = emitted_instructions
            .get(&mapping.vector)
            .ok_or_else(|| malformed("mapped vector operation disappeared"))?;
        let [source_result] = scalar.results.as_slice() else {
            return Err(malformed(
                "mapped scalar operation has an unexpected result count",
            ));
        };
        let [emitted_result] = emitted.results.as_slice() else {
            return Err(malformed(
                "mapped vector operation has an unexpected result count",
            ));
        };
        if vector_results
            .insert(
                (source_result.value, mapping.unroll_index),
                emitted_result.value,
            )
            .is_some()
        {
            return Err(malformed("vector source result has duplicate UF mappings"));
        }
    }
    let mut memory_targets = BTreeSet::new();
    for group in &plan.memory_groups {
        if group.unroll_index >= candidate.uf || !memory_targets.insert(group.vector_instruction) {
            return Err(malformed(
                "vector memory instruction is duplicated or outside its UF",
            ));
        }
        if plan
            .operations
            .iter()
            .any(|mapping| mapping.vector == group.vector_instruction)
        {
            return Err(malformed("vector memory and operation mappings overlap"));
        }
        let [scalar_id] = group.scalar_instructions.as_slice() else {
            return Err(malformed("vector memory group is not singular"));
        };
        let scalar = source_instructions
            .get(scalar_id)
            .ok_or_else(|| malformed("vector memory source disappeared"))?;
        if matches!(scalar.kind, KirInstructionKind::Load { .. }) {
            let emitted = emitted_instructions
                .get(&group.vector_instruction)
                .ok_or_else(|| malformed("mapped vector load disappeared"))?;
            let [source_result] = scalar.results.as_slice() else {
                return Err(malformed(
                    "mapped scalar load has an unexpected result count",
                ));
            };
            let [emitted_result] = emitted.results.as_slice() else {
                return Err(malformed(
                    "mapped vector load has an unexpected result count",
                ));
            };
            if vector_results
                .insert(
                    (source_result.value, group.unroll_index),
                    emitted_result.value,
                )
                .is_some()
            {
                return Err(malformed("vector load source has duplicate UF mappings"));
            }
        }
    }
    if let Some(diamond) = &candidate.diamond {
        let selected = source_block(original, diamond.merge_block)
            .and_then(|block| block.params.get(diamond.selected_param_index))
            .ok_or_else(|| malformed("vector diamond selected source disappeared"))?;
        for mapping in plan
            .operations
            .iter()
            .filter(|mapping| mapping.operation == KirProfileOperation::Select)
        {
            let emitted = emitted_instructions
                .get(&mapping.vector)
                .ok_or_else(|| malformed("mapped vector select disappeared"))?;
            let [result] = emitted.results.as_slice() else {
                return Err(malformed(
                    "mapped vector select has an unexpected result count",
                ));
            };
            if vector_results
                .insert((selected.value, mapping.unroll_index), result.value)
                .is_some()
            {
                return Err(malformed(
                    "selected scalar result has duplicate vector mappings",
                ));
            }
        }
    }
    let bindings = VectorOperandBindings {
        original,
        candidate,
        original_header,
        original_body,
        vector_header,
        vector_body,
        chunk_starts,
        body_induction_index,
        vector_region,
        source_instructions,
        source_instruction_blocks,
        source_definitions,
        source_parameters,
        emitted_instructions,
        emitted_definitions,
        vector_results,
    };
    let operand_matches = |source, actual, unroll_index, lane| {
        bindings.operand_matches(source, actual, unroll_index, lane)
    };
    for mapping in &plan.operations {
        let source = bindings
            .source_instructions
            .get(&mapping.scalar)
            .ok_or_else(|| malformed("vector source operation disappeared"))?;
        let emitted = bindings
            .emitted_instructions
            .get(&mapping.vector)
            .ok_or_else(|| malformed("mapped vector operation disappeared"))?;
        if mapping.operation == KirProfileOperation::Select {
            let diamond = candidate
                .diamond
                .as_ref()
                .ok_or_else(|| malformed("vector select has no scalar diamond source"))?;
            let KirInstructionKind::VectorSelect {
                mask,
                when_true,
                when_false,
                ..
            } = emitted.kind
            else {
                return Err(malformed(
                    "mapped vector select has the wrong instruction kind",
                ));
            };
            let condition = bindings
                .source_instructions
                .get(&diamond.condition_instruction)
                .and_then(|instruction| instruction.results.first())
                .map(|result| result.value)
                .ok_or_else(|| malformed("vector diamond comparison result disappeared"))?;
            let then_block = source_block(original, diamond.then_block)
                .ok_or_else(|| malformed("vector diamond then arm disappeared"))?;
            let else_block = source_block(original, diamond.else_block)
                .ok_or_else(|| malformed("vector diamond else arm disappeared"))?;
            let KirTerminator::Jump { edge: then_edge } = &then_block.terminator else {
                return Err(malformed("vector diamond then arm no longer reconverges"));
            };
            let KirTerminator::Jump { edge: else_edge } = &else_block.terminator else {
                return Err(malformed("vector diamond else arm no longer reconverges"));
            };
            let Some(then_source) = then_edge.args.get(diamond.selected_param_index).copied()
            else {
                return Err(malformed("vector diamond then value disappeared"));
            };
            let Some(else_source) = else_edge.args.get(diamond.selected_param_index).copied()
            else {
                return Err(malformed("vector diamond else value disappeared"));
            };
            if bindings
                .vector_results
                .get(&(condition, mapping.unroll_index))
                != Some(&mask)
                || !operand_matches(
                    then_source,
                    when_true,
                    mapping.unroll_index,
                    mapping.lane_type,
                )
                || !operand_matches(
                    else_source,
                    when_false,
                    mapping.unroll_index,
                    mapping.lane_type,
                )
            {
                return Err(malformed(
                    "vector select operands do not match their source arms",
                ));
            }
            continue;
        }
        if matches!(
            mapping.operation,
            KirProfileOperation::ReduceAdd | KirProfileOperation::ReduceMultiply
        ) {
            let reduction = candidate
                .reduction
                .as_ref()
                .filter(|reduction| reduction.instruction == mapping.scalar)
                .ok_or_else(|| malformed("vector reduction source is missing"))?;
            let KirInstructionKind::Binary { left, right, .. } = source.kind else {
                return Err(malformed(
                    "vector reduction scalar recurrence changed shape",
                ));
            };
            let lane_source = if left == reduction.body_value {
                right
            } else if right == reduction.body_value {
                left
            } else {
                return Err(malformed("vector reduction scalar seed is missing"));
            };
            if persistent_add {
                let KirInstructionKind::VectorBinary { right, .. } = emitted.kind else {
                    return Err(malformed(
                        "persistent vector reduction update changed shape",
                    ));
                };
                if !operand_matches(lane_source, right, mapping.unroll_index, mapping.lane_type) {
                    return Err(malformed("persistent reduction lane source is false"));
                }
            } else {
                let KirInstructionKind::VectorReduce { vector, .. } = emitted.kind else {
                    return Err(malformed("vector reduction changed instruction kind"));
                };
                if !operand_matches(lane_source, vector, mapping.unroll_index, mapping.lane_type) {
                    return Err(malformed("vector reduction lane source is false"));
                }
            }
            continue;
        }
        let bound = |source, actual| {
            operand_matches(source, actual, mapping.unroll_index, mapping.lane_type)
        };
        let matches = match (&source.kind, &emitted.kind) {
            (
                KirInstructionKind::Binary { left, right, .. },
                KirInstructionKind::VectorBinary {
                    left: x, right: y, ..
                },
            )
            | (
                KirInstructionKind::Compare { left, right, .. },
                KirInstructionKind::VectorCompare {
                    left: x, right: y, ..
                },
            ) => bound(*left, *x) && bound(*right, *y),
            (
                KirInstructionKind::Unary { operand, .. },
                KirInstructionKind::VectorUnary {
                    operand: actual, ..
                },
            )
            | (
                KirInstructionKind::Cast { value: operand, .. },
                KirInstructionKind::VectorCast { value: actual, .. },
            ) => bound(*operand, *actual),
            _ => return Err(malformed("vector operand source shape is unsupported")),
        };
        if !matches {
            return Err(malformed("vector operand does not match its scalar source"));
        }
    }
    for group in &plan.memory_groups {
        let [scalar_id] = group.scalar_instructions.as_slice() else {
            return Err(malformed("vector memory group is not singular"));
        };
        let source = bindings
            .source_instructions
            .get(scalar_id)
            .ok_or_else(|| malformed("vector memory source disappeared"))?;
        let expected = candidate
            .accesses
            .iter()
            .find(|access| access.instruction == *scalar_id)
            .ok_or_else(|| malformed("vector memory access source is missing"))?;
        let emitted = bindings
            .emitted_instructions
            .get(&group.vector_instruction)
            .ok_or_else(|| malformed("mapped vector memory instruction disappeared"))?;
        let access = match &emitted.kind {
            KirInstructionKind::VectorLoad { access, .. }
            | KirInstructionKind::VectorStore { access, .. } => access,
            _ => {
                return Err(malformed(
                    "vector memory group has a non-memory instruction",
                ));
            }
        };
        let Some((lane, bytes)) = memory_lane_and_bytes(source) else {
            return Err(malformed("vector scalar memory type is unsupported"));
        };
        if access.slice != expected.base
            || chunk_starts.get(usize::from(group.unroll_index)).copied() != Some(access.start)
            || access.end != limit_bound
            || access.lane != lane
            || access.lanes != candidate.vf
            || access.byte_footprint != bytes.saturating_mul(u32::from(candidate.vf))
        {
            return Err(malformed(
                "vector memory footprint or source address is false",
            ));
        }
        match (&source.kind, &emitted.kind) {
            (KirInstructionKind::Load { .. }, KirInstructionKind::VectorLoad { .. }) => {}
            (
                KirInstructionKind::Store { value, .. },
                KirInstructionKind::VectorStore {
                    value: vector_value,
                    ..
                },
            ) if operand_matches(*value, *vector_value, group.unroll_index, lane) => {}
            _ => {
                return Err(malformed(
                    "vector store payload or memory operation is false",
                ));
            }
        }
    }
    Ok(())
}

fn is_wasm_affine_plan(plan: &VectorizationPlan) -> bool {
    !plan.broadcast_groups.is_empty()
        || plan
            .predicates
            .iter()
            .any(|predicate| matches!(predicate, crate::VectorPredicate::WasmSliceRange { .. }))
}

fn checker_uses_persistent_modular_i32_add(
    profile: &crate::KirTargetProfile,
    vf: u16,
    uf: u8,
    operation: KirProfileOperation,
    lane: KirLaneType,
) -> bool {
    if vf != 4
        || uf != 1
        || operation != KirProfileOperation::ReduceAdd
        || !matches!(lane, KirLaneType::I32 | KirLaneType::U32)
    {
        return false;
    }

    match profile.target_identity() {
        KirTargetIdentity::WebAssemblySimd128 => {
            profile.consumer() == crate::KirConsumer::WebAssembly
                && profile.wasm_features() == Some(crate::KirWasmFeatures::Simd128)
        }
        KirTargetIdentity::Native { triple } => {
            matches!(
                profile.consumer(),
                crate::KirConsumer::NativeLibrary | crate::KirConsumer::NativeExecutable
            ) && (triple.starts_with("aarch64-") || triple.starts_with("arm64-"))
        }
        _ => false,
    }
}

pub fn check_vectorization_trial_independently(
    pre_state: &KirVerifiedProgramState,
    trial: &KirVerifiedProgramState,
    plan: &VectorizationPlan,
    charge: &CandidateBudgetCharge,
) -> Result<(), TransactionCheckError> {
    let compiler = |message: &str| Err(TransactionCheckError::compiler(message));
    validate_vectorization_plan(plan, &pre_state.module().profile)
        .map_err(TransactionCheckError::compiler)?;
    if plan.pre_state.kir_digest != pre_state.kir_digest()
        || plan.pre_state.profile_digest != pre_state.module().profile.digest_hex()
        || plan.pre_state.evidence_generation != pre_state.evidence_generation()
        || trial.evidence_generation() != pre_state.evidence_generation()
        || trial.contract_facts() != pre_state.contract_facts()
        || trial.eliminated_guards() != pre_state.eliminated_guards()
        || trial.optimization_entry_module_units() != pre_state.optimization_entry_module_units()
        || trial.proofs().generation() != pre_state.proofs().generation()
        || trial
            .proofs()
            .proofs()
            .get(..pre_state.proofs().proofs().len())
            != Some(pre_state.proofs().proofs())
    {
        return compiler("vector trial pre-state or evidence identity is stale");
    }
    let before_module = pre_state.module();
    let after_module = trial.module();
    if before_module.config != after_module.config
        || before_module.profile != after_module.profile
        || before_module.entry != after_module.entry
        || before_module.structs != after_module.structs
        || before_module
            .functions
            .iter()
            .map(|function| function.id)
            .collect::<Vec<_>>()
            != after_module
                .functions
                .iter()
                .map(|function| function.id)
                .collect::<Vec<_>>()
    {
        return compiler("vector trial changed module configuration or identity");
    }
    let original = pre_state
        .module()
        .functions
        .iter()
        .find(|function| function.id == plan.pre_state.function)
        .ok_or_else(|| TransactionCheckError::compiler("vector original function is missing"))?;
    if plan.pre_state.frozen_kir_units != kir_function_units(original) {
        return compiler("vector frozen function size is false");
    }
    let candidate = reconstruct_vector_source_independently(pre_state, trial, plan)?;
    let shared_broadcast_count = candidate
        .affine
        .as_ref()
        .map_or(0, |affine| affine.shared_broadcasts.len());
    let persistent_add = candidate.reduction.as_ref().is_some_and(|reduction| {
        reduction.binary_op == MirBinaryOp::Add
            && candidate.operations.iter().any(|operation| {
                operation.scalar == reduction.instruction
                    && checker_uses_persistent_modular_i32_add(
                        &pre_state.module().profile,
                        candidate.vf,
                        candidate.uf,
                        operation.operation,
                        operation.lane_type,
                    )
                    && operation.semantics == KirCostSemantics::Modular
            })
    });
    if plan.cost != candidate.predicted_cost {
        return Err(TransactionCheckError::compiler(format!(
            "vector cost is not independently reproducible: plan {:?}, reconstructed {:?}",
            plan.cost, candidate.predicted_cost
        )));
    }
    if plan.operations.len()
        != candidate
            .operations
            .len()
            .saturating_mul(usize::from(candidate.uf))
    {
        return compiler("vector operations do not cover every unrolled source operation");
    }
    if plan.memory_groups.len() + plan.broadcast_groups.len()
        != candidate
            .accesses
            .len()
            .saturating_mul(usize::from(candidate.uf))
            .saturating_sub(
                shared_broadcast_count.saturating_mul(usize::from(candidate.uf).saturating_sub(1)),
            )
    {
        return compiler("vector memory groups do not close the unrolled source footprint");
    }
    let transformed = trial
        .module()
        .functions
        .iter()
        .find(|function| function.id == candidate.function)
        .ok_or_else(|| TransactionCheckError::compiler("vector trial function is missing"))?;
    if transformed.name != original.name
        || transformed.exported != original.exported
        || transformed.params != original.params
        || transformed.return_type != original.return_type
        || transformed.regions != original.regions
        || transformed.initial_memory != original.initial_memory
    {
        return compiler("vector trial changed target function ABI or memory metadata");
    }
    let expected_block_count = original
        .blocks
        .len()
        .saturating_add(2 + usize::from(persistent_add));
    if transformed.blocks.len() != expected_block_count
        || original
            .blocks
            .iter()
            .zip(&transformed.blocks)
            .any(|(before, after)| before.id != candidate.preheader && before != after)
    {
        return compiler("vector trial changed an unrelated scalar block");
    }
    for source in pre_state
        .module()
        .functions
        .iter()
        .filter(|function| function.id != candidate.function)
    {
        if trial
            .module()
            .functions
            .iter()
            .find(|function| function.id == source.id)
            != Some(source)
        {
            return compiler("vector trial changed a different function");
        }
    }
    for block_id in std::iter::once(candidate.header)
        .chain(candidate.scalar_blocks.iter().copied())
        .chain(std::iter::once(candidate.exit))
    {
        let before = original.blocks.iter().find(|block| block.id == block_id);
        let after = transformed.blocks.iter().find(|block| block.id == block_id);
        if before.is_none() || before != after {
            return compiler("vector scalar fallback identity is not preserved");
        }
    }
    let preheader_before = original
        .blocks
        .iter()
        .find(|block| block.id == candidate.preheader)
        .expect("candidate preheader exists");
    let preheader_after = transformed
        .blocks
        .iter()
        .find(|block| block.id == candidate.preheader)
        .ok_or_else(|| TransactionCheckError::compiler("vector preheader disappeared"))?;
    if preheader_after.id != preheader_before.id
        || preheader_after.label != preheader_before.label
        || preheader_after.params != preheader_before.params
        || preheader_after.memory_params != preheader_before.memory_params
    {
        return compiler("vector trial changed preheader parameters or identity");
    }
    if preheader_after
        .instructions
        .get(..preheader_before.instructions.len())
        != Some(preheader_before.instructions.as_slice())
        || !(preheader_before.instructions.len() + 3 + 2 * usize::from(persistent_add)
            ..=preheader_before.instructions.len()
                + 6
                + 2 * usize::from(persistent_add)
                + candidate.affine.as_ref().map_or(0, |affine| {
                    let endpoints = affine
                        .addresses
                        .values()
                        .filter_map(|address| match address {
                            CheckedWasmAddress::Contiguous(Some(value)) => Some(*value),
                            _ => None,
                        })
                        .collect::<BTreeSet<_>>()
                        .len();
                    8 + endpoints.saturating_sub(2)
                        + 2 * usize::from(affine.ranges.iter().any(|r| {
                            matches!(r.count, crate::WasmRangeCount::ScaledInvariant { .. })
                        }))
                }))
            .contains(&preheader_after.instructions.len())
    {
        return compiler("vector preheader predicate is not a closed append-only rewrite");
    }
    let KirTerminator::Jump {
        edge: original_entry,
    } = &preheader_before.terminator
    else {
        return compiler("vector original preheader is not a jump");
    };
    let KirTerminator::Branch {
        condition: entry_condition,
        then_edge: vector_entry,
        else_edge: scalar_entry,
    } = &preheader_after.terminator
    else {
        return compiler("vector preheader does not version the scalar loop");
    };
    if scalar_entry != original_entry {
        return compiler("vector short-trip fallback is not the original scalar edge");
    }
    let vector_header = transformed
        .blocks
        .iter()
        .find(|block| block.id == vector_entry.target && block.label == "loop_simd_header")
        .ok_or_else(|| TransactionCheckError::compiler("vector header block is missing"))?;
    let KirTerminator::Branch {
        condition: vector_condition,
        then_edge: vector_body_edge,
        else_edge: epilogue_edge,
    } = &vector_header.terminator
    else {
        return compiler("vector header does not branch to body and epilogue");
    };
    if vector_entry.args.get(..original_entry.args.len()) != Some(original_entry.args.as_slice())
        || vector_entry.args.len() != original_entry.args.len() + usize::from(persistent_add)
        || vector_entry.memory_args != original_entry.memory_args
    {
        return compiler("vector entry does not preserve the original loop state");
    }
    if vector_header.params.len() != vector_entry.args.len() {
        return compiler("vector header parameter count does not match the entry");
    }
    if !persistent_add
        && (epilogue_edge.target != candidate.header
            || !epilogue_edge
                .args
                .iter()
                .copied()
                .eq(vector_header.params.iter().map(|p| p.value))
            || !epilogue_edge
                .memory_args
                .iter()
                .copied()
                .eq(vector_header.memory_params.iter().map(|p| p.version)))
    {
        return compiler("vector epilogue does not restore the original scalar loop state");
    }
    let original_header = original
        .blocks
        .iter()
        .find(|block| block.id == candidate.header)
        .expect("reproduced vector header");
    // The fast loop skips source-header instructions until its scalar tail.
    // Even a pure integer divide can trap before the scalar loop's first
    // store, so effect metadata alone does not prove this reorder safe.
    if original_header.instructions.iter().any(|instruction| {
        instruction.memory.is_some()
            || instruction.effect.is_some()
            || !matches!(
                instruction.kind,
                KirInstructionKind::ConstInt { .. }
                    | KirInstructionKind::ConstFloat { .. }
                    | KirInstructionKind::ConstBool { .. }
                    | KirInstructionKind::Copy { .. }
                    | KirInstructionKind::Compare { .. }
                    | KirInstructionKind::SliceData { .. }
                    | KirInstructionKind::SliceLen { .. }
                    | KirInstructionKind::Binary {
                        op: MirBinaryOp::Add | MirBinaryOp::Sub | MirBinaryOp::Mul,
                        semantics: crate::KirArithmeticSemantics::Modular,
                        ..
                    }
            )
    }) {
        return compiler("vector source header may trap before vector stores");
    }
    let induction_index = original_header
        .params
        .iter()
        .position(|param| param.value == candidate.induction)
        .ok_or_else(|| TransactionCheckError::compiler("vector header induction is missing"))?;
    let vector_induction = vector_header
        .params
        .get(induction_index)
        .map(|param| param.value)
        .ok_or_else(|| {
            TransactionCheckError::compiler("vector header induction parameter is missing")
        })?;
    let [vector_condition_instruction] = vector_header.instructions.as_slice() else {
        return compiler("vector header condition is not an exact single comparison");
    };
    let vector_limit = vector_condition_instruction
        .results
        .iter()
        .any(|result| result.value == *vector_condition)
        .then(|| match vector_condition_instruction.kind {
            KirInstructionKind::Compare {
                op: crate::MirCompareOp::Le,
                left,
                right,
            } if left == vector_induction => Some(right),
            _ => None,
        })
        .flatten()
        .ok_or_else(|| {
            TransactionCheckError::compiler("vector header limit comparison is false")
        })?;
    let chunk_width = u32::from(candidate.vf).saturating_mul(u32::from(candidate.uf));
    let limit_instruction = preheader_after
        .instructions
        .iter()
        .find(|instruction| {
            instruction
                .results
                .iter()
                .any(|result| result.value == vector_limit)
        })
        .ok_or_else(|| TransactionCheckError::compiler("vector limit is not in the preheader"))?;
    let KirInstructionKind::Binary {
        op: MirBinaryOp::Sub,
        left: limit_bound,
        right: limit_stride,
        semantics: crate::KirArithmeticSemantics::Modular,
    } = limit_instruction.kind
    else {
        return compiler("vector limit is not bound minus VF*UF");
    };
    if !entry_bound_matches(
        original,
        original_header,
        preheader_before,
        preheader_after,
        original_entry,
        candidate.bound,
        limit_bound,
    ) || integer_constant(transformed, limit_stride) != Some(i128::from(chunk_width))
    {
        return compiler("vector limit is not bound minus VF*UF");
    }
    let vector_body = transformed
        .blocks
        .iter()
        .find(|block| block.id == vector_body_edge.target && block.label == "loop_simd_body")
        .ok_or_else(|| TransactionCheckError::compiler("vector body block is missing"))?;
    if !matches!(
        vector_body.terminator,
        KirTerminator::Jump { ref edge } if edge.target == vector_header.id
    ) {
        return compiler("vector body does not cover the next VF chunk");
    }
    let original_body = original
        .blocks
        .iter()
        .find(|block| block.id == candidate.body)
        .ok_or_else(|| TransactionCheckError::compiler("vector source body is missing"))?;
    let body_induction_index =
        original_header_body_induction_index(original, &candidate, original_body)
            .map_err(TransactionCheckError::compiler)?;
    let compact_interleaved_body =
        candidate.uf > 1 && candidate.diamond.is_none() && candidate.reduction.is_none();
    let (scalar_chunk_zero, header_induction) = if compact_interleaved_body {
        if !vector_body.params.is_empty() || !vector_body_edge.args.is_empty() {
            return compiler("compact vector body retained redundant block parameters");
        }
        (vector_induction, vector_induction)
    } else {
        let KirTerminator::Branch { then_edge, .. } = &original_header.terminator else {
            return compiler("vector source body edge is missing");
        };
        let renamed = original_header
            .params
            .iter()
            .zip(&vector_header.params)
            .map(|(old, new)| (old.value, new.value))
            .collect::<BTreeMap<_, _>>();
        if vector_body_edge.args.len() != then_edge.args.len() + usize::from(persistent_add)
            || vector_body_edge.args.len() != vector_body.params.len()
            || then_edge
                .args
                .iter()
                .zip(&vector_body_edge.args)
                .any(|(source, actual)| renamed.get(source) != Some(actual))
        {
            return compiler("vector body arguments do not preserve the source header mapping");
        }
        let scalar_chunk_zero = vector_body
            .params
            .get(body_induction_index)
            .map(|param| param.value)
            .ok_or_else(|| TransactionCheckError::compiler("vector body induction is missing"))?;
        let header_induction = vector_body_edge
            .args
            .get(body_induction_index)
            .copied()
            .ok_or_else(|| {
                TransactionCheckError::compiler("vector header induction edge is missing")
            })?;
        (scalar_chunk_zero, header_induction)
    };
    if header_induction != vector_induction {
        return compiler("vector body induction does not originate at the vector header");
    }
    let constant_value = |value| {
        vector_body.instructions.iter().find_map(|instruction| {
            instruction
                .results
                .iter()
                .any(|result| result.value == value)
                .then(|| match &instruction.kind {
                    KirInstructionKind::ConstInt { value } => value.parse::<u32>().ok(),
                    _ => None,
                })
                .flatten()
        })
    };
    let next_chunk_start = |start| {
        let starts = vector_body
            .instructions
            .iter()
            .filter_map(|instruction| {
                let result = instruction.results.first()?.value;
                let KirInstructionKind::Binary {
                    op: crate::MirBinaryOp::Add,
                    left,
                    right,
                    semantics: crate::KirArithmeticSemantics::Modular,
                } = instruction.kind
                else {
                    return None;
                };
                (left == start && constant_value(right) == Some(u32::from(candidate.vf)))
                    .then_some(result)
            })
            .collect::<Vec<_>>();
        let [start] = starts.as_slice() else {
            return Err(TransactionCheckError::compiler(
                "vector UF chunk stride is missing or ambiguous",
            ));
        };
        Ok(*start)
    };
    let mut chunk_starts = vec![scalar_chunk_zero];
    for _ in 1..candidate.uf {
        chunk_starts.push(next_chunk_start(
            *chunk_starts.last().expect("initial chunk"),
        )?);
    }
    let KirTerminator::Jump {
        edge: vector_backedge,
    } = &vector_body.terminator
    else {
        return compiler("vector body lost its backedge");
    };
    if vector_header.params.len() != original_header.params.len() + usize::from(persistent_add)
        || vector_backedge.args.len() != vector_header.params.len()
    {
        return compiler("vector backedge does not cover every header parameter");
    }
    let next_induction = vector_backedge
        .args
        .get(induction_index)
        .copied()
        .ok_or_else(|| TransactionCheckError::compiler("vector backedge induction is missing"))?;
    if next_chunk_start(*chunk_starts.last().expect("initial chunk"))? != next_induction {
        return compiler("vector backedge does not advance by VF*UF");
    }
    let reduction_index = candidate.reduction.as_ref().and_then(|reduction| {
        original_header
            .params
            .iter()
            .position(|param| param.value == reduction.header_value)
    });
    let body_origins = vector_body
        .params
        .iter()
        .zip(&vector_body_edge.args)
        .map(|(param, source)| (param.value, *source))
        .collect::<BTreeMap<_, _>>();
    for index in 0..original_header.params.len() {
        if index == induction_index || Some(index) == reduction_index {
            continue;
        }
        let arg = vector_backedge.args[index];
        if body_origins.get(&arg).copied().unwrap_or(arg) != vector_header.params[index].value {
            return compiler("vector backedge changes a forwarded scalar loop state");
        }
    }

    // The emitted vector body is a single SSA block. Propagate the actual
    // group indices in instruction order, independently of source identities.
    let mut varying = BTreeSet::from([vector_induction, scalar_chunk_zero, next_induction]);
    varying.extend(chunk_starts.iter().copied());
    if let Some(index) = reduction_index {
        let accumulator = vector_header.params[index].value;
        varying.insert(accumulator);
        varying.insert(vector_backedge.args[index]);
        varying.extend(
            body_origins
                .iter()
                .filter_map(|(param, source)| (*source == accumulator).then_some(*param)),
        );
    }
    for instruction in &vector_body.instructions {
        if let KirInstructionKind::VectorSplat { scalar, .. } = instruction.kind
            && varying.contains(&scalar)
        {
            return compiler("vector body splats an iteration-varying scalar");
        }
        if instruction.results.is_empty()
            || matches!(instruction.kind, KirInstructionKind::VectorLoad { .. })
        {
            continue;
        }
        let mut depends_on_iteration =
            matches!(instruction.kind, KirInstructionKind::VectorReduce { .. });
        super::analysis::visit_instruction_uses(instruction, &mut |v| {
            depends_on_iteration |= varying.contains(&v);
        });
        if depends_on_iteration {
            varying.extend(instruction.results.iter().map(|r| r.value));
        }
    }
    let old_region_count = original.vector_regions.len();
    if transformed.vector_regions.get(..old_region_count)
        != Some(original.vector_regions.as_slice())
    {
        return compiler("vector trial changed a pre-existing vector region");
    }
    let [region] = &transformed.vector_regions[old_region_count..] else {
        return compiler("vector trial must create exactly one owned vector region");
    };
    if original
        .vector_regions
        .iter()
        .any(|original| original.id == region.id)
    {
        return compiler("vector trial reused a pre-existing vector region identity");
    }
    let expected_region_blocks = if persistent_add {
        vec![
            candidate.preheader,
            vector_header.id,
            vector_body.id,
            epilogue_edge.target,
        ]
    } else {
        vec![vector_body.id]
    };
    if region.blocks != expected_region_blocks {
        return compiler("vector region ownership is not exact");
    }

    let mut vectors = BTreeSet::new();
    let mut operation_identities = BTreeSet::new();
    for mapping in &plan.operations {
        let expected = candidate
            .operations
            .iter()
            .find(|expected| {
                expected.scalar == mapping.scalar && expected.operation == mapping.operation
            })
            .ok_or_else(|| {
                TransactionCheckError::compiler("vector operation source identity is false")
            })?;
        if mapping.scalar != expected.scalar
            || mapping.operation != expected.operation
            || mapping.lane_type != expected.lane_type
            || mapping.semantics != expected.semantics
            || mapping.unroll_index >= candidate.uf
            || !operation_identities.insert((
                mapping.scalar,
                mapping.operation,
                mapping.unroll_index,
            ))
            || !vectors.insert(mapping.vector)
            || mapping.lanes.len() != usize::from(plan.vf)
            || mapping.lanes.iter().enumerate().any(|(index, lane)| {
                usize::from(lane.lane) != index
                    || lane.scalar_iteration
                        != u32::from(mapping.unroll_index)
                            .saturating_mul(u32::from(plan.vf))
                            .saturating_add(u32::try_from(index).unwrap_or(u32::MAX))
            })
        {
            return compiler("vector lane or operation mapping is false");
        }
        let instruction = vector_body
            .instructions
            .iter()
            .find(|instruction| instruction.id == mapping.vector)
            .ok_or_else(|| TransactionCheckError::compiler("mapped vector operation is missing"))?;
        let scalar = original
            .blocks
            .iter()
            .flat_map(|block| &block.instructions)
            .find(|instruction| instruction.id == mapping.scalar)
            .ok_or_else(|| TransactionCheckError::compiler("mapped scalar operation is missing"))?;
        let operation_matches = matches!(
            (&scalar.kind, &instruction.kind, mapping.operation),
            (
                KirInstructionKind::Binary {
                    op: crate::MirBinaryOp::Add,
                    semantics: scalar_semantics,
                    ..
                },
                KirInstructionKind::VectorBinary {
                    op: crate::KirVectorBinaryOp::Add,
                    semantics: vector_semantics,
                    no_failure_proof: None,
                    ..
                },
                crate::KirProfileOperation::Add
            ) if scalar_semantics == vector_semantics
        ) || matches!(
            (&scalar.kind, &instruction.kind, mapping.operation),
            (
                KirInstructionKind::Binary {
                    op: crate::MirBinaryOp::Sub,
                    semantics: scalar_semantics,
                    ..
                },
                KirInstructionKind::VectorBinary {
                    op: crate::KirVectorBinaryOp::Subtract,
                    semantics: vector_semantics,
                    no_failure_proof: None,
                    ..
                },
                crate::KirProfileOperation::Subtract
            ) if scalar_semantics == vector_semantics
        ) || matches!(
            (&scalar.kind, &instruction.kind, mapping.operation),
            (
                KirInstructionKind::Binary {
                    op: crate::MirBinaryOp::Mul,
                    semantics: scalar_semantics,
                    ..
                },
                KirInstructionKind::VectorBinary {
                    op: crate::KirVectorBinaryOp::Multiply,
                    semantics: vector_semantics,
                    no_failure_proof: None,
                    ..
                },
                crate::KirProfileOperation::Multiply
            ) if scalar_semantics == vector_semantics
        ) || matches!(
            (&scalar.kind, &instruction.kind, mapping.operation),
            (
                KirInstructionKind::Binary {
                    op: crate::MirBinaryOp::Div,
                    semantics: crate::KirArithmeticSemantics::StrictFloat,
                    ..
                },
                KirInstructionKind::VectorBinary {
                    op: crate::KirVectorBinaryOp::Divide,
                    semantics: crate::KirArithmeticSemantics::StrictFloat,
                    no_failure_proof: None,
                    ..
                },
                crate::KirProfileOperation::Divide
            )
        ) || matches!(
            (&scalar.kind, &instruction.kind, mapping.operation),
            (
                KirInstructionKind::Unary {
                    op: crate::MirUnaryOp::Neg,
                    semantics: scalar_semantics,
                    ..
                },
                KirInstructionKind::VectorUnary {
                    op: crate::KirVectorUnaryOp::Negate,
                    semantics: vector_semantics,
                    no_failure_proof: None,
                    ..
                },
                crate::KirProfileOperation::Negate
            ) if scalar_semantics == vector_semantics
        ) || matches!(
            (&scalar.kind, &instruction.kind, mapping.operation),
            (
                KirInstructionKind::Cast {
                    op: crate::MirCastOp::I32ToF64,
                    ..
                },
                KirInstructionKind::VectorCast {
                    op: crate::KirVectorCastOp::I32ToF64,
                    ..
                },
                crate::KirProfileOperation::Cast
            ) | (
                KirInstructionKind::Cast {
                    op: crate::MirCastOp::U32ToF64,
                    ..
                },
                KirInstructionKind::VectorCast {
                    op: crate::KirVectorCastOp::U32ToF64,
                    ..
                },
                crate::KirProfileOperation::Cast
            )
        ) || matches!(
            (&scalar.kind, &instruction.kind, mapping.operation),
            (
                KirInstructionKind::Compare { op: scalar_op, .. },
                KirInstructionKind::VectorCompare { op: vector_op, .. },
                crate::KirProfileOperation::Compare
            ) if scalar_op == vector_op
        ) || matches!(
            (&instruction.kind, mapping.operation),
            (
                KirInstructionKind::VectorSelect { .. },
                crate::KirProfileOperation::Select
            ) | (
                KirInstructionKind::VectorReduce {
                    op: crate::KirVectorReductionOp::ModularAdd,
                    ..
                },
                crate::KirProfileOperation::ReduceAdd
            ) | (
                KirInstructionKind::VectorReduce {
                    op: crate::KirVectorReductionOp::ModularMultiply,
                    ..
                },
                crate::KirProfileOperation::ReduceMultiply
            )
        );
        let operation_matches = operation_matches
            || (persistent_add
                && mapping.operation == KirProfileOperation::ReduceAdd
                && matches!(
                    instruction.kind,
                    KirInstructionKind::VectorBinary {
                        op: crate::KirVectorBinaryOp::Add,
                        semantics: crate::KirArithmeticSemantics::Modular,
                        no_failure_proof: None,
                        ..
                    }
                ));
        if !operation_matches {
            return compiler("mapped vector instruction has the wrong operation family");
        }
    }
    if persistent_add {
        check_persistent_modular_add(
            original,
            transformed,
            &candidate,
            preheader_after,
            original_entry,
            vector_entry,
            vector_header,
            vector_body,
            vector_body_edge,
            epilogue_edge,
            plan,
        )?;
    } else if let Some(reduction) = &candidate.reduction {
        let mapping = plan
            .operations
            .iter()
            .find(|mapping| mapping.scalar == reduction.instruction)
            .ok_or_else(|| {
                TransactionCheckError::compiler("vector reduction mapping is missing")
            })?;
        let reduce = vector_body
            .instructions
            .iter()
            .find(|instruction| instruction.id == mapping.vector)
            .ok_or_else(|| TransactionCheckError::compiler("vector reduction is missing"))?;
        let KirInstructionKind::VectorReduce {
            vector,
            semantics: crate::KirArithmeticSemantics::Modular,
            ..
        } = reduce.kind
        else {
            return compiler("vector reduction arithmetic semantics are false");
        };
        let reduced = reduce
            .results
            .first()
            .map(|result| result.value)
            .ok_or_else(|| TransactionCheckError::compiler("vector reduction result is missing"))?;
        let original_body = original
            .blocks
            .iter()
            .find(|block| block.id == candidate.body)
            .expect("reproduced vector body");
        let body_param_index = original_body
            .params
            .iter()
            .position(|param| param.value == reduction.body_value)
            .ok_or_else(|| {
                TransactionCheckError::compiler("vector reduction body recurrence is missing")
            })?;
        let accumulator = vector_body
            .params
            .get(body_param_index)
            .map(|param| param.value)
            .ok_or_else(|| {
                TransactionCheckError::compiler("vector reduction accumulator is missing")
            })?;
        let combine = vector_body
            .instructions
            .iter()
            .find(|instruction| {
                matches!(
                    instruction.kind,
                    KirInstructionKind::Binary {
                        op,
                        left,
                        right,
                        semantics: crate::KirArithmeticSemantics::Modular,
                    } if op == reduction.binary_op && left == accumulator && right == reduced
                )
            })
            .and_then(|instruction| instruction.results.first())
            .map(|result| result.value)
            .ok_or_else(|| {
                TransactionCheckError::compiler("vector reduction scalar combine is false")
            })?;
        let original_header = original
            .blocks
            .iter()
            .find(|block| block.id == candidate.header)
            .expect("reproduced vector header");
        let header_param_index = original_header
            .params
            .iter()
            .position(|param| param.value == reduction.header_value)
            .ok_or_else(|| {
                TransactionCheckError::compiler("vector reduction header recurrence is missing")
            })?;
        let KirTerminator::Jump { edge: backedge } = &vector_body.terminator else {
            return compiler("vector reduction body does not return to the vector header");
        };
        if backedge.args.get(header_param_index) != Some(&combine) {
            return compiler("vector reduction does not carry the combined value");
        }
        let vector_source_is_defined = vector_body.instructions.iter().any(|instruction| {
            instruction
                .results
                .iter()
                .any(|result| result.value == vector)
                && matches!(
                    instruction.kind,
                    KirInstructionKind::VectorLoad { .. }
                        | KirInstructionKind::VectorBinary { .. }
                        | KirInstructionKind::VectorCast { .. }
                        | KirInstructionKind::VectorSelect { .. }
                )
        });
        if !vector_source_is_defined {
            return compiler("vector reduction lane source is not a vectorized operation");
        }
    }
    if let Some(diamond) = &candidate.diamond {
        let compare_mapping = plan
            .operations
            .iter()
            .find(|mapping| mapping.operation == crate::KirProfileOperation::Compare)
            .ok_or_else(|| TransactionCheckError::compiler("vector diamond compare is missing"))?;
        let select_mapping = plan
            .operations
            .iter()
            .find(|mapping| mapping.operation == crate::KirProfileOperation::Select)
            .ok_or_else(|| TransactionCheckError::compiler("vector diamond select is missing"))?;
        let compare = vector_body
            .instructions
            .iter()
            .find(|instruction| instruction.id == compare_mapping.vector)
            .and_then(|instruction| instruction.results.first())
            .ok_or_else(|| {
                TransactionCheckError::compiler("vector diamond compare result is missing")
            })?;
        let select = vector_body
            .instructions
            .iter()
            .find(|instruction| instruction.id == select_mapping.vector)
            .ok_or_else(|| TransactionCheckError::compiler("vector diamond select is missing"))?;
        let KirInstructionKind::VectorSelect {
            mask,
            when_true,
            when_false,
            ..
        } = &select.kind
        else {
            return compiler("vector diamond mapped select has the wrong kind");
        };
        let then_block = original
            .blocks
            .iter()
            .find(|block| block.id == diamond.then_block)
            .expect("reproduced diamond then block");
        let else_block = original
            .blocks
            .iter()
            .find(|block| block.id == diamond.else_block)
            .expect("reproduced diamond else block");
        let KirTerminator::Jump { edge: then_edge } = &then_block.terminator else {
            return compiler("vector diamond then arm no longer reconverges");
        };
        let KirTerminator::Jump { edge: else_edge } = &else_block.terminator else {
            return compiler("vector diamond else arm no longer reconverges");
        };
        let then_scalar = then_edge.args[diamond.selected_param_index];
        let else_scalar = else_edge.args[diamond.selected_param_index];
        let defining_instruction = |value| {
            original
                .blocks
                .iter()
                .flat_map(|block| &block.instructions)
                .find(|instruction| {
                    instruction
                        .results
                        .iter()
                        .any(|result| result.value == value)
                })
                .map(|instruction| instruction.id)
        };
        let expected_arm = |scalar| {
            let root =
                independent_diamond_arm_root(original, &candidate.scalar_blocks, diamond, scalar);
            let vectorized_operation = defining_instruction(root).and_then(|instruction| {
                plan.operations
                    .iter()
                    .find(|mapping| mapping.scalar == instruction)
                    .and_then(|mapping| {
                        vector_body
                            .instructions
                            .iter()
                            .find(|instruction| instruction.id == mapping.vector)
                            .and_then(|instruction| instruction.results.first())
                            .map(|result| result.value)
                    })
                    .or_else(|| {
                        plan.memory_groups
                            .iter()
                            .find(|group| group.scalar_instructions.contains(&instruction))
                            .and_then(|group| {
                                vector_body
                                    .instructions
                                    .iter()
                                    .find(|instruction| instruction.id == group.vector_instruction)
                                    .and_then(|instruction| instruction.results.first())
                                    .map(|result| result.value)
                            })
                    })
            });
            vectorized_operation.or_else(|| {
                let scalar_source = independent_diamond_scalar_source(
                    original,
                    transformed,
                    original_header,
                    original_body,
                    vector_header,
                    vector_body,
                    root,
                )?;
                vector_body.instructions.iter().find_map(|instruction| {
                    let KirInstructionKind::VectorSplat { scalar, .. } = instruction.kind else {
                        return None;
                    };
                    let result = instruction.results.first()?;
                    (scalar == scalar_source
                        && result.type_node
                            == (KirValueType::FixedVector {
                                lane: select_mapping.lane_type,
                                lanes: candidate.vf,
                            }))
                    .then_some(result.value)
                })
            })
        };
        let expected_true = expected_arm(then_scalar);
        let expected_false = expected_arm(else_scalar);
        if *mask != compare.value
            || expected_true != Some(*when_true)
            || expected_false != Some(*when_false)
        {
            return compiler("vector diamond mask or selected arm mapping is false");
        }
    }
    let mut scalar_memory = BTreeSet::new();
    for group in &plan.memory_groups {
        let [scalar] = group.scalar_instructions.as_slice() else {
            return compiler("vector memory group is not one source access");
        };
        if group.unroll_index >= candidate.uf
            || !scalar_memory.insert((*scalar, group.unroll_index))
        {
            return compiler("vector memory scalar access is duplicated");
        }
        let expected = candidate
            .accesses
            .iter()
            .find(|access| access.instruction == *scalar)
            .ok_or_else(|| TransactionCheckError::compiler("vector memory source is false"))?;
        if group.region != expected.region
            || group.access
                != if expected.kind == CheckedMemoryAccessKind::Read {
                    VectorMemoryAccessKind::Read
                } else {
                    VectorMemoryAccessKind::Write
                }
        {
            return compiler("vector memory region or access kind is false");
        }
        let emitted = vector_body
            .instructions
            .iter()
            .find(|instruction| instruction.id == group.vector_instruction)
            .ok_or_else(|| {
                TransactionCheckError::compiler("vector memory instruction is missing")
            })?;
        let emitted_start = match &emitted.kind {
            KirInstructionKind::VectorLoad { access, .. }
            | KirInstructionKind::VectorStore { access, .. } => access.start,
            _ => return compiler("vector memory instruction kind is false"),
        };
        if candidate.affine.is_none()
            && chunk_starts.get(usize::from(group.unroll_index)) != Some(&emitted_start)
        {
            return compiler("vector memory group is mapped to the wrong UF chunk");
        }
        if !matches!(
            (&emitted.kind, group.access),
            (
                KirInstructionKind::VectorLoad { .. },
                VectorMemoryAccessKind::Read
            ) | (
                KirInstructionKind::VectorStore { .. },
                VectorMemoryAccessKind::Write
            )
        ) {
            return compiler("vector memory instruction kind is false");
        }
    }
    if candidate.affine.is_none() {
        check_vector_operand_bindings(
            original,
            transformed,
            &candidate,
            original_header,
            original_body,
            vector_header,
            vector_body,
            chunk_starts.as_slice(),
            body_induction_index,
            limit_bound,
            region.id,
            persistent_add,
            plan,
        )?;
    }
    if let Some(affine) = &candidate.affine {
        if candidate.uf > 1 {
            check_wasm_affine_interleaved_emission(
                original,
                transformed,
                &candidate,
                affine,
                original_header,
                original_body,
                vector_header,
                vector_body,
                epilogue_edge,
                preheader_before,
                preheader_after,
                *entry_condition,
                limit_bound,
                plan,
            )?;
        } else {
            check_wasm_affine_emission(
                original,
                transformed,
                &candidate,
                affine,
                original_header,
                original_body,
                vector_header,
                vector_body,
                vector_body_edge,
                epilogue_edge,
                preheader_before,
                preheader_after,
                limit_bound,
                plan,
            )?;
        }
    }
    match plan.epilogue {
        VectorEpilogue::Scalar { start, end, .. }
            if start == candidate.induction && end == candidate.bound => {}
        _ => return compiler("vector scalar epilogue partition is false"),
    }
    validate_preheader_entry_predicate(
        &pre_state.module().profile,
        transformed,
        preheader_after,
        *entry_condition,
        limit_bound,
        &candidate,
        plan,
    )?;
    let roots = [
        plan.proofs.canonical_loop,
        plan.proofs.trip_partition,
        plan.proofs.lane_mapping,
        plan.proofs.operation_equivalence,
        plan.proofs.fallback_identity,
        plan.proofs.target_legality,
        plan.proofs.cost_and_budget,
    ];
    let required_roots = roots.iter().copied().collect::<BTreeSet<_>>();
    let appended_roots = trial
        .proofs()
        .proofs()
        .get(pre_state.proofs().proofs().len()..)
        .map(|certificates| {
            certificates
                .iter()
                .map(|certificate| certificate.id)
                .collect::<BTreeSet<_>>()
        });
    if required_roots.len() != roots.len()
        || trial.proofs().proofs().len() != pre_state.proofs().proofs().len() + roots.len()
        || appended_roots.as_ref() != Some(&required_roots)
        || roots.into_iter().any(|proof| {
            trial.proofs().get(proof).is_none_or(|certificate| {
                certificate.use_site.function != candidate.function
                    || certificate.generation != trial.evidence_generation()
            })
        })
    {
        return compiler("vector proof roots are missing, stale, or reused");
    }
    let before_module = pre_state
        .module()
        .functions
        .iter()
        .fold(0_u32, |total, function| {
            total.saturating_add(kir_function_units(function))
        });
    let after_module = trial
        .module()
        .functions
        .iter()
        .fold(0_u32, |total, function| {
            total.saturating_add(kir_function_units(function))
        });
    if plan.growth.original_units != kir_function_units(original)
        || plan.growth.transformed_units != kir_function_units(transformed)
        || plan.growth.module_before_units != before_module
        || plan.growth.module_after_units != after_module
    {
        return compiler("vector structural growth accounting is false");
    }
    if charge != &independently_recompute_vector_charge(plan) {
        return compiler("vector candidate budget charge is false");
    }
    let validation = validate_kir_module(trial.module());
    if !validation.errors.is_empty() {
        return Err(TransactionCheckError::compiler(format!(
            "vector trial KIR is invalid: {}",
            validation
                .errors
                .iter()
                .map(|error| error.message.as_str())
                .collect::<Vec<_>>()
                .join("; ")
        )));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn check_persistent_modular_add(
    original: &crate::KirFunction,
    transformed: &crate::KirFunction,
    candidate: &CheckedVectorSource,
    preheader: &crate::KirBlock,
    original_entry: &crate::KirEdge,
    entry: &crate::KirEdge,
    header: &crate::KirBlock,
    body: &crate::KirBlock,
    body_edge: &crate::KirEdge,
    finalizer_edge: &crate::KirEdge,
    plan: &VectorizationPlan,
) -> Result<(), TransactionCheckError> {
    let malformed = |message: &str| TransactionCheckError::compiler(message);
    let reduction = candidate
        .reduction
        .as_ref()
        .ok_or_else(|| malformed("persistent reduction source is missing"))?;
    let source_header = source_block(original, candidate.header)
        .ok_or_else(|| malformed("persistent reduction source header is missing"))?;
    let source_body = source_block(original, candidate.body)
        .ok_or_else(|| malformed("persistent reduction source body is missing"))?;
    let seed_index = source_header
        .params
        .iter()
        .position(|param| param.value == reduction.header_value)
        .ok_or_else(|| malformed("persistent reduction seed is missing"))?;
    let body_seed_index = source_body
        .params
        .iter()
        .position(|param| param.value == reduction.body_value)
        .ok_or_else(|| malformed("persistent reduction body seed is missing"))?;
    let induction_index = source_header
        .params
        .iter()
        .position(|param| param.value == candidate.induction)
        .ok_or_else(|| malformed("persistent reduction induction is missing"))?;
    if source_header.params.len() != source_body.params.len()
        || seed_index != body_seed_index
        || induction_index == seed_index
    {
        return Err(malformed(
            "persistent reduction source parameter mapping is not positional",
        ));
    }
    let scalar_type = source_header.params[seed_index].type_node.clone();
    let lane = scalar_type
        .as_scalar()
        .and_then(lane_from_type)
        .filter(|lane| matches!(lane, KirLaneType::I32 | KirLaneType::U32))
        .ok_or_else(|| malformed("persistent reduction is not a modular 32-bit integer"))?;
    let vector_type = KirValueType::FixedVector { lane, lanes: 4 };
    if header.params.len() != source_header.params.len() + 1
        || body.params.len() != source_body.params.len() + 1
    {
        return Err(malformed(
            "persistent reduction parameter partition is false",
        ));
    }
    for (index, (source_header_param, source_body_param)) in source_header
        .params
        .iter()
        .zip(&source_body.params)
        .enumerate()
    {
        if source_header_param.type_node != source_body_param.type_node
            || header.params[index].type_node != source_header_param.type_node
            || body.params[index].type_node != source_body_param.type_node
            || body_edge.args.get(index) != Some(&header.params[index].value)
        {
            return Err(malformed(
                "persistent reduction does not forward every scalar loop state into the vector body",
            ));
        }
    }
    let header_acc = header
        .params
        .last()
        .ok_or_else(|| malformed("persistent vector header accumulator is missing"))?;
    let body_acc = body
        .params
        .last()
        .ok_or_else(|| malformed("persistent vector body accumulator is missing"))?;
    if header_acc.type_node != vector_type
        || body_acc.type_node != vector_type
        || body_edge.args.last() != Some(&header_acc.value)
        || body_edge.args.len() != body.params.len()
        || body_edge.args.get(body_seed_index) != Some(&header.params[seed_index].value)
    {
        return Err(malformed("persistent reduction accumulator edge is false"));
    }
    let initial = *entry
        .args
        .get(original_entry.args.len())
        .ok_or_else(|| malformed("persistent reduction initial vector is missing"))?;
    let splat = preheader
        .instructions
        .iter()
        .find(|instruction| {
            instruction
                .results
                .iter()
                .any(|result| result.value == initial)
        })
        .ok_or_else(|| malformed("persistent reduction initialization is not in the preheader"))?;
    let KirInstructionKind::VectorSplat { scalar: zero, .. } = splat.kind else {
        return Err(malformed(
            "persistent reduction initialization is not a zero splat",
        ));
    };
    if splat.results.len() != 1 || splat.results[0].type_node != vector_type
        || !preheader.instructions.iter().any(|instruction| instruction.results.len() == 1 && instruction.results[0].value == zero && instruction.results[0].type_node == scalar_type && matches!(&instruction.kind, KirInstructionKind::ConstInt { value } if value == "0"))
    { return Err(malformed("persistent reduction initialization is not exact zero")); }
    let mapping = plan
        .operations
        .iter()
        .find(|mapping| mapping.scalar == reduction.instruction)
        .ok_or_else(|| malformed("persistent reduction mapping is missing"))?;
    let update = body
        .instructions
        .iter()
        .find(|instruction| instruction.id == mapping.vector)
        .ok_or_else(|| malformed("persistent reduction update is missing"))?;
    let KirInstructionKind::VectorBinary {
        op: crate::KirVectorBinaryOp::Add,
        left,
        right,
        semantics: crate::KirArithmeticSemantics::Modular,
        no_failure_proof: None,
        ..
    } = update.kind
    else {
        return Err(malformed(
            "persistent reduction update is not modular vector addition",
        ));
    };
    let scalar_update = defining_instruction_by_id(original, reduction.instruction)
        .ok_or_else(|| malformed("persistent reduction scalar update is missing"))?;
    let lane_source = match scalar_update.kind {
        KirInstructionKind::Binary { left, right, .. } if left == reduction.body_value => right,
        KirInstructionKind::Binary { left, right, .. } if right == reduction.body_value => left,
        _ => return Err(malformed("persistent reduction scalar recurrence is false")),
    };
    let source = defining_instruction(
        original,
        independent_scalar_copy_root(original, lane_source),
    )
    .ok_or_else(|| malformed("persistent reduction lane source is missing"))?;
    let source_mapping = plan
        .operations
        .iter()
        .find(|mapping| mapping.scalar == source.id)
        .map(|mapping| mapping.vector)
        .or_else(|| {
            plan.memory_groups
                .iter()
                .find(|mapping| mapping.scalar_instructions == [source.id])
                .map(|mapping| mapping.vector_instruction)
        });
    let vector_source = source_mapping
        .and_then(|id| {
            body.instructions
                .iter()
                .find(|instruction| instruction.id == id)
        })
        .and_then(|instruction| instruction.results.first())
        .map(|result| result.value);
    let KirTerminator::Jump { edge: backedge } = &body.terminator else {
        return Err(malformed("persistent reduction backedge is missing"));
    };
    if backedge.target != header.id
        || backedge.args.len() != header.params.len()
        || backedge.memory_args.len() != header.memory_params.len()
        || (0..source_header.params.len()).any(|index| {
            index != induction_index
                && index != seed_index
                && backedge.args[index] != body.params[index].value
        })
    {
        return Err(malformed(
            "persistent reduction changes a non-induction scalar loop state",
        ));
    }
    if left != body_acc.value
        || Some(right) != vector_source
        || update.results.len() != 1
        || update.results[0].type_node != vector_type
        || backedge.args.last() != Some(&update.results[0].value)
        || backedge.args.len() != header.params.len()
        || backedge.args.get(seed_index) != Some(&body.params[body_seed_index].value)
        || body
            .instructions
            .iter()
            .any(|instruction| matches!(instruction.kind, KirInstructionKind::VectorReduce { .. }))
    {
        return Err(malformed(
            "persistent reduction recurrence or scalar seed preservation is false",
        ));
    }
    let finalizer = source_block(transformed, finalizer_edge.target)
        .ok_or_else(|| malformed("persistent reduction finalizer is missing"))?;
    if finalizer.label != "loop_simd_finalize"
        || !finalizer.params.is_empty()
        || !finalizer.memory_params.is_empty()
        || !finalizer_edge.args.is_empty()
        || !finalizer_edge.memory_args.is_empty()
    {
        return Err(malformed("persistent reduction finalizer edge is false"));
    }
    let [fold, combine] = finalizer.instructions.as_slice() else {
        return Err(malformed(
            "persistent reduction finalizer is not one fold and seed combine",
        ));
    };
    if !matches!(fold.kind, KirInstructionKind::VectorReduce { op: crate::KirVectorReductionOp::ModularAdd, vector, semantics: crate::KirArithmeticSemantics::Modular, .. } if vector == header_acc.value)
        || fold.results.len() != 1
        || fold.results[0].type_node != scalar_type
        || !matches!(combine.kind, KirInstructionKind::Binary { op: MirBinaryOp::Add, left, right, semantics: crate::KirArithmeticSemantics::Modular } if left == header.params[seed_index].value && right == fold.results[0].value)
        || combine.results.len() != 1
        || combine.results[0].type_node != scalar_type
        || fold.memory.is_some()
        || fold.effect.is_some()
        || combine.memory.is_some()
        || combine.effect.is_some()
    {
        return Err(malformed(
            "persistent reduction final fold or once-only seed combine is false",
        ));
    }
    let KirTerminator::Jump { edge: tail } = &finalizer.terminator else {
        return Err(malformed(
            "persistent reduction finalizer does not enter the scalar tail",
        ));
    };
    let mut expected = header.params[..source_header.params.len()]
        .iter()
        .map(|param| param.value)
        .collect::<Vec<_>>();
    expected[seed_index] = combine.results[0].value;
    if tail.target != candidate.header
        || tail.args != expected
        || tail.memory_args
            != header
                .memory_params
                .iter()
                .map(|param| param.version)
                .collect::<Vec<_>>()
    {
        return Err(malformed("persistent reduction scalar tail state is false"));
    }
    Ok(())
}

fn validate_preheader_entry_predicate(
    profile: &crate::KirTargetProfile,
    function: &crate::KirFunction,
    preheader: &crate::KirBlock,
    branch_condition: ValueId,
    entry_bound: ValueId,
    candidate: &CheckedVectorSource,
    plan: &VectorizationPlan,
) -> Result<(), TransactionCheckError> {
    let compiler = |message: &str| Err(TransactionCheckError::compiler(message));
    if let Some(affine) = &candidate.affine {
        return check_wasm_affine_predicates(
            function,
            preheader,
            branch_condition,
            entry_bound,
            candidate,
            affine,
            plan,
        );
    }
    let expected_address_count = candidate
        .version_predicate
        .as_ref()
        .map_or(0, |predicate| predicate.conjuncts.len());
    let trip_thresholds = plan
        .predicates
        .iter()
        .filter_map(|predicate| match predicate {
            crate::VectorPredicate::TripThreshold {
                trip_count,
                minimum,
                ..
            } => Some((*trip_count, *minimum)),
            _ => None,
        })
        .collect::<Vec<_>>();
    let address_predicate_count = plan
        .predicates
        .iter()
        .filter(|predicate| matches!(predicate, crate::VectorPredicate::AddressNonOverlap { .. }))
        .count();
    if plan.predicates.len() != 1 + expected_address_count
        || trip_thresholds.as_slice() != [(candidate.bound, candidate.minimum_trip)]
        || address_predicate_count != expected_address_count
        || plan.predicates.iter().any(|predicate| {
            matches!(
                predicate,
                crate::VectorPredicate::AddressNonOverlap { bytes, .. }
                    if *bytes != candidate.bound
            )
        })
    {
        return compiler("vector plan predicates do not exactly describe threshold and aliases");
    }

    let emitted_version_predicates = preheader
        .instructions
        .iter()
        .filter(|instruction| {
            matches!(
                instruction.kind,
                KirInstructionKind::VersionPredicate { .. }
            )
        })
        .collect::<Vec<_>>();
    let bool_type = MirType::Primitive(MirPrimitiveTypeName::Bool);
    match &candidate.version_predicate {
        None => {
            if !emitted_version_predicates.is_empty() {
                return compiler("scalar-only vector candidate emitted a runtime predicate");
            }
            let Some(condition) = preheader.instructions.iter().find(|instruction| {
                instruction
                    .results
                    .iter()
                    .any(|result| result.value == branch_condition)
            }) else {
                return compiler("vector preheader branch condition has no local definition");
            };
            let exact_bool_result = matches!(
                condition.results.as_slice(),
                [result]
                    if result.value == branch_condition
                        && result.type_node.as_scalar() == Some(&bool_type)
            );
            let correct_threshold = matches!(
                condition.kind,
                KirInstructionKind::Compare {
                    op: crate::MirCompareOp::Ge,
                    left,
                    right,
                } if left == entry_bound
                    && value_type(function, right)
                        == Some(&MirType::Primitive(MirPrimitiveTypeName::U32))
                    && integer_constant(function, right)
                        == Some(i128::from(candidate.minimum_trip))
            );
            if !exact_bool_result
                || condition.memory.is_some()
                || condition.effect.is_some()
                || !correct_threshold
            {
                return compiler(
                    "vector preheader branch does not use the exact scalar trip threshold",
                );
            }
        }
        Some(expected) => {
            let target_address_bits = match profile.layout() {
                crate::KirProfileLayout::Known {
                    pointer_width_bits: bits,
                    ..
                } if matches!(bits, 32 | 64) => bits as u8,
                _ => {
                    return compiler(
                        "vector runtime predicate requires a known 32- or 64-bit target layout",
                    );
                }
            };
            let [instruction] = emitted_version_predicates.as_slice() else {
                return compiler("vector preheader must emit exactly one runtime predicate");
            };
            let exact_bool_result = matches!(
                instruction.results.as_slice(),
                [result]
                    if result.value == branch_condition
                        && result.type_node.as_scalar() == Some(&bool_type)
            );
            if !exact_bool_result || instruction.memory.is_some() || instruction.effect.is_some() {
                return compiler(
                    "vector preheader branch does not use the pure runtime predicate result",
                );
            }
            let KirInstructionKind::VersionPredicate { predicate } = &instruction.kind else {
                unreachable!("filtered preheader instruction must be a version predicate");
            };
            if expected.address_bits != target_address_bits
                || predicate.address_bits != target_address_bits
            {
                return compiler("vector runtime predicate address width disagrees with target");
            }
            if predicate.conjuncts.len() != expected.conjuncts.len() + 1 {
                return compiler("vector runtime predicate conjunct count is false");
            }
            let mut threshold_count = 0_usize;
            let mut actual_intervals = Vec::new();
            for conjunct in &predicate.conjuncts {
                match conjunct {
                    crate::KirVersionPredicateConjunct::TripThreshold { value, minimum }
                        if *value == entry_bound && *minimum == candidate.minimum_trip =>
                    {
                        threshold_count = threshold_count.saturating_add(1);
                    }
                    crate::KirVersionPredicateConjunct::TripThreshold { .. } => {
                        return compiler("vector runtime trip threshold differs from its plan");
                    }
                    crate::KirVersionPredicateConjunct::AddressIntervalsDisjoint {
                        left,
                        left_count,
                        left_element_bytes,
                        right,
                        right_count,
                        right_element_bytes,
                    } => {
                        if *left_count != entry_bound || *right_count != entry_bound {
                            return compiler(
                                "vector runtime alias interval count differs from its trip bound",
                            );
                        }
                        actual_intervals.push(canonical_interval_key(
                            *left,
                            *left_element_bytes,
                            *right,
                            *right_element_bytes,
                        ));
                    }
                    crate::KirVersionPredicateConjunct::WasmSliceRange { .. } => {
                        return compiler(
                            "vector checker does not accept Wasm slice-range predicates yet",
                        );
                    }
                }
            }
            if threshold_count != 1 {
                return compiler("vector runtime predicate must contain one exact trip threshold");
            }
            let mut expected_intervals = expected
                .conjuncts
                .iter()
                .map(|conjunct| match conjunct {
                    CheckedVersionConjunct::AddressIntervalsDisjoint {
                        left,
                        left_element_bytes,
                        right,
                        right_element_bytes,
                    } => canonical_interval_key(
                        *left,
                        *left_element_bytes,
                        *right,
                        *right_element_bytes,
                    ),
                })
                .collect::<Vec<_>>();
            actual_intervals.sort_unstable();
            expected_intervals.sort_unstable();
            if actual_intervals != expected_intervals {
                return compiler(
                    "vector runtime alias intervals do not exactly match dependence legality",
                );
            }
        }
    }
    Ok(())
}

fn canonical_interval_key(
    left: ValueId,
    left_element_bytes: u32,
    right: ValueId,
    right_element_bytes: u32,
) -> (ValueId, u32, ValueId, u32) {
    if (left, left_element_bytes) <= (right, right_element_bytes) {
        (left, left_element_bytes, right, right_element_bytes)
    } else {
        (right, right_element_bytes, left, left_element_bytes)
    }
}

fn reconstruct_vector_source_independently(
    pre_state: &KirVerifiedProgramState,
    trial: &KirVerifiedProgramState,
    plan: &VectorizationPlan,
) -> Result<CheckedVectorSource, TransactionCheckError> {
    let malformed = |message: &str| TransactionCheckError::compiler(message);
    let original = pre_state
        .module()
        .functions
        .iter()
        .find(|function| function.id == plan.pre_state.function)
        .ok_or_else(|| malformed("vector source function is missing"))?;
    let transformed = trial
        .module()
        .functions
        .iter()
        .find(|function| function.id == plan.pre_state.function)
        .ok_or_else(|| malformed("vector trial function is missing"))?;
    let changed = original
        .blocks
        .iter()
        .filter(|block| {
            transformed
                .blocks
                .iter()
                .find(|candidate| candidate.id == block.id)
                != Some(*block)
        })
        .collect::<Vec<_>>();
    let [preheader] = changed.as_slice() else {
        return Err(malformed(
            "vector trial must rewrite exactly one pre-existing block",
        ));
    };
    let KirTerminator::Jump { edge: entry } = &preheader.terminator else {
        return Err(malformed("vector source preheader is not a jump"));
    };
    let header = source_block(original, entry.target)
        .ok_or_else(|| malformed("vector source header is missing"))?;
    let KirTerminator::Branch {
        condition,
        then_edge,
        else_edge,
    } = &header.terminator
    else {
        return Err(malformed("vector source header is not a branch"));
    };
    let VectorEpilogue::Scalar {
        start: induction,
        end: bound,
        ..
    } = plan.epilogue
    else {
        return Err(malformed("vector source requires a scalar epilogue"));
    };
    let induction_index = header
        .params
        .iter()
        .position(|param| param.value == induction)
        .ok_or_else(|| malformed("vector source induction is not a header parameter"))?;
    let entry_induction = entry
        .args
        .get(induction_index)
        .copied()
        .ok_or_else(|| malformed("vector source entry induction is missing"))?;
    if integer_constant(original, entry_induction) != Some(0) {
        return Err(malformed("vector source induction does not start at zero"));
    }
    let comparison = defining_instruction(original, *condition)
        .ok_or_else(|| malformed("vector source header condition is undefined"))?;
    let KirInstructionKind::Compare {
        op: crate::MirCompareOp::Lt,
        left,
        right,
    } = comparison.kind
    else {
        return Err(malformed("vector source is not a strict increasing loop"));
    };
    if left != induction || entry_value(header, entry, right) != Some(bound) {
        return Err(malformed(
            "vector source trip bound is not closed by the plan",
        ));
    }

    if !checked_loop_bound_is_invariant(original, preheader.id, right, bound) {
        return Err(malformed(
            "vector source comparison bound is not invariant across loop edges",
        ));
    }

    let (scalar_blocks, latch, diamond) =
        recognize_vector_shape(original, header.id, then_edge.target, else_edge.target)?;
    let body = source_block(original, then_edge.target)
        .ok_or_else(|| malformed("vector source body is missing"))?;
    let KirTerminator::Jump { edge: backedge } = &source_block(original, latch)
        .ok_or_else(|| malformed("vector source latch is missing"))?
        .terminator
    else {
        return Err(malformed("vector source latch is not a jump"));
    };
    if backedge.target != header.id {
        return Err(malformed(
            "vector source latch does not return to the header",
        ));
    }
    let next_induction = backedge
        .args
        .get(induction_index)
        .copied()
        .ok_or_else(|| malformed("vector source induction backedge is missing"))?;
    let induction_transfer = defining_instruction(original, next_induction)
        .ok_or_else(|| malformed("vector source induction transfer is missing"))?;
    let body_induction = body
        .params
        .get(
            then_edge
                .args
                .iter()
                .position(|value| *value == induction)
                .ok_or_else(|| malformed("vector source body induction edge is missing"))?,
        )
        .map(|param| param.value)
        .ok_or_else(|| malformed("vector source body induction parameter is missing"))?;
    let KirInstructionKind::Binary {
        op: MirBinaryOp::Add,
        left: step_left,
        right: step_right,
        semantics: crate::KirArithmeticSemantics::Modular,
    } = induction_transfer.kind
    else {
        return Err(malformed(
            "vector source induction is not a modular unit step",
        ));
    };
    let unit_step = (forwards_from(original, step_left, body_induction)
        && integer_constant(original, step_right) == Some(1))
        || (forwards_from(original, step_right, body_induction)
            && integer_constant(original, step_left) == Some(1));
    if !unit_step {
        return Err(malformed("vector source induction step is not one"));
    }

    let dominators = compute_kir_dominators(original);
    let mut loop_headers = original
        .blocks
        .iter()
        .flat_map(|block| {
            successor_ids(&block.terminator)
                .into_iter()
                .filter(|target| dominators.dominates(*target, block.id))
        })
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    loop_headers.sort_unstable();
    let expected_loop = loop_headers
        .iter()
        .position(|candidate| *candidate == header.id)
        .and_then(|index| u32::try_from(index).ok())
        .map(LoopId::from_index)
        .ok_or_else(|| malformed("vector source loop identity is not reproducible"))?;
    if expected_loop != plan.loop_id {
        return Err(malformed("vector source loop identity is false"));
    }

    let reduction = recognize_reduction(original, header, body, backedge, plan)?;
    let wasm_simd128 = pre_state.module().config.consumer == crate::KirConsumer::WebAssembly
        && pre_state.module().profile.wasm_features() == Some(crate::KirWasmFeatures::Simd128);
    let reduction_lane = reduction.as_ref().and_then(|reduction| {
        header
            .params
            .iter()
            .find(|param| param.value == reduction.header_value)
            .and_then(|param| param.type_node.as_scalar())
            .and_then(lane_from_type)
    });
    let eligible_persistent_add = reduction.as_ref().is_some_and(|reduction| {
        reduction.binary_op == MirBinaryOp::Add
            && reduction_lane.is_some_and(|lane| {
                checker_uses_persistent_modular_i32_add(
                    &pre_state.module().profile,
                    4,
                    1,
                    KirProfileOperation::ReduceAdd,
                    lane,
                )
            })
    });
    let persistent_add = eligible_persistent_add && plan.vf == 4 && plan.uf == 1;
    if (wasm_simd128 || persistent_add)
        && scalar_blocks.as_slice() == [body.id]
        && !scalar_loop_state_is_forwarded(
            header,
            body,
            then_edge,
            backedge,
            induction,
            reduction.as_ref(),
        )
    {
        return Err(malformed(if wasm_simd128 {
            "WASM loop changes unsupported non-induction carried scalar state"
        } else {
            "Native persistent reduction changes unsupported non-induction carried scalar state"
        }));
    }
    // A horizontal fold loses intermediate results for both persistent and
    // per-chunk accumulators. Only the recurrence itself may read the partial value.
    if let Some(reduction) = reduction.as_ref() {
        let mut recurrent = BTreeSet::from([reduction.header_value, reduction.body_value]);
        let updated = defining_instruction_by_id(original, reduction.instruction)
            .and_then(|instruction| instruction.results.first())
            .map(|result| result.value)
            .ok_or_else(|| malformed("vector reduction result is missing"))?;
        recurrent.insert(updated);
        recurrent.extend(
            body.params
                .iter()
                .zip(&then_edge.args)
                .filter(|(_, source)| **source == reduction.header_value)
                .map(|(param, _)| param.value),
        );
        let accumulator_index = header
            .params
            .iter()
            .position(|param| param.value == reduction.header_value)
            .ok_or_else(|| malformed("persistent reduction header parameter is missing"))?;
        for (index, value) in backedge.args.iter().enumerate() {
            let root = independent_scalar_copy_root(original, *value);
            if (index == accumulator_index && root != updated)
                || (index != accumulator_index && recurrent.contains(&root))
            {
                return Err(malformed(
                    "vector reduction leaks an old or updated accumulator through another backedge parameter",
                ));
            }
        }
        for instruction in &body.instructions {
            let inputs = match instruction.kind {
                KirInstructionKind::Copy { value } => vec![value],
                _ => operation_inputs(instruction),
            };
            let uses = inputs
                .iter()
                .filter(|value| {
                    recurrent.contains(&independent_scalar_copy_root(original, **value))
                })
                .count();
            if (instruction.id == reduction.instruction && uses != 1)
                || (instruction.id != reduction.instruction && uses != 0)
                || matches!(instruction.kind, KirInstructionKind::Store { .. })
            {
                return Err(malformed("vector reduction exposes a partial accumulator"));
            }
        }
    }
    let scalar_inputs = CheckedScalarInputs::reconstruct(
        original,
        header,
        &scalar_blocks,
        backedge,
        induction,
        reduction.as_ref(),
    )
    .ok_or_else(|| malformed("vector source changes unsupported carried scalar state"))?;
    let mut affine = if is_wasm_affine_plan(plan) {
        if pre_state.module().profile.wasm_features() != Some(crate::KirWasmFeatures::Simd128)
            || plan.vf != 2
            || !matches!(plan.uf, 1 | 2 | 4)
            || diamond.is_some()
            || reduction.is_some()
            || scalar_blocks.as_slice() != [body.id]
        {
            return Err(malformed(
                "WASM affine source is outside the checked f64x2 shape",
            ));
        }
        Some(reconstruct_wasm_affine_addresses(
            original,
            preheader.id,
            header.id,
            body.id,
            body_induction,
            induction,
            bound,
            plan,
        )?)
    } else {
        None
    };
    let operations = independently_collect_operations(
        original,
        &scalar_blocks,
        induction_transfer.id,
        affine.as_ref(),
        reduction.as_ref(),
        diamond.as_ref(),
        plan,
    )?;
    let accesses = independently_collect_accesses(
        original,
        preheader.id,
        &scalar_blocks,
        body_induction,
        induction,
        affine.as_ref(),
        plan,
    )?;
    let required_pairs =
        independently_required_runtime_pairs(pre_state, original, preheader.id, &accesses)?;
    if let Some(affine) = &mut affine {
        let normalized = independently_rebuild_affine_accesses(
            pre_state,
            original,
            preheader.id,
            header.id,
            body.id,
            body_induction,
            induction,
            bound,
            affine,
        )?;
        let shared = independently_check_affine_dependences(
            pre_state,
            original,
            preheader.id,
            &normalized,
            affine,
            &required_pairs,
        )?;
        if plan.uf > 1
            && affine
                .addresses
                .values()
                .filter(|address| matches!(address, CheckedWasmAddress::Broadcast(_)))
                .count()
                != shared.len()
        {
            return Err(malformed(
                "interleaved broadcasts are not independent of every write",
            ));
        }
        affine.shared_broadcasts = if plan.uf > 1 { shared } else { BTreeSet::new() };
    }
    if pre_state.module().profile.wasm_features() == Some(crate::KirWasmFeatures::Simd128)
        && plan.uf > 1
        && affine.is_none()
    {
        return Err(malformed(
            "WASM interleave is outside the independently reconstructed affine source",
        ));
    }
    let all_f64_slice_accesses = !accesses.is_empty()
        && accesses.iter().all(|access| {
            let Some(instruction) = defining_instruction_by_id(original, access.instruction) else {
                return false;
            };
            let place = match &instruction.kind {
                KirInstructionKind::Load { place } | KirInstructionKind::Store { place, .. } => {
                    place.as_ref()
                }
                _ => return false,
            };
            matches!(
                place,
                crate::KirPlace::SliceIndex {
                    type_node: MirType::Primitive(MirPrimitiveTypeName::F64),
                    ..
                }
            )
        });
    if pre_state.module().profile.wasm_features() == Some(crate::KirWasmFeatures::Simd128)
        && diamond.is_none()
        && all_f64_slice_accesses
        && affine.is_none()
    {
        return Err(malformed(
            "WASM f64 slice source lacks guarded affine coverage or a checked runtime alias pair",
        ));
    }
    let planned_pairs = plan
        .predicates
        .iter()
        .filter_map(|predicate| match predicate {
            crate::VectorPredicate::AddressNonOverlap { left, right, .. } => {
                Some(ordered_region_pair(*left, *right))
            }
            _ => None,
        })
        .collect::<BTreeSet<_>>();
    if planned_pairs != required_pairs {
        return Err(malformed(
            "vector runtime noalias predicates do not exactly close dependence legality",
        ));
    }
    let threshold_predicates = plan
        .predicates
        .iter()
        .filter_map(|predicate| match predicate {
            crate::VectorPredicate::TripThreshold {
                trip_count,
                minimum,
                ..
            } => Some((*trip_count, *minimum)),
            _ => None,
        })
        .collect::<Vec<_>>();
    if threshold_predicates.len() != 1 || threshold_predicates[0].0 != bound {
        return Err(malformed(
            "vector plan must contain exactly one threshold for the loop bound",
        ));
    }
    let minimum_trip = threshold_predicates[0].1;
    let version_predicate = if required_pairs.is_empty() {
        None
    } else {
        let address_bits = match pre_state.module().profile.layout() {
            crate::KirProfileLayout::Known {
                pointer_width_bits: bits,
                ..
            } if matches!(bits, 32 | 64) => bits as u8,
            _ => {
                return Err(malformed(
                    "vector runtime predicate requires a known 32- or 64-bit target layout",
                ));
            }
        };
        let mut conjuncts = Vec::with_capacity(required_pairs.len());
        for (left_region, right_region) in &required_pairs {
            let left = accesses
                .iter()
                .find(|access| access.region == *left_region)
                .ok_or_else(|| malformed("required left region has no scalar access"))?;
            let right = accesses
                .iter()
                .find(|access| access.region == *right_region)
                .ok_or_else(|| malformed("required right region has no scalar access"))?;
            conjuncts.push(CheckedVersionConjunct::AddressIntervalsDisjoint {
                left: left.base,
                left_element_bytes: left.element_bytes,
                right: right.base,
                right_element_bytes: right.element_bytes,
            });
        }
        Some(CheckedVersionPredicate {
            address_bits,
            conjuncts,
        })
    };
    let (predicted_cost, expected_minimum) = independently_price_vector_plan(
        pre_state,
        original,
        &scalar_blocks,
        &operations,
        &accesses,
        diamond.as_ref(),
        reduction.as_ref(),
        plan,
        version_predicate.is_some() || affine.is_some(),
        affine.as_ref(),
        &scalar_inputs,
    )?;
    if minimum_trip != expected_minimum {
        return Err(malformed(
            "vector trip threshold is not independently optimal",
        ));
    }
    if integer_constant(original, bound).is_some_and(|trip| trip < i128::from(minimum_trip)) {
        return Err(TransactionCheckError::reject(
            "profitability-threshold-not-met",
        ));
    }
    Ok(CheckedVectorSource {
        function: original.id,
        preheader: preheader.id,
        header: header.id,
        body: body.id,
        exit: else_edge.target,
        scalar_blocks,
        diamond,
        reduction,
        induction,
        bound,
        vf: plan.vf,
        uf: plan.uf,
        minimum_trip,
        operations,
        accesses,
        version_predicate,
        predicted_cost,
        affine,
    })
}

fn recognize_vector_shape(
    function: &crate::KirFunction,
    header: BlockId,
    body: BlockId,
    exit: BlockId,
) -> Result<(Vec<BlockId>, BlockId, Option<CheckedVectorDiamond>), TransactionCheckError> {
    let malformed = |message: &str| TransactionCheckError::compiler(message);
    let body_block =
        source_block(function, body).ok_or_else(|| malformed("vector source body is missing"))?;
    if matches!(
        body_block.terminator,
        KirTerminator::Jump { ref edge } if edge.target == header
    ) {
        return Ok((vec![body], body, None));
    }
    let KirTerminator::Branch {
        condition,
        then_edge,
        else_edge,
    } = &body_block.terminator
    else {
        return Err(malformed("vector source control shape is unsupported"));
    };
    let then_block = source_block(function, then_edge.target)
        .ok_or_else(|| malformed("vector diamond then block is missing"))?;
    let else_block = source_block(function, else_edge.target)
        .ok_or_else(|| malformed("vector diamond else block is missing"))?;
    let (KirTerminator::Jump { edge: then_merge }, KirTerminator::Jump { edge: else_merge }) =
        (&then_block.terminator, &else_block.terminator)
    else {
        return Err(malformed("vector diamond arms do not reconverge"));
    };
    if then_merge.target != else_merge.target {
        return Err(malformed("vector diamond arms have different merge blocks"));
    }
    let merge = source_block(function, then_merge.target)
        .ok_or_else(|| malformed("vector diamond merge block is missing"))?;
    if !matches!(merge.terminator, KirTerminator::Jump { ref edge } if edge.target == header)
        || then_merge.args.len() != merge.params.len()
        || else_merge.args.len() != merge.params.len()
        || exit == header
    {
        return Err(malformed("vector diamond does not form a closed loop body"));
    }
    let incoming_source = |block: &crate::KirBlock, edge: &crate::KirEdge, value| {
        block
            .params
            .iter()
            .position(|param| param.value == value)
            .and_then(|index| edge.args.get(index).copied())
            .unwrap_or(value)
    };
    let varying = then_merge
        .args
        .iter()
        .zip(&else_merge.args)
        .enumerate()
        .filter(|(_, (then_value, else_value))| {
            incoming_source(then_block, then_edge, **then_value)
                != incoming_source(else_block, else_edge, **else_value)
        })
        .map(|(index, _)| index)
        .collect::<Vec<_>>();
    let [selected_param_index] = varying.as_slice() else {
        return Err(malformed("vector diamond must select exactly one value"));
    };
    let condition_instruction = defining_instruction(function, *condition)
        .filter(|instruction| matches!(instruction.kind, KirInstructionKind::Compare { .. }))
        .map(|instruction| instruction.id)
        .ok_or_else(|| malformed("vector diamond condition is not a scalar compare"))?;
    Ok((
        vec![body, then_block.id, else_block.id, merge.id],
        merge.id,
        Some(CheckedVectorDiamond {
            then_block: then_block.id,
            else_block: else_block.id,
            merge_block: merge.id,
            condition_instruction,
            selected_param_index: *selected_param_index,
        }),
    ))
}

fn recognize_reduction(
    function: &crate::KirFunction,
    header: &crate::KirBlock,
    body: &crate::KirBlock,
    backedge: &crate::KirEdge,
    plan: &VectorizationPlan,
) -> Result<Option<CheckedVectorReduction>, TransactionCheckError> {
    let malformed = |message: &str| TransactionCheckError::compiler(message);
    let reductions = plan
        .operations
        .iter()
        .filter(|mapping| {
            mapping.unroll_index == 0
                && matches!(
                    mapping.operation,
                    KirProfileOperation::ReduceAdd | KirProfileOperation::ReduceMultiply
                )
        })
        .collect::<Vec<_>>();
    if reductions.is_empty() {
        return Ok(None);
    }
    let [mapping] = reductions.as_slice() else {
        return Err(malformed("vector source has more than one reduction"));
    };
    let instruction = defining_instruction_by_id(function, mapping.scalar)
        .ok_or_else(|| malformed("vector reduction source is missing"))?;
    let KirInstructionKind::Binary {
        op,
        left,
        right,
        semantics: crate::KirArithmeticSemantics::Modular,
    } = instruction.kind
    else {
        return Err(malformed(
            "vector reduction source is not modular arithmetic",
        ));
    };
    let expected_operation = match op {
        MirBinaryOp::Add => KirProfileOperation::ReduceAdd,
        MirBinaryOp::Mul => KirProfileOperation::ReduceMultiply,
        _ => {
            return Err(malformed(
                "vector reduction source operation is unsupported",
            ));
        }
    };
    if mapping.operation != expected_operation {
        return Err(malformed("vector reduction operation record is false"));
    }
    let mut recurrence = None;
    for (index, param) in body.params.iter().enumerate() {
        if (forwards_from(function, left, param.value)
            || forwards_from(function, right, param.value))
            && instruction.results.first().is_some_and(|result| {
                backedge
                    .args
                    .get(index)
                    .is_some_and(|value| forwards_from(function, *value, result.value))
            })
            && recurrence.replace(index).is_some()
        {
            return Err(malformed("vector reduction recurrence is ambiguous"));
        }
    }
    let index = recurrence.ok_or_else(|| malformed("vector reduction recurrence is missing"))?;
    let header_value = header
        .params
        .get(index)
        .map(|param| param.value)
        .ok_or_else(|| malformed("vector reduction header value is missing"))?;
    Ok(Some(CheckedVectorReduction {
        header_value,
        body_value: body.params[index].value,
        instruction: instruction.id,
        binary_op: op,
    }))
}

fn scalar_loop_state_is_forwarded(
    header: &crate::KirBlock,
    body: &crate::KirBlock,
    header_to_body: &crate::KirEdge,
    backedge: &crate::KirEdge,
    induction: ValueId,
    reduction: Option<&CheckedVectorReduction>,
) -> bool {
    let Some(induction_index) = header
        .params
        .iter()
        .position(|param| param.value == induction)
    else {
        return false;
    };
    let reduction_index = reduction.and_then(|reduction| {
        header
            .params
            .iter()
            .position(|param| param.value == reduction.header_value)
    });
    if reduction.is_some() && reduction_index.is_none() {
        return false;
    }
    if header_to_body.target != body.id
        || backedge.target != header.id
        || header.params.len() != body.params.len()
        || header_to_body.args.len() != body.params.len()
        || backedge.args.len() != header.params.len()
        || header
            .params
            .iter()
            .zip(&body.params)
            .any(|(header_param, body_param)| header_param.type_node != body_param.type_node)
    {
        return false;
    }

    header
        .params
        .iter()
        .zip(&body.params)
        .enumerate()
        .all(|(index, (header_param, body_param))| {
            header_to_body.args[index] == header_param.value
                && (index == induction_index
                    || Some(index) == reduction_index
                    || backedge.args[index] == body_param.value)
        })
}

/// Reconstruct the scalar data flow using the source shape rather than the
/// proposer's classification. Edges are visited once in body, arms, merge order.
struct CheckedScalarInputs {
    operands: BTreeMap<ValueId, Vec<ValueId>>,
    induction: ValueId,
    next_induction: ValueId,
}

impl CheckedScalarInputs {
    fn reconstruct(
        function: &crate::KirFunction,
        header: &crate::KirBlock,
        scalar_blocks: &[BlockId],
        backedge: &crate::KirEdge,
        induction: ValueId,
        reduction: Option<&CheckedVectorReduction>,
    ) -> Option<Self> {
        if backedge.target != header.id || backedge.args.len() != header.params.len() {
            return None;
        }
        let mut origins = header
            .params
            .iter()
            .map(|param| (param.value, param.value))
            .collect::<BTreeMap<_, _>>();
        let mut operands = BTreeMap::<ValueId, Vec<ValueId>>::new();
        for id in std::iter::once(header.id).chain(scalar_blocks.iter().copied()) {
            let block = source_block(function, id)?;
            // A merge preserves a slot only when every predecessor forwards
            // that same slot. Computed values, including the select, have no origin.
            if id != header.id {
                for param in &block.params {
                    let incoming = operands.get(&param.value)?;
                    if let Some(&root) = origins.get(incoming.first()?)
                        && incoming
                            .iter()
                            .all(|value| origins.get(value) == Some(&root))
                    {
                        origins.insert(param.value, root);
                    }
                }
            }
            for inst in &block.instructions {
                if let KirInstructionKind::Copy { value } = inst.kind
                    && let Some(&root) = origins.get(&value)
                {
                    origins.insert(inst.results.first()?.value, root);
                }
                // A load already supplies separate lanes. Its address is
                // checked by the memory proof, not an arithmetic broadcast.
                if !matches!(inst.kind, KirInstructionKind::Load { .. }) {
                    for result in &inst.results {
                        super::analysis::visit_instruction_uses(inst, &mut |v| {
                            operands.entry(result.value).or_default().push(v);
                        });
                    }
                }
            }
            let mut forward = |edge: &crate::KirEdge| -> Option<()> {
                if scalar_blocks.contains(&edge.target) {
                    let target = source_block(function, edge.target)?;
                    if edge.args.len() != target.params.len() {
                        return None;
                    }
                    for (param, arg) in target.params.iter().zip(&edge.args) {
                        operands.entry(param.value).or_default().push(*arg);
                    }
                }
                Some(())
            };
            match &block.terminator {
                KirTerminator::Jump { edge } => forward(edge)?,
                KirTerminator::Branch {
                    then_edge,
                    else_edge,
                    ..
                } => {
                    forward(then_edge)?;
                    forward(else_edge)?;
                }
                KirTerminator::Return { .. } => return None,
            }
        }
        let mut next_induction = None;
        for (param, arg) in header.params.iter().zip(&backedge.args) {
            if param.value == induction {
                next_induction = Some(*arg);
            } else if reduction.is_none_or(|r| r.header_value != param.value)
                && origins.get(arg) != Some(&param.value)
            {
                return None;
            }
        }
        Some(Self {
            operands,
            induction,
            next_induction: next_induction?,
        })
    }

    fn broadcast_uses_index(&self, splats: &BTreeSet<(ValueId, KirLaneType)>) -> bool {
        // Walk backwards from the actual scalar broadcast inputs. This stops
        // at loads, constants and the already verified loop entry values.
        let mut pending = splats.iter().map(|(v, _)| *v).collect::<Vec<_>>();
        let mut visited = BTreeSet::new();
        while let Some(value) = pending.pop() {
            if value == self.induction || value == self.next_induction {
                return true;
            }
            if visited.insert(value)
                && let Some(inputs) = self.operands.get(&value)
            {
                pending.extend(inputs);
            }
        }
        false
    }
}

fn independently_collect_operations(
    function: &crate::KirFunction,
    scalar_blocks: &[BlockId],
    induction_transfer: InstructionId,
    affine: Option<&CheckedWasmAffine>,
    reduction: Option<&CheckedVectorReduction>,
    diamond: Option<&CheckedVectorDiamond>,
    plan: &VectorizationPlan,
) -> Result<Vec<CheckedVectorOperation>, TransactionCheckError> {
    let malformed = |message: &str| TransactionCheckError::compiler(message);
    let memory = scalar_blocks
        .iter()
        .filter_map(|id| source_block(function, *id))
        .flat_map(|block| &block.instructions)
        .filter(|instruction| {
            matches!(
                instruction.kind,
                KirInstructionKind::Load { .. } | KirInstructionKind::Store { .. }
            )
        })
        .map(|instruction| instruction.id)
        .collect::<BTreeSet<_>>();
    let mut expected = Vec::new();
    let dead_pure = affine.map_or_else(BTreeSet::new, |_| {
        independently_dead_wasm_scalar_instructions(function, scalar_blocks)
    });
    for instruction in scalar_blocks
        .iter()
        .filter_map(|id| source_block(function, *id))
        .flat_map(|block| &block.instructions)
    {
        if instruction.id == induction_transfer
            || memory.contains(&instruction.id)
            || affine.is_some_and(|affine| affine.setup.contains(&instruction.id))
            || dead_pure.contains(&instruction.id)
        {
            continue;
        }
        if reduction.is_some_and(|item| item.instruction == instruction.id) {
            let reduction = reduction.expect("matched reduction source");
            let lane_type = instruction
                .results
                .first()
                .and_then(|result| result.type_node.as_scalar())
                .and_then(lane_from_type)
                .ok_or_else(|| malformed("vector reduction lane is unsupported"))?;
            expected.push(CheckedVectorOperation {
                scalar: instruction.id,
                operation: if reduction.binary_op == MirBinaryOp::Add {
                    KirProfileOperation::ReduceAdd
                } else {
                    KirProfileOperation::ReduceMultiply
                },
                lane_type,
                semantics: KirCostSemantics::Modular,
            });
            continue;
        }
        if matches!(
            instruction.kind,
            KirInstructionKind::ConstInt { .. }
                | KirInstructionKind::ConstFloat { .. }
                | KirInstructionKind::Copy { .. }
        ) {
            continue;
        }
        expected.push(
            checked_scalar_operation(function, instruction).ok_or_else(|| {
                malformed("vector source contains an unsupported scalar operation")
            })?,
        );
    }
    if let Some(diamond) = diamond {
        let selected_lane = source_block(function, diamond.merge_block)
            .and_then(|block| block.params.get(diamond.selected_param_index))
            .and_then(|param| param.type_node.as_scalar())
            .and_then(lane_from_type)
            .ok_or_else(|| malformed("vector diamond selected lane is unsupported"))?;
        expected.push(CheckedVectorOperation {
            scalar: diamond.condition_instruction,
            operation: KirProfileOperation::Select,
            lane_type: selected_lane,
            semantics: KirCostSemantics::NotApplicable,
        });
    }
    expected.sort_by_key(|operation| (operation.scalar, operation.operation));
    let planned_base = plan
        .operations
        .iter()
        .filter(|mapping| mapping.unroll_index == 0)
        .collect::<Vec<_>>();
    if planned_base.len() != expected.len()
        || expected
            .iter()
            .zip(&planned_base)
            .any(|(expected, mapping)| {
                expected.scalar != mapping.scalar
                    || expected.operation != mapping.operation
                    || expected.lane_type != mapping.lane_type
                    || expected.semantics != mapping.semantics
            })
        || expected.iter().any(|expected| {
            (0..plan.uf).any(|unroll_index| {
                plan.operations
                    .iter()
                    .filter(|mapping| {
                        mapping.scalar == expected.scalar
                            && mapping.operation == expected.operation
                            && mapping.unroll_index == unroll_index
                            && mapping.lane_type == expected.lane_type
                            && mapping.semantics == expected.semantics
                    })
                    .count()
                    != 1
            })
        })
    {
        return Err(malformed(
            "vector operation record is not a complete independent source mapping",
        ));
    }
    Ok(expected)
}

fn independently_collect_accesses(
    function: &crate::KirFunction,
    preheader: BlockId,
    scalar_blocks: &[BlockId],
    body_induction: ValueId,
    header_induction: ValueId,
    affine: Option<&CheckedWasmAffine>,
    plan: &VectorizationPlan,
) -> Result<Vec<CheckedVectorAccess>, TransactionCheckError> {
    let malformed = |message: &str| TransactionCheckError::compiler(message);
    let mut accesses = Vec::new();
    for instruction in scalar_blocks
        .iter()
        .filter_map(|id| source_block(function, *id))
        .flat_map(|block| &block.instructions)
    {
        let (kind, place) = match &instruction.kind {
            KirInstructionKind::Load { place } => (CheckedMemoryAccessKind::Read, place.as_ref()),
            KirInstructionKind::Store { place, .. } => {
                (CheckedMemoryAccessKind::Write, place.as_ref())
            }
            _ => continue,
        };
        let crate::KirPlace::SliceIndex {
            slice,
            index,
            region,
            ..
        } = place
        else {
            return Err(malformed("vector memory source is not a slice index"));
        };
        if affine.is_none()
            && !forwards_from(function, *index, body_induction)
            && !forwards_from(function, *index, header_induction)
        {
            return Err(malformed(
                "vector memory source is not exact unit-stride induction",
            ));
        }
        if instruction.memory.is_none() {
            return Err(malformed("vector memory source lacks Memory SSA evidence"));
        }
        accesses.push(CheckedVectorAccess {
            instruction: instruction.id,
            kind,
            region: *region,
            base: checked_vector_descriptor_root(function, preheader, *slice)
                .ok_or_else(|| malformed("vector slice base has no stable descriptor root"))?,
            element_bytes: memory_lane_and_bytes(instruction)
                .map(|(_, bytes)| bytes)
                .ok_or_else(|| malformed("vector memory element width is unsupported"))?,
        });
    }
    accesses.sort_by_key(|access| access.instruction);
    if affine.is_some() {
        return Ok(accesses);
    }
    let base_groups = plan
        .memory_groups
        .iter()
        .filter(|group| group.unroll_index == 0)
        .collect::<Vec<_>>();
    if accesses.len() != base_groups.len()
        || accesses.iter().zip(&base_groups).any(|(access, group)| {
            group.scalar_instructions.as_slice() != [access.instruction]
                || group.region != access.region
                || group.access
                    != if access.kind == CheckedMemoryAccessKind::Read {
                        VectorMemoryAccessKind::Read
                    } else {
                        VectorMemoryAccessKind::Write
                    }
        })
    {
        return Err(malformed(
            "vector memory record does not cover the exact scalar footprint",
        ));
    }
    Ok(accesses)
}

fn independently_required_runtime_pairs(
    pre_state: &KirVerifiedProgramState,
    function: &crate::KirFunction,
    preheader: BlockId,
    accesses: &[CheckedVectorAccess],
) -> Result<BTreeSet<(MemoryRegionId, MemoryRegionId)>, TransactionCheckError> {
    let malformed = |message: &str| TransactionCheckError::compiler(message);
    let mut required = BTreeSet::new();
    let dominators = compute_kir_dominators(function);
    for (index, left) in accesses.iter().enumerate() {
        for right in accesses.iter().skip(index + 1) {
            if left.kind == CheckedMemoryAccessKind::Read
                && right.kind == CheckedMemoryAccessKind::Read
            {
                continue;
            }
            if left.region == right.region {
                if left.base != right.base {
                    return Err(malformed(
                        "same-region vector accesses have different invariant roots",
                    ));
                }
                continue;
            }
            if !super::vector_verify_common::noalias_available_at(
                pre_state,
                function,
                preheader,
                left.base,
                right.base,
                &dominators,
            ) {
                required.insert(ordered_region_pair(left.region, right.region));
            }
        }
    }
    Ok(required)
}

#[allow(clippy::too_many_arguments)]
fn independently_price_vector_plan(
    pre_state: &KirVerifiedProgramState,
    function: &crate::KirFunction,
    scalar_blocks: &[BlockId],
    operations: &[CheckedVectorOperation],
    accesses: &[CheckedVectorAccess],
    diamond: Option<&CheckedVectorDiamond>,
    reduction: Option<&CheckedVectorReduction>,
    plan: &VectorizationPlan,
    has_runtime_predicate: bool,
    affine: Option<&CheckedWasmAffine>,
    scalar_inputs: &CheckedScalarInputs,
) -> Result<(KirCostEstimate, u32), TransactionCheckError> {
    let malformed = |message: &str| TransactionCheckError::compiler(message);
    let profile = &pre_state.module().profile;
    let lanes = u8::try_from(plan.vf)
        .map_err(|_| malformed("vector VF is not representable in the target profile"))?;
    let mut scalar_iteration = 0_u64;
    let mut vector_chunk = 0_u64;
    let mut reduction_setup_cost = 0_u64;
    for operation in operations {
        let scalar_operation = match operation.operation {
            KirProfileOperation::ReduceAdd => KirProfileOperation::Add,
            KirProfileOperation::ReduceMultiply => KirProfileOperation::Multiply,
            operation => operation,
        };
        scalar_iteration = checked_independent_cost_add(
            scalar_iteration,
            u64::from(independent_profile_cost(
                profile,
                KirCostKey {
                    operation: scalar_operation,
                    lane: operation.lane_type,
                    lanes: 1,
                    semantics: operation.semantics,
                    alignment: KirAlignmentClass::NotApplicable,
                },
                false,
            )?),
        )?;
    }
    for mapping in &plan.operations {
        let persistent_add = checker_uses_persistent_modular_i32_add(
            profile,
            plan.vf,
            plan.uf,
            mapping.operation,
            mapping.lane_type,
        ) && mapping.semantics == KirCostSemantics::Modular;
        if persistent_add {
            reduction_setup_cost = checked_independent_cost_add(
                reduction_setup_cost,
                u64::from(independent_profile_cost(
                    profile,
                    KirCostKey {
                        operation: KirProfileOperation::ReduceAdd,
                        lane: mapping.lane_type,
                        lanes,
                        semantics: mapping.semantics,
                        alignment: mapping.alignment,
                    },
                    false,
                )?),
            )?;
            reduction_setup_cost = checked_independent_cost_add(
                reduction_setup_cost,
                u64::from(independent_profile_cost(
                    profile,
                    KirCostKey {
                        operation: KirProfileOperation::Splat,
                        lane: mapping.lane_type,
                        lanes,
                        semantics: KirCostSemantics::NotApplicable,
                        alignment: KirAlignmentClass::NotApplicable,
                    },
                    false,
                )?),
            )?;
            reduction_setup_cost = checked_independent_cost_add(
                reduction_setup_cost,
                u64::from(independent_profile_cost(
                    profile,
                    KirCostKey {
                        operation: KirProfileOperation::Add,
                        lane: mapping.lane_type,
                        lanes: 1,
                        semantics: mapping.semantics,
                        alignment: KirAlignmentClass::NotApplicable,
                    },
                    false,
                )?),
            )?;
            reduction_setup_cost = checked_independent_cost_add(
                reduction_setup_cost,
                u64::from(independent_profile_cost(
                    profile,
                    KirCostKey {
                        operation: KirProfileOperation::Branch,
                        lane: KirLaneType::U32,
                        lanes: 1,
                        semantics: KirCostSemantics::NotApplicable,
                        alignment: KirAlignmentClass::NotApplicable,
                    },
                    true,
                )?),
            )?;
        }
        vector_chunk = checked_independent_cost_add(
            vector_chunk,
            u64::from(independent_profile_cost(
                profile,
                KirCostKey {
                    operation: if persistent_add {
                        KirProfileOperation::Add
                    } else {
                        mapping.operation
                    },
                    lane: mapping.lane_type,
                    lanes,
                    semantics: mapping.semantics,
                    alignment: mapping.alignment,
                },
                false,
            )?),
        )?;
    }
    for access in accesses {
        let instruction = defining_instruction_by_id(function, access.instruction)
            .ok_or_else(|| malformed("vector memory source disappeared during pricing"))?;
        let (lane, bytes) = memory_lane_and_bytes(instruction)
            .ok_or_else(|| malformed("vector memory lane is unavailable during pricing"))?;
        let operation = if access.kind == CheckedMemoryAccessKind::Read {
            KirProfileOperation::Load
        } else {
            KirProfileOperation::Store
        };
        let alignment = KirAlignmentClass::Bytes(
            u16::try_from(bytes)
                .map_err(|_| malformed("vector memory alignment is not representable"))?,
        );
        scalar_iteration = checked_independent_cost_add(
            scalar_iteration,
            u64::from(independent_profile_cost(
                profile,
                KirCostKey {
                    operation,
                    lane,
                    lanes: 1,
                    semantics: KirCostSemantics::NotApplicable,
                    alignment,
                },
                false,
            )?),
        )?;
        let broadcast = affine.is_some_and(|affine| {
            matches!(
                affine.addresses.get(&access.instruction),
                Some(CheckedWasmAddress::Broadcast(_))
            )
        });
        let shared = broadcast
            && affine.is_some_and(|affine| affine.shared_broadcasts.contains(&access.instruction));
        let vector_load_repetitions = if shared { 1 } else { u32::from(plan.uf) };
        for _ in 0..vector_load_repetitions {
            if broadcast {
                vector_chunk = checked_independent_cost_add(
                    vector_chunk,
                    u64::from(independent_profile_cost(
                        profile,
                        KirCostKey {
                            operation: KirProfileOperation::Splat,
                            lane,
                            lanes,
                            semantics: KirCostSemantics::NotApplicable,
                            alignment: KirAlignmentClass::NotApplicable,
                        },
                        false,
                    )?),
                )?;
            }
            vector_chunk = checked_independent_cost_add(
                vector_chunk,
                u64::from(independent_profile_cost(
                    profile,
                    KirCostKey {
                        operation,
                        lane,
                        lanes: if broadcast { 1 } else { lanes },
                        semantics: KirCostSemantics::NotApplicable,
                        alignment,
                    },
                    false,
                )?),
            )?;
        }
    }

    if let Some(affine) = affine {
        let setup_cost = u64::from(independent_profile_cost(
            profile,
            KirCostKey {
                operation: KirProfileOperation::Add,
                lane: KirLaneType::U32,
                lanes: 1,
                semantics: KirCostSemantics::Modular,
                alignment: KirAlignmentClass::NotApplicable,
            },
            false,
        )?);
        let setup_count = u64::try_from(affine.setup.len())
            .map_err(|_| TransactionCheckError::reject("vector-cost-outside-cost-schema"))?;
        let setup_cost = checked_independent_cost_mul(setup_cost, setup_count)?;
        scalar_iteration = checked_independent_cost_add(scalar_iteration, setup_cost)?;
        vector_chunk = checked_independent_cost_add(
            vector_chunk,
            checked_independent_cost_mul(setup_cost, u64::from(plan.uf))?,
        )?;
    }
    let mut vectorized_values = accesses
        .iter()
        .filter(|access| access.kind == CheckedMemoryAccessKind::Read)
        .filter_map(|access| {
            defining_instruction_by_id(function, access.instruction)
                .and_then(|instruction| instruction.results.first())
                .map(|result| result.value)
        })
        .collect::<BTreeSet<_>>();
    for mapping in &plan.operations {
        if matches!(
            mapping.operation,
            KirProfileOperation::Select
                | KirProfileOperation::ReduceAdd
                | KirProfileOperation::ReduceMultiply
        ) {
            continue;
        }
        if let Some(instruction) = defining_instruction_by_id(function, mapping.scalar) {
            vectorized_values.extend(instruction.results.iter().map(|result| result.value));
        }
    }
    if let Some(diamond) = diamond
        && let Some(value) = source_block(function, diamond.merge_block)
            .and_then(|block| block.params.get(diamond.selected_param_index))
            .map(|param| param.value)
    {
        vectorized_values.insert(value);
    }

    let mut splat_inputs = BTreeSet::new();
    for mapping in &plan.operations {
        if mapping.operation == KirProfileOperation::Select {
            continue;
        }
        let Some(instruction) = defining_instruction_by_id(function, mapping.scalar) else {
            continue;
        };
        let operands = if let Some(reduction) = reduction
            && reduction.instruction == instruction.id
        {
            match instruction.kind {
                KirInstructionKind::Binary { left, right, .. } if left == reduction.body_value => {
                    vec![right]
                }
                KirInstructionKind::Binary { left, right, .. } if right == reduction.body_value => {
                    vec![left]
                }
                _ => Vec::new(),
            }
        } else {
            operation_inputs(instruction)
        };
        for operand in operands {
            let value = independent_scalar_copy_root(function, operand);
            if !vectorized_values.contains(&value) {
                splat_inputs.insert((value, mapping.lane_type));
            }
        }
    }
    if let Some(diamond) = diamond
        && let Some(lane) = source_block(function, diamond.merge_block)
            .and_then(|block| block.params.get(diamond.selected_param_index))
            .and_then(|param| param.type_node.as_scalar())
            .and_then(lane_from_type)
    {
        for operand in independent_diamond_select_values(function, scalar_blocks, diamond) {
            let root = independent_diamond_arm_root(function, scalar_blocks, diamond, operand);
            if !vectorized_values.contains(&root) {
                splat_inputs.insert((root, lane));
            }
        }
    }
    if scalar_inputs.broadcast_uses_index(&splat_inputs) {
        return Err(malformed(
            "vector source splats an iteration-varying scalar",
        ));
    }
    for (value, lane) in splat_inputs {
        let repetitions = if independent_loop_local_constant(function, scalar_blocks, value) {
            u64::from(plan.uf)
        } else {
            1_u64
        };
        let cost = independent_profile_cost(
            profile,
            KirCostKey {
                operation: KirProfileOperation::Splat,
                lane,
                lanes,
                semantics: KirCostSemantics::NotApplicable,
                alignment: KirAlignmentClass::NotApplicable,
            },
            false,
        )?;
        vector_chunk = checked_independent_cost_add(
            vector_chunk,
            checked_independent_cost_mul(u64::from(cost), repetitions)?,
        )?;
    }
    let scalar_control = checked_independent_cost_add(
        checked_independent_cost_add(
            u64::from(independent_profile_cost(
                profile,
                KirCostKey {
                    operation: KirProfileOperation::Add,
                    lane: KirLaneType::U32,
                    lanes: 1,
                    semantics: KirCostSemantics::Modular,
                    alignment: KirAlignmentClass::NotApplicable,
                },
                false,
            )?),
            u64::from(independent_profile_cost(
                profile,
                KirCostKey {
                    operation: KirProfileOperation::Compare,
                    lane: KirLaneType::U32,
                    lanes: 1,
                    semantics: KirCostSemantics::NotApplicable,
                    alignment: KirAlignmentClass::NotApplicable,
                },
                true,
            )?),
        )?,
        u64::from(independent_profile_cost(
            profile,
            KirCostKey {
                operation: KirProfileOperation::Branch,
                lane: KirLaneType::U32,
                lanes: 1,
                semantics: KirCostSemantics::NotApplicable,
                alignment: KirAlignmentClass::NotApplicable,
            },
            true,
        )?),
    )?;
    scalar_iteration = checked_independent_cost_add(scalar_iteration, scalar_control)?;
    vector_chunk = checked_independent_cost_add(vector_chunk, scalar_control)?;

    let predicate_base = checked_independent_cost_add(
        u64::from(independent_profile_cost(
            profile,
            KirCostKey {
                operation: KirProfileOperation::Compare,
                lane: KirLaneType::U32,
                lanes: 1,
                semantics: KirCostSemantics::NotApplicable,
                alignment: KirAlignmentClass::NotApplicable,
            },
            true,
        )?),
        u64::from(independent_profile_cost(
            profile,
            KirCostKey {
                operation: KirProfileOperation::Branch,
                lane: KirLaneType::U32,
                lanes: 1,
                semantics: KirCostSemantics::NotApplicable,
                alignment: KirAlignmentClass::NotApplicable,
            },
            true,
        )?),
    )?;
    let runtime_predicates = u64::try_from(
        plan.predicates
            .iter()
            .filter(|predicate| {
                matches!(
                    predicate,
                    crate::VectorPredicate::AddressNonOverlap { .. }
                        | crate::VectorPredicate::WasmSliceRange { .. }
                )
            })
            .count(),
    )
    .map_err(|_| TransactionCheckError::reject("vector-cost-outside-cost-schema"))?;
    let predicate_cost = if has_runtime_predicate {
        checked_independent_cost_add(
            predicate_base,
            checked_independent_cost_mul(
                u64::from(independent_profile_cost(
                    profile,
                    KirCostKey {
                        operation: KirProfileOperation::RuntimePredicate,
                        lane: KirLaneType::U32,
                        lanes,
                        semantics: KirCostSemantics::NotApplicable,
                        alignment: KirAlignmentClass::NotApplicable,
                    },
                    false,
                )?),
                runtime_predicates,
            )?,
        )?
    } else {
        predicate_base
    };
    let scaled_range_setup = if affine.is_some_and(|a| {
        a.ranges
            .iter()
            .any(|r| matches!(r.count, crate::WasmRangeCount::ScaledInvariant { .. }))
    }) {
        u64::from(independent_profile_cost(
            profile,
            KirCostKey {
                operation: KirProfileOperation::Multiply,
                lane: KirLaneType::U32,
                lanes: 1,
                semantics: KirCostSemantics::Modular,
                alignment: KirAlignmentClass::NotApplicable,
            },
            false,
        )?)
    } else {
        0
    };
    let predicate_cost = checked_independent_cost_add(
        checked_independent_cost_add(predicate_cost, reduction_setup_cost)?,
        scaled_range_setup,
    )?;
    let epilogue = u64::from(independent_profile_cost(
        profile,
        KirCostKey {
            operation: KirProfileOperation::Branch,
            lane: KirLaneType::U32,
            lanes: 1,
            semantics: KirCostSemantics::NotApplicable,
            alignment: KirAlignmentClass::NotApplicable,
        },
        true,
    )?);
    let chunk_width = u64::from(plan.vf)
        .checked_mul(u64::from(plan.uf))
        .ok_or_else(|| TransactionCheckError::reject("vector-cost-outside-cost-schema"))?;
    let chunk_width_u32 = u32::try_from(chunk_width)
        .map_err(|_| TransactionCheckError::reject("vector-cost-outside-cost-schema"))?;
    let scalar_chunk = checked_independent_cost_mul(scalar_iteration, chunk_width)?;
    if u128::from(vector_chunk).saturating_mul(100) >= u128::from(scalar_chunk).saturating_mul(80) {
        return Err(TransactionCheckError::reject(
            "vector-chunk-benefit-not-met",
        ));
    }
    let minimum_groups = match profile.target_identity() {
        KirTargetIdentity::Native { triple } if triple.starts_with("x86_64-") => {
            4_u32.div_ceil(u32::from(plan.uf))
        }
        _ => 2_u32,
    };
    let exact_bound = plan
        .predicates
        .iter()
        .find_map(|predicate| match predicate {
            crate::VectorPredicate::TripThreshold { trip_count, .. } => {
                integer_constant(function, *trip_count)
            }
            _ => None,
        });
    if let Some(exact_bound) = exact_bound {
        let exact_trip = u32::try_from(exact_bound)
            .map_err(|_| TransactionCheckError::reject("exact-trip-outside-cost-schema"))?;
        let groups = exact_trip / chunk_width_u32;
        if groups < minimum_groups {
            return Err(TransactionCheckError::reject(
                "exact-trip-below-target-minimum-groups",
            ));
        }
        let tail = exact_trip % chunk_width_u32;
        let cost_overflow = || TransactionCheckError::reject("exact-trip-outside-cost-schema");
        let scalar = u32::try_from(
            checked_independent_cost_mul(scalar_iteration, u64::from(exact_trip))
                .map_err(|_| cost_overflow())?,
        )
        .map_err(|_| cost_overflow())?;
        let transformed_body = u32::try_from(
            checked_independent_cost_mul(vector_chunk, u64::from(groups))
                .map_err(|_| cost_overflow())?,
        )
        .map_err(|_| cost_overflow())?;
        let tail_scalar = checked_independent_cost_mul(scalar_iteration, u64::from(tail))
            .map_err(|_| cost_overflow())?;
        let epilogue_cost = u32::try_from(
            checked_independent_cost_add(
                tail_scalar,
                checked_independent_cost_mul(epilogue, u64::from(tail != 0))
                    .map_err(|_| cost_overflow())?,
            )
            .map_err(|_| cost_overflow())?,
        )
        .map_err(|_| cost_overflow())?;
        let predicate_cost = u32::try_from(predicate_cost).map_err(|_| cost_overflow())?;
        let total = transformed_body
            .checked_add(predicate_cost)
            .and_then(|total| total.checked_add(epilogue_cost))
            .ok_or_else(cost_overflow)?;
        if u128::from(total).saturating_mul(100) > u128::from(scalar).saturating_mul(80) {
            return Err(TransactionCheckError::reject(
                "exact-trip-profitability-threshold-not-met",
            ));
        }
        return Ok((
            KirCostEstimate::new(scalar, transformed_body, predicate_cost, epilogue_cost),
            exact_trip,
        ));
    }
    let mut minimum_trip = None;
    for groups in minimum_groups..=1024 {
        let trip = groups
            .checked_mul(chunk_width_u32)
            .ok_or_else(|| TransactionCheckError::reject("vector-cost-outside-cost-schema"))?;
        let vector_body = checked_independent_cost_mul(vector_chunk, u64::from(groups))?;
        let mut all_tails_profitable = true;
        for tail in 0..chunk_width_u32 {
            let iterations = trip
                .checked_add(tail)
                .ok_or_else(|| TransactionCheckError::reject("vector-cost-outside-cost-schema"))?;
            let scalar = checked_independent_cost_mul(scalar_iteration, u64::from(iterations))?;
            let tail_scalar = checked_independent_cost_mul(scalar_iteration, u64::from(tail))?;
            let epilogue_cost = checked_independent_cost_mul(epilogue, u64::from(tail != 0))?;
            let transformed = checked_independent_cost_add(
                checked_independent_cost_add(
                    checked_independent_cost_add(vector_body, tail_scalar)?,
                    predicate_cost,
                )?,
                epilogue_cost,
            )?;
            if u128::from(transformed).saturating_mul(100) > u128::from(scalar).saturating_mul(80) {
                all_tails_profitable = false;
                break;
            }
        }
        if all_tails_profitable {
            minimum_trip = Some(trip);
            break;
        }
    }
    let minimum_trip = minimum_trip
        .ok_or_else(|| TransactionCheckError::reject("profitability-threshold-not-met"))?;
    let priced_tail = chunk_width_u32.saturating_sub(1);
    let priced_trip = minimum_trip
        .checked_add(priced_tail)
        .ok_or_else(|| TransactionCheckError::reject("vector-cost-outside-cost-schema"))?;
    let priced_chunks = minimum_trip / chunk_width_u32;
    let cost_overflow = || TransactionCheckError::reject("vector-cost-outside-cost-schema");
    let scalar = u32::try_from(
        checked_independent_cost_mul(scalar_iteration, u64::from(priced_trip))
            .map_err(|_| cost_overflow())?,
    )
    .map_err(|_| cost_overflow())?;
    let transformed_body = u32::try_from(
        checked_independent_cost_mul(vector_chunk, u64::from(priced_chunks))
            .map_err(|_| cost_overflow())?,
    )
    .map_err(|_| cost_overflow())?;
    let predicates = u32::try_from(predicate_cost).map_err(|_| cost_overflow())?;
    let epilogue_cost = u32::try_from(checked_independent_cost_add(
        checked_independent_cost_mul(scalar_iteration, u64::from(priced_tail))
            .map_err(|_| cost_overflow())?,
        epilogue,
    )?)
    .map_err(|_| cost_overflow())?;
    transformed_body
        .checked_add(predicates)
        .and_then(|total| total.checked_add(epilogue_cost))
        .ok_or_else(cost_overflow)?;
    Ok((
        KirCostEstimate::new(scalar, transformed_body, predicates, epilogue_cost),
        minimum_trip,
    ))
}

fn independent_profile_cost(
    profile: &crate::KirTargetProfile,
    key: KirCostKey,
    control: bool,
) -> Result<u32, TransactionCheckError> {
    let fallback = if control {
        super::vector_verify_common::CostFallback::ScalarBranchControl
    } else {
        super::vector_verify_common::CostFallback::None
    };
    super::vector_verify_common::target_operation_cost(profile, &key, fallback)
        .ok_or_else(|| TransactionCheckError::reject("target-operation-unavailable"))
}

fn checked_independent_cost_add(left: u64, right: u64) -> Result<u64, TransactionCheckError> {
    left.checked_add(right)
        .ok_or_else(|| TransactionCheckError::reject("vector-cost-outside-cost-schema"))
}

fn checked_independent_cost_mul(left: u64, right: u64) -> Result<u64, TransactionCheckError> {
    left.checked_mul(right)
        .ok_or_else(|| TransactionCheckError::reject("vector-cost-outside-cost-schema"))
}

fn independently_recompute_vector_charge(plan: &VectorizationPlan) -> CandidateBudgetCharge {
    let lanes = plan.operations.iter().fold(0_u32, |total, operation| {
        total.saturating_add(u32::try_from(operation.lanes.len()).unwrap_or(u32::MAX))
    });
    let broadcasts = u32::try_from(plan.broadcast_groups.len()).unwrap_or(u32::MAX);
    let memory = plan.memory_groups.iter().fold(broadcasts, |total, group| {
        total.saturating_add(u32::try_from(group.scalar_instructions.len()).unwrap_or(u32::MAX))
    });
    let operations = u32::try_from(plan.operations.len()).unwrap_or(u32::MAX);
    let groups = u32::try_from(plan.memory_groups.len())
        .unwrap_or(u32::MAX)
        .saturating_add(broadcasts);
    let predicates = u32::try_from(plan.predicates.len()).unwrap_or(u32::MAX);
    CandidateBudgetCharge::single(
        plan.pre_state.function,
        8_u32
            .saturating_add(operations.saturating_mul(4))
            .saturating_add(lanes)
            .saturating_add(groups.saturating_mul(4))
            .saturating_add(memory)
            .saturating_add(predicates.saturating_mul(3))
            .saturating_add(2)
            .saturating_add(broadcasts.saturating_mul(2)),
        16_u32
            .saturating_add(operations.saturating_mul(6))
            .saturating_add(lanes.saturating_mul(2))
            .saturating_add(groups.saturating_mul(6))
            .saturating_add(memory.saturating_mul(2))
            .saturating_add(predicates.saturating_mul(4))
            .saturating_add(7)
            .saturating_add(3)
            .saturating_add(broadcasts.saturating_mul(3)),
    )
}

fn checked_scalar_operation(
    function: &crate::KirFunction,
    instruction: &KirInstruction,
) -> Option<CheckedVectorOperation> {
    if let KirInstructionKind::Compare { left, right, .. } = instruction.kind {
        let lane = value_type(function, left).and_then(lane_from_type)?;
        if value_type(function, right).and_then(lane_from_type)? != lane {
            return None;
        }
        return Some(CheckedVectorOperation {
            scalar: instruction.id,
            operation: KirProfileOperation::Compare,
            lane_type: lane,
            semantics: KirCostSemantics::NotApplicable,
        });
    }
    let result_lane = instruction
        .results
        .first()
        .and_then(|result| result.type_node.as_scalar())
        .and_then(lane_from_type)?;
    let (operation, lane_type, semantics) = match instruction.kind {
        KirInstructionKind::Binary { op, semantics, .. } => (
            match op {
                MirBinaryOp::Add => KirProfileOperation::Add,
                MirBinaryOp::Sub => KirProfileOperation::Subtract,
                MirBinaryOp::Mul => KirProfileOperation::Multiply,
                MirBinaryOp::Div if semantics == crate::KirArithmeticSemantics::StrictFloat => {
                    KirProfileOperation::Divide
                }
                MirBinaryOp::Div | MirBinaryOp::Mod => return None,
            },
            result_lane,
            match semantics {
                crate::KirArithmeticSemantics::Modular => KirCostSemantics::Modular,
                crate::KirArithmeticSemantics::StrictFloat => KirCostSemantics::StrictFloat,
                crate::KirArithmeticSemantics::Checked => return None,
            },
        ),
        KirInstructionKind::Unary {
            op: crate::MirUnaryOp::Neg,
            semantics,
            ..
        } => (
            KirProfileOperation::Negate,
            result_lane,
            match semantics {
                crate::KirArithmeticSemantics::Modular => KirCostSemantics::Modular,
                crate::KirArithmeticSemantics::StrictFloat => KirCostSemantics::StrictFloat,
                crate::KirArithmeticSemantics::Checked => return None,
            },
        ),
        KirInstructionKind::Cast { value, .. } => (
            KirProfileOperation::Cast,
            value_type(function, value).and_then(lane_from_type)?,
            KirCostSemantics::NotApplicable,
        ),
        _ => return None,
    };
    Some(CheckedVectorOperation {
        scalar: instruction.id,
        operation,
        lane_type,
        semantics,
    })
}

fn memory_lane_and_bytes(instruction: &KirInstruction) -> Option<(KirLaneType, u32)> {
    let place = match &instruction.kind {
        KirInstructionKind::Load { place } | KirInstructionKind::Store { place, .. } => {
            place.as_ref()
        }
        _ => return None,
    };
    let type_node = match place {
        crate::KirPlace::SliceIndex { type_node, .. }
        | crate::KirPlace::Index { type_node, .. }
        | crate::KirPlace::Value { type_node, .. }
        | crate::KirPlace::Deref { type_node, .. } => type_node,
        crate::KirPlace::Field { .. } => return None,
    };
    let lane = lane_from_type(type_node)?;
    let bytes = match type_node {
        MirType::Primitive(MirPrimitiveTypeName::I32 | MirPrimitiveTypeName::U32) => 4,
        MirType::Primitive(
            MirPrimitiveTypeName::I64 | MirPrimitiveTypeName::U64 | MirPrimitiveTypeName::F64,
        ) => 8,
        _ => return None,
    };
    Some((lane, bytes))
}

fn lane_from_type(type_node: &MirType) -> Option<KirLaneType> {
    match type_node {
        MirType::Primitive(MirPrimitiveTypeName::I32) => Some(KirLaneType::I32),
        MirType::Primitive(MirPrimitiveTypeName::I64) => Some(KirLaneType::I64),
        MirType::Primitive(MirPrimitiveTypeName::U32) => Some(KirLaneType::U32),
        MirType::Primitive(MirPrimitiveTypeName::U64) => Some(KirLaneType::U64),
        MirType::Primitive(MirPrimitiveTypeName::F64) => Some(KirLaneType::F64),
        _ => None,
    }
}

fn value_type(function: &crate::KirFunction, value: ValueId) -> Option<&MirType> {
    function
        .params
        .iter()
        .find(|param| param.value == value)
        .map(|param| &param.type_node)
        .or_else(|| {
            function.blocks.iter().find_map(|block| {
                block
                    .params
                    .iter()
                    .find(|param| param.value == value)
                    .and_then(|param| param.type_node.as_scalar())
                    .or_else(|| {
                        block.instructions.iter().find_map(|instruction| {
                            instruction
                                .results
                                .iter()
                                .find(|result| result.value == value)
                                .and_then(|result| result.type_node.as_scalar())
                        })
                    })
            })
        })
}

fn operation_inputs(instruction: &KirInstruction) -> Vec<ValueId> {
    match instruction.kind {
        KirInstructionKind::Binary { left, right, .. }
        | KirInstructionKind::Compare { left, right, .. } => vec![left, right],
        KirInstructionKind::Unary { operand, .. } => vec![operand],
        KirInstructionKind::Cast { value, .. } => vec![value],
        _ => Vec::new(),
    }
}

fn independent_scalar_copy_root(function: &crate::KirFunction, value: ValueId) -> ValueId {
    let mut value = value;
    let mut visited = BTreeSet::new();
    while visited.insert(value) {
        let source =
            defining_instruction(function, value).and_then(|instruction| match instruction.kind {
                KirInstructionKind::Copy { value } => Some(value),
                _ => None,
            });
        let Some(source) = source else {
            break;
        };
        value = source;
    }
    value
}

fn independent_diamond_select_values(
    function: &crate::KirFunction,
    scalar_blocks: &[BlockId],
    diamond: &CheckedVectorDiamond,
) -> Vec<ValueId> {
    let Some(merge) = source_block(function, diamond.merge_block) else {
        return Vec::new();
    };
    let Some(body) = scalar_blocks
        .first()
        .and_then(|id| source_block(function, *id))
    else {
        return Vec::new();
    };
    let KirTerminator::Branch { .. } = &body.terminator else {
        return Vec::new();
    };
    let Some(then_block) = source_block(function, diamond.then_block) else {
        return Vec::new();
    };
    let Some(else_block) = source_block(function, diamond.else_block) else {
        return Vec::new();
    };
    let KirTerminator::Jump { edge: then_merge } = &then_block.terminator else {
        return Vec::new();
    };
    let KirTerminator::Jump { edge: else_merge } = &else_block.terminator else {
        return Vec::new();
    };
    if merge.params.get(diamond.selected_param_index).is_none() {
        return Vec::new();
    }
    then_merge
        .args
        .get(diamond.selected_param_index)
        .copied()
        .into_iter()
        .chain(else_merge.args.get(diamond.selected_param_index).copied())
        .collect()
}

fn independent_diamond_arm_root(
    function: &crate::KirFunction,
    scalar_blocks: &[BlockId],
    diamond: &CheckedVectorDiamond,
    value: ValueId,
) -> ValueId {
    let mut value = value;
    let mut visited = BTreeSet::new();
    while visited.insert(value) {
        if let Some(source) =
            defining_instruction(function, value).and_then(|instruction| match instruction.kind {
                KirInstructionKind::Copy { value } => Some(value),
                _ => None,
            })
        {
            value = source;
            continue;
        }
        let Some((arm, index)) = [diamond.then_block, diamond.else_block]
            .into_iter()
            .find_map(|arm_id| {
                source_block(function, arm_id)
                    .and_then(|block| block.params.iter().position(|param| param.value == value))
                    .map(|index| (arm_id, index))
            })
        else {
            break;
        };
        let Some(body) = scalar_blocks
            .first()
            .and_then(|id| source_block(function, *id))
        else {
            break;
        };
        let KirTerminator::Branch {
            then_edge,
            else_edge,
            ..
        } = &body.terminator
        else {
            break;
        };
        let entry = if then_edge.target == arm {
            then_edge
        } else if else_edge.target == arm {
            else_edge
        } else {
            break;
        };
        let Some(source) = entry.args.get(index).copied() else {
            break;
        };
        value = source;
    }
    value
}

fn independent_diamond_scalar_source(
    original: &crate::KirFunction,
    transformed: &crate::KirFunction,
    original_header: &crate::KirBlock,
    original_body: &crate::KirBlock,
    vector_header: &crate::KirBlock,
    vector_body: &crate::KirBlock,
    source: ValueId,
) -> Option<ValueId> {
    let matching_parameter = |source_params: &[crate::KirBlockParam],
                              target_params: &[crate::KirBlockParam]| {
        source_params
            .iter()
            .position(|param| param.value == source)
            .and_then(|index| {
                let source = source_params.get(index)?;
                let target = target_params.get(index)?;
                (source.type_node == target.type_node).then_some(target.value)
            })
    };
    if let Some(value) = matching_parameter(&original_body.params, &vector_body.params) {
        return Some(value);
    }
    if let Some(value) = matching_parameter(&original_header.params, &vector_header.params) {
        return Some(value);
    }
    if let Some(value) = original
        .params
        .iter()
        .position(|param| param.value == source)
        .and_then(|index| {
            let source = original.params.get(index)?;
            let target = transformed.params.get(index)?;
            (source.type_node == target.type_node).then_some(target.value)
        })
    {
        return Some(value);
    }

    let source_instruction = defining_instruction(original, source)?;
    let source_result = source_instruction
        .results
        .iter()
        .find(|result| result.value == source)?;
    vector_body.instructions.iter().find_map(|instruction| {
        let same_constant = match (&source_instruction.kind, &instruction.kind) {
            (
                KirInstructionKind::ConstInt { value: source },
                KirInstructionKind::ConstInt { value: target },
            )
            | (
                KirInstructionKind::ConstFloat { value: source },
                KirInstructionKind::ConstFloat { value: target },
            ) => source == target,
            _ => false,
        };
        if !same_constant {
            return None;
        }
        instruction
            .results
            .iter()
            .find(|result| result.type_node == source_result.type_node)
            .map(|result| result.value)
    })
}

fn independent_loop_local_constant(
    function: &crate::KirFunction,
    scalar_blocks: &[BlockId],
    value: ValueId,
) -> bool {
    function.blocks.iter().any(|block| {
        scalar_blocks.contains(&block.id)
            && block.instructions.iter().any(|instruction| {
                instruction
                    .results
                    .iter()
                    .any(|result| result.value == value)
                    && matches!(
                        instruction.kind,
                        KirInstructionKind::ConstInt { .. } | KirInstructionKind::ConstFloat { .. }
                    )
            })
    })
}

fn source_block(function: &crate::KirFunction, id: BlockId) -> Option<&crate::KirBlock> {
    function.blocks.iter().find(|block| block.id == id)
}

fn defining_instruction(function: &crate::KirFunction, value: ValueId) -> Option<&KirInstruction> {
    function
        .blocks
        .iter()
        .flat_map(|block| &block.instructions)
        .find(|instruction| {
            instruction
                .results
                .iter()
                .any(|result| result.value == value)
        })
}

fn defining_instruction_by_id(
    function: &crate::KirFunction,
    id: InstructionId,
) -> Option<&KirInstruction> {
    function
        .blocks
        .iter()
        .flat_map(|block| &block.instructions)
        .find(|instruction| instruction.id == id)
}

// A header parameter is not invariant merely because its first incoming value
// matches the plan. Every phi/copy path must retain that entry value. Stop at
// the preheader SSA value so a surrounding loop may legitimately change it
// between distinct invocations of this inner loop.
pub(crate) fn checked_loop_bound_is_invariant(
    function: &crate::KirFunction,
    preheader: BlockId,
    comparison_bound: ValueId,
    entry_bound: ValueId,
) -> bool {
    let dominators = compute_kir_dominators(function);
    let available_at_entry = function
        .params
        .iter()
        .any(|param| param.value == entry_bound)
        || function.blocks.iter().any(|block| {
            dominators.dominates(block.id, preheader)
                && (block.params.iter().any(|param| param.value == entry_bound)
                    || block.instructions.iter().any(|instruction| {
                        instruction
                            .results
                            .iter()
                            .any(|result| result.value == entry_bound)
                    }))
        });
    if available_at_entry {
        return forwards_from(function, comparison_bound, entry_bound);
    }
    if comparison_bound != entry_bound {
        return false;
    }
    let Some(instruction) = defining_instruction(function, comparison_bound) else {
        return false;
    };
    if instruction.memory.is_some()
        || instruction.effect.is_some()
        || !matches!(instruction.results.as_slice(), [result]
            if result.value == comparison_bound
                && result.type_node.as_scalar() == Some(&MirType::Primitive(MirPrimitiveTypeName::U32)))
    {
        return false;
    }
    match instruction.kind {
        KirInstructionKind::ConstInt { .. } => true,
        KirInstructionKind::SliceLen { slice } => {
            stable_invariant_descriptor_root(function, slice).is_some()
        }
        _ => false,
    }
}

fn entry_bound_matches(
    original: &crate::KirFunction,
    header: &crate::KirBlock,
    original_preheader: &crate::KirBlock,
    transformed_preheader: &crate::KirBlock,
    entry: &crate::KirEdge,
    source_bound: ValueId,
    trial_bound: ValueId,
) -> bool {
    if let Some(index) = header
        .params
        .iter()
        .position(|param| param.value == source_bound)
    {
        return entry.args.get(index) == Some(&trial_bound);
    }
    if original
        .params
        .iter()
        .any(|param| param.value == source_bound)
        || original_preheader
            .params
            .iter()
            .any(|param| param.value == source_bound)
        || original_preheader.instructions.iter().any(|instruction| {
            instruction
                .results
                .iter()
                .any(|result| result.value == source_bound)
        })
    {
        return source_bound == trial_bound;
    }
    let Some(source) = defining_instruction(original, source_bound) else {
        return false;
    };
    if let KirInstructionKind::SliceLen {
        slice: source_slice,
    } = &source.kind
    {
        if source.results.len() != 1 || source.memory.is_some() || source.effect.is_some() {
            return false;
        }
        let Some(source_root) = stable_invariant_descriptor_root(original, *source_slice) else {
            return false;
        };
        return transformed_preheader
            .instructions
            .iter()
            .any(|instruction| {
                instruction.results.iter().any(|result| {
                    result.value == trial_bound && result.type_node == source.results[0].type_node
                }) && instruction.memory.is_none()
                    && instruction.effect.is_none()
                    && match instruction.kind {
                        KirInstructionKind::SliceLen { slice } => {
                            slice == source_root
                                && original
                                    .params
                                    .iter()
                                    .any(|parameter| parameter.value == slice)
                        }
                        _ => false,
                    }
            });
    }
    let KirInstructionKind::ConstInt {
        value: source_value,
    } = &source.kind
    else {
        return false;
    };
    transformed_preheader
        .instructions
        .iter()
        .any(|instruction| {
            instruction.results.iter().any(|result| {
                result.value == trial_bound && result.type_node == source.results[0].type_node
            }) && matches!(
                &instruction.kind,
                KirInstructionKind::ConstInt { value } if value == source_value
            )
        })
}

pub(crate) fn stable_invariant_descriptor_root(
    function: &crate::KirFunction,
    value: ValueId,
) -> Option<ValueId> {
    let mut pending = vec![value];
    let mut visited = BTreeSet::new();
    let mut roots = BTreeSet::new();
    while let Some(value) = pending.pop() {
        if function.params.iter().any(|param| param.value == value) {
            roots.insert(value);
            continue;
        }
        if !visited.insert(value) {
            continue;
        }
        if let Some((block_id, index)) = function.blocks.iter().find_map(|block| {
            block
                .params
                .iter()
                .position(|param| param.value == value)
                .map(|index| (block.id, index))
        }) {
            let mut incoming_count = 0_usize;
            for predecessor in &function.blocks {
                let edges = match &predecessor.terminator {
                    KirTerminator::Jump { edge } => vec![edge],
                    KirTerminator::Branch {
                        then_edge,
                        else_edge,
                        ..
                    } => vec![then_edge, else_edge],
                    KirTerminator::Return { .. } => Vec::new(),
                };
                for edge in edges.into_iter().filter(|edge| edge.target == block_id) {
                    incoming_count = incoming_count.saturating_add(1);
                    pending.push(*edge.args.get(index)?);
                }
            }
            if incoming_count == 0 {
                return None;
            }
        } else if let Some(KirInstruction {
            kind: KirInstructionKind::Copy { value },
            ..
        }) = defining_instruction(function, value)
        {
            pending.push(*value);
        } else {
            return None;
        }
    }
    (roots.len() == 1).then(|| *roots.first().expect("one descriptor root"))
}

fn checked_vector_descriptor_root(
    function: &crate::KirFunction,
    preheader: BlockId,
    value: ValueId,
) -> Option<ValueId> {
    if let Some(root) = stable_invariant_descriptor_root(function, value) {
        return Some(root);
    }

    let dominators = compute_kir_dominators(function);
    let mut pending = vec![value];
    let mut visited = BTreeSet::new();
    let mut roots = BTreeSet::new();
    while let Some(value) = pending.pop() {
        if function.params.iter().any(|param| param.value == value) {
            roots.insert(value);
            continue;
        }
        if !visited.insert(value) {
            continue;
        }
        if let Some((block_id, index)) = function.blocks.iter().find_map(|block| {
            block
                .params
                .iter()
                .position(|param| param.value == value)
                .map(|index| (block.id, index))
        }) {
            if dominators.dominates(block_id, preheader) {
                roots.insert(value);
                continue;
            }
            let mut incoming_count = 0_usize;
            for predecessor in &function.blocks {
                let edges = match &predecessor.terminator {
                    KirTerminator::Jump { edge } => vec![edge],
                    KirTerminator::Branch {
                        then_edge,
                        else_edge,
                        ..
                    } => vec![then_edge, else_edge],
                    KirTerminator::Return { .. } => Vec::new(),
                };
                for edge in edges.into_iter().filter(|edge| edge.target == block_id) {
                    incoming_count = incoming_count.saturating_add(1);
                    pending.push(*edge.args.get(index)?);
                }
            }
            if incoming_count == 0 {
                return None;
            }
        } else if let Some(KirInstruction {
            kind: KirInstructionKind::Copy { value },
            ..
        }) = defining_instruction(function, value)
        {
            pending.push(*value);
        } else {
            return None;
        }
    }
    (roots.len() == 1).then(|| *roots.first().expect("one descriptor root"))
}

fn integer_constant(function: &crate::KirFunction, value: ValueId) -> Option<i128> {
    let KirInstructionKind::ConstInt { value } = &defining_instruction(function, value)?.kind
    else {
        return None;
    };
    value.parse().ok()
}

fn entry_value(
    header: &crate::KirBlock,
    entry: &crate::KirEdge,
    value: ValueId,
) -> Option<ValueId> {
    header
        .params
        .iter()
        .position(|param| param.value == value)
        .and_then(|index| entry.args.get(index).copied())
        .or(Some(value))
}

fn successor_ids(terminator: &KirTerminator) -> Vec<BlockId> {
    match terminator {
        KirTerminator::Return { .. } => Vec::new(),
        KirTerminator::Jump { edge } => vec![edge.target],
        KirTerminator::Branch {
            then_edge,
            else_edge,
            ..
        } => vec![then_edge.target, else_edge.target],
    }
}

fn incoming_values(function: &crate::KirFunction, target: BlockId, index: usize) -> Vec<ValueId> {
    function
        .blocks
        .iter()
        .flat_map(|block| match &block.terminator {
            KirTerminator::Return { .. } => Vec::new(),
            KirTerminator::Jump { edge } => vec![edge],
            KirTerminator::Branch {
                then_edge,
                else_edge,
                ..
            } => vec![then_edge, else_edge],
        })
        .filter(|edge| edge.target == target)
        .filter_map(|edge| edge.args.get(index).copied())
        .collect()
}

pub(crate) fn forwards_from(
    function: &crate::KirFunction,
    value: ValueId,
    origin: ValueId,
) -> bool {
    let mut pending = vec![value];
    let mut visited = BTreeSet::new();
    let mut leaves = BTreeSet::new();
    while let Some(value) = pending.pop() {
        if value == origin {
            leaves.insert(value);
            continue;
        }
        if !visited.insert(value) {
            continue;
        }
        if let Some((block, index)) = function.blocks.iter().find_map(|block| {
            block
                .params
                .iter()
                .position(|param| param.value == value)
                .map(|index| (block.id, index))
        }) {
            let incoming = incoming_values(function, block, index);
            if incoming.is_empty() {
                return false;
            }
            pending.extend(incoming);
        } else if let Some(KirInstruction {
            kind: KirInstructionKind::Copy { value },
            ..
        }) = defining_instruction(function, value)
        {
            pending.push(*value);
        } else {
            leaves.insert(value);
        }
    }
    leaves == BTreeSet::from([origin])
}

fn ordered_region_pair(
    left: MemoryRegionId,
    right: MemoryRegionId,
) -> (MemoryRegionId, MemoryRegionId) {
    if left <= right {
        (left, right)
    } else {
        (right, left)
    }
}

fn original_header_body_induction_index(
    original: &crate::KirFunction,
    candidate: &CheckedVectorSource,
    body: &crate::KirBlock,
) -> Result<usize, String> {
    let header = original
        .blocks
        .iter()
        .find(|block| block.id == candidate.header)
        .ok_or_else(|| "vector source header is missing".to_string())?;
    let KirTerminator::Branch { then_edge, .. } = &header.terminator else {
        return Err("vector source header is not a branch".to_string());
    };
    let index = then_edge
        .args
        .iter()
        .position(|value| *value == candidate.induction)
        .ok_or_else(|| "vector source body induction edge is missing".to_string())?;
    if body.params.get(index).is_none() {
        return Err("vector source body induction parameter is missing".to_string());
    }
    Ok(index)
}

fn independently_dead_wasm_scalar_instructions(
    function: &crate::KirFunction,
    scalar_blocks: &[BlockId],
) -> BTreeSet<InstructionId> {
    let blocks = function
        .blocks
        .iter()
        .filter(|block| scalar_blocks.contains(&block.id))
        .collect::<Vec<_>>();
    let max_instructions = crate::optimizer::analysis::MAX_WASM_AFFINE_LIVENESS_INSTRUCTIONS;
    let max_values = crate::optimizer::analysis::MAX_WASM_AFFINE_LIVENESS_VALUES;
    let max_steps = crate::optimizer::analysis::MAX_WASM_AFFINE_LIVENESS_STEPS;
    if blocks.iter().any(|block| {
        block.instructions.len() > max_instructions
            || block.params.len() > max_values
            || block.instructions.iter().any(|instruction| {
                matches!(
                    instruction.kind,
                    KirInstructionKind::Call { .. } | KirInstructionKind::RuntimeCall { .. }
                )
            })
    }) {
        return BTreeSet::new();
    }
    let definitions = blocks
        .iter()
        .flat_map(|block| &block.instructions)
        .flat_map(|instruction| {
            instruction
                .results
                .iter()
                .map(move |result| (result.value, instruction))
        })
        .collect::<BTreeMap<_, _>>();
    if definitions.len() > max_values {
        return BTreeSet::new();
    }
    let mut live_instructions = BTreeSet::new();
    let mut pending_values = Vec::new();
    let mut work_steps = 0_usize;
    let mut exhausted = false;
    for instruction in blocks.iter().flat_map(|block| &block.instructions) {
        if instruction.memory.is_some() || instruction.effect.is_some() {
            if !matches!(
                instruction.kind,
                KirInstructionKind::Load { .. } | KirInstructionKind::Store { .. }
            ) {
                return BTreeSet::new();
            }
            live_instructions.insert(instruction.id);
            crate::optimizer::analysis::visit_instruction_uses(instruction, &mut |value| {
                work_steps = work_steps.saturating_add(1);
                if work_steps > max_steps || pending_values.len() >= max_values {
                    exhausted = true;
                } else {
                    pending_values.push(value);
                }
            });
        }
    }
    if exhausted {
        return BTreeSet::new();
    }
    let terminator_values = blocks
        .iter()
        .map(|block| match &block.terminator {
            KirTerminator::Return { value, .. } => value.iter().count(),
            KirTerminator::Jump { edge } => edge.args.len(),
            KirTerminator::Branch {
                then_edge,
                else_edge,
                ..
            } => 1_usize
                .saturating_add(then_edge.args.len())
                .saturating_add(else_edge.args.len()),
        })
        .fold(0_usize, usize::saturating_add);
    if terminator_values > max_values {
        return BTreeSet::new();
    }
    for block in &blocks {
        match &block.terminator {
            KirTerminator::Return { value, .. } => {
                pending_values.extend(value.iter().copied());
            }
            KirTerminator::Jump { edge } => pending_values.extend(edge.args.iter().copied()),
            KirTerminator::Branch {
                condition,
                then_edge,
                else_edge,
            } => {
                pending_values.push(*condition);
                pending_values.extend(then_edge.args.iter().copied());
                pending_values.extend(else_edge.args.iter().copied());
            }
        }
    }
    if pending_values.len() > max_values {
        return BTreeSet::new();
    }
    while let Some(value) = pending_values.pop() {
        work_steps = work_steps.saturating_add(1);
        if work_steps > max_steps {
            return BTreeSet::new();
        }
        let Some(instruction) = definitions.get(&value).copied() else {
            continue;
        };
        if live_instructions.insert(instruction.id) {
            crate::optimizer::analysis::visit_instruction_uses(instruction, &mut |operand| {
                work_steps = work_steps.saturating_add(1);
                if work_steps > max_steps || pending_values.len() >= max_values {
                    exhausted = true;
                } else {
                    pending_values.push(operand);
                }
            });
            if exhausted {
                return BTreeSet::new();
            }
        }
    }
    blocks
        .iter()
        .flat_map(|block| &block.instructions)
        .filter(|instruction| {
            !live_instructions.contains(&instruction.id)
                && instruction.memory.is_none()
                && instruction.effect.is_none()
                && !instruction.results.is_empty()
                && instruction.results.iter().all(|result| {
                    matches!(
                        result.type_node.as_scalar(),
                        Some(MirType::Primitive(
                            MirPrimitiveTypeName::U32 | MirPrimitiveTypeName::Bool
                        ))
                    )
                })
                && matches!(
                    instruction.kind,
                    KirInstructionKind::ConstInt { .. }
                        | KirInstructionKind::ConstBool { .. }
                        | KirInstructionKind::Copy { .. }
                        | KirInstructionKind::Compare { .. }
                        | KirInstructionKind::Binary {
                            op: MirBinaryOp::Add | MirBinaryOp::Sub | MirBinaryOp::Mul,
                            semantics: crate::KirArithmeticSemantics::Modular,
                            ..
                        }
                )
        })
        .map(|instruction| instruction.id)
        .collect()
}

// This checker reconstructs address evidence from the original CFG. It never
// consumes the discovery pass's affine summary as a correctness premise.
#[allow(clippy::too_many_arguments)]
fn reconstruct_wasm_affine_addresses(
    function: &crate::KirFunction,
    preheader: BlockId,
    header: BlockId,
    body: BlockId,
    body_induction: ValueId,
    induction: ValueId,
    bound: ValueId,
    plan: &VectorizationPlan,
) -> Result<CheckedWasmAffine, TransactionCheckError> {
    reconstruct_guarded_span_affine(
        function,
        preheader,
        header,
        body,
        body_induction,
        induction,
        bound,
        plan,
    )
}

#[allow(clippy::too_many_arguments)]
fn reconstruct_guarded_span_affine(
    function: &crate::KirFunction,
    preheader: BlockId,
    header: BlockId,
    body: BlockId,
    body_induction: ValueId,
    induction: ValueId,
    bound: ValueId,
    plan: &VectorizationPlan,
) -> Result<CheckedWasmAffine, TransactionCheckError> {
    let error = TransactionCheckError::compiler;
    let ranges = plan
        .predicates
        .iter()
        .filter_map(|predicate| match predicate {
            crate::VectorPredicate::WasmSliceRange { requirement, .. } => Some(*requirement),
            _ => None,
        })
        .collect::<Vec<_>>();
    let thresholds = plan
        .predicates
        .iter()
        .filter_map(|predicate| match predicate {
            crate::VectorPredicate::TripThreshold {
                trip_count,
                minimum,
                ..
            } => Some((*trip_count, *minimum)),
            _ => None,
        })
        .collect::<Vec<_>>();
    let range_set = ranges.iter().copied().collect::<BTreeSet<_>>();
    let alias_count = plan
        .predicates
        .iter()
        .filter(|predicate| matches!(predicate, crate::VectorPredicate::AddressNonOverlap { .. }))
        .count();
    let [(threshold_bound, minimum_trip)] = thresholds.as_slice() else {
        return Err(error("guarded affine plan needs one loop threshold"));
    };
    if *threshold_bound != bound
        || ranges.len() != range_set.len()
        || ranges.is_empty()
        || ranges.len() > 3
        || plan.predicates.len() != ranges.len() + 1 + alias_count
    {
        return Err(error(
            "guarded affine plan exceeds its exact predicate budget",
        ));
    }
    let coverage = crate::verify_guarded_span_coverage(
        function,
        preheader,
        header,
        body,
        induction,
        body_induction,
        bound,
        *minimum_trip,
        &ranges,
    )
    .map_err(TransactionCheckError::compiler)?;
    if coverage.ranges != range_set
        || coverage.accesses.is_empty()
        || coverage.accesses.len() > 128
        || coverage.setup.len() > 128
        || coverage.coverage.keys().copied().collect::<BTreeSet<_>>()
            != coverage.accesses.keys().copied().collect()
    {
        return Err(error("guarded affine coverage is incomplete or unbounded"));
    }
    let mut addresses = BTreeMap::new();
    for (instruction_id, access) in &coverage.accesses {
        let instruction = defining_instruction_by_id(function, *instruction_id)
            .ok_or_else(|| error("guarded affine source access is missing"))?;
        let (kind, place) = match &instruction.kind {
            KirInstructionKind::Load { place } => {
                (crate::VectorMemoryAccessKind::Read, place.as_ref())
            }
            KirInstructionKind::Store { place, .. } => {
                (crate::VectorMemoryAccessKind::Write, place.as_ref())
            }
            _ => return Err(error("guarded affine identity is not a memory access")),
        };
        let crate::KirPlace::SliceIndex { region, .. } = place else {
            return Err(error("guarded affine source is not a slice access"));
        };
        if access.instruction != *instruction_id
            || access.region != *region
            || access.access != kind
            || memory_lane_and_bytes(instruction) != Some((KirLaneType::F64, 8))
        {
            return Err(error(
                "guarded affine source type, region or access mode differs",
            ));
        }
        let address = if access.contiguous {
            CheckedWasmAddress::Contiguous(access.origin)
        } else {
            CheckedWasmAddress::Broadcast(access.origin.unwrap_or(access.index))
        };
        if addresses.insert(*instruction_id, address).is_some() {
            return Err(error("guarded affine source identity is duplicated"));
        }
    }
    Ok(CheckedWasmAffine {
        no_wrap_accesses: coverage.coverage.keys().copied().collect(),
        addresses,
        setup: coverage.setup,
        ranges: range_set,
        shared_broadcasts: BTreeSet::new(),
        dead_pure_instructions: independently_dead_wasm_scalar_instructions(function, &[body]),
    })
}

#[allow(clippy::too_many_arguments)]
fn independently_rebuild_affine_accesses(
    pre_state: &KirVerifiedProgramState,
    function: &crate::KirFunction,
    preheader: BlockId,
    header: BlockId,
    body: BlockId,
    body_induction: ValueId,
    induction: ValueId,
    bound: ValueId,
    affine: &CheckedWasmAffine,
) -> Result<Vec<crate::AffineMemoryAccess>, TransactionCheckError> {
    let malformed = |message: &str| TransactionCheckError::compiler(message);
    let source_body = source_block(function, body)
        .ok_or_else(|| malformed("affine descriptor source body is missing"))?;
    let regions = crate::optimizer::analysis::analyze_regions(
        function,
        pre_state
            .contract_facts()
            .map(crate::ContractFactSet::facts),
    )
    .map_err(|error| TransactionCheckError::compiler(error.message))?;
    let mut accesses = Vec::new();
    for (instruction_order, instruction) in source_body.instructions.iter().enumerate() {
        let (kind, place) = match &instruction.kind {
            KirInstructionKind::Load { place } => {
                (crate::LoopMemoryAccessKind::Read, place.as_ref())
            }
            KirInstructionKind::Store { place, .. } => {
                (crate::LoopMemoryAccessKind::Write, place.as_ref())
            }
            _ => continue,
        };
        let crate::KirPlace::SliceIndex {
            slice,
            index,
            type_node,
            region: source_region,
        } = place
        else {
            return Err(malformed("affine normalized access is not a slice index"));
        };
        if type_node != &MirType::Primitive(MirPrimitiveTypeName::F64) {
            return Err(malformed("affine normalized access is not f64"));
        }
        checked_affine_invariant(function, preheader, header, body, *slice)
            .ok_or_else(|| malformed("affine normalized slice is not invariant"))?;
        let address = affine
            .addresses
            .get(&instruction.id)
            .ok_or_else(|| malformed("affine normalized address is missing"))?;
        let (affine_index, coefficient, invariant_offset, arithmetic) = match address {
            CheckedWasmAddress::Contiguous(None) => {
                if !forwards_from(function, *index, body_induction)
                    && !forwards_from(function, *index, induction)
                {
                    return Err(malformed("contiguous source is not its induction value"));
                }
                (
                    crate::AffineForm::variable(induction),
                    BigInt::from(1),
                    None,
                    crate::optimizer::analysis::AffineArithmetic::Mathematical,
                )
            }
            CheckedWasmAddress::Contiguous(Some(offset)) => {
                let form = crate::AffineForm::variable(induction)
                    .add(&crate::AffineForm::variable(*offset));
                (
                    form,
                    BigInt::from(1),
                    Some(*offset),
                    crate::optimizer::analysis::AffineArithmetic::MayWrap,
                )
            }
            CheckedWasmAddress::Broadcast(invariant) => {
                if kind != crate::LoopMemoryAccessKind::Read {
                    return Err(malformed("broadcast store appeared in affine source"));
                }
                let constant = integer_constant(function, *index);
                let (form, invariant_offset) = constant.map_or_else(
                    || (crate::AffineForm::variable(*invariant), Some(*invariant)),
                    |constant| (crate::AffineForm::integer(BigInt::from(constant)), None),
                );
                (
                    form,
                    BigInt::from(0),
                    invariant_offset,
                    crate::optimizer::analysis::AffineArithmetic::Mathematical,
                )
            }
        };
        let region = regions
            .descriptor(*source_region)
            .map_or(*source_region, |descriptor| descriptor.root);
        let instruction_order = u32::try_from(instruction_order)
            .map_err(|_| malformed("affine source order exceeds the descriptor range"))?;
        let interval = regions
            .descriptor(*source_region)
            .and_then(|descriptor| descriptor.byte_interval.clone());
        accesses.push(crate::AffineMemoryAccess {
            instruction: instruction.id,
            block: source_body.id,
            instruction_order,
            kind,
            source_region: *source_region,
            region,
            base: *slice,
            slice_base: true,
            induction,
            trip_start: BigInt::from(0),
            induction_step: BigInt::from(1),
            trip_bound: bound,
            affine_index,
            arithmetic,
            index_no_wrap: matches!(
                address,
                CheckedWasmAddress::Contiguous(None) | CheckedWasmAddress::Broadcast(_)
            ),
            legacy_projection_exact: true,
            coefficient,
            invariant_offset,
            bias: BigInt::from(0),
            element_type: type_node.clone(),
            element_bytes: 8,
            base_alignment: 8,
            known_alignment: 8,
            slice_interval: interval,
            unit_stride: matches!(address, CheckedWasmAddress::Contiguous(_)),
            vector_group_eligible: matches!(address, CheckedWasmAddress::Contiguous(_)),
        });
    }
    if accesses.is_empty() || accesses.len() > 128 {
        return Err(malformed("affine access pair budget is exceeded"));
    }
    accesses.sort_by_key(|access| access.instruction);
    Ok(accesses)
}

fn independently_check_affine_dependences(
    pre_state: &KirVerifiedProgramState,
    function: &crate::KirFunction,
    preheader: BlockId,
    accesses: &[crate::AffineMemoryAccess],
    affine: &CheckedWasmAffine,
    required_pairs: &BTreeSet<(MemoryRegionId, MemoryRegionId)>,
) -> Result<BTreeSet<InstructionId>, TransactionCheckError> {
    let malformed = |message: &str| TransactionCheckError::compiler(message);
    let regions = crate::optimizer::analysis::analyze_regions(
        function,
        pre_state
            .contract_facts()
            .map(crate::ContractFactSet::facts),
    )
    .map_err(|error| TransactionCheckError::compiler(error.message))?;
    let dominators = compute_kir_dominators(function);
    let no_wrap =
        |access: &crate::AffineMemoryAccess| affine.no_wrap_accesses.contains(&access.instruction);
    let wrap_facts = |left: &crate::AffineMemoryAccess, right: &crate::AffineMemoryAccess| {
        let mut facts = crate::DependenceWrapFacts::from_accesses(left, right);
        if no_wrap(left) {
            facts.left = crate::IndexWrapProof::ProvenNoWrap;
        }
        if no_wrap(right) {
            facts.right = crate::IndexWrapProof::ProvenNoWrap;
        }
        facts
    };
    for write in accesses
        .iter()
        .filter(|access| access.kind == crate::LoopMemoryAccessKind::Write)
    {
        if !crate::optimizer::vector_verify_common::memory_dependence_is_safe(
            &crate::optimizer::vector_verify_common::query_memory_access_pair(
                write,
                write,
                crate::AliasKind::MustAlias,
                wrap_facts(write, write),
            ),
        ) {
            return Err(malformed("affine write is not independently injective"));
        }
    }
    let mut shared_broadcasts = BTreeSet::new();
    for (left_index, left) in accesses.iter().enumerate() {
        for right in accesses.iter().skip(left_index + 1) {
            if left.kind == crate::LoopMemoryAccessKind::Read
                && right.kind == crate::LoopMemoryAccessKind::Read
            {
                continue;
            }
            let alias = if left.region == right.region {
                crate::AliasKind::MustAlias
            } else {
                crate::optimizer::analysis::query_alias(&regions, left.region, right.region).kind
            };
            let alias_has_static_fact = alias != crate::AliasKind::NoAlias
                || crate::optimizer::vector_verify_common::noalias_available_at(
                    pre_state,
                    function,
                    preheader,
                    left.base,
                    right.base,
                    &dominators,
                );
            if !alias_has_static_fact {
                return Err(malformed(
                    "affine write alias freedom or NoAlias evidence is missing",
                ));
            }
            let runtime_guarded = alias == crate::AliasKind::MayAlias
                && required_pairs.contains(&ordered_region_pair(left.region, right.region));
            let checked_alias = if runtime_guarded {
                crate::AliasKind::NoAlias
            } else {
                alias
            };
            let result = crate::optimizer::vector_verify_common::query_memory_access_pair(
                left,
                right,
                checked_alias,
                wrap_facts(left, right),
            );
            if !crate::optimizer::vector_verify_common::memory_dependence_is_safe(&result) {
                return Err(malformed(
                    "affine source has an unknown or loop-carried memory dependence",
                ));
            }
            for (candidate, peer) in [(left, right), (right, left)] {
                if !matches!(
                    affine.addresses.get(&candidate.instruction),
                    Some(CheckedWasmAddress::Broadcast(_))
                ) || peer.kind != crate::LoopMemoryAccessKind::Write
                {
                    continue;
                }
                if checked_alias != crate::AliasKind::NoAlias
                    || result.dependences.iter().any(|dependence| {
                        dependence.relation != crate::DependenceRelation::Independent
                    })
                {
                    return Err(malformed(
                        "invariant broadcast is not noalias with every write",
                    ));
                }
                shared_broadcasts.insert(candidate.instruction);
            }
        }
    }
    let all_broadcasts = affine
        .addresses
        .iter()
        .filter_map(|(instruction, address)| {
            matches!(address, CheckedWasmAddress::Broadcast(_)).then_some(*instruction)
        })
        .collect::<BTreeSet<_>>();
    if shared_broadcasts != all_broadcasts {
        return Err(malformed(
            "invariant broadcast is not independent of every write",
        ));
    }
    Ok(shared_broadcasts)
}

fn checked_affine_invariant(
    function: &crate::KirFunction,
    preheader: BlockId,
    header: BlockId,
    body: BlockId,
    value: ValueId,
) -> Option<ValueId> {
    let dominators = compute_kir_dominators(function);
    let mut pending = vec![value];
    let mut seen = BTreeSet::new();
    let mut roots = BTreeSet::new();
    while let Some(value) = pending.pop() {
        if !seen.insert(value) {
            continue;
        }
        if function.params.iter().any(|param| param.value == value) {
            roots.insert(value);
            continue;
        }
        let mut found = false;
        for block in &function.blocks {
            if let Some(instruction) = block.instructions.iter().find(|instruction| {
                instruction
                    .results
                    .iter()
                    .any(|result| result.value == value)
            }) {
                found = true;
                if let KirInstructionKind::Copy { value } = instruction.kind {
                    pending.push(value);
                } else if block.id != header
                    && block.id != body
                    && dominators.dominates(block.id, preheader)
                {
                    roots.insert(value);
                } else {
                    return None;
                }
                break;
            }
            if let Some(index) = block.params.iter().position(|param| param.value == value) {
                found = true;
                if block.id == header || block.id == body {
                    let incoming = incoming_values(function, block.id, index);
                    if incoming.is_empty() {
                        return None;
                    }
                    pending.extend(incoming);
                } else if dominators.dominates(block.id, preheader) {
                    roots.insert(value);
                } else {
                    return None;
                }
                break;
            }
        }
        if !found {
            return None;
        }
    }
    if roots.len() == 1 {
        roots.into_iter().next()
    } else {
        None
    }
}

#[allow(clippy::too_many_arguments)]
fn check_wasm_affine_predicates(
    function: &crate::KirFunction,
    preheader: &crate::KirBlock,
    condition: ValueId,
    bound: ValueId,
    candidate: &CheckedVectorSource,
    affine: &CheckedWasmAffine,
    plan: &VectorizationPlan,
) -> Result<(), TransactionCheckError> {
    let error = TransactionCheckError::compiler;
    let emitted = preheader
        .instructions
        .iter()
        .filter(|instruction| {
            matches!(
                instruction.kind,
                KirInstructionKind::VersionPredicate { .. }
            )
        })
        .collect::<Vec<_>>();
    let [instruction] = emitted.as_slice() else {
        return Err(error(
            "affine preheader requires one exact combined range and alias predicate",
        ));
    };
    let KirInstructionKind::VersionPredicate { predicate } = &instruction.kind else {
        unreachable!()
    };
    let expected_alias_count = candidate
        .version_predicate
        .as_ref()
        .map_or(0, |predicate| predicate.conjuncts.len());
    let planned_alias_count = plan
        .predicates
        .iter()
        .filter(|predicate| matches!(predicate, crate::VectorPredicate::AddressNonOverlap { .. }))
        .count();
    if instruction.memory.is_some()
        || instruction.effect.is_some()
        || instruction.results.len() != 1
        || instruction.results[0].value != condition
        || instruction.results[0].type_node.as_scalar()
            != Some(&MirType::Primitive(MirPrimitiveTypeName::Bool))
        || predicate.address_bits != 32
        || predicate.conjuncts.len() != affine.ranges.len() + expected_alias_count + 1
        || planned_alias_count != expected_alias_count
        || plan.predicates.len() != affine.ranges.len() + expected_alias_count + 1
        || plan.predicates.iter().any(|planned| {
            matches!(
                planned,
                crate::VectorPredicate::AddressNonOverlap { bytes, .. }
                    if *bytes != candidate.bound
            )
        })
    {
        return Err(error(
            "affine predicate is not a pure closed wasm32 range and alias guard",
        ));
    }
    let mut actual = BTreeSet::new();
    let mut actual_intervals = Vec::new();
    let mut thresholds = 0;
    for conjunct in &predicate.conjuncts {
        match conjunct {
            crate::KirVersionPredicateConjunct::TripThreshold { value, minimum }
                if *value == bound && *minimum == candidate.minimum_trip =>
            {
                thresholds += 1
            }
            crate::KirVersionPredicateConjunct::WasmSliceRange {
                slice,
                start,
                count,
                element_bytes,
            } => {
                let matching = affine.ranges.iter().find(|range| {
                    range.slice == *slice
                        && range.element_bytes == *element_bytes
                        && range.start.map_or_else(
                            || integer_constant(function, *start) == Some(0),
                            |value| value == *start,
                        )
                        && match range.count {
                            crate::WasmRangeCount::TripBound(_) => *count == bound,
                            crate::WasmRangeCount::Invariant(value) => *count == value,
                            crate::WasmRangeCount::ScaledInvariant { value, scale } => {
                                scale > 0 && preheader.instructions.iter().any(|setup|{
                                    setup.results.len()==1&&setup.results[0].value==*count
                                        &&setup.results[0].type_node.as_scalar()==Some(&MirType::Primitive(MirPrimitiveTypeName::U32))
                                        &&setup.memory.is_none()&&setup.effect.is_none()
                                        &&matches!(setup.kind,KirInstructionKind::Binary{op:MirBinaryOp::Mul,left,right,semantics:crate::KirArithmeticSemantics::Modular}
                                            if left==value&&integer_constant(function,right)==Some(i128::from(scale)))
                                })
                            },
                            crate::WasmRangeCount::One => {
                                integer_constant(function, *count) == Some(1)
                            }
                        }
                });
                if matching.is_none_or(|range| !actual.insert(*range)) {
                    return Err(error(
                        "affine emitted range does not match its source footprint",
                    ));
                }
            }
            crate::KirVersionPredicateConjunct::AddressIntervalsDisjoint {
                left,
                left_count,
                left_element_bytes,
                right,
                right_count,
                right_element_bytes,
            } => {
                if *left_count != bound || *right_count != bound {
                    return Err(error(
                        "affine alias interval count differs from its trip bound",
                    ));
                }
                actual_intervals.push(canonical_interval_key(
                    *left,
                    *left_element_bytes,
                    *right,
                    *right_element_bytes,
                ));
            }
            _ => {
                return Err(error(
                    "affine predicate has an unsupported or false conjunct",
                ));
            }
        }
    }
    let thresholds_planned = plan
        .predicates
        .iter()
        .filter_map(|predicate| match predicate {
            crate::VectorPredicate::TripThreshold {
                trip_count,
                minimum,
                ..
            } => Some((*trip_count, *minimum)),
            _ => None,
        })
        .collect::<Vec<_>>();
    let mut expected_intervals = candidate
        .version_predicate
        .as_ref()
        .into_iter()
        .flat_map(|predicate| predicate.conjuncts.iter())
        .map(|conjunct| match conjunct {
            CheckedVersionConjunct::AddressIntervalsDisjoint {
                left,
                left_element_bytes,
                right,
                right_element_bytes,
            } => canonical_interval_key(*left, *left_element_bytes, *right, *right_element_bytes),
        })
        .collect::<Vec<_>>();
    actual_intervals.sort_unstable();
    expected_intervals.sort_unstable();
    if thresholds != 1
        || actual != affine.ranges
        || actual_intervals != expected_intervals
        || thresholds_planned != [(candidate.bound, candidate.minimum_trip)]
    {
        return Err(error("affine trip threshold or range set is incomplete"));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn check_wasm_affine_emission(
    original: &crate::KirFunction,
    transformed: &crate::KirFunction,
    candidate: &CheckedVectorSource,
    affine: &CheckedWasmAffine,
    source_header: &crate::KirBlock,
    source_body: &crate::KirBlock,
    header: &crate::KirBlock,
    body: &crate::KirBlock,
    body_edge: &crate::KirEdge,
    epilogue: &crate::KirEdge,
    preheader_before: &crate::KirBlock,
    preheader: &crate::KirBlock,
    bound: ValueId,
    plan: &VectorizationPlan,
) -> Result<(), TransactionCheckError> {
    let error = TransactionCheckError::compiler;
    let scalar_u32 = KirValueType::Scalar(MirType::Primitive(MirPrimitiveTypeName::U32));
    let vector_type = KirValueType::FixedVector {
        lane: KirLaneType::F64,
        lanes: 2,
    };
    let KirTerminator::Branch {
        then_edge: source_body_edge,
        ..
    } = &source_header.terminator
    else {
        return Err(error("affine source header is not a branch"));
    };
    let KirTerminator::Jump {
        edge: source_backedge,
    } = &source_body.terminator
    else {
        return Err(error("affine source backedge is missing"));
    };
    let KirTerminator::Jump { edge: backedge } = &body.terminator else {
        return Err(error("affine vector backedge is missing"));
    };
    if transformed.blocks.len() != original.blocks.len() + 2
        || header.params.len() != source_header.params.len()
        || body.params.len() != source_body.params.len()
        || header.memory_params.len() != source_header.memory_params.len()
        || !body.memory_params.is_empty()
        || !body_edge.memory_args.is_empty()
        || source_header
            .instructions
            .iter()
            .any(|instruction| instruction.memory.is_some() || instruction.effect.is_some())
    {
        return Err(error("affine loop block or parameter partition is false"));
    }
    for block in &original.blocks {
        for target in successor_ids(&block.terminator) {
            if (target == source_header.id
                && block.id != preheader_before.id
                && block.id != source_body.id)
                || (target == source_body.id && block.id != source_header.id)
            {
                return Err(error("affine scalar loop has an unaccounted entry edge"));
            }
        }
    }
    let mut values = BTreeMap::new();
    for (source, emitted) in source_header
        .params
        .iter()
        .zip(&header.params)
        .chain(source_body.params.iter().zip(&body.params))
    {
        if source.type_node != emitted.type_node {
            return Err(error("affine cloned scalar parameter type differs"));
        }
        values.insert(source.value, (emitted.value, false));
    }
    let mapped_scalar = |value, values: &BTreeMap<ValueId, (ValueId, bool)>| {
        values.get(&value).copied().unwrap_or((value, false))
    };
    if source_body_edge
        .args
        .iter()
        .map(|value| mapped_scalar(*value, &values).0)
        .collect::<Vec<_>>()
        != body_edge.args
        || epilogue.args
            != header
                .params
                .iter()
                .map(|param| param.value)
                .collect::<Vec<_>>()
        || epilogue.memory_args
            != header
                .memory_params
                .iter()
                .map(|param| param.version)
                .collect::<Vec<_>>()
    {
        return Err(error(
            "affine vector body or scalar tail edge changed carried state",
        ));
    }
    let mut memories = BTreeMap::new();
    for (source, emitted) in source_header
        .memory_params
        .iter()
        .zip(&header.memory_params)
    {
        if source.region != emitted.region {
            return Err(error("affine header MemorySSA region differs"));
        }
        memories.insert(source.version, emitted.version);
    }
    for (param, argument) in source_body
        .memory_params
        .iter()
        .zip(&source_body_edge.memory_args)
    {
        let version = memories
            .get(argument)
            .copied()
            .ok_or_else(|| error("affine body memory does not originate at header"))?;
        memories.insert(param.version, version);
    }
    let induction_index = source_header
        .params
        .iter()
        .position(|param| param.value == candidate.induction)
        .ok_or_else(|| error("affine induction parameter is missing"))?;
    let updated = *source_backedge
        .args
        .get(induction_index)
        .ok_or_else(|| error("affine induction backedge is missing"))?;
    let update = defining_instruction(original, updated)
        .ok_or_else(|| error("affine induction update is missing"))?;
    let body_iv = *source_body
        .params
        .get(
            original_header_body_induction_index(original, candidate, source_body)
                .map_err(TransactionCheckError::compiler)?,
        )
        .map(|param| &param.value)
        .ok_or_else(|| error("affine body induction is missing"))?;
    let mut cursor = 0;
    let mut splats = BTreeMap::new();
    let mut previous_effect = None;
    let mut endpoints = BTreeSet::new();
    for source in &source_body.instructions {
        if affine.dead_pure_instructions.contains(&source.id) {
            continue;
        }
        if let KirInstructionKind::Copy { value } = source.kind {
            let source_result = checked_single_result(source, None)?;
            values.insert(source_result, mapped_scalar(value, &values));
            continue;
        }
        if matches!(source.kind, KirInstructionKind::ConstInt { .. }) && source.results.len() == 1 {
            let value = source.results[0].value;
            let users = original
                .blocks
                .iter()
                .flat_map(|block| &block.instructions)
                .filter(|instruction| {
                    let mut used = false;
                    super::analysis::visit_instruction_uses(instruction, &mut |operand| {
                        used |= operand == value;
                    });
                    used
                })
                .map(|instruction| instruction.id)
                .collect::<BTreeSet<_>>();
            if users == BTreeSet::from([update.id]) {
                continue;
            }
        }
        if source.id == update.id {
            let stride = body
                .instructions
                .get(cursor)
                .ok_or_else(|| error("affine vector stride is missing"))?;
            cursor += 1;
            let stride_value = checked_single_result(stride, Some(&scalar_u32))?;
            if stride.memory.is_some()
                || stride.effect.is_some()
                || !matches!(&stride.kind, KirInstructionKind::ConstInt { value } if value == "2")
            {
                return Err(error("affine vector stride is not exact u32 two"));
            }
            let emitted = body
                .instructions
                .get(cursor)
                .ok_or_else(|| error("affine vector induction update is missing"))?;
            cursor += 1;
            if !matches!(emitted.kind, KirInstructionKind::Binary { op: MirBinaryOp::Add, left, right, semantics: crate::KirArithmeticSemantics::Modular } if left == mapped_scalar(body_iv, &values).0 && right == stride_value)
                || emitted.memory.is_some()
                || emitted.effect.is_some()
            {
                return Err(error("affine vector induction update differs"));
            }
            values.insert(
                updated,
                (checked_single_result(emitted, Some(&scalar_u32))?, false),
            );
            continue;
        }
        if matches!(
            source.kind,
            KirInstructionKind::ConstInt { .. } | KirInstructionKind::ConstFloat { .. }
        ) || affine.setup.contains(&source.id)
        {
            let emitted = body
                .instructions
                .get(cursor)
                .ok_or_else(|| error("affine scalar setup is missing"))?;
            cursor += 1;
            let same = match (&source.kind, &emitted.kind) {
                (
                    KirInstructionKind::ConstInt { value: a },
                    KirInstructionKind::ConstInt { value: b },
                )
                | (
                    KirInstructionKind::ConstFloat { value: a },
                    KirInstructionKind::ConstFloat { value: b },
                ) => a == b,
                (
                    KirInstructionKind::Binary {
                        op: source_op,
                        left: a,
                        right: b,
                        semantics: crate::KirArithmeticSemantics::Modular,
                    },
                    KirInstructionKind::Binary {
                        op: emitted_op,
                        left: c,
                        right: d,
                        semantics: crate::KirArithmeticSemantics::Modular,
                    },
                ) => {
                    matches!(source_op, MirBinaryOp::Add | MirBinaryOp::Sub)
                        && source_op == emitted_op
                        && mapped_scalar(*a, &values) == (*c, false)
                        && mapped_scalar(*b, &values) == (*d, false)
                }
                (
                    KirInstructionKind::Compare {
                        op: a,
                        left: b,
                        right: c,
                    },
                    KirInstructionKind::Compare {
                        op: d,
                        left: e,
                        right: f,
                    },
                ) => {
                    a == d
                        && mapped_scalar(*b, &values) == (*e, false)
                        && mapped_scalar(*c, &values) == (*f, false)
                }
                _ => false,
            };
            if !same
                || emitted.memory.is_some()
                || emitted.effect.is_some()
                || source.results.len() != 1
            {
                return Err(error(
                    "affine scalar address setup or constant differs from source",
                ));
            }
            values.insert(
                source.results[0].value,
                (
                    checked_single_result(emitted, Some(&source.results[0].type_node))?,
                    false,
                ),
            );
            continue;
        }
        if let Some(address) = affine.addresses.get(&source.id) {
            let emitted = body
                .instructions
                .get(cursor)
                .ok_or_else(|| error("affine emitted memory instruction is missing"))?;
            cursor += 1;
            let (place, store) = match &source.kind {
                KirInstructionKind::Load { place } => (place.as_ref(), None),
                KirInstructionKind::Store { place, value } => (place.as_ref(), Some(*value)),
                _ => return Err(error("affine source memory kind differs")),
            };
            let crate::KirPlace::SliceIndex {
                slice,
                index,
                region,
                ..
            } = place
            else {
                return Err(error("affine source slice index is missing"));
            };
            let source_slice = *slice;
            let slice = checked_affine_invariant(
                original,
                candidate.preheader,
                candidate.header,
                candidate.body,
                source_slice,
            )
            .ok_or_else(|| error("affine slice root is missing"))?;
            let source_memory = source
                .memory
                .as_ref()
                .ok_or_else(|| error("affine source MemorySSA is missing"))?;
            let emitted_memory = emitted
                .memory
                .as_ref()
                .ok_or_else(|| error("affine emitted MemorySSA is missing"))?;
            if emitted_memory.region != source_memory.region
                || memories.get(&source_memory.input).copied() != Some(emitted_memory.input)
                || source_memory.output.is_some() != emitted_memory.output.is_some()
            {
                return Err(error(
                    "affine emitted memory chain differs from source order",
                ));
            }
            if let (Some(source), Some(emitted)) = (source_memory.output, emitted_memory.output) {
                memories.insert(source, emitted);
            }
            let expected_effect = if store.is_some() {
                crate::KirEffectKind::WriteMemory
            } else {
                crate::KirEffectKind::ReadMemory
            };
            let effect = emitted
                .effect
                .as_ref()
                .ok_or_else(|| error("affine emitted memory effect is missing"))?;
            if effect.kind != expected_effect
                || previous_effect.is_some_and(|previous| previous >= effect.order)
            {
                return Err(error("affine memory effects do not preserve scalar order"));
            }
            previous_effect = Some(effect.order);
            match address {
                CheckedWasmAddress::Broadcast(invariant_index) => {
                    let group = plan
                        .broadcast_groups
                        .iter()
                        .find(|group| group.scalar_instruction == source.id)
                        .ok_or_else(|| error("affine broadcast record is missing"))?;
                    if group.emitted_scalar_load != emitted.id
                        || !matches!(&emitted.kind, KirInstructionKind::Load { place } if matches!(place.as_ref(), crate::KirPlace::SliceIndex { slice: actual_slice, index: actual_index, type_node, region: actual_region } if (*actual_slice == slice || mapped_scalar(source_slice, &values) == (*actual_slice, false)) && (*actual_index == *invariant_index || mapped_scalar(*index, &values) == (*actual_index, false)) && *actual_region == *region && *type_node == MirType::Primitive(MirPrimitiveTypeName::F64)))
                    {
                        return Err(error("affine broadcast load address or identity differs"));
                    }
                    let scalar = checked_single_result(
                        emitted,
                        Some(&KirValueType::Scalar(MirType::Primitive(
                            MirPrimitiveTypeName::F64,
                        ))),
                    )?;
                    let splat = body
                        .instructions
                        .get(cursor)
                        .ok_or_else(|| error("affine broadcast splat is missing"))?;
                    cursor += 1;
                    if splat.id != group.emitted_splat
                        || splat.memory.is_some()
                        || splat.effect.is_some()
                        || !matches!(splat.kind, KirInstructionKind::VectorSplat { scalar: actual, .. } if actual == scalar)
                    {
                        return Err(error(
                            "affine broadcast splat is not adjacent to its own scalar load",
                        ));
                    }
                    values.insert(
                        checked_single_result(source, None)?,
                        (checked_single_result(splat, Some(&vector_type))?, true),
                    );
                }
                CheckedWasmAddress::Contiguous(offset) => {
                    let group = plan
                        .memory_groups
                        .iter()
                        .find(|group| group.scalar_instructions == [source.id])
                        .ok_or_else(|| error("affine vector memory record is missing"))?;
                    let (access, stored) = match &emitted.kind {
                        KirInstructionKind::VectorLoad { access, .. } => (access, None),
                        KirInstructionKind::VectorStore { access, value, .. } => {
                            (access, Some(*value))
                        }
                        _ => return Err(error("affine contiguous access is not vector memory")),
                    };
                    if group.vector_instruction != emitted.id {
                        return Err(error("affine vector memory instruction identity differs"));
                    }
                    let descriptor_matches = original.regions.iter().any(|descriptor| {
                        descriptor.partition == source_memory.region
                            && matches!(descriptor.origin,
                                crate::KirMemoryRegionOrigin::Parameter(value)
                                | crate::KirMemoryRegionOrigin::RawSlice(value)
                                | crate::KirMemoryRegionOrigin::Subslice(value)
                                if value == access.slice && forwards_from(original, source_slice, value))
                    });
                    if !descriptor_matches {
                        return Err(error(
                            "affine vector slice is not its proven descriptor-origin root",
                        ));
                    }
                    if mapped_scalar(*index, &values) != (access.start, false)
                        || access.lane != KirLaneType::F64
                        || access.lanes != 2
                        || access.byte_footprint != 16
                        || access.required_alignment != 8
                        || access.known_alignment != 8
                        || store.map(|value| mapped_scalar(value, &values))
                            != stored.map(|value| (value, true))
                    {
                        return Err(error(
                            "affine vector memory address, stored value, or footprint differs",
                        ));
                    }
                    if let Some(offset) = offset {
                        let endpoint = preheader
                            .instructions
                            .iter()
                            .find(|instruction| {
                                instruction
                                    .results
                                    .iter()
                                    .any(|result| result.value == access.end)
                            })
                            .ok_or_else(|| {
                                error("affine vector endpoint is not preheader-defined")
                            })?;
                        if !matches!(endpoint.kind, KirInstructionKind::Binary { op: MirBinaryOp::Add, left, right, semantics: crate::KirArithmeticSemantics::Modular } if left == *offset && right == bound)
                            || checked_single_result(endpoint, Some(&scalar_u32))? != access.end
                        {
                            return Err(error(
                                "affine vector endpoint is not offset plus complete trip bound",
                            ));
                        }
                        endpoints.insert(endpoint.id);
                    } else if access.end != bound {
                        return Err(error("affine zero-offset endpoint differs from trip bound"));
                    }
                    if store.is_none() {
                        values.insert(
                            checked_single_result(source, None)?,
                            (checked_single_result(emitted, Some(&vector_type))?, true),
                        );
                    } else if !emitted.results.is_empty() {
                        return Err(error("affine vector store produces extra results"));
                    }
                }
            }
            continue;
        }
        let mapping = plan
            .operations
            .iter()
            .find(|mapping| mapping.scalar == source.id)
            .ok_or_else(|| error("affine source has an uncovered scalar operation"))?;
        if source.memory.is_some() || source.effect.is_some() {
            return Err(error("affine source operation has an effect"));
        }
        let operand_vector_type = KirValueType::FixedVector {
            lane: mapping.lane_type,
            lanes: 2,
        };
        let operands = operation_inputs(source)
            .into_iter()
            .map(|operand| mapped_scalar(operand, &values))
            .collect::<Vec<_>>();
        let mut vector_operands = Vec::new();
        for (value, vector) in operands {
            if vector {
                vector_operands.push(value);
                continue;
            }
            let splat = if let Some(splat) = splats.get(&value) {
                *splat
            } else {
                let emitted = body
                    .instructions
                    .get(cursor)
                    .ok_or_else(|| error("affine arithmetic operand splat is missing"))?;
                cursor += 1;
                if emitted.memory.is_some()
                    || emitted.effect.is_some()
                    || !matches!(emitted.kind, KirInstructionKind::VectorSplat { scalar, .. } if scalar == value)
                {
                    return Err(error("affine arithmetic scalar operand was changed"));
                }
                let splat = checked_single_result(emitted, Some(&operand_vector_type))?;
                splats.insert(value, splat);
                splat
            };
            vector_operands.push(splat);
        }
        let emitted = body
            .instructions
            .get(cursor)
            .ok_or_else(|| error("affine vector arithmetic operation is missing"))?;
        cursor += 1;
        let same = match (&source.kind, &emitted.kind, mapping.operation) {
            (
                KirInstructionKind::Binary { op, semantics, .. },
                KirInstructionKind::VectorBinary {
                    op: actual_op,
                    left,
                    right,
                    semantics: actual_semantics,
                    no_failure_proof: None,
                    ..
                },
                operation,
            ) => {
                let expected = match op {
                    MirBinaryOp::Add => Some(crate::KirVectorBinaryOp::Add),
                    MirBinaryOp::Sub => Some(crate::KirVectorBinaryOp::Subtract),
                    MirBinaryOp::Mul => Some(crate::KirVectorBinaryOp::Multiply),
                    MirBinaryOp::Div => Some(crate::KirVectorBinaryOp::Divide),
                    _ => None,
                };
                expected == Some(*actual_op)
                    && semantics == actual_semantics
                    && matches!(
                        semantics,
                        crate::KirArithmeticSemantics::Modular
                            | crate::KirArithmeticSemantics::StrictFloat
                    )
                    && operation
                        == match op {
                            MirBinaryOp::Add => KirProfileOperation::Add,
                            MirBinaryOp::Sub => KirProfileOperation::Subtract,
                            MirBinaryOp::Mul => KirProfileOperation::Multiply,
                            MirBinaryOp::Div => KirProfileOperation::Divide,
                            _ => return Err(error("affine binary operation is unsupported")),
                        }
                    && mapping.semantics
                        == match semantics {
                            crate::KirArithmeticSemantics::Modular => KirCostSemantics::Modular,
                            crate::KirArithmeticSemantics::StrictFloat => {
                                KirCostSemantics::StrictFloat
                            }
                            crate::KirArithmeticSemantics::Checked => {
                                return Err(error("checked affine operation is unsupported"));
                            }
                        }
                    && vector_operands == [*left, *right]
            }
            (
                KirInstructionKind::Unary {
                    op: crate::MirUnaryOp::Neg,
                    semantics,
                    ..
                },
                KirInstructionKind::VectorUnary {
                    op: crate::KirVectorUnaryOp::Negate,
                    operand,
                    semantics: actual_semantics,
                    no_failure_proof: None,
                    ..
                },
                KirProfileOperation::Negate,
            ) => {
                semantics == actual_semantics
                    && matches!(
                        semantics,
                        crate::KirArithmeticSemantics::Modular
                            | crate::KirArithmeticSemantics::StrictFloat
                    )
                    && mapping.semantics
                        == match semantics {
                            crate::KirArithmeticSemantics::Modular => KirCostSemantics::Modular,
                            crate::KirArithmeticSemantics::StrictFloat => {
                                KirCostSemantics::StrictFloat
                            }
                            crate::KirArithmeticSemantics::Checked => {
                                return Err(error("checked affine negation is unsupported"));
                            }
                        }
                    && vector_operands == [*operand]
            }
            (
                KirInstructionKind::Cast { op, .. },
                KirInstructionKind::VectorCast {
                    op: actual_op,
                    value,
                    ..
                },
                KirProfileOperation::Cast,
            ) => {
                let expected = match op {
                    crate::MirCastOp::I32ToF64 => Some(crate::KirVectorCastOp::I32ToF64),
                    crate::MirCastOp::U32ToF64 => Some(crate::KirVectorCastOp::U32ToF64),
                };
                expected == Some(*actual_op)
                    && vector_operands == [*value]
                    && mapping.semantics == KirCostSemantics::NotApplicable
            }
            (
                KirInstructionKind::Compare { op, .. },
                KirInstructionKind::VectorCompare {
                    op: actual_op,
                    left,
                    right,
                    ..
                },
                KirProfileOperation::Compare,
            ) => {
                op == actual_op
                    && vector_operands == [*left, *right]
                    && mapping.semantics == KirCostSemantics::NotApplicable
            }
            _ => false,
        };
        if !same
            || mapping.vector != emitted.id
            || emitted.memory.is_some()
            || emitted.effect.is_some()
        {
            return Err(error(
                "affine vector operation dataflow differs from its source",
            ));
        }
        let result_type = if mapping.operation == KirProfileOperation::Compare {
            KirValueType::Mask { lanes: 2 }
        } else {
            let result_lane = source
                .results
                .first()
                .and_then(|result| result.type_node.as_scalar())
                .and_then(lane_from_type)
                .ok_or_else(|| error("affine vector result lane is unsupported"))?;
            KirValueType::FixedVector {
                lane: result_lane,
                lanes: 2,
            }
        };
        values.insert(
            checked_single_result(source, None)?,
            (checked_single_result(emitted, Some(&result_type))?, true),
        );
    }
    if cursor != body.instructions.len() {
        return Err(error(
            "affine vector body contains unaccounted instructions",
        ));
    }
    if source_backedge
        .args
        .iter()
        .map(|value| mapped_scalar(*value, &values))
        .collect::<Vec<_>>()
        != backedge
            .args
            .iter()
            .map(|value| (*value, false))
            .collect::<Vec<_>>()
        || source_backedge
            .memory_args
            .iter()
            .map(|value| memories.get(value).copied())
            .collect::<Vec<_>>()
            != backedge
                .memory_args
                .iter()
                .map(|value| Some(*value))
                .collect::<Vec<_>>()
    {
        return Err(error(
            "affine vector backedge changed scalar or memory state",
        ));
    }
    for instruction in &preheader.instructions[preheader_before.instructions.len()..] {
        let permitted = match &instruction.kind {
            KirInstructionKind::ConstInt { value } => value.parse::<u32>().is_ok_and(|value| {
                [0, 1, 2, candidate.minimum_trip].contains(&value)
                    || affine.ranges.iter().any(|range| {
                        matches!(range.count, crate::WasmRangeCount::ScaledInvariant { scale, .. } if scale == value)
                    })
            }),
            KirInstructionKind::VersionPredicate { .. } => true,
            KirInstructionKind::Binary {
                op: MirBinaryOp::Add,
                ..
            } => endpoints.contains(&instruction.id),
            KirInstructionKind::Binary {
                op: MirBinaryOp::Sub,
                left,
                right,
                semantics: crate::KirArithmeticSemantics::Modular,
            } => *left == bound && integer_constant(transformed, *right) == Some(2),
            KirInstructionKind::Binary {
                op: MirBinaryOp::Mul,
                left,
                right,
                semantics: crate::KirArithmeticSemantics::Modular,
            } => {
                affine.ranges.iter().any(|r| {
                    matches!(r.count,crate::WasmRangeCount::ScaledInvariant{value,scale}
                    if value==*left&&integer_constant(transformed,*right)==Some(i128::from(scale)))
                }) && instruction.results.len() == 1
                    && instruction.results[0].type_node == scalar_u32
            }
            KirInstructionKind::SliceLen { .. } => instruction
                .results
                .iter()
                .any(|result| result.value == bound),
            _ => false,
        };
        if !permitted || instruction.memory.is_some() || instruction.effect.is_some() {
            return Err(error(
                "affine preheader contains unaccounted computation or effects",
            ));
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn check_wasm_affine_interleaved_emission(
    original: &crate::KirFunction,
    transformed: &crate::KirFunction,
    candidate: &CheckedVectorSource,
    affine: &CheckedWasmAffine,
    source_header: &crate::KirBlock,
    source_body: &crate::KirBlock,
    vector_header: &crate::KirBlock,
    vector_body: &crate::KirBlock,
    epilogue: &crate::KirEdge,
    preheader_before: &crate::KirBlock,
    preheader: &crate::KirBlock,
    entry_condition: ValueId,
    bound: ValueId,
    plan: &VectorizationPlan,
) -> Result<(), TransactionCheckError> {
    let error = TransactionCheckError::compiler;
    let scalar_u32 = KirValueType::Scalar(MirType::Primitive(MirPrimitiveTypeName::U32));
    let vector_f64 = KirValueType::FixedVector {
        lane: KirLaneType::F64,
        lanes: 2,
    };
    let source_broadcasts = affine
        .addresses
        .iter()
        .filter_map(|(instruction, address)| {
            matches!(address, CheckedWasmAddress::Broadcast(_)).then_some(*instruction)
        })
        .collect::<BTreeSet<_>>();
    if plan.vf != 2
        || !matches!(plan.uf, 2 | 4)
        || candidate.diamond.is_some()
        || candidate.reduction.is_some()
        || candidate.scalar_blocks.as_slice() != [candidate.body]
        || affine.shared_broadcasts != source_broadcasts
    {
        return Err(error(
            "WASM affine interleave lacks complete source and broadcast proofs",
        ));
    }
    if transformed.blocks.len() != original.blocks.len() + 2
        || vector_header.params.len() != source_header.params.len()
        || !vector_body.params.is_empty()
        || vector_header.memory_params.len() != source_header.memory_params.len()
        || !vector_body.memory_params.is_empty()
        || source_header
            .instructions
            .iter()
            .any(|instruction| instruction.memory.is_some() || instruction.effect.is_some())
    {
        return Err(error(
            "WASM interleave block or parameter partition differs",
        ));
    }
    if epilogue.args
        != vector_header
            .params
            .iter()
            .map(|param| param.value)
            .collect::<Vec<_>>()
        || epilogue.memory_args
            != vector_header
                .memory_params
                .iter()
                .map(|param| param.version)
                .collect::<Vec<_>>()
    {
        return Err(error("WASM interleave scalar tail changed carried state"));
    }
    // A trial may add only pure setup for the checked affine range endpoints.
    // Checking the guard result alone would miss unused arithmetic.
    let chunk_width = u32::from(candidate.vf) * u32::from(candidate.uf);
    let source_preheader = source_block(original, candidate.preheader)
        .ok_or_else(|| error("WASM interleave source preheader is missing"))?;
    let KirTerminator::Jump { edge: source_entry } = &source_preheader.terminator else {
        return Err(error("WASM interleave source preheader is not a jump"));
    };
    let scaled_count_inputs = affine
        .ranges
        .iter()
        .filter_map(|range| match range.count {
            crate::WasmRangeCount::ScaledInvariant { value, scale } if scale > 0 => {
                entry_value(source_header, source_entry, value).map(|value| (value, scale))
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    let scaled_multiply_matches = |left: ValueId, right: ValueId| {
        scaled_count_inputs.iter().any(|(value, scale)| {
            (left == *value && integer_constant(transformed, right) == Some(i128::from(*scale)))
                || (right == *value
                    && integer_constant(transformed, left) == Some(i128::from(*scale)))
        })
    };
    let appended_preheader = &preheader.instructions[preheader_before.instructions.len()..];
    let actual_scaled_multiplications = appended_preheader
        .iter()
        .filter(|instruction| {
            matches!(
                instruction.kind,
                KirInstructionKind::Binary {
                    op: MirBinaryOp::Mul,
                    left,
                    right,
                    semantics: crate::KirArithmeticSemantics::Modular,
                } if scaled_multiply_matches(left, right)
            )
        })
        .count();
    if actual_scaled_multiplications != scaled_count_inputs.len() {
        return Err(error(
            "WASM interleave scaled range multiplication coverage differs",
        ));
    }
    let affine_offsets = affine
        .addresses
        .values()
        .filter_map(|address| match address {
            CheckedWasmAddress::Contiguous(Some(offset)) => Some(*offset),
            _ => None,
        })
        .collect::<BTreeSet<_>>();
    let mut endpoint_ids = BTreeSet::new();
    let mut endpoint_values = BTreeMap::new();
    for offset in &affine_offsets {
        let endpoints = preheader.instructions[preheader_before.instructions.len()..]
            .iter()
            .filter_map(|instruction| {
                let KirInstructionKind::Binary {
                    op: MirBinaryOp::Add,
                    left,
                    right,
                    semantics: crate::KirArithmeticSemantics::Modular,
                } = instruction.kind
                else {
                    return None;
                };
                (left == *offset
                    && right == bound
                    && instruction.memory.is_none()
                    && instruction.effect.is_none())
                .then(|| {
                    checked_single_result(instruction, Some(&scalar_u32))
                        .map(|value| (instruction.id, value))
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        if endpoints.len() != 1 {
            return Err(error(
                "WASM interleave affine end is not one exact offset+bound",
            ));
        }
        let (instruction, value) = endpoints[0];
        endpoint_ids.insert(instruction);
        endpoint_values.insert(Some(*offset), value);
    }
    endpoint_values.insert(None, bound);
    for instruction in appended_preheader {
        if instruction.memory.is_some() || instruction.effect.is_some() {
            return Err(error("WASM interleave preheader gained effects"));
        }
        let permitted = match &instruction.kind {
            KirInstructionKind::ConstInt { value } => {
                matches!(instruction.results.as_slice(), [result]
                    if result.type_node == scalar_u32
                        && value.parse::<u32>().is_ok_and(|value|
                            [0, 1, 2, chunk_width, candidate.minimum_trip].contains(&value)
                                || scaled_count_inputs.iter().any(|(_, scale)| *scale == value)))
            }
            KirInstructionKind::SliceLen { .. } => {
                matches!(instruction.results.as_slice(), [result]
                    if result.value == bound && result.type_node == scalar_u32)
            }
            KirInstructionKind::Binary {
                op: MirBinaryOp::Sub,
                left,
                right,
                semantics: crate::KirArithmeticSemantics::Modular,
            } => {
                *left == bound
                    && integer_constant(transformed, *right) == Some(i128::from(chunk_width))
                    && matches!(instruction.results.as_slice(), [result]
                        if result.type_node == scalar_u32)
            }
            KirInstructionKind::Binary {
                op: MirBinaryOp::Add,
                ..
            } => endpoint_ids.contains(&instruction.id),
            KirInstructionKind::Binary {
                op: MirBinaryOp::Mul,
                left,
                right,
                semantics: crate::KirArithmeticSemantics::Modular,
            } => {
                scaled_multiply_matches(*left, *right)
                    && matches!(instruction.results.as_slice(), [result]
                        if result.type_node == scalar_u32)
            }
            KirInstructionKind::VersionPredicate { .. } => {
                matches!(instruction.results.as_slice(), [result]
                    if result.value == entry_condition
                        && result.type_node
                            == KirValueType::Scalar(MirType::Primitive(MirPrimitiveTypeName::Bool)))
            }
            _ => false,
        };
        if !permitted {
            return Err(error(
                "WASM interleave preheader contains unaccounted computation",
            ));
        }
    }
    let KirTerminator::Branch {
        then_edge: source_body_edge,
        ..
    } = &source_header.terminator
    else {
        return Err(error("WASM interleave source header is not a branch"));
    };
    let KirTerminator::Jump {
        edge: source_backedge,
    } = &source_body.terminator
    else {
        return Err(error("WASM interleave source backedge is missing"));
    };
    let KirTerminator::Jump {
        edge: vector_backedge,
    } = &vector_body.terminator
    else {
        return Err(error("WASM interleave vector backedge is missing"));
    };
    let induction_index = source_header
        .params
        .iter()
        .position(|param| param.value == candidate.induction)
        .ok_or_else(|| error("WASM interleave induction parameter is missing"))?;
    let body_induction_index =
        original_header_body_induction_index(original, candidate, source_body)
            .map_err(TransactionCheckError::compiler)?;
    let mut values = BTreeMap::<ValueId, (ValueId, bool)>::new();
    for (source, emitted) in source_header.params.iter().zip(&vector_header.params) {
        if source.type_node != emitted.type_node {
            return Err(error("WASM interleave header parameter type differs"));
        }
        values.insert(source.value, (emitted.value, false));
    }
    for (index, source) in source_body.params.iter().enumerate() {
        let argument = *source_body_edge
            .args
            .get(index)
            .ok_or_else(|| error("WASM interleave source body edge is incomplete"))?;
        let mapped = values.get(&argument).copied().unwrap_or((argument, false));
        values.insert(source.value, mapped);
    }
    let mut memories = BTreeMap::new();
    for (source, emitted) in source_header
        .memory_params
        .iter()
        .zip(&vector_header.memory_params)
    {
        if source.region != emitted.region {
            return Err(error("WASM interleave header MemorySSA region differs"));
        }
        memories.insert(source.version, emitted.version);
    }
    for (param, incoming) in source_body
        .memory_params
        .iter()
        .zip(&source_body_edge.memory_args)
    {
        let mapped = memories
            .get(incoming)
            .copied()
            .ok_or_else(|| error("WASM interleave body memory is not a header value"))?;
        memories.insert(param.version, mapped);
    }
    let mut cursor = 0_usize;
    let mut shared_broadcasts = BTreeMap::<InstructionId, ValueId>::new();
    let mut current_chunk = values
        .get(&candidate.induction)
        .map(|(value, vector)| {
            if *vector {
                Err(error(
                    "WASM interleave induction unexpectedly became vector",
                ))
            } else {
                Ok(*value)
            }
        })
        .transpose()?
        .ok_or_else(|| error("WASM interleave induction mapping is missing"))?;
    let mut stride = None;
    let mut splats = BTreeMap::<ValueId, ValueId>::new();
    let mut previous_effect = None;
    let mut final_values = values.clone();

    for unroll_index in 0..candidate.uf {
        if unroll_index != 0 {
            if stride.is_none() {
                let step = vector_body
                    .instructions
                    .get(cursor)
                    .ok_or_else(|| error("WASM interleave chunk stride is missing"))?;
                cursor += 1;
                if step.memory.is_some()
                    || step.effect.is_some()
                    || !matches!(&step.kind, KirInstructionKind::ConstInt { value } if value == "2")
                {
                    return Err(error(
                        "WASM interleave chunk stride is not exactly two lanes",
                    ));
                }
                stride = Some(checked_single_result(step, Some(&scalar_u32))?);
            }
            let next = vector_body
                .instructions
                .get(cursor)
                .ok_or_else(|| error("WASM interleave chunk offset is missing"))?;
            cursor += 1;
            let result = checked_single_result(next, Some(&scalar_u32))?;
            if next.memory.is_some()
                || next.effect.is_some()
                || !matches!(next.kind, KirInstructionKind::Binary { op: MirBinaryOp::Add, left, right, semantics: crate::KirArithmeticSemantics::Modular } if left == current_chunk && Some(right) == stride)
            {
                return Err(error("WASM interleave chunk offset changed"));
            }
            current_chunk = result;
        }
        let mut chunk_values = values.clone();
        let body_induction = source_body
            .params
            .get(body_induction_index)
            .ok_or_else(|| error("WASM interleave body induction is missing"))?
            .value;
        chunk_values.insert(candidate.induction, (current_chunk, false));
        chunk_values.insert(body_induction, (current_chunk, false));
        let source_update_value = source_backedge
            .args
            .get(induction_index)
            .copied()
            .ok_or_else(|| error("WASM interleave source induction update is missing"))?;
        let update = original
            .blocks
            .iter()
            .flat_map(|block| &block.instructions)
            .find(|instruction| {
                instruction
                    .results
                    .iter()
                    .any(|result| result.value == source_update_value)
            })
            .ok_or_else(|| error("WASM interleave induction update definition is missing"))?;
        let update_step = match update.kind {
            KirInstructionKind::Binary { right, .. } => right,
            _ => {
                return Err(error(
                    "WASM interleave source induction update is malformed",
                ));
            }
        };
        let mut chunk_effect_order = previous_effect;

        for source in &source_body.instructions {
            if affine.dead_pure_instructions.contains(&source.id) {
                continue;
            }
            if source.id == update.id {
                if unroll_index + 1 != candidate.uf {
                    continue;
                }
                let step =
                    stride.ok_or_else(|| error("WASM interleave stride was not materialized"))?;
                let emitted = vector_body
                    .instructions
                    .get(cursor)
                    .ok_or_else(|| error("WASM interleave induction update is missing"))?;
                cursor += 1;
                let result = checked_single_result(emitted, Some(&scalar_u32))?;
                if emitted.memory.is_some()
                    || emitted.effect.is_some()
                    || !matches!(emitted.kind, KirInstructionKind::Binary { op: MirBinaryOp::Add, left, right, semantics: crate::KirArithmeticSemantics::Modular } if left == current_chunk && right == step)
                {
                    return Err(error("WASM interleave loop-carried chunk update differs"));
                }
                chunk_values.insert(source_update_value, (result, false));
                continue;
            }
            if affine.setup.contains(&source.id) {
                let KirInstructionKind::Binary {
                    op: MirBinaryOp::Add,
                    left,
                    right,
                    semantics: crate::KirArithmeticSemantics::Modular,
                } = &source.kind
                else {
                    return Err(error(
                        "WASM interleave affine setup is not a modular source addition",
                    ));
                };
                let emitted = vector_body
                    .instructions
                    .get(cursor)
                    .ok_or_else(|| error("WASM interleave affine setup is missing"))?;
                cursor += 1;
                let mapped_left = chunk_values.get(left).copied().unwrap_or((*left, false));
                let mapped_right = chunk_values.get(right).copied().unwrap_or((*right, false));
                if mapped_left.1
                    || mapped_right.1
                    || emitted.memory.is_some()
                    || emitted.effect.is_some()
                    || source.results.len() != 1
                    || !matches!(&emitted.kind, KirInstructionKind::Binary { op: MirBinaryOp::Add, left: actual_left, right: actual_right, semantics: crate::KirArithmeticSemantics::Modular } if *actual_left == mapped_left.0 && *actual_right == mapped_right.0)
                {
                    return Err(error(
                        "WASM interleave affine setup operands or effects differ",
                    ));
                }
                chunk_values.insert(
                    source.results[0].value,
                    (
                        checked_single_result(emitted, Some(&source.results[0].type_node))?,
                        false,
                    ),
                );
                continue;
            }
            match &source.kind {
                KirInstructionKind::Copy { value } => {
                    let result = checked_single_result(source, None)?;
                    chunk_values.insert(
                        result,
                        chunk_values.get(value).copied().unwrap_or((*value, false)),
                    );
                }
                KirInstructionKind::ConstInt { value } => {
                    let result = checked_single_result(source, None)?;
                    if result == update_step {
                        continue;
                    }
                    let emitted = vector_body.instructions.get(cursor).ok_or_else(|| {
                        error("WASM interleave scalar integer constant is missing")
                    })?;
                    cursor += 1;
                    if emitted.memory.is_some()
                        || emitted.effect.is_some()
                        || !matches!(&emitted.kind, KirInstructionKind::ConstInt { value: actual } if actual == value)
                    {
                        return Err(error("WASM interleave scalar integer constant differs"));
                    }
                    chunk_values.insert(result, (checked_single_result(emitted, None)?, false));
                }
                KirInstructionKind::ConstFloat { value } => {
                    let result = checked_single_result(source, None)?;
                    let emitted = vector_body
                        .instructions
                        .get(cursor)
                        .ok_or_else(|| error("WASM interleave scalar float constant is missing"))?;
                    cursor += 1;
                    if emitted.memory.is_some()
                        || emitted.effect.is_some()
                        || !matches!(&emitted.kind, KirInstructionKind::ConstFloat { value: actual } if actual == value)
                    {
                        return Err(error("WASM interleave scalar float constant differs"));
                    }
                    chunk_values.insert(result, (checked_single_result(emitted, None)?, false));
                }
                KirInstructionKind::Load { place } | KirInstructionKind::Store { place, .. } => {
                    let write = matches!(source.kind, KirInstructionKind::Store { .. });
                    let crate::KirPlace::SliceIndex {
                        slice: source_slice,
                        index: source_index,
                        region,
                        type_node,
                    } = place.as_ref()
                    else {
                        return Err(error("WASM interleave source is not a slice access"));
                    };
                    let source_memory = source
                        .memory
                        .as_ref()
                        .ok_or_else(|| error("WASM interleave source MemorySSA is missing"))?;
                    let source_partition = original
                        .regions
                        .iter()
                        .find(|descriptor| descriptor.id == *region)
                        .map(|descriptor| descriptor.partition);
                    if source_partition != Some(source_memory.region)
                        || !original.regions.iter().any(|descriptor| {
                            descriptor.id == source_memory.region
                                && descriptor.partition == source_memory.region
                        })
                        || *type_node != MirType::Primitive(MirPrimitiveTypeName::F64)
                    {
                        return Err(error(
                            "WASM interleave source type or MemorySSA region differs",
                        ));
                    }
                    if let Some(CheckedWasmAddress::Broadcast(_)) = affine.addresses.get(&source.id)
                    {
                        if write {
                            return Err(error("WASM interleave broadcast unexpectedly writes"));
                        }
                        let source_result = checked_single_result(source, None)?;
                        if affine.shared_broadcasts.contains(&source.id) && unroll_index != 0 {
                            let splat =
                                shared_broadcasts.get(&source.id).copied().ok_or_else(|| {
                                    error("WASM interleave shared broadcast is missing")
                                })?;
                            chunk_values.insert(source_result, (splat, true));
                            continue;
                        }
                        let broadcast_unroll_index =
                            if affine.shared_broadcasts.contains(&source.id) {
                                0
                            } else {
                                unroll_index
                            };
                        let group = plan
                            .broadcast_groups
                            .iter()
                            .find(|group| {
                                group.scalar_instruction == source.id
                                    && group.unroll_index == broadcast_unroll_index
                            })
                            .ok_or_else(|| error("WASM interleave broadcast mapping is missing"))?;
                        let emitted_load =
                            vector_body.instructions.get(cursor).ok_or_else(|| {
                                error("WASM interleave scalar broadcast load is missing")
                            })?;
                        cursor += 1;
                        let emitted_splat = vector_body
                            .instructions
                            .get(cursor)
                            .ok_or_else(|| error("WASM interleave broadcast splat is missing"))?;
                        cursor += 1;
                        let mapped_slice = chunk_values
                            .get(source_slice)
                            .copied()
                            .unwrap_or((*source_slice, false));
                        let mapped_index = chunk_values
                            .get(source_index)
                            .copied()
                            .unwrap_or((*source_index, false));
                        let KirInstructionKind::Load {
                            place: emitted_place,
                        } = &emitted_load.kind
                        else {
                            return Err(error(
                                "WASM interleave broadcast scalar load kind differs",
                            ));
                        };
                        let crate::KirPlace::SliceIndex {
                            slice: emitted_slice,
                            index: emitted_index,
                            region: emitted_region,
                            type_node: emitted_type,
                        } = emitted_place.as_ref()
                        else {
                            return Err(error(
                                "WASM interleave broadcast load is not a slice access",
                            ));
                        };
                        let emitted_memory = emitted_load.memory.as_ref().ok_or_else(|| {
                            error("WASM interleave broadcast MemorySSA is missing")
                        })?;
                        let effect = emitted_load
                            .effect
                            .as_ref()
                            .ok_or_else(|| error("WASM interleave broadcast effect is missing"))?;
                        let result = checked_single_result(
                            emitted_load,
                            Some(&KirValueType::Scalar(MirType::Primitive(
                                MirPrimitiveTypeName::F64,
                            ))),
                        )?;
                        let expected_vector_region = transformed
                            .vector_regions
                            .iter()
                            .find(|region| region.blocks.contains(&vector_body.id))
                            .map(|region| region.id)
                            .ok_or_else(|| error("WASM interleave vector region is missing"))?;
                        let splat_result = checked_single_result(emitted_splat, Some(&vector_f64))?;
                        if group.region != *region
                            || group.emitted_scalar_load != emitted_load.id
                            || group.emitted_splat != emitted_splat.id
                            || mapped_slice.1
                            || mapped_index.1
                            || *emitted_slice != mapped_slice.0
                            || *emitted_index != mapped_index.0
                            || *emitted_region != *region
                            || emitted_type != type_node
                            || emitted_memory.region != source_memory.region
                            || memories.get(&source_memory.input).copied()
                                != Some(emitted_memory.input)
                            || source_memory.output.is_some() != emitted_memory.output.is_some()
                            || effect.kind != crate::KirEffectKind::ReadMemory
                            || chunk_effect_order.is_some_and(|previous| previous >= effect.order)
                            || !matches!(
                                emitted_splat.kind,
                                KirInstructionKind::VectorSplat { scalar, region }
                                    if scalar == result && region == expected_vector_region
                            )
                            || emitted_splat.memory.is_some()
                            || emitted_splat.effect.is_some()
                        {
                            return Err(error(
                                "WASM interleave broadcast source, effect or splat differs",
                            ));
                        }
                        chunk_effect_order = Some(effect.order);
                        if affine.shared_broadcasts.contains(&source.id) {
                            shared_broadcasts.insert(source.id, splat_result);
                        }
                        chunk_values.insert(source_result, (splat_result, true));
                        continue;
                    }
                    let group = plan
                        .memory_groups
                        .iter()
                        .find(|group| {
                            group.scalar_instructions == [source.id]
                                && group.unroll_index == unroll_index
                        })
                        .ok_or_else(|| error("WASM interleave memory mapping is missing"))?;
                    let emitted = vector_body.instructions.get(cursor).ok_or_else(|| {
                        error("WASM interleave vector memory operation is missing")
                    })?;
                    cursor += 1;
                    if emitted.id != group.vector_instruction {
                        return Err(error("WASM interleave memory identity differs"));
                    }
                    let source_root = checked_affine_invariant(
                        original,
                        candidate.preheader,
                        candidate.header,
                        candidate.body,
                        *source_slice,
                    )
                    .ok_or_else(|| error("WASM interleave source slice root is missing"))?;
                    let (access, stored) = match &emitted.kind {
                        KirInstructionKind::VectorLoad { access, .. } if !write => (access, None),
                        KirInstructionKind::VectorStore { access, value, .. } if write => {
                            (access, Some(*value))
                        }
                        _ => return Err(error("WASM interleave vector memory kind differs")),
                    };
                    let source_memory = source
                        .memory
                        .as_ref()
                        .ok_or_else(|| error("WASM interleave source MemorySSA is missing"))?;
                    let emitted_memory = emitted
                        .memory
                        .as_ref()
                        .ok_or_else(|| error("WASM interleave emitted MemorySSA is missing"))?;
                    let address = affine
                        .addresses
                        .get(&source.id)
                        .ok_or_else(|| error("WASM interleave source address is missing"))?;
                    let expected_end = match address {
                        CheckedWasmAddress::Contiguous(offset) => endpoint_values
                            .get(offset)
                            .copied()
                            .ok_or_else(|| error("WASM interleave source endpoint is missing"))?,
                        CheckedWasmAddress::Broadcast(_) => {
                            return Err(error("WASM interleave broadcast emitted vector memory"));
                        }
                    };
                    let mapped_start = chunk_values
                        .get(source_index)
                        .copied()
                        .unwrap_or((*source_index, false));
                    if emitted_memory.region != source_memory.region
                        || memories.get(&source_memory.input).copied() != Some(emitted_memory.input)
                        || source_memory.output.is_some() != emitted_memory.output.is_some()
                        || group.region != *region
                        || (access.slice != source_root
                            && !forwards_from(original, source_root, access.slice)
                            && !forwards_from(original, access.slice, source_root))
                        || mapped_start.1
                        || access.start != mapped_start.0
                        || access.end != expected_end
                        || access.lane != KirLaneType::F64
                        || access.lanes != 2
                        || access.byte_footprint != 16
                        || access.required_alignment != 8
                        || access.known_alignment != 8
                    {
                        return Err(error(
                            "WASM interleave vector memory range or chain differs",
                        ));
                    }
                    let expected_effect = if write {
                        crate::KirEffectKind::WriteMemory
                    } else {
                        crate::KirEffectKind::ReadMemory
                    };
                    let effect = emitted
                        .effect
                        .as_ref()
                        .ok_or_else(|| error("WASM interleave ordered memory effect is missing"))?;
                    if effect.kind != expected_effect
                        || chunk_effect_order.is_some_and(|previous| previous >= effect.order)
                    {
                        return Err(error("WASM interleave memory effect order changed"));
                    }
                    chunk_effect_order = Some(effect.order);
                    if let (Some(source_output), Some(emitted_output)) =
                        (source_memory.output, emitted_memory.output)
                    {
                        memories.insert(source_output, emitted_output);
                    }
                    if let KirInstructionKind::Load { .. } = source.kind {
                        chunk_values.insert(
                            checked_single_result(source, None)?,
                            (checked_single_result(emitted, Some(&vector_f64))?, true),
                        );
                    } else if let KirInstructionKind::Store { value, .. } = source.kind
                        && chunk_values.get(&value).copied() != stored.map(|value| (value, true))
                    {
                        return Err(error("WASM interleave stored vector value differs"));
                    }
                }
                KirInstructionKind::Binary {
                    op,
                    left,
                    right,
                    semantics,
                } => {
                    if !matches!(
                        semantics,
                        crate::KirArithmeticSemantics::StrictFloat
                            | crate::KirArithmeticSemantics::Modular
                    ) {
                        return Err(error("WASM interleave changed scalar arithmetic semantics"));
                    }
                    let mapping = plan
                        .operations
                        .iter()
                        .find(|mapping| {
                            mapping.scalar == source.id && mapping.unroll_index == unroll_index
                        })
                        .ok_or_else(|| error("WASM interleave operation mapping is missing"))?;
                    if mapping.operation
                        != match op {
                            MirBinaryOp::Add => KirProfileOperation::Add,
                            MirBinaryOp::Sub => KirProfileOperation::Subtract,
                            MirBinaryOp::Mul => KirProfileOperation::Multiply,
                            MirBinaryOp::Div => KirProfileOperation::Divide,
                            _ => {
                                return Err(error(
                                    "WASM interleave scalar operator is unsupported",
                                ));
                            }
                        }
                        || mapping.semantics
                            != match semantics {
                                crate::KirArithmeticSemantics::Modular => KirCostSemantics::Modular,
                                crate::KirArithmeticSemantics::StrictFloat => {
                                    KirCostSemantics::StrictFloat
                                }
                                crate::KirArithmeticSemantics::Checked => unreachable!(),
                            }
                    {
                        return Err(error("WASM interleave operation identity differs"));
                    }
                    let operand_vector_type = KirValueType::FixedVector {
                        lane: mapping.lane_type,
                        lanes: 2,
                    };
                    let mut operands = Vec::new();
                    for scalar in [*left, *right] {
                        let mapped = chunk_values
                            .get(&scalar)
                            .copied()
                            .unwrap_or((scalar, false));
                        if mapped.1 {
                            operands.push(mapped.0);
                        } else if let Some(splat) = splats.get(&mapped.0) {
                            operands.push(*splat);
                        } else {
                            let emitted_splat = vector_body
                                .instructions
                                .get(cursor)
                                .ok_or_else(|| error("WASM interleave scalar splat is missing"))?;
                            cursor += 1;
                            let result =
                                checked_single_result(emitted_splat, Some(&operand_vector_type))?;
                            if emitted_splat.memory.is_some()
                                || emitted_splat.effect.is_some()
                                || !matches!(emitted_splat.kind, KirInstructionKind::VectorSplat { scalar: actual, .. } if actual == mapped.0)
                            {
                                return Err(error("WASM interleave scalar splat source differs"));
                            }
                            splats.insert(mapped.0, result);
                            operands.push(result);
                        }
                    }
                    let emitted = vector_body
                        .instructions
                        .get(cursor)
                        .ok_or_else(|| error("WASM interleave vector arithmetic is missing"))?;
                    cursor += 1;
                    let expected_op = match op {
                        MirBinaryOp::Add => crate::KirVectorBinaryOp::Add,
                        MirBinaryOp::Sub => crate::KirVectorBinaryOp::Subtract,
                        MirBinaryOp::Mul => crate::KirVectorBinaryOp::Multiply,
                        MirBinaryOp::Div => crate::KirVectorBinaryOp::Divide,
                        _ => return Err(error("WASM interleave scalar operator is unsupported")),
                    };
                    let result_lane = source
                        .results
                        .first()
                        .and_then(|result| result.type_node.as_scalar())
                        .and_then(lane_from_type)
                        .ok_or_else(|| error("WASM interleave result lane is unsupported"))?;
                    let result_type = KirValueType::FixedVector {
                        lane: result_lane,
                        lanes: 2,
                    };
                    if emitted.id != mapping.vector
                        || emitted.memory.is_some()
                        || emitted.effect.is_some()
                        || !matches!(emitted.kind, KirInstructionKind::VectorBinary { op, left, right, semantics: actual_semantics, no_failure_proof: None, .. } if op == expected_op && actual_semantics == *semantics && [left, right] == operands.as_slice())
                    {
                        return Err(error("WASM interleave arithmetic order or operands differ"));
                    }
                    chunk_values.insert(
                        checked_single_result(source, None)?,
                        (checked_single_result(emitted, Some(&result_type))?, true),
                    );
                }
                KirInstructionKind::Unary {
                    op: crate::MirUnaryOp::Neg,
                    operand,
                    semantics,
                } => {
                    let mapping = plan
                        .operations
                        .iter()
                        .find(|mapping| {
                            mapping.scalar == source.id && mapping.unroll_index == unroll_index
                        })
                        .ok_or_else(|| error("WASM interleave unary mapping is missing"))?;
                    let operand_vector_type = KirValueType::FixedVector {
                        lane: mapping.lane_type,
                        lanes: 2,
                    };
                    if mapping.operation != KirProfileOperation::Negate
                        || mapping.semantics
                            != match semantics {
                                crate::KirArithmeticSemantics::Modular => KirCostSemantics::Modular,
                                crate::KirArithmeticSemantics::StrictFloat => {
                                    KirCostSemantics::StrictFloat
                                }
                                crate::KirArithmeticSemantics::Checked => {
                                    return Err(error(
                                        "WASM interleave checked negation is unsupported",
                                    ));
                                }
                            }
                    {
                        return Err(error("WASM interleave unary mapping differs"));
                    }
                    let mapped = chunk_values
                        .get(operand)
                        .copied()
                        .unwrap_or((*operand, false));
                    let operand = if mapped.1 {
                        mapped.0
                    } else if let Some(splat) = splats.get(&mapped.0) {
                        *splat
                    } else {
                        let splat = vector_body
                            .instructions
                            .get(cursor)
                            .ok_or_else(|| error("WASM interleave unary splat is missing"))?;
                        cursor += 1;
                        let result = checked_single_result(splat, Some(&operand_vector_type))?;
                        if !matches!(splat.kind, KirInstructionKind::VectorSplat { scalar, .. } if scalar == mapped.0)
                        {
                            return Err(error("WASM interleave unary splat source differs"));
                        }
                        splats.insert(mapped.0, result);
                        result
                    };
                    let emitted = vector_body
                        .instructions
                        .get(cursor)
                        .ok_or_else(|| error("WASM interleave vector negation is missing"))?;
                    cursor += 1;
                    let result_lane = source
                        .results
                        .first()
                        .and_then(|result| result.type_node.as_scalar())
                        .and_then(lane_from_type)
                        .ok_or_else(|| {
                            error("WASM interleave negation result lane is unsupported")
                        })?;
                    let result_type = KirValueType::FixedVector {
                        lane: result_lane,
                        lanes: 2,
                    };
                    if emitted.id != mapping.vector
                        || emitted.memory.is_some()
                        || emitted.effect.is_some()
                        || !matches!(emitted.kind, KirInstructionKind::VectorUnary { op: crate::KirVectorUnaryOp::Negate, operand: actual, semantics: actual_semantics, no_failure_proof: None, .. } if actual == operand && actual_semantics == *semantics)
                    {
                        return Err(error("WASM interleave strict negation differs"));
                    }
                    chunk_values.insert(
                        checked_single_result(source, None)?,
                        (checked_single_result(emitted, Some(&result_type))?, true),
                    );
                }
                KirInstructionKind::Cast { op, value } => {
                    let mapping = plan
                        .operations
                        .iter()
                        .find(|mapping| {
                            mapping.scalar == source.id && mapping.unroll_index == unroll_index
                        })
                        .ok_or_else(|| error("WASM interleave cast mapping is missing"))?;
                    if mapping.operation != KirProfileOperation::Cast
                        || mapping.semantics != KirCostSemantics::NotApplicable
                    {
                        return Err(error("WASM interleave cast identity differs"));
                    }
                    let operand_vector_type = KirValueType::FixedVector {
                        lane: mapping.lane_type,
                        lanes: 2,
                    };
                    let mapped = chunk_values.get(value).copied().unwrap_or((*value, false));
                    let vector_value = if mapped.1 {
                        mapped.0
                    } else if let Some(splat) = splats.get(&mapped.0) {
                        *splat
                    } else {
                        let splat = vector_body
                            .instructions
                            .get(cursor)
                            .ok_or_else(|| error("WASM interleave cast splat is missing"))?;
                        cursor += 1;
                        let result = checked_single_result(splat, Some(&operand_vector_type))?;
                        if splat.memory.is_some()
                            || splat.effect.is_some()
                            || !matches!(splat.kind, KirInstructionKind::VectorSplat { scalar, .. } if scalar == mapped.0)
                        {
                            return Err(error("WASM interleave cast splat source differs"));
                        }
                        splats.insert(mapped.0, result);
                        result
                    };
                    let emitted = vector_body
                        .instructions
                        .get(cursor)
                        .ok_or_else(|| error("WASM interleave vector cast is missing"))?;
                    cursor += 1;
                    let (expected_op, result_lane) = match op {
                        crate::MirCastOp::I32ToF64 => {
                            (crate::KirVectorCastOp::I32ToF64, KirLaneType::F64)
                        }
                        crate::MirCastOp::U32ToF64 => {
                            (crate::KirVectorCastOp::U32ToF64, KirLaneType::F64)
                        }
                    };
                    let result_type = KirValueType::FixedVector {
                        lane: result_lane,
                        lanes: 2,
                    };
                    if emitted.id != mapping.vector
                        || emitted.memory.is_some()
                        || emitted.effect.is_some()
                        || !matches!(emitted.kind, KirInstructionKind::VectorCast { op: actual_op, value, .. } if actual_op == expected_op && value == vector_value)
                    {
                        return Err(error("WASM interleave cast dataflow differs"));
                    }
                    chunk_values.insert(
                        checked_single_result(source, None)?,
                        (checked_single_result(emitted, Some(&result_type))?, true),
                    );
                }
                KirInstructionKind::Compare { op, left, right } => {
                    let mapping = plan
                        .operations
                        .iter()
                        .find(|mapping| {
                            mapping.scalar == source.id && mapping.unroll_index == unroll_index
                        })
                        .ok_or_else(|| error("WASM interleave compare mapping is missing"))?;
                    if mapping.operation != KirProfileOperation::Compare
                        || mapping.semantics != KirCostSemantics::NotApplicable
                    {
                        return Err(error("WASM interleave compare identity differs"));
                    }
                    let operand_vector_type = KirValueType::FixedVector {
                        lane: mapping.lane_type,
                        lanes: 2,
                    };
                    let mut operands = Vec::new();
                    for scalar in [*left, *right] {
                        let mapped = chunk_values
                            .get(&scalar)
                            .copied()
                            .unwrap_or((scalar, false));
                        if mapped.1 {
                            operands.push(mapped.0);
                        } else if let Some(splat) = splats.get(&mapped.0) {
                            operands.push(*splat);
                        } else {
                            let splat = vector_body
                                .instructions
                                .get(cursor)
                                .ok_or_else(|| error("WASM interleave compare splat is missing"))?;
                            cursor += 1;
                            let result = checked_single_result(splat, Some(&operand_vector_type))?;
                            if splat.memory.is_some()
                                || splat.effect.is_some()
                                || !matches!(splat.kind, KirInstructionKind::VectorSplat { scalar: actual, .. } if actual == mapped.0)
                            {
                                return Err(error("WASM interleave compare splat source differs"));
                            }
                            splats.insert(mapped.0, result);
                            operands.push(result);
                        }
                    }
                    let emitted = vector_body
                        .instructions
                        .get(cursor)
                        .ok_or_else(|| error("WASM interleave vector compare is missing"))?;
                    cursor += 1;
                    if emitted.id != mapping.vector
                        || emitted.memory.is_some()
                        || emitted.effect.is_some()
                        || !matches!(emitted.kind, KirInstructionKind::VectorCompare { op: actual_op, left, right, .. } if actual_op == *op && [left, right] == operands.as_slice())
                    {
                        return Err(error("WASM interleave compare dataflow differs"));
                    }
                    chunk_values.insert(
                        checked_single_result(source, None)?,
                        (
                            checked_single_result(emitted, Some(&KirValueType::Mask { lanes: 2 }))?,
                            true,
                        ),
                    );
                }
                _ => {
                    return Err(error(
                        "WASM interleave body contains unsupported source shape",
                    ));
                }
            }
        }
        previous_effect = chunk_effect_order;
        for (body_param, header_memory) in source_body
            .memory_params
            .iter()
            .zip(&source_body_edge.memory_args)
        {
            let header_index = source_header
                .memory_params
                .iter()
                .position(|param| param.version == *header_memory)
                .ok_or_else(|| error("WASM interleave memory header identity is missing"))?;
            let latch_memory = *source_backedge
                .memory_args
                .get(header_index)
                .ok_or_else(|| error("WASM interleave memory latch is missing"))?;
            let carried = memories
                .get(&latch_memory)
                .copied()
                .ok_or_else(|| error("WASM interleave memory recurrence is unmapped"))?;
            memories.insert(body_param.version, carried);
            memories.insert(*header_memory, carried);
        }
        final_values = chunk_values;
    }
    if cursor != vector_body.instructions.len() {
        return Err(error(
            "WASM interleave body has unaccounted emitted instructions",
        ));
    }
    let expected_backedge = source_backedge
        .args
        .iter()
        .map(|value| {
            final_values
                .get(value)
                .map_or(*value, |(mapped, _)| *mapped)
        })
        .collect::<Vec<_>>();
    if expected_backedge != vector_backedge.args {
        return Err(error("WASM interleave scalar backedge state differs"));
    }
    let expected_memory = source_backedge
        .memory_args
        .iter()
        .map(|value| memories.get(value).copied())
        .collect::<Option<Vec<_>>>()
        .ok_or_else(|| error("WASM interleave memory backedge mapping is incomplete"))?;
    if expected_memory != vector_backedge.memory_args {
        return Err(error("WASM interleave MemorySSA backedge differs"));
    }
    Ok(())
}

fn checked_single_result(
    instruction: &KirInstruction,
    expected: Option<&KirValueType>,
) -> Result<ValueId, TransactionCheckError> {
    match instruction.results.as_slice() {
        [result] if expected.is_none_or(|expected| *expected == result.type_node) => {
            Ok(result.value)
        }
        _ => Err(TransactionCheckError::compiler(
            "affine instruction result arity or type is false",
        )),
    }
}

#[cfg(test)]
mod wasm_scalar_state_tests {
    use super::{CheckedVectorReduction, scalar_loop_state_is_forwarded};

    use crate::{
        BlockId, InstructionId, KirBlock, KirBlockParam, KirEdge, KirTerminator, KirValueType,
        MirBinaryOp, MirPrimitiveTypeName, MirType, ValueId,
    };

    fn scalar_param(value: u32, slot: &str, ty: MirPrimitiveTypeName) -> KirBlockParam {
        KirBlockParam {
            value: ValueId::from_index(value),
            slot: slot.to_string(),
            type_node: KirValueType::Scalar(MirType::Primitive(ty)),
        }
    }

    fn block(id: u32, params: Vec<KirBlockParam>) -> KirBlock {
        KirBlock {
            id: BlockId::from_index(id),
            label: format!("b{id}"),
            params,
            memory_params: Vec::new(),
            instructions: Vec::new(),
            terminator: KirTerminator::Return {
                value: None,
                memory: Vec::new(),
                effect_order: 0,
            },
        }
    }

    #[test]
    fn wasm_scalar_loop_state_requires_exact_passthrough_except_reduction_slot() {
        let header = block(
            0,
            vec![
                scalar_param(0, "i", MirPrimitiveTypeName::U32),
                scalar_param(1, "state", MirPrimitiveTypeName::F64),
            ],
        );
        let body = block(
            1,
            vec![
                scalar_param(2, "i.body", MirPrimitiveTypeName::U32),
                scalar_param(3, "state.body", MirPrimitiveTypeName::F64),
            ],
        );
        let header_to_body = KirEdge {
            target: body.id,
            args: vec![ValueId::from_index(0), ValueId::from_index(1)],
            memory_args: Vec::new(),
        };
        let forwarded_backedge = KirEdge {
            target: header.id,
            args: vec![ValueId::from_index(4), ValueId::from_index(3)],
            memory_args: Vec::new(),
        };
        assert!(scalar_loop_state_is_forwarded(
            &header,
            &body,
            &header_to_body,
            &forwarded_backedge,
            ValueId::from_index(0),
            None,
        ));

        let changed_backedge = KirEdge {
            target: header.id,
            args: vec![ValueId::from_index(4), ValueId::from_index(5)],
            memory_args: Vec::new(),
        };
        assert!(!scalar_loop_state_is_forwarded(
            &header,
            &body,
            &header_to_body,
            &changed_backedge,
            ValueId::from_index(0),
            None,
        ));

        let reduction = CheckedVectorReduction {
            header_value: ValueId::from_index(1),
            body_value: ValueId::from_index(3),
            instruction: InstructionId::from_index(0),
            binary_op: MirBinaryOp::Add,
        };
        assert!(scalar_loop_state_is_forwarded(
            &header,
            &body,
            &header_to_body,
            &changed_backedge,
            ValueId::from_index(0),
            Some(&reduction),
        ));
    }
}
